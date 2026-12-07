//! Browser search and SPA page rendering via the local Obscura CDP service.
//! Never uses foreground tabs, bounds concurrency with a semaphore, supports
//! DuckDuckGo + Brave + Bing with anti-poisoning validation, and fans out across
//! healthy backends for broader recall and cross-engine consensus.

use std::collections::VecDeque;
use std::time::Duration;

use anyhow::{Context, bail, ensure};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use futures::{SinkExt, StreamExt};
use reqwest::Url;
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio::sync::{Mutex, Semaphore};
use tokio::time::{Instant, timeout, timeout_at};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async, tungstenite::Message};
use tokio_util::sync::CancellationToken;

use super::{Freshness, MAX_DOWNLOAD_BYTES, SearchHit, bounded_line, http_url, rank, unwrap_ddg_link};

const ENDPOINT: &str = "ws://127.0.0.1:9222/devtools/browser";
const CACHE_TTL: Duration = Duration::from_secs(300);
const MAX_CACHED: usize = 64;
const MAX_CONCURRENT_TABS: usize = 4;
const BING_SEARCH_PAGE: &str = "https://www.bing.com/search";
const DDG_SEARCH_PAGE: &str = "https://html.duckduckgo.com/html/";
const BRAVE_SEARCH_PAGE: &str = "https://search.brave.com/search";

const EXTRACT_BING: &str = r#"(() => ({
    complete: document.readyState === 'complete' && location.protocol === 'https:',
    ready: document.readyState !== 'loading' && location.protocol === 'https:',
    status: performance.getEntriesByType('navigation')[0]?.responseStatus,
    limited: /too many requests|unusual traffic|verify you are human/i.test(document.title)
             || !!document.querySelector('form[action*=captcha], #b_captcha'),
    noResults: !!document.querySelector('li.b_no'),
    hits: Array.from(document.querySelectorAll('li.b_algo')).slice(0, 24).map(row => {
        const link = row.querySelector('h2 a');
        return {url: link?.href.slice(0, 3500), title: link?.textContent.slice(0, 240),
            snippet: (row.querySelector('.b_caption p, .b_algoSlug, p')?.textContent ?? '').slice(0, 500)};
    }).filter(hit => hit.url && hit.title)
}))()"#;

const EXTRACT_DDG: &str = r#"(() => ({
    complete: document.readyState === 'complete' && location.protocol === 'https:',
    ready: document.readyState !== 'loading' && location.protocol === 'https:',
    status: performance.getEntriesByType('navigation')[0]?.responseStatus,
    limited: /anomaly|verify|challenge|unusual traffic/i.test(document.title)
             || !!document.querySelector('#challenge-form, .anomaly-modal'),
    noResults: !!document.querySelector('.no-results'),
    hits: Array.from(document.querySelectorAll('.result')).slice(0, 24).map(row => {
        const link = row.querySelector('a.result__a');
        return {url: link?.getAttribute('href')?.slice(0, 3500) ?? '', title: link?.textContent?.slice(0, 240) ?? '',
            snippet: (row.querySelector('.result__snippet')?.textContent ?? '').slice(0, 500)};
    }).filter(hit => hit.url && hit.title)
}))()"#;

const EXTRACT_BRAVE: &str = r#"(() => ({
    complete: document.readyState === 'complete' && location.protocol === 'https:',
    ready: document.readyState !== 'loading' && location.protocol === 'https:',
    status: performance.getEntriesByType('navigation')[0]?.responseStatus,
    limited: /captcha|rate.?limit|too many requests|unusual traffic|verify you are human/i.test(document.title)
             || !!document.querySelector('#captcha, form[action*=captcha], iframe[src*=captcha], .captcha-container'),
    noResults: !!document.querySelector('.no-results, #no-results'),
    hits: Array.from(document.querySelectorAll('#results [data-type="web"], .snippet[data-type="web"]')).slice(0, 24).map(row => {
        const link = row.querySelector('a[href^="http"]');
        const titleEl = row.querySelector('.search-snippet-title, .title');
        const snippetEl = row.querySelector('.snippet-description, .generic-snippet .content, .snippet-content');
        return {
            url: link?.href?.slice(0, 3500) ?? '',
            title: (titleEl?.textContent ?? link?.textContent ?? '').slice(0, 240),
            snippet: (snippetEl?.textContent ?? '').slice(0, 500)
        };
    }).filter(hit => hit.url && hit.title && !hit.url.startsWith('https://search.brave.com/'))
}))()"#;

