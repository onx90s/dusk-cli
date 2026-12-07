//! `/context` (pi-rust extension): transient context window panel dismissed with Esc.

use pi_ai::providers::faux::FauxResponse;

use crate::interactive::harness::{Options, local, start};

const CATEGORIES: [&str; 10] = [
    "System prompt",
    "Built-in tools",
    "Extension tools",
    "MCP tools",
    "Context files",
    "Skills",
    "User messages",
    "Assistant messages",
    "Tool results",
    "Free space",
];

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn context_shows_the_window_and_dismisses_on_escape() {
    local(async {
        let agents: &'static str = Box::leak("Keep answers short.\n".repeat(200).into_boxed_str());
        let responses = vec![FauxResponse::text("context answer")];
        let ui = start(Options { responses, files: vec![("AGENTS.md", agents)], ..Options::default() }).await;
        ui.submit("/context").await;
        ui.wait_for("Context files").await;
        let screen = ui.screen();
        let files_row = screen.lines().find(|line| line.contains("Context files")).unwrap();
        assert!(
            ["1.0k", "1.1k", "1.2k"].iter().any(|token| files_row.contains(token)),
            "AGENTS.md is about 1k tokens: {files_row}"
        );
        for expected in ["Context", "local/tiny", "128k", "estimated", "Auto-compact:", "Esc / q Close"] {
            assert!(screen.contains(expected), "missing {expected:?}:\n{screen}");
        }
        for category in CATEGORIES {
            assert!(screen.contains(category), "missing {category:?}:\n{screen}");
        }
        assert_eq!(ui.provider.requests().len(), 0, "/context does not prompt the model");

        // Pressing Esc dismisses the transient context panel cleanly.
        ui.send("\x1b").await;
        ui.wait_until("context panel dismissed", |ui| !ui.screen().contains("Context files")).await;

        ui.submit("hello").await;
        ui.wait_for("context answer").await;
        ui.wait_until("idle", |ui| !ui.session().is_streaming()).await;
        ui.submit("/context").await;
        ui.wait_for("from the last response").await;
        assert!(ui.screen().contains("Context files"), "{}", ui.screen());

        ui.send("\x1b").await;
        ui.wait_until("context panel dismissed again", |ui| !ui.screen().contains("Context files")).await;
    })
    .await;
}
