//! Token mode. 2 bpp tokens are drawn in four greys (ADR 018,
//! CrossPoint's method): a black-and-white base, a settle pass, then the
//! two grey planes and a weak nudge. Each plane is a separate pass over the
//! card into the one frame buffer (`x3_core::token`). 1 bpp tokens stay
//! black and white.
//!
//! The token shown after a Receive owes the companion a `displayed` ack,
//! sent at the start of the next Receive (PROTOCOL.md A.2). It is kept in
//! `/X3/SHOWN.CFG` as one line `job item sha256`, so it survives a restart.
//!
//! A token sits at the top edge with a strip below it: how many are in play
//! and their +1/+1 counters (ADR 033, `x3_core::tally`). Changing a count
//! redraws the strip only. Other pictures stay centred.
use crate::{Device, epd::Inverted, sd, serial::Out};
use core::fmt::Write;
use x3_core::{
    buttons::{Button, roll},
    decks::{self, Files, Key, Open},
    reader::{FRAME_LEN, Frame},
    receive::{Index, Shown},
    storage::{Record, Store},
    tally::{self, FILE_LEN, Field, Fit, Tally},
    token::{BASE, Decoder, HEADER_LEN, HIGH, LOW},
};

const SHOWN: &str = "SHOWN.CFG";
/// The counts of each token on the card (`x3_core::tally`).
const COUNTS: &str = "COUNTS.CFG";
/// The picture chosen for the sleep screen: one item ID.
const SLEEP: &str = "SLEEP.CFG";
/// Presses this close together become one strip update.
const GATHER_MS: u64 = 300;
/// Confirm held this long makes a token the sleep screen.
const HOLD_MS: u64 = 1000;

static DIGIT_FONT: &[u8] = include_bytes!("../../../assets/fonts/literata-bold-46-digits.x3f");

/// What the strip shows.
type Strip = (Tally, Field);

/// A picture on the card: an item of the article store, or a deck's token.
#[derive(Clone, Copy)]
pub(crate) enum Art<'a> {
    Shelf(&'a Record),
    Deck(Key),
}

impl<'a> Art<'a> {
    /// Its item ID; a deck's token has one of this device's own.
    fn item<'b>(&self, buf: &'b mut [u8; 10]) -> &'b str
    where
        'a: 'b,
    {
        match self {
            Self::Shelf(r) => r.item(),
            Self::Deck(k) => decks::item(*k, buf),
        }
    }
}

