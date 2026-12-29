//! Decks on the card (ADR 034): `/X3/DECKS`, kept equal to the companion's
//! deck list at each Receive.
//!
//! | File | Holds |
//! | --- | --- |
//! | `LISTA.DK`, `LISTB.DK` | a checked `dk1` list, then its SHA-256 |
//! | `<sha8>.TK` | a `tk1` picture, then its preview (`thumb`) |
//! | `<deck>.CNT` | that deck's counts (`tally`) |
//!
//! Nothing here is renamed or patched. The last part of a list or picture is
//! written only after its hash checks, so a file cut short has the wrong
//! length and counts as absent. A new list goes to the free slot and the old
//! one is deleted after that, so the decks survive a power cut.
use crate::{
    Error as StoreError,
    receive::{Client, Error, Net, Step, digest},
    thumb::{self, Thumb},
};
use sha2::{Digest, Sha256};
use x3_proto::{
    self as proto, TOKEN_CAP,
    config::Companion,
    deck::{
        Checker, Current, DECK_LEN, Deck, HEADER_LEN, Have, Header, LIST_CAP, MAX_DECKS,
        MAX_TOKENS, TOKEN_LEN, Token,
    },
    http::Route,
    payload::TokenHeader,
};

/// Most tokens over all decks.
pub const ALL_TOKENS: usize = MAX_DECKS * MAX_TOKENS;
const SHA_LEN: usize = 32;

/// The files of `/X3/DECKS`, one open for writing at a time.
pub trait Files {
    /// `None` if there is no such file.
    fn len(&mut self, name: &str) -> Result<Option<usize>, StoreError>;
    fn read(&mut self, name: &str, at: usize, out: &mut [u8]) -> Result<usize, StoreError>;
    /// Starts a file, replacing one with the same name.
    fn create(&mut self, name: &str) -> Result<(), StoreError>;
    fn write(&mut self, bytes: &[u8]) -> Result<(), StoreError>;
    /// Ends the file being written, if any.
    fn close(&mut self) -> Result<(), StoreError>;
    fn remove(&mut self, name: &str) -> Result<(), StoreError>;
    /// Calls `f` with every file's name (`AAAAAAAA.EXT`, no padding) and size.
    fn each(&mut self, f: &mut dyn FnMut(&str, usize)) -> Result<(), StoreError>;
}

/// An 8.3 file name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Name([u8; 12], usize);
impl Name {
    fn new(base: &str, ext: &str) -> Self {
        let mut b = [0; 12];
        let mut n = 0;
        for c in base.bytes().chain(*b".").chain(ext.bytes()).take(12) {
            b[n] = c.to_ascii_uppercase();
            n += 1;
        }
        Self(b, n)
    }
    pub fn as_str(&self) -> &str {
        core::str::from_utf8(&self.0[..self.1]).unwrap_or("")
    }
}

/// The first four bytes of a picture's hash: its file name.
pub type Key = u32;
pub fn key(sha: &[u8; 32]) -> Key {
    u32::from_be_bytes([sha[0], sha[1], sha[2], sha[3]])
}
fn hex8(n: u32, out: &mut [u8; 8]) -> &str {
    proto::sign::hex(&n.to_be_bytes(), out);
    core::str::from_utf8(out).unwrap_or("")
}
pub fn picture_name(k: Key) -> Name {
    Name::new(hex8(k, &mut [0; 8]), "TK")
}
/// The counts file of a deck.
pub fn counts_name(deck: &str) -> Name {
    Name::new(deck, "CNT")
}
/// The size of a whole picture file: 2 bpp, or 1 bpp for old conversions.
fn picture_len(len: usize) -> bool {
    len == TOKEN_CAP + thumb::LEN || len == (TOKEN_CAP - 16) / 2 + 16 + thumb::LEN
}

const SLOTS: [&str; 2] = ["LISTA.DK", "LISTB.DK"];

/// The deck list on the card.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct List {
    slot: usize,
    pub header: Header,
    pub sha256: [u8; 32],
}

fn exact(files: &mut impl Files, name: &str, at: usize, out: &mut [u8]) -> Result<(), StoreError> {
    let mut n = 0;
    while n < out.len() {
        match files.read(name, at + n, &mut out[n..])? {
            0 => return Err(StoreError::Corrupt),
            got => n += got,
        }
    }
    Ok(())
}

impl List {
    /// The list in use, if there is one. Reads the header and hash only: the
    /// contents were checked before the hash was written.
    pub fn load(files: &mut impl Files) -> Result<Option<Self>, StoreError> {
        for (slot, name) in SLOTS.iter().enumerate() {
            let Some(len) = files.len(name)? else {
                continue;
            };
            let mut head = [0; HEADER_LEN];
            if len < HEADER_LEN || exact(files, name, 0, &mut head).is_err() {
                continue;
            }
            let Ok(header) = Header::decode(&head) else {
                continue;
            };
            if len != header.list_len() + SHA_LEN {
                continue;
            }
            let mut sha256 = [0; 32];
            exact(files, name, header.list_len(), &mut sha256)?;
            return Ok(Some(Self {
                slot,
                header,
                sha256,
            }));
        }
        Ok(None)
    }

