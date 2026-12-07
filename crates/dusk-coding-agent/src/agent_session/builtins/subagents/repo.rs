use std::fs::{self, File};
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context as _, bail, ensure};
use async_trait::async_trait;
use globset::GlobBuilder;
use pi_agent::{AgentTool, AgentToolResult, SharedTool, ToolAnnotations, ToolUpdateCallback};
use regex::RegexBuilder;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use super::{AgentSession, TOOL_NAME, lock};

pub(super) const DEFAULT_LINE_LIMIT: u64 = 50;
const READ_ONLY: ToolAnnotations = ToolAnnotations {
    read_only_hint: Some(true),
    destructive_hint: Some(false),
    idempotent_hint: Some(true),
    open_world_hint: Some(false),
};

#[derive(Clone, Copy)]
pub(super) enum RepoKind {
    Read,
    Ls,
    Find,
    Grep,
}

impl RepoKind {
    const ALL: [Self; 4] = [Self::Read, Self::Ls, Self::Find, Self::Grep];

    fn name(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Ls => "ls",
            Self::Find => "find",
            Self::Grep => "grep",
        }
    }
}

pub(super) fn repo_tools(session: &AgentSession, cwd: &Path) -> anyhow::Result<Vec<SharedTool>> {
    let uses_stock_defaults = session.settings().default_tools().is_none();
    let kinds: Vec<_> = {
        let tools = lock(&session.tools);
        ensure!(tools.is_allowed(TOOL_NAME), "Agent is excluded by the session tool policy");
        let active = tools.registry.active_names();
        RepoKind::ALL
            .into_iter()
            .filter(|kind| {
                let name = kind.name();
                tools.is_allowed(name)
                    && if tools.uses_default_tools && uses_stock_defaults {
                        tools
                            .default_tool_modifiers
                            .iter()
                            .rev()
                            .find(|entry| entry.get(1..) == Some(name))
                            .is_none_or(|entry| entry.starts_with('+'))
                    } else {
                        active.iter().any(|active| active == name)
                    }
            })
            .collect()
    };
    if kinds.is_empty() {
        return Ok(Vec::new());
    }
    let root = Arc::new(cwd.canonicalize().context("Cannot resolve repository directory")?);
    Ok(kinds.into_iter().map(|kind| Arc::new(RepoTool { kind, root: root.clone() }) as SharedTool).collect())
}

pub(super) struct RepoTool {
    pub(super) kind: RepoKind,
    pub(super) root: Arc<PathBuf>,
}

impl RepoTool {
    pub(super) fn path(&self, path: &str) -> anyhow::Result<PathBuf> {
        let path = Path::new(path);
        let root = self.root.as_path();
        let relative = if path.is_absolute() {
            path.strip_prefix(root)
                .with_context(|| format!("Absolute repository path must stay inside {}", root.display()))?
        } else {
            path
        };
        let mut resolved = root.to_path_buf();
        for component in relative.components() {
            match component {
                Component::CurDir => {}
                // A standalone Windows drive prefix could replace the root in `push`.
                Component::Normal(name) if visible(name) && Path::new(name).file_name() == Some(name) => {
                    resolved.push(name);
                    let meta = fs::symlink_metadata(&resolved).context("Repository path does not exist")?;
                    ensure!(
                        !meta.is_symlink() && (meta.is_file() || meta.is_dir()),
                        "Repository path must be a regular file or directory, without symlinks"
                    );
                }
                _ => bail!("Repository path must not contain '..', .git, .pi, or other restricted entries"),
            }
        }
        Ok(resolved)
    }

    fn relative(&self, path: &Path) -> String {
        path.strip_prefix(self.root.as_ref()).unwrap_or(path).display().to_string()
    }
}

fn visible(name: &std::ffi::OsStr) -> bool {
    let name = name.to_string_lossy();
    let lower = name.to_ascii_lowercase();
    !matches!(lower.as_str(), ".git" | ".pi" | ".aws" | ".ssh" | ".gnupg" | ".env" | "auth.json" | "credentials.json")
        && !lower.starts_with(".env.")
        && !lower.ends_with(".pem")
        && !lower.ends_with(".key")
}

fn load_text(path: &Path) -> anyhow::Result<String> {
    let meta = fs::symlink_metadata(path)?;
    ensure!(!meta.is_symlink() && meta.is_file(), "Not a regular repository file");
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    File::open(path)?.read_to_end(&mut bytes)?;
    ensure!(!bytes.contains(&0), "Only text files are supported");
    String::from_utf8(bytes).context("Repository file is not UTF-8 text")
}

struct Lines {
    text: String,
    count: usize,
    limit: usize,
    truncated: bool,
}

impl Lines {
    fn new(limit: usize) -> Self {
        Self { text: String::new(), count: 0, limit, truncated: false }
    }

    fn push(&mut self, line: &str) -> bool {
        if self.count == self.limit {
            self.truncated = true;
            return false;
        }
        self.text.push_str(line);
        self.text.push('\n');
        self.count += 1;
        true
    }

    fn result(mut self) -> AgentToolResult {
        if self.truncated {
            self.text
                .push_str(&format!("\n[inspection limit reached: {} lines; retry with a larger limit]", self.limit));
        }
        if self.text.is_empty() {
            self.text.push_str("(no results)");
        }
        AgentToolResult::text(self.text)
    }
}

