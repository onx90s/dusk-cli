//! Renderers of the built-in extension tools: MCP tools (upstream `extensions/mcp/tools.ts`) and
//! codemode (upstream `extensions/codemode/renderer.ts`).

use std::rc::Rc;

use pi_codemode::{CodemodeNestedCall, CodemodeNestedCallStatus};
use pi_tui::{Component, ComponentRef, Container, Loader, Spacer, Tui, component};
use serde_json::Value;

use super::timer::format_tool_duration;
use super::{
    ToolRenderContext, ToolRenderer, ToolResultView, format_tool_call_with_args, get_text_output, invalid_arg_text,
    path_arg, replace_tabs, str_arg, text,
};
use crate::interactive::components::visual_truncate::{Keep, VisualLinePreview};
use crate::interactive::util::format_tokens;
use crate::interactive_components::key_hint;
use crate::theme::{ThemeColor, highlight_code, theme};

const OUTPUT_PREVIEW_LINES: usize = 5;
const CALL_PREVIEW_COUNT: usize = 3;

fn expand_hint(hidden: &str) -> String {
    let theme = theme();
    format!(
        "{} {}{}",
        theme.fg(ThemeColor::Muted, &format!("... ({hidden},")),
        key_hint("app.tools.expand", "to expand"),
        theme.fg(ThemeColor::Muted, ")")
    )
}

/// MCP calls are a single status line unless the result is explicitly expanded.
pub struct McpRenderer {
    server: Option<String>,
    tool: String,
}

#[derive(Default)]
struct McpResultIdentity(Option<(String, String)>);

#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::interactive) enum McpCallStatus {
    Pending,
    Success,
    Error,
    Cancelled,
}

impl McpRenderer {
    pub fn for_tool(name: &str, registered_label: Option<&str>) -> Option<Self> {
        use pi_mcp::naming::{is_mcp_tool_name, split_mcp_tool_name};

        if !is_mcp_tool_name(name) {
            return None;
        }
        let (server, tool) = if let Some(raw) = name.strip_prefix("mcp__") {
            registered_label
                .and_then(|label| label.split_once('/'))
                .or_else(|| split_mcp_tool_name(name))
                .map_or((None, raw), |(server, tool)| (Some(server.to_owned()), tool))
        } else {
            (None, name)
        };
        Some(Self { server, tool: tool.into() })
    }

    pub fn title(&self, args: &Value) -> String {
        format!("MCP  {}", self.operation(args))
    }

    fn operation(&self, args: &Value) -> String {
        let server = self.server.as_deref().or_else(|| args.get("server").and_then(Value::as_str));
        Self::format_operation(server, &self.tool)
    }

    fn format_operation(server: Option<&str>, tool: &str) -> String {
        server
            .into_iter()
            .chain(std::iter::once(tool))
            .map(|part| pi_tui::strip_terminal_sequences(part).split_whitespace().collect::<Vec<_>>().join(" "))
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join(" › ")
    }

    pub(in crate::interactive) fn call_row(
        &self,
        args: &Value,
        status: McpCallStatus,
        duration_ms: Option<u64>,
        indent: &'static str,
    ) -> impl Component + use<> {
        Self::line(&self.operation(args), status, duration_ms, indent)
    }

    fn line(operation: &str, status: McpCallStatus, duration_ms: Option<u64>, indent: &'static str) -> ActionLine {
        let (marker, color) = match status {
            McpCallStatus::Pending => ("◌", ThemeColor::Muted),
            McpCallStatus::Success => ("●", ThemeColor::Success),
            McpCallStatus::Error => ("×", ThemeColor::Error),
            McpCallStatus::Cancelled => ("–", ThemeColor::Muted),
        };
        let theme = theme();
        let badge = theme.fg(ThemeColor::Muted, &theme.bold("MCP"));
        let operation = theme.fg(ThemeColor::ToolTitle, operation);
        let mut label = format!("{badge}  {operation}");
        if status != McpCallStatus::Pending
            && let Some(ms) = duration_ms
        {
            let time = match ms {
                0 => "<1 ms".into(),
                1..=999 => format!("{ms} ms"),
                _ => format_tool_duration(ms),
            };
            label.push_str(&theme.fg(ThemeColor::Dim, &format!("   {time}")));
        }
        ActionLine { indent, spinner: None, pending: false, marker, color, label }
    }
}

