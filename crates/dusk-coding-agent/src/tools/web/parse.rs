//! HTML-to-text conversion, SERP parsers (Bing RSS, DuckDuckGo HTML), and URL canonicalization/deduping.

use std::collections::HashMap;
use std::sync::LazyLock;

use regex::Regex;
use reqwest::Url;
use serde::Serialize;

use super::{markup, obscura, research};

// --------------------------------------------------------------------------------------
// HTML helpers
// --------------------------------------------------------------------------------------

/// Non-prose blocks. The `regex` crate has no backreferences, so the closing tag is its own
/// alternation rather than a group reference.
pub(super) static SCRIPT_STYLE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?is)<(?:script|style|noscript|template|svg)\b[^>]*>.*?</(?:script|style|noscript|template|svg)\s*>")
        .expect("valid regex")
});
static COMMENT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)<!--.*?-->").expect("valid regex"));
static BLOCK_TAG: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)</?(p|div|section|article|header|footer|main|aside|nav|li|ul|ol|tr|table|h[1-6]|br|hr|pre|blockquote)\b[^>]*>")
        .expect("valid regex")
});
static ANY_TAG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)<[^>]+>").expect("valid regex"));
static MANY_BLANK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\n{3,}").expect("valid regex"));
static MANY_SPACE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[ \t]{2,}").expect("valid regex"));

/// Readable text of an HTML document: scripts and styles dropped, block tags become newlines.
pub fn html_to_text(html: &str) -> String {
    let without_code = SCRIPT_STYLE.replace_all(html, " ");
    let without_comments = COMMENT.replace_all(&without_code, " ");
    let blocked = BLOCK_TAG.replace_all(&without_comments, "\n");
    let stripped = ANY_TAG.replace_all(&blocked, "");
    let decoded = decode_entities(&stripped);
    let spaced = MANY_SPACE.replace_all(&decoded, " ");
    let lines: Vec<&str> = spaced.trim().lines().map(str::trim).collect();
    MANY_BLANK.replace_all(&lines.join("\n"), "\n\n").to_string()
}

pub(super) fn decode_entities(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        let tail = &rest[at..];
        let Some(end) = tail.find(';').filter(|end| *end <= 10) else {
            out.push('&');
            rest = &tail[1..];
            continue;
        };
        let entity = &tail[1..end];
        let decoded = match entity {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            "nbsp" => Some(' '),
            "ndash" => Some('–'),
            "mdash" => Some('—'),
            "hellip" => Some('…'),
            "rsquo" => Some('’'),
            "lsquo" => Some('‘'),
            "ldquo" => Some('“'),
            "rdquo" => Some('”'),
            "middot" => Some('·'),
            "bull" => Some('•'),
            "copy" => Some('©'),
            "reg" => Some('®'),
            "trade" => Some('™'),
            "times" => Some('×'),
            "divide" => Some('÷'),
            "deg" => Some('°'),
            "plusmn" => Some('±'),
            "frac12" => Some('½'),
            "sup2" => Some('²'),
            "sup3" => Some('³'),
            "laquo" => Some('«'),
            "raquo" => Some('»'),
            "euro" => Some('€'),
            "pound" => Some('£'),
            "yen" => Some('¥'),
            "sect" => Some('§'),
            "para" => Some('¶'),
            "rarr" => Some('→'),
            "larr" => Some('←'),
            "harr" => Some('↔'),
            _ => {
                let codepoint = if let Some(hex) = entity.strip_prefix("#x").or_else(|| entity.strip_prefix("#X")) {
                    u32::from_str_radix(hex, 16).ok()
                } else if let Some(decimal) = entity.strip_prefix('#') {
                    decimal.parse::<u32>().ok()
                } else {
                    None
                };
                codepoint.and_then(char::from_u32)
            }
        };
        match decoded {
            Some(ch) => {
                out.push(ch);
                rest = &tail[end + 1..];
            }
            None => {
                out.push('&');
                rest = &tail[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// Text of the first capture group of every match, with tags removed and entities decoded.
fn capture_text(regex: &Regex, haystack: &str) -> Vec<String> {
    regex
        .captures_iter(haystack)
        .filter_map(|captures| captures.get(1))
        .map(|group| html_to_text(group.as_str()).split_whitespace().collect::<Vec<_>>().join(" "))
        .collect()
}

// --------------------------------------------------------------------------------------
// Search
// --------------------------------------------------------------------------------------

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchHit {
    pub title: String,
    pub url: String,
    pub snippet: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub published_at: Option<String>,
}

static BING_ITEM: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?is)<item>(.*?)</item>").expect("valid regex"));
static BING_TITLE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?is)<title>(.*?)</title>").expect("valid regex"));
static BING_LINK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?is)<link>(.*?)</link>").expect("valid regex"));
static BING_DESCRIPTION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?is)<description>(.*?)</description>").expect("valid regex"));
static BING_PUBDATE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?is)<pubDate>(.*?)</pubDate>").expect("valid regex"));

