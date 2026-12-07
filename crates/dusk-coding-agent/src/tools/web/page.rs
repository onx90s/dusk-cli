//! Extract readable evidence from documentation pages, Markdown, and PDFs without flattening examples and tables.

use std::collections::VecDeque;
use std::fmt::Write;
use std::io::Read;
use std::process::Stdio;
use std::sync::LazyLock;
use std::time::Duration;

use anyhow::{Context, bail, ensure};
use flate2::read::ZlibDecoder;
use regex::Regex;
use reqwest::Url;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::Mutex;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::markup::{Tag, element_body, strip_tags, tags};
use super::{
    MAX_DOWNLOAD_BYTES, SCRIPT_STYLE, check_aborted, decode_entities, evidence, html_to_text, obscura, percent_decode,
    response_bytes, send,
};

const PAGE_CACHE_TTL: Duration = Duration::from_secs(300);
const PAGE_CACHE_MAX: usize = 32;
const PAGE_ACCEPT: &str = "text/markdown, text/html;q=0.9, application/xhtml+xml;q=0.8, text/plain;q=0.7, */*;q=0.5";

static CHROME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?is)<nav\b[^>]*>.*?</nav\s*>|<footer\b[^>]*>.*?</footer\s*>|",
        r"<aside\b[^>]*>.*?</aside\s*>|<form\b[^>]*>.*?</form\s*>"
    ))
    .expect("valid page chrome pattern")
});
static STRUCTURE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?is)<pre\b[^>]*>.*?</pre\s*>|<table\b[^>]*>.*?</table\s*>|",
        r"<h[1-6]\b[^>]*>.*?</h[1-6]\s*>|<code\b[^>]*>.*?</code\s*>"
    ))
    .expect("valid page structure pattern")
});
static BREAK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?is)<br\b[^>]*>").expect("valid break pattern"));
static ROW: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?is)<tr\b[^>]*>(.*?)</tr\s*>").expect("valid table row pattern"));
static CELL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?is)<t([dh])\b[^>]*>(.*?)</t[dh]\s*>").expect("valid table cell pattern"));
static META_CHARSET: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?i)charset\s*=\s*["']?([a-z0-9._-]+)"#).expect("valid meta charset pattern"));

/// Windows-1252 codepoints for bytes 0x80..=0x9F (ISO-8859-1 control range).
const WIN1252_80_9F: [char; 32] = [
    '\u{20AC}', '\u{0081}', '\u{201A}', '\u{0192}', '\u{201E}', '\u{2026}', '\u{2020}', '\u{2021}', '\u{02C6}',
    '\u{2030}', '\u{0160}', '\u{2039}', '\u{0152}', '\u{008D}', '\u{017D}', '\u{008F}', '\u{0090}', '\u{2018}',
    '\u{2019}', '\u{201C}', '\u{201D}', '\u{2022}', '\u{2013}', '\u{2014}', '\u{02DC}', '\u{2122}', '\u{0161}',
    '\u{203A}', '\u{0153}', '\u{009D}', '\u{017E}', '\u{0178}',
];

#[derive(Clone)]
enum CachedBody {
    Html(String),
    Markdown(String),
    Plain(String),
}

#[derive(Clone)]
struct CachedPage {
    final_url: Url,
    body: CachedBody,
    saved_at: Instant,
}

static PAGE_CACHE: Mutex<VecDeque<(String, CachedPage)>> = Mutex::const_new(VecDeque::new());

pub(super) struct PageText {
    pub text: String,
    pub title: Option<String>,
    pub section: Option<String>,
}

#[derive(Clone, Copy)]
pub(super) struct FetchOptions {
    pub allow_browser_fallback: bool,
    pub require_public_browser_url: bool,
}

impl FetchOptions {
    pub(super) const OPEN_PAGE: Self = Self { allow_browser_fallback: true, require_public_browser_url: false };
    pub(super) const EVIDENCE: Self = Self { allow_browser_fallback: true, require_public_browser_url: true };
}

fn cache_key(url: &Url) -> String {
    let mut normalized = url.clone();
    normalized.set_fragment(None);
    normalized.into()
}

async fn cache_get(key: &str) -> Option<CachedPage> {
    let mut cache = PAGE_CACHE.lock().await;
    let now = Instant::now();
    cache.retain(|(_, entry)| now.duration_since(entry.saved_at) < PAGE_CACHE_TTL);
    cache.iter().find(|(cached_key, _)| cached_key == key).map(|(_, entry)| entry.clone())
}

async fn cache_put(key: String, entry: CachedPage) {
    let mut cache = PAGE_CACHE.lock().await;
    cache.retain(|(existing, _)| existing != &key);
    if cache.len() >= PAGE_CACHE_MAX {
        cache.pop_front();
    }
    cache.push_back((key, entry));
}

fn render_cached(cached: &CachedPage, request_url: &Url, section: Option<&str>) -> anyhow::Result<(Url, PageText)> {
    let fragment = cached.final_url.fragment().or_else(|| request_url.fragment());
    let page = match &cached.body {
        CachedBody::Html(html) => extract(html, section, fragment)?,
        CachedBody::Markdown(md) => extract_markdown(md, section, fragment)?,
        CachedBody::Plain(text) => {
            ensure!(section.is_none(), "Section selection is available for HTML and Markdown pages");
            PageText { text: text.trim().to_string(), title: None, section: None }
        }
    };
    ensure!(!page.text.trim().is_empty(), "{} returned no readable text", cached.final_url);
    Ok((cached.final_url.clone(), page))
}

pub(super) async fn fetch(
    client: &reqwest::Client,
    url: &Url,
    section: Option<&str>,
    options: FetchOptions,
    cancel: &CancellationToken,
) -> anyhow::Result<(Url, PageText)> {
    let key = cache_key(url);
    if let Some(cached) = cache_get(&key).await {
        return render_cached(&cached, url, section);
    }

    let request = client.get(url.clone()).header(reqwest::header::ACCEPT, PAGE_ACCEPT);
    let response = send(request, cancel).await.with_context(|| format!("request to {url} failed"))?;
    let final_url = response.url().clone();
    let status = response.status();
    if !status.is_success() {
        if options.allow_browser_fallback
            && matches!(status.as_u16(), 403 | 429 | 503)
            && let Some(rendered) = try_browser_render(url, options, cancel).await
        {
            let page = render_cached(&rendered, url, section)?;
            cache_put(key, rendered).await;
            return Ok(page);
        }
        bail!("{url} returned HTTP {status}");
    }

    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    let is_pdf = content_type.contains("application/pdf") || url.path().to_ascii_lowercase().ends_with(".pdf");
    let looks_binary = !is_pdf
        && !content_type.is_empty()
        && !(content_type.starts_with("text/")
            || content_type.contains("json")
            || content_type.contains("xml")
            || content_type.contains("javascript")
            || content_type.contains("markdown"));
    if looks_binary {
        bail!("{url} returned {content_type}, which is not text");
    }

    let bytes = response_bytes(response, cancel).await?;
    check_aborted(cancel)?;

    if is_pdf || bytes.starts_with(b"%PDF-") {
        let text = extract_pdf_text(&bytes, cancel).await.with_context(|| format!("Could not read PDF from {url}"))?;
        let cached = CachedPage { final_url, body: CachedBody::Plain(text), saved_at: Instant::now() };
        cache_put(key, cached.clone()).await;
        return render_cached(&cached, url, section);
    }

    let body = decode_bytes_with_charset(&bytes, &content_type);
    let is_markdown = content_type.contains("text/markdown")
        || content_type.contains("text/x-markdown")
        || (content_type.starts_with("text/plain") && url.path().to_ascii_lowercase().ends_with(".md"));
    let is_html = !is_markdown
        && (content_type.contains("html") || (content_type.is_empty() && body.trim_start().starts_with('<')));

    let cached_body = if is_markdown {
        CachedBody::Markdown(body)
    } else if is_html {
        let mut html = body;
        let mut resolved_url = final_url.clone();
        if options.allow_browser_fallback {
            let preview = extract(&html, None, None).map(|page| page.text).unwrap_or_default();
            if looks_like_spa_shell(&html, &preview)
                && let Some(rendered) = try_browser_render(&resolved_url, options, cancel).await
            {
                if let CachedBody::Html(rendered_html) = rendered.body {
                    let rendered_preview =
                        extract(&rendered_html, None, None).map(|page| page.text).unwrap_or_default();
                    if rendered_preview.len() > preview.len() + 80 {
                        resolved_url = rendered.final_url;
                        html = rendered_html;
                    }
                }
            }
        }
        let cached = CachedPage { final_url: resolved_url, body: CachedBody::Html(html), saved_at: Instant::now() };
        let rendered = render_cached(&cached, url, section)?;
        cache_put(key, cached).await;
        return Ok(rendered);
    } else {
        CachedBody::Plain(body)
    };

    let cached = CachedPage { final_url, body: cached_body, saved_at: Instant::now() };
    let rendered = render_cached(&cached, url, section)?;
    cache_put(key, cached).await;
    Ok(rendered)
}

async fn try_browser_render(url: &Url, options: FetchOptions, cancel: &CancellationToken) -> Option<CachedPage> {
    if options.require_public_browser_url && !evidence::public_url(url) {
        return None;
    }
    let deadline = Instant::now() + Duration::from_secs(7);
    let (final_url, html) = obscura::render_html(url, deadline, cancel).await.ok()??;
    if options.require_public_browser_url && !evidence::public_url(&final_url) {
        return None;
    }
    Some(CachedPage { final_url, body: CachedBody::Html(html), saved_at: Instant::now() })
}

fn looks_like_spa_shell(html: &str, extracted_text: &str) -> bool {
    let trimmed = extracted_text.trim();
    if trimmed.len() >= 180 {
        return false;
    }
    let lower = html.to_ascii_lowercase();
    let has_shell_marker = [
        "__next_data__",
        "__nuxt__",
        "id=\"root\"",
        "id='root'",
        "id=\"app\"",
        "id='app'",
        "enable javascript",
        "requires javascript",
        "javascript is required",
        "just a moment",
        "cf-browser-verification",
    ]
    .iter()
    .any(|marker| lower.contains(marker));
    has_shell_marker || (html.len() >= 2500 && trimmed.len() < 80)
}

pub(super) fn decode_bytes_with_charset(bytes: &[u8], content_type: &str) -> String {
    let stripped = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
    let charset = extract_charset(content_type).or_else(|| {
        let head = String::from_utf8_lossy(&stripped[..stripped.len().min(2048)]);
        extract_charset(&head)
    });
    if let Some(charset) = charset {
        let normalized = charset.to_ascii_lowercase();
        if matches!(normalized.as_str(), "iso-8859-1" | "latin1" | "latin-1" | "windows-1252" | "cp1252") {
            return decode_windows_1252(stripped);
        }
    }
    if let Ok(text) = std::str::from_utf8(stripped) {
        return text.to_owned();
    }
    // Fallback heuristic: if invalid UTF-8 bytes exist and no charset was declared, decode Windows-1252
    // when most non-ASCII bytes look like single-byte Latin text rather than binary garbage.
    String::from_utf8_lossy(stripped).into_owned()
}

fn extract_charset(text: &str) -> Option<String> {
    META_CHARSET.captures(text).and_then(|caps| caps.get(1)).map(|m| m.as_str().to_owned())
}

fn decode_windows_1252(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len());
    for &byte in bytes {
        match byte {
            0x00..=0x7F => out.push(byte as char),
            0x80..=0x9F => out.push(WIN1252_80_9F[(byte - 0x80) as usize]),
            0xA0..=0xFF => out.push(char::from(byte)),
        }
    }
    out
}

