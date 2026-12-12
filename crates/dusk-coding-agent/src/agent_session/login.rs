//! Login and logout (upstream `ModelRuntime.login`/`logout` with the interactive provider
//! options): list providers with their auth methods, run an OAuth flow or ask for an API key,
//! and store the credential.

use std::collections::{HashMap, hash_map::Entry};

use pi_ai::auth::{
    ApiKeyCredential, AuthCheck, AuthError, AuthInteraction, AuthPrompt, AuthResult, AuthType, Credential,
    LoginOptions, UpdateFn,
};
use pi_ai::env::api_key_env_vars;
use tokio_util::sync::CancellationToken;

use super::ModelRuntime;
use super::login_accounts::{account_provider, number_duplicate_labels};

/// One login option: a provider with one auth method.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoginProvider {
    pub id: String,
    pub name: String,
    pub auth_type: AuthType,
    /// Selector label of an OAuth login, for example "Sign in with ChatGPT".
    pub login_label: Option<String>,
    /// Whether the OAuth login is backed by a subscription.
    pub subscription: bool,
    /// How the provider is configured now, if it is.
    pub status: Option<AuthCheck>,
    /// An API key method without an interactive login: its credentials come from outside
    /// (upstream `ApiKeyAuth` without `login`).
    pub ambient: bool,
}

impl LoginProvider {
    /// "API key", "subscription", or "account".
    pub fn type_label(&self) -> &'static str {
        match self.auth_type {
            AuthType::ApiKey => "API key",
            AuthType::OAuth if self.subscription => "subscription",
            AuthType::OAuth => "account",
        }
    }
}

/// The text shown after a successful logout.
pub fn logout_message(provider: &LoginProvider) -> String {
    match provider.auth_type {
        AuthType::OAuth => format!("Logged out of {}", provider.name),
        AuthType::ApiKey => format!(
            "Removed stored API key for {}. Environment variables and models.json config are unchanged.",
            provider.name
        ),
    }
}

pub const NO_STORED_CREDENTIALS: &str = "No stored credentials to remove. /logout only removes credentials saved by /login; environment variables and models.json config are unchanged.";

impl ModelRuntime {
    fn provider_display_name(&self, id: &str) -> String {
        self.registry().provider_name(id).map_or_else(|| id.to_string(), str::to_string)
    }

    fn login_provider_ids(&self) -> Vec<String> {
        let mut ids = self.registry().providers();
        for id in pi_ai::auth::oauth::BUILTIN_OAUTH_PROVIDER_IDS {
            if !ids.iter().any(|known| known == id) {
                ids.push((*id).to_string());
            }
        }
        for id in super::model_runtime::read(&self.provider_auth).keys() {
            if !ids.contains(id) {
                ids.push(id.clone());
            }
        }
        ids
    }

    fn supports_api_key_login(&self, id: &str) -> bool {
        !api_key_env_vars(id).is_empty()
            || super::login_flows::has_custom_api_key_login(id)
            || self.registry().has_auth_config(id)
    }

    /// Login methods for completion. Availability is checked when opening the login picker.
    pub(crate) fn login_catalog(&self, auth_type: Option<AuthType>) -> Vec<LoginProvider> {
        let mut options = Vec::new();
        for id in self.login_provider_ids() {
            if !self.provider_allowed(&id) {
                continue;
            }
            let oauth = self.resolver().oauth(&id);
            let api_key = self.supports_api_key_login(&id);
            let ambient = !api_key && id != crate::llama::LLAMA_PROVIDER_ID && self.provider_auth(&id).is_some();
            if oauth.is_none() && !api_key && !ambient {
                continue;
            }
            let name = self.provider_display_name(&id);
            let subscription = oauth.as_ref().is_some_and(|oauth| oauth.is_subscription());
            if let Some(oauth) = oauth.filter(|_| auth_type != Some(AuthType::ApiKey)) {
                options.push(LoginProvider {
                    id: id.clone(),
                    name: name.clone(),
                    auth_type: AuthType::OAuth,
                    login_label: oauth.login_label().map(str::to_string),
                    subscription,
                    status: None,
                    ambient: false,
                });
            }
            if (api_key || ambient) && auth_type != Some(AuthType::OAuth) {
                options.push(LoginProvider {
                    id,
                    name,
                    auth_type: AuthType::ApiKey,
                    login_label: None,
                    subscription,
                    status: None,
                    ambient,
                });
            }
        }
        options.sort_by_cached_key(|option| option.name.to_lowercase());
        options
    }