impl ToolRenderer for McpRenderer {
    fn render_call(&self, context: &mut ToolRenderContext<'_>) -> ComponentRef {
        let status = if context.is_partial {
            McpCallStatus::Pending
        } else if context.is_error {
            McpCallStatus::Error
        } else {
            McpCallStatus::Success
        };
        let operation =
            context.state.get_or_default::<McpResultIdentity>().0.as_ref().map_or_else(
                || self.operation(context.args),
                |(server, tool)| Self::format_operation(Some(server), tool),
            );
        let line = component(Self::line(&operation, status, context.duration_ms, ""));
        if !context.expanded
            || context.args.is_null()
            || context.args.as_object().is_some_and(serde_json::Map::is_empty)
        {
            return line;
        }
        let mut container = Container::new();
        container.add_child(line);
        let formatted = format_tool_call_with_args("", context.args, true);
        if let Some((_, args)) = formatted.split_once('\n') {
            container.add_child(text(args));
        }
        component(container)
    }

    fn render_result(&self, result: &ToolResultView, context: &mut ToolRenderContext<'_>) -> Option<ComponentRef> {
        // A resumed session may have only the normalized provider name until its result is replayed.
        if let (Some(server), Some(tool)) = (
            result.detail("server").and_then(Value::as_str).filter(|value| !value.is_empty()),
            result.detail("tool").and_then(Value::as_str).filter(|value| !value.is_empty()),
        ) {
            context.state.get_or_default::<McpResultIdentity>().0 = Some((server.to_owned(), tool.to_owned()));
        }
        if !context.expanded {
            return None;
        }
        let output = get_text_output(result, context.show_images);
        let output = output.trim();
        let full_output_path = result.detail("fullOutputPath").and_then(Value::as_str);
        if output.is_empty() && full_output_path.is_none() {
            return None;
        }
        let mut container = Container::new();
        let color = if context.is_error { ThemeColor::Error } else { ThemeColor::ToolOutput };
        container.add_child(component(Spacer::new(1)));
        if !output.is_empty() {
            container.add_child(text(&theme().fg(color, &replace_tabs(output))));
        }
        if let Some(path) = full_output_path {
            container.add_child(text(&theme().fg(ThemeColor::Muted, &format!("Full output: {path}"))));
        }
        Some(component(container))
    }

    fn refresh_call_after_result(&self) -> bool {
        true
    }

    fn self_shell(&self) -> bool {
        true
    }

    fn show_collapsed_images(&self) -> bool {
        false
    }

    fn defer_saved_result_content(&self) -> bool {
        true
    }
}

fn agent_title(args: &Value) -> String {
    if let Some(name) = args.get("name").and_then(Value::as_str).filter(|name| !name.is_empty()) {
        return format!("@{name}");
    }
    match args.get("subagent_type").and_then(Value::as_str) {
        Some(agent_type) if agent_type != "general-purpose" => agent_type.to_string(),
        _ => "Agent".to_string(),
    }
}

fn agent_description(args: &Value, result: Option<&ToolResultView>) -> String {
    args.get("description")
        .and_then(Value::as_str)
        .filter(|description| !description.is_empty())
        .map(str::to_string)
        .or_else(|| result.and_then(|result| result.detail("description")).and_then(Value::as_str).map(str::to_string))
        .unwrap_or_else(|| {
            args.get("prompt")
                .and_then(Value::as_str)
                .map(|prompt| prompt.lines().next().unwrap_or_default().chars().take(80).collect())
                .unwrap_or_default()
        })
}

