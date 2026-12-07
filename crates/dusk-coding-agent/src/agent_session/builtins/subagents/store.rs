use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context as _, ensure};
use pi_agent::AgentToolResult;
use serde::Deserialize;
use serde_json::json;

use crate::session::{NewSessionOptions, SessionManager, ids};

use super::AgentSession;

pub(super) fn directory(session: &AgentSession) -> Option<PathBuf> {
    let parent = session.session_manager();
    parent.is_persisted().then(|| parent.session_dir().join("subagents").join(parent.id()))
}

pub(super) fn create_transcript(
    root: Option<&Path>,
    cwd: &Path,
    owner: &str,
    id: &str,
) -> anyhow::Result<SessionManager> {
    SessionManager::create_with(
        cwd,
        root.map(|root| root.join(id)).as_deref(),
        NewSessionOptions { id: Some(id.into()), parent_session: Some(owner.into()) },
    )
}

pub(super) fn results(root: &Path) -> anyhow::Result<Vec<AgentToolResult>> {
    recent_results(root, usize::MAX)
}

/// The `limit` newest saved results, newest first. Each one costs a full JSON parse, so callers
/// that only list history keep the page bounded.
pub(super) fn recent_results(root: &Path, limit: usize) -> anyhow::Result<Vec<AgentToolResult>> {
    let mut candidates = result_ids(root)?;
    candidates.sort_unstable();
    candidates.into_iter().rev().take(limit).filter_map(|id| result(root, &id).transpose()).collect()
}

fn result_ids(root: &Path) -> anyhow::Result<Vec<String>> {
    let files = match fs::read_dir(root) {
        Ok(files) => files,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    Ok(files
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|id| valid_id(id))
        .collect())
}

pub(super) fn saved_names(root: &Path) -> anyhow::Result<BTreeSet<String>> {
    #[derive(Deserialize)]
    struct SavedResult {
        details: Option<SavedDetails>,
    }
    #[derive(Deserialize)]
    struct SavedDetails {
        name: Option<String>,
    }
    let mut names = BTreeSet::new();
    for id in result_ids(root)? {
        let Some(file) = open_result(root, &id)? else { continue };
        let saved: SavedResult = serde_json::from_reader(file).context("Invalid saved subagent result")?;
        if let Some(name) = saved.details.and_then(|details| details.name) {
            names.insert(name.to_ascii_lowercase());
        }
    }
    Ok(names)
}

pub(super) fn valid_id(id: &str) -> bool {
    id.len() == 36 && id.bytes().all(|byte| byte.is_ascii_hexdigit() || byte == b'-')
}

pub(super) fn result(root: &Path, id: &str) -> anyhow::Result<Option<AgentToolResult>> {
    if !valid_id(id) {
        let mut matches = results(root)?.into_iter().filter(|result| {
            result
                .details
                .as_ref()
                .and_then(|details| details["name"].as_str())
                .is_some_and(|name| name.eq_ignore_ascii_case(id))
        });
        let found = matches.next();
        ensure!(matches.next().is_none(), "Ambiguous saved subagent handle; use its ID");
        return Ok(found);
    }
    open_result(root, id)?
        .map(|file| serde_json::from_reader(file).context("Invalid saved subagent result"))
        .transpose()
}

fn open_result(root: &Path, id: &str) -> anyhow::Result<Option<File>> {
    let directory = root.join(id);
    if directory.is_symlink() {
        return Ok(None);
    }
    let path = directory.join("result.json");
    if path.is_symlink() {
        return Ok(None);
    }
    match File::open(path) {
        Ok(file) => Ok(Some(file)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

pub(super) fn save_result(
    root: Option<&Path>,
    id: &str,
    result: &mut AgentToolResult,
    transcript: Option<&Path>,
) -> anyhow::Result<()> {
    let details =
        result.details.as_mut().and_then(serde_json::Value::as_object_mut).context("Missing worker details")?;
    if let Some(path) = transcript {
        details.insert("transcript".into(), json!(path));
    }
    if let Some(root) = root {
        write_atomic(&root.join(id).join("result.json"), &serde_json::to_vec(result)?)?;
    }
    Ok(())
}

pub(super) fn write_atomic(path: &Path, data: &[u8]) -> anyhow::Result<()> {
    let parent = path.parent().context("Subagent file needs a directory")?;
    fs::create_dir_all(parent)?;
    ensure!(parent.is_dir() && !fs::symlink_metadata(parent)?.is_symlink(), "Invalid subagent directory");
    let temp = parent.join(format!(".{}.tmp", ids::uuid_v4()));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let result = (|| {
        let mut file = options.open(&temp)?;
        file.write_all(data)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temp, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}
