//! Native login priorities. Credential slots stay in auth.json so token refresh keeps its
//! existing lock and changing priority never moves or rewrites a token.

use std::collections::HashMap;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::RwLock;
use std::time::{Duration, Instant};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use pi_ai::auth::oauth::random_uuid;
use pi_ai::auth::store_lock::FileLock;
use pi_ai::auth::{AuthError, AuthResult, AuthType, Credential, CredentialInfo, OAuthCredential};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use super::ModelRuntime;
use super::model_runtime::{read, write};

const PREFIX: &str = "dusk-login/";
const UNKNOWN_RESET_WAIT: Duration = Duration::from_secs(300);
type Order = HashMap<String, Vec<String>>;
type Routes = HashMap<String, Vec<CredentialInfo>>;

#[derive(Clone)]
pub(crate) struct LoginAccount {
    pub id: String,
    pub label: String,
    pub cooling_down: bool,
}

pub(super) struct LoginAccounts {
    order_path: PathBuf,
    routes: RwLock<Routes>,
    exhausted: RwLock<HashMap<String, Instant>>,
    edits: tokio::sync::Mutex<()>,
}

impl LoginAccounts {
    pub fn new(agent_dir: &Path) -> Self {
        Self {
            order_path: agent_dir.join("login-accounts.json"),
            routes: RwLock::default(),
            exhausted: RwLock::default(),
            edits: tokio::sync::Mutex::default(),
        }
    }

    pub(super) fn antigravity_accounts_dir(&self) -> PathBuf {
        self.order_path.parent().unwrap_or_else(|| Path::new(".")).join("antigravity-accounts")
    }

    pub(super) fn new_antigravity_home(&self) -> PathBuf {
        self.antigravity_accounts_dir().join(format!("n{:013}-{}", pi_ai::now_ms(), random_uuid()))
    }

    pub fn first(&self, provider: &str) -> Option<CredentialInfo> {
        read(&self.routes).get(provider)?.first().cloned()
    }

    pub fn has_additional(&self, provider: &str) -> bool {
        read(&self.routes)
            .get(provider)
            .is_some_and(|accounts| accounts.iter().any(|account| account.provider_id != provider))
    }

    pub fn has_method(&self, provider: &str, method: AuthType) -> bool {
        read(&self.routes)
            .get(provider)
            .is_some_and(|accounts| accounts.iter().any(|account| account.auth_type == method))
    }

    /// Prioritize accounts using the configured method. Different API routes have distinct provider IDs.
    pub fn candidates(&self, provider: &str) -> Vec<String> {
        let routes = read(&self.routes);
        let Some(list) = routes.get(provider) else { return vec![provider.into()] };
        let Some(first) = list.first() else { return vec![provider.into()] };
        let method = first.auth_type;
        list.iter().filter(|account| account.auth_type == method).map(|account| account.provider_id.clone()).collect()
    }

    pub fn waiting(&self, id: &str) -> Option<Duration> {
        let now = Instant::now();
        read(&self.exhausted).get(id).and_then(|until| until.checked_duration_since(now))
    }

    pub fn exhaust(&self, id: &str, error: &str) {
        // Codex reports this delay in minutes. Other providers may omit reset information.
        let delay = error
            .split_once("Try again in ~")
            .and_then(|(_, suffix)| suffix.split_once(" min."))
            .and_then(|(minutes, _)| minutes.parse::<u64>().ok())
            .map_or(UNKNOWN_RESET_WAIT, |minutes| Duration::from_secs(minutes.clamp(1, 44_640) * 60));
        write(&self.exhausted).insert(id.into(), Instant::now() + delay);
    }

    fn read_order(&self) -> AuthResult<Order> {
        match std::fs::read(&self.order_path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map_err(|error| AuthError::Storage(format!("Invalid login account order: {error}"))),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(Order::new()),
            Err(error) => Err(AuthError::Storage(format!("Cannot read login account order: {error}"))),
        }
    }