/// The pictures the keys step through on the whole screen.
#[derive(Clone, Copy)]
pub(crate) enum Set<'a> {
    Shelf(&'a [Option<Record>]),
    Deck(&'a Open),
}

impl<'a> Set<'a> {
    fn len(&self) -> usize {
        match self {
            Self::Shelf(all) => all.len(),
            Self::Deck(d) => d.tokens,
        }
    }
    /// `None` for a deck's token that is not on the card yet.
    pub(crate) fn get(&self, i: usize) -> Option<Art<'a>> {
        match self {
            Self::Shelf(all) => all.get(i)?.as_ref().map(Art::Shelf),
            Self::Deck(d) => (*d.here.get(i)?).then(|| Art::Deck(d.keys[i])),
        }
    }
    /// The next one that is on the card, `from` again if there is no other.
    fn step(&self, from: usize, up: bool) -> usize {
        let mut i = from;
        for _ in 0..self.len() {
            i = roll(i, self.len(), up);
            if self.get(i).is_some() {
                break;
            }
        }
        i
    }
    fn read_counts(&self, dev: &mut Device<'_>, file: &mut [u8; FILE_LEN]) -> usize {
        match self {
            Self::Shelf(_) => {
                sd::read_x3_file(dev.epd.bus(), &mut dev.sd_cs, COUNTS, file).unwrap_or(0)
            }
            Self::Deck(d) => sd::with_decks(dev.epd.bus(), &mut dev.sd_cs, |files| {
                let name = decks::counts_name(d.id());
                match files.len(name.as_str()) {
                    Ok(Some(n)) if n <= file.len() => files
                        .read(name.as_str(), 0, file)
                        .map_err(|_| "cannot read the counts"),
                    _ => Ok(0),
                }
            })
            .unwrap_or(0),
        }
    }
    /// Every token of the set back to one in play and no counters.
    pub(crate) fn reset_counts(&self, dev: &mut Device<'_>) -> Result<(), &'static str> {
        match self {
            Self::Shelf(_) => sd::write_x3_file(dev.epd.bus(), &mut dev.sd_cs, COUNTS, &[]),
            Self::Deck(d) => sd::with_decks(dev.epd.bus(), &mut dev.sd_cs, |files| {
                files
                    .remove(decks::counts_name(d.id()).as_str())
                    .map_err(|_| "cannot reset the counts")
            }),
        }
    }
}

/// The counts kept for `item` of `set`.
fn counts(dev: &mut Device<'_>, set: Set<'_>, item: &str) -> Tally {
    let mut file = [0u8; FILE_LEN];
    let n = set.read_counts(dev, &mut file);
    tally::find(&file[..n], item)
}

/// Keeps `tally` for `item`, and drops tokens that left the set.
fn save_counts(dev: &mut Device<'_>, out: &mut Out<'_>, set: Set<'_>, item: &str, tally: Tally) {
    let (mut old, mut new) = ([0u8; FILE_LEN], [0u8; FILE_LEN]);
    let n = set.read_counts(dev, &mut old);
    let mut ids = [[0u8; 10]; tally::MAX_LINES];
    let on_card = ids
        .iter_mut()
        .enumerate()
        .filter_map(|(i, b)| Some(set.get(i)?.item(b)));
    let len = tally::update(&old[..n], item, tally, on_card, &mut new);
    let new = &new[..len];
    let r = match set {
        Set::Shelf(_) => sd::write_x3_file(dev.epd.bus(), &mut dev.sd_cs, COUNTS, new),
        Set::Deck(d) => sd::with_decks(dev.epd.bus(), &mut dev.sd_cs, |files| {
            files
                .create(decks::counts_name(d.id()).as_str())
                .and_then(|()| files.write(new))
                .and_then(|()| files.close())
                .map_err(|_| "cannot write the counts")
        }),
    };
    if let Err(e) = r {
        let _ = writeln!(out, "token: counts: {e}");
    }
}

/// Draws the strip into `frame`; false if a font is missing.
fn draw_strip(frame: &mut Frame<'_>, (tally, field): Strip) -> bool {
    let (Some(style), Ok(digits)) = (
        crate::reader_style(),
        x3_core::font::Font::parse(DIGIT_FONT),
    ) else {
        return false;
    };
    tally::strip(frame, &style, &digits, tally, field);
    true
}

/// Changes the strip on the glass and leaves the card above it alone.
fn update_strip(
    dev: &mut Device<'_>,
    out: &mut Out<'_>,
    buf: &mut [u8; FRAME_LEN],
    old: Strip,
    new: Strip,
) -> Result<(), &'static str> {
    if !crate::ensure_epd(dev, out) {
        return Err("panel not ready");
    }
    let t0 = esp_hal::time::Instant::now();
    let mut frame = Frame(buf);
    frame.clear();
    draw_strip(&mut frame, old);
    dev.epd
        .beside_old(&frame)
        .map_err(|_| "panel error (strip)")?;
    frame.clear();
    draw_strip(&mut frame, new);
    crate::capture::send(out, "bw", &frame);
    let refresh = dev
        .epd
        .beside_new(&frame)
        .map_err(|_| "panel error (strip)")?;
    let _ = writeln!(
        out,
        "token: {} in play, {} counters (refresh {refresh} ms, total {} ms)",
        new.0.tokens,
        new.0.counters,
        t0.elapsed().as_millis()
    );
    Ok(())
}

/// The owed `displayed` ack, if any.
pub fn owed(dev: &mut Device<'_>) -> Option<Shown> {
    let mut buf = [0u8; 160];
    let n = sd::read_x3_file(dev.epd.bus(), &mut dev.sd_cs, SHOWN, &mut buf).ok()?;
    let line = core::str::from_utf8(&buf[..n]).ok()?.strip_suffix('\n')?;
    let mut f = line.split(' ');
    let (job, item, sha) = (f.next()?, f.next()?, f.next()?);
    if f.next().is_some() {
        return None;
    }
    Shown::new(job, item, sha).ok()
}

