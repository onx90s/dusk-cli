//! Renderer output, ported from upstream `tool-execution-component.test.ts` and
//! `tool-renderer-examples.test.ts`.

use std::path::Path;
use std::rc::Rc;

use pi_ai::ContentBlock;
use serde_json::{Value, json};

use super::*;

fn plain(lines: &[String]) -> Vec<String> {
    lines.iter().map(|line| pi_tui::strip_terminal_sequences(line).trim_end().to_string()).collect()
}

struct Call<'a> {
    renderer: Rc<dyn ToolRenderer>,
    args: Value,
    cwd: &'a Path,
    state: RendererState,
    expanded: bool,
    duration: Option<u64>,
}

impl<'a> Call<'a> {
    fn new(tool: &str, args: Value, cwd: &'a Path) -> Self {
        Self::with(builtin_renderer(tool).unwrap(), args, cwd)
    }

    fn with(renderer: Rc<dyn ToolRenderer>, args: Value, cwd: &'a Path) -> Self {
        Self { renderer, args, cwd, state: RendererState::default(), expanded: false, duration: Some(1500) }
    }

    fn context(&mut self, partial: bool, is_error: bool) -> ToolRenderContext<'_> {
        ToolRenderContext {
            args: &self.args,
            tool_call_id: "call-1",
            invalidate: Rc::new(|| {}),
            state: &mut self.state,
            cwd: self.cwd,
            tui: None,
            execution_started: true,
            args_complete: true,
            is_partial: partial,
            expanded: self.expanded,
            show_images: true,
            is_error,
            duration_ms: self.duration,
            output_pad: 1,
        }
    }

    fn header(&mut self) -> Vec<String> {
        self.header_for(false)
    }

    fn header_for(&mut self, pending: bool) -> Vec<String> {
        let renderer = self.renderer.clone();
        let component = renderer.render_call(&mut self.context(pending, false));
        let lines = component.borrow_mut().render(80);
        plain(&lines)
    }

    fn result(&mut self, result: &ToolResultView) -> Vec<String> {
        let renderer = self.renderer.clone();
        renderer
            .render_result(result, &mut self.context(false, result.is_error))
            .map_or_else(Vec::new, |component| plain(&component.borrow_mut().render(80)))
    }

    /// A progress update of a running call.
    fn partial(&mut self, result: &ToolResultView) -> Vec<String> {
        let renderer = self.renderer.clone();
        let component = renderer.render_result(result, &mut self.context(true, false)).unwrap();
        let lines = component.borrow_mut().render(80);
        plain(&lines)
    }
}

fn output(text: &str) -> ToolResultView {
    ToolResultView { content: vec![ContentBlock::text(text)], ..ToolResultView::default() }
}

#[test]
fn agent_headers_and_progress_match_the_compact_layout() {
    let cwd = Path::new("/tmp");
    let mut call = Call::new(
        "Agent",
        json!({"subagent_type":"Explore","description":"Inspect parser","prompt":"Inspect the parser"}),
        cwd,
    );
    assert_eq!(call.header(), ["● Explore(Inspect parser)"]);
    let result = ToolResultView {
        details: Some(json!({
            "status":"running",
            "usage":{"totalTokens":1200},
            "toolCalls":3,
            "lastActivity":"Reading src/parser.rs"
        })),
        ..Default::default()
    };
    let lines = call.result(&result).join("\n");
    assert!(lines.contains("Running in the background"), "{lines}");
    assert!(lines.contains("1.2k tokens") && lines.contains("3 tools"), "{lines}");
    assert!(lines.contains("Reading src/parser.rs"), "{lines}");
}

#[test]
fn shell_headers_show_prompt_command_and_timeout() {
    let cwd = Path::new("/tmp");
    assert_eq!(
        Call::new("bash", json!({"command": "ls -la", "timeout": 30}), cwd).header(),
        ["$ ls -la (timeout 30s)"]
    );
    assert_eq!(Call::new("powershell", json!({"command": "dir"}), cwd).header(), ["PS> dir"]);
    assert_eq!(Call::new("bash", json!({"command": 5}), cwd).header(), ["$ [invalid arg]"]);
    assert_eq!(Call::new("bash", json!({}), cwd).header(), ["$ ..."]);
}

