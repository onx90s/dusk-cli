use std::fs;

use super::{Note, NoteEnrich, NoteUpdate, Status, global_scope, store::Store, workspace_key};

pub(super) fn note(scope: &str, session: &str, date: &str, summary: &str, topics: &[&str]) -> Note {
    Note {
        workspace: workspace_key(scope.as_ref()),
        session: session.into(),
        entry: "00000001".into(),
        timestamp: format!("{date}T10:00:00.000Z"),
        status: Status::Finished,
        summary: summary.into(),
        activity: "write: 1 succeeded, 0 failed".into(),
        files: Vec::new(),
        topics: topics.iter().map(|word| (*word).into()).collect(),
    }
}

#[test]
fn graph_links_accent_insensitive_results_without_crossing_workspaces() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    for note in [
        note("plants", "leaves", "2026-12-01", "Folhas compostas", &["botânica"]),
        note("plants", "trees", "2026-12-02", "Árvore nativa", &["botânica"]),
        note("plants", "latest", "2026-12-03", "Projeto recente", &[]),
        note("unrelated", "hidden", "2026-12-04", "Árvore particular", &["botânica"]),
    ] {
        store.record(&note).unwrap();
    }
    let workspace = workspace_key("plants".as_ref());
    let result = store.recall(&workspace, "current", "Fale sobre: \"arvore\"").unwrap();
    assert!(result.contains("[recent activity, finished] (session latest"));
    assert!(result.starts_with("- 2026-12-02") && result.contains("Árvore nativa"));
    assert!(result.contains("[linked note, finished] (session leaves"));
    assert!(!result.contains("particular"));
    assert!(!store.recall(&workspace, "trees", "arvore").unwrap().contains("Árvore nativa"));
    assert!(store.recall(&workspace, "current", "").unwrap().contains("Projeto recente"));
}

#[test]
fn lookup_prioritizes_short_design_terms_over_unrelated_backlinks() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    for note in [
        note("work", "3d-sketch", "2026-12-01", "Title: Render árvore 3D", &["tree", "render"]),
        note("work", "updates", "2026-12-03", "Check changelog", &["release"]),
        note("work", "release", "2026-12-02", "Another release entry", &["release"]),
    ] {
        store.record(&note).unwrap();
    }
    let result = store.recall(&workspace_key("work".as_ref()), "current", "let's create a 3D arvore").unwrap();
    assert!(result.starts_with("- 2026-12-01") && result.contains("Render árvore 3D"));
    assert!(result.contains("Check changelog"));
    assert!(!result.contains("Another release entry"));
}

#[test]
fn source_is_deduplicated_and_scoped_to_the_workspace() {
    let dir = tempfile::tempdir().unwrap();
    let a = workspace_key("a".as_ref());
    let b = workspace_key("b".as_ref());
    let code = "pub fn main() {\r\n    println!(\"árvore 3D\");\r\n}";
    let id = crate::archive(dir.path(), &a, code).unwrap();
    assert_eq!(id, crate::archive(dir.path(), &a, code).unwrap());
    assert_eq!(fs::read_dir(dir.path().join("memory/source").join(&a)).unwrap().count(), 1);
    assert_eq!(crate::read_source(dir.path(), &a, &id, 1).unwrap(), code);
    assert_eq!(crate::read_source(dir.path(), &a, &id, 3).unwrap(), "}");
    assert!(crate::read_source(dir.path(), &b, &id, 1).is_err());
}

#[test]
fn checkpoint_survives_restart_and_repeated_writes_without_duplicate_files() {
    let dir = tempfile::tempdir().unwrap();
    let note = note("repo", "first", "2026-12-06", "Relatório de arquivos", &["relatório"]);
    let mut store = Store::open(dir.path()).unwrap();
    store.record(&note).unwrap();
    store.record(&note).unwrap();
    drop(store);
    let store = Store::open(dir.path()).unwrap();
    assert_eq!(
        store.recall(&note.workspace, "second", "relatorio").unwrap().matches("Relatório de arquivos").count(),
        1
    );
    let day = dir.path().join("notes").join(&note.workspace).join("2026/12/06");
    let files: Vec<_> = fs::read_dir(day).unwrap().map(|file| file.unwrap().path()).collect();
    assert_eq!(files.len(), 1);
    assert!(fs::read_to_string(&files[0]).unwrap().contains("Relatório de arquivos"));
}

