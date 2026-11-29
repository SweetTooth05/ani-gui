# Recommendations, AniList one-click, post-watch rating, and MangaDex manga

Date: 2026-11-29. Status: approved (user, 2026-11-29: "lets implement with manga dex and the recommendation engine").

## Why

- **For you is shallow.** It takes the first 5 Continue Watching shows and
  lists AniList's "similar" shows for them (`catalog::for_you`,
  `src/ui/home.rs:289`). It ignores the scores the app already syncs from
  MyAnimeList and AniList, so it can't tell a 10/10 from a dropped show.
- **AniList sign-in is clunky next to MyAnimeList's.** MAL is one click
  (build-baked client ID + loopback redirect). AniList makes the user copy a
  token from the PIN page.
- **Rating after watching is hidden.** Finishing a show queues a rating
  prompt (`list_rating_prompts`) and shows a toast "Rate it on its page".
  The picker only appears on the Show page, so most finishes go unrated, and
  the ratings are the recommender's best signal.
- **Manga.** The user wants to read manga in the app. MangaDex has an open
  API with AniList and MAL ids on each title.

## Goals

1. A recommender that learns from the user's MAL and AniList scores, statuses
   and watch history, explains each pick, and refreshes after the lists change.
2. Home's For you row gets "See all", which opens a full **For you** page.
3. One-click AniList sign-in in official builds; PIN paste stays as fallback.
4. Rate a show from the player the moment its last episode finishes. The
   score goes to every connected service (MAL and/or AniList).
5. A **Manga** section backed by MangaDex: browse/search, title page with
   chapters, an in-app reader, and local reading progress.

## Non-goals (this round)

- "Not interested" / hide buttons and filters on the For you page.
- Manga downloads, MangaDex login, syncing manga progress or scores to
  AniList/MAL, manga recommendations, a right-to-left option for Pages mode.
- Adult content anywhere (the app already never lists adult anime; manga
  follows: MangaDex `contentRating` safe + suggestive only).

## Anti-goals

- No new hosted service, no telemetry, no secrets in the repo.
- No scraping for manga. MangaDex only, within its published rules
  (custom User-Agent, rate limits, at-home failure reports).
- A recommender that keeps suggesting things already on the user's lists, or
  that one seed show dominates, counts as a failure even if it "works".

## Approaches considered

**Recommender**

| Approach | Trade-off | Verdict |
|---|---|---|
| A. AniList recommendation graph, weighted by the user's scores, plus a genre/tag taste profile and a quality prior | Uses data the app already fetches; explainable ("Because you rated X 10"); no deps | **Chosen** |
| B. Collaborative filtering (matrix factorisation) | Needs other users' ratings, which the app doesn't have | Rejected |
| C. MAL `/anime/suggestions` | MAL-only, needs MAL sign-in, opaque | Rejected |

**AniList sign-in**

| Approach | Trade-off | Verdict |
|---|---|---|
| A. Implicit grant to `http://localhost:53682/callback`; the loopback server serves a tiny page whose script forwards the URL fragment back to the listener | No client secret in the binary; reuses MAL's listener | **Chosen** |
| B. Authorization-code grant | Needs the client secret inside a public binary | Rejected |
| C. Keep PIN paste only | Status quo | Kept as fallback |

**Manga source**: MangaDex (open API, AniList/MAL links) chosen over
self-hosted servers (Komga/Kavita/Suwayomi: user must run one; possible
later) and scraper tools (fragile, grey area).

## Design

### 1. Recommender (`src/recommend.rs`, new; pure scoring + thin fetch)

Inputs (all local or already cached):
- `lists::my_list(db)`: merged entries (AniList id, status, progress, score
  1–10 or None, updated_at).
- Continue Watching items (fallback seeds when no account is connected).

Steps:
1. **User mean** = mean of the user's non-None scores (default 7.0 if fewer
   than 3 scores).
2. **Seeds** (at most 25, AniList ids):
   - Scored entries, weight `w = (score − mean) / 3`, clamped to [−1, 1.5].
   - Unscored Completed: `w = 0.5`. Unscored Watching (progress ≥ 2): `0.4`.
   - Dropped and unscored: `w = −0.6`. Planning and Paused unscored: skip.
   - Keep the 25 with the largest |w|, ties broken by recency.
   - Continue Watching shows not already on a list are always added at
     `w = 0.4` (so a new or all-Planning account never ends up empty).
     With no account, they are the only seeds (today's behaviour, through
     the new scorer). *(Builder-check call.)*
3. **Candidates**: one AniList query per batch of ≤ 25 seeds:
   `recommendations(sort: RATING_DESC, perPage: 15) { nodes { rating
   mediaRecommendation { ...card popularity tags { name rank } } } }`.
   `rating` is AniList's community vote count for that pairing.
