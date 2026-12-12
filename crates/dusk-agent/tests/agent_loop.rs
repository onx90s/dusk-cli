use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures::FutureExt;
use pi_agent::{
    Agent, AgentContext, AgentEvent, AgentHooks, AgentLoopConfig, AgentTool, AgentToolResult, BeforeToolCallResult,
    EventSink, StreamFn, ToolExecutionMode, ToolUpdateCallback, run_agent_loop,
};
use pi_ai::providers::faux::{FauxProvider, FauxResponse};
use pi_ai::{
    ApiProvider, ContentBlock, Message, MessageBuilder, StopReason, SystemMessage, ThinkingLevel, UserContent,
    event_channel,
};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

struct EchoTool {
    name: &'static str,
    calls: AtomicUsize,
    delay: Duration,
    sequential: bool,
}

impl EchoTool {
    fn new(delay: Duration) -> Arc<Self> {
        Arc::new(Self { name: "echo", calls: AtomicUsize::new(0), delay, sequential: false })
    }
}

#[async_trait]
impl AgentTool for EchoTool {
    fn name(&self) -> &str {
        self.name
    }

    fn description(&self) -> &str {
        "Echo the text argument."
    }

    fn parameters(&self) -> Value {
        json!({"type": "object", "properties": {"text": {"type": "string"}, "times": {"type": "integer"}}, "required": ["text"]})
    }

    fn execution_mode(&self) -> Option<ToolExecutionMode> {
        self.sequential.then_some(ToolExecutionMode::Sequential)
    }

    async fn execute(
        &self,
        _id: &str,
        args: Value,
        cancel: CancellationToken,
        on_update: ToolUpdateCallback,
    ) -> anyhow::Result<AgentToolResult> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        on_update(AgentToolResult::text("working"));
        tokio::select! {
            _ = tokio::time::sleep(self.delay) => {}
            _ = cancel.cancelled() => anyhow::bail!("cancelled"),
        }
        let times = args["times"].as_u64().unwrap_or(1) as usize;
        Ok(AgentToolResult::text(args["text"].as_str().unwrap_or_default().repeat(times)).with_details(args))
    }
}

fn faux(responses: Vec<FauxResponse>) -> (Arc<FauxProvider>, StreamFn) {
    let provider = FauxProvider::new(responses);
    let stream_provider = provider.clone();
    let stream_fn: StreamFn = Arc::new(move |model, context, options| stream_provider.stream(model, context, options));
    (provider, stream_fn)
}

fn recorder() -> (Arc<Mutex<Vec<AgentEvent>>>, EventSink) {
    let events = Arc::new(Mutex::new(Vec::new()));
    let sink_events = events.clone();
    (events, pi_agent::sync_sink(move |event| sink_events.lock().unwrap().push(event)))
}

fn kinds(events: &[AgentEvent]) -> Vec<String> {
    events.iter().map(|event| serde_json::to_value(event).unwrap()["type"].as_str().unwrap().to_string()).collect()
}

fn config(stream_fn: StreamFn) -> AgentLoopConfig {
    AgentLoopConfig { stream_fn: Some(stream_fn), ..AgentLoopConfig::new(FauxProvider::model()) }
}

#[tokio::test]
async fn runs_tool_calls_and_feeds_results_back() {
    let (provider, stream_fn) = faux(vec![
        FauxResponse::tool_call("c1", "echo", json!({"text": "hi", "times": "2"})),
        FauxResponse::text("done"),
    ]);
    let tool = EchoTool::new(Duration::ZERO);
    let mut context =
        AgentContext { system_prompt: Some("system".into()), messages: vec![], tools: vec![tool.clone()] };
    let (events, sink) = recorder();
    let added =
        run_agent_loop(vec![Message::user("go")], &mut context, &config(stream_fn), sink, CancellationToken::new())
            .await;

    assert_eq!(added.len(), 4);
    assert_eq!(context.messages.len(), 4);
    let Message::ToolResult(result) = &added[2] else { panic!("expected tool result") };
    assert_eq!(result.content[0].as_text(), Some("hihi"));
    assert!(!result.is_error);
    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].system_prompt.as_deref(), Some("system"));
    assert_eq!(requests[0].tools[0].name, "echo");
    assert!(matches!(requests[1].messages[2], Message::ToolResult(_)));
    let kinds = kinds(&events.lock().unwrap());
    assert_eq!(kinds.first().map(String::as_str), Some("agent_start"));
    assert_eq!(kinds.last().map(String::as_str), Some("agent_end"));
    for expected in
        ["tool_execution_start", "tool_execution_update", "tool_execution_end", "message_update", "turn_end"]
    {
        assert!(kinds.iter().any(|kind| kind == expected), "missing {expected}: {kinds:?}");
    }
    assert_eq!(kinds.iter().filter(|kind| *kind == "turn_start").count(), 2);
}

#[tokio::test]
async fn reports_validation_errors_and_unknown_tools_without_executing() {
    let (_, stream_fn) = faux(vec![
        FauxResponse::tool_calls(&[("c1", "echo", json!({"times": 1})), ("c2", "missing", json!({}))]),
        FauxResponse::text("ok"),
    ]);
    let tool = EchoTool::new(Duration::ZERO);
    let mut context = AgentContext { tools: vec![tool.clone()], ..AgentContext::default() };
    let (_, sink) = recorder();
    let added =
        run_agent_loop(vec![Message::user("go")], &mut context, &config(stream_fn), sink, CancellationToken::new())
            .await;
    assert_eq!(tool.calls.load(Ordering::SeqCst), 0);
    let results: Vec<_> = added
        .iter()
        .filter_map(|message| match message {
            Message::ToolResult(result) => Some(result),
            _ => None,
        })
        .collect();
    assert!(
        results[0].is_error && results[0].content[0].as_text().unwrap().contains("Validation failed for tool \"echo\"")
    );
    assert_eq!(results[1].content[0].as_text(), Some("Tool missing not found"));
}

