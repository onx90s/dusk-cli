//! The `/swarm board` panel: agents, posts, and the focused message. Plain words, nothing else.

use std::cell::RefCell;
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::time::Duration;

use pi_tui::utils::{truncate_to_width_with, wrap_text_with_ansi};
use pi_tui::{
    Component, MouseResponse, Tui, TuiMouseButton, TuiMouseEvent, TuiMouseEventResult, TuiMouseEventType,
    get_keybindings,
};

use super::mode::InteractiveMode;
use super::selector::SelectorDone;
use crate::agent_session::AgentSession;
use crate::agent_session::swarm::{MemberState, MemberView, PostView};
use crate::theme::{ThemeColor, theme};

const REFRESH_INTERVAL: Duration = Duration::from_millis(400);
const AGENTS_WIDTH: usize = 26;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Pane {
    Agents,
    Posts,
}

pub(super) struct SwarmBoard {
    session: Arc<AgentSession>,
    tui: pi_tui::tui::WeakTui,
    done: SelectorDone,
    pane: Pane,
    posts: Vec<PostView>,
    members: Vec<MemberView>,
    title: String,
    selected: usize,
    agent: usize,
    live: bool,
    message: bool,
    detail: Vec<String>,
    detail_title: String,
    scroll: usize,
    refresh: Option<tokio::task::AbortHandle>,
}

