//! Bounded workspace memory shared by Dusk processes.

mod host;
mod hybrid;
mod source;
mod store;
#[cfg(test)]
mod tests;

pub use host::{
    cli_enabled, delete, enable_cli, enrich, prune, rebuild, recall, record, reset, run_host, search, stats, update,
};
use ring::digest::{SHA256, digest};
use serde::{Deserialize, Serialize};
pub use source::{MAX_SOURCE_BYTES, archive, read_source};
use std::path::Path;

const VERSION: u8 = 1;
const MAX_FRAME: usize = 96 * 1024;
const SECRET_LEN: usize = 32;

/// A work checkpoint. `summary` is a bounded description, not a transcript or tool output.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Note {
    pub workspace: String,
    pub session: String,
    pub entry: String,
    pub timestamp: String,
    pub status: Status,
    pub summary: String,
    pub activity: String,
    pub files: Vec<String>,
    pub topics: Vec<String>,
}

/// Update payload for an existing note matched by `(workspace, entry)` (and optional `session`).
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct NoteUpdate {
    pub workspace: String,
    pub entry: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    pub timestamp: String,
    pub status: Status,
    pub summary: String,
    pub activity: String,
    pub files: Vec<String>,
    pub topics: Vec<String>,
}

/// Enrichment payload appended to an explicitly saved note (e.g., archived source snapshots and symbols).
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct NoteEnrich {
    pub workspace: String,
    pub session: String,
    pub entry: String,
    pub append_summary: String,
    pub extra_files: Vec<String>,
    pub extra_topics: Vec<String>,
}

/// Summary statistics of the local memory store.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct MemoryStats {
    pub notes_total: u64,
    pub workspace_notes: u64,
    pub global_notes: u64,
    pub workspaces: u64,
    pub links: u64,
    pub vectors: u64,
    pub sources: u64,
    pub db_bytes: u64,
    pub notes_bytes: u64,
    pub source_bytes: u64,
}

/// Summary of an index rebuild from Markdown mirrors.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct RebuildStats {
    pub scanned_files: u64,
    pub indexed_notes: u64,
    pub skipped_files: u64,
    pub duration_ms: u64,
}

/// Summary of a store maintenance/prune pass.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct PruneStats {
    pub removed_empty_dirs: u64,
    pub db_bytes_before: u64,
    pub db_bytes_after: u64,
}

/// Summary of a full memory store reset across all workspaces and global scope.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct ResetStats {
    pub deleted_notes: u64,
    pub deleted_markdown_files: u64,
    pub deleted_sources: u64,
}

/// Terminal state of the recorded work.
#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Finished,
    Stopped,
    Failed,
}

impl Status {
    fn label(self) -> &'static str {
        match self {
            Self::Finished => "finished",
            Self::Stopped => "stopped",
            Self::Failed => "failed",
        }
    }
}

/// A stable key that does not expose the full workspace path.
pub fn workspace_key(path: &Path) -> String {
    hash(path.as_os_str().as_encoded_bytes())
}

/// Stable user-global scope key shared across all workspaces (preferences, personal facts, machine setup).
pub fn global_scope() -> String {
    hash(b"dusk:global:user-memory:v1")
}

fn hash(bytes: &[u8]) -> String {
    digest(&SHA256, bytes).as_ref().iter().map(|byte| format!("{byte:02x}")).collect()
}

#[derive(Deserialize, Serialize)]
enum Request {
    Recall {
        workspace: String,
        session: String,
        query: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        include_current: bool,
    },
    Record(Note),
    Update(NoteUpdate),
    Enrich(NoteEnrich),
    Delete {
        workspace: String,
        entry: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session: Option<String>,
    },
    Stats {
        workspace: String,
    },
    Rebuild,
    Prune,
    Reset,
}

#[derive(Deserialize, Serialize)]
enum Response {
    Recall(String),
    Recorded,
    Updated(bool),
    Deleted(usize),
    Stats(MemoryStats),
    Rebuilt(RebuildStats),
    Pruned(PruneStats),
    Reset(ResetStats),
    Error,
}
