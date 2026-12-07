//! Supply directory rules when a model begins working on a file in that scope.

use std::path::Path;

use pi_agent::{AgentContext, SharedTool};
use pi_ai::{ContentBlock, Message};
use serde_json::Value;

use super::AgentSession;
use crate::resources::context::{ContextFile, scoped_context_files};
use crate::resources::loader::prompt_file_limit;
use crate::resources::skills::escape_xml;
use crate::tools::path_utils::resolve_to_cwd;
use crate::tools::{EditTool, ReadTool, WriteTool};

const RETRY_MESSAGE: &str = "Read and follow these project instructions, then retry the requested file change.";

fn file_tool_cwd(tool: &SharedTool) -> Option<&Path> {
    let tool = pi_agent::described::undescribed(tool).as_ref().as_any();
    tool.downcast_ref::<ReadTool>()
        .map(ReadTool::cwd)
        .or_else(|| tool.downcast_ref::<EditTool>().map(EditTool::cwd))
        .or_else(|| tool.downcast_ref::<WriteTool>().map(WriteTool::cwd))
}

impl AgentSession {
    pub(super) fn missing_scoped_instructions(
        &self,
        tool: &SharedTool,
        args: &Value,
        context: &AgentContext,
    ) -> Vec<String> {
        let Some(cwd) = file_tool_cwd(tool) else { return Vec::new() };
        let Some(path) = args.get("path").and_then(Value::as_str) else { return Vec::new() };
        if !self.services.resources().context_files_enabled() {
            return Vec::new();
        }
        let target = resolve_to_cwd(path, cwd);
        scoped_context_files(cwd, &target)
            .into_iter()
            .map(render)
            .filter(|instruction| !seen_in_context(instruction, &context.messages))
            .collect()
    }
}

fn render(file: ContextFile) -> String {
    let path = escape_xml(&file.path.display().to_string());
    let content = file.content.trim_end();
    let limit = prompt_file_limit();
    let (content, more) = if content.len() > limit {
        let preview = &content[..content.floor_char_boundary(limit)];
        let preview = preview.rsplit_once('\n').map_or(preview, |(prefix, _)| prefix);
        (preview, "\n\nRead the remaining instructions in this file before editing.")
    } else {
        (content, "")
    };
    format!("<scoped_project_instructions path=\"{path}\">\n{content}{more}\n</scoped_project_instructions>")
}

fn seen_in_context(instruction: &str, messages: &[Message]) -> bool {
    messages.iter().rev().any(|message| {
        let Message::ToolResult(result) = message else { return false };
        result.content.iter().filter_map(ContentBlock::as_text).any(|text| {
            (result.tool_name == "read" && text == instruction)
                || (result.is_error
                    && matches!(result.tool_name.as_str(), "edit" | "write")
                    && text.starts_with(RETRY_MESSAGE)
                    && text.contains(instruction))
        })
    })
}

pub(super) fn before_mutation(instructions: &[String]) -> Option<String> {
    (!instructions.is_empty()).then(|| format!("{RETRY_MESSAGE}\n\n{}", instructions.join("\n\n")))
}