#[test]
fn shell_results_keep_the_last_lines_and_report_duration() {
    let cwd = Path::new("/tmp");
    let mut call = Call::new("bash", json!({"command": "seq 10"}), cwd);
    let text: Vec<String> = (1..=10).map(|n| n.to_string()).collect();
    let lines = call.result(&output(&text.join("\n")));
    assert!(lines.iter().any(|line| line.contains("... (5 earlier lines,")), "{lines:?}");
    assert!(lines.contains(&"10".to_string()) && !lines.contains(&"5".to_string()));
    assert_eq!(lines.last().unwrap(), "Took 1.5s");
    call.expanded = true;
    let lines = call.result(&output(&text.join("\n")));
    assert!(lines.contains(&"1".to_string()));
}

#[test]
fn shell_results_drop_the_truncation_footer_and_warn() {
    let cwd = Path::new("/tmp");
    let mut call = Call::new("bash", json!({"command": "big"}), cwd);
    let result = ToolResultView {
        content: vec![ContentBlock::text("tail line\n\n[Showing lines 1-2. Full output: /tmp/out.log]")],
        details: Some(json!({
            "truncation": {"truncated": true, "truncatedBy": "lines", "outputLines": 2, "totalLines": 9},
            "fullOutputPath": "/tmp/out.log"
        })),
        ..ToolResultView::default()
    };
    let lines = call.result(&result);
    assert!(!lines.iter().any(|line| line.contains("[Showing")), "{lines:?}");
    assert!(lines.contains(&"[Full output: /tmp/out.log. Truncated: showing 2 of 9 lines]".to_string()));
}

#[test]
fn read_headers_compact_context_files_and_skills() {
    let cwd = Path::new("/work");
    assert_eq!(
        Call::new("read", json!({"path": "src/a.rs", "offset": 5, "limit": 10}), cwd).header(),
        ["read src/a.rs:5-14"]
    );
    let header = Call::new("read", json!({"path": "AGENTS.md"}), cwd).header();
    assert!(header[0].starts_with("read resource AGENTS.md ("), "{header:?}");
    let header = Call::new("read", json!({"path": "/skills/deploy/SKILL.md"}), cwd).header();
    assert!(header[0].starts_with("[skill] deploy ("), "{header:?}");
}

#[test]
fn read_results_show_only_when_expanded_or_failed() {
    let cwd = Path::new("/work");
    let mut call = Call::new("read", json!({"path": "notes.txt"}), cwd);
    assert!(call.result(&output("one\ntwo")).is_empty());
    call.expanded = true;
    assert_eq!(call.result(&output("one\ntwo\n\n")), ["", "one", "two"]);
    let mut failed = Call::new("read", json!({"path": "missing.txt"}), cwd);
    let error = ToolResultView { is_error: true, ..output("ENOENT") };
    assert_eq!(failed.result(&error), ["", "ENOENT"]);
}

#[test]
fn search_tools_cut_output_and_warn_about_limits() {
    let cwd = Path::new("/work");
    assert_eq!(
        Call::new("grep", json!({"pattern": "fn", "glob": "*.rs", "limit": 5}), cwd).header(),
        ["grep /fn/ in . (*.rs) limit 5"]
    );
    assert_eq!(Call::new("find", json!({"pattern": "*.md", "path": "docs"}), cwd).header(), ["find *.md in docs"]);
    assert_eq!(Call::new("ls", json!({}), cwd).header(), ["ls ."]);
    let mut grep = Call::new("grep", json!({"pattern": "x"}), cwd);
    let lines: Vec<String> = (1..=20).map(|n| format!("a.rs:{n}: x")).collect();
    let result = ToolResultView {
        details: Some(json!({"matchLimitReached": 100, "linesTruncated": true})),
        ..output(&lines.join("\n"))
    };
    let rendered = grep.result(&result);
    assert_eq!(rendered.len(), 1 + 15 + 1 + 1, "{rendered:?}");
    assert!(rendered[16].starts_with("... (5 more lines,"));
    assert_eq!(rendered[17], "[Truncated: 100 matches limit, some lines truncated]");
}

#[test]
fn write_headers_show_content_and_invalid_args() {
    let cwd = Path::new("/work");
    let lines = Call::new("write", json!({"path": "a.txt", "content": "hello\nworld\n"}), cwd).header();
    assert_eq!(lines, ["write a.txt", "", "hello", "world"]);
    let lines = Call::new("write", json!({"path": "a.txt", "content": 3}), cwd).header();
    assert_eq!(lines, ["write a.txt", "", "[invalid content arg - expected string]"]);
}

