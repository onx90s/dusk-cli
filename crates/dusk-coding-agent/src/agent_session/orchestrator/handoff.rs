//! Structured Markdown handoff artifacts (`.dusk/orchestrator/<code>-<project>/`) and prompt
//! templates so every model communicates through clear, compact `.md` documents rather than
//! relying on private reasoning/thinking tokens that other models cannot inspect.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};
use serde::{Deserialize, Serialize};

use super::{OrchestratorRole, ResolvedRoster};

/// Target worker for a task or correction.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerAssignee {
    #[serde(alias = "executor_principal", alias = "complex", alias = "model2", alias = "primary")]
    Builder,
    #[serde(alias = "executor_rapido", alias = "simple", alias = "fast", alias = "model3", alias = "light")]
    FastWorker,
}

impl WorkerAssignee {
    pub fn role(self) -> OrchestratorRole {
        match self {
            Self::Builder => OrchestratorRole::Builder,
            Self::FastWorker => OrchestratorRole::FastWorker,
        }
    }
}

/// One implementation task emitted by the Planejador / Revisor inside `01-plano.md`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskSpec {
    pub id: String,
    pub title: String,
    #[serde(default = "default_builder")]
    pub assignee: WorkerAssignee,
    #[serde(default, alias = "dependsOn", alias = "dependencies")]
    pub depends_on: Vec<String>,
    #[serde(default)]
    pub files: Vec<String>,
    #[serde(default)]
    pub details: String,
}

fn default_builder() -> WorkerAssignee {
    WorkerAssignee::Builder
}

/// One concrete fix emitted by the Planejador / Revisor inside `revisao.md`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FixSpec {
    pub id: String,
    #[serde(default = "default_builder")]
    pub assignee: WorkerAssignee,
    pub title: String,
    #[serde(default)]
    pub instructions: String,
}

/// Structured review verdict emitted by the Planejador / Revisor.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewVerdict {
    pub approved: bool,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub fixes: Vec<FixSpec>,
}

/// Compact metadata kept in memory for a completed task/fix delivery so subsequent briefings stay
/// small (`O(deps)` instead of `O(N²)`), while the full `.md` remains persisted on disk.
#[derive(Clone, Debug)]
pub struct DeliverySummary {
    pub task_id: String,
    pub title: String,
    pub role: OrchestratorRole,
    pub rel_path: String,
    pub changed_files: Vec<String>,
    pub compact_body: String,
}

/// Decision made by the lightweight conversational front-door (cheapest model).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FrontdoorDecision {
    /// Greeting, small talk, or direct Q&A that needs no workspace/code orchestration.
    DirectReply(String),
    /// Workspace/code task that should run through the multi-model pipeline.
    Delegate { project_slug: String, intro: String },
}

/// Execution status persisted per task inside `<run>/state.json`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    Pending,
    Done,
    Failed,
}

/// Per-task checkpoint record persisted in `<run>/state.json` so interrupted runs can resume.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskCheckpoint {
    pub id: String,
    pub title: String,
    pub assignee: WorkerAssignee,
    pub status: TaskStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_rel: Option<String>,
    #[serde(default)]
    pub changed_files: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compact_body: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Lightweight run checkpoint stored at `.dusk/orchestrator/<code>-<slug>/state.json`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RunCheckpoint {
    pub run_id: String,
    pub folder_name: String,
    pub project_slug: String,
    pub user_prompt: String,
    /// `"planning"`, `"executing"`, `"reviewing"`, `"completed"`, `"failed"`, or `"aborted"`.
    pub phase: String,
    pub plan_ready: bool,
    #[serde(default)]
    pub tasks: Vec<TaskCheckpoint>,
    pub updated_at_ms: i64,
}

impl RunCheckpoint {
    pub fn is_resumable(&self) -> bool {
        if !self.plan_ready || self.phase == "completed" {
            return false;
        }
        matches!(self.phase.as_str(), "failed" | "aborted" | "executing" | "reviewing")
            || self.tasks.iter().any(|t| t.status != TaskStatus::Done)
    }

    pub fn done_count(&self) -> usize {
        self.tasks.iter().filter(|t| t.status == TaskStatus::Done).count()
    }
}

/// Best-effort: add `.dusk/orchestrator/` to `<git-dir>/info/exclude` so handoff folders never
/// pollute `git status` without touching the repository's tracked `.gitignore`.
pub fn ensure_git_info_exclude(cwd: &Path) {
    let Some(git_dir) = resolve_git_dir(cwd) else {
        return;
    };
    let info_dir = git_dir.join("info");
    if fs::create_dir_all(&info_dir).is_err() {
        return;
    }
    let exclude_path = info_dir.join("exclude");
    let existing = fs::read_to_string(&exclude_path).unwrap_or_default();
    let entry = ".dusk/orchestrator/";
    if existing.lines().any(|line| {
        let trimmed = line.trim();
        trimmed == entry || trimmed == ".dusk/orchestrator" || trimmed == ".dusk/" || trimmed == ".dusk"
    }) {
        return;
    }
    let mut updated = existing;
    if !updated.is_empty() && !updated.ends_with('\n') {
        updated.push('\n');
    }
    updated.push_str("# Dusk orchestrator handoff artifacts\n.dusk/orchestrator/\n");
    let _ = fs::write(exclude_path, updated);
}

fn resolve_git_dir(cwd: &Path) -> Option<PathBuf> {
    let dot_git = cwd.join(".git");
    if dot_git.is_dir() {
        return Some(dot_git);
    }
    if dot_git.is_file()
        && let Ok(content) = fs::read_to_string(&dot_git)
        && let Some(raw) = content.trim().strip_prefix("gitdir:")
    {
        let path = PathBuf::from(raw.trim());
        return Some(if path.is_absolute() { path } else { cwd.join(path) });
    }
    None
}

/// On-disk Markdown workspace for one orchestrated run:
/// `<cwd>/.dusk/orchestrator/<code>-<project-slug>/` with organized subfolders created lazily:
/// - `00-brief.md`
/// - `01-plano.md`
/// - `02-execucao/<id>-<slug>-brief.md` & `<id>-<slug>-entrega.md`
/// - `03-revisao/rodada-<N>/verificacao.md`, `revisao.md`, and `correcoes/...` (when needed)
#[derive(Clone, Debug)]
pub struct HandoffDir {
    pub root: PathBuf,
    pub relative_root: String,
    pub run_id: String,
    pub folder_name: String,
}

impl HandoffDir {
    #[cfg(test)]
    pub fn create(cwd: &Path, run_id: &str) -> Result<Self> {
        Self::create_named(cwd, run_id, "")
    }

