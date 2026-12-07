//! The session list: search input, threaded or flat rows, and the list key bindings.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{SystemTime, UNIX_EPOCH};

use pi_tui::components::Input;
use pi_tui::list_overflow::{ListOverflowState, ListRow};
use pi_tui::utils::{truncate_to_width, truncate_to_width_with, visible_width};
use pi_tui::{Component, Loader, get_keybindings};

use super::LiveStatus;
use super::search::{NameFilter, SortMode, ThreadedSession, filter_and_sort_sessions, threaded_sessions};
use crate::interactive_components::key_text;
use crate::session::SessionInfo;
use crate::theme::{ThemeBg, ThemeColor, theme};

/// `~` for the home directory prefix.
pub(super) fn shorten_path(path: &str) -> String {
    let home = crate::config::home_dir().display().to_string();
    match path.strip_prefix(home.as_str()) {
        Some(rest) if !path.is_empty() && !home.is_empty() => format!("~{rest}"),
        _ => path.to_string(),
    }
}

/// Age of a session's last activity (in milliseconds) at `now`: `now`, `5m`, `3h`, `2d`, `1w`, `4mo`, `1y`.
pub fn format_session_age(activity: i64, now: i64) -> String {
    let diff = now - activity;
    let (minutes, hours, days) = (diff.div_euclid(60_000), diff.div_euclid(3_600_000), diff.div_euclid(86_400_000));
    match () {
        _ if minutes < 1 => "now".to_string(),
        _ if minutes < 60 => format!("{minutes}m"),
        _ if hours < 24 => format!("{hours}h"),
        _ if days < 7 => format!("{days}d"),
        _ if days < 30 => format!("{}w", days / 7),
        _ if days < 365 => format!("{}mo", days / 30),
        _ => format!("{}y", days / 365),
    }
}

fn now_millis() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|duration| duration.as_millis() as i64).unwrap_or_default()
}

