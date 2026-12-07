//! `piConfig` rebranding. Upstream reads `name` and `configDir` from `package.json`;
//! a Rust fork sets `PI_CONFIG_NAME` and `PI_CONFIG_DIR` when it builds the binary.

use std::path::{Path, PathBuf};

/// Default executable name used by Cargo and packaged releases.
pub const BINARY_NAME: &str = "dusk";

/// The CLI name unless the build sets `PI_CONFIG_NAME`.
pub const APP_NAME: &str = match option_env!("PI_CONFIG_NAME") {
    Some(name) => name,
    None => BINARY_NAME,
};

/// The branded CLI version, with a build identifier for the native profile.
pub const CLI_VERSION: &str = if cfg!(feature = "onx-native") {
    concat!(env!("CARGO_PKG_VERSION"), "+dusk.native")
} else {
    env!("CARGO_PKG_VERSION")
};

/// The project and home configuration directory name, `.pi` unless the build sets `PI_CONFIG_DIR`.
pub const CONFIG_DIR_NAME: &str = match option_env!("PI_CONFIG_DIR") {
    Some(dir) => dir,
    None => ".pi",
};

/// The banner title, or the name supplied by a custom build.
pub fn app_title() -> &'static str {
    option_env!("PI_CONFIG_NAME").unwrap_or("Dusk CLI")
}

fn config_env_prefix() -> String {
    // Keep existing scripts and shared agent directories working after the rename.
    option_env!("PI_CONFIG_NAME").unwrap_or("pi").to_uppercase()
}

/// `PI_CODING_AGENT_DIR`, or `<NAME>_CODING_AGENT_DIR` for a custom build.
pub fn agent_dir_env_var() -> String {
    format!("{}_CODING_AGENT_DIR", config_env_prefix())
}

/// `PI_CODING_AGENT_SESSION_DIR`, or `<NAME>_CODING_AGENT_SESSION_DIR` for a custom build.
pub fn session_dir_env_var() -> String {
    format!("{}_CODING_AGENT_SESSION_DIR", config_env_prefix())
}

/// `<home>/<configDir>/agent`, the agent directory when the environment does not override it.
pub fn default_agent_dir(home: &Path) -> PathBuf {
    home.join(CONFIG_DIR_NAME).join("agent")
}

/// `<cwd>/<configDir>`, the project configuration directory.
pub fn project_config_dir(cwd: &Path) -> PathBuf {
    cwd.join(CONFIG_DIR_NAME)
}

/// `<cwd>/<configDir>/<entry>`. In a linked git worktree without that entry, the main checkout's
/// copy when it exists, so untracked project settings apply in every worktree of a repository.
pub fn project_config_path(cwd: &Path, entry: impl AsRef<Path>) -> PathBuf {
    let entry = Path::new(CONFIG_DIR_NAME).join(entry);
    let local = cwd.join(&entry);
    if local.exists() {
        return local;
    }
    super::context::main_checkout_dir(cwd).map(|main| main.join(&entry)).filter(|path| path.exists()).unwrap_or(local)
}

/// The directory of the project `settings.json` that applies: relative entries, overrides, and
/// project package installs resolve from it.
pub fn project_settings_dir(cwd: &Path) -> PathBuf {
    let settings = project_config_path(cwd, "settings.json");
    settings.parent().map_or_else(|| project_config_dir(cwd), Path::to_path_buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_brand_preserves_upstream_configuration() {
        if option_env!("PI_CONFIG_NAME").is_none() {
            assert_eq!(APP_NAME, "dusk");
            assert_eq!(app_title(), "Dusk CLI");
            assert_eq!(agent_dir_env_var(), "PI_CODING_AGENT_DIR");
            assert_eq!(session_dir_env_var(), "PI_CODING_AGENT_SESSION_DIR");
        }
        if option_env!("PI_CONFIG_DIR").is_none() {
            assert_eq!(default_agent_dir(Path::new("/home/u")), Path::new("/home/u/.pi/agent"));
        }
    }
}
