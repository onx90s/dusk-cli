//! Session-scoped `/goal` state and bounded continuation in the interactive CLI.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{Context, bail, ensure};
use pi_agent::{AgentTool, AgentToolResult, ToolExposure, ToolUpdateCallback};
use pi_ai::{Message, StopReason};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use super::mode::InteractiveMode;
use crate::agent_session::{AgentSession, ToolSource};
use crate::session::EntryData;
use crate::theme::{ThemeColor, theme};

const ENTRY: &str = "dusk-goal";
const REPORT_TOOL: &str = "dusk_goal_report";
const ROUND_LIMIT: u8 = 8;
const MAX_OBJECTIVE_BYTES: usize = 8192;
const MAX_EVIDENCE_CHARS: usize = 2048;
const VERIFY_TIMEOUT: Duration = Duration::from_secs(300);
/// Failed checks that send the goal back to work before it is blocked.
const VERIFY_RETRIES: u8 = 2;
/// Lines of a failed check's output the next round sees.
const FEEDBACK_LINES: usize = 40;
/// Tools whose success counts as a change to the workspace.
const EDIT_TOOLS: [&str; 3] = ["edit", "write", "apply_patch"];

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
enum Status {
    Active,
    Paused,
    Complete,
    Blocked,
    Limited,
}

impl Status {
    fn label(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Paused => "paused",
            Self::Complete => "complete",
            Self::Blocked => "blocked",
            Self::Limited => "budget reached",
        }
    }

    fn display(self) -> (&'static str, ThemeColor) {
        match self {
            Self::Active => ("Active", ThemeColor::Accent),
            Self::Paused => ("Paused", ThemeColor::Warning),
            Self::Complete => ("Complete", ThemeColor::Success),
            Self::Blocked => ("Blocked", ThemeColor::Error),
            Self::Limited => ("Budget reached", ThemeColor::Warning),
        }
    }
}

#[derive(Debug, Deserialize, Serialize)]
struct Goal {
    objective: String,
    status: Status,
    rounds: u8,
    token_budget: Option<u64>,
    tokens: u64,
    note: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    verifier: Option<String>,
    /// Failed checks since the last start or resume.
    #[serde(default)]
    verify_failures: u8,
    /// The tail of the last failed check, for the next round.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    feedback: Option<String>,
}

impl Goal {
    fn load(session: &AgentSession) -> anyhow::Result<Option<Self>> {
        let manager = session.session_manager();
        for entry in manager.entries().iter().rev() {
            if let EntryData::Custom { custom_type, data } = entry.data()
                && custom_type == ENTRY
            {
                return data.as_ref().map(Self::deserialize).transpose().context("Invalid saved goal");
            }
        }
        Ok(None)
    }

    fn save(session: &AgentSession, goal: Option<&Self>) -> anyhow::Result<()> {
        let data = goal.map(serde_json::to_value).transpose()?;
        session.session_manager().append_custom_entry(ENTRY, data).context("Could not save goal")?;
        Ok(())
    }

    fn update(&mut self, status: Status, note: impl Into<String>) {
        self.status = status;
        self.note = Some(note.into());
    }

    fn budget_reached(&self) -> bool {
        self.rounds >= ROUND_LIMIT || self.token_budget.is_some_and(|limit| self.tokens >= limit)
    }

    /// The round prompt. `brief` repeats the objective: in the first round of a worker and
    /// after a compaction; later rounds get a short update, as the objective is already in context.
    fn instructions(&self, brief: bool) -> String {
        let round = self.rounds.saturating_add(1);
        let budget = self
            .token_budget
            .map_or_else(String::new, |limit| format!(" Token budget left: {}.", limit.saturating_sub(self.tokens)));
        let check = self.verifier.as_deref().map_or_else(String::new, |command| {
            format!(" Completion is verified by running `{command}`; run it yourself before reporting complete.")
        });
        let mut text = if brief {
            format!(
                "<goal>\n{}\n</goal>\n\nWork toward this user-defined goal within the existing tool and approval rules. \
                 Round {round} of {ROUND_LIMIT}.{budget}{check}",
                self.objective
            )
        } else {
            let last = self.note.as_deref().map_or_else(String::new, |note| format!(" Last report: {note}"));
            format!("Continue the goal in <goal> above. Round {round} of {ROUND_LIMIT}.{budget}{check}{last}")
        };
        if let Some(feedback) = &self.feedback {
            text.push_str(&format!("\n\nThe completion check failed. Last lines of its output:\n```\n{feedback}\n```"));
        }
        text.push_str(&format!(
            "\n\nKeep working in this round until the goal is verified or you are blocked; do not stop to report partial \
             progress. Work from the current evidence and do not repeat completed work. Finish by calling {REPORT_TOOL} \
             alone: complete only after checking the success criteria with concrete evidence, blocked if you need input or \
             no viable path remains, or continue only if you must stop with useful work left, naming the next step."
        ));
        text
    }
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum ReportStatus {
    Complete,
    Blocked,
    Continue,
}

#[derive(Deserialize)]
struct Report {
    status: ReportStatus,
    evidence: String,
}

#[derive(Default)]
struct ReportTool(Mutex<Option<Report>>);

impl ReportTool {
    fn take(&self) -> Option<Report> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).take()
    }
}