    pub fn create_named(cwd: &Path, run_id: &str, project_hint: &str) -> Result<Self> {
        let code = short_run_code(run_id);
        let slug = derive_project_slug(project_hint);
        let folder_name = if slug.is_empty() { code } else { format!("{code}-{slug}") };
        let base = cwd.join(".dusk").join("orchestrator");
        let mut final_name = folder_name.clone();
        let mut root = base.join(&final_name);
        if root.exists() {
            for suffix in 2..=99 {
                let candidate = format!("{folder_name}-{suffix}");
                let candidate_path = base.join(&candidate);
                if !candidate_path.exists() {
                    final_name = candidate;
                    root = candidate_path;
                    break;
                }
            }
        }
        fs::create_dir_all(&root)
            .with_context(|| format!("Failed to create orchestrator handoff directory {}", root.display()))?;
        ensure_git_info_exclude(cwd);
        let relative_root = format!(".dusk/orchestrator/{final_name}");
        Ok(Self { root, relative_root, run_id: run_id.to_string(), folder_name: final_name })
    }

    pub fn from_existing(cwd: &Path, checkpoint: &RunCheckpoint) -> Self {
        let root = cwd.join(".dusk").join("orchestrator").join(&checkpoint.folder_name);
        let relative_root = format!(".dusk/orchestrator/{}", checkpoint.folder_name);
        Self { root, relative_root, run_id: checkpoint.run_id.clone(), folder_name: checkpoint.folder_name.clone() }
    }

    pub fn state_path(&self) -> PathBuf {
        self.root.join("state.json")
    }

    pub fn write_checkpoint(&self, checkpoint: &RunCheckpoint) -> Result<()> {
        let body = serde_json::to_string_pretty(checkpoint)?;
        let path = self.state_path();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let tmp = self.root.join(".state.json.tmp");
        fs::write(&tmp, body).with_context(|| format!("Failed to write {}", tmp.display()))?;
        fs::rename(&tmp, &path).with_context(|| format!("Failed to replace {}", path.display()))
    }

    /// Find the most recently updated incomplete run under `<cwd>/.dusk/orchestrator/*/state.json`
    /// that already has a valid `01-plano.md` on disk and can be resumed.
    pub fn find_latest_resumable(cwd: &Path) -> Option<(Self, RunCheckpoint)> {
        let base = cwd.join(".dusk").join("orchestrator");
        let entries = fs::read_dir(&base).ok()?;
        let mut best: Option<(Self, RunCheckpoint)> = None;
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let state_path = path.join("state.json");
            let Ok(raw) = fs::read_to_string(&state_path) else {
                continue;
            };
            let Ok(cp) = serde_json::from_str::<RunCheckpoint>(&raw) else {
                continue;
            };
            if !cp.is_resumable() || !path.join("01-plano.md").is_file() {
                continue;
            }
            let is_newer = best.as_ref().is_none_or(|(_, current)| cp.updated_at_ms > current.updated_at_ms);
            if is_newer {
                let handoff = Self::from_existing(cwd, &cp);
                best = Some((handoff, cp));
            }
        }
        best
    }

    pub fn brief_path(&self) -> PathBuf {
        self.root.join("00-brief.md")
    }

    pub fn plan_path(&self) -> PathBuf {
        self.root.join("01-plano.md")
    }

    pub fn task_brief_path(&self, task_id: &str, title: &str) -> PathBuf {
        self.root.join("02-execucao").join(format!("{}-{}-brief.md", sanitize_slug(task_id), short_title_slug(title)))
    }

    pub fn task_delivery_path(&self, task_id: &str, title: &str) -> PathBuf {
        self.root.join("02-execucao").join(format!("{}-{}-entrega.md", sanitize_slug(task_id), short_title_slug(title)))
    }

    pub fn review_dir(&self, round: u8) -> PathBuf {
        self.root.join("03-revisao").join(format!("rodada-{round}"))
    }

    pub fn verification_path(&self, round: u8) -> PathBuf {
        self.review_dir(round).join("verificacao.md")
    }

    pub fn review_path(&self, round: u8) -> PathBuf {
        self.review_dir(round).join("revisao.md")
    }

    pub fn fix_brief_path(&self, round: u8, fix_id: &str, title: &str) -> PathBuf {
        self.review_dir(round).join("correcoes").join(format!(
            "{}-{}-brief.md",
            sanitize_slug(fix_id),
            short_title_slug(title)
        ))
    }

    pub fn fix_delivery_path(&self, round: u8, fix_id: &str, title: &str) -> PathBuf {
        self.review_dir(round).join("correcoes").join(format!(
            "{}-{}-entrega.md",
            sanitize_slug(fix_id),
            short_title_slug(title)
        ))
    }

    pub fn write_markdown(&self, path: &Path, content: &str) -> Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(path, content).with_context(|| format!("Failed to write {}", path.display()))
    }

    pub fn write_brief(
        &self,
        user_prompt: &str,
        prior_context: Option<&str>,
        roster: &ResolvedRoster,
    ) -> Result<String> {
        let mut md = String::new();
        md.push_str(&format!("# Brief do Orquestrador (`{}`)\n\n", self.folder_name));
        md.push_str(&format!("- **Run ID**: `{}`\n", self.run_id));
        md.push_str("## Elenco configurado\n\n");
        md.push_str(&format!("- **Planejador / Revisor**: `{}`\n", roster.planner.display_with_thinking()));
        md.push_str(&format!("- **Executor Principal**: `{}`\n", roster.builder.display_with_thinking()));
        md.push_str(&format!("- **Executor Rápido**: `{}`\n", roster.fast_worker.display_with_thinking()));
        md.push_str(&format!("- **Limite de rodadas de revisão**: `{}`\n\n", roster.max_review_rounds));
        md.push_str("## Pedido do usuário\n\n");
        md.push_str(user_prompt.trim());
        md.push('\n');
        if let Some(history) = prior_context.filter(|text| !text.trim().is_empty()) {
            md.push_str("\n## Contexto recente da conversa\n\n");
            md.push_str(history.trim());
            md.push('\n');
        }
        self.write_markdown(&self.brief_path(), &md)?;
        Ok(md)
    }

    pub fn list_artifacts(&self) -> Vec<String> {
        let mut files = Vec::new();
        collect_md(&self.root, &self.root, &self.relative_root, &mut files);
        files.sort();
        files
    }
}

fn collect_md(root: &Path, dir: &Path, rel_prefix: &str, out: &mut Vec<String>) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_md(root, &path, rel_prefix, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("md")
            && let Ok(rel) = path.strip_prefix(root)
        {
            out.push(format!("{rel_prefix}/{}", rel.to_string_lossy().replace('\\', "/")));
        }
    }
}

/// Extract a concise 6-character code from `run_id` (using the random tail of UUIDv7 so runs
/// started in the same second stay distinct and readable).
pub fn short_run_code(run_id: &str) -> String {
    let alnum: String = run_id.chars().filter(|c| c.is_ascii_alphanumeric()).map(|c| c.to_ascii_lowercase()).collect();
    if alnum.len() <= 6 {
        return if alnum.is_empty() { "run".to_string() } else { alnum };
    }
    alnum[alnum.len() - 6..].to_string()
}

