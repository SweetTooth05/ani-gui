//! Manga title detail page: cover, metadata, description, language selector,
//! and virtualised chapter list.

use std::ffi::OsStr;

use gpui::{
    AnyElement, Context, FocusHandle, FontWeight, IntoElement, ScrollHandle, SharedString, Task,
    WeakEntity, Window, div, prelude::*, px,
};

use crate::app::{AppState, Root, Route};
use crate::db::lock;
use crate::manga;
use crate::mangadex::{self, Chapter, Manga};
use crate::model::MangaProgress;
use crate::ui::components::button::{ButtonKind, button};
use crate::ui::components::dropdown::dropdown;
use crate::ui::components::icon::icon;
use crate::ui::components::image::{rounded_image, shimmer};
use crate::ui::components::toast;
use crate::ui::theme;

const COVER_W: f32 = 200.;
const COVER_H: f32 = 300.;
const CHAPTER_ROW_H: f32 = 62.;
const CHAPTER_ROW_GAP: f32 = 4.;
const CHAPTER_ROW_STRIDE: f32 = CHAPTER_ROW_H + CHAPTER_ROW_GAP;
/// Conservative bounds on where the chapter list starts below the header.
const CHAPTER_LIST_MIN_TOP: f32 = 320.;
const CHAPTER_LIST_MAX_TOP: f32 = 900.;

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

pub(crate) fn format_date(iso: Option<&str>) -> Option<String> {
    let iso = iso?.trim();
    if iso.len() >= 10 && iso.is_char_boundary(10) {
        Some(iso[..10].to_string())
    } else if !iso.is_empty() {
        Some(iso.to_string())
    } else {
        None
    }
}

pub(crate) fn is_safe_external_url(url: &str) -> bool {
    url.starts_with("https://")
}

