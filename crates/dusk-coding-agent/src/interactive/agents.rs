//! Active agents and their read-only, live chat previews.

use std::cell::RefCell;
use std::ops::Range;
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::time::Duration;

use pi_ai::{ContentBlock, Message};
use pi_tui::utils::truncate_to_width_with;
use pi_tui::{
    Component, MouseResponse, Tui, TuiMouseButton, TuiMouseEvent, TuiMouseEventResult, TuiMouseEventType,
    get_keybindings, wrap_text_with_ansi,
};
use serde_json::Value;

use super::components::footer::effort_text;
use super::mode::InteractiveMode;
use super::renderers::{McpCallStatus, McpRenderer};
use super::selector::SelectorDone;
use super::util::format_tokens;
use crate::agent_session::{
    AgentSession,
    activity_feed::{ActivityEntry, AgentPreview, SubagentActivity, content_preview},
};
use crate::session::{Entry, EntryData};
use crate::theme::{ThemeColor, theme};

const REFRESH_INTERVAL: Duration = Duration::from_millis(500);
const LIST_START_ROW: usize = 2;

#[derive(Clone, Copy, Default, Eq, Ord, PartialEq, PartialOrd)]
enum Status {
    #[default]
    Idle,
    Queued,
    Running,
}

#[derive(Default, Eq, PartialEq)]
struct AgentRow {
    id: String,
    name: String,
    status: Status,
    seconds: u64,
    tokens: u64,
    tool_calls: u64,
    activity: String,
    preview: Option<AgentPreview>,
    model: String,
    thinking: String,
    main: bool,
}

impl AgentRow {
    fn main(session: &AgentSession, mode: Option<&InteractiveMode>, metrics: (u64, u64), inspect: bool) -> Self {
        let status = if session.is_streaming() { Status::Running } else { Status::Idle };
        let mut row = Self {
            id: "main".into(),
            name: "main".into(),
            status,
            activity: if status == Status::Running { "Working" } else { "Idle" }.into(),
            tokens: metrics.0,
            tool_calls: metrics.1,
            model: session.model().map_or_else(|| "No model selected".into(), |model| model.id),
            thinking: session.thinking_level().as_str().into(),
            main: true,
            ..Self::default()
        };
        if let Some(mode) = mode {
            let state = mode.state.borrow();
            row.seconds = state.run_started_at.map_or(0, |started| started.elapsed().as_secs());
            row.activity = state.main_activity.label().into();
            if inspect {
                row.preview = Some(AgentPreview {
                    feed: state.activity_feed.clone(),
                    reply: state
                        .streaming_message
                        .as_ref()
                        .map_or_else(String::new, |msg| content_preview(&msg.content)),
                });
            }
        }
        row
    }

    fn worker(worker: SubagentActivity) -> Self {
        let name = single_line(&worker.name);
        Self {
            id: worker.id,
            name: if name.is_empty() { "Choosing a name".into() } else { name },
            status: if worker.queued { Status::Queued } else { Status::Running },
            seconds: worker.seconds,
            tokens: worker.tokens,
            tool_calls: worker.tool_calls as u64,
            activity: single_line(&worker.activity),
            preview: worker.preview,
            model: worker.model,
            thinking: worker.thinking.as_str().into(),
            main: false,
        }
    }

    fn badge(&self) -> String {
        let (label, color) = match self.status {
            Status::Running => ("● Running", ThemeColor::Success),
            Status::Queued => ("○ Queued ", ThemeColor::Warning),
            Status::Idle => ("○ Idle   ", ThemeColor::Muted),
        };
        theme().fg(color, label)
    }

    fn metrics(&self) -> String {
        let seconds = self.seconds;
        let time = if seconds < 60 { format!("{seconds}s") } else { format!("{}m {}s", seconds / 60, seconds % 60) };
        format!("{time} · {} tokens · {} tools", format_tokens(self.tokens), self.tool_calls)
    }
}

fn single_line(text: &str) -> String {
    let text = pi_tui::strip_terminal_sequences(text);
    text.split_whitespace().collect::<Vec<_>>().join(" ").chars().filter(|ch| !ch.is_control()).collect()
}

