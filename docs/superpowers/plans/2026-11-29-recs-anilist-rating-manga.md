# Recommendations, AniList one-click, player rating, MangaDex: Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Score-aware recommendations with a For you page, one-click AniList sign-in, rating from the player when a show ends, and a MangaDex manga reader.

**Architecture:** Four independent workstreams (R, A, P, M), each on its own branch off `recs-anilist-manga`, merged in the order P → A → R → M. Pure logic (scoring, parsing, callback classification, retry policy) lives in plain functions with inline `#[cfg(test)]` tests; network and UI are thin layers over them, following existing patterns (`catalog` cache helpers, `images` loader, `poster_card`, `accounts::observe`, `toast`).

**Tech Stack:** Rust 2024, GPUI 0.2.2, ureq 3, serde_json, rusqlite (via `db.rs`).

**Spec:** `docs/superpowers/specs/2026-11-29-recs-anilist-rating-manga-design.md` (read it with this plan; section numbers below refer to it).

## Global Constraints

- `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test` pass on Linux; code must also compile for macOS and `x86_64-pc-windows-msvc` (no Unix-only APIs outside `cfg(unix)`).
- No new crates unless a task says so. Blocking network only off the UI thread (`cx.background_spawn` / existing threads).
- No adult content: AniList `isAdult` filtered (existing `is_listable`); MangaDex `contentRating[]=safe&contentRating[]=suggestive` on every list/search/feed query.
- MangaDex User-Agent: `ani-gui/{CARGO_PKG_VERSION}`; ≤ 4 API requests/s; ≤ 40 `/at-home/server` requests/min; honour `X-RateLimit-Retry-After` on 429.
- AniList loopback redirect: `http://localhost:53682/callback` (existing `oauth::REDIRECT_URI`); built-in ID from `option_env!("ANI_GUI_ANILIST_CLIENT_ID")`.
- Tests live in the file's own `#[cfg(test)] mod tests`, as the codebase does.
- Commits end with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.

## Review Focus

1. **Empty or thin lists** (no account, all Planning, no scores): For you must still list picks when Continue Watching has shows. Pinned by R1 `seeds_fall_back_to_continue_watching`.
2. **AniList junk in the graph** (null `mediaRecommendation`, adult, negative `rating`, already on a list, a seed itself): never shown. Pinned by R2 `graph_parse_skips_null_adult` and R1 `rank_excludes_listed_and_seeds`.
3. **Unreadable MangaDex chapters** (`externalUrl` set, `pages == 0`): never opened in the reader; shown as "Opens on the publisher's site". Pinned by M1 `chapter_readability`.
4. **At-home image failures**: re-request `/at-home/server` once, then show an error with Retry; never loop. Pinned by M1 `retry_policy_once`.
5. **Forged or broken AniList redirects** (wrong/missing state, empty or > 4 KiB token, port already in use by a MAL sign-in): rejected or reported, listener keeps waiting until the real one or timeout. Pinned by A1 `token_callback_rejects_forgeries` and A2 `loopback_reports_port_busy`.

---

## Workstream P: rate from the player (§4)

### Task P1: Shared star picker

**Files:**
- Create: `src/ui/components/stars.rs`
- Modify: `src/ui/components/mod.rs`, `src/ui/components/your_list.rs` (replace its `stars` method with the component)

**Interfaces:**
- Produces: `pub struct StarPicker` (GPUI entity) with `pub fn new(current: Option<f32>, cx) -> Self`, `pub fn set_current(&mut self, Option<f32>, cx)`, emits `pub enum StarEvent { Picked(u8) }` via `EventEmitter`. Renders 10 stars with hover preview and the "N/10" / "Not rated" label exactly as `your_list.rs` does today.

- [ ] **Step 1:** Move the star rendering and hover state from `YourList` into `StarPicker`; `YourList` subscribes to `StarEvent::Picked` and calls its existing `rate`.
- [ ] **Step 2:** Add test `label_formats` for the pure label fn `pub(crate) fn score_label(saving: Option<u8>, current: Option<f32>) -> String`: `(Some(7), None) → "7/10"`, `(None, Some(8.0)) → "8/10"`, `(None, Some(8.5)) → "8.5/10"`, `(None, None) → "Not rated"`.
- [ ] **Step 3:** `cargo test label_formats` passes; run the app's Show page by eye is not required.
- [ ] **Step 4:** Commit `ui: extract the 1–10 star picker into a component`.

