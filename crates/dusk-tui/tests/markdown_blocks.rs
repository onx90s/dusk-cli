//! Port of upstream `markdown.test.ts`: block spacing, block quotes, and streaming code fences.

use crate::markdown_common;

use markdown_common::{
    CYAN, Capabilities, MAGENTA, YELLOW, chalk, default_theme, markdown, plain, strip_ansi, styled_markdown,
};
use pi_tui::Component;
use pi_tui::components::{DefaultTextStyle, Markdown, MarkdownOptions};

fn rendered_plain(text: &str, width: usize) -> Vec<String> {
    plain(&markdown(text).render(width))
}

/// Number of empty lines after the first line matching `found`.
fn blank_lines_after(lines: &[String], found: impl Fn(&str) -> bool) -> Option<usize> {
    let index = lines.iter().position(|line| found(line)).expect("anchor line");
    lines[index + 1..].iter().position(|line| !line.is_empty())
}

#[test]
fn keeps_one_blank_line_after_code_blocks() {
    let _caps = Capabilities::plain();
    let lines = rendered_plain("hello world\n\n```js\nconst hello = \"world\";\n```\n\nagain, hello world", 80);
    assert_eq!(blank_lines_after(&lines, |line| line.starts_with('╰')), Some(1), "{lines:?}");

    for text in [
        "hello this is text\n```\ncode block\n```\nmore text",
        "hello this is text\n\n```\ncode block\n```\n\nmore text",
    ] {
        let lines = rendered_plain(text, 80);
        assert_eq!(lines[0], "hello this is text", "{lines:?}");
        assert_eq!(lines[1], "", "{lines:?}");
        assert!(lines[2].starts_with('╭'), "{lines:?}");
        assert!(lines[3].contains("│ code block"), "{lines:?}");
        assert!(lines[4].starts_with('╰'), "{lines:?}");
        assert_eq!(lines[5], "", "{lines:?}");
        assert_eq!(lines[6], "more text", "{lines:?}");
    }
}

#[test]
fn does_not_add_a_trailing_blank_line_after_the_last_block() {
    let _caps = Capabilities::plain();
    for text in [
        "```js\nconst hello = 'world';\n```",
        "hello world\n\n```js\nconst hello = 'world';\n```",
        "---",
        "# Hello",
        "> This is a quote",
    ] {
        let lines = rendered_plain(text, 80);
        assert_ne!(lines.last().map(String::as_str), Some(""), "{text:?}: {lines:?}");
    }
}

#[test]
fn keeps_one_blank_line_after_dividers_headings_and_quotes() {
    let _caps = Capabilities::plain();
    let lines = rendered_plain("hello world\n\n---\n\nagain, hello world", 80);
    assert_eq!(blank_lines_after(&lines, |line| line.contains('─')), Some(1));
    let lines = rendered_plain("# Hello\n\nThis is a paragraph", 80);
    assert_eq!(blank_lines_after(&lines, |line| line.contains("Hello")), Some(1));
    let lines = rendered_plain("hello world\n\n> This is a quote\n\nagain, hello world", 80);
    assert_eq!(blank_lines_after(&lines, |line| line.contains("This is a quote")), Some(1));
}

fn quoted_lines(lines: &[String]) -> Vec<String> {
    lines.iter().map(|line| strip_ansi(line)).filter(|line| line.starts_with("│ ")).collect()
}

#[test]
fn styles_all_lines_of_lazy_and_explicit_multiline_quotes() {
    let _caps = Capabilities::plain();
    for (source, color, code) in [(">Foo\nbar", &[MAGENTA], "\x1b[35m"), (">Foo\n>bar", &[CYAN], "\x1b[36m")] {
        let style = DefaultTextStyle { color: Some(chalk(color)), ..DefaultTextStyle::default() };
        let lines = styled_markdown(source, 0, style).render(80);
        assert_eq!(quoted_lines(&lines).len(), 2, "{lines:?}");
        for needle in ["Foo", "bar"] {
            let line = lines.iter().find(|line| line.contains(needle)).expect("line");
            assert!(line.contains("\x1b[3m"), "{needle} italic: {line:?}");
            // Block quotes use the quote theme and skip the default message color.
            assert!(!line.contains(code), "{needle} colored: {line:?}");
        }
    }
}

#[test]
fn renders_list_content_inside_blockquotes() {
    let _caps = Capabilities::plain();
    let quoted = quoted_lines(&markdown("> 1. bla bla\n> - nested bullet").render(80));
    assert!(quoted.iter().any(|line| line.contains("1. bla bla")), "{quoted:?}");
    assert!(quoted.iter().any(|line| line.contains("• nested bullet")), "{quoted:?}");
}

