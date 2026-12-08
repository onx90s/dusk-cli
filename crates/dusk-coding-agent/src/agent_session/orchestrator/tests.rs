use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use pi_agent::StreamFn;
use pi_ai::auth::{ApiKeyCredential, Credential, InMemoryCredentialStore};
use pi_ai::providers::faux::{FauxProvider, FauxResponse};
use pi_ai::{ApiProvider, Message, ThinkingLevel};
use serde_json::json;

use super::handoff::{
    FixSpec, FrontdoorDecision, HandoffDir, PlanParseResult, RunCheckpoint, TaskSpec, TaskStatus, WorkerAssignee,
    derive_project_slug, extract_verification_commands, parse_frontdoor_decision, parse_plan_tasks,
    parse_plan_tasks_result, parse_review_verdict, salvage_truncated_json_tasks, schedule_fix_waves,
    schedule_task_waves, short_run_code, strip_fenced_block,
};
use super::{MODEL_ID, OrchestratorRole, PROVIDER, effective_settings, register_if_available, resolve_roster};
use crate::agent_session::{
    AgentSessionServices, CreateAgentSessionOptions, ModelRuntime, ModelRuntimeOptions, create_agent_session,
};
use crate::resources::{ResourceLoader, ResourceLoaderOptions};
use crate::session::SessionManager;
use crate::settings::SettingsManager;
use crate::settings::schema::{OrchestratorSettings, OrchestratorSlotSettings};

#[test]
fn parses_plan_tasks_and_review_verdict_from_markdown_blocks() {
    let plan = r#"
# Plano Técnico Completo

## Verificação
```orchestrator-verify
cargo check --quiet
npm run dev
```

## Divisão de Tarefas

```orchestrator-tasks
[
  {
    "id": "T1",
    "title": "Implementar motor principal",
    "assignee": "builder",
    "depends_on": [],
    "files": ["src/core.rs"],
    "details": "Criar struct Engine e métodos principais."
  },
  {
    "id": "T2",
    "title": "Atualizar README",
    "assignee": "fast_worker",
    "dependsOn": ["T1"],
    "files": ["README.md"],
    "details": "Documentar o uso do comando."
  }
]
```
"#;
    let tasks = parse_plan_tasks(plan);
    assert_eq!(tasks.len(), 2);
    assert_eq!(tasks[0].id, "T1");
    assert_eq!(tasks[0].assignee, WorkerAssignee::Builder);
    assert!(tasks[0].depends_on.is_empty());
    assert_eq!(tasks[1].id, "T2");
    assert_eq!(tasks[1].assignee, WorkerAssignee::FastWorker);
    assert_eq!(tasks[1].depends_on, vec!["T1"]);

    // Verify daemon commands like `npm run dev` are filtered out of automatic pre-review verification.
    let verify_cmds = extract_verification_commands(plan);
    assert_eq!(verify_cmds, vec!["cargo check --quiet"]);

    let review_reject = r#"
# Revisão — Rodada 1

Faltou validar entrada vazia.

```orchestrator-review
{
  "approved": false,
  "summary": "Necessita ajuste na validação.",
  "fixes": [
    {
      "id": "F1",
      "assignee": "builder",
      "title": "Validar entrada vazia",
      "instructions": "Retornar Err quando input estiver vazio."
    }
  ]
}
```
"#;
    let verdict = parse_review_verdict(review_reject);
    assert!(!verdict.approved);
    assert_eq!(verdict.fixes.len(), 1);
    assert_eq!(verdict.fixes[0].id, "F1");
    assert_eq!(verdict.fixes[0].assignee, WorkerAssignee::Builder);
}

#[test]
fn schedules_parallel_waves_respecting_dependencies_and_file_conflicts() {
    let tasks = vec![
        TaskSpec {
            id: "T1".into(),
            title: "Setup".into(),
            assignee: WorkerAssignee::FastWorker,
            depends_on: vec![],
            files: vec!["index.html".into(), "style.css".into()],
            details: String::new(),
        },
        TaskSpec {
            id: "T2".into(),
            title: "Core 3D".into(),
            assignee: WorkerAssignee::Builder,
            depends_on: vec![],
            files: vec!["src/house.js".into()],
            details: String::new(),
        },
        TaskSpec {
            id: "T3".into(),
            title: "Conflito com T2".into(),
            assignee: WorkerAssignee::Builder,
            depends_on: vec![],
            files: vec!["src/house.js".into()],
            details: String::new(),
        },
        TaskSpec {
            id: "T4".into(),
            title: "Integração".into(),
            assignee: WorkerAssignee::Builder,
            depends_on: vec!["T1".into(), "T2".into(), "T3".into()],
            files: vec!["src/main.js".into()],
            details: String::new(),
        },
    ];
    let waves = schedule_task_waves(&tasks);
    // Wave 1: T1 + T2 in parallel (disjoint files); T3 deferred because it touches src/house.js
    // Wave 2: T3
    // Wave 3: T4 (depends on T1, T2, T3)
    assert_eq!(waves, vec![vec![0, 1], vec![2], vec![3]]);
}

