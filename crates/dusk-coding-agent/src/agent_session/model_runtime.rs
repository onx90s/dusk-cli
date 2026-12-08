//! The model catalog plus credentials (upstream `ModelRuntime`): which models exist, which
//! providers have usable auth, runtime API keys, and request auth resolution.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock, RwLockReadGuard, RwLockWriteGuard};

use pi_ai::auth::{
    AuthResolver, Credential, CredentialStore, FileCredentialStore, OAuthAuth, OAuthLookup, RuntimeCredentialStore,
};
use pi_ai::env::{EnvLookup, ProcessEnv};
use pi_ai::{Model, ModelRegistry};

use super::runtime_catalog::{CatalogState, OfflineRefreshes, ProviderAuth};
use super::runtime_virtual::RegisteredVirtualModel;
use crate::config::{auth_path, models_path};
use crate::model_resolver::ModelCatalog;

/// Where a model runtime loads models and credentials from.
#[derive(Clone)]
pub struct ModelRuntimeOptions {
    pub models_path: PathBuf,
    /// Credential store in place of `<agent dir>/auth.json`.
    pub credentials: Arc<dyn CredentialStore>,
    /// OAuth providers by id for token refresh; `None` disables OAuth refresh.
    pub oauth: Option<OAuthLookup>,
    /// Environment that credential resolution reads, such as provider key variables.
    pub credential_env: Arc<dyn EnvLookup>,
}

impl ModelRuntimeOptions {
    /// `models.json` and `auth.json` in `agent_dir`, with the built-in OAuth providers.
    pub fn for_agent_dir(agent_dir: &Path) -> Self {
        Self {
            models_path: models_path(agent_dir),
            credentials: Arc::new(FileCredentialStore::new(auth_path(agent_dir))),
            oauth: Some(Arc::new(pi_ai::auth::oauth::builtin_oauth)),
            credential_env: Arc::new(ProcessEnv),
        }
    }
}

pub struct ModelRuntime {
    registry: RwLock<ModelRegistry>,
    disabled_providers: RwLock<HashSet<String>>,
    provider_filter: RwLock<Option<HashSet<String>>>,
    resolver: Arc<AuthResolver>,
    runtime_store: Arc<RuntimeCredentialStore>,
    models_path: PathBuf,
    load_error: Option<String>,
    /// Providers with usable auth at the last check.
    pub(super) configured: RwLock<HashSet<String>>,
    pub(super) virtual_models: RwLock<BTreeMap<(String, String), RegisteredVirtualModel>>,
    pub(super) catalogs: RwLock<CatalogState>,
    pub(super) provider_auth: RwLock<HashMap<String, Arc<dyn ProviderAuth>>>,
    /// `pi.registerProvider` configs by provider id, applied over `models.json`.
    pub(super) extension_providers: RwLock<BTreeMap<String, serde_json::Value>>,
    pub(super) extension_oauth: Arc<RwLock<HashMap<String, Arc<dyn OAuthAuth>>>>,
    /// Extension providers registered with `oauth: { builtin }`, by id: the provider they log in to.
    pub(super) account_bases: RwLock<HashMap<String, String>>,
    pub(super) login_accounts: super::login_accounts::LoginAccounts,
    /// The core OAuth flows by provider id, without the extension ones.
    pub(super) builtin_oauth: OAuthLookup,
    /// `refreshModels`, `oauth.modifyModels`, `images`, and `classifiers` of extension providers.
    pub(super) extension_hooks: RwLock<HashMap<String, super::runtime_extension_ops::ExtensionHookState>>,
    pub(super) offline_refreshes: OfflineRefreshes,
    usage: pi_ai::usage::UsageService,
}

