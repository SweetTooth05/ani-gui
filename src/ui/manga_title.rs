//! Manga series detail page: responsive two-column layout with cover and
//! metadata sidebar on the left, title/alt names/description/actions and
//! in-app-only chapter list on the right.

use std::collections::HashSet;

use gpui::{
    AnyElement, Context, FocusHandle, FontWeight, IntoElement, ScrollHandle, SharedString, Task,
    WeakEntity, Window, div, prelude::*, px, relative,
};

use crate::app::{AppState, Root, Route};
use crate::db::{self, lock};
use crate::manga;
use crate::mangadex::{self, Chapter, Manga};
use crate::model::MangaProgress;
use crate::ui::components::button::{ButtonKind, button};
use crate::ui::components::dropdown::dropdown;
use crate::ui::components::icon::icon;
use crate::ui::components::image::{rounded_image, shimmer};
use crate::ui::components::scroll::AxisLocked;
use crate::ui::theme;

const LEFT_COL_W: f32 = 240.;
const COVER_W: f32 = 240.;
const COVER_H: f32 = 360.;
const NARROW_BREAKPOINT: f32 = 840.;
const INITIAL_CHAPTERS_SHOWN: usize = 10;
const CHAPTER_ROW_H: f32 = 64.;
const CHAPTER_ROW_GAP: f32 = 6.;
const CHAPTER_ROW_STRIDE: f32 = CHAPTER_ROW_H + CHAPTER_ROW_GAP;
/// Conservative bounds on where the chapter list starts vertically.
const CHAPTER_LIST_MIN_TOP: f32 = 240.;
const CHAPTER_LIST_MAX_TOP: f32 = 1100.;

/// Window for showing the "NEW" badge on browse cards (< 24 hours).
pub(crate) const NEW_BROWSE_WINDOW_SECS: i64 = 24 * 60 * 60;
/// Window for showing the "NEW" badge on series chapter rows (< 7 days).
pub(crate) const NEW_SERIES_WINDOW_SECS: i64 = 7 * 24 * 60 * 60;

/// Translation languages offered in the chapter language selector.
pub const LANGUAGES: &[(&str, &str)] = &[
    ("en", "English"),
    ("ja", "Japanese"),
    ("es-la", "Spanish (LA)"),
    ("pt-br", "Portuguese (BR)"),
    ("fr", "French"),
    ("de", "German"),
    ("it", "Italian"),
    ("ru", "Russian"),
    ("id", "Indonesian"),
    ("vi", "Vietnamese"),
    ("zh", "Chinese"),
    ("ko", "Korean"),
];

fn language_label(code: &str) -> String {
    LANGUAGES
        .iter()
        .find(|(c, _)| *c == code)
        .map(|(_, name)| (*name).to_string())
        .unwrap_or_else(|| code.to_string())
}

/// Strips MangaDex markdown links (`[label](url)`) to plain `label` text.
pub(crate) fn strip_md_links(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'['
            && let Some((label, after)) = parse_md_link(s, i)
        {
            out.push_str(label);
            i = after;
            continue;
        }
        let ch = s[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// If `s[start..]` begins with `[label](url)` (allowing balanced parentheses
/// inside `url`), returns `(label, byte_index_after_closing_paren)`.
fn parse_md_link(s: &str, start: usize) -> Option<(&str, usize)> {
    let rest = &s[start + 1..];
    let mut close_bracket = None;
    let mut depth = 0usize;
    for (idx, ch) in rest.char_indices() {
        match ch {
            '[' => depth += 1,
            ']' if depth == 0 => {
                close_bracket = Some(idx);
                break;
            }
            ']' => depth -= 1,
            _ => {}
        }
    }
    let close_bracket = close_bracket?;
    let label = &rest[..close_bracket];
    let after_bracket = start + 1 + close_bracket + 1;
    if s.as_bytes().get(after_bracket) != Some(&b'(') {
        return None;
    }
    let url_rest = &s[after_bracket + 1..];
    let mut paren_depth = 0usize;
    for (idx, ch) in url_rest.char_indices() {
        match ch {
            '(' => paren_depth += 1,
            ')' if paren_depth == 0 => {
                return Some((label, after_bracket + 1 + idx + 1));
            }
            ')' => paren_depth -= 1,
            _ => {}
        }
    }
    None
}

/// Used by the reader top bar as well as tests.
pub(crate) fn format_chapter_heading(chapter: Option<&str>, title: Option<&str>) -> String {
    let num = chapter.map(str::trim).filter(|s| !s.is_empty());
    let title = title.map(str::trim).filter(|s| !s.is_empty());
    match (num, title) {
        (Some(n), Some(t)) => format!("Ch. {n} — {t}"),
        (Some(n), None) => format!("Ch. {n}"),
        (None, Some(t)) => format!("Oneshot — {t}"),
        (None, None) => "Oneshot".into(),
    }
}

/// Compact chapter label for cards and chapter rows: `"Vol. 3 Ch. 12"`,
/// `"Ch. 1200"`, `"Vol. 1"`, or `"Oneshot"`.
pub(crate) fn format_chapter_label(volume: Option<&str>, chapter: Option<&str>) -> String {
    let vol = volume.map(str::trim).filter(|s| !s.is_empty());
    let ch = chapter.map(str::trim).filter(|s| !s.is_empty());
    match (vol, ch) {
        (Some(v), Some(c)) => format!("Vol. {v} Ch. {c}"),
        (None, Some(c)) => format!("Ch. {c}"),
        (Some(v), None) => format!("Vol. {v}"),
        (None, None) => "Oneshot".into(),
    }
}

/// Derives series type from MangaDex `originalLanguage`.
pub(crate) fn manga_type_label(original_language: Option<&str>) -> &'static str {
    match original_language
        .map(str::trim)
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("ja") => "Manga",
        Some("ko") => "Manhwa",
        Some("zh" | "zh-hk") => "Manhua",
        _ => "Comic",
    }
}

