//! `/swarm`: the conversation becomes a coordinator that splits a broad task across named workers
//! which talk on one append-only board and are verified before the result comes back.
//!
//! Architecture (a faithful port of the Antigravity `/swarm` preview):
//!
//! - The **coordinator** is named `@coordinator`. It never does the technical work: it divides the
//!   task into fronts that cannot collide, briefs one worker per front, judges what comes back and
//!   reports to the operator.
//! - Every **worker** starts with a clean conversation and a public brief posted to the board
//!   (what it owns, what it must not touch, what "done" means).
//! - A **verifier** reads the diffs, runs the tests and reports problems to the worker that wrote
//!   the code, which then fixes them.
//! - Everyone talks on the **board** with `@name` / `@group` / `@all` mentions. There are no private
//!   messages, so the whole team conversation stays in one place, in order.
//! - A parked member is `WAITING` and spends no tokens until a post mentions it; a running member is
//!   `ACTIVE`; a removed member is `KILLED` and can never be revived.
//! - The **monitor** stays parked while the swarm makes progress and posts only when every member
//!   has gone quiet before the work is done, naming whoever can move it again.
//!
//! Every member runs on the same local model (`opencode-go/deepseek-v4.1-flash`) at the highest
//! reasoning level the model supports.

pub(crate) mod board;
mod prompt;
mod tools;
mod turn;
mod workspace;

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, bail, ensure};
use pi_ai::{Message, Model, ThinkingLevel, Usage};
use serde_json::json;
use tokio::sync::{Notify, OnceCell, Semaphore};
use tokio_util::sync::CancellationToken;

use super::{AgentSession, lock};
use board::{Brief, Member, Post};
pub(crate) use board::{MemberState, MemberView, PostKind, PostView, Role, SwarmSnapshot, format_elapsed};

/// Swarm agents run on the configured swarm model (defaults to `onx_defaults`), never on the conversation's model.
pub(crate) const SWARM_PROVIDER: &str = crate::onx_defaults::PROVIDER;
pub(crate) const SWARM_MODEL: &str = crate::onx_defaults::MODEL_ID;
/// Hard ceiling on members, active workers and turns so a swarm always terminates.
const MAX_MEMBERS: usize = 24;
const MAX_PARALLEL: usize = 8;
pub(crate) const DEFAULT_PARALLEL: usize = 6;
/// One turn may not hold the swarm longer than this; the member is parked with a note instead.
/// Kept strictly below `SWARM_DEADLINE` so a single turn cannot outlive the swarm budget.
const TURN_BUDGET: Duration = Duration::from_secs(10 * 60);
/// Turns per member before the swarm retires it. The coordinator needs the most: one turn per report.
fn turn_cap(role: Role) -> u32 {
    match role {
        Role::Coordinator => 30,
        Role::Verifier => 24,
        Role::Worker => 16,
        Role::Monitor => 8,
    }
}
const MAX_POSTS: usize = 400;
/// A swarm with everyone parked and no post for this long has stalled.
const STALL_AFTER: Duration = Duration::from_secs(45);
/// A single turn running this long with a quiet board is hung, usually on a network install.
const HUNG_TURN: Duration = Duration::from_secs(6 * 60);
/// A run may not polish forever: at this point the swarm releases what is verified and reports.
const SWARM_DEADLINE: Duration = Duration::from_secs(20 * 60);
/// A worker may re-deliver this many times; after that its piece is frozen so the swarm can ship.
const MAX_DELIVERIES: u32 = 3;

/// What the monitor sees: whether everyone is parked, how long the board has been quiet, which
/// members are parked by name, whether every piece passed, and the oldest turn in flight.
type Quiescence = (bool, Duration, Vec<String>, bool, Option<(String, Duration)>);
const MAX_STALLS: u32 = 6;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Planning,
    Running,
    Done,
    Stopped,
}

impl Phase {
    fn as_str(self) -> &'static str {
        match self {
            Self::Planning => "planning",
            Self::Running => "running",
            Self::Done => "done",
            Self::Stopped => "stopped",
        }
    }
}

struct State {
    title: String,
    task: String,
    phase: Phase,
    seq: u64,
    members: Vec<Member>,
    posts: Vec<Post>,
    started: Instant,
    last_post: Instant,
    stalls: u32,
    /// Set once the monitor told everyone to stop starting work.
    release_mode: bool,
    /// Set once the coordinator was told to finish; the next quiet tick releases without it.
    release_nudged: bool,
    finished: bool,
    report: Option<String>,
    /// The coordinator's opening explanation, shown in the transcript once.
    announce: Option<String>,
    errors: Vec<String>,
    total_tokens: u64,
    posts_written: usize,
}

/// One swarm run. Shared by the member actors, the coordinator's tools and the UI.
pub(crate) struct Swarm {
    pub id: String,
    dir: Option<PathBuf>,
    session: Weak<AgentSession>,
    state: Mutex<State>,
    changed: Notify,
    cancel: CancellationToken,
    lanes: Arc<Semaphore>,
    model: Model,
    thinking: ThinkingLevel,
    max_parallel: usize,
    workspace: OnceCell<Option<workspace::Workspace>>,
    actors: Mutex<Vec<tokio::task::JoinHandle<()>>>,
}

impl Swarm {
    fn new(
        id: String,
        dir: Option<PathBuf>,
        session: Weak<AgentSession>,
        task: &str,
        model: Model,
        thinking: ThinkingLevel,
    ) -> Self {
        let now = Instant::now();
        let max_parallel = MAX_PARALLEL.min(DEFAULT_PARALLEL);
        Self {
            id,
            dir,
            session,
            state: Mutex::new(State {
                title: title_from(task),
                task: task.to_string(),
                phase: Phase::Planning,
                seq: 0,
                members: Vec::new(),
                posts: Vec::new(),
                started: now,
                last_post: now,
                stalls: 0,
                release_mode: false,
                release_nudged: false,
                finished: false,
                report: None,
                announce: None,
                errors: Vec::new(),
                total_tokens: 0,
                posts_written: 0,
            }),
            changed: Notify::new(),
            cancel: CancellationToken::new(),
            lanes: Arc::new(Semaphore::new(max_parallel)),
            model,
            thinking,
            max_parallel,
            workspace: OnceCell::new(),
            actors: Mutex::default(),
        }
    }

