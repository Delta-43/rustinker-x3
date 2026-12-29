//! The screens the device draws, as pictures, with its own fonts and layout.
pub mod disk;
pub mod receive;
use image::{GrayImage, Luma};
use x3_core::{
    Error,
    bitmap::{HEIGHT, WIDTH},
};

/// Original geometric test card; no third-party art.
pub fn token(bpp: u8) -> Result<GrayImage, Error> {
    let mut grey = vec![0; WIDTH * HEIGHT];
    for y in 0..HEIGHT {
        for x in 0..WIDTH {
            let inside = (x as i32 - 396).pow(2) + (y as i32 - 264).pow(2) < 180 * 180;
            grey[y * WIDTH + x] = if inside {
                ((x * 255) / (WIDTH - 1)) as u8
            } else if (x / 32 + y / 32) % 2 == 0 {
                235
            } else {
                30
            };
        }
    }
    let mut samples = vec![0; grey.len()];
    x3_core::bitmap::dither(&grey, WIDTH, bpp, &mut samples)?;
    let max = (1u8 << bpp) - 1;
    let image = GrayImage::from_fn(WIDTH as u32, HEIGHT as u32, |x, y| {
        Luma([samples[y as usize * WIDTH + x as usize] * (255 / max)])
    });
    Ok(image)
}

/// The count strip's digits (ADR 033).
pub static DIGIT_FONT: &[u8] = include_bytes!("../../../assets/fonts/literata-bold-46-digits.x3f");
/// Device fonts and style for reader (ADR 020).
pub static BODY_FONT: &[u8] = include_bytes!("../../../assets/fonts/literata-regular-24.x3f");
pub static HEADING_FONT: &[u8] = include_bytes!("../../../assets/fonts/literata-bold-28.x3f");

pub fn reader_style() -> Result<x3_core::reader::Style<'static>, Error> {
    Ok(x3_core::reader::Style {
        body: x3_core::font::Font::parse(BODY_FONT)?,
        heading: x3_core::font::Font::parse(HEADING_FONT)?,
        margin_x: 20,
        margin_top: 24,
        margin_bottom: 48,
    })
}

/// A sample with the companion's soft hyphens (U+00AD) already inserted.
pub const READER_SAMPLE: &str = "# Czytanie bez telefonu\n\nZażółć gęślą jaźń. Pchnąć w\u{a0}tę łódź jeża lub ośm skrzyń fig. „Cytat w\u{a0}cudzysłowie” – oraz myślnik… i\u{a0}wielokropek.\n\nTo jest przy\u{ad}kła\u{ad}do\u{ad}wy ar\u{ad}ty\u{ad}kuł za\u{ad}pi\u{ad}sa\u{ad}ny na kar\u{ad}cie pa\u{ad}mię\u{ad}ci. Stro\u{ad}ny za\u{ad}cho\u{ad}wu\u{ad}ją pol\u{ad}skie li\u{ad}te\u{ad}ry i\u{a0}moż\u{ad}na je czy\u{ad}tać bez po\u{ad}łą\u{ad}cze\u{ad}nia z\u{a0}sie\u{ad}cią, na\u{ad}wet gdy te\u{ad}le\u{ad}fon le\u{ad}ży w\u{a0}dru\u{ad}gim po\u{ad}ko\u{ad}ju.\n\n# A quiet afternoon\n\nThe e-ink screen keeps its im\u{ad}age while the de\u{ad}vice sleeps. Jus\u{ad}ti\u{ad}fied text fills each line to the right mar\u{ad}gin, and the last line of a para\u{ad}graph stays ragged. This sam\u{ad}ple con\u{ad}tains orig\u{ad}i\u{ad}nal text and no card art.\n\nUn\u{ad}sup\u{ad}port\u{ad}ed sym\u{ad}bols fall back: 😀.\n";

