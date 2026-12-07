//! `/swarm`: start the swarm, the live status row, and the board panel.

use std::rc::Rc;

use pi_tui::program_status::BlockedKind;
use pi_tui::{ComponentRef, Markdown, component};

use super::mode::InteractiveMode;

/// The close hook of the board panel, shared with its `done` callback.
type BoardClose = Rc<std::cell::RefCell<Option<Rc<dyn Fn()>>>>;
use super::swarm_board::SwarmBoard;
use crate::agent_session::swarm::{MemberState, SwarmSnapshot, format_elapsed};
use crate::theme::{ThemeColor, theme};

impl InteractiveMode {
    /// `/swarm <task>`, `/swarm board`, `/swarm status`, `/swarm stop`, `/swarm kill <name>`.
    pub(super) fn handle_swarm_command(&self, args: Option<&str>) {
        let Some(args) = args.map(str::trim).filter(|args| !args.is_empty()) else {
            self.show_swarm_usage();
            return;
        };
        let (verb, rest) = args.split_once(char::is_whitespace).unwrap_or((args, ""));
        match (verb, rest.trim()) {
            ("board", _) => self.open_swarm_board(),
            ("help", _) => self.show_swarm_usage(),
            ("stop", _) => match self.session().swarm_stop() {
                Ok(()) => {
                    self.show_status("Swarm stopped");
                    self.update_swarm_status();
                }
                Err(error) => self.show_error(&format!("{error:#}")),
            },
            ("status", _) => self.show_swarm_status(),
            ("kill", name) if !name.is_empty() => match self.session().swarm_kill(name) {
                Ok(()) => self.show_status(&format!("@{name} killed")),
                Err(error) => self.show_error(&format!("{error:#}")),
            },
            ("kill", _) => self.show_error("Usage: /swarm kill <name>"),
            _ => self.start_swarm(args),
        }
    }

    fn show_swarm_usage(&self) {
        self.show_status("/swarm <task> · /swarm board (alt+s) · /swarm status · /swarm stop · /swarm kill <name>");
    }

    fn start_swarm(&self, task: &str) {
        let session = self.session();
        match session.start_swarm(task) {
            Ok(_) => {
                self.show_status("swarm started · running in the background · alt+s board");
                self.begin_swarm_watch();
                self.update_swarm_status();
            }
            Err(error) => self.show_error(&format!("{error:#}")),
        }
    }

    fn show_swarm_status(&self) {
        let Some(snapshot) = self.session().swarm_snapshot() else {
            self.show_error("No swarm is running in this conversation");
            return;
        };
        let mut body = format!("**{}** · {} · {} posts\n\n", snapshot.title, snapshot.phase, snapshot.post_count);
        for member in &snapshot.members {
            body.push_str(&format!(
                "- `@{}` {} · {} turns{}\n",
                member.name,
                member.state.as_str(),
                member.turns,
                member.killed_reason.as_ref().map(|reason| format!(" · {reason}")).unwrap_or_default()
            ));
        }
        body.push_str("\n`/swarm board` for the posts.");
        self.add_markdown(&body);
    }

    /// Reload the status row from the session; prints the final report once.
    pub(super) fn update_swarm_status(&self) {
        let Some(snapshot) = self.session().swarm_snapshot() else {
            self.clear_swarm_row();
            return;
        };
        // The report is shown after the plan, so either marker means the plan is already out.
        let announced = self
            .state
            .borrow()
            .swarm_report_shown
            .as_deref()
            .is_some_and(|shown| shown == snapshot.id || shown.strip_prefix("plan:") == Some(snapshot.id.as_str()));
        if !announced && let Some(plan) = &snapshot.announce {
            self.state.borrow_mut().swarm_report_shown = Some(format!("plan:{}", snapshot.id));
            self.add_markdown(&SwarmPlan::render(&snapshot, plan));
        }
        if snapshot.finished {
            let already = self.state.borrow().swarm_report_shown.as_deref() == Some(snapshot.id.as_str());
            if !already {
                self.state.borrow_mut().swarm_report_shown = Some(snapshot.id.clone());
                if let Some(report) = &snapshot.report {
                    self.add_markdown(&SwarmReport::render(&snapshot, report));
                }
            }
            self.clear_swarm_row();
            self.stop_swarm_watch();
            return;
        }
        let line = swarm_row_text(&snapshot);
        let mut row = self.ui.swarm.borrow_mut();
        row.clear();
        row.add_child(component(super::components::ThemedText::new(
            move || theme().fg(ThemeColor::Muted, &line),
            1,
            0,
        )));
        drop(row);
        self.request_render();
    }

    fn clear_swarm_row(&self) {
        let mut row = self.ui.swarm.borrow_mut();
        if row.children.is_empty() {
            return;
        }
        row.clear();
        drop(row);
        self.request_render();
    }

