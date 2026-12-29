//! The Tokens screen (ADR 034): the decks along the top, moved with the side
//! keys, and the tokens of the one in the middle below, moved with Left and
//! Right. Confirm opens a token with its counts (`tokens::view`). The place
//! after the last token resets the deck's counts. Tokens that were sent one
//! by one are the last "deck". The files are `x3_core::decks`.
extern crate alloc;

use crate::{
    Device, sd,
    serial::Out,
    tokens::{self, Art, Set},
};
use core::{
    fmt::Write,
    sync::atomic::{AtomicUsize, Ordering::Relaxed},
};
use x3_core::{
    buttons::{Button, roll},
    decks::{self, Files, List, Open},
    gui::{self, Place},
    library::token_name,
    reader::{FRAME_LEN, Frame, Style},
    screens::{self, DeckInfo, TokensInfo},
    storage::Record,
    tally,
    thumb::{self, Thumb},
};
use x3_proto::deck::{DECK_LEN, Deck, TOKEN_LEN, Token};

/// Where the author was, so coming back does not start at the first deck.
/// Forgotten in deep sleep.
static LAST: [AtomicUsize; 2] = [const { AtomicUsize::new(0) }; 2];

/// The deck list on the card, if there is one.
pub fn list(dev: &mut Device<'_>) -> Option<List> {
    sd::with_decks(dev.epd.bus(), &mut dev.sd_cs, |files| {
        List::load(files).map_err(|_| "cannot read the decks")
    })
    .ok()
    .flatten()
}

/// Removes every deck, for Delete everything.
pub fn wipe(dev: &mut Device<'_>, out: &mut Out<'_>) -> Result<(), &'static str> {
    sd::make_decks(dev.epd.bus(), &mut dev.sd_cs)?;
    let n = sd::with_decks(dev.epd.bus(), &mut dev.sd_cs, |files| {
        decks::wipe(files).map_err(|_| "the card stopped answering")
    })?;
    let _ = writeln!(out, "decks: {n} files removed");
    Ok(())
}

/// The places before and after `i` of `n`. From three on the row goes round.
fn around(i: usize, n: usize) -> [Option<usize>; 3] {
    let (before, after) = if n >= 3 {
        (Some(roll(i, n, false)), Some(roll(i, n, true)))
    } else {
        (i.checked_sub(1), Some(i + 1).filter(|&i| i < n))
    };
    [before, Some(i), after]
}

/// Everything on the card that has a place here.
struct Shelf {
    list: Option<List>,
    singles: ([Option<Record>; 20], usize),
}

/// Previews made of single tokens, at half a second each, so a step in the
/// row makes one and not three. They live in the heap the radio leaves free,
/// and only while this screen is open.
#[derive(Default)]
struct Made {
    /// The payload each one shows; the oldest is replaced.
    of: [u32; Made::KEPT],
    next: usize,
    bits: alloc::vec::Vec<u8>,
}

impl Made {
    const KEPT: usize = 4;
    fn get(&self, id: u32) -> Option<&[u8]> {
        let i = self.of.iter().position(|&o| o == id)?;
        self.bits.get(i * thumb::LEN..(i + 1) * thumb::LEN)
    }
    fn keep(&mut self, id: u32, bits: &[u8]) {
        let all = Self::KEPT * thumb::LEN;
        if self.bits.len() < all {
            if self.bits.try_reserve_exact(all).is_err() {
                return;
            }
            self.bits.resize(all, 0xFF);
        }
        let i = self.next;
        self.bits[i * thumb::LEN..(i + 1) * thumb::LEN].copy_from_slice(bits);
        self.of[i] = id;
        self.next = (i + 1) % Self::KEPT;
    }
}

