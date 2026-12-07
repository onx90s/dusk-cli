use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, ensure};
use serde_json::{Value, json};
use tokio::process::Command;

pub(in crate::agent_session) struct Worktree {
    repo: PathBuf,
    path: PathBuf,
    cwd: PathBuf,
    base: String,
    branch: String,
}

impl Worktree {
    pub async fn create(cwd: &Path, directory: &Path, id: &str) -> anyhow::Result<Self> {
        let base = git(cwd, ["rev-parse", "--verify", "HEAD"]).await?;
        Self::create_at(cwd, directory, id, base).await
    }

    pub async fn create_at(cwd: &Path, directory: &Path, id: &str, base: String) -> anyhow::Result<Self> {
        let repo = PathBuf::from(git(cwd, ["rev-parse", "--show-toplevel"]).await?);
        let canonical = cwd.canonicalize()?;
        let repo = repo.canonicalize()?;
        let subdir = canonical.strip_prefix(&repo).context("Working directory is outside the Git root")?;
        tokio::fs::create_dir_all(directory).await?;
        let path = directory.canonicalize()?.join(id);
        let branch = format!("pi-agent-{id}");
        let worktree = Self { repo, cwd: path.join(subdir), path, base, branch };
        let created = git(
            &worktree.repo,
            [
                OsStr::new("worktree"),
                OsStr::new("add"),
                OsStr::new("--detach"),
                worktree.path.as_os_str(),
                OsStr::new(&worktree.base),
            ],
        )
        .await;
        if let Err(error) = created {
            if worktree.path.exists() {
                let cleanup = worktree.remove().await;
                return Err(error.context(match cleanup {
                    Ok(()) => "Failed to create worktree".into(),
                    Err(cleanup) => {
                        format!("Failed to create worktree and clean {}: {cleanup:#}", worktree.path.display())
                    }
                }));
            }
            return Err(error);
        }
        if !worktree.cwd.is_dir() {
            worktree.remove().await?;
            anyhow::bail!("The current subdirectory is absent from the committed worktree");
        }
        Ok(worktree)
    }

    pub fn cwd(&self) -> &Path {
        &self.cwd
    }

    #[cfg(feature = "onx-native")]
    pub fn root(&self) -> &Path {
        &self.path
    }

    #[cfg(feature = "onx-native")]
    pub async fn discard(self) -> anyhow::Result<()> {
        git(&self.repo, [OsStr::new("worktree"), OsStr::new("remove"), OsStr::new("--force"), self.path.as_os_str()])
            .await?;
        Ok(())
    }

    async fn remove(&self) -> anyhow::Result<()> {
        git(&self.repo, [OsStr::new("worktree"), OsStr::new("remove"), self.path.as_os_str()]).await?;
        Ok(())
    }

    pub async fn finish(&self) -> anyhow::Result<Value> {
        let dirty = !git(&self.path, ["status", "--porcelain", "--untracked-files=all"]).await?.is_empty();
        let head = git(&self.path, ["rev-parse", "--verify", "HEAD"]).await?;
        if !dirty && self.base == head {
            self.remove().await?;
            return Ok(json!({"base":self.base,"removed":true,"sourceChangesIncluded":false}));
        }
        git(&self.path, ["branch", &self.branch]).await?;
        Ok(json!({
            "base":self.base, "path":self.path, "branch":self.branch, "dirty":dirty,
            "removed":false, "sourceChangesIncluded":false
        }))
    }

    pub fn reference(&self) -> Value {
        json!({"base":self.base,"path":self.path,"sourceChangesIncluded":false})
    }
}

async fn git(cwd: &Path, arguments: impl IntoIterator<Item = impl AsRef<OsStr>>) -> anyhow::Result<String> {
    let output = git_command(cwd).args(arguments).output().await?;
    ensure!(output.status.success(), "Git worktree command failed: {}", String::from_utf8_lossy(&output.stderr).trim());
    Ok(String::from_utf8(output.stdout)?.trim_end_matches(['\r', '\n']).to_string())
}

pub(in crate::agent_session) fn git_command(cwd: &Path) -> Command {
    let mut command = Command::new("git");
    command
        .current_dir(cwd)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_COMMON_DIR")
        .args(["-c", "core.hooksPath=/dev/null", "-c", "core.fsmonitor=false"])
        .kill_on_drop(true);
    command
}
