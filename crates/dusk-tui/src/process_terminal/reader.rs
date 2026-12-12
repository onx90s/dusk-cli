//! Background threads that read raw stdin and watch for resizes.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use super::input::Core;
use crate::ui_loop::TerminalSink;

const POLL_INTERVAL: Duration = Duration::from_millis(20);

/// Incremental UTF-8 decoder: holds incomplete sequences across chunks and replaces invalid
/// bytes with U+FFFD, like Node's string decoder.
#[derive(Default)]
pub struct Utf8Decoder {
    pending: Vec<u8>,
}

impl Utf8Decoder {
    pub fn decode(&mut self, bytes: &[u8]) -> String {
        self.pending.extend_from_slice(bytes);
        let mut out = String::new();
        let mut rest: &[u8] = &self.pending;
        loop {
            match std::str::from_utf8(rest) {
                Ok(text) => {
                    out.push_str(text);
                    rest = &[];
                    break;
                }
                Err(error) => {
                    let valid = error.valid_up_to();
                    out.push_str(std::str::from_utf8(&rest[..valid]).unwrap_or_default());
                    match error.error_len() {
                        Some(len) => {
                            out.push('\u{FFFD}');
                            rest = &rest[valid + len..];
                        }
                        None => {
                            rest = &rest[valid..];
                            break;
                        }
                    }
                }
            }
        }
        self.pending = rest.to_vec();
        out
    }
}

