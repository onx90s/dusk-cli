use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

use dusk_memory::{Note, Status};
use pi_ai::{ContentBlock, Message, StopReason, UserContent};
use serde_json::Value;

use super::entry_id_for_tool_call;
use crate::agent_session::file_checkpoints;
use crate::resources::discovery::find_git_repo_root;
use crate::session::{SessionManager, iso_timestamp};

pub(super) fn format_archived_sources(archived: &[ArchivedSource], max_bytes: usize) -> (String, Vec<String>) {
    if archived.is_empty() {
        return (String::new(), Vec::new());
    }
    let mut section = String::new();
    let mut topics = Vec::new();
    let mut symbol_lines = Vec::new();
    for item in archived {
        if !item.symbols.is_empty() && symbol_lines.len() < 12 {
            symbol_lines.push(format!("- {}: {}", item.path, item.symbols.join(", ")));
        }
        for sym in &item.symbols {
            let folded = sym.to_lowercase();
            if folded.len() >= 3 && folded.len() <= 64 && !topics.contains(&folded) && topics.len() < 24 {
                topics.push(folded);
            }
        }
    }
    let symbol_budget = max_bytes / 2;
    if !symbol_lines.is_empty() {
        section.push_str("\nCode symbols:\n");
        for line in symbol_lines {
            if section.len() + line.len() + 2 > symbol_budget {
                break;
            }
            section.push_str(&line);
            section.push('\n');
        }
    }
    section.push_str("\nArchived source (path and ID):\n");
    for item in archived {
        let entry_line = format!("- {}: {}\n", item.path, item.id);
        if section.len() + entry_line.len() > max_bytes {
            break;
        }
        section.push_str(&entry_line);
    }
    (section, topics)
}

pub(super) struct ArchivedSource {
    path: String,
    id: String,
    symbols: Vec<String>,
}

fn supported_source_extension(path: &str) -> bool {
    let extension = Path::new(path).extension().and_then(|text| text.to_str()).unwrap_or_default();
    [
        "rs", "py", "js", "jsx", "mjs", "ts", "tsx", "go", "c", "cpp", "cc", "h", "hpp", "java", "sh", "bash", "zsh",
        "ps1", "lua", "rb", "cs", "sql", "wgsl", "glsl", "css", "scss", "html", "svelte", "vue", "swift", "kt", "zig",
        "md", "toml", "json", "yaml", "yml", "xml", "txt", "cfg", "ini",
    ]
    .contains(&extension)
}

fn read_workspace_source(root: &Path, rel: &str) -> Option<String> {
    use std::io::Read;
    let full = root.join(rel);
    let meta = std::fs::symlink_metadata(&full).ok()?;
    if !meta.is_file() || meta.len() > dusk_memory::MAX_SOURCE_BYTES as u64 {
        return None;
    }
    let mut text = String::new();
    std::fs::File::open(full).ok()?.take((dusk_memory::MAX_SOURCE_BYTES + 1) as u64).read_to_string(&mut text).ok()?;
    (text.len() <= dusk_memory::MAX_SOURCE_BYTES).then_some(text)
}

pub(super) fn archive_sources(
    dir: &Path,
    scope: &str,
    root: &Path,
    checkpoints: Vec<(String, file_checkpoints::CheckpointSource)>,
    extra_paths: Vec<String>,
) -> std::io::Result<Vec<ArchivedSource>> {
    let mut remaining = 8 * dusk_memory::MAX_SOURCE_BYTES;
    let mut archived = Vec::new();
    let mut push_text = |path: String, text: String| -> std::io::Result<()> {
        if text.len() > remaining || text.contains('\0') || text.lines().any(sensitive) {
            return Ok(());
        }
        let id = dusk_memory::archive(dir, scope, &text)?;
        let symbols = extract_code_symbols(&path, &text);
        remaining -= text.len();
        archived.push(ArchivedSource { path, id, symbols });
        Ok(())
    };
    for (path, checkpoint) in checkpoints {
        if !supported_source_extension(&path) {
            continue;
        }
        if let Some(text) = checkpoint.read() {
            push_text(path, text)?;
        }
    }
    for rel in extra_paths {
        if !supported_source_extension(&rel) {
            continue;
        }
        if let Some(text) = read_workspace_source(root, &rel) {
            push_text(rel, text)?;
        }
    }
    Ok(archived)
}

