//! The session runtime (upstream `agent-session-runtime.ts`): owns the active session and
//! replaces it for `/new`, `/resume`, `/fork`, `/clone`, and `/import`, recreating the
//! cwd-bound services through a factory. Interactive multi-session mode retains busy sessions.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures::future::BoxFuture;
use tokio::sync::Mutex as AsyncMutex;

use super::services::{AgentSessionServices, RuntimeDiagnostic};
use super::{AgentSession, AgentSessionEvent, lock};
use crate::compaction::utils::user_content_text;
use crate::extension_ui::{DialogOptions, ExtensionMode, ExtensionUi, NotifyType, WidgetPlacement};
use crate::extensions::ExtensionBindings;
use crate::session::branching::{import_session_file, missing_session_cwd};
use crate::session::ids::resolve_path;
use crate::session::{EntryData, NewSessionOptions, SessionManager};

/// Why a runtime status update was published.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionRuntimeChange {
    Status,
    Settled { session_id: String },
    CompactionEnd { session_id: String, will_retry: bool },
}

/// Lightweight state for the resume picker and the `/multi-session` listing.
#[derive(Clone, Debug)]
pub struct SessionSummary {
    pub id: String,
    pub name: String,
    pub path: Option<PathBuf>,
    pub cwd: PathBuf,
    pub active: bool,
    pub busy: bool,
    pub compacting: bool,
    pub needs_input: bool,
    pub activity: String,
}

#[derive(Clone, Default)]
struct SessionActivity {
    label: String,
    name: Option<String>,
    needs_input: bool,
}

impl SessionActivity {
    fn observe(&mut self, event: &AgentSessionEvent<'_>) -> bool {
        let label = match event {
            AgentSessionEvent::Agent(pi_agent::AgentEvent::AgentStart)
            | AgentSessionEvent::Agent(pi_agent::AgentEvent::TurnStart) => Some("Working…"),
            AgentSessionEvent::Agent(pi_agent::AgentEvent::ToolExecutionStart { tool_name, .. }) => {
                Some(tool_name.as_str())
            }
            AgentSessionEvent::Agent(pi_agent::AgentEvent::MessageStart { message: pi_ai::Message::Assistant(_) })
            | AgentSessionEvent::Agent(pi_agent::AgentEvent::MessageUpdate {
                message: pi_ai::Message::Assistant(_),
                ..
            }) => Some("Composing response…"),
            AgentSessionEvent::Agent(pi_agent::AgentEvent::MessageEnd {
                message: pi_ai::Message::Assistant(message),
            }) => Some(if message.stop_reason == pi_ai::StopReason::Error { "Response failed" } else { "Working…" }),
            AgentSessionEvent::Agent(pi_agent::AgentEvent::ToolExecutionEnd { .. })
            | AgentSessionEvent::AgentEnd { .. } => Some("Working…"),
            AgentSessionEvent::AgentSettled { aborted } => Some(if *aborted { "Stopped" } else { "Completed" }),
            AgentSessionEvent::CompactionStart { .. } => Some("Compacting context…"),
            AgentSessionEvent::CompactionEnd { aborted, .. } => {
                Some(if *aborted { "Compaction stopped" } else { "Working…" })
            }
            AgentSessionEvent::QueueUpdate { .. } => Some("Queued input"),
            AgentSessionEvent::RunLimit(_) => Some("Run limit reached"),
            AgentSessionEvent::SessionInfoChanged { .. } => None,
            _ => None,
        };
        if let AgentSessionEvent::SessionInfoChanged { name } = event {
            self.name = name.clone();
            return true;
        }
        if let Some(label) = label {
            let changed = self.label != label || self.needs_input;
            self.label = label.into();
            self.needs_input = false;
            changed
        } else {
            false
        }
    }
}

type RuntimeChangeFn = Arc<dyn Fn(SessionRuntimeChange) + Send + Sync>;

/// Background extensions cannot mutate the foreground editor or open foreground dialogs.
struct BackgroundExtensionUi {
    activity: Arc<Mutex<SessionActivity>>,
    change: Option<RuntimeChangeFn>,
}

impl BackgroundExtensionUi {
    fn needs_input(&self) {
        self.activity.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).needs_input = true;
        if let Some(change) = &self.change {
            change(SessionRuntimeChange::Status);
        }
    }
}