#[test]
fn parses_frontdoor_decision_and_project_folder_names() {
    assert_eq!(
        parse_frontdoor_decision("Oi! Tudo ótimo por aqui, como posso te ajudar?", "oi"),
        FrontdoorDecision::DirectReply("Oi! Tudo ótimo por aqui, como posso te ajudar?".into())
    );
    assert_eq!(
        parse_frontdoor_decision("[DELEGATE:casa-3d-threejs]\nBeleza! Passando para o Planejador.", "crie uma casa 3d"),
        FrontdoorDecision::Delegate {
            project_slug: "casa-3d-threejs".into(),
            intro: "Beleza! Passando para o Planejador.".into(),
        }
    );
    assert_eq!(derive_project_slug("Crie uma Casa 3D usando Three.js!"), "casa-3d-three-js");
    assert_eq!(short_run_code("01a25432-7567-7fbb-8e37-235a1eb6a987"), "b6a987");
}

async fn make_test_env(
    dir: &tempfile::TempDir,
    faux: Arc<FauxProvider>,
    calls: Arc<Mutex<Vec<(String, String, Option<ThinkingLevel>, usize)>>>,
) -> Arc<crate::agent_session::AgentSession> {
    let models_path = dir.path().join("models.json");
    std::fs::write(
        &models_path,
        json!({
            "providers": {
                "prov-plan": {
                    "models": [{
                        "id": "planner-opus",
                        "name": "Planner Opus",
                        "api": "openai-completions",
                        "baseUrl": "https://example.invalid/plan",
                        "reasoning": true,
                        "cost": { "input": 15.0, "output": 75.0, "cacheRead": 0.0, "cacheWrite": 0.0 },
                        "contextWindow": 200000,
                        "maxTokens": 16000
                    }]
                },
                "prov-work": {
                    "models": [
                        {
                            "id": "builder-sonnet",
                            "name": "Builder Sonnet",
                            "api": "openai-completions",
                            "baseUrl": "https://example.invalid/work",
                            "reasoning": true,
                            "cost": { "input": 3.0, "output": 15.0, "cacheRead": 0.0, "cacheWrite": 0.0 },
                            "contextWindow": 200000,
                            "maxTokens": 16000
                        },
                        {
                            "id": "fast-flash",
                            "name": "Fast Flash",
                            "api": "openai-completions",
                            "baseUrl": "https://example.invalid/fast",
                            "reasoning": false,
                            "cost": { "input": 0.1, "output": 0.4, "cacheRead": 0.0, "cacheWrite": 0.0 },
                            "contextWindow": 128000,
                            "maxTokens": 8000
                        }
                    ]
                }
            }
        })
        .to_string(),
    )
    .unwrap();

    let creds = BTreeMap::from([
        ("prov-plan".to_string(), Credential::ApiKey(ApiKeyCredential { key: Some("k-plan".into()), env: None })),
        ("prov-work".to_string(), Credential::ApiKey(ApiKeyCredential { key: Some("k-work".into()), env: None })),
    ]);
    let runtime = Arc::new(
        ModelRuntime::create(ModelRuntimeOptions {
            models_path,
            credentials: Arc::new(InMemoryCredentialStore::new(creds)),
            oauth: None,
            credential_env: Arc::new(|_: &str| None::<String>),
        })
        .await,
    );

    let settings = Arc::new(SettingsManager::in_memory(json!({
        "retry": {
            "enabled": true,
            "maxRetries": 3,
            "baseDelayMs": 5,
            "maxAgentDelayMs": 20
        }
    })));
    settings.set_orchestrator_settings(&OrchestratorSettings {
        planner: Some(OrchestratorSlotSettings {
            provider: Some("prov-plan".into()),
            model: Some("planner-opus".into()),
            thinking: Some(ThinkingLevel::High),
        }),
        builder: Some(OrchestratorSlotSettings {
            provider: Some("prov-work".into()),
            model: Some("builder-sonnet".into()),
            thinking: Some(ThinkingLevel::Medium),
        }),
        fast_worker: Some(OrchestratorSlotSettings {
            provider: Some("prov-work".into()),
            model: Some("fast-flash".into()),
            thinking: Some(ThinkingLevel::Low), // non-reasoning model -> clamped to Off
        }),
        max_review_rounds: Some(3),
    });

    register_if_available(&runtime, settings.clone());
    let orch_model = runtime.get_model(PROVIDER, MODEL_ID).expect("dusk/orchestrator registered");
    // The orchestrator virtual model itself exposes no thinking level selector (each role owns its own).
    assert!(!orch_model.reasoning, "dusk/orchestrator must not expose its own thinking level");

    let roster = resolve_roster(&settings.orchestrator_settings(), &runtime, None).unwrap();
    assert_eq!(roster.planner.thinking, ThinkingLevel::High);
    assert_eq!(roster.builder.thinking, ThinkingLevel::Medium);
    assert_eq!(roster.fast_worker.thinking, ThinkingLevel::Off);
    assert_eq!(roster.cheapest_slot().model.id, "fast-flash");

    let effective = effective_settings(&OrchestratorSettings::default(), &runtime.available_models(), None);
    assert!(effective.planner.is_some());
    assert!(effective.builder.is_some());
    assert!(effective.fast_worker.is_some());

    let seen_calls = calls.clone();
    let stream_fn: StreamFn = Arc::new(move |model, context, options| {
        seen_calls.lock().unwrap().push((
            model.provider.clone(),
            model.id.clone(),
            options.reasoning,
            context.messages.len(),
        ));
        faux.stream(model, context, options)
    });

    let mut loader = ResourceLoader::new(ResourceLoaderOptions::new(dir.path(), dir.path()));
    loader.reload();
    let services = AgentSessionServices {
        cwd: dir.path().to_path_buf(),
        agent_dir: dir.path().to_path_buf(),
        settings,
        model_runtime: runtime,
        resource_loader: Arc::new(Mutex::new(loader)),
        diagnostics: Vec::new(),
    };
    let mut create = CreateAgentSessionOptions::new(services, SessionManager::in_memory(dir.path()));
    create.model = Some(orch_model);
    create.stream_fn = Some(stream_fn);
    create_agent_session(create).await.unwrap().session
}

