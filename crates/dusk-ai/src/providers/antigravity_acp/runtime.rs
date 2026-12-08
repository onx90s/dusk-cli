//! One Antigravity ACP session per pi session: the server process, its connection, the tool bridge,
//! and what the session has seen. Sessions outlive a pi call so parked tool calls can finish.

use std::path::PathBuf;
use std::sync::{Arc, LazyLock, RwLock};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use super::bridge::{BRIDGE_NAME, Bridge, BridgeTool, ParkedCall};
use super::ccpa_proxy::{self, ObservedCcpaModel};
use super::process::{self, NOT_INSTALLED, Server};
use super::prompt::PromptCapabilities;
use crate::auth::oauth::interact;
use crate::auth::{AuthEvent, AuthInteraction, AuthPrompt};
use crate::providers::acp::connection::{Connection, RpcError};

const INITIALIZE_TIMEOUT: Duration = Duration::from_secs(30);
pub(super) const SESSION_TIMEOUT: Duration = Duration::from_secs(120);
/// The server waits 300 seconds for the Google redirect.
const AUTHENTICATE_TIMEOUT: Duration = Duration::from_secs(330);
const SIGN_IN_INSTRUCTIONS: &str = "Open this link to sign in with Google.";
const PASTE_MESSAGE: &str =
    "If the browser cannot open the 127.0.0.1 page after sign-in (a remote machine), paste that page's address here:";
pub(super) const THOUGHT_LEVEL: [&str; 3] = ["thought_level", "thinking_level", "reasoning_effort"];
const ROUTING: &str = "Use the pi_ tools from the pi-bridge MCP server for files, shell commands, and edits. They run in the user's Dusk session. When a user MCP server is attached directly in this session, prefer calling its MCP tools over invoking its CLI via pi_bash.";

/// A user MCP server that Antigravity connects to itself, with the prefix of pi's own copies of its
/// tools (`mcp__<server>__`), which the bridge then leaves out.
#[derive(Clone, Debug, PartialEq)]
pub struct PassthroughMcpServer {
    pub acp: Value,
    pub tool_prefix: String,
    /// When true (`exposure: "direct"`), ask Antigravity to expose the server's tools eagerly
    /// rather than behind lazy schema reads.
    pub eager: bool,
}

static PASSTHROUGH: LazyLock<RwLock<Vec<PassthroughMcpServer>>> = LazyLock::new(RwLock::default);

/// Set the user MCP servers that new Antigravity sessions receive in `session/new`.
pub fn set_passthrough_mcp_servers(servers: Vec<PassthroughMcpServer>) {
    *PASSTHROUGH.write().unwrap_or_else(|poisoned| poisoned.into_inner()) = servers;
}

pub(crate) fn passthrough() -> Vec<PassthroughMcpServer> {
    PASSTHROUGH.read().unwrap_or_else(|poisoned| poisoned.into_inner()).clone()
}

/// Starts the agent for tests in place of the installed server.
pub(crate) type AgentFactory = Arc<dyn Fn() -> Arc<Connection> + Send + Sync>;
static TEST_AGENT: LazyLock<RwLock<Option<AgentFactory>>> = LazyLock::new(RwLock::default);

#[cfg(test)]
pub(crate) fn set_test_agent(factory: Option<AgentFactory>) {
    *TEST_AGENT.write().unwrap_or_else(|poisoned| poisoned.into_inner()) = factory;
}

pub(crate) fn rpc(error: RpcError) -> String {
    format!("Antigravity ACP: {error}")
}

