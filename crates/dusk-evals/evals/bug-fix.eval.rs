//! Host evals that judge the edited code with hidden regression tests.

use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use serde_json::{Value, json};

use crate::framework::{EvalCase, EvalSuite, Judge, Project, StructuredOutputJudge, describe_eval};
use crate::harness::{
    HarnessOptions, OutputFn, SandboxIdentity, Step, create_pi_coding_agent_harness, process_env,
    resolve_sandbox_identity,
};
use crate::harness_run::enter_sandbox;

struct Bug {
    name: &'static str,
    prompt: &'static str,
    file: &'static str,
    source: &'static str,
    checks: &'static str,
    extra_files: &'static [(&'static str, &'static str)],
    follow_up: Option<&'static str>,
}

const BUGS: &[Bug] = &[
    Bug {
        name: "preserves an outer interval when merging a nested range",
        prompt: "Fix merge_ranges in ranges.py. It merges overlapping closed intervals and returns them sorted. \
                 For example, [[2, 9], [3, 5], [8, 11]] should become [[2, 11]]. Keep the input unchanged and edit only ranges.py.",
        file: "ranges.py",
        extra_files: &[],
        follow_up: None,
        source: r#"def merge_ranges(ranges):
    merged = []
    for start, end in sorted(ranges):
        if merged and start <= merged[-1][1]:
            merged[-1][1] = end
        else:
            merged.append([start, end])
    return merged
"#,
        checks: r#"merge = run_path('ranges.py')['merge_ranges']
ranges = [[8, 11], [2, 9], [3, 5]]
assert merge(ranges) == [[2, 11]], 'nested and overlapping intervals'
assert ranges == [[8, 11], [2, 9], [3, 5]], 'input changed'
assert merge([[1, 2], [2, 3], [4, 5]]) == [[1, 3], [4, 5]], 'touching and disjoint intervals'
assert merge([[-4, 0], [-3, -2]]) == [[-4, 0]], 'nested negative intervals'
assert merge([]) == [], 'empty input'
"#,
    },
    Bug {
        name: "uses the newest inventory update even when events arrive out of order",
        prompt: "Fix inventory_totals in inventory.py. Inputs are (sku, sequence_number, quantity) updates. Keep the quantity \
                 of the highest sequence number for each SKU, using the last update in the input if tied. Do not drop zero \
                 quantities. Keep the input unchanged and edit only inventory.py.",
        file: "inventory.py",
        extra_files: &[],
        follow_up: None,
        source: r#"def inventory_totals(updates):
    totals = {}
    for sku, sequence, quantity in updates:
        totals[sku] = quantity
    return totals
"#,
        checks: r#"totals = run_path('inventory.py')['inventory_totals']
updates = [('a', 4, 9), ('b', 1, 6), ('a', 2, 5), ('b', 3, 0)]
assert totals(updates) == {'a': 9, 'b': 0}, 'older update or zero quantity handled incorrectly'
assert updates == [('a', 4, 9), ('b', 1, 6), ('a', 2, 5), ('b', 3, 0)], 'input changed'
assert totals([('a', 3, 6), ('a', 3, 7)]) == {'a': 7}, 'ties must take the last update'
assert totals([('a', -4, 6), ('a', -3, 8)]) == {'a': 8}, 'negative sequence numbers'
assert totals([]) == {}, 'empty input'
"#,
    },
    Bug {
        name: "preserves an option after an argument with a missing value",
        prompt: "Fix cli.py. --model requires a value. A following long option such as --version must remain an option, \
                 so report the missing value and continue parsing. Return (model, version, errors) as before.",
        file: "cli.py",
        extra_files: &[],
        follow_up: None,
        source: r#"def parse_args(argv):
    position = 0
    model, version, errors = None, False, []
    while position < len(argv):
        item = argv[position]
        if item == '--model':
            if position + 1 == len(argv):
                errors.append('--model requires a value')
            else:
                position += 1
                model = argv[position]
        elif item == '--version':
            version = True
        position += 1
    return model, version, errors
"#,
        checks: r#"parse = run_path('cli.py')['parse_args']
missing = '--model requires a value'
assert parse(['--model', '--version']) == (None, True, [missing])
assert parse(['--version', '--model']) == (None, True, [missing])
assert parse(['--model', 'vendor/model', '--version']) == ('vendor/model', True, [])
assert parse(['--model', '--model', 'b']) == ('b', False, [missing])
assert parse([]) == (None, False, [])
"#,
    },
    Bug {
        name: "keeps sibling settings when merging a project override",
        prompt: "Fix the settings layer so nested overrides retain siblings from the global configuration. Lists and scalar values \
                 should be replaced, and both inputs should remain unchanged. Edit the implementation modules only.",
        file: "merge.py",
        extra_files: &[(
            "settings.py",
            "from merge import overlay\n\ndef apply_settings(base, project):\n    return overlay(base, project)\n",
        )],
        follow_up: None,
        source: r#"def overlay(base, project):
    return {**base, **project}
"#,
        checks: r#"import sys
sys.path.insert(0, '.')
apply = run_path('settings.py')['apply_settings']
base = {'tool': {'timeout': 10, 'nested': {'a': 1, 'b': 2}}, 'modes': ['old'], 'enabled': True}
project = {'tool': {'nested': {'a': 3}}, 'modes': [], 'enabled': None}
assert apply(base, project) == {'tool': {'timeout': 10, 'nested': {'a': 3, 'b': 2}}, 'modes': [], 'enabled': None}
assert base['tool']['nested'] == {'a': 1, 'b': 2} and project['tool'] == {'nested': {'a': 3}}
assert apply({'p': 1}, {'p': {'a': 2}}) == {'p': {'a': 2}}
assert apply({'p': {'a': 2}}, {'p': 0}) == {'p': 0}
"#,
    },
    Bug {
        name: "resumes a pagination repair without losing items in the last page",
        prompt: "Read pagination.py and diagnose why the final page is missing. Describe the fix, and wait for the next prompt before editing.",
        file: "pagination.py",
        extra_files: &[],
        follow_up: Some(
            "Apply the fix you diagnosed. Keep page order, preserve the final page, and handle empty pages with a next cursor.",
        ),
        source: r#"def collect_pages(fetch):
    cursor = None
    items = []
    while True:
        batch, cursor = fetch(cursor)
        if cursor is None:
            break
        items.extend(batch)
    return items
"#,
        checks: r#"collect = run_path('pagination.py')['collect_pages']
pages = {None: (['a'], 'two'), 'two': ([], 'three'), 'three': (['b', 'c'], None)}
assert collect(pages.__getitem__) == ['a', 'b', 'c']
assert collect(lambda cursor: (['single'], None)) == ['single']
assert collect(lambda cursor: ([], None)) == []
"#,
    },
];

