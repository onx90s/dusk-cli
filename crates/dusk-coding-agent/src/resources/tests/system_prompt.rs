//! Port of upstream `test/system-prompt.test.ts`, plus snapshots with `SYSTEM.md` and
//! `APPEND_SYSTEM.md` from the resource loader.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use super::write;
use crate::config::ContextFile;
use crate::resources::context_entries::deferred_search_entries;
use crate::resources::skills::load_skill_from_file;
use crate::resources::source_info::create_synthetic_source_info;
use crate::resources::{ContextEntry, ContextExposure, ResourceLoader, ResourceLoaderOptions, Skill};
use crate::system_prompt::{
    BuildSystemPromptOptions, SystemPromptOptions, build_system_message, build_system_prompt,
    build_system_prompt_sections, diff_system_prompt_sections, render_system_prompt, sections_to_json,
};

fn test_skill() -> Skill {
    Skill {
        name: "test-skill".into(),
        description: "A test skill.".into(),
        file_path: PathBuf::from("/skills/test-skill/SKILL.md"),
        base_dir: PathBuf::from("/skills/test-skill"),
        source_info: create_synthetic_source_info("/skills/test-skill/SKILL.md", "test", None, None),
        disable_model_invocation: false,
        license: None,
        compatibility: None,
        metadata: Default::default(),
        allowed_tools: Vec::new(),
        exposure: None,
    }
}

fn options(tools: &[&str]) -> BuildSystemPromptOptions {
    let mut options = BuildSystemPromptOptions::new(Path::new("/tmp"));
    options.selected_tools = tools.iter().map(|tool| tool.to_string()).collect();
    options
}

fn render(options: &BuildSystemPromptOptions) -> String {
    render_system_prompt(options).unwrap()
}

#[test]
fn renders_structure_tools_and_rules() {
    let env_section = format!("<environment>\n{}\n</environment>", crate::system_prompt::current_environment_text());
    let empty = render(&options(&[]));
    assert!(empty.starts_with("You are Dusk, a coding assistant."));
    assert!(!empty.contains("Reply in the user"));
    assert!(empty.contains("Keep responses concise and direct"));
    assert!(empty.contains("<tools>\n(none)\n"));
    assert!(empty.contains("Do not claim file contents, symbol behavior, or command output"));
    assert!(empty.contains("locate the relevant implementation, callers, and tests"));
    assert!(empty.contains("Ask for explicit confirmation before running destructive"));
    assert!(empty.contains("Never modify the user's profile AGENTS.md"));
    assert!(empty.contains("verify it with the relevant project checks"));
    let reasoning = crate::system_prompt::REASONING_LANGUAGE;
    assert!(empty.contains(reasoning));
    assert!(empty.contains("<cwd>\n/tmp\n</cwd>"));
    assert!(empty.contains(&format!("OS: {}", std::env::consts::OS)));
    assert!(empty.contains("\nDate: "));
    assert!(empty.ends_with(&env_section));

    let custom = BuildSystemPromptOptions { custom_prompt: Some("You are Exact.".into()), ..options(&[]) };
    assert!(render(&custom).starts_with(&format!("You are Exact.\n\n{reasoning}\n\n<cwd>")));
    let forced = BuildSystemPromptOptions { force_system_prompt: Some("exact".into()), ..options(&[]) };
    assert_eq!(render(&forced), format!("exact\n\n{reasoning}"));
    assert_eq!(build_system_message(&forced, 5).unwrap().sections, None);

    let full = BuildSystemPromptOptions {
        custom_prompt: Some("You are Exact.".into()),
        append_system_prompt: "Additional instructions.".into(),
        context_files: vec![ContextFile { path: "/tmp/AGENTS.md".into(), content: "Project instructions.".into() }],
        ..options(&[])
    };
    let prompt = render(&full);
    assert!(prompt.contains("<addendum>\nAdditional instructions.\n</addendum>"));
    assert!(prompt.contains(
        "<project_context>\nProject-specific instructions and guidelines:\n\n<project_instructions path=\"/tmp/AGENTS.md\">"
    ));

    let snippets: HashMap<String, String> = [("read", "Read files"), ("dynamic_tool", "Run dynamic test behavior")]
        .map(|(name, text)| (name.to_string(), text.to_string()))
        .into();
    let with_snippets =
        BuildSystemPromptOptions { tool_snippets: snippets, ..options(&["read", "dynamic_tool", "other"]) };
    let prompt = render(&with_snippets);
    assert!(prompt.contains("- read: Read files\n- dynamic_tool: Run dynamic test behavior\n\nIn addition"));
    assert!(!prompt.contains("- other"));

    assert!(render(&options(&["powershell"])).contains("Use PowerShell for file operations"));
    assert!(render(&options(&["bash", "powershell"])).contains("Use bash or PowerShell for file operations"));
    assert!(render(&options(&["bash"])).contains("Use bash for file operations like ls, rg, find"));
    assert!(!render(&options(&["bash", "grep"])).contains("Use bash for file operations"));

    let guidelines = BuildSystemPromptOptions {
        prompt_guidelines: vec![
            "Use dynamic_tool for summaries.".into(),
            "  Use dynamic_tool for summaries.  ".into(),
            "  ".into(),
        ],
        ..options(&["read"])
    };
    assert_eq!(render(&guidelines).matches("- Use dynamic_tool for summaries.").count(), 1);
}

