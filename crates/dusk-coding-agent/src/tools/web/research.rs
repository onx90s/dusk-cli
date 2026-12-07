use std::collections::{BTreeSet, HashSet};
use std::future::Future;
use std::time::Duration;

use anyhow::{Context, bail};
use futures::{StreamExt, stream};
use pi_agent::{AgentToolResult, ToolUpdateCallback};
use serde::Serialize;
use tokio::time::{Instant, timeout_at};
use tokio_util::sync::CancellationToken;

use super::providers::{Provider, SearchApi};
use super::rank::{self, QueryIntent};
use super::{Freshness, MAX_RESULTS, SearchHit, WebSearchTool, bounded_line, check_aborted, dedupe, http_url, project};

pub(super) const DEFAULT_DEEP_SEARCHES: usize = 120;
pub(super) const MAX_SEARCHES: usize = 240;
pub(super) const ADAPTIVE_SEARCHES: usize = 12;
const PARALLEL_SEARCHES: usize = 4;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(8);

const TECH_PRIMARY_ANGLES: &[&str] = &[
    "official documentation",
    "API reference",
    "upstream source",
    "official release notes",
    "maintainer statement",
    "official examples",
    "migration guide",
    "specification",
    "version history",
    "compatibility matrix",
    "original announcement",
    "reference implementation",
];
const TECH_PRIMARY_SCOPES: &[&str] = &[
    "",
    "github.com",
    "docs.rs",
    "developer.mozilla.org",
    "learn.microsoft.com",
    "docs.python.org",
    "ietf.org",
    "gitlab.com",
    "npmjs.com",
];
const TECH_SPECIALIST_ANGLES: &[&str] = &[
    "independent technical analysis",
    "minimal reproduction",
    "maintainer discussion",
    "real-world examples",
    "alternative explanation",
    "counterexample",
    "edge cases",
    "compatibility report",
    "regression report",
    "community workaround",
    "implementation notes",
    "mailing list",
    "production experience",
    "benchmark methodology",
    "independent confirmation",
    "forum thread",
    "author correction",
    "patch discussion",
    "historical behavior",
    "constraints and tradeoffs",
    "failure analysis",
    "unresolved questions",
    "blog post",
    "original report",
];
const TECH_SPECIALIST_SCOPES: &[&str] = &[
    "",
    "stackoverflow.com",
    "news.ycombinator.com",
    "users.rust-lang.org",
    "discuss.python.org",
    "dev.to",
    "lobste.rs",
    "gitlab.com",
    "groups.google.com",
    "github.com",
    "reddit.com",
];

const PT_ACADEMIC_PRIMARY_ANGLES: &[&str] = &[
    "artigo científico",
    "estudo revisão sistemática",
    "pesquisa universitária",
    "dados científicos",
    "publicação científica",
    "revisão bibliográfica",
    "estudo clínico",
    "relatório científico",
    "evidências científicas",
    "metodologia resultados",
    "estudo recente",
    "síntese científica",
];
const PT_ACADEMIC_PRIMARY_SCOPES: &[&str] =
    &["", "scielo.br", "pubmed.ncbi.nlm.nih.gov", "sciencedirect.com", "pt.wikipedia.org", "fapesp.br", "fiocruz.br"];
const PT_ACADEMIC_SPECIALIST_ANGLES: &[&str] = &[
    "pesquisa científica resultados",
    "artigo completo pdf",
    "meta-análise",
    "estudo experimental",
    "descobertas recentes",
    "revisão por pares",
    "discussão científica",
    "ensaios clínicos",
    "revista científica",
    "referências científicas",
    "estudo comparativo",
    "análise laboratorial",
];
const PT_ACADEMIC_SPECIALIST_SCOPES: &[&str] =
    &["", "researchgate.net", "nature.com", "scholar.google.com", "scielo.org", "ncbi.nlm.nih.gov"];

const EN_ACADEMIC_PRIMARY_ANGLES: &[&str] = &[
    "peer reviewed study",
    "systematic review",
    "research paper",
    "scientific findings",
    "meta-analysis",
    "journal article",
    "clinical study",
    "empirical evidence",
    "experimental results",
    "recent research",
    "literature review",
    "scientific overview",
];
const EN_ACADEMIC_PRIMARY_SCOPES: &[&str] =
    &["", "pubmed.ncbi.nlm.nih.gov", "nature.com", "sciencedirect.com", "arxiv.org", "science.org", "en.wikipedia.org"];
const EN_ACADEMIC_SPECIALIST_ANGLES: &[&str] = &[
    "scientific analysis",
    "methodology results",
    "replication study",
    "preprint paper",
    "limitations discussion",
    "follow-up study",
    "research findings",
    "case study",
    "longitudinal study",
    "open access paper",
    "scientific debate",
    "data analysis",
];
const EN_ACADEMIC_SPECIALIST_SCOPES: &[&str] =
    &["", "researchgate.net", "pmc.ncbi.nlm.nih.gov", "scholar.google.com", "biorxiv.org", "springer.com"];