#[tokio::test]
async fn parallel_tools_overlap_and_keep_call_order() {
    let calls =
        [("a", "echo", json!({"text": "a"})), ("b", "echo", json!({"text": "b"})), ("c", "echo", json!({"text": "c"}))];
    let (_, stream_fn) = faux(vec![FauxResponse::tool_calls(&calls), FauxResponse::text("ok")]);
    let tool = EchoTool::new(Duration::from_millis(200));
    let mut context = AgentContext { tools: vec![tool], ..AgentContext::default() };
    let (_, sink) = recorder();
    let started = std::time::Instant::now();
    let added =
        run_agent_loop(vec![Message::user("go")], &mut context, &config(stream_fn), sink, CancellationToken::new())
            .await;
    assert!(started.elapsed() < Duration::from_millis(500), "tools did not run in parallel");
    let order: Vec<_> = added
        .iter()
        .filter_map(|message| match message {
            Message::ToolResult(result) => Some(result.tool_call_id.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(order, ["a", "b", "c"]);
}

#[tokio::test]
async fn sequential_mode_runs_one_tool_at_a_time() {
    let calls = [("a", "echo", json!({"text": "a"})), ("b", "echo", json!({"text": "b"}))];
    let (_, stream_fn) = faux(vec![FauxResponse::tool_calls(&calls), FauxResponse::text("ok")]);
    let tool = Arc::new(EchoTool {
        name: "echo",
        calls: AtomicUsize::new(0),
        delay: Duration::from_millis(150),
        sequential: true,
    });
    let mut context = AgentContext { tools: vec![tool], ..AgentContext::default() };
    let (_, sink) = recorder();
    let started = std::time::Instant::now();
    run_agent_loop(vec![Message::user("go")], &mut context, &config(stream_fn), sink, CancellationToken::new()).await;
    assert!(started.elapsed() >= Duration::from_millis(300));
}

#[tokio::test]
async fn hooks_block_and_rewrite_results() {
    let (_, stream_fn) = faux(vec![
        FauxResponse::tool_calls(&[("a", "echo", json!({"text": "keep"})), ("b", "echo", json!({"text": "block"}))]),
        FauxResponse::text("ok"),
    ]);
    let tool = EchoTool::new(Duration::ZERO);
    let mut context = AgentContext { tools: vec![tool.clone()], ..AgentContext::default() };
    let mut config = config(stream_fn);
    config.before_tool_call = Some(Arc::new(|input, _| {
        let block = input.args["text"] == "block";
        async move {
            block.then(|| BeforeToolCallResult {
                block: true,
                reason: Some("denied".into()),
                terminate: false,
                args: None,
            })
        }
        .boxed()
    }));
    config.after_tool_call = Some(Arc::new(|input, _| {
        let text = format!("{}!", input.result.content[0].as_text().unwrap_or_default());
        async move {
            Some(pi_agent::AfterToolCallResult {
                content: Some(vec![pi_ai::ContentBlock::text(text)]),
                ..Default::default()
            })
        }
        .boxed()
    }));
    let (_, sink) = recorder();
    let added = run_agent_loop(vec![Message::user("go")], &mut context, &config, sink, CancellationToken::new()).await;
    assert_eq!(tool.calls.load(Ordering::SeqCst), 1);
    let texts: Vec<_> = added
        .iter()
        .filter_map(|message| match message {
            Message::ToolResult(result) => Some((result.content[0].as_text().unwrap().to_string(), result.is_error)),
            _ => None,
        })
        .collect();
    assert_eq!(texts, [("keep!".to_string(), false), ("denied".to_string(), true)]);
}

#[tokio::test]
async fn truncated_responses_do_not_execute_tool_calls() {
    let mut truncated = FauxResponse::tool_call("a", "echo", json!({"text": "x"}));
    if let FauxResponse::Message { stop, .. } = &mut truncated {
        *stop = StopReason::Length;
    }
    let (_, stream_fn) = faux(vec![truncated, FauxResponse::text("ok")]);
    let tool = EchoTool::new(Duration::ZERO);
    let mut context = AgentContext { tools: vec![tool.clone()], ..AgentContext::default() };
    let (_, sink) = recorder();
    let added =
        run_agent_loop(vec![Message::user("go")], &mut context, &config(stream_fn), sink, CancellationToken::new())
            .await;
    assert_eq!(tool.calls.load(Ordering::SeqCst), 0);
    // The context declares no tools yet, so the loop announces the loadout first.
    assert!(matches!(&added[0], Message::System(system) if system.tools_added.as_ref().unwrap()[0].name == "echo"));
    assert!(
        matches!(&added[3], Message::ToolResult(result) if result.is_error && result.content[0].as_text().unwrap().contains("output token limit"))
    );
}

#[tokio::test]
async fn cancellation_ends_the_run_as_aborted() {
    let (_, stream_fn) = faux(vec![FauxResponse::Hang]);
    let mut context = AgentContext::default();
    let (events, sink) = recorder();
    let cancel = CancellationToken::new();
    let trigger = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        trigger.cancel();
    });
    let added = run_agent_loop(vec![Message::user("go")], &mut context, &config(stream_fn), sink, cancel).await;
    assert!(matches!(added.last(), Some(Message::Assistant(message)) if message.stop_reason == StopReason::Aborted));
    assert_eq!(kinds(&events.lock().unwrap()).last().map(String::as_str), Some("agent_end"));
}

#[tokio::test]
async fn agent_steering_and_follow_up_queues() {
    let (provider, stream_fn) = faux(vec![
        FauxResponse::tool_call("a", "echo", json!({"text": "x"})),
        FauxResponse::text("after steering"),
        FauxResponse::text("after follow-up"),
    ]);
    let agent = Agent::new(FauxProvider::model());
    agent.update_state(|state| state.tools = vec![EchoTool::new(Duration::from_millis(100))]);
    agent.set_hooks(AgentHooks { stream_fn: Some(stream_fn), ..AgentHooks::default() });
    let steering_agent = agent.clone();
    agent.subscribe(move |event| {
        if matches!(event, AgentEvent::ToolExecutionStart { .. }) {
            steering_agent.steer(Message::user("steer"));
            steering_agent.follow_up(Message::user("follow"));
        }
    });
    agent.prompt("go", vec![]).await.unwrap();
    let requests = provider.requests();
    assert_eq!(requests.len(), 3);
    let last_user = |index: usize| match requests[index]
        .messages
        .iter()
        .rev()
        .find(|message| matches!(message, Message::User(_)))
    {
        Some(Message::User(user)) => user.content.text(),
        _ => String::new(),
    };
    assert_eq!(last_user(1), "steer");
    assert_eq!(last_user(2), "follow");
    let state = agent.state();
    assert!(!state.is_streaming && !agent.is_running());
    // The tool declaration, then user, assistant, tool result, steer, assistant, follow-up, assistant.
    assert_eq!(state.messages.len(), 8);
}

#[tokio::test]
async fn agent_rejects_concurrent_prompts_and_records_errors() {
    let (_, stream_fn) = faux(vec![FauxResponse::Hang, FauxResponse::Error("boom".into())]);
    let agent = Agent::new(FauxProvider::model());
    agent.set_hooks(AgentHooks { stream_fn: Some(stream_fn), ..AgentHooks::default() });
    let running = agent.clone();
    let run = tokio::spawn(async move { running.prompt("first", vec![]).await });
    while !agent.is_running() {
        tokio::task::yield_now().await;
    }
    assert!(agent.prompt("second", vec![]).await.is_err());
    agent.abort();
    run.await.unwrap().unwrap();
    agent.wait_for_idle().await;
    agent.prompt("third", vec![]).await.unwrap();
    assert_eq!(agent.state().error_message.as_deref(), Some("boom"));
}

fn deepseek_config(stream_fn: StreamFn) -> AgentLoopConfig {
    let mut config = config(stream_fn);
    config.model.id = "deepseek-v4.1-flash".into();
    config.model.provider = "opencode-go".into();
    config.reasoning = Some(ThinkingLevel::High);
    config
}

#[tokio::test]
async fn loop_guard_interrupts_an_open_stream_and_keeps_reasoning_and_tools_from_completed_turns() {
    let call = FauxResponse::tool_call("c1", "echo", json!({"text": "evidence"}));
    let FauxResponse::Message { mut content, stop } = call else { unreachable!() };
    content.insert(
        0,
        ContentBlock::Thinking {
            thinking: "Inspect the relevant evidence.".into(),
            thinking_signature: Some("reasoning_content".into()),
            redacted: false,
        },
    );
    let (provider, fallback_stream) = faux(vec![FauxResponse::Message { content, stop }, FauxResponse::text("done")]);
    let attempts = Arc::new(AtomicUsize::new(0));
    let cancelled = Arc::new(Mutex::new(None));
    let stream_fn: StreamFn = Arc::new({
        let (attempts, cancelled) = (attempts.clone(), cancelled.clone());
        move |model, request, options| {
            if attempts.fetch_add(1, Ordering::SeqCst) != 1 {
                return fallback_stream(model, request, options);
            }
            *cancelled.lock().unwrap() = Some(options.cancel.clone());
            let (sender, stream) = event_channel();
            let mut builder = MessageBuilder::new(model, sender);
            builder.start();
            for _ in 0..30 {
                builder.thinking_delta("Check the same possibility again before answering. ");
            }
            tokio::spawn(async move {
                options.cancel.cancelled().await;
                builder.finish(StopReason::Aborted);
            });
            stream
        }
    });
    let tool = EchoTool::new(Duration::ZERO);
    let prompt = Message::System(SystemMessage {
        content: UserContent::Text("Persona".into()),
        sections: None,
        tools_added: None,
        tools_removed: None,
        timestamp: 0,
    });
    let mut context = AgentContext { messages: vec![prompt.clone()], tools: vec![tool.clone()], ..Default::default() };
    let cancel = CancellationToken::new();
    let (events, sink) = recorder();
    let added = tokio::time::timeout(
        Duration::from_secs(2),
        run_agent_loop(vec![Message::user("go")], &mut context, &deepseek_config(stream_fn), sink, cancel.clone()),
    )
    .await
    .expect("the repetitive response never completes on its own");

    assert_eq!(attempts.load(Ordering::SeqCst), 3);
    assert!(cancelled.lock().unwrap().as_ref().unwrap().is_cancelled());
    assert!(!cancel.is_cancelled());
    assert_eq!(tool.calls.load(Ordering::SeqCst), 1);
    assert_eq!(context.messages.first(), Some(&prompt));
    let requests = provider.requests();
    let recovered = requests.last().unwrap();
    let Message::System(system) = &recovered.messages[0] else { panic!("expected the system prompt") };
    assert_eq!(system.content.text(), "Persona");
    assert!(recovered.messages.iter().any(|message| matches!(
        message,
        Message::Assistant(msg) if msg.stop_reason == StopReason::ToolUse
            && matches!(&msg.content[0], ContentBlock::Thinking { thinking, .. } if thinking == "Inspect the relevant evidence.")
    )));
    assert!(
        recovered
            .messages
            .iter()
            .any(|message| matches!(message, Message::ToolResult(result) if result.tool_call_id == "c1"))
    );
    assert!(
        matches!(recovered.messages.last(), Some(Message::User(user)) if user.content.text().contains("Dusk loop recovery"))
    );
    assert!(matches!(added.last(), Some(Message::Assistant(msg)) if msg.text() == "done"));
    let events = events.lock().unwrap();
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, AgentEvent::MessageEnd { message: Message::Assistant(_) }))
            .count(),
        2
    );
}

