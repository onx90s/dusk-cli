//! Reading session files: JSONL parsing, header discovery, and v1/v2 migration.

use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};

use serde_json::Value;

use super::entry::{CURRENT_SESSION_VERSION, FileEntry, SessionHeader};
use super::ids::{generate_entry_id, resolve_path, uuid_v4};

/// Header discovery reads at most this much before giving up on a file.
pub const MAX_SESSION_HEADER_SCAN_BYTES: u64 = 1024 * 1024;

fn parse_line(line: &[u8]) -> Option<FileEntry> {
    // Parse the bytes directly: a 52 MB session is thousands of lines, and every avoided copy of
    // a line is avoided twice (the text and the parsed value).
    if line.iter().all(|byte| byte.is_ascii_whitespace()) {
        return None;
    }
    match serde_json::from_slice::<Value>(line) {
        Ok(Value::Object(object)) => Some(object),
        _ => None,
    }
}

/// Parse JSONL text, skipping blank and malformed lines.
pub fn parse_session_entries(content: &str) -> Vec<FileEntry> {
    content.split('\n').filter_map(|line| parse_line(line.as_bytes())).collect()
}

fn is_header(entry: &FileEntry) -> bool {
    entry.get("type").and_then(Value::as_str) == Some("session") && entry.get("id").is_some_and(Value::is_string)
}

/// The typed header of a raw `session` line, tolerating missing or odd fields.
pub fn header_from_raw(raw: &FileEntry) -> Option<SessionHeader> {
    if !is_header(raw) {
        return None;
    }
    let text = |key: &str| raw.get(key).and_then(Value::as_str).map(String::from);
    Some(SessionHeader {
        kind: "session".into(),
        version: raw.get("version").and_then(session_version).and_then(|version| {
            (version.fract() == 0.0 && (0.0..=f64::from(u32::MAX)).contains(&version)).then_some(version as u32)
        }),
        id: text("id").unwrap_or_default(),
        timestamp: text("timestamp").unwrap_or_default(),
        cwd: text("cwd").unwrap_or_default(),
        parent_session: text("parentSession"),
    })
}

/// Result of reading a JSONL session file, including the count of skipped malformed lines.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LoadedSessionEntries {
    pub entries: Vec<FileEntry>,
    pub malformed_lines: usize,
}

/// All lines of a session file plus the count of non-blank lines that failed JSON object parsing.
/// Empty when the file is missing or its first parsed line is not a session header. A valid file
/// missing its final newline gets one appended after the shared read lock is released.
pub fn load_entries_from_file_with_report(path: &Path) -> LoadedSessionEntries {
    let Ok(file) = File::open(path) else { return LoadedSessionEntries::default() };
    // Shared lock serializes against concurrent `append_line` writers so readers never see partial lines.
    let _ = file.lock_shared();
    let mut reader = BufReader::with_capacity(64 * 1024, file);
    let mut entries = Vec::new();
    let mut malformed_lines = 0usize;
    let mut line = Vec::new();
    let mut bytes_read = 0u64;
    let mut needs_newline_repair = false;
    loop {
        line.clear();
        let Ok(count) = reader.read_until(b'\n', &mut line) else {
            return LoadedSessionEntries::default();
        };
        if count == 0 {
            break;
        }
        bytes_read += count as u64;
        let terminated = line.last() == Some(&b'\n');
        if terminated {
            line.pop();
        }
        if line.iter().all(|byte| byte.is_ascii_whitespace()) {
            if !terminated {
                needs_newline_repair = !entries.is_empty();
                break;
            }
            continue;
        }
        if let Some(entry) = parse_line(&line) {
            if entries.is_empty() && !is_header(&entry) {
                return LoadedSessionEntries::default();
            }
            entries.push(entry);
        } else {
            malformed_lines += 1;
        }
        if !terminated {
            needs_newline_repair = !entries.is_empty();
            break;
        }
    }
    let source = reader.into_inner();
    let _ = source.unlock();
    if needs_newline_repair {
        repair_missing_newline(path, &source, bytes_read);
    }
    LoadedSessionEntries { entries, malformed_lines }
}