    fn session(&self) -> Option<Arc<AgentSession>> {
        self.session.upgrade()
    }

    pub(crate) fn cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }

    fn spawn(&self, work: impl Future<Output = ()> + Send + 'static) {
        let mut actors = lock(&self.actors);
        if !self.cancelled() {
            actors.push(tokio::spawn(work));
        }
    }

    async fn shutdown(&self) {
        self.stop("the session closed");
        let actors = std::mem::take(&mut *lock(&self.actors));
        futures::future::join_all(actors).await;
    }

    /// The coordinator plans with the model's deepest reasoning on its first turn; later turns
    /// (reassignments, the final report) and everyone else run at the fastest level that is still
    /// high, so writes and verdicts land sooner (Antigravity pairs its heavier model with the
    /// coordinator and lighter ones with the workers).
    pub(crate) fn thinking_for(&self, role: Role, first_turn: bool) -> ThinkingLevel {
        if role == Role::Coordinator && first_turn {
            return self.thinking;
        }
        let levels = pi_ai::models::supported_thinking_levels(&self.model);
        let preferred = [ThinkingLevel::High, ThinkingLevel::Medium, ThinkingLevel::Low];
        preferred.into_iter().find(|level| levels.contains(level)).unwrap_or(self.thinking)
    }

    /// Record the coordinator's opening explanation for the transcript.
    pub(crate) fn announce(&self, text: &str) {
        let mut state = lock(&self.state);
        if state.announce.is_none() && !text.trim().is_empty() {
            state.announce = Some(text.trim().to_string());
        }
    }

    /// Remember that a member posted through the tool, so the turn does not post the same thing twice.
    pub(crate) fn note_tool_post(&self, name: &str, text: &str) {
        let mut state = lock(&self.state);
        if let Some(index) = Self::member_index(&state, name) {
            state.members[index].posted_in_turn = Some(text.to_string());
        }
    }

    /// What a member is doing right now, for the status row and the roster.
    pub(crate) fn note_working(&self, name: &str, text: impl Into<String>) {
        let mut state = lock(&self.state);
        if let Some(index) = Self::member_index(&state, name) {
            let member = &mut state.members[index];
            if member.state == MemberState::Active {
                member.working_on = text.into();
            }
        }
    }

    /// The owning session was dropped: every actor must stop so the swarm does not outlive it.
    pub(super) fn remaining_turn_budget(&self) -> Duration {
        let elapsed = lock(&self.state).started.elapsed();
        TURN_BUDGET.min(SWARM_DEADLINE.saturating_sub(elapsed)).max(Duration::from_secs(30))
    }

    fn orphaned(&self) -> bool {
        self.session.strong_count() == 0
    }

    // -- members -----------------------------------------------------------------------------

    fn member_index(state: &State, name: &str) -> Option<usize> {
        state.members.iter().position(|member| member.name.eq_ignore_ascii_case(name))
    }

    pub(crate) fn add_member(&self, name: &str, role: Role, brief: Brief) -> anyhow::Result<String> {
        let mut state = lock(&self.state);
        let name = normalize_name(name)?;
        ensure!(!state.finished, "The swarm is already finished");
        ensure!(
            !state.release_mode,
            "The swarm is in release mode: finish the pieces you have instead of adding workers"
        );
        ensure!(state.members.len() < MAX_MEMBERS, "The swarm already has {MAX_MEMBERS} members");
        ensure!(
            Self::member_index(&state, &name).is_none(),
            "@{name} already exists; pick another name or message it instead"
        );
        let model = format!("{}/{}", self.model.provider, self.model.id);
        let mut member = Member::new(&name, role, brief.clone(), &model, self.cancel.child_token());
        member.state = MemberState::Waiting;
        member.note_activity("briefed");
        state.members.push(member);
        let board_line = format!(
            "@{name} joins as {}. Owns: {}. Must not touch: {}. Done when: {}.",
            role.label(),
            dash(&brief.owns),
            dash(&brief.must_not_touch),
            dash(&brief.done_when)
        );
        drop(state);
        self.post("coordinator", PostKind::Assignment, &board_line, Some(vec![name.clone()]));
        let wake = {
            let state = lock(&self.state);
            Self::member_index(&state, &name).map(|index| state.members[index].wake.clone())
        };
        if let (Some(wake), Some(session)) = (wake, self.session()) {
            let swarm = session.swarm_handle().context("Swarm is gone")?;
            spawn_actor(swarm, name.clone(), wake);
        }
        self.touch();
        Ok(name)
    }

    /// `KILLED` is permanent: the member is cancelled, dropped from the roster and cannot be
    /// restarted. The coordinator adds a new member instead.
    pub(crate) fn kill_member(&self, name: &str, reason: &str, by: &str) -> anyhow::Result<()> {
        let name = normalize_name(name)?;
        ensure!(name != "coordinator", "@coordinator cannot be killed");
        let mut state = lock(&self.state);
        let Some(index) = Self::member_index(&state, &name) else { bail!("Unknown swarm member @{name}") };
        let member = &mut state.members[index];
        ensure!(member.state != MemberState::Killed, "@{name} was already killed");
        let hung = member.turn_started.is_some_and(|started| started.elapsed() >= HUNG_TURN);
        ensure!(
            member.state != MemberState::Active || hung,
            "@{name} is still working; wait for its turn to end, or kill it once the monitor reports it hung"
        );
        member.state = MemberState::Killed;
        member.working_on.clear();
        member.killed_reason = Some(reason.to_string());
        member.cancel.cancel();
        member.inbox.clear();
        drop(state);
        self.post(
            by,
            PostKind::Note,
            &format!("@{name} was removed from the swarm: {reason}."),
            Some(vec!["all".into()]),
        );
        self.touch();
        Ok(())
    }

    fn kill_all(&self, reason: &str) {
        self.kill_all_except(reason, None);
    }

    /// Retire every member but `keep`, so the reporter can finish its own turn cleanly.
    fn kill_all_except(&self, reason: &str, keep: Option<&str>) {
        let mut state = lock(&self.state);
        for member in &mut state.members {
            if keep.is_some_and(|keep| member.name == keep) {
                continue;
            }
            if member.state != MemberState::Killed {
                member.state = MemberState::Killed;
                member.cancel.cancel();
                member.inbox.clear();
                member.working_on.clear();
                member.killed_reason.get_or_insert_with(|| reason.to_string());
            }
        }
        drop(state);
        self.changed.notify_waiters();
    }

    /// Park a member: no tokens until the next post mentions it.
    fn park(&self, name: &str, text: &str, usage: Usage) {
        let mut state = lock(&self.state);
        if let Some(index) = Self::member_index(&state, name) {
            let member = &mut state.members[index];
            if member.turn_started.take().is_none() {
                return;
            }
            if member.state != MemberState::Killed {
                if member.cancel.is_cancelled() {
                    member.state = MemberState::Killed;
                    member.killed_reason.get_or_insert_with(|| "turn cancelled or timed out".into());
                    member.inbox.clear();
                } else {
                    member.state = MemberState::Waiting;
                }
            }
            member.working_on.clear();
            member.turns += 1;
            member.last_text = text.to_string();
            member.usage = pi_agent::combine_usage(&member.usage, &usage);
            member.note_activity(if member.state == MemberState::Waiting { "waiting" } else { "stopped" });
            state.total_tokens = state.total_tokens.saturating_add(usage.total_tokens);
        }
        drop(state);
        self.touch();
    }

    fn activate(&self, name: &str) -> Option<Member> {
        let mut state = lock(&self.state);
        let index = Self::member_index(&state, name)?;
        {
            let member = &mut state.members[index];
            if member.state != MemberState::Waiting || member.cancel.is_cancelled() {
                return None;
            }
            if member.turns >= turn_cap(member.role) {
                let coordinator = member.role == Role::Coordinator;
                member.state = MemberState::Killed;
                member.killed_reason = Some("turn limit reached".into());
                member.inbox.clear();
                member.cancel.cancel();
                drop(state);
                if coordinator {
                    self.release("the coordinator reached its turn limit");
                } else {
                    self.post(
                        "monitor",
                        PostKind::Question,
                        &format!("@{name} reached its turn limit. @coordinator: reassign any remaining work."),
                        Some(vec!["coordinator".into()]),
                    );
                }
                return None;
            }
            member.state = MemberState::Active;
            member.turn_started = Some(Instant::now());
            member.posted_in_turn = None;
            member.working_on = match member.role {
                Role::Coordinator => "planning".to_string(),
                Role::Worker if member.brief.owns.trim().is_empty() => "working".to_string(),
                Role::Worker => member.brief.owns.clone(),
                Role::Verifier => "verifying a delivery".to_string(),
                Role::Monitor => "watching for stalls".to_string(),
            };
            member.note_activity("working");
        }
        let member = state.members[index].clone();
        drop(state);
        self.touch();
        Some(member)
    }

    // -- board -------------------------------------------------------------------------------

    /// Append a post and wake every member it addresses.
    pub(crate) fn post(&self, from: &str, kind: PostKind, text: &str, to: Option<Vec<String>>) -> u64 {
        let (seq, woke) = {
            let mut state = lock(&self.state);
            let seq = state.seq;
            if state.posts.len() >= MAX_POSTS && !state.finished {
                drop(state);
                self.stop("the board reached its post limit");
                return seq;
            }
            state.seq += 1;
            let now = Instant::now();
            let elapsed_ms = now.duration_since(state.started).as_millis() as u64;
            let mut targets = to.unwrap_or_else(|| board::mentions(text));
            targets = resolve_targets(&state.members, &targets, from);
            // A worker delivery always reaches a verifier: that is the point of the swarm.
            // A PASS verdict closes the front: the worker has nothing left to do, so it must not
            // wake again for thank-you notes (Antigravity retires idle workers permanently).
            // Every `PASS @worker` in the post retires that worker: a verdict can judge several
            // deliveries at once, and a mention in passing must not retire the assembler.
            let is_verifier =
                Self::member_index(&state, from).is_some_and(|index| state.members[index].role.is_verifier());
            let passed: Vec<String> = if kind == PostKind::Verdict && is_verifier {
                board::verdicts(text).into_iter().filter_map(|(pass, name)| pass.then_some(name)).collect()
            } else {
                Vec::new()
            };
            if !passed.is_empty() {
                for member in &mut state.members {
                    if member.role == Role::Worker
                        && passed.contains(&member.name)
                        && member.state != MemberState::Killed
                    {
                        member.state = MemberState::Killed;
                        member.killed_reason = Some("front verified".into());
                        member.cancel.cancel();
                        member.inbox.clear();
                    }
                }
            }
            // Deliveries and verdicts are between workers and verifiers: waking the coordinator for
            // them costs a deep-reasoning turn that rarely changes the plan. The monitor tells it
            // when every piece is settled.
            if matches!(kind, PostKind::Delivery | PostKind::Verdict) {
                targets.retain(|target| target != "coordinator");
            }
            if matches!(kind, PostKind::Delivery) && !targets.iter().any(|target| target == "all") {
                for member in &state.members {
                    if member.role.is_verifier()
                        && member.state != MemberState::Killed
                        && !targets.contains(&member.name)
                    {
                        targets.push(member.name.clone());
                    }
                }
            }
            let post = Post {
                seq,
                from: from.to_string(),
                to: targets.clone(),
                kind,
                text: text.trim().to_string(),
                at_ms: millis_now(),
                elapsed_ms,
            };
            let mut frozen: Option<String> = None;
            if let Some(index) = Self::member_index(&state, from) {
                let member = &mut state.members[index];
                member.last_post = Some(seq);
                member.last_text = post.text.clone();
                if matches!(kind, PostKind::Delivery) {
                    member.deliveries += 1;
                    if member.deliveries >= MAX_DELIVERIES && member.state != MemberState::Killed {
                        // The piece has been delivered enough: stop the polish loop and let it ship.
                        member.state = MemberState::Killed;
                        member.killed_reason = Some("piece frozen".into());
                        member.cancel.cancel();
                        member.inbox.clear();
                        frozen = Some(member.name.clone());
                    }
                }
            }
            let mut woke = Vec::new();
            for member in &mut state.members {
                if member.state == MemberState::Killed || member.name.eq_ignore_ascii_case(from) {
                    continue;
                }
                if kind.wakes()
                    && targets
                        .iter()
                        .any(|target| target == "all" || *target == member.name || group_matches(target, member.role))
                {
                    member.inbox.push(seq);
                    woke.push(member.wake.clone());
                }
            }
            state.posts.push(post.clone());
            state.last_post = now;
            if let Some(name) = &frozen {
                let note = format!(
                    "@{name} reached its delivery limit; its piece is frozen as delivered so the swarm can ship."
                );
                let note_post = Post {
                    seq: state.seq,
                    from: "monitor".into(),
                    to: vec!["all".into()],
                    kind: PostKind::Note,
                    text: note.clone(),
                    at_ms: post.at_ms,
                    elapsed_ms: post.elapsed_ms,
                };
                state.seq += 1;
                state.posts.push(note_post);
            }
            if state.phase == Phase::Planning {
                state.phase = Phase::Running;
            }
            let bytes = serde_json::to_vec(&json!({
                "seq": post.seq,
                "from": post.from,
                "to": post.to,
                "kind": post.kind.label(),
                "text": post.text,
                "atMs": post.at_ms,
                "elapsedMs": post.elapsed_ms,
            }))
            .unwrap_or_default();
            state.posts_written += 1;
            self.append_board_line(&bytes);
            (seq, woke)
        };
        for wake in woke {
            wake.notify_waiters();
        }
        self.touch();
        seq
    }

    fn append_board_line(&self, bytes: &[u8]) {
        let Some(dir) = &self.dir else { return };
        let path = dir.join("board.jsonl");
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(&path) {
            let _ = file.write_all(bytes);
            let _ = file.write_all(b"\n");
        }
    }

    fn board_posts(&self, seqs: &[u64]) -> Vec<Post> {
        let state = lock(&self.state);
        seqs.iter().filter_map(|seq| state.posts.iter().find(|post| post.seq == *seq)).cloned().collect()
    }

    fn digest(&self) -> String {
        let state = lock(&self.state);
        prompt::board_digest(&state.posts, 30, 280)
    }

    // -- lifecycle ---------------------------------------------------------------------------

    pub(crate) fn finish(&self, report: &str) {
        {
            let mut state = lock(&self.state);
            if state.finished {
                return;
            }
            state.finished = true;
            state.phase = Phase::Done;
            state.report = Some(report.trim().to_string());
        }
        self.kill_all("the swarm finished");
        self.cancel.cancel();
        self.post("coordinator", PostKind::Report, report, Some(vec!["all".into()]));
    }

    /// Ship what is verified. Used when every piece passed and the coordinator did not close the run,
    /// and at the deadline so a swarm cannot polish forever.
    fn release(&self, reason: &str) {
        let finished = {
            let state = lock(&self.state);
            state.finished
        };
        if finished {
            return;
        }
        let (report, verified) = {
            let state = lock(&self.state);
            let verified = state
                .members
                .iter()
                .any(|member| member.role == Role::Worker && member.killed_reason.as_deref() == Some("front verified"));
            (state.report.clone().unwrap_or_else(|| release_summary(&state)), verified)
        };
        if !verified {
            // Never present an unverified tree as delivered work.
            self.stop("nothing passed verification before the deadline");
            return;
        }
        self.finish(&format!("{}\n\n— released by @monitor: {reason}", report.trim()));
    }

    pub(crate) fn stop(&self, reason: &str) {
        let report = format!("Swarm stopped: {reason}");
        {
            let mut state = lock(&self.state);
            if state.finished {
                return;
            }
            state.finished = true;
            state.phase = Phase::Stopped;
            state.report = Some(report.clone());
        }
        self.kill_all(reason);
        self.cancel.cancel();
        self.post("monitor", PostKind::Note, &report, Some(vec!["all".into()]));
    }

    fn record_error(&self, text: String) {
        let mut state = lock(&self.state);
        state.errors.push(text);
        if state.errors.len() > 12 {
            state.errors.remove(0);
        }
        drop(state);
        self.touch();
    }

    pub(crate) fn touch(&self) {
        self.changed.notify_waiters();
    }

    // -- views -------------------------------------------------------------------------------

    pub(crate) fn snapshot(&self) -> SwarmSnapshot {
        let state = lock(&self.state);
        SwarmSnapshot {
            id: self.id.clone(),
            title: state.title.clone(),
            phase: state.phase.as_str(),
            post_count: state.posts.len(),
            members: state.members.iter().map(member_view).collect(),
            finished: state.finished,
            report: state.report.clone(),
            announce: state.announce.clone(),
            elapsed_ms: state.started.elapsed().as_millis() as u64,
            errors: state.errors.clone(),
        }
    }

    pub(crate) fn posts(&self, limit: usize, only: Option<&str>) -> Vec<PostView> {
        let state = lock(&self.state);
        let only = only.map(str::to_ascii_lowercase);
        state
            .posts
            .iter()
            .rev()
            .filter(|post| {
                only.as_ref().is_none_or(|name| post.from.eq_ignore_ascii_case(name) || post.addressed_to(name))
            })
            .take(limit)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .map(|post| PostView {
                seq: post.seq,
                from: post.from.clone(),
                to: post.to.clone(),
                kind: post.kind,
                text: post.text.clone(),
                time: board::format_elapsed(post.elapsed_ms),
            })
            .collect()
    }

    pub(crate) fn member_transcript(&self, name: &str) -> Vec<String> {
        let state = lock(&self.state);
        let Some(index) = Self::member_index(&state, name) else { return Vec::new() };
        state.members[index]
            .transcript
            .iter()
            .filter_map(|message| match message {
                Message::User(user) => Some(format!("operator: {}", user.content.text())),
                Message::Assistant(assistant) => {
                    let text = assistant
                        .content
                        .iter()
                        .filter_map(pi_ai::ContentBlock::as_text)
                        .collect::<Vec<_>>()
                        .join("\n");
                    (!text.trim().is_empty()).then(|| format!("@{name}: {text}"))
                }
                _ => None,
            })
            .collect()
    }

    /// Route an operator message: `@name …` goes to that member only, everything else to the
    /// coordinator, exactly like typing at the prompt while a swarm runs.
    pub(crate) fn deliver(&self, text: &str) -> anyhow::Result<String> {
        let text = text.trim();
        ensure!(!text.is_empty(), "Empty message");
        let state = lock(&self.state);
        ensure!(!state.finished, "The swarm finished; run /swarm <task> for a new one");
        let direct =
            board::mentions(text).into_iter().find(|name| name != "all" && Self::member_index(&state, name).is_some());
        drop(state);
        let target = direct.unwrap_or_else(|| "coordinator".to_string());
        self.post("operator", PostKind::User, text, Some(vec![target.clone()]));
        Ok(target)
    }

    // -- monitor -----------------------------------------------------------------------------

    fn quiescent(&self) -> Option<Quiescence> {
        let state = lock(&self.state);
        if state.finished || self.cancel.is_cancelled() {
            return None;
        }
        let quiet = state.last_post.elapsed();
        let idle = state
            .members
            .iter()
            .filter(|member| member.state != MemberState::Killed)
            .all(|member| member.state == MemberState::Waiting);
        let waiting: Vec<String> = state
            .members
            .iter()
            .filter(|member| member.state == MemberState::Waiting && member.name != "monitor")
            .map(|member| member.name.clone())
            .collect();
        // Every piece verified and nobody left working: the coordinator only has to report.
        // One member stuck in a turn with nothing on the board is a stall as well: the whole team is
        // waiting on it, and `idle` alone would never notice.
        let hung: Option<(String, Duration)> = state
            .members
            .iter()
            .filter(|member| member.state == MemberState::Active)
            .filter_map(|member| member.turn_started.map(|started| (member.name.clone(), started.elapsed())))
            .max_by_key(|(_, age)| *age);
        let workers: Vec<&Member> = state.members.iter().filter(|member| member.role == Role::Worker).collect();
        // A frozen piece shipped as delivered: it is settled as well, or the run would wait for
        // the deadline.
        let all_verified = !workers.is_empty()
            && workers.iter().all(|member| {
                member.state == MemberState::Killed
                    && matches!(member.killed_reason.as_deref(), Some("front verified" | "piece frozen"))
            });
        Some((idle, quiet, waiting, all_verified, hung))
    }

    /// The coordinator finished its planning turn without spawning anyone or finishing: nothing
    /// will ever happen, so waiting for the stall counter only burns time.
    fn planned_nothing(&self) -> bool {
        let state = lock(&self.state);
        !state.finished
            && !state.members.iter().any(|member| member.role == Role::Worker)
            && state.members.iter().any(|member| {
                member.role == Role::Coordinator && member.turns > 0 && member.state != MemberState::Active
            })
    }

    async fn monitor_loop(self: Arc<Self>) {
        loop {
            tokio::select! {
                () = self.cancel.cancelled() => return,
                () = sleep(STALL_AFTER) => {}
            }
            if self.orphaned() {
                return;
            }
            if self.planned_nothing() {
                self.stop("the coordinator ended its plan without spawning a worker");
                return;
            }
            let Some((idle, quiet, waiting, all_verified, hung)) = self.quiescent() else { return };
            if let Some((name, age)) = hung
                && age >= HUNG_TURN
                && quiet >= Duration::from_secs(90)
            {
                let text = format!(
                    "@{name} has been in its turn for {} min with nothing on the board. @coordinator: it is stuck on a \
                     command; kill it and reassign, or ask it to stop what it is running.",
                    age.as_secs() / 60
                );
                self.post("monitor", PostKind::Stall, &text, Some(vec!["coordinator".into(), name]));
                continue;
            }
            let elapsed = {
                let state = lock(&self.state);
                state.started.elapsed()
            };
            // Release mode: stop starting work, finish what is in flight.
            let in_release_mode = {
                let state = lock(&self.state);
                state.release_mode
            };
            if !in_release_mode && elapsed >= SWARM_DEADLINE.saturating_mul(7) / 10 {
                {
                    let mut state = lock(&self.state);
                    state.release_mode = true;
                }
                self.post(
                    "monitor",
                    PostKind::Question,
                    "@all RELEASE MODE: stop starting new work. Finish the pieces in flight, run the final check and \
                     call swarm_finish with what is verified.",
                    Some(vec!["all".into()]),
                );
                self.touch();
                continue;
            }
            if all_verified {
                let nudged = {
                    let mut state = lock(&self.state);
                    std::mem::replace(&mut state.release_nudged, true)
                };
                if !nudged {
                    self.post(
                        "monitor",
                        PostKind::Question,
                        "Every piece is verified and no worker is left. @coordinator: call swarm_finish now with the \
                         verified result for the operator.",
                        Some(vec!["coordinator".into()]),
                    );
                    continue;
                }
                // One tick is enough: the work is verified, so the swarm ships instead of polishing.
                self.release("every piece was verified");
                return;
            }
            if elapsed >= SWARM_DEADLINE {
                self.release("the run reached its deadline");
                return;
            }
            if !idle || quiet < STALL_AFTER {
                continue;
            }
            let stalls = {
                let mut state = lock(&self.state);
                state.stalls += 1;
                state.stalls
            };
            if stalls > MAX_STALLS {
                self.stop("the swarm stalled and no member made progress");
                return;
            }
            let target = waiting.last().cloned().unwrap_or_else(|| "coordinator".to_string());
            let text = format!(
                "Everyone is parked and the board has been quiet for {}s. @coordinator: decide the next move. @{target}: post a status or hand the work back.",
                quiet.as_secs()
            );
            // The monitor's own posts wake no one, so a model turn for it would only spend tokens.
            self.post("monitor", PostKind::Stall, &text, Some(vec!["coordinator".into(), target]));
        }
    }
}

