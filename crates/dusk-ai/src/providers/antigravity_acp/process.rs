//! Finding and starting the official Antigravity CLI (`agy`) or the legacy standalone ACP server.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;

use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::mpsc;

use super::ccpa_proxy::{CcpaProxy, ObservedCcpaModel};
use crate::providers::acp::connection::Connection;

const CLI_BINARY_NAMES: [&str; 2] = ["agy", "agy.exe"];
const LEGACY_BINARY_NAMES: [&str; 2] = ["agy_acp_server.par", "agy_acp_server.exe"];
const LOOPBACK: &str = "localhost,127.0.0.1,::1";
/// The server prints this line, then the Google sign-in URL, to stderr.
const SIGN_IN_PREFIX: &str = "Open the following link to authenticate the ACP server: ";

pub(crate) const NOT_INSTALLED: &str = "Google Antigravity CLI (agy) is not installed. Run /login google-antigravity to install it, or set AGY_BINARY to the path of agy.";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BinaryKind {
    /// Official Antigravity CLI (`agy` / `agy.exe`), supporting direct CLI subcommands,
    /// `stream-json` headless RPC, and built-in `agy acp`.
    AgyCli,
    /// Legacy standalone ACP server (`agy_acp_server.par` / `agy_acp_server.exe`).
    LegacyAcpServer,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ResolvedBinary {
    pub path: PathBuf,
    pub kind: BinaryKind,
}

fn executable(path: &Path) -> bool {
    let Ok(metadata) = path.metadata() else { return false };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        metadata.is_file()
    }
}

fn home_dirs(env: &dyn Fn(&str) -> Option<String>) -> Vec<PathBuf> {
    let mut homes = Vec::new();
    for name in ["HOME", "USERPROFILE"] {
        if let Some(value) = env(name).filter(|value| !value.trim().is_empty()) {
            let path = PathBuf::from(value);
            if !homes.contains(&path) {
                homes.push(path);
            }
        }
    }
    homes
}

fn expand_home(path: &str, env: &dyn Fn(&str) -> Option<String>) -> PathBuf {
    match (path.strip_prefix("~/").or_else(|| path.strip_prefix("~\\")), home_dirs(env).into_iter().next()) {
        (Some(rest), Some(home)) => home.join(rest),
        _ => PathBuf::from(path),
    }
}

fn classify_override(path: &Path, default_kind: BinaryKind) -> BinaryKind {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return default_kind;
    };
    let lower = name.to_ascii_lowercase();
    if lower == "agy" || lower == "agy.exe" {
        BinaryKind::AgyCli
    } else if lower.contains("acp_server") {
        BinaryKind::LegacyAcpServer
    } else {
        default_kind
    }
}

/// Locates the Antigravity binary:
/// 1. Explicit CLI overrides (`PI_ANTIGRAVITY_CLI`, `AGY_BINARY`),
/// 2. Explicit legacy ACP overrides (`PI_ANTIGRAVITY_ACP_SERVER`, `AGY_ACP_BIN`),
/// 3. Official `agy` CLI (`~/.local/bin/agy`, `%LOCALAPPDATA%\agy\bin\agy.exe`, `PATH`),
/// 4. Legacy standalone `agy_acp_server` (`~/.local/opt/agy-acp/current/`, `~/.local/bin/`, `PATH`).
pub(crate) fn locate_binary(env: &dyn Fn(&str) -> Option<String>) -> Option<ResolvedBinary> {
    let mut candidates: Vec<ResolvedBinary> = Vec::new();
    for name in ["PI_ANTIGRAVITY_CLI", "AGY_BINARY"] {
        if let Some(value) = env(name).filter(|value| !value.trim().is_empty()) {
            let path = expand_home(value.trim(), env);
            let kind = classify_override(&path, BinaryKind::AgyCli);
            candidates.push(ResolvedBinary { path, kind });
        }
    }
    for name in ["PI_ANTIGRAVITY_ACP_SERVER", "AGY_ACP_BIN"] {
        if let Some(value) = env(name).filter(|value| !value.trim().is_empty()) {
            let path = expand_home(value.trim(), env);
            let kind = classify_override(&path, BinaryKind::LegacyAcpServer);
            candidates.push(ResolvedBinary { path, kind });
        }
    }
    // Official `agy` CLI install paths.
    for home in home_dirs(env) {
        for name in CLI_BINARY_NAMES {
            candidates.push(ResolvedBinary { path: home.join(".local/bin").join(name), kind: BinaryKind::AgyCli });
        }
        candidates.push(ResolvedBinary { path: home.join("AppData/Local/agy/bin/agy.exe"), kind: BinaryKind::AgyCli });
    }
    if let Some(local_app_data) = env("LOCALAPPDATA").filter(|value| !value.trim().is_empty()) {
        candidates.push(ResolvedBinary {
            path: PathBuf::from(local_app_data.trim()).join("agy/bin/agy.exe"),
            kind: BinaryKind::AgyCli,
        });
    }
    for directory in env("PATH").iter().flat_map(|path| std::env::split_paths(path).collect::<Vec<_>>()) {
        for name in CLI_BINARY_NAMES {
            candidates.push(ResolvedBinary { path: directory.join(name), kind: BinaryKind::AgyCli });
        }
    }
    // Legacy standalone ACP server paths.
    for home in home_dirs(env) {
        for name in LEGACY_BINARY_NAMES {
            candidates.push(ResolvedBinary {
                path: home.join(".local/opt/agy-acp/current").join(name),
                kind: BinaryKind::LegacyAcpServer,
            });
            candidates
                .push(ResolvedBinary { path: home.join(".local/bin").join(name), kind: BinaryKind::LegacyAcpServer });
        }
    }
    for directory in env("PATH").iter().flat_map(|path| std::env::split_paths(path).collect::<Vec<_>>()) {
        for name in LEGACY_BINARY_NAMES {
            candidates.push(ResolvedBinary { path: directory.join(name), kind: BinaryKind::LegacyAcpServer });
        }
    }
    candidates.into_iter().find(|candidate| executable(&candidate.path))
}

