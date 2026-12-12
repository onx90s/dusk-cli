//! Native subagent model selection, shorthand/natural-name resolution, and provider dispatch.

use std::cmp::Ordering;
use std::sync::Arc;

use anyhow::{Context as _, ensure};
use pi_ai::auth::resolve_value::is_command_config_value;
use pi_ai::{ApiProvider, Model, ThinkingLevel};

#[cfg(test)]
use super::WORKER_MODELS;
use super::{DEFAULT_WORKER_MODEL, WORKER_PROVIDER};
use crate::agent_session::{ModelRuntime, model_runtime};
use crate::model_resolver::{default_model_for, parse_thinking_level};

/// Subscription providers checked first when auto-selecting the cheapest worker model.
const SUBSCRIPTION_WORKER_PROVIDERS: [&str; 5] = ["opencode-go", "openai-codex", "anthropic", "xai", "cursor"];

/// Multi-model aggregator gateways ranked below direct/subscription providers when resolving
/// provider-less model requests (e.g. `"opus 5.5"` prefers `anthropic` over `opencode`).
const AGGREGATOR_PROVIDERS: [&str; 7] =
    ["opencode", "openrouter", "vercel-ai-gateway", "cloudflare-ai-gateway", "together", "fireworks", "huggingface"];

pub(super) fn worker_thinking(model: &Model) -> ThinkingLevel {
    pi_ai::models::supported_thinking_levels(model).last().copied().unwrap_or(ThinkingLevel::Off)
}

fn is_experimental_free_model(model: &Model) -> bool {
    let id = model.id.to_ascii_lowercase();
    id.ends_with("-free") || id.contains("-contributor")
}

fn blended_model_cost(model: &Model) -> f64 {
    model.cost.input + 3.0 * model.cost.output
}

fn is_eligible_worker_model(runtime: &ModelRuntime, model: &Model) -> bool {
    native_provider(model).is_some()
        && runtime.has_configured_auth(&model.provider)
        && !model_runtime::read(&runtime.extension_oauth).contains_key(&model.provider)
}

fn eligible_worker_models(runtime: &ModelRuntime) -> Vec<Model> {
    runtime.available_models().into_iter().filter(|model| is_eligible_worker_model(runtime, model)).collect()
}

/// Pick the cheapest configured subscription model supported by the native Rust worker loop.
/// When OpenCode Go is configured and provides `deepseek-v4.1-flash`, it is always chosen.
pub(in crate::agent_session::builtins) fn cheapest_subscription_worker_model(runtime: &ModelRuntime) -> Option<Model> {
    let eligible = eligible_worker_models(runtime);
    if eligible.is_empty() {
        return None;
    }

    // OpenCode Go's pinned cheap worker (`opencode-go/deepseek-v4.1-flash`) takes priority whenever
    // the user's OpenCode Go subscription is active.
    if let Some(model) =
        eligible.iter().find(|model| model.provider == WORKER_PROVIDER && model.id == DEFAULT_WORKER_MODEL)
    {
        return Some(model.clone());
    }

    let subscription_models: Vec<&Model> =
        eligible.iter().filter(|model| SUBSCRIPTION_WORKER_PROVIDERS.contains(&model.provider.as_str())).collect();
    let pool: Vec<&Model> =
        if !subscription_models.is_empty() { subscription_models } else { eligible.iter().collect() };

    let standard: Vec<&Model> = pool
        .iter()
        .copied()
        .filter(|model| !is_experimental_free_model(model) && (model.cost.input > 0.0 || model.cost.output > 0.0))
        .collect();
    let candidates = if !standard.is_empty() { standard } else { pool };

    candidates
        .into_iter()
        .min_by(|a, b| {
            blended_model_cost(a)
                .total_cmp(&blended_model_cost(b))
                .then_with(|| a.cost.input.total_cmp(&b.cost.input))
                .then_with(|| b.reasoning.cmp(&a.reasoning))
                .then_with(|| b.context_window.cmp(&a.context_window))
                .then_with(|| a.provider.cmp(&b.provider))
                .then_with(|| a.id.cmp(&b.id))
        })
        .cloned()
}

