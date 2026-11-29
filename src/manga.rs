//! Cached MangaDex fetchers backed by `api_cache` with stale fallback.

#![allow(dead_code)]

use std::sync::Mutex;

use anyhow::Result;

use crate::catalog;
use crate::db::Db;
use crate::mangadex::{self, Chapter, Manga};

const SEARCH_TTL_SECS: i64 = 60 * 60;
const DETAIL_TTL_SECS: i64 = 6 * 60 * 60;

fn search_key(title: Option<&str>, offset: u32) -> String {
    let q = title.map(str::trim).unwrap_or_default();
    format!("mangadex:search:{q}:{offset}")
}

fn title_key(id: &str) -> String {
    format!("mangadex:manga:{id}")
}

fn chapters_key(id: &str, lang: &str) -> String {
    format!("mangadex:feed:{id}:{lang}")
}

/// Popular manga (when `title` is None/blank) or title search, cached for 1 hour.
pub fn search(db: &Mutex<Db>, title: Option<&str>, offset: u32) -> Result<(Vec<Manga>, u32)> {
    let key = search_key(title, offset);
    catalog::fetch_cached(db, &key, SEARCH_TTL_SECS, || {
        mangadex::search(title, offset)
    })
}

/// Single manga title metadata, cached for 6 hours.
pub fn title(db: &Mutex<Db>, id: &str) -> Result<Manga> {
    let key = title_key(id);
    catalog::fetch_cached(db, &key, DETAIL_TTL_SECS, || mangadex::manga(id))
}

/// Full chapter list for `id` in `lang`, cached for 6 hours.
pub fn chapters(db: &Mutex<Db>, id: &str, lang: &str) -> Result<Vec<Chapter>> {
    let key = chapters_key(id, lang);
    catalog::fetch_cached(db, &key, DETAIL_TTL_SECS, || mangadex::feed(id, lang))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_keys_match_spec() {
        assert_eq!(search_key(None, 0), "mangadex:search::0");
        assert_eq!(
            search_key(Some(" frieren "), 30),
            "mangadex:search:frieren:30"
        );
        assert_eq!(title_key("abc"), "mangadex:manga:abc");
        assert_eq!(chapters_key("abc", "en"), "mangadex:feed:abc:en");
    }

    #[test]
    fn cached_fetchers_serve_fresh_cache_without_network() {
        let db = Mutex::new(Db::open_in_memory().unwrap());
        let sample = Manga {
            id: "m1".into(),
            title: "Frieren".into(),
            ..Default::default()
        };
        let search_json = serde_json::to_string(&(vec![sample.clone()], 1u32)).unwrap();
        let manga_json = serde_json::to_string(&sample).unwrap();
        let ch = Chapter {
            id: "ch1".into(),
            chapter: Some("1".into()),
            pages: 20,
            ..Default::default()
        };
        let feed_json = serde_json::to_string(&vec![ch.clone()]).unwrap();
        {
            let guard = db.lock().unwrap();
            guard.cache_put("mangadex:search::0", &search_json).unwrap();
            guard.cache_put("mangadex:manga:m1", &manga_json).unwrap();
            guard.cache_put("mangadex:feed:m1:en", &feed_json).unwrap();
        }
        assert_eq!(search(&db, None, 0).unwrap(), (vec![sample.clone()], 1));
        assert_eq!(title(&db, "m1").unwrap(), sample);
        assert_eq!(chapters(&db, "m1", "en").unwrap(), vec![ch]);
    }
}
