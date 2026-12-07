//! Query understanding, SERP anti-poisoning validation, lexical/recency scoring,
//! and domain-diverse result selection.

use std::collections::{HashMap, HashSet};

use reqwest::Url;

use super::{Freshness, SearchHit, evidence, http_url, project, research};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum QueryIntent {
    DocsApi,
    ErrorDebug,
    NewsCurrent,
    Comparison,
    AcademicScience,
    HowTo,
    General,
}

#[derive(Clone, Debug)]
pub(super) struct QueryTerm {
    pub(super) text: String,
    pub(super) stem: String,
    pub(super) weight: f64,
    pub(super) distinctive: bool,
}

#[derive(Clone, Debug)]
pub(super) struct QueryProfile {
    pub(super) terms: Vec<QueryTerm>,
    pub(super) phrases: Vec<String>,
    pub(super) folded_clean: String,
}

impl QueryProfile {
    pub(super) fn new(raw_query: &str) -> Self {
        let stripped = strip_search_operators(raw_query);
        let phrases = extract_quoted_phrases(&stripped);
        let folded_clean = project::fold_text(&stripped);

        let mut seen = HashSet::new();
        let mut terms = Vec::new();
        for raw_token in stripped.split(|ch: char| !ch.is_alphanumeric() && ch != '_' && ch != '+' && ch != '#') {
            if raw_token.is_empty() {
                continue;
            }
            let folded = project::fold_text(raw_token);
            let clean = folded.trim_matches(|ch: char| !ch.is_alphanumeric() && ch != '_');
            if clean.is_empty() || is_stopword(clean) {
                continue;
            }
            let char_len = clean.chars().count();
            let keep_short = is_important_short_token(clean)
                || raw_token.chars().any(|ch| ch.is_ascii_digit())
                || (char_len == 2 && raw_token.chars().all(char::is_uppercase));
            if char_len < 3 && !keep_short {
                continue;
            }
            if !seen.insert(clean.to_owned()) {
                continue;
            }
            let is_generic = is_generic_query_word(clean);
            let is_acronym = (2..=6).contains(&char_len) && raw_token.chars().all(|ch| ch.is_ascii_uppercase());
            let has_digit = raw_token.chars().any(|ch| ch.is_ascii_digit());
            let has_code_shape = raw_token.contains('_')
                || (raw_token.chars().next().is_some_and(char::is_lowercase)
                    && raw_token.chars().skip(1).any(char::is_uppercase));

            let weight = if is_generic {
                0.55
            } else if is_acronym || has_digit || has_code_shape {
                1.85
            } else if char_len >= 7 {
                1.5
            } else {
                1.2
            };
            let distinctive = !is_generic;
            let stem = stem_token(clean).to_owned();
            terms.push(QueryTerm { text: clean.to_owned(), stem, weight, distinctive });
            if terms.len() >= 20 {
                break;
            }
        }

        // If every token was generic (e.g., "melhor guia completo"), promote them so scoring still works.
        if !terms.is_empty() && !terms.iter().any(|term| term.distinctive) {
            for term in &mut terms {
                term.distinctive = true;
                term.weight = 1.0;
            }
        }

        Self { terms, phrases, folded_clean }
    }

    pub(super) fn distinctive_count(&self) -> usize {
        self.terms.iter().filter(|term| term.distinctive).count()
    }

    pub(super) fn total_weight(&self) -> f64 {
        self.terms.iter().map(|term| term.weight).sum::<f64>().max(1.0)
    }
}

pub(super) fn strip_search_operators(query: &str) -> String {
    let mut out = Vec::new();
    for token in query.split_whitespace() {
        let trimmed = token.trim_matches(|ch: char| ch == '(' || ch == ')');
        let lower = trimmed.to_ascii_lowercase();
        if lower.starts_with("site:")
            || lower.starts_with("-site:")
            || lower.starts_with("inurl:")
            || lower.starts_with("filetype:")
            || lower == "or"
            || lower == "and"
        {
            continue;
        }
        out.push(token);
    }
    out.join(" ")
}

fn extract_quoted_phrases(query: &str) -> Vec<String> {
    let mut phrases = Vec::new();
    let mut rest = query;
    while let Some(start) = rest.find('"') {
        let after = &rest[start + 1..];
        let Some(end) = after.find('"') else { break };
        let phrase = project::fold_text(after[..end].trim());
        if phrase.len() >= 3 && !phrases.contains(&phrase) {
            phrases.push(phrase);
        }
        rest = &after[end + 1..];
    }
    phrases
}