const EXTRACT_RENDERED_HTML: &str = r#"(() => ({
    complete: document.readyState === 'complete',
    url: location.href,
    textLen: (document.body?.innerText ?? '').trim().length,
    html: (document.documentElement?.outerHTML ?? '').slice(0, 2097152)
}))()"#;

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub(super) enum Backend {
    DuckDuckGo,
    Brave,
    Bing,
}

impl Backend {
    /// DuckDuckGo and Brave first because Bing intermittently serves HTTP-200 off-topic SERPs.
    const ORDER: [Self; 3] = [Self::DuckDuckGo, Self::Brave, Self::Bing];

    pub(super) fn source_tag(self) -> &'static str {
        match self {
            Self::DuckDuckGo => "obscura:duckduckgo",
            Self::Brave => "obscura:brave",
            Self::Bing => "obscura:bing",
        }
    }

    fn search_url(self, query: &str, freshness: Option<Freshness>, locale: Option<&str>, page: usize) -> Url {
        match self {
            Self::Bing => {
                let mut url = Url::parse(BING_SEARCH_PAGE).expect("valid Bing search URL");
                {
                    let mut pairs = url.query_pairs_mut();
                    pairs.append_pair("q", query);
                    if let Some(filter) = freshness.and_then(Freshness::bing_filter) {
                        pairs.append_pair("filters", &filter);
                    }
                    if let Some(mkt) = locale {
                        pairs.append_pair("mkt", mkt);
                        pairs.append_pair("setlang", mkt);
                    }
                    if page > 0 {
                        let first = page * 10 + 1;
                        pairs.append_pair("first", &first.to_string());
                    }
                }
                url
            }
            Self::DuckDuckGo => {
                let mut url = Url::parse(DDG_SEARCH_PAGE).expect("valid DuckDuckGo search URL");
                {
                    let mut pairs = url.query_pairs_mut();
                    pairs.append_pair("q", query);
                    if let Some(df) = freshness.map(Freshness::ddg_df) {
                        pairs.append_pair("df", df);
                    }
                    if let Some(kl) = locale.and_then(locale_to_ddg_kl) {
                        pairs.append_pair("kl", kl);
                    }
                }
                url
            }
            Self::Brave => {
                let mut url = Url::parse(BRAVE_SEARCH_PAGE).expect("valid Brave search URL");
                {
                    let mut pairs = url.query_pairs_mut();
                    pairs.append_pair("q", query);
                    pairs.append_pair("source", "web");
                    if let Some(tf) = freshness.map(Freshness::brave_tf) {
                        pairs.append_pair("tf", tf);
                    }
                    if let Some((country, lang)) = locale.and_then(locale_to_brave) {
                        pairs.append_pair("country", country);
                        pairs.append_pair("search_lang", lang);
                    }
                    if page > 0 {
                        pairs.append_pair("offset", &page.to_string());
                    }
                }
                url
            }
        }
    }

    fn supports_url_pagination(self) -> bool {
        matches!(self, Self::Brave | Self::Bing)
    }

    fn extract_script(self) -> &'static str {
        match self {
            Self::Bing => EXTRACT_BING,
            Self::DuckDuckGo => EXTRACT_DDG,
            Self::Brave => EXTRACT_BRAVE,
        }
    }
}