impl Shelf {
    fn load(dev: &mut Device<'_>) -> Self {
        Self {
            list: list(dev),
            singles: tokens::list(dev, tally::is_token).unwrap_or(([const { None }; 20], 0)),
        }
    }
    fn lists(&self) -> usize {
        self.list.map_or(0, |l| l.header.decks)
    }
    fn decks(&self) -> usize {
        self.lists() + usize::from(self.singles.1 > 0)
    }
    /// Deck `i` opened; `None` for the single tokens.
    fn open(&self, dev: &mut Device<'_>, i: usize) -> Result<Option<Open>, &'static str> {
        match &self.list {
            Some(l) if i < l.header.decks => {
                sd::with_decks(dev.epd.bus(), &mut dev.sd_cs, |files| {
                    Open::load(files, l, i)
                        .map(Some)
                        .map_err(|_| "cannot read the deck")
                })
            }
            _ => Ok(None),
        }
    }
    fn set<'a>(&'a self, open: &'a Option<Open>) -> Set<'a> {
        match open {
            Some(o) => Set::Deck(o),
            None => Set::Shelf(&self.singles.0[..self.singles.1]),
        }
    }
    fn tokens(&self, open: &Option<Open>) -> usize {
        open.as_ref().map_or(self.singles.1, |o| o.tokens)
    }
}

const SINGLES: &str = "Single tokens";

fn info(record: &[u8; DECK_LEN]) -> Option<DeckInfo<'_>> {
    let d = Deck::decode(record).ok()?;
    Some(DeckInfo {
        name: d.name,
        tokens: d.tokens,
        source: if d.source == b'm' {
            "Moxfield"
        } else {
            "Archidekt"
        },
    })
}

#[allow(clippy::too_many_arguments)]
/// Draws the screen for token `at` of deck `deck` into `frame`.
fn paint(
    dev: &mut Device<'_>,
    style: &Style<'_>,
    bar: &crate::home::Bar,
    frame: &mut Frame<'_>,
    shelf: &Shelf,
    made: &mut Made,
    open: &Option<Open>,
    deck: usize,
    at: usize,
) -> Result<(), &'static str> {
    let n = shelf.tokens(open);
    let near = around(deck, shelf.decks());
    let mut records = [[0u8; DECK_LEN]; 3];
    let mut token = [0u8; TOKEN_LEN];
    if let Some(l) = &shelf.list {
        sd::with_decks(dev.epd.bus(), &mut dev.sd_cs, |files| {
            for (r, i) in records.iter_mut().zip(near) {
                if let Some(i) = i.filter(|&i| i < l.header.decks) {
                    l.deck(files, i, r).map_err(|_| "cannot read the decks")?;
                }
            }
            if let Some(o) = open
                && at < n
            {
                l.token(files, o.first + at, &mut token)
                    .map_err(|_| "cannot read the deck")?;
            }
            Ok(())
        })?;
    }
    let mut decks = [None; 3];
    for ((d, r), i) in decks.iter_mut().zip(&records).zip(near) {
        *d = match i {
            Some(i) if i < shelf.lists() => info(r),
            Some(_) => Some(DeckInfo {
                name: SINGLES,
                tokens: shelf.singles.1,
                source: "sent one by one",
            }),
            None => None,
        };
    }
    let set = shelf.set(open);
    let row = around(at, n + 1);
    let places = row.map(|i| match i {
        None => Place::Nothing,
        Some(i) if i == n => Place::Reset,
        Some(i) if set.get(i).is_some() => Place::Picture,
        Some(_) => Place::Missing,
    });
    let mut named = [0u8; 48];
    let (name, note) = match set.get(at) {
        Some(Art::Shelf(r)) => (token_name(r.item(), &mut named), ""),
        _ => Token::decode(&token).map_or(("", ""), |t| (t.name, t.note)),
    };
    screens::tokens(
        frame,
        style,
        &bar.status(),
        &TokensInfo {
            deck,
            decks: shelf.decks(),
            around: decks,
            at,
            places,
            name,
            note,
        },
    );
    for (place, i) in row.into_iter().enumerate() {
        if let Some(art) = i.and_then(|i| set.get(i)) {
            preview(dev, frame, made, place, art)?;
        }
    }
    Ok(())
}