fn fold_latin_char(ch: char) -> char {
    match ch {
        'á' | 'à' | 'â' | 'ã' | 'ä' | 'Á' | 'À' | 'Â' | 'Ã' | 'Ä' => 'a',
        'é' | 'è' | 'ê' | 'ë' | 'É' | 'È' | 'Ê' | 'Ë' => 'e',
        'í' | 'ì' | 'î' | 'ï' | 'Í' | 'Ì' | 'Î' | 'Ï' => 'i',
        'ó' | 'ò' | 'ô' | 'õ' | 'ö' | 'Ó' | 'Ò' | 'Ô' | 'Õ' | 'Ö' => 'o',
        'ú' | 'ù' | 'û' | 'ü' | 'Ú' | 'Ù' | 'Û' | 'Ü' => 'u',
        'ç' | 'Ç' => 'c',
        'ñ' | 'Ñ' => 'n',
        other => other,
    }
}

const SLUG_STOPWORDS: &[&str] = &[
    "crie",
    "criar",
    "faca",
    "fazer",
    "faz",
    "monta",
    "monte",
    "montar",
    "gera",
    "gere",
    "gerar",
    "construa",
    "construir",
    "implemente",
    "implementar",
    "adiciona",
    "adicione",
    "adicionar",
    "corrija",
    "corrigir",
    "arrume",
    "arrumar",
    "ajude",
    "quero",
    "preciso",
    "pode",
    "por",
    "favor",
    "um",
    "uma",
    "uns",
    "umas",
    "para",
    "pra",
    "com",
    "usando",
    "use",
    "em",
    "no",
    "na",
    "nos",
    "nas",
    "do",
    "da",
    "dos",
    "das",
    "de",
    "que",
    "o",
    "a",
    "os",
    "as",
    "e",
    "ou",
    "me",
    "meu",
    "minha",
    "esse",
    "essa",
    "este",
    "esta",
    "isso",
    "aqui",
    "novo",
    "nova",
    "zero",
    "create",
    "make",
    "build",
    "write",
    "add",
    "fix",
    "please",
    "the",
    "an",
    "with",
    "using",
    "for",
    "and",
    "to",
    "in",
    "of",
    "from",
    "scratch",
];

/// Derive a clean, human-readable kebab-case project slug (e.g. `casa-3d-threejs`) from either a
/// front-door slug hint or the raw user prompt.
pub fn derive_project_slug(hint: &str) -> String {
    let cleaned = hint.trim();
    if cleaned.is_empty() {
        return "projeto".to_string();
    }
    let normalized: String = cleaned
        .chars()
        .map(fold_latin_char)
        .map(|ch| if ch.is_ascii_alphanumeric() { ch.to_ascii_lowercase() } else { ' ' })
        .collect();
    let words: Vec<&str> = normalized.split_whitespace().collect();
    if words.is_empty() {
        return "projeto".to_string();
    }
    let filtered: Vec<&str> = words.iter().copied().filter(|w| !SLUG_STOPWORDS.contains(w) && w.len() > 1).collect();
    let chosen = if filtered.is_empty() { words } else { filtered };

    let mut slug = String::new();
    for word in chosen.into_iter().take(5) {
        if !slug.is_empty() {
            if slug.len() + 1 + word.len() > 36 {
                break;
            }
            slug.push('-');
        } else if word.len() > 36 {
            slug.push_str(&word[..36]);
            break;
        }
        slug.push_str(word);
    }
    let trimmed = slug.trim_matches('-');
    if trimmed.is_empty() { "projeto".to_string() } else { trimmed.to_string() }
}

fn short_title_slug(title: &str) -> String {
    let normalized: String = title
        .chars()
        .map(fold_latin_char)
        .map(|ch| if ch.is_ascii_alphanumeric() { ch.to_ascii_lowercase() } else { ' ' })
        .collect();
    let mut slug = String::new();
    for word in normalized.split_whitespace().take(4) {
        if !slug.is_empty() {
            if slug.len() + 1 + word.len() > 28 {
                break;
            }
            slug.push('-');
        } else if word.len() > 28 {
            slug.push_str(&word[..28]);
            break;
        }
        slug.push_str(word);
    }
    let trimmed = slug.trim_matches('-');
    if trimmed.is_empty() { "tarefa".to_string() } else { trimmed.to_string() }
}

fn sanitize_slug(raw: &str) -> String {
    let mut out = String::new();
    for ch in raw.chars().map(fold_latin_char) {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            out.push(ch.to_ascii_lowercase());
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    let trimmed = out.trim_matches('-');
    if trimmed.is_empty() { "item".to_string() } else { trimmed.to_string() }
}

/// Schedule tasks into parallel execution waves based on `depends_on` and disjoint target `files`.
/// - Independent tasks with disjoint non-empty `files` run in the same wave in parallel.
/// - Tasks with empty `files` run solo in their wave so they cannot race with concurrent edits.
/// - Cyclic dependencies are broken deterministically so execution never deadlocks.
pub fn schedule_task_waves(tasks: &[TaskSpec]) -> Vec<Vec<usize>> {
    if tasks.is_empty() {
        return Vec::new();
    }
    let id_to_idx: HashMap<String, usize> =
        tasks.iter().enumerate().map(|(i, t)| (t.id.trim().to_ascii_lowercase(), i)).collect();

    let deps: Vec<Vec<usize>> = tasks
        .iter()
        .enumerate()
        .map(|(idx, task)| {
            task.depends_on
                .iter()
                .filter_map(|dep| id_to_idx.get(&dep.trim().to_ascii_lowercase()).copied())
                .filter(|&dep_idx| dep_idx != idx)
                .collect()
        })
        .collect();

    let norm_files: Vec<HashSet<String>> = tasks
        .iter()
        .map(|task| {
            task.files
                .iter()
                .map(|f| f.trim().replace('\\', "/").trim_start_matches("./").to_ascii_lowercase())
                .filter(|f| !f.is_empty())
                .collect()
        })
        .collect();

    let mut done = vec![false; tasks.len()];
    let mut remaining = tasks.len();
    let mut waves = Vec::new();

    while remaining > 0 {
        let ready: Vec<usize> = (0..tasks.len()).filter(|&i| !done[i] && deps[i].iter().all(|&d| done[d])).collect();

        if ready.is_empty() {
            // Break cycle deterministically: take the first remaining task solo.
            if let Some(next) = (0..tasks.len()).find(|&i| !done[i]) {
                done[next] = true;
                remaining -= 1;
                waves.push(vec![next]);
            }
            continue;
        }

        let mut wave = Vec::new();
        let mut claimed_files: HashSet<String> = HashSet::new();

        for idx in ready {
            let files = &norm_files[idx];
            if files.is_empty() {
                if wave.is_empty() {
                    wave.push(idx);
                    break;
                }
                continue;
            }
            let overlaps = files.iter().any(|f| claimed_files.contains(f));
            if !overlaps {
                claimed_files.extend(files.iter().cloned());
                wave.push(idx);
            }
        }

        if wave.is_empty()
            && let Some(first_ready) = (0..tasks.len()).find(|&i| !done[i] && deps[i].iter().all(|&d| done[d]))
        {
            wave.push(first_ready);
        }

        for &idx in &wave {
            done[idx] = true;
            remaining -= 1;
        }
        waves.push(wave);
    }

    waves
}

/// Group review fixes into parallel waves where each wave has at most one fix per role
/// (`Builder` and `FastWorker` run concurrently while preserving warm sessions per role).
pub fn schedule_fix_waves(fixes: &[FixSpec]) -> Vec<Vec<usize>> {
    let mut waves: Vec<Vec<usize>> = Vec::new();
    let mut pending: Vec<usize> = (0..fixes.len()).collect();
    while !pending.is_empty() {
        let mut wave = Vec::new();
        let mut used_roles: HashSet<OrchestratorRole> = HashSet::new();
        let mut next_pending = Vec::new();
        for idx in pending {
            let role = fixes[idx].assignee.role();
            if used_roles.insert(role) {
                wave.push(idx);
            } else {
                next_pending.push(idx);
            }
        }
        if !wave.is_empty() {
            waves.push(wave);
        }
        pending = next_pending;
    }
    waves
}

/// Outcome of parsing the `orchestrator-tasks` block from `01-plano.md`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PlanParseResult {
    /// One or more valid tasks were extracted.
    Tasks(Vec<TaskSpec>),
    /// The planner explicitly emitted `[]` (no implementation tasks needed).
    EmptyExplicit,
    /// The block was missing, truncated, or invalid JSON (should trigger recovery).
    MissingOrTruncated,
}

