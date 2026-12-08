//! HTTP client setup, search cache, and bounded curl fallback for native web tools.

use std::collections::VecDeque;
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, bail, ensure};
use serde::Deserialize;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::sync::Mutex;
use tokio::time::Instant as Deadline;
use tokio_util::sync::CancellationToken;

use super::{SearchHit, check_aborted};

pub(super) const MAX_DOWNLOAD_BYTES: usize = 2 * 1024 * 1024;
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
pub(super) const BROWSER_UA: &str =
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

pub(super) fn client(timeout: Duration) -> reqwest::Client {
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
        .unwrap_or_else(|_| pi_ai::http::shared_client())
}

pub(super) async fn send(
    request: reqwest::RequestBuilder,
    cancel: &CancellationToken,
) -> anyhow::Result<reqwest::Response> {
    tokio::select! {
        biased;
        () = cancel.cancelled() => bail!("Operation aborted"),
        result = request.send() => Ok(result?),
    }
}

pub(super) async fn response_bytes(
    mut response: reqwest::Response,
    cancel: &CancellationToken,
) -> anyhow::Result<Vec<u8>> {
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

pub(super) async fn response_text(response: reqwest::Response, cancel: &CancellationToken) -> anyhow::Result<String> {
    let bytes = response_bytes(response, cancel).await?;
    Ok(decode_web_text(&bytes))
}

pub(super) fn decode_web_text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes)).into_owned()
}

pub(super) async fn read_curl_pipe(pipe: impl AsyncRead + Unpin, limit: usize) -> anyhow::Result<Vec<u8>> {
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
pub(super) async fn curl_fetch(request: CurlRequest<'_>) -> anyhow::Result<String> {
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

pub(super) struct CurlRequest<'a> {
    pub(super) url: &'a str,
    pub(super) form: Option<String>,
    pub(super) referer: Option<&'a str>,
    pub(super) timeout: Duration,
    pub(super) cancel: &'a CancellationToken,
}
