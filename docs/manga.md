# Reading manga

ani-gui includes a built-in manga browser and reader powered by
[MangaDex](https://mangadex.org/). Open **Manga** in the sidebar to browse
popular titles, search MangaDex, and pick up where you left off from the
**Continue reading** row.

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

## Languages, data saver and publisher chapters

- **Languages:** pick a chapter translation language on any manga title page
  (`en`, `ja`, `es-la`, `pt-br`, `fr`, `de`, `it`, `ru`, `id`, `vi`, `zh`,
  `ko`). Your choice is remembered.
- **Data saver:** toggle **Data saver** in the reader's top bar to use
  MangaDex's smaller compressed page images. Switching reloads the current
  chapter in place without losing your page.
- **Publisher chapters:** chapters hosted externally by an official publisher
  are marked *Opens on the publisher's site* and open in your web browser
  (`https://` links only) instead of the reader. Prev/next chapter navigation
  skips unreadable chapters automatically.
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