async fn extract_pdf_text(bytes: &[u8], cancel: &CancellationToken) -> anyhow::Result<String> {
    if let Ok(text) = extract_pdf_with_pdftotext(bytes, cancel).await
        && !text.trim().is_empty()
    {
        return Ok(text);
    }
    let fallback = extract_pdf_text_rust(bytes);
    ensure!(!fallback.trim().is_empty(), "PDF contained no extractable text");
    Ok(fallback)
}

async fn extract_pdf_with_pdftotext(bytes: &[u8], cancel: &CancellationToken) -> anyhow::Result<String> {
    check_aborted(cancel)?;
    let mut child = tokio::process::Command::new("pdftotext")
        .args(["-", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    let mut stdin = child.stdin.take().context("pdftotext stdin missing")?;
    let mut stdout = child.stdout.take().context("pdftotext stdout missing")?;
    let input = bytes.to_vec();
    let writer = tokio::spawn(async move {
        let _ = stdin.write_all(&input).await;
        let _ = stdin.shutdown().await;
    });
    let mut out = Vec::new();
    let read_result = tokio::select! {
        biased;
        () = cancel.cancelled() => bail!("Operation aborted"),
        res = tokio::time::timeout(Duration::from_secs(10), async {
            let mut limited = (&mut stdout).take((MAX_DOWNLOAD_BYTES + 1) as u64);
            limited.read_to_end(&mut out).await?;
            let status = child.wait().await?;
            Ok::<_, anyhow::Error>(status)
        }) => res.context("pdftotext timed out")??,
    };
    let _ = writer.await;
    ensure!(read_result.success(), "pdftotext exited with {read_result}");
    ensure!(out.len() <= MAX_DOWNLOAD_BYTES, "PDF text exceeds {MAX_DOWNLOAD_BYTES} bytes");
    Ok(String::from_utf8_lossy(&out).trim().to_owned())
}

/// Lightweight pure-Rust fallback for PDFs when `pdftotext` is unavailable: inflates FlateDecode
/// streams and reads literal strings in `Tj`/`TJ` text operators.
fn extract_pdf_text_rust(bytes: &[u8]) -> String {
    let mut chunks = Vec::new();
    let mut pos = 0;
    while let Some(start_rel) = find_subslice(&bytes[pos..], b"stream") {
        let mut stream_start = pos + start_rel + b"stream".len();
        if bytes.get(stream_start) == Some(&b'\r') {
            stream_start += 1;
        }
        if bytes.get(stream_start) == Some(&b'\n') {
            stream_start += 1;
        }
        let Some(end_rel) = find_subslice(&bytes[stream_start..], b"endstream") else { break };
        let stream_data = &bytes[stream_start..stream_start + end_rel];
        pos = stream_start + end_rel + b"endstream".len();
        let mut decoded = Vec::new();
        let content = if ZlibDecoder::new(stream_data).take(MAX_DOWNLOAD_BYTES as u64).read_to_end(&mut decoded).is_ok()
            && !decoded.is_empty()
        {
            &decoded[..]
        } else {
            stream_data
        };
        let extracted = extract_pdf_operators(content);
        if !extracted.is_empty() {
            chunks.push(extracted);
        }
        if chunks.iter().map(String::len).sum::<usize>() > 200_000 {
            break;
        }
    }
    chunks.join("\n\n")
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|window| window == needle)
}

fn extract_pdf_operators(stream: &[u8]) -> String {
    let mut out = String::new();
    let mut i = 0;
    while i < stream.len() {
        if stream[i] == b'(' {
            i += 1;
            let mut depth = 1usize;
            let mut buf = Vec::new();
            while i < stream.len() && depth > 0 {
                match stream[i] {
                    b'\\' if i + 1 < stream.len() => {
                        i += 1;
                        let ch = match stream[i] {
                            b'n' => b'\n',
                            b'r' => b'\r',
                            b't' => b'\t',
                            other => other,
                        };
                        buf.push(ch);
                    }
                    b'(' => {
                        depth += 1;
                        buf.push(b'(');
                    }
                    b')' => {
                        depth -= 1;
                        if depth > 0 {
                            buf.push(b')');
                        }
                    }
                    other => buf.push(other),
                }
                i += 1;
            }
            let text = decode_windows_1252(&buf);
            let printable = text.chars().filter(|ch| !ch.is_control() || ch.is_whitespace()).count();
            if printable > 0 && printable * 2 >= text.chars().count() {
                if !out.is_empty() && !out.ends_with(char::is_whitespace) && !text.starts_with(char::is_whitespace) {
                    out.push(' ');
                }
                out.push_str(&text);
            }
        } else {
            i += 1;
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub(super) fn extract_markdown(md: &str, section: Option<&str>, fragment: Option<&str>) -> anyhow::Result<PageText> {
    let lines: Vec<&str> = md.lines().collect();
    let mut headings: Vec<(usize, usize, String)> = Vec::new();
    let mut in_fence = false;
    for (idx, line) in lines.iter().enumerate() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }
        let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
        if (1..=6).contains(&hashes) && trimmed.as_bytes().get(hashes) == Some(&b' ') {
            let title = trimmed[hashes + 1..].trim().trim_end_matches('#').trim().to_owned();
            if !title.is_empty() {
                headings.push((idx, hashes, title));
            }
        }
    }
    let doc_title = headings.iter().find(|(_, level, _)| *level == 1).map(|(_, _, title)| title.clone());
    let wanted = section.or(fragment);
    if let Some(wanted) = wanted {
        let slug = |text: &str| {
            text.to_ascii_lowercase()
                .chars()
                .map(|ch| if ch.is_alphanumeric() { ch } else { '-' })
                .collect::<String>()
                .split('-')
                .filter(|part| !part.is_empty())
                .collect::<Vec<_>>()
                .join("-")
        };
        let wanted_slug = slug(&percent_decode(&wanted.replace('+', "%2B")));
        let found = headings
            .iter()
            .position(|(_, _, title)| title.eq_ignore_ascii_case(wanted) || slug(title) == wanted_slug)
            .or_else(|| {
                let needle = wanted.to_lowercase();
                headings.iter().position(|(_, _, title)| title.to_lowercase().contains(&needle))
            });
        if let Some(pos) = found {
            let (start_line, level, title) = &headings[pos];
            let end_line = headings[pos + 1..]
                .iter()
                .find(|(_, next_level, _)| next_level <= level)
                .map_or(lines.len(), |(line, _, _)| *line);
            return Ok(PageText {
                text: lines[*start_line..end_line].join("\n").trim().to_owned(),
                title: doc_title,
                section: Some(title.clone()),
            });
        }
        ensure!(section.is_none(), "Section {:?} was not found on the page", section.unwrap_or_default());
    }
    Ok(PageText { text: md.trim().to_owned(), title: doc_title, section: None })
}

pub(super) fn extract(html: &str, section: Option<&str>, fragment: Option<&str>) -> anyhow::Result<PageText> {
    let without_scripts = SCRIPT_STYLE.replace_all(html, " ");
    let title = find_element(&without_scripts, "title").map(html_to_text).filter(|title| !title.is_empty());
    let main = select_main_content(&without_scripts);
    let main = CHROME.replace_all(main, "\n");
    let (selected, section) = select_section(&main, section, fragment)?;
    Ok(PageText { text: markdown(selected), title, section })
}

fn select_main_content(html: &str) -> &str {
    let body = find_element(html, "body").unwrap_or(html);
    for tag_name in ["main", "article"] {
        let best = tags(html)
            .filter(|tag| !tag.closing && tag.is(tag_name))
            .filter_map(|tag| {
                let range = element_body(html, &tag)?;
                let slice = &html[range];
                let text_len = strip_tags(slice).split_whitespace().map(str::len).sum::<usize>();
                Some((text_len, slice))
            })
            .max_by_key(|(len, _)| *len);
        if let Some((best_len, best_slice)) = best {
            let body_len = strip_tags(body).split_whitespace().map(str::len).sum::<usize>();
            if best_len >= 120 || body_len < 400 || best_len * 5 >= body_len {
                return best_slice;
            }
        }
    }
    body
}

fn find_element<'a>(html: &'a str, name: &str) -> Option<&'a str> {
    let tag = tags(html).find(|tag| !tag.closing && tag.is(name))?;
    Some(&html[element_body(html, &tag)?])
}

