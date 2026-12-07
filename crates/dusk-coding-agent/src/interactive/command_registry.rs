//! Single declarative registry of built-in interactive slash commands: name, help text,
//! build-profile visibility, argument parsing mode, and dispatch identifier.

use crate::build_profile;

/// Exhaustive identifier for every built-in interactive slash command.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum CommandId {
    Settings,
    Extensions,
    Acp,
    Model,
    Models,
    Tree,
    Thinking,
    Fast,
    Goal,
    MultiSession,
    Agents,
    Swarm,
    ScopedModels,
    Export,
    Import,
    Share,
    Bug,
    Copy,
    Name,
    Session,
    Changelog,
    Hotkeys,
    Widgets,
    Diff,
    Review,
    Context,
    Usage,
    Fork,
    Trust,
    Login,
    Logout,
    New,
    Compact,
    Init,
    Resume,
    Undo,
    Retry,
    Continue,
    Mcp,
    Llama,
    Reload,
    Quit,
}

/// How the dispatcher matches a command invocation against `/<name>`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ArgMode {
    /// Only exact `/<name>` matches (no trailing arguments).
    Exact,
    /// `/<name>` or `/<name> <args>` matches.
    Optional,
}

/// Complete static descriptor of one built-in slash command.
#[derive(Clone, Copy, Debug)]
pub(super) struct BuiltinCommandSpec {
    pub id: CommandId,
    pub name: &'static str,
    pub description: &'static str,
    pub hint: Option<&'static str>,
    pub enabled: bool,
    pub arg_mode: ArgMode,
}

const fn spec(
    id: CommandId,
    name: &'static str,
    description: &'static str,
    enabled: bool,
    arg_mode: ArgMode,
) -> BuiltinCommandSpec {
    BuiltinCommandSpec { id, name, description, hint: None, enabled, arg_mode }
}