/// The report the monitor ships when the coordinator did not write one: what was delivered, what was
/// verified, and what is still open.
fn release_summary(state: &State) -> String {
    let mut shipped = String::new();
    let mut open = String::new();
    for member in &state.members {
        match (member.role, member.state, member.killed_reason.as_deref()) {
            (Role::Worker, MemberState::Killed, Some("front verified" | "piece frozen")) => {
                shipped.push_str(&format!(
                    "- `{}` — @{} delivered and verified\n",
                    dash(&member.brief.owns),
                    member.name
                ));
            }
            (Role::Worker, _, _) => {
                open.push_str(&format!("- @{} — `{}` not verified\n", member.name, dash(&member.brief.owns)));
            }
            _ => {}
        }
    }
    let mut report = String::from("The work that passed verification:\n");
    report.push_str(if shipped.is_empty() { "- nothing was verified\n" } else { &shipped });
    if !open.is_empty() {
        report.push_str("\nStill open:\n");
        report.push_str(&open);
    }
    report.push_str(&format!("\nBoard: {} posts. Same files stay on disk.", state.posts.len()));
    report
}

fn member_view(member: &Member) -> MemberView {
    MemberView {
        name: member.name.clone(),
        role: member.role,
        state: member.state,
        turns: member.turns,
        last_post: member.last_post,
        turn_started: member.turn_started,
        working_on: member.working_on.clone(),
        owns: member.brief.owns.clone(),
        done_when: member.brief.done_when.clone(),
        killed_reason: member.killed_reason.clone(),
    }
}

