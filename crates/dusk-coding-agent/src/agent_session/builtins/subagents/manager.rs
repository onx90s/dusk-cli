use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError, Weak};
use std::time::{Duration, Instant};

use anyhow::{Context as _, bail, ensure};
use async_trait::async_trait;
use pi_agent::{AgentTool, AgentToolResult, ToolExposure, ToolUpdateCallback};
use pi_ai::{AssistantMessage, ContentBlock, Message, Usage, UserContent};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::agent_session::activity_feed::{ActivityFeed, AgentPreview, SubagentActivity, content_preview};
use crate::agent_session::{AgentSessionEvent, events::SubagentEventKind};
use crate::messages::CustomMessage;
use crate::session::ids;

use super::{AgentSession, lock, store, valid_name};

/// Finished jobs kept in memory per owner. Each holds its full report, and every result is also on
/// disk, so older entries are dropped once the session outlives its history budget.
const RETAINED_FINISHED: usize = 12;

#[derive(Default)]
pub(super) struct Progress {
    pub usage: Usage,
    pub turns: usize,
    pub tool_calls: usize,
    pub last_activity: Option<String>,
    pub recent_activities: Vec<String>,
    pub last_command: Option<Value>,
    pub recent_commands: Vec<Value>,
    pub feed: ActivityFeed,
    pub last: Option<AssistantMessage>,
    pub last_text: String,
    pub partial: Option<AssistantMessage>,
    pub persistence_error: Option<String>,
}

impl Progress {
    pub fn record_tool(&mut self, name: &str, args: &Value) {
        self.tool_calls += 1;
        let target = ["path", "pattern", "command"]
            .iter()
            .find_map(|key| args.get(*key).and_then(Value::as_str))
            .unwrap_or_default();
        let activity = match name {
            "read" => format!("Reading {target}"),
            "grep" => format!("Searching for {target}"),
            "find" => format!("Locating {target}"),
            "ls" => "Inspecting directory".to_string(),
            "edit" => format!("Editing {target}"),
            "write" => format!("Writing {target}"),
            "bash" | "powershell" => "Running command".to_string(),
            "codemode" => "Preparing actions…".to_string(),
            other => format!("Using {other}"),
        };
        self.last_activity = Some(activity.clone());
        self.recent_activities.push(activity);
        let command = json!({"name":name, "args":args});
        self.last_command = Some(command.clone());
        self.recent_commands.push(command);
        if self.recent_activities.len() > 8 {
            self.recent_activities.remove(0);
        }
        if self.recent_commands.len() > 8 {
            self.recent_commands.remove(0);
        }
    }
}

#[derive(Default)]
pub(in crate::agent_session) struct Manager {
    jobs: Mutex<Jobs>,
    budget: Arc<super::budget::Budget>,
    pub(super) lifecycle: CancellationToken,
    changes: tokio::sync::Notify,
}

#[derive(Default)]
struct Jobs {
    by_id: BTreeMap<String, Arc<Job>>,
    outbox: Vec<Arc<Job>>,
    flushing: bool,
    deliveries: usize,
    closing: bool,
    workflow_grants: BTreeSet<String>,
    names: BTreeMap<String, BTreeSet<String>>,
}

pub(super) struct Job {
    pub id: String,
    pub owner: String,
    name: OnceLock<String>,
    pub description: String,
    pub model: String,
    pub provider: String,
    pub thinking: pi_ai::ThinkingLevel,
    pub cancel: CancellationToken,
    pub steering: Mutex<VecDeque<Message>>,
    pub budget: Arc<super::budget::Budget>,
    pub progress: Arc<Mutex<Progress>>,
    created_at: Instant,
    started_at: Mutex<Option<Instant>>,
    state: watch::Sender<State>,
    background: watch::Sender<bool>,
    consumed: AtomicBool,
}

#[derive(Clone)]
enum State {
    Queued,
    Running,
    Finished(Arc<AgentToolResult>),
}

