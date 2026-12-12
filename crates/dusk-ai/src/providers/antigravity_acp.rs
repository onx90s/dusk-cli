//! Google Antigravity through Google's official Antigravity CLI (`agy`) or the legacy standalone
//! ACP server (`agy_acp_server`). Supports both built-in `agy acp` (default, full `pi-bridge`,
//! `enabledTools: []`, native images) and zero-ACP `agy --input-format stream-json --output-format
//! stream-json` (selected via `PI_ANTIGRAVITY_DRIVER=stream-json`).

mod bridge;
mod ccpa_proxy;
mod cli;
mod cli_runtime;
mod controls;
#[cfg(test)]
mod controls_tests;
mod install;
mod process;
pub(crate) mod prompt;
mod runtime;
#[cfg(test)]
mod tests;
mod usage;

use std::time::Duration;

use serde_json::{Value, json};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

pub(crate) use self::bridge::{BridgeTool, error_result};
use self::controls::{ensure, is_current, slot};
use self::runtime::{Runtime, rpc};
use crate::providers::acp;
use crate::providers::acp::connection::{Connection, Incoming};
use crate::providers::common::short_hash;
use crate::registry::{ApiProvider, StreamOptions};
use crate::simple_options::{clamp_thinking_level, provider_thinking_value};
use crate::stream::{AssistantMessageEventStream, MessageBuilder, error_stream, event_channel};
use crate::types::{ContentBlock, Context, Message, Model, ModelCost, StopReason, ThinkingLevel, Usage};

pub(crate) use self::bridge::{Bridge, ParkedCall};
pub use self::cli::{Driver, driver};
pub(crate) use self::install::{install_agy, install_dir, platform as install_platform};
pub(crate) use self::process::NOT_INSTALLED;
pub(crate) use self::runtime::{OfferedModel, login, offered_models, passthrough};
pub(crate) use self::usage::{is_login_error as is_usage_login_error, usage};

/// Whether pi finds the Antigravity ACP server.
pub(crate) fn installed() -> bool {
    process::locate(&|name| std::env::var(name).ok()).is_some()
}
pub use self::ccpa_proxy::{ai_credits_balance, ai_credits_enabled, set_ai_credits_enabled};
pub use self::controls::{close_session, open_session, open_session_with_home, session_info, set_session_option};
pub use self::runtime::{PassthroughMcpServer, set_passthrough_mcp_servers};

pub const API: &str = "antigravity-acp";
pub(crate) const LABEL: &str = "Antigravity ACP server";
/// A prompt runs as long as the agent works; pi's cancel ends it sooner.
const PROMPT_TIMEOUT: Duration = Duration::from_secs(6 * 3600);
/// Tool calls that arrive this soon after another one join the same pi turn.
const TOOL_BATCH: Duration = Duration::from_millis(25);
/// Stay below `agy_acp_server`'s ~10 KB MCP tool-result spill threshold so bridged tool output
/// arrives inline instead of being replaced by a `.system_generated/steps/*/output.txt` pointer.
pub(super) const MAX_BRIDGE_TEXT_BYTES: usize = 9_000;
const TRUNCATION_FOOTER_RESERVE: usize = 220;
const ABORTED: &str = "Request was aborted";

pub struct AntigravityAcp;

impl ApiProvider for AntigravityAcp {
    fn stream(&self, model: &Model, context: &Context, options: StreamOptions) -> AssistantMessageEventStream {
        if options.api_key.as_deref().is_none_or(str::is_empty) {
            return error_stream(model, StopReason::Error, "Antigravity needs a login. Run /login google-antigravity.");
        }
        let (sender, stream) = event_channel();
        let (model, context) = (model.clone(), context.clone());
        tokio::spawn(async move {
            let mut out = MessageBuilder::new(&model, sender);
            let outcome = if !runtime::has_test_agent()
                && cli::driver() == cli::Driver::StreamJson
                && let Some(binary) = process::locate_binary(&|name| std::env::var(name).ok())
                && binary.kind == process::BinaryKind::AgyCli
            {
                cli_runtime::run(&binary.path, &mut out, &model, &context, &options).await
            } else {
                run(&mut out, &model, &context, &options).await
            };
            match outcome {
                Ok(reason) => out.finish(reason),
                Err(_) if options.cancel.is_cancelled() => out.fail(StopReason::Aborted, ABORTED),
                Err(error) => out.fail(StopReason::Error, error),
            }
        });
        stream
    }
}