fn dash(text: &str) -> String {
    if text.trim().is_empty() { "unrestricted".to_string() } else { text.trim().to_string() }
}

fn normalize_name(name: &str) -> anyhow::Result<String> {
    let name = name.trim().trim_start_matches('@').to_ascii_lowercase();
    ensure!(!name.is_empty(), "A member needs a name");
    ensure!(name.len() <= 32, "A member name is at most 32 characters");
    ensure!(
        name.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_'),
        "Member names use letters, numbers, '-' and '_'"
    );
    Ok(name)
}

/// `@workers` / `@verifiers` also match the group; a post never addresses its own sender.
fn resolve_targets(members: &[Member], targets: &[String], from: &str) -> Vec<String> {
    let mut resolved = Vec::new();
    for target in targets {
        let lower = target.to_ascii_lowercase();
        if lower == from {
            continue;
        }
        if members.iter().any(|member| member.name.eq_ignore_ascii_case(&lower)) {
            if !resolved.contains(&lower) {
                resolved.push(lower);
            }
            continue;
        }
        if matches!(lower.as_str(), "workers" | "verifiers" | "monitor" | "coordinator") {
            if lower != from && !resolved.contains(&lower) {
                resolved.push(lower);
            }
            continue;
        }
        if lower == "all" && !resolved.contains(&lower) {
            resolved.push(lower);
        }
    }
    resolved
}