fn session_metrics(entries: &[Entry]) -> (u64, u64) {
    let mut total = 0;
    let mut tools = 0;
    for entry in entries {
        let usage = match entry.data() {
            EntryData::Usage(usage) => Some(&usage.usage),
            EntryData::Message(Message::Assistant(message)) => {
                tools +=
                    message.content.iter().filter(|block| matches!(block, ContentBlock::ToolCall(_))).count() as u64;
                Some(&message.usage)
            }
            EntryData::Message(Message::ToolResult(result)) => result.usage.as_ref(),
            EntryData::Compaction(compaction) => compaction.usage.as_ref(),
            EntryData::BranchSummary(summary) => summary.usage.as_ref(),
            _ => None,
        };
        if let Some(usage) = usage {
            total += usage.total_tokens;
        }
    }
    (total, tools)
}

#[derive(Default)]
struct SessionMetrics {
    last: Option<(usize, String)>,
    totals: (u64, u64),
}

impl SessionMetrics {
    fn update(&mut self, entries: &[Entry]) -> (u64, u64) {
        let start = self.last.as_ref().map_or(0, |(length, id)| {
            if entries.get(length - 1).is_some_and(|entry| entry.id() == id) { *length } else { 0 }
        });
        if start == 0 {
            self.totals = (0, 0);
        }
        let new_entries = &entries[start..];
        if let Some(last) = new_entries.last() {
            let (tokens, tools) = session_metrics(new_entries);
            self.totals.0 += tokens;
            self.totals.1 += tools;
            self.last = Some((entries.len(), last.id().to_owned()));
        } else if entries.is_empty() {
            self.last = None;
        }
        self.totals
    }
}

fn clip(text: &str, width: usize) -> String {
    truncate_to_width_with(text, width, "…", false)
}

fn chat_body(lines: &mut Vec<String>, text: &str, color: ThemeColor, width: usize) {
    if text.is_empty() || width <= 3 {
        return;
    }
    for line in wrap_text_with_ansi(&text.replace('\t', "    "), width - 3) {
        lines.push(format!("   {}", theme().fg(color, &line)));
    }
}

fn chat_lines(row: &AgentRow, width: usize) -> Vec<String> {
    let Some(preview) = &row.preview else { return Vec::new() };
    let t = theme();
    let mut lines = Vec::new();
    let name = format!("@{}", row.name);
    let reply_label = t.fg(ThemeColor::Accent, &name);
    for entry in preview.feed.entries() {
        match entry {
            ActivityEntry::Prompt { text } => {
                lines.push(clip(&t.fg(ThemeColor::Accent, "› Task"), width));
                chat_body(&mut lines, text, ThemeColor::Text, width);
            }
            ActivityEntry::Reply { text } => {
                lines.push(clip(&reply_label, width));
                chat_body(&mut lines, text, ThemeColor::Text, width);
            }
            ActivityEntry::Tool { name, target, outcome, .. } => {
                if let Some(mcp) = McpRenderer::for_tool(name, None) {
                    let status = match outcome {
                        None => McpCallStatus::Pending,
                        Some(outcome) if outcome.error => McpCallStatus::Error,
                        Some(_) => McpCallStatus::Success,
                    };
                    lines.extend(mcp.call_row(&Value::Null, status, None, "").render(width));
                    lines.push(String::new());
                    continue;
                }
                let (symbol, color) = match outcome {
                    None => ("→", ThemeColor::Muted),
                    Some(outcome) if outcome.error => ("×", ThemeColor::Error),
                    Some(_) => ("✓", ThemeColor::Success),
                };
                let title = t.fg(ThemeColor::ToolTitle, name);
                lines.push(clip(&format!("{} {title}", t.fg(color, symbol)), width));
                chat_body(&mut lines, target, ThemeColor::Text, width);
                if let Some(outcome) = outcome {
                    chat_body(
                        &mut lines,
                        &outcome.text,
                        if outcome.error { ThemeColor::Error } else { ThemeColor::Muted },
                        width,
                    );
                }
            }
        }
        lines.push(String::new());
    }
    if !preview.reply.is_empty() {
        lines.push(clip(&reply_label, width));
        chat_body(&mut lines, &preview.reply, ThemeColor::Text, width);
    }
    while lines.last().is_some_and(String::is_empty) {
        lines.pop();
    }
    lines
}

fn keep_selection(rows: &[AgentRow], previous: Option<&str>, detail: &mut bool) -> usize {
    previous.and_then(|id| rows.iter().position(|row| row.id == id)).unwrap_or_else(|| {
        *detail = false;
        0
    })
}

