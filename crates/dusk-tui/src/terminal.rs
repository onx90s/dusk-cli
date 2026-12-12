//! The [`Terminal`] trait and helpers shared by terminal implementations.

use std::cell::RefCell;
use std::io::IsTerminal;
use std::rc::Rc;
use std::sync::LazyLock;
use std::time::Duration;

use regex::Regex;

use crate::env::{EnvLookup, ProcessEnv};
use crate::program_status::ProgramStatus;
use crate::ui_loop::TerminalSink;
use crate::utils::replace_control_characters;

pub use crate::process_terminal::ProcessTerminal;

/// Shared handle to a terminal. A TUI that takes over from another reuses the same handle.
pub type TerminalRef = Rc<RefCell<dyn Terminal>>;

/// Minimal terminal interface for the TUI. Tests implement it with a virtual terminal.
pub trait Terminal {
    /// Prepares output modes (such as Windows VT processing) before screen-setup sequences are written.
    fn prepare_output(&mut self) {}

    /// Starts the terminal. Input sequences and resize notifications go to `sink`.
    fn start(&mut self, sink: TerminalSink);

    /// Stops the terminal and restores its state.
    fn stop(&mut self);

    /// Restores terminal modes synchronously when the TUI goes away without [`Terminal::stop`].
    /// Writes `before`, then this terminal's own mode resets, then `after`.
    fn restore_on_exit(&mut self, _before: &str, _after: &str) {}

    /// Drains stdin before exit so Kitty key release events do not leak to the parent shell.
    /// Waits at most `max`, and returns early when no input arrives within `idle`.
    fn drain_input(&mut self, _max: Duration, _idle: Duration) {}

    /// Writes output to the terminal.
    fn write(&mut self, data: &str);

    /// Terminal width in columns.
    fn columns(&self) -> usize;

    /// Terminal height in rows.
    fn rows(&self) -> usize;

    /// Whether the Kitty keyboard protocol is active.
    fn kitty_protocol_active(&self) -> bool;

    /// Moves the cursor up (negative) or down (positive) by `lines`.
    fn move_by(&mut self, lines: i32) {
        if lines > 0 {
            self.write(&format!("\x1b[{lines}B"));
        } else if lines < 0 {
            self.write(&format!("\x1b[{}A", -lines));
        }
    }

    fn hide_cursor(&mut self) {
        self.write("\x1b[?25l");
    }

    fn show_cursor(&mut self) {
        self.write("\x1b[?25h");
    }

    /// Clears the current line.
    fn clear_line(&mut self) {
        self.write("\x1b[K");
    }

    /// Clears from the cursor to the end of the screen.
    fn clear_from_cursor(&mut self) {
        self.write("\x1b[J");
    }

    /// Clears the screen and moves the cursor home.
    fn clear_screen(&mut self) {
        self.write("\x1b[2J\x1b[H");
    }

    /// Sets the window title (OSC 0). A BEL or ESC in the title would end the sequence early and send the
    /// rest to the terminal as escape sequences (session names come from session files).
    fn set_title(&mut self, title: &str) {
        self.write(&format!("\x1b]0;{}\x07", replace_control_characters(title)));
    }

    /// Shows or clears the indeterminate progress indicator (OSC 9;4).
    fn set_progress(&mut self, _active: bool) {}

    /// Reports what the program is doing (OSC 7501), only to terminals that support it.
    fn set_program_status(&mut self, _status: &ProgramStatus) {}
}

/// A keyboard protocol negotiation reply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyboardProtocolNegotiationSequence {
    /// `CSI ? flags u`: the Kitty keyboard flags in effect.
    KittyFlags(u32),
    /// A primary device attributes (DA1) reply.
    DeviceAttributes,
}

