//! Decks of tokens (ADR 034): read a deck from Moxfield or Archidekt, let the
//! owner pick its tokens, prepare the pictures, and serve one deck list that
//! the X3 copies at Receive. The list is state, not a job: whatever the card
//! lost or never got is fetched again.
use crate::{
    Error, Result,
    db::{Database, PREPARE_ATTEMPTS},
    hash, invalid, now,
    server::App,
    upstream::{Shape, Source, TokenSpec, USER_AGENT, bounded},
};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet},
    pin::Pin,
    time::{Duration, Instant},
};
use x3_proto::{deck as wire, payload::crc32};

/// Moxfield sends every detail of every card; 1.7 MB was the largest seen.
const DECK_CAP: usize = 6 * 1024 * 1024;
/// Different cards of one deck to look up. A cube has more; a deck does not.
const CARDS_MAX: usize = 600;
/// Different related cards to look up.
const PARTS_MAX: usize = 300;
/// Tokens the page is offered for one deck.
const OFFER_MAX: usize = 200;

/// A deck on one of the two sites.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Link {
    pub source: &'static str,
    pub key: String,
}
impl Link {
    /// Accepts only the sites' own deck pages, so the companion never fetches
    /// an address of the sender's choosing.
    pub fn parse(url: &str) -> Result<Self> {
        let bad = || Error(400, "invalid_link");
        let url = url.trim();
        if url.is_empty() || url.len() > 500 {
            return Err(bad());
        }
        let url = if url.contains("://") {
            url.to_owned()
        } else {
            format!("https://{url}")
        };
        let url = reqwest::Url::parse(&url).map_err(|_| bad())?;
        if !matches!(url.scheme(), "https" | "http")
            || url.port().is_some()
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return Err(bad());
        }
        let mut path = url.path_segments().ok_or_else(bad)?;
        let (first, key) = (path.next(), path.next().unwrap_or(""));
        if first != Some("decks") {
            return Err(bad());
        }
        let host = url.host_str().unwrap_or("");
        let source = match host.strip_prefix("www.").unwrap_or(host) {
            "moxfield.com"
                if (6..=40).contains(&key.len())
                    && key
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')) =>
            {
                "moxfield"
            }
            "archidekt.com"
                if (1..=12).contains(&key.len()) && key.bytes().all(|b| b.is_ascii_digit()) =>
            {
                "archidekt"
            }
            _ => return Err(bad()),
        };
        Ok(Self {
            source,
            key: key.to_owned(),
        })
    }
    /// The deck's page, for people.
    pub fn page(&self) -> String {
        format!("https://{}.com/decks/{}", self.source, self.key)
    }
    fn api(&self) -> String {
        if self.source == "moxfield" {
            format!("https://api2.moxfield.com/v3/decks/all/{}", self.key)
        } else {
            format!("https://archidekt.com/api/decks/{}/", self.key)
        }
    }
}

type Answer<'a, T> = Pin<Box<dyn std::future::Future<Output = Result<T>> + Send + 'a>>;
/// Where decks come from; tests use a fake.
pub trait Sites: Send + Sync {
    fn deck<'a>(&'a self, link: &'a Link) -> Answer<'a, Value>;
}
pub struct Web {
    client: reqwest::Client,
    /// One request a second at most, over both sites.
    next: tokio::sync::Mutex<Instant>,
}
impl Web {
    pub fn new() -> Result<Self> {
        Ok(Self {
            client: reqwest::Client::builder()
                .https_only(true)
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(20))
                .user_agent(USER_AGENT)
                .build()
                .map_err(|_| invalid())?,
            next: tokio::sync::Mutex::new(Instant::now()),
        })
    }
}
impl Sites for Web {
    fn deck<'a>(&'a self, link: &'a Link) -> Answer<'a, Value> {
        Box::pin(async move {
            let mut next = self.next.lock().await;
            tokio::time::sleep_until((*next).into()).await;
            *next = Instant::now() + Duration::from_secs(1);
            let response = self
                .client
                .get(link.api())
                .header("Accept", "application/json")
                .send()
                .await
                .map_err(|_| Error(502, "deck_site_failed"))?;
            match response.status().as_u16() {
                // Private decks look the same as decks that are gone.
                401 | 403 | 404 => return Err(Error(404, "deck_not_found")),
                429 | 503 => {
                    *next = Instant::now() + Duration::from_secs(60);
                    return Err(Error(502, "deck_site_failed"));
                }
                _ => {}
            }
            let bytes = bounded(response, DECK_CAP)
                .await
                .map_err(|_| Error(502, "deck_site_failed"))?;
            serde_json::from_slice(&bytes).map_err(|_| Error(502, "deck_site_failed"))
        })
    }
}