/// Records (or with `None` clears) the owed ack.
pub fn set_owed(dev: &mut Device<'_>, out: &mut Out<'_>, shown: Option<&Shown>) {
    let mut line = [0u8; 160];
    let mut n = 0;
    if let Some(s) = shown {
        for part in [s.job(), " ", s.item(), " ", s.sha(), "\n"] {
            line[n..n + part.len()].copy_from_slice(part.as_bytes());
            n += part.len();
        }
    }
    if let Err(e) = sd::write_x3_file(dev.epd.bus(), &mut dev.sd_cs, SHOWN, &line[..n]) {
        let _ = writeln!(out, "token: /X3/SHOWN.CFG: {e}");
    }
}

/// The shelf's pictures that `keep` accepts, newest first, at most 20 (the
/// cache size).
pub(crate) fn list(
    dev: &mut Device<'_>,
    keep: fn(&str) -> bool,
) -> Result<([Option<Record>; 20], usize), &'static str> {
    sd::with_data(dev.epd.bus(), &mut dev.sd_cs, |store| {
        let index = Index::load(store).map_err(|_| "cannot read /X3/DATA")?;
        let mut all = [const { None }; 20];
        let mut n = 0;
        for r in index.iter().filter(|r| r.token && keep(r.item())) {
            if n < all.len() {
                all[n] = Some(r.clone());
                n += 1;
            }
        }
        all[..n]
            .sort_unstable_by_key(|r| core::cmp::Reverse(r.as_ref().map(|r| r.payload_generation)));
        Ok((all, n))
    })
}

/// The images the author sent, not tokens.
fn is_image(item: &str) -> bool {
    !tally::is_token(item)
}

/// Runs `head` on the 16-byte header of a picture, then `body` on its pixels
/// in pieces.
pub(crate) fn read_art<S>(
    dev: &mut Device<'_>,
    art: Art<'_>,
    head: impl FnOnce(&[u8; HEADER_LEN]) -> Result<S, &'static str>,
    mut body: impl FnMut(&mut S, &[u8]) -> Result<(), &'static str>,
) -> Result<S, &'static str> {
    const READ: &str = "cannot read the token";
    match art {
        Art::Shelf(record) => sd::with_data(dev.epd.bus(), &mut dev.sd_cs, |store| {
            let key = record.payload_key();
            let len = (record.len as usize).saturating_sub(HEADER_LEN);
            let mut header = [0u8; HEADER_LEN];
            if store.read(key, 0, &mut header) != Ok(HEADER_LEN) {
                return Err(READ);
            }
            let mut s = head(&header)?;
            let mut r = Ok(());
            store
                .stream(key, HEADER_LEN, len, |_, b| {
                    r = body(&mut s, b);
                    r.map_err(|_| x3_core::Error::Corrupt)
                })
                .map_err(|_| READ)?;
            r.map(|()| s)
        }),
        Art::Deck(k) => sd::with_decks(dev.epd.bus(), &mut dev.sd_cs, |files| {
            let name = decks::picture_name(k);
            let end = files
                .len(name.as_str())
                .ok()
                .flatten()
                .and_then(decks::preview_at)
                .ok_or("token not on the card")?;
            let mut header = [0u8; HEADER_LEN];
            if files.read(name.as_str(), 0, &mut header) != Ok(HEADER_LEN) {
                return Err(READ);
            }
            let mut s = head(&header)?;
            let mut r = Ok(());
            files
                .stream(name.as_str(), HEADER_LEN, end - HEADER_LEN, |_, b| {
                    r = body(&mut s, b);
                    r.map_err(|_| x3_core::Error::Corrupt)
                })
                .map_err(|_| READ)?;
            r.map(|()| s)
        }),
    }
}

/// One pass over the token on the card into `frame`, inking the levels in
/// `mask`, `lift` rows higher. Returns the token's bits per pixel.
fn decode_into(
    dev: &mut Device<'_>,
    frame: &mut Frame<'_>,
    art: Art<'_>,
    mask: u8,
    lift: usize,
) -> Result<u8, &'static str> {
    frame.clear();
    let d = read_art(
        dev,
        art,
        |h| {
            Ok(Decoder::new(h, mask)
                .map_err(|_| "not a token")?
                .lifted(lift))
        },
        |d, b| d.feed(frame, b).map_err(|_| "token too long"),
    )?;
    if d.done() {
        Ok(d.header().bpp)
    } else {
        Err("token cut short")
    }
}