/// Extract top-level declaration identifiers (no bodies or string literals) so memory stays fast
/// to scan and searchable by function/type name without leaking raw code text.
pub(super) fn extract_code_symbols(path: &str, source: &str) -> Vec<String> {
    let ext = Path::new(path).extension().and_then(|s| s.to_str()).unwrap_or_default();
    let mut symbols = Vec::new();
    let push_ident = |symbols: &mut Vec<String>, raw: &str| {
        let ident: String = raw.chars().take_while(|ch| ch.is_ascii_alphanumeric() || *ch == '_').collect();
        if ident.len() >= 3
            && ident.len() <= 60
            && !matches!(ident.as_str(), "new" | "default" | "from" | "main" | "test" | "tests" | "self" | "Self")
            && !symbols.contains(&ident)
        {
            symbols.push(ident);
        }
    };
    for line in source.lines().take(600) {
        if symbols.len() >= 10 {
            break;
        }
        let trimmed = line.trim_start();
        match ext {
            "rs" => {
                let rest = trimmed
                    .strip_prefix("pub(crate) ")
                    .or_else(|| trimmed.strip_prefix("pub(super) "))
                    .or_else(|| trimmed.strip_prefix("pub "))
                    .unwrap_or(trimmed);
                let rest = rest.strip_prefix("async ").unwrap_or(rest);
                for kw in ["fn ", "struct ", "enum ", "trait ", "type ", "mod "] {
                    if let Some(tail) = rest.strip_prefix(kw) {
                        push_ident(&mut symbols, tail);
                        break;
                    }
                }
            }
            "py" => {
                let rest = trimmed.strip_prefix("async ").unwrap_or(trimmed);
                for kw in ["def ", "class "] {
                    if let Some(tail) = rest.strip_prefix(kw) {
                        push_ident(&mut symbols, tail);
                        break;
                    }
                }
            }
            "ts" | "tsx" | "js" | "jsx" | "mjs" => {
                let rest = trimmed.strip_prefix("export ").unwrap_or(trimmed);
                let rest = rest.strip_prefix("default ").unwrap_or(rest);
                let rest = rest.strip_prefix("async ").unwrap_or(rest);
                for kw in ["function ", "class ", "interface ", "type ", "enum "] {
                    if let Some(tail) = rest.strip_prefix(kw) {
                        push_ident(&mut symbols, tail);
                        break;
                    }
                }
            }
            "go" => {
                for kw in ["func ", "type "] {
                    if let Some(tail) = trimmed.strip_prefix(kw) {
                        let tail = tail
                            .strip_prefix('(')
                            .and_then(|s| s.split_once(')'))
                            .map(|(_, r)| r.trim_start())
                            .unwrap_or(tail);
                        push_ident(&mut symbols, tail);
                        break;
                    }
                }
            }
            _ => break,
        }
    }
    symbols
}

fn normalized_tool_name(name: &str) -> &str {
    let bare = name.rsplit("__").next().unwrap_or(name);
    bare.strip_prefix("pi_").unwrap_or(bare)
}

pub(super) fn workspace(cwd: &Path) -> PathBuf {
    let root = find_git_repo_root(cwd).unwrap_or_else(|| cwd.to_path_buf());
    root.canonicalize().unwrap_or(root)
}

pub(super) struct CapturedTurn {
    pub(super) note: Note,
    pub(super) modified_paths: Vec<String>,
    pub(super) explicit_workspace_save: Option<String>,
    pub(super) memory_mutated: bool,
    pub(super) memory_deleted: bool,
    pub(super) has_code_tools: bool,
    pub(super) trivial_turn: bool,
}

