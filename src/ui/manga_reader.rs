//! Manga reader supporting Pages mode (default, one page at a time) and
//! Scroll mode (optional vertical continuous strip).

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{
    AnyElement, App, Bounds, Context, FocusHandle, FontWeight, IntoElement, KeyBinding,
    MouseButton, MouseUpEvent, ObjectFit, Pixels, RenderImage, ScrollDelta, ScrollHandle,
    ScrollWheelEvent, SharedString, Task, WeakEntity, Window, actions, canvas, div, img, point,
    prelude::*, px, rgb,
};

use crate::app::{AppState, Root};
use crate::db::{self, lock};
use crate::images;
use crate::manga;
use crate::mangadex::{self, AtHome, Chapter, RetryAction};
use crate::model::{MangaProgress, ReaderMode};
use crate::paths;
use crate::ui::components::button::{ButtonKind, button};
use crate::ui::components::icon::icon;
use crate::ui::components::image::shimmer;
use crate::ui::manga_title::format_chapter_heading;
use crate::ui::theme;

actions!(
    manga_reader,
    [
        NextKey,
        PrevKey,
        SpaceKey,
        PageDownKey,
        PageUpKey,
        ScrollDownKey,
        ScrollUpKey,
        LeaveReader,
    ]
);

const CONTEXT: &str = "MangaReader";
const TOP_BAR_H: f32 = 54.;
const SCROLL_MAX_W: f32 = 900.;
const SCROLL_PAGE_GAP: f32 = 12.;
const SCROLL_TOP_PAD: f32 = 20.;
const DEFAULT_ASPECT: f32 = 1.42;
/// The on-disk page cache is trimmed to this, oldest files first.
const PAGE_CACHE_MAX_BYTES: u64 = 512 * 1024 * 1024;
const SCROLL_SAVE_DEBOUNCE: Duration = Duration::from_secs(1);
const WHEEL_COOLDOWN: Duration = Duration::from_millis(140);
const WHEEL_PIXEL_THRESHOLD: f32 = 40.;
const STAGE_BG: u32 = 0x0b0b0d;