pub(super) fn locale_to_ddg_kl(locale: &str) -> Option<&'static str> {
    match locale.to_ascii_lowercase().as_str() {
        "pt-br" | "br" => Some("br-pt"),
        "pt-pt" | "pt" => Some("pt-pt"),
        "en-us" | "us" => Some("us-en"),
        "en-gb" | "uk" | "gb" => Some("uk-en"),
        "es-es" | "es" => Some("es-es"),
        "es-mx" | "mx" => Some("mx-es"),
        "fr-fr" | "fr" => Some("fr-fr"),
        "de-de" | "de" => Some("de-de"),
        _ => None,
    }
}

fn locale_to_brave(locale: &str) -> Option<(&'static str, &'static str)> {
    match locale.to_ascii_lowercase().as_str() {
        "pt-br" | "br" => Some(("br", "pt-br")),
        "pt-pt" | "pt" => Some(("pt", "pt-pt")),
        "en-us" | "us" => Some(("us", "en")),
        "en-gb" | "uk" | "gb" => Some(("gb", "en")),
        "es-es" | "es" => Some(("es", "es")),
        "es-mx" | "mx" => Some(("mx", "es")),
        "fr-fr" | "fr" => Some(("fr", "fr")),
        "de-de" | "de" => Some(("de", "de")),
        _ => None,
    }
}

type ObscuraCacheKey = (Backend, String, Option<Freshness>, Option<String>);
type ObscuraCacheEntry = (ObscuraCacheKey, Instant, Vec<SearchHit>);

#[derive(Default)]
struct BrowserState {
    cache: VecDeque<ObscuraCacheEntry>,
    unavailable_until: Option<Instant>,
    bing_cooldown_until: Option<Instant>,
    ddg_cooldown_until: Option<Instant>,
    brave_cooldown_until: Option<Instant>,
}

impl BrowserState {
    fn cooldown_for(&self, backend: Backend) -> Option<Instant> {
        match backend {
            Backend::Bing => self.bing_cooldown_until,
            Backend::DuckDuckGo => self.ddg_cooldown_until,
            Backend::Brave => self.brave_cooldown_until,
        }
    }

    fn set_cooldown(&mut self, backend: Backend, until: Instant) {
        match backend {
            Backend::Bing => self.bing_cooldown_until = Some(until),
            Backend::DuckDuckGo => self.ddg_cooldown_until = Some(until),
            Backend::Brave => self.brave_cooldown_until = Some(until),
        }
    }

    fn get_cached(&mut self, key: &ObscuraCacheKey) -> Option<Vec<SearchHit>> {
        let now = Instant::now();
        self.cache.retain(|(_, saved, _)| now.duration_since(*saved) < CACHE_TTL);
        self.cache.iter().find(|(k, _, _)| k == key).map(|(_, _, hits)| hits.clone())
    }

    fn put_cached(&mut self, key: ObscuraCacheKey, hits: Vec<SearchHit>) {
        self.cache.retain(|(existing, _, _)| existing != &key);
        if self.cache.len() >= MAX_CACHED {
            self.cache.pop_front();
        }
        self.cache.push_back((key, Instant::now(), hits));
    }
}

static BROWSER_STATE: Mutex<BrowserState> = Mutex::const_new(BrowserState {
    cache: VecDeque::new(),
    unavailable_until: None,
    bing_cooldown_until: None,
    ddg_cooldown_until: None,
    brave_cooldown_until: None,
});
static BROWSER_SLOTS: Semaphore = Semaphore::const_new(MAX_CONCURRENT_TABS);

async fn connect_cdp(cancel: &CancellationToken) -> anyhow::Result<Option<Cdp>> {
    {
        let state = BROWSER_STATE.lock().await;
        if state.unavailable_until.is_some_and(|until| Instant::now() < until) {
            return Ok(None);
        }
    }
    let connect = timeout(Duration::from_millis(350), connect_async(ENDPOINT));
    let Ok(Ok((socket, _))) = cancel.run_until_cancelled(connect).await.context("Search cancelled")? else {
        let mut state = BROWSER_STATE.lock().await;
        state.unavailable_until = Some(Instant::now() + Duration::from_secs(5));
        return Ok(None);
    };
    Ok(Some(Cdp { socket, id: 0, restricted: false }))
}

