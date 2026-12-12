//! The footer: cwd, git branch, session name, token and cost totals, context use, and the model
//! with its thinking level (upstream `components/footer.ts`).

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use pi_ai::{Message, ThinkingLevel};
use pi_tui::utils::truncate_to_width_with;
use pi_tui::{Component, visible_width};

use crate::agent_session::AgentSession;
use crate::compaction::ContextUsage;
use crate::config::home_dir;
use crate::interactive::bridge::EventBridge;
use crate::interactive::footer_data::FooterData;
use crate::interactive::speed::{Rate, SpeedHandle};
use crate::interactive::util::{
    format_display_path_with_home, format_tokens, resolve_lexically, strip_windows_verbatim,
};
use crate::session::EntryData;
use crate::session::usage::UsageTotals;
use crate::theme::{Theme, ThemeColor, theme};

/// Newlines, tabs, and repeated spaces collapse to single spaces.
fn sanitize_status_text(text: &str) -> String {
    text.split(['\r', '\n', '\t', ' ']).filter(|part| !part.is_empty()).collect::<Vec<_>>().join(" ")
}

/// `cwd` with the home directory shown as `~`.
pub fn format_cwd_for_footer(cwd: &Path, home: Option<&Path>) -> String {
    let Some(home) = home else { return strip_windows_verbatim(&cwd.display().to_string()) };
    let resolved_cwd = resolve_lexically(cwd, Path::new("/"));
    let resolved_home = resolve_lexically(home, Path::new("/"));
    match resolved_cwd.strip_prefix(&resolved_home) {
        Ok(rest) if rest.as_os_str().is_empty() => "~".to_string(),
        Ok(rest) => format!("~{}{}", std::path::MAIN_SEPARATOR, rest.display()),
        Err(_) => format_display_path_with_home(
            &resolved_cwd.display().to_string(),
            &resolved_home.display().to_string(),
            cfg!(windows),
        ),
    }
}

/// The model fields the footer shows.
#[derive(Clone, Debug, PartialEq)]
pub struct FooterModel {
    pub provider: String,
    pub id: String,
    pub reasoning: bool,
}

/// What the footer knows about the session, rebuilt on every render.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct FooterSnapshot {
    pub cwd: PathBuf,
    pub home: Option<PathBuf>,
    pub branch: Option<String>,
    pub session_name: Option<String>,
    pub totals: UsageTotals,
    pub cache_hit_rate: Option<f64>,
    pub context: Option<ContextUsage>,
    pub context_window: Option<u64>,
    pub auto_compact: bool,
    pub model: Option<FooterModel>,
    pub thinking: ThinkingLevel,
    /// Fast mode is on and the model supports it.
    pub fast: bool,
    pub subscription: bool,
}

impl FooterSnapshot {
    /// Context use in percent, when known.
    pub fn context_percent(&self) -> Option<f64> {
        self.context.as_ref().and_then(|usage| usage.percent)
    }
}

#[derive(Clone, PartialEq)]
struct StatsKey {
    session_id: String,
    leaf_id: Option<String>,
    entry_count: usize,
    limits_model: Option<(String, String)>,
}

struct SessionStats {
    key: StatsKey,
    session: usize,
    totals: UsageTotals,
    latest_cache_hit_rate: Option<f64>,
    context_usage: Option<ContextUsage>,
    /// The key `context_usage` was computed for, and when.
    context_computed: Option<(StatsKey, Instant)>,
}

/// During a run, context use is computed again at most this often. Each computation projects the
/// whole context while it holds the session lock that the agent loop also needs.
const CONTEXT_USAGE_INTERVAL: Duration = Duration::from_millis(500);

pub(in crate::interactive) fn effort_text(theme: &Theme, text: &str) -> String {
    theme.fg(ThemeColor::Accent, text)
}

/// Whether the context use computed at `computed` is out of date for `key`.
fn context_usage_due(computed: Option<&(StatsKey, Instant)>, key: &StatsKey, run_active: bool, now: Instant) -> bool {
    match computed {
        Some((computed_key, _)) if computed_key == key => false,
        Some((_, at)) if run_active => now.saturating_duration_since(*at) >= CONTEXT_USAGE_INTERVAL,
        _ => true,
    }
}

pub struct FooterComponent {
    session: Arc<AgentSession>,
    data: Rc<RefCell<FooterData>>,
    auto_compact_enabled: bool,
    stats: Option<SessionStats>,
    speed: Option<SpeedHandle>,
}

