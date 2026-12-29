//! Deck sync against a fake companion and an in-memory card (ADR 034).
#[cfg(feature = "fat")]
#[allow(dead_code)]
mod support;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    future::Future,
    pin::pin,
    task::{Context, Poll, Waker},
};
use x3_core::{
    Error as StoreError,
    decks::{Files, Key, List, Outcome, counts_name, key, picture_name, preview_at, sync},
    receive::{Error, Net, NetError, Step, Target},
    thumb::{self, Thumb},
};
use x3_proto::{
    config::Companion,
    deck::{Checker, Current, DECK_LEN, Deck, Have, Header, TOKEN_LEN, Token},
    payload::{TokenHeader, crc32},
};

const CFG: &[u8] =
    b"url=http://192.168.1.20:8788\ntoken=AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA\n";

fn block_on<F: Future>(f: F) -> F::Output {
    match pin!(f)
        .as_mut()
        .poll(&mut Context::from_waker(Waker::noop()))
    {
        Poll::Ready(v) => v,
        Poll::Pending => panic!("the fake network never waits"),
    }
}
fn hex(b: &[u8]) -> String {
    b.iter().map(|b| format!("{b:02x}")).collect()
}
fn sha(b: &[u8]) -> [u8; 32] {
    Sha256::digest(b).into()
}

/// A `tk1` whose pixels are one byte repeated.
fn picture(fill: u8, landscape: bool) -> Vec<u8> {
    let (width, height) = if landscape { (792, 528) } else { (528, 792) };
    let body = vec![fill; 792 * 528 / 4];
    let h = TokenHeader {
        bpp: 2,
        width,
        height,
        crc: crc32(&body),
    };
    let mut b = vec![0; 16];
    h.encode(&mut b).unwrap();
    b.extend(body);
    b
}

fn list(decks: &[(&str, &str, &[u8])]) -> Vec<u8> {
    let mut body = Vec::new();
    for (id, name, tokens) in decks {
        let d = Deck {
            id,
            name,
            tokens: tokens.len(),
            source: b'm',
        };
        body.extend(d.encode().unwrap());
    }
    let mut n = 0;
    for (_, _, tokens) in decks {
        for fill in *tokens {
            let t = Token {
                sha256: sha(&picture(*fill, false)),
                name: "Golem",
                note: "3/3",
            };
            body.extend(t.encode().unwrap());
            n += 1;
        }
    }
    let h = Header {
        decks: decks.len(),
        tokens: n,
        crc: crc32(&body),
    };
    let mut b = h.encode().unwrap().to_vec();
    b.extend(body);
    b
}

/// The card. `room` makes a write fail after that many bytes (a full card,
/// or a power cut when the test then drops the session).
#[derive(Default)]
struct Card {
    files: BTreeMap<String, Vec<u8>>,
    open: Option<String>,
    room: Option<usize>,
}
impl Files for Card {
    fn len(&mut self, name: &str) -> Result<Option<usize>, StoreError> {
        Ok(self.files.get(name).map(Vec::len))
    }
    fn read(&mut self, name: &str, at: usize, out: &mut [u8]) -> Result<usize, StoreError> {
        let f = self.files.get(name).ok_or(StoreError::Storage)?;
        // Short reads, as a real card may give.
        let n = out.len().min(f.len().saturating_sub(at)).min(100);
        out[..n].copy_from_slice(&f[at..at + n]);
        Ok(n)
    }
    fn create(&mut self, name: &str) -> Result<(), StoreError> {
        assert!(name.len() <= 12, "{name}");
        self.files.insert(name.into(), Vec::new());
        self.open = Some(name.into());
        Ok(())
    }
    fn write(&mut self, bytes: &[u8]) -> Result<(), StoreError> {
        let name = self.open.as_ref().ok_or(StoreError::Storage)?;
        let n = self.room.map_or(bytes.len(), |r| r.min(bytes.len()));
        self.files.get_mut(name).unwrap().extend(&bytes[..n]);
        if let Some(r) = &mut self.room {
            *r -= n;
        }
        if n < bytes.len() {
            return Err(StoreError::Storage);
        }
        Ok(())
    }
    fn close(&mut self) -> Result<(), StoreError> {
        self.open = None;
        Ok(())
    }
    fn remove(&mut self, name: &str) -> Result<(), StoreError> {
        self.files.remove(name);
        Ok(())
    }
    fn each(&mut self, f: &mut dyn FnMut(&str, usize)) -> Result<(), StoreError> {
        for (n, b) in &self.files {
            f(n, b.len());
        }
        Ok(())
    }
}
impl Card {
    fn pictures(&self) -> usize {
        self.files.keys().filter(|n| n.ends_with(".TK")).count()
    }
}

