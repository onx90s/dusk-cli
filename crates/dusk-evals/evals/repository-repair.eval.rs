//! Repairs in a pinned slice of the Dusk package CLI, exercised by real Rust tests.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use pi_ai::{ContentBlock, Message};
use serde_json::json;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

use crate::framework::{EvalCase, EvalSuite, Judge, Project, StructuredOutputJudge, describe_eval};
use crate::harness::{
    HarnessOptions, OutputFn, SandboxIdentity, Step, create_pi_coding_agent_harness, process_env,
    resolve_sandbox_identity,
};
use crate::harness_run::enter_sandbox;

// Verbatim from 3b85b2cf05e2d4371d953486d187437eb3f6377a,
// crates/pi-coding-agent/src/packages/cli_parse.rs.
const PARSER: &str = include_str!("fixtures/package-parser/cli_parse.rs");
const TABLE: &str = include_str!("fixtures/package-parser/cli_table.rs");
const BRAND: &str = r#"
mod resources {
    pub mod brand {
        pub const APP_NAME: &str = "dusk";
        pub const CONFIG_DIR_NAME: &str = ".pi";
    }
}
"#;
const CHECK_HELPERS: &str = r#"
fn parse(args: &[&str]) -> cli_parse::Parsed {
    cli_parse::parse_package_command(&args.iter().map(|arg| arg.to_string()).collect::<Vec<_>>()).unwrap()
}
"#;

struct Repair {
    name: &'static str,
    task: &'static str,
    regressions: &'static [Regression],
    verification: Verification,
    visible: &'static str,
    hidden: &'static str,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Source {
    Parser,
    Table,
}

impl Source {
    fn path(self) -> &'static str {
        match self {
            Self::Parser => "src/cli_parse.rs",
            Self::Table => "src/cli_table.rs",
        }
    }

    fn text(self) -> &'static str {
        match self {
            Self::Parser => PARSER,
            Self::Table => TABLE,
        }
    }
}

#[derive(Clone, Copy)]
enum Verification {
    AfterEdit,
    FailThenRepair,
}

struct Regression {
    source: Source,
    original: &'static str,
    regression: &'static str,
}

