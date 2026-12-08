//! Multi-model orchestrator (`dusk/orchestrator`): a virtual model selectable in `/model` that
//! coordinates three user-chosen `(model, thinking)` roles via explicit Markdown handoff files
//! under `.dusk/orchestrator/<run-id>/`:
//!
//! 1. **Planejador / Revisor** (`planner`): explores the codebase, produces a deeply detailed
//!    `01-plano.md` (capturing architectural decisions and reasoning explicitly so other models
//!    do not rely on hidden thinking tokens), and validates the completed work at the end.
//! 2. **Executor Principal** (`builder`): executes complex implementation tasks from `01-plano.md`.
//! 3. **Executor Rápido** (`fast_worker`): executes simple, well-scoped tasks from `01-plano.md`.
//!
//! If validation finds gaps or improvements, the Planejador / Revisor writes `03-revisao-r<N>.md`
//! and sends targeted fix instructions back to the Executor Principal or Executor Rápido until
//! approved (or `max_review_rounds` is reached).

pub(crate) mod handoff;
pub(crate) mod runner;
#[cfg(test)]
mod tests;

use std::sync::Arc;

use anyhow::{Context as _, bail};
use pi_ai::models::{clamp_thinking_level, supported_thinking_levels};
use pi_ai::{Model, ThinkingLevel};

use crate::agent_session::ModelRuntime;
use crate::settings::schema::{OrchestratorSettings, OrchestratorSlotSettings};
use crate::virtual_models::{
    ModelLookup, ModelRoute, ModelRouteRequest, ModelRouter, VirtualModelDefinition, is_virtual_model,
};

/// Provider id of the orchestrator virtual model.
pub const PROVIDER: &str = "dusk";
/// Model id of the orchestrator virtual model.
pub const MODEL_ID: &str = "orchestrator";
/// Human-readable label shown in `/model`.
pub const MODEL_NAME: &str = "Orquestrador (Planejador + Executores)";
/// Default upper bound on validation/correction cycles.
pub const DEFAULT_MAX_REVIEW_ROUNDS: u8 = 3;

/// One of the three roles in the multi-model orchestrator.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum OrchestratorRole {
    /// Creates the detailed `.md` plan and validates/reviews all work after execution.
    Planner,
    /// Executes complex implementation tasks.
    Builder,
    /// Executes simple, focused tasks.
    FastWorker,
}

impl OrchestratorRole {
    pub const ALL: [Self; 3] = [Self::Planner, Self::Builder, Self::FastWorker];

    pub fn key(self) -> &'static str {
        match self {
            Self::Planner => "planner",
            Self::Builder => "builder",
            Self::FastWorker => "fast_worker",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Planner => "Planejador / Revisor",
            Self::Builder => "Executor Principal",
            Self::FastWorker => "Executor Rápido",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            Self::Planner => "Cria o plano detalhado em .md e valida/revisa tudo ao final",
            Self::Builder => "Executa tarefas principais e complexas seguindo os .md",
            Self::FastWorker => "Executa tarefas simples e ajustes pontuais seguindo os .md",
        }
    }

    pub fn default_thinking(self) -> ThinkingLevel {
        match self {
            Self::Planner => ThinkingLevel::High,
            Self::Builder => ThinkingLevel::Medium,
            Self::FastWorker => ThinkingLevel::Low,
        }
    }
}

/// Concrete physical model and clamped thinking level resolved for one orchestrator role.
#[derive(Clone, Debug, PartialEq)]
pub struct ResolvedSlot {
    pub model: Model,
    pub thinking: ThinkingLevel,
}

impl ResolvedSlot {
    pub fn display_ref(&self) -> String {
        format!("{}/{}", self.model.provider, self.model.id)
    }

    pub fn display_with_thinking(&self) -> String {
        format!("{}/{} (think: {})", self.model.provider, self.model.id, self.thinking.as_str())
    }
}

/// Fully resolved 3-role roster for an orchestrated run.
#[derive(Clone, Debug, PartialEq)]
pub struct ResolvedRoster {
    pub planner: ResolvedSlot,
    pub builder: ResolvedSlot,
    pub fast_worker: ResolvedSlot,
    pub max_review_rounds: u8,
}

impl ResolvedRoster {
    pub fn slot(&self, role: OrchestratorRole) -> &ResolvedSlot {
        match role {
            OrchestratorRole::Planner => &self.planner,
            OrchestratorRole::Builder => &self.builder,
            OrchestratorRole::FastWorker => &self.fast_worker,
        }
    }