pub(super) fn classify_intent(
    query: &str,
    domains: &[String],
    has_package: bool,
    version: Option<&str>,
    freshness: Option<Freshness>,
) -> QueryIntent {
    let folded = project::fold_text(query);
    let words: Vec<&str> =
        folded.split(|ch: char| !ch.is_alphanumeric() && ch != '_').filter(|w| !w.is_empty()).collect();

    if has_package || version.is_some() {
        if has_error_signal(&folded, &words) {
            return QueryIntent::ErrorDebug;
        }
        return QueryIntent::DocsApi;
    }

    if has_error_signal(&folded, &words) {
        return QueryIntent::ErrorDebug;
    }

    if matches!(freshness, Some(Freshness::Day | Freshness::Week))
        || words.iter().any(|w| {
            matches!(
                *w,
                "hoje"
                    | "ultimas"
                    | "noticia"
                    | "noticias"
                    | "cotacao"
                    | "agora"
                    | "breaking"
                    | "latest"
                    | "today"
                    | "news"
                    | "announced"
                    | "anunciou"
                    | "lancamento"
            )
        })
    {
        return QueryIntent::NewsCurrent;
    }

    if words.iter().any(|w| {
        matches!(
            *w,
            "dna"
                | "rna"
                | "genetica"
                | "genetico"
                | "geneticos"
                | "genoma"
                | "crispr"
                | "cientifico"
                | "cientificos"
                | "cientifica"
                | "cientificas"
                | "biologia"
                | "medicina"
                | "clinico"
                | "clinicos"
                | "pubmed"
                | "arxiv"
                | "scielo"
                | "doi"
                | "neurociencia"
                | "epidemiologia"
                | "farmacologia"
                | "oncologia"
                | "imunologia"
                | "molecular"
                | "celular"
                | "microbiologia"
                | "genetics"
                | "genomic"
                | "genomics"
                | "scientific"
                | "paper"
                | "papers"
                | "journal"
                | "clinical"
                | "meta"
                | "peer"
        )
    }) || (words
        .iter()
        .any(|w| matches!(*w, "estudo" | "estudos" | "pesquisa" | "pesquisas" | "artigo" | "artigos"))
        && words.iter().any(|w| {
            matches!(
                *w,
                "saude"
                    | "doenca"
                    | "doencas"
                    | "cancer"
                    | "vacina"
                    | "celula"
                    | "celulas"
                    | "gene"
                    | "genes"
                    | "proteina"
                    | "evolucao"
                    | "fisica"
                    | "quimica"
                    | "astronomia"
                    | "clima"
                    | "psicologia"
                    | "universidade"
            )
        }))
    {
        return QueryIntent::AcademicScience;
    }

    if words.iter().any(|w| {
        matches!(
            *w,
            "vs" | "versus"
                | "melhor"
                | "melhores"
                | "comparativo"
                | "comparacao"
                | "diferenca"
                | "alternativa"
                | "alternativas"
                | "best"
                | "compare"
                | "comparison"
                | "alternatives"
                | "review"
                | "reviews"
                | "benchmark"
                | "benchmarks"
        )
    }) {
        return QueryIntent::Comparison;
    }

    if research::is_technical(query, domains, has_package, version) {
        return QueryIntent::DocsApi;
    }

    if folded.starts_with("como ")
        || folded.starts_with("how to ")
        || words.iter().any(|w| matches!(*w, "tutorial" | "instalar" | "configurar" | "passo" | "install" | "setup"))
    {
        return QueryIntent::HowTo;
    }

    QueryIntent::General
}

fn has_error_signal(folded: &str, words: &[&str]) -> bool {
    folded.contains("failed to ")
        || folded.contains("cannot find ")
        || folded.contains("not found")
        || folded.contains("nao funciona")
        || folded.contains("erro ao ")
        || words.iter().any(|w| {
            matches!(
                *w,
                "error"
                    | "erro"
                    | "exception"
                    | "panic"
                    | "traceback"
                    | "stacktrace"
                    | "segfault"
                    | "crash"
                    | "crashed"
                    | "bug"
                    | "econnrefused"
                    | "econnreset"
                    | "enotfound"
                    | "eacces"
                    | "enoent"
                    | "etimedout"
                    | "403"
                    | "404"
                    | "429"
                    | "500"
                    | "502"
                    | "503"
            )
        })
}

