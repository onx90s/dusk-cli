//! Renderers for file listings, web searches, and fetched pages.

use std::rc::Rc;

use pi_tui::terminal_image::{get_capabilities, hyperlink};
use pi_tui::utils::{truncate_to_width_with, wrap_text_with_ansi};
use pi_tui::{Component, ComponentRef, Loader, component};
use reqwest::Url;
use serde_json::Value;

use super::{
    ToolRenderContext, ToolRenderer, ToolResultView, get_text_output, invalid_arg_text, more_lines_hint,
    render_tool_path, shorten_path, str_arg, text,
};
use crate::agent_session::bash::{sanitize_binary_output, strip_ansi};
use crate::interactive::activity::ActivityMotion;
use crate::interactive_components::key_hint;
use crate::theme::{ThemeColor, theme};
use crate::tools::truncate::{DEFAULT_MAX_BYTES, format_size};

pub struct GrepRenderer;
pub struct FindRenderer;
pub struct LsRenderer;

fn limit_arg(args: &Value) -> Option<String> {
    match args.get("limit") {
        None | Some(Value::Null) => None,
        Some(Value::Number(number)) => Some(number.to_string()),
        Some(other) => Some(other.to_string()),
    }
}

fn search_path(args: &Value) -> String {
    match str_arg(args, "path") {
        None => invalid_arg_text(),
        Some(path) => shorten_path(if path.is_empty() { "." } else { &path }),
    }
}

/// Output lines cut to `collapsed_lines` unless expanded, then a truncation warning.
fn format_listing(
    result: &ToolResultView,
    context: &ToolRenderContext<'_>,
    collapsed_lines: usize,
    limit_key: &str,
    limit_label: &str,
    extra: &[(&str, &str)],
) -> String {
    let theme = theme();
    let output = get_text_output(result, context.show_images).trim().to_string();
    let mut text = String::new();
    if !output.is_empty() {
        let lines: Vec<&str> = output.split('\n').collect();
        let max = if context.expanded { lines.len() } else { collapsed_lines };
        let shown: Vec<String> = lines.iter().take(max).map(|line| theme.fg(ThemeColor::ToolOutput, line)).collect();
        text.push_str(&format!("\n{}", shown.join("\n")));
        if lines.len() > max {
            text.push_str(&more_lines_hint(lines.len() - max, ""));
        }
    }
    let limit = result.detail(limit_key).filter(|value| !value.is_null() && *value != &Value::Bool(false));
    let truncation = result.detail("truncation");
    let truncated = truncation.and_then(|t| t.get("truncated")).and_then(Value::as_bool) == Some(true);
    let flags: Vec<&str> = extra
        .iter()
        .filter(|(key, _)| result.detail(key).and_then(Value::as_bool) == Some(true))
        .map(|(_, label)| *label)
        .collect();
    if limit.is_some() || truncated || !flags.is_empty() {
        let mut warnings = Vec::new();
        if let Some(limit) = limit {
            warnings.push(format!("{limit} {limit_label} limit"));
        }
        if truncated {
            let max = truncation.and_then(|t| t.get("maxBytes")).and_then(Value::as_u64);
            warnings.push(format!("{} limit", format_size(max.map_or(DEFAULT_MAX_BYTES, |bytes| bytes as usize))));
        }
        warnings.extend(flags.iter().map(|flag| flag.to_string()));
        text.push_str(&format!(
            "\n{}",
            theme.fg(ThemeColor::Warning, &format!("[Truncated: {}]", warnings.join(", ")))
        ));
    }
    text
}

