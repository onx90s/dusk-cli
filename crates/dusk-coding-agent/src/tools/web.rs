//! Native web access: `web_search` and `open_page`.
//!
//! These replace the `web-search` MCP server: same two entry points, no sidecar node
//! process, no MCP handshake, and a name the TUI can render as its own row.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{Context, bail, ensure};
use async_trait::async_trait;
use pi_agent::{AgentTool, AgentToolResult, ToolUpdateCallback};
use pi_ai::ContentBlock;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio::time::{Instant as Deadline, timeout_at};
use tokio_util::sync::CancellationToken;

use super::truncate::{DEFAULT_MAX_BYTES, TruncationOptions, format_size, truncate_head};
use super::{as_count, check_aborted, details_or_none, parse_args};

mod evidence;
mod http;
mod markup;
mod obscura;
mod page;
mod parse;
mod plan;
mod project;
mod providers;
mod rank;
mod research;
#[cfg(test)]
mod tests;
mod tokens;

use http::*;
use parse::*;
pub use parse::{SearchHit, html_to_text};

const DEFAULT_RESULTS: i64 = 10;
const MAX_RESULTS: i64 = 40;
const DEFAULT_PAGE_CHARS: i64 = 12_000;
const MAX_PAGE_CHARS: i64 = 120_000;
const QUICK_SEARCH_TIMEOUT: Duration = Duration::from_secs(12);
const SEARCH_TIMEOUT: Duration = Duration::from_secs(20);
const ADAPTIVE_SEARCH_TIMEOUT: Duration = Duration::from_secs(42);
const DEEP_SEARCH_TIMEOUT: Duration = Duration::from_secs(210);
const PAGE_TIMEOUT: Duration = Duration::from_secs(30);

pub struct WebSearchTool {
    description: String,
    client: reqwest::Client,
    api_client: reqwest::Client,
    evidence_client: Option<reqwest::Client>,
    cwd: Option<PathBuf>,
}

#[derive(Deserialize)]
struct SearchArgs {
    query: String,
    #[serde(default)]
    max_results: Option<f64>,
    #[serde(default)]
    engine: Option<String>,
    #[serde(default)]
    package: Option<String>,
    #[serde(default)]
    version: Option<String>,
    #[serde(default)]
    prefer_domains: Vec<String>,
    #[serde(default)]
    exclude_domains: Vec<String>,
    #[serde(default)]
    freshness: Option<Freshness>,
    #[serde(default)]
    region: Option<String>,
    #[serde(default)]
    depth: SearchDepth,
    #[serde(default)]
    max_searches: Option<f64>,
    #[serde(default)]
    related_queries: Vec<String>,
}

#[derive(Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum SearchDepth {
    Quick,
    #[default]
    Adaptive,
    Standard,
    Deep,
}

impl WebSearchTool {
    pub fn new() -> Self {
        Self {
            description: format!(
                "Research public web sources, starting with official or established sources and then specialist sources. Returns up to {MAX_RESULTS} ranked links, excerpts read from pages, and search coverage. Use depth deep for extensive research or genuine corroboration across sources."
            ),
            client: client(SEARCH_TIMEOUT),
            api_client: reqwest::Client::builder()
                .timeout(SEARCH_TIMEOUT)
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .expect("valid web search API client"),
            evidence_client: evidence::client().ok(),
            cwd: None,
        }
    }

    pub fn with_cwd(mut self, cwd: PathBuf) -> Self {
        self.cwd = Some(cwd);
        self
    }

    async fn bing(
        &self,
        query: &str,
        freshness: Option<Freshness>,
        locale: Option<&str>,
        cancel: &CancellationToken,
    ) -> anyhow::Result<Vec<SearchHit>> {
        let mut params: Vec<(&str, String)> =
            vec![("q", query.to_owned()), ("format", "rss".into()), ("count", "30".into())];
        if let Some(filter) = freshness.and_then(Freshness::bing_filter) {
            params.push(("filters", filter));
        }
        if let Some(mkt) = locale {
            params.push(("mkt", mkt.to_owned()));
            params.push(("setlang", mkt.to_owned()));
        }
        let request = self.client.get("https://www.bing.com/search").query(&params);
        let response = send(request, cancel).await.context("Bing request failed")?;
        let status = response.status();
        if !status.is_success() {
            bail!("Bing returned HTTP {status}");
        }
        let body = response_text(response, cancel).await?;
        Ok(parse_bing_rss(&body))
    }

