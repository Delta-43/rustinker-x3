//! Decks from a link to the X3's card (ADR 034), with fake sites.
use axum::{Router, body::Body, http::Request};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{Arc, Mutex},
};
use tower::ServiceExt;
use x3_companion::{
    Error, Result,
    auth::Auth,
    db::Database,
    decks::{Link, Sites, prepare_one, read},
    server::{self, App},
    upstream::{Source, TokenSpec},
};
use x3_core::{
    decks::{Files, List, sync},
    receive::{Net, NetError, Target},
    thumb::Thumb,
};
use x3_proto::{config::Companion, deck as wire};

const DEV: &str = "development-test-token-not-a-real-credential";
const DEVICE: &str = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
type Later<'a, T> = std::pin::Pin<Box<dyn std::future::Future<Output = Result<T>> + Send + 'a>>;

struct Temp(PathBuf);
impl Temp {
    fn new() -> Self {
        let p = std::env::temp_dir().join(format!("x3-decks-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&p).unwrap();
        Self(p)
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A made-up card ID; `n` also picks the grey of its picture.
fn id(n: u8) -> String {
    format!("00000000-0000-4000-8000-0000000000{n:02x}")
}
fn token(n: u8, oracle: u8, name: &str, type_line: &str, pt: Option<(&str, &str)>) -> Value {
    let mut c = json!({"id": id(n), "oracle_id": id(oracle), "name": name, "layout": "token",
        "type_line": type_line, "image_uris": {"small": "https://cards.scryfall.io/small/x.jpg"}});
    if let Some((p, t)) = pt {
        c["power"] = p.into();
        c["toughness"] = t.into();
    }
    c
}
fn library() -> Vec<Value> {
    let two = json!({"id": id(6), "oracle_id": id(106), "name": "Incubator // Phyrexian",
        "layout": "double_faced_token", "type_line": "Token Artifact // Token Artifact Creature",
        "card_faces": [
            {"name": "Incubator", "type_line": "Token Artifact — Incubator", "image_uris": {"small": "https://evil.example/x.jpg"}},
            {"name": "Phyrexian", "type_line": "Token Artifact Creature — Phyrexian", "power": "0", "toughness": "0", "image_uris": {}}]});
    let mut maker =
        json!({"id": id(20), "name": "Maker", "layout": "normal", "type_line": "Sorcery"});
    maker["all_parts"] = json!([
        {"component": "combo_piece", "id": id(20), "type_line": "Sorcery", "name": "Maker"},
        {"component": "token", "id": id(1), "type_line": "Token Creature — Golem", "name": "Golem"},
        {"component": "token", "id": id(2), "type_line": "Token Artifact — Treasure", "name": "Treasure"},
        {"component": "combo_piece", "id": id(4), "type_line": "Card", "name": "City's Blessing"},
        {"component": "combo_piece", "id": id(7), "type_line": "Card", "name": "Set Checklist 2"},
        {"component": "combo_piece", "id": id(21), "type_line": "Creature", "name": "Friend"}]);
    let mut maybe =
        json!({"id": id(22), "name": "Maybe", "layout": "normal", "type_line": "Sorcery"});
    maybe["all_parts"] =
        json!([{"component": "token", "id": id(5), "type_line": "Token Creature", "name": "Bird"}]);
    vec![
        token(
            1,
            101,
            "Golem",
            "Token Artifact Creature — Golem",
            Some(("3", "3")),
        ),
        token(2, 102, "Treasure", "Token Artifact — Treasure", None),
        token(3, 102, "Treasure", "Token Artifact — Treasure", None),
        token(4, 104, "City's Blessing", "Card", None),
        token(5, 105, "Bird", "Token Creature — Bird", Some(("2", "2"))),
        two,
        token(7, 107, "Set Checklist 2", "Card", None),
        maker,
        maybe,
    ]
}
fn moxfield(name: &str, tokens: &[u8]) -> Value {
    let mut list: Vec<Value> = tokens
        .iter()
        .map(|n| json!({"isToken": true, "scryfall_id": id(*n)}))
        .collect();
    list.push(json!({"isToken": false, "scryfall_id": id(20)}));
    json!({"name": name, "tokens": list})
}

/// Both the deck site and Scryfall; `down` pictures fail with that status.
#[derive(Default)]
struct World {
    decks: Mutex<BTreeMap<String, Value>>,
    down: Mutex<BTreeMap<String, u16>>,
    pictures: Mutex<Vec<(String, u8)>>,
}
impl Sites for World {
    fn deck<'a>(&'a self, link: &'a Link) -> Later<'a, Value> {
        Box::pin(async move {
            self.decks
                .lock()
                .unwrap()
                .get(&link.key)
                .cloned()
                .ok_or(Error(404, "deck_not_found"))
        })
    }
}
impl Source for World {
    fn image<'a>(&'a self, spec: &'a TokenSpec) -> Later<'a, Vec<u8>> {
        Box::pin(async move {
            if let Some(status) = self.down.lock().unwrap().get(&spec.scryfall_id) {
                return Err(Error(*status, "upstream_failed"));
            }
            self.pictures
                .lock()
                .unwrap()
                .push((spec.scryfall_id.clone(), spec.face));
            let n = u8::from_str_radix(&spec.scryfall_id[34..], 16).unwrap();
            let grey = n * 25 + spec.face * 90;
            let image = image::GrayImage::from_pixel(100, 140, image::Luma([grey]));
            let mut out = std::io::Cursor::new(Vec::new());
            image.write_to(&mut out, image::ImageFormat::Png).unwrap();
            Ok(out.into_inner())
        })
    }
    fn search<'a>(&'a self, _: &'a str) -> Later<'a, Value> {
        Box::pin(async { Ok(json!({"data": []})) })
    }
    fn cards<'a>(&'a self, ids: &'a [String]) -> Later<'a, Vec<Value>> {
        assert!(ids.len() <= 75);
        Box::pin(async move {
            Ok(library()
                .into_iter()
                .filter(|c| ids.iter().any(|i| c["id"] == *i))
                .collect())
        })
    }
}

fn app(dir: &Temp) -> (App, Arc<World>) {
    let db = Arc::new(Database::open(dir.0.join("db"), 64 * 1024 * 1024).unwrap());
    db.add_device("test", DEVICE).unwrap();
    let mut app = App::new(db, Auth::dev("127.0.0.1:0".parse().unwrap(), DEV).unwrap()).unwrap();
    let world = Arc::new(World::default());
    app.source = world.clone();
    app.sites = world.clone();
    (app, world)
}
async fn call(router: Router, method: &str, path: &str, key: &str, body: &str) -> (u16, Vec<u8>) {
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header("authorization", format!("Bearer {key}"))
        .header("content-type", "application/json")
        .body(Body::from(body.to_owned()))
        .unwrap();
    let r = router.oneshot(request).await.unwrap();
    let status = r.status().as_u16();
    let bytes = r.into_body().collect().await.unwrap().to_bytes();
    (status, bytes.to_vec())
}
async fn api(app: &App, method: &str, path: &str, body: Value) -> (u16, Value) {
    let body = if body.is_null() {
        String::new()
    } else {
        body.to_string()
    };
    let (s, b) = call(server::public(app.clone()), method, path, DEV, &body).await;
    (s, serde_json::from_slice(&b).unwrap_or(Value::Null))
}
/// Looks at a deck and queues what is ticked, less `skip`.
async fn queue(app: &App, url: &str, skip: &[&str]) -> (u16, Value) {
    let (s, look) = api(app, "POST", "/api/v1/decks/look", json!({"url": url})).await;
    assert_eq!(s, 200, "{look}");
    let keys: Vec<&Value> = look["entries"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["wanted"] == true && !skip.contains(&e["name"].as_str().unwrap()))
        .map(|e| &e["key"])
        .collect();
    api(
        app,
        "POST",
        "/api/v1/decks",
        json!({"url": url, "keys": keys}),
    )
    .await
}
async fn prepare(app: &App) {
    while prepare_one(app).await.unwrap() {}
}

/// The card, in memory.
#[derive(Default)]
struct Card(BTreeMap<String, Vec<u8>>, String);
impl Files for Card {
    fn len(&mut self, name: &str) -> std::result::Result<Option<usize>, x3_core::Error> {
        Ok(self.0.get(name).map(Vec::len))
    }
    fn read(
        &mut self,
        name: &str,
        at: usize,
        out: &mut [u8],
    ) -> std::result::Result<usize, x3_core::Error> {
        let f = &self.0[name];
        let n = out.len().min(f.len().saturating_sub(at));
        out[..n].copy_from_slice(&f[at..at + n]);
        Ok(n)
    }
    fn create(&mut self, name: &str) -> std::result::Result<(), x3_core::Error> {
        self.0.insert(name.into(), Vec::new());
        self.1 = name.into();
        Ok(())
    }
    fn write(&mut self, bytes: &[u8]) -> std::result::Result<(), x3_core::Error> {
        self.0.get_mut(&self.1).unwrap().extend(bytes);
        Ok(())
    }
    fn close(&mut self) -> std::result::Result<(), x3_core::Error> {
        Ok(())
    }
    fn remove(&mut self, name: &str) -> std::result::Result<(), x3_core::Error> {
        self.0.remove(name);
        Ok(())
    }
    fn each(&mut self, f: &mut dyn FnMut(&str, usize)) -> std::result::Result<(), x3_core::Error> {
        self.0.iter().for_each(|(n, b)| f(n, b.len()));
        Ok(())
    }
}
/// The firmware's HTTP client, straight into the companion's LAN router.
struct Direct(App, Vec<u8>, Vec<u8>);
impl Net for Direct {
    async fn open(&mut self, _: Target<'_>) -> std::result::Result<(), NetError> {
        self.1.clear();
        self.2.clear();
        Ok(())
    }
    fn random(&mut self, out: &mut [u8]) {
        out.fill(1);
    }
    async fn send(&mut self, bytes: &[u8]) -> std::result::Result<(), NetError> {
        self.1.extend(bytes);
        Ok(())
    }
    async fn recv(&mut self, out: &mut [u8]) -> std::result::Result<usize, NetError> {
        if !self.1.is_empty() {
            let text = String::from_utf8(std::mem::take(&mut self.1)).unwrap();
            let (head, body) = text.split_once("\r\n\r\n").unwrap();
            let mut first = head.split(' ');
            let (method, path) = (first.next().unwrap(), first.next().unwrap());
            let (s, b) = call(server::device(self.0.clone()), method, path, DEVICE, body).await;
            self.2 = format!("HTTP/1.1 {s} X\r\nContent-Length: {}\r\n\r\n", b.len()).into();
            self.2.extend(b);
        }
        let n = out.len().min(self.2.len());
        out[..n].copy_from_slice(&self.2[..n]);
        self.2.drain(..n);
        Ok(n)
    }
    async fn close(&mut self) {}
}
async fn receive(app: &App, card: &mut Card) -> x3_core::decks::Outcome {
    let cfg = format!("url=http://192.168.1.20:8788\ntoken={DEVICE}\n");
    let mut net = Direct(app.clone(), vec![], vec![]);
    let mut thumb = Box::new(Thumb::new());
    let companion = Companion::parse(cfg.as_bytes()).unwrap();
    sync(&mut net, card, &companion, false, &mut thumb, 99)
        .await
        .unwrap()
}

#[test]
fn only_deck_pages_of_the_two_sites() {
    for (url, source, key) in [
        (
            "https://moxfield.com/decks/Ab_3EXAMPLE-deck_0123x",
            "moxfield",
            "Ab_3EXAMPLE-deck_0123x",
        ),
        (
            " www.moxfield.com/decks/abcdef12/primer?x=1#top ",
            "moxfield",
            "abcdef12",
        ),
        (
            "https://archidekt.com/decks/12345678/example_deck",
            "archidekt",
            "12345678",
        ),
        ("http://www.archidekt.com/decks/1", "archidekt", "1"),
    ] {
        let l = Link::parse(url).unwrap();
        assert_eq!((l.source, l.key.as_str()), (source, key));
    }
    for bad in [
        "",
        "hello",
        "https://moxfield.com/",
        "https://moxfield.com/users/abcdefgh",
        "https://moxfield.com/decks/",
        "https://moxfield.com/decks/a%2f..%2fb",
        "https://moxfield.com/decks/../admin",
        "https://moxfield.com:8443/decks/abcdef12",
        "https://me:pw@moxfield.com/decks/abcdef12",
        "https://moxfield.com.evil.example/decks/abcdef12",
        "https://evil.example/https://moxfield.com/decks/abcdef12",
        "https://archidekt.com/decks/12ab",
        "https://archidekt.com/api/decks/12",
        "ftp://archidekt.com/decks/12",
        "file:///decks/12",
        "https://127.0.0.1/decks/12",
    ] {
        assert!(Link::parse(bad).is_err(), "{bad}");
    }
}

#[tokio::test]
async fn both_sites_give_the_same_tidy_list() {
    let world = World::default();
    let names = |f: &x3_companion::decks::Found| {
        f.entries
            .iter()
            .map(|e| format!("{} {}", e.name, e.note))
            .collect::<Vec<_>>()
    };
    // Two printings of Treasure are one token; both sides of 6 are offered.
    let link = Link::parse("moxfield.com/decks/abcdef12").unwrap();
    let f = read(&link, &moxfield("Robots", &[1, 2, 3, 4, 6, 7]), &world)
        .await
        .unwrap();
    assert_eq!(f.name, "Robots");
    assert_eq!(
        names(&f),
        [
            "Golem 3/3",
            "Phyrexian 0/0",
            "Incubator Artifact",
            "Treasure Artifact",
            "City's Blessing Helper"
        ]
    );
    assert_eq!(f.entries[1].face, 1);
    assert_eq!(f.entries[2].thumb, None, "only Scryfall's own pictures");
    assert!(f.entries[3].thumb.is_some());

    // Archidekt: the author's own Treasure (3) beats the one Maker lists (2),
    // and the maybeboard adds nothing.
    let link = Link::parse("archidekt.com/decks/12").unwrap();
    let deck = json!({"name": "Robots",
        "categories": [{"name": "Maybeboard", "includedInDeck": false}, {"name": "Sorcery", "includedInDeck": true}],
        "cards": [
            {"card": {"uid": id(20)}, "categories": ["Sorcery"]},
            {"card": {"uid": id(20)}, "categories": []},
            {"card": {"uid": id(22)}, "categories": ["Maybeboard"]},
            {"card": {"uid": id(3)}, "categories": ["Sorcery"]},
            {"card": {"uid": "../../x"}},
            {"nonsense": 1}]});
    let f = read(&link, &deck, &world).await.unwrap();
    assert_eq!(
        names(&f),
        ["Golem 3/3", "Treasure Artifact", "City's Blessing Helper"]
    );
    assert_eq!(f.entries[1].scryfall_id, id(3));

    // Answers that are not decks.
    for bad in [
        json!(null),
        json!([]),
        json!({"name": "x"}),
        json!({"tokens": 5, "cards": 5}),
    ] {
        assert!(read(&link, &bad, &world).await.is_err());
        let mox = Link::parse("moxfield.com/decks/abcdef12").unwrap();
        assert!(read(&mox, &bad, &world).await.is_err());
    }
    let many: Vec<Value> = (0..700)
        .map(|_| json!({"card": {"uid": uuid::Uuid::new_v4().to_string()}}))
        .collect();
    let big = read(&link, &json!({"cards": many}), &world).await;
    assert_eq!(big.unwrap_err(), Error(422, "deck_too_big"));
}

#[tokio::test]
async fn from_a_link_to_the_card_and_kept_in_step() {
    let dir = Temp::new();
    let (app, world) = app(&dir);
    let url = "https://moxfield.com/decks/abcdef12";
    let set = |tokens: &[u8]| {
        let deck = moxfield("Robots", tokens);
        world.decks.lock().unwrap().insert("abcdef12".into(), deck)
    };
    set(&[1, 2, 6]);
    let mut card = Card::default();
    // Nothing queued: the device hears "no decks".
    let o = receive(&app, &mut card).await;
    assert_eq!((o.supported, o.decks), (true, 0));

    assert_eq!(queue(&app, url, &["Treasure"]).await.0, 202);
    // Not published before every picture has been tried.
    assert_eq!(receive(&app, &mut card).await.decks, 0);
    prepare(&app).await;
    let (_, v) = api(&app, "GET", "/api/v1/decks", Value::Null).await;
    assert_eq!(v["device"]["current"], false);
    let o = receive(&app, &mut card).await;
    assert_eq!((o.decks, o.pictures, o.fetched, o.left), (1, 3, 3, 0));
    let (_, v) = api(&app, "GET", "/api/v1/decks", Value::Null).await;
    assert_eq!(v["device"], json!({"current": true, "missing": 0}));
    let deck = &v["decks"][0];
    assert_eq!(
        (&deck["name"], &deck["url"]),
        (&json!("Robots"), &json!(url))
    );
    let states: Vec<_> = deck["tokens"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["state"].clone())
        .collect();
    assert_eq!(states, ["ready", "ready", "ready", "off"]);

    // The site changes: Golem goes, Bird comes. The unticked Treasure stays
    // unticked, and only Bird's picture is made and fetched.
    set(&[2, 5, 6]);
    let id = deck["id"].as_str().unwrap().to_owned();
    world.pictures.lock().unwrap().clear();
    let update = format!("/api/v1/decks/{id}/update");
    let (s, v) = api(&app, "POST", &update, Value::Null).await;
    assert_eq!((s, v), (200, json!({"added": 1, "removed": 1})));
    // Until Bird is ready the X3 keeps the deck as it was.
    assert_eq!(receive(&app, &mut card).await.pictures, 3);
    prepare(&app).await;
    assert_eq!(world.pictures.lock().unwrap().len(), 1);
    let o = receive(&app, &mut card).await;
    assert_eq!((o.pictures, o.fetched, o.removed), (3, 1, 1));
    let l = List::load(&mut card).unwrap().unwrap();
    let mut b = [0; wire::DECK_LEN];
    l.deck(&mut card, 0, &mut b).unwrap();
    assert_eq!(
        wire::Deck::decode(&b).unwrap().id,
        id,
        "counts stay with the deck"
    );

    // A card that lost everything is filled again without the author's help.
    let o = receive(&app, &mut Card::default()).await;
    assert_eq!((o.fetched, o.left), (3, 0));

    // A deck site that forgets the tokens does not empty the deck.
    set(&[]);
    assert_eq!(api(&app, "POST", &update, Value::Null).await.0, 422);
    assert_eq!(receive(&app, &mut card).await.decks, 1);

    let path = format!("/api/v1/decks/{id}");
    assert_eq!(api(&app, "DELETE", &path, Value::Null).await.0, 204);
    assert_eq!(api(&app, "DELETE", &path, Value::Null).await.0, 404);
    receive(&app, &mut card).await;
    assert!(card.0.is_empty());
    let left: u32 = app
        .db
        .lock()
        .unwrap()
        .query_row("SELECT count(*) FROM deck_pictures", [], |r| r.get(0))
        .unwrap();
    assert_eq!(left, 0);
}

#[tokio::test]
async fn failed_pictures_do_not_hold_up_the_deck() {
    let dir = Temp::new();
    let (app, world) = app(&dir);
    let deck = moxfield("Robots", &[1, 2, 5]);
    world.decks.lock().unwrap().insert("abcdef12".into(), deck);
    world
        .down
        .lock()
        .unwrap()
        .extend([(id(1), 502), (id(2), 422)]);
    assert_eq!(queue(&app, "moxfield.com/decks/abcdef12", &[]).await.0, 202);
    prepare(&app).await;
    let mut card = Card::default();
    assert_eq!(receive(&app, &mut card).await.pictures, 1);
    let states = |v: &Value| -> Vec<Value> {
        v["decks"][0]["tokens"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["state"].clone())
            .collect()
    };
    let (_, v) = api(&app, "GET", "/api/v1/decks", Value::Null).await;
    assert_eq!(states(&v), ["ready", "waiting", "failed"]);
    // Scryfall is back: the try after the gap adds it.
    world.down.lock().unwrap().clear();
    app.db
        .lock()
        .unwrap()
        .execute("UPDATE deck_tokens SET retry_at=0", [])
        .unwrap();
    prepare(&app).await;
    assert_eq!(receive(&app, &mut card).await.pictures, 2);
    // The backup check covers deck pictures.
    let backup = dir.0.join("backup");
    app.db.backup(&backup).unwrap();
    assert_eq!(Database::restore_check(&backup).unwrap(), 2);
    let raw = rusqlite::Connection::open(&backup).unwrap();
    raw.execute("UPDATE deck_pictures SET payload=x'00'", [])
        .unwrap();
    drop(raw);
    assert!(Database::restore_check(&backup).is_err());
}

#[tokio::test]
async fn limits_and_bad_requests() {
    let dir = Temp::new();
    let (app, world) = app(&dir);
    for n in 0..11 {
        let key = format!("deck-{n:02}");
        world
            .decks
            .lock()
            .unwrap()
            .insert(key.clone(), moxfield(&key, &[1]));
        let (s, v) = queue(&app, &format!("moxfield.com/decks/{key}"), &[]).await;
        assert_eq!(s, if n < 10 { 202 } else { 409 }, "{v}");
    }
    // Ten decks with one shared picture: made once.
    prepare(&app).await;
    assert_eq!(world.pictures.lock().unwrap().len(), 1);
    let mut card = Card::default();
    let o = receive(&app, &mut card).await;
    assert_eq!((o.decks, o.pictures), (10, 1));

    let url = "moxfield.com/decks/deck-00";
    for (path, body, want) in [
        ("look", json!({"url": "https://evil.example/decks/1"}), 400),
        ("look", json!({"url": "moxfield.com/decks/not-there"}), 404),
        ("look", json!({"url": url, "extra": 1}), 400),
        ("", json!({"url": url, "keys": []}), 400),
        ("", json!({"url": url, "keys": ["made-up:0"]}), 409),
        ("nothex/update", Value::Null, 400),
        ("00000000/update", Value::Null, 404),
    ] {
        let path = format!("/api/v1/decks/{path}");
        let (s, v) = api(&app, "POST", path.trim_end_matches('/'), body).await;
        assert_eq!(s, want, "{path} {v}");
    }
    // Device side: only with its token, only well-formed lines and hashes.
    let device = |key: &'static str, method: &'static str, path: String, body: &'static str| {
        let router = server::device(app.clone());
        async move { call(router, method, &path, key, body).await.0 }
    };
    let decks = "/device/v1/decks".to_string();
    assert_eq!(
        device("wrong", "POST", decks.clone(), "decks 1 have=- missing=0\n").await,
        401
    );
    assert_eq!(
        device(DEVICE, "POST", decks.clone(), "decks 9\n").await,
        400
    );
    assert_eq!(
        device(DEVICE, "GET", format!("{decks}/{}", "0".repeat(64)), "").await,
        404
    );
    assert_eq!(
        device(DEVICE, "GET", format!("{decks}/..%2fjobs"), "").await,
        404
    );
}