    fn write_order(&self, order: &Order) -> AuthResult<()> {
        let text = serde_json::to_vec_pretty(order).map_err(|error| AuthError::Storage(error.to_string()))?;
        let temp = self.order_path.with_extension(format!("{}.tmp", random_uuid()));
        let result = (|| {
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
            options.open(&temp)?.write_all(&text)?;
            std::fs::rename(&temp, &self.order_path)
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&temp);
        }
        result.map_err(|error| AuthError::Storage(format!("Cannot save login account order: {error}")))
    }
}

pub(super) fn account_provider(id: &str) -> Option<&str> {
    let (provider, slot) = id.strip_prefix(PREFIX)?.rsplit_once('/')?;
    (!provider.is_empty() && !slot.is_empty()).then_some(provider)
}

fn routes(entries: Vec<CredentialInfo>, order: &Order) -> Routes {
    let mut routes = Routes::new();
    for entry in entries {
        let provider = account_provider(&entry.provider_id).unwrap_or(&entry.provider_id);
        routes.entry(provider.into()).or_default().push(entry);
    }
    for (provider, entries) in &mut routes {
        let saved = order.get(provider).map(Vec::as_slice).unwrap_or(&[]);
        let ranks: HashMap<_, _> = saved.iter().enumerate().map(|(index, id)| (id.as_str(), index)).collect();
        entries.sort_by(|a, b| {
            let rank = |entry: &CredentialInfo| {
                (ranks.get(entry.provider_id.as_str()).copied().unwrap_or(usize::MAX), entry.provider_id != *provider)
            };
            rank(a).cmp(&rank(b)).then_with(|| a.provider_id.cmp(&b.provider_id))
        });
    }
    routes
}

fn claims(credential: &OAuthCredential) -> Value {
    credential
        .access
        .split('.')
        .nth(1)
        .and_then(|part| URL_SAFE_NO_PAD.decode(part).ok())
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or(Value::Null)
}

fn oauth_label(credential: &OAuthCredential) -> Option<String> {
    let claims = claims(credential);
    [
        credential.extra_str("email"),
        claims["https://api.openai.com/profile"]["email"].as_str(),
        claims["email"].as_str(),
        claims["preferred_username"].as_str(),
        credential.extra_str("accountId"),
        claims["sub"].as_str(),
    ]
    .into_iter()
    .flatten()
    .find(|label| !label.is_empty() && label.len() <= 100 && label.bytes().all(|byte| byte.is_ascii_graphic()))
    .map(str::to_string)
}

fn same_oauth(left: &OAuthCredential, right: &OAuthCredential) -> bool {
    if left.access == pi_ai::auth::oauth::ANTIGRAVITY_ACP_MARKER
        || right.access == pi_ai::auth::oauth::ANTIGRAVITY_ACP_MARKER
    {
        return left.extra_str("geminiHome") == right.extra_str("geminiHome");
    }
    if left.access == right.access || (!left.refresh.is_empty() && left.refresh == right.refresh) {
        return true;
    }
    let (left_claims, right_claims) = (claims(left), claims(right));
    left_claims["sub"].as_str().is_some_and(|sub| !sub.is_empty() && Some(sub) == right_claims["sub"].as_str())
        && left_claims["iss"] == right_claims["iss"]
        && left.extra_str("accountId") == right.extra_str("accountId")
        && left_claims["https://api.openai.com/auth"]["chatgpt_account_id"]
            == right_claims["https://api.openai.com/auth"]["chatgpt_account_id"]
}

