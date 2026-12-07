//! Subscription usage report for `/usage` and `dusk usage [provider] [--json]`.

use std::path::Path;
use std::sync::Arc;

use pi_ai::auth::{FileCredentialStore, OAuthLookup};
use pi_ai::usage::{ProviderUsage, UsageService, UsageWindow, unix_from_iso};

use crate::auth_cli::auth_context;
use crate::cli::CommandOutput;
use crate::config::auth_path;
use crate::onx_defaults::{self, CHATGPT_PROVIDER};

const BAR_CELLS: usize = 10;
const CODEX_BAR_CELLS: usize = 20;
pub const USAGE_HELP: &str = "Usage: dusk usage [provider] [--json]

Show subscription limits for anthropic, openai-codex, cursor, xai (SuperGrok and Grok Build),
google-antigravity, and opencode-go.";

/// How a part of the report is painted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tone {
    Title,
    Label,
    Ok,
    Warn,
    High,
    Error,
}

pub(crate) fn provider_name(provider: &str) -> &str {
    match provider {
        "anthropic" => "Claude",
        "openai-codex" => "ChatGPT Codex",
        "opencode-go" => "OpenCode Go",
        "cursor" => "Cursor",
        "xai" => "SuperGrok",
        "google-antigravity" => "Google Antigravity",
        other => other,
    }
}

/// `3d 4h`, `2h 13m`, or `12m` until `seconds`.
pub fn time_until(seconds: i64, now: i64) -> String {
    let left = (seconds - now).max(0) / 60;
    let (days, hours, minutes) = (left / 1440, left / 60 % 24, left % 60);
    match (days, hours) {
        (0, 0) => format!("{minutes}m"),
        (0, _) => format!("{hours}h {minutes}m"),
        _ => format!("{days}d {hours}h"),
    }
}

fn tone(percent: f64) -> Tone {
    if percent >= 90.0 {
        Tone::High
    } else if percent >= 70.0 {
        Tone::Warn
    } else {
        Tone::Ok
    }
}

/// The report text; `now` is Unix seconds.
pub fn report_text(usages: &[ProviderUsage], now: i64, style: &dyn Fn(Tone, &str) -> String) -> String {
    report_text_with_accounts(usages.iter().map(|usage| (usage, None)), now, style)
}

type AccountUsage<'a> = (&'a ProviderUsage, Option<&'a str>);

