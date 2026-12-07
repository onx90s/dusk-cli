//! Content-addressed snapshots of source written by the agent.

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use crate::{hash, host::private_directory, store::valid_workspace};

/// Maximum size of a single persisted source snapshot.
pub const MAX_SOURCE_BYTES: usize = 128 * 1024;

fn scope(agent_dir: &Path, workspace: &str) -> io::Result<PathBuf> {
    if !valid_workspace(workspace) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid memory scope"));
    }
    Ok(agent_dir.join("memory").join("source").join(workspace))
}

/// Archive exact UTF-8 bytes once per workspace and return their stable ID.
pub fn archive(agent_dir: &Path, workspace: &str, source: &str) -> io::Result<String> {
    if source.len() > MAX_SOURCE_BYTES {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "source snapshot exceeds its size limit"));
    }
    let root = scope(agent_dir, workspace)?;
    private_directory(&agent_dir.join("memory"))?;
    fs::create_dir_all(&root)?;
    let id = hash(source.as_bytes());
    let path = root.join(&id);
    if !path.is_file() {
        let mut staged = tempfile::NamedTempFile::new_in(root)?;
        staged.write_all(source.as_bytes())?;
        staged.flush()?;
        match staged.persist_noclobber(path) {
            Ok(_) => {}
            Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.error),
        }
    }
    Ok(id)
}

/// Read one bounded page of a source snapshot belonging to this workspace.
pub fn read_source(agent_dir: &Path, workspace: &str, id: &str, start: usize) -> io::Result<String> {
    if !valid_workspace(id) || start == 0 {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "expected a snapshot ID and a positive line number"));
    }
    let path = scope(agent_dir, workspace)?.join(id);
    if !fs::symlink_metadata(&path)?.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "source snapshot is not a regular file"));
    }
    let mut source = String::new();
    File::open(path)?.take((MAX_SOURCE_BYTES + 1) as u64).read_to_string(&mut source)?;
    if source.len() > MAX_SOURCE_BYTES || hash(source.as_bytes()) != id {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "source snapshot failed integrity check"));
    }
    let mut page = String::new();
    for (index, line) in source.split_inclusive('\n').enumerate().skip(start - 1) {
        if page.len() + line.len() > 4000 {
            if page.is_empty() {
                page.push_str(&line[..line.floor_char_boundary(3900)]);
                page.push_str("\n[long line truncated]\n");
                page.push_str(&format!("[next line: {}]", index + 2));
            } else {
                page.push_str(&format!("[next line: {}]", index + 1));
            }
            break;
        }
        page.push_str(line);
    }
    Ok(page)
}