/// Starts the installed server (or the test agent) and runs `initialize`.
pub(crate) async fn connect(
    cwd: &std::path::Path,
    gemini_home: Option<&std::path::Path>,
) -> Result<(Arc<Connection>, Option<Server>, Value), String> {
    let factory = TEST_AGENT.read().unwrap_or_else(|poisoned| poisoned.into_inner()).clone();
    let (connection, server) = match factory {
        Some(factory) => (factory(), None),
        None => {
            let binary = process::locate(&|name| std::env::var(name).ok()).ok_or(NOT_INSTALLED)?;
            let ccpa_proxy = if std::env::var_os("AGY_ACP_CCPA_BASE_URL").is_none() {
                super::ccpa_proxy::CcpaProxy::start(None).await.ok()
            } else {
                None
            };
            let server = process::spawn(&binary, cwd, gemini_home, ccpa_proxy)
                .map_err(|error| format!("Cannot start {}: {error}", binary.display()))?;
            (server.connection.clone(), Some(server))
        }
    };
    let params = json!({"protocolVersion": 1,
        "clientCapabilities": {"fs": {"readTextFile": false, "writeTextFile": false}, "terminal": false},
        "clientInfo": {"name": "dusk-cli", "title": "Dusk CLI", "version": env!("CARGO_PKG_VERSION")}});
    let initialize = connection.request("initialize", params, INITIALIZE_TIMEOUT).await.map_err(rpc)?;
    if initialize["protocolVersion"] != 1 {
        return Err(format!("Antigravity ACP speaks protocol {}; Dusk needs 1", initialize["protocolVersion"]));
    }
    Ok((connection, server, initialize))
}

pub(crate) struct Runtime {
    pub connection: Arc<Connection>,
    server: Option<Server>,
    _bridge: Bridge,
    pub calls: mpsc::UnboundedReceiver<ParkedCall>,
    pub session_id: String,
    pub capabilities: PromptCapabilities,
    /// pi carries the system prompt in `_meta.antigravity.systemPrompt.append`.
    pub system_in_meta: bool,
    pub(super) config: Vec<Value>,
    /// The session's `modes`, with `currentModeId` kept up to date.
    pub(super) modes: Option<Value>,
    legacy_models: Vec<String>,
    /// Active CCPA proxy override for models offered by CCPA's `fetchAvailableModels` (such as
    /// `claude-opus-5-5` / `claude-sonnet-5-5`) that `agy_acp_server` filters out client-side.
    pub(super) ccpa_override: Option<CcpaActiveModel>,
    /// What the session was built for; a change starts a new session.
    pub fingerprint: String,
    /// Messages of the pi transcript the session has seen.
    pub seen: usize,
    pub prompt: Option<oneshot::Receiver<Result<Value, RpcError>>>,
    pub parked: Vec<ParkedCall>,
    pub context_tokens: Option<u64>,
}

pub(super) struct CcpaActiveModel {
    pub id: String,
    pub effort: Option<String>,
    pub levels: Vec<String>,
}

/// Selectors of `configOptions`: a `select` whose category or id is `kind`.
pub(super) fn selector<'a>(config: &'a [Value], kinds: &[&str]) -> Option<&'a Value> {
    config.iter().find(|option| {
        option["type"] == "select"
            && kinds.iter().any(|kind| option["category"].as_str() == Some(kind) || option["id"].as_str() == Some(kind))
    })
}

/// The `(value, name)` of each option of `selector`, with grouped options flattened.
fn named_values(selector: &Value) -> Vec<(String, String)> {
    let options = selector["options"].as_array().into_iter().flatten();
    let items = options.flat_map(|option| match option["options"].as_array() {
        Some(group) => group.iter().collect::<Vec<_>>(),
        None => vec![option],
    });
    items
        .filter_map(|item| {
            let value = item["value"].as_str()?;
            Some((
                value.to_string(),
                item["name"].as_str().filter(|name| !name.is_empty()).unwrap_or(value).to_string(),
            ))
        })
        .collect()
}

pub(super) fn values(selector: &Value) -> Vec<String> {
    named_values(selector).into_iter().map(|(value, _)| value).collect()
}