/// Extract the body of a fenced block such as `` ```orchestrator-tasks ... ``` ``.
/// Returns `(body, closed)` where `closed` is false if the closing fence was truncated.
pub fn extract_fenced_block_status(markdown: &str, tag: &str) -> Option<(String, bool)> {
    let needle = format!("```{tag}");
    let mut in_block = false;
    let mut captured = Vec::new();
    for line in markdown.lines() {
        let trimmed = line.trim();
        if !in_block {
            if trimmed.eq_ignore_ascii_case(&needle) || trimmed.starts_with(&format!("{needle} ")) {
                in_block = true;
            }
        } else if trimmed.starts_with("```") {
            return Some((captured.join("\n"), true));
        } else {
            captured.push(line);
        }
    }
    if in_block && !captured.is_empty() { Some((captured.join("\n"), false)) } else { None }
}

/// Extract the body of a fenced block such as `` ```orchestrator-tasks ... ``` ``.
pub fn extract_fenced_block(markdown: &str, tag: &str) -> Option<String> {
    extract_fenced_block_status(markdown, tag).map(|(body, _)| body)
}

/// Remove a fenced block such as `` ```orchestrator-tasks ... ``` `` from Markdown prose
/// before displaying a clean response to the user.
pub fn strip_fenced_block(markdown: &str, tag: &str) -> String {
    let needle = format!("```{tag}");
    let mut in_block = false;
    let mut kept = Vec::new();
    for line in markdown.lines() {
        let trimmed = line.trim();
        if !in_block {
            if trimmed.eq_ignore_ascii_case(&needle) || trimmed.starts_with(&format!("{needle} ")) {
                in_block = true;
            } else {
                kept.push(line);
            }
        } else if trimmed.starts_with("```") {
            in_block = false;
        }
    }
    kept.join("\n").trim().to_string()
}

/// Extract safe, finite verification commands from an optional ```orchestrator-verify``` block.
pub fn extract_verification_commands(plan_md: &str) -> Vec<String> {
    let Some(raw) = extract_fenced_block(plan_md, "orchestrator-verify") else {
        return Vec::new();
    };
    let mut commands = Vec::new();
    for line in raw.lines() {
        let cmd = line.trim();
        if cmd.is_empty() || cmd.starts_with('#') {
            continue;
        }
        let lower = cmd.to_ascii_lowercase();
        let looks_daemon = lower.contains("npm run dev")
            || lower.contains("yarn dev")
            || lower.contains("pnpm dev")
            || lower.contains("vite dev")
            || lower.contains("nohup ")
            || lower.contains("setsid ")
            || lower.ends_with(" &")
            || lower.contains("http.server")
            || lower.contains(" --watch");
        if !looks_daemon {
            commands.push(cmd.to_string());
        }
        if commands.len() >= 3 {
            break;
        }
    }
    commands
}

/// Try to parse a `Vec<TaskSpec>` directly or inside `{"tasks": [...]}`.
fn parse_task_json(raw: &str) -> Option<Vec<TaskSpec>> {
    let trimmed = raw.trim();
    if let Ok(tasks) = serde_json::from_str::<Vec<TaskSpec>>(trimmed) {
        return Some(normalize_tasks(tasks));
    }
    #[derive(Deserialize)]
    struct Wrapper {
        tasks: Vec<TaskSpec>,
    }
    if let Ok(wrapper) = serde_json::from_str::<Wrapper>(trimmed) {
        return Some(normalize_tasks(wrapper.tasks));
    }
    None
}

/// Salvage complete JSON task objects from a truncated `orchestrator-tasks` array as a last resort.
pub fn salvage_truncated_json_tasks(raw: &str) -> Vec<TaskSpec> {
    let mut tasks = Vec::new();
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    let mut obj_start = None;

    for (idx, ch) in raw.char_indices() {
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            '"' => in_string = true,
            '{' => {
                if depth == 0 {
                    obj_start = Some(idx);
                }
                depth += 1;
            }
            '}' if depth > 0 => {
                depth -= 1;
                if depth == 0
                    && let Some(start) = obj_start.take()
                    && let Ok(task) = serde_json::from_str::<TaskSpec>(&raw[start..=idx])
                {
                    tasks.push(task);
                }
            }
            _ => {}
        }
    }
    normalize_tasks(tasks)
}

/// Parse the task list embedded in `01-plano.md`, distinguishing an explicit `[]` from
/// a missing or truncated block so the runner can automatically recover.
pub fn parse_plan_tasks_result(plan_markdown: &str) -> PlanParseResult {
    if let Some((raw, _closed)) = extract_fenced_block_status(plan_markdown, "orchestrator-tasks") {
        if let Some(tasks) = parse_task_json(&raw) {
            return if tasks.is_empty() { PlanParseResult::EmptyExplicit } else { PlanParseResult::Tasks(tasks) };
        }
        return PlanParseResult::MissingOrTruncated;
    }
    if let Some((raw, _closed)) = extract_fenced_block_status(plan_markdown, "json")
        && let Some(tasks) = parse_task_json(&raw)
    {
        return if tasks.is_empty() { PlanParseResult::EmptyExplicit } else { PlanParseResult::Tasks(tasks) };
    }
    PlanParseResult::MissingOrTruncated
}

