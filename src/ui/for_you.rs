//! Full "For you" recommendations page: up to 60 score-aware picks with a
//! one-line reason caption beneath each poster.

use std::sync::Mutex;

use gpui::{
    AnyElement, Context, FontWeight, IntoElement, ScrollHandle, SharedString, Subscription, Task,
    WeakEntity, Window, div, prelude::*, px, relative,
};

use crate::app::{AppState, Root, Route, ShowRef};
use crate::catalog;
use crate::db::{self, Db};
use crate::lists::{self, Account};
use crate::model::display_generation;
use crate::recommend::{FOR_YOU_LIMIT, Recommendation};
use crate::ui::accounts;
use crate::ui::calendar::local_offset;
use crate::ui::components::button::{ButtonKind, button};
use crate::ui::components::icon::brand_mark;
use crate::ui::components::image::shimmer;
use crate::ui::components::poster::poster_card;
use crate::ui::home;
use crate::ui::metadata::CardMeta;
use crate::ui::theme;
use crate::ui::view_models::media_title;

const GRID_GAP_X: f32 = 22.;
/// Extra height over Search's 308 px row so a longer reason caption does not
/// clip into the row below.
const GRID_ROW_H: f32 = 324.;
const GRID_ROW_GAP: f32 = 30.;
const GRID_ROW_STRIDE: f32 = GRID_ROW_H + GRID_ROW_GAP;
/// Fallback y-offset of the poster grid before its first layout.
const GRID_TOP_Y: f32 = 168.;

struct PrecomputedCard {
    anilist_id: i64,
    title: SharedString,
    cover_url: String,
    reason: SharedString,
    meta: CardMeta,
}

enum State {
    Loading,
    Ready {
        recs: Vec<Recommendation>,
        cards: Vec<PrecomputedCard>,
    },
}

pub struct ForYouPage {
    root: WeakEntity<Root>,
    state: State,
    connected: bool,
    display_gen: u64,
    load_task: Option<Task<()>>,
    scroll: ScrollHandle,
    _lists_changed: Option<Subscription>,
}

impl ForYouPage {
    pub fn new(root: WeakEntity<Root>, cx: &mut Context<Self>) -> Self {
        let mut page = ForYouPage {
            root,
            state: State::Loading,
            connected: false,
            display_gen: display_generation(),
            load_task: None,
            scroll: ScrollHandle::new(),
            _lists_changed: accounts::observe(cx, |page: &mut Self, cx| page.reload(cx)),
        };
        page.reload(cx);
        page
    }

    pub fn reload(&mut self, cx: &mut Context<Self>) {
        let Some(db) = cx.try_global::<AppState>().map(|s| s.db.clone()) else {
            return;
        };
        self.load_task = Some(cx.spawn(async move |this, cx| {
            let (recs, connected) = cx.background_spawn(async move { load(&db) }).await;
            this.update(cx, |page, cx| {
                page.load_task = None;
                page.connected = connected;
                page.display_gen = display_generation();
                let cards = build_cards(&recs);
                page.state = State::Ready { recs, cards };
                cx.notify();
            })
            .ok();
        }));
    }

    fn back(&self, cx: &mut Context<Self>) {
        self.root.update(cx, |root, cx| root.back(cx)).ok();
    }

    fn navigate(&self, route: Route, cx: &mut Context<Self>) {
        self.root
            .update(cx, |root, cx| root.navigate(route, cx))
            .ok();
    }

    fn open_index(&self, index: usize, cx: &mut Context<Self>) {
        let State::Ready { cards, .. } = &self.state else {
            return;
        };
        let Some(card) = cards.get(index) else {
            return;
        };
        self.navigate(
            Route::Show(ShowRef {
                allanime: None,
                anilist_id: Some(card.anilist_id),
                title: card.title.to_string(),
            }),
            cx,
        );
    }

    fn grid_top(&self) -> f32 {
        let container = self.scroll.bounds();
        match self.scroll.bounds_for_item(1) {
            Some(grid) if container.size.height > px(1.) => {
                f32::from(grid.origin.y - container.origin.y)
            }
            _ => GRID_TOP_Y,
        }
    }

