//! Manga browse and search page backed by MangaDex:
//! - Top search bar (typing switches to the search-results grid).
//! - Browse sections: Continue reading, Hot updates, Popular (This month /
//!   This year / All time), Recently added, and Latest updates (1 or 2 columns
//!   with Load more).

use std::collections::HashSet;
use std::time::Duration;

use gpui::{
    AnyElement, Context, ElementId, Entity, FontWeight, IntoElement, KeyDownEvent, ScrollHandle,
    SharedString, Subscription, Task, WeakEntity, Window, div, point, prelude::*, px, relative,
};

use crate::app::{AppState, Root, Route};
use crate::db::{self, lock};
use crate::manga;
use crate::mangadex::{self, Manga, MangaUpdate, PopularPeriod};
use crate::model::MangaProgress;
use crate::ui::components::button::{ButtonKind, button};
use crate::ui::components::icon::icon;
use crate::ui::components::image::{rounded_image, shimmer};
use crate::ui::components::poster::poster_card;
use crate::ui::components::scroll::AxisLocked;
use crate::ui::components::text_input::{Changed, TextInput};
use crate::ui::manga_title::{
    NEW_BROWSE_WINDOW_SECS, capitalize_word, format_chapter_label, format_relative_time,
    is_recent_chapter, manga_type_label, render_new_badge, render_status_indicator,
};
use crate::ui::theme;

const DEBOUNCE: Duration = Duration::from_millis(300);
const RECENT_LIMIT: usize = 12;
const LATEST_PAGE_SIZE: usize = 32;
const LATEST_TWO_COL_MIN_W: f32 = 820.;
const LATEST_COVER_W: f32 = 56.;
const LATEST_COVER_H: f32 = 84.;
const CARD_RADIUS: f32 = 10.;
const GRID_GAP_X: f32 = 22.;
const GRID_ROW_H: f32 = 308.;
const GRID_ROW_GAP: f32 = 30.;
const GRID_ROW_STRIDE: f32 = GRID_ROW_H + GRID_ROW_GAP;
/// Fallback vertical offset before the search grid's first layout measurement.
const GRID_TOP_FALLBACK: f32 = 220.;

enum SearchState {
    Idle,
    Loading,
    Ready,
    Failed,
}

enum SectionState {
    Idle,
    Loading,
    Ready,
    Failed,
}

struct MangaCard {
    id: String,
    title: SharedString,
    cover_url: String,
    subtitle: SharedString,
}

impl MangaCard {
    fn from_manga(m: &Manga) -> Self {
        MangaCard {
            id: m.id.clone(),
            title: m.title.clone().into(),
            cover_url: m.cover_url.clone().unwrap_or_default(),
            subtitle: format_manga_subtitle(m.year, m.status.as_deref()).into(),
        }
    }
}

pub(crate) fn format_manga_subtitle(year: Option<u16>, status: Option<&str>) -> String {
    let status = status
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(capitalize_word);
    match (year, status) {
        (Some(y), Some(s)) => format!("{y} · {s}"),
        (Some(y), None) => y.to_string(),
        (None, Some(s)) => s,
        (None, None) => String::new(),
    }
}

pub(crate) fn format_continue_subtitle(chapter: Option<&str>) -> String {
    match chapter.map(str::trim).filter(|c| !c.is_empty()) {
        Some(ch) => format!("Ch. {ch}"),
        None => "Continue reading".into(),
    }
}

fn period_index(period: PopularPeriod) -> usize {
    match period {
        PopularPeriod::Month => 0,
        PopularPeriod::Year => 1,
        PopularPeriod::AllTime => 2,
    }
}

/// Appends incoming updates whose `manga.id` is not already present in
/// `existing`, returning how many new entries were added.
pub(crate) fn append_unique_updates(
    existing: &mut Vec<MangaUpdate>,
    incoming: Vec<MangaUpdate>,
) -> usize {
    let mut seen: HashSet<String> = existing.iter().map(|u| u.manga.id.clone()).collect();
    let mut added = 0;
    for update in incoming {
        if seen.insert(update.manga.id.clone()) {
            existing.push(update);
            added += 1;
        }
    }
    added
}

/// Effective column count for the Latest updates grid, collapsing to 1 column
/// when the viewport is too narrow for two horizontal cards.
pub(crate) fn effective_latest_columns(prefer_two_cols: bool, viewport_width: f32) -> usize {
    if prefer_two_cols && viewport_width >= LATEST_TWO_COL_MIN_W {
        2
    } else {
        1
    }
}

pub struct MangaPage {
    root: WeakEntity<Root>,
    input: Entity<TextInput>,
    query: String,
    language: String,
    // Search state (when query is non-empty)
    cards: Vec<MangaCard>,
    total: u32,
    search_state: SearchState,
    search_pending: Option<Task<()>>,
    search_loading_more: Option<Task<()>>,
    // Section 1: Continue reading
    recent: Vec<MangaProgress>,
    recent_task: Option<Task<()>>,
    // Sections 2 & 5: Hot updates + Latest updates
    updates_state: SectionState,
    hot_updates: Vec<MangaUpdate>,
    latest_pool: Vec<MangaUpdate>,
    latest_shown: usize,
    latest_next_offset: u32,
    latest_total_chapters: u32,
    latest_two_cols: bool,
    latest_more_error: Option<String>,
    updates_task: Option<Task<()>>,
    latest_more_task: Option<Task<()>>,
    // Section 3: Popular (tabs: This month / This year / All time)
    popular_period: PopularPeriod,
    popular_states: [SectionState; 3],
    popular_lists: [Vec<Manga>; 3],
    popular_tasks: [Option<Task<()>>; 3],
    // Section 4: Recently added
    recent_added_state: SectionState,
    recent_added: Vec<Manga>,
    recent_added_task: Option<Task<()>>,
    // Scroll handles
    scroll: ScrollHandle,
    recent_scroll: ScrollHandle,
    hot_scroll: ScrollHandle,
    popular_scroll: ScrollHandle,
    recent_added_scroll: ScrollHandle,
    _changes: Subscription,
}