#[test]
fn skills_section_follows_the_reader_tool() {
    for custom in [None, Some("Custom system prompt".to_string())] {
        let prompt = render(&BuildSystemPromptOptions {
            custom_prompt: custom,
            skills: vec![test_skill()],
            ..options(&["bash"])
        });
        assert!(prompt.contains("<skills>\nThe following skills"));
        assert!(prompt.contains("<name>test-skill</name>"));
        assert!(prompt.contains("Use bash to load a skill's file"));
    }
    let prompt = render(&BuildSystemPromptOptions { skills: vec![test_skill()], ..options(&["write"]) });
    assert!(!prompt.contains("<available_skills>"));

    let build = |hidden: &[&str]| {
        let snippets = [("read", "Read files"), ("bash", "Run commands"), ("run", "Run a task")];
        let guidelines = [("read", "Use read for files."), ("run", "Prefer run.")];
        render(&BuildSystemPromptOptions {
            hidden_tools: hidden.iter().map(|name| name.to_string()).collect(),
            tool_snippets: snippets.iter().map(|(n, s)| (n.to_string(), s.to_string())).collect(),
            tool_guidelines: guidelines.iter().map(|(n, g)| (n.to_string(), vec![g.to_string()])).collect(),
            skills: vec![test_skill()],
            ..options(&["read", "bash", "run"])
        })
    };
    let hidden = build(&["read", "bash"]);
    assert!(hidden.contains("<tools>\n- run: Run a task\n"));
    assert!(!hidden.contains("- read: ") && !hidden.contains("Use read for files."));
    assert!(!hidden.contains("Use bash for file operations"));
    assert!(hidden.contains("- Prefer run."));
    assert!(hidden.contains("\nLoad a skill's file when the task matches its description."));
    assert!(build(&["read"]).contains("Use bash to load a skill's file"));
    assert!(build(&[]).contains("Use the read tool to load a skill's file"));
}

fn agent_entry(name: &str, exposure: Option<ContextExposure>) -> ContextEntry {
    ContextEntry {
        kind: "agent".into(),
        name: name.into(),
        description: format!("The {name} agent."),
        usage: Some(format!("Call the subagent tool with agent \"{name}\".")),
        path: None,
        exposure,
        extension_path: None,
    }
}