/// A companion with these files; `None` as the list means no decks route.
struct Server {
    list: Option<Vec<u8>>,
    known: bool,
    files: BTreeMap<String, Vec<u8>>,
    seen: Vec<String>,
    reports: Vec<(bool, usize)>,
    reply: Vec<u8>,
}
impl Server {
    fn new(list: Option<Vec<u8>>, fills: &[u8]) -> Self {
        let mut s = Self {
            list: None,
            known: true,
            files: BTreeMap::new(),
            seen: vec![],
            reports: vec![],
            reply: vec![],
        };
        for f in fills {
            let p = picture(*f, false);
            s.files.insert(hex(&sha(&p)), p);
        }
        s.set(list);
        s
    }
    fn set(&mut self, list: Option<Vec<u8>>) {
        if let Some(l) = &list {
            self.files.insert(hex(&sha(l)), l.clone());
        }
        self.list = list;
    }
    fn fetched(&self) -> usize {
        self.seen.iter().filter(|s| s.starts_with("GET")).count()
    }
}
impl Net for Server {
    async fn open(&mut self, _: Target<'_>) -> Result<(), NetError> {
        self.reply.clear();
        Ok(())
    }
    fn random(&mut self, out: &mut [u8]) {
        out.fill(7);
    }
    async fn send(&mut self, bytes: &[u8]) -> Result<(), NetError> {
        let answer = |status: u16, body: &[u8]| {
            let mut r = format!(
                "HTTP/1.1 {status} X\r\nContent-Length: {}\r\n\r\n",
                body.len()
            )
            .into_bytes();
            r.extend(body);
            r
        };
        if bytes.starts_with(b"decks 1 have=") {
            let h = Have::parse(bytes).unwrap();
            self.reports.push((h.list.is_some(), h.missing));
            let mut b = [0; 193];
            let sha = self.list.as_ref().map(|l| (hex(&sha(l)), l.len()));
            let n = Current {
                list: sha.as_ref().map(|(s, n)| (s.as_str(), *n)),
            }
            .write(&mut b)
            .unwrap();
            self.reply = if self.known {
                answer(200, &b[..n])
            } else {
                answer(404, b"error not_found\n")
            };
            return Ok(());
        }
        let head = std::str::from_utf8(bytes).unwrap();
        let path = head.split(' ').nth(1).unwrap().to_owned();
        if head.starts_with("GET") {
            self.seen.push(format!("GET {path}"));
            let sha = path.strip_prefix("/device/v1/decks/").unwrap();
            self.reply = match self.files.get(sha) {
                Some(f) => answer(200, f),
                None => answer(404, b"error not_found\n"),
            };
        }
        Ok(())
    }
    async fn recv(&mut self, out: &mut [u8]) -> Result<usize, NetError> {
        let n = out.len().min(self.reply.len()).min(700);
        out[..n].copy_from_slice(&self.reply[..n]);
        self.reply.drain(..n);
        Ok(n)
    }
    async fn close(&mut self) {}
}

fn go(net: &mut Server, card: &mut Card, limit: usize) -> Result<Outcome, Error> {
    let mut thumb = Box::new(Thumb::new());
    block_on(sync(
        net,
        card,
        &Companion::parse(CFG).unwrap(),
        false,
        &mut thumb,
        limit,
    ))
}

/// Whether a picture is whole on the card.
fn has_picture(files: &mut impl Files, k: Key) -> bool {
    matches!(files.len(picture_name(k).as_str()), Ok(Some(n)) if preview_at(n).is_some())
}

