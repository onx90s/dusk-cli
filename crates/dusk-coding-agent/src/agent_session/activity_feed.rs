//! Bounded, read-only previews for the interactive agent inspector. Not persisted.

use std::collections::VecDeque;

use pi_ai::ContentBlock;
use serde::{Deserialize, Serialize};
use serde_json::Value;

const MAX_ENTRIES: usize = 24;
const MAX_PREVIEW_BYTES: usize = 2048;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub(crate) enum ActivityEntry {
    Prompt { text: String },
    Reply { text: String },
    Tool { id: String, name: String, target: String, outcome: Option<ToolOutcome> },
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct ToolOutcome {
    pub error: bool,
    pub text: String,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct ActivityFeed(VecDeque<ActivityEntry>);

#[cfg(feature = "onx-native")]
#[derive(Eq, PartialEq)]
pub(crate) struct AgentPreview {
    pub feed: ActivityFeed,
    pub reply: String,
}

#[cfg(feature = "onx-native")]
pub(crate) struct SubagentActivity {
    pub id: String,
    pub name: String,
    pub model: String,
    pub thinking: pi_ai::ThinkingLevel,
    pub queued: bool,
    pub seconds: u64,
    pub tokens: u64,
    pub tool_calls: usize,
    pub activity: String,
    pub preview: Option<AgentPreview>,
}

impl ActivityFeed {
    fn push(&mut self, entry: ActivityEntry) {
        if self.0.len() == MAX_ENTRIES {
            self.0.pop_front();
        }
        self.0.push_back(entry);
    }

    pub(crate) fn prompt(&mut self, text: &str) {
        let text = preview(std::iter::once(text));
        if !text.is_empty() {
            self.push(ActivityEntry::Prompt { text });
        }
    }

    pub(crate) fn reply(&mut self, content: &[ContentBlock]) {
        let text = content_preview(content);
        if !text.is_empty() {
            self.push(ActivityEntry::Reply { text });
        }
    }

    pub(crate) fn start_tool(&mut self, id: &str, name: &str, args: &Value) {
        let target = ["path", "pattern", "command", "query", "url"]
            .iter()
            .find_map(|key| args.get(*key).and_then(Value::as_str))
            .unwrap_or_default();
        self.push(ActivityEntry::Tool {
            id: id.into(),
            name: name.into(),
            target: preview(std::iter::once(target)),
            outcome: None,
        });
    }

    pub(crate) fn finish_tool(&mut self, id: &str, content: &[ContentBlock], error: bool) {
        if let Some(ActivityEntry::Tool { outcome, .. }) = self
            .0
            .iter_mut()
            .rev()
            .find(|entry| matches!(entry, ActivityEntry::Tool { id: candidate, .. } if candidate == id))
        {
            *outcome = Some(ToolOutcome { error, text: content_preview(content) });
        }
    }

    pub(crate) fn settle(&mut self) {
        for entry in &mut self.0 {
            if let ActivityEntry::Tool { outcome, .. } = entry
                && outcome.is_none()
            {
                *outcome = Some(ToolOutcome { error: true, text: "Interrupted".into() });
            }
        }
    }

    #[cfg(feature = "onx-native")]
    pub(crate) fn entries(&self) -> impl Iterator<Item = &ActivityEntry> {
        self.0.iter()
    }
}

pub(crate) fn content_preview(content: &[ContentBlock]) -> String {
    preview(content.iter().filter_map(ContentBlock::as_text))
}

fn preview<'a>(parts: impl Iterator<Item = &'a str>) -> String {
    let mut text = String::new();
    for part in parts {
        let mut left = MAX_PREVIEW_BYTES - text.len();
        if part.len() > left {
            while !part.is_char_boundary(left) {
                left -= 1;
            }
            text.push_str(&part[..left]);
            text.push('…');
            break;
        }
        text.push_str(part);
    }
    pi_tui::strip_terminal_sequences(&text)
        .chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
        .collect::<String>()
        .trim()
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn previews_are_bounded_utf8_and_track_parallel_tool_ids() {
        let mut feed = ActivityFeed::default();
        for _ in 0..30 {
            feed.prompt("prompt");
        }
        feed.start_tool("a", "read", &serde_json::json!({"path": "src/lib.rs"}));
        feed.start_tool("b", "bash", &Value::Null);
        feed.finish_tool("a", &[ContentBlock::text(format!("\x1b[31m{}", "á".repeat(2000)))], false);
        feed.settle();
        assert_eq!(feed.0.len(), MAX_ENTRIES);
        assert!(matches!(&feed.0[MAX_ENTRIES - 2], ActivityEntry::Tool { outcome: Some(result), .. }
            if !result.error && result.text.starts_with('á') && result.text.ends_with('…')));
        assert!(matches!(&feed.0[MAX_ENTRIES - 1], ActivityEntry::Tool { outcome: Some(result), .. }
            if result.error && result.text == "Interrupted"));
    }
}
