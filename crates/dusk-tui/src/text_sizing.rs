//! Kitty Text Sizing Protocol (OSC 66) encoding, parsing, measurement, and capability detection.
//!
//! Format: `\x1b]66;<key=value:...>;<plain-utf8-text>\x07`
//! See <https://sw.kovidgoyal.net/kitty/text-sizing-protocol/>.

use std::sync::atomic::{AtomicU8, Ordering};

use unicode_segmentation::UnicodeSegmentation;

use crate::env::{EnvLookup, ProcessEnv};
use crate::utils::ansi::{extract_ansi_code, next_ansi_start};
use crate::utils::grapheme_width;

/// Prefix that begins an OSC 66 text-sizing escape sequence.
pub const OSC66_PREFIX: &str = "\x1b]66;";

/// Maximum UTF-8 payload bytes per OSC 66 sequence (Kitty spec limit is 4096).
const MAX_PAYLOAD_BYTES: usize = 4000;

/// Process-wide test/runtime override: `0 = auto`, `1 = disabled`, `2 = enabled`.
static TEXT_SIZING_OVERRIDE: AtomicU8 = AtomicU8::new(0);

/// Override Kitty text sizing detection (`None` restores environment auto-detection).
pub fn set_text_sizing_override(enabled: Option<bool>) {
    let value = match enabled {
        None => 0,
        Some(false) => 1,
        Some(true) => 2,
    };
    TEXT_SIZING_OVERRIDE.store(value, Ordering::Relaxed);
}

/// Detect Kitty OSC 66 text sizing support from `env`.
pub fn detect_text_sizing_with(env: &dyn EnvLookup) -> bool {
    match env.var("PI_TEXT_SIZING").as_deref() {
        Some("1") => return true,
        Some("0") => return false,
        _ => {}
    }
    let lower = |name: &str| env.var(name).unwrap_or_default().to_lowercase();
    let set = |name: &str| env.non_empty(name).is_some();
    let term = lower("TERM");
    let term_program = lower("TERM_PROGRAM");

    // Multiplexers and nested proxy terminals do not reliably forward OSC 66 multi-row cells.
    if set("TMUX") || term.starts_with("tmux") || term.starts_with("screen") {
        return false;
    }
    if matches!(term_program.as_str(), "herdr" | "rex") {
        return false;
    }
    set("KITTY_WINDOW_ID") || term_program == "kitty" || term == "xterm-kitty"
}

/// Whether the active terminal supports Kitty OSC 66 text sizing.
pub fn supports_text_sizing() -> bool {
    match TEXT_SIZING_OVERRIDE.load(Ordering::Relaxed) {
        1 => false,
        2 => true,
        _ => detect_text_sizing_with(&ProcessEnv),
    }
}

/// Scale parameters for an OSC 66 heading or scaled text run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TextScale {
    /// Cell grid multiplier (`1..=7`): occupies `s` rows tall and `s * w` columns wide.
    pub s: u8,
    /// Optional fractional numerator (`0` = disabled, otherwise `0 < n < d <= 15`).
    pub n: u8,
    /// Optional fractional denominator (`0` = disabled, otherwise `d > n`).
    pub d: u8,
    /// Vertical alignment inside the `s`-row band (`0 = top`, `1 = bottom`, `2 = centered`).
    pub v: u8,
}

impl TextScale {
    /// Typographic scale ladder for Markdown headings:
    /// - H1 (`#`): `2.0x` (`s=2`)
    /// - H2 (`##`): `1.5x` (`s=2, n=3, d=4, v=2`)
    /// - H3 (`###`): `1.33x` (`s=2, n=2, d=3, v=2`)
    /// - H4+: normal size (`None`)
    pub const fn for_heading(depth: usize) -> Option<Self> {
        match depth {
            1 => Some(Self { s: 2, n: 0, d: 0, v: 0 }),
            2 => Some(Self { s: 2, n: 3, d: 4, v: 2 }),
            3 => Some(Self { s: 2, n: 2, d: 3, v: 2 }),
            _ => None,
        }
    }

    /// Approximate unscaled wrap budget that fits cleanly into `available_width` columns.
    pub fn ideal_unscaled_columns(self, available_width: usize) -> usize {
        let s = usize::from(self.s.max(1));
        if self.n > 0 && self.d > self.n {
            // Effective columns per unscaled cell = s * n / d; invert to get unscaled columns.
            (available_width * usize::from(self.d)) / (s * usize::from(self.n))
        } else {
            available_width / s
        }
    }
}