/// Puts one preview on the frame. A deck's token has it in its file; for a
/// single token it is made now.
fn preview(
    dev: &mut Device<'_>,
    frame: &mut Frame<'_>,
    made: &mut Made,
    place: usize,
    art: Art<'_>,
) -> Result<(), &'static str> {
    match art {
        Art::Deck(k) => sd::with_decks(dev.epd.bus(), &mut dev.sd_cs, |files| {
            let name = decks::picture_name(k);
            let at = files
                .len(name.as_str())
                .ok()
                .flatten()
                .and_then(decks::preview_at)
                .ok_or("token not on the card")?;
            files
                .stream(name.as_str(), at, thumb::LEN, |at, b| {
                    gui::preview(frame, place, at, b);
                    Ok(())
                })
                .map_err(|_| "cannot read the token")
        }),
        Art::Shelf(record) => {
            let id = record.payload_generation;
            if let Some(bits) = made.get(id) {
                gui::preview(frame, place, 0, bits);
                return Ok(());
            }
            let mut t = Thumb::new();
            let t = tokens::read_art(
                dev,
                art,
                |h| {
                    let h = x3_proto::payload::TokenHeader::decode(h).map_err(|_| "not a token")?;
                    t.start(&h);
                    Ok(&mut t)
                },
                |t, b| t.feed(b).map_err(|_| "token too long"),
            )?;
            let bits = t.finish().map_err(|_| "token cut short")?;
            gui::preview(frame, place, 0, bits);
            made.keep(id, bits);
            Ok(())
        }
    }
}

/// The Tokens screen from Home. Back leaves.
pub fn screen(dev: &mut Device<'_>, out: &mut Out<'_>, style: &Style<'_>, bar: &crate::home::Bar) {
    let shelf = Shelf::load(dev);
    if shelf.decks() == 0 {
        crate::home::draw(dev, out, true, &|f, style| {
            screens::no_tokens(f, style, &bar.status());
        });
        let _ = dev.next_key(out);
        return;
    }
    rows(dev, out, style, bar, &shelf);
}