/// Condense long conversational questions into a focused keyword query while preserving
/// quoted phrases, acronyms, identifiers, and numbers.
pub(super) fn distill_query(query: &str) -> Option<String> {
    let stripped = strip_search_operators(query);
    let raw_words: Vec<&str> = stripped.split_whitespace().collect();
    if raw_words.len() < 5 {
        return None;
    }
    let mut kept = Vec::new();
    let mut seen = HashSet::new();
    let mut in_quotes = false;
    for token in raw_words {
        let quote_count = token.bytes().filter(|&b| b == b'"').count();
        let trimmed = token.trim_matches(|ch: char| matches!(ch, '?' | '!' | ',' | ';' | ':' | '.' | '(' | ')'));
        if trimmed.is_empty() {
            if quote_count % 2 == 1 {
                in_quotes = !in_quotes;
            }
            continue;
        }
        let folded = project::fold_text(trimmed.trim_matches('"'));
        let keep = in_quotes
            || quote_count > 0
            || (!is_stopword(&folded)
                && !is_conversational_filler(&folded)
                && (folded.chars().count() >= 3
                    || is_important_short_token(&folded)
                    || trimmed.chars().any(|ch| ch.is_ascii_digit())));
        if keep && seen.insert(folded) {
            kept.push(trimmed.to_owned());
        }
        if quote_count % 2 == 1 {
            in_quotes = !in_quotes;
        }
    }
    if kept.len() < 2 {
        return None;
    }
    let distilled = kept.join(" ");
    if project::fold_text(&distilled) == project::fold_text(&stripped) {
        return None;
    }
    Some(distilled)
}

/// Detect HTTP-200 soft-poisoned or completely off-topic SERPs (e.g., Bing returning random
/// unrelated pages or matching only a generic word like "estudos" while ignoring "DNA").
pub(super) fn serp_is_relevant(hits: &[SearchHit], raw_query: &str) -> bool {
    if hits.is_empty() {
        return false;
    }
    let profile = QueryProfile::new(raw_query);
    let distinctive = profile.distinctive_count();
    if distinctive == 0 {
        return true;
    }

    let sample = hits.len().min(10);
    let mut distinctive_hits = 0usize;
    for hit in hits.iter().take(sample) {
        let (_, matched_distinctive) = lexical_score(hit, &profile);
        if matched_distinctive {
            distinctive_hits += 1;
        }
    }

    if sample >= 3 && distinctive_hits == 0 {
        return false;
    }
    if sample >= 5 && distinctive >= 2 && (distinctive_hits * 5) < sample {
        return false;
    }
    true
}

/// Compute a calibrated lexical relevance delta and whether any distinctive query term matched.
pub(super) fn lexical_score(hit: &SearchHit, profile: &QueryProfile) -> (f64, bool) {
    if profile.terms.is_empty() {
        return (0.0, true);
    }

    let title_folded = project::fold_text(&hit.title);
    let snippet_folded = project::fold_text(&hit.snippet);
    let url_folded = http_url(&hit.url)
        .map(|url| {
            let host = url.host_str().unwrap_or_default();
            let path = url.path();
            project::fold_text(&format!("{host} {path}"))
        })
        .unwrap_or_else(|| project::fold_text(&hit.url));

    let mut weighted_score = 0.0f64;
    let mut distinctive_matched = 0usize;
    let mut distinctive_total = 0usize;
    let mut title_distinctive_matched = 0usize;

    for term in &profile.terms {
        if term.distinctive {
            distinctive_total += 1;
        }
        let in_title = text_matches_term(&title_folded, term);
        let in_url = text_matches_term(&url_folded, term);
        let in_snippet = text_matches_term(&snippet_folded, term);

        if in_title || in_url || in_snippet {
            if term.distinctive {
                distinctive_matched += 1;
                if in_title {
                    title_distinctive_matched += 1;
                }
            }
            let field_strength = if in_title {
                1.0
            } else if in_url && in_snippet {
                0.78
            } else if in_url {
                0.62
            } else {
                0.55
            };
            weighted_score += term.weight * field_strength;
        }
    }

    if distinctive_total > 0 && distinctive_matched == 0 {
        return (-0.22, false);
    }

    let coverage = (weighted_score / profile.total_weight()).clamp(0.0, 1.0);
    let distinctive_ratio =
        if distinctive_total > 0 { distinctive_matched as f64 / distinctive_total as f64 } else { coverage };

    let mut score = coverage * 0.11 + distinctive_ratio * 0.05;
    if distinctive_total >= 2 && distinctive_matched == distinctive_total {
        score += 0.025;
    }
    if distinctive_total >= 1 && title_distinctive_matched == distinctive_total {
        score += 0.02;
    }

    // Exact phrase matches (user quotes or full clean query).
    for phrase in &profile.phrases {
        if title_folded.contains(phrase) {
            score += 0.045;
        } else if snippet_folded.contains(phrase) {
            score += 0.025;
        }
    }
    if profile.phrases.is_empty() && profile.terms.len() >= 2 && profile.folded_clean.len() <= 80 {
        if title_folded.contains(&profile.folded_clean) {
            score += 0.03;
        } else if snippet_folded.contains(&profile.folded_clean) {
            score += 0.015;
        }
    }

    (score, true)
}