#[test]
fn wraps_long_blockquote_lines_with_a_border_on_each_line() {
    let _caps = Capabilities::plain();
    let text = "This is a very long blockquote line that should wrap to multiple lines when rendered";
    let lines: Vec<String> =
        rendered_plain(&format!("> {text}"), 30).into_iter().filter(|line| !line.is_empty()).collect();
    assert!(lines.len() > 1);
    assert!(lines.iter().all(|line| line.starts_with("│ ")), "{lines:?}");
    let all = lines.join(" ");
    for needle in ["very long", "blockquote", "multiple"] {
        assert!(all.contains(needle));
    }

    let style = DefaultTextStyle { color: Some(chalk(&[YELLOW])), italic: true, ..DefaultTextStyle::default() };
    let raw = styled_markdown("> This is styled text that is long enough to wrap", 0, style).render(25);
    let lines: Vec<String> = plain(&raw).into_iter().filter(|line| !line.is_empty()).collect();
    assert!(lines.iter().all(|line| line.starts_with("│ ")), "{lines:?}");
    let output = raw.join("\n");
    assert!(output.contains("\x1b[3m") && !output.contains("\x1b[33m"), "{output:?}");
}

// Regression test for https://github.com/earendil-works/pi/issues/11272
#[test]
fn renders_quotes_nested_deeper_than_the_width_allows_without_exploding() {
    let _caps = Capabilities::plain();
    let mut markdown =
        Markdown::new(&format!("{}x", ">".repeat(60)), 1, 0, default_theme(), None, MarkdownOptions::default());
    let lines: Vec<String> = plain(&markdown.render(80)).iter().map(|line| line.trim_end().to_string()).collect();
    assert_eq!(lines.len(), 1, "Expected a single line: {lines:?}");
    assert!(lines[0].ends_with('x'), "Expected content to be kept: {lines:?}");
}

#[test]
fn renders_inline_formatting_inside_blockquotes_and_reapplies_quote_styling() {
    let _caps = Capabilities::plain();
    let lines = markdown("> Quote with **bold** and `code`").render(80);
    assert!(!quoted_lines(&lines).is_empty());
    let all = plain(&lines).join(" ");
    for needle in ["Quote with", "bold", "code"] {
        assert!(all.contains(needle));
    }
    let output = lines.join("\n");
    assert!(output.contains("\x1b[1m") && output.contains("\x1b[33m") && output.contains("\x1b[3m"), "{output:?}");
}

#[test]
fn stabilizes_partial_closing_fence_rendering() {
    let _caps = Capabilities::plain();
    let partial = markdown("```ts\nconst x = 1;\n``").render(80);
    let complete = markdown("```ts\nconst x = 1;\n```").render(80);
    assert_eq!(partial, complete);

    let md_block = rendered_plain("```md\nnot a closing fence:\n``\n```\n\nafter", 80);
    assert!(md_block[0].starts_with("╭─ md "), "{md_block:?}");
    assert!(md_block[1].contains("not a closing fence:"), "{md_block:?}");
    assert!(md_block[2].contains("``"), "{md_block:?}");
    assert!(md_block[3].starts_with('╰'), "{md_block:?}");
    assert_eq!(md_block[4], "", "{md_block:?}");
    assert_eq!(md_block[5], "after", "{md_block:?}");

    for empty_partial in ["```ts\n``", "````\n```", "~~~~~\n~~~~"] {
        let lines = rendered_plain(empty_partial, 80);
        assert_eq!(lines.len(), 3, "{empty_partial:?}: {lines:?}");
        assert!(lines[0].starts_with('╭') && lines[2].starts_with('╰'), "{lines:?}");
    }
}

#[test]
fn renders_compact_headings_without_space_in_bold_and_hierarchy() {
    let _caps = Capabilities::plain();
    let raw = markdown("#assim\n\n##subtitulo\n\n###secao\n\nTexto normal").render(80);
    let visible = plain(&raw);
    assert!(visible.iter().any(|l| l == "assim"), "H1 compact heading failed: {visible:?}");
    assert!(visible.iter().any(|l| l == "subtitulo"), "H2 compact heading failed: {visible:?}");
    assert!(visible.iter().any(|l| l.contains("secao")), "H3 compact heading failed: {visible:?}");

    let h1 = raw.iter().find(|l| strip_ansi(l).trim() == "assim").unwrap();
    let h2 = raw.iter().find(|l| strip_ansi(l).trim() == "subtitulo").unwrap();
    let h3 = raw.iter().find(|l| strip_ansi(l).contains("secao")).unwrap();
    assert!(h1.contains("\x1b[1m") && h1.contains("\x1b[4m"), "H1 must be bold + underlined: {h1:?}");
    assert!(h2.contains("\x1b[1m"), "H2 must be bold: {h2:?}");
    assert!(h3.contains("\x1b[1m"), "H3 must be bold: {h3:?}");
    assert_ne!(h1, h2);
}

