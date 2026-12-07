//! Private Git checkouts for swarm turns, with scoped patches delivered to the operator's tree.

use std::path::{Component, Path, PathBuf};
use std::process::Stdio;

use anyhow::{Context as _, ensure};
use tokio::io::AsyncWriteExt;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use crate::agent_session::builtins::subagents::worktree::{Worktree, git_command};

const MAX_PATCH_BYTES: usize = 4 * 1024 * 1024;
const MAX_DELIVERED_BYTES: usize = 32 * 1024 * 1024;

pub(super) struct Workspace {
    repo: PathBuf,
    cwd: PathBuf,
    directory: PathBuf,
    base: String,
    patches: Mutex<Vec<Vec<u8>>>,
}

pub(super) struct Checkout {
    worktree: Worktree,
    baseline: String,
}

impl Workspace {
    /// Existing work in a dirty workspace is kept in place and uses the scoped editor tools.
    pub async fn prepare(cwd: &Path, directory: PathBuf) -> Option<Self> {
        let repo = git_string(cwd, &["rev-parse", "--show-toplevel"]).await.ok()?;
        let repo = PathBuf::from(repo).canonicalize().ok()?;
        let base = git_string(&repo, &["rev-parse", "--verify", "HEAD"]).await.ok()?;
        if !git_string(&repo, &["status", "--porcelain", "--untracked-files=normal"]).await.ok()?.is_empty() {
            return None;
        }
        Some(Self { repo, cwd: cwd.canonicalize().ok()?, directory, base, patches: Mutex::default() })
    }

    /// Start a turn from the common Git base and every patch delivered so far.
    pub async fn checkout(&self, id: &str) -> anyhow::Result<Checkout> {
        let worktree = Worktree::create_at(&self.cwd, &self.directory, id, self.base.clone()).await?;
        let baseline = async {
            let patches = self.patches.lock().await;
            for patch in patches.iter() {
                apply(worktree.root(), patch).await?;
            }
            git_output(worktree.cwd(), &["add", "--all", "--", ":/"]).await?;
            let baseline = git_string(worktree.cwd(), &["write-tree"]).await?;
            // Leave delivered changes visible to git status and git diff during the turn.
            git_output(worktree.cwd(), &["read-tree", "HEAD"]).await?;
            Ok(baseline)
        }
        .await;
        match baseline {
            Ok(baseline) => Ok(Checkout { worktree, baseline }),
            Err(error) => {
                worktree.discard().await?;
                Err(error)
            }
        }
    }

    /// Apply a worker's scoped changes without staging them in the operator's checkout.
    pub async fn deliver(
        &self,
        checkout: &Checkout,
        scopes: &[PathBuf],
        cancel: &CancellationToken,
    ) -> anyhow::Result<Vec<String>> {
        let cwd = checkout.worktree.root();
        git_output(cwd, &["add", "--all", "--", ":/"]).await?;
        let names =
            git_output(cwd, &["diff", "--cached", "--name-only", "--no-renames", "-z", &checkout.baseline]).await?;
        let prefix = self.cwd.strip_prefix(&self.repo)?;
        let mut changed = Vec::new();
        for name in std::str::from_utf8(&names)?.split_terminator('\0') {
            let relative = Path::new(name).strip_prefix(prefix).ok().filter(|path| in_scope(path, scopes));
            let Some(relative) = relative else {
                anyhow::bail!("The worker changed {name} outside its file scope. Its patch was not applied.");
            };
            changed.push(relative.display().to_string());
        }
        if changed.is_empty() {
            return Ok(changed);
        }
        let patch = git_output(
            cwd,
            &["diff", "--cached", "--binary", "--no-ext-diff", "--no-textconv", "--no-renames", &checkout.baseline],
        )
        .await?;
        ensure!(patch.len() <= MAX_PATCH_BYTES, "The worker patch exceeds {MAX_PATCH_BYTES} bytes");
        let mut patches = self.patches.lock().await;
        ensure!(
            patches.iter().map(Vec::len).sum::<usize>() + patch.len() <= MAX_DELIVERED_BYTES,
            "Swarm patches exceed {MAX_DELIVERED_BYTES} bytes",
        );
        ensure!(
            git_string(&self.repo, &["rev-parse", "--verify", "HEAD"]).await? == self.base,
            "The operator's Git HEAD changed during the swarm"
        );
        ensure!(!cancel.is_cancelled(), "The swarm turn was cancelled before delivery");
        apply(&self.repo, &patch).await.context("Could not apply the worker patch to the operator's checkout")?;
        patches.push(patch);
        Ok(changed)
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir(&self.directory);
    }
}

impl Checkout {
    pub fn cwd(&self) -> &Path {
        self.worktree.cwd()
    }

    pub async fn discard(self) -> anyhow::Result<()> {
        self.worktree.discard().await
    }
}

