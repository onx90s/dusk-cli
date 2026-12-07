//! The board tools every member can call, and the coordinator's swarm operations.
//!
//! Antigravity renders a coordinator's swarm actions as compact tool rows, so the plan, the kills
//! and the final report are tool calls rather than prose the runtime has to parse.

use std::sync::Arc;

use async_trait::async_trait;
use pi_agent::{AgentTool, AgentToolResult, ToolExposure};
use pi_ai::ContentBlock;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use super::board::{Brief, PostKind, Role};
use super::{MAX_MEMBERS, Swarm, lock};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Action {
    Post,
    Read,
    Spawn,
    Kill,
    Finish,
    Status,
}

pub(super) struct BoardTool {
    swarm: Arc<Swarm>,
    caller: String,
    role: Role,
    action: Action,
}

/// The board tools a member gets: everyone reads; the coordinator and the monitor post freely; the
/// coordinator also plans, kills and ends.
pub(super) fn board_tools(swarm: &Arc<Swarm>, caller: &str, role: Role) -> Vec<Arc<dyn AgentTool>> {
    // Workers and verifiers speak once per turn: their final message becomes the post.
    let mut actions = vec![Action::Read];
    if matches!(role, Role::Coordinator | Role::Monitor) {
        actions.push(Action::Post);
    }
    if role == Role::Coordinator {
        actions.extend([Action::Spawn, Action::Kill, Action::Finish, Action::Status]);
    }
    actions
        .into_iter()
        .map(|action| {
            Arc::new(BoardTool { swarm: swarm.clone(), caller: caller.to_string(), role, action }) as Arc<dyn AgentTool>
        })
        .collect()
}

impl BoardTool {
    fn tool_name(&self) -> &'static str {
        match self.action {
            Action::Post => "swarm_post",
            Action::Read => "swarm_board_read",
            Action::Spawn => "swarm_spawn",
            Action::Kill => "swarm_kill",
            Action::Finish => "swarm_finish",
            Action::Status => "swarm_status",
        }
    }
}

#[async_trait]
impl AgentTool for BoardTool {
    fn name(&self) -> &str {
        self.tool_name()
    }

    fn description(&self) -> &str {
        match self.action {
            Action::Post => {
                "Post a message to the shared swarm board. Mention @name, @workers, @verifiers, @monitor or @all to wake exactly the members that must read it."
            }
            Action::Read => "Read the shared swarm board: the ordered posts from every member.",
            Action::Spawn => {
                "Add a named worker (or verifier) to the swarm with a public brief: what it owns, what it must not touch, and what done means."
            }
            Action::Kill => {
                "Remove a member from the swarm permanently. A killed member cannot be revived; add a new one instead."
            }
            Action::Finish => "End the swarm: stop every member and report the verified result to the operator.",
            Action::Status => "Read the swarm roster with each member's state, turns and last post.",
        }
    }

    fn parameters(&self) -> Value {
        match self.action {
            Action::Post => json!({
                "type": "object",
                "properties": {
                    "text": {"type": "string", "minLength": 1,
                        "description": "The post. Use @name mentions to address members."}
                },
                "required": ["text"],
                "additionalProperties": false
            }),
            Action::Read => json!({
                "type": "object",
                "properties": {
                    "limit": {"type": "integer", "minimum": 1, "maximum": 200, "default": 30},
                    "member": {"type": "string", "description": "Only posts from or addressed to this member"}
                },
                "additionalProperties": false
            }),
            Action::Spawn => json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string", "minLength": 1, "maxLength": 32,
                        "description": "Short handle, for example parser, api-tests or fix-1"},
                    "owns": {"type": "string",
                        "description": "Comma-separated files or directories this member owns; nothing else is editable"},
                    "must_not_touch": {"type": "string", "description": "What the member must leave alone"},
                    "done_when": {"type": "string",
                        "description": "Observable acceptance criteria, including the visual bar when the piece renders"},
                    "instructions": {"type": "string",
                        "description": "The specification: dimensions, materials, colors, lighting, camera, minimum detail level"},
                    "role": {"type": "string", "enum": ["worker", "verifier"], "default": "worker"}
                },
                "required": ["name", "owns", "done_when"],
                "additionalProperties": false
            }),
            Action::Kill => json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string", "minLength": 1},
                    "reason": {"type": "string", "minLength": 1, "description": "Why the member is removed"}
                },
                "required": ["name", "reason"],
                "additionalProperties": false
            }),
            Action::Finish => json!({
                "type": "object",
                "properties": {
                    "report": {"type": "string", "minLength": 1,
                        "description": "The verified result for the operator: what changed, what was checked, what is left"}
                },
                "required": ["report"],
                "additionalProperties": false
            }),
            Action::Status => json!({"type": "object", "properties": {}, "additionalProperties": false}),
        }
    }

    fn exposure(&self) -> ToolExposure {
        ToolExposure::ModelOnly
    }

    fn default_active(&self) -> bool {
        true
    }

    fn prompt_snippet(&self) -> Option<&str> {
        Some(match self.action {
            Action::Post => "Post to the shared swarm board and wake the members you mention.",
            Action::Read => "Read the shared swarm board.",
            Action::Spawn => "Add a named worker with an isolated file scope to the swarm.",
            Action::Kill => "Remove a swarm member permanently.",
            Action::Finish => "End the swarm with the verified report.",
            Action::Status => "Read the swarm roster.",
        })
    }

    async fn execute(
        &self,
        _call_id: &str,
        args: Value,
        _cancel: CancellationToken,
        _on_update: pi_agent::ToolUpdateCallback,
    ) -> anyhow::Result<AgentToolResult> {
        anyhow::ensure!(
            self.role == Role::Coordinator || !matches!(self.action, Action::Spawn | Action::Kill | Action::Finish),
            "Only @coordinator can {}",
            self.tool_name()
        );
        let result = match self.action {
            Action::Post => self.post(&args),
            Action::Read => self.read(&args),
            Action::Spawn => self.spawn(&args),
            Action::Kill => self.kill(&args),
            Action::Finish => self.finish(&args),
            Action::Status => self.status(),
        }?;
        Ok(AgentToolResult::text(result))
    }
}

