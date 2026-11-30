//! MangaDex API client: manga search/listing, title details, chapter feeds,
//! at-home page servers, rate limiting, and at-home fetch reports.

use std::collections::{HashMap, VecDeque};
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
const LATEST_CHAPTERS_LIMIT: u32 = 100;
const HOT_UPDATES_LIMIT: usize = 12;
const SHELF_LIMIT: u32 = 12;
const MAX_FEED_PAGES: usize = 100;
const MAX_429_RETRIES: u32 = 3;
const MAX_RETRY_AFTER: Duration = Duration::from_secs(60);

pub const USER_AGENT: &str = concat!("ani-gui/", env!("CARGO_PKG_VERSION"));

const CONTENT_RATINGS: &str = "contentRating[]=safe&contentRating[]=suggestive";
const READABLE_CHAPTER_FILTER: &str =
    "includeExternalUrl=0&includeEmptyPages=0&includeFuturePublishAt=0";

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
    #[serde(default)]
    pub original_language: Option<String>,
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

/// One chapter returned by `GET /chapter` paired with its parent manga id.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChapterWithManga {
    pub manga_id: String,
    pub chapter: Chapter,
    pub readable_at: Option<String>,
}

/// A manga paired with its newest readable chapter, used for Hot & Latest updates.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MangaUpdate {
    pub manga: Manga,
    pub chapter: Chapter,
    pub readable_at: Option<String>,
}

/// Result of one page of latest chapter updates plus follow-ordered hot updates.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdatesFeed {
    /// Up to 12 most-followed titles from the batch.
    pub hot: Vec<MangaUpdate>,
    /// Titles ordered by their newest chapter's `readableAt` descending.
    pub latest: Vec<MangaUpdate>,
    /// Total chapters reported by MangaDex for pagination.
    pub total_chapters: u32,
    /// Number of raw chapters returned in this `/chapter` page.
    pub consumed_chapters: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PopularPeriod {
    Month,
    Year,
    AllTime,
}

impl PopularPeriod {
    pub const ALL: &'static [Self] = &[Self::Month, Self::Year, Self::AllTime];

    pub fn key(self) -> &'static str {
        match self {
            Self::Month => "month",
            Self::Year => "year",
            Self::AllTime => "all",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Month => "This month",
            Self::Year => "This year",
            Self::AllTime => "All time",
        }
    }

    pub fn days(self) -> Option<i64> {
        match self {
            Self::Month => Some(30),
            Self::Year => Some(365),
            Self::AllTime => None,
        }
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
        "{API_BASE}/manga/{}/feed?translatedLanguage[]={}&order[chapter]=asc&limit={FEED_LIMIT}&offset={offset}&includes[]=scanlation_group&{READABLE_CHAPTER_FILTER}&{CONTENT_RATINGS}",
        percent_encode(id),
        percent_encode(lang),
    )
}

pub(crate) fn latest_chapters_url(lang: &str, offset: u32, limit: u32) -> String {
    format!(
        "{API_BASE}/chapter?limit={limit}&offset={offset}&translatedLanguage[]={}&order[readableAt]=desc&includes[]=manga&includes[]=scanlation_group&{READABLE_CHAPTER_FILTER}&{CONTENT_RATINGS}",
        percent_encode(lang),
    )
}

pub(crate) fn manga_batch_url(ids: &[&str]) -> String {
    let limit = ids.len().clamp(1, 100);
    let mut url = format!(
        "{API_BASE}/manga?limit={limit}&order[followedCount]=desc&includes[]=cover_art&{CONTENT_RATINGS}"
    );
    for id in ids.iter().take(100) {
        url.push_str("&ids[]=");
        url.push_str(&percent_encode(id));
    }
    url
}

pub(crate) fn popular_url(lang: &str, created_at_since: Option<&str>, limit: u32) -> String {
    let mut url = format!(
        "{API_BASE}/manga?limit={limit}&order[followedCount]=desc&hasAvailableChapters=true&availableTranslatedLanguage[]={}&includes[]=cover_art&{CONTENT_RATINGS}",
        percent_encode(lang),
    );
    if let Some(since) = created_at_since.map(str::trim).filter(|s| !s.is_empty()) {
        url.push_str("&createdAtSince=");
        url.push_str(since);
    }
    url
}

