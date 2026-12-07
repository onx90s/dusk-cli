//! `AgentSession` integration, model/thinking selection, workspace digest, and `SwarmSlot`.

use std::fs;
use std::sync::{Arc, Mutex};

use anyhow::{Context as _, ensure};
use pi_ai::{Model, ThinkingLevel};
use tokio::sync::Notify;

use super::board::{Brief, Member, PostKind, PostView, Role, SwarmSnapshot};
use super::helpers::spawn_actor;
use super::{SWARM_MODEL, SWARM_PROVIDER, Swarm};
use crate::agent_session::{AgentSession, lock};

// -- AgentSession surface ------------------------------------------------------------------

impl AgentSession {
    pub(crate) fn swarm(&self) -> Option<Arc<Swarm>> {
        lock(&self.swarm.inner).clone()
    }

    pub(super) fn swarm_handle(&self) -> anyhow::Result<Arc<Swarm>> {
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

    pub(in crate::agent_session) fn cancel_swarm(&self) {
        if let Some(swarm) = self.swarm() {
            swarm.stop("the session closed");
        }
    }

    pub(in crate::agent_session) async fn shutdown_swarm(&self) {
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

pub(super) fn title_from(task: &str) -> String {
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
    pub(super) inner: Mutex<Option<Arc<Swarm>>>,
}