    /// Refresh the status row while a swarm runs, and stop once it finished.
    pub(super) fn begin_swarm_watch(&self) {
        if self.state.borrow().swarm_watch.is_some() {
            return;
        }
        let weak = self.weak.clone();
        let task = tokio::task::spawn_local(async move {
            let mut tick = tokio::time::interval(std::time::Duration::from_millis(500));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tick.tick().await;
                let Some(mode) = weak.upgrade() else { break };
                mode.update_swarm_status();
                if mode.state.borrow().swarm_watch.is_none() {
                    break;
                }
            }
        });
        self.state.borrow_mut().swarm_watch = Some(task.abort_handle());
    }

    fn stop_swarm_watch(&self) {
        if let Some(watch) = self.state.borrow_mut().swarm_watch.take() {
            watch.abort();
        }
    }

    pub(super) fn open_swarm_board(&self) {
        if self.session().swarm_snapshot().is_none() {
            self.show_error("No swarm is running in this conversation. Start one with /swarm <task>");
            return;
        }
        let close_slot: BoardClose = BoardClose::default();
        let done_slot = close_slot.clone();
        let done: Rc<dyn Fn()> = Rc::new(move || {
            if let Some(close) = done_slot.borrow().as_ref() {
                close();
            }
        });
        let panel = SwarmBoard::new(self.weak.clone(), self.session(), &self.tui(), done);
        let view: ComponentRef = panel;
        let close = self.mount_view_blocked(view, Some((BlockedKind::Question, "Swarm board".to_string())));
        *close_slot.borrow_mut() = Some(close);
    }

    /// A plain Markdown block in the transcript, without the bordered card.
    fn add_markdown(&self, markdown: &str) {
        self.add_spacer();
        let options = self.render_options();
        let view = Markdown::new(markdown, 1, 1, options.markdown_theme, None, Default::default());
        self.add_to_chat(component(view));
        self.request_render();
    }

    /// A prompt typed while a swarm runs goes to the coordinator, or to `@name`.
    pub(super) fn deliver_to_swarm(&self, text: &str) -> bool {
        if !self.session().swarm_is_active() {
            return false;
        }
        match self.session().swarm_deliver(text) {
            Ok(target) => {
                let label = if target == "coordinator" { "@coordinator".to_string() } else { format!("@{target}") };
                self.show_status(&format!("Sent to {label}"));
                self.update_swarm_status();
                true
            }
            Err(error) => {
                self.show_error(&format!("{error:#}"));
                true
            }
        }
    }
}

/// The live row under the prompt: the swarm's agents and their states, nothing else.
fn swarm_row_text(snapshot: &SwarmSnapshot) -> String {
    let mut line = String::from("swarm");
    let shown = snapshot.members.iter().take(6);
    for member in shown {
        let word = if member.state == MemberState::Killed && member.killed_reason.as_deref() == Some("front verified") {
            "done"
        } else {
            member.state.as_str()
        };
        line.push_str(&format!(" · @{} {word}", member.name));
    }
    if snapshot.members.len() > 6 {
        line.push_str(&format!(" · +{}", snapshot.members.len() - 6));
    }
    let working =
        snapshot.members.iter().find(|member| member.state == MemberState::Active && !member.working_on.is_empty());
    if let Some(member) = working {
        line.push_str(&format!(" · @{} {}", member.name, truncate(&member.working_on, 32)));
    }
    line.push_str(&format!(" · {} posts · alt+s", snapshot.post_count));
    line
}

fn truncate(text: &str, max: usize) -> String {
    let flat = text.replace('\n', " ");
    if flat.chars().count() <= max { flat } else { format!("{}…", flat.chars().take(max).collect::<String>()) }
}

struct SwarmReport;

struct SwarmPlan;

impl SwarmPlan {
    /// What the coordinator says when it starts: the pieces, the agents and the board hint.
    fn render(snapshot: &SwarmSnapshot, plan: &str) -> String {
        let agents: Vec<String> =
            snapshot.members.iter().map(|member| format!("`@{}` {}", member.name, member.role.label())).collect();
        format!(
            "**Swarm started** — {} agents, {} pieces\n\n{}\n\n{}

Press `alt+s` to watch the board.",
            snapshot.members.len(),
            snapshot.members.iter().filter(|member| member.role == crate::agent_session::swarm::Role::Worker).count(),
            plan.trim(),
            agents.join(" · ")
        )
    }
}

impl SwarmReport {
    fn render(snapshot: &SwarmSnapshot, report: &str) -> String {
        let mut card = format!(
            "**Swarm finished** — {} agents · {}\n\n{}",
            snapshot.members.len(),
            format_elapsed(snapshot.elapsed_ms),
            report.trim()
        );
        if !snapshot.errors.is_empty() {
            card.push_str("\n\nErrors:\n");
            for error in &snapshot.errors {
                card.push_str(&format!("- {error}\n"));
            }
        }
        card
    }
}
