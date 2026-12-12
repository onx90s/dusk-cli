use std::collections::BTreeMap;

use futures::future::join_all;
use pi_agent::{AgentLoopConfig, SharedTool};
use pi_ai::ApiProvider;
use pi_ai::auth::{ApiKeyCredential, Credential, InMemoryCredentialStore};
use pi_ai::providers::faux::{FauxProvider, FauxResponse};
use tokio::time::timeout;

use super::mentions::{AGENT_MENTION, agent_mention_prompt, strip_agent_mentions};
use super::repo::{RepoKind, RepoTool};
use super::worker::{run_worker, worker_context};
use super::*;
use crate::agent_session::{
    AgentSessionServices, CreateAgentSessionOptions, ModelRuntime, ModelRuntimeOptions, NoTools, create_agent_session,
};
use crate::resources::{ResourceLoader, ResourceLoaderOptions};
use crate::session::SessionManager;
use crate::settings::SettingsManager;

const API: &str = "onx-native-subagents-faux";
const TEST_CONCURRENCY: usize = 5;
static FAUX_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[tokio::test]
async fn foreground_tools_unlimited_turns_and_cancel_use_the_native_loop() {
    let _faux = FAUX_LOCK.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config");
    let repo = dir.path().join("repo");
    fs::create_dir(&config).unwrap();
    fs::create_dir(&repo).unwrap();
    fs::write(repo.join("lib.rs"), "first\nrepo evidence\n").unwrap();
    let models_path = config.join("models.json");
    fs::write(
        &models_path,
        json!({"providers":{
            "opencode-go":{"baseUrl":"http://unused", "api":API, "models":[
                {"id":"hungerg-free", "contextWindow":8000, "maxTokens":4000, "reasoning":true},
                {"id":"deepseek-v4.1-flash", "contextWindow":8000, "maxTokens":4000, "reasoning":true}
            ]},
            "test-local":{"baseUrl":"http://unused", "api":API,
                "models":[{"id":"research", "contextWindow":8000, "maxTokens":4000}]}
        }})
        .to_string(),
    )
    .unwrap();
    let credential = || Credential::ApiKey(ApiKeyCredential { key: Some("test-key".into()), env: None });
    let credentials =
        BTreeMap::from([(WORKER_PROVIDER.to_string(), credential()), ("test-local".to_string(), credential())]);
    let model_runtime = Arc::new(
        ModelRuntime::create(ModelRuntimeOptions {
            models_path,
            credentials: Arc::new(InMemoryCredentialStore::new(credentials)),
            oauth: None,
            credential_env: Arc::new(|_: &str| None::<String>),
        })
        .await,
    );
    pi_ai::register_api_provider(API, FauxProvider::new([]));
    let hungerg = model_runtime.get_model(WORKER_PROVIDER, "hungerg-free").unwrap();
    assert_eq!(worker_model(&model_runtime, &hungerg, None, false).unwrap().id, "hungerg-free");
    assert_eq!(worker_model(&model_runtime, &hungerg, None, true).unwrap().id, DEFAULT_WORKER_MODEL);
    assert_eq!(
        worker_model(&model_runtime, &hungerg, Some(DEFAULT_WORKER_MODEL), false).unwrap().id,
        DEFAULT_WORKER_MODEL
    );
    let mut options = ResourceLoaderOptions::new(&repo, &config);
    options.home = dir.path().to_path_buf();
    options.builtin_extensions = vec![EXTENSION_NAME.into()];
    let mut loader = ResourceLoader::new(options);
    loader.reload();
    let model = model_runtime.get_model("test-local", "research").unwrap();
    let services = AgentSessionServices {
        cwd: repo.clone(),
        agent_dir: config,
        settings: Arc::new(SettingsManager::in_memory(json!({}))),
        model_runtime,
        resource_loader: Arc::new(std::sync::Mutex::new(loader)),
        diagnostics: Vec::new(),
    };
    let mut create = CreateAgentSessionOptions::new(services, SessionManager::in_memory(&repo));
    create.model = Some(model);
    let stock = create_agent_session(create.clone()).await.unwrap().session;
    let launcher = stock.tool(TOOL_NAME).unwrap();
    assert!(stock.active_tool_names().contains(&TOOL_NAME.to_string()));
    assert!(launcher.description().contains("use Agent as the first tool call"));
    assert!(stock.system_prompt().contains("Call Agent directly as the first tool call"));
    let mut none = create.clone();
    none.no_tools = Some(NoTools::All);
    let no_tools = create_agent_session(none).await.unwrap().session;
    assert!(no_tools.tool(TOOL_NAME).is_none());
    assert!(!no_tools.system_prompt().contains("Call Agent directly as the first tool call"));
    create.tools = Some(vec![TOOL_NAME.into(), "read".into(), "write".into()]);
    let session = create_agent_session(create).await.unwrap().session;
    assert!(session.active_tool_names().contains(&TOOL_NAME.to_string()));
    let tool = session.tool(TOOL_NAME).unwrap();
    let provider = FauxProvider::new([
        FauxResponse::tool_call("read-1", "read", json!({"path":"lib.rs", "offset":2})),
        FauxResponse::text("Found it (lib.rs:2)."),
        FauxResponse::text("HungerG worker."),
        FauxResponse::tool_call("read-2", "read", json!({"path":"lib.rs"})),
        FauxResponse::text("Finished after the legacy turn cap."),
    ]);
    pi_ai::register_api_provider(API, provider.clone());
    let call = |args, cancel| tool.execute("test", args, cancel, Arc::new(|_| {}));
    let task = json!({"prompt":"Find the evidence", "name":"evidence-review", "run_in_background":false});
    let result = call(task.clone(), CancellationToken::new()).await.unwrap();
    assert_eq!(result.content[0].as_text(), Some("Found it (lib.rs:2)."));
    assert!(result.details.as_ref().is_some_and(|details| details["usage"].is_object()));
    let details = result.details.as_ref().unwrap();
    assert_eq!(details["provider"], "opencode-go");
    assert_eq!(details["model"], "deepseek-v4.1-flash");
    assert_eq!(details["thinking"], "max");
    assert_eq!(details["name"], "evidence-review");
    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].tools.iter().map(|tool| tool.name.as_str()).collect::<Vec<_>>(), ["read"]);
    let [Message::User(prompt)] = requests[0].messages.as_slice() else { panic!("expected a fresh child context") };
    assert_eq!(prompt.content.text(), "Find the evidence");
    assert!(requests[1].messages.iter().any(|message| matches!(message, Message::ToolResult(result)
            if result.content[0].as_text() == Some("2: repo evidence\n"))));
    let selected = call(
        json!({"prompt":"Use HungerG", "model":"hungerg-free", "max_turns":1, "run_in_background":false}),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    assert!(!selected.is_error);
    let details = selected.details.as_ref().unwrap();
    assert_eq!(details["model"], "hungerg-free");
    assert_eq!(details["thinking"], "high");
    assert!(call(json!({"prompt":"No", "model":"other"}), CancellationToken::new()).await.is_err());
    let continued =
        call(json!({"prompt":"Keep working", "max_turns":1, "run_in_background":false}), CancellationToken::new())
            .await
            .unwrap();
    assert!(!continued.is_error);
    let details = continued.details.unwrap();
    assert_eq!(details["status"], "completed");
    assert_eq!(details["turns"], 2);
    assert!(details["maxTurns"].is_null());
    assert_eq!(provider.requests().len(), 5);
    assert!(!session.has_running_subagent());
    assert!(session.subagent_activity(None).is_empty());

    for _ in 0..TEST_CONCURRENCY {
        provider.push(FauxResponse::Hang);
    }
    let baseline = provider.requests().len();
    let cancel = CancellationToken::new();
    let workers = join_all((0..TEST_CONCURRENCY).map(|index| {
        let mut task = task.clone();
        task["name"] = json!(format!("concurrent-review-{index}"));
        call(task, cancel.clone())
    }));
    let check_cancellation = async {
        while provider.requests().len() < baseline + TEST_CONCURRENCY {
            tokio::task::yield_now().await;
        }
        assert!(session.has_running_subagent());
        assert!(!session.subagents.list(&session.session_id()).iter().any(|job| job["status"] == "queued"));
        let rows = session.subagent_activity(None);
        assert_eq!(rows.len(), TEST_CONCURRENCY);
        assert!(rows.iter().all(|row| !row.queued && row.preview.is_none()));
        let selected = &rows[0].id;
        let rows = session.subagent_activity(Some(selected));
        assert!(rows.iter().all(|row| row.preview.is_some() == (row.id == *selected)));
        cancel.cancel();
    };
    let (results, ()) =
        timeout(Duration::from_secs(5), async { tokio::join!(workers, check_cancellation) }).await.unwrap();
    assert!(results.into_iter().all(|result| result.unwrap().details.unwrap()["status"] == "stopped"));
    assert!(!session.has_running_subagent());
    assert_eq!(provider.requests().len(), baseline + TEST_CONCURRENCY);
    pi_ai::unregister_api_provider(API);
}

