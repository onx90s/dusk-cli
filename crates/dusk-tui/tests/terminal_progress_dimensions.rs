//! Port of upstream `test/terminal.test.ts`, "ProcessTerminal progress", "ProcessTerminal title", and
//! "ProcessTerminal dimensions". The backend `write` and `size` hooks replace `process.stdout`.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use pi_tui::env::MapEnv;
use pi_tui::process_terminal::{ProcessTerminal, ProcessTerminalBackend, translate_windows_virtual_key};
use pi_tui::terminal::{
    Terminal, is_legacy_windows_console_with, supports_osc_progress_with, supports_unicode_spinner_with,
};
use pi_tui::{Tui, TuiAltScreenOptions, TuiOptions, TuiStopOptions, ui_loop};

const PROGRESS_ACTIVE: &str = "\x1b]9;4;3\x07";
const PROGRESS_CLEAR: &str = "\x1b]9;4;0\x07";

fn terminal_with(env: MapEnv, size: Option<(usize, usize)>) -> (ProcessTerminal, Arc<Mutex<Vec<String>>>) {
    let writes = Arc::new(Mutex::new(Vec::new()));
    let sink = writes.clone();
    let terminal = ProcessTerminal::with_backend(ProcessTerminalBackend {
        env: Arc::new(env),
        write: Box::new(move |data: &str| sink.lock().unwrap().push(data.to_string())),
        size: Box::new(move || size),
        real_io: false,
    });
    (terminal, writes)
}

#[test]
fn writes_a_valid_osc_9_4_clear_sequence() {
    let (mut terminal, writes) = terminal_with(MapEnv::default(), Some((80, 24)));
    terminal.set_progress(false);
    assert_eq!(*writes.lock().unwrap(), vec![PROGRESS_CLEAR.to_string()]);
}

/// Not an upstream case: covers the 1 s keepalive interval and its cleanup on stop.
#[test]
fn repeats_the_active_progress_sequence_every_second_until_stopped() {
    let (mut terminal, writes) = terminal_with(MapEnv::default(), Some((80, 24)));
    terminal.set_progress(true);
    terminal.set_progress(true);
    assert_eq!(*writes.lock().unwrap(), vec![PROGRESS_ACTIVE.to_string(); 2]);

    ui_loop::run_for(Duration::from_millis(1100)).unwrap();
    assert_eq!(*writes.lock().unwrap(), vec![PROGRESS_ACTIVE.to_string(); 3]);

    terminal.stop();
    let after_stop = writes.lock().unwrap().clone();
    assert_eq!(after_stop[3], PROGRESS_CLEAR);
    ui_loop::run_for(Duration::from_millis(1100)).unwrap();
    assert_eq!(*writes.lock().unwrap(), after_stop);
}

#[test]
fn replaces_control_characters_so_the_title_cannot_end_the_osc_sequence() {
    let (mut terminal, writes) = terminal_with(MapEnv::default(), Some((80, 24)));
    terminal.set_title("pi - work\x07\x1b]52;c;Zm9v\x07\u{9b}2J - repo");
    assert_eq!(*writes.lock().unwrap(), vec!["\x1b]0;pi - work ]52;c;Zm9v 2J - repo\x07".to_string()]);
}

#[test]
fn falls_back_to_columns_and_lines_before_default_dimensions() {
    let (terminal, _) = terminal_with(MapEnv::new([("COLUMNS", "123"), ("LINES", "45")]), None);

    assert_eq!(terminal.columns(), 123);
    assert_eq!(terminal.rows(), 45);

    let (terminal, _) = terminal_with(MapEnv::default(), None);
    assert_eq!((terminal.columns(), terminal.rows()), (80, 24));
}

#[test]
fn detects_legacy_windows_console_for_spinners_and_osc_progress() {
    let bare = MapEnv::default();
    assert!(is_legacy_windows_console_with(&bare));
    assert!(!supports_unicode_spinner_with(&bare, true, true));
    // Non-TTY runners (headless CI, redirected pipes) keep Unicode defaults.
    assert!(supports_unicode_spinner_with(&bare, true, false));
    assert!(supports_unicode_spinner_with(&bare, false, true));
    assert!(!supports_osc_progress_with(&bare, true));
    assert!(supports_osc_progress_with(&bare, false));

    for vars in [
        [("WT_SESSION", "abc")].as_slice(),
        &[("TERM_PROGRAM", "vscode")],
        &[("WEZTERM_PANE", "1")],
        &[("CONEMUPID", "42")],
        &[("MSYSTEM", "MINGW64")],
        &[("TERM", "xterm-256color")],
    ] {
        let env = MapEnv::new(vars.iter().copied());
        assert!(!is_legacy_windows_console_with(&env), "{vars:?}");
        assert!(supports_unicode_spinner_with(&env, true, true), "{vars:?}");
        assert!(supports_osc_progress_with(&env, true), "{vars:?}");
    }

    let forced_ascii = MapEnv::new([("WT_SESSION", "abc"), ("PI_SPINNER_STYLE", "ascii")]);
    assert!(!supports_unicode_spinner_with(&forced_ascii, true, true));
    let forced_unicode = MapEnv::new([("PI_SPINNER_STYLE", "unicode")]);
    assert!(supports_unicode_spinner_with(&forced_unicode, true, true));
}

#[test]
fn translates_windows_virtual_keys_when_vt_input_is_unavailable() {
    assert_eq!(translate_windows_virtual_key(0x26, 0).as_deref(), Some("\x1b[A"));
    assert_eq!(translate_windows_virtual_key(0x25, 0x0008).as_deref(), Some("\x1b[1;5D")); // Ctrl+Left
    assert_eq!(translate_windows_virtual_key(0x2E, 0).as_deref(), Some("\x1b[3~")); // Delete
    assert_eq!(translate_windows_virtual_key(0x09, 0x0010).as_deref(), Some("\x1b[Z")); // Shift+Tab
    assert_eq!(translate_windows_virtual_key(0x09, 0), None);
    assert_eq!(translate_windows_virtual_key(0x70, 0).as_deref(), Some("\x1bOP")); // F1
    assert_eq!(translate_windows_virtual_key(0x7B, 0x0010).as_deref(), Some("\x1b[24;2~")); // Shift+F12
}

#[test]
fn alt_screen_prepares_terminal_output_before_entering_alt_screen() {
    #[derive(Default)]
    struct OrderingTerminal {
        events: Vec<String>,
    }

    impl Terminal for OrderingTerminal {
        fn prepare_output(&mut self) {
            self.events.push("prepare_output".into());
        }
        fn start(&mut self, _sink: pi_tui::TerminalSink) {
            self.events.push("start".into());
        }
        fn stop(&mut self) {}
        fn write(&mut self, data: &str) {
            self.events.push(format!("write:{data}"));
        }
        fn columns(&self) -> usize {
            80
        }
        fn rows(&self) -> usize {
            24
        }
        fn kitty_protocol_active(&self) -> bool {
            false
        }
    }

    let term = Rc::new(RefCell::new(OrderingTerminal::default()));
    let tui = Tui::new_alt_screen(term.clone(), TuiOptions::default(), TuiAltScreenOptions::default());
    tui.start();
    let events = term.borrow().events.clone();
    tui.stop(TuiStopOptions::default());

    let prepare = events.iter().position(|e| e == "prepare_output").expect("prepare_output called");
    let enter_alt = events.iter().position(|e| e.contains("\x1b[?1049h")).expect("alt screen entered");
    let start = events.iter().position(|e| e == "start").expect("start called");
    assert!(prepare < enter_alt && enter_alt < start, "events: {events:?}");
}