pub(super) struct AgentsPanel {
    mode: Weak<InteractiveMode>,
    session: Arc<AgentSession>,
    tui: pi_tui::tui::WeakTui,
    done: SelectorDone,
    rows: Vec<AgentRow>,
    selected: usize,
    detail: bool,
    scroll: usize,
    max_scroll: usize,
    visible_rows: Range<usize>,
    detail_lines: Option<(usize, Vec<String>)>,
    main_metrics: SessionMetrics,
    refresh: Option<tokio::task::AbortHandle>,
}

impl AgentsPanel {
    pub(super) fn new(
        mode: Weak<InteractiveMode>,
        session: Arc<AgentSession>,
        tui: &Tui,
        done: SelectorDone,
    ) -> Rc<RefCell<Self>> {
        let panel = Rc::new(RefCell::new(Self {
            mode,
            session,
            tui: tui.downgrade(),
            done,
            rows: Vec::new(),
            selected: 0,
            detail: false,
            scroll: 0,
            max_scroll: 0,
            visible_rows: 0..0,
            detail_lines: None,
            main_metrics: SessionMetrics::default(),
            refresh: None,
        }));
        let weak = Rc::downgrade(&panel);
        let refresh_tui = tui.downgrade();
        let task = tokio::task::spawn_local(async move {
            let mut tick = tokio::time::interval_at(tokio::time::Instant::now() + REFRESH_INTERVAL, REFRESH_INTERVAL);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tick.tick().await;
                let (Some(panel), Some(tui)) = (weak.upgrade(), refresh_tui.upgrade()) else { break };
                if panel.try_borrow_mut().is_ok_and(|mut panel| panel.refresh_rows()) {
                    tui.request_render(false);
                }
            }
        });
        panel.borrow_mut().refresh_rows();
        panel.borrow_mut().refresh = Some(task.abort_handle());
        panel
    }

    fn refresh_rows(&mut self) -> bool {
        let previous = self.rows.get(self.selected);
        let previous_id = previous.map(|row| row.id.as_str());
        let metrics = self.main_metrics.update(self.session.session_manager().entries());
        let mode = self.mode.upgrade();
        let mut rows =
            vec![AgentRow::main(&self.session, mode.as_deref(), metrics, self.detail && previous_id == Some("main"))];
        rows.extend(
            self.session
                .subagent_activity(if self.detail { previous_id } else { None })
                .into_iter()
                .map(AgentRow::worker),
        );
        rows[1..]
            .sort_by(|a, b| b.status.cmp(&a.status).then_with(|| a.name.cmp(&b.name)).then_with(|| a.id.cmp(&b.id)));
        if rows == self.rows {
            return false;
        }
        self.selected = keep_selection(&rows, previous_id, &mut self.detail);
        if !self.detail
            || previous
                .is_none_or(|row| row.name != rows[self.selected].name || row.preview != rows[self.selected].preview)
        {
            self.detail_lines = None;
        }
        self.rows = rows;
        true
    }

    fn move_selection(&mut self, delta: i32) {
        if !self.rows.is_empty() {
            self.selected = (self.selected as i32 + delta).clamp(0, self.rows.len() as i32 - 1) as usize;
        }
    }

    fn open_detail(&mut self) {
        self.detail = self.rows.get(self.selected).is_some();
        self.scroll = 0;
        self.detail_lines = None;
        self.refresh_rows();
    }

    fn stop_selected(&mut self) {
        let Some(row) = self.rows.get(self.selected).filter(|row| !row.main) else { return };
        if let Err(error) = self.session.stop_subagent(&row.id)
            && let Some(mode) = self.mode.upgrade()
        {
            mode.show_error(&error.to_string());
        }
    }

    fn terminal_rows(&self) -> usize {
        self.tui.upgrade().map_or(24, |tui| tui.terminal().borrow().rows())
    }

    fn render_list(&mut self, width: usize) -> Vec<String> {
        let t = theme();
        let workers = &self.rows[1..];
        let running = workers.iter().filter(|row| row.status == Status::Running).count();
        let queued = workers.len() - running;
        let mut header = format!(" {}", t.bold("Subagents"));
        if running > 0 {
            header.push_str(&t.fg(ThemeColor::Success, &format!("  ·  {running} running")));
        }
        if queued > 0 {
            header.push_str(&t.fg(ThemeColor::Warning, &format!("  ·  {queued} queued")));
        }
        let mut lines = vec![clip(&header, width), String::new()];
        let limit = self.terminal_rows().saturating_sub(12).clamp(1, 10);
        let start = self.selected.saturating_sub(limit / 2).min(self.rows.len().saturating_sub(limit));
        self.visible_rows = start..(start + limit).min(self.rows.len());
        for index in self.visible_rows.clone() {
            let row = &self.rows[index];
            let selected = index == self.selected;
            let cursor = if selected { t.fg(ThemeColor::Accent, "›") } else { " ".into() };
            let name = clip(&format!("@{}", row.name), if width >= 42 { width / 3 } else { width });
            let name = t.fg(if selected { ThemeColor::Accent } else { ThemeColor::Text }, &name);
            let activity = if row.status == Status::Idle { String::new() } else { format!("  ·  {}", row.activity) };
            lines
                .push(clip(&format!(" {cursor} {}  {name}{}", row.badge(), t.fg(ThemeColor::Muted, &activity)), width));
        }
        if workers.is_empty() {
            lines.push(clip(&t.fg(ThemeColor::Muted, "   No running or queued subagents"), width));
        } else if self.rows.len() > limit {
            lines.push(clip(
                &t.fg(ThemeColor::Muted, &format!("   {} of {} agents", self.selected + 1, self.rows.len())),
                width,
            ));
        }
        let row = &self.rows[self.selected];
        lines.push(String::new());
        lines.push(clip(&t.fg(ThemeColor::Muted, &format!("   {}   ·   {}", row.model, row.metrics())), width));
        let stop = if row.main { "" } else { " · x stop" };
        let select = if workers.is_empty() { "" } else { " · ↑↓ select" };
        lines.push(clip(&t.fg(ThemeColor::Dim, &format!("   esc close · enter open{select}{stop}")), width));
        lines
    }

    fn render_detail(&mut self, width: usize) -> Vec<String> {
        let Some(row) = self.rows.get(self.selected) else { return Vec::new() };
        let t = theme();
        let viewport = self.terminal_rows().saturating_sub(11).clamp(1, 16);
        let mut lines = vec![
            clip(
                &format!(
                    " {}  ›  {}   {}",
                    t.bold("Subagents"),
                    row.badge(),
                    t.fg(ThemeColor::Accent, &format!("@{}", row.name)),
                ),
                width,
            ),
            clip(&format!("   {} · {}", t.fg(ThemeColor::Muted, &row.model), effort_text(&t, &row.thinking)), width),
            clip(&t.fg(ThemeColor::Muted, &format!("   {}   ·   {}", row.activity, row.metrics())), width),
            String::new(),
        ];
        if self.detail_lines.as_ref().is_none_or(|(cached_width, _)| *cached_width != width) {
            self.detail_lines = Some((width, chat_lines(row, width)));
        }
        let feed = &self.detail_lines.as_ref().expect("detail lines are cached").1;
        self.max_scroll = feed.len().saturating_sub(viewport);
        self.scroll = self.scroll.min(self.max_scroll);
        let end = feed.len().saturating_sub(self.scroll);
        let start = end.saturating_sub(viewport);
        if feed.is_empty() {
            lines.push(clip(&t.fg(ThemeColor::Dim, " No messages or commands yet"), width));
        } else {
            lines.extend_from_slice(&feed[start..end]);
        }
        lines.push(String::new());
        let stop = if row.main { "" } else { " · x stop" };
        let scroll = if self.max_scroll == 0 {
            ""
        } else if self.scroll == 0 {
            " · ↑↓ scroll · live"
        } else {
            " · ↑↓ scroll"
        };
        lines.push(clip(&t.fg(ThemeColor::Dim, &format!("   esc/← back{scroll}{stop}")), width));
        lines
    }

    fn scroll(&mut self, delta: i32) {
        self.scroll = self.scroll.saturating_add_signed(delta as isize).min(self.max_scroll);
    }
}