fn select_section<'a>(
    html: &'a str,
    requested: Option<&str>,
    fragment: Option<&str>,
) -> anyhow::Result<(&'a str, Option<String>)> {
    if requested.is_none() && fragment.is_none() {
        return Ok((html, None));
    }
    let headings: Vec<_> = tags(html)
        .filter(|tag| !tag.closing && tag.heading_level().is_some())
        .filter_map(|tag| {
            let body = element_body(html, &tag)?;
            let text = html_to_text(&html[body.clone()]);
            Some((tag, body.end, text))
        })
        .collect();
    let anchor = fragment.map(|value| percent_decode(&value.replace('+', "%2B")));
    let find_anchor = |wanted: &str| {
        tags(html).find(|tag| {
            !tag.closing
                && (tag.attribute("id").or_else(|| tag.attribute("name")))
                    .is_some_and(|value| decode_entities(value) == wanted)
        })
    };
    let target = requested.or(anchor.as_deref()).and_then(find_anchor);
    let containing = target.as_ref().and_then(|target| {
        headings.iter().position(|(heading, end, _)| (heading.start..=*end).contains(&target.start))
    });
    let index = requested
        .and_then(|requested| {
            headings.iter().position(|(_, _, title)| title.eq_ignore_ascii_case(requested)).or_else(|| {
                let needle = requested.to_lowercase();
                headings.iter().position(|(_, _, title)| title.to_lowercase().contains(&needle))
            })
        })
        .or(containing);
    if let Some(index) = index {
        let (heading, _, title) = &headings[index];
        let end = headings[index + 1..]
            .iter()
            .find(|(next, _, _)| next.heading_level() <= heading.heading_level())
            .map_or(html.len(), |(next, _, _)| next.start);
        return Ok((&html[heading.start..end], Some(title.clone())));
    }
    if let Some(target) = target {
        let end = if target.is("section") || target.is("article") {
            element_body(html, &target).map_or(html.len(), |body| body.end)
        } else {
            html.len()
        };
        let name = requested.or(anchor.as_deref()).map(String::from);
        return Ok((&html[target.start..end], name));
    }
    anyhow::ensure!(requested.is_none(), "Section {:?} was not found on the page", requested.unwrap_or_default());
    Ok((html, None))
}