#[test]
fn a_first_sync_fetches_everything_and_a_second_nothing() {
    let l = list(&[
        ("0000000a", "Counter Intelligence", &[1, 2, 3]),
        ("0000000b", "Żółwie", &[2, 4]),
    ]);
    let mut net = Server::new(Some(l), &[1, 2, 3, 4]);
    let mut card = Card::default();
    let o = go(&mut net, &mut card, 99).unwrap();
    assert_eq!((o.decks, o.pictures, o.fetched, o.left), (2, 4, 4, 0));
    assert_eq!(card.pictures(), 4, "a shared picture is one file");
    assert_eq!(net.reports, [(false, 0), (true, 0)]);
    net.seen.clear();
    let o = go(&mut net, &mut card, 99).unwrap();
    assert_eq!((o.fetched, o.left, o.removed), (0, 0, 0));
    assert!(net.seen.is_empty());

    // Reading it back.
    let l = List::load(&mut card).unwrap().unwrap();
    let mut b = [0; DECK_LEN];
    assert_eq!(l.deck(&mut card, 1, &mut b).unwrap(), 3);
    assert_eq!(Deck::decode(&b).unwrap().name, "Żółwie");
    let mut t = [0; TOKEN_LEN];
    l.token(&mut card, 4, &mut t).unwrap();
    let k = key(&Token::decode(&t).unwrap().sha256);
    assert_eq!(k, key(&sha(&picture(4, false))));
    assert!(has_picture(&mut card, k));
    let len = card.len(picture_name(k).as_str()).unwrap().unwrap();
    assert_eq!(preview_at(len), Some(104_560));
    assert!(l.token(&mut card, 5, &mut t).is_err());
    assert!(l.deck(&mut card, 2, &mut b).is_err());
}

#[test]
fn a_limit_stops_and_the_next_call_goes_on() {
    let l = list(&[("0000000a", "A", &[1, 2, 3, 4, 5])]);
    let mut net = Server::new(Some(l), &[1, 2, 3, 4, 5]);
    let mut card = Card::default();
    for left in [3, 1, 0] {
        assert_eq!(go(&mut net, &mut card, 2).unwrap().left, left);
    }
    assert_eq!(net.fetched(), 1 + 5);
    assert_eq!(net.reports, [(false, 0), (true, 3), (true, 1), (true, 0)]);
}

#[test]
fn a_changed_or_removed_deck_tidies_the_card() {
    let mut net = Server::new(
        Some(list(&[("0000000a", "A", &[1, 2]), ("0000000b", "B", &[3])])),
        &[1, 2, 3, 4],
    );
    let mut card = Card::default();
    go(&mut net, &mut card, 99).unwrap();
    for d in ["0000000a", "0000000b"] {
        card.files.insert(counts_name(d).as_str().into(), vec![1]);
    }
    card.files.insert("NOTES.TXT".into(), vec![1]);
    net.set(Some(list(&[("0000000a", "A", &[2, 4])])));
    let o = go(&mut net, &mut card, 99).unwrap();
    assert_eq!(
        (o.fetched, o.removed),
        (1, 3),
        "pictures 1, 3 and B's counts"
    );
    assert!(card.files.contains_key("0000000A.CNT"));
    // No decks: only the unknown file is left.
    net.set(None);
    let o = go(&mut net, &mut card, 99).unwrap();
    assert_eq!((o.supported, o.decks), (true, 0));
    assert_eq!(card.files.keys().collect::<Vec<_>>(), ["NOTES.TXT"]);
}

#[test]
fn an_older_companion_is_left_alone() {
    let mut net = Server::new(Some(list(&[("0000000a", "A", &[1])])), &[1]);
    let mut card = Card::default();
    go(&mut net, &mut card, 99).unwrap();
    let before = card.files.clone();
    net.known = false;
    let o = go(&mut net, &mut card, 99).unwrap();
    assert!(!o.supported);
    assert_eq!(card.files, before, "the decks stay");
}

