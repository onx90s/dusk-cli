//! The session-level run (upstream `_runAgentPrompt` and `_handlePostAgentRun`): one agent run,
//! then auto retry of transient errors, overflow recovery, and queued messages until settled.

use std::time::Duration;

use pi_ai::retry::{is_retryable_assistant_error, retry_delay_ms};
use pi_ai::{AssistantMessage, Message, StopReason, is_context_overflow};
use tokio_util::sync::CancellationToken;

#[cfg(feature = "onx-native")]
use super::builtins::NotifyLevel;
use super::{AgentSession, AgentSessionEvent, lock};

impl AgentSession {
    pub(crate) fn abort_requested(&self) -> bool {
        lock(&self.state).abort_requested
    }

    /// Run `messages` and every automatic continuation, then emit `agent_settled`. The run is
    /// already marked active by [`Self::start_run`].
    pub(crate) async fn run_agent_prompt(&self, messages: Vec<Message>) -> anyhow::Result<()> {
        // The run records the loadout; restored tools that did not register by now are dropped.
        lock(&self.tools).pending.clear();
        // Compaction before the prompt may have scheduled a retry; the new prompt replaces it.
        {
            let mut state = lock(&self.state);
            state.failed_response = None;
            state.compaction_continuations = 0;
            state.recalled_memory = None;
        }
        self.reset_run_turns();
        self.record_selection();
        let memory_start =
            if self.memory_enabled() { self.session_manager().leaf_id().map(str::to_owned) } else { None };
        let mut result = self.drive_run(messages).await;
        let (aborted, late_messages) = loop {
            if self.abort_requested() {
                self.finish_cancelled_retry();
            }
            let run_prompt = {
                let mut state = lock(&self.state);
                state.failed_response = None;
                state.run_prompt.take()
            };
            self.flush_pending_bash_messages();
            self.flush_pending_custom_messages();
            if let Some(settled) = self.settle_run(result.is_ok()) {
                break settled;
            }
            lock(&self.state).run_prompt = run_prompt;
            result = self.drive_queued().await;
        };
        for message in late_messages {
            self.append_custom_message(message);
        }
        self.record_work_memory(memory_start.as_deref(), aborted, result.is_err()).await;
        self.emit_agent_settled(aborted).await;
        result
    }

    /// Mark the run inactive, or `None` when messages were queued after its last check and it
    /// can go on: they continue the run. Senders queue under the same lock
    /// ([`Self::queue_if_running`]), so nothing waits in a queue no run reads. Returns whether the
    /// run was aborted and the custom messages to add to the conversation now: those held for the
    /// end of a turn, and after an abort the queued extension messages, so the agent sees them
    /// with the next prompt.
    fn settle_run(&self, can_continue: bool) -> Option<(bool, Vec<Message>)> {
        let mut state = lock(&self.state);
        if can_continue && !state.abort_requested && self.agent.has_queued_messages() {
            return None;
        }
        state.run_active = false;
        // From here `abort()` and new prompts wait for the `agent_settled` handlers.
        state.emitting_agent_settled = true;
        let mut late = std::mem::take(&mut state.pending_custom);
        if state.abort_requested {
            late.extend(self.agent.remove_queued(|message| matches!(message, Message::Custom(_))));
        }
        Some((state.abort_requested, late))
    }

    async fn drive_run(&self, messages: Vec<Message>) -> anyhow::Result<()> {
        if self.model().is_some_and(|model| super::orchestrator::is_orchestrator_model(&model)) {
            return super::orchestrator::runner::run_orchestrated_turn(self, messages).await;
        }
        self.agent.prompt_messages(messages).await?;
        self.drive_continuations().await
    }

    async fn drive_queued(&self) -> anyhow::Result<()> {
        if self.model().is_some_and(|model| super::orchestrator::is_orchestrator_model(&model)) {
            let queued = self.agent.take_queued();
            if queued.is_empty() {
                return Ok(());
            }
            return super::orchestrator::runner::run_orchestrated_turn(self, queued).await;
        }
        self.agent.continue_run().await?;
        self.drive_continuations().await
    }

