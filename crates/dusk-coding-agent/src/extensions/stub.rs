//! Zero-cost stubs for the JavaScript extension host when compiled without `extensions-js`.
//!
//! All types keep their public signatures so callers compile unchanged without `pi-js`, while
//! `load_extensions` returns empty and every runtime hook folds away at compile time.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, RwLock, RwLockReadGuard, Weak};
use std::time::Duration;

use async_trait::async_trait;
use pi_agent::SharedTool;
use pi_mcp::McpServerRegistry;
use pi_tui::{Component, ComponentRef};
use serde_json::Value;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use super::loader::LoadEntry;
use super::registry::{Registry, ShortcutInfo};
use crate::agent_session::{AgentSession, AgentSessionRuntime, AgentSessionServices, BashResult, RuntimeDiagnostic};
use crate::extension_ui::{ExtensionMode, ExtensionUi, NoOpExtensionUi};
use crate::markdown_transform::MarkdownTransformer;
use crate::resources::source_info::BUILTIN_PATH_PREFIX;

pub mod backend {
    pub use crate::settings::schema::ExtensionRuntime;

    pub const RUNTIME_ENV: &str = "PI_EXTENSION_RUNTIME";

    pub fn resolve_runtime(
        cli: Option<ExtensionRuntime>,
        env: Option<&str>,
        settings: ExtensionRuntime,
    ) -> (ExtensionRuntime, Option<String>) {
        if let Some(runtime) = cli {
            return (runtime, None);
        }
        let Some(value) = env.map(str::trim).filter(|value| !value.is_empty()) else {
            return (settings, None);
        };
        match ExtensionRuntime::parse(value) {
            Some(runtime) => (runtime, None),
            None => {
                let names = ExtensionRuntime::NAMES.join(", ");
                (settings, Some(format!("Ignoring {RUNTIME_ENV}=\"{value}\". Valid values: {names}")))
            }
        }
    }
}

pub mod inline {
    use super::*;

    #[async_trait]
    pub trait InlineExtension: Send + Sync {
        fn name(&self) -> &str;
        fn hidden(&self) -> bool {
            false
        }
        fn replaceable(&self) -> bool {
            false
        }
        fn builtin(&self) -> bool {
            false
        }
        fn events(&self) -> Vec<String> {
            Vec::new()
        }
        async fn on_event(&self, _event: Value, _session: Option<Arc<AgentSession>>) -> Option<Value> {
            None
        }
        fn tools(&self) -> Vec<SharedTool> {
            Vec::new()
        }
    }

    pub fn inline_path(extension: &dyn InlineExtension) -> String {
        if extension.builtin() {
            format!("{BUILTIN_PATH_PREFIX}{}", extension.name())
        } else {
            format!("<inline:{}>", extension.name())
        }
    }
}

pub mod component {
    use super::*;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum ComponentKind {
        Custom,
        Widget,
        Footer,
        Header,
        Editor,
    }

    #[derive(Clone, Debug)]
    pub struct ComponentFactory {
        id: u64,
        target: u64,
        kind: ComponentKind,
    }

    impl ComponentFactory {
        pub fn kind(&self) -> ComponentKind {
            self.kind
        }

        pub fn id(&self) -> u64 {
            self.id
        }

        pub fn target(&self) -> u64 {
            self.target
        }

        pub async fn invoke_callback(&self, _key: u64, _arg: Value) -> Result<Value, String> {
            Err("Extensions are disabled in this build".into())
        }

        pub fn create(&self) -> Result<JsComponent, String> {
            Err("Extensions are disabled in this build".into())
        }

        pub async fn create_async(&self) -> Result<JsComponent, String> {
            Err("Extensions are disabled in this build".into())
        }
    }

    pub struct CustomRequest {
        pub factory: ComponentFactory,
        pub overlay: bool,
        pub overlay_options: Option<Value>,
        pub done: oneshot::Receiver<Value>,
        pub handle_key: Option<u64>,
        pub blocked: Option<(pi_tui::program_status::BlockedKind, String)>,
    }

    #[derive(Default)]
    pub struct JsComponent;

    impl JsComponent {
        pub fn blocking_call_json(&self, _method: &str, _args: Vec<Value>) -> Option<Value> {
            None
        }

        pub fn blocking_get_json(&self, _property: &str) -> Option<Value> {
            None
        }

        pub fn dispose(&self) {}
    }

    impl Component for JsComponent {
        fn render(&mut self, _width: usize) -> Vec<String> {
            Vec::new()
        }

        fn container_children(&self) -> Option<Vec<ComponentRef>> {
            None
        }
    }
}