    /// Login options with their configured status, sorted by name.
    pub async fn login_providers(&self, auth_type: Option<AuthType>) -> Vec<LoginProvider> {
        let mut options = self.login_catalog(auth_type);
        let mut checked: HashMap<&str, Option<AuthCheck>> = HashMap::new();
        for option in &mut options {
            option.status = if self.login_accounts.has_method(&option.id, option.auth_type) {
                Some(AuthCheck { auth_type: option.auth_type, source: "stored credential".into() })
            } else {
                match checked.entry(option.id.as_str()) {
                    Entry::Occupied(status) => status.get().clone(),
                    Entry::Vacant(status) => {
                        status.insert(self.resolver().check(&option.id).await.ok().flatten()).clone()
                    }
                }
            };
        }
        options
    }

    /// Login options whose provider id or name equals `reference`, ignoring case.
    pub async fn find_login_providers(&self, reference: &str) -> Vec<LoginProvider> {
        let reference = reference.trim().to_lowercase();
        if reference.is_empty() {
            return Vec::new();
        }
        let options = self.login_providers(None).await;
        options
            .into_iter()
            .filter(|option| option.id.to_lowercase() == reference || option.name.to_lowercase() == reference)
            .collect()
    }

    /// Providers with a credential saved by `/login`, sorted by name.
    pub async fn logout_providers(&self) -> AuthResult<Vec<LoginProvider>> {
        let stored = self.credential_store().list().await?;
        let mut options = Vec::with_capacity(stored.len());
        for info in stored {
            let base = account_provider(&info.provider_id).unwrap_or(&info.provider_id);
            let subscription = self.resolver().oauth(base).is_some_and(|oauth| oauth.is_subscription());
            let mut name = self.provider_display_name(base);
            if base != info.provider_id || self.login_accounts.has_additional(base) {
                let label = self.login_account_label(&info.provider_id, info.auth_type).await?;
                name.push_str(&format!(" · {label}"));
            }
            options.push(LoginProvider {
                name,
                status: Some(AuthCheck { auth_type: info.auth_type, source: "stored credential".to_string() }),
                id: info.provider_id,
                auth_type: info.auth_type,
                login_label: None,
                subscription,
                ambient: false,
            });
        }
        let labels = number_duplicate_labels(
            options.iter_mut().map(|option| (option.id.as_str(), std::mem::take(&mut option.name))),
        );
        for (option, label) in options.iter_mut().zip(labels) {
            option.name = label;
        }
        options.sort_by_cached_key(|option| option.name.to_lowercase());
        Ok(options)
    }

    /// Run the provider's OAuth flow or ask for an API key, then store the credential.
    pub async fn login(
        &self,
        provider: &str,
        auth_type: AuthType,
        interaction: &dyn AuthInteraction,
        options: &LoginOptions,
        cancel: CancellationToken,
    ) -> AuthResult<Credential> {
        let credential = self.acquire_login(provider, auth_type, interaction, options, &cancel).await?;
        self.store_login(provider, credential, &cancel).await
    }