    async fn drive_continuations(&self) -> anyhow::Result<()> {
        while !self.abort_requested() {
            if self.handle_post_agent_run().await? {
                if self.abort_requested() {
                    break;
                }
                self.agent.continue_run().await?;
                continue;
            }
            if self.abort_requested() || !self.before_settle_boundary().await || self.abort_requested() {
                break;
            }
            self.agent.continue_run().await?;
        }
        Ok(())
    }

    async fn emit_agent_settled(&self, aborted: bool) {
        self.cache_warmer().on_agent_settled();
        if let Some(runner) = self.extension_runner() {
            let event = serde_json::json!({"type": "agent_settled", "aborted": aborted});
            let handlers = tokio::spawn(async move { runner.emit(event).await });
            // As in the agent loop, the handlers get the rest of ABORT_GRACE after an abort, also
            // after one that arrives while they run; then they keep running detached (pi-rust).
            let epoch = self.abort_epoch();
            let deadline = if aborted { self.agent.abort_clock().deadline() } else { None };
            let mut changes = self.idle.subscribe();
            let abort_grace = async {
                while !aborted && self.abort_epoch() == epoch {
                    if changes.changed().await.is_err() {
                        break;
                    }
                }
                let deadline = deadline.unwrap_or_else(|| tokio::time::Instant::now() + pi_agent::ABORT_GRACE);
                tokio::time::sleep_until(deadline).await;
            };
            tokio::select! {
                _ = handlers => {}
                () = abort_grace => {}
            }
        }
        self.emit(&AgentSessionEvent::AgentSettled { aborted });
        {
            let mut state = lock(&self.state);
            state.recalled_memory = None;
            state.emitting_agent_settled = false;
        }
        self.notify_idle();
    }

    /// Whether the run continues: a retry, overflow recovery, or queued messages.
    async fn handle_post_agent_run(&self) -> anyhow::Result<bool> {
        let (last, tool_results) = {
            let mut state = lock(&self.state);
            (state.last_assistant.take(), std::mem::take(&mut state.last_tool_results))
        };
        if self.abort_requested() {
            self.finish_cancelled_retry();
            return Ok(false);
        }
        let Some((message, entry_id)) = last else { return Ok(self.agent.has_queued_messages()) };
        // Over the threshold, a failure is most likely the context size: compact and retry at
        // once rather than resend the same oversized request (pi-rust).
        let compact_first = message.stop_reason == StopReason::Error
            && !lock(&self.state).overflow_recovery_attempted
            && self.context_over_threshold();
        if compact_first && self.check_compaction(&message, entry_id.as_deref(), true, &tool_results).await {
            return Ok(!self.abort_requested());
        }
        if self.is_retryable_error(&message) && self.prepare_retry(&message, entry_id.as_deref()).await {
            if self.abort_requested() {
                self.finish_cancelled_retry();
            }
            lock(&self.state).failed_response = Some(message);
            return Ok(!self.abort_requested());
        }
        if self.abort_requested() {
            self.finish_cancelled_retry();
            return Ok(false);
        }
        if message.stop_reason == StopReason::Error {
            let attempt = std::mem::take(&mut lock(&self.state).retry_attempt);
            if attempt > 0 {
                let final_error = message.error_message.clone();
                self.emit(&AgentSessionEvent::AutoRetryEnd { success: false, attempt, final_error });
            }
        }
        if !compact_first && self.check_compaction(&message, entry_id.as_deref(), true, &tool_results).await {
            return Ok(!self.abort_requested());
        }
        Ok(!self.abort_requested() && self.agent.has_queued_messages())
    }

    /// Transient errors are retried; context overflow is left to compaction.
    pub(crate) fn is_retryable_error(&self, message: &AssistantMessage) -> bool {
        let window = self.limits_model_for(message).map_or(0, |model| model.context_window);
        !is_context_overflow(message, Some(window)) && is_retryable_assistant_error(message)
    }