#[tokio::test]
async fn loop_guard_retries_one_tool_cycle_and_stops_before_another_request() {
    for period in [["a", "a"], ["a", "b"]] {
        let repetitions = if period[0] == period[1] { 4 } else { 7 };
        let responses = (0..repetitions)
            .map(|i| FauxResponse::tool_call(&format!("c{i}"), "echo", json!({"text": period[i % 2]})))
            .collect();
        let (provider, stream_fn) = faux(responses);
        let tool = EchoTool::new(Duration::ZERO);
        let mut context =
            AgentContext { system_prompt: Some("system".into()), tools: vec![tool.clone()], ..Default::default() };
        let added = run_agent_loop(
            vec![Message::user("go")],
            &mut context,
            &deepseek_config(stream_fn),
            pi_agent::sync_sink(|_| {}),
            CancellationToken::new(),
        )
        .await;
        let requests = provider.requests();
        assert_eq!(requests.len(), repetitions);
        assert_eq!(tool.calls.load(Ordering::SeqCst), repetitions);
        assert_eq!(requests.last().unwrap().system_prompt.as_deref(), Some("system"));
        assert!(matches!(
            requests.last().unwrap().messages.last(),
            Some(Message::User(user)) if user.content.text().contains("same results")
        ));
        assert!(added.iter().filter(|message| matches!(message, Message::ToolResult(_))).count() == repetitions);
        assert!(matches!(added.last(), Some(Message::Assistant(msg)) if msg.stop_reason == StopReason::Error
            && pi_agent::agent_loop::loop_guard_stop(msg).is_some()
            && !pi_ai::retry::is_retryable_assistant_error(msg)));
    }
}