/// Four shares, so the test threads run them at the same time.
#[test]
fn a_cut_at_any_point_keeps_the_old_decks_or_has_the_new_ones() {
    std::thread::scope(|s| {
        for share in 0..4 {
            s.spawn(move || cuts(share));
        }
    });
}
fn cuts(share: usize) {
    let old = list(&[("0000000a", "Old", &[1])]);
    let new = list(&[("0000000a", "New", &[1, 2])]);
    let total = new.len() + 32 + 104_560 + thumb::LEN;
    // Every edge of the list, then steps through the picture.
    let cuts = (0..new.len() + 34)
        .chain((new.len() + 34..total).step_by(9_973))
        .chain([total - 1]);
    let mut card = Card::default();
    let mut net = Server::new(Some(old), &[1, 2]);
    go(&mut net, &mut card, 99).unwrap();
    let start = card.files.clone();
    net.set(Some(new.clone()));
    for cut in cuts.skip(share).step_by(4) {
        let mut card = Card {
            files: start.clone(),
            open: None,
            room: Some(cut),
        };
        assert_eq!(
            go(&mut net, &mut card, 99).unwrap_err(),
            Error::Storage(StoreError::Storage),
            "cut at {cut}"
        );
        let l = List::load(&mut card).unwrap().expect("a whole list");
        assert_eq!(l.header.tokens, if cut < new.len() + 32 { 1 } else { 2 });
        assert!(has_picture(&mut card, key(&sha(&picture(1, false)))));
        assert!(!has_picture(&mut card, key(&sha(&picture(2, false)))));
        // The next Receive finishes the job and leaves one list.
        card.room = None;
        assert_eq!(go(&mut net, &mut card, 99).unwrap().left, 0);
        assert_eq!(card.files.len(), 3);
    }
}

#[test]
fn damaged_downloads_are_never_kept() {
    let l = list(&[("0000000a", "A", &[1])]);
    let name = hex(&sha(&picture(1, false)));
    // A picture that does not match its hash.
    let mut net = Server::new(Some(l.clone()), &[1]);
    net.files.get_mut(&name).unwrap()[5000] ^= 1;
    let mut card = Card::default();
    assert_eq!(go(&mut net, &mut card, 9).unwrap_err(), Error::Checksum);
    assert!(!has_picture(&mut card, key(&sha(&picture(1, false)))));
    // A file with the right hash that is not a token.
    let junk = vec![9; 600];
    let mut body = Deck {
        id: "0000000a",
        name: "A",
        tokens: 1,
        source: b'a',
    }
    .encode()
    .unwrap()
    .to_vec();
    body.extend(
        Token {
            sha256: sha(&junk),
            name: "x",
            note: "",
        }
        .encode()
        .unwrap(),
    );
    let mut bad = Header {
        decks: 1,
        tokens: 1,
        crc: crc32(&body),
    }
    .encode()
    .unwrap()
    .to_vec();
    bad.extend(&body);
    let mut net = Server::new(Some(bad), &[]);
    net.files.insert(hex(&sha(&junk)), junk);
    assert!(go(&mut net, &mut Card::default(), 9).is_err());
    // A list with a broken record, and one longer than it says.
    for f in [
        |l: &mut Vec<u8>| l[16 + 8] = 0,
        |l: &mut Vec<u8>| l.push(0),
        |l: &mut Vec<u8>| {
            l.pop();
        },
    ] {
        let mut l = l.clone();
        f(&mut l);
        let mut net = Server::new(Some(l), &[1]);
        let mut card = Card::default();
        assert!(go(&mut net, &mut card, 9).is_err());
        assert_eq!(List::load(&mut card).unwrap(), None);
    }
    // A missing picture stops the sync but keeps the list.
    let mut net = Server::new(Some(l), &[]);
    let mut card = Card::default();
    assert_eq!(
        go(&mut net, &mut card, 9).unwrap_err(),
        Error::Status(Step::Decks, 404)
    );
    assert!(List::load(&mut card).unwrap().is_some());
}