fn format_status_year(status: Option<&str>, year: Option<u16>) -> String {
    let status = status.map(str::trim).filter(|s| !s.is_empty()).map(|s| {
        let mut chars = s.chars();
        match chars.next() {
            Some(first) => {
                let mut out = first.to_uppercase().to_string();
                out.push_str(chars.as_str());
                out
            }
            None => String::new(),
        }
    });
    match (status, year) {
        (Some(s), Some(y)) => format!("{s} · {y}"),
        (Some(s), None) => s,
        (None, Some(y)) => y.to_string(),
        (None, None) => String::new(),
    }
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
    chapters: LoadState<Vec<Chapter>>,
    progress: Option<MangaProgress>,
    language: String,
    lang_menu_open: bool,
    lang_focus: FocusHandle,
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
                    Ok(list) => LoadState::Ready(list),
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

    fn open_external(&self, url: &str, cx: &mut Context<Self>) {
        if !is_safe_external_url(url) {
            return;
        }
        if let Err(err) = crate::opener::open(OsStr::new(url)) {
            toast::Toast::error(format!("Couldn't open browser: {err}")).show(cx);
        }
    }

    fn back(&self, cx: &mut Context<Self>) {
        self.root.update(cx, |root, cx| root.back(cx)).ok();
    }

    fn primary_action(&self) -> (SharedString, Option<String>) {
        if let Some(progress) = &self.progress {
            let label = match progress
                .chapter
                .as_deref()
                .map(str::trim)
                .filter(|c| !c.is_empty())
            {
                Some(ch) => format!("Continue ch. {ch}"),
                None => "Continue".into(),
            };
            return (label.into(), Some(progress.chapter_id.clone()));
        }
        let first = match &self.chapters {
            LoadState::Ready(list) => list.iter().find(|c| c.readable()).map(|c| c.id.clone()),
            _ => None,
        };
        ("Read".into(), first)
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

    fn render_header(&self, cx: &mut Context<Self>) -> AnyElement {
        let skeleton = |w: f32, h: f32, r: f32| {
            div()
                .flex_none()
                .w(px(w))
                .h(px(h))
                .rounded(px(r))
                .overflow_hidden()
                .child(shimmer())
        };
        match &self.manga {
            LoadState::Loading => div()
                .flex()
                .gap(px(28.))
                .px(theme::gutter())
                .pb(px(28.))
                .child(skeleton(COVER_W, COVER_H, 12.))
                .child(
                    div()
                        .flex_1()
                        .flex()
                        .flex_col()
                        .gap(px(14.))
                        .pt(px(8.))
                        .child(skeleton(340., 34., 8.))
                        .child(skeleton(200., 16., 6.))
                        .child(skeleton(520., 72., 8.)),
                )
                .into_any_element(),
            LoadState::Failed(err) => div()
                .flex()
                .flex_col()
                .items_start()
                .gap(px(12.))
                .px(theme::gutter())
                .pb(px(28.))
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
                let cover = div()
                    .flex_none()
                    .w(px(COVER_W))
                    .h(px(COVER_H))
                    .rounded(px(12.))
                    .bg(theme::raised())
                    .child(match manga.cover_url.as_deref().filter(|u| !u.is_empty()) {
                        Some(url) => {
                            rounded_image(url, px(12.), theme::night(), None).into_any_element()
                        }
                        None => div()
                            .size_full()
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(
                                icon("book-open")
                                    .size(px(36.))
                                    .text_color(theme::text_muted()),
                            )
                            .into_any_element(),
                    });

                let authors = if manga.authors.is_empty() {
                    None
                } else {
                    Some(manga.authors.join(", "))
                };
                let status_year = format_status_year(manga.status.as_deref(), manga.year);
                let description = manga
                    .description
                    .as_deref()
                    .map(strip_md_links)
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty());
                let (primary_label, primary_chapter) = self.primary_action();

                let tags = if manga.tags.is_empty() {
                    None
                } else {
                    Some(
                        div()
                            .flex()
                            .flex_wrap()
                            .gap(px(6.))
                            .children(manga.tags.iter().map(|tag| {
                                div()
                                    .flex_none()
                                    .px(px(10.))
                                    .py(px(4.))
                                    .rounded(px(999.))
                                    .bg(theme::raised())
                                    .text_size(px(12.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme::text_dim())
                                    .child(tag.clone())
                            })),
                    )
                };

                let mut primary_btn = button("manga-read-primary", primary_label)
                    .kind(ButtonKind::Primary)
                    .disabled(primary_chapter.is_none());
                if let Some(chapter_id) = primary_chapter {
                    primary_btn = primary_btn.on_click(cx.listener(move |page, _, _, cx| {
                        page.open_reader(chapter_id.clone(), cx);
                    }));
                }

                div()
                    .flex()
                    .items_start()
                    .gap(px(28.))
                    .px(theme::gutter())
                    .pb(px(32.))
                    .child(cover)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(12.))
                            .child(
                                div()
                                    .font_family(theme::DISPLAY_FONT)
                                    .text_size(px(30.))
                                    .line_height(px(36.))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(theme::text())
                                    .child(manga.title.clone()),
                            )
                            .when(authors.is_some() || !status_year.is_empty(), |d| {
                                d.child(
                                    div()
                                        .flex()
                                        .flex_wrap()
                                        .items_center()
                                        .gap(px(10.))
                                        .text_size(px(theme::SMALL))
                                        .text_color(theme::text_dim())
                                        .children(authors.map(|a| {
                                            div()
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(theme::text())
                                                .child(a)
                                        }))
                                        .when(!status_year.is_empty(), |row| {
                                            row.child(div().child(status_year))
                                        }),
                                )
                            })
                            .children(tags)
                            .children(description.map(|desc| {
                                div()
                                    .max_w(px(760.))
                                    .text_size(px(theme::SMALL))
                                    .line_height(px(22.))
                                    .text_color(theme::text_dim())
                                    .child(desc)
                            }))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(12.))
                                    .pt(px(6.))
                                    .child(primary_btn),
                            ),
                    )
                    .into_any_element()
            }
        }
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

    fn render_chapters(&self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let count_text = match &self.chapters {
            LoadState::Ready(list) => Some(format!("{} chapters", list.len())),
            _ => None,
        };
        let header = div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(16.))
            .child(
                div()
                    .flex()
                    .items_baseline()
                    .gap(px(12.))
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
            .child(self.render_language_dropdown(cx));

        let body: AnyElement = match &self.chapters {
            LoadState::Loading => div()
                .flex()
                .flex_col()
                .gap(px(8.))
                .children((0..6).map(|_| {
                    div()
                        .w(px(640.))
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
                    "No chapters available in {}.",
                    language_label(&self.language)
                ))
                .into_any_element(),
            LoadState::Ready(chapters) => {
                let total = chapters.len();
                let (vis_start, vis_end) = if total <= 30 {
                    (0, total)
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
                        .min(total);
                    let last = ((bottom / CHAPTER_ROW_STRIDE).ceil() as usize + 3).min(total);
                    (first, last.max(first))
                };
                let top_h = vis_start as f32 * CHAPTER_ROW_STRIDE;
                let bottom_h = (total - vis_end) as f32 * CHAPTER_ROW_STRIDE;
                let mut list = div().flex().flex_col();
                if top_h > 0.0 {
                    list = list.child(div().h(px(top_h)));
                }
                list = list.children(
                    chapters[vis_start..vis_end]
                        .iter()
                        .enumerate()
                        .map(|(i, ch)| self.render_chapter_row(vis_start + i, ch, cx)),
                );
                if bottom_h > 0.0 {
                    list = list.child(div().h(px(bottom_h)));
                }
                list.into_any_element()
            }
        };

        div()
            .flex()
            .flex_col()
            .gap(px(16.))
            .px(theme::gutter())
            .pb(px(72.))
            .child(header)
            .child(body)
            .into_any_element()
    }

    fn render_chapter_row(&self, index: usize, ch: &Chapter, cx: &mut Context<Self>) -> AnyElement {
        let readable = ch.readable();
        let is_progress = self
            .progress
            .as_ref()
            .is_some_and(|p| p.chapter_id == ch.id);
        let heading = format_chapter_heading(ch.chapter.as_deref(), ch.title.as_deref());

        let mut meta_parts: Vec<String> = Vec::new();
        if let Some(group) = ch.group.as_deref().map(str::trim).filter(|g| !g.is_empty()) {
            meta_parts.push(group.to_string());
        }
        if let Some(date) = format_date(ch.published_at.as_deref()) {
            meta_parts.push(date);
        }
        if readable {
            meta_parts.push(format!("{} pages", ch.pages));
        }
        let meta = meta_parts.join(" · ");

        let safe_external = ch
            .external_url
            .as_deref()
            .filter(|u| is_safe_external_url(u))
            .map(str::to_string);

        let mut row = div()
            .id(("manga-chapter", index))
            .h(px(CHAPTER_ROW_H))
            .mb(px(CHAPTER_ROW_GAP))
            .px(px(14.))
            .rounded(px(10.))
            .flex()
            .items_center()
            .justify_between()
            .gap(px(16.))
            .when(is_progress, |d| d.bg(theme::raised()))
            .when(readable || safe_external.is_some(), |d| {
                d.cursor_pointer().hover(|s| s.bg(theme::raised_hover()))
            });

        if readable {
            let chapter_id = ch.id.clone();
            row = row.on_click(cx.listener(move |page, _, _, cx| {
                page.open_reader(chapter_id.clone(), cx);
            }));
        } else if let Some(url) = safe_external.clone() {
            row = row.on_click(cx.listener(move |page, _, _, cx| {
                page.open_external(&url, cx);
            }));
        }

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
                    .gap(px(10.))
                    .min_w_0()
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_size(px(theme::BODY))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(if readable {
                                theme::text()
                            } else {
                                theme::text_dim()
                            })
                            .child(heading),
                    )
                    .when(is_progress, |d| {
                        d.child(
                            div()
                                .flex_none()
                                .flex()
                                .items_center()
                                .gap(px(4.))
                                .px(px(8.))
                                .py(px(2.))
                                .rounded(px(999.))
                                .bg(theme::accent())
                                .text_size(px(11.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme::on_accent())
                                .child(icon("check").size(px(12.)).text_color(theme::on_accent()))
                                .child("Read"),
                        )
                    }),
            )
            .when(!meta.is_empty(), |d| {
                d.child(
                    div()
                        .truncate()
                        .text_size(px(12.))
                        .text_color(theme::text_muted())
                        .child(meta),
                )
            });

        let right: Option<AnyElement> = if !readable {
            Some(
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .text_size(px(12.))
                    .text_color(theme::text_muted())
                    .child("Opens on the publisher's site")
                    .when(safe_external.is_some(), |d| {
                        d.child(
                            icon("external-link")
                                .size(px(14.))
                                .text_color(theme::text_muted()),
                        )
                    })
                    .into_any_element(),
            )
        } else {
            None
        };

        row.child(left).children(right).into_any_element()
    }
}

impl Render for MangaTitlePage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .id("manga-title-page")
            .size_full()
            .overflow_y_scroll()
            .track_scroll(&self.scroll)
            .child(self.render_back_bar(cx))
            .child(self.render_header(cx))
            .child(self.render_chapters(window, cx))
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
    fn chapter_heading_and_date_formatting() {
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

        assert_eq!(
            format_date(Some("2024-03-15T12:34:56+00:00")).as_deref(),
            Some("2024-03-15")
        );
        assert_eq!(format_date(None), None);
    }

    #[test]
    fn external_url_requires_https() {
        assert!(is_safe_external_url("https://mangaplus.shueisha.co.jp/1"));
        assert!(!is_safe_external_url("http://example.com"));
        assert!(!is_safe_external_url("file:///etc/passwd"));
        assert!(!is_safe_external_url("javascript:alert(1)"));
    }
}