    /// DuckDuckGo's HTML endpoint hands out a `vqd` token with the first page; offsets need it.
    async fn duckduckgo(
        &self,
        query: &str,
        freshness: Option<Freshness>,
        locale: Option<&str>,
        limit: usize,
        cancel: &CancellationToken,
        deadline: Deadline,
    ) -> anyhow::Result<Vec<SearchHit>> {
        check_aborted(cancel)?;
        let kl = locale.and_then(obscura::locale_to_ddg_kl);
        let mut url = reqwest::Url::parse("https://html.duckduckgo.com/html/").context("DuckDuckGo URL")?;
        {
            let mut pairs = url.query_pairs_mut();
            pairs.append_pair("q", query);
            if let Some(df) = freshness.map(Freshness::ddg_df) {
                pairs.append_pair("df", df);
            }
            if let Some(kl) = kl {
                pairs.append_pair("kl", kl);
            }
        }
        let url = url.to_string();
        // No referer here: a first navigation that claims to come from the site itself is what
        // flips DuckDuckGo into the anti-bot page. The paged POST below keeps one because it is
        // a real same-origin form submit.
        let body = timeout_at(
            deadline,
            curl_fetch(CurlRequest { url: &url, form: None, referer: None, timeout: SEARCH_TIMEOUT, cancel }),
        )
        .await
        .context("DuckDuckGo timed out")??;
        if body.contains("anomaly") || body.contains("challenge-form") {
            bail!("DuckDuckGo answered with an anti-bot page");
        }
        let mut hits = parse_duckduckgo_html(&body);
        if hits.is_empty() || hits.len() >= limit {
            return Ok(hits);
        }
        let Some(vqd) = VQD.captures(&body).and_then(|captures| captures.get(1)).map(|m| m.as_str().to_string()) else {
            return Ok(hits);
        };
        // Fetch up to 2 additional pages via the POST form when caller requests high recall.
        let max_extra = if limit > 25 { 2 } else { 1 };
        for _ in 0..max_extra {
            if hits.len() >= limit || Deadline::now() >= deadline {
                break;
            }
            match timeout_at(deadline, self.duckduckgo_page(query, freshness, kl, &vqd, hits.len(), cancel)).await {
                Ok(Ok(more)) if !more.is_empty() => hits.extend(more),
                _ => break,
            }
        }
        Ok(hits)
    }

    /// A subsequent DuckDuckGo page through the POST form the HTML endpoint requires for offsets.
    async fn duckduckgo_page(
        &self,
        query: &str,
        freshness: Option<Freshness>,
        kl: Option<&str>,
        vqd: &str,
        offset: usize,
        cancel: &CancellationToken,
    ) -> anyhow::Result<Vec<SearchHit>> {
        check_aborted(cancel)?;
        let kl = kl.unwrap_or("wt-wt");
        let mut form = format!("q={}&s={offset}&dc=11&v=l&o=json&api=d.js&kl={kl}&vqd={vqd}", urlencode(query));
        if let Some(df) = freshness.map(Freshness::ddg_df) {
            form.push_str(&format!("&df={df}"));
        }
        let body = curl_fetch(CurlRequest {
            url: "https://html.duckduckgo.com/html/",
            form: Some(form),
            referer: Some("https://html.duckduckgo.com/"),
            timeout: SEARCH_TIMEOUT,
            cancel,
        })
        .await?;
        Ok(parse_duckduckgo_html(&body))
    }
}

fn resolve_locale(explicit_region: Option<&str>, query: &str) -> Option<String> {
    if let Some(raw) = explicit_region.map(str::trim).filter(|value| !value.is_empty()) {
        let lower = raw.to_ascii_lowercase();
        if lower == "auto" {
            return research::is_portuguese(query).then(|| "pt-BR".to_owned());
        }
        return Some(match lower.as_str() {
            "br" | "pt-br" => "pt-BR".to_owned(),
            "pt" | "pt-pt" => "pt-PT".to_owned(),
            "us" | "en-us" => "en-US".to_owned(),
            "uk" | "gb" | "en-gb" => "en-GB".to_owned(),
            "es" | "es-es" => "es-ES".to_owned(),
            "mx" | "es-mx" => "es-MX".to_owned(),
            "fr" | "fr-fr" => "fr-FR".to_owned(),
            "de" | "de-de" => "de-DE".to_owned(),
            _ => raw.to_owned(),
        });
    }
    research::is_portuguese(query).then(|| "pt-BR".to_owned())
}