enum BackendOutcome {
    Unavailable,
    Restricted,
    Poisoned,
    Hits(Vec<SearchHit>),
    Failed(anyhow::Error),
}

async fn query_backend(
    backend: Backend,
    query: &str,
    freshness: Option<Freshness>,
    locale: Option<&str>,
    want_count: usize,
    deadline: Instant,
    cancel: &CancellationToken,
) -> anyhow::Result<BackendOutcome> {
    let cache_key = (backend, query.to_owned(), freshness, locale.map(str::to_owned));
    {
        let mut state = BROWSER_STATE.lock().await;
        if let Some(hits) = state.get_cached(&cache_key) {
            return Ok(BackendOutcome::Hits(hits));
        }
        let now = Instant::now();
        if state.unavailable_until.is_some_and(|until| now < until) {
            return Ok(BackendOutcome::Unavailable);
        }
        if state.cooldown_for(backend).is_some_and(|until| now < until) {
            return Ok(BackendOutcome::Restricted);
        }
    }

    let Ok(permit_res) =
        cancel.run_until_cancelled(timeout_at(deadline, BROWSER_SLOTS.acquire())).await.context("Search cancelled")?
    else {
        return Ok(BackendOutcome::Failed(anyhow::anyhow!("Browser search deadline reached")));
    };
    let _permit = permit_res.context("Browser concurrency pool closed")?;

    let Some(mut cdp) = connect_cdp(cancel).await? else {
        return Ok(BackendOutcome::Unavailable);
    };

    let mut collected = Vec::new();
    let max_pages = if want_count > 15 && backend.supports_url_pagination() { 2 } else { 1 };
    for page in 0..max_pages {
        if Instant::now() >= deadline {
            break;
        }
        cdp.restricted = false;
        let target_result = cancel
            .run_until_cancelled(timeout_at(
                deadline,
                cdp.call("Target.createTarget", json!({"url":"about:blank", "background":true}), None),
            ))
            .await;
        let target = match target_result {
            None => bail!("Search cancelled"),
            Some(Err(_)) => return Ok(BackendOutcome::Failed(anyhow::anyhow!("Obscura search timed out"))),
            Some(Ok(Err(error))) => return Ok(BackendOutcome::Failed(error)),
            Some(Ok(Ok(value))) => match value["targetId"].as_str() {
                Some(id) => id.to_owned(),
                None => return Ok(BackendOutcome::Failed(anyhow::anyhow!("Obscura did not return a target ID"))),
            },
        };
        let url = backend.search_url(query, freshness, locale, page);
        let tab_deadline = deadline.min(Instant::now() + Duration::from_secs(6));
        let result = cancel
            .run_until_cancelled(timeout_at(tab_deadline, read_search_page(&mut cdp, &target, &url, backend)))
            .await;
        let _ = timeout(Duration::from_millis(400), cdp.call("Target.closeTarget", json!({"targetId": target}), None))
            .await;

        if cdp.restricted {
            let mut state = BROWSER_STATE.lock().await;
            state.set_cooldown(backend, Instant::now() + Duration::from_secs(60));
            return Ok(if collected.is_empty() { BackendOutcome::Restricted } else { BackendOutcome::Hits(collected) });
        }
        match result {
            None => bail!("Search cancelled"),
            Some(Ok(Ok(hits))) => {
                if hits.is_empty() {
                    break;
                }
                if page == 0 && !rank::serp_is_relevant(&hits, query) {
                    let mut state = BROWSER_STATE.lock().await;
                    state.set_cooldown(backend, Instant::now() + Duration::from_secs(45));
                    return Ok(BackendOutcome::Poisoned);
                }
                collected.extend(hits);
                if collected.len() >= want_count {
                    break;
                }
            }
            Some(Ok(Err(error))) => {
                if collected.is_empty() {
                    return Ok(BackendOutcome::Failed(error));
                }
                break;
            }
            Some(Err(_)) => {
                if collected.is_empty() {
                    return Ok(BackendOutcome::Failed(anyhow::anyhow!("Obscura search timed out")));
                }
                break;
            }
        }
    }

    if !collected.is_empty() {
        let mut state = BROWSER_STATE.lock().await;
        state.put_cached(cache_key, collected.clone());
    }
    Ok(BackendOutcome::Hits(collected))
}