#[test]
fn rejects_path_components_at_the_boundary() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    let mut note = note("repo", "first", "2026-12-06", "file", &[]);
    note.workspace = "../escape".into();
    assert!(store.record(&note).is_err());
    assert!(!dir.path().join("notes").exists());
}

#[test]
fn prefix_and_multi_term_search_ranks_exact_project_hits_and_supports_current_session() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    for entry in [
        note("app", "s1", "2026-12-01", "Title: Otimização do banco SQLite\nArquitetura cache WAL", &["sqlite"]),
        note("app", "s2", "2026-12-02", "Title: Tema dark do terminal\nAjuste de cores", &["theme"]),
        note("app", "current", "2026-12-03", "Title: Nova API de memória\nEndpoints e símbolos", &["memoria"]),
    ] {
        store.record(&entry).unwrap();
    }
    let workspace = workspace_key("app".as_ref());
    let prefix = store.recall(&workspace, "other", "otimiz sql").unwrap();
    assert!(prefix.starts_with("- 2026-12-01") && prefix.contains("Otimização do banco SQLite"), "{prefix}");
    let current_excluded = store.recall_with(&workspace, "current", "memória", false).unwrap();
    assert!(!current_excluded.contains("Nova API de memória"), "{current_excluded}");
    let current_included = store.recall_with(&workspace, "current", "memória", true).unwrap();
    assert!(current_included.contains("Nova API de memória"), "{current_included}");
}

#[test]
fn global_memory_is_shared_across_workspaces_without_leaking_project_notes() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    let mut global_note = note(
        "ignored",
        "g1",
        "2026-12-01",
        "Title: Perfil do usuário\nPrefere respostas diretas em Rust e usa navegador Obscura.",
        &["preferencias"],
    );
    global_note.workspace = global_scope();
    store.record(&global_note).unwrap();
    store
        .record(&note("repo-a", "a1", "2026-12-02", "Title: Segredo do repo A\nArquitetura interna Alpha", &["alpha"]))
        .unwrap();
    store.record(&note("repo-b", "b1", "2026-12-03", "Title: Projeto B\nPipeline de gráficos", &["graficos"])).unwrap();

    let ws_b = workspace_key("repo-b".as_ref());
    let result = store.recall(&ws_b, "s-new", "qual navegador eu uso?").unwrap();
    assert!(result.contains("[global, "), "{result}");
    assert!(result.contains("Obscura"), "{result}");
    assert!(!result.contains("Alpha"), "project A leaked into project B: {result}");

    // Even when query is unrelated to global keywords, the recent global note is surfaced in a fresh workspace.
    let ws_c = workspace_key("repo-c".as_ref());
    let fresh = store.recall(&ws_c, "s-new", "como começar").unwrap();
    assert!(fresh.contains("[global, recent activity, finished]") && fresh.contains("Perfil do usuário"), "{fresh}");
    assert!(!fresh.contains("Alpha") && !fresh.contains("Pipeline de gráficos"), "{fresh}");
}

#[test]
fn hybrid_search_recalls_inflected_and_conceptual_matches_without_exact_words() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    for entry in [
        note(
            "app",
            "s1",
            "2026-12-01",
            "Title: Fluxo OAuth com refresh automático e chave HMAC\nRenovação contínua de credenciais",
            &["oauth", "hmac"],
        ),
        note("app", "s2", "2026-12-02", "Title: Tema de cores do terminal\nPaleta escura", &["theme"]),
        note("app", "s3", "2026-12-03", "Title: Otimização de velocidade do índice\nCache em memória", &["cache"]),
    ] {
        store.record(&entry).unwrap();
    }
    let workspace = workspace_key("app".as_ref());

    // Zero overlapping words: "login conta sem expirar" -> finds OAuth/refresh via semantic concept vector.
    let semantic = store.recall(&workspace, "other", "como ficou o login da conta sem expirar?").unwrap();
    assert!(semantic.contains("Fluxo OAuth com refresh automático"), "{semantic}");
    assert!(semantic.contains("[semantic match, finished]"), "{semantic}");

    // Morphological inflection: "otimizar" matches "Otimização" even though FTS5 prefix "otimizar"* fails.
    let inflected = store.recall(&workspace, "other", "preciso otimizar o desempenho lento").unwrap();
    assert!(inflected.contains("Otimização de velocidade do índice"), "{inflected}");
}