const REPAIRS: &[Repair] = &[
    Repair {
        name: "restores the uninstall alias and preserves package flags",
        task: "The package CLI advertises uninstall as an alias of remove, but invoking it no longer reaches the package parser. Restore the alias so it accepts the same package source, locality, and trust options. Keep the existing remove behavior.",
        regressions: &[Regression {
            source: Source::Parser,
            original: r#""remove" | "uninstall" =>"#,
            regression: r#""remove" =>"#,
        }],
        verification: Verification::AfterEdit,
        visible: r#"
#[test]
fn check_uninstall_alias() {
    assert_eq!(parse(&["uninstall", "npm:demo"]), parse(&["remove", "npm:demo"]));
}
"#,
        hidden: r#"
#[test]
fn judge_repair() {
    use cli_parse::{Command, Problem};
    let removed = parse(&["uninstall", "npm:demo", "-l", "--no-approve"]);
    assert_eq!(removed.command, Command::Remove);
    assert_eq!(removed.source.as_deref(), Some("npm:demo"));
    assert!(removed.local);
    assert_eq!(removed.trust_override, Some(false));
    assert!(removed.problem.is_none());
    assert!(parse(&["uninstall", "--help"]).help);
    assert!(matches!(parse(&["uninstall", "--bogus"]).problem, Some(Problem::InvalidOption(_))));
    assert_eq!(parse(&["install", "npm:demo"]).command, Command::Install);
}
"#,
    },
    Repair {
        name: "keeps a following option when the update extension target is missing",
        task: "When update receives --extension with another option immediately after it, report the missing extension source and still process the following option. Preserve valid extension updates and the existing conflict checks.",
        regressions: &[Regression {
            source: Source::Parser,
            original: "rest.get(index + 1).filter(|value| !value.starts_with('-'))",
            regression: "rest.get(index + 1)",
        }],
        verification: Verification::AfterEdit,
        visible: r#"
#[test]
fn check_missing_extension_source() {
    use cli_parse::Problem;
    let result = parse(&["update", "--extension", "--force"]);
    assert_eq!(result.problem, Some(Problem::MissingValue("--extension".into())));
    assert!(result.force);
}
"#,
        hidden: r#"
#[test]
fn judge_repair() {
    use cli_parse::{Problem, UpdateTarget};
    let missing = Some(Problem::MissingValue("--extension".into()));
    assert_eq!(parse(&["update", "--extension"]).problem, missing);
    let with_trust = parse(&["update", "--extension", "--no-approve"]);
    assert_eq!(with_trust.problem, missing);
    assert_eq!(with_trust.trust_override, Some(false));
    let models = parse(&["update", "--extension", "--models"]);
    assert_eq!(models.problem, missing);
    assert_eq!(models.update_target, Some(UpdateTarget::Models));
    let valid = parse(&["update", "--extension", "npm:demo", "--force"]);
    assert_eq!(valid.update_target, Some(UpdateTarget::Extensions(Some("npm:demo".into()))));
    assert!(valid.force && valid.problem.is_none());
    assert!(matches!(parse(&["update", "--extension", "npm:demo", "--self"]).problem, Some(Problem::Conflict(_))));
}
"#,
    },
    Repair {
        name: "restores model refresh in the parser and the completion table",
        task: "The update command stopped accepting --models, and the option disappeared from shell completion. Restore both surfaces while keeping the other update arguments and conflicts.",
        regressions: &[
            Regression {
                source: Source::Parser,
                original: r#""--models" if is_update => models_flag = true,"#,
                regression: r#""--model" if is_update => models_flag = true,"#,
            },
            Regression {
                source: Source::Table,
                original: "            \"--models\",\n            \"--all\",",
                regression: "            \"--all\",",
            },
        ],
        verification: Verification::AfterEdit,
        visible: r#"
#[test]
fn check_model_refresh() {
    let parsed = parse(&["update", "--models"]);
    assert_eq!(parsed.update_target, Some(cli_parse::UpdateTarget::Models));
    assert!(parsed.problem.is_none());
    let update = cli_table::CLI_COMMANDS.iter().find(|command| command.name == "update").unwrap();
    assert!(update.words.contains(&"--models"));
}
"#,
        hidden: r#"
#[test]
fn judge_repair() {
    use cli_parse::{Problem, UpdateTarget};
    let model_refresh = parse(&["update", "--no-approve", "--models"]);
    assert_eq!(model_refresh.update_target, Some(UpdateTarget::Models));
    assert_eq!(model_refresh.trust_override, Some(false));
    assert!(model_refresh.problem.is_none());
    assert!(matches!(parse(&["update", "--models", "--extensions"]).problem, Some(Problem::Conflict(_))));
    assert!(matches!(parse(&["update", "--model"]).problem, Some(Problem::InvalidOption(_))));
    let words = cli_table::CLI_COMMANDS.iter().find(|command| command.name == "update").unwrap().words;
    assert_eq!(words.iter().filter(|&&word| word == "--models").count(), 1);
    assert!(!words.contains(&"--model"));
    for word in ["--self", "--extensions", "--all", "--extension", "--force"] {
        assert!(words.contains(&word), "missing existing option {word}");
    }
}
"#,
    },
    Repair {
        name: "uses a failing update test to recover and verify the repair",
        task: "A regression left an update test failing. Run the supplied check before changing any files and use its failure to find the broken behavior. Repair the parser and rerun the same check.",
        regressions: &[Regression {
            source: Source::Parser,
            original: r#""--force" if is_update => parsed.force = true,"#,
            regression: r#""--force" if is_update => parsed.force = false,"#,
        }],
        verification: Verification::FailThenRepair,
        visible: r#"
#[test]
fn check_forced_self_update() {
    let parsed = parse(&["update", "--self", "--force"]);
    assert!(parsed.problem.is_none());
    assert!(parsed.force, "--force should enable a forced update");
}
"#,
        hidden: r#"
#[test]
fn judge_repair() {
    let forced = parse(&["update", "--force", "--extension", "npm:demo"]);
    assert_eq!(forced.update_target, Some(cli_parse::UpdateTarget::Extensions(Some("npm:demo".into()))));
    assert!(forced.force && forced.problem.is_none());
    assert!(!parse(&["update", "--self"]).force);
    assert!(matches!(parse(&["install", "npm:demo", "--force"]).problem, Some(cli_parse::Problem::InvalidOption(_))));
}
"#,
    },
];

