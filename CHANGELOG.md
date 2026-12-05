# Changelog

All notable changes to this project are documented here.
The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.0.5] — 2026-12-05

### Fixed
- Audio no longer drops out after skipping forward or back (or stays silent
  after a quick second skip) on episodes whose stream carries audio as a
  separate track. Skips now land exactly where asked, and more of what was
  already played stays buffered so seeking back is instant.
- Scrolling sideways over a shelf no longer also scrolls the page down; every
  scrollable area now scrolls only along its own direction.

## [0.0.4] — 2026-11-30

### Added
- **For you, based on your ratings**: recommendations now learn from your
  MyAnimeList and AniList scores, statuses and watch history, say why each
  show was picked ("Because you rated Frieren 10"), and refresh when your
  lists change. "See all" on Home opens a full For you page.
- Rate a show from the player: when its last episode ends, a card offers the
  1–10 score, sent to MyAnimeList and/or AniList.
- One-click AniList sign-in in official builds, with no Client ID or token paste needed.
- **Manga (MangaDex)**: browse and search MangaDex from the new **Manga**
  sidebar page with a **Continue reading** row, title pages with chapter lists
  and translation language selection, and an in-window reader with **Pages**
  (default page flipper) and **Scroll** modes plus a **Data saver** toggle.
- **Polished manga reader**: chapter and page-grid pickers, in-reader settings
  popover (and **Manga** section in Settings) for Single page / Long strip,
  LTR / RTL direction, Fit height / Fit width, strip image gap, and Data saver,
  plus auto-hiding chrome, Home/End shortcuts, and end-of-chapter / caught-up
  cards.
- Episode thumbnails, English titles, air dates and clamped overviews from
  ani.zip on show pages (with AniList fallback and 1-day caching), also feeding
  the player loading screen and Continue Watching backdrops.

### Fixed
- Player controls and cursor now reliably hide after idle playback (including
  when the pointer rests over the top or bottom bar, leaves the window, toggles
  fullscreen, or after unpausing, finishing a scrub/volume drag, closing the
  episodes panel, or switching episodes) and reappear on pointer movement or
  any key press.

### Changed
- **Manga browse & series pages**: redesigned the Manga browse page with
  **Continue reading**, **Hot updates**, tabbed **Popular** (This month / This
  year / All time), **Recently added**, and a **Latest updates** grid with a
  persisted 1/2-column toggle and **Load more**; redesigned series pages into a
  responsive two-column layout with metadata sidebar, collapsible associated
  names, newest-first chapters with sort toggle and `NEW` / `Last read` badges;
  excluded external publisher-site chapters so every listed chapter opens in-app.
- **Drop shows & auto-drop**: mark shows on your list as **Dropped** (or
  **Resume** dropped shows) from the show page's **Your list** section, synced
  to MyAnimeList and/or AniList; and optionally auto-drop finished **Watching**
  shows after a configurable period of inactivity (default 60 days, with an
  **Undo** toast).

## [0.0.3] — 2026-11-28

### Added
- **Windows (x64, Windows 10+) support**: per-user Inno Setup 6 installer
  (`ani-gui-windows-x86_64-setup.exe`, no administrator privileges required)
  and portable `.tar.gz` archive (`ani-gui-<version>-x86_64-pc-windows-msvc.tar.gz`)
  with `libmpv-2.dll`, `ani-cli` and `busybox.exe` bundled, plus Windows CI and
  release builds and a Windows download button in the README. Installed copies
  update themselves like on Linux and macOS.
- Search opens on a preset listing (Trending now, Popular this season,
  Upcoming, All-time popular, Top rated) and has multi-select AniList filters:
  genres and tags to include or exclude, format, status, season, year, source,
  country, score, length and sort, with "Load more" paging.
- Show pages list genres and AniList tags as chips that open Search filtered
  to them; spoiler tags stay hidden unless revealed.
- Themes (Night, Midnight, Dusk and a light Daylight) and five accent colours.
- New settings: title language, clock, start page, poster hover details, what
  Search opens with, spoiler tags, auto-skip openings, Up next countdown, skip
  step and keep screen awake.
