//! Small black-and-white previews of tokens (ADR 034), made on the device
//! from the four-grey `tk1` as it streams past, so nothing extra is sent.
use crate::{
    Error,
    reader::{HEIGHT as FRAME_H, WIDTH as FRAME_W},
};
use x3_proto::payload::TokenHeader;

pub const WIDTH: usize = 240;
pub const HEIGHT: usize = 336;
pub const STRIDE: usize = WIDTH / 8;
/// Preview bytes: rows, MSB first, set bit = white, as in `reader::Frame`.
pub const LEN: usize = STRIDE * HEIGHT;
/// The rows a whole card fills in the portrait frame (ADR 033).
const CARD_TOP: usize = 27;
const CARD_H: usize = 738;

/// Averages the grey pixels under each preview pixel, then spreads the
/// rounding error to its neighbours. Lines run across the card, or down it
/// for a landscape token, in payload order. About 14 KB: keep one, reuse it.
pub struct Thumb {
    width: usize,
    landscape: bool,
    bpp: usize,
    at: usize,
    /// Column in the payload row of the next pixel, and that row.
    x: usize,
    y: usize,
    pixels: usize,
    line: usize,
    /// The preview pixel under each column of a payload row, worked out once:
    /// the loop over 418,000 pixels only looks it up. `HEIGHT` is outside the
    /// card, a cell that is never drawn.
    cells: [u16; FRAME_H],
    /// How many columns each preview pixel gets, and rows seen in this line.
    across: [u8; HEIGHT + 1],
    rows: u16,
    sum: [u16; HEIGHT + 1],
    /// Error carried into this line and the next, one cell of margin each side.
    carry: [[i16; HEIGHT + 2]; 2],
    bits: [u8; LEN],
}

/// The preview row of a portrait row, `None` outside the card.
fn down(y: usize) -> Option<usize> {
    (CARD_TOP..CARD_TOP + CARD_H)
        .contains(&y)
        .then(|| (y - CARD_TOP) * HEIGHT / CARD_H)
}

const NO_LINE: usize = usize::MAX;

impl Default for Thumb {
    fn default() -> Self {
        Self::new()
    }
}

impl Thumb {
    pub const fn new() -> Self {
        Self {
            width: 1,
            landscape: false,
            bpp: 2,
            at: 0,
            x: 0,
            y: 0,
            pixels: 0,
            line: NO_LINE,
            cells: [0; FRAME_H],
            across: [0; HEIGHT + 1],
            rows: 0,
            sum: [0; HEIGHT + 1],
            carry: [[0; HEIGHT + 2]; 2],
            bits: [0xFF; LEN],
        }
    }

    pub fn start(&mut self, header: &TokenHeader) {
        self.width = header.width.into();
        self.landscape = header.width > header.height;
        self.bpp = header.bpp.into();
        (self.at, self.x, self.y) = (0, 0, 0);
        self.pixels = self.width * usize::from(header.height);
        self.line = NO_LINE;
        self.rows = 0;
        self.sum.fill(0);
        self.across.fill(0);
        for (x, c) in self.cells.iter_mut().enumerate().take(self.width) {
            let cell = if self.landscape {
                down(x).unwrap_or(HEIGHT)
            } else {
                x * WIDTH / FRAME_W
            };
            *c = cell as u16;
            self.across[cell] = self.across[cell].saturating_add(1);
        }
        self.carry = [[0; HEIGHT + 2]; 2];
        self.bits.fill(0xFF);
    }

    /// The next pixel bytes, in any pieces.
    pub fn feed(&mut self, bytes: &[u8]) -> Result<(), Error> {
        let per = 8 / self.bpp;
        if bytes.len() * per > self.pixels - self.at {
            return Err(Error::TooLarge);
        }
        let (bpp, scale) = (self.bpp, if self.bpp == 1 { 3 } else { 1 });
        let mask = (1u8 << bpp) - 1;
        let mut drawn = self.enter();
        for &b in bytes {
            let mut b = b;
            for _ in 0..per {
                b = b.rotate_left(bpp as u32);
                if drawn {
                    self.sum[usize::from(self.cells[self.x])] += u16::from(b & mask) * scale;
                }
                self.x += 1;
                if self.x == self.width {
                    self.rows += u16::from(drawn);
                    (self.x, self.y) = (0, self.y + 1);
                    drawn = self.enter();
                }
            }
        }
        self.at += bytes.len() * per;
        Ok(())
    }

    /// Finds the preview line of the payload row that comes next, and draws
    /// the line before it if that is complete. False: outside the card.
    fn enter(&mut self) -> bool {
        let line = if self.y * self.width >= self.pixels {
            None
        } else if self.landscape {
            Some((FRAME_W - 1 - self.y) * WIDTH / FRAME_W)
        } else {
            down(self.y)
        };
        let Some(line) = line else { return false };
        if line != self.line {
            self.flush();
            self.line = line;
        }
        true
    }

    fn flush(&mut self) {
        if self.line == NO_LINE {
            return;
        }
        let cells = if self.landscape { HEIGHT } else { WIDTH };
        for i in 0..cells {
            let count = i32::from(self.across[i]) * i32::from(self.rows);
            let mean = i32::from(self.sum[i]) * 85 / count.max(1);
            // A little more contrast than the greys have, so names stay sharp.
            let v = (mean - 128) * 5 / 4 + 128 + i32::from(self.carry[0][i + 1]);
            let white = v >= 128;
            if !white {
                let (x, y) = if self.landscape {
                    (self.line, i)
                } else {
                    (i, self.line)
                };
                self.bits[y * STRIDE + x / 8] &= !(0x80 >> (x % 8));
            }
            // Floyd and Steinberg's weights, over 16.
            let e = (v - if white { 255 } else { 0 }).clamp(-255, 255) as i16;
            self.carry[0][i + 2] += e * 7 / 16;
            self.carry[1][i] += e * 3 / 16;
            self.carry[1][i + 1] += e * 5 / 16;
            self.carry[1][i + 2] += e / 16;
        }
        self.carry[0] = self.carry[1];
        self.carry[1].fill(0);
        self.sum.fill(0);
        self.rows = 0;
        self.line = NO_LINE;
    }

    /// The preview, once every pixel has been fed.
    pub fn finish(&mut self) -> Result<&[u8; LEN], Error> {
        if self.at != self.pixels || self.pixels == 0 {
            return Err(Error::Corrupt);
        }
        self.flush();
        Ok(&self.bits)
    }
}