fn group_matches(target: &str, role: Role) -> bool {
    target == role.group()
}

fn millis_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |elapsed| elapsed.as_millis() as u64)
}

async fn sleep(duration: Duration) {
    tokio::time::sleep(duration).await;
}

fn spawn_actor(swarm: Arc<Swarm>, name: String, wake: Arc<Notify>) {
    let owner = swarm.clone();
    owner.spawn(async move {
        loop {
            if swarm.cancelled() || swarm.orphaned() {
                return;
            }
            let runnable = {
                let state = lock(&swarm.state);
                let Some(index) = Swarm::member_index(&state, &name) else { return };
                let member = &state.members[index];
                if member.cancel.is_cancelled() || member.role == Role::Monitor {
                    return;
                }
                member.is_runnable()
            };
            if !runnable {
                tokio::select! {
                    () = swarm.cancel.cancelled() => return,
                    () = wake.notified() => {}
                    () = sleep(Duration::from_millis(400)) => {}
                }
                continue;
            }
            let role = {
                let state = lock(&swarm.state);
                Swarm::member_index(&state, &name).map(|index| state.members[index].role)
            };
            let _permit = match role {
                Some(Role::Worker) | Some(Role::Verifier) if swarm.max_parallel > 0 => {
                    tokio::select! {
                        () = swarm.cancel.cancelled() => return,
                        permit = swarm.lanes.clone().acquire_owned() => match permit {
                            Ok(permit) => Some(permit),
                            Err(_) => return,
                        },
                    }
                }
                _ => None,
            };
            if let Err(error) = turn::run_turn(&swarm, &name).await {
                swarm.record_error(format!("@{name}: {error:#}"));
                if name != "coordinator" && !swarm.cancelled() {
                    swarm.post(
                        "monitor",
                        PostKind::Question,
                        &format!("@{name} could not deliver this turn: {error:#}"),
                        Some(vec!["coordinator".into()]),
                    );
                }
                swarm.park(&name, "", Usage::default());
            }
        }
    });
}