    /// Pick the cheapest physical model among the 3 configured roles for conversational replies
    /// and lightweight narration. Compares explicit token pricing (`input + 3 * output`) when
    /// available; falls back to `fast_worker` so unpriced subscription planners are never chosen
    /// over the designated fast/cheap role.
    pub fn cheapest_slot(&self) -> &ResolvedSlot {
        let score = |slot: &ResolvedSlot| {
            let s = slot.model.cost.input + 3.0 * slot.model.cost.output;
            (s.is_finite() && s > 0.0).then_some(s)
        };
        let candidates = [&self.fast_worker, &self.builder, &self.planner];
        let Some(mut best_score) = score(&self.fast_worker) else {
            return &self.fast_worker;
        };
        let mut best = &self.fast_worker;
        for candidate in &candidates[1..] {
            if let Some(candidate_score) = score(candidate)
                && candidate_score < best_score
            {
                best_score = candidate_score;
                best = candidate;
            }
        }
        best
    }
}

/// Whether `model` is the built-in `dusk/orchestrator` virtual model.
pub fn is_orchestrator_model(model: &Model) -> bool {
    model.provider == PROVIDER && model.id == MODEL_ID
}

/// Physical models eligible to fill an orchestrator role (every configured non-virtual model).
pub fn eligible_physical_models(models: &[Model]) -> Vec<Model> {
    models.iter().filter(|model| !is_virtual_model(model) && !is_orchestrator_model(model)).cloned().collect()
}

/// Thinking levels selectable for `model` inside the orchestrator UI.
pub fn selectable_thinking_levels(model: &Model) -> Vec<ThinkingLevel> {
    let levels = supported_thinking_levels(model);
    if levels.is_empty() { vec![ThinkingLevel::Off] } else { levels }
}

/// Pick a sensible default model for `role` from `available` when the user has not configured one yet.
fn pick_default_model(role: OrchestratorRole, available: &[Model], fallback: Option<&Model>) -> Option<Model> {
    let physical = eligible_physical_models(available);
    if physical.is_empty() {
        return fallback.filter(|m| !is_virtual_model(m)).cloned();
    }
    let find_exact = |provider: &str, id: &str| physical.iter().find(|m| m.provider == provider && m.id == id).cloned();
    let find_contains = |needle: &str| physical.iter().find(|m| m.id.to_ascii_lowercase().contains(needle)).cloned();
    let preferred = match role {
        OrchestratorRole::Planner => find_exact("google-antigravity", "claude-opus-5-5")
            .or_else(|| find_contains("opus"))
            .or_else(|| find_exact("google-antigravity", "gemini-4-neon")),
        OrchestratorRole::Builder => find_exact("google-antigravity", "claude-sonnet-5-5")
            .or_else(|| find_contains("sonnet"))
            .or_else(|| find_exact("google-antigravity", "gemini-4-neon")),
        OrchestratorRole::FastWorker => find_exact("google-antigravity", "gemini-4-hydrogen")
            .or_else(|| find_exact("opencode-go", "deepseek-v4.1-flash"))
            .or_else(|| find_contains("flash"))
            .or_else(|| find_contains("haiku")),
    };
    preferred.or_else(|| fallback.filter(|m| !is_virtual_model(m)).cloned()).or_else(|| physical.into_iter().next())
}

/// Fill any unset slots of `saved` with sensible defaults from `available` for display in the UI.
pub fn effective_settings(
    saved: &OrchestratorSettings,
    available: &[Model],
    fallback: Option<&Model>,
) -> OrchestratorSettings {
    let fill = |role: OrchestratorRole, slot: Option<&OrchestratorSlotSettings>| -> Option<OrchestratorSlotSettings> {
        let physical = eligible_physical_models(available);
        let chosen = slot
            .and_then(|s| match (&s.provider, &s.model) {
                (Some(provider), Some(id)) => physical.iter().find(|m| m.provider == *provider && m.id == *id).cloned(),
                _ => None,
            })
            .or_else(|| pick_default_model(role, available, fallback))?;
        let desired = slot.and_then(|s| s.thinking).unwrap_or_else(|| role.default_thinking());
        let thinking = clamp_thinking_level(&chosen, desired);
        Some(OrchestratorSlotSettings {
            provider: Some(chosen.provider),
            model: Some(chosen.id),
            thinking: Some(thinking),
        })
    };
    OrchestratorSettings {
        planner: fill(OrchestratorRole::Planner, saved.planner.as_ref()),
        builder: fill(OrchestratorRole::Builder, saved.builder.as_ref()),
        fast_worker: fill(OrchestratorRole::FastWorker, saved.fast_worker.as_ref()),
        max_review_rounds: Some(saved.max_review_rounds.unwrap_or(DEFAULT_MAX_REVIEW_ROUNDS).clamp(1, 5)),
    }
}