#[tokio::test]
async fn conversational_greeting_is_answered_directly_by_cheapest_model() {
    let dir = tempfile::tempdir().unwrap();
    let faux = FauxProvider::new([FauxResponse::text("Oi! Tudo bem? Como posso te ajudar hoje?")]);
    let calls: Arc<Mutex<Vec<(String, String, Option<ThinkingLevel>, usize)>>> = Arc::default();
    let session = make_test_env(&dir, faux, calls.clone()).await;

    assert!(!session.supports_thinking(), "orchestrator itself has no thinking selector");

    session.prompt("oi", Vec::new()).await.unwrap();

    // Only the cheapest model (fast-flash) was invoked, with no thinking and no .dusk/orchestrator/ dir created.
    let observed = calls.lock().unwrap().clone();
    assert_eq!(observed, vec![("prov-work".into(), "fast-flash".into(), None, 1)]);
    assert!(!dir.path().join(".dusk/orchestrator").exists());

    let last_assistant = session
        .messages()
        .iter()
        .rev()
        .find_map(|msg| match msg {
            Message::Assistant(a) => Some(a.text()),
            _ => None,
        })
        .unwrap();
    assert!(last_assistant.contains("Oi! Tudo bem?"));
}

#[tokio::test]
async fn orchestrated_turn_executes_frontdoor_plan_waves_warm_reuse_review_and_organized_folders() {
    let dir = tempfile::tempdir().unwrap();
    let faux = FauxProvider::new([
        // 0. Front-door cheapest model delegates with a clean project slug
        FauxResponse::text("[DELEGATE:modulo-core]\nBeleza! Vou acionar o time para implementar o módulo core."),
        // 1. Planner writes 01-plano.md with 2 sequential tasks (T2 depends on T1) to verify order & warm reuse
        FauxResponse::text(
            "# Plano Técnico Completo\n\n\
             Decisão explícita: criar módulo core e atualizar guia.\n\n\
             ```orchestrator-tasks\n\
             [\n\
               {\"id\":\"T1\",\"title\":\"Core\",\"assignee\":\"builder\",\"depends_on\":[],\"files\":[\"core.rs\"],\"details\":\"Implementar core\"},\n\
               {\"id\":\"T2\",\"title\":\"Docs\",\"assignee\":\"fast_worker\",\"depends_on\":[\"T1\"],\"files\":[\"README.md\"],\"details\":\"Atualizar docs\"}\n\
             ]\n\
             ```",
        ),
        // 2. Builder delivers T1
        FauxResponse::text("## O que foi feito\nCore implementado em core.rs."),
        // 3. FastWorker delivers T2
        FauxResponse::text("## O que foi feito\nREADME atualizado."),
        // 4. Reviewer round 1 rejects and asks Builder for F1
        FauxResponse::text(
            "# Revisão — Rodada 1\n\nFaltou edge case em core.rs.\n\n\
             ```orchestrator-review\n\
             {\"approved\":false,\"summary\":\"Faltou edge case\",\"fixes\":[{\"id\":\"F1\",\"assignee\":\"builder\",\"title\":\"Cobrir edge case\",\"instructions\":\"Adicionar guarda em core.rs\"}]}\n\
             ```",
        ),
        // 5. Builder delivers F1 (reusing warm session! message count should be > 1)
        FauxResponse::text("## O que foi feito\nGuarda de edge case adicionada em core.rs."),
        // 6. Reviewer round 2 approves
        FauxResponse::text(
            "# Revisão — Rodada 2\n\nTudo validado.\n\n\
             ```orchestrator-review\n\
             {\"approved\":true,\"summary\":\"Entrega completa e aprovada após correção F1.\",\"fixes\":[]}\n\
             ```",
        ),
    ]);

    let calls: Arc<Mutex<Vec<(String, String, Option<ThinkingLevel>, usize)>>> = Arc::default();
    let session = make_test_env(&dir, faux, calls.clone()).await;

    session.prompt("Implemente o módulo core e documente no README", Vec::new()).await.unwrap();

    // Verify exact sequence of models, thinking levels, and warm session reuse on Builder's F1 fix:
    let observed = calls.lock().unwrap().clone();
    assert_eq!(observed.len(), 7);
    assert_eq!((observed[0].0.as_str(), observed[0].1.as_str(), observed[0].2), ("prov-work", "fast-flash", None));
    assert_eq!(
        (observed[1].0.as_str(), observed[1].1.as_str(), observed[1].2),
        ("prov-plan", "planner-opus", Some(ThinkingLevel::High))
    );
    assert_eq!(
        (observed[2].0.as_str(), observed[2].1.as_str(), observed[2].2),
        ("prov-work", "builder-sonnet", Some(ThinkingLevel::Medium))
    );
    assert_eq!(observed[2].3, 1, "first builder task starts fresh context");
    assert_eq!((observed[3].0.as_str(), observed[3].1.as_str(), observed[3].2), ("prov-work", "fast-flash", None));
    assert_eq!(
        (observed[4].0.as_str(), observed[4].1.as_str(), observed[4].2),
        ("prov-plan", "planner-opus", Some(ThinkingLevel::High))
    );
    assert!(
        observed[4].3 >= 3,
        "reviewer round 1 reused warm planner session context (had {} messages)",
        observed[4].3
    );
    assert_eq!(
        (observed[5].0.as_str(), observed[5].1.as_str(), observed[5].2),
        ("prov-work", "builder-sonnet", Some(ThinkingLevel::Medium))
    );
    assert!(observed[5].3 >= 3, "builder fix F1 reused warm session context (had {} messages)", observed[5].3);
    assert_eq!(
        (observed[6].0.as_str(), observed[6].1.as_str(), observed[6].2),
        ("prov-plan", "planner-opus", Some(ThinkingLevel::High))
    );
    assert!(
        observed[6].3 >= 5,
        "reviewer round 2 reused warm planner session context (had {} messages)",
        observed[6].3
    );

    // Verify final assistant message was persisted in the transcript
    let messages = session.messages();
    let last_assistant = messages
        .iter()
        .rev()
        .find_map(|msg| match msg {
            Message::Assistant(assistant) => Some(assistant),
            _ => None,
        })
        .expect("assistant message present");
    assert_eq!(last_assistant.provider, PROVIDER);
    assert_eq!(last_assistant.model, MODEL_ID);
    let final_text = last_assistant.text();
    assert!(final_text.contains("Aprovado pelo **Planejador / Revisor** após 2 rodada(s)."));
    assert!(final_text.contains("Entrega completa e aprovada após correção F1."));
    assert!(final_text.contains("**Resumo por papel:**"));
    assert!(final_text.contains("Planejador / Revisor"));
    assert!(final_text.contains("Executor Principal"));
    assert!(final_text.contains("Executor Rápido"));

    // Verify native multi-turn ToolCall + ToolResult messages were emitted for each delegated step
    let tool_names: Vec<&str> = messages
        .iter()
        .filter_map(|msg| match msg {
            Message::ToolResult(tr) => Some(tr.tool_name.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        tool_names,
        vec![
            "orchestrator_plan",
            "orchestrator_task",
            "orchestrator_task",
            "orchestrator_review",
            "orchestrator_fix",
            "orchestrator_review",
        ]
    );

    // Verify organized folder structure `<code >-modulo-core/` and lazy subfolders on disk
    let orch_root = dir.path().join(".dusk").join("orchestrator");
    let run_dirs: Vec<_> = std::fs::read_dir(&orch_root).unwrap().flatten().map(|entry| entry.path()).collect();
    assert_eq!(run_dirs.len(), 1);
    let run_dir = &run_dirs[0];
    let folder_name = run_dir.file_name().unwrap().to_string_lossy();
    assert!(folder_name.ends_with("-modulo-core"), "expected <code>-modulo-core folder, got {folder_name}");
    assert!(run_dir.join("00-brief.md").is_file());
    assert!(run_dir.join("01-plano.md").is_file());
    assert!(run_dir.join("02-execucao/t1-core-brief.md").is_file());
    assert!(run_dir.join("02-execucao/t1-core-entrega.md").is_file());
    assert!(run_dir.join("02-execucao/t2-docs-brief.md").is_file());
    assert!(run_dir.join("02-execucao/t2-docs-entrega.md").is_file());
    assert!(run_dir.join("03-revisao/rodada-1/revisao.md").is_file());
    assert!(run_dir.join("03-revisao/rodada-1/correcoes/f1-cobrir-edge-case-brief.md").is_file());
    assert!(run_dir.join("03-revisao/rodada-1/correcoes/f1-cobrir-edge-case-entrega.md").is_file());
    assert!(run_dir.join("03-revisao/rodada-2/revisao.md").is_file());
    assert!(run_dir.join("state.json").is_file());
    let cp: RunCheckpoint =
        serde_json::from_str(&std::fs::read_to_string(run_dir.join("state.json")).unwrap()).unwrap();
    assert_eq!(cp.phase, "completed");
    assert_eq!(cp.done_count(), 2);

    let brief_body = std::fs::read_to_string(run_dir.join("00-brief.md")).unwrap();
    assert!(brief_body.contains("prov-plan/planner-opus (think: high)"));
    assert!(brief_body.contains("prov-work/builder-sonnet (think: medium)"));
    assert!(brief_body.contains("prov-work/fast-flash (think: off)"));

    let _ = HandoffDir::create(dir.path(), "smoke");
    assert_eq!(OrchestratorRole::ALL.len(), 3);
}

#[test]
fn parses_truncated_or_explicit_empty_plan_tasks_and_salvages_partial_json() {
    let explicit_empty = "# Explicação\n\nResposta direta.\n\n```orchestrator-tasks\n[]\n```\n";
    assert_eq!(parse_plan_tasks_result(explicit_empty), PlanParseResult::EmptyExplicit);
    let stripped = strip_fenced_block(explicit_empty, "orchestrator-tasks");
    assert!(stripped.contains("Resposta direta."));
    assert!(!stripped.contains("orchestrator-tasks"));

    let truncated = r#"# Plano Técnico

```orchestrator-tasks
[
  {
    "id": "T1",
    "title": "Criar estrutura 3D",
    "assignee": "builder",
    "files": ["src/house.js"],
    "details": "Montar a geometria."
  },
  {
    "id": "T2",
    "title": "Criar UI",
    "assignee": "fast_worker",
    "files": ["index.html"],
    "details": "Adicionar controles e verificar se os testes passarem com exit"#;

    assert_eq!(parse_plan_tasks_result(truncated), PlanParseResult::MissingOrTruncated);

    let raw_after_fence = truncated.split("```orchestrator-tasks").nth(1).unwrap();
    let salvaged = salvage_truncated_json_tasks(raw_after_fence);
    assert_eq!(salvaged.len(), 1);
    assert_eq!(salvaged[0].id, "T1");
    assert_eq!(salvaged[0].assignee, WorkerAssignee::Builder);
}

#[tokio::test]
async fn orchestrated_turn_recovers_tasks_with_low_thinking_when_plan_is_truncated() {
    let dir = tempfile::tempdir().unwrap();
    let faux = FauxProvider::new([
        // 0. Front-door delegates
        FauxResponse::text("[DELEGATE:cena-3d]\nPassando para o Planejador."),
        // 1. Planner truncates mid-JSON
        FauxResponse::text(
            "# Plano Técnico\n\n\
             ```orchestrator-tasks\n\
             [{\"id\":\"T1\",\"title\":\"Criar cena\",\"assignee\":\"builder\",\"files\":[\"app.js\"],\"details\":\"texto cortado",
        ),
        // 2. Planner recovery returns valid JSON block (must run with Low thinking!)
        FauxResponse::text(
            "```orchestrator-tasks\n\
             [{\"id\":\"T1\",\"title\":\"Criar cena\",\"assignee\":\"builder\",\"depends_on\":[],\"files\":[\"app.js\"],\"details\":\"Criar cena em app.js\"}]\n\
             ```",
        ),
        // 3. Builder executes T1
        FauxResponse::text("## O que foi feito\nCena criada em app.js."),
        // 4. Reviewer approves
        FauxResponse::text(
            "# Revisão — Rodada 1\n\n```orchestrator-review\n\
             {\"approved\":true,\"summary\":\"Cena validada e aprovada.\",\"fixes\":[]}\n\
             ```",
        ),
    ]);

    let calls: Arc<Mutex<Vec<(String, String, Option<ThinkingLevel>, usize)>>> = Arc::default();
    let session = make_test_env(&dir, faux, calls.clone()).await;

    session.prompt("Crie uma cena 3D simples em app.js", Vec::new()).await.unwrap();

    let observed = calls.lock().unwrap().clone();
    assert_eq!(observed.len(), 5);
    assert_eq!(observed[0].1, "fast-flash");
    assert_eq!((observed[1].1.as_str(), observed[1].2), ("planner-opus", Some(ThinkingLevel::High)));
    // Recovery runs with adaptive Low thinking instead of High!
    assert_eq!((observed[2].1.as_str(), observed[2].2), ("planner-opus", Some(ThinkingLevel::Low)));
    assert_eq!(observed[3].1, "builder-sonnet");
    assert_eq!(observed[4].1, "planner-opus");

    let last_text = session
        .messages()
        .iter()
        .rev()
        .find_map(|m| match m {
            Message::Assistant(a) => Some(a.text()),
            _ => None,
        })
        .unwrap();
    assert!(last_text.contains("Aprovado pelo **Planejador / Revisor** após 1 rodada(s)."));
    assert!(last_text.contains("Cena validada e aprovada."));

    // Verify orchestrator_shell_tool disables background commands so workers never leak jobs
    let bash = session.orchestrator_shell_tool("bash", 180.0).expect("bash tool available");
    assert!(
        bash.parameters()["properties"].get("background").is_none(),
        "orchestrator worker bash must not expose background: true"
    );
}

#[tokio::test]
async fn orchestrated_turn_retries_transient_stream_ended_without_finish_reason() {
    let dir = tempfile::tempdir().unwrap();
    let faux = FauxProvider::new([
        // 0. Front-door delegates
        FauxResponse::text("[DELEGATE:retry-stream]\nAcionando o Planejador."),
        // 1. Planner creates a single Builder task
        FauxResponse::text(
            "# Plano Técnico\n\n\
             ```orchestrator-tasks\n\
             [{\"id\":\"T1\",\"title\":\"Criar arquivo\",\"assignee\":\"builder\",\"depends_on\":[],\"files\":[\"demo.txt\"],\"details\":\"Criar demo.txt\"}]\n\
             ```",
        ),
        // 2. Builder runs a write tool call first
        FauxResponse::tool_call("call_write_1", "write", json!({ "path": "demo.txt", "content": "conteudo salvo" })),
        // 3. Builder's follow-up response drops mid-stream without finish_reason
        FauxResponse::Error("Stream ended without finish_reason".into()),
        // 4. Automatic retry resumes the exact same turn (preserving the tool call + result!) and succeeds
        FauxResponse::text("## O que foi feito\nArquivo demo.txt criado com sucesso."),
        // 5. Reviewer approves
        FauxResponse::text(
            "# Revisão — Rodada 1\n\n```orchestrator-review\n\
             {\"approved\":true,\"summary\":\"Arquivo validado após retry automático.\",\"fixes\":[]}\n\
             ```",
        ),
    ]);

    let calls: Arc<Mutex<Vec<(String, String, Option<ThinkingLevel>, usize)>>> = Arc::default();
    let session = make_test_env(&dir, faux, calls.clone()).await;

    session.prompt("Crie demo.txt", Vec::new()).await.unwrap();

    // File created before the transient stream drop must still exist on disk.
    assert_eq!(std::fs::read_to_string(dir.path().join("demo.txt")).unwrap(), "conteudo salvo");

    let observed = calls.lock().unwrap().clone();
    assert_eq!(observed.len(), 6);
    assert_eq!(observed[0].1, "fast-flash");
    assert_eq!(observed[1].1, "planner-opus");
    // Builder call 1 (initial prompt -> 1 message), call 2 (after tool result -> 3 messages, fails),
    // call 3 (retry after popping failed Assistant message -> still 3 messages, succeeds).
    assert_eq!((observed[2].1.as_str(), observed[2].3), ("builder-sonnet", 1));
    assert_eq!((observed[3].1.as_str(), observed[3].3), ("builder-sonnet", 3));
    assert_eq!((observed[4].1.as_str(), observed[4].3), ("builder-sonnet", 3));
    assert_eq!(observed[5].1, "planner-opus");

    let last_text = session
        .messages()
        .iter()
        .rev()
        .find_map(|m| match m {
            Message::Assistant(a) => Some(a.text()),
            _ => None,
        })
        .unwrap();
    assert!(last_text.contains("Aprovado pelo **Planejador / Revisor** após 1 rodada(s)."));
    assert!(last_text.contains("Arquivo validado após retry automático."));
}

#[tokio::test]
async fn simple_command_runs_directly_on_fast_worker_with_real_tools_and_no_orchestrator_handoff() {
    let dir = tempfile::tempdir().unwrap();
    let faux = FauxProvider::new([
        // 0. FastWorker executes a real tool directly for a simple request
        FauxResponse::tool_call("call_fast_1", "write", json!({ "path": "status.txt", "content": "rodando" })),
        // 1. FastWorker answers naturally like a normal Dusk agent
        FauxResponse::text("Pronto! Já iniciei e registrei o status em status.txt."),
    ]);
    let calls: Arc<Mutex<Vec<(String, String, Option<ThinkingLevel>, usize)>>> = Arc::default();
    let session = make_test_env(&dir, faux, calls.clone()).await;

    // Front-door uses the parent session's real bash tool (keeping `background: true` for servers).
    let parent_bash = session
        .with_state(|state| state.tools.iter().find(|t| t.name() == "bash").cloned())
        .expect("parent bash tool available");
    assert!(
        parent_bash.parameters()["properties"].get("background").is_some(),
        "front-door parent bash must keep background: true for starting servers"
    );

    session.prompt("inicia a casa", Vec::new()).await.unwrap();

    // Only the fast_worker ran; Planner and Builder were never invoked and no .dusk/orchestrator/ dir was created.
    let observed = calls.lock().unwrap().clone();
    assert_eq!(observed.len(), 2);
    assert_eq!((observed[0].1.as_str(), observed[0].3), ("fast-flash", 1));
    assert_eq!((observed[1].1.as_str(), observed[1].3), ("fast-flash", 3));
    assert!(!dir.path().join(".dusk/orchestrator").exists());
    assert_eq!(std::fs::read_to_string(dir.path().join("status.txt")).unwrap(), "rodando");

    // Tool result was forwarded natively to the parent session.
    let messages = session.messages();
    assert!(
        messages.iter().any(|m| matches!(m, Message::ToolResult(tr) if tr.tool_name == "write" && !tr.is_error)),
        "direct tool call result should be forwarded into session history"
    );
    let last_text = messages
        .iter()
        .rev()
        .find_map(|m| match m {
            Message::Assistant(a) => Some(a.text()),
            _ => None,
        })
        .unwrap();
    assert!(last_text.contains("Pronto! Já iniciei"));
}

#[tokio::test]
async fn delegate_to_orchestrator_tool_escalates_large_project_to_full_pipeline() {
    let dir = tempfile::tempdir().unwrap();
    let faux = FauxProvider::new([
        // 0. FastWorker calls delegate_to_orchestrator for a full project request
        FauxResponse::tool_call(
            "call_delegate_1",
            "delegate_to_orchestrator",
            json!({
                "project_slug": "app-tarefas",
                "intro": "Beleza! Esse é um projeto completo, vou passar para o Planejador estruturar tudo."
            }),
        ),
        // 1. Planner creates the plan
        FauxResponse::text(
            "# Plano Técnico\n\n\
             ```orchestrator-tasks\n\
             [{\"id\":\"T1\",\"title\":\"Criar app\",\"assignee\":\"builder\",\"depends_on\":[],\"files\":[\"app.js\"],\"details\":\"Implementar app.js\"}]\n\
             ```",
        ),
        // 2. Builder executes T1
        FauxResponse::text("## O que foi feito\nApp criado em app.js."),
        // 3. Reviewer approves
        FauxResponse::text(
            "# Revisão — Rodada 1\n\n```orchestrator-review\n\
             {\"approved\":true,\"summary\":\"App de tarefas aprovado.\",\"fixes\":[]}\n\
             ```",
        ),
    ]);
    let calls: Arc<Mutex<Vec<(String, String, Option<ThinkingLevel>, usize)>>> = Arc::default();
    let session = make_test_env(&dir, faux, calls.clone()).await;

    session.prompt("Crie um aplicativo completo de lista de tarefas", Vec::new()).await.unwrap();

    let observed = calls.lock().unwrap().clone();
    assert_eq!(observed.len(), 4);
    assert_eq!(observed[0].1, "fast-flash");
    assert_eq!(observed[1].1, "planner-opus");
    assert_eq!(observed[2].1, "builder-sonnet");
    assert_eq!(observed[3].1, "planner-opus");

    // Internal delegate_to_orchestrator tool must NOT leak into visible session messages.
    let messages = session.messages();
    assert!(
        !messages.iter().any(|m| matches!(m, Message::ToolResult(tr) if tr.tool_name == "delegate_to_orchestrator")),
        "delegate_to_orchestrator must stay hidden from user-facing history"
    );

    // Organized project folder uses the delegated project_slug.
    let orch_root = dir.path().join(".dusk/orchestrator");
    let run_dir = std::fs::read_dir(&orch_root).unwrap().next().unwrap().unwrap().path();
    let folder_name = run_dir.file_name().unwrap().to_string_lossy();
    assert!(folder_name.ends_with("-app-tarefas"), "unexpected folder name: {folder_name}");

    let last_text = messages
        .iter()
        .rev()
        .find_map(|m| match m {
            Message::Assistant(a) => Some(a.text()),
            _ => None,
        })
        .unwrap();
    assert!(last_text.contains("Aprovado pelo **Planejador / Revisor** após 1 rodada(s)."));
    assert!(last_text.contains("App de tarefas aprovado."));
}

#[test]
fn parallel_fix_waves_group_distinct_roles_together_and_git_exclude_is_idempotent() {
    let fixes = vec![
        FixSpec {
            id: "F1".into(),
            assignee: WorkerAssignee::Builder,
            title: "Core".into(),
            instructions: String::new(),
        },
        FixSpec {
            id: "F2".into(),
            assignee: WorkerAssignee::FastWorker,
            title: "Docs".into(),
            instructions: String::new(),
        },
        FixSpec {
            id: "F3".into(),
            assignee: WorkerAssignee::Builder,
            title: "Extra".into(),
            instructions: String::new(),
        },
    ];
    assert_eq!(schedule_fix_waves(&fixes), vec![vec![0, 1], vec![2]]);

    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join(".git/info")).unwrap();
    let _ = HandoffDir::create_named(dir.path(), "run-a", "proj-a").unwrap();
    let _ = HandoffDir::create_named(dir.path(), "run-b", "proj-b").unwrap();
    let exclude = std::fs::read_to_string(dir.path().join(".git/info/exclude")).unwrap();
    assert_eq!(exclude.matches(".dusk/orchestrator/").count(), 1);
}

#[tokio::test]
async fn frontdoor_streams_direct_reply_tokens_live_without_duplicates() {
    let dir = tempfile::tempdir().unwrap();
    let faux = FauxProvider::new([FauxResponse::text("Olá! Tudo funcionando perfeitamente por aqui.")]);
    let calls: Arc<Mutex<Vec<(String, String, Option<ThinkingLevel>, usize)>>> = Arc::default();
    let session = make_test_env(&dir, faux, calls.clone()).await;

    let deltas: Arc<Mutex<Vec<String>>> = Arc::default();
    let deltas_sink = deltas.clone();
    let _unsub = session.subscribe(move |event| {
        if let crate::agent_session::AgentSessionEvent::Agent(pi_agent::AgentEvent::MessageUpdate {
            assistant_message_event: pi_ai::AssistantMessageEvent::TextDelta { delta, .. },
            ..
        }) = event
        {
            deltas_sink.lock().unwrap().push(delta.clone());
        }
    });

    session.prompt("tudo bem?", Vec::new()).await.unwrap();

    let streamed = deltas.lock().unwrap().join("");
    assert_eq!(streamed, "Olá! Tudo funcionando perfeitamente por aqui.");
    let assistant_count = session.messages().iter().filter(|m| matches!(m, Message::Assistant(_))).count();
    assert_eq!(assistant_count, 1, "live streamed front-door reply must emit exactly one assistant message");
}

#[tokio::test]
async fn checkpoint_resumes_incomplete_run_skipping_plan_and_completed_tasks() {
    let dir = tempfile::tempdir().unwrap();
    let faux = FauxProvider::new([
        // Run 1:
        // 0. Front-door delegates
        FauxResponse::tool_call(
            "del_1",
            "delegate_to_orchestrator",
            json!({ "project_slug": "api-resume", "intro": "Passando para o Planejador." }),
        ),
        // 1. Planner creates 2 sequential tasks (T2 depends on T1)
        FauxResponse::text(
            "# Plano Técnico\n\n\
             ```orchestrator-tasks\n\
             [\n\
               {\"id\":\"T1\",\"title\":\"Etapa 1\",\"assignee\":\"fast_worker\",\"depends_on\":[],\"files\":[\"a.txt\"],\"details\":\"Criar a.txt\"},\n\
               {\"id\":\"T2\",\"title\":\"Etapa 2\",\"assignee\":\"builder\",\"depends_on\":[\"T1\"],\"files\":[\"b.txt\"],\"details\":\"Criar b.txt\"}\n\
             ]\n\
             ```",
        ),
        // 2. T1 succeeds on fast_worker
        FauxResponse::text("## O que foi feito\nEtapa 1 entregue."),
        // 3. T2 fails with non-retryable error (no fallback) -> run saves checkpoint with T1=Done, T2=Failed
        FauxResponse::Error("Invalid request: fatal test stop".into()),
        // Run 2 (Resume):
        // 4. Front-door calls delegate_to_orchestrator with resume_last: true
        FauxResponse::tool_call(
            "del_2",
            "delegate_to_orchestrator",
            json!({ "project_slug": "api-resume", "resume_last": true, "intro": "Retomando de onde parou." }),
        ),
        // 5. Planner is SKIPPED and T1 is SKIPPED -> Builder runs T2 directly!
        FauxResponse::text("## O que foi feito\nEtapa 2 concluída na retomada."),
        // 6. Reviewer validates and approves!
        FauxResponse::text(
            "# Revisão — Rodada 1\n\n```orchestrator-review\n\
             {\"approved\":true,\"summary\":\"Projeto concluído após retomada do checkpoint.\",\"fixes\":[]}\n\
             ```",
        ),
    ]);
    let calls: Arc<Mutex<Vec<(String, String, Option<ThinkingLevel>, usize)>>> = Arc::default();
    let session = make_test_env(&dir, faux, calls.clone()).await;

    // First run fails on T2
    session.prompt("Crie a api-resume em duas etapas", Vec::new()).await.unwrap();
    let (resumed_dir, cp_after_fail) = HandoffDir::find_latest_resumable(dir.path()).expect("resumable checkpoint");
    assert_eq!(cp_after_fail.phase, "failed");
    assert_eq!(cp_after_fail.tasks[0].status, TaskStatus::Done);
    assert_eq!(cp_after_fail.tasks[1].status, TaskStatus::Failed);

    // Second run resumes cleanly from T2
    session.prompt("continua", Vec::new()).await.unwrap();

    let observed = calls.lock().unwrap().clone();
    assert_eq!(observed.len(), 7);
    // Run 2 calls: [4] front-door (fast-flash), [5] T2 (builder-sonnet), [6] review (planner-opus).
    assert_eq!(observed[4].1, "fast-flash");
    assert_eq!(observed[5].1, "builder-sonnet");
    assert_eq!(observed[6].1, "planner-opus");

    // Same folder was reused and marked completed!
    let cp_done: RunCheckpoint =
        serde_json::from_str(&std::fs::read_to_string(resumed_dir.state_path()).unwrap()).unwrap();
    assert_eq!(cp_done.phase, "completed");
    assert_eq!(cp_done.done_count(), 2);
    assert!(HandoffDir::find_latest_resumable(dir.path()).is_none());
}

#[tokio::test]
async fn worker_exhausting_retries_falls_back_to_another_roster_model() {
    let dir = tempfile::tempdir().unwrap();
    let faux = FauxProvider::new([
        // 0. Front-door delegates
        FauxResponse::tool_call(
            "del_fb",
            "delegate_to_orchestrator",
            json!({ "project_slug": "fallback-demo", "intro": "Passando para o Planejador." }),
        ),
        // 1. Planner creates 1 Builder task
        FauxResponse::text(
            "# Plano Técnico\n\n\
             ```orchestrator-tasks\n\
             [{\"id\":\"T1\",\"title\":\"Implementar\",\"assignee\":\"builder\",\"depends_on\":[],\"files\":[\"app.rs\"],\"details\":\"Implementar app.rs\"}]\n\
             ```",
        ),
        // 2..=5. Builder exhausts initial attempt + 3 retries with transient 503
        FauxResponse::Error("503 Service Unavailable".into()),
        FauxResponse::Error("503 Service Unavailable".into()),
        FauxResponse::Error("503 Service Unavailable".into()),
        FauxResponse::Error("503 Service Unavailable".into()),
        // 6. Automatic fallback runs T1 on planner-opus and succeeds!
        FauxResponse::text("## O que foi feito\nImplementado via modelo de fallback."),
        // 7. Reviewer approves
        FauxResponse::text(
            "# Revisão — Rodada 1\n\n```orchestrator-review\n\
             {\"approved\":true,\"summary\":\"Entrega validada após fallback automático.\",\"fixes\":[]}\n\
             ```",
        ),
    ]);
    let calls: Arc<Mutex<Vec<(String, String, Option<ThinkingLevel>, usize)>>> = Arc::default();
    let session = make_test_env(&dir, faux, calls.clone()).await;

    session.prompt("Implemente o fallback-demo", Vec::new()).await.unwrap();

    let observed = calls.lock().unwrap().clone();
    assert_eq!(observed.len(), 8);
    assert_eq!(observed[2].1, "builder-sonnet");
    assert_eq!(observed[5].1, "builder-sonnet");
    // Call 6 is the automatic fallback onto planner-opus!
    assert_eq!(observed[6].1, "planner-opus");
    assert_eq!(observed[7].1, "planner-opus");

    let last_text = session
        .messages()
        .iter()
        .rev()
        .find_map(|m| match m {
            Message::Assistant(a) => Some(a.text()),
            _ => None,
        })
        .unwrap();
    assert!(last_text.contains("Aprovado pelo **Planejador / Revisor** após 1 rodada(s)."));
    assert!(last_text.contains("Entrega validada após fallback automático."));
}
