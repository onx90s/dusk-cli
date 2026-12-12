//! Google Antigravity login through the installed Antigravity ACP server, which runs the Google
//! sign-in and keeps the credential. pi stores only a marker that the login happened.

use async_trait::async_trait;
use serde_json::Map;
use tokio_util::sync::CancellationToken;

use super::http::now_ms;
use super::interact;
use crate::auth::{
    AuthError, AuthEvent, AuthInteraction, AuthResult, LoginOptions, ModelAuth, OAuthAuth, OAuthCredential,
};
use crate::providers::antigravity_acp as acp;

/// The request key of an Antigravity login; the server holds the real credential.
pub const ANTIGRAVITY_ACP_MARKER: &str = "antigravity-acp";
const MARKER_LIFETIME_MS: i64 = 365 * 24 * 3600 * 1000;

#[derive(Default)]
pub struct AntigravityAcpOAuth;

/// Asks to install Google's official Antigravity CLI (`agy`), then installs it.
async fn offer_install(interaction: &dyn AuthInteraction, cancel: &CancellationToken) -> AuthResult<()> {
    let Some(platform) = acp::install_platform() else {
        return Err(AuthError::other("Google publishes no Antigravity CLI build for this platform"));
    };
    let message = format!("Dusk needs Google's official Antigravity CLI (agy). Install latest release for {platform}?");
    let choice =
        interact::select(interaction, &message, &[("install", "Install"), ("cancel", "Cancel")], cancel).await?;
    if choice != "install" {
        return Err(AuthError::other(acp::NOT_INSTALLED));
    }
    let progress = |message: String| interaction.notify(AuthEvent::Progress { message });
    let dir = acp::install_dir().map_err(AuthError::Other)?;
    let path = acp::install_agy(&dir, platform, &progress, cancel).await.map_err(AuthError::Other)?;
    progress(format!("Installed Antigravity CLI (agy) at {}", path.display()));
    Ok(())
}

fn marker_with_extra(extra: Map<String, serde_json::Value>) -> OAuthCredential {
    let access = ANTIGRAVITY_ACP_MARKER.to_string();
    OAuthCredential { refresh: access.clone(), access, expires: now_ms() + MARKER_LIFETIME_MS, extra }
}

fn marker_for_home(gemini_home: Option<&std::path::Path>, email: Option<String>) -> OAuthCredential {
    let mut extra = Map::new();
    if let Some(home) = gemini_home {
        let value = home.to_string_lossy().into_owned();
        extra.insert("geminiHome".into(), serde_json::Value::String(value.clone()));
        extra.insert("env".into(), serde_json::json!({ "GEMINI_HOME": value }));
    }
    if let Some(email) = email.filter(|email| !email.trim().is_empty()) {
        extra.insert("email".into(), serde_json::Value::String(email));
    }
    marker_with_extra(extra)
}

#[async_trait]
impl OAuthAuth for AntigravityAcpOAuth {
    fn name(&self) -> &str {
        "Google Antigravity"
    }

    fn is_subscription(&self) -> bool {
        true
    }

    fn login_label(&self) -> Option<&str> {
        Some("Sign in with Google (Antigravity ACP)")
    }

    async fn login(
        &self,
        interaction: &dyn AuthInteraction,
        options: &LoginOptions,
        cancel: CancellationToken,
    ) -> AuthResult<OAuthCredential> {
        if !acp::installed() {
            offer_install(interaction, &cancel).await?;
        }
        let gemini_home = options.account_home.as_deref();
        if let Some(home) = gemini_home {
            std::fs::create_dir_all(home)
                .map_err(|error| AuthError::Storage(format!("Cannot create Antigravity account dir: {error}")))?;
        }
        interaction.notify(AuthEvent::Progress { message: "Signing in to Google Antigravity".into() });
        match acp::login(interaction, &cancel, gemini_home, options.force_reauth).await {
            Ok(email) => Ok(marker_for_home(gemini_home, email)),
            Err(_) if cancel.is_cancelled() => Err(AuthError::Cancelled),
            Err(error) => Err(AuthError::Other(error)),
        }
    }

    async fn refresh(&self, credential: &OAuthCredential, _cancel: CancellationToken) -> AuthResult<OAuthCredential> {
        Ok(marker_with_extra(credential.extra.clone()))
    }

    fn to_auth(&self, credential: &OAuthCredential) -> ModelAuth {
        ModelAuth { api_key: Some(credential.access.clone()), ..ModelAuth::default() }
    }
}
