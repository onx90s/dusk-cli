//! `/context` (pi-rust extension): minimalist transient context-usage view hosted in the selector
//! slot, dismissed cleanly with Esc.

use pi_tui::utils::truncate_to_width;
use pi_tui::{
    Component, MouseResponse, TuiMouseButton, TuiMouseEvent, TuiMouseEventResult, TuiMouseEventType, component,
    get_keybindings,
};

use super::mode::InteractiveMode;
use super::selector::{SelectorDone, SelectorSpec};
use super::util::format_tokens;
use crate::headless_commands::ContextReport;
use crate::theme::{Theme, ThemeColor, theme};

const MAX_BAR_CELLS: usize = 40;
const MIN_BAR_CELLS: usize = 16;
const LABEL_WIDTH: usize = 19;

fn usage_tone(percent: f64) -> ThemeColor {
    if percent >= 85.0 {
        ThemeColor::Error
    } else if percent >= 65.0 {
        ThemeColor::Warning
    } else {
        ThemeColor::Accent
    }
}

fn format_percent(tokens: u64, window: u64) -> String {
    format!("{:.1}%", tokens as f64 / window as f64 * 100.0)
}

/// Flat single-tone progress bar (no gradients or per-category rainbow colors).
fn flat_bar(in_use: u64, window: u64, cells: usize, theme: &Theme) -> String {
    if window == 0 || cells == 0 {
        return String::new();
    }
    let ratio = (in_use as f64 / window as f64).clamp(0.0, 1.0);
    let filled = if in_use > 0 { ((ratio * cells as f64).round() as usize).clamp(1, cells) } else { 0 };
    let tone = usage_tone(ratio * 100.0);
    format!("{}{}", theme.fg(tone, &"━".repeat(filled)), theme.fg(ThemeColor::Dim, &"─".repeat(cells - filled)),)
}

struct ContextView {
    report: ContextReport,
    done: SelectorDone,
    close_row: Option<usize>,
}

impl ContextView {
    fn render_lines(&mut self, width: usize) -> Vec<String> {
        let t = theme();
        let inner_width = width.saturating_sub(4).max(20);
        let window = self.report.window();
        let in_use = self.report.in_use();
        let mut lines = Vec::new();

        // Compact header: title · model · token summary.
        let model_name = self.report.model().unwrap_or("none selected");
        let summary = if window > 0 {
            format!("{} / {} ({})", format_tokens(in_use), format_tokens(window), format_percent(in_use, window))
        } else {
            format!("{} tokens", format_tokens(in_use))
        };
        lines.push(format!(
            "  {} {}  {}",
            t.bold("Context"),
            t.fg(ThemeColor::Muted, model_name),
            t.fg(ThemeColor::Text, &summary),
        ));

        if window > 0 {
            let pct = in_use as f64 / window as f64 * 100.0;
            let bar_cells = inner_width.saturating_sub(10).clamp(MIN_BAR_CELLS, MAX_BAR_CELLS);
            let bar = flat_bar(in_use, window, bar_cells, &t);
            let pct_label = t.fg(usage_tone(pct), &format!("{pct:>5.1}%"));
            lines.push(format!("  {bar}  {pct_label}"));
        }

        lines.push(String::new());

        for (_, name, tokens) in self.report.breakdown().parts() {
            let label = format!("{name:<LABEL_WIDTH$}");
            let label = if tokens == 0 { t.fg(ThemeColor::Dim, &label) } else { t.fg(ThemeColor::Text, &label) };
            let count = format!("{:>7}", format_tokens(tokens));
            let count = if tokens == 0 { t.fg(ThemeColor::Dim, &count) } else { t.fg(ThemeColor::Text, &count) };
            let share = if window > 0 {
                let text = format!(" {:>6}", format_percent(tokens, window));
                if tokens == 0 { t.fg(ThemeColor::Dim, &text) } else { t.fg(ThemeColor::Muted, &text) }
            } else {
                String::new()
            };
            lines.push(format!("  {label} {count}{share}"));
        }

        if window > 0 {
            let free = window.saturating_sub(in_use);
            let label = t.fg(ThemeColor::Muted, &format!("{:<LABEL_WIDTH$}", "Free space"));
            let count = t.fg(ThemeColor::Muted, &format!("{:>7}", format_tokens(free)));
            let share = t.fg(ThemeColor::Dim, &format!(" {:>6}", format_percent(free, window)));
            lines.push(format!("  {label} {count}{share}"));
        }

        lines.push(String::new());
        let compact = match self.report.compact_at() {
            Some(at) if window > 0 => format!("at {} ({})", format_tokens(at), format_percent(at, window)),
            Some(at) => format!("at {}", format_tokens(at)),
            None => "off".into(),
        };
        self.close_row = Some(lines.len());
        let footer = format!("{} · Auto-compact: {compact} · Esc / q Close", self.report.source_label());
        lines.push(format!("  {}", t.fg(ThemeColor::Dim, &footer)));

        lines.into_iter().map(|line| truncate_to_width(&line, width)).collect()
    }
}

impl Component for ContextView {
    fn render(&mut self, width: usize) -> Vec<String> {
        self.render_lines(width)
    }

    fn handle_input(&mut self, input: &str) {
        let keys = get_keybindings();
        if keys.matches(input, "tui.select.cancel") || input == "q" || input == "Q" {
            (self.done)();
        }
    }

    fn handle_mouse(&mut self, event: &TuiMouseEvent) -> Option<MouseResponse> {
        if event.kind == TuiMouseEventType::Click && event.button == TuiMouseButton::Left {
            let row = usize::try_from(event.y).ok()?;
            if self.close_row == Some(row) {
                (self.done)();
                return Some(MouseResponse::Handled(TuiMouseEventResult::handled()));
            }
        }
        None
    }

    fn handles_input(&self) -> bool {
        true
    }

    fn captures_viewport_input(&self) -> bool {
        true
    }

    fn is_focusable(&self) -> bool {
        true
    }

    fn invalidate(&mut self) {}
}

impl InteractiveMode {
    /// `/context`: open a minimalist transient context-usage view that dismisses cleanly on Esc.
    pub(super) fn handle_context_command(&self) {
        let report = ContextReport::of_session(&self.session());
        self.selector
            .show(Box::new(move |done| SelectorSpec::new(component(ContextView { report, done, close_row: None }))));
    }
}