fn text_matches_term(folded_text: &str, term: &QueryTerm) -> bool {
    if folded_text.is_empty() {
        return false;
    }
    if has_folded_word(folded_text, &term.text) {
        return true;
    }
    if term.stem.chars().count() >= 5 {
        return folded_text
            .split(|ch: char| !ch.is_alphanumeric() && ch != '_')
            .any(|token| token.starts_with(&term.stem));
    }
    false
}

fn has_folded_word(folded: &str, term: &str) -> bool {
    folded.match_indices(term).any(|(start, matched)| {
        let word = |ch: char| ch.is_alphanumeric() || ch == '_';
        !folded[..start].ends_with(word) && !folded[start + matched.len()..].starts_with(word)
    })
}

/// Reward fresh content based on RSS `<pubDate>`, snippet dates, or URL year segments.
pub(super) fn recency_score(hit: &SearchHit, freshness: Option<Freshness>, intent: QueryIntent) -> f64 {
    let current_year = current_utc_year();
    let wants_fresh = freshness.is_some() || matches!(intent, QueryIntent::NewsCurrent);
    let scale = if wants_fresh { 1.0 } else { 0.35 };

    if let Some(published) = hit.published_at.as_deref()
        && let Some(year) = extract_year(published, current_year)
    {
        return year_boost(year, current_year) * scale;
    }

    let snippet_lower = project::fold_text(&hit.snippet);
    if snippet_lower.contains("hours ago")
        || snippet_lower.contains("minutes ago")
        || snippet_lower.contains("hora atras")
        || snippet_lower.contains("horas atras")
        || snippet_lower.contains("ontem")
        || snippet_lower.contains("yesterday")
        || snippet_lower.contains("days ago")
        || snippet_lower.contains("dias atras")
    {
        return 0.04 * scale;
    }

    if let Some(year) = extract_year(&hit.url, current_year).or_else(|| extract_year(&hit.snippet, current_year)) {
        return year_boost(year, current_year) * scale;
    }

    0.0
}

fn year_boost(year: i32, current_year: i32) -> f64 {
    let age = current_year - year;
    match age {
        ..=0 => 0.035,
        1 => 0.02,
        2 => 0.008,
        _ => 0.0,
    }
}

fn extract_year(text: &str, current_year: i32) -> Option<i32> {
    let bytes = text.as_bytes();
    let mut best: Option<i32> = None;
    let mut i = 0;
    while i + 4 <= bytes.len() {
        if bytes[i..i + 4].iter().all(u8::is_ascii_digit) {
            let before_ok = i == 0 || !bytes[i - 1].is_ascii_digit();
            let after_ok = i + 4 == bytes.len() || !bytes[i + 4].is_ascii_digit();
            if before_ok
                && after_ok
                && let Ok(year) = std::str::from_utf8(&bytes[i..i + 4]).unwrap_or("").parse::<i32>()
                && (2018..=current_year + 1).contains(&year)
            {
                best = Some(best.map_or(year, |prev| prev.max(year)));
            }
            i += 4;
        } else {
            i += 1;
        }
    }
    best
}