4. **Score** each candidate `c` (not on any list, not adult, not a seed):
   - `graph = Σ_seeds w_s · ln(1 + max(rating_sc, 0))`
   - `taste = Σ_genres_tags affinity(g) · weight_g`, where affinity comes
     from the user's scored entries (each entry contributes
     `(score − mean)/3` to its genres and its tags with rank ≥ 60, then
     divided by `sqrt(count)` for that genre/tag). Genre/tag data for the
     user's own entries comes from a separate recommender-only query
     (`media(id_in) { id genres tags { name rank } }`) over the 50 scored
     entries with the largest |score − mean|: one request, cached in
     `api_cache` by the sorted id set. The shared `card` fragment is not
     changed. *(Builder-check call.)*
   - `quality = (averageScore − 70) / 30` shrunk by
     `popularity / (popularity + 5000)`.
   - `total = graph + 0.6·taste + 0.4·quality`. Candidates with graph ≤ 0 are
     dropped (a dropped seed alone can't recommend).
5. **Diversity**: greedy pick by `total`; each pick's strongest seed gets a
   penalty `× 0.85^k` on its k-th further contribution, so no seed fills the
   list. Keep 60.
6. **Reason**: the seed with the largest positive contribution:
   "Because you rated {title} {score}" or "Because you watched {title}".

Output: `Vec<Recommendation { media: AniListMedia, reason: String, score: f32 }>`.

Caching: `api_cache` key `anilist:recs2:{hash of seed ids+weights}` with the
existing TTL, so a new rating or sync changes the key and recomputes. The
home snapshot stores the first row as today.

Pure functions (seed weights, affinity, scoring, diversity) are unit-tested
with fixture JSON; the network part is a thin wrapper.

### 2. For you page

- `Route::ForYou` + `Page::ForYou(Entity<ForYouPage>)`. Not in the sidebar.
- Home's For you row header gets a "See all" button → `Route::ForYou`.
- The page: title "For you", a subtitle "Based on your MyAnimeList and
  AniList ratings" (or "…your watch history" without accounts), then a poster
  grid of up to 60, reusing the Search grid's poster component and
  virtualisation. Each poster shows its reason as a one-line caption.
  Clicking opens the Show page exactly as Home does.
- Reloads when `accounts::observe` fires (lists changed).
- Empty state: "Rate a few shows or watch something to get recommendations."

### 3. AniList one-click sign-in

- `lists::builtin_client_id(Service::AniList)` reads
  `option_env!("ANI_GUI_ANILIST_CLIENT_ID")`, like MAL's.
- Release workflow passes the `ANI_GUI_ANILIST_CLIENT_ID` repo secret to the
  Build step (all matrix entries), as it does for MAL.
- Which flow: the **built-in** ID uses the loopback flow below. A
  **user-entered** ID keeps today's PIN flow and setup text unchanged, since
  the app can't know which redirect the user registered and existing setups
  must keep working. *(Builder-check call.)*
- Loopback flow:
  1. Generate `state` (existing `oauth::new_state`). Bind the listener on
     53682 (shared with MAL; only one sign-in at a time).
  2. Open `https://anilist.co/api/v2/oauth/authorize?client_id=…&response_type=token&state=…`.
  3. `GET /callback` (no query, token in the fragment): reply with a small
     static HTML page whose script reads `location.hash` and does
     `location.replace('/callback/token?' + hash.slice(1))`. Strict CSP,
     no external resources.
  4. `GET /callback/token?access_token=…&state=…`: check `state` (constant-time,
     existing `same`), check the token is non-empty and ≤ 4 KiB, reply "You
     can close this tab", stop listening.
  5. `connect_anilist(client_id, token)` as today (it verifies with a
     `Viewer` query and stores the token in the keychain).
  If AniList doesn't echo `state`, the listener accepts a token only on the
  first `/callback/token` hit after the page it served itself, and the
  Viewer check still gates saving. (Builder: confirm by testing against
  AniList; keep the stricter path if `state` is echoed.)
- Settings → Accounts: with a built-in ID, AniList shows one "Connect"
  button, same as MAL. The PIN flow remains under "Use my own client ID".
- Docs: README/docs mention one-click AniList; `docs/releasing.md` documents
  the new secret and registering the AniList client with redirect
  `http://localhost:53682/callback`.

### 4. Rate from the player

- `Event::Finished` fires once the final episode passes 90 % and the list
  push returns, i.e. usually during the credits. When it arrives for the
  show the player is playing, the player shows a non-blocking rating card in
  the bottom-right corner over the video (it stays until rated, dismissed,
  or the player closes): "You finished {title}" + the 1–10 star picker +
  "Not now". No new end-of-file screen. *(Builder-check call.)*
- In that case the global "Rate it on its page" toast is suppressed. If the
  player was closed before the event arrived, the toast shows as today and
  the Show page keeps its highlighted picker.
- The card reuses the star picker from `ui/components/your_list.rs`
  (extract it into a shared component). Picking calls `lists::rate`
  (all connected services); "Not now" calls `lists::dismiss_rating`.
- The player learns about it from the existing `Event::Finished`, extended
  to carry `anilist_id`; `ui/accounts.rs` routes it to the open player
  (e.g. a global holding the active player's anilist id) before falling
  back to the toast.
- Up-next autoplay doesn't apply (it's the last episode), so the card
  doesn't fight the countdown.
- The Show page picker and its "rate this" highlight stay as they are.

### 5. Manga (MangaDex)

**Client (`src/mangadex.rs`, new)**
- Base `https://api.mangadex.org`. User-Agent `ani-gui/<version>` (MangaDex
  forbids spoofed browser UAs). Shared limiter: ≤ 4 requests/s to the API,
  ≤ 40/min to `/at-home/server`. On 429, back off per `X-RateLimit-Retry-After`.
- `contentRating[]=safe&contentRating[]=suggestive` on every list query.
- Calls: `GET /manga` (title search; default listing `order[followedCount]=desc`),
  `GET /manga/{id}?includes[]=cover_art&includes[]=author`,
  `GET /manga/{id}/feed?translatedLanguage[]={lang}&order[chapter]=asc&limit=500`
  (paged), `GET /at-home/server/{chapterId}`.
- Page images from `{baseUrl}/data/{hash}/{file}` (or `data-saver`). After
  each image fetch from a non-`mangadex.org` host, POST the result to
  `https://api.mangadex.network/report` (url, success, bytes, duration,
  cached from `X-Cache`), as MangaDex requires. On failure, re-request
  `/at-home/server` once and retry.
- Chapters with `externalUrl` (official publisher links) or zero pages are
  shown with an "Opens on the publisher's site" label and open in the
  browser instead of the reader.
- Cover images: `https://uploads.mangadex.org/covers/{id}/{file}.512.jpg`
  through the existing `images` loader (it already caches by URL).

**Storage** (new tables, added through the existing migration path in `db.rs`)
- `manga_progress (manga_id TEXT PRIMARY KEY, chapter_id TEXT, chapter TEXT,
  page INTEGER, title TEXT, cover_url TEXT, updated_at INTEGER)`.
- API responses cached in `api_cache` under `mangadex:` keys (lists 1 h,
  title/feed 6 h; at-home responses not cached).
- Settings: `manga_language` (default `en`), `manga_data_saver` (default off),
  `manga_reader_mode` (`pages` default, or `scroll`).

**UI**
- Sidebar: "Manga" (icon `book-open`) between Calendar and Downloads →
  `Route::Manga`.
- **Manga page**: search box + poster grid (reusing Search's grid). Shows a
  "Continue reading" row from `manga_progress` above the popular listing when
  not searching.
- **Manga title page** (`Route::MangaTitle(id)`): cover, title, authors,
  status, year, tags, description; "Read" / "Continue ch. N"; chapter list
  (number, title, group, date), newest-read marked. Language picker writes
  `manga_language`.
- **Reader** (`Route::MangaReader { manga_id, chapter_id }`). Two modes,
  set by `manga_reader_mode` (user, 2026-11-29: page flipper is the default,
  scrolling is optional):
  - **Pages (default):** one page at a time, fitted to the window (contain),
    centred on a dark background. Next page: click/tap the right half, →,
    Space, PageDown, or scroll wheel down. Previous: left half, ←, PageUp,
    wheel up. Past the last page goes to the next readable chapter (a brief
    "Chapter N" interstitial page), before the first goes to the previous
    chapter's last page. Page counter "3 / 24" in the top bar. Preload the
    next 3 and previous 1 pages; prefetch the next chapter's `at_home` when
    within 3 pages of the end. *(Builder call: left-to-right controls; a
    right-to-left option is a later addition.)*
  - **Scroll (optional):** vertical continuous scroll fitted to width (max
    900 px, centred), lazy pages with ~3 pages of lookahead, next chapter
    prefetched near the end. ↓/↑/Space scroll, ←/→ previous/next chapter.
  - Top bar (both modes): back, "Ch. N — title", page counter (Pages mode),
    prev/next chapter, a Pages/Scroll toggle, and a data-saver toggle. Esc
    goes back. Both toggles write their settings and apply immediately,
    keeping the current page.
  - Progress (chapter + page) saved on every page change (Pages) or
    debounced as the user scrolls (Scroll), and on leave.

## Constraints

- Rust 2024 + GPUI 0.2.2; blocking network off the UI thread (existing
  `background_spawn` pattern); everything builds and tests on Linux, macOS
  and Windows CI.
- `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`,
  `cargo test` must pass.
- Follow existing patterns: `catalog` cache helpers, `images` loader, poster
  and grid components, `theme` tokens, `toast`, `accounts::observe`.

## Workstreams (parallel, separate branches)

1. Recommender + For you page (§1, §2).
2. AniList one-click (§3).
3. Rate from the player (§4).
4. MangaDex manga (§5).

Each stream touches mostly its own files; shared touch points are
`app.rs` (routes), `sidebar.rs`, `db.rs` (migrations) and `Settings`. Merge
order: 3 → 2 → 1 → 4, resolving route/migration conflicts at merge.

## Left to the builder

- Exact constants in the scoring formula may be tuned against a real list;
  keep them as named consts with the rationale in a comment.
- Visual details within the existing theme.