/// Draws one token: four greys for 2 bpp, black and white for 1 bpp. With
/// `strip`, a whole card moves to the top edge and the strip goes below it;
/// returns whether there was room for that.
fn draw_record(
    dev: &mut Device<'_>,
    out: &mut Out<'_>,
    buf: &mut [u8; FRAME_LEN],
    r: Art<'_>,
    strip: Option<Strip>,
) -> Result<bool, &'static str> {
    let t0 = esp_hal::time::Instant::now();
    let mut id = [0u8; 10];
    let item = r.item(&mut id);
    let mut frame = Frame(buf);
    let bpp = decode_into(dev, &mut frame, r, BASE, 0)?;
    // The strip is pure black and white, so only the base pass carries it.
    let mut lift = 0;
    let mut has_strip = false;
    if let Some(s) = strip
        && let Some(fit) = Fit::of(&frame)
    {
        fit.apply(&mut frame);
        lift = fit.lift;
        has_strip = draw_strip(&mut frame, s);
    }
    if !crate::ensure_epd(dev, out) {
        return Err("panel not ready");
    }
    if bpp == 1 {
        // At 1 bpp the base pass already is the picture.
        crate::capture::send(out, "bw", &frame);
        dev.epd.full(&frame).map_err(|_| "panel error")?;
        let _ = writeln!(
            out,
            "token: {} drawn, 1 bpp ({} ms)",
            item,
            t0.elapsed().as_millis()
        );
        return Ok(has_strip);
    }
    crate::capture::send(out, "base", &frame);
    dev.epd
        .grey_base(&frame)
        .map_err(|_| "panel error (base)")?;
    let base_ms = t0.elapsed().as_millis();
    decode_into(dev, &mut frame, r, LOW, lift)?;
    crate::capture::send(out, "low", &Inverted(&frame));
    dev.epd
        .grey_plane(false, &Inverted(&frame))
        .map_err(|_| "panel error (low plane)")?;
    decode_into(dev, &mut frame, r, HIGH, lift)?;
    crate::capture::send(out, "high", &Inverted(&frame));
    dev.epd
        .grey_plane(true, &Inverted(&frame))
        .map_err(|_| "panel error (high plane)")?;
    let nudge = dev.epd.grey_show().map_err(|_| "panel error (nudge)")?;
    let _ = writeln!(
        out,
        "token: {} drawn in greys (base {base_ms} ms, nudge {nudge} ms, total {} ms)",
        item,
        t0.elapsed().as_millis()
    );
    Ok(has_strip)
}

/// What Home says about tokens and pictures.
#[derive(Clone, Copy, Default)]
pub struct Counts {
    pub decks: usize,
    /// In the decks and single ones.
    pub tokens: usize,
    pub pictures: usize,
}

pub fn count(dev: &mut Device<'_>) -> Counts {
    let (singles, pictures) = list(dev, |_| true).map_or((0, 0), |(all, n)| {
        let shelf = all.iter().flatten();
        let singles = shelf.filter(|r| tally::is_token(r.item())).count();
        (singles, n - singles)
    });
    let decks = crate::decks::list(dev).map(|l| l.header);
    Counts {
        decks: decks.map_or(0, |h| h.decks),
        tokens: singles + decks.map_or(0, |h| h.tokens),
        pictures,
    }
}

/// Makes `item` the sleep screen picture.
fn set_sleep_picture(dev: &mut Device<'_>, item: &str) -> Result<(), &'static str> {
    x3_proto::item_id(item).map_err(|_| "bad item")?;
    let mut line = [0u8; 50];
    line[..item.len()].copy_from_slice(item.as_bytes());
    line[item.len()] = b'\n';
    sd::write_x3_file(dev.epd.bus(), &mut dev.sd_cs, SLEEP, &line[..=item.len()])
}

/// The sleep screen picture's item ID, if one is chosen and valid.
pub fn sleep_picture<'b>(dev: &mut Device<'_>, buf: &'b mut [u8; 50]) -> Option<&'b str> {
    let n = sd::read_x3_file(dev.epd.bus(), &mut dev.sd_cs, SLEEP, buf).ok()?;
    let item = core::str::from_utf8(&buf[..n]).ok()?.strip_suffix('\n')?;
    x3_proto::item_id(item).ok()
}

/// Draws the token with this item ID, if it is on the card. `in_play` adds
/// its counts; the sleep screen leaves them out.
pub fn draw(
    dev: &mut Device<'_>,
    out: &mut Out<'_>,
    item: &str,
    in_play: bool,
) -> Result<(), &'static str> {
    if let Some(k) = decks::item_key(item) {
        return draw_alone(dev, out, Art::Deck(k), None);
    }
    let (all, n) = list(dev, |_| true)?;
    let r = all[..n]
        .iter()
        .flatten()
        .find(|r| r.item() == item)
        .map(Art::Shelf)
        .ok_or("token not on the card")?;
    let strip = in_play
        .then(|| first_strip(dev, Set::Shelf(&all[..n]), r))
        .flatten();
    draw_alone(dev, out, r, strip)
}