pub(super) fn capture(
    session: &SessionManager,
    root: &Path,
    from: Option<&str>,
    aborted: bool,
    failed: bool,
) -> Option<CapturedTurn> {
    session.file()?;
    let mut entries = Vec::new();
    let mut current = session.leaf_entry();
    while let Some(entry) = current.filter(|entry| Some(entry.id()) != from && entries.len() < 512) {
        entries.push(entry);
        current = entry.parent_id().and_then(|id| session.get_entry(id));
    }
    let (entry, user) = entries.iter().rev().find_map(|entry| match entry.message() {
        Some(Message::User(user)) => Some((entry.id().to_owned(), &user.content)),
        _ => None,
    })?;
    let request = match user {
        UserContent::Text(text) => text.as_str(),
        UserContent::Blocks(blocks) => blocks.iter().find_map(ContentBlock::as_text).unwrap_or_default(),
    };
    let mut status = if aborted {
        Status::Stopped
    } else if failed {
        Status::Failed
    } else {
        Status::Finished
    };
    let mut calls = BTreeMap::new();
    let mut memory_calls = BTreeMap::<&str, (&str, bool)>::new();
    let mut tools = BTreeMap::<&str, (usize, usize)>::new();
    let mut modified_files: Vec<String> = Vec::new();
    let mut inspected_files: Vec<String> = Vec::new();
    let mut assistant_texts: Vec<String> = Vec::new();
    let mut final_outcome: Option<String> = None;
    let mut explicit_workspace_save: Option<String> = None;
    let mut memory_mutated = false;
    let mut memory_deleted = false;
    let mut has_code_tools = false;

    // Inspect the latest assistant message for terminal status and primary outcome.
    if let Some(message) = entries.iter().find_map(|entry| match entry.message() {
        Some(Message::Assistant(message)) => Some(message),
        _ => None,
    }) {
        if !aborted && message.stop_reason == StopReason::Error {
            status = Status::Failed;
        }
        if message.stop_reason != StopReason::Error {
            let full: String = message.content.iter().filter_map(ContentBlock::as_text).collect::<Vec<_>>().join("\n");
            let detailed = sanitize_detailed_text(&full, 5200);
            if !detailed.is_empty() {
                final_outcome = Some(detailed);
            }
        }
    }

    for entry in entries.into_iter().rev() {
        match entry.message() {
            Some(Message::Assistant(message)) => {
                if message.stop_reason != StopReason::Error {
                    let text: String =
                        message.content.iter().filter_map(ContentBlock::as_text).collect::<Vec<_>>().join("\n");
                    if !text.trim().is_empty() {
                        assistant_texts.push(text);
                    }
                }
                for block in &message.content {
                    if let ContentBlock::ToolCall(call) = block {
                        let tool_name = normalized_tool_name(call.name.as_str());
                        if matches!(tool_name, "write" | "edit") {
                            has_code_tools = true;
                        }
                        if tool_name == "memory" {
                            let action = call.arguments.get("action").and_then(Value::as_str).unwrap_or_default();
                            let is_global = call.arguments.get("scope").and_then(Value::as_str) == Some("global");
                            memory_calls.insert(call.id.as_str(), (action, is_global));
                        }
                        let label = match tool_name {
                            "read" => "read",
                            "grep" => "grep",
                            "find" => "find",
                            "ls" => "ls",
                            "write" => "write",
                            "edit" => "edit",
                            "web_search" => "search",
                            "open_page" => "opened page",
                            "memory" => "memory",
                            "bash" | "powershell" => verification(&call.arguments).unwrap_or("shell"),
                            _ => "other tools",
                        };
                        if let Some(rel) = tool_arg_path(&call.arguments, root) {
                            match tool_name {
                                "write" | "edit" => {
                                    if !modified_files.contains(&rel) && modified_files.len() < 48 {
                                        modified_files.push(rel);
                                    }
                                }
                                "read" if !inspected_files.contains(&rel) && inspected_files.len() < 24 => {
                                    inspected_files.push(rel);
                                }
                                _ => {}
                            }
                        }
                        calls.insert(call.id.as_str(), label);
                    }
                }
            }
            Some(Message::ToolResult(result)) => {
                if let Some((action, is_global)) = memory_calls.remove(result.tool_call_id.as_str())
                    && !result.is_error
                {
                    match action {
                        "save" => {
                            memory_mutated = true;
                            if !is_global {
                                explicit_workspace_save = entry_id_for_tool_call(&result.tool_call_id);
                            }
                        }
                        "update" => {
                            memory_mutated = true;
                        }
                        "delete" => {
                            memory_mutated = true;
                            memory_deleted = true;
                        }
                        _ => {}
                    }
                }
                if let Some(label) = calls.remove(result.tool_call_id.as_str()) {
                    let counts = tools.entry(label).or_default();
                    if result.is_error {
                        counts.1 += 1;
                    } else {
                        counts.0 += 1;
                    }
                }
            }
            _ => {}
        }
    }

    let topics = extract_topics(assistant_texts.iter().map(String::as_str));
    let pending = pending_work_items(assistant_texts.iter().map(String::as_str));

    // If the final assistant reply was short (or the run stopped after earlier explanations),
    // also capture key intermediate notes so multi-step progress is never lost.
    let outcome = match final_outcome {
        Some(primary) if primary.len() >= 180 || assistant_texts.len() <= 1 => Some(primary),
        primary => {
            let mut combined = String::new();
            for text in assistant_texts.iter().rev().skip(usize::from(primary.is_some())).take(3).rev() {
                let snippet = sanitize_detailed_text(text, 1200);
                if !snippet.is_empty() {
                    if !combined.is_empty() {
                        combined.push('\n');
                    }
                    combined.push_str(&snippet);
                }
            }
            if let Some(primary) = primary {
                if !combined.is_empty() {
                    combined.push('\n');
                }
                combined.push_str(&primary);
            }
            (!combined.is_empty()).then(|| combined[..combined.floor_char_boundary(5600)].to_owned())
        }
    };

    let activity = tools
        .iter()
        .map(|(tool, (ok, errors))| format!("{tool}: {ok} succeeded, {errors} failed"))
        .collect::<Vec<_>>()
        .join("; ");
    let requested = extract_topics(std::iter::once(request));
    let fact = explicit_memory(request);
    let goal = work_goal(request);
    let trivial_turn = tools.is_empty()
        && fact.is_none()
        && goal.is_none()
        && requested.is_empty()
        && modified_files.is_empty()
        && inspected_files.is_empty()
        && pending.is_empty()
        && outcome.as_deref().is_none_or(|text| text.len() < 120);
    let outcome_title = outcome.as_deref().and_then(derive_outcome_title);
    let topic_title = requested.iter().take(5).cloned().collect::<Vec<_>>().join(" ");
    let title = fact.or(goal).or(outcome_title.as_deref()).unwrap_or(&topic_title);
    let mut summary = String::new();
    if !title.is_empty() {
        summary.push_str("Title: ");
        summary.push_str(&title[..title.floor_char_boundary(140)]);
        summary.push('\n');
    }
    if let Some(fact) = fact {
        summary.push_str("Explicitly remembered / salvo na memória: ");
        summary.push_str(fact);
        summary.push('\n');
    }
    if let Some(goal) = goal {
        summary.push_str("Requested goal: ");
        summary.push_str(goal);
        summary.push('\n');
    }
    if !requested.is_empty() {
        summary.push_str("Requested topics: ");
        summary.push_str(&requested.join(", "));
        summary.push('\n');
    }
    if !modified_files.is_empty() {
        summary.push_str("Modified files: ");
        summary.push_str(&modified_files.join(", "));
        summary.push('\n');
    }
    if !inspected_files.is_empty() {
        summary.push_str("Inspected files: ");
        summary.push_str(&inspected_files.join(", "));
        summary.push('\n');
    }
    if !pending.is_empty() {
        summary.push_str("Reported pending work:\n");
        for item in &pending {
            summary.push_str("- ");
            summary.push_str(item);
            summary.push('\n');
        }
    }
    if let Some(outcome) = outcome {
        summary.push_str("Reported outcome:\n");
        summary.push_str(&outcome);
        summary.push('\n');
    }
    if !topics.is_empty() {
        summary.push_str("Discussion topics: ");
        summary.push_str(&topics.join(", "));
    }
    if summary.is_empty() {
        summary.push_str("User turn recorded; no safe summary available.");
    }
    let modified_for_archive = modified_files.clone();
    let mut all_files = modified_files;
    for path in inspected_files {
        if !all_files.contains(&path) && all_files.len() < 48 {
            all_files.push(path);
        }
    }
    let mut combined_topics = Vec::new();
    for topic in requested.into_iter().chain(topics) {
        if !combined_topics.contains(&topic) && combined_topics.len() < 32 {
            combined_topics.push(topic);
        }
    }
    Some(CapturedTurn {
        note: Note {
            workspace: String::new(),
            session: session.id().into(),
            entry,
            timestamp: iso_timestamp(),
            status,
            summary: summary[..summary.floor_char_boundary(11_200)].into(),
            activity: activity[..activity.floor_char_boundary(1600)].into(),
            files: all_files,
            topics: combined_topics,
        },
        modified_paths: modified_for_archive,
        explicit_workspace_save,
        memory_mutated,
        memory_deleted,
        has_code_tools,
        trivial_turn,
    })
}