fn agent_status(result: &ToolResultView) -> &str {
    result.detail("status").and_then(Value::as_str).unwrap_or(if result.is_error { "failed" } else { "completed" })
}

/// Claude-style compact progress for native Explore/Plan/general-purpose agents.
pub struct AgentRenderer;

impl ToolRenderer for AgentRenderer {
    fn render_call(&self, context: &mut ToolRenderContext<'_>) -> ComponentRef {
        let theme = theme();
        let title = agent_title(context.args);
        let description = agent_description(context.args, None);
        let dot = if context.is_partial {
            theme.fg(ThemeColor::Warning, "◌")
        } else {
            theme.fg(ThemeColor::Success, "●")
        };
        let header = if description.is_empty() {
            format!("{dot} {}", theme.fg(ThemeColor::ToolTitle, &theme.bold(&title)))
        } else {
            format!("{dot} {}({description})", theme.fg(ThemeColor::ToolTitle, &theme.bold(&title)))
        };
        let mut container = Container::new();
        container.add_child(text(&header));
        if context.expanded
            && let Some(prompt) = str_arg(context.args, "prompt")
        {
            container.add_child(text(&format!("\n{}", theme.fg(ThemeColor::Muted, &prompt))));
        }
        component(container)
    }

    fn render_result(&self, result: &ToolResultView, context: &mut ToolRenderContext<'_>) -> Option<ComponentRef> {
        if context.is_partial {
            return None;
        }
        let theme = theme();
        let status = agent_status(result);
        let (label, color) = match status {
            "running" => ("Running in the background", ThemeColor::Warning),
            "queued" => ("Waiting for a worker slot", ThemeColor::Warning),
            "completed" => ("Completed", ThemeColor::Success),
            "stopped" => ("Stopped", ThemeColor::Warning),
            "failed" | "invalid_output" | "output_limit" => ("Failed", ThemeColor::Error),
            _ => (status, ThemeColor::Muted),
        };
        let tokens = result
            .detail("usage")
            .and_then(|usage| usage.get("totalTokens"))
            .and_then(Value::as_u64)
            .unwrap_or_default();
        let tool_calls = result.detail("toolCalls").and_then(Value::as_u64).unwrap_or_default();
        let activity = result
            .detail("lastActivity")
            .and_then(Value::as_str)
            .filter(|activity| !activity.is_empty())
            .unwrap_or("Initializing…");
        let name = result
            .detail("name")
            .and_then(Value::as_str)
            .filter(|name| context.args.get("name").and_then(Value::as_str) != Some(*name));
        let label = name.map_or_else(|| label.to_string(), |name| format!("@{name} · {label}"));
        let mut lines =
            vec![format!("  ⎿  {} · {} tokens · {} tools", theme.fg(color, &label), format_tokens(tokens), tool_calls)];
        lines.push(format!("     ⎿  {}", theme.fg(ThemeColor::Muted, activity)));
        if context.expanded {
            let output = get_text_output(result, context.show_images);
            if !output.trim().is_empty() {
                lines.push(format!("\n{}", theme.fg(ThemeColor::ToolOutput, output.trim())));
            }
        }
        Some(text(&lines.join("\n")))
    }

    fn refresh_call_after_result(&self) -> bool {
        true
    }

    fn self_shell(&self) -> bool {
        true
    }
}

fn format_ms(ms: Option<f64>) -> String {
    match ms {
        None => String::new(),
        Some(ms) if ms < 1000.0 => format!("{}ms", ms.round()),
        Some(ms) => format!("{:.1}s", ms / 1000.0),
    }
}

/// Cents for larger amounts, two significant digits for fractions of a cent.
pub fn format_cost(cost: f64) -> String {
    if cost >= 0.01 {
        return format!("${cost:.2}");
    }
    let magnitude = cost.abs().log10().floor() as i32;
    let decimals = (1 - magnitude).max(0) as usize;
    format!("${cost:.decimals$}")
}