impl Component for AgentsPanel {
    fn render(&mut self, width: usize) -> Vec<String> {
        if width == 0 {
            Vec::new()
        } else if self.detail {
            self.render_detail(width)
        } else {
            self.render_list(width)
        }
    }

    fn handle_input(&mut self, data: &str) {
        let kb = get_keybindings();
        let up = kb.matches(data, "tui.select.up") || data == "k";
        let down = kb.matches(data, "tui.select.down") || data == "j";
        let back = kb.matches(data, "tui.select.cancel") || data == "\x1b";
        if self.detail {
            if back || kb.matches(data, "tui.editor.cursorLeft") {
                self.detail = false;
            } else if up {
                self.scroll(1);
            } else if down {
                self.scroll(-1);
            } else if data == "x" {
                self.stop_selected();
            }
        } else if up {
            self.move_selection(-1);
        } else if down {
            self.move_selection(1);
        } else if kb.matches(data, "tui.select.confirm") || data == "\n" || kb.matches(data, "tui.editor.cursorRight") {
            self.open_detail();
        } else if back {
            (self.done)();
        } else if data == "x" {
            self.stop_selected();
        }
    }

    fn handle_mouse(&mut self, event: &TuiMouseEvent) -> Option<MouseResponse> {
        if event.kind == TuiMouseEventType::Wheel {
            let delta = event.wheel_delta.unwrap_or(1);
            if self.detail {
                self.scroll(-delta);
            } else {
                self.move_selection(delta);
            }
        } else if !self.detail && event.kind == TuiMouseEventType::Click && event.button == TuiMouseButton::Left {
            let offset = usize::try_from(event.y).ok()?.checked_sub(LIST_START_ROW)?;
            let index = self.visible_rows.start + offset;
            if !self.visible_rows.contains(&index) {
                return None;
            }
            self.selected = index;
            self.open_detail();
        } else {
            return None;
        }
        Some(MouseResponse::Handled(TuiMouseEventResult::handled()))
    }