impl ToolRenderer for GrepRenderer {
    fn render_call(&self, context: &mut ToolRenderContext<'_>) -> ComponentRef {
        let theme = theme();
        let args = context.args;
        let pattern = match str_arg(args, "pattern") {
            None => invalid_arg_text(),
            Some(pattern) => theme.fg(ThemeColor::Accent, &format!("/{pattern}/")),
        };
        let mut line = theme.fg(ThemeColor::ToolTitle, &theme.bold("grep"))
            + " "
            + &pattern
            + &theme.fg(ThemeColor::ToolOutput, &format!(" in {}", search_path(args)));
        if let Some(glob) = str_arg(args, "glob").filter(|glob| !glob.is_empty()) {
            line.push_str(&theme.fg(ThemeColor::ToolOutput, &format!(" ({glob})")));
        }
        if let Some(limit) = limit_arg(args) {
            line.push_str(&theme.fg(ThemeColor::ToolOutput, &format!(" limit {limit}")));
        }
        text(&line)
    }

    fn render_result(&self, result: &ToolResultView, context: &mut ToolRenderContext<'_>) -> Option<ComponentRef> {
        let lines_truncated = [("linesTruncated", "some lines truncated")];
        Some(text(&format_listing(result, context, 15, "matchLimitReached", "matches", &lines_truncated)))
    }
}

impl ToolRenderer for FindRenderer {
    fn render_call(&self, context: &mut ToolRenderContext<'_>) -> ComponentRef {
        let theme = theme();
        let args = context.args;
        let pattern = match str_arg(args, "pattern") {
            None => invalid_arg_text(),
            Some(pattern) => theme.fg(ThemeColor::Accent, &pattern),
        };
        let mut line = theme.fg(ThemeColor::ToolTitle, &theme.bold("find"))
            + " "
            + &pattern
            + &theme.fg(ThemeColor::ToolOutput, &format!(" in {}", search_path(args)));
        if let Some(limit) = limit_arg(args) {
            line.push_str(&theme.fg(ThemeColor::ToolOutput, &format!(" (limit {limit})")));
        }
        text(&line)
    }

    fn render_result(&self, result: &ToolResultView, context: &mut ToolRenderContext<'_>) -> Option<ComponentRef> {
        Some(text(&format_listing(result, context, 20, "resultLimitReached", "results", &[])))
    }
}

impl ToolRenderer for LsRenderer {
    fn render_call(&self, context: &mut ToolRenderContext<'_>) -> ComponentRef {
        let theme = theme();
        let path = render_tool_path(str_arg(context.args, "path").as_deref(), context.cwd, Some("."));
        let mut line = format!("{} {path}", theme.fg(ThemeColor::ToolTitle, &theme.bold("ls")));
        if let Some(limit) = limit_arg(context.args) {
            line.push_str(&theme.fg(ThemeColor::ToolOutput, &format!(" (limit {limit})")));
        }
        text(&line)
    }

    fn render_result(&self, result: &ToolResultView, context: &mut ToolRenderContext<'_>) -> Option<ComponentRef> {
        Some(text(&format_listing(result, context, 20, "entryLimitReached", "entries", &[])))
    }
}

// --------------------------------------------------------------------------------------
// web_search / open_page: the native web tools
// --------------------------------------------------------------------------------------

pub struct WebSearchRenderer;
pub struct OpenPageRenderer;

fn web_url(url: &str) -> Option<Url> {
    let url = Url::parse(url).ok()?;
    (matches!(url.scheme(), "http" | "https") && url.host_str().is_some()).then_some(url)
}

fn one_line(text: &str) -> String {
    sanitize_binary_output(&strip_ansi(text)).split_whitespace().collect::<Vec<_>>().join(" ")
}

struct WebCall {
    title: String,
    target: String,
    animation: Option<Rc<Loader>>,
    marker: &'static str,
    color: ThemeColor,
}

impl Component for WebCall {
    fn render(&mut self, width: usize) -> Vec<String> {
        let marker = self
            .animation
            .as_ref()
            .map_or_else(|| theme().fg(self.color, self.marker), |animation| animation.rendered_indicator());
        let title = if marker.is_empty() { self.title.clone() } else { format!("{marker} {}", self.title) };
        vec![truncate_to_width_with(&title, width, "…", false), truncate_to_width_with(&self.target, width, "…", false)]
    }

    fn invalidate(&mut self) {}
}