pub(crate) fn capitalize_word(s: &str) -> String {
    let s = s.trim();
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

/// Formats an ISO-8601 timestamp relative to `now_unix` (e.g. `"3h ago"`, `"2d ago"`).
pub(crate) fn format_relative_time(iso: Option<&str>, now_unix: i64) -> Option<String> {
    let then = iso.and_then(mangadex::parse_iso8601)?;
    let diff = now_unix - then;
    if diff < 60 {
        Some("just now".into())
    } else if diff < 3600 {
        Some(format!("{}m ago", diff / 60))
    } else if diff < 86_400 {
        Some(format!("{}h ago", diff / 3600))
    } else if diff < 30 * 86_400 {
        Some(format!("{}d ago", diff / 86_400))
    } else if diff < 365 * 86_400 {
        Some(format!("{}mo ago", diff / (30 * 86_400)))
    } else {
        Some(format!("{}y ago", diff / (365 * 86_400)))
    }
}

/// True when `iso` is strictly less than `max_age_secs` older than `now_unix`
/// (allowing up to 5 minutes of clock skew into the future).
pub(crate) fn is_recent_chapter(iso: Option<&str>, now_unix: i64, max_age_secs: i64) -> bool {
    let Some(then) = iso.and_then(mangadex::parse_iso8601) else {
        return false;
    };
    let age = now_unix - then;
    (-300..max_age_secs).contains(&age)
}

/// Small theme-token status indicator: accent dot for ongoing, check icon for
/// completed, danger dot for hiatus/cancelled.
pub(crate) fn render_status_indicator(status: Option<&str>) -> Option<AnyElement> {
    let normalized = status.map(str::trim).map(str::to_ascii_lowercase)?;
    match normalized.as_str() {
        "ongoing" => Some(
            div()
                .flex_none()
                .size(px(7.))
                .rounded_full()
                .bg(theme::accent())
                .into_any_element(),
        ),
        "completed" => Some(
            icon("check")
                .size(px(12.))
                .text_color(theme::text_dim())
                .into_any_element(),
        ),
        "hiatus" | "cancelled" => Some(
            div()
                .flex_none()
                .size(px(7.))
                .rounded_full()
                .bg(theme::danger())
                .into_any_element(),
        ),
        _ => None,
    }
}

/// Compact "NEW" pill badge rendered in the active accent colour.
pub(crate) fn render_new_badge() -> AnyElement {
    div()
        .flex_none()
        .px(px(6.))
        .py(px(1.5))
        .rounded(px(4.))
        .bg(theme::accent())
        .text_size(px(10.))
        .line_height(px(12.))
        .font_weight(FontWeight::BOLD)
        .text_color(theme::on_accent())
        .child("NEW")
        .into_any_element()
}

fn dedupe_alt_titles(main_title: &str, alt_titles: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    let main_norm = main_title.trim().to_ascii_lowercase();
    if !main_norm.is_empty() {
        seen.insert(main_norm);
    }
    let mut out = Vec::new();
    for alt in alt_titles {
        let trimmed = alt.trim();
        if trimmed.is_empty() {
            continue;
        }
        let key = trimmed.to_ascii_lowercase();
        if seen.insert(key) {
            out.push(trimmed.to_string());
        }
    }
    out
}

fn is_long_description(desc: &str) -> bool {
    desc.chars().count() > 260 || desc.lines().count() > 4
}

/// Filters out unreadable chapters defensively so no external-only or
/// zero-page chapter is ever listed or opened.
pub(crate) fn filter_readable_chapters(chapters: Vec<Chapter>) -> Vec<Chapter> {
    chapters.into_iter().filter(Chapter::readable).collect()
}

/// Picks the first readable chapter in reading order (ascending).
pub(crate) fn first_readable_chapter_id(chapters: &[Chapter]) -> Option<String> {
    chapters
        .iter()
        .find(|ch| ch.readable())
        .map(|ch| ch.id.clone())
}

enum LoadState<T> {
    Loading,
    Ready(T),
    Failed(String),
}

pub struct MangaTitlePage {
    manga_id: String,
    root: WeakEntity<Root>,
    manga: LoadState<Manga>,
    /// Readable chapters in ascending (reading) order.
    chapters: LoadState<Vec<Chapter>>,
    progress: Option<MangaProgress>,
    language: String,
    lang_menu_open: bool,
    lang_focus: FocusHandle,
    alt_names_open: bool,
    desc_expanded: bool,
    sort_newest_first: bool,
    show_all_chapters: bool,
    title_task: Option<Task<()>>,
    chapters_task: Option<Task<()>>,
    progress_task: Option<Task<()>>,
    scroll: ScrollHandle,
}

impl MangaTitlePage {
    pub fn new(id: String, root: WeakEntity<Root>, cx: &mut Context<Self>) -> Self {
        let language = cx
            .try_global::<AppState>()
            .map(|s| s.settings.manga_language.clone())
            .filter(|l| !l.trim().is_empty())
            .unwrap_or_else(|| "en".to_string());
        let mut page = MangaTitlePage {
            manga_id: id,
            root,
            manga: LoadState::Loading,
            chapters: LoadState::Loading,
            progress: None,
            language,
            lang_menu_open: false,
            lang_focus: cx.focus_handle(),
            alt_names_open: false,
            desc_expanded: false,
            sort_newest_first: true,
            show_all_chapters: false,
            title_task: None,
            chapters_task: None,
            progress_task: None,
            scroll: ScrollHandle::new(),
        };
        page.load_title(cx);
        page.load_chapters(cx);
        page.refresh_progress(cx);
        page
    }

    pub fn refresh_progress(&mut self, cx: &mut Context<Self>) {
        let Some(db) = cx.try_global::<AppState>().map(|s| s.db.clone()) else {
            return;
        };
        let id = self.manga_id.clone();
        self.progress_task = Some(cx.spawn(async move |this, cx| {
            let progress = cx
                .background_spawn(async move { lock(&db).manga_progress(&id).ok().flatten() })
                .await;
            this.update(cx, |page, cx| {
                page.progress_task = None;
                page.progress = progress;
                cx.notify();
            })
            .ok();
        }));
    }

    fn load_title(&mut self, cx: &mut Context<Self>) {
        let db = cx.try_global::<AppState>().map(|s| s.db.clone());
        let id = self.manga_id.clone();
        self.manga = LoadState::Loading;
        self.title_task = Some(cx.spawn(async move |this, cx| {
            let fetched = cx
                .background_spawn(async move {
                    match &db {
                        Some(db) => manga::title(db, &id),
                        None => mangadex::manga(&id),
                    }
                })
                .await;
            this.update(cx, |page, cx| {
                page.title_task = None;
                page.manga = match fetched {
                    Ok(m) => LoadState::Ready(m),
                    Err(err) => LoadState::Failed(format!("{err:#}")),
                };
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    fn load_chapters(&mut self, cx: &mut Context<Self>) {
        let db = cx.try_global::<AppState>().map(|s| s.db.clone());
        let id = self.manga_id.clone();
        let lang = self.language.clone();
        self.chapters = LoadState::Loading;
        self.show_all_chapters = false;
        self.chapters_task = Some(cx.spawn(async move |this, cx| {
            let fetched = cx
                .background_spawn(async move {
                    match &db {
                        Some(db) => manga::chapters(db, &id, &lang),
                        None => mangadex::feed(&id, &lang),
                    }
                })
                .await;
            this.update(cx, |page, cx| {
                page.chapters_task = None;
                page.chapters = match fetched {
                    Ok(list) => LoadState::Ready(filter_readable_chapters(list)),
                    Err(err) => LoadState::Failed(format!("{err:#}")),
                };
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    fn set_language(&mut self, lang: String, cx: &mut Context<Self>) {
        if self.language == lang {
            return;
        }
        self.language = lang.clone();
        if let Some(state) = cx.try_global::<AppState>() {
            let db = state.db.clone();
            let mut settings = state.settings.clone();
            settings.manga_language = lang;
            cx.global_mut::<AppState>().settings = settings.clone();
            cx.background_spawn(async move {
                if let Err(err) = lock(&db).save_settings(&settings) {
                    eprintln!("ani-gui: saving manga language: {err:#}");
                }
            })
            .detach();
        }
        self.load_chapters(cx);
    }

    fn open_reader(&self, chapter_id: String, cx: &mut Context<Self>) {
        let manga_id = self.manga_id.clone();
        self.root
            .update(cx, |root, cx| {
                root.navigate(
                    Route::MangaReader {
                        manga_id,
                        chapter_id,
                    },
                    cx,
                );
            })
            .ok();
    }

    fn back(&self, cx: &mut Context<Self>) {
        self.root.update(cx, |root, cx| root.back(cx)).ok();
    }

    fn first_readable_id(&self) -> Option<String> {
        match &self.chapters {
            LoadState::Ready(list) => first_readable_chapter_id(list),
            _ => None,
        }
    }

    fn render_back_bar(&self, cx: &mut Context<Self>) -> AnyElement {
        div()
            .flex()
            .items_center()
            .pt(px(24.))
            .pb(px(16.))
            .px(theme::gutter())
            .child(
                div()
                    .id("manga-title-back")
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .px(px(10.))
                    .h(px(34.))
                    .rounded(px(8.))
                    .cursor_pointer()
                    .text_size(px(theme::SMALL))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme::text_dim())
                    .hover(|s| s.bg(theme::ghost_hover()).text_color(theme::text()))
                    .on_click(cx.listener(|page, _, _, cx| page.back(cx)))
                    .child(
                        icon("arrow-left")
                            .size(px(16.))
                            .text_color(theme::text_dim()),
                    )
                    .child("Back"),
            )
            .into_any_element()
    }

    fn render_left_column(&self, manga: &Manga, narrow: bool) -> AnyElement {
        let light = theme::is_light();
        let cover = div()
            .flex_none()
            .w(px(COVER_W))
            .h(px(COVER_H))
            .rounded(px(12.))
            .bg(theme::raised())
            .when(light, |d| d.shadow(theme::shadow_md()))
            .child(match manga.cover_url.as_deref().filter(|u| !u.is_empty()) {
                Some(url) => rounded_image(url, px(12.), theme::night(), None).into_any_element(),
                None => div()
                    .size_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        icon("book-open")
                            .size(px(40.))
                            .text_color(theme::text_muted()),
                    )
                    .into_any_element(),
            });

        let detail_row = |label: &'static str, value: AnyElement| -> AnyElement {
            div()
                .flex()
                .flex_col()
                .gap(px(4.))
                .child(
                    div()
                        .text_size(px(11.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme::text_muted())
                        .child(label),
                )
                .child(value)
                .into_any_element()
        };

        let mut rows: Vec<AnyElement> = Vec::new();

        if !manga.authors.is_empty() {
            rows.push(detail_row(
                if manga.authors.len() == 1 {
                    "AUTHOR"
                } else {
                    "AUTHORS"
                },
                div()
                    .text_size(px(theme::SMALL))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme::text())
                    .child(manga.authors.join(", "))
                    .into_any_element(),
            ));
        }

        if !manga.tags.is_empty() {
            rows.push(detail_row(
                "TAGS",
                div()
                    .flex()
                    .flex_wrap()
                    .gap(px(5.))
                    .children(manga.tags.iter().map(|tag| {
                        div()
                            .flex_none()
                            .px(px(8.))
                            .py(px(3.))
                            .rounded_full()
                            .bg(if light {
                                theme::track()
                            } else {
                                theme::night()
                            })
                            .border_1()
                            .border_color(theme::line())
                            .text_size(px(11.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme::text_dim())
                            .child(tag.clone())
                    }))
                    .into_any_element(),
            ));
        }

        rows.push(detail_row(
            "TYPE",
            div()
                .text_size(px(theme::SMALL))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme::text())
                .child(manga_type_label(manga.original_language.as_deref()))
                .into_any_element(),
        ));

        if let Some(status) = manga
            .status
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            rows.push(detail_row(
                "STATUS",
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .text_size(px(theme::SMALL))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme::text())
                    .children(render_status_indicator(Some(status)))
                    .child(capitalize_word(status))
                    .into_any_element(),
            ));
        }

        if let Some(year) = manga.year {
            rows.push(detail_row(
                "RELEASED",
                div()
                    .text_size(px(theme::SMALL))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme::text())
                    .child(year.to_string())
                    .into_any_element(),
            ));
        }

        if !manga.content_rating.trim().is_empty() {
            rows.push(detail_row(
                "CONTENT RATING",
                div()
                    .text_size(px(theme::SMALL))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme::text())
                    .child(capitalize_word(&manga.content_rating))
                    .into_any_element(),
            ));
        }

        let details_card = div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(12.))
            .p(px(14.))
            .rounded(px(10.))
            .bg(if light {
                theme::control()
            } else {
                theme::raised()
            })
            .border_1()
            .border_color(if light {
                theme::control_border()
            } else {
                theme::line()
            })
            .when(light, |d| d.shadow(theme::shadow_sm()))
            .children(rows);

        let mut col = div().flex().flex_col().gap(px(16.));
        if narrow {
            col = col.w_full();
        } else {
            col = col.flex_none().w(px(LEFT_COL_W));
        }
        col.child(cover).child(details_card).into_any_element()
    }

    fn render_primary_buttons(&self, cx: &mut Context<Self>) -> AnyElement {
        let first_id = self.first_readable_id();
        let mut bar = div().flex().flex_wrap().items_center().gap(px(10.));

        if let Some(progress) = &self.progress {
            let label: SharedString = match progress
                .chapter
                .as_deref()
                .map(str::trim)
                .filter(|c| !c.is_empty())
            {
                Some(ch) => format!("Continue Ch. {ch}").into(),
                None => "Continue".into(),
            };
            let continue_id = progress.chapter_id.clone();
            bar = bar.child(
                button("manga-continue-btn", label)
                    .kind(ButtonKind::Primary)
                    .on_click(cx.listener(move |page, _, _, cx| {
                        page.open_reader(continue_id.clone(), cx);
                    })),
            );

            let mut start_btn = button("manga-start-btn", "Read from start")
                .kind(ButtonKind::Secondary)
                .disabled(first_id.is_none());
            if let Some(ch_id) = first_id {
                start_btn = start_btn.on_click(cx.listener(move |page, _, _, cx| {
                    page.open_reader(ch_id.clone(), cx);
                }));
            }
            bar = bar.child(start_btn);
        } else {
            let mut start_btn = button("manga-start-btn", "Read from start")
                .kind(ButtonKind::Primary)
                .disabled(first_id.is_none());
            if let Some(ch_id) = first_id {
                start_btn = start_btn.on_click(cx.listener(move |page, _, _, cx| {
                    page.open_reader(ch_id.clone(), cx);
                }));
            }
            bar = bar.child(start_btn);
        }

        bar.into_any_element()
    }

    fn render_right_column(
        &self,
        manga: &Manga,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let alt_titles = dedupe_alt_titles(&manga.title, &manga.alt_titles);
        let description = manga
            .description
            .as_deref()
            .map(strip_md_links)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        let alt_section: Option<AnyElement> = (!alt_titles.is_empty()).then(|| {
            let open = self.alt_names_open;
            let count = alt_titles.len();
            div()
                .flex()
                .flex_col()
                .items_start()
                .gap(px(6.))
                .child(
                    div()
                        .id("manga-alt-names-toggle")
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .px(px(8.))
                        .py(px(4.))
                        .ml(px(-8.))
                        .rounded(px(6.))
                        .cursor_pointer()
                        .text_size(px(theme::SMALL))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme::text_dim())
                        .hover(|s| s.bg(theme::ghost_hover()).text_color(theme::text()))
                        .on_click(cx.listener(|page, _, _, cx| {
                            page.alt_names_open = !page.alt_names_open;
                            cx.notify();
                        }))
                        .child(
                            icon(if open { "chevron-up" } else { "chevron-down" })
                                .size(px(14.))
                                .text_color(theme::text_muted()),
                        )
                        .child(format!("Associated names ({count})")),
                )
                .when(open, |d| {
                    d.child(
                        div()
                            .w_full()
                            .flex()
                            .flex_col()
                            .gap(px(3.))
                            .pl(px(12.))
                            .border_l_2()
                            .border_color(theme::line())
                            .children(alt_titles.into_iter().map(|alt| {
                                div()
                                    .text_size(px(theme::SMALL))
                                    .text_color(theme::text_dim())
                                    .child(alt)
                            })),
                    )
                })
                .into_any_element()
        });

        let desc_section: Option<AnyElement> = description.map(|desc| {
            let long = is_long_description(&desc);
            let expanded = self.desc_expanded;
            div()
                .flex()
                .flex_col()
                .items_start()
                .gap(px(6.))
                .child(
                    div()
                        .w_full()
                        .text_size(px(theme::SMALL))
                        .line_height(relative(1.55))
                        .text_color(theme::text_dim())
                        .when(long && !expanded, |d| d.line_clamp(4))
                        .child(desc),
                )
                .when(long, |d| {
                    d.child(
                        div()
                            .id("manga-desc-toggle")
                            .px(px(6.))
                            .py(px(2.))
                            .ml(px(-6.))
                            .rounded(px(5.))
                            .cursor_pointer()
                            .text_size(px(12.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme::accent())
                            .hover(|s| s.bg(theme::ghost_hover()))
                            .on_click(cx.listener(|page, _, _, cx| {
                                page.desc_expanded = !page.desc_expanded;
                                cx.notify();
                            }))
                            .child(if expanded { "Show less" } else { "Show more" }),
                    )
                })
                .into_any_element()
        });

        div()
            .flex_1()
            .min_w_0()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(16.))
            .child(
                div()
                    .font_family(theme::DISPLAY_FONT)
                    .text_size(px(32.))
                    .line_height(px(38.))
                    .font_weight(FontWeight::BOLD)
                    .text_color(theme::text())
                    .child(manga.title.clone()),
            )
            .children(alt_section)
            .children(desc_section)
            .child(div().pt(px(2.)).child(self.render_primary_buttons(cx)))
            .child(div().pt(px(12.)).child(self.render_chapters(window, cx)))
            .into_any_element()
    }

    fn render_language_dropdown(&self, cx: &mut Context<Self>) -> AnyElement {
        let current = self.language.clone();
        let this = cx.entity().downgrade();
        let mut dd = dropdown("manga-language", "Language")
            .summary(Some(language_label(&current)))
            .open(self.lang_menu_open)
            .menu_width(210.)
            .focus_handle(self.lang_focus.clone())
            .on_open(cx.listener(|page, _, window, cx| {
                page.lang_menu_open = true;
                window.focus(&page.lang_focus);
                cx.notify();
            }))
            .on_close(move |_, cx| {
                this.update(cx, |page, cx| {
                    page.lang_menu_open = false;
                    cx.notify();
                })
                .ok();
            });
        for &(code, name) in LANGUAGES {
            let selected = code == current;
            let code_owned = code.to_string();
            dd = dd.single(
                format!("{name} ({code})"),
                selected,
                cx.listener(move |page, _, _, cx| {
                    page.set_language(code_owned.clone(), cx);
                }),
            );
        }
        dd.into_any_element()
    }

    fn render_sort_toggle(&self, cx: &mut Context<Self>) -> AnyElement {
        let newest = self.sort_newest_first;
        let light = theme::is_light();
        let pill = |id: &'static str, label: &'static str, selected: bool, target: bool| {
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
                    if page.sort_newest_first != target {
                        page.sort_newest_first = target;
                        cx.notify();
                    }
                }))
            }
        };

        div()
            .flex()
            .flex_none()
            .items_center()
            .h(px(32.))
            .p(px(3.))
            .gap(px(2.))
            .rounded(px(8.))
            .bg(theme::track())
            .child(pill("sort-newest", "Newest", newest, true))
            .child(pill("sort-oldest", "Oldest", !newest, false))
            .into_any_element()
    }

    fn render_chapters(&self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let count_text = match &self.chapters {
            LoadState::Ready(list) => Some(format!(
                "{} {}",
                list.len(),
                if list.len() == 1 {
                    "chapter"
                } else {
                    "chapters"
                }
            )),
            _ => None,
        };
        let header = div()
            .flex()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap(px(12.))
            .pb(px(10.))
            .border_b_1()
            .border_color(theme::line())
            .child(
                div()
                    .flex()
                    .items_baseline()
                    .gap(px(10.))
                    .child(
                        div()
                            .font_family(theme::DISPLAY_FONT)
                            .text_size(px(theme::SECTION))
                            .font_weight(FontWeight::BOLD)
                            .text_color(theme::text())
                            .child("Chapters"),
                    )
                    .children(count_text.map(|c| {
                        div()
                            .text_size(px(theme::SMALL))
                            .text_color(theme::text_muted())
                            .child(c)
                    })),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(8.))
                    .child(self.render_sort_toggle(cx))
                    .child(self.render_language_dropdown(cx)),
            );

        let now_unix = db::now();
        let body: AnyElement = match &self.chapters {
            LoadState::Loading => div()
                .flex()
                .flex_col()
                .gap(px(8.))
                .children((0..6).map(|_| {
                    div()
                        .w_full()
                        .h(px(CHAPTER_ROW_H))
                        .rounded(px(10.))
                        .overflow_hidden()
                        .child(shimmer())
                }))
                .into_any_element(),
            LoadState::Failed(err) => div()
                .flex()
                .flex_col()
                .items_start()
                .gap(px(10.))
                .py(px(12.))
                .child(
                    div()
                        .text_size(px(theme::BODY))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme::danger())
                        .child("Couldn't reach MangaDex"),
                )
                .child(
                    div()
                        .text_size(px(theme::SMALL))
                        .text_color(theme::text_dim())
                        .child(err.clone()),
                )
                .child(
                    button("chapters-retry", "Try again")
                        .kind(ButtonKind::Secondary)
                        .compact()
                        .on_click(cx.listener(|page, _, _, cx| page.load_chapters(cx))),
                )
                .into_any_element(),
            LoadState::Ready(chapters) if chapters.is_empty() => div()
                .py(px(24.))
                .text_size(px(theme::SMALL))
                .text_color(theme::text_dim())
                .child(format!(
                    "No readable chapters available in {}.",
                    language_label(&self.language)
                ))
                .into_any_element(),
            LoadState::Ready(chapters) => {
                let total = chapters.len();
                let truncated = !self.show_all_chapters && total > INITIAL_CHAPTERS_SHOWN;
                let shown_count = if truncated {
                    INITIAL_CHAPTERS_SHOWN
                } else {
                    total
                };

                let ordered_idx = |pos: usize| -> usize {
                    if self.sort_newest_first {
                        total - 1 - pos
                    } else {
                        pos
                    }
                };

                let (vis_start, vis_end) = if shown_count <= 40 {
                    (0, shown_count)
                } else {
                    let mut vh = f32::from(self.scroll.bounds().size.height);
                    if vh <= 1.0 {
                        vh = f32::from(window.viewport_size().height).max(720.0);
                    }
                    let scroll_y = (-f32::from(self.scroll.offset().y)).max(0.0);
                    let top = (scroll_y - CHAPTER_LIST_MAX_TOP).max(0.0);
                    let bottom = (scroll_y + vh - CHAPTER_LIST_MIN_TOP).max(0.0);
                    let first = ((top / CHAPTER_ROW_STRIDE).floor() as usize)
                        .saturating_sub(3)
                        .min(shown_count);
                    let last = ((bottom / CHAPTER_ROW_STRIDE).ceil() as usize + 3).min(shown_count);
                    (first, last.max(first))
                };

                let top_h = vis_start as f32 * CHAPTER_ROW_STRIDE;
                let bottom_h = (shown_count - vis_end) as f32 * CHAPTER_ROW_STRIDE;
                let mut list = div().flex().flex_col();
                if top_h > 0.0 {
                    list = list.child(div().h(px(top_h)));
                }
                list = list.children((vis_start..vis_end).filter_map(|pos| {
                    let ch = &chapters[ordered_idx(pos)];
                    if !ch.readable() {
                        return None;
                    }
                    Some(self.render_chapter_row(pos, ch, now_unix, cx))
                }));
                if bottom_h > 0.0 {
                    list = list.child(div().h(px(bottom_h)));
                }
                if truncated {
                    list = list.child(
                        div().flex().justify_center().pt(px(8.)).child(
                            button(
                                "manga-show-all-chapters",
                                format!("Show all chapters ({total})"),
                            )
                            .kind(ButtonKind::Secondary)
                            .on_click(cx.listener(|page, _, _, cx| {
                                page.show_all_chapters = true;
                                cx.notify();
                            })),
                        ),
                    );
                }
                list.into_any_element()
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

    fn render_chapter_row(
        &self,
        index: usize,
        ch: &Chapter,
        now_unix: i64,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let light = theme::is_light();
        let is_progress = self
            .progress
            .as_ref()
            .is_some_and(|p| p.chapter_id == ch.id);
        let is_new =
            is_recent_chapter(ch.published_at.as_deref(), now_unix, NEW_SERIES_WINDOW_SECS);
        let label = format_chapter_label(ch.volume.as_deref(), ch.chapter.as_deref());
        let title_suffix = ch
            .title
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(|t| format!("— {t}"));
        let rel_time = format_relative_time(ch.published_at.as_deref(), now_unix);

        let mut meta_parts: Vec<String> = Vec::new();
        if let Some(group) = ch.group.as_deref().map(str::trim).filter(|g| !g.is_empty()) {
            meta_parts.push(group.to_string());
        }
        meta_parts.push(format!("{} pages", ch.pages));
        let meta = meta_parts.join(" · ");

        let chapter_id = ch.id.clone();

        let row = div()
            .id(("manga-chapter", index))
            .h(px(CHAPTER_ROW_H))
            .mb(px(CHAPTER_ROW_GAP))
            .px(px(14.))
            .rounded(px(10.))
            .border_1()
            .border_color(if is_progress {
                theme::accent_alpha(0.45)
            } else if light {
                theme::control_border().into()
            } else {
                theme::line().into()
            })
            .bg(if is_progress {
                theme::accent_alpha(0.09)
            } else if light {
                theme::control().into()
            } else {
                theme::raised().into()
            })
            .flex()
            .items_center()
            .justify_between()
            .gap(px(16.))
            .cursor_pointer()
            .hover(|s| s.bg(theme::control_hover()).border_color(theme::accent()))
            .on_click(cx.listener(move |page, _, _, cx| {
                page.open_reader(chapter_id.clone(), cx);
            }));

        let left = div()
            .flex_1()
            .min_w_0()
            .flex()
            .flex_col()
            .justify_center()
            .gap(px(3.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .min_w_0()
                    .child(
                        div()
                            .flex_none()
                            .text_size(px(theme::BODY))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme::text())
                            .child(label),
                    )
                    .children(title_suffix.map(|t| {
                        div()
                            .min_w_0()
                            .truncate()
                            .text_size(px(theme::SMALL))
                            .text_color(theme::text_dim())
                            .child(t)
                    }))
                    .when(is_new, |d| d.child(render_new_badge()))
                    .when(is_progress, |d| {
                        d.child(
                            div()
                                .flex_none()
                                .flex()
                                .items_center()
                                .gap(px(4.))
                                .px(px(7.))
                                .py(px(1.5))
                                .rounded_full()
                                .bg(theme::accent_alpha(0.18))
                                .border_1()
                                .border_color(theme::accent())
                                .text_size(px(10.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme::text())
                                .child(icon("bookmark").size(px(10.)).text_color(theme::accent()))
                                .child("Last read"),
                        )
                    }),
            )
            .child(
                div()
                    .truncate()
                    .text_size(px(12.))
                    .text_color(theme::text_muted())
                    .child(meta),
            );

        let right = rel_time.map(|t| {
            div()
                .flex_none()
                .text_size(px(12.))
                .text_color(theme::text_muted())
                .whitespace_nowrap()
                .child(t)
        });

        row.child(left).children(right).into_any_element()
    }

    fn render_loading_skeleton(&self, narrow: bool) -> AnyElement {
        let skel = |w: f32, h: f32, r: f32| {
            div()
                .flex_none()
                .w(px(w))
                .h(px(h))
                .rounded(px(r))
                .overflow_hidden()
                .child(shimmer())
        };
        let left = div()
            .flex()
            .flex_col()
            .gap(px(14.))
            .when(!narrow, |d| d.flex_none().w(px(LEFT_COL_W)))
            .when(narrow, |d| d.w_full())
            .child(skel(COVER_W, COVER_H, 12.))
            .child(skel(LEFT_COL_W, 180., 10.));
        let right = div()
            .flex_1()
            .min_w_0()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(14.))
            .child(skel(360., 36., 8.))
            .child(skel(200., 18., 6.))
            .child(
                div()
                    .w_full()
                    .max_w(px(640.))
                    .h(px(84.))
                    .rounded(px(8.))
                    .overflow_hidden()
                    .child(shimmer()),
            )
            .child(skel(160., 44., 8.));

        let mut layout = div().flex().items_start().gap(px(32.));
        if narrow {
            layout = layout.flex_col();
        }
        layout.child(left).child(right).into_any_element()
    }
}

impl Render for MangaTitlePage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut vw = f32::from(self.scroll.bounds().size.width);
        if vw <= 1.0 {
            vw = (f32::from(window.viewport_size().width) - theme::SIDEBAR_WIDTH).max(600.0);
        }
        let narrow = vw < NARROW_BREAKPOINT;

        let content: AnyElement = match &self.manga {
            LoadState::Loading => self.render_loading_skeleton(narrow),
            LoadState::Failed(err) => div()
                .flex()
                .flex_col()
                .items_start()
                .gap(px(12.))
                .child(
                    div()
                        .text_size(px(theme::SECTION))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme::danger())
                        .child("Couldn't reach MangaDex"),
                )
                .child(
                    div()
                        .text_size(px(theme::SMALL))
                        .text_color(theme::text_dim())
                        .child(err.clone()),
                )
                .child(
                    button("manga-title-retry", "Try again")
                        .kind(ButtonKind::Secondary)
                        .compact()
                        .on_click(cx.listener(|page, _, _, cx| {
                            page.load_title(cx);
                            page.load_chapters(cx);
                        })),
                )
                .into_any_element(),
            LoadState::Ready(manga) => {
                let mut layout = div().flex().items_start().gap(px(32.)).w_full();
                if narrow {
                    layout = layout.flex_col().gap(px(24.));
                }
                layout
                    .child(self.render_left_column(manga, narrow))
                    .child(self.render_right_column(manga, window, cx))
                    .into_any_element()
            }
        };

        div()
            .id("manga-title-page")
            .size_full()
            .overflow_y_scroll()
            .axis_locked()
            .track_scroll(&self.scroll)
            .child(self.render_back_bar(cx))
            .child(div().px(theme::gutter()).pb(px(72.)).child(content))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_md_links_replaces_links_with_labels() {
        assert_eq!(strip_md_links("see [here](https://x)"), "see here");
        assert_eq!(
            strip_md_links("Read [Official](https://example.com) and [Wiki](https://w.org/a(b))."),
            "Read Official and Wiki."
        );
        assert_eq!(
            strip_md_links("plain text [not a link] and [unclosed(url"),
            "plain text [not a link] and [unclosed(url"
        );
        assert_eq!(strip_md_links("no links at all"), "no links at all");
    }

    #[test]
    fn chapter_heading_and_label_formatting() {
        assert_eq!(
            format_chapter_heading(Some("12"), Some("The Journey")),
            "Ch. 12 — The Journey"
        );
        assert_eq!(format_chapter_heading(Some("12"), None), "Ch. 12");
        assert_eq!(format_chapter_heading(Some("12"), Some("  ")), "Ch. 12");
        assert_eq!(
            format_chapter_heading(None, Some("Special")),
            "Oneshot — Special"
        );
        assert_eq!(format_chapter_heading(None, None), "Oneshot");

        assert_eq!(format_chapter_label(Some("3"), Some("12")), "Vol. 3 Ch. 12");
        assert_eq!(format_chapter_label(None, Some("1200")), "Ch. 1200");
        assert_eq!(format_chapter_label(Some(" "), Some("12.5")), "Ch. 12.5");
        assert_eq!(format_chapter_label(Some("2"), None), "Vol. 2");
        assert_eq!(format_chapter_label(None, None), "Oneshot");
    }

    #[test]
    fn manga_type_maps_original_language() {
        assert_eq!(manga_type_label(Some("ja")), "Manga");
        assert_eq!(manga_type_label(Some("JA")), "Manga");
        assert_eq!(manga_type_label(Some("ko")), "Manhwa");
        assert_eq!(manga_type_label(Some("zh")), "Manhua");
        assert_eq!(manga_type_label(Some("zh-hk")), "Manhua");
        assert_eq!(manga_type_label(Some("en")), "Comic");
        assert_eq!(manga_type_label(Some("fr")), "Comic");
        assert_eq!(manga_type_label(None), "Comic");
    }

    #[test]
    fn relative_time_formats_intervals() {
        // 2026-11-30T12:00:00Z
        let now = mangadex::parse_iso8601("2026-11-30T12:00:00+00:00").unwrap();
        assert_eq!(
            format_relative_time(Some("2026-11-30T11:59:30+00:00"), now).as_deref(),
            Some("just now")
        );
        assert_eq!(
            format_relative_time(Some("2026-11-30T11:45:00+00:00"), now).as_deref(),
            Some("15m ago")
        );
        assert_eq!(
            format_relative_time(Some("2026-11-30T09:00:00+00:00"), now).as_deref(),
            Some("3h ago")
        );
        assert_eq!(
            format_relative_time(Some("2026-11-28T12:00:00+00:00"), now).as_deref(),
            Some("2d ago")
        );
        assert_eq!(
            format_relative_time(Some("2026-09-15T12:00:00+00:00"), now).as_deref(),
            Some("2mo ago")
        );
        assert_eq!(
            format_relative_time(Some("2024-11-30T12:00:00+00:00"), now).as_deref(),
            Some("2y ago")
        );
        assert_eq!(format_relative_time(None, now), None);
        assert_eq!(format_relative_time(Some("not-a-date"), now), None);
    }

    #[test]
    fn new_badge_window_boundaries() {
        let now = mangadex::parse_iso8601("2026-11-30T12:00:00+00:00").unwrap();
        // Browse (< 24h)
        assert!(is_recent_chapter(
            Some("2026-11-29T12:00:01+00:00"),
            now,
            NEW_BROWSE_WINDOW_SECS
        ));
        assert!(!is_recent_chapter(
            Some("2026-11-29T12:00:00+00:00"),
            now,
            NEW_BROWSE_WINDOW_SECS
        ));
        // Series (< 7d)
        assert!(is_recent_chapter(
            Some("2026-11-23T12:00:01+00:00"),
            now,
            NEW_SERIES_WINDOW_SECS
        ));
        assert!(!is_recent_chapter(
            Some("2026-11-23T12:00:00+00:00"),
            now,
            NEW_SERIES_WINDOW_SECS
        ));
        assert!(!is_recent_chapter(None, now, NEW_BROWSE_WINDOW_SECS));
    }

    #[test]
    fn filters_unreadable_chapters_and_picks_first_readable() {
        let external = Chapter {
            id: "ext".into(),
            chapter: Some("1".into()),
            pages: 20,
            external_url: Some("https://publisher.example/1".into()),
            ..Default::default()
        };
        let empty = Chapter {
            id: "empty".into(),
            chapter: Some("2".into()),
            pages: 0,
            ..Default::default()
        };
        let ok1 = Chapter {
            id: "ok1".into(),
            chapter: Some("3".into()),
            pages: 18,
            ..Default::default()
        };
        let ok2 = Chapter {
            id: "ok2".into(),
            chapter: Some("4".into()),
            pages: 22,
            ..Default::default()
        };

        let filtered = filter_readable_chapters(vec![external, empty, ok1.clone(), ok2.clone()]);
        assert_eq!(filtered, vec![ok1, ok2]);
        assert_eq!(first_readable_chapter_id(&filtered).as_deref(), Some("ok1"));
        assert_eq!(first_readable_chapter_id(&[]), None);
    }

    #[test]
    fn dedupe_alt_titles_drops_main_and_duplicates() {
        let alts = vec![
            "Frieren".into(),
            "葬送のフリーレン".into(),
            "frieren".into(),
            "  葬送のフリーレン  ".into(),
            "".into(),
            "Sousou no Frieren".into(),
        ];
        assert_eq!(
            dedupe_alt_titles("Frieren", &alts),
            vec!["葬送のフリーレン", "Sousou no Frieren"]
        );
    }
}