### Task P2: Route Finished to the player and show the rating card

**Files:**
- Modify: `src/lists/mod.rs` (`Event::Finished { anilist_id: i64, title: String }`, emit site at `progress_saved`), `src/lists/sync.rs` (`Completed.finished: Option<(i64, String)>`), `src/ui/accounts.rs` (routing), `src/ui/player_view.rs` (card)

**Interfaces:**
- Consumes: `StarPicker`, `StarEvent` (P1); `lists::rate(anilist_id, f32)`, `lists::dismiss_rating(anilist_id)`.
- Produces: `pub struct ActivePlayer(pub Option<i64>)` GPUI global (in `src/ui/accounts.rs`), set by `PlayerView` to the playing show's AniList id on open and to `None` on drop; `pub struct RateNow(pub i64)` delivered to the player by `accounts.rs` via an `EventEmitter` on a global `ListsChanged`-style entity `PlayerRatingHost`; pure `pub(crate) fn route_finished(active: Option<i64>, finished: i64) -> FinishedRoute` with `enum FinishedRoute { Player, Toast }`.

- [ ] **Step 1:** Test `route_finished_cases`: `(Some(5),5) → Player`, `(Some(5),6) → Toast`, `(None,5) → Toast`.
- [ ] **Step 2:** Implement routing in `accounts.rs`: `Player` → emit `RateNow(id)`, no toast; `Toast` → today's toast text unchanged.
- [ ] **Step 3:** `PlayerView`: on `RateNow(id)` matching its show and at least one connected account, show a bottom-right card (theme surface, 16 px radius) "You finished {title}", `StarPicker`, "Not now" button. Picking → `lists::rate` in background, toast "Rated N/10" or error (same copy as `YourList`), card closes. "Not now" → `lists::dismiss_rating`, card closes. Card does not block video input outside its bounds and hides with the HUD only when rated/dismissed.
- [ ] **Step 4:** Update sync tests that assert `finished` to the new tuple; `cargo test` passes.
- [ ] **Step 5:** Commit `player: rate a show from the player when its last episode finishes`.

---

## Workstream A: AniList one-click (§3)

### Task A1: Token relay on the loopback listener

**Files:**
- Modify: `src/lists/oauth.rs`

**Interfaces:**
- Produces: `pub enum TokenCallback { Relay, Token(String), Denied(String), Invalid, NotFound }`; `pub fn parse_token_callback(head: &str, expected_state: &str) -> TokenCallback`; `pub fn wait_for_token(listener: TcpListener, state: &str, cancel: &AtomicBool, timeout: Duration) -> Result<String>`; `const RELAY_HTML: &str`.
- Rules: `GET /callback` with no query → `Relay` (serve `RELAY_HTML` with `Content-Security-Policy: default-src 'none'; script-src 'unsafe-inline'`); its script does `location.replace('/callback/token?' + location.hash.slice(1))` and shows "Finishing sign-in…". `GET /callback/token?access_token=…&state=…` with matching state (existing `same`) and token length 1..=4096 → `Token`. `error=` with matching state → `Denied`. If AniList omits `state`, accept a token without `state` only after this listener has served `Relay` once (track in `wait_for_token`). Anything else → `Invalid` (400) or `NotFound` (404); keep listening.

- [ ] **Step 1:** Tests `token_callback_accepts_relay_and_token` (relay → `Relay`; good token+state → `Token("abc")`) and `token_callback_rejects_forgeries` (wrong state, empty token, 4097-byte token, POST, `/callback/tokenx` → `Invalid`/`NotFound`).
- [ ] **Step 2:** Test `listener_relays_then_takes_token` mirroring `listener_ignores_junk_until_the_real_redirect`: junk, `/callback` (expect body contains `location.replace`), then token → returns token.
- [ ] **Step 3:** Implement; `cargo test oauth` passes.
- [ ] **Step 4:** Commit `oauth: relay AniList's implicit-grant token through the loopback listener`.

### Task A2: One-click AniList connect, Settings, release, docs

