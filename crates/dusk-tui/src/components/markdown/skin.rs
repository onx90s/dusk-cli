//! Terminal styling helpers backed by `termimad::MadSkin` and safe pre-normalization for
//! compact `#heading` syntax outside fenced code blocks.

use std::borrow::Cow;
use std::sync::LazyLock;

use termimad::crossterm::style::{Attribute, Color};
use termimad::{CompoundStyle, MadSkin};

use crate::utils::{visible_width, wrap_text_with_ansi};

const SENTINEL: &str = "\u{0}";

struct SkinStyles {
    bullet: char,
    header_opens: [String; 4],
    code_open: String,
    border_open: String,
}

const CODE_CLOSE: &str = "\x1b[22;39;49m";
const HEADER_CLOSES: [&str; 4] = ["\x1b[22;24;39m", "\x1b[22;39m", "\x1b[22;39m", "\x1b[22m"];

static SKIN_STYLES: LazyLock<SkinStyles> = LazyLock::new(|| {
    let mut skin = MadSkin::default_dark();

    // Distinct visual hierarchy for H1 / H2 / H3 / H4+: always bold, distinct accent colors,
    // and underline on H1.
    skin.headers[0].compound_style = CompoundStyle::with_fg(Color::AnsiValue(51));
    skin.headers[0].compound_style.add_attr(Attribute::Bold);
    skin.headers[0].compound_style.add_attr(Attribute::Underlined);

    skin.headers[1].compound_style = CompoundStyle::with_fg(Color::AnsiValue(117));
    skin.headers[1].compound_style.add_attr(Attribute::Bold);

    skin.headers[2].compound_style = CompoundStyle::with_fg(Color::AnsiValue(159));
    skin.headers[2].compound_style.add_attr(Attribute::Bold);

    skin.headers[3].compound_style = CompoundStyle::default();
    skin.headers[3].compound_style.add_attr(Attribute::Bold);

    // Code block box: distinct dark slate background + bold text.
    skin.code_block.compound_style = CompoundStyle::with_bg(Color::AnsiValue(236));
    skin.code_block.compound_style.add_attr(Attribute::Bold);

    let border_style = CompoundStyle::new(Some(Color::AnsiValue(245)), Some(Color::AnsiValue(236)), Default::default());

    let header_opens = [
        extract_prefix(&skin.headers[0].compound_style),
        extract_prefix(&skin.headers[1].compound_style),
        extract_prefix(&skin.headers[2].compound_style),
        extract_prefix(&skin.headers[3].compound_style),
    ];
    let code_open = extract_prefix(&skin.code_block.compound_style);
    let border_open = extract_prefix(&border_style);

    SkinStyles { bullet: skin.bullet.nude_char(), header_opens, code_open, border_open }
});

fn extract_prefix(style: &CompoundStyle) -> String {
    let rendered = format!("{}", style.apply_to(SENTINEL));
    rendered.find(SENTINEL).map_or_else(String::new, |idx| rendered[..idx].to_string())
}

/// Bullet character configured on the `termimad::MadSkin` (`•`).
pub(super) fn unordered_bullet_char() -> char {
    SKIN_STYLES.bullet
}

/// Apply `MadSkin` heading style (bold, level-distinct color, and underline for H1) to `text`,
/// closing with selective SGR codes so outer styles (e.g. blockquote background) stay intact.
pub(super) fn style_heading(depth: usize, text: &str) -> String {
    let idx = depth.saturating_sub(1).min(SKIN_STYLES.header_opens.len() - 1);
    let open = SKIN_STYLES.header_opens[idx].as_str();
    let close = HEADER_CLOSES[idx];
    format!("{open}{text}{close}")
}

/// Render a fenced/indented code block inside a full-width box with distinct ANSI background,
/// bold text, and 1-column horizontal padding. Every emitted line satisfies `visible_width <= width`.
pub(super) fn render_code_block_box(lang: &str, raw_lines: &[String], width: usize) -> Vec<String> {
    if width == 0 {
        return Vec::new();
    }
    let box_width = width;
    let code_open = SKIN_STYLES.code_open.as_str();
    let border_open = SKIN_STYLES.border_open.as_str();
    let mut out = Vec::new();

    if box_width < 5 {
        let pad_x = usize::from(box_width >= 3);
        let inner_width = box_width.saturating_sub(pad_x * 2).max(1);
        let pad_side = " ".repeat(pad_x);
        for raw_line in raw_lines {
            let wrapped = wrap_code_line(raw_line, inner_width);
            for segment in wrapped {
                let seg_w = visible_width(&segment);
                let fill = " ".repeat(inner_width.saturating_sub(seg_w));
                let reapplied = reapply_code_style(&segment, code_open);
                out.push(format!("{code_open}{pad_side}{reapplied}{fill}{pad_side}{CODE_CLOSE}"));
            }
        }
        return out;
    }

    let inner_width = box_width.saturating_sub(4).max(1); // "│ " (2) + " │" (2)
    let clean_lang = lang.trim();
    if !clean_lang.is_empty() && box_width >= 7 {
        let max_lang = box_width.saturating_sub(6); // "╭─ " + lang + " ╮"
        let trimmed = truncate_plain(clean_lang, max_lang);
        let label = format!(" {trimmed} ");
        let label_w = visible_width(&label);
        let fill_len = box_width.saturating_sub(3 + label_w);
        out.push(format!("{border_open}╭─{code_open}{label}{border_open}{}╮{CODE_CLOSE}", "─".repeat(fill_len)));
    } else {
        out.push(format!("{border_open}╭{}╮{CODE_CLOSE}", "─".repeat(box_width.saturating_sub(2))));
    }

    for raw_line in raw_lines {
        let wrapped = wrap_code_line(raw_line, inner_width);
        for segment in wrapped {
            let seg_w = visible_width(&segment);
            let fill = " ".repeat(inner_width.saturating_sub(seg_w));
            let reapplied = reapply_code_style(&segment, code_open);
            out.push(format!("{border_open}│{code_open} {reapplied}{fill} {border_open}│{CODE_CLOSE}"));
        }
    }

    out.push(format!("{border_open}╰{}╯{CODE_CLOSE}", "─".repeat(box_width.saturating_sub(2))));
    out
}

