//! `dusk memory`: inspect, search, rebuild, and compact the local native memory store.

use std::path::{Path, PathBuf};

use serde_json::json;

use crate::cli::CommandOutput;
use crate::resources::brand::APP_NAME;
use crate::resources::discovery::find_git_repo_root;

fn workspace_root(cwd: &Path) -> PathBuf {
    let root = find_git_repo_root(cwd).unwrap_or_else(|| cwd.to_path_buf());
    root.canonicalize().unwrap_or(root)
}

fn help_text() -> String {
    format!(
        "\
Usage:
  {APP_NAME} memory [stats] [--json]
  {APP_NAME} memory search <query...> [--json]
  {APP_NAME} memory rebuild [--json]
  {APP_NAME} memory prune [--json]
  {APP_NAME} memory reset [--json]

Manage Dusk's local native memory (workspace + global SQLite FTS5/vector index and Markdown mirrors).

Subcommands:
  stats    Show note, link, vector, source, and disk usage counts (default)
  search   Run a hybrid search against the current workspace and global memory
  rebuild  Rebuild index.sqlite from Markdown notes under memory/notes/
  prune    Checkpoint WAL, VACUUM index.sqlite, and remove empty directories
  reset    Remove all AI memory across all workspaces, global scope, and agent memory

Options:
  --json   Output machine-readable JSON
  -h, --help  Show this help
"
    )
}

fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    if bytes as f64 >= MIB {
        format!("{:.2} MiB", bytes as f64 / MIB)
    } else if bytes as f64 >= KIB {
        format!("{:.1} KiB", bytes as f64 / KIB)
    } else {
        format!("{bytes} B")
    }
}

/// Dispatch `dusk memory ...` when `raw[0] == "memory"`. Returns `None` for other invocations.
pub async fn run_memory_command(raw: &[String], cwd: &Path, agent_dir: &Path) -> Option<CommandOutput> {
    if raw.first().map(String::as_str) != Some("memory") {
        return None;
    }
    Some(execute(&raw[1..], cwd, agent_dir).await)
}