/// Parse the task list embedded in `01-plano.md`.
#[cfg(test)]
pub fn parse_plan_tasks(plan_markdown: &str) -> Vec<TaskSpec> {
    match parse_plan_tasks_result(plan_markdown) {
        PlanParseResult::Tasks(tasks) => tasks,
        PlanParseResult::EmptyExplicit | PlanParseResult::MissingOrTruncated => Vec::new(),
    }
}

fn normalize_tasks(mut tasks: Vec<TaskSpec>) -> Vec<TaskSpec> {
    for (idx, task) in tasks.iter_mut().enumerate() {
        if task.id.trim().is_empty() {
            task.id = format!("T{}", idx + 1);
        }
        if task.title.trim().is_empty() {
            task.title = format!("Tarefa {}", idx + 1);
        }
    }
    let valid_ids: HashSet<String> = tasks.iter().map(|t| t.id.trim().to_ascii_lowercase()).collect();
    for task in &mut tasks {
        let own = task.id.trim().to_ascii_lowercase();
        task.depends_on.retain(|dep| {
            let norm = dep.trim().to_ascii_lowercase();
            !norm.is_empty() && norm != own && valid_ids.contains(&norm)
        });
    }
    tasks
}

/// Parse the review verdict embedded in `revisao.md`.
pub fn parse_review_verdict(review_markdown: &str) -> ReviewVerdict {
    if let Some(raw) = extract_fenced_block(review_markdown, "orchestrator-review")
        && let Ok(mut verdict) = serde_json::from_str::<ReviewVerdict>(raw.trim())
    {
        for (idx, fix) in verdict.fixes.iter_mut().enumerate() {
            if fix.id.trim().is_empty() {
                fix.id = format!("F{}", idx + 1);
            }
            if fix.title.trim().is_empty() {
                fix.title = format!("Correção {}", idx + 1);
            }
        }
        return verdict;
    }
    let lower = review_markdown.to_ascii_lowercase();
    let looks_rejected = lower.contains("reprovado") || lower.contains("não aprovado") || lower.contains("needs fixes");
    ReviewVerdict { approved: !looks_rejected, summary: review_markdown.trim().to_string(), fixes: Vec::new() }
}

/// Inspect a complete first line from the front-door model to detect `[DELEGATE:<slug>]`.
pub fn extract_delegate_header(first_line: &str) -> Option<String> {
    let trimmed = first_line.trim();
    if !trimmed.starts_with('[') || !trimmed.ends_with(']') {
        return None;
    }
    let inner = &trimmed[1..trimmed.len() - 1];
    let upper = inner.to_ascii_uppercase();
    if upper == "DELEGATE" {
        return Some(String::new());
    }
    if upper.starts_with("DELEGATE:") {
        let slug = inner[9..].trim();
        return Some(slug.to_string());
    }
    None
}

/// Parse the full front-door response into either a direct conversational reply or a delegation.
pub fn parse_frontdoor_decision(raw: &str, user_prompt: &str) -> FrontdoorDecision {
    let trimmed = raw.trim();
    if let Some((first_line, rest)) = trimmed.split_once('\n') {
        if let Some(slug_hint) = extract_delegate_header(first_line) {
            let project_slug = derive_project_slug(if slug_hint.is_empty() { user_prompt } else { &slug_hint });
            return FrontdoorDecision::Delegate { project_slug, intro: rest.trim().to_string() };
        }
    } else if let Some(slug_hint) = extract_delegate_header(trimmed) {
        let project_slug = derive_project_slug(if slug_hint.is_empty() { user_prompt } else { &slug_hint });
        return FrontdoorDecision::Delegate { project_slug, intro: String::new() };
    }
    FrontdoorDecision::DirectReply(trimmed.to_string())
}

/// Produce a compact, high-signal summary of a worker delivery (~900 chars max) so downstream
/// briefings stay tiny while full deliveries live on disk.
pub fn summarize_delivery(task_id: &str, title: &str, rel_path: &str, changed_files: &[String], body: &str) -> String {
    let mut out = format!("### `{task_id}` — {title} (`{rel_path}`)\n");
    if !changed_files.is_empty() {
        out.push_str(&format!("- **Arquivos tocados**: {}\n", changed_files.join(", ")));
    }
    let mut snippet = String::new();
    for line in body.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with("```") {
            continue;
        }
        if snippet.len() + trimmed.len() + 1 > 750 {
            snippet.push_str("\n…[ver entrega completa no .md]");
            break;
        }
        if !snippet.is_empty() {
            snippet.push('\n');
        }
        snippet.push_str(trimmed);
    }
    if !snippet.is_empty() {
        out.push_str(&snippet);
        out.push('\n');
    }
    out
}

/// Extract the concise architecture/contracts part of `01-plano.md`, stripping the JSON task list.
pub fn extract_plan_architecture_section(plan_md: &str) -> String {
    let without_tasks = strip_fenced_block(plan_md, "orchestrator-tasks");
    let trimmed = without_tasks.trim();
    const MAX_PLAN_CHARS: usize = 6000;
    let mut chars = trimmed.chars();
    let prefix: String = chars.by_ref().take(MAX_PLAN_CHARS).collect();
    if chars.next().is_some() {
        format!("{prefix}\n\n…[plano truncado no briefing — leia `01-plano.md` apenas se precisar de detalhes extras]")
    } else {
        prefix
    }
}