pub(crate) fn number_duplicate_labels<'a>(labels: impl IntoIterator<Item = (&'a str, String)>) -> Vec<String> {
    let mut labels: Vec<_> = labels.into_iter().collect();
    let mut counts = HashMap::new();
    for (_, label) in &labels {
        *counts.entry(label.clone()).or_insert(0) += 1;
    }
    // Keep a label attached to the same slot when priority is rearranged.
    let mut indices: Vec<_> = (0..labels.len()).collect();
    indices.sort_by_key(|&index| {
        let id = labels[index].0;
        (account_provider(id).is_some(), id)
    });
    let mut numbers = HashMap::new();
    for index in indices {
        let label = &mut labels[index].1;
        if counts[label] > 1 {
            let number = numbers.entry(label.clone()).or_insert(0);
            *number += 1;
            label.push_str(&format!(" ({number}x)"));
        }
    }
    labels.into_iter().map(|(_, label)| label).collect()
}

impl ModelRuntime {
    pub(crate) async fn reload_login_accounts(&self) -> AuthResult<()> {
        let _edit = self.login_accounts.edits.lock().await;
        let entries = self.credential_store().list().await?;
        let order = self.login_accounts.read_order()?;
        *write(&self.login_accounts.routes) = routes(entries, &order);
        Ok(())
    }

    pub(crate) async fn login_account_list(&self, provider: &str, method: AuthType) -> AuthResult<Vec<LoginAccount>> {
        self.reload_login_accounts().await?;
        let entries = read(&self.login_accounts.routes).get(provider).cloned().unwrap_or_default();
        let mut accounts = Vec::new();
        for entry in entries.into_iter().filter(|item| item.auth_type == method) {
            let id = entry.provider_id;
            accounts.push(LoginAccount {
                label: self.login_account_label(&id, method).await?,
                cooling_down: self.login_accounts.waiting(&id).is_some(),
                id,
            });
        }
        let labels = number_duplicate_labels(
            accounts.iter_mut().map(|account| (account.id.as_str(), std::mem::take(&mut account.label))),
        );
        for (account, label) in accounts.iter_mut().zip(labels) {
            account.label = label;
        }
        Ok(accounts)
    }

    pub(crate) fn login_method_selected(&self, provider: &str, method: AuthType) -> bool {
        self.login_accounts.first(provider).is_none_or(|account| account.auth_type == method)
    }

    pub(crate) fn usage_logins(&self, provider: &str) -> Vec<CredentialInfo> {
        let method = if provider == "opencode-go" { AuthType::ApiKey } else { AuthType::OAuth };
        if self.has_runtime_api_key(provider) {
            return Vec::new();
        }
        read(&self.login_accounts.routes)
            .get(provider)
            .into_iter()
            .flatten()
            .filter(|account| account.auth_type == method)
            .cloned()
            .collect()
    }

    pub(crate) async fn login_account_label(&self, id: &str, method: AuthType) -> AuthResult<String> {
        if method == AuthType::OAuth
            && let Some(Credential::OAuth(credential)) = self.credential_store().read_unresolved(id).await?
            && let Some(label) = oauth_label(&credential)
        {
            return Ok(label);
        }
        let kind = if method == AuthType::OAuth { "Account" } else { "API key" };
        Ok(kind.into())
    }

    pub(crate) async fn move_login_account(
        &self,
        provider: &str,
        method: AuthType,
        id: &str,
        delta: isize,
    ) -> AuthResult<()> {
        self.edit_login_order(provider, |accounts| {
            let matching: Vec<_> = accounts
                .iter()
                .enumerate()
                .filter_map(|(index, account)| (account.auth_type == method).then_some(index))
                .collect();
            let Some(from) = matching.iter().position(|index| accounts[*index].provider_id == id) else { return false };
            let Some(to) = from.checked_add_signed(delta).and_then(|index| matching.get(index)) else { return false };
            accounts.swap(matching[from], *to);
            true
        })
        .await
    }

    pub(crate) async fn select_login_method(&self, provider: &str, method: AuthType) -> AuthResult<()> {
        self.edit_login_order(provider, |accounts| {
            let Some(index) = accounts.iter().position(|account| account.auth_type == method) else { return false };
            accounts[..=index].rotate_right(1);
            index != 0
        })
        .await
    }