#[async_trait]
impl AgentTool for RepoTool {
    fn name(&self) -> &str {
        self.kind.name()
    }

    fn annotations(&self) -> Option<&ToolAnnotations> {
        Some(&READ_ONLY)
    }

    fn description(&self) -> &str {
        match self.kind {
            RepoKind::Read => "Read numbered UTF-8 lines from a repository file",
            RepoKind::Ls => "List entries in a repository directory without following symlinks",
            RepoKind::Find => "Find repository paths using a glob; respects local ignore rules",
            RepoKind::Grep => {
                "Find numbered lines using a Rust regex in repository text files; respects local ignore rules"
            }
        }
    }

    fn parameters(&self) -> Value {
        let mut properties = json!({
            "path": {"type":"string", "description":"Relative path or absolute path inside the repository (default: .)"},
            "limit": {"type":"integer", "minimum":1}
        });
        let required = match self.kind {
            RepoKind::Read => {
                properties["offset"] = json!({"type":"integer", "minimum":1});
                vec!["path"]
            }
            RepoKind::Find | RepoKind::Grep => {
                properties["pattern"] = json!({"type":"string", "minLength":1});
                vec!["pattern"]
            }
            RepoKind::Ls => Vec::new(),
        };
        json!({"type":"object", "properties":properties, "required":required, "additionalProperties":false})
    }

    async fn execute(
        &self,
        _call_id: &str,
        args: Value,
        cancel: CancellationToken,
        _on_update: ToolUpdateCallback,
    ) -> anyhow::Result<AgentToolResult> {
        ensure!(!cancel.is_cancelled(), "Agent cancelled");
        let path = self.path(args["path"].as_str().unwrap_or("."))?;
        let limit = args["limit"].as_u64().unwrap_or(DEFAULT_LINE_LIMIT).max(1) as usize;
        let mut output = Lines::new(limit);
        match self.kind {
            RepoKind::Read => {
                let offset = args["offset"].as_u64().unwrap_or(1).max(1) as usize;
                for (number, line) in load_text(&path)?.lines().enumerate().skip(offset - 1) {
                    if !output.push(&format!("{}: {}", number + 1, line)) {
                        break;
                    }
                }
            }
            RepoKind::Ls => {
                let mut entries = Vec::new();
                for (index, entry) in fs::read_dir(path)?.enumerate() {
                    checkpoint(index, &cancel).await?;
                    if entries.len() > limit {
                        output.truncated = true;
                        break;
                    }
                    let entry = entry?;
                    let kind = entry.file_type()?;
                    if visible(&entry.file_name()) && (kind.is_file() || kind.is_dir()) {
                        entries.push(format!(
                            "{}{}",
                            entry.file_name().to_string_lossy(),
                            if kind.is_dir() { "/" } else { "" }
                        ));
                    }
                }
                entries.sort_unstable();
                let truncated = output.truncated;
                for entry in entries {
                    if !output.push(&entry) {
                        break;
                    }
                }
                output.truncated |= truncated;
            }
            RepoKind::Find | RepoKind::Grep => {
                let pattern = args["pattern"].as_str().unwrap_or_default();
                ensure!(!pattern.is_empty(), "Repository pattern must not be empty");
                self.search(&path, pattern, &mut output, &cancel).await?;
            }
        }
        ensure!(!cancel.is_cancelled(), "Agent cancelled");
        Ok(output.result())
    }
}

impl RepoTool {
    async fn search(
        &self,
        path: &Path,
        pattern: &str,
        output: &mut Lines,
        cancel: &CancellationToken,
    ) -> anyhow::Result<()> {
        let glob = if matches!(self.kind, RepoKind::Find) {
            Some(GlobBuilder::new(pattern).literal_separator(true).build()?.compile_matcher())
        } else {
            None
        };
        let regex =
            if glob.is_none() { Some(RegexBuilder::new(pattern).size_limit(1024 * 1024).build()?) } else { None };
        let walker = ignore::WalkBuilder::new(path)
            .parents(false)
            .require_git(false)
            .git_global(false)
            .hidden(false)
            .filter_entry(|entry| visible(entry.file_name()))
            .build();
        for (index, entry) in walker.enumerate() {
            checkpoint(index, cancel).await?;
            let Ok(entry) = entry else { continue };
            let Some(kind) = entry.file_type() else { continue };
            if !(kind.is_file() || kind.is_dir()) || (entry.depth() == 0 && kind.is_dir()) {
                continue;
            }
            let relative = self.relative(entry.path());
            if let Some(glob) = &glob {
                if (glob.is_match(&relative) || glob.is_match(Path::new(entry.file_name()))) && !output.push(&relative)
                {
                    break;
                }
            } else if let Some(regex) = &regex
                && kind.is_file()
            {
                let Ok(text) = load_text(entry.path()) else { continue };
                for (number, line) in text.lines().enumerate() {
                    if regex.is_match(line) && !output.push(&format!("{relative}:{}: {line}", number + 1)) {
                        break;
                    }
                }
                if output.truncated {
                    break;
                }
            }
        }
        Ok(())
    }
}

async fn checkpoint(index: usize, cancel: &CancellationToken) -> anyhow::Result<()> {
    if index % 16 == 0 {
        tokio::task::yield_now().await;
    }
    ensure!(!cancel.is_cancelled(), "Agent cancelled");
    Ok(())
}