fn format_nested_call(call: &CodemodeNestedCall) -> String {
    let theme = theme();
    let parsed: Option<Value> = serde_json::from_str(&call.args).ok();
    let target = parsed.as_ref().and_then(|args| match call.name.as_str() {
        "read" | "edit" | "write" => path_arg(args),
        "bash" | "powershell" => str_arg(args, "command"),
        "grep" | "find" => str_arg(args, "pattern"),
        _ => None,
    });
    let title = match call.name.as_str() {
        "read" => "Read",
        "edit" => "Edit",
        "write" => "Write",
        "bash" => "Bash",
        "powershell" => "PowerShell",
        "grep" => "Grep",
        "find" => "Find",
        "ls" => "List",
        other => other,
    };
    let target = target.unwrap_or_default().replace('\n', " ");
    let target: String = target.chars().take(140).collect();
    let title = theme.fg(ThemeColor::ToolTitle, title);
    let mut line = if target.is_empty() { title } else { format!("{title} {target}") };
    let duration = format_ms(call.duration_ms);
    if !duration.is_empty() {
        line += &format!(" {}", theme.fg(ThemeColor::Dim, &duration));
    }
    if let Some(cost) = call.cost.filter(|cost| *cost != 0.0) {
        line += &format!(" {}", theme.fg(ThemeColor::Dim, &format_cost(cost)));
    }
    line
}

/// `Script completed\nWall time N seconds\nOutput:\n`, the header the renderer drops.
fn is_script_header(text: &str) -> bool {
    let Some(rest) = text.strip_prefix("Script completed\n").or_else(|| text.strip_prefix("Script failed\n")) else {
        return false;
    };
    let Some(rest) = rest.strip_prefix("Wall time ") else { return false };
    let Some((number, tail)) = rest.split_once(' ') else { return false };
    !number.is_empty() && number.chars().all(|c| c.is_ascii_digit() || c == '.') && tail == "seconds\nOutput:\n"
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Action {
    #[default]
    Prepare,
    Read,
    Search,
    Edit,
    Write,
    Command,
    Classify,
    Generate,
    Service,
    Mixed,
}

impl Action {
    fn for_tool(name: &str) -> Self {
        match name {
            "read" => Self::Read,
            "find" | "grep" | "ls" | "web_search" => Self::Search,
            "edit" => Self::Edit,
            "write" => Self::Write,
            "bash" | "powershell" => Self::Command,
            "models.classify" => Self::Classify,
            "models.generateImages" => Self::Generate,
            name if pi_mcp::naming::is_mcp_tool_name(name) => Self::Service,
            _ => Self::Mixed,
        }
    }

    fn title(self, pending: bool) -> &'static str {
        match (self, pending) {
            (Self::Prepare, true) => "Preparing actions",
            (Self::Read, true) => "Reading files",
            (Self::Search, true) => "Searching",
            (Self::Edit, true) => "Editing files",
            (Self::Write, true) => "Writing files",
            (Self::Command, true) => "Running commands",
            (Self::Classify, true) => "Classifying",
            (Self::Generate, true) => "Generating images",
            (Self::Service, true) => "Querying service",
            (Self::Mixed, true) => "Running actions",
            (Self::Read, false) => "Read files",
            (Self::Search, false) => "Search complete",
            (Self::Edit, false) => "Edited files",
            (Self::Write, false) => "Wrote files",
            (Self::Command, false) => "Ran commands",
            (Self::Classify, false) => "Classification complete",
            (Self::Generate, false) => "Generated images",
            (Self::Service, false) => "Service query complete",
            (Self::Prepare | Self::Mixed, false) => "Completed actions",
        }
    }

    fn from_calls(calls: &[CodemodeNestedCall], pending: bool) -> Self {
        if pending {
            return calls.iter().rev().find(|call| call.status == CodemodeNestedCallStatus::Running).map_or_else(
                || if calls.is_empty() { Self::Prepare } else { Self::Mixed },
                |call| Self::for_tool(&call.name),
            );
        }
        let Some(first) = calls.first() else { return Self::Prepare };
        let first = Self::for_tool(&first.name);
        if calls.iter().all(|call| Self::for_tool(&call.name) == first) {
            first
        } else if calls.iter().any(|call| call.name == "edit") {
            Self::Edit
        } else if calls.iter().any(|call| call.name == "write") {
            Self::Write
        } else {
            Self::Mixed
        }
    }
}

