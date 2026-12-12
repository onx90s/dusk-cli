//! Loopback CCPA proxy for `agy_acp_server` that toggles Google One AI credits
//! (`enabledCreditTypes: ["GOOGLE_ONE_AI"]`) live without restarting the ACP server.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use futures::StreamExt;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::RwLock as AsyncRwLock;
use tokio::task::JoinHandle;

const PROD_ENDPOINT: &str = "https://cloudcode-pa.googleapis.com";
pub(crate) const DAILY_ENDPOINT: &str = "https://daily-cloudcode-pa.googleapis.com";
const GOOGLE_ONE_AI_CREDIT: &str = "GOOGLE_ONE_AI";
const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_BODY_BYTES: usize = 64 * 1024 * 1024;
const LOAD_CODE_ASSIST_TIMEOUT: Duration = Duration::from_secs(10);

static AI_CREDITS_ENABLED: AtomicBool = AtomicBool::new(false);
static AI_CREDITS_BALANCE: RwLock<Option<i64>> = RwLock::new(None);
static LAST_OBSERVED_MODELS: RwLock<Vec<ObservedCcpaModel>> = RwLock::new(Vec::new());

/// A model discovered from CCPA's `/v1internal:fetchAvailableModels` response, with its concrete
/// effort variants (e.g. `claude-opus-5-5-low`, `-medium`, `-high`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ObservedCcpaModel {
    pub id: String,
    pub name: String,
    pub levels: Vec<String>,
    /// Pairs of `(normalized_effort, concrete_ccpa_model_id)`.
    pub variants: Vec<(Option<String>, String)>,
    pub context_window: Option<u64>,
    pub max_tokens: Option<u64>,
}

impl ObservedCcpaModel {
    /// Concrete CCPA model id for `effort` (e.g. `"high"` -> `"claude-opus-5-5-high"`).
    pub(crate) fn resolve_variant(&self, effort: Option<&str>) -> String {
        if let Some(effort) = effort {
            if let Some((_, id)) = self.variants.iter().find(|(lvl, _)| lvl.as_deref() == Some(effort)) {
                return id.clone();
            }
        }
        for preferred in ["medium", "low", "high"] {
            if let Some((_, id)) = self.variants.iter().find(|(lvl, _)| lvl.as_deref() == Some(preferred)) {
                return id.clone();
            }
        }
        self.variants.first().map(|(_, id)| id.clone()).unwrap_or_else(|| self.id.clone())
    }
}

/// Last observed CCPA models across proxy instances, used as a fallback if a session reuses cached
/// server metadata without re-fetching `/v1internal:fetchAvailableModels`.
pub(crate) fn last_observed_models() -> Vec<ObservedCcpaModel> {
    LAST_OBSERVED_MODELS.read().unwrap_or_else(|poisoned| poisoned.into_inner()).clone()
}

fn record_global_observed_models(models: &[ObservedCcpaModel]) {
    if !models.is_empty() {
        *LAST_OBSERVED_MODELS.write().unwrap_or_else(|poisoned| poisoned.into_inner()) = models.to_vec();
    }
}

/// Enable or disable Google One AI credits (`GOOGLE_ONE_AI`) on Antigravity CCPA requests.
pub fn set_ai_credits_enabled(enabled: bool) {
    AI_CREDITS_ENABLED.store(enabled, Ordering::Relaxed);
}

/// Whether Google One AI credits are currently enabled for Antigravity CCPA requests.
pub fn ai_credits_enabled() -> bool {
    AI_CREDITS_ENABLED.load(Ordering::Relaxed)
}