#[test]
fn workers_use_the_highest_supported_effort_without_an_override() {
    let mut model =
        Model { id: "hungerg-free".into(), provider: WORKER_PROVIDER.into(), reasoning: true, ..Model::default() };
    assert_eq!(worker_thinking(&model), ThinkingLevel::High);
    model.reasoning = false;
    assert_eq!(worker_thinking(&model), ThinkingLevel::Off);
    model.reasoning = true;
    model.thinking_level_map = Some(BTreeMap::from([("high".into(), None), ("max".into(), Some("max".into()))]));
    assert_eq!(worker_thinking(&model), ThinkingLevel::Max);
}

#[test]
fn agent_mentions_require_token_boundaries() {
    let text = "@agent, @agent! foo@agent @agents (@agent)";
    let ranges = agent_mention_ranges(text);
    assert_eq!(ranges.len(), 3);
    assert!(ranges.iter().all(|range| &text[range.clone()] == AGENT_MENTION));
    assert_eq!(strip_agent_mentions(text, &ranges), ", ! foo@agent @agents ()");
    let data = "@agent\n```text\n@agent\n```\n<skill name=\"x\">\n@agent\n</skill>\n@agent";
    assert_eq!(agent_mention_ranges(data).len(), 2);
}

#[test]
fn agent_mention_tasks_are_not_truncated() {
    let base = "x".repeat(16 * 1024);
    let prompt = agent_mention_prompt(&base, 1, 2);
    assert!(prompt.ends_with(&base));
    assert!(!prompt.contains("[task truncated]"));
}

async fn two_providers() -> (tempfile::TempDir, CreateAgentSessionOptions) {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config");
    let repo = dir.path().join("repo");
    fs::create_dir(&config).unwrap();
    fs::create_dir(&repo).unwrap();
    let models_path = config.join("models.json");
    fs::write(
        &models_path,
        json!({"providers":{
            "opencode-go":{"baseUrl":"http://unused", "api":API, "models":[
                {"id":"hungerg-free", "contextWindow":8000, "maxTokens":4000, "reasoning":true},
                {"id":"deepseek-v4.1-flash", "contextWindow":8000, "maxTokens":4000, "reasoning":true}
            ]},
            "test-local":{"baseUrl":"http://unused", "api":API,
                "models":[{"id":"research", "contextWindow":8000, "maxTokens":4000}]}
        }})
        .to_string(),
    )
    .unwrap();
    let credential = || Credential::ApiKey(ApiKeyCredential { key: Some("test-key".into()), env: None });
    let credentials =
        BTreeMap::from([(WORKER_PROVIDER.to_string(), credential()), ("test-local".to_string(), credential())]);
    let runtime = Arc::new(
        ModelRuntime::create(ModelRuntimeOptions {
            models_path,
            credentials: Arc::new(InMemoryCredentialStore::new(credentials)),
            oauth: None,
            credential_env: Arc::new(|_: &str| None::<String>),
        })
        .await,
    );
    let mut options = ResourceLoaderOptions::new(&repo, &config);
    options.home = dir.path().to_path_buf();
    options.builtin_extensions = vec![EXTENSION_NAME.into()];
    let mut loader = ResourceLoader::new(options);
    loader.reload();
    let model = runtime.get_model("test-local", "research").unwrap();
    let services = AgentSessionServices {
        cwd: repo,
        agent_dir: config,
        settings: Arc::new(SettingsManager::in_memory(json!({}))),
        model_runtime: runtime,
        resource_loader: Arc::new(std::sync::Mutex::new(loader)),
        diagnostics: Vec::new(),
    };
    let sessions = dir.path().join("sessions");
    let mut create = CreateAgentSessionOptions::new(services, SessionManager::create(dir.path(), Some(&sessions)));
    create.model = Some(model);
    (dir, create)
}

#[tokio::test]
async fn native_agent_cwd_selects_read_only_root() {
    let _faux = FAUX_LOCK.lock().await;
    let (dir, create) = two_providers().await;
    let snapshot = dir.path().join("snapshot");
    fs::create_dir(&snapshot).unwrap();
    fs::write(snapshot.join("evidence.txt"), "snapshot evidence\n").unwrap();
    let session = create_agent_session(create).await.unwrap().session;
    let provider = FauxProvider::new([
        FauxResponse::tool_call("read-1", "read", json!({"path":"evidence.txt"})),
        FauxResponse::text("Verified snapshot evidence."),
    ]);
    pi_ai::register_api_provider(API, provider.clone());
    let tool = session.tool(TOOL_NAME).unwrap();
    let call = |args| tool.execute("cwd-test", args, CancellationToken::new(), Arc::new(|_| {}));
    let result = call(json!({
        "prompt":"Read the snapshot evidence",
        "cwd": snapshot.to_str().unwrap(),
        "run_in_background": false
    }))
    .await
    .unwrap();
    assert_eq!(result.content[0].as_text(), Some("Verified snapshot evidence."));
    assert!(provider.requests()[0].tools.iter().any(|tool| tool.name == "read"));
    assert!(provider.requests()[1].messages.iter().any(|message| matches!(message, Message::ToolResult(result)
            if result.content[0].as_text().is_some_and(|text| text.contains("snapshot evidence")))));

    for invalid in [
        json!({"prompt":"relative", "cwd":"snapshot"}),
        json!({"prompt":"file", "cwd": snapshot.join("evidence.txt").to_str().unwrap()}),
        json!({"prompt":"missing", "cwd": dir.path().join("missing").to_str().unwrap()}),
    ] {
        assert!(call(invalid).await.is_err());
    }
    pi_ai::unregister_api_provider(API);
}

