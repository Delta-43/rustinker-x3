//! The reader: its fonts, and the loop that turns an article's pages.
extern crate alloc;

use crate::{
    app::{Device, ensure_epd},
    capture, sd,
    serial::Out,
};
use core::fmt::Write;
use esp_hal::time::Instant;
use x3_core::{
    buttons::Button,
    font::Font,
    reader::{FRAME_LEN, Frame, Style},
    window::Window,
};

static BODY_FONT: &[u8] = include_bytes!("../../../assets/fonts/literata-regular-24.x3f");
static HEADING_FONT: &[u8] = include_bytes!("../../../assets/fonts/literata-bold-28.x3f");
/// A full refresh every this many page turns clears fast-refresh ghosting.
const FULL_EVERY: u32 = 10;

/// The reader's fonts and margins (ADR 020).
pub fn reader_style() -> Option<Style<'static>> {
    Some(Style {
        body: Font::parse(BODY_FONT).ok()?,
        heading: Font::parse(HEADING_FONT).ok()?,
        margin_x: 20,
        margin_top: 24,
        margin_bottom: 48,
    })
}

/// An article's text on the card: `len` bytes of `key`, from byte `start`.
pub struct Text {
    pub key: x3_core::storage::FileKey,
    pub start: usize,
    pub len: usize,
}

/// The reader's window source: reads go to the card when needed.
struct Src<'x, 'd> {
    dev: &'x mut Device<'d>,
    text: &'x Text,
}

impl x3_core::window::Source for Src<'_, '_> {
    fn len(&self) -> usize {
        self.text.len
    }

    fn read(&mut self, at: usize, out: &mut [u8]) -> Result<usize, x3_core::Error> {
        use x3_core::storage::Store;
        let Text { key, start, len } = *self.text;
        let n = out.len().min(len.saturating_sub(at));
        if n == 0 {
            return Ok(0);
        }
        sd::with_data(self.dev.epd.bus(), &mut self.dev.sd_cs, |s| {
            s.read(key, start + at, &mut out[..n])
                .map_err(|_| "read failed")
        })
        .map_err(|_| x3_core::Error::Storage)
    }
}

/// The reader's text window (ADR 027): longer articles are read from the
/// card a window at a time. These are the sizes to try, largest first. The
/// window comes from the heap: the radio uses it only during a Receive, so
/// while reading it is idle, and taking the window from it leaves the reader
/// ~48 KB more stack (audit, 2026-11-02: 9.8 KB left with the window on the
/// stack).
const WINDOWS: [usize; 3] = [48 * 1024, 32 * 1024, 16 * 1024];

/// Shows `text` from `start`: Right/Down next page, Left/Up previous,
/// Confirm full refresh, Back (or any serial input) leaves. Returns the
/// offset of the page on screen when leaving, `None` on a display or read
/// error. Prints per-turn timings.
pub fn page_loop(
    dev: &mut Device<'_>,
    out: &mut Out<'_>,
    buf: &mut [u8; FRAME_LEN],
    text: &Text,
    style: &Style<'_>,
    start: usize,
) -> Option<usize> {
    let style = *style;
    let total = text.len;
    // Never panics on a full or fragmented heap: try smaller windows.
    let mut window_buf = alloc::vec::Vec::new();
    for size in WINDOWS {
        if window_buf.try_reserve_exact(size).is_ok() {
            window_buf.resize(size, 0u8);
            break;
        }
    }
    if window_buf.is_empty() {
        let _ = writeln!(out, "read: no memory for the text window");
        return None;
    }
    let _ = writeln!(out, "read: window {} KB", window_buf.len() / 1024);
    let mut window = match Window::new(&mut window_buf, total) {
        Ok(w) => w,
        Err(e) => {
            let _ = writeln!(out, "read: {e:?}");
            return None;
        }
    };
    let mut frame = Frame(buf);
    let mut offset = match window.settle(&mut Src { dev, text }, start) {
        Ok(o) => o,
        Err(e) => {
            let _ = writeln!(out, "read: bad text {e:?}");
            return None;
        }
    };
    let mut turns = 0u32;
    let mut full = true;
    let _ = writeln!(
        out,
        "read: {total} bytes; Right/Down next, Left/Up back, Confirm full refresh, Back exits"
    );
    out.flush();
    loop {
        // Draw the page at `offset`.
        let t0 = Instant::now();
        let base = window.base();
        let next = match window.render(&mut Src { dev, text }, &mut frame, &style, offset) {
            Ok(n) => n,
            Err(e) => {
                let _ = writeln!(out, "read: render {e:?}");
                return None;
            }
        };
        let render_ms = t0.elapsed().as_millis();
        if window.base() != base {
            let _ = writeln!(out, "read: window moved to {}", window.base());
        }
        // The controller may have gone to deep sleep while idle.
        if !ensure_epd(dev, out) {
            return None;
        }
        capture::send(out, "bw", &frame);
        let r = if full {
            dev.epd.full(&frame)
        } else {
            dev.epd.turn(&frame)
        };
        let _ = writeln!(
            out,
            "read: page at {offset}/{total} ({}): render {render_ms} ms, panel {r:?}",
            if full { "full" } else { "fast" }
        );
        out.flush();
        if r.is_err() {
            return None;
        }
        full = false;
        // Wait for a page-turn key.
        let target = loop {
            match dev.next_key(out) {
                Some(Button::Right | Button::Down) if next < total => {
                    turns += 1;
                    break Some(next);
                }
                Some(Button::Left | Button::Up) if offset > 0 => {
                    let t = Instant::now();
                    let p = match window.previous(&mut Src { dev, text }, &style, offset) {
                        Ok(p) => p,
                        Err(e) => {
                            let _ = writeln!(out, "read: previous {e:?}");
                            return None;
                        }
                    };
                    let _ = writeln!(
                        out,
                        "read: previous page found in {} ms",
                        t.elapsed().as_millis()
                    );
                    turns += 1;
                    break Some(p);
                }
                Some(Button::Confirm) => {
                    full = true;
                    break Some(offset);
                }
                None | Some(Button::Back) => break None,
                _ => {}
            }
        };
        let Some(t) = target else {
            let _ = writeln!(out, "read: done after {turns} turns");
            // Leaving from the last page means the article is finished: save
            // the end of the text, so the library shows "read" and eviction
            // can take it first (ADR 023). Opening it again starts over.
            return Some(if next >= total { total } else { offset });
        };
        if t != offset && turns.is_multiple_of(FULL_EVERY) {
            full = true;
        }
        offset = t;
    }
}
