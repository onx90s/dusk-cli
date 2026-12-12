//! [`Markdown`]: renders Markdown (GFM tables, task lists, code blocks, links, block quotes, and
//! LaTeX math) as styled terminal lines. Parsing follows `marked` 18 like upstream.

mod block;
mod inline;
mod latex_ext;
mod lexer;
mod list;
mod render;
mod rules;
mod skin;
mod table;
mod token;

use std::borrow::Cow;
use std::rc::Rc;

use crate::component::Component;
use crate::components::scroll_view::StyleFn;
use crate::line_chunks::LineChunks;
use crate::terminal_image::is_image_line;
use crate::text_sizing::{is_scaled_text_line, scaled_text_rows};
use crate::utils::{apply_background_to_line, flatten_lines, js_trim, visible_width, wrap_text_with_ansi};
use token::Token;

/// Syntax highlighting hook: code and optional language to styled lines.
pub type HighlightCodeFn = Rc<dyn Fn(&str, Option<&str>) -> Vec<String>>;

/// Source transform hook: Markdown and the exact width available for content to new Markdown.
pub type MarkdownTransformFn = Rc<dyn Fn(&str, usize) -> String>;

/// Styling of Markdown elements. Each function wraps text in ANSI codes.
#[derive(Clone)]
pub struct MarkdownTheme {
    pub heading: StyleFn,
    pub link: StyleFn,
    pub link_url: StyleFn,
    pub code: StyleFn,
    pub code_block: StyleFn,
    pub code_block_border: StyleFn,
    pub quote: StyleFn,
    pub quote_border: StyleFn,
    pub hr: StyleFn,
    pub list_bullet: StyleFn,
    pub bold: StyleFn,
    /// Styles words that ask for attention in prose: keywords such as "atenção" or "warning", and
    /// CamelCase identifiers. `None` leaves prose untouched.
    pub attention: Option<StyleFn>,
    pub italic: StyleFn,
    pub strikethrough: StyleFn,
    pub underline: StyleFn,
    /// Highlights code blocks. Without it, each line is styled with `code_block`.
    pub highlight_code: Option<HighlightCodeFn>,
    /// Prefix of each rendered code block line (default two spaces).
    pub code_block_indent: Option<String>,
}

/// Text styling applied to all Markdown content unless formatting overrides it.
#[derive(Clone, Default)]
pub struct DefaultTextStyle {
    pub color: Option<StyleFn>,
    /// Background of whole lines, applied after padding.
    pub bg_color: Option<StyleFn>,
    pub bold: bool,
    pub italic: bool,
    pub strikethrough: bool,
    pub underline: bool,
}

/// Options of [`Markdown`].
#[derive(Clone)]
pub struct MarkdownOptions {
    /// Keep source list markers instead of normalizing them.
    pub preserve_ordered_list_markers: bool,
    /// Keep source backslash escapes instead of normalizing escaped punctuation.
    pub preserve_backslash_escapes: bool,
    /// Transforms the source before parsing, for extension Markdown transformers.
    pub transform: Option<MarkdownTransformFn>,
    /// Render supported LaTeX math as Unicode text (default true).
    pub render_latex: bool,
}

impl Default for MarkdownOptions {
    fn default() -> Self {
        Self {
            preserve_ordered_list_markers: false,
            preserve_backslash_escapes: false,
            transform: None,
            render_latex: true,
        }
    }
}

/// Markdown text with padding (upstream `Markdown`).
pub struct Markdown {
    text: String,
    padding_x: usize,
    padding_y: usize,
    default_text_style: Option<DefaultTextStyle>,
    theme: MarkdownTheme,
    options: MarkdownOptions,
    default_style_prefix: Option<String>,
    /// Rendered lines and their width. `set_text` and `invalidate` clear it.
    cache: Option<(usize, Rc<Vec<String>>)>,
    /// Tokens depend only on the source, so they survive theme and width invalidation.
    cached_tokens: Option<(String, Rc<Vec<Token>>)>,
}