impl MangaPage {
    pub fn new(root: WeakEntity<Root>, cx: &mut Context<Self>) -> Self {
        let (language, latest_two_cols) = cx
            .try_global::<AppState>()
            .map(|s| {
                let lang = if s.settings.manga_language.trim().is_empty() {
                    "en".to_string()
                } else {
                    s.settings.manga_language.clone()
                };
                (lang, s.settings.manga_latest_two_cols)
            })
            .unwrap_or_else(|| ("en".to_string(), true));

        let input = cx.new(|cx| TextInput::new("Search manga on MangaDex", cx));
        let changes = cx.subscribe(&input, |page, _, _: &Changed, cx| {
            page.on_input_changed(cx);
        });
        let mut page = MangaPage {
            root,
            input,
            query: String::new(),
            language,
            cards: Vec::new(),
            total: 0,
            search_state: SearchState::Idle,
            search_pending: None,
            search_loading_more: None,
            recent: Vec::new(),
            recent_task: None,
            updates_state: SectionState::Loading,
            hot_updates: Vec::new(),
            latest_pool: Vec::new(),
            latest_shown: LATEST_PAGE_SIZE,
            latest_next_offset: 0,
            latest_total_chapters: 0,
            latest_two_cols,
            latest_more_error: None,
            updates_task: None,
            latest_more_task: None,
            popular_period: PopularPeriod::Month,
            popular_states: [
                SectionState::Loading,
                SectionState::Idle,
                SectionState::Idle,
            ],
            popular_lists: [Vec::new(), Vec::new(), Vec::new()],
            popular_tasks: [None, None, None],
            recent_added_state: SectionState::Loading,
            recent_added: Vec::new(),
            recent_added_task: None,
            scroll: ScrollHandle::new(),
            recent_scroll: ScrollHandle::new(),
            hot_scroll: ScrollHandle::new(),
            popular_scroll: ScrollHandle::new(),
            recent_added_scroll: ScrollHandle::new(),
            _changes: changes,
        };
        page.refresh_recent(cx);
        page.load_browse_sections(cx);
        page
    }

    pub fn refresh_recent(&mut self, cx: &mut Context<Self>) {
        if let Some(state) = cx.try_global::<AppState>() {
            let current_lang = if state.settings.manga_language.trim().is_empty() {
                "en".to_string()
            } else {
                state.settings.manga_language.clone()
            };
            self.latest_two_cols = state.settings.manga_latest_two_cols;
            if current_lang != self.language {
                self.language = current_lang;
                self.load_browse_sections(cx);
            }
        }

        let Some(db) = cx.try_global::<AppState>().map(|s| s.db.clone()) else {
            return;
        };
        self.recent_task = Some(cx.spawn(async move |this, cx| {
            let recent = cx
                .background_spawn(async move {
                    lock(&db).recent_manga(RECENT_LIMIT).unwrap_or_default()
                })
                .await;
            this.update(cx, |page, cx| {
                page.recent_task = None;
                page.recent = recent;
                cx.notify();
            })
            .ok();
        }));
    }

    fn load_browse_sections(&mut self, cx: &mut Context<Self>) {
        self.popular_states = [SectionState::Idle, SectionState::Idle, SectionState::Idle];
        self.popular_lists = [Vec::new(), Vec::new(), Vec::new()];
        self.popular_tasks = [None, None, None];
        self.load_updates(cx);
        self.load_popular(self.popular_period, cx);
        self.load_recently_added(cx);
    }

