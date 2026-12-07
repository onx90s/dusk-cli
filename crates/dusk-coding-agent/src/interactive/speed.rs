//! Native `speed` run timing, live generation rate, and historical entry rendering.

use std::fmt;
use std::io::{self, Write};
use std::rc::Rc;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use pi_agent::AgentEvent;
use pi_ai::{AssistantMessage, ContentBlock, Message, StopReason};
use pi_tui::{ComponentRef, component};
use serde_json::{Value, json};

use super::components::{CustomEntryRenderer, ThemedText};
use crate::agent_session::{AgentSession, AgentSessionEvent};
use crate::theme::{ThemeColor, theme};

const ENTRY_TYPE: &str = "speed";
const LEGACY_ENTRY_TYPE: &str = "response-timer";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Rate {
    tokens_per_second: u64,
    estimated: bool,
}

impl fmt::Display for Rate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let prefix = if self.estimated { "≈" } else { "" };
        write!(f, "{prefix}{} tok/s", self.tokens_per_second)
    }
}

impl Rate {
    fn new(message: &AssistantMessage, elapsed: Duration) -> Self {
        let (tokens, estimated) = if message.usage.output > 0 {
            (message.usage.output as f64, false)
        } else {
            let characters = estimated_characters(message);
            (characters as f64 / 4.0, characters > 0)
        };
        let elapsed_ms = elapsed.as_millis() as f64;
        let tokens_per_second = if elapsed_ms > 0.0 { (1000.0 * tokens / elapsed_ms).round() as u64 } else { 0 };
        Self { tokens_per_second, estimated }
    }
}

// Count UTF-16 units like JS string.length, without allocating a second copy of tool arguments.
#[derive(Default)]
struct JsonLength(usize);

impl Write for JsonLength {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0 += bytes
            .iter()
            .map(|&byte| match byte {
                0x80..=0xbf => 0,
                0xf0..=0xff => 2,
                _ => 1,
            })
            .sum::<usize>();
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn estimated_characters(message: &AssistantMessage) -> usize {
    message
        .content
        .iter()
        .map(|block| match block {
            ContentBlock::Text { text, .. } => text.encode_utf16().count(),
            ContentBlock::Thinking { thinking, .. } => thinking.encode_utf16().count(),
            ContentBlock::ToolCall(call) => {
                let mut args = JsonLength::default();
                let len = serde_json::to_writer(&mut args, &call.arguments).map_or(0, |()| args.0);
                call.name.encode_utf16().count() + len
            }
            ContentBlock::Image { .. } => 0,
        })
        .sum()
}

#[derive(Default)]
struct SpeedState {
    run_started: Option<Instant>,
    message_started: Option<Instant>,
    last_response_had_error: bool,
    rate: Option<Rate>,
    model: Option<(String, String)>,
}

impl SpeedState {
    fn start_run(&mut self, now: Instant) {
        if self.run_started.is_none() {
            self.run_started = Some(now);
            self.last_response_had_error = false;
            self.rate = None;
        }
    }

    fn start_message(&mut self, now: Instant) {
        self.message_started = Some(now);
        self.rate = Some(Rate::default());
    }

    fn update_message(&mut self, message: &AssistantMessage, now: Instant) {
        if let Some(started) = self.message_started {
            self.rate = Some(Rate::new(message, now.saturating_duration_since(started)));
        }
    }

    fn end_message(&mut self, message: &AssistantMessage, now: Instant) {
        self.update_message(message, now);
        self.message_started = None;
        self.last_response_had_error = message.stop_reason == StopReason::Error;
    }

    fn settle(&mut self, now: Instant, aborted: bool) -> Option<Value> {
        let start = self.run_started.take()?;
        self.message_started = None;
        let elapsed_ms = u64::try_from(now.saturating_duration_since(start).as_millis()).unwrap_or(u64::MAX);
        Some(json!({"elapsedMs": elapsed_ms, "aborted": aborted, "error": self.last_response_had_error}))
    }