/// Last observed `GOOGLE_ONE_AI` credit balance from `loadCodeAssist`, if known.
pub fn ai_credits_balance() -> Option<i64> {
    *AI_CREDITS_BALANCE.read().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn set_ai_credits_balance(balance: Option<i64>) {
    if let Some(amount) = balance {
        *AI_CREDITS_BALANCE.write().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(amount);
    }
}

/// A loopback HTTP/1.1 proxy passed to `agy_acp_server` through `AGY_ACP_CCPA_BASE_URL`.
pub(crate) struct CcpaProxy {
    pub url: String,
    state: Arc<ProxyState>,
    task: JoinHandle<()>,
}

impl Drop for CcpaProxy {
    fn drop(&mut self) {
        self.task.abort();
    }
}

struct ProxyState {
    client: reqwest::Client,
    upstream: AsyncRwLock<Option<String>>,
    bootstrap_endpoint: String,
    credits_balance: RwLock<Option<i64>>,
    tier_name: RwLock<Option<String>>,
    observed_models: RwLock<Vec<ObservedCcpaModel>>,
    model_override: RwLock<Option<String>>,
}

impl CcpaProxy {
    pub(crate) async fn start(upstream_override: Option<String>) -> std::io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}", listener.local_addr()?);
        let client = reqwest::Client::builder()
            .pool_idle_timeout(Duration::from_secs(90))
            .build()
            .map_err(std::io::Error::other)?;
        let state = Arc::new(ProxyState {
            client,
            upstream: AsyncRwLock::new(upstream_override.map(|u| u.trim_end_matches('/').to_string())),
            bootstrap_endpoint: PROD_ENDPOINT.to_string(),
            credits_balance: RwLock::new(None),
            tier_name: RwLock::new(None),
            observed_models: RwLock::new(Vec::new()),
            model_override: RwLock::new(None),
        });
        let loop_state = state.clone();
        let task = tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                tokio::spawn(handle_connection(socket, loop_state.clone()));
            }
        });
        Ok(Self { url, state, task })
    }

    /// Credit balance observed on this proxy's `loadCodeAssist` responses, if any.
    pub(crate) fn observed_credits(&self) -> Option<i64> {
        *self.state.credits_balance.read().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Subscription tier name observed on this proxy's `loadCodeAssist` responses, if any.
    pub(crate) fn observed_tier(&self) -> Option<String> {
        self.state.tier_name.read().unwrap_or_else(|poisoned| poisoned.into_inner()).clone()
    }

    /// Models observed on this proxy's `fetchAvailableModels` responses.
    pub(crate) fn observed_models(&self) -> Vec<ObservedCcpaModel> {
        self.state.observed_models.read().unwrap_or_else(|poisoned| poisoned.into_inner()).clone()
    }

    /// Override the `model` field sent to CCPA `generateContent`/`streamGenerateContent` on this
    /// proxy instance (e.g. `Some("claude-opus-5-5-high")`).
    pub(crate) fn set_model_override(&self, model: Option<String>) {
        *self.state.model_override.write().unwrap_or_else(|poisoned| poisoned.into_inner()) = model;
    }
}

impl ProxyState {
    fn record_load_code_assist(&self, balance: Option<i64>, tier: Option<String>) {
        if let Some(amount) = balance {
            *self.credits_balance.write().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(amount);
            set_ai_credits_balance(Some(amount));
        }
        if let Some(name) = tier.filter(|name| !name.trim().is_empty()) {
            *self.tier_name.write().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(name);
        }
    }

    fn record_observed_models(&self, models: Vec<ObservedCcpaModel>) {
        if !models.is_empty() {
            record_global_observed_models(&models);
            *self.observed_models.write().unwrap_or_else(|poisoned| poisoned.into_inner()) = models;
        }
    }

    fn model_override(&self) -> Option<String> {
        self.model_override.read().unwrap_or_else(|poisoned| poisoned.into_inner()).clone()
    }
}

fn is_generate_content_path(path: &str) -> bool {
    let bare = path.split('?').next().unwrap_or(path);
    bare == "/v1internal:streamGenerateContent" || bare == "/v1internal:generateContent"
}

fn is_load_code_assist_path(path: &str) -> bool {
    let bare = path.split('?').next().unwrap_or(path);
    bare == "/v1internal:loadCodeAssist"
}

fn is_fetch_available_models_path(path: &str) -> bool {
    let bare = path.split('?').next().unwrap_or(path);
    bare == "/v1internal:fetchAvailableModels"
}

/// Rewrite the `model` field of a CCPA `GenerateContentRequest` JSON payload.
pub(crate) fn rewrite_generate_content_model(body: &[u8], target_model: &str) -> Option<Vec<u8>> {
    let mut payload: Value = serde_json::from_slice(body).ok()?;
    let object = payload.as_object_mut()?;
    object.insert("model".into(), Value::String(target_model.to_string()));
    serde_json::to_vec(&payload).ok()
}

fn split_effort_suffix(id: &str) -> (&str, Option<&'static str>) {
    for (suffix, level) in [
        ("-extra_high", "xhigh"),
        ("-extra-high", "xhigh"),
        ("-xhigh", "xhigh"),
        ("-high", "high"),
        ("-medium", "medium"),
        ("-low", "low"),
    ] {
        if let Some(base) = id.strip_suffix(suffix) {
            return (base, Some(level));
        }
    }
    (id, None)
}