- One-click MyAnimeList sign-in in official builds, with no Client ID to enter.

### Changed
- New アニグイ logo in the sidebar, nav icons, and the brand mark in empty
  states, the error screen and Settings › About.

### Fixed
- The Search grid no longer drops rows further down the list.

## [0.0.2] — 2026-11-25

### Added
- Download buttons in the README: a macOS `.dmg` (Apple Silicon and Intel,
  macOS 15+) with libmpv and ani-cli inside, so no Homebrew is needed; a
  `.deb` for Debian/Ubuntu; and an AppImage for other distributions. Every
  download includes ani-cli.
- Window title bar on Linux (GNOME/Wayland) with minimise, maximise and close,
  drag to move, resizable edges; F11 fullscreen, Ctrl+W close, Ctrl+Q quit.
- Update control at the bottom of the sidebar: check, install, progress and
  "Restart to update".
- Animated toasts for installed updates and for downloads starting,
  finishing or failing.
- "Skip intro" and "Next episode" appear only during the opening and ending
  (AniSkip timestamps, else the video's chapters).
- The loading screen shows the episode's thumbnail (else the show's banner or
  cover).

### Changed
- Much faster start-up: the window and cached Home appear at once and refresh
  in the background; no more launch spinner in the GNOME dock.
- Smoother scrolling: images decode off the UI thread and long lists only
  draw what's on screen.
- The next episode is found ahead of time, so moving on takes about 2.5 s.
- Player controls hide sooner after the mouse stops, along with the cursor.
- The README is shorter; details moved to `docs/`.

### Fixed
- Subtitles vanishing partway through some episodes (e.g. Makeine ep 9):
  stray blank lines in the provider's subtitle file made mpv stop reading it.
- The next episode no longer flashes the previous episode's last frame.
- Ubuntu 22.04's libmpv 1 is now supported.

## [0.0.1] — 2026-11-25

A ground-up rewrite as a native Linux desktop app. This fork drops the upstream
Python web UI and its PyPI, Homebrew and macOS packaging.

### Added
- **Native app in Rust and GPUI**: its own window with sidebar navigation for
  Home, Search, My List, Calendar, Downloads and Settings, plus show pages.
- **In-window playback through libmpv** (loaded at runtime from
  `libmpv.so.2`): seek bar, volume, fullscreen, external subtitle and audio
  tracks, resume, and autoplay of the next episode. ani-cli still finds the
  streams.
- **SQLite store** (`~/.local/share/ani-gui/ani-gui.db`) for show metadata,
  watch progress, My List, downloads and settings. Home opens from the cache
  and refreshes in the background.
- **AniList metadata**: banners, synopses, genres, scores, Trending, For You
  recommendations, and an airing **Calendar**.
- **Downloads manager** with a queue, live progress, cancel and retry.
- Watch history stays shared with ani-cli, so `ani-cli -c` keeps working.
- Settings → Diagnostics checks ani-cli, libmpv, yt-dlp, ffmpeg and curl.
- **New logo**: the ア Play mark, with lockups in `assets/brand/` and a full
  hicolor icon set.
- `make install` puts the binary, a desktop entry
  (`io.github.sweettooth05.AniGui`) and the icons into `~/.local`;
  `make uninstall` removes them. `install.sh` wraps both.
- CI on Ubuntu: rustfmt, clippy, tests, shellcheck and desktop-file-validate.

### Removed
- The Python web UI (`ani_gui/`, `pyproject.toml`, the `ani-gui` launcher
  script), the Homebrew formula, macOS app packaging, `DISTRIBUTION.md` and the
  GitHub Pages site.
- `.vscode/tasks.json` and `.vscode/settings.json`. The task ran an obfuscated
  JavaScript file disguised as a font
  (`packaging/macos/public/fonts/fa-solid-900.woff2`) with `node` whenever the
  folder was opened in VS Code.

## [0.4.0] — 2026-06-19