#[tokio::test]
async fn the_worker_can_choose_its_name_and_keep_it_in_saved_results() {
    let _faux = FAUX_LOCK.lock().await;
    let (_dir, create) = two_providers().await;
    let session = create_agent_session(create.clone()).await.unwrap().session;
    let provider = FauxProvider::new([
        FauxResponse::tool_call("name-1", manager::NAME_TOOL, json!({"name":"Parser-Audit"})),
        FauxResponse::text("Found an inactive parser option."),
    ]);
    pi_ai::register_api_provider(API, provider.clone());
    let tool = session.tool(TOOL_NAME).unwrap();
    let result = tool
        .execute(
            "choose-name",
            json!({"prompt":"Inspect the parser", "run_in_background":false}),
            CancellationToken::new(),
            Arc::new(|_| {}),
        )
        .await
        .unwrap();
    assert!(!result.is_error, "{:?}", result.content);
    let details = result.details.unwrap();
    assert_eq!(details["name"], "Parser-Audit");
    let transcript = SessionManager::open(Path::new(details["transcript"].as_str().unwrap())).unwrap();
    assert_eq!(transcript.session_name().as_deref(), Some("Parser-Audit"));
    assert_eq!(session.subagents.previous(&session, "parser-audit").unwrap().details.unwrap()["id"], details["id"]);

    let reopened = create_agent_session(create).await.unwrap().session;
    let tool = reopened.tool(TOOL_NAME).unwrap();
    let duplicate = tool
        .execute(
            "duplicate",
            json!({"prompt":"Inspect again", "name":"parser-audit", "run_in_background":false}),
            CancellationToken::new(),
            Arc::new(|_| {}),
        )
        .await
        .unwrap_err();
    assert!(duplicate.to_string().contains("already in use"));
    assert_eq!(provider.requests().len(), 2);
    pi_ai::unregister_api_provider(API);
}

#[tokio::test]
async fn agent_mentions_queue_one_worker_per_occurrence() {
    let _faux = FAUX_LOCK.lock().await;
    let (_dir, mut create) = two_providers().await;
    let primary = FauxProvider::new([
        FauxResponse::text("I received the findings."),
        FauxResponse::text("I received the remaining findings."),
    ]);
    let primary_stream = primary.clone();
    create.stream_fn = Some(Arc::new(move |model, context, options| primary_stream.stream(model, context, options)));
    let session = create_agent_session(create).await.unwrap().session;
    let provider = FauxProvider::new([FauxResponse::text("first finding"), FauxResponse::text("second finding")]);
    pi_ai::register_api_provider(API, provider.clone());

    let expanded = session.expand_agent_mentions("Analyze @agent and @agent").await;
    assert!(expanded.starts_with("Analyze  and"));
    assert!(expanded.contains("count=\"2\""));
    assert!(expanded.contains("model=\"deepseek-v4.1-flash\""));
    assert!(!expanded.contains("first finding"));
    timeout(Duration::from_secs(5), session.wait_for_subagent_delivery()).await.unwrap();
    assert_eq!(provider.requests().len(), 2);
    assert!(
        primary
            .requests()
            .iter()
            .any(|request| serde_json::to_string(&request.messages).unwrap().contains("first finding"))
    );
    let usage = session
        .session_manager()
        .get_branch(None)
        .into_iter()
        .filter(|entry| matches!(entry.data(), crate::session::EntryData::Usage(usage) if usage.kind == "subagent"))
        .count();
    assert_eq!(usage, 2);
    pi_ai::unregister_api_provider(API);
}

#[tokio::test]
async fn background_delivers_automatically_and_reopens_saved_child() {
    let _faux = FAUX_LOCK.lock().await;
    let (_dir, mut create) = two_providers().await;
    let worker = FauxProvider::with_delay(
        [FauxResponse::text("Private worker finding"), FauxResponse::text("Continued work")],
        Duration::from_millis(80),
    );
    pi_ai::register_api_provider(API, worker.clone());
    let primary = FauxProvider::new([FauxResponse::text("I received the worker findings.")]);
    let primary_stream = primary.clone();
    create.stream_fn = Some(Arc::new(move |model, context, options| primary_stream.stream(model, context, options)));
    let session = create_agent_session(create.clone()).await.unwrap().session;
    let tool = session.tool(TOOL_NAME).unwrap();
    let parent_cancel = CancellationToken::new();
    let queued = tool
        .execute(
            "delegation",
            json!({"prompt":"Find the evidence", "name":"research", "model":"hungerg-free"}),
            parent_cancel.clone(),
            Arc::new(|_| {}),
        )
        .await
        .unwrap();
    parent_cancel.cancel();
    let details = queued.details.unwrap();
    let id = details["id"].as_str().unwrap();
    assert_eq!(details["status"], "queued");
    let get = session.tool("get_subagent_result").unwrap();
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    assert!(get.execute("wait", json!({"id":"research","wait":true}), cancelled, Arc::new(|_| {})).await.is_err());
    timeout(Duration::from_secs(5), async {
        while primary.requests().is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        session.wait_for_idle().await;
    })
    .await
    .unwrap();
    let recorded = primary.requests();
    assert_eq!(recorded.len(), 1);
    let request = serde_json::to_string(&recorded[0].messages).unwrap();
    assert!(request.contains("Private worker finding"));
    assert!(!request.contains("\"role\":\"toolResult\""));
    let saved = session.subagents.previous(&session, id).unwrap();
    let transcript = saved.details.as_ref().unwrap()["transcript"].as_str().unwrap();
    assert!(Path::new(transcript).is_file());
    create.session_manager = SessionManager::open(&session.session_file().unwrap()).unwrap();
    let reopened = create_agent_session(create).await.unwrap().session;
    let restored = reopened.subagents.previous(&reopened, id).unwrap();
    assert_eq!(restored.content[0].as_text(), Some("Private worker finding"));
    let resumed = reopened
        .tool(TOOL_NAME)
        .unwrap()
        .execute(
            "continue",
            json!({"prompt":"Continue your previous work", "resume":id, "run_in_background":false}),
            CancellationToken::new(),
            Arc::new(|_| {}),
        )
        .await
        .unwrap();
    assert_eq!(resumed.content[0].as_text(), Some("Continued work"));
    let requests = worker.requests();
    let follow_up = serde_json::to_string(&requests[1].messages).unwrap();
    assert!(follow_up.contains("Private worker finding"));
    let count = reopened
        .session_manager()
        .get_branch(None)
        .iter()
        .filter(|entry| matches!(entry.data(), crate::session::EntryData::Usage(usage) if usage.kind == "subagent"))
        .count();
    assert_eq!(count, 2);
    pi_ai::unregister_api_provider(API);
}