/// Remove passthrough servers from Dusk's `<mcp_servers>` prompt section so Antigravity does not
/// receive conflicting `codemode`/`tool_search` instructions for servers it connects to directly.
/// Non-passthrough servers (such as OAuth HTTP servers whose login Dusk holds) stay listed.
pub(super) fn strip_passthrough_mcp_section(system: &str, passthrough: &[PassthroughMcpServer]) -> String {
    const OPEN: &str = "<mcp_servers>\n";
    const CLOSE: &str = "\n</mcp_servers>";
    let namespaces: Vec<&str> = passthrough
        .iter()
        .map(|server| server.tool_prefix.trim_end_matches("__"))
        .filter(|ns| !ns.is_empty())
        .collect();
    if namespaces.is_empty() {
        return system.to_string();
    }
    let Some(start) = system.find(OPEN) else {
        return system.to_string();
    };
    let body_start = start + OPEN.len();
    let Some(rel_end) = system[body_start..].find(CLOSE) else {
        return system.to_string();
    };
    let body = &system[body_start..body_start + rel_end];
    let after = &system[body_start + rel_end + CLOSE.len()..];
    let mut lines = body.lines();
    let Some(intro) = lines.next() else {
        return system.to_string();
    };
    let mut kept = Vec::new();
    for line in lines {
        let is_passthrough = line.strip_prefix("- ").is_some_and(|rest| {
            let head = rest.split_whitespace().next().unwrap_or_default();
            namespaces.contains(&head)
        });
        if !is_passthrough {
            kept.push(line);
        }
    }
    if kept.is_empty() {
        let before = system[..start].trim_end_matches('\n');
        let after = after.trim_start_matches('\n');
        return match (before.is_empty(), after.is_empty()) {
            (true, true) => String::new(),
            (true, false) => after.to_string(),
            (false, true) => before.to_string(),
            (false, false) => format!("{before}\n\n{after}"),
        };
    }
    let mut updated = String::with_capacity(system.len());
    updated.push_str(&system[..body_start]);
    updated.push_str(intro);
    for line in kept {
        updated.push('\n');
        updated.push_str(line);
    }
    updated.push_str(CLOSE);
    updated.push_str(after);
    updated
}

impl Runtime {
    pub async fn start(
        cwd: PathBuf,
        system: Option<&str>,
        tools: Vec<BridgeTool>,
        fingerprint: String,
        gemini_home: Option<&std::path::Path>,
    ) -> Result<Self, String> {
        let (connection, server, initialize) = connect(&cwd, gemini_home).await?;
        let capabilities = &initialize["agentCapabilities"];
        let (sender, calls) = mpsc::unbounded_channel();
        let bridge =
            Bridge::start(sender).await.map_err(|error| format!("Cannot start the Dusk tool bridge: {error}"))?;
        bridge.set_tools(tools);
        let passthrough_servers = passthrough();
        let mut servers = vec![json!({"type": "http", "name": BRIDGE_NAME, "url": bridge.url,
            "headers": [{"name": "Authorization", "value": format!("Bearer {}", bridge.token)}]})];
        servers.extend(passthrough_servers.iter().map(|server| server.acp.clone()));
        let mut eager_servers = vec![BRIDGE_NAME.to_string()];
        for server in &passthrough_servers {
            if server.eager
                && let Some(name) = server.acp["name"].as_str().filter(|name| !name.is_empty())
            {
                eager_servers.push(name.to_string());
            }
        }
        let mut params = json!({"cwd": cwd, "mcpServers": servers});
        let system_in_meta = capabilities.pointer("/_meta/antigravity/systemPrompt/append") == Some(&json!(true));
        if system_in_meta {
            let cleaned = system.map(|text| strip_passthrough_mcp_section(text, &passthrough_servers));
            let append = match cleaned.as_deref().filter(|system| !system.trim().is_empty()) {
                Some(system) => format!("{system}\n\n{ROUTING}"),
                None => ROUTING.to_string(),
            };
            params["_meta"] = json!({"antigravity": {"systemPrompt": {"append": append},
                "eagerMcpServers": eager_servers, "enabledTools": []}});
        }
        let session =
            connection.request("session/new", params, SESSION_TIMEOUT).await.map_err(|error| match error.code {
                -32000 => "Antigravity needs a login. Run /login google-antigravity.".to_string(),
                _ => rpc(error),
            })?;
        let session_id = session["sessionId"]
            .as_str()
            .filter(|id| !id.is_empty())
            .ok_or("Antigravity ACP returned no session id")?;
        let legacy = session.pointer("/models/availableModels").and_then(Value::as_array).into_iter().flatten();
        Ok(Self {
            connection,
            server,
            _bridge: bridge,
            calls,
            session_id: session_id.to_string(),
            capabilities: PromptCapabilities {
                embedded_context: capabilities.pointer("/promptCapabilities/embeddedContext") == Some(&json!(true)),
                images: capabilities.pointer("/promptCapabilities/image") == Some(&json!(true)),
            },
            system_in_meta,
            config: session["configOptions"].as_array().cloned().unwrap_or_default(),
            modes: session.get("modes").filter(|modes| modes.is_object()).cloned(),
            legacy_models: legacy.filter_map(|model| model["modelId"].as_str()).map(str::to_string).collect(),
            ccpa_override: None,
            fingerprint,
            seen: 0,
            prompt: None,
            parked: Vec::new(),
            context_tokens: None,
        })
    }