fn ranked_results(
    results: &research::Results,
    query: &str,
    preferred: &[String],
    version: Option<&str>,
    freshness: Option<Freshness>,
    has_package: bool,
) -> Vec<SearchHit> {
    let limit = research::MAX_SEARCHES * 10;
    let query_lower = query.to_ascii_lowercase();
    let version_tag = version.filter(|version| !version.starts_with('v')).map(|version| format!("v{version}"));
    let profile = rank::QueryProfile::new(query);
    let intent = rank::classify_intent(query, preferred, has_package, version, freshness);

    struct Entry {
        hit: SearchHit,
        rrf: f64,
        first_seen: usize,
        seen_primary: bool,
        seen_specialist: bool,
        engines: HashSet<&'static str>,
    }

    let mut by_url: HashMap<CanonicalKey, Entry> = HashMap::new();
    let mut order_counter = 0usize;
    let mut ingest = |hits: &[SearchHit], specialist: bool, clean_primary: bool, engine: &'static str| {
        let mut seen_in_list = HashSet::new();
        let list_weight = if clean_primary { 1.25 } else { 1.0 };
        for (pos, raw_hit) in hits.iter().enumerate() {
            let mut hit = raw_hit.clone();
            hit.title = bounded_line(&hit.title, 200);
            if hit.title.is_empty() || hit.url.len() > 4096 {
                continue;
            }
            let Some(url) = http_url(&hit.url) else { continue };
            let key = canonical_key(&url);
            if !seen_in_list.insert(key.clone()) {
                continue;
            }
            hit.url = url.into();
            hit.snippet = bounded_line(&hit.snippet, 400);
            let rrf_delta = list_weight / (20.0 + (pos as f64) + 1.0);
            match by_url.get_mut(&key) {
                Some(entry) => {
                    merge_hit(&mut entry.hit, hit);
                    entry.rrf += rrf_delta;
                    entry.seen_primary |= !specialist;
                    entry.seen_specialist |= specialist;
                    entry.engines.insert(engine);
                }
                None => {
                    let mut engines = HashSet::new();
                    engines.insert(engine);
                    by_url.insert(
                        key,
                        Entry {
                            hit,
                            rrf: rrf_delta,
                            first_seen: order_counter,
                            seen_primary: !specialist,
                            seen_specialist: specialist,
                            engines,
                        },
                    );
                    order_counter += 1;
                }
            }
        }
    };

    if !results.ranked_lists.is_empty() {
        for list in &results.ranked_lists {
            ingest(&list.hits, list.specialist, list.clean_primary, list.engine);
        }
    } else {
        ingest(&results.hits, false, true, "primary");
        ingest(&results.specialist_hits, true, false, "specialist");
    }

    let mut scored_with_rel: Vec<(f64, bool, usize, SearchHit)> = by_url
        .into_values()
        .map(|entry| {
            let url = http_url(&entry.hit.url).expect("canonicalized result has valid URL");
            let host = url.host_str().unwrap_or_default();
            let preferred_source = preferred.iter().any(|domain| research::host_matches(host, domain));
            let pinned_source = version.is_some_and(|version| project::url_mentions_version(&url, version));
            let version_match = [version, version_tag.as_deref()]
                .into_iter()
                .flatten()
                .any(|version| project::has_term(&entry.hit.title, version) || project::has_term(url.path(), version));
            let (lexical_delta, matched_distinctive) = rank::lexical_score(&entry.hit, &profile);
            let recency_delta = rank::recency_score(&entry.hit, freshness, intent);
            let intent_delta = rank::intent_url_bonus(intent, &query_lower, &url);

            let mut score = entry.rrf + lexical_delta + recency_delta + intent_delta;
            if entry.seen_primary && entry.seen_specialist {
                score += 0.03;
            }
            if entry.engines.len() >= 2 {
                score += 0.035 * ((entry.engines.len() - 1).min(3) as f64);
            }
            if preferred_source {
                score += 0.075;
            }
            if pinned_source {
                score += 0.085;
            }
            if version_match {
                score += 0.03;
            }
            if !entry.hit.snippet.is_empty() {
                score += 0.01;
            }
            if is_spam_host(host) {
                score -= 0.30;
            }
            (score, matched_distinctive, entry.first_seen, entry.hit)
        })
        .collect();

    // When we already have enough relevant hits, drop completely off-topic stragglers
    // (such as poisoned SERP noise) so they never pollute the returned list.
    let relevant_count = scored_with_rel.iter().filter(|(_, matched, _, _)| *matched).count();
    if relevant_count >= 5 {
        scored_with_rel.retain(|(_, matched, _, _)| *matched);
    }

    let mut scored: Vec<(f64, usize, SearchHit)> =
        scored_with_rel.into_iter().map(|(score, _, first_seen, hit)| (score, first_seen, hit)).collect();
    scored.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));

    let diversified = rank::diversify_ranked(scored, preferred, 2);
    diversified.into_iter().take(limit).collect()
}

