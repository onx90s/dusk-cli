//! Multi-model orchestration execution engine:
//! - Front-door direct agent (`fast_worker`, the user's configured simple-task role) behaves like a
//!   normal Dusk agent with full session tools (including background `bash`) for conversation,
//!   operational commands, and quick edits, calling `delegate_to_orchestrator` only for larger
//!   multi-file projects/features.
//! - Organized Markdown handoffs under `<cwd>/.dusk/orchestrator/<code>-<project>/` with lazy
//!   subfolders (`02-execucao/`, `03-revisao/rodada-<N>/`, `correcoes/`).
//! - High-throughput execution: parallel waves (`depends_on` + disjoint `files`), `Parallel` tool
//!   execution inside workers, warm session reuse per role (preserving prompt cache), compact
//!   `O(deps)` briefings, adaptive low thinking for mechanical recovery, and deterministic
//!   pre-review verification.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use async_trait::async_trait;
use futures::future::join_all;
use pi_agent::{
    AgentContext, AgentEvent, AgentLoopConfig, AgentTool, AgentToolResult, BeforeToolCallResult, SharedTool,
    ToolExecutionMode, ToolUpdateCallback, combine_usage, run_agent_loop, run_agent_loop_continue,
};
use pi_ai::models::clamp_thinking_level;
use pi_ai::retry::{is_retryable_assistant_error, retry_delay_ms};
use pi_ai::{
    AssistantMessage, AssistantMessageEvent, ContentBlock, JsonObject, Message, Model, StopReason, ThinkingLevel,
    ToolCall, ToolResultMessage, Usage, UserContent, UserMessage, is_context_overflow,
};
use serde_json::{Value, json};
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use super::handoff::{
    DeliverySummary, FrontdoorDecision, HandoffDir, PlanParseResult, RunCheckpoint, TaskCheckpoint, TaskStatus,
    extract_fenced_block, extract_verification_commands, fix_brief_markdown, frontdoor_system_prompt,
    parse_frontdoor_decision, parse_plan_tasks_result, parse_review_verdict, planner_system_prompt,
    planner_tasks_recovery_prompt, planner_user_prompt, reviewer_continuation_prompt, reviewer_system_prompt,
    reviewer_user_prompt, salvage_truncated_json_tasks, schedule_fix_waves, schedule_task_waves, strip_fenced_block,
    summarize_delivery, worker_system_prompt, worker_task_brief_markdown, worker_task_continuation_markdown,
};
use super::{MODEL_ID, OrchestratorRole, PROVIDER, ResolvedRoster, ResolvedSlot, resolve_roster};
use crate::agent_session::{AgentSession, lock};
use crate::app::{format_no_api_key_found_message, oauth_failed_message};

const PLANNER_TOOLS: &[&str] = &["read", "grep", "find", "ls", "web_search", "open_page"];
const REVIEWER_EXTRA_TOOLS: &[&str] = &["bash", "powershell"];
const RECURSIVE_TOOLS: &[&str] =
    &["Agent", "SubagentWorkflow", "get_subagent_result", "list_subagents", "stop_subagent", "steer_subagent"];
const DELEGATE_TOOL_NAME: &str = "delegate_to_orchestrator";
const WORKER_SHELL_DEFAULT_TIMEOUT_SECS: f64 = 180.0;
const VERIFY_CMD_TIMEOUT_SECS: u64 = 90;
const HEARTBEAT_INTERVAL_SECS: u64 = 2;

#[derive(Clone, Debug)]
struct DelegationRequest {
    project_slug: String,
    intro: String,
    resume_last: bool,
}

struct DelegateToOrchestratorTool {
    captured: Arc<Mutex<Option<DelegationRequest>>>,
}

#[async_trait]
impl AgentTool for DelegateToOrchestratorTool {
    fn name(&self) -> &str {
        DELEGATE_TOOL_NAME
    }

    fn description(&self) -> &str {
        "Aciona o fluxo multi-modelo completo (Planejador / Revisor + Executores) APENAS para criar novos projetos/apps/cenas, implementar mudanças complexas/multi-arquivo, ou retomar um projeto anterior incompleto. NUNCA chame esta ferramenta para conversa normal, perguntas, iniciar/parar servidores ou rodar comandos simples, ler/listar arquivos ou edições pontuais — resolva isso diretamente com suas próprias ferramentas."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "project_slug": {
                    "type": "string",
                    "description": "Slug curto em kebab-case (2 a 4 palavras) descrevendo o projeto ou tarefa, ex.: 'casa-3d-threejs', 'sistema-login'."
                },
                "intro": {
                    "type": "string",
                    "description": "1 a 2 frases naturais avisando o usuário que o projeto está sendo passado para o Planejador e os Executores."
                },
                "resume_last": {
                    "type": "boolean",
                    "description": "Defina como true apenas quando o usuário pedir para continuar/retomar uma execução anterior incompleta já listada no contexto."
                }
            },
            "required": ["project_slug"]
        })
    }

    async fn execute(
        &self,
        _tool_call_id: &str,
        args: Value,
        _cancel: CancellationToken,
        _on_update: ToolUpdateCallback,
    ) -> anyhow::Result<AgentToolResult> {
        let project_slug = args.get("project_slug").and_then(Value::as_str).unwrap_or_default().trim().to_string();
        let intro = args.get("intro").and_then(Value::as_str).unwrap_or_default().trim().to_string();
        let resume_last = args.get("resume_last").and_then(Value::as_bool).unwrap_or(false);
        *lock(&self.captured) = Some(DelegationRequest { project_slug, intro, resume_last });
        Ok(AgentToolResult { terminate: true, ..AgentToolResult::text("Delegando projeto para o Planejador.") })
    }
}

type ProgressCallback = Arc<dyn Fn(String) + Send + Sync>;

#[derive(Default)]
struct RoleOutcome {
    text: String,
    usage: Usage,
    stop_reason: StopReason,
    error_message: Option<String>,
    retryable_error: bool,
    tool_calls: usize,
    changed_files: Vec<String>,
}

#[derive(Default)]
struct RoleMetricEntry {
    elapsed_ms: u64,
    usage: Usage,
    phases: usize,
}

#[derive(Default)]
struct RoleMetrics {
    entries: HashMap<OrchestratorRole, RoleMetricEntry>,
}

impl RoleMetrics {
    fn record(&mut self, role: OrchestratorRole, elapsed_ms: u64, usage: &Usage) {
        let entry = self.entries.entry(role).or_default();
        entry.elapsed_ms = entry.elapsed_ms.saturating_add(elapsed_ms);
        entry.usage = combine_usage(&entry.usage, usage);
        entry.phases += 1;
    }

    fn render_markdown(&self, roster: &ResolvedRoster) -> String {
        let mut lines = Vec::new();
        for role in OrchestratorRole::ALL {
            let Some(entry) = self.entries.get(&role) else {
                continue;
            };
            if entry.phases == 0 {
                continue;
            }
            let dur = format_duration_ms(entry.elapsed_ms);
            let tokens = format_usage_compact(&entry.usage);
            lines.push(format!("- **{}** (`{}`): `{dur}`{tokens}", role.label(), roster.slot(role).display_ref(),));
        }
        if lines.is_empty() { String::new() } else { format!("\n\n**Resumo por papel:**\n{}", lines.join("\n")) }
    }
}

fn format_duration_ms(ms: u64) -> String {
    let secs = ms / 1000;
    if secs >= 60 {
        format!("{}m {:02}s", secs / 60, secs % 60)
    } else if secs >= 1 {
        format!("{secs}s")
    } else {
        format!("{ms}ms")
    }
}

fn format_token_count(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.1}k", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

fn format_usage_compact(usage: &Usage) -> String {
    let input = usage.input.saturating_add(usage.cache_read).saturating_add(usage.cache_write);
    let output = usage.output;
    if input == 0 && output == 0 {
        return String::new();
    }
    let cost = if usage.cost.total > 0.0005 { format!(" · ${:.4}", usage.cost.total) } else { String::new() };
    format!(" · `{} in / {} out`{cost}", format_token_count(input), format_token_count(output))
}

/// Pick a distinct fallback model from the configured roster when a role exhausts transient retries.
fn fallback_slot_for(
    roster: &ResolvedRoster,
    failed_role: OrchestratorRole,
) -> Option<(OrchestratorRole, &ResolvedSlot)> {
    let failed = roster.slot(failed_role);
    let order = match failed_role {
        OrchestratorRole::Builder => [OrchestratorRole::Planner, OrchestratorRole::FastWorker],
        OrchestratorRole::FastWorker => [OrchestratorRole::Builder, OrchestratorRole::Planner],
        OrchestratorRole::Planner => [OrchestratorRole::Builder, OrchestratorRole::FastWorker],
    };
    for candidate_role in order {
        let candidate = roster.slot(candidate_role);
        if candidate.model.provider != failed.model.provider || candidate.model.id != failed.model.id {
            return Some((candidate_role, candidate));
        }
    }
    None
}

/// Reusable session for one orchestrator role across sequential waves/fixes so the model keeps
/// its prior file reads and provider prompt cache instead of cold-starting every task.
struct WarmRoleSession {
    role_session_id: String,
    context: AgentContext,
    last_seen_delivery_idx: usize,
}

struct LiveActivity {
    phase: String,
    tool_calls: usize,
    started_at: Instant,
}

fn assistant_text(message: &AssistantMessage) -> String {
    let mut parts = Vec::new();
    for block in &message.content {
        if let ContentBlock::Text { text, .. } = block
            && !text.trim().is_empty()
        {
            parts.push(text.as_str());
        }
    }
    parts.join("\n")
}

fn user_text_and_images(messages: &[Message]) -> (String, Vec<ContentBlock>) {
    let mut texts = Vec::new();
    let mut images = Vec::new();
    for message in messages {
        match message {
            Message::User(user) => match &user.content {
                UserContent::Text(text) => {
                    if !text.trim().is_empty() {
                        texts.push(text.clone());
                    }
                }
                UserContent::Blocks(blocks) => {
                    for block in blocks {
                        match block {
                            ContentBlock::Text { text, .. } if !text.trim().is_empty() => texts.push(text.clone()),
                            ContentBlock::Image { .. } => images.push(block.clone()),
                            _ => {}
                        }
                    }
                }
            },
            Message::Custom(custom) => {
                if let Some(text) = custom.fields.get("content").and_then(Value::as_str)
                    && !text.trim().is_empty()
                {
                    texts.push(text.to_string());
                }
            }
            _ => {}
        }
    }
    (texts.join("\n\n"), images)
}

fn recent_conversation_context(messages: &[Message]) -> Option<String> {
    let mut lines = Vec::new();
    for message in messages.iter().rev() {
        match message {
            Message::User(user) => {
                let text = crate::agent_session::listener::content_text(&user.content);
                if !text.trim().is_empty() {
                    lines.push(format!("### Usuário\n\n{}", truncate_chars(text.trim(), 1200)));
                }
            }
            Message::Assistant(assistant) => {
                let text = assistant_text(assistant);
                if !text.trim().is_empty() {
                    lines.push(format!("### Assistente\n\n{}", truncate_chars(text.trim(), 1200)));
                }
            }
            _ => {}
        }
        if lines.len() >= 8 {
            break;
        }
    }
    lines.reverse();
    (!lines.is_empty()).then(|| lines.join("\n\n"))
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() { format!("{prefix}\n…[truncado]") } else { prefix }
}

fn tail_chars(text: &str, max_chars: usize) -> String {
    let count = text.chars().count();
    if count <= max_chars {
        return text.to_string();
    }
    let skipped = count - max_chars;
    let tail: String = text.chars().skip(skipped).collect();
    format!("…[omitidos {skipped} chars]\n{tail}")
}

fn tool_target_preview(args: &Value) -> String {
    let raw = ["path", "file_path", "command", "pattern", "query", "url"]
        .iter()
        .find_map(|key| args.get(*key).and_then(Value::as_str))
        .unwrap_or_default();
    let first_line = raw.lines().next().unwrap_or_default().trim();
    let mut chars = first_line.chars();
    let prefix: String = chars.by_ref().take(56).collect();
    if chars.next().is_some() { format!("{prefix}…") } else { prefix }
}

fn planner_tools(all: &[SharedTool]) -> Vec<SharedTool> {
    all.iter().filter(|tool| PLANNER_TOOLS.contains(&tool.name())).cloned().collect()
}

fn isolate_shell_tool(session: &AgentSession, tool: &SharedTool) -> SharedTool {
    if matches!(tool.name(), "bash" | "powershell")
        && let Some(isolated) = session.orchestrator_shell_tool(tool.name(), WORKER_SHELL_DEFAULT_TIMEOUT_SECS)
    {
        return isolated;
    }
    tool.clone()
}

fn reviewer_tools(session: &AgentSession, all: &[SharedTool]) -> Vec<SharedTool> {
    all.iter()
        .filter(|tool| PLANNER_TOOLS.contains(&tool.name()) || REVIEWER_EXTRA_TOOLS.contains(&tool.name()))
        .map(|tool| isolate_shell_tool(session, tool))
        .collect()
}

fn frontdoor_tools(all: &[SharedTool], delegate_tool: SharedTool) -> Vec<SharedTool> {
    let mut tools: Vec<SharedTool> =
        all.iter().filter(|tool| !RECURSIVE_TOOLS.contains(&tool.name())).cloned().collect();
    tools.push(delegate_tool);
    tools
}

fn worker_tools(session: &AgentSession, all: &[SharedTool]) -> Vec<SharedTool> {
    all.iter()
        .filter(|tool| !RECURSIVE_TOOLS.contains(&tool.name()))
        .map(|tool| isolate_shell_tool(session, tool))
        .collect()
}

fn relative_display(cwd: &Path, path: &Path) -> String {
    path.strip_prefix(cwd)
        .map(|rel| rel.to_string_lossy().replace('\\', "/"))
        .unwrap_or_else(|_| path.display().to_string())
}

fn json_object(value: Value) -> JsonObject {
    match value {
        Value::Object(map) => map,
        _ => JsonObject::new(),
    }
}

/// Ensure every provider used by the configured 3-role roster has usable auth.
pub(crate) async fn ensure_roster_auth(session: &AgentSession) -> Result<super::ResolvedRoster> {
    let saved = session.settings().orchestrator_settings();
    let roster = resolve_roster(&saved, session.model_runtime(), None)?;
    let runtime = session.model_runtime();
    let mut checked = HashSet::new();
    for role in super::OrchestratorRole::ALL {
        let provider = roster.slot(role).model.provider.as_str();
        if !checked.insert(provider.to_string()) {
            continue;
        }
        if runtime.has_configured_auth(provider) || runtime.check_auth(provider).await {
            continue;
        }
        if runtime.is_using_oauth(provider).await {
            anyhow::bail!("{} ({provider}): {}", role.label(), oauth_failed_message(provider));
        }
        anyhow::bail!("{} ({provider}): {}", role.label(), format_no_api_key_found_message(provider));
    }
    Ok(roster)
}