const PT_PRIMARY_ANGLES: &[&str] = &[
    "fonte oficial",
    "guia completo",
    "resumo",
    "detalhes",
    "dados oficiais",
    "comparativo",
    "explicação",
    "atualizado",
    "panorama",
    "referência",
    "perguntas frequentes",
    "comunicado oficial",
];
const PT_PRIMARY_SCOPES: &[&str] = &["", "pt.wikipedia.org", "gov.br", "bbc.com", "g1.globo.com"];
const PT_SPECIALIST_ANGLES: &[&str] = &[
    "análise",
    "comparação",
    "prós e contras",
    "opinião",
    "experiência prática",
    "problemas comuns",
    "alternativas",
    "discussão",
    "avaliação",
    "estudo de caso",
    "relato",
    "crítica",
];
const PT_SPECIALIST_SCOPES: &[&str] = &["", "reddit.com", "tabnews.com.br", "tecnoblog.net", "canaltech.com.br"];

const GENERAL_EN_PRIMARY_ANGLES: &[&str] = &[
    "overview",
    "official source",
    "summary",
    "details",
    "guide",
    "facts",
    "comparison",
    "timeline",
    "primary report",
    "background",
    "FAQ",
    "announcement",
];
const GENERAL_EN_PRIMARY_SCOPES: &[&str] = &["", "en.wikipedia.org", "reuters.com", "apnews.com", "bbc.com"];
const GENERAL_EN_SPECIALIST_ANGLES: &[&str] = &[
    "analysis",
    "review",
    "comparison",
    "pros and cons",
    "real-world experience",
    "discussion",
    "counterarguments",
    "alternatives",
    "in-depth report",
    "critique",
    "limitations",
    "case study",
];
const GENERAL_EN_SPECIALIST_SCOPES: &[&str] =
    &["", "reddit.com", "news.ycombinator.com", "substack.com", "medium.com", "arstechnica.com", "theverge.com"];

const TECH_HOSTS: &[&str] = &[
    "github.com",
    "gitlab.com",
    "docs.rs",
    "crates.io",
    "npmjs.com",
    "pypi.org",
    "stackoverflow.com",
    "developer.mozilla.org",
    "learn.microsoft.com",
    "docs.python.org",
    "rust-lang.org",
    "react.dev",
    "nextjs.org",
    "vuejs.org",
    "vite.dev",
    "typescriptlang.org",
    "go.dev",
    "kubernetes.io",
    "ietf.org",
];

const CONSUMER_CAMELCASE_BRANDS: &[&str] = &[
    "iphone",
    "ipad",
    "ipod",
    "imac",
    "macbook",
    "macos",
    "ios",
    "ipados",
    "watchos",
    "airpods",
    "youtube",
    "ebay",
    "paypal",
    "whatsapp",
    "tiktok",
    "linkedin",
    "playstation",
    "xbox",
    "chatgpt",
    "openai",
    "deepseek",
    "ifood",
    "nubank",
    "netflix",
    "spotify",
    "wordpress",
    "powerpoint",
    "onenote",
    "thinkpad",
    "chromebook",
    "mercadolivre",
    "aliexpress",
    "instagram",
    "facebook",
    "mastercard",
];

#[derive(Clone, Copy)]
pub(super) enum Engine {
    Auto,
    DuckDuckGo,
    Bing,
    Api(Provider),
}

impl Engine {
    pub(super) fn parse(value: Option<&str>) -> Self {
        match value.unwrap_or("auto").to_ascii_lowercase().as_str() {
            "duckduckgo" | "ddg" => Self::DuckDuckGo,
            "bing" => Self::Bing,
            "exa" => Self::Api(Provider::Exa),
            "perplexity" => Self::Api(Provider::Perplexity),
            "brave" => Self::Api(Provider::Brave),
            "tavily" => Self::Api(Provider::Tavily),
            "searxng" => Self::Api(Provider::Searxng),
            _ => Self::Auto,
        }
    }
}

pub(super) struct Plan<'a> {
    pub(super) query: &'a str,
    pub(super) related: &'a [String],
    pub(super) domains: &'a [String],
    pub(super) exclude_domains: &'a [String],
    pub(super) freshness: Option<Freshness>,
    pub(super) locale: Option<&'a str>,
    pub(super) version: Option<&'a str>,
    pub(super) has_package: bool,
    pub(super) count: usize,
    pub(super) limit: usize,
    pub(super) engine: Engine,
}

#[derive(Clone, Debug)]
struct Query {
    text: String,
    domains: Vec<String>,
    specialist: bool,
    clean_primary: bool,
    prefer_public: bool,
}

pub(super) fn is_portuguese(text: &str) -> bool {
    if text.chars().any(|ch| matches!(ch, 'ã' | 'Ã' | 'õ' | 'Õ' | 'ç' | 'Ç')) {
        return true;
    }
    let folded = project::fold_text(text);
    let pt_hits = folded
        .split(|ch: char| !ch.is_alphanumeric())
        .filter(|word| {
            matches!(
                *word,
                "como"
                    | "qual"
                    | "quais"
                    | "melhor"
                    | "melhores"
                    | "hoje"
                    | "para"
                    | "com"
                    | "nao"
                    | "sao"
                    | "esta"
                    | "estao"
                    | "porque"
                    | "diferenca"
                    | "funciona"
                    | "preco"
                    | "cotacao"
                    | "noticias"
                    | "ultimas"
                    | "brasil"
                    | "sobre"
                    | "onde"
                    | "quando"
                    | "fazer"
                    | "usar"
                    | "tambem"
                    | "voce"
                    | "guia"
                    | "estudo"
                    | "estudos"
                    | "pesquisa"
                    | "artigo"
                    | "artigos"
                    | "cientifico"
                    | "cientificos"
                    | "genetica"
            )
        })
        .count();
    pt_hits >= 2
}