pub fn bind_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("right", NextKey, Some(CONTEXT)),
        KeyBinding::new("left", PrevKey, Some(CONTEXT)),
        KeyBinding::new("space", SpaceKey, Some(CONTEXT)),
        KeyBinding::new("pagedown", PageDownKey, Some(CONTEXT)),
        KeyBinding::new("pageup", PageUpKey, Some(CONTEXT)),
        KeyBinding::new("down", ScrollDownKey, Some(CONTEXT)),
        KeyBinding::new("up", ScrollUpKey, Some(CONTEXT)),
        KeyBinding::new("escape", LeaveReader, Some(CONTEXT)),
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
    data_saver: bool,
    language: String,
    cache_dir: PathBuf,
    manga_title: String,
    cover_url: Option<String>,
    chapters: Vec<Chapter>,
    chapter_state: ChapterState,
    /// Current 0-based page index; `== page_count()` indicates the interstitial.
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
    pending_scroll_to_page: Option<u32>,
    stage_bounds: Bounds<Pixels>,
    wheel_accum_y: f32,
    last_wheel_step: Option<Instant>,
    retired_images: Vec<Arc<RenderImage>>,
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
        let (mode, data_saver, language, cache_dir) = match cx.try_global::<AppState>() {
            Some(s) => (
                s.settings.manga_reader_mode,
                s.settings.manga_data_saver,
                s.settings.manga_language.clone(),
                s.cache_dir.join("manga_pages"),
            ),
            None => (
                ReaderMode::Pages,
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
            pending_scroll_to_page: None,
            stage_bounds: Bounds::default(),
            wheel_accum_y: 0.0,
            last_wheel_step: None,
            retired_images: Vec::new(),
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
        self.clear_pages();
        self.scroll_save_task = None;
        self.wheel_accum_y = 0.0;
        self.scroll.set_offset(point(px(0.), px(0.)));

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
        cx.notify();
    }

    fn current_chapter(&self) -> Option<&Chapter> {
        self.chapters.iter().find(|c| c.id == self.chapter_id)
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

    fn step_delta(&mut self, delta: i32, cx: &mut Context<Self>) {
        let count = self.page_count();
        let (prev, next) = self.chapter_neighbours();
        match step(
            PagePos { page: self.page },
            delta,
            count,
            prev.is_some(),
            next.is_some(),
        ) {
            Step::Page(p) => {
                self.page = p;
                self.ensure_pages_loaded(cx);
                self.maybe_prefetch_next(cx);
                self.persist_progress_async(cx);
                cx.notify();
            }
            Step::Interstitial => {
                self.page = count;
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
        if mode == ReaderMode::Scroll {
            self.pending_scroll_to_page = Some(self.page);
        }
        self.save_settings(cx);
        self.ensure_pages_loaded(cx);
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

    fn leave(&mut self, cx: &mut Context<Self>) {
        self.save_progress_now(cx);
        self.root.update(cx, |root, cx| root.back(cx)).ok();
    }

    fn scroll_by_viewport(&mut self, direction: f32, window: &Window, cx: &mut Context<Self>) {
        let mut vh = f32::from(self.scroll.bounds().size.height);
        if vh <= 1.0 {
            vh = (f32::from(window.viewport_size().height) - TOP_BAR_H).max(400.0);
        }
        let step_px = vh * 0.90;
        let current = self.scroll.offset();
        let next_y = (f32::from(current.y) - direction * step_px).min(0.0);
        self.scroll.set_offset(point(current.x, px(next_y)));
        self.sync_scroll_position(window, cx);
        cx.notify();
    }

    fn scroll_page_width(&self, window: &Window) -> f32 {
        let vw = f32::from(self.scroll.bounds().size.width);
        let w = if vw > 1.0 {
            vw
        } else {
            f32::from(window.viewport_size().width)
        };
        (w - 32.0).clamp(240.0, SCROLL_MAX_W)
    }

    fn scroll_page_height(&self, index: u32, page_w: f32) -> f32 {
        let aspect = match self.pages.get(&index) {
            Some(PageState::Loaded { aspect, .. }) => *aspect,
            _ => self.last_aspect,
        };
        (page_w * aspect).max(200.0)
    }

    fn page_top_y(&self, target: u32, page_w: f32) -> f32 {
        let mut y = SCROLL_TOP_PAD;
        for i in 0..target {
            y += self.scroll_page_height(i, page_w) + SCROLL_PAGE_GAP;
        }
        y
    }

    fn sync_scroll_position(&mut self, window: &Window, cx: &mut Context<Self>) {
        let count = self.page_count();
        if count == 0 || self.mode != ReaderMode::Scroll {
            return;
        }
        let page_w = self.scroll_page_width(window);
        if let Some(target) = self.pending_scroll_to_page.take() {
            let y = self.page_top_y(target.min(count - 1), page_w);
            self.scroll.set_offset(point(px(0.), px(-y)));
        }
        let mut vh = f32::from(self.scroll.bounds().size.height);
        if vh <= 1.0 {
            vh = (f32::from(window.viewport_size().height) - TOP_BAR_H).max(500.0);
        }
        let scroll_y = (-f32::from(self.scroll.offset().y)).max(0.0);
        let view_top = scroll_y;
        let view_mid = scroll_y + vh * 0.35;
        let view_bottom = scroll_y + vh;

        let mut y = SCROLL_TOP_PAD;
        let mut vis_first = None;
        let mut vis_last = 0u32;
        let mut current_page = self.page.min(count - 1);
        for i in 0..count {
            let h = self.scroll_page_height(i, page_w);
            let bottom = y + h;
            if bottom >= view_top && y <= view_bottom {
                if vis_first.is_none() {
                    vis_first = Some(i);
                }
                vis_last = i;
            }
            if y <= view_mid && view_mid < bottom + SCROLL_PAGE_GAP {
                current_page = i;
            }
            y = bottom + SCROLL_PAGE_GAP;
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
        let stage_x = f32::from(self.stage_bounds.origin.x);
        let stage_w = f32::from(self.stage_bounds.size.width);
        let mid_x = if stage_w > 1.0 {
            stage_x + stage_w * 0.5
        } else {
            f32::from(window.viewport_size().width) * 0.5
        };
        if f32::from(ev.position.x) >= mid_x {
            self.step_delta(1, cx);
        } else {
            self.step_delta(-1, cx);
        }
    }

    fn handle_pages_wheel(&mut self, ev: &ScrollWheelEvent, cx: &mut Context<Self>) {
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

    fn chapter_label(&self) -> String {
        match self.current_chapter() {
            Some(ch) => format_chapter_heading(ch.chapter.as_deref(), ch.title.as_deref()),
            None => "Chapter".into(),
        }
    }

    fn next_chapter_interstitial_heading(&self) -> (String, Option<String>) {
        let (_, Some(next_id)) = self.chapter_neighbours() else {
            return ("Next chapter".into(), None);
        };
        let Some(ch) = self.chapters.iter().find(|c| c.id == next_id) else {
            return ("Next chapter".into(), None);
        };
        let heading = match ch
            .chapter
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(n) => format!("Chapter {n}"),
            None => "Next chapter".into(),
        };
        let title = ch
            .title
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        (heading, title)
    }

    fn render_top_bar(&self, cx: &mut Context<Self>) -> AnyElement {
        let (prev, next) = self.chapter_neighbours();
        let count = self.page_count();
        let page_counter: Option<SharedString> = if self.mode == ReaderMode::Pages && count > 0 {
            if self.is_interstitial() {
                Some("Next".into())
            } else {
                Some(format!("{} / {count}", self.page + 1).into())
            }
        } else {
            None
        };

        let mode_btn = |id: &'static str, label: &'static str, mode: ReaderMode| {
            let active = self.mode == mode;
            div()
                .id(id)
                .flex()
                .items_center()
                .h(px(28.))
                .px(px(10.))
                .rounded(px(6.))
                .text_size(px(12.))
                .font_weight(FontWeight::SEMIBOLD)
                .cursor_pointer()
                .bg(if active {
                    theme::raised_hover()
                } else {
                    gpui::transparent_black().into()
                })
                .text_color(if active {
                    theme::text()
                } else {
                    theme::text_muted()
                })
                .hover(|s| s.text_color(theme::text()))
                .on_click(cx.listener(move |reader, _, _, cx| reader.set_mode(mode, cx)))
                .child(label)
        };

        let data_saver_btn = div()
            .id("reader-data-saver")
            .flex()
            .items_center()
            .h(px(32.))
            .px(px(10.))
            .rounded(px(8.))
            .cursor_pointer()
            .text_size(px(12.))
            .font_weight(FontWeight::SEMIBOLD)
            .bg(if self.data_saver {
                theme::accent()
            } else {
                theme::raised()
            })
            .text_color(if self.data_saver {
                theme::on_accent()
            } else {
                theme::text_dim()
            })
            .hover(|s| {
                if self.data_saver {
                    s.bg(theme::accent_hover())
                } else {
                    s.bg(theme::raised_hover()).text_color(theme::text())
                }
            })
            .on_click(cx.listener(|reader, _, _, cx| reader.toggle_data_saver(cx)))
            .child("Data saver");

        div()
            .flex_none()
            .h(px(TOP_BAR_H))
            .px(px(16.))
            .bg(theme::deep())
            .border_b_1()
            .border_color(theme::line())
            .flex()
            .items_center()
            .justify_between()
            .gap(px(12.))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap(px(12.))
                    .child(
                        div()
                            .id("reader-back")
                            .flex_none()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .h(px(32.))
                            .px(px(10.))
                            .rounded(px(8.))
                            .cursor_pointer()
                            .text_size(px(theme::SMALL))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme::text_dim())
                            .hover(|s| s.bg(theme::raised()).text_color(theme::text()))
                            .on_click(cx.listener(|reader, _, _, cx| reader.leave(cx)))
                            .child(
                                icon("arrow-left")
                                    .size(px(16.))
                                    .text_color(theme::text_dim()),
                            )
                            .child("Back"),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_size(px(theme::SMALL))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme::text())
                            .child(self.chapter_label()),
                    ),
            )
            .child(
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .children(page_counter.map(|counter| {
                        div()
                            .px(px(8.))
                            .text_size(px(theme::SMALL))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme::text_dim())
                            .child(counter)
                    }))
                    .child(
                        button("reader-prev-ch", "Prev ch.")
                            .kind(ButtonKind::Secondary)
                            .compact()
                            .disabled(prev.is_none())
                            .on_click(cx.listener(|reader, _, _, cx| reader.go_prev_chapter(cx))),
                    )
                    .child(
                        button("reader-next-ch", "Next ch.")
                            .kind(ButtonKind::Secondary)
                            .compact()
                            .disabled(next.is_none())
                            .on_click(cx.listener(|reader, _, _, cx| reader.go_next_chapter(cx))),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .p(px(2.))
                            .gap(px(2.))
                            .rounded(px(8.))
                            .bg(theme::raised())
                            .child(mode_btn("reader-mode-pages", "Pages", ReaderMode::Pages))
                            .child(mode_btn("reader-mode-scroll", "Scroll", ReaderMode::Scroll)),
                    )
                    .child(data_saver_btn),
            )
            .into_any_element()
    }

    fn render_page_error(&self, index: u32, cx: &mut Context<Self>) -> AnyElement {
        div()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(12.))
            .p(px(24.))
            .child(
                div()
                    .text_size(px(theme::BODY))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme::text())
                    .child("Couldn't load this page"),
            )
            .child(
                div()
                    .on_mouse_up(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(
                        button(("page-retry", index as usize), "Retry")
                            .kind(ButtonKind::Secondary)
                            .compact()
                            .on_click(cx.listener(move |reader, _, _, cx| {
                                reader.start_page_load(index, true, cx);
                            })),
                    ),
            )
            .into_any_element()
    }

    fn render_pages_stage(&self, cx: &mut Context<Self>) -> AnyElement {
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

        let content: AnyElement = if self.is_interstitial() {
            let (heading, title) = self.next_chapter_interstitial_heading();
            div()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(12.))
                .p(px(32.))
                .rounded(px(16.))
                .bg(theme::deep())
                .border_1()
                .border_color(theme::line())
                .child(
                    div()
                        .text_size(px(12.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme::text_muted())
                        .child("UP NEXT"),
                )
                .child(
                    div()
                        .font_family(theme::DISPLAY_FONT)
                        .text_size(px(28.))
                        .font_weight(FontWeight::BOLD)
                        .text_color(theme::text())
                        .child(heading),
                )
                .children(title.map(|t| {
                    div()
                        .text_size(px(theme::BODY))
                        .text_color(theme::text_dim())
                        .child(t)
                }))
                .child(
                    div()
                        .pt(px(8.))
                        .text_size(px(theme::SMALL))
                        .text_color(theme::text_muted())
                        .child("Click right or press → to continue"),
                )
                .into_any_element()
        } else {
            let idx = self.page;
            match self.pages.get(&idx) {
                Some(PageState::Loaded { image, .. }) => img(image.clone())
                    .size_full()
                    .object_fit(ObjectFit::Contain)
                    .into_any_element(),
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
                            .child(shimmer()),
                    )
                    .child(
                        div()
                            .text_size(px(theme::SMALL))
                            .text_color(theme::text_muted())
                            .child(format!("Loading page {}…", idx + 1)),
                    )
                    .into_any_element(),
            }
        };

        div()
            .id("reader-pages-stage")
            .relative()
            .flex_1()
            .min_h_0()
            .w_full()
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
            .into_any_element()
    }

    fn render_scroll_stage(&self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let count = self.page_count();
        let page_w = self.scroll_page_width(window);
        let (_, next) = self.chapter_neighbours();

        let mut strip = div()
            .w(px(page_w))
            .mx_auto()
            .pt(px(SCROLL_TOP_PAD))
            .pb(px(48.))
            .flex()
            .flex_col()
            .gap(px(SCROLL_PAGE_GAP));

        for idx in 0..count {
            let h = self.scroll_page_height(idx, page_w);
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
                    .rounded(px(10.))
                    .bg(theme::deep())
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
                    .bg(theme::deep())
                    .child(shimmer())
                    .into_any_element(),
            };
            strip = strip.child(slot);
        }

        if next.is_some() {
            let (heading, _) = self.next_chapter_interstitial_heading();
            strip = strip.child(
                div().pt(px(16.)).flex().justify_center().child(
                    button("scroll-next-chapter", format!("Continue to {heading}"))
                        .kind(ButtonKind::Primary)
                        .on_click(cx.listener(|reader, _, _, cx| reader.go_next_chapter(cx))),
                ),
            );
        }

        div()
            .id("reader-scroll-stage")
            .flex_1()
            .min_h_0()
            .w_full()
            .bg(rgb(STAGE_BG))
            .overflow_y_scroll()
            .track_scroll(&self.scroll)
            .child(strip)
            .into_any_element()
    }

    fn render_stage(&self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        match &self.chapter_state {
            ChapterState::Loading => div()
                .flex_1()
                .min_h_0()
                .w_full()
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
                        .child(shimmer()),
                )
                .child(
                    div()
                        .text_size(px(theme::SMALL))
                        .text_color(theme::text_muted())
                        .child("Loading chapter…"),
                )
                .into_any_element(),
            ChapterState::Failed(err) => div()
                .flex_1()
                .min_h_0()
                .w_full()
                .bg(rgb(STAGE_BG))
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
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
                )
                .into_any_element(),
            ChapterState::Ready(_) if self.page_count() == 0 => div()
                .flex_1()
                .min_h_0()
                .w_full()
                .bg(rgb(STAGE_BG))
                .flex()
                .items_center()
                .justify_center()
                .text_color(theme::text_dim())
                .child("This chapter has no pages available on MangaDex.")
                .into_any_element(),
            ChapterState::Ready(_) => match self.mode {
                ReaderMode::Pages => self.render_pages_stage(cx),
                ReaderMode::Scroll => self.render_scroll_stage(window, cx),
            },
        }
    }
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

        div()
            .id("manga-reader")
            .key_context(CONTEXT)
            .track_focus(&self.focus)
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(STAGE_BG))
            .on_action(cx.listener(|reader, _: &LeaveReader, _, cx| reader.leave(cx)))
            .on_action(cx.listener(|reader, _: &NextKey, _, cx| match reader.mode {
                ReaderMode::Pages => reader.step_delta(1, cx),
                ReaderMode::Scroll => reader.go_next_chapter(cx),
            }))
            .on_action(cx.listener(|reader, _: &PrevKey, _, cx| match reader.mode {
                ReaderMode::Pages => reader.step_delta(-1, cx),
                ReaderMode::Scroll => reader.go_prev_chapter(cx),
            }))
            .on_action(
                cx.listener(|reader, _: &SpaceKey, window, cx| match reader.mode {
                    ReaderMode::Pages => reader.step_delta(1, cx),
                    ReaderMode::Scroll => reader.scroll_by_viewport(1.0, window, cx),
                }),
            )
            .on_action(
                cx.listener(|reader, _: &PageDownKey, window, cx| match reader.mode {
                    ReaderMode::Pages => reader.step_delta(1, cx),
                    ReaderMode::Scroll => reader.scroll_by_viewport(1.0, window, cx),
                }),
            )
            .on_action(
                cx.listener(|reader, _: &PageUpKey, window, cx| match reader.mode {
                    ReaderMode::Pages => reader.step_delta(-1, cx),
                    ReaderMode::Scroll => reader.scroll_by_viewport(-1.0, window, cx),
                }),
            )
            .on_action(cx.listener(|reader, _: &ScrollDownKey, window, cx| {
                if reader.mode == ReaderMode::Scroll {
                    reader.scroll_by_viewport(1.0, window, cx);
                }
            }))
            .on_action(cx.listener(|reader, _: &ScrollUpKey, window, cx| {
                if reader.mode == ReaderMode::Scroll {
                    reader.scroll_by_viewport(-1.0, window, cx);
                }
            }))
            .child(self.render_top_bar(cx))
            .child(self.render_stage(window, cx))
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
    fn step_before_start() {
        assert_eq!(
            step(PagePos { page: 0 }, -1, 10, true, true),
            Step::PrevChapterLast
        );
        assert_eq!(step(PagePos { page: 0 }, -1, 10, false, true), Step::Stay);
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