/// Coordinates multi-turn session events (conversational assistant turns + delegated tool cards)
/// so the orchestrator speaks naturally in real time while delegated work runs live underneath.
struct OrchestratorEmitter<'a> {
    session: &'a AgentSession,
    model: Model,
    run_messages: Vec<Message>,
    total_usage: Usage,
    turn_open: bool,
}

impl<'a> OrchestratorEmitter<'a> {
    fn begin(session: &'a AgentSession, model: Model, incoming: Vec<Message>) -> Self {
        session.agent().update_state(|state| {
            state.is_streaming = true;
            state.error_message = None;
            state.messages.extend(incoming.iter().cloned());
        });
        session.on_agent_event(&AgentEvent::AgentStart);
        for message in &incoming {
            session.on_agent_event(&AgentEvent::MessageStart { message: message.clone() });
            session.on_agent_event(&AgentEvent::MessageEnd { message: message.clone() });
        }
        // Start the first turn immediately so Dusk shows the Thinking spinner right away.
        session.on_agent_event(&AgentEvent::TurnStart);
        Self { session, model, run_messages: incoming, total_usage: Usage::default(), turn_open: true }
    }

    fn ensure_turn_open(&mut self) {
        if !self.turn_open {
            self.session.on_agent_event(&AgentEvent::TurnStart);
            self.turn_open = true;
        }
    }

    fn add_usage(&mut self, usage: &Usage) {
        self.total_usage = combine_usage(&self.total_usage, usage);
    }

    fn make_assistant(&self, text: &str, tool_calls: Vec<ToolCall>, stop_reason: StopReason) -> AssistantMessage {
        let mut assistant = AssistantMessage::empty(&self.model);
        assistant.provider = PROVIDER.to_string();
        assistant.model = MODEL_ID.to_string();
        assistant.stop_reason = stop_reason;
        assistant.timestamp = pi_ai::now_ms();
        let mut content = Vec::new();
        if !text.is_empty() {
            content.push(ContentBlock::text(text));
        }
        for call in tool_calls {
            content.push(ContentBlock::ToolCall(call));
        }
        assistant.content = content;
        assistant
    }
}

fn emit_assistant_tool_turn(
    session: &AgentSession,
    orch_model: &Model,
    lead_text: &str,
    tool_calls: Vec<ToolCall>,
) -> Message {
    let mut assistant = AssistantMessage::empty(orch_model);
    assistant.provider = PROVIDER.to_string();
    assistant.model = MODEL_ID.to_string();
    assistant.stop_reason = StopReason::ToolUse;
    assistant.timestamp = pi_ai::now_ms();
    let mut content = Vec::new();
    if !lead_text.is_empty() {
        content.push(ContentBlock::text(lead_text));
    }
    for call in tool_calls {
        content.push(ContentBlock::ToolCall(call));
    }
    assistant.content = content;

    if lead_text.is_empty() {
        let msg = Message::Assistant(assistant);
        session.agent().update_state(|state| {
            state.streaming_message = Some(msg.clone());
        });
        session.on_agent_event(&AgentEvent::MessageStart { message: msg.clone() });
        session.agent().update_state(|state| {
            state.messages.push(msg.clone());
            state.streaming_message = None;
        });
        session.on_agent_event(&AgentEvent::MessageEnd { message: msg.clone() });
        return msg;
    }

    let mut partial = AssistantMessage::empty(orch_model);
    partial.provider = PROVIDER.to_string();
    partial.model = MODEL_ID.to_string();
    partial.content = vec![ContentBlock::text("")];

    session.agent().update_state(|state| {
        state.streaming_message = Some(Message::Assistant(partial.clone()));
    });
    session.on_agent_event(&AgentEvent::MessageStart { message: Message::Assistant(partial.clone()) });
    session.on_agent_event(&AgentEvent::MessageUpdate {
        message: Message::Assistant(partial.clone()),
        assistant_message_event: AssistantMessageEvent::TextStart { content_index: 0, partial: partial.clone() },
    });
    session.agent().update_state(|state| {
        state.streaming_message = Some(Message::Assistant(assistant.clone()));
    });
    session.on_agent_event(&AgentEvent::MessageUpdate {
        message: Message::Assistant(assistant.clone()),
        assistant_message_event: AssistantMessageEvent::TextDelta {
            content_index: 0,
            delta: lead_text.to_string(),
            partial: assistant.clone(),
        },
    });
    session.on_agent_event(&AgentEvent::MessageUpdate {
        message: Message::Assistant(assistant.clone()),
        assistant_message_event: AssistantMessageEvent::TextEnd {
            content_index: 0,
            content: lead_text.to_string(),
            partial: assistant.clone(),
        },
    });

    let msg = Message::Assistant(assistant);
    session.agent().update_state(|state| {
        state.messages.push(msg.clone());
        state.streaming_message = None;
    });
    session.on_agent_event(&AgentEvent::MessageEnd { message: msg.clone() });
    msg
}

impl<'a> OrchestratorEmitter<'a> {
    /// Emit one conversational assistant message with delegated tool calls, ready for live
    /// `ToolExecutionStart` / `ToolExecutionUpdate` / `ToolExecutionEnd` events underneath.
    fn start_delegation_turn(&mut self, lead_text: &str, tool_calls: Vec<ToolCall>) -> Message {
        self.ensure_turn_open();
        let msg = emit_assistant_tool_turn(self.session, &self.model, lead_text, tool_calls);
        self.run_messages.push(msg.clone());
        msg
    }

    fn emit_tool_start(&self, call: &ToolCall) {
        self.session.on_agent_event(&AgentEvent::ToolExecutionStart {
            tool_call_id: call.id.clone(),
            tool_name: call.name.clone(),
            args: Value::Object(call.arguments.clone()),
            parent_tool_call_id: None,
        });
    }

    fn emit_tool_update(&self, call: &ToolCall, status_line: &str) {
        self.session.on_agent_event(&AgentEvent::ToolExecutionUpdate {
            tool_call_id: call.id.clone(),
            tool_name: call.name.clone(),
            args: Value::Object(call.arguments.clone()),
            partial_result: AgentToolResult::text(status_line),
            parent_tool_call_id: None,
        });
    }

    fn emit_tool_end(
        &mut self,
        call: &ToolCall,
        summary_text: String,
        is_error: bool,
        duration_ms: u64,
    ) -> ToolResultMessage {
        let result = if is_error {
            AgentToolResult::error(summary_text.clone())
        } else {
            AgentToolResult::text(summary_text.clone())
        };
        self.session.on_agent_event(&AgentEvent::ToolExecutionEnd {
            tool_call_id: call.id.clone(),
            tool_name: call.name.clone(),
            result: result.clone(),
            is_error,
            duration_ms: Some(duration_ms),
            parent_tool_call_id: None,
        });
        let tool_result = ToolResultMessage {
            tool_call_id: call.id.clone(),
            tool_name: call.name.clone(),
            content: result.content,
            is_error,
            timestamp: pi_ai::now_ms(),
            ..ToolResultMessage::default()
        };
        let msg = Message::ToolResult(tool_result.clone());
        self.session.agent().update_state(|state| {
            state.messages.push(msg.clone());
        });
        self.session.on_agent_event(&AgentEvent::MessageStart { message: msg.clone() });
        self.session.on_agent_event(&AgentEvent::MessageEnd { message: msg.clone() });
        self.run_messages.push(msg);
        tool_result
    }

    fn end_delegation_turn(&mut self, assistant_msg: Message, tool_results: Vec<ToolResultMessage>) {
        self.session.on_agent_event(&AgentEvent::TurnEnd { message: assistant_msg, tool_results });
        self.turn_open = false;
    }

    /// Emit the final assistant message of the orchestrated run and close out the agent run.
    fn finish(mut self, final_text: &str, stop_reason: StopReason, error_message: Option<String>) {
        self.ensure_turn_open();
        let mut assistant = self.make_assistant(final_text, Vec::new(), stop_reason);
        assistant.usage = self.total_usage;
        assistant.error_message = error_message.clone();

        let mut partial = AssistantMessage::empty(&self.model);
        partial.provider = PROVIDER.to_string();
        partial.model = MODEL_ID.to_string();
        partial.content = vec![ContentBlock::text("")];

        self.session.agent().update_state(|state| {
            state.streaming_message = Some(Message::Assistant(partial.clone()));
        });
        self.session.on_agent_event(&AgentEvent::MessageStart { message: Message::Assistant(partial.clone()) });
        self.session.on_agent_event(&AgentEvent::MessageUpdate {
            message: Message::Assistant(partial.clone()),
            assistant_message_event: AssistantMessageEvent::TextStart { content_index: 0, partial: partial.clone() },
        });
        self.session.agent().update_state(|state| {
            state.streaming_message = Some(Message::Assistant(assistant.clone()));
        });
        if !final_text.is_empty() {
            self.session.on_agent_event(&AgentEvent::MessageUpdate {
                message: Message::Assistant(assistant.clone()),
                assistant_message_event: AssistantMessageEvent::TextDelta {
                    content_index: 0,
                    delta: final_text.to_string(),
                    partial: assistant.clone(),
                },
            });
        }
        self.session.on_agent_event(&AgentEvent::MessageUpdate {
            message: Message::Assistant(assistant.clone()),
            assistant_message_event: AssistantMessageEvent::TextEnd {
                content_index: 0,
                content: final_text.to_string(),
                partial: assistant.clone(),
            },
        });

        let assistant_msg = Message::Assistant(assistant);
        self.session.agent().update_state(|state| {
            state.messages.push(assistant_msg.clone());
            state.is_streaming = false;
            state.streaming_message = None;
            state.error_message = error_message;
        });
        self.session.on_agent_event(&AgentEvent::MessageEnd { message: assistant_msg.clone() });
        self.session.on_agent_event(&AgentEvent::TurnEnd { message: assistant_msg.clone(), tool_results: Vec::new() });
        self.turn_open = false;
        self.run_messages.push(assistant_msg);
        self.session.on_agent_event(&AgentEvent::AgentEnd { messages: self.run_messages });
    }

    /// Close out the agent run when the front-door already streamed and finalized the assistant
    /// reply live token-by-token.
    fn finish_already_emitted(self) {
        self.session.agent().update_state(|state| {
            state.is_streaming = false;
            state.streaming_message = None;
            state.error_message = None;
        });
        self.session.on_agent_event(&AgentEvent::AgentEnd { messages: self.run_messages });
    }
}

struct RolePhaseRequest<'a> {
    role_session_id: String,
    phase_tag: &'a str,
    slot: &'a ResolvedSlot,
    system_prompt: String,
    user_prompt: String,
    images: Vec<ContentBlock>,
    tools: Vec<SharedTool>,
    on_progress: Option<ProgressCallback>,
    /// Keep the ACP/provider session open after returning (for warm reuse in later waves).
    keep_session_open: bool,
}

fn phase_tool_budget(phase_tag: &str) -> (usize, usize) {
    if phase_tag.starts_with("frontdoor") {
        (0, 0)
    } else if phase_tag.starts_with("plan") {
        (10, 16)
    } else if phase_tag.starts_with("review") {
        (8, 14)
    } else {
        (16, 24)
    }
}

fn format_live_status(activity: &LiveActivity) -> String {
    let secs = activity.started_at.elapsed().as_secs();
    let count = activity.tool_calls;
    if count == 0 {
        if secs >= 2 { format!("{} · {secs}s", activity.phase) } else { activity.phase.clone() }
    } else if secs >= 2 {
        format!("{} ({count} ferramentas · {secs}s)", activity.phase)
    } else {
        format!("{} ({count} ferramentas)", activity.phase)
    }
}

async fn close_role_session(role_session_id: &str) {
    pi_ai::providers::antigravity_acp::close_session(role_session_id).await;
    pi_ai::providers::acp::close_session(role_session_id).await;
}

async fn close_warm_sessions(sessions: &mut HashMap<OrchestratorRole, WarmRoleSession>) {
    for (_, warm) in sessions.drain() {
        close_role_session(&warm.role_session_id).await;
    }
}

