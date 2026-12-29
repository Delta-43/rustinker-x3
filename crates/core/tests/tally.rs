use x3_core::{
    font::Font,
    reader::{FRAME_LEN, Frame, HEIGHT, Style, WIDTH},
    tally::{FILE_LEN, Field, Fit, MAX, STRIP_H, Tally, find, is_token, strip, update},
};

static BODY: &[u8] = include_bytes!("../../../assets/fonts/literata-regular-24.x3f");
static BOLD: &[u8] = include_bytes!("../../../assets/fonts/literata-bold-28.x3f");
static DIGITS: &[u8] = include_bytes!("../../../assets/fonts/literata-bold-46-digits.x3f");

fn t(tokens: u8, counters: u8) -> Tally {
    Tally { tokens, counters }
}

#[test]
fn counts_stop_at_both_ends() {
    let mut a = Tally::default();
    a.step(Field::Counters, false);
    a.step(Field::Tokens, false);
    assert_eq!(a, t(1, 0));
    for _ in 0..200 {
        a.step(Field::Counters, true);
        a.step(Field::Tokens, true);
    }
    assert_eq!(a, t(MAX, MAX));
    a.step(Field::Counters, false);
    assert_eq!(a, t(MAX, MAX - 1));
}

#[test]
fn only_tokens_have_a_strip() {
    assert!(is_token("t-soldier-0123456789ab"));
    assert!(!is_token("i-cat-0123456789ab"));
    assert!(!is_token(""));
}

#[test]
fn file_round_trip_drops_deleted_and_untouched_items() {
    let mut out = [0; FILE_LEN];
    let old = b"t-a 3 2\nt-gone 4 4\nt-b 1 1\n";
    let n = update(
        old,
        "t-c",
        t(2, 0),
        ["t-a", "t-b", "t-c", "t-new"].into_iter(),
        &mut out,
    );
    assert_eq!(&out[..n], b"t-a 3 2\nt-b 1 1\nt-c 2 0\n");
    assert_eq!(find(&out[..n], "t-a"), t(3, 2));
    assert_eq!(find(&out[..n], "t-new"), Tally::default());
    // Back to the start: the line goes.
    let mut again = [0; FILE_LEN];
    let m = update(
        &out[..n],
        "t-a",
        Tally::default(),
        ["t-a", "t-b"].into_iter(),
        &mut again,
    );
    assert_eq!(&again[..m], b"t-b 1 1\n");
}

#[test]
fn a_full_shelf_of_long_names_fits() {
    let names: Vec<String> = (0..20)
        .map(|i| format!("t-{}{i:02}", "x".repeat(44)))
        .collect();
    assert_eq!(names[0].len(), 48);
    let mut file = Vec::new();
    for n in &names {
        let mut out = [0; FILE_LEN];
        let len = update(
            &file,
            n,
            t(99, 99),
            names.iter().map(String::as_str),
            &mut out,
        );
        file = out[..len].to_vec();
    }
    assert!(names.iter().all(|n| find(&file, n) == t(99, 99)));
}

#[test]
fn hostile_lines_are_ignored() {
    for bad in [
        &b""[..],
        b"t-a",
        b"t-a 3 2", // cut short: no newline
        b"t-a 3\n",
        b"t-a 0 2\n",
        b"t-a 100 2\n",
        b"t-a 3 100\n",
        b"t-a 3 256\n",
        b"t-a 3 -1\n",
        b"t-a +3 1\n",
        b"t-a  3 1\n",
        b"t-a 3 1 1\n",
        b"t-a 3 1\r\n",
        b"t-a \xff 1\n",
        b"\n\n\n",
    ] {
        assert_eq!(find(bad, "t-a"), Tally::default(), "{bad:?}");
    }
    // A bad line does not hide the good one after it.
    assert_eq!(find(b"\xff\xff\nt-a 3 2\n", "t-a"), t(3, 2));
}

#[test]
fn card_moves_to_the_top_edge() {
    let mut buf = [0xFF; FRAME_LEN];
    let mut f = Frame(&mut buf);
    // A 738-row card centred as the converter does it: 27 above, 27 below.
    f.ink(5, 27);
    f.ink(9, 27 + 737);
    let fit = Fit::of(&f).unwrap();
    assert_eq!(fit, Fit { lift: 27 });
    fit.apply(&mut f);
    assert!(f.is_ink(5, 0) && f.is_ink(9, HEIGHT - STRIP_H - 1));
    assert!((HEIGHT - STRIP_H..HEIGHT).all(|y| (0..WIDTH).all(|x| !f.is_ink(x, y))));
}

#[test]
fn no_strip_over_a_picture_that_fills_the_screen() {
    let mut buf = [0xFF; FRAME_LEN];
    let mut f = Frame(&mut buf);
    assert_eq!(Fit::of(&f), None, "blank");
    f.ink(0, 27);
    f.ink(0, 27 + 738); // one row too many
    assert_eq!(Fit::of(&f), None);
    f.ink(0, 0);
    f.ink(0, HEIGHT as i32 - 1);
    assert_eq!(Fit::of(&f), None);
}

#[test]
fn strip_stays_inside_its_rows_and_fits_the_widest_counts() {
    let style = Style {
        body: Font::parse(BODY).unwrap(),
        heading: Font::parse(BOLD).unwrap(),
        margin_x: 20,
        margin_top: 24,
        margin_bottom: 48,
    };
    let digits = Font::parse(DIGITS).unwrap();
    for field in [Field::Tokens, Field::Counters] {
        let mut buf = [0; FRAME_LEN]; // all ink
        let mut f = Frame(&mut buf);
        strip(&mut f, &style, &digits, t(99, 99), field);
        assert!((0..HEIGHT - STRIP_H).all(|y| (0..WIDTH).all(|x| f.is_ink(x, y))));
        // Clear of the edges and of the card.
        for y in HEIGHT - STRIP_H..HEIGHT {
            assert!(!f.is_ink(0, y) && !f.is_ink(WIDTH - 1, y) && !f.is_ink(WIDTH / 2, y));
        }
        for x in 0..WIDTH {
            assert!(!f.is_ink(x, HEIGHT - STRIP_H) && !f.is_ink(x, HEIGHT - 1));
        }
    }
}