pub(super) fn read<T>(lock: &RwLock<T>) -> RwLockReadGuard<'_, T> {
    lock.read().unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub(super) fn write<T>(lock: &RwLock<T>) -> RwLockWriteGuard<'_, T> {
    lock.write().unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl ModelRuntime {
    /// Load `models.json` (errors are kept as [`Self::load_error`]) and find configured providers.
    pub async fn create(options: ModelRuntimeOptions) -> Self {
        let (mut registry, error) = ModelRegistry::load_lenient(&options.models_path);
        let agent_dir = options.models_path.parent().unwrap_or_else(|| Path::new("."));
        let disabled: HashSet<String> = crate::settings::disabled_providers(agent_dir).into_iter().collect();
        registry.retain_models(|model| {
            !crate::onx_defaults::is_excluded_provider(&model.provider) && !disabled.contains(&model.provider)
        });
        let runtime_store = Arc::new(RuntimeCredentialStore::new(options.credentials));
        let builtin = options.oauth.unwrap_or_else(|| Arc::new(|_: &str| None));
        let extension_oauth: Arc<RwLock<HashMap<String, Arc<dyn OAuthAuth>>>> = Arc::default();
        let registered = extension_oauth.clone();
        let builtin_oauth = builtin.clone();
        let oauth: OAuthLookup =
            Arc::new(move |provider: &str| read(&registered).get(provider).cloned().or_else(|| builtin(provider)));
        let resolver = Arc::new(AuthResolver::new(runtime_store.clone(), oauth).with_env(options.credential_env));
        resolver.set_provider_configs(registry.auth_configs());
        let usage = pi_ai::usage::UsageService::new(resolver.clone());
        let login_accounts = super::login_accounts::LoginAccounts::new(agent_dir);
        let runtime = Self {
            registry: RwLock::new(registry),
            disabled_providers: RwLock::new(disabled),
            provider_filter: RwLock::new(None),
            resolver,
            runtime_store,
            models_path: options.models_path,
            load_error: error.map(|error| error.to_string()),
            configured: RwLock::default(),
            virtual_models: RwLock::default(),
            catalogs: RwLock::default(),
            provider_auth: RwLock::default(),
            extension_providers: RwLock::default(),
            extension_oauth,
            account_bases: RwLock::default(),
            login_accounts,
            builtin_oauth,
            extension_hooks: RwLock::default(),
            offline_refreshes: OfflineRefreshes::default(),
            usage,
        };
        let _ = runtime.reload_login_accounts().await;
        runtime.refresh_configured_providers().await;
        runtime
    }

    /// The models.json error found at load time, if any.
    pub fn load_error(&self) -> Option<&str> {
        self.load_error.as_deref()
    }

    /// Apply global provider exclusions. Credentials and cached catalogs are left intact.
    pub fn set_disabled_providers(&self, providers: Vec<String>) {
        let providers = providers.into_iter().collect();
        {
            let mut disabled = write(&self.disabled_providers);
            if *disabled == providers {
                return;
            }
            *disabled = providers;
        }
        self.rebuild_registry();
    }

    pub(super) fn is_provider_disabled(&self, provider: &str) -> bool {
        crate::onx_defaults::is_excluded_provider(provider) || read(&self.disabled_providers).contains(provider)
    }

    pub(super) fn filter_disabled_providers(&self, registry: &mut ModelRegistry) {
        let disabled = read(&self.disabled_providers);
        registry.retain_models(|model| {
            !crate::onx_defaults::is_excluded_provider(&model.provider) && !disabled.contains(&model.provider)
        });
    }

    /// Restrict the CLI catalog to one provider.
    pub async fn restrict_to_provider(&self, provider: &str) {
        self.restrict_to_providers(&[provider]).await;
    }

    pub async fn restrict_to_providers(&self, providers: &[&str]) {
        let allowed = providers.iter().map(|provider| (*provider).to_string()).collect();
        {
            let mut filter = write(&self.provider_filter);
            if filter.as_ref() == Some(&allowed) {
                return;
            }
            *filter = Some(allowed);
        }
        self.rebuild_registry();
        self.refresh_configured_providers().await;
    }

    pub(super) fn provider_allowed(&self, provider: &str) -> bool {
        if provider == super::orchestrator::PROVIDER {
            return true;
        }
        !crate::onx_defaults::is_excluded_provider(provider)
            && read(&self.provider_filter).as_ref().is_none_or(|allowed| allowed.contains(provider))
    }

    pub(super) fn filter_allowed_provider(&self, registry: &mut ModelRegistry) {
        let allowed = read(&self.provider_filter);
        registry.retain_providers(|candidate| {
            candidate == super::orchestrator::PROVIDER
                || (!crate::onx_defaults::is_excluded_provider(candidate)
                    && allowed.as_ref().is_none_or(|allowed| allowed.contains(candidate)))
        });
    }

    /// Provider ids and display names before global exclusions.
    pub fn all_providers(&self) -> Vec<(String, String)> {
        let mut registry = self.base_registry();
        self.apply_extension_providers(&mut registry);
        for model in self.virtual_models() {
            registry.upsert(model);
        }
        self.filter_allowed_provider(&mut registry);
        let mut providers: Vec<_> = registry
            .providers()
            .into_iter()
            .map(|id| {
                let name = registry.provider_name(&id).unwrap_or(&id).to_string();
                (id, name)
            })
            .collect();
        providers.sort_by(|left, right| left.0.cmp(&right.0));
        providers
    }

    pub fn models_path(&self) -> &Path {
        &self.models_path
    }

    pub fn registry(&self) -> RwLockReadGuard<'_, ModelRegistry> {
        read(&self.registry)
    }

    pub(super) fn registry_mut(&self) -> RwLockWriteGuard<'_, ModelRegistry> {
        write(&self.registry)
    }

    /// Providers with usable auth at the last check, plus providers of only virtual models.
    pub(super) fn configured_providers(&self) -> HashSet<String> {
        let mut configured = read(&self.configured).clone();
        configured.extend(self.virtual_only_providers());
        configured
    }

    pub fn resolver(&self) -> &Arc<AuthResolver> {
        &self.resolver
    }

    /// The persistent credential store (`auth.json`), without runtime keys.
    /// Subscription usage of the logged-in providers, cached per provider.
    pub fn usage(&self) -> &pi_ai::usage::UsageService {
        &self.usage
    }

    pub fn credential_store(&self) -> Arc<dyn CredentialStore> {
        self.runtime_store.inner().clone()
    }

    pub fn get_model(&self, provider: &str, id: &str) -> Option<Model> {
        self.registry().find(provider, id).cloned()
    }

    pub fn all_models(&self) -> Vec<Model> {
        self.registry().models().into_iter().cloned().collect()
    }

    /// Models whose provider has configured auth.
    pub fn available_models(&self) -> Vec<Model> {
        self.registry().available_models().into_iter().cloned().collect()
    }

    pub(crate) fn available_provider_count(&self) -> usize {
        self.registry()
            .available_models()
            .into_iter()
            .map(|model| model.provider.as_str())
            .collect::<HashSet<_>>()
            .len()
    }

    /// Whether auth for `provider` was found at the last refresh (no token refresh, no commands).
    pub fn has_configured_auth(&self, provider: &str) -> bool {
        self.registry().has_api_key(provider)
    }

    /// Check auth now, without refreshing OAuth tokens.
    pub async fn check_auth(&self, provider: &str) -> bool {
        if let Some(auth) = self.provider_auth(provider) {
            let stored = self.resolver.store().read_for_check(provider).await.ok().flatten();
            return auth.check(stored.as_ref()).await;
        }
        if self.virtual_only_providers().contains(provider) {
            return true;
        }
        self.login_accounts.has_additional(provider) || matches!(self.resolver.check(provider).await, Ok(Some(_)))
    }

    /// Whether `provider` uses a stored OAuth credential.
    pub async fn is_using_oauth(&self, provider: &str) -> bool {
        if !self.has_runtime_api_key(provider)
            && let Some(account) = self.login_accounts.first(provider)
        {
            return account.auth_type == pi_ai::auth::AuthType::OAuth;
        }
        matches!(self.resolver.store().read_for_check(provider).await, Ok(Some(Credential::OAuth(_))))
    }

    /// Recompute which providers have usable auth.
    pub async fn refresh_configured_providers(&self) {
        let providers = self.registry().providers();
        let mut configured = HashSet::new();
        for provider in providers {
            if self.check_auth(&provider).await {
                configured.insert(provider);
            }
        }
        *write(&self.configured) = configured;
        let configured = self.configured_providers();
        self.registry_mut().set_configured_providers(configured);
    }

    /// A key for this process only (`--api-key`), never written to disk.
    pub fn set_runtime_api_key(&self, provider: &str, key: &str) {
        self.runtime_store.set_runtime_api_key(provider, key);
        write(&self.configured).insert(provider.to_string());
        let configured = self.configured_providers();
        self.registry_mut().set_configured_providers(configured);
    }

    /// Drops a [`Self::set_runtime_api_key`] key and rechecks which providers have auth.
    pub async fn remove_runtime_api_key(&self, provider: &str) {
        self.runtime_store.remove_runtime_api_key(provider);
        self.refresh_configured_providers().await;
    }

    pub fn has_runtime_api_key(&self, provider: &str) -> bool {
        self.runtime_store.has_runtime_api_key(provider)
    }

    /// Stored and runtime credentials, without their secrets.
    pub async fn list_credentials(&self) -> pi_ai::auth::AuthResult<Vec<pi_ai::auth::CredentialInfo>> {
        self.runtime_store.list().await
    }

    /// The API key a request to `provider` would use now, refreshing OAuth tokens if needed.
    pub async fn api_key_for(&self, provider: &str) -> Option<String> {
        let accounts = super::auth::request_accounts(self, provider, None).ok()?;
        let resolved = self.resolver.resolve_login_account(accounts.first()?, provider, "").await.ok().flatten();
        resolved.and_then(|resolved| resolved.auth.api_key)
    }
}

