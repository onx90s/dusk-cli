//! One member turn: build the member's context, run its tools, post the result, park.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};

use pi_agent::agent_loop::loop_guard_stop;
use pi_agent::{
    AgentContext, AgentEvent, AgentLoopConfig, SharedTool, ToolExecutionMode, combine_usage, run_agent_loop,
};
use pi_ai::{AssistantMessage, ContentBlock, Message, StopReason, Usage};
use serde_json::json;

use super::board::{Member, PostKind, Role};
use super::workspace::{Checkout, Workspace, scoped_target};
use super::{AgentSession, Swarm, lock, prompt, tool_names, tools};

#[derive(Default, Clone)]
struct Collected {
    usage: Usage,
    text: String,
    stop: Option<StopReason>,
    loop_stopped: bool,
    edits: BTreeMap<String, String>,
    changed: Vec<String>,
}

pub(super) async fn run_turn(swarm: &Arc<Swarm>, name: &str) -> anyhow::Result<()> {
    let Some(session) = swarm.session() else { return Ok(()) };
    let Some(member) = swarm.activate(name) else { return Ok(()) };
    let workspace = if matches!(member.role, Role::Worker | Role::Verifier)
        && session.services().resources().project_trusted()
        && tool_names(member.role).iter().any(|name| repo_tool_allowed(&session, name))
    {
        swarm
            .workspace
            .get_or_init(|| {
                Workspace::prepare(session.cwd(), session.services().agent_dir.join("swarm-worktrees").join(&swarm.id))
            })
            .await
            .as_ref()
    } else {
        None
    };
    let checkout = if let Some(workspace) = workspace {
        let id = crate::session::ids::uuid_v7();
        Some(workspace.checkout(&id).await?)
    } else {
        None
    };
    let result = run_member(swarm, &session, &member, workspace.zip(checkout.as_ref())).await;
    if let Some(checkout) = checkout
        && let Err(error) = checkout.discard().await
    {
        swarm.record_error(format!("@{name}: could not remove the temporary checkout: {error:#}"));
    }
    result
}