#[derive(Default)]
struct ActionState {
    action: Action,
    count: usize,
    failed: bool,
    spinner: Option<Rc<Loader>>,
}

impl ActionState {
    fn spinner(&mut self, pending: bool, tui: Option<&Tui>) -> Option<Rc<Loader>> {
        if !pending {
            self.spinner = None;
            return None;
        }
        if let Some(tui) = tui {
            self.spinner.get_or_insert_with(|| {
                Rc::new(Loader::new(
                    Some(tui),
                    Rc::new(|text| theme().fg(ThemeColor::Text, text)),
                    Rc::new(str::to_owned),
                    "",
                    None,
                ))
            });
        }
        self.spinner.clone()
    }
}

struct ActionLine {
    indent: &'static str,
    spinner: Option<Rc<Loader>>,
    pending: bool,
    marker: &'static str,
    color: ThemeColor,
    label: String,
}

impl Component for ActionLine {
    fn render(&mut self, width: usize) -> Vec<String> {
        let icon = if let Some(spinner) = &self.spinner {
            spinner.rendered_indicator()
        } else {
            theme().fg(self.color, if self.pending { Loader::FIRST_FRAME } else { self.marker })
        };
        let line = format!("{}{icon} {}", self.indent, self.label);
        vec![pi_tui::utils::truncate_to_width_with(&line, width, "…", false)]
    }

    fn invalidate(&mut self) {}
}

type McpLookup = Box<dyn Fn(&str) -> Option<McpRenderer>>;

/// Compact execution summary driven by nested calls, rather than the implementation tool name.
#[derive(Default)]
pub struct CodemodeRenderer {
    mcp_lookup: Option<McpLookup>,
}

impl CodemodeRenderer {
    pub fn with_mcp_lookup(lookup: impl Fn(&str) -> Option<McpRenderer> + 'static) -> Self {
        Self { mcp_lookup: Some(Box::new(lookup)) }
    }
}

impl ToolRenderer for CodemodeRenderer {
    fn render_call(&self, context: &mut ToolRenderContext<'_>) -> ComponentRef {
        let theme = theme();
        let t = context.state.get_or_default::<ActionState>();
        let pending = context.is_partial;
        let error = !pending && (context.is_error || t.failed);
        let spinner = t.spinner(pending, context.tui);
        let code = str_arg(context.args, "code");
        let title = if error { "Action failed" } else { t.action.title(pending) };
        let mut label = theme.fg(ThemeColor::ToolTitle, &theme.bold(title));
        if t.count > 1 {
            label.push_str(&theme.fg(ThemeColor::Dim, &format!(" · {} actions", t.count)));
        }
        if !pending && let Some(ms) = context.duration_ms {
            label.push_str(&theme.fg(ThemeColor::Dim, &format!(" · {}", format_tool_duration(ms))));
        }
        if code.is_none() && context.args_complete {
            label.push_str(&format!(" {}", invalid_arg_text()));
        }
        let mut container = Container::new();
        container.add_child(component(ActionLine {
            indent: "",
            spinner,
            pending,
            marker: if error { "×" } else { "✓" },
            color: if pending {
                ThemeColor::Text
            } else if error {
                ThemeColor::Error
            } else {
                ThemeColor::Success
            },
            label,
        }));
        if context.expanded
            && let Some(code) = code.filter(|code| !code.is_empty())
        {
            let code = replace_tabs(code.replace('\r', "").trim_end());
            container.add_child(text(&highlight_code(&code, Some("javascript")).join("\n")));
        }
        component(container)
    }

