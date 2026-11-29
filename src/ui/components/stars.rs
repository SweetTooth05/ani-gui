//! Reusable 1–10 star rating picker with hover preview and score label.

use gpui::{Context, EventEmitter, FontWeight, IntoElement, Window, div, prelude::*, px};

use crate::ui::components::icon::icon;
use crate::ui::theme;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StarEvent {
    Picked(u8),
}

pub struct StarPicker {
    current: Option<f32>,
    /// The star under the pointer, for the picker's preview.
    hovered: Option<u8>,
    /// A score being sent, shown straight away.
    saving: Option<u8>,
}

impl EventEmitter<StarEvent> for StarPicker {}

impl StarPicker {
    pub fn new(current: Option<f32>, _cx: &mut Context<Self>) -> Self {
        StarPicker {
            current,
            hovered: None,
            saving: None,
        }
    }

    pub fn set_current(&mut self, current: Option<f32>, cx: &mut Context<Self>) {
        if self.current != current {
            self.current = current;
            cx.notify();
        }
    }

    pub fn set_saving(&mut self, saving: Option<u8>, cx: &mut Context<Self>) {
        if self.saving != saving {
            self.saving = saving;
            cx.notify();
        }
    }
}

pub(crate) fn score_label(saving: Option<u8>, current: Option<f32>) -> String {
    match (saving, current) {
        (Some(s), _) => format!("{s}/10"),
        (None, Some(s)) if s.fract() == 0.0 => format!("{s:.0}/10"),
        (None, Some(s)) => format!("{s:.1}/10"),
        (None, None) => "Not rated".into(),
    }
}

impl Render for StarPicker {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let shown = self
            .hovered
            .or(self.saving)
            .or(self.current.map(|s| s.round().clamp(0.0, 10.0) as u8))
            .unwrap_or(0);
        let label = score_label(self.saving, self.current);
        div()
            .flex()
            .items_center()
            .gap(px(14.))
            .child(
                div()
                    .id("star-picker")
                    .flex()
                    .items_center()
                    .gap(px(2.))
                    .on_hover(cx.listener(|picker, hovered: &bool, _, cx| {
                        if !hovered {
                            picker.hovered = None;
                            cx.notify();
                        }
                    }))
                    .children((1..=10u8).map(|n| {
                        let lit = n <= shown;
                        div()
                            .id(("star-picker-star", n as usize))
                            .p(px(3.))
                            .rounded(px(6.))
                            .cursor_pointer()
                            .hover(|s| s.bg(theme::wash()))
                            .on_hover(cx.listener(move |picker, hovered: &bool, _, cx| {
                                if *hovered && picker.hovered != Some(n) {
                                    picker.hovered = Some(n);
                                    cx.notify();
                                }
                            }))
                            .on_click(cx.listener(move |_, _, _, cx| cx.emit(StarEvent::Picked(n))))
                            .child(icon("star").size(px(22.)).text_color(if lit {
                                theme::accent()
                            } else {
                                theme::text_muted()
                            }))
                    })),
            )
            .child(
                div()
                    .min_w(px(64.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(
                        if self.hovered.is_some() || self.saving.is_some() || self.current.is_some()
                        {
                            theme::text()
                        } else {
                            theme::text_muted()
                        },
                    )
                    .child(match self.hovered {
                        Some(n) => format!("{n}/10"),
                        None => label,
                    }),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn label_formats() {
        assert_eq!(score_label(Some(7), None), "7/10");
        assert_eq!(score_label(None, Some(8.0)), "8/10");
        assert_eq!(score_label(None, Some(8.5)), "8.5/10");
        assert_eq!(score_label(None, None), "Not rated");
    }
}
