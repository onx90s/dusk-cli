//! `@agent` mention detection, stripping, and parallel background expansion.

use std::ops::Range;
use std::time::Instant;

use futures::future::join_all;
use pi_agent::{AgentEvent, RunToolCallOptions, run_tool_call};
use pi_ai::{AssistantMessage, ContentBlock, ToolCall};
use serde_json::{Value, json};

use super::TOOL_NAME;
use crate::agent_session::{AgentSession, AgentSessionEvent, lock};
use crate::resources::skills::escape_xml;

pub(super) const AGENT_MENTION: &str = "@agent";
const DEFAULT_AGENT_TASK: &str = "Analyze the current repository and report the most important findings.";
const AGENT_MENTION_LEAD: [char; 7] = ['(', '[', '{', '"', '\'', '`', '>'];
const AGENT_MENTION_TAIL: [char; 8] = [',', ';', '!', '?', ')', ']', '}', '"'];

/// Byte ranges of standalone `@agent` mentions, in prompt order. Skill blocks and fenced
/// code are data, not command input.
pub(crate) fn agent_mention_ranges(text: &str) -> Vec<Range<usize>> {
    let protected = protected_agent_mention_ranges(text);
    let mut ranges = Vec::new();
    for (index, _) in text.match_indices(AGENT_MENTION) {
        let end = index + AGENT_MENTION.len();
        let starts_token =
            text[..index].chars().next_back().is_none_or(|c| c.is_whitespace() || AGENT_MENTION_LEAD.contains(&c));
        let ends_token =
            text[end..].chars().next().is_none_or(|c| c.is_whitespace() || AGENT_MENTION_TAIL.contains(&c));
        if starts_token && ends_token && !protected.iter().any(|range| range.contains(&index)) {
            ranges.push(index..end);
        }
    }
    ranges
}

fn protected_agent_mention_ranges(text: &str) -> Vec<Range<usize>> {
    let mut protected = Vec::new();
    let mut scan = 0;
    while let Some(offset) = text[scan..].find("<skill name=\"") {
        let start = scan + offset;
        let Some(close) = text[start..].find("</skill>") else { break };
        let end = start + close + "</skill>".len();
        protected.push(start..end);
        scan = end;
    }
    let mut fence = None;
    let mut position = 0;
    for line in text.split_inclusive('\n') {
        if line.trim_start().starts_with("```") {
            if let Some(start) = fence.take() {
                protected.push(start..position + line.len());
            } else {
                fence = Some(position);
            }
        }
        position += line.len();
    }
    if let Some(start) = fence {
        protected.push(start..text.len());
    }
    protected
}

pub(super) fn strip_agent_mentions(text: &str, ranges: &[Range<usize>]) -> String {
    let mut stripped = String::with_capacity(text.len());
    let mut copied = 0;
    for range in ranges {
        stripped.push_str(&text[copied..range.start]);
        copied = range.end;
    }
    stripped.push_str(&text[copied..]);
    stripped
}

pub(super) fn agent_mention_prompt(base: &str, index: usize, total: usize) -> String {
    format!(
        "You are independent subagent {index}/{total}. Analyze the task below on your own. Do not assume other subagents' findings. Return a concise, evidence-based answer.\n\n{base}"
    )
}

