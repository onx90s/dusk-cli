//! Extensions (upstream `core/extensions/*`): TypeScript and JavaScript extensions run unchanged
//! on the embedded pi-js runtime, one runtime per session. JavaScript host modules port the
//! upstream API and event runner; host operations in Rust reach the session, models, and UI.

#[cfg(feature = "extensions-js")]
pub mod autocomplete;
#[cfg(feature = "extensions-js")]
pub mod backend;
#[cfg(feature = "extensions-js")]
pub mod component;
#[cfg_attr(not(feature = "extensions-js"), allow(dead_code))]
pub(crate) mod convert;
#[cfg(feature = "extensions-js")]
pub mod inline;
#[cfg_attr(not(feature = "extensions-js"), allow(dead_code))]
pub mod loader;
#[cfg(feature = "extensions-js")]
mod modules;
#[cfg(feature = "extensions-js")]
mod ops;
#[cfg(feature = "extensions-js")]
mod ops_ai;
#[cfg(feature = "extensions-js")]
mod ops_async;
#[cfg(feature = "extensions-js")]
mod ops_host;
#[cfg(feature = "extensions-js")]
mod ops_sdk;
#[cfg(feature = "extensions-js")]
mod ops_sdk_create;
#[cfg(feature = "extensions-js")]
mod ops_sdk_model_runtime;
#[cfg(feature = "extensions-js")]
mod ops_sdk_resources;
#[cfg(feature = "extensions-js")]
mod ops_sdk_settings;
#[cfg(feature = "extensions-js")]
mod ops_sdk_storage;
#[cfg(feature = "extensions-js")]
mod ops_session;
#[cfg(feature = "extensions-js")]
mod ops_ui;
#[cfg(feature = "extensions-js")]
mod provider;
#[cfg(feature = "extensions-js")]
mod provider_hooks;
pub mod registry;
#[cfg(feature = "extensions-js")]
mod replace;
pub mod rpc;
#[cfg(feature = "extensions-js")]
pub mod runner;
#[cfg(all(test, feature = "extensions-js"))]
mod sdk_settings_tests;
#[cfg(feature = "extensions-js")]
mod session;
#[cfg(all(test, feature = "extensions-js"))]
mod session_entries_tests;
#[cfg(feature = "extensions-js")]
pub(crate) mod shell;
#[cfg(not(feature = "extensions-js"))]
mod stub;
#[cfg(feature = "extensions-js")]
pub mod tool;
#[cfg(feature = "extensions-js")]
mod tui_hooks;
#[cfg(feature = "extensions-js")]
pub mod vendor;

#[cfg(not(feature = "extensions-js"))]
pub(crate) use stub::shell;
#[cfg(not(feature = "extensions-js"))]
pub use stub::{autocomplete, backend, component, inline, runner, session, tui_hooks};

pub use component::{ComponentFactory, ComponentKind, CustomRequest, JsComponent};
pub use inline::{InlineExtension, inline_path};
pub use loader::{LoadEntry, discover_extensions_in_dir, load_entries, resolve_extension_entries};
pub use registry::{
    BuiltinReplacement, CommandInfo, FlagInfo, LoadedExtension, Registry, ShortcutInfo, ToolDescriptor,
};
pub use runner::{
    ExtensionBindings, ExtensionError, ExtensionErrorFn, ExtensionLoadError, ExtensionRunner, ShutdownFn,
};
pub use session::{LoadOptions, LoadedExtensions, load_extensions};
#[cfg(feature = "extensions-js")]
pub use tool::ExtensionTool;
pub use tui_hooks::{MESSAGE_DISPLAY_LIMIT, TerminalInputVerdict, ToolRenderRequest, ToolRendererInfo};