**Files:**
- Modify: `src/lists/mod.rs` (`builtin_client_id`, new `connect_anilist_loopback`), `src/lists/anilist_sync.rs` (`authorize_url_with_state`), `src/ui/accounts.rs` (button), `.github/workflows/release.yml` (secret into Build env next to `ANI_GUI_MAL_CLIENT_ID`, with the same warning pattern), `docs/accounts.md`, `docs/releasing.md`, `README.md` (one line), `CHANGELOG.md` (Unreleased)

**Interfaces:**
- Consumes: A1 `wait_for_token`, existing `oauth::bind`, `oauth::new_state`, `oauth::open_browser`, `connect_anilist`.
- Produces: `pub fn connect_anilist_loopback(cancel: Arc<AtomicBool>) -> Result<String>` (uses only the built-in ID; errors "This build has no AniList client ID" otherwise); `builtin_client_id(Service::AniList)` reads `ANI_GUI_ANILIST_CLIENT_ID`.

- [ ] **Step 1:** Test `builtin_anilist_id_empty_in_tests` (`builtin_client_id(Service::AniList)` is `None` when the env var is unset at build) and `authorize_url_has_token_and_state` (contains `response_type=token`, `client_id=42`, `state=` + encoded state).
- [ ] **Step 2:** Test `loopback_reports_port_busy`: bind 53682 first, then `oauth::bind()` error message mentions another sign-in using the port (adjust `bind`'s context text if needed).
- [ ] **Step 3:** Implement `connect_anilist_loopback`: bind, state, open authorize URL, `wait_for_token(…, WAIT_FOR)`, then `connect_anilist(builtin, &token)`.
- [ ] **Step 4:** Settings: when `builtin_client_id(AniList)` is `Some` and the user's custom ID is empty, AniList shows the same single "Connect" button + cancel as MAL; otherwise today's PIN UI unchanged.
- [ ] **Step 5:** Workflow + docs: `docs/releasing.md` setup step "AniList Client ID" (register at `https://anilist.co/settings/developer` with redirect `http://localhost:53682/callback`, `gh secret set ANI_GUI_ANILIST_CLIENT_ID --repo SweetTooth05/ani-gui`).
- [ ] **Step 6:** `cargo test`, clippy pass. Commit `accounts: one-click AniList sign-in in official builds`.

---

## Workstream R: recommender and For you page (§1, §2)

### Task R1: Pure scoring (`src/recommend.rs`)

**Files:**
- Create: `src/recommend.rs`; Modify: `src/main.rs` (`mod recommend;`)

**Interfaces:**
- Consumes: `lists::{ListEntry, ListStatus}`, `model::AniListMedia`.
- Produces:
  - `pub struct Seed { pub id: i64, pub weight: f32, pub title: String, pub score: Option<f32> }`
  - `pub struct Edge { pub seed: i64, pub rating: i32, pub media: AniListMedia, pub tags: Vec<(String, u8)> }`
  - `pub struct Recommendation { pub media: AniListMedia, pub reason: String, pub score: f32 }` (Serialize/Deserialize, Clone)
  - `pub type Profile = HashMap<String, f32>`
  - `pub fn user_mean(entries: &[ListEntry]) -> f32`
  - `pub fn seeds(entries: &[ListEntry], continue_watching: &[(i64, String)]) -> Vec<Seed>`
  - `pub fn profile(entries: &[ListEntry], mean: f32, traits: &HashMap<i64, (Vec<String>, Vec<(String, u8)>)>) -> Profile`
  - `pub fn rank(seeds: &[Seed], edges: &[Edge], profile: &Profile, listed: &HashSet<i64>, limit: usize) -> Vec<Recommendation>`
- Constants (named, commented): `MAX_SEEDS = 25`, `DEFAULT_MEAN = 7.0`, `MIN_SCORES_FOR_MEAN = 3`, `TAG_MIN_RANK = 60`, `TASTE_WEIGHT = 0.6`, `QUALITY_WEIGHT = 0.4`, `POPULARITY_HALF = 5000.0`, `SEED_DECAY = 0.85`, `FOR_YOU_LIMIT = 60`. Formulas exactly as spec §1 steps 1–6.

- [ ] **Step 1:** Tests:
  - `user_mean_defaults_below_three_scores` (scores [9] → 7.0; [6,8,10] → 8.0)
  - `seed_weights` (mean 7: score 10 → 1.0; score 4 → −1.0; score 1 → −1.0 (clamped from −2.0); unscored Completed → 0.5; unscored Watching progress 3 → 0.4, progress 1 → skipped; Dropped unscored → −0.6; Planning/Paused unscored → skipped)
  - `seeds_cap_and_order` (30 scored → 25 kept, largest |w| first)
  - `seeds_fall_back_to_continue_watching` (no entries + CW [(1,"A")] → one seed id 1 weight 0.4; CW id already on list → not duplicated)
  - `rank_excludes_listed_and_seeds` (edge to a listed id or a seed id never appears)
  - `rank_drops_negative_graph` (candidate only recommended by a dropped seed → absent)
  - `rank_diversity` (seed A with 10 equal edges, seed B with 3 slightly weaker: B's appear within the top 6)
  - `reason_text` ("Because you rated Frieren 10" for scored seed; "Because you watched Frieren" for unscored)
- [ ] **Step 2:** Run `cargo test recommend` → fail. **Step 3:** implement. **Step 4:** pass.
- [ ] **Step 5:** Commit `recommend: score-aware ranking from list ratings and AniList's graph`.

### Task R2: AniList queries for the graph and traits

**Files:**
- Modify: `src/anilist.rs`

**Interfaces:**
- Produces: `pub fn recommendation_graph(ids: &[i64]) -> Result<Vec<recommend::Edge>>` (batches of ≤ 25 ids; query `media(id_in:$ids, type: ANIME) { id recommendations(sort: RATING_DESC, perPage: 15) { nodes { rating mediaRecommendation { ...card popularity tags { name rank } } } } }`); `pub fn parse_graph(v: &Value) -> Vec<Edge>`; `pub fn traits(ids: &[i64]) -> Result<HashMap<i64, (Vec<String>, Vec<(String, u8)>)>>` (one query, ≤ 50 ids, `media(id_in) { id genres tags { name rank } }`, via `query_plain`).

- [ ] **Step 1:** Tests `graph_parse_skips_null_adult` (null and `isAdult:true` nodes dropped; `rating` and `popularity` and tags carried) and `traits_parse`.
- [ ] **Step 2–4:** fail → implement → pass. Remove `RECOMMENDATIONS_GQL`/`recommendations`/`parse_recommendations` and their tests once R3 stops using them.
- [ ] **Step 5:** Commit `anilist: recommendation graph with vote counts, and genre/tag traits`.

### Task R3: Catalog wiring and Home row

**Files:**
- Modify: `src/catalog.rs` (replace `for_you`), `src/ui/home.rs` (seed from lists + CW; row uses first 20)

**Interfaces:**
- Produces: `pub fn recommendations(db: &Mutex<Db>, continue_watching: &[(i64, String)]) -> Vec<Recommendation>`: reads `lists::my_list`, builds seeds, cache key `anilist:recs2:{recs_key(seeds)}` where `recs_key` joins `id:weight` (weight rounded to 0.1) in seed order via `cached`, traits cached under `anilist:traits:{sorted ids}`, returns `rank(…, FOR_YOU_LIMIT)`. Home's `HomeData.for_you` keeps `Vec<AniListMedia>` (first 20 medias) so the snapshot format is unchanged.

- [ ] **Step 1:** Test `recs_key_changes_with_scores` for the pure `fn recs_key(seeds: &[Seed]) -> String` (same seeds → same key; one weight changed by 0.2 → different).
- [ ] **Step 2:** Implement; replace both Home call sites (`home.rs:289`, `:1106`); Home reloads For you when `accounts::observe` fires.
- [ ] **Step 3:** `cargo test` passes. Commit `home: For you from the new recommender`.

### Task R4: For you page

**Files:**
- Create: `src/ui/for_you.rs`; Modify: `src/ui/mod.rs`, `src/app.rs` (`Route::ForYou`, `Page::ForYou`), `src/ui/home.rs` (row header "See all")

**Interfaces:**
- Consumes: `catalog::recommendations`, `poster_card(...).subtitle(reason)`, the Search grid's layout (copy its column math from `search.rs:1128-1200` into a small shared fn if needed rather than duplicating).
- Produces: `pub struct ForYouPage` with `pub fn new(root: WeakEntity<Root>, cx) -> Self`.

- [ ] **Step 1:** Page: heading "For you"; subtitle "Based on your MyAnimeList and AniList ratings" when any account is connected, else "Based on what you've watched"; grid of up to 60 posters, caption = reason; click opens Show like Home (`Route::Show(ShowRef { allanime: None, anilist: … })` as Home does); loading skeleton; empty state "Rate a few shows or watch something to get recommendations."; reload on `accounts::observe`.
- [ ] **Step 2:** Home: "See all" (ButtonKind::Ghost) at the right of the For you row title → `root.navigate(Route::ForYou)`.
- [ ] **Step 3:** `cargo build`, clippy, test pass; launch the app once (`cargo run`) and confirm the page opens (screenshot not required).
- [ ] **Step 4:** Commit `ui: For you page`.

---

## Workstream M: MangaDex (§5)

### Task M1: MangaDex client and pure helpers

**Files:**
- Create: `src/mangadex.rs`; Modify: `src/main.rs`, `src/net.rs` (add `pub fn get_json_with_headers(url, headers) -> Result<(Value, Headers)>` returning `X-RateLimit-Retry-After` and `X-Cache` if present)

**Interfaces:**
- Produces:
  - `pub struct Manga { id: String, title: String, alt_titles: Vec<String>, description: Option<String>, cover_url: Option<String>, status: Option<String>, year: Option<u16>, tags: Vec<String>, authors: Vec<String>, anilist_id: Option<i64>, mal_id: Option<i64>, content_rating: String }`
  - `pub struct Chapter { id: String, chapter: Option<String>, title: Option<String>, volume: Option<String>, language: String, group: Option<String>, published_at: Option<String>, pages: u32, external_url: Option<String> }` with `pub fn readable(&self) -> bool` (`external_url.is_none() && pages > 0`)
  - `pub struct AtHome { base_url: String, hash: String, data: Vec<String>, data_saver: Vec<String> }` with `pub fn page_urls(&self, saver: bool) -> Vec<String>`
  - `pub fn search(title: Option<&str>, offset: u32) -> Result<(Vec<Manga>, u32 /*total*/)>` (no title → `order[followedCount]=desc`; `includes[]=cover_art&includes[]=author`; limit 30)
  - `pub fn manga(id: &str) -> Result<Manga>`; `pub fn feed(id: &str, lang: &str) -> Result<Vec<Chapter>>` (pages of 500, `order[chapter]=asc`, `includes[]=scanlation_group`); `pub fn at_home(chapter_id: &str) -> Result<AtHome>`
  - `pub fn fetch_page(url: &str) -> Result<Vec<u8>>` (reports to `https://api.mangadex.network/report` with `{url, success, bytes, duration, cached}` unless host ends with `mangadex.org`; report failures ignored)
  - `pub(crate) fn retry_after_fetch_failure(attempt: u32) -> RetryAction` with `enum RetryAction { RefreshServer, GiveUp }` (attempt 0 → RefreshServer, ≥1 → GiveUp)
  - `struct Limiter` (token buckets: 4/s API, 40/min at-home; blocks the calling background thread with `sleep`), pure `fn next_slot(&mut self, now: Instant) -> Option<Duration>` testable.
  - Parsers: `parse_manga(&Value) -> Manga` (title: `en` else first value, links `al`/`mal` → ids, cover from `relationships[type=cover_art].attributes.fileName` → `https://uploads.mangadex.org/covers/{id}/{file}.512.jpg`), `parse_chapter(&Value) -> Chapter`, `parse_at_home(&Value) -> AtHome`.

- [ ] **Step 1:** Tests with fixture JSON written in the test module: `parse_manga_title_links_cover`, `parse_chapter_group_and_external`, `chapter_readability` (external → false; pages 0 → false; normal → true), `at_home_urls` (`{base}/data/{hash}/{f}` and `{base}/data-saver/{hash}/{f}`), `retry_policy_once`, `limiter_spaces_requests` (5 calls at the same instant: 5th waits ≥ 250 ms; 41st at-home within a minute waits), `search_url_has_content_rating_and_order` for the pure URL builder `fn search_url(title: Option<&str>, offset: u32) -> String`.
- [ ] **Step 2–4:** fail → implement → pass.
- [ ] **Step 5:** Commit `mangadex: API client, at-home pages, rate limits and reports`.

### Task M2: Storage, caching and settings

**Files:**
- Modify: `src/db.rs` (`SCHEMA_V5`, progress CRUD, settings keys), `src/model.rs` (`Settings.manga_language: String` default `"en"`, `Settings.manga_data_saver: bool` default false, `Settings.manga_reader_mode: ReaderMode` default `ReaderMode::Pages`, `pub enum ReaderMode { Pages, Scroll }` stored as `"pages"`/`"scroll"`), create `src/manga.rs` (cached fetchers)

**Interfaces:**
- Produces:
  - `SCHEMA_V5`: `CREATE TABLE manga_progress (manga_id TEXT PRIMARY KEY, chapter_id TEXT NOT NULL, chapter TEXT, page INTEGER NOT NULL DEFAULT 0, title TEXT NOT NULL, cover_url TEXT, updated_at INTEGER NOT NULL);`
  - `pub struct MangaProgress { manga_id, chapter_id, chapter: Option<String>, page: u32, title, cover_url: Option<String>, updated_at: i64 }`
  - `Db::save_manga_progress(&self, &MangaProgress) -> Result<()>`, `Db::manga_progress(&self, manga_id: &str) -> Result<Option<MangaProgress>>`, `Db::recent_manga(&self, limit: usize) -> Result<Vec<MangaProgress>>` (newest first)
  - `manga::search(db, title: Option<&str>, offset) -> Result<(Vec<Manga>, u32)>` cached 1 h under `mangadex:search:{title}:{offset}`; `manga::title(db, id)` and `manga::chapters(db, id, lang)` cached 6 h (`mangadex:manga:{id}`, `mangadex:feed:{id}:{lang}`), stale fallback via `catalog::fetch_cached`.
- [ ] **Step 1:** Tests `migrate_v4_to_v5_keeps_data` (pattern of `migrate_v1_to_v2_keeps_data`), `manga_progress_roundtrip_and_recent_order`, `settings_manga_keys_roundtrip`.
- [ ] **Step 2–4:** fail → implement → pass. **Step 5:** Commit `db: manga progress and settings`.

### Task M3: Manga page and sidebar

**Files:**
- Create: `src/ui/manga_page.rs`; Modify: `src/ui/mod.rs`, `src/app.rs` (`Route::Manga`, `Route::MangaTitle(String)`, `Route::MangaReader { manga_id: String, chapter_id: String }` and pages), `src/ui/sidebar.rs` (`("Manga", "book-open", Route::Manga)` between Calendar and Downloads), `assets/icons/ui/book-open.svg` (Lucide, same stroke style as siblings)

**Interfaces:**
- Consumes: M2 `manga::search`, `Db::recent_manga`; `poster_card`, `TextInput`, the grid helper.
- Produces: `pub struct MangaPage` with `pub fn new(root, cx) -> Self`.
- [ ] **Step 1:** Search input (debounced 300 ms like Search), grid of results (cover, title, subtitle = year · status), "Load more" by offset; when not searching: "Continue reading" row (`recent_manga(12)`, subtitle "Ch. N") then popular grid. Click → `Route::MangaTitle(id)`. Errors: "Couldn't reach MangaDex" + Try again.
- [ ] **Step 2:** Build, clippy, test. Commit `ui: Manga page with MangaDex search and continue reading`.

### Task M4: Manga title page

**Files:**
- Create: `src/ui/manga_title.rs`

**Interfaces:**
- Consumes: `manga::title`, `manga::chapters`, `Db::manga_progress`, settings `manga_language` (save via existing settings path).
- Produces: `pub struct MangaTitlePage` with `pub fn new(id: String, root, cx) -> Self`.
- [ ] **Step 1:** Header: cover, title, authors, status · year, tag chips (display only), description (plain text, MangaDex markdown links stripped). Button "Read" (first readable chapter) or "Continue ch. N" (from progress). Language dropdown with `en, ja, es-la, pt-br, fr, de, it, ru, id, vi, zh, ko` writing `manga_language` and reloading chapters.
- [ ] **Step 2:** Chapter list (virtualised): "Ch. N — title", group, date; read marker on the progress chapter; unreadable chapters labelled "Opens on the publisher's site" and open `external_url` via `opener` (https only); readable → `Route::MangaReader`.
- [ ] **Step 3:** Pure test `pub(crate) fn strip_md_links(s: &str) -> String` (`"see [here](https://x)" → "see here"`). Build/clippy/test. Commit `ui: manga title page with chapters`.

### Task M5: Reader

**Files:**
- Create: `src/ui/manga_reader.rs`

**Interfaces:**
- Consumes: `mangadex::{at_home, fetch_page, retry_after_fetch_failure}`, `manga::chapters` (for prev/next), `Db::save_manga_progress`, settings `manga_data_saver`, `images` decode (`images::decode_render_image` or the loader's in-memory path; add a `pub fn load_bytes_cached(url, fetch: impl FnOnce() -> Result<Vec<u8>>)` to `images.rs` if the loader can't take a custom fetcher).
- Produces: `pub struct MangaReader` with `pub fn new(manga_id: String, chapter_id: String, root, cx) -> Self`.
- [ ] **Step 1 (Pages mode, the default):** one page at a time, contain-fit, centred on a dark background. Next: right-half click, →, Space, PageDown, wheel down; previous: left-half click, ←, PageUp, wheel up. Past the last page → a "Chapter N" interstitial, then the next readable chapter; before the first → previous chapter's last page. Preload next 3 / previous 1 pages; prefetch next chapter's `at_home` within 3 pages of the end. Pure tests for `pub(crate) fn step(pos: PagePos, delta: i32, pages: u32, has_prev: bool, has_next: bool) -> Step` with `struct PagePos { page: u32 }` and `enum Step { Page(u32), Interstitial, NextChapter, PrevChapterLast, Stay }`: `step_within_chapter` (page 2 of 10, +1 → Page(3)), `step_past_end` (last page +1 → Interstitial; Interstitial +1 → NextChapter; no next → Stay), `step_before_start` (page 0, −1 with prev → PrevChapterLast; without → Stay).
- [ ] **Step 1b (Scroll mode, optional):** vertical list of pages fitted to width (max 900 px, centred), each page a placeholder of its last known aspect (default 1:1.42) until loaded; load pages within 3 of the viewport; at the last 3 pages prefetch the next chapter's `at_home`. ↓/↑/Space scroll by 90 % viewport, ←/→ prev/next chapter.
- [ ] **Step 2:** Failure path per Review Focus 4: on page fetch error call `retry_after_fetch_failure`; `RefreshServer` → new `at_home` and retry that page once; `GiveUp` → page shows "Couldn't load this page" + Retry.
- [ ] **Step 3:** Top bar (both modes): back, "Ch. N — title", page counter "3 / 24" (Pages), prev/next chapter (disabled at ends, skipping unreadable chapters), Pages/Scroll toggle (writes `manga_reader_mode`, keeps the current page), data-saver toggle (writes setting, reloads keeping the page). Esc back.
- [ ] **Step 4:** Progress: save `{chapter_id, chapter, page}` on every page change (Pages), debounced 1 s on scroll (Scroll), and on leave.
- [ ] **Step 5:** Pure test `pub(crate) fn neighbours(chapters: &[Chapter], current: &str) -> (Option<String>, Option<String>)` skipping unreadable ones. Build/clippy/test; `cargo run`, open a popular manga, read two pages (manual check noted in the commit body). Commit `ui: manga reader`.
- [ ] **Step 6:** `CHANGELOG.md` Unreleased + `README.md` features line + `docs/manga.md` (source: MangaDex, Pages vs Scroll, keys, languages, data saver, limits, no adult content). Commit `docs: manga`.

---

## Final integration (main session)

- [ ] Merge P → A → R → M into `recs-anilist-manga`; resolve `app.rs`/`sidebar.rs`/`db.rs` conflicts.
- [ ] `cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test` on the merged branch.
- [ ] Whole-branch review, then open the PR.