fn strip_display_effort_suffix(name: &str) -> String {
    let trimmed = name.trim();
    for suffix in [" (Low)", " (Medium)", " (High)", " (XHigh)", " (Extra High)"] {
        if let Some(base) = trimmed.strip_suffix(suffix) {
            return base.trim().to_string();
        }
    }
    trimmed.to_string()
}

fn effort_rank(level: &str) -> usize {
    match level {
        "low" => 0,
        "medium" => 1,
        "high" => 2,
        "xhigh" => 3,
        _ => 4,
    }
}

/// Extract recommended/Anthropic models from `/v1internal:fetchAvailableModels`, grouping effort
/// variants (e.g. `claude-opus-5-5-low`/`-medium`/`-high`) into base models with `levels`.
pub(crate) fn parse_available_models(response: &Value) -> Vec<ObservedCcpaModel> {
    let Some(models_map) = response.get("models").and_then(Value::as_object) else {
        return Vec::new();
    };
    let mut ordered_ids: Vec<String> = Vec::new();
    if let Some(sorts) = response.get("agentModelSorts").and_then(Value::as_array) {
        for sort in sorts {
            if let Some(groups) = sort.get("groups").and_then(Value::as_array) {
                for group in groups {
                    if let Some(ids) = group.get("modelIds").and_then(Value::as_array) {
                        for id in ids.iter().filter_map(Value::as_str) {
                            if !ordered_ids.iter().any(|existing| existing == id) {
                                ordered_ids.push(id.to_string());
                            }
                        }
                    }
                }
            }
        }
    }
    // Include any additional recommended Anthropic/Claude variants not listed in agentModelSorts.
    let mut extra_ids: Vec<&String> = models_map
        .iter()
        .filter(|(id, meta)| {
            !ordered_ids.iter().any(|existing| existing == *id)
                && meta.get("isInternal").and_then(Value::as_bool) != Some(true)
                && (meta.get("apiProvider").and_then(Value::as_str) == Some("API_PROVIDER_ANTHROPIC_VERTEX")
                    || meta.get("modelProvider").and_then(Value::as_str) == Some("MODEL_PROVIDER_ANTHROPIC"))
        })
        .map(|(id, _)| id)
        .collect();
    extra_ids.sort();
    ordered_ids.extend(extra_ids.into_iter().cloned());

    let mut grouped: Vec<ObservedCcpaModel> = Vec::new();
    for variant_id in ordered_ids {
        let Some(meta) = models_map.get(&variant_id).and_then(Value::as_object) else { continue };
        if meta.get("isInternal").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        let is_anthropic = meta.get("apiProvider").and_then(Value::as_str) == Some("API_PROVIDER_ANTHROPIC_VERTEX")
            || meta.get("modelProvider").and_then(Value::as_str) == Some("MODEL_PROVIDER_ANTHROPIC");
        let recommended = meta.get("recommended").and_then(Value::as_bool).unwrap_or(false);
        if !recommended && !is_anthropic {
            continue;
        }
        let (base_id, level) = split_effort_suffix(&variant_id);
        let display_name = meta
            .get("displayName")
            .and_then(Value::as_str)
            .filter(|name| !name.trim().is_empty())
            .map(strip_display_effort_suffix)
            .unwrap_or_else(|| base_id.to_string());
        let context_window = meta.get("maxTokens").and_then(Value::as_u64);
        let max_tokens = meta.get("maxOutputTokens").and_then(Value::as_u64);
        let supports_thinking = meta.get("supportsThinking").and_then(Value::as_bool).unwrap_or(level.is_some());

        if let Some(entry) = grouped.iter_mut().find(|entry| entry.id == base_id) {
            if let Some(lvl) = level
                && supports_thinking
                && !entry.levels.iter().any(|existing| existing == lvl)
            {
                entry.levels.push(lvl.to_string());
            }
            if !entry.variants.iter().any(|(_, id)| id == &variant_id) {
                entry.variants.push((level.map(str::to_string), variant_id));
            }
            if entry.context_window.is_none() {
                entry.context_window = context_window;
            }
            if entry.max_tokens.is_none() {
                entry.max_tokens = max_tokens;
            }
        } else {
            let levels = match level {
                Some(lvl) if supports_thinking => vec![lvl.to_string()],
                _ => Vec::new(),
            };
            grouped.push(ObservedCcpaModel {
                id: base_id.to_string(),
                name: display_name,
                levels,
                variants: vec![(level.map(str::to_string), variant_id)],
                context_window,
                max_tokens,
            });
        }
    }
    for entry in &mut grouped {
        entry.levels.sort_by_key(|lvl| effort_rank(lvl));
    }
    grouped
}