pub(super) fn derive_outcome_title(outcome: &str) -> Option<String> {
    let line = outcome
        .lines()
        .map(|line| line.trim().trim_start_matches(['#', '-', '*', ' ']).trim())
        .find(|line| line.chars().count() >= 12)?;
    let clean = sanitize_memory_line(line, 110);
    (!clean.is_empty()).then_some(clean)
}

fn tool_arg_path(args: &serde_json::Map<String, serde_json::Value>, root: &Path) -> Option<String> {
    let raw = args.get("path")?.as_str()?.trim();
    if raw.is_empty() {
        return None;
    }
    let path = Path::new(raw);
    if path.is_absolute() {
        let stripped = path.strip_prefix(root).ok()?;
        safe_path(stripped.to_str()?)
    } else {
        safe_path(raw)
    }
}

fn verification(args: &serde_json::Map<String, serde_json::Value>) -> Option<&'static str> {
    let mut words = args.get("command")?.as_str()?.split_whitespace();
    match (words.next()?, words.next()) {
        ("cargo", Some("test")) => Some("cargo test"),
        ("cargo", Some("check")) => Some("cargo check"),
        ("cargo", Some("clippy")) => Some("cargo clippy"),
        ("cargo", Some("build")) => Some("cargo build"),
        ("cargo", Some("fmt")) => Some("cargo fmt"),
        ("git", Some("diff")) => Some("git diff"),
        ("git", Some("status")) => Some("git status"),
        ("pytest", _) => Some("pytest"),
        ("npm", Some("test")) => Some("npm test"),
        ("npm", Some("run")) => Some("npm run"),
        ("bun", Some("test")) => Some("bun test"),
        ("go", Some("test")) => Some("go test"),
        _ => None,
    }
}