/// `draw_record` with a frame of its own. Like `view_alone`, a separate
/// function, so the frame is not on the stack while the card is listed.
#[inline(never)] // owns a frame
fn draw_alone(
    dev: &mut Device<'_>,
    out: &mut Out<'_>,
    r: Art<'_>,
    strip: Option<Strip>,
) -> Result<(), &'static str> {
    let mut buf = [0u8; FRAME_LEN];
    draw_record(dev, out, &mut buf, r, strip).map(|_| ())
}

/// The strip a token opens with; `None` for other pictures.
fn first_strip(dev: &mut Device<'_>, set: Set<'_>, r: Art<'_>) -> Option<Strip> {
    let mut id = [0u8; 10];
    let item = r.item(&mut id);
    (matches!(r, Art::Deck(_)) || tally::is_token(item))
        .then(|| (counts(dev, set, item), Field::default()))
}

/// The `counts TOKENS COUNTERS` command: draws the newest token, then
/// changes its strip to these numbers. Nothing is saved.
pub fn test_strip(dev: &mut Device<'_>, out: &mut Out<'_>, args: &str) {
    let r = (|| {
        let (a, b) = args.split_once(' ').ok_or("give two numbers")?;
        let new = Tally {
            tokens: a.parse().map_err(|_| "bad number")?,
            counters: b.parse().map_err(|_| "bad number")?,
        };
        if !(1..=tally::MAX).contains(&new.tokens) || new.counters > tally::MAX {
            return Err("numbers go up to 99");
        }
        let (all, n) = list(dev, tally::is_token)?;
        let set = Set::Shelf(&all[..n]);
        let r = set.get(0).ok_or("no single token on the card")?;
        let old = first_strip(dev, set, r).ok_or("not a token")?;
        strip_to(dev, out, r, old, (new, Field::Counters))
    })();
    let _ = writeln!(out, "counts: {r:?}");
}

#[inline(never)] // owns a frame
fn strip_to(
    dev: &mut Device<'_>,
    out: &mut Out<'_>,
    r: Art<'_>,
    old: Strip,
    new: Strip,
) -> Result<(), &'static str> {
    let mut buf = [0u8; FRAME_LEN];
    if !draw_record(dev, out, &mut buf, r, Some(old))? {
        return Err("no room for the strip");
    }
    update_strip(dev, out, &mut buf, old, new)
}

/// For the `decks` command: one more of token `at` in play and one more
/// counter, saved and read back.
pub(crate) fn test_counts(dev: &mut Device<'_>, out: &mut Out<'_>, set: Set<'_>, at: usize) {
    let Some(art) = set.get(at) else {
        let _ = writeln!(out, "counts: not on the card");
        return;
    };
    let mut id = [0u8; 10];
    let item = art.item(&mut id);
    let old = counts(dev, set, item);
    let new = Tally {
        tokens: (old.tokens + 1).min(tally::MAX),
        counters: (old.counters + 1).min(tally::MAX),
    };
    save_counts(dev, out, set, item, new);
    let kept = counts(dev, set, item);
    let _ = writeln!(out, "counts: {item} was {old:?}, now {kept:?}");
}

/// The `tokens` command: every picture on the card, newest first, with the
/// keys of `view`.
pub fn browse(dev: &mut Device<'_>, out: &mut Out<'_>) {
    let Some(style) = crate::reader_style() else {
        return;
    };
    match list(dev, |_| true) {
        Err(e) => {
            let _ = writeln!(out, "tokens: {e}");
        }
        Ok((_, 0)) => {
            let _ = writeln!(out, "tokens: none on the card");
        }
        Ok((all, n)) => {
            let bar = crate::home::Bar::read(dev);
            view_alone(dev, out, &style, &bar, Set::Shelf(&all[..n]), 0, false);
        }
    }
}