fn default_worker_model(runtime: &ModelRuntime, fallback: &Model, use_cheapest: bool) -> anyhow::Result<Model> {
    if use_cheapest && let Some(cheapest) = cheapest_subscription_worker_model(runtime) {
        return Ok(cheapest);
    }
    if native_provider(fallback).is_some() && runtime.has_configured_auth(&fallback.provider) {
        return Ok(fallback.clone());
    }
    let model = runtime
        .get_model(WORKER_PROVIDER, DEFAULT_WORKER_MODEL)
        .with_context(|| format!("Agent worker model {WORKER_PROVIDER}/{DEFAULT_WORKER_MODEL} is unavailable"))?;
    ensure!(runtime.has_configured_auth(WORKER_PROVIDER), "Agent needs configured credentials for {WORKER_PROVIDER}");
    Ok(model)
}

/// Resolve the model (and optional inline `:thinking` suffix) for a native subagent.
///
/// When `requested` is `None`, keeps the default worker selection (`opencode-go/deepseek-v4.1-flash`
/// when `use_cheapest` is active, else the compatible parent model). When `requested` is `Some`,
/// accepts exact `provider/model` identifiers as well as natural/shorthand names such as
/// `"deepseek"`, `"opus 5.5"`, `"sonnet 5.5"`, or `"gpt-6.2-sol:high"`.
pub(super) fn worker_model_with_thinking(
    runtime: &ModelRuntime,
    fallback: &Model,
    requested: Option<&str>,
    use_cheapest: bool,
) -> anyhow::Result<(Model, Option<ThinkingLevel>)> {
    let Some(raw) = requested else {
        return Ok((default_worker_model(runtime, fallback, use_cheapest)?, None));
    };
    let trimmed = raw.trim();
    let eligible = eligible_worker_models(runtime);
    let all_models = runtime.all_models();

    // Check literal exact id / provider/id first so ids with colons (e.g. `:free`) stay intact.
    if let Some(model) = resolve_in_pool(trimmed, &eligible, &all_models, true) {
        return Ok((model, None));
    }

    let (query, inferred_thinking) = match split_thinking_suffix(trimmed) {
        Some((base, level)) if !base.trim().is_empty() => (base.trim(), Some(level)),
        _ => (trimmed, None),
    };

    if query.eq_ignore_ascii_case("default") || query.eq_ignore_ascii_case("auto") {
        return Ok((default_worker_model(runtime, fallback, use_cheapest)?, inferred_thinking));
    }

    if let Some(model) = resolve_in_pool(query, &eligible, &all_models, false) {
        return Ok((model, inferred_thinking));
    }

    Err(unavailable_model_error(runtime, query, &eligible, &all_models))
}