/// Where every page of `text` starts, as the device breaks it.
pub fn reader_pages(text: &str) -> Result<Vec<usize>, Error> {
    let style = reader_style()?;
    let mut pages = vec![0];
    let mut at = 0;
    loop {
        let next = x3_core::reader::next_page(text, &style, at)?;
        if next <= at || next >= text.len() {
            return Ok(pages);
        }
        pages.push(next);
        at = next;
    }
}
/// One portrait reader page as a 528×792 image, and the next page's offset.
pub fn reader_page(text: &str, offset: usize) -> Result<(GrayImage, usize), Error> {
    use x3_core::reader::{FRAME_LEN, Frame, HEIGHT as H, WIDTH as W, render_page};
    let style = reader_style()?;
    let mut buf = vec![0u8; FRAME_LEN];
    let buf: &mut [u8; FRAME_LEN] = buf.as_mut_slice().try_into().map_err(|_| Error::Invalid)?;
    let mut frame = Frame(buf);
    let next = render_page(&mut frame, text, &style, offset)?;
    let mut img = GrayImage::new(W as u32, H as u32);
    for y in 0..H {
        for x in 0..W {
            img.put_pixel(
                x as u32,
                y as u32,
                Luma([if frame.is_ink(x, y) { 0 } else { 255 }]),
            );
        }
    }
    Ok((img, next))
}

/// A token as the device first shows it (ADR 033): the card at the top edge
/// and the counts below, or the bare picture if there is no room for them.
/// A landscape token comes upright, with the counts at its side.
pub fn token_screen(payload: &[u8]) -> Result<GrayImage, Error> {
    use x3_core::{
        reader::{FRAME_LEN, Frame, HEIGHT as H, WIDTH as W},
        tally::{Field, Fit, Tally, strip},
        token::{BASE, Decoder, HEADER_LEN, HIGH, LOW},
    };
    let plain = x3_tools::token_preview(payload).map_err(|_| Error::Invalid)?;
    let (head, body) = payload.split_at(HEADER_LEN);
    let plane = |mask, lift| {
        let mut buf = Box::new([0u8; FRAME_LEN]);
        let mut frame = Frame(&mut buf);
        frame.clear();
        let mut d = Decoder::new(head, mask)?.lifted(lift);
        d.feed(&mut frame, body)?;
        Ok::<_, Error>((buf, d.landscape(), d.header().bpp))
    };
    let (mut base, landscape, bpp) = plane(BASE, 0)?;
    let mut base = Frame(&mut base);
    let Some(fit) = Fit::of(&base).filter(|_| bpp == 2) else {
        return Ok(plain);
    };
    fit.apply(&mut base);
    let digits = x3_core::font::Font::parse(DIGIT_FONT).map_err(|_| Error::Invalid)?;
    strip(
        &mut base,
        &reader_style()?,
        &digits,
        Tally::default(),
        Field::default(),
    );
    let (mut low, mut high) = (plane(LOW, fit.lift)?.0, plane(HIGH, fit.lift)?.0);
    let (low, high) = (Frame(&mut low), Frame(&mut high));
    let screen = GrayImage::from_fn(W as u32, H as u32, |x, y| {
        let at = (x as usize, y as usize);
        Luma([
            match (
                base.is_ink(at.0, at.1),
                high.is_ink(at.0, at.1),
                low.is_ink(at.0, at.1),
            ) {
                (false, ..) => 255,
                (_, false, _) => 0,
                (_, _, true) => 85,
                (_, _, false) => 170,
            },
        ])
    });
    Ok(if landscape {
        image::imageops::rotate270(&screen)
    } else {
        screen
    })
}