#[async_trait::async_trait]
impl AgentTool for ReportTool {
    fn name(&self) -> &str {
        REPORT_TOOL
    }

    fn description(&self) -> &str {
        "Finish the current goal round: complete with verified evidence, blocked with the blocker, or continue with the progress made and the next step. Call alone as the final action."
    }

    fn exposure(&self) -> ToolExposure {
        ToolExposure::ModelOnly
    }

    fn parameters(&self) -> Value {
        json!({"type":"object", "properties": {
            "status":{"type":"string", "enum":["complete","blocked","continue"]},
            "evidence":{"type":"string", "minLength":1,"maxLength":MAX_EVIDENCE_CHARS}
        },"additionalProperties":false,"required":["status","evidence"]})
    }

    async fn execute(
        &self,
        _: &str,
        args: Value,
        cancel: CancellationToken,
        _: ToolUpdateCallback,
    ) -> anyhow::Result<AgentToolResult> {
        ensure!(!cancel.is_cancelled(), "Goal round was cancelled");
        let mut report: Report = serde_json::from_value(args)?;
        report.evidence = report.evidence.trim().to_owned();
        ensure!(!report.evidence.is_empty(), "Supply concise evidence");
        ensure!(
            report.evidence.chars().count() <= MAX_EVIDENCE_CHARS,
            "Evidence is limited to {MAX_EVIDENCE_CHARS} characters"
        );
        // A later report in the same round replaces the earlier one rather than failing, which
        // would cost another request.
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = Some(report);
        Ok(AgentToolResult { terminate: true, ..AgentToolResult::text("Goal round recorded") })
    }
}

#[derive(Default)]
struct Progress {
    /// Tokens the round paid for: input, output, and cache writes. Cache reads re-count the
    /// same context on every request, so they would exhaust a budget without new work.
    tokens: u64,
    used_tools: bool,
    /// An edit or write succeeded.
    edited: bool,
    /// The session was compacted during the round.
    compacted: bool,
    stop: Option<StopReason>,
}

impl Progress {
    fn since(session: &AgentSession, start: usize) -> Self {
        let mut progress = Self::default();
        for entry in session.session_manager().entries().iter().skip(start) {
            if entry.compaction().is_some() {
                progress.compacted = true;
            }
            match entry.data() {
                EntryData::Message(Message::Assistant(message)) => {
                    let usage = &message.usage;
                    let paid = usage.input.saturating_add(usage.output).saturating_add(usage.cache_write);
                    progress.tokens = progress.tokens.saturating_add(paid);
                    progress.stop = Some(message.stop_reason);
                }
                EntryData::Message(Message::ToolResult(result))
                    if result.tool_name != REPORT_TOOL && !result.is_error =>
                {
                    progress.used_tools = true;
                    progress.edited |= EDIT_TOOLS.contains(&result.tool_name.as_str());
                }
                _ => {}
            }
        }
        progress
    }
}

fn parse_goal(args: &str) -> anyhow::Result<Goal> {
    let (token_budget, remaining) = if let Some(flags) = args.strip_prefix("--tokens ") {
        let (count, objective) =
            flags.trim_start().split_once(char::is_whitespace).context("Usage: /goal --tokens <count> <objective>")?;
        let count: u64 = count.parse().context("Token budget must be a positive integer")?;
        ensure!(count > 0, "Token budget must be positive");
        (Some(count), objective.trim())
    } else {
        (None, args.trim())
    };
    let (verifier, objective) = if let Some(rest) = remaining.strip_prefix("--verify ") {
        let (command, objective) =
            rest.rsplit_once(" -- ").context("Usage: /goal --verify <command> -- <objective>")?;
        (Some(verification_command(command)?), objective.trim())
    } else {
        ensure!(remaining != "--tokens", "Usage: /goal --tokens <count> <objective>");
        ensure!(remaining != "--verify", "Usage: /goal --verify <command> -- <objective>");
        (None, remaining)
    };
    ensure!(
        !objective.is_empty() && objective.len() <= MAX_OBJECTIVE_BYTES,
        "Supply an objective between 1 and {MAX_OBJECTIVE_BYTES} bytes"
    );
    Ok(Goal {
        objective: objective.into(),
        status: Status::Active,
        rounds: 0,
        token_budget,
        tokens: 0,
        note: None,
        verifier,
        verify_failures: 0,
        feedback: None,
    })
}

