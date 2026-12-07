//! Bounded verification facts preserved during context compaction.

use std::collections::HashMap;
use std::sync::LazyLock;

use pi_ai::{ContentBlock, Message};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::messages::{BashExecutionMessage, CustomRole};

const MAX_CHECKS: usize = 8;
const MAX_COMMAND_CHARS: usize = 240;
const BLOCK_START: &str = "\n\n<recorded-verification>\n";
const BLOCK_END: &str = "\n</recorded-verification>";
static CHECK_COMMAND: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?m)(?:^|[;&|])\s*(?:",
        r"cargo\s+(?:\+\S+\s+)?(?:test|nextest|check|clippy|fmt|build)|",
        r"(?:npm|pnpm|yarn|bun)\s+(?:run\s+)?(?:test|lint|typecheck|check|build)(?::[\w:-]+)?|",
        r"go\s+(?:test|vet|build)|(?:python[0-9.]*\s+-m\s+)?(?:pytest|unittest)|",
        r"uv\s+run\s+pytest|(?:npx\s+)?(?:vitest|jest|tsc|eslint)|",
        r"(?:\./)?gradlew?\s+(?:test|check|build)|mvn\s+(?:test|verify)|",
        r"(?:make|just)\s+(?:test|check|lint)|git\s+diff\s+--check",
        r")(?:\s|$)"
    ))
    .expect("verification command pattern")
});

/// A recently observed check and its result. Later file edits make an older result historical.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VerificationCheck {
    pub command: String,
    pub exit_code: Option<i64>,
    pub succeeded: bool,
    #[serde(default)]
    pub subsequent_edit: bool,
    #[serde(default)]
    pub subsequent_shell: bool,
    #[serde(default)]
    pub compound: bool,
}

fn compound_command(command: &str) -> bool {
    command.contains(['\n', '\r', ';', '|', '&', '`', '<', '>']) || command.contains("$(")
}

fn record(
    checks: &mut Vec<VerificationCheck>,
    command: &str,
    exit_code: Option<i64>,
    succeeded: bool,
    subsequent_edit: bool,
) {
    if !CHECK_COMMAND.is_match(command) {
        return;
    }
    let compound = compound_command(command);
    let command = command.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = command.chars();
    let mut command: String = chars.by_ref().take(MAX_COMMAND_CHARS).collect();
    if chars.next().is_some() {
        command.push('…');
    }
    checks.retain(|previous| previous.command != command);
    checks.push(VerificationCheck {
        command,
        exit_code,
        succeeded,
        subsequent_edit,
        subsequent_shell: false,
        compound,
    });
    if checks.len() > MAX_CHECKS {
        checks.remove(0);
    }
}

pub(super) fn collect<'a>(
    previous: Option<&Value>,
    messages: impl IntoIterator<Item = &'a Message>,
) -> Vec<VerificationCheck> {
    let mut checks: Vec<VerificationCheck> = previous
        .and_then(|details| details.get("verification"))
        .and_then(|value| serde_json::from_value(value.clone()).ok())
        .unwrap_or_default();
    checks.truncate(MAX_CHECKS);
    let mut commands = HashMap::new();
    let mut edited_in_batch = false;
    for message in messages {
        match message {
            Message::Assistant(assistant) => {
                edited_in_batch = false;
                for block in &assistant.content {
                    if let ContentBlock::ToolCall(call) = block
                        && matches!(call.name.as_str(), "bash" | "powershell")
                        && let Some(command) = call.arguments.get("command").and_then(Value::as_str)
                    {
                        commands.insert(call.id.as_str(), command);
                    }
                }
            }
            Message::ToolResult(result) => {
                if matches!(result.tool_name.as_str(), "bash" | "powershell")
                    && let Some(command) = commands.remove(result.tool_call_id.as_str())
                {
                    let code = result.details.as_ref().and_then(|details| details["exitCode"].as_i64());
                    if !CHECK_COMMAND.is_match(command) || compound_command(command) {
                        checks.iter_mut().for_each(|check| check.subsequent_shell = true);
                    }
                    // Results in one batch can be delivered in call order even if their calls overlap.
                    record(&mut checks, command, code, !result.is_error, edited_in_batch);
                }
                if matches!(result.tool_name.as_str(), "edit" | "write") && !result.is_error {
                    edited_in_batch = true;
                    for check in &mut checks {
                        check.subsequent_edit = true;
                    }
                }
            }
            Message::Custom(message)
                if message.role == BashExecutionMessage::ROLE
                    && message.fields.get("excludeFromContext").and_then(Value::as_bool) != Some(true) =>
            {
                if let Some(command) = message.fields.get("command").and_then(Value::as_str) {
                    let code = message.fields.get("exitCode").and_then(Value::as_i64);
                    if !CHECK_COMMAND.is_match(command) || compound_command(command) {
                        checks.iter_mut().for_each(|check| check.subsequent_shell = true);
                    }
                    record(&mut checks, command, code, code == Some(0), false);
                }
            }
            _ => {}
        }
    }
    checks
}

fn command_status(check: &VerificationCheck) -> String {
    match (check.succeeded, check.exit_code) {
        (true, _) if check.compound || compound_command(&check.command) => {
            "Shell command completed (individual checks unverified)".into()
        }
        (true, Some(0)) => "Command exited 0".into(),
        (true, None) => "Command completed (exit code unavailable)".into(),
        (_, Some(code)) => format!("Command failed (exit {code})"),
        (_, None) => "Command failed or was interrupted".into(),
    }
}

pub(super) fn without_recorded_checks(summary: &str) -> &str {
    summary
        .strip_suffix(BLOCK_END)
        .and_then(|summary| summary.rsplit_once(BLOCK_START))
        .map_or(summary, |(summary, _)| summary)
}

pub(super) fn append_to(summary: &mut String, checks: &[VerificationCheck]) {
    if checks.is_empty() {
        return;
    }
    summary.push_str(BLOCK_START);
    summary.push_str("Shell commands observed before this checkpoint. Exit status describes the command as a whole. Confirm that current changes and tests are covered.");
    for check in checks {
        let status = command_status(check);
        let stale = if check.subsequent_edit {
            "; verify again after file edits"
        } else if check.subsequent_shell {
            "; recheck after later shell activity"
        } else {
            ""
        };
        let command = crate::resources::skills::escape_xml(&check.command);
        summary.push_str(&format!("\n- {command} — {status}{stale}"));
    }
    summary.push_str(BLOCK_END);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_zero_exit_from_a_compound_shell_command_does_not_confirm_the_tests() {
        let mut checks = Vec::new();
        record(&mut checks, "cargo test || true", Some(0), true, false);
        assert!(command_status(&checks[0]).contains("individual checks unverified"));
        record(&mut checks, "cargo test", Some(0), true, false);
        assert_eq!(command_status(&checks[1]), "Command exited 0");
        let mut summary = String::new();
        append_to(&mut summary, &checks);
        assert!(summary.contains("individual checks unverified"));
    }
}