impl Job {
    pub fn name(&self) -> Option<&str> {
        self.name.get().map(String::as_str)
    }

    pub fn display_name(&self) -> &str {
        self.name().unwrap_or(&self.description)
    }

    pub fn emit(&self, parent: &AgentSession, kind: SubagentEventKind) {
        if parent.session_id() != self.owner {
            return;
        }
        let agent = self.snapshot();
        parent.emit(&AgentSessionEvent::Subagent { kind, agent: &agent });
    }

    fn snapshot(&self) -> Value {
        let result = self.result();
        let details = result.as_ref().and_then(|result| result.details.as_ref());
        let status = details.and_then(|details| details["status"].as_str()).unwrap_or_else(|| self.status());
        let progress = lock(&self.progress);
        let usage = result.as_ref().and_then(|result| result.usage.as_ref()).cloned().unwrap_or(progress.usage);
        let duration_ms =
            details.and_then(|details| details.get("durationMs")).and_then(Value::as_u64).unwrap_or_else(|| {
                self.started_at
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .map(|started| started.elapsed().as_millis() as u64)
                    .unwrap_or_default()
            });
        let queue_ms = self
            .started_at
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .map(|started| started.duration_since(self.created_at).as_millis() as u64)
            .unwrap_or_else(|| self.created_at.elapsed().as_millis() as u64);
        json!({
            "id":self.id, "name":self.name(), "owner":self.owner, "description":self.description,
            "model":self.model, "provider":self.provider, "thinking":self.thinking, "status":status,
            "depth":1, "background":self.is_background(), "usage":usage,
            "durationMs":duration_ms, "queueMs":queue_ms,
            "progress":{
                "turns":progress.turns, "toolCalls":progress.tool_calls,
                "lastActivity":progress.last_activity, "recentActivities":progress.recent_activities,
                "lastCommand":progress.last_command, "recentCommands":progress.recent_commands,
            },
        })
    }

    fn activity(&self, selected: Option<&str>) -> Option<SubagentActivity> {
        let queued = match &*self.state.borrow() {
            State::Queued => true,
            State::Running => false,
            State::Finished(_) => return None,
        };
        let seconds = if queued {
            self.created_at.elapsed().as_secs()
        } else {
            lock(&self.started_at).map_or(0, |start| start.elapsed().as_secs())
        };
        let progress = lock(&self.progress);
        let activity = if queued {
            "Waiting for a worker slot"
        } else {
            match progress.partial.as_ref().and_then(|message| message.content.last()) {
                Some(ContentBlock::Text { .. }) => "Composing response…",
                Some(ContentBlock::Thinking { .. }) => "Thinking",
                Some(ContentBlock::ToolCall(_)) => "Preparing an action…",
                _ => progress.last_activity.as_deref().unwrap_or("Working…"),
            }
        };
        Some(SubagentActivity {
            id: self.id.clone(),
            name: self.display_name().into(),
            model: self.model.clone(),
            thinking: self.thinking,
            queued,
            seconds,
            tokens: progress.usage.total_tokens,
            tool_calls: progress.tool_calls,
            activity: activity.into(),
            preview: (selected == Some(self.id.as_str())).then(|| AgentPreview {
                feed: progress.feed.clone(),
                reply: progress.partial.as_ref().map_or_else(String::new, |message| content_preview(&message.content)),
            }),
        })
    }

    pub fn start(&self) {
        *self.started_at.lock().unwrap_or_else(PoisonError::into_inner) = Some(Instant::now());
        self.state.send_replace(State::Running);
    }

    pub fn result(&self) -> Option<Arc<AgentToolResult>> {
        match &*self.state.borrow() {
            State::Finished(result) => Some(result.clone()),
            _ => None,
        }
    }

