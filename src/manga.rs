//! Cached MangaDex fetchers backed by `api_cache` with stale fallback.

use std::sync::Mutex;

use anyhow::Result;

use crate::catalog;
use crate::db::Db;
use crate::mangadex::{self, Chapter, Manga, PopularPeriod, UpdatesFeed};

const SEARCH_TTL_SECS: i64 = 60 * 60;
const DETAIL_TTL_SECS: i64 = 6 * 60 * 60;
const UPDATES_TTL_SECS: i64 = 10 * 60;
const SHELF_TTL_SECS: i64 = 6 * 60 * 60;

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

fn updates_key(lang: &str, offset: u32) -> String {
    format!("mangadex:updates:{lang}:{offset}")
}

fn popular_key(lang: &str, period: PopularPeriod) -> String {
    format!("mangadex:popular:{lang}:{}", period.key())
}

fn recently_added_key(lang: &str) -> String {
    format!("mangadex:recent:{lang}")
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

/// Latest chapter updates and follow-ordered hot updates in `lang`, cached for 10 minutes.
pub fn updates(db: &Mutex<Db>, lang: &str, offset: u32) -> Result<UpdatesFeed> {
    let key = updates_key(lang, offset);
    catalog::fetch_cached(db, &key, UPDATES_TTL_SECS, || {
        mangadex::updates(lang, offset)
    })
}

/// Popular manga with chapters in `lang` for `period`, cached for 6 hours.
pub fn popular(db: &Mutex<Db>, lang: &str, period: PopularPeriod) -> Result<Vec<Manga>> {
    let key = popular_key(lang, period);
    catalog::fetch_cached(db, &key, SHELF_TTL_SECS, || mangadex::popular(lang, period))
}

/// Recently added manga with chapters in `lang`, cached for 6 hours.
pub fn recently_added(db: &Mutex<Db>, lang: &str) -> Result<Vec<Manga>> {
    let key = recently_added_key(lang);
    catalog::fetch_cached(db, &key, SHELF_TTL_SECS, || mangadex::recently_added(lang))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mangadex::MangaUpdate;

    #[test]
    fn cache_keys_match_spec() {
        assert_eq!(search_key(None, 0), "mangadex:search::0");
        assert_eq!(
            search_key(Some(" frieren "), 30),
            "mangadex:search:frieren:30"
        );
        assert_eq!(title_key("abc"), "mangadex:manga:abc");
        assert_eq!(chapters_key("abc", "en"), "mangadex:feed:abc:en");
        assert_eq!(updates_key("en", 0), "mangadex:updates:en:0");
        assert_eq!(updates_key("es-la", 100), "mangadex:updates:es-la:100");
        assert_eq!(
            popular_key("en", PopularPeriod::Month),
            "mangadex:popular:en:month"
        );
        assert_eq!(
            popular_key("en", PopularPeriod::Year),
            "mangadex:popular:en:year"
        );
        assert_eq!(
            popular_key("en", PopularPeriod::AllTime),
            "mangadex:popular:en:all"
        );
        assert_eq!(recently_added_key("en"), "mangadex:recent:en");
    }

    #[test]
    fn cached_fetchers_serve_fresh_cache_without_network() {
        let db = Mutex::new(Db::open_in_memory().unwrap());
        let sample = Manga {
            id: "m1".into(),
            title: "Frieren".into(),
            original_language: Some("ja".into()),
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
        let update = MangaUpdate {
            manga: sample.clone(),
            chapter: ch.clone(),
            readable_at: Some("2026-11-30T07:00:00+00:00".into()),
        };
        let updates_feed = UpdatesFeed {
            hot: vec![update.clone()],
            latest: vec![update],
            total_chapters: 100,
            consumed_chapters: 1,
        };
        let updates_json = serde_json::to_string(&updates_feed).unwrap();
        let list_json = serde_json::to_string(&vec![sample.clone()]).unwrap();
        {
            let guard = db.lock().unwrap();
            guard.cache_put("mangadex:search::0", &search_json).unwrap();
            guard.cache_put("mangadex:manga:m1", &manga_json).unwrap();
            guard.cache_put("mangadex:feed:m1:en", &feed_json).unwrap();
            guard
                .cache_put("mangadex:updates:en:0", &updates_json)
                .unwrap();
            guard
                .cache_put("mangadex:popular:en:month", &list_json)
                .unwrap();
            guard.cache_put("mangadex:recent:en", &list_json).unwrap();
        }
        assert_eq!(search(&db, None, 0).unwrap(), (vec![sample.clone()], 1));
        assert_eq!(title(&db, "m1").unwrap(), sample);
        assert_eq!(chapters(&db, "m1", "en").unwrap(), vec![ch]);
        assert_eq!(updates(&db, "en", 0).unwrap(), updates_feed);
        assert_eq!(
            popular(&db, "en", PopularPeriod::Month).unwrap(),
            vec![sample.clone()]
        );
        assert_eq!(recently_added(&db, "en").unwrap(), vec![sample]);
    }
}