#[test]
fn deferred_skills_and_entries_leave_the_prompt_while_tool_search_is_declared() {
    let other = Skill { name: "other-skill".into(), exposure: Some(ContextExposure::Direct), ..test_skill() };
    let build = |tools: &[&str], exposure: &[(&str, ContextExposure)]| {
        render(&BuildSystemPromptOptions {
            skills: vec![test_skill(), other.clone()],
            context_entries: vec![agent_entry("reviewer", None), agent_entry("explore", None)],
            context_exposure: exposure.iter().map(|(kind, value)| (kind.to_string(), *value)).collect(),
            ..options(tools)
        })
    };
    // The default lists everything, with or without tool_search.
    let listed = build(&["read", "tool_search"], &[]);
    assert!(listed.contains("<name>test-skill</name>") && listed.contains("<name>other-skill</name>"));
    assert!(listed.contains("<context_entries>\nExtensions provide these entries."));
    assert!(listed.contains("    <kind>agent</kind>\n    <name>reviewer</name>"));
    assert!(listed.contains("<usage>Call the subagent tool with agent &quot;reviewer&quot;.</usage>"));
    assert!(!listed.contains("<deferred_context>"));

    let deferred = [("skill", ContextExposure::Deferred), ("agent", ContextExposure::Deferred)];
    let prompt = build(&["read", "tool_search"], &deferred);
    assert!(!prompt.contains("<name>test-skill</name>"));
    // The skill's own exposure wins over the setting.
    assert!(prompt.contains("<name>other-skill</name>"));
    assert!(!prompt.contains("<context_entries>"));
    assert!(prompt.contains(
        "<deferred_context>\nMore context is available but not listed here: 2 agents, 1 skill. Find it with `tool_search`"
    ));
    let sections = build_system_prompt_sections(&BuildSystemPromptOptions {
        context_entries: vec![agent_entry("reviewer", None)],
        context_exposure: deferred.iter().map(|(kind, value)| (kind.to_string(), *value)).collect(),
        ..options(&["read", "tool_search"])
    })
    .unwrap();
    let names: Vec<&str> = sections.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(names.iter().rev().take(3).collect::<Vec<_>>(), [&"environment", &"cwd", &"deferred_context"]);

    // Without a declared tool_search nothing is deferred, so nothing becomes unreachable.
    for tools in [&["read"][..], &["read", "tool_search"][..]] {
        let hidden = BuildSystemPromptOptions {
            skills: vec![test_skill()],
            context_exposure: deferred.iter().map(|(kind, value)| (kind.to_string(), *value)).collect(),
            hidden_tools: vec!["tool_search".into()],
            ..options(tools)
        };
        assert!(render(&hidden).contains("<name>test-skill</name>"));
        assert!(!render(&hidden).contains("<deferred_context>"));
    }
}

#[test]
fn deferred_skills_are_searchable_with_their_path() {
    let settings = BTreeMap::from([("skill".to_string(), ContextExposure::Deferred)]);
    let hidden = Skill { name: "manual".into(), disable_model_invocation: true, ..test_skill() };
    let entries = deferred_search_entries(&[test_skill(), hidden], &[agent_entry("reviewer", None)], &settings);
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].kind, "skill");
    assert_eq!(
        entries[0].usage.as_deref(),
        Some(
            "Read /skills/test-skill/SKILL.md to load its instructions. Resolve relative paths in it against /skills/test-skill."
        )
    );
    let found = pi_codemode::search_deferred(&[], &[], &entries, "test skill", 8);
    assert_eq!(found.context, entries);
}

#[test]
fn skill_exposure_frontmatter() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("deep/SKILL.md");
    write(&path, "---\nname: deep\ndescription: Deep.\nexposure: deferred\n---\nBody.");
    let (skill, diagnostics) = load_skill_from_file(&path, "test");
    assert_eq!(skill.unwrap().exposure, Some(ContextExposure::Deferred));
    assert!(diagnostics.is_empty());
    write(&path, "---\nname: deep\ndescription: Deep.\nexposure: lazy\n---\nBody.");
    let (skill, diagnostics) = load_skill_from_file(&path, "test");
    assert_eq!(skill.unwrap().exposure, None);
    assert!(diagnostics[0].message.contains("exposure must be"));
}

#[test]
fn custom_sections_validate_and_replace_in_place() {
    let mut options = options(&[]);
    options.sections = vec![
        ("mcp_servers".into(), "- docs".into()),
        ("cwd".into(), "/elsewhere".into()),
        ("environment".into(), "OS: custom\nDate: 2026-01-01".into()),
    ];
    let sections = build_system_prompt_sections(&options).unwrap();
    let names: Vec<&str> = sections.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(names, ["preamble", "tools", "rules", "docs", "cwd", "environment", "mcp_servers"]);
    assert_eq!(sections[4].1, "<cwd>\n/elsewhere\n</cwd>");
    assert_eq!(sections[5].1, "<environment>\nOS: custom\nDate: 2026-01-01\n</environment>");
    for bad in ["preamble", "Bad", "1x", ""] {
        options.sections = vec![(bad.into(), "x".into())];
        assert!(build_system_prompt_sections(&options).is_err(), "{bad}");
    }
}