/// A running input thread. Dropping it does not stop the thread; call [`ReaderThread::stop`].
pub struct ReaderThread {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl ReaderThread {
    pub fn stop(mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn wait_timeout(core: &Arc<Mutex<Core>>) -> Duration {
    let deadline = core.lock().ok().and_then(|core| core.next_deadline());
    match deadline {
        Some(deadline) => deadline.saturating_duration_since(Instant::now()).min(POLL_INTERVAL),
        None => POLL_INTERVAL,
    }
}

fn poll_timers(core: &Arc<Mutex<Core>>) {
    if let Ok(mut core) = core.lock() {
        core.poll_timers(Instant::now());
    }
}

/// Starts the thread that reads stdin and feeds [`Core`].
#[cfg(unix)]
pub fn spawn_reader(core: Arc<Mutex<Core>>, _sink: TerminalSink, _vt_input_enabled: bool) -> ReaderThread {
    use rustix::event::{PollFd, PollFlags, Timespec, poll};

    let stop = Arc::new(AtomicBool::new(false));
    let stop_flag = stop.clone();
    let handle = std::thread::Builder::new()
        .name("pi-tui-input".into())
        .spawn(move || {
            let mut decoder = Utf8Decoder::default();
            let mut buf = [0u8; 4096];
            while !stop_flag.load(Ordering::SeqCst) {
                let timeout = wait_timeout(&core);
                let timespec = Timespec { tv_sec: timeout.as_secs() as _, tv_nsec: timeout.subsec_nanos() as _ };
                let stdin = rustix::stdio::stdin();
                let mut fds = [PollFd::new(&stdin, PollFlags::IN)];
                let ready = matches!(poll(&mut fds, Some(&timespec)), Ok(n) if n > 0);
                if ready && !stop_flag.load(Ordering::SeqCst) {
                    match rustix::io::read(stdin, &mut buf) {
                        Ok(0) => std::thread::sleep(POLL_INTERVAL),
                        Ok(n) => {
                            let text = decoder.decode(&buf[..n]);
                            if !text.is_empty()
                                && let Ok(mut core) = core.lock()
                            {
                                core.feed(&text, Instant::now());
                            }
                        }
                        Err(rustix::io::Errno::INTR | rustix::io::Errno::AGAIN) => {}
                        Err(errno) => {
                            super::report_terminal_error(&std::io::Error::from(errno));
                            std::thread::sleep(POLL_INTERVAL);
                        }
                    }
                }
                poll_timers(&core);
            }
        })
        .expect("spawn input thread");
    ReaderThread { stop, handle: Some(handle) }
}

/// Translates a Win32 virtual key code with `u_char == 0` (or Shift+Tab) into an ANSI/VT escape
/// sequence when `ENABLE_VIRTUAL_TERMINAL_INPUT` is unavailable on legacy Windows consoles.
pub fn translate_windows_virtual_key(vk: u16, control_key_state: u32) -> Option<String> {
    const RIGHT_ALT_PRESSED: u32 = 0x0001;
    const LEFT_ALT_PRESSED: u32 = 0x0002;
    const RIGHT_CTRL_PRESSED: u32 = 0x0004;
    const LEFT_CTRL_PRESSED: u32 = 0x0008;
    const SHIFT_PRESSED: u32 = 0x0010;

    let shift = control_key_state & SHIFT_PRESSED != 0;
    let alt = control_key_state & (LEFT_ALT_PRESSED | RIGHT_ALT_PRESSED) != 0;
    let ctrl = control_key_state & (LEFT_CTRL_PRESSED | RIGHT_CTRL_PRESSED) != 0;
    let modifier = 1 + u8::from(shift) + (u8::from(alt) << 1) + (u8::from(ctrl) << 2);

    let csi_letter = |final_byte: char| -> String {
        if modifier > 1 { format!("\x1b[1;{modifier}{final_byte}") } else { format!("\x1b[{final_byte}") }
    };
    let csi_tilde = |code: u8| -> String {
        if modifier > 1 { format!("\x1b[{code};{modifier}~") } else { format!("\x1b[{code}~") }
    };
    let ss3_or_csi = |final_byte: char| -> String {
        if modifier > 1 { format!("\x1b[1;{modifier}{final_byte}") } else { format!("\x1bO{final_byte}") }
    };

    match vk {
        0x09 if shift && !ctrl && !alt => Some("\x1b[Z".to_string()), // Shift+Tab
        0x21 => Some(csi_tilde(5)),                                   // VK_PRIOR (PageUp)
        0x22 => Some(csi_tilde(6)),                                   // VK_NEXT (PageDown)
        0x23 => Some(csi_letter('F')),                                // VK_END
        0x24 => Some(csi_letter('H')),                                // VK_HOME
        0x25 => Some(csi_letter('D')),                                // VK_LEFT
        0x26 => Some(csi_letter('A')),                                // VK_UP
        0x27 => Some(csi_letter('C')),                                // VK_RIGHT
        0x28 => Some(csi_letter('B')),                                // VK_DOWN
        0x2D => Some(csi_tilde(2)),                                   // VK_INSERT
        0x2E => Some(csi_tilde(3)),                                   // VK_DELETE
        0x70 => Some(ss3_or_csi('P')),                                // VK_F1
        0x71 => Some(ss3_or_csi('Q')),                                // VK_F2
        0x72 => Some(ss3_or_csi('R')),                                // VK_F3
        0x73 => Some(ss3_or_csi('S')),                                // VK_F4
        0x74 => Some(csi_tilde(15)),                                  // VK_F5
        0x75 => Some(csi_tilde(17)),                                  // VK_F6
        0x76 => Some(csi_tilde(18)),                                  // VK_F7
        0x77 => Some(csi_tilde(19)),                                  // VK_F8
        0x78 => Some(csi_tilde(20)),                                  // VK_F9
        0x79 => Some(csi_tilde(21)),                                  // VK_F10
        0x7A => Some(csi_tilde(23)),                                  // VK_F11
        0x7B => Some(csi_tilde(24)),                                  // VK_F12
        _ => None,
    }
}

#[cfg(windows)]
fn control_key_mask(state: &crossterm_winapi::ControlKeyState) -> u32 {
    let mut mask = 0u32;
    for flag in [0x0001, 0x0002, 0x0004, 0x0008, 0x0010] {
        if state.has_state(flag) {
            mask |= flag;
        }
    }
    mask
}

/// Starts the thread that reads console input records, forwards VT text, and reports resizes.
/// Falls back to raw UTF-8 stdin reads when stdin is a pipe PTY (such as Git Bash / mintty).
#[cfg(windows)]
pub fn spawn_reader(core: Arc<Mutex<Core>>, sink: TerminalSink, vt_input_enabled: bool) -> ReaderThread {
    use std::io::Read;

    use crossterm_winapi::{Console, Handle, InputRecord};

    let stop = Arc::new(AtomicBool::new(false));
    let stop_flag = stop.clone();

    if Handle::current_in_handle().is_err() {
        // Pipe-backed PTYs on Windows (Git Bash / MSYS2 mintty) have no Win32 console input handle.
        // Detach the blocking stdin reader so `ReaderThread::stop` never blocks on exit.
        let _ = std::thread::Builder::new().name("pi-tui-pipe-input".into()).spawn(move || {
            let mut decoder = Utf8Decoder::default();
            let mut buf = [0u8; 4096];
            let mut stdin = std::io::stdin();
            while !stop_flag.load(Ordering::SeqCst) {
                match stdin.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        let text = decoder.decode(&buf[..n]);
                        if !text.is_empty()
                            && let Ok(mut core) = core.lock()
                        {
                            core.feed(&text, Instant::now());
                        }
                    }
                    Err(error) => {
                        super::report_terminal_error(&error);
                        break;
                    }
                }
            }
        });
        return ReaderThread { stop, handle: None };
    }

