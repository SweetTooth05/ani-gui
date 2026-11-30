use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use rusqlite::types::{FromSql, FromSqlError, FromSqlResult, ToSqlOutput, ValueRef};
use rusqlite::{Connection, OpenFlags, OptionalExtension, Row, ToSql, params};

use crate::lists::{Account, AiringStatus, ListStatus, PendingPush, RemoteEntry, Service};
pub use crate::model::MangaProgress;
use crate::model::{
    AUTO_DROP_CHOICES, DlStatus, DownloadRecord, Mode, Progress, SEEK_CHOICES, Settings,
    ShowRecord, ShowSummary, UP_NEXT_CHOICES,
};

const SCHEMA_V1: &str = "
CREATE TABLE shows (
    id TEXT PRIMARY KEY,
    anilist_id INTEGER,
    title TEXT NOT NULL,
    english_title TEXT,
    cover_url TEXT NOT NULL,
    banner_url TEXT,
    synopsis TEXT,
    genres_json TEXT,
    score INTEGER,
    year INTEGER,
    format TEXT,
    status TEXT,
    sub_count INTEGER NOT NULL DEFAULT 0,
    dub_count INTEGER NOT NULL DEFAULT 0,
    media_json TEXT,
    updated_at INTEGER NOT NULL
);
CREATE TABLE progress (
    show_id TEXT NOT NULL,
    mode TEXT NOT NULL,
    ep TEXT NOT NULL,
    position REAL NOT NULL,
    duration REAL NOT NULL,
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (show_id, mode, ep)
);
CREATE TABLE my_list (
    show_id TEXT PRIMARY KEY,
    added_at INTEGER NOT NULL
);
CREATE TABLE downloads (
    id TEXT PRIMARY KEY,
    show_id TEXT NOT NULL,
    title TEXT NOT NULL,
    ep TEXT NOT NULL,
    mode TEXT NOT NULL,
    quality TEXT NOT NULL,
    path TEXT,
    status TEXT NOT NULL,
    progress REAL NOT NULL DEFAULT 0,
    error TEXT,
    created_at INTEGER NOT NULL
);
CREATE TABLE settings (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
CREATE TABLE api_cache (
    key TEXT PRIMARY KEY,
    json TEXT NOT NULL,
    fetched_at INTEGER NOT NULL
);
";

/// ani-cli's own (provider) title per show, for its "Select anime" menu.
const SCHEMA_V2: &str = "
CREATE TABLE provider_titles (
    show_id TEXT PRIMARY KEY,
    title TEXT NOT NULL
);
";

/// MyAnimeList / AniList accounts (`crate::lists`). Tokens are not here:
/// they live in the OS keychain.
/// - `list_accounts`: client ID and sign-in state per service.
/// - `list_entries`: each service's list as last imported or pushed, keyed
///   by the service's own media id.
/// - `list_id_map`: MAL id to AniList id (NULL: AniList has no match).
/// - `list_pending`: pushes that failed, retried on the next sync; one per
///   (service, show), holding the whole desired entry.
/// - `list_rating_prompts`: finished shows the user hasn't rated yet.
const SCHEMA_V3: &str = "
CREATE TABLE list_accounts (
    service TEXT PRIMARY KEY,
    client_id TEXT NOT NULL DEFAULT '',
    user_id INTEGER,
    user_name TEXT,
    connected_at INTEGER,
    last_sync INTEGER,
    last_error TEXT
);
CREATE TABLE list_entries (
    service TEXT NOT NULL,
    remote_id INTEGER NOT NULL,
    anilist_id INTEGER,
    mal_id INTEGER,
    status TEXT NOT NULL,
    progress INTEGER NOT NULL DEFAULT 0,
    score REAL,
    episodes INTEGER,
    title TEXT NOT NULL DEFAULT '',
    cover_url TEXT NOT NULL DEFAULT '',
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (service, remote_id)
);
CREATE INDEX list_entries_anilist ON list_entries (anilist_id);
CREATE TABLE list_id_map (
    mal_id INTEGER PRIMARY KEY,
    anilist_id INTEGER,
    checked_at INTEGER NOT NULL
);
CREATE INDEX list_id_map_anilist ON list_id_map (anilist_id);
CREATE TABLE list_pending (
    service TEXT NOT NULL,
    anilist_id INTEGER NOT NULL,
    status TEXT NOT NULL,
    progress INTEGER NOT NULL,
    score REAL,
    attempts INTEGER NOT NULL DEFAULT 0,
    last_error TEXT,
    created_at INTEGER NOT NULL,
    PRIMARY KEY (service, anilist_id)
);
CREATE TABLE list_rating_prompts (
    anilist_id INTEGER PRIMARY KEY,
    created_at INTEGER NOT NULL
);
";

const SCHEMA_V4: &str = "
CREATE INDEX IF NOT EXISTS shows_anilist_id ON shows (anilist_id, updated_at DESC);
CREATE INDEX IF NOT EXISTS progress_show_updated ON progress (show_id, updated_at DESC);
CREATE INDEX IF NOT EXISTS my_list_added_at ON my_list (added_at DESC);
CREATE INDEX IF NOT EXISTS downloads_created_at ON downloads (created_at DESC);
";

const SCHEMA_V5: &str = "
CREATE TABLE manga_progress (
    manga_id TEXT PRIMARY KEY,
    chapter_id TEXT NOT NULL,
    chapter TEXT,
    page INTEGER NOT NULL DEFAULT 0,
    title TEXT NOT NULL,
    cover_url TEXT,
    updated_at INTEGER NOT NULL
);
";

const SCHEMA_V6: &str = "
ALTER TABLE list_entries ADD COLUMN airing_status TEXT;
";

const ENTRY_COLUMNS: &str = "service, remote_id, anilist_id, mal_id, status, progress, score, \
    episodes, title, cover_url, updated_at, airing_status";

pub struct Db {
    conn: Connection,
}

impl Db {
    pub fn open(path: &Path) -> Result<Db> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        let conn = Connection::open(path)
            .with_context(|| format!("opening database {}", path.display()))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "temp_store", "MEMORY")?;
        conn.pragma_update(None, "cache_size", -16000)?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        Db::init(conn)
    }

    #[cfg(test)]
    pub fn open_in_memory() -> Result<Db> {
        Db::init(Connection::open_in_memory()?)
    }

    fn init(mut conn: Connection) -> Result<Db> {
        conn.set_prepared_statement_cache_capacity(64);
        let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        let migrations = [
            (1, SCHEMA_V1),
            (2, SCHEMA_V2),
            (3, SCHEMA_V3),
            (4, SCHEMA_V4),
            (5, SCHEMA_V5),
            (6, SCHEMA_V6),
        ];
        if migrations.iter().any(|&(target, _)| version < target) {
            let tx = conn.transaction()?;
            for &(target, schema) in &migrations {
                if version < target {
                    tx.execute_batch(schema)?;
                    tx.pragma_update(None, "user_version", target)?;
                }
            }
            tx.commit()?;
        }
        Ok(Db { conn })
    }

    /// A record without `media` keeps the stored AniList data (`media_json` and
    /// the columns derived from it); a record with `media` replaces all of it.
    pub fn upsert_show(&self, show: &ShowRecord) -> Result<()> {
        let s = &show.summary;
        let m = show.media.as_ref();
        let genres_json = m.map(|m| serde_json::to_string(&m.genres)).transpose()?;
        let media_json = m.map(serde_json::to_string).transpose()?;
        self.conn.execute(
            "INSERT INTO shows (id, anilist_id, title, english_title, cover_url, banner_url,
                 synopsis, genres_json, score, year, format, status, sub_count, dub_count,
                 media_json, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)
             ON CONFLICT(id) DO UPDATE SET
                 anilist_id = excluded.anilist_id, title = excluded.title,
                 english_title = excluded.english_title, cover_url = excluded.cover_url,
                 sub_count = excluded.sub_count, dub_count = excluded.dub_count,
                 updated_at = excluded.updated_at,
                 banner_url = IIF(excluded.media_json IS NULL, shows.banner_url, excluded.banner_url),
                 synopsis = IIF(excluded.media_json IS NULL, shows.synopsis, excluded.synopsis),
                 genres_json = IIF(excluded.media_json IS NULL, shows.genres_json, excluded.genres_json),
                 score = IIF(excluded.media_json IS NULL, shows.score, excluded.score),
                 year = IIF(excluded.media_json IS NULL, shows.year, excluded.year),
                 format = IIF(excluded.media_json IS NULL, shows.format, excluded.format),
                 status = IIF(excluded.media_json IS NULL, shows.status, excluded.status),
                 media_json = COALESCE(excluded.media_json, shows.media_json)",
            params![
                s.id,
                s.anilist_id,
                s.title,
                s.english_title,
                s.cover_url,
                m.and_then(|m| m.banner_url.as_deref()),
                m.and_then(|m| m.synopsis.as_deref()),
                genres_json,
                m.and_then(|m| m.score),
                m.and_then(|m| m.year),
                m.and_then(|m| m.format.as_deref()),
                m.and_then(|m| m.status.as_deref()),
                s.sub_count,
                s.dub_count,
                media_json,
                show.updated_at,
            ],
        )?;
        Ok(())
    }

    pub fn get_show(&self, id: &str) -> Result<Option<ShowRecord>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT id, title, english_title, cover_url, anilist_id, sub_count, dub_count,
                 media_json, updated_at
             FROM shows WHERE id = ?1",
        )?;
        let row = stmt
            .query_row([id], |r| {
                let summary = ShowSummary {
                    id: r.get(0)?,
                    title: r.get(1)?,
                    english_title: r.get(2)?,
                    cover_url: r.get(3)?,
                    anilist_id: r.get(4)?,
                    sub_count: r.get(5)?,
                    dub_count: r.get(6)?,
                };
                let media_json: Option<String> = r.get(7)?;
                Ok((summary, media_json, r.get::<_, i64>(8)?))
            })
            .optional()?;
        let Some((summary, media_json, updated_at)) = row else {
            return Ok(None);
        };
        let media = media_json
            .map(|json| serde_json::from_str(&json))
            .transpose()
            .with_context(|| format!("decoding media_json for show {id}"))?;
        Ok(Some(ShowRecord {
            summary,
            media,
            updated_at,
        }))
    }

    pub fn save_progress(&self, p: &Progress) -> Result<()> {
        let mut stmt = self.conn.prepare_cached(
            "INSERT INTO progress (show_id, mode, ep, position, duration, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(show_id, mode, ep) DO UPDATE SET
                 position = excluded.position, duration = excluded.duration,
                 updated_at = excluded.updated_at",
        )?;
        stmt.execute(params![
            p.show_id,
            p.mode,
            p.ep,
            p.position,
            p.duration,
            p.updated_at
        ])?;
        Ok(())
    }

    pub fn progress_for_show(&self, show_id: &str, mode: Mode) -> Result<Vec<Progress>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT show_id, mode, ep, position, duration, updated_at FROM progress
             WHERE show_id = ?1 AND mode = ?2
             ORDER BY CAST(ep AS REAL), ep",
        )?;
        let rows = stmt.query_map(params![show_id, mode], progress_from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn recent_progress(&self, limit: usize) -> Result<Vec<Progress>> {
        // Ties on updated_at go to the most recently inserted row.
        let mut stmt = self.conn.prepare_cached(
            "SELECT show_id, mode, ep, position, duration, updated_at FROM (
                 SELECT *, rowid AS rid, ROW_NUMBER() OVER (
                     PARTITION BY show_id ORDER BY updated_at DESC, rowid DESC
                 ) AS rn
                 FROM progress
             )
             WHERE rn = 1
             ORDER BY updated_at DESC, rid DESC LIMIT ?1",
        )?;
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let rows = stmt.query_map([limit], progress_from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn save_manga_progress(&self, p: &MangaProgress) -> Result<()> {
        let mut stmt = self.conn.prepare_cached(
            "INSERT INTO manga_progress
                 (manga_id, chapter_id, chapter, page, title, cover_url, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(manga_id) DO UPDATE SET
                 chapter_id = excluded.chapter_id,
                 chapter = excluded.chapter,
                 page = excluded.page,
                 title = excluded.title,
                 cover_url = excluded.cover_url,
                 updated_at = excluded.updated_at",
        )?;
        stmt.execute(params![
            p.manga_id,
            p.chapter_id,
            p.chapter,
            p.page,
            p.title,
            p.cover_url,
            p.updated_at,
        ])?;
        Ok(())
    }

    pub fn manga_progress(&self, manga_id: &str) -> Result<Option<MangaProgress>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT manga_id, chapter_id, chapter, page, title, cover_url, updated_at
             FROM manga_progress WHERE manga_id = ?1",
        )?;
        Ok(stmt
            .query_row([manga_id], manga_progress_from_row)
            .optional()?)
    }

    pub fn recent_manga(&self, limit: usize) -> Result<Vec<MangaProgress>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT manga_id, chapter_id, chapter, page, title, cover_url, updated_at
             FROM manga_progress
             ORDER BY updated_at DESC, rowid DESC LIMIT ?1",
        )?;
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let rows = stmt.query_map([limit], manga_progress_from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn my_list_add(&self, show_id: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO my_list (show_id, added_at) VALUES (?1, ?2)
             ON CONFLICT(show_id) DO NOTHING",
            params![show_id, now()],
        )?;
        Ok(())
    }

    pub fn my_list_remove(&self, show_id: &str) -> Result<()> {
        self.conn
            .execute("DELETE FROM my_list WHERE show_id = ?1", [show_id])?;
        Ok(())
    }

    pub fn my_list_contains(&self, show_id: &str) -> Result<bool> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT 1 FROM my_list WHERE show_id = ?1")?;
        let found = stmt.query_row([show_id], |_| Ok(())).optional()?;
        Ok(found.is_some())
    }

    #[allow(dead_code)]
    pub fn my_list(&self) -> Result<Vec<String>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT show_id FROM my_list ORDER BY added_at DESC, rowid DESC")?;
        let rows = stmt.query_map([], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Saved shows in `my_list` order, loaded in a single query.
    pub fn my_list_shows(&self) -> Result<Vec<ShowRecord>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT s.id, s.title, s.english_title, s.cover_url, s.anilist_id, s.sub_count,
                 s.dub_count, s.media_json, s.updated_at
             FROM my_list m
             JOIN shows s ON s.id = m.show_id
             ORDER BY m.added_at DESC, m.rowid DESC",
        )?;
        let rows = stmt.query_map([], |r| {
            let summary = ShowSummary {
                id: r.get(0)?,
                title: r.get(1)?,
                english_title: r.get(2)?,
                cover_url: r.get(3)?,
                anilist_id: r.get(4)?,
                sub_count: r.get(5)?,
                dub_count: r.get(6)?,
            };
            let media_json: Option<String> = r.get(7)?;
            Ok((summary, media_json, r.get::<_, i64>(8)?))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (summary, media_json, updated_at) = row?;
            let media = media_json
                .map(|json| serde_json::from_str(&json))
                .transpose()
                .with_context(|| format!("decoding media_json for show {}", summary.id))?;
            out.push(ShowRecord {
                summary,
                media,
                updated_at,
            });
        }
        Ok(out)
    }

    pub fn upsert_download(&self, d: &DownloadRecord) -> Result<()> {
        self.conn.execute(
            "INSERT INTO downloads (id, show_id, title, ep, mode, quality, path, status,
                 progress, error, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
             ON CONFLICT(id) DO UPDATE SET
                 show_id = excluded.show_id, title = excluded.title, ep = excluded.ep,
                 mode = excluded.mode, quality = excluded.quality, path = excluded.path,
                 status = excluded.status, progress = excluded.progress,
                 error = excluded.error, created_at = excluded.created_at",
            params![
                d.id,
                d.show_id,
                d.title,
                d.ep,
                d.mode,
                d.quality,
                d.path,
                d.status,
                f64::from(d.progress),
                d.error,
                d.created_at,
            ],
        )?;
        Ok(())
    }

    /// Newest first.
    pub fn list_downloads(&self) -> Result<Vec<DownloadRecord>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, show_id, title, ep, mode, quality, path, status, progress, error,
                 created_at
             FROM downloads ORDER BY created_at DESC, rowid DESC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(DownloadRecord {
                id: r.get(0)?,
                show_id: r.get(1)?,
                title: r.get(2)?,
                ep: r.get(3)?,
                mode: r.get(4)?,
                quality: r.get(5)?,
                path: r.get(6)?,
                status: r.get(7)?,
                progress: r.get::<_, f64>(8)? as f32,
                error: r.get(9)?,
                created_at: r.get(10)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn delete_download(&self, id: &str) -> Result<()> {
        self.conn
            .execute("DELETE FROM downloads WHERE id = ?1", [id])?;
        Ok(())
    }

    /// Missing or unparsable keys fall back to `Settings::default()`.
    pub fn load_settings(&self) -> Result<Settings> {
        let mut settings = Settings::default();
        let mut stmt = self.conn.prepare("SELECT key, value FROM settings")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        for row in rows {
            let (key, value) = row?;
            apply_setting(&mut settings, &key, value);
        }
        Ok(settings)
    }

    pub fn save_settings(&self, s: &Settings) -> Result<()> {
        let entries = setting_entries(s)?;
        let tx = self.conn.unchecked_transaction()?;
        for (key, value) in entries {
            tx.execute(
                "INSERT INTO settings (key, value) VALUES (?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![key, value],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Returns the cached JSON only if it was fetched at most `max_age_secs` ago.
    pub fn cache_get(&self, key: &str, max_age_secs: i64) -> Result<Option<String>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT json FROM api_cache WHERE key = ?1 AND fetched_at >= ?2")?;
        let json = stmt
            .query_row(params![key, now().saturating_sub(max_age_secs)], |r| {
                r.get(0)
            })
            .optional()?;
        Ok(json)
    }

    pub fn cache_get_stale(&self, key: &str) -> Result<Option<String>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT json FROM api_cache WHERE key = ?1")?;
        let json = stmt.query_row([key], |r| r.get(0)).optional()?;
        Ok(json)
    }

    pub fn cache_put(&self, key: &str, json: &str) -> Result<()> {
        self.cache_put_at(key, json, now())
    }

    pub fn get_provider_title(&self, show_id: &str) -> Result<Option<String>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT title FROM provider_titles WHERE show_id = ?1")?;
        let title = stmt.query_row([show_id], |r| r.get(0)).optional()?;
        Ok(title)
    }

    /// Every remembered (show_id, provider title) pair.
    pub fn provider_titles(&self) -> Result<Vec<(String, String)>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT show_id, title FROM provider_titles ORDER BY rowid")?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn set_provider_title(&self, show_id: &str, title: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO provider_titles (show_id, title) VALUES (?1, ?2)
             ON CONFLICT(show_id) DO UPDATE SET title = excluded.title",
            [show_id, title],
        )?;
        Ok(())
    }

    pub fn clear_provider_title(&self, show_id: &str) -> Result<()> {
        self.conn
            .execute("DELETE FROM provider_titles WHERE show_id = ?1", [show_id])?;
        Ok(())
    }

    pub fn list_accounts(&self) -> Result<Vec<Account>> {
        let mut stmt = self.conn.prepare(
            "SELECT service, client_id, user_name, connected_at, last_sync, last_error
             FROM list_accounts ORDER BY service",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(Account {
                service: r.get(0)?,
                client_id: r.get(1)?,
                user_name: r.get(2)?,
                connected_at: r.get(3)?,
                last_sync: r.get(4)?,
                last_error: r.get(5)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// The account row, or an empty one when none was saved.
    pub fn list_account(&self, service: Service) -> Result<Account> {
        Ok(self
            .list_accounts()?
            .into_iter()
            .find(|a| a.service == service)
            .unwrap_or_else(|| Account::empty(service)))
    }

    /// The service's user id (AniList's list query needs it).
    pub fn list_user_id(&self, service: Service) -> Result<Option<i64>> {
        let id = self
            .conn
            .query_row(
                "SELECT user_id FROM list_accounts WHERE service = ?1",
                [service],
                |r| r.get(0),
            )
            .optional()?;
        Ok(id.flatten())
    }

    pub fn set_list_client_id(&self, service: Service, client_id: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO list_accounts (service, client_id) VALUES (?1, ?2)
             ON CONFLICT(service) DO UPDATE SET client_id = excluded.client_id",
            params![service, client_id],
        )?;
        Ok(())
    }

    pub fn set_list_connected(
        &self,
        service: Service,
        client_id: &str,
        user_id: i64,
        user_name: &str,
        at: i64,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO list_accounts (service, client_id, user_id, user_name, connected_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(service) DO UPDATE SET
                 client_id = excluded.client_id, user_id = excluded.user_id,
                 user_name = excluded.user_name, connected_at = excluded.connected_at,
                 last_error = NULL",
            params![service, client_id, user_id, user_name, at],
        )?;
        Ok(())
    }

    /// Marks the account signed out, keeping its imported list (it is
    /// still the user's list; reconnecting refreshes it).
    pub fn set_list_disconnected(&self, service: Service, error: Option<&str>) -> Result<()> {
        self.conn.execute(
            "INSERT INTO list_accounts (service, last_error) VALUES (?1, ?2)
             ON CONFLICT(service) DO UPDATE SET
                 connected_at = NULL, last_error = excluded.last_error",
            params![service, error],
        )?;
        Ok(())
    }

    /// Forgets everything about the account but its client ID.
    pub fn forget_list_account(&self, service: Service) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "UPDATE list_accounts SET user_id = NULL, user_name = NULL, connected_at = NULL,
                 last_sync = NULL, last_error = NULL
             WHERE service = ?1",
            [service],
        )?;
        tx.execute("DELETE FROM list_entries WHERE service = ?1", [service])?;
        tx.execute("DELETE FROM list_pending WHERE service = ?1", [service])?;
        tx.commit()?;
        Ok(())
    }

    pub fn set_list_synced(&self, service: Service, at: i64) -> Result<()> {
        self.conn.execute(
            "UPDATE list_accounts SET last_sync = ?2, last_error = NULL WHERE service = ?1",
            params![service, at],
        )?;
        Ok(())
    }

    pub fn set_list_error(&self, service: Service, error: Option<&str>) -> Result<()> {
        self.conn.execute(
            "UPDATE list_accounts SET last_error = ?2 WHERE service = ?1",
            params![service, error],
        )?;
        Ok(())
    }

    /// Replaces the service's whole list with a fresh import.
    pub fn replace_list_entries(&self, service: Service, entries: &[RemoteEntry]) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        tx.execute("DELETE FROM list_entries WHERE service = ?1", [service])?;
        for entry in entries.iter().filter(|e| e.service == service) {
            insert_list_entry(&tx, entry)?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn upsert_list_entry(&self, entry: &RemoteEntry) -> Result<()> {
        insert_list_entry(&self.conn, entry)
    }

    pub fn list_entries(&self) -> Result<Vec<RemoteEntry>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {ENTRY_COLUMNS} FROM list_entries ORDER BY updated_at DESC, service"
        ))?;
        let rows = stmt.query_map([], entry_from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn list_entries_for(&self, anilist_id: i64) -> Result<Vec<RemoteEntry>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {ENTRY_COLUMNS} FROM list_entries WHERE anilist_id = ?1 ORDER BY service"
        ))?;
        let rows = stmt.query_map([anilist_id], entry_from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn list_entry(&self, service: Service, anilist_id: i64) -> Result<Option<RemoteEntry>> {
        let entry = self
            .conn
            .query_row(
                &format!(
                    "SELECT {ENTRY_COLUMNS} FROM list_entries
                     WHERE service = ?1 AND anilist_id = ?2 LIMIT 1"
                ),
                params![service, anilist_id],
                entry_from_row,
            )
            .optional()?;
        Ok(entry)
    }

    /// Cached mappings for `mal_ids`: Some(None) means AniList has no match.
    pub fn cached_anilist_ids(&self, mal_ids: &[i64]) -> Result<HashMap<i64, Option<i64>>> {
        let mut stmt = self
            .conn
            .prepare("SELECT anilist_id FROM list_id_map WHERE mal_id = ?1")?;
        let mut found = HashMap::new();
        for &mal_id in mal_ids {
            if let Some(anilist_id) = stmt
                .query_row([mal_id], |r| r.get::<_, Option<i64>>(0))
                .optional()?
            {
                found.insert(mal_id, anilist_id);
            }
        }
        Ok(found)
    }

    pub fn put_id_mapping(&self, mal_id: i64, anilist_id: Option<i64>) -> Result<()> {
        self.conn.execute(
            "INSERT INTO list_id_map (mal_id, anilist_id, checked_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(mal_id) DO UPDATE SET
                 anilist_id = excluded.anilist_id, checked_at = excluded.checked_at",
            params![mal_id, anilist_id, now()],
        )?;
        Ok(())
    }

    /// The MAL id known for an AniList id, from the map or any list entry.
    pub fn mal_id_for(&self, anilist_id: i64) -> Result<Option<i64>> {
        let id = self
            .conn
            .query_row(
                "SELECT mal_id FROM list_id_map WHERE anilist_id = ?1
                 UNION ALL
                 SELECT mal_id FROM list_entries WHERE anilist_id = ?1 AND mal_id IS NOT NULL
                 LIMIT 1",
                [anilist_id],
                |r| r.get(0),
            )
            .optional()?;
        Ok(id)
    }

    /// Queues a push, replacing any queued one for the same show and
    /// service (a queued score survives a push without one).
    pub fn queue_list_push(&self, push: &PendingPush) -> Result<()> {
        self.conn.execute(
            "INSERT INTO list_pending (service, anilist_id, status, progress, score, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(service, anilist_id) DO UPDATE SET
                 status = excluded.status, progress = excluded.progress,
                 score = COALESCE(excluded.score, list_pending.score)",
            params![
                push.service,
                push.anilist_id,
                push.status,
                push.progress,
                push.score.map(f64::from),
                now()
            ],
        )?;
        Ok(())
    }

    /// Oldest first.
    pub fn pending_list_pushes(&self, service: Service) -> Result<Vec<PendingPush>> {
        let mut stmt = self.conn.prepare(
            "SELECT service, anilist_id, status, progress, score FROM list_pending
             WHERE service = ?1 ORDER BY created_at, rowid",
        )?;
        let rows = stmt.query_map([service], |r| {
            Ok(PendingPush {
                service: r.get(0)?,
                anilist_id: r.get(1)?,
                status: r.get(2)?,
                progress: r.get(3)?,
                score: r.get::<_, Option<f64>>(4)?.map(|s| s as f32),
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn delete_list_push(&self, service: Service, anilist_id: i64) -> Result<()> {
        self.conn.execute(
            "DELETE FROM list_pending WHERE service = ?1 AND anilist_id = ?2",
            params![service, anilist_id],
        )?;
        Ok(())
    }

    pub fn list_push_failed(&self, service: Service, anilist_id: i64, error: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE list_pending SET attempts = attempts + 1, last_error = ?3
             WHERE service = ?1 AND anilist_id = ?2",
            params![service, anilist_id, error],
        )?;
        Ok(())
    }

    pub fn add_rating_prompt(&self, anilist_id: i64) -> Result<()> {
        self.conn.execute(
            "INSERT INTO list_rating_prompts (anilist_id, created_at) VALUES (?1, ?2)
             ON CONFLICT(anilist_id) DO NOTHING",
            params![anilist_id, now()],
        )?;
        Ok(())
    }

    pub fn rating_prompt(&self, anilist_id: i64) -> Result<bool> {
        let found = self
            .conn
            .query_row(
                "SELECT 1 FROM list_rating_prompts WHERE anilist_id = ?1",
                [anilist_id],
                |_| Ok(()),
            )
            .optional()?;
        Ok(found.is_some())
    }

    pub fn clear_rating_prompt(&self, anilist_id: i64) -> Result<()> {
        self.conn.execute(
            "DELETE FROM list_rating_prompts WHERE anilist_id = ?1",
            [anilist_id],
        )?;
        Ok(())
    }

    /// The most recently stored AllAnime show for an AniList id.
    pub fn show_by_anilist_id(&self, anilist_id: i64) -> Result<Option<ShowRecord>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT id, title, english_title, cover_url, anilist_id, sub_count, dub_count,
                 media_json, updated_at
             FROM shows WHERE anilist_id = ?1
             ORDER BY updated_at DESC, rowid DESC LIMIT 1",
        )?;
        let row = stmt
            .query_row([anilist_id], |r| {
                let summary = ShowSummary {
                    id: r.get(0)?,
                    title: r.get(1)?,
                    english_title: r.get(2)?,
                    cover_url: r.get(3)?,
                    anilist_id: r.get(4)?,
                    sub_count: r.get(5)?,
                    dub_count: r.get(6)?,
                };
                let media_json: Option<String> = r.get(7)?;
                Ok((summary, media_json, r.get::<_, i64>(8)?))
            })
            .optional()?;
        let Some((summary, media_json, updated_at)) = row else {
            return Ok(None);
        };
        let media = media_json
            .map(|json| serde_json::from_str(&json))
            .transpose()
            .with_context(|| format!("decoding media_json for show {}", summary.id))?;
        Ok(Some(ShowRecord {
            summary,
            media,
            updated_at,
        }))
    }

    /// Last unix timestamp when auto-drop ran, if ever.
    pub fn auto_drop_last_run(&self) -> Result<Option<i64>> {
        let raw: Option<String> = self
            .conn
            .query_row(
                "SELECT value FROM settings WHERE key = 'auto_drop_last_run'",
                [],
                |r| r.get(0),
            )
            .optional()?;
        Ok(raw.and_then(|v| v.parse::<i64>().ok()))
    }

    pub fn set_auto_drop_last_run(&self, at: i64) -> Result<()> {
        self.conn.execute(
            "INSERT INTO settings (key, value) VALUES ('auto_drop_last_run', ?1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            [at.to_string()],
        )?;
        Ok(())
    }

    /// Most recent local watch timestamp per AniList id, derived from the
    /// `progress` table joined with `shows`.
    pub fn local_last_watched_by_anilist_id(&self) -> Result<HashMap<i64, i64>> {
        let mut stmt = self.conn.prepare(
            "SELECT s.anilist_id, MAX(p.updated_at)
             FROM progress p
             JOIN shows s ON s.id = p.show_id
             WHERE s.anilist_id IS NOT NULL AND p.updated_at > 0
             GROUP BY s.anilist_id",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))?;
        let mut out = HashMap::new();
        for row in rows {
            let (id, ts) = row?;
            out.insert(id, ts);
        }
        Ok(out)
    }

    /// Airing status known from cached AniList metadata in `shows`, keyed by
    /// AniList id (newest show row wins if multiple AllAnime entries map to one
    /// AniList id).
    pub fn show_airing_status_by_anilist_id(&self) -> Result<HashMap<i64, AiringStatus>> {
        let mut stmt = self.conn.prepare(
            "SELECT anilist_id, status FROM shows
             WHERE anilist_id IS NOT NULL AND status IS NOT NULL
             ORDER BY updated_at DESC, rowid DESC",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
        let mut out = HashMap::new();
        for row in rows {
            let (id, status) = row?;
            if let Some(parsed) = AiringStatus::from_anilist(&status) {
                out.entry(id).or_insert(parsed);
            }
        }
        Ok(out)
    }

    fn cache_put_at(&self, key: &str, json: &str, fetched_at: i64) -> Result<()> {
        let mut stmt = self.conn.prepare_cached(
            "INSERT INTO api_cache (key, json, fetched_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(key) DO UPDATE SET
                 json = excluded.json, fetched_at = excluded.fetched_at",
        )?;
        stmt.execute(params![key, json, fetched_at])?;
        Ok(())
    }
}

/// Locks the shared database, carrying on after a panic elsewhere left the
/// lock poisoned (every write is a single statement or transaction).
pub fn lock(db: &Mutex<Db>) -> MutexGuard<'_, Db> {
    db.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Current time in unix seconds.
pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

/// Cheap read-only lookup of the display preferences (`theme`, `accent` and
/// `title_language`) before the window opens, so the first frame uses the
/// user's palette instead of flashing the default theme. Falls back to
/// `Settings::default()` on any error or when the database does not exist yet.
pub fn read_display_prefs(path: &Path) -> Settings {
    read_display_prefs_inner(path).unwrap_or_default()
}

fn read_display_prefs_inner(path: &Path) -> Result<Settings> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(Duration::from_millis(50))?;
    let mut settings = Settings::default();
    let mut stmt = conn.prepare(
        "SELECT key, value FROM settings WHERE key IN ('theme', 'accent', 'title_language')",
    )?;
    let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
    for row in rows {
        let (key, value) = row?;
        apply_setting(&mut settings, &key, value);
    }
    Ok(settings)
}

fn progress_from_row(r: &Row<'_>) -> rusqlite::Result<Progress> {
    Ok(Progress {
        show_id: r.get(0)?,
        mode: r.get(1)?,
        ep: r.get(2)?,
        position: r.get(3)?,
        duration: r.get(4)?,
        updated_at: r.get(5)?,
    })
}

fn manga_progress_from_row(r: &Row<'_>) -> rusqlite::Result<MangaProgress> {
    Ok(MangaProgress {
        manga_id: r.get(0)?,
        chapter_id: r.get(1)?,
        chapter: r.get(2)?,
        page: r.get(3)?,
        title: r.get(4)?,
        cover_url: r.get(5)?,
        updated_at: r.get(6)?,
    })
}

fn insert_list_entry(conn: &Connection, e: &RemoteEntry) -> Result<()> {
    conn.execute(
        &format!(
            "INSERT INTO list_entries ({ENTRY_COLUMNS})
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
             ON CONFLICT(service, remote_id) DO UPDATE SET
                 anilist_id = excluded.anilist_id, mal_id = excluded.mal_id,
                 status = excluded.status, progress = excluded.progress,
                 score = excluded.score, episodes = excluded.episodes,
                 title = excluded.title, cover_url = excluded.cover_url,
                 updated_at = excluded.updated_at,
                 airing_status = excluded.airing_status"
        ),
        params![
            e.service,
            e.remote_id,
            e.anilist_id,
            e.mal_id,
            e.status,
            e.progress,
            e.score.map(f64::from),
            e.episodes,
            e.title,
            e.cover_url,
            e.updated_at,
            e.airing_status,
        ],
    )?;
    Ok(())
}

fn entry_from_row(r: &Row<'_>) -> rusqlite::Result<RemoteEntry> {
    Ok(RemoteEntry {
        service: r.get(0)?,
        remote_id: r.get(1)?,
        anilist_id: r.get(2)?,
        mal_id: r.get(3)?,
        status: r.get(4)?,
        progress: r.get(5)?,
        score: r.get::<_, Option<f64>>(6)?.map(|s| s as f32),
        episodes: r.get(7)?,
        title: r.get(8)?,
        cover_url: r.get(9)?,
        updated_at: r.get(10)?,
        airing_status: r.get(11)?,
    })
}

fn parse_text<T: FromStr<Err = anyhow::Error>>(value: ValueRef<'_>) -> FromSqlResult<T> {
    value
        .as_str()?
        .parse()
        .map_err(|e: anyhow::Error| FromSqlError::Other(e.into()))
}

impl ToSql for Mode {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        Ok(self.as_str().into())
    }
}

impl FromSql for Mode {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        parse_text(value)
    }
}

impl ToSql for DlStatus {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        Ok(self.as_str().into())
    }
}