    fn handles_input(&self) -> bool {
        true
    }
    fn captures_viewport_input(&self) -> bool {
        true
    }
    fn invalidate(&mut self) {
        self.detail_lines = None;
    }
}

impl Drop for AgentsPanel {
    fn drop(&mut self) {
        if let Some(refresh) = &self.refresh {
            refresh.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_session::activity_feed::ActivityFeed;
    use crate::session::SessionManager;
    use pi_ai::Usage;
    use serde_json::json;

    #[test]
    fn session_metrics_count_new_entries_and_rebuild_after_replacement() {
        let mut session = SessionManager::in_memory(std::path::Path::new("."));
        let mut cache = SessionMetrics::default();
        let usage = |total_tokens| Usage { total_tokens, ..Usage::default() };
        session.append_usage("test", "test", "test", &usage(10), None).unwrap();
        assert_eq!(cache.update(session.entries()), (10, 0));
        assert_eq!(cache.update(session.entries()), (10, 0));
        session.append_usage("test", "test", "test", &usage(3), None).unwrap();
        assert_eq!(cache.update(session.entries()), (13, 0));

        let mut replacement = SessionManager::in_memory(std::path::Path::new("."));
        replacement.append_usage("test", "test", "test", &usage(2), None).unwrap();
        replacement.append_usage("test", "test", "test", &usage(4), None).unwrap();
        assert_eq!(cache.update(replacement.entries()), (6, 0));
        assert_eq!(cache.update(&[]), (0, 0));
    }

    #[test]
    fn selection_tracks_worker_by_id_and_returns_to_main_when_the_worker_disappears() {
        let main = AgentRow { id: "main".into(), ..AgentRow::default() };
        let running = AgentRow { id: "w".into(), status: Status::Running, ..AgentRow::default() };
        let mut detail = true;
        assert_eq!(keep_selection(&[running], Some("w"), &mut detail), 0);
        assert!(detail);
        assert_eq!(keep_selection(&[main], Some("w"), &mut detail), 0);
        assert!(!detail);
    }

    #[test]
    fn chat_shows_commands_edits_and_replies() {
        let mut feed = ActivityFeed::default();
        feed.prompt("Inspect the repository");
        feed.start_tool("tool-1", "bash", &json!({"command":"pwd"}));
        feed.finish_tool("tool-1", &[ContentBlock::text("/work")], false);
        feed.start_tool("tool-2", "write", &json!({"path":"notes.txt"}));
        feed.finish_tool("tool-2", &[], false);
        feed.start_tool("tool-3", "mcp__obsidian__read_note", &json!({"path":"hidden.md"}));
        feed.finish_tool("tool-3", &[ContentBlock::text("hidden-body")], false);
        let row = AgentRow {
            name: "explore".into(),
            preview: Some(AgentPreview { feed, reply: "I found the root.".into() }),
            ..AgentRow::default()
        };
        let text = pi_tui::strip_terminal_sequences(&chat_lines(&row, 80).join("\n"));
        for expected in [
            "› Task\n   Inspect the repository",
            "✓ bash\n   pwd\n   /work",
            "✓ write\n   notes.txt",
            "● MCP  obsidian › read_note",
            "@explore\n   I found the root.",
        ] {
            assert!(text.contains(expected), "{text}");
        }
        assert!(!text.contains("hidden"), "{text}");
        assert!(chat_lines(&row, 8).iter().all(|line| pi_tui::visible_width(line) <= 8));
    }
}