    fn finish_cancelled_retry(&self) {
        let attempt = std::mem::take(&mut lock(&self.state).retry_attempt);
        if attempt > 0 {
            self.emit(&AgentSessionEvent::AutoRetryEnd {
                success: false,
                attempt,
                final_error: Some("Retry cancelled".into()),
            });
        }
    }

    /// Back off before retrying; false when retries are off, used up, or cancelled.
    async fn prepare_retry(&self, message: &AssistantMessage, entry_id: Option<&str>) -> bool {
        let settings = self.settings().retry_settings();
        if !settings.enabled || self.abort_requested() {
            return false;
        }
        #[cfg(feature = "onx-native")]
        self.fallback_overloaded_model(message).await;
        let (attempt, sleep) = {
            let mut state = lock(&self.state);
            if state.retry_attempt >= settings.max_retries {
                return false;
            }
            state.retry_attempt += 1;
            let sleep = CancellationToken::new();
            state.retry_sleep = Some(sleep.clone());
            (state.retry_attempt, sleep)
        };
        let delay_ms = retry_delay_ms(settings.base_delay_ms, Some(settings.max_agent_delay_ms), attempt);
        let error_message =
            message.error_message.clone().filter(|error| !error.is_empty()).unwrap_or_else(|| "Unknown error".into());
        self.emit(&AgentSessionEvent::AutoRetryStart {
            attempt,
            max_attempts: settings.max_retries,
            delay_ms,
            error_message,
        });
        self.omit_recovery_attempt(entry_id.into_iter().map(String::from).collect());
        let cancelled = tokio::select! {
            _ = sleep.cancelled() => true,
            _ = tokio::time::sleep(Duration::from_millis(delay_ms)) => false,
        };
        lock(&self.state).retry_sleep = None;
        if cancelled {
            self.finish_cancelled_retry();
        }
        !cancelled
    }

    #[cfg(feature = "onx-native")]
    async fn fallback_overloaded_model(&self, message: &AssistantMessage) {
        if !is_overload_message(message) {
            return;
        }
        let Some(current) = self.model() else { return };
        if current.provider != crate::onx_defaults::PROVIDER || current.id != "hungerg-free" {
            return;
        }
        let Some(fallback) = self.model_runtime().get_model(crate::onx_defaults::PROVIDER, "deepseek-v4.1-flash")
        else {
            return;
        };
        if let Err(error) = self.set_model(fallback, false).await {
            eprintln!("Warning: could not switch OpenCode Go overload fallback: {error:#}");
        } else {
            self.notify("OpenCode Go overloaded; retrying with deepseek-v4.1-flash.", NotifyLevel::Warning);
        }
    }

    /// Hide a failed response (and its tool results) from future context with `context_edit`
    /// entries, keeping it in the raw history, then refresh the transcript.
    pub(crate) fn omit_recovery_attempt(&self, targets: Vec<String>) {
        let mut appended = Vec::new();
        {
            let mut session = self.session_manager();
            for target in targets {
                match session.append_context_edit(&target, None) {
                    Ok(id) => appended.push(id),
                    Err(error) => eprintln!("Warning: could not omit failed response: {error:#}"),
                }
            }
        }
        for id in &appended {
            self.emit_entry(id);
        }
        self.refresh_context();
    }

    /// Cancel a pending retry without stopping a running request.
    pub fn abort_retry(&self) {
        if let Some(sleep) = &lock(&self.state).retry_sleep {
            sleep.cancel();
        }
    }

    pub fn is_retrying(&self) -> bool {
        lock(&self.state).retry_sleep.is_some()
    }

    /// The current retry number (0 when not retrying).
    pub fn retry_attempt(&self) -> u32 {
        lock(&self.state).retry_attempt
    }

    pub fn auto_retry_enabled(&self) -> bool {
        self.settings().retry_enabled()
    }

    pub fn set_auto_retry_enabled(&self, enabled: bool) {
        self.settings().set_retry_enabled(enabled);
    }
}