    fn render_result(&self, result: &ToolResultView, context: &mut ToolRenderContext<'_>) -> Option<ComponentRef> {
        let theme = theme();
        let mut container = Container::new();
        let calls: Vec<CodemodeNestedCall> =
            result.detail("calls").and_then(|calls| serde_json::from_value(calls.clone()).ok()).unwrap_or_default();
        let t = context.state.get_or_default::<ActionState>();
        t.action = Action::from_calls(&calls, context.is_partial);
        t.count = calls.len();
        t.failed = calls.iter().any(|call| call.status == CodemodeNestedCallStatus::Error);
        let spinner = t.spinner(context.is_partial, context.tui);
        let mut empty = true;
        if !calls.is_empty() {
            let skip = if context.expanded { 0 } else { calls.len().saturating_sub(CALL_PREVIEW_COUNT) };
            if skip > 0 {
                container.add_child(text(&format!("  {}", expand_hint(&format!("{skip} earlier actions")))));
            }
            for call in &calls[skip..] {
                if pi_mcp::naming::is_mcp_tool_name(&call.name)
                    && let Some(renderer) = self
                        .mcp_lookup
                        .as_ref()
                        .and_then(|lookup| lookup(&call.name))
                        .or_else(|| McpRenderer::for_tool(&call.name, None))
                {
                    let status = match call.status {
                        CodemodeNestedCallStatus::Running if context.is_partial => McpCallStatus::Pending,
                        CodemodeNestedCallStatus::Ok => McpCallStatus::Success,
                        CodemodeNestedCallStatus::Error => McpCallStatus::Error,
                        _ => McpCallStatus::Cancelled,
                    };
                    let args = serde_json::from_str(&call.args).unwrap_or(Value::Null);
                    let duration_ms = call.duration_ms.map(|ms| ms.round() as u64);
                    container.add_child(component(renderer.call_row(&args, status, duration_ms, "  ")));
                } else {
                    let (marker, color) = match call.status {
                        CodemodeNestedCallStatus::Running if context.is_partial => ("", ThemeColor::Text),
                        CodemodeNestedCallStatus::Ok => ("✓", ThemeColor::Success),
                        CodemodeNestedCallStatus::Error => ("×", ThemeColor::Error),
                        _ => ("–", ThemeColor::Muted),
                    };
                    let pending = marker.is_empty();
                    container.add_child(component(ActionLine {
                        indent: "  ",
                        spinner: if pending { spinner.clone() } else { None },
                        pending,
                        marker,
                        color,
                        label: format_nested_call(call),
                    }));
                }
                if context.expanded
                    && let Some(error) = &call.error
                {
                    let error = error
                        .split('\n')
                        .map(|line| format!("    {}", theme.fg(ThemeColor::Error, line)))
                        .collect::<Vec<_>>()
                        .join("\n");
                    container.add_child(text(&error));
                }
            }
            let (count, total) = calls
                .iter()
                .filter_map(|call| call.cost)
                .filter(|cost| *cost != 0.0)
                .fold((0, 0.0), |(count, total), cost| (count + 1, total + cost));
            if count > 1 {
                container
                    .add_child(text(&theme.fg(ThemeColor::Muted, &format!("  Model calls: {}", format_cost(total)))));
            }
            empty = false;
        }
        if !context.is_partial {
            let has_header = result.content.first().and_then(|block| block.as_text()).is_some_and(is_script_header);
            let view = ToolResultView { content: result.content[usize::from(has_header)..].to_vec(), ..result.clone() };
            let output = get_text_output(&view, context.show_images);
            if !output.trim().is_empty() {
                container.add_child(text(&format!("  {}", theme.fg(ThemeColor::Muted, "Output"))));
                let color = if context.is_error { ThemeColor::Error } else { ThemeColor::ToolOutput };
                let styled = replace_tabs(output.trim())
                    .split('\n')
                    .map(|line| format!("    {}", theme.fg(color, line)))
                    .collect::<Vec<_>>()
                    .join("\n");
                if context.expanded {
                    container.add_child(text(&styled));
                } else {
                    container.add_child(component(VisualLinePreview::new(
                        styled,
                        OUTPUT_PREVIEW_LINES,
                        Keep::Start,
                        |hidden| format!("    {}", expand_hint(&format!("{hidden} more lines"))),
                    )));
                }
                empty = false;
            }
        }
        (!empty).then(|| component(container) as ComponentRef)
    }