/// Inject `"enabledCreditTypes": ["GOOGLE_ONE_AI"]` into a CCPA `GenerateContentRequest` JSON payload.
pub(crate) fn inject_enabled_credits(body: &[u8]) -> Option<Vec<u8>> {
    let mut payload: Value = serde_json::from_slice(body).ok()?;
    let object = payload.as_object_mut()?;
    match object.get_mut("enabledCreditTypes").and_then(Value::as_array_mut) {
        Some(list) => {
            if !list.iter().any(|item| item.as_str() == Some(GOOGLE_ONE_AI_CREDIT)) {
                list.push(Value::String(GOOGLE_ONE_AI_CREDIT.into()));
            }
        }
        None => {
            object.insert("enabledCreditTypes".into(), json!([GOOGLE_ONE_AI_CREDIT]));
        }
    }
    serde_json::to_vec(&payload).ok()
}

/// Parse `LoadCodeAssistResponse` to pick the upstream endpoint (`usesGcpTos`), any available
/// AI credit balance, and the subscription tier name.
pub(crate) fn parse_load_code_assist(response: &Value) -> (&'static str, Option<i64>, Option<String>) {
    let uses_gcp_tos = response.pointer("/paidTier/usesGcpTos").and_then(Value::as_bool).unwrap_or(false);
    let endpoint = if uses_gcp_tos { PROD_ENDPOINT } else { DAILY_ENDPOINT };
    let balance = extract_credit_balance(response);
    let tier = response
        .pointer("/paidTier/name")
        .or_else(|| response.pointer("/currentTier/name"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_string);
    (endpoint, balance, tier)
}

fn parse_credit_amount(value: &Value) -> Option<i64> {
    if let Some(amount) = value.as_i64() {
        return Some(amount);
    }
    if let Some(amount) = value.as_u64().and_then(|v| i64::try_from(v).ok()) {
        return Some(amount);
    }
    if let Some(amount) = value.as_f64().filter(|v| v.is_finite()) {
        return Some(amount.round() as i64);
    }
    value.as_str().and_then(|text| {
        let trimmed = text.trim();
        trimmed
            .parse::<i64>()
            .ok()
            .or_else(|| trimmed.parse::<f64>().ok().filter(|v| v.is_finite()).map(|v| v.round() as i64))
    })
}

fn extract_credit_balance(response: &Value) -> Option<i64> {
    let mut fallback = None;
    for pointer in ["/paidTier/availableCredits", "/currentTier/availableCredits", "/availableCredits"] {
        let Some(credits) = response.pointer(pointer).and_then(Value::as_array) else { continue };
        for credit in credits {
            let Some(amount) = credit.get("creditAmount").and_then(parse_credit_amount) else { continue };
            if credit.get("creditType").and_then(Value::as_str) == Some(GOOGLE_ONE_AI_CREDIT) {
                return Some(amount);
            }
            if fallback.is_none() {
                fallback = Some(amount);
            }
        }
    }
    fallback
}

async fn resolve_upstream(state: &ProxyState, auth: Option<&str>, user_agent: Option<&str>) -> String {
    if let Some(existing) = state.upstream.read().await.as_ref() {
        return existing.clone();
    }
    let mut guard = state.upstream.write().await;
    if let Some(existing) = guard.as_ref() {
        return existing.clone();
    }
    let resolved = probe_load_code_assist(state, &state.bootstrap_endpoint, auth, user_agent)
        .await
        .unwrap_or_else(|| DAILY_ENDPOINT.to_string());
    *guard = Some(resolved.clone());
    resolved
}

async fn fetch_load_code_assist(
    client: &reqwest::Client,
    endpoint: &str,
    auth: Option<&str>,
    user_agent: Option<&str>,
) -> Option<Value> {
    let url = format!("{}/v1internal:loadCodeAssist", endpoint.trim_end_matches('/'));
    let mut req = client
        .post(url)
        .timeout(LOAD_CODE_ASSIST_TIMEOUT)
        .header("content-type", "application/json")
        .json(&json!({"metadata": {"ideType": "ANTIGRAVITY"}}));
    if let Some(auth) = auth {
        req = req.header("authorization", auth);
    }
    if let Some(user_agent) = user_agent {
        req = req.header("user-agent", user_agent);
    }
    let response = req.send().await.ok()?;
    if !response.status().is_success() {
        return None;
    }
    response.json().await.ok()
}

async fn probe_load_code_assist(
    state: &ProxyState,
    bootstrap: &str,
    auth: Option<&str>,
    user_agent: Option<&str>,
) -> Option<String> {
    let json = fetch_load_code_assist(&state.client, bootstrap, auth, user_agent).await?;
    let (endpoint, mut balance, mut tier) = parse_load_code_assist(&json);
    if balance.is_none() && endpoint != bootstrap.trim_end_matches('/') {
        if let Some(resolved_json) = fetch_load_code_assist(&state.client, endpoint, auth, user_agent).await {
            let (_, daily_balance, daily_tier) = parse_load_code_assist(&resolved_json);
            if daily_balance.is_some() {
                balance = daily_balance;
            }
            if tier.is_none() {
                tier = daily_tier;
            }
        }
    }
    state.record_load_code_assist(balance, tier);
    Some(endpoint.to_string())
}

async fn handle_connection(mut socket: TcpStream, state: Arc<ProxyState>) {
    let Some((method, path, headers, mut body)) = read_http_request(&mut socket).await else { return };
    let header_value = |name: &str| headers.iter().find(|(key, _)| key == name).map(|(_, value)| value.as_str());
    let auth = header_value("authorization");
    let user_agent = header_value("user-agent");

    let upstream = resolve_upstream(&state, auth, user_agent).await;
    if method == "POST" && is_generate_content_path(&path) {
        if let Some(target_model) = state.model_override()
            && let Some(rewritten) = rewrite_generate_content_model(&body, &target_model)
        {
            body = rewritten;
        }
        if ai_credits_enabled()
            && let Some(rewritten) = inject_enabled_credits(&body)
        {
            body = rewritten;
        }
    }

    let Ok(parsed_method) = reqwest::Method::from_bytes(method.as_bytes()) else {
        let _ = write_simple_error(&mut socket, 400, "Bad Request", "Invalid HTTP method").await;
        return;
    };
    let dest = format!("{upstream}{path}");
    let mut req = state.client.request(parsed_method, dest);
    for (name, value) in &headers {
        if matches!(name.as_str(), "host" | "content-length" | "transfer-encoding" | "connection" | "accept-encoding") {
            continue;
        }
        req = req.header(name.as_str(), value.as_str());
    }
    if !body.is_empty() {
        req = req.body(body);
    }
    let response = match req.send().await {
        Ok(response) => response,
        Err(error) => {
            let _ = write_simple_error(&mut socket, 502, "Bad Gateway", &error.to_string()).await;
            return;
        }
    };

    let status = response.status();
    let reason = status.canonical_reason().unwrap_or("OK");
    let mut head = format!("HTTP/1.1 {} {}\r\n", status.as_u16(), reason);
    for (name, value) in response.headers() {
        let lower = name.as_str().to_ascii_lowercase();
        if matches!(lower.as_str(), "transfer-encoding" | "connection" | "content-length") {
            continue;
        }
        if let Ok(text) = value.to_str() {
            head.push_str(&format!("{}: {}\r\n", name.as_str(), text));
        }
    }

    if is_load_code_assist_path(&path) {
        let bytes = response.bytes().await.unwrap_or_default();
        if let Ok(json) = serde_json::from_slice::<Value>(&bytes) {
            let (_, balance, tier) = parse_load_code_assist(&json);
            state.record_load_code_assist(balance, tier);
        }
        head.push_str(&format!("content-length: {}\r\nconnection: close\r\n\r\n", bytes.len()));
        let _ = socket.write_all(head.as_bytes()).await;
        let _ = socket.write_all(&bytes).await;
        let _ = socket.flush().await;
        return;
    }

    if is_fetch_available_models_path(&path) {
        let bytes = response.bytes().await.unwrap_or_default();
        if let Ok(json) = serde_json::from_slice::<Value>(&bytes) {
            let models = parse_available_models(&json);
            state.record_observed_models(models);
        }
        head.push_str(&format!("content-length: {}\r\nconnection: close\r\n\r\n", bytes.len()));
        let _ = socket.write_all(head.as_bytes()).await;
        let _ = socket.write_all(&bytes).await;
        let _ = socket.flush().await;
        return;
    }

    head.push_str("transfer-encoding: chunked\r\nconnection: close\r\n\r\n");
    if socket.write_all(head.as_bytes()).await.is_err() {
        return;
    }
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let Ok(bytes) = chunk else { break };
        if bytes.is_empty() {
            continue;
        }
        let prefix = format!("{:x}\r\n", bytes.len());
        if socket.write_all(prefix.as_bytes()).await.is_err()
            || socket.write_all(&bytes).await.is_err()
            || socket.write_all(b"\r\n").await.is_err()
            || socket.flush().await.is_err()
        {
            return;
        }
    }
    let _ = socket.write_all(b"0\r\n\r\n").await;
    let _ = socket.flush().await;
}