    fn render_grid(
        &self,
        cards: &[PrecomputedCard],
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if cards.is_empty() {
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
        let scroll_y = (-f32::from(self.scroll.offset().y)).max(0.0);
        let win = grid_window(cards.len(), vw, vh, scroll_y, self.grid_top());

        let mut container = div().flex().flex_col();
        if win.top_h > 0.0 {
            container = container.child(div().h(px(win.top_h)));
        }
        for row in win.start_row..win.end_row {
            let first = row * win.cols;
            let last = (first + win.cols).min(cards.len());
            container = container.child(
                div()
                    .flex()
                    .gap(px(GRID_GAP_X))
                    .h(px(GRID_ROW_H))
                    .mb(px(GRID_ROW_GAP))
                    .children((first..last).map(|i| {
                        let card = &cards[i];
                        let el =
                            poster_card(("for-you-card", i), card.title.clone(), &card.cover_url)
                                .meta(card.meta.clone())
                                .on_click(
                                    cx.listener(move |page, _, _, cx| page.open_index(i, cx)),
                                );
                        if card.reason.is_empty() {
                            el
                        } else {
                            el.subtitle(card.reason.clone())
                        }
                    })),
            );
        }
        if win.bottom_h > 0.0 {
            container = container.child(div().h(px(win.bottom_h)));
        }
        container.into_any_element()
    }

    fn render_body(&self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        match &self.state {
            State::Loading => div()
                .flex()
                .flex_wrap()
                .gap_x(px(GRID_GAP_X))
                .gap_y(px(GRID_ROW_GAP))
                .children((0..12usize).map(|i| {
                    div()
                        .id(("for-you-skeleton", i))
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
                                .w(px(120.))
                                .h(px(14.))
                                .rounded(px(4.))
                                .bg(theme::raised()),
                        )
                        .child(
                            div()
                                .w(px(90.))
                                .h(px(11.))
                                .rounded(px(4.))
                                .bg(theme::raised()),
                        )
                }))
                .into_any_element(),
            State::Ready { cards, .. } if cards.is_empty() => div()
                .flex()
                .flex_col()
                .items_start()
                .gap(px(16.))
                .pt(px(12.))
                .child(brand_mark(56.).opacity(0.9))
                .child(
                    div()
                        .max_w(px(520.))
                        .line_height(relative(1.5))
                        .text_size(px(theme::BODY))
                        .text_color(theme::text_dim())
                        .child("Rate a few shows or watch something to get recommendations."),
                )
                .child(
                    div()
                        .flex()
                        .gap(px(10.))
                        .child(
                            button("for-you-search", "Find a show")
                                .kind(ButtonKind::Secondary)
                                .on_click(
                                    cx.listener(|page, _, _, cx| page.navigate(Route::Search, cx)),
                                ),
                        )
                        .when(!self.connected, |d| {
                            d.child(
                                button("for-you-accounts", "Connect an account")
                                    .kind(ButtonKind::Ghost)
                                    .on_click(cx.listener(|page, _, _, cx| {
                                        page.navigate(Route::Settings, cx)
                                    })),
                            )
                        }),
                )
                .into_any_element(),
            State::Ready { cards, .. } => self.render_grid(cards, window, cx),
        }
    }
}