/// All lines of a session file. Empty when the file is missing or its first parsed line is not
/// a session header. A valid file missing its final newline gets one appended.
pub fn load_entries_from_file(path: &Path) -> Vec<FileEntry> {
    load_entries_from_file_with_report(path).entries
}

fn repair_missing_newline(path: &Path, source: &File, bytes_read: u64) {
    // Windows `LockFileEx` requires GENERIC_READ or GENERIC_WRITE; `.append(true)` alone fails with ERROR_ACCESS_DENIED.
    let Ok(mut writer) = OpenOptions::new().read(true).append(true).open(path) else { return };
    if writer.lock().is_err() {
        return;
    }
    let (Ok(original), Ok(current)) = (source.metadata(), writer.metadata()) else { return };
    if original.len() != bytes_read
        || current.len() != bytes_read
        || original.modified().ok() != current.modified().ok()
    {
        return;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if (original.dev(), original.ino()) != (current.dev(), current.ino()) {
            return;
        }
    }
    // Best effort: don't append after an observed change, and never overwrite another writer's bytes.
    let _ = writer.write_all(b"\n");
}

/// Error for headers beyond [`MAX_SESSION_HEADER_SCAN_BYTES`].
#[derive(Debug)]
pub struct HeaderScanLimit(pub PathBuf);

impl std::fmt::Display for HeaderScanLimit {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "Session header exceeds {MAX_SESSION_HEADER_SCAN_BYTES}-byte scan limit: {}",
            self.0.display()
        )
    }
}

impl std::error::Error for HeaderScanLimit {}

/// The header from the first parsed line, reading at most the scan limit.
pub fn read_session_header(path: &Path) -> anyhow::Result<Option<SessionHeader>> {
    let file = File::open(path)?;
    let mut reader = BufReader::new(file.take(MAX_SESSION_HEADER_SCAN_BYTES + 1));
    let mut line = Vec::new();
    let mut remaining = MAX_SESSION_HEADER_SCAN_BYTES;
    loop {
        line.clear();
        let count = reader.read_until(b'\n', &mut line)? as u64;
        if count == 0 {
            return Ok(None);
        }
        if count > remaining {
            return Err(HeaderScanLimit(path.to_path_buf()).into());
        }
        if let Some(entry) = parse_line(&line) {
            return Ok(header_from_raw(&entry));
        }
        remaining -= count;
    }
}

/// Best-effort header discovery: unreadable or oversized files are not sessions.
pub fn read_session_header_for_discovery(path: &Path) -> Option<SessionHeader> {
    read_session_header(path).ok().flatten()
}

pub(crate) fn cwd_matches(cwd: &str, resolved: &Path) -> bool {
    !cwd.is_empty() && resolve_path(Path::new(cwd)) == resolved
}

/// The session file in `dir` with the latest change time, optionally only for `cwd`.
pub fn find_most_recent_session(dir: &Path, cwd: Option<&Path>) -> Option<PathBuf> {
    let resolved_cwd = cwd.map(resolve_path);
    let mut files: Vec<(PathBuf, std::time::SystemTime)> = std::fs::read_dir(dir)
        .ok()?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|extension| extension == "jsonl"))
        .filter_map(|path| {
            let changed = std::fs::metadata(&path).and_then(|metadata| metadata.modified()).ok()?;
            Some((path, changed))
        })
        .collect();
    files.sort_by_key(|file| std::cmp::Reverse(file.1));
    files.into_iter().map(|(path, _)| path).find(|path| {
        read_session_header_for_discovery(path)
            .is_some_and(|header| resolved_cwd.as_deref().is_none_or(|cwd| cwd_matches(&header.cwd, cwd)))
    })
}

