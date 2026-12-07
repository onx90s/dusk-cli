//! Optional Linux OS-level filesystem sandbox for `bash` via `bwrap` (bubblewrap).
//!
//! Keeps host binaries, toolchains, and configs readable (`--ro-bind / /`) while restricting writes
//! to the active workspace and an isolated `/tmp` tmpfs. Uses zero `unsafe` and zero extra crates.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

/// Decides whether a bash command runs inside the workspace sandbox.
#[derive(Clone)]
pub struct SandboxPolicy {
    workspace: PathBuf,
    enabled: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
}

impl std::fmt::Debug for SandboxPolicy {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SandboxPolicy")
            .field("workspace", &self.workspace)
            .field("active", &self.is_active())
            .finish()
    }
}

impl SandboxPolicy {
    /// Always run commands inside the sandbox bound to `workspace`.
    pub fn always(workspace: PathBuf) -> Self {
        Self { workspace, enabled: None }
    }

    /// Run commands inside the sandbox whenever `predicate()` returns `true`.
    pub fn guarded(workspace: PathBuf, predicate: Arc<dyn Fn() -> bool + Send + Sync>) -> Self {
        Self { workspace, enabled: Some(predicate) }
    }

    pub fn workspace(&self) -> &Path {
        &self.workspace
    }

    pub fn is_active(&self) -> bool {
        self.enabled.as_ref().is_none_or(|predicate| predicate())
    }
}

/// Resolve `bwrap` (bubblewrap) on `PATH`, cached per process.
pub fn bwrap_executable() -> Option<&'static Path> {
    static BWRAP: OnceLock<Option<PathBuf>> = OnceLock::new();
    BWRAP
        .get_or_init(|| {
            if !cfg!(target_os = "linux") {
                return None;
            }
            let path = std::env::var_os("PATH")?;
            std::env::split_paths(&path).map(|dir| dir.join("bwrap")).find(|candidate| candidate.is_file())
        })
        .as_deref()
}

/// Build `bwrap` arguments: read-only root, isolated `/tmp` tmpfs, read-write workspace bind, and
/// `--die-with-parent` so sandboxed processes cannot outlive Dusk.
pub fn build_bwrap_args(
    workspace: &Path,
    cwd: &Path,
    shell: &Path,
    shell_args: &[String],
    command: Option<&str>,
) -> Vec<OsString> {
    let canonical_ws = std::fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf());
    let canonical_cwd = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let mut args: Vec<OsString> = vec![
        "--ro-bind".into(),
        "/".into(),
        "/".into(),
        "--dev".into(),
        "/dev".into(),
        "--proc".into(),
        "/proc".into(),
        "--tmpfs".into(),
        "/tmp".into(),
        "--bind".into(),
        canonical_ws.as_os_str().to_os_string(),
        canonical_ws.as_os_str().to_os_string(),
    ];
    if workspace != canonical_ws {
        args.push("--bind".into());
        args.push(workspace.as_os_str().to_os_string());
        args.push(workspace.as_os_str().to_os_string());
    }
    args.push("--die-with-parent".into());
    args.push("--chdir".into());
    args.push(canonical_cwd.as_os_str().to_os_string());
    args.push("--".into());
    args.push(shell.as_os_str().to_os_string());
    for arg in shell_args {
        args.push(arg.into());
    }
    if let Some(cmd) = command {
        args.push(cmd.into());
    }
    args
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_bwrap_args_mounts_ro_root_tmpfs_and_rw_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path();
        let args = build_bwrap_args(ws, ws, Path::new("/bin/bash"), &["-c".into()], Some("echo hi"));
        let strings: Vec<String> = args.iter().map(|s| s.to_string_lossy().into_owned()).collect();
        assert_eq!(&strings[0..3], ["--ro-bind", "/", "/"]);
        assert!(strings.windows(2).any(|w| w == ["--tmpfs", "/tmp"]));
        assert!(strings.contains(&"--die-with-parent".to_string()));
        let canonical = std::fs::canonicalize(ws).unwrap().display().to_string();
        assert!(strings.windows(3).any(|w| w == ["--bind", canonical.as_str(), canonical.as_str()]));
        let sep = strings.iter().position(|s| s == "--").unwrap();
        assert_eq!(&strings[sep + 1..], ["/bin/bash", "-c", "echo hi"]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn bwrap_sandbox_confines_writes_to_workspace_and_tmp() {
        let Some(bwrap) = bwrap_executable() else { return };
        let workspace = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();

        // Probe whether this kernel/container permits unprivileged user namespaces for bwrap.
        let probe = std::process::Command::new(bwrap)
            .args(build_bwrap_args(
                workspace.path(),
                workspace.path(),
                Path::new("/bin/sh"),
                &["-c".into()],
                Some("true"),
            ))
            .status();
        let Ok(probe_status) = probe else { return };
        if !probe_status.success() {
            return;
        }

        let inside_file = workspace.path().join("allowed.txt");
        let outside_file = outside.path().join("blocked.txt");

        let ok = std::process::Command::new(bwrap)
            .args(build_bwrap_args(
                workspace.path(),
                workspace.path(),
                Path::new("/bin/sh"),
                &["-c".into()],
                Some(&format!("echo ok > '{}' && echo tmp > /tmp/sandbox-test.txt", inside_file.display())),
            ))
            .status()
            .unwrap();
        assert!(ok.success());
        assert_eq!(std::fs::read_to_string(&inside_file).unwrap().trim(), "ok");

        let blocked = std::process::Command::new(bwrap)
            .args(build_bwrap_args(
                workspace.path(),
                workspace.path(),
                Path::new("/bin/sh"),
                &["-c".into()],
                Some(&format!("echo nope > '{}'", outside_file.display())),
            ))
            .status()
            .unwrap();
        assert!(!blocked.success());
        assert!(!outside_file.exists());
    }
}