#[async_trait]
impl ExtensionUi for BackgroundExtensionUi {
    async fn select(&self, _title: &str, _options: &[String], _opts: DialogOptions) -> Option<String> {
        self.needs_input();
        None
    }

    async fn confirm(&self, _title: &str, _message: &str, _opts: DialogOptions) -> bool {
        self.needs_input();
        false
    }

    async fn input(&self, _title: &str, _placeholder: Option<&str>, _opts: DialogOptions) -> Option<String> {
        self.needs_input();
        None
    }

    async fn editor(&self, _title: &str, _prefill: Option<&str>, _opts: DialogOptions) -> Option<String> {
        self.needs_input();
        None
    }

    fn notify(&self, message: &str, _kind: Option<NotifyType>) {
        let mut activity = self.activity.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        activity.label = message.chars().take(160).collect();
        activity.needs_input = false;
        drop(activity);
        if let Some(change) = &self.change {
            change(SessionRuntimeChange::Status);
        }
    }

    fn set_status(&self, _key: &str, _text: Option<&str>) {}

    fn set_widget(&self, _key: &str, _lines: Option<&[String]>, _placement: Option<WidgetPlacement>) {}

    fn set_title(&self, _title: &str) {}

    fn set_editor_text(&self, _text: &str) {}
}

struct BackgroundSession {
    parts: RuntimeParts,
    activity: Arc<Mutex<SessionActivity>>,
    listener: u64,
}

fn background_bindings(
    session: &Arc<AgentSession>,
    activity: Arc<Mutex<SessionActivity>>,
    change: Option<RuntimeChangeFn>,
) -> ExtensionBindings {
    let abort_session = session.clone();
    ExtensionBindings {
        ui: Arc::new(BackgroundExtensionUi { activity, change }),
        mode: ExtensionMode::Print,
        runtime: None,
        abort: Some(Arc::new(move || abort_session.request_abort())),
        ..ExtensionBindings::default()
    }
}

/// Why a runtime is being created.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionStartReason {
    Startup,
    New,
    Resume,
    Fork,
}

/// What the factory builds a runtime for.
pub struct RuntimeTarget {
    pub cwd: PathBuf,
    pub agent_dir: PathBuf,
    pub session_manager: SessionManager,
    pub reason: SessionStartReason,
    pub previous_session_file: Option<PathBuf>,
    /// Shows the trust prompt for `cwd` when it needs a decision (upstream
    /// `projectTrustContextFactory`); without it the project stays untrusted.
    pub trust_prompt: Option<TrustPromptFn>,
    /// `ctx.ui` of the `project_trust` handlers for `cwd`: the live UI on `/resume`.
    pub trust_ui: Option<TrustUi>,
}

/// An extension UI and mode for `project_trust` handlers (upstream `ProjectTrustContext`).
pub type TrustUi = (Arc<dyn crate::extension_ui::ExtensionUi>, crate::extension_ui::ExtensionMode);

/// Asks the user to pick a project trust option; `None` when dismissed.
pub type TrustPromptFn = Arc<
    dyn Fn(
            crate::resources::trust::ProjectTrustPrompt,
        ) -> BoxFuture<'static, Option<crate::resources::trust::ProjectTrustOption>>
        + Send
        + Sync,
>;

/// A created session with its diagnostics. Its services are `session.services()`.
#[derive(Clone)]
pub struct RuntimeParts {
    pub session: Arc<AgentSession>,
    pub model_fallback_message: Option<String>,
    pub diagnostics: Vec<RuntimeDiagnostic>,
}

/// Creates services and a session for a target cwd and session manager.
pub type RuntimeFactory = Arc<dyn Fn(RuntimeTarget) -> BoxFuture<'static, anyhow::Result<RuntimeParts>> + Send + Sync>;

/// Called with the new session after every replacement, for example to resubscribe.
pub type RebindFn = Arc<dyn Fn(&Arc<AgentSession>) + Send + Sync>;
/// Runs on the runtime before a session is replaced or disposed.
pub type InvalidateFn = Arc<dyn Fn() -> BoxFuture<'static, ()> + Send + Sync>;

/// Adds entries to a new session before it starts (upstream `newSession({ setup })`).
pub type SessionSetupFn = Box<dyn FnOnce(&mut SessionManager) + Send>;