impl FromSql for DlStatus {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        parse_text(value)
    }
}

impl ToSql for Service {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        Ok(self.as_str().into())
    }
}

impl FromSql for Service {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        parse_text(value)
    }
}

impl ToSql for ListStatus {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        Ok(self.as_str().into())
    }
}

impl FromSql for ListStatus {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        parse_text(value)
    }
}

impl ToSql for AiringStatus {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        Ok(self.as_str().into())
    }
}

impl FromSql for AiringStatus {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        parse_text(value)
    }
}

/// Every setting as its stored (key, text). `apply_setting` reads them back.
fn setting_entries(s: &Settings) -> Result<Vec<(&'static str, String)>> {
    let flag = |on: bool| on.to_string();
    let download_dir = s
        .download_dir
        .to_str()
        .context("download directory is not valid UTF-8")?;
    let auto_drop = match s.auto_drop_after_days {
        Some(days) => days.to_string(),
        None => "off".to_string(),
    };
    Ok(vec![
        ("mode", s.mode.as_str().to_string()),
        ("quality", s.quality.clone()),
        ("download_dir", download_dir.to_string()),
        ("autoplay_next", flag(s.autoplay_next)),
        ("auto_update", flag(s.auto_update)),
        ("theme", s.theme.as_str().to_string()),
        ("accent", s.accent.as_str().to_string()),
        ("title_language", s.title_language.as_str().to_string()),
        ("start_page", s.start_page.as_str().to_string()),
        ("clock", s.clock.as_str().to_string()),
        ("poster_details", flag(s.poster_details)),
        ("browse_preset", s.browse_preset.as_str().to_string()),
        ("show_spoiler_tags", flag(s.show_spoiler_tags)),
        ("auto_skip_intro", flag(s.auto_skip_intro)),
        ("up_next_secs", s.up_next_secs.to_string()),
        ("seek_secs", s.seek_secs.to_string()),
        ("keep_awake", flag(s.keep_awake)),
        ("manga_language", s.manga_language.clone()),
        ("manga_data_saver", flag(s.manga_data_saver)),
        (
            "manga_reader_mode",
            s.manga_reader_mode.as_str().to_string(),
        ),
        (
            "manga_reading_direction",
            s.manga_reading_direction.as_str().to_string(),
        ),
        ("manga_image_fit", s.manga_image_fit.as_str().to_string()),
        ("manga_strip_gap", flag(s.manga_strip_gap)),
        ("manga_latest_two_cols", flag(s.manga_latest_two_cols)),
        ("auto_drop_after_days", auto_drop),
    ])
}