#[test]
fn edit_previews_the_diff_and_reports_errors() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("a.txt"), "one\ntwo\nthree\n").unwrap();
    let args = json!({"path": "a.txt", "edits": [{"oldText": "two", "newText": "TWO"}]});
    let mut call = Call::new("edit", args, root.path());
    let header = call.header();
    assert!(header.iter().any(|line| line.contains("edit a.txt")), "{header:?}");
    assert!(header.iter().any(|line| line.contains("-2 two")) && header.iter().any(|line| line.contains("+2 TWO")));

    let missing = json!({"path": "nope.txt", "oldText": "a", "newText": "b"});
    let header = Call::new("edit", missing, root.path()).header();
    assert!(
        header.iter().any(|line| line.contains("Could not edit file: nope.txt. Error code: ENOENT.")),
        "{header:?}"
    );
}

#[test]
fn pending_edit_previews_yield_to_new_arguments_and_applied_results() {
    let runtime = tokio::runtime::Builder::new_current_thread().max_blocking_threads(1).build().unwrap();
    runtime.block_on(async {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("f"), "one\ntwo\n").unwrap();
        let edit = |old, new| json!({"path": "f", "oldText": old, "newText": new});
        let mut updated = Call::new("edit", edit("one", "ONE"), root.path());
        let ready = std::sync::Arc::new(tokio::sync::Notify::new());
        let notify = ready.clone();
        updated.state = RendererState::live(move || notify.notify_one());
        let (release, gate) = std::sync::mpsc::channel::<()>();
        let occupied = tokio::task::spawn_blocking(move || gate.recv());
        let pending = ["", " edit f", ""];
        assert_eq!(updated.header(), pending);
        updated.args = edit("two", "TWO");
        assert_eq!(updated.header(), pending);

        let mut applied = Call::new("edit", updated.args.clone(), root.path());
        applied.state = RendererState::live(|| {});
        assert_eq!(applied.header(), pending);
        let result = ToolResultView { details: Some(json!({"diff": "+1 applied"})), ..Default::default() };
        applied.result(&result);
        release.send(()).unwrap();
        occupied.await.unwrap().unwrap();
        ready.notified().await;
        assert_eq!(updated.header(), Call::new("edit", updated.args.clone(), root.path()).header());
        assert!(applied.header().iter().any(|line| line.trim() == "+1 applied"));
    });
}

#[test]
fn generic_headers_list_arguments() {
    let collapsed = format_tool_call_with_args("mcp_tool", &json!({"query": "rust", "limit": 3}), false);
    assert_eq!(pi_tui::strip_terminal_sequences(&collapsed), "mcp_tool query=\"rust\" limit=3");
    let expanded = format_tool_call_with_args("mcp_tool", &json!({"text": "a\nb"}), true);
    assert_eq!(pi_tui::strip_terminal_sequences(&expanded), "mcp_tool\n  text: a\n    b");
    let long = format_tool_call_with_args("t", &json!({"v": "x".repeat(200)}), false);
    assert!(pi_tui::strip_terminal_sequences(&long).ends_with("..."));
}

#[test]
fn mcp_rows_hide_arguments_and_output_until_expanded() {
    let cwd = Path::new("/work");
    let renderer = Rc::new(McpRenderer::for_tool("mcp__github__search", None).unwrap());
    let mut call = Call::with(renderer, json!({"q": "pi"}), cwd);
    assert_eq!(call.header_for(true), ["◌ MCP  github › search"]);
    assert_eq!(call.header(), ["● MCP  github › search   1.5s"]);
    let result = ToolResultView {
        details: Some(json!({"fullOutputPath": "/tmp/mcp.txt"})),
        is_error: true,
        ..output("tool failure")
    };
    assert!(call.result(&result).is_empty());
    call.expanded = true;
    assert_eq!(call.header(), ["● MCP  github › search   1.5s", "  q: pi"]);
    assert_eq!(call.result(&result), ["", "tool failure", "Full output: /tmp/mcp.txt"]);
}