/// Parsed fields of a single OSC 66 escape sequence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Osc66Sequence<'a> {
    pub s: u8,
    pub w: u8,
    pub payload: &'a str,
}

/// Parse one complete escape sequence if it is an OSC 66 text-sizing sequence.
pub fn parse_osc66(code: &str) -> Option<Osc66Sequence<'_>> {
    let rest = code.strip_prefix(OSC66_PREFIX)?;
    let body = rest.strip_suffix('\x07').or_else(|| rest.strip_suffix("\x1b\\"))?;
    let (meta, payload) = body.split_once(';')?;
    let mut s = 1u8;
    let mut w = 0u8;
    for pair in meta.split(':') {
        let Some((key, val)) = pair.split_once('=') else { continue };
        let Ok(num) = val.parse::<u8>() else { continue };
        match key {
            "s" if (1..=7).contains(&num) => s = num,
            "w" if num <= 7 => w = num,
            _ => {}
        }
    }
    Some(Osc66Sequence { s, w, payload })
}

/// Terminal column width occupied by one complete OSC 66 escape sequence.
pub fn osc66_cell_width(code: &str) -> Option<usize> {
    let seq = parse_osc66(code)?;
    let s = usize::from(seq.s);
    if seq.w > 0 {
        return Some(s * usize::from(seq.w));
    }
    let plain_width: usize = seq.payload.graphemes(true).map(grapheme_width).sum();
    Some(s * plain_width)
}

/// Maximum vertical row height (`s`) of any OSC 66 sequence in `line` (1 when none).
pub fn scaled_text_rows(line: &str) -> usize {
    if !line.contains(OSC66_PREFIX) {
        return 1;
    }
    let mut rows = 1usize;
    let mut i = 0;
    while i < line.len() {
        if let Some(code) = extract_ansi_code(line, i) {
            if let Some(seq) = parse_osc66(code) {
                rows = rows.max(usize::from(seq.s));
            }
            i += code.len();
        } else {
            i = next_ansi_start(line, i + 1);
        }
    }
    rows
}

/// True when `line` contains a multi-row (`s > 1`) OSC 66 text-sizing sequence.
pub fn is_scaled_text_line(line: &str) -> bool {
    scaled_text_rows(line) > 1
}

/// Replace every OSC 66 sequence in `line` with its plain payload text while keeping SGR codes.
pub fn strip_osc66(line: &str) -> String {
    if !line.contains(OSC66_PREFIX) {
        return line.to_string();
    }
    let mut out = String::with_capacity(line.len());
    let mut i = 0;
    while i < line.len() {
        if let Some(code) = extract_ansi_code(line, i) {
            if let Some(seq) = parse_osc66(code) {
                out.push_str(seq.payload);
            } else {
                out.push_str(code);
            }
            i += code.len();
        } else {
            let end = next_ansi_start(line, i);
            out.push_str(&line[i..end]);
            i = end;
        }
    }
    out
}

fn push_unscaled_chunks(out: &mut String, run: &str, scale: TextScale) {
    let mut buf = String::new();
    for grapheme in run.graphemes(true) {
        let safe = if grapheme.bytes().any(|b| b < 0x20 || b == 0x7f) { " " } else { grapheme };
        if !buf.is_empty() && buf.len() + safe.len() > MAX_PAYLOAD_BYTES {
            out.push_str(&format!("\x1b]66;s={};{buf}\x07", scale.s));
            buf.clear();
        }
        buf.push_str(safe);
    }
    if !buf.is_empty() {
        out.push_str(&format!("\x1b]66;s={};{buf}\x07", scale.s));
    }
}