    pub(crate) async fn login_additional(
        &self,
        provider: &str,
        auth_type: AuthType,
        interaction: &dyn AuthInteraction,
        options: &LoginOptions,
        cancel: CancellationToken,
    ) -> AuthResult<Credential> {
        let mut options = options.clone();
        let created_home = if provider == "google-antigravity"
            && auth_type == AuthType::OAuth
            && options.account_home.is_none()
            && self.login_accounts.has_method(provider, AuthType::OAuth)
        {
            let home = self.login_accounts.new_antigravity_home();
            options.account_home = Some(home.clone());
            options.force_reauth = true;
            Some(home)
        } else {
            None
        };
        let credential = match self.acquire_login(provider, auth_type, interaction, &options, &cancel).await {
            Ok(credential) => credential,
            Err(error) => {
                if let Some(home) = created_home {
                    let _ = std::fs::remove_dir_all(&home);
                }
                return Err(error);
            }
        };
        if let Err(error) = self.store_additional_login(provider, &credential, &cancel).await {
            if let Some(home) = created_home {
                let _ = std::fs::remove_dir_all(&home);
            }
            return Err(error);
        }
        self.refresh_configured_providers().await;
        Ok(credential)
    }

    pub(crate) async fn reconnect_login(
        &self,
        provider: &str,
        account: &str,
        auth_type: AuthType,
        interaction: &dyn AuthInteraction,
        options: &LoginOptions,
        cancel: CancellationToken,
    ) -> AuthResult<Credential> {
        let mut options = options.clone();
        options.force_reauth = true;
        if provider == "google-antigravity"
            && auth_type == AuthType::OAuth
            && options.account_home.is_none()
            && let Ok(Some(Credential::OAuth(existing))) = self.credential_store().read_unresolved(account).await
            && let Some(home) = existing.extra_str("geminiHome")
        {
            options.account_home = Some(std::path::PathBuf::from(home));
        }
        let credential = self.acquire_login(provider, auth_type, interaction, &options, &cancel).await?;
        self.replace_login_account(provider, account, &credential, &cancel).await?;
        self.refresh_configured_providers().await;
        Ok(credential)
    }

    async fn acquire_login(
        &self,
        provider: &str,
        auth_type: AuthType,
        interaction: &dyn AuthInteraction,
        options: &LoginOptions,
        cancel: &CancellationToken,
    ) -> AuthResult<Credential> {
        if cancel.is_cancelled() {
            return Err(AuthError::Cancelled);
        }
        let name = self.provider_display_name(provider);
        let credential = match auth_type {
            AuthType::OAuth => {
                let oauth = self
                    .resolver()
                    .oauth(provider)
                    .ok_or_else(|| AuthError::other(format!("{name} does not support oauth login")))?;
                let login = oauth.login(interaction, options, cancel.clone());
                let credential = tokio::select! {
                    result = login => result?,
                    () = cancel.cancelled() => return Err(AuthError::Cancelled),
                };
                Credential::OAuth(credential)
            }
            AuthType::ApiKey => {
                if !self.supports_api_key_login(provider) {
                    return Err(AuthError::other(format!("{name} does not support api_key login")));
                }
                if let Some(credential) =
                    super::login_flows::custom_api_key_login(provider, interaction, cancel).await?
                {
                    return Ok(Credential::ApiKey(credential));
                }
                let prompt = AuthPrompt::Secret { message: format!("Enter {name} API key"), placeholder: None };
                let key = interaction.prompt(prompt, cancel.clone()).await?;
                let key = key.trim().to_string();
                if key.is_empty() {
                    return Err(AuthError::other("API key cannot be empty"));
                }
                Credential::ApiKey(ApiKeyCredential { key: Some(key), env: None })
            }
        };
        Ok(credential)
    }

    async fn store_login(
        &self,
        provider: &str,
        credential: Credential,
        cancel: &CancellationToken,
    ) -> AuthResult<Credential> {
        if cancel.is_cancelled() {
            return Err(AuthError::Cancelled);
        }
        let stored = credential.clone();
        let update: UpdateFn = Box::new(move |_| Box::pin(async move { Ok(Some(stored)) }));
        self.credential_store().update(provider, update).await?;
        self.usage().invalidate_login(provider);
        let _ = self.reload_login_accounts().await;
        self.refresh_configured_providers().await;
        Ok(credential)
    }

    /// Remove the stored credential of `provider`.
    pub async fn logout(&self, provider: &str) -> AuthResult<()> {
        self.delete_login_account(provider).await?;
        self.refresh_configured_providers().await;
        Ok(())
    }
}
