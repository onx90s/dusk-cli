//! Native web access: `web_search` and `open_page`.
//!
//! These replace the `web-search` MCP server: same two entry points, no sidecar node
//! process, no MCP handshake, and a name the TUI can render as its own row.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use anyhow::{Context, bail, ensure};
use async_trait::async_trait;
use pi_agent::{AgentTool, AgentToolResult, ToolUpdateCallback};
use pi_ai::ContentBlock;
use regex::Regex;
use reqwest::Url;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::sync::Mutex;
use tokio::time::{Instant as Deadline, timeout_at};
use tokio_util::sync::CancellationToken;

use super::truncate::{DEFAULT_MAX_BYTES, TruncationOptions, format_size, truncate_head};
use super::{as_count, check_aborted, details_or_none, parse_args};

mod evidence;
mod markup;
mod obscura;
mod page;
mod project;
mod providers;
mod rank;
mod research;

const DEFAULT_RESULTS: i64 = 10;
const MAX_RESULTS: i64 = 40;
const DEFAULT_PAGE_CHARS: i64 = 12_000;
const MAX_PAGE_CHARS: i64 = 120_000;
const QUICK_SEARCH_TIMEOUT: Duration = Duration::from_secs(12);
const SEARCH_TIMEOUT: Duration = Duration::from_secs(20);
const ADAPTIVE_SEARCH_TIMEOUT: Duration = Duration::from_secs(42);
const DEEP_SEARCH_TIMEOUT: Duration = Duration::from_secs(210);
const PAGE_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_DOWNLOAD_BYTES: usize = 2 * 1024 * 1024;
const MAX_CURL_ERROR_BYTES: usize = 16 * 1024;
const SEARCH_CACHE_TTL: Duration = Duration::from_secs(300);
const SEARCH_CACHE_MAX: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Freshness {
    Day,
    Week,
    Month,
    Year,
}

impl Freshness {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Day => "day",
            Self::Week => "week",
            Self::Month => "month",
            Self::Year => "year",
        }
    }

    pub(super) fn ddg_df(self) -> &'static str {
        match self {
            Self::Day => "d",
            Self::Week => "w",
            Self::Month => "m",
            Self::Year => "y",
        }
    }

    pub(super) fn brave_tf(self) -> &'static str {
        match self {
            Self::Day => "pd",
            Self::Week => "pw",
            Self::Month => "pm",
            Self::Year => "py",
        }
    }

    pub(super) fn bing_filter(self) -> Option<String> {
        match self {
            Self::Day => Some("ex1:\"ez1\"".into()),
            Self::Week => Some("ex1:\"ez2\"".into()),
            Self::Month => Some("ex1:\"ez3\"".into()),
            Self::Year => {
                let today = jiff::Timestamp::now().as_second().div_euclid(86_400);
                Some(format!("ex1:\"ez5_{}_{}\"", today - 365, today))
            }
        }
    }

    pub(super) fn iso_start_date(self) -> String {
        let days: i64 = match self {
            Self::Day => 1,
            Self::Week => 7,
            Self::Month => 30,
            Self::Year => 365,
        };
        let ts = jiff::Timestamp::now()
            .checked_sub(jiff::SignedDuration::from_hours(days * 24))
            .unwrap_or_else(|_| jiff::Timestamp::now());
        let raw = ts.to_string();
        let date = raw.get(..10).unwrap_or("2025-01-01");
        format!("{date}T00:00:00.000Z")
    }
}