/// Single source of truth for built-in slash commands across autocomplete and dispatch.
pub(super) const COMMAND_SPECS: &[BuiltinCommandSpec] = &[
    spec(CommandId::Settings, "settings", "Preferences", true, ArgMode::Exact),
    spec(
        CommandId::Extensions,
        "extensions",
        "Manage extensions",
        build_profile::ALLOW_EXTENSIONS_BROWSER,
        ArgMode::Exact,
    ),
    spec(CommandId::Acp, "acp", "Manage ACP agents", true, ArgMode::Optional),
    spec(CommandId::Model, "model", "Select model", true, ArgMode::Optional),
    spec(CommandId::Models, "models", "Browse models", build_profile::ALLOW_MODELS_COMMAND, ArgMode::Optional),
    spec(CommandId::Tree, "tree", "Session branches", true, ArgMode::Exact),
    spec(CommandId::Thinking, "thinking", "Thinking level", true, ArgMode::Optional),
    spec(CommandId::Fast, "fast", "Toggle fast mode", true, ArgMode::Optional),
    spec(CommandId::Goal, "goal", "Session objective", true, ArgMode::Optional),
    spec(
        CommandId::MultiSession,
        "multi-session",
        "Background sessions",
        build_profile::ALLOW_MULTI_SESSION_COMMAND,
        ArgMode::Optional,
    ),
    spec(CommandId::Agents, "agents", "Manage subagents", build_profile::ALLOW_NATIVE_SUBAGENTS, ArgMode::Optional),
    spec(CommandId::Swarm, "swarm", "Agent team board", build_profile::ALLOW_SWARM, ArgMode::Optional),
    spec(
        CommandId::ScopedModels,
        "scoped-models",
        "Scoped models",
        build_profile::ALLOW_SCOPED_MODELS_COMMAND,
        ArgMode::Exact,
    ),
    spec(CommandId::Export, "export", "Export session", build_profile::ALLOW_EXPORT_IMPORT_COMMANDS, ArgMode::Optional),
    spec(CommandId::Import, "import", "Import session", build_profile::ALLOW_EXPORT_IMPORT_COMMANDS, ArgMode::Optional),
    spec(CommandId::Share, "share", "Share session", build_profile::ALLOW_SHARE_COMMAND, ArgMode::Exact),
    spec(CommandId::Bug, "bug", "Report a bug", build_profile::ALLOW_BUG_COMMAND, ArgMode::Optional),
    spec(CommandId::Copy, "copy", "Copy last response", true, ArgMode::Exact),
    spec(CommandId::Name, "name", "Rename session", build_profile::ALLOW_SESSION_META_COMMANDS, ArgMode::Optional),
    spec(CommandId::Session, "session", "Session details", build_profile::ALLOW_SESSION_META_COMMANDS, ArgMode::Exact),
    spec(CommandId::Changelog, "changelog", "Release notes", build_profile::ALLOW_CHANGELOG_COMMAND, ArgMode::Exact),
    spec(CommandId::Hotkeys, "hotkeys", "Keyboard shortcuts", build_profile::ALLOW_HOTKEYS_COMMAND, ArgMode::Exact),
    spec(CommandId::Widgets, "widgets", "Toggle widgets", build_profile::ALLOW_WIDGETS_COMMAND, ArgMode::Optional),
    spec(CommandId::Diff, "diff", "Git changes", true, ArgMode::Optional),
    spec(CommandId::Review, "review", "Review git changes", true, ArgMode::Optional),
    spec(CommandId::Context, "context", "Context usage", true, ArgMode::Exact),
    spec(CommandId::Usage, "usage", "Subscription limits", true, ArgMode::Optional),
    spec(CommandId::Fork, "fork", "Fork session", true, ArgMode::Exact),
    spec(CommandId::Trust, "trust", "Project trust", build_profile::ALLOW_TRUST_COMMAND, ArgMode::Exact),
    spec(CommandId::Login, "login", "Sign in to a provider", true, ArgMode::Optional),
    spec(CommandId::Logout, "logout", "Sign out of a provider", true, ArgMode::Exact),
    spec(CommandId::New, "new", "New session", true, ArgMode::Exact),
    spec(CommandId::Compact, "compact", "Compact context", true, ArgMode::Optional),
    spec(CommandId::Init, "init", "Generate AGENTS.md", true, ArgMode::Optional),
    spec(CommandId::Resume, "resume", "Resume session", true, ArgMode::Exact),
    spec(CommandId::Undo, "undo", "Revert last edits", true, ArgMode::Exact),
    spec(CommandId::Retry, "retry", "Retry last prompt", true, ArgMode::Exact),
    spec(CommandId::Continue, "continue", "Continue interrupted task", true, ArgMode::Exact),
    spec(CommandId::Mcp, "mcp", "Manage MCP servers", true, ArgMode::Optional),
    spec(CommandId::Llama, "llama", "Local router models", true, ArgMode::Exact),
    spec(CommandId::Reload, "reload", "Reload workspace configuration", true, ArgMode::Exact),
    spec(CommandId::Quit, "quit", "Exit {app}", true, ArgMode::Exact),
];

