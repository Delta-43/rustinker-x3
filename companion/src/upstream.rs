use crate::{Error, Result, invalid};
use std::{
    collections::HashMap,
    time::{Duration, Instant},
};
use tokio::sync::Mutex;
/// How a picture is placed on the 528×792 screen.
#[derive(Clone, Debug)]
pub struct Shape {
    pub fit: String,
    pub orientation: String,
}
impl Shape {
    pub fn validate(&self) -> Result<()> {
        if !matches!(self.fit.as_str(), "contain" | "cover")
            || !matches!(self.orientation.as_str(), "auto" | "landscape" | "portrait")
        {
            return Err(invalid());
        }
        Ok(())
    }
    pub fn convert(&self, bytes: &[u8]) -> Result<Vec<u8>> {
        use x3_tools::{Fit, Orientation};
        self.validate()?;
        let fit = match self.fit.as_str() {
            "cover" => Fit::Cover,
            _ => Fit::Contain,
        };
        let orientation = match self.orientation.as_str() {
            "portrait" => Orientation::Portrait,
            "landscape" => Orientation::Landscape,
            _ => Orientation::Auto,
        };
        x3_tools::token(bytes, fit, orientation).map_err(|_| Error(422, "conversion_failed"))
    }
}
/// One side of one card, and how to show it.
#[derive(Clone, Debug)]
pub struct TokenSpec {
    pub scryfall_id: String,
    pub face: u8,
    pub shape: Shape,
}
impl TokenSpec {
    pub fn validate(&self) -> Result<()> {
        uuid::Uuid::parse_str(&self.scryfall_id).map_err(|_| invalid())?;
        self.shape.validate()?;
        // Whole card only: Scryfall forbids cropping off the artist and
        // copyright line, which "cover" can do.
        if self.face > 1 || self.shape.fit != "contain" {
            return Err(invalid());
        }
        Ok(())
    }
}
/// Reads an answer of at most `cap` bytes. 502 is worth another try; 404 and
/// 413 are not.
pub async fn bounded(mut response: reqwest::Response, cap: usize) -> Result<Vec<u8>> {
    if matches!(response.status().as_u16(), 404 | 410) {
        return Err(Error(404, "not_found"));
    }
    if !response.status().is_success() {
        return Err(Error(502, "upstream_failed"));
    }
    if response.content_length().is_some_and(|n| n > cap as u64) {
        return Err(Error(413, "too_large"));
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| Error(502, "upstream_failed"))?
    {
        if bytes.len() + chunk.len() > cap {
            return Err(Error(413, "too_large"));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}
/// Names the program, never its owner.
pub const USER_AGENT: &str = "X3Companion/0.1.0 (personal e-ink token display)";
/// Scryfall asks clients to keep what they download for at least a day.
const CACHE_FOR: Duration = Duration::from_secs(24 * 3600);
/// Scryfall's hard limits (docs/api/rate-limits, checked 2026-11-02):
/// `/cards/search` and `/cards/collection` 2 per second, other API calls 10 per second. The image
/// host has no limit; it shares the 100 ms gap anyway. After a 429, access is
/// limited for 30 s, so the companion waits at least that long.
pub fn gap(url: &reqwest::Url) -> Duration {
    let slow = ["/cards/search", "/cards/collection"]
        .iter()
        .any(|p| url.path().starts_with(p));
    if url.host_str() == Some("api.scryfall.com") && slow {
        Duration::from_millis(500)
    } else {
        Duration::from_millis(100)
    }
}
struct Cached {
    at: Instant,
    bytes: Vec<u8>,
}
pub struct Scryfall {
    client: reqwest::Client,
    cache: Mutex<HashMap<String, Cached>>,
    next: Mutex<Instant>,
}
impl Scryfall {
    pub fn new() -> Result<Self> {
        Ok(Self {
            client: reqwest::Client::builder()
                .https_only(true)
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(15))
                .user_agent(USER_AGENT)
                .build()
                .map_err(|_| invalid())?,
            cache: Mutex::new(HashMap::new()),
            next: Mutex::new(Instant::now()),
        })
    }
    pub fn allowed(url: &reqwest::Url) -> bool {
        url.scheme() == "https"
            && matches!(
                url.host_str(),
                Some("api.scryfall.com" | "cards.scryfall.io")
            )
            && url.port_or_known_default() == Some(443)
            && url.username().is_empty()
            && url.password().is_none()
    }
    async fn fetch(&self, url: reqwest::Url, cap: usize) -> Result<Vec<u8>> {
        self.request(url, None, cap).await
    }
    /// GET, or POST with a JSON body. Answers are kept for a day.
    async fn request(
        &self,
        url: reqwest::Url,
        body: Option<String>,
        cap: usize,
    ) -> Result<Vec<u8>> {
        if !Self::allowed(&url) {
            return Err(Error(502, "upstream_failed"));
        }
        let key = match &body {
            Some(b) => format!("{url} {}", crate::hash(b.as_bytes())),
            None => url.to_string(),
        };
        {
            let mut cache = self.cache.lock().await;
            cache.retain(|_, v| v.at.elapsed() < CACHE_FOR);
            if let Some(v) = cache.get(&key) {
                return Ok(v.bytes.clone());
            }
        }
        let mut next = self.next.lock().await;
        tokio::time::sleep_until((*next).into()).await;
        *next = Instant::now() + gap(&url);
        let request = match body {
            Some(b) => self
                .client
                .post(url.clone())
                .header("Content-Type", "application/json")
                .body(b),
            None => self.client.get(url.clone()),
        };
        let response = request
            .header(
                "Accept",
                if url.host_str() == Some("api.scryfall.com") {
                    "application/json"
                } else {
                    "image/png,image/jpeg"
                },
            )
            .send()
            .await
            .map_err(|_| Error(502, "upstream_failed"))?;
        if matches!(response.status().as_u16(), 429 | 503) {
            let delay = response
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(30)
                .clamp(30, 120);
            *next = Instant::now() + Duration::from_secs(delay);
            return Err(Error(502, "upstream_failed"));
        }
        let bytes = bounded(response, cap).await?;
        drop(next);
        let mut cache = self.cache.lock().await;
        while cache.len() >= 64
            || cache.values().map(|v| v.bytes.len()).sum::<usize>() + bytes.len() > 64 * 1024 * 1024
        {
            let Some(oldest) = cache
                .iter()
                .min_by_key(|(_, v)| v.at)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            cache.remove(&oldest);
        }
        cache.insert(
            key,
            Cached {
                at: Instant::now(),
                bytes: bytes.clone(),
            },
        );
        Ok(bytes)
    }
    /// Scryfall answers 404 when no card fits; that is an empty list here.
    pub async fn search(&self, q: &str) -> Result<serde_json::Value> {
        if q.is_empty() || q.len() > 256 || q.chars().any(char::is_control) {
            return Err(invalid());
        }
        let mut url =
            reqwest::Url::parse("https://api.scryfall.com/cards/search").map_err(|_| invalid())?;
        url.query_pairs_mut().append_pair("q", q);
        match self.fetch(url, 2 * 1024 * 1024).await {
            Ok(b) => serde_json::from_slice(&b).map_err(|_| Error(502, "upstream_failed")),
            Err(Error(404, _)) => Ok(serde_json::json!({ "data": [] })),
            Err(e) => Err(e),
        }
    }
    /// Up to 75 cards by Scryfall ID; unknown ones are left out.
    pub async fn cards(&self, ids: &[String]) -> Result<Vec<serde_json::Value>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        if ids.len() > 75 {
            return Err(invalid());
        }
        let url = reqwest::Url::parse("https://api.scryfall.com/cards/collection")
            .map_err(|_| invalid())?;
        let ids: Vec<_> = ids
            .iter()
            .map(|id| serde_json::json!({ "id": id }))
            .collect();
        let body = serde_json::json!({ "identifiers": ids }).to_string();
        let mut found: serde_json::Value =
            serde_json::from_slice(&self.request(url, Some(body), 8 * 1024 * 1024).await?)
                .map_err(|_| Error(502, "upstream_failed"))?;
        match found.get_mut("data").map(serde_json::Value::take) {
            Some(serde_json::Value::Array(cards)) => Ok(cards),
            _ => Err(Error(502, "upstream_failed")),
        }
    }
    pub async fn image(&self, spec: &TokenSpec) -> Result<Vec<u8>> {
        spec.validate()?;
        let id = uuid::Uuid::parse_str(&spec.scryfall_id).map_err(|_| invalid())?;
        let url = reqwest::Url::parse(&format!("https://api.scryfall.com/cards/{id}"))
            .map_err(|_| invalid())?;
        let card: serde_json::Value =
            serde_json::from_slice(&self.fetch(url, 2 * 1024 * 1024).await?)
                .map_err(|_| Error(502, "upstream_failed"))?;
        let images = if card.get("image_uris").is_some() && spec.face == 0 {
            &card["image_uris"]
        } else {
            &card["card_faces"][spec.face as usize]["image_uris"]
        };
        let image = images["png"]
            .as_str()
            .or_else(|| images["normal"].as_str())
            .ok_or(Error(422, "conversion_failed"))?;
        let url = reqwest::Url::parse(image).map_err(|_| Error(502, "upstream_failed"))?;
        if url.host_str() != Some("cards.scryfall.io") {
            return Err(Error(502, "upstream_failed"));
        }
        self.fetch(url, 8 * 1024 * 1024).await
    }
}

pub trait Source: Send + Sync {
    fn image<'a>(
        &'a self,
        spec: &'a TokenSpec,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Vec<u8>>> + Send + 'a>>;
    fn search<'a>(
        &'a self,
        q: &'a str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<serde_json::Value>> + Send + 'a>>;
    /// Cards by Scryfall ID, at most 75 at a time.
    fn cards<'a>(
        &'a self,
        _ids: &'a [String],
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Vec<serde_json::Value>>> + Send + 'a>,
    > {
        Box::pin(async { Err(Error(502, "upstream_failed")) })
    }
}
impl Source for Scryfall {
    fn image<'a>(
        &'a self,
        spec: &'a TokenSpec,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Vec<u8>>> + Send + 'a>> {
        Box::pin(Scryfall::image(self, spec))
    }
    fn search<'a>(
        &'a self,
        q: &'a str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<serde_json::Value>> + Send + 'a>>
    {
        Box::pin(Scryfall::search(self, q))
    }
    fn cards<'a>(
        &'a self,
        ids: &'a [String],
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Vec<serde_json::Value>>> + Send + 'a>,
    > {
        Box::pin(Scryfall::cards(self, ids))
    }
}