// -- AgentSession surface ------------------------------------------------------------------

impl AgentSession {
    pub(crate) fn swarm(&self) -> Option<Arc<Swarm>> {
        lock(&self.swarm.inner).clone()
    }

    fn swarm_handle(&self) -> anyhow::Result<Arc<Swarm>> {
        self.swarm().context("No swarm is running in this conversation")
    }

    pub(crate) fn swarm_active(&self) -> bool {
        self.swarm().is_some_and(|swarm| !swarm.snapshot().finished)
    }

    pub(crate) fn swarm_snapshot(&self) -> Option<SwarmSnapshot> {
        self.swarm().map(|swarm| swarm.snapshot())
    }

    pub(crate) fn swarm_posts(&self, limit: usize, only: Option<&str>) -> Vec<PostView> {
        self.swarm().map(|swarm| swarm.posts(limit, only)).unwrap_or_default()
    }

    pub(crate) fn swarm_member_log(&self, name: &str) -> Vec<String> {
        self.swarm().map(|swarm| swarm.member_transcript(name)).unwrap_or_default()
    }

    pub(crate) fn swarm_is_active(&self) -> bool {
        self.swarm_active()
    }

    /// Send an operator message to the coordinator, or to one member with `@name`.
    pub(crate) fn swarm_deliver(&self, text: &str) -> anyhow::Result<String> {
        self.swarm_handle()?.deliver(text)
    }

