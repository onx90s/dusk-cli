//! Exercise request-only recall across sessions and the actual CLI's background host.

#[cfg(unix)]
mod cli_support;
#[allow(dead_code)]
#[path = "agent_session/harness.rs"]
mod harness;
mod offline_guard;

use std::fs;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use pi_ai::Message;
use pi_ai::providers::faux::FauxResponse;
use pi_coding_agent::session::SessionManager;
use serde_json::json;

struct Host(Child);

impl Drop for Host {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[tokio::test]
async fn recalls_work_across_sessions_but_does_not_persist_the_context() {
    offline_guard::offline_process();
    let h = harness::harness(harness::Options::default()).await;
    let binary = PathBuf::from(env!("CARGO_BIN_EXE_dusk"));
    let root = h.agent_dir.join("memory");
    let child = Command::new(&binary)
        .arg("--dusk-memory-host")
        .arg(&root)
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let mut host = Host(child);
    tokio::time::timeout(Duration::from_secs(5), async {
        while !root.join("index.sqlite").is_file() {
            assert!(host.0.try_wait().unwrap().is_none());
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    dusk_memory::enable_cli(binary);

    h.provider.push(FauxResponse::tool_call(
        "write-script",
        "write",
        json!({"path":"arvore.py", "content":"print('raw-script-content-sentinel')"}),
    ));
    h.provider.push(FauxResponse::text("Script de botânica criado para catalogar folhas compostas."));
    h.session.prompt("Create a script. raw-prompt-sentinel", Vec::new()).await.unwrap();
    let next =
        harness::open_session(&h.services, SessionManager::create(&h.cwd, Some(&h.agent_dir.join("sessions")))).await;
    h.provider.push(FauxResponse::text("Actividade recuperada."));
    next.prompt("O que fizemos?", Vec::new()).await.unwrap();
    let read_context = || {
        h.requests()
            .last()
            .unwrap()
            .messages
            .iter()
            .filter_map(|message| match message {
                Message::User(user) => Some(user.content.text()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    let context = read_context();
    assert!(context.contains("<dusk_work_memory>") && context.contains("arvore.py"), "{context}");
    assert!(!context.contains("raw-prompt-sentinel") && !context.contains("raw-script-content-sentinel"));
    let session_log = fs::read_to_string(next.session_file().unwrap()).unwrap();
    assert!(session_log.contains("native_memory"), "stable memory guidance should persist");
    assert!(!session_log.contains("arvore.py"), "recalled artifact leaked into the session log");
    assert!(!session_log.contains("catalogar folhas compostas"));

    let private = harness::open_session(&h.services, SessionManager::in_memory(&h.cwd)).await;
    h.provider.push(FauxResponse::text("Sem memória persistente."));
    private.prompt("Mostre o arquivo", Vec::new()).await.unwrap();
    assert!(!read_context().contains("<dusk_work_memory>"));

    h.settings.set_native_memory(false);
    h.provider.push(FauxResponse::text("Memória desativada."));
    next.prompt("Qual era a atividade?", Vec::new()).await.unwrap();
    assert!(!read_context().contains("<dusk_work_memory>"));
}

#[cfg(unix)]
#[tokio::test]
async fn separate_cli_processes_recall_an_exact_name_after_creating_a_script() {
    use std::os::unix::fs::FileTypeExt;

    use cli_support::{isolate, mock_server, setup, text_body, tool_call_body};

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let (url, requests) = mock_server(vec![
        text_body("Tudo certo."),
        tool_call_body("create-script", "write", r#"{"path":"inventario.py","content":"print('raw-code-sentinel')"}"#),
        text_body("Criei o inventário para contar arquivos CSV por mês. Ainda falta testar com uma pasta vazia."),
        text_body("Nilo Venturim"),
    ])
    .await;
    setup(root, &url);
    let model = "deepseek-v4.1-flash";
    let provider = "opencode-go";
    let models_path = root.join("agent/models.json");
    let models = json!({"providers": {provider: {"baseUrl": url, "api":"openai-completions", "apiKey":"local-test-key",
        "models": [{"id": model, "contextWindow": 100000, "maxTokens": 4000}]}}});
    fs::write(&models_path, models.to_string()).unwrap();
    let registry = pi_ai::ModelRegistry::load(&models_path).unwrap();
    assert_eq!(registry.find(provider, model).unwrap().base_url, url);
    let binary = std::env::var_os("DUSK_MEMORY_TEST_BINARY")
        .map_or_else(|| PathBuf::from(env!("CARGO_BIN_EXE_dusk")), PathBuf::from);
    let memory = root.join("agent/memory");
    let mut host = Host(Command::new(&binary).args(["--dusk-memory-host"]).arg(&memory).spawn().unwrap());
    tokio::time::timeout(Duration::from_secs(5), async {
        while !fs::metadata(memory.join("host.sock")).is_ok_and(|file| file.file_type().is_socket()) {
            assert!(host.0.try_wait().unwrap().is_none());
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();

    let run = |prompt: &'static str| {
        let (root, binary) = (root.to_path_buf(), binary.clone());
        async move {
            let output = tokio::task::spawn_blocking(move || {
                isolate(&mut Command::new(binary), &root)
                    .env("DUSK_CODING_AGENT_DIR", root.join("agent"))
                    .current_dir(root.join("work"))
                    .args([
                        "--offline",
                        "--no-mcp",
                        "--provider",
                        provider,
                        "--model",
                        model,
                        "--thinking",
                        "off",
                        "-p",
                        prompt,
                    ])
                    .output()
                    .unwrap()
            })
            .await
            .unwrap();
            assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
            String::from_utf8(output.stdout).unwrap()
        }
    };
    run("Salve na memória o nome Nilo Venturim.").await;
    run("Crie um script Python para contar arquivos CSV por mês.").await;
    assert!(root.join("work/inventario.py").is_file());
    assert!(run("Qual foi o nome que pedi para salvar na memória?").await.contains("Nilo Venturim"));
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 4);
    assert!(requests.iter().all(|request| request["model"] == model));
    let last = requests.last().unwrap().to_string();
    assert!(last.contains("Nilo Venturim"), "saved name missing from model input: {last}");
    assert!(last.contains("contar arquivos CSV por mês"), "script objective missing: {last}");
    assert!(last.contains("falta testar com uma pasta vazia"), "pending work missing: {last}");
    assert!(last.contains("inventario.py"));
    assert!(last.contains("native_memory") && last.contains("use the native memory tool once"));
    assert!(last.contains("Archived source (path and ID)"));
    assert!(!last.contains("raw-code-sentinel"));
    let workspace = dusk_memory::workspace_key(&root.join("work").canonicalize().unwrap());
    let snapshot = fs::read_dir(memory.join("source").join(&workspace)).unwrap().next().unwrap().unwrap();
    assert_eq!(
        dusk_memory::read_source(&root.join("agent"), &workspace, snapshot.file_name().to_str().unwrap(), 1).unwrap(),
        fs::read_to_string(root.join("work/inventario.py")).unwrap()
    );
}

#[tokio::test]
async fn global_memory_suppression_update_delete_and_hybrid_recall_work_end_to_end() {
    offline_guard::offline_process();
    let binary = PathBuf::from(env!("CARGO_BIN_EXE_dusk"));
    dusk_memory::enable_cli(binary.clone());
    let h = harness::harness(harness::Options::default()).await;
    let root = h.agent_dir.join("memory");
    let child = Command::new(&binary)
        .arg("--dusk-memory-host")
        .arg(&root)
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let mut host = Host(child);
    tokio::time::timeout(Duration::from_secs(5), async {
        while !root.join("index.sqlite").is_file() {
            assert!(host.0.try_wait().unwrap().is_none());
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();

    // 1. Save a user-global preference note in workspace A; reply "Salvo, Enzo." -> NO duplicate automatic note.
    h.provider.push(FauxResponse::tool_call(
        "save-pref-1",
        "memory",
        json!({
            "action": "save",
            "scope": "global",
            "title": "Preferência de navegador do Enzo",
            "details": "Usa Obscura em vez de Chromium via CDP local.",
            "topics": ["obscura", "preferencias"]
        }),
    ));
    h.provider.push(FauxResponse::text("Salvo, Enzo."));
    h.session.prompt("Salve na memória global que eu uso Obscura.", Vec::new()).await.unwrap();

    // Verify no redundant "Salvo, Enzo." automatic note was recorded in workspace A.
    let ws_a = dusk_memory::workspace_key(&h.cwd.canonicalize().unwrap());
    let ws_a_search = dusk_memory::search(&h.agent_dir, ws_a.clone(), "probe".into(), "Salvo").await.unwrap();
    assert!(!ws_a_search.contains("Salvo, Enzo."), "redundant auto note leaked: {ws_a_search}");

    // 2. Open a session in a completely different workspace B and ask with conceptual wording ("navegador").
    let ws_b_dir = tempfile::tempdir().unwrap();
    let mut services_b = h.services.clone();
    services_b.cwd = ws_b_dir.path().to_path_buf();
    let other_ws_session = harness::open_session(
        &services_b,
        SessionManager::create(ws_b_dir.path(), Some(&h.agent_dir.join("sessions"))),
    )
    .await;
    h.provider.push(FauxResponse::text("Você usa o Obscura."));
    other_ws_session.prompt("Qual browser ou navegador eu uso?", Vec::new()).await.unwrap();
    let last_user_text = h
        .requests()
        .last()
        .unwrap()
        .messages
        .iter()
        .filter_map(|message| match message {
            Message::User(user) => Some(user.content.text()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(last_user_text.contains("[global, "), "global memory missing in workspace B: {last_user_text}");
    assert!(last_user_text.contains("Obscura"), "global content missing in workspace B: {last_user_text}");

    // 3. Update the global note via `memory action=update` (no scope needed — resolves global automatically).
    h.provider.push(FauxResponse::tool_call(
        "upd-pref-1",
        "memory",
        json!({
            "action": "update",
            "entry": "note-save-pref-1",
            "title": "Preferência de navegador atualizada",
            "details": "Usa Obscura com porta 9222 em modo stealth."
        }),
    ));
    h.provider.push(FauxResponse::text("Atualizado."));
    other_ws_session.prompt("Atualize minha nota de navegador.", Vec::new()).await.unwrap();
    let ws_b = dusk_memory::workspace_key(&ws_b_dir.path().canonicalize().unwrap());
    let after_update = dusk_memory::search(&h.agent_dir, ws_b.clone(), "probe".into(), "stealth").await.unwrap();
    assert!(after_update.contains("Preferência de navegador atualizada"), "{after_update}");
    assert!(!after_update.contains("Atualizado."), "redundant auto note after update: {after_update}");

    // 4. Delete the global note via `memory action=delete`; deleted text must not be re-recorded automatically.
    h.provider.push(FauxResponse::tool_call(
        "del-pref-1",
        "memory",
        json!({
            "action": "delete",
            "entry": "note-save-pref-1"
        }),
    ));
    h.provider.push(FauxResponse::text("Removi a nota sobre Obscura stealth."));
    other_ws_session.prompt("Apague a nota de navegador.", Vec::new()).await.unwrap();
    let after_delete = dusk_memory::search(&h.agent_dir, ws_b, "probe".into(), "Obscura stealth").await.unwrap();
    assert!(!after_delete.contains("Preferência de navegador atualizada"), "{after_delete}");
    assert!(!after_delete.contains("Removi a nota sobre Obscura stealth"), "{after_delete}");

    // 5. Explicit workspace save combined with code edit enriches the saved note with archived source (no duplicate).
    let code_session =
        harness::open_session(&h.services, SessionManager::create(&h.cwd, Some(&h.agent_dir.join("sessions")))).await;
    h.provider.push(FauxResponse::tool_call(
        "write-mod",
        "write",
        json!({"path": "engine.rs", "content": "pub fn run_hybrid_engine() -> usize { 42 }\n"}),
    ));
    h.provider.push(FauxResponse::tool_call(
        "save-code-1",
        "memory",
        json!({
            "action": "save",
            "scope": "workspace",
            "title": "Motor híbrido implementado",
            "details": "Adicionado engine.rs com função principal.",
            "files": ["engine.rs"]
        }),
    ));
    h.provider.push(FauxResponse::text("Pronto, motor híbrido criado."));
    code_session.prompt("Crie engine.rs e salve na memória.", Vec::new()).await.unwrap();
    let enriched = dusk_memory::search(&h.agent_dir, ws_a, "probe".into(), "run_hybrid_engine").await.unwrap();
    assert!(enriched.contains("Motor híbrido implementado"), "{enriched}");
    assert!(enriched.contains("Archived source (path and ID):"), "{enriched}");
    assert!(!enriched.contains("Pronto, motor híbrido criado."), "duplicate auto note created: {enriched}");
}