fn migrate_v1_to_v2(entries: &mut [FileEntry]) {
    let mut ids: HashSet<String> = HashSet::new();
    let mut previous: Option<String> = None;
    for index in 0..entries.len() {
        if entries[index].get("type").and_then(Value::as_str) == Some("session") {
            entries[index].insert("version".into(), Value::from(2));
            continue;
        }
        let id = generate_entry_id(|candidate| ids.contains(candidate));
        ids.insert(id.clone());
        entries[index].insert("id".into(), Value::String(id.clone()));
        entries[index].insert("parentId".into(), previous.map_or(Value::Null, Value::String));
        previous = Some(id);
        if entries[index].get("type").and_then(Value::as_str) == Some("compaction")
            && let Some(kept_index) = entries[index].get("firstKeptEntryIndex").cloned()
        {
            if let Some(target) = kept_index.as_u64().and_then(|kept| entries.get(kept as usize))
                && target.get("type").and_then(Value::as_str) != Some("session")
                && let Some(target_id) = target.get("id").cloned()
            {
                entries[index].insert("firstKeptEntryId".into(), target_id);
            }
            if kept_index.is_number() {
                entries[index].shift_remove("firstKeptEntryIndex");
            }
        }
    }
}

fn migrate_v2_to_v3(entries: &mut [FileEntry]) {
    for entry in entries.iter_mut() {
        match entry.get("type").and_then(Value::as_str) {
            Some("session") => {
                entry.insert("version".into(), Value::from(3));
            }
            Some("message") => {
                if let Some(message) = entry.get_mut("message").and_then(Value::as_object_mut)
                    && message.get("role").and_then(Value::as_str) == Some("hookMessage")
                {
                    message.insert("role".into(), Value::String("custom".into()));
                }
            }
            _ => {}
        }
    }
}

/// Read a numeric version without mistaking a decimal or a numeric string for v1.
pub(crate) fn session_version(version: &Value) -> Option<f64> {
    version.as_f64().or_else(|| version.as_str()?.trim().parse::<f64>().ok()).filter(|v| v.is_finite())
}

/// Bring entries to the current version in place. Returns whether anything changed.
pub fn migrate_session_entries(entries: &mut [FileEntry]) -> bool {
    let header = entries.iter().find(|entry| entry.get("type").and_then(Value::as_str) == Some("session"));
    let version = header.and_then(|header| header.get("version")).and_then(session_version).unwrap_or(1.0);
    if version >= f64::from(CURRENT_SESSION_VERSION) {
        return false;
    }
    if version < 2.0 {
        migrate_v1_to_v2(entries);
    }
    migrate_v2_to_v3(entries);
    true
}

/// Write `lines` as JSONL, replacing the file (or failing if `create_new` and it exists).
/// The lines go out through a `BufWriter`, so nothing holds a second copy of the file in memory,
/// and a replacement lands through a sibling temp file plus `rename` so a crash cannot leave a
/// half-written session.
pub(crate) fn write_lines(path: &Path, lines: &[String], create_new: bool) -> anyhow::Result<()> {
    write_lines_iter(path, lines.iter().cloned(), create_new)
}

/// Write any line iterator as JSONL without collecting it first.
pub(crate) fn write_lines_iter(
    path: &Path,
    lines: impl Iterator<Item = String>,
    create_new: bool,
) -> anyhow::Result<()> {
    if let Some(dir) = path.parent().filter(|dir| !dir.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir)?;
    }
    if create_new {
        return write_lines_to(File::create_new(path)?, lines);
    }
    let temp = path.with_file_name(format!(".dusk-session-{}.tmp", uuid_v4()));
    let file = File::create_new(&temp)?;
    let result = write_lines_to(file, lines).and_then(|()| Ok(std::fs::rename(&temp, path)?));
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result
}

fn write_lines_to(file: File, lines: impl Iterator<Item = String>) -> anyhow::Result<()> {
    let mut writer = BufWriter::with_capacity(64 * 1024, file);
    for line in lines {
        writer.write_all(line.as_bytes())?;
        writer.write_all(b"\n")?;
    }
    writer.flush()?;
    Ok(())
}