/// Resolve a write target within the member checkout, allowing new files but no symlink traversal.
pub(super) fn scoped_target(raw: &Path, cwd: &Path, scopes: &[PathBuf]) -> bool {
    let relative = if raw.is_absolute() {
        let Ok(relative) = raw.strip_prefix(cwd) else { return false };
        relative
    } else {
        raw
    };
    let relative = relative.strip_prefix(".").unwrap_or(relative);
    if !in_scope(relative, scopes) {
        return false;
    }
    let mut target = cwd.to_path_buf();
    for component in relative.components() {
        target.push(component);
        match std::fs::symlink_metadata(&target) {
            Ok(metadata) if metadata.is_symlink() => return false,
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => break,
            Err(_) => return false,
        }
    }
    true
}

fn in_scope(path: &Path, scopes: &[PathBuf]) -> bool {
    path.components().all(|part| matches!(part, Component::Normal(_)))
        && !path.as_os_str().is_empty()
        && scopes.iter().any(|scope| path.starts_with(scope))
}

async fn git_string(cwd: &Path, args: &[&str]) -> anyhow::Result<String> {
    Ok(String::from_utf8(git_output(cwd, args).await?)?.trim_end_matches(['\r', '\n']).to_owned())
}

async fn git_output(cwd: &Path, args: &[&str]) -> anyhow::Result<Vec<u8>> {
    let output = git_command(cwd).args(args).output().await?;
    ensure!(output.status.success(), "Git command failed: {}", String::from_utf8_lossy(&output.stderr).trim());
    Ok(output.stdout)
}

async fn apply(cwd: &Path, patch: &[u8]) -> anyhow::Result<()> {
    let mut child = git_command(cwd)
        .args(["apply", "--whitespace=nowarn", "--binary", "--", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stdin = child.stdin.take().context("Git patch input pipe was unavailable")?;
    let (written, output) = tokio::join!(async move { stdin.write_all(patch).await }, child.wait_with_output(),);
    let output = output?;
    ensure!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr).trim());
    written?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn worktree_deliveries_respect_scope_and_the_operator_index() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        let cwd = repo.join("src");
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::write(cwd.join("lib.rs"), "base\n").unwrap();
        std::fs::write(repo.join("outside.txt"), "outside\n").unwrap();
        git_output(&repo, &["init"]).await.unwrap();
        git_output(&repo, &["add", "--all"]).await.unwrap();
        git_output(
            &repo,
            &[
                "-c",
                "user.name=Dusk",
                "-c",
                "user.email=test@example.invalid",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-m",
                "fixture",
            ],
        )
        .await
        .unwrap();
        let work = Workspace::prepare(&cwd, tmp.path().join("isolated")).await.unwrap();
        let scopes = [PathBuf::from("lib.rs"), PathBuf::from("extra.rs")];
        let cancel = CancellationToken::new();

        let first = work.checkout("first").await.unwrap();
        let other = work.checkout("other").await.unwrap();
        std::fs::write(first.cwd().join("lib.rs"), "reviewed\n").unwrap();
        std::fs::write(first.cwd().join("extra.rs"), "added\n").unwrap();
        assert_eq!(std::fs::read_to_string(cwd.join("lib.rs")).unwrap(), "base\n");
        assert_eq!(work.deliver(&first, &scopes, &cancel).await.unwrap(), ["extra.rs", "lib.rs"]);
        first.discard().await.unwrap();
        assert!(git_string(&repo, &["diff", "--cached", "--name-only"]).await.unwrap().is_empty());
        assert_eq!(std::fs::read_to_string(cwd.join("lib.rs")).unwrap(), "reviewed\n");

        std::fs::write(other.cwd().join("lib.rs"), "conflicting\n").unwrap();
        assert!(work.deliver(&other, &scopes, &cancel).await.is_err());
        other.discard().await.unwrap();
        assert_eq!(std::fs::read_to_string(cwd.join("lib.rs")).unwrap(), "reviewed\n");

        let verifier = work.checkout("verify").await.unwrap();
        assert_eq!(std::fs::read_to_string(verifier.cwd().join("extra.rs")).unwrap(), "added\n");
        assert_eq!(git_string(verifier.worktree.root(), &["diff", "--name-only"]).await.unwrap(), "src/lib.rs");
        std::fs::write(verifier.worktree.root().join("outside.txt"), "attempt\n").unwrap();
        assert!(
            work.deliver(&verifier, &scopes, &cancel).await.unwrap_err().to_string().contains("outside its file scope")
        );
        verifier.discard().await.unwrap();
        assert_eq!(std::fs::read_to_string(repo.join("outside.txt")).unwrap(), "outside\n");
    }

    #[test]
    fn scoped_targets_accept_new_files_and_reject_sibling_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let scopes = [PathBuf::from("src")];
        assert!(scoped_target(Path::new("./src/file.rs"), tmp.path(), &scopes));
        assert!(!scoped_target(Path::new("src/../other.txt"), tmp.path(), &scopes));
        assert!(!scoped_target(Path::new("src-backup/file.rs"), tmp.path(), &scopes));
        assert!(!scoped_target(Path::new("src/file.rs"), tmp.path(), &[]));
    }
}