impl FooterComponent {
    pub fn new(session: Arc<AgentSession>, data: Rc<RefCell<FooterData>>) -> Self {
        Self { session, data, auto_compact_enabled: true, stats: None, speed: None }
    }

    pub fn set_session(&mut self, session: Arc<AgentSession>) {
        if !Arc::ptr_eq(&self.session, &session) {
            self.speed = None;
        }
        self.session = session;
    }

    pub(in crate::interactive) fn set_speed_enabled(&mut self, enabled: bool, bridge: &Arc<EventBridge>) {
        if !enabled {
            self.speed = None;
        } else if self.speed.is_none() {
            let bridge = Arc::downgrade(bridge);
            self.speed = Some(SpeedHandle::attach(self.session.clone(), move || {
                if let Some(bridge) = bridge.upgrade() {
                    bridge.call(|mode| mode.request_render());
                }
            }));
        }
    }

    pub(in crate::interactive) fn speed_enabled(&self) -> bool {
        self.speed.is_some()
    }

    pub fn set_auto_compact_enabled(&mut self, enabled: bool) {
        self.auto_compact_enabled = enabled;
    }

    fn session_stats(&mut self) -> &SessionStats {
        let session = &self.session;
        let limits_model = session.limits_model().map(|model| (model.provider, model.id));
        let key = {
            let manager = session.session_manager();
            StatsKey {
                session_id: manager.id().to_string(),
                leaf_id: manager.leaf_id().map(String::from),
                entry_count: manager.entry_count(),
                limits_model,
            }
        };
        let session_ptr = Arc::as_ptr(session) as usize;
        let previous = self.stats.take().filter(|stats| stats.session == session_ptr);
        let mut stats = match previous {
            Some(stats) if stats.key == key => stats,
            previous => {
                let (context_usage, context_computed) =
                    previous.map(|stats| (stats.context_usage, stats.context_computed)).unwrap_or_default();
                let (totals, latest_cache_hit_rate) = Self::usage_totals(session);
                SessionStats {
                    key,
                    session: session_ptr,
                    totals,
                    latest_cache_hit_rate,
                    context_usage,
                    context_computed,
                }
            }
        };
        let now = Instant::now();
        if context_usage_due(stats.context_computed.as_ref(), &stats.key, session.is_streaming(), now) {
            stats.context_usage = session.context_usage();
            stats.context_computed = Some((stats.key.clone(), now));
        }
        self.stats.insert(stats)
    }

    /// Token and cost totals of every entry, and the cache hit rate of the latest response.
    fn usage_totals(session: &AgentSession) -> (UsageTotals, Option<f64>) {
        let mut totals = UsageTotals::default();
        let mut latest_cache_hit_rate = None;
        {
            let manager = session.session_manager();
            for entry in manager.entries() {
                if entry.is_unbilled_tool_result() {
                    continue;
                }
                match entry.data() {
                    EntryData::Usage(usage) => totals.add(&usage.usage),
                    EntryData::Message(Message::Assistant(assistant)) => {
                        let usage = &assistant.usage;
                        totals.add(usage);
                        let prompt = usage.input + usage.cache_read + usage.cache_write;
                        latest_cache_hit_rate = (prompt > 0).then(|| usage.cache_read as f64 / prompt as f64 * 100.0);
                    }
                    EntryData::Message(Message::ToolResult(result)) => {
                        if let Some(usage) = &result.usage {
                            totals.add(usage);
                        }
                    }
                    EntryData::Compaction(compaction) => {
                        if let Some(usage) = &compaction.usage {
                            totals.add(usage);
                        }
                    }
                    EntryData::BranchSummary(summary) => {
                        if let Some(usage) = &summary.usage {
                            totals.add(usage);
                        }
                    }
                    _ => {}
                }
            }
        }
        (totals, latest_cache_hit_rate)
    }

    /// Everything the footer shows, from the cached stats and the session.
    pub(crate) fn snapshot(&mut self) -> FooterSnapshot {
        let auto_compact = self.auto_compact_enabled;
        let (totals, cache_hit_rate, context) = {
            let stats = self.session_stats();
            (stats.totals, stats.latest_cache_hit_rate, stats.context_usage)
        };
        let session = self.session.clone();
        let model = session.model();
        let limits = session.limits_model().or_else(|| model.clone());
        let context_window =
            context.as_ref().map(|usage| usage.context_window).or(limits.as_ref().map(|m| m.context_window));
        let mut data = self.data.borrow_mut();
        let subscription = model
            .as_ref()
            .is_some_and(|model| model.provider == "kimi-coding" || data.is_using_subscription(&model.provider));
        FooterSnapshot {
            cwd: session.cwd().to_path_buf(),
            home: Some(home_dir()),
            branch: data.git_branch(),
            session_name: session.session_name(),
            totals,
            cache_hit_rate,
            context,
            context_window,
            auto_compact,
            model: model.map(|model| FooterModel {
                provider: model.provider,
                id: model.id,
                reasoning: model.reasoning,
            }),
            thinking: session.thinking_level(),
            fast: session.fast_mode() && session.fast_mode_available(),
            subscription,
        }
    }

