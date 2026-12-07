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
    let hit = |url: &str| SearchHit { title: "t".into(), url: url.into(), snippet: String::new(), published_at: None };
    let hits =
        dedupe(vec![hit("https://www.example.com/a/"), hit("http://example.com/a"), hit("https://example.com/b")], 10);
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
    .map(|(title, url)| SearchHit { title: title.into(), url: url.into(), snippet: String::new(), published_at: None })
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
                hit("Estudos Genéticos no Brasil", "https://fiocruz.br/dna-2", "Pesquisa sobre DNA e genética humana."),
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