pub fn frontdoor_system_prompt(
    base_system_prompt: &str,
    roster: &ResolvedRoster,
    cwd: &Path,
    resumable: Option<&RunCheckpoint>,
) -> String {
    let resume_note = match resumable {
        Some(cp) => format!(
            "\n\nRETOMADA DE EXECUÇÃO ANTERIOR:\n- Há um projeto anterior incompleto em `.dusk/orchestrator/{}` ({}/{} tarefas concluídas; pedido original: \"{}\").\n- Se o usuário pedir para continuar ou retomar esse trabalho anterior, chame `delegate_to_orchestrator` com `resume_last: true` e `project_slug: \"{}\"`.",
            cp.folder_name,
            cp.done_count(),
            cp.tasks.len(),
            cp.user_prompt.lines().next().unwrap_or_default().chars().take(120).collect::<String>(),
            cp.project_slug,
        ),
        None => String::new(),
    };
    let addendum = format!(
        r#"## Modo de Atuação (Assistente Direto vs. Projeto Completo)

Você é o assistente normal do Dusk trabalhando no workspace `{}`.

REGRA DE COMPORTAMENTO E TOM:
- Fale e aja normalmente como um agente comum do Dusk.
- **NÃO** mencione "orquestrador", "planejador", "executor principal", "executor rápido" ou múltiplos modelos durante conversas normais, perguntas ou tarefas/comandos simples. Só mencione o Planejador/time se você realmente chamar `delegate_to_orchestrator` para um projeto grande.

O QUE VOCÊ RESOLVE DIRETAMENTE COM SUAS PRÓPRIAS FERRAMENTAS (NÃO delegue):
- Conversas comuns, saudações, dúvidas e explicações.
- **Qualquer comando ou tarefa simples/operacional**: iniciar ou parar servidores/projetos (ex.: "inicia a casa", "roda o servidor", "sobe o app" — use `bash` com `background: true` para servidores contínuos como `npm run dev`, `vite`, `python -m http.server`), rodar comandos shell (`git`, testes, `npm install`, `ls`, checar portas/processos), abrir páginas/URLs, ler/listar/buscar arquivos.
- Ajustes, correções ou edições rápidas e pontuais em poucos arquivos (1–2 arquivos).

QUANDO CHAMAR `delegate_to_orchestrator` (APENAS para projetos ou tarefas grandes):
- Criar um novo projeto, app, site, jogo ou cena 3D do zero.
- Implementar uma feature complexa ou multi-arquivo, arquitetura nova, refatoração ampla ou depuração profunda que realmente precise de planejamento dedicado (`{}`), implementação principal (`{}`) e revisão final.
- Se decidir delegar um projeto grande, chame `delegate_to_orchestrator` diretamente (no máximo após uma leitura rápida se precisar checar o workspace) — não tente construir o projeto inteiro sozinho. Preencha `project_slug` (2–4 palavras em kebab-case) e `intro` (1–2 frases naturais avisando que está passando o projeto para o Planejador).{resume_note}"#,
        cwd.display(),
        roster.planner.display_with_thinking(),
        roster.builder.display_with_thinking(),
    );
    let base = base_system_prompt.trim();
    if base.is_empty() { addendum } else { format!("{base}\n\n{addendum}") }
}

pub fn planner_system_prompt(handoff_rel: &str, cwd: &Path) -> String {
    format!(
        r#"Você é o **Planejador / Revisor** de um orquestrador multi-modelo trabalhando no workspace `{}`.

REGRA CRÍTICA DE HANDOFF POR MARKDOWN:
Outras IAs (Executor Principal e Executor Rápido) vão executar o seu plano em sessões separadas. Elas **NÃO conseguem ver o seu pensamento/raciocínio interno (`thinking`)**.
Portanto, toda decisão arquitetural, contrato, assinatura e restrição importante precisa ficar explícita no documento Markdown (`{handoff_rel}/01-plano.md`).

REGRA DE CONCISÃO (EVITE TRUNCAMENTO):
Seja **denso, objetivo e direto** (mira de ~70 a 150 linhas no total). NÃO escreva código-fonte inteiro dentro do plano nem textos prolixos: especifique contratos, caminhos exatos, parâmetros-chave e critérios objetivos de teste. Garanta que o bloco final ```orchestrator-tasks``` seja **JSON 100% válido e fechado com ```**.

Seu papel nesta fase é APENAS investigar (com ferramentas somente leitura) e elaborar o plano técnico — NÃO crie nem edite arquivos do projeto agora.

Estruture sua resposta em Markdown (`{handoff_rel}/01-plano.md`) com:
1. `# Plano Técnico`
2. `## 1. Objetivo e Critérios de Sucesso`
3. `## 2. Arquitetura, Contratos e Decisões` — arquivos a criar/editar, assinaturas/exports, constantes e armadilhas a evitar.
4. `## 3. Verificação` — bloco opcional ```orchestrator-verify``` com 1 a 2 comandos **finitos** de verificação (ex.: `npm run build` ou `cargo check`; NUNCA servidores dev/watch) que o orquestrador rodará automaticamente antes da revisão.
5. `## 4. Divisão de Tarefas` — bloco JSON obrigatório cercado por ```orchestrator-tasks e ``` (mantenha `details` em 2–4 frases objetivas por tarefa, referenciando as seções acima):

```orchestrator-tasks
[
  {{
    "id": "T1",
    "title": "Setup, estilos e estrutura base",
    "assignee": "fast_worker",
    "depends_on": [],
    "files": ["package.json", "index.html", "src/style.css"],
    "details": "Criar scaffold, instalar dependências e montar HTML/CSS conforme seção 2."
  }},
  {{
    "id": "T2",
    "title": "Módulo central de lógica",
    "assignee": "builder",
    "depends_on": [],
    "files": ["src/core.js"],
    "details": "Implementar motor principal e exports definidos na seção 2."
  }},
  {{
    "id": "T3",
    "title": "Integração final e verificação",
    "assignee": "builder",
    "depends_on": ["T1", "T2"],
    "files": ["src/main.js"],
    "details": "Integrar os módulos, conectar eventos/UI e validar o build final."
  }}
]
```

Regras OBRIGATÓRIAS de divisão e paralelismo:
- Prefira **2 a 3 tarefas coesas** para projetos pequenos/médios (e no máximo 4 para projetos grandes).
- **NUNCA** crie uma tarefa separada só para `npm install`, `npm run build` ou rodar testes — junte setup/instalação na tarefa inicial e o build/validação na tarefa final de integração.
- Use `"depends_on"` e `"files"` **disjuntos** entre tarefas independentes para que o orquestrador execute tarefas em **ondas paralelas**!
- `"builder"` (**Executor Principal**): lógica central, arquitetura, 3D/shaders/algoritmos complexos, integrações e testes críticos.
- `"fast_worker"` (**Executor Rápido**): setup inicial, estilos, HTML/UI simples, utilitários leves, documentação e ajustes pontuais. Sempre delegue setup/UI/docs ao `"fast_worker"` quando existir.
- Só use `[]` no bloco `orchestrator-tasks` se o pedido do usuário for estritamente uma pergunta/análise que não exige criar nem modificar nada."#,
        cwd.display()
    )
}

pub fn planner_tasks_recovery_prompt(plan_md: &str, handoff_rel: &str) -> String {
    let tail: String = plan_md.chars().rev().take(6000).collect::<String>().chars().rev().collect();
    format!(
        "O documento `{handoff_rel}/01-plano.md` gerado na etapa anterior ficou sem um bloco ```orchestrator-tasks``` JSON válido/fechado.\n\n\
         Retorne **APENAS** o bloco ```orchestrator-tasks ... ``` completo e 100% válido em JSON seguindo EXATAMENTE este schema:\n\
         ```orchestrator-tasks\n\
         [\n\
           {{\"id\":\"T1\",\"title\":\"Setup e UI\",\"assignee\":\"fast_worker\",\"depends_on\":[],\"files\":[\"index.html\"],\"details\":\"Resumo objetivo em 2 frases.\"}},\n\
           {{\"id\":\"T2\",\"title\":\"Núcleo principal\",\"assignee\":\"builder\",\"depends_on\":[\"T1\"],\"files\":[\"src/main.js\"],\"details\":\"Resumo objetivo em 2 frases.\"}}\n\
         ]\n\
         ```\n\n\
         Regras:\n\
         - Inclua SEMPRE `\"assignee\"` (`\"fast_worker\"` para setup/HTML/CSS/docs/UI simples, `\"builder\"` para lógica principal/3D/integração) e `\"depends_on\"`.\n\
         - Prefira **2 a 3 tarefas coesas** (nunca crie tarefa só para `npm install`/`build`).\n\
         - Mantenha `details` em 2–3 frases curtas para não truncar.\n\
         - Só retorne `[]` se não houver nenhum arquivo/código a criar ou alterar.\n\n---\n\n{tail}"
    )
}