    pub fn status(&self) -> &'static str {
        match &*self.state.borrow() {
            State::Queued => "queued",
            State::Running => "running",
            State::Finished(_) => "finished",
        }
    }

    pub fn is_background(&self) -> bool {
        *self.background.borrow()
    }

    pub async fn wait_for_handoff(&self) {
        let mut state = self.background.subscribe();
        let _ = state.wait_for(|background| *background).await;
    }

    pub async fn wait(&self, cancel: &CancellationToken) -> anyhow::Result<Arc<AgentToolResult>> {
        let mut events = self.state.subscribe();
        loop {
            if let State::Finished(result) = &*events.borrow_and_update() {
                return Ok(result.clone());
            }
            tokio::select! {
                biased;
                () = cancel.cancelled() => bail!("Wait cancelled"),
                result = events.changed() => result?,
            }
        }
    }
}

impl Manager {
    pub(in crate::agent_session) fn session_cost(&self, session: &AgentSession) -> f64 {
        self.budget.total_cost(|| session.recorded_session_cost())
    }

    pub(super) fn admit(
        &self,
        session: &AgentSession,
        task: &super::Task,
        model: &pi_ai::Model,
        thinking: pi_ai::ThinkingLevel,
        background: bool,
    ) -> anyhow::Result<Arc<Job>> {
        let owner = session.session_id();
        let storage = store::directory(session);
        let name = task.name.clone();
        let description = task.description.clone().unwrap_or_else(|| "Repository research".into());
        let mut jobs = lock(&self.jobs);
        ensure!(!jobs.closing, "Parent session is closing");
        if let Some(name) = &name {
            jobs.reserve_name(storage.as_deref(), &owner, name)?;
        }
        let job = Arc::new(Job {
            id: ids::uuid_v7(),
            owner,
            name: name.map(OnceLock::from).unwrap_or_default(),
            description,
            model: model.id.clone(),
            provider: model.provider.clone(),
            thinking,
            cancel: CancellationToken::new(),
            steering: Mutex::default(),
            budget: self.budget.clone(),
            progress: Arc::new(Mutex::new(Progress::default())),
            created_at: Instant::now(),
            started_at: Mutex::new(None),
            state: watch::channel(State::Queued).0,
            background: watch::channel(background).0,
            consumed: AtomicBool::new(false),
        });
        jobs.by_id.insert(job.id.clone(), job.clone());
        Ok(job)
    }

    pub(super) fn complete(self: &Arc<Self>, parent: Weak<AgentSession>, job: &Arc<Job>, result: AgentToolResult) {
        let mut jobs = lock(&self.jobs);
        let status = result.details.as_ref().and_then(|details| details["status"].as_str());
        let event = match status {
            Some("completed") if !result.is_error => SubagentEventKind::Completed,
            Some("stopped") => SubagentEventKind::Stopped,
            _ => SubagentEventKind::Failed,
        };
        let has_usage = result.usage.is_some();
        job.state.send_replace(State::Finished(Arc::new(result)));
        let owner = job.owner.clone();
        let parent_session = parent.upgrade();
        let flush = job.is_background() && !jobs.closing;
        if flush {
            jobs.outbox.push(job.clone());
        }
        let schedule = flush && !jobs.flushing;
        jobs.flushing |= schedule;
        jobs.deliveries += usize::from(schedule);
        drop(jobs);
        self.changes.notify_waiters();
        if let Some(parent) = parent_session {
            if store::directory(&parent).is_some() {
                self.evict_finished(&owner);
            }
            job.emit(&parent, event);
            if has_usage {
                job.emit(&parent, SubagentEventKind::Usage);
            }
        }
        if !schedule {
            return;
        }
        let manager = self.clone();
        tokio::spawn(async move {
            let _delivery = Delivery(manager.clone());
            tokio::time::sleep(Duration::from_millis(125)).await;
            let pending = {
                let mut jobs = lock(&manager.jobs);
                jobs.flushing = false;
                std::mem::take(&mut jobs.outbox)
            };
            let Some(parent) = parent.upgrade().filter(|parent| !parent.disposed.load(Ordering::Acquire)) else {
                return;
            };
            let owner = parent.session_id();
            parent.wait_for_aborted_run().await;
            let pending: Vec<_> =
                pending.into_iter().filter(|job| job.owner == owner && !job.consumed.load(Ordering::Acquire)).collect();
            if lock(&manager.jobs).closing {
                return;
            }
            if pending.is_empty() {
                return;
            }
            let content = super::completion_message(&parent, &pending);
            let notification = CustomMessage {
                custom_type: "subagent-completion".into(),
                content: UserContent::Text(content),
                display: Some(false),
                details: Some(json!({"agents":pending.iter().map(|job| &job.id).collect::<Vec<_>>()})),
                timestamp: pi_ai::now_ms(),
            };
            let trigger = parent.run_limit_stop().is_none() && !parent.cost_limit_reached();
            if let Err(error) = parent.send_custom_message(notification, trigger).await {
                parent.notify(
                    &format!("Could not deliver subagent results: {error}"),
                    crate::agent_session::builtins::NotifyLevel::Warning,
                );
            }
        });
    }