    fn refresh_call_after_result(&self) -> bool {
        true
    }

    fn self_shell(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mcp_titles_prefer_registered_names_and_fall_back_to_provider_names() {
        let title = |name, label| McpRenderer::for_tool(name, label).unwrap().title(&Value::Null);
        assert_eq!(title("mcp__my_server__list_issues", Some("my-server/list.issues")), "MCP  my-server › list.issues");
        assert_eq!(title("mcp__github__list_issues", None), "MCP  github › list_issues");
        assert_eq!(title("mcp__a__b__c", None), "MCP  a › b__c");
        assert!(McpRenderer::for_tool("read", None).is_none());
        let resource = McpRenderer::for_tool("read_mcp_resource", None).unwrap();
        assert_eq!(resource.title(&serde_json::json!({"server": "dev-docs"})), "MCP  dev-docs › read_mcp_resource");
        assert_eq!(resource.title(&Value::Null), "MCP  read_mcp_resource");
    }

    #[test]
    fn mcp_line_fits_narrow_terminals_and_distinguishes_status() {
        let renderer = McpRenderer::for_tool("mcp__obsidian__read_note", None).unwrap();
        let render = |status, duration, width| {
            let mut row = renderer.call_row(&Value::Null, status, duration, "");
            let lines = row.render(width);
            assert_eq!(lines.len(), 1);
            assert!(pi_tui::visible_width(&lines[0]) <= width);
            pi_tui::strip_terminal_sequences(&lines[0])
        };
        assert_eq!(render(McpCallStatus::Success, Some(180), 80), "● MCP  obsidian › read_note   180 ms");
        assert_eq!(render(McpCallStatus::Error, Some(0), 80), "× MCP  obsidian › read_note   <1 ms");
        assert_eq!(render(McpCallStatus::Cancelled, None, 80), "– MCP  obsidian › read_note");
        assert_eq!(render(McpCallStatus::Pending, Some(180), 80), "◌ MCP  obsidian › read_note");
        assert!(render(McpCallStatus::Success, Some(180), 11).ends_with('…'));
    }

    #[test]
    fn nested_calls_use_compact_tool_rows() {
        let call = CodemodeNestedCall {
            id: "c/1".into(),
            name: "read".into(),
            args: r#"{"path":"src/a.rs"}"#.into(),
            status: CodemodeNestedCallStatus::Ok,
            duration_ms: Some(12.0),
            error: None,
            cost: None,
        };
        let line = pi_tui::strip_terminal_sequences(&format_nested_call(&call));
        assert_eq!(line, "Read src/a.rs 12ms");
        assert!(!line.contains("path"), "{line}");
    }

    #[test]
    fn formats_costs_and_headers() {
        assert_eq!(format_cost(0.1234), "$0.12");
        assert_eq!(format_cost(0.0012345), "$0.0012");
        assert!(is_script_header("Script completed\nWall time 0.5 seconds\nOutput:\n"));
        assert!(is_script_header("Script failed\nWall time 12 seconds\nOutput:\n"));
        assert!(!is_script_header("Script completed\nWall time 0.5 seconds\nOutput:\nhello"));
    }
}
