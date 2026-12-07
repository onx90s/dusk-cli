//! OpenCode Go allowance meters from the provider's documented usage endpoint.

use super::time::{iso_from_unix, ms_from_value};
use super::{UsageError, UsageErrorKind, UsageWindow, json_response, number};
use crate::auth::AuthResolver;

pub(super) const PROVIDER: &str = "opencode-go";
pub(super) const URL: &str = "https://opencode.ai/inference/go/v1/usage";

pub(super) async fn fetch(resolver: &AuthResolver, login: &str, url: &str) -> Result<Vec<UsageWindow>, UsageError> {
    let configured = resolver.resolve_login_account(login, PROVIDER, "").await.map_err(|error| {
        UsageError::new(UsageErrorKind::Login, format!("Cannot resolve the OpenCode Go API key: {error}"))
    })?;
    let key = configured.and_then(|resolved| resolved.auth.api_key);
    let key = key.as_deref().map(str::trim).filter(|key| !key.is_empty()).ok_or_else(|| {
        UsageError::new(
            UsageErrorKind::Login,
            "No OpenCode Go API key found. Set OPENCODE_API_KEY in your environment.",
        )
    })?;
    let request = crate::http::no_redirect_client().get(url).bearer_auth(key).header("accept", "application/json");
    let body = json_response(request, PROVIDER).await?;
    let windows: Vec<_> =
        [("rolling", "5h", Some(300)), ("weekly", "Weekly", Some(10_080)), ("monthly", "Monthly", None)]
            .into_iter()
            .filter_map(|(id, label, minutes)| {
                let meter = &body["usage"][id];
                let percent = number(&meter["percent"])?;
                let ms = ms_from_value(&meter["resetsAt"]);
                let reset = ms.map(|ms| iso_from_unix(ms.div_euclid(1000)));
                Some(
                    UsageWindow::new(label, percent, reset, minutes)
                        .with_id(id)
                        .with_seconds(minutes.map(|minutes| minutes * 60))
                        .with_reset_ms(ms),
                )
            })
            .collect();
    if windows.is_empty() {
        return Err("The OpenCode Go usage response contained no allowance meters".into());
    }
    Ok(windows)
}