#[tokio::test]
async fn loop_guard_reuses_the_same_recovery_allowance_for_text_and_tools() {
    let (provider, stream_fn) = faux(vec![
        FauxResponse::tool_call("c1", "echo", json!({"text": "same"})),
        FauxResponse::tool_call("c2", "echo", json!({"text": "same"})),
        FauxResponse::tool_call("c3", "echo", json!({"text": "same"})),
        FauxResponse::text("We should reconsider exactly the same issue again. ".repeat(48)),
        FauxResponse::text("unexpected third chance"),
    ]);
    let mut context = AgentContext {
        system_prompt: Some("system".into()),
        tools: vec![EchoTool::new(Duration::ZERO)],
        ..Default::default()
    };
    let added = run_agent_loop(
        vec![Message::user("go")],
        &mut context,
        &deepseek_config(stream_fn),
        pi_agent::sync_sink(|_| {}),
        CancellationToken::new(),
    )
    .await;
    assert_eq!(provider.requests().len(), 4);
    assert!(matches!(added.last(), Some(Message::Assistant(msg)) if msg.stop_reason == StopReason::Error
        && pi_agent::agent_loop::loop_guard_stop(msg).is_some_and(|error| error.contains("The model repeated its output."))));
}

#[tokio::test]
async fn loop_guard_uses_the_alternative_for_one_request() {
    let (provider, stream_fn) = faux(vec![
        FauxResponse::text("Review the same possibility before answering. ".repeat(40)),
        FauxResponse::tool_call("recovery", "echo", json!({"text": "evidence"})),
        FauxResponse::text("done"),
    ]);
    let asked = Arc::new(Mutex::new(Vec::new()));
    let observed = asked.clone();
    let mut config = deepseek_config(Arc::new(move |model, request, options| {
        observed.lock().unwrap().push((model.id.clone(), options.reasoning));
        stream_fn(model, request, options)
    }));
    config.loop_recovery_model =
        Some(Arc::new(|model, _| Some(pi_ai::Model { id: "hy4-flash-free".into(), ..model.clone() })));
    let mut context = AgentContext {
        system_prompt: Some("system".into()),
        tools: vec![EchoTool::new(Duration::ZERO)],
        ..Default::default()
    };
    let added = run_agent_loop(
        vec![Message::user("go")],
        &mut context,
        &config,
        pi_agent::sync_sink(|_| {}),
        CancellationToken::new(),
    )
    .await;
    assert_eq!(
        *asked.lock().unwrap(),
        [
            ("deepseek-v4.1-flash".into(), Some(ThinkingLevel::High)),
            ("hy4-flash-free".into(), None),
            ("deepseek-v4.1-flash".into(), Some(ThinkingLevel::High)),
        ]
    );
    assert!(
        matches!(provider.requests()[2].messages.last(), Some(Message::ToolResult(result)) if result.tool_call_id == "recovery")
    );
    assert!(matches!(added.last(), Some(Message::Assistant(msg)) if msg.text() == "done"));
}

#[tokio::test]
async fn loop_guard_caps_deepseek_reasoning_only_for_the_recovery_request() {
    let (_, stream_fn) = faux(vec![
        FauxResponse::text("Review exactly the same possibility again before answering. ".repeat(40)),
        FauxResponse::tool_call("verify", "echo", json!({"text": "verified"})),
        FauxResponse::text("done"),
        FauxResponse::text("next task"),
    ]);
    let levels = Arc::new(Mutex::new(Vec::new()));
    let observed = levels.clone();
    let config = deepseek_config(Arc::new(move |model, request, options| {
        observed.lock().unwrap().push(options.reasoning);
        stream_fn(model, request, options)
    }));
    let agent = Agent::new(config.model);
    agent.update_state(|state| {
        state.thinking_level = ThinkingLevel::Max;
        state.tools = vec![EchoTool::new(Duration::ZERO)];
    });
    agent.set_hooks(AgentHooks { stream_fn: config.stream_fn, ..Default::default() });
    agent.prompt("go", vec![]).await.unwrap();
    agent.prompt("new task", vec![]).await.unwrap();
    assert_eq!(
        *levels.lock().unwrap(),
        [Some(ThinkingLevel::Max), Some(ThinkingLevel::Low), Some(ThinkingLevel::Max), Some(ThinkingLevel::Max)]
    );
    assert_eq!(agent.state().thinking_level, ThinkingLevel::Max);
}

