//! Manga reader supporting Single page mode (default, one page at a time) and
//! Long strip mode (continuous vertical strip), with chapter/page pickers,
//! direction/fit/gap/data-saver preferences, end-of-chapter cards, and
//! auto-hiding chrome.

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{
    AnyElement, App, Bounds, Context, FocusHandle, FontWeight, IntoElement, KeyBinding,
    MouseButton, MouseMoveEvent, MouseUpEvent, ObjectFit, Pixels, RenderImage, ScrollDelta,
    ScrollHandle, ScrollStrategy, ScrollWheelEvent, Task, UniformListScrollHandle, WeakEntity,
    Window, actions, canvas, div, img, point, prelude::*, px, relative, rgb, uniform_list,
};

use crate::app::{AppState, Root};
use crate::db::{self, lock};
use crate::images;
use crate::manga;
use crate::mangadex::{self, AtHome, Chapter, RetryAction};
use crate::model::{ImageFit, MangaProgress, ReaderMode, ReadingDirection};
use crate::paths;
use crate::ui::components::button::{ButtonKind, button};
use crate::ui::components::icon::icon;
use crate::ui::components::image::shimmer;
use crate::ui::components::scroll::AxisLocked;
use crate::ui::manga_title::format_chapter_heading;
use crate::ui::theme;

actions!(
    manga_reader,
    [
        RightKey,
        LeftKey,
        SpaceKey,
        PageDownKey,
        PageUpKey,
        ScrollDownKey,
        ScrollUpKey,
        HomeKey,
        EndKey,
        EscapeKey,
    ]
);

const CONTEXT: &str = "MangaReader";
const TOP_BAR_H: f32 = 54.;
const SCROLL_PAGE_GAP: f32 = 12.;
const SCROLL_TOP_PAD: f32 = TOP_BAR_H + 16.;
const DEFAULT_ASPECT: f32 = 1.42;
/// The on-disk page cache is trimmed to this, oldest files first.
const PAGE_CACHE_MAX_BYTES: u64 = 512 * 1024 * 1024;
const SCROLL_SAVE_DEBOUNCE: Duration = Duration::from_secs(1);
const WHEEL_COOLDOWN: Duration = Duration::from_millis(140);
const WHEEL_PIXEL_THRESHOLD: f32 = 40.;
/// Idle delay without pointer movement before the top bar hides while reading.
const CHROME_HIDE_AFTER: Duration = Duration::from_secs(3);
/// Minimum pointer travel (logical pixels) to count as intentional movement.
const POINTER_JITTER_PX: f32 = 4.0;
/// Near-black stage background behind manga pages regardless of app theme.
const STAGE_BG: u32 = 0x0b0b0d;
/// Columns in the Page picker grid dialog.
const PAGE_GRID_COLUMNS: usize = 6;
const PAGE_GRID_ROWS_SHOWN: usize = 7;
const PAGE_GRID_ROW_H: f32 = 46.;
const CHAPTER_ROW_H: f32 = 52.;
const CHAPTER_ROWS_SHOWN: usize = 8;