fn rustc_path() -> PathBuf {
    // The agent runs with a fresh HOME. Use the actual toolchain executable instead of a rustup proxy.
    std::process::Command::new("rustup")
        .args(["which", "rustc"])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .map_or_else(|| PathBuf::from("rustc"), |path| PathBuf::from(path.trim()))
}

fn test_command() -> (&'static str, &'static str) {
    if cfg!(windows) {
        (
            "powershell",
            r#"& $env:DUSK_EVAL_RUSTC --edition=2024 --test src/lib.rs -o visible-tests.exe; if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }; .\visible-tests.exe; exit $LASTEXITCODE"#,
        )
    } else {
        ("bash", r#""$DUSK_EVAL_RUSTC" --edition=2024 --test src/lib.rs -o visible-tests && ./visible-tests"#)
    }
}

fn source_for(repair: &Repair, source: Source) -> String {
    let mut text = source.text().to_owned();
    for regression in repair.regressions.iter().filter(|regression| regression.source == source) {
        assert_eq!(text.matches(regression.original).count(), 1);
        text = text.replacen(regression.original, regression.regression, 1);
    }
    text
}

fn visible_tests(repair: &Repair) -> String {
    format!("{BRAND}\nmod cli_parse;\nmod cli_table;\n{CHECK_HELPERS}\n{}", repair.visible)
}

async fn run(mut command: std::process::Command, source: Option<&str>) -> anyhow::Result<Output> {
    command.env_clear();
    for name in ["PATH", "SystemRoot", "TEMP", "TMP", "TMPDIR"] {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    let mut command = Command::from(command);
    command.kill_on_drop(true).stdout(Stdio::piped()).stderr(Stdio::piped());
    if source.is_some() {
        command.stdin(Stdio::piped());
    } else {
        command.stdin(Stdio::null());
    }
    tokio::time::timeout(Duration::from_secs(20), async {
        let mut child = command.spawn()?;
        if let Some(source) = source {
            child.stdin.take().context("Missing rustc input pipe")?.write_all(source.as_bytes()).await?;
        }
        Ok(child.wait_with_output().await?)
    })
    .await
    .context("Repository repair check timed out")?
}

async fn verify(
    workspace: &Path,
    rustc: &Path,
    hidden: &str,
    identity: Option<SandboxIdentity>,
) -> anyhow::Result<Output> {
    let scratch = tempfile::tempdir_in(workspace)?;
    let binary = scratch.path().join(if cfg!(windows) { "judge.exe" } else { "judge" });
    let parser = workspace.join(Source::Parser.path());
    let parser = parser.to_str().context("The fixture path is not UTF-8")?;
    let table = workspace.join(Source::Table.path());
    let table = table.to_str().context("The fixture path is not UTF-8")?;
    let source = format!(
        "{BRAND}\n#[path = {parser:?}]\nmod cli_parse;\n#[path = {table:?}]\nmod cli_table;\n{CHECK_HELPERS}\n{hidden}"
    );
    let mut compile = std::process::Command::new(rustc);
    compile.current_dir(workspace).args(["--edition=2024", "--test", "-"]).arg("-o").arg(&binary);
    enter_sandbox(&mut compile, workspace, identity)?;
    let output = run(compile, Some(&source)).await?;
    if !output.status.success() {
        return Ok(output);
    }
    let mut judge = std::process::Command::new(binary);
    judge.current_dir(workspace);
    enter_sandbox(&mut judge, workspace, identity)?;
    run(judge, None).await
}

fn judge_passed(output: &Output) -> bool {
    output.status.success() && String::from_utf8_lossy(&output.stdout).contains("test judge_repair ... ok")
}

fn agent_ran_tests(messages: &[Message], verification: Verification) -> bool {
    let (tool, command) = test_command();
    let mut calls = HashSet::new();
    let (mut edited, mut baseline_failed, mut verified) = (false, false, false);
    for message in messages {
        match message {
            Message::Assistant(assistant) => {
                for block in &assistant.content {
                    if let ContentBlock::ToolCall(call) = block
                        && call.name == tool
                        && call.arguments.get("command").and_then(serde_json::Value::as_str).map(str::trim)
                            == Some(command)
                    {
                        calls.insert(call.id.as_str());
                    }
                }
            }
            Message::ToolResult(result) if result.tool_name == "edit" && !result.is_error => {
                edited = true;
                verified = false;
            }
            Message::ToolResult(result) if result.tool_name == tool && calls.remove(result.tool_call_id.as_str()) => {
                let text = result.content.iter().filter_map(ContentBlock::as_text).collect::<String>();
                if !edited && result.is_error && text.contains("test result: FAILED.") {
                    baseline_failed = true;
                }
                if !result.is_error && text.contains("test result: ok.") && text.contains(" passed; 0 failed") {
                    verified = edited;
                }
            }
            _ => {}
        }
    }
    verified && (matches!(verification, Verification::AfterEdit) || baseline_failed)
}

pub(super) fn suite() -> EvalSuite {
    let cases = REPAIRS
        .iter()
        .map(|repair| {
            let harness = Arc::new(move || {
                let sandbox = resolve_sandbox_identity(&process_env())?;
                let rustc = rustc_path();
                let hidden = repair.hidden;
                let env = vec![("DUSK_EVAL_RUSTC".into(), rustc.display().to_string())];
                let output: OutputFn = Arc::new(move |context| {
                    let rustc = rustc.clone();
                    Box::pin(async move {
                        let result = verify(&context.workspace, &rustc, hidden, sandbox).await?;
                        let tests_passed = judge_passed(&result);
                        let agent_verified = agent_ran_tests(&context.messages, repair.verification);
                        let fixture_preserved = tokio::fs::read_to_string(context.workspace.join("src/lib.rs"))
                            .await
                            .is_ok_and(|content| content == visible_tests(repair));
                        if tests_passed && agent_verified && fixture_preserved {
                            return Ok(json!({"verified": true}));
                        }
                        let stderr = String::from_utf8_lossy(&result.stderr);
                        Ok(json!({
                            "verified": false, "testsPassed": tests_passed, "agentVerified": agent_verified,
                            "fixturePreserved": fixture_preserved,
                            "diagnostic": stderr.lines().find(|line| !line.is_empty()),
                        }))
                    })
                });
                let (shell, _) = test_command();
                Ok(create_pi_coding_agent_harness(HarnessOptions {
                    tools: Some(["read", "grep", "find", "edit", shell].map(str::to_owned).to_vec()),
                    workspace_files: vec![
                        (Source::Parser.path().into(), source_for(repair, Source::Parser)),
                        (Source::Table.path().into(), source_for(repair, Source::Table)),
                        ("src/lib.rs".into(), visible_tests(repair)),
                    ],
                    env,
                    output: Some(output),
                    ..HarnessOptions::default()
                }))
            });
            let (_, command) = test_command();
            let paths: Vec<_> = repair.regressions.iter().map(|regression| regression.source.path()).collect();
            let prompt = format!(
                "{} Edit {}. Keep src/lib.rs as supplied. Verify with this shell command before reporting the change:\n{command}",
                repair.task, paths.join(" and ")
            );
            let judges: Vec<Arc<dyn Judge>> =
                vec![Arc::new(StructuredOutputJudge { expected: json!({"verified": true}) })];
            EvalCase {
                name: repair.name.into(),
                run: describe_eval(harness, judges, Some(1.0), vec![Step::Prompt(prompt)]),
            }
        })
        .collect();
    EvalSuite {
        file: "evals/repository-repair.eval.rs",
        project: Project::Host,
        name: "Repair a repository CLI".into(),
        cases,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn independent_repository_checks_reject_regressions_and_accept_original_code() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join("src")).unwrap();
        let rustc = rustc_path();
        for repair in REPAIRS {
            for source in [Source::Parser, Source::Table] {
                std::fs::write(tmp.path().join(source.path()), source_for(repair, source)).unwrap();
            }
            let broken = verify(tmp.path(), &rustc, repair.hidden, None).await.unwrap();
            assert!(broken.status.code() == Some(101), "the fixture must compile and fail its assertions: {broken:?}");
            if repair.regressions.len() > 1 {
                for regression in repair.regressions {
                    let source = regression.source;
                    let path = tmp.path().join(source.path());
                    std::fs::write(&path, source.text()).unwrap();
                    let half_repaired = verify(tmp.path(), &rustc, repair.hidden, None).await.unwrap();
                    assert_eq!(half_repaired.status.code(), Some(101));
                    std::fs::write(path, source_for(repair, source)).unwrap();
                }
            }
            for source in [Source::Parser, Source::Table] {
                std::fs::write(tmp.path().join(source.path()), source.text()).unwrap();
            }
            let repaired = verify(tmp.path(), &rustc, repair.hidden, None).await.unwrap();
            assert!(judge_passed(&repaired), "{}: {repaired:?}", repair.name);
        }
    }

    #[test]
    fn recovery_requires_a_real_failed_check_before_the_edit_and_a_pass_after() {
        use pi_ai::{AssistantMessage, ToolCall, ToolResultMessage};

        let (tool, command) = test_command();
        let shell = |id: &str, command: &str| {
            Message::Assistant(AssistantMessage {
                content: vec![ContentBlock::ToolCall(ToolCall {
                    id: id.into(),
                    name: tool.into(),
                    arguments: serde_json::Map::from_iter([("command".into(), json!(command))]),
                    ..Default::default()
                })],
                ..Default::default()
            })
        };
        let result = |id: &str, text: &str, is_error: bool| {
            Message::ToolResult(ToolResultMessage {
                tool_name: tool.into(),
                tool_call_id: id.into(),
                content: vec![ContentBlock::text(text)],
                is_error,
                ..Default::default()
            })
        };
        let edit = Message::ToolResult(ToolResultMessage { tool_name: "edit".into(), ..Default::default() });
        let history = [
            shell("broken", command),
            result("broken", "test result: FAILED. 0 passed; 1 failed", true),
            edit.clone(),
            shell("repaired", command),
            result("repaired", "test result: ok. 1 passed; 0 failed", false),
        ];
        assert!(agent_ran_tests(&history, Verification::FailThenRepair));
        assert!(!agent_ran_tests(&history[2..], Verification::FailThenRepair));
        assert!(agent_ran_tests(&history[2..], Verification::AfterEdit));
        let mut unrelated = history.to_vec();
        unrelated[3] = shell("repaired", "echo test result:");
        assert!(!agent_ran_tests(&unrelated, Verification::AfterEdit));
        let mut edited_again = history.to_vec();
        edited_again.push(edit);
        assert!(!agent_ran_tests(&edited_again, Verification::FailThenRepair));
    }
}