#[tokio::test]
async fn loop_advisor_supplies_one_private_instruction_and_resumes_the_same_turn() {
    let (provider, stream_fn) = faux(vec![
        FauxResponse::tool_call("c1", "echo", json!({"text": "manifest written"})),
        FauxResponse::text("We should review the exact same possibility again. ".repeat(40)),
        FauxResponse::text("Run the existing build command."),
        FauxResponse::tool_call("check", "echo", json!({"text": "build passed"})),
        FauxResponse::text("Done and verified."),
    ]);
    let options = Arc::new(Mutex::new(Vec::new()));
    let observed = options.clone();
    let mut config = deepseek_config(Arc::new(move |model, request, options| {
        observed.lock().unwrap().push((model.id.clone(), options.max_tokens, options.reasoning, options.max_retries));
        stream_fn(model, request, options)
    }));
    let billed = Arc::new(AtomicUsize::new(0));
    let count = billed.clone();
    config.loop_advisor = Some(Arc::new(move |_| {
        count.fetch_add(1, Ordering::SeqCst);
    }));
    config.loop_recovery_model = Some(Arc::new(|model, _| Some(pi_ai::Model { id: "other".into(), ..model.clone() })));
    let mut context = AgentContext {
        system_prompt: Some("main persona".into()),
        tools: vec![EchoTool::new(Duration::ZERO)],
        ..Default::default()
    };
    let (_, sink) = recorder();
    let added =
        run_agent_loop(vec![Message::user("Finish the app")], &mut context, &config, sink, CancellationToken::new())
            .await;
    let requests = provider.requests();
    assert_eq!(requests.len(), 5);
    assert_eq!(billed.load(Ordering::SeqCst), 1);
    let advisor = &requests[2];
    assert_eq!(advisor.messages.len(), 1);
    assert!(advisor.tools.is_empty());
    assert!(!advisor.system_prompt.as_deref().unwrap().contains("main persona"));
    let Message::User(msg) = &advisor.messages[0] else { panic!("expected recovery evidence") };
    assert!(msg.content.text().contains("manifest written"));
    assert!(msg.content.text().contains("Finish the app"));
    assert!(msg.content.text().contains("arguments"));
    assert_eq!(requests[3].system_prompt.as_deref(), Some("main persona"));
    assert!(matches!(
        requests[3].messages.last(),
        Some(Message::User(user)) if user.content.text().contains("Run the existing build command.")
    ));
    assert!(
        requests[3]
            .messages
            .iter()
            .any(|message| matches!(message, Message::ToolResult(result) if result.tool_call_id == "c1"))
    );
    assert!(
        added
            .iter()
            .filter_map(|message| match message {
                Message::Assistant(msg) => Some(msg.text()),
                _ => None,
            })
            .all(|reply| reply != "Run the existing build command.")
    );
    assert!(matches!(added.last(), Some(Message::Assistant(msg)) if msg.text() == "Done and verified."));
    let options = options.lock().unwrap();
    assert!(options.iter().all(|options| options.0 == "deepseek-v4.1-flash"));
    assert_eq!(options[2], ("deepseek-v4.1-flash".into(), Some(512), Some(ThinkingLevel::Low), Some(0)));
}

#[tokio::test]
async fn loop_advisor_failure_uses_existing_recovery_without_adding_a_turn() {
    let (provider, stream_fn) = faux(vec![
        FauxResponse::text("We should review the exact same possibility again. ".repeat(40)),
        FauxResponse::Error("advisor unavailable".into()),
        FauxResponse::text("Recovered."),
    ]);
    let mut config = deepseek_config(stream_fn);
    config.loop_advisor = Some(Arc::new(|_| {}));
    let mut context = AgentContext { system_prompt: Some("main persona".into()), ..Default::default() };
    let added = run_agent_loop(
        vec![Message::user("Finish the app")],
        &mut context,
        &config,
        pi_agent::sync_sink(|_| {}),
        CancellationToken::new(),
    )
    .await;
    assert_eq!(provider.requests().len(), 3);
    assert_eq!(added.len(), 2);
    assert!(matches!(added.last(), Some(Message::Assistant(msg)) if msg.text() == "Recovered."));
}

#[tokio::test]
async fn loop_guard_requires_repetition_instead_of_reasoning_length_alone() {
    let varied = (0..1_200).map(|n| format!("Considering a distinct possibility numbered {n}.\n")).collect::<String>();
    assert!(varied.len() > 48 * 1024);
    let repeated = "We should review the exact same possibility again. ";
    for loops in [false, true] {
        let mut thinking = varied.clone();
        if loops {
            for n in 0..25 {
                thinking.push_str(&repeated.repeat(4));
                thinking.push_str(&format!("This is a minor variation numbered {n}. "));
            }
        }
        let (provider, fallback_stream) = faux(vec![FauxResponse::text("recovered")]);
        let stream_fn: StreamFn = Arc::new(move |model, request, options| {
            let is_recovery = matches!(
                request.messages.last(),
                Some(Message::User(user)) if user.content.text().contains("Dusk loop recovery")
            );
            if is_recovery {
                return fallback_stream(model, request, options);
            }
            let (sender, stream) = event_channel();
            let mut builder = MessageBuilder::new(model, sender);
            builder.start();
            builder.thinking_delta(&thinking);
            builder.text_delta("completed");
            builder.finish(StopReason::Stop);
            stream
        });
        let mut context = AgentContext { system_prompt: Some("system".into()), ..Default::default() };
        let added = run_agent_loop(
            vec![Message::user("go")],
            &mut context,
            &deepseek_config(stream_fn),
            pi_agent::sync_sink(|_| {}),
            CancellationToken::new(),
        )
        .await;
        let requests = provider.requests();
        if loops {
            assert_eq!(requests.len(), 1);
            assert_eq!(requests[0].system_prompt.as_deref(), Some("system"));
            assert!(matches!(
                requests[0].messages.last(),
                Some(Message::User(user)) if user.content.text().contains("repeatedly revisited the same reasoning")
            ));
        } else {
            assert!(requests.is_empty());
        }
        let expected = if loops { "recovered" } else { "completed" };
        assert!(matches!(added.last(), Some(Message::Assistant(msg)) if msg.text() == expected));
    }
}