async fn run_checks(workspace: &Path, checks: &str, sandbox: Option<SandboxIdentity>) -> anyhow::Result<Value> {
    const PASSED: &str = "DUSK_REGRESSION_TESTS_PASSED";
    let script = format!("from runpy import run_path\n{checks}\nprint('{PASSED}')\n");
    let python = if cfg!(windows) { "python" } else { "python3" };
    let mut command = Command::new(python);
    command
        .current_dir(workspace)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .stdin(Stdio::null())
        .args(["-I", "-B", "-c", &script]);
    enter_sandbox(&mut command, workspace, sandbox)?;
    let mut command = tokio::process::Command::from(command);
    command.kill_on_drop(true);
    // Keep the judge outside the workspace and require its final marker even on exit 0.
    let output = tokio::time::timeout(Duration::from_secs(10), command.output())
        .await
        .context("Bug-fix regression tests timed out")?
        .with_context(|| format!("Could not run the bug-fix regression tests with {python}"))?;
    let passed = output.status.success() && String::from_utf8_lossy(&output.stdout).lines().last() == Some(PASSED);
    if passed {
        return Ok(json!({ "testsPassed": true }));
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let diagnostic = stderr.lines().last().unwrap_or("The regression tests did not finish.");
    Ok(json!({ "testsPassed": false, "exitCode": output.status.code(), "diagnostic": diagnostic }))
}

pub fn suite() -> EvalSuite {
    let judges: Vec<Arc<dyn Judge>> =
        vec![Arc::new(StructuredOutputJudge { expected: json!({ "testsPassed": true }) })];
    let cases = BUGS
        .iter()
        .map(|bug| {
            let harness = Arc::new(move || {
                let sandbox = resolve_sandbox_identity(&process_env())?;
                let output: OutputFn = Arc::new(move |context| {
                    Box::pin(async move { run_checks(&context.workspace, bug.checks, sandbox).await })
                });
                Ok(create_pi_coding_agent_harness(HarnessOptions {
                    tools: Some(vec!["read".into(), "edit".into()]),
                    workspace_files: std::iter::once((bug.file, bug.source))
                        .chain(bug.extra_files.iter().copied())
                        .map(|(file, source)| (file.to_string(), source.to_string()))
                        .collect(),
                    output: Some(output),
                    ..HarnessOptions::default()
                }))
            });
            let mut steps = vec![Step::Prompt(bug.prompt.into())];
            if let Some(prompt) = bug.follow_up {
                steps.extend([Step::Reload, Step::Prompt(prompt.into())]);
            }
            EvalCase { name: bug.name.into(), run: describe_eval(harness, judges.clone(), Some(1.0), steps) }
        })
        .collect();
    EvalSuite { file: "evals/bug-fix.eval.rs", project: Project::Host, name: "Fix a regression".into(), cases }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn rejects_broken_fixtures_and_accepts_fixes() {
        let workspace = tempfile::tempdir().unwrap();
        let fixed = [
            BUGS[0].source.replace("= end", "= max(merged[-1][1], end)"),
            r#"def inventory_totals(updates):
    latest = {}
    for sku, sequence, quantity in updates:
        if sku not in latest or sequence >= latest[sku][0]:
            latest[sku] = (sequence, quantity)
    return {sku: value[1] for sku, value in latest.items()}
"#
            .into(),
            BUGS[2].source.replace(
                "position + 1 == len(argv)",
                "position + 1 == len(argv) or argv[position + 1].startswith('--')",
            ),
            r#"def overlay(base, project):
    result = dict(base)
    for key, value in project.items():
        old = result.get(key)
        result[key] = overlay(old, value) if isinstance(old, dict) and isinstance(value, dict) else value
    return result
"#
            .into(),
            BUGS[4].source.replace(
                "        if cursor is None:\n            break\n        items.extend(batch)",
                "        items.extend(batch)\n        if cursor is None:\n            break",
            ),
        ];
        for (bug, corrected) in BUGS.iter().zip(fixed) {
            let file = workspace.path().join(bug.file);
            for (path, source) in bug.extra_files {
                std::fs::write(workspace.path().join(path), source).unwrap();
            }
            std::fs::write(&file, bug.source).unwrap();
            assert_eq!(run_checks(workspace.path(), bug.checks, None).await.unwrap()["testsPassed"], false);
            std::fs::write(&file, "raise SystemExit(0)\n").unwrap();
            assert_eq!(run_checks(workspace.path(), bug.checks, None).await.unwrap()["testsPassed"], false);
            std::fs::write(file, corrected).unwrap();
            assert_eq!(run_checks(workspace.path(), bug.checks, None).await.unwrap(), json!({ "testsPassed": true }));
        }
    }
}
