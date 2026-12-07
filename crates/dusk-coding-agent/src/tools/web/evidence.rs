use std::collections::HashSet;
use std::io;
use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

use futures::{StreamExt, stream};
use reqwest::Url;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use serde::Serialize;
use tokio::time::{Instant, timeout_at};
use tokio_util::sync::CancellationToken;

use super::{SearchHit, bounded_line, http_url, page, project, rank};

const COMPOUND_SUFFIXES: &[&str] = &[
    "com.br",
    "org.br",
    "gov.br",
    "net.br",
    "edu.br",
    "mil.br",
    "co.uk",
    "org.uk",
    "ac.uk",
    "gov.uk",
    "co.jp",
    "ne.jp",
    "or.jp",
    "com.au",
    "org.au",
    "edu.au",
    "co.nz",
    "com.ar",
    "com.mx",
    "co.in",
    "com.cn",
    "com.tw",
    "com.hk",
    "com.sg",
    "co.kr",
    "co.za",
    "com.pt",
    "com.es",
    "com.tr",
    "com.ua",
    "com.pl",
    "github.io",
    "readthedocs.io",
    "netlify.app",
    "vercel.app",
    "pages.dev",
    "blogspot.com",
    "wordpress.com",
    "substack.com",
    "medium.com",
];

struct PublicDns;

impl Resolve for PublicDns {
    fn resolve(&self, name: Name) -> Resolving {
        Box::pin(async move {
            let addresses: Vec<_> =
                tokio::net::lookup_host((name.as_str(), 0)).await?.filter(|addr| public_ip(addr.ip())).collect();
            if addresses.is_empty() {
                return Err(io::Error::new(io::ErrorKind::PermissionDenied, "No public address for source").into());
            }
            Ok(Box::new(addresses.into_iter()) as Addrs)
        })
    }
}

fn public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            let [a, b, c, _] = ip.octets();
            !(ip.is_loopback()
                || ip.is_private()
                || ip.is_link_local()
                || ip.is_unspecified()
                || ip.is_multicast()
                || ip.is_broadcast()
                || ip.is_documentation()
                || a == 0
                || a >= 240
                || (a == 100 && (64..=127).contains(&b))
                || (a == 192 && b == 0 && c == 0)
                || (a == 198 && matches!(b, 18 | 19)))
        }
        IpAddr::V6(ip) => {
            let [first, second, ..] = ip.segments();
            (0x2000..0x4000).contains(&first) && first != 0x2002 && (first, second) != (0x2001, 0x0db8)
        }
    }
}

pub(super) fn public_url(url: &Url) -> bool {
    matches!(url.scheme(), "http" | "https")
        && url.username().is_empty()
        && url.password().is_none()
        && url.port().is_none()
        && url.domain().is_some_and(|domain| {
            let domain = domain.trim_end_matches('.');
            domain.contains('.') && !domain.ends_with(".localhost") && !domain.ends_with(".local")
        })
}

pub(super) fn client() -> anyhow::Result<reqwest::Client> {
    // Search results and redirects are untrusted. Use the filtered DNS answer for the connection
    // itself, and keep automatic reads separate from the user-directed open_page client.
    Ok(reqwest::Client::builder()
        .user_agent(super::BROWSER_UA)
        .timeout(Duration::from_secs(8))
        .no_proxy()
        .dns_resolver(Arc::new(PublicDns))
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            if attempt.previous().len() >= 5 || !public_url(attempt.url()) {
                attempt.error("Automatic evidence reads require public HTTP(S) sources")
            } else {
                attempt.follow()
            }
        }))
        .build()?)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Evidence {
    pub(super) url: String,
    pub(super) title: String,
    pub(super) excerpt: String,
    pub(super) version_in_url: bool,
}

/// Group subdomains into a registrable site label, preserving multi-label public suffixes
/// such as `.com.br`, `.co.uk`, and `.github.io`.
pub(super) fn registrable_site(host: &str) -> String {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    let labels: Vec<&str> = host.split('.').filter(|label| !label.is_empty()).collect();
    if labels.len() <= 2 {
        return host;
    }
    let last_two = format!("{}.{}", labels[labels.len() - 2], labels[labels.len() - 1]);
    if COMPOUND_SUFFIXES.contains(&last_two.as_str()) {
        format!("{}.{last_two}", labels[labels.len() - 3])
    } else {
        last_two
    }
}

pub(super) fn sufficient(sources: &[Evidence], preferred: &[String], version: Option<&str>) -> bool {
    let mut sites = HashSet::new();
    let mut primary = false;
    for (source, url) in sources.iter().filter_map(|source| http_url(&source.url).map(|url| (source, url))) {
        let Some(host) = url.host_str() else { continue };
        sites.insert(registrable_site(host));
        let known = preferred.is_empty() || preferred.iter().any(|domain| super::research::host_matches(host, domain));
        primary |= known && (version.is_none() || source.version_in_url);
    }
    sites.len() >= 2 && primary
}