/// The two rows, once the card is read. Separate, so the frame is not on the
/// stack before that; and one frame for every screen here, as two do not fit.
#[inline(never)] // owns a frame
fn rows(
    dev: &mut Device<'_>,
    out: &mut Out<'_>,
    style: &Style<'_>,
    bar: &crate::home::Bar,
    shelf: &Shelf,
) {
    let mut buf = [0u8; FRAME_LEN];
    let mut deck = LAST[0].load(Relaxed).min(shelf.decks() - 1);
    let mut at = LAST[1].load(Relaxed);
    let mut full = true;
    let mut made = Made::default();
    loop {
        let open = match shelf.open(dev, deck) {
            Ok(o) => o,
            Err(e) => {
                let _ = writeln!(out, "decks: {e}");
                return;
            }
        };
        let n = shelf.tokens(&open);
        at = at.min(n);
        // Until another deck is chosen.
        loop {
            LAST[0].store(deck, Relaxed);
            LAST[1].store(at, Relaxed);
            show(
                dev, out, style, bar, &mut buf, shelf, &mut made, &open, deck, at, full,
            );
            full = false;
            match dev.next_key(out) {
                Some(b @ (Button::Left | Button::Right)) => {
                    at = roll(at, n + 1, b == Button::Right);
                }
                Some(b @ (Button::Up | Button::Down)) => {
                    deck = roll(deck, shelf.decks(), b == Button::Down);
                    at = 0;
                    break;
                }
                Some(Button::Confirm) if at == n => {
                    reset(dev, out, style, bar, &mut buf, shelf, &open, deck);
                    full = true;
                }
                Some(Button::Confirm) => {
                    let set = shelf.set(&open);
                    if set.get(at).is_some() {
                        match tokens::view(dev, out, style, bar, &mut buf, set, at, false) {
                            Some(i) => at = i,
                            None => return,
                        }
                        full = true;
                    }
                }
                Some(Button::Power) => {}
                Some(Button::Back) | None => return,
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn show(
    dev: &mut Device<'_>,
    out: &mut Out<'_>,
    style: &Style<'_>,
    bar: &crate::home::Bar,
    buf: &mut [u8; FRAME_LEN],
    shelf: &Shelf,
    made: &mut Made,
    open: &Option<Open>,
    deck: usize,
    at: usize,
    full: bool,
) {
    let t = esp_hal::time::Instant::now();
    let mut frame = Frame(buf);
    if let Err(e) = paint(dev, style, bar, &mut frame, shelf, made, open, deck, at) {
        let _ = writeln!(out, "decks: {e}");
    }
    let drawn = t.elapsed().as_millis();
    crate::home::show(dev, out, &frame, full);
    let _ = writeln!(
        out,
        "decks: deck {} token {} (drawn {drawn} ms, total {} ms)",
        deck + 1,
        at + 1,
        t.elapsed().as_millis()
    );
    out.flush();
}

/// Asks, then puts the counts of the whole deck back.
#[allow(clippy::too_many_arguments)]
fn reset(
    dev: &mut Device<'_>,
    out: &mut Out<'_>,
    style: &Style<'_>,
    bar: &crate::home::Bar,
    buf: &mut [u8; FRAME_LEN],
    shelf: &Shelf,
    open: &Option<Open>,
    deck: usize,
) {
    let mut record = [0u8; DECK_LEN];
    if let (Some(l), Some(_)) = (&shelf.list, open) {
        let _ = sd::with_decks(dev.epd.bus(), &mut dev.sd_cs, |files| {
            l.deck(files, deck, &mut record).map_err(|_| "")
        });
    }
    let name = info(&record).map_or(SINGLES, |d| d.name);
    let mut f = Frame(buf);
    screens::reset_counts(&mut f, style, &bar.status(), name);
    crate::home::show(dev, out, &f, true);
    if !dev.confirmed(out) {
        return;
    }
    let r = shelf.set(open).reset_counts(dev);
    let _ = writeln!(out, "decks: counts of {name} reset: {r:?}");
}

/// The `decks` command, for tests without the keys: `decks` says what is on
/// the card, `decks D T` opens the screen at token T of deck D, and with
/// `open` that token; `add` puts one more in play and `clear` resets the deck.
pub fn command(dev: &mut Device<'_>, out: &mut Out<'_>, args: &str) {
    let Some(style) = crate::reader_style() else {
        return;
    };
    let shelf = Shelf::load(dev);
    let mut words = args.split_whitespace();
    let mut number = || words.next().and_then(|w| w.parse::<usize>().ok());
    let (Some(deck), Some(at)) = (number(), number()) else {
        let _ = writeln!(
            out,
            "decks: {} on the card, {} tokens, {} single",
            shelf.lists(),
            shelf.list.map_or(0, |l| l.header.tokens),
            shelf.singles.1
        );
        return;
    };
    if !(1..=shelf.decks()).contains(&deck) {
        let _ = writeln!(out, "decks: there is no deck {deck}");
        return;
    }
    let Ok(open) = shelf.open(dev, deck - 1) else {
        let _ = writeln!(out, "decks: cannot read deck {deck}");
        return;
    };
    let at = at.saturating_sub(1).min(shelf.tokens(&open));
    let bar = crate::home::Bar::read(dev);
    let set = shelf.set(&open);
    match words.next() {
        Some("open") => tokens::view_alone(dev, out, &style, &bar, set, at, false),
        Some("clear") => {
            let r = set.reset_counts(dev);
            let _ = writeln!(out, "decks: counts cleared: {r:?}");
        }
        Some("add") => tokens::test_counts(dev, out, set, at),
        _ => {
            LAST[0].store(deck - 1, Relaxed);
            LAST[1].store(at, Relaxed);
            rows(dev, out, &style, &bar, &shelf);
        }
    }
    let _ = writeln!(
        out,
        "decks: stack {} untouched of {}",
        crate::stack::untouched(),
        crate::stack::size()
    );
}