pub(super) fn is_technical(query: &str, domains: &[String], has_package: bool, version: Option<&str>) -> bool {
    if has_package || version.is_some() {
        return true;
    }
    if domains
        .iter()
        .any(|domain| domain.starts_with("docs.") || TECH_HOSTS.iter().any(|host| host_matches(domain, host)))
    {
        return true;
    }
    if query.contains("::") || query.contains("->") || query.contains("()") || query.contains("--") {
        return true;
    }
    let has_code_ident = query.split_whitespace().any(|token| {
        let trimmed = token.trim_matches(|ch: char| !ch.is_alphanumeric() && ch != '_');
        let lower = trimmed.to_ascii_lowercase();
        if CONSUMER_CAMELCASE_BRANDS.contains(&lower.as_str()) {
            return false;
        }
        trimmed.contains('_')
            || (trimmed.chars().next().is_some_and(char::is_lowercase)
                && trimmed.chars().skip(1).any(char::is_uppercase))
    });
    if has_code_ident {
        return true;
    }
    let folded = project::fold_text(query);
    folded.split(|ch: char| !ch.is_alphanumeric()).any(|word| {
        matches!(
            word,
            "api"
                | "sdk"
                | "cli"
                | "docs"
                | "documentation"
                | "documentacao"
                | "reference"
                | "error"
                | "erro"
                | "exception"
                | "panic"
                | "traceback"
                | "stacktrace"
                | "issue"
                | "bug"
                | "changelog"
                | "release"
                | "crate"
                | "cargo"
                | "npm"
                | "pnpm"
                | "pip"
                | "docker"
                | "kubernetes"
                | "k8s"
                | "sql"
                | "sqlite"
                | "postgres"
                | "postgresql"
                | "redis"
                | "http"
                | "https"
                | "json"
                | "yaml"
                | "toml"
                | "regex"
                | "async"
                | "tokio"
                | "rust"
                | "python"
                | "typescript"
                | "javascript"
                | "nodejs"
                | "react"
                | "nextjs"
                | "vue"
                | "svelte"
                | "linux"
                | "systemd"
                | "git"
                | "github"
                | "bash"
                | "curl"
                | "cdp"
                | "mcp"
                | "wasm"
                | "llvm"
                | "gcc"
                | "cmake"
                | "webpack"
                | "vite"
                | "tailwind"
                | "graphql"
                | "grpc"
                | "oauth"
                | "jwt"
                | "tls"
                | "ssl"
                | "ssh"
                | "dns"
                | "tcp"
                | "udp"
                | "compiler"
                | "compilador"
                | "biblioteca"
                | "framework"
                | "codigo"
                | "endpoint"
                | "webhook"
                | "websocket"
                | "css"
                | "html"
        )
    })
}

impl Plan<'_> {
    fn queries(&self, specialist: bool) -> Vec<Query> {
        if self.count <= 1 {
            return if specialist {
                Vec::new()
            } else {
                vec![Query {
                    text: self.query.to_owned(),
                    domains: self.domains.to_vec(),
                    specialist: false,
                    clean_primary: true,
                    prefer_public: false,
                }]
            };
        }
        let primary_count = (self.count / 3).max(1);
        let count = if specialist { self.count - primary_count } else { primary_count };
        let domains = if specialist { Vec::new() } else { self.domains.to_vec() };
        let intent = rank::classify_intent(self.query, self.domains, self.has_package, self.version, self.freshness);
        let technical = matches!(intent, QueryIntent::DocsApi | QueryIntent::ErrorDebug)
            || is_technical(self.query, self.domains, self.has_package, self.version);
        let portuguese = is_portuguese(self.query);

        let (angles, scopes) = match (intent, technical, portuguese, specialist) {
            (QueryIntent::AcademicScience, _, true, false) => (PT_ACADEMIC_PRIMARY_ANGLES, PT_ACADEMIC_PRIMARY_SCOPES),
            (QueryIntent::AcademicScience, _, true, true) => {
                (PT_ACADEMIC_SPECIALIST_ANGLES, PT_ACADEMIC_SPECIALIST_SCOPES)
            }
            (QueryIntent::AcademicScience, _, false, false) => (EN_ACADEMIC_PRIMARY_ANGLES, EN_ACADEMIC_PRIMARY_SCOPES),
            (QueryIntent::AcademicScience, _, false, true) => {
                (EN_ACADEMIC_SPECIALIST_ANGLES, EN_ACADEMIC_SPECIALIST_SCOPES)
            }
            (_, true, _, false) => (TECH_PRIMARY_ANGLES, TECH_PRIMARY_SCOPES),
            (_, true, _, true) => (TECH_SPECIALIST_ANGLES, TECH_SPECIALIST_SCOPES),
            (_, false, true, false) => (PT_PRIMARY_ANGLES, PT_PRIMARY_SCOPES),
            (_, false, true, true) => (PT_SPECIALIST_ANGLES, PT_SPECIALIST_SCOPES),
            (_, false, false, false) => (GENERAL_EN_PRIMARY_ANGLES, GENERAL_EN_PRIMARY_SCOPES),
            (_, false, false, true) => (GENERAL_EN_SPECIALIST_ANGLES, GENERAL_EN_SPECIALIST_SCOPES),
        };

        let mut seen = HashSet::new();
        let mut queries = Vec::with_capacity(count);
        let mut add = |text: String, domains: &[String], clean_primary: bool| {
            if queries.len() < count && seen.insert((text.to_ascii_lowercase(), domains.to_vec())) {
                queries.push(Query {
                    text,
                    domains: domains.to_vec(),
                    specialist,
                    clean_primary,
                    prefer_public: false,
                });
            }
        };

        let related_clean: Vec<String> = self
            .related
            .iter()
            .take(24)
            .map(|query| bounded_line(query.trim(), 400))
            .filter(|query| !query.is_empty())
            .map(|query| match self.version.filter(|version| !project::has_term(&query, version)) {
                Some(version) => format!("{query} {version}"),
                None => query,
            })
            .collect();

        // Always run the clean literal query first in the primary pass.
        if !specialist {
            add(self.query.to_owned(), &domains, true);
            // If we have extra primary budget and the user wrote a long conversational question,
            // add the distilled keyword form before synthetic angle suffixes.
            if let Some(distilled) = rank::distill_query(self.query) {
                add(distilled, &domains, true);
            }
            for related in &related_clean {
                let text = if technical { format!("{related} {}", angles[0]) } else { related.clone() };
                add(text, &domains, false);
            }
        } else {
            // In the specialist pass, honor explicit related_queries immediately instead of
            // discarding them when count == 2.
            for related in &related_clean {
                let text = if technical && related_clean.len() > 1 {
                    format!("{related} {}", angles[0])
                } else {
                    related.clone()
                };
                add(text, &domains, false);
            }
            // Add a distilled keyword variant for long conversational queries when no related_queries were given.
            if related_clean.is_empty()
                && self.count > 2
                && let Some(distilled) = rank::distill_query(self.query)
            {
                add(distilled, &domains, false);
            }
            add(format!("{} {}", self.query, angles[0]), &domains, false);
        }

        for angle in angles {
            for scope in scopes {
                let scoped;
                let domains = if scope.is_empty() {
                    &domains[..]
                } else {
                    scoped = [scope.to_string()];
                    &scoped[..]
                };
                add(format!("{} {angle}", self.query), domains, false);
            }
        }
        queries
    }
}