#[test]
fn lists_and_lines_refuse_hostile_input() {
    let good = list(&[("0000000a", "A", &[1, 2])]);
    let check = |b: &[u8], step: usize| {
        let mut c = Checker::default();
        b.chunks(step).try_for_each(|p| c.feed(p))?;
        c.finish()
    };
    for step in [1, 7, 96, 4096] {
        assert!(check(&good, step).is_ok());
    }
    for n in 0..good.len() {
        assert!(check(&good[..n], 50).is_err(), "cut at {n}");
    }
    for i in 0..good.len() {
        let mut b = good.clone();
        b[i] ^= 0x41;
        assert!(check(&b, 64).is_err(), "byte {i} changed");
    }
    let h = "a".repeat(64);
    for bad in [
        "decks 1 have=- missing=401\n".into(),
        "decks 1 have=- missing=-1\n".into(),
        "decks 1 have=- missing=0".into(),
        "decks 1 have=xyz missing=0\n".into(),
        format!("decks 1 have={h} missing=0\ndecks 1 have=- missing=0\n"),
        "decks 2 have=- missing=0\n".into(),
        String::new(),
    ] {
        assert!(Have::parse(bad.as_bytes()).is_err(), "{bad}");
    }
    for bad in [
        "decks 1 - 5\n".into(),
        format!("decks 1 {h} 5\n"),
        format!("decks 1 {h} 999999\n"),
        format!("decks 1 {h}\n"),
        format!("decks 1 {} 500\n", "A".repeat(64)),
    ] {
        assert!(Current::parse(bad.as_bytes()).is_err(), "{bad}");
    }
}

#[test]
fn previews_keep_the_tone_and_the_way_up() {
    let mut t = Box::new(Thumb::new());
    let make = |t: &mut Thumb, b: &[u8], step: usize| {
        t.start(&TokenHeader::decode(b).unwrap());
        for c in b[16..].chunks(step) {
            t.feed(c).unwrap();
        }
        *t.finish().unwrap()
    };
    let white =
        |b: &[u8]| b.iter().map(|b| b.count_ones()).sum::<u32>() as f64 / (8.0 * b.len() as f64);
    for landscape in [false, true] {
        assert!(white(&make(&mut t, &picture(0x00, landscape), 512)) == 0.0);
        assert!(white(&make(&mut t, &picture(0xFF, landscape), 512)) == 1.0);
        // Half dark grey, half light grey.
        let mid = white(&make(&mut t, &picture(0b0110_0110, landscape), 512));
        assert!((0.4..0.6).contains(&mid), "{mid}");
    }
    // A black corner at the payload's top left: top left upright, top right
    // when a landscape token is turned.
    for (landscape, x) in [(false, 5), (true, 234)] {
        let mut p = picture(0xFF, landscape);
        let w = if landscape { 792 } else { 528 };
        for i in 0..120 * w {
            if i % w < 120 {
                p[16 + i / 4] &= !(0b1100_0000 >> (2 * (i % 4)));
            }
        }
        let a = make(&mut t, &p, 512);
        assert_eq!(a, make(&mut t, &p, 33), "any piece size");
        let ink = |x: usize, y: usize| a[y * thumb::STRIDE + x / 8] & (0x80 >> (x % 8)) == 0;
        assert!(ink(x, 5) && !ink(239 - x, 5) && !ink(x, 300));
    }
    // Too much and too little.
    t.start(&TokenHeader::decode(&picture(0, false)).unwrap());
    assert!(t.finish().is_err());
    assert!(t.feed(&vec![0; 104_545]).is_err());
}