/// Runs on a new session after it is created and before it is bound, as upstream `setup`.
pub type AsyncSetupFn = Box<dyn FnOnce(Arc<AgentSession>) -> BoxFuture<'static, anyhow::Result<()>> + Send>;

/// Whether a `session_before_switch` handler cancelled the switch.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SwitchResult {
    pub cancelled: bool,
}

/// Where a fork starts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ForkPosition {
    /// Before a user message, which goes back to the editor.
    #[default]
    Before,
    /// At the entry, keeping it (used by `/clone`).
    At,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ForkResult {
    pub cancelled: bool,
    /// The text of the user message forked before.
    pub selected_text: Option<String>,
}

fn assert_cwd_exists(session: &SessionManager, fallback: &Path) -> anyhow::Result<()> {
    match missing_session_cwd(session, fallback) {
        Some(missing) => Err(anyhow::Error::new(missing)),
        None => Ok(()),
    }
}

/// `/import` of a file that does not exist.
#[derive(Debug)]
pub struct SessionImportFileNotFound(pub PathBuf);

impl std::fmt::Display for SessionImportFileNotFound {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "File not found: {}", self.0.display())
    }
}

impl std::error::Error for SessionImportFileNotFound {}

enum Replacement {
    Prepared(Box<SessionManager>),
    Resume { path: PathBuf, cwd_override: Option<PathBuf> },
}

pub struct AgentSessionRuntime {
    current: Mutex<RuntimeParts>,
    background: Mutex<Vec<BackgroundSession>>,
    factory: RuntimeFactory,
    rebind: Mutex<Option<RebindFn>>,
    before_invalidate: Mutex<Option<InvalidateFn>>,
    change: Mutex<Option<RuntimeChangeFn>>,
    agent_dir: PathBuf,
    multi_session: AtomicBool,
    operation: AsyncMutex<()>,
    current_activity: Mutex<Arc<Mutex<SessionActivity>>>,
    current_listener: Mutex<Option<u64>>,
}

impl AgentSessionRuntime {
    /// Create the first runtime for `session_manager` with `factory`, kept for replacements.
    pub async fn create(
        factory: RuntimeFactory,
        cwd: &Path,
        agent_dir: &Path,
        session_manager: SessionManager,
    ) -> anyhow::Result<Self> {
        assert_cwd_exists(&session_manager, cwd)?;
        let target = RuntimeTarget {
            cwd: session_manager.cwd().to_path_buf(),
            agent_dir: agent_dir.to_path_buf(),
            session_manager,
            reason: SessionStartReason::Startup,
            previous_session_file: None,
            trust_prompt: None,
            trust_ui: None,
        };
        let parts = factory(target).await?;
        let current_activity =
            Arc::new(Mutex::new(SessionActivity { name: parts.session.session_name(), ..SessionActivity::default() }));
        let current_listener = Self::listen(&parts.session, current_activity.clone(), None);
        Ok(Self {
            current: Mutex::new(parts),
            background: Mutex::new(Vec::new()),
            factory,
            rebind: Mutex::new(None),
            before_invalidate: Mutex::new(None),
            change: Mutex::new(None),
            agent_dir: agent_dir.to_path_buf(),
            multi_session: AtomicBool::new(false),
            operation: AsyncMutex::new(()),
            current_activity: Mutex::new(current_activity),
            current_listener: Mutex::new(Some(current_listener)),
        })
    }

    pub fn session(&self) -> Arc<AgentSession> {
        lock(&self.current).session.clone()
    }

    /// Enable interactive retention of busy sessions across `/resume` and `/new`.
    pub fn set_multi_session(&self, enabled: bool) {
        self.multi_session.store(enabled, Ordering::Release);
    }

    pub fn set_change_callback(&self, callback: Option<RuntimeChangeFn>) {
        *lock(&self.change) = callback;
        let callback = lock(&self.change).clone();
        let session = self.session();
        if let Some(id) = lock(&self.current_listener).take() {
            session.unsubscribe(id);
        }
        *lock(&self.current_listener) = Some(Self::listen(&session, lock(&self.current_activity).clone(), callback));
        let mut background = lock(&self.background);
        for entry in background.iter_mut() {
            entry.parts.session.unsubscribe(entry.listener);
            entry.listener = Self::listen(&entry.parts.session, entry.activity.clone(), lock(&self.change).clone());
        }
    }