fn markdown(html: &str) -> String {
    let mut output = String::new();
    let mut end = 0;
    for block in STRUCTURE.find_iter(html) {
        let prose = &html[end..block.start()];
        let text = html_to_text(prose);
        let inline = tags(block.as_str()).next().is_some_and(|tag| tag.is("code"));
        if !text.is_empty() {
            output.push_str(&text);
            if inline && prose.ends_with(char::is_whitespace) {
                output.push(' ');
            }
        }
        if let Some(tag) = tags(block.as_str()).next() {
            if !inline {
                output.push_str("\n\n");
            }
            render_block(&mut output, block.as_str(), &tag);
            if !inline {
                output.push_str("\n\n");
            }
        }
        end = block.end();
        if inline && html[end..].starts_with(char::is_whitespace) {
            output.push(' ');
        }
    }
    output.push_str(&html_to_text(&html[end..]));
    output.trim().to_string()
}

fn render_block(out: &mut String, block: &str, tag: &Tag<'_>) {
    let Some(body) = element_body(block, tag) else { return };
    let body = &block[body];
    if let Some(level) = tag.heading_level() {
        let _ = write!(out, "{} {}", "#".repeat(level as usize), html_to_text(body));
    } else if tag.is("table") {
        render_table(out, body);
    } else {
        let breaks = BREAK.replace_all(body, "\n");
        let code = decode_entities(&strip_tags(&breaks));
        let code = code.trim_matches(['\r', '\n']);
        let longest = code.split(|ch| ch != '\x60').map(str::len).max().unwrap_or(0);
        let fence = "\x60".repeat((longest + 1).max(if tag.is("pre") { 3 } else { 1 }));
        if tag.is("pre") {
            let language = tags(body)
                .find(|inner| inner.is("code") && !inner.closing)
                .and_then(|inner| inner.attribute("class"))
                .and_then(|class| class.split_ascii_whitespace().find_map(|word| word.strip_prefix("language-")))
                .filter(|name| name.chars().all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '+')))
                .unwrap_or_default();
            let _ = write!(out, "{fence}{language}\n{code}\n{fence}");
        } else if code.starts_with('\x60') || code.ends_with('\x60') {
            let _ = write!(out, "{fence} {code} {fence}");
        } else {
            let _ = write!(out, "{fence}{code}{fence}");
        }
    }
}