#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Coverage {
    pub(super) planned: usize,
    pub(super) attempted: usize,
    pub(super) completed: usize,
    pub(super) with_results: usize,
    pub(super) primary_completed: usize,
    pub(super) specialist_completed: usize,
}

#[derive(Clone)]
pub(super) struct RankedList {
    pub(super) hits: Vec<SearchHit>,
    pub(super) specialist: bool,
    pub(super) clean_primary: bool,
    pub(super) engine: &'static str,
}

#[derive(Default)]
pub(super) struct Results {
    pub(super) hits: Vec<SearchHit>,
    pub(super) specialist_hits: Vec<SearchHit>,
    pub(super) ranked_lists: Vec<RankedList>,
    pub(super) engines: BTreeSet<&'static str>,
    pub(super) coverage: Coverage,
    pub(super) fallback: Option<String>,
}

impl Results {
    pub(super) fn extend(&mut self, next: Self) {
        self.hits.extend(next.hits);
        self.specialist_hits.extend(next.specialist_hits);
        self.ranked_lists.extend(next.ranked_lists);
        self.engines.extend(next.engines);
        self.fallback = self.fallback.take().or(next.fallback);
        self.coverage.planned += next.coverage.planned;
        self.coverage.attempted += next.coverage.attempted;
        self.coverage.completed += next.coverage.completed;
        self.coverage.with_results += next.coverage.with_results;
        self.coverage.primary_completed += next.coverage.primary_completed;
        self.coverage.specialist_completed += next.coverage.specialist_completed;
    }
}

type SearchOutput = (&'static str, Vec<(&'static str, Vec<SearchHit>)>, Option<String>);

pub(super) async fn search(
    tool: &WebSearchTool,
    plan: Plan<'_>,
    deadline: Instant,
    cancel: &CancellationToken,
    on_update: &ToolUpdateCallback,
    skip_baseline: bool,
) -> anyhow::Result<Results> {
    let apis: Vec<_> = match plan.engine {
        Engine::Api(provider) => {
            vec![
                SearchApi::from_env(provider)
                    .with_context(|| format!("Set {} to use {}", provider.key_name(), provider.name()))?,
            ]
        }
        Engine::Auto => Provider::AUTO_ORDER.into_iter().filter_map(SearchApi::from_env).collect(),
        _ => Vec::new(),
    };
    let query_limit = if plan.count > 20 {
        plan.limit.clamp(5, 10)
    } else if plan.count > 2 {
        plan.limit.clamp(8, 20)
    } else {
        plan.limit.max(12)
    };
    let allow_fanout = matches!(plan.engine, Engine::Auto) && plan.count <= 4;
    run(&plan, query_limit, deadline, cancel, on_update, skip_baseline, |query, deadline| {
        let apis = &apis;
        let engine = plan.engine;
        let exclude = plan.exclude_domains;
        let freshness = plan.freshness;
        let locale = plan.locale;
        async move {
            search_one(
                tool,
                engine,
                apis,
                &query,
                exclude,
                freshness,
                locale,
                query_limit,
                allow_fanout,
                deadline,
                cancel,
            )
            .await
        }
    })
    .await
}