#[cfg(all(test, feature = "onx-native"))]
mod tests {
    use std::sync::Arc;

    use pi_ai::auth::{ApiKeyCredential, Credential, InMemoryCredentialStore};
    use serde_json::json;

    use super::*;
    use crate::agent_session::{
        AgentSessionServices, CreateAgentSessionOptions, ModelRuntime, ModelRuntimeOptions, create_agent_session,
    };
    use crate::resources::{ResourceLoader, ResourceLoaderOptions};
    use crate::session::SessionManager;
    use crate::settings::SettingsManager;

    fn error_message(text: &str) -> AssistantMessage {
        AssistantMessage { stop_reason: StopReason::Error, error_message: Some(text.into()), ..Default::default() }
    }

    #[test]
    fn overload_fallback_matches_only_capacity_errors() {
        assert!(is_overload_message(&error_message("Provider HTTP 429: The inference service is overloaded")));
        assert!(!is_overload_message(&error_message("Provider HTTP 429: OpenCode Go usage limit reached")));
    }

    #[tokio::test]
    async fn overload_switches_to_deepseek_without_persisting_the_default() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config");
        let repo = dir.path().join("repo");
        std::fs::create_dir(&config).unwrap();
        std::fs::create_dir(&repo).unwrap();
        let models_path = config.join("models.json");
        std::fs::write(
            &models_path,
            json!({"providers":{"opencode-go":{"models":[
                {"id":"hungerg-free","name":"HungerG","api":"openai-completions",
                    "baseUrl":"https://example.com/go","contextWindow":8000,"maxTokens":4000,"reasoning":true},
                {"id":"deepseek-v4.1-flash","name":"DeepSeek","api":"openai-completions",
                    "baseUrl":"https://example.com/go","contextWindow":8000,"maxTokens":4000,"reasoning":true}
            ]}}})
            .to_string(),
        )
        .unwrap();
        let credential = Credential::ApiKey(ApiKeyCredential { key: Some("test-key".into()), env: None });
        let runtime = Arc::new(
            ModelRuntime::create(ModelRuntimeOptions {
                models_path,
                credentials: Arc::new(InMemoryCredentialStore::new(
                    [("opencode-go".to_string(), credential)].into_iter().collect(),
                )),
                oauth: None,
                credential_env: Arc::new(|_: &str| None::<String>),
            })
            .await,
        );
        let mut loader = ResourceLoader::new(ResourceLoaderOptions::new(&repo, &config));
        loader.reload();
        let services = AgentSessionServices {
            cwd: repo.clone(),
            agent_dir: config,
            settings: Arc::new(SettingsManager::in_memory(json!({}))),
            model_runtime: runtime,
            resource_loader: Arc::new(std::sync::Mutex::new(loader)),
            diagnostics: Vec::new(),
        };
        let model = services.model_runtime.get_model("opencode-go", "hungerg-free").unwrap();
        let mut create = CreateAgentSessionOptions::new(services, SessionManager::in_memory(&repo));
        create.model = Some(model);
        let session = create_agent_session(create).await.unwrap().session;

        session
            .fallback_overloaded_model(&error_message(
                "Provider HTTP 429: The inference service is overloaded. Please try again later.",
            ))
            .await;
        assert_eq!(session.model().unwrap().id, "deepseek-v4.1-flash");
        assert!(session.settings().default_model().is_none());

        let hungerg = session.model_runtime().get_model("opencode-go", "hungerg-free").unwrap();
        session.set_model(hungerg, false).await.unwrap();
        session.fallback_overloaded_model(&error_message("Provider HTTP 429: OpenCode Go usage limit reached")).await;
        assert_eq!(session.model().unwrap().id, "hungerg-free");
    }
}

#[cfg(feature = "onx-native")]
fn is_overload_message(message: &AssistantMessage) -> bool {
    message.error_message.as_deref().is_some_and(|error| {
        let error = error.to_ascii_lowercase();
        error.contains("overloaded") || error.contains("inference service is overloaded")
    })
}