impl Default for WebSearchTool {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl AgentTool for WebSearchTool {
    fn annotations(&self) -> Option<&pi_agent::ToolAnnotations> {
        Some(&super::READ_ONLY_ANNOTATIONS)
    }

    fn name(&self) -> &str {
        "web_search"
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "query": { "type": "string", "description": "The search query, in the words a person would type" },
                "max_results": {
                    "type": "number",
                    "description": format!("Maximum results to return (default {DEFAULT_RESULTS}, max {MAX_RESULTS})")
                },
                "engine": {
                    "type": "string",
                    "enum": ["auto", "bing", "duckduckgo", "brave", "exa", "perplexity", "tavily", "searxng"],
                    "description": "Auto fans out across local Obscura browser engines (DuckDuckGo, Brave, Bing) first, with configured APIs and public search as fallback. Explicit API engines require their own key/URL."
                },
                "package": {
                    "type": "string",
                    "description": "Dependency name for project-specific docs or fixes. The workspace lockfile or pinned manifest can supply the version."
                },
                "version": {
                    "type": "string",
                    "description": "Explicit version or major version, such as 18 or 1.2.3. Overrides the workspace version."
                },
                "prefer_domains": {
                    "type": "array",
                    "items": {"type": "string"},
                    "description": "Known authoritative hosts for this task, such as react.dev or docs.rs. Prefer matching results."
                },
                "exclude_domains": {
                    "type": "array",
                    "items": {"type": "string"},
                    "description": "Hosts to exclude from search results (up to 16 domains)."
                },
                "freshness": {
                    "type": "string",
                    "enum": ["day", "week", "month", "year"],
                    "description": "Optional recency filter to prioritize recent pages (past day, week, month, or year)."
                },
                "region": {
                    "type": "string",
                    "description": "Optional region/locale hint (such as 'br', 'pt-BR', 'us', 'en-US'). Defaults to automatic detection from the query language."
                },
                "depth": {
                    "type": "string",
                    "enum": ["quick", "adaptive", "standard", "deep"],
                    "description": "Quick runs 1 clean search for fast lookups. Adaptive starts with both source groups and expands when opened evidence is weak. Standard checks both groups once. Deep plans 120 explicit searches."
                },
                "max_searches": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": research::MAX_SEARCHES,
                    "description": "Explicit query budget. Quick uses 1, standard uses 2, adaptive uses up to 12, and deep uses 120."
                },
                "related_queries": {
                    "type": "array",
                    "maxItems": 24,
                    "items": { "type": "string" },
                    "description": "Focused subquestions, competing explanations, exact errors, or alternate terminology to prioritize in deep research."
                }
            },
            "required": ["query"]
        })
    }

    fn prompt_snippet(&self) -> Option<&str> {
        super::builtin_snippet("web_search")
    }

    fn prompt_guidelines(&self) -> Vec<String> {
        super::builtin_guidelines("web_search")
    }

    async fn execute(
        &self,
        _tool_call_id: &str,
        args: Value,
        cancel: CancellationToken,
        on_update: ToolUpdateCallback,
    ) -> anyhow::Result<AgentToolResult> {
        let args: SearchArgs = parse_args("web_search", args)?;
        let query = args.query.trim();
        ensure!(!query.is_empty(), "query must not be empty");
        ensure!(
            query.len() <= 2048 && !query.chars().any(|ch| ch.is_control() && !ch.is_whitespace()),
            "query must be plain text up to 2048 bytes"
        );
        let package = args.package.as_deref().map(str::trim);
        ensure!(package.is_none_or(project::valid_package), "package must be a dependency name");
        let explicit_version = args.version.as_deref().map(str::trim);
        ensure!(explicit_version.is_none_or(project::valid_version), "version must be a version number");
        let limit = as_count(args.max_results).unwrap_or(DEFAULT_RESULTS).clamp(1, MAX_RESULTS) as usize;
        let default_count = match args.depth {
            SearchDepth::Quick => 1,
            SearchDepth::Deep => research::DEFAULT_DEEP_SEARCHES as i64,
            SearchDepth::Adaptive | SearchDepth::Standard => 2,
        };
        let count =
            as_count(args.max_searches).unwrap_or(default_count).clamp(1, research::MAX_SEARCHES as i64) as usize;
        let quick = args.depth == SearchDepth::Quick && count == 1;
        let deep = args.depth == SearchDepth::Deep || count > 2;
        let adaptive = args.depth == SearchDepth::Adaptive && args.max_searches.is_none();
        let started = Instant::now();
        let deadline = Deadline::now()
            + if deep {
                DEEP_SEARCH_TIMEOUT
            } else if adaptive {
                ADAPTIVE_SEARCH_TIMEOUT
            } else if quick {
                QUICK_SEARCH_TIMEOUT
            } else {
                SEARCH_TIMEOUT
            };
        let local_version = if let (None, Some(cwd), Some(package)) = (explicit_version, &self.cwd, package) {
            tokio::select! {
                biased;
                () = cancel.cancelled() => bail!("Operation aborted"),
                version = timeout_at(Deadline::now() + Duration::from_millis(500), project::version(cwd, package)) => {
                    version.ok().flatten()
                }
            }
        } else {
            None
        };
        let version = explicit_version.or(local_version.as_deref());
        let mut search_query = query.to_owned();
        for term in [package, version].into_iter().flatten() {
            if !project::has_term(&search_query, term) {
                search_query.push(' ');
                search_query.push_str(term);
            }
        }
        let mut preferred = args
            .prefer_domains
            .iter()
            .take(8)
            .filter_map(|domain| {
                let url = http_url(&format!("https://{}", domain.trim()))?;
                url.host_str().map(String::from)
            })
            .collect::<Vec<_>>();
        let excluded = args
            .exclude_domains
            .iter()
            .take(16)
            .filter_map(|domain| {
                let url = http_url(&format!("https://{}", domain.trim()))?;
                url.host_str().map(String::from)
            })
            .collect::<Vec<_>>();
        if let Some(package) = package {
            let discovered = if let Some(cwd) = &self.cwd {
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => bail!("Operation aborted"),
                    domains = timeout_at(
                        Deadline::now() + Duration::from_millis(400),
                        project::package_docs_domains(cwd, package),
                    ) => domains.unwrap_or_else(|_| project::docs_domains(package).iter().map(|d| (*d).to_owned()).collect()),
                }
            } else {
                project::docs_domains(package).iter().map(|d| (*d).to_owned()).collect()
            };
            for domain in discovered {
                if !preferred.iter().any(|entry| entry == &domain) {
                    preferred.push(domain);
                }
            }
        }
        let fetch_budget = if deep {
            Duration::from_secs(12)
        } else if quick {
            Duration::from_secs(3)
        } else {
            Duration::from_secs(5)
        };
        let locale = resolve_locale(args.region.as_deref(), query);
        let plan = research::Plan {
            query: &search_query,
            related: &args.related_queries,
            domains: &preferred,
            exclude_domains: &excluded,
            freshness: args.freshness,
            locale: locale.as_deref(),
            version,
            has_package: package.is_some(),
            count,
            limit,
            engine: research::Engine::parse(args.engine.as_deref()),
        };
        let first_deadline = if adaptive { deadline.min(Deadline::now() + SEARCH_TIMEOUT) } else { deadline };
        let mut results =
            research::search(self, plan, first_deadline - fetch_budget, &cancel, &on_update, false).await?;
        let mut hits = ranked_results(&results, query, &preferred, version, args.freshness, package.is_some());
        let mut sources = Vec::new();
        if let Some(client) = &self.evidence_client {
            on_update(AgentToolResult::text("Opening sources and checking for relevant excerpts…"));
            let evidence_limit = if deep {
                10
            } else if quick {
                2
            } else {
                3
            };
            sources = evidence::collect(client, &hits, query, version, evidence_limit, first_deadline, &cancel).await;
            check_aborted(&cancel)?;
            let needs_more_hits = hits.len() < limit.min(6);
            if adaptive
                && (needs_more_hits || !evidence::sufficient(&sources, &preferred, version))
                && Deadline::now() < deadline - fetch_budget
            {
                on_update(AgentToolResult::text("Expanding research for stronger source evidence…"));
                let mut adaptive_related = args.related_queries.clone();
                if adaptive_related.is_empty() {
                    let prf_terms = rank::extract_expansion_terms(&hits, query, 3);
                    if !prf_terms.is_empty() {
                        adaptive_related.push(format!("{search_query} {}", prf_terms.join(" ")));
                    }
                }
                let next = research::Plan {
                    query: &search_query,
                    related: &adaptive_related,
                    domains: &preferred,
                    exclude_domains: &excluded,
                    freshness: args.freshness,
                    locale: locale.as_deref(),
                    version,
                    has_package: package.is_some(),
                    count: research::ADAPTIVE_SEARCHES,
                    limit,
                    engine: research::Engine::parse(args.engine.as_deref()),
                };
                let extra = research::search(self, next, deadline - fetch_budget, &cancel, &on_update, true).await?;
                results.extend(extra);
                hits = ranked_results(&results, query, &preferred, version, args.freshness, package.is_some());
                let fresh = hits
                    .iter()
                    .filter(|hit| !sources.iter().any(|source| source.url == hit.url))
                    .cloned()
                    .collect::<Vec<_>>();
                for source in evidence::collect(client, &fresh, query, version, 4, deadline, &cancel).await {
                    if !sources.iter().any(|previous| previous.url == source.url) {
                        sources.push(source);
                    }
                }
            }
        }
        check_aborted(&cancel)?;
        hits.truncate(limit);

        let elapsed_ms = started.elapsed().as_millis() as u64;
        let engines: Vec<_> = results.engines.into_iter().collect();
        let used = match engines.as_slice() {
            [engine] => *engine,
            _ => "multiple",
        };
        let coverage = results.coverage;
        let mut output = String::new();
        for (index, hit) in hits.iter().enumerate() {
            output.push_str(&format!("{}. {}\n   {}\n", index + 1, hit.title, hit.url));
            if !hit.snippet.is_empty() {
                output.push_str(&format!("   {}\n", hit.snippet));
            }
            output.push('\n');
        }
        if hits.is_empty() {
            output = format!("No results for \"{search_query}\" ({used}).");
        }
        let mut evidence = format!(
            "Research coverage: {}/{} queries completed ({} attempted, {} with results, {} in the established pass, {} in the specialist pass). {} source excerpts read.\n",
            coverage.completed,
            coverage.planned,
            coverage.attempted,
            coverage.with_results,
            coverage.primary_completed,
            coverage.specialist_completed,
            sources.len()
        );
        for source in &sources {
            let version_label = if source.version_in_url { " · requested version in URL" } else { "" };
            evidence.push_str(&format!("\n{}{}\n{}\n> {}\n", source.title, version_label, source.url, source.excerpt));
        }
        evidence.push_str(
            "\nUse opened excerpts as evidence and compare their actual claims. Search snippets are leads.\n\n",
        );
        evidence.push_str(&output);
        let truncation = truncate_head(&evidence, TruncationOptions::bytes_only());
        let mut body = truncation.content.trim_end().to_string();
        if truncation.truncated {
            body.push_str(&format!(
                "\n\n[truncated at {}. Refine the query or request fewer results.]",
                format_size(DEFAULT_MAX_BYTES)
            ));
        }
        let mut details = Map::new();
        details.insert("query".into(), json!(query));
        details.insert("searchQuery".into(), json!(search_query));
        details.insert("engine".into(), json!(used));
        details.insert("engines".into(), json!(engines));
        details.insert("coverage".into(), json!(coverage));
        details.insert("sources".into(), json!(sources));
        details.insert("resultCount".into(), json!(hits.len()));
        details.insert("results".into(), json!(hits));
        details.insert("elapsedMs".into(), json!(elapsed_ms));
        if let Some(version) = version {
            details.insert("projectVersion".into(), json!(version));
        }
        if let Some(reason) = results.fallback {
            details.insert("fallbackReason".into(), json!(reason));
        }
        Ok(AgentToolResult {
            content: vec![ContentBlock::text(body)],
            details: details_or_none(details),
            ..Default::default()
        })
    }
}

