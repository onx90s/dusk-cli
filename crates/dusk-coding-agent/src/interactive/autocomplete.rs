//! Slash command and `@` mention completion for the editor. The ONX profile lists skills and
//! `@agent` only; other profiles retain `@` file search.

use std::rc::{Rc, Weak};

use pi_tui::autocomplete::CommandEntry;
use pi_tui::fuzzy::fuzzy_filter;
use pi_tui::{AutocompleteItem, CombinedAutocompleteProvider, SlashCommand};

use super::mode::InteractiveMode;
use crate::interactive_components::model_selector::model_search_text;
use crate::resources::source_info::{SourceInfo, SourceScope};

#[cfg(feature = "onx-native")]
const PRIMARY_COMMANDS: &[&str] =
    &["model", "thinking", "goal", "agents", "login", "usage", "resume", "new", "settings", "context", "diff", "undo"];

/// Built-in commands: name, description, and argument hint. `{app}` stands for the CLI name.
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

/// `[u]`, `[p:npm:pkg]`, or `[t:git:host/path@ref]` before a description; nothing for built-ins.
fn source_tag(source: &SourceInfo) -> Option<String> {
    if source.source == "builtin" {
        return None;
    }
    let scope = match source.scope {
        SourceScope::User => "u",
        SourceScope::Project => "p",
        SourceScope::Temporary => "t",
    };
    let origin = source.source.trim();
    if matches!(origin, "auto" | "local" | "cli") {
        return Some(scope.to_string());
    }
    if origin.starts_with("npm:") {
        return Some(format!("{scope}:{origin}"));
    }
    if let Some(git) = crate::packages::git_url::parse_git_url(origin) {
        let git_ref = git.git_ref.map(|value| format!("@{value}")).unwrap_or_default();
        return Some(format!("{scope}:git:{}/{}{git_ref}", git.host, git.path));
    }
    Some(scope.to_string())
}

pub(super) fn prefixed_description(description: &str, source: &SourceInfo) -> Option<String> {
    match (source_tag(source), description.is_empty()) {
        (None, true) => None,
        (None, false) => Some(description.to_string()),
        (Some(tag), true) => Some(format!("[{tag}]")),
        (Some(tag), false) => Some(format!("[{tag}] {description}")),
    }
}

fn model_completions(weak: &Weak<InteractiveMode>, prefix: &str) -> Option<Vec<AutocompleteItem>> {
    let session = weak.upgrade()?.session();
    let scoped = session.scoped_models();
    let models = if scoped.is_empty() {
        session.model_runtime().available_models()
    } else {
        scoped.into_iter().map(|scoped| scoped.model).collect()
    };
    if models.is_empty() {
        return None;
    }
    let searchable: Vec<(String, pi_ai::Model)> = models.into_iter().map(|m| (model_search_text(&m), m)).collect();
    let filtered = fuzzy_filter(searchable, prefix, |(text, _)| text.as_str());
    (!filtered.is_empty()).then(|| {
        filtered
            .into_iter()
            .map(|(_, model)| {
                AutocompleteItem::new(format!("{}/{}", model.provider, model.id), model.id.clone())
                    .with_description(model.provider.clone())
            })
            .collect()
    })
}

#[cfg(feature = "onx-native")]
fn agent_mention() -> AutocompleteItem {
    AutocompleteItem::new("@agent", "agent").with_description("Run a subagent, repeat @agent for more")
}

fn fast_completions(prefix: &str) -> Option<Vec<AutocompleteItem>> {
    let filtered = fuzzy_filter(vec!["on", "off"], prefix, |value: &&str| value);
    (!filtered.is_empty()).then(|| filtered.into_iter().map(|value| AutocompleteItem::new(value, value)).collect())
}

fn thinking_completions(weak: &Weak<InteractiveMode>, prefix: &str) -> Option<Vec<AutocompleteItem>> {
    let levels: Vec<String> = weak
        .upgrade()?
        .session()
        .available_thinking_levels()
        .into_iter()
        .map(|level| level.as_str().to_string())
        .collect();
    let filtered = fuzzy_filter(levels, prefix, |level: &String| level.as_str());
    (!filtered.is_empty())
        .then(|| filtered.into_iter().map(|level| AutocompleteItem::new(level.clone(), level)).collect())
}