    /// The native speed footer doesn't project context or look up billing data.
    fn speed_snapshot(&self) -> FooterSnapshot {
        FooterSnapshot {
            cwd: self.session.cwd().to_path_buf(),
            home: Some(home_dir()),
            branch: self.data.borrow_mut().git_branch(),
            session_name: self.session.session_name(),
            model: self.session.model().map(|model| FooterModel {
                provider: model.provider,
                id: model.id,
                reasoning: model.reasoning,
            }),
            thinking: self.session.thinking_level(),
            ..FooterSnapshot::default()
        }
    }

    fn speed_lines(
        snapshot: &FooterSnapshot,
        rate: Option<Rate>,
        statuses: &BTreeMap<String, String>,
        width: usize,
    ) -> Vec<String> {
        let theme = theme();
        let clip = |line: &str| truncate_to_width_with(line, width, &theme.fg(ThemeColor::Dim, "..."), false);
        let single_line = |text: &str| sanitize_status_text(text.trim());
        let mut pwd = format_cwd_for_footer(&snapshot.cwd, snapshot.home.as_deref());
        if let Some(branch) = &snapshot.branch {
            pwd.push_str(&format!(" ({branch})"));
        }
        if let Some(name) = snapshot.session_name.as_deref().filter(|name| !name.is_empty()) {
            pwd.push_str(&format!(" • {name}"));
        }
        let model = snapshot.model.as_ref();
        let delimiter = theme.fg(ThemeColor::Dim, " • ");
        let mut parts = Vec::new();
        if let Some(model) = model {
            parts.push(theme.fg(ThemeColor::Muted, &single_line(&model.id)));
        }
        if model.is_some_and(|model| model.reasoning) {
            let level = match snapshot.thinking {
                ThinkingLevel::Off => "thinking off",
                level => level.as_str(),
            };
            parts.push(effort_text(&theme, level));
        }
        if let Some(rate) = rate {
            parts.push(theme.fg(ThemeColor::Muted, &rate.to_string()));
        }
        if snapshot.fast {
            parts.push("⚡ fast".to_string());
        }
        let mut lines = vec![clip(&theme.fg(ThemeColor::Dim, &single_line(&pwd)))];
        if !parts.is_empty() {
            let info = parts.join(&delimiter);
            let info = truncate_to_width_with(&info, width, &theme.fg(ThemeColor::Dim, "..."), false);
            let padding = " ".repeat(width.saturating_sub(visible_width(&info)));
            lines.push(format!("{padding}{info}"));
        }
        if !statuses.is_empty() {
            let line = statuses.values().map(|text| single_line(text)).collect::<Vec<_>>().join(" ");
            lines.push(clip(&theme.fg(ThemeColor::Dim, &line)));
        }
        lines
    }