fn verification_command(command: &str) -> anyhow::Result<String> {
    let command = command.trim();
    ensure!(!command.is_empty() && command.len() <= MAX_OBJECTIVE_BYTES, "Supply a verification command");
    Ok(command.to_string())
}

fn display_text(text: &str) -> String {
    let text = pi_tui::strip_terminal_sequences(text);
    let mut clean = String::new();
    for word in text.split_whitespace() {
        let mut chars = word.chars().filter(|ch| !ch.is_control()).peekable();
        if chars.peek().is_none() {
            continue;
        }
        if !clean.is_empty() {
            clean.push(' ');
        }
        clean.extend(chars);
    }
    clean
}

impl InteractiveMode {
    fn show_goal_card(&self, goal: &Goal) {
        let (status, color) = goal.status.display();
        let objective = display_text(&goal.objective);
        let rounds = usize::from(goal.rounds.min(ROUND_LIMIT));
        let usage = match goal.token_budget {
            Some(limit) if limit > 0 => {
                let percent = u128::from(goal.tokens) * 100 / u128::from(limit);
                format!("{} / {limit} tokens ({percent}% used)", goal.tokens)
            }
            _ => format!("{} tokens", goal.tokens),
        };
        let note = goal.note.as_deref().map(display_text).filter(|note| !note.is_empty());
        let verification = goal.verifier.as_deref().map(|command| {
            pi_tui::strip_terminal_sequences(command)
                .replace('\n', " ⏎ ")
                .replace('\t', "    ")
                .chars()
                .filter(|ch| !ch.is_control())
                .collect::<String>()
        });
        let verified = goal.status == Status::Complete;
        let action = match goal.status {
            Status::Active => ("/goal pause", "Pause"),
            Status::Complete => ("/goal <objective>", "Start another goal"),
            Status::Paused | Status::Blocked | Status::Limited if verification.is_some() => {
                ("/goal resume --verify <command>", "Resume with a check")
            }
            Status::Paused | Status::Blocked | Status::Limited => ("/goal resume", "Resume"),
        };
        self.add_spacer();
        self.add_text(
            move || {
                let theme = theme();
                let header = format!("{} · {}", theme.bold("Goal"), theme.fg(color, status));
                let filled = theme.fg(color, &"━".repeat(rounds));
                let empty = theme.fg(ThemeColor::Border, &"─".repeat(usize::from(ROUND_LIMIT) - rounds));
                let progress = theme.fg(ThemeColor::Muted, &format!("{rounds}/{ROUND_LIMIT} rounds"));
                let mut lines = vec![
                    header,
                    theme.fg(ThemeColor::Text, &objective),
                    String::new(),
                    format!("{filled}{empty}  {progress}"),
                    format!("{}  {usage}", theme.fg(ThemeColor::Muted, "Usage")),
                ];
                if let Some(command) = &verification {
                    let (label, color) =
                        if verified { ("Verified", ThemeColor::Success) } else { ("Check", ThemeColor::Muted) };
                    lines.push(format!("{}  {command}", theme.fg(color, label)));
                } else if verified {
                    lines.push(theme.fg(ThemeColor::Muted, "Reported by the agent"));
                }
                if let Some(note) = &note {
                    lines.push(format!("{}  {note}", theme.fg(ThemeColor::Muted, "Update")));
                }
                lines.push(String::new());
                lines.push(format!(
                    "{}  {}  ·  {}",
                    theme.fg(ThemeColor::Accent, action.0),
                    theme.fg(ThemeColor::Muted, action.1),
                    theme.fg(ThemeColor::Dim, "/goal clear"),
                ));
                lines.join("\n")
            },
            1,
            0,
        );
        self.request_render();
    }

    pub(super) fn handle_goal_command(&self, args: Option<&str>) {
        if let Err(error) = self.goal_command(args) {
            self.show_error(&format!("{error:#}"));
        }
    }