async fn run_member(
    swarm: &Arc<Swarm>,
    session: &Arc<AgentSession>,
    member: &Member,
    workspace: Option<(&Workspace, &Checkout)>,
) -> anyhow::Result<()> {
    let name = &member.name;
    let cwd = workspace.map_or_else(|| session.cwd(), |(_, checkout)| checkout.cwd());
    let scopes = member.brief.owns.split([',', ';', '\n']).filter_map(normalize_scope).collect::<Vec<_>>();

    let unread_posts = {
        let mut state = lock(&swarm.state);
        let index = state.members.iter().position(|candidate| candidate.name == member.name);
        match index {
            Some(index) => {
                let seqs = std::mem::take(&mut state.members[index].inbox);
                drop(state);
                swarm.board_posts(&seqs)
            }
            None => Vec::new(),
        }
    };
    let digest = swarm.digest();
    let tools = member_tools(swarm, session, member, cwd, workspace.is_some());
    let can_edit = tools.iter().any(|tool| matches!(tool.name(), "edit" | "write")) && !scopes.is_empty();
    let tool_names: Vec<String> = tools.iter().map(|tool| tool.name().to_string()).collect();
    let members = {
        let state = lock(&swarm.state);
        state.members.iter().filter(|other| other.state != super::MemberState::Killed).cloned().collect::<Vec<_>>()
    };
    let digest_root = super::workspace_digest(session.cwd());
    let briefing = prompt::Briefing {
        swarm: &swarm.id,
        task: &{
            let state = lock(&swarm.state);
            state.task.clone()
        },
        member,
        members: members.iter().collect(),
        workspace: &digest_root,
        elapsed_ms: {
            let state = lock(&swarm.state);
            state.started.elapsed().as_millis() as u64
        },
    };
    let mut system = prompt::system_prompt(&briefing, &cwd.display().to_string(), &tool_names);
    if workspace.is_some() {
        system.push_str("\nUse relative paths in this temporary Git checkout. Workers deliver scoped changes when they complete the turn.");
    }
    let turn = prompt::turn_prompt(member, &unread_posts, &digest, tool_names.iter().any(|tool| tool == "bash"));

    let mut config = AgentLoopConfig::new(swarm.model.clone());
    config.loop_recovery_model = Some(crate::onx_defaults::loop_recovery_model(session.model_runtime()));
    config.loop_advisor =
        Some(crate::agent_session::hooks::loop_advisor_usage(Arc::downgrade(session), session.session_id()));
    config.loop_recovery_limit =
        Some(crate::agent_session::hooks::loop_recovery_limit(Arc::downgrade(session), session.session_id()));
    config.reasoning = Some(swarm.thinking_for(member.role, member.turns == 0));
    config.fast = session.fast_mode();
    config.session_id = Some(format!("{}-{}", swarm.id, member.name));
    config.stream_fn = Some(session.stream_fn().clone());
    config.tool_execution = ToolExecutionMode::Sequential;
    config.before_tool_call =
        Some(scope_guard(Arc::downgrade(session), cwd.to_path_buf(), scopes.clone(), workspace.is_some()));

    let mut context = AgentContext {
        system_prompt: Some(crate::system_prompt::with_reasoning_language(&system)),
        messages: member.transcript.clone(),
        tools,
    };
    let collected = Arc::new(Mutex::new(Collected::default()));
    let sink = collected.clone();
    let activity = swarm.clone();
    let activity_name = member.name.clone();
    let listener = pi_agent::sync_sink(move |event| match event {
        AgentEvent::ToolExecutionStart { tool_call_id, tool_name, args, .. } => {
            let target = ["path", "command", "pattern"]
                .iter()
                .find_map(|key| args.get(*key).and_then(serde_json::Value::as_str))
                .unwrap_or_default();
            let label: String = target.lines().next().unwrap_or_default().chars().take(40).collect();
            activity.note_working(&activity_name, format!("{tool_name} {label}").trim().to_string());
            if matches!(tool_name.as_str(), "edit" | "write") {
                lock(&sink).edits.insert(tool_call_id, target.to_string());
            }
        }
        AgentEvent::ToolExecutionEnd { tool_call_id, is_error, .. } => {
            let mut collected = lock(&sink);
            if let Some(path) = collected.edits.remove(&tool_call_id)
                && !is_error
                && !collected.changed.contains(&path)
            {
                collected.changed.push(path);
            }
        }
        AgentEvent::MessageEnd { message: Message::Assistant(assistant) } => {
            let mut collected = lock(&sink);
            collected.usage = combine_usage(&collected.usage, &assistant.usage);
            collected.stop = Some(assistant.stop_reason);
            let stopped = loop_guard_stop(&assistant);
            collected.loop_stopped = stopped.is_some();
            let text = stopped.map_or_else(|| assistant_text(&assistant), |reason| format!("Blocked. {reason}"));
            if !text.trim().is_empty() {
                collected.text = text;
            }
        }
        _ => {}
    });

    let cancel = member.cancel.clone();
    let deadline = tokio::time::Instant::now() + swarm.remaining_turn_budget();
    let run = run_agent_loop(vec![Message::user(turn)], &mut context, &config, listener.clone(), cancel.clone());
    let mut timed_out = tokio::time::timeout_at(deadline, run).await.is_err();
    if !timed_out && workspace.is_none() && member.role == Role::Worker && can_edit && !cancel.is_cancelled() && {
        let collected = lock(&collected);
        collected.changed.is_empty() && !collected.loop_stopped
    } {
        let nudge = "You changed no file this turn. If the brief requires a change, use the assigned tools and report the result.";
        let retry = run_agent_loop(vec![Message::user(nudge)], &mut context, &config, listener, cancel.clone());
        timed_out = tokio::time::timeout_at(deadline, retry).await.is_err();
    }
    if timed_out {
        cancel.cancel();
        swarm.post(
            "monitor",
            PostKind::Question,
            &format!("@{name} reached its turn time limit. @coordinator: reassign any remaining work."),
            Some(vec!["coordinator".into()]),
        );
    }

    let messages = context.messages;
    let (usage, text, stop, mut touched) = {
        let mut collected = lock(&collected);
        (collected.usage, std::mem::take(&mut collected.text), collected.stop, std::mem::take(&mut collected.changed))
    };
    if member.role == Role::Coordinator && member.turns == 0 {
        swarm.announce(&text);
    }

    // Keep the member's own conversation so the next mention continues where this turn stopped.
    {
        let mut state = lock(&swarm.state);
        if let Some(index) = state.members.iter().position(|candidate| candidate.name == member.name) {
            state.members[index].transcript = messages.clone();
        }
    }
    persist_transcript(swarm, &member.name, &messages);

    if cancel.is_cancelled() {
        swarm.park(&member.name, &text, usage);
        return Ok(());
    }
    let finished = {
        let state = lock(&swarm.state);
        state.finished
    };
    if !finished {
        if member.role == Role::Worker
            && let Some((workspace, checkout)) = workspace
        {
            touched.clear();
            if matches!(stop, Some(StopReason::Stop)) {
                match workspace.deliver(checkout, &scopes, &cancel).await {
                    Ok(changed) => touched = changed,
                    Err(error) => {
                        swarm.park(name, &text, usage);
                        return Err(error);
                    }
                }
            }
        }
        let kind = match member.role {
            Role::Worker if !touched.is_empty() => PostKind::Delivery,
            Role::Worker if text.to_ascii_lowercase().contains("blocked") => PostKind::Question,
            Role::Worker => PostKind::Update,
            Role::Verifier if is_verdict(&text) => PostKind::Verdict,
            Role::Verifier => PostKind::Note,
            Role::Coordinator => PostKind::Update,
            Role::Monitor => PostKind::Note,
        };
        let tool_post = {
            let state = lock(&swarm.state);
            state
                .members
                .iter()
                .find(|candidate| candidate.name == member.name)
                .and_then(|member| member.posted_in_turn.clone())
        };
        if kind == PostKind::Delivery {
            swarm.post(name, kind, &format!("DELIVERY ({}) — {text}", touched.join(", ")), None);
        } else if !text.trim().is_empty()
            && !covers(&text, tool_post.as_deref())
            && !is_noise(&member.role, &text)
            && !is_repeat(swarm, member, &text)
        {
            swarm.post(name, kind, &text, None);
        }
    }
    swarm.park(&member.name, &text, usage);
    Ok(())
}