async fn execute(args: &[String], cwd: &Path, agent_dir: &Path) -> CommandOutput {
    let mut json_output = false;
    let mut positional: Vec<&str> = Vec::new();
    let mut after_sep = false;

    for arg in args {
        if !after_sep {
            match arg.as_str() {
                "--" => {
                    after_sep = true;
                    continue;
                }
                "-h" | "--help" => return CommandOutput { code: 0, stdout: help_text(), stderr: String::new() },
                "--json" => {
                    json_output = true;
                    continue;
                }
                other if other.starts_with('-') => {
                    return CommandOutput {
                        code: 1,
                        stdout: String::new(),
                        stderr: format!("Unknown option for `{APP_NAME} memory`: {other}\n"),
                    };
                }
                _ => {}
            }
        }
        positional.push(arg.as_str());
    }

    let subcommand = positional.first().copied().unwrap_or("stats");
    let workspace = dusk_memory::workspace_key(&workspace_root(cwd));

    match subcommand {
        "stats" => {
            if positional.len() > 1 {
                return CommandOutput {
                    code: 1,
                    stdout: String::new(),
                    stderr: format!("Usage: {APP_NAME} memory stats [--json]\n"),
                };
            }
            match dusk_memory::stats(agent_dir, workspace).await {
                Ok(stats) => {
                    let stdout = if json_output {
                        format!("{}\n", serde_json::to_string_pretty(&stats).unwrap_or_default())
                    } else {
                        let total_bytes = stats.db_bytes + stats.notes_bytes + stats.source_bytes;
                        format!(
                            "Memory directory: {}\n\
                             Notes:            {} total ({} workspace, {} global, {} workspaces)\n\
                             Index:            {} links, {} vectors\n\
                             Archived sources: {} files ({})\n\
                             Disk usage:       {} total (db {}, notes {})\n",
                            agent_dir.join("memory").display(),
                            stats.notes_total,
                            stats.workspace_notes,
                            stats.global_notes,
                            stats.workspaces,
                            stats.links,
                            stats.vectors,
                            stats.sources,
                            format_bytes(stats.source_bytes),
                            format_bytes(total_bytes),
                            format_bytes(stats.db_bytes),
                            format_bytes(stats.notes_bytes),
                        )
                    };
                    CommandOutput { code: 0, stdout, stderr: String::new() }
                }
                Err(error) => CommandOutput {
                    code: 1,
                    stdout: String::new(),
                    stderr: format!("Failed to read memory stats: {error}\n"),
                },
            }
        }
        "search" => {
            let query = positional.get(1..).map(|parts| parts.join(" ")).unwrap_or_default();
            if query.trim().is_empty() {
                return CommandOutput {
                    code: 1,
                    stdout: String::new(),
                    stderr: format!("Usage: {APP_NAME} memory search <query...> [--json]\n"),
                };
            }
            match dusk_memory::search(agent_dir, workspace, "cli-search".into(), &query).await {
                Ok(matches) => {
                    let stdout = if json_output {
                        format!("{}\n", json!({ "query": query, "results": matches }))
                    } else if matches.trim().is_empty() {
                        "No matching memory notes.\n".to_string()
                    } else {
                        matches
                    };
                    CommandOutput { code: 0, stdout, stderr: String::new() }
                }
                Err(error) => {
                    CommandOutput { code: 1, stdout: String::new(), stderr: format!("Memory search failed: {error}\n") }
                }
            }
        }
        "rebuild" => {
            if positional.len() > 1 {
                return CommandOutput {
                    code: 1,
                    stdout: String::new(),
                    stderr: format!("Usage: {APP_NAME} memory rebuild [--json]\n"),
                };
            }
            match dusk_memory::rebuild(agent_dir).await {
                Ok(report) => {
                    let stdout = if json_output {
                        format!("{}\n", serde_json::to_string_pretty(&report).unwrap_or_default())
                    } else {
                        format!(
                            "Rebuilt memory index in {} ms: {} indexed, {} scanned, {} skipped.\n",
                            report.duration_ms, report.indexed_notes, report.scanned_files, report.skipped_files
                        )
                    };
                    CommandOutput { code: 0, stdout, stderr: String::new() }
                }
                Err(error) => CommandOutput {
                    code: 1,
                    stdout: String::new(),
                    stderr: format!("Memory rebuild failed: {error}\n"),
                },
            }
        }
        "prune" => {
            if positional.len() > 1 {
                return CommandOutput {
                    code: 1,
                    stdout: String::new(),
                    stderr: format!("Usage: {APP_NAME} memory prune [--json]\n"),
                };
            }
            match dusk_memory::prune(agent_dir).await {
                Ok(report) => {
                    let stdout = if json_output {
                        format!("{}\n", serde_json::to_string_pretty(&report).unwrap_or_default())
                    } else {
                        format!(
                            "Compacted memory database: {} -> {} ({} empty directories removed).\n",
                            format_bytes(report.db_bytes_before),
                            format_bytes(report.db_bytes_after),
                            report.removed_empty_dirs
                        )
                    };
                    CommandOutput { code: 0, stdout, stderr: String::new() }
                }
                Err(error) => {
                    CommandOutput { code: 1, stdout: String::new(), stderr: format!("Memory prune failed: {error}\n") }
                }
            }
        }
        "reset" => {
            if positional.len() > 1 {
                return CommandOutput {
                    code: 1,
                    stdout: String::new(),
                    stderr: format!("Usage: {APP_NAME} memory reset [--json]\n"),
                };
            }
            let extra = vec![
                cwd.join(".pi/agent-memory"),
                cwd.join(".pi/agent-memory-local"),
                cwd.join(".dusk/agent-memory"),
                cwd.join(".dusk/agent-memory-local"),
            ];
            match crate::agent_session::memory::reset_all_memory_dirs(agent_dir, extra).await {
                Ok(report) => {
                    let stdout = if json_output {
                        format!("{}\n", serde_json::to_string_pretty(&report).unwrap_or_default())
                    } else {
                        format!(
                            "Reset all AI memory: {} notes, {} markdown files, {} archived sources, {} agent memory files removed.\n",
                            report.native.deleted_notes,
                            report.native.deleted_markdown_files,
                            report.native.deleted_sources,
                            report.agent_memory_files,
                        )
                    };
                    CommandOutput { code: 0, stdout, stderr: String::new() }
                }
                Err(error) => {
                    CommandOutput { code: 1, stdout: String::new(), stderr: format!("Memory reset failed: {error}\n") }
                }
            }
        }
        other => CommandOutput {
            code: 1,
            stdout: String::new(),
            stderr: format!("Unknown `{APP_NAME} memory` subcommand: {other}\n\n{}", help_text()),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn memory_cli_reports_empty_stats_and_rebuilds_from_markdown() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("project");
        let agent_dir = dir.path().join("agent");
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::create_dir_all(&agent_dir).unwrap();

        let empty =
            run_memory_command(&["memory".into(), "stats".into(), "--json".into()], &cwd, &agent_dir).await.unwrap();
        assert_eq!(empty.code, 0, "{}", empty.stderr);
        let parsed: dusk_memory::MemoryStats = serde_json::from_str(&empty.stdout).unwrap();
        assert_eq!(parsed.notes_total, 0);

        let ws = dusk_memory::workspace_key(&workspace_root(&cwd));
        let memory_root = agent_dir.join("memory");
        std::fs::create_dir_all(&memory_root).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&memory_root, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let md_dir = memory_root.join("notes").join(&ws).join("2026/12/07");
        std::fs::create_dir_all(&md_dir).unwrap();
        std::fs::write(
            md_dir.join("demo-abc.md"),
            "# Demo note\n\n- Date: 2026-12-07T01:00:00.000Z\n- Status: finished\n- Session: s1\n- Entry: e1\n- Files: src/main.rs\n- Topics: cli, rust\n\n## Details\n\nFast rebuild test\n\n## Observed activity\n\ntest\n",
        )
        .unwrap();

        let rebuilt =
            run_memory_command(&["memory".into(), "rebuild".into(), "--json".into()], &cwd, &agent_dir).await.unwrap();
        assert_eq!(rebuilt.code, 0, "{}", rebuilt.stderr);
        let report: dusk_memory::RebuildStats = serde_json::from_str(&rebuilt.stdout).unwrap();
        assert_eq!(report.indexed_notes, 1);

        let stats =
            run_memory_command(&["memory".into(), "stats".into(), "--json".into()], &cwd, &agent_dir).await.unwrap();
        assert_eq!(stats.code, 0, "{}", stats.stderr);
        let after: dusk_memory::MemoryStats = serde_json::from_str(&stats.stdout).unwrap();
        assert_eq!(after.notes_total, 1);
        assert_eq!(after.workspace_notes, 1);

        let found =
            run_memory_command(&["memory".into(), "search".into(), "rebuild".into()], &cwd, &agent_dir).await.unwrap();
        assert_eq!(found.code, 0, "{}", found.stderr);
        assert!(found.stdout.contains("Demo note"), "{}", found.stdout);

        let pruned =
            run_memory_command(&["memory".into(), "prune".into(), "--json".into()], &cwd, &agent_dir).await.unwrap();
        assert_eq!(pruned.code, 0, "{}", pruned.stderr);

        let user_agent_mem = agent_dir.join("agent-memory/reviewer");
        let project_agent_mem = cwd.join(".pi/agent-memory/explorer");
        std::fs::create_dir_all(&user_agent_mem).unwrap();
        std::fs::create_dir_all(&project_agent_mem).unwrap();
        std::fs::write(user_agent_mem.join("MEMORY.md"), "user agent memory").unwrap();
        std::fs::write(project_agent_mem.join("MEMORY.md"), "project agent memory").unwrap();

        let reset =
            run_memory_command(&["memory".into(), "reset".into(), "--json".into()], &cwd, &agent_dir).await.unwrap();
        assert_eq!(reset.code, 0, "{}", reset.stderr);
        let parsed_reset: serde_json::Value = serde_json::from_str(&reset.stdout).unwrap();
        assert_eq!(parsed_reset["native"]["deleted_notes"], 1);
        assert_eq!(parsed_reset["native"]["deleted_markdown_files"], 1);
        assert_eq!(parsed_reset["agent_memory_files"], 2);
        assert!(!user_agent_mem.exists());
        assert!(!project_agent_mem.exists());

        let after_reset =
            run_memory_command(&["memory".into(), "stats".into(), "--json".into()], &cwd, &agent_dir).await.unwrap();
        assert_eq!(after_reset.code, 0, "{}", after_reset.stderr);
        let cleared: dusk_memory::MemoryStats = serde_json::from_str(&after_reset.stdout).unwrap();
        assert_eq!(cleared.notes_total, 0);
    }
}
