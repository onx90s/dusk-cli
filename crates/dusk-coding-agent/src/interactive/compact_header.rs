//! A text-only startup title, independent of terminal graphics capabilities.

use pi_tui::Component;
use pi_tui::utils::truncate_to_width_with;

use crate::resources::brand::app_title;
use crate::theme::{ThemeColor, theme};

pub(super) struct CompactHeader;

fn title_line(width: usize) -> String {
    let theme = theme();
    truncate_to_width_with(&theme.fg(ThemeColor::Accent, &theme.bold(app_title())), width, "", false)
}

impl Component for CompactHeader {
    fn render(&mut self, width: usize) -> Vec<String> {
        if width == 0 {
            return Vec::new();
        }
        vec![title_line(width)]
    }

    fn invalidate(&mut self) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::interactive_components::test_support::plain;

    #[test]
    fn startup_header_is_one_text_line_without_art_or_effort() {
        let _theme = crate::theme::tests::global_state();
        let mut header = CompactHeader;
        assert_eq!(plain(&header.render(80)), [app_title()]);
        let narrow = plain(&header.render(2));
        assert!(narrow[0].chars().count() <= 2, "{narrow:?}");
        assert!(header.render(0).is_empty());
    }
}