fn wrap_code_line(line: &str, inner_width: usize) -> Vec<String> {
    if line.is_empty() {
        return vec![String::new()];
    }
    let wrapped = wrap_text_with_ansi(line, inner_width);
    if wrapped.is_empty() { vec![String::new()] } else { wrapped }
}

fn reapply_code_style(segment: &str, code_open: &str) -> String {
    if !segment.contains('\x1b') || code_open.is_empty() {
        return segment.to_string();
    }
    segment
        .replace("\x1b[0m", &format!("\x1b[0m{code_open}"))
        .replace("\x1b[m", &format!("\x1b[m{code_open}"))
        .replace("\x1b[49m", &format!("\x1b[49m{code_open}"))
        .replace("\x1b[22m", &format!("\x1b[22m{code_open}"))
}

fn truncate_plain(text: &str, max_width: usize) -> String {
    let mut out = String::new();
    let mut used = 0;
    for ch in text.chars() {
        let mut buf = [0u8; 4];
        let w = visible_width(ch.encode_utf8(&mut buf));
        if used + w > max_width {
            break;
        }
        out.push(ch);
        used += w;
    }
    out
}

/// Normalize compact headings (`#assim`, `##assim`, `###assim`) to ATX headings with a space
/// (`# assim`, `## assim`, `### assim`) outside fenced code blocks (` ``` ` / `~~~`).
pub(super) fn normalize_compact_headings(source: &str) -> Cow<'_, str> {
    let mut out: Option<String> = None;
    let mut fence: Option<(char, usize)> = None;
    let mut offset = 0;

    for line in source.split_inclusive('\n') {
        let line_body = line.strip_suffix('\n').unwrap_or(line);
        let line_body = line_body.strip_suffix('\r').unwrap_or(line_body);

        if let Some((fence_char, fence_len)) = fence {
            if is_closing_fence(line_body, fence_char, fence_len) {
                fence = None;
            }
            if let Some(buf) = out.as_mut() {
                buf.push_str(line);
            }
            offset += line.len();
            continue;
        }

        if let Some(opened) = parse_opening_fence(line_body) {
            fence = Some(opened);
            if let Some(buf) = out.as_mut() {
                buf.push_str(line);
            }
            offset += line.len();
            continue;
        }

        if let Some(insert_at) = compact_heading_insert_index(line_body) {
            let buf = out.get_or_insert_with(|| {
                let mut s = String::with_capacity(source.len() + 16);
                s.push_str(&source[..offset]);
                s
            });
            buf.push_str(&line[..insert_at]);
            buf.push(' ');
            buf.push_str(&line[insert_at..]);
        } else if let Some(buf) = out.as_mut() {
            buf.push_str(line);
        }

        offset += line.len();
    }

    match out {
        Some(normalized) => Cow::Owned(normalized),
        None => Cow::Borrowed(source),
    }
}

fn parse_opening_fence(line: &str) -> Option<(char, usize)> {
    let leading = line.bytes().take_while(|&b| b == b' ').count();
    if leading > 3 {
        return None;
    }
    let rest = &line[leading..];
    let fence_char = rest.chars().next().filter(|&c| c == '`' || c == '~')?;
    let count = rest.bytes().take_while(|&b| b == fence_char as u8).count();
    if count < 3 {
        return None;
    }
    let info = &rest[count..];
    if fence_char == '`' && info.contains('`') {
        return None;
    }
    Some((fence_char, count))
}

fn is_closing_fence(line: &str, fence_char: char, fence_len: usize) -> bool {
    let leading = line.bytes().take_while(|&b| b == b' ').count();
    if leading > 3 {
        return false;
    }
    let rest = &line[leading..];
    let count = rest.bytes().take_while(|&b| b == fence_char as u8).count();
    if count < fence_len {
        return false;
    }
    rest[count..].bytes().all(|b| b == b' ' || b == b'\t')
}

fn compact_heading_insert_index(line: &str) -> Option<usize> {
    let leading = line.bytes().take_while(|&b| b == b' ').count();
    if leading > 3 {
        return None;
    }
    let rest = &line[leading..];
    let hashes = rest.bytes().take_while(|&b| b == b'#').count();
    if !(1..=3).contains(&hashes) {
        return None;
    }
    let after = &rest[hashes..];
    let next = after.chars().next()?;
    if next == '#' || next.is_whitespace() {
        return None;
    }
    Some(leading + hashes)
}