impl AgentSession {
    /// Queue one native background worker per standalone `@agent` mention.
    pub(crate) async fn expand_agent_mentions(&self, text: &str) -> String {
        let ranges = agent_mention_ranges(text);
        if ranges.is_empty() {
            return text.to_string();
        }
        let Some(tool) = self.tool(TOOL_NAME) else {
            return text.to_string();
        };
        let requested = ranges.len();
        let total = requested;
        let stripped = strip_agent_mentions(text, &ranges);
        let base =
            if stripped.trim().is_empty() { DEFAULT_AGENT_TASK.to_string() } else { stripped.trim().to_string() };
        let cancel = lock(&self.state).run_cancel.clone();
        let before = crate::agent_session::hooks::before_tool_call_hook(self.weak.clone());
        let after = crate::agent_session::hooks::after_tool_call_hook(self.weak.clone());
        let model = self.model().unwrap_or_default();
        let assistant = AssistantMessage::empty(&model);
        let context = self.projected_context();
        let mut outcomes = Vec::with_capacity(total);

        let mut runs = Vec::with_capacity(total);
        for index in 0..total {
            if cancel.is_cancelled() || self.abort_requested() {
                break;
            }
            let args = json!({
                "prompt": agent_mention_prompt(&base, index + 1, total),
                "description": format!("@agent {}/{}", index + 1, total),
                "subagent_type": "Explore",
                "run_in_background": true
            })
            .as_object()
            .expect("agent mention arguments are an object")
            .clone();
            let call = ToolCall {
                id: format!("{}-agent-mention-{}", self.session_id(), index + 1),
                name: TOOL_NAME.into(),
                arguments: args.clone(),
                ..ToolCall::default()
            };
            self.emit_native_tool_event(AgentEvent::ToolExecutionStart {
                tool_call_id: call.id.clone(),
                tool_name: TOOL_NAME.into(),
                args: Value::Object(args.clone()),
                parent_tool_call_id: None,
            })
            .await;
            let options = RunToolCallOptions {
                tools: std::slice::from_ref(&tool),
                assistant_message: &assistant,
                context: &context,
                before_tool_call: Some(&before),
                after_tool_call: Some(&after),
                parent_tool_call_id: None,
                tool_context: None,
                cancel: cancel.clone(),
                on_update: None,
            };
            runs.push(async move {
                let started = Instant::now();
                let outcome = run_tool_call(call, options).await;
                self.emit_native_tool_event(AgentEvent::ToolExecutionEnd {
                    tool_call_id: outcome.tool_call.id.clone(),
                    tool_name: TOOL_NAME.into(),
                    result: outcome.result.clone(),
                    is_error: outcome.is_error,
                    duration_ms: Some(started.elapsed().as_millis() as u64),
                    parent_tool_call_id: None,
                })
                .await;
                (index, outcome)
            });
        }
        outcomes.extend(join_all(runs).await);
        outcomes.sort_by_key(|(index, _)| *index);

        let mut blocks = String::new();
        for (index, outcome) in &outcomes {
            let details = outcome.result.details.as_ref();
            let model = details.and_then(|details| details["model"].as_str()).unwrap_or("unknown");
            let status = details.and_then(|details| details["status"].as_str()).unwrap_or("unknown");
            let text = outcome.result.content.iter().filter_map(ContentBlock::as_text).collect::<Vec<_>>().join("\n");
            let header = format!(
                "<subagent index=\"{}\" model=\"{}\" status=\"{}\">\n",
                index + 1,
                escape_xml(model),
                escape_xml(status)
            );
            let footer = "</subagent>\n";
            blocks.push_str(&header);
            if let Some(path) = details
                .and_then(|details| details.pointer("/artifact/path").or_else(|| details.get("transcript")))
                .and_then(Value::as_str)
            {
                blocks.push_str(&escape_xml(&format!("Full report or transcript: {path}\n")));
            }
            blocks.push_str(&escape_xml(&text));
            blocks.push_str(footer);
        }
        let canceled = outcomes.len() < total;
        format!(
            "{base}\n\n<subagent_jobs count=\"{}\" requested=\"{}\" limited=\"{}\" canceled=\"{}\">\n{blocks}</subagent_jobs>\n\nThe @agent jobs are already queued in background. Their reports will arrive automatically. Continue independent work or tell the user you are waiting. Do not launch duplicates or poll for the result.",
            outcomes.len(),
            requested,
            false,
            canceled
        )
    }

    async fn emit_native_tool_event(&self, event: AgentEvent) {
        self.emit_agent_event(event.clone()).await;
        self.emit(&AgentSessionEvent::Agent(&event));
    }
}
