//! Decks of tokens (ADR 034, PROTOCOL.md A.9 and C.4).
//!
//! The device and the companion compare one *deck list*, `dk1`: every deck
//! and, per token, its name, a short note and the SHA-256 of its `tk1`
//! picture. The device then fetches the pictures it does not hold. A picture
//! shared by several decks is one file.
//!
//! ```text
//! header 16 B  "X3DK", 1, decks u8, tokens u16, crc32 u32 over all that
//!              follows, reserved u32 = 0
//! deck   72 B  id 8 B (lower-case hex), name length u8, tokens u8,
//!              source u8 ('m' Moxfield, 'a' Archidekt), 0, name 60 B
//! token  96 B  sha256 32 B, name length u8, note length u8, name 46 B,
//!              note 16 B; all tokens of the first deck, then the second, …
//! ```
//! Little-endian. Unused name bytes are zero.
use crate::{Error, Result, formatted, hash, number, payload::Crc32};

pub const HEADER_LEN: usize = 16;
pub const DECK_LEN: usize = 72;
pub const TOKEN_LEN: usize = 96;
pub const MAX_DECKS: usize = 10;
/// Most tokens in one deck.
pub const MAX_TOKENS: usize = 40;
pub const NAME_CAP: usize = 60;
pub const TOKEN_NAME_CAP: usize = 46;
pub const NOTE_CAP: usize = 16;
/// Largest `dk1`.
pub const LIST_CAP: usize = HEADER_LEN + MAX_DECKS * DECK_LEN + MAX_DECKS * MAX_TOKENS * TOKEN_LEN;

fn field(b: &[u8], len: usize) -> Result<&str> {
    let (used, rest) = b.split_at_checked(len).ok_or(Error::Invalid)?;
    let s = core::str::from_utf8(used).map_err(|_| Error::Invalid)?;
    if rest.iter().any(|&b| b != 0) || s.chars().any(char::is_control) {
        return Err(Error::Invalid);
    }
    Ok(s)
}

fn put(out: &mut [u8], s: &str) -> Result<u8> {
    if s.chars().any(char::is_control) {
        return Err(Error::Invalid);
    }
    let to = out.get_mut(..s.len()).ok_or(Error::TooLarge)?;
    to.copy_from_slice(s.as_bytes());
    Ok(s.len() as u8)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    pub decks: usize,
    pub tokens: usize,
    pub crc: u32,
}

impl Header {
    pub fn decode(b: &[u8]) -> Result<Self> {
        let b = b.get(..HEADER_LEN).ok_or(Error::Truncated)?;
        let h = Self {
            decks: usize::from(b[5]),
            tokens: usize::from(u16::from_le_bytes([b[6], b[7]])),
            crc: u32::from_le_bytes([b[8], b[9], b[10], b[11]]),
        };
        if &b[..5] != b"X3DK\x01"
            || b[12..] != [0; 4]
            || h.decks == 0
            || h.decks > MAX_DECKS
            || h.tokens > h.decks * MAX_TOKENS
        {
            return Err(Error::Invalid);
        }
        Ok(h)
    }
    pub fn encode(&self) -> Result<[u8; HEADER_LEN]> {
        let mut b = [0; HEADER_LEN];
        b[..5].copy_from_slice(b"X3DK\x01");
        b[5] = u8::try_from(self.decks).map_err(|_| Error::TooLarge)?;
        let tokens = u16::try_from(self.tokens).map_err(|_| Error::TooLarge)?;
        b[6..8].copy_from_slice(&tokens.to_le_bytes());
        b[8..12].copy_from_slice(&self.crc.to_le_bytes());
        Self::decode(&b).map(|_| b)
    }
    /// Length of the whole list.
    pub fn list_len(&self) -> usize {
        self.token_at(self.tokens)
    }
    pub fn deck_at(&self, i: usize) -> usize {
        HEADER_LEN + i * DECK_LEN
    }
    /// Offset of token `i`, counted over the whole list.
    pub fn token_at(&self, i: usize) -> usize {
        HEADER_LEN + self.decks * DECK_LEN + i * TOKEN_LEN
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Deck<'a> {
    /// 8 lower-case hex digits; stable while the deck stays on the companion.
    pub id: &'a str,
    pub name: &'a str,
    pub tokens: usize,
    pub source: u8,
}

pub fn deck_id(id: &str) -> Result<&str> {
    if id.len() == 8 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        Ok(id)
    } else {
        Err(Error::Invalid)
    }
}