    /// Deck `i`'s record, and the position of its first token.
    pub fn deck(
        &self,
        files: &mut impl Files,
        i: usize,
        out: &mut [u8; DECK_LEN],
    ) -> Result<usize, StoreError> {
        if i >= self.header.decks {
            return Err(StoreError::Invalid);
        }
        let mut first = 0;
        for d in 0..=i {
            exact(files, SLOTS[self.slot], self.header.deck_at(d), out)?;
            let tokens = Deck::decode(out).map_err(|_| StoreError::Corrupt)?.tokens;
            if d < i {
                first += tokens;
            }
        }
        Ok(first)
    }

    /// Token `i` of the whole list.
    pub fn token(
        &self,
        files: &mut impl Files,
        i: usize,
        out: &mut [u8; TOKEN_LEN],
    ) -> Result<(), StoreError> {
        if i >= self.header.tokens {
            return Err(StoreError::Invalid);
        }
        exact(files, SLOTS[self.slot], self.header.token_at(i), out)?;
        Token::decode(out)
            .map(|_| ())
            .map_err(|_| StoreError::Corrupt)
    }

    fn keys(&self, files: &mut impl Files, out: &mut [Key; ALL_TOKENS]) -> Result<(), StoreError> {
        self.some_keys(files, 0, &mut out[..self.header.tokens])
    }

    /// The keys of the tokens from `first` on, several records at a time.
    fn some_keys(
        &self,
        files: &mut impl Files,
        first: usize,
        out: &mut [Key],
    ) -> Result<(), StoreError> {
        let mut b = [0; 5 * TOKEN_LEN];
        let mut at = self.header.token_at(first);
        for some in out.chunks_mut(5) {
            let b = &mut b[..some.len() * TOKEN_LEN];
            exact(files, SLOTS[self.slot], at, b)?;
            for (k, record) in some.iter_mut().zip(b.chunks(TOKEN_LEN)) {
                *k = u32::from_be_bytes([record[0], record[1], record[2], record[3]]);
            }
            at += b.len();
        }
        Ok(())
    }
}

/// Which tokens of the list have their picture. A picture shared by decks
/// is marked for each.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Present([bool; ALL_TOKENS]);

fn present(files: &mut impl Files, keys: &[Key]) -> Result<Present, StoreError> {
    let mut p = Present([false; ALL_TOKENS]);
    files.each(&mut |name, len| {
        if picture_len(len)
            && let Some(k) = name.strip_suffix(".TK").and_then(parse8)
        {
            for (i, _) in keys.iter().enumerate().filter(|(_, x)| **x == k) {
                p.0[i] = true;
            }
        }
    })?;
    Ok(p)
}

fn parse8(s: &str) -> Option<u32> {
    (s.len() == 8 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| u32::from_str_radix(s, 16).ok())
        .flatten()
}

/// Different pictures still to fetch.
fn missing(keys: &[Key], p: &Present) -> usize {
    (0..keys.len())
        .filter(|&i| !p.0[i] && !keys[..i].contains(&keys[i]))
        .count()
}

/// Deletes what the list no longer names: pictures, counts, and pictures cut
/// short. Unknown files are left alone.
fn tidy(files: &mut impl Files, list: Option<&List>, keys: &[Key]) -> Result<usize, StoreError> {
    let mut ids = [0u32; MAX_DECKS];
    let mut n = 0;
    if let Some(l) = list {
        let mut b = [0; DECK_LEN];
        for (i, id) in ids.iter_mut().enumerate().take(l.header.decks) {
            exact(files, SLOTS[l.slot], l.header.deck_at(i), &mut b)?;
            let d = Deck::decode(&b).map_err(|_| StoreError::Corrupt)?;
            *id = parse8(d.id).ok_or(StoreError::Corrupt)?;
            n += 1;
        }
    }
    let mut removed = 0;
    loop {
        // Deleting while listing is not safe, so take a handful at a time.
        let mut gone = [None; 16];
        let mut g = 0;
        files.each(&mut |name, len| {
            let drop = match name.split_once('.') {
                Some((b, "TK")) => {
                    parse8(b).is_some_and(|k| !picture_len(len) || !keys.contains(&k))
                }
                Some((b, "CNT")) => parse8(b).is_some_and(|k| !ids[..n].contains(&k)),
                _ => false,
            };
            if drop && g < gone.len() {
                gone[g] = name.split_once('.').map(|(b, e)| Name::new(b, e));
                g += 1;
            }
        })?;
        for name in gone[..g].iter().flatten() {
            files.remove(name.as_str())?;
            removed += 1;
        }
        if g < gone.len() {
            return Ok(removed);
        }
    }
}

