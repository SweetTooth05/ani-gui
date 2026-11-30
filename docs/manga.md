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

## Reading styles and preferences

Open **Settings** in the reader's top bar (or the **Manga** section in the main
Settings page) to customise the reader. Changes apply immediately and are saved
for future chapters:

- **Reading style:**
  - **Single page (default):** shows one page at a time on a near-black
    background. Stepping past the last page shows an end-of-chapter card with
    **Next chapter** (or **"You're all caught up!"** with **Back to series** on
    the latest chapter); stepping before the first page opens the previous
    chapter's last page. Nearby pages and the next chapter's page server are
    preloaded in the background.
  - **Long strip:** a vertical continuous strip of pages centred on a
    near-black background, with **Prev chapter** / **Next chapter** controls and
    an end-of-chapter card at the bottom. Pages load lazily ahead of the
    viewport and the next chapter is prefetched near the end.
- **Reading direction:** **Left to right (default)** or **Right to left**. In
  Single page mode, Right to left swaps the `←`/`→` keys and the left/right
  click thirds so clicking the left third advances to the next page.
- **Image fit:** **Fit height (default)** scales each page to fit the window
  height; **Fit width** fills the viewport width (and allows vertical scrolling
  of tall pages in Single page mode).
- **Gap between images:** toggles vertical spacing between consecutive pages in
  Long strip mode (on by default; turn off for seamless webtoons).
- **Data saver:** requests MangaDex's smaller compressed page images and
  reloads the current chapter in place without losing your page.

## Top bar, pickers and chrome auto-hide

The reader's top bar includes a back-to-series link showing the series title, a
**Chapter picker** button showing the current chapter (`Ch. 12 — Title`) to jump
to any readable chapter, **Prev** / **Next** chapter buttons, a **Page picker**
dialog with a numbered page grid in Single page mode, and the **Settings**
popover.

While reading, the top bar hides automatically after ~3 seconds without pointer
movement and reappears on pointer movement or any key press. In Single page
mode, clicking the middle third of the page also toggles the top bar.

## Reader controls

### Single page mode (default)

| Input | Action |
|---|---|
| Click right third (left third in RTL) / `→` (`←` in RTL) / `Space` / `PageDown` / wheel down (Fit height) | Next page (or end-of-chapter card / next chapter) |
| Click left third (right third in RTL) / `←` (`→` in RTL) / `PageUp` / wheel up (Fit height) | Previous page (or previous chapter's last page) |
| Click middle third | Toggle the top bar |
| `↓` / `↑` | Scroll vertically when **Fit width** is active |
| `Home` / `End` | Jump to the first / last page of the chapter |
| `Esc` | Close open picker/popover, then save progress and leave the reader |

### Long strip mode

| Input | Action |
|---|---|
| `↓` / `Space` / `PageDown` | Scroll down (90% of viewport) |
| `↑` / `PageUp` | Scroll up (90% of viewport) |
| `Home` / `End` | Scroll to the top / bottom of the chapter |
| `→` / `←` | Next / previous readable chapter (swapped in RTL) |
| `Esc` | Close open picker/popover, then save progress and leave the reader |

## Languages, data saver and in-app chapters

- **Languages:** pick a chapter translation language on any manga title page
  (`en`, `ja`, `es-la`, `pt-br`, `fr`, `de`, `it`, `ru`, `id`, `vi`, `zh`,
  `ko`). Your choice is remembered and used for browse sections and chapter
  lists.
- **Data saver:** toggle **Data saver** in the reader's settings popover (or Settings → Manga) to use
  MangaDex's smaller compressed page images. Switching reloads the current
  chapter in place without losing your page.
- **In-app only:** ani-gui excludes external publisher-site chapters, empty
  chapters and future-scheduled chapters (`includeExternalUrl=0`,
  `includeEmptyPages=0`, `includeFuturePublishAt=0`) and filters unreadable
  chapters defensively, so the Manga section never opens an external browser.
- **Progress:** your current chapter and page are saved locally in SQLite on
  every page turn (Single page), shortly after scrolling stops (Long strip),
  and when leaving the reader or quitting the app.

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
