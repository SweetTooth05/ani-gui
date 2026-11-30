//! Episode metadata (thumbnails, English titles, overviews, air dates) from
//! the ani.zip mappings API, cached in `api_cache` for one day.

use std::collections::HashMap;
use std::sync::Mutex;

use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::db::Db;
use crate::model::{EpisodeThumb, valid_episode};
use crate::{catalog, net};

const API: &str = "https://api.ani.zip/mappings";
const CACHE_KEY_PREFIX: &str = "anizip:v1";
/// Episode images and synopses rarely change; cache for one day.
const TTL_SECS: i64 = 24 * 60 * 60;

/// Metadata for a single episode from ani.zip.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EpisodeInfo {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overview: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub air_date: Option<String>,
}

impl EpisodeInfo {
    fn is_empty(&self) -> bool {
        self.image.is_none()
            && self.title.is_none()
            && self.overview.is_none()
            && self.air_date.is_none()
    }

    fn merge_missing(&mut self, other: EpisodeInfo) {
        if self.image.is_none() {
            self.image = other.image;
        }
        if self.title.is_none() {
            self.title = other.title;
        }
        if self.overview.is_none() {
            self.overview = other.overview;
        }
        if self.air_date.is_none() {
            self.air_date = other.air_date;
        }
    }
}

/// Normalises a plain numeric episode key so equivalent forms match (e.g.
/// `"01"`, `"1"`, `"1.0"` → `"1"`; `"05.50"` → `"5.5"`; `"0.0"` → `"0"`).
///
/// Non-numeric keys such as AniDB specials (`"S1"`, `"S21"`, `"C1"`, `"T1"`)
/// return `None` because provider episode lists only carry numeric episodes.
pub fn normalize_episode_key(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if !valid_episode(trimmed) {
        return None;
    }
    let (whole, frac) = match trimmed.split_once('.') {
        Some((w, f)) => (w, Some(f)),
        None => (trimmed, None),
    };
    let whole = whole.trim_start_matches('0');
    let whole = if whole.is_empty() { "0" } else { whole };
    match frac
        .map(|f| f.trim_end_matches('0'))
        .filter(|f| !f.is_empty())
    {
        Some(frac) => Some(format!("{whole}.{frac}")),
        None => Some(whole.to_string()),
    }
}

/// Cache key in `api_cache` for an AniList media id.
pub fn cache_key(anilist_id: i64) -> String {
    format!("{CACHE_KEY_PREFIX}:{anilist_id}")
}

/// Previously cached ani.zip episodes for `anilist_id`, without network I/O.
pub fn peek(db: &Mutex<Db>, anilist_id: i64) -> Option<HashMap<String, EpisodeInfo>> {
    if anilist_id <= 0 {
        return None;
    }
    catalog::cache_peek(db, &cache_key(anilist_id))
}

/// Fetches ani.zip episode metadata for `anilist_id`, cached in `api_cache`
/// for one day with stale fallback on network error. Returns an empty map on
/// 404, invalid ids, or uncached network errors. Call off the UI thread.
pub fn episodes(db: &Mutex<Db>, anilist_id: i64) -> HashMap<String, EpisodeInfo> {
    if anilist_id <= 0 {
        return HashMap::new();
    }
    catalog::fetch_cached(db, &cache_key(anilist_id), TTL_SECS, || {
        fetch_http(anilist_id)
    })
    .unwrap_or_default()
}

fn fetch_http(anilist_id: i64) -> Result<HashMap<String, EpisodeInfo>> {
    let url = format!("{API}?anilist_id={anilist_id}");
    match net::get_json_optional(&url, &[])? {
        Some(v) => Ok(parse_episodes(&v)),
        None => Ok(HashMap::new()),
    }
}

/// Extracts compact `(title, image)` entries for storing on [`crate::model::AniListMedia`].
pub fn to_thumbs(episodes: &HashMap<String, EpisodeInfo>) -> HashMap<String, EpisodeThumb> {
    episodes
        .iter()
        .filter(|(_, info)| info.image.is_some() || info.title.is_some())
        .map(|(k, info)| {
            (
                k.clone(),
                EpisodeThumb {
                    title: info.title.clone(),
                    image: info.image.clone(),
                },
            )
        })
        .collect()
}

