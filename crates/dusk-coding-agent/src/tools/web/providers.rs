use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use reqwest::{StatusCode, Url};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use super::{Freshness, SearchHit, response_text, send};

const DEFAULT_RATE_LIMIT_COOLDOWN: Duration = Duration::from_secs(30);
const SERVER_ERROR_COOLDOWN: Duration = Duration::from_secs(10);
const MIN_COOLDOWN_SECS: u64 = 5;
const MAX_COOLDOWN_SECS: u64 = 120;

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub(super) enum Provider {
    Exa,
    Perplexity,
    Brave,
    Tavily,
    Searxng,
}

impl Provider {
    pub(super) const AUTO_ORDER: [Self; 5] = [Self::Exa, Self::Brave, Self::Tavily, Self::Perplexity, Self::Searxng];

    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Exa => "exa",
            Self::Perplexity => "perplexity",
            Self::Brave => "brave",
            Self::Tavily => "tavily",
            Self::Searxng => "searxng",
        }
    }

    pub(super) fn key_name(self) -> &'static str {
        match self {
            Self::Exa => "EXA_API_KEY",
            Self::Perplexity => "PERPLEXITY_API_KEY",
            Self::Brave => "BRAVE_API_KEY",
            Self::Tavily => "TAVILY_API_KEY",
            Self::Searxng => "SEARXNG_URL",
        }
    }

    fn endpoint(self, configured: &str) -> String {
        match self {
            Self::Exa => "https://api.exa.ai/search".into(),
            Self::Perplexity => "https://api.perplexity.ai/search".into(),
            Self::Brave => "https://api.search.brave.com/res/v1/web/search".into(),
            Self::Tavily => "https://api.tavily.com/search".into(),
            Self::Searxng => format!("{}/search", configured.trim().trim_end_matches('/')),
        }
    }

    fn body(
        self,
        query: &str,
        domains: &[String],
        exclude_domains: &[String],
        freshness: Option<Freshness>,
        limit: usize,
    ) -> Value {
        let mut body = match self {
            Self::Exa => {
                json!({ "query": query, "type": "auto", "numResults": limit, "contents": { "highlights": true } })
            }
            Self::Perplexity => {
                json!({ "query": query, "max_results": limit.min(20), "max_tokens_per_page": 384, "search_type": "web" })
            }
            Self::Tavily => {
                json!({ "query": query, "max_results": limit.min(20), "search_depth": "basic" })
            }
            Self::Brave | Self::Searxng => Value::Null,
        };
        match self {
            Self::Exa => {
                if !domains.is_empty() {
                    body["includeDomains"] = json!(domains);
                }
                if !exclude_domains.is_empty() {
                    body["excludeDomains"] = json!(exclude_domains);
                }
                if let Some(freshness) = freshness {
                    body["startPublishedDate"] = json!(freshness.iso_start_date());
                }
            }
            Self::Perplexity => {
                let mut filter: Vec<String> = domains.to_vec();
                for domain in exclude_domains {
                    filter.push(format!("-{domain}"));
                }
                if !filter.is_empty() {
                    body["search_domain_filter"] = json!(filter);
                }
                if let Some(freshness) = freshness {
                    body["search_recency_filter"] = json!(freshness.as_str());
                }
            }
            Self::Tavily => {
                if !domains.is_empty() {
                    body["include_domains"] = json!(domains);
                }
                if !exclude_domains.is_empty() {
                    body["exclude_domains"] = json!(exclude_domains);
                }
                if let Some(freshness) = freshness {
                    body["time_range"] = json!(freshness.as_str());
                }
            }
            Self::Brave | Self::Searxng => {}
        }
        body
    }
}

#[derive(Default, Clone, Copy)]
struct ProviderHealth {
    permanently_unavailable: bool,
    cooldown_until: Option<Instant>,
}

static GLOBAL_HEALTH: LazyLock<Mutex<HashMap<Provider, ProviderHealth>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

pub(super) struct SearchApi {
    pub(super) provider: Provider,
    key: String,
    local_health: Option<Mutex<ProviderHealth>>,
}

#[derive(Deserialize)]
struct SearchResponse {
    #[serde(default)]
    results: Vec<ApiHit>,
}

#[derive(Deserialize)]
struct ApiHit {
    #[serde(default)]
    title: Option<String>,
    url: String,
    #[serde(default)]
    snippet: Option<String>,
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    highlights: Option<Vec<String>>,
    #[serde(default, alias = "publishedDate", alias = "published_date", alias = "date")]
    published_at: Option<String>,
}