    async fn edit_login_order(
        &self,
        provider: &str,
        edit: impl FnOnce(&mut [CredentialInfo]) -> bool,
    ) -> AuthResult<()> {
        let _edit = self.login_accounts.edits.lock().await;
        let _lock = FileLock::acquire(&self.login_accounts.order_path, &CancellationToken::new()).await?;
        let mut order = self.login_accounts.read_order()?;
        let mut current = routes(self.credential_store().list().await?, &order);
        let Some(accounts) = current.get_mut(provider) else { return Ok(()) };
        if edit(accounts) {
            order.insert(provider.into(), accounts.iter().map(|account| account.provider_id.clone()).collect());
            self.login_accounts.write_order(&order)?;
        }
        *write(&self.login_accounts.routes) = current;
        Ok(())
    }

    pub(super) async fn store_additional_login(
        &self,
        provider: &str,
        credential: &Credential,
        cancel: &CancellationToken,
    ) -> AuthResult<()> {
        let _edit = self.login_accounts.edits.lock().await;
        let _lock = FileLock::acquire(&self.login_accounts.order_path, cancel).await?;
        let store = self.credential_store();
        let mut order = self.login_accounts.read_order()?;
        let mut current = routes(store.list().await?, &order);
        let accounts = current.entry(provider.into()).or_default();
        let mut existing = None;
        for account in accounts.iter().filter(|account| account.auth_type == credential.auth_type()) {
            let same = match (credential, store.read_unresolved(&account.provider_id).await?) {
                (Credential::OAuth(left), Some(Credential::OAuth(right))) => same_oauth(left, &right),
                (Credential::ApiKey(left), Some(Credential::ApiKey(right))) => left == &right,
                _ => false,
            };
            if same {
                existing = Some(account.provider_id.clone());
                break;
            }
        }
        if cancel.is_cancelled() {
            return Err(AuthError::Cancelled);
        }
        let id = if let Some(id) = existing {
            id
        } else if accounts.is_empty() {
            provider.to_string()
        } else {
            format!("{PREFIX}{provider}/n{:013}-{}", pi_ai::now_ms(), random_uuid())
        };
        if !accounts.iter().any(|account| account.provider_id == id) {
            accounts.push(CredentialInfo { provider_id: id.clone(), auth_type: credential.auth_type() });
            if !accounts[..accounts.len() - 1].iter().any(|account| account.auth_type == credential.auth_type()) {
                accounts.rotate_right(1);
            }
            if accounts.len() > 1 {
                // A crash between the writes can leave a priority for a missing slot. Loading
                // always intersects the order with the credentials that exist.
                order.insert(provider.into(), accounts.iter().map(|account| account.provider_id.clone()).collect());
                self.login_accounts.write_order(&order)?;
            }
        }
        let stored = credential.clone();
        store.update(&id, Box::new(move |_| Box::pin(async move { Ok(Some(stored)) }))).await?;
        self.usage().invalidate_login(&id);
        write(&self.login_accounts.exhausted).remove(&id);
        *write(&self.login_accounts.routes) = current;
        Ok(())
    }

    /// Replace an existing slot without changing account count or priority.
    pub(super) async fn replace_login_account(
        &self,
        provider: &str,
        account: &str,
        credential: &Credential,
        cancel: &CancellationToken,
    ) -> AuthResult<()> {
        let _edit = self.login_accounts.edits.lock().await;
        let _lock = FileLock::acquire(&self.login_accounts.order_path, cancel).await?;
        let store = self.credential_store();
        let order = self.login_accounts.read_order()?;
        let current = routes(store.list().await?, &order);
        if !current.get(provider).is_some_and(|list| {
            list.iter().any(|item| item.provider_id == account && item.auth_type == credential.auth_type())
        }) {
            return Err(AuthError::other("This saved account is no longer available"));
        }
        if cancel.is_cancelled() {
            return Err(AuthError::Cancelled);
        }
        let stored = credential.clone();
        store.update(account, Box::new(move |_| Box::pin(async move { Ok(Some(stored)) }))).await?;
        self.usage().invalidate_login(account);
        write(&self.login_accounts.exhausted).remove(account);
        *write(&self.login_accounts.routes) = current;
        Ok(())
    }