pub(crate) fn report_text_with_accounts<'a>(
    accounts: impl IntoIterator<Item = AccountUsage<'a>>,
    now: i64,
    style: &dyn Fn(Tone, &str) -> String,
) -> String {
    let mut text = style(Tone::Title, "Subscription usage");
    let mut groups: Vec<(&str, Vec<AccountUsage<'_>>)> = Vec::new();
    for (usage, label) in accounts {
        if let Some((_, entries)) = groups.iter_mut().find(|(provider, _)| *provider == usage.provider) {
            entries.push((usage, label));
        } else {
            groups.push((&usage.provider, vec![(usage, label)]));
        }
    }
    if groups.is_empty() {
        text.push_str("\n\nNo login with a usage report. Use /login to connect a supported provider.");
        return text;
    }
    let width = groups
        .iter()
        .flat_map(|(_, entries)| entries)
        .flat_map(|(usage, _)| &usage.windows)
        .map(|window| window.label.chars().count())
        .max();
    let width = width.unwrap_or(0);
    for (provider, entries) in groups {
        if entries.len() > 1 {
            append_combined_usage(&mut text, provider, &entries, now, style);
            continue;
        }
        let (usage, account) = entries[0];
        let plan = usage.plan.as_deref().map(|plan| format!(" · {plan}")).unwrap_or_default();
        let account = account.map(|label| format!(" · {label}")).unwrap_or_default();
        let heading = format!("{} ({}){account}{plan}", provider_name(&usage.provider), usage.provider);
        text.push_str(&format!("\n\n{}", style(Tone::Title, &heading)));
        if let Some(error) = &usage.error {
            text.push_str(&format!("\n  {}", style(Tone::Error, error)));
            continue;
        }
        if usage.windows.is_empty() {
            text.push_str(&format!("\n  {}", style(Tone::Label, "No limits reported")));
        }
        let show_remaining = usage.provider == CHATGPT_PROVIDER;
        let cells = if show_remaining { CODEX_BAR_CELLS } else { BAR_CELLS };
        for window in &usage.windows {
            let used = window.used_percent;
            let percent = if show_remaining { (100.0 - used).clamp(0.0, 100.0) } else { used };
            let filled = ((percent / 100.0 * cells as f64).round() as usize).min(cells);
            let bar = format!("{}{}", "█".repeat(filled), "░".repeat(cells - filled));
            let reset = window.resets_at.as_deref().and_then(unix_from_iso);
            let reset = reset.map(|at| format!("  resets in {}", time_until(at, now))).unwrap_or_default();
            let label = format!("{:<width$}", window.label);
            let suffix = if show_remaining { " left" } else { "" };
            let meter = format!("{bar} {percent:>3.0}%{suffix}");
            text.push_str(&format!("\n  {}  {}{}", style(Tone::Label, &label), style(tone(used), &meter), reset));
        }
        if let Some(credits) = &usage.credits {
            if let Some(balance) = credits.balance.as_deref().filter(|b| !b.trim().is_empty()) {
                let formatted = format_credit_balance(balance);
                let tone = if credits.available { Tone::Ok } else { Tone::Label };
                text.push_str(
                    &format!("\n  {}  {}", style(Tone::Label, "Available credits"), style(tone, &formatted),),
                );
            } else if credits.unlimited {
                text.push_str(&format!(
                    "\n  {}  {}",
                    style(Tone::Label, "Available credits"),
                    style(Tone::Ok, "Unlimited"),
                ));
            }
        }
    }
    text
}

/// Format an integer credit amount with thousands separators (e.g. `1250` -> `1,250`).
pub(crate) fn format_credit_balance(raw: &str) -> String {
    let trimmed = raw.trim();
    let Ok(value) = trimmed.parse::<i64>() else {
        return trimmed.to_string();
    };
    let negative = value < 0;
    let digits = value.unsigned_abs().to_string();
    let mut grouped = String::with_capacity(digits.len() + digits.len() / 3 + usize::from(negative));
    if negative {
        grouped.push('-');
    }
    for (idx, ch) in digits.chars().enumerate() {
        if idx > 0 && (digits.len() - idx) % 3 == 0 {
            grouped.push(',');
        }
        grouped.push(ch);
    }
    grouped
}

struct CombinedWindow<'a> {
    window: &'a UsageWindow,
    remaining: f64,
    count: usize,
    next_reset: Option<i64>,
    last_account: Option<usize>,
}