async fn run<F, Fut>(
    plan: &Plan<'_>,
    query_limit: usize,
    deadline: Instant,
    cancel: &CancellationToken,
    on_update: &ToolUpdateCallback,
    skip_baseline: bool,
    dispatch: F,
) -> anyhow::Result<Results>
where
    F: Fn(Query, Instant) -> Fut,
    Fut: Future<Output = anyhow::Result<SearchOutput>>,
{
    let phases = [false, true].map(|niche| {
        let mut queries = plan.queries(niche);
        if skip_baseline && !queries.is_empty() {
            queries.remove(0);
        }
        queries
    });
    let mut results = Results::default();
    results.coverage.planned = phases.iter().map(Vec::len).sum();
    let now = Instant::now();
    let has_specialist = !phases[1].is_empty();
    let primary_deadline = if has_specialist {
        now + deadline.saturating_duration_since(now) / if plan.count > 2 { 3 } else { 2 }
    } else {
        deadline
    };
    for (queries, phase_deadline, phase, niche) in [
        (&phases[0], primary_deadline, "Official and established sources", false),
        (&phases[1], deadline, "Specialist and community sources", true),
    ] {
        if queries.is_empty() {
            continue;
        }
        let weak_primary = niche
            && plan.count == 2
            && matches!(plan.engine, Engine::Auto)
            && !results.hits.iter().any(|hit| supports_plan(hit, plan));
        on_update(AgentToolResult::text(format!(
            "{phase} · {}/{} searches completed",
            results.coverage.completed, results.coverage.planned
        )));
        let mut failed_batches = 0;
        for batch in queries.chunks(PARALLEL_SEARCHES) {
            check_aborted(cancel)?;
            if Instant::now() >= phase_deadline {
                break;
            }
            let completed_before_batch = results.coverage.completed;
            results.coverage.attempted += batch.len();
            let mut pending = stream::iter(batch.iter().cloned().map(|mut query| {
                query.prefer_public = weak_primary;
                let clean_primary = query.clean_primary;
                let fut = dispatch(query, phase_deadline);
                async move { (clean_primary, fut.await) }
            }))
            .buffered(PARALLEL_SEARCHES);
            let mut ranked = Vec::with_capacity(batch.len());
            while let Some((clean_primary, outcome)) = pending.next().await {
                check_aborted(cancel)?;
                match outcome {
                    Ok((engine, source_lists, fallback)) => {
                        results.engines.insert(engine);
                        results.coverage.completed += 1;
                        if niche {
                            results.coverage.specialist_completed += 1;
                        } else {
                            results.coverage.primary_completed += 1;
                        }
                        if results.fallback.is_none() {
                            results.fallback = fallback;
                        }
                        let mut combined_hits = Vec::new();
                        for (source_tag, raw_hits) in source_lists {
                            let hits = filter_excluded(raw_hits, plan.exclude_domains);
                            if !hits.is_empty() {
                                combined_hits.extend(hits.iter().cloned());
                                results.ranked_lists.push(RankedList {
                                    hits,
                                    specialist: niche,
                                    clean_primary,
                                    engine: source_tag,
                                });
                            }
                        }
                        let combined_hits = dedupe(combined_hits, query_limit);
                        results.coverage.with_results += usize::from(!combined_hits.is_empty());
                        ranked.push(combined_hits.into_iter());
                    }
                    Err(error) => {
                        results.fallback.get_or_insert_with(|| bounded_line(&format!("{error:#}"), 160));
                    }
                }
            }
            // Interleave per-query ranks so a single subquestion cannot fill the result list.
            let hits = if niche { &mut results.specialist_hits } else { &mut results.hits };
            for _ in 0..query_limit {
                hits.extend(ranked.iter_mut().filter_map(Iterator::next));
            }
            if results.coverage.completed == completed_before_batch {
                failed_batches += 1;
                if failed_batches == 2 {
                    break;
                }
            } else {
                failed_batches = 0;
            }
            if plan.count > 2 {
                on_update(AgentToolResult::text(format!(
                    "{phase} · {}/{} searches completed",
                    results.coverage.completed, results.coverage.planned
                )));
            }
        }
    }
    if results.coverage.completed == 0 && !skip_baseline {
        bail!("{}", results.fallback.as_deref().unwrap_or("Search deadline reached"));
    }
    Ok(results)
}

fn filter_excluded(hits: Vec<SearchHit>, exclude_domains: &[String]) -> Vec<SearchHit> {
    if exclude_domains.is_empty() {
        return hits;
    }
    hits.into_iter()
        .filter(|hit| {
            http_url(&hit.url).is_none_or(|url| {
                let host = url.host_str().unwrap_or_default();
                !exclude_domains.iter().any(|domain| host_matches(host, domain))
            })
        })
        .collect()
}

fn supports_plan(hit: &SearchHit, plan: &Plan<'_>) -> bool {
    http_url(&hit.url).is_some_and(|url| {
        let known_host = plan.domains.is_empty()
            || url.host_str().is_some_and(|host| plan.domains.iter().any(|domain| host_matches(host, domain)));
        let version_match = plan.version.is_none_or(|version| project::url_mentions_version(&url, version));
        known_host && version_match && !hit.snippet.is_empty()
    })
}