#[test]
fn repository_paths_accept_absolute_paths_inside_root() {
    let repo = tempfile::tempdir().unwrap();
    let root = Arc::new(repo.path().canonicalize().unwrap());
    let file = root.join("src/lib.rs");
    fs::create_dir(root.join("src")).unwrap();
    fs::write(&file, "evidence\n").unwrap();

    let tool = RepoTool { kind: RepoKind::Read, root: root.clone() };
    assert_eq!(tool.path(root.to_str().unwrap()).unwrap(), *root);
    assert_eq!(tool.path(file.to_str().unwrap()).unwrap(), file);
}

#[test]
fn repository_paths_reject_absolute_paths_outside_root() {
    let dir = tempfile::tempdir().unwrap();
    let parent = dir.path().canonicalize().unwrap();
    let root = Arc::new(parent.join("repo"));
    let sibling = parent.join("repo-sibling");
    fs::create_dir(root.as_path()).unwrap();
    fs::create_dir(&sibling).unwrap();

    let tool = RepoTool { kind: RepoKind::Read, root: root.clone() };
    let expected = format!("Absolute repository path must stay inside {}", root.display());
    for path in [&parent, &sibling] {
        assert_eq!(tool.path(path.to_str().unwrap()).unwrap_err().to_string(), expected);
    }
}

#[test]
fn repository_paths_reject_restricted_components_and_symlinks() {
    let repo = tempfile::tempdir().unwrap();
    let root = Arc::new(repo.path().canonicalize().unwrap());
    fs::create_dir(root.join("src")).unwrap();
    fs::create_dir(root.join(".git")).unwrap();
    fs::create_dir(root.join(".pi")).unwrap();

    let tool = RepoTool { kind: RepoKind::Read, root: root.clone() };
    let sep = std::path::MAIN_SEPARATOR;
    for path in [format!("src{sep}.."), ".pi".into(), ".git".into()] {
        assert!(tool.path(&path).is_err());
        assert!(tool.path(&format!("{}{sep}{path}", root.display())).is_err());
    }
    #[cfg(unix)]
    {
        let link = root.join("link");
        std::os::unix::fs::symlink(root.as_path(), &link).unwrap();
        assert!(tool.path("link").is_err());
        assert!(tool.path(link.to_str().unwrap()).is_err());
    }
}

#[tokio::test]
async fn repository_read_reports_the_applied_line_limit_when_truncated() {
    let repo = tempfile::tempdir().unwrap();
    let root = Arc::new(repo.path().canonicalize().unwrap());
    fs::write(root.join("lines.txt"), "evidence\n".repeat(51)).unwrap();
    let tool = RepoTool { kind: RepoKind::Read, root };
    let read = |args| tool.execute("test", args, CancellationToken::new(), Arc::new(|_| {}));

    let explicit = read(json!({"path":"lines.txt", "limit":2})).await.unwrap();
    assert_eq!(
        explicit.content[0].as_text(),
        Some("1: evidence\n2: evidence\n\n[inspection limit reached: 2 lines; retry with a larger limit]")
    );

    let default = read(json!({"path":"lines.txt"})).await.unwrap();
    let text = default.content[0].as_text().unwrap();
    assert!(text.ends_with("50: evidence\n\n[inspection limit reached: 50 lines; retry with a larger limit]"));
    assert!(!text.contains("51: evidence"));

    let full = read(json!({"path":"lines.txt", "limit":51})).await.unwrap();
    let text = full.content[0].as_text().unwrap();
    assert!(text.ends_with("51: evidence\n"));
    assert!(!text.contains("[inspection limit reached:"));
}

#[tokio::test]
async fn worktree_uses_committed_content_and_keeps_dirty_checkout() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    fs::create_dir(&repo).unwrap();
    let git = |args: &[&str]| {
        let result = std::process::Command::new("git").current_dir(&repo).args(args).output().unwrap();
        assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));
    };
    git(&["init", "-q"]);
    fs::write(repo.join("sample"), "committed").unwrap();
    git(&["add", "sample"]);
    git(&["-c", "user.name=Pi test", "-c", "user.email=pi@example.test", "commit", "-m", "fixture"]);
    fs::write(repo.join("sample"), "working tree").unwrap();
    let workers = dir.path().join("worktrees");
    let clean = worktree::Worktree::create(&repo, &workers, "clean").await.unwrap();
    assert_eq!(fs::read_to_string(clean.cwd().join("sample")).unwrap(), "committed");
    assert_eq!(clean.finish().await.unwrap()["removed"], true);
    assert!(!clean.cwd().exists());
    let dirty = worktree::Worktree::create(&repo, &workers, "dirty").await.unwrap();
    fs::write(dirty.cwd().join("sample"), "worker change").unwrap();
    let result = dirty.finish().await.unwrap();
    assert_eq!(result["branch"], "pi-agent-dirty");
    assert_eq!(result["dirty"], true);
    assert_eq!(fs::read_to_string(dirty.cwd().join("sample")).unwrap(), "worker change");
    assert_eq!(fs::read_to_string(repo.join("sample")).unwrap(), "working tree");
    assert!(worktree::Worktree::create(dir.path(), &workers, "outside").await.is_err());
}

#[tokio::test]
async fn workflow_reuses_successful_nodes_after_a_failed_gate() {
    let _faux = FAUX_LOCK.lock().await;
    let (_dir, create) = two_providers().await;
    let cwd = create.services.cwd.clone();
    let workflows = cwd.join(".pi/workflows");
    fs::create_dir_all(&workflows).unwrap();
    let path = workflows.join("review.json");
    let mut manifest = json!({
        "version":1,"name":"review","description":"Verify",
        "nodes":[
          {"id":"inspect","type":"agent","task":{"prompt":"Inspect"}},
          {"id":"gate","type":"gate","command":["false"]},
          {"id":"after","type":"agent","needs":["gate"],"task":{"prompt":"Follow up"}},
          {"id":"result","type":"join","needs":["inspect","after"]}
        ]
    });
    fs::write(&path, manifest.to_string()).unwrap();
    let session = create_agent_session(create).await.unwrap().session;
    let provider = FauxProvider::new([FauxResponse::text("inspection output"), FauxResponse::text("after gate")]);
    pi_ai::register_api_provider(API, provider.clone());
    let first = session.run_subagent_workflow("review", None).await.unwrap();
    assert!(first["failed"].as_u64().unwrap() >= 1);
    assert_eq!(provider.requests().len(), 1);
    manifest["nodes"][1]["command"] = json!(["true"]);
    fs::write(&path, manifest.to_string()).unwrap();
    let second = session.run_subagent_workflow("review", first["runId"].as_str()).await.unwrap();
    assert_eq!(second["failed"], 0);
    assert_eq!(provider.requests().len(), 2);
    assert_eq!(first["nodes"]["inspect"], second["nodes"]["inspect"]);
    pi_ai::unregister_api_provider(API);
}

