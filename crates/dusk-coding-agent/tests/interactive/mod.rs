//! The interactive mode end to end: a virtual terminal, the faux provider, and the real UI loop.

mod acp;
mod chat_style;
mod components;
mod components_b;
mod components_c;
mod context;
mod dialogs;
mod diff;
mod extension_dialogs;
mod extensions;
mod gaps;
pub(crate) mod harness;
mod host_additions;
mod init;
mod interrupt;
mod keys;
mod notify;
mod prompt_history;
mod quit;
mod retry;
mod review;
mod run_limits;
mod startup;
mod undo;
pub(crate) mod watchdog;

use std::time::Duration;

use harness::{Options, local, start};
use pi_ai::providers::faux::FauxResponse;
use pi_ai::{ContentBlock, StopReason};
use serde_json::json;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn coding_turn_finishes_without_an_automatic_verification_report() {
    local(async {
        let baseline = "git init --quiet && git diff --check";
        let responses = vec![
            FauxResponse::tool_call("initial-check", "bash", json!({"command": baseline})),
            FauxResponse::tool_call(
                "change",
                "edit",
                json!({"path":"sample.txt","edits":[{"oldText":"before","newText":"after"}]}),
            ),
            FauxResponse::tool_call("final-check", "bash", json!({"command": "git diff --check"})),
            FauxResponse::text("Done"),
        ];
        let ui = start(Options { responses, files: vec![("sample.txt", "before\n")], ..Options::default() }).await;
        ui.submit("Update the sample file and check the change").await;
        ui.wait_for("Done").await;
        ui.wait_until("the run to settle", |ui| ui.session().is_idle()).await;
        ui.submit("/context").await;
        ui.wait_for("Context Usage").await;
        assert_eq!(std::fs::read_to_string(ui.cwd().join("sample.txt")).unwrap(), "after\n");
        assert!(!ui.history().contains("Verification"), "{}", ui.history());
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slash_typo_is_suggested_locally_and_leaves_the_draft_editable() {
    local(async {
        let ui = start(Options::default()).await;
        ui.submit("/resuem").await;
        ui.wait_for("Did you mean /resume?").await;
        assert!(ui.screen().contains("/resuem"));
        assert!(ui.provider.requests().is_empty());
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scoped_instructions_are_supplied_before_mutation_and_on_read() {
    local(async {
        let responses = vec![
            FauxResponse::tool_call("first", "write", json!({"path":"service/new.txt","content":"updated"})),
            FauxResponse::tool_call("retry", "write", json!({"path":"service/new.txt","content":"updated"})),
            FauxResponse::tool_call("read", "read", json!({"path":"web/existing.txt"})),
            FauxResponse::text("Task finished"),
        ];
        let files = vec![
            ("AGENTS.md", "Root instructions"),
            ("service/AGENTS.md", "Service-specific convention"),
            ("service/CLAUDE.md", "Shadowed convention"),
            ("unused/AGENTS.md", "Unrelated convention"),
            ("web/AGENTS.md", "Web-specific convention"),
            ("web/existing.txt", "Read target"),
        ];
        let ui = start(Options { responses, files, ..Options::default() }).await;
        ui.submit("Update the service file, then inspect the web file").await;
        ui.wait_for("Task finished").await;
        assert_eq!(std::fs::read_to_string(ui.cwd().join("service/new.txt")).unwrap(), "updated");
        let requests = ui.provider.requests();
        let result = |turn: usize, id: &str| {
            requests[turn]
                .messages
                .iter()
                .find_map(|message| match message {
                    pi_ai::Message::ToolResult(result) if result.tool_call_id == id => Some(result),
                    _ => None,
                })
                .unwrap()
        };
        let blocked = result(1, "first");
        let text_of = |result: &pi_ai::ToolResultMessage| {
            result.content.iter().filter_map(ContentBlock::as_text).collect::<Vec<_>>().join("\n")
        };
        assert!(blocked.is_error && text_of(blocked).contains("Service-specific convention"));
        assert!(!text_of(blocked).contains("Shadowed convention"));
        assert!(!text_of(blocked).contains("Unrelated convention"));
        assert!(!result(2, "retry").is_error);
        let read = text_of(result(3, "read"));
        assert!(read.contains("Web-specific convention") && read.contains("Read target"));
        assert!(!read.contains("Service-specific convention"));
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn streams_a_markdown_response_and_updates_the_footer() {
    local(async {
        let ui =
            start(Options { responses: vec![FauxResponse::text("Hello **world** from faux")], ..Options::default() })
                .await;
        ui.submit("hi there").await;
        ui.wait_for("Hello world from faux").await;
        let screen = ui.screen();
        assert!(screen.contains("hi there"), "{screen}");
        if cfg!(feature = "onx-native") {
            ui.wait_for("tok/s").await;
        } else {
            ui.wait_until("token counts", |ui| ui.screen().contains('↑')).await;
        }
        assert!(ui.screen().contains("work"), "the footer names the cwd:\n{}", ui.screen());
        assert_eq!(ui.provider.requests().len(), 1);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn startup_prompt_is_displayed_and_sent_once() {
    local(async {
        let ui = start(Options {
            initial_message: Some("startup question".into()),
            responses: vec![FauxResponse::text("startup answer")],
            ..Options::default()
        })
        .await;
        ui.wait_for("startup answer").await;
        let history = ui.history();
        assert_eq!(history.matches("startup question").count(), 1, "{history}");
        assert_eq!(ui.provider.requests().len(), 1);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn working_status_uses_only_working_thinking_and_responding() {
    local(async {
        let responses = vec![FauxResponse::Message {
            content: vec![
                ContentBlock::Thinking {
                    thinking: "reasoning about the request ".repeat(12),
                    thinking_signature: None,
                    redacted: false,
                },
                ContentBlock::text("final answer"),
            ],
            stop: StopReason::Stop,
        }];
        let ui = start(Options { responses, chunk_delay: Duration::from_millis(40), ..Options::default() }).await;
        ui.submit("explain").await;
        ui.wait_for("final answer").await;
        let writes = ui.writes();
        for label in ["Working", "Thinking", "Responding"] {
            assert!(writes.contains(label), "missing {label}: {writes}");
        }
        let plain = pi_tui::strip_terminal_sequences(&writes);
        assert!(
            plain.lines().filter_map(|line| line.split_once(" Thinking")).any(|(prefix, _)| {
                prefix.chars().last().is_some_and(|frame| "⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏".contains(frame))
            }),
            "missing standard Thinking spinner: {plain}"
        );
        assert!(!writes.contains('░'), "unexpected Thinking indicator: {writes}");
        assert!(!writes.contains("Reasoning…") && !writes.contains("Composing response…"), "{writes}");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pi_tool_timeline_shows_commands_results_reads_and_edits() {
    local(async {
        let responses = vec![
            FauxResponse::tool_call("call-1", "read", json!({"path": "timeline-notes.txt"})),
            FauxResponse::tool_call("call-2", "bash", json!({"command": "printf 'shell-output-%s\\n' first second"})),
            FauxResponse::tool_call("call-3", "write", json!({"path": "visible-note.txt", "content": "draft\n"})),
            FauxResponse::tool_call("call-4", "edit", json!({"path": "visible-note.txt", "edits":[{"oldText":"draft","newText":"final"}]})),
            FauxResponse::text("All done"),
        ];
        let files = vec![("timeline-notes.txt", "timeline-read-output\n")];
        let ui = start(Options { responses, files, ..Options::default() }).await;
        ui.submit("use tools").await;
        ui.wait_for("All done").await;
        let rendered = ui.history();
        for expected in ["read timeline-notes.txt", "$ printf", "shell-output-first", "shell-output-second", "write visible-note.txt", "edit visible-note.txt"] {
            assert!(rendered.contains(expected), "{rendered}");
        }
        assert!(!rendered.contains("timeline-read-output"), "{rendered}");
        ui.send("\x0f").await;
        ui.wait_for("timeline-read-output").await;
        assert_eq!(std::fs::read_to_string(ui.cwd().join("visible-note.txt")).unwrap(), "final\n");
        let requests = ui.provider.requests();
        for (turn, expected) in [(1, "timeline-read-output"), (2, "shell-output-second")] {
            assert!(requests[turn].messages.iter().any(|message| matches!(message,
                pi_ai::Message::ToolResult(result) if result.content.iter().any(|block| block.as_text().is_some_and(|text| text.contains(expected)))
            )));
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pi_tool_timeline_shows_nested_codemode_calls_with_compact_mcp_labels() {
    local(async {
        let code = r#"
            const read = await tools.read({path: 'timeline-source.txt'});
            await tools.write({path: 'visible-edit.txt', content: 'written via codemode'});
            const result = await tools.mcp__fixture__lookup({});
            return {read, result};
        "#;
        let responses = vec![
            FauxResponse::tool_call("nested-actions", "codemode", json!({"code": code})),
            FauxResponse::text("Nested test finished"),
        ];
        let ui = start(Options {
            responses,
            files: vec![("timeline-source.txt", "nested-read-result")],
            ..Options::default()
        })
        .await;
        ui.session().register_tool(
            std::sync::Arc::new(FixtureMcpTool),
            pi_coding_agent::agent_session::ToolSource::sdk("mcp-fixture"),
        );
        ui.session().set_active_tools_by_name(&[
            "codemode".into(),
            "read".into(),
            "write".into(),
            "mcp__fixture__lookup".into(),
        ]);
        ui.submit("Use nested tools").await;
        ui.wait_for("Nested test finished").await;
        let rendered = ui.history();
        for expected in ["Read timeline-source.txt", "Write visible-edit.txt", "● MCP  fixture-server › lookup.item"]
        {
            assert!(rendered.contains(expected), "{rendered}");
        }
        assert_eq!(std::fs::read_to_string(ui.cwd().join("visible-edit.txt")).unwrap(), "written via codemode");
        let request = serde_json::to_string(&ui.provider.requests()[1].messages).unwrap();
        assert!(request.contains("nested-read-result") && request.contains("mcp-final-fixture"), "{request}");
    })
    .await;
}

struct FixtureMcpTool;

#[async_trait::async_trait]
impl pi_agent::AgentTool for FixtureMcpTool {
    fn name(&self) -> &str {
        "mcp__fixture__lookup"
    }

    fn label(&self) -> &str {
        "fixture-server/lookup.item"
    }

    fn description(&self) -> &str {
        "Return an offline MCP test result"
    }

    fn parameters(&self) -> serde_json::Value {
        json!({"type": "object"})
    }

    async fn execute(
        &self,
        _: &str,
        _: serde_json::Value,
        _: tokio_util::sync::CancellationToken,
        on_update: pi_agent::ToolUpdateCallback,
    ) -> anyhow::Result<pi_agent::AgentToolResult> {
        on_update(pi_agent::AgentToolResult::text("mcp-partial-fixture"));
        Ok(pi_agent::AgentToolResult::text("mcp-final-fixture")
            .with_details(json!({"server":"fixture-server", "tool":"lookup.item"})))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pi_tool_timeline_keeps_mcp_compact_and_expands_details_without_hiding_thoughts() {
    use pi_ai::{ContentBlock, StopReason, ToolCall};
    local(async {
        let name = "mcp__fixture__lookup";
        let responses = vec![
            FauxResponse::Message {
                content: vec![
                    ContentBlock::Thinking {
                        thinking: "Thought stays visible".into(),
                        thinking_signature: None,
                        redacted: false,
                    },
                    ContentBlock::ToolCall(ToolCall {
                        id: "mcp-lookup".into(),
                        name: name.into(),
                        arguments: serde_json::from_value(json!({"query":"compact-argument"})).unwrap(),
                        ..Default::default()
                    }),
                ],
                stop: StopReason::ToolUse,
            },
            FauxResponse::text("MCP lookup finished"),
        ];
        let ui = start(Options { responses, settings: json!({"hideThinkingBlock":false}), ..Options::default() }).await;
        ui.session().register_tool(
            std::sync::Arc::new(FixtureMcpTool),
            pi_coding_agent::agent_session::ToolSource::sdk("mcp-fixture"),
        );
        ui.session().set_active_tools_by_name(&[name.into()]);
        ui.submit("Look it up").await;
        ui.wait_for("MCP lookup finished").await;
        let rendered = ui.history();
        assert!(rendered.contains("Thought stays visible"), "{rendered}");
        assert_eq!(rendered.matches("● MCP  fixture-server › lookup.item").count(), 1, "{rendered}");
        for hidden in [name, "compact-argument", "mcp-partial-fixture", "mcp-final-fixture"] {
            assert!(!rendered.contains(hidden), "{rendered}");
        }
        ui.send("\x0f").await;
        ui.wait_for("mcp-final-fixture").await;
        assert!(ui.history().contains("query: compact-argument"));
        let request = serde_json::to_string(&ui.provider.requests()[1].messages).unwrap();
        assert!(request.contains("mcp-final-fixture"), "{request}");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pi_tool_timeline_replays_shell_and_mcp_after_resume() {
    local(async {
        let responses = vec![
            FauxResponse::tool_call("resume-shell", "bash", json!({"command":"printf 'resume-%s\\n' stdout"})),
            FauxResponse::tool_call("resume-mcp", "mcp__fixture__lookup", json!({})),
            FauxResponse::text("Replay fixture complete"),
        ];
        let ui = start(Options {
            responses,
            tui_mode: pi_coding_agent::settings::schema::TuiMode::Fullscreen,
            ..Options::default()
        })
        .await;
        ui.session().register_tool(
            std::sync::Arc::new(FixtureMcpTool),
            pi_coding_agent::agent_session::ToolSource::sdk("mcp-fixture"),
        );
        ui.session().set_active_tools_by_name(&["bash".into(), "mcp__fixture__lookup".into()]);
        ui.submit("Run the replay fixture").await;
        ui.wait_for("Replay fixture complete").await;
        let history = ui.history();
        let completed_row = history
            .lines()
            .find(|line| line.trim_start().starts_with("● MCP  fixture-server › lookup.item   "))
            .expect("completed MCP row with duration")
            .trim();
        ui.submit("/name timeline-fixture").await;
        ui.wait_until("name persisted", |ui| ui.session().session_name().as_deref() == Some("timeline-fixture")).await;
        let original = ui.session().session_id();
        ui.submit("/new").await;
        ui.wait_for("New session started").await;
        assert!(!ui.screen().contains(completed_row), "{}", ui.screen());
        ui.submit("/resume").await;
        ui.wait_until("session in picker", |ui| ui.screen().contains("timeline-fixture")).await;
        ui.send("\r").await;
        ui.wait_until("session rebound and redrawn", |ui| {
            ui.session().session_id() == original && ui.screen().contains(completed_row)
        })
        .await;
        assert!(ui.session().tool("mcp__fixture__lookup").is_none());
        let replay = ui.screen();
        for expected in ["$ printf", "resume-stdout", completed_row] {
            assert!(replay.contains(expected), "{replay}");
        }
        assert!(!replay.contains("mcp-final-fixture"), "{replay}");
        ui.send("\x0f").await;
        ui.wait_for("mcp-final-fixture").await;
        ui.send("\x0f").await;
        ui.wait_until("MCP collapsed again", |ui| !ui.screen().contains("mcp-final-fixture")).await;
        ui.send("\x0f").await;
        ui.wait_for("mcp-final-fixture").await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn editor_hint_disappears_during_work_and_returns_when_idle() {
    local(async {
        let ui = start(Options { responses: vec![FauxResponse::Hang], ..Options::default() }).await;
        assert!(ui.screen().contains("How can I help you today?"), "{}", ui.screen());
        ui.submit("busy fixture").await;
        ui.wait_until("working without a textbox hint", |ui| {
            ui.session().is_streaming() && !ui.screen().contains("Describe a task, ask a question")
        })
        .await;
        assert!(!ui.screen().contains("Queue a message"), "{}", ui.screen());
        ui.send("\x1b").await;
        ui.wait_until("idle hint returns", |ui| {
            !ui.session().is_streaming() && ui.screen().contains("Describe a task, ask a question")
        })
        .await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn goal_continues_after_tool_progress_and_persists_verified_completion() {
    local(async {
        let responses = vec![
            FauxResponse::tool_call("goal-read", "read", json!({"path":"goal.txt"})),
            FauxResponse::tool_call(
                "goal-round",
                "dusk_goal_report",
                json!({"status":"continue", "evidence":"Read the fixture; one round remains"}),
            ),
            FauxResponse::tool_call(
                "goal-done",
                "dusk_goal_report",
                json!({"status":"complete", "evidence":"Verified the fixture contents"}),
            ),
        ];
        let ui = start(Options { responses, files: vec![("goal.txt", "goal-fixture")], ..Options::default() }).await;
        ui.submit("/goal --tokens 25000 Verify the fixture contents").await;
        ui.wait_for("Goal · Complete").await;
        ui.wait_for("2/8 rounds").await;
        ui.wait_for("25000 tokens").await;
        ui.wait_for("Verified the fixture contents").await;
        ui.wait_for("Start another goal").await;
        ui.wait_until("temporary goal tool removed", |ui| ui.session().tool("dusk_goal_report").is_none()).await;
        let requests = ui.provider.requests();
        assert_eq!(requests.len(), 3);
        let saved_file = ui.session().session_file().unwrap();
        let stored = std::fs::read_to_string(saved_file).unwrap();
        assert!(
            stored.contains("\"customType\":\"dusk-goal\"") && stored.contains("\"status\":\"complete\""),
            "{stored}"
        );
        ui.submit("/goal clear").await;
        ui.wait_for("Goal cleared").await;
        ui.submit("/goal").await;
        ui.wait_for("No goal set.").await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn goal_pause_aborts_and_explicit_resume_starts_another_round() {
    local(async {
        let responses = vec![
            FauxResponse::Hang,
            FauxResponse::tool_call(
                "goal-blocked",
                "dusk_goal_report",
                json!({"status":"blocked", "evidence":"Fixture input missing"}),
            ),
        ];
        let ui = start(Options { responses, ..Options::default() }).await;
        ui.submit("/goal Check the fixture").await;
        ui.wait_until("active goal round", |ui| ui.session().is_streaming()).await;
        ui.submit("/goal pause").await;
        ui.wait_for("Goal · Paused").await;
        ui.wait_for("/goal resume").await;
        ui.wait_until("paused goal worker ended", |ui| {
            ui.session().is_idle() && ui.session().tool("dusk_goal_report").is_none()
        })
        .await;
        assert_eq!(ui.provider.requests().len(), 1);
        ui.submit("/goal resume").await;
        ui.wait_for("Goal · Blocked").await;
        assert_eq!(ui.provider.requests().len(), 2);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn goal_completion_requires_the_user_verifier_to_pass() {
    local(async {
        let report = || {
            FauxResponse::tool_call(
                "done",
                "dusk_goal_report",
                json!({
                    "status": "complete", "evidence": "The model says the task is done"
                }),
            )
        };
        let ui = start(Options { responses: vec![report(); 4], ..Options::default() }).await;
        ui.submit("/goal --verify echo check-output && exit 7 -- Check the fixture").await;
        ui.wait_until("verifier detached", |ui| ui.session().tool("dusk_goal_report").is_none()).await;
        ui.wait_for("Verification failed with exit 7").await;
        let file = ui.session().session_file().unwrap();
        assert!(std::fs::read_to_string(&file).unwrap().contains("\"status\":\"blocked\""));
        // Two failed checks send the goal back to work with the check's output; the third blocks.
        let requests = ui.provider.requests();
        assert_eq!(requests.len(), 3);
        let retry = format!("{:?}", requests[1].messages.last().unwrap());
        assert!(retry.contains("The completion check failed") && retry.contains("check-output"), "{retry}");
        assert!(
            !retry.contains("Check the fixture"),
            "later rounds refer to the objective instead of repeating it: {retry}"
        );
        ui.submit("/goal resume").await;
        ui.wait_for("Use /goal resume --verify").await;
        assert_eq!(ui.provider.requests().len(), 3);
        ui.submit("/goal resume --verify exit 0").await;
        ui.wait_for("Goal · Complete").await;
        ui.wait_for("Verified  exit 0").await;
        assert!(std::fs::read_to_string(file).unwrap().contains("\"status\":\"complete\""));
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn multi_session_resume_keeps_the_previous_agent_running_and_restores_its_chat() {
    use std::sync::Arc;
    local(async {
        let responses = vec![FauxResponse::Hang, FauxResponse::Hang];
        let ui = start(Options { responses, ..Options::default() }).await;
        ui.submit("/name alpha").await;
        ui.wait_for("Session name set: alpha").await;
        ui.submit("work alpha").await;
        ui.wait_until("alpha streaming", |ui| ui.session().is_streaming()).await;
        let alpha = ui.session();
        let alpha_id = alpha.session_id();

        ui.submit("/new").await;
        ui.wait_for("New session started").await;
        assert!(alpha.is_streaming(), "/new must not abort alpha");
        assert_ne!(ui.session().session_id(), alpha_id);
        assert!(!ui.screen().contains("multi-session"), "background strip leaked: {}", ui.screen());
        assert!(Arc::ptr_eq(alpha.model_runtime(), ui.session().model_runtime()), "sessions share the model catalog");
        ui.submit("/name beta").await;
        ui.wait_for("Session name set: beta").await;
        ui.submit("work beta").await;
        ui.wait_until("both sessions streaming", |ui| {
            alpha.is_streaming() && ui.session().is_streaming() && ui.provider.requests().len() >= 2
        })
        .await;
        let beta = ui.session();
        let beta_id = beta.session_id();

        ui.submit("/resume").await;
        ui.wait_for("Resume Session").await;
        ui.wait_until("live session rows", |ui| {
            let screen = ui.screen();
            let spinner = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"].iter().any(|frame| screen.contains(frame));
            screen.contains("alpha") && screen.contains("beta") && spinner
        })
        .await;
        ui.send("alpha").await;
        ui.send("\r").await;
        ui.wait_until("alpha focused", |ui| ui.session().session_id() == alpha_id).await;
        assert!(alpha.is_streaming() && beta.is_streaming(), "focus must not abort either run");
        assert!(ui.screen().contains("work alpha"), "{}", ui.screen());
        assert!(!ui.screen().contains("multi-session"), "background strip leaked: {}", ui.screen());
        assert!(!ui.screen().contains("work beta"), "background transcript leaked: {}", ui.screen());

        ui.send("\x1b").await;
        ui.wait_until("alpha stopped", |_| alpha.is_idle()).await;
        assert!(beta.is_streaming(), "stopping alpha must not stop beta");
        ui.submit("/resume").await;
        ui.wait_for("Resume Session").await;
        ui.send("beta").await;
        ui.send("\r").await;
        ui.wait_until("beta focused", |ui| ui.session().session_id() == beta_id).await;
        assert!(beta.is_streaming());
        ui.send("\x1b").await;
        ui.wait_until("beta stopped", |_| beta.is_idle()).await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn multi_session_background_completion_waits_until_that_session_is_focused() {
    local(async {
        let responses = vec![FauxResponse::text("alpha finished in background ".repeat(100)), FauxResponse::Hang];
        let ui =
            start(Options { responses, chunk_delay: std::time::Duration::from_millis(20), ..Options::default() }).await;
        ui.submit("/name alpha").await;
        ui.wait_for("Session name set: alpha").await;
        ui.submit("finish alpha").await;
        ui.wait_until("alpha request started", |ui| ui.provider.requests().len() == 1).await;
        let alpha = ui.session();
        let alpha_id = alpha.session_id();
        ui.submit("/new").await;
        ui.wait_for("New session started").await;
        ui.submit("/name beta").await;
        ui.wait_for("Session name set: beta").await;
        ui.submit("hold beta").await;
        ui.wait_until("alpha completed", |_| alpha.is_idle()).await;
        assert!(!ui.screen().contains("alpha finished in background"), "background output leaked: {}", ui.screen());
        ui.submit("/resume").await;
        ui.wait_for("Resume Session").await;
        ui.send("alpha").await;
        ui.send("\r").await;
        ui.wait_until("alpha transcript restored", |ui| {
            ui.session().session_id() == alpha_id && ui.screen().contains("alpha finished in background")
        })
        .await;
        ui.send("\x1b").await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn startup_does_not_announce_high_thinking_effort() {
    local(async {
        let ui = start(Options { settings: json!({"defaultThinkingLevel":"high"}), ..Options::default() }).await;
        assert_eq!(ui.session().thinking_level(), pi_ai::ThinkingLevel::High);
        assert!(!ui.history().contains("Thinking level: high"), "{}", ui.history());
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn swarm_command_is_removed_and_not_accepted() {
    assert!(!pi_coding_agent::interactive::BUILTIN_SLASH_COMMANDS.iter().any(|(name, _, _)| *name == "swarm"));
    local(async {
        let ui = start(Options { responses: vec![FauxResponse::text("plain reply")], ..Options::default() }).await;

        ui.submit("/swarm").await;
        // A removed command is rejected locally: the model is never asked and the UI offers no swarm hint.
        ui.wait_for("Unknown command /swarm").await;
        assert!(!ui.history().contains("plain reply"), "{}", ui.history());
        assert!(!ui.history().contains("/swarm <task>"), "{}", ui.history());
        assert!(!ui.history().contains("No swarm is running"), "{}", ui.history());
    })
    .await;
}

#[cfg(feature = "onx-native")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agents_command_shows_the_idle_list_and_navigates_to_main_details() {
    local(async {
        let ui = start(Options::default()).await;
        assert!(!ui.screen().contains("/agents"), "{}", ui.screen());
        ui.submit("/agents").await;
        ui.wait_for("No running or queued subagents").await;
        assert!(ui.screen().contains("@main"), "{}", ui.screen());
        assert!(!ui.screen().contains("x stop"), "{}", ui.screen());
        ui.send("\r").await;
        ui.wait_for("No messages or commands yet").await;
        assert!(ui.screen().contains("esc/← back"), "{}", ui.screen());
        ui.terminal.borrow_mut().resize(40, 20);
        ui.wait_until("agent detail on a narrow terminal", |ui| ui.screen().contains("No messages or commands yet"))
            .await;
        ui.send("\x1b").await;
        ui.wait_until("agent list", |ui| ui.screen().contains("enter open")).await;
        ui.send("\x1b").await;
        ui.wait_until("closed inspector", |ui| !ui.screen().contains("Subagents")).await;
        assert!(!ui.screen().contains("/agents"), "{}", ui.screen());
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queues_steering_and_follow_ups_and_restores_them_on_abort() {
    local(async {
        let ui = start(Options { responses: vec![FauxResponse::Hang], ..Options::default() }).await;
        ui.submit("first question").await;
        ui.wait_until("streaming", |ui| ui.session().is_streaming()).await;
        ui.submit("steer me").await;
        ui.wait_for("Steering: steer me").await;
        ui.send("later please").await;
        // The follow-up key is ctrl+q with Windows keybindings and alt+enter elsewhere.
        let windows = pi_coding_agent::keybindings::use_windows_keybindings();
        ui.send(if windows { "\x11" } else { "\x1b\r" }).await;
        ui.wait_for("Follow-up: later please").await;
        ui.send("\x1b").await;
        ui.wait_until("the abort", |ui| !ui.session().is_streaming()).await;
        ui.wait_until("queue cleared", |ui| !ui.screen().contains("Steering:")).await;
        let screen = ui.screen();
        assert!(screen.contains("steer me") && screen.contains("later please"), "{screen}");
        assert!(ui.session().steering_messages().is_empty());
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn send_now_moves_queued_follow_ups_to_steering() {
    local(async {
        let ui = start(Options { responses: vec![FauxResponse::Hang], ..Options::default() }).await;
        ui.submit("first question").await;
        ui.wait_until("streaming", |ui| ui.session().is_streaming()).await;
        ui.send("later please").await;
        let windows = pi_coding_agent::keybindings::use_windows_keybindings();
        ui.send(if windows { "\x11" } else { "\x1b\r" }).await;
        ui.wait_for("Follow-up: later please").await;
        let alt = if cfg!(target_os = "macos") { "Option" } else { "Alt" };
        let send_now = if windows { format!("{alt}+S") } else { format!("{alt}+Down") };
        ui.wait_for(&format!("{send_now} to send follow-ups now")).await;
        // Send now is alt+s with Windows keybindings and alt+down elsewhere.
        ui.send(if windows { "\x1bs" } else { "\x1b[1;3B" }).await;
        ui.wait_for("Steering: later please").await;
        ui.wait_for("Sending 1 queued message after the current turn").await;
        assert_eq!(ui.session().steering_messages(), ["later please"]);
        assert!(ui.session().follow_up_messages().is_empty());
        assert!(!ui.screen().contains("to send follow-ups now"), "{}", ui.screen());
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn runs_bang_commands_in_the_chat() {
    local(async {
        let ui = start(Options::default()).await;
        ui.submit("!echo bang-ran").await;
        ui.wait_for("bang-ran").await;
        assert!(ui.screen().contains("$ echo bang-ran") || ui.screen().contains("echo bang-ran"));
        assert_eq!(ui.provider.requests().len(), 0, "a bash command does not prompt the model");
    })
    .await;
}