/// Upstream `canonicalizePath`: the real path, or the path itself when it cannot be resolved.
pub(super) fn canonicalize(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn flat(session: SessionInfo) -> ThreadedSession {
    ThreadedSession { session, depth: 0, is_last: true, ancestor_continues: Vec::new() }
}

fn tree_prefix(node: &ThreadedSession) -> String {
    if node.depth == 0 {
        return String::new();
    }
    let parts: String =
        node.ancestor_continues.iter().map(|continues| if *continues { "│  " } else { "   " }).collect();
    parts + if node.is_last { "└─ " } else { "├─ " }
}

type Callback = Option<Box<dyn FnMut()>>;

/// Session rows with a search input (upstream `SessionList`). The selector sets every callback;
/// replacing one takes over that action.
pub struct SessionList {
    all_sessions: Vec<SessionInfo>,
    filtered: Vec<ThreadedSession>,
    selected_index: usize,
    /// The session the user last had under the cursor, so a filter change keeps its place instead of
    /// jumping to the first row (deleting a search character used to scroll the list back to the top).
    last_selected_path: Option<PathBuf>,
    selection_touched: bool,
    search_input: Input,
    submitted: Rc<Cell<bool>>,
    show_cwd: bool,
    sort_mode: SortMode,
    name_filter: NameFilter,
    show_path: bool,
    confirming_delete_path: Option<PathBuf>,
    current_session_canonical_path: Option<PathBuf>,
    current_path_cache: RefCell<HashMap<PathBuf, bool>>,
    max_visible: usize,
    overflow: ListOverflowState,
    pub on_select: Option<Box<dyn FnMut(PathBuf)>>,
    pub on_cancel: Callback,
    pub on_exit: Callback,
    pub on_toggle_scope: Callback,
    pub on_toggle_sort: Callback,
    pub on_toggle_name_filter: Callback,
    pub on_toggle_path: Option<Box<dyn FnMut(bool)>>,
    pub on_delete_confirmation_change: Option<Box<dyn FnMut(Option<PathBuf>)>>,
    pub on_delete_session: Option<Box<dyn FnMut(PathBuf)>>,
    pub on_rename_session: Option<Box<dyn FnMut(PathBuf)>>,
    pub on_error: Option<Box<dyn FnMut(String)>>,
    pub(super) live_status: Option<LiveStatus>,
    pub(super) live_spinner_factory: Option<Rc<dyn Fn() -> Loader>>,
    live_spinner: Option<Loader>,
}

impl SessionList {
    pub fn new(
        sessions: Vec<SessionInfo>,
        show_cwd: bool,
        sort_mode: SortMode,
        name_filter: NameFilter,
        current_session_file_path: Option<&Path>,
    ) -> Self {
        let submitted = Rc::new(Cell::new(false));
        let mut search_input = Input::default();
        let flag = submitted.clone();
        search_input.set_on_submit(move |_| flag.set(true));
        let mut list = Self {
            all_sessions: sessions,
            filtered: Vec::new(),
            selected_index: 0,
            last_selected_path: None,
            selection_touched: false,
            search_input,
            submitted,
            show_cwd,
            sort_mode,
            name_filter,
            show_path: false,
            confirming_delete_path: None,
            current_session_canonical_path: current_session_file_path.map(canonicalize),
            current_path_cache: RefCell::new(HashMap::new()),
            max_visible: 10,
            overflow: ListOverflowState::default(),
            on_select: None,
            on_cancel: None,
            on_exit: None,
            on_toggle_scope: None,
            on_toggle_sort: None,
            on_toggle_name_filter: None,
            on_toggle_path: None,
            on_delete_confirmation_change: None,
            on_delete_session: None,
            on_rename_session: None,
            on_error: None,
            live_status: None,
            live_spinner_factory: None,
            live_spinner: None,
        };
        list.filter_sessions("");
        list
    }

    pub fn selected_session_path(&self) -> Option<PathBuf> {
        self.filtered.get(self.selected_index).map(|node| node.session.path.clone())
    }

    pub fn search_query(&self) -> &str {
        self.search_input.get_value()
    }

    pub fn set_sort_mode(&mut self, sort_mode: SortMode) {
        self.sort_mode = sort_mode;
        self.refilter();
    }

    pub fn set_name_filter(&mut self, name_filter: NameFilter) {
        self.name_filter = name_filter;
        self.refilter();
    }

    /// Replaces the sessions; keeps a selection the user moved, else selects the first row.
    pub fn set_sessions(&mut self, sessions: Vec<SessionInfo>, show_cwd: bool) {
        let selected_path = if self.selection_touched { self.selected_session_path() } else { None };
        self.remember_selection();
        self.all_sessions = sessions;
        self.show_cwd = show_cwd;
        self.refilter();
        if !self.selection_touched {
            self.selected_index = 0;
        } else if let Some(path) = selected_path
            && let Some(index) = self.filtered.iter().position(|node| node.session.path == path)
        {
            self.selected_index = index;
        }
    }

    /// Keep the row under the cursor as the anchor for the next filter change.
    fn remember_selection(&mut self) {
        if let Some(path) = self.selected_session_path() {
            self.last_selected_path = Some(path);
        }
    }

    fn refilter(&mut self) {
        let query = self.search_input.get_value().to_string();
        self.filter_sessions(&query);
    }

    fn filter_sessions(&mut self, query: &str) {
        let named: Vec<SessionInfo> = if self.name_filter == NameFilter::All {
            self.all_sessions.clone()
        } else {
            filter_and_sort_sessions(&self.all_sessions, "", SortMode::Recent, NameFilter::Named)
        };
        self.filtered = if self.sort_mode == SortMode::Threaded && query.trim().is_empty() {
            threaded_sessions(&named)
        } else {
            filter_and_sort_sessions(&named, query, self.sort_mode, NameFilter::All).into_iter().map(flat).collect()
        };
        // Stay on the session the user was on: deleting a search character must not scroll to the top.
        let anchored = self
            .last_selected_path
            .as_ref()
            .and_then(|path| self.filtered.iter().position(|node| node.session.path == *path));
        self.selected_index =
            anchored.unwrap_or_else(|| self.selected_index.min(self.filtered.len().saturating_sub(1)));
        self.remember_selection();
    }

    fn set_confirming_delete_path(&mut self, path: Option<PathBuf>) {
        self.confirming_delete_path = path.clone();
        if let Some(callback) = self.on_delete_confirmation_change.as_mut() {
            callback(path);
        }
    }

    fn start_delete_confirmation_for_selected_session(&mut self) {
        let Some(path) = self.selected_session_path() else { return };
        if self.is_current_session_path(&path) {
            if let Some(on_error) = self.on_error.as_mut() {
                on_error("Cannot delete the currently active session".to_string());
            }
            return;
        }
        if self.live_status.as_ref().is_some_and(|snapshot| snapshot().contains_key(&path)) {
            if let Some(on_error) = self.on_error.as_mut() {
                on_error("Cannot delete a running session; stop it with /multi-session first".to_string());
            }
            return;
        }
        self.set_confirming_delete_path(Some(path));
    }

    fn is_current_session_path(&self, path: &Path) -> bool {
        let Some(current) = self.current_session_canonical_path.as_deref() else { return false };
        if let Some(matches) = self.current_path_cache.borrow().get(path) {
            return *matches;
        }
        let matches = canonicalize(path) == current;
        self.current_path_cache.borrow_mut().insert(path.to_path_buf(), matches);
        matches
    }

    fn empty_message(&self) -> String {
        if self.name_filter == NameFilter::Named {
            let toggle = key_text("app.session.toggleNamedFilter");
            if self.show_cwd {
                format!("  No named sessions found. Press {toggle} to show all.")
            } else {
                format!("  No named sessions in current folder. Press {toggle} to show all, or Tab to view all.")
            }
        } else if self.show_cwd {
            "  No sessions found".to_string()
        } else {
            "  No sessions in current folder. Press Tab to view all.".to_string()
        }
    }

    fn render_row(&self, index: usize, width: usize, now: i64, activity: Option<&String>) -> ListRow {
        let theme = theme();
        let node = &self.filtered[index];
        let session = &node.session;
        let selected = index == self.selected_index;
        let confirming = self.confirming_delete_path.as_deref() == Some(session.path.as_path());
        let prefix = tree_prefix(node);
        let has_name = session.name.as_deref().is_some_and(|name| !name.is_empty());
        let normalized: String =
            session.display_name().chars().map(|ch| if ch.is_ascii_control() { ' ' } else { ch }).collect();
        let mut right = format!("{} {}", session.message_count, format_session_age(session.modified, now));
        if self.show_cwd && !session.cwd.is_empty() {
            right = format!("{} {right}", shorten_path(&session.cwd));
        }
        if self.show_path {
            right = format!("{} {right}", shorten_path(&session.path.display().to_string()));
        }
        let cursor = if selected { theme.fg(ThemeColor::Accent, "› ") } else { "  ".to_string() };
        let spinner = activity.map_or_else(String::new, |_| {
            let frame = self.live_spinner.as_ref().map_or_else(
                || theme.fg(ThemeColor::Success, Loader::FIRST_FRAME),
                |spinner| spinner.rendered_indicator(),
            );
            format!("{frame} ")
        });
        if let Some(activity) = activity {
            right = format!("{} {right}", theme.fg(ThemeColor::Muted, activity));
        }
        let available = width.saturating_sub(
            visible_width(&cursor) + visible_width(&spinner) + visible_width(&prefix) + visible_width(&right) + 2,
        );
        let truncated = truncate_to_width_with(normalized.trim(), available.max(10), "…", false);
        let color = if confirming {
            Some(ThemeColor::Error)
        } else if self.is_current_session_path(&session.path) {
            Some(ThemeColor::Accent)
        } else if has_name {
            Some(ThemeColor::Warning)
        } else {
            None
        };
        let style_message = |text: &str| {
            let message = color.map(|color| theme.fg(color, text)).unwrap_or_else(|| text.to_string());
            if selected { theme.bold(&message) } else { message }
        };
        let row_prefix = cursor + &spinner + &theme.fg(ThemeColor::Dim, &prefix);
        let left = row_prefix.clone() + &style_message(&truncated);
        let spacing = (width as i64 - visible_width(&left) as i64 - visible_width(&right) as i64).max(1) as usize;
        let right = theme.fg(if confirming { ThemeColor::Error } else { ThemeColor::Dim }, &right);
        let mut line = format!("{left}{}{right}", " ".repeat(spacing));
        if selected {
            line = theme.bg(ThemeBg::SelectedBg, &line);
        }
        let content = format!("{}  {right}", style_message(normalized.trim()));
        let content = if selected { theme.bg(ThemeBg::SelectedBg, &content) } else { content };
        ListRow::new(row_prefix, content).with_truncated(truncate_to_width(&line, width))
    }

    fn pass_to_search(&mut self, data: &str) {
        let before = self.search_input.get_value().to_owned();
        self.search_input.handle_input(data);
        if self.submitted.replace(false) {
            let selected = self.selected_session_path();
            if let (Some(path), Some(on_select)) = (selected, self.on_select.as_mut()) {
                on_select(path);
            }
        }
        if self.search_input.get_value() != before {
            self.refilter();
        }
    }

    fn call(callback: &mut Callback) {
        if let Some(callback) = callback.as_mut() {
            callback();
        }
    }
}

impl Component for SessionList {
    fn render(&mut self, width: usize) -> Vec<String> {
        let mut lines = self.search_input.render(width);
        lines.push(String::new());
        if self.filtered.is_empty() {
            self.live_spinner = None;
            let message = truncate_to_width_with(&self.empty_message(), width, "…", false);
            lines.push(theme().fg(ThemeColor::Muted, &message));
            return lines;
        }
        let len = self.filtered.len();
        let now = now_millis();
        // Even wrapped rows occupy at least one line, so farther rows cannot be visible.
        let first = self.selected_index.saturating_sub(self.max_visible.saturating_sub(1));
        let last = (self.selected_index + self.max_visible).min(len);
        let live = self.live_status.as_ref().map(|snapshot| snapshot());
        let status = |index: usize| live.as_ref()?.get(&self.filtered[index].session.path);
        if (first..last).any(|index| status(index).is_some()) {
            if let Some(factory) = &self.live_spinner_factory {
                self.live_spinner.get_or_insert_with(|| factory());
            }
        } else {
            self.live_spinner = None;
        }
        let rows: Vec<ListRow> = (first..last).map(|index| self.render_row(index, width, now, status(index))).collect();
        let rendered = self.overflow.render(&rows, self.selected_index - first, self.max_visible, width);
        let (start, end) = (first + rendered.range.start, first + rendered.range.end);
        lines.extend(rendered.lines);
        if start > 0 || end < len {
            let scroll = format!("  ({}/{len})", self.selected_index + 1);
            lines.push(theme().fg(ThemeColor::Muted, &truncate_to_width_with(&scroll, width, "", false)));
        }
        lines
    }

    fn handle_input(&mut self, data: &str) {
        let kb = get_keybindings();
        if let Some(path) = self.confirming_delete_path.clone() {
            if kb.matches(data, "tui.select.confirm") {
                self.set_confirming_delete_path(None);
                if let Some(on_delete) = self.on_delete_session.as_mut() {
                    on_delete(path);
                }
            } else if kb.matches(data, "tui.select.cancel") {
                self.set_confirming_delete_path(None);
            }
            return;
        }
        if kb.matches(data, "tui.input.tab") {
            return Self::call(&mut self.on_toggle_scope);
        }
        if kb.matches(data, "app.session.toggleSort") {
            return Self::call(&mut self.on_toggle_sort);
        }
        if kb.matches(data, "app.session.toggleNamedFilter") {
            return Self::call(&mut self.on_toggle_name_filter);
        }
        if kb.matches(data, "app.session.togglePath") {
            self.show_path = !self.show_path;
            if let Some(on_toggle_path) = self.on_toggle_path.as_mut() {
                on_toggle_path(self.show_path);
            }
            return;
        }
        if kb.matches(data, "app.session.delete") {
            return self.start_delete_confirmation_for_selected_session();
        }
        if kb.matches(data, "app.session.rename") {
            let selected = self.selected_session_path();
            if let (Some(path), Some(on_rename)) = (selected, self.on_rename_session.as_mut()) {
                on_rename(path);
            }
            return;
        }
        // Ctrl+Backspace deletes only with an empty query; otherwise the input gets it.
        if kb.matches(data, "app.session.deleteNoninvasive") {
            if self.search_input.get_value().is_empty() {
                self.start_delete_confirmation_for_selected_session();
            } else {
                self.pass_to_search(data);
            }
            return;
        }
        self.selection_touched = true;
        let last = self.filtered.len().saturating_sub(1);
        if kb.matches(data, "tui.select.up") {
            self.selected_index = self.selected_index.saturating_sub(1);
        } else if kb.matches(data, "tui.select.down") {
            self.selected_index = (self.selected_index + 1).min(last);
        } else if kb.matches(data, "tui.select.pageUp") {
            self.selected_index = self.selected_index.saturating_sub(self.max_visible);
        } else if kb.matches(data, "tui.select.pageDown") {
            self.selected_index = (self.selected_index + self.max_visible).min(last);
        }
        self.remember_selection();
        if kb.matches(data, "tui.select.confirm") {
            let selected = self.selected_session_path();
            if let (Some(path), Some(on_select)) = (selected, self.on_select.as_mut()) {
                on_select(path);
            }
        } else if kb.matches(data, "tui.select.cancel") {
            Self::call(&mut self.on_cancel);
        } else {
            self.pass_to_search(data);
        }
    }

    fn handles_input(&self) -> bool {
        true
    }

    fn is_focusable(&self) -> bool {
        true
    }

    fn set_focused(&mut self, focused: bool) {
        self.search_input.focused = focused;
    }
}