    fn select_model(&mut self, provider: &str, id: &str) -> bool {
        if self.model.as_ref().is_some_and(|(old_provider, old_id)| old_provider == provider && old_id == id) {
            return false;
        }
        self.model = Some((provider.to_string(), id.to_string()));
        self.rate = None;
        self.message_started = None;
        true
    }
}

/// Owned by the footer; listens before events cross to the UI so render lag never affects timing.
pub(super) struct SpeedHandle {
    session: Arc<AgentSession>,
    subscription: u64,
    state: Arc<Mutex<SpeedState>>,
}

impl SpeedHandle {
    pub(super) fn attach(session: Arc<AgentSession>, redraw: impl Fn() + Send + Sync + 'static) -> Self {
        let state = Arc::new(Mutex::new(SpeedState {
            model: session.model().map(|model| (model.provider, model.id)),
            ..SpeedState::default()
        }));
        let shared = Arc::downgrade(&state);
        let owner = Arc::downgrade(&session);
        let subscription = session.subscribe(move |event| {
            let Some(shared) = shared.upgrade() else { return };
            let mut state = shared.lock().unwrap_or_else(PoisonError::into_inner);
            match event {
                AgentSessionEvent::Agent(AgentEvent::AgentStart) => state.start_run(Instant::now()),
                AgentSessionEvent::Agent(AgentEvent::MessageStart { message: Message::Assistant(_) }) => {
                    state.start_message(Instant::now());
                }
                AgentSessionEvent::Agent(AgentEvent::MessageUpdate {
                    message: Message::Assistant(message), ..
                }) => {
                    state.update_message(message, Instant::now());
                }
                AgentSessionEvent::Agent(AgentEvent::MessageEnd { message: Message::Assistant(message) }) => {
                    state.end_message(message, Instant::now());
                }
                AgentSessionEvent::AgentSettled { aborted } => {
                    let data = state.settle(Instant::now(), *aborted);
                    drop(state);
                    // Appending emits EntryAppended synchronously and can call this listener again.
                    if let Some(data) = data
                        && let Some(session) = owner.upgrade()
                    {
                        session.append_custom_entry(ENTRY_TYPE, Some(data));
                    }
                }
                AgentSessionEvent::ModelChanged { model } => {
                    let changed = state.select_model(&model.provider, &model.id);
                    drop(state);
                    // The UI bridge already redraws for the other events.
                    if changed {
                        redraw();
                    }
                }
                _ => {}
            }
        });
        Self { session, subscription, state }
    }

    pub(super) fn rate(&self) -> Option<Rate> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner).rate
    }
}

impl Drop for SpeedHandle {
    fn drop(&mut self) {
        self.session.unsubscribe(self.subscription);
    }
}

fn format_duration(elapsed_secs: u64) -> String {
    match elapsed_secs {
        0 => "<1s".into(),
        1..=59 => format!("{elapsed_secs}s"),
        60..=3599 => format!("{}m {}s", elapsed_secs / 60, elapsed_secs % 60),
        _ => format!("{}h {}m {}s", elapsed_secs / 3600, elapsed_secs % 3600 / 60, elapsed_secs % 60),
    }
}

fn entry_duration(entry: &Value) -> Option<String> {
    if !matches!(entry["customType"].as_str(), Some(ENTRY_TYPE | LEGACY_ENTRY_TYPE)) {
        return None;
    }
    let data = entry.get("data").filter(|data| !data.is_null())?;
    let elapsed_secs = data["elapsedMs"].as_f64().map_or(0, |millis| (millis / 1000.0) as u64);
    Some(format_duration(elapsed_secs))
}

/// An entry renderer shared by the live and restored transcript paths.
pub(super) fn entry_renderer(entry: &Value) -> Option<CustomEntryRenderer> {
    let duration = entry_duration(entry)?;
    Some(Rc::new(move |_| {
        let duration = duration.clone();
        Ok(Some(component(ThemedText::new(move || theme().fg(ThemeColor::Dim, &duration), 0, 0)) as ComponentRef))
    }))
}

#[cfg(test)]
mod tests {
    use pi_ai::{ToolCall, Usage};

    use super::*;

    #[test]
    fn speed_rate_prefers_provider_usage_and_rounds() {
        let message = AssistantMessage {
            content: vec![ContentBlock::text("not part of the rate")],
            usage: Usage { output: 17, ..Usage::default() },
            ..AssistantMessage::default()
        };
        assert_eq!(Rate::new(&message, Duration::from_millis(400)).to_string(), "43 tok/s");
        assert_eq!(Rate::new(&message, Duration::ZERO).to_string(), "0 tok/s");
    }