// --------------------------------------------------------------------------------------
// open_page
// --------------------------------------------------------------------------------------

pub struct OpenPageTool {
    description: String,
    client: reqwest::Client,
}

#[derive(Deserialize)]
struct PageArgs {
    url: String,
    #[serde(default)]
    max_chars: Option<f64>,
    #[serde(default)]
    section: Option<String>,
    #[serde(default)]
    offset_chars: Option<f64>,
}

impl OpenPageTool {
    pub fn new() -> Self {
        Self {
            description: format!(
                "Fetch one URL and return readable content, preserving HTML headings, code blocks and tables. Use section or a URL anchor to read the relevant part of long documentation. Defaults to {DEFAULT_PAGE_CHARS} characters; continue with nextOffset when the output is truncated."
            ),
            client: client(PAGE_TIMEOUT),
        }
    }
}

impl Default for OpenPageTool {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl AgentTool for OpenPageTool {
    fn annotations(&self) -> Option<&pi_agent::ToolAnnotations> {
        Some(&super::READ_ONLY_ANNOTATIONS)
    }

    fn name(&self) -> &str {
        "open_page"
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "url": { "type": "string", "description": "Absolute URL, http or https" },
                "max_chars": {
                    "type": "number",
                    "description": format!("Maximum characters of text to return (default {DEFAULT_PAGE_CHARS}, max {MAX_PAGE_CHARS})")
                },
                "section": {
                    "type": "string",
                    "description": "HTML heading or element ID to focus on. An explicit section takes priority over a URL fragment."
                },
                "offset_chars": {
                    "type": "number",
                    "description": "Start at this character offset in the selected content. Use nextOffset from the previous result."
                }
            },
            "required": ["url"]
        })
    }

    fn prompt_snippet(&self) -> Option<&str> {
        super::builtin_snippet("open_page")
    }

    fn prompt_guidelines(&self) -> Vec<String> {
        super::builtin_guidelines("open_page")
    }

    async fn execute(
        &self,
        _tool_call_id: &str,
        args: Value,
        cancel: CancellationToken,
        _on_update: ToolUpdateCallback,
    ) -> anyhow::Result<AgentToolResult> {
        let args: PageArgs = parse_args("open_page", args)?;
        let url = args.url.trim();
        let request_url = http_url(url).context("url must be an absolute HTTP or HTTPS URL without credentials")?;
        let offset = as_count(args.offset_chars).unwrap_or(0).max(0) as usize;
        let max_chars = as_count(args.max_chars).unwrap_or(DEFAULT_PAGE_CHARS).clamp(500, MAX_PAGE_CHARS) as usize;
        let section = args.section.as_deref().map(str::trim).filter(|name| !name.is_empty());
        check_aborted(&cancel)?;
        let started = Instant::now();
        let (final_url, page::PageText { text, title, section }) =
            page::fetch(&self.client, &request_url, section, page::FetchOptions::OPEN_PAGE, &cancel).await?;
        let char_count = text.chars().count();
        ensure!(offset < char_count, "offset_chars is beyond the end of the page ({char_count} characters)");
        let next = offset.saturating_add(max_chars);
        let truncated = next < char_count;
        let shown: String = text.chars().skip(offset).take(max_chars).collect();
        let elapsed_ms = started.elapsed().as_millis() as u64;
        let mut output = shown;
        if truncated {
            output.push_str(&format!(
                "\n\n[More content available. Call open_page again with offset_chars={next} to continue.]"
            ));
        }
        let mut details = Map::new();
        details.insert("url".into(), json!(url));
        details.insert("finalUrl".into(), json!(final_url.as_str()));
        details.insert("offset".into(), json!(offset));
        details.insert("truncated".into(), json!(truncated));
        details.insert("elapsedMs".into(), json!(elapsed_ms));
        details.insert("charCount".into(), json!(char_count));
        if let Some(title) = title {
            details.insert("title".into(), json!(title));
        }
        if let Some(section) = section {
            details.insert("section".into(), json!(section));
        }
        if truncated {
            details.insert("nextOffset".into(), json!(next));
        }
        Ok(AgentToolResult {
            content: vec![ContentBlock::text(output)],
            details: details_or_none(details),
            ..Default::default()
        })
    }
}