type SearchCacheKey = (&'static str, String, Option<Freshness>, Option<String>);
static SEARCH_CACHE: Mutex<VecDeque<(SearchCacheKey, Deadline, Vec<SearchHit>)>> = Mutex::const_new(VecDeque::new());

pub(super) async fn search_cache_get(
    engine: &'static str,
    query: &str,
    freshness: Option<Freshness>,
    locale: Option<&str>,
) -> Option<Vec<SearchHit>> {
    let mut cache = SEARCH_CACHE.lock().await;
    let now = Deadline::now();
    cache.retain(|(_, saved, _)| now.duration_since(*saved) < SEARCH_CACHE_TTL);
    cache
        .iter()
        .find(|((eng, q, f, loc), _, _)| *eng == engine && q == query && *f == freshness && loc.as_deref() == locale)
        .map(|(_, _, hits)| hits.clone())
}

pub(super) async fn search_cache_put(
    engine: &'static str,
    query: &str,
    freshness: Option<Freshness>,
    locale: Option<&str>,
    hits: Vec<SearchHit>,
) {
    let mut cache = SEARCH_CACHE.lock().await;
    let key = (engine, query.to_owned(), freshness, locale.map(str::to_owned));
    cache.retain(|(existing, _, _)| existing != &key);
    if cache.len() >= SEARCH_CACHE_MAX {
        cache.pop_front();
    }
    cache.push_back((key, Deadline::now(), hits));
}

/// A browser-shaped user agent. DuckDuckGo answers a bare API client with an anomaly page
/// (HTTP 202, zero results), so the identity is part of the contract, not cosmetics.
const BROWSER_CHROME_MAJOR: &str = "159";
const BROWSER_UA: &str =
    "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/159.0.0.0 Safari/537.36";

fn accept_language_header() -> String {
    if let Ok(explicit) = std::env::var("DUSK_WEB_ACCEPT_LANGUAGE")
        && !explicit.trim().is_empty()
    {
        return explicit.trim().to_string();
    }
    let locale = std::env::var("LC_ALL")
        .or_else(|_| std::env::var("LC_MESSAGES"))
        .or_else(|_| std::env::var("LANG"))
        .unwrap_or_default();
    let raw = locale.split('.').next().unwrap_or_default().split('@').next().unwrap_or_default();
    if let Some((lang, region)) = raw.split_once('_')
        && lang.len() == 2
        && region.len() == 2
        && lang.chars().all(|c| c.is_ascii_alphabetic())
        && region.chars().all(|c| c.is_ascii_alphabetic())
    {
        let lang = lang.to_ascii_lowercase();
        let region = region.to_ascii_uppercase();
        if lang == "en" {
            return format!("en-{region},en;q=0.9");
        }
        return format!("{lang}-{region},{lang};q=0.9,en-US;q=0.8,en;q=0.7");
    }
    "en-US,en;q=0.9".to_string()
}

fn client(timeout: Duration) -> reqwest::Client {
    let mut headers = reqwest::header::HeaderMap::new();
    let accept_language = accept_language_header();
    let sec_ch_ua = format!(
        "\"Chromium\";v=\"{BROWSER_CHROME_MAJOR}\", \"Google Chrome\";v=\"{BROWSER_CHROME_MAJOR}\", \"Not=A?Brand\";v=\"24\""
    );
    for (name, value) in [
        ("accept", "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8"),
        ("accept-language", accept_language.as_str()),
        ("cache-control", "no-cache"),
        ("pragma", "no-cache"),
        ("sec-ch-ua", sec_ch_ua.as_str()),
        ("sec-ch-ua-mobile", "?0"),
        ("sec-ch-ua-platform", "\"Linux\""),
        ("upgrade-insecure-requests", "1"),
        ("sec-fetch-dest", "document"),
        ("sec-fetch-mode", "navigate"),
        ("sec-fetch-site", "none"),
        ("sec-fetch-user", "?1"),
    ] {
        if let (Ok(name), Ok(value)) =
            (name.parse::<reqwest::header::HeaderName>(), reqwest::header::HeaderValue::from_str(value))
        {
            headers.insert(name, value);
        }
    }
    reqwest::Client::builder()
        .timeout(timeout)
        .user_agent(BROWSER_UA)
        .default_headers(headers)
        // DuckDuckGo flags HTTP/2 clients whose TLS fingerprint is not a browser's; the
        // reference server talks HTTP/1.1 and gets real results, so this client does too.
        .http1_only()
        .redirect(reqwest::redirect::Policy::limited(10))
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
}

async fn send(request: reqwest::RequestBuilder, cancel: &CancellationToken) -> anyhow::Result<reqwest::Response> {
    tokio::select! {
        biased;
        () = cancel.cancelled() => bail!("Operation aborted"),
        result = request.send() => Ok(result?),
    }
}

async fn response_bytes(mut response: reqwest::Response, cancel: &CancellationToken) -> anyhow::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    loop {
        let chunk = tokio::select! {
            biased;
            () = cancel.cancelled() => bail!("Operation aborted"),
            chunk = response.chunk() => chunk?,
        };
        let Some(chunk) = chunk else { break };
        ensure!(bytes.len() + chunk.len() <= MAX_DOWNLOAD_BYTES, "Web response exceeds {MAX_DOWNLOAD_BYTES} bytes");
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

async fn response_text(response: reqwest::Response, cancel: &CancellationToken) -> anyhow::Result<String> {
    let bytes = response_bytes(response, cancel).await?;
    Ok(decode_web_text(&bytes))
}

fn decode_web_text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes)).into_owned()
}