    pub(super) async fn set_option(&mut self, kinds: &[&str], value: &str) -> Result<(), String> {
        let Some(option) = selector(&self.config, kinds) else { return Ok(()) };
        if option["currentValue"].as_str() == Some(value) {
            return Ok(());
        }
        let available = values(option);
        if !available.iter().any(|known| known == value) {
            return Err(format!(
                "Antigravity does not offer {} {value}; it offers: {}",
                kinds[0],
                available.join(", ")
            ));
        }
        let params = json!({"sessionId": self.session_id, "configId": option["id"], "value": value});
        let reply = self.connection.request("session/set_config_option", params, SESSION_TIMEOUT).await.map_err(rpc)?;
        if let Some(config) = reply["configOptions"].as_array() {
            self.config = config.clone();
        }
        Ok(())
    }

    /// Looks up a CCPA-discovered model (e.g. `claude-opus-5-5`, `claude-sonnet-5-5`) when running
    /// against a real `agy_acp_server` behind our loopback `CcpaProxy`.
    pub(super) fn ccpa_model(&self, model: &str) -> Option<ObservedCcpaModel> {
        let server = self.server.as_ref()?;
        let observed = server.observed_models();
        let list = if observed.is_empty() { ccpa_proxy::last_observed_models() } else { observed };
        if let Some(found) = list.into_iter().find(|entry| entry.id == model) {
            return Some(found);
        }
        // Fallback when `agy_acp_server` reused cached metadata without hitting
        // `fetchAvailableModels` yet on this cold start.
        if model.starts_with("claude-") {
            let levels = vec!["low".to_string(), "medium".to_string(), "high".to_string()];
            let variants = levels.iter().map(|lvl| (Some(lvl.clone()), format!("{model}-{lvl}"))).collect();
            return Some(ObservedCcpaModel {
                id: model.to_string(),
                name: model.to_string(),
                levels,
                variants,
                context_window: None,
                max_tokens: None,
            });
        }
        None
    }

    pub(super) fn native_offers_model(&self, model: &str) -> bool {
        if let Some(option) = selector(&self.config, &["model"]) {
            return values(option).iter().any(|known| known == model);
        }
        self.legacy_models.is_empty() || self.legacy_models.iter().any(|known| known == model)
    }

    /// Selects `model` and, when the model offers one, the `effort` thinking level.
    pub async fn select(&mut self, model: &str, effort: Option<&str>) -> Result<(), String> {
        if !self.native_offers_model(model)
            && let Some(ccpa) = self.ccpa_model(model)
        {
            let variant = ccpa.resolve_variant(effort);
            if let Some(server) = &self.server {
                server.set_model_override(Some(variant));
            }
            // Keep the underlying ACP session on a compatible thought level if available.
            if let Some(effort) = effort {
                let _ = self.set_option(&THOUGHT_LEVEL, effort).await;
            }
            self.ccpa_override =
                Some(CcpaActiveModel { id: ccpa.id, effort: effort.map(str::to_string), levels: ccpa.levels });
            return Ok(());
        }
        self.ccpa_override = None;
        if let Some(server) = &self.server {
            server.set_model_override(None);
        }
        if selector(&self.config, &["model"]).is_some() {
            self.set_option(&["model"], model).await?;
            if let Some(effort) = effort {
                self.set_option(&THOUGHT_LEVEL, effort).await?;
            }
            return Ok(());
        }
        let routed = effort.map(|effort| format!("{model}-{effort}")).filter(|id| self.legacy_models.contains(id));
        let model_id = routed.unwrap_or_else(|| model.to_string());
        if !self.legacy_models.is_empty() && !self.legacy_models.contains(&model_id) {
            return Err(format!(
                "Antigravity does not offer model {model_id}; it offers: {}",
                self.legacy_models.join(", ")
            ));
        }
        let params = json!({"sessionId": self.session_id, "modelId": model_id});
        self.connection.request("session/set_model", params, SESSION_TIMEOUT).await.map(|_| ()).map_err(rpc)
    }

