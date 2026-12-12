//! Direct, zero-ACP operations against Google's official Antigravity CLI (`agy`):
//! driver selection (`acp` vs `stream-json`), `agy login`, `agy models`, and `agy usage --json`.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::ccpa_proxy;
use super::process::{BinaryKind, apply_account_env};
use super::runtime::OfferedModel;
use super::usage::AntigravityUsage;
use crate::auth::oauth::interact;
use crate::auth::{AuthEvent, AuthInteraction, AuthPrompt};
use crate::usage::{UsageCredits, UsageWindow, iso_from_unix, unix_from_iso};

const STATUS_TIMEOUT: Duration = Duration::from_secs(15);
const COMMAND_TIMEOUT: Duration = Duration::from_secs(30);
const LOGIN_TIMEOUT: Duration = Duration::from_secs(330);
const SIGN_IN_INSTRUCTIONS: &str = "Open this link to sign in with Google.";
const CODE_MESSAGE: &str = "Paste the authorization code (or redirect URL) from the browser:";

/// Execution engine for the built-in `google-antigravity` provider when the official `agy` CLI is available.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Driver {
    /// Built-in `agy acp` (or legacy ACP server): full `pi-bridge`, `enabledTools: []`,
    /// native images/audio, live model/effort/mode selectors, and cooperative cancellation.
    Acp,
    /// Persistent `agy --input-format stream-json --output-format stream-json` headless RPC:
    /// zero ACP, with `--conversation` resume and loopback MCP config via `--add-dir`.
    StreamJson,
}

/// Active driver selected by `PI_ANTIGRAVITY_DRIVER` (`acp` by default; `stream-json` / `cli` / `headless` for zero-ACP).
pub fn driver() -> Driver {
    parse_driver(std::env::var("PI_ANTIGRAVITY_DRIVER").ok().as_deref())
}

pub(crate) fn parse_driver(value: Option<&str>) -> Driver {
    match value.map(str::trim).unwrap_or_default().to_ascii_lowercase().as_str() {
        "stream-json" | "stream_json" | "cli" | "headless" => Driver::StreamJson,
        _ => Driver::Acp,
    }
}

pub(crate) enum CliLoginOutcome {
    Authenticated {
        email: Option<String>,
    },
    /// Older `agy` build without the `agy login` subcommand; caller should fall back to ACP `authenticate`.
    Unsupported,
    Failed(String),
}

/// Extracts an email address from `agy login --status` output such as
/// `Signed in as user@example.com (Google OAuth).`.
pub(crate) fn parse_login_email(status: &str) -> Option<String> {
    status
        .split_whitespace()
        .map(|token| {
            token.trim_matches(|c: char| matches!(c, '(' | ')' | '<' | '>' | '"' | '\'' | ',' | '.' | ':' | ';'))
        })
        .find(|token| {
            let Some((local, domain)) = token.split_once('@') else { return false };
            !local.is_empty()
                && !domain.is_empty()
                && domain.contains('.')
                && !domain.contains('@')
                && token.len() <= 100
                && token.bytes().all(|byte| byte.is_ascii_graphic())
        })
        .map(str::to_string)
}