/// The Pictures screen from Home: the images on the card by name, newest
/// first. Confirm shows one (`view`). Back on the list leaves.
pub fn screen(
    dev: &mut Device<'_>,
    out: &mut Out<'_>,
    style: &x3_core::reader::Style<'_>,
    bar: &crate::home::Bar,
) {
    let (all, n) = match list(dev, is_image) {
        Ok(x) => x,
        Err(e) => {
            let _ = writeln!(out, "tokens: {e}");
            ([const { None }; 20], 0)
        }
    };
    pictures(dev, out, style, bar, &all[..n]);
}

#[inline(never)] // owns a frame
fn pictures(
    dev: &mut Device<'_>,
    out: &mut Out<'_>,
    style: &x3_core::reader::Style<'_>,
    bar: &crate::home::Bar,
    all: &[Option<Record>],
) {
    use x3_core::screens;
    let n = all.len();
    let mut buf = [0u8; FRAME_LEN];
    let mut selected = 0usize;
    let mut full = true;
    loop {
        let mut items = [""; screens::MAX_PICTURES];
        for (slot, r) in items.iter_mut().zip(all) {
            *slot = r.as_ref().map_or("", |r| r.item());
        }
        let mut frame = Frame(&mut buf);
        screens::pictures(&mut frame, style, &bar.status(), &items[..n], selected);
        if !crate::home::show(dev, out, &frame, full) {
            return;
        }
        full = false;
        match dev.next_key(out) {
            Some(Button::Down | Button::Right) if n > 1 => {
                selected = roll(selected, n, true);
                continue;
            }
            Some(Button::Up | Button::Left) if n > 1 => {
                selected = roll(selected, n, false);
                continue;
            }
            Some(Button::Confirm) if n > 0 => {}
            Some(Button::Back) | None => return,
            _ => continue,
        }
        let set = Set::Shelf(all);
        match view(dev, out, style, bar, &mut buf, set, selected, false) {
            Some(at) => selected = at,
            None => return,
        }
        full = true;
    }
}

/// The picture a Receive has just drawn, with the keys of the picture view.
/// Back leaves. False if it is not on the card.
pub fn open_shown(
    dev: &mut Device<'_>,
    out: &mut Out<'_>,
    style: &x3_core::reader::Style<'_>,
    bar: &crate::home::Bar,
) -> bool {
    let Some(shown) = owed(dev) else {
        return false;
    };
    let keep = if tally::is_token(shown.item()) {
        tally::is_token
    } else {
        is_image
    };
    let Ok((all, n)) = list(dev, keep) else {
        return false;
    };
    let Some(at) = all[..n]
        .iter()
        .position(|r| r.as_ref().is_some_and(|r| r.item() == shown.item()))
    else {
        return false;
    };
    view_alone(dev, out, style, bar, Set::Shelf(&all[..n]), at, true);
    true
}

/// `view` with a frame of its own.
#[inline(never)] // owns a frame
pub(crate) fn view_alone(
    dev: &mut Device<'_>,
    out: &mut Out<'_>,
    style: &x3_core::reader::Style<'_>,
    bar: &crate::home::Bar,
    set: Set<'_>,
    at: usize,
    drawn: bool,
) {
    let mut buf = [0u8; FRAME_LEN];
    view(dev, out, style, bar, &mut buf, set, at, drawn);
}

/// Whether Confirm, pressed just now, stays down for `HOLD_MS`.
fn held() -> bool {
    let t = esp_hal::time::Instant::now();
    while t.elapsed().as_millis() < HOLD_MS {
        if crate::buttons::sample().down() != Some(Button::Confirm) {
            return false;
        }
        esp_hal::delay::Delay::new().delay_millis(20);
    }
    true
}