pub(crate) fn recently_added_url(lang: &str, limit: u32) -> String {
    format!(
        "{API_BASE}/manga?limit={limit}&order[createdAt]=desc&hasAvailableChapters=true&availableTranslatedLanguage[]={}&includes[]=cover_art&{CONTENT_RATINGS}",
        percent_encode(lang),
    )
}

/// Formats `unix_secs` as MangaDex's UTC `YYYY-MM-DDTHH:MM:SS` query parameter.
pub fn format_utc_datetime(unix_secs: i64) -> String {
    let days = unix_secs.div_euclid(86_400);
    let secs_of_day = unix_secs.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    let h = secs_of_day / 3600;
    let mi = (secs_of_day % 3600) / 60;
    let s = secs_of_day % 60;
    format!("{y:04}-{m:02}-{d:02}T{h:02}:{mi:02}:{s:02}")
}

/// (year, month, day) of `days` since 1970-01-01 (Howard Hinnant's algorithm).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m, d)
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
    let original_language = non_empty_str(&attrs["originalLanguage"]);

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
        original_language,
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

pub fn parse_chapter_with_manga(v: &Value) -> Option<ChapterWithManga> {
    let manga_id = v["relationships"].as_array().and_then(|rels| {
        rels.iter()
            .find(|r| r["type"].as_str() == Some("manga"))
            .and_then(|r| non_empty_str(&r["id"]))
    })?;
    let chapter = parse_chapter(v);
    let readable_at =
        non_empty_str(&v["attributes"]["readableAt"]).or_else(|| chapter.published_at.clone());
    Some(ChapterWithManga {
        manga_id,
        chapter,
        readable_at,
    })
}

/// Parses an RFC 3339 / ISO 8601 timestamp (e.g. `2026-11-30T07:15:42+00:00` or
/// `...Z`) into Unix epoch seconds.
pub fn parse_iso8601(s: &str) -> Option<i64> {
    let s = s.trim();
    let (date, rest) = s.split_once('T')?;
    let mut ymd = date.splitn(3, '-').map(|p| p.parse::<i64>().ok());
    let (y, mo, d) = (ymd.next()??, ymd.next()??, ymd.next()??);
    let tz_at = rest.find(['Z', 'z', '+', '-'])?;
    let (time, tz) = rest.split_at(tz_at);
    let mut hms = time.splitn(3, ':');
    let h: i64 = hms.next()?.parse().ok()?;
    let mi: i64 = hms.next()?.parse().ok()?;
    let sec: i64 = hms.next()?.split('.').next()?.parse().ok()?;
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) || h > 23 || mi > 59 || sec > 60 {
        return None;
    }
    let offset = match tz {
        "Z" | "z" => 0,
        _ => {
            let sign = if tz.starts_with('-') { -1 } else { 1 };
            let (oh, om) = tz[1..].split_once(':')?;
            sign * (oh.parse::<i64>().ok()? * 3600 + om.parse::<i64>().ok()? * 60)
        }
    };
    Some(days_from_civil(y, mo, d) * 86_400 + h * 3600 + mi * 60 + sec - offset)
}

/// Days since 1970-01-01 (Howard Hinnant's algorithm).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn timestamp_sort_key(iso: Option<&str>) -> Option<i64> {
    iso.and_then(parse_iso8601)
}

/// Filters to readable chapters, deduplicates by `manga_id` keeping the newest
/// `readable_at`, and orders newest-first.
pub fn dedupe_latest_chapters(entries: Vec<ChapterWithManga>) -> Vec<ChapterWithManga> {
    let mut best_by_manga: HashMap<String, (usize, Option<i64>, ChapterWithManga)> = HashMap::new();
    for (idx, entry) in entries.into_iter().enumerate() {
        if entry.manga_id.is_empty() || !entry.chapter.readable() {
            continue;
        }
        let ts = timestamp_sort_key(entry.readable_at.as_deref());
        match best_by_manga.get(&entry.manga_id) {
            Some((_, existing_ts, _)) if *existing_ts >= ts => {}
            _ => {
                best_by_manga.insert(entry.manga_id.clone(), (idx, ts, entry));
            }
        }
    }
    let mut deduped: Vec<(usize, Option<i64>, ChapterWithManga)> =
        best_by_manga.into_values().collect();
    deduped.sort_by(|(idx_a, ts_a, _), (idx_b, ts_b, _)| {
        ts_b.cmp(ts_a).then_with(|| idx_a.cmp(idx_b))
    });
    deduped.into_iter().map(|(_, _, entry)| entry).collect()
}