/// pi's tools for the bridge, without the ones of MCP servers that Antigravity reaches directly.
fn bridge_tools(context: &Context) -> Vec<BridgeTool> {
    let prefixes: Vec<String> = runtime::passthrough().into_iter().map(|server| server.tool_prefix).collect();
    let tools =
        context.tools.iter().filter(|tool| !prefixes.iter().any(|prefix| tool.name.starts_with(prefix.as_str())));
    tools
        .map(|tool| BridgeTool {
            name: tool.name.clone(),
            description: tool.description.clone(),
            schema: tool.parameters.clone(),
        })
        .collect()
}

/// What a session is built for: its system prompt, bridge tools, and optional isolated account home;
/// a different fingerprint needs a new session.
struct Shape {
    system: Option<String>,
    tools: Vec<BridgeTool>,
    fingerprint: String,
    gemini_home: Option<std::path::PathBuf>,
}

/// The shape of a provider request context, the same for a turn and for a session opened before one.
fn session_shape(context: &Context, gemini_home: Option<&std::path::Path>) -> Shape {
    let tools = bridge_tools(context);
    let system = context.system_prompt.clone();
    let names: Vec<&str> = tools.iter().map(|tool| tool.name.as_str()).collect();
    let home = gemini_home.map(|path| path.to_string_lossy()).unwrap_or_default();
    let fingerprint =
        short_hash(&format!("{}\u{0}{}\u{0}{home}", system.as_deref().unwrap_or_default(), names.join(",")));
    Shape { system, tools, fingerprint, gemini_home: gemini_home.map(std::path::Path::to_path_buf) }
}

fn level(value: &str) -> Option<ThinkingLevel> {
    match value {
        "extra_high" | "extra-high" => Some(ThinkingLevel::Xhigh),
        other => other.parse().ok(),
    }
}

/// `model` with the thinking levels of the server's `thought_level` values; other fields stay.
pub(crate) fn with_levels(mut model: Model, values: &[String]) -> Model {
    let levels: Vec<(ThinkingLevel, &str)> =
        values.iter().filter_map(|value| Some((level(value)?, value.as_str()))).collect();
    model.reasoning = !levels.is_empty();
    model.thinking_level_map = model.reasoning.then(|| {
        ThinkingLevel::ALL
            .into_iter()
            .map(|level| {
                let value = levels.iter().find(|(known, _)| *known == level).map(|(_, value)| value.to_string());
                (level.as_str().to_string(), value)
            })
            .collect()
    });
    model
}

/// `model` with the thinking levels that its open session offers now (none without a thinking selector), or
/// `None` when they are the catalog's or the session reports another model.
pub fn live_model(model: &Model, info: &acp::SessionInfo) -> Option<Model> {
    if model.api != API || info.pi_model != model.id {
        return None;
    }
    let thought = info.selectors.iter().find(|selector| selector.category == "thought_level");
    let values: Vec<String> = thought.into_iter().flat_map(|thought| &thought.choices).map(|c| c.id.clone()).collect();
    let live = with_levels(model.clone(), &values);
    (live != *model).then_some(live)
}

fn effort_for(model: &Model, level: ThinkingLevel) -> Option<String> {
    let level = clamp_thinking_level(model, level);
    (model.reasoning && level != ThinkingLevel::Off).then(|| provider_thinking_value(model, level)).flatten()
}

/// Truncate `text` to fit within `max_bytes` (including a continuation hint) on a UTF-8 and line boundary.
fn truncate_bridge_text(
    tool: &str,
    arguments: &serde_json::Map<String, Value>,
    text: &str,
    max_bytes: usize,
) -> String {
    let keep_budget = max_bytes.saturating_sub(TRUNCATION_FOOTER_RESERVE).min(text.len());
    let mut end = text.floor_char_boundary(keep_budget);
    if let Some(newline) = text[..end].rfind('\n').filter(|&pos| pos > 0) {
        end = newline;
    }
    let kept = &text[..end];
    let kept_lines = kept.lines().count();
    let total_lines = text.lines().count();
    let footer = if tool == "read" {
        let start = arguments.get("offset").and_then(Value::as_u64).unwrap_or(1).max(1);
        let next = start.saturating_add(kept_lines as u64);
        format!(
            "\n\n[Truncated for Antigravity MCP limit: showed {kept_lines} of {total_lines} lines ({} of {} bytes). Continue with pi_read(offset={next}, limit=150).]",
            kept.len(),
            text.len()
        )
    } else {
        format!(
            "\n\n[Truncated for Antigravity MCP limit: showed {kept_lines} of {total_lines} lines ({} of {} bytes). Narrow the query (path/glob/limit/head/tail) to see more.]",
            kept.len(),
            text.len()
        )
    };
    if kept.len() + footer.len() <= max_bytes {
        return format!("{kept}{footer}");
    }
    let trimmed_end = text.floor_char_boundary(max_bytes.saturating_sub(footer.len()).min(end));
    let trimmed = &text[..trimmed_end];
    if trimmed.len() + footer.len() <= max_bytes {
        format!("{trimmed}{footer}")
    } else {
        let end = text.floor_char_boundary(max_bytes.min(text.len()));
        text[..end].to_string()
    }
}