#[cfg(test)]
pub(super) fn worker_model(
    runtime: &ModelRuntime,
    fallback: &Model,
    requested: Option<&str>,
    use_cheapest: bool,
) -> anyhow::Result<Model> {
    worker_model_with_thinking(runtime, fallback, requested, use_cheapest).map(|(model, _)| model)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum MatchTier {
    ExactId,
    ExactTokens,
    SuffixTokens,
    ContiguousTokens,
    SubsequenceTokens,
    PrefixSubsequenceTokens,
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum VersionPart<'a> {
    /// Variant suffixes (e.g. `-ultra`, `-pro`) rank below the canonical base model (`End`).
    Text(&'a str),
    /// End of token sequence.
    End,
    /// Numeric version components rank above `End` so `5.5` beats `5` and `10` beats `6`.
    Number(u64),
}

fn split_thinking_suffix(text: &str) -> Option<(&str, ThinkingLevel)> {
    let (base, suffix) = text.rsplit_once(':')?;
    Some((base, parse_thinking_level(suffix.trim())?))
}

/// Split a `provider/rest` prefix when `provider` names a known provider id or native label
/// (such as `openai` -> `openai-codex`). Exact provider ids take priority over label aliases.
fn split_worker_provider_prefix<'a>(text: &'a str, all_models: &[Model]) -> Option<(String, &'a str)> {
    let mut best: Option<(bool, usize, String, &'a str)> = None;
    for model in all_models {
        let provider = &model.provider;
        let prefix = provider.trim().to_ascii_lowercase();
        if prefix.is_empty() {
            continue;
        }
        let label = crate::onx_defaults::provider_label(provider);
        for (slash, _) in text.match_indices('/') {
            let head = text[..slash].trim().to_ascii_lowercase();
            let exact = head == prefix;
            let aliased = !exact && label != provider && head == label;
            if !exact && !aliased {
                continue;
            }
            let rest = text[slash + 1..].trim();
            if rest.is_empty() {
                continue;
            }
            let candidate = (exact, provider.len());
            if best.as_ref().is_none_or(|(best_exact, best_len, _, _)| candidate > (*best_exact, *best_len)) {
                best = Some((exact, provider.len(), provider.clone(), rest));
            }
            break;
        }
    }
    best.map(|(_, _, provider, rest)| (provider, rest))
}

/// Split a model id or human label into lowercase alphanumeric tokens, breaking on punctuation,
/// whitespace, and letter<->digit boundaries (`"opus 5.5"`, `"opus-5.5"`, and `"claude-opus-5-5"`
/// share `["opus", "5", "5"]`, and `"qwen4-max"` matches `"qwen 4 max"`).
fn model_tokens(text: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut prev_is_digit: Option<bool> = None;
    for ch in text.chars() {
        if !ch.is_ascii_alphanumeric() {
            if !current.is_empty() {
                tokens.push(std::mem::take(&mut current));
            }
            prev_is_digit = None;
            continue;
        }
        let is_digit = ch.is_ascii_digit();
        if prev_is_digit.is_some_and(|prev| prev != is_digit) && !current.is_empty() {
            tokens.push(std::mem::take(&mut current));
        }
        current.push(ch.to_ascii_lowercase());
        prev_is_digit = Some(is_digit);
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

fn score_tokens(query: &[String], target: &[String]) -> Option<MatchTier> {
    if query.is_empty() || target.is_empty() {
        return None;
    }
    if query == target {
        return Some(MatchTier::ExactTokens);
    }
    if target.ends_with(query) {
        return Some(MatchTier::SuffixTokens);
    }
    if target.windows(query.len()).any(|window| window == query) {
        return Some(MatchTier::ContiguousTokens);
    }
    let mut pos = 0;
    let mut exact_subseq = true;
    for needle in query {
        if let Some(rel) = target[pos..].iter().position(|token| token == needle) {
            pos += rel + 1;
        } else {
            exact_subseq = false;
            break;
        }
    }
    if exact_subseq {
        return Some(MatchTier::SubsequenceTokens);
    }
    // Prefix fallback: numeric tokens still require exact equality so `5` never matches `50`.
    let mut pos = 0;
    for needle in query {
        let is_num = needle.bytes().all(|byte| byte.is_ascii_digit());
        let found = target[pos..].iter().position(|token| {
            if is_num { token == needle } else { token == needle || (needle.len() >= 3 && token.starts_with(needle)) }
        });
        let rel = found?;
        pos += rel + 1;
    }
    Some(MatchTier::PrefixSubsequenceTokens)
}

fn match_tier(query: &str, query_tokens: &[String], model: &Model, exact_only: bool) -> Option<MatchTier> {
    if model.id.eq_ignore_ascii_case(query) {
        return Some(MatchTier::ExactId);
    }
    if exact_only {
        return None;
    }
    let id_tier = score_tokens(query_tokens, &model_tokens(&model.id));
    let name_tier = if model.name.is_empty() || model.name.eq_ignore_ascii_case(&model.id) {
        None
    } else {
        score_tokens(query_tokens, &model_tokens(&model.name))
    };
    match (id_tier, name_tier) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

fn is_pinned_default(model: &Model) -> bool {
    model.provider == WORKER_PROVIDER && model.id == DEFAULT_WORKER_MODEL
}

fn is_direct_vendor_match(model: &Model) -> bool {
    let id = model.id.to_ascii_lowercase();
    match model.provider.as_str() {
        "anthropic" => id.starts_with("claude"),
        "openai-codex" | "openai" => {
            id.starts_with("gpt")
                || id.starts_with("o1")
                || id.starts_with("o3")
                || id.starts_with("o4")
                || id.starts_with("codex")
        }
        "google" | "google-vertex" => id.starts_with("gemini"),
        "xai" => id.starts_with("grok"),
        "mistral" => {
            id.starts_with("mistral")
                || id.starts_with("devstral")
                || id.starts_with("codestral")
                || id.starts_with("magistral")
                || id.starts_with("pixtral")
                || id.starts_with("ministral")
        }
        "deepseek" => id.starts_with("deepseek"),
        _ => false,
    }
}

fn worker_provider_priority(model: &Model) -> u8 {
    if is_direct_vendor_match(model) {
        0
    } else if SUBSCRIPTION_WORKER_PROVIDERS.contains(&model.provider.as_str()) {
        1
    } else if !AGGREGATOR_PROVIDERS.contains(&model.provider.as_str()) {
        2
    } else {
        3
    }
}

fn is_model_alias(id: &str) -> bool {
    if id.ends_with("-latest") {
        return true;
    }
    let bytes = id.as_bytes();
    let dated =
        bytes.len() >= 9 && bytes[bytes.len() - 9] == b'-' && bytes[bytes.len() - 8..].iter().all(u8::is_ascii_digit);
    !dated
}

fn version_part(tokens: &[String], index: usize) -> VersionPart<'_> {
    match tokens.get(index) {
        None => VersionPart::End,
        Some(token) => token.parse::<u64>().map_or(VersionPart::Text(token.as_str()), VersionPart::Number),
    }
}

fn compare_model_versions_desc(a: &str, b: &str) -> Ordering {
    let tokens_a = model_tokens(a);
    let tokens_b = model_tokens(b);
    let len = tokens_a.len().max(tokens_b.len());
    for index in 0..len {
        // Reversed so higher versions sort first in `min_by`.
        let ord = version_part(&tokens_b, index).cmp(&version_part(&tokens_a, index));
        if ord != Ordering::Equal {
            return ord;
        }
    }
    Ordering::Equal
}

fn best_match<'a>(query: &str, candidates: &[&'a Model], exact_only: bool) -> Option<&'a Model> {
    let query_tokens = model_tokens(query);
    let query_wants_free = query_tokens.iter().any(|token| token == "free" || token == "contributor");
    candidates
        .iter()
        .copied()
        .filter_map(|model| match_tier(query, &query_tokens, model, exact_only).map(|tier| (model, tier)))
        .min_by(|(ma, ta), (mb, tb)| {
            ta.cmp(tb)
                .then_with(|| is_pinned_default(mb).cmp(&is_pinned_default(ma)))
                .then_with(|| {
                    let fa = !query_wants_free && is_experimental_free_model(ma);
                    let fb = !query_wants_free && is_experimental_free_model(mb);
                    fa.cmp(&fb)
                })
                .then_with(|| worker_provider_priority(ma).cmp(&worker_provider_priority(mb)))
                .then_with(|| is_model_alias(&mb.id).cmp(&is_model_alias(&ma.id)))
                .then_with(|| compare_model_versions_desc(&ma.id, &mb.id))
                .then_with(|| {
                    let da = default_model_for(&ma.provider) == Some(ma.id.as_str());
                    let db = default_model_for(&mb.provider) == Some(mb.id.as_str());
                    db.cmp(&da)
                })
                .then_with(|| ma.provider.cmp(&mb.provider))
                .then_with(|| ma.id.cmp(&mb.id))
        })
        .map(|(model, _)| model)
}

fn resolve_in_pool(query: &str, eligible: &[Model], all_models: &[Model], exact_only: bool) -> Option<Model> {
    if let Some((provider, rest)) = split_worker_provider_prefix(query, all_models) {
        let provider_eligible: Vec<&Model> = eligible.iter().filter(|model| model.provider == provider).collect();
        if let Some(model) = best_match(rest, &provider_eligible, exact_only) {
            return Some(model.clone());
        }
        // Gateway models (e.g. openrouter's `anthropic/claude-opus-5.5`) may contain a slash
        // whose prefix matches another provider name.
        if let Some(model) = eligible.iter().find(|model| model.id.eq_ignore_ascii_case(query)) {
            return Some(model.clone());
        }
        return None;
    }
    let refs: Vec<&Model> = eligible.iter().collect();
    best_match(query, &refs, exact_only).cloned()
}

fn unavailable_model_error(
    runtime: &ModelRuntime,
    query: &str,
    eligible: &[Model],
    all_models: &[Model],
) -> anyhow::Error {
    if let Some((provider, rest)) = split_worker_provider_prefix(query, all_models) {
        let provider_all: Vec<&Model> = all_models.iter().filter(|model| model.provider == provider).collect();
        if let Some(matched) = best_match(rest, &provider_all, false) {
            if !runtime.has_configured_auth(&provider) {
                return anyhow::anyhow!("Agent needs configured credentials for {provider}");
            }
            if model_runtime::read(&runtime.extension_oauth).contains_key(&provider) {
                return anyhow::anyhow!("Agent does not run extension OAuth handlers");
            }
            if native_provider(matched).is_none() {
                let refs: Vec<&Model> = eligible.iter().collect();
                if let Some(alt) = best_match(&matched.id, &refs, false) {
                    return anyhow::anyhow!(
                        "Agent worker model {provider}/{} uses API {}, which is not supported by isolated native subagents. Use {}/{} instead.",
                        matched.id,
                        matched.api,
                        alt.provider,
                        alt.id
                    );
                }
                return anyhow::anyhow!(
                    "Agent worker model {provider}/{} uses API {}, which is not supported by isolated native subagents",
                    matched.id,
                    matched.api
                );
            }
        } else if !runtime.has_configured_auth(&provider) {
            return anyhow::anyhow!("Agent needs configured credentials for {provider}");
        }
    } else {
        let all_refs: Vec<&Model> = all_models.iter().collect();
        if let Some(matched) = best_match(query, &all_refs, false)
            && !runtime.has_configured_auth(&matched.provider)
        {
            return anyhow::anyhow!(
                "Agent needs configured credentials for {} (matched {}/{})",
                matched.provider,
                matched.provider,
                matched.id
            );
        }
    }

    let suggestions = format_suggestions(query, eligible);
    if suggestions.is_empty() {
        anyhow::anyhow!("Agent worker model {query} is unavailable")
    } else {
        anyhow::anyhow!("Agent worker model {query} is unavailable. Available worker models include: {suggestions}")
    }
}

fn format_suggestions(query: &str, eligible: &[Model]) -> String {
    if eligible.is_empty() {
        return String::new();
    }
    let query_tokens = model_tokens(query);
    let mut ranked: Vec<(usize, u8, &Model)> = eligible
        .iter()
        .map(|model| {
            let tokens = model_tokens(&model.id);
            let overlap = query_tokens.iter().filter(|q| tokens.iter().any(|t| t == *q)).count();
            (overlap, worker_provider_priority(model), model)
        })
        .collect();
    ranked.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| compare_model_versions_desc(&a.2.id, &b.2.id))
            .then_with(|| a.2.provider.cmp(&b.2.provider))
            .then_with(|| a.2.id.cmp(&b.2.id))
    });
    ranked
        .into_iter()
        .take(8)
        .map(|(_, _, model)| format!("{}/{}", model.provider, model.id))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Dispatch directly to Rust providers, rather than arbitrary extension registrations or ACP.