pub(super) fn safe_path(value: &str) -> Option<String> {
    let normalized = value.replace('\\', "/");
    let path = normalized.strip_prefix("./").unwrap_or(&normalized);
    (!path.is_empty()
        && path.len() <= 240
        && !path.contains(':')
        && !path.chars().any(char::is_control)
        && Path::new(path).components().all(|part| match part {
            Component::Normal(part) => {
                let part = part.to_string_lossy().to_ascii_lowercase();
                !part.starts_with('.')
                    && !["secret", "credential", "password", ".pem", ".key"].iter().any(|word| part.contains(word))
            }
            _ => false,
        }))
    .then(|| path.to_owned())
}

fn explicit_memory(request: &str) -> Option<&str> {
    let request = request.trim();
    if request.len() > 500 || request.contains(['\n', '\r']) || sensitive(request) {
        return None;
    }
    let folded = request.to_lowercase();
    let prefix = [
        "salve na memória",
        "salva na memória",
        "salvar na memória",
        "guarde na memória",
        "guarda na memória",
        "memorize",
        "lembre-se de que",
        "lembre-se de",
        "anote",
        "remember that",
        "remember",
        "save this name",
    ]
    .into_iter()
    .find(|prefix| folded.strip_prefix(prefix).is_some_and(|tail| tail.starts_with([' ', ':', ','])))?;
    let fact = request
        .get(..prefix.len())
        .filter(|head| head.to_lowercase() == prefix)
        .and_then(|_| request.get(prefix.len()..))?
        .trim_start_matches([' ', ':', ',']);
    (!fact.is_empty() && fact.len() <= 400 && !fact.contains(['`', '<', '>'])).then_some(fact)
}

fn work_goal(request: &str) -> Option<&str> {
    if request.len() > 400 || request.contains(['\n', '\r', '`', '<', '>']) || sensitive(request) {
        return None;
    }
    let (action, goal) = request.split_once(" para ")?;
    let action = action.to_lowercase();
    let goal = goal.trim();
    let is_work = ["crie", "cria", "escreva", "faça", "adicione", "corrija", "implemente", "ajuste"]
        .iter()
        .any(|prefix| action.starts_with(&format!("{prefix} ")));
    (is_work && !goal.is_empty() && goal.len() <= 220).then_some(goal)
}

