//! Built-in slash commands that need no selector (upstream `setupEditorSubmitHandler` dispatch and
//! the `handle*Command` methods).

#[cfg(feature = "onx-native")]
use std::cell::RefCell;
#[cfg(feature = "onx-native")]
use std::rc::Rc;

#[cfg(feature = "onx-native")]
use pi_tui::program_status::BlockedKind;
use pi_tui::{ComponentRef, Container, Markdown, Spacer, component};

#[cfg(feature = "onx-native")]
use super::agents::AgentsPanel;
use super::mode::InteractiveMode;
use super::selector::SelectorSpec;
#[cfg(feature = "onx-native")]
type AgentPanelClose = Rc<RefCell<Option<Rc<dyn Fn()>>>>;
use super::shutdown::joined;
use crate::agent_session::SessionImportFileNotFound;
use crate::interactive_components::DynamicBorder;
use crate::platform::changelog::{changelog_command_markdown, embedded_changelog_entries};
use crate::session::branching::MissingSessionCwd;
use crate::theme::{ThemeColor, theme};

/// The argument of `/<command> <argument>`, or `None` for another command.
fn argument<'a>(text: &'a str, command: &str) -> Option<Option<&'a str>> {
    let rest = text.strip_prefix('/')?.strip_prefix(command)?;
    if rest.is_empty() {
        return Some(None);
    }
    rest.starts_with(char::is_whitespace).then(|| Some(rest.trim()).filter(|arg| !arg.is_empty()))
}

/// The path of `/export <path>` or `/import <path>`: quoted, or up to the first whitespace.
pub(super) fn path_argument(text: &str, command: &str) -> Option<String> {
    let rest = text.strip_prefix(command)?;
    let rest = rest.strip_prefix(' ')?.trim_start();
    let first = rest.chars().next()?;
    if first == '"' || first == '\'' {
        let closing = rest[1..].find(first)?;
        return Some(rest[1..1 + closing].to_string());
    }
    Some(rest.split(char::is_whitespace).next().unwrap_or(rest).to_string())
}