/// Returns the status line when `agy login --status` reports an active session (exit code 0).
pub(crate) async fn login_status(binary: &Path, gemini_home: Option<&Path>) -> Option<String> {
    let mut command = Command::new(binary);
    command
        .args(["login", "--status"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    apply_account_env(&mut command, BinaryKind::AgyCli, gemini_home);
    let output = tokio::time::timeout(STATUS_TIMEOUT, command.output()).await.ok()?.ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
    Some(if text.is_empty() { String::from_utf8_lossy(&output.stderr).trim().to_string() } else { text })
}

fn first_https_url(line: &str) -> Option<String> {
    line.split_whitespace()
        .map(|token| token.trim_matches(|c: char| matches!(c, '"' | '\'' | '(' | ')' | '<' | '>' | ',' | '.')))
        .find(|token| token.starts_with("https://"))
        .map(str::to_string)
}

/// Accepts either a raw OAuth authorization code or a full redirect URL containing `?code=...`.
pub(crate) fn extract_auth_code(pasted: &str) -> String {
    let trimmed = pasted.trim();
    if let Ok(url) = reqwest::Url::parse(trimmed)
        && let Some((_, code)) = url.query_pairs().find(|(key, _)| key == "code")
    {
        return code.into_owned();
    }
    if let Some((_, query)) = trimmed.split_once('?') {
        let query = query.split('#').next().unwrap_or(query);
        for pair in query.split('&') {
            if let Some(code) = pair.strip_prefix("code=") {
                return code.to_string();
            }
        }
    }
    trimmed.to_string()
}

/// Authenticates directly through `agy login` without starting an ACP server.
pub(crate) async fn login(
    binary: &Path,
    gemini_home: Option<&Path>,
    force_reauth: bool,
    interaction: &dyn AuthInteraction,
    cancel: &CancellationToken,
) -> CliLoginOutcome {
    if !force_reauth && let Some(status) = login_status(binary, gemini_home).await {
        let email = parse_login_email(&status);
        let message = if status.is_empty() {
            "Using existing Antigravity CLI login".to_string()
        } else {
            format!("Using existing Antigravity CLI login ({status})")
        };
        interaction.notify(AuthEvent::Progress { message });
        return CliLoginOutcome::Authenticated { email };
    }
    let mut command = Command::new(binary);
    command
        .args(["login", "--no-browser"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    apply_account_env(&mut command, BinaryKind::AgyCli, gemini_home);
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => return CliLoginOutcome::Failed(format!("Cannot start {}: {error}", binary.display())),
    };
    let mut stdin = match child.stdin.take() {
        Some(stdin) => stdin,
        None => return CliLoginOutcome::Failed("Antigravity login has no stdin".into()),
    };
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let (lines_tx, mut lines_rx) = mpsc::unbounded_channel::<String>();
    if let Some(stdout) = stdout {
        let tx = lines_tx.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let _ = tx.send(line);
            }
        });
    }
    if let Some(stderr) = stderr {
        let tx = lines_tx.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let _ = tx.send(line);
            }
        });
    }
    drop(lines_tx);

    let mut combined = Vec::new();
    let mut prompted = false;
    let mut pipes_open = true;
    let deadline = tokio::time::Instant::now() + LOGIN_TIMEOUT;
    loop {
        tokio::select! {
            () = cancel.cancelled() => {
                let _ = child.kill().await;
                return CliLoginOutcome::Failed("Login cancelled".into());
            }
            () = tokio::time::sleep_until(deadline) => {
                let _ = child.kill().await;
                return CliLoginOutcome::Failed("Antigravity CLI login timed out".into());
            }
            line = lines_rx.recv(), if pipes_open => {
                let Some(line) = line else {
                    pipes_open = false;
                    continue;
                };
                if line.contains("unknown subcommand") || line.contains("flag provided but not defined") {
                    let _ = child.kill().await;
                    return CliLoginOutcome::Unsupported;
                }
                if !prompted && let Some(url) = first_https_url(&line) {
                    prompted = true;
                    interaction.notify(AuthEvent::AuthUrl {
                        url,
                        instructions: Some(SIGN_IN_INSTRUCTIONS.into()),
                    });
                    let prompt = AuthPrompt::ManualCode {
                        message: CODE_MESSAGE.into(),
                        placeholder: Some("Authorization code or redirect URL".into()),
                    };
                    let pasted = match interact::prompt(interaction, prompt, cancel).await {
                        Ok(value) => value,
                        Err(error) => {
                            let _ = child.kill().await;
                            return CliLoginOutcome::Failed(error.to_string());
                        }
                    };
                    let code = extract_auth_code(&pasted);
                    if let Err(error) = stdin.write_all(format!("{code}\n").as_bytes()).await {
                        let _ = child.kill().await;
                        return CliLoginOutcome::Failed(format!("Cannot send authorization code to agy: {error}"));
                    }
                    let _ = stdin.flush().await;
                } else if !line.trim().is_empty() {
                    combined.push(line);
                }
            }
            status = child.wait() => {
                while let Ok(line) = lines_rx.try_recv() {
                    if !line.trim().is_empty() {
                        combined.push(line);
                    }
                }
                return match status {
                    Ok(exit) if exit.success() => {
                        let email = login_status(binary, gemini_home).await.and_then(|s| parse_login_email(&s));
                        CliLoginOutcome::Authenticated { email }
                    }
                    Ok(exit) => {
                        let detail = combined.join(" ");
                        if detail.contains("unknown subcommand") {
                            CliLoginOutcome::Unsupported
                        } else if detail.is_empty() {
                            CliLoginOutcome::Failed(format!("agy login exited with status {exit}"))
                        } else {
                            CliLoginOutcome::Failed(format!("agy login failed: {detail}"))
                        }
                    }
                    Err(error) => CliLoginOutcome::Failed(format!("agy login failed: {error}")),
                };
            }
        }
    }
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
    for suffix in [" (Extra High)", " (Extra)", " (XHigh)", " (High)", " (Medium)", " (Low)"] {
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
        "xhigh" | "extra_high" | "extra-high" => 3,
        _ => 4,
    }
}