#[test]
fn update_enrich_and_delete_keep_sqlite_vectors_and_markdown_in_sync() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    let original = note("repo", "s1", "2026-12-06", "Title: Nota inicial\nUsa SQLite simples", &["sqlite"]);
    let ws = original.workspace.clone();
    store.record(&original).unwrap();

    // Enrich appends archived sources + symbols without creating duplicate notes or duplicate .md files.
    let enriched = store
        .enrich(&NoteEnrich {
            workspace: ws.clone(),
            session: "s1".into(),
            entry: "00000001".into(),
            append_summary: "\nCode symbols:\n- src/store.rs: recall_with\n\nArchived source (path and ID):\n- src/store.rs: deadbeef\n".into(),
            extra_files: vec!["src/store.rs".into()],
            extra_topics: vec!["recall_with".into()],
        })
        .unwrap();
    assert!(enriched);
    let after_enrich = store.recall(&ws, "s2", "recall_with").unwrap();
    assert!(
        after_enrich.contains("Archived source (path and ID):") && after_enrich.contains("src/store.rs"),
        "{after_enrich}"
    );

    // Update replaces text, vector, FTS, and .md mirror cleanly.
    let updated = store
        .update(&NoteUpdate {
            workspace: ws.clone(),
            entry: "00000001".into(),
            session: None,
            timestamp: "2026-12-06T12:00:00.000Z".into(),
            status: Status::Finished,
            summary: "Title: Nota atualizada\nAgora usa busca híbrida com vetores".into(),
            activity: "explicit detailed memory note updated".into(),
            files: vec!["src/hybrid.rs".into()],
            topics: vec!["hibrida".into()],
        })
        .unwrap();
    assert!(updated);
    let after_update = store.recall(&ws, "s2", "hibrida").unwrap();
    assert!(after_update.contains("Nota atualizada") && !after_update.contains("Nota inicial"), "{after_update}");
    let day = dir.path().join("notes").join(&ws).join("2026/12/06");
    let md_files: Vec<_> = fs::read_dir(&day).unwrap().map(|entry| entry.unwrap().path()).collect();
    assert_eq!(md_files.len(), 1);
    assert!(fs::read_to_string(&md_files[0]).unwrap().contains("Nota atualizada"));

    // Delete removes DB rows (notes/search/vectors/links) and removes the .md file.
    let deleted = store.delete(&ws, "00000001", None).unwrap();
    assert_eq!(deleted, 1);
    assert!(store.recall(&ws, "s2", "hibrida").unwrap().is_empty());
    let remaining: Vec<_> = fs::read_dir(&day).unwrap().collect();
    assert!(remaining.is_empty(), "markdown mirror should be removed on delete");
}

#[test]
fn rebuild_restores_notes_fts_vectors_and_links_from_markdown_mirrors() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    let mut ws_note = note(
        "rebuild-repo",
        "sess-1",
        "2026-12-06",
        "Title: Arquitetura CLI\nDecisao sobre locks no JSONL",
        &["cli", "jsonl"],
    );
    ws_note.files = vec!["src/session/storage.rs".into()];
    let ws = ws_note.workspace.clone();
    let global_note = Note {
        workspace: global_scope(),
        session: "sess-g".into(),
        entry: "g1".into(),
        timestamp: "2026-12-06T11:00:00.000Z".into(),
        status: Status::Finished,
        summary: "Title: Preferencia global\nUsar Rust otimizado".into(),
        activity: "explicit detailed memory note saved".into(),
        files: Vec::new(),
        topics: vec!["rust".into()],
    };
    store.record(&ws_note).unwrap();
    store.record(&global_note).unwrap();
    let before = store.stats(&ws).unwrap();
    assert_eq!(before.notes_total, 2);
    assert_eq!(before.workspace_notes, 1);
    assert_eq!(before.global_notes, 1);
    assert_eq!(before.vectors, 2);
    drop(store);

    // Wipe the SQLite database completely and rebuild strictly from the Markdown mirrors.
    for file in ["index.sqlite", "index.sqlite-wal", "index.sqlite-shm"] {
        let path = dir.path().join(file);
        if path.exists() {
            fs::remove_file(path).unwrap();
        }
    }

    let mut restored = Store::open(dir.path()).unwrap();
    let rebuild = restored.rebuild_from_markdown().unwrap();
    assert_eq!(rebuild.scanned_files, 2);
    assert_eq!(rebuild.indexed_notes, 2);
    assert_eq!(rebuild.skipped_files, 0);

    let after = restored.stats(&ws).unwrap();
    assert_eq!(after.notes_total, 2);
    assert_eq!(after.workspace_notes, 1);
    assert_eq!(after.global_notes, 1);
    assert_eq!(after.vectors, 2);
    assert_eq!(after.links, before.links);

    let recalled = restored.recall(&ws, "sess-2", "locks JSONL").unwrap();
    assert!(recalled.contains("Arquitetura CLI") && recalled.contains("src/session/storage.rs"), "{recalled}");
    let recalled_global = restored.recall(&ws, "sess-2", "Rust otimizado").unwrap();
    assert!(recalled_global.contains("Preferencia global"), "{recalled_global}");

    let prune = restored.prune().unwrap();
    assert!(prune.db_bytes_after > 0);
}