pub fn bind_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("right", RightKey, Some(CONTEXT)),
        KeyBinding::new("left", LeftKey, Some(CONTEXT)),
        KeyBinding::new("space", SpaceKey, Some(CONTEXT)),
        KeyBinding::new("pagedown", PageDownKey, Some(CONTEXT)),
        KeyBinding::new("pageup", PageUpKey, Some(CONTEXT)),
        KeyBinding::new("down", ScrollDownKey, Some(CONTEXT)),
        KeyBinding::new("up", ScrollUpKey, Some(CONTEXT)),
        KeyBinding::new("home", HomeKey, Some(CONTEXT)),
        KeyBinding::new("end", EndKey, Some(CONTEXT)),
        KeyBinding::new("escape", EscapeKey, Some(CONTEXT)),
    ]);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PagePos {
    pub(crate) page: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Step {
    Page(u32),
    Interstitial,
    NextChapter,
    PrevChapterLast,
    Stay,
}

/// Computes the next reader position in Pages mode.
///
/// Pages are indexed `0..pages`; `PagePos { page: pages }` represents the
/// end-of-chapter interstitial before advancing to the next readable chapter.
pub(crate) fn step(pos: PagePos, delta: i32, pages: u32, has_prev: bool, has_next: bool) -> Step {
    if delta == 0 {
        return Step::Stay;
    }
    if pages == 0 {
        return if delta > 0 && has_next {
            Step::NextChapter
        } else if delta < 0 && has_prev {
            Step::PrevChapterLast
        } else {
            Step::Stay
        };
    }
    if delta > 0 {
        if pos.page >= pages {
            if has_next {
                Step::NextChapter
            } else {
                Step::Stay
            }
        } else {
            let next = i64::from(pos.page) + i64::from(delta);
            if next < i64::from(pages) {
                Step::Page(next as u32)
            } else if has_next {
                Step::Interstitial
            } else {
                Step::Stay
            }
        }
    } else if pos.page >= pages {
        let back = (i64::from(pages) + i64::from(delta)).max(0) as u32;
        Step::Page(back.min(pages - 1))
    } else {
        let next = i64::from(pos.page) + i64::from(delta);
        if next >= 0 {
            Step::Page(next as u32)
        } else if has_prev {
            Step::PrevChapterLast
        } else {
            Step::Stay
        }
    }
}

/// Like [`step`], but stepping forward past the last page also opens the
/// end-of-chapter interstitial when there is no next chapter so the reader can
/// show the "You're all caught up!" card.
pub(crate) fn step_with_end_card(
    pos: PagePos,
    delta: i32,
    pages: u32,
    has_prev: bool,
    has_next: bool,
) -> Step {
    match step(pos, delta, pages, has_prev, has_next) {
        Step::Stay if delta > 0 && pages > 0 && pos.page < pages && !has_next => Step::Interstitial,
        other => other,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ArrowKey {
    Left,
    Right,
}

/// Maps a horizontal arrow key to a logical step delta (`+1` forward, `-1`
/// backward), swapping direction in right-to-left mode.
pub(crate) fn arrow_step_delta(key: ArrowKey, direction: ReadingDirection) -> i32 {
    match (key, direction) {
        (ArrowKey::Right, ReadingDirection::Ltr) | (ArrowKey::Left, ReadingDirection::Rtl) => 1,
        (ArrowKey::Left, ReadingDirection::Ltr) | (ArrowKey::Right, ReadingDirection::Rtl) => -1,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StageClick {
    Prev,
    ToggleChrome,
    Next,
}

/// Maps a click x-coordinate on the Single page stage to Prev / ToggleChrome /
/// Next using thirds: the middle third toggles the top bar, while the left and
/// right thirds navigate according to `direction`.
pub(crate) fn stage_click_action(
    x: f32,
    stage_x: f32,
    stage_w: f32,
    direction: ReadingDirection,
) -> StageClick {
    if stage_w <= 0.0 {
        return StageClick::ToggleChrome;
    }
    let rel = (x - stage_x) / stage_w;
    if rel < 1.0 / 3.0 {
        match direction {
            ReadingDirection::Ltr => StageClick::Prev,
            ReadingDirection::Rtl => StageClick::Next,
        }
    } else if rel > 2.0 / 3.0 {
        match direction {
            ReadingDirection::Ltr => StageClick::Next,
            ReadingDirection::Rtl => StageClick::Prev,
        }
    } else {
        StageClick::ToggleChrome
    }
}

/// End-of-chapter state shown after the last page (Single page) or at the
/// bottom of Long strip.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum EndOfChapter {
    NextChapter {
        heading: String,
        next_heading: String,
        next_title: Option<String>,
    },
    CaughtUp {
        heading: String,
    },
}

pub(crate) fn format_end_of_chapter(chapter: Option<&Chapter>) -> String {
    match chapter {
        Some(ch) => match ch
            .chapter
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(n) => format!("End of Ch. {n}"),
            None => "End of Oneshot".into(),
        },
        None => "End of chapter".into(),
    }
}

pub(crate) fn end_of_chapter_state(chapters: &[Chapter], current_id: &str) -> EndOfChapter {
    let current = chapters.iter().find(|c| c.id == current_id);
    let heading = format_end_of_chapter(current);
    let (_, next_id) = neighbours(chapters, current_id);
    let Some(next_id) = next_id else {
        return EndOfChapter::CaughtUp { heading };
    };
    let next_ch = chapters.iter().find(|c| c.id == next_id);
    let next_heading = next_ch
        .and_then(|c| c.chapter.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|n| format!("Ch. {n}"))
        .unwrap_or_else(|| "Next chapter".into());
    let next_title = next_ch
        .and_then(|c| c.title.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    EndOfChapter::NextChapter {
        heading,
        next_heading,
        next_title,
    }
}

/// Splits `0..page_count` into fixed-width row ranges for the Page picker grid.
pub(crate) fn page_grid_rows(page_count: u32, columns: usize) -> Vec<Range<u32>> {
    let cols = columns.max(1) as u32;
    let mut rows = Vec::new();
    let mut start = 0;
    while start < page_count {
        let end = start.saturating_add(cols).min(page_count);
        rows.push(start..end);
        start = end;
    }
    rows
}

pub(crate) fn page_grid_row_for(page: u32, columns: usize) -> usize {
    (page as usize) / columns.max(1)
}

/// Computes `(width, height)` for a page in Long strip mode according to
/// `ImageFit`.
pub(crate) fn scroll_page_size(
    viewport_w: f32,
    viewport_h: f32,
    aspect: f32,
    fit: ImageFit,
) -> (f32, f32) {
    let aspect = aspect.clamp(0.4, 4.0);
    let max_w = (viewport_w - 32.0).max(240.0);
    match fit {
        ImageFit::Width => {
            let w = max_w;
            let h = (w * aspect).max(200.0);
            (w, h)
        }
        ImageFit::Height => {
            let target_h = (viewport_h - 32.0).max(320.0);
            let w = (target_h / aspect).min(max_w).max(240.0);
            let h = (w * aspect).max(200.0);
            (w, h)
        }
    }
}

pub(crate) fn pointer_moved_enough(prev: Option<(f32, f32)>, cur: (f32, f32)) -> bool {
    let Some((px, py)) = prev else {
        return true;
    };
    let dx = cur.0 - px;
    let dy = cur.1 - py;
    dx * dx + dy * dy >= POINTER_JITTER_PX * POINTER_JITTER_PX
}

pub(crate) fn should_auto_hide_chrome(
    ready: bool,
    has_pages: bool,
    is_interstitial: bool,
    overlay_open: bool,
    top_bar_hovered: bool,
) -> bool {
    ready && has_pages && !is_interstitial && !overlay_open && !top_bar_hovered
}

/// Returns `(prev_readable_id, next_readable_id)` around `current`, skipping
/// external or zero-page chapters.
pub(crate) fn neighbours(chapters: &[Chapter], current: &str) -> (Option<String>, Option<String>) {
    let Some(idx) = chapters.iter().position(|c| c.id == current) else {
        return (None, None);
    };
    let current = &chapters[idx];
    // The feed lists each chapter once per scanlation group: skip other
    // groups' copies of this chapter, and among the copies of the neighbouring
    // chapter prefer the group being read.
    let other =
        |c: &&Chapter| c.readable() && (current.chapter.is_none() || c.chapter != current.chapter);
    let pick = |mut it: Box<dyn Iterator<Item = &Chapter> + '_>| -> Option<String> {
        let first = it.next()?;
        let same_group = std::iter::once(first)
            .chain(it.take_while(|c| c.chapter == first.chapter))
            .find(|c| c.group == current.group);
        Some(same_group.unwrap_or(first).id.clone())
    };
    let prev = pick(Box::new(chapters[..idx].iter().rev().filter(other)));
    let next = pick(Box::new(chapters[idx + 1..].iter().filter(other)));
    (prev, next)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StartTarget {
    /// Start at page 0 (or restored progress page if matching initial chapter).
    FirstOrResume,
    /// Start at a specific 0-based page index (clamped).
    Page(u32),
    /// Start at the last page of the chapter (used when stepping back from next).
    Last,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ActiveOverlay {
    None,
    Chapters,
    Pages,
    Settings,
}

enum ChapterState {
    Loading,
    Ready(AtHome),
    Failed(String),
}

enum PageState {
    Loading,
    Loaded {
        image: Arc<RenderImage>,
        aspect: f32,
    },
    Failed,
}

pub struct MangaReader {
    manga_id: String,
    chapter_id: String,
    root: WeakEntity<Root>,
    focus: FocusHandle,
    needs_focus: bool,
    mode: ReaderMode,
    direction: ReadingDirection,
    image_fit: ImageFit,
    strip_gap: bool,
    data_saver: bool,
    language: String,
    cache_dir: PathBuf,
    manga_title: String,
    cover_url: Option<String>,
    chapters: Vec<Chapter>,
    chapter_state: ChapterState,
    /// Current 0-based page index; `== page_count()` indicates the end-of-chapter card.
    page: u32,
    start_target: StartTarget,
    pages: HashMap<u32, PageState>,
    page_attempts: HashMap<u32, u32>,
    waiting_refresh: HashSet<u32>,
    refreshing_server: bool,
    last_aspect: f32,
    /// Generation counter incremented on chapter or quality switches to drop
    /// stale async completions.
    generation: u64,
    /// Cached `/at-home/server` response for the next readable chapter.
    prefetched_next: Option<(String, AtHome)>,
    prefetching_chapter: Option<String>,
    scroll: ScrollHandle,
    page_scroll: ScrollHandle,
    pending_scroll_to_page: Option<u32>,
    stage_bounds: Bounds<Pixels>,
    wheel_accum_y: f32,
    last_wheel_step: Option<Instant>,
    retired_images: Vec<Arc<RenderImage>>,
    overlay: ActiveOverlay,
    chapter_picker_scroll: UniformListScrollHandle,
    page_picker_scroll: UniformListScrollHandle,
    chrome_visible: bool,
    top_bar_hovered: bool,
    last_pointer: Option<(f32, f32)>,
    chrome_hide_at: Instant,
    chrome_hide_task: Option<Task<()>>,
    /// Title and chapter list have arrived; until then progress isn't saved
    /// (it would carry a placeholder title and no chapter number).
    metadata_loaded: bool,
    meta_task: Option<Task<()>>,
    chapter_task: Option<Task<()>>,
    refresh_task: Option<Task<()>>,
    prefetch_task: Option<Task<()>>,
    scroll_save_task: Option<Task<()>>,
    last_saved: Option<(String, u32)>,
}

impl MangaReader {
    pub fn new(
        manga_id: String,
        chapter_id: String,
        root: WeakEntity<Root>,
        cx: &mut Context<Self>,
    ) -> Self {
        let (mode, direction, image_fit, strip_gap, data_saver, language, cache_dir) =
            match cx.try_global::<AppState>() {
                Some(s) => (
                    s.settings.manga_reader_mode,
                    s.settings.manga_reading_direction,
                    s.settings.manga_image_fit,
                    s.settings.manga_strip_gap,
                    s.settings.manga_data_saver,
                    s.settings.manga_language.clone(),
                    s.cache_dir.join("manga_pages"),
                ),
                None => (
                    ReaderMode::Pages,
                    ReadingDirection::Ltr,
                    ImageFit::Height,
                    true,
                    false,
                    "en".to_string(),
                    paths::cache_dir().join("manga_pages"),
                ),
            };
        let mut reader = MangaReader {
            manga_id,
            chapter_id: chapter_id.clone(),
            root,
            focus: cx.focus_handle(),
            needs_focus: true,
            mode,
            direction,
            image_fit,
            strip_gap,
            data_saver,
            language,
            cache_dir,
            manga_title: String::new(),
            cover_url: None,
            chapters: Vec::new(),
            chapter_state: ChapterState::Loading,
            page: 0,
            start_target: StartTarget::FirstOrResume,
            pages: HashMap::new(),
            page_attempts: HashMap::new(),
            waiting_refresh: HashSet::new(),
            refreshing_server: false,
            last_aspect: DEFAULT_ASPECT,
            generation: 0,
            prefetched_next: None,
            prefetching_chapter: None,
            scroll: ScrollHandle::new(),
            page_scroll: ScrollHandle::new(),
            pending_scroll_to_page: None,
            stage_bounds: Bounds::default(),
            wheel_accum_y: 0.0,
            last_wheel_step: None,
            retired_images: Vec::new(),
            overlay: ActiveOverlay::None,
            chapter_picker_scroll: UniformListScrollHandle::new(),
            page_picker_scroll: UniformListScrollHandle::new(),
            chrome_visible: true,
            top_bar_hovered: false,
            last_pointer: None,
            chrome_hide_at: Instant::now() + CHROME_HIDE_AFTER,
            chrome_hide_task: None,
            meta_task: None,
            chapter_task: None,
            refresh_task: None,
            prefetch_task: None,
            scroll_save_task: None,
            last_saved: None,
            metadata_loaded: false,
        };
        // Read saved progress first (a local lookup), so the chapter opens on
        // the saved page however the network requests below race.
        let saved = cx
            .try_global::<AppState>()
            .and_then(|s| lock(&s.db).manga_progress(&reader.manga_id).ok().flatten());
        let target = match saved {
            Some(p) => {
                reader.manga_title = p.title;
                reader.cover_url = p.cover_url;
                if p.chapter_id == chapter_id && p.page > 0 {
                    StartTarget::Page(p.page)
                } else {
                    StartTarget::FirstOrResume
                }
            }
            None => StartTarget::FirstOrResume,
        };
        cx.on_release(Self::release).detach();
        if let Some(s) = cx.try_global::<AppState>() {
            let dir = s.cache_dir.join("manga_pages");
            cx.background_spawn(async move { images::prune_dir(&dir, PAGE_CACHE_MAX_BYTES) })
                .detach();
        }
        reader.load_metadata(cx);
        reader.open_chapter(chapter_id, target, cx);
        reader
    }

    fn load_metadata(&mut self, cx: &mut Context<Self>) {
        let db = cx.try_global::<AppState>().map(|s| s.db.clone());
        let manga_id = self.manga_id.clone();
        let lang = self.language.clone();
        self.meta_task = Some(cx.spawn(async move |this, cx| {
            let fetched = cx
                .background_spawn(async move {
                    let title = match &db {
                        Some(db) => manga::title(db, &manga_id).ok(),
                        None => mangadex::manga(&manga_id).ok(),
                    };
                    let chapters = match &db {
                        Some(db) => manga::chapters(db, &manga_id, &lang).unwrap_or_default(),
                        None => mangadex::feed(&manga_id, &lang).unwrap_or_default(),
                    };
                    (title, chapters)
                })
                .await;
            this.update(cx, |reader, cx| {
                reader.meta_task = None;
                let (title, chapters) = fetched;
                match title {
                    Some(m) => {
                        reader.manga_title = m.title;
                        reader.cover_url = m.cover_url;
                    }
                    None if reader.manga_title.is_empty() => {
                        reader.manga_title = "Manga".to_string();
                    }
                    None => {}
                }
                reader.chapters = chapters;
                reader.metadata_loaded = true;
                reader.last_saved = None;
                reader.maybe_prefetch_next(cx);
                reader.persist_progress_async(cx);
                cx.notify();
            })
            .ok();
        }));
    }

    fn clear_pages(&mut self) {
        for (_, state) in self.pages.drain() {
            if let PageState::Loaded { image, .. } = state {
                self.retired_images.push(image);
            }
        }
        self.page_attempts.clear();
        self.waiting_refresh.clear();
        self.refreshing_server = false;
        self.refresh_task = None;
    }

    fn open_chapter(&mut self, chapter_id: String, target: StartTarget, cx: &mut Context<Self>) {
        self.generation = self.generation.wrapping_add(1);
        let generation = self.generation;
        self.chapter_id = chapter_id.clone();
        self.start_target = target;
        self.overlay = ActiveOverlay::None;
        self.clear_pages();
        self.scroll_save_task = None;
        self.wheel_accum_y = 0.0;
        self.scroll.set_offset(point(px(0.), px(0.)));
        self.page_scroll.set_offset(point(px(0.), px(0.)));
        self.show_chrome(cx);

        if let Some((prefetched_id, at_home)) = self.prefetched_next.take()
            && prefetched_id == chapter_id
        {
            self.finish_chapter_load(at_home, cx);
            return;
        }

        self.chapter_state = ChapterState::Loading;
        self.chapter_task = Some(cx.spawn(async move |this, cx| {
            let fetched = cx
                .background_spawn(async move { mangadex::at_home(&chapter_id) })
                .await;
            this.update(cx, |reader, cx| {
                if reader.generation != generation {
                    return;
                }
                reader.chapter_task = None;
                match fetched {
                    Ok(at_home) => reader.finish_chapter_load(at_home, cx),
                    Err(err) => {
                        reader.chapter_state = ChapterState::Failed(format!("{err:#}"));
                        cx.notify();
                    }
                }
            })
            .ok();
        }));
        cx.notify();
    }

    fn finish_chapter_load(&mut self, at_home: AtHome, cx: &mut Context<Self>) {
        let count = at_home.page_urls(self.data_saver).len() as u32;
        self.page = if count == 0 {
            0
        } else {
            match self.start_target {
                StartTarget::FirstOrResume => 0,
                StartTarget::Page(p) => p.min(count - 1),
                StartTarget::Last => count - 1,
            }
        };
        self.chapter_state = ChapterState::Ready(at_home);
        if self.mode == ReaderMode::Scroll && self.page > 0 {
            self.pending_scroll_to_page = Some(self.page);
        }
        self.ensure_pages_loaded(cx);
        self.maybe_prefetch_next(cx);
        self.persist_progress_async(cx);
        self.show_chrome(cx);
        cx.notify();
    }

    fn current_chapter(&self) -> Option<&Chapter> {
        self.chapters.iter().find(|c| c.id == self.chapter_id)
    }

    fn readable_chapters(&self) -> Vec<Chapter> {
        self.chapters
            .iter()
            .filter(|c| c.readable())
            .cloned()
            .collect()
    }

    fn chapter_neighbours(&self) -> (Option<String>, Option<String>) {
        neighbours(&self.chapters, &self.chapter_id)
    }

    fn page_count(&self) -> u32 {
        match &self.chapter_state {
            ChapterState::Ready(at_home) => at_home.page_urls(self.data_saver).len() as u32,
            _ => 0,
        }
    }

    fn is_interstitial(&self) -> bool {
        let count = self.page_count();
        count > 0 && self.page >= count
    }

    fn may_hide_chrome(&self) -> bool {
        should_auto_hide_chrome(
            matches!(self.chapter_state, ChapterState::Ready(_)),
            self.page_count() > 0,
            self.is_interstitial(),
            self.overlay != ActiveOverlay::None,
            self.top_bar_hovered,
        )
    }

    fn show_chrome(&mut self, cx: &mut Context<Self>) {
        self.chrome_hide_at = Instant::now() + CHROME_HIDE_AFTER;
        if !self.chrome_visible {
            self.chrome_visible = true;
            cx.notify();
        }
        self.ensure_chrome_hide_timer(cx);
    }

    fn ensure_chrome_hide_timer(&mut self, cx: &mut Context<Self>) {
        if self.chrome_hide_task.is_some() {
            return;
        }
        self.chrome_hide_task = Some(cx.spawn(async move |this, cx| {
            loop {
                let Ok(wait) = this.read_with(cx, |reader, _| {
                    reader
                        .chrome_hide_at
                        .saturating_duration_since(Instant::now())
                }) else {
                    return;
                };
                if wait.is_zero() {
                    break;
                }
                cx.background_executor().timer(wait).await;
            }
            this.update(cx, |reader, cx| {
                reader.chrome_hide_task = None;
                if reader.chrome_visible && reader.may_hide_chrome() {
                    reader.chrome_visible = false;
                    cx.notify();
                }
            })
            .ok();
        }));
    }

    fn toggle_chrome(&mut self, cx: &mut Context<Self>) {
        if self.chrome_visible {
            if self.may_hide_chrome() {
                self.chrome_visible = false;
                self.chrome_hide_task = None;
                cx.notify();
            }
        } else {
            self.show_chrome(cx);
        }
    }

    fn handle_mouse_move(&mut self, ev: &MouseMoveEvent, cx: &mut Context<Self>) {
        let pos = (f32::from(ev.position.x), f32::from(ev.position.y));
        if pointer_moved_enough(self.last_pointer, pos) {
            self.last_pointer = Some(pos);
            self.show_chrome(cx);
        }
    }

    fn toggle_overlay(&mut self, target: ActiveOverlay, cx: &mut Context<Self>) {
        if self.overlay == target {
            self.close_overlay(cx);
            return;
        }
        self.overlay = target;
        self.chrome_visible = true;
        self.chrome_hide_task = None;
        match target {
            ActiveOverlay::Chapters => {
                let readable = self.readable_chapters();
                if let Some(idx) = readable.iter().position(|c| c.id == self.chapter_id) {
                    self.chapter_picker_scroll
                        .scroll_to_item(idx, ScrollStrategy::Center);
                }
            }
            ActiveOverlay::Pages => {
                let count = self.page_count();
                if count > 0 {
                    let row = page_grid_row_for(self.page.min(count - 1), PAGE_GRID_COLUMNS);
                    self.page_picker_scroll
                        .scroll_to_item(row, ScrollStrategy::Center);
                }
            }
            ActiveOverlay::Settings | ActiveOverlay::None => {}
        }
        cx.notify();
    }

    fn close_overlay(&mut self, cx: &mut Context<Self>) {
        if self.overlay != ActiveOverlay::None {
            self.overlay = ActiveOverlay::None;
            self.show_chrome(cx);
            cx.notify();
        }
    }

    fn handle_escape(&mut self, cx: &mut Context<Self>) {
        if self.overlay != ActiveOverlay::None {
            self.close_overlay(cx);
        } else {
            self.leave(cx);
        }
    }

    fn go_to_page(&mut self, page: u32, cx: &mut Context<Self>) {
        let count = self.page_count();
        if count == 0 {
            return;
        }
        self.page = page.min(count - 1);
        self.page_scroll.set_offset(point(px(0.), px(0.)));
        if self.mode == ReaderMode::Scroll {
            self.pending_scroll_to_page = Some(self.page);
        }
        self.ensure_pages_loaded(cx);
        self.maybe_prefetch_next(cx);
        self.persist_progress_async(cx);
        cx.notify();
    }

    fn step_delta(&mut self, delta: i32, cx: &mut Context<Self>) {
        let count = self.page_count();
        let (prev, next) = self.chapter_neighbours();
        match step_with_end_card(
            PagePos { page: self.page },
            delta,
            count,
            prev.is_some(),
            next.is_some(),
        ) {
            Step::Page(p) => {
                self.page = p;
                self.page_scroll.set_offset(point(px(0.), px(0.)));
                self.ensure_pages_loaded(cx);
                self.maybe_prefetch_next(cx);
                self.persist_progress_async(cx);
                cx.notify();
            }
            Step::Interstitial => {
                self.page = count;
                self.page_scroll.set_offset(point(px(0.), px(0.)));
                self.chrome_visible = true;
                self.chrome_hide_task = None;
                self.maybe_prefetch_next(cx);
                cx.notify();
            }
            Step::NextChapter => {
                if let Some(next_id) = next {
                    self.open_chapter(next_id, StartTarget::Page(0), cx);
                }
            }
            Step::PrevChapterLast => {
                if let Some(prev_id) = prev {
                    self.open_chapter(prev_id, StartTarget::Last, cx);
                }
            }
            Step::Stay => {}
        }
    }

    fn go_prev_chapter(&mut self, cx: &mut Context<Self>) {
        if let (Some(prev_id), _) = self.chapter_neighbours() {
            self.open_chapter(prev_id, StartTarget::Page(0), cx);
        }
    }

    fn go_next_chapter(&mut self, cx: &mut Context<Self>) {
        if let (_, Some(next_id)) = self.chapter_neighbours() {
            self.open_chapter(next_id, StartTarget::Page(0), cx);
        }
    }

    fn set_mode(&mut self, mode: ReaderMode, cx: &mut Context<Self>) {
        if self.mode == mode {
            return;
        }
        let count = self.page_count();
        if count > 0 && self.page >= count {
            self.page = count - 1;
        }
        self.mode = mode;
        self.page_scroll.set_offset(point(px(0.), px(0.)));
        if mode == ReaderMode::Scroll {
            if self.overlay == ActiveOverlay::Pages {
                self.overlay = ActiveOverlay::None;
            }
            self.pending_scroll_to_page = Some(self.page);
        }
        self.save_settings(cx);
        self.ensure_pages_loaded(cx);
        cx.notify();
    }

    fn set_direction(&mut self, direction: ReadingDirection, cx: &mut Context<Self>) {
        if self.direction == direction {
            return;
        }
        self.direction = direction;
        self.save_settings(cx);
        cx.notify();
    }

    fn set_image_fit(&mut self, fit: ImageFit, cx: &mut Context<Self>) {
        if self.image_fit == fit {
            return;
        }
        self.image_fit = fit;
        self.page_scroll.set_offset(point(px(0.), px(0.)));
        if self.mode == ReaderMode::Scroll {
            self.pending_scroll_to_page = Some(self.page);
        }
        self.save_settings(cx);
        cx.notify();
    }

    fn toggle_strip_gap(&mut self, cx: &mut Context<Self>) {
        self.strip_gap = !self.strip_gap;
        if self.mode == ReaderMode::Scroll {
            self.pending_scroll_to_page = Some(self.page);
        }
        self.save_settings(cx);
        cx.notify();
    }

    fn toggle_data_saver(&mut self, cx: &mut Context<Self>) {
        self.data_saver = !self.data_saver;
        self.save_settings(cx);
        let keep_page = self.page;
        let count = self.page_count();
        if count > 0 {
            self.page = keep_page.min(count - 1);
        }
        self.generation = self.generation.wrapping_add(1);
        self.clear_pages();
        if self.mode == ReaderMode::Scroll {
            self.pending_scroll_to_page = Some(self.page);
        }
        self.ensure_pages_loaded(cx);
        cx.notify();
    }

    fn save_settings(&self, cx: &mut Context<Self>) {
        let Some(state) = cx.try_global::<AppState>() else {
            return;
        };
        let db = state.db.clone();
        let mut settings = state.settings.clone();
        settings.manga_reader_mode = self.mode;
        settings.manga_reading_direction = self.direction;
        settings.manga_image_fit = self.image_fit;
        settings.manga_strip_gap = self.strip_gap;
        settings.manga_data_saver = self.data_saver;
        cx.global_mut::<AppState>().settings = settings.clone();
        cx.background_spawn(async move {
            if let Err(err) = lock(&db).save_settings(&settings) {
                eprintln!("ani-gui: saving manga reader settings: {err:#}");
            }
        })
        .detach();
    }

    fn ensure_pages_loaded(&mut self, cx: &mut Context<Self>) {
        let count = self.page_count();
        if count == 0 {
            return;
        }
        let anchor = self.page.min(count - 1);
        let (start, end) = match self.mode {
            ReaderMode::Pages => (anchor.saturating_sub(1), (anchor + 3).min(count - 1)),
            ReaderMode::Scroll => (anchor.saturating_sub(3), (anchor + 3).min(count - 1)),
        };
        for idx in start..=end {
            self.start_page_load(idx, false, cx);
        }
    }

    fn start_page_load(&mut self, index: u32, force_retry: bool, cx: &mut Context<Self>) {
        if !force_retry && self.pages.contains_key(&index) {
            return;
        }
        let ChapterState::Ready(at_home) = &self.chapter_state else {
            return;
        };
        let urls = at_home.page_urls(self.data_saver);
        let Some(url) = urls.get(index as usize).cloned() else {
            return;
        };
        let files = if self.data_saver {
            &at_home.data_saver
        } else {
            &at_home.data
        };
        let quality = if self.data_saver { "saver" } else { "data" };
        let cache_id = format!(
            "mangadex/{}/{}/{}",
            at_home.hash,
            quality,
            files.get(index as usize).map_or("", String::as_str)
        );
        if force_retry {
            self.page_attempts.insert(index, 0);
        }
        if let Some(PageState::Loaded { image, .. }) = self.pages.insert(index, PageState::Loading)
        {
            self.retired_images.push(image);
        }
        let generation = self.generation;
        let cache_dir = self.cache_dir.clone();
        cx.spawn(async move |this, cx| {
            let loaded = cx
                .background_spawn(async move {
                    images::load_bytes_cached(&cache_id, &cache_dir, || mangadex::fetch_page(&url))
                })
                .await;
            this.update(cx, |reader, cx| {
                if reader.generation != generation {
                    return;
                }
                match loaded {
                    Ok((image, w, h)) => {
                        let aspect = if w > 0 && h > 0 {
                            (h as f32 / w as f32).clamp(0.4, 4.0)
                        } else {
                            reader.last_aspect
                        };
                        reader.last_aspect = aspect;
                        reader.page_attempts.remove(&index);
                        reader.waiting_refresh.remove(&index);
                        if let Some(PageState::Loaded { image: old, .. }) = reader
                            .pages
                            .insert(index, PageState::Loaded { image, aspect })
                        {
                            reader.retired_images.push(old);
                        }
                        cx.notify();
                    }
                    Err(err) => {
                        reader.handle_page_error(index, format!("{err:#}"), cx);
                    }
                }
            })
            .ok();
        })
        .detach();
    }

    fn handle_page_error(&mut self, index: u32, err: String, cx: &mut Context<Self>) {
        let attempt = self.page_attempts.get(&index).copied().unwrap_or(0);
        match mangadex::retry_after_fetch_failure(attempt) {
            RetryAction::RefreshServer => {
                self.page_attempts.insert(index, attempt + 1);
                self.waiting_refresh.insert(index);
                self.refresh_at_home_once(cx);
            }
            RetryAction::GiveUp => {
                eprintln!("ani-gui: loading manga page {index}: {err}");
                self.pages.insert(index, PageState::Failed);
                cx.notify();
            }
        }
    }

    fn refresh_at_home_once(&mut self, cx: &mut Context<Self>) {
        if self.refreshing_server {
            return;
        }
        self.refreshing_server = true;
        let generation = self.generation;
        let chapter_id = self.chapter_id.clone();
        self.refresh_task = Some(cx.spawn(async move |this, cx| {
            let refreshed = cx
                .background_spawn(async move { mangadex::at_home(&chapter_id) })
                .await;
            this.update(cx, |reader, cx| {
                if reader.generation != generation {
                    return;
                }
                reader.refreshing_server = false;
                reader.refresh_task = None;
                let retry_pages: Vec<u32> = reader.waiting_refresh.drain().collect();
                match refreshed {
                    Ok(at_home) => {
                        reader.chapter_state = ChapterState::Ready(at_home);
                        for idx in retry_pages {
                            reader.pages.remove(&idx);
                            reader.start_page_load(idx, false, cx);
                        }
                    }
                    Err(err) => {
                        eprintln!("ani-gui: refreshing MangaDex at-home server: {err:#}");
                        for idx in retry_pages {
                            reader.pages.insert(idx, PageState::Failed);
                        }
                    }
                }
                cx.notify();
            })
            .ok();
        }));
    }

    fn maybe_prefetch_next(&mut self, cx: &mut Context<Self>) {
        let count = self.page_count();
        if count == 0 || self.page + 3 < count {
            return;
        }
        let (_, Some(next_id)) = self.chapter_neighbours() else {
            return;
        };
        if self
            .prefetched_next
            .as_ref()
            .is_some_and(|(id, _)| id == &next_id)
            || self.prefetching_chapter.as_deref() == Some(next_id.as_str())
        {
            return;
        }
        self.prefetching_chapter = Some(next_id.clone());
        let id_for_fetch = next_id.clone();
        self.prefetch_task = Some(cx.spawn(async move |this, cx| {
            let fetched = cx
                .background_spawn(async move { mangadex::at_home(&id_for_fetch) })
                .await;
            this.update(cx, |reader, _| {
                reader.prefetch_task = None;
                if reader.prefetching_chapter.as_deref() == Some(next_id.as_str()) {
                    reader.prefetching_chapter = None;
                }
                if let Ok(at_home) = fetched {
                    reader.prefetched_next = Some((next_id, at_home));
                }
            })
            .ok();
        }));
    }

    fn progress_record(&self) -> Option<MangaProgress> {
        if !self.metadata_loaded {
            return None;
        }
        let count = self.page_count();
        let page = if count > 0 {
            self.page.min(count - 1)
        } else {
            self.page
        };
        let title = if self.manga_title.is_empty() {
            "Manga".to_string()
        } else {
            self.manga_title.clone()
        };
        Some(MangaProgress {
            manga_id: self.manga_id.clone(),
            chapter_id: self.chapter_id.clone(),
            chapter: self.current_chapter().and_then(|c| c.chapter.clone()),
            page,
            title,
            cover_url: self.cover_url.clone(),
            updated_at: db::now(),
        })
    }

    fn persist_progress_async(&mut self, cx: &mut Context<Self>) {
        let Some(db) = cx.try_global::<AppState>().map(|s| s.db.clone()) else {
            return;
        };
        let Some(progress) = self.progress_record() else {
            return;
        };
        let key = (progress.chapter_id.clone(), progress.page);
        if self.last_saved.as_ref() == Some(&key) {
            return;
        }
        self.last_saved = Some(key);
        cx.background_spawn(async move {
            if let Err(err) = lock(&db).save_manga_progress(&progress) {
                eprintln!("ani-gui: saving manga progress: {err:#}");
            }
        })
        .detach();
    }

    fn schedule_scroll_save(&mut self, cx: &mut Context<Self>) {
        self.scroll_save_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(SCROLL_SAVE_DEBOUNCE).await;
            this.update(cx, |reader, cx| {
                reader.scroll_save_task = None;
                reader.persist_progress_async(cx);
            })
            .ok();
        }));
    }

    /// Saves reading progress synchronously (called on leave and app quit).
    pub fn save_progress_now(&mut self, cx: &mut Context<Self>) {
        let Some(db) = cx.try_global::<AppState>().map(|s| s.db.clone()) else {
            return;
        };
        let Some(progress) = self.progress_record() else {
            return;
        };
        self.last_saved = Some((progress.chapter_id.clone(), progress.page));
        if let Err(err) = lock(&db).save_manga_progress(&progress) {
            eprintln!("ani-gui: saving manga progress: {err:#}");
        }
    }

    /// Frees the decoded pages' GPU textures when the reader goes away.
    fn release(&mut self, cx: &mut App) {
        let mut images = std::mem::take(&mut self.retired_images);
        for (_, state) in self.pages.drain() {
            if let PageState::Loaded { image, .. } = state {
                images.push(image);
            }
        }
        if !images.is_empty() {
            cx.defer(move |cx| {
                for image in images {
                    cx.drop_image(image, None);
                }
            });
        }
    }

    /// Saves progress and returns to the previous page. The pop is deferred
    /// until this update ends: `Root::back` updates the reader again, and
    /// gpui panics (killing the app) on a nested update of the same entity.
    fn leave(&mut self, cx: &mut Context<Self>) {
        self.save_progress_now(cx);
        let root = self.root.clone();
        let id = cx.entity_id();
        cx.defer(move |cx| {
            root.update(cx, |root, cx| root.close_page(id, cx)).ok();
        });
    }

    fn scroll_gap(&self) -> f32 {
        if self.strip_gap { SCROLL_PAGE_GAP } else { 0.0 }
    }

    fn viewport_dims(&self, window: &Window) -> (f32, f32) {
        let b = self.scroll.bounds().size;
        let vw = if f32::from(b.width) > 1.0 {
            f32::from(b.width)
        } else {
            f32::from(window.viewport_size().width)
        };
        let vh = if f32::from(b.height) > 1.0 {
            f32::from(b.height)
        } else {
            f32::from(window.viewport_size().height).max(400.0)
        };
        (vw, vh)
    }

    fn page_aspect(&self, index: u32) -> f32 {
        match self.pages.get(&index) {
            Some(PageState::Loaded { aspect, .. }) => *aspect,
            _ => self.last_aspect,
        }
    }

    fn scroll_slot_size(&self, index: u32, vw: f32, vh: f32) -> (f32, f32) {
        scroll_page_size(vw, vh, self.page_aspect(index), self.image_fit)
    }

    fn page_top_y(&self, target: u32, vw: f32, vh: f32) -> f32 {
        let gap = self.scroll_gap();
        let mut y = SCROLL_TOP_PAD;
        for i in 0..target {
            let (_, h) = self.scroll_slot_size(i, vw, vh);
            y += h + gap;
        }
        y
    }

    fn scroll_by_viewport(&mut self, direction: f32, window: &Window, cx: &mut Context<Self>) {
        let (_, vh) = self.viewport_dims(window);
        let step_px = vh * 0.90;
        let current = self.scroll.offset();
        let next_y = (f32::from(current.y) - direction * step_px).min(0.0);
        self.scroll.set_offset(point(current.x, px(next_y)));
        self.sync_scroll_position(window, cx);
        cx.notify();
    }

    fn scroll_single_page(&mut self, direction: f32, window: &Window, cx: &mut Context<Self>) {
        let mut vh = f32::from(self.stage_bounds.size.height);
        if vh <= 1.0 {
            vh = f32::from(window.viewport_size().height).max(400.0);
        }
        let step_px = vh * 0.75;
        let current = self.page_scroll.offset();
        let next_y = (f32::from(current.y) - direction * step_px).min(0.0);
        self.page_scroll.set_offset(point(current.x, px(next_y)));
        cx.notify();
    }

    fn scroll_to_top(&mut self, window: &Window, cx: &mut Context<Self>) {
        self.scroll.set_offset(point(px(0.), px(0.)));
        self.sync_scroll_position(window, cx);
        cx.notify();
    }

    fn scroll_to_bottom(&mut self, window: &Window, cx: &mut Context<Self>) {
        let count = self.page_count();
        if count == 0 {
            return;
        }
        let (vw, vh) = self.viewport_dims(window);
        let total = self.page_top_y(count, vw, vh) + 320.0;
        let target = (total - vh).max(0.0);
        self.scroll.set_offset(point(px(0.), px(-target)));
        self.sync_scroll_position(window, cx);
        cx.notify();
    }

    fn sync_scroll_position(&mut self, window: &Window, cx: &mut Context<Self>) {
        let count = self.page_count();
        if count == 0 || self.mode != ReaderMode::Scroll {
            return;
        }
        let (vw, vh) = self.viewport_dims(window);
        if let Some(target) = self.pending_scroll_to_page.take() {
            let y = (self.page_top_y(target.min(count - 1), vw, vh) - 12.0).max(0.0);
            self.scroll.set_offset(point(px(0.), px(-y)));
        }
        let scroll_y = (-f32::from(self.scroll.offset().y)).max(0.0);
        let view_top = scroll_y;
        let view_mid = scroll_y + vh * 0.35;
        let view_bottom = scroll_y + vh;
        let gap = self.scroll_gap();

        let mut y = SCROLL_TOP_PAD;
        let mut vis_first = None;
        let mut vis_last = 0u32;
        let mut current_page = self.page.min(count - 1);
        for i in 0..count {
            let (_, h) = self.scroll_slot_size(i, vw, vh);
            let bottom = y + h;
            if bottom >= view_top && y <= view_bottom {
                if vis_first.is_none() {
                    vis_first = Some(i);
                }
                vis_last = i;
            }
            if y <= view_mid && view_mid < bottom + gap {
                current_page = i;
            }
            y = bottom + gap;
        }
        let vis_first = vis_first.unwrap_or(current_page);
        let load_start = vis_first.saturating_sub(3);
        let load_end = (vis_last + 3).min(count - 1);
        for i in load_start..=load_end {
            self.start_page_load(i, false, cx);
        }
        if current_page != self.page {
            self.page = current_page;
            self.schedule_scroll_save(cx);
        }
        if vis_last + 3 >= count {
            self.maybe_prefetch_next(cx);
        }
    }

    fn handle_pages_click(&mut self, ev: &MouseUpEvent, window: &Window, cx: &mut Context<Self>) {
        if self.overlay != ActiveOverlay::None {
            return;
        }
        let stage_x = f32::from(self.stage_bounds.origin.x);
        let stage_w = f32::from(self.stage_bounds.size.width);
        let (origin_x, width) = if stage_w > 1.0 {
            (stage_x, stage_w)
        } else {
            (0.0, f32::from(window.viewport_size().width))
        };
        let pos = (f32::from(ev.position.x), f32::from(ev.position.y));
        self.last_pointer = Some(pos);
        match stage_click_action(pos.0, origin_x, width, self.direction) {
            StageClick::Next => self.step_delta(1, cx),
            StageClick::Prev => self.step_delta(-1, cx),
            StageClick::ToggleChrome => self.toggle_chrome(cx),
        }
    }

    fn handle_pages_wheel(&mut self, ev: &ScrollWheelEvent, cx: &mut Context<Self>) {
        if self.overlay != ActiveOverlay::None || self.image_fit == ImageFit::Width {
            return;
        }
        let now = Instant::now();
        if let Some(last) = self.last_wheel_step
            && now.duration_since(last) < WHEEL_COOLDOWN
        {
            return;
        }
        let step_dir = match ev.delta {
            ScrollDelta::Lines(pt) => {
                if pt.y < -0.05 {
                    1
                } else if pt.y > 0.05 {
                    -1
                } else {
                    0
                }
            }
            ScrollDelta::Pixels(pt) => {
                self.wheel_accum_y += f32::from(pt.y);
                if self.wheel_accum_y <= -WHEEL_PIXEL_THRESHOLD {
                    self.wheel_accum_y = 0.0;
                    1
                } else if self.wheel_accum_y >= WHEEL_PIXEL_THRESHOLD {
                    self.wheel_accum_y = 0.0;
                    -1
                } else {
                    0
                }
            }
        };
        if step_dir != 0 {
            self.last_wheel_step = Some(now);
            self.step_delta(step_dir, cx);
        }
    }

    fn series_title(&self) -> String {
        let trimmed = self.manga_title.trim();
        if trimmed.is_empty() {
            "Series".into()
        } else {
            trimmed.to_string()
        }
    }

    fn chapter_label(&self) -> String {
        match self.current_chapter() {
            Some(ch) => format_chapter_heading(ch.chapter.as_deref(), ch.title.as_deref()),
            None => "Chapter".into(),
        }
    }

    fn render_top_bar(&self, cx: &mut Context<Self>) -> AnyElement {
        let (prev, next) = self.chapter_neighbours();
        let count = self.page_count();
        let light = theme::is_light();
        let chapters_open = self.overlay == ActiveOverlay::Chapters;
        let pages_open = self.overlay == ActiveOverlay::Pages;
        let settings_open = self.overlay == ActiveOverlay::Settings;

        let pill = |id: &'static str, active: bool| {
            div()
                .id(id)
                .flex_none()
                .flex()
                .items_center()
                .gap(px(6.))
                .h(px(32.))
                .px(px(10.))
                .rounded(px(8.))
                .cursor_pointer()
                .text_size(px(theme::SMALL))
                .font_weight(FontWeight::SEMIBOLD)
                .border_1()
                .border_color(if active {
                    theme::accent()
                } else if light {
                    theme::control_border()
                } else {
                    theme::line()
                })
                .bg(if active {
                    theme::accent_alpha(0.16)
                } else {
                    theme::control().into()
                })
                .text_color(if active {
                    theme::accent()
                } else {
                    theme::text()
                })
                .hover(move |s| {
                    if active {
                        s.bg(theme::accent_alpha(0.22))
                    } else {
                        s.bg(theme::control_hover())
                    }
                })
        };

        let chapter_trigger =
            div()
                .id("reader-chapter-picker-btn")
                .min_w_0()
                .max_w(px(360.))
                .flex()
                .items_center()
                .gap(px(6.))
                .h(px(32.))
                .px(px(10.))
                .rounded(px(8.))
                .cursor_pointer()
                .border_1()
                .border_color(if chapters_open {
                    theme::accent()
                } else if light {
                    theme::control_border()
                } else {
                    theme::line()
                })
                .bg(if chapters_open {
                    theme::accent_alpha(0.16)
                } else {
                    theme::control().into()
                })
                .text_size(px(theme::SMALL))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(if chapters_open {
                    theme::accent()
                } else {
                    theme::text()
                })
                .hover(move |s| {
                    if chapters_open {
                        s.bg(theme::accent_alpha(0.22))
                    } else {
                        s.bg(theme::control_hover())
                    }
                })
                .on_click(cx.listener(|reader, _, _, cx| {
                    reader.toggle_overlay(ActiveOverlay::Chapters, cx);
                }))
                .child(div().min_w_0().truncate().child(self.chapter_label()))
                .child(icon("chevron-down").size(px(14.)).flex_none().text_color(
                    if chapters_open {
                        theme::accent()
                    } else {
                        theme::text_dim()
                    },
                ));

        let page_control: Option<AnyElement> = if count > 0 {
            if self.mode == ReaderMode::Pages {
                let label = if self.is_interstitial() {
                    format!("End / {count}")
                } else {
                    format!("Page {} / {count}", self.page + 1)
                };
                Some(
                    pill("reader-page-picker-btn", pages_open)
                        .on_click(cx.listener(|reader, _, _, cx| {
                            reader.toggle_overlay(ActiveOverlay::Pages, cx);
                        }))
                        .child(label)
                        .child(
                            icon("chevron-down")
                                .size(px(14.))
                                .text_color(if pages_open {
                                    theme::accent()
                                } else {
                                    theme::text_dim()
                                }),
                        )
                        .into_any_element(),
                )
            } else {
                Some(
                    div()
                        .flex_none()
                        .px(px(8.))
                        .text_size(px(theme::SMALL))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme::text_dim())
                        .child(format!("{} / {count}", self.page.min(count - 1) + 1))
                        .into_any_element(),
                )
            }
        } else {
            None
        };

        let nav_btn = |id: &'static str,
                       label: &'static str,
                       leading_icon: Option<&'static str>,
                       trailing_icon: Option<&'static str>,
                       disabled: bool| {
            let base = div()
                .id(id)
                .flex_none()
                .flex()
                .items_center()
                .gap(px(4.))
                .h(px(32.))
                .px(px(10.))
                .rounded(px(8.))
                .bg(theme::control())
                .when(light, |d| {
                    d.border_1()
                        .border_color(theme::control_border())
                        .shadow(theme::shadow_sm())
                })
                .when(!light, |d| d.border_1().border_color(theme::line()))
                .text_size(px(theme::SMALL))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme::text())
                .children(leading_icon.map(|name| {
                    icon(name)
                        .size(px(14.))
                        .flex_none()
                        .text_color(theme::text_dim())
                }))
                .child(label)
                .children(trailing_icon.map(|name| {
                    icon(name)
                        .size(px(14.))
                        .flex_none()
                        .text_color(theme::text_dim())
                }));
            if disabled {
                base.opacity(0.42)
            } else {
                base.cursor_pointer()
                    .hover(|s| s.bg(theme::control_hover()))
            }
        };

        let prev_btn = nav_btn(
            "reader-prev-ch",
            "Prev",
            Some("chevron-left"),
            None,
            prev.is_none(),
        )
        .when(prev.is_some(), |d| {
            d.on_click(cx.listener(|reader, _, _, cx| reader.go_prev_chapter(cx)))
        });
        let next_btn = nav_btn(
            "reader-next-ch",
            "Next",
            None,
            Some("chevron-right"),
            next.is_none(),
        )
        .when(next.is_some(), |d| {
            d.on_click(cx.listener(|reader, _, _, cx| reader.go_next_chapter(cx)))
        });

        let settings_btn = pill("reader-settings-btn", settings_open)
            .on_click(cx.listener(|reader, _, _, cx| {
                reader.toggle_overlay(ActiveOverlay::Settings, cx);
            }))
            .child(
                icon("sliders-horizontal")
                    .size(px(14.))
                    .text_color(if settings_open {
                        theme::accent()
                    } else {
                        theme::text_dim()
                    }),
            )
            .child("Settings");

        div()
            .id("reader-top-bar")
            .absolute()
            .top_0()
            .left_0()
            .right_0()
            .h(px(TOP_BAR_H))
            .px(px(14.))
            .bg(theme::deep())
            .border_b_1()
            .border_color(theme::line())
            .when(light, |d| d.shadow(theme::shadow_sm()))
            .flex()
            .items_center()
            .justify_between()
            .gap(px(12.))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_mouse_up(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_scroll_wheel(|_, _, cx| cx.stop_propagation())
            .on_hover(cx.listener(|reader, hovered: &bool, _, cx| {
                reader.top_bar_hovered = *hovered;
                if !*hovered {
                    reader.show_chrome(cx);
                }
            }))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(
                        div()
                            .id("reader-back")
                            .min_w_0()
                            .max_w(px(280.))
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .h(px(32.))
                            .px(px(8.))
                            .rounded(px(8.))
                            .cursor_pointer()
                            .text_size(px(theme::SMALL))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme::text())
                            .hover(|s| s.bg(theme::ghost_hover()))
                            .on_click(cx.listener(|reader, _, _, cx| reader.leave(cx)))
                            .child(
                                icon("arrow-left")
                                    .size(px(15.))
                                    .flex_none()
                                    .text_color(theme::text_dim()),
                            )
                            .child(div().min_w_0().truncate().child(self.series_title())),
                    )
                    .child(div().flex_none().w(px(1.)).h(px(18.)).bg(theme::line()))
                    .child(chapter_trigger),
            )
            .child(
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .child(prev_btn)
                    .child(next_btn)
                    .children(page_control)
                    .child(settings_btn),
            )
            .into_any_element()
    }

    fn render_end_of_chapter_card(&self, single_page: bool, cx: &mut Context<Self>) -> AnyElement {
        let light = theme::is_light();
        let state = end_of_chapter_state(&self.chapters, &self.chapter_id);
        let card = div()
            .w_full()
            .max_w(px(460.))
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(12.))
            .p(px(28.))
            .rounded(px(16.))
            .bg(if light {
                theme::control()
            } else {
                theme::deep()
            })
            .border_1()
            .border_color(theme::line())
            .when(light, |d| d.shadow(theme::shadow_md()))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_mouse_up(MouseButton::Left, |_, _, cx| cx.stop_propagation());

        match state {
            EndOfChapter::NextChapter {
                heading,
                next_heading,
                next_title,
            } => {
                let up_next_text = match next_title {
                    Some(t) => format!("Up next: {next_heading} — {t}"),
                    None => format!("Up next: {next_heading}"),
                };
                let hint = match self.direction {
                    ReadingDirection::Ltr => "Click right or press → to continue",
                    ReadingDirection::Rtl => "Click left or press ← to continue",
                };
                card.child(
                    div()
                        .font_family(theme::DISPLAY_FONT)
                        .text_size(px(28.))
                        .font_weight(FontWeight::BOLD)
                        .text_color(theme::text())
                        .child(heading),
                )
                .child(
                    div()
                        .text_size(px(theme::BODY))
                        .text_color(theme::text_dim())
                        .child(up_next_text),
                )
                .child(
                    div().pt(px(6.)).child(
                        button("reader-end-next-chapter", "Next chapter")
                            .kind(ButtonKind::Primary)
                            .on_click(cx.listener(|reader, _, _, cx| reader.go_next_chapter(cx))),
                    ),
                )
                .when(single_page, |d| {
                    d.child(
                        div()
                            .pt(px(4.))
                            .text_size(px(theme::SMALL))
                            .text_color(theme::text_muted())
                            .child(hint),
                    )
                })
                .into_any_element()
            }
            EndOfChapter::CaughtUp { heading } => card
                .child(
                    div()
                        .font_family(theme::DISPLAY_FONT)
                        .text_size(px(28.))
                        .font_weight(FontWeight::BOLD)
                        .text_color(theme::text())
                        .child(heading),
                )
                .child(
                    div()
                        .text_size(px(theme::BODY))
                        .text_color(theme::text_dim())
                        .child("You're all caught up! This is the latest chapter available."),
                )
                .child(
                    div().pt(px(6.)).child(
                        button("reader-end-back-to-series", "Back to series")
                            .kind(ButtonKind::Primary)
                            .on_click(cx.listener(|reader, _, _, cx| reader.leave(cx))),
                    ),
                )
                .into_any_element(),
        }
    }

    fn render_strip_bottom_nav(&self, cx: &mut Context<Self>) -> AnyElement {
        let (prev, next) = self.chapter_neighbours();
        let light = theme::is_light();
        div()
            .w_full()
            .max_w(px(560.))
            .px(px(16.))
            .py(px(12.))
            .rounded(px(12.))
            .bg(if light {
                theme::control()
            } else {
                theme::deep()
            })
            .border_1()
            .border_color(theme::line())
            .when(light, |d| d.shadow(theme::shadow_sm()))
            .flex()
            .items_center()
            .justify_between()
            .gap(px(10.))
            .child(
                button("strip-bottom-prev-ch", "Prev chapter")
                    .kind(ButtonKind::Secondary)
                    .compact()
                    .disabled(prev.is_none())
                    .on_click(cx.listener(|reader, _, _, cx| reader.go_prev_chapter(cx))),
            )
            .child(
                button("strip-bottom-top", "Back to top")
                    .kind(ButtonKind::Ghost)
                    .compact()
                    .on_click(
                        cx.listener(|reader, _, window, cx| reader.scroll_to_top(window, cx)),
                    ),
            )
            .child(
                button("strip-bottom-next-ch", "Next chapter")
                    .kind(ButtonKind::Secondary)
                    .compact()
                    .disabled(next.is_none())
                    .on_click(cx.listener(|reader, _, _, cx| reader.go_next_chapter(cx))),
            )
            .into_any_element()
    }

    fn render_page_error(&self, index: u32, cx: &mut Context<Self>) -> AnyElement {
        let light = theme::is_light();
        div()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(12.))
            .p(px(24.))
            .rounded(px(14.))
            .bg(if light {
                theme::control()
            } else {
                theme::deep()
            })
            .border_1()
            .border_color(theme::line())
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_mouse_up(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                div()
                    .text_size(px(theme::BODY))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme::text())
                    .child("Couldn't load this page"),
            )
            .child(
                button(("page-retry", index as usize), "Retry")
                    .kind(ButtonKind::Secondary)
                    .compact()
                    .on_click(cx.listener(move |reader, _, _, cx| {
                        reader.start_page_load(index, true, cx);
                    })),
            )
            .into_any_element()
    }

    fn render_pages_stage(&self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let this = cx.entity().downgrade();
        let bounds_probe = canvas(
            move |bounds, _, cx| {
                this.update(cx, |reader, _| reader.stage_bounds = bounds)
                    .ok();
            },
            |_, _, _, _| {},
        )
        .absolute()
        .size_full();

        if self.is_interstitial() {
            return div()
                .id("reader-pages-stage")
                .relative()
                .size_full()
                .bg(rgb(STAGE_BG))
                .flex()
                .items_center()
                .justify_center()
                .p(px(24.))
                .on_mouse_up(
                    MouseButton::Left,
                    cx.listener(|reader, ev, window, cx| reader.handle_pages_click(ev, window, cx)),
                )
                .on_scroll_wheel(cx.listener(|reader, ev, _, cx| reader.handle_pages_wheel(ev, cx)))
                .child(bounds_probe)
                .child(self.render_end_of_chapter_card(true, cx))
                .into_any_element();
        }

        let idx = self.page;
        let stage_w = {
            let bw = f32::from(self.stage_bounds.size.width);
            if bw > 1.0 {
                bw
            } else {
                f32::from(window.viewport_size().width)
            }
        };

        let content: AnyElement = match self.pages.get(&idx) {
            Some(PageState::Loaded { image, aspect }) => match self.image_fit {
                ImageFit::Height => img(image.clone())
                    .size_full()
                    .object_fit(ObjectFit::Contain)
                    .into_any_element(),
                ImageFit::Width => {
                    let page_w = (stage_w - 32.0).max(240.0);
                    let page_h = (page_w * aspect.clamp(0.4, 4.0)).max(200.0);
                    div()
                        .w(px(page_w))
                        .h(px(page_h))
                        .flex_none()
                        .child(
                            img(image.clone())
                                .size_full()
                                .object_fit(ObjectFit::Contain),
                        )
                        .into_any_element()
                }
            },
            Some(PageState::Failed) => self.render_page_error(idx, cx),
            _ => div()
                .flex()
                .flex_col()
                .items_center()
                .gap(px(12.))
                .child(
                    div()
                        .w(px(320.))
                        .h(px(454.))
                        .rounded(px(10.))
                        .overflow_hidden()
                        .bg(rgb(0x181a22))
                        .child(shimmer()),
                )
                .child(
                    div()
                        .text_size(px(theme::SMALL))
                        .text_color(theme::on_art_dim())
                        .child(format!("Loading page {}…", idx + 1)),
                )
                .into_any_element(),
        };

        match self.image_fit {
            ImageFit::Height => div()
                .id("reader-pages-stage")
                .relative()
                .size_full()
                .bg(rgb(STAGE_BG))
                .flex()
                .items_center()
                .justify_center()
                .p(px(12.))
                .on_mouse_up(
                    MouseButton::Left,
                    cx.listener(|reader, ev, window, cx| reader.handle_pages_click(ev, window, cx)),
                )
                .on_scroll_wheel(cx.listener(|reader, ev, _, cx| reader.handle_pages_wheel(ev, cx)))
                .child(bounds_probe)
                .child(content)
                .into_any_element(),
            ImageFit::Width => div()
                .id("reader-pages-stage")
                .relative()
                .size_full()
                .bg(rgb(STAGE_BG))
                .overflow_y_scroll()
                .axis_locked()
                .track_scroll(&self.page_scroll)
                .on_mouse_up(
                    MouseButton::Left,
                    cx.listener(|reader, ev, window, cx| reader.handle_pages_click(ev, window, cx)),
                )
                .child(bounds_probe)
                .child(
                    div()
                        .w_full()
                        .min_h_full()
                        .pt(px(TOP_BAR_H + 12.))
                        .pb(px(32.))
                        .px(px(16.))
                        .flex()
                        .flex_col()
                        .items_center()
                        .justify_center()
                        .child(content),
                )
                .into_any_element(),
        }
    }

    fn render_scroll_stage(&self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let count = self.page_count();
        let (vw, vh) = self.viewport_dims(window);
        let gap = self.scroll_gap();

        let mut pages_col = div().w_full().flex().flex_col().items_center().gap(px(gap));

        for idx in 0..count {
            let (page_w, h) = self.scroll_slot_size(idx, vw, vh);
            let slot: AnyElement = match self.pages.get(&idx) {
                Some(PageState::Loaded { image, .. }) => div()
                    .w(px(page_w))
                    .h(px(h))
                    .flex_none()
                    .child(
                        img(image.clone())
                            .size_full()
                            .object_fit(ObjectFit::Contain),
                    )
                    .into_any_element(),
                Some(PageState::Failed) => div()
                    .w(px(page_w))
                    .h(px(h.min(360.)))
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(self.render_page_error(idx, cx))
                    .into_any_element(),
                _ => div()
                    .w(px(page_w))
                    .h(px(h))
                    .flex_none()
                    .rounded(px(8.))
                    .overflow_hidden()
                    .bg(rgb(0x181a22))
                    .child(shimmer())
                    .into_any_element(),
            };
            pages_col = pages_col.child(slot);
        }

        let strip = div()
            .w_full()
            .pt(px(SCROLL_TOP_PAD))
            .pb(px(56.))
            .px(px(16.))
            .flex()
            .flex_col()
            .items_center()
            .child(pages_col)
            .child(
                div()
                    .w_full()
                    .pt(px(28.))
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(14.))
                    .child(self.render_end_of_chapter_card(false, cx))
                    .child(self.render_strip_bottom_nav(cx)),
            );

        div()
            .id("reader-scroll-stage")
            .size_full()
            .bg(rgb(STAGE_BG))
            .overflow_y_scroll()
            .axis_locked()
            .track_scroll(&self.scroll)
            .child(strip)
            .into_any_element()
    }

    fn render_stage(&self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let light = theme::is_light();
        match &self.chapter_state {
            ChapterState::Loading => div()
                .size_full()
                .bg(rgb(STAGE_BG))
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(12.))
                .child(
                    div()
                        .w(px(320.))
                        .h(px(454.))
                        .rounded(px(10.))
                        .overflow_hidden()
                        .bg(rgb(0x181a22))
                        .child(shimmer()),
                )
                .child(
                    div()
                        .text_size(px(theme::SMALL))
                        .text_color(theme::on_art_dim())
                        .child("Loading chapter…"),
                )
                .into_any_element(),
            ChapterState::Failed(err) => div()
                .size_full()
                .bg(rgb(STAGE_BG))
                .flex()
                .items_center()
                .justify_center()
                .p(px(24.))
                .child(
                    div()
                        .max_w(px(480.))
                        .p(px(28.))
                        .rounded(px(16.))
                        .bg(if light {
                            theme::control()
                        } else {
                            theme::deep()
                        })
                        .border_1()
                        .border_color(theme::line())
                        .when(light, |d| d.shadow(theme::shadow_md()))
                        .flex()
                        .flex_col()
                        .items_center()
                        .gap(px(12.))
                        .child(
                            div()
                                .text_size(px(theme::SECTION))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme::text())
                                .child("Couldn't reach MangaDex"),
                        )
                        .child(
                            div()
                                .text_size(px(theme::SMALL))
                                .text_color(theme::text_dim())
                                .child(err.clone()),
                        )
                        .child(
                            button("reader-chapter-retry", "Try again")
                                .kind(ButtonKind::Secondary)
                                .compact()
                                .on_click(cx.listener(|reader, _, _, cx| {
                                    let id = reader.chapter_id.clone();
                                    let target = reader.start_target;
                                    reader.open_chapter(id, target, cx);
                                })),
                        ),
                )
                .into_any_element(),
            ChapterState::Ready(_) if self.page_count() == 0 => div()
                .size_full()
                .bg(rgb(STAGE_BG))
                .flex()
                .items_center()
                .justify_center()
                .text_color(theme::on_art_dim())
                .child("This chapter has no pages available on MangaDex.")
                .into_any_element(),
            ChapterState::Ready(_) => match self.mode {
                ReaderMode::Pages => self.render_pages_stage(window, cx),
                ReaderMode::Scroll => self.render_scroll_stage(window, cx),
            },
        }
    }

    fn render_chapter_picker(&self, cx: &mut Context<Self>) -> AnyElement {
        let light = theme::is_light();
        let readable = self.readable_chapters();
        let total = readable.len();
        let current_id = self.chapter_id.clone();

        let body: AnyElement = if readable.is_empty() {
            div()
                .py(px(28.))
                .flex()
                .justify_center()
                .text_size(px(theme::SMALL))
                .text_color(theme::text_muted())
                .child("No readable chapters available.")
                .into_any_element()
        } else {
            let list_h = (total.min(CHAPTER_ROWS_SHOWN) as f32 * CHAPTER_ROW_H).max(CHAPTER_ROW_H);
            uniform_list(
                "reader-chapter-list",
                total,
                cx.processor(move |_, range: Range<usize>, _, cx| {
                    let mut rows = Vec::with_capacity(range.len());
                    for idx in range {
                        let ch = &readable[idx];
                        let is_current = ch.id == current_id;
                        let ch_id = ch.id.clone();
                        let heading =
                            format_chapter_heading(ch.chapter.as_deref(), ch.title.as_deref());
                        let group = ch
                            .group
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string);
                        let pages_label = format!("{}p", ch.pages);
                        rows.push(
                            div().pb(px(4.)).child(
                                div()
                                    .id(("reader-ch-row", idx))
                                    .h(px(CHAPTER_ROW_H - 4.))
                                    .px(px(12.))
                                    .rounded(px(9.))
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap(px(10.))
                                    .cursor_pointer()
                                    .border_1()
                                    .border_color(if is_current {
                                        theme::accent()
                                    } else {
                                        gpui::transparent_black().into()
                                    })
                                    .bg(if is_current {
                                        theme::accent_alpha(0.15)
                                    } else if light {
                                        theme::night().into()
                                    } else {
                                        theme::raised().into()
                                    })
                                    .hover(move |s| {
                                        if is_current {
                                            s.bg(theme::accent_alpha(0.22))
                                        } else if light {
                                            s.bg(theme::ghost_hover())
                                        } else {
                                            s.bg(theme::raised_hover())
                                        }
                                    })
                                    .on_click(cx.listener(move |reader, _, _, cx| {
                                        if reader.chapter_id == ch_id {
                                            reader.close_overlay(cx);
                                        } else {
                                            reader.open_chapter(
                                                ch_id.clone(),
                                                StartTarget::Page(0),
                                                cx,
                                            );
                                        }
                                    }))
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .flex()
                                            .flex_col()
                                            .gap(px(2.))
                                            .child(
                                                div()
                                                    .truncate()
                                                    .text_size(px(theme::SMALL))
                                                    .font_weight(if is_current {
                                                        FontWeight::BOLD
                                                    } else {
                                                        FontWeight::MEDIUM
                                                    })
                                                    .text_color(if is_current {
                                                        theme::accent()
                                                    } else {
                                                        theme::text()
                                                    })
                                                    .child(heading),
                                            )
                                            .children(group.map(|g| {
                                                div()
                                                    .truncate()
                                                    .text_size(px(11.))
                                                    .text_color(theme::text_muted())
                                                    .child(g)
                                            })),
                                    )
                                    .child(
                                        div()
                                            .flex_none()
                                            .flex()
                                            .items_center()
                                            .gap(px(8.))
                                            .child(
                                                div()
                                                    .text_size(px(12.))
                                                    .text_color(theme::text_muted())
                                                    .child(pages_label),
                                            )
                                            .when(is_current, |d| {
                                                d.child(
                                                    icon("check")
                                                        .size(px(15.))
                                                        .text_color(theme::accent()),
                                                )
                                            }),
                                    ),
                            ),
                        );
                    }
                    rows
                }),
            )
            .track_scroll(self.chapter_picker_scroll.clone())
            .h(px(list_h))
            .into_any_element()
        };

        self.render_modal_scrim(
            "reader-chapters-scrim",
            div()
                .id("reader-chapters-dialog")
                .w(px(460.))
                .max_w(relative(0.92))
                .p(px(20.))
                .rounded(px(14.))
                .bg(if light {
                    theme::control()
                } else {
                    theme::night()
                })
                .border_1()
                .border_color(theme::line())
                .when(!light, |d| d.shadow_lg())
                .when(light, |d| d.shadow(theme::shadow_lg()))
                .flex()
                .flex_col()
                .gap(px(14.))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_mouse_up(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(|_, _, cx| cx.stop_propagation())
                .on_scroll_wheel(|_, _, cx| cx.stop_propagation())
                .child(self.render_dialog_header("Chapters", format!("{total} readable"), cx))
                .child(body)
                .into_any_element(),
            cx,
        )
    }

    fn render_page_picker(&self, cx: &mut Context<Self>) -> AnyElement {
        let light = theme::is_light();
        let count = self.page_count();
        let rows = page_grid_rows(count, PAGE_GRID_COLUMNS);
        let row_count = rows.len();
        let current_page = (!self.is_interstitial()).then_some(self.page);

        let body: AnyElement = if count == 0 {
            div()
                .py(px(24.))
                .flex()
                .justify_center()
                .text_size(px(theme::SMALL))
                .text_color(theme::text_muted())
                .child("No pages available.")
                .into_any_element()
        } else {
            let list_h =
                (row_count.min(PAGE_GRID_ROWS_SHOWN) as f32 * PAGE_GRID_ROW_H).max(PAGE_GRID_ROW_H);
            uniform_list(
                "reader-page-grid",
                row_count,
                cx.processor(move |_, range: Range<usize>, _, cx| {
                    let mut out = Vec::with_capacity(range.len());
                    for r in range {
                        let row_range = rows[r].clone();
                        let filled = row_range.len();
                        let mut line = div().flex().gap(px(6.)).pb(px(6.));
                        for page_idx in row_range {
                            let is_current = current_page == Some(page_idx);
                            line = line.child(
                                div()
                                    .id(("reader-page-btn", page_idx as usize))
                                    .flex_1()
                                    .h(px(PAGE_GRID_ROW_H - 6.))
                                    .rounded(px(8.))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .cursor_pointer()
                                    .text_size(px(theme::SMALL))
                                    .font_weight(if is_current {
                                        FontWeight::BOLD
                                    } else {
                                        FontWeight::MEDIUM
                                    })
                                    .bg(if is_current {
                                        theme::accent()
                                    } else if light {
                                        theme::night()
                                    } else {
                                        theme::raised()
                                    })
                                    .text_color(if is_current {
                                        theme::on_accent()
                                    } else {
                                        theme::text()
                                    })
                                    .when(light && !is_current, |d| {
                                        d.border_1().border_color(theme::line())
                                    })
                                    .hover(move |s| {
                                        if is_current {
                                            s.bg(theme::accent_hover())
                                        } else if light {
                                            s.bg(theme::ghost_hover())
                                        } else {
                                            s.bg(theme::raised_hover())
                                        }
                                    })
                                    .on_click(cx.listener(move |reader, _, _, cx| {
                                        reader.go_to_page(page_idx, cx);
                                        reader.close_overlay(cx);
                                    }))
                                    .child((page_idx + 1).to_string()),
                            );
                        }
                        for _ in filled..PAGE_GRID_COLUMNS {
                            line = line.child(div().flex_1());
                        }
                        out.push(line);
                    }
                    out
                }),
            )
            .track_scroll(self.page_picker_scroll.clone())
            .h(px(list_h))
            .into_any_element()
        };

        self.render_modal_scrim(
            "reader-pages-scrim",
            div()
                .id("reader-pages-dialog")
                .w(px(420.))
                .max_w(relative(0.92))
                .p(px(20.))
                .rounded(px(14.))
                .bg(if light {
                    theme::control()
                } else {
                    theme::night()
                })
                .border_1()
                .border_color(theme::line())
                .when(!light, |d| d.shadow_lg())
                .when(light, |d| d.shadow(theme::shadow_lg()))
                .flex()
                .flex_col()
                .gap(px(14.))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_mouse_up(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(|_, _, cx| cx.stop_propagation())
                .on_scroll_wheel(|_, _, cx| cx.stop_propagation())
                .child(self.render_dialog_header("Jump to page", format!("{count} pages"), cx))
                .child(body)
                .into_any_element(),
            cx,
        )
    }

    fn render_settings_popover(&self, cx: &mut Context<Self>) -> AnyElement {
        let light = theme::is_light();

        let mode_row = div()
            .flex()
            .flex_col()
            .gap(px(6.))
            .child(pref_label("Reading style"))
            .child(
                div()
                    .flex()
                    .p(px(3.))
                    .gap(px(3.))
                    .rounded(px(9.))
                    .bg(theme::track())
                    .children(ReaderMode::ALL.iter().map(|&m| {
                        let active = self.mode == m;
                        seg_item(("pref-mode", m as usize), m.label(), active, light)
                            .on_click(cx.listener(move |reader, _, _, cx| reader.set_mode(m, cx)))
                    })),
            );

        let dir_row = div()
            .flex()
            .flex_col()
            .gap(px(6.))
            .child(pref_label("Reading direction"))
            .child(
                div()
                    .flex()
                    .p(px(3.))
                    .gap(px(3.))
                    .rounded(px(9.))
                    .bg(theme::track())
                    .children(ReadingDirection::ALL.iter().map(|&d| {
                        let active = self.direction == d;
                        seg_item(("pref-dir", d as usize), d.label(), active, light).on_click(
                            cx.listener(move |reader, _, _, cx| reader.set_direction(d, cx)),
                        )
                    })),
            );

        let fit_row = div()
            .flex()
            .flex_col()
            .gap(px(6.))
            .child(pref_label("Image fit"))
            .child(
                div()
                    .flex()
                    .p(px(3.))
                    .gap(px(3.))
                    .rounded(px(9.))
                    .bg(theme::track())
                    .children(ImageFit::ALL.iter().map(|&f| {
                        let active = self.image_fit == f;
                        seg_item(("pref-fit", f as usize), f.label(), active, light).on_click(
                            cx.listener(move |reader, _, _, cx| reader.set_image_fit(f, cx)),
                        )
                    })),
            );

        let gap_row = div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(14.))
            .pt(px(4.))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .child(pref_label("Gap between images"))
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(theme::text_muted())
                            .child("Spacing in Long strip mode"),
                    ),
            )
            .child(
                reader_switch("pref-strip-gap", self.strip_gap)
                    .on_click(cx.listener(|reader, _, _, cx| reader.toggle_strip_gap(cx))),
            );

        let saver_row = div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(14.))
            .pt(px(2.))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .child(pref_label("Data saver"))
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(theme::text_muted())
                            .child("Compressed pages from MangaDex"),
                    ),
            )
            .child(
                reader_switch("pref-data-saver", self.data_saver)
                    .on_click(cx.listener(|reader, _, _, cx| reader.toggle_data_saver(cx))),
            );

        div()
            .id("reader-settings-backdrop")
            .absolute()
            .top(px(TOP_BAR_H))
            .left_0()
            .right_0()
            .bottom_0()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_mouse_up(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_scroll_wheel(|_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(|reader, _, _, cx| reader.close_overlay(cx)))
            .child(
                div()
                    .id("reader-settings-popover")
                    .absolute()
                    .top(px(10.))
                    .right(px(14.))
                    .w(px(336.))
                    .max_w(relative(0.92))
                    .p(px(18.))
                    .rounded(px(14.))
                    .bg(if light {
                        theme::control()
                    } else {
                        theme::night()
                    })
                    .border_1()
                    .border_color(theme::line())
                    .when(!light, |d| d.shadow_lg())
                    .when(light, |d| d.shadow(theme::shadow_lg()))
                    .flex()
                    .flex_col()
                    .gap(px(14.))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_mouse_up(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(|_, _, cx| cx.stop_propagation())
                    .on_scroll_wheel(|_, _, cx| cx.stop_propagation())
                    .child(self.render_dialog_header("Reader settings", String::new(), cx))
                    .child(mode_row)
                    .child(dir_row)
                    .child(fit_row)
                    .child(div().h(px(1.)).w_full().bg(theme::line()))
                    .child(gap_row)
                    .child(saver_row),
            )
            .into_any_element()
    }

    fn render_dialog_header(
        &self,
        title: &'static str,
        subtitle: String,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(12.))
            .child(
                div()
                    .flex()
                    .items_baseline()
                    .gap(px(10.))
                    .child(
                        div()
                            .font_family(theme::DISPLAY_FONT)
                            .text_size(px(22.))
                            .font_weight(FontWeight::BOLD)
                            .text_color(theme::text())
                            .child(title),
                    )
                    .when(!subtitle.is_empty(), |d| {
                        d.child(
                            div()
                                .text_size(px(theme::SMALL))
                                .text_color(theme::text_muted())
                                .child(subtitle),
                        )
                    }),
            )
            .child(
                div()
                    .id("reader-dialog-close")
                    .size(px(28.))
                    .rounded(px(7.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .hover(|s| s.bg(theme::ghost_hover()))
                    .on_click(cx.listener(|reader, _, _, cx| reader.close_overlay(cx)))
                    .child(icon("x").size(px(15.)).text_color(theme::text_dim())),
            )
    }

    fn render_modal_scrim(
        &self,
        id: &'static str,
        dialog: AnyElement,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        div()
            .id(id)
            .absolute()
            .inset_0()
            .bg(theme::scrim())
            .flex()
            .items_center()
            .justify_center()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_mouse_up(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_scroll_wheel(|_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(|reader, _, _, cx| reader.close_overlay(cx)))
            .child(dialog)
            .into_any_element()
    }

    fn render_overlay(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        match self.overlay {
            ActiveOverlay::None => None,
            ActiveOverlay::Chapters => Some(self.render_chapter_picker(cx)),
            ActiveOverlay::Pages => Some(self.render_page_picker(cx)),
            ActiveOverlay::Settings => Some(self.render_settings_popover(cx)),
        }
    }
}

fn pref_label(text: &'static str) -> impl IntoElement {
    div()
        .text_size(px(theme::SMALL))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(theme::text())
        .child(text)
}

fn seg_item(
    id: (&'static str, usize),
    label: &'static str,
    active: bool,
    light: bool,
) -> gpui::Stateful<gpui::Div> {
    let base = div()
        .id(id)
        .flex_1()
        .h(px(32.))
        .px(px(10.))
        .rounded(px(7.))
        .flex()
        .items_center()
        .justify_center()
        .text_size(px(theme::SMALL))
        .font_weight(FontWeight::SEMIBOLD)
        .whitespace_nowrap()
        .child(label);
    if active {
        base.bg(if light {
            theme::control()
        } else {
            theme::raised_hover()
        })
        .text_color(theme::text())
        .when(light, |s| s.shadow(theme::shadow_sm()))
    } else {
        base.text_color(if light {
            theme::text_dim()
        } else {
            theme::text_muted()
        })
        .cursor_pointer()
        .hover(|s| s.text_color(theme::text()))
    }
}

fn reader_switch(id: &'static str, on: bool) -> gpui::Stateful<gpui::Div> {
    let light = theme::is_light();
    div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .w(px(44.))
        .h(px(26.))
        .p(if light && !on { px(2.) } else { px(3.) })
        .rounded_full()
        .cursor_pointer()
        .bg(if on {
            theme::accent()
        } else if light {
            theme::track()
        } else {
            theme::raised()
        })
        .when(light && !on, |d| {
            d.border_1().border_color(theme::control_border())
        })
        .when(on, |d| d.justify_end())
        .child(
            div()
                .size(px(20.))
                .rounded_full()
                .bg(if light {
                    theme::control()
                } else if on {
                    theme::on_accent()
                } else {
                    theme::text_dim()
                })
                .when(light, |d| d.shadow(theme::shadow_sm())),
        )
}

impl Render for MangaReader {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.needs_focus {
            self.needs_focus = false;
            window.focus(&self.focus);
        }
        if !self.retired_images.is_empty() {
            let retired = std::mem::take(&mut self.retired_images);
            window.on_next_frame(move |window, _| {
                for image in retired {
                    let _ = window.drop_image(image);
                }
            });
        }
        if self.mode == ReaderMode::Scroll {
            self.sync_scroll_position(window, cx);
        }

        let show_bar = self.chrome_visible || !self.may_hide_chrome();
        let overlay = self.render_overlay(cx);

        div()
            .id("manga-reader")
            .key_context(CONTEXT)
            .track_focus(&self.focus)
            .relative()
            .size_full()
            .overflow_hidden()
            .bg(rgb(STAGE_BG))
            .on_mouse_move(cx.listener(|reader, ev: &MouseMoveEvent, _, cx| {
                reader.handle_mouse_move(ev, cx);
            }))
            .on_action(cx.listener(|reader, _: &EscapeKey, _, cx| reader.handle_escape(cx)))
            .on_action(cx.listener(|reader, _: &RightKey, _, cx| {
                reader.show_chrome(cx);
                if reader.overlay != ActiveOverlay::None {
                    return;
                }
                let delta = arrow_step_delta(ArrowKey::Right, reader.direction);
                match reader.mode {
                    ReaderMode::Pages => reader.step_delta(delta, cx),
                    ReaderMode::Scroll if delta > 0 => reader.go_next_chapter(cx),
                    ReaderMode::Scroll => reader.go_prev_chapter(cx),
                }
            }))
            .on_action(cx.listener(|reader, _: &LeftKey, _, cx| {
                reader.show_chrome(cx);
                if reader.overlay != ActiveOverlay::None {
                    return;
                }
                let delta = arrow_step_delta(ArrowKey::Left, reader.direction);
                match reader.mode {
                    ReaderMode::Pages => reader.step_delta(delta, cx),
                    ReaderMode::Scroll if delta > 0 => reader.go_next_chapter(cx),
                    ReaderMode::Scroll => reader.go_prev_chapter(cx),
                }
            }))
            .on_action(cx.listener(|reader, _: &SpaceKey, window, cx| {
                reader.show_chrome(cx);
                if reader.overlay != ActiveOverlay::None {
                    return;
                }
                match reader.mode {
                    ReaderMode::Pages => reader.step_delta(1, cx),
                    ReaderMode::Scroll => reader.scroll_by_viewport(1.0, window, cx),
                }
            }))
            .on_action(cx.listener(|reader, _: &PageDownKey, window, cx| {
                reader.show_chrome(cx);
                if reader.overlay != ActiveOverlay::None {
                    return;
                }
                match reader.mode {
                    ReaderMode::Pages => reader.step_delta(1, cx),
                    ReaderMode::Scroll => reader.scroll_by_viewport(1.0, window, cx),
                }
            }))
            .on_action(cx.listener(|reader, _: &PageUpKey, window, cx| {
                reader.show_chrome(cx);
                if reader.overlay != ActiveOverlay::None {
                    return;
                }
                match reader.mode {
                    ReaderMode::Pages => reader.step_delta(-1, cx),
                    ReaderMode::Scroll => reader.scroll_by_viewport(-1.0, window, cx),
                }
            }))
            .on_action(cx.listener(|reader, _: &ScrollDownKey, window, cx| {
                reader.show_chrome(cx);
                if reader.overlay != ActiveOverlay::None {
                    return;
                }
                match reader.mode {
                    ReaderMode::Scroll => reader.scroll_by_viewport(1.0, window, cx),
                    ReaderMode::Pages if reader.image_fit == ImageFit::Width => {
                        reader.scroll_single_page(1.0, window, cx);
                    }
                    ReaderMode::Pages => {}
                }
            }))
            .on_action(cx.listener(|reader, _: &ScrollUpKey, window, cx| {
                reader.show_chrome(cx);
                if reader.overlay != ActiveOverlay::None {
                    return;
                }
                match reader.mode {
                    ReaderMode::Scroll => reader.scroll_by_viewport(-1.0, window, cx),
                    ReaderMode::Pages if reader.image_fit == ImageFit::Width => {
                        reader.scroll_single_page(-1.0, window, cx);
                    }
                    ReaderMode::Pages => {}
                }
            }))
            .on_action(cx.listener(|reader, _: &HomeKey, window, cx| {
                reader.show_chrome(cx);
                if reader.overlay != ActiveOverlay::None {
                    return;
                }
                match reader.mode {
                    ReaderMode::Pages => reader.go_to_page(0, cx),
                    ReaderMode::Scroll => reader.scroll_to_top(window, cx),
                }
            }))
            .on_action(cx.listener(|reader, _: &EndKey, window, cx| {
                reader.show_chrome(cx);
                if reader.overlay != ActiveOverlay::None {
                    return;
                }
                match reader.mode {
                    ReaderMode::Pages => {
                        let count = reader.page_count();
                        if count > 0 {
                            reader.go_to_page(count - 1, cx);
                        }
                    }
                    ReaderMode::Scroll => reader.scroll_to_bottom(window, cx),
                }
            }))
            .child(self.render_stage(window, cx))
            .when(show_bar, |d| d.child(self.render_top_bar(cx)))
            .children(overlay)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chapter(id: &str, pages: u32, external_url: Option<&str>) -> Chapter {
        Chapter {
            id: id.into(),
            chapter: Some(id.into()),
            title: None,
            volume: None,
            language: "en".into(),
            group: None,
            published_at: None,
            pages,
            external_url: external_url.map(Into::into),
        }
    }

    #[test]
    fn step_within_chapter() {
        assert_eq!(step(PagePos { page: 2 }, 1, 10, true, true), Step::Page(3));
        assert_eq!(step(PagePos { page: 2 }, -1, 10, true, true), Step::Page(1));
    }

    #[test]
    fn step_past_end() {
        assert_eq!(
            step(PagePos { page: 9 }, 1, 10, true, true),
            Step::Interstitial
        );
        assert_eq!(
            step(PagePos { page: 10 }, 1, 10, true, true),
            Step::NextChapter
        );
        assert_eq!(
            step(PagePos { page: 10 }, -1, 10, true, true),
            Step::Page(9)
        );
        assert_eq!(step(PagePos { page: 9 }, 1, 10, true, false), Step::Stay);
        assert_eq!(step(PagePos { page: 10 }, 1, 10, true, false), Step::Stay);
    }

    #[test]
    fn step_with_end_card_shows_caught_up_without_next_chapter() {
        assert_eq!(
            step_with_end_card(PagePos { page: 9 }, 1, 10, true, false),
            Step::Interstitial
        );
        // Once on the caught-up card, stepping forward again stays put.
        assert_eq!(
            step_with_end_card(PagePos { page: 10 }, 1, 10, true, false),
            Step::Stay
        );
        // Stepping back from the caught-up card returns to the last page.
        assert_eq!(
            step_with_end_card(PagePos { page: 10 }, -1, 10, true, false),
            Step::Page(9)
        );
    }

    #[test]
    fn step_before_start() {
        assert_eq!(
            step(PagePos { page: 0 }, -1, 10, true, true),
            Step::PrevChapterLast
        );
        assert_eq!(step(PagePos { page: 0 }, -1, 10, false, true), Step::Stay);
    }

    #[test]
    fn arrow_step_respects_reading_direction() {
        assert_eq!(arrow_step_delta(ArrowKey::Right, ReadingDirection::Ltr), 1);
        assert_eq!(arrow_step_delta(ArrowKey::Left, ReadingDirection::Ltr), -1);
        assert_eq!(arrow_step_delta(ArrowKey::Left, ReadingDirection::Rtl), 1);
        assert_eq!(arrow_step_delta(ArrowKey::Right, ReadingDirection::Rtl), -1);
    }

    #[test]
    fn stage_click_zones_respect_thirds_and_direction() {
        // Stage from x = 100..1000 (width = 900; thirds at 400 and 700).
        assert_eq!(
            stage_click_action(200.0, 100.0, 900.0, ReadingDirection::Ltr),
            StageClick::Prev
        );
        assert_eq!(
            stage_click_action(550.0, 100.0, 900.0, ReadingDirection::Ltr),
            StageClick::ToggleChrome
        );
        assert_eq!(
            stage_click_action(850.0, 100.0, 900.0, ReadingDirection::Ltr),
            StageClick::Next
        );

        // RTL swaps left and right thirds while middle still toggles chrome.
        assert_eq!(
            stage_click_action(200.0, 100.0, 900.0, ReadingDirection::Rtl),
            StageClick::Next
        );
        assert_eq!(
            stage_click_action(550.0, 100.0, 900.0, ReadingDirection::Rtl),
            StageClick::ToggleChrome
        );
        assert_eq!(
            stage_click_action(850.0, 100.0, 900.0, ReadingDirection::Rtl),
            StageClick::Prev
        );
    }

    #[test]
    fn end_of_chapter_state_reports_next_or_caught_up() {
        let mut ch1 = chapter("1", 18, None);
        ch1.title = Some("Arrival".into());
        let mut ch2 = chapter("2", 20, None);
        ch2.title = Some("Departure".into());
        let external = chapter("3", 0, Some("https://publisher.example/3"));
        let chapters = vec![ch1, ch2, external];

        assert_eq!(
            end_of_chapter_state(&chapters, "1"),
            EndOfChapter::NextChapter {
                heading: "End of Ch. 1".into(),
                next_heading: "Ch. 2".into(),
                next_title: Some("Departure".into()),
            }
        );
        // Chapter 3 is external/unreadable, so chapter 2 is caught up.
        assert_eq!(
            end_of_chapter_state(&chapters, "2"),
            EndOfChapter::CaughtUp {
                heading: "End of Ch. 2".into(),
            }
        );
        let oneshot = Chapter {
            id: "os".into(),
            chapter: None,
            pages: 32,
            ..Default::default()
        };
        assert_eq!(format_end_of_chapter(Some(&oneshot)), "End of Oneshot");
        assert_eq!(format_end_of_chapter(None), "End of chapter");
    }

    #[test]
    fn page_grid_layout_chunks_pages_cleanly() {
        assert!(page_grid_rows(0, 6).is_empty());
        assert_eq!(page_grid_rows(1, 6), vec![0..1]);
        assert_eq!(page_grid_rows(6, 6), vec![0..6]);
        assert_eq!(page_grid_rows(14, 6), vec![0..6, 6..12, 12..14]);
        assert_eq!(page_grid_row_for(0, 6), 0);
        assert_eq!(page_grid_row_for(5, 6), 0);
        assert_eq!(page_grid_row_for(6, 6), 1);
        assert_eq!(page_grid_row_for(13, 6), 2);
    }

    #[test]
    fn scroll_page_size_respects_fit_modes() {
        let (w_width, h_width) = scroll_page_size(1280.0, 800.0, 1.5, ImageFit::Width);
        let (w_height, h_height) = scroll_page_size(1280.0, 800.0, 1.5, ImageFit::Height);
        assert!((w_width - 1248.0).abs() < 0.01);
        assert!((h_width - 1248.0 * 1.5).abs() < 0.01);
        assert!(h_height <= 800.0);
        assert!(w_height < w_width);
    }

    #[test]
    fn chrome_auto_hide_and_pointer_jitter() {
        assert!(should_auto_hide_chrome(true, true, false, false, false));
        assert!(!should_auto_hide_chrome(false, true, false, false, false));
        assert!(!should_auto_hide_chrome(true, false, false, false, false));
        assert!(!should_auto_hide_chrome(true, true, true, false, false));
        assert!(!should_auto_hide_chrome(true, true, false, true, false));
        assert!(!should_auto_hide_chrome(true, true, false, false, true));

        assert!(pointer_moved_enough(None, (10.0, 10.0)));
        assert!(!pointer_moved_enough(Some((10.0, 10.0)), (12.0, 11.0)));
        assert!(pointer_moved_enough(Some((10.0, 10.0)), (15.0, 10.0)));
    }

    #[test]
    fn neighbours_skip_other_groups_copies() {
        let copy = |id: &str, num: &str, group: &str| Chapter {
            chapter: Some(num.into()),
            group: Some(group.into()),
            ..chapter(id, 10, None)
        };
        let chapters = vec![
            copy("4a", "4", "A"),
            copy("4b", "4", "B"),
            copy("5a", "5", "A"),
            copy("5b", "5", "B"),
            copy("6b", "6", "B"),
            copy("6a", "6", "A"),
        ];
        // Reading group A's ch. 5: neighbours are ch. 4 and ch. 6, group A.
        assert_eq!(
            neighbours(&chapters, "5a"),
            (Some("4a".into()), Some("6a".into()))
        );
        // Group B's ch. 4 never offers group A's ch. 4 as "next".
        assert_eq!(neighbours(&chapters, "4b"), (None, Some("5b".into())));
        // No copy from the same group: the first copy of the neighbour wins.
        let lone = vec![copy("1a", "1", "A"), copy("2c", "2", "C")];
        assert_eq!(neighbours(&lone, "1a"), (None, Some("2c".into())));
    }

    #[test]
    fn neighbours_skips_unreadable() {
        let chapters = vec![
            chapter("1", 20, None),
            chapter("2", 0, Some("https://publisher.example/2")),
            chapter("3", 18, None),
            chapter("4", 0, None),
            chapter("5", 10, Some("https://publisher.example/5")),
            chapter("6", 24, None),
        ];
        assert_eq!(
            neighbours(&chapters, "3"),
            (Some("1".into()), Some("6".into()))
        );
        assert_eq!(neighbours(&chapters, "1"), (None, Some("3".into())));
        assert_eq!(neighbours(&chapters, "6"), (Some("3".into()), None));
        assert_eq!(neighbours(&chapters, "missing"), (None, None));
    }
}