pub(super) async fn collect(
    client: &reqwest::Client,
    hits: &[SearchHit],
    query: &str,
    version: Option<&str>,
    limit: usize,
    deadline: Instant,
    cancel: &CancellationToken,
) -> Vec<Evidence> {
    let mut hosts = HashSet::new();
    let urls: Vec<_> = hits
        .iter()
        .filter_map(|hit| {
            let url = http_url(&hit.url)?;
            if !public_url(&url) {
                return None;
            }
            let host = url.host_str()?.trim_start_matches("www.").to_owned();
            hosts.insert(host).then(|| (url, hit.title.clone()))
        })
        .take(limit * 2)
        .collect();
    let mut pending = stream::iter(urls.into_iter().map(|(url, title)| async move {
        let (final_url, source) =
            timeout_at(deadline, page::fetch(client, &url, None, page::FetchOptions::EVIDENCE, cancel))
                .await
                .ok()?
                .ok()?;
        let excerpt = excerpt(&source.text, query)?;
        Some(Evidence {
            version_in_url: version.is_some_and(|version| project::url_mentions_version(&final_url, version)),
            url: final_url.into(),
            title: bounded_line(source.title.as_deref().unwrap_or(&title), 160),
            excerpt,
        })
    }))
    .buffered(4);
    let mut sources = Vec::new();
    let mut final_urls = HashSet::new();
    while let Some(candidate) = pending.next().await {
        if let Some(source) = candidate
            && final_urls.insert(source.url.clone())
        {
            sources.push(source);
            if sources.len() == limit {
                break;
            }
        }
    }
    sources
}

fn block_matches_term(folded_block: &str, term: &rank::QueryTerm) -> bool {
    if project::has_term(folded_block, &term.text) {
        return true;
    }
    if term.stem.chars().count() < 5 {
        return false;
    }
    folded_block.split(|ch: char| !ch.is_alphanumeric() && ch != '_').any(|token| token.starts_with(&term.stem))
}

/// Find the earliest matching byte offset in the original (possibly accented) text without
/// indexing `part` with byte offsets derived from an accent-folded string.
fn find_first_match_byte(part: &str, terms: &[rank::QueryTerm]) -> usize {
    let mut best = None;
    let mut idx = 0;
    for chunk in part.split_inclusive(|ch: char| !ch.is_alphanumeric() && ch != '_') {
        let token = chunk.trim_end_matches(|ch: char| !ch.is_alphanumeric() && ch != '_');
        if !token.is_empty() {
            let folded = project::fold_text(token);
            let matched = terms
                .iter()
                .any(|term| folded == term.text || (term.stem.chars().count() >= 5 && folded.starts_with(&term.stem)));
            if matched {
                best = Some(idx);
                break;
            }
        }
        idx += chunk.len();
    }
    best.unwrap_or(0)
}