impl SwarmBoard {
    pub(super) fn new(
        _mode: Weak<InteractiveMode>,
        session: Arc<AgentSession>,
        tui: &Tui,
        done: SelectorDone,
    ) -> Rc<RefCell<Self>> {
        let panel = Rc::new(RefCell::new(Self {
            session,
            tui: tui.downgrade(),
            done,
            pane: Pane::Posts,
            posts: Vec::new(),
            members: Vec::new(),
            title: String::new(),
            selected: 0,
            agent: 0,
            live: true,
            message: true,
            detail: Vec::new(),
            detail_title: String::new(),
            scroll: 0,
            refresh: None,
        }));
        let weak = Rc::downgrade(&panel);
        let refresh_tui = tui.downgrade();
        let task = tokio::task::spawn_local(async move {
            let mut tick = tokio::time::interval(REFRESH_INTERVAL);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tick.tick().await;
                let (Some(panel), Some(tui)) = (weak.upgrade(), refresh_tui.upgrade()) else { break };
                if let Ok(mut panel) = panel.try_borrow_mut() {
                    panel.refresh();
                }
                tui.request_render(false);
            }
        });
        panel.borrow_mut().refresh();
        panel.borrow_mut().refresh = Some(task.abort_handle());
        panel
    }

    fn refresh(&mut self) {
        let Some(snapshot) = self.session.swarm_snapshot() else { return };
        self.title.clone_from(&snapshot.title);
        self.members = snapshot.members.clone();
        let selected_seq = self.posts.get(self.selected).map(|post| post.seq);
        self.posts = self.session.swarm_posts(400, None);
        if self.live {
            self.selected = self.posts.len().saturating_sub(1);
        } else if let Some(seq) = selected_seq
            && let Some(index) = self.posts.iter().position(|post| post.seq == seq)
        {
            self.selected = index;
        }
        self.selected = self.selected.min(self.posts.len().saturating_sub(1));
        self.agent = self.agent.min(self.members.len().saturating_sub(1));
    }

    fn selected_post(&self) -> Option<&PostView> {
        self.posts.get(self.selected)
    }

    fn selected_agent(&self) -> Option<&MemberView> {
        self.members.get(self.agent)
    }

    fn move_post(&mut self, delta: i32) {
        if self.posts.is_empty() {
            return;
        }
        self.live = false;
        self.selected = (self.selected as i32 + delta).clamp(0, self.posts.len() as i32 - 1) as usize;
    }

    fn move_agent(&mut self, delta: i32) {
        if self.members.is_empty() {
            return;
        }
        self.agent = (self.agent as i32 + delta).clamp(0, self.members.len() as i32 - 1) as usize;
    }

    fn open_agent(&mut self) {
        let Some(member) = self.selected_agent() else { return };
        let (name, word) = (member.name.clone(), state_word(member));
        self.detail = self.session.swarm_member_log(&name);
        self.detail_title = format!("@{name} · {word}");
        self.message = true;
        self.scroll = 0;
    }

    fn counts(&self) -> (usize, usize, usize) {
        let working = self.members.iter().filter(|member| member.state == MemberState::Active).count();
        let waiting = self.members.iter().filter(|member| member.state == MemberState::Waiting).count();
        let done = self.members.iter().filter(|member| state_word(member) == "done").count();
        (working, waiting, done)
    }

    fn render_header(&self, width: usize) -> String {
        let (working, waiting, done) = self.counts();
        let right = format!("{working} working · {waiting} waiting · {done} done · {} posts", self.posts.len());
        let title = truncate_to_width_with(&self.title, width.saturating_sub(right.chars().count() + 10), "…", false);
        let pad = width.saturating_sub(title.chars().count() + right.chars().count() + 4);
        let line = format!(" swarm — {title}{}{right} ", " ".repeat(pad));
        theme().fg(ThemeColor::BorderAccent, &truncate_to_width_with(&line, width, "…", true))
    }

    fn render_agents(&self, width: usize, lines: usize) -> Vec<String> {
        let mut out = vec![theme().fg(ThemeColor::Muted, &truncate_to_width_with(" AGENTS", width, "", true))];
        for (index, member) in self.members.iter().enumerate() {
            if out.len() >= lines {
                break;
            }
            let marker = if self.pane == Pane::Agents && index == self.agent { "›" } else { " " };
            let name =
                truncate_to_width_with(&format!("{marker}@{:<12}", member.name), width.saturating_sub(9), "…", true);
            let word = state_word(member);
            let styled = match word {
                "working" => theme().fg(ThemeColor::Success, word),
                "done" => theme().fg(ThemeColor::Muted, word),
                "removed" => theme().fg(ThemeColor::Error, word),
                _ => theme().fg(ThemeColor::Muted, word),
            };
            out.push(format!("{name} {styled}"));
        }
        while out.len() < lines {
            out.push(String::new());
        }
        out
    }

    fn render_posts(&self, width: usize, lines: usize) -> Vec<String> {
        if self.posts.is_empty() {
            let mut out = vec![theme().fg(ThemeColor::Muted, " waiting for the first post")];
            out.resize(lines, String::new());
            return out;
        }
        let mut rendered: Vec<Vec<String>> = Vec::new();
        for (index, post) in self.posts.iter().enumerate() {
            let selected = index == self.selected;
            let head = format!(
                "{}#{:<3} {:<12} {}",
                if selected { "›" } else { " " },
                post.seq,
                truncate_to_width_with(&post.from, 12, "…", false),
                post.kind.label()
            );
            let head =
                if selected { theme().fg(ThemeColor::Accent, &head) } else { theme().fg(ThemeColor::Muted, &head) };
            let mut block = vec![truncate_to_width_with(&head, width, "…", false)];
            let body = if selected && !self.message { post.text.clone() } else { first_line(&post.text) };
            for line in wrap_text_with_ansi(&body, width.saturating_sub(2)) {
                block.push(format!("  {line}"));
            }
            rendered.push(block);
        }
        let mut out: Vec<String> = Vec::new();
        let start = if self.live { rendered.len().saturating_sub(1) } else { self.selected };
        let mut index = start;
        while index < rendered.len() && out.len() < lines {
            out.extend(rendered[index].iter().cloned());
            index += 1;
        }
        out.truncate(lines);
        while out.len() < lines {
            out.push(String::new());
        }
        out
    }

    fn render_message(&self, width: usize, lines: usize) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        if !self.detail.is_empty() {
            out.push(
                theme().fg(
                    ThemeColor::Muted,
                    &truncate_to_width_with(&format!(" {}", self.detail_title), width, "…", true),
                ),
            );
            let start = self.scroll.min(self.detail.len().saturating_sub(1));
            for line in &self.detail[start..] {
                for wrapped in wrap_text_with_ansi(line, width.saturating_sub(2)) {
                    out.push(format!(" {wrapped}"));
                }
                if out.len() >= lines {
                    break;
                }
            }
        } else if let Some(member) = self.selected_agent().filter(|_| self.pane == Pane::Agents) {
            out.push(theme().fg(
                ThemeColor::Muted,
                &truncate_to_width_with(&format!(" @{} · {}", member.name, state_word(member)), width, "…", true),
            ));
            out.push(format!(" owns: {}", if member.owns.trim().is_empty() { "-" } else { member.owns.trim() }));
            out.push(format!(
                " done when: {}",
                if member.done_when.trim().is_empty() { "-" } else { member.done_when.trim() }
            ));
            let working = member
                .turn_started
                .map(|started| format!(" · this turn {}s", started.elapsed().as_secs()))
                .unwrap_or_default();
            out.push(format!(
                " {} turns{working} · last post {}",
                member.turns,
                member.last_post.map_or_else(|| "-".into(), |seq| format!("#{seq}"))
            ));
        } else if let Some(post) = self.selected_post() {
            out.push(theme().fg(
                ThemeColor::Muted,
                &truncate_to_width_with(
                    &format!(" #{} {} · {} · {}", post.seq, post.from, post.kind.label(), post.time),
                    width,
                    "…",
                    true,
                ),
            ));
            for wrapped in wrap_text_with_ansi(&post.text, width.saturating_sub(2)) {
                out.push(format!(" {wrapped}"));
                if out.len() >= lines {
                    break;
                }
            }
        }
        out.truncate(lines);
        while out.len() < lines {
            out.push(String::new());
        }
        out
    }
}

