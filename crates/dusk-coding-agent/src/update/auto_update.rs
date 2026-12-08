//! Silent background self-update for standalone GitHub Release installations using `self_update`.
//!
//! Runs on a blocking worker thread after interactive startup without blocking the UI or printing
//! anything to stdout/stderr. Never touches development builds under `target/`, `cargo install`
//! binaries, or Homebrew installations.

use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use super::install::{InstallMethod, detect_install_method};
use super::release::release_target;
use crate::platform::VERSION;
use crate::resources::brand::BINARY_NAME;

pub const DISABLE_ENV: &str = "DUSK_NO_AUTO_UPDATE";
const COOLDOWN_SECS: u64 = 24 * 60 * 60;
const COOLDOWN_FILE: &str = "auto-update-last-check";

/// Returns `true` when `DUSK_NO_AUTO_UPDATE` opts out of background auto-updates.
pub fn auto_update_disabled(env_value: Option<&str>) -> bool {
    env_value.is_some_and(|raw| matches!(raw.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
}

/// Returns `true` if `executable` lives inside a Cargo `target/` build directory (such as
/// `target/debug`, `target/release`, `target/release-fast`, or `target/<triple>/release`).
pub fn is_dev_binary_path(executable: &Path) -> bool {
    let check = |path: &Path| {
        let components: Vec<&std::ffi::OsStr> = path
            .components()
            .filter_map(|component| match component {
                Component::Normal(name) => Some(name),
                _ => None,
            })
            .collect();
        for (idx, part) in components.iter().enumerate() {
            if *part != "target" {
                continue;
            }
            let next_is_profile = |offset: usize| {
                components
                    .get(idx + offset)
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| matches!(name, "debug" | "release" | "release-fast" | "deps"))
            };
            if next_is_profile(1) || next_is_profile(2) {
                return true;
            }
        }
        false
    };

    if check(executable) {
        return true;
    }
    executable.canonicalize().is_ok_and(|resolved| check(&resolved))
}

/// Full release target triple for the running executable, distinguishing `linux-gnu` from
/// `linux-musl` so `self_update` selects the exact archive asset.
pub fn auto_update_target() -> Option<&'static str> {
    if cfg!(all(target_os = "linux", target_arch = "x86_64", target_env = "gnu")) {
        Some("x86_64-unknown-linux-gnu")
    } else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        Some("x86_64-unknown-linux-musl")
    } else {
        release_target()
    }
}

/// Archive-internal path matching `.github/workflows/release.yml`'s `Package` step.
pub fn bin_path_in_archive() -> &'static str {
    if cfg!(windows) { "dusk-v{{ version }}-{{ target }}/dusk.exe" } else { "dusk-v{{ version }}-{{ target }}/dusk" }
}

pub fn cooldown_elapsed(stamp_path: &Path, now_secs: u64) -> bool {
    let Ok(content) = std::fs::read_to_string(stamp_path) else {
        return true;
    };
    let Ok(last) = content.trim().parse::<u64>() else {
        return true;
    };
    now_secs.saturating_sub(last) >= COOLDOWN_SECS
}

pub fn record_check_timestamp(stamp_path: &Path, now_secs: u64) {
    if let Some(parent) = stamp_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(stamp_path, now_secs.to_string());
}

fn unix_now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |elapsed| elapsed.as_secs())
}

fn user_home_dir() -> PathBuf {
    std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")).map(PathBuf::from).unwrap_or_default()
}

/// Evaluates all guards for running silent background auto-update.
pub fn should_run_auto_update(
    offline: bool,
    disable_env: Option<&str>,
    executable: &Path,
    cargo_home: Option<&Path>,
    home: &Path,
    stamp_path: &Path,
    now_secs: u64,
) -> bool {
    if offline || auto_update_disabled(disable_env) {
        return false;
    }
    if is_dev_binary_path(executable) {
        return false;
    }
    if detect_install_method(executable, cargo_home, home) != InstallMethod::Release {
        return false;
    }
    cooldown_elapsed(stamp_path, now_secs)
}

/// Spawns a completely silent background update task on a blocking worker thread if all guards pass.
/// Works in both default and `onx-native` release builds without blocking startup.
pub fn spawn_silent_auto_update(agent_dir: &Path) {
    let Ok(executable) = std::env::current_exe() else {
        return;
    };
    let Some(target) = auto_update_target() else {
        return;
    };
    let offline = crate::config::offline();
    let disable_env = pi_ai::env::process_env_value(DISABLE_ENV);
    let cargo_home = pi_ai::env::process_env_value("CARGO_HOME").map(PathBuf::from);
    let home = user_home_dir();
    let stamp_path = agent_dir.join("cache").join(COOLDOWN_FILE);
    let now_secs = unix_now_secs();

    if !should_run_auto_update(
        offline,
        disable_env.as_deref(),
        &executable,
        cargo_home.as_deref(),
        &home,
        &stamp_path,
        now_secs,
    ) {
        return;
    }

    record_check_timestamp(&stamp_path, now_secs);
    let token = pi_ai::env::process_env_value("GITHUB_TOKEN").filter(|token| !token.is_empty());

    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        return;
    };
    drop(runtime.spawn_blocking(move || {
        let _ = run_self_update_blocking(target, token.as_deref());
    }));
}