/// Public compatibility slice of enabled built-in commands: `(name, description, argument_hint)`.
/// `{app}` stands for the CLI name.
pub const BUILTIN_SLASH_COMMANDS: &[(&str, &str, Option<&str>)] = &[
    ("settings", "Preferences", None),
    #[cfg(not(feature = "onx-native"))]
    ("extensions", "Manage extensions", None),
    ("acp", "Manage ACP agents", None),
    ("model", "Select model", None),
    #[cfg(not(feature = "onx-native"))]
    ("models", "Browse models", None),
    ("tree", "Session branches", None),
    ("thinking", "Thinking level", None),
    ("fast", "Toggle fast mode", None),
    ("goal", "Session objective", None),
    #[cfg(not(feature = "onx-native"))]
    ("multi-session", "Background sessions", None),
    #[cfg(feature = "onx-native")]
    ("agents", "Manage subagents", None),
    #[cfg(feature = "onx-native")]
    ("swarm", "Agent team board", None),
    #[cfg(not(feature = "onx-native"))]
    ("scoped-models", "Scoped models", None),
    #[cfg(not(feature = "onx-native"))]
    ("export", "Export session", None),
    #[cfg(not(feature = "onx-native"))]
    ("import", "Import session", None),
    #[cfg(not(feature = "onx-native"))]
    ("share", "Share session", None),
    #[cfg(not(feature = "onx-native"))]
    ("bug", "Report a bug", None),
    ("copy", "Copy last response", None),
    #[cfg(not(feature = "onx-native"))]
    ("name", "Rename session", None),
    #[cfg(not(feature = "onx-native"))]
    ("session", "Session details", None),
    #[cfg(not(feature = "onx-native"))]
    ("changelog", "Release notes", None),
    #[cfg(not(feature = "onx-native"))]
    ("hotkeys", "Keyboard shortcuts", None),
    #[cfg(not(feature = "onx-native"))]
    ("widgets", "Toggle widgets", None),
    ("diff", "Git changes", None),
    ("review", "Review git changes", None),
    ("context", "Context usage", None),
    ("usage", "Subscription limits", None),
    ("fork", "Fork session", None),
    #[cfg(not(feature = "onx-native"))]
    ("trust", "Project trust", None),
    ("login", "Sign in to a provider", None),
    ("logout", "Sign out of a provider", None),
    ("new", "New session", None),
    ("compact", "Compact context", None),
    ("init", "Generate AGENTS.md", None),
    ("resume", "Resume session", None),
    ("undo", "Revert last edits", None),
    ("retry", "Retry last prompt", None),
    ("continue", "Continue interrupted task", None),
    ("mcp", "Manage MCP servers", None),
    ("llama", "Local router models", None),
    ("reload", "Reload workspace configuration", None),
    ("quit", "Exit {app}", None),
];

/// Match `/<name>` (and optional whitespace-delimited arguments) against enabled built-in commands.
pub(super) fn match_command(text: &str) -> Option<(CommandId, Option<&str>)> {
    let rest = text.strip_prefix('/')?;
    let name_end = rest.find(char::is_whitespace).unwrap_or(rest.len());
    let name = &rest[..name_end];
    let tail = &rest[name_end..];
    let spec = COMMAND_SPECS.iter().find(|spec| spec.enabled && spec.name == name)?;
    match spec.arg_mode {
        ArgMode::Exact => tail.is_empty().then_some((spec.id, None)),
        ArgMode::Optional => {
            let arg = if tail.is_empty() { None } else { Some(tail.trim()).filter(|value| !value.is_empty()) };
            Some((spec.id, arg))
        }
    }
}

/// Whether `name` is an enabled built-in command in this build profile.
pub(super) fn is_enabled_builtin(name: &str) -> bool {
    COMMAND_SPECS.iter().any(|spec| spec.enabled && spec.name == name)
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    #[test]
    fn command_specs_are_unique_and_match_public_builtin_list() {
        let mut names = HashSet::new();
        for spec in COMMAND_SPECS {
            assert!(names.insert(spec.name), "duplicate command spec: {}", spec.name);
        }
        let enabled: Vec<(&str, &str, Option<&str>)> = COMMAND_SPECS
            .iter()
            .filter(|spec| spec.enabled)
            .map(|spec| (spec.name, spec.description, spec.hint))
            .collect();
        assert_eq!(enabled, BUILTIN_SLASH_COMMANDS);
    }

    #[test]
    fn match_command_respects_exact_and_optional_arg_modes() {
        assert_eq!(match_command("/settings"), Some((CommandId::Settings, None)));
        assert_eq!(match_command("/settings extra"), None);
        assert_eq!(match_command("/model"), Some((CommandId::Model, None)));
        assert_eq!(match_command("/model   sonnet "), Some((CommandId::Model, Some("sonnet"))));
        assert_eq!(match_command("/unknown"), None);
        assert_eq!(match_command("plain text"), None);
    }
}
