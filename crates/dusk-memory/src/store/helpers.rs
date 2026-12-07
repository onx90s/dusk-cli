use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use rusqlite::{Transaction, params};

use crate::{Note, Status, hash, hybrid};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[allow(clippy::too_many_arguments)]
pub(super) fn validate_note_fields<'a>(
    workspace: &str,
    session: &str,
    entry: &str,
    timestamp: &'a str,
    summary: &str,
    activity: &str,
    files: &[String],
    topics: &[String],
) -> Result<&'a str> {
    let date = timestamp.get(..10).filter(|date| valid_date(date));
    if !valid_workspace(workspace)
        || !valid_id(session)
        || !valid_id(entry)
        || date.is_none()
        || timestamp.len() > 40
        || !timestamp.bytes().all(|byte| byte.is_ascii_digit() || b"-T:.+Z".contains(&byte))
        || summary.len() > 12_000
        || activity.len() > 1600
        || files.len() > 48
        || topics.len() > 32
        || files.iter().chain(topics).any(|value| value.len() > 240 || value.chars().any(char::is_control))
    {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid memory note").into());
    }
    Ok(date.expect("validated date"))
}

pub(super) fn status_from_label(label: &str) -> Status {
    match label {
        "stopped" => Status::Stopped,
        "failed" => Status::Failed,
        _ => Status::Finished,
    }
}

pub(super) fn index(tx: &Transaction<'_>, note: &Note, files: &str) -> Result<bool> {
    if tx.execute(
        "INSERT INTO notes(workspace,session,entry,timestamp,status,summary,activity,files)
         VALUES(?1,?2,?3,?4,?5,?6,?7,?8) ON CONFLICT(workspace,session,entry) DO NOTHING",
        params![
            note.workspace,
            note.session,
            note.entry,
            note.timestamp,
            note.status.label(),
            note.summary,
            note.activity,
            files
        ],
    )? == 0
    {
        return Ok(false);
    }
    let id = tx.last_insert_rowid();
    let body = format!("{} {} {}", note.summary, files, note.topics.join(" "));
    tx.execute("INSERT INTO search(rowid,workspace,body) VALUES(?1,?2,?3)", params![id, note.workspace, body])?;
    let encoded = hybrid::encode_vector(&hybrid::embed(&body));
    tx.execute(
        "INSERT OR REPLACE INTO vectors(note, workspace, dim, vec) VALUES(?1, ?2, ?3, ?4)",
        params![id, note.workspace, hybrid::VECTOR_DIM as i64, encoded],
    )?;
    insert_links(tx, &note.workspace, id, &note.files, &note.topics)?;
    Ok(true)
}

pub(super) fn insert_links(
    tx: &Transaction<'_>,
    workspace: &str,
    id: i64,
    files: &[String],
    topics: &[String],
) -> Result<()> {
    let mut insert = tx.prepare_cached("INSERT OR IGNORE INTO links(workspace,label,note) VALUES(?1,?2,?3)")?;
    for (kind, labels) in [("file", files), ("topic", topics)] {
        for label in labels {
            let label = format!("{kind}:{}", label.to_lowercase());
            insert.execute(params![workspace, label, id])?;
        }
    }
    Ok(())
}

pub(super) fn remove_markdown_for_entry(root: &Path, workspace: &str, date: &str, session: &str, entry: &str) {
    if date.len() < 10 || !valid_date(date) {
        return;
    }
    let dir = root.join("notes").join(workspace).join(&date[..4]).join(&date[5..7]).join(&date[8..]);
    let suffix = format!("{}.md", hash(format!("{session}:{entry}").as_bytes()));
    let Ok(entries) = fs::read_dir(&dir) else {
        return;
    };
    for item in entries.flatten() {
        let path = item.path();
        if path.file_name().and_then(|n| n.to_str()).is_some_and(|name| name.ends_with(&suffix)) {
            let _ = fs::remove_file(path);
        }
    }
}