#[test]
fn builds_system_messages_and_diffs_sections() {
    let first = options(&[]);
    let message = build_system_message(&first, 7).unwrap();
    assert_eq!(message.timestamp, 7);
    assert_eq!(message.content.text(), "");
    let sections = message.sections.clone().unwrap();
    assert_eq!(sections.keys().collect::<Vec<_>>(), ["preamble", "tools", "rules", "docs", "cwd", "environment"]);
    assert_eq!(pi_ai::transcript::system_message_text(&message), render(&first));

    let current = build_system_prompt_sections(&first).unwrap();
    assert_eq!(diff_system_prompt_sections(&sections_to_json(&current), &current), None);
    let next = BuildSystemPromptOptions { append_system_prompt: "More.".into(), cwd: "/w".into(), ..options(&[]) };
    let mut previous = sections_to_json(&current);
    previous.insert("stale".into(), "<stale>\nx\n</stale>".into());
    let patch = diff_system_prompt_sections(&previous, &build_system_prompt_sections(&next).unwrap()).unwrap();
    assert_eq!(patch.keys().collect::<Vec<_>>(), ["preamble", "cwd", "docs", "stale"]);
    assert_eq!(patch["stale"], serde_json::Value::Null);
    assert_eq!(patch["docs"], serde_json::Value::Null);
    assert_eq!(patch["cwd"], "<cwd>\n/w\n</cwd>");
    assert_eq!(patch["preamble"], "More.");
}

#[test]
fn append_prompt_leads_preamble_while_keeping_tools_and_rules() {
    let mut opts = options(&["read"]);
    opts.append_system_prompt = "Custom persona contract.".into();
    opts.context_files =
        vec![ContextFile { path: PathBuf::from("/home/u/.dusk/agent/AGENTS.md"), content: "Style.".into() }];
    opts.sections = vec![
        ("native_memory".into(), "Memory note.".into()),
        ("project_clarification".into(), "Clarify note.".into()),
        ("mcp_servers".into(), "- docs".into()),
    ];
    let sections = build_system_prompt_sections(&opts).unwrap();
    let names: Vec<&str> = sections.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(sections[0], ("preamble".into(), "Custom persona contract.".into()));
    assert!(!sections[0].1.contains("You are Dusk"));
    assert!(!names.contains(&"addendum"));
    assert!(names.contains(&"tools"));
    assert!(names.contains(&"rules"));
    assert!(names.contains(&"project_context"));

    let plain = build_system_prompt_sections(&options(&["read"])).unwrap();
    assert!(plain[0].1.starts_with("You are Dusk, a coding assistant."));
}

#[test]
fn legacy_options_keep_builtin_tool_snippets() {
    let tools = ["read", "bash"].map(String::from).to_vec();
    let context = [ContextFile { path: PathBuf::from("/repo/AGENTS.md"), content: "Use tabs.".into() }];
    let prompt = build_system_prompt(&SystemPromptOptions {
        selected_tools: &tools,
        context_files: &context,
        append_prompt: Some("Extra."),
        ..SystemPromptOptions::new(Path::new("/repo"))
    });
    let env_section = format!("<environment>\n{}\n</environment>", crate::system_prompt::current_environment_text());
    assert!(prompt.starts_with("Extra.\n\n<tools>\n- read: "));
    assert!(!prompt.contains("You are Dusk, a coding assistant."));
    assert!(!prompt.contains("<addendum>"));
    assert!(prompt.contains("- Use bash for file operations like ls, rg, find"));
    assert!(prompt.contains("<project_instructions path=\"/repo/AGENTS.md\">\nUse tabs.\n</project_instructions>"));
    assert!(prompt.ends_with(&format!("<cwd>\n/repo\n</cwd>\n\n{env_section}")));
    let custom = SystemPromptOptions { custom_prompt: Some("Custom."), ..SystemPromptOptions::new(Path::new("/w")) };
    assert_eq!(
        build_system_prompt(&custom),
        format!("Custom.\n\n{}\n\n<cwd>\n/w\n</cwd>\n\n{env_section}", crate::system_prompt::REASONING_LANGUAGE)
    );
}

fn prompt_from_loader(cwd: &Path, agent: &Path, home: &Path, trusted: bool) -> String {
    let mut options = ResourceLoaderOptions::new(cwd, agent);
    options.home = home.to_path_buf();
    options.project_trusted = trusted;
    let mut loader = ResourceLoader::new(options);
    loader.reload();
    let mut prompt = BuildSystemPromptOptions::new(cwd).with_resources(loader.resources());
    prompt.selected_tools = vec!["read".into()];
    prompt.tool_snippets.insert("read".into(), "Read file contents".into());
    render(&prompt)
}