/// Combines deduped chapters (ordered newest-first) with follow-ordered manga
/// metadata into Hot updates (follow-ordered, capped at `hot_limit`) and
/// Latest updates (`readableAt`-ordered).
pub fn build_updates_feed(
    deduped: Vec<ChapterWithManga>,
    follow_ordered_manga: Vec<Manga>,
    hot_limit: usize,
    total_chapters: u32,
    consumed_chapters: u32,
) -> UpdatesFeed {
    let chapters_by_manga: HashMap<&str, &ChapterWithManga> = deduped
        .iter()
        .map(|entry| (entry.manga_id.as_str(), entry))
        .collect();

    let hot = follow_ordered_manga
        .iter()
        .filter_map(|manga| {
            let entry = chapters_by_manga.get(manga.id.as_str())?;
            Some(MangaUpdate {
                manga: manga.clone(),
                chapter: entry.chapter.clone(),
                readable_at: entry.readable_at.clone(),
            })
        })
        .take(hot_limit)
        .collect();

    let manga_by_id: HashMap<&str, &Manga> = follow_ordered_manga
        .iter()
        .map(|manga| (manga.id.as_str(), manga))
        .collect();

    let latest = deduped
        .iter()
        .filter_map(|entry| {
            let manga = manga_by_id.get(entry.manga_id.as_str())?;
            Some(MangaUpdate {
                manga: (*manga).clone(),
                chapter: entry.chapter.clone(),
                readable_at: entry.readable_at.clone(),
            })
        })
        .collect();

    UpdatesFeed {
        hot,
        latest,
        total_chapters,
        consumed_chapters,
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

/// Fetches a page of latest readable chapters in `lang`, deduplicates by manga
/// keeping the newest chapter, then fetches cover/metadata in one follow-ordered
/// batch to populate both Hot updates (top 12 by follows) and Latest updates
/// (ordered by newest chapter `readableAt`).
pub fn updates(lang: &str, offset: u32) -> Result<UpdatesFeed> {
    let url = latest_chapters_url(lang, offset, LATEST_CHAPTERS_LIMIT);
    let v = api_get(&url, false)?;
    let arr = v["data"]
        .as_array()
        .context("MangaDex latest chapters missing data array")?;
    let consumed_chapters = arr.len() as u32;
    let total_chapters = v["total"]
        .as_u64()
        .and_then(|n| u32::try_from(n).ok())
        .unwrap_or(consumed_chapters);
    let entries: Vec<ChapterWithManga> = arr.iter().filter_map(parse_chapter_with_manga).collect();
    let deduped = dedupe_latest_chapters(entries);
    if deduped.is_empty() {
        return Ok(UpdatesFeed {
            hot: Vec::new(),
            latest: Vec::new(),
            total_chapters,
            consumed_chapters,
        });
    }
    let ids: Vec<&str> = deduped.iter().map(|e| e.manga_id.as_str()).collect();
    let batch_url = manga_batch_url(&ids);
    let manga_resp = api_get(&batch_url, false)?;
    let manga_list: Vec<Manga> = manga_resp["data"]
        .as_array()
        .context("MangaDex manga batch missing data array")?
        .iter()
        .map(parse_manga)
        .collect();
    Ok(build_updates_feed(
        deduped,
        manga_list,
        HOT_UPDATES_LIMIT,
        total_chapters,
        consumed_chapters,
    ))
}

/// Popular manga with available chapters in `lang` for the given time period.
pub fn popular(lang: &str, period: PopularPeriod) -> Result<Vec<Manga>> {
    let since = period.days().map(|days| {
        let now = unix_now() as i64;
        format_utc_datetime(now - days * 86_400)
    });
    let url = popular_url(lang, since.as_deref(), SHELF_LIMIT);
    let v = api_get(&url, false)?;
    let list = v["data"]
        .as_array()
        .context("MangaDex popular missing data array")?
        .iter()
        .map(parse_manga)
        .collect();
    Ok(list)
}

/// Recently added manga with available chapters in `lang`.
pub fn recently_added(lang: &str) -> Result<Vec<Manga>> {
    let url = recently_added_url(lang, SHELF_LIMIT);
    let v = api_get(&url, false)?;
    let list = v["data"]
        .as_array()
        .context("MangaDex recently added missing data array")?
        .iter()
        .map(parse_manga)
        .collect();
    Ok(list)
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
        assert!(feed.contains("includeExternalUrl=0"));
        assert!(feed.contains("includeEmptyPages=0"));
        assert!(feed.contains("includeFuturePublishAt=0"));
    }

    #[test]
    fn browse_url_builders_include_filters_and_params() {
        let latest = latest_chapters_url("en", 100, 100);
        assert!(latest.starts_with("https://api.mangadex.org/chapter?"));
        assert!(latest.contains("limit=100"));
        assert!(latest.contains("offset=100"));
        assert!(latest.contains("translatedLanguage[]=en"));
        assert!(latest.contains("order[readableAt]=desc"));
        assert!(latest.contains("includes[]=manga"));
        assert!(latest.contains("includes[]=scanlation_group"));
        assert!(latest.contains("includeExternalUrl=0"));
        assert!(latest.contains("includeEmptyPages=0"));
        assert!(latest.contains("includeFuturePublishAt=0"));
        assert!(latest.contains("contentRating[]=safe&contentRating[]=suggestive"));

        let batch = manga_batch_url(&["m-1", "m-2"]);
        assert!(batch.starts_with("https://api.mangadex.org/manga?"));
        assert!(batch.contains("limit=2"));
        assert!(batch.contains("order[followedCount]=desc"));
        assert!(batch.contains("includes[]=cover_art"));
        assert!(batch.contains("ids[]=m-1"));
        assert!(batch.contains("ids[]=m-2"));
        assert!(batch.contains("contentRating[]=safe&contentRating[]=suggestive"));

        let pop_month = popular_url("pt-br", Some("2026-10-31T00:00:00"), 12);
        assert!(pop_month.contains("order[followedCount]=desc"));
        assert!(pop_month.contains("hasAvailableChapters=true"));
        assert!(pop_month.contains("availableTranslatedLanguage[]=pt-br"));
        assert!(pop_month.contains("createdAtSince=2026-10-31T00:00:00"));
        assert!(pop_month.contains("includes[]=cover_art"));
        assert!(pop_month.contains("contentRating[]=safe&contentRating[]=suggestive"));

        let pop_all = popular_url("en", None, 12);
        assert!(!pop_all.contains("createdAtSince="));
        assert!(pop_all.contains("availableTranslatedLanguage[]=en"));
        assert!(pop_all.contains("contentRating[]=safe&contentRating[]=suggestive"));

        let recent = recently_added_url("ja", 12);
        assert!(recent.contains("order[createdAt]=desc"));
        assert!(recent.contains("hasAvailableChapters=true"));
        assert!(recent.contains("availableTranslatedLanguage[]=ja"));
        assert!(recent.contains("includes[]=cover_art"));
        assert!(recent.contains("contentRating[]=safe&contentRating[]=suggestive"));
    }

    #[test]
    fn format_utc_datetime_formats_mangadex_timestamp() {
        assert_eq!(format_utc_datetime(0), "1970-01-01T00:00:00");
        assert_eq!(format_utc_datetime(1_767_225_599), "2025-12-31T23:59:59");
        assert_eq!(format_utc_datetime(1_767_225_600), "2026-01-01T00:00:00");
        // Leap day 2024-02-29T12:34:56Z
        assert_eq!(format_utc_datetime(1_709_210_096), "2024-02-29T12:34:56");
    }

    #[test]
    fn parse_manga_original_language_and_old_cache_compat() {
        let fixture = json!({
            "id": "ko-1",
            "attributes": {
                "title": { "en": "Solo Leveling" },
                "originalLanguage": "ko",
                "contentRating": "safe"
            },
            "relationships": []
        });
        let parsed = parse_manga(&fixture);
        assert_eq!(parsed.original_language.as_deref(), Some("ko"));

        // Old cached JSON written before `original_language` existed must still deserialize.
        let legacy_json = json!({
            "id": "m-old",
            "title": "Legacy",
            "alt_titles": [],
            "description": null,
            "cover_url": null,
            "status": "ongoing",
            "year": 2020,
            "tags": [],
            "authors": [],
            "anilist_id": null,
            "mal_id": null,
            "content_rating": "safe"
        })
        .to_string();
        let legacy: Manga = serde_json::from_str(&legacy_json).expect("legacy cache deserializes");
        assert_eq!(legacy.id, "m-old");
        assert_eq!(legacy.original_language, None);
    }

    #[test]
    fn parse_chapter_with_manga_and_dedupe_orders_hot_and_latest() {
        let chapters_fixture = json!([
            {
                "id": "ch-old-a",
                "attributes": {
                    "volume": "1",
                    "chapter": "10",
                    "title": "Older",
                    "translatedLanguage": "en",
                    "readableAt": "2026-11-30T05:00:00+00:00",
                    "pages": 20,
                    "externalUrl": null
                },
                "relationships": [
                    { "id": "manga-a", "type": "manga" },
                    { "id": "g1", "type": "scanlation_group", "attributes": { "name": "Group A" } }
                ]
            },
            {
                "id": "ch-new-a",
                "attributes": {
                    "volume": "1",
                    "chapter": "11",
                    "title": "Newer",
                    "translatedLanguage": "en",
                    "readableAt": "2026-11-30T07:00:00+00:00",
                    "pages": 22,
                    "externalUrl": null
                },
                "relationships": [
                    { "id": "manga-a", "type": "manga" },
                    { "id": "g1", "type": "scanlation_group", "attributes": { "name": "Group A" } }
                ]
            },
            {
                "id": "ch-ext-b",
                "attributes": {
                    "chapter": "5",
                    "translatedLanguage": "en",
                    "readableAt": "2026-11-30T08:00:00+00:00",
                    "pages": 18,
                    "externalUrl": "https://publisher.example/5"
                },
                "relationships": [
                    { "id": "manga-b", "type": "manga" }
                ]
            },
            {
                "id": "ch-b",
                "attributes": {
                    "chapter": "4",
                    "translatedLanguage": "en",
                    "readableAt": "2026-11-30T06:00:00+00:00",
                    "pages": 19,
                    "externalUrl": null
                },
                "relationships": [
                    { "id": "manga-b", "type": "manga" },
                    { "id": "g2", "type": "scanlation_group", "attributes": { "name": "Group B" } }
                ]
            },
            {
                "id": "ch-c",
                "attributes": {
                    "chapter": "100",
                    "translatedLanguage": "en",
                    "readableAt": "2026-11-30T07:30:00+00:00",
                    "pages": 16,
                    "externalUrl": null
                },
                "relationships": [
                    { "id": "manga-c", "type": "manga" }
                ]
            }
        ]);

        let parsed: Vec<ChapterWithManga> = chapters_fixture
            .as_array()
            .unwrap()
            .iter()
            .filter_map(parse_chapter_with_manga)
            .collect();
        assert_eq!(parsed.len(), 5);

        let deduped = dedupe_latest_chapters(parsed);
        // Ordered by readableAt desc: manga-c (07:30), manga-a (ch-new-a 07:00), manga-b (ch-b 06:00).
        // External chapter ch-ext-b was dropped, and ch-old-a lost to ch-new-a.
        assert_eq!(
            deduped
                .iter()
                .map(|e| (e.manga_id.as_str(), e.chapter.id.as_str()))
                .collect::<Vec<_>>(),
            vec![
                ("manga-c", "ch-c"),
                ("manga-a", "ch-new-a"),
                ("manga-b", "ch-b"),
            ]
        );

        // Suppose follow-ordered manga response ranks manga-b > manga-a > manga-c.
        let follow_ordered = vec![
            Manga {
                id: "manga-b".into(),
                title: "Series B".into(),
                status: Some("ongoing".into()),
                ..Default::default()
            },
            Manga {
                id: "manga-a".into(),
                title: "Series A".into(),
                status: Some("completed".into()),
                ..Default::default()
            },
            Manga {
                id: "manga-c".into(),
                title: "Series C".into(),
                status: Some("ongoing".into()),
                ..Default::default()
            },
        ];

        let feed = build_updates_feed(deduped, follow_ordered, 2, 500, 5);
        assert_eq!(feed.total_chapters, 500);
        assert_eq!(feed.consumed_chapters, 5);
        // Hot follows follow_ordered order and respects hot_limit = 2.
        assert_eq!(
            feed.hot
                .iter()
                .map(|u| u.manga.id.as_str())
                .collect::<Vec<_>>(),
            vec!["manga-b", "manga-a"]
        );
        assert_eq!(feed.hot[0].chapter.id, "ch-b");
        assert_eq!(feed.hot[1].chapter.id, "ch-new-a");
        // Latest follows readableAt descending order.
        assert_eq!(
            feed.latest
                .iter()
                .map(|u| (u.manga.id.as_str(), u.chapter.id.as_str()))
                .collect::<Vec<_>>(),
            vec![
                ("manga-c", "ch-c"),
                ("manga-a", "ch-new-a"),
                ("manga-b", "ch-b"),
            ]
        );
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