pub(super) fn write_markdown(root: &Path, note: &Note, date: &str, files: &str, overwrite: bool) -> io::Result<()> {
    let dir = root.join("notes").join(&note.workspace).join(&date[..4]).join(&date[5..7]).join(&date[8..]);
    fs::create_dir_all(&dir)?;
    let name = hash(format!("{}:{}", note.session, note.entry).as_bytes());
    let title = note.summary.lines().next().and_then(|line| line.strip_prefix("Title: ")).unwrap_or("Dusk work");
    let slug = title
        .chars()
        .filter_map(|ch| match ch {
            'a'..='z' | '0'..='9' => Some(ch),
            'A'..='Z' => Some(ch.to_ascii_lowercase()),
            ' ' | '-' | '_' => Some('-'),
            _ => None,
        })
        .take(42)
        .collect::<String>();
    let destination = if slug.is_empty() {
        dir.join(format!("{name}.md"))
    } else {
        dir.join(format!("{}-{name}.md", slug.trim_matches('-')))
    };
    if overwrite {
        remove_markdown_for_entry(root, &note.workspace, date, &note.session, &note.entry);
    } else if destination.exists() {
        return Ok(());
    }
    let mut file = tempfile::NamedTempFile::new_in(&dir)?;
    let body = note
        .summary
        .strip_prefix(&format!("Title: {title}\n"))
        .or_else(|| note.summary.strip_prefix(&format!("Title: {title}")))
        .unwrap_or(&note.summary)
        .trim();
    let files_display = if files.is_empty() { "none" } else { files };
    let topics_display = if note.topics.is_empty() { "none".to_string() } else { note.topics.join(", ") };
    let activity_display = if note.activity.trim().is_empty() { "none" } else { note.activity.trim() };
    writeln!(
        file,
        "# {}\n\n- Date: {}\n- Status: {}\n- Session: {}\n- Entry: {}\n- Files: {}\n- Topics: {}\n\n## Details\n\n{}\n\n## Observed activity\n\n{}",
        title,
        note.timestamp,
        note.status.label(),
        note.session,
        note.entry,
        files_display,
        topics_display,
        if body.is_empty() { &note.summary } else { body },
        activity_display
    )?;
    file.flush()?;
    file.persist(destination).map_err(|error| error.error)?;
    Ok(())
}

pub(crate) fn valid_workspace(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

pub(super) fn valid_id(value: &str) -> bool {
    (1..=255).contains(&value.len())
        && value.starts_with(|ch: char| ch.is_ascii_alphanumeric())
        && value.ends_with(|ch: char| ch.is_ascii_alphanumeric())
        && value.bytes().all(|byte| byte.is_ascii_alphanumeric() || b".-_".contains(&byte))
}

pub(super) fn valid_date(value: &str) -> bool {
    value
        .bytes()
        .enumerate()
        .all(|(index, byte)| if matches!(index, 4 | 7) { byte == b'-' } else { byte.is_ascii_digit() })
}

pub(super) fn words(query: &str, limit: usize) -> Vec<String> {
    let mut terms = Vec::new();
    for word in truncate(query, 2048).split(|ch: char| !ch.is_alphanumeric()) {
        if word.len() > 64
            || (word.len() < 3
                && !(word.len() == 2
                    && word.bytes().any(|ch| ch.is_ascii_digit())
                    && word.bytes().any(|ch| ch.is_ascii_alphabetic())))
        {
            continue;
        }
        let word = word.to_lowercase();
        if ![
            "que",
            "como",
            "qual",
            "quais",
            "sobre",
            "para",
            "with",
            "what",
            "this",
            "the",
            "uma",
            "isso",
            "isto",
            "aquilo",
            "let",
            "lets",
            "vamos",
            "please",
            "make",
            "create",
            "criar",
            "crie",
            "about",
            "could",
            "would",
            "you",
            "tudo",
            "faca",
            "faça",
            "faz",
            "fazer",
            "cade",
            "cadê",
            "agora",
            "aqui",
            "muito",
            "mais",
            "menos",
            "tambem",
            "também",
            "ainda",
            "depois",
            "antes",
            "sempre",
            "nunca",
            "quero",
            "preciso",
            "pode",
            "poderia",
            "tipo",
            "assim",
            "entao",
            "então",
            "onde",
            "porque",
            "quando",
            "quem",
            "todos",
            "todas",
            "outro",
            "outra",
            "outros",
            "outras",
            "novo",
            "nova",
            "velho",
            "velha",
            "bom",
            "boa",
            "melhor",
            "pior",
            "certo",
            "certa",
            "favor",
            "obrigado",
            "valeu",
            "beleza",
            "pronto",
            "continua",
            "continuar",
            "coisa",
            "coisas",
            "just",
            "also",
            "very",
            "much",
            "more",
            "some",
            "things",
            "something",
            "everything",
            "thanks",
            "sure",
            "okay",
            "done",
            "next",
            "continue",
            "want",
            "need",
        ]
        .contains(&word.as_str())
            && !terms.contains(&word)
        {
            terms.push(word);
            if terms.len() == limit {
                break;
            }
        }
    }
    terms
}

pub(super) fn render_summary(summary: &str) -> String {
    let Some((description, sources)) = summary.split_once("\nArchived source (path and ID):\n") else {
        return truncate(summary, 3000).into();
    };
    format!(
        "{}\nArchived source (path and ID):\n{}",
        truncate(description, 2500),
        sources.lines().take(12).collect::<Vec<_>>().join("\n")
    )
}

pub(super) fn truncate(value: &str, max: usize) -> &str {
    &value[..value.floor_char_boundary(max)]
}

pub(super) fn db_disk_bytes(root: &Path) -> u64 {
    ["index.sqlite", "index.sqlite-wal", "index.sqlite-shm"]
        .iter()
        .filter_map(|name| fs::metadata(root.join(name)).ok().map(|meta| meta.len()))
        .sum()
}

pub(super) fn dir_usage(dir: &Path) -> (u64, u64) {
    let Ok(entries) = fs::read_dir(dir) else {
        return (0, 0);
    };
    let mut bytes = 0u64;
    let mut files = 0u64;
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if meta.is_dir() {
            let (sub_bytes, sub_files) = dir_usage(&path);
            bytes += sub_bytes;
            files += sub_files;
        } else if meta.is_file() {
            bytes += meta.len();
            files += 1;
        }
    }
    (bytes, files)
}