fn pending_work_items<'a>(texts: impl Iterator<Item = &'a str>) -> Vec<String> {
    let mut items = Vec::new();
    let mut fenced = false;
    for line in texts.flat_map(|text| text[..text.floor_char_boundary(6000)].lines()).take(80) {
        let line = line.trim();
        if line.starts_with("```") || line.starts_with("~~~") {
            fenced = !fenced;
            continue;
        }
        if fenced || line.len() > 600 || sensitive(line) {
            continue;
        }
        let folded = line.to_lowercase();
        if let Some(offset) = [
            "ainda falta ",
            "ainda faltam ",
            "pendente: ",
            "não testei ",
            "still need to ",
            "pending: ",
            "not yet tested",
            "todo: ",
        ]
        .into_iter()
        .filter_map(|marker| folded.find(marker))
        .min()
            && let Some(pending) = line.get(offset..)
        {
            let clean = sanitize_memory_line(pending, 280);
            if !clean.is_empty() && !items.contains(&clean) {
                items.push(clean);
                if items.len() >= 6 {
                    break;
                }
            }
        }
    }
    items
}

pub(super) fn sanitize_memory_line(text: &str, max_bytes: usize) -> String {
    let cleaned: String = text
        .chars()
        .filter(|ch| !ch.is_control() || *ch == ' ')
        .map(|ch| match ch {
            '`' => '\'',
            '<' => '(',
            '>' => ')',
            other => other,
        })
        .collect();
    let trimmed = cleaned.trim();
    trimmed[..trimmed.floor_char_boundary(max_bytes)].trim().to_owned()
}

/// Extract detailed, structured non-fenced prose from an assistant response or explicit save payload.
/// Skips fenced code blocks and lines containing potential secrets while preserving headings,
/// decisions, file references, and verification outcomes.
pub(super) fn sanitize_detailed_text(text: &str, max_bytes: usize) -> String {
    let mut out = String::new();
    let mut fenced = false;
    for raw in text.lines() {
        let trimmed = raw.trim();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            fenced = !fenced;
            continue;
        }
        if fenced || trimmed.is_empty() || sensitive(trimmed) {
            continue;
        }
        let line = sanitize_memory_line(trimmed, 500);
        if line.is_empty() {
            continue;
        }
        if !out.is_empty() {
            if out.len() + 1 + line.len() > max_bytes {
                break;
            }
            out.push('\n');
        } else if line.len() > max_bytes {
            out.push_str(&line[..line.floor_char_boundary(max_bytes)]);
            break;
        }
        out.push_str(&line);
    }
    out
}