impl ModelCatalog for ModelRuntime {
    fn all_chat_models(&self) -> Vec<Model> {
        self.all_models()
    }

    fn has_configured_auth(&self, provider: &str) -> bool {
        ModelRuntime::has_configured_auth(self, provider)
    }

    fn find_model(&self, provider: &str, id: &str) -> Option<Model> {
        self.get_model(provider, id)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use pi_ai::auth::InMemoryCredentialStore;
    use serde_json::json;

    use super::*;

    #[tokio::test]
    async fn provider_restriction_survives_registry_rebuilds() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("models.json");
        std::fs::write(
            &path,
            json!({"providers":{
                "opencode":{"models":[{"id":"zen","name":"Zen","api":"openai-completions",
                    "baseUrl":"https://example.com/zen","contextWindow":1000,"maxTokens":100}]},
                "opencode-go":{"models":[{"id":"go","name":"Go","api":"openai-completions",
                    "baseUrl":"https://example.com/go","contextWindow":1000,"maxTokens":100}]}
            }})
            .to_string(),
        )
        .unwrap();
        let runtime = ModelRuntime::create(ModelRuntimeOptions {
            models_path: path,
            credentials: Arc::new(InMemoryCredentialStore::new(Default::default())),
            oauth: None,
            credential_env: Arc::new(|_: &str| None::<String>),
        })
        .await;
        runtime.restrict_to_provider("opencode-go").await;
        runtime.rebuild_registry();
        assert!(runtime.all_models().iter().all(|model| model.provider == "opencode-go"));
        assert!(runtime.get_model("opencode", "zen").is_none());
        assert!(runtime.get_model("opencode-go", "go").is_some());
        assert_eq!(runtime.all_providers().into_iter().map(|(id, _)| id).collect::<Vec<_>>(), ["opencode-go"]);
    }
}