#[test]
fn codemode_lists_nested_calls_and_drops_the_script_header() {
    let cwd = Path::new("/work");
    let mut call = Call::new("codemode", json!({"code": "const a = 1;\nreturn a;"}), cwd);
    assert_eq!(call.header_for(true), ["⠋ Preparing actions"]);
    let calls = json!([
        {"id": "c/1", "name": "read", "args": "{\"path\":\"a\"}", "status": "ok", "durationMs": 12.0},
        {"id": "c/2", "name": "models.complete", "args": "", "status": "ok", "durationMs": 1500.0, "cost": 0.02},
        {"id": "c/3", "name": "models.complete", "args": "", "status": "error", "cost": 0.0012, "error": "boom"}
    ]);
    let result = ToolResultView {
        content: vec![
            ContentBlock::text("Script completed\nWall time 0.5 seconds\nOutput:\n"),
            ContentBlock::text("done"),
        ],
        details: Some(json!({"calls": calls})),
        ..ToolResultView::default()
    };
    let rendered = call.result(&result);
    assert_eq!(
        rendered,
        [
            "  ✓ Read a 12ms",
            "  ✓ models.complete 1.5s $0.02",
            "  × models.complete $0.0012",
            "  Model calls: $0.02",
            "  Output",
            "    done"
        ]
    );
    call.expanded = true;
    assert!(call.result(&result).contains(&"    boom".to_string()));
}

#[test]
fn codemode_formats_mcp_status_and_timing_like_direct_calls() {
    let mut call = Call::new("codemode", json!({"code": ""}), Path::new("/work"));
    let result = |status, duration| ToolResultView {
        details: Some(json!({"calls": [{
            "id": "nested/1", "name": "mcp__obsidian__read_note", "args": "{}",
            "status": status, "durationMs": duration,
        }]})),
        ..Default::default()
    };
    assert_eq!(call.partial(&result("running", None)), ["  ◌ MCP  obsidian › read_note"]);
    assert_eq!(call.result(&result("ok", Some(179.8))), ["  ● MCP  obsidian › read_note   180 ms"]);
    assert_eq!(call.result(&result("error", Some(87.0))), ["  × MCP  obsidian › read_note   87 ms"]);
}

#[test]
fn codemode_header_tracks_the_active_action_then_settles() {
    let cwd = Path::new("/work");
    let mut call = Call::new("codemode", json!({"code": ""}), cwd);
    let result = |status| ToolResultView {
        details: Some(json!({"calls": [
            {"id":"x/1", "name":"read", "args":"{}", "status":"ok"},
            {"id":"x/2", "name":"edit", "args":"{\"path\":\"main.rs\"}", "status":status}
        ]})),
        ..ToolResultView::default()
    };
    assert_eq!(call.partial(&result("running")), ["  ✓ Read", "  ⠋ Edit main.rs"]);
    assert_eq!(call.header_for(true), ["⠋ Editing files · 2 actions"]);
    assert_eq!(call.result(&result("ok")), ["  ✓ Read", "  ✓ Edit main.rs"]);
    assert_eq!(call.header(), ["✓ Edited files · 2 actions · 1.5s"]);
}

// The native web tools: the row names the query, and while the request is in flight it says so
// instead of naming a transport.
#[test]
fn web_search_header_says_searching_while_running() {
    let mut call = Call::new("web_search", json!({"query": "rust 1.100 release notes"}), Path::new("."));
    call.duration = None;
    let lines = call.header_for(true);
    let line = lines.join("\n");
    assert!(line.contains("Web search"), "{line}");
    assert!(line.contains("\"rust 1.100 release notes\""), "{line}");
    assert!(line.contains("Searching the web…"), "{line}");
}

#[test]
fn web_search_header_reports_the_elapsed_time_when_done() {
    let mut call = Call::new("web_search", json!({"query": "rust"}), Path::new("."));
    call.duration = Some(820);
    let line = call.header().join("\n");
    assert!(line.contains("done in 0.8s"), "{line}");
    assert!(!line.contains("Searching"), "{line}");
}

#[test]
fn web_search_result_lists_the_hits() {
    let mut call = Call::new("web_search", json!({"query": "rust"}), Path::new("."));
    let result = ToolResultView {
        content: vec![ContentBlock::text("1. Rust Changelogs\n   https://releases.rs/docs/1.100.0/")],
        details: Some(json!({"resultCount": 1})),
        is_error: false,
        duration_ms: Some(1800),
    };
    let lines = call.result(&result).join("\n");
    assert!(lines.contains("Rust Changelogs"), "{lines}");
    assert!(lines.contains("releases.rs"), "{lines}");
}