pub(super) fn sensitive(text: &str) -> bool {
    let lower = text.to_lowercase();
    if [
        "sk-ant-",
        "sk-proj-",
        "sk-live-",
        "sk-test-",
        "ghp_",
        "gho_",
        "github_pat_",
        "xoxb-",
        "xoxp-",
        "akia",
        "-----begin ",
        "authorization: bearer",
        "authorization: basic",
        "cookie:",
        "set-cookie:",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
    {
        return true;
    }
    // Generic OpenAI-style key `sk-<16+ token chars>` on a word boundary (avoids `disk-`, `task-`).
    let bytes = lower.as_bytes();
    for (idx, _) in lower.match_indices("sk-") {
        let boundary = idx == 0 || !bytes[idx - 1].is_ascii_alphanumeric();
        if boundary {
            let tail = &lower[idx + 3..];
            let run = tail.bytes().take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')).count();
            if run >= 16 {
                return true;
            }
        }
    }
    // Key-value secret assignments (e.g. `api_key = "..."`, `password: ...`, `bearer <token>`),
    // while allowing benign code words like `CancellationToken`, `max_tokens`, or `secret_len`.
    for key in [
        "api_key",
        "apikey",
        "api-key",
        "secret_key",
        "private_key",
        "client_secret",
        "access_token",
        "refresh_token",
        "auth_token",
        "password",
        "passwd",
        "senha",
        "bearer",
    ] {
        for (idx, _) in lower.match_indices(key) {
            let before_ok = idx == 0 || !bytes[idx - 1].is_ascii_alphanumeric();
            if !before_ok {
                continue;
            }
            let after = lower[idx + key.len()..].trim_start();
            let value = if key == "bearer" {
                after
            } else if let Some(rest) = after.strip_prefix('=').or_else(|| after.strip_prefix(':')) {
                rest.trim_start()
            } else {
                continue;
            };
            let value = value.trim_start_matches(['"', '\'']);
            let token_len = value
                .bytes()
                .take_while(|b| !b.is_ascii_whitespace() && !matches!(b, b'"' | b'\'' | b',' | b';' | b')' | b'}'))
                .count();
            if token_len >= 8 {
                let candidate = &value[..token_len];
                if !matches!(candidate, "undefined" | "redacted" | "placeholder" | "changeme")
                    && !candidate.starts_with("env(")
                    && !candidate.starts_with('$')
                {
                    return true;
                }
            }
        }
    }
    false
}

pub(super) fn extract_topics<'a>(texts: impl Iterator<Item = &'a str>) -> Vec<String> {
    let mut ranking = BTreeMap::<String, usize>::new();
    let mut code = false;
    let mut remaining = 3500;
    for text in texts {
        if remaining == 0 {
            break;
        }
        let text = &text[..text.floor_char_boundary(remaining)];
        remaining -= text.len();
        for line in text.lines() {
            let line = line.trim();
            if line.starts_with("```") || line.starts_with("~~~") {
                code = !code;
                continue;
            }
            if code || sensitive(line) {
                continue;
            }
            let lower = line.to_lowercase();
            for text in lower.split(|ch: char| !ch.is_alphanumeric()) {
                if (!(4..=22).contains(&text.chars().count()) || !text.chars().all(char::is_alphabetic)) && text != "3d"
                    || [
                        "about", "after", "also", "another", "aqui", "como", "completo", "could", "done", "esse",
                        "esta", "feature", "file", "have", "isso", "mais", "memory", "other", "para", "pode", "pelo",
                        "sobre", "still", "também", "that", "them", "there", "these", "this", "when", "which", "with",
                        "would",
                    ]
                    .contains(&text)
                {
                    continue;
                }
                *ranking.entry(text.to_owned()).or_default() += 1;
            }
        }
    }
    let mut ranking: Vec<_> = ranking.into_iter().collect();
    ranking.sort_by_key(|(_, count)| std::cmp::Reverse(*count));
    ranking.into_iter().take(12).map(|(topic, _)| topic).collect()
}

/// True when a mid-conversation user turn is a short conversational follow-up (e.g. "ok", "cade",
/// "faça tudo", "continue") that should not pull unrelated historical notes into context.
pub(super) fn is_trivial_recall_query(query: &str) -> bool {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return true;
    }
    if trimmed.len() > 48
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains("::")
        || trimmed.contains('_')
        || trimmed.contains('`')
    {
        return false;
    }
    let mut words = Vec::new();
    for raw in trimmed.split(|ch: char| !ch.is_alphanumeric()) {
        if raw.is_empty() {
            continue;
        }
        words.push(raw.to_lowercase());
    }
    if words.is_empty() || words.len() > 4 {
        return false;
    }
    words.iter().all(|word| {
        word.chars().count() < 3
            || matches!(
                word.as_str(),
                "sim"
                    | "nao"
                    | "não"
                    | "ok"
                    | "okay"
                    | "beleza"
                    | "blz"
                    | "cade"
                    | "cadê"
                    | "faca"
                    | "faça"
                    | "faz"
                    | "fazer"
                    | "tudo"
                    | "vai"
                    | "bora"
                    | "pode"
                    | "manda"
                    | "ver"
                    | "isso"
                    | "pronto"
                    | "continua"
                    | "continuar"
                    | "segue"
                    | "seguir"
                    | "obrigado"
                    | "valeu"
                    | "vlw"
                    | "show"
                    | "top"
                    | "boa"
                    | "certo"
                    | "fechou"
                    | "yes"
                    | "yep"
                    | "yeah"
                    | "nope"
                    | "sure"
                    | "done"
                    | "all"
                    | "next"
                    | "continue"
                    | "thanks"
                    | "please"
                    | "build"
            )
    })
}
