//! Zero-ACP persistent `agy --input-format stream-json --output-format stream-json` chat runtime.
//! Keeps one warm `agy` process per Dusk session, bridges Dusk tools through a per-session
//! `.agents/mcp_config.json` passed via `--add-dir`, and resumes across model/effort changes via
//! `--conversation <id>`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, LazyLock, Mutex};

use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::mpsc;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::bridge::{BRIDGE_NAME, Bridge, BridgeTool, ParkedCall, error_result};
use super::ccpa_proxy;
use super::process::{BinaryKind, apply_account_env};
use super::prompt::{self, PromptCapabilities};
use super::runtime::{
    ROUTING, passthrough, passthrough_with_real_home, prepare_appended_system_prompt,
    prepare_isolated_appended_system_prompt,
};
use super::{ABORTED, TOOL_BATCH, effort_for, mcp_result, session_shape};
use crate::auth::oauth::random_uuid;
use crate::providers::acp::{Choice, Selector, SessionInfo};
use crate::registry::StreamOptions;
use crate::stream::MessageBuilder;
use crate::types::{Context, Message, Model, ModelCost, StopReason, ThinkingLevel, Usage};

const LOOPBACK: &str = "localhost,127.0.0.1,::1";
const PROVIDER: &str = "google-antigravity";

#[derive(Default)]
struct CliSlot {
    runtime: Option<CliRuntime>,
    conversation_id: Option<String>,
    seen: usize,
}

type SharedCli = Arc<tokio::sync::Mutex<CliSlot>>;
static CLI_SLOTS: LazyLock<Mutex<HashMap<String, SharedCli>>> = LazyLock::new(Mutex::default);

fn cli_slot(pi_session: &str) -> SharedCli {
    let mut slots = CLI_SLOTS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    slots.entry(pi_session.to_string()).or_default().clone()
}

fn is_current_cli(pi_session: &str, shared: &SharedCli) -> bool {
    let slots = CLI_SLOTS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    slots.get(pi_session).is_some_and(|current| Arc::ptr_eq(current, shared))
}

/// Closes any open `stream-json` CLI session for `pi_session`.
pub(crate) async fn close_session(pi_session: &str) {
    let removed = CLI_SLOTS.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).remove(pi_session);
    let Some(shared) = removed else { return };
    let mut state = shared.lock().await;
    state.conversation_id = None;
    state.seen = 0;
    if let Some(mut runtime) = state.runtime.take() {
        resolve_parked(&mut runtime, &[]);
        runtime.shutdown().await;
    }
}

/// Lightweight session metadata when running in `stream-json` (zero-ACP) mode.
pub(crate) fn session_info_for(pi_session: &str, model: &Model, level: ThinkingLevel) -> SessionInfo {
    let mut selectors = Vec::new();
    if let Some(map) = &model.thinking_level_map {
        let choices: Vec<Choice> = ThinkingLevel::ALL
            .into_iter()
            .filter_map(|lvl| {
                let value = map.get(lvl.as_str())?.as_deref()?;
                Some(Choice { id: value.to_string(), name: value.to_string(), description: None })
            })
            .collect();
        if !choices.is_empty() {
            let current = effort_for(model, level);
            selectors.push(Selector {
                id: "thought_level".into(),
                name: "Thought Level".into(),
                category: "thought_level".into(),
                current,
                choices,
                ..Selector::default()
            });
        }
    }
    let conversation_id = CLI_SLOTS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(pi_session)
        .and_then(|shared| shared.try_lock().ok().and_then(|slot| slot.conversation_id.clone()))
        .unwrap_or_default();
    SessionInfo {
        provider: PROVIDER.into(),
        pi_session: pi_session.into(),
        acp_session: conversation_id,
        selectors,
        pi_model: model.id.clone(),
        images: false,
        ..SessionInfo::default()
    }
}

/// Ephemeral workspace dir holding `.agents/mcp_config.json` for `--add-dir`, removed on drop.
struct TempMcpDir(PathBuf);