/// One side of a token, as the page offers it.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Entry {
    /// Scryfall's oracle ID and the side: the same for every printing.
    pub key: String,
    pub scryfall_id: String,
    pub face: u8,
    pub name: String,
    /// "2/2", or a word such as "Artifact" or "Emblem".
    pub note: String,
    pub type_line: String,
    pub thumb: Option<String>,
    pub wanted: bool,
}
#[derive(Debug, Clone, Serialize)]
pub struct Found {
    pub name: String,
    pub entries: Vec<Entry>,
}

fn text<'a>(v: &'a Value, k: &str) -> &'a str {
    v.get(k).and_then(Value::as_str).unwrap_or("")
}
/// The site's name for a deck, cut at a word to fit; the author can change it.
fn deck_name(s: &str) -> String {
    let cut = short(s, wire::NAME_CAP);
    let whole = cut.len() >= short(s, usize::MAX).len();
    let name = match cut.rfind(' ') {
        Some(n) if !whole => &cut[..n],
        _ => &cut,
    };
    // Do not end in the middle of a bracket.
    let name = match name.rfind('(') {
        Some(n) if n > 0 && !whole && !name[n..].contains(')') => &name[..n],
        _ => name,
    };
    name.trim_end().to_owned()
}
/// At most `max` bytes, without control characters, cut between characters.
fn short(s: &str, max: usize) -> String {
    let mut out = String::new();
    for c in s.trim().chars().filter(|c| !c.is_control()) {
        if out.len() + c.len_utf8() > max {
            break;
        }
        out.push(c);
    }
    out.trim_end().to_owned()
}
fn uuid_of(s: &str) -> Option<String> {
    uuid::Uuid::parse_str(s).ok().map(|u| u.to_string())
}
fn is_token(card: &Value) -> bool {
    matches!(text(card, "layout"), "token" | "double_faced_token" | "emblem")
        // Placeholders for double-faced cards in a sleeve, not for play.
        && !text(card, "name").contains("Checklist")
}
/// Every kind of thing a player keeps beside the deck.
fn beside_the_deck(type_line: &str) -> bool {
    ["Token", "Emblem", "Card", "Dungeon"]
        .iter()
        .any(|t| type_line.starts_with(t))
}

async fn cards(source: &dyn Source, ids: &[String]) -> Result<Vec<Value>> {
    let mut out = Vec::new();
    for some in ids.chunks(75) {
        out.extend(source.cards(some).await?);
    }
    Ok(out)
}