/// The MCP result for a pi tool result, bounded to stay inline under `agy_acp_server`'s MCP cap.
pub(super) fn mcp_result(
    tool: &str,
    arguments: &serde_json::Map<String, Value>,
    content: &[ContentBlock],
    is_error: bool,
) -> Value {
    let total_text: usize = content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text, .. } => Some(text.len()),
            _ => None,
        })
        .sum();
    let mut remaining = MAX_BRIDGE_TEXT_BYTES;
    let mut truncated = false;
    let mut items = Vec::with_capacity(content.len());
    for block in content {
        match block {
            ContentBlock::Text { text, .. } => {
                if total_text <= MAX_BRIDGE_TEXT_BYTES {
                    items.push(json!({"type": "text", "text": text}));
                } else if truncated {
                    continue;
                } else if text.len() <= remaining.saturating_sub(TRUNCATION_FOOTER_RESERVE) {
                    remaining -= text.len();
                    items.push(json!({"type": "text", "text": text}));
                } else {
                    items.push(json!({"type": "text", "text": truncate_bridge_text(tool, arguments, text, remaining)}));
                    remaining = 0;
                    truncated = true;
                }
            }
            ContentBlock::Image { data, mime_type, .. } => {
                items.push(json!({"type": "image", "data": data, "mimeType": mime_type}));
            }
            _ => {}
        }
    }
    json!({"content": items, "isError": is_error})
}

/// Answers each parked call with its tool result from `messages`. A missing result fails every
/// parked call and returns false, and the session is dropped.
fn resolve_parked(runtime: &mut Runtime, messages: &[Message]) -> bool {
    let result = |call: &ParkedCall| {
        messages.iter().rev().find_map(|message| match message {
            Message::ToolResult(result) if result.tool_call_id == call.id => {
                Some(mcp_result(&call.tool, &call.arguments, &result.content, result.is_error))
            }
            _ => None,
        })
    };
    let complete = runtime.parked.iter().all(|call| result(call).is_some());
    for call in runtime.parked.drain(..) {
        let reply = if complete { result(&call) } else { None };
        let _ = call.reply.send(reply.unwrap_or_else(|| error_result("Dusk did not return this tool result")));
    }
    complete
}

async fn run(
    out: &mut MessageBuilder,
    model: &Model,
    context: &Context,
    options: &StreamOptions,
) -> Result<StopReason, String> {
    let pi_session = options.session_id.as_deref().unwrap_or("default");
    let shared = slot(pi_session);
    let mut state = shared.lock().await;
    if !is_current(pi_session, &shared) {
        return Err(controls::closed(pi_session));
    }
    let messages = &context.messages;
    let mut unresolved = false;
    if let Some(runtime) = state.runtime.as_mut().filter(|runtime| !runtime.parked.is_empty()) {
        match resolve_parked(runtime, messages) {
            true => runtime.seen = messages.len(),
            false => unresolved = true,
        }
    }
    if unresolved {
        if let Some(old) = state.runtime.take() {
            old.shutdown().await;
        }
    }
    let gemini_home = options.env.get("GEMINI_HOME").map(std::path::PathBuf::from);
    ensure(&mut state, session_shape(context, gemini_home.as_deref()), Some(messages.len())).await?;
    let runtime = state.runtime.as_mut().expect("ensured above");
    if runtime.prompt.is_none() {
        runtime.select_confirmed(model, options.reasoning.unwrap_or(ThinkingLevel::Off)).await?;
        let system = context.system_prompt.as_deref();
        let blocks = match runtime.seen {
            0 => prompt::fresh(messages, system.filter(|_| !runtime.system_in_meta), &runtime.capabilities),
            seen => prompt::delta(messages, seen, &runtime.capabilities),
        };
        let (sender, receiver) = tokio::sync::oneshot::channel();
        let (connection, params) =
            (runtime.connection.clone(), json!({"sessionId": runtime.session_id, "prompt": blocks}));
        tokio::spawn(async move {
            let _ = sender.send(connection.request("session/prompt", params, PROMPT_TIMEOUT).await);
        });
        runtime.prompt = Some(receiver);
    }
    out.start();
    let result = drive(out, runtime, messages.len(), &model.cost, &options.cancel).await;
    if result.is_err() {
        if let Some(mut runtime) = state.runtime.take() {
            runtime.connection.notify("session/cancel", json!({"sessionId": runtime.session_id}));
            resolve_parked(&mut runtime, &[]);
            runtime.shutdown().await;
        }
    }
    result
}