async fn read_curl_pipe(pipe: impl AsyncRead + Unpin, limit: usize) -> anyhow::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    pipe.take((limit + 1) as u64).read_to_end(&mut bytes).await?;
    ensure!(bytes.len() <= limit, "Web response exceeds {limit} bytes");
    Ok(bytes)
}

/// One HTTP exchange through the system `curl`.
///
/// DuckDuckGo and Bing fingerprint the TLS handshake, and a rustls client is answered with an
/// anti-bot page (HTTP 202, no results) while OpenSSL is answered normally. `curl` is on every
/// system this agent runs on, so search goes through it and `open_page` stays on reqwest.
async fn curl_fetch(request: CurlRequest<'_>) -> anyhow::Result<String> {
    let accept_language = accept_language_header();
    let mut command = tokio::process::Command::new("curl");
    command
        .arg("--silent")
        .arg("--show-error")
        .arg("--fail")
        .arg("--location")
        .args(["--max-redirs", "10"])
        // No `--compressed`: its `accept-encoding: br, zstd` is what makes DuckDuckGo answer
        // with the anti-bot page. curl sends identity encoding without it and the body is plain.
        .arg("--max-time")
        .arg(request.timeout.as_secs().to_string())
        .arg("--user-agent")
        .arg(BROWSER_UA)
        .args(["-H", "accept: text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8"])
        .args(["-H", &format!("accept-language: {accept_language}")]);
    if let Some(referer) = request.referer {
        command.args(["-H", &format!("referer: {referer}")]);
    }
    if let Some(form) = request.form {
        command.arg("--data").arg(form);
    }
    check_aborted(request.cancel)?;
    let mut child = command
        .arg(request.url)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("curl could not be started")?;
    let stdout = child.stdout.take().expect("curl stdout is piped");
    let stderr = child.stderr.take().expect("curl stderr is piped");
    let (status, stdout, stderr) = tokio::select! {
        biased;
        () = request.cancel.cancelled() => bail!("Operation aborted"),
        output = async {
            tokio::try_join!(async { Ok(child.wait().await?) },
                read_curl_pipe(stdout, MAX_DOWNLOAD_BYTES), read_curl_pipe(stderr, MAX_CURL_ERROR_BYTES))
        } => output?,
    };
    if !status.success() {
        let stderr = decode_web_text(&stderr).trim().to_string();
        bail!("curl failed: {}", if stderr.is_empty() { status.to_string() } else { stderr });
    }
    Ok(decode_web_text(&stdout))
}

struct CurlRequest<'a> {
    url: &'a str,
    form: Option<String>,
    referer: Option<&'a str>,
    timeout: Duration,
    cancel: &'a CancellationToken,
}

// --------------------------------------------------------------------------------------
// HTML helpers
// --------------------------------------------------------------------------------------