#[test]
fn web_search_uses_structured_hits_and_explains_the_fallback() {
    let mut call = Call::new("web_search", json!({"query": "API reference"}), Path::new("."));
    call.expanded = true;
    let result = ToolResultView {
        content: vec![ContentBlock::text("This payload is intentionally not a numbered list.")],
        details: Some(json!({
            "query": "API reference",
            "searchQuery": "API reference sample 1.4.2",
            "engine": "bing",
            "fallbackReason": "DuckDuckGo returned no results",
            "projectVersion": "1.4.2",
            "resultCount": 1,
            "coverage": {"completed": 117, "planned": 120},
            "sources": [{"url": "https://docs.example.org/1.4.2"}],
            "results": [{"title": "Versioned API", "url":"https://docs.example.org/1.4.2",
                "snippet":"Reference for the installed version"}],
        })),
        ..ToolResultView::default()
    };
    let lines = call.result(&result).join("\n");
    for text in [
        "1 result · Bing · Version 1.4.2",
        "Fallback · DuckDuckGo returned no results",
        "117/120 searches · 1 source excerpt",
        "Search · API reference sample 1.4.2",
        "Versioned API",
        "Reference for the installed version",
    ] {
        assert!(lines.contains(text), "{lines}");
    }
}

#[test]
fn open_page_header_shows_the_host_and_path() {
    let mut call =
        Call::new("open_page", json!({"url": "https://blog.rust-lang.org/2026/11/12/Rust-1.100.0/"}), Path::new("."));
    call.duration = None;
    let line = call.header_for(true).join("\n");
    assert!(line.contains("Open page"), "{line}");
    assert!(line.contains("blog.rust-lang.org"), "{line}");
    assert!(line.contains("2026/11/12/Rust-1.100.0/"), "{line}");
    assert!(line.contains("Reading the page…"), "{line}");
}

#[test]
fn open_page_result_shows_the_text() {
    let mut call = Call::new("open_page", json!({"url": "https://example.com"}), Path::new("."));
    let result = ToolResultView {
        content: vec![ContentBlock::text("Announcing Rust 1.100.0\n\nThe Rust team is happy.")],
        details: Some(json!({"charCount": 45})),
        is_error: false,
        duration_ms: Some(3118),
    };
    let lines = call.result(&result).join("\n");
    assert!(lines.contains("Announcing Rust 1.100.0"), "{lines}");
}

#[test]
fn web_search_collapses_to_three_results_and_expands_the_full_urls() {
    let mut call = Call::new("web_search", json!({"query": "rust"}), Path::new("."));
    let result = ToolResultView {
        content: vec![ContentBlock::text(
            "1. First title\n   https://example.org/first?lang=en\n   Intro snippet\n\n2. Second title\n   https://example.org/second\n\n3. Third title\n   https://example.org/third\n\n4. Fourth title\n   https://example.org/fourth",
        )],
        details: Some(json!({"resultCount": 4, "engine": "duckduckgo"})),
        ..ToolResultView::default()
    };
    let collapsed = call.result(&result).join("\n");
    assert!(collapsed.contains("4 results · DuckDuckGo"), "{collapsed}");
    assert!(collapsed.contains("Intro snippet") && collapsed.contains("+1 result"), "{collapsed}");
    assert!(!collapsed.contains("/first?lang=en") && !collapsed.contains("Fourth title"), "{collapsed}");
    call.expanded = true;
    let expanded = call.result(&result).join("\n");
    assert!(expanded.contains("https://example.org/first?lang=en"), "{expanded}");
    assert!(expanded.contains("Fourth title"), "{expanded}");
}

#[test]
fn web_search_error_and_finished_history_use_static_headers() {
    let mut call = Call::new("web_search", json!({"query": "rust"}), Path::new("."));
    call.duration = None;
    assert!(call.header().join("\n").contains("✓ Web search · Done"));
    let renderer = call.renderer.clone();
    let error = renderer.render_call(&mut call.context(false, true));
    assert!(plain(&error.borrow_mut().render(80)).join("\n").contains("× Web search · Failed"));
}