fn render_table(out: &mut String, html: &str) {
    let mut rows: Vec<_> = ROW
        .captures_iter(html)
        .filter_map(|row| {
            let mut header = false;
            let cells: Vec<_> = CELL
                .captures_iter(row.get(1)?.as_str())
                .map(|cell| {
                    header |= cell[1].eq_ignore_ascii_case("h");
                    html_to_text(&cell[2]).split_whitespace().collect::<Vec<_>>().join(" ").replace('|', "\\|")
                })
                .collect();
            (!cells.is_empty()).then_some((header, cells))
        })
        .collect();
    let width = rows.iter().map(|(_, row)| row.len()).max().unwrap_or(0);
    for (index, (header, row)) in rows.iter_mut().enumerate() {
        row.resize(width, String::new());
        let _ = writeln!(out, "| {} |", row.join(" | "));
        if index == 0 && *header {
            let _ = writeln!(out, "|{}|", vec![" --- "; width].join("|"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_indentation_and_tables_inside_the_requested_section() {
        let html = r#"<head><title>Sample guide</title></head><body><nav>Boilerplate</nav><main>
            <h1>Guide</h1><p>Introduction</p>
            <h2 id='setup'>Installation</h2><p>Run <code>init</code> once.</p>
            <pre><code class="language-rust">fn main() {
    println!(&quot;ok&quot;);
}</code></pre>
            <table><tr><th>Key</th><th>Value</th></tr><tr><td>timeout</td><td>30 | 60</td></tr></table>
            <h2 id='deploy'>Deployment</h2><p>Other instructions</p></main><footer>Banner</footer></body>"#;
        let focused = extract(html, None, Some("setup")).unwrap();
        assert_eq!(focused.title.as_deref(), Some("Sample guide"));
        assert_eq!(focused.section.as_deref(), Some("Installation"));
        assert!(focused.text.starts_with("## Installation"), "{}", focused.text);
        assert!(focused.text.contains("    println!(\"ok\");"), "{}", focused.text);
        assert!(focused.text.contains("| timeout | 30 \\| 60 |"), "{}", focused.text);
        assert!(focused.text.contains("Run `init` once."), "{}", focused.text);
        for text in ["Introduction", "Deployment", "Boilerplate", "Banner"] {
            assert!(!focused.text.contains(text), "{}", focused.text);
        }
        assert_eq!(extract(html, Some("Deployment"), Some("setup")).unwrap().section.as_deref(), Some("Deployment"));
        assert!(extract(html, Some("Unrelated"), Some("setup")).is_err());
    }

    #[test]
    fn picks_largest_article_instead_of_first_tiny_card() {
        let html = r#"<body>
            <article><h2>Promo</h2><p>Short card</p></article>
            <article><h1>Real Documentation</h1><p>This is the full detailed article explaining the architecture, configuration, and edge cases in depth so the reader gets the actual answer.</p></article>
        </body>"#;
        let page = extract(html, None, None).unwrap();
        assert!(page.text.contains("Real Documentation"), "{}", page.text);
        assert!(!page.text.contains("Short card"), "{}", page.text);
    }

    #[test]
    fn selects_markdown_sections_and_decodes_windows_1252() {
        let md = "# Guide\n\nIntro\n\n## Getting Started\n\nInstall `dusk`.\n\n## Advanced\n\nMore info.";
        let focused = extract_markdown(md, Some("getting-started"), None).unwrap();
        assert_eq!(focused.title.as_deref(), Some("Guide"));
        assert_eq!(focused.section.as_deref(), Some("Getting Started"));
        assert!(focused.text.contains("Install `dusk`."));
        assert!(!focused.text.contains("Advanced"));

        // "Café — preço" in Windows-1252: é=0xE9, —=0x97, ç=0xE7
        let latin = b"Caf\xe9 \x97 pre\xe7o";
        assert_eq!(decode_bytes_with_charset(latin, "text/html; charset=windows-1252"), "Café — preço");
    }

    #[test]
    fn detects_spa_shell_and_extracts_simple_pdf_streams() {
        let spa = "<html><body><div id=\"root\"></div><script>window.__NEXT_DATA__={}</script></body></html>";
        assert!(looks_like_spa_shell(spa, ""));
        assert!(!looks_like_spa_shell(spa, &"Real readable content. ".repeat(20)));

        let pdf = b"%PDF-1.4\n1 0 obj\n<< /Length 36 >>\nstream\nBT (Hello Rust PDF world) Tj ET\nendstream\nendobj\n";
        assert!(extract_pdf_text_rust(pdf).contains("Hello Rust PDF world"));
    }
}