#[test]
fn snapshots_with_system_and_append_system_files() {
    let temp = tempfile::tempdir().unwrap();
    let (agent, cwd, home) = (temp.path().join("agent"), temp.path().join("p"), temp.path().join("home"));
    write(&agent.join("APPEND_SYSTEM.md"), "Global addendum.");
    write(&agent.join("skills/lint/SKILL.md"), "---\nname: lint\ndescription: Lint & fix.\n---\nRun it.");
    std::fs::create_dir_all(&cwd).unwrap();
    let cwd_text = cwd.display().to_string().replace('\\', "/");
    let skill_path = agent.join("skills").join("lint").join("SKILL.md").display().to_string();
    let skills = format!(
        "<skills>\nThe following skills provide specialized instructions for specific tasks.\nUse the read tool to load a skill's file when the task matches its description.\nWhen a skill file references a relative path, resolve it against the skill directory (parent of SKILL.md / dirname of the path) and use that absolute path in tool commands.\n\n<available_skills>\n  <skill>\n    <name>lint</name>\n    <description>Lint &amp; fix.</description>\n    <location>{skill_path}</location>\n  </skill>\n</available_skills>\n</skills>"
    );
    let default_prompt = prompt_from_loader(&cwd, &agent, &home, true);
    let reasoning = crate::system_prompt::REASONING_LANGUAGE;
    let env_section = format!("<environment>\n{}\n</environment>", crate::system_prompt::current_environment_text());
    let head = concat!(
        "Global addendum.\n\n",
        "<tools>\n- read: Read file contents\n\nIn addition to the tools above, you may have access to other custom tools depending on the project. When a tool's schema and this list disagree, the schema wins.\n</tools>\n\n",
        "<rules>\n",
        "- Batch independent read-only tool calls in parallel instead of issuing them sequentially, and read only the lines needed to minimize turns and latency.\n",
        "- Do not claim file contents, symbol behavior, or command output without inspecting or running them first; distinguish verified facts from assumptions.\n",
        "- Debug from root causes using direct code and command evidence before patching; avoid speculative retries when a check fails.\n",
        "- For code changes, locate the relevant implementation, callers, and tests. Follow the project's conventions and keep the change scoped to the task.\n",
        "- Follow scoped project instructions returned by file tools. Check the target directory's project instructions before making edits through the shell.\n",
        "- Ask for explicit confirmation before running destructive, irreversible, or externally visible actions (such as git reset --hard, git push --force, rm -rf, dropping data, publishing, or exposing/committing secrets).\n",
        "- Never modify the user's profile AGENTS.md (global agent instructions file) without explicit user permission. If you want to add, update, or remove profile instructions, ask the user first and state the proposed change.\n",
        "- When asked to implement a change, make it in the workspace and verify it with the relevant project checks. Inspect the diff and report which checks ran, their results, and any remaining gaps. Check whether a later edit requires rerunning a reported check.\n",
        "</rules>\n\n",
    );
    assert!(default_prompt.starts_with(head), "{default_prompt}");
    assert!(!default_prompt.contains("<docs>"), "{default_prompt}");
    let tail = format!("</rules>\n\n{skills}\n\n<cwd>\n{cwd_text}\n</cwd>\n\n{env_section}");
    assert!(default_prompt.ends_with(&tail), "{default_prompt}");

    write(&agent.join("SYSTEM.md"), "Global system.");
    write(&cwd.join(".pi/SYSTEM.md"), "Project system.");
    write(&cwd.join(".pi/APPEND_SYSTEM.md"), "Project addendum.");
    let expected = |system: &str, addendum: &str| {
        format!(
            "{system}\n\n{reasoning}\n\n{skills}\n\n<cwd>\n{cwd_text}\n</cwd>\n\n{env_section}\n\n<addendum>\n{addendum}\n</addendum>"
        )
    };
    assert_eq!(prompt_from_loader(&cwd, &agent, &home, true), expected("Project system.", "Project addendum."));
    assert_eq!(prompt_from_loader(&cwd, &agent, &home, false), expected("Global system.", "Global addendum."));
}

#[test]
fn adds_mcp_preference_rule_only_when_shell_and_mcp_are_both_present() {
    let rule = "Prefer configured MCP server tools over invoking their CLI binaries through the shell when an MCP server covers the task.";
    assert!(!render(&options(&["bash"])).contains(rule));

    let mut with_section = options(&["bash"]);
    with_section.sections = vec![("mcp_servers".into(), "- mcp__docs (tool_search)".into())];
    assert!(render(&with_section).contains(rule));

    let with_direct = options(&["bash", "mcp__docs__search"]);
    assert!(render(&with_direct).contains(rule));

    let mut without_shell = options(&["read"]);
    without_shell.sections = vec![("mcp_servers".into(), "- mcp__docs (tool_search)".into())];
    assert!(!render(&without_shell).contains(rule));
}