    fn goal_command(&self, args: Option<&str>) -> anyhow::Result<()> {
        let session = self.session();
        let saved = Goal::load(&session)?;
        let worker = self.state.borrow().goal_workers.get(&session.session_id()).cloned();
        let mut goal = match args {
            None => {
                if let Some(goal) = saved.as_ref() {
                    self.show_goal_card(goal);
                } else {
                    self.add_spacer();
                    self.add_text(
                        || {
                            let theme = theme();
                            [
                                theme.bold("Goal"),
                                theme.fg(ThemeColor::Muted, "No goal set."),
                                String::new(),
                                theme.fg(ThemeColor::Accent, "/goal [--tokens N] <objective>"),
                                theme.fg(ThemeColor::Accent, "/goal --verify <command> -- <objective>"),
                            ]
                            .join("\n")
                        },
                        1,
                        0,
                    );
                    self.request_render();
                }
                return Ok(());
            }
            Some("clear") => {
                ensure!(saved.is_some(), "No goal to clear");
                Goal::save(&session, None)?;
                if let Some(worker) = worker {
                    worker.cancel();
                    if session.is_streaming() {
                        self.spawn(move |_| async move { session.abort().await });
                    }
                }
                self.show_status("Goal cleared");
                return Ok(());
            }
            Some("pause") => {
                let mut goal = saved.context("No goal to pause")?;
                ensure!(goal.status == Status::Active, "Goal is already {}", goal.status.label());
                goal.update(Status::Paused, "Paused by request");
                Goal::save(&session, Some(&goal))?;
                if let Some(worker) = worker {
                    worker.cancel();
                    if session.is_streaming() {
                        self.spawn(move |_| async move { session.abort().await });
                    }
                }
                self.show_goal_card(&goal);
                return Ok(());
            }
            Some(command) if command == "resume" || command.starts_with("resume --verify ") => {
                let mut goal = saved.context("No goal to resume")?;
                ensure!(goal.status != Status::Complete, "Goal is already complete; set a new objective");
                if let Some(verifier) = command.strip_prefix("resume --verify ") {
                    goal.verifier = Some(verification_command(verifier)?);
                } else {
                    ensure!(
                        goal.verifier.is_none(),
                        "Use /goal resume --verify <command> to resume a goal with a check"
                    );
                }
                if goal.budget_reached() {
                    goal.rounds = 0;
                    goal.tokens = 0;
                }
                goal.status = Status::Active;
                goal.note = None;
                goal.verify_failures = 0;
                goal
            }
            Some(objective) => {
                ensure!(
                    !saved.is_some_and(|goal| goal.status != Status::Complete),
                    "A goal already exists; use /goal resume or /goal clear first"
                );
                parse_goal(objective)?
            }
        };
        ensure!(
            !self.state.borrow().goal_workers.contains_key(&session.session_id()) && session.is_idle(),
            "Wait for the current run to finish before starting a goal"
        );
        ensure!(session.tool(REPORT_TOOL).is_none(), "The tool name {REPORT_TOOL} is already in use");
        let tool = Arc::new(ReportTool::default());
        session.register_tool(tool.clone(), ToolSource::sdk("dusk-goal"));
        if !session.active_tool_names().iter().any(|name| name == REPORT_TOOL) {
            session.unregister_tool(REPORT_TOOL);
            bail!("The current tool selection excludes {REPORT_TOOL}");
        }
        if let Err(error) = Goal::save(&session, Some(&goal)) {
            session.unregister_tool(REPORT_TOOL);
            return Err(error);
        }
        self.show_goal_card(&goal);
        let cancel = CancellationToken::new();
        self.state.borrow_mut().goal_workers.insert(session.session_id(), cancel.clone());
        session.set_automation_active(true);
        self.spawn(move |mode| async move {
            if let Err(error) = mode.goal_rounds(&session, &mut goal, &tool, &cancel).await
                && Arc::ptr_eq(&mode.session(), &session)
            {
                mode.show_error(&format!("{error:#}"));
            }
            session.set_automation_active(false);
            session.unregister_tool(REPORT_TOOL);
            mode.state.borrow_mut().goal_workers.remove(&session.session_id());
            mode.prune_prompt_workers();
            mode.request_render();
        });
        Ok(())
    }