#[test]
fn renders_dash_items_with_bullet_and_code_box_with_bg_bold() {
    let _caps = Capabilities::plain();
    let list_lines = rendered_plain("- item um\n  - subitem", 40);
    assert_eq!(list_lines, ["• item um", "    • subitem"]);

    let code_raw = markdown("```rust\nlet x = 42;\n```").render(40);
    assert!(code_raw.len() == 3, "{code_raw:?}");
    let body = &code_raw[1];
    assert!(body.contains("\x1b[48;5;"), "code box must have ANSI background: {body:?}");
    assert!(!body.contains("\x1b[1m"), "code box text should stay regular weight: {body:?}");
    assert_eq!(pi_tui::visible_width(body), 40, "code box line must fill width: {body:?}");
    let plain_body = strip_ansi(body);
    assert!(plain_body.starts_with("│ let x = 42;") && plain_body.ends_with(" │"), "{plain_body:?}");
}

#[test]
fn scales_h1_h2_h3_headings_with_kitty_osc66_and_reserves_companion_rows() {
    let _caps = Capabilities::kitty_text_sizing();
    let doc = "# Main Title\n\n## Section Two\n\n### Subsection Three\n\n#### Deep Heading\n\nBody text.";
    let lines = markdown(doc).render(60);

    // Every emitted line must fit within the requested terminal width.
    for (idx, line) in lines.iter().enumerate() {
        let vw = pi_tui::visible_width(line);
        assert!(vw <= 60, "line {idx} exceeded width 60 (got {vw}): {line:?}");
    }

    let h1_idx = lines.iter().position(|l| pi_tui::strip_terminal_sequences(l).contains("Main Title")).unwrap();
    let h2_idx = lines.iter().position(|l| pi_tui::strip_terminal_sequences(l).contains("Section Two")).unwrap();
    let h3_idx = lines.iter().position(|l| pi_tui::strip_terminal_sequences(l).contains("Subsection Three")).unwrap();
    let h4_idx = lines.iter().position(|l| pi_tui::strip_terminal_sequences(l).contains("Deep Heading")).unwrap();

    // H1 uses s=2 (2.0x), H2 uses s=2:n=3:d=4 (1.5x), H3 uses s=2:n=2:d=3 (1.33x), H4 stays normal.
    assert!(lines[h1_idx].contains("\x1b]66;s=2;"), "H1 missing OSC 66 s=2: {:?}", lines[h1_idx]);
    assert!(lines[h2_idx].contains("\x1b]66;s=2:n=3:d=4:"), "H2 missing OSC 66 1.5x: {:?}", lines[h2_idx]);
    assert!(lines[h3_idx].contains("\x1b]66;s=2:n=2:d=3:"), "H3 missing OSC 66 1.33x: {:?}", lines[h3_idx]);
    assert!(!lines[h4_idx].contains("\x1b]66;"), "H4 should stay normal size: {:?}", lines[h4_idx]);

    // Scaled H3 omits raw `### ` marker clutter.
    assert_eq!(pi_tui::strip_terminal_sequences(&lines[h3_idx]).trim(), "Subsection Three");

    // Each 2-row scaled heading is followed immediately by a blank companion row.
    assert_eq!(lines[h1_idx + 1], "", "H1 companion row must be empty");
    assert_eq!(lines[h2_idx + 1], "", "H2 companion row must be empty");
    assert_eq!(lines[h3_idx + 1], "", "H3 companion row must be empty");

    // Wrapping long scaled headings never overflows narrow widths.
    let long_h3 = "### Um título de seção bem longo com `codigo_inline` e **negrito** para testar quebra";
    for width in [12, 20, 32, 48, 80] {
        let rendered = markdown(long_h3).render(width);
        for (idx, line) in rendered.iter().enumerate() {
            let vw = pi_tui::visible_width(line);
            assert!(vw <= width, "width={width} line {idx} exceeded width (got {vw}): {line:?}");
        }
    }
}