    pub(super) async fn delete_login_account(&self, id: &str) -> AuthResult<()> {
        let _edit = self.login_accounts.edits.lock().await;
        let _lock = FileLock::acquire(&self.login_accounts.order_path, &CancellationToken::new()).await?;
        let isolated_home = match self.credential_store().read_unresolved(id).await.ok().flatten() {
            Some(Credential::OAuth(credential)) => credential.extra_str("geminiHome").map(PathBuf::from),
            _ => None,
        };
        self.credential_store().delete(id).await?;
        self.usage().invalidate_login(id);
        write(&self.login_accounts.exhausted).remove(id);
        // Preserve logout if a manually edited priority file is malformed.
        let mut order = self.login_accounts.read_order().unwrap_or_default();
        let mut changed = false;
        order.retain(|_, list| {
            let before = list.len();
            list.retain(|entry| entry != id);
            if list.len() != before {
                changed = true;
            }
            !list.is_empty()
        });
        if changed {
            let _ = self.login_accounts.write_order(&order);
        }
        *write(&self.login_accounts.routes) = routes(self.credential_store().list().await?, &order);
        if let Some(home) = isolated_home {
            let root = self.login_accounts.antigravity_accounts_dir();
            if home.starts_with(&root) && home != root {
                let _ = std::fs::remove_dir_all(&home);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use pi_agent::StreamFn;
    use pi_ai::auth::ApiKeyCredential;
    use pi_ai::{AssistantMessageEvent, Context, Model, StopReason, StreamOptions, error_stream, event_channel};
    use serde_json::json;

    use super::*;
    use crate::agent_session::auth::{auth_stream_fn, request_auth};
    use crate::agent_session::model_runtime::ModelRuntimeOptions;
    use crate::settings::SettingsManager;

    fn key(key: &str) -> Credential {
        Credential::ApiKey(ApiKeyCredential { key: Some(key.into()), env: None })
    }

    #[tokio::test]
    async fn login_priorities_survive_reopen_and_keep_the_legacy_slot() {
        let dir = tempfile::tempdir().unwrap();
        let create = || ModelRuntime::create(ModelRuntimeOptions::for_agent_dir(dir.path()));
        let runtime = create().await;
        let cancel = CancellationToken::new();
        let provider = "opencode-go";
        for value in ["first-test-key", "second-test-key", "first-test-key"] {
            runtime.store_additional_login(provider, &key(value), &cancel).await.unwrap();
        }
        let accounts = runtime.login_account_list(provider, AuthType::ApiKey).await.unwrap();
        assert_eq!(accounts.len(), 2);
        assert_eq!(
            accounts.iter().map(|account| account.label.as_str()).collect::<Vec<_>>(),
            ["API key (1x)", "API key (2x)"]
        );
        assert_eq!(accounts[0].id, provider);
        assert!(!accounts.iter().any(|account| account.label.contains("test-key")));
        let second_id = accounts[1].id.clone();
        runtime.move_login_account(provider, AuthType::ApiKey, &second_id, -1).await.unwrap();
        let reopened = create().await;
        assert_eq!(reopened.login_accounts.candidates(provider), [second_id.as_str(), provider]);
        let reordered = reopened.login_account_list(provider, AuthType::ApiKey).await.unwrap();
        assert_eq!(reordered[0].label, "API key (2x)");
        assert_eq!(reopened.credential_store().read(provider).await.unwrap(), Some(key("first-test-key")));
        reopened.logout(provider).await.unwrap();
        assert_eq!(create().await.login_accounts.candidates(provider), [second_id]);
    }

    #[tokio::test]
    async fn reconnect_replaces_only_the_selected_login() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = ModelRuntime::create(ModelRuntimeOptions::for_agent_dir(dir.path())).await;
        let cancel = CancellationToken::new();
        let provider = "opencode-go";
        runtime.store_additional_login(provider, &key("old-primary"), &cancel).await.unwrap();
        runtime.store_additional_login(provider, &key("old-secondary"), &cancel).await.unwrap();
        let before = runtime.login_accounts.candidates(provider);
        runtime.replace_login_account(provider, &before[1], &key("replacement"), &cancel).await.unwrap();
        assert_eq!(runtime.login_accounts.candidates(provider), before);
        assert_eq!(runtime.credential_store().read(&before[0]).await.unwrap(), Some(key("old-primary")));
        assert_eq!(runtime.credential_store().read(&before[1]).await.unwrap(), Some(key("replacement")));
        assert!(runtime.replace_login_account(provider, "missing", &key("not-added"), &cancel).await.is_err());
    }

    #[tokio::test]
    async fn login_oauth_identities_and_provider_headers_follow_priority() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = ModelRuntime::create(ModelRuntimeOptions::for_agent_dir(dir.path())).await;
        let cancel = CancellationToken::new();
        let provider = "openai-codex";
        for member in ["first", "second"] {
            let payload = json!({
                "sub": member,
                "https://api.openai.com/auth": {"chatgpt_account_id": "example-workspace"},
                "https://api.openai.com/profile": {"email": format!("{member}@example.test")}
            });
            let credential = Credential::OAuth(OAuthCredential {
                access: format!("header.{}.signature", URL_SAFE_NO_PAD.encode(payload.to_string())),
                refresh: format!("test-refresh-{member}"),
                expires: i64::MAX,
                extra: serde_json::from_value(json!({"accountId": "example-workspace"})).unwrap(),
            });
            runtime.store_additional_login(provider, &credential, &cancel).await.unwrap();
        }
        let accounts = runtime.login_account_list(provider, AuthType::OAuth).await.unwrap();
        assert_eq!(
            accounts.iter().map(|account| account.label.as_str()).collect::<Vec<_>>(),
            ["first@example.test", "second@example.test"]
        );
        runtime.move_login_account(provider, AuthType::OAuth, &accounts[1].id, -1).await.unwrap();
        let model = Model { provider: provider.into(), api: "openai-codex-responses".into(), ..Default::default() };
        let request = request_auth(&runtime, &model).await.unwrap();
        let stored = runtime.credential_store().read_unresolved(&accounts[1].id).await.unwrap().unwrap();
        let Credential::OAuth(expected) = stored else { panic!("expected subscription credential") };
        assert_eq!(request.auth.api_key.as_deref(), Some(expected.access.as_str()));
    }

    #[tokio::test]
    async fn login_quota_failover_keeps_context_and_skips_cooling_accounts() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = Arc::new(ModelRuntime::create(ModelRuntimeOptions::for_agent_dir(dir.path())).await);
        let provider = "opencode-go";
        let cancel = CancellationToken::new();
        for value in ["primary-test-key", "backup-test-key"] {
            runtime.store_additional_login(provider, &key(value), &cancel).await.unwrap();
        }
        let calls = Arc::new(Mutex::new(Vec::new()));
        let captured = calls.clone();
        let workflow: StreamFn = Arc::new(move |model, context, options| {
            assert_eq!(model.provider, provider);
            let key = options.api_key.unwrap();
            captured.lock().unwrap().push(key.clone());
            if context.system_prompt.as_deref() == Some("Transient") {
                return error_stream(model, StopReason::Error, "Provider HTTP 429: Too many requests");
            }
            assert_eq!(context.system_prompt.as_deref(), Some("Retain this context."));
            if key.starts_with("primary") {
                return error_stream(model, StopReason::Error, "Provider HTTP 429: OpenCode Go usage limit reached");
            }
            let (sender, stream) = event_channel();
            sender.push(AssistantMessageEvent::Done {
                reason: StopReason::Stop,
                message: pi_ai::AssistantMessage {
                    stop_reason: StopReason::Stop,
                    ..pi_ai::AssistantMessage::empty(model)
                },
            });
            stream
        });
        let settings = Arc::new(SettingsManager::in_memory(json!({})));
        let stream = auth_stream_fn(runtime, settings, Some(workflow), Default::default());
        let model = Model { provider: provider.into(), ..Default::default() };
        let transient = Context { system_prompt: Some("Transient".into()), ..Default::default() };
        let error = stream(&model, &transient, StreamOptions::default()).result(&model).await;
        assert_eq!(error.stop_reason, StopReason::Error);
        assert_eq!(*calls.lock().unwrap(), ["primary-test-key"]);
        calls.lock().unwrap().clear();
        let context = Context { system_prompt: Some("Retain this context.".into()), ..Default::default() };
        for _ in 0..2 {
            let response = stream(&model, &context, StreamOptions::default()).result(&model).await;
            assert_eq!(response.stop_reason, StopReason::Stop);
        }
        assert_eq!(*calls.lock().unwrap(), ["primary-test-key", "backup-test-key", "backup-test-key"]);
    }