/// The three states in plain words: a worker whose front passed reads as done.
fn state_word(member: &MemberView) -> &'static str {
    match member.state {
        MemberState::Active => "working",
        MemberState::Waiting => "waiting",
        MemberState::Killed
            if matches!(member.killed_reason.as_deref(), Some("front verified") | Some("the swarm finished")) =>
        {
            "done"
        }
        MemberState::Killed => "removed",
    }
}

fn first_line(text: &str) -> String {
    let line = text.lines().find(|line| !line.trim().is_empty()).unwrap_or("").trim();
    if line.chars().count() > 120 {
        format!("{}…", line.chars().take(120).collect::<String>())
    } else {
        line.to_string()
    }
}

impl Component for SwarmBoard {
    fn render(&mut self, width: usize) -> Vec<String> {
        if width == 0 {
            return Vec::new();
        }
        let rows = self.tui.upgrade().map_or(30, |tui| tui.terminal().borrow().rows());
        let message_rows = if self.message { 6 } else { 0 };
        let body_rows = rows.saturating_sub(3 + message_rows).max(4);
        let mut out = vec![self.render_header(width), String::new()];
        let agents_width = AGENTS_WIDTH.min(width.saturating_sub(24));
        let agents = self.render_agents(agents_width, body_rows);
        let posts = self.render_posts(width.saturating_sub(agents_width + 1), body_rows);
        for index in 0..body_rows {
            out.push(format!(
                "{} {}",
                agents.get(index).cloned().unwrap_or_default(),
                posts.get(index).cloned().unwrap_or_default()
            ));
        }
        if self.message {
            out.push(String::new());
            out.extend(self.render_message(width, message_rows - 1));
        }
        out.push(theme().fg(
            ThemeColor::Muted,
            &truncate_to_width_with(
                " j/k move · enter message · tab agents/posts · f live · o open agent · q close",
                width,
                "…",
                true,
            ),
        ));
        out.truncate(rows);
        out
    }

    fn handle_input(&mut self, data: &str) {
        let kb = get_keybindings();
        let up = kb.matches(data, "tui.select.up") || data == "k";
        let down = kb.matches(data, "tui.select.down") || data == "j";
        // A pty may coalesce "\x1b\x1b" into one event; each Esc is one step back.
        let escapes = if !data.is_empty() && data.chars().all(|c| c == '\x1b') { data.chars().count() } else { 0 };
        let back = kb.matches(data, "tui.select.cancel") || escapes > 0 || data == "q";
        match data {
            "\t" => {
                self.pane = match self.pane {
                    Pane::Posts => Pane::Agents,
                    Pane::Agents => Pane::Posts,
                };
                return;
            }
            "\r" | "\n" => {
                if self.pane == Pane::Agents {
                    self.open_agent();
                } else {
                    self.message = !self.message;
                    self.detail.clear();
                }
                return;
            }
            " " => {
                self.message = !self.message;
                self.detail.clear();
                return;
            }
            "f" => {
                self.live = !self.live;
                if self.live {
                    self.selected = self.posts.len().saturating_sub(1);
                }
                return;
            }
            "g" => {
                self.live = false;
                self.selected = 0;
                return;
            }
            "G" => {
                self.live = false;
                self.selected = self.posts.len().saturating_sub(1);
                return;
            }
            "o" => {
                self.open_agent();
                return;
            }
            _ => {}
        }
        if up || down {
            if self.message && self.pane == Pane::Agents && !self.detail.is_empty() {
                if up {
                    self.scroll = self.scroll.saturating_sub(1);
                } else {
                    self.scroll = (self.scroll + 1).min(self.detail.len().saturating_sub(1));
                }
                return;
            }
            match self.pane {
                Pane::Agents => self.move_agent(if up { -1 } else { 1 }),
                Pane::Posts => self.move_post(if up { -1 } else { 1 }),
            }
            return;
        }
        if back {
            for _ in 0..escapes.max(1) {
                if self.message && self.detail.is_empty() {
                    self.message = false;
                } else {
                    (self.done)();
                    return;
                }
            }
        }
    }

    fn handle_mouse(&mut self, event: &TuiMouseEvent) -> Option<MouseResponse> {
        if event.kind == TuiMouseEventType::Wheel {
            let delta = event.wheel_delta.unwrap_or(1);
            match self.pane {
                Pane::Agents => self.move_agent(delta),
                Pane::Posts => self.move_post(-delta),
            }
        } else if event.kind == TuiMouseEventType::Click && event.button == TuiMouseButton::Left {
            if self.pane == Pane::Posts {
                let index = usize::try_from(event.y).ok()?.checked_sub(3)?;
                if index < self.posts.len() {
                    self.selected = index;
                    self.live = false;
                }
            }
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

    fn invalidate(&mut self) {}
}

impl Drop for SwarmBoard {
    fn drop(&mut self) {
        if let Some(refresh) = &self.refresh {
            refresh.abort();
        }
    }
}