/// Bing's RSS view of the result page: stable markup, no scripting, no consent wall.
pub(super) fn parse_bing_rss(xml: &str) -> Vec<SearchHit> {
    let mut hits = Vec::new();
    for item in BING_ITEM.captures_iter(xml).filter_map(|captures| captures.get(1)) {
        let body = item.as_str();
        let title = capture_text(&BING_TITLE, body).into_iter().next().unwrap_or_default();
        let raw_url = BING_LINK
            .captures(body)
            .and_then(|captures| captures.get(1))
            .map(|group| decode_entities(group.as_str()).trim().to_string())
            .unwrap_or_default();
        let url = obscura::unwrap_bing_redirect(&raw_url).map(String::from).unwrap_or(raw_url);
        let snippet = capture_text(&BING_DESCRIPTION, body).into_iter().next().unwrap_or_default();
        let published_at = capture_text(&BING_PUBDATE, body).into_iter().next().filter(|date| !date.is_empty());
        if title.is_empty() || url.is_empty() {
            continue;
        }
        hits.push(SearchHit { title, url, snippet, published_at });
    }
    hits
}

pub(super) static VQD: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"name="vqd" value="([^"]+)""#).expect("valid regex"));

/// DuckDuckGo wraps outbound links; the real target is the `uddg` query parameter.
pub(super) fn unwrap_ddg_link(href: &str) -> String {
    let href = decode_entities(href.trim());
    let url = if href.starts_with('/') {
        Url::parse("https://duckduckgo.com").and_then(|base| base.join(&href))
    } else {
        Url::parse(&href)
    };
    if let Ok(url) = url
        && matches!(url.host_str(), Some("duckduckgo.com" | "html.duckduckgo.com" | "www.duckduckgo.com"))
        && url.path().trim_end_matches('/') == "/l"
        && let Some((_, target)) = url.query_pairs().find(|(key, value)| key == "uddg" && !value.is_empty())
    {
        return target.into_owned();
    }
    if let Some(rest) = href.strip_prefix("//") { format!("https://{rest}") } else { href }
}

pub(super) fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).ok();
            if let Some(byte) = hex.and_then(|hex| u8::from_str_radix(hex, 16).ok()) {
                out.push(byte);
                index += 3;
                continue;
            }
        }
        if bytes[index] == b'+' {
            out.push(b' ');
        } else {
            out.push(bytes[index]);
        }
        index += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

pub(super) fn parse_duckduckgo_html(html: &str) -> Vec<SearchHit> {
    let cleaned = SCRIPT_STYLE.replace_all(html, " ");
    let html = cleaned.as_ref();
    let mut hits = Vec::new();
    let mut hit: Option<SearchHit> = None;
    for tag in markup::tags(html).filter(|tag| !tag.closing) {
        if tag.is("div") && tag.has_class("result") {
            hits.extend(hit.take());
        } else if tag.is("a") && tag.has_class("result__a") {
            hits.extend(hit.take());
            if let Some(href) = tag.attribute("href")
                && let Some(body) = markup::element_body(html, &tag)
            {
                hit = Some(SearchHit {
                    title: html_to_text(&html[body]).split_whitespace().collect::<Vec<_>>().join(" "),
                    url: unwrap_ddg_link(href),
                    snippet: String::new(),
                    published_at: None,
                });
            }
        } else if let Some(hit) = hit.as_mut()
            && hit.snippet.is_empty()
            && tag.has_class("result__snippet")
            && let Some(body) = markup::element_body(html, &tag)
        {
            hit.snippet = html_to_text(&html[body]).split_whitespace().collect::<Vec<_>>().join(" ");
        }
    }
    hits.extend(hit);
    hits
}