/// The same sync on a real FAT volume, with a power cut at some of its writes.
#[cfg(feature = "fat")]
mod fat {
    use super::*;
    use crate::support::{Clock, Disk, blank};
    use embedded_sdmmc::{VolumeIdx, VolumeManager};
    use x3_core::{
        decks::{Open, item, item_key, wipe},
        fat::FatFiles,
    };
    fn receive(disk: &Disk, net: &mut Server) -> Result<Outcome, Error> {
        look(disk, |files| {
            let mut thumb = Box::new(Thumb::new());
            let c = Companion::parse(CFG).unwrap();
            block_on(sync(net, files, &c, false, &mut thumb, 99))
        })
    }
    fn look<R>(disk: &Disk, f: impl FnOnce(&mut FatFiles<'_, Disk, Clock, 4, 4, 1>) -> R) -> R {
        let m = VolumeManager::new(disk.clone(), Clock);
        let v = m.open_raw_volume(VolumeIdx(0)).unwrap();
        let root = m.open_root_dir(v).unwrap();
        f(&mut FatFiles::new(&m, root))
    }

    #[test]
    fn decks_on_a_card_read_back_and_wipe() {
        let disk = Disk::new(blank());
        let l = list(&[("0000000a", "A", &[1, 2]), ("0000000b", "B", &[2, 3])]);
        let mut net = Server::new(Some(l), &[1, 2]);
        // Picture 3 is not on the companion: the rest stays usable.
        assert!(receive(&disk, &mut net).is_err());
        look(&disk, |files| {
            let l = List::load(files).unwrap().unwrap();
            let o = Open::load(files, &l, 1).unwrap();
            assert_eq!((o.id(), o.first, o.tokens), ("0000000b", 2, 2));
            assert_eq!(o.here[..3], [true, false, false]);
            assert!(Open::load(files, &l, 2).is_err());
            let k = o.keys[0];
            let name = picture_name(k);
            let len = files.len(name.as_str()).unwrap().unwrap();
            let mut all = vec![0; len];
            let mut n = 0;
            while n < len {
                n += files.read(name.as_str(), n, &mut all[n..]).unwrap();
            }
            assert!(all.starts_with(&picture(2, false)));
            for (at, n) in [(0, len), (16, len - 16), (511, 2), (512, 512), (len - 1, 1)] {
                let mut got = Vec::new();
                files
                    .stream(name.as_str(), at, n, |i, b| {
                        assert_eq!(i, got.len());
                        got.extend_from_slice(b);
                        Ok(())
                    })
                    .unwrap();
                assert!(got == all[at..at + n], "{n} bytes from {at}");
            }
            // Past the end, and a reader that stops.
            assert!(files.stream(name.as_str(), len, 1, |_, _| Ok(())).is_err());
            let stop = |_: usize, _: &[u8]| Err(x3_core::Error::Corrupt);
            assert!(files.stream(name.as_str(), 0, len, stop).is_err());
            assert_eq!(item_key(item(k, &mut [0; 10])), Some(k));
        });
        for bad in ["d-", "d-123", "t-01234567", "d-0123456g", "d-+1234567"] {
            assert_eq!(item_key(bad), None);
        }
        look(&disk, |files| {
            files.create(counts_name("0000000a").as_str()).unwrap();
            files.write(b"x").unwrap();
            files.close().unwrap();
            assert_eq!(
                wipe(files).unwrap(),
                4,
                "three pictures, one cut short, and the counts"
            );
            assert_eq!(List::load(files).unwrap(), None);
            files.each(&mut |n, _| panic!("{n} left")).unwrap();
        });
    }

    #[test]
    fn a_power_cut_never_loses_the_decks() {
        let start = Disk::new(blank());
        let old = list(&[("0000000a", "Old", &[1])]);
        let new = list(&[("0000000a", "New", &[2])]);
        receive(&start, &mut Server::new(Some(old), &[1])).unwrap();
        let bytes = start.0.borrow().bytes.clone();
        let whole = Disk::new(bytes.clone());
        receive(&whole, &mut Server::new(Some(new.clone()), &[2])).unwrap();
        let writes = whole.0.borrow().writes;
        // The first writes hold the list and the swap; then a sample.
        let cuts: Vec<usize> = (0..30)
            .chain((30..writes).step_by(37))
            .chain(writes - 6..writes)
            .collect();
        std::thread::scope(|s| {
            for share in 0..4 {
                let (cuts, bytes, new) = (&cuts, &bytes, &new);
                s.spawn(move || {
                    for &cut in cuts.iter().skip(share).step_by(4) {
                        let disk = Disk::new(bytes.clone());
                        disk.0.borrow_mut().cut = Some(cut);
                        disk.0.borrow_mut().prefix = [0, 100][cut % 2];
                        let mut net = Server::new(Some(new.clone()), &[2]);
                        let _ = receive(&disk, &mut net);
                        disk.0.borrow_mut().cut = None;
                        disk.0.borrow_mut().dead = false;
                        look(&disk, |files| {
                            assert!(List::load(files).unwrap().is_some(), "cut at {cut}");
                        });
                        let o = receive(&disk, &mut net).unwrap();
                        assert_eq!((o.decks, o.left), (1, 0), "after a cut at {cut}");
                        look(&disk, |files| {
                            let l = List::load(files).unwrap().unwrap();
                            assert!(Open::load(files, &l, 0).unwrap().here[0]);
                        });
                    }
                });
            }
        });
    }
}