    pub(in crate::agent_session) async fn wait_for_delivery(&self) {
        loop {
            let change = self.changes.notified();
            tokio::pin!(change);
            change.as_mut().enable();
            let pending = {
                let jobs = lock(&self.jobs);
                !jobs.closing
                    && (jobs.deliveries > 0
                        || jobs.by_id.values().any(|job| job.is_background() && job.result().is_none()))
            };
            if !pending {
                return;
            }
            change.await;
        }
    }

    pub(super) fn grant_workflow(&self, name: &str) {
        lock(&self.jobs).workflow_grants.insert(name.into());
    }

    fn consume_workflow_grant(&self, name: &str) -> bool {
        lock(&self.jobs).workflow_grants.remove(name)
    }

    pub(in crate::agent_session) fn cancel_all(&self) {
        self.lifecycle.cancel();
        let mut jobs = lock(&self.jobs);
        jobs.closing = true;
        jobs.outbox.clear();
        for job in jobs.by_id.values() {
            job.cancel.cancel();
        }
        self.changes.notify_waiters();
    }

    pub(in crate::agent_session) async fn shutdown(&self) {
        self.cancel_all();
        let jobs: Vec<_> = lock(&self.jobs).by_id.values().cloned().collect();
        let cancel = CancellationToken::new();
        let wait = futures::future::join_all(jobs.iter().map(|job| job.wait(&cancel)));
        wait.await;
    }

    fn find(&self, owner: &str, id: &str) -> Option<Arc<Job>> {
        let id = id.strip_prefix('@').unwrap_or(id);
        let jobs = lock(&self.jobs);
        jobs.by_id
            .values()
            .find(|job| {
                job.owner == owner && (job.id == id || job.name().is_some_and(|name| name.eq_ignore_ascii_case(id)))
            })
            .cloned()
    }

    fn consume(&self, id: &str) {
        let mut jobs = lock(&self.jobs);
        if let Some(job) = jobs.by_id.get(id) {
            job.consumed.store(true, Ordering::Release);
        }
        jobs.outbox.retain(|job| job.id != id);
    }

    pub(super) fn previous(&self, session: &AgentSession, id: &str) -> anyhow::Result<AgentToolResult> {
        let id = id.strip_prefix('@').unwrap_or(id);
        if let Some(job) = self.find(&session.session_id(), id) {
            return job.result().map(|result| (*result).clone()).context("Subagent is still queued or running");
        }
        store::directory(session)
            .map(|root| store::result(&root, id))
            .transpose()?
            .flatten()
            .context("Unknown subagent")
    }

    pub(in crate::agent_session) fn list(&self, owner: &str) -> Vec<Value> {
        lock(&self.jobs).by_id.values().filter(|job| job.owner == owner).map(|job| job.snapshot()).collect()
    }

