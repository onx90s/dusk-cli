//! Fallback model and thinking level for the `onx-native` feature.

use pi_ai::models::clamp_thinking_level;
use pi_ai::{Model, ThinkingLevel};

use crate::model_resolver::ModelCatalog;

/// Provider of the pinned model.
pub const PROVIDER: &str = "opencode-go";

pub const PROVIDERS: &[&str] = &[PROVIDER, CHATGPT_PROVIDER];

pub(crate) const CHATGPT_PROVIDER: &str = "openai-codex";

/// Whether `provider` is excluded in the native Dusk build.
pub fn is_excluded_provider(provider: &str) -> bool {
    ENABLED && provider == "openai"
}

/// The provider name shown in model lists: the native build has one OpenAI entry, the ChatGPT
/// subscription, so `openai-codex` reads as `openai`. Stored ids keep `openai-codex`.
pub fn provider_label(provider: &str) -> &str {
    if ENABLED && provider == CHATGPT_PROVIDER { "openai" } else { provider }
}

/// Id of the pinned model.
pub const MODEL_ID: &str = "deepseek-v4.1-flash";

/// Thinking level the pinned model starts at.
pub const THINKING_LEVEL: ThinkingLevel = ThinkingLevel::Max;

/// Whether the pin applies to this build.
pub const ENABLED: bool = cfg!(feature = "onx-native");

/// Whether `model` is the pinned one.
pub fn is_pinned(model: &Model) -> bool {
    model.provider == PROVIDER && model.id == MODEL_ID
}

/// The pinned model, when `catalog` lists it and its provider has configured auth.
pub fn startup_model(catalog: &dyn ModelCatalog) -> Option<Model> {
    catalog.find_model(PROVIDER, MODEL_ID).filter(|model| catalog.has_configured_auth(&model.provider))
}

/// [`THINKING_LEVEL`] clamped to the levels of the pinned model, or `None` for any other model.
pub fn startup_thinking_level(model: Option<&Model>) -> Option<ThinkingLevel> {
    model.filter(|model| is_pinned(model)).map(|model| clamp_thinking_level(model, THINKING_LEVEL))
}

pub(crate) fn loop_recovery_model(
    runtime: &std::sync::Arc<crate::agent_session::ModelRuntime>,
) -> pi_agent::agent_loop::LoopRecoveryModelFn {
    let runtime = runtime.clone();
    std::sync::Arc::new(move |current, request| {
        if current.provider != PROVIDER {
            return None;
        }
        let needed = pi_ai::estimate::estimate_context_tokens(&request.messages).tokens
            + request.system_prompt.as_deref().map_or(0, |prompt| prompt.len() as u64 / 4)
            + 8192;
        let has_images = request.messages.iter().any(|message| {
            let blocks = match message {
                pi_ai::Message::User(pi_ai::UserMessage { content: pi_ai::UserContent::Blocks(blocks), .. }) => blocks,
                pi_ai::Message::ToolResult(result) => &result.content,
                _ => return false,
            };
            blocks.iter().any(|block| matches!(block, pi_ai::ContentBlock::Image { .. }))
        });
        runtime
            .registry()
            .models()
            .into_iter()
            .filter(|model| {
                model.provider == PROVIDER
                    && !model.id.to_ascii_lowercase().contains("deepseek")
                    && model.cost == pi_ai::ModelCost::default()
                    && model.compat.as_ref().and_then(|compat| compat["opencodeGoRecovery"].as_bool()) == Some(true)
                    && model.context_window >= needed
                    && (!has_images || model.supports_images())
            })
            .max_by_key(|model| {
                let priority = model
                    .compat
                    .as_ref()
                    .and_then(|compat| compat["opencodeGoRecoveryPriority"].as_i64())
                    .unwrap_or_else(|| i64::from(model.id == "hy4-flash-free"));
                (priority, model.context_window, &model.id)
            })
            .cloned()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_pin_names_a_listed_reasoning_model() {
        let registry = pi_ai::ModelRegistry::builtin();
        let model = registry.find(PROVIDER, MODEL_ID).expect("the pinned model is in models.json");
        assert!(model.reasoning);
        assert!(is_pinned(model));
        assert_eq!(startup_thinking_level(Some(model)), Some(ThinkingLevel::Max));
    }

    #[test]
    fn other_models_keep_their_own_level() {
        let registry = pi_ai::ModelRegistry::builtin();
        let other = registry.find("anthropic", "claude-opus-4-8").expect("a listed model");
        assert!(!is_pinned(other));
        assert_eq!(startup_thinking_level(Some(other)), None);
        assert_eq!(startup_thinking_level(None), None);
    }

    #[tokio::test]
    async fn recovery_requires_a_confirmed_free_model_that_fits_the_request() {
        use std::sync::Arc;

        use pi_ai::{Context, ModelCost, ModelRegistry};
        use serde_json::json;
        use tokio_util::sync::CancellationToken;

        use crate::agent_session::{CatalogSetup, ModelRuntime, ModelRuntimeOptions};
        use crate::catalog::{InMemoryModelsStore, ModelsStore, ModelsStoreEntry};

        let profile = tempfile::tempdir().unwrap();
        let model = |id: &str, context_window, input, allowed| Model {
            provider: PROVIDER.into(),
            id: id.into(),
            context_window,
            max_tokens: 32768,
            cost: ModelCost { input, ..Default::default() },
            compat: Some(json!({"opencodeGoRecovery": allowed})),
            ..Default::default()
        };
        let paid = model("hy4-flash", 1_048_576, 0.07, true);
        let contributor = model("beam-contributor", 1_048_576, 0.0, false);
        let tiny = model("too-small", 1000, 0.0, true);
        let mut entry = ModelsStoreEntry {
            models: vec![paid, contributor, tiny],
            pi_version: Some(crate::platform::http::VERSION.into()),
            ..Default::default()
        };
        let store = Arc::new(InMemoryModelsStore::new());
        let cancel = CancellationToken::new();
        store.write(PROVIDER, &entry, &cancel).await.unwrap();
        let runtime = Arc::new(ModelRuntime::create(ModelRuntimeOptions::for_agent_dir(profile.path())).await);
        runtime.enable_dynamic_catalogs(CatalogSetup { store: store.clone(), config: Default::default() }).await;
        let current = ModelRegistry::builtin().find(PROVIDER, MODEL_ID).unwrap().clone();
        let context = Context::default();
        assert!(loop_recovery_model(&runtime)(&current, &context).is_none());

        entry.models.push(model("hy4-flash-free", 1_048_576, 0.0, true));
        store.write(PROVIDER, &entry, &cancel).await.unwrap();
        runtime.refresh_catalogs(false, Some(vec![PROVIDER.into()]), false).await;
        assert_eq!(loop_recovery_model(&runtime)(&current, &context).unwrap().id, "hy4-flash-free");
    }
}