/// Parses an ani.zip `/mappings` JSON payload into normalized episode metadata.
///
/// Specials (`"S1"`, `"C1"`, …) and entries with no usable fields are skipped;
/// only `https://` image URLs are accepted.
pub fn parse_episodes(v: &Value) -> HashMap<String, EpisodeInfo> {
    let Some(map) = v["episodes"].as_object() else {
        return HashMap::new();
    };
    let mut out: HashMap<String, EpisodeInfo> = HashMap::new();
    for (raw_key, ep) in map {
        let Some(key) = normalize_episode_key(raw_key) else {
            continue;
        };
        let info = parse_episode(ep);
        if info.is_empty() {
            continue;
        }
        out.entry(key)
            .and_modify(|existing| existing.merge_missing(info.clone()))
            .or_insert(info);
    }
    out
}

fn parse_episode(ep: &Value) -> EpisodeInfo {
    let image = ep["image"].as_str().and_then(https_url);
    let title = parse_english_title(&ep["title"]);
    let overview = ep["overview"]
        .as_str()
        .and_then(clean_overview)
        .or_else(|| ep["summary"].as_str().and_then(clean_overview));
    let air_date = non_empty_trimmed(ep["airDate"].as_str())
        .or_else(|| non_empty_trimmed(ep["airdate"].as_str()));
    EpisodeInfo {
        image,
        title,
        overview,
        air_date,
    }
}

fn non_empty_trimmed(s: Option<&str>) -> Option<String> {
    let trimmed = s?.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn https_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let rest = trimmed.strip_prefix("https://")?;
    let host = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if host.is_empty() || trimmed.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return None;
    }
    Some(trimmed.to_string())
}

fn parse_english_title(v: &Value) -> Option<String> {
    match v {
        Value::Object(map) => non_empty_trimmed(map.get("en").and_then(Value::as_str)),
        Value::String(s) => non_empty_trimmed(Some(s.as_str())),
        _ => None,
    }
}