pub(super) fn current_utc_year() -> i32 {
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs() as i64;
    let days = secs.div_euclid(86_400);
    // Howard Hinnant civil-from-days algorithm.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (y + i64::from(m <= 2)) as i32
}

pub(super) fn intent_url_bonus(intent: QueryIntent, query_lower: &str, url: &Url) -> f64 {
    let host = url.host_str().unwrap_or_default().to_ascii_lowercase();
    let path = url.path().to_ascii_lowercase();
    match intent {
        QueryIntent::AcademicScience => {
            if [
                "pubmed.ncbi.nlm.nih.gov",
                "pmc.ncbi.nlm.nih.gov",
                "ncbi.nlm.nih.gov",
                "scielo.br",
                "scielo.org",
                "sciencedirect.com",
                "nature.com",
                "science.org",
                "cell.com",
                "thelancet.com",
                "nejm.org",
                "arxiv.org",
                "biorxiv.org",
                "medrxiv.org",
                "researchgate.net",
                "springer.com",
                "wiley.com",
                "plos.org",
                "pnas.org",
                "academic.oup.com",
                "scholar.google.com",
                "fapesp.br",
                "fiocruz.br",
                "usp.br",
            ]
            .iter()
            .any(|domain| research::host_matches(&host, domain))
                || host.ends_with(".edu")
                || host.ends_with(".edu.br")
                || host.ends_with(".gov")
                || path.contains("/article/")
                || path.contains("/publication/")
                || path.contains("/doi/")
            {
                0.045
            } else {
                0.0
            }
        }
        QueryIntent::ErrorDebug => {
            if path.contains("/issues/")
                || path.contains("/discussions/")
                || research::host_matches(&host, "stackoverflow.com")
                || research::host_matches(&host, "github.com")
            {
                0.03
            } else {
                0.0
            }
        }
        QueryIntent::DocsApi => {
            if query_lower.contains("changelog") || query_lower.contains("release") {
                if path.contains("/releases") || path.contains("changelog") || path.contains("release-note") {
                    return 0.035;
                }
            }
            if host.starts_with("docs.")
                || ["/docs", "/documentation", "/reference", "/api/", "/guide"].iter().any(|part| path.contains(part))
            {
                0.03
            } else {
                0.0
            }
        }
        QueryIntent::NewsCurrent => {
            if path.contains("/noticias/")
                || path.contains("/news/")
                || path.contains("/economia/")
                || path.contains("/releases")
                || path.contains("/blog/")
            {
                0.025
            } else {
                0.0
            }
        }
        QueryIntent::Comparison | QueryIntent::HowTo | QueryIntent::General => {
            if query_lower.contains("changelog") || query_lower.contains("release") {
                if path.contains("/releases") || path.contains("changelog") {
                    return 0.03;
                }
            }
            0.0
        }
    }
}

/// Apply domain diversity (host cap) and prevent fragment-only variants of the same page from
/// monopolizing the top slots. Overflow hits are kept after diverse hits so total recall stays high.
pub(super) fn diversify_ranked(
    scored: Vec<(f64, usize, SearchHit)>,
    preferred: &[String],
    max_per_host: usize,
) -> Vec<SearchHit> {
    let narrow_preferred = !preferred.is_empty() && preferred.len() <= 2;
    let mut host_counts: HashMap<String, usize> = HashMap::new();
    let mut seen_base_pages: HashSet<String> = HashSet::new();
    let mut primary = Vec::with_capacity(scored.len());
    let mut overflow = Vec::new();

    for (_, _, hit) in scored {
        let Some(url) = http_url(&hit.url) else {
            primary.push(hit);
            continue;
        };
        let host = url.host_str().unwrap_or_default();
        let site = evidence::registrable_site(host);
        let is_preferred = preferred.iter().any(|domain| research::host_matches(host, domain));

        // Base URL without fragment so `#sec1` and `#sec2` don't crowd the top slots.
        let mut base = url.clone();
        base.set_fragment(None);
        let base_key = base.as_str().trim_end_matches('/').to_owned();
        let duplicate_page = !seen_base_pages.insert(base_key);

        let cap = if narrow_preferred && is_preferred { max_per_host.max(4) } else { max_per_host };
        let count = host_counts.entry(site).or_insert(0);
        if duplicate_page || *count >= cap {
            overflow.push(hit);
        } else {
            *count += 1;
            primary.push(hit);
        }
    }

    primary.extend(overflow);
    primary
}

