//! OpenCode Go and Zen publish model limits, capabilities and token prices in their live lists.

use std::collections::HashSet;

use serde_json::{Value, json};

use super::{AccountModelList, Fetched, ModelListContext, Personalized, get_json};
use crate::types::{Model, ModelCost};

pub const PROVIDER: &str = "opencode-go";
pub const ZEN_PROVIDER: &str = "opencode";
const BASE_URL: &str = "https://opencode.ai/inference/go/openai/v1";
const ZEN_BASE_URL: &str = "https://opencode.ai/inference/openai/v1";

pub(super) async fn personalize(
    list: AccountModelList,
    catalog: Vec<Model>,
    context: &ModelListContext,
) -> Result<Personalized, String> {
    let (provider, label, default) = if list == AccountModelList::OpenCodeZen {
        (ZEN_PROVIDER, "OpenCode Zen", ZEN_BASE_URL)
    } else {
        (PROVIDER, "OpenCode Go", BASE_URL)
    };
    let base = context.base(default);
    // Public releases need no credentials. Opt-in custom endpoints retain the existing auth behavior.
    let headers = if base != default {
        let Some(key) = context.key() else { return Ok(Personalized::Unmatched(catalog)) };
        vec![("authorization", format!("Bearer {key}"))]
    } else {
        Vec::new()
    };
    let url = format!("{base}/models");
    let Fetched::Json(body) = get_json(context, label, &url, &headers).await? else {
        return Err(format!("{label} did not return a model catalog"));
    };
    let Some(entries) = body.get("data").and_then(Value::as_array) else {
        return Err(format!("{label} model catalog is malformed"));
    };
    let mut models = parse_models(entries, &catalog, provider, &base);
    if models.is_empty() {
        return Err(format!("{label} returned no supported chat models"));
    }
    models.extend(catalog.into_iter().filter(|model| model.model_type.as_deref().is_some_and(|kind| kind != "chat")));
    Ok(Personalized::Models(models))
}

fn parse_models(entries: &[Value], catalog: &[Model], provider: &str, base: &str) -> Vec<Model> {
    let mut seen = HashSet::new();
    entries
        .iter()
        .filter_map(|entry| {
            let id = entry.get("id")?.as_str()?;
            if id.is_empty() || entry.get("type")?.as_str()? != "chat" || !seen.insert(id) {
                return None;
            }
            let limit = |field| entry.pointer(field)?.as_u64().filter(|limit| *limit > 0);
            let price = |field| entry.pointer(field)?.as_f64().filter(|price| *price >= 0.0);
            let mut model = catalog.iter().find(|model| model.id == id).cloned().unwrap_or_default();
            model.id = id.into();
            model.name = entry.get("name").and_then(Value::as_str).unwrap_or(id).into();
            model.provider = provider.into();
            model.model_type = Some("chat".into());
            if model.api.is_empty() {
                let root = if provider == PROVIDER {
                    "https://opencode.ai/inference/go"
                } else {
                    "https://opencode.ai/inference"
                };
                let api = entry.get("api").and_then(Value::as_object);
                let supports = |name| api.is_some_and(|entries| entries.contains_key(name));
                let (adapter, url) = if supports("chat-completions") || (provider == PROVIDER && api.is_none()) {
                    ("openai-completions", base.to_owned())
                } else if supports("responses") {
                    ("openai-responses", base.to_owned())
                } else if supports("messages") {
                    ("anthropic-messages", format!("{root}/anthropic"))
                } else if supports("generate-content") {
                    ("google-generative-ai", format!("{root}/google/v1beta"))
                } else {
                    return None;
                };
                model.api = adapter.into();
                model.base_url = url;
            } else if model.api == "openai-completions" {
                model.base_url = base.into();
            }
            model.context_window = limit("/limit/context")?;
            model.max_tokens = limit("/limit/output")?;
            model.reasoning =
                entry.pointer("/capabilities/reasoning/supported").and_then(Value::as_bool).unwrap_or(false);
            model.input = vec!["text".into()];
            if entry.pointer("/modalities/input").and_then(Value::as_array).is_some_and(|inputs| {
                inputs.iter().filter_map(Value::as_str).any(|input| input == "image" || input.starts_with("image/"))
            }) {
                model.input.push("image".into());
            }
            model.cost = ModelCost {
                input: price("/cost/text/input/price")?,
                output: price("/cost/text/output/price")?,
                cache_read: price("/cost/text/input/cache/read").unwrap_or_default(),
                cache_write: price("/cost/text/input/cache/write").unwrap_or_default(),
                ..Default::default()
            };
            if let Some(efforts) = entry.pointer("/capabilities/reasoning/effort").and_then(Value::as_array) {
                model.thinking_level_map = Some(
                    efforts
                        .iter()
                        .filter_map(Value::as_str)
                        .map(|effort| (if effort == "none" { "off" } else { effort }.into(), Some(effort.into())))
                        .collect(),
                );
            }
            let mut compat = model.compat.take().filter(Value::is_object).unwrap_or_else(|| {
                if model.api != "openai-completions" {
                    return json!({});
                }
                json!({
                    "supportsStore": false,
                    "supportsDeveloperRole": false,
                    "maxTokensField": "max_tokens",
                })
            });
            if let Some(strict) =
                entry.pointer("/api/chat-completions/capabilities/tools/strict").and_then(Value::as_bool)
            {
                compat["supportsStrictMode"] = json!(strict);
            }
            if provider == PROVIDER {
                compat["opencodeGoFree"] = json!(model.cost == ModelCost::default());
                compat["opencodeGoRecovery"] = json!(
                    entry.pointer("/go/training").and_then(Value::as_bool) == Some(false)
                        && entry.pointer("/capabilities/tools/supported").and_then(Value::as_bool) == Some(true)
                        && entry.pointer("/go/limited_regions").and_then(Value::as_bool) == Some(false)
                        && model.cost == ModelCost::default()
                );
            }
            if model.api == "openai-completions" || !compat.as_object().is_some_and(|map| map.is_empty()) {
                model.compat = Some(compat);
            }
            Some(model)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_catalog_replaces_retired_models_and_marks_only_confirmed_free_tool_models() {
        let entry = |id: &str, price: f64, training: bool| {
            json!({
                "id": id, "type": "chat",
                "limit": {"context": 1048576, "output": 65536},
                "cost": {"text": {"input": {"price": price}, "output": {"price": price}}},
                "api": {"chat-completions": {}},
                "capabilities": {"tools": {"supported": true}, "reasoning": {"supported": true, "effort": ["none", "high"]}},
                "modalities": {"input": ["text", "image/png"]},
                "go": {"training": training, "limited_regions": false}
            })
        };
        let models = parse_models(
            &[entry("hy4-flash", 0.07, false), entry("hy4-flash-free", 0.0, false), entry("contributor", 0.0, true)],
            &[Model { id: "expired-free".into(), ..Default::default() }],
            PROVIDER,
            BASE_URL,
        );
        assert_eq!(
            models.iter().map(|model| model.id.as_str()).collect::<Vec<_>>(),
            ["hy4-flash", "hy4-flash-free", "contributor"]
        );
        assert_eq!(models[0].cost.input, 0.07);
        assert!(models[1].supports_images());
        assert_eq!(models[1].thinking_level_map.as_ref().unwrap()["off"].as_deref(), Some("none"));
        assert_eq!(
            models
                .iter()
                .map(|model| model.compat.as_ref().unwrap()["opencodeGoRecovery"].as_bool())
                .collect::<Vec<_>>(),
            [Some(false), Some(true), Some(false)]
        );
    }
}