impl<'a> Deck<'a> {
    pub fn decode(b: &'a [u8; DECK_LEN]) -> Result<Self> {
        let id = core::str::from_utf8(&b[..8]).map_err(|_| Error::Invalid)?;
        let d = Self {
            id: deck_id(id)?,
            name: field(&b[12..], b[8].into())?,
            tokens: b[9].into(),
            source: b[10],
        };
        if !(1..=MAX_TOKENS).contains(&d.tokens)
            || d.name.is_empty()
            || !matches!(d.source, b'm' | b'a')
            || b[11] != 0
        {
            return Err(Error::Invalid);
        }
        Ok(d)
    }
    pub fn encode(&self) -> Result<[u8; DECK_LEN]> {
        let mut b = [0; DECK_LEN];
        b[..8].copy_from_slice(deck_id(self.id)?.as_bytes());
        b[8] = put(&mut b[12..], self.name)?;
        b[9] = u8::try_from(self.tokens).map_err(|_| Error::TooLarge)?;
        b[10] = self.source;
        Deck::decode(&b)?;
        Ok(b)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Token<'a> {
    pub sha256: [u8; 32],
    pub name: &'a str,
    /// Power and toughness, or a word such as "Emblem". May be empty.
    pub note: &'a str,
}

impl<'a> Token<'a> {
    pub fn decode(b: &'a [u8; TOKEN_LEN]) -> Result<Self> {
        let mut sha256 = [0; 32];
        sha256.copy_from_slice(&b[..32]);
        let t = Self {
            sha256,
            name: field(&b[34..80], b[32].into())?,
            note: field(&b[80..], b[33].into())?,
        };
        if t.name.is_empty() {
            return Err(Error::Invalid);
        }
        Ok(t)
    }
    pub fn encode(&self) -> Result<[u8; TOKEN_LEN]> {
        let mut b = [0; TOKEN_LEN];
        b[..32].copy_from_slice(&self.sha256);
        b[32] = put(&mut b[34..80], self.name)?;
        b[33] = put(&mut b[80..], self.note)?;
        Token::decode(&b)?;
        Ok(b)
    }
}

/// Checks a whole list as it streams past in any pieces: length, CRC, every
/// record, and that the decks' token counts add up.
pub struct Checker {
    header: Option<Header>,
    record: [u8; TOKEN_LEN],
    filled: usize,
    decks: usize,
    tokens: usize,
    promised: usize,
    crc: Crc32,
}

impl Default for Checker {
    fn default() -> Self {
        Self {
            header: None,
            record: [0; TOKEN_LEN],
            filled: 0,
            decks: 0,
            tokens: 0,
            promised: 0,
            crc: Crc32::new(),
        }
    }
}

impl Checker {
    fn want(&self) -> usize {
        match self.header {
            None => HEADER_LEN,
            Some(h) if self.decks < h.decks => DECK_LEN,
            Some(_) => TOKEN_LEN,
        }
    }
    pub fn feed(&mut self, mut bytes: &[u8]) -> Result<()> {
        while !bytes.is_empty() {
            if self
                .header
                .is_some_and(|h| self.decks == h.decks && self.tokens == h.tokens)
            {
                return Err(Error::TooLarge);
            }
            let want = self.want();
            let n = bytes.len().min(want - self.filled);
            self.record[self.filled..self.filled + n].copy_from_slice(&bytes[..n]);
            self.filled += n;
            if self.header.is_some() {
                self.crc.update(&bytes[..n]);
            }
            bytes = &bytes[n..];
            if self.filled < want {
                return Ok(());
            }
            self.filled = 0;
            match self.header {
                None => self.header = Some(Header::decode(&self.record)?),
                Some(h) if self.decks < h.decks => {
                    let b = self.record.first_chunk().ok_or(Error::Invalid)?;
                    self.promised += Deck::decode(b)?.tokens;
                    self.decks += 1;
                    if self.promised > h.tokens {
                        return Err(Error::Invalid);
                    }
                }
                Some(_) => {
                    Token::decode(&self.record)?;
                    self.tokens += 1;
                }
            }
        }
        Ok(())
    }
    pub fn finish(self) -> Result<Header> {
        let h = self.header.ok_or(Error::Truncated)?;
        if self.filled != 0 || self.decks != h.decks || self.tokens != h.tokens {
            return Err(Error::Truncated);
        }
        if self.promised != h.tokens {
            return Err(Error::Invalid);
        }
        if self.crc.finish() != h.crc {
            return Err(Error::Checksum);
        }
        Ok(h)
    }
}

/// What the device holds, sent as `POST /device/v1/decks`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Have<'a> {
    /// SHA-256 of its deck list, if it has one.
    pub list: Option<&'a str>,
    /// Token pictures that list names but the card does not hold.
    pub missing: usize,
}