    pub(in crate::agent_session) fn has_running(&self, owner: &str) -> bool {
        lock(&self.jobs).by_id.values().any(|job| job.owner == owner && job.status() == "running")
    }

    pub(in crate::agent_session) fn active_list(&self, owner: &str, selected: Option<&str>) -> Vec<SubagentActivity> {
        lock(&self.jobs)
            .by_id
            .values()
            .filter(|job| job.owner == owner)
            .filter_map(|job| job.activity(selected))
            .collect()
    }

    /// Drop the oldest finished jobs of `owner` past [`RETAINED_FINISHED`]. Their results stay on
    /// disk, so `previous` and `history` still see them.
    fn evict_finished(&self, owner: &str) {
        let mut jobs = lock(&self.jobs);
        let mut finished: Vec<String> = jobs
            .by_id
            .iter()
            .filter(|(_, job)| job.owner == owner && job.result().is_some())
            .map(|(id, _)| id.clone())
            .collect();
        finished.truncate(finished.len().saturating_sub(RETAINED_FINISHED));
        for id in finished {
            if jobs.outbox.iter().any(|pending| pending.id == id) {
                continue;
            }
            jobs.by_id.remove(&id);
        }
    }

    pub(in crate::agent_session) fn history(&self, parent: &AgentSession) -> Vec<Value> {
        let mut active = self.list(&parent.session_id());
        if let Some(root) = store::directory(parent) {
            match store::recent_results(&root, RETAINED_FINISHED) {
                Ok(history) => {
                    for result in history {
                        if let Some(mut details) = result.details
                            && !active.iter().any(|item| item["id"] == details["id"])
                        {
                            details["usage"] = json!(result.usage);
                            active.push(details);
                        }
                    }
                }
                Err(error) => parent.notify(
                    &format!("Could not read subagent history: {error}"),
                    crate::agent_session::builtins::NotifyLevel::Warning,
                ),
            }
        }
        active
    }

    pub(in crate::agent_session) fn stop(&self, owner: &str, id: &str) -> anyhow::Result<()> {
        let job = self.find(owner, id).context("Unknown subagent")?;
        job.cancel.cancel();
        Ok(())
    }

    pub(in crate::agent_session) fn background(&self, parent: &AgentSession, id: &str) -> anyhow::Result<()> {
        let job = self.find(&parent.session_id(), id).context("Unknown subagent")?;
        let jobs = lock(&self.jobs);
        ensure!(!jobs.closing && job.result().is_none() && !job.cancel.is_cancelled(), "Subagent has already stopped");
        job.background.send_replace(true);
        Ok(())
    }

    pub(in crate::agent_session) fn steer(
        &self,
        parent: &AgentSession,
        id: &str,
        message: String,
    ) -> anyhow::Result<()> {
        ensure!(!message.trim().is_empty(), "Steering must not be empty");
        let job = self.find(&parent.session_id(), id).context("Unknown subagent")?;
        ensure!(job.result().is_none() && !job.cancel.is_cancelled(), "Subagent has already stopped");
        let mut steering = lock(&job.steering);
        steering.push_back(Message::user(message));
        drop(steering);
        job.emit(parent, SubagentEventKind::Steered);
        Ok(())
    }
}

impl Jobs {
    fn reserve_name(&mut self, storage: Option<&std::path::Path>, owner: &str, name: &str) -> anyhow::Result<()> {
        ensure!(
            !name.eq_ignore_ascii_case("main") && !store::valid_id(name),
            "Subagent name @{name} is reserved. Choose a different name."
        );
        let names = match self.names.entry(owner.to_string()) {
            std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::btree_map::Entry::Vacant(entry) => {
                let saved = storage.map(store::saved_names).transpose()?.unwrap_or_default();
                entry.insert(saved)
            }
        };
        ensure!(
            names.insert(name.to_ascii_lowercase()),
            "Subagent name @{name} is already in use. Choose a different name."
        );
        Ok(())
    }
}