    /// Absorbs a `config_option_update`.
    pub fn update_config(&mut self, config: &[Value]) {
        self.config = config.to_vec();
    }

    /// Stops the server and the tool bridge, and waits for the server to exit.
    pub async fn shutdown(mut self) {
        if let Some(server) = self.server.as_mut() {
            server.shutdown().await;
        }
    }
}

/// Whether an `authMethods` entry is the Google account login.
fn google_method(method: &Value) -> bool {
    let text = format!("{} {}", method["id"].as_str().unwrap_or_default(), method["name"].as_str().unwrap_or_default())
        .to_lowercase();
    ["oauth-personal", "google account", "log in with google", "login with google"]
        .iter()
        .any(|needle| text.contains(needle))
}

/// Runs the server's own Google login, which keeps the credential, then checks that a session
/// starts. `GEMINI_API_KEY` in the environment replaces the login.
pub(crate) async fn login(
    interaction: &dyn AuthInteraction,
    cancel: &CancellationToken,
    gemini_home: Option<&std::path::Path>,
) -> Result<(), String> {
    let cwd = std::env::current_dir().map_err(|error| format!("Cannot read the working directory: {error}"))?;
    let (connection, mut server, initialize) = connect(&cwd, gemini_home).await?;
    if std::env::var("GEMINI_API_KEY").map_or(true, |key| key.is_empty()) {
        let methods = initialize["authMethods"].as_array().cloned().unwrap_or_default();
        let method = methods
            .iter()
            .find(|method| google_method(method))
            .ok_or("Antigravity ACP does not offer a Google login")?;
        let request = connection.request("authenticate", json!({"methodId": method["id"]}), AUTHENTICATE_TIMEOUT);
        let sign_in = server.as_mut().map(|server| &mut server.sign_in);
        authenticate(interaction, request, sign_in, cancel).await?;
    }
    let params = json!({"cwd": cwd, "mcpServers": []});
    connection.request("session/new", params, SESSION_TIMEOUT).await.map(|_| ()).map_err(|error| match error.code {
        -32000 => "The Antigravity login did not complete".to_string(),
        _ => rpc(error),
    })
}

/// Waits for `authenticate` and shows the sign-in URL that the server prints. The user can paste the
/// redirect address instead, for a browser on another machine.
async fn authenticate(
    interaction: &dyn AuthInteraction,
    request: impl Future<Output = Result<Value, RpcError>>,
    sign_in: Option<&mut mpsc::UnboundedReceiver<String>>,
    cancel: &CancellationToken,
) -> Result<(), String> {
    let done = |result: Result<Value, RpcError>| result.map(drop).map_err(rpc);
    let mut request = std::pin::pin!(request);
    let url = match sign_in {
        Some(sign_in) => tokio::select! {
            () = cancel.cancelled() => return Err("Login cancelled".into()),
            result = &mut request => return done(result),
            url = sign_in.recv() => url,
        },
        None => None,
    };
    if let Some(url) = url {
        interaction.notify(AuthEvent::AuthUrl { url: url.clone(), instructions: Some(SIGN_IN_INSTRUCTIONS.into()) });
        let prompt = AuthPrompt::ManualCode {
            message: PASTE_MESSAGE.into(),
            placeholder: Some("http://127.0.0.1:<port>/?state=...&code=...".into()),
        };
        let pasted = tokio::select! {
            () = cancel.cancelled() => return Err("Login cancelled".into()),
            result = &mut request => return done(result),
            input = interact::prompt(interaction, prompt, cancel) => input.map_err(|error| error.to_string())?,
        };
        deliver_redirect(&url, &pasted).await?;
    }
    tokio::select! {
        () = cancel.cancelled() => Err("Login cancelled".into()),
        result = request => done(result),
    }
}

