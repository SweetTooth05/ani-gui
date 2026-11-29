//! Manga browse and search page backed by MangaDex, with a Continue reading
//! row from local reading progress.

use std::time::Duration;

use gpui::{
    AnyElement, Context, Entity, FontWeight, IntoElement, KeyDownEvent, ScrollHandle, SharedString,
    Subscription, Task, WeakEntity, Window, div, prelude::*, px,
};

use crate::app::{AppState, Root, Route};
use crate::db::lock;
use crate::manga;
use crate::mangadex::{self, Manga};
use crate::model::MangaProgress;
use crate::ui::components::button::{ButtonKind, button};
use crate::ui::components::image::shimmer;
use crate::ui::components::poster::poster_card;
use crate::ui::components::row::row;
use crate::ui::components::text_input::{Changed, TextInput};
use crate::ui::theme;

const DEBOUNCE: Duration = Duration::from_millis(300);
const RECENT_LIMIT: usize = 12;
const GRID_GAP_X: f32 = 22.;
const GRID_ROW_H: f32 = 308.;
const GRID_ROW_GAP: f32 = 30.;
const GRID_ROW_STRIDE: f32 = GRID_ROW_H + GRID_ROW_GAP;
/// Fallback vertical offset before the grid's first layout measurement.
const GRID_TOP_FALLBACK: f32 = 220.;
/// Approximate vertical space taken by the Continue reading row when visible.
const CONTINUE_ROW_HEIGHT: f32 = 360.;

enum State {
    Loading,
    Ready,
    Failed(String),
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
        .map(capitalize_status);
    match (year, status) {
        (Some(y), Some(s)) => format!("{y} · {s}"),
        (Some(y), None) => y.to_string(),
        (None, Some(s)) => s,
        (None, None) => String::new(),
    }
}

fn capitalize_status(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(first) => {
            let mut out = first.to_uppercase().to_string();
            out.push_str(chars.as_str());
            out
        }
        None => String::new(),
    }
}

pub(crate) fn format_continue_subtitle(chapter: Option<&str>) -> String {
    match chapter.map(str::trim).filter(|c| !c.is_empty()) {
        Some(ch) => format!("Ch. {ch}"),
        None => "Continue reading".into(),
    }
}

pub struct MangaPage {
    root: WeakEntity<Root>,
    input: Entity<TextInput>,
    query: String,
    recent: Vec<MangaProgress>,
    cards: Vec<MangaCard>,
    total: u32,
    state: State,
    pending: Option<Task<()>>,
    loading_more: Option<Task<()>>,
    recent_task: Option<Task<()>>,
    scroll: ScrollHandle,
    recent_scroll: ScrollHandle,
    _changes: Subscription,
}

impl MangaPage {
    pub fn new(root: WeakEntity<Root>, cx: &mut Context<Self>) -> Self {
        let input = cx.new(|cx| TextInput::new("Search manga on MangaDex", cx));
        let changes = cx.subscribe(&input, |page, _, _: &Changed, cx| {
            page.schedule(DEBOUNCE, cx);
        });
        let mut page = MangaPage {
            root,
            input,
            query: String::new(),
            recent: Vec::new(),
            cards: Vec::new(),
            total: 0,
            state: State::Loading,
            pending: None,
            loading_more: None,
            recent_task: None,
            scroll: ScrollHandle::new(),
            recent_scroll: ScrollHandle::new(),
            _changes: changes,
        };
        page.refresh_recent(cx);
        page.schedule(Duration::ZERO, cx);
        page
    }