pub(super) const NAME_TOOL: &str = "set_agent_name";

pub(super) struct NameTool {
    pub session: Weak<AgentSession>,
    pub job: Arc<Job>,
}

#[async_trait]
impl AgentTool for NameTool {
    fn name(&self) -> &str {
        NAME_TOOL
    }

    fn description(&self) -> &str {
        "Choose your permanent short name, based on the work you were assigned. Call this once before starting work."
    }

    fn parameters(&self) -> Value {
        json!({"type":"object","properties":{"name":{"type":"string","minLength":1,"maxLength":48,"pattern":"^[A-Za-z0-9_-]+$"}},
            "required":["name"],"additionalProperties":false})
    }

    async fn execute(
        &self,
        _: &str,
        args: Value,
        cancel: CancellationToken,
        _: ToolUpdateCallback,
    ) -> anyhow::Result<AgentToolResult> {
        let name = args["name"].as_str().filter(|name| valid_name(name)).context("Choose a valid subagent name")?;
        let session = self.session.upgrade().context("Parent session is gone")?;
        ensure!(session.session_id() == self.job.owner, "Parent session changed");
        let storage = store::directory(&session);
        let mut jobs = lock(&session.subagents.jobs);
        ensure!(!jobs.closing && !cancel.is_cancelled() && !self.job.cancel.is_cancelled(), "Subagent has stopped");
        ensure!(self.job.name().is_none(), "This subagent already has a name");
        jobs.reserve_name(storage.as_deref(), &self.job.owner, name)?;
        self.job.name.set(name.to_string()).expect("the name is assigned under the jobs lock");
        drop(jobs);
        self.job.emit(&session, SubagentEventKind::Named);
        Ok(AgentToolResult::text(format!("Your name is @{name}.")).with_details(json!({"name":name})))
    }
}

struct Delivery(Arc<Manager>);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_records_professional_tool_activity() {
        let mut progress = Progress::default();
        progress.record_tool("read", &serde_json::json!({"path":"src/main.rs"}));
        assert_eq!(progress.tool_calls, 1);
        assert_eq!(progress.last_activity.as_deref(), Some("Reading src/main.rs"));
        assert_eq!(progress.recent_activities, ["Reading src/main.rs"]);
    }
}

impl Drop for Delivery {
    fn drop(&mut self) {
        lock(&self.0.jobs).deliveries -= 1;
        self.0.changes.notify_waiters();
    }
}

#[derive(Clone, Copy)]
pub(in crate::agent_session) enum Control {
    Get,
    List,
    Stop,
    Steer,
    Workflow,
}

pub(in crate::agent_session) struct ControlTool {
    pub session: Weak<AgentSession>,
    pub action: Control,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Arguments {
    id: Option<String>,
    #[serde(default)]
    wait: bool,
    #[serde(default)]
    verbose: bool,
    consume: Option<bool>,
    message: Option<String>,
    name: Option<String>,
    resume: Option<String>,
}

#[async_trait]
impl AgentTool for ControlTool {
    fn name(&self) -> &str {
        match self.action {
            Control::Get => "get_subagent_result",
            Control::List => "list_subagents",
            Control::Stop => "stop_subagent",
            Control::Steer => "steer_subagent",
            Control::Workflow => "SubagentWorkflow",
        }
    }

    fn description(&self) -> &str {
        match self.action {
            Control::Get => {
                "Read a specific subagent result on request. Background results are also delivered automatically."
            }
            Control::List => {
                "List this session's existing subagents and their current status. Call Agent to launch a subagent."
            }
            Control::Stop => "Stop a specific subagent and keep partial output.",
            Control::Steer => "Send a message to a subagent at its next safe turn boundary.",
            Control::Workflow => {
                "Run a saved, versioned workflow after the user authorizes that name with /agents allow-workflow."
            }
        }
    }