/// The deck's name and tokens. Moxfield lists the tokens itself. Archidekt
/// gives the cards; Scryfall knows which tokens those make.
pub async fn read(link: &Link, deck: &Value, source: &dyn Source) -> Result<Found> {
    let failed = || Error(502, "deck_site_failed");
    let mut name = deck_name(text(deck, "name"));
    if name.is_empty() {
        name = "Deck".into();
    }
    let mut tokens = Vec::new();
    if link.source == "moxfield" {
        let list = deck
            .get("tokens")
            .and_then(Value::as_array)
            .ok_or_else(failed)?;
        let mut ids: Vec<String> = Vec::new();
        for t in list {
            if t.get("isToken").and_then(Value::as_bool) == Some(true)
                && let Some(id) = uuid_of(text(t, "scryfall_id"))
                && !ids.contains(&id)
            {
                ids.push(id);
            }
        }
        ids.truncate(PARTS_MAX);
        tokens = cards(source, &ids).await?;
    } else {
        let list = deck
            .get("cards")
            .and_then(Value::as_array)
            .ok_or_else(failed)?;
        let outside: HashSet<&str> = deck
            .get("categories")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|c| c.get("includedInDeck").and_then(Value::as_bool) == Some(false))
            .map(|c| text(c, "name"))
            .collect();
        let mut ids = Vec::new();
        let mut aside = HashSet::new();
        for c in list {
            let Some(id) = c.get("card").and_then(|c| uuid_of(text(c, "uid"))) else {
                continue;
            };
            let first = c.get("categories").and_then(|c| c.get(0));
            if first
                .and_then(Value::as_str)
                .is_some_and(|c| outside.contains(c))
            {
                aside.insert(id.clone());
            }
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
        if ids.len() > CARDS_MAX {
            return Err(Error(422, "deck_too_big"));
        }
        let mut parts: Vec<String> = Vec::new();
        for c in cards(source, &ids).await? {
            if is_token(&c) {
                // The owner chose this printing, so it goes first.
                tokens.push(c);
                continue;
            }
            // The maybeboard makes no tokens.
            if uuid_of(text(&c, "id")).is_some_and(|id| aside.contains(&id)) {
                continue;
            }
            for p in c
                .get("all_parts")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                if (text(p, "component") == "token" || beside_the_deck(text(p, "type_line")))
                    && let Some(id) = uuid_of(text(p, "id"))
                    && !ids.contains(&id)
                    && !parts.contains(&id)
                {
                    parts.push(id);
                }
            }
        }
        parts.truncate(PARTS_MAX);
        tokens.extend(cards(source, &parts).await?);
    }
    Ok(Found {
        name,
        entries: entries(&tokens),
    })
}

/// One entry per side of each different token, creatures first, then by name.
/// The first printing of a token wins.
fn entries(cards: &[Value]) -> Vec<Entry> {
    let mut out: Vec<Entry> = Vec::new();
    let mut seen = HashSet::new();
    for c in cards.iter().filter(|c| is_token(c)) {
        let Some(id) = uuid_of(text(c, "id")) else {
            continue;
        };
        let faces: Vec<&Value> = match c.get("card_faces").and_then(Value::as_array) {
            Some(f) if c.get("image_uris").is_none() => f.iter().take(2).collect(),
            _ => vec![c],
        };
        let oracle = uuid_of(text(c, "oracle_id"))
            .or_else(|| uuid_of(text(faces[0], "oracle_id")))
            .unwrap_or_else(|| id.clone());
        if !seen.insert(oracle.clone()) {
            continue;
        }
        for (i, f) in faces.iter().enumerate() {
            let images = f.get("image_uris");
            let name = short(text(f, "name"), wire::TOKEN_NAME_CAP);
            if images.is_none() || name.is_empty() {
                continue;
            }
            let type_line = short(text(f, "type_line"), 120);
            out.push(Entry {
                key: format!("{oracle}:{i}"),
                scryfall_id: id.clone(),
                face: i as u8,
                note: note(f, &type_line),
                name,
                type_line,
                thumb: images
                    .map(|v| text(v, "small"))
                    .filter(|u| u.starts_with("https://cards.scryfall.io/"))
                    .map(str::to_owned),
                wanted: true,
            });
        }
    }
    out.sort_by_cached_key(|e| {
        let group = if e.type_line.contains("Creature") {
            0
        } else if e.type_line.starts_with("Token") {
            1
        } else {
            2
        };
        (group, e.name.to_lowercase(), e.key.clone())
    });
    out.truncate(OFFER_MAX);
    out
}
fn note(face: &Value, type_line: &str) -> String {
    let (p, t) = (text(face, "power"), text(face, "toughness"));
    if !p.is_empty() && !t.is_empty() {
        return short(&format!("{p}/{t}"), wire::NOTE_CAP);
    }
    for (is, word) in [
        ("Emblem", "Emblem"),
        ("Dungeon", "Dungeon"),
        ("Card", "Helper"),
    ] {
        if type_line.starts_with(is) {
            return word.into();
        }
    }
    ["Artifact", "Enchantment", "Land"]
        .iter()
        .find(|w| type_line.contains(**w))
        .map_or("Token", |w| w)
        .into()
}