    async fn goal_rounds(
        &self,
        session: &Arc<AgentSession>,
        goal: &mut Goal,
        tool: &ReportTool,
        cancel: &CancellationToken,
    ) -> anyhow::Result<()> {
        let epoch = session.abort_epoch();
        // The first round of this worker states the objective in full; later ones refer to it.
        let mut brief = true;
        let mut last_evidence: Option<String> = None;
        loop {
            if self.state.borrow().shutting_down || cancel.is_cancelled() {
                return Ok(());
            }
            if !Goal::load(session)?.is_some_and(|goal| goal.status == Status::Active) {
                return Ok(());
            }
            let active = Arc::ptr_eq(&self.session(), session);
            if session.abort_epoch() != epoch
                || !session.is_idle()
                || (active && (self.selector.is_active() || !self.editor.get_text().trim().is_empty()))
            {
                goal.update(Status::Paused, "Interrupted or interactive input pending; use /goal resume");
                break;
            }
            let start = session.session_manager().entry_count();
            let request = json!({"customType":"dusk-goal-round", "content":goal.instructions(brief),"display":false});
            goal.feedback = None;
            let run =
                session.send_extension_message(request, &json!({"triggerTurn":true})).map_err(anyhow::Error::msg)?;
            let Some(run) = run else {
                goal.update(Status::Paused, "Another turn became active; use /goal resume");
                break;
            };
            let result = super::shutdown::joined(tokio::spawn(run).await);
            let progress = Progress::since(session, start);
            // After a compaction the summary may have lost the objective, so restate it.
            brief = progress.compacted;
            goal.rounds = goal.rounds.saturating_add(1);
            goal.tokens = goal.tokens.saturating_add(progress.tokens);
            let Some(mut saved) = Goal::load(session)? else { return Ok(()) };
            if saved.status != Status::Active {
                // A manual pause can arrive before accounting for the interrupted round.
                saved.rounds = goal.rounds;
                saved.tokens = goal.tokens;
                Goal::save(session, Some(&saved))?;
                return Ok(());
            }
            if session.abort_epoch() != epoch || progress.stop == Some(StopReason::Aborted) {
                goal.update(Status::Paused, "Interrupted; use /goal resume");
            } else if let Err(error) = result {
                goal.update(Status::Blocked, format!("{error:#}"));
            } else if matches!(progress.stop, None | Some(StopReason::Error)) {
                goal.update(Status::Blocked, "The model turn did not finish successfully");
            } else if let Some(report) = tool.take() {
                match report.status {
                    ReportStatus::Complete => {
                        if let Some(command) = goal.verifier.clone() {
                            goal.note = Some("Running verification".into());
                            Goal::save(session, Some(goal))?;
                            if Arc::ptr_eq(&self.session(), session) {
                                self.show_goal_card(goal);
                            }
                            let verification = verify_goal(session, &command, cancel).await;
                            if !Goal::load(session)?.is_some_and(|saved| saved.status == Status::Active) {
                                return Ok(());
                            }
                            match verification {
                                Verification::Passed => goal.update(Status::Complete, report.evidence),
                                Verification::Failed { note, output }
                                    if goal.verify_failures < VERIFY_RETRIES && !goal.budget_reached() =>
                                {
                                    // Send the failure back to work instead of blocking on the
                                    // first failed check.
                                    goal.verify_failures += 1;
                                    goal.note =
                                        Some(format!("{note}; continuing ({}/{VERIFY_RETRIES})", goal.verify_failures));
                                    goal.feedback = Some(output);
                                }
                                Verification::Failed { note, .. } => goal.update(Status::Blocked, note),
                                Verification::Stopped(status, note) => goal.update(status, note),
                            }
                        } else {
                            goal.update(Status::Complete, report.evidence);
                        }
                    }
                    ReportStatus::Blocked => goal.update(Status::Blocked, report.evidence),
                    ReportStatus::Continue if goal.budget_reached() => goal.update(Status::Limited, report.evidence),
                    ReportStatus::Continue if !progress.used_tools => {
                        goal.update(Status::Paused, "No tool progress this round; use /goal resume to continue")
                    }
                    // Nothing changed and the report repeats the last one: another round would
                    // most likely do the same.
                    ReportStatus::Continue
                        if !progress.edited && last_evidence.as_deref() == Some(report.evidence.as_str()) =>
                    {
                        goal.update(
                            Status::Paused,
                            "No new progress since the last round; use /goal resume to continue",
                        )
                    }
                    ReportStatus::Continue => {
                        last_evidence = Some(report.evidence.clone());
                        goal.note = Some(report.evidence);
                    }
                }
            } else {
                goal.update(Status::Paused, format!("The model did not call {REPORT_TOOL}; use /goal resume"));
            }
            if goal.status != Status::Active {
                break;
            }
            Goal::save(session, Some(goal))?;
            tokio::task::yield_now().await;
        }
        Goal::save(session, Some(goal))?;
        if Arc::ptr_eq(&self.session(), session) {
            self.show_goal_card(goal);
        }
        Ok(())
    }
}