    fn parameters(&self) -> Value {
        let mut fields = serde_json::Map::new();
        let mut required = Vec::new();
        if !matches!(self.action, Control::List | Control::Workflow) {
            fields.insert("id".into(), json!({"type":"string","description":"Subagent ID or handle"}));
            required.push("id");
        }
        match self.action {
            Control::Get => {
                fields.insert("wait".into(), json!({"type":"boolean","default":false}));
                fields.insert("verbose".into(), json!({"type":"boolean","default":false}));
                fields.insert("consume".into(), json!({"type":"boolean","default":true}));
            }
            Control::Workflow => {
                fields.insert("name".into(), json!({"type":"string"}));
                fields.insert("resume".into(), json!({"type":"string","description":"Saved workflow run ID"}));
                required.push("name");
            }
            Control::Steer => {
                fields.insert("message".into(), json!({"type":"string"}));
                required.push("message");
            }
            _ => {}
        }
        json!({"type":"object","properties":fields,"required":required,"additionalProperties":false})
    }

    fn exposure(&self) -> ToolExposure {
        ToolExposure::ModelOnly
    }
    fn default_active(&self) -> bool {
        true
    }

    async fn execute(
        &self,
        _: &str,
        args: Value,
        cancel: CancellationToken,
        _: ToolUpdateCallback,
    ) -> anyhow::Result<AgentToolResult> {
        let args: Arguments = serde_json::from_value(args)?;
        let parent = self.session.upgrade().context("Parent session is gone")?;
        let owner = parent.session_id();
        let manager = &parent.subagents;
        if matches!(self.action, Control::List) {
            return Ok(AgentToolResult::text(serde_json::to_string(&manager.history(&parent))?));
        }
        if matches!(self.action, Control::Workflow) {
            let name = args.name.as_deref().context("Workflow name is required")?;
            ensure!(
                manager.consume_workflow_grant(name),
                "Ask the user to authorize this workflow with /agents allow-workflow {name}"
            );
            let workflow_cancel = manager.lifecycle.child_token();
            let _guard = workflow_cancel.clone().drop_guard();
            return tokio::select! {
                biased;
                () = cancel.cancelled() => bail!("Workflow cancelled"),
                result = super::workflow::run(&parent, name, args.resume.as_deref(), workflow_cancel) => {
                    let result = result?;
                    let is_error = result["failed"].as_u64().unwrap_or(0) > 0;
                    let text = format!("Workflow {} finished ({} failed). Run ID {}. Journal {}",
                        result["name"], result["failed"], result["runId"], result["journal"]);
                    Ok(AgentToolResult { is_error, ..AgentToolResult::text(text).with_details(result) })
                }
            };
        }
        let id = args.id.as_deref().context("Subagent ID or handle is required")?;
        match self.action {
            Control::Steer => {
                manager.steer(&parent, id, args.message.context("Steering message is required")?)?;
                Ok(AgentToolResult::text("Steering queued"))
            }
            Control::Get | Control::Stop => {
                let job = manager.find(&owner, id);
                if matches!(self.action, Control::Stop)
                    && let Some(job) = &job
                {
                    job.cancel.cancel();
                }
                let (id, mut result) = if let Some(job) = job {
                    let result = if args.wait || matches!(self.action, Control::Stop) {
                        job.wait(&cancel).await?
                    } else if let Some(result) = job.result() {
                        result
                    } else {
                        return Ok(AgentToolResult::text(format!("Subagent {} is {}", job.id, job.status())));
                    };
                    (job.id.clone(), (*result).clone())
                } else {
                    (id.into(), manager.previous(&parent, id)?)
                };
                if args.consume.unwrap_or(true) {
                    manager.consume(&id);
                }
                // The parent ledger already recorded this usage when the worker finished.
                result = super::result_for_tool(&result);
                if args.verbose
                    && let Some(text) = super::transcript_excerpt(&result)
                {
                    result.content.push(ContentBlock::text(text));
                }
                Ok(result)
            }
            Control::List | Control::Workflow => unreachable!(),
        }
    }
}