impl InteractiveMode {
    /// Commands, templates, skills, and the native `@agent` mention for the editor.
    pub(super) fn setup_autocomplete_provider(&self) {
        let mut commands: Vec<CommandEntry> = Vec::new();
        // `/mcp` and `/llama` belong to built-in extensions; an extension may replace them.
        let enabled = |name: &str| match name {
            "mcp" => self.session().builtin_extension_enabled("mcp"),
            "llama" => self.session().builtin_extension_enabled(crate::llama::LLAMA_PROVIDER_ID),
            _ => true,
        };
        for (name, description, hint) in BUILTIN_SLASH_COMMANDS.iter().filter(|(name, _, _)| enabled(name)) {
            let description = description.replace("{app}", crate::resources::brand::APP_NAME);
            let mut command = SlashCommand::new(*name, Some(description.as_str()));
            if let Some(hint) = hint {
                command = command.with_argument_hint(*hint);
            }
            let weak = self.weak.clone();
            command = match *name {
                "model" => command.with_argument_completions(move |prefix| model_completions(&weak, prefix)),
                "thinking" => command.with_argument_completions(move |prefix| thinking_completions(&weak, prefix)),
                "fast" => command.with_argument_completions(fast_completions),
                "login" => command.with_argument_completions(move |prefix| {
                    weak.upgrade().and_then(|mode| mode.login_completions(prefix))
                }),
                "mcp" => command.with_argument_completions(move |prefix| {
                    weak.upgrade().and_then(|mode| mode.mcp_completions(prefix))
                }),
                _ => command,
            };
            commands.push(command.into());
        }
        let session = self.session();
        let services = session.services().clone();
        let resources = services.resources().resources().clone();
        for template in &resources.prompts {
            let mut command = SlashCommand::new(&template.name, None);
            #[cfg(feature = "onx-native")]
            {
                let trimmed = template.description.trim();
                command.description = (!trimmed.is_empty()).then(|| trimmed.to_string());
            }
            #[cfg(not(feature = "onx-native"))]
            {
                command.description = prefixed_description(&template.description, &template.source_info);
                if let Some(hint) = &template.argument_hint {
                    command = command.with_argument_hint(hint.clone());
                }
            }
            commands.push(command.into());
        }
        commands.extend(self.extension_slash_commands());
        let mut skills = std::collections::HashMap::new();
        let mut mentions: Vec<AutocompleteItem> = Vec::new();
        #[cfg(feature = "onx-native")]
        if session.builtin_extension_enabled("subagents") {
            mentions.push(agent_mention());
        }
        if session.settings().enable_skill_commands() {
            for skill in &resources.skills {
                let name = format!("skill:{}", skill.name);
                skills.insert(name.clone(), skill.file_path.clone());
                #[cfg(feature = "onx-native")]
                let description = {
                    let trimmed = skill.description.trim();
                    (!trimmed.is_empty()).then(|| trimmed.to_string())
                };
                #[cfg(not(feature = "onx-native"))]
                let description = prefixed_description(&skill.description, &skill.source_info);
                let mut command = SlashCommand::new(name.clone(), None);
                command.description = description.clone();
                commands.push(command.into());
                // `@` completion inserts the explicit form, which expansion always reads as a skill.
                let mut mention =
                    AutocompleteItem::new(format!("@{name}"), name).with_description(skill.description.clone());
                if let Some(description) = description {
                    mention.description = Some(description);
                }
                mentions.push(mention);
            }
        }
        self.state.borrow_mut().skill_commands = skills;
        let agent_commands = self.acp_slash_commands(&commands);
        commands.extend(agent_commands);
        self.state.borrow_mut().slash_commands = commands.iter().map(|entry| entry.name().to_string()).collect();
        let cwd = session.cwd().display().to_string();
        let provider = CombinedAutocompleteProvider::new(commands, cwd, None).with_mentions(mentions);
        #[cfg(feature = "onx-native")]
        let provider = provider.without_at_files().with_primary_commands(PRIMARY_COMMANDS);
        let provider = self.wrap_extension_autocomplete(Rc::new(provider));
        self.editor.set_autocomplete_provider(provider);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resources::source_info::SourceOrigin;

    fn source(origin: &str, scope: SourceScope) -> SourceInfo {
        SourceInfo { path: String::new(), source: origin.into(), scope, origin: SourceOrigin::TopLevel, base_dir: None }
    }

    #[cfg(feature = "onx-native")]
    #[test]
    fn agent_is_a_first_class_mention() {
        let item = agent_mention();
        assert_eq!(item.value, "@agent");
        assert_eq!(item.label, "agent");
        assert!(item.description.as_deref().is_some_and(|text| text.contains("repeat @agent")));
    }

    #[test]
    fn tags_descriptions_with_their_source() {
        assert_eq!(prefixed_description("Review", &source("builtin", SourceScope::User)).as_deref(), Some("Review"));
        assert_eq!(prefixed_description("Review", &source("local", SourceScope::User)).as_deref(), Some("[u] Review"));
        assert_eq!(
            prefixed_description("", &source("npm:pi-tools", SourceScope::Project)).as_deref(),
            Some("[p:npm:pi-tools]")
        );
        assert_eq!(
            prefixed_description("x", &source("git:github.com/a/b@v1", SourceScope::Temporary)).as_deref(),
            Some("[t:git:github.com/a/b@v1] x")
        );
    }
}