/// Trims a streamed partial closing fence so code blocks do not shrink when it completes.
fn trim_partial_closing_fences(tokens: &mut [Token]) {
    match tokens.last_mut() {
        Some(Token::List(list)) => {
            if let Some(item) = list.items.last_mut() {
                trim_partial_closing_fences(&mut item.tokens);
            }
        }
        Some(Token::Blockquote { tokens, .. }) => trim_partial_closing_fences(tokens),
        Some(Token::Code { raw, text, .. }) => {
            let marker_char = match raw.chars().next() {
                Some(c @ ('`' | '~')) => c,
                _ => return,
            };
            let marker_len = raw.chars().take_while(|c| *c == marker_char).count();
            let last_line = raw.rsplit('\n').next().unwrap_or("");
            if marker_len < 3
                || last_line.is_empty()
                || last_line.len() >= marker_len
                || last_line.chars().any(|c| c != marker_char)
            {
                return;
            }
            let kept = text.len().saturating_sub(last_line.len());
            let kept = &text[..block::floor_boundary(text, kept)];
            *text = kept.strip_suffix('\n').unwrap_or(kept).to_string();
        }
        _ => {}
    }
}

impl Markdown {
    pub fn new(
        text: &str,
        padding_x: usize,
        padding_y: usize,
        theme: MarkdownTheme,
        default_text_style: Option<DefaultTextStyle>,
        options: MarkdownOptions,
    ) -> Self {
        Self {
            text: text.to_string(),
            padding_x,
            padding_y,
            default_text_style,
            theme,
            options,
            default_style_prefix: None,
            cache: None,
            cached_tokens: None,
        }
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn set_text(&mut self, text: &str) {
        self.text = text.to_string();
        self.cache = None;
        if self.text.is_empty() {
            self.cached_tokens = None;
        }
    }

    /// Release the cached Markdown AST and normalized source copy while keeping rendered lines.
    pub fn release_parse_cache(&mut self) {
        self.cached_tokens = None;
    }

    fn tokens_for(cached_tokens: &mut Option<(String, Rc<Vec<Token>>)>, source: &str) -> Rc<Vec<Token>> {
        if let Some((cached_source, tokens)) = cached_tokens
            && cached_source == source
        {
            return tokens.clone();
        }
        let mut tokens = lexer::lex(source);
        trim_partial_closing_fences(&mut tokens);
        let tokens = Rc::new(tokens);
        *cached_tokens = Some((source.to_string(), tokens.clone()));
        tokens
    }

    fn pad_line(&self, line: &str, width: usize) -> String {
        match self.default_text_style.as_ref().and_then(|style| style.bg_color.as_ref()) {
            Some(bg) => apply_background_to_line(line, width, bg.as_ref()),
            None => format!("{line}{}", " ".repeat(width.saturating_sub(visible_width(line)))),
        }
    }
}

impl Component for Markdown {
    fn render(&mut self, width: usize) -> Vec<String> {
        self.render_shared(width).as_ref().clone()
    }

    fn render_chunks(&mut self, width: usize, out: &mut LineChunks) {
        out.push(self.render_shared(width));
    }

    fn invalidate(&mut self) {
        self.cache = None;
    }

    fn trim_memory(&mut self) {
        self.release_parse_cache();
    }
}

impl Markdown {
    /// The rendered lines, shared with the cache.
    fn render_shared(&mut self, width: usize) -> Rc<Vec<String>> {
        if let Some((cached_width, lines)) = &self.cache
            && *cached_width == width
        {
            return lines.clone();
        }

        let padding_x = self.padding_x.min(width.saturating_sub(1) / 2);
        let content_width = width.saturating_sub(padding_x * 2).max(1);
        let text: Cow<'_, str> = match &self.options.transform {
            Some(transform) => Cow::Owned(transform(&self.text, content_width)),
            None => Cow::Borrowed(&self.text),
        };
        if js_trim(&text).is_empty() {
            let lines = Rc::new(Vec::new());
            self.cache = Some((width, lines.clone()));
            return lines;
        }

        let normalized: Cow<'_, str> = if text.contains('\t') { Cow::Owned(text.replace('\t', "   ")) } else { text };
        let normalized = skin::normalize_compact_headings(&normalized);
        let tokens = Self::tokens_for(&mut self.cached_tokens, &normalized);
        let mut rendered_lines: Vec<String> = Vec::new();
        for (index, token) in tokens.iter().enumerate() {
            let next = tokens.get(index + 1).map(Token::kind);
            if matches!(token, Token::Heading { .. }) && rendered_lines.last().is_some_and(|line| !line.is_empty()) {
                rendered_lines.push(String::new());
            }
            rendered_lines.extend(self.render_token(token, content_width, next, None));
        }