    pub(crate) fn swarm_kill(&self, name: &str) -> anyhow::Result<()> {
        self.swarm_handle()?.kill_member(name, "killed by the operator", "operator")
    }

    pub(crate) fn swarm_stop(&self) -> anyhow::Result<()> {
        let swarm = self.swarm_handle()?;
        swarm.stop("stopped by the operator");
        Ok(())
    }

    pub(super) fn cancel_swarm(&self) {
        if let Some(swarm) = self.swarm() {
            swarm.stop("the session closed");
        }
    }

    pub(super) async fn shutdown_swarm(&self) {
        if let Some(swarm) = self.swarm() {
            swarm.shutdown().await;
        }
    }

    /// Turn this conversation into the coordinator of a new swarm and start the plan.
    pub(crate) fn start_swarm(self: &Arc<Self>, task: &str) -> anyhow::Result<String> {
        let task = task.trim();
        ensure!(!task.is_empty(), "Usage: /swarm <task>");
        ensure!(!self.disposed.load(std::sync::atomic::Ordering::Acquire), "The session is disposed");
        if let Some(existing) = self.swarm() {
            ensure!(existing.snapshot().finished, "A swarm is already running; /swarm stop it first");
        }
        let model = swarm_model(self)?;
        let thinking = swarm_thinking(self, &model)?;
        let render = format!("{}/{}", model.provider, model.id);
        let id = format!("{}-swarm", crate::session::ids::uuid_v7());
        let dir = {
            let session = self.session_manager();
            session.is_persisted().then(|| session.session_dir().join("swarm").join(&id))
        };
        if let Some(dir) = &dir {
            fs::create_dir_all(dir).with_context(|| format!("Cannot create {}", dir.display()))?;
        }
        let swarm = Arc::new(Swarm::new(id.clone(), dir, Arc::downgrade(self), task, model, thinking));
        *lock(&self.swarm.inner) = Some(swarm.clone());

        // The coordinator, the verifier that will audit deliveries, and the stall monitor.
        let mut state = lock(&swarm.state);
        let cancel = swarm.cancel.clone();
        state.members.push(Member::new(
            "coordinator",
            Role::Coordinator,
            Brief {
                owns: "the plan, the assignments, the final report".into(),
                must_not_touch: "product code; workers own every file".into(),
                done_when: "every front is verified and the report is posted".into(),
                instructions: task.to_string(),
            },
            &render,
            cancel.child_token(),
        ));
        state.members.push(Member::new(
            "verifier",
            Role::Verifier,
            Brief {
                owns: "tests and diff review of every delivery".into(),
                must_not_touch: "product code; report problems to the worker instead".into(),
                done_when: "every delivery has a verdict".into(),
                instructions: "Run the project's own checks; never weaken a test to make it pass.".into(),
            },
            &render,
            cancel.child_token(),
        ));
        state.members.push(Member::new(
            "monitor",
            Role::Monitor,
            Brief {
                owns: "stall detection".into(),
                must_not_touch: "product code".into(),
                done_when: "the swarm finished".into(),
                instructions: String::new(),
            },
            &render,
            cancel.child_token(),
        ));
        let wakes: Vec<(String, Arc<Notify>)> =
            state.members.iter().map(|member| (member.name.clone(), member.wake.clone())).collect();
        drop(state);
        for (name, wake) in wakes {
            spawn_actor(swarm.clone(), name, wake);
        }
        swarm.post("operator", PostKind::Task, task, Some(vec!["coordinator".into()]));
        swarm.touch();
        swarm.spawn(swarm.clone().monitor_loop());
        Ok(id)
    }
}

fn parse_provider_model(raw: &str) -> Option<(String, String)> {
    let (provider, id) = raw.trim().split_once('/')?;
    (!provider.is_empty() && !id.is_empty()).then(|| (provider.to_string(), id.to_string()))
}

fn swarm_model_spec(session: &AgentSession) -> (String, String) {
    if let Ok(raw) = std::env::var("DUSK_SWARM_MODEL")
        && let Some(spec) = parse_provider_model(&raw)
    {
        return spec;
    }
    if let Some(raw) = session.settings().swarm_model()
        && let Some(spec) = parse_provider_model(&raw)
    {
        return spec;
    }
    (SWARM_PROVIDER.to_string(), SWARM_MODEL.to_string())
}

fn swarm_model(session: &AgentSession) -> anyhow::Result<Model> {
    let (provider, id) = swarm_model_spec(session);
    session
        .model_runtime()
        .registry()
        .all_models()
        .iter()
        .find(|model| model.provider == provider && model.id == id)
        .cloned()
        .with_context(|| format!("Swarm agents need {provider}/{id}, which is not in the model registry"))
}

fn swarm_thinking(session: &AgentSession, model: &Model) -> anyhow::Result<ThinkingLevel> {
    if let Some(configured) = session.settings().swarm_thinking_level() {
        return Ok(pi_ai::models::clamp_thinking_level(model, configured));
    }
    highest_thinking(model)
}

fn highest_thinking(model: &Model) -> anyhow::Result<ThinkingLevel> {
    let level = pi_ai::models::supported_thinking_levels(model).last().copied().unwrap_or(ThinkingLevel::Off);
    ensure!(level >= ThinkingLevel::High, "Swarm model {} does not support high reasoning", model.id);
    Ok(level)
}

fn title_from(task: &str) -> String {
    let line = task.lines().next().unwrap_or(task).trim();
    let mut title: String = line.chars().take(72).collect();
    if title.len() < line.len() {
        title.push('…');
    }
    title
}