/// The server's loopback callback (the `redirect_uri` of `sign_in`) with the query of `pasted`.
pub(super) fn redirect_target(sign_in: &str, pasted: &str) -> Result<reqwest::Url, String> {
    let mut target = reqwest::Url::parse(sign_in)
        .ok()
        .and_then(|url| url.query_pairs().find(|(key, _)| key == "redirect_uri").map(|(_, value)| value.into_owned()))
        .and_then(|redirect| reqwest::Url::parse(&redirect).ok())
        .ok_or("The Google sign-in URL has no redirect address")?;
    let pasted = pasted.trim();
    let query = pasted.split_once('?').map_or(pasted, |(_, query)| query);
    let query = query.split('#').next().unwrap_or_default();
    if !query.split('&').any(|pair| pair.starts_with("code=") || pair.starts_with("error=")) {
        return Err("Paste the full address of the 127.0.0.1 page, with its code parameter".into());
    }
    target.set_query(Some(query));
    Ok(target)
}

/// Sends the pasted redirect to the server's loopback callback on this machine.
async fn deliver_redirect(sign_in: &str, pasted: &str) -> Result<(), String> {
    let target = redirect_target(sign_in, pasted)?;
    let client = reqwest::Client::builder().no_proxy().build().map_err(|error| error.to_string())?;
    client
        .get(target)
        .timeout(Duration::from_secs(30))
        .send()
        .await
        .map_err(|error| format!("Cannot reach the Antigravity login callback: {error}"))?;
    Ok(())
}

/// A model of the server's `model` selector, with the `thought_level` values it offers.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct OfferedModel {
    pub id: String,
    pub name: String,
    pub levels: Vec<String>,
    pub context_window: Option<u64>,
    pub max_tokens: Option<u64>,
}

/// The models of the login: the `model` selector of a new session and, for each model, its
/// `thought_level` values, merged with CCPA-advertised models (such as Claude Opus/Sonnet 5.5)
/// observed through the loopback proxy. A server without config options gives `models.availableModels`.
pub(crate) async fn offered_models(gemini_home: Option<&std::path::Path>) -> Result<Vec<OfferedModel>, String> {
    let cwd = std::env::temp_dir();
    let (connection, server, _) = connect(&cwd, gemini_home).await?;
    let params = json!({"cwd": cwd, "mcpServers": []});
    let session = connection.request("session/new", params, SESSION_TIMEOUT).await.map_err(rpc)?;
    let session_id = session["sessionId"].as_str().ok_or("Antigravity ACP returned no session id")?;
    let mut config = session["configOptions"].as_array().cloned().unwrap_or_default();
    let mut offered = if let Some(models) = selector(&config, &["model"]).cloned() {
        let mut offered = Vec::new();
        for (id, name) in named_values(&models) {
            let current = selector(&config, &["model"]).and_then(|option| option["currentValue"].as_str());
            if current != Some(id.as_str()) {
                let params = json!({"sessionId": session_id, "configId": models["id"], "value": id});
                let reply =
                    connection.request("session/set_config_option", params, SESSION_TIMEOUT).await.map_err(rpc)?;
                if let Some(updated) = reply["configOptions"].as_array() {
                    config = updated.clone();
                }
            }
            let levels = selector(&config, &THOUGHT_LEVEL).map(values).unwrap_or_default();
            offered.push(OfferedModel { id, name, levels, context_window: None, max_tokens: None });
        }
        offered
    } else {
        let legacy = session.pointer("/models/availableModels").and_then(Value::as_array).into_iter().flatten();
        legacy
            .filter_map(|model| {
                let id = model["modelId"].as_str()?.to_string();
                let name = model["name"].as_str().map_or_else(|| id.clone(), str::to_string);
                Some(OfferedModel { id, name, levels: Vec::new(), context_window: None, max_tokens: None })
            })
            .collect()
    };
    // Merge models observed from CCPA's `fetchAvailableModels` (e.g. Claude Opus/Sonnet 5.5) that
    // `agy_acp_server` filters out of its ACP selector.
    let ccpa_models = server.as_ref().map(Server::observed_models).unwrap_or_default();
    for ccpa in ccpa_models {
        if let Some(existing) = offered.iter_mut().find(|item| item.id == ccpa.id) {
            if existing.context_window.is_none() {
                existing.context_window = ccpa.context_window;
            }
            if existing.max_tokens.is_none() {
                existing.max_tokens = ccpa.max_tokens;
            }
        } else {
            offered.push(OfferedModel {
                id: ccpa.id,
                name: ccpa.name,
                levels: ccpa.levels,
                context_window: ccpa.context_window,
                max_tokens: ccpa.max_tokens,
            });
        }
    }
    Ok(offered)
}