pub mod autocomplete {
    use pi_tui::AutocompleteItem;
    use pi_tui::autocomplete::{
        AutocompleteProvider, CompletionResult, SuggestionOptions, SuggestionsFuture, apply_default_completion,
    };

    use super::component::ComponentFactory;

    pub struct JsAutocompleteProvider;

    impl JsAutocompleteProvider {
        pub fn build(_factories: &[ComponentFactory]) -> Result<Self, String> {
            Err("Extensions are disabled in this build".into())
        }
    }

    impl AutocompleteProvider for JsAutocompleteProvider {
        fn get_suggestions(
            &self,
            _lines: &[String],
            _cursor_line: usize,
            _cursor_col: usize,
            _options: SuggestionOptions,
        ) -> SuggestionsFuture {
            Box::pin(async { None })
        }

        fn apply_completion(
            &self,
            lines: &[String],
            cursor_line: usize,
            cursor_col: usize,
            item: &AutocompleteItem,
            prefix: &str,
        ) -> CompletionResult {
            apply_default_completion(lines, cursor_line, cursor_col, item, prefix)
        }
    }
}

pub mod tui_hooks {
    use super::*;

    pub const MESSAGE_DISPLAY_LIMIT: Duration = Duration::from_secs(10);

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub enum TerminalInputVerdict {
        Pass,
        Consume,
        Replace(String),
    }

    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct ToolRendererInfo {
        pub call: bool,
        pub result: bool,
        pub self_shell: bool,
    }

    #[derive(Clone, Debug, Default)]
    pub struct ToolRenderRequest {
        pub tool_call_id: String,
        pub args: Value,
        pub cwd: String,
        pub execution_started: bool,
        pub args_complete: bool,
        pub is_partial: bool,
        pub expanded: bool,
        pub show_images: bool,
        pub is_error: bool,
        pub duration_ms: Option<u64>,
        pub output_pad: usize,
    }
}

pub mod runner {
    use std::sync::Mutex;

    use super::backend::ExtensionRuntime;
    use super::component::JsComponent;
    use super::inline::InlineExtension;
    use super::tui_hooks::{TerminalInputVerdict, ToolRenderRequest, ToolRendererInfo};
    use super::*;