/// Extract high-signal recurring expansion terms from top relevant hits (lightweight PRF)
/// for adaptive second-pass refinement when the user did not supply `related_queries`.
pub(super) fn extract_expansion_terms(hits: &[SearchHit], raw_query: &str, max_terms: usize) -> Vec<String> {
    let profile = QueryProfile::new(raw_query);
    let existing: HashSet<String> = profile.terms.iter().map(|term| term.text.clone()).collect();
    let mut freq: HashMap<String, usize> = HashMap::new();

    for hit in hits.iter().take(8) {
        let (_, matched) = lexical_score(hit, &profile);
        if !matched {
            continue;
        }
        let mut seen_in_hit = HashSet::new();
        let combined = format!("{} {}", hit.title, hit.snippet);
        for raw_token in combined.split(|ch: char| !ch.is_alphanumeric() && ch != '_') {
            let folded = project::fold_text(raw_token);
            if folded.chars().count() < 4
                || is_stopword(&folded)
                || is_generic_query_word(&folded)
                || is_conversational_filler(&folded)
                || existing.contains(&folded)
                || folded.chars().all(|ch| ch.is_ascii_digit())
            {
                continue;
            }
            if seen_in_hit.insert(folded.clone()) {
                *freq.entry(folded).or_insert(0) += 1;
            }
        }
    }

    let mut ranked: Vec<(String, usize)> = freq.into_iter().filter(|(_, count)| *count >= 2).collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    ranked.into_iter().take(max_terms).map(|(term, _)| term).collect()
}

pub(super) fn stem_token(word: &str) -> &str {
    let stripped = word
        .strip_suffix("coes")
        .or_else(|| word.strip_suffix("cao"))
        .or_else(|| word.strip_suffix("mentos"))
        .or_else(|| word.strip_suffix("mento"))
        .or_else(|| word.strip_suffix("acao"))
        .or_else(|| word.strip_suffix("icos"))
        .or_else(|| word.strip_suffix("icas"))
        .or_else(|| word.strip_suffix("ico"))
        .or_else(|| word.strip_suffix("ica"))
        .or_else(|| word.strip_suffix("ando"))
        .or_else(|| word.strip_suffix("endo"))
        .or_else(|| word.strip_suffix("indo"))
        .or_else(|| word.strip_suffix("tion"))
        .or_else(|| word.strip_suffix("sion"))
        .or_else(|| word.strip_suffix("ing"))
        .or_else(|| word.strip_suffix("ed"))
        .or_else(|| word.strip_suffix("es"))
        .or_else(|| word.strip_suffix("ar"))
        .or_else(|| word.strip_suffix("er"))
        .or_else(|| word.strip_suffix("ir"))
        .or_else(|| word.strip_suffix('s'))
        .unwrap_or(word);
    if stripped.chars().count() >= 5 { stripped } else { word }
}

pub(super) fn is_important_short_token(word: &str) -> bool {
    matches!(
        word,
        "ai" | "ml"
            | "dl"
            | "nn"
            | "rl"
            | "go"
            | "js"
            | "ts"
            | "py"
            | "rs"
            | "db"
            | "os"
            | "ui"
            | "ux"
            | "io"
            | "ip"
            | "ci"
            | "cd"
            | "pr"
            | "mr"
            | "qa"
            | "vr"
            | "ar"
            | "xr"
            | "3d"
            | "4k"
            | "5g"
            | "c"
            | "r"
            | "dna"
            | "rna"
            | "api"
            | "sdk"
            | "cli"
            | "sql"
            | "llm"
            | "mcp"
            | "gpu"
            | "cpu"
            | "ssd"
            | "ram"
            | "jwt"
            | "tls"
            | "ssl"
            | "ssh"
            | "dns"
            | "tcp"
            | "udp"
            | "cdp"
            | "k8s"
            | "doi"
            | "hiv"
            | "mri"
            | "pcr"
    )
}