    /// The built-in path and stats lines (upstream `footer.ts`).
    fn default_lines(snapshot: &FooterSnapshot, width: usize) -> Vec<String> {
        let theme = theme();
        let totals = snapshot.totals;
        let percent = snapshot.context_percent();
        let percent_value = percent.unwrap_or(0.0);

        let mut pwd = format_cwd_for_footer(&snapshot.cwd, snapshot.home.as_deref());
        if let Some(branch) = &snapshot.branch {
            pwd = format!("{pwd} ({branch})");
        }
        if let Some(name) = &snapshot.session_name {
            pwd = format!("{pwd} • {name}");
        }

        let mut parts = Vec::new();
        if totals.input > 0 {
            parts.push(format!("↑{}", format_tokens(totals.input)));
        }
        if totals.output > 0 {
            parts.push(format!("↓{}", format_tokens(totals.output)));
        }
        if totals.cache_read > 0 {
            parts.push(format!("R{}", format_tokens(totals.cache_read)));
        }
        if totals.cache_write > 0 {
            parts.push(format!("W{}", format_tokens(totals.cache_write)));
        }
        if totals.cache_read > 0 || totals.cache_write > 0 {
            if let Some(rate) = snapshot.cache_hit_rate {
                parts.push(format!("CH{rate:.1}%"));
            }
        }
        // Context use, as the tokens in the window and the share they take, then the session's cost,
        // so both sit next to the model on the right.
        let auto = if snapshot.auto_compact { " (auto)" } else { "" };
        let used = snapshot.context.as_ref().and_then(|usage| usage.tokens);
        let display = match (used, percent) {
            (Some(tokens), Some(percent)) => format!("{} ({percent:.0}%){auto}", format_tokens(tokens)),
            (None, Some(percent)) => format!("{percent:.0}%{auto}"),
            _ => format!("?{auto}"),
        };
        parts.push(if percent_value > 90.0 {
            theme.fg(ThemeColor::Error, &display)
        } else if percent_value > 70.0 {
            theme.fg(ThemeColor::Warning, &display)
        } else {
            display
        });
        if totals.cost != 0.0 || snapshot.subscription {
            parts.push(format!("${:.3}{}", totals.cost, if snapshot.subscription { " (sub)" } else { "" }));
        }
        if crate::config::experimental_features_enabled() {
            parts.push(format!(
                "{} {}",
                theme.fg(ThemeColor::Dim, "•"),
                theme.bold(&theme.fg(ThemeColor::Warning, "xp"))
            ));
        }

        let mut stats_left = parts.join(" ");
        let mut stats_left_width = visible_width(&stats_left);
        if stats_left_width > width {
            stats_left = truncate_to_width_with(&stats_left, width, "...", false);
            stats_left_width = visible_width(&stats_left);
        }
        let model = snapshot.model.as_ref();
        let mut right =
            model.map_or_else(String::new, |model| theme.fg(ThemeColor::Muted, &sanitize_status_text(&model.id)));
        if model.is_some_and(|model| model.reasoning) {
            let level = match snapshot.thinking {
                ThinkingLevel::Off => "thinking off",
                level => level.as_str(),
            };
            right.push_str(&theme.fg(ThemeColor::Dim, " • "));
            right.push_str(&effort_text(&theme, level));
        }
        if snapshot.fast {
            if !right.is_empty() {
                right.push_str(&theme.fg(ThemeColor::Dim, " • "));
            }
            right.push_str("⚡ fast");
        }
        let min_padding = 2;
        let right_width = visible_width(&right);
        let pwd_line =
            truncate_to_width_with(&theme.fg(ThemeColor::Dim, &pwd), width, &theme.fg(ThemeColor::Dim, "..."), false);
        if stats_left_width + min_padding + right_width <= width {
            let padding = " ".repeat(width - stats_left_width - right_width);
            return vec![pwd_line, format!("{}{}{}", theme.fg(ThemeColor::Dim, &stats_left), padding, right)];
        }
        if width > stats_left_width + min_padding {
            let right = truncate_to_width_with(&right, width - stats_left_width - min_padding, "", false);
            let padding = " ".repeat(width.saturating_sub(stats_left_width + visible_width(&right)));
            return vec![pwd_line, format!("{}{}{}", theme.fg(ThemeColor::Dim, &stats_left), padding, right)];
        }
        vec![pwd_line, theme.fg(ThemeColor::Dim, &stats_left)]
    }
}