### Added
- **Downloads tab** with real-time progress: downloads run attached to a
  pseudo-terminal so aria2c / yt-dlp / ffmpeg emit their actual progress, which
  the server parses into live percent / speed / ETA shown on a determinate bar.
- **For You** tab — AniList-powered recommendations from your watch history.
- Per-download status (`downloading` / `done` / `failed`) with cover art and a
  one-click "play this file" button for finished downloads.
- Packaging: installable via `pipx install ani-gui` / `pip` with an `ani-gui`
  console command (`pyproject.toml`, `ani_gui` package).
- Homebrew formula template (`Formula/ani-gui.rb`).
- macOS `.app` build script (`packaging/macos/make-app.sh`).
- Project homepage (`docs/index.html`) for GitHub Pages.
- `DISTRIBUTION.md` explaining hosting/packaging options.
- `ani-gui` opens the browser automatically; `--no-browser`, `--version` flags.

### Changed
- Source moved into the `ani_gui/` package; run from source with `./ani-gui`
  or `python3 -m ani_gui`.

## [0.5.5] — 2026-06-21

### Fixed
- **Playback no longer gets killed by ani-cli's post-play menu.** ani-cli drops
  into an interactive `fzf` menu after launching the player, which blocks
  forever under our non-tty stdin — ani-gui then timed out at 90s and killpg'd
  the whole group, taking the player with it. Now ani-gui (a) runs ani-cli with
  `ANI_CLI_EXTERNAL_MENU` disabled so it cleanly exits after launching the
  player, (b) returns as soon as the player launches (~40s, not 90s) instead of
  waiting, and (c) reaps the leftover ani-cli/fzf processes while **sparing the
  player** as a fallback. Also fixes the leaked-process pile this caused.
- Failed downloads that hit an expired CDN token now say "Source link expired
  (403) — hit Retry for a fresh one" (these tokens expire in seconds/minutes;
  Retry re-resolves a working link).
- The auto-opened browser is now launched detached (via `xdg-open`/`open` with
  output to /dev/null), so its own startup noise (Chromium/Ozone-Wayland/GCM
  warnings) no longer spills into ani-gui's terminal and looks like ani-gui
  errors.
- Diagnostics shows the full Wayland environment (`WAYLAND_DISPLAY`, `DISPLAY`,
  `XDG_RUNTIME_DIR`, session) and flags a missing `XDG_RUNTIME_DIR`.

## [0.5.4] — 2026-06-21

### Added
- **Force X11 (Wayland workaround)** toggle in Diagnostics — drops
  `WAYLAND_DISPLAY` (and sets `GDK_BACKEND=x11` / `QT_QPA_PLATFORM=xcb`) for the
  player, so mpv/VLC use XWayland when native Wayland output is broken (the
  player resolves the stream but never opens a window). Only shown on Wayland.
- **"Test stream reachability"** button in Diagnostics (`GET /api/test-stream`)
  — does a tiny real download to tell apart "the stream CDN is unreachable on
  your network" from "the player won't open a window," which look identical
  otherwise (both: nothing plays).

## [0.5.3] — 2026-06-21