async fn run_role_phase_with_context(
    session: &AgentSession,
    request: RolePhaseRequest<'_>,
    context: &mut AgentContext,
    cancel: &CancellationToken,
) -> RoleOutcome {
    let RolePhaseRequest {
        role_session_id,
        phase_tag,
        slot,
        system_prompt,
        user_prompt,
        images,
        tools,
        on_progress,
        keep_session_open,
    } = request;

    if context.system_prompt.is_none() {
        context.system_prompt = Some(system_prompt);
    }
    if !tools.is_empty() {
        let same_tools = context.tools.len() == tools.len()
            && context.tools.iter().zip(tools.iter()).all(|(a, b)| a.name() == b.name());
        if !same_tools {
            context.tools = tools;
        }
    }

    let (soft_budget, hard_budget) = phase_tool_budget(phase_tag);
    let tool_counter = Arc::new(AtomicUsize::new(0));
    let warned = Arc::new(AtomicBool::new(false));

    let mut config = AgentLoopConfig::new(slot.model.clone());
    config.reasoning = Some(slot.thinking);
    config.fast = session.fast_mode();
    config.session_id = Some(role_session_id.clone());
    config.stream_fn = Some(session.stream_fn().clone());
    config.loop_recovery_model = Some(crate::onx_defaults::loop_recovery_model(session.model_runtime()));
    config.loop_advisor =
        Some(crate::agent_session::hooks::loop_advisor_usage(session.weak_handle(), session.session_id()));
    config.loop_recovery_limit =
        Some(crate::agent_session::hooks::loop_recovery_limit(session.weak_handle(), session.session_id()));
    config.tool_execution = ToolExecutionMode::Parallel;

    if hard_budget > 0 {
        let counter = tool_counter.clone();
        let warned_flag = warned.clone();
        config.get_steering_messages = Some(Arc::new(move || {
            let count = counter.load(Ordering::Relaxed);
            let should_warn = count >= soft_budget && !warned_flag.swap(true, Ordering::SeqCst);
            Box::pin(async move {
                if !should_warn {
                    return Vec::new();
                }
                vec![Message::User(UserMessage {
                    content: UserContent::Text(format!(
                        "Aviso do orquestrador: você já executou {count} chamadas de ferramenta nesta etapa (limite máximo: {hard_budget}). \
                         Conclua apenas o essencial pendente, NÃO inicie novas rodadas de preview/screenshot nem edições cosméticas, e entregue agora o relatório Markdown final."
                    )),
                    timestamp: pi_ai::now_ms(),
                })]
            })
        }));

        let counter = tool_counter.clone();
        config.before_tool_call = Some(Arc::new(move |_call, _cancel| {
            let count = counter.load(Ordering::Relaxed);
            Box::pin(async move {
                if count >= hard_budget {
                    Some(BeforeToolCallResult {
                        block: true,
                        reason: Some(format!(
                            "Orçamento de ferramentas desta fase ({hard_budget}) atingido. Pare de chamar ferramentas e responda agora com o relatório Markdown final do que foi entregue."
                        )),
                        terminate: false,
                        args: None,
                    })
                } else {
                    None
                }
            })
        }));
    }

    let collected = Arc::new(Mutex::new(RoleOutcome::default()));
    let live =
        Arc::new(Mutex::new(LiveActivity { phase: "pensando…".into(), tool_calls: 0, started_at: Instant::now() }));

    // Live elapsed-time heartbeat so reasoning stalls never look frozen.
    let ticker_cancel = CancellationToken::new();
    let ticker_handle = on_progress.as_ref().map(|cb| {
        let cb = cb.clone();
        let live_state = live.clone();
        let stop = ticker_cancel.clone();
        let parent_cancel = cancel.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(HEARTBEAT_INTERVAL_SECS));
            interval.tick().await; // skip immediate tick
            loop {
                tokio::select! {
                    _ = stop.cancelled() => break,
                    _ = parent_cancel.cancelled() => break,
                    _ = interval.tick() => {
                        let status = {
                            let guard = lock(&live_state);
                            format_live_status(&guard)
                        };
                        cb(status);
                    }
                }
            }
        })
    });

    let sink = collected.clone();
    let counter_sink = tool_counter.clone();
    let live_sink = live.clone();
    let progress_sink = on_progress.clone();
    let slot_context_window = slot.model.context_window;
    let listener = pi_agent::sync_sink(move |event| match event {
        AgentEvent::MessageUpdate { assistant_message_event, .. } => {
            let next_phase = match assistant_message_event {
                AssistantMessageEvent::ThinkingStart { .. } => Some("pensando…"),
                AssistantMessageEvent::TextStart { .. } => Some("escrevendo resposta…"),
                _ => None,
            };
            if let Some(label) = next_phase {
                let status = {
                    let mut guard = lock(&live_sink);
                    if guard.phase != label {
                        guard.phase = label.to_string();
                        Some(format_live_status(&guard))
                    } else {
                        None
                    }
                };
                if let (Some(status), Some(cb)) = (status, &progress_sink) {
                    cb(status);
                }
            }
        }
        AgentEvent::ToolExecutionStart { tool_name, args, .. } => {
            counter_sink.fetch_add(1, Ordering::Relaxed);
            let count = {
                let mut outcome = lock(&sink);
                outcome.tool_calls += 1;
                if matches!(tool_name.as_str(), "edit" | "write")
                    && let Some(path) = args.get("path").or_else(|| args.get("file_path")).and_then(Value::as_str)
                    && !outcome.changed_files.iter().any(|existing| existing == path)
                {
                    outcome.changed_files.push(path.to_string());
                }
                outcome.tool_calls
            };
            let target = tool_target_preview(&args);
            let phase_label = if target.is_empty() { tool_name } else { format!("{tool_name} {target}") };
            let status = {
                let mut guard = lock(&live_sink);
                guard.phase = phase_label;
                guard.tool_calls = count;
                format_live_status(&guard)
            };
            if let Some(cb) = &progress_sink {
                cb(status);
            }
        }
        AgentEvent::MessageEnd { message: Message::Assistant(assistant) } => {
            let mut outcome = lock(&sink);
            outcome.usage = combine_usage(&outcome.usage, &assistant.usage);
            outcome.stop_reason = assistant.stop_reason;
            outcome.error_message = assistant.error_message.clone();
            outcome.retryable_error = assistant.stop_reason == StopReason::Error
                && !is_context_overflow(&assistant, Some(slot_context_window))
                && is_retryable_assistant_error(&assistant);
            if assistant.stop_reason != StopReason::Error {
                let text = assistant_text(&assistant);
                if !text.trim().is_empty() {
                    outcome.text = text;
                }
            }
        }
        _ => {}
    });

    let mut blocks = vec![ContentBlock::text(user_prompt)];
    blocks.extend(images);
    let initial = Message::User(UserMessage { content: UserContent::Blocks(blocks), timestamp: pi_ai::now_ms() });

    let retry_settings = session.settings().retry_settings();
    let max_retries = if retry_settings.enabled { retry_settings.max_retries.max(3) } else { 0 };
    let mut attempt: u32 = 0;

    run_agent_loop(vec![initial], context, &config, listener.clone(), cancel.clone()).await;

    // Automatically retry transient provider/stream errors (e.g. "Stream ended without finish_reason",
    // 429, 5xx, connection reset) from the exact failed turn without losing prior tool work.
    while attempt < max_retries && !aborted(session, cancel) {
        let retryable_err = match context.messages.last() {
            Some(Message::Assistant(last))
                if last.stop_reason == StopReason::Error
                    && !is_context_overflow(last, Some(slot.model.context_window))
                    && is_retryable_assistant_error(last) =>
            {
                Some(last.error_message.clone().unwrap_or_else(|| "Stream interrompido".into()))
            }
            _ => None,
        };
        let Some(err_text) = retryable_err else {
            break;
        };

        context.messages.pop();
        if matches!(context.messages.last(), None | Some(Message::Assistant(_))) {
            break;
        }

        attempt += 1;
        let delay_ms = retry_delay_ms(retry_settings.base_delay_ms, Some(retry_settings.max_agent_delay_ms), attempt);
        let delay_secs = delay_ms.div_ceil(1000).max(1);
        let short_err = truncate_chars(err_text.trim(), 72);
        let retry_label = format!("stream interrompido · retry {attempt}/{max_retries} em {delay_secs}s ({short_err})");
        {
            let mut guard = lock(&live);
            guard.phase = retry_label.clone();
        }
        if let Some(cb) = &on_progress {
            cb(retry_label);
        }

        let cancelled = tokio::select! {
            _ = cancel.cancelled() => true,
            _ = tokio::time::sleep(Duration::from_millis(delay_ms)) => false,
        };
        if cancelled || aborted(session, cancel) {
            break;
        }

        {
            let mut outcome = lock(&collected);
            outcome.stop_reason = StopReason::Stop;
            outcome.error_message = None;
            outcome.retryable_error = false;
        }
        let resume_label = format!("retomando (tentativa {attempt}/{max_retries})…");
        {
            let mut guard = lock(&live);
            guard.phase = resume_label.clone();
        }
        if let Some(cb) = &on_progress {
            cb(resume_label);
        }

        if let Err(err) = run_agent_loop_continue(context, &config, listener.clone(), cancel.clone()).await {
            let mut outcome = lock(&collected);
            outcome.stop_reason = StopReason::Error;
            outcome.error_message = Some(err.to_string());
            break;
        }
    }

    ticker_cancel.cancel();
    if let Some(handle) = ticker_handle {
        let _ = handle.await;
    }

    if !keep_session_open {
        close_role_session(&role_session_id).await;
    }

    let mut guard = lock(&collected);
    std::mem::take(&mut *guard)
}

async fn run_role_phase(
    session: &AgentSession,
    request: RolePhaseRequest<'_>,
    cancel: &CancellationToken,
) -> RoleOutcome {
    let mut context = AgentContext { system_prompt: None, messages: Vec::new(), tools: Vec::new() };
    run_role_phase_with_context(session, request, &mut context, cancel).await
}

enum StreamGate {
    /// Buffering opening characters until we know the turn does not start with `[DELEGATE`.
    Pending(String),
    /// Confirmed normal assistant text: actively streaming `TextDelta`s live to the parent session.
    Streaming(Box<AssistantMessage>),
    /// Detected legacy `[DELEGATE` text or `delegate_to_orchestrator` tool call; keep silent.
    Suppressed,
}

struct FrontdoorForwardState {
    orch_model: Model,
    turn_open: bool,
    suppress_turn: bool,
    stream_gate: StreamGate,
    final_reply_emitted: bool,
    active_turn_msg: Option<Message>,
    active_tool_results: Vec<ToolResultMessage>,
    forwarded_messages: Vec<Message>,
}

fn finalize_streamed_assistant(
    parent: &AgentSession,
    fwd: &mut FrontdoorForwardState,
    mut partial: AssistantMessage,
    stop_reason: StopReason,
    usage: Usage,
    tool_calls: Vec<ToolCall>,
    close_turn: bool,
) -> Message {
    let full_text = match partial.content.first() {
        Some(ContentBlock::Text { text, .. }) => text.clone(),
        _ => String::new(),
    };
    for call in tool_calls {
        partial.content.push(ContentBlock::ToolCall(call));
    }
    partial.stop_reason = stop_reason;
    partial.usage = usage;
    partial.timestamp = pi_ai::now_ms();

    parent.on_agent_event(&AgentEvent::MessageUpdate {
        message: Message::Assistant(partial.clone()),
        assistant_message_event: AssistantMessageEvent::TextEnd {
            content_index: 0,
            content: full_text,
            partial: partial.clone(),
        },
    });
    let msg = Message::Assistant(partial);
    parent.agent().update_state(|state| {
        state.messages.push(msg.clone());
        state.streaming_message = None;
    });
    parent.on_agent_event(&AgentEvent::MessageEnd { message: msg.clone() });
    fwd.forwarded_messages.push(msg.clone());
    if close_turn {
        parent.on_agent_event(&AgentEvent::TurnEnd { message: msg.clone(), tool_results: Vec::new() });
        fwd.turn_open = false;
    }
    msg
}