impl Component for FooterComponent {
    fn render(&mut self, width: usize) -> Vec<String> {
        if let Some(speed) = &self.speed {
            let rate = speed.rate();
            let snapshot = self.speed_snapshot();
            return Self::speed_lines(&snapshot, rate, self.data.borrow().extension_statuses(), width);
        }
        let snapshot = self.snapshot();
        let data = self.data.borrow();
        let mut lines = Self::default_lines(&snapshot, width);
        if !data.extension_statuses().is_empty() {
            let theme = theme();
            let line =
                data.extension_statuses().values().map(|text| sanitize_status_text(text)).collect::<Vec<_>>().join(" ");
            lines.push(truncate_to_width_with(&line, width, &theme.fg(ThemeColor::Dim, "..."), false));
        }
        lines
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_cwd_relative_to_home() {
        let home = Path::new("/home/user");
        assert_eq!(format_cwd_for_footer(Path::new("/home/user"), Some(home)), "~");
        let inside = format_cwd_for_footer(Path::new("/home/user/project"), Some(home));
        assert_eq!(inside, format!("~{}project", std::path::MAIN_SEPARATOR));
        assert_eq!(format_cwd_for_footer(Path::new("/home/username"), Some(home)), "/home/username");
        assert_eq!(format_cwd_for_footer(Path::new("/srv"), None), "/srv");
    }

    #[test]
    fn sanitizes_status_text() {
        assert_eq!(sanitize_status_text(" a\n\tb  c\r"), "a b c");
    }

    #[test]
    fn speed_footer_shows_contextual_labels_and_clips_each_line() {
        let snapshot = FooterSnapshot {
            cwd: PathBuf::from("/home/pi/bench"),
            home: Some(PathBuf::from("/home/pi")),
            branch: Some("feature".into()),
            session_name: Some("one\n\tdemo".into()),
            model: Some(FooterModel { provider: "hidden".into(), id: "model".into(), reasoning: true }),
            ..FooterSnapshot::default()
        };
        let statuses = BTreeMap::from([("z".into(), "last".into()), ("a".into(), "first \t status".into())]);
        let lines = FooterComponent::speed_lines(&snapshot, Some(Rate::default()), &statuses, 80);
        assert_eq!(lines.len(), 3);
        assert!(lines[0].contains("bench (feature) • one demo"));
        assert!(
            lines[1].contains("model") && lines[1].contains("thinking off") && lines[1].contains("0 tok/s"),
            "{:?}",
            lines[1]
        );
        let plain = pi_tui::utils::strip_terminal_sequences(&lines[1]);
        assert!(plain.ends_with("model • thinking off • 0 tok/s"), "{plain}");
        assert!(lines[1].starts_with(' '), "{:?}", lines[1]);
        assert!(lines[2].contains("first status last"));
        let narrow = FooterComponent::speed_lines(&snapshot, Some(Rate::default()), &statuses, 8);
        assert!(narrow.iter().all(|line| visible_width(line) <= 8));
        let no_model = FooterComponent::speed_lines(&FooterSnapshot::default(), None, &BTreeMap::new(), 80);
        assert_eq!(no_model.len(), 1);
        assert!(!no_model[0].contains("no-model"));
    }

    #[test]
    fn all_efforts_share_one_gray_in_both_footers() {
        for thinking in ThinkingLevel::ALL {
            let label = if thinking == ThinkingLevel::Off { "thinking off" } else { thinking.as_str() };
            let expected = effort_text(&theme(), label);
            let snapshot = FooterSnapshot {
                model: Some(FooterModel { provider: "p".into(), id: "model".into(), reasoning: true }),
                thinking,
                ..FooterSnapshot::default()
            };
            for lines in [
                FooterComponent::speed_lines(&snapshot, None, &BTreeMap::new(), 120),
                FooterComponent::default_lines(&snapshot, 120),
            ] {
                assert!(lines[1].contains(&expected));
                assert!(pi_tui::strip_terminal_sequences(&lines[1]).ends_with(&format!("model • {label}")));
            }
        }
    }

    #[test]
    fn shows_context_tokens_with_their_share_and_the_session_cost_before_the_model() {
        let snapshot = FooterSnapshot {
            context: Some(crate::compaction::ContextUsage {
                tokens: Some(120_000),
                context_window: 566_000,
                percent: Some(21.2),
            }),
            totals: UsageTotals { cost: 1.234, ..UsageTotals::default() },
            model: Some(FooterModel { provider: "p".into(), id: "model".into(), reasoning: false }),
            ..FooterSnapshot::default()
        };
        let plain = pi_tui::strip_terminal_sequences(&FooterComponent::default_lines(&snapshot, 120)[1]);
        let words: Vec<&str> = plain.split_whitespace().collect();
        assert_eq!(words, ["120k", "(21%)", "$1.234", "model"], "{plain}");
    }

    #[test]
    fn context_use_is_computed_at_most_every_interval_during_a_run_and_at_once_after_it() {
        let key = |entry_count| StatsKey {
            session_id: "s".into(),
            leaf_id: Some(format!("e{entry_count}")),
            entry_count,
            limits_model: None,
        };
        let start = Instant::now();
        assert!(context_usage_due(None, &key(1), true, start), "the first render computes it");
        let computed = (key(1), start);
        assert!(!context_usage_due(Some(&computed), &key(1), false, start + CONTEXT_USAGE_INTERVAL));
        let soon = start + CONTEXT_USAGE_INTERVAL / 2;
        assert!(!context_usage_due(Some(&computed), &key(2), true, soon), "a new entry during a run waits");
        assert!(context_usage_due(Some(&computed), &key(2), true, start + CONTEXT_USAGE_INTERVAL));
        assert!(context_usage_due(Some(&computed), &key(2), false, soon), "the render after the run is current");
    }
}