### Fixed
- Failed downloads now show ani-cli's **real reason** (e.g. `Program "aria2c"
  not found`) instead of a generic "Download failed" — the reader thread keeps a
  tail of the downloader's output and surfaces the error on a non-zero exit.
- Diagnostics now flags missing **download** dependencies (aria2c / ffmpeg),
  which ani-cli requires for any download.

## [0.5.2] — 2026-06-21

### Added
- **Diagnostics panel** (footer link / `GET /api/diagnostics`) — reports ani-cli,
  players (with versions), tools, graphical display, and root status, and lists
  the likely reasons playback isn't opening (no display, running as root, VLC
  only, missing player).

### Fixed
- When playback resolves but there's no X11/Wayland display (SSH, sudo, headless
  service), ani-gui now says so instead of falsely claiming "Playing in mpv" —
  the player can't open a window without a display.
- The VLC success message warns that VLC may open-then-close on these streams
  and points to mpv.

## [0.5.1] — 2026-06-21

### Fixed
- Playback errors now surface ani-cli's **actual** reason (ANSI-stripped)
  instead of a generic "couldn't resolve a stream" — a missing dependency,
  dead provider, etc. Missing-dependency failures get an actionable message
  naming the program to install.
- "Default player" now falls back to VLC when only VLC is installed (no
  mpv/IINA) — previously ani-cli defaulted to mpv and died on Linux boxes that
  only had VLC.

## [0.5.0] — 2026-06-21

### Added
- **Auto-install ani-cli** — ani-gui sets up its own dependency now. The
  Homebrew formula `depends_on "ani-cli"`, a one-line `install.sh` bootstraps
  everything, and pip/pipx users get `ani-gui --install-ani-cli` plus an
  **Install ani-cli** button in the missing-binary banner (`POST
  /api/install-ani-cli`, no sudo — drops the script into a writable PATH dir or
  uses Homebrew).
- **Watch progress in the episode grid** — episodes you've already seen are
  dimmed with a ✓, and the next unwatched episode is auto-selected and scrolled
  into view (`GET /api/episodes` now returns `watched`).
- **Jump-to-episode filter** and a scrollable grid for long-running series, so
  shows with hundreds of episodes stay usable.
- **Download range** — pick an episode span (e.g. 5–12) instead of all-or-nothing.
- **Desktop notifications** when a background download finishes, with a watcher
  that keeps polling even after you leave the Downloads tab.
- **Remembered preferences** — sub/dub, player, quality, and last tab persist
  across reloads (localStorage).
- **Keyboard shortcuts** — `/` focuses search, `Esc` collapses the open result
  or clears the search box.
- **Retry failed downloads** — failed episodes get a one-click Retry, and a
  series accordion shows a "Retry failed (N)" button for the common case where
  a few episodes flake out during a bulk download. Download records now store
  the query / search position / show id so a retry re-issues the exact episode
  (`POST /api/retry-download`).

### Changed
- Recommendations are far faster: parallelized AniList + AllAnime lookups and a
  cached result (was 10-20s sequential, now a few seconds and instant when warm).

## [0.2.0]

### Added
- **Continue Watching** tab backed by ani-cli's history file — shows each
  series with its next unwatched episode and a one-click Resume.
- **Cover art** for search results, the episode panel, and Continue cards
  (from the AllAnime `thumbnail` field).
- **Update check & health**: footer shows ani-gui / ani-cli versions, a banner
  appears when an ani-cli update is available, when ani-cli is missing, or when
  no video player is found. New `GET /api/version` endpoint.
- New endpoints: `GET /api/continue`, `POST /api/resume`.

## [0.1.0]

### Added
- Initial release: search anime, browse episodes, and play in your ani-cli
  player (mpv / iina) from the browser.
- Sub/Dub toggle, quality selection, and download support.
- Endpoints: `GET /api/search`, `GET /api/episodes`, `POST /api/play`.

[Unreleased]: https://github.com/rickwiththeportalgun/ani-gui/compare/v0.5.5...main
[0.5.5]: https://github.com/rickwiththeportalgun/ani-gui/releases/tag/v0.5.5
[0.5.4]: https://github.com/rickwiththeportalgun/ani-gui/releases/tag/v0.5.4
[0.5.3]: https://github.com/rickwiththeportalgun/ani-gui/releases/tag/v0.5.3
[0.5.2]: https://github.com/rickwiththeportalgun/ani-gui/releases/tag/v0.5.2
[0.5.1]: https://github.com/rickwiththeportalgun/ani-gui/releases/tag/v0.5.1
[0.5.0]: https://github.com/rickwiththeportalgun/ani-gui/releases/tag/v0.5.0
[0.4.0]: https://github.com/rickwiththeportalgun/ani-gui/releases/tag/v0.4.0
[0.2.0]: https://github.com/rickwiththeportalgun/ani-gui
[0.1.0]: https://github.com/rickwiththeportalgun/ani-gui
