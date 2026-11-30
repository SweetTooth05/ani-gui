# Reading manga

ani-gui includes a built-in manga browser and reader powered by
[MangaDex](https://mangadex.org/). Open **Manga** in the sidebar to browse
MangaDex, search titles, and read every listed chapter inside the app.

## Browsing and series pages

- **Browse page:** keep the search bar on top to jump straight to MangaDex
  search results. Without a query, the page shows:
  1. **Continue reading** — titles with saved local progress (click the cover
     or title for the series page, or click `Ch. N` to resume in the reader).
  2. **Hot updates** — popular titles that recently received new chapters.
  3. **Popular** — switchable between **This month**, **This year**, and
     **All time**.
  4. **Recently added** — newly added titles with available chapters.
  5. **Latest updates** — newest chapter releases with a persisted **1 column /
     2 columns** layout toggle and **Load more** paging. Clicking a chapter
     label opens it directly in the reader.
- **Series page:** responsive two-column layout with the cover and metadata
  sidebar (authors, tags, type derived from original language, status, release
  year, and content rating) alongside the title, collapsible **Associated
  names**, expandable description, **Read from start** / **Continue** buttons,
  and a chapter list defaulting to newest first with a **Newest / Oldest** sort
  toggle, `NEW` and `Last read` badges, and **Show all chapters**.

## Reading modes

You can switch between **Pages** and **Scroll** from the reader's top bar at
any time; your choice is saved and you stay on the current page.

- **Pages (default):** shows one page at a time, fitted to the window on a dark
  background. Stepping past the last page shows a brief next-chapter screen
  before moving on; stepping before the first page opens the previous chapter's
  last page. Nearby pages and the next chapter's page server are preloaded in
  the background.
- **Scroll (optional):** a vertical continuous strip fitted to the window width
  (up to 900 px, centred). Pages load lazily ahead of the viewport and the next
  chapter is prefetched near the end.

## Reader controls

### Pages mode (default)

| Input | Action |
|---|---|
| Click right half / `→` / `Space` / `PageDown` / wheel down | Next page (or next chapter past the end) |
| Click left half / `←` / `PageUp` / wheel up | Previous page (or previous chapter's last page) |
| `Esc` | Save progress and leave the reader |

### Scroll mode

| Input | Action |
|---|---|
| `↓` / `Space` / `PageDown` | Scroll down (90% of viewport) |
| `↑` / `PageUp` | Scroll up (90% of viewport) |
| `→` / `←` | Next / previous readable chapter |
| `Esc` | Save progress and leave the reader |

## Languages, data saver and in-app chapters

- **Languages:** pick a chapter translation language on any manga title page
  (`en`, `ja`, `es-la`, `pt-br`, `fr`, `de`, `it`, `ru`, `id`, `vi`, `zh`,
  `ko`). Your choice is remembered and used for browse sections and chapter
  lists.
- **Data saver:** toggle **Data saver** in the reader's top bar to use
  MangaDex's smaller compressed page images. Switching reloads the current
  chapter in place without losing your page.
- **In-app only:** ani-gui excludes external publisher-site chapters, empty
  chapters and future-scheduled chapters (`includeExternalUrl=0`,
  `includeEmptyPages=0`, `includeFuturePublishAt=0`) and filters unreadable
  chapters defensively, so the Manga section never opens an external browser.
- **Progress:** your current chapter and page are saved locally in SQLite on
  every page turn (Pages), shortly after scrolling stops (Scroll), and when
  leaving the reader or quitting the app.

## MangaDex guidelines, limits and content rating

ani-gui follows MangaDex's API requirements:

- Identifies itself with `User-Agent: ani-gui/<version>`.
- Rate-limits requests to at most 4 API calls per second and 40 `/at-home/server`
  calls per minute, and honours `Retry-After` / `X-RateLimit-Retry-After` on
  HTTP 429 responses.
- Reports image fetches served by third-party MangaDex@Home nodes (hosts outside
  `mangadex.org`) to `https://api.mangadex.network/report` with URL, success,
  bytes, duration and cache status.
- Requests only `safe` and `suggestive` content ratings on all listings,
  searches and feeds — adult (`erotica` and `pornographic`) content is never
  requested or displayed.