    #[derive(Clone, Debug)]
    pub(crate) struct CallError {
        pub message: String,
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct ExtensionError {
        pub extension_path: String,
        pub event: String,
        pub error: String,
        pub stack: Option<String>,
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct ExtensionLoadError {
        pub path: String,
        pub error: String,
    }

    pub type ExtensionErrorFn = Arc<dyn Fn(&ExtensionError) + Send + Sync>;
    pub type ShutdownFn = Arc<dyn Fn() + Send + Sync>;

    #[derive(Clone)]
    pub struct ExtensionBindings {
        pub ui: Arc<dyn ExtensionUi>,
        pub mode: ExtensionMode,
        pub runtime: Option<Weak<AgentSessionRuntime>>,
        pub shutdown: Option<ShutdownFn>,
        pub abort: Option<ShutdownFn>,
        pub on_error: Option<ExtensionErrorFn>,
    }

    impl Default for ExtensionBindings {
        fn default() -> Self {
            Self {
                ui: Arc::new(NoOpExtensionUi),
                mode: ExtensionMode::Print,
                runtime: None,
                shutdown: None,
                abort: None,
                on_error: None,
            }
        }
    }

    pub struct ExtensionRunner {
        registry: RwLock<Registry>,
        mcp: McpServerRegistry,
        pub(crate) inline: Mutex<Vec<Arc<dyn InlineExtension>>>,
    }

    impl ExtensionRunner {
        pub fn registry(&self) -> RwLockReadGuard<'_, Registry> {
            self.registry.read().unwrap_or_else(|poisoned| poisoned.into_inner())
        }

        pub fn mcp_registry(&self) -> &McpServerRegistry {
            &self.mcp
        }

        pub fn extension_paths(&self) -> Vec<String> {
            Vec::new()
        }

        pub fn load_errors(&self) -> Vec<ExtensionLoadError> {
            Vec::new()
        }

        pub(crate) fn requested_runtime(&self) -> Option<ExtensionRuntime> {
            None
        }

        pub(crate) fn unregister_models(&self) {}

        pub fn has_handlers(&self, _event: &str) -> bool {
            false
        }

        pub fn bindings(&self) -> ExtensionBindings {
            ExtensionBindings::default()
        }

        pub(crate) fn set_bindings(&self, _bindings: ExtensionBindings) {}

        pub(crate) fn set_session(&self, _session: &Arc<AgentSession>) {}

        pub fn emit_error(&self, _error: ExtensionError) {}

        pub fn is_stale(&self) -> bool {
            false
        }

        pub async fn invalidate(&self, _message: Option<&str>) {}

        pub fn signal_id(&self, _token: &CancellationToken) -> u64 {
            0
        }

        pub fn release_signal_id(&self, _id: u64) {}

        pub fn shutdown(&self) {}

        pub fn restore_apis(&self) {}

        pub(crate) fn sync_tools(&self) {}

        pub(crate) fn remove_tools(&self) {}

        pub async fn emit(&self, _event: Value) -> Value {
            Value::Null
        }

        pub(crate) fn emit_notification(&self, _message: &str, _level: &str, _source: &str, _extension: Option<&str>) {}

        pub fn emit_detached(&self, _event: Value) {}

        pub(crate) fn report_unconnected_mcp(&self) {}

        pub(crate) async fn call_json(&self, _method: &str, _args: Vec<Value>) -> Result<Value, CallError> {
            Ok(Value::Null)
        }

        pub fn shortcuts(&self) -> (Vec<ShortcutInfo>, Vec<String>) {
            (Vec::new(), Vec::new())
        }

        pub fn dispatch_shortcut(&self, _data: &str) -> bool {
            false
        }

        pub async fn run_shortcut(&self, _extension_path: &str, _shortcut: &str) -> bool {
            false
        }

        pub fn listens_to_terminal_input(&self) -> bool {
            false
        }

        pub fn terminal_input(&self, _data: &str) -> TerminalInputVerdict {
            TerminalInputVerdict::Pass
        }

        pub async fn command_completions(&self, _name: &str, _prefix: &str) -> Option<Vec<Value>> {
            None
        }

        pub fn has_message_renderer(&self, _custom_type: &str) -> bool {
            false
        }

        pub fn render_message(
            &self,
            _custom_type: &str,
            _message: &Value,
            _expanded: bool,
            _output_pad: usize,
        ) -> Option<JsComponent> {
            None
        }

        pub fn has_entry_renderer(&self, _custom_type: &str) -> bool {
            false
        }

        pub fn render_entry(&self, _entry: &Value, _expanded: bool) -> Result<Option<JsComponent>, String> {
            Ok(None)
        }

        pub fn tool_renderer_info(&self, _tool_name: &str) -> Option<ToolRendererInfo> {
            None
        }

        pub fn render_tool_call(&self, _tool_name: &str, _request: &ToolRenderRequest) -> Option<JsComponent> {
            None
        }

        pub fn render_tool_result(
            &self,
            _tool_name: &str,
            _result: &Value,
            _request: &ToolRenderRequest,
        ) -> Option<JsComponent> {
            None
        }

        pub fn tool_result_expansion(&self, _tool_name: &str, _result: &Value) -> Option<usize> {
            None
        }

        pub fn render_tool_result_expanded(
            &self,
            _tool_name: &str,
            _result: &Value,
            _request: &ToolRenderRequest,
        ) -> Option<JsComponent> {
            None
        }

        pub fn release_tool_render(&self, _tool_call_id: &str) {}

        pub fn markdown_transformer(self: &Arc<Self>) -> Option<MarkdownTransformer> {
            None
        }

        pub fn listens_to_message_display(&self) -> bool {
            false
        }

        pub async fn message_display(
            &self,
            _message_id: Option<&str>,
            _text: &str,
            _limit: Duration,
        ) -> Option<String> {
            None
        }
    }
}

pub mod session {
    use super::backend::ExtensionRuntime;
    use super::inline::InlineExtension;
    use super::runner::ExtensionRunner;
    use super::*;

    #[derive(Clone, Default)]
    pub struct LoadOptions {
        pub flag_values: BTreeMap<String, Value>,
        pub inline: Vec<Arc<dyn InlineExtension>>,
        pub entries: Option<Vec<LoadEntry>>,
        pub runtime: Option<ExtensionRuntime>,
        pub mode: Option<ExtensionMode>,
    }

    #[derive(Default)]
    pub struct LoadedExtensions {
        pub runner: Option<Arc<ExtensionRunner>>,
        pub diagnostics: Vec<RuntimeDiagnostic>,
    }

    pub async fn load_extensions(_services: &AgentSessionServices, _options: &LoadOptions) -> LoadedExtensions {
        LoadedExtensions::default()
    }
}

pub(crate) mod shell {
    use super::runner::ExtensionRunner;
    use super::*;

    pub(crate) async fn run_user_bash(
        _runner: &Arc<ExtensionRunner>,
        _key: u64,
        _command: &str,
        _cwd: &Path,
        _cancel: CancellationToken,
        _on_chunk: &(dyn Fn(&str) + Send + Sync),
    ) -> BashResult {
        BashResult {
            output: String::new(),
            exit_code: None,
            cancelled: false,
            truncated: false,
            full_output_path: None,
        }
    }
}