/// Run the direct front-door agent (`fast_worker`) with normal Dusk tools (including background
/// `bash`) and live token-by-token streaming so casual chat, operational commands, and small fixes
/// behave identically to a standard Dusk agent while larger projects escalate via
/// `delegate_to_orchestrator`.
#[allow(clippy::too_many_arguments)]
async fn run_frontdoor_phase(
    session: &AgentSession,
    emitter: &mut OrchestratorEmitter<'_>,
    role_session_id: String,
    slot: &ResolvedSlot,
    system_prompt: String,
    user_prompt: String,
    images: Vec<ContentBlock>,
    all_tools: &[SharedTool],
    cancel: &CancellationToken,
) -> (RoleOutcome, Option<DelegationRequest>, bool) {
    let captured_delegation: Arc<Mutex<Option<DelegationRequest>>> = Arc::default();
    let delegate_tool: SharedTool = Arc::new(DelegateToOrchestratorTool { captured: captured_delegation.clone() });
    let tools = frontdoor_tools(all_tools, delegate_tool);

    let mut context = AgentContext { system_prompt: Some(system_prompt), messages: Vec::new(), tools };

    let mut config = AgentLoopConfig::new(slot.model.clone());
    config.reasoning = Some(slot.thinking);
    config.fast = session.fast_mode();
    config.session_id = Some(role_session_id.clone());
    config.stream_fn = Some(session.stream_fn().clone());
    config.loop_recovery_model = Some(crate::onx_defaults::loop_recovery_model(session.model_runtime()));
    config.loop_advisor =
        Some(crate::agent_session::hooks::loop_advisor_usage(session.weak_handle(), session.session_id()));
    config.loop_recovery_limit =
        Some(crate::agent_session::hooks::loop_recovery_limit(session.weak_handle(), session.session_id()));
    config.tool_execution = ToolExecutionMode::Parallel;
    config.before_tool_call = Some(Arc::new(|call, _cancel| {
        let should_skip_for_delegate = call.tool_call.name != DELEGATE_TOOL_NAME
            && call.assistant_message.tool_calls().any(|tc| tc.name == DELEGATE_TOOL_NAME);
        Box::pin(async move {
            if should_skip_for_delegate {
                Some(BeforeToolCallResult {
                    block: true,
                    reason: Some("Delegando projeto para o Planejador.".into()),
                    terminate: true,
                    args: None,
                })
            } else {
                None
            }
        })
    }));

    let collected = Arc::new(Mutex::new(RoleOutcome::default()));
    let forward = Arc::new(Mutex::new(FrontdoorForwardState {
        orch_model: emitter.model.clone(),
        turn_open: emitter.turn_open,
        suppress_turn: false,
        stream_gate: StreamGate::Pending(String::new()),
        final_reply_emitted: false,
        active_turn_msg: None,
        active_tool_results: Vec::new(),
        forwarded_messages: Vec::new(),
    }));

    let sink = collected.clone();
    let fwd_sink = forward.clone();
    let weak = session.weak_handle();
    let slot_context_window = slot.model.context_window;
    let listener = pi_agent::sync_sink(move |event| match event {
        AgentEvent::MessageStart { message: Message::Assistant(_) } => {
            let mut fwd = lock(&fwd_sink);
            fwd.stream_gate = StreamGate::Pending(String::new());
            fwd.final_reply_emitted = false;
        }
        AgentEvent::MessageUpdate { assistant_message_event, .. } => {
            match assistant_message_event {
                AssistantMessageEvent::ToolcallStart { partial, .. }
                | AssistantMessageEvent::ToolcallEnd { partial, .. } => {
                    if partial.tool_calls().any(|tc| tc.name == DELEGATE_TOOL_NAME) {
                        let mut fwd = lock(&fwd_sink);
                        if matches!(fwd.stream_gate, StreamGate::Pending(_)) {
                            fwd.stream_gate = StreamGate::Suppressed;
                        }
                    }
                }
                AssistantMessageEvent::TextDelta { delta, .. } if !delta.is_empty() => {
                    let mut fwd = lock(&fwd_sink);
                    if fwd.suppress_turn {
                        return;
                    }
                    let gate = std::mem::replace(&mut fwd.stream_gate, StreamGate::Suppressed);
                    match gate {
                        StreamGate::Suppressed => {
                            fwd.stream_gate = StreamGate::Suppressed;
                        }
                        StreamGate::Pending(mut buf) => {
                            buf.push_str(&delta);
                            let trimmed = buf.trim_start();
                            let upper = trimmed.to_ascii_uppercase();
                            const MARKER: &str = "[DELEGATE";
                            if upper.starts_with(MARKER) {
                                fwd.stream_gate = StreamGate::Suppressed;
                            } else if !trimmed.is_empty() && !MARKER.starts_with(&upper) {
                                // Confirmed normal text — open live streaming immediately!
                                if let Some(parent) = weak.upgrade() {
                                    if !fwd.turn_open {
                                        parent.on_agent_event(&AgentEvent::TurnStart);
                                        fwd.turn_open = true;
                                    }
                                    let mut empty = AssistantMessage::empty(&fwd.orch_model);
                                    empty.provider = PROVIDER.to_string();
                                    empty.model = MODEL_ID.to_string();
                                    empty.content = vec![ContentBlock::text("")];
                                    parent.agent().update_state(|state| {
                                        state.streaming_message = Some(Message::Assistant(empty.clone()));
                                    });
                                    parent.on_agent_event(&AgentEvent::MessageStart {
                                        message: Message::Assistant(empty.clone()),
                                    });
                                    parent.on_agent_event(&AgentEvent::MessageUpdate {
                                        message: Message::Assistant(empty.clone()),
                                        assistant_message_event: AssistantMessageEvent::TextStart {
                                            content_index: 0,
                                            partial: empty.clone(),
                                        },
                                    });
                                    let mut partial = empty;
                                    if let Some(ContentBlock::Text { text, .. }) = partial.content.first_mut() {
                                        text.push_str(&buf);
                                    }
                                    parent.agent().update_state(|state| {
                                        state.streaming_message = Some(Message::Assistant(partial.clone()));
                                    });
                                    parent.on_agent_event(&AgentEvent::MessageUpdate {
                                        message: Message::Assistant(partial.clone()),
                                        assistant_message_event: AssistantMessageEvent::TextDelta {
                                            content_index: 0,
                                            delta: buf,
                                            partial: partial.clone(),
                                        },
                                    });
                                    fwd.stream_gate = StreamGate::Streaming(Box::new(partial));
                                } else {
                                    fwd.stream_gate = StreamGate::Pending(buf);
                                }
                            } else {
                                fwd.stream_gate = StreamGate::Pending(buf);
                            }
                        }
                        StreamGate::Streaming(mut partial) => {
                            if let Some(ContentBlock::Text { text, .. }) = partial.content.first_mut() {
                                text.push_str(&delta);
                            }
                            if let Some(parent) = weak.upgrade() {
                                parent.agent().update_state(|state| {
                                    state.streaming_message = Some(Message::Assistant((*partial).clone()));
                                });
                                parent.on_agent_event(&AgentEvent::MessageUpdate {
                                    message: Message::Assistant((*partial).clone()),
                                    assistant_message_event: AssistantMessageEvent::TextDelta {
                                        content_index: 0,
                                        delta,
                                        partial: (*partial).clone(),
                                    },
                                });
                            }
                            fwd.stream_gate = StreamGate::Streaming(partial);
                        }
                    }
                }
                _ => {}
            }
        }
        AgentEvent::MessageEnd { message: Message::Assistant(assistant) } => {
            {
                let mut outcome = lock(&sink);
                outcome.usage = combine_usage(&outcome.usage, &assistant.usage);
                outcome.stop_reason = assistant.stop_reason;
                outcome.error_message = assistant.error_message.clone();
                outcome.retryable_error = assistant.stop_reason == StopReason::Error
                    && !is_context_overflow(&assistant, Some(slot_context_window))
                    && is_retryable_assistant_error(&assistant);
                if assistant.stop_reason != StopReason::Error {
                    let text = assistant_text(&assistant);
                    if !text.trim().is_empty() {
                        outcome.text = text;
                    }
                }
            }
            let mut fwd = lock(&fwd_sink);
            let gate = std::mem::replace(&mut fwd.stream_gate, StreamGate::Pending(String::new()));

            if matches!(assistant.stop_reason, StopReason::Error | StopReason::Aborted) {
                if let (StreamGate::Streaming(partial), Some(parent)) = (gate, weak.upgrade()) {
                    let _ = finalize_streamed_assistant(
                        &parent,
                        &mut fwd,
                        *partial,
                        assistant.stop_reason,
                        assistant.usage,
                        Vec::new(),
                        true,
                    );
                }
                return;
            }
            let tool_calls: Vec<ToolCall> = assistant.tool_calls().cloned().collect();
            if tool_calls.iter().any(|tc| tc.name == DELEGATE_TOOL_NAME) {
                fwd.suppress_turn = true;
                if let (StreamGate::Streaming(partial), Some(parent)) = (gate, weak.upgrade()) {
                    let _ = finalize_streamed_assistant(
                        &parent,
                        &mut fwd,
                        *partial,
                        StopReason::Stop,
                        assistant.usage,
                        Vec::new(),
                        true,
                    );
                }
                return;
            }
            if tool_calls.is_empty() {
                fwd.suppress_turn = false;
                if let (StreamGate::Streaming(partial), Some(parent)) = (gate, weak.upgrade()) {
                    let _ = finalize_streamed_assistant(
                        &parent,
                        &mut fwd,
                        *partial,
                        assistant.stop_reason,
                        assistant.usage,
                        Vec::new(),
                        true,
                    );
                    fwd.final_reply_emitted = true;
                }
                return;
            }
            fwd.suppress_turn = false;
            if let Some(parent) = weak.upgrade() {
                let msg = match gate {
                    StreamGate::Streaming(partial) => finalize_streamed_assistant(
                        &parent,
                        &mut fwd,
                        *partial,
                        StopReason::ToolUse,
                        assistant.usage,
                        tool_calls,
                        false,
                    ),
                    StreamGate::Pending(_) | StreamGate::Suppressed => {
                        if !fwd.turn_open {
                            parent.on_agent_event(&AgentEvent::TurnStart);
                            fwd.turn_open = true;
                        }
                        let lead_text = assistant_text(&assistant);
                        let m = emit_assistant_tool_turn(&parent, &fwd.orch_model, &lead_text, tool_calls);
                        fwd.forwarded_messages.push(m.clone());
                        m
                    }
                };
                fwd.active_turn_msg = Some(msg);
                fwd.active_tool_results.clear();
            }
        }
        AgentEvent::ToolExecutionStart { tool_call_id, tool_name, args, parent_tool_call_id } => {
            if tool_name == DELEGATE_TOOL_NAME {
                return;
            }
            let suppressed = lock(&fwd_sink).suppress_turn;
            if suppressed {
                return;
            }
            {
                let mut outcome = lock(&sink);
                outcome.tool_calls += 1;
            }
            if let Some(parent) = weak.upgrade() {
                parent.on_agent_event(&AgentEvent::ToolExecutionStart {
                    tool_call_id,
                    tool_name,
                    args,
                    parent_tool_call_id,
                });
            }
        }
        AgentEvent::ToolExecutionUpdate { tool_call_id, tool_name, args, partial_result, parent_tool_call_id } => {
            if tool_name == DELEGATE_TOOL_NAME || lock(&fwd_sink).suppress_turn {
                return;
            }
            if let Some(parent) = weak.upgrade() {
                parent.on_agent_event(&AgentEvent::ToolExecutionUpdate {
                    tool_call_id,
                    tool_name,
                    args,
                    partial_result,
                    parent_tool_call_id,
                });
            }
        }
        AgentEvent::ToolExecutionEnd {
            tool_call_id,
            tool_name,
            result,
            is_error,
            duration_ms,
            parent_tool_call_id,
        } => {
            if tool_name == DELEGATE_TOOL_NAME {
                return;
            }
            let mut fwd = lock(&fwd_sink);
            if fwd.suppress_turn {
                return;
            }
            if let Some(parent) = weak.upgrade() {
                parent.on_agent_event(&AgentEvent::ToolExecutionEnd {
                    tool_call_id: tool_call_id.clone(),
                    tool_name: tool_name.clone(),
                    result: result.clone(),
                    is_error,
                    duration_ms,
                    parent_tool_call_id,
                });
                let tool_result = ToolResultMessage {
                    tool_call_id,
                    tool_name,
                    content: result.content,
                    is_error,
                    timestamp: pi_ai::now_ms(),
                    ..ToolResultMessage::default()
                };
                let msg = Message::ToolResult(tool_result.clone());
                parent.agent().update_state(|state| {
                    state.messages.push(msg.clone());
                });
                parent.on_agent_event(&AgentEvent::MessageStart { message: msg.clone() });
                parent.on_agent_event(&AgentEvent::MessageEnd { message: msg.clone() });
                fwd.forwarded_messages.push(msg);
                fwd.active_tool_results.push(tool_result);
            }
        }
        AgentEvent::TurnEnd { .. } => {
            let mut fwd = lock(&fwd_sink);
            fwd.suppress_turn = false;
            if let Some(assistant_msg) = fwd.active_turn_msg.take() {
                let tool_results = std::mem::take(&mut fwd.active_tool_results);
                if let Some(parent) = weak.upgrade() {
                    parent.on_agent_event(&AgentEvent::TurnEnd { message: assistant_msg, tool_results });
                }
                fwd.turn_open = false;
            }
        }
        _ => {}
    });

    let mut blocks = vec![ContentBlock::text(user_prompt)];
    blocks.extend(images);
    let initial = Message::User(UserMessage { content: UserContent::Blocks(blocks), timestamp: pi_ai::now_ms() });

    let retry_settings = session.settings().retry_settings();
    let max_retries = if retry_settings.enabled { retry_settings.max_retries.max(3) } else { 0 };
    let mut attempt: u32 = 0;

    run_agent_loop(vec![initial], &mut context, &config, listener.clone(), cancel.clone()).await;

    while attempt < max_retries && !aborted(session, cancel) {
        let retryable_err = match context.messages.last() {
            Some(Message::Assistant(last))
                if last.stop_reason == StopReason::Error
                    && !is_context_overflow(last, Some(slot.model.context_window))
                    && is_retryable_assistant_error(last) =>
            {
                Some(last.error_message.clone().unwrap_or_else(|| "Stream interrompido".into()))
            }
            _ => None,
        };
        if retryable_err.is_none() {
            break;
        }
        context.messages.pop();
        if matches!(context.messages.last(), None | Some(Message::Assistant(_))) {
            break;
        }
        attempt += 1;
        let delay_ms = retry_delay_ms(retry_settings.base_delay_ms, Some(retry_settings.max_agent_delay_ms), attempt);
        let cancelled = tokio::select! {
            _ = cancel.cancelled() => true,
            _ = tokio::time::sleep(Duration::from_millis(delay_ms)) => false,
        };
        if cancelled || aborted(session, cancel) {
            break;
        }
        {
            let mut outcome = lock(&collected);
            outcome.stop_reason = StopReason::Stop;
            outcome.error_message = None;
            outcome.retryable_error = false;
        }
        if let Err(err) = run_agent_loop_continue(&mut context, &config, listener.clone(), cancel.clone()).await {
            let mut outcome = lock(&collected);
            outcome.stop_reason = StopReason::Error;
            outcome.error_message = Some(err.to_string());
            break;
        }
    }

    close_role_session(&role_session_id).await;

    // Sync forwarded state back into the parent OrchestratorEmitter.
    let (turn_open, forwarded, dangling_turn, final_emitted) = {
        let mut fwd = lock(&forward);
        let dangling = fwd.active_turn_msg.take().map(|msg| (msg, std::mem::take(&mut fwd.active_tool_results)));
        (fwd.turn_open, std::mem::take(&mut fwd.forwarded_messages), dangling, fwd.final_reply_emitted)
    };
    emitter.turn_open = turn_open;
    emitter.run_messages.extend(forwarded);
    if let Some((assistant_msg, tool_results)) = dangling_turn {
        emitter.end_delegation_turn(assistant_msg, tool_results);
    }

    let outcome = {
        let mut guard = lock(&collected);
        std::mem::take(&mut *guard)
    };
    let delegation = lock(&captured_delegation).take();
    (outcome, delegation, final_emitted)
}

fn aborted(session: &AgentSession, cancel: &CancellationToken) -> bool {
    cancel.is_cancelled() || session.abort_requested()
}

fn progress_emitter(session: &AgentSession, call: &ToolCall) -> Option<ProgressCallback> {
    let weak = session.weak_handle();
    let call = call.clone();
    Some(Arc::new(move |status: String| {
        if let Some(session) = weak.upgrade() {
            session.on_agent_event(&AgentEvent::ToolExecutionUpdate {
                tool_call_id: call.id.clone(),
                tool_name: call.name.clone(),
                args: Value::Object(call.arguments.clone()),
                partial_result: AgentToolResult::text(status),
                parent_tool_call_id: None,
            });
        }
    }))
}

fn format_files_note(changed: &[String]) -> String {
    if changed.is_empty() {
        return String::new();
    }
    let preview: Vec<&str> = changed.iter().take(4).map(String::as_str).collect();
    if changed.len() > 4 {
        format!(" · arquivos: {}, +{}", preview.join(", "), changed.len() - 4)
    } else {
        format!(" · arquivos: {}", preview.join(", "))
    }
}

async fn run_shell_capture(
    cwd: &Path,
    command: &str,
    timeout_secs: u64,
    cancel: &CancellationToken,
) -> (Option<i32>, String) {
    let mut cmd = Command::new("sh");
    cmd.arg("-c").arg(command).current_dir(cwd).kill_on_drop(true);
    let fut = cmd.output();
    tokio::select! {
        _ = cancel.cancelled() => (None, "(cancelado)".to_string()),
        res = tokio::time::timeout(Duration::from_secs(timeout_secs), fut) => match res {
            Ok(Ok(output)) => {
                let code = output.status.code();
                let mut combined = String::from_utf8_lossy(&output.stdout).into_owned();
                let stderr = String::from_utf8_lossy(&output.stderr);
                if !stderr.trim().is_empty() {
                    if !combined.is_empty() && !combined.ends_with('\n') {
                        combined.push('\n');
                    }
                    combined.push_str(&stderr);
                }
                (code, tail_chars(combined.trim(), 2500))
            }
            Ok(Err(err)) => (None, format!("Falha ao executar comando: {err}")),
            Err(_) => (None, format!("Tempo limite excedido ({timeout_secs}s).")),
        }
    }
}

/// Run deterministic pre-review verification (git diff summary + safe finite commands from the
/// plan's `orchestrator-verify` block) so the Reviewer does not have to rediscover changes from scratch.
async fn run_prereview_verification(
    cwd: &Path,
    plan_md: &str,
    deliveries: &[DeliverySummary],
    cancel: &CancellationToken,
) -> Option<String> {
    let mut sections = Vec::new();

    let mut all_changed: Vec<String> = Vec::new();
    for d in deliveries {
        for f in &d.changed_files {
            if !all_changed.contains(f) {
                all_changed.push(f.clone());
            }
        }
    }
    if !all_changed.is_empty() {
        sections.push(format!("### Arquivos modificados pelos executores\n- {}", all_changed.join("\n- ")));
    }

    if cwd.join(".git").exists() {
        let (code, status_out) = run_shell_capture(cwd, "git status --short && git diff --stat", 10, cancel).await;
        if code == Some(0) && !status_out.trim().is_empty() {
            sections.push(format!("### `git status --short && git diff --stat`\n```\n{}\n```", status_out.trim()));
        }
    }

    let commands = extract_verification_commands(plan_md);
    for cmd in commands {
        if cancel.is_cancelled() {
            break;
        }
        let (code, output) = run_shell_capture(cwd, &cmd, VERIFY_CMD_TIMEOUT_SECS, cancel).await;
        let status = match code {
            Some(0) => "OK (exit 0)".to_string(),
            Some(c) => format!("FALHOU (exit {c})"),
            None => "NÃO CONCLUÍDO".to_string(),
        };
        let body = if output.is_empty() { "(sem saída)".to_string() } else { output };
        sections.push(format!("### Comando `{cmd}` — {status}\n```\n{body}\n```"));
    }

    if sections.is_empty() { None } else { Some(sections.join("\n\n")) }
}