/// A post that judges deliveries is a verdict, wherever the `PASS`/`FAIL` appears in it; anything
/// else the verifier says is a note and must not wake the workers.
fn is_verdict(text: &str) -> bool {
    !super::board::verdicts(text).is_empty()
}

/// Whether the final message only repeats what the board tool already posted this turn.
fn covers(text: &str, tool_post: Option<&str>) -> bool {
    let Some(post) = tool_post else { return false };
    let head = |value: &str| value.trim().chars().take(120).collect::<String>();
    let (text, post) = (head(text), head(post));
    !text.is_empty() && (post.contains(&text) || text.contains(&post))
}

/// Acknowledgements and stand-by notes are not progress; they would wake the whole team for nothing.
fn is_noise(role: &Role, text: &str) -> bool {
    if !matches!(role, Role::Worker | Role::Coordinator) || text.chars().count() > 400 {
        return false;
    }
    let lower = text.to_ascii_lowercase();
    [
        "standing by",
        "no action needed",
        "no action taken",
        "nothing to act on",
        "no changes made",
        "nothing to do",
        "acknowledg",
        "as instructed",
        "parked and silent",
        "nothing new",
    ]
    .iter()
    .any(|phrase| lower.contains(phrase))
}

/// The previous post is not repeated, so a member that only echoed the board does not spam it.
fn is_repeat(swarm: &Arc<Swarm>, member: &Member, text: &str) -> bool {
    let state = lock(&swarm.state);
    state.posts.iter().rev().find(|post| post.from == member.name).is_some_and(|post| post.text.trim() == text.trim())
}

fn repo_tool_allowed(session: &AgentSession, name: &str) -> bool {
    let tools = lock(&session.tools);
    tools.is_builtin(name)
        && tools.is_allowed(name)
        && tools.registry.active_names().iter().any(|active| active == name)
}