/// Parses the TSV output of `agy models` into grouped base models with ordered thinking levels.
pub(crate) fn parse_models_tsv(stdout: &str) -> Vec<OfferedModel> {
    let mut order: Vec<String> = Vec::new();
    let mut grouped: BTreeMap<String, (String, Vec<String>)> = BTreeMap::new();
    for line in stdout.lines() {
        let Some((raw_id, raw_name)) = line.split_once('\t') else { continue };
        let raw_id = raw_id.trim();
        if raw_id.is_empty() {
            continue;
        }
        let raw_name = raw_name.trim();
        let (base_id, effort) = split_effort_suffix(raw_id);
        let display_name = if effort.is_some() {
            strip_display_effort_suffix(if raw_name.is_empty() { base_id } else { raw_name })
        } else if raw_name.is_empty() {
            base_id.to_string()
        } else {
            raw_name.to_string()
        };
        let entry = grouped.entry(base_id.to_string()).or_insert_with(|| {
            order.push(base_id.to_string());
            (display_name, Vec::new())
        });
        if let Some(level) = effort
            && !entry.1.iter().any(|existing| existing == level)
        {
            entry.1.push(level.to_string());
        }
    }
    order
        .into_iter()
        .filter_map(|id| {
            let (name, mut levels) = grouped.remove(&id)?;
            levels.sort_by_key(|level| effort_rank(level));
            Some(OfferedModel { id, name, levels, context_window: None, max_tokens: None })
        })
        .collect()
}

/// Discovers the signed-in account's models directly via `agy models` without starting ACP.
pub(crate) async fn offered_models(binary: &Path, gemini_home: Option<&Path>) -> Result<Vec<OfferedModel>, String> {
    let mut command = Command::new(binary);
    command.arg("models").stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
    apply_account_env(&mut command, BinaryKind::AgyCli, gemini_home);
    let output = tokio::time::timeout(COMMAND_TIMEOUT, command.output())
        .await
        .map_err(|_| "agy models timed out".to_string())?
        .map_err(|error| format!("Cannot run {} models: {error}", binary.display()))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(if stderr.is_empty() {
            format!("agy models exited with status {}", output.status)
        } else {
            format!("agy models failed: {stderr}")
        });
    }
    let models = parse_models_tsv(&String::from_utf8_lossy(&output.stdout));
    if models.is_empty() {
        return Err("agy models returned no models".into());
    }
    Ok(models)
}