impl Render for ForYouPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let display_gen = display_generation();
        if self.display_gen != display_gen {
            self.display_gen = display_gen;
            if let State::Ready { recs, cards } = &mut self.state {
                *cards = build_cards(recs);
            }
        }
        let header = div()
            .flex()
            .flex_col()
            .gap(px(10.))
            .px(theme::gutter())
            .pt(px(36.))
            .pb(px(28.))
            .child(
                div().flex().child(
                    button("for-you-back", "‹ Back")
                        .kind(ButtonKind::Ghost)
                        .compact()
                        .on_click(cx.listener(|page, _, _, cx| page.back(cx))),
                ),
            )
            .child(
                div()
                    .font_family(theme::DISPLAY_FONT)
                    .font_weight(FontWeight::BOLD)
                    .text_size(px(theme::PAGE_TITLE))
                    .line_height(px(theme::PAGE_TITLE))
                    .text_color(theme::text())
                    .child("For you"),
            )
            .child(
                div()
                    .text_size(px(theme::BODY))
                    .text_color(theme::text_muted())
                    .child(subtitle(self.connected)),
            );

        let body = div()
            .px(theme::gutter())
            .pb(px(64.))
            .child(self.render_body(window, cx));

        let mut page = div()
            .id("for-you-page")
            .size_full()
            .overflow_y_scroll()
            .track_scroll(&self.scroll)
            .child(header)
            .child(body);
        page.style().restrict_scroll_to_axis = Some(true);
        page
    }
}

pub(crate) fn subtitle(connected: bool) -> &'static str {
    if connected {
        "Based on your MyAnimeList and AniList ratings"
    } else {
        "Based on what you've watched"
    }
}

fn load(db: &Mutex<Db>) -> (Vec<Recommendation>, bool) {
    let connected = lists::accounts(db).iter().any(Account::connected);
    let cw_seeds = home::cached_continue_seeds(db);
    let mut recs = catalog::recommendations(db, &cw_seeds);
    recs.truncate(FOR_YOU_LIMIT);
    (recs, connected)
}

fn build_cards(recs: &[Recommendation]) -> Vec<PrecomputedCard> {
    let now = db::now();
    let tz = local_offset(now);
    recs.iter()
        .map(|rec| PrecomputedCard {
            anilist_id: rec.media.id,
            title: SharedString::from(media_title(&rec.media).to_string()),
            cover_url: rec.media.cover_url.clone(),
            reason: SharedString::from(rec.reason.clone()),
            meta: CardMeta::from_media(&rec.media, now, tz),
        })
        .collect()
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct GridWindow {
    cols: usize,
    start_row: usize,
    end_row: usize,
    top_h: f32,
    bottom_h: f32,
}

/// Column and visible-row math matching `SearchPage::render_grid`.
fn grid_window(count: usize, vw: f32, vh: f32, scroll_y: f32, grid_top: f32) -> GridWindow {
    let avail = (vw - 2.0 * f32::from(theme::gutter())).max(theme::POSTER_W);
    let cols = ((avail + GRID_GAP_X) / (theme::POSTER_W + GRID_GAP_X))
        .floor()
        .max(1.0) as usize;
    let total_rows = count.div_ceil(cols);
    let vis_top = (scroll_y - grid_top - GRID_ROW_STRIDE).max(0.0);
    let vis_bottom = (scroll_y + vh - grid_top + GRID_ROW_STRIDE).max(0.0);
    let start_row = ((vis_top / GRID_ROW_STRIDE).floor() as usize).min(total_rows);
    let end_row = ((vis_bottom / GRID_ROW_STRIDE).ceil() as usize).min(total_rows);
    let top_h = start_row as f32 * GRID_ROW_STRIDE;
    let bottom_h = (total_rows - end_row) as f32 * GRID_ROW_STRIDE;
    GridWindow {
        cols,
        start_row,
        end_row,
        top_h,
        bottom_h,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subtitle_switches_with_connected_accounts() {
        assert_eq!(
            subtitle(true),
            "Based on your MyAnimeList and AniList ratings"
        );
        assert_eq!(subtitle(false), "Based on what you've watched");
    }

    #[test]
    fn grid_window_virtualises_rows() {
        let win = grid_window(60, 1100.0, 720.0, 0.0, 168.0);
        assert!(win.cols >= 4);
        assert_eq!(win.start_row, 0);
        assert!(win.end_row > 0);
        assert!(win.end_row <= 60usize.div_ceil(win.cols));
        assert_eq!(win.top_h, 0.0);

        let scrolled = grid_window(60, 1100.0, 720.0, 1800.0, 168.0);
        assert!(scrolled.start_row > 0);
        assert!(scrolled.top_h > 0.0);
    }
}