#[tokio::test]
async fn loop_advisor_checks_cost_before_and_after_its_request() {
    for spend_in_advisor in [false, true] {
        let (provider, stream_fn) = faux(vec![
            FauxResponse::text("Review exactly the same possibility again before answering. ".repeat(40)),
            FauxResponse::text("Run a verification."),
            FauxResponse::text("Unexpected request."),
        ]);
        let spent = Arc::new(AtomicUsize::new(usize::from(!spend_in_advisor)));
        let observed = spent.clone();
        let mut config = deepseek_config(stream_fn);
        config.loop_advisor = Some(Arc::new(move |_| {
            observed.store(1, Ordering::SeqCst);
        }));
        config.loop_recovery_limit = Some(Arc::new(move || spent.load(Ordering::SeqCst) > 0));
        let mut context = AgentContext { system_prompt: Some("system".into()), ..Default::default() };
        let added = run_agent_loop(
            vec![Message::user("go")],
            &mut context,
            &config,
            pi_agent::sync_sink(|_| {}),
            CancellationToken::new(),
        )
        .await;
        assert_eq!(provider.requests().len(), if spend_in_advisor { 2 } else { 1 });
        assert_eq!(added.len(), 2);
        assert!(matches!(added.last(), Some(Message::Assistant(msg)) if msg.stop_reason == StopReason::Aborted));
    }
}

#[tokio::test]
async fn loop_guard_allows_verification_after_successful_edits_and_fenced_output() {
    let code = format!("```rust\n{}```", "assert!(result.is_ok());\n".repeat(100));
    let (provider, stream_fn) = faux(vec![
        FauxResponse::tool_call("c1", "echo", json!({"text": "test passed"})),
        FauxResponse::tool_call("c2", "edit", json!({"text": "changed"})),
        FauxResponse::tool_call("c3", "echo", json!({"text": "test passed"})),
        FauxResponse::tool_call("c4", "edit", json!({"text": "changed"})),
        FauxResponse::tool_call("c5", "echo", json!({"text": "test passed"})),
        FauxResponse::tool_call("c6", "edit", json!({"text": "changed"})),
        FauxResponse::text(&code),
    ]);
    let mut context = AgentContext {
        system_prompt: Some("system".into()),
        tools: vec![
            EchoTool::new(Duration::ZERO),
            Arc::new(EchoTool { name: "edit", calls: AtomicUsize::new(0), delay: Duration::ZERO, sequential: false }),
        ],
        ..Default::default()
    };
    let added = run_agent_loop(
        vec![Message::user("go")],
        &mut context,
        &deepseek_config(stream_fn),
        pi_agent::sync_sink(|_| {}),
        CancellationToken::new(),
    )
    .await;
    assert_eq!(provider.requests().len(), 7);
    assert!(provider.requests().iter().all(|request| request.system_prompt.as_deref() == Some("system")));
    assert!(matches!(added.last(), Some(Message::Assistant(msg)) if msg.text() == code));
}

struct SequenceTool {
    name: &'static str,
    outputs: Mutex<std::collections::VecDeque<Result<String, String>>>,
}

impl SequenceTool {
    fn new(name: &'static str, outputs: Vec<Result<&str, &str>>) -> Arc<Self> {
        Arc::new(Self {
            name,
            outputs: Mutex::new(
                outputs.into_iter().map(|entry| entry.map(str::to_string).map_err(str::to_string)).collect(),
            ),
        })
    }
}

#[async_trait]
impl AgentTool for SequenceTool {
    fn name(&self) -> &str {
        self.name
    }

    fn description(&self) -> &str {
        "Return queued outputs or errors."
    }

    fn parameters(&self) -> Value {
        json!({"type": "object"})
    }

    async fn execute(
        &self,
        _tool_call_id: &str,
        _args: Value,
        _cancel: CancellationToken,
        _on_update: ToolUpdateCallback,
    ) -> anyhow::Result<AgentToolResult> {
        match self.outputs.lock().unwrap().pop_front().unwrap_or(Ok(String::new())) {
            Ok(text) => Ok(AgentToolResult::text(text)),
            Err(err) => Ok(AgentToolResult::error(err)),
        }
    }
}