impl TempMcpDir {
    fn create(bridge: &Bridge, isolated_home: bool) -> std::io::Result<Self> {
        let root = std::env::temp_dir().join(format!("dusk-agy-mcp-{}", random_uuid()));
        let agents_dir = root.join(".agents");
        std::fs::create_dir_all(&agents_dir)?;
        let mut servers = Map::new();
        servers.insert(
            BRIDGE_NAME.to_string(),
            json!({
                "serverUrl": bridge.url,
                "headers": {
                    "Authorization": format!("Bearer {}", bridge.token),
                },
            }),
        );
        for extra in passthrough() {
            let acp = if isolated_home { passthrough_with_real_home(extra.acp) } else { extra.acp };
            if let Some((name, entry)) = passthrough_to_mcp_config(&acp) {
                servers.insert(name, entry);
            }
        }
        let body = serde_json::to_vec_pretty(&json!({"mcpServers": servers}))
            .map_err(|error| std::io::Error::other(error.to_string()))?;
        std::fs::write(agents_dir.join("mcp_config.json"), body)?;
        Ok(Self(root))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempMcpDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn passthrough_to_mcp_config(acp_server: &Value) -> Option<(String, Value)> {
    let name = acp_server["name"].as_str().filter(|name| !name.is_empty())?.to_string();
    match acp_server["type"].as_str() {
        Some("http") => {
            let url = acp_server["url"].as_str()?;
            let mut obj = Map::new();
            obj.insert("serverUrl".into(), Value::String(url.to_string()));
            if let Some(headers) = acp_server["headers"].as_array() {
                let mut map = Map::new();
                for h in headers {
                    if let (Some(k), Some(v)) = (h["name"].as_str(), h["value"].as_str()) {
                        map.insert(k.to_string(), Value::String(v.to_string()));
                    }
                }
                if !map.is_empty() {
                    obj.insert("headers".into(), Value::Object(map));
                }
            }
            Some((name, Value::Object(obj)))
        }
        _ => {
            let command = acp_server["command"].as_str()?;
            let mut obj = Map::new();
            obj.insert("command".into(), Value::String(command.to_string()));
            if let Some(args) = acp_server["args"].as_array() {
                obj.insert("args".into(), Value::Array(args.clone()));
            }
            if let Some(env_list) = acp_server["env"].as_array() {
                let mut map = Map::new();
                for entry in env_list {
                    if let (Some(k), Some(v)) = (entry["name"].as_str(), entry["value"].as_str()) {
                        map.insert(k.to_string(), Value::String(v.to_string()));
                    }
                }
                if !map.is_empty() {
                    obj.insert("env".into(), Value::Object(map));
                }
            }
            Some((name, Value::Object(obj)))
        }
    }
}

#[derive(Clone, Debug, Default)]
struct CumulativeUsage {
    input: u64,
    output: u64,
    thinking: u64,
    cache_read: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ProcessConfig {
    model: String,
    effort: Option<String>,
    use_g1_credits: bool,
    fingerprint: String,
    gemini_home: Option<PathBuf>,
}

struct CliRuntime {
    child: Child,
    stdin: ChildStdin,
    stdout: Lines<BufReader<ChildStdout>>,
    stderr_lines: Arc<Mutex<Vec<String>>>,
    _bridge: Bridge,
    _mcp_dir: TempMcpDir,
    calls: mpsc::UnboundedReceiver<ParkedCall>,
    parked: Vec<ParkedCall>,
    config: ProcessConfig,
    conversation_id: Option<String>,
    seen: usize,
    in_flight: bool,
    cumulative_usage: CumulativeUsage,
    latest_step_context: Option<u64>,
}

impl Drop for CliRuntime {
    fn drop(&mut self) {
        crate::providers::acp::process::kill_group(&self.child);
    }
}

impl CliRuntime {
    async fn start(
        binary: &Path,
        cwd: &Path,
        tools: Vec<BridgeTool>,
        config: ProcessConfig,
        gemini_home: Option<&Path>,
        resume_conversation: Option<&str>,
        initial_seen: usize,
    ) -> Result<Self, String> {
        let (sender, calls) = mpsc::unbounded_channel();
        let bridge =
            Bridge::start(sender).await.map_err(|error| format!("Cannot start the Dusk tool bridge: {error}"))?;
        bridge.set_tools(tools);
        let mcp_dir = TempMcpDir::create(&bridge, gemini_home.is_some())
            .map_err(|error| format!("Cannot create Antigravity MCP config dir: {error}"))?;

        let no_proxy = |name: &str| match std::env::var(name) {
            Ok(existing) if !existing.is_empty() => format!("{existing},{LOOPBACK}"),
            _ => LOOPBACK.to_string(),
        };
        let mut command = Command::new(binary);
        command
            .args(["--input-format", "stream-json", "--output-format", "stream-json"])
            .args(["--model", &config.model])
            .arg("--dangerously-skip-permissions")
            .arg("--disable-slash-commands")
            .arg("--add-dir")
            .arg(mcp_dir.path())
            .current_dir(cwd)
            .env("NO_PROXY", no_proxy("NO_PROXY"))
            .env("no_proxy", no_proxy("no_proxy"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        apply_account_env(&mut command, BinaryKind::AgyCli, gemini_home);
        if let Some(effort) = &config.effort {
            let cli_effort = match effort.as_str() {
                "extra_high" | "extra-high" => "xhigh",
                other => other,
            };
            command.args(["--effort", cli_effort]);
        }
        if let Some(conv_id) = resume_conversation.filter(|id| !id.is_empty()) {
            command.args(["--conversation", conv_id]);
        }
        let settings = json!({ "useG1Credits": config.use_g1_credits }).to_string();
        command.args(["--settings", &settings]);
        #[cfg(unix)]
        command.process_group(0);

        let mut child = command.spawn().map_err(|error| format!("Cannot start {}: {error}", binary.display()))?;
        let stdin = child.stdin.take().ok_or("Antigravity CLI has no stdin")?;
        let stdout = child.stdout.take().ok_or("Antigravity CLI has no stdout")?;
        let stderr = child.stderr.take().ok_or("Antigravity CLI has no stderr")?;
        let stderr_lines = Arc::new(Mutex::new(Vec::new()));
        let sink = stderr_lines.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if !line.trim().is_empty() {
                    let mut guard = sink.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                    if guard.len() >= 32 {
                        guard.remove(0);
                    }
                    guard.push(line);
                }
            }
        });
        Ok(Self {
            child,
            stdin,
            stdout: BufReader::new(stdout).lines(),
            stderr_lines,
            _bridge: bridge,
            _mcp_dir: mcp_dir,
            calls,
            parked: Vec::new(),
            config,
            conversation_id: resume_conversation.map(str::to_string),
            seen: initial_seen,
            in_flight: false,
            cumulative_usage: CumulativeUsage::default(),
            latest_step_context: None,
        })
    }

    async fn shutdown(mut self) {
        crate::providers::acp::process::kill_group(&self.child);
        let _ = self.child.kill().await;
    }

    fn stderr_summary(&self) -> String {
        self.stderr_lines.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).join(" | ")
    }
}

fn resolve_parked(runtime: &mut CliRuntime, messages: &[Message]) -> bool {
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

fn flatten_prompt_blocks(blocks: Vec<Value>) -> String {
    blocks
        .into_iter()
        .filter_map(|block| {
            block["text"]
                .as_str()
                .map(str::to_string)
                .or_else(|| block.pointer("/resource/text").and_then(Value::as_str).map(str::to_string))
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// Runs one Dusk turn over `agy --input-format stream-json --output-format stream-json` (zero ACP).
pub(crate) async fn run(
    binary: &Path,
    out: &mut MessageBuilder,
    model: &Model,
    context: &Context,
    options: &StreamOptions,
) -> Result<StopReason, String> {
    let pi_session = options.session_id.as_deref().unwrap_or("default");
    let shared = cli_slot(pi_session);
    let mut state = shared.lock().await;
    if !is_current_cli(pi_session, &shared) {
        return Err(format!("The Antigravity session of {pi_session} was closed"));
    }

    let messages = &context.messages;
    let mut unresolved = false;
    if let Some(runtime) = state.runtime.as_mut().filter(|rt| !rt.parked.is_empty()) {
        match resolve_parked(runtime, messages) {
            true => runtime.seen = messages.len(),
            false => unresolved = true,
        }
    }
    if unresolved {
        if let Some(old) = state.runtime.take() {
            if let Some(id) = old.conversation_id.clone() {
                state.conversation_id = Some(id);
                state.seen = old.seen;
            }
            old.shutdown().await;
        }
    }

    let gemini_home = options.env.get("GEMINI_HOME").map(PathBuf::from);
    let shape = session_shape(context, gemini_home.as_deref());
    let effort = effort_for(model, options.reasoning.unwrap_or(ThinkingLevel::Off));
    let desired = ProcessConfig {
        model: model.id.clone(),
        effort,
        use_g1_credits: ccpa_proxy::ai_credits_enabled(),
        fingerprint: shape.fingerprint.clone(),
        gemini_home: gemini_home.clone(),
    };

    let needs_respawn =
        state.runtime.as_ref().is_some_and(|rt| !rt.in_flight && (rt.config != desired || rt.seen > messages.len()));
    if needs_respawn {
        if let Some(old) = state.runtime.take() {
            let reset_conversation = old.seen > messages.len() || old.config.gemini_home != desired.gemini_home;
            if reset_conversation {
                state.conversation_id = None;
                state.seen = 0;
            } else if let Some(id) = old.conversation_id.clone() {
                state.conversation_id = Some(id);
                state.seen = old.seen;
            }
            old.shutdown().await;
        }
    }

    if state.runtime.is_none() {
        let cwd = std::env::current_dir().map_err(|error| format!("Cannot read the working directory: {error}"))?;
        let resume = state.conversation_id.as_deref();
        let initial_seen = if resume.is_some() { state.seen.min(messages.len()) } else { 0 };
        let runtime =
            CliRuntime::start(binary, &cwd, shape.tools, desired, gemini_home.as_deref(), resume, initial_seen).await?;
        state.runtime = Some(runtime);
    }

    let runtime = state.runtime.as_mut().expect("ensured above");
    if !runtime.in_flight {
        let caps = PromptCapabilities { embedded_context: false, images: false };
        let prompt_text = match runtime.seen {
            0 => {
                let passthrough_servers = passthrough();
                let cleaned = shape.system.as_deref().map(|s| {
                    if gemini_home.is_some() {
                        prepare_isolated_appended_system_prompt(s, &passthrough_servers)
                    } else {
                        prepare_appended_system_prompt(s, &passthrough_servers)
                    }
                });
                let full_system = match cleaned.as_deref().filter(|s| !s.trim().is_empty()) {
                    Some(sys) => format!("{sys}\n\n{ROUTING}"),
                    None => ROUTING.to_string(),
                };
                flatten_prompt_blocks(prompt::fresh(messages, Some(&full_system), &caps))
            }
            seen => flatten_prompt_blocks(prompt::delta(messages, seen, &caps)),
        };
        let payload = json!({
            "event": "user",
            "message": { "content": prompt_text }
        });
        let line = format!("{payload}\n");
        if let Err(error) = runtime.stdin.write_all(line.as_bytes()).await {
            let old = state.runtime.take().expect("present");
            old.shutdown().await;
            return Err(format!("Cannot send prompt to Antigravity CLI: {error}"));
        }
        let _ = runtime.stdin.flush().await;
        runtime.in_flight = true;
        runtime.latest_step_context = None;
    }

    out.start();
    let result = drive(out, runtime, messages.len(), &model.cost, &options.cancel).await;
    let updated_conv = runtime.conversation_id.clone();
    let updated_seen = runtime.seen;
    if let Some(id) = updated_conv {
        state.conversation_id = Some(id);
        state.seen = updated_seen;
    }
    if result.is_err() {
        if let Some(mut old) = state.runtime.take() {
            if let Some(id) = old.conversation_id.clone() {
                state.conversation_id = Some(id);
                state.seen = old.seen;
            }
            resolve_parked(&mut old, &[]);
            old.shutdown().await;
        }
    }
    result
}

async fn drive(
    out: &mut MessageBuilder,
    runtime: &mut CliRuntime,
    total: usize,
    cost: &ModelCost,
    cancel: &CancellationToken,
) -> Result<StopReason, String> {
    let mut batch_end: Option<Instant> = None;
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
            Some(call) = runtime.calls.recv() => {
                let handle = out.tool_call_start(call.id.clone(), call.tool.clone());
                out.tool_call_arguments(handle, call.arguments.clone());
                out.end_tool_call(handle);
                runtime.parked.push(call);
                batch_end = Some(Instant::now() + TOOL_BATCH);
            }
            () = batch => {
                return Ok(StopReason::ToolUse);
            }
            line = runtime.stdout.next_line() => {
                match line {
                    Ok(Some(line)) => {
                        let trimmed = line.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        let Ok(event) = serde_json::from_str::<Value>(trimmed) else {
                            continue;
                        };
                        if let Some(stop) = handle_event(out, runtime, &event, total, cost)? {
                            return Ok(stop);
                        }
                    }
                    Ok(None) => {
                        let detail = runtime.stderr_summary();
                        return Err(if detail.is_empty() {
                            "Antigravity CLI exited unexpectedly".into()
                        } else {
                            format!("Antigravity CLI exited unexpectedly: {detail}")
                        });
                    }
                    Err(error) => return Err(format!("Antigravity CLI stream error: {error}")),
                }
            }
        }
    }
}

fn handle_event(
    out: &mut MessageBuilder,
    runtime: &mut CliRuntime,
    event: &Value,
    total: usize,
    cost: &ModelCost,
) -> Result<Option<StopReason>, String> {
    if let Some(id) = event["conversation_id"].as_str().filter(|id| !id.is_empty()) {
        runtime.conversation_id = Some(id.to_string());
    }
    match event["event"].as_str().unwrap_or_default() {
        "init" => Ok(None),
        "step_update" => {
            let step = &event["step_update"];
            if let Some(id) = step["conversation_id"].as_str().filter(|id| !id.is_empty()) {
                runtime.conversation_id = Some(id.to_string());
            }
            let step_type = step["step_type"].as_str().unwrap_or_default();
            let state = step["state"].as_str().unwrap_or_default();
            match step_type {
                "agent_response" => {
                    if let Some(delta) = step["text_delta"].as_str()
                        && !delta.is_empty()
                    {
                        out.text_delta(delta);
                    }
                    if let Some(total_tokens) = step.pointer("/usage/total_tokens").and_then(Value::as_u64)
                        && total_tokens > 0
                    {
                        runtime.latest_step_context = Some(total_tokens);
                    }
                }
                "tool" if state == "DONE" => {
                    let tool_name = step["tool_name"]
                        .as_str()
                        .or_else(|| step.pointer("/tool_info/name").and_then(Value::as_str))
                        .unwrap_or("tool");
                    if !tool_name.contains("pi_") && !tool_name.contains(BRIDGE_NAME) {
                        out.thinking_delta(&format!("\n[Antigravity tool: {tool_name}]\n"));
                    }
                }
                _ => {}
            }
            Ok(None)
        }
        "result" => {
            let result = &event["result"];
            if let Some(id) = result["conversation_id"].as_str().filter(|id| !id.is_empty()) {
                runtime.conversation_id = Some(id.to_string());
            }
            runtime.in_flight = false;
            runtime.seen = total;

            let count = |key: &str| result["usage"][key].as_u64().unwrap_or_default();
            let cum_input = count("input_tokens");
            let cum_output = count("output_tokens");
            let cum_thinking = count("thinking_tokens");
            let cum_cache = count("cache_read_tokens");

            let turn_input = cum_input.saturating_sub(runtime.cumulative_usage.input);
            let turn_output = cum_output.saturating_sub(runtime.cumulative_usage.output);
            let turn_thinking = cum_thinking.saturating_sub(runtime.cumulative_usage.thinking);
            let turn_cache = cum_cache.saturating_sub(runtime.cumulative_usage.cache_read);

            runtime.cumulative_usage =
                CumulativeUsage { input: cum_input, output: cum_output, thinking: cum_thinking, cache_read: cum_cache };

            let mut totals = Usage {
                input: turn_input.saturating_sub(turn_cache),
                output: turn_output,
                cache_read: turn_cache,
                cache_write: 0,
                reasoning: (turn_thinking > 0).then_some(turn_thinking),
                total_tokens: runtime.latest_step_context.unwrap_or(turn_input + turn_output),
                ..Usage::default()
            };
            totals.apply_cost(cost);
            out.message_mut().usage = totals;

            let status = result["status"].as_str().unwrap_or("SUCCESS");
            let finished = result["finished_reason"].as_str().unwrap_or_default();
            if finished == "interrupted" {
                return Err(ABORTED.into());
            }
            if status != "SUCCESS" {
                let err = result["error"].as_str().unwrap_or("Antigravity CLI turn failed");
                return Err(err.to_string());
            }
            Ok(Some(if finished == "print_timeout" { StopReason::Length } else { StopReason::Stop }))
        }
        "error" => {
            runtime.in_flight = false;
            let msg = event["error"].as_str().unwrap_or("Antigravity CLI error");
            Err(msg.to_string())
        }
        _ => Ok(None),
    }
}

/// Ensures `cli_runtime` tests never wait longer than needed.
#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;
    use crate::providers::mock_server::test_model;
    use crate::stream::event_channel;
    use crate::types::{Tool, ToolResultMessage};

    fn fake_agy_script(dir: &Path) -> PathBuf {
        let script = dir.join("fake-agy.py");
        let code = r#"#!/usr/bin/env python3
import json, os, sys, urllib.request

args = sys.argv[1:]
add_dir = None
conv_id = "conv-initial"
model = ""
for i, a in enumerate(args):
    if a == "--add-dir" and i + 1 < len(args):
        add_dir = args[i + 1]
    elif a == "--conversation" and i + 1 < len(args):
        conv_id = args[i + 1]
    elif a == "--model" and i + 1 < len(args):
        model = args[i + 1]

sys.stdout.write(json.dumps({"event": "init", "conversation_id": conv_id, "init": {"cwd": os.getcwd(), "tools": []}}) + "\n")
sys.stdout.flush()

cum_in = 0
cum_out = 0
turns = 0
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    text = msg.get("message", {}).get("content", "")
    turns += 1
    if "call tool" in text and add_dir:
        cfg = json.load(open(os.path.join(add_dir, ".agents", "mcp_config.json")))
        bridge = cfg["mcpServers"]["pi-bridge"]
        req_body = json.dumps({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "pi_read", "arguments": {"path": "x"}}}).encode()
        req = urllib.request.Request(bridge["serverUrl"], data=req_body, headers={"Content-Type": "application/json", **bridge["headers"]})
        with urllib.request.urlopen(req) as resp:
            body = resp.read().decode()
        data_line = next(l[6:] for l in body.splitlines() if l.startswith("data: "))
        tool_text = json.loads(data_line)["result"]["content"][0]["text"]
        reply = f"tool:{tool_text}"
    else:
        reply = f"echo({model},{conv_id}):{turns}"
    cum_in += 100
    cum_out += 20
    sys.stdout.write(json.dumps({"event": "step_update", "step_update": {"conversation_id": conv_id, "step_index": turns, "state": "ACTIVE", "step_type": "agent_response", "text_delta": reply}}) + "\n")
    sys.stdout.write(json.dumps({"event": "result", "result": {"conversation_id": conv_id, "status": "SUCCESS", "response": reply, "num_turns": turns, "usage": {"input_tokens": cum_in, "output_tokens": cum_out, "thinking_tokens": 0, "cache_read_tokens": 10, "total_tokens": cum_in + cum_out}}}) + "\n")
    sys.stdout.flush()
"#;
        std::fs::write(&script, code).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        script
    }

    #[tokio::test]
    async fn stream_json_multi_turn_tool_bridge_and_model_switch_resume() {
        let dir = tempfile::tempdir().unwrap();
        let binary = fake_agy_script(dir.path());
        let mut model_a = test_model(super::super::API, PROVIDER, "acp://antigravity");
        model_a.id = "gemini-4-neon".into();
        let mut model_b = model_a.clone();
        model_b.id = "claude-opus-5-5".into();

        let session_id = format!("cli-test-{}", random_uuid());
        let opts = StreamOptions {
            api_key: Some("antigravity-acp".into()),
            session_id: Some(session_id.clone()),
            ..StreamOptions::default()
        };

        // Turn 1: basic streaming + usage
        let ctx1 = Context {
            system_prompt: Some("Be brief".into()),
            messages: vec![Message::user("hello")],
            tools: vec![Tool {
                name: "read".into(),
                description: "Read".into(),
                parameters: json!({"type": "object"}),
                constrained_sampling: None,
            }],
        };
        let (tx, _rx) = event_channel();
        let mut out = MessageBuilder::new(&model_a, tx);
        let stop = run(&binary, &mut out, &model_a, &ctx1, &opts).await.unwrap();
        assert_eq!(stop, StopReason::Stop);
        assert_eq!(out.message().text(), "echo(gemini-4-neon,conv-initial):1");
        assert_eq!(out.message().usage.input, 90);
        assert_eq!(out.message().usage.cache_read, 10);
        assert_eq!(out.message().usage.output, 20);

        // Turn 2: pi-bridge MCP tool parking & resume
        let mut ctx2 = ctx1.clone();
        ctx2.messages.push(Message::Assistant(out.message().clone()));
        ctx2.messages.push(Message::user("call tool"));
        let (tx2, _rx2) = event_channel();
        let mut out2 = MessageBuilder::new(&model_a, tx2);
        let stop2 = run(&binary, &mut out2, &model_a, &ctx2, &opts).await.unwrap();
        assert_eq!(stop2, StopReason::ToolUse);
        let call = out2.message().tool_calls().next().expect("expected one tool call");
        assert_eq!(call.name, "read");

        let mut ctx2b = ctx2.clone();
        ctx2b.messages.push(Message::Assistant(out2.message().clone()));
        ctx2b.messages.push(Message::ToolResult(ToolResultMessage {
            tool_call_id: call.id.clone(),
            tool_name: "read".into(),
            content: vec![crate::types::ContentBlock::text("file-data")],
            ..ToolResultMessage::default()
        }));
        let (tx2b, _rx2b) = event_channel();
        let mut out2b = MessageBuilder::new(&model_a, tx2b);
        let stop2b = run(&binary, &mut out2b, &model_a, &ctx2b, &opts).await.unwrap();
        assert_eq!(stop2b, StopReason::Stop);
        assert_eq!(out2b.message().text(), "tool:file-data");
        // Cumulative 200 - previous 100 = 100 input delta; cache_read 10 - 10 = 0
        assert_eq!(out2b.message().usage.input, 100);
        assert_eq!(out2b.message().usage.output, 20);

        // Turn 3: switching model respawns with `--conversation conv-initial`
        let mut ctx3 = ctx2b.clone();
        ctx3.messages.push(Message::Assistant(out2b.message().clone()));
        ctx3.messages.push(Message::user("after switch"));
        let (tx3, _rx3) = event_channel();
        let mut out3 = MessageBuilder::new(&model_b, tx3);
        let stop3 = run(&binary, &mut out3, &model_b, &ctx3, &opts).await.unwrap();
        assert_eq!(stop3, StopReason::Stop);
        assert_eq!(out3.message().text(), "echo(claude-opus-5-5,conv-initial):1");

        close_session(&session_id).await;
    }
}
