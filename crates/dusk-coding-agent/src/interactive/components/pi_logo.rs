//! Dusk's horizon mark, drawn in half blocks. The internal `pi_logo` names keep the
//! existing layout and animation hooks.

use pi_tui::colors::{Color, background_ansi, foreground_ansi, rgb_color};
use pi_tui::is_apple_terminal_session;

use crate::resources::brand::app_title;
use crate::theme::{ThemeColor, theme};

const RESET: &str = "\x1b[0m";

/// The sunset, horizon, and last light.
pub const PI_LOGO_COLORS: [[f64; 3]; 3] = [[190.0, 158.0, 215.0], [101.0, 84.0, 137.0], [236.0, 186.0, 177.0]];

/// Width of the logo in cells.
pub const PI_LOGO_WIDTH: usize = 4;
/// Height of the logo in lines.
pub const PI_LOGO_HEIGHT: usize = 2;

/// The full-block version of the same 4×4 pixel mark.
const PI_PIXELS: [&str; 4] = [".ss.", "spps", "hhhh", ".hh."];

fn brand(index: usize) -> Color {
    let [r, g, b] = PI_LOGO_COLORS[index];
    rgb_color(r, g, b).unwrap_or(Color::Indexed(7))
}

fn sunset() -> Color {
    brand(0)
}

fn horizon() -> Color {
    brand(1)
}

fn last_light() -> Color {
    brand(2)
}

/// The two logo lines; the top one is padded to the width of the bottom one.
pub fn pi_logo_lines() -> [String; PI_LOGO_HEIGHT] {
    let mode = theme().get_color_mode();
    let fg = |color: Color| foreground_ansi(&color, mode);
    let sunset = fg(sunset());
    let horizon = fg(horizon());
    let light = background_ansi(&last_light(), mode);
    let top = format!("{sunset}▄{light}▀▀{RESET}{sunset}▄{RESET}");
    let bottom = format!("{horizon}▀██▀{RESET}");
    [top, bottom]
}

/// The glyph in full blocks, two columns per pixel, for first-time setup. Full blocks also line
/// up in Apple Terminal.
pub fn pi_logo_large_lines() -> [String; 4] {
    let mode = theme().get_color_mode();
    PI_PIXELS.map(|row| {
        let cells: Vec<String> = row
            .bytes()
            .map(|pixel| match pixel {
                b's' => format!("{}██{RESET}", foreground_ansi(&sunset(), mode)),
                b'h' => format!("{}██{RESET}", foreground_ansi(&horizon(), mode)),
                b'p' => format!("{}██{RESET}", foreground_ansi(&last_light(), mode)),
                _ => "  ".to_string(),
            })
            .collect();
        cells.concat().trim_end().to_string()
    })
}

/// Apple Terminal draws gaps between rows, so it gets the text wordmark instead.
pub fn supports_pi_logo() -> bool {
    !is_apple_terminal_session()
}

/// Text wordmark in the current theme.
pub fn pi_wordmark() -> String {
    let theme = theme();
    theme.fg(ThemeColor::Accent, &theme.bold(app_title()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::interactive_components::test_support::plain;
    use crate::theme::tests::global_state;

    #[test]
    fn draws_the_dusk_horizon_and_wordmark() {
        let _theme = global_state();
        assert_eq!(plain(&pi_logo_lines()), ["▄▀▀▄", "▀██▀"]);
        assert_eq!(plain(&pi_logo_large_lines()), ["  ████", "████████", "████████", "  ████"]);
        assert_eq!(plain(&[pi_wordmark()]), [app_title()]);
    }
}