#[tokio::test]
async fn loop_guard_matches_deepseek_v4_1_flash_variants_across_providers() {
    let repeated = "We should check the same possibility again before answering. ".repeat(40);
    for (provider_name, model_id, expected_enabled) in [
        ("opencode-go", "deepseek-v4.1-flash", true),
        ("opencode-go", "deepseek-v4.1-flash-free", true),
        ("forty", "deepseek-v4.1-flash-1017", true),
        ("openrouter", "deepseek/deepseek-v4.1-flash:free", true),
        ("openrouter", "deepseek/deepseek-v4.1-flash-1017-fast", true),
        ("together", "deepseek-ai/DeepSeek-V4.1-Flash-1017", true),
        ("fireworks", "deepseek-v4p1-flash-1017-spot", true),
        ("vertex", "deepseek-v4-1-flash-1017", true),
        ("opencode-go", "deepseek-v4-flash", false),
        ("anthropic", "claude-opus-4-8", false),
        ("openai-codex", "gpt-5.4", false),
    ] {
        let (provider, stream_fn) = faux(vec![FauxResponse::text(&repeated), FauxResponse::text("recovered")]);
        let mut cfg = config(stream_fn);
        cfg.model.provider = provider_name.into();
        cfg.model.id = model_id.into();
        let mut context = AgentContext { system_prompt: Some("system".into()), ..Default::default() };
        let added = run_agent_loop(
            vec![Message::user("go")],
            &mut context,
            &cfg,
            pi_agent::sync_sink(|_| {}),
            CancellationToken::new(),
        )
        .await;
        if expected_enabled {
            assert_eq!(provider.requests().len(), 2, "{provider_name}/{model_id} should trigger recovery");
            assert!(matches!(added.last(), Some(Message::Assistant(msg)) if msg.text() == "recovered"));
        } else {
            assert_eq!(provider.requests().len(), 1, "{provider_name}/{model_id} should not trigger loop guard");
            assert!(matches!(added.last(), Some(Message::Assistant(msg)) if msg.text() == repeated));
        }
    }
}

#[tokio::test]
async fn loop_guard_allows_subagent_polling_tools() {
    let (provider, stream_fn) = faux(vec![
        FauxResponse::tool_call("c1", "list_subagents", json!({})),
        FauxResponse::tool_call("c2", "list_subagents", json!({})),
        FauxResponse::tool_call("c3", "list_subagents", json!({})),
        FauxResponse::tool_call("c4", "get_subagent_result", json!({"id": "w1"})),
        FauxResponse::tool_call("c5", "get_subagent_result", json!({"id": "w1"})),
        FauxResponse::tool_call("c6", "get_subagent_result", json!({"id": "w1"})),
        FauxResponse::text("subagent done"),
    ]);
    let mut context = AgentContext {
        system_prompt: Some("system".into()),
        tools: vec![
            Arc::new(EchoTool {
                name: "list_subagents",
                calls: AtomicUsize::new(0),
                delay: Duration::ZERO,
                sequential: false,
            }),
            Arc::new(EchoTool {
                name: "get_subagent_result",
                calls: AtomicUsize::new(0),
                delay: Duration::ZERO,
                sequential: false,
            }),
        ],
        ..Default::default()
    };
    let added = run_agent_loop(
        vec![Message::user("wait")],
        &mut context,
        &deepseek_config(stream_fn),
        pi_agent::sync_sink(|_| {}),
        CancellationToken::new(),
    )
    .await;
    assert_eq!(provider.requests().len(), 7);
    assert!(matches!(added.last(), Some(Message::Assistant(msg)) if msg.text() == "subagent done"));
}

#[tokio::test]
async fn loop_guard_catches_period_3_and_volatile_timing_tool_loops() {
    // Volatile timestamps & durations in identical tool calls must still hash equal.
    let (provider, stream_fn) = faux(vec![
        FauxResponse::tool_call("c1", "bash", json!({"command": "cargo test"})),
        FauxResponse::tool_call("c2", "bash", json!({"command": "cargo test"})),
        FauxResponse::tool_call("c3", "bash", json!({"command": "cargo test"})),
        FauxResponse::text("recovered timing"),
    ]);
    let bash = SequenceTool::new(
        "bash",
        vec![
            Ok("[04:41:05] test result: ok. finished in 0.12s (42ms)"),
            Ok("[04:41:09] test result: ok. finished in 0.48s (51ms)"),
            Ok("[04:41:14] test result: ok. finished in 1.03s (64ms)"),
        ],
    );
    let mut context = AgentContext { system_prompt: Some("system".into()), tools: vec![bash], ..Default::default() };
    let added = run_agent_loop(
        vec![Message::user("check")],
        &mut context,
        &deepseek_config(stream_fn),
        pi_agent::sync_sink(|_| {}),
        CancellationToken::new(),
    )
    .await;
    assert_eq!(provider.requests().len(), 4);
    assert!(matches!(
        provider.requests().last().unwrap().messages.last(),
        Some(Message::User(user)) if user.content.text().contains("same results")
    ));
    assert!(matches!(added.last(), Some(Message::Assistant(msg)) if msg.text() == "recovered timing"));

    // Period-3 cycle (a -> b -> c repeated 3x) must trigger recovery on turn 10.
    let mut responses: Vec<FauxResponse> = (0..9)
        .map(|i| {
            let label = ["a", "b", "c"][i % 3];
            FauxResponse::tool_call(&format!("c{i}"), "echo", json!({"text": label}))
        })
        .collect();
    responses.push(FauxResponse::text("recovered period 3"));
    let (provider, stream_fn) = faux(responses);
    let mut context = AgentContext {
        system_prompt: Some("system".into()),
        tools: vec![EchoTool::new(Duration::ZERO)],
        ..Default::default()
    };
    let added = run_agent_loop(
        vec![Message::user("go")],
        &mut context,
        &deepseek_config(stream_fn),
        pi_agent::sync_sink(|_| {}),
        CancellationToken::new(),
    )
    .await;
    assert_eq!(provider.requests().len(), 10);
    assert!(matches!(
        provider.requests().last().unwrap().messages.last(),
        Some(Message::User(user)) if user.content.text().contains("same results")
    ));
    assert!(matches!(added.last(), Some(Message::Assistant(msg)) if msg.text() == "recovered period 3"));
}