    #[tokio::test]
    async fn antigravity_supports_multiple_isolated_accounts_and_cleans_up_on_delete() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = ModelRuntime::create(ModelRuntimeOptions::for_agent_dir(dir.path())).await;
        let cancel = CancellationToken::new();
        let provider = "google-antigravity";

        let primary = Credential::OAuth(OAuthCredential {
            access: pi_ai::auth::oauth::ANTIGRAVITY_ACP_MARKER.into(),
            refresh: pi_ai::auth::oauth::ANTIGRAVITY_ACP_MARKER.into(),
            expires: i64::MAX,
            extra: serde_json::Map::new(),
        });
        let isolated = runtime.login_accounts.new_antigravity_home();
        std::fs::create_dir_all(&isolated).unwrap();
        std::fs::write(isolated.join("marker.txt"), "account-2").unwrap();
        let secondary = Credential::OAuth(OAuthCredential {
            access: pi_ai::auth::oauth::ANTIGRAVITY_ACP_MARKER.into(),
            refresh: pi_ai::auth::oauth::ANTIGRAVITY_ACP_MARKER.into(),
            expires: i64::MAX,
            extra: serde_json::from_value(json!({
                "geminiHome": isolated.to_string_lossy(),
                "env": { "GEMINI_HOME": isolated.to_string_lossy() }
            }))
            .unwrap(),
        });

        runtime.store_additional_login(provider, &primary, &cancel).await.unwrap();
        runtime.store_additional_login(provider, &secondary, &cancel).await.unwrap();

        let accounts = runtime.login_account_list(provider, AuthType::OAuth).await.unwrap();
        assert_eq!(accounts.len(), 2);
        assert_eq!(
            accounts.iter().map(|account| account.label.as_str()).collect::<Vec<_>>(),
            ["Account (1x)", "Account (2x)"]
        );

        let second_id = accounts[1].id.clone();
        runtime.move_login_account(provider, AuthType::OAuth, &second_id, -1).await.unwrap();
        let model = Model { provider: provider.into(), api: "antigravity-acp".into(), ..Default::default() };
        let request = request_auth(&runtime, &model).await.unwrap();
        assert_eq!(
            request.env.as_ref().and_then(|env| env.get("GEMINI_HOME")).map(String::as_str),
            Some(isolated.to_string_lossy().as_ref())
        );

        runtime.logout(&second_id).await.unwrap();
        assert!(!isolated.exists(), "isolated GEMINI_HOME directory should be removed on account delete");
        let remaining = runtime.login_account_list(provider, AuthType::OAuth).await.unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].id, provider);
    }
}