/// Non-prose blocks. The `regex` crate has no backreferences, so the closing tag is its own
/// alternation rather than a group reference.
static SCRIPT_STYLE: LazyLock<Regex> = LazyLock::new(|| {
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

fn decode_entities(text: &str) -> String {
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
fn parse_bing_rss(xml: &str) -> Vec<SearchHit> {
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

static VQD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"name="vqd" value="([^"]+)""#).expect("valid regex"));

/// DuckDuckGo wraps outbound links; the real target is the `uddg` query parameter.
fn unwrap_ddg_link(href: &str) -> String {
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

fn percent_decode(text: &str) -> String {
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

fn parse_duckduckgo_html(html: &str) -> Vec<SearchHit> {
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
fn urlencode(value: &str) -> String {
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

type CanonicalKey = (String, Option<u16>, String, Vec<(String, String)>, Option<String>);

fn canonical_host(host: &str) -> String {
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

fn canonical_key(url: &Url) -> CanonicalKey {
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

fn merge_hit(existing: &mut SearchHit, incoming: SearchHit) {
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

fn dedupe(hits: Vec<SearchHit>, limit: usize) -> Vec<SearchHit> {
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

fn is_spam_host(host: &str) -> bool {
    SPAM_FARM_HOSTS.iter().any(|spam| research::host_matches(host, spam))
}

fn http_url(value: &str) -> Option<Url> {
    let url = Url::parse(value).ok()?;
    (matches!(url.scheme(), "http" | "https")
        && url.host_str().is_some()
        && url.username().is_empty()
        && url.password().is_none())
    .then_some(url)
}

fn bounded_line(value: &str, max: usize) -> String {
    let mut chars = value.trim().chars().filter(|ch| !ch.is_control() || ch.is_whitespace());
    let text: String = chars.by_ref().take(max).collect();
    let mut line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if chars.next().is_some() {
        line.push('…');
    }
    line
}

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

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn curl_output_is_limited_while_reading() {
        assert_eq!(read_curl_pipe(&b"abcd"[..], 4).await.unwrap(), b"abcd");
        let error = read_curl_pipe(&b"abcde"[..], 4).await.unwrap_err();
        assert!(error.to_string().contains("exceeds 4 bytes"));
    }

    #[tokio::test]
    async fn cancelled_page_fetch_stops_before_connecting() {
        let cancel = CancellationToken::new();
        cancel.cancel();
        let error = send(client(PAGE_TIMEOUT).get("http://127.0.0.1:1"), &cancel).await.unwrap_err();
        assert_eq!(error.to_string(), "Operation aborted");
    }

    #[test]
    fn html_to_text_drops_code_and_keeps_prose() {
        let html = r#"<html><head><style>body{color:red}</style>
            <script>var x = "<p>no</p>";</script></head>
            <body><h1>Title</h1><p>First&nbsp;line &amp; more.</p><div>Second</div><!-- c --></body></html>"#;
        let text = html_to_text(html);
        assert!(!text.contains("color:red"), "{text}");
        assert!(!text.contains("var x"), "{text}");
        assert!(!text.contains("<!--"), "{text}");
        assert!(text.contains("Title"), "{text}");
        assert!(text.contains("First line & more."), "{text}");
        assert!(text.contains("Second"), "{text}");
    }

    #[test]
    fn decode_entities_handles_named_decimal_and_hex() {
        assert_eq!(decode_entities("a &amp; b &lt;c&gt; &#65; &#x42; &nbsp; end"), "a & b <c> A B   end");
        assert_eq!(decode_entities("100% &unknown; kept"), "100% &unknown; kept");
        assert_eq!(decode_entities("bare & ampersand"), "bare & ampersand");
    }

    #[test]
    fn bing_rss_yields_titled_hits_unwraps_redirects_and_extracts_pubdate() {
        let xml = r#"<rss><channel><item><title>Rust 1.100</title>
            <link>https://www.bing.com/ck/a?u=a1aHR0cHM6Ly9ibG9nLnJ1c3QtbGFuZy5vcmcvMS4xMDA</link>
            <description>Release &amp; notes</description>
            <pubDate>Sat, 05 Dec 2026 12:00:00 GMT</pubDate></item>
            <item><title>No link</title><description>x</description></item></channel></rss>"#;
        let hits = parse_bing_rss(xml);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].title, "Rust 1.100");
        assert_eq!(hits[0].url, "https://blog.rust-lang.org/1.100");
        assert_eq!(hits[0].snippet, "Release & notes");
        assert_eq!(hits[0].published_at.as_deref(), Some("Sat, 05 Dec 2026 12:00:00 GMT"));
    }

    #[test]
    fn duckduckgo_html_unwraps_redirects() {
        let html = r#"<div class="result"><h2><a rel="nofollow" class="result__a"
            href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fexample.com%2Fpage&amp;rut=abc">Example page</a></h2>
            <a class="result__snippet">A snippet about it.</a></div>"#;
        let hits = parse_duckduckgo_html(html);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].url, "https://example.com/page");
        assert_eq!(hits[0].title, "Example page");
        assert_eq!(hits[0].snippet, "A snippet about it.");
    }

    #[test]
    fn duckduckgo_keeps_document_order_and_does_not_shift_missing_snippets() {
        let html = r#"
            <div class="result"><a href='https://example.com/A' class='result__a'>First</a>
            <span class='result__snippet'>First source</span></div>
            <div class="result"><a class='result__a' href='https://example.com/B'>Second</a></div>
            <div class="result"><a class='result__snippet'>Snippet without a title</a></div>
            <div class="result"><a class='result__a' href='https://example.com/C'>Third</a>
            <a class='result__snippet'>Third <b>source</b></a></div>"#;
        let hits = parse_duckduckgo_html(html);
        assert_eq!(
            hits.iter().map(|hit| (hit.title.as_str(), hit.snippet.as_str())).collect::<Vec<_>>(),
            [("First", "First source"), ("Second", ""), ("Third", "Third source")]
        );
        assert_eq!(
            unwrap_ddg_link("https://example.com/a?uddg=https%3A%2F%2Fexample.net"),
            "https://example.com/a?uddg=https%3A%2F%2Fexample.net"
        );
    }

    #[test]
    fn dedupe_ignores_scheme_www_and_trailing_slash() {
        let hit =
            |url: &str| SearchHit { title: "t".into(), url: url.into(), snippet: String::new(), published_at: None };
        let hits = dedupe(
            vec![hit("https://www.example.com/a/"), hit("http://example.com/a"), hit("https://example.com/b")],
            10,
        );
        assert_eq!(hits.len(), 2, "{hits:?}");
        assert_eq!(hits[1].url, "https://example.com/b");
    }

    #[test]
    fn dedupe_keeps_case_versions_and_sections_but_ignores_tracking() {
        let urls = [
            "https://www.example.com/Guide?v=1&utm_source=feed#setup",
            "https://example.com/Guide?v=1#setup",
            "https://example.com/guide?v=1#setup",
            "https://example.com/Guide?v=2#setup",
            "https://example.com/Guide?v=1#deploy",
            "javascript:alert(0)",
        ];
        let hits = urls
            .into_iter()
            .map(|url| SearchHit { title: "t".into(), url: url.into(), snippet: String::new(), published_at: None })
            .collect();
        let urls: Vec<_> = dedupe(hits, 10).into_iter().map(|hit| hit.url).collect();
        assert_eq!(urls.len(), 4);
        assert!(urls[1].contains("/guide?v=1"));
        assert!(urls[2].contains("v=2"));
        assert!(urls[3].ends_with("#deploy"));
    }

    #[test]
    fn ranking_favors_known_hosts_and_versioned_documentation() {
        let hits: Vec<_> = [
            ("Mirror", "https://documentation.example.net/reference"),
            ("Current docs", "https://docs.example.com/ref"),
            ("Reference for 1.2.3", "https://docs.example.com/1.2.3/ref"),
        ]
        .into_iter()
        .map(|(title, url)| SearchHit {
            title: title.into(),
            url: url.into(),
            snippet: String::new(),
            published_at: None,
        })
        .collect();
        let results = research::Results { hits, ..Default::default() };
        let ranked = ranked_results(&results, "library reference", &["example.com".into()], Some("1.2.3"), None, false);
        assert_eq!(ranked[0].title, "Reference for 1.2.3");
        assert_eq!(ranked[1].title, "Current docs");
    }

    #[test]
    fn dedupe_merges_https_and_richer_snippets_and_normalizes_mobile_hosts() {
        let hits = vec![
            SearchHit {
                title: "Guide".into(),
                url: "http://m.example.com/guide?srsltid=abc123&utm_medium=web".into(),
                snippet: String::new(),
                published_at: None,
            },
            SearchHit {
                title: "Guide".into(),
                url: "https://www.example.com/guide/".into(),
                snippet: "Complete guide with real details.".into(),
                published_at: None,
            },
        ];
        let deduped = dedupe(hits, 10);
        assert_eq!(deduped.len(), 1);
        assert_eq!(deduped[0].url, "https://www.example.com/guide/");
        assert_eq!(deduped[0].snippet, "Complete guide with real details.");
    }

    #[test]
    fn rrf_promotes_cross_query_consensus_and_demotes_spam_farms() {
        let hit = |title: &str, url: &str| SearchHit {
            title: title.into(),
            url: url.into(),
            snippet: "Relevant rust async details".into(),
            published_at: None,
        };
        let results = research::Results {
            ranked_lists: vec![
                research::RankedList {
                    hits: vec![
                        hit("Spam Clone", "https://itecnote.com/tecnote/rust-async"),
                        hit("Consensus Doc", "https://example.org/rust-async"),
                    ],
                    specialist: false,
                    clean_primary: true,
                    engine: "duckduckgo",
                },
                research::RankedList {
                    hits: vec![
                        hit("Single Mention", "https://other.net/post"),
                        hit("Consensus Doc", "https://www.example.org/rust-async/"),
                    ],
                    specialist: true,
                    clean_primary: false,
                    engine: "bing",
                },
            ],
            ..Default::default()
        };
        let ranked = ranked_results(&results, "rust async", &[], None, None, false);
        assert_eq!(ranked[0].title, "Consensus Doc");
        assert_eq!(ranked.last().unwrap().title, "Spam Clone");
    }

    #[test]
    fn ranking_drops_off_topic_poison_noise_when_relevant_results_exist() {
        let hit = |title: &str, url: &str, snippet: &str| SearchHit {
            title: title.into(),
            url: url.into(),
            snippet: snippet.into(),
            published_at: None,
        };
        let results = research::Results {
            ranked_lists: vec![research::RankedList {
                hits: vec![
                    hit("420 Cannabis", "https://420friends.com.br/", "História do 420."),
                    hit("DNA e Genética Molecular", "https://scielo.br/dna-1", "Estudo científico de DNA e genética."),
                    hit(
                        "Estudos Genéticos no Brasil",
                        "https://fiocruz.br/dna-2",
                        "Pesquisa sobre DNA e genética humana.",
                    ),
                    hit("Estrutura do DNA", "https://brasilescola.uol.com.br/dna", "Resumo de genética e DNA."),
                    hit("Sequenciamento de DNA", "https://nature.com/articles/dna-seq", "Advances in DNA genetics."),
                    hit("Genética Médica e DNA", "https://pubmed.ncbi.nlm.nih.gov/123", "Estudo clínico de DNA."),
                ],
                specialist: false,
                clean_primary: true,
                engine: "obscura:duckduckgo",
            }],
            ..Default::default()
        };
        let ranked = ranked_results(&results, "estudos DNA genetica", &[], None, None, false);
        assert_eq!(ranked.len(), 5);
        assert!(!ranked.iter().any(|item| item.title.contains("420")));
    }

    #[test]
    fn percent_decode_handles_utf8() {
        assert_eq!(percent_decode("a%20b%2Fc"), "a b/c");
        assert_eq!(percent_decode("caf%C3%A9"), "café");
        assert_eq!(percent_decode("a+b"), "a b");
    }
}