/// Every device GUI screen as a 528×792 image, with sample data.
pub fn gui_screens() -> Result<Vec<(&'static str, GrayImage)>, Error> {
    use x3_core::gui::{self, Keys, Status};
    use x3_core::reader::{FRAME_LEN, Frame, HEIGHT as H, WIDTH as W};
    let style = reader_style()?;
    let st = Status {
        clock: "14:07",
        battery: 82,
    };
    let mut out = Vec::new();
    let mut shoot = |name: &'static str, draw: &dyn Fn(&mut Frame<'_>)| {
        let mut buf = vec![0u8; FRAME_LEN];
        let buf: &mut [u8; FRAME_LEN] = buf.as_mut_slice().try_into().expect("frame length");
        let mut frame = Frame(buf);
        draw(&mut frame);
        let mut img = GrayImage::new(W as u32, H as u32);
        for y in 0..H {
            for x in 0..W {
                let v = if frame.is_ink(x, y) { 0 } else { 255 };
                img.put_pixel(x as u32, y as u32, Luma([v]));
            }
        }
        out.push((name, img));
    };
    // Sample data; the wording and layout come from x3_core::screens, the
    // same code the firmware draws with.
    use x3_core::library::Progress;
    use x3_core::rtc::DateTime;
    use x3_core::screens::{
        self, AboutInfo, DeviceInfo, HomeHero, HomeInfo, ReceiveDone, WifiSummary,
    };
    let home = HomeInfo {
        card: true,
        articles: 5,
        decks: 3,
        tokens: 31,
        pictures: 6,
        last_receive: Some(DateTime {
            year: 2026,
            month: 10,
            day: 31,
            hour: 14,
            minute: 2,
            second: 0,
        }),
        today: Some((2026, 10, 31)),
        battery: 82,
        hero: Some(HomeHero {
            title: "AGENTS.md: how agents work on this repo",
            percent: 57,
        }),
    };
    shoot("gui-home", &|f| screens::home(f, &style, &st, &home, 0));
    shoot("gui-home-tile", &|f| {
        screens::home(f, &style, &st, &home, 1)
    });
    let empty = HomeInfo {
        card: false,
        hero: None,
        last_receive: None,
        ..home
    };
    let low = Status { battery: 12, ..st };
    shoot("gui-home-empty", &|f| {
        screens::home(f, &style, &low, &empty, 3)
    });
    let library: [(&str, Progress); 10] = [
        ("Czytanie bez telefonu", Progress::New),
        (
            "AGENTS.md: how agents work on this repo",
            Progress::Percent(57),
        ),
        (
            "A very long article title that must be cut with an ellipsis",
            Progress::New,
        ),
        ("Zażółć gęślą jaźń", Progress::Read),
        ("Short", Progress::New),
        ("Another article", Progress::Percent(12)),
        ("One more", Progress::New),
        ("And one more", Progress::Read),
        ("Ninth", Progress::New),
        ("Tenth", Progress::New),
    ];
    let titles: Vec<&str> = library.iter().map(|(t, _)| *t).collect();
    let progress: Vec<Progress> = library.iter().map(|(_, p)| *p).collect();
    shoot("gui-library", &|f| {
        screens::library(f, &style, &st, &titles, &progress, 1);
    });
    shoot("gui-library-page2", &|f| {
        screens::library(f, &style, &st, &titles, &progress, 9);
    });
    shoot("gui-library-empty", &|f| {
        screens::library(f, &style, &st, &[], &[], 0);
    });
    let ids = [
        "i-harbour-at-dusk-0123456789ab",
        "i-boarding-pass-0123456789ab",
        "i-0123456789abcdef0123456789abcdef",
    ];
    shoot("gui-pictures", &|f| {
        screens::pictures(f, &style, &st, &ids, 1)
    });
    use screens::{DeckInfo, TokensInfo};
    use x3_core::gui::Place;
    let deck = |name, tokens, source| {
        Some(DeckInfo {
            name,
            tokens,
            source,
        })
    };
    let tokens = TokensInfo {
        deck: 1,
        decks: 3,
        around: [
            deck("Winota: Snowball Stax", 24, "Archidekt"),
            deck("Counter Intelligence", 7, "Moxfield"),
            deck("Single tokens", 2, "sent one by one"),
        ],
        at: 2,
        places: [Place::Picture; 3],
        name: "Golem",
        note: "3/3",
    };
    // Plain greys stand in for the cards; no third-party art.
    let mut previews = Vec::new();
    for grey in [0xFFu8, 0x9A, 0x55] {
        let mut t = Box::new(x3_core::thumb::Thumb::new());
        t.start(&x3_proto::payload::TokenHeader {
            bpp: 2,
            width: W as u16,
            height: H as u16,
            crc: 0,
        });
        for y in 0..H {
            let black = !(57..735).contains(&y);
            let mut row = [if black { 0 } else { grey }; W / 4];
            row[..7].fill(0);
            row[W / 4 - 7..].fill(0);
            t.feed(&row).expect("one frame");
        }
        previews.push(*t.finish().expect("one frame"));
    }
    shoot("gui-tokens", &|f| {
        screens::tokens(f, &style, &st, &tokens);
        for (i, p) in previews.iter().enumerate() {
            gui::preview(f, i, 0, p);
        }
    });
    shoot("gui-tokens-reset", &|f| {
        let t = TokensInfo {
            at: 7,
            places: [Place::Picture, Place::Reset, Place::Missing],
            ..tokens
        };
        screens::tokens(f, &style, &st, &t);
        gui::preview(f, 0, 0, &previews[0]);
    });
    shoot("gui-tokens-empty", &|f| screens::no_tokens(f, &style, &st));
    shoot("gui-reset-counts", &|f| {
        screens::reset_counts(f, &style, &st, "Counter Intelligence")
    });
    let device = DeviceInfo {
        wifi: WifiSummary::Chosen("My iPhone"),
        articles: 3,
        pictures: 20,
        firmware: "0.1.0",
        battery: 82,
    };
    shoot("gui-device", &|f| {
        screens::device(f, &style, &st, &device, 0)
    });
    let nets = ["Home network", "My iPhone"];
    shoot("gui-wifi", &|f| {
        screens::wifi(f, &style, &st, &nets, Some(1), 2);
    });
    let about = AboutInfo {
        firmware: "0.1.0",
        battery: Some(82),
        millivolts: Some(4120),
        clock: Some(DateTime {
            year: 2026,
            month: 10,
            day: 31,
            hour: 14,
            minute: 7,
            second: 0,
        }),
        articles: 3,
        tokens: 31,
        pictures: 6,
        stack_free: 59 * 1024,
    };
    shoot("gui-about", &|f| screens::about(f, &style, &st, &about));
    shoot("gui-storage", &|f| {
        screens::storage(f, &style, &st, 3, 31, 6)
    });
    shoot("gui-delete-everything", &|f| {
        screens::delete_everything(f, &style, &st, 3, 31, 6);
    });
    let done = ReceiveDone {
        new: 1,
        deleted: 0,
        rejected: 1,
        deck_tokens: 7,
        deck_left: 0,
        made_room: 1,
        network: "My iPhone",
        route: "Internet (signed)",
        took: "3.9 s",
        charge_used: Some("0.071 mAh"),
        battery: "100% (4307 mV)",
    };
    shoot("gui-receive-done", &|f| {
        screens::receive_done(f, &style, &st, &done);
    });
    shoot("gui-receive-failed", &|f| {
        screens::receive_failed(
            f,
            &style,
            &st,
            "Cannot reach the companion.",
            "Home network",
        );
    });
    shoot("gui-switch", &|f| screens::confirm_switch(f, &style, &st));
    shoot("gui-no-card", &|f| screens::no_card(f, &style, &st));
    shoot("gui-sleep-set", &|f| {
        screens::sleep_picture_set(f, &style, &st, true)
    });
    // A plain frame stands in for the card; no third-party art.
    let digits = x3_core::font::Font::parse(DIGIT_FONT)?;
    shoot("gui-token-strip", &|f| {
        use x3_core::tally::{Field, STRIP_H, Tally, strip};
        f.clear();
        let h = (H - STRIP_H) as i32;
        gui::fill(f, 0, 0, W as i32, h, true);
        gui::fill(f, 20, 20, W as i32 - 40, h - 40, false);
        let tally = Tally {
            tokens: 3,
            counters: 12,
        };
        strip(f, &style, &digits, tally, Field::Counters);
    });
    shoot("gui-wifi-setup", &|f| {
        gui::wifi_setup(
            f,
            &style,
            &st,
            "X3-setup-4k7q",
            "m3x9tz4hpc",
            "WIFI:T:WPA;S:X3-setup-4k7q;P:m3x9tz4hpc;;",
            Keys::BACK,
        );
    });
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn golden(name: &str, actual: GrayImage) {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/golden")
            .join(name);
        let expected = image::open(path).unwrap().to_luma8();
        assert_eq!(actual, expected);
    }
    /// The review PNGs in samples/gui are what the code draws now. If this
    /// fails, run `cargo run -p sim -- gui` and look at the changes.
    #[test]
    fn gui_samples_up_to_date() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../samples/gui");
        let screens = gui_screens().unwrap();
        for (name, actual) in &screens {
            let path = dir.join(format!("{name}.png"));
            let expected = image::open(&path)
                .unwrap_or_else(|e| panic!("{}: {e}", path.display()))
                .to_luma8();
            assert!(actual == &expected, "{name}.png is out of date");
        }
        let on_disk = std::fs::read_dir(&dir).unwrap().count();
        assert_eq!(on_disk, screens.len(), "stale PNGs in samples/gui");
    }
    #[test]
    fn token_golden() {
        golden("token-1.png", token(1).unwrap());
        golden("token-2.png", token(2).unwrap());
    }
    #[test]
    fn reader_golden() {
        // Chosen on the panel, 2026-10-27 (24/28 px, ADR 020).
        let (frame, next) = reader_page(READER_SAMPLE, 0).unwrap();
        assert_eq!(next, READER_SAMPLE.len(), "the sample fits one page");
        golden("reader-1.png", frame);
    }
    #[test]
    fn polish_glyphs_are_distinct() {
        let (a, _) = reader_page("ą ć ę ł ń ó ś ź ż", 0).unwrap();
        let (b, _) = reader_page("a c e l n o s z z", 0).unwrap();
        assert_ne!(a, b);
    }
    #[test]
    fn pages_follow_on() {
        let long = [READER_SAMPLE; 3].join("\n\n");
        let pages = reader_pages(&long).unwrap();
        assert!(pages.len() > 1);
        for (n, start) in pages.iter().enumerate() {
            let (_, next) = reader_page(&long, *start).unwrap();
            assert_eq!(next, *pages.get(n + 1).unwrap_or(&long.len()));
        }
        assert_eq!(reader_pages("").unwrap(), [0]);
    }
}