pub(super) fn is_stopword(word: &str) -> bool {
    matches!(
        word,
        // English
        "a" | "an" | "and" | "the" | "for" | "how" | "from" | "with" | "what" | "when" | "that" | "this"
            | "are" | "was" | "were" | "have" | "has" | "had" | "can" | "will" | "about" | "into" | "your"
            | "their" | "does" | "why" | "where" | "which" | "who" | "whom" | "whose" | "its" | "our"
            | "out" | "off" | "over" | "under" | "between" | "through" | "during" | "before" | "after"
            | "above" | "below" | "each" | "few" | "more" | "most" | "other" | "some" | "such" | "only"
            | "own" | "same" | "than" | "too" | "very" | "just" | "should" | "could" | "would" | "there"
            | "here" | "then" | "now" | "also" | "not" | "but" | "all" | "any" | "both" | "been" | "being"
            | "in" | "on" | "at" | "to" | "of" | "by" | "as" | "is" | "be" | "it" | "or" | "if" | "do"
            // Portuguese (accent-folded; omits words already listed above such as "as", "do", "esta")
            | "o" | "os" | "um" | "uma" | "uns" | "umas" | "de" | "da" | "dos" | "das"
            | "em" | "no" | "na" | "nos" | "nas" | "por" | "pelo" | "pela" | "pelos" | "pelas" | "para"
            | "pra" | "com" | "sem" | "sob" | "sobre" | "entre" | "ate" | "apos" | "desde" | "contra"
            | "como" | "que" | "qual" | "quais" | "quem" | "onde" | "quando" | "porque" | "pois" | "mas"
            | "porem" | "contudo" | "entao" | "assim" | "tambem" | "ainda" | "muito" | "muita" | "muitos"
            | "muitas" | "mais" | "menos" | "pouco" | "todo" | "toda" | "todos" | "todas" | "cada"
            | "outro" | "outra" | "outros" | "outras" | "mesmo" | "mesma" | "isso" | "isto" | "aquilo"
            | "este" | "esta" | "estes" | "estas" | "esse" | "essa" | "esses" | "essas" | "aquele"
            | "aquela" | "aqui" | "ali" | "la" | "ser" | "ter" | "estar" | "fazer" | "usar" | "pode"
            | "podem" | "foi" | "foram" | "era" | "sao" | "estao" | "tem" | "nao" | "sim"
            | "voce" | "voces" | "ele" | "ela" | "eles" | "elas" | "meu" | "minha" | "seu" | "sua"
            | "nosso" | "nossa" | "se" | "ao" | "aos" | "ou" | "e" | "ja" | "so"
    )
}

fn is_generic_query_word(word: &str) -> bool {
    matches!(
        word,
        "estudo"
            | "estudos"
            | "pesquisa"
            | "pesquisas"
            | "artigo"
            | "artigos"
            | "guia"
            | "resumo"
            | "detalhes"
            | "informacoes"
            | "informacao"
            | "explicacao"
            | "analise"
            | "comparativo"
            | "comparacao"
            | "melhor"
            | "melhores"
            | "completo"
            | "basico"
            | "introducao"
            | "lista"
            | "dicas"
            | "exemplos"
            | "exemplo"
            | "tudo"
            | "site"
            | "online"
            | "gratis"
            | "gratuito"
            | "atualizado"
            | "study"
            | "studies"
            | "research"
            | "article"
            | "articles"
            | "guide"
            | "overview"
            | "summary"
            | "details"
            | "analysis"
            | "review"
            | "reviews"
            | "best"
            | "top"
            | "complete"
            | "introduction"
            | "examples"
            | "example"
            | "documentation"
            | "docs"
            | "reference"
            | "tutorial"
            | "free"
            | "latest"
            | "new"
            | "info"
            | "information"
    )
}