#[tokio::test]
async fn cancelled_worker_keeps_completed_turn_usage_and_text() {
    let dir = tempfile::tempdir().unwrap();
    let root = Arc::new(dir.path().to_path_buf());
    fs::write(root.join("evidence.txt"), "evidence").unwrap();
    let mut first = FauxResponse::tool_call("read-1", "read", json!({"path":"evidence.txt"}));
    if let FauxResponse::Message { content, .. } = &mut first {
        content.insert(0, ContentBlock::text("Partial finding"));
    }
    let provider = FauxProvider::new([first, FauxResponse::Hang]);
    let mut config = AgentLoopConfig::new(FauxProvider::model());
    let captured = provider.clone();
    config.stream_fn = Some(Arc::new(move |model, context, options| captured.stream(model, context, options)));
    let tool: SharedTool = Arc::new(RepoTool { kind: RepoKind::Read, root });
    let transcript = SessionManager::in_memory(dir.path());
    let task = serde_json::from_value(json!({"prompt":"Find evidence"})).unwrap();
    let context = worker_context(&task, None, vec![tool], Vec::new(), dir.path());
    let (_session_dir, create) = two_providers().await;
    let session = create_agent_session(create).await.unwrap().session;
    let job = session.subagents.admit(&session, &task, &config.model, ThinkingLevel::High, false).unwrap();
    let cancel = job.cancel.clone();
    let owner = Arc::downgrade(&session);
    let worker = tokio::spawn(async move { run_worker(task, context, transcript, config, job, owner).await.unwrap() });
    while provider.requests().len() < 2 {
        tokio::task::yield_now().await;
    }
    cancel.cancel();
    let result = timeout(Duration::from_secs(5), worker).await.unwrap().unwrap();
    assert_eq!(result.details.as_ref().unwrap()["status"], "stopped");
    assert!(result.content[0].as_text().unwrap().contains("Partial finding"));
    assert!(result.usage.unwrap().total_tokens > 0);
    assert_eq!(provider.requests().len(), 2);
}

#[test]
fn worker_prompt_states_the_path_and_limit_convention() {
    let dir = tempfile::tempdir().unwrap();
    let root = Arc::new(dir.path().canonicalize().unwrap());
    let tool: SharedTool = Arc::new(RepoTool { kind: RepoKind::Grep, root });
    let task = serde_json::from_value(json!({"prompt":"Find evidence"})).unwrap();
    let context = worker_context(&task, None, vec![tool], Vec::new(), dir.path());
    let prompt = context.system_prompt.as_deref().unwrap();
    assert!(prompt.contains(&dir.path().display().to_string()));
    assert!(prompt.contains("relative to"));
    assert!(prompt.contains("[inspection limit reached]"));
    assert!(prompt.contains("a narrower \"pattern\""));
}

#[tokio::test]
async fn worker_requests_remain_unlimited_without_a_cost_cap() {
    let (_dir, create) = two_providers().await;
    let session = create_agent_session(create).await.unwrap().session;
    let budget = budget::Budget::default();
    let model = Model { context_window: 16_000_000, ..Default::default() };
    assert_eq!(budget.reserve_request(&session, "a", &[], 5_000_000, &model), Ok(5_000_000));
    assert_eq!(budget.reserve_request(&session, "b", &[], 5_000_000, &model), Ok(5_000_000));
    let constrained = Model { context_window: 1_000, ..Default::default() };
    assert!(budget.reserve_request(&session, "a", &[], 2_000, &constrained).is_err());
}