/// One picture on the whole screen. Left and Right step through `set`, Power
/// sleeps with it on the glass, Back leaves: returns where the list should
/// be, or `None` if serial input ended it.
///
/// On a token the side keys change a count, Confirm picks which one, and
/// Confirm held makes it the sleep screen. On other pictures the side keys
/// step as well, and a plain Confirm sets the sleep screen.
#[allow(clippy::too_many_arguments)]
pub(crate) fn view(
    dev: &mut Device<'_>,
    out: &mut Out<'_>,
    style: &x3_core::reader::Style<'_>,
    bar: &crate::home::Bar,
    buf: &mut [u8; FRAME_LEN],
    set: Set<'_>,
    mut selected: usize,
    mut drawn: bool,
) -> Option<usize> {
    let n = set.len();
    // The shelf is newest first, so Left goes on in it. A deck reads as its
    // row does: Left is the one before.
    let back = matches!(set, Set::Shelf(all) if all.iter().flatten().any(|r| is_image(r.item())));
    loop {
        let r = set.get(selected)?;
        let mut strip = first_strip(dev, set, r);
        if drawn {
            // Receive drew it with the same strip, if it had room for one:
            // the base pass alone tells.
            let fits = decode_into(dev, &mut Frame(buf), r, BASE, 0).is_ok()
                && Fit::of(&Frame(buf)).is_some();
            strip = strip.filter(|_| fits);
            drawn = false;
        } else {
            let result = draw_record(dev, out, buf, r, strip);
            // Sleep leaves an open picture as it is.
            dev.keep_picture = result.is_ok();
            strip = strip.filter(|_| result == Ok(true));
            if let Err(e) = result {
                let _ = writeln!(out, "tokens: {e}");
            }
        }
        out.flush();
        // A key that ended a run of count presses, to handle next.
        let mut waiting = None;
        let next = loop {
            if out.read_byte().is_some() {
                return None;
            }
            let key = waiting.take().or_else(|| dev.key());
            match (key, strip) {
                (Some(b @ (Button::Up | Button::Down)), Some(old)) => {
                    let mut new = old;
                    new.0.step(new.1, b == Button::Up);
                    waiting = gather(dev, &mut new);
                    if new != old {
                        change_strip(dev, out, buf, set, r, old, new);
                        strip = Some(new);
                    }
                }
                (Some(Button::Confirm), Some(old)) if !held() => {
                    let new = (old.0, old.1.other());
                    if let Err(e) = update_strip(dev, out, buf, old, new) {
                        let _ = writeln!(out, "tokens: {e}");
                    }
                    strip = Some(new);
                }
                (Some(Button::Left | Button::Up), _) if n > 1 => {
                    break Some(set.step(selected, back));
                }
                (Some(Button::Right | Button::Down), _) if n > 1 => {
                    break Some(set.step(selected, !back));
                }
                // Sleep now, with this picture left on the glass.
                (Some(Button::Power), _) => crate::deep_sleep(dev, out, true),
                (Some(Button::Back), _) => break None,
                // This picture becomes the sleep screen.
                (Some(Button::Confirm), _) => {
                    dev.keep_picture = false;
                    let mut id = [0u8; 10];
                    let ok = set_sleep_picture(dev, r.item(&mut id)).is_ok();
                    let mut frame = Frame(buf);
                    x3_core::screens::sleep_picture_set(&mut frame, style, &bar.status(), ok);
                    crate::home::show(dev, out, &frame, true);
                    let _ = dev.next_key(out);
                    break Some(selected);
                }
                _ => {}
            }
            if waiting.is_none() {
                dev.nap(out, 20);
            }
        };
        dev.keep_picture = false;
        match next {
            Some(i) => selected = i,
            None => return Some(selected),
        }
    }
}

/// Adds further side-key presses to `new` until `GATHER_MS` pass without
/// one, so five quick presses are one refresh. Returns another key at once.
fn gather(dev: &mut Device<'_>, new: &mut Strip) -> Option<Button> {
    let mut last = esp_hal::time::Instant::now();
    while last.elapsed().as_millis() < GATHER_MS {
        match dev.key() {
            Some(b @ (Button::Up | Button::Down)) => {
                new.0.step(new.1, b == Button::Up);
                last = esp_hal::time::Instant::now();
            }
            Some(b) => return Some(b),
            None => {}
        }
        esp_hal::delay::Delay::new().delay_millis(10);
    }
    None
}

/// New counts: on the glass first, then on the card.
fn change_strip(
    dev: &mut Device<'_>,
    out: &mut Out<'_>,
    buf: &mut [u8; FRAME_LEN],
    set: Set<'_>,
    r: Art<'_>,
    old: Strip,
    new: Strip,
) {
    if let Err(e) = update_strip(dev, out, buf, old, new) {
        let _ = writeln!(out, "tokens: {e}");
    }
    let mut id = [0u8; 10];
    save_counts(dev, out, set, r.item(&mut id), new.0);
}