fn bucket_window_minutes(window: &str, name: &str) -> Option<u64> {
    match window.trim().to_ascii_lowercase().as_str() {
        "weekly" | "week" => Some(10_080),
        "daily" | "day" => Some(1_440),
        "5h" | "5-hour" | "5 hour" => Some(300),
        _ => {
            let lower = name.to_ascii_lowercase();
            if lower.contains("week") {
                Some(10_080)
            } else if lower.contains("daily") || lower.contains("day") {
                Some(1_440)
            } else if lower.contains("5 hour") || lower.contains("5-hour") || lower.contains("5h") {
                Some(300)
            } else {
                None
            }
        }
    }
}

fn clean_reset_time(raw: Option<&str>) -> Option<String> {
    let seconds = unix_from_iso(raw?.trim())?;
    (seconds > 0).then(|| iso_from_unix(seconds))
}

/// Parses the JSON output of `agy usage --json` into Dusk usage windows.
pub(crate) fn parse_usage_json(stdout: &str) -> Result<Vec<UsageWindow>, String> {
    let payload: Value =
        serde_json::from_str(stdout.trim()).map_err(|error| format!("Invalid agy usage JSON: {error}"))?;
    if payload["status"].as_str().is_some_and(|status| status != "SUCCESS") {
        let detail = payload["error"].as_str().unwrap_or("unknown error");
        return Err(format!("agy usage failed: {detail}"));
    }
    let groups = payload
        .pointer("/command/data/groups")
        .and_then(Value::as_array)
        .ok_or("agy usage JSON has no quota groups")?;
    let mut windows = Vec::new();
    for group in groups {
        let group_name = group["name"].as_str().unwrap_or_default().trim();
        let Some(buckets) = group["buckets"].as_array() else { continue };
        for bucket in buckets {
            let Some(remaining) = bucket["remaining_fraction"].as_f64() else { continue };
            let name = bucket["name"].as_str().unwrap_or_default().trim();
            let short = name.strip_suffix(" Remaining").unwrap_or(name);
            let short = short.strip_suffix(" Limit").unwrap_or(short);
            let label = if group_name.is_empty() { short.to_string() } else { format!("{group_name}: {short}") };
            let used_percent = ((1.0 - remaining) * 100.0).clamp(0.0, 100.0);
            let resets = clean_reset_time(bucket["reset_time"].as_str());
            let minutes = bucket_window_minutes(bucket["window"].as_str().unwrap_or_default(), name);
            windows.push(UsageWindow::new(label, used_percent, resets, minutes));
        }
    }
    if windows.is_empty() {
        return Err("agy usage reported no quota buckets".into());
    }
    Ok(windows)
}