/// Ticks what the author had ticked before, and everything new while there is
/// room. A second look at a deck therefore keeps the author's choices.
fn choose(entries: &mut [Entry], before: Option<&HashMap<String, bool>>) {
    for e in entries.iter_mut() {
        e.wanted = before.and_then(|b| b.get(&e.key)).copied().unwrap_or(true);
    }
    // Known choices keep their place if new tokens overfill the deck.
    let known = |e: &Entry| before.is_some_and(|b| b.contains_key(&e.key));
    let mut room =
        wire::MAX_TOKENS.saturating_sub(entries.iter().filter(|e| e.wanted && known(e)).count());
    for e in entries.iter_mut().filter(|e| e.wanted && !known(e)) {
        e.wanted = room > 0;
        room = room.saturating_sub(1);
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Row {
    #[serde(flatten)]
    pub entry: Entry,
    /// `ready`, `waiting`, `failed` or `off`.
    pub state: &'static str,
    pub sha256: Option<String>,
}
#[derive(Debug, Clone, Serialize)]
pub struct Stored {
    pub id: String,
    pub source: String,
    pub url: String,
    pub name: String,
    pub updated: i64,
    pub tokens: Vec<Row>,
}

/// Decks, their tokens and pictures, and the list the device copies.
pub(crate) const SCHEMA: &str = "
  CREATE TABLE IF NOT EXISTS decks(id TEXT PRIMARY KEY,source TEXT NOT NULL,site_key TEXT NOT NULL,name TEXT NOT NULL,created INTEGER NOT NULL,updated INTEGER NOT NULL,UNIQUE(source,site_key));
  CREATE TABLE IF NOT EXISTS deck_tokens(deck TEXT NOT NULL REFERENCES decks(id) ON DELETE CASCADE,position INTEGER NOT NULL,key TEXT NOT NULL,scryfall_id TEXT NOT NULL,face INTEGER NOT NULL,name TEXT NOT NULL,note TEXT NOT NULL,type_line TEXT NOT NULL,thumb TEXT,wanted INTEGER NOT NULL,sha256 TEXT,attempts INTEGER NOT NULL DEFAULT 0,retry_at INTEGER,failed INTEGER NOT NULL DEFAULT 0,PRIMARY KEY(deck,key));
  CREATE TABLE IF NOT EXISTS deck_pictures(sha256 TEXT PRIMARY KEY,payload BLOB NOT NULL);
  CREATE TABLE IF NOT EXISTS deck_list(id INTEGER PRIMARY KEY CHECK(id=1),sha256 TEXT,payload BLOB,held TEXT,missing INTEGER,reported INTEGER);
  INSERT OR IGNORE INTO deck_list(id) VALUES(1);";

/// A token whose picture is still to make: deck, key, card, side.
type Todo = (String, String, String, u8);

impl Database {
    pub fn decks(&self) -> Result<Vec<Stored>> {
        let c = self.lock()?;
        let mut q =
            c.prepare("SELECT id,source,site_key,name,updated FROM decks ORDER BY created,rowid")?;
        let mut decks = q
            .query_map([], |r| {
                let (source, key): (String, String) = (r.get(1)?, r.get(2)?);
                Ok(Stored {
                    id: r.get(0)?,
                    url: format!("https://{source}.com/decks/{key}"),
                    source,
                    name: r.get(3)?,
                    updated: r.get(4)?,
                    tokens: Vec::new(),
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut q = c.prepare(
            "SELECT key,scryfall_id,face,name,note,type_line,thumb,wanted,sha256,failed
  FROM deck_tokens WHERE deck=?1 ORDER BY position",
        )?;
        for d in &mut decks {
            d.tokens = q
                .query_map([&d.id], |r| {
                    let wanted = r.get(7)?;
                    let sha256: Option<String> = r.get(8)?;
                    Ok(Row {
                        state: match (wanted, &sha256, r.get(9)?) {
                            (false, ..) => "off",
                            (_, Some(_), _) => "ready",
                            (_, _, true) => "failed",
                            _ => "waiting",
                        },
                        sha256,
                        entry: Entry {
                            key: r.get(0)?,
                            scryfall_id: r.get(1)?,
                            face: r.get(2)?,
                            name: r.get(3)?,
                            note: r.get(4)?,
                            type_line: r.get(5)?,
                            thumb: r.get(6)?,
                            wanted,
                        },
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
        }
        Ok(decks)
    }
    fn deck_link(&self, id: &str) -> Result<Link> {
        let row: Option<(String, String)> = self
            .lock()?
            .query_row("SELECT source,site_key FROM decks WHERE id=?1", [id], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .optional()?;
        let (source, key) = row.ok_or(Error(404, "not_found"))?;
        Ok(Link {
            source: if source == "moxfield" {
                "moxfield"
            } else {
                "archidekt"
            },
            key,
        })
    }
    /// The deck's ID and which tokens the author had ticked.
    fn deck_choices(&self, link: &Link) -> Result<Option<(String, HashMap<String, bool>)>> {
        let c = self.lock()?;
        let id: Option<String> = c
            .query_row(
                "SELECT id FROM decks WHERE source=?1 AND site_key=?2",
                params![link.source, link.key],
                |r| r.get(0),
            )
            .optional()?;
        let Some(id) = id else {
            return Ok(None);
        };
        let mut q = c.prepare("SELECT key,wanted FROM deck_tokens WHERE deck=?1")?;
        let choices = q
            .query_map([&id], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(Some((id, choices)))
    }
    /// Adds the deck, or replaces its tokens. Pictures already made are kept.
    pub fn put_deck(&self, link: &Link, name: &str, entries: &[Entry]) -> Result<String> {
        let wanted = entries.iter().filter(|e| e.wanted).count();
        if wanted == 0 || wanted > wire::MAX_TOKENS || entries.len() > OFFER_MAX {
            return Err(invalid());
        }
        let mut c = self.lock()?;
        let tx = c.transaction()?;
        let old: Option<String> = tx
            .query_row(
                "SELECT id FROM decks WHERE source=?1 AND site_key=?2",
                params![link.source, link.key],
                |r| r.get(0),
            )
            .optional()?;
        let id = if let Some(id) = old {
            tx.execute(
                "UPDATE decks SET name=?2,updated=?3 WHERE id=?1",
                params![id, name, now()],
            )?;
            id
        } else {
            let count: u32 = tx.query_row("SELECT count(*) FROM decks", [], |r| r.get(0))?;
            if count as usize >= wire::MAX_DECKS {
                return Err(Error(409, "too_many_decks"));
            }
            let id = uuid::Uuid::new_v4().simple().to_string()[..8].to_owned();
            tx.execute(
                "INSERT INTO decks VALUES(?1,?2,?3,?4,?5,?5)",
                params![id, link.source, link.key, name, now()],
            )?;
            id
        };
        // The picture of the same side of the same printing, in any deck.
        let mut made: HashMap<(String, u8), String> = HashMap::new();
        {
            let mut q = tx.prepare(
                "SELECT DISTINCT scryfall_id,face,sha256 FROM deck_tokens WHERE sha256 IS NOT NULL",
            )?;
            for row in q.query_map([], |r| Ok(((r.get(0)?, r.get(1)?), r.get(2)?)))? {
                let (k, v) = row?;
                made.insert(k, v);
            }
        }
        tx.execute("DELETE FROM deck_tokens WHERE deck=?1", [&id])?;
        for (i, e) in entries.iter().enumerate() {
            tx.execute(
                "INSERT INTO deck_tokens(deck,position,key,scryfall_id,face,name,note,type_line,thumb,wanted,sha256)
  VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)",
                params![
                    id,
                    i as u32,
                    e.key,
                    e.scryfall_id,
                    e.face,
                    e.name,
                    e.note,
                    e.type_line,
                    e.thumb,
                    e.wanted,
                    made.get(&(e.scryfall_id.clone(), e.face))
                ],
            )?;
        }
        publish(&tx)?;
        tx.commit()?;
        Ok(id)
    }
    pub fn remove_deck(&self, id: &str) -> Result<()> {
        let mut c = self.lock()?;
        let tx = c.transaction()?;
        if tx.execute("DELETE FROM decks WHERE id=?1", [id])? == 0 {
            return Err(Error(404, "not_found"));
        }
        publish(&tx)?;
        tx.commit()?;
        Ok(())
    }
    fn deck_todo(&self) -> Result<Option<Todo>> {
        Ok(self
            .lock()?
            .query_row(
                "SELECT deck,key,scryfall_id,face FROM deck_tokens
  WHERE wanted AND sha256 IS NULL AND NOT failed AND COALESCE(retry_at,0)<=?1
  ORDER BY attempts,rowid LIMIT 1",
                [now()],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?)
    }
    fn deck_made(&self, todo: &Todo, outcome: std::result::Result<&[u8], Error>) -> Result<()> {
        let (deck, key, card, face) = todo;
        let mut c = self.lock()?;
        let tx = c.transaction()?;
        match outcome {
            Ok(payload) => {
                x3_proto::payload::TokenHeader::payload(payload)
                    .map_err(|_| Error(422, "conversion_failed"))?;
                let sha = hash(payload);
                tx.execute(
                    "INSERT OR IGNORE INTO deck_pictures VALUES(?1,?2)",
                    params![sha, payload],
                )?;
                tx.execute(
                    "UPDATE deck_tokens SET sha256=?3,failed=0,retry_at=NULL WHERE scryfall_id=?1 AND face=?2",
                    params![card, face, sha],
                )?;
            }
            Err(e) => {
                // Gaps of 30, 60, 120 and 240 s, as for jobs.
                tx.execute(
                    "UPDATE deck_tokens SET attempts=attempts+1,retry_at=?3+(30<<attempts),
  failed=(?4 OR attempts+1>=?5) WHERE deck=?1 AND key=?2",
                    params![
                        deck,
                        key,
                        now(),
                        !matches!(e.0, 502 | 503 | 507),
                        PREPARE_ATTEMPTS
                    ],
                )?;
            }
        }
        publish(&tx)?;
        tx.commit()?;
        Ok(())
    }
    /// Records what the device holds; gives the current list's hash and length.
    pub fn deck_report(&self, have: wire::Have<'_>) -> Result<Option<(String, usize)>> {
        let c = self.lock()?;
        c.execute(
            "UPDATE deck_list SET held=?1,missing=?2,reported=?3",
            params![have.list, have.missing as u32, now()],
        )?;
        let (sha, len): (Option<String>, Option<u32>) =
            c.query_row("SELECT sha256,length(payload) FROM deck_list", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?;
        Ok(sha.zip(len.map(|n| n as usize)))
    }
    /// Whether the X3 has the current list and all its pictures. `None`
    /// until a device has asked.
    fn deck_on_device(&self) -> Result<Option<(bool, u32)>> {
        Ok(self.lock()?.query_row(
            "SELECT reported,sha256 IS held AND missing=0,missing FROM deck_list",
            [],
            |r| {
                Ok(match r.get::<_, Option<i64>>(0)? {
                    Some(_) => Some((r.get(1)?, r.get(2)?)),
                    None => None,
                })
            },
        )?)
    }
    /// The published list, or a picture, by hash.
    pub fn deck_file(&self, sha: &str) -> Result<Vec<u8>> {
        self.lock()?
            .query_row(
                "SELECT payload FROM deck_list WHERE sha256=?1
  UNION ALL SELECT payload FROM deck_pictures WHERE sha256=?1 LIMIT 1",
                [sha],
                |r| r.get(0),
            )
            .optional()?
            .ok_or(Error(404, "not_found"))
    }
}

/// Builds the list the device copies, once every token has been tried. Until
/// then the last list stays, so an update never takes a deck away meanwhile.
/// A token that failed is left out; it joins when a later try works.
fn publish(tx: &rusqlite::Transaction<'_>) -> Result<()> {
    let waiting: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM deck_tokens WHERE wanted AND sha256 IS NULL AND attempts=0)",
        [],
        |r| r.get(0),
    )?;
    if waiting {
        return Ok(());
    }
    let encode = |_| Error(503, "unavailable");
    let mut decks = Vec::new();
    let mut tokens = Vec::new();
    let mut n = 0;
    let mut q = tx.prepare("SELECT id,source,name FROM decks ORDER BY created,rowid")?;
    let mut t = tx.prepare(
        "SELECT sha256,name,note FROM deck_tokens WHERE deck=?1 AND wanted AND sha256 IS NOT NULL ORDER BY position",
    )?;
    let mut rows = q.query([])?;
    while let Some(r) = rows.next()? {
        let (id, source, name): (String, String, String) = (r.get(0)?, r.get(1)?, r.get(2)?);
        let mut own = 0;
        let mut of_deck = t.query([&id])?;
        while let Some(r) = of_deck.next()? {
            let (sha, name, note): (String, String, String) = (r.get(0)?, r.get(1)?, r.get(2)?);
            let mut sha256 = [0; 32];
            x3_proto::sign::decode_hex(&sha, &mut sha256).ok_or(Error(503, "unavailable"))?;
            let t = wire::Token {
                sha256,
                name: &name,
                note: &note,
            };
            tokens.extend(t.encode().map_err(encode)?);
            own += 1;
        }
        if own == 0 {
            continue;
        }
        n += own;
        let d = wire::Deck {
            id: &id,
            name: &name,
            tokens: own,
            source: if source == "moxfield" { b'm' } else { b'a' },
        };
        decks.push(d.encode().map_err(encode)?);
    }
    let list = if decks.is_empty() {
        None
    } else {
        let mut body = decks.concat();
        body.extend(tokens);
        let header = wire::Header {
            decks: decks.len(),
            tokens: n,
            crc: crc32(&body),
        };
        let mut list = header.encode().map_err(encode)?.to_vec();
        list.extend(body);
        Some(list)
    };
    tx.execute(
        "UPDATE deck_list SET sha256=?1,payload=?2",
        params![list.as_deref().map(hash), list],
    )?;
    tx.execute(
        "DELETE FROM deck_pictures WHERE sha256 NOT IN (SELECT sha256 FROM deck_tokens WHERE sha256 IS NOT NULL)",
        [],
    )?;
    Ok(())
}

/// What the page shows before a deck is queued.
#[derive(Debug, Clone, Serialize)]
pub struct Look {
    pub id: Option<String>,
    pub source: &'static str,
    pub url: String,
    pub max: usize,
    #[serde(flatten)]
    pub found: Found,
}
/// Decks looked at lately, so queueing one does not fetch it again.
pub type Recent = std::sync::Mutex<HashMap<String, (Instant, Found)>>;
const RECENT_FOR: Duration = Duration::from_secs(15 * 60);

impl App {
    async fn find_deck(&self, link: &Link, fresh: bool) -> Result<Found> {
        let page = link.page();
        if !fresh
            && let Ok(recent) = self.recent.lock()
            && let Some((at, found)) = recent.get(&page)
            && at.elapsed() < RECENT_FOR
        {
            return Ok(found.clone());
        }
        let deck = self.sites.deck(link).await?;
        let found = read(link, &deck, &*self.source).await?;
        if let Ok(mut recent) = self.recent.lock() {
            recent.retain(|_, (at, _)| at.elapsed() < RECENT_FOR);
            if recent.len() >= 16 {
                recent.clear();
            }
            recent.insert(page, (Instant::now(), found.clone()));
        }
        Ok(found)
    }
    pub async fn look(&self, url: &str) -> Result<Look> {
        let link = Link::parse(url)?;
        let mut found = self.find_deck(&link, true).await?;
        let before = self.db.deck_choices(&link)?;
        choose(&mut found.entries, before.as_ref().map(|(_, c)| c));
        Ok(Look {
            id: before.map(|(id, _)| id),
            source: link.source,
            url: link.page(),
            max: wire::MAX_TOKENS,
            found,
        })
    }
    /// Queues the ticked tokens (`keys`) of the deck at `url`.
    pub async fn queue_deck(&self, url: &str, name: &str, keys: &[String]) -> Result<String> {
        let link = Link::parse(url)?;
        let mut found = self.find_deck(&link, false).await?;
        let mut n = 0;
        for e in &mut found.entries {
            e.wanted = keys.contains(&e.key);
            n += usize::from(e.wanted);
        }
        // A key the deck does not have means the page is out of date.
        if n != keys.len() {
            return Err(Error(409, "conflict"));
        }
        let name = match short(name, wire::NAME_CAP) {
            n if n.is_empty() => found.name,
            n => n,
        };
        self.db.put_deck(&link, &name, &found.entries)
    }
    /// Reads the deck again, keeping the author's name and choices.
    pub async fn update_deck(&self, id: &str) -> Result<Value> {
        let link = self.db.deck_link(id)?;
        let mut found = self.find_deck(&link, true).await?;
        let (_, before) = self
            .db
            .deck_choices(&link)?
            .ok_or(Error(404, "not_found"))?;
        choose(&mut found.entries, Some(&before));
        let added = found
            .entries
            .iter()
            .filter(|e| e.wanted && !before.contains_key(&e.key))
            .count();
        let removed = before
            .iter()
            .filter(|(k, wanted)| **wanted && !found.entries.iter().any(|e| e.key == **k))
            .count();
        // A site that lost the deck's tokens must not empty the X3's copy.
        if !found.entries.iter().any(|e| e.wanted) {
            return Err(Error(422, "no_tokens"));
        }
        let name = self
            .db
            .decks()?
            .into_iter()
            .find(|d| d.id == id)
            .ok_or(Error(404, "not_found"))?
            .name;
        self.db.put_deck(&link, &name, &found.entries)?;
        Ok(serde_json::json!({"added": added, "removed": removed}))
    }
    pub fn deck_overview(&self) -> Result<Value> {
        let device = self
            .db
            .deck_on_device()?
            .map(|(current, missing)| serde_json::json!({"current": current, "missing": missing}));
        Ok(serde_json::json!({
            "decks": self.db.decks()?,
            "max": wire::MAX_DECKS,
            "device": device,
        }))
    }
}

/// Prepares one deck picture. False if there is none to do now.
pub async fn prepare_one(app: &App) -> Result<bool> {
    let Some(todo) = app.db.deck_todo()? else {
        return Ok(false);
    };
    let made = app
        .token(TokenSpec {
            scryfall_id: todo.2.clone(),
            face: todo.3,
            shape: Shape {
                fit: "contain".into(),
                orientation: "auto".into(),
            },
        })
        .await;
    if made == Err(Error(503, "busy")) {
        return Ok(false);
    }
    app.db.deck_made(&todo, made.as_deref().map_err(|e| *e))?;
    Ok(true)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LookRequest {
    pub url: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeckRequest {
    pub url: String,
    #[serde(default)]
    pub name: String,
    pub keys: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn long_deck_names_end_well() {
        let precon = "Counter Intelligence (Edge of Eternities Commander Precon Decklist)";
        for (name, want) in [
            (precon, "Counter Intelligence"),
            ("Robots (mine)", "Robots (mine)"),
            (&"żółw ".repeat(20), "żółw ".repeat(7).trim_end()),
            (&"x".repeat(80), &"x".repeat(60)),
            ("  two\nlines ", "twolines"),
        ] {
            let got = deck_name(name);
            assert!(got.len() <= wire::NAME_CAP);
            assert_eq!(got, want);
        }
    }
}