pub(super) fn native_provider(model: &Model) -> Option<Arc<dyn ApiProvider>> {
    #[cfg(test)]
    if model.provider == WORKER_PROVIDER
        && WORKER_MODELS.contains(&model.id.as_str())
        && let Some(faux) = pi_ai::api_provider("onx-native-subagents-faux")
    {
        return Some(faux);
    }
    use pi_ai::providers::*;
    Some(match model.api.as_str() {
        "openai-completions" => Arc::new(openai_completions::OpenAICompletions),
        "openai-responses" => Arc::new(openai_responses::OpenAIResponses),
        "openai-codex-responses" => Arc::new(openai_codex::OpenAICodexResponses),
        "azure-openai-responses" => Arc::new(azure_openai_responses::AzureOpenAIResponses),
        "anthropic-messages" => Arc::new(anthropic::AnthropicMessages),
        "bedrock-converse-stream" => Arc::new(bedrock::BedrockConverseStream),
        "google-generative-ai" => Arc::new(google::GoogleGenerativeAI),
        "google-vertex" => Arc::new(google_vertex::GoogleVertex),
        "mistral-conversations" => Arc::new(mistral::MistralConversations),
        "pi-messages" => Arc::new(pi_messages::PiMessages),
        "cursor-agent" => Arc::new(cursor::CursorAgent),
        #[cfg(test)]
        "onx-native-subagents-faux" => return pi_ai::api_provider("onx-native-subagents-faux"),
        _ => return None,
    })
}

pub(super) fn ensure_native_auth(runtime: &ModelRuntime, model: &Model) -> anyhow::Result<()> {
    let provider = &model.provider;
    ensure!(
        !model_runtime::read(&runtime.extension_oauth).contains_key(provider),
        "Agent does not run extension OAuth handlers"
    );
    if let Some(config) = runtime.registry().auth_configs().get(provider) {
        let values = config
            .api_key
            .iter()
            .chain(config.headers.values())
            .chain(config.model_headers.get(&model.id).into_iter().flat_map(|headers| headers.values()));
        ensure!(
            !values.into_iter().any(|value| is_command_config_value(value)),
            "Agent does not run credential commands"
        );
    }
    Ok(())
}