#[test]
fn main_screen_and_alt_screen_never_erase_scaled_heading_companion_row() {
    use std::cell::RefCell;
    use std::rc::Rc;

    use pi_tui::testing::VirtualTerminal;
    use pi_tui::{Tui, TuiAltScreenOptions, TuiOptions, TuiStopOptions};

    let _caps = Capabilities::kitty_text_sizing();

    // Main-screen differential render: updating the heading must pre-clear both rows before
    // emitting OSC 66 and never send `\x1b[2K` on row R+1 after the OSC 66 sequence.
    let terminal = VirtualTerminal::shared(60, 12);
    let tui = Tui::new_main_screen(terminal.clone(), TuiOptions::default());
    let md = Rc::new(RefCell::new(markdown("### First\n\nBody")));
    tui.add_child(md.clone());
    tui.start();
    tui.render_now(false).expect("initial render");

    let initial_raw = terminal.borrow().writes();
    assert!(initial_raw.contains("\x1b]66;s=2:n=2:d=3:"), "initial main-screen missing OSC 66: {initial_raw:?}");
    let after_osc = initial_raw.rsplit("\x1b]66;").next().unwrap();
    let after_bel = after_osc.split_once('\x07').unwrap().1;
    // After the OSC 66 heading finishes, the next cursor step must move down (\x1b[1B) past the
    // companion row rather than erasing it with \x1b[2K.
    assert!(after_bel.contains("\x1b[1B"), "expected cursor advance past companion row: {after_bel:?}");

    md.borrow_mut().set_text("### Updated Heading\n\nBody");
    tui.render_now(false).expect("diff render");
    let full_raw = terminal.borrow().writes();
    let diff_raw = &full_raw[initial_raw.len()..];
    assert!(diff_raw.contains("\x1b]66;s=2:n=2:d=3:"), "diff render missing OSC 66: {diff_raw:?}");
    let after_diff_osc = diff_raw.rsplit("\x1b]66;").next().unwrap().split_once('\x07').unwrap().1;
    let before_body = after_diff_osc.split("Body").next().unwrap_or(after_diff_osc);
    assert!(before_body.contains("\x1b[1B"), "diff render must skip companion row after OSC 66: {before_body:?}");
    tui.stop(TuiStopOptions::default());

    // Alt-screen render: pre-clears row 1 and row 2 before writing OSC 66 on row 1.
    let alt_terminal = VirtualTerminal::shared(60, 12);
    let alt_tui = Tui::new_alt_screen(alt_terminal.clone(), TuiOptions::default(), TuiAltScreenOptions::default());
    alt_tui.add_child(Rc::new(RefCell::new(markdown("### Alt Heading\n\nParagraph"))));
    alt_tui.start();
    alt_tui.render_now(false).expect("alt render");
    let alt_raw = alt_terminal.borrow().writes();
    let osc_pos = alt_raw.find("\x1b]66;s=2:n=2:d=3:").expect("alt render missing OSC 66");
    let after_alt_osc = &alt_raw[osc_pos..];
    // Row 2 (\x1b[2;1H\x1b[2K) must NOT be cleared after the OSC 66 heading on row 1!
    assert!(
        !after_alt_osc.contains("\x1b[2;1H\x1b[2K"),
        "alt render erased companion row 2 after drawing OSC 66 on row 1: {after_alt_osc:?}"
    );
    alt_tui.stop(TuiStopOptions::default());
}

#[test]
fn preserves_hash_lines_inside_fenced_code_blocks_and_never_exceeds_width() {
    let _caps = Capabilities::plain();
    let doc = "#titulo\n\n- item longo que precisa quebrar linha corretamente\n  - subitem\n\n```python\n#comentario\n##outro\nvery_long_identifier_without_spaces_1234567890_abcdef\n```\n\n~~~sh\n#kept_tilde\n~~~";
    let plain_80 = rendered_plain(doc, 80).join("\n");
    assert!(plain_80.contains("#comentario"), "hash inside ``` must not be transformed: {plain_80}");
    assert!(plain_80.contains("##outro"), "double hash inside ``` must not be transformed: {plain_80}");
    assert!(plain_80.contains("#kept_tilde"), "hash inside ~~~ must not be transformed: {plain_80}");

    for width in [4, 10, 20, 40, 80] {
        let rendered = markdown(doc).render(width);
        for (idx, line) in rendered.iter().enumerate() {
            let vw = pi_tui::visible_width(line);
            assert!(vw <= width, "line {idx} exceeded width {width} (got {vw}): {line:?}");
        }
    }
}