/// Reads quota directly via `agy usage --json` without opening an ACP session.
pub(crate) async fn usage(binary: &Path, gemini_home: Option<&Path>) -> Result<AntigravityUsage, String> {
    let mut command = Command::new(binary);
    command
        .args(["usage", "--json"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    apply_account_env(&mut command, BinaryKind::AgyCli, gemini_home);
    let output = tokio::time::timeout(COMMAND_TIMEOUT, command.output())
        .await
        .map_err(|_| "agy usage timed out".to_string())?
        .map_err(|error| format!("Cannot run {} usage: {error}", binary.display()))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(if stderr.is_empty() {
            format!("agy usage exited with status {}", output.status)
        } else {
            format!("agy usage failed: {stderr}")
        });
    }
    let windows = parse_usage_json(&String::from_utf8_lossy(&output.stdout))?;
    let credits = ccpa_proxy::ai_credits_balance().map(|amount| UsageCredits {
        available: amount > 0,
        unlimited: false,
        balance: Some(amount.to_string()),
    });
    Ok(AntigravityUsage { windows, plan: None, credits })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_driver_env_values() {
        assert_eq!(parse_driver(None), Driver::Acp);
        assert_eq!(parse_driver(Some("")), Driver::Acp);
        assert_eq!(parse_driver(Some("acp")), Driver::Acp);
        assert_eq!(parse_driver(Some("stream-json")), Driver::StreamJson);
        assert_eq!(parse_driver(Some("STREAM_JSON")), Driver::StreamJson);
        assert_eq!(parse_driver(Some("cli")), Driver::StreamJson);
        assert_eq!(parse_driver(Some("headless")), Driver::StreamJson);
    }

    #[test]
    fn extracts_raw_code_or_redirect_url_code() {
        assert_eq!(extract_auth_code("4/0A-plain-code"), "4/0A-plain-code");
        assert_eq!(
            extract_auth_code("http://127.0.0.1:41234/?state=xyz&code=4%2F0A-from-url&scope=email"),
            "4/0A-from-url"
        );
    }

    #[test]
    fn parses_agy_models_tsv_and_groups_effort_levels() {
        let sample = "\
Fetching available models...
gemini-4-neon-high\tGemini 4 Neon (High)
gemini-4-neon-xhigh\tGemini 4 Neon (XHigh)
gemini-4-neon-medium\tGemini 4 Neon (Medium)
gemini-4-neon-low\tGemini 4 Neon (Low)
gemini-pro-orchestrator-neon\tOrchestrator (Neon)
claude-opus-5-5-low\tClaude Opus 5.5 (Low)
claude-opus-5-5-high\tClaude Opus 5.5 (High)
claude-opus-5-5-medium\tClaude Opus 5.5 (Medium)
";
        let models = parse_models_tsv(sample);
        assert_eq!(models.len(), 3);
        assert_eq!(models[0].id, "gemini-4-neon");
        assert_eq!(models[0].name, "Gemini 4 Neon");
        assert_eq!(models[0].levels, ["low", "medium", "high", "xhigh"]);
        assert_eq!(models[1].id, "gemini-pro-orchestrator-neon");
        assert_eq!(models[1].name, "Orchestrator (Neon)");
        assert!(models[1].levels.is_empty());
        assert_eq!(models[2].id, "claude-opus-5-5");
        assert_eq!(models[2].name, "Claude Opus 5.5");
        assert_eq!(models[2].levels, ["low", "medium", "high"]);
    }

    #[test]
    fn parses_agy_usage_json_and_drops_epoch_zero_resets() {
        let sample = r#"{
            "status": "SUCCESS",
            "command": {
                "name": "usage",
                "data": {
                    "groups": [
                        {
                            "name": "Gemini Models",
                            "buckets": [
                                {"id": "gemini-weekly", "name": "Weekly Limit Remaining", "window": "weekly", "remaining_fraction": 0.75, "reset_time": "2026-12-17T17:24:06Z"},
                                {"id": "gemini-5h", "name": "Five Hour Limit Remaining", "window": "5h", "remaining_fraction": 0.9, "reset_time": "2026-12-10T22:24:06Z"}
                            ]
                        },
                        {
                            "name": "Claude and GPT models",
                            "buckets": [
                                {"id": "3p-weekly", "name": "Weekly Limit Remaining", "window": "weekly", "remaining_fraction": 1.0, "reset_time": "1970-01-01T00:00:00Z"}
                            ]
                        }
                    ]
                }
            }
        }"#;
        let windows = parse_usage_json(sample).unwrap();
        assert_eq!(windows.len(), 3);
        assert_eq!(windows[0].label, "Gemini Models: Weekly");
        assert!((windows[0].used_percent - 25.0).abs() < 0.01);
        assert_eq!(windows[0].window_minutes, Some(10_080));
        assert_eq!(windows[0].resets_at.as_deref(), Some("2026-12-17T17:24:06Z"));
        assert_eq!(windows[1].label, "Gemini Models: Five Hour");
        assert!((windows[1].used_percent - 10.0).abs() < 0.01);
        assert_eq!(windows[1].window_minutes, Some(300));
        assert_eq!(windows[2].label, "Claude and GPT models: Weekly");
        assert_eq!(windows[2].used_percent, 0.0);
        assert_eq!(windows[2].resets_at, None);
    }

    #[test]
    fn parses_email_from_agy_login_status() {
        assert_eq!(
            parse_login_email("Signed in as user@example.com (Google OAuth).").as_deref(),
            Some("user@example.com")
        );
        assert_eq!(
            parse_login_email("Signed in as alice.smith+work@gmail.com.").as_deref(),
            Some("alice.smith+work@gmail.com")
        );
        assert_eq!(parse_login_email("Signed in (Google OAuth)."), None);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cli_subcommands_propagate_isolated_account_env_and_capture_email() {
        use std::os::unix::fs::PermissionsExt;

        use crate::auth::{AuthError, AuthResult};

        struct FakeInteraction;

        #[async_trait::async_trait]
        impl AuthInteraction for FakeInteraction {
            async fn prompt(&self, _prompt: AuthPrompt, _cancel: CancellationToken) -> AuthResult<String> {
                Ok("https://antigravity.google/oauth-callback?code=fake-code-123&state=s".to_string())
            }

            fn notify(&self, _event: AuthEvent) {}
        }

        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("acct-2");
        std::fs::create_dir_all(&home).unwrap();
        let fake_agy = dir.path().join("agy");
        std::fs::write(
            &fake_agy,
            r#"#!/bin/sh
set -e
if [ "${AGY_CLI_FORCE_FILE_TOKEN_STORAGE:-}" != "1" ]; then
  echo "missing force file storage" >&2
  exit 2
fi
if [ "$HOME" != "$GEMINI_HOME" ]; then
  echo "HOME=$HOME != GEMINI_HOME=$GEMINI_HOME" >&2
  exit 3
fi
TOKEN_FILE="$HOME/.gemini/jetski-standalone-oauth-token"
case "$1 $2" in
  "login --status")
    if [ -f "$TOKEN_FILE" ]; then
      echo "Signed in as second@example.com (Google OAuth)."
      exit 0
    fi
    echo "Error: not signed in" >&2
    exit 1
    ;;
  "login --no-browser")
    echo "Open this URL: https://accounts.google.com/o/oauth2/auth?state=s"
    read -r code
    if [ "$code" != "fake-code-123" ]; then
      echo "bad code: $code" >&2
      exit 4
    fi
    mkdir -p "$HOME/.gemini"
    echo "{}" > "$TOKEN_FILE"
    exit 0
    ;;
  "models ")
    if [ ! -f "$TOKEN_FILE" ]; then
      echo "Error: Please sign in" >&2
      exit 1
    fi
    printf "gemini-4-neon-high\tGemini 4 Neon (High)\n"
    exit 0
    ;;
  "usage --json")
    if [ ! -f "$TOKEN_FILE" ]; then
      echo "Error: Please sign in to view account usage." >&2
      exit 1
    fi
    echo '{"status":"SUCCESS","command":{"name":"usage","data":{"groups":[{"name":"Gemini Models","buckets":[{"id":"w","name":"Weekly Limit Remaining","window":"weekly","remaining_fraction":0.8,"reset_time":"2026-12-17T00:00:00Z"}]}]}}}'
    exit 0
    ;;
esac
echo "unexpected args: $*" >&2
exit 9
"#,
        )
        .unwrap();
        std::fs::set_permissions(&fake_agy, std::fs::Permissions::from_mode(0o755)).unwrap();

        let _unused: Option<AuthError> = None;
        assert!(login_status(&fake_agy, Some(&home)).await.is_none());
        let usage_before = usage(&fake_agy, Some(&home)).await.err().unwrap();
        assert!(super::super::usage::is_login_error(&usage_before), "{usage_before}");

        let cancel = CancellationToken::new();
        match login(&fake_agy, Some(&home), true, &FakeInteraction, &cancel).await {
            CliLoginOutcome::Authenticated { email } => assert_eq!(email.as_deref(), Some("second@example.com")),
            CliLoginOutcome::Unsupported => panic!("unexpected unsupported"),
            CliLoginOutcome::Failed(error) => panic!("login failed: {error}"),
        }

        let models = offered_models(&fake_agy, Some(&home)).await.unwrap();
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].id, "gemini-4-neon");

        let report = usage(&fake_agy, Some(&home)).await.unwrap();
        assert_eq!(report.windows.len(), 1);
        assert!((report.windows[0].used_percent - 20.0).abs() < 0.01);
    }
}