static KITTY_FLAGS_REPLY: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\x1b\[\?(\d+)u$").expect("valid regex"));
static DEVICE_ATTRIBUTES_REPLY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\x1b\[\?[\d;]*c$").expect("valid regex"));
static NEGOTIATION_PREFIX: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\x1b\[\?[\d;]*$").expect("valid regex"));

/// Parses a Kitty flags reply or a DA1 reply.
pub fn parse_keyboard_protocol_negotiation_sequence(sequence: &str) -> Option<KeyboardProtocolNegotiationSequence> {
    if let Some(captures) = KITTY_FLAGS_REPLY.captures(sequence) {
        let flags = captures[1].parse::<u64>().unwrap_or(u64::MAX).min(u32::MAX as u64) as u32;
        return Some(KeyboardProtocolNegotiationSequence::KittyFlags(flags));
    }
    if DEVICE_ATTRIBUTES_REPLY.is_match(sequence) {
        return Some(KeyboardProtocolNegotiationSequence::DeviceAttributes);
    }
    None
}

pub(crate) fn is_keyboard_protocol_negotiation_sequence_prefix(sequence: &str) -> bool {
    sequence == "\x1b[" || NEGOTIATION_PREFIX.is_match(sequence)
}

/// Whether this process runs in macOS Terminal.app.
pub fn is_apple_terminal_session() -> bool {
    is_apple_terminal_session_with(&ProcessEnv)
}

/// [`is_apple_terminal_session`] with an explicit environment.
pub fn is_apple_terminal_session_with(env: &dyn EnvLookup) -> bool {
    cfg!(target_os = "macos") && env.var("TERM_PROGRAM").as_deref() == Some("Apple_Terminal")
}

/// Whether `env` looks like the legacy Windows Console Host (`conhost.exe`) without a modern
/// VT/DirectWrite terminal emulator (Windows Terminal, VS Code, WezTerm, Alacritty, Mintty, etc.).
pub fn is_legacy_windows_console_with(env: &dyn EnvLookup) -> bool {
    let set = |name: &str| env.non_empty(name).is_some();
    if [
        "WT_SESSION",
        "CONEMUPID",
        "MSYSTEM",
        "WEZTERM_PANE",
        "KITTY_WINDOW_ID",
        "GHOSTTY_RESOURCES_DIR",
        "ITERM_SESSION_ID",
        "WARP_SESSION_ID",
        "WARP_TERMINAL_SESSION_UUID",
        "ALACRITTY_SOCKET",
        "ALACRITTY_LOG",
        "ALACRITTY_WINDOW_ID",
    ]
    .into_iter()
    .any(set)
    {
        return false;
    }
    let lower = |name: &str| env.var(name).unwrap_or_default().to_lowercase();
    let term_program = lower("TERM_PROGRAM");
    if matches!(
        term_program.as_str(),
        "vscode"
            | "wezterm"
            | "alacritty"
            | "zed"
            | "kitty"
            | "ghostty"
            | "mintty"
            | "warpterminal"
            | "hyper"
            | "tabby"
            | "rio"
            | "herdr"
            | "rex"
            | "iterm.app"
            | "windows_terminal"
    ) {
        return false;
    }
    if lower("TERMINAL_EMULATOR") == "jetbrains-jediterm" {
        return false;
    }
    let color_term = lower("COLORTERM");
    if matches!(color_term.as_str(), "truecolor" | "24bit") {
        return false;
    }
    let term = lower("TERM");
    !["xterm", "screen", "tmux", "mintty", "alacritty", "wezterm", "kitty", "ghostty", "rxvt"]
        .into_iter()
        .any(|prefix| term.starts_with(prefix))
}

/// Whether animated spinners can rely on Braille / Unicode quadrant glyphs in `env`.
/// Honors `PI_SPINNER_STYLE=ascii|unicode`. Legacy Windows `conhost.exe` (Consolas/Raster fonts)
/// lacks Braille glyphs and renders every frame as a static box, so interactive legacy consoles
/// switch to font-safe frames.
pub fn supports_unicode_spinner_with(env: &dyn EnvLookup, is_windows: bool, stdout_is_terminal: bool) -> bool {
    match env.var("PI_SPINNER_STYLE").map(|value| value.trim().to_ascii_lowercase()).as_deref() {
        Some("ascii" | "plain") => return false,
        Some("unicode" | "braille") => return true,
        _ => {}
    }
    !(is_windows && stdout_is_terminal && is_legacy_windows_console_with(env))
}

/// [`supports_unicode_spinner_with`] for this process.
pub fn supports_unicode_spinner() -> bool {
    supports_unicode_spinner_with(&ProcessEnv, cfg!(windows), std::io::stdout().is_terminal())
}

/// Whether OSC 9;4 indeterminate progress sequences are safe to emit.
/// Windows Terminal and ConEmu render native taskbar/tab progress; legacy `conhost.exe` ignores
/// OSC 9;4 or may ring BEL (`\x07`) on every keepalive tick.
pub fn supports_osc_progress_with(env: &dyn EnvLookup, is_windows: bool) -> bool {
    !is_windows || !is_legacy_windows_console_with(env)
}

/// Refreshes terminal dimensions on POSIX by sending SIGWINCH to this process. Best effort:
/// environments that forbid signal delivery are ignored.
pub fn refresh_terminal_dimensions() {
    refresh_terminal_dimensions_with(cfg!(windows), || {
        #[cfg(unix)]
        {
            signal_hook::low_level::raise(signal_hook::consts::SIGWINCH)
        }
        #[cfg(not(unix))]
        {
            Ok(())
        }
    });
}

/// [`refresh_terminal_dimensions`] with the platform check and the self-signal injected, so tests
/// can simulate Windows and failed signal delivery. Errors from `signal_self` are ignored.
#[doc(hidden)]
pub fn refresh_terminal_dimensions_with(is_windows: bool, signal_self: impl FnOnce() -> std::io::Result<()>) {
    if is_windows {
        return;
    }
    let _ = signal_self();
}

const NATIVE_SHIFT_ENTER_SEQUENCE: &str = "\x1b[13;2u";

/// Rewrites Return to CSI-u Shift+Enter when native Shift detection is enabled and Shift is held.
pub fn normalize_native_shift_enter_input(data: &str, detect_native_shift_enter: bool, shift_pressed: bool) -> String {
    if detect_native_shift_enter && data == "\r" && shift_pressed {
        NATIVE_SHIFT_ENTER_SEQUENCE.to_string()
    } else {
        data.to_string()
    }
}

/// Apple Terminal variant of [`normalize_native_shift_enter_input`].
pub fn normalize_apple_terminal_input(data: &str, is_apple_terminal: bool, shift_pressed: bool) -> String {
    normalize_native_shift_enter_input(data, is_apple_terminal, shift_pressed)
}

const DEFAULT_ESCAPE_TIMEOUT_MS: u64 = 10;
const DEFAULT_SSH_ESCAPE_TIMEOUT_MS: u64 = 100;

/// How long to wait for the rest of an escape sequence before a lone ESC counts as Escape.
/// `PI_TUI_ESC_TIMEOUT` overrides it; SSH sessions default to a longer window.
pub fn resolve_escape_timeout_ms(env: &dyn EnvLookup) -> u64 {
    if let Some(configured) = env.var("PI_TUI_ESC_TIMEOUT").and_then(|v| v.trim().parse::<f64>().ok())
        && configured.is_finite()
        && configured > 0.0
    {
        return configured.ceil() as u64;
    }
    if env.non_empty("SSH_CONNECTION").is_some() || env.non_empty("SSH_TTY").is_some() {
        return DEFAULT_SSH_ESCAPE_TIMEOUT_MS;
    }
    DEFAULT_ESCAPE_TIMEOUT_MS
}