fn run_self_update_blocking(target: &str, token: Option<&str>) -> Result<(), self_update::errors::Error> {
    let mut builder = self_update::backends::github::Update::configure();
    builder
        .repo_owner("onx90s")
        .repo_name("dusk-cli")
        .bin_name(BINARY_NAME)
        .bin_path_in_archive(bin_path_in_archive())
        .target(target)
        .current_version(VERSION)
        .no_confirm(true)
        .show_download_progress(false)
        .show_output(false);
    if let Some(token) = token {
        builder.auth_token(token);
    }
    let _ = builder.build()?.update()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dev_binary_paths_are_rejected() {
        for path in [
            "/home/user/dusk-cli/target/debug/dusk",
            "/home/user/dusk-cli/target/release/dusk",
            "/home/user/dusk-cli/target/release-fast/dusk",
            "/home/user/dusk-cli/target/x86_64-unknown-linux-musl/release/dusk",
            "target/debug/dusk",
            "target/release/dusk.exe",
        ] {
            assert!(is_dev_binary_path(Path::new(path)), "expected dev path to be rejected: {path}");
        }

        for path in ["/usr/local/bin/dusk", "/home/user/.local/bin/dusk", "/opt/dusk/bin/dusk"] {
            assert!(!is_dev_binary_path(Path::new(path)), "expected release path to be allowed: {path}");
        }
    }

    #[test]
    fn env_opt_out_disables_auto_update() {
        assert!(auto_update_disabled(Some("1")));
        assert!(auto_update_disabled(Some("true")));
        assert!(auto_update_disabled(Some("TRUE")));
        assert!(auto_update_disabled(Some("yes")));
        assert!(!auto_update_disabled(None));
        assert!(!auto_update_disabled(Some("0")));
        assert!(!auto_update_disabled(Some("false")));
        assert!(!auto_update_disabled(Some("")));
    }

    #[test]
    fn cooldown_skips_within_24h_and_allows_after() {
        let dir = tempfile::tempdir().unwrap();
        let stamp = dir.path().join("cache").join(COOLDOWN_FILE);
        let now = 1_800_000_000;

        assert!(cooldown_elapsed(&stamp, now), "missing stamp should allow check");

        record_check_timestamp(&stamp, now);
        assert!(!cooldown_elapsed(&stamp, now), "immediate re-check should be skipped");
        assert!(!cooldown_elapsed(&stamp, now + COOLDOWN_SECS - 1), "check before 24h should be skipped");
        assert!(cooldown_elapsed(&stamp, now + COOLDOWN_SECS), "check at 24h should be allowed");
    }

    #[test]
    fn should_run_enforces_all_guards() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let cargo_bin = home.join(".cargo").join("bin");
        std::fs::create_dir_all(&cargo_bin).unwrap();
        let release_bin = dir.path().join("bin").join("dusk");
        std::fs::create_dir_all(release_bin.parent().unwrap()).unwrap();
        let cargo_exe = cargo_bin.join("dusk");
        let dev_exe = dir.path().join("target").join("release").join("dusk");
        let stamp = dir.path().join("cache").join(COOLDOWN_FILE);
        let now = 1_800_000_000;

        assert!(should_run_auto_update(false, None, &release_bin, None, &home, &stamp, now));
        assert!(!should_run_auto_update(true, None, &release_bin, None, &home, &stamp, now));
        assert!(!should_run_auto_update(false, Some("1"), &release_bin, None, &home, &stamp, now));
        assert!(!should_run_auto_update(false, None, &cargo_exe, None, &home, &stamp, now));
        assert!(!should_run_auto_update(false, None, &dev_exe, None, &home, &stamp, now));

        record_check_timestamp(&stamp, now);
        assert!(!should_run_auto_update(false, None, &release_bin, None, &home, &stamp, now + 60));
    }

    #[test]
    fn target_uses_full_triple_and_archive_path_matches_workflow() {
        if let Some(target) = auto_update_target() {
            assert_ne!(target, "x86_64-unknown-linux", "target must disambiguate musl vs gnu");
            assert!(
                target.ends_with("-musl")
                    || target.ends_with("-gnu")
                    || target.ends_with("-msvc")
                    || target.ends_with("-darwin")
                    || target.ends_with("-musleabihf"),
                "unexpected target triple: {target}"
            );
        }
        assert!(bin_path_in_archive().starts_with("dusk-v{{ version }}-{{ target }}/dusk"));
    }
}
