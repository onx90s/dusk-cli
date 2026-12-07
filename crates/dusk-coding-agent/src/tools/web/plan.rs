//! Research query planning, language/domain classification, and angle expansion.

use std::collections::HashSet;
use std::time::Duration;

use super::providers::Provider;
use super::rank::{self, QueryIntent};
use super::research::host_matches;
use super::{Freshness, bounded_line, project};

pub(super) const DEFAULT_DEEP_SEARCHES: usize = 120;
pub(super) const MAX_SEARCHES: usize = 240;
pub(super) const ADAPTIVE_SEARCHES: usize = 12;
pub(super) const PARALLEL_SEARCHES: usize = 4;
pub(super) const REQUEST_TIMEOUT: Duration = Duration::from_secs(8);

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
pub(super) struct Query {
    pub(super) text: String,
    pub(super) domains: Vec<String>,
    pub(super) specialist: bool,
    pub(super) clean_primary: bool,
    pub(super) prefer_public: bool,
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
    pub(super) fn queries(&self, specialist: bool) -> Vec<Query> {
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