#[derive(Deserialize)]
struct BraveResponse {
    #[serde(default)]
    web: Option<BraveWeb>,
}

#[derive(Deserialize)]
struct BraveWeb {
    #[serde(default)]
    results: Vec<BraveHit>,
}

#[derive(Deserialize)]
struct BraveHit {
    #[serde(default)]
    title: Option<String>,
    url: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    extra_snippets: Option<Vec<String>>,
    #[serde(default, alias = "page_age")]
    age: Option<String>,
}

impl SearchApi {
    pub(super) fn from_env(provider: Provider) -> Option<Self> {
        let key = std::env::var(provider.key_name()).ok()?;
        let trimmed = key.trim();
        if trimmed.is_empty() {
            return None;
        }
        if provider == Provider::Searxng {
            let url = Url::parse(trimmed).ok()?;
            if !matches!(url.scheme(), "http" | "https") {
                return None;
            }
        }
        Some(Self { provider, key: trimmed.to_owned(), local_health: None })
    }

    fn health_snapshot(&self) -> ProviderHealth {
        if let Some(local) = &self.local_health {
            return *local.lock().unwrap_or_else(|poison| poison.into_inner());
        }
        let guard = GLOBAL_HEALTH.lock().unwrap_or_else(|poison| poison.into_inner());
        guard.get(&self.provider).copied().unwrap_or_default()
    }

    fn update_health(&self, update: impl FnOnce(&mut ProviderHealth)) {
        if let Some(local) = &self.local_health {
            let mut guard = local.lock().unwrap_or_else(|poison| poison.into_inner());
            update(&mut guard);
            return;
        }
        let mut guard = GLOBAL_HEALTH.lock().unwrap_or_else(|poison| poison.into_inner());
        update(guard.entry(self.provider).or_default());
    }

    pub(super) fn available(&self) -> bool {
        let health = self.health_snapshot();
        !health.permanently_unavailable && health.cooldown_until.is_none_or(|until| Instant::now() >= until)
    }