/// Run a full multi-model orchestrated turn:
/// 1. Cheapest model answers conversational prompts directly or triggers delegation with a clean project slug.
/// 2. Live real-time narration announces each handoff (Planejador → waves paralelas / sessões quentes → Revisor → Correções).
/// 3. Organized Markdown artifacts live in `.dusk/orchestrator/<code>-<project>/`.
pub(crate) async fn run_orchestrated_turn(session: &AgentSession, messages: Vec<Message>) -> Result<()> {
    let roster = ensure_roster_auth(session).await?;
    let cancel = lock(&session.state).run_cancel.clone();
    let orchestrator_model = session.model().unwrap_or_else(|| {
        crate::virtual_models::create_virtual_model(&super::virtual_model_definition(
            session.settings().clone(),
            session.model_runtime(),
        ))
    });
    let prior_context = recent_conversation_context(&session.messages());
    let (user_prompt, user_images) = user_text_and_images(&messages);
    let run_id = crate::session::ids::uuid_v7();

    let mut emitter = OrchestratorEmitter::begin(session, orchestrator_model, messages);

    let all_tools = session.with_state(|state| state.tools.clone());
    let resumable = HandoffDir::find_latest_resumable(session.cwd());

    // -------------------------------------------------------------------------
    // Phase 0: Direct agent front-door (`fast_worker`) with real Dusk tools + live streaming.
    // Handles normal chat, operational commands (e.g. starting servers), and quick edits
    // natively without mentioning orchestration; escalates via `delegate_to_orchestrator`
    // only for larger multi-file projects, complex features, or resuming an incomplete run.
    // -------------------------------------------------------------------------
    let frontdoor_slot = &roster.fast_worker;
    let frontdoor_prompt = match &prior_context {
        Some(history) if !history.trim().is_empty() => format!(
            "## Histórico recente da conversa\n\n{}\n\n---\n\n## Mensagem atual do usuário\n\n{}",
            history.trim(),
            user_prompt.trim()
        ),
        _ => user_prompt.clone(),
    };
    let frontdoor_images =
        if frontdoor_slot.model.input.iter().any(|i| i == "image") { user_images.clone() } else { Vec::new() };
    let (frontdoor_outcome, captured_delegation, frontdoor_emitted) = run_frontdoor_phase(
        session,
        &mut emitter,
        format!("orch-{run_id}-frontdoor"),
        frontdoor_slot,
        frontdoor_system_prompt(&session.system_prompt(), &roster, session.cwd(), resumable.as_ref().map(|(_, cp)| cp)),
        frontdoor_prompt,
        frontdoor_images,
        &all_tools,
        &cancel,
    )
    .await;
    emitter.add_usage(&frontdoor_outcome.usage);

    if aborted(session, &cancel) {
        emitter.finish("Cancelado pelo usuário.", StopReason::Aborted, Some("Orchestration aborted".into()));
        return Ok(());
    }
    if frontdoor_outcome.stop_reason == StopReason::Error {
        let err = frontdoor_outcome.error_message.unwrap_or_else(|| "Falha ao executar resposta".into());
        emitter.finish(
            &format!("Não foi possível responder (`{}`): {err}", frontdoor_slot.display_ref()),
            StopReason::Error,
            Some(err),
        );
        return Ok(());
    }

    let (project_slug, frontdoor_intro, resume_requested) = if let Some(req) = captured_delegation {
        let slug = super::handoff::derive_project_slug(if req.project_slug.is_empty() {
            &user_prompt
        } else {
            &req.project_slug
        });
        let intro = if !req.intro.is_empty() { req.intro } else { frontdoor_outcome.text.trim().to_string() };
        (slug, intro, req.resume_last)
    } else {
        match parse_frontdoor_decision(&frontdoor_outcome.text, &user_prompt) {
            FrontdoorDecision::Delegate { project_slug, intro } => (project_slug, intro, false),
            FrontdoorDecision::DirectReply(reply) => {
                if frontdoor_emitted {
                    emitter.finish_already_emitted();
                } else {
                    let final_reply = if reply.trim().is_empty() { "Pronto." } else { reply.trim() };
                    emitter.finish(final_reply, StopReason::Stop, None);
                }
                return Ok(());
            }
        }
    };

    let plan_tools = planner_tools(&all_tools);
    let exec_tools = worker_tools(session, &all_tools);
    let review_tools = reviewer_tools(session, &all_tools);
    let mut metrics = RoleMetrics::default();
    let mut warm_sessions: HashMap<OrchestratorRole, WarmRoleSession> = HashMap::new();
    let mut deliveries: Vec<DeliverySummary> = Vec::new();
    let mut resumed_run = false;

    // -------------------------------------------------------------------------
    // Phase 1: Resume existing checkpoint OR create handoff + run Planning
    // -------------------------------------------------------------------------
    let (handoff, mut checkpoint, brief_md, plan_md, tasks, plan_rel) = if resume_requested
        && let Some((existing_handoff, mut existing_cp)) = resumable
        && let Ok(existing_plan) = std::fs::read_to_string(existing_handoff.plan_path())
        && let PlanParseResult::Tasks(existing_tasks) = parse_plan_tasks_result(&existing_plan)
    {
        resumed_run = true;
        let existing_brief = std::fs::read_to_string(existing_handoff.brief_path()).unwrap_or_else(|_| {
            format!("# Brief do Orquestrador (`{}`)\n\n{}\n", existing_handoff.folder_name, existing_cp.user_prompt)
        });
        // Restore previously completed deliveries from checkpoint so downstream waves & Reviewer see them.
        for cp_task in &existing_cp.tasks {
            if cp_task.status == TaskStatus::Done
                && let Some(ref rel_path) = cp_task.delivery_rel
            {
                let body = cp_task.compact_body.clone().unwrap_or_else(|| {
                    let full = std::fs::read_to_string(session.cwd().join(rel_path)).unwrap_or_default();
                    summarize_delivery(&cp_task.id, &cp_task.title, rel_path, &cp_task.changed_files, &full)
                });
                deliveries.push(DeliverySummary {
                    task_id: cp_task.id.clone(),
                    title: cp_task.title.clone(),
                    role: cp_task.assignee.role(),
                    rel_path: rel_path.clone(),
                    changed_files: cp_task.changed_files.clone(),
                    compact_body: body,
                });
            }
        }
        // Align checkpoint task list with parsed plan tasks if needed.
        if existing_cp.tasks.len() != existing_tasks.len() {
            existing_cp.tasks = existing_tasks
                .iter()
                .map(|t| {
                    existing_cp.tasks.iter().find(|c| c.id.eq_ignore_ascii_case(&t.id)).cloned().unwrap_or_else(|| {
                        TaskCheckpoint {
                            id: t.id.clone(),
                            title: t.title.clone(),
                            assignee: t.assignee,
                            status: TaskStatus::Pending,
                            delivery_rel: None,
                            changed_files: Vec::new(),
                            compact_body: None,
                            error: None,
                        }
                    })
                })
                .collect();
        }
        existing_cp.phase = "executing".into();
        existing_cp.updated_at_ms = pi_ai::now_ms();
        let _ = existing_handoff.write_checkpoint(&existing_cp);
        let plan_rel = format!("{}/01-plano.md", existing_handoff.relative_root);
        (existing_handoff, existing_cp, existing_brief, existing_plan, existing_tasks, plan_rel)
    } else {
        // Create organized handoff folder `<cwd>/.dusk/orchestrator/<code>-<project-slug>/`
        // (and auto-exclude `.dusk/orchestrator/` in `.git/info/exclude`).
        let handoff = HandoffDir::create_named(session.cwd(), &run_id, &project_slug)?;
        let brief_md = handoff.write_brief(&user_prompt, prior_context.as_deref(), &roster)?;
        let mut checkpoint = RunCheckpoint {
            run_id: run_id.clone(),
            folder_name: handoff.folder_name.clone(),
            project_slug: project_slug.clone(),
            user_prompt: user_prompt.clone(),
            phase: "planning".into(),
            plan_ready: false,
            tasks: Vec::new(),
            updated_at_ms: pi_ai::now_ms(),
        };
        let _ = handoff.write_checkpoint(&checkpoint);

        let plan_rel = format!("{}/01-plano.md", handoff.relative_root);
        let plan_call = ToolCall {
            id: format!("orch-plan-{run_id}"),
            name: "orchestrator_plan".into(),
            arguments: json_object(json!({
                "role": OrchestratorRole::Planner.label(),
                "model": roster.planner.display_with_thinking(),
                "artifact": plan_rel,
            })),
            ..ToolCall::default()
        };
        let lead_intro = if !frontdoor_intro.trim().is_empty() {
            format!(
                "{}\n\n→ **{}** (`{}`) · plano em `{}`.",
                frontdoor_intro.trim(),
                OrchestratorRole::Planner.label(),
                roster.planner.display_with_thinking(),
                plan_rel,
            )
        } else {
            format!(
                "Agora estou passando o pedido para o **{}** (`{}`) investigar o workspace e montar o plano técnico em `{}`.",
                OrchestratorRole::Planner.label(),
                roster.planner.display_with_thinking(),
                plan_rel,
            )
        };
        let plan_turn_msg = emitter.start_delegation_turn(&lead_intro, vec![plan_call.clone()]);
        emitter.emit_tool_start(&plan_call);
        emitter.emit_tool_update(&plan_call, "investigando o workspace e montando 01-plano.md…");

        let plan_started = Instant::now();
        let mut planner_warm = WarmRoleSession {
            role_session_id: format!("orch-{run_id}-planner-warm"),
            context: AgentContext { system_prompt: None, messages: Vec::new(), tools: Vec::new() },
            last_seen_delivery_idx: 0,
        };
        let mut plan_outcome = run_role_phase_with_context(
            session,
            RolePhaseRequest {
                role_session_id: planner_warm.role_session_id.clone(),
                phase_tag: "plan",
                slot: &roster.planner,
                system_prompt: planner_system_prompt(&handoff.relative_root, session.cwd()),
                user_prompt: planner_user_prompt(&brief_md, &handoff.relative_root),
                images: user_images.clone(),
                tools: plan_tools.clone(),
                on_progress: progress_emitter(session, &plan_call),
                keep_session_open: true,
            },
            &mut planner_warm.context,
            &cancel,
        )
        .await;
        let mut plan_used_role = OrchestratorRole::Planner;
        let mut plan_fallback_note = String::new();
        let mut planner_warm_usable = plan_outcome.stop_reason != StopReason::Error && !aborted(session, &cancel);

        // Automatic model fallback if the Planner exhausts transient provider retries.
        if plan_outcome.stop_reason == StopReason::Error
            && plan_outcome.retryable_error
            && !aborted(session, &cancel)
            && let Some((fb_role, fb_slot)) = fallback_slot_for(&roster, OrchestratorRole::Planner)
        {
            close_role_session(&planner_warm.role_session_id).await;
            emitter.add_usage(&plan_outcome.usage);
            metrics.record(OrchestratorRole::Planner, plan_started.elapsed().as_millis() as u64, &plan_outcome.usage);
            emitter.emit_tool_update(
                &plan_call,
                &format!(
                    "fallback → {} ({}) após falha em {}",
                    fb_role.label(),
                    fb_slot.display_ref(),
                    roster.planner.display_ref()
                ),
            );
            let fb_started = Instant::now();
            plan_outcome = run_role_phase(
                session,
                RolePhaseRequest {
                    role_session_id: format!("orch-{run_id}-planner-fallback"),
                    phase_tag: "plan",
                    slot: fb_slot,
                    system_prompt: planner_system_prompt(&handoff.relative_root, session.cwd()),
                    user_prompt: planner_user_prompt(&brief_md, &handoff.relative_root),
                    images: if fb_slot.model.input.iter().any(|i| i == "image") { user_images } else { Vec::new() },
                    tools: plan_tools,
                    on_progress: progress_emitter(session, &plan_call),
                    keep_session_open: false,
                },
                &cancel,
            )
            .await;
            plan_used_role = fb_role;
            planner_warm_usable = false;
            plan_fallback_note = format!(" · via fallback: {}", fb_slot.display_ref());
            metrics.record(fb_role, fb_started.elapsed().as_millis() as u64, &plan_outcome.usage);
            emitter.add_usage(&plan_outcome.usage);
        } else {
            emitter.add_usage(&plan_outcome.usage);
            metrics.record(plan_used_role, plan_started.elapsed().as_millis() as u64, &plan_outcome.usage);
        }

        if aborted(session, &cancel) {
            close_role_session(&planner_warm.role_session_id).await;
            checkpoint.phase = "aborted".into();
            checkpoint.updated_at_ms = pi_ai::now_ms();
            let _ = handoff.write_checkpoint(&checkpoint);
            let tr = emitter.emit_tool_end(
                &plan_call,
                "Cancelado pelo usuário".into(),
                true,
                plan_started.elapsed().as_millis() as u64,
            );
            emitter.end_delegation_turn(plan_turn_msg, vec![tr]);
            emitter.finish(
                "Orquestração cancelada durante o planejamento.",
                StopReason::Aborted,
                Some("Orchestration aborted".into()),
            );
            return Ok(());
        }
        if plan_outcome.stop_reason == StopReason::Error {
            close_role_session(&planner_warm.role_session_id).await;
            checkpoint.phase = "failed".into();
            checkpoint.updated_at_ms = pi_ai::now_ms();
            let _ = handoff.write_checkpoint(&checkpoint);
            let err = plan_outcome.error_message.unwrap_or_else(|| "Falha no Planejador / Revisor".into());
            let tr = emitter.emit_tool_end(&plan_call, err.clone(), true, plan_started.elapsed().as_millis() as u64);
            emitter.end_delegation_turn(plan_turn_msg, vec![tr]);
            emitter.finish(
                &format!(
                    "Não foi possível concluir o planejamento (`{}`): {err}",
                    roster.slot(plan_used_role).display_ref()
                ),
                StopReason::Error,
                Some(err),
            );
            return Ok(());
        }

        let mut plan_md = if plan_outcome.text.trim().is_empty() {
            "# Plano Técnico\n\n(O planejador não retornou texto.)\n".to_string()
        } else {
            plan_outcome.text.clone()
        };

        // Parse tasks — and recover with adaptive LOW thinking if output was truncated/missing JSON!
        let mut parsed = parse_plan_tasks_result(&plan_md);
        if !matches!(parsed, PlanParseResult::Tasks(_))
            && (matches!(parsed, PlanParseResult::MissingOrTruncated) || plan_outcome.stop_reason == StopReason::Length)
        {
            emitter.emit_tool_update(&plan_call, "recuperando bloco JSON de tarefas (thinking reduzido)…");
            let recovery_slot = ResolvedSlot {
                model: roster.slot(plan_used_role).model.clone(),
                thinking: clamp_thinking_level(&roster.slot(plan_used_role).model, ThinkingLevel::Low),
            };
            let rec_started = Instant::now();
            let recovery = run_role_phase(
                session,
                RolePhaseRequest {
                    role_session_id: format!("orch-{run_id}-planner-recover"),
                    phase_tag: "plan-recover",
                    slot: &recovery_slot,
                    system_prompt: "Retorne APENAS um bloco ```orchestrator-tasks ... ``` JSON válido com as tarefas do plano (incluindo assignee e depends_on), sem texto extra.".into(),
                    user_prompt: planner_tasks_recovery_prompt(&plan_md, &handoff.relative_root),
                    images: Vec::new(),
                    tools: Vec::new(),
                    on_progress: None,
                    keep_session_open: false,
                },
                &cancel,
            )
            .await;
            emitter.add_usage(&recovery.usage);
            metrics.record(plan_used_role, rec_started.elapsed().as_millis() as u64, &recovery.usage);
            if !recovery.text.trim().is_empty() {
                let recovered = parse_plan_tasks_result(&recovery.text);
                if matches!(recovered, PlanParseResult::Tasks(_) | PlanParseResult::EmptyExplicit) {
                    plan_md.push_str("\n\n## Tarefas (recuperadas)\n\n");
                    plan_md.push_str(recovery.text.trim());
                    plan_md.push('\n');
                    parsed = recovered;
                }
            }
            if matches!(parsed, PlanParseResult::MissingOrTruncated)
                && let Some(raw_block) = extract_fenced_block(&plan_md, "orchestrator-tasks")
            {
                let salvaged = salvage_truncated_json_tasks(&raw_block);
                if !salvaged.is_empty() {
                    parsed = PlanParseResult::Tasks(salvaged);
                }
            }
        }

        handoff.write_markdown(&handoff.plan_path(), &plan_md)?;

        let tasks = match parsed {
            PlanParseResult::Tasks(tasks) => tasks,
            PlanParseResult::EmptyExplicit => {
                close_role_session(&planner_warm.role_session_id).await;
                checkpoint.phase = "completed".into();
                checkpoint.plan_ready = true;
                checkpoint.updated_at_ms = pi_ai::now_ms();
                let _ = handoff.write_checkpoint(&checkpoint);
                let tr = emitter.emit_tool_end(
                    &plan_call,
                    format!("Plano salvo em {plan_rel} (resposta direta, sem tarefas de código){plan_fallback_note}"),
                    false,
                    plan_started.elapsed().as_millis() as u64,
                );
                emitter.end_delegation_turn(plan_turn_msg, vec![tr]);
                let clean_reply = strip_fenced_block(&plan_md, "orchestrator-tasks");
                emitter.finish(&clean_reply, StopReason::Stop, None);
                return Ok(());
            }
            PlanParseResult::MissingOrTruncated => {
                close_role_session(&planner_warm.role_session_id).await;
                checkpoint.phase = "failed".into();
                checkpoint.updated_at_ms = pi_ai::now_ms();
                let _ = handoff.write_checkpoint(&checkpoint);
                let err = format!(
                    "O Planejador ({}) gerou {plan_rel}, mas não conseguiu produzir um bloco `orchestrator-tasks` válido para delegar as tarefas.",
                    roster.slot(plan_used_role).display_ref()
                );
                let tr =
                    emitter.emit_tool_end(&plan_call, err.clone(), true, plan_started.elapsed().as_millis() as u64);
                emitter.end_delegation_turn(plan_turn_msg, vec![tr]);
                emitter.finish(&err, StopReason::Error, Some(err.clone()));
                return Ok(());
            }
        };

        if planner_warm_usable {
            warm_sessions.insert(OrchestratorRole::Planner, planner_warm);
        } else {
            close_role_session(&planner_warm.role_session_id).await;
        }

        checkpoint.plan_ready = true;
        checkpoint.phase = "executing".into();
        checkpoint.tasks = tasks
            .iter()
            .map(|t| TaskCheckpoint {
                id: t.id.clone(),
                title: t.title.clone(),
                assignee: t.assignee,
                status: TaskStatus::Pending,
                delivery_rel: None,
                changed_files: Vec::new(),
                compact_body: None,
                error: None,
            })
            .collect();
        checkpoint.updated_at_ms = pi_ai::now_ms();
        let _ = handoff.write_checkpoint(&checkpoint);

        let builder_count = tasks.iter().filter(|t| t.assignee.role() == OrchestratorRole::Builder).count();
        let fast_count = tasks.iter().filter(|t| t.assignee.role() == OrchestratorRole::FastWorker).count();
        let plan_summary = format!(
            "Plano salvo em {plan_rel} · {} tarefa(s) ({builder_count} Principal, {fast_count} Rápido) · {} ferramentas{plan_fallback_note}",
            tasks.len(),
            plan_outcome.tool_calls
        );
        let plan_tr = emitter.emit_tool_end(&plan_call, plan_summary, false, plan_started.elapsed().as_millis() as u64);
        emitter.end_delegation_turn(plan_turn_msg, vec![plan_tr]);

        (handoff, checkpoint, brief_md, plan_md, tasks, plan_rel)
    };

    // -------------------------------------------------------------------------
    // Phase 2: Parallel Waves + Warm Session Reuse + Fallback + Checkpoints
    // -------------------------------------------------------------------------
    let done_before = checkpoint.done_count();
    let waves: Vec<Vec<usize>> = schedule_task_waves(&tasks)
        .into_iter()
        .map(|wave| {
            wave.into_iter()
                .filter(|&idx| checkpoint.tasks.get(idx).is_none_or(|c| c.status != TaskStatus::Done))
                .collect::<Vec<_>>()
        })
        .filter(|wave| !wave.is_empty())
        .collect();
    let total_waves = waves.len();
    let mut exec_failed: Option<(StopReason, String)> = None;

    for (wave_idx, wave) in waves.iter().enumerate() {
        if aborted(session, &cancel) {
            exec_failed = Some((StopReason::Aborted, "Orchestration aborted".into()));
            break;
        }

        // Count occurrences of each role in this wave: a role appearing once can reuse its warm session.
        let mut role_counts: HashMap<OrchestratorRole, usize> = HashMap::new();
        for &task_idx in wave {
            *role_counts.entry(tasks[task_idx].assignee.role()).or_insert(0) += 1;
        }

        let mut wave_calls = Vec::with_capacity(wave.len());
        let mut wave_announce = if wave_idx == 0 {
            if resumed_run {
                let prefix = if !frontdoor_intro.trim().is_empty() {
                    format!("{}\n\n", frontdoor_intro.trim())
                } else {
                    String::new()
                };
                if wave.len() > 1 {
                    format!(
                        "{prefix}Retomando execução em `{}` ({done_before}/{} tarefas já concluídas)! Disparando **{} tarefas pendentes em paralelo** (Onda 1/{total_waves}):\n",
                        handoff.relative_root,
                        tasks.len(),
                        wave.len(),
                    )
                } else {
                    let t = &tasks[wave[0]];
                    let role = t.assignee.role();
                    format!(
                        "{prefix}Retomando execução em `{}` ({done_before}/{} tarefas já concluídas)! Passando **{}** (*{}*) para o **{}** (`{}`).",
                        handoff.relative_root,
                        tasks.len(),
                        t.id,
                        t.title,
                        role.label(),
                        roster.slot(role).display_with_thinking(),
                    )
                }
            } else if wave.len() > 1 {
                format!(
                    "Plano pronto em `{plan_rel}` ({} tarefas em {} onda(s))! Agora estou disparando **{} tarefas em paralelo** (Onda 1/{total_waves}):\n",
                    tasks.len(),
                    total_waves,
                    wave.len()
                )
            } else {
                let t = &tasks[wave[0]];
                let role = t.assignee.role();
                format!(
                    "Plano pronto em `{plan_rel}` ({} tarefa(s))! Agora estou passando **{}** (*{}*) para o **{}** (`{}`).",
                    tasks.len(),
                    t.id,
                    t.title,
                    role.label(),
                    roster.slot(role).display_with_thinking(),
                )
            }
        } else if wave.len() > 1 {
            format!(
                "Onda {}/{total_waves} concluída! Agora estou disparando **{} tarefas em paralelo** (Onda {}/{total_waves}):\n",
                wave_idx,
                wave.len(),
                wave_idx + 1,
            )
        } else {
            let t = &tasks[wave[0]];
            let role = t.assignee.role();
            let reused = warm_sessions.contains_key(&role);
            if reused {
                format!(
                    "Etapa anterior concluída! Continuando na mesma sessão do **{}** (`{}`) com **{}** (*{}*).",
                    role.label(),
                    roster.slot(role).display_with_thinking(),
                    t.id,
                    t.title,
                )
            } else {
                format!(
                    "Etapa anterior concluída! Agora estou passando **{}** (*{}*) para o **{}** (`{}`).",
                    t.id,
                    t.title,
                    role.label(),
                    roster.slot(role).display_with_thinking(),
                )
            }
        };

        for &task_idx in wave {
            let task = &tasks[task_idx];
            let role = task.assignee.role();
            let slot = roster.slot(role);
            let delivery_rel = relative_display(session.cwd(), &handoff.task_delivery_path(&task.id, &task.title));
            if wave.len() > 1 {
                wave_announce.push_str(&format!(
                    "\n- **{}** — {} → **{}** (`{}`)",
                    task.id,
                    task.title,
                    role.label(),
                    slot.display_with_thinking()
                ));
            }
            wave_calls.push(ToolCall {
                id: format!("orch-task-{run_id}-{}", task_idx + 1),
                name: "orchestrator_task".into(),
                arguments: json_object(json!({
                    "task_id": task.id,
                    "title": task.title,
                    "role": role.label(),
                    "model": slot.display_with_thinking(),
                    "artifact": delivery_rel,
                })),
                ..ToolCall::default()
            });
        }

        let wave_turn_msg = emitter.start_delegation_turn(&wave_announce, wave_calls.clone());

        // Prepare each task in this wave (write full .md brief + take warm session when exclusive).
        struct PreparedTask {
            task_idx: usize,
            role: OrchestratorRole,
            call: ToolCall,
            rel_delivery: String,
            delivery_path: std::path::PathBuf,
            prompt: String,
            fallback_prompt: String,
            system_prompt: String,
            warm: Option<WarmRoleSession>,
            can_keep_warm: bool,
            reused_warm: bool,
        }

        let mut prepared = Vec::with_capacity(wave.len());
        let delivery_snapshot_len = deliveries.len();
        for (&task_idx, call) in wave.iter().zip(wave_calls.iter()) {
            let task = &tasks[task_idx];
            let role = task.assignee.role();
            let can_keep_warm = role_counts.get(&role).copied().unwrap_or(0) == 1;
            let warm = if can_keep_warm { warm_sessions.remove(&role) } else { None };
            let reused_warm = warm.is_some();

            let task_brief_path = handoff.task_brief_path(&task.id, &task.title);
            let task_delivery_path = handoff.task_delivery_path(&task.id, &task.title);
            let rel_brief = relative_display(session.cwd(), &task_brief_path);
            let rel_delivery = relative_display(session.cwd(), &task_delivery_path);

            // Persist the full compact brief .md on disk for auditability.
            let full_brief = worker_task_brief_markdown(task, &plan_md, &deliveries, &handoff.relative_root);
            handoff.write_markdown(&task_brief_path, &full_brief)?;

            let fallback_prompt = format!(
                "Execute a tarefa descrita no briefing `{rel_brief}` abaixo.\n\
                 Crie/edite os arquivos reais no workspace usando as ferramentas e rode as verificações necessárias.\n\
                 Ao terminar, responda com o relatório Markdown objetivo de entrega (que será salvo em `{rel_delivery}`).\n\n---\n\n{full_brief}"
            );
            let prompt = if let Some(ref w) = warm {
                let external_since: Vec<DeliverySummary> = deliveries
                    .get(w.last_seen_delivery_idx..)
                    .unwrap_or(&[])
                    .iter()
                    .filter(|d| d.role != role)
                    .cloned()
                    .collect();
                let cont = worker_task_continuation_markdown(task, &external_since, &handoff.relative_root);
                format!(
                    "Execute a próxima tarefa abaixo (briefing arquivado em `{rel_brief}`).\n\
                     Crie/edite os arquivos reais no workspace e entregue o relatório Markdown objetivo (salvo em `{rel_delivery}`).\n\n---\n\n{cont}"
                )
            } else {
                fallback_prompt.clone()
            };

            emitter.emit_tool_start(call);
            let start_msg = if reused_warm {
                format!("continuando {} na sessão ativa ({})…", task.id, roster.slot(role).display_ref())
            } else {
                format!("iniciando {} ({})…", task.id, roster.slot(role).display_ref())
            };
            emitter.emit_tool_update(call, &start_msg);

            prepared.push(PreparedTask {
                task_idx,
                role,
                call: call.clone(),
                rel_delivery,
                delivery_path: task_delivery_path,
                prompt,
                fallback_prompt,
                system_prompt: worker_system_prompt(role, &handoff.relative_root, session.cwd()),
                warm,
                can_keep_warm,
                reused_warm,
            });
        }

        struct TaskExecResult {
            task_idx: usize,
            role: OrchestratorRole,
            used_role: OrchestratorRole,
            call: ToolCall,
            rel_delivery: String,
            delivery_path: std::path::PathBuf,
            reused_warm: bool,
            is_warm_candidate: bool,
            warm_session: WarmRoleSession,
            outcome: RoleOutcome,
            primary_usage: Option<(u64, Usage)>,
            fallback_note: String,
            elapsed_ms: u64,
        }

        // Execute all tasks in this wave concurrently (with automatic model fallback on exhausted retries).
        let futs = prepared.into_iter().map(|item| {
            let slot = roster.slot(item.role);
            let fallback = fallback_slot_for(&roster, item.role);
            let tools = exec_tools.clone();
            let cancel = cancel.clone();
            let run_id_ref = &run_id;
            let handoff_rel = &handoff.relative_root;
            let on_progress = progress_emitter(session, &item.call);
            async move {
                let started = Instant::now();
                let phase_tag = format!("task-{}", item.task_idx + 1);
                let (mut warm_session, mut is_warm_candidate) = match item.warm {
                    Some(w) => (w, true),
                    None => (
                        WarmRoleSession {
                            role_session_id: if item.can_keep_warm {
                                format!("orch-{run_id_ref}-{}-warm", item.role.key())
                            } else {
                                format!("orch-{run_id_ref}-{}-{phase_tag}", item.role.key())
                            },
                            context: AgentContext { system_prompt: None, messages: Vec::new(), tools: Vec::new() },
                            last_seen_delivery_idx: 0,
                        },
                        item.can_keep_warm,
                    ),
                };

                let mut outcome = run_role_phase_with_context(
                    session,
                    RolePhaseRequest {
                        role_session_id: warm_session.role_session_id.clone(),
                        phase_tag: &phase_tag,
                        slot,
                        system_prompt: item.system_prompt,
                        user_prompt: item.prompt,
                        images: Vec::new(),
                        tools: tools.clone(),
                        on_progress: on_progress.clone(),
                        keep_session_open: is_warm_candidate,
                    },
                    &mut warm_session.context,
                    &cancel,
                )
                .await;

                let mut used_role = item.role;
                let mut primary_usage = None;
                let mut fallback_note = String::new();
                let mut reused_warm = item.reused_warm;
                let mut phase_started = started;

                if outcome.stop_reason == StopReason::Error
                    && outcome.retryable_error
                    && !aborted(session, &cancel)
                    && let Some((fb_role, fb_slot)) = fallback
                {
                    if is_warm_candidate {
                        close_role_session(&warm_session.role_session_id).await;
                    }
                    primary_usage = Some((started.elapsed().as_millis() as u64, outcome.usage));
                    if let Some(cb) = &on_progress {
                        cb(format!(
                            "fallback → {} ({}) após falha em {}",
                            fb_role.label(),
                            fb_slot.display_ref(),
                            slot.display_ref()
                        ));
                    }
                    phase_started = Instant::now();
                    outcome = run_role_phase(
                        session,
                        RolePhaseRequest {
                            role_session_id: format!("orch-{run_id_ref}-{phase_tag}-fallback"),
                            phase_tag: &phase_tag,
                            slot: fb_slot,
                            system_prompt: worker_system_prompt(fb_role, handoff_rel, session.cwd()),
                            user_prompt: item.fallback_prompt,
                            images: Vec::new(),
                            tools,
                            on_progress,
                            keep_session_open: false,
                        },
                        &cancel,
                    )
                    .await;
                    used_role = fb_role;
                    is_warm_candidate = false;
                    reused_warm = false;
                    fallback_note = format!(" · via fallback: {}", fb_slot.display_ref());
                }

                let elapsed_ms = phase_started.elapsed().as_millis() as u64;
                TaskExecResult {
                    task_idx: item.task_idx,
                    role: item.role,
                    used_role,
                    call: item.call,
                    rel_delivery: item.rel_delivery,
                    delivery_path: item.delivery_path,
                    reused_warm,
                    is_warm_candidate,
                    warm_session,
                    outcome,
                    primary_usage,
                    fallback_note,
                    elapsed_ms,
                }
            }
        });

        let results = join_all(futs).await;
        let mut wave_tool_results = Vec::with_capacity(results.len());

        for res in results {
            if let Some((prim_ms, ref prim_u)) = res.primary_usage {
                emitter.add_usage(prim_u);
                metrics.record(res.role, prim_ms, prim_u);
            }
            emitter.add_usage(&res.outcome.usage);
            metrics.record(res.used_role, res.elapsed_ms, &res.outcome.usage);
            let total_elapsed = res.elapsed_ms + res.primary_usage.as_ref().map_or(0, |(ms, _)| *ms);
            let task = &tasks[res.task_idx];
            let slot = roster.slot(res.used_role);

            if aborted(session, &cancel) {
                if res.is_warm_candidate {
                    close_role_session(&res.warm_session.role_session_id).await;
                }
                let tr = emitter.emit_tool_end(&res.call, "Cancelado pelo usuário".into(), true, total_elapsed);
                wave_tool_results.push(tr);
                exec_failed = Some((StopReason::Aborted, "Orchestration aborted".into()));
                continue;
            }
            if res.outcome.stop_reason == StopReason::Error {
                if res.is_warm_candidate {
                    close_role_session(&res.warm_session.role_session_id).await;
                }
                let err = res.outcome.error_message.unwrap_or_else(|| format!("Falha em {}", res.used_role.label()));
                if let Some(cp_task) = checkpoint.tasks.get_mut(res.task_idx) {
                    cp_task.status = TaskStatus::Failed;
                    cp_task.error = Some(err.clone());
                }
                let tr = emitter.emit_tool_end(&res.call, err.clone(), true, total_elapsed);
                wave_tool_results.push(tr);
                if exec_failed.is_none() {
                    exec_failed = Some((
                        StopReason::Error,
                        format!("Erro em {} (`{}`): {err}", res.used_role.label(), slot.display_ref()),
                    ));
                }
                continue;
            }

            let delivery_md = if res.outcome.text.trim().is_empty() {
                format!(
                    "# Entrega `{}`\n\n(Concluído sem texto adicional; {} chamadas de ferramenta.)\n",
                    task.id, res.outcome.tool_calls
                )
            } else {
                res.outcome.text.clone()
            };
            handoff.write_markdown(&res.delivery_path, &delivery_md)?;

            let compact =
                summarize_delivery(&task.id, &task.title, &res.rel_delivery, &res.outcome.changed_files, &delivery_md);
            if let Some(cp_task) = checkpoint.tasks.get_mut(res.task_idx) {
                cp_task.status = TaskStatus::Done;
                cp_task.delivery_rel = Some(res.rel_delivery.clone());
                cp_task.changed_files = res.outcome.changed_files.clone();
                cp_task.compact_body = Some(compact.clone());
                cp_task.error = None;
            }
            deliveries.push(DeliverySummary {
                task_id: task.id.clone(),
                title: task.title.clone(),
                role: res.role,
                rel_path: res.rel_delivery.clone(),
                changed_files: res.outcome.changed_files.clone(),
                compact_body: compact,
            });

            if res.is_warm_candidate {
                let mut warm = res.warm_session;
                warm.last_seen_delivery_idx = delivery_snapshot_len + 1;
                warm_sessions.insert(res.role, warm);
            }

            let files_note = format_files_note(&res.outcome.changed_files);
            let cache_note = if res.reused_warm { " · sessão reutilizada" } else { "" };
            let tr = emitter.emit_tool_end(
                &res.call,
                format!(
                    "Entrega em {} ({} ferramentas){cache_note}{}{files_note}",
                    res.rel_delivery, res.outcome.tool_calls, res.fallback_note
                ),
                false,
                total_elapsed,
            );
            wave_tool_results.push(tr);
        }

        // Persist checkpoint after each wave so any interruption can resume without redoing finished tasks.
        checkpoint.updated_at_ms = pi_ai::now_ms();
        let _ = handoff.write_checkpoint(&checkpoint);

        // Update all warm sessions' seen cursor to the end of this wave so they only see *other*
        // roles' deliveries added after this point.
        for (&role_key, warm) in warm_sessions.iter_mut() {
            if role_counts.contains_key(&role_key) {
                warm.last_seen_delivery_idx = deliveries.len();
            }
        }

        emitter.end_delegation_turn(wave_turn_msg, wave_tool_results);

        if exec_failed.is_some() {
            break;
        }
    }

    if let Some((reason, msg)) = exec_failed {
        close_warm_sessions(&mut warm_sessions).await;
        checkpoint.phase = if reason == StopReason::Aborted { "aborted".into() } else { "failed".into() };
        checkpoint.updated_at_ms = pi_ai::now_ms();
        let _ = handoff.write_checkpoint(&checkpoint);
        let done = checkpoint.done_count();
        let resume_tip = format!(
            "\n\nCheckpoint salvo em `{}/state.json` ({done}/{} concluídas) — diga **\"continua\"** para retomar da tarefa pendente.",
            handoff.relative_root,
            checkpoint.tasks.len()
        );
        let user_msg = if reason == StopReason::Aborted {
            format!("Orquestração cancelada durante a execução das tarefas.{resume_tip}")
        } else {
            format!("{msg}{resume_tip}")
        };
        emitter.finish(&user_msg, reason, Some(msg));
        return Ok(());
    }

    // -------------------------------------------------------------------------
    // Phase 3: Pre-Review Verification + Warm Planner/Reviewer + Parallel Fixes
    // -------------------------------------------------------------------------
    checkpoint.phase = "reviewing".into();
    checkpoint.updated_at_ms = pi_ai::now_ms();
    let _ = handoff.write_checkpoint(&checkpoint);

    let mut final_summary = String::new();
    let mut approved = false;
    let mut rounds_run = 0u8;

    for round in 1..=roster.max_review_rounds {
        if aborted(session, &cancel) {
            close_warm_sessions(&mut warm_sessions).await;
            checkpoint.phase = "aborted".into();
            checkpoint.updated_at_ms = pi_ai::now_ms();
            let _ = handoff.write_checkpoint(&checkpoint);
            emitter.finish(
                "Orquestração cancelada antes da revisão.",
                StopReason::Aborted,
                Some("Orchestration aborted".into()),
            );
            return Ok(());
        }
        rounds_run = round;
        let review_path = handoff.review_path(round);
        let rel_review = relative_display(session.cwd(), &review_path);

        let review_call = ToolCall {
            id: format!("orch-review-{run_id}-r{round}"),
            name: "orchestrator_review".into(),
            arguments: json_object(json!({
                "round": round,
                "max_rounds": roster.max_review_rounds,
                "role": OrchestratorRole::Planner.label(),
                "model": roster.planner.display_with_thinking(),
                "artifact": rel_review,
            })),
            ..ToolCall::default()
        };
        let review_announce = if round == 1 {
            format!(
                "Todas as tarefas foram entregues! Agora estou rodando a verificação rápida e passando o resultado para o **{}** (`{}`) revisar tudo.",
                OrchestratorRole::Planner.label(),
                roster.planner.display_with_thinking(),
            )
        } else {
            format!(
                "Correções da rodada {} concluídas! Agora estou passando novamente para o **{}** validar (rodada {round}/{}).",
                round - 1,
                OrchestratorRole::Planner.label(),
                roster.max_review_rounds,
            )
        };
        let review_turn_msg = emitter.start_delegation_turn(&review_announce, vec![review_call.clone()]);
        emitter.emit_tool_start(&review_call);
        emitter.emit_tool_update(&review_call, "rodando verificação automática pré-revisão…");
        let review_started = Instant::now();

        let auto_verify = run_prereview_verification(session.cwd(), &plan_md, &deliveries, &cancel).await;
        if let Some(ref verify_md) = auto_verify {
            let _ = handoff.write_markdown(&handoff.verification_path(round), verify_md);
        }

        // Reuse the warm Planner / Reviewer session across planning and review rounds!
        let existing_planner_warm = warm_sessions.remove(&OrchestratorRole::Planner);
        let reused_planner_warm = existing_planner_warm.is_some();
        let mut planner_warm = existing_planner_warm.unwrap_or_else(|| WarmRoleSession {
            role_session_id: format!("orch-{run_id}-planner-warm"),
            context: AgentContext { system_prompt: None, messages: Vec::new(), tools: Vec::new() },
            last_seen_delivery_idx: 0,
        });

        let full_review_prompt = reviewer_user_prompt(
            &brief_md,
            &plan_md,
            &deliveries,
            auto_verify.as_deref(),
            &handoff.relative_root,
            round,
        );
        let review_prompt = if reused_planner_warm {
            let new_deliveries: Vec<DeliverySummary> =
                deliveries.get(planner_warm.last_seen_delivery_idx..).unwrap_or(&[]).to_vec();
            reviewer_continuation_prompt(
                &new_deliveries,
                auto_verify.as_deref(),
                &handoff.relative_root,
                round,
                roster.max_review_rounds,
            )
        } else {
            full_review_prompt.clone()
        };

        emitter.emit_tool_update(
            &review_call,
            &format!(
                "validando entregas com o Revisor (rodada {round}/{}{})…",
                roster.max_review_rounds,
                if reused_planner_warm { " · sessão reutilizada" } else { "" }
            ),
        );

        let review_tag = format!("review-r{round}");
        let mut review_outcome = run_role_phase_with_context(
            session,
            RolePhaseRequest {
                role_session_id: planner_warm.role_session_id.clone(),
                phase_tag: &review_tag,
                slot: &roster.planner,
                system_prompt: reviewer_system_prompt(
                    &handoff.relative_root,
                    session.cwd(),
                    round,
                    roster.max_review_rounds,
                ),
                user_prompt: review_prompt,
                images: Vec::new(),
                tools: review_tools.clone(),
                on_progress: progress_emitter(session, &review_call),
                keep_session_open: true,
            },
            &mut planner_warm.context,
            &cancel,
        )
        .await;

        let mut review_used_role = OrchestratorRole::Planner;
        let mut review_fallback_note = String::new();
        let mut keep_planner_warm = review_outcome.stop_reason != StopReason::Error && !aborted(session, &cancel);

        // Automatic model fallback if the Reviewer exhausts transient provider retries.
        if review_outcome.stop_reason == StopReason::Error
            && review_outcome.retryable_error
            && !aborted(session, &cancel)
            && let Some((fb_role, fb_slot)) = fallback_slot_for(&roster, OrchestratorRole::Planner)
        {
            close_role_session(&planner_warm.role_session_id).await;
            emitter.add_usage(&review_outcome.usage);
            metrics.record(
                OrchestratorRole::Planner,
                review_started.elapsed().as_millis() as u64,
                &review_outcome.usage,
            );
            emitter.emit_tool_update(
                &review_call,
                &format!(
                    "fallback → {} ({}) após falha em {}",
                    fb_role.label(),
                    fb_slot.display_ref(),
                    roster.planner.display_ref()
                ),
            );
            let fb_started = Instant::now();
            review_outcome = run_role_phase(
                session,
                RolePhaseRequest {
                    role_session_id: format!("orch-{run_id}-review-r{round}-fallback"),
                    phase_tag: &review_tag,
                    slot: fb_slot,
                    system_prompt: reviewer_system_prompt(
                        &handoff.relative_root,
                        session.cwd(),
                        round,
                        roster.max_review_rounds,
                    ),
                    user_prompt: full_review_prompt,
                    images: Vec::new(),
                    tools: review_tools.clone(),
                    on_progress: progress_emitter(session, &review_call),
                    keep_session_open: false,
                },
                &cancel,
            )
            .await;
            review_used_role = fb_role;
            keep_planner_warm = false;
            review_fallback_note = format!(" · via fallback: {}", fb_slot.display_ref());
            emitter.add_usage(&review_outcome.usage);
            metrics.record(fb_role, fb_started.elapsed().as_millis() as u64, &review_outcome.usage);
        } else {
            emitter.add_usage(&review_outcome.usage);
            metrics.record(review_used_role, review_started.elapsed().as_millis() as u64, &review_outcome.usage);
        }
        let review_elapsed = review_started.elapsed().as_millis() as u64;

        if aborted(session, &cancel) {
            close_role_session(&planner_warm.role_session_id).await;
            close_warm_sessions(&mut warm_sessions).await;
            checkpoint.phase = "aborted".into();
            checkpoint.updated_at_ms = pi_ai::now_ms();
            let _ = handoff.write_checkpoint(&checkpoint);
            let tr = emitter.emit_tool_end(&review_call, "Cancelado pelo usuário".into(), true, review_elapsed);
            emitter.end_delegation_turn(review_turn_msg, vec![tr]);
            emitter.finish(
                "Orquestração cancelada durante a revisão.",
                StopReason::Aborted,
                Some("Orchestration aborted".into()),
            );
            return Ok(());
        }
        if review_outcome.stop_reason == StopReason::Error {
            close_role_session(&planner_warm.role_session_id).await;
            close_warm_sessions(&mut warm_sessions).await;
            checkpoint.phase = "failed".into();
            checkpoint.updated_at_ms = pi_ai::now_ms();
            let _ = handoff.write_checkpoint(&checkpoint);
            let err = review_outcome.error_message.unwrap_or_else(|| "Falha na revisão".into());
            let tr = emitter.emit_tool_end(&review_call, err.clone(), true, review_elapsed);
            emitter.end_delegation_turn(review_turn_msg, vec![tr]);
            emitter.finish(
                &format!("Erro na revisão (`{}`): {err}", roster.slot(review_used_role).display_ref()),
                StopReason::Error,
                Some(err),
            );
            return Ok(());
        }

        if keep_planner_warm {
            planner_warm.last_seen_delivery_idx = deliveries.len();
            warm_sessions.insert(OrchestratorRole::Planner, planner_warm);
        }

        let review_md = if review_outcome.text.trim().is_empty() {
            format!("# Revisão Rodada {round}\n\n(Sem observações adicionais.)\n")
        } else {
            review_outcome.text.clone()
        };
        handoff.write_markdown(&review_path, &review_md)?;

        let verdict = parse_review_verdict(&review_md);
        final_summary = if verdict.summary.trim().is_empty() {
            strip_fenced_block(&review_md, "orchestrator-review")
        } else {
            verdict.summary.clone()
        };

        let warm_badge =
            if reused_planner_warm && review_fallback_note.is_empty() { " · sessão reutilizada" } else { "" };
        let review_badge = if verdict.approved {
            format!(
                "Aprovado · relatório em {rel_review} ({} ferramentas){warm_badge}{review_fallback_note}",
                review_outcome.tool_calls
            )
        } else if verdict.fixes.is_empty() {
            format!("Concluído sem correções estruturadas · {rel_review}{warm_badge}{review_fallback_note}")
        } else {
            format!(
                "Solicitou {} correção(ões) · relatório em {rel_review} ({} ferramentas){warm_badge}{review_fallback_note}",
                verdict.fixes.len(),
                review_outcome.tool_calls
            )
        };
        let review_tr = emitter.emit_tool_end(&review_call, review_badge, false, review_elapsed);
        emitter.end_delegation_turn(review_turn_msg, vec![review_tr]);

        if verdict.approved || verdict.fixes.is_empty() {
            approved = verdict.approved;
            break;
        }
        if round == roster.max_review_rounds {
            break;
        }

        // Dispatch targeted fixes in parallel waves (concurrent across distinct roles, reusing warm sessions!).
        let fix_waves = schedule_fix_waves(&verdict.fixes);
        let mut fix_failed: Option<(StopReason, String)> = None;

        for (fw_idx, fix_wave) in fix_waves.iter().enumerate() {
            if aborted(session, &cancel) {
                fix_failed = Some((StopReason::Aborted, "Orchestration aborted".into()));
                break;
            }
            let mut fix_calls = Vec::with_capacity(fix_wave.len());
            let mut fix_announce = if fw_idx == 0 {
                if fix_wave.len() > 1 {
                    format!(
                        "A revisão (rodada {round}) apontou **{} ajuste(s)**. Disparando **{} correções em paralelo**:\n",
                        verdict.fixes.len(),
                        fix_wave.len()
                    )
                } else {
                    format!(
                        "A revisão (rodada {round}) apontou **{} ajuste(s)**. Agora estou enviando as correções:\n",
                        verdict.fixes.len()
                    )
                }
            } else {
                format!("Continuando correções da rodada {round} (etapa {}):\n", fw_idx + 1)
            };

            for &fix_idx in fix_wave {
                let fix = &verdict.fixes[fix_idx];
                let role = fix.assignee.role();
                let slot = roster.slot(role);
                let rel_fix_delivery =
                    relative_display(session.cwd(), &handoff.fix_delivery_path(round, &fix.id, &fix.title));
                fix_announce.push_str(&format!(
                    "\n- **{}** — {} → **{}** (`{}`)",
                    fix.id,
                    fix.title,
                    role.label(),
                    slot.display_with_thinking()
                ));
                fix_calls.push(ToolCall {
                    id: format!("orch-fix-{run_id}-r{round}-{}", fix_idx + 1),
                    name: "orchestrator_fix".into(),
                    arguments: json_object(json!({
                        "task_id": fix.id,
                        "title": fix.title,
                        "role": role.label(),
                        "model": slot.display_with_thinking(),
                        "artifact": rel_fix_delivery,
                    })),
                    ..ToolCall::default()
                });
            }

            let fix_turn_msg = emitter.start_delegation_turn(&fix_announce, fix_calls.clone());

            struct PreparedFix {
                fix_idx: usize,
                role: OrchestratorRole,
                call: ToolCall,
                rel_fix_delivery: String,
                fix_delivery_path: std::path::PathBuf,
                worker_prompt: String,
                fallback_prompt: String,
                warm_session: WarmRoleSession,
                reused_warm: bool,
            }

            let mut prepared_fixes = Vec::with_capacity(fix_wave.len());
            for (&fix_idx, call) in fix_wave.iter().zip(fix_calls.iter()) {
                let fix = &verdict.fixes[fix_idx];
                let role = fix.assignee.role();
                let slot = roster.slot(role);
                let fix_brief_path = handoff.fix_brief_path(round, &fix.id, &fix.title);
                let fix_delivery_path = handoff.fix_delivery_path(round, &fix.id, &fix.title);
                let rel_fix_brief = relative_display(session.cwd(), &fix_brief_path);
                let rel_fix_delivery = relative_display(session.cwd(), &fix_delivery_path);

                let fix_brief = fix_brief_markdown(fix, round, &plan_md, &review_md, &handoff.relative_root);
                handoff.write_markdown(&fix_brief_path, &fix_brief)?;

                let warm = warm_sessions.remove(&role);
                let reused_warm = warm.is_some();
                let warm_session = warm.unwrap_or_else(|| WarmRoleSession {
                    role_session_id: format!("orch-{run_id}-{}-warm", role.key()),
                    context: AgentContext { system_prompt: None, messages: Vec::new(), tools: Vec::new() },
                    last_seen_delivery_idx: deliveries.len(),
                });

                let fallback_prompt = format!(
                    "Aplique a correção descrita em `{rel_fix_brief}` abaixo.\n\
                     Ao terminar, responda com o relatório Markdown de entrega (que será salvo em `{rel_fix_delivery}`).\n\n---\n\n{fix_brief}"
                );
                let worker_prompt = if reused_warm {
                    format!(
                        "O Planejador/Revisor pediu a correção `{}` (*{}*) na rodada {round} (briefing em `{rel_fix_brief}`).\n\n\
                         ## O que corrigir\n\n{}\n\n\
                         Aplique a correção diretamente nos arquivos e responda com o relatório Markdown curto de entrega (salvo em `{rel_fix_delivery}`).",
                        fix.id,
                        fix.title,
                        fix.instructions.trim()
                    )
                } else {
                    fallback_prompt.clone()
                };

                emitter.emit_tool_start(call);
                emitter.emit_tool_update(call, &format!("aplicando correção {} ({})…", fix.id, slot.display_ref()));

                prepared_fixes.push(PreparedFix {
                    fix_idx,
                    role,
                    call: call.clone(),
                    rel_fix_delivery,
                    fix_delivery_path,
                    worker_prompt,
                    fallback_prompt,
                    warm_session,
                    reused_warm,
                });
            }

            struct FixExecResult {
                fix_idx: usize,
                role: OrchestratorRole,
                used_role: OrchestratorRole,
                call: ToolCall,
                rel_fix_delivery: String,
                fix_delivery_path: std::path::PathBuf,
                warm_session: WarmRoleSession,
                keep_warm: bool,
                reused_warm: bool,
                outcome: RoleOutcome,
                primary_usage: Option<(u64, Usage)>,
                fallback_note: String,
                elapsed_ms: u64,
            }

            let fix_futs = prepared_fixes.into_iter().map(|mut item| {
                let slot = roster.slot(item.role);
                let fallback = fallback_slot_for(&roster, item.role);
                let tools = exec_tools.clone();
                let cancel = cancel.clone();
                let run_id_ref = &run_id;
                let handoff_rel = &handoff.relative_root;
                let on_progress = progress_emitter(session, &item.call);
                async move {
                    let fix_started = Instant::now();
                    let fix_tag = format!("fix-r{round}-{}", item.fix_idx + 1);
                    let mut outcome = run_role_phase_with_context(
                        session,
                        RolePhaseRequest {
                            role_session_id: item.warm_session.role_session_id.clone(),
                            phase_tag: &fix_tag,
                            slot,
                            system_prompt: worker_system_prompt(item.role, handoff_rel, session.cwd()),
                            user_prompt: item.worker_prompt,
                            images: Vec::new(),
                            tools: tools.clone(),
                            on_progress: on_progress.clone(),
                            keep_session_open: true,
                        },
                        &mut item.warm_session.context,
                        &cancel,
                    )
                    .await;

                    let mut used_role = item.role;
                    let mut keep_warm = true;
                    let mut reused_warm = item.reused_warm;
                    let mut primary_usage = None;
                    let mut fallback_note = String::new();
                    let mut phase_started = fix_started;

                    if outcome.stop_reason == StopReason::Error
                        && outcome.retryable_error
                        && !aborted(session, &cancel)
                        && let Some((fb_role, fb_slot)) = fallback
                    {
                        close_role_session(&item.warm_session.role_session_id).await;
                        primary_usage = Some((fix_started.elapsed().as_millis() as u64, outcome.usage));
                        if let Some(cb) = &on_progress {
                            cb(format!(
                                "fallback → {} ({}) após falha em {}",
                                fb_role.label(),
                                fb_slot.display_ref(),
                                slot.display_ref()
                            ));
                        }
                        phase_started = Instant::now();
                        outcome = run_role_phase(
                            session,
                            RolePhaseRequest {
                                role_session_id: format!("orch-{run_id_ref}-{fix_tag}-fallback"),
                                phase_tag: &fix_tag,
                                slot: fb_slot,
                                system_prompt: worker_system_prompt(fb_role, handoff_rel, session.cwd()),
                                user_prompt: item.fallback_prompt,
                                images: Vec::new(),
                                tools,
                                on_progress,
                                keep_session_open: false,
                            },
                            &cancel,
                        )
                        .await;
                        used_role = fb_role;
                        keep_warm = false;
                        reused_warm = false;
                        fallback_note = format!(" · via fallback: {}", fb_slot.display_ref());
                    }

                    FixExecResult {
                        fix_idx: item.fix_idx,
                        role: item.role,
                        used_role,
                        call: item.call,
                        rel_fix_delivery: item.rel_fix_delivery,
                        fix_delivery_path: item.fix_delivery_path,
                        warm_session: item.warm_session,
                        keep_warm,
                        reused_warm,
                        outcome,
                        primary_usage,
                        fallback_note,
                        elapsed_ms: phase_started.elapsed().as_millis() as u64,
                    }
                }
            });

            let fix_results = join_all(fix_futs).await;
            let mut fix_tool_results = Vec::with_capacity(fix_results.len());

            for res in fix_results {
                if let Some((prim_ms, ref prim_u)) = res.primary_usage {
                    emitter.add_usage(prim_u);
                    metrics.record(res.role, prim_ms, prim_u);
                }
                emitter.add_usage(&res.outcome.usage);
                metrics.record(res.used_role, res.elapsed_ms, &res.outcome.usage);
                let total_elapsed = res.elapsed_ms + res.primary_usage.as_ref().map_or(0, |(ms, _)| *ms);
                let fix = &verdict.fixes[res.fix_idx];
                let slot = roster.slot(res.used_role);

                if aborted(session, &cancel) {
                    if res.keep_warm {
                        close_role_session(&res.warm_session.role_session_id).await;
                    }
                    let tr = emitter.emit_tool_end(&res.call, "Cancelado pelo usuário".into(), true, total_elapsed);
                    fix_tool_results.push(tr);
                    fix_failed = Some((StopReason::Aborted, "Orchestration aborted".into()));
                    continue;
                }
                if res.outcome.stop_reason == StopReason::Error {
                    if res.keep_warm {
                        close_role_session(&res.warm_session.role_session_id).await;
                    }
                    let err = res
                        .outcome
                        .error_message
                        .unwrap_or_else(|| format!("Falha na correção ({})", res.used_role.label()));
                    let tr = emitter.emit_tool_end(&res.call, err.clone(), true, total_elapsed);
                    fix_tool_results.push(tr);
                    if fix_failed.is_none() {
                        fix_failed =
                            Some((StopReason::Error, format!("Erro na correção (`{}`): {err}", slot.display_ref())));
                    }
                    continue;
                }

                let fix_delivery_md = if res.outcome.text.trim().is_empty() {
                    format!("# Entrega Correção `{}`\n\n(Concluída sem texto adicional.)\n", fix.id)
                } else {
                    res.outcome.text.clone()
                };
                handoff.write_markdown(&res.fix_delivery_path, &fix_delivery_md)?;
                let compact = summarize_delivery(
                    &fix.id,
                    &fix.title,
                    &res.rel_fix_delivery,
                    &res.outcome.changed_files,
                    &fix_delivery_md,
                );
                deliveries.push(DeliverySummary {
                    task_id: fix.id.clone(),
                    title: fix.title.clone(),
                    role: res.role,
                    rel_path: res.rel_fix_delivery.clone(),
                    changed_files: res.outcome.changed_files.clone(),
                    compact_body: compact,
                });
                if res.keep_warm {
                    let mut warm = res.warm_session;
                    warm.last_seen_delivery_idx = deliveries.len();
                    warm_sessions.insert(res.role, warm);
                }

                let files_note = format_files_note(&res.outcome.changed_files);
                let cache_note = if res.reused_warm { " · sessão reutilizada" } else { "" };
                let tr = emitter.emit_tool_end(
                    &res.call,
                    format!(
                        "Correção em {} ({} ferramentas){cache_note}{}{files_note}",
                        res.rel_fix_delivery, res.outcome.tool_calls, res.fallback_note
                    ),
                    false,
                    total_elapsed,
                );
                fix_tool_results.push(tr);
            }

            emitter.end_delegation_turn(fix_turn_msg, fix_tool_results);

            if fix_failed.is_some() {
                break;
            }
        }

        if let Some((reason, msg)) = fix_failed {
            close_warm_sessions(&mut warm_sessions).await;
            checkpoint.phase = if reason == StopReason::Aborted { "aborted".into() } else { "failed".into() };
            checkpoint.updated_at_ms = pi_ai::now_ms();
            let _ = handoff.write_checkpoint(&checkpoint);
            let user_msg = if reason == StopReason::Aborted {
                "Orquestração cancelada durante as correções.".to_string()
            } else {
                msg.clone()
            };
            emitter.finish(&user_msg, reason, Some(msg));
            return Ok(());
        }
    }

    close_warm_sessions(&mut warm_sessions).await;
    checkpoint.phase = "completed".into();
    checkpoint.updated_at_ms = pi_ai::now_ms();
    let _ = handoff.write_checkpoint(&checkpoint);

    // -------------------------------------------------------------------------
    // Final conversational reply from the orchestrator
    // -------------------------------------------------------------------------
    let artifacts = handoff.list_artifacts();
    let status_line = if approved {
        format!("Aprovado pelo **Planejador / Revisor** após {rounds_run} rodada(s).")
    } else {
        format!("Concluído após {rounds_run} rodada(s) de revisão (verifique eventuais pendências no relatório).")
    };
    let mut final_reply = format!("{status_line}\n\n{}", final_summary.trim());
    final_reply.push_str(&metrics.render_markdown(&roster));
    if !artifacts.is_empty() {
        final_reply.push_str(&format!("\n\n**Documentação `.md` organizada em `{}/`:**\n", handoff.relative_root));
        for file in artifacts {
            final_reply.push_str(&format!("- `{file}`\n"));
        }
    }

    emitter.finish(&final_reply, StopReason::Stop, None);
    Ok(())
}