    pub fn refresh_recent(&mut self, cx: &mut Context<Self>) {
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

    fn schedule(&mut self, delay: Duration, cx: &mut Context<Self>) {
        let query = self.input.read(cx).text().trim().to_string();
        let db = cx.try_global::<AppState>().map(|s| s.db.clone());
        self.loading_more = None;
        self.pending = Some(cx.spawn(async move |this, cx| {
            if !delay.is_zero() {
                cx.background_executor().timer(delay).await;
            }
            this.update(cx, |page, cx| {
                page.state = State::Loading;
                cx.notify();
            })
            .ok();
            let q = query.clone();
            let fetched = cx
                .background_spawn(async move {
                    let title = (!q.is_empty()).then_some(q.as_str());
                    match &db {
                        Some(db) => manga::search(db, title, 0),
                        None => mangadex::search(title, 0),
                    }
                })
                .await;
            this.update(cx, |page, cx| {
                page.pending = None;
                page.query = query;
                match fetched {
                    Ok((list, total)) => {
                        page.cards = list.iter().map(MangaCard::from_manga).collect();
                        page.total = total;
                        page.state = State::Ready;
                    }
                    Err(err) => {
                        page.cards.clear();
                        page.total = 0;
                        page.state = State::Failed(format!("{err:#}"));
                    }
                }
                cx.notify();
            })
            .ok();
        }));
    }

    fn load_more(&mut self, cx: &mut Context<Self>) {
        if self.loading_more.is_some() || self.cards.len() >= self.total as usize {
            return;
        }
        let offset = self.cards.len() as u32;
        let query = self.query.clone();
        let db = cx.try_global::<AppState>().map(|s| s.db.clone());
        self.loading_more = Some(cx.spawn(async move |this, cx| {
            let fetched = cx
                .background_spawn(async move {
                    let title = (!query.is_empty()).then_some(query.as_str());
                    match &db {
                        Some(db) => manga::search(db, title, offset),
                        None => mangadex::search(title, offset),
                    }
                })
                .await;
            this.update(cx, |page, cx| {
                page.loading_more = None;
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

    fn has_more(&self) -> bool {
        (self.cards.len() as u32) < self.total
    }

    fn render_grid(&self, window: &Window, has_recent: bool, cx: &mut Context<Self>) -> AnyElement {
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
        let grid_top = if has_recent {
            GRID_TOP_FALLBACK + CONTINUE_ROW_HEIGHT
        } else {
            GRID_TOP_FALLBACK
        };
        let avail = (vw - 2.0 * f32::from(theme::gutter())).max(theme::POSTER_W);
        let cols = ((avail + GRID_GAP_X) / (theme::POSTER_W + GRID_GAP_X))
            .floor()
            .max(1.0) as usize;
        let total_rows = count.div_ceil(cols);
        let scroll_y = (-f32::from(self.scroll.offset().y)).max(0.0);
        let vis_top = (scroll_y - grid_top - GRID_ROW_STRIDE).max(0.0);
        let vis_bottom = (scroll_y + vh - grid_top + GRID_ROW_STRIDE).max(0.0);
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

    fn render_skeleton(&self) -> AnyElement {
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
                            .rounded(px(10.))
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
}

impl Render for MangaPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let searching = !self.query.is_empty();
        let show_recent = !searching && !self.recent.is_empty();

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
                            page.schedule(Duration::ZERO, cx);
                        }
                    }))
                    .child(self.input.clone()),
            );

        let continue_row: Option<AnyElement> = show_recent.then(|| {
            let cards = self.recent.iter().enumerate().map(|(i, item)| {
                let id = item.manga_id.clone();
                let cover = item.cover_url.clone().unwrap_or_default();
                let subtitle = format_continue_subtitle(item.chapter.as_deref());
                poster_card(("manga-recent", i), item.title.clone(), &cover)
                    .subtitle(subtitle)
                    .on_click(cx.listener(move |page, _, _, cx| page.open_manga(id.clone(), cx)))
                    .into_any_element()
            });
            div()
                .pb(px(36.))
                .child(row(
                    "manga-continue",
                    "Continue reading",
                    &self.recent_scroll,
                    cards,
                ))
                .into_any_element()
        });

        let section_title = if searching {
            format!("Results for \"{}\"", self.query)
        } else {
            "Popular".into()
        };

        let body: AnyElement = match &self.state {
            State::Loading => self.render_skeleton(),
            State::Failed(_err) => div()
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
                        .on_click(cx.listener(|page, _, _, cx| page.schedule(Duration::ZERO, cx))),
                )
                .into_any_element(),
            State::Ready if self.cards.is_empty() => div()
                .py(px(32.))
                .text_size(px(theme::BODY))
                .text_color(theme::text_muted())
                .child(if searching {
                    format!("No manga matched \"{}\".", self.query)
                } else {
                    "No manga available right now.".into()
                })
                .into_any_element(),
            State::Ready => {
                let loading_more = self.loading_more.is_some();
                let has_more = self.has_more();
                div()
                    .flex()
                    .flex_col()
                    .gap(px(12.))
                    .child(self.render_grid(window, show_recent, cx))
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
                                .on_click(cx.listener(|page, _, _, cx| page.load_more(cx))),
                            ),
                        )
                    })
                    .into_any_element()
            }
        };

        div()
            .id("manga-page")
            .size_full()
            .overflow_y_scroll()
            .track_scroll(&self.scroll)
            .pb(px(48.))
            .child(header)
            .children(continue_row)
            .child(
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
                            .child(section_title),
                    )
                    .child(body),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