    fn record_status(&self, status: StatusCode, retry_after: Option<&str>) {
        self.update_health(|health| {
            if matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN | StatusCode::PAYMENT_REQUIRED) {
                health.permanently_unavailable = true;
            } else if status == StatusCode::TOO_MANY_REQUESTS {
                let cooldown = retry_after
                    .and_then(|value| value.trim().parse::<u64>().ok())
                    .map(|secs| Duration::from_secs(secs.clamp(MIN_COOLDOWN_SECS, MAX_COOLDOWN_SECS)))
                    .unwrap_or(DEFAULT_RATE_LIMIT_COOLDOWN);
                health.cooldown_until = Some(Instant::now() + cooldown);
            } else if status.is_server_error() {
                health.cooldown_until = Some(Instant::now() + SERVER_ERROR_COOLDOWN);
            }
        });
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn search(
        &self,
        client: &reqwest::Client,
        query: &str,
        domains: &[String],
        exclude_domains: &[String],
        freshness: Option<Freshness>,
        limit: usize,
        cancel: &CancellationToken,
    ) -> anyhow::Result<Vec<SearchHit>> {
        let endpoint = self.provider.endpoint(&self.key);
        self.search_at(client, &endpoint, query, domains, exclude_domains, freshness, limit, cancel).await
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn search_at(
        &self,
        client: &reqwest::Client,
        url: &str,
        query: &str,
        domains: &[String],
        exclude_domains: &[String],
        freshness: Option<Freshness>,
        limit: usize,
        cancel: &CancellationToken,
    ) -> anyhow::Result<Vec<SearchHit>> {
        let name = self.provider.name();
        let request = match self.provider {
            Provider::Brave => {
                let scoped = super::research::format_scoped_query(query, domains, exclude_domains);
                let mut params =
                    vec![("q", scoped), ("count", limit.clamp(1, 20).to_string()), ("extra_snippets", "true".into())];
                if let Some(freshness) = freshness {
                    params.push(("freshness", freshness.brave_tf().to_owned()));
                }
                client
                    .get(url)
                    .header("X-Subscription-Token", self.key.trim())
                    .header(reqwest::header::ACCEPT, "application/json")
                    .query(&params)
            }
            Provider::Searxng => {
                let scoped = super::research::format_scoped_query(query, domains, exclude_domains);
                let mut params = vec![("q", scoped), ("format", "json".into())];
                if let Some(freshness) = freshness {
                    params.push(("time_range", freshness.as_str().to_owned()));
                }
                client.get(url).header(reqwest::header::ACCEPT, "application/json").query(&params)
            }
            Provider::Tavily => {
                let mut body = self.provider.body(query, domains, exclude_domains, freshness, limit);
                body["api_key"] = json!(self.key.trim());
                client.post(url).json(&body)
            }
            Provider::Exa | Provider::Perplexity => client
                .post(url)
                .bearer_auth(self.key.trim())
                .json(&self.provider.body(query, domains, exclude_domains, freshness, limit)),
        };
        let response = send(request, cancel).await.with_context(|| format!("{name} search request failed"))?;
        let status = response.status();
        let retry_after = response
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        self.record_status(status, retry_after.as_deref());
        if !status.is_success() {
            bail!("{name} returned HTTP {status}");
        }
        let text = response_text(response, cancel).await?;
        if self.provider == Provider::Brave {
            let parsed: BraveResponse =
                serde_json::from_str(&text).with_context(|| format!("Invalid {name} search response"))?;
            return Ok(parsed
                .web
                .map(|web| web.results)
                .unwrap_or_default()
                .into_iter()
                .take(limit)
                .map(|hit| {
                    let snippet = match (hit.description, hit.extra_snippets) {
                        (Some(desc), Some(extra)) if !extra.is_empty() => format!("{desc} {}", extra.join(" ")),
                        (Some(desc), _) => desc,
                        (None, Some(extra)) => extra.join(" "),
                        (None, None) => String::new(),
                    };
                    SearchHit {
                        title: hit.title.filter(|t| !t.trim().is_empty()).unwrap_or_else(|| hit.url.clone()),
                        url: hit.url,
                        snippet,
                        published_at: hit.age,
                    }
                })
                .collect());
        }

        let response: SearchResponse =
            serde_json::from_str(&text).with_context(|| format!("Invalid {name} search response"))?;
        Ok(response
            .results
            .into_iter()
            .take(limit)
            .map(|hit| SearchHit {
                title: hit.title.filter(|title| !title.trim().is_empty()).unwrap_or_else(|| hit.url.clone()),
                url: hit.url,
                snippet: hit.snippet.or(hit.content).unwrap_or_else(|| hit.highlights.unwrap_or_default().join(" ")),
                published_at: hit.published_at,
            })
            .collect())
    }

    #[cfg(test)]
    pub(super) fn fixture(provider: Provider) -> Self {
        Self { provider, key: "fixture".into(), local_health: Some(Mutex::new(ProviderHealth::default())) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rate_limit_uses_temporary_cooldown_while_auth_failure_disables_permanently() {
        let api = SearchApi::fixture(Provider::Exa);
        assert!(api.available());
        api.record_status(StatusCode::TOO_MANY_REQUESTS, Some("5"));
        assert!(!api.available());
        // Simulate cooldown expiry
        api.update_health(|health| {
            health.cooldown_until = Some(Instant::now() - Duration::from_secs(1));
        });
        assert!(api.available());
        api.record_status(StatusCode::INTERNAL_SERVER_ERROR, None);
        assert!(!api.available());
        api.update_health(|health| {
            health.cooldown_until = Some(Instant::now() - Duration::from_secs(1));
        });
        api.record_status(StatusCode::UNAUTHORIZED, None);
        assert!(!api.available());
    }

    #[test]
    fn request_bodies_include_freshness_and_exclusions() {
        let exa = Provider::Exa.body("rust", &["docs.rs".into()], &["spam.example".into()], Some(Freshness::Week), 5);
        assert_eq!(exa["includeDomains"], json!(["docs.rs"]));
        assert_eq!(exa["excludeDomains"], json!(["spam.example"]));
        assert!(exa["startPublishedDate"].as_str().is_some_and(|date| date.len() >= 10));

        let pplx =
            Provider::Perplexity.body("rust", &["docs.rs".into()], &["spam.example".into()], Some(Freshness::Month), 5);
        assert_eq!(pplx["search_domain_filter"], json!(["docs.rs", "-spam.example"]));
        assert_eq!(pplx["search_recency_filter"], json!("month"));

        let tavily =
            Provider::Tavily.body("rust", &["docs.rs".into()], &["spam.example".into()], Some(Freshness::Day), 5);
        assert_eq!(tavily["include_domains"], json!(["docs.rs"]));
        assert_eq!(tavily["exclude_domains"], json!(["spam.example"]));
        assert_eq!(tavily["time_range"], json!("day"));
    }
}