#[cfg(test)]
mod token_screen_tests {
    use super::*;
    use x3_core::tally::STRIP_H;

    /// A card with a mark in one corner, so a wrong turn shows.
    fn card(w: u32, h: u32) -> Vec<u8> {
        let card = GrayImage::from_fn(w, h, |x, y| {
            Luma([if x < w / 4 && y < h / 4 {
                0
            } else {
                (x * 200 / w) as u8 + 40
            }])
        });
        let mut png = std::io::Cursor::new(Vec::new());
        card.write_to(&mut png, image::ImageFormat::Png).unwrap();
        x3_tools::token(
            &png.into_inner(),
            x3_tools::Fit::Contain,
            x3_tools::Orientation::Auto,
        )
        .unwrap()
    }

    #[test]
    fn a_token_moves_to_the_edge_and_keeps_every_pixel() {
        for (w, h) in [(745, 1040), (1040, 745)] {
            let payload = card(w, h);
            let plain = x3_tools::token_preview(&payload).unwrap();
            let screen = token_screen(&payload).unwrap();
            assert_eq!(screen.dimensions(), plain.dimensions());
            // Turned back to the way the device holds it, the card is at the
            // top and only the blank rows above it are gone.
            let hold = |i: &GrayImage| {
                if w > h {
                    image::imageops::rotate90(i)
                } else {
                    i.clone()
                }
            };
            let (plain, screen) = (hold(&plain), hold(&screen));
            let blank = |i: &GrayImage, y| (0..i.width()).all(|x| i.get_pixel(x, y)[0] == 255);
            let lift = (0..plain.height()).find(|&y| !blank(&plain, y)).unwrap();
            assert!(lift > 0 && !blank(&screen, 0));
            for y in 0..screen.height() - STRIP_H as u32 {
                for x in 0..screen.width() {
                    let was = if y + lift < plain.height() {
                        plain.get_pixel(x, y + lift)[0]
                    } else {
                        255
                    };
                    assert_eq!(screen.get_pixel(x, y)[0], was, "{w}x{h} at {x},{y}");
                }
            }
            assert!(
                (screen.height() - STRIP_H as u32..screen.height()).any(|y| !blank(&screen, y))
            );
        }
    }
}