#[tokio::test]
async fn loop_guard_catches_repeated_error_streak_across_tweaked_args_and_edits() {
    // Even with tweaked command args and interleaved successful edits (edit-revert ping-pong),
    // 4 consecutive identical normalized errors from bash must trigger loop recovery.
    let (provider, stream_fn) = faux(vec![
        FauxResponse::tool_call("b1", "bash", json!({"command": "cargo test --v1"})),
        FauxResponse::tool_call("e1", "edit", json!({"text": "try 1"})),
        FauxResponse::tool_call("b2", "bash", json!({"command": "cargo test --v2"})),
        FauxResponse::tool_call("e2", "edit", json!({"text": "revert 1"})),
        FauxResponse::tool_call("b3", "bash", json!({"command": "cargo test --v3"})),
        FauxResponse::tool_call("e3", "edit", json!({"text": "try 2"})),
        FauxResponse::tool_call("b4", "bash", json!({"command": "cargo test --v4"})),
        FauxResponse::text("recovered from error streak"),
    ]);
    let bash = SequenceTool::new(
        "bash",
        vec![
            Err("error[E0308]: mismatched types in 0.11s"),
            Err("error[E0308]: mismatched types in 0.24s"),
            Err("error[E0308]: mismatched types in 0.19s"),
            Err("error[E0308]: mismatched types in 0.31s"),
        ],
    );
    let edit =
        Arc::new(EchoTool { name: "edit", calls: AtomicUsize::new(0), delay: Duration::ZERO, sequential: false });
    let mut context =
        AgentContext { system_prompt: Some("system".into()), tools: vec![bash, edit], ..Default::default() };
    let added = run_agent_loop(
        vec![Message::user("fix build")],
        &mut context,
        &deepseek_config(stream_fn),
        pi_agent::sync_sink(|_| {}),
        CancellationToken::new(),
    )
    .await;
    assert_eq!(provider.requests().len(), 8);
    assert!(matches!(
        provider.requests().last().unwrap().messages.last(),
        Some(Message::User(user)) if user.content.text().contains("Dusk loop recovery")
    ));
    assert!(matches!(added.last(), Some(Message::Assistant(msg)) if msg.text() == "recovered from error streak"));
}

#[tokio::test]
async fn loop_guard_resets_recovery_allowance_after_real_progress() {
    let repeated = "We should reconsider the exact same issue again. ".repeat(40);
    let (provider, stream_fn) = faux(vec![
        FauxResponse::text(&repeated),
        FauxResponse::tool_call("e1", "edit", json!({"text": "real fix"})),
        FauxResponse::text(&repeated),
        FauxResponse::text("recovered twice"),
    ]);
    let edit =
        Arc::new(EchoTool { name: "edit", calls: AtomicUsize::new(0), delay: Duration::ZERO, sequential: false });
    let mut context = AgentContext { system_prompt: Some("system".into()), tools: vec![edit], ..Default::default() };
    let added = run_agent_loop(
        vec![Message::user("fix it")],
        &mut context,
        &deepseek_config(stream_fn),
        pi_agent::sync_sink(|_| {}),
        CancellationToken::new(),
    )
    .await;
    assert_eq!(provider.requests().len(), 4);
    assert!(matches!(added.last(), Some(Message::Assistant(msg)) if msg.text() == "recovered twice"));
}

#[tokio::test]
async fn loop_guard_resumes_prose_detection_after_closing_code_fence() {
    let fenced_then_loop = format!(
        "```rust\n{}```\n{}",
        "assert!(result.is_ok());\n".repeat(40),
        "We should check the exact same prose sentence again before replying. ".repeat(40)
    );
    let (provider, stream_fn) =
        faux(vec![FauxResponse::text(&fenced_then_loop), FauxResponse::text("recovered prose")]);
    let mut context = AgentContext { system_prompt: Some("system".into()), ..Default::default() };
    let added = run_agent_loop(
        vec![Message::user("explain")],
        &mut context,
        &deepseek_config(stream_fn),
        pi_agent::sync_sink(|_| {}),
        CancellationToken::new(),
    )
    .await;
    assert_eq!(provider.requests().len(), 2);
    assert!(matches!(added.last(), Some(Message::Assistant(msg)) if msg.text() == "recovered prose"));
}

#[tokio::test]
async fn loop_guard_catches_bulleted_stagnant_reasoning_after_24kib() {
    let varied = (0..650).map(|n| format!("Considering a distinct possibility numbered {n}.\n")).collect::<String>();
    assert!(varied.len() > 24 * 1024 && varied.len() < 48 * 1024);
    let mut thinking = varied;
    for n in 0..20 {
        thinking.push_str("- Wait, let me double check the same configuration file again\n".repeat(4).as_str());
        thinking.push_str(&format!("- Minor distinct tangent bullet numbered {n}\n"));
    }
    let (provider, fallback_stream) = faux(vec![FauxResponse::text("recovered bullets")]);
    let stream_fn: StreamFn = Arc::new(move |model, request, options| {
        let is_recovery = matches!(
            request.messages.last(),
            Some(Message::User(user)) if user.content.text().contains("Dusk loop recovery")
        );
        if is_recovery {
            return fallback_stream(model, request, options);
        }
        let (sender, stream) = event_channel();
        let mut builder = MessageBuilder::new(model, sender);
        builder.start();
        builder.thinking_delta(&thinking);
        builder.text_delta("should not finish");
        builder.finish(StopReason::Stop);
        stream
    });
    let mut context = AgentContext { system_prompt: Some("system".into()), ..Default::default() };
    let added = run_agent_loop(
        vec![Message::user("go")],
        &mut context,
        &deepseek_config(stream_fn),
        pi_agent::sync_sink(|_| {}),
        CancellationToken::new(),
    )
    .await;
    assert_eq!(provider.requests().len(), 1);
    assert!(matches!(
        provider.requests()[0].messages.last(),
        Some(Message::User(user)) if user.content.text().contains("repeatedly revisited the same reasoning")
    ));
    assert!(matches!(added.last(), Some(Message::Assistant(msg)) if msg.text() == "recovered bullets"));
}
