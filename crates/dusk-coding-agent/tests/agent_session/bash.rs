//! `!cmd` and `!!cmd` execution (upstream `agent-session-bash-persistence` tests).

use std::time::Duration;

use pi_ai::Message;
use pi_ai::providers::faux::FauxResponse;
use pi_coding_agent::messages::{CustomMessage, CustomRole};
use serde_json::json;

use crate::agent_session::harness::{Options, harness, text, wait_until};

#[tokio::test]
async fn records_bash_results_and_sends_them_to_the_model() {
    let h = harness(Options {
        responses: vec![FauxResponse::text("seen")],
        settings: json!({"shellCommandPrefix": "export GREETING=hello"}),
        ..Options::default()
    })
    .await;
    let mut chunks = String::new();
    let result = h
        .session
        .execute_bash("echo $GREETING; pwd", false, Some("b1"), &mut |chunk| chunks.push_str(chunk))
        .await
        .unwrap();
    assert_eq!(result.exit_code, Some(0));
    assert!(result.output.starts_with("hello\n") && chunks.contains("hello"));
    let updates = h.events_of("bash_execution_update");
    assert!(!updates.is_empty() && updates[0]["id"] == "b1");

    let hidden = h.session.execute_bash("echo secret", true, None, &mut |_| {}).await.unwrap();
    assert_eq!(hidden.output, "secret\n");
    let stored: Vec<_> = h.entries().into_iter().filter(|entry| entry["message"]["role"] == "bashExecution").collect();
    assert_eq!(stored.len(), 2);
    assert_eq!(stored[1]["message"]["excludeFromContext"], true);
    assert!(h.events_of("message_end").is_empty(), "bash messages emit no message events");

    h.session.prompt("what did it print?", Vec::new()).await.unwrap();
    let request = h.requests().pop().unwrap();
    let sent: Vec<String> = request.messages.iter().map(text).collect();
    assert!(sent.iter().any(|message| message.contains("echo $GREETING") && message.contains("hello")));
    assert!(!sent.iter().any(|message| message.contains("secret")));
}

#[tokio::test]
async fn background_commands_report_real_statuses_after_the_initial_reply() {
    use std::sync::Arc;
    use tokio_util::sync::CancellationToken;

    let h =
        harness(Options { responses: vec![FauxResponse::text("The independent work is done.")], ..Options::default() })
            .await;
    let notices = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let notices_sink = notices.clone();
    h.session.set_notify_handler(Some(Arc::new(move |msg, _| {
        notices_sink.lock().unwrap().push(msg.to_string());
    })));
    let bash = h.session.tool("bash").unwrap();
    // Hold both processes until after the AI's initial reply, without a timing-dependent sleep in the test.
    for (expected, code) in [(1, 0), (2, 7)] {
        let result = bash.execute("launch", json!({"command":format!("while [ ! -f release-{expected} ]; do sleep 0.05; done; printf outcome; exit {code}"), "background":true, "timeout":10}), CancellationToken::new(), Arc::new(|_| {})).await.unwrap();
        let launch_text = result.content.iter().filter_map(pi_ai::ContentBlock::as_text).collect::<String>();
        assert!(!launch_text.contains("Background command #"), "{launch_text}");
        assert!(!launch_text.contains("job #"), "{launch_text}");
        let pending = result.structured_content.unwrap();
        assert_eq!(pending["job_id"], expected);
        assert_eq!(pending["status"], "running");
    }
    h.session.prompt("Finish the other work first", Vec::new()).await.unwrap();
    assert_eq!(h.requests().len(), 1);
    for (id, code, status) in [(1, 0, "succeeded"), (2, 7, "failed")] {
        h.provider.push(FauxResponse::text(format!("The command {status}.")));
        std::fs::write(h.cwd.join(format!("release-{id}")), "").unwrap();
        wait_until(|| {
            h.session.messages().iter().any(|entry| {
                CustomMessage::from_message(entry).is_some_and(|message| {
                    message.custom_type == "background-command-completion"
                        && message.details.is_some_and(|details| {
                            details["jobId"] == id && details["exitCode"] == code && details["status"] == status
                        })
                })
            })
        })
        .await;
        h.session.wait_for_idle().await;
    }
    let requests = h.requests();
    assert_eq!(requests.len(), 3);
    for (request, status) in requests[1..].iter().zip(["succeeded (exit 0)", "failed (exit 7)"]) {
        let sent: Vec<String> = request.messages.iter().map(text).collect();
        assert!(sent.iter().any(|message| message.contains(status) && message.contains("outcome")));
        assert!(!sent.iter().any(|message| message.contains("Background command #") || message.contains("job #")));
    }
    // Completion messages remain hidden (display == Some(false)) and produce no visible chat notifications.
    let completions: Vec<_> = h
        .session
        .messages()
        .iter()
        .filter_map(CustomMessage::from_message)
        .filter(|message| message.custom_type == "background-command-completion")
        .collect();
    assert_eq!(completions.len(), 2);
    assert!(completions.iter().all(|message| message.display == Some(false)));
    assert!(notices.lock().unwrap().is_empty(), "unexpected notices: {:?}", notices.lock().unwrap());
}

#[tokio::test]
async fn defers_results_while_streaming_and_cancels_commands() {
    let h = harness(Options {
        // Long enough to still be streaming after a slow shell start (Git Bash on Windows).
        responses: vec![FauxResponse::text("x".repeat(2000)), FauxResponse::text("next")],
        delay: Some(Duration::from_millis(2)),
        ..Options::default()
    })
    .await;
    let session = h.session.clone();
    let running = tokio::spawn(async move { session.prompt("long", Vec::new()).await });
    wait_until(|| h.session.is_streaming()).await;
    h.session.execute_bash("echo during", false, None, &mut |_| {}).await.unwrap();
    assert!(h.session.has_pending_bash_messages());
    running.await.unwrap().unwrap();
    assert!(!h.session.has_pending_bash_messages());
    let messages = h.session.messages();
    assert!(matches!(messages.last(), Some(Message::Custom(custom)) if custom.role == "bashExecution"));

    let session = h.session.clone();
    let sleeping = tokio::spawn(async move { session.execute_bash("sleep 5", false, None, &mut |_| {}).await });
    wait_until(|| h.session.is_bash_running()).await;
    h.session.abort_bash();
    let result = tokio::time::timeout(Duration::from_secs(3), sleeping).await.unwrap().unwrap().unwrap();
    assert!(result.cancelled);
    assert!(!h.session.is_bash_running());
}