impl InteractiveMode {
    /// Catch command-shaped input after built-ins and before forwarding it to a model.
    pub(super) fn reject_unknown_slash_command(&self, text: &str) -> bool {
        let Some(rest) = text.strip_prefix('/') else { return false };
        let name = rest.split_whitespace().next().unwrap_or_default();
        if !name.bytes().all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, b'-' | b'_' | b':')) {
            return false;
        }
        let message = {
            let state = self.state.borrow();
            if state.slash_commands.iter().any(|command| command == name) || self.session().is_extension_command(text) {
                return false;
            }
            if name.is_empty() {
                "Type / followed by a command, or press Tab to browse commands.".to_string()
            } else {
                crate::slash_command::unknown_command(name, state.slash_commands.iter().map(String::as_str))
            }
        };
        self.editor.set_text(text);
        self.show_warning(&message);
        true
    }

    /// Run a built-in command. Returns false for text that is not one.
    pub(super) fn run_slash_command(&self, text: &str) -> bool {
        if !text.starts_with('/') {
            return false;
        }
        let clear = || self.editor.set_text("");
        #[cfg(not(feature = "onx-native"))]
        if let Some(hint) = argument(text, "bug") {
            clear();
            self.handle_bug_command(hint.map(str::to_string));
            return true;
        }
        #[cfg(feature = "onx-native")]
        if let Some(args) = argument(text, "agents") {
            clear();
            self.handle_agents_command(args);
            return true;
        }
        #[cfg(feature = "onx-native")]
        if let Some(args) = argument(text, "swarm") {
            clear();
            self.handle_swarm_command(args);
            return true;
        }
        if text == "/settings" {
            clear();
            self.show_settings_selector();
        } else if crate::build_profile::ALLOW_EXTENSIONS_BROWSER && text == "/extensions" {
            clear();
            self.handle_extensions_command();
        } else if crate::build_profile::ALLOW_SCOPED_MODELS_COMMAND && text == "/scoped-models" {
            clear();
            self.show_models_selector();
        } else if let Some(args) = argument(text, "acp") {
            clear();
            self.handle_acp_command(args.map(str::to_string));
        } else if crate::build_profile::ALLOW_MODELS_COMMAND
            && let Some(search) = argument(text, "models")
        {
            clear();
            self.show_model_selector(search.map(str::to_string), false);
        } else if let Some(search) = argument(text, "model") {
            clear();
            self.handle_model_command(search.map(str::to_string));
        } else if let Some(search) = argument(text, "thinking") {
            clear();
            self.handle_thinking_command(search.map(str::to_string));
        } else if let Some(choice) = argument(text, "fast") {
            clear();
            self.handle_fast_command(choice);
        } else if let Some(args) = argument(text, "goal") {
            clear();
            self.handle_goal_command(args);
        } else if crate::build_profile::ALLOW_MULTI_SESSION_COMMAND
            && let Some(args) = argument(text, "multi-session")
        {
            clear();
            self.handle_multi_session_command(args);
        } else if crate::build_profile::ALLOW_EXPORT_IMPORT_COMMANDS && argument(text, "export").is_some() {
            self.handle_export_command(text);
            clear();
        } else if crate::build_profile::ALLOW_EXPORT_IMPORT_COMMANDS && argument(text, "import").is_some() {
            self.handle_import_command(text);
            clear();
        } else if crate::build_profile::ALLOW_SHARE_COMMAND && text == "/share" {
            clear();
            self.handle_share_command();
        } else if text == "/copy" {
            clear();
            self.handle_copy_command(false, false);
        } else if crate::build_profile::ALLOW_SESSION_META_COMMANDS && argument(text, "name").is_some() {
            self.handle_name_command(text);
            clear();
        } else if crate::build_profile::ALLOW_SESSION_META_COMMANDS && text == "/session" {
            self.handle_session_command();
            clear();
        } else if crate::build_profile::ALLOW_CHANGELOG_COMMAND && text == "/changelog" {
            self.handle_changelog_command();
            clear();
        } else if crate::build_profile::ALLOW_WIDGETS_COMMAND
            && let Some(argument) = argument(text, "widgets")
        {
            clear();
            self.handle_widgets_command(argument);
        } else if crate::build_profile::ALLOW_HOTKEYS_COMMAND && text == "/hotkeys" {
            self.add_bordered_markdown("Keyboard Shortcuts", &super::hotkeys::hotkeys_markdown());
            clear();
        } else if let Some(args) = argument(text, "diff") {
            self.handle_diff_command(args);
            clear();
        } else if text == "/context" {
            self.handle_context_command();
            clear();
        } else if let Some(provider) = argument(text, "usage") {
            clear();
            self.handle_usage_command(provider.map(str::to_string));
        } else if let Some(hint) = self.moved_feature_hint(text) {
            clear();
            self.show_warning(&hint);
        } else if text == "/fork" {
            clear();
            self.show_user_message_selector();
        } else if text == "/tree" {
            clear();
            self.show_tree_selector(None);
        } else if crate::build_profile::ALLOW_TRUST_COMMAND && text == "/trust" {
            clear();
            self.show_trust_selector();
        } else if let Some(provider) = argument(text, "login") {
            clear();
            self.handle_login_command(provider.map(str::to_string));
        } else if text == "/logout" {
            clear();
            self.show_logout_selector();
        } else if text == "/new" {
            clear();
            self.handle_new_session();
        } else if let Some(instructions) = argument(text, "compact") {
            clear();
            self.handle_compact_command(instructions.map(str::to_string));
        } else if let Some(instructions) = argument(text, "init") {
            clear();
            self.handle_init_command(instructions);
        } else if let Some(instructions) = argument(text, "review") {
            clear();
            self.handle_review_command(instructions);
        } else if text == "/reload" {
            clear();
            self.handle_reload_command();
        } else if text == "/resume" {
            clear();
            self.show_session_selector();
        } else if text == "/undo" {
            clear();
            self.handle_undo_command();
        } else if text == "/continue" {
            clear();
            self.continue_after_quota();
        } else if text == "/retry" {
            clear();
            self.handle_retry_command();
        } else if let Some(args) = argument(text, "mcp")
            && self.session().builtin_extension_enabled("mcp")
        {
            clear();
            self.handle_mcp_command(args.map(str::to_string));
        } else if text == "/llama" && self.session().builtin_extension_enabled(crate::llama::LLAMA_PROVIDER_ID) {
            clear();
            self.handle_llama_command();
        } else if text == "/quit" {
            clear();
            self.request_shutdown();
        } else {
            return false;
        }
        self.request_render();
        true
    }

    fn handle_multi_session_command(&self, args: Option<&str>) {
        if let Some(prefix) =
            args.and_then(|args| args.strip_prefix("stop ").map(str::trim).filter(|id| !id.is_empty()))
        {
            let runtime = self.runtime.clone();
            let prefix = prefix.to_string();
            self.spawn(move |mode| async move {
                match runtime.stop_background(&prefix).await {
                    Ok(()) => mode.show_status("Background session stopped"),
                    Err(error) => mode.show_error(&format!("{error:#}")),
                }
                mode.prune_prompt_workers();
                mode.request_render();
            });
            return;
        }
        if args.is_some() {
            self.show_error("Usage: /multi-session or /multi-session stop <session-id>");
            return;
        }
        let sessions = self.runtime.session_summaries();
        if sessions.len() == 1 {
            self.show_status("multi-session: only the active session is open");
            return;
        }
        for session in sessions {
            let state = if session.active {
                "active"
            } else if session.needs_input {
                "needs input"
            } else if session.busy {
                "running"
            } else {
                "idle"
            };
            let label = format!("{} · {} · {} · {}", session.name, session.id, state, session.activity);
            self.add_text(move || theme().fg(ThemeColor::Muted, &label), 1, 0);
        }
        self.request_render();
    }

    #[cfg(feature = "onx-native")]
    pub(super) fn update_subagent_status(&self) {
        let running = self.session().has_running_subagent();
        let mut widget = self.ui.subagents.borrow_mut();
        if running == !widget.children.is_empty() {
            return;
        }
        widget.clear();
        if running {
            widget.add_child(component(super::components::ThemedText::new(
                || super::components::footer::effort_text(&theme(), "/agents"),
                1,
                0,
            )));
        }
        drop(widget);
        self.request_render();
    }

    #[cfg(feature = "onx-native")]
    fn handle_agents_command(&self, args: Option<&str>) {
        let session = self.session();
        let Some(args) = args else {
            let close_slot: AgentPanelClose = Rc::new(RefCell::new(None));
            let done_slot = close_slot.clone();
            let done: Rc<dyn Fn()> = Rc::new(move || {
                if let Some(close) = done_slot.borrow().as_ref() {
                    close();
                }
            });
            let panel = AgentsPanel::new(self.weak.clone(), session, &self.tui(), done);
            let view: pi_tui::ComponentRef = panel.clone();
            let close = self.mount_view_blocked(view, Some((BlockedKind::Question, "Agents".to_string())));
            *close_slot.borrow_mut() = Some(close);
            return;
        };
        let mut arguments = args.splitn(3, char::is_whitespace).map(str::trim);
        let action = arguments.next().unwrap_or_default();
        let id = arguments.next().unwrap_or_default();
        let message = arguments.next().unwrap_or_default();
        if action == "workflow" && !id.is_empty() {
            let name = id.to_owned();
            let resume = (!message.is_empty()).then(|| message.to_owned());
            self.spawn(move |mode| async move {
                let task = tokio::spawn(async move { session.run_subagent_workflow(&name, resume.as_deref()).await });
                match joined(task.await) {
                    Ok(result) => mode.show_status(&format!(
                        "Workflow {} finished ({} failed). Run ID {}. Journal {}",
                        result["name"].as_str().unwrap_or_default(),
                        result["failed"],
                        result["runId"].as_str().unwrap_or_default(),
                        result["journal"].as_str().unwrap_or_default()
                    )),
                    Err(error) => mode.show_error(&error.to_string()),
                }
            });
            return;
        }
        let action = match (action, id, message) {
            ("allow-workflow", name, "") if !name.is_empty() => {
                session.grant_subagent_workflow(name).map(|()| "Workflow authorized for one run")
            }
            ("stop", id, "") if !id.is_empty() => session.stop_subagent(id).map(|()| "Stop requested"),
            ("background", id, "") if !id.is_empty() => {
                session.background_subagent(id).map(|()| "Subagent moved to background")
            }
            ("steer", id, message) if !id.is_empty() && !message.is_empty() => {
                session.steer_subagent(id, message.into()).map(|()| "Message queued for subagent")
            }
            _ => {
                self.show_error("Unknown subagent command. Open /agents to see active subagents.");
                return;
            }
        };
        match action {
            Ok(status) => self.show_status(status),
            Err(error) => self.show_error(&error.to_string()),
        }
    }

    fn handle_export_command(&self, text: &str) {
        let path = path_argument(text, "/export");
        let session = self.session();
        let result = match path.as_deref() {
            Some(path) if path.ends_with(".jsonl") => session.export_to_jsonl(Some(std::path::Path::new(path))),
            Some(path) if crate::export::is_markdown_path(path) => session.export_to_markdown(path),
            path => session.export_to_html(path),
        };
        match result {
            Ok(file) => self.show_status(&format!("Session exported to: {}", file.display())),
            Err(error) => self.show_error(&format!("Failed to export session: {error}")),
        }
    }

    fn handle_import_command(&self, text: &str) {
        let Some(path) = path_argument(text, "/import") else {
            self.show_error("Usage: /import <path.jsonl>");
            return;
        };
        let message = format!("Replace current session with {path}?");
        self.show_confirm("Import session", &message, move |mode, confirmed| {
            if !confirmed {
                mode.show_status("Import cancelled");
                return;
            }
            mode.clear_status_indicator(None);
            let path = path.clone();
            mode.spawn(move |mode| async move { mode.import_session(path).await });
        });
    }

    async fn import_session(&self, path: String) {
        let input = std::path::PathBuf::from(&path);
        let mut cwd_override: Option<std::path::PathBuf> = None;
        loop {
            let (runtime, input, cwd) = (self.runtime.clone(), input.clone(), cwd_override.clone());
            let import = async move { runtime.import_from_jsonl(&input, cwd.as_deref()).await };
            let error = match joined(tokio::spawn(import).await) {
                Ok(result) if result.cancelled => return self.show_status("Import cancelled"),
                Ok(_) => return self.show_status(&format!("Session imported from: {path}")),
                Err(error) => error,
            };
            if let Some(missing) = error.downcast_ref::<MissingSessionCwd>().filter(|_| cwd_override.is_none()) {
                if !self.ask_confirm("Session cwd not found", &missing.prompt()).await {
                    return self.show_status("Import cancelled");
                }
                cwd_override = Some(missing.fallback_cwd.clone());
                continue;
            }
            if error.is::<SessionImportFileNotFound>() {
                return self.show_error(&format!("Failed to import session: {error}"));
            }
            return self.handle_fatal_runtime_error("Failed to import session", &error);
        }
    }

    /// `/copy` and the copy key: the selection in fullscreen when not copied on select, else
    /// the last assistant message.
    pub(super) fn handle_copy_command(&self, flash: bool, prefer_selection: bool) {
        let tui = self.tui();
        if prefer_selection && tui.is_viewport() && !tui.get_copy_on_select() && tui.has_active_selection() {
            drop(tui.copy_active_selection_to_clipboard());
            return;
        }
        let Some(text) = self.session().last_assistant_text() else {
            self.show_error("No agent messages to copy yet.");
            return;
        };
        match crate::clipboard::copy_to_clipboard(&text) {
            Ok(()) if flash && tui.is_viewport() => tui.flash("Copied!", None),
            Ok(()) => self.show_status("Copied last agent message to clipboard"),
            Err(error) => self.show_error(&error.to_string()),
        }
    }

    fn handle_name_command(&self, text: &str) {
        let name = text.strip_prefix("/name").unwrap_or("").trim();
        let session = self.session();
        if name.is_empty() {
            match session.session_name() {
                Some(current) => {
                    self.add_spacer();
                    let line = format!("Session name: {current}");
                    self.add_text(move || theme().fg(ThemeColor::Dim, &line), 1, 0);
                }
                None => self.show_warning("Usage: /name <name>"),
            }
            return;
        }
        if let Err(error) = session.set_session_name(name) {
            self.show_error(&error.to_string());
            return;
        }
        let stored = session.session_name();
        if stored.as_deref() != Some(name) {
            let normalized = serde_json::Value::from(stored.clone().unwrap_or_default());
            let original = serde_json::Value::from(name);
            self.show_warning(&format!("Session name was normalized from {original} to {normalized}"));
        }
        let line = format!("Session name set: {}", stored.unwrap_or_else(|| name.to_string()));
        self.add_spacer();
        self.add_text(move || theme().fg(ThemeColor::Dim, &line), 1, 0);
    }

    pub(super) fn add_bordered_markdown(&self, title: &'static str, markdown: &str) {
        self.add_spacer();
        self.add_to_chat(component(DynamicBorder::new()));
        self.add_text(move || theme().bold(&theme().fg(ThemeColor::Accent, title)), 1, 0);
        self.add_spacer();
        let options = self.render_options();
        let markdown = Markdown::new(markdown, 1, 1, options.markdown_theme, None, Default::default());
        self.add_to_chat(component(markdown));
        self.add_to_chat(component(DynamicBorder::new()));
        self.request_render();
    }

    fn handle_changelog_command(&self) {
        let entries = embedded_changelog_entries();
        let markdown = if entries.is_empty() {
            "No changelog entries found.".to_string()
        } else {
            changelog_command_markdown(&entries)
        };
        self.add_bordered_markdown("What's New", &markdown);
    }

    /// `/new` and its key: replace the session with an empty one.
    pub(super) fn handle_new_session(&self) {
        // Keep the last active model (even after switching via /resume or fallback) for /new and next launch.
        self.persist_current_model();
        // Feedback first: creating the session re-reads resources and closes the old MCP servers, and
        // silence during that window reads as a freeze.
        self.show_status("Starting a new session…");
        let runtime = self.runtime.clone();
        self.spawn(move |mode| async move {
            match joined(tokio::spawn(async move { runtime.new_session(None, None).await }).await) {
                Ok(result) if result.cancelled => {}
                Ok(_) => {
                    mode.add_spacer();
                    mode.add_text(|| theme().fg(ThemeColor::Accent, "✓ New session started"), 1, 1);
                    mode.request_render();
                }
                Err(error) => mode.handle_fatal_runtime_error("Failed to create session", &error),
            }
        });
    }

    fn handle_compact_command(&self, instructions: Option<String>) {
        self.clear_status_indicator(None);
        let session = self.session();
        tokio::spawn(async move {
            let _ = session.compact(instructions.as_deref()).await;
        });
    }

    /// Put `component` in place of the editor until the editor is restored.
    pub(super) fn show_in_editor_slot(&self, component: ComponentRef, focus: ComponentRef) {
        self.selector.show(Box::new(move |_done| SelectorSpec::new(component).with_focus(focus)));
        self.request_render();
    }

    /// `/reload`: settings, keybindings, skills, prompts, themes, and context files.
    pub(super) fn handle_reload_command(&self) {
        let session = self.session();
        if session.is_streaming() {
            return self.show_warning("Wait for the current response to finish before reloading.");
        }
        if session.is_compacting() {
            return self.show_warning("Wait for compaction to finish before reloading.");
        }
        self.reset_extension_ui();
        let mut reload_box = Container::new();
        let border = || component(DynamicBorder::with_color(|text: &str| theme().fg(ThemeColor::Border, text)));
        let message = "Reloading keybindings, extensions, skills, prompts, themes, and context files...";
        reload_box.add_child(border());
        reload_box.add_child(component(Spacer::new(1)));
        let text = super::components::ThemedText::new(move || theme().fg(ThemeColor::Muted, message), 1, 0);
        reload_box.add_child(component(text));
        reload_box.add_child(component(Spacer::new(1)));
        reload_box.add_child(border());
        let reload_box: ComponentRef = component(reload_box);
        self.show_in_editor_slot(reload_box.clone(), reload_box);
        self.request_full_render();
        self.spawn(|mode| async move {
            tokio::task::yield_now().await;
            let session = mode.session();
            let error = match tokio::spawn(async move { session.reload_extensions().await }).await {
                Ok(Ok(())) => None,
                Ok(Err(error)) => Some(format!("{error:#}")),
                Err(error) => Some(error.to_string()),
            };
            if let Some(error) = error {
                mode.selector.restore_editor();
                return mode.show_error(&format!("Reload failed: {error}"));
            }
            {
                let settings = mode.settings();
                let mut state = mode.state.borrow_mut();
                state.hide_thinking_block = settings.hide_thinking_block();
                state.output_pad = usize::from(settings.output_pad());
            }
            mode.rebuild_chat_from_messages();
            crate::keybindings::reload_installed_keybindings(&mode.agent_dir);
            let expanded = mode.state.borrow().tool_output_expanded;
            let header = mode.state.borrow().header.clone();
            if let Some(header) = header {
                header.borrow_mut().set_expanded(expanded);
            }
            mode.register_resource_themes();
            if cfg!(feature = "onx-native") {
                mode.footer.borrow_mut().set_speed_enabled(false, &mode.bridge);
            }
            mode.apply_runtime_settings();
            if let Some(controller) = mode.theme_controller() {
                controller.apply_from_settings();
            }
            mode.after_extensions_bound();
            mode.show_loaded_resources(false, true);
            if let Some(error) = mode.session().model_runtime().load_error() {
                mode.show_error(&format!("models.json error: {error}"));
            }
            let cwd = mode.runtime.cwd();
            let trusted = mode.settings().is_project_trusted();
            let home = crate::config::home_dir();
            let saved = {
                let auto_cwd = &mut mode.options.borrow_mut().auto_trust_on_reload_cwd;
                crate::startup::save_implicit_project_trust_after_reload(
                    auto_cwd,
                    &cwd,
                    trusted,
                    &mode.agent_dir,
                    &home,
                )
            };
            match saved {
                Ok(saved) if !cfg!(feature = "onx-native") => mode.show_status(crate::startup::reload_status(saved)),
                Ok(_) => {}
                Err(warning) => {
                    mode.show_warning(&warning);
                    if !cfg!(feature = "onx-native") {
                        mode.show_status(crate::startup::reload_status(false));
                    }
                }
            }
            mode.selector.restore_editor();
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_command_arguments() {
        assert_eq!(argument("/model", "model"), Some(None));
        assert_eq!(argument("/model  sonnet ", "model"), Some(Some("sonnet")));
        assert_eq!(argument("/models", "model"), None);
        assert_eq!(argument("model", "model"), None);
    }

    #[test]
    fn parses_path_arguments() {
        assert_eq!(path_argument("/export", "/export"), None);
        assert_eq!(path_argument("/export out.html extra", "/export"), Some("out.html".into()));
        assert_eq!(path_argument("/export \"my file.html\"", "/export"), Some("my file.html".into()));
        assert_eq!(path_argument("/export 'unterminated", "/export"), None);
    }
}