    fn listen(
        session: &Arc<AgentSession>,
        activity: Arc<Mutex<SessionActivity>>,
        change: Option<RuntimeChangeFn>,
    ) -> u64 {
        let session_id = session.session_id();
        session.subscribe(move |event| {
            let settled = match event {
                AgentSessionEvent::AgentSettled { .. } => {
                    Some(SessionRuntimeChange::Settled { session_id: session_id.clone() })
                }
                _ => None,
            };
            let compaction_end = match event {
                AgentSessionEvent::CompactionEnd { will_retry, .. } => Some(SessionRuntimeChange::CompactionEnd {
                    session_id: session_id.clone(),
                    will_retry: *will_retry,
                }),
                _ => None,
            };
            let changed = lock(&activity).observe(event);
            if let Some(change) = &change {
                if let Some(compaction_end) = compaction_end {
                    change(compaction_end);
                } else if let Some(settled) = settled {
                    change(settled);
                } else if changed {
                    change(SessionRuntimeChange::Status);
                }
            }
        })
    }

    /// Active and retained sessions, without transcript payloads.
    pub fn session_summaries(&self) -> Vec<SessionSummary> {
        let current = lock(&self.current);
        let activity = lock(&self.current_activity);
        let activity = lock(&*activity);
        let mut sessions = vec![Self::summary(&current.session, true, &activity)];
        drop(activity);
        drop(current);
        let background = lock(&self.background);
        for entry in background.iter() {
            let activity = lock(&entry.activity);
            sessions.push(Self::summary(&entry.parts.session, false, &activity));
        }
        sessions.sort_by_key(|session| !session.active);
        sessions
    }