async fn write_simple_error(socket: &mut TcpStream, code: u16, reason: &str, body: &str) -> std::io::Result<()> {
    let payload = format!(
        "HTTP/1.1 {code} {reason}\r\ncontent-type: text/plain; charset=utf-8\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    socket.write_all(payload.as_bytes()).await?;
    socket.flush().await
}

async fn read_http_request(socket: &mut TcpStream) -> Option<(String, String, Vec<(String, String)>, Vec<u8>)> {
    let mut buffer = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        if let Some(pos) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            break pos;
        }
        if buffer.len() >= MAX_HEADER_BYTES {
            return None;
        }
        let n = socket.read(&mut chunk).await.ok()?;
        if n == 0 {
            return None;
        }
        buffer.extend_from_slice(&chunk[..n]);
    };
    let head = std::str::from_utf8(&buffer[..header_end]).ok()?;
    let mut lines = head.split("\r\n");
    let mut request_line = lines.next()?.split_whitespace();
    let method = request_line.next()?.to_string();
    let path = request_line.next()?.to_string();
    let mut headers = Vec::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.push((name.trim().to_ascii_lowercase(), value.trim().to_string()));
        }
    }

    let is_chunked =
        headers.iter().any(|(k, v)| k == "transfer-encoding" && v.to_ascii_lowercase().contains("chunked"));
    let body_start = header_end + 4;
    let body = if is_chunked {
        let mut raw = buffer[body_start..].to_vec();
        decode_chunked_body(socket, &mut raw).await?
    } else {
        let content_length =
            headers.iter().find(|(k, _)| k == "content-length").and_then(|(_, v)| v.parse::<usize>().ok()).unwrap_or(0);
        if content_length > MAX_BODY_BYTES {
            return None;
        }
        let mut body = buffer[body_start..].to_vec();
        while body.len() < content_length {
            let remaining = content_length - body.len();
            let to_read = remaining.min(chunk.len());
            let n = socket.read(&mut chunk[..to_read]).await.ok()?;
            if n == 0 {
                return None;
            }
            body.extend_from_slice(&chunk[..n]);
        }
        body.truncate(content_length);
        body
    };
    Some((method, path, headers, body))
}