/// Sets the field stored under `key`, leaving it alone if `value` doesn't
/// parse (or isn't one of the offered choices) and ignoring unknown keys.
fn apply_setting(s: &mut Settings, key: &str, value: String) {
    fn set<T: std::str::FromStr>(field: &mut T, value: &str) {
        if let Ok(v) = value.parse() {
            *field = v;
        }
    }
    fn set_choice(field: &mut u32, value: &str, choices: &[u32]) {
        if let Ok(v) = value.parse()
            && choices.contains(&v)
        {
            *field = v;
        }
    }
    match key {
        "mode" => set(&mut s.mode, &value),
        "quality" if !value.is_empty() => s.quality = value,
        "download_dir" if !value.is_empty() => s.download_dir = PathBuf::from(value),
        "autoplay_next" => set(&mut s.autoplay_next, &value),
        "auto_update" => set(&mut s.auto_update, &value),
        "theme" => set(&mut s.theme, &value),
        "accent" => set(&mut s.accent, &value),
        "title_language" => set(&mut s.title_language, &value),
        "start_page" => set(&mut s.start_page, &value),
        "clock" => set(&mut s.clock, &value),
        "poster_details" => set(&mut s.poster_details, &value),
        "browse_preset" => set(&mut s.browse_preset, &value),
        "show_spoiler_tags" => set(&mut s.show_spoiler_tags, &value),
        "auto_skip_intro" => set(&mut s.auto_skip_intro, &value),
        "up_next_secs" => set_choice(&mut s.up_next_secs, &value, &UP_NEXT_CHOICES),
        "seek_secs" => set_choice(&mut s.seek_secs, &value, &SEEK_CHOICES),
        "keep_awake" => set(&mut s.keep_awake, &value),
        "manga_language" if !value.is_empty() => s.manga_language = value,
        "manga_data_saver" => set(&mut s.manga_data_saver, &value),
        "manga_reader_mode" => set(&mut s.manga_reader_mode, &value),
        "manga_reading_direction" => set(&mut s.manga_reading_direction, &value),
        "manga_image_fit" => set(&mut s.manga_image_fit, &value),
        "manga_strip_gap" => set(&mut s.manga_strip_gap, &value),
        "manga_latest_two_cols" => set(&mut s.manga_latest_two_cols, &value),
        "auto_drop_after_days" => {
            if value == "off" {
                s.auto_drop_after_days = None;
            } else if let Ok(days) = value.parse::<u32>()
                && AUTO_DROP_CHOICES.contains(&Some(days))
            {
                s.auto_drop_after_days = Some(days);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::model::{AniListMedia, DlStatus, ShowSummary};

    fn db() -> Db {
        Db::open_in_memory().unwrap()
    }

    fn progress(show_id: &str, ep: &str, position: f64, updated_at: i64) -> Progress {
        Progress {
            show_id: show_id.into(),
            mode: Mode::Sub,
            ep: ep.into(),
            position,
            duration: 1440.0,
            updated_at,
        }
    }

    #[test]
    fn migrate_sets_latest_user_version() {
        let db = db();
        let version: i64 = db
            .conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, 6);
        for table in [
            "shows",
            "progress",
            "my_list",
            "downloads",
            "settings",
            "api_cache",
            "provider_titles",
            "list_accounts",
            "list_entries",
            "list_id_map",
            "list_pending",
            "list_rating_prompts",
            "manga_progress",
        ] {
            let n: i64 = db
                .conn
                .query_row(
                    "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
                    [table],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(n, 1, "missing table {table}");
        }
        for index in [
            "shows_anilist_id",
            "progress_show_updated",
            "my_list_added_at",
            "downloads_created_at",
        ] {
            let n: i64 = db
                .conn
                .query_row(
                    "SELECT count(*) FROM sqlite_master WHERE type = 'index' AND name = ?1",
                    [index],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(n, 1, "missing index {index}");
        }
    }

    #[test]
    fn migrate_v1_to_v2_keeps_data() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(SCHEMA_V1).unwrap();
        conn.pragma_update(None, "user_version", 1).unwrap();
        conn.execute(
            "INSERT INTO my_list (show_id, added_at) VALUES ('a', 1)",
            [],
        )
        .unwrap();
        let db = Db::init(conn).unwrap();
        let version: i64 = db
            .conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, 6);
        assert_eq!(db.my_list().unwrap(), ["a"]);
        db.set_provider_title("a", "Frieren").unwrap();
        assert_eq!(
            db.get_provider_title("a").unwrap().as_deref(),
            Some("Frieren")
        );
    }

    #[test]
    fn migrate_v2_to_v3_keeps_data() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(SCHEMA_V1).unwrap();
        conn.execute_batch(SCHEMA_V2).unwrap();
        conn.pragma_update(None, "user_version", 2).unwrap();
        conn.execute(
            "INSERT INTO my_list (show_id, added_at) VALUES ('a', 1)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO provider_titles (show_id, title) VALUES ('a', 'Frieren')",
            [],
        )
        .unwrap();
        let db = Db::init(conn).unwrap();
        let version: i64 = db
            .conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, 6);
        assert_eq!(db.my_list().unwrap(), ["a"]);
        assert_eq!(
            db.get_provider_title("a").unwrap().as_deref(),
            Some("Frieren")
        );
        assert!(db.list_accounts().unwrap().is_empty());
        db.set_list_client_id(Service::Mal, "abc").unwrap();
        assert_eq!(db.list_account(Service::Mal).unwrap().client_id, "abc");
        // Opening again doesn't re-run the migration.
        let conn = db.conn;
        let db = Db::init(conn).unwrap();
        assert_eq!(db.list_account(Service::Mal).unwrap().client_id, "abc");
    }

    #[test]
    fn migrate_v3_to_v4_creates_indexes_and_keeps_data() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(SCHEMA_V1).unwrap();
        conn.execute_batch(SCHEMA_V2).unwrap();
        conn.execute_batch(SCHEMA_V3).unwrap();
        conn.pragma_update(None, "user_version", 3).unwrap();
        conn.execute(
            "INSERT INTO my_list (show_id, added_at) VALUES ('a', 1)",
            [],
        )
        .unwrap();
        let db = Db::init(conn).unwrap();
        let version: i64 = db
            .conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, 6);
        assert_eq!(db.my_list().unwrap(), ["a"]);
    }

    #[test]
    fn my_list_shows_joins_in_order() {
        let db = db();
        let rec = |id: &str| ShowRecord {
            summary: ShowSummary {
                id: id.into(),
                title: format!("Show {id}"),
                ..Default::default()
            },
            media: None,
            updated_at: 1,
        };
        db.upsert_show(&rec("a")).unwrap();
        db.upsert_show(&rec("c")).unwrap();
        db.my_list_add("a").unwrap();
        db.my_list_add("missing").unwrap();
        db.my_list_add("c").unwrap();
        let ids: Vec<String> = db
            .my_list_shows()
            .unwrap()
            .into_iter()
            .map(|r| r.summary.id)
            .collect();
        assert_eq!(ids, vec!["c", "a"]);
    }

    fn remote(service: Service, remote_id: i64, anilist_id: Option<i64>) -> RemoteEntry {
        RemoteEntry {
            service,
            remote_id,
            anilist_id,
            mal_id: (service == Service::Mal).then_some(remote_id),
            status: ListStatus::Watching,
            progress: 3,
            score: Some(7.5),
            episodes: Some(12),
            title: "Frieren".into(),
            cover_url: "https://img/c.jpg".into(),
            updated_at: 100,
            airing_status: Some(AiringStatus::Finished),
        }
    }

    #[test]
    fn list_accounts_lifecycle() {
        let db = db();
        assert_eq!(
            db.list_account(Service::AniList).unwrap(),
            Account::empty(Service::AniList)
        );
        db.set_list_client_id(Service::AniList, "123").unwrap();
        db.set_list_connected(Service::AniList, "123", 42, "kev", 1000)
            .unwrap();
        db.set_list_synced(Service::AniList, 2000).unwrap();
        let a = db.list_account(Service::AniList).unwrap();
        assert!(a.connected());
        assert_eq!(
            (a.user_name.as_deref(), a.last_sync, a.client_id.as_str()),
            (Some("kev"), Some(2000), "123")
        );
        assert_eq!(db.list_user_id(Service::AniList).unwrap(), Some(42));
        assert_eq!(db.list_user_id(Service::Mal).unwrap(), None);

        db.upsert_list_entry(&remote(Service::AniList, 7, Some(7)))
            .unwrap();
        db.queue_list_push(&PendingPush {
            service: Service::AniList,
            anilist_id: 7,
            status: ListStatus::Watching,
            progress: 4,
            score: None,
        })
        .unwrap();

        // Signed out by the server: the list stays, the error shows.
        db.set_list_disconnected(Service::AniList, Some("expired"))
            .unwrap();
        let a = db.list_account(Service::AniList).unwrap();
        assert!(!a.connected());
        assert_eq!(a.last_error.as_deref(), Some("expired"));
        assert_eq!(db.list_entries().unwrap().len(), 1);

        // Disconnected by the user: everything but the client ID goes.
        db.forget_list_account(Service::AniList).unwrap();
        let a = db.list_account(Service::AniList).unwrap();
        assert_eq!(
            a,
            Account {
                client_id: "123".into(),
                ..Account::empty(Service::AniList)
            }
        );
        assert!(db.list_entries().unwrap().is_empty());
        assert!(db.pending_list_pushes(Service::AniList).unwrap().is_empty());
    }

    #[test]
    fn list_entries_replace_and_lookup() {
        let db = db();
        let mal = remote(Service::Mal, 52991, Some(154587));
        let anilist = remote(Service::AniList, 154587, Some(154587));
        let unmapped = remote(Service::Mal, 99, None);
        db.replace_list_entries(
            Service::Mal,
            &[mal.clone(), unmapped.clone(), anilist.clone()],
        )
        .unwrap();
        // Only the service's own entries are stored by a replace.
        assert_eq!(db.list_entries().unwrap().len(), 2);
        db.replace_list_entries(Service::AniList, std::slice::from_ref(&anilist))
            .unwrap();
        assert_eq!(
            db.list_entries_for(154587).unwrap(),
            [anilist.clone(), mal.clone()]
        );
        assert_eq!(
            db.list_entry(Service::Mal, 154587).unwrap(),
            Some(mal.clone())
        );
        assert_eq!(db.list_entry(Service::Mal, 1).unwrap(), None);

        // A fresh import drops entries no longer on the list.
        db.replace_list_entries(Service::Mal, std::slice::from_ref(&mal))
            .unwrap();
        assert_eq!(db.list_entries().unwrap().len(), 2);

        let pushed = RemoteEntry {
            progress: 12,
            status: ListStatus::Completed,
            score: None,
            updated_at: 500,
            ..mal
        };
        db.upsert_list_entry(&pushed).unwrap();
        assert_eq!(db.list_entry(Service::Mal, 154587).unwrap(), Some(pushed));
    }

    #[test]
    fn id_map_and_mal_lookup() {
        let db = db();
        db.put_id_mapping(52991, Some(154587)).unwrap();
        db.put_id_mapping(1, None).unwrap();
        let cached = db.cached_anilist_ids(&[52991, 1, 2]).unwrap();
        assert_eq!(cached.get(&52991), Some(&Some(154587)));
        assert_eq!(cached.get(&1), Some(&None));
        assert_eq!(cached.get(&2), None);
        assert_eq!(db.mal_id_for(154587).unwrap(), Some(52991));
        assert_eq!(db.mal_id_for(5).unwrap(), None);
        // A list entry's MAL id counts too.
        db.upsert_list_entry(&RemoteEntry {
            mal_id: Some(777),
            ..remote(Service::AniList, 5, Some(5))
        })
        .unwrap();
        assert_eq!(db.mal_id_for(5).unwrap(), Some(777));
    }

    #[test]
    fn pending_pushes_coalesce_per_show() {
        let db = db();
        let push = |progress, score| PendingPush {
            service: Service::Mal,
            anilist_id: 7,
            status: ListStatus::Watching,
            progress,
            score,
        };
        db.queue_list_push(&push(3, Some(8.0))).unwrap();
        db.queue_list_push(&push(4, None)).unwrap();
        db.queue_list_push(&PendingPush {
            anilist_id: 9,
            ..push(1, None)
        })
        .unwrap();
        let pending = db.pending_list_pushes(Service::Mal).unwrap();
        assert_eq!(pending.len(), 2);
        // The newer progress, keeping the queued score.
        assert_eq!(pending[0], push(4, Some(8.0)));
        assert!(db.pending_list_pushes(Service::AniList).unwrap().is_empty());
        db.list_push_failed(Service::Mal, 7, "offline").unwrap();
        db.delete_list_push(Service::Mal, 7).unwrap();
        let pending = db.pending_list_pushes(Service::Mal).unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].anilist_id, 9);
    }

    #[test]
    fn rating_prompts_and_show_by_anilist_id() {
        let db = db();
        assert!(!db.rating_prompt(7).unwrap());
        db.add_rating_prompt(7).unwrap();
        db.add_rating_prompt(7).unwrap();
        assert!(db.rating_prompt(7).unwrap());
        db.clear_rating_prompt(7).unwrap();
        assert!(!db.rating_prompt(7).unwrap());

        assert_eq!(db.show_by_anilist_id(154587).unwrap(), None);
        let record = |id: &str, updated_at| ShowRecord {
            summary: ShowSummary {
                id: id.into(),
                title: "Frieren".into(),
                anilist_id: Some(154587),
                ..Default::default()
            },
            media: None,
            updated_at,
        };
        db.upsert_show(&record("old", 1)).unwrap();
        db.upsert_show(&record("new", 2)).unwrap();
        assert_eq!(
            db.show_by_anilist_id(154587).unwrap().map(|r| r.summary.id),
            Some("new".into())
        );
    }

    #[test]
    fn clear_provider_title_forgets_one_show() {
        let db = db();
        db.set_provider_title("a", "Wrong Show").unwrap();
        db.set_provider_title("b", "Other").unwrap();
        db.clear_provider_title("a").unwrap();
        assert_eq!(db.get_provider_title("a").unwrap(), None);
        assert_eq!(
            db.get_provider_title("b").unwrap().as_deref(),
            Some("Other")
        );
        // Clearing again, or a show without one, is fine.
        db.clear_provider_title("a").unwrap();
        db.clear_provider_title("missing").unwrap();
        db.set_provider_title("a", "Right Show").unwrap();
        assert_eq!(
            db.get_provider_title("a").unwrap().as_deref(),
            Some("Right Show")
        );
    }

    #[test]
    fn provider_title_roundtrip() {
        let db = db();
        assert_eq!(db.get_provider_title("ReHMC7TQnch3C6z8j").unwrap(), None);
        db.set_provider_title("ReHMC7TQnch3C6z8j", "Frieren: Beyond Journey's End")
            .unwrap();
        db.set_provider_title("other", "Other").unwrap();
        db.set_provider_title(
            "ReHMC7TQnch3C6z8j",
            "Frieren: Beyond Journey's End Season 2",
        )
        .unwrap();
        assert_eq!(
            db.get_provider_title("ReHMC7TQnch3C6z8j")
                .unwrap()
                .as_deref(),
            Some("Frieren: Beyond Journey's End Season 2")
        );
        assert_eq!(
            db.get_provider_title("other").unwrap().as_deref(),
            Some("Other")
        );
        assert_eq!(
            db.provider_titles().unwrap(),
            [
                (
                    "ReHMC7TQnch3C6z8j".to_string(),
                    "Frieren: Beyond Journey's End Season 2".to_string()
                ),
                ("other".to_string(), "Other".to_string()),
            ]
        );
    }

    #[test]
    fn open_file_creates_parent_and_reopens() {
        let dir = std::env::temp_dir().join(format!("ani-gui-db-test-{}", std::process::id()));
        let path = dir.join("nested").join("ani-gui.db");
        {
            let db = Db::open(&path).unwrap();
            db.my_list_add("a").unwrap();
            let mode: String = db
                .conn
                .query_row("PRAGMA journal_mode", [], |r| r.get(0))
                .unwrap();
            assert_eq!(mode, "wal");
        }
        let db = Db::open(&path).unwrap();
        assert_eq!(db.my_list().unwrap(), vec!["a".to_string()]);
        drop(db);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn show_roundtrip() {
        let db = db();
        let record = ShowRecord {
            summary: ShowSummary {
                id: "ReooPAxPMsHM4KPMY".into(),
                title: "Sousou no Frieren".into(),
                english_title: Some("Frieren: Beyond Journey's End".into()),
                cover_url: "https://example.com/cover.jpg".into(),
                anilist_id: Some(154587),
                sub_count: 28,
                dub_count: 28,
            },
            media: Some(AniListMedia {
                id: 154587,
                title_romaji: "Sousou no Frieren".into(),
                title_english: Some("Frieren: Beyond Journey's End".into()),
                cover_url: "https://example.com/xl.jpg".into(),
                banner_url: Some("https://example.com/banner.jpg".into()),
                synopsis: Some("An elf mage outlives her party.".into()),
                genres: vec!["Adventure".into(), "Fantasy".into()],
                score: Some(91),
                year: Some(2023),
                format: Some("TV".into()),
                status: Some("FINISHED".into()),
                episodes: Some(28),
                next_airing: Some((5, 1_700_000_000)),
                episode_thumbs: vec![("Episode 1".into(), "https://example.com/e1.jpg".into())],
                ..Default::default()
            }),
            updated_at: 1_700_000_000,
        };
        assert_eq!(db.get_show("ReooPAxPMsHM4KPMY").unwrap(), None);
        db.upsert_show(&record).unwrap();
        assert_eq!(
            db.get_show("ReooPAxPMsHM4KPMY").unwrap(),
            Some(record.clone())
        );

        let updated = ShowRecord {
            summary: ShowSummary {
                dub_count: 12,
                english_title: None,
                ..record.summary.clone()
            },
            media: None,
            updated_at: 1_700_000_100,
        };
        db.upsert_show(&updated).unwrap();
        assert_eq!(
            db.get_show("ReooPAxPMsHM4KPMY").unwrap(),
            Some(ShowRecord {
                media: record.media,
                ..updated
            })
        );
    }

    #[test]
    fn upsert_show_without_media_keeps_existing_media() {
        let db = db();
        let media = AniListMedia {
            id: 154587,
            title_romaji: "Sousou no Frieren".into(),
            banner_url: Some("https://example.com/banner.jpg".into()),
            synopsis: Some("An elf mage outlives her party.".into()),
            genres: vec!["Fantasy".into()],
            score: Some(91),
            year: Some(2023),
            format: Some("TV".into()),
            status: Some("FINISHED".into()),
            ..Default::default()
        };
        let summary = ShowSummary {
            id: "s1".into(),
            title: "Sousou no Frieren".into(),
            sub_count: 28,
            ..Default::default()
        };
        db.upsert_show(&ShowRecord {
            summary: summary.clone(),
            media: Some(media.clone()),
            updated_at: 1,
        })
        .unwrap();

        let refreshed = ShowSummary {
            dub_count: 12,
            ..summary.clone()
        };
        db.upsert_show(&ShowRecord {
            summary: refreshed.clone(),
            media: None,
            updated_at: 2,
        })
        .unwrap();
        assert_eq!(
            db.get_show("s1").unwrap(),
            Some(ShowRecord {
                summary: refreshed.clone(),
                media: Some(media.clone()),
                updated_at: 2,
            })
        );
        let columns = |db: &Db| {
            db.conn
                .query_row(
                    "SELECT banner_url, synopsis, genres_json, score, year, format, status
                     FROM shows WHERE id = 's1'",
                    [],
                    |r| {
                        Ok((
                            r.get::<_, Option<String>>(0)?,
                            r.get::<_, Option<String>>(1)?,
                            r.get::<_, Option<String>>(2)?,
                            r.get::<_, Option<u8>>(3)?,
                            r.get::<_, Option<u16>>(4)?,
                            r.get::<_, Option<String>>(5)?,
                            r.get::<_, Option<String>>(6)?,
                        ))
                    },
                )
                .unwrap()
        };
        assert_eq!(
            columns(&db),
            (
                media.banner_url.clone(),
                media.synopsis.clone(),
                Some(r#"["Fantasy"]"#.to_string()),
                Some(91),
                Some(2023),
                Some("TV".to_string()),
                Some("FINISHED".to_string()),
            )
        );

        // New media replaces the old columns wholesale, including cleared fields.
        let sparse = AniListMedia {
            id: 154587,
            title_romaji: "Sousou no Frieren".into(),
            ..Default::default()
        };
        db.upsert_show(&ShowRecord {
            summary: refreshed,
            media: Some(sparse.clone()),
            updated_at: 3,
        })
        .unwrap();
        assert_eq!(db.get_show("s1").unwrap().unwrap().media, Some(sparse));
        assert_eq!(
            columns(&db),
            (None, None, Some("[]".to_string()), None, None, None, None)
        );
    }

    #[test]
    fn progress_upsert_replaces_same_key() {
        let db = db();
        db.save_progress(&progress("s1", "1", 100.0, 10)).unwrap();
        db.save_progress(&progress("s1", "1", 200.0, 20)).unwrap();
        db.save_progress(&progress("s1", "2", 50.0, 30)).unwrap();
        db.save_progress(&Progress {
            mode: Mode::Dub,
            ..progress("s1", "1", 5.0, 40)
        })
        .unwrap();

        let sub = db.progress_for_show("s1", Mode::Sub).unwrap();
        assert_eq!(
            sub,
            vec![
                progress("s1", "1", 200.0, 20),
                progress("s1", "2", 50.0, 30)
            ]
        );
        assert_eq!(db.progress_for_show("s1", Mode::Dub).unwrap().len(), 1);
        assert!(db.progress_for_show("other", Mode::Sub).unwrap().is_empty());
    }

    #[test]
    fn recent_progress_latest_per_show() {
        let db = db();
        db.save_progress(&progress("a", "1", 10.0, 100)).unwrap();
        db.save_progress(&progress("b", "3", 30.0, 200)).unwrap();
        db.save_progress(&progress("a", "2", 20.0, 300)).unwrap();

        let recent = db.recent_progress(10).unwrap();
        assert_eq!(
            recent,
            vec![progress("a", "2", 20.0, 300), progress("b", "3", 30.0, 200)]
        );
        assert_eq!(
            db.recent_progress(1).unwrap(),
            vec![progress("a", "2", 20.0, 300)]
        );
    }

    #[test]
    fn recent_progress_tie_break_is_deterministic() {
        let db = db();
        db.save_progress(&progress("a", "1", 10.0, 100)).unwrap();
        db.save_progress(&progress("a", "2", 20.0, 100)).unwrap();
        db.save_progress(&progress("b", "1", 30.0, 100)).unwrap();
        db.save_progress(&progress("c", "1", 40.0, 50)).unwrap();

        let expected = vec![
            progress("b", "1", 30.0, 100),
            progress("a", "2", 20.0, 100),
            progress("c", "1", 40.0, 50),
        ];
        assert_eq!(db.recent_progress(10).unwrap(), expected);
        assert_eq!(db.recent_progress(2).unwrap(), expected[..2]);
    }

    #[test]
    fn my_list_add_remove_order() {
        let db = db();
        assert!(db.my_list().unwrap().is_empty());
        db.my_list_add("a").unwrap();
        db.my_list_add("b").unwrap();
        db.my_list_add("c").unwrap();
        db.my_list_add("a").unwrap();
        assert_eq!(db.my_list().unwrap(), vec!["c", "b", "a"]);
        assert!(db.my_list_contains("b").unwrap());

        db.my_list_remove("b").unwrap();
        assert!(!db.my_list_contains("b").unwrap());
        assert_eq!(db.my_list().unwrap(), vec!["c", "a"]);
        db.my_list_remove("missing").unwrap();
    }

    #[test]
    fn settings_defaults_then_roundtrip() {
        let db = db();
        let defaults = db.load_settings().unwrap();
        assert_eq!(defaults.mode, Mode::Sub);
        assert_eq!(defaults.quality, "best");
        assert!(defaults.autoplay_next);
        assert!(defaults.auto_update);
        assert_eq!(defaults.auto_drop_after_days, Some(60));
        assert_eq!(defaults.download_dir, crate::paths::default_download_dir());

        let custom = Settings {
            mode: Mode::Dub,
            quality: "720".into(),
            download_dir: PathBuf::from("/tmp/anime"),
            autoplay_next: false,
            auto_update: false,
            theme: crate::model::Theme::Daylight,
            accent: crate::model::Accent::Violet,
            title_language: crate::model::TitleLanguage::Romaji,
            start_page: crate::model::StartPage::Calendar,
            clock: crate::model::ClockFormat::H12,
            poster_details: false,
            browse_preset: crate::model::BrowsePreset::TopRated,
            show_spoiler_tags: true,
            auto_skip_intro: true,
            up_next_secs: 10,
            seek_secs: 30,
            keep_awake: false,
            manga_language: "ja".into(),
            manga_data_saver: true,
            manga_reader_mode: crate::model::ReaderMode::Scroll,
            manga_reading_direction: crate::model::ReadingDirection::Rtl,
            manga_image_fit: crate::model::ImageFit::Width,
            manga_strip_gap: false,
            manga_latest_two_cols: false,
            auto_drop_after_days: Some(90),
        };
        db.save_settings(&custom).unwrap();
        assert_eq!(db.load_settings().unwrap(), custom);

        // Values that don't parse, or aren't offered, keep the old setting.
        for (key, value) in [
            ("theme", "neon"),
            ("seek_secs", "7"),
            ("keep_awake", "yes"),
            ("auto_drop_after_days", "45"),
        ] {
            db.conn
                .execute(
                    "UPDATE settings SET value = ?2 WHERE key = ?1",
                    params![key, value],
                )
                .unwrap();
        }
        let loaded = db.load_settings().unwrap();
        assert_eq!(loaded.theme, crate::model::Theme::Night);
        assert_eq!(loaded.seek_secs, 10);
        assert!(loaded.keep_awake);
        assert_eq!(loaded.auto_drop_after_days, Some(60));
    }

    #[test]
    fn migrate_v4_to_v5_keeps_data() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(SCHEMA_V1).unwrap();
        conn.execute_batch(SCHEMA_V2).unwrap();
        conn.execute_batch(SCHEMA_V3).unwrap();
        conn.execute_batch(SCHEMA_V4).unwrap();
        conn.pragma_update(None, "user_version", 4).unwrap();
        conn.execute(
            "INSERT INTO my_list (show_id, added_at) VALUES ('a', 1)",
            [],
        )
        .unwrap();
        let db = Db::init(conn).unwrap();
        let version: i64 = db
            .conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, 6);
        assert_eq!(db.my_list().unwrap(), ["a"]);
        assert_eq!(db.manga_progress("m1").unwrap(), None);
    }

    #[test]
    fn migrate_v5_to_v6_keeps_data() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(SCHEMA_V1).unwrap();
        conn.execute_batch(SCHEMA_V2).unwrap();
        conn.execute_batch(SCHEMA_V3).unwrap();
        conn.execute_batch(SCHEMA_V4).unwrap();
        conn.execute_batch(SCHEMA_V5).unwrap();
        conn.pragma_update(None, "user_version", 5).unwrap();
        conn.execute(
            "INSERT INTO list_entries
             (service, remote_id, anilist_id, mal_id, status, progress, score, episodes, title, cover_url, updated_at)
             VALUES ('anilist', 154587, 154587, 52991, 'watching', 5, 9.0, 28, 'Frieren', '', 1000)",
            [],
        )
        .unwrap();
        let db = Db::init(conn).unwrap();
        let version: i64 = db
            .conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, 6);
        let entry = db.list_entry(Service::AniList, 154587).unwrap().unwrap();
        assert_eq!(entry.status, ListStatus::Watching);
        assert_eq!(entry.progress, 5);
        assert_eq!(entry.airing_status, None);
    }

    #[test]
    fn auto_drop_settings_and_last_run_roundtrip() {
        let db = db();
        assert_eq!(db.load_settings().unwrap().auto_drop_after_days, Some(60));
        assert_eq!(db.auto_drop_last_run().unwrap(), None);

        db.save_settings(&Settings {
            auto_drop_after_days: None,
            ..Settings::default()
        })
        .unwrap();
        assert_eq!(db.load_settings().unwrap().auto_drop_after_days, None);

        db.set_auto_drop_last_run(1_700_000_000).unwrap();
        assert_eq!(db.auto_drop_last_run().unwrap(), Some(1_700_000_000));

        // Saving regular settings preserves auto_drop_last_run.
        db.save_settings(&Settings {
            auto_drop_after_days: Some(30),
            ..Settings::default()
        })
        .unwrap();
        assert_eq!(db.load_settings().unwrap().auto_drop_after_days, Some(30));
        assert_eq!(db.auto_drop_last_run().unwrap(), Some(1_700_000_000));
    }

    #[test]
    fn local_last_watched_and_show_airing_status_maps() {
        let db = db();
        db.upsert_show(&ShowRecord {
            summary: ShowSummary {
                id: "s1".into(),
                title: "Frieren".into(),
                anilist_id: Some(154587),
                ..Default::default()
            },
            media: Some(AniListMedia {
                id: 154587,
                status: Some("FINISHED".into()),
                ..Default::default()
            }),
            updated_at: 100,
        })
        .unwrap();
        db.upsert_show(&ShowRecord {
            summary: ShowSummary {
                id: "s2".into(),
                title: "Dandadan".into(),
                anilist_id: Some(171018),
                ..Default::default()
            },
            media: Some(AniListMedia {
                id: 171018,
                status: Some("RELEASING".into()),
                ..Default::default()
            }),
            updated_at: 200,
        })
        .unwrap();
        db.upsert_show(&ShowRecord {
            summary: ShowSummary {
                id: "s3".into(),
                title: "Unmapped".into(),
                anilist_id: None,
                ..Default::default()
            },
            media: None,
            updated_at: 300,
        })
        .unwrap();

        db.save_progress(&progress("s1", "1", 120.0, 500)).unwrap();
        db.save_progress(&progress("s1", "2", 300.0, 900)).unwrap();
        db.save_progress(&progress("s3", "1", 60.0, 1200)).unwrap();

        let watched = db.local_last_watched_by_anilist_id().unwrap();
        assert_eq!(watched.get(&154587), Some(&900));
        assert_eq!(watched.get(&171018), None);
        assert_eq!(watched.len(), 1);

        let airing = db.show_airing_status_by_anilist_id().unwrap();
        assert_eq!(airing.get(&154587), Some(&AiringStatus::Finished));
        assert_eq!(airing.get(&171018), Some(&AiringStatus::Airing));
        assert_eq!(airing.len(), 2);
    }

    #[test]
    fn manga_progress_roundtrip_and_recent_order() {
        let db = db();
        assert_eq!(db.manga_progress("m1").unwrap(), None);
        assert!(db.recent_manga(10).unwrap().is_empty());

        let first = MangaProgress {
            manga_id: "m1".into(),
            chapter_id: "ch1".into(),
            chapter: Some("1".into()),
            page: 4,
            title: "Frieren".into(),
            cover_url: Some("https://uploads.mangadex.org/covers/m1/c1.jpg.512.jpg".into()),
            updated_at: 100,
        };
        let second = MangaProgress {
            manga_id: "m2".into(),
            chapter_id: "ch10".into(),
            chapter: Some("10".into()),
            page: 0,
            title: "Dungeon Meshi".into(),
            cover_url: None,
            updated_at: 200,
        };
        db.save_manga_progress(&first).unwrap();
        db.save_manga_progress(&second).unwrap();
        assert_eq!(db.manga_progress("m1").unwrap(), Some(first.clone()));
        assert_eq!(db.recent_manga(10).unwrap(), vec![second.clone(), first]);

        // Updating m1 bumps it to the front.
        let updated = MangaProgress {
            manga_id: "m1".into(),
            chapter_id: "ch2".into(),
            chapter: Some("2".into()),
            page: 12,
            title: "Frieren".into(),
            cover_url: Some("https://uploads.mangadex.org/covers/m1/c1.jpg.512.jpg".into()),
            updated_at: 300,
        };
        db.save_manga_progress(&updated).unwrap();
        assert_eq!(db.manga_progress("m1").unwrap(), Some(updated.clone()));
        assert_eq!(db.recent_manga(10).unwrap(), vec![updated.clone(), second]);
        assert_eq!(db.recent_manga(1).unwrap(), vec![updated]);
    }

    #[test]
    fn settings_manga_keys_roundtrip() {
        let db = db();
        let defaults = db.load_settings().unwrap();
        assert_eq!(defaults.manga_language, "en");
        assert!(!defaults.manga_data_saver);
        assert_eq!(defaults.manga_reader_mode, crate::model::ReaderMode::Pages);
        assert_eq!(
            defaults.manga_reading_direction,
            crate::model::ReadingDirection::Ltr
        );
        assert_eq!(defaults.manga_image_fit, crate::model::ImageFit::Height);
        assert!(defaults.manga_strip_gap);
        assert!(defaults.manga_latest_two_cols);

        let custom = Settings {
            manga_language: "es-la".into(),
            manga_data_saver: true,
            manga_reader_mode: crate::model::ReaderMode::Scroll,
            manga_reading_direction: crate::model::ReadingDirection::Rtl,
            manga_image_fit: crate::model::ImageFit::Width,
            manga_strip_gap: false,
            manga_latest_two_cols: false,
            ..Settings::default()
        };
        db.save_settings(&custom).unwrap();
        let loaded = db.load_settings().unwrap();
        assert_eq!(loaded.manga_language, "es-la");
        assert!(loaded.manga_data_saver);
        assert_eq!(loaded.manga_reader_mode, crate::model::ReaderMode::Scroll);
        assert!(!loaded.manga_latest_two_cols);
        assert_eq!(
            loaded.manga_reading_direction,
            crate::model::ReadingDirection::Rtl
        );
        assert_eq!(loaded.manga_image_fit, crate::model::ImageFit::Width);
        assert!(!loaded.manga_strip_gap);

        // Invalid values fall back to defaults.
        for key in [
            "manga_reader_mode",
            "manga_reading_direction",
            "manga_image_fit",
            "manga_strip_gap",
        ] {
            db.conn
                .execute(
                    "UPDATE settings SET value = 'invalid' WHERE key = ?1",
                    [key],
                )
                .unwrap();
        }
        let fallback = db.load_settings().unwrap();
        assert_eq!(fallback.manga_reader_mode, crate::model::ReaderMode::Pages);
        assert_eq!(
            fallback.manga_reading_direction,
            crate::model::ReadingDirection::Ltr
        );
        assert_eq!(fallback.manga_image_fit, crate::model::ImageFit::Height);
        assert!(fallback.manga_strip_gap);
    }

    #[test]
    fn read_display_prefs_reads_saved_and_defaults_on_missing() {
        let dir =
            std::env::temp_dir().join(format!("ani-gui-display-prefs-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("ani-gui.db");

        // Missing file falls back to defaults without creating anything.
        assert_eq!(read_display_prefs(&path), Settings::default());
        assert!(!path.exists());

        let custom = Settings {
            mode: Mode::Dub,
            theme: crate::model::Theme::Daylight,
            accent: crate::model::Accent::Cyan,
            title_language: crate::model::TitleLanguage::Romaji,
            ..Settings::default()
        };
        let expected = Settings {
            theme: custom.theme,
            accent: custom.accent,
            title_language: custom.title_language,
            ..Settings::default()
        };

        {
            let db = Db::open(&path).unwrap();
            db.save_settings(&custom).unwrap();
            // Readable even while the WAL writer is still open.
            assert_eq!(read_display_prefs(&path), expected);
        }

        // Readable after the DB is closed, and only display prefs are loaded.
        assert_eq!(read_display_prefs(&path), expected);

        // Corrupt / non-SQLite file falls back to defaults.
        let corrupt = dir.join("corrupt.db");
        std::fs::write(&corrupt, b"not a sqlite database").unwrap();
        assert_eq!(read_display_prefs(&corrupt), Settings::default());

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn cache_get_respects_age() {
        let db = db();
        assert_eq!(db.cache_get("k", 50).unwrap(), None);
        assert_eq!(db.cache_get_stale("k").unwrap(), None);

        db.cache_put_at("k", r#"{"old":true}"#, now() - 100)
            .unwrap();
        assert_eq!(db.cache_get("k", 50).unwrap(), None);
        assert_eq!(
            db.cache_get_stale("k").unwrap().as_deref(),
            Some(r#"{"old":true}"#)
        );

        db.cache_put("k", r#"{"new":true}"#).unwrap();
        assert_eq!(
            db.cache_get("k", 50).unwrap().as_deref(),
            Some(r#"{"new":true}"#)
        );
    }

    #[test]
    fn download_roundtrip_and_delete() {
        let db = db();
        let first = DownloadRecord {
            id: "d1".into(),
            show_id: "s1".into(),
            title: "Frieren".into(),
            ep: "1".into(),
            mode: Mode::Sub,
            quality: "best".into(),
            path: None,
            status: DlStatus::Queued,
            progress: 0.0,
            error: None,
            created_at: 100,
        };
        let second = DownloadRecord {
            id: "d2".into(),
            ep: "2".into(),
            mode: Mode::Dub,
            created_at: 200,
            ..first.clone()
        };
        db.upsert_download(&first).unwrap();
        db.upsert_download(&second).unwrap();

        let failed = DownloadRecord {
            status: DlStatus::Failed,
            progress: 42.5,
            path: Some("/tmp/Frieren Episode 1.mp4".into()),
            error: Some("stalled".into()),
            ..first.clone()
        };
        db.upsert_download(&failed).unwrap();
        assert_eq!(db.list_downloads().unwrap(), vec![second.clone(), failed]);

        db.delete_download("d1").unwrap();
        assert_eq!(db.list_downloads().unwrap(), vec![second]);
    }
}
