//! Centralized compile-time capability flags for standard vs `onx-native` builds.
//!
//! All values are `const`, so LLVM folds disabled branches away with zero runtime overhead while
//! keeping feature-gating policy in one auditable place.

/// Whether this executable was compiled with `--features onx-native`.
pub const IS_ONX_NATIVE: bool = cfg!(feature = "onx-native");

/// Whether the experimental Chord/Durable runtime is compiled in.
pub const ALLOW_EXPERIMENTAL: bool = cfg!(feature = "experimental");

/// Whether external extension files and the JS/Node extension runtimes are allowed.
pub const ALLOW_EXTERNAL_EXTENSIONS: bool = cfg!(feature = "extensions-js") && !IS_ONX_NATIVE;

/// Whether `--extension-runtime` is exposed in CLI help and shell completion.
pub const ALLOW_EXTENSION_RUNTIME_FLAG: bool = cfg!(feature = "extensions-js") && !IS_ONX_NATIVE;

/// Whether native subagents (`/agents` and built-in subagent tools) are compiled in.
pub const ALLOW_NATIVE_SUBAGENTS: bool = IS_ONX_NATIVE;

/// Whether native `/swarm` orchestration is compiled in.
pub const ALLOW_SWARM: bool = IS_ONX_NATIVE;

/// Interactive slash commands enabled only in the standard (non-`onx-native`) build.
pub const ALLOW_BUG_COMMAND: bool = !IS_ONX_NATIVE;
pub const ALLOW_EXTENSIONS_BROWSER: bool = !IS_ONX_NATIVE;
pub const ALLOW_SCOPED_MODELS_COMMAND: bool = !IS_ONX_NATIVE;
pub const ALLOW_MODELS_COMMAND: bool = !IS_ONX_NATIVE;
pub const ALLOW_MULTI_SESSION_COMMAND: bool = !IS_ONX_NATIVE;
pub const ALLOW_EXPORT_IMPORT_COMMANDS: bool = !IS_ONX_NATIVE;
pub const ALLOW_SHARE_COMMAND: bool = !IS_ONX_NATIVE;
pub const ALLOW_SESSION_META_COMMANDS: bool = !IS_ONX_NATIVE;
pub const ALLOW_CHANGELOG_COMMAND: bool = !IS_ONX_NATIVE;
pub const ALLOW_WIDGETS_COMMAND: bool = !IS_ONX_NATIVE;
pub const ALLOW_HOTKEYS_COMMAND: bool = !IS_ONX_NATIVE;
pub const ALLOW_TRUST_COMMAND: bool = !IS_ONX_NATIVE;
