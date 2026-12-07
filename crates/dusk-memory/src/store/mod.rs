use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rusqlite::{Connection, OptionalExtension, params};

use crate::{MemoryStats, Note, NoteEnrich, NoteUpdate, PruneStats, RebuildStats, ResetStats, global_scope, hybrid};

mod helpers;

use helpers::*;
pub(super) use helpers::{clear_dir_tree, valid_workspace};

pub(super) struct Store {
    root: PathBuf,
    db: Connection,
}

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

const VECTOR_SEMANTIC_FLOOR: f32 = 0.28;
const VECTOR_BOOST_FLOOR: f32 = 0.14;
const RRF_K: f32 = 30.0;
const MAX_VECTOR_HITS: usize = 20;
/// Bounded recent vector scan per scope; curated `note-%` entries are always scanned in full.
const MAX_RECENT_VECTOR_SCAN: i64 = 400;
/// Automatic turn-capture retention per workspace; curated `note-%` entries are never evicted.
const MAX_AUTO_NOTES_PER_WORKSPACE: usize = 500;

impl Store {
    pub(super) fn open(root: &Path) -> Result<Self> {
        let db = Connection::open(root.join("index.sqlite"))?;
        db.busy_timeout(Duration::from_millis(2000))?;
        db.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA temp_store = MEMORY;
             PRAGMA cache_size = -2048;
             PRAGMA mmap_size = 8388608;
             PRAGMA wal_autocheckpoint = 400;
             PRAGMA foreign_keys = ON;
             CREATE TABLE IF NOT EXISTS notes (
                id INTEGER PRIMARY KEY, workspace TEXT NOT NULL, session TEXT NOT NULL, entry TEXT NOT NULL,
                timestamp TEXT NOT NULL, status TEXT NOT NULL, summary TEXT NOT NULL, activity TEXT NOT NULL,
                files TEXT NOT NULL, UNIQUE(workspace, session, entry)
             );
             CREATE INDEX IF NOT EXISTS recent_notes ON notes(workspace, timestamp DESC, id DESC);
             CREATE VIRTUAL TABLE IF NOT EXISTS search USING fts5(workspace, body, tokenize='unicode61 remove_diacritics 2');
             CREATE TABLE IF NOT EXISTS links (
                workspace TEXT NOT NULL, label TEXT NOT NULL, note INTEGER NOT NULL REFERENCES notes(id) ON DELETE CASCADE,
                PRIMARY KEY(workspace, label, note)
             ) WITHOUT ROWID;
             CREATE INDEX IF NOT EXISTS note_links ON links(note, label);
             CREATE TABLE IF NOT EXISTS vectors (
                note INTEGER PRIMARY KEY REFERENCES notes(id) ON DELETE CASCADE,
                workspace TEXT NOT NULL,
                dim INTEGER NOT NULL,
                vec BLOB NOT NULL
             );
             CREATE INDEX IF NOT EXISTS vectors_workspace ON vectors(workspace);",
        )?;
        let mut store = Self { root: root.to_owned(), db };
        store.backfill_vectors()?;
        Ok(store)
    }

    fn backfill_vectors(&mut self) -> Result<()> {
        let missing: Vec<(i64, String, String)> = {
            let mut stmt = self.db.prepare(
                "SELECT n.id, n.workspace, s.body
                 FROM notes n
                 JOIN search s ON s.rowid = n.id
                 LEFT JOIN vectors v ON v.note = n.id
                 WHERE v.note IS NULL OR v.dim <> ?1",
            )?;
            let rows = stmt.query_map(params![hybrid::VECTOR_DIM as i64], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?))
            })?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            out
        };
        if missing.is_empty() {
            return Ok(());
        }
        let tx = self.db.transaction()?;
        {
            let mut upsert =
                tx.prepare_cached("INSERT OR REPLACE INTO vectors(note, workspace, dim, vec) VALUES(?1, ?2, ?3, ?4)")?;
            for (id, workspace, body) in missing {
                let encoded = hybrid::encode_vector(&hybrid::embed(&body));
                upsert.execute(params![id, workspace, hybrid::VECTOR_DIM as i64, encoded])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub(super) fn optimize(&self) {
        let _ = self.db.execute_batch("PRAGMA optimize;");
    }

    pub(super) fn stats(&self, workspace: &str) -> Result<MemoryStats> {
        let global = global_scope();
        let notes_total: i64 = self.db.query_row("SELECT COUNT(*) FROM notes", [], |row| row.get(0))?;
        let workspace_notes: i64 = if valid_workspace(workspace) {
            self.db.query_row("SELECT COUNT(*) FROM notes WHERE workspace=?1", params![workspace], |row| row.get(0))?
        } else {
            0
        };
        let global_notes: i64 =
            self.db.query_row("SELECT COUNT(*) FROM notes WHERE workspace=?1", params![&global], |row| row.get(0))?;
        let workspaces: i64 = self.db.query_row("SELECT COUNT(DISTINCT workspace) FROM notes", [], |row| row.get(0))?;
        let links: i64 = self.db.query_row("SELECT COUNT(*) FROM links", [], |row| row.get(0))?;
        let vectors: i64 = self.db.query_row("SELECT COUNT(*) FROM vectors", [], |row| row.get(0))?;
        let (notes_bytes, _) = dir_usage(&self.root.join("notes"));
        let (source_bytes, sources) = dir_usage(&self.root.join("source"));
        let db_bytes = db_disk_bytes(&self.root);
        Ok(MemoryStats {
            notes_total: notes_total.max(0) as u64,
            workspace_notes: workspace_notes.max(0) as u64,
            global_notes: global_notes.max(0) as u64,
            workspaces: workspaces.max(0) as u64,
            links: links.max(0) as u64,
            vectors: vectors.max(0) as u64,
            sources,
            db_bytes,
            notes_bytes,
            source_bytes,
        })
    }

    pub(super) fn rebuild_from_markdown(&mut self) -> Result<RebuildStats> {
        let started = Instant::now();
        let mut scanned_files = 0u64;
        let mut indexed_notes = 0u64;
        let mut skipped_files = 0u64;
        let notes_root = self.root.join("notes");
        let mut parsed = Vec::new();
        if notes_root.is_dir() {
            for ws_entry in fs::read_dir(&notes_root)?.flatten() {
                let ws_path = ws_entry.path();
                if !ws_path.is_dir() {
                    continue;
                }
                let Some(workspace) = ws_path.file_name().and_then(|name| name.to_str()) else {
                    continue;
                };
                if !valid_workspace(workspace) {
                    continue;
                }
                let mut files = Vec::new();
                collect_markdown_files(&ws_path, &mut files);
                files.sort();
                for file in files {
                    scanned_files += 1;
                    match fs::read_to_string(&file).ok().and_then(|text| parse_markdown_note(workspace, &text)) {
                        Some(note) => parsed.push(note),
                        None => skipped_files += 1,
                    }
                }
            }
        }

        let tx = self.db.transaction()?;
        tx.execute_batch(
            "DELETE FROM links;
             DELETE FROM vectors;
             DELETE FROM search;
             DELETE FROM notes;",
        )?;
        for note in &parsed {
            if validate_note_fields(
                &note.workspace,
                &note.session,
                &note.entry,
                &note.timestamp,
                &note.summary,
                &note.activity,
                &note.files,
                &note.topics,
            )
            .is_err()
            {
                skipped_files += 1;
                continue;
            }
            let files = note.files.join(", ");
            if index(&tx, note, &files)? {
                indexed_notes += 1;
            }
        }
        tx.commit()?;
        let _ = self.db.execute_batch("PRAGMA wal_checkpoint(TRUNCATE); PRAGMA optimize;");
        Ok(RebuildStats {
            scanned_files,
            indexed_notes,
            skipped_files,
            duration_ms: started.elapsed().as_millis() as u64,
        })
    }

    pub(super) fn prune(&mut self) -> Result<PruneStats> {
        let db_bytes_before = db_disk_bytes(&self.root);
        let workspaces: Vec<String> = {
            let mut stmt = self.db.prepare("SELECT DISTINCT workspace FROM notes")?;
            let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            out
        };
        for workspace in workspaces {
            let _ = self.enforce_workspace_retention(&workspace, MAX_AUTO_NOTES_PER_WORKSPACE);
        }
        let removed_empty_dirs =
            prune_empty_dirs(&self.root.join("notes")) + prune_empty_dirs(&self.root.join("source"));
        self.db.execute_batch("PRAGMA wal_checkpoint(TRUNCATE); VACUUM; PRAGMA optimize;")?;
        let db_bytes_after = db_disk_bytes(&self.root);
        Ok(PruneStats { removed_empty_dirs, db_bytes_before, db_bytes_after })
    }

    pub(super) fn reset(&mut self) -> Result<ResetStats> {
        let deleted_notes: i64 = self.db.query_row("SELECT COUNT(*) FROM notes", [], |row| row.get(0))?;
        let tx = self.db.transaction()?;
        tx.execute_batch(
            "DELETE FROM links;
             DELETE FROM vectors;
             DELETE FROM search;
             DELETE FROM notes;",
        )?;
        tx.commit()?;
        let deleted_markdown_files = clear_dir_tree(&self.root.join("notes"));
        let deleted_sources = clear_dir_tree(&self.root.join("source"));
        self.db.execute_batch("PRAGMA wal_checkpoint(TRUNCATE); VACUUM; PRAGMA optimize;")?;
        Ok(ResetStats { deleted_notes: deleted_notes.max(0) as u64, deleted_markdown_files, deleted_sources })
    }

    pub(super) fn record(&mut self, note: &Note) -> Result<()> {
        let date = validate_note_fields(
            &note.workspace,
            &note.session,
            &note.entry,
            &note.timestamp,
            &note.summary,
            &note.activity,
            &note.files,
            &note.topics,
        )?;
        let files = note.files.join(", ");
        let tx = self.db.transaction()?;
        if !index(&tx, note, &files)? {
            return Ok(());
        }
        write_markdown(&self.root, note, date, &files, false)?;
        tx.commit()?;
        if !note.entry.starts_with("note-") {
            let _ = self.enforce_workspace_retention(&note.workspace, MAX_AUTO_NOTES_PER_WORKSPACE);
        }
        Ok(())
    }

    /// Cap automatic run notes per workspace while keeping 100% of curated `note-%` entries.
    pub(super) fn enforce_workspace_retention(&mut self, workspace: &str, max_auto_notes: usize) -> Result<usize> {
        let auto_count: i64 = self
            .db
            .prepare_cached("SELECT COUNT(*) FROM notes WHERE workspace=?1 AND entry NOT LIKE 'note-%'")?
            .query_row(params![workspace], |row| row.get(0))?;
        if auto_count as usize <= max_auto_notes {
            return Ok(0);
        }
        let excess = auto_count - max_auto_notes as i64;
        let tx = self.db.transaction()?;
        let evicted: Vec<(i64, String, String, String)> = {
            let mut stmt = tx.prepare_cached(
                "SELECT id, session, entry, timestamp FROM notes
                 WHERE workspace=?1 AND entry NOT LIKE 'note-%'
                 ORDER BY timestamp ASC, id ASC LIMIT ?2",
            )?;
            let rows = stmt.query_map(params![workspace, excess], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })?;
            let mut out = Vec::with_capacity(excess as usize);
            for row in rows {
                out.push(row?);
            }
            out
        };
        for (id, _, _, _) in &evicted {
            tx.execute("DELETE FROM search WHERE rowid=?1", params![id])?;
            tx.execute("DELETE FROM vectors WHERE note=?1", params![id])?;
            tx.execute("DELETE FROM links WHERE note=?1", params![id])?;
            tx.execute("DELETE FROM notes WHERE id=?1", params![id])?;
        }
        tx.commit()?;
        for (_, row_session, row_entry, timestamp) in &evicted {
            if let Some(date) = timestamp.get(..10) {
                remove_markdown_for_entry(&self.root, workspace, date, row_session, row_entry);
            }
        }
        Ok(evicted.len())
    }

    pub(super) fn update(&mut self, update: &NoteUpdate) -> Result<bool> {
        let date = validate_note_fields(
            &update.workspace,
            update.session.as_deref().unwrap_or("existing"),
            &update.entry,
            &update.timestamp,
            &update.summary,
            &update.activity,
            &update.files,
            &update.topics,
        )?;
        let tx = self.db.transaction()?;
        let found: Option<(i64, String, String)> = if let Some(session) = update.session.as_deref() {
            tx.prepare_cached(
                "SELECT id, session, timestamp FROM notes WHERE workspace=?1 AND entry=?2 AND session=?3 LIMIT 1",
            )?
            .query_row(params![update.workspace, update.entry, session], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })
            .optional()?
        } else {
            tx.prepare_cached(
                "SELECT id, session, timestamp FROM notes WHERE workspace=?1 AND entry=?2 ORDER BY id DESC LIMIT 1",
            )?
            .query_row(params![update.workspace, update.entry], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .optional()?
        };
        let Some((id, existing_session, old_timestamp)) = found else {
            return Ok(false);
        };
        let files = update.files.join(", ");
        tx.execute(
            "UPDATE notes SET timestamp=?1, status=?2, summary=?3, activity=?4, files=?5 WHERE id=?6",
            params![update.timestamp, update.status.label(), update.summary, update.activity, files, id],
        )?;
        let body = format!("{} {} {}", update.summary, files, update.topics.join(" "));
        tx.execute("UPDATE search SET body=?1 WHERE rowid=?2", params![body, id])?;
        let encoded = hybrid::encode_vector(&hybrid::embed(&body));
        tx.execute(
            "INSERT OR REPLACE INTO vectors(note, workspace, dim, vec) VALUES(?1, ?2, ?3, ?4)",
            params![id, update.workspace, hybrid::VECTOR_DIM as i64, encoded],
        )?;
        tx.execute("DELETE FROM links WHERE note=?1", params![id])?;
        insert_links(&tx, &update.workspace, id, &update.files, &update.topics)?;

        if let Some(old_date) = old_timestamp.get(..10) {
            remove_markdown_for_entry(&self.root, &update.workspace, old_date, &existing_session, &update.entry);
        }
        let rewritten = Note {
            workspace: update.workspace.clone(),
            session: existing_session,
            entry: update.entry.clone(),
            timestamp: update.timestamp.clone(),
            status: update.status,
            summary: update.summary.clone(),
            activity: update.activity.clone(),
            files: update.files.clone(),
            topics: update.topics.clone(),
        };
        write_markdown(&self.root, &rewritten, date, &files, true)?;
        tx.commit()?;
        Ok(true)
    }

    pub(super) fn enrich(&mut self, patch: &NoteEnrich) -> Result<bool> {
        if !valid_workspace(&patch.workspace)
            || !valid_id(&patch.session)
            || !valid_id(&patch.entry)
            || patch.append_summary.len() > 6_000
            || patch.extra_files.len() > 48
            || patch.extra_topics.len() > 32
            || patch
                .extra_files
                .iter()
                .chain(&patch.extra_topics)
                .any(|value| value.len() > 240 || value.chars().any(char::is_control))
        {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid memory enrich patch").into());
        }
        let tx = self.db.transaction()?;
        let found: Option<(i64, String, String, String, String, String)> = tx
            .prepare_cached(
                "SELECT id, timestamp, status, summary, activity, files
                 FROM notes WHERE workspace=?1 AND session=?2 AND entry=?3 LIMIT 1",
            )?
            .query_row(params![patch.workspace, patch.session, patch.entry], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?))
            })
            .optional()?;
        let Some((id, timestamp, status_str, mut summary, activity, existing_files)) = found else {
            return Ok(false);
        };
        let mut files: Vec<String> =
            existing_files.split(", ").map(str::trim).filter(|s| !s.is_empty()).map(ToOwned::to_owned).collect();
        for file in &patch.extra_files {
            if !files.contains(file) && files.len() < 48 {
                files.push(file.clone());
            }
        }
        let mut topics: Vec<String> = {
            let mut stmt = tx.prepare_cached("SELECT label FROM links WHERE note=?1")?;
            let rows = stmt.query_map(params![id], |row| row.get::<_, String>(0))?;
            let mut out = Vec::new();
            for row in rows {
                let label = row?;
                if let Some(topic) = label.strip_prefix("topic:") {
                    out.push(topic.to_owned());
                }
            }
            out
        };
        for topic in &patch.extra_topics {
            let folded = topic.to_lowercase();
            if !topics.contains(&folded) && topics.len() < 32 {
                topics.push(folded);
            }
        }
        if !patch.append_summary.trim().is_empty() {
            let max_prefix = 11_900_usize.saturating_sub(patch.append_summary.len() + 2);
            if summary.len() > max_prefix {
                summary.truncate(summary.floor_char_boundary(max_prefix));
            }
            if !summary.ends_with('\n') {
                summary.push('\n');
            }
            summary.push_str(&patch.append_summary);
            if summary.len() > 11_950 {
                summary.truncate(summary.floor_char_boundary(11_950));
            }
        }
        let files_joined = files.join(", ");
        tx.execute("UPDATE notes SET summary=?1, files=?2 WHERE id=?3", params![summary, files_joined, id])?;
        let body = format!("{} {} {}", summary, files_joined, topics.join(" "));
        tx.execute("UPDATE search SET body=?1 WHERE rowid=?2", params![body, id])?;
        let encoded = hybrid::encode_vector(&hybrid::embed(&body));
        tx.execute(
            "INSERT OR REPLACE INTO vectors(note, workspace, dim, vec) VALUES(?1, ?2, ?3, ?4)",
            params![id, patch.workspace, hybrid::VECTOR_DIM as i64, encoded],
        )?;
        insert_links(&tx, &patch.workspace, id, &patch.extra_files, &patch.extra_topics)?;
        if let Some(date) = timestamp.get(..10).filter(|d| valid_date(d)) {
            let rewritten = Note {
                workspace: patch.workspace.clone(),
                session: patch.session.clone(),
                entry: patch.entry.clone(),
                timestamp: timestamp.clone(),
                status: status_from_label(&status_str),
                summary,
                activity,
                files,
                topics,
            };
            write_markdown(&self.root, &rewritten, date, &files_joined, true)?;
        }
        tx.commit()?;
        Ok(true)
    }

    pub(super) fn delete(&mut self, workspace: &str, entry: &str, session: Option<&str>) -> Result<usize> {
        if !valid_workspace(workspace) || !valid_id(entry) || session.is_some_and(|s| !valid_id(s)) {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid memory delete target").into());
        }
        let tx = self.db.transaction()?;
        let matched: Vec<(i64, String, String, String)> = if let Some(session) = session {
            let mut stmt = tx.prepare_cached(
                "SELECT id, session, entry, timestamp FROM notes WHERE workspace=?1 AND entry=?2 AND session=?3",
            )?;
            let rows = stmt.query_map(params![workspace, entry, session], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            out
        } else {
            let mut stmt =
                tx.prepare_cached("SELECT id, session, entry, timestamp FROM notes WHERE workspace=?1 AND entry=?2")?;
            let rows = stmt
                .query_map(params![workspace, entry], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)))?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            out
        };
        if matched.is_empty() {
            return Ok(0);
        }
        for (id, _, _, _) in &matched {
            tx.execute("DELETE FROM search WHERE rowid=?1", params![id])?;
            tx.execute("DELETE FROM vectors WHERE note=?1", params![id])?;
            tx.execute("DELETE FROM links WHERE note=?1", params![id])?;
            tx.execute("DELETE FROM notes WHERE id=?1", params![id])?;
        }
        tx.commit()?;
        for (_, row_session, row_entry, timestamp) in &matched {
            if let Some(date) = timestamp.get(..10) {
                remove_markdown_for_entry(&self.root, workspace, date, row_session, row_entry);
            }
        }
        Ok(matched.len())
    }

    #[cfg(test)]
    pub(super) fn recall(&self, workspace: &str, session: &str, query: &str) -> Result<String> {
        self.recall_with(workspace, session, query, false)
    }

    pub(super) fn recall_with(
        &self,
        workspace: &str,
        session: &str,
        query: &str,
        include_current: bool,
    ) -> Result<String> {
        if !valid_workspace(workspace) || !valid_id(session) {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid memory scope").into());
        }
        let global = global_scope();
        let has_global = workspace != global;

        let latest_for = |scope: &str| -> Result<Option<i64>> {
            if include_current {
                Ok(self
                    .db
                    .prepare_cached("SELECT id FROM notes WHERE workspace=?1 ORDER BY timestamp DESC, id DESC LIMIT 1")?
                    .query_row(params![scope], |row| row.get::<_, i64>(0))
                    .optional()?)
            } else {
                Ok(self
                    .db
                    .prepare_cached(
                        "SELECT id FROM notes WHERE workspace=?1 AND session<>?2 ORDER BY timestamp DESC, id DESC LIMIT 1",
                    )?
                    .query_row(params![scope, session], |row| row.get::<_, i64>(0))
                    .optional()?)
            }
        };
        let latest_workspace = latest_for(workspace)?;
        let latest_global = if has_global { latest_for(&global)? } else { None };

        let match_limit = if include_current { 5 } else { 4 };
        let mut ids: Vec<(i64, String, &'static str)> = Vec::with_capacity(match_limit + 4);

        let keywords = words(query, 10);
        let q_vec = hybrid::embed(query);
        let has_q_vec = q_vec.iter().any(|&v| v != 0.0);

        if !keywords.is_empty() || has_q_vec {
            struct Candidate {
                workspace: String,
                fts_exact_rank: Option<usize>,
                fts_broad_rank: Option<usize>,
                vec_rank: Option<usize>,
                vec_sim: f32,
            }
            let mut candidates: HashMap<i64, Candidate> = HashMap::new();

            // 1. Lexical FTS5 retrieval (exact AND pass + broad OR pass) across workspace + global scope.
            if !keywords.is_empty() {
                let terms: Vec<String> = keywords
                    .iter()
                    .map(|word| if word.len() >= 3 { format!("\"{word}\"*") } else { format!("\"{word}\"") })
                    .collect();
                let scope_expr = if has_global {
                    format!("workspace : (\"{workspace}\" OR \"{global}\")")
                } else {
                    format!("workspace : \"{workspace}\"")
                };
                let mut run_fts = |fts_expr: &str, cap: usize, is_exact: bool| -> Result<()> {
                    let mut search = if include_current {
                        self.db.prepare_cached(
                            "SELECT n.id, n.workspace FROM search JOIN notes n ON n.id=search.rowid
                             WHERE search MATCH ?1 AND (n.workspace=?2 OR n.workspace=?3)
                             ORDER BY bm25(search), n.timestamp DESC LIMIT ?4",
                        )?
                    } else {
                        self.db.prepare_cached(
                            "SELECT n.id, n.workspace FROM search JOIN notes n ON n.id=search.rowid
                             WHERE search MATCH ?1 AND (n.workspace=?2 OR n.workspace=?3) AND n.session<>?4
                             ORDER BY bm25(search), n.timestamp DESC LIMIT ?5",
                        )?
                    };
                    let map_row = |row: &rusqlite::Row<'_>| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?));
                    let rows = if include_current {
                        search.query_map(params![fts_expr, workspace, &global, cap as i64], map_row)?
                    } else {
                        search.query_map(params![fts_expr, workspace, &global, session, cap as i64], map_row)?
                    };
                    for (rank, row) in rows.enumerate() {
                        let (id, ws) = row?;
                        let entry = candidates.entry(id).or_insert_with(|| Candidate {
                            workspace: ws,
                            fts_exact_rank: None,
                            fts_broad_rank: None,
                            vec_rank: None,
                            vec_sim: 0.0,
                        });
                        if is_exact {
                            entry.fts_exact_rank.get_or_insert(rank);
                        } else {
                            entry.fts_broad_rank.get_or_insert(rank);
                        }
                    }
                    Ok(())
                };
                if terms.len() >= 2 {
                    let exact_query = format!("{scope_expr} AND body : ({})", terms.join(" AND "));
                    run_fts(&exact_query, 12, true)?;
                }
                let broad_query = format!("{scope_expr} AND body : ({})", terms.join(" OR "));
                run_fts(&broad_query, 20, false)?;
            }

            // 2. Zero-allocation bounded semantic vector cosine retrieval across workspace + global:
            //    scans ALL curated `note-%` entries plus the newest recent notes per scope, keeping
            //    only the top-K hits in memory without per-row Vec/String allocations.
            if has_q_vec {
                let mut vec_hits: Vec<(i64, bool, f32)> = Vec::with_capacity(MAX_VECTOR_HITS + 1);
                let mut push_hit = |id: i64, is_ws: bool, sim: f32| {
                    if sim < VECTOR_BOOST_FLOOR {
                        return;
                    }
                    if vec_hits.len() == MAX_VECTOR_HITS {
                        let worst = vec_hits[MAX_VECTOR_HITS - 1];
                        if sim < worst.2 || (sim == worst.2 && id <= worst.0) {
                            return;
                        }
                    }
                    let pos = vec_hits
                        .binary_search_by(|item| {
                            item.2.total_cmp(&sim).reverse().then_with(|| item.0.cmp(&id).reverse())
                        })
                        .unwrap_or_else(|idx| idx);
                    if pos < MAX_VECTOR_HITS {
                        vec_hits.insert(pos, (id, is_ws, sim));
                        if vec_hits.len() > MAX_VECTOR_HITS {
                            vec_hits.pop();
                        }
                    }
                };
                if include_current {
                    let mut stmt = self.db.prepare_cached(
                        "SELECT v.note, v.workspace, v.vec
                         FROM vectors v
                         WHERE v.note IN (
                             SELECT id FROM notes WHERE workspace=?1 AND entry LIKE 'note-%'
                             UNION
                             SELECT id FROM (SELECT id FROM notes WHERE workspace=?1 ORDER BY timestamp DESC, id DESC LIMIT ?3)
                             UNION
                             SELECT id FROM notes WHERE workspace=?2 AND entry LIKE 'note-%'
                             UNION
                             SELECT id FROM (SELECT id FROM notes WHERE workspace=?2 ORDER BY timestamp DESC, id DESC LIMIT ?3)
                         )",
                    )?;
                    let mut rows = stmt.query(params![workspace, &global, MAX_RECENT_VECTOR_SCAN])?;
                    while let Some(row) = rows.next()? {
                        let id = row.get::<_, i64>(0)?;
                        let is_ws = row.get_ref(1)?.as_str()? == workspace;
                        let blob = row.get_ref(2)?.as_bytes()?;
                        push_hit(id, is_ws, hybrid::decode_dot(blob, &q_vec));
                    }
                } else {
                    let mut stmt = self.db.prepare_cached(
                        "SELECT v.note, v.workspace, v.vec
                         FROM vectors v
                         JOIN notes n ON n.id=v.note
                         WHERE n.session<>?4 AND v.note IN (
                             SELECT id FROM notes WHERE workspace=?1 AND entry LIKE 'note-%'
                             UNION
                             SELECT id FROM (SELECT id FROM notes WHERE workspace=?1 ORDER BY timestamp DESC, id DESC LIMIT ?3)
                             UNION
                             SELECT id FROM notes WHERE workspace=?2 AND entry LIKE 'note-%'
                             UNION
                             SELECT id FROM (SELECT id FROM notes WHERE workspace=?2 ORDER BY timestamp DESC, id DESC LIMIT ?3)
                         )",
                    )?;
                    let mut rows = stmt.query(params![workspace, &global, MAX_RECENT_VECTOR_SCAN, session])?;
                    while let Some(row) = rows.next()? {
                        let id = row.get::<_, i64>(0)?;
                        let is_ws = row.get_ref(1)?.as_str()? == workspace;
                        let blob = row.get_ref(2)?.as_bytes()?;
                        push_hit(id, is_ws, hybrid::decode_dot(blob, &q_vec));
                    }
                }
                for (rank, (id, is_ws, sim)) in vec_hits.into_iter().enumerate() {
                    let entry = candidates.entry(id).or_insert_with(|| Candidate {
                        workspace: if is_ws { workspace.to_owned() } else { global.clone() },
                        fts_exact_rank: None,
                        fts_broad_rank: None,
                        vec_rank: None,
                        vec_sim: 0.0,
                    });
                    entry.vec_rank = Some(rank);
                    entry.vec_sim = sim;
                }
                // Score any older FTS5 lexical matches by primary key so they still receive semantic boost.
                let mut by_id = self.db.prepare_cached("SELECT vec FROM vectors WHERE note=?1")?;
                for (&id, cand) in candidates.iter_mut() {
                    if cand.vec_rank.is_none()
                        && let Some(sim) = by_id
                            .query_row(params![id], |row| Ok(hybrid::decode_dot(row.get_ref(0)?.as_bytes()?, &q_vec)))
                            .optional()?
                        && sim >= VECTOR_BOOST_FLOOR
                    {
                        cand.vec_sim = sim;
                    }
                }
            }

            // 3. Reciprocal Rank Fusion (RRF) combining lexical FTS5 + semantic cosine vectors.
            let mut scored: Vec<(i64, String, f32, &'static str)> = candidates
                .into_iter()
                .filter_map(|(id, cand)| {
                    let has_fts = cand.fts_exact_rank.is_some() || cand.fts_broad_rank.is_some();
                    if !has_fts && cand.vec_sim < VECTOR_SEMANTIC_FLOOR {
                        return None;
                    }
                    let mut score = 0.0_f32;
                    if let Some(rank) = cand.fts_exact_rank {
                        score += 1.7 / (RRF_K + rank as f32);
                    } else if let Some(rank) = cand.fts_broad_rank {
                        score += 1.0 / (RRF_K + rank as f32);
                    }
                    if let Some(rank) = cand.vec_rank {
                        score += (0.85 + 0.65 * cand.vec_sim) / (RRF_K + rank as f32);
                    }
                    if cand.workspace == workspace {
                        score *= 1.12;
                    }
                    let reason = if has_fts { "search match" } else { "semantic match" };
                    Some((id, cand.workspace, score, reason))
                })
                .collect();
            scored.sort_by(|a, b| b.2.total_cmp(&a.2).then_with(|| b.0.cmp(&a.0)));
            for (id, ws, _, reason) in scored.into_iter().take(match_limit) {
                ids.push((id, ws, reason));
            }

            // 4. Graph neighbor expansion scoped strictly within each matched note's own workspace/global scope.
            let matches = ids.len();
            let mut neighbors = if include_current {
                self.db.prepare_cached(
                    "SELECT DISTINCT n.id FROM links parent JOIN links related
                     ON related.workspace=parent.workspace AND related.label=parent.label
                     JOIN notes n ON n.id=related.note
                     WHERE parent.note=?1 AND parent.workspace=?2 AND related.note<>?1
                     ORDER BY n.timestamp DESC LIMIT 8",
                )?
            } else {
                self.db.prepare_cached(
                    "SELECT DISTINCT n.id FROM links parent JOIN links related
                     ON related.workspace=parent.workspace AND related.label=parent.label
                     JOIN notes n ON n.id=related.note
                     WHERE parent.note=?1 AND parent.workspace=?2 AND related.note<>?1 AND n.session<>?3
                     ORDER BY n.timestamp DESC LIMIT 8",
                )?
            };
            for pos in 0..matches {
                if ids.len() >= matches + 2 {
                    break;
                }
                let parent_id = ids[pos].0;
                let parent_ws = ids[pos].1.clone();
                let row_id = |row: &rusqlite::Row<'_>| row.get::<_, i64>(0);
                let rows = if include_current {
                    neighbors.query_map(params![parent_id, &parent_ws], row_id)?
                } else {
                    neighbors.query_map(params![parent_id, &parent_ws, session], row_id)?
                };
                for id in rows {
                    let id = id?;
                    if !ids.iter().any(|(known, _, _)| *known == id) {
                        ids.push((id, parent_ws.clone(), "linked note"));
                        if ids.len() >= matches + 2 {
                            break;
                        }
                    }
                }
            }
        }

        if let Some(id) = latest_workspace.filter(|id| !ids.iter().any(|(known, _, _)| known == id)) {
            let at = ids.iter().position(|(_, _, reason)| *reason == "linked note").unwrap_or(ids.len());
            ids.insert(at, (id, workspace.to_owned(), "recent activity"));
        }
        if has_global
            && !ids.iter().any(|(_, ws, _)| ws == &global)
            && let Some(gid) = latest_global
        {
            let at = ids.iter().position(|(_, _, reason)| *reason == "linked note").unwrap_or(ids.len());
            ids.insert(at, (gid, global.clone(), "recent activity"));
        }

        let mut lookup = self.db.prepare_cached(
            "SELECT workspace, timestamp, session, entry, status, summary, activity, files FROM notes WHERE id=?1",
        )?;
        let mut output = String::new();
        let max_output = if include_current { 12_000 } else { 6_500 };
        for (id, _, reason) in ids {
            let note = lookup.query_row([id], |row| {
                let note_ws: String = row.get(0)?;
                let date: String = row.get(1)?;
                let session: String = row.get(2)?;
                let entry: String = row.get(3)?;
                let status: String = row.get(4)?;
                let summary: String = row.get(5)?;
                let activity: String = row.get(6)?;
                let files: String = row.get(7)?;
                let scope_tag = if note_ws == global { "global, " } else { "" };
                let mut block =
                    format!("- {date} [{scope_tag}{reason}, {status}] (session {session}, entry {entry})\n");
                for line in render_summary(&summary).lines() {
                    if !line.trim().is_empty() {
                        block.push_str("  ");
                        block.push_str(line.trim_start());
                        block.push('\n');
                    }
                }
                if !files.trim().is_empty() {
                    block.push_str("  Files: ");
                    block.push_str(truncate(&files, 700));
                    block.push('\n');
                }
                if !activity.trim().is_empty() {
                    block.push_str("  Activity: ");
                    block.push_str(truncate(&activity, 500));
                    block.push('\n');
                }
                Ok(block)
            })?;
            if !output.is_empty() && output.len() + note.len() > max_output {
                break;
            }
            output.push_str(&note);
        }
        Ok(output)
    }
}