    #[test]
    fn speed_rate_estimates_utf16_text_thinking_and_json_arguments() {
        let mut message = AssistantMessage {
            content: vec![
                ContentBlock::text("a🧪"),
                ContentBlock::Thinking { thinking: "ça".into(), thinking_signature: None, redacted: false },
                ContentBlock::ToolCall(ToolCall {
                    name: "do".into(),
                    arguments: json!({"x": "é🧪\n"}).as_object().unwrap().clone(),
                    ..Default::default()
                }),
                ContentBlock::Image { data: "not counted".into(), mime_type: "image/png".into() },
            ],
            ..AssistantMessage::default()
        };
        // Text 3 + thinking 2 + name 2 + compact JSON 13 UTF-16 units.
        assert_eq!(estimated_characters(&message), 20);
        assert_eq!(Rate::new(&message, Duration::from_millis(500)).to_string(), "≈10 tok/s");
        assert_eq!(Rate::new(&message, Duration::ZERO).to_string(), "≈0 tok/s");
        message.content.clear();
        assert_eq!(Rate::new(&message, Duration::from_secs(1)).to_string(), "0 tok/s");
    }

    #[test]
    fn speed_state_keeps_run_timing_across_retries_and_excludes_idle_from_rate() {
        let start = Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        let mut state = SpeedState::default();
        let mut message = AssistantMessage {
            usage: Usage { output: 80, ..Usage::default() },
            stop_reason: StopReason::Error,
            ..Default::default()
        };
        state.start_run(at(0));
        state.start_message(at(1));
        state.end_message(&message, at(2));
        assert_eq!(state.rate.unwrap().to_string(), "80 tok/s");
        state.update_message(&message, at(30));
        state.start_run(at(30));
        assert_eq!(state.rate.unwrap().to_string(), "80 tok/s");
        state.start_message(at(31));
        assert_eq!(state.rate.unwrap().to_string(), "0 tok/s");
        message.stop_reason = StopReason::Stop;
        state.end_message(&message, at(33));
        assert_eq!(state.settle(at(35), false), Some(json!({"elapsedMs":35000,"aborted":false,"error":false})));
        assert_eq!(state.rate.unwrap().to_string(), "40 tok/s");
        assert_eq!(state.settle(at(36), true), None);
        state.start_run(at(37));
        assert_eq!(state.rate, None);
        assert_eq!(state.settle(at(38), true), Some(json!({"elapsedMs":1000,"aborted":true,"error":false})));
        state.start_run(at(39));
        state.start_message(at(39));
        message.stop_reason = StopReason::Error;
        state.end_message(&message, at(40));
        assert_eq!(state.settle(at(40), true), Some(json!({"elapsedMs":1000,"aborted":true,"error":true})));
    }

    #[test]
    fn speed_model_switch_clears_only_generation_state() {
        let start = Instant::now();
        let mut state = SpeedState::default();
        assert!(state.select_model("test", "first"));
        state.start_run(start);
        state.start_message(start);
        assert!(!state.select_model("test", "first"));
        assert_eq!(state.rate, Some(Rate::default()));
        assert!(state.select_model("other", "first"));
        assert_eq!(state.rate, None);
        assert_eq!(state.message_started, None);
        assert_eq!(state.run_started, Some(start));
    }

    #[test]
    fn speed_reads_both_entry_types_without_requiring_flags() {
        for (elapsed_ms, rendered) in
            [(0, "<1s"), (999, "<1s"), (1999, "1s"), (60_000, "1m 0s"), (3_661_999, "1h 1m 1s")]
        {
            for kind in [ENTRY_TYPE, LEGACY_ENTRY_TYPE] {
                let entry = json!({"type":"custom","customType":kind,"data":{"elapsedMs":elapsed_ms}});
                assert_eq!(entry_duration(&entry).as_deref(), Some(rendered));
            }
        }
        assert_eq!(entry_duration(&json!({"customType":"speed","data":{"elapsedMs":-13}})).as_deref(), Some("<1s"));
        assert_eq!(entry_duration(&json!({"customType":"response-timer","data":null})), None);
        assert_eq!(entry_duration(&json!({"customType":"unrelated","data":{"elapsedMs":0}})), None);
    }

    #[test]
    fn speed_entry_renderer_draws_the_duration_component() {
        let entry = json!({"type": "custom", "customType": "response-timer", "data": {"elapsedMs": 62_000}});
        let component = entry_renderer(&entry).unwrap()(false).unwrap().unwrap();
        let lines = component.borrow_mut().render(20);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("1m 2s"));
    }
}