    fn load_updates(&mut self, cx: &mut Context<Self>) {
        let db = cx.try_global::<AppState>().map(|s| s.db.clone());
        let lang = self.language.clone();
        self.updates_state = SectionState::Loading;
        self.latest_more_task = None;
        self.latest_more_error = None;
        self.updates_task = Some(cx.spawn(async move |this, cx| {
            let fetched = cx
                .background_spawn(async move {
                    match &db {
                        Some(db) => manga::updates(db, &lang, 0),
                        None => mangadex::updates(&lang, 0),
                    }
                })
                .await;
            this.update(cx, |page, cx| {
                page.updates_task = None;
                match fetched {
                    Ok(feed) => {
                        page.hot_updates = feed.hot;
                        page.latest_pool = feed.latest;
                        page.latest_shown = LATEST_PAGE_SIZE;
                        page.latest_next_offset = feed.consumed_chapters;
                        page.latest_total_chapters = feed.total_chapters;
                        page.updates_state = SectionState::Ready;
                    }
                    Err(err) => {
                        eprintln!("ani-gui: manga updates: {err:#}");
                        page.hot_updates.clear();
                        page.latest_pool.clear();
                        page.latest_next_offset = 0;
                        page.latest_total_chapters = 0;
                        page.updates_state = SectionState::Failed;
                    }
                }
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    fn has_more_latest(&self) -> bool {
        self.latest_shown < self.latest_pool.len()
            || (self.latest_next_offset > 0 && self.latest_next_offset < self.latest_total_chapters)
    }

    fn load_more_latest(&mut self, cx: &mut Context<Self>) {
        if self.latest_more_task.is_some() {
            return;
        }
        self.latest_more_error = None;
        let next_shown = self.latest_shown + LATEST_PAGE_SIZE;
        if self.latest_pool.len() >= next_shown
            || self.latest_next_offset >= self.latest_total_chapters
        {
            self.latest_shown = next_shown.min(self.latest_pool.len());
            cx.notify();
            return;
        }

        let db = cx.try_global::<AppState>().map(|s| s.db.clone());
        let lang = self.language.clone();
        let offset = self.latest_next_offset;
        self.latest_more_task = Some(cx.spawn(async move |this, cx| {
            let fetched = cx
                .background_spawn(async move {
                    match &db {
                        Some(db) => manga::updates(db, &lang, offset),
                        None => mangadex::updates(&lang, offset),
                    }
                })
                .await;
            this.update(cx, |page, cx| {
                page.latest_more_task = None;
                match fetched {
                    Ok(feed) => {
                        page.latest_total_chapters = feed.total_chapters;
                        if feed.consumed_chapters == 0 {
                            page.latest_next_offset = page.latest_total_chapters;
                        } else {
                            page.latest_next_offset = page
                                .latest_next_offset
                                .saturating_add(feed.consumed_chapters);
                        }
                        append_unique_updates(&mut page.latest_pool, feed.latest);
                        page.latest_shown =
                            (page.latest_shown + LATEST_PAGE_SIZE).min(page.latest_pool.len());
                    }
                    Err(err) => {
                        eprintln!("ani-gui: manga updates load more: {err:#}");
                        page.latest_more_error = Some(format!("{err:#}"));
                    }
                }
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    fn load_popular(&mut self, period: PopularPeriod, cx: &mut Context<Self>) {
        let idx = period_index(period);
        let db = cx.try_global::<AppState>().map(|s| s.db.clone());
        let lang = self.language.clone();
        self.popular_states[idx] = SectionState::Loading;
        self.popular_tasks[idx] = Some(cx.spawn(async move |this, cx| {
            let fetched = cx
                .background_spawn(async move {
                    match &db {
                        Some(db) => manga::popular(db, &lang, period),
                        None => mangadex::popular(&lang, period),
                    }
                })
                .await;
            this.update(cx, |page, cx| {
                page.popular_tasks[idx] = None;
                match fetched {
                    Ok(list) => {
                        page.popular_lists[idx] = list;
                        page.popular_states[idx] = SectionState::Ready;
                    }
                    Err(err) => {
                        eprintln!("ani-gui: manga popular ({}): {err:#}", period.key());
                        page.popular_lists[idx].clear();
                        page.popular_states[idx] = SectionState::Failed;
                    }
                }
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    fn select_popular_period(&mut self, period: PopularPeriod, cx: &mut Context<Self>) {
        if self.popular_period == period {
            return;
        }
        self.popular_period = period;
        self.popular_scroll.set_offset(point(px(0.), px(0.)));
        let idx = period_index(period);
        if matches!(
            self.popular_states[idx],
            SectionState::Idle | SectionState::Failed
        ) {
            self.load_popular(period, cx);
        } else {
            cx.notify();
        }
    }

    fn load_recently_added(&mut self, cx: &mut Context<Self>) {
        let db = cx.try_global::<AppState>().map(|s| s.db.clone());
        let lang = self.language.clone();
        self.recent_added_state = SectionState::Loading;
        self.recent_added_task = Some(cx.spawn(async move |this, cx| {
            let fetched = cx
                .background_spawn(async move {
                    match &db {
                        Some(db) => manga::recently_added(db, &lang),
                        None => mangadex::recently_added(&lang),
                    }
                })
                .await;
            this.update(cx, |page, cx| {
                page.recent_added_task = None;
                match fetched {
                    Ok(list) => {
                        page.recent_added = list;
                        page.recent_added_state = SectionState::Ready;
                    }
                    Err(err) => {
                        eprintln!("ani-gui: manga recently added: {err:#}");
                        page.recent_added.clear();
                        page.recent_added_state = SectionState::Failed;
                    }
                }
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    fn set_latest_two_cols(&mut self, two_cols: bool, cx: &mut Context<Self>) {
        if self.latest_two_cols == two_cols {
            return;
        }
        self.latest_two_cols = two_cols;
        if let Some(state) = cx.try_global::<AppState>() {
            let db = state.db.clone();
            let mut settings = state.settings.clone();
            settings.manga_latest_two_cols = two_cols;
            cx.global_mut::<AppState>().settings = settings.clone();
            cx.background_spawn(async move {
                if let Err(err) = lock(&db).save_settings(&settings) {
                    eprintln!("ani-gui: saving latest updates columns: {err:#}");
                }
            })
            .detach();
        }
        cx.notify();
    }

    fn on_input_changed(&mut self, cx: &mut Context<Self>) {
        let text = self.input.read(cx).text().trim().to_string();
        if text.is_empty() {
            self.search_pending = None;
            self.search_loading_more = None;
            self.query.clear();
            self.cards.clear();
            self.total = 0;
            self.search_state = SearchState::Idle;
            cx.notify();
        } else {
            self.schedule_search(DEBOUNCE, cx);
        }
    }

    fn schedule_search(&mut self, delay: Duration, cx: &mut Context<Self>) {
        let query = self.input.read(cx).text().trim().to_string();
        if query.is_empty() {
            self.on_input_changed(cx);
            return;
        }
        let db = cx.try_global::<AppState>().map(|s| s.db.clone());
        self.search_loading_more = None;
        self.search_pending = Some(cx.spawn(async move |this, cx| {
            if !delay.is_zero() {
                cx.background_executor().timer(delay).await;
            }
            this.update(cx, |page, cx| {
                page.query = query.clone();
                page.search_state = SearchState::Loading;
                cx.notify();
            })
            .ok();
            let q = query.clone();
            let fetched = cx
                .background_spawn(async move {
                    let title = Some(q.as_str());
                    match &db {
                        Some(db) => manga::search(db, title, 0),
                        None => mangadex::search(title, 0),
                    }
                })
                .await;
            this.update(cx, |page, cx| {
                page.search_pending = None;
                page.query = query;
                match fetched {
                    Ok((list, total)) => {
                        page.cards = list.iter().map(MangaCard::from_manga).collect();
                        page.total = total;
                        page.search_state = SearchState::Ready;
                    }
                    Err(err) => {
                        eprintln!("ani-gui: manga search: {err:#}");
                        page.cards.clear();
                        page.total = 0;
                        page.search_state = SearchState::Failed;
                    }
                }
                cx.notify();
            })
            .ok();
        }));
    }

    fn load_more_search(&mut self, cx: &mut Context<Self>) {
        if self.search_loading_more.is_some()
            || self.cards.len() >= self.total as usize
            || self.query.is_empty()
        {
            return;
        }
        let offset = self.cards.len() as u32;
        let query = self.query.clone();
        let db = cx.try_global::<AppState>().map(|s| s.db.clone());
        self.search_loading_more = Some(cx.spawn(async move |this, cx| {
            let fetched = cx
                .background_spawn(async move {
                    let title = Some(query.as_str());
                    match &db {
                        Some(db) => manga::search(db, title, offset),
                        None => mangadex::search(title, offset),
                    }
                })
                .await;
            this.update(cx, |page, cx| {
                page.search_loading_more = None;
                if let Ok((more, total)) = fetched {
                    page.total = total;
                    page.cards.extend(more.iter().map(MangaCard::from_manga));
                }
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    fn open_manga(&self, id: String, cx: &mut Context<Self>) {
        self.root
            .update(cx, |root, cx| root.navigate(Route::MangaTitle(id), cx))
            .ok();
    }

    fn open_reader(&self, manga_id: String, chapter_id: String, cx: &mut Context<Self>) {
        self.root
            .update(cx, |root, cx| {
                root.navigate(
                    Route::MangaReader {
                        manga_id,
                        chapter_id,
                    },
                    cx,
                )
            })
            .ok();
    }

    fn has_more_search(&self) -> bool {
        (self.cards.len() as u32) < self.total
    }

    fn viewport_width(&self, window: &Window) -> f32 {
        let vw = f32::from(self.scroll.bounds().size.width);
        if vw > 1.0 {
            vw
        } else {
            (f32::from(window.viewport_size().width) - theme::SIDEBAR_WIDTH).max(600.0)
        }
    }

    fn render_shelf_header(
        &self,
        id: &'static str,
        icon_name: &'static str,
        title: &'static str,
        scroll: &ScrollHandle,
        extra_left: Option<AnyElement>,
    ) -> AnyElement {
        let pager = |label: &'static str, dir: f32| {
            let scroll = scroll.clone();
            div()
                .id(ElementId::Name(format!("{id}-{label}").into()))
                .flex()
                .items_center()
                .justify_center()
                .size(px(32.))
                .rounded_full()
                .text_size(px(20.))
                .text_color(theme::text_dim())
                .cursor_pointer()
                .hover(|s| s.bg(theme::ghost_hover()).text_color(theme::text()))
                .child(label)
                .on_click(move |_, window, _| {
                    let page = scroll.bounds().size.width * 0.8;
                    let max = scroll.max_offset().width;
                    let offset = scroll.offset();
                    let x = (offset.x - page * dir).clamp(-max, px(0.));
                    scroll.set_offset(point(x, offset.y));
                    window.refresh();
                })
        };

        div()
            .flex()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap(px(12.))
            .px(theme::gutter())
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(14.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .child(icon(icon_name).size(px(18.)).text_color(theme::accent()))
                            .child(
                                div()
                                    .font_family(theme::DISPLAY_FONT)
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_size(px(theme::SECTION))
                                    .text_color(theme::text())
                                    .child(title),
                            ),
                    )
                    .children(extra_left),
            )
            .child(
                div()
                    .flex()
                    .gap_1()
                    .child(pager("‹", -1.))
                    .child(pager("›", 1.)),
            )
            .into_any_element()
    }

    fn render_shelf_strip(
        &self,
        id: &'static str,
        scroll: &ScrollHandle,
        cards: impl IntoIterator<Item = AnyElement>,
    ) -> AnyElement {
        let strip = div()
            .id(id)
            .flex()
            .gap(px(18.))
            .px(theme::gutter())
            .pb(px(4.))
            .overflow_x_scroll()
            .axis_locked()
            .track_scroll(scroll)
            .children(cards);
        strip.into_any_element()
    }

    fn render_shelf_skeleton(&self) -> AnyElement {
        div()
            .flex()
            .gap(px(18.))
            .px(theme::gutter())
            .overflow_hidden()
            .children((0..7).map(|_| {
                div()
                    .flex()
                    .flex_col()
                    .flex_none()
                    .gap(px(8.))
                    .w(px(theme::POSTER_W))
                    .child(
                        div()
                            .w(px(theme::POSTER_W))
                            .h(px(theme::POSTER_H))
                            .rounded(px(CARD_RADIUS))
                            .overflow_hidden()
                            .child(shimmer()),
                    )
                    .child(
                        div()
                            .h(px(14.))
                            .w(px(130.))
                            .rounded(px(4.))
                            .bg(theme::raised()),
                    )
                    .child(
                        div()
                            .h(px(12.))
                            .w(px(86.))
                            .rounded(px(4.))
                            .bg(theme::raised()),
                    )
            }))
            .into_any_element()
    }

    fn render_section_error(
        &self,
        id: &'static str,
        message: &'static str,
        on_retry: impl Fn(&mut Self, &gpui::ClickEvent, &mut Window, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        div()
            .flex()
            .items_center()
            .gap(px(12.))
            .px(theme::gutter())
            .py(px(12.))
            .child(
                icon("circle-alert")
                    .size(px(16.))
                    .text_color(theme::danger()),
            )
            .child(
                div()
                    .text_size(px(theme::SMALL))
                    .text_color(theme::danger())
                    .child(message),
            )
            .child(
                button(id, "Retry")
                    .kind(ButtonKind::Secondary)
                    .compact()
                    .on_click(cx.listener(on_retry)),
            )
            .into_any_element()
    }

    /// Portrait 2:3 cover element with optional top-left NEW badge and hover accent ring.
    fn render_portrait_cover(
        &self,
        cover_url: &str,
        group_name: &'static str,
        is_new: bool,
    ) -> gpui::Div {
        let light = theme::is_light();
        div()
            .relative()
            .w(px(theme::POSTER_W))
            .h(px(theme::POSTER_H))
            .rounded(px(CARD_RADIUS))
            .bg(theme::raised())
            .when(light, |d| d.shadow(theme::shadow_sm()))
            .child(if cover_url.is_empty() {
                div()
                    .size_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        icon("book-open")
                            .size(px(32.))
                            .text_color(theme::text_muted()),
                    )
                    .into_any_element()
            } else {
                rounded_image(cover_url, px(CARD_RADIUS), theme::night(), None).into_any_element()
            })
            .when(is_new, |d| {
                d.child(
                    div()
                        .absolute()
                        .top(px(8.))
                        .left(px(8.))
                        .child(render_new_badge()),
                )
            })
            .child(
                div()
                    .absolute()
                    .inset_0()
                    .rounded(px(CARD_RADIUS))
                    .border_2()
                    .border_color(gpui::transparent_black())
                    .group_hover(group_name, |s| s.border_color(theme::accent())),
            )
    }

    /// Section 1: Continue reading shelf.
    fn render_continue_section(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.recent.is_empty() {
            return None;
        }
        let light = theme::is_light();
        let cards = self.recent.iter().enumerate().map(|(i, item)| {
            let manga_id = item.manga_id.clone();
            let manga_id_reader = item.manga_id.clone();
            let chapter_id = item.chapter_id.clone();
            let cover = item.cover_url.clone().unwrap_or_default();
            let chapter_label = format_continue_subtitle(item.chapter.as_deref());

            div()
                .flex()
                .flex_col()
                .items_start()
                .flex_none()
                .w(px(theme::POSTER_W))
                .gap(px(6.))
                .child(
                    div()
                        .id(("manga-recent-series", i))
                        .group("manga-card")
                        .w_full()
                        .flex()
                        .flex_col()
                        .gap(px(8.))
                        .cursor_pointer()
                        .on_click(cx.listener(move |page, _, _, cx| {
                            page.open_manga(manga_id.clone(), cx);
                        }))
                        .child(self.render_portrait_cover(&cover, "manga-card", false))
                        .child(
                            div()
                                .px(px(2.))
                                .text_size(px(14.))
                                .line_height(relative(1.25))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(if light {
                                    theme::text()
                                } else {
                                    theme::text_dim()
                                })
                                .group_hover("manga-card", move |s| {
                                    s.text_color(if light {
                                        theme::accent()
                                    } else {
                                        theme::text()
                                    })
                                })
                                .line_clamp(2)
                                .child(item.title.clone()),
                        ),
                )
                .child(
                    div()
                        .id(("manga-recent-chapter", i))
                        .px(px(2.))
                        .rounded(px(4.))
                        .cursor_pointer()
                        .text_size(px(12.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme::accent())
                        .hover(|s| s.bg(theme::ghost_hover()))
                        .on_click(cx.listener(move |page, _, _, cx| {
                            page.open_reader(manga_id_reader.clone(), chapter_id.clone(), cx);
                        }))
                        .child(chapter_label),
                )
                .into_any_element()
        });

        Some(
            div()
                .flex()
                .flex_col()
                .gap(px(14.))
                .child(self.render_shelf_header(
                    "manga-continue",
                    "book-open",
                    "Continue reading",
                    &self.recent_scroll,
                    None,
                ))
                .child(self.render_shelf_strip("manga-continue-strip", &self.recent_scroll, cards))
                .into_any_element(),
        )
    }

    /// Section 2: Hot updates horizontal shelf (~12).
    fn render_hot_section(&self, now_unix: i64, cx: &mut Context<Self>) -> AnyElement {
        let light = theme::is_light();
        let header =
            self.render_shelf_header("manga-hot", "flame", "Hot updates", &self.hot_scroll, None);

        let body: AnyElement = match &self.updates_state {
            SectionState::Idle | SectionState::Loading => self.render_shelf_skeleton(),
            SectionState::Failed => self.render_section_error(
                "hot-retry",
                "Couldn't load hot updates.",
                |page, _, _, cx| page.load_updates(cx),
                cx,
            ),
            SectionState::Ready if self.hot_updates.is_empty() => div()
                .px(theme::gutter())
                .py(px(12.))
                .text_size(px(theme::SMALL))
                .text_color(theme::text_muted())
                .child("No recent updates right now.")
                .into_any_element(),
            SectionState::Ready => {
                let cards = self.hot_updates.iter().enumerate().map(|(i, update)| {
                    let manga_id = update.manga.id.clone();
                    let manga_id_reader = update.manga.id.clone();
                    let chapter_id = update.chapter.id.clone();
                    let cover = update.manga.cover_url.clone().unwrap_or_default();
                    let chapter_label = format_chapter_label(
                        update.chapter.volume.as_deref(),
                        update.chapter.chapter.as_deref(),
                    );
                    let is_new = is_recent_chapter(
                        update.readable_at.as_deref(),
                        now_unix,
                        NEW_BROWSE_WINDOW_SECS,
                    );
                    let rel_time = format_relative_time(update.readable_at.as_deref(), now_unix);

                    div()
                        .flex()
                        .flex_col()
                        .flex_none()
                        .w(px(theme::POSTER_W))
                        .gap(px(5.))
                        .child(
                            div()
                                .id(("manga-hot-series", i))
                                .group("hot-card")
                                .flex()
                                .flex_col()
                                .gap(px(8.))
                                .cursor_pointer()
                                .on_click(cx.listener(move |page, _, _, cx| {
                                    page.open_manga(manga_id.clone(), cx);
                                }))
                                .child(self.render_portrait_cover(&cover, "hot-card", is_new))
                                .child(
                                    div()
                                        .px(px(2.))
                                        .text_size(px(14.))
                                        .line_height(relative(1.25))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(if light {
                                            theme::text()
                                        } else {
                                            theme::text_dim()
                                        })
                                        .group_hover("hot-card", move |s| {
                                            s.text_color(if light {
                                                theme::accent()
                                            } else {
                                                theme::text()
                                            })
                                        })
                                        .line_clamp(2)
                                        .child(update.manga.title.clone()),
                                ),
                        )
                        .child(
                            div()
                                .id(("manga-hot-chapter", i))
                                .flex()
                                .items_center()
                                .gap(px(6.))
                                .px(px(2.))
                                .py(px(1.))
                                .rounded(px(4.))
                                .cursor_pointer()
                                .text_size(px(12.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme::text_dim())
                                .hover(|s| s.text_color(theme::accent()).bg(theme::ghost_hover()))
                                .on_click(cx.listener(move |page, _, _, cx| {
                                    page.open_reader(
                                        manga_id_reader.clone(),
                                        chapter_id.clone(),
                                        cx,
                                    );
                                }))
                                .children(render_status_indicator(update.manga.status.as_deref()))
                                .child(div().truncate().child(chapter_label)),
                        )
                        .children(rel_time.map(|t| {
                            div()
                                .px(px(2.))
                                .mt(px(-2.))
                                .text_size(px(11.5))
                                .text_color(theme::text_muted())
                                .child(t)
                        }))
                        .into_any_element()
                });
                self.render_shelf_strip("manga-hot-strip", &self.hot_scroll, cards)
            }
        };

        div()
            .flex()
            .flex_col()
            .gap(px(14.))
            .child(header)
            .child(body)
            .into_any_element()
    }

    /// Portrait series card for Popular and Recently added shelves.
    fn render_series_shelf_card(
        &self,
        id_prefix: &'static str,
        index: usize,
        manga: &Manga,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let light = theme::is_light();
        let manga_id = manga.id.clone();
        let cover = manga.cover_url.clone().unwrap_or_default();
        let kind = manga_type_label(manga.original_language.as_deref());
        let meta = match manga.year {
            Some(y) => format!("{kind} · {y}"),
            None => kind.to_string(),
        };

        div()
            .id((id_prefix, index))
            .group("series-card")
            .flex()
            .flex_col()
            .flex_none()
            .w(px(theme::POSTER_W))
            .gap(px(6.))
            .cursor_pointer()
            .on_click(cx.listener(move |page, _, _, cx| {
                page.open_manga(manga_id.clone(), cx);
            }))
            .child(self.render_portrait_cover(&cover, "series-card", false))
            .child(
                div()
                    .px(px(2.))
                    .pt(px(2.))
                    .text_size(px(14.))
                    .line_height(relative(1.25))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(if light {
                        theme::text()
                    } else {
                        theme::text_dim()
                    })
                    .group_hover("series-card", move |s| {
                        s.text_color(if light {
                            theme::accent()
                        } else {
                            theme::text()
                        })
                    })
                    .line_clamp(2)
                    .child(manga.title.clone()),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .px(px(2.))
                    .mt(px(-2.))
                    .text_size(px(12.))
                    .text_color(theme::text_muted())
                    .children(render_status_indicator(manga.status.as_deref()))
                    .child(div().truncate().child(meta)),
            )
            .into_any_element()
    }

    /// Section 3: Popular shelf with This month / This year / All time tabs.
    fn render_popular_section(&self, cx: &mut Context<Self>) -> AnyElement {
        let light = theme::is_light();
        let tabs = div()
            .flex()
            .items_center()
            .h(px(32.))
            .p(px(3.))
            .gap(px(2.))
            .rounded(px(8.))
            .bg(theme::track())
            .children(PopularPeriod::ALL.iter().map(|&period| {
                let selected = self.popular_period == period;
                let pill = div()
                    .id(ElementId::Name(
                        format!("popular-tab-{}", period.key()).into(),
                    ))
                    .flex()
                    .items_center()
                    .h(px(26.))
                    .px(px(10.))
                    .rounded(px(6.))
                    .text_size(px(12.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .whitespace_nowrap()
                    .child(period.label());
                if selected {
                    pill.bg(if light {
                        theme::control()
                    } else {
                        theme::raised_hover()
                    })
                    .text_color(theme::text())
                    .when(light, |s| s.shadow(theme::shadow_sm()))
                } else {
                    pill.text_color(if light {
                        theme::text_dim()
                    } else {
                        theme::text_muted()
                    })
                    .cursor_pointer()
                    .hover(|s| s.text_color(theme::text()))
                    .on_click(cx.listener(move |page, _, _, cx| {
                        page.select_popular_period(period, cx);
                    }))
                }
            }))
            .into_any_element();

        let header = self.render_shelf_header(
            "manga-popular",
            "trophy",
            "Popular",
            &self.popular_scroll,
            Some(tabs),
        );

        let period = self.popular_period;
        let idx = period_index(period);
        let body: AnyElement = match &self.popular_states[idx] {
            SectionState::Idle | SectionState::Loading => self.render_shelf_skeleton(),
            SectionState::Failed => self.render_section_error(
                "popular-retry",
                "Couldn't load popular manga.",
                move |page, _, _, cx| page.load_popular(period, cx),
                cx,
            ),
            SectionState::Ready if self.popular_lists[idx].is_empty() => div()
                .px(theme::gutter())
                .py(px(12.))
                .text_size(px(theme::SMALL))
                .text_color(theme::text_muted())
                .child("No popular titles found for this period.")
                .into_any_element(),
            SectionState::Ready => {
                let cards = self.popular_lists[idx]
                    .iter()
                    .enumerate()
                    .map(|(i, m)| self.render_series_shelf_card("manga-popular-card", i, m, cx));
                self.render_shelf_strip("manga-popular-strip", &self.popular_scroll, cards)
            }
        };

        div()
            .flex()
            .flex_col()
            .gap(px(14.))
            .child(header)
            .child(body)
            .into_any_element()
    }

    /// Section 4: Recently added shelf (~12).
    fn render_recently_added_section(&self, cx: &mut Context<Self>) -> AnyElement {
        let header = self.render_shelf_header(
            "manga-recent-added",
            "sparkles",
            "Recently added",
            &self.recent_added_scroll,
            None,
        );

        let body: AnyElement = match &self.recent_added_state {
            SectionState::Idle | SectionState::Loading => self.render_shelf_skeleton(),
            SectionState::Failed => self.render_section_error(
                "recent-added-retry",
                "Couldn't load recently added manga.",
                |page, _, _, cx| page.load_recently_added(cx),
                cx,
            ),
            SectionState::Ready if self.recent_added.is_empty() => div()
                .px(theme::gutter())
                .py(px(12.))
                .text_size(px(theme::SMALL))
                .text_color(theme::text_muted())
                .child("No recently added manga right now.")
                .into_any_element(),
            SectionState::Ready => {
                let cards = self.recent_added.iter().enumerate().map(|(i, m)| {
                    self.render_series_shelf_card("manga-recent-added-card", i, m, cx)
                });
                self.render_shelf_strip(
                    "manga-recent-added-strip",
                    &self.recent_added_scroll,
                    cards,
                )
            }
        };

        div()
            .flex()
            .flex_col()
            .gap(px(14.))
            .child(header)
            .child(body)
            .into_any_element()
    }

    /// One horizontal card in the Latest updates grid.
    fn render_latest_card(
        &self,
        index: usize,
        update: &MangaUpdate,
        now_unix: i64,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let light = theme::is_light();
        let manga_id_cover = update.manga.id.clone();
        let manga_id_title = update.manga.id.clone();
        let manga_id_reader = update.manga.id.clone();
        let chapter_id = update.chapter.id.clone();
        let cover_url = update.manga.cover_url.clone().unwrap_or_default();
        let chapter_label = format_chapter_label(
            update.chapter.volume.as_deref(),
            update.chapter.chapter.as_deref(),
        );
        let group = update
            .chapter
            .group
            .as_deref()
            .map(str::trim)
            .filter(|g| !g.is_empty())
            .map(str::to_string);
        let is_new = is_recent_chapter(
            update.readable_at.as_deref(),
            now_unix,
            NEW_BROWSE_WINDOW_SECS,
        );
        let rel_time = format_relative_time(update.readable_at.as_deref(), now_unix);

        let cover = div()
            .id(("latest-cover", index))
            .flex_none()
            .w(px(LATEST_COVER_W))
            .h(px(LATEST_COVER_H))
            .rounded(px(6.))
            .bg(theme::night())
            .cursor_pointer()
            .on_click(cx.listener(move |page, _, _, cx| {
                page.open_manga(manga_id_cover.clone(), cx);
            }))
            .child(if cover_url.is_empty() {
                div()
                    .size_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        icon("book-open")
                            .size(px(20.))
                            .text_color(theme::text_muted()),
                    )
                    .into_any_element()
            } else {
                rounded_image(&cover_url, px(6.), theme::night(), None).into_any_element()
            });

        let middle = div()
            .flex_1()
            .min_w_0()
            .flex()
            .flex_col()
            .justify_between()
            .gap(px(6.))
            .child(
                div()
                    .id(("latest-title", index))
                    .flex()
                    .items_start()
                    .gap(px(6.))
                    .min_w_0()
                    .cursor_pointer()
                    .hover(|s| s.text_color(theme::accent()))
                    .on_click(cx.listener(move |page, _, _, cx| {
                        page.open_manga(manga_id_title.clone(), cx);
                    }))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(px(14.))
                            .line_height(relative(1.3))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme::text())
                            .line_clamp(2)
                            .child(update.manga.title.clone()),
                    )
                    .children(
                        render_status_indicator(update.manga.status.as_deref())
                            .map(|dot| div().pt(px(4.)).child(dot)),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .items_start()
                    .gap(px(2.))
                    .min_w_0()
                    .child(
                        div()
                            .id(("latest-chapter", index))
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .max_w_full()
                            .px(px(6.))
                            .py(px(2.))
                            .ml(px(-6.))
                            .rounded(px(5.))
                            .cursor_pointer()
                            .text_size(px(theme::SMALL))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme::text_dim())
                            .hover(|s| s.bg(theme::ghost_hover()).text_color(theme::accent()))
                            .on_click(cx.listener(move |page, _, _, cx| {
                                page.open_reader(manga_id_reader.clone(), chapter_id.clone(), cx);
                            }))
                            .child(div().truncate().child(chapter_label))
                            .when(is_new, |d| d.child(render_new_badge())),
                    )
                    .children(group.map(|g| {
                        div()
                            .w_full()
                            .truncate()
                            .text_size(px(12.))
                            .text_color(theme::text_muted())
                            .child(g)
                    })),
            );

        let right = rel_time.map(|t| {
            div()
                .flex_none()
                .pt(px(2.))
                .text_size(px(12.))
                .text_color(theme::text_muted())
                .whitespace_nowrap()
                .child(t)
        });

        div()
            .w_full()
            .flex()
            .items_start()
            .gap(px(12.))
            .p(px(10.))
            .rounded(px(10.))
            .border_1()
            .border_color(if light {
                theme::control_border()
            } else {
                theme::line()
            })
            .bg(if light {
                theme::control()
            } else {
                theme::raised()
            })
            .when(light, |d| d.shadow(theme::shadow_sm()))
            .hover(|s| s.bg(theme::control_hover()).border_color(theme::accent()))
            .child(cover)
            .child(middle)
            .children(right)
            .into_any_element()
    }

    /// Section 5: Latest updates grid (~32 newest) with 1/2 column toggle and Load more.
    fn render_latest_section(
        &self,
        window: &Window,
        now_unix: i64,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let light = theme::is_light();
        let cols = effective_latest_columns(self.latest_two_cols, self.viewport_width(window));

        let col_pill = |id: &'static str, label: &'static str, selected: bool, target: bool| {
            let base = div()
                .id(id)
                .flex()
                .items_center()
                .h(px(26.))
                .px(px(10.))
                .rounded(px(6.))
                .text_size(px(12.))
                .font_weight(FontWeight::SEMIBOLD)
                .whitespace_nowrap()
                .child(label);
            if selected {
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
                .on_click(cx.listener(move |page, _, _, cx| {
                    page.set_latest_two_cols(target, cx);
                }))
            }
        };

        let col_toggle = div()
            .flex()
            .flex_none()
            .items_center()
            .h(px(32.))
            .p(px(3.))
            .gap(px(2.))
            .rounded(px(8.))
            .bg(theme::track())
            .child(col_pill(
                "latest-1-col",
                "1 column",
                !self.latest_two_cols,
                false,
            ))
            .child(col_pill(
                "latest-2-col",
                "2 columns",
                self.latest_two_cols,
                true,
            ));

        let header = div()
            .flex()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap(px(12.))
            .px(theme::gutter())
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(icon("clock").size(px(18.)).text_color(theme::accent()))
                    .child(
                        div()
                            .font_family(theme::DISPLAY_FONT)
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_size(px(theme::SECTION))
                            .text_color(theme::text())
                            .child("Latest updates"),
                    ),
            )
            .child(col_toggle);

        let body: AnyElement = match &self.updates_state {
            SectionState::Idle | SectionState::Loading => {
                let skel_card = || {
                    div()
                        .w_full()
                        .h(px(106.))
                        .rounded(px(10.))
                        .overflow_hidden()
                        .child(shimmer())
                };
                let rows = if cols == 2 {
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(10.))
                        .children((0..4).map(|_| {
                            div()
                                .flex()
                                .gap(px(12.))
                                .w_full()
                                .child(div().flex_1().min_w_0().child(skel_card()))
                                .child(div().flex_1().min_w_0().child(skel_card()))
                        }))
                } else {
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(10.))
                        .children((0..6).map(|_| skel_card()))
                };
                div().px(theme::gutter()).child(rows).into_any_element()
            }
            SectionState::Failed => self.render_section_error(
                "latest-retry",
                "Couldn't load latest updates.",
                |page, _, _, cx| page.load_updates(cx),
                cx,
            ),
            SectionState::Ready if self.latest_pool.is_empty() => div()
                .px(theme::gutter())
                .py(px(12.))
                .text_size(px(theme::SMALL))
                .text_color(theme::text_muted())
                .child("No latest updates right now.")
                .into_any_element(),
            SectionState::Ready => {
                let visible_len = self.latest_shown.min(self.latest_pool.len());
                let visible = &self.latest_pool[..visible_len];

                let grid = if cols == 2 {
                    div().flex().flex_col().gap(px(10.)).w_full().children(
                        visible.chunks(2).enumerate().map(|(row_i, pair)| {
                            let idx_a = row_i * 2;
                            let card_a = self.render_latest_card(idx_a, &pair[0], now_unix, cx);
                            let card_b = pair
                                .get(1)
                                .map(|u| self.render_latest_card(idx_a + 1, u, now_unix, cx));
                            div()
                                .flex()
                                .gap(px(12.))
                                .w_full()
                                .child(div().flex_1().min_w_0().child(card_a))
                                .child(div().flex_1().min_w_0().children(card_b))
                        }),
                    )
                } else {
                    div().flex().flex_col().gap(px(10.)).w_full().children(
                        visible
                            .iter()
                            .enumerate()
                            .map(|(i, u)| self.render_latest_card(i, u, now_unix, cx)),
                    )
                };

                let loading_more = self.latest_more_task.is_some();
                let has_more = self.has_more_latest();
                let more_err = self.latest_more_error.is_some();

                div()
                    .flex()
                    .flex_col()
                    .gap(px(14.))
                    .px(theme::gutter())
                    .child(grid)
                    .when(more_err, |d| {
                        d.child(
                            div()
                                .flex()
                                .items_center()
                                .justify_center()
                                .gap(px(10.))
                                .child(
                                    div()
                                        .text_size(px(theme::SMALL))
                                        .text_color(theme::danger())
                                        .child("Couldn't load more updates."),
                                ),
                        )
                    })
                    .when(has_more, |d| {
                        d.child(
                            div().flex().justify_center().pt(px(4.)).child(
                                button(
                                    "manga-latest-load-more",
                                    if loading_more {
                                        "Loading…"
                                    } else {
                                        "Load more"
                                    },
                                )
                                .kind(ButtonKind::Secondary)
                                .disabled(loading_more)
                                .on_click(cx.listener(
                                    |page, _, _, cx| {
                                        page.load_more_latest(cx);
                                    },
                                )),
                            ),
                        )
                    })
                    .into_any_element()
            }
        };

        div()
            .flex()
            .flex_col()
            .gap(px(14.))
            .child(header)
            .child(body)
            .into_any_element()
    }

    fn render_search_grid(&self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let count = self.cards.len();
        if count == 0 {
            return div().into_any_element();
        }
        let bounds = self.scroll.bounds();
        let mut vw = f32::from(bounds.size.width);
        let mut vh = f32::from(bounds.size.height);
        if vw <= 1.0 {
            vw = (f32::from(window.viewport_size().width) - theme::SIDEBAR_WIDTH)
                .max(theme::POSTER_W + 2.0 * f32::from(theme::gutter()));
        }
        if vh <= 1.0 {
            vh = f32::from(window.viewport_size().height).max(720.0);
        }
        let avail = (vw - 2.0 * f32::from(theme::gutter())).max(theme::POSTER_W);
        let cols = ((avail + GRID_GAP_X) / (theme::POSTER_W + GRID_GAP_X))
            .floor()
            .max(1.0) as usize;
        let total_rows = count.div_ceil(cols);
        let scroll_y = (-f32::from(self.scroll.offset().y)).max(0.0);
        let vis_top = (scroll_y - GRID_TOP_FALLBACK - GRID_ROW_STRIDE).max(0.0);
        let vis_bottom = (scroll_y + vh - GRID_TOP_FALLBACK + GRID_ROW_STRIDE).max(0.0);
        let start_row = ((vis_top / GRID_ROW_STRIDE).floor() as usize).min(total_rows);
        let end_row = ((vis_bottom / GRID_ROW_STRIDE).ceil() as usize).min(total_rows);
        let top_h = start_row as f32 * GRID_ROW_STRIDE;
        let bottom_h = (total_rows - end_row) as f32 * GRID_ROW_STRIDE;

        let mut container = div().flex().flex_col();
        if top_h > 0.0 {
            container = container.child(div().h(px(top_h)));
        }
        for row_idx in start_row..end_row {
            let first = row_idx * cols;
            let last = (first + cols).min(count);
            container = container.child(
                div()
                    .flex()
                    .gap(px(GRID_GAP_X))
                    .h(px(GRID_ROW_H))
                    .mb(px(GRID_ROW_GAP))
                    .children((first..last).map(|i| {
                        let card = &self.cards[i];
                        let id = card.id.clone();
                        let mut el =
                            poster_card(("manga-card", i), card.title.clone(), &card.cover_url);
                        if !card.subtitle.is_empty() {
                            el = el.subtitle(card.subtitle.clone());
                        }
                        el.on_click(cx.listener(move |page, _, _, cx| {
                            page.open_manga(id.clone(), cx);
                        }))
                    })),
            );
        }
        if bottom_h > 0.0 {
            container = container.child(div().h(px(bottom_h)));
        }
        container.into_any_element()
    }

    fn render_search_skeleton(&self) -> AnyElement {
        div()
            .flex()
            .flex_wrap()
            .gap_x(px(GRID_GAP_X))
            .gap_y(px(GRID_ROW_GAP))
            .children((0..12).map(|_| {
                div()
                    .flex()
                    .flex_col()
                    .gap(px(10.))
                    .w(px(theme::POSTER_W))
                    .child(
                        div()
                            .w(px(theme::POSTER_W))
                            .h(px(theme::POSTER_H))
                            .rounded(px(CARD_RADIUS))
                            .overflow_hidden()
                            .child(shimmer()),
                    )
                    .child(
                        div()
                            .h(px(14.))
                            .w(px(120.))
                            .rounded(px(4.))
                            .bg(theme::raised()),
                    )
            }))
            .into_any_element()
    }

    fn render_search_results(&self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let body: AnyElement = match &self.search_state {
            SearchState::Idle | SearchState::Loading => self.render_search_skeleton(),
            SearchState::Failed => div()
                .flex()
                .flex_col()
                .items_start()
                .gap(px(14.))
                .py(px(24.))
                .child(
                    div()
                        .text_size(px(theme::BODY))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme::danger())
                        .child("Couldn't reach MangaDex"),
                )
                .child(
                    button("manga-retry", "Try again")
                        .kind(ButtonKind::Secondary)
                        .on_click(cx.listener(|page, _, _, cx| {
                            page.schedule_search(Duration::ZERO, cx);
                        })),
                )
                .into_any_element(),
            SearchState::Ready if self.cards.is_empty() => div()
                .py(px(32.))
                .text_size(px(theme::BODY))
                .text_color(theme::text_muted())
                .child(format!("No manga matched \"{}\".", self.query))
                .into_any_element(),
            SearchState::Ready => {
                let loading_more = self.search_loading_more.is_some();
                let has_more = self.has_more_search();
                div()
                    .flex()
                    .flex_col()
                    .gap(px(12.))
                    .child(self.render_search_grid(window, cx))
                    .when(has_more, |d| {
                        d.child(
                            div().flex().justify_center().pt(px(8.)).pb(px(24.)).child(
                                button(
                                    "manga-load-more",
                                    if loading_more {
                                        "Loading…"
                                    } else {
                                        "Load more"
                                    },
                                )
                                .kind(ButtonKind::Secondary)
                                .disabled(loading_more)
                                .on_click(cx.listener(|page, _, _, cx| page.load_more_search(cx))),
                            ),
                        )
                    })
                    .into_any_element()
            }
        };

        div()
            .flex()
            .flex_col()
            .gap(px(18.))
            .px(theme::gutter())
            .child(
                div()
                    .font_family(theme::DISPLAY_FONT)
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_size(px(theme::SECTION))
                    .text_color(theme::text())
                    .child(format!("Results for \"{}\"", self.query)),
            )
            .child(body)
            .into_any_element()
    }
}

impl Render for MangaPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let input_non_empty = !self.input.read(cx).text().trim().is_empty();
        let searching = input_non_empty || !self.query.is_empty();

        let header = div()
            .flex()
            .flex_col()
            .gap(px(18.))
            .px(theme::gutter())
            .pt(px(36.))
            .pb(px(28.))
            .child(
                div()
                    .font_family(theme::DISPLAY_FONT)
                    .font_weight(FontWeight::BOLD)
                    .text_size(px(theme::PAGE_TITLE))
                    .line_height(px(theme::PAGE_TITLE))
                    .text_color(theme::text())
                    .child("Manga"),
            )
            .child(
                div()
                    .max_w(px(560.))
                    .on_key_down(cx.listener(|page, ev: &KeyDownEvent, _, cx| {
                        if ev.keystroke.key == "enter" {
                            page.schedule_search(Duration::ZERO, cx);
                        }
                    }))
                    .child(self.input.clone()),
            );

        let content: AnyElement = if searching {
            self.render_search_results(window, cx)
        } else {
            let now_unix = db::now();
            div()
                .flex()
                .flex_col()
                .gap(px(36.))
                .children(self.render_continue_section(cx))
                .child(self.render_hot_section(now_unix, cx))
                .child(self.render_popular_section(cx))
                .child(self.render_recently_added_section(cx))
                .child(self.render_latest_section(window, now_unix, cx))
                .into_any_element()
        };

        div()
            .id("manga-page")
            .size_full()
            .overflow_y_scroll()
            .axis_locked()
            .track_scroll(&self.scroll)
            .pb(px(56.))
            .child(header)
            .child(content)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mangadex::Chapter;

    #[test]
    fn manga_subtitle_formats_year_and_status() {
        assert_eq!(
            format_manga_subtitle(Some(2020), Some("ongoing")),
            "2020 · Ongoing"
        );
        assert_eq!(format_manga_subtitle(Some(2018), None), "2018");
        assert_eq!(format_manga_subtitle(None, Some("completed")), "Completed");
        assert_eq!(format_manga_subtitle(None, Some("")), "");
        assert_eq!(format_manga_subtitle(None, None), "");
    }

    #[test]
    fn continue_subtitle_formats_chapter() {
        assert_eq!(format_continue_subtitle(Some("12")), "Ch. 12");
        assert_eq!(format_continue_subtitle(Some("14.5")), "Ch. 14.5");
        assert_eq!(format_continue_subtitle(Some("")), "Continue reading");
        assert_eq!(format_continue_subtitle(None), "Continue reading");
    }

    #[test]
    fn append_unique_updates_dedupes_by_manga_id() {
        let make = |id: &str, ch: &str| MangaUpdate {
            manga: Manga {
                id: id.into(),
                title: id.into(),
                ..Default::default()
            },
            chapter: Chapter {
                id: ch.into(),
                pages: 10,
                ..Default::default()
            },
            readable_at: None,
        };
        let mut list = vec![make("m1", "c1"), make("m2", "c2")];
        let added = append_unique_updates(
            &mut list,
            vec![make("m2", "c2-old"), make("m3", "c3"), make("m3", "c3-dup")],
        );
        assert_eq!(added, 1);
        assert_eq!(
            list.iter().map(|u| u.manga.id.as_str()).collect::<Vec<_>>(),
            vec!["m1", "m2", "m3"]
        );
        assert_eq!(list[1].chapter.id, "c2");
    }

    #[test]
    fn effective_latest_columns_collapses_when_narrow() {
        assert_eq!(effective_latest_columns(true, 1000.0), 2);
        assert_eq!(effective_latest_columns(true, 820.0), 2);
        assert_eq!(effective_latest_columns(true, 700.0), 1);
        assert_eq!(effective_latest_columns(false, 1200.0), 1);
    }
}