    fn summary(session: &Arc<AgentSession>, active: bool, activity: &SessionActivity) -> SessionSummary {
        let id = session.session_id();
        let name = match &activity.name {
            Some(name) if !name.trim().is_empty() => name.clone(),
            _ => session
                .cwd()
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| id.chars().take(8).collect()),
        };
        let compacting = session.is_compacting();
        SessionSummary {
            id,
            name,
            path: session.session_file(),
            cwd: session.cwd().to_path_buf(),
            active,
            busy: session.has_active_work(),
            compacting,
            needs_input: activity.needs_input,
            activity: if activity.label.is_empty() { "Idle".into() } else { activity.label.clone() },
        }
    }

    /// Find an active or retained session without materializing its transcript.
    pub fn retained_session(&self, id: &str) -> Option<Arc<AgentSession>> {
        let current = lock(&self.current);
        if current.session.session_id() == id {
            return Some(current.session.clone());
        }
        drop(current);
        let background = lock(&self.background);
        background.iter().find(|entry| entry.parts.session.session_id() == id).map(|entry| entry.parts.session.clone())
    }

    pub fn services(&self) -> AgentSessionServices {
        self.session().services().clone()
    }

    pub fn cwd(&self) -> PathBuf {
        self.session().cwd().to_path_buf()
    }

    pub fn diagnostics(&self) -> Vec<RuntimeDiagnostic> {
        lock(&self.current).diagnostics.clone()
    }

    pub fn model_fallback_message(&self) -> Option<String> {
        lock(&self.current).model_fallback_message.clone()
    }

    pub fn set_rebind_session(&self, rebind: Option<RebindFn>) {
        *lock(&self.rebind) = rebind;
    }

    /// Runs after `session_shutdown`, before the session goes away, so a UI can detach what the
    /// old extensions put in it (upstream `setBeforeSessionInvalidate`).
    pub fn set_before_session_invalidate(&self, before: Option<InvalidateFn>) {
        *lock(&self.before_invalidate) = before;
    }

    async fn teardown_session(&self, session: &Arc<AgentSession>, reason: &str, target: Option<&str>, reset_ui: bool) {
        #[cfg(feature = "onx-native")]
        session.subagents.cancel_all();
        #[cfg(feature = "onx-native")]
        session.cancel_swarm();
        session.abort().await;
        #[cfg(feature = "onx-native")]
        session.subagents.shutdown().await;
        #[cfg(feature = "onx-native")]
        session.shutdown_swarm().await;
        session.emit_session_shutdown(reason, target).await;
        if reset_ui {
            let before_invalidate = lock(&self.before_invalidate).clone();
            if let Some(before_invalidate) = before_invalidate {
                before_invalidate().await;
            }
        }
        session.invalidate_extensions().await;
        if reason == "new" {
            // `/new` does not need the old MCP/ACP servers to be closed before the prompt is usable:
            // detach the close and let it finish in the background (it can take seconds per server).
            let closing = session.clone();
            tokio::spawn(async move { closing.shutdown().await });
        } else {
            session.shutdown().await;
        }
        if let Some(runner) = session.extension_runner() {
            if reason == "quit" { runner.shutdown() } else { runner.restore_apis() }
        }
        session.dispose();
    }

    async fn teardown_current(&self, reason: &str, target: Option<&Path>) {
        let session = self.session();
        let target = target.map(|path| path.display().to_string());
        self.teardown_session(&session, reason, target.as_deref(), true).await;
    }

    fn notify_change(&self, change: SessionRuntimeChange) {
        if let Some(callback) = lock(&self.change).clone() {
            callback(change);
        }
    }

    async fn prune_background_inner(&self) {
        let mut keep = Vec::new();
        let mut remove = Vec::new();
        for entry in std::mem::take(&mut *lock(&self.background)) {
            if entry.parts.session.has_active_work() {
                keep.push(entry);
            } else {
                remove.push(entry);
            }
        }
        *lock(&self.background) = keep;
        for entry in remove {
            entry.parts.session.unsubscribe(entry.listener);
            self.teardown_session(&entry.parts.session, "multi-session", None, false).await;
        }
        self.notify_change(SessionRuntimeChange::Status);
    }

    /// Release completed background sessions; busy ones remain available to `/resume`.
    pub async fn prune_background(&self) {
        let _operation = self.operation.lock().await;
        self.prune_background_inner().await;
    }

    /// Stop and release one retained background session by id or unique id prefix.
    pub async fn stop_background(&self, prefix: &str) -> anyhow::Result<()> {
        let _operation = self.operation.lock().await;
        let entry = {
            let mut background = lock(&self.background);
            let matches: Vec<_> = background
                .iter()
                .enumerate()
                .filter(|(_, entry)| {
                    let id = entry.parts.session.session_id();
                    id == prefix || id.starts_with(prefix)
                })
                .map(|(index, _)| index)
                .collect();
            anyhow::ensure!(matches.len() == 1, "No unique background session matches {prefix}");
            background.remove(matches[0])
        };
        entry.parts.session.unsubscribe(entry.listener);
        self.teardown_session(&entry.parts.session, "stop", None, false).await;
        self.notify_change(SessionRuntimeChange::Status);
        Ok(())
    }

    async fn retain_current(&self) -> anyhow::Result<()> {
        const MAX_BACKGROUND_SESSIONS: usize = 4;
        if lock(&self.background).len() >= MAX_BACKGROUND_SESSIONS {
            anyhow::bail!("multi-session limit reached ({MAX_BACKGROUND_SESSIONS} background sessions)");
        }
        let current = lock(&self.current).clone();
        let session = current.session.clone();
        let activity = lock(&self.current_activity).clone();
        let listener = lock(&self.current_listener).take().expect("active session listener");
        let bindings = background_bindings(&session, activity.clone(), lock(&self.change).clone());
        session.bind_extensions(bindings).await;
        lock(&self.background).push(BackgroundSession { parts: current, activity, listener });
        self.notify_change(SessionRuntimeChange::Status);
        Ok(())
    }

    async fn detach_current(&self, reason: &str, target: Option<&Path>) -> anyhow::Result<bool> {
        if self.multi_session.load(Ordering::Acquire) && self.session().has_active_work() {
            self.retain_current().await?;
            Ok(true)
        } else {
            let session = self.session();
            if let Some(listener) = lock(&self.current_listener).take() {
                session.unsubscribe(listener);
            }
            self.teardown_current(reason, target).await;
            Ok(false)
        }
    }

    /// `session_before_switch` or `session_before_fork`: true when a handler cancelled.
    async fn before_replace(&self, event: serde_json::Value) -> bool {
        let Some(runner) = self.session().extension_runner() else { return false };
        runner.emit(event).await["cancel"].as_bool() == Some(true)
    }

    async fn replace(
        &self,
        session_manager: SessionManager,
        reason: SessionStartReason,
        previous_session_file: Option<PathBuf>,
    ) -> anyhow::Result<()> {
        let source = Replacement::Prepared(Box::new(session_manager));
        self.replace_with(source, reason, previous_session_file, None, None, None).await
    }

    async fn replace_with(
        &self,
        source: Replacement,
        reason: SessionStartReason,
        previous_session_file: Option<PathBuf>,
        setup: Option<AsyncSetupFn>,
        trust_prompt: Option<TrustPromptFn>,
        trust_ui: Option<TrustUi>,
    ) -> anyhow::Result<()> {
        let _operation = self.operation.lock().await;
        self.prune_background_inner().await;
        let reason_name = match reason {
            SessionStartReason::Startup => "startup",
            SessionStartReason::New => "new",
            SessionStartReason::Resume => "resume",
            SessionStartReason::Fork => "fork",
        };
        let current = self.session();
        let (manager, retained_by_path, target_file) = match source {
            Replacement::Prepared(manager) => {
                let path = manager.file().map(Path::to_path_buf);
                (Some(*manager), None, path)
            }
            Replacement::Resume { path, cwd_override } => {
                if cwd_override.is_none() && current.session_file().as_deref() == Some(path.as_path()) {
                    return Ok(());
                }
                let retained = if cwd_override.is_none() {
                    lock(&self.background)
                        .iter()
                        .position(|entry| entry.parts.session.session_file().as_deref() == Some(path.as_path()))
                } else {
                    None
                };
                let manager = if retained.is_none() {
                    let path = path.clone();
                    let manager = tokio::task::spawn_blocking(move || {
                        SessionManager::open_with(&path, None, cwd_override.as_deref())
                    })
                    .await??;
                    assert_cwd_exists(&manager, current.cwd())?;
                    Some(manager)
                } else {
                    None
                };
                (manager, retained, Some(path))
            }
        };
        if manager.as_ref().is_some_and(|manager| current.session_id() == manager.id()) {
            return Ok(());
        }
        let bindings = current.extension_bindings();
        let old_cwd = current.cwd();
        let target_key = target_file.as_ref().map(|path| resolve_path(path));
        let retained = retained_by_path.or_else(|| {
            let background = lock(&self.background);
            background.iter().position(|entry| {
                manager.as_ref().is_some_and(|manager| entry.parts.session.session_id() == manager.id())
                    || entry
                        .parts
                        .session
                        .session_file()
                        .as_ref()
                        .is_some_and(|path| target_key.as_ref() == Some(&resolve_path(path)))
            })
        });
        if self.multi_session.load(Ordering::Acquire)
            && current.has_active_work()
            && retained.is_none()
            && lock(&self.background).len() >= 4
        {
            anyhow::bail!("multi-session limit reached (4 background sessions)");
        }
        let (parts, retained, retained_state) = if let Some(index) = retained {
            let entry = lock(&self.background).remove(index);
            (entry.parts, true, Some((entry.activity, entry.listener)))
        } else {
            let session_manager = manager.expect("non-retained replacement has a session manager");
            let target = RuntimeTarget {
                cwd: session_manager.cwd().to_path_buf(),
                agent_dir: self.agent_dir.clone(),
                session_manager,
                reason,
                previous_session_file: previous_session_file.clone(),
                trust_prompt,
                trust_ui,
            };
            ((self.factory)(target).await?, false, None)
        };
        let session = parts.session.clone();
        if !retained {
            let mut start = serde_json::json!({"type": "session_start", "reason": reason_name});
            if let Some(previous) = &previous_session_file {
                start["previousSessionFile"] = serde_json::json!(previous.display().to_string());
            }
            session.set_session_start_event(start);
            if session.cwd() != old_cwd {
                let (old_cwd, new_cwd) = (old_cwd.display().to_string(), session.cwd().display().to_string());
                session.queue_after_session_start(
                    serde_json::json!({"type": "cwd_changed", "oldCwd": old_cwd, "newCwd": new_cwd}),
                );
            }
        }
        if let Some(setup) = setup {
            setup(session.clone()).await?;
            session.refresh_context();
        }
        let retained_current = self.detach_current(reason_name, target_file.as_deref()).await?;
        if retained_current {
            let before_invalidate = lock(&self.before_invalidate).clone();
            if let Some(before_invalidate) = before_invalidate {
                before_invalidate().await;
            }
        }
        *lock(&self.current) = parts.clone();
        if let Some((activity, listener)) = retained_state {
            *lock(&self.current_activity) = activity;
            *lock(&self.current_listener) = Some(listener);
        } else {
            let activity =
                Arc::new(Mutex::new(SessionActivity { name: session.session_name(), ..SessionActivity::default() }));
            let listener = Self::listen(&session, activity.clone(), lock(&self.change).clone());
            *lock(&self.current_activity) = activity;
            *lock(&self.current_listener) = Some(listener);
        }
        drop(_operation);
        if let Some(bindings) = bindings {
            session.bind_extensions(bindings).await;
        }
        if !Arc::ptr_eq(&self.session(), &session) {
            return Ok(());
        }
        let rebind = lock(&self.rebind).clone();
        if let Some(rebind) = rebind {
            rebind(&session);
        }
        self.notify_change(SessionRuntimeChange::Status);
        Ok(())
    }

    /// Open the session stored in `path` (`/resume`).
    pub async fn switch_session(&self, path: &Path, cwd_override: Option<&Path>) -> anyhow::Result<SwitchResult> {
        self.switch_session_with(path, cwd_override, None).await
    }

    /// [`Self::switch_session`] that asks `trust_prompt` when the session's folder needs a
    /// trust decision; the `project_trust` handlers then get the current session's UI.
    pub async fn switch_session_with(
        &self,
        path: &Path,
        cwd_override: Option<&Path>,
        trust_prompt: Option<TrustPromptFn>,
    ) -> anyhow::Result<SwitchResult> {
        let event = serde_json::json!({
            "type": "session_before_switch",
            "reason": "resume",
            "targetSessionFile": path.display().to_string(),
        });
        if self.before_replace(event).await {
            return Ok(SwitchResult { cancelled: true });
        }
        let previous = self.session().session_file();
        let bindings = trust_prompt.as_ref().and_then(|_| self.session().extension_bindings());
        let trust_ui = bindings.map(|bindings| (bindings.ui, bindings.mode));
        let source =
            Replacement::Resume { path: resolve_path(path), cwd_override: cwd_override.map(Path::to_path_buf) };
        self.replace_with(source, SessionStartReason::Resume, previous, None, trust_prompt, trust_ui).await?;
        Ok(SwitchResult::default())
    }

    /// Start a new session in the same directory (`/new`). `setup` can add entries first.
    pub async fn new_session(
        &self,
        parent_session: Option<String>,
        setup: Option<SessionSetupFn>,
    ) -> anyhow::Result<SwitchResult> {
        let setup = setup.map(|setup| -> AsyncSetupFn {
            Box::new(move |session: Arc<AgentSession>| {
                setup(&mut session.session_manager());
                Box::pin(async { Ok(()) })
            })
        });
        self.new_session_with(parent_session, setup).await
    }

    /// [`Self::new_session`] with a setup that runs on the created session.
    pub async fn new_session_with(
        &self,
        parent_session: Option<String>,
        setup: Option<AsyncSetupFn>,
    ) -> anyhow::Result<SwitchResult> {
        if self.before_replace(serde_json::json!({"type": "session_before_switch", "reason": "new"})).await {
            return Ok(SwitchResult { cancelled: true });
        }
        let current = self.session();
        let previous = current.session_file();
        let (persisted, dir) = {
            let manager = current.session_manager();
            (manager.is_persisted(), manager.session_dir().to_path_buf())
        };
        let options = NewSessionOptions { id: None, parent_session };
        let cwd = self.cwd();
        let session_manager = SessionManager::create_with(&cwd, persisted.then_some(dir.as_path()), options)?;
        let source = Replacement::Prepared(Box::new(session_manager));
        self.replace_with(source, SessionStartReason::New, previous, setup, None, None).await?;
        Ok(SwitchResult::default())
    }

    /// Fork at `entry_id` into a new session. `Before` a user message returns its text.
    pub async fn fork(&self, entry_id: &str, position: ForkPosition) -> anyhow::Result<ForkResult> {
        let position_name = if position == ForkPosition::At { "at" } else { "before" };
        let event = serde_json::json!({"type": "session_before_fork", "entryId": entry_id, "position": position_name});
        if self.before_replace(event).await {
            return Ok(ForkResult { cancelled: true, selected_text: None });
        }
        let current = self.session();
        let (target_leaf, selected_text) = {
            let manager = current.session_manager();
            let entry = manager.get_entry(entry_id).ok_or_else(|| anyhow::anyhow!("Invalid entry ID for forking"))?;
            match (position, entry.data()) {
                (ForkPosition::At, _) => (Some(entry.id().to_string()), None),
                (ForkPosition::Before, EntryData::Message(pi_ai::Message::User(user))) => {
                    (entry.parent_id().map(String::from), Some(user_content_text(&user.content, "")))
                }
                _ => anyhow::bail!("Invalid entry ID for forking"),
            }
        };
        let previous = current.session_file();
        let (persisted, dir) = {
            let manager = current.session_manager();
            (manager.is_persisted(), manager.session_dir().to_path_buf())
        };
        let cwd = self.cwd();
        let session_manager = if persisted {
            let file =
                previous.clone().ok_or_else(|| anyhow::anyhow!("Persisted session is missing a session file"))?;
            match &target_leaf {
                None => {
                    let options = NewSessionOptions { id: None, parent_session: Some(file.display().to_string()) };
                    SessionManager::create_with(&cwd, Some(&dir), options)?
                }
                Some(leaf) => {
                    if !file.exists() {
                        anyhow::bail!(
                            "This session has not been saved yet. Send a message before cloning or forking it."
                        );
                    }
                    let mut manager = SessionManager::open_with(&file, Some(&dir), None)?;
                    manager.create_branched_session(leaf)?;
                    manager
                }
            }
        } else {
            let mut manager = current.session_manager().clone();
            match &target_leaf {
                None => {
                    let parent_session = previous.as_ref().map(|file| file.display().to_string());
                    manager.new_session(NewSessionOptions { id: None, parent_session })?;
                }
                Some(leaf) => {
                    manager.create_branched_session(leaf)?;
                }
            }
            manager
        };
        self.replace(session_manager, SessionStartReason::Fork, previous).await?;
        Ok(ForkResult { cancelled: false, selected_text })
    }

    /// Copy the current branch into a new session (`/clone`, RPC `clone`).
    pub async fn clone_session(&self) -> anyhow::Result<ForkResult> {
        let leaf = self.session().session_manager().leaf_id().map(String::from);
        let leaf = leaf.ok_or_else(|| anyhow::anyhow!("Cannot clone session: no current entry selected"))?;
        self.fork(&leaf, ForkPosition::At).await
    }

    /// Copy a session JSONL file into the session directory and switch to it (`/import`).
    pub async fn import_from_jsonl(&self, input: &Path, cwd_override: Option<&Path>) -> anyhow::Result<SwitchResult> {
        let resolved = resolve_path(&crate::config::expand_tilde(&input.to_string_lossy()));
        if !resolved.exists() {
            return Err(SessionImportFileNotFound(resolved).into());
        }
        let current = self.session();
        let previous = current.session_file();
        let dir = current.session_manager().session_dir().to_path_buf();
        let destination = dir.join(resolved.file_name().unwrap_or_default());
        let event = serde_json::json!({
            "type": "session_before_switch",
            "reason": "resume",
            "targetSessionFile": destination.display().to_string(),
        });
        if self.before_replace(event).await {
            return Ok(SwitchResult { cancelled: true });
        }
        let session_manager = import_session_file(&resolved, &dir, cwd_override)?;
        assert_cwd_exists(&session_manager, &self.cwd())?;
        self.replace(session_manager, SessionStartReason::Resume, previous).await?;
        Ok(SwitchResult::default())
    }

    /// `session_shutdown` (`quit`), then abort and dispose every active and retained session.
    pub async fn dispose(&self) {
        let _operation = self.operation.lock().await;
        self.teardown_current("quit", None).await;
        let background = std::mem::take(&mut *lock(&self.background));
        for entry in background {
            entry.parts.session.unsubscribe(entry.listener);
            self.teardown_session(&entry.parts.session, "quit", None, false).await;
        }
        self.notify_change(SessionRuntimeChange::Status);
    }
}