/// Search via local Obscura browser.
/// - Returns `Ok(None)` when Obscura is not running locally.
/// - When `fanout` is `true`, runs up to 2 healthy backends concurrently for higher recall and
///   cross-engine consensus, returning separate `(source_tag, hits)` ranked lists.
pub(super) async fn search_multi(
    query: &str,
    freshness: Option<Freshness>,
    locale: Option<&str>,
    want_count: usize,
    fanout: bool,
    deadline: Instant,
    cancel: &CancellationToken,
) -> anyhow::Result<Option<Vec<(&'static str, Vec<SearchHit>)>>> {
    let available_backends: Vec<Backend> = {
        let state = BROWSER_STATE.lock().await;
        let now = Instant::now();
        if state.unavailable_until.is_some_and(|until| now < until) {
            return Ok(None);
        }
        Backend::ORDER
            .into_iter()
            .filter(|backend| state.cooldown_for(*backend).is_none_or(|until| now >= until))
            .collect()
    };
    ensure!(!available_backends.is_empty(), "Browser search backends are cooling down after rate limits");

    let mut lists: Vec<(&'static str, Vec<SearchHit>)> = Vec::new();
    let mut restricted_any = false;
    let mut poisoned_any = false;
    let mut last_error: Option<anyhow::Error> = None;

    if fanout && available_backends.len() >= 2 {
        let first = available_backends[0];
        let second = available_backends[1];
        let (r1, r2) = tokio::join!(
            query_backend(first, query, freshness, locale, want_count, deadline, cancel),
            query_backend(second, query, freshness, locale, want_count, deadline, cancel),
        );
        let mut unavailable = false;
        for (backend, outcome) in [(first, r1?), (second, r2?)] {
            match outcome {
                BackendOutcome::Unavailable => unavailable = true,
                BackendOutcome::Restricted => restricted_any = true,
                BackendOutcome::Poisoned => poisoned_any = true,
                BackendOutcome::Hits(hits) if !hits.is_empty() => lists.push((backend.source_tag(), hits)),
                BackendOutcome::Hits(_) => {}
                BackendOutcome::Failed(err) => last_error = Some(err),
            }
        }
        if unavailable && lists.is_empty() {
            return Ok(None);
        }
        // If one or both primary fanout backends failed/restricted/poisoned and we have a 3rd backend, try it.
        if lists.is_empty() && available_backends.len() >= 3 && Instant::now() < deadline {
            let third = available_backends[2];
            match query_backend(third, query, freshness, locale, want_count, deadline, cancel).await? {
                BackendOutcome::Unavailable => return Ok(None),
                BackendOutcome::Restricted => restricted_any = true,
                BackendOutcome::Poisoned => poisoned_any = true,
                BackendOutcome::Hits(hits) if !hits.is_empty() => lists.push((third.source_tag(), hits)),
                BackendOutcome::Hits(_) => {}
                BackendOutcome::Failed(err) => last_error = Some(err),
            }
        }
    } else {
        for backend in available_backends {
            if Instant::now() >= deadline {
                break;
            }
            match query_backend(backend, query, freshness, locale, want_count, deadline, cancel).await? {
                BackendOutcome::Unavailable => return Ok(None),
                BackendOutcome::Restricted => {
                    restricted_any = true;
                    continue;
                }
                BackendOutcome::Poisoned => {
                    poisoned_any = true;
                    continue;
                }
                BackendOutcome::Hits(hits) if !hits.is_empty() => {
                    lists.push((backend.source_tag(), hits));
                    break;
                }
                BackendOutcome::Hits(_) => continue,
                BackendOutcome::Failed(err) => last_error = Some(err),
            }
        }
    }

    if !lists.is_empty() {
        return Ok(Some(lists));
    }
    if poisoned_any {
        bail!("Search engine returned off-topic results; falling back");
    }
    if restricted_any {
        bail!("Search engine limited browser access; falling back");
    }
    if let Some(error) = last_error {
        return Err(error);
    }
    Ok(Some(Vec::new()))
}

/// Render a page in a background Obscura tab and return `(final_url, html)`.
/// Returns `Ok(None)` when Obscura is not running locally.
pub(super) async fn render_html(
    url: &Url,
    deadline: Instant,
    cancel: &CancellationToken,
) -> anyhow::Result<Option<(Url, String)>> {
    let _permit = cancel
        .run_until_cancelled(timeout_at(deadline, BROWSER_SLOTS.acquire()))
        .await
        .context("Page render cancelled")?
        .context("Page render deadline reached")?
        .context("Browser concurrency pool closed")?;

    let Some(mut cdp) = connect_cdp(cancel).await? else {
        return Ok(None);
    };
    let target = cancel
        .run_until_cancelled(timeout_at(
            deadline,
            cdp.call("Target.createTarget", json!({"url":"about:blank", "background":true}), None),
        ))
        .await
        .context("Page render cancelled")?
        .context("Page render timed out")??;
    let target = target["targetId"].as_str().context("Obscura did not return a target ID")?.to_owned();
    let tab_deadline = deadline.min(Instant::now() + Duration::from_secs(7));
    let rendered =
        cancel.run_until_cancelled(timeout_at(tab_deadline, read_rendered_page(&mut cdp, &target, url))).await;
    let _ =
        timeout(Duration::from_millis(400), cdp.call("Target.closeTarget", json!({"targetId": target}), None)).await;
    let (final_url, html) = rendered.context("Page render cancelled")?.context("Obscura page render timed out")??;
    Ok(Some((final_url, html)))
}

struct Cdp {
    socket: WebSocketStream<MaybeTlsStream<TcpStream>>,
    id: u32,
    restricted: bool,
}

impl Cdp {
    async fn call(&mut self, method: &str, params: Value, session: Option<&str>) -> anyhow::Result<Value> {
        self.id += 1;
        let id = self.id;
        let mut request = json!({"id": id, "method": method, "params": params});
        if let Some(session) = session {
            request["sessionId"] = json!(session);
        }
        self.socket.send(Message::Text(request.to_string().into())).await?;
        while let Some(message) = self.socket.next().await {
            let Message::Text(message) = message? else { continue };
            let message: Value = serde_json::from_str(&message)?;
            if message["method"] == "Network.responseReceived"
                && message["params"]["type"] == "Document"
                && matches!(message["params"]["response"]["status"].as_u64(), Some(403 | 429))
            {
                self.restricted = true;
            }
            if message["id"].as_u64() == Some(u64::from(id)) {
                ensure!(message["error"].is_null(), "Obscura CDP {method} failed");
                return Ok(message["result"].clone());
            }
        }
        bail!("Obscura closed its CDP connection")
    }
}

async fn read_search_page(cdp: &mut Cdp, target: &str, url: &Url, backend: Backend) -> anyhow::Result<Vec<SearchHit>> {
    let attached = cdp.call("Target.attachToTarget", json!({"targetId":target,"flatten":true}), None).await?;
    let session = attached["sessionId"].as_str().context("Obscura did not attach to the search page")?;
    cdp.call("Network.enable", json!({}), Some(session)).await?;
    let navigation = cdp.call("Page.navigate", json!({"url":url.as_str()}), Some(session)).await?;
    ensure!(navigation["errorText"].is_null(), "Obscura could not open the search page");
    let script = backend.extract_script();
    let mut completed_at: Option<Instant> = None;
    let mut best_hits: Vec<SearchHit> = Vec::new();
    let mut stable_polls: u8 = 0;

    for attempt in 0..24 {
        let response =
            cdp.call("Runtime.evaluate", json!({"expression":script,"returnByValue":true}), Some(session)).await?;
        let page = &response["result"]["value"];
        if page["limited"] == true || matches!(page["status"].as_u64(), Some(403 | 429)) || cdp.restricted {
            cdp.restricted = true;
            break;
        }
        let hits: Vec<SearchHit> =
            page["hits"].as_array().into_iter().flatten().filter_map(|record| hit(record, backend)).collect();
        if hits.len() > best_hits.len() {
            best_hits = hits;
            stable_polls = 0;
        } else if !best_hits.is_empty() {
            stable_polls = stable_polls.saturating_add(1);
        }

        // Wait for full page completion (or stabilized >= 6 hits) so we don't return a half-rendered SERP.
        if !best_hits.is_empty() && (page["complete"] == true || (best_hits.len() >= 6 && stable_polls >= 2)) {
            return Ok(best_hits);
        }
        if page["complete"] == true {
            if page["noResults"] == true {
                return Ok(Vec::new());
            }
            let first_complete = *completed_at.get_or_insert_with(Instant::now);
            if first_complete.elapsed() >= Duration::from_millis(1200) {
                return Ok(best_hits);
            }
        }
        let sleep_ms = if attempt < 4 { 150 } else { 250 };
        tokio::time::sleep(Duration::from_millis(sleep_ms)).await;
    }
    Ok(best_hits)
}

async fn read_rendered_page(cdp: &mut Cdp, target: &str, url: &Url) -> anyhow::Result<(Url, String)> {
    let attached = cdp.call("Target.attachToTarget", json!({"targetId":target,"flatten":true}), None).await?;
    let session = attached["sessionId"].as_str().context("Obscura did not attach to the target page")?;
    let navigation = cdp.call("Page.navigate", json!({"url":url.as_str()}), Some(session)).await?;
    ensure!(navigation["errorText"].is_null(), "Obscura could not navigate to {url}");
    let mut completed_at: Option<Instant> = None;
    let mut last: Option<(Url, String)> = None;
    let mut last_text_len: u64 = 0;
    let mut stable_polls: u8 = 0;

    for attempt in 0..24 {
        let response = cdp
            .call("Runtime.evaluate", json!({"expression":EXTRACT_RENDERED_HTML,"returnByValue":true}), Some(session))
            .await?;
        let page = &response["result"]["value"];
        let final_url = page["url"].as_str().and_then(http_url).unwrap_or_else(|| url.clone());
        let html = page["html"].as_str().unwrap_or_default();
        let text_len = page["textLen"].as_u64().unwrap_or(0);
        if !html.is_empty() && html.len() <= MAX_DOWNLOAD_BYTES {
            last = Some((final_url.clone(), html.to_owned()));
        }
        if text_len == last_text_len && text_len > 0 {
            stable_polls = stable_polls.saturating_add(1);
        } else {
            last_text_len = text_len;
            stable_polls = 0;
        }
        if page["complete"] == true {
            if text_len >= 400 || (text_len >= 160 && stable_polls >= 2) {
                return Ok((final_url, html.to_owned()));
            }
            let first_complete = *completed_at.get_or_insert_with(Instant::now);
            if first_complete.elapsed() >= Duration::from_millis(1600) {
                break;
            }
        }
        let sleep_ms = if attempt < 4 { 150 } else { 250 };
        tokio::time::sleep(Duration::from_millis(sleep_ms)).await;
    }
    last.context("Obscura rendered an empty page")
}

pub(super) fn unwrap_bing_redirect(raw_url: &str) -> Option<Url> {
    let mut url = http_url(raw_url)?;
    if url.host_str().is_some_and(|host| host == "www.bing.com" || host == "bing.com") && url.path() == "/ck/a" {
        let encoded = url.query_pairs().find_map(|(name, value)| (name == "u").then_some(value))?;
        let decoded = URL_SAFE_NO_PAD.decode(encoded.strip_prefix("a1")?.trim_end_matches('=')).ok()?;
        url = http_url(std::str::from_utf8(&decoded).ok()?)?;
    }
    Some(url)
}

fn hit(record: &Value, backend: Backend) -> Option<SearchHit> {
    let raw_url = record["url"].as_str()?;
    let unwrapped = match backend {
        Backend::Bing | Backend::Brave => raw_url.to_owned(),
        Backend::DuckDuckGo => unwrap_ddg_link(raw_url),
    };
    let url = unwrap_bing_redirect(&unwrapped)?;
    let title = bounded_line(record["title"].as_str()?, 160);
    let snippet = bounded_line(record["snippet"].as_str().unwrap_or_default(), 340);
    (!title.is_empty()).then(|| SearchHit { title, url: url.to_string(), snippet, published_at: None })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[ignore = "opt-in smoke test: requires local Obscura and public web access"]
    async fn obscura_web_search_runs_in_a_background_tab() {
        use pi_agent::AgentTool;
        let browser = super::super::WebSearchTool::new();
        let started = Instant::now();
        let result = browser
            .execute(
                "obscura-smoke",
                json!({"query":"Rust programming language documentation", "depth":"standard", "max_results":3}),
                CancellationToken::new(),
                std::sync::Arc::new(|_| {}),
            )
            .await
            .unwrap();
        let details = result.details.unwrap();
        assert_eq!(details["engine"], "obscura");
        assert!(details["resultCount"].as_u64().unwrap_or(0) > 0);
        eprintln!("Obscura returned {} results in {:.2}s", details["resultCount"], started.elapsed().as_secs_f64());
    }

    #[test]
    fn unwraps_bing_results_without_following_tracking_redirects() {
        let record = json!({"url":"https://www.bing.com/ck/a?u=a1aHR0cHM6Ly9ydXN0LWxhbmcub3JnLw", "title":"Rust"});
        assert_eq!(hit(&record, Backend::Bing).unwrap().url, "https://rust-lang.org/");
        assert!(hit(&json!({"url":"file:///etc/passwd", "title":"invalid"}), Backend::Bing).is_none());
    }

    #[test]
    fn unwraps_duckduckgo_results_and_adds_freshness_and_locale_parameters() {
        let record = json!({
            "url": "//duckduckgo.com/l/?uddg=https%3A%2F%2Fdocs.rs%2Ftokio",
            "title": "Tokio Docs",
            "snippet": "Async runtime"
        });
        assert_eq!(hit(&record, Backend::DuckDuckGo).unwrap().url, "https://docs.rs/tokio");
        assert!(Backend::Bing.search_url("rust", Some(Freshness::Week), Some("pt-BR"), 0).as_str().contains("ez2"));
        assert!(
            Backend::Bing.search_url("rust", Some(Freshness::Week), Some("pt-BR"), 0).as_str().contains("mkt=pt-BR")
        );
        assert!(Backend::Bing.search_url("rust", Some(Freshness::Year), None, 1).as_str().contains("first=11"));
        assert!(
            Backend::DuckDuckGo.search_url("rust", Some(Freshness::Month), Some("pt-BR"), 0).as_str().contains("df=m")
        );
        assert!(Backend::DuckDuckGo.search_url("rust", None, Some("pt-BR"), 0).as_str().contains("kl=br-pt"));
        let brave_url = Backend::Brave.search_url("dna", Some(Freshness::Year), Some("pt-BR"), 1);
        assert!(brave_url.as_str().contains("tf=py"));
        assert!(brave_url.as_str().contains("country=br"));
        assert!(brave_url.as_str().contains("offset=1"));
    }
}