fn excerpt(content: &str, query: &str) -> Option<String> {
    let profile = rank::QueryProfile::new(query);
    if profile.terms.is_empty() {
        return None;
    }
    let distinctive_total = profile.distinctive_count();
    let min_terms = if distinctive_total >= 2 { 2 } else { 1 };
    let blocks: Vec<&str> = content.split("\n\n").map(str::trim).filter(|part| !part.is_empty()).collect();
    if blocks.is_empty() {
        return None;
    }

    let score_block = |part: &str| -> (f64, usize, usize) {
        let folded = project::fold_text(part);
        let mut weight = 0.0f64;
        let mut matched_total = 0usize;
        let mut matched_distinctive = 0usize;
        for term in &profile.terms {
            if block_matches_term(&folded, term) {
                weight += term.weight;
                matched_total += 1;
                if term.distinctive {
                    matched_distinctive += 1;
                }
            }
        }
        (weight, matched_total, matched_distinctive)
    };

    let mut best: Option<(f64, usize, String)> = None;
    for (idx, &block) in blocks.iter().enumerate() {
        let is_heading = block.starts_with('#');
        if block.len() < 40 && !is_heading {
            continue;
        }
        let (base_weight, base_total, base_distinctive) = score_block(block);
        if base_total == 0 {
            continue;
        }
        let mut combined = block.to_owned();
        let mut combined_weight = base_weight;
        let mut combined_total = base_total;
        let mut combined_distinctive = base_distinctive;

        // Pair a matching heading or short lead-in with the immediately following prose/code/table block(s).
        if is_heading || block.len() < 240 {
            for offset in 1..=2 {
                let Some(&next) = blocks.get(idx + offset) else { break };
                if next.starts_with('#') {
                    break;
                }
                if combined.len() + next.len() >= 1350 {
                    break;
                }
                let candidate = format!("{combined}\n\n{next}");
                let (next_weight, next_total, next_distinctive) = score_block(&candidate);
                let must_attach_body = is_heading && !combined.contains("\n\n");
                if must_attach_body || next_weight > combined_weight || next.contains("```") || next.contains("| ") {
                    combined = candidate;
                    combined_weight = next_weight;
                    combined_total = next_total;
                    combined_distinctive = next_distinctive;
                } else {
                    break;
                }
            }
        }

        // Never return a bare heading with no body prose as evidence.
        if combined.starts_with('#') && !combined.contains("\n\n") {
            continue;
        }
        if combined.len() < 40 {
            continue;
        }
        // Require either >= min_terms matches or at least one distinctive term on a rich block.
        let enough_matches = combined_total >= min_terms
            || (combined_distinctive >= 1 && combined.len() >= 90 && !combined.starts_with('#'));
        if !enough_matches || (distinctive_total > 0 && combined_distinctive == 0) {
            continue;
        }

        let quality = usize::from(!combined.starts_with('#') || combined.contains("\n\n")) * 10
            + usize::from(combined.contains("```") || combined.contains("| ")) * 5
            + combined_distinctive * 4;
        let better = best.as_ref().is_none_or(|(best_weight, best_quality, _)| {
            combined_weight.total_cmp(best_weight).then_with(|| quality.cmp(best_quality)).is_gt()
        });
        if better {
            best = Some((combined_weight, quality, combined));
        }
    }

    best.map(|(_, _, part)| {
        let first = find_first_match_byte(&part, &profile.terms);
        let slice = if first > 180 && part.len() > 880 {
            let approx_offset = first.saturating_sub(100).min(part.len());
            let offset = part.floor_char_boundary(approx_offset);
            &part[offset..]
        } else {
            part.as_str()
        };
        bounded_line(slice, 880)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adaptive_search_needs_two_sites_and_the_requested_version_from_a_known_source() {
        let source = |url: &str, version_in_url| Evidence {
            url: url.into(),
            title: "Fixture".into(),
            excerpt: "Fixture excerpt".into(),
            version_in_url,
        };
        let mut sources =
            vec![source("https://docs.example.org/latest", false), source("https://blog.example.org/post", false)];
        let preferred = ["docs.example.org".to_owned()];
        assert!(!sufficient(&sources, &preferred, Some("1.2.3")));
        sources.push(source("https://specialist.example.net/post", false));
        assert!(!sufficient(&sources, &preferred, Some("1.2.3")));
        sources.push(source("https://docs.example.org/1.2.3/ref", true));
        assert!(sufficient(&sources, &preferred, Some("1.2.3")));
    }

    #[test]
    fn compound_tlds_keep_distinct_sites_separate() {
        assert_eq!(registrable_site("folha.uol.com.br"), "uol.com.br");
        assert_eq!(registrable_site("g1.globo.com"), "globo.com");
        assert_ne!(registrable_site("loja.site1.com.br"), registrable_site("blog.site2.com.br"));
        assert_ne!(registrable_site("alice.github.io"), registrable_site("bob.github.io"));
        let source = |url: &str| Evidence {
            url: url.into(),
            title: "BR".into(),
            excerpt: "Texto".into(),
            version_in_url: false,
        };
        assert!(sufficient(&[source("https://site1.com.br/a"), source("https://site2.com.br/b")], &[], None));
    }

    #[test]
    fn automatic_evidence_uses_public_hosts_and_relevant_passages() {
        for raw in [
            "http://127.0.0.1/docs",
            "http://localhost/docs",
            "https://secret.local/docs",
            "https://public.example.net:8443/docs",
            "https://user:pass@example.net/docs",
        ] {
            assert!(!public_url(&Url::parse(raw).unwrap()), "{raw}");
        }
        for raw in ["127.0.0.1", "192.168.1.1", "100.64.1.2", "::1", "::ffff:127.0.0.1", "fd00::1"] {
            assert!(!public_ip(raw.parse().unwrap()), "{raw}");
        }
        assert!(public_url(&Url::parse("https://docs.example.org/v1.2.3").unwrap()));
        let content = "This first paragraph describes unrelated content and terms.\n\nRefresh the cache with invalidate_version after changing the versioned configuration.";
        assert!(
            excerpt(content, "invalidate_version versioned configuration").unwrap().starts_with("Refresh the cache")
        );
    }

    #[test]
    fn excerpt_matches_portuguese_accents_and_pairs_heading_with_code_block() {
        let content = "## Configuração de Memória\n\n```toml\nmemory_limit = \"2GB\"\n```\n\nTexto não relacionado sobre outra coisa qualquer no final da página.";
        let found = excerpt(content, "como configurar memoria").unwrap();
        assert!(found.contains("Configuração de Memória"), "{found}");
        assert!(found.contains("memory_limit"), "{found}");
    }

    #[test]
    fn excerpt_rejects_bare_heading_without_body_and_handles_short_acronyms() {
        let bare_only = "# Estudo do DNA na Biologia Moderna Poradmin";
        assert!(excerpt(bare_only, "estudos DNA genetica").is_none());

        let with_body = "# Estudo do DNA na Biologia Moderna\n\nPesquisas recentes de sequenciamento de DNA revelaram novas variantes na genética humana associadas à longevidade celular.";
        let found = excerpt(with_body, "estudos DNA genetica").unwrap();
        assert!(found.contains("sequenciamento de DNA"), "{found}");
        assert!(found.contains("genética humana"), "{found}");
    }
}