#[tokio::test]
async fn custom_worker_applies_tool_policy_and_validates_structured_output() {
    let _faux = FAUX_LOCK.lock().await;
    let (_dir, create) = two_providers().await;
    let definitions = create.services.cwd.join(".pi/agents");
    fs::create_dir_all(&definitions).unwrap();
    fs::write(
        definitions.join("audit.md"),
        concat!(
            "---\nname: audit\ndescription: Audit source\n",
            "model: opencode-go/hungerg-free\ntools: read, grep\n",
            "disallowed_tools: grep\nrun_in_background: false\n---\n",
            "Inspect the source repository."
        ),
    )
    .unwrap();
    fs::write(definitions.join("disabled.md"), "---\nname: disabled\ndescription: Disabled\nenabled: false\n---\n")
        .unwrap();
    let session = create_agent_session(create).await.unwrap().session;
    let provider =
        FauxProvider::new([FauxResponse::text(r#"{"ok":"wrong type"}"#), FauxResponse::text(r#"{"ok":true}"#)]);
    pi_ai::register_api_provider(API, provider.clone());
    let tool = session.tool(TOOL_NAME).unwrap();
    let schema = json!({"type":"object","required":["ok"],"properties":{"ok":{"type":"boolean"}}});
    let mut args = json!({"prompt":"Audit", "name":"audit-source", "subagent_type":"audit","structured_output":schema});
    let invoke = |args| tool.execute("custom", args, CancellationToken::new(), Arc::new(|_| {}));
    let bad = invoke(args.clone()).await.unwrap();
    assert!(bad.is_error);
    let details = bad.details.unwrap();
    assert_eq!(details["model"], "hungerg-free");
    assert_eq!(details["status"], "invalid_output");
    args["name"] = json!("audit-structure");
    let good = invoke(args).await.unwrap();
    assert_eq!(good.structured_content, Some(json!({"ok":true})));
    for request in provider.requests() {
        assert_eq!(request.tools.iter().map(|tool| tool.name.as_str()).collect::<Vec<_>>(), ["read"]);
    }
    let disabled = invoke(json!({"prompt":"Audit","subagent_type":"disabled"})).await.unwrap_err();
    assert!(disabled.to_string().contains("disabled"));
    let unknown = invoke(json!({"prompt":"Audit","subagent_type":"unknown"})).await.unwrap_err();
    assert!(unknown.to_string().contains("Unknown subagent type"));
    pi_ai::unregister_api_provider(API);
}

#[test]
fn oversized_result_is_preserved_in_full() {
    let root = tempfile::tempdir().unwrap();
    let id = crate::session::ids::uuid_v7();
    let full = "ação\n".repeat(3000);
    let mut result = AgentToolResult::text(&full).with_details(json!({"status":"completed"}));
    store::save_result(Some(root.path()), &id, &mut result, None).unwrap();
    assert_eq!(result.content[0].as_text(), Some(full.as_str()));
    let details = result.details.as_ref().unwrap();
    assert!(details.get("artifact").is_none());
    assert!(details.get("truncated").is_none());
    assert_eq!(store::result(root.path(), &id).unwrap(), Some(result));
}

#[tokio::test]
async fn cheapest_subscription_worker_prefers_opencode_deepseek_and_respects_toggle() {
    let dir = tempfile::tempdir().unwrap();
    let models_path = dir.path().join("models.json");
    fs::write(
        &models_path,
        json!({"providers":{
            "opencode-go":{"baseUrl":"http://unused", "api":"openai-completions", "models":[
                {"id":"beam-free", "contextWindow":128000, "maxTokens":8192, "cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0}},
                {"id":"deepseek-v4.1-flash", "contextWindow":128000, "maxTokens":8192, "reasoning":true, "cost":{"input":0.15,"output":0.6,"cacheRead":0.003,"cacheWrite":0}},
                {"id":"glm-5.3", "contextWindow":128000, "maxTokens":8192, "reasoning":true, "cost":{"input":1.4,"output":4.4,"cacheRead":0.26,"cacheWrite":0}}
            ]},
            "anthropic":{"baseUrl":"http://unused", "api":"anthropic-messages", "models":[
                {"id":"claude-opus-5-5", "contextWindow":200000, "maxTokens":16000, "reasoning":true, "cost":{"input":4.0,"output":20.0,"cacheRead":0.2,"cacheWrite":5.0}},
                {"id":"claude-haiku-5-5", "contextWindow":200000, "maxTokens":16000, "reasoning":true, "cost":{"input":0.1,"output":0.5,"cacheRead":0.01,"cacheWrite":0.125}}
            ]},
            "openai-codex":{"baseUrl":"http://unused", "api":"openai-codex-responses", "models":[
                {"id":"gpt-6-astra", "contextWindow":200000, "maxTokens":16000, "reasoning":true, "cost":{"input":10.0,"output":50.0,"cacheRead":1.0,"cacheWrite":12.5}},
                {"id":"gpt-6-luna", "contextWindow":200000, "maxTokens":16000, "reasoning":true, "cost":{"input":0.1,"output":0.5,"cacheRead":0.01,"cacheWrite":0.125}}
            ]}
        }})
        .to_string(),
    )
    .unwrap();
    let key = || Credential::ApiKey(ApiKeyCredential { key: Some("k".into()), env: None });

    // 1. OpenCode Go + Anthropic configured: OpenCode Go deepseek-v4.1-flash always wins when enabled.
    let runtime = ModelRuntime::create(ModelRuntimeOptions {
        models_path: models_path.clone(),
        credentials: Arc::new(InMemoryCredentialStore::new(BTreeMap::from([
            ("opencode-go".into(), key()),
            ("anthropic".into(), key()),
        ]))),
        oauth: None,
        credential_env: Arc::new(|_: &str| None::<String>),
    })
    .await;
    let opus = runtime.get_model("anthropic", "claude-opus-5-5").unwrap();
    let picked = worker_model(&runtime, &opus, None, true).unwrap();
    assert_eq!((picked.provider.as_str(), picked.id.as_str()), ("opencode-go", "deepseek-v4.1-flash"));
    // When disabled in settings, inherits the parent model.
    let disabled = worker_model(&runtime, &opus, None, false).unwrap();
    assert_eq!((disabled.provider.as_str(), disabled.id.as_str()), ("anthropic", "claude-opus-5-5"));
    // Explicit override always wins even when cheapest mode is enabled.
    let explicit = worker_model(&runtime, &opus, Some("anthropic/claude-haiku-5-5"), true).unwrap();
    assert_eq!((explicit.provider.as_str(), explicit.id.as_str()), ("anthropic", "claude-haiku-5-5"));

    // 2. Without OpenCode Go, falls back to the cheapest configured subscription model (Haiku).
    let anthropic_only = ModelRuntime::create(ModelRuntimeOptions {
        models_path: models_path.clone(),
        credentials: Arc::new(InMemoryCredentialStore::new(BTreeMap::from([("anthropic".into(), key())]))),
        oauth: None,
        credential_env: Arc::new(|_: &str| None::<String>),
    })
    .await;
    let picked = worker_model(&anthropic_only, &opus, None, true).unwrap();
    assert_eq!((picked.provider.as_str(), picked.id.as_str()), ("anthropic", "claude-haiku-5-5"));

    // 3. Only OpenAI Codex configured -> picks cheapest Codex model (gpt-6-luna).
    let codex_only = ModelRuntime::create(ModelRuntimeOptions {
        models_path,
        credentials: Arc::new(InMemoryCredentialStore::new(BTreeMap::from([("openai-codex".into(), key())]))),
        oauth: None,
        credential_env: Arc::new(|_: &str| None::<String>),
    })
    .await;
    let astra = codex_only.get_model("openai-codex", "gpt-6-astra").unwrap();
    let picked = worker_model(&codex_only, &astra, None, true).unwrap();
    assert_eq!((picked.provider.as_str(), picked.id.as_str()), ("openai-codex", "gpt-6-luna"));
}

#[test]
fn custom_definition_prompt_modes_prioritize_agent_instructions() {
    let dir = tempfile::tempdir().unwrap();
    let root = Arc::new(dir.path().canonicalize().unwrap());
    let tool: SharedTool = Arc::new(RepoTool { kind: RepoKind::Read, root });
    let task: Task = serde_json::from_value(json!({"prompt": "Inspect"})).unwrap();

    let replace_def: registry::Definition = serde_json::from_value(json!({
        "name": "custom-replace",
        "description": "Custom persona",
        "prompt_mode": "replace"
    }))
    .unwrap();
    let replace_def = registry::Definition { body: "You are a specialized persona.".into(), ..replace_def };
    let replaced = worker_context(&task, Some(replace_def), vec![tool.clone()], Vec::new(), dir.path());
    let prompt = replaced.system_prompt.as_deref().unwrap();
    assert!(prompt.starts_with("You are a specialized persona."));
    assert!(!prompt.contains("You are a read-only repository worker."));
    assert!(prompt.contains("<runtime_constraints>"));
    assert!(prompt.contains("[inspection limit reached]"));

    let append_def: registry::Definition = serde_json::from_value(json!({
        "name": "custom-append",
        "description": "Custom persona",
        "prompt_mode": "append"
    }))
    .unwrap();
    let append_def = registry::Definition { body: "Respond using strict custom format.".into(), ..append_def };
    let appended = worker_context(&task, Some(append_def), vec![tool], Vec::new(), dir.path());
    let prompt = appended.system_prompt.as_deref().unwrap();
    assert!(prompt.starts_with("You are a read-only repository worker."));
    assert!(prompt.contains("<agent_instructions>"));
    assert!(prompt.contains("Respond using strict custom format."));
    assert!(prompt.contains("these instructions take precedence"));
}

#[tokio::test]
async fn worker_model_resolves_natural_names_and_keeps_deepseek_default() {
    let dir = tempfile::tempdir().unwrap();
    let models_path = dir.path().join("models.json");
    fs::write(
        &models_path,
        json!({"providers":{
            "opencode-go":{"baseUrl":"http://unused", "api":"openai-completions", "models":[
                {"id":"deepseek-v4.1-flash", "name":"DeepSeek V4.1 Flash", "contextWindow":128000, "maxTokens":8192, "reasoning":true, "cost":{"input":0.15,"output":0.6,"cacheRead":0.003,"cacheWrite":0}},
                {"id":"deepseek-v4-pro", "name":"DeepSeek V4 Pro", "contextWindow":128000, "maxTokens":8192, "reasoning":true, "cost":{"input":1.0,"output":3.0,"cacheRead":0.1,"cacheWrite":0}},
                {"id":"qwen4-max", "name":"Qwen 4 Max", "contextWindow":128000, "maxTokens":8192, "reasoning":true, "cost":{"input":1.0,"output":3.0,"cacheRead":0.1,"cacheWrite":0}}
            ]},
            "anthropic":{"baseUrl":"http://unused", "api":"anthropic-messages", "models":[
                {"id":"claude-opus-5", "name":"Claude Opus 5", "contextWindow":200000, "maxTokens":16000, "reasoning":true, "cost":{"input":4.0,"output":20.0,"cacheRead":0.2,"cacheWrite":5.0}},
                {"id":"claude-opus-5-5", "name":"Claude Opus 5.5", "contextWindow":200000, "maxTokens":16000, "reasoning":true, "cost":{"input":4.0,"output":20.0,"cacheRead":0.2,"cacheWrite":5.0}},
                {"id":"claude-sonnet-5-5", "name":"Claude Sonnet 5.5", "contextWindow":200000, "maxTokens":16000, "reasoning":true, "cost":{"input":3.0,"output":15.0,"cacheRead":0.2,"cacheWrite":3.75}},
                {"id":"claude-opus-4-5-20251101", "name":"Claude Opus 4.5", "contextWindow":200000, "maxTokens":16000, "reasoning":true, "cost":{"input":4.0,"output":20.0,"cacheRead":0.2,"cacheWrite":5.0}}
            ]},
            "openai-codex":{"baseUrl":"http://unused", "api":"openai-codex-responses", "models":[
                {"id":"gpt-6.2-astra", "name":"GPT-6.2 Astra", "contextWindow":200000, "maxTokens":16000, "reasoning":true, "cost":{"input":2.0,"output":8.0,"cacheRead":0.2,"cacheWrite":0}},
                {"id":"gpt-6.2-sol", "name":"GPT-6.2 Sol", "contextWindow":500000, "maxTokens":16000, "reasoning":true, "cost":{"input":2.0,"output":8.0,"cacheRead":0.2,"cacheWrite":0}}
            ]},
            "opencode":{"baseUrl":"http://unused", "api":"openai-completions", "models":[
                {"id":"deepseek-v4.1-flash", "name":"DeepSeek V4.1 Flash", "contextWindow":128000, "maxTokens":8192, "reasoning":true},
                {"id":"deepseek-v4.1-flash-free", "name":"DeepSeek V4.1 Flash Free", "contextWindow":128000, "maxTokens":8192, "reasoning":true},
                {"id":"deepseek-v4.1-flash-ultra-fast", "name":"DeepSeek V4.1 Flash Ultra Fast", "contextWindow":128000, "maxTokens":8192, "reasoning":true},
                {"id":"claude-opus-5-5", "name":"Claude Opus 5.5", "contextWindow":200000, "maxTokens":16000, "reasoning":true},
                {"id":"claude-sonnet-5-5", "name":"Claude Sonnet 5.5", "contextWindow":200000, "maxTokens":16000, "reasoning":true},
                {"id":"gemini-4-neon", "name":"Gemini 4 Neon", "contextWindow":1000000, "maxTokens":65536, "reasoning":true}
            ]},
            "google-antigravity":{"baseUrl":"acp://antigravity", "api":"antigravity-acp", "models":[
                {"id":"claude-opus-5-5", "name":"Claude Opus 5.5", "contextWindow":200000, "maxTokens":16000, "reasoning":true},
                {"id":"gemini-4-neon", "name":"Gemini 4 Neon", "contextWindow":1000000, "maxTokens":65536, "reasoning":true}
            ]},
            "xai":{"baseUrl":"http://unused", "api":"openai-completions", "models":[
                {"id":"grok-4.7", "name":"Grok 4.7", "contextWindow":256000, "maxTokens":16000, "reasoning":true}
            ]}
        }})
        .to_string(),
    )
    .unwrap();
    let key = || Credential::ApiKey(ApiKeyCredential { key: Some("k".into()), env: None });
    let runtime = ModelRuntime::create(ModelRuntimeOptions {
        models_path,
        credentials: Arc::new(InMemoryCredentialStore::new(BTreeMap::from([
            ("opencode-go".into(), key()),
            ("anthropic".into(), key()),
            ("openai-codex".into(), key()),
            ("opencode".into(), key()),
            ("google-antigravity".into(), key()),
        ]))),
        oauth: None,
        credential_env: Arc::new(|_: &str| None::<String>),
    })
    .await;
    let parent = runtime.get_model("google-antigravity", "gemini-4-neon").unwrap();

    // Default remains opencode-go/deepseek-v4.1-flash when omitted or "default".
    for req in [None, Some("default"), Some("auto")] {
        let (picked, thinking) = worker_model_with_thinking(&runtime, &parent, req, true).unwrap();
        assert_eq!(
            (picked.provider.as_str(), picked.id.as_str(), thinking),
            ("opencode-go", "deepseek-v4.1-flash", None)
        );
    }

    // Natural/shorthand names resolve deterministically without provider prefixes.
    let cases = [
        ("deepseek", ("opencode-go", "deepseek-v4.1-flash")),
        ("deepseek v4.1 flash", ("opencode-go", "deepseek-v4.1-flash")),
        ("deepseek 4.1", ("opencode-go", "deepseek-v4.1-flash")),
        ("deepseek pro", ("opencode-go", "deepseek-v4-pro")),
        ("opus 5.5", ("anthropic", "claude-opus-5-5")),
        ("opus-5.5", ("anthropic", "claude-opus-5-5")),
        ("claude opus 5.5", ("anthropic", "claude-opus-5-5")),
        ("claude-opus-5-5", ("anthropic", "claude-opus-5-5")),
        ("opus", ("anthropic", "claude-opus-5-5")),
        ("opus 5", ("anthropic", "claude-opus-5")),
        ("sonnet 5.5", ("anthropic", "claude-sonnet-5-5")),
        ("sonnet-5.5", ("anthropic", "claude-sonnet-5-5")),
        ("sonnet", ("anthropic", "claude-sonnet-5-5")),
        ("gpt 6.2", ("openai-codex", "gpt-6.2-sol")),
        ("openai/gpt-6.2-sol", ("openai-codex", "gpt-6.2-sol")),
        ("gemini 4 neon", ("opencode", "gemini-4-neon")),
        ("qwen 4 max", ("opencode-go", "qwen4-max")),
        ("opencode/claude-opus-5-5", ("opencode", "claude-opus-5-5")),
        ("anthropic/opus 5.5", ("anthropic", "claude-opus-5-5")),
    ];
    for (input, expected) in cases {
        let picked = worker_model(&runtime, &parent, Some(input), true)
            .unwrap_or_else(|error| panic!("failed to resolve {input:?}: {error}"));
        assert_eq!((picked.provider.as_str(), picked.id.as_str()), expected, "input={input:?}");
    }

    // Inline `:thinking` suffix is extracted alongside natural model names.
    let (picked, thinking) = worker_model_with_thinking(&runtime, &parent, Some("opus 5.5:high"), true).unwrap();
    assert_eq!((picked.provider.as_str(), picked.id.as_str()), ("anthropic", "claude-opus-5-5"));
    assert_eq!(thinking, Some(ThinkingLevel::High));

    // Explicit ACP provider fails cleanly and suggests the native equivalent.
    let acp_err = worker_model(&runtime, &parent, Some("google-antigravity/claude-opus-5-5"), true).unwrap_err();
    assert!(acp_err.to_string().contains("antigravity-acp"), "{acp_err}");
    assert!(acp_err.to_string().contains("anthropic/claude-opus-5-5"), "{acp_err}");

    // Unauthenticated explicit provider reports missing credentials.
    let cred_err = worker_model(&runtime, &parent, Some("xai/grok-4.7"), true).unwrap_err();
    assert!(cred_err.to_string().contains("configured credentials for xai"), "{cred_err}");

    // Unmatched version fails with available suggestions rather than silently picking another version.
    let missing_err = worker_model(&runtime, &parent, Some("opus 99"), true).unwrap_err();
    assert!(missing_err.to_string().contains("is unavailable"), "{missing_err}");
    assert!(missing_err.to_string().contains("anthropic/claude-opus-5-5"), "{missing_err}");
}

#[tokio::test]
async fn parallel_subagents_resolve_distinct_requested_models_and_keep_default() {
    let _faux = FAUX_LOCK.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config");
    let repo = dir.path().join("repo");
    fs::create_dir(&config).unwrap();
    fs::create_dir(&repo).unwrap();
    let models_path = config.join("models.json");
    fs::write(
        &models_path,
        json!({"providers":{
            "opencode-go":{"baseUrl":"http://unused", "api":API, "models":[
                {"id":"deepseek-v4.1-flash", "name":"DeepSeek V4.1 Flash", "contextWindow":8000, "maxTokens":4000, "reasoning":true}
            ]},
            "anthropic":{"baseUrl":"http://unused", "api":API, "models":[
                {"id":"claude-opus-5-5", "name":"Claude Opus 5.5", "contextWindow":8000, "maxTokens":4000, "reasoning":true},
                {"id":"claude-sonnet-5-5", "name":"Claude Sonnet 5.5", "contextWindow":8000, "maxTokens":4000, "reasoning":true}
            ]}
        }})
        .to_string(),
    )
    .unwrap();
    let key = || Credential::ApiKey(ApiKeyCredential { key: Some("k".into()), env: None });
    let runtime = Arc::new(
        ModelRuntime::create(ModelRuntimeOptions {
            models_path,
            credentials: Arc::new(InMemoryCredentialStore::new(BTreeMap::from([
                ("opencode-go".into(), key()),
                ("anthropic".into(), key()),
            ]))),
            oauth: None,
            credential_env: Arc::new(|_: &str| None::<String>),
        })
        .await,
    );
    let provider = FauxProvider::new([
        FauxResponse::text("deepseek report"),
        FauxResponse::text("opus report"),
        FauxResponse::text("sonnet report"),
        FauxResponse::text("default report"),
    ]);
    pi_ai::register_api_provider(API, provider);
    let mut loader_opts = ResourceLoaderOptions::new(&repo, &config);
    loader_opts.home = dir.path().to_path_buf();
    loader_opts.builtin_extensions = vec![EXTENSION_NAME.into()];
    let mut loader = ResourceLoader::new(loader_opts);
    loader.reload();
    let services = AgentSessionServices {
        cwd: repo.clone(),
        agent_dir: config,
        settings: Arc::new(SettingsManager::in_memory(json!({}))),
        model_runtime: runtime.clone(),
        resource_loader: Arc::new(std::sync::Mutex::new(loader)),
        diagnostics: Vec::new(),
    };
    let mut create = CreateAgentSessionOptions::new(services, SessionManager::in_memory(&repo));
    create.model = Some(runtime.get_model("anthropic", "claude-opus-5-5").unwrap());
    let session = create_agent_session(create).await.unwrap().session;
    let tool = session.tool(TOOL_NAME).unwrap();

    let (r1, r2, r3, r4) = tokio::join!(
        tool.execute(
            "c1",
            json!({"prompt":"Task 1","name":"w-deepseek","model":"deepseek","run_in_background":false}),
            CancellationToken::new(),
            Arc::new(|_| {})
        ),
        tool.execute(
            "c2",
            json!({"prompt":"Task 2","name":"w-opus","model":"opus 5.5","run_in_background":false}),
            CancellationToken::new(),
            Arc::new(|_| {})
        ),
        tool.execute(
            "c3",
            json!({"prompt":"Task 3","name":"w-sonnet","model":"sonnet 5.5","run_in_background":false}),
            CancellationToken::new(),
            Arc::new(|_| {})
        ),
        tool.execute(
            "c4",
            json!({"prompt":"Task 4","name":"w-default","run_in_background":false}),
            CancellationToken::new(),
            Arc::new(|_| {})
        ),
    );
    let d1 = r1.unwrap().details.unwrap();
    let d2 = r2.unwrap().details.unwrap();
    let d3 = r3.unwrap().details.unwrap();
    let d4 = r4.unwrap().details.unwrap();
    assert_eq!((d1["provider"].as_str(), d1["model"].as_str()), (Some("opencode-go"), Some("deepseek-v4.1-flash")));
    assert_eq!((d2["provider"].as_str(), d2["model"].as_str()), (Some("anthropic"), Some("claude-opus-5-5")));
    assert_eq!((d3["provider"].as_str(), d3["model"].as_str()), (Some("anthropic"), Some("claude-sonnet-5-5")));
    assert_eq!((d4["provider"].as_str(), d4["model"].as_str()), (Some("opencode-go"), Some("deepseek-v4.1-flash")));
    pi_ai::unregister_api_provider(API);
}