/// Resolve all three roles against `runtime`, validating that every model exists and is physical.
pub fn resolve_roster(
    saved: &OrchestratorSettings,
    runtime: &ModelRuntime,
    fallback: Option<&Model>,
) -> anyhow::Result<ResolvedRoster> {
    let available = runtime.available_models();
    let effective = effective_settings(saved, &available, fallback);
    let resolve_one = |role: OrchestratorRole,
                       slot: Option<&OrchestratorSlotSettings>|
     -> anyhow::Result<ResolvedSlot> {
        let slot = slot.with_context(|| {
            format!(
                "Nenhum modelo configurado para {} no Orquestrador. Abra /model, selecione dusk/orchestrator e configure os 3 papéis.",
                role.label()
            )
        })?;
        let (Some(provider), Some(id)) = (&slot.provider, &slot.model) else {
            bail!("Papel {} do Orquestrador está incompleto. Abra /model e configure dusk/orchestrator.", role.label());
        };
        let model = runtime.physical_model(provider, id).with_context(|| {
            format!("Modelo {provider}/{id} configurado para {} não foi encontrado no catálogo.", role.label())
        })?;
        let thinking = clamp_thinking_level(&model, slot.thinking.unwrap_or_else(|| role.default_thinking()));
        Ok(ResolvedSlot { model, thinking })
    };
    Ok(ResolvedRoster {
        planner: resolve_one(OrchestratorRole::Planner, effective.planner.as_ref())?,
        builder: resolve_one(OrchestratorRole::Builder, effective.builder.as_ref())?,
        fast_worker: resolve_one(OrchestratorRole::FastWorker, effective.fast_worker.as_ref())?,
        max_review_rounds: effective.max_review_rounds.unwrap_or(DEFAULT_MAX_REVIEW_ROUNDS).clamp(1, 5),
    })
}

/// Fallback router for direct non-turn requests (such as compaction summaries) when
/// `dusk/orchestrator` is the active session model: routes to the configured planner model.
struct OrchestratorDirectRouter {
    settings: Arc<crate::settings::SettingsManager>,
    runtime: std::sync::Weak<ModelRuntime>,
}

#[async_trait::async_trait]
impl ModelRouter for OrchestratorDirectRouter {
    async fn route(&self, request: ModelRouteRequest, models: &dyn ModelLookup) -> anyhow::Result<ModelRoute> {
        let saved = self.settings.orchestrator_settings();
        if let Some(planner) = saved.planner.as_ref()
            && let (Some(provider), Some(id)) = (&planner.provider, &planner.model)
            && let Some(model) = models.find(provider, id)
            && models.has_configured_auth(&model.provider)
        {
            let level = clamp_thinking_level(&model, planner.thinking.unwrap_or(request.thinking_level));
            return Ok(ModelRoute { model, thinking_level: level, state: None });
        }
        if let Some(runtime) = self.runtime.upgrade()
            && let Ok(roster) = resolve_roster(&saved, &runtime, None)
            && models.has_configured_auth(&roster.planner.model.provider)
        {
            return Ok(ModelRoute {
                model: roster.planner.model,
                thinking_level: roster.planner.thinking,
                state: None,
            });
        }
        bail!(
            "Orquestrador sem modelo físico disponível. Faça login em um provedor e configure dusk/orchestrator em /model."
        )
    }
}

/// Build the virtual model definition for `dusk/orchestrator`.
/// The orchestrator itself does not expose a thinking level selector — each of the 3 roles
/// configures its own physical model and thinking level inside `/model`.
pub fn virtual_model_definition(
    settings: Arc<crate::settings::SettingsManager>,
    runtime: &Arc<ModelRuntime>,
) -> VirtualModelDefinition {
    VirtualModelDefinition {
        provider: PROVIDER.into(),
        id: MODEL_ID.into(),
        name: MODEL_NAME.into(),
        thinking_levels: None,
        input: Some(vec!["text".into(), "image".into()]),
        context_window: Some(1_000_000),
        max_tokens: Some(128_000),
        router: Arc::new(OrchestratorDirectRouter { settings, runtime: Arc::downgrade(runtime) }),
    }
}

/// Register `dusk/orchestrator` on `runtime` whenever at least one physical provider has auth.
pub fn register_if_available(runtime: &Arc<ModelRuntime>, settings: Arc<crate::settings::SettingsManager>) {
    let has_physical = runtime.available_models().iter().any(|model| !is_virtual_model(model));
    if !has_physical {
        return;
    }
    if runtime.get_model(PROVIDER, MODEL_ID).is_some() {
        return;
    }
    let _ = runtime.register_virtual_model(virtual_model_definition(settings, runtime));
}