pub(super) fn collect_markdown_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if meta.is_dir() {
            collect_markdown_files(&path, out);
        } else if meta.is_file() && path.extension().and_then(|ext| ext.to_str()) == Some("md") {
            out.push(path);
        }
    }
}

pub(super) fn prune_empty_dirs(root: &Path) -> u64 {
    let Ok(entries) = fs::read_dir(root) else {
        return 0;
    };
    let mut removed = 0u64;
    for entry in entries.flatten() {
        let path = entry.path();
        if entry.metadata().is_ok_and(|meta| meta.is_dir()) {
            removed += prune_empty_dirs(&path);
            if fs::read_dir(&path).is_ok_and(|mut iter| iter.next().is_none()) && fs::remove_dir(&path).is_ok() {
                removed += 1;
            }
        }
    }
    removed
}

pub(crate) fn clear_dir_tree(dir: &Path) -> u64 {
    let Ok(meta) = fs::symlink_metadata(dir) else {
        return 0;
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return 0;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    let mut removed_files = 0u64;
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(entry_meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if entry_meta.file_type().is_symlink() {
            continue;
        }
        if entry_meta.is_dir() {
            removed_files += clear_dir_tree(&path);
            let _ = fs::remove_dir(&path);
        } else if entry_meta.is_file() && fs::remove_file(&path).is_ok() {
            removed_files += 1;
        }
    }
    let _ = fs::remove_dir(dir);
    removed_files
}

fn parse_csv_field(value: &str, max_items: usize) -> Vec<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("none") {
        return Vec::new();
    }
    trimmed
        .split(',')
        .map(str::trim)
        .filter(|item| !item.is_empty() && item.len() <= 240 && !item.chars().any(char::is_control))
        .take(max_items)
        .map(String::from)
        .collect()
}

pub(super) fn parse_markdown_note(workspace: &str, content: &str) -> Option<Note> {
    let normalized = content.replace("\r\n", "\n");
    let (header, rest) = normalized.split_once("\n## Details\n")?;
    let (details_raw, activity_raw) = match rest.split_once("\n## Observed activity\n") {
        Some((details, activity)) => (details.trim(), activity.trim()),
        None => (rest.trim(), ""),
    };

    let mut lines = header.lines();
    let title = lines.next()?.strip_prefix("# ")?.trim();
    let mut timestamp = None;
    let mut status = Status::Finished;
    let mut session = None;
    let mut entry = None;
    let mut files = Vec::new();
    let mut topics = Vec::new();

    for line in lines {
        if let Some(value) = line.strip_prefix("- Date: ") {
            timestamp = Some(value.trim().to_string());
        } else if let Some(value) = line.strip_prefix("- Status: ") {
            status = status_from_label(value.trim());
        } else if let Some(value) = line.strip_prefix("- Session: ") {
            session = Some(value.trim().to_string());
        } else if let Some(value) = line.strip_prefix("- Entry: ") {
            entry = Some(value.trim().to_string());
        } else if let Some(value) = line.strip_prefix("- Files: ") {
            files = parse_csv_field(value, 48);
        } else if let Some(value) = line.strip_prefix("- Topics: ") {
            topics = parse_csv_field(value, 32);
        }
    }

    let summary = if title.is_empty() || title == "Dusk work" || details_raw.starts_with("Title: ") {
        details_raw.to_string()
    } else if details_raw.is_empty() {
        format!("Title: {title}")
    } else if details_raw == title {
        title.to_string()
    } else {
        format!("Title: {title}\n{details_raw}")
    };
    let summary = truncate(&summary, 12_000).to_string();
    let activity = if activity_raw.eq_ignore_ascii_case("none") {
        String::new()
    } else {
        truncate(activity_raw, 1600).to_string()
    };

    Some(Note {
        workspace: workspace.to_string(),
        session: session?,
        entry: entry?,
        timestamp: timestamp?,
        status,
        summary,
        activity,
        files,
        topics,
    })
}