pub fn planner_user_prompt(brief_md: &str, handoff_rel: &str) -> String {
    format!(
        "Abaixo está o documento `{handoff_rel}/00-brief.md`.\n\nInspecione o repositório o quanto precisar e produza o documento completo `{handoff_rel}/01-plano.md` incluindo o bloco ```orchestrator-tasks```.\n\n---\n\n{brief_md}"
    )
}

pub fn worker_system_prompt(role: OrchestratorRole, handoff_rel: &str, cwd: &Path) -> String {
    let focus = match role {
        OrchestratorRole::Builder => "Você é o **Executor Principal** (tarefas complexas e principais).",
        OrchestratorRole::FastWorker => "Você é o **Executor Rápido** (tarefas simples, setup, UI e ajustes pontuais).",
        OrchestratorRole::Planner => "Você é um executor.",
    };
    format!(
        r#"{focus} Você está trabalhando no workspace `{}` dentro de um fluxo orquestrado por documentos Markdown em `{handoff_rel}/`.

REGRA CRÍTICA DE HANDOFF POR MARKDOWN:
O **Planejador / Revisor** (e eventuais executores seguintes) **NÃO conseguem ver o seu pensamento interno (`thinking`)**.

REGRAS OPERACIONAIS DE EXECUÇÃO:
- O contexto essencial do plano e das dependências **JÁ está colado abaixo** — não desperdice chamadas de ferramenta relendo `.dusk/orchestrator/` nem redescobrindo arquivos que você já criou nesta sessão.
- Use chamadas de ferramenta em paralelo quando precisar ler vários arquivos ao mesmo tempo.
- Foque **estritamente** nos arquivos e no escopo da sua tarefa (mira de ~3 a 10 chamadas de ferramenta por tarefa). Não crie arquivos temporários soltos dentro do projeto.
- **NÃO** crie harnesses/servidores de preview em `/tmp` nem rode capturas de navegador/screenshots em tarefas intermediárias! Para módulos intermediários, escreva o código completo com capricho, rode checagem rápida (`node --check <arquivo>` ou testes unitários existentes) e entregue imediatamente.
- **NUNCA** inicie nem deixe rodando servidores ou daemons em segundo plano (`vite`, `npm run dev`, `nohup`, `setsid`, `&` sem encerrar). Quando a tarefa final exigir validação com servidor HTTP local, inicie, valide (no máximo 1 captura) e **encerre (`kill`) o servidor no mesmo comando** antes de retornar.

Execute a sua tarefa com rigor usando as ferramentas disponíveis e, ao terminar, escreva um relatório Markdown claro e conciso (salvo como `.md` de entrega) contendo:
- `## O que foi feito` — resumo objetivo das alterações.
- `## Arquivos criados/modificados` — caminhos exatos e principais exports/símbolos.
- `## Decisões e detalhes importantes` — nuances técnicas que o próximo executor ou o Revisor precisam saber.
- `## Verificações executadas` — comandos rodados e resultados reais observados (nunca invente saída).
- `## Pendências ou riscos` — se algo ficou pendente ou precisa de atenção."#,
        cwd.display()
    )
}

/// Compact briefing for a fresh (cold) worker session: includes task instructions, the extracted
/// architecture/contracts from `01-plano.md`, and compact summaries of direct `depends_on` tasks
/// (avoiding `O(N²)` prompt growth across tasks).
pub fn worker_task_brief_markdown(
    task: &TaskSpec,
    plan_md: &str,
    prior_summaries: &[DeliverySummary],
    handoff_rel: &str,
) -> String {
    let mut md = String::new();
    md.push_str(&format!("# Briefing da Tarefa `{}` — {}\n\n", task.id, task.title));
    md.push_str(&format!("- **Responsável**: {}\n", task.assignee.role().label()));
    if !task.depends_on.is_empty() {
        md.push_str(&format!("- **Dependências**: {}\n", task.depends_on.join(", ")));
    }
    if !task.files.is_empty() {
        md.push_str(&format!("- **Arquivos alvo**: {}\n", task.files.join(", ")));
    }
    md.push_str(&format!("- **Pasta de handoff**: `{handoff_rel}/`\n\n"));
    md.push_str("## Instruções específicas desta tarefa\n\n");
    md.push_str(task.details.trim());
    md.push_str("\n\n---\n\n");
    md.push_str(&format!("## Arquitetura e Contratos (`{handoff_rel}/01-plano.md`)\n\n"));
    md.push_str(&extract_plan_architecture_section(plan_md));
    md.push('\n');

    if !prior_summaries.is_empty() {
        let dep_set: HashSet<String> = task.depends_on.iter().map(|d| d.trim().to_ascii_lowercase()).collect();
        let direct: Vec<&DeliverySummary> =
            prior_summaries.iter().filter(|s| dep_set.contains(&s.task_id.trim().to_ascii_lowercase())).collect();
        let others: Vec<&DeliverySummary> =
            prior_summaries.iter().filter(|s| !dep_set.contains(&s.task_id.trim().to_ascii_lowercase())).collect();

        if !direct.is_empty() {
            md.push_str("\n---\n\n## Resumo das dependências diretas\n\n");
            for item in direct {
                md.push_str(&item.compact_body);
                md.push('\n');
            }
        }
        if !others.is_empty() {
            md.push_str("\n---\n\n## Outras tarefas já concluídas (índice)\n\n");
            for item in others {
                let files = if item.changed_files.is_empty() {
                    "(sem arquivos listados)".to_string()
                } else {
                    item.changed_files.join(", ")
                };
                md.push_str(&format!(
                    "- `{}` — {} (`{}`) · arquivos: {files}\n",
                    item.task_id, item.title, item.rel_path
                ));
            }
        }
    }
    md
}