pub(crate) fn append_line(path: &Path, line: &str) -> anyhow::Result<()> {
    // Windows `LockFileEx` requires GENERIC_READ or GENERIC_WRITE; `.append(true)` alone fails with ERROR_ACCESS_DENIED.
    let mut file = OpenOptions::new().read(true).create(true).append(true).open(path)?;
    // Serialize concurrent process/thread appends so JSONL records never interleave.
    file.lock()?;
    let bytes = line.as_bytes();
    if bytes.len() < 4096 {
        let mut stack = [0u8; 4096];
        stack[..bytes.len()].copy_from_slice(bytes);
        stack[bytes.len()] = b'\n';
        file.write_all(&stack[..=bytes.len()])?;
    } else {
        let mut record = Vec::with_capacity(bytes.len() + 1);
        record.extend_from_slice(bytes);
        record.push(b'\n');
        file.write_all(&record)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concurrent_append_line_keeps_every_jsonl_record_intact() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("concurrent.jsonl");
        let threads = 6usize;
        let per_thread = 40usize;
        let payload = "x".repeat(5000);
        std::thread::scope(|scope| {
            for t in 0..threads {
                let path = path.clone();
                let payload = payload.clone();
                scope.spawn(move || {
                    for i in 0..per_thread {
                        let line = if i % 2 == 0 {
                            format!(r#"{{"type":"message","t":{t},"i":{i}}}"#)
                        } else {
                            format!(r#"{{"type":"message","t":{t},"i":{i},"pad":"{payload}"}}"#)
                        };
                        append_line(&path, &line).unwrap();
                    }
                });
            }
        });
        let content = std::fs::read_to_string(&path).unwrap();
        let entries = parse_session_entries(&content);
        assert_eq!(entries.len(), threads * per_thread);
    }

    #[test]
    fn load_entries_from_file_with_report_counts_malformed_lines() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("corrupt.jsonl");
        let content = concat!(
            r#"{"type":"session","version":3,"id":"s1","timestamp":"2026-01-01T00:00:00Z","cwd":"/tmp"}"#,
            "\n",
            "\n",
            "{truncated json\n",
            "not-an-object\n",
            r#"{"type":"message","id":"m1","parentId":null,"timestamp":"2026-01-01T00:00:01Z","message":{"role":"user","content":"hi"}}"#,
            "\n"
        );
        std::fs::write(&path, content).unwrap();
        let loaded = load_entries_from_file_with_report(&path);
        assert_eq!(loaded.entries.len(), 2);
        assert_eq!(loaded.malformed_lines, 2);
    }

    #[test]
    fn concurrent_append_and_shared_load_observe_zero_malformed_lines() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rw.jsonl");
        append_line(
            &path,
            r#"{"type":"session","version":3,"id":"s1","timestamp":"2026-01-01T00:00:00Z","cwd":"/tmp"}"#,
        )
        .unwrap();
        let payload = "y".repeat(6000);
        std::thread::scope(|scope| {
            let writer_path = path.clone();
            let writer_payload = payload.clone();
            scope.spawn(move || {
                for i in 0..40 {
                    let line = format!(
                        r#"{{"type":"message","id":"m{i}","parentId":null,"timestamp":"2026-01-01T00:00:01Z","pad":"{writer_payload}"}}"#
                    );
                    append_line(&writer_path, &line).unwrap();
                }
            });
            for _ in 0..3 {
                let reader_path = path.clone();
                scope.spawn(move || {
                    for _ in 0..25 {
                        let loaded = load_entries_from_file_with_report(&reader_path);
                        assert_eq!(loaded.malformed_lines, 0);
                        assert!(!loaded.entries.is_empty());
                    }
                });
            }
        });
        let final_load = load_entries_from_file_with_report(&path);
        assert_eq!(final_load.malformed_lines, 0);
        assert_eq!(final_load.entries.len(), 41);
    }
}