fn is_conversational_filler(word: &str) -> bool {
    matches!(
        word,
        "quais"
            | "qual"
            | "quero"
            | "preciso"
            | "saber"
            | "encontrar"
            | "buscar"
            | "mostrar"
            | "explique"
            | "explica"
            | "funciona"
            | "funcionam"
            | "significa"
            | "existe"
            | "existem"
            | "principal"
            | "principais"
            | "forma"
            | "jeito"
            | "maneira"
            | "coisas"
            | "want"
            | "need"
            | "know"
            | "find"
            | "show"
            | "explain"
            | "tell"
            | "please"
            | "help"
            | "good"
            | "way"
            | "ways"
            | "things"
            | "work"
            | "works"
            | "working"
            | "using"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hit(title: &str, url: &str, snippet: &str) -> SearchHit {
        SearchHit { title: title.into(), url: url.into(), snippet: snippet.into(), published_at: None }
    }

    #[test]
    fn detects_bing_generic_word_poisoning_when_distinctive_terms_are_missing() {
        let poisoned = vec![
            hit("Seneca | Estudos Eficientes", "https://senecalearning.com/pt/", "Plataforma de estudos gratuita"),
            hit("Toda Matéria - Conteúdos", "https://www.todamateria.com.br/", "Conteúdos escolares e estudos"),
            hit("Estudei", "https://estudei.com.br/", "Organize seus estudos"),
            hit("Cronograma de Estudo", "https://cronograma.example/", "Gerador gratuito de plano de estudos"),
            hit("Khan Academy", "https://pt.khanacademy.org/", "Cursos gratuitos online"),
        ];
        assert!(!serp_is_relevant(&poisoned, "estudos DNA genetica"));

        let clean = vec![
            hit(
                "DNA: estrutura e função",
                "https://brasilescola.uol.com.br/biologia/dna.htm",
                "Estudo completo sobre DNA e genética molecular",
            ),
            hit(
                "Estudos genéticos em brasileiros",
                "https://pt.wikipedia.org/wiki/Estudos_geneticos",
                "Análises de DNA mitocondrial e genética populacional",
            ),
            hit("Introdução à Genética", "https://www.todamateria.com.br/genetica/", "Conceitos básicos de genética"),
        ];
        assert!(serp_is_relevant(&clean, "estudos DNA genetica"));
    }

    #[test]
    fn lexical_scoring_prefers_hits_matching_all_distinctive_terms_and_penalizes_off_topic() {
        let profile = QueryProfile::new("estudos DNA genetica");
        let (good, good_ok) = lexical_score(
            &hit(
                "Estudos sobre DNA e Genética Humana",
                "https://scielo.br/article/dna-genetica",
                "Pesquisa científica recente sobre sequenciamento de DNA.",
            ),
            &profile,
        );
        let (partial, partial_ok) = lexical_score(
            &hit("Conceitos de Genética", "https://example.org/genetica", "Introdução geral à genética."),
            &profile,
        );
        let (poison, poison_ok) =
            lexical_score(&hit("420 Cannabis Culture", "https://420friends.com.br/", "História do 420."), &profile);
        assert!(good_ok && partial_ok && !poison_ok);
        assert!(good > partial, "good={good} partial={partial}");
        assert!(poison < 0.0, "poison={poison}");
    }

    #[test]
    fn classifies_intents_including_academic_and_avoids_brand_camelcase_traps() {
        assert_eq!(
            classify_intent("estudos científicos sobre DNA genética", &[], false, None, None),
            QueryIntent::AcademicScience
        );
        assert_eq!(classify_intent("melhor iPhone vs Galaxy S26", &[], false, None, None), QueryIntent::Comparison);
        assert_eq!(
            classify_intent("cotação do dólar hoje", &[], false, None, Some(Freshness::Day)),
            QueryIntent::NewsCurrent
        );
        assert_eq!(
            classify_intent("tokio runtime panic cannot start", &[], false, None, None),
            QueryIntent::ErrorDebug
        );
    }

    #[test]
    fn distills_long_conversational_queries_into_keywords() {
        let distilled =
            distill_query("quais são os melhores estudos científicos sobre edição genética de DNA com CRISPR?")
                .unwrap();
        assert!(distilled.contains("DNA"), "{distilled}");
        assert!(distilled.contains("CRISPR"), "{distilled}");
        assert!(!distilled.to_lowercase().contains("quais"), "{distilled}");
    }

    #[test]
    fn host_diversity_caps_repeated_domains_and_duplicate_fragments() {
        let scored = vec![
            (0.9, 0, hit("A1", "https://docs.example.com/guide#one", "")),
            (0.85, 1, hit("A1-frag", "https://docs.example.com/guide#two", "")),
            (0.8, 2, hit("A2", "https://docs.example.com/api", "")),
            (0.75, 3, hit("A3", "https://docs.example.com/faq", "")),
            (0.7, 4, hit("B1", "https://other.org/post", "")),
        ];
        let diversified = diversify_ranked(scored, &[], 2);
        assert_eq!(diversified[0].title, "A1");
        assert_eq!(diversified[1].title, "A2");
        assert_eq!(diversified[2].title, "B1");
        assert_eq!(diversified.len(), 5);
    }
}