        let mut wrapped_lines = Vec::new();
        let mut companion_remaining = 0usize;
        for line in rendered_lines {
            if companion_remaining > 0 && line.is_empty() {
                wrapped_lines.push(String::new());
                companion_remaining -= 1;
            } else if is_image_line(&line) {
                companion_remaining = 0;
                wrapped_lines.push(line);
            } else if is_scaled_text_line(&line) {
                companion_remaining = scaled_text_rows(&line).saturating_sub(1);
                wrapped_lines.push(line);
            } else {
                companion_remaining = 0;
                wrapped_lines.extend(wrap_text_with_ansi(&line, content_width));
            }
        }

        let margin = " ".repeat(padding_x);
        let mut pad_companion_remaining = 0usize;
        let content_lines: Vec<String> = wrapped_lines
            .into_iter()
            .map(|line| {
                if pad_companion_remaining > 0 && line.is_empty() {
                    pad_companion_remaining -= 1;
                    String::new()
                } else if is_image_line(&line) {
                    pad_companion_remaining = 0;
                    line
                } else if is_scaled_text_line(&line) {
                    pad_companion_remaining = scaled_text_rows(&line).saturating_sub(1);
                    if padding_x > 0 && visible_width(&line) + padding_x <= width {
                        format!("{margin}{line}")
                    } else {
                        line
                    }
                } else {
                    pad_companion_remaining = 0;
                    self.pad_line(&format!("{margin}{line}{margin}"), width)
                }
            })
            .collect();
        let empty_line = self.pad_line(&" ".repeat(width), width);
        let mut result = vec![empty_line.clone(); self.padding_y];
        result.extend(content_lines);
        result.extend(std::iter::repeat_n(empty_line, self.padding_y));
        flatten_lines(&mut result);
        let lines = Rc::new(result);
        self.cache = Some((width, lines.clone()));
        if lines.is_empty() { Rc::new(vec![String::new()]) } else { lines }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plain_theme() -> MarkdownTheme {
        let id: StyleFn = Rc::new(|s: &str| s.to_string());
        MarkdownTheme {
            heading: id.clone(),
            link: id.clone(),
            link_url: id.clone(),
            code: id.clone(),
            code_block: id.clone(),
            code_block_border: id.clone(),
            quote: id.clone(),
            quote_border: id.clone(),
            hr: id.clone(),
            list_bullet: id.clone(),
            bold: id.clone(),
            attention: None,
            italic: id.clone(),
            strikethrough: id.clone(),
            underline: id,
            highlight_code: None,
            code_block_indent: None,
        }
    }

    #[test]
    fn trim_memory_releases_parse_cache_but_keeps_rendered_lines() {
        let mut md = Markdown::new("# Hello\n\nSome **markdown** text.", 0, 0, plain_theme(), None, Default::default());
        let first = md.render_shared(40);
        assert!(md.cached_tokens.is_some());
        assert!(md.cache.is_some());

        md.trim_memory();
        assert!(md.cached_tokens.is_none());
        let second = md.render_shared(40);
        assert!(Rc::ptr_eq(&first, &second), "rendered line cache should stay hot after trim_memory");
        assert!(md.cached_tokens.is_none(), "cache hit should not re-lex tokens");
    }

    #[test]
    fn narrow_widths_never_exceed_target_width() {
        let sample = "\
# Heading One
## Heading Two

- item with a verylongwordandmoretext
- [https://example.com/a/very/long/path/that/must/wrap](https://example.com/a/very/long/path/that/must/wrap)

> blockquote with nested content and a link https://example.com/blockquote/link

```rust
fn main() {
    println!(\"hello world\");
}
```
";
        for width in 1..=10 {
            for padding_x in [0, 1, 3] {
                let mut md = Markdown::new(sample, padding_x, 0, plain_theme(), None, Default::default());
                let lines = md.render(width);
                assert!(!lines.is_empty(), "width={width} padding_x={padding_x} rendered empty");
                for (idx, line) in lines.iter().enumerate() {
                    let vw = visible_width(line);
                    assert!(
                        vw <= width,
                        "width={width} padding_x={padding_x} line {idx} exceeded width (got {vw}): {line:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn headings_and_code_blocks_avoid_full_sgr_reset() {
        let sample = "# Title\n\n## Subtitle\n\n### Section\n\n#### Deep\n\n#compact\n\n```rust\nlet x = 1;\n```\n";
        let mut md = Markdown::new(sample, 0, 0, plain_theme(), None, Default::default());
        let lines = md.render(40);
        for line in &lines {
            assert!(!line.contains("\x1b[0m"), "unexpected full SGR reset in line: {line:?}");
        }
        assert!(lines.iter().any(|l| l.contains("compact") && !l.contains("#compact")));
    }
}