#[test]
fn reset_wipes_all_workspaces_global_notes_markdown_and_sources() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    let ws1 = note("repo-one", "sess-1", "2026-12-06", "Title: Repo one\nFirst workspace note", &["alpha"]);
    let ws2 = note("repo-two", "sess-2", "2026-12-06", "Title: Repo two\nSecond workspace note", &["beta"]);
    let global_note = Note {
        workspace: global_scope(),
        session: "sess-g".into(),
        entry: "g1".into(),
        timestamp: "2026-12-06T12:00:00.000Z".into(),
        status: Status::Finished,
        summary: "Title: Global fact\nShared across workspaces".into(),
        activity: "explicit detailed memory note saved".into(),
        files: Vec::new(),
        topics: vec!["global".into()],
    };
    store.record(&ws1).unwrap();
    store.record(&ws2).unwrap();
    store.record(&global_note).unwrap();
    let source_dir = dir.path().join("source").join(&ws1.workspace);
    fs::create_dir_all(&source_dir).unwrap();
    fs::write(source_dir.join("snap1.txt"), "fn main() {}\n").unwrap();

    let report = store.reset().unwrap();
    assert_eq!(report.deleted_notes, 3);
    assert_eq!(report.deleted_markdown_files, 3);
    assert_eq!(report.deleted_sources, 1);

    let after = store.stats(&ws1.workspace).unwrap();
    assert_eq!(after.notes_total, 0);
    assert_eq!(after.workspace_notes, 0);
    assert_eq!(after.global_notes, 0);
    assert_eq!(after.links, 0);
    assert_eq!(after.vectors, 0);
    assert_eq!(after.sources, 0);
    assert!(!dir.path().join("notes").exists());
    assert!(!dir.path().join("source").exists());
    assert!(store.recall(&ws1.workspace, "sess-3", "Repo one").unwrap().is_empty());
    assert!(store.recall(&ws2.workspace, "sess-3", "Global fact").unwrap().is_empty());
}

#[test]
fn retention_evicts_oldest_auto_notes_while_preserving_all_curated_notes() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    let scope = "/tmp/retention-ws";
    let ws = workspace_key(scope.as_ref());

    let mut curated =
        note(scope, "curated", "2026-01-01", "Architecture decision: use mimalloc", &["architecture", "mimalloc"]);
    curated.entry = "note-arch-1".into();
    store.record(&curated).unwrap();

    for i in 0..5 {
        let mut auto = note(
            scope,
            &format!("sess-{i}"),
            &format!("2026-01-0{}", i + 2),
            &format!("Auto turn {i} worked on routine task"),
            &[],
        );
        auto.entry = format!("entry-{i}");
        store.record(&auto).unwrap();
    }

    let evicted = store.enforce_workspace_retention(&ws, 2).unwrap();
    assert_eq!(evicted, 3);

    let stats = store.stats(&ws).unwrap();
    // 1 curated + 2 newest auto notes remain.
    assert_eq!(stats.workspace_notes, 3);

    let recalled_curated = store.recall(&ws, "sess-next", "mimalloc architecture").unwrap();
    assert!(recalled_curated.contains("note-arch-1"));

    let recalled_newest = store.recall(&ws, "sess-next", "Auto turn 4").unwrap();
    assert!(recalled_newest.contains("entry-4"));
    assert!(!recalled_newest.contains("entry-0"));
}