/// Recheck the parent tool policy and the member's allowed write paths before executing a call.
fn scope_guard(
    session: Weak<AgentSession>,
    cwd: PathBuf,
    scopes: Vec<PathBuf>,
    isolated: bool,
) -> pi_agent::BeforeToolCallFn {
    Arc::new(move |call, _cancel| {
        let tool = call.tool_call.name.as_str();
        let blocked = if tool.starts_with("swarm_") {
            None
        } else if !session.upgrade().is_some_and(|session| repo_tool_allowed(&session, tool))
            || (tool == "bash" && !isolated)
        {
            Some("The parent session or checkout policy does not grant this tool.")
        } else if matches!(tool, "edit" | "write")
            && !call
                .tool_call
                .arguments
                .get("path")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|path| scoped_target(Path::new(path), &cwd, &scopes))
        {
            Some("The target is outside your assigned files. Ask the coordinator to reassign the work.")
        } else {
            None
        };
        Box::pin(async move {
            blocked.map(|reason| pi_agent::BeforeToolCallResult {
                block: true,
                reason: Some(reason.into()),
                ..Default::default()
            })
        })
    })
}

/// The brief accepts repository-relative paths, including quoted paths with spaces.
fn normalize_scope(raw: &str) -> Option<PathBuf> {
    let trimmed = raw.trim().trim_matches(['\x60', '"', '\'', '(', ')', '[', ']', '{', '}']);
    let trimmed = trimmed.trim_start_matches("./").trim_end_matches("/**").trim_end_matches("/*").trim_end_matches('/');
    let path = Path::new(trimmed);
    (!trimmed.is_empty() && path.components().all(|part| matches!(part, std::path::Component::Normal(_))))
        .then(|| path.to_path_buf())
}

/// Only role-specific repository tools already active in the parent are available to members.
fn member_tools(
    swarm: &Arc<Swarm>,
    session: &AgentSession,
    member: &Member,
    cwd: &Path,
    isolated: bool,
) -> Vec<SharedTool> {
    let custom = lock(&session.tools).tool_options.clone();
    let mut options = custom.unwrap_or_else(|| crate::tools::ToolsOptions::from_settings(session.settings()));
    if options.bash.operations.is_none() && options.bash.sandbox.is_none() {
        let settings = session.settings().clone();
        options.bash.sandbox = Some(crate::tools::SandboxPolicy::guarded(
            cwd.to_path_buf(),
            Arc::new(move || settings.bash_sandbox() != crate::settings::schema::BashSandboxMode::Off),
        ));
    }
    let mut tools: Vec<SharedTool> = tool_names(member.role)
        .iter()
        .filter(|name| (**name != "bash" || isolated) && repo_tool_allowed(session, name))
        .filter_map(|name| crate::tools::create_tool_with_options(name, cwd, &options))
        .collect();
    tools.extend(tools::board_tools(swarm, &member.name, member.role));
    tools
}

fn persist_transcript(swarm: &Arc<Swarm>, name: &str, messages: &[Message]) {
    let Some(dir) = &swarm.dir else { return };
    let path = dir.join(format!("{name}.jsonl"));
    let mut bytes = Vec::new();
    for message in messages {
        let (role, text) = match message {
            Message::User(user) => ("user", user.content.text()),
            Message::Assistant(assistant) => ("assistant", assistant_text(assistant)),
            Message::ToolResult(result) => ("tool", result.content.iter().filter_map(ContentBlock::as_text).collect()),
            _ => continue,
        };
        if let Ok(line) = serde_json::to_vec(&json!({ "role": role, "text": text })) {
            bytes.extend(line);
            bytes.push(b'\n');
        }
    }
    if !bytes.is_empty() {
        let _ = std::fs::write(path, bytes);
    }
}

fn assistant_text(assistant: &AssistantMessage) -> String {
    assistant.content.iter().filter_map(ContentBlock::as_text).collect::<Vec<_>>().join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_brief_accepts_relative_paths_but_rejects_absolute_paths_and_parent_components() {
        assert_eq!(normalize_scope(" \"src/my file.rs\" ").as_deref(), Some(Path::new("src/my file.rs")));
        assert_eq!(normalize_scope("(src/**)").as_deref(), Some(Path::new("src")));
        assert!(normalize_scope("/etc").is_none());
        assert!(normalize_scope("src/../outside").is_none());
    }
}