fn push_fractional_chunks(out: &mut String, run: &str, scale: TextScale) {
    let group_cols = usize::from(scale.d);
    let n = usize::from(scale.n);
    let d = usize::from(scale.d);
    let mut buf = String::new();
    let mut cols = 0usize;

    let flush = |out: &mut String, buf: &mut String, cols: &mut usize| {
        if buf.is_empty() {
            return;
        }
        let w = (*cols * n).div_ceil(d).clamp(1, 7);
        out.push_str(&format!("\x1b]66;s={}:n={}:d={}:w={w}:v={};{buf}\x07", scale.s, scale.n, scale.d, scale.v));
        buf.clear();
        *cols = 0;
    };

    for grapheme in run.graphemes(true) {
        let safe = if grapheme.bytes().any(|b| b < 0x20 || b == 0x7f) { " " } else { grapheme };
        let gw = grapheme_width(safe);
        if cols > 0 && (cols + gw > group_cols || buf.len() + safe.len() > MAX_PAYLOAD_BYTES) {
            flush(out, &mut buf, &mut cols);
        }
        buf.push_str(safe);
        cols += gw;
        if cols >= group_cols {
            flush(out, &mut buf, &mut cols);
        }
    }
    flush(out, &mut buf, &mut cols);
}

/// Encode an ANSI-styled single line with Kitty OSC 66 text sizing, preserving all SGR / OSC 8
/// escape codes outside the OSC 66 text payloads.
pub fn encode_scaled_line(styled: &str, scale: TextScale) -> String {
    let mut out = String::with_capacity(styled.len() + 32);
    let mut i = 0;
    while i < styled.len() {
        if let Some(code) = extract_ansi_code(styled, i) {
            out.push_str(code);
            i += code.len();
            continue;
        }
        let end = next_ansi_start(styled, i);
        let run = &styled[i..end];
        if !run.is_empty() {
            if scale.n > 0 && scale.d > scale.n {
                push_fractional_chunks(&mut out, run, scale);
            } else {
                push_unscaled_chunks(&mut out, run, scale);
            }
        }
        i = end;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::env::MapEnv;
    use crate::utils::{strip_terminal_sequences, visible_width};

    #[test]
    fn detects_kitty_and_rejects_multiplexers() {
        let kitty = MapEnv::new([("KITTY_WINDOW_ID", "1"), ("TERM", "xterm-kitty")]);
        assert!(detect_text_sizing_with(&kitty));

        let tmux = MapEnv::new([("KITTY_WINDOW_ID", "1"), ("TMUX", "/tmp/tmux-1000/default,1,0")]);
        assert!(!detect_text_sizing_with(&tmux));

        let ghostty = MapEnv::new([("TERM_PROGRAM", "ghostty"), ("TERM", "xterm-ghostty")]);
        assert!(!detect_text_sizing_with(&ghostty));

        let forced = MapEnv::new([("PI_TEXT_SIZING", "1"), ("TERM", "xterm-256color")]);
        assert!(detect_text_sizing_with(&forced));

        let disabled = MapEnv::new([("PI_TEXT_SIZING", "0"), ("KITTY_WINDOW_ID", "1")]);
        assert!(!detect_text_sizing_with(&disabled));
    }

    #[test]
    fn encodes_h1_h2_h3_with_exact_cell_widths_and_plain_stripping() {
        let h1 = encode_scaled_line("\x1b[1mHello\x1b[22m", TextScale::for_heading(1).unwrap());
        assert_eq!(h1, "\x1b[1m\x1b]66;s=2;Hello\x07\x1b[22m");
        assert_eq!(visible_width(&h1), 10);
        assert_eq!(scaled_text_rows(&h1), 2);
        assert_eq!(strip_terminal_sequences(&h1), "Hello");
        assert_eq!(strip_osc66(&h1), "\x1b[1mHello\x1b[22m");

        let h2 = encode_scaled_line("\x1b[1mSubtitle\x1b[22m", TextScale::for_heading(2).unwrap());
        // "Subt" (4 cols -> w=3 -> 6 cols) + "itle" (4 cols -> w=3 -> 6 cols) = 12 cols
        assert_eq!(visible_width(&h2), 12);
        assert_eq!(scaled_text_rows(&h2), 2);
        assert_eq!(strip_terminal_sequences(&h2), "Subtitle");

        let h3 = encode_scaled_line("\x1b[1mSection\x1b[22m", TextScale::for_heading(3).unwrap());
        // "Sec" (3->w=2->4) + "tio" (3->w=2->4) + "n" (1->w=1->2) = 10 cols
        assert_eq!(visible_width(&h3), 10);
        assert_eq!(scaled_text_rows(&h3), 2);
        assert_eq!(strip_terminal_sequences(&h3), "Section");
    }
}