    let handle = std::thread::Builder::new()
        .name("pi-tui-input".into())
        .spawn(move || {
            let Ok(console) = Handle::current_in_handle().map(Console::from) else { return };
            let mut high_surrogate: Option<u16> = None;
            let mut last_size = crossterm::terminal::size().ok();
            let mut last_size_check = Instant::now();
            while !stop_flag.load(Ordering::SeqCst) {
                if last_size_check.elapsed() >= Duration::from_millis(250) {
                    last_size_check = Instant::now();
                    let size = crossterm::terminal::size().ok();
                    if size != last_size {
                        last_size = size;
                        sink.resize();
                    }
                }
                let available = match console.number_of_console_input_events() {
                    Ok(count) => count,
                    Err(error) => {
                        super::report_terminal_error(&error);
                        std::thread::sleep(POLL_INTERVAL);
                        continue;
                    }
                };
                if available == 0 {
                    std::thread::sleep(wait_timeout(&core).max(Duration::from_millis(5)));
                    poll_timers(&core);
                    continue;
                }
                let records = match console.read_console_input() {
                    Ok(records) => records,
                    Err(error) => {
                        super::report_terminal_error(&error);
                        std::thread::sleep(POLL_INTERVAL);
                        continue;
                    }
                };
                let mut units: Vec<u16> = Vec::new();
                let mut translated = String::new();
                for record in records {
                    match record {
                        InputRecord::KeyEvent(key) if key.key_down => {
                            let repeats = key.repeat_count.max(1);
                            if key.u_char != 0 {
                                // Legacy console sends Tab (0x09) even with Shift held when VT input is off.
                                if !vt_input_enabled
                                    && key.virtual_key_code == 0x09
                                    && let Some(seq) =
                                        translate_windows_virtual_key(0x09, control_key_mask(&key.control_key_state))
                                {
                                    if !units.is_empty() {
                                        translated.push_str(&decode_utf16_units(&mut high_surrogate, &units));
                                        units.clear();
                                    }
                                    for _ in 0..repeats {
                                        translated.push_str(&seq);
                                    }
                                } else {
                                    for _ in 0..repeats {
                                        units.push(key.u_char);
                                    }
                                }
                            } else if !vt_input_enabled
                                && let Some(seq) = translate_windows_virtual_key(
                                    key.virtual_key_code,
                                    control_key_mask(&key.control_key_state),
                                )
                            {
                                if !units.is_empty() {
                                    translated.push_str(&decode_utf16_units(&mut high_surrogate, &units));
                                    units.clear();
                                }
                                for _ in 0..repeats {
                                    translated.push_str(&seq);
                                }
                            }
                        }
                        InputRecord::WindowBufferSizeEvent(_) => {
                            last_size = crossterm::terminal::size().ok();
                            last_size_check = Instant::now();
                            sink.resize();
                        }
                        _ => {}
                    }
                }
                if !units.is_empty() {
                    translated.push_str(&decode_utf16_units(&mut high_surrogate, &units));
                }
                if !translated.is_empty()
                    && let Ok(mut core) = core.lock()
                {
                    core.feed(&translated, Instant::now());
                }
                poll_timers(&core);
            }
        })
        .expect("spawn input thread");
    ReaderThread { stop, handle: Some(handle) }
}

/// Decodes UTF-16 code units, keeping a trailing high surrogate for the next call.
pub fn decode_utf16_units(high_surrogate: &mut Option<u16>, units: &[u16]) -> String {
    let mut all: Vec<u16> = high_surrogate.take().into_iter().collect();
    all.extend_from_slice(units);
    if let Some(&last) = all.last()
        && (0xD800..=0xDBFF).contains(&last)
    {
        *high_surrogate = all.pop();
    }
    char::decode_utf16(all).map(|c| c.unwrap_or('\u{FFFD}')).collect()
}

/// Watches SIGWINCH and forwards resize notifications.
#[cfg(unix)]
pub struct ResizeWatcher {
    handle: signal_hook::iterator::Handle,
    thread: Option<JoinHandle<()>>,
}

#[cfg(unix)]
impl ResizeWatcher {
    pub fn spawn(sink: TerminalSink) -> Option<Self> {
        let mut signals = signal_hook::iterator::Signals::new([signal_hook::consts::SIGWINCH]).ok()?;
        let handle = signals.handle();
        let thread = std::thread::Builder::new()
            .name("pi-tui-resize".into())
            .spawn(move || {
                for _ in signals.forever() {
                    sink.resize();
                }
            })
            .ok()?;
        Some(Self { handle, thread: Some(thread) })
    }

    pub fn stop(mut self) {
        self.handle.close();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Windows reports resizes through console input records, so no watcher thread is needed.
#[cfg(windows)]
pub struct ResizeWatcher;

#[cfg(windows)]
impl ResizeWatcher {
    pub fn spawn(_sink: TerminalSink) -> Option<Self> {
        Some(Self)
    }

    pub fn stop(self) {}
}