/// The outcome of the user's completion check.
enum Verification {
    Passed,
    /// The check ran and failed; `output` is the tail of what it printed.
    Failed {
        note: String,
        output: String,
    },
    /// The check could not decide: interrupted or not started.
    Stopped(Status, String),
}

fn output_tail(output: &str) -> String {
    let lines: Vec<&str> = output.trim_end().lines().collect();
    lines[lines.len().saturating_sub(FEEDBACK_LINES)..].join("\n")
}

async fn verify_goal(session: &AgentSession, command: &str, cancel: &CancellationToken) -> Verification {
    let interrupted = || Verification::Stopped(Status::Paused, "Verification was interrupted".into());
    if cancel.is_cancelled() {
        return interrupted();
    }
    if !session.is_idle() || session.is_bash_running() {
        return Verification::Stopped(Status::Paused, "Wait for the session to finish before verifying".into());
    }
    let run_id = session.runs_started();
    let started = Instant::now();
    let cancel = cancel.child_token();
    let mut discard = |_: &str| {};
    // The check's output stays out of the model context; a failure sends only its tail back.
    let run = session.execute_bash_with_cancel(command, true, None, &mut discard, cancel.clone());
    tokio::pin!(run);
    let result = tokio::select! {
        result = &mut run => result,
        () = tokio::time::sleep(VERIFY_TIMEOUT) => {
            cancel.cancel();
            let output = run.await.map(|result| output_tail(&result.output)).unwrap_or_default();
            let note = format!("Verification timed out after {}s", VERIFY_TIMEOUT.as_secs());
            return Verification::Failed { note, output };
        }
    };
    if crate::diagnostics::timings::timer().enabled() {
        eprintln!("Goal verification: {}ms", started.elapsed().as_millis());
    }
    if cancel.is_cancelled() || session.runs_started() != run_id {
        return interrupted();
    }
    match result {
        Ok(result) if result.cancelled => interrupted(),
        Ok(result) if result.exit_code == Some(0) => Verification::Passed,
        Ok(result) => {
            let exit =
                result.exit_code.map_or_else(|| "without an exit code".into(), |code| format!("with exit {code}"));
            Verification::Failed { note: format!("Verification failed {exit}"), output: output_tail(&result.output) }
        }
        Err(error) => Verification::Stopped(Status::Blocked, format!("Verification could not start: {error:#}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_goal_objective_and_optional_positive_budget() {
        let goal = parse_goal("--tokens 25000 Make the tests pass").unwrap();
        assert_eq!(goal.objective, "Make the tests pass");
        assert_eq!(goal.token_budget, Some(25_000));
        assert!(parse_goal("--tokens 0 test").is_err());
        assert!(parse_goal("--tokens 200").is_err());
        assert!(parse_goal(" ").is_err());
        let verified = parse_goal("--tokens 2000 --verify cargo test -- --nocapture -- Fix the failing test").unwrap();
        assert_eq!(verified.verifier.as_deref(), Some("cargo test -- --nocapture"));
        assert_eq!(verified.objective, "Fix the failing test");
    }

    #[test]
    fn later_rounds_refer_to_the_objective_and_carry_the_failed_check() {
        let mut goal = parse_goal("--verify cargo test -- Fix the parser").unwrap();
        let brief = goal.instructions(true);
        assert!(brief.contains("<goal>\nFix the parser\n</goal>") && brief.contains("`cargo test`"));
        goal.rounds = 1;
        goal.note = Some("Parser edited; tests remain".into());
        goal.feedback = Some("test parse ... FAILED".into());
        let short = goal.instructions(false);
        assert!(!short.contains("Fix the parser"));
        assert!(short.contains("Round 2 of 8") && short.contains("Last report: Parser edited"));
        assert!(short.contains("test parse ... FAILED"));
    }

    #[test]
    fn feedback_keeps_the_last_lines_of_a_failed_check() {
        let output: String = (1..=60).map(|line| format!("line {line}\n")).collect();
        let tail = output_tail(&output);
        assert_eq!(tail.lines().count(), FEEDBACK_LINES);
        assert!(tail.starts_with("line 21") && tail.ends_with("line 60"));
    }
}