/// What one `sync` did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Outcome {
    /// The companion knows about decks. False for one older than ADR 034.
    pub supported: bool,
    pub decks: usize,
    /// Different pictures the decks use.
    pub pictures: usize,
    pub fetched: usize,
    /// Pictures still to fetch: call `sync` again, now or at the next Receive.
    pub left: usize,
    pub removed: usize,
}

/// Makes the card match the companion's decks, fetching at most `limit`
/// pictures. Call it after `receive::run`; `remote` is that report's `remote`,
/// so a LAN address that failed is not tried again. On an error the card
/// keeps what is complete, and the next call goes on from there.
pub async fn sync(
    net: &mut impl Net,
    files: &mut impl Files,
    companion: &Companion<'_>,
    remote: bool,
    thumb: &mut Thumb,
    limit: usize,
) -> Result<Outcome, Error> {
    let mut client = Client {
        net,
        companion,
        remote,
    };
    let r = go(&mut client, files, thumb, limit).await;
    client.net.close().await;
    let _ = files.close();
    r
}

async fn go<N: Net>(
    client: &mut Client<'_, N>,
    files: &mut impl Files,
    thumb: &mut Thumb,
    limit: usize,
) -> Result<Outcome, Error> {
    let mut out = Outcome::default();
    let mut keys = [0; ALL_TOKENS];
    let mut list = List::load(files)?;
    let have = match &list {
        Some(l) => {
            l.keys(files, &mut keys)?;
            let keys = &keys[..l.header.tokens];
            missing(keys, &present(files, keys)?)
        }
        None => 0,
    };
    let mut reply = [0; 193];
    let Some(n) = report(client, list.as_ref(), have, &mut reply).await? else {
        return Ok(out);
    };
    out.supported = true;
    match Current::parse(&reply[..n])?.list {
        None => {
            for name in SLOTS {
                files.remove(name)?;
            }
            list = None;
        }
        Some((sha, len)) => {
            let sha256 = digest(sha)?;
            if list.is_none_or(|l| l.sha256 != sha256) {
                let slot = list.map_or(0, |l| 1 - l.slot);
                fetch_list(client, files, SLOTS[slot], sha, len).await?;
                files.remove(SLOTS[1 - slot])?;
                list = List::load(files)?;
            }
        }
    }
    let tokens = list.map_or(0, |l| l.header.tokens);
    if let Some(l) = &list {
        l.keys(files, &mut keys)?;
        out.decks = l.header.decks;
    }
    let keys = &keys[..tokens];
    out.removed = tidy(files, list.as_ref(), keys)?;
    let mut p = present(files, keys)?;
    out.left = missing(keys, &p);
    out.pictures = (0..tokens)
        .filter(|&i| !keys[..i].contains(&keys[i]))
        .count();
    let Some(l) = list else {
        return Ok(out);
    };
    for i in 0..tokens {
        if p.0[i] {
            continue;
        }
        if out.fetched == limit {
            return Ok(out);
        }
        let mut b = [0; TOKEN_LEN];
        l.token(files, i, &mut b)?;
        let t = Token::decode(&b)?;
        fetch_picture(client, files, &t.sha256, thumb).await?;
        out.fetched += 1;
        out.left -= 1;
        for (j, _) in keys.iter().enumerate().filter(|(_, k)| **k == keys[i]) {
            p.0[j] = true;
        }
    }
    // Tell the companion, so its page can say the decks are on the X3.
    if have != 0 || out.fetched != 0 {
        report(client, Some(&l), 0, &mut reply).await?;
    }
    Ok(out)
}

/// Sends what the card holds; the reply's length, or `None` if the companion
/// does not know the route.
async fn report<N: Net>(
    client: &mut Client<'_, N>,
    list: Option<&List>,
    missing: usize,
    reply: &mut [u8; 193],
) -> Result<Option<usize>, Error> {
    let mut hex = [0; 64];
    let have = Have {
        list: match list {
            Some(l) => {
                proto::sign::hex(&l.sha256, &mut hex);
                Some(core::str::from_utf8(&hex).map_err(|_| proto::Error::Invalid)?)
            }
            None => None,
        },
        missing,
    };
    let mut body = [0; 193];
    let n = have.write(&mut body)?;
    match client
        .fetch(Step::Decks, Route::Decks, &body[..n], reply)
        .await
    {
        Ok(n) => Ok(Some(n)),
        Err(Error::Status(_, 404)) => Ok(None),
        Err(e) => Err(e),
    }
}