pub(crate) fn locate(env: &dyn Fn(&str) -> Option<String>) -> Option<PathBuf> {
    locate_binary(env).map(|resolved| resolved.path)
}

/// Arguments for spawning ACP mode on `binary`.
fn acp_arguments(binary: &ResolvedBinary, ccpa_proxy: Option<&CcpaProxy>) -> Vec<String> {
    match binary.kind {
        BinaryKind::AgyCli => {
            let mut args = vec!["acp".to_string(), "--disable-telemetry".to_string()];
            if let Some(proxy) = ccpa_proxy {
                args.push(format!("--cloud_code_endpoint={}", proxy.url));
            }
            args
        }
        BinaryKind::LegacyAcpServer => legacy_arguments(&binary.path),
    }
}

fn starts_with_shebang(binary: &Path) -> bool {
    use std::io::Read;

    let mut prefix = [0; 2];
    std::fs::File::open(binary).and_then(|mut file| file.read_exact(&mut prefix)).is_ok_and(|()| prefix == *b"#!")
}

/// Google's legacy Linux build without a `#!` line takes `--uid=`.
fn legacy_arguments(binary: &Path) -> Vec<String> {
    #[cfg(target_os = "linux")]
    {
        if !starts_with_shebang(binary) {
            return vec!["--uid=".into()];
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = binary;
    Vec::new()
}

/// A running server; dropping it stops the process.
pub(crate) struct Server {
    pub connection: Arc<Connection>,
    /// The Google sign-in URLs that the server prints to stderr.
    pub sign_in: mpsc::UnboundedReceiver<String>,
    child: Child,
    ccpa_proxy: Option<CcpaProxy>,
    /// True only for native legacy `agy_acp_server` binaries backed by our loopback CCPA proxy.
    /// Official `agy` CLI already exposes Claude models natively in its selector, and test scripts
    /// should not fabricate models they do not advertise.
    legacy_claude_fallback: bool,
}

impl Server {
    /// Stops the server and the processes it started, and waits for it to exit.
    pub(crate) async fn shutdown(&mut self) {
        crate::providers::acp::process::kill_group(&self.child);
        let _ = self.child.kill().await;
    }

    pub(crate) fn observed_credits(&self) -> Option<i64> {
        self.ccpa_proxy.as_ref().and_then(CcpaProxy::observed_credits)
    }

    pub(crate) fn observed_tier(&self) -> Option<String> {
        self.ccpa_proxy.as_ref().and_then(CcpaProxy::observed_tier)
    }

    pub(crate) fn observed_models(&self) -> Vec<ObservedCcpaModel> {
        self.ccpa_proxy.as_ref().map(CcpaProxy::observed_models).unwrap_or_default()
    }

    pub(crate) fn allows_legacy_claude_fallback(&self) -> bool {
        self.legacy_claude_fallback
    }

    pub(crate) fn has_ccpa_proxy(&self) -> bool {
        self.ccpa_proxy.is_some()
    }

    pub(crate) fn set_model_override(&self, model: Option<String>) {
        if let Some(proxy) = &self.ccpa_proxy {
            proxy.set_model_override(model);
        }
    }
}

/// A server dropped without `shutdown`, for example by a cancelled start, still takes its processes along.
impl Drop for Server {
    fn drop(&mut self) {
        crate::providers::acp::process::kill_group(&self.child);
    }
}

pub(crate) fn sign_in_url(line: &str) -> Option<String> {
    let url = line.split_once(SIGN_IN_PREFIX)?.1.split_whitespace().next()?;
    url.starts_with("https://").then(|| url.to_string())
}

/// Environment overrides for an isolated Antigravity account profile.
///
/// Legacy `agy_acp_server` stores per-account tokens under `GEMINI_HOME`. Official `agy` CLI uses
/// the OS keyring by default and ignores `GEMINI_HOME`; setting `AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1`
/// switches `agy` to file-based token storage at `$HOME/.gemini/jetski-standalone-oauth-token`, so
/// redirecting `HOME`/`USERPROFILE` and XDG dirs isolates each account cleanly without touching the
/// shared OS keyring.
pub(crate) fn account_env(kind: BinaryKind, gemini_home: Option<&Path>) -> Vec<(&'static str, String)> {
    let Some(home) = gemini_home else {
        return Vec::new();
    };
    let home_str = home.to_string_lossy().into_owned();
    let mut vars = vec![("GEMINI_HOME", home_str.clone())];
    if kind == BinaryKind::AgyCli {
        vars.push(("AGY_CLI_FORCE_FILE_TOKEN_STORAGE", "1".to_string()));
        vars.push(("HOME", home_str.clone()));
        vars.push(("USERPROFILE", home_str));
        vars.push(("XDG_CONFIG_HOME", home.join(".config").to_string_lossy().into_owned()));
        vars.push(("XDG_DATA_HOME", home.join(".local/share").to_string_lossy().into_owned()));
        vars.push(("XDG_CACHE_HOME", home.join(".cache").to_string_lossy().into_owned()));
    }
    vars
}

pub(crate) fn apply_account_env(command: &mut Command, kind: BinaryKind, gemini_home: Option<&Path>) {
    for (key, value) in account_env(kind, gemini_home) {
        command.env(key, value);
    }
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
}

pub(crate) fn spawn(
    binary: &ResolvedBinary,
    cwd: &Path,
    gemini_home: Option<&Path>,
    ccpa_proxy: Option<CcpaProxy>,
) -> std::io::Result<Server> {
    let no_proxy = |name: &str| match std::env::var(name) {
        Ok(existing) if !existing.is_empty() => format!("{existing},{LOOPBACK}"),
        _ => LOOPBACK.to_string(),
    };
    let mut command = Command::new(&binary.path);
    command
        .args(acp_arguments(binary, ccpa_proxy.as_ref()))
        .current_dir(cwd)
        .env("NO_PROXY", no_proxy("NO_PROXY"))
        .env("no_proxy", no_proxy("no_proxy"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    apply_account_env(&mut command, binary.kind, gemini_home);
    if binary.kind == BinaryKind::LegacyAcpServer
        && let Some(proxy) = &ccpa_proxy
    {
        command.env("AGY_ACP_CCPA_BASE_URL", &proxy.url);
    }
    #[cfg(unix)]
    command.process_group(0);
    let mut child = command.spawn()?;
    let stdin = child.stdin.take().ok_or_else(|| std::io::Error::other("no stdin"))?;
    let stdout = child.stdout.take().ok_or_else(|| std::io::Error::other("no stdout"))?;
    let stderr = child.stderr.take().ok_or_else(|| std::io::Error::other("no stderr"))?;
    let (urls, sign_in) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let mut lines = BufReader::new(stderr).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            if let Some(url) = sign_in_url(&line) {
                let _ = urls.send(url);
            }
        }
    });
    let legacy_claude_fallback =
        binary.kind == BinaryKind::LegacyAcpServer && ccpa_proxy.is_some() && !starts_with_shebang(&binary.path);
    Ok(Server {
        connection: Connection::new(super::LABEL, stdout, stdin),
        sign_in,
        child,
        ccpa_proxy,
        legacy_claude_fallback,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_override_wins_and_missing_files_are_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let binary = dir.path().join("agy_acp_server.par");
        std::fs::write(&binary, "#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let path = dir.path().to_string_lossy().to_string();
        let from_path = |name: &str| (name == "PATH").then(|| path.clone());
        assert_eq!(locate(&from_path), Some(binary.clone()));
        let override_missing = |name: &str| match name {
            "PI_ANTIGRAVITY_ACP_SERVER" => Some("/nonexistent/agy".to_string()),
            "PATH" => Some(path.clone()),
            _ => None,
        };
        assert_eq!(locate(&override_missing), Some(binary.clone()));
        assert!(legacy_arguments(&binary).is_empty());
        assert_eq!(locate(&|_: &str| None), None);
    }

    #[test]
    fn prefers_agy_cli_over_legacy_server_and_respects_explicit_overrides() {
        let dir = tempfile::tempdir().unwrap();
        let agy = dir.path().join("agy");
        let legacy = dir.path().join("agy_acp_server.par");
        std::fs::write(&agy, "#!/bin/sh\n").unwrap();
        std::fs::write(&legacy, "#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&agy, std::fs::Permissions::from_mode(0o755)).unwrap();
            std::fs::set_permissions(&legacy, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let path = dir.path().to_string_lossy().to_string();
        let from_path = |name: &str| (name == "PATH").then(|| path.clone());
        assert_eq!(locate_binary(&from_path), Some(ResolvedBinary { path: agy.clone(), kind: BinaryKind::AgyCli }));

        let pinned_legacy = |name: &str| match name {
            "PI_ANTIGRAVITY_ACP_SERVER" => Some(legacy.to_string_lossy().into_owned()),
            "PATH" => Some(path.clone()),
            _ => None,
        };
        assert_eq!(
            locate_binary(&pinned_legacy),
            Some(ResolvedBinary { path: legacy, kind: BinaryKind::LegacyAcpServer })
        );

        let args = acp_arguments(&ResolvedBinary { path: agy, kind: BinaryKind::AgyCli }, None);
        assert_eq!(args, ["acp", "--disable-telemetry"]);
    }

    #[test]
    fn locates_server_under_userprofile_when_home_is_missing_or_empty() {
        let dir = tempfile::tempdir().unwrap();
        let current = dir.path().join(".local/opt/agy-acp/current");
        std::fs::create_dir_all(&current).unwrap();
        let binary = current.join("agy_acp_server.exe");
        std::fs::write(&binary, "MZ").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let home = dir.path().to_string_lossy().to_string();
        let userprofile_only = |name: &str| (name == "USERPROFILE").then(|| home.clone());
        assert_eq!(locate(&userprofile_only), Some(binary.clone()));

        let empty_home = |name: &str| match name {
            "HOME" => Some(String::new()),
            "USERPROFILE" => Some(home.clone()),
            _ => None,
        };
        assert_eq!(locate(&empty_home), Some(binary.clone()));

        let tilde_override = |name: &str| match name {
            "PI_ANTIGRAVITY_ACP_SERVER" => Some("~\\.local/opt/agy-acp/current/agy_acp_server.exe".into()),
            "USERPROFILE" => Some(home.clone()),
            _ => None,
        };
        assert_eq!(locate(&tilde_override), Some(binary));
    }

    #[test]
    fn native_binary_arguments_do_not_depend_on_the_rest_of_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("agy");
        std::fs::write(&file, b"\x7fELF").unwrap();
        std::fs::OpenOptions::new().write(true).open(&file).unwrap().set_len(1024 * 1024 * 1024).unwrap();
        if cfg!(target_os = "linux") {
            assert_eq!(legacy_arguments(&file), ["--uid="]);
        } else {
            assert!(legacy_arguments(&file).is_empty());
        }
    }

    #[test]
    fn reads_the_sign_in_url_from_the_stderr_line() {
        let line = format!("{SIGN_IN_PREFIX}https://accounts.google.com/o/oauth2/auth?client_id=x");
        assert_eq!(sign_in_url(&line).as_deref(), Some("https://accounts.google.com/o/oauth2/auth?client_id=x"));
        assert_eq!(sign_in_url("INFO Could not open a browser automatically"), None);
    }

    /// The server and a process it started have both ended, and the server is reaped, after `shutdown`.
    #[cfg(unix)]
    #[tokio::test]
    async fn shutdown_stops_the_server_and_its_process_group() {
        use std::os::unix::fs::PermissionsExt;
        use std::time::Duration;
        let dir = tempfile::tempdir().unwrap();
        let binary = ResolvedBinary { path: dir.path().join("agy_acp_server"), kind: BinaryKind::LegacyAcpServer };
        std::fs::write(&binary.path, "#!/bin/sh\nsleep 300 &\necho $! > grandchild.pid\nwait\n").unwrap();
        std::fs::set_permissions(&binary.path, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut server = spawn(&binary, dir.path(), None, None).unwrap();
        let leader = i32::try_from(server.child.id().unwrap()).unwrap();
        let pid_file = dir.path().join("grandchild.pid");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        let grandchild = loop {
            let pid = std::fs::read_to_string(&pid_file).ok().and_then(|text| text.trim().parse::<i32>().ok());
            if let Some(pid) = pid.filter(|pid| *pid > 0) {
                break pid;
            }
            assert!(tokio::time::Instant::now() < deadline, "the fake server did not start its child");
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        server.shutdown().await;
        let alive = |pid: i32| {
            rustix::process::Pid::from_raw(pid).is_some_and(|pid| rustix::process::test_kill_process(pid).is_ok())
        };
        assert!(!alive(leader), "the server is reaped when shutdown returns");
        while alive(grandchild) {
            assert!(tokio::time::Instant::now() < deadline, "the server's child outlived shutdown");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// A server dropped mid-start, as a timed-out open drops it, still stops the processes it started.
    #[cfg(unix)]
    #[tokio::test]
    async fn dropping_a_server_stops_its_process_group() {
        use std::os::unix::fs::PermissionsExt;
        use std::time::Duration;
        let dir = tempfile::tempdir().unwrap();
        let binary = ResolvedBinary { path: dir.path().join("agy_acp_server"), kind: BinaryKind::LegacyAcpServer };
        std::fs::write(&binary.path, "#!/bin/sh\nsleep 300 &\necho $! > grandchild.pid\nwait\n").unwrap();
        std::fs::set_permissions(&binary.path, std::fs::Permissions::from_mode(0o755)).unwrap();
        let server = spawn(&binary, dir.path(), None, None).unwrap();
        let pid_file = dir.path().join("grandchild.pid");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        let grandchild = loop {
            let pid = std::fs::read_to_string(&pid_file).ok().and_then(|text| text.trim().parse::<i32>().ok());
            if let Some(pid) = pid.filter(|pid| *pid > 0) {
                break pid;
            }
            assert!(tokio::time::Instant::now() < deadline, "the fake server did not start its child");
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        drop(server);
        let alive = |pid: i32| {
            rustix::process::Pid::from_raw(pid).is_some_and(|pid| rustix::process::test_kill_process(pid).is_ok())
        };
        while alive(grandchild) {
            assert!(tokio::time::Instant::now() < deadline, "the server's child outlived the dropped server");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[test]
    fn account_env_isolates_agy_cli_file_token_storage_and_home() {
        assert!(account_env(BinaryKind::AgyCli, None).is_empty());
        assert!(account_env(BinaryKind::LegacyAcpServer, None).is_empty());

        let home = Path::new("/tmp/antigravity-account-2");
        let legacy = account_env(BinaryKind::LegacyAcpServer, Some(home));
        assert_eq!(legacy, vec![("GEMINI_HOME", home.to_string_lossy().into_owned())]);

        let cli: std::collections::BTreeMap<&str, String> =
            account_env(BinaryKind::AgyCli, Some(home)).into_iter().collect();
        assert_eq!(cli.get("GEMINI_HOME").map(String::as_str), Some("/tmp/antigravity-account-2"));
        assert_eq!(cli.get("AGY_CLI_FORCE_FILE_TOKEN_STORAGE").map(String::as_str), Some("1"));
        assert_eq!(cli.get("HOME").map(String::as_str), Some("/tmp/antigravity-account-2"));
        assert_eq!(cli.get("USERPROFILE").map(String::as_str), Some("/tmp/antigravity-account-2"));
        assert_eq!(
            cli.get("XDG_CONFIG_HOME").map(String::as_str),
            Some(home.join(".config").to_string_lossy().as_ref())
        );
        assert_eq!(
            cli.get("XDG_DATA_HOME").map(String::as_str),
            Some(home.join(".local/share").to_string_lossy().as_ref())
        );
        assert_eq!(cli.get("XDG_CACHE_HOME").map(String::as_str), Some(home.join(".cache").to_string_lossy().as_ref()));
    }
}