fn line(b: &[u8]) -> Result<&str> {
    let s = crate::lines::validate_lines(b, crate::LINE_CAP + 1)?;
    let s = s.strip_suffix('\n').ok_or(Error::Truncated)?;
    if s.contains('\n') {
        return Err(Error::Invalid);
    }
    Ok(s)
}

fn optional(s: &str) -> Result<Option<&str>> {
    if s == "-" {
        Ok(None)
    } else {
        hash(s).map(Some)
    }
}

impl<'a> Have<'a> {
    pub fn parse(b: &'a [u8]) -> Result<Self> {
        let s = line(b)?
            .strip_prefix("decks 1 have=")
            .ok_or(Error::Invalid)?;
        let (list, missing) = s.split_once(" missing=").ok_or(Error::Invalid)?;
        let missing = number(missing)?;
        if missing > (MAX_DECKS * MAX_TOKENS) as u64 {
            return Err(Error::Invalid);
        }
        Ok(Self {
            list: optional(list)?,
            missing: missing as usize,
        })
    }
    pub fn write(&self, out: &mut [u8]) -> Result<usize> {
        let list = self.list.map_or(Ok("-"), hash)?;
        formatted(
            out,
            format_args!("decks 1 have={list} missing={}\n", self.missing),
        )
    }
}

/// The companion's reply: the current list, or `None` for no decks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Current<'a> {
    pub list: Option<(&'a str, usize)>,
}

impl<'a> Current<'a> {
    pub fn parse(b: &'a [u8]) -> Result<Self> {
        let s = line(b)?.strip_prefix("decks 1 ").ok_or(Error::Invalid)?;
        let (list, len) = s.split_once(' ').ok_or(Error::Invalid)?;
        let len = number(len)?;
        let list = optional(list)?;
        match list {
            None if len == 0 => Ok(Self { list: None }),
            Some(sha) if (HEADER_LEN as u64..=LIST_CAP as u64).contains(&len) => Ok(Self {
                list: Some((sha, len as usize)),
            }),
            _ => Err(Error::Invalid),
        }
    }
    pub fn write(&self, out: &mut [u8]) -> Result<usize> {
        match self.list {
            Some((sha, len)) => formatted(out, format_args!("decks 1 {} {len}\n", hash(sha)?)),
            None => formatted(out, format_args!("decks 1 - 0\n")),
        }
    }
}