fn web_call(
    context: &mut ToolRenderContext<'_>,
    title: &str,
    target: String,
    running: &str,
    motion: ActivityMotion,
) -> ComponentRef {
    let pending = context.execution_started && context.is_partial && !context.is_error;
    let animation = context.state.get_or_default::<Option<Rc<Loader>>>();
    if !pending {
        *animation = None;
    } else if let Some(tui) = context.tui {
        animation.get_or_insert_with(|| {
            Rc::new(Loader::new(
                Some(tui),
                Rc::new(str::to_owned),
                Rc::new(str::to_owned),
                "",
                Some(motion.indicator(ThemeColor::Accent)),
            ))
        });
    }
    let (marker, color, status) = if context.is_error {
        ("×", ThemeColor::Error, "Failed".to_string())
    } else if pending {
        (Loader::default_first_frame(), ThemeColor::Accent, running.to_string())
    } else if !context.is_partial {
        let status = context
            .duration_ms
            .map_or_else(|| "Done".to_string(), |ms| format!("done in {}", super::timer::format_tool_duration(ms)));
        ("✓", ThemeColor::Success, status)
    } else {
        ("", ThemeColor::Muted, String::new())
    };
    let theme = theme();
    let mut title = theme.fg(ThemeColor::ToolTitle, &theme.bold(title));
    if !status.is_empty() {
        title.push_str(&theme.fg(ThemeColor::Muted, &format!(" · {status}")));
    }
    component(WebCall { title, target, animation: animation.clone(), marker, color })
}

/// The first `max` lines of a result, collapsed unless expanded, with the overflow hint.
fn preview_lines(output: &str, expanded: bool, max: usize) -> String {
    let theme = theme();
    let output = output.trim();
    if output.is_empty() {
        return String::new();
    }
    let lines: Vec<&str> = output.split('\n').collect();
    let shown = if expanded { lines.len() } else { max };
    let body: Vec<String> = lines.iter().take(shown).map(|line| theme.fg(ThemeColor::ToolOutput, line)).collect();
    let mut text = format!("\n{}", body.join("\n"));
    if lines.len() > shown {
        text.push_str(&more_lines_hint(lines.len() - shown, ""));
    }
    text
}

struct WebHit {
    title: String,
    url: Url,
    snippet: String,
}

struct WebResults {
    hits: Vec<WebHit>,
    count: usize,
    engine: &'static str,
    fallback_reason: Option<String>,
    project_version: Option<String>,
    effective_query: Option<String>,
    research_coverage: Option<(u64, u64, usize)>,
    expanded: bool,
    cache: Option<(usize, Vec<String>)>,
}

impl WebResults {
    fn new(hits: Vec<WebHit>, count: usize, result: &ToolResultView, expanded: bool) -> Self {
        let engine = match result.detail("engine").and_then(Value::as_str) {
            Some("obscura") => "Obscura",
            Some("duckduckgo") => "DuckDuckGo",
            Some("bing") => "Bing",
            Some("brave") => "Brave",
            Some("exa") => "Exa",
            Some("perplexity") => "Perplexity",
            Some("tavily") => "Tavily",
            Some("searxng") => "SearXNG",
            Some("multiple") => "Multiple engines",
            _ => "",
        };
        let detail = |key| result.detail(key).and_then(Value::as_str).map(one_line).filter(|text| !text.is_empty());
        let effective_query = detail("searchQuery")
            .filter(|query| Some(query.as_str()) != result.detail("query").and_then(Value::as_str));
        let research_coverage = result.detail("coverage").and_then(|coverage| {
            let completed = coverage.get("completed")?.as_u64()?;
            let planned = coverage.get("planned")?.as_u64()?;
            let sources = result.detail("sources").and_then(Value::as_array).map_or(0, Vec::len);
            Some((completed, planned, sources))
        });
        Self {
            hits,
            count,
            engine,
            fallback_reason: detail("fallbackReason"),
            project_version: detail("projectVersion"),
            effective_query,
            research_coverage,
            expanded,
            cache: None,
        }
    }