/// The tools a member may call, by role. Scope isolation is enforced on the call, not here.
pub(crate) fn tool_names(role: Role) -> &'static [&'static str] {
    match role {
        Role::Coordinator => &[],
        Role::Worker => &["read", "grep", "find", "ls", "edit", "write", "bash"],
        Role::Verifier => &["read", "grep", "find", "ls", "bash"],
        Role::Monitor => &[],
    }
}

/// A one-shot view of the workspace, so the coordinator can plan without tool calls: the entry names
/// at the repository root and whether the tree is a git checkout.
pub(crate) fn workspace_digest(cwd: &std::path::Path) -> String {
    let mut entries: Vec<String> = std::fs::read_dir(cwd)
        .map(|read| {
            read.filter_map(|entry| entry.ok())
                .filter(|entry| !entry.file_name().to_string_lossy().starts_with('.'))
                .map(|entry| {
                    let name = entry.file_name().to_string_lossy().to_string();
                    if entry.path().is_dir() { format!("{name}/") } else { name }
                })
                .take(40)
                .collect()
        })
        .unwrap_or_default();
    entries.sort();
    let git = if cwd.join(".git").exists() { "git checkout" } else { "not a git checkout" };
    let agents = if cwd.join("AGENTS.md").exists() { ", has AGENTS.md" } else { "" };
    let listing = if entries.is_empty() { "(empty)".to_string() } else { entries.join(" ") };
    format!("Workspace {} ({git}{agents}). Entries: {listing}", cwd.display())
}

/// Session-scoped slot holding the active swarm, if any.
#[derive(Default)]
pub(crate) struct SwarmSlot {
    inner: Mutex<Option<Arc<Swarm>>>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn member(name: &str, role: Role) -> Member {
        Member::new(name, role, Brief::default(), "opencode-go/deepseek-v4.1-flash", CancellationToken::new())
    }

    #[test]
    fn names_are_normalized_and_checked() {
        assert_eq!(normalize_name("@Parser").expect("name"), "parser");
        assert!(normalize_name("fix-1").is_ok());
        assert!(normalize_name("two words").is_err());
        assert!(normalize_name("").is_err());
    }

    #[test]
    fn a_post_never_addresses_its_sender_and_groups_expand() {
        let members = vec![
            member("coordinator", Role::Coordinator),
            member("parser", Role::Worker),
            member("verifier", Role::Verifier),
        ];
        let targets = resolve_targets(&members, &["workers".into(), "parser".into(), "worker".into()], "parser");
        assert_eq!(targets, vec!["workers".to_string()]);
        let targets = resolve_targets(&members, &["all".into()], "verifier");
        assert_eq!(targets, vec!["all".to_string()]);
    }

    #[test]
    fn a_delivery_always_reaches_a_live_verifier() {
        let members = vec![member("verifier", Role::Verifier), member("parser", Role::Worker)];
        let targets = resolve_targets(&members, &["coordinator".into()], "parser");
        assert_eq!(targets, vec!["coordinator".to_string()]);
        assert!(group_matches("verifiers", Role::Verifier));
    }

    #[test]
    fn counts_each_turn_once_and_retires_a_worker_before_the_next_turn() {
        let swarm = Swarm::new("test".into(), None, Weak::new(), "test", Model::default(), ThinkingLevel::Off);
        let mut worker = member("parser", Role::Worker);
        worker.turns = turn_cap(Role::Worker) - 1;
        lock(&swarm.state).members.push(worker);
        assert!(swarm.activate("parser").is_some());

        let usage = Usage { total_tokens: 12, ..Usage::default() };
        swarm.park("parser", "done", usage);
        swarm.park("parser", "", usage);
        assert_eq!(lock(&swarm.state).members[0].turns, turn_cap(Role::Worker));
        assert!(swarm.activate("parser").is_none());

        let state = lock(&swarm.state);
        assert_eq!(state.members[0].state, MemberState::Killed);
        assert_eq!(state.members[0].killed_reason.as_deref(), Some("turn limit reached"));
        assert_eq!(state.total_tokens, 12);
        assert!(state.posts.iter().any(|post| post.kind == PostKind::Question));
    }

    #[test]
    fn deliveries_and_verdicts_leave_the_coordinator_parked() {
        let swarm = Swarm::new("test".into(), None, Weak::new(), "test", Model::default(), ThinkingLevel::Off);
        {
            let mut state = lock(&swarm.state);
            for (name, role) in
                [("coordinator", Role::Coordinator), ("parser", Role::Worker), ("verifier", Role::Verifier)]
            {
                let mut member = member(name, role);
                member.state = MemberState::Waiting;
                state.members.push(member);
            }
        }
        swarm.post("parser", PostKind::Delivery, "Done @coordinator, parser.rs is ready", None);
        swarm.post("verifier", PostKind::Verdict, "FAIL @parser: tests break. cc @coordinator", None);
        let state = lock(&swarm.state);
        let inbox = |name: &str| state.members.iter().find(|member| member.name == name).unwrap().inbox.len();
        assert_eq!(inbox("coordinator"), 0);
        assert_eq!((inbox("verifier"), inbox("parser")), (1, 1));
    }

    #[test]
    fn the_coordinator_plans_deep_and_then_runs_lighter() {
        let model = Model { reasoning: true, ..Model::default() };
        let swarm = Swarm::new("test".into(), None, Weak::new(), "test", model, ThinkingLevel::Max);
        assert_eq!(swarm.thinking_for(Role::Coordinator, true), ThinkingLevel::Max);
        assert_ne!(swarm.thinking_for(Role::Coordinator, false), ThinkingLevel::Max);
    }

    #[test]
    fn a_full_board_stops_with_one_final_post() {
        let swarm = Swarm::new("test".into(), None, Weak::new(), "test", Model::default(), ThinkingLevel::Off);
        for _ in 0..=MAX_POSTS {
            swarm.post("operator", PostKind::Note, "fixture", None);
        }
        let state = lock(&swarm.state);
        assert!(state.finished && swarm.cancelled());
        assert_eq!(state.posts.len(), MAX_POSTS + 1);
        assert_eq!(state.posts.last().unwrap().text, "Swarm stopped: the board reached its post limit");
    }
}