pub(super) fn format_scoped_query(text: &str, domains: &[String], exclude_domains: &[String]) -> String {
    let mut out = text.to_owned();
    if !domains.is_empty() {
        let scope = domains.iter().map(|domain| format!("site:{domain}")).collect::<Vec<_>>().join(" OR ");
        out.push_str(&format!(" ({scope})"));
    }
    for domain in exclude_domains.iter().take(4) {
        out.push_str(&format!(" -site:{domain}"));
    }
    out
}

#[allow(clippy::too_many_arguments)]
async fn search_one(
    tool: &WebSearchTool,
    engine: Engine,
    apis: &[SearchApi],
    query: &Query,
    exclude_domains: &[String],
    freshness: Option<Freshness>,
    locale: Option<&str>,
    limit: usize,
    allow_fanout: bool,
    deadline: Instant,
    cancel: &CancellationToken,
) -> anyhow::Result<SearchOutput> {
    let mut failure = None;
    if matches!(engine, Engine::Auto) {
        let scoped = format_scoped_query(&query.text, &query.domains, exclude_domains);
        let fanout = allow_fanout && query.clean_primary && !query.prefer_public;
        match super::obscura::search_multi(
            &scoped,
            freshness,
            locale,
            limit,
            fanout,
            deadline.min(Instant::now() + REQUEST_TIMEOUT),
            cancel,
        )
        .await
        {
            Ok(Some(lists)) => {
                let cleaned: Vec<(&'static str, Vec<SearchHit>)> = lists
                    .into_iter()
                    .map(|(tag, hits)| (tag, filter_excluded(dedupe(hits, limit), exclude_domains)))
                    .filter(|(_, hits)| !hits.is_empty())
                    .collect();
                if !cleaned.is_empty() {
                    return Ok(("obscura", cleaned, None));
                }
                failure = Some("Obscura returned no results; fell back to regular search".into());
            }
            Ok(None) => {}
            Err(error) => {
                if cancel.is_cancelled() {
                    return Err(error);
                }
                failure = Some(bounded_line(&format!("{error:#}"), 160));
            }
        }
    }

    // Try all available APIs (primary order or specialist reverse order) instead of stopping after one failure.
    if !query.prefer_public {
        let ordered_apis: Vec<&SearchApi> = if query.specialist {
            apis.iter().rev().filter(|api| api.available()).collect()
        } else {
            apis.iter().filter(|api| api.available()).collect()
        };
        for api in ordered_apis {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let available_time = deadline.saturating_duration_since(now);
            let api_budget = if matches!(engine, Engine::Auto) { available_time / 2 } else { available_time };
            let request_deadline = now + api_budget.min(REQUEST_TIMEOUT);
            let response = timeout_at(
                request_deadline,
                api.search(&tool.api_client, &query.text, &query.domains, exclude_domains, freshness, limit, cancel),
            )
            .await
            .with_context(|| format!("{} timed out", api.provider.name()))
            .and_then(|response| response);
            match response {
                Ok(hits) => {
                    let hits = filter_excluded(dedupe(hits, limit), exclude_domains);
                    if !hits.is_empty() || matches!(engine, Engine::Api(_)) {
                        let name = api.provider.name();
                        return Ok((name, vec![(name, hits)], failure));
                    }
                    failure.get_or_insert_with(|| format!("{} returned no results", api.provider.name()));
                }
                Err(error) if matches!(engine, Engine::Api(_)) => return Err(error),
                Err(error) => {
                    failure.get_or_insert_with(|| bounded_line(&format!("{error:#}"), 160));
                }
            }
        }
    }
    if query.prefer_public {
        failure.get_or_insert_with(|| "Established results lacked direct evidence".into());
    }
    check_aborted(cancel)?;
    if matches!(engine, Engine::Api(_)) {
        bail!("Search API unavailable for this run");
    }

    let text = format_scoped_query(&query.text, &query.domains, exclude_domains);
    // On the primary clean query in Auto mode, query DuckDuckGo and Bing in parallel for broader
    // recall and cross-engine consensus (Bing is relevance-validated against soft-poisoning).
    if matches!(engine, Engine::Auto) && allow_fanout && query.clean_primary && !query.prefer_public {
        let parallel_deadline = deadline.min(Instant::now() + REQUEST_TIMEOUT);
        let (ddg_res, bing_res) = tokio::join!(
            public_search(tool, &text, false, freshness, locale, limit, parallel_deadline, cancel),
            public_search(tool, &text, true, freshness, locale, limit, parallel_deadline, cancel),
        );
        let mut lists = Vec::new();
        let mut engines_hit = Vec::new();
        let mut err_reason: Option<String> = None;
        for outcome in [ddg_res, bing_res] {
            match outcome {
                Ok((eng, hits)) => {
                    let hits = filter_excluded(hits, exclude_domains);
                    if !hits.is_empty() {
                        engines_hit.push(eng);
                        lists.push((eng, hits));
                    }
                }
                Err(err) => {
                    err_reason.get_or_insert_with(|| bounded_line(&format!("{err:#}"), 160));
                }
            }
        }
        if !lists.is_empty() {
            let label = match engines_hit.as_slice() {
                [one] => *one,
                _ => "multiple",
            };
            return Ok((label, lists, failure));
        }
        if let Some(reason) = err_reason {
            bail!("{reason}");
        }
        return Ok(("duckduckgo", Vec::new(), failure));
    }

    let use_bing = matches!(engine, Engine::Bing) || (matches!(engine, Engine::Auto) && query.specialist);
    let first_deadline =
        if matches!(engine, Engine::Auto) { deadline.min(Instant::now() + REQUEST_TIMEOUT / 2) } else { deadline };
    let first = public_search(tool, &text, use_bing, freshness, locale, limit, first_deadline, cancel).await;
    match first {
        Ok((eng, hits)) if !hits.is_empty() => Ok((eng, vec![(eng, filter_excluded(hits, exclude_domains))], failure)),
        result if !matches!(engine, Engine::Auto) => {
            result.map(|(eng, hits)| (eng, vec![(eng, filter_excluded(hits, exclude_domains))], failure))
        }
        result => {
            let first_error = result.err().map(|error| format!("{error:#}"));
            let empty = first_error.is_none();
            let reason = failure.or(first_error).unwrap_or_else(|| "First source returned no results".into());
            check_aborted(cancel)?;
            match public_search(tool, &text, !use_bing, freshness, locale, limit, deadline, cancel).await {
                Ok((eng, hits)) => {
                    Ok((eng, vec![(eng, filter_excluded(hits, exclude_domains))], Some(bounded_line(&reason, 160))))
                }
                Err(_) if empty => Ok((if use_bing { "bing" } else { "duckduckgo" }, Vec::new(), Some(reason))),
                Err(error) => Err(error).context(reason),
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn public_search(
    tool: &WebSearchTool,
    text: &str,
    bing: bool,
    freshness: Option<Freshness>,
    locale: Option<&str>,
    limit: usize,
    deadline: Instant,
    cancel: &CancellationToken,
) -> anyhow::Result<(&'static str, Vec<SearchHit>)> {
    let engine = if bing { "bing" } else { "duckduckgo" };
    if let Some(cached) = super::search_cache_get(engine, text, freshness, locale).await {
        return Ok((engine, dedupe(cached, limit)));
    }
    let deadline = deadline.min(Instant::now() + REQUEST_TIMEOUT);
    let hits = if bing {
        timeout_at(deadline, tool.bing(text, freshness, locale, cancel)).await.context("Bing timed out")??
    } else {
        tool.duckduckgo(text, freshness, locale, limit, cancel, deadline).await?
    };
    let full = dedupe(hits, MAX_RESULTS as usize);
    if bing && !full.is_empty() && !rank::serp_is_relevant(&full, text) {
        bail!("Bing returned off-topic results");
    }
    if !full.is_empty() {
        super::search_cache_put(engine, text, freshness, locale, full.clone()).await;
    }
    Ok((engine, full.into_iter().take(limit).collect()))
}

pub(super) fn host_matches(host: &str, domain: &str) -> bool {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    let domain = domain.trim_end_matches('.').to_ascii_lowercase();
    host == domain || host.strip_suffix(&domain).is_some_and(|prefix| prefix.ends_with('.'))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use serde_json::{Value, json};
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    use super::*;

    #[test]
    fn clean_literal_query_runs_first_and_portuguese_non_tech_avoids_english_suffixes() {
        let plan = Plan {
            query: "cotação do dólar hoje no brasil",
            related: &[],
            domains: &[],
            exclude_domains: &[],
            freshness: Some(Freshness::Day),
            locale: Some("pt-BR"),
            version: None,
            has_package: false,
            count: 2,
            limit: 10,
            engine: Engine::Auto,
        };
        let primary = plan.queries(false);
        let specialist = plan.queries(true);
        assert_eq!(primary.len(), 1);
        assert_eq!(primary[0].text, "cotação do dólar hoje no brasil");
        assert_eq!(specialist.len(), 1);
        assert!(!specialist[0].text.contains("independent technical analysis"), "{}", specialist[0].text);
        assert!(specialist[0].text.contains("análise"), "{}", specialist[0].text);
    }

    #[test]
    fn related_queries_are_used_immediately_in_standard_two_search_plan() {
        let related = vec!["sequenciamento DNA genetica estudos recentes".into()];
        let plan = Plan {
            query: "estudos DNA genetica",
            related: &related,
            domains: &[],
            exclude_domains: &[],
            freshness: None,
            locale: Some("pt-BR"),
            version: None,
            has_package: false,
            count: 2,
            limit: 10,
            engine: Engine::Auto,
        };
        let primary = plan.queries(false);
        let specialist = plan.queries(true);
        assert_eq!(primary[0].text, "estudos DNA genetica");
        assert_eq!(specialist[0].text, "sequenciamento DNA genetica estudos recentes");
    }

    #[test]
    fn consumer_camelcase_brands_are_not_misclassified_as_technical() {
        assert!(!is_technical("melhor iPhone custo beneficio", &[], false, None));
        assert!(!is_technical("como usar YouTube no macOS", &[], false, None));
        assert!(is_technical("tokio::spawn async runtime", &[], false, None));
    }

    #[test]
    fn quick_plan_issues_single_clean_query() {
        let plan = Plan {
            query: "melhor ssd nvme 2tb",
            related: &[],
            domains: &[],
            exclude_domains: &[],
            freshness: None,
            locale: Some("pt-BR"),
            version: None,
            has_package: false,
            count: 1,
            limit: 5,
            engine: Engine::Auto,
        };
        assert_eq!(plan.queries(false).len(), 1);
        assert_eq!(plan.queries(false)[0].text, "melhor ssd nvme 2tb");
        assert!(plan.queries(true).is_empty());
    }

    #[tokio::test]
    async fn completes_120_distinct_loopback_searches_with_primary_pass_first() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/search", listener.local_addr().unwrap());
        let provider_task = tokio::spawn(async move {
            let mut searches = Vec::new();
            for index in 0..DEFAULT_DEEP_SEARCHES {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut reader = BufReader::new(&mut stream);
                let mut headers = Vec::new();
                loop {
                    let mut line = String::new();
                    assert!(reader.read_line(&mut line).await.unwrap() > 0);
                    if line == "\r\n" {
                        break;
                    }
                    headers.push(line);
                }
                assert_eq!(headers[0].trim(), "POST /search HTTP/1.1");
                let length = headers.iter().find_map(|header| header.strip_prefix("content-length: ")).unwrap();
                let mut body = vec![0; length.trim().parse().unwrap()];
                reader.read_exact(&mut body).await.unwrap();
                let request: Value = serde_json::from_slice(&body).unwrap();
                let provider = if index < 40 { Provider::Exa } else { Provider::Perplexity };
                let response = json!({ "results": [{
                    "title": "Fixture API compatibility",
                    "url": format!("https://documentation.example.org/v1.2.3/{index}"),
                    "highlights": (provider == Provider::Exa).then_some(["Example from opened source"]),
                    "snippet": (provider == Provider::Perplexity).then_some("Example from community source")
                }]});
                searches.push(request);
                let body = response.to_string();
                stream.write_all(format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                ).as_bytes()).await.unwrap();
            }
            searches
        });
        let client = reqwest::Client::builder().no_proxy().timeout(Duration::from_secs(2)).build().unwrap();
        let cancel = CancellationToken::new();
        let exa = SearchApi::fixture(Provider::Exa);
        let perplexity = SearchApi::fixture(Provider::Perplexity);
        let plan = Plan {
            query: "Dusk API 1.2.3",
            related: &["Does caching change error handling?".into()],
            domains: &["documentation.example.org".into()],
            exclude_domains: &[],
            freshness: None,
            locale: None,
            version: Some("1.2.3"),
            has_package: false,
            count: DEFAULT_DEEP_SEARCHES,
            limit: 5,
            engine: Engine::Auto,
        };
        let update: ToolUpdateCallback = Arc::new(|_| {});
        let results = run(&plan, 5, Instant::now() + Duration::from_secs(15), &cancel, &update, false, |query, _| {
            let api = if query.specialist { &perplexity } else { &exa };
            let client = &client;
            let endpoint = &endpoint;
            let cancel = &cancel;
            async move {
                let hits = api.search_at(client, endpoint, &query.text, &query.domains, &[], None, 5, cancel).await?;
                let name = api.provider.name();
                Ok((name, vec![(name, hits)], None))
            }
        })
        .await
        .unwrap();
        let requests = tokio::time::timeout(Duration::from_secs(2), provider_task).await.unwrap().unwrap();
        let mut unique = HashSet::new();
        for (index, request) in requests.iter().enumerate() {
            let (domain_field, limit_field) = if index < 40 {
                assert_eq!(request["type"], "auto");
                ("includeDomains", "numResults")
            } else {
                assert_eq!(request["search_type"], "web");
                ("search_domain_filter", "max_results")
            };
            assert_eq!(request[limit_field], 5);
            assert!(request["query"].as_str().unwrap().contains("1.2.3"));
            assert!(unique.insert((request["query"].as_str().unwrap(), request[domain_field].to_string())));
        }
        assert_eq!(results.coverage.planned, 120);
        assert_eq!(results.coverage.attempted, 120);
        assert_eq!(results.coverage.completed, 120);
        assert_eq!(results.coverage.with_results, 120);
        assert_eq!(results.coverage.primary_completed, 40);
        assert_eq!(results.coverage.specialist_completed, 80);
        assert!(results.hits.iter().all(|hit| hit.snippet == "Example from opened source"));
        assert!(results.specialist_hits.iter().all(|hit| hit.snippet == "Example from community source"));
    }

    #[tokio::test]
    async fn a_wrong_version_switches_the_specialist_pass_to_another_index() {
        let plan = Plan {
            query: "Dusk API 1.2.3",
            related: &[],
            domains: &["docs.example.org".into()],
            exclude_domains: &[],
            freshness: None,
            locale: None,
            version: Some("1.2.3"),
            has_package: false,
            count: 2,
            limit: 5,
            engine: Engine::Auto,
        };
        let cancel = CancellationToken::new();
        let update: ToolUpdateCallback = Arc::new(|_| {});
        let results =
            run(&plan, 5, Instant::now() + Duration::from_secs(10), &cancel, &update, false, |query, _| async move {
                assert_eq!(query.specialist, query.prefer_public);
                let hit = SearchHit {
                    url: "https://docs.example.org/ref/v2.0.0".into(),
                    title: "Unrelated version".into(),
                    snippet: "Documentation for another release".into(),
                    published_at: None,
                };
                Ok(("fixture", vec![("fixture", vec![hit])], None))
            })
            .await
            .unwrap();
        assert_eq!(results.coverage.completed, 2);
    }
}