    fn from_structured(result: &ToolResultView, expanded: bool) -> Option<Self> {
        let entries = result.detail("results")?.as_array()?;
        let hits: Vec<_> = entries
            .iter()
            .filter_map(|hit| {
                let title = one_line(hit.get("title")?.as_str()?);
                let url = web_url(hit.get("url")?.as_str()?)?;
                let snippet = hit.get("snippet").and_then(Value::as_str).map_or_else(String::new, one_line);
                (!title.is_empty()).then_some(WebHit { title, url, snippet })
            })
            .collect();
        let count = result
            .detail("resultCount")
            .and_then(Value::as_u64)
            .and_then(|count| usize::try_from(count).ok())
            .unwrap_or(hits.len());
        (entries.is_empty() || !hits.is_empty()).then(|| Self::new(hits, count, result, expanded))
    }

    /// Older sessions stored only the numbered text list.
    fn from_output(output: &str, result: &ToolResultView, expanded: bool) -> Option<Self> {
        let count = usize::try_from(result.detail("resultCount")?.as_u64()?).ok()?;
        let mut hits = Vec::new();
        for block in output.trim().split("\n\n") {
            if block.starts_with("[truncated at ") {
                break;
            }
            let mut lines = block.lines();
            let (index, title) = lines.next()?.split_once(". ")?;
            if index.parse::<usize>().ok()? != hits.len() + 1 {
                return None;
            }
            let url = web_url(lines.next()?.trim())?;
            let snippet = lines.map(str::trim).filter(|line| !line.is_empty()).collect::<Vec<_>>().join(" ");
            hits.push(WebHit { title: one_line(title), url, snippet: one_line(&snippet) });
        }
        (!hits.is_empty() && hits.len() <= count).then(|| Self::new(hits, count, result, expanded))
    }

    fn lines(&self, width: usize) -> Vec<String> {
        let theme = theme();
        let limit = if self.expanded { self.hits.len() } else { 3 };
        let noun = if self.count == 1 { "result" } else { "results" };
        let mut summary = if self.count == 0 { "No results".into() } else { format!("{} {noun}", self.count) };
        if !self.engine.is_empty() {
            summary.push_str(&format!(" · {}", self.engine));
        }
        if let Some(version) = &self.project_version {
            summary.push_str(&format!(" · Version {version}"));
        }
        let clip = |line: &str| truncate_to_width_with(line, width, "…", false);
        let mut lines = vec![String::new(), clip(&theme.fg(ThemeColor::Muted, &summary))];
        if let Some((completed, planned, sources)) = self.research_coverage {
            let excerpt = if sources == 1 { "source excerpt" } else { "source excerpts" };
            let coverage = format!("{completed}/{planned} searches · {sources} {excerpt}");
            let color = if completed < planned || sources == 0 { ThemeColor::Warning } else { ThemeColor::Muted };
            lines.push(clip(&theme.fg(color, &coverage)));
        }
        if let Some(reason) = &self.fallback_reason {
            lines.push(clip(&theme.fg(ThemeColor::Warning, &format!("Fallback · {reason}"))));
        }
        if self.expanded
            && let Some(query) = &self.effective_query
        {
            lines.extend(wrap_text_with_ansi(&theme.fg(ThemeColor::Muted, &format!("Search · {query}")), width));
        }
        let hyperlinks = get_capabilities().hyperlinks;
        for (index, hit) in self.hits.iter().take(limit).enumerate() {
            let rank = theme.fg(ThemeColor::Accent, &format!("{:>2}. ", index + 1));
            let title = theme.fg(ThemeColor::ToolTitle, &theme.bold(&hit.title));
            if self.expanded {
                lines.extend(wrap_text_with_ansi(&format!("{rank}{title}"), width));
            } else {
                lines.push(clip(&format!("{rank}{title}")));
            }
            let host = hit.url.host_str().unwrap_or_default().trim_start_matches("www.");
            let visible_url = if self.expanded { hit.url.as_str() } else { host };
            let visible_url = theme.fg(ThemeColor::Accent, visible_url);
            let link = if hyperlinks { hyperlink(&visible_url, hit.url.as_str()) } else { visible_url };
            if self.expanded {
                lines.extend(wrap_text_with_ansi(&format!("    {link}"), width));
            } else {
                lines.push(clip(&format!("    {link}")));
            }
            if !hit.snippet.is_empty() {
                let snippet = theme.fg(ThemeColor::ToolOutput, &format!("    {}", hit.snippet));
                if self.expanded {
                    lines.extend(wrap_text_with_ansi(&snippet, width));
                } else {
                    lines.push(clip(&snippet));
                }
            }
        }
        if self.hits.len() > limit {
            let remaining = self.hits.len() - limit;
            let noun = if remaining == 1 { "result" } else { "results" };
            let hint = key_hint("app.tools.expand", "to show all");
            lines.push(clip(&theme.fg(ThemeColor::Muted, &format!("    +{remaining} {noun} · {hint}"))));
        }
        if self.count > self.hits.len() {
            lines.push(clip(&theme.fg(ThemeColor::Warning, "    Search output was truncated.")));
        }
        lines
    }
}