fn append_combined_usage(
    text: &mut String,
    provider: &str,
    entries: &[AccountUsage<'_>],
    now: i64,
    style: &dyn Fn(Tone, &str) -> String,
) {
    let count = entries.len();
    let name = provider_name(provider);
    let kind = if provider == "opencode-go" { "keys" } else { "accounts" };
    text.push_str(&format!("\n\n{}", style(Tone::Title, &format!("{name} · {count} {kind}"))));
    let mut windows: Vec<CombinedWindow<'_>> = Vec::new();
    for (account, (usage, _)) in entries.iter().enumerate() {
        for window in &usage.windows {
            let matching = windows.iter().position(|total| {
                let known = total.window;
                known.label == window.label
                    && known.id == window.id
                    && known.window_minutes == window.window_minutes
                    && known.scope == window.scope
                    && known.families == window.families
            });
            let index = matching.unwrap_or_else(|| {
                windows.push(CombinedWindow { window, remaining: 0.0, count: 0, next_reset: None, last_account: None });
                windows.len() - 1
            });
            let total = &mut windows[index];
            if total.last_account == Some(account) {
                continue;
            }
            total.last_account = Some(account);
            total.remaining += (100.0 - window.used_percent) / 100.0;
            total.count += 1;
            if window.used_percent > 0.0
                && let Some(reset) = window.resets_at_ms.map(|ms| ms.div_euclid(1000)).filter(|reset| *reset > now)
            {
                total.next_reset = Some(total.next_reset.map_or(reset, |previous| previous.min(reset)));
            }
        }
    }
    if !windows.is_empty() {
        let note = if provider == "opencode-go" {
            "Combined estimate · shared workspace keys may draw from the same quota"
        } else {
            "Combined estimate · each account contributes its own quota fraction"
        };
        text.push_str(&format!("\n  {}", style(Tone::Label, note)));
    }
    let width = windows.iter().map(|total| total.window.label.chars().count()).max().unwrap_or(0);
    for total in windows {
        let left = total.remaining / total.count as f64;
        let filled = (left * BAR_CELLS as f64).round() as usize;
        let bar = format!("{}{}", "━".repeat(filled), "─".repeat(BAR_CELLS - filled));
        let label = format!("{:<width$}", total.window.label);
        let meter = format!("{bar} {:>3.0}% left · {:.2}/{} quotas", left * 100.0, total.remaining, total.count);
        let reset =
            total.next_reset.map(|reset| format!(" · next reset in {}", time_until(reset, now))).unwrap_or_default();
        let coverage =
            if total.count < count { format!(" · {}/{} reporting", total.count, count) } else { String::new() };
        text.push_str(&format!(
            "\n  {}  {}{reset}{coverage}",
            style(Tone::Label, &label),
            style(tone((1.0 - left) * 100.0), &meter)
        ));
    }
    for (usage, label) in entries {
        let label = label.unwrap_or("Saved account");
        let details = if let Some(error) = &usage.error {
            style(Tone::Error, error)
        } else if usage.windows.is_empty() {
            style(Tone::Label, "No limits reported")
        } else {
            usage
                .windows
                .iter()
                .map(|window| format!("{} {:.0}% left", window.label, 100.0 - window.used_percent))
                .collect::<Vec<_>>()
                .join(" · ")
        };
        text.push_str(&format!("\n  {}  {details}", style(Tone::Label, label)));
    }
}

/// Usage of `provider`, or of every logged-in provider, with the credentials in `agent_dir`.
pub async fn fetch(agent_dir: &Path, oauth: OAuthLookup, provider: Option<&str>) -> Vec<ProviderUsage> {
    let store = Arc::new(FileCredentialStore::new(auth_path(agent_dir)));
    let service = UsageService::new(Arc::new(auth_context(agent_dir, store, oauth).await.resolver));
    fetch_from(&service, provider).await
}

/// Fresh usage of `provider`, or of every logged-in provider, from `service`.
pub async fn fetch_from(service: &UsageService, provider: Option<&str>) -> Vec<ProviderUsage> {
    match provider {
        Some("openai") if onx_defaults::ENABLED => vec![service.get(CHATGPT_PROVIDER, true).await],
        Some(provider) => vec![service.get(provider, true).await],
        None => service.all(true).await,
    }
}

/// Run `dusk usage ...`; `None` when `args` is another command.
pub async fn run_usage_command(args: &[String], agent_dir: &Path, oauth: OAuthLookup) -> Option<CommandOutput> {
    if args.first().map(String::as_str) != Some("usage") {
        return None;
    }
    let (mut json, mut provider) = (false, None);
    for arg in &args[1..] {
        match arg.as_str() {
            "--help" | "-h" => {
                return Some(CommandOutput { code: 0, stdout: format!("{USAGE_HELP}\n"), ..Default::default() });
            }
            "--json" => json = true,
            flag if flag.starts_with('-') => {
                let stderr = format!("Unknown option {flag} for \"usage\".\n{USAGE_HELP}\n");
                return Some(CommandOutput { code: 1, stderr, ..Default::default() });
            }
            name if provider.is_none() => provider = Some(name.to_string()),
            extra => {
                let stderr = format!("Unexpected argument {extra}.\n{USAGE_HELP}\n");
                return Some(CommandOutput { code: 1, stderr, ..Default::default() });
            }
        }
    }
    let usages = fetch(agent_dir, oauth, provider.as_deref()).await;
    let stdout = if json {
        serde_json::to_string_pretty(&serde_json::json!({ "providers": usages })).unwrap_or_default()
    } else {
        report_text(&usages, pi_ai::now_ms() / 1000, &|_, text| text.to_string())
    };
    let failed = !usages.is_empty() && usages.iter().all(|usage| usage.error.is_some());
    Some(CommandOutput { code: i32::from(failed), stdout: format!("{stdout}\n"), stderr: String::new() })
}

#[cfg(test)]
mod tests {
    use pi_ai::usage::UsageWindow;

    use super::*;

    fn usage(provider: &str, windows: Vec<UsageWindow>, error: Option<&str>) -> ProviderUsage {
        let error = error.map(str::to_string);
        let (credits, error_kind, retry_after_ms) = (None, None, None);
        ProviderUsage {
            provider: provider.into(),
            plan: None,
            windows,
            error,
            fetched_at: 0,
            credits,
            error_kind,
            retry_after_ms,
        }
    }

    #[test]
    fn renders_windows_with_bars_resets_and_errors() {
        let now = 1_793_379_600 - 2 * 3600 - 13 * 60;
        let windows = vec![
            UsageWindow::new("5h", 42.0, Some("2026-10-30T17:00:00Z".into()), Some(300)),
            UsageWindow::new("Weekly", 95.0, None, Some(10_080)),
        ];
        let usages = [usage("anthropic", windows, None), usage("cursor", Vec::new(), Some("Not logged in."))];
        let text = report_text(&usages, now, &|tone, text| match tone {
            Tone::High => format!("<{text}>"),
            _ => text.to_string(),
        });
        let expected = "Subscription usage\n\nClaude (anthropic)\n  5h      ████░░░░░░  42%  resets in 2h 13m\n  Weekly  <██████████  95%>\n\nCursor (cursor)\n  Not logged in.";
        assert_eq!(text, expected);
        assert_eq!(time_until(now + 3 * 86_400 + 4 * 3600 + 59, now), "3d 4h");
        assert!(report_text(&[], now, &|_, text| text.to_string()).contains("No login"));
    }

    #[test]
    fn codex_shows_remaining_quota_for_each_window() {
        let now = 1_793_379_600 - 2 * 3600;
        let windows = vec![
            UsageWindow::new("5h", 25.0, Some("2026-10-30T17:00:00Z".into()), Some(300)),
            UsageWindow::new("Weekly", 75.0, Some("2026-11-04T17:00:00Z".into()), Some(10_080)),
        ];
        let usages = [usage(CHATGPT_PROVIDER, windows, None)];
        let text = report_text(&usages, now, &|tone, text| match tone {
            Tone::Warn => format!("<{text}>"),
            _ => text.to_string(),
        });
        assert!(text.contains("5h      ███████████████░░░░░  75% left  resets in 2h 0m"), "{text}");
        assert!(text.contains("Weekly  <█████░░░░░░░░░░░░░░░  25% left>  resets in 5d 2h"), "{text}");
        let data = serde_json::to_value(&usages[0]).unwrap();
        assert_eq!(data["windows"][0]["usedPercent"], 25.0);
        assert_eq!(data["windows"][1]["usedPercent"], 75.0);
    }

    #[test]
    fn renders_antigravity_available_credits_with_grouping() {
        let mut report =
            usage("google-antigravity", vec![UsageWindow::new("Gemini: Weekly", 10.0, None, Some(10_080))], None);
        report.plan = Some("Google AI Pro".into());
        report.credits =
            Some(pi_ai::usage::UsageCredits { available: true, unlimited: false, balance: Some("12500".into()) });
        let text = report_text(&[report], 0, &|_, text| text.to_string());
        assert!(text.contains("Google Antigravity (google-antigravity) · Google AI Pro"), "{text}");
        assert!(text.contains("Available credits  12,500"), "{text}");
    }

    #[test]
    fn combines_five_keys_by_window_and_uses_the_next_reset() {
        let now = 1_793_379_600;
        let reports: Vec<_> = [0.0, 20.0, 50.0, 80.0, 100.0]
            .into_iter()
            .enumerate()
            .map(|(index, used)| {
                let resets = now + (index as i64 + 1) * 3600;
                let short =
                    UsageWindow::new("5h", used, None, Some(300)).with_id("rolling").with_reset_ms(Some(resets * 1000));
                let weekly = UsageWindow::new("Weekly", 20.0, None, Some(10_080)).with_id("weekly");
                usage("opencode-go", if index == 4 { vec![short] } else { vec![short, weekly] }, None)
            })
            .collect();
        let text =
            report_text_with_accounts(reports.iter().map(|report| (report, Some("Key"))), now, &|_, text| text.into());
        assert!(text.contains("OpenCode Go · 5 keys"), "{text}");
        assert!(text.contains("50% left · 2.50/5 quotas · next reset in 2h 0m"), "{text}");
        assert!(text.contains("80% left · 3.20/4 quotas · 4/5 reporting"), "{text}");
        assert!(text.contains("shared workspace keys"), "{text}");
    }

    #[tokio::test]
    async fn the_cli_reports_a_missing_login_as_json() {
        let dir = tempfile::tempdir().unwrap();
        let oauth: OAuthLookup = Arc::new(pi_ai::auth::oauth::builtin_oauth);
        let args = |list: &[&str]| list.iter().map(|arg| arg.to_string()).collect::<Vec<_>>();
        assert!(run_usage_command(&args(&["auth"]), dir.path(), oauth.clone()).await.is_none());
        let output = run_usage_command(&args(&["usage", "cursor", "--json"]), dir.path(), oauth.clone()).await.unwrap();
        let value: serde_json::Value = serde_json::from_str(&output.stdout).unwrap();
        assert_eq!(value["providers"][0]["error"], "Not logged in. Run /login cursor.");
        assert_eq!(output.code, 1);
        assert_eq!(run_usage_command(&args(&["usage", "--bogus"]), dir.path(), oauth).await.unwrap().code, 1);
    }
}