fn clean_overview(raw: &str) -> Option<String> {
    let text = raw
        .lines()
        .map(str::trim)
        .filter(|line| {
            !line.is_empty() && !line.starts_with("Source:") && !line.starts_with("(Source:")
        })
        .collect::<Vec<_>>()
        .join(" ");
    (!text.is_empty()).then_some(text)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn normalize_episode_key_handles_integers_decimals_and_skips_specials() {
        assert_eq!(normalize_episode_key("1").as_deref(), Some("1"));
        assert_eq!(normalize_episode_key("01").as_deref(), Some("1"));
        assert_eq!(normalize_episode_key("1.0").as_deref(), Some("1"));
        assert_eq!(normalize_episode_key("1.00").as_deref(), Some("1"));
        assert_eq!(normalize_episode_key(" 12 ").as_deref(), Some("12"));
        assert_eq!(normalize_episode_key("0").as_deref(), Some("0"));
        assert_eq!(normalize_episode_key("0.0").as_deref(), Some("0"));
        assert_eq!(normalize_episode_key("00.50").as_deref(), Some("0.5"));
        assert_eq!(normalize_episode_key("5.5").as_deref(), Some("5.5"));
        assert_eq!(normalize_episode_key("12.250").as_deref(), Some("12.25"));

        for skipped in [
            "S1", "S21", "s1", "C1", "T1", "P1", "O1", "", " ", "-1", "1.2.3", "ep1",
        ] {
            assert_eq!(normalize_episode_key(skipped), None, "key {skipped:?}");
        }
    }

    #[test]
    fn parse_episodes_fixture_with_missing_fields_specials_and_decimals() {
        let payload = json!({
            "titles": { "en": "Frieren: Beyond Journey's End" },
            "episodes": {
                "1": {
                    "episode": "1",
                    "title": {
                        "ja": "冒険の終わり",
                        "en": "The Journey's End",
                        "x-jat": "Bouken no Owari"
                    },
                    "airDate": "2023-09-29",
                    "airdate": "2023-09-28",
                    "runtime": 26,
                    "overview": "The world celebrates the Demon King's defeat.",
                    "image": "https://artworks.thetvdb.com/banners/v4/episode/9350138/screencap/6516db4c3a389.jpg"
                },
                "02.0": {
                    "episode": "2",
                    "title": {
                        "ja": "別に魔法じゃなくたって...",
                        "en": null
                    },
                    "airDate": null,
                    "airdate": "2023-09-29",
                    "overview": "",
                    "summary": "Frieren instructs Fern.\n\nSource: Crunchyroll",
                    "image": "https://artworks.thetvdb.com/banners/v4/episode/9993737/screencap/6516dba58b3fb.jpg"
                },
                "5.50": {
                    "title": { "en": "Recap Special" },
                    "image": "https://artworks.thetvdb.com/banners/ep5_5.jpg"
                },
                "3": {
                    "title": { "en": "  " },
                    "image": "http://insecure.example/ep3.jpg",
                    "overview": null,
                    "airDate": null
                },
                "S1": {
                    "episode": "S1",
                    "title": { "en": "Special 1" },
                    "image": "https://artworks.thetvdb.com/banners/s1.jpg",
                    "overview": "A special episode.",
                    "airDate": "2023-09-24"
                },
                "C1": {
                    "title": { "en": "Opening" }
                }
            }
        });

        let parsed = parse_episodes(&payload);
        assert_eq!(parsed.len(), 3);
        assert!(!parsed.contains_key("S1"));
        assert!(!parsed.contains_key("C1"));
        // Episode 3 had only blank title and http:// image -> dropped as empty.
        assert!(!parsed.contains_key("3"));

        assert_eq!(
            parsed.get("1"),
            Some(&EpisodeInfo {
                image: Some(
                    "https://artworks.thetvdb.com/banners/v4/episode/9350138/screencap/6516db4c3a389.jpg"
                        .into()
                ),
                title: Some("The Journey's End".into()),
                overview: Some("The world celebrates the Demon King's defeat.".into()),
                air_date: Some("2023-09-29".into()),
            })
        );
        // "02.0" normalised to "2"; falls back to `airdate` and cleaned `summary`.
        assert_eq!(
            parsed.get("2"),
            Some(&EpisodeInfo {
                image: Some(
                    "https://artworks.thetvdb.com/banners/v4/episode/9993737/screencap/6516dba58b3fb.jpg"
                        .into()
                ),
                title: None,
                overview: Some("Frieren instructs Fern.".into()),
                air_date: Some("2023-09-29".into()),
            })
        );
        // "5.50" normalised to "5.5".
        assert_eq!(
            parsed.get("5.5"),
            Some(&EpisodeInfo {
                image: Some("https://artworks.thetvdb.com/banners/ep5_5.jpg".into()),
                title: Some("Recap Special".into()),
                overview: None,
                air_date: None,
            })
        );
    }

    #[test]
    fn parse_episodes_handles_empty_and_non_object_payloads() {
        assert!(parse_episodes(&json!({})).is_empty());
        assert!(parse_episodes(&json!({ "episodes": {} })).is_empty());
        assert!(parse_episodes(&json!({ "episodes": null })).is_empty());
        assert!(parse_episodes(&json!("Not Found")).is_empty());
    }

    #[test]
    fn parse_episodes_merges_duplicate_normalized_keys() {
        let payload = json!({
            "episodes": {
                "1": {
                    "title": { "en": "First Episode" }
                },
                "1.0": {
                    "image": "https://artworks.thetvdb.com/banners/ep1.jpg",
                    "airDate": "2024-01-01"
                }
            }
        });
        let parsed = parse_episodes(&payload);
        assert_eq!(parsed.len(), 1);
        assert_eq!(
            parsed.get("1"),
            Some(&EpisodeInfo {
                image: Some("https://artworks.thetvdb.com/banners/ep1.jpg".into()),
                title: Some("First Episode".into()),
                overview: None,
                air_date: Some("2024-01-01".into()),
            })
        );
    }

    #[test]
    fn https_url_accepts_only_valid_https_urls() {
        assert_eq!(
            https_url(" https://artworks.thetvdb.com/banners/1.jpg ").as_deref(),
            Some("https://artworks.thetvdb.com/banners/1.jpg")
        );
        for bad in [
            "",
            "http://artworks.thetvdb.com/banners/1.jpg",
            "HTTPS://artworks.thetvdb.com/banners/1.jpg",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "//artworks.thetvdb.com/banners/1.jpg",
            "/banners/1.jpg",
            "https://",
            "https:///path",
            "https://example.com/a b.jpg",
            "https://example.com/a\nb.jpg",
        ] {
            assert_eq!(https_url(bad), None, "url {bad:?}");
        }
    }

    #[test]
    fn cache_serves_stored_episodes_without_network() {
        let db = Mutex::new(Db::open_in_memory().unwrap());
        assert_eq!(peek(&db, 154587), None);
        assert!(episodes(&db, 0).is_empty());
        assert!(episodes(&db, -5).is_empty());

        let mut stored = HashMap::new();
        stored.insert(
            "1".to_string(),
            EpisodeInfo {
                image: Some("https://artworks.thetvdb.com/banners/1.jpg".into()),
                title: Some("The Journey's End".into()),
                overview: Some("The adventure ends.".into()),
                air_date: Some("2023-09-29".into()),
            },
        );
        db.lock()
            .unwrap()
            .cache_put(&cache_key(154587), &serde_json::to_string(&stored).unwrap())
            .unwrap();

        assert_eq!(peek(&db, 154587), Some(stored.clone()));
        assert_eq!(episodes(&db, 154587), stored);
    }

    #[test]
    fn to_thumbs_keeps_entries_with_title_or_image() {
        let mut map = HashMap::new();
        map.insert(
            "1".to_string(),
            EpisodeInfo {
                image: Some("https://artworks.thetvdb.com/1.jpg".into()),
                title: Some("Ep One".into()),
                overview: Some("Long overview omitted from compact thumbs.".into()),
                air_date: Some("2024-01-01".into()),
            },
        );
        map.insert(
            "2".to_string(),
            EpisodeInfo {
                image: None,
                title: None,
                overview: Some("Overview only.".into()),
                air_date: Some("2024-01-08".into()),
            },
        );
        let thumbs = to_thumbs(&map);
        assert_eq!(thumbs.len(), 1);
        assert_eq!(
            thumbs.get("1"),
            Some(&EpisodeThumb {
                title: Some("Ep One".into()),
                image: Some("https://artworks.thetvdb.com/1.jpg".into()),
            })
        );
    }

    #[test]
    #[ignore = "hits live api.ani.zip and artworks.thetvdb.com"]
    fn live_anizip_fetch_and_tvdb_image_decode() {
        let db = Mutex::new(Db::open_in_memory().unwrap());
        // One Piece (large payload > 1.5 MB)
        let op = episodes(&db, 21);
        assert!(
            op.len() > 1000,
            "expected >1000 One Piece episodes, got {}",
            op.len()
        );
        let ep1 = op.get("1").expect("One Piece ep 1");
        assert!(ep1.title.is_some());
        let img_url = ep1.image.as_deref().expect("One Piece ep 1 image");
        assert!(img_url.starts_with("https://"));

        // Verify the app's image pipeline fetches and decodes the TVDB thumbnail.
        let bytes = net::get_bytes(img_url, &[]).expect("fetch TVDB image");
        let (_, w, h) =
            crate::images::decode_render_image_with_size(&bytes).expect("decode TVDB image");
        assert!(w > 0 && h > 0);

        // Recent seasonal show (Gachiakuta, 2025)
        let seasonal = episodes(&db, 178025);
        assert!(seasonal.contains_key("1"), "expected seasonal ep 1");

        // Non-existent id returns 404 -> cached empty map without error.
        let missing = episodes(&db, 999_999_999);
        assert!(missing.is_empty());
        assert_eq!(peek(&db, 999_999_999), Some(HashMap::new()));
    }
}