async fn drive(
    out: &mut MessageBuilder,
    runtime: &mut Runtime,
    total: usize,
    cost: &ModelCost,
    cancel: &CancellationToken,
) -> Result<StopReason, String> {
    let connection = runtime.connection.clone();
    let mut incoming = connection.incoming.lock().await;
    let mut batch_end: Option<Instant> = None;
    let Some(mut prompt) = runtime.prompt.take() else { return Err("Antigravity ACP has no prompt in flight".into()) };
    loop {
        let batch = async {
            match batch_end {
                Some(end) => tokio::time::sleep_until(end).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(ABORTED.into()),
            event = incoming.recv() => match event {
                Some(event) => handle(out, runtime, &connection, event),
                None => return Err(connection.closed_reason().unwrap_or_else(|| "Antigravity ACP server exited".into())),
            },
            Some(call) = runtime.calls.recv() => {
                let handle = out.tool_call_start(call.id.clone(), call.tool.clone());
                out.tool_call_arguments(handle, call.arguments.clone());
                out.end_tool_call(handle);
                runtime.parked.push(call);
                batch_end = Some(Instant::now() + TOOL_BATCH);
            }
            () = batch => {
                runtime.prompt = Some(prompt);
                return Ok(StopReason::ToolUse);
            }
            reply = &mut prompt => {
                let reply = reply.map_err(|_| "Antigravity ACP prompt ended".to_string())?.map_err(rpc)?;
                runtime.seen = total;
                return finish(out, runtime, &reply, cost);
            }
        }
    }
}

fn finish(out: &mut MessageBuilder, runtime: &Runtime, reply: &Value, cost: &ModelCost) -> Result<StopReason, String> {
    let count = |value: &Value| value.as_u64().unwrap_or_default();
    let (usage, quota) = (&reply["usage"], reply.pointer("/_meta/quota/token_count"));
    let input = quota.map_or_else(|| count(&usage["inputTokens"]), |quota| count(&quota["input_tokens"]));
    let output = quota.map_or_else(|| count(&usage["outputTokens"]), |quota| count(&quota["output_tokens"]));
    let cache_read = count(&usage["cachedReadTokens"]);
    let mut totals = Usage {
        input: input.saturating_sub(cache_read),
        output,
        cache_read,
        cache_write: count(&usage["cachedWriteTokens"]),
        reasoning: usage["thoughtTokens"].as_u64(),
        total_tokens: count(&usage["totalTokens"]),
        ..Usage::default()
    };
    if let Some(used) = runtime.context_tokens {
        totals.total_tokens = used;
    }
    totals.apply_cost(cost);
    out.message_mut().usage = totals;
    match reply["stopReason"].as_str() {
        Some("cancelled") => Err(ABORTED.into()),
        Some("max_tokens" | "max_turn_requests") => Ok(StopReason::Length),
        _ => Ok(StopReason::Stop),
    }
}

/// A `session/update` notification or an agent request.
fn handle(out: &mut MessageBuilder, runtime: &mut Runtime, connection: &Connection, event: Incoming) {
    match (event.method.as_str(), event.id) {
        ("session/update", _) => {
            let update = &event.params["update"];
            let text = update.pointer("/content/text").and_then(Value::as_str).unwrap_or_default();
            match update["sessionUpdate"].as_str().unwrap_or_default() {
                "agent_message_chunk" => out.text_delta(text),
                "agent_thought_chunk" => out.thinking_delta(text),
                "tool_call" => {
                    let title = update["title"].as_str().unwrap_or("tool");
                    if !title.contains("pi_") && !title.contains(bridge::BRIDGE_NAME) {
                        out.thinking_delta(&format!("\n[Antigravity tool: {title}]\n"));
                    }
                }
                "config_option_update" => {
                    runtime.update_config(update["configOptions"].as_array().map_or(&[][..], Vec::as_slice))
                }
                "usage_update" => runtime.context_tokens = update["used"].as_u64().filter(|used| *used > 0),
                _ => {}
            }
        }
        ("session/request_permission", Some(id)) => {
            let options = event.params["options"].as_array().cloned().unwrap_or_default();
            let pick = ["allow_once", "allow_always"]
                .iter()
                .find_map(|kind| options.iter().find(|option| option["kind"] == *kind));
            match pick.and_then(|option| option["optionId"].as_str()) {
                Some(option) => connection.respond(id, json!({"outcome": {"outcome": "selected", "optionId": option}})),
                None => connection.respond(id, json!({"outcome": {"outcome": "cancelled"}})),
            }
        }
        (_, Some(id)) => connection.respond_error(id, -32601, "Method not supported by Dusk"),
        _ => {}
    }
}
