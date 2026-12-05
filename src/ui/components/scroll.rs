use gpui::Styled;

/// Locks a scroll container to the axes it actually scrolls.
///
/// Without this, gpui turns a sideways wheel delta into a vertical scroll on a
/// vertical-only container (and vice versa). A sideways swipe over a card
/// shelf then scrolls the page down as well as the shelf. Apply it to every
/// `overflow_*_scroll` container.
pub trait AxisLocked: Styled + Sized {
    fn axis_locked(mut self) -> Self {
        self.style().restrict_scroll_to_axis = Some(true);
        self
    }
}

impl<E: Styled> AxisLocked for E {}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{div, prelude::*};
    use std::path::Path;

    #[test]
    fn axis_locked_sets_the_restrict_flag() {
        let mut el = div().id("s").overflow_y_scroll().axis_locked();
        assert_eq!(el.style().restrict_scroll_to_axis, Some(true));
    }

    /// Every scroll container in the UI must be axis-locked, or a sideways
    /// swipe scrolls it vertically (issue #8).
    #[test]
    fn every_ui_scroll_container_is_axis_locked() {
        fn visit(dir: &Path, offenders: &mut Vec<String>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    visit(&path, offenders);
                } else if path.extension().is_some_and(|e| e == "rs") {
                    let src = std::fs::read_to_string(&path).unwrap();
                    let lines: Vec<&str> = src.lines().map(str::trim).collect();
                    for (i, line) in lines.iter().enumerate() {
                        let scrolls = line.starts_with(".overflow_y_scroll()")
                            || line.starts_with(".overflow_x_scroll()")
                            || line.starts_with(".overflow_scroll()");
                        if scrolls && lines.get(i + 1) != Some(&".axis_locked()") {
                            offenders.push(format!("{}:{}", path.display(), i + 1));
                        }
                    }
                }
            }
        }
        let mut offenders = Vec::new();
        visit(
            &Path::new(env!("CARGO_MANIFEST_DIR")).join("src/ui"),
            &mut offenders,
        );
        assert!(
            offenders.is_empty(),
            "follow these with .axis_locked(): {offenders:?}"
        );
    }
}