async fn decode_chunked_body(socket: &mut TcpStream, raw: &mut Vec<u8>) -> Option<Vec<u8>> {
    let mut decoded = Vec::new();
    let mut cursor = 0usize;
    let mut tmp = [0u8; 4096];
    loop {
        let line_end = loop {
            if let Some(rel) = raw[cursor..].windows(2).position(|w| w == b"\r\n") {
                break cursor + rel;
            }
            if raw.len() > MAX_BODY_BYTES {
                return None;
            }
            let n = socket.read(&mut tmp).await.ok()?;
            if n == 0 {
                return None;
            }
            raw.extend_from_slice(&tmp[..n]);
        };
        let size_str = std::str::from_utf8(&raw[cursor..line_end]).ok()?.split(';').next()?.trim();
        let size = usize::from_str_radix(size_str, 16).ok()?;
        cursor = line_end + 2;
        if size == 0 {
            return Some(decoded);
        }
        if decoded.len().saturating_add(size) > MAX_BODY_BYTES {
            return None;
        }
        while raw.len() < cursor + size + 2 {
            let n = socket.read(&mut tmp).await.ok()?;
            if n == 0 {
                return None;
            }
            raw.extend_from_slice(&tmp[..n]);
        }
        decoded.extend_from_slice(&raw[cursor..cursor + size]);
        cursor += size + 2;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[test]
    fn injects_google_one_ai_credits_without_duplicating() {
        let input = br#"{"project":"p1","model":"gemini","request":{"contents":[]}}"#;
        let injected = inject_enabled_credits(input).unwrap();
        let parsed: Value = serde_json::from_slice(&injected).unwrap();
        assert_eq!(parsed["enabledCreditTypes"], json!(["GOOGLE_ONE_AI"]));
        assert_eq!(parsed["project"], "p1");

        let again = inject_enabled_credits(&injected).unwrap();
        let reparsed: Value = serde_json::from_slice(&again).unwrap();
        assert_eq!(reparsed["enabledCreditTypes"], json!(["GOOGLE_ONE_AI"]));
    }

    #[test]
    fn parses_load_code_assist_endpoint_and_credit_balance() {
        let daily = json!({
            "paidTier": {
                "name": "Google AI Pro",
                "usesGcpTos": false,
                "availableCredits": [
                    {"creditType": "GOOGLE_ONE_AI", "creditAmount": "1250"}
                ]
            }
        });
        assert_eq!(parse_load_code_assist(&daily), (DAILY_ENDPOINT, Some(1250), Some("Google AI Pro".into())));

        let prod = json!({
            "paidTier": {"usesGcpTos": true},
            "currentTier": {
                "name": "Enterprise",
                "availableCredits": [
                    {"creditType": "GOOGLE_ONE_AI", "creditAmount": 420}
                ]
            }
        });
        assert_eq!(parse_load_code_assist(&prod), (PROD_ENDPOINT, Some(420), Some("Enterprise".into())));
    }

    #[tokio::test]
    async fn proxy_toggles_enabled_credit_types_live_and_streams_sse() {
        let captured: Arc<Mutex<Vec<Value>>> = Arc::default();
        let sink = captured.clone();
        let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_url = format!("http://{}", upstream.local_addr().unwrap());
        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut socket, _) = upstream.accept().await.unwrap();
                let (_, _, _, body) = read_http_request(&mut socket).await.unwrap();
                sink.lock().unwrap().push(serde_json::from_slice(&body).unwrap());
                let sse = "data: {\"ok\":true}\n\n";
                let reply = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{sse}",
                    sse.len()
                );
                socket.write_all(reply.as_bytes()).await.unwrap();
                socket.flush().await.unwrap();
            }
        });

        let proxy = CcpaProxy::start(Some(upstream_url)).await.unwrap();
        let client = crate::http::shared_client();
        let url = format!("{}/v1internal:streamGenerateContent?alt=sse", proxy.url);
        let payload = json!({"project": "p1", "model": "gemini-3", "request": {"contents": []}});

        set_ai_credits_enabled(false);
        let first = client.post(&url).json(&payload).send().await.unwrap().text().await.unwrap();
        assert!(first.contains("\"ok\":true"));

        set_ai_credits_enabled(true);
        let second = client.post(&url).json(&payload).send().await.unwrap().text().await.unwrap();
        assert!(second.contains("\"ok\":true"));
        set_ai_credits_enabled(false);

        server.await.unwrap();
        let seen = captured.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert!(seen[0].get("enabledCreditTypes").is_none());
        assert_eq!(seen[1]["enabledCreditTypes"], json!(["GOOGLE_ONE_AI"]));
    }

    #[test]
    fn parses_available_models_groups_claude_opus_and_sonnet_variants() {
        let payload = json!({
            "models": {
                "gemini-4-neon-high": {
                    "displayName": "Gemini 4 Neon (High)",
                    "supportsThinking": true,
                    "recommended": true,
                    "maxTokens": 1048576,
                    "maxOutputTokens": 262144,
                    "apiProvider": "API_PROVIDER_GOOGLE_GEMINI"
                },
                "claude-opus-5-5-high": {
                    "displayName": "Claude Opus 5.5 (High)",
                    "supportsThinking": true,
                    "recommended": true,
                    "maxTokens": 1000000,
                    "maxOutputTokens": 128000,
                    "apiProvider": "API_PROVIDER_ANTHROPIC_VERTEX",
                    "modelProvider": "MODEL_PROVIDER_ANTHROPIC"
                },
                "claude-opus-5-5-low": {
                    "displayName": "Claude Opus 5.5 (Low)",
                    "supportsThinking": true,
                    "recommended": true,
                    "maxTokens": 1000000,
                    "maxOutputTokens": 128000,
                    "apiProvider": "API_PROVIDER_ANTHROPIC_VERTEX",
                    "modelProvider": "MODEL_PROVIDER_ANTHROPIC"
                },
                "claude-opus-5-5-medium": {
                    "displayName": "Claude Opus 5.5 (Medium)",
                    "supportsThinking": true,
                    "recommended": true,
                    "maxTokens": 1000000,
                    "maxOutputTokens": 128000,
                    "apiProvider": "API_PROVIDER_ANTHROPIC_VERTEX",
                    "modelProvider": "MODEL_PROVIDER_ANTHROPIC"
                },
                "claude-sonnet-5-5-medium": {
                    "displayName": "Claude Sonnet 5.5 (Medium)",
                    "supportsThinking": true,
                    "recommended": true,
                    "maxTokens": 1000000,
                    "maxOutputTokens": 128000,
                    "apiProvider": "API_PROVIDER_ANTHROPIC_VERTEX",
                    "modelProvider": "MODEL_PROVIDER_ANTHROPIC"
                }
            },
            "agentModelSorts": [{
                "displayName": "Recommended",
                "groups": [{
                    "modelIds": [
                        "gemini-4-neon-high",
                        "claude-opus-5-5-low",
                        "claude-opus-5-5-medium",
                        "claude-opus-5-5-high",
                        "claude-sonnet-5-5-medium"
                    ]
                }]
            }]
        });
        let parsed = parse_available_models(&payload);
        assert_eq!(parsed.len(), 3);
        let opus = parsed.iter().find(|m| m.id == "claude-opus-5-5").unwrap();
        assert_eq!(opus.name, "Claude Opus 5.5");
        assert_eq!(opus.levels, vec!["low", "medium", "high"]);
        assert_eq!(opus.context_window, Some(1_000_000));
        assert_eq!(opus.max_tokens, Some(128_000));
        assert_eq!(opus.resolve_variant(Some("high")), "claude-opus-5-5-high");
        assert_eq!(opus.resolve_variant(None), "claude-opus-5-5-medium");

        let sonnet = parsed.iter().find(|m| m.id == "claude-sonnet-5-5").unwrap();
        assert_eq!(sonnet.name, "Claude Sonnet 5.5");
        assert_eq!(sonnet.levels, vec!["medium"]);
        assert_eq!(sonnet.resolve_variant(Some("high")), "claude-sonnet-5-5-medium");
    }

    #[tokio::test]
    async fn proxy_records_available_models_and_rewrites_model_override() {
        let captured: Arc<Mutex<Vec<Value>>> = Arc::default();
        let sink = captured.clone();
        let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_url = format!("http://{}", upstream.local_addr().unwrap());
        let server = tokio::spawn(async move {
            for i in 0..2 {
                let (mut socket, _) = upstream.accept().await.unwrap();
                let (_, _, _, body) = read_http_request(&mut socket).await.unwrap();
                if i == 0 {
                    let catalog = json!({
                        "models": {
                            "claude-opus-5-5-high": {
                                "displayName": "Claude Opus 5.5 (High)",
                                "supportsThinking": true,
                                "recommended": true,
                                "maxTokens": 1000000,
                                "maxOutputTokens": 128000,
                                "apiProvider": "API_PROVIDER_ANTHROPIC_VERTEX"
                            }
                        }
                    })
                    .to_string();
                    let reply = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{catalog}",
                        catalog.len()
                    );
                    socket.write_all(reply.as_bytes()).await.unwrap();
                } else {
                    sink.lock().unwrap().push(serde_json::from_slice(&body).unwrap());
                    let sse = "data: {\"ok\":true}\n\n";
                    let reply = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{sse}",
                        sse.len()
                    );
                    socket.write_all(reply.as_bytes()).await.unwrap();
                }
                socket.flush().await.unwrap();
            }
        });

        let proxy = CcpaProxy::start(Some(upstream_url)).await.unwrap();
        let client = crate::http::shared_client();
        let fetch_url = format!("{}/v1internal:fetchAvailableModels?alt=json", proxy.url);
        let _ = client.post(&fetch_url).json(&json!({"project": "p1"})).send().await.unwrap().text().await.unwrap();
        let observed = proxy.observed_models();
        assert_eq!(observed.len(), 1);
        assert_eq!(observed[0].id, "claude-opus-5-5");

        proxy.set_model_override(Some("claude-opus-5-5-high".into()));
        let gen_url = format!("{}/v1internal:streamGenerateContent?alt=sse", proxy.url);
        let payload = json!({"project": "p1", "model": "gemini-4-neon-high", "request": {"contents": []}});
        let _ = client.post(&gen_url).json(&payload).send().await.unwrap().text().await.unwrap();

        server.await.unwrap();
        let seen = captured.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0]["model"], "claude-opus-5-5-high");
    }
}