impl Component for WebResults {
    fn render(&mut self, width: usize) -> Vec<String> {
        if width == 0 {
            return Vec::new();
        }
        if let Some((cached_width, lines)) = &self.cache
            && *cached_width == width
        {
            return lines.clone();
        }
        let lines = self.lines(width);
        self.cache = Some((width, lines.clone()));
        lines
    }

    fn invalidate(&mut self) {
        self.cache = None;
    }
}

impl ToolRenderer for WebSearchRenderer {
    fn render_call(&self, context: &mut ToolRenderContext<'_>) -> ComponentRef {
        let theme = theme();
        let query = match str_arg(context.args, "query").map(|query| one_line(&query)).filter(|query| !query.is_empty())
        {
            Some(query) => theme.fg(ThemeColor::Accent, &format!("\"{query}\"")),
            None => invalid_arg_text(),
        };
        web_call(context, "Web search", query, "Searching the web…", ActivityMotion::Search)
    }

    fn render_result(&self, result: &ToolResultView, context: &mut ToolRenderContext<'_>) -> Option<ComponentRef> {
        if !result.is_error
            && let Some(results) = WebResults::from_structured(result, context.expanded)
        {
            return Some(component(results));
        }
        let output = get_text_output(result, context.show_images);
        if !result.is_error
            && let Some(results) = WebResults::from_output(&output, result, context.expanded)
        {
            return Some(component(results));
        }
        Some(text(&preview_lines(&output, context.expanded, 12)))
    }
}

impl ToolRenderer for OpenPageRenderer {
    fn render_call(&self, context: &mut ToolRenderContext<'_>) -> ComponentRef {
        let theme = theme();
        let target = str_arg(context.args, "url").map(|url| one_line(&url)).filter(|url| !url.is_empty());
        let target = target.map_or_else(invalid_arg_text, |raw| {
            let label = web_url(&raw)
                .map_or_else(|| raw.clone(), |url| format!("{}{}", url.host_str().unwrap_or_default(), url.path()));
            theme.fg(ThemeColor::Accent, &label)
        });
        web_call(context, "Open page", target, "Reading the page…", ActivityMotion::Read)
    }

    fn render_result(&self, result: &ToolResultView, context: &mut ToolRenderContext<'_>) -> Option<ComponentRef> {
        let output = get_text_output(result, context.show_images);
        let body = preview_lines(&output, context.expanded, 15);
        let title = result.detail("title").and_then(Value::as_str).map(one_line);
        let section = result.detail("section").and_then(Value::as_str).map(one_line);
        let label = match (title, section) {
            (Some(title), Some(section)) if title != section => format!("{title} · {section}"),
            (Some(title), _) | (_, Some(title)) => title,
            _ => return Some(text(&body)),
        };
        Some(text(&format!("\n{}{body}", theme().fg(ThemeColor::Muted, &label))))
    }
}