/// One file from the companion through `take`, checked against its hash.
async fn download<N: Net>(
    client: &mut Client<'_, N>,
    sha: &str,
    cap: usize,
    take: &mut dyn FnMut(&[u8]) -> Result<(), Error>,
) -> Result<usize, Error> {
    let want = digest(sha)?;
    let mut hash = Sha256::new();
    let mut n = 0;
    let status = client
        .exchange(Route::DeckFile(sha), &[], cap, &mut |b| {
            hash.update(b);
            n += b.len();
            take(b)
        })
        .await?;
    if status != 200 {
        return Err(Error::Status(Step::Decks, status));
    }
    if <[u8; 32]>::from(hash.finalize()) != want {
        return Err(Error::Checksum);
    }
    Ok(n)
}

async fn fetch_list<N: Net>(
    client: &mut Client<'_, N>,
    files: &mut impl Files,
    name: &str,
    sha: &str,
    len: usize,
) -> Result<(), Error> {
    files.create(name)?;
    let mut check = Checker::default();
    let got = download(client, sha, LIST_CAP, &mut |b| {
        check.feed(b)?;
        Ok(files.write(b)?)
    })
    .await;
    // A half-written list has no hash, so it is never read as one.
    if got? != len {
        return Err(proto::Error::Invalid.into());
    }
    check.finish()?;
    files.write(&digest(sha)?)?;
    Ok(files.close()?)
}

async fn fetch_picture<N: Net>(
    client: &mut Client<'_, N>,
    files: &mut impl Files,
    sha256: &[u8; 32],
    thumb: &mut Thumb,
) -> Result<(), Error> {
    let mut hex = [0; 64];
    proto::sign::hex(sha256, &mut hex);
    let sha = core::str::from_utf8(&hex).map_err(|_| proto::Error::Invalid)?;
    files.create(picture_name(key(sha256)).as_str())?;
    let mut head = [0; 16];
    let mut filled = 0;
    let mut want = 0;
    let got = download(client, sha, TOKEN_CAP, &mut |b| {
        files.write(b)?;
        let mut b = b;
        if filled < head.len() {
            let n = b.len().min(head.len() - filled);
            head[filled..filled + n].copy_from_slice(&b[..n]);
            filled += n;
            b = &b[n..];
            if filled < head.len() {
                return Ok(());
            }
            let h = TokenHeader::decode(&head)?;
            want = h.payload_len();
            thumb.start(&h);
        }
        thumb.feed(b).map_err(|_| Error::Checksum)
    })
    .await?;
    if got != want {
        return Err(Error::Checksum);
    }
    files.write(thumb.finish().map_err(|_| Error::Checksum)?)?;
    Ok(files.close()?)
}

/// One deck, opened to browse.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Open {
    id: [u8; 8],
    /// Position of its first token in the list.
    pub first: usize,
    pub tokens: usize,
    pub keys: [Key; MAX_TOKENS],
    /// Which of `keys` have their picture on the card.
    pub here: [bool; MAX_TOKENS],
}

impl Open {
    pub fn load(files: &mut impl Files, list: &List, deck: usize) -> Result<Self, StoreError> {
        let mut b = [0; DECK_LEN];
        let first = list.deck(files, deck, &mut b)?;
        let d = Deck::decode(&b).map_err(|_| StoreError::Corrupt)?;
        let mut open = Self {
            id: *b.first_chunk().ok_or(StoreError::Corrupt)?,
            first,
            tokens: d.tokens,
            keys: [0; MAX_TOKENS],
            here: [false; MAX_TOKENS],
        };
        list.some_keys(files, first, &mut open.keys[..d.tokens])?;
        let p = present(files, &open.keys[..d.tokens])?;
        open.here.copy_from_slice(&p.0[..MAX_TOKENS]);
        Ok(open)
    }
    pub fn id(&self) -> &str {
        core::str::from_utf8(&self.id).unwrap_or("")
    }
}

/// The item ID of a deck's token on this device, `d-<sha8>`: for its counts
/// and the sleep screen. The companion's IDs start with `a-`, `t-` or `i-`.
pub fn item(k: Key, out: &mut [u8; 10]) -> &str {
    let mut hex = [0; 8];
    hex8(k, &mut hex);
    out[..2].copy_from_slice(b"d-");
    out[2..].copy_from_slice(&hex);
    core::str::from_utf8(out).unwrap_or("")
}
pub fn item_key(item: &str) -> Option<Key> {
    item.strip_prefix("d-").and_then(parse8)
}

/// Removes every deck, for Delete everything. Returns the files removed.
pub fn wipe(files: &mut impl Files) -> Result<usize, StoreError> {
    for name in SLOTS {
        files.remove(name)?;
    }
    tidy(files, None, &[])
}

/// Where the preview starts in a picture file of `len` bytes.
pub fn preview_at(len: usize) -> Option<usize> {
    picture_len(len).then(|| len - thumb::LEN)
}
