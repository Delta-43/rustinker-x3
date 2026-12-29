//! Table state for a token (ADR 033): how many of it are in play and how
//! many +1/+1 counters it carries. The X3 draws both in a strip under the
//! card, and keeps them in `/X3/COUNTS.CFG`.
//!
//! A whole card fills the 528 px width and is 738 px high. The converter
//! centres it, so the card moves up to the top edge (`Fit`) and 54 px are
//! left below it. The companion and the payload do not change.
use crate::{
    font::Font,
    gui,
    reader::{Frame, HEIGHT, STRIDE, Style, WIDTH},
};
use core::fmt::Write;

/// Height of the strip, at the foot of the portrait frame.
pub const STRIP_H: usize = 54;
/// Highest count of either kind.
pub const MAX: u8 = 99;
/// Most lines kept: a deck has 40 tokens, the picture shelf 20 items.
pub const MAX_LINES: usize = 40;
/// Longest file, one per deck and one for single tokens: 48 for the item, two counts, two spaces and a newline.
pub const FILE_LEN: usize = MAX_LINES * (48 + 2 + 2 + 3);

/// Tokens have a strip, other pictures do not. The companion names tokens
/// `t-…` and images `i-…` (PROTOCOL.md A.1).
pub fn is_token(item: &str) -> bool {
    item.starts_with("t-")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tally {
    /// Tokens in play, 1 to `MAX`.
    pub tokens: u8,
    /// +1/+1 counters, 0 to `MAX`.
    pub counters: u8,
}

impl Default for Tally {
    fn default() -> Self {
        Self {
            tokens: 1,
            counters: 0,
        }
    }
}

/// The number the side keys change.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Field {
    Tokens,
    #[default]
    Counters,
}

impl Field {
    pub fn other(self) -> Self {
        match self {
            Self::Tokens => Self::Counters,
            Self::Counters => Self::Tokens,
        }
    }
}

impl Tally {
    /// One more or one fewer; stops at the ends.
    pub fn step(&mut self, field: Field, up: bool) {
        let (n, min) = match field {
            Field::Tokens => (&mut self.tokens, 1),
            Field::Counters => (&mut self.counters, 0),
        };
        *n = if up {
            n.saturating_add(1).min(MAX)
        } else {
            n.saturating_sub(1).max(min)
        };
    }

    fn valid(&self) -> bool {
        (1..=MAX).contains(&self.tokens) && self.counters <= MAX
    }
}

/// One `item tokens counters` line. Anything else is `None`.
fn line(s: &str) -> Option<(&str, Tally)> {
    let mut f = s.split(' ');
    let item = x3_proto::item_id(f.next()?).ok()?;
    let mut number = || {
        let s = f.next()?;
        // `parse` alone would also take a "+".
        s.bytes().all(|b| b.is_ascii_digit()).then_some(())?;
        s.parse().ok()
    };
    let t = Tally {
        tokens: number()?,
        counters: number()?,
    };
    (f.next().is_none() && t.valid()).then_some((item, t))
}

/// The counts kept for `item`; 1 token and no counters if there are none.
/// Bad lines are skipped, and so is a last line cut short by a power cut.
pub fn find(file: &[u8], item: &str) -> Tally {
    file.split_inclusive(|&b| b == b'\n')
        .filter_map(|l| core::str::from_utf8(l.strip_suffix(b"\n")?).ok())
        .filter_map(line)
        .find(|(i, _)| *i == item)
        .map_or_else(Tally::default, |(_, t)| t)
}

struct Lines<'a>(&'a mut [u8; FILE_LEN], usize);
impl Write for Lines<'_> {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let to = self
            .0
            .get_mut(self.1..self.1 + s.len())
            .ok_or(core::fmt::Error)?;
        to.copy_from_slice(s.as_bytes());
        self.1 += s.len();
        Ok(())
    }
}

/// The file with `item` set to `tally`, keeping only `on_card` items (so
/// deleted tokens do not pile up) and leaving out untouched counts.
/// Returns the length written to `out`.
pub fn update<'a>(
    file: &[u8],
    item: &str,
    tally: Tally,
    on_card: impl Iterator<Item = &'a str>,
    out: &mut [u8; FILE_LEN],
) -> usize {
    let mut w = Lines(out, 0);
    for i in on_card.take(MAX_LINES) {
        let t = if i == item { tally } else { find(file, i) };
        if t != Tally::default() {
            let _ = writeln!(w, "{i} {} {}", t.tokens, t.counters);
        }
    }
    w.1
}

/// Where a card sits in a decoded base frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fit {
    /// Rows to move the card up so it touches the top edge.
    pub lift: usize,
}

impl Fit {
    /// Reads the blank rows above and below the card. `None` if the strip
    /// would cover part of it (an old picture that fills the screen).
    pub fn of(base: &Frame<'_>) -> Option<Self> {
        let inked = |row: &&[u8]| row.iter().any(|&b| b != 0xFF);
        let rows = || base.0.as_chunks::<STRIDE>().0.iter().map(|r| &r[..]);
        let top = rows().position(|r| inked(&r))?;
        let below = rows().rev().position(|r| inked(&r))?;
        (top + below >= STRIP_H).then_some(Self { lift: top })
    }

    /// Moves a frame that was decoded without a lift.
    pub fn apply(&self, frame: &mut Frame<'_>) {
        let from = self.lift * STRIDE;
        frame.0.copy_within(from.., 0);
        let end = frame.0.len() - from;
        frame.0[end..].fill(0xFF);
    }
}

/// Draws the strip: tokens on the left, counters on the right, and a bar
/// under the number the side keys change. Only the strip is touched.
pub fn strip(
    frame: &mut Frame<'_>,
    style: &Style<'_>,
    digits: &Font<'_>,
    tally: Tally,
    field: Field,
) {
    let (w, h) = (WIDTH as i32, HEIGHT as i32);
    let top = h - STRIP_H as i32;
    gui::fill(frame, 0, top, w, h - top, false);
    let baseline = top + 41;
    for (x, label, n, on) in [
        (0, "Tokens", tally.tokens, field == Field::Tokens),
        (w / 2, "+1/+1", tally.counters, field == Field::Counters),
    ] {
        let mut b = [0u8; 3];
        let n = number(n, &mut b);
        let gap = 14;
        let wide = gui::text_width(&style.heading, label) + gap + gui::text_width(digits, n);
        let x = x + (w / 2 - wide) / 2;
        let at = x + gui::text(frame, &style.heading, x, baseline, label, true) + gap;
        gui::text(frame, digits, at, baseline, n, true);
        if on {
            gui::fill(frame, x, h - 8, wide, 4, true);
        }
    }
}

fn number(n: u8, b: &mut [u8; 3]) -> &str {
    let mut at = b.len();
    let mut n = n;
    loop {
        at -= 1;
        b[at] = b'0' + n % 10;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    core::str::from_utf8(&b[at..]).unwrap_or("")
}