impl BoardTool {
    fn post(&self, args: &Value) -> anyhow::Result<String> {
        let text = args.get("text").and_then(Value::as_str).unwrap_or_default();
        anyhow::ensure!(!text.trim().is_empty(), "A post needs text");
        // A coordinator post is an instruction, so it wakes the members it names — except verifiers,
        // which only wake for a delivery or an explicit request to verify something.
        let kind = if self.role == Role::Coordinator { PostKind::Question } else { PostKind::Note };
        let to = (self.role == Role::Coordinator).then(|| {
            let wants_verification = {
                let lower = text.to_ascii_lowercase();
                lower.contains("verif") || lower.contains("test") || lower.contains("revis")
            };
            let mut to = super::board::mentions(text);
            if !wants_verification {
                to.retain(|name| name != "verifier" && name != "verifiers");
            }
            to
        });
        let seq = self.swarm.post(&self.caller, kind, text, to);
        self.swarm.note_tool_post(&self.caller, text);
        Ok(format!("Post #{seq} is on the board."))
    }

    fn read(&self, args: &Value) -> anyhow::Result<String> {
        let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(30) as usize;
        let member = args.get("member").and_then(Value::as_str);
        let posts = self.swarm.posts(limit.clamp(1, 200), member);
        if posts.is_empty() {
            return Ok("The board is empty.".into());
        }
        let mut out = String::new();
        for post in posts {
            out.push_str(&format!(
                "#{} {} → {} [{}] {}\n",
                post.seq,
                post.from,
                if post.to.is_empty() { "-".to_string() } else { post.to.join(" ") },
                post.kind.label(),
                post.text
            ));
        }
        Ok(out)
    }

    fn spawn(&self, args: &Value) -> anyhow::Result<String> {
        let name = args.get("name").and_then(Value::as_str).unwrap_or_default();
        let role = match args.get("role").and_then(Value::as_str).unwrap_or("worker") {
            "verifier" => Role::Verifier,
            _ => Role::Worker,
        };
        {
            let state = lock(&self.swarm.state);
            anyhow::ensure!(state.members.len() < MAX_MEMBERS, "The swarm is full ({MAX_MEMBERS} members)");
        }
        let brief = Brief {
            owns: args.get("owns").and_then(Value::as_str).unwrap_or_default().to_string(),
            must_not_touch: args.get("must_not_touch").and_then(Value::as_str).unwrap_or_default().to_string(),
            done_when: args.get("done_when").and_then(Value::as_str).unwrap_or_default().to_string(),
            instructions: args.get("instructions").and_then(Value::as_str).unwrap_or_default().to_string(),
        };
        let name = self.swarm.add_member(name, role, brief)?;
        Ok(format!("@{name} joined the swarm as a {}. Its brief is on the board.", role.label()))
    }

    fn kill(&self, args: &Value) -> anyhow::Result<String> {
        let name = args.get("name").and_then(Value::as_str).unwrap_or_default();
        let reason = args.get("reason").and_then(Value::as_str).unwrap_or("removed");
        self.swarm.kill_member(name, reason, &self.caller)?;
        Ok(format!("@{name} was killed. A killed member cannot be revived."))
    }

    fn finish(&self, args: &Value) -> anyhow::Result<String> {
        let report = args.get("report").and_then(Value::as_str).unwrap_or_default();
        anyhow::ensure!(!report.trim().is_empty(), "A report is required to finish");
        self.swarm.finish(report);
        Ok("The swarm finished and every member is retired.".into())
    }

    fn status(&self) -> anyhow::Result<String> {
        let snapshot = self.swarm.snapshot();
        let mut out =
            format!("# {} · {} · {} posts · {}\n", snapshot.title, snapshot.phase, snapshot.post_count, snapshot.id);
        for member in &snapshot.members {
            out.push_str(&format!(
                "@{} ({}) — {} · {} turns · owns {}\n",
                member.name,
                member.role.label(),
                member.state.as_str(),
                member.turns,
                if member.owns.trim().is_empty() { "-" } else { member.owns.trim() }
            ));
        }
        if !snapshot.errors.is_empty() {
            out.push_str("\nRecent errors:\n");
            for error in &snapshot.errors {
                out.push_str(&format!("- {error}\n"));
            }
        }
        Ok(out)
    }
}

/// Text of an assistant message, used by the tools when summarizing.
#[allow(dead_code)]
fn content_text(blocks: &[ContentBlock]) -> String {
    blocks.iter().filter_map(ContentBlock::as_text).collect::<Vec<_>>().join("\n")
}