/// `application/x-www-form-urlencoded` escaping for the request body curl sends.
pub(super) fn urlencode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(byte as char),
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

pub(super) type CanonicalKey = (String, Option<u16>, String, Vec<(String, String)>, Option<String>);

pub(super) fn canonical_host(host: &str) -> String {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    for prefix in ["www.", "m.", "mobile."] {
        if let Some(stripped) = host.strip_prefix(prefix)
            && stripped.contains('.')
        {
            return stripped.to_owned();
        }
    }
    host
}

pub(super) fn canonical_key(url: &Url) -> CanonicalKey {
    let host = canonical_host(url.host_str().unwrap_or_default());
    let mut query: Vec<(String, String)> = url
        .query_pairs()
        .filter(|(name, _)| !tracking_parameter(name))
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    query.sort();
    let fragment = url.fragment().filter(|frag| !frag.is_empty()).map(String::from);
    (host, url.port(), url.path().trim_end_matches('/').to_owned(), query, fragment)
}

pub(super) fn merge_hit(existing: &mut SearchHit, incoming: SearchHit) {
    if existing.url.starts_with("http://") && incoming.url.starts_with("https://") {
        existing.url = incoming.url;
    }
    if incoming.snippet.len() > existing.snippet.len() {
        existing.snippet = incoming.snippet;
    }
    if existing.title.len() < 8 && incoming.title.len() > existing.title.len() {
        existing.title = incoming.title;
    }
    if existing.published_at.is_none() && incoming.published_at.is_some() {
        existing.published_at = incoming.published_at;
    }
}

pub(super) fn dedupe(hits: Vec<SearchHit>, limit: usize) -> Vec<SearchHit> {
    let mut seen: HashMap<CanonicalKey, usize> = HashMap::new();
    let mut out: Vec<SearchHit> = Vec::new();
    for mut hit in hits {
        hit.title = bounded_line(&hit.title, 200);
        if hit.title.is_empty() || hit.url.len() > 4096 {
            continue;
        }
        let Some(url) = http_url(&hit.url) else { continue };
        let key = canonical_key(&url);
        hit.url = url.into();
        hit.snippet = bounded_line(&hit.snippet, 400);
        if let Some(&idx) = seen.get(&key) {
            merge_hit(&mut out[idx], hit);
            continue;
        }
        if out.len() >= limit {
            continue;
        }
        seen.insert(key, out.len());
        out.push(hit);
    }
    out
}

fn tracking_parameter(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name.starts_with("utm_")
        || matches!(
            name.as_str(),
            "gclid"
                | "fbclid"
                | "msclkid"
                | "srsltid"
                | "igsh"
                | "igshid"
                | "mc_cid"
                | "mc_eid"
                | "ref_src"
                | "ref_url"
                | "si"
                | "spm"
                | "ved"
                | "usg"
                | "ei"
                | "_ga"
                | "_gl"
        )
}

const SPAM_FARM_HOSTS: &[&str] = &[
    "itecnote.com",
    "copyprogramming.com",
    "fixexception.com",
    "coderedirect.com",
    "stackoom.com",
    "xbuba.com",
    "code-examples.net",
    "programmersought.com",
    "developpaper.com",
    "fatalerrors.org",
    "qastack.com.br",
    "qastack.info.tr",
    "qastack.ru",
    "it-swarm.com.br",
    "it-swarm.dev",
    "it-swarm-ja.com",
];

pub(super) fn is_spam_host(host: &str) -> bool {
    SPAM_FARM_HOSTS.iter().any(|spam| research::host_matches(host, spam))
}

pub(super) fn http_url(value: &str) -> Option<Url> {
    let url = Url::parse(value).ok()?;
    (matches!(url.scheme(), "http" | "https")
        && url.host_str().is_some()
        && url.username().is_empty()
        && url.password().is_none())
    .then_some(url)
}

pub(super) fn bounded_line(value: &str, max: usize) -> String {
    let mut chars = value.trim().chars().filter(|ch| !ch.is_control() || ch.is_whitespace());
    let text: String = chars.by_ref().take(max).collect();
    let mut line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if chars.next().is_some() {
        line.push('…');
    }
    line
}