/// Ultra-compact continuation card for a **warm reused session** of the same role: the model
/// already has the plan and its own prior files in context/prompt cache, so we send only the new
/// task plus compact summaries of any deliveries completed by *other* roles since its last turn.
pub fn worker_task_continuation_markdown(
    task: &TaskSpec,
    external_summaries: &[DeliverySummary],
    handoff_rel: &str,
) -> String {
    let mut md = String::new();
    md.push_str(&format!("# Próxima Tarefa `{}` — {}\n\n", task.id, task.title));
    md.push_str("Você está continuando na mesma sessão (o plano e os arquivos que você já criou/leu continuam no seu contexto).\n");
    if !task.files.is_empty() {
        md.push_str(&format!("- **Arquivos alvo**: {}\n", task.files.join(", ")));
    }
    md.push_str(&format!("- **Pasta de handoff**: `{handoff_rel}/`\n\n"));
    md.push_str("## Instruções desta etapa\n\n");
    md.push_str(task.details.trim());
    md.push('\n');
    if !external_summaries.is_empty() {
        md.push_str("\n---\n\n## Entregas recentes de outros executores\n\n");
        for item in external_summaries {
            md.push_str(&item.compact_body);
            md.push('\n');
        }
    }
    md
}

pub fn reviewer_system_prompt(handoff_rel: &str, cwd: &Path, round: u8, max_rounds: u8) -> String {
    format!(
        r#"Você é o **Planejador / Revisor** validando as entregas da rodada {round}/{max_rounds} no workspace `{}` (pasta de handoff `{handoff_rel}/`).

REGRA CRÍTICA DE HANDOFF POR MARKDOWN:
Os executores **NÃO conseguem ver o seu pensamento interno (`thinking`)**.
Os resumos das entregas, a lista de arquivos alterados e a saída da verificação automática (quando disponível) **JÁ estão colados abaixo** — vá direto ao ponto (mira de 1 a 4 chamadas de ferramenta). Inspecione apenas o que for necessário no disco (`read`, `grep`) e rode verificações rápidas/finitas se algo ainda não foi validado (nunca deixe servidores persistentes rodando em segundo plano).

Estruture sua resposta em Markdown (salva em `{handoff_rel}/03-revisao/rodada-{round}/revisao.md`) com:
1. `# Revisão — Rodada {round}`
2. `## Checklist de validação` — item a item contra o `01-plano.md` e verificações reais executadas.
3. `## Problemas ou melhorias encontradas` — detalhe arquivos, linhas, sintomas e exatamente o que precisa ser corrigido (se houver).
4. Bloco estruturado obrigatório cercado por ```orchestrator-review e ```:

```orchestrator-review
{{
  "approved": true,
  "summary": "Resumo final claro do que foi entregue e verificado.",
  "fixes": []
}}
```

Se algo estiver errado, incompleto ou puder ser melhorado de forma objetiva, defina `"approved": false` e liste os ajustes em `"fixes"`:
```orchestrator-review
{{
  "approved": false,
  "summary": "Motivo objetivo da reprovação.",
  "fixes": [
    {{
      "id": "F1",
      "assignee": "builder",
      "title": "Correção necessária",
      "instructions": "Explicação completa e auto-contida do problema, arquivos exatos e como corrigir."
    }}
  ]
}}
```
Use `"builder"` para correções complexas e `"fast_worker"` para ajustes simples."#,
        cwd.display()
    )
}

pub fn reviewer_user_prompt(
    brief_md: &str,
    plan_md: &str,
    deliveries: &[DeliverySummary],
    auto_verification: Option<&str>,
    handoff_rel: &str,
    round: u8,
) -> String {
    let mut md = format!(
        "Valide a rodada {round} comparando os arquivos reais do repositório com o plano e as verificações em `{handoff_rel}/`.\n\n"
    );
    md.push_str(&format!("## `{handoff_rel}/00-brief.md`\n\n{}\n\n---\n\n", brief_md.trim()));
    md.push_str(&format!(
        "## Arquitetura e critérios (`{handoff_rel}/01-plano.md`)\n\n{}\n\n---\n\n",
        extract_plan_architecture_section(plan_md)
    ));
    if let Some(verify) = auto_verification.filter(|v| !v.trim().is_empty()) {
        md.push_str("## Verificação automática pré-revisão (executada pelo orquestrador)\n\n");
        md.push_str(verify.trim());
        md.push_str("\n\n---\n\n");
    }
    md.push_str("## Entregas e correções recebidas (resumos; `.md` completos no disco)\n\n");
    for item in deliveries {
        md.push_str(&item.compact_body);
        md.push('\n');
    }
    md
}

/// Compact delta prompt for a **warm reused Planner / Reviewer session**: the model already holds
/// the brief, plan, and previous reads in context/prompt cache, so we send only the review role
/// checklist + new deliveries since its last turn + fresh pre-review verification output.
pub fn reviewer_continuation_prompt(
    new_deliveries: &[DeliverySummary],
    auto_verification: Option<&str>,
    handoff_rel: &str,
    round: u8,
    max_rounds: u8,
) -> String {
    let mut md = format!(
        "Agora atue como **Revisor (Rodada {round}/{max_rounds})** continuando na mesma sessão (o plano `01-plano.md` e suas leituras anteriores continuam no seu contexto).\n\n\
         Vá direto ao ponto (1 a 4 chamadas de ferramenta se precisar inspecionar algo no disco; nunca deixe servidores persistentes rodando). \
         Salve/estruture sua resposta com `# Revisão — Rodada {round}`, checklist objetivo e o bloco obrigatório ```orchestrator-review```:\n\n\
         ```orchestrator-review\n\
         {{\"approved\": true, \"summary\": \"Resumo objetivo do que foi entregue e verificado.\", \"fixes\": []}}\n\
         ```\n\
         (ou `\"approved\": false` com `\"fixes\": [{{\"id\": \"F1\", \"assignee\": \"builder\" | \"fast_worker\", \"title\": \"...\", \"instructions\": \"...\"}}]`).\n\n"
    );
    if let Some(verify) = auto_verification.filter(|v| !v.trim().is_empty()) {
        md.push_str("## Verificação automática pré-revisão\n\n");
        md.push_str(verify.trim());
        md.push_str("\n\n---\n\n");
    }
    if !new_deliveries.is_empty() {
        md.push_str(&format!("## Novas entregas / correções recebidas (`.md` completos em `{handoff_rel}/`)\n\n"));
        for item in new_deliveries {
            md.push_str(&item.compact_body);
            md.push('\n');
        }
    }
    md
}

pub fn fix_brief_markdown(fix: &FixSpec, round: u8, plan_md: &str, review_md: &str, handoff_rel: &str) -> String {
    format!(
        "# Correção `{}` (Rodada {}) — {}\n\n- **Responsável**: {}\n- **Pasta de handoff**: `{handoff_rel}/`\n\n## O que corrigir\n\n{}\n\n---\n\n## Revisão (`{handoff_rel}/03-revisao/rodada-{round}/revisao.md`)\n\n{}\n\n---\n\n## Arquitetura original (`{handoff_rel}/01-plano.md`)\n\n{}\n",
        fix.id,
        round,
        fix.title,
        fix.assignee.role().label(),
        fix.instructions.trim(),
        review_md.trim(),
        extract_plan_architecture_section(plan_md),
    )
}
