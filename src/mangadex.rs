//! MangaDex API client: manga search/listing, title details, chapter feeds,
//! at-home page servers, rate limiting, and at-home fetch reports.

use std::collections::VecDeque;
use std::sync::{LazyLock, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::net;

const API_BASE: &str = "https://api.mangadex.org";
const REPORT_URL: &str = "https://api.mangadex.network/report";
const COVER_BASE: &str = "https://uploads.mangadex.org/covers";
const SEARCH_LIMIT: u32 = 30;
const FEED_LIMIT: u32 = 500;
const MAX_FEED_PAGES: usize = 100;
const MAX_429_RETRIES: u32 = 3;
const MAX_RETRY_AFTER: Duration = Duration::from_secs(60);

pub const USER_AGENT: &str = concat!("ani-gui/", env!("CARGO_PKG_VERSION"));

const CONTENT_RATINGS: &str = "contentRating[]=safe&contentRating[]=suggestive";

static API_LIMITER: LazyLock<Mutex<Limiter>> =
    LazyLock::new(|| Mutex::new(Limiter::new(4, Duration::from_secs(1))));
static AT_HOME_LIMITER: LazyLock<Mutex<Limiter>> =
    LazyLock::new(|| Mutex::new(Limiter::new(40, Duration::from_secs(60))));

struct ReportPayload {
    url: String,
    success: bool,
    bytes: usize,
    duration_ms: u64,
    cached: bool,
}

static REPORT_TX: LazyLock<mpsc::Sender<ReportPayload>> = LazyLock::new(|| {
    let (tx, rx) = mpsc::channel::<ReportPayload>();
    let _ = thread::Builder::new()
        .name("mangadex-report".into())
        .spawn(move || {
            for r in rx {
                let body = json!({
                    "url": r.url,
                    "success": r.success,
                    "bytes": r.bytes,
                    "duration": r.duration_ms,
                    "cached": r.cached,
                });
                let _ = net::post_json(REPORT_URL, &body, &[("User-Agent", USER_AGENT)]);
            }
        });
    tx
});

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manga {
    pub id: String,
    pub title: String,
    pub alt_titles: Vec<String>,
    pub description: Option<String>,
    pub cover_url: Option<String>,
    pub status: Option<String>,
    pub year: Option<u16>,
    pub tags: Vec<String>,
    pub authors: Vec<String>,
    pub anilist_id: Option<i64>,
    pub mal_id: Option<i64>,
    pub content_rating: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Chapter {
    pub id: String,
    pub chapter: Option<String>,
    pub title: Option<String>,
    pub volume: Option<String>,
    pub language: String,
    pub group: Option<String>,
    pub published_at: Option<String>,
    pub pages: u32,
    pub external_url: Option<String>,
}

impl Chapter {
    pub fn readable(&self) -> bool {
        self.external_url.is_none() && self.pages > 0
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AtHome {
    pub base_url: String,
    pub hash: String,
    pub data: Vec<String>,
    pub data_saver: Vec<String>,
}

impl AtHome {
    pub fn page_urls(&self, saver: bool) -> Vec<String> {
        let base = self.base_url.trim_end_matches('/');
        let (quality, files) = if saver {
            ("data-saver", &self.data_saver)
        } else {
            ("data", &self.data)
        };
        files
            .iter()
            .map(|f| format!("{base}/{quality}/{}/{f}", self.hash))
            .collect()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RetryAction {
    RefreshServer,
    GiveUp,
}

pub(crate) fn retry_after_fetch_failure(attempt: u32) -> RetryAction {
    if attempt == 0 {
        RetryAction::RefreshServer
    } else {
        RetryAction::GiveUp
    }
}

/// Sliding-window rate limiter enforcing at most `max_requests` per `window`.
struct Limiter {
    max_requests: usize,
    window: Duration,
    timestamps: VecDeque<Instant>,
}

impl Limiter {
    fn new(max_requests: usize, window: Duration) -> Self {
        Self {
            max_requests,
            window,
            timestamps: VecDeque::new(),
        }
    }

    /// Reserves a slot at `now` if capacity allows, or returns how long to wait
    /// before retrying.
    fn next_slot(&mut self, now: Instant) -> Option<Duration> {
        while let Some(&front) = self.timestamps.front() {
            if now.saturating_duration_since(front) >= self.window {
                self.timestamps.pop_front();
            } else {
                break;
            }
        }
        if self.timestamps.len() < self.max_requests {
            self.timestamps.push_back(now);
            None
        } else {
            let oldest = *self.timestamps.front().expect("non-empty timestamps");
            let elapsed = now.saturating_duration_since(oldest);
            Some(
                self.window
                    .saturating_sub(elapsed)
                    .max(Duration::from_millis(1)),
            )
        }
    }
}

fn wait_for(limiter: &Mutex<Limiter>) {
    loop {
        let delay = {
            let mut guard = limiter.lock().unwrap_or_else(|e| e.into_inner());
            guard.next_slot(Instant::now())
        };
        match delay {
            None => return,
            Some(d) => thread::sleep(d),
        }
    }
}

fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            use std::fmt::Write;
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

/// Encodes `[` and `]` in query keys so `http::Uri` (used by `ureq`) accepts them.
fn encode_query_brackets(url: &str) -> String {
    url.replace('[', "%5B").replace(']', "%5D")
}

fn search_url(title: Option<&str>, offset: u32) -> String {
    let mut url = format!(
        "{API_BASE}/manga?limit={SEARCH_LIMIT}&offset={offset}&includes[]=cover_art&includes[]=author&{CONTENT_RATINGS}"
    );
    match title.map(str::trim).filter(|t| !t.is_empty()) {
        Some(q) => {
            url.push_str("&title=");
            url.push_str(&percent_encode(q));
            // MangaDex's relevance order ranks spin-offs above the series;
            // the most-followed match is nearly always the one meant.
            url.push_str("&order[followedCount]=desc");
        }
        None => {
            url.push_str("&order[followedCount]=desc");
        }
    }
    url
}

fn feed_url(id: &str, lang: &str, offset: u32) -> String {
    format!(
        "{API_BASE}/manga/{}/feed?translatedLanguage[]={}&order[chapter]=asc&limit={FEED_LIMIT}&offset={offset}&includes[]=scanlation_group&{CONTENT_RATINGS}",
        percent_encode(id),
        percent_encode(lang),
    )
}

fn localized_opt(v: &Value) -> Option<String> {
    let obj = v.as_object()?;
    if let Some(en) = obj
        .get("en")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        return Some(en.to_string());
    }
    obj.values()
        .filter_map(Value::as_str)
        .find(|s| !s.is_empty())
        .map(str::to_string)
}

fn non_empty_str(v: &Value) -> Option<String> {
    v.as_str().filter(|s| !s.is_empty()).map(str::to_string)
}

pub fn parse_manga(v: &Value) -> Manga {
    let id = v["id"].as_str().unwrap_or_default().to_string();
    let attrs = &v["attributes"];
    let title = localized_opt(&attrs["title"]).unwrap_or_default();
    let mut alt_titles = Vec::new();
    if let Some(alts) = attrs["altTitles"].as_array() {
        for entry in alts {
            if let Some(map) = entry.as_object() {
                for val in map.values().filter_map(Value::as_str) {
                    if !val.is_empty() {
                        alt_titles.push(val.to_string());
                    }
                }
            }
        }
    }
    let description = localized_opt(&attrs["description"]);
    let status = non_empty_str(&attrs["status"]);
    let year = attrs["year"].as_u64().and_then(|y| u16::try_from(y).ok());
    let tags = attrs["tags"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|t| localized_opt(&t["attributes"]["name"]))
                .collect()
        })
        .unwrap_or_default();

    let mut cover_url = None;
    let mut authors = Vec::new();
    if let Some(rels) = v["relationships"].as_array() {
        for rel in rels {
            match rel["type"].as_str() {
                Some("cover_art") if cover_url.is_none() && !id.is_empty() => {
                    if let Some(file) = non_empty_str(&rel["attributes"]["fileName"]) {
                        cover_url = Some(format!("{COVER_BASE}/{id}/{file}.512.jpg"));
                    }
                }
                Some("author") => {
                    if let Some(name) = non_empty_str(&rel["attributes"]["name"])
                        && !authors.contains(&name)
                    {
                        authors.push(name);
                    }
                }
                _ => {}
            }
        }
    }

    let anilist_id = attrs["links"]["al"]
        .as_str()
        .and_then(|s| s.parse::<i64>().ok());
    let mal_id = attrs["links"]["mal"]
        .as_str()
        .and_then(|s| s.parse::<i64>().ok());
    let content_rating = attrs["contentRating"]
        .as_str()
        .unwrap_or_default()
        .to_string();

    Manga {
        id,
        title,
        alt_titles,
        description,
        cover_url,
        status,
        year,
        tags,
        authors,
        anilist_id,
        mal_id,
        content_rating,
    }
}

pub fn parse_chapter(v: &Value) -> Chapter {
    let id = v["id"].as_str().unwrap_or_default().to_string();
    let attrs = &v["attributes"];
    let chapter = non_empty_str(&attrs["chapter"]);
    let title = non_empty_str(&attrs["title"]);
    let volume = non_empty_str(&attrs["volume"]);
    let language = attrs["translatedLanguage"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    let published_at = non_empty_str(&attrs["publishAt"])
        .or_else(|| non_empty_str(&attrs["readableAt"]))
        .or_else(|| non_empty_str(&attrs["createdAt"]));
    let pages = attrs["pages"]
        .as_u64()
        .and_then(|n| u32::try_from(n).ok())
        .unwrap_or(0);
    let external_url = non_empty_str(&attrs["externalUrl"]);
    let group = v["relationships"].as_array().and_then(|rels| {
        rels.iter()
            .find(|r| r["type"].as_str() == Some("scanlation_group"))
            .and_then(|r| non_empty_str(&r["attributes"]["name"]))
    });

    Chapter {
        id,
        chapter,
        title,
        volume,
        language,
        group,
        published_at,
        pages,
        external_url,
    }
}

pub fn parse_at_home(v: &Value) -> AtHome {
    let base_url = v["baseUrl"].as_str().unwrap_or_default().to_string();
    let ch = &v["chapter"];
    let hash = ch["hash"].as_str().unwrap_or_default().to_string();
    let str_vec = |arr: &Value| -> Vec<String> {
        arr.as_array()
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default()
    };
    AtHome {
        base_url,
        hash,
        data: str_vec(&ch["data"]),
        data_saver: str_vec(&ch["dataSaver"]),
    }
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Parses MangaDex's `X-RateLimit-Retry-After` (unix timestamp) or standard
/// `Retry-After` (delay seconds) into a bounded sleep duration.
fn retry_after_delay(header: Option<&str>, now_unix: u64) -> Duration {
    let Some(raw) = header.map(str::trim).filter(|s| !s.is_empty()) else {
        return Duration::from_secs(2);
    };
    let Ok(val) = raw.parse::<u64>() else {
        return Duration::from_secs(2);
    };
    let secs = if val > 1_000_000_000 {
        val.saturating_sub(now_unix)
    } else {
        val
    };
    Duration::from_secs(secs.max(1)).min(MAX_RETRY_AFTER)
}

fn should_report(url: &str) -> bool {
    let Some((_, rest)) = url.split_once("://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let host = authority.split(':').next().unwrap_or_default();
    !host.is_empty()
        && !host.eq_ignore_ascii_case("mangadex.org")
        && !host.to_ascii_lowercase().ends_with(".mangadex.org")
}

fn api_get(url: &str, is_at_home: bool) -> Result<Value> {
    let wire_url = encode_query_brackets(url);
    let headers = [("User-Agent", USER_AGENT)];
    for attempt in 0..=MAX_429_RETRIES {
        wait_for(&API_LIMITER);
        if is_at_home {
            wait_for(&AT_HOME_LIMITER);
        }
        match net::get_json_with_headers(&wire_url, &headers) {
            Ok((value, _)) => return Ok(value),
            Err(err) => {
                if let Some(rl) = err.downcast_ref::<net::RateLimited>()
                    && attempt < MAX_429_RETRIES
                {
                    let delay = retry_after_delay(rl.retry_after.as_deref(), unix_now());
                    thread::sleep(delay);
                    continue;
                }
                return Err(err);
            }
        }
    }
    bail!("GET {url}: rate limited after {MAX_429_RETRIES} retries")
}

pub fn search(title: Option<&str>, offset: u32) -> Result<(Vec<Manga>, u32)> {
    let url = search_url(title, offset);
    let v = api_get(&url, false)?;
    let list = v["data"]
        .as_array()
        .context("MangaDex search missing data array")?
        .iter()
        .map(parse_manga)
        .collect();
    let total = v["total"]
        .as_u64()
        .and_then(|n| u32::try_from(n).ok())
        .unwrap_or(0);
    Ok((list, total))
}

pub fn manga(id: &str) -> Result<Manga> {
    let url = format!(
        "{API_BASE}/manga/{}?includes[]=cover_art&includes[]=author",
        percent_encode(id)
    );
    let v = api_get(&url, false)?;
    if v["data"].is_null() {
        bail!("MangaDex manga {id} missing data");
    }
    Ok(parse_manga(&v["data"]))
}

pub fn feed(id: &str, lang: &str) -> Result<Vec<Chapter>> {
    let mut chapters = Vec::new();
    let mut offset: u32 = 0;
    for _ in 0..MAX_FEED_PAGES {
        let url = feed_url(id, lang, offset);
        let v = api_get(&url, false)?;
        let Some(arr) = v["data"].as_array() else {
            break;
        };
        let count = arr.len() as u32;
        if count == 0 {
            break;
        }
        chapters.extend(arr.iter().map(parse_chapter));
        let total = v["total"]
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .unwrap_or(0);
        offset = offset.saturating_add(count);
        if offset >= total {
            break;
        }
    }
    Ok(chapters)
}

pub fn at_home(chapter_id: &str) -> Result<AtHome> {
    let url = format!("{API_BASE}/at-home/server/{}", percent_encode(chapter_id));
    let v = api_get(&url, true)?;
    let ah = parse_at_home(&v);
    if ah.base_url.is_empty() || ah.hash.is_empty() {
        bail!("MangaDex at-home response incomplete for chapter {chapter_id}");
    }
    Ok(ah)
}

pub fn fetch_page(url: &str) -> Result<Vec<u8>> {
    let start = Instant::now();
    let headers = [("User-Agent", USER_AGENT)];
    let result = net::get_bytes_with_headers(url, &headers);
    let duration_ms = start.elapsed().as_millis() as u64;
    let report = should_report(url);
    match result {
        Ok((bytes, resp_headers)) => {
            if report {
                let cached = resp_headers
                    .cache
                    .as_deref()
                    .is_some_and(|v| v.to_ascii_uppercase().starts_with("HIT"));
                let _ = REPORT_TX.send(ReportPayload {
                    url: url.to_string(),
                    success: true,
                    bytes: bytes.len(),
                    duration_ms,
                    cached,
                });
            }
            Ok(bytes)
        }
        Err(err) => {
            if report {
                let _ = REPORT_TX.send(ReportPayload {
                    url: url.to_string(),
                    success: false,
                    bytes: 0,
                    duration_ms,
                    cached: false,
                });
            }
            Err(err)
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn parse_manga_title_links_cover() {
        let fixture = json!({
            "id": "b0b721ff-c388-4486-aa0f-c2b0bb321512",
            "type": "manga",
            "attributes": {
                "title": { "en": "Frieren: Beyond Journey's End", "ja-ro": "Sousou no Frieren" },
                "altTitles": [
                    { "ja": "葬送のフリーレン" },
                    { "en": "Frieren at the Funeral" }
                ],
                "description": { "en": "After a ten-year quest..." },
                "links": { "al": "118586", "mal": "126287" },
                "status": "ongoing",
                "year": 2020,
                "contentRating": "safe",
                "tags": [
                    { "attributes": { "name": { "en": "Adventure" } } },
                    { "attributes": { "name": { "en": "Fantasy" } } }
                ]
            },
            "relationships": [
                {
                    "id": "a1",
                    "type": "author",
                    "attributes": { "name": "Yamada Kanehito" }
                },
                {
                    "id": "c1",
                    "type": "cover_art",
                    "attributes": { "fileName": "cover123.jpg" }
                }
            ]
        });

        let m = parse_manga(&fixture);
        assert_eq!(m.id, "b0b721ff-c388-4486-aa0f-c2b0bb321512");
        assert_eq!(m.title, "Frieren: Beyond Journey's End");
        assert_eq!(
            m.alt_titles,
            vec!["葬送のフリーレン", "Frieren at the Funeral"]
        );
        assert_eq!(m.description.as_deref(), Some("After a ten-year quest..."));
        assert_eq!(
            m.cover_url.as_deref(),
            Some(
                "https://uploads.mangadex.org/covers/b0b721ff-c388-4486-aa0f-c2b0bb321512/cover123.jpg.512.jpg"
            )
        );
        assert_eq!(m.status.as_deref(), Some("ongoing"));
        assert_eq!(m.year, Some(2020));
        assert_eq!(m.tags, vec!["Adventure", "Fantasy"]);
        assert_eq!(m.authors, vec!["Yamada Kanehito"]);
        assert_eq!(m.anilist_id, Some(118586));
        assert_eq!(m.mal_id, Some(126287));
        assert_eq!(m.content_rating, "safe");

        // Fallback to first title when `en` is absent.
        let non_en = json!({
            "id": "m2",
            "attributes": {
                "title": { "ko-ro": "Na Honjaman Level-Up" },
                "contentRating": "safe"
            },
            "relationships": []
        });
        let m2 = parse_manga(&non_en);
        assert_eq!(m2.title, "Na Honjaman Level-Up");
        assert_eq!(m2.cover_url, None);
        assert_eq!(m2.anilist_id, None);
    }

    #[test]
    fn parse_chapter_group_and_external() {
        let normal = json!({
            "id": "ch-1",
            "type": "chapter",
            "attributes": {
                "volume": "1",
                "chapter": "1",
                "title": "The Journey's End",
                "translatedLanguage": "en",
                "externalUrl": null,
                "publishAt": "2023-09-05T17:12:45+00:00",
                "pages": 24
            },
            "relationships": [
                {
                    "id": "g-1",
                    "type": "scanlation_group",
                    "attributes": { "name": "Kirei Cake" }
                }
            ]
        });
        let ch = parse_chapter(&normal);
        assert_eq!(ch.id, "ch-1");
        assert_eq!(ch.volume.as_deref(), Some("1"));
        assert_eq!(ch.chapter.as_deref(), Some("1"));
        assert_eq!(ch.title.as_deref(), Some("The Journey's End"));
        assert_eq!(ch.language, "en");
        assert_eq!(ch.group.as_deref(), Some("Kirei Cake"));
        assert_eq!(
            ch.published_at.as_deref(),
            Some("2023-09-05T17:12:45+00:00")
        );
        assert_eq!(ch.pages, 24);
        assert_eq!(ch.external_url, None);

        let ext = json!({
            "id": "ch-ext",
            "attributes": {
                "chapter": "2",
                "translatedLanguage": "en",
                "externalUrl": "https://mangaplus.shueisha.co.jp/viewer/123",
                "pages": 0
            },
            "relationships": []
        });
        let ch_ext = parse_chapter(&ext);
        assert_eq!(
            ch_ext.external_url.as_deref(),
            Some("https://mangaplus.shueisha.co.jp/viewer/123")
        );
        assert_eq!(ch_ext.pages, 0);
        assert_eq!(ch_ext.group, None);
    }

    #[test]
    fn chapter_readability() {
        let external = Chapter {
            id: "1".into(),
            pages: 10,
            external_url: Some("https://publisher.example/ch1".into()),
            ..Default::default()
        };
        assert!(!external.readable());

        let zero_pages = Chapter {
            id: "2".into(),
            pages: 0,
            external_url: None,
            ..Default::default()
        };
        assert!(!zero_pages.readable());

        let normal = Chapter {
            id: "3".into(),
            pages: 18,
            external_url: None,
            ..Default::default()
        };
        assert!(normal.readable());
    }

    #[test]
    fn at_home_urls() {
        let fixture = json!({
            "result": "ok",
            "baseUrl": "https://cmdxd98sb0x3yprd.mangadex.network",
            "chapter": {
                "hash": "abc123",
                "data": ["1-full.png", "2-full.png"],
                "dataSaver": ["1-low.jpg", "2-low.jpg"]
            }
        });
        let ah = parse_at_home(&fixture);
        assert_eq!(
            ah.page_urls(false),
            vec![
                "https://cmdxd98sb0x3yprd.mangadex.network/data/abc123/1-full.png",
                "https://cmdxd98sb0x3yprd.mangadex.network/data/abc123/2-full.png",
            ]
        );
        assert_eq!(
            ah.page_urls(true),
            vec![
                "https://cmdxd98sb0x3yprd.mangadex.network/data-saver/abc123/1-low.jpg",
                "https://cmdxd98sb0x3yprd.mangadex.network/data-saver/abc123/2-low.jpg",
            ]
        );
    }

    #[test]
    fn retry_policy_once() {
        assert_eq!(retry_after_fetch_failure(0), RetryAction::RefreshServer);
        assert_eq!(retry_after_fetch_failure(1), RetryAction::GiveUp);
        assert_eq!(retry_after_fetch_failure(2), RetryAction::GiveUp);
    }

    #[test]
    fn limiter_spaces_requests() {
        let t0 = Instant::now();
        let mut api = Limiter::new(4, Duration::from_secs(1));
        for _ in 0..4 {
            assert_eq!(api.next_slot(t0), None);
        }
        let wait = api
            .next_slot(t0)
            .expect("5th call at same instant must wait");
        assert!(wait >= Duration::from_millis(250), "waited only {wait:?}");
        assert_eq!(api.next_slot(t0 + wait), None);

        let mut athome = Limiter::new(40, Duration::from_secs(60));
        for i in 0..40 {
            assert_eq!(athome.next_slot(t0 + Duration::from_secs(i)), None);
        }
        let wait = athome
            .next_slot(t0 + Duration::from_secs(45))
            .expect("41st at-home call within a minute must wait");
        assert!(wait > Duration::ZERO);
        assert_eq!(athome.next_slot(t0 + Duration::from_secs(60)), None);
    }

    #[test]
    fn search_url_has_content_rating_and_order() {
        let popular = search_url(None, 0);
        assert!(popular.contains("contentRating[]=safe&contentRating[]=suggestive"));
        assert!(popular.contains("order[followedCount]=desc"));
        assert!(popular.contains("includes[]=cover_art"));
        assert!(popular.contains("includes[]=author"));
        assert!(popular.contains("limit=30"));
        assert!(popular.contains("offset=0"));

        let query = search_url(Some("frieren & fern"), 30);
        assert!(query.contains("contentRating[]=safe&contentRating[]=suggestive"));
        assert!(query.contains("order[followedCount]=desc"));
        assert!(query.contains("title=frieren%20%26%20fern"));
        assert!(query.contains("offset=30"));

        let feed = feed_url("m1", "en", 500);
        assert!(feed.contains("contentRating[]=safe&contentRating[]=suggestive"));
        assert!(feed.contains("translatedLanguage[]=en"));
        assert!(feed.contains("order[chapter]=asc"));
        assert!(feed.contains("limit=500"));
        assert!(feed.contains("offset=500"));
    }

    #[test]
    fn report_skips_mangadex_org_hosts() {
        assert!(should_report(
            "https://cmdxd98sb0x3yprd.mangadex.network/data/hash/1.png"
        ));
        assert!(!should_report(
            "https://uploads.mangadex.org/data/hash/1.png"
        ));
        assert!(!should_report("https://mangadex.org/data/hash/1.png"));
    }

    #[test]
    fn retry_after_handles_timestamp_and_relative_seconds() {
        assert_eq!(
            retry_after_delay(Some("1700000010"), 1_700_000_005),
            Duration::from_secs(5)
        );
        assert_eq!(
            retry_after_delay(Some("7"), 1_700_000_005),
            Duration::from_secs(7)
        );
        assert_eq!(
            retry_after_delay(Some("999"), 1_700_000_005),
            MAX_RETRY_AFTER
        );
        assert_eq!(
            retry_after_delay(None, 1_700_000_005),
            Duration::from_secs(2)
        );
    }
}
