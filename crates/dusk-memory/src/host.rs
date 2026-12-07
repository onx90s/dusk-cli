use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use ring::{
    hmac,
    rand::{SecureRandom, SystemRandom},
};
use serde::{Serialize, de::DeserializeOwned};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tokio::time::{sleep, timeout};

use crate::{
    MAX_FRAME, MemoryStats, Note, NoteEnrich, NoteUpdate, PruneStats, RebuildStats, Request, ResetStats, Response,
    SECRET_LEN, VERSION,
    store::{Store, clear_dir_tree},
};

const HOST_ARG: &str = "--dusk-memory-host";
const EXCHANGE: Duration = Duration::from_secs(8);
const HOST_IO: Duration = Duration::from_secs(5);
const HOST_ACK: Duration = Duration::from_millis(100);
const MAX_CONNECTIONS: usize = 32;
const MAX_HOST_SPAWNS: usize = 4;
const IDLE: Duration = Duration::from_secs(5 * 60);
type ClientCache = HashMap<PathBuf, (PathBuf, [u8; SECRET_LEN])>;
static EXECUTABLE: OnceLock<PathBuf> = OnceLock::new();
static CLIENT_CACHE: OnceLock<Mutex<ClientCache>> = OnceLock::new();

/// Enable background memory for a binary that handles the internal host argument.
pub fn enable_cli(executable: PathBuf) {
    let _ = EXECUTABLE.set(executable);
}

/// Embedded and in-process test sessions do not start a background executable by default.
pub fn cli_enabled() -> bool {
    EXECUTABLE.get().is_some()
}

/// Run the internal background process before starting the CLI or its multithreaded runtime.
pub fn run_host() -> Option<io::Result<()>> {
    let mut args = std::env::args_os().skip(1);
    if args.next().as_deref()? != HOST_ARG {
        return None;
    }
    Some((|| {
        let root = args.next().filter(|_| args.next().is_none()).ok_or_else(|| invalid("missing memory directory"))?;
        let root = PathBuf::from(root);
        if !root.is_absolute() || root.file_name().is_none_or(|part| part != "memory") {
            return Err(invalid("invalid memory directory"));
        }
        let root = private_directory(&root)?;
        let lock =
            OpenOptions::new().create(true).truncate(false).read(true).write(true).open(root.join("host.lock"))?;
        if !acquire_host_lock(&lock, &root)? {
            return Ok(());
        }
        let secret = load_or_create_secret(&root)?;
        let runtime = tokio::runtime::Builder::new_current_thread().enable_io().enable_time().build()?;
        runtime.block_on(serve(&root, &secret, IDLE))
    })())
}

/// Look up recent and related notes from prior sessions. An empty store does not launch a process.
pub async fn recall(agent_dir: &Path, workspace: String, session: String, query: &str) -> io::Result<String> {
    recall_inner(agent_dir, workspace, session, query, false).await
}

/// Explicitly search workspace memory, including detailed notes saved earlier in the current session.
pub async fn search(agent_dir: &Path, workspace: String, session: String, query: &str) -> io::Result<String> {
    recall_inner(agent_dir, workspace, session, query, true).await
}

async fn recall_inner(
    agent_dir: &Path,
    workspace: String,
    session: String,
    query: &str,
    include_current: bool,
) -> io::Result<String> {
    let root = agent_dir.join("memory");
    if !tokio::fs::try_exists(root.join("index.sqlite")).await? {
        return Ok(String::new());
    }
    let query = query[..query.floor_char_boundary(2048)].to_owned();
    if !cli_enabled() {
        let store = Store::open(&root).map_err(|error| io::Error::other(error.to_string()))?;
        return store
            .recall_with(&workspace, &session, &query, include_current)
            .map_err(|error| io::Error::other(error.to_string()));
    }
    match exchange(&root, Request::Recall { workspace, session, query, include_current }).await? {
        Response::Recall(text) => Ok(text),
        _ => Err(io::Error::other("memory lookup failed")),
    }
}

/// Persist a checkpoint and wait for acknowledgment so one-shot CLI exits do not lose it.
pub async fn record(agent_dir: &Path, note: Note) -> io::Result<()> {
    match exchange(&agent_dir.join("memory"), Request::Record(note)).await? {
        Response::Recorded => Ok(()),
        _ => Err(io::Error::other("memory record failed")),
    }
}

/// Update an existing note matched by `(workspace, entry)` (and optional `session`).
pub async fn update(agent_dir: &Path, note: NoteUpdate) -> io::Result<bool> {
    let root = agent_dir.join("memory");
    if !tokio::fs::try_exists(root.join("index.sqlite")).await? {
        return Ok(false);
    }
    match exchange(&root, Request::Update(note)).await? {
        Response::Updated(changed) => Ok(changed),
        _ => Err(io::Error::other("memory update failed")),
    }
}

/// Append archived source IDs, code symbols, files, and topics to an explicitly saved note.
pub async fn enrich(agent_dir: &Path, patch: NoteEnrich) -> io::Result<bool> {
    let root = agent_dir.join("memory");
    if !tokio::fs::try_exists(root.join("index.sqlite")).await? {
        return Ok(false);
    }
    match exchange(&root, Request::Enrich(patch)).await? {
        Response::Updated(changed) => Ok(changed),
        _ => Err(io::Error::other("memory enrich failed")),
    }
}

/// Delete existing note(s) matched by `(workspace, entry)` (and optional `session`).
pub async fn delete(agent_dir: &Path, workspace: String, entry: String, session: Option<String>) -> io::Result<usize> {
    let root = agent_dir.join("memory");
    if !tokio::fs::try_exists(root.join("index.sqlite")).await? {
        return Ok(0);
    }
    match exchange(&root, Request::Delete { workspace, entry, session }).await? {
        Response::Deleted(count) => Ok(count),
        _ => Err(io::Error::other("memory delete failed")),
    }
}

/// Return statistics for the local memory store without creating a new database when empty.
pub async fn stats(agent_dir: &Path, workspace: String) -> io::Result<MemoryStats> {
    let root = agent_dir.join("memory");
    if !tokio::fs::try_exists(root.join("index.sqlite")).await? {
        return Ok(MemoryStats::default());
    }
    if cli_enabled() {
        return match exchange(&root, Request::Stats { workspace }).await? {
            Response::Stats(report) => Ok(report),
            _ => Err(io::Error::other("memory stats failed")),
        };
    }
    let store = Store::open(&root).map_err(|error| io::Error::other(error.to_string()))?;
    store.stats(&workspace).map_err(|error| io::Error::other(error.to_string()))
}

/// Rebuild `index.sqlite` (notes, FTS5, links, and vectors) from Markdown mirrors under `notes/`.
pub async fn rebuild(agent_dir: &Path) -> io::Result<RebuildStats> {
    let root = agent_dir.join("memory");
    if cli_enabled() {
        return match exchange(&root, Request::Rebuild).await? {
            Response::Rebuilt(report) => Ok(report),
            _ => Err(io::Error::other("memory rebuild failed")),
        };
    }
    let root = private_directory(&root)?;
    let mut store = Store::open(&root).map_err(|error| io::Error::other(error.to_string()))?;
    store.rebuild_from_markdown().map_err(|error| io::Error::other(error.to_string()))
}

/// Compact the SQLite database (WAL truncate + VACUUM + optimize) and remove empty directories.
pub async fn prune(agent_dir: &Path) -> io::Result<PruneStats> {
    let root = agent_dir.join("memory");
    if !tokio::fs::try_exists(root.join("index.sqlite")).await? {
        return Ok(PruneStats::default());
    }
    if cli_enabled() {
        return match exchange(&root, Request::Prune).await? {
            Response::Pruned(report) => Ok(report),
            _ => Err(io::Error::other("memory prune failed")),
        };
    }
    let mut store = Store::open(&root).map_err(|error| io::Error::other(error.to_string()))?;
    store.prune().map_err(|error| io::Error::other(error.to_string()))
}

/// Remove all stored memory (all workspaces and global notes, vectors, links, Markdown mirrors, and sources).
pub async fn reset(agent_dir: &Path) -> io::Result<ResetStats> {
    let root = agent_dir.join("memory");
    if !tokio::fs::try_exists(root.join("index.sqlite")).await? {
        let root_clone = root.clone();
        return tokio::task::spawn_blocking(move || {
            let deleted_markdown_files = clear_dir_tree(&root_clone.join("notes"));
            let deleted_sources = clear_dir_tree(&root_clone.join("source"));
            Ok(ResetStats { deleted_notes: 0, deleted_markdown_files, deleted_sources })
        })
        .await
        .map_err(io::Error::other)?;
    }
    if cli_enabled()
        && let Ok(Response::Reset(report)) = exchange(&root, Request::Reset).await
    {
        return Ok(report);
    }
    let root_clone = root.clone();
    tokio::task::spawn_blocking(move || {
        let mut store = Store::open(&root_clone).map_err(|error| io::Error::other(error.to_string()))?;
        store.reset().map_err(|error| io::Error::other(error.to_string()))
    })
    .await
    .map_err(io::Error::other)?
}

fn cached_client(root: &Path) -> Option<(PathBuf, [u8; SECRET_LEN])> {
    CLIENT_CACHE.get_or_init(|| Mutex::new(HashMap::new())).lock().ok()?.get(root).cloned()
}

fn store_cached_client(key: PathBuf, canonical: PathBuf, secret: [u8; SECRET_LEN]) {
    if let Ok(mut map) = CLIENT_CACHE.get_or_init(|| Mutex::new(HashMap::new())).lock() {
        if map.len() >= 16 {
            map.clear();
        }
        map.insert(key, (canonical, secret));
    }
}

fn invalidate_cached_client(root: &Path) {
    if let Ok(mut map) = CLIENT_CACHE.get_or_init(|| Mutex::new(HashMap::new())).lock() {
        map.remove(root);
    }
}

fn acquire_host_lock(lock: &fs::File, root: &Path) -> io::Result<bool> {
    // If a previous host just removed `host.sock` and is finishing `store.optimize()`,
    // retry briefly so a newly spawned host takes over instead of exiting early.
    for attempt in 0..10 {
        match lock.try_lock() {
            Ok(()) => return Ok(true),
            Err(fs::TryLockError::WouldBlock) => {
                if transport::endpoint_present(root) || attempt == 9 {
                    return Ok(false);
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(fs::TryLockError::Error(error)) => return Err(error),
        }
    }
    Ok(false)
}

fn is_transient_disconnect(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::UnexpectedEof
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::BrokenPipe
            | io::ErrorKind::ConnectionAborted
    )
}

fn request_is_idempotent(request: &Request) -> bool {
    !matches!(request, Request::Enrich(_))
}

fn reap_in_background(mut child: std::process::Child) {
    if child.try_wait().ok().flatten().is_some() {
        return;
    }
    // Reap a background host process without keeping a Tokio blocking worker alive.
    let reaper = std::thread::Builder::new().stack_size(64 * 1024).spawn(move || {
        let _ = child.wait();
    });
    drop(reaper);
}

async fn connect_or_start(canonical: &Path) -> io::Result<transport::Stream> {
    match transport::connect(canonical).await {
        Ok(stream) => return Ok(stream),
        Err(error) if transport::unavailable(&error) => {}
        Err(error) => return Err(error),
    }

    let mut child: Option<std::process::Child> = None;
    let mut spawns = 0usize;
    loop {
        let exited = child.as_mut().is_some_and(|proc| proc.try_wait().ok().flatten().is_some());
        if child.is_none() || exited {
            if spawns >= MAX_HOST_SPAWNS {
                return Err(io::Error::new(io::ErrorKind::ConnectionRefused, "local memory host failed to start"));
            }
            if spawns > 0 {
                sleep(Duration::from_millis(25)).await;
            }
            child = Some(start_host(canonical)?);
            spawns += 1;
        }
        sleep(Duration::from_millis(12)).await;
        match transport::connect(canonical).await {
            Ok(stream) => {
                if let Some(proc) = child {
                    reap_in_background(proc);
                }
                return Ok(stream);
            }
            Err(error) if transport::unavailable(&error) => {}
            Err(error) => {
                if let Some(proc) = child {
                    reap_in_background(proc);
                }
                return Err(error);
            }
        }
    }
}

async fn exchange(root: &Path, request: Request) -> io::Result<Response> {
    timeout(EXCHANGE, async {
        let cached = cached_client(root);
        let (canonical, mut secret, mut used_cache) = match cached {
            Some((canonical, secret)) => (canonical, Some(secret), true),
            None => {
                let raw = root.to_owned();
                let canonical =
                    tokio::task::spawn_blocking(move || private_directory(&raw)).await.map_err(io::Error::other)??;
                (canonical, None, false)
            }
        };

        for attempt in 0..2 {
            let mut stream = connect_or_start(&canonical).await?;
            if secret.is_none() {
                let root_for_key = canonical.clone();
                let loaded = tokio::task::spawn_blocking(move || read_secret(&root_for_key))
                    .await
                    .map_err(io::Error::other)??;
                store_cached_client(root.to_owned(), canonical.clone(), loaded);
                secret = Some(loaded);
            }
            let key = secret.expect("secret loaded");
            if let Err(error) = authenticate_client(&mut stream, &key).await {
                if used_cache && error.kind() == io::ErrorKind::InvalidData {
                    invalidate_cached_client(root);
                    let root_for_key = canonical.clone();
                    let reloaded = tokio::task::spawn_blocking(move || read_secret(&root_for_key))
                        .await
                        .map_err(io::Error::other)??;
                    store_cached_client(root.to_owned(), canonical.clone(), reloaded);
                    secret = Some(reloaded);
                    used_cache = false;
                    stream = connect_or_start(&canonical).await?;
                    authenticate_client(&mut stream, &reloaded).await?;
                } else if attempt == 0 && is_transient_disconnect(&error) {
                    sleep(Duration::from_millis(20)).await;
                    continue;
                } else {
                    return Err(error);
                }
            }
            if let Err(error) = write_frame(&mut stream, &request).await {
                if attempt == 0 && is_transient_disconnect(&error) {
                    sleep(Duration::from_millis(20)).await;
                    continue;
                }
                return Err(error);
            }
            match read_frame(&mut stream).await {
                Ok(response) => {
                    // A Windows server closing the pipe could discard bytes the client has not yet read.
                    let _ = stream.write_u8(VERSION).await;
                    return Ok(response);
                }
                Err(error) if attempt == 0 && is_transient_disconnect(&error) && request_is_idempotent(&request) => {
                    sleep(Duration::from_millis(20)).await;
                    continue;
                }
                Err(error) => return Err(error),
            }
        }
        Err(io::Error::new(io::ErrorKind::ConnectionReset, "local memory host disconnected"))
    })
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "local memory host timed out"))?
}

fn start_host(root: &Path) -> io::Result<std::process::Child> {
    let executable = EXECUTABLE.get().ok_or_else(|| io::Error::other("memory host is not configured"))?;
    let mut command = Command::new(executable);
    command.arg(HOST_ARG).arg(root).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command.spawn()
}

fn handle_request(store: &Mutex<Store>, request: Request) -> Response {
    let Ok(mut store) = store.lock() else {
        return Response::Error;
    };
    match request {
        Request::Recall { workspace, session, query, include_current } => {
            match store.recall_with(&workspace, &session, &query, include_current) {
                Ok(text) => Response::Recall(text),
                Err(_) => Response::Error,
            }
        }
        Request::Record(note) => match store.record(&note) {
            Ok(()) => Response::Recorded,
            Err(_) => Response::Error,
        },
        Request::Update(note) => match store.update(&note) {
            Ok(changed) => Response::Updated(changed),
            Err(_) => Response::Error,
        },
        Request::Enrich(patch) => match store.enrich(&patch) {
            Ok(changed) => Response::Updated(changed),
            Err(_) => Response::Error,
        },
        Request::Delete { workspace, entry, session } => match store.delete(&workspace, &entry, session.as_deref()) {
            Ok(count) => Response::Deleted(count),
            Err(_) => Response::Error,
        },
        Request::Stats { workspace } => match store.stats(&workspace) {
            Ok(report) => Response::Stats(report),
            Err(_) => Response::Error,
        },
        Request::Rebuild => match store.rebuild_from_markdown() {
            Ok(report) => Response::Rebuilt(report),
            Err(_) => Response::Error,
        },
        Request::Prune => match store.prune() {
            Ok(report) => Response::Pruned(report),
            Err(_) => Response::Error,
        },
        Request::Reset => match store.reset() {
            Ok(report) => Response::Reset(report),
            Err(_) => Response::Error,
        },
    }
}

async fn serve(root: &Path, secret: &[u8; SECRET_LEN], idle: Duration) -> io::Result<()> {
    // Open the store (including any vector backfill) before binding the socket so connecting
    // clients never sit in the kernel listen queue waiting on startup initialization.
    let store = Arc::new(Mutex::new(Store::open(root).map_err(|error| io::Error::other(error.to_string()))?));
    let mut listener = transport::Listener::bind(root)?;
    let semaphore = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    let mut tasks = JoinSet::new();
    let secret = *secret;

    while let Ok(accepted) = timeout(idle, listener.accept()).await {
        let mut stream = accepted?;
        while tasks.try_join_next().is_some() {}
        let Ok(permit) = semaphore.clone().acquire_owned().await else {
            break;
        };
        let store = Arc::clone(&store);
        tasks.spawn(async move {
            let _permit = permit;
            // Handle socket I/O concurrently so a slow or dropped client cannot stall other sessions.
            let _ = timeout(HOST_IO, async {
                authenticate_host(&mut stream, &secret).await?;
                let request = read_frame(&mut stream).await?;
                let response = handle_request(&store, request);
                write_frame(&mut stream, &response).await?;
                let _ = stream.flush().await;
                Ok::<(), io::Error>(())
            })
            .await;
            let _ = timeout(HOST_ACK, stream.read_u8()).await;
        });
    }

    // Remove the socket and stop listening before draining and optimizing so new clients
    // immediately spawn a fresh host instead of queuing on a shutting-down listener.
    listener.close(root);
    let _ = timeout(Duration::from_secs(2), async { while tasks.join_next().await.is_some() {} }).await;
    if let Ok(store) = store.lock() {
        store.optimize();
    }
    Ok(())
}

pub(super) fn private_directory(root: &Path) -> io::Result<PathBuf> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(root)?;
    let info = fs::symlink_metadata(root)?;
    if !info.is_dir() {
        return Err(invalid("memory directory must not be a symbolic link"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if info.permissions().mode() & 0o077 != 0 {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "memory directory is not private"));
        }
    }
    root.canonicalize()
}

fn load_or_create_secret(root: &Path) -> io::Result<[u8; SECRET_LEN]> {
    match read_secret(root) {
        Ok(bytes) => Ok(bytes),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let secret = nonce()?;
            let mut file = tempfile::NamedTempFile::new_in(root)?;
            file.write_all(&secret)?;
            file.persist(root.join("host.key")).map_err(|error| error.error)?;
            Ok(secret)
        }
        Err(error) => Err(error),
    }
}

fn read_secret(root: &Path) -> io::Result<[u8; SECRET_LEN]> {
    let mut file = fs::File::open(root.join("host.key"))?;
    let mut bytes = [0; SECRET_LEN];
    file.read_exact(&mut bytes)?;
    Ok(bytes)
}

fn nonce() -> io::Result<[u8; SECRET_LEN]> {
    let mut bytes = [0; SECRET_LEN];
    SystemRandom::new().fill(&mut bytes).map_err(|_| io::Error::other("system randomness unavailable"))?;
    Ok(bytes)
}

fn proof_data(role: u8, client: &[u8; SECRET_LEN], host: &[u8; SECRET_LEN]) -> [u8; 2 + SECRET_LEN * 2] {
    let mut data = [0; 2 + SECRET_LEN * 2];
    data[0] = VERSION;
    data[1] = role;
    data[2..2 + SECRET_LEN].copy_from_slice(client);
    data[2 + SECRET_LEN..].copy_from_slice(host);
    data
}

async fn authenticate_client(
    stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
    secret: &[u8; SECRET_LEN],
) -> io::Result<()> {
    let key = hmac::Key::new(hmac::HMAC_SHA256, secret);
    let client = nonce()?;
    stream.write_all(&client).await?;
    let mut host = [0; SECRET_LEN];
    let mut proof = [0; SECRET_LEN];
    stream.read_exact(&mut host).await?;
    stream.read_exact(&mut proof).await?;
    hmac::verify(&key, &proof_data(0, &client, &host), &proof).map_err(|_| invalid("invalid memory host proof"))?;
    stream.write_all(hmac::sign(&key, &proof_data(1, &client, &host)).as_ref()).await
}

async fn authenticate_host(
    stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
    secret: &[u8; SECRET_LEN],
) -> io::Result<()> {
    let key = hmac::Key::new(hmac::HMAC_SHA256, secret);
    let host = nonce()?;
    let mut client = [0; SECRET_LEN];
    stream.read_exact(&mut client).await?;
    stream.write_all(&host).await?;
    stream.write_all(hmac::sign(&key, &proof_data(0, &client, &host)).as_ref()).await?;
    let mut proof = [0; SECRET_LEN];
    stream.read_exact(&mut proof).await?;
    hmac::verify(&key, &proof_data(1, &client, &host), &proof).map_err(|_| invalid("invalid memory client proof"))
}

async fn write_frame(writer: &mut (impl AsyncWrite + Unpin), value: &impl Serialize) -> io::Result<()> {
    let bytes = serde_json::to_vec(value).map_err(io::Error::other)?;
    if bytes.len() > MAX_FRAME {
        return Err(invalid("memory frame exceeds the limit"));
    }
    writer.write_u32(bytes.len() as u32).await?;
    writer.write_all(&bytes).await
}

async fn read_frame<T: DeserializeOwned>(reader: &mut (impl AsyncRead + Unpin)) -> io::Result<T> {
    let len = reader.read_u32().await? as usize;
    if len > MAX_FRAME {
        return Err(invalid("memory frame exceeds the limit"));
    }
    let mut bytes = vec![0; len];
    reader.read_exact(&mut bytes).await?;
    serde_json::from_slice(&bytes).map_err(io::Error::other)
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Status, workspace_key};

    async fn roundtrip(root: &Path, secret: &[u8; SECRET_LEN], request: &Request) -> io::Result<Response> {
        let mut stream = transport::connect(root).await?;
        authenticate_client(&mut stream, secret).await?;
        write_frame(&mut stream, request).await?;
        let response = read_frame(&mut stream).await?;
        let _ = stream.write_u8(VERSION).await;
        Ok(response)
    }

    #[tokio::test]
    async fn host_exits_after_being_idle() {
        let directory = tempfile::tempdir().unwrap();
        let root = private_directory(&directory.path().join("memory")).unwrap();
        timeout(Duration::from_secs(2), serve(&root, &[0; SECRET_LEN], Duration::from_millis(20)))
            .await
            .unwrap()
            .unwrap();
        assert!(root.join("index.sqlite").is_file());
        #[cfg(unix)]
        assert!(!root.join("host.sock").exists());
    }

    #[tokio::test]
    async fn stalled_client_does_not_block_other_clients() {
        let directory = tempfile::tempdir().unwrap();
        let root = private_directory(&directory.path().join("memory")).unwrap();
        let secret = [7u8; SECRET_LEN];
        let server_root = root.clone();
        let server = tokio::spawn(async move { serve(&server_root, &secret, Duration::from_millis(300)).await });

        // Wait for listener to bind.
        let stalled = loop {
            match transport::connect(&root).await {
                Ok(stream) => break stream,
                Err(error) if transport::unavailable(&error) => sleep(Duration::from_millis(10)).await,
                Err(error) => panic!("unexpected connect error: {error}"),
            }
        };

        // While `stalled` sits idle without completing auth, a healthy client must finish immediately.
        let ws = workspace_key(Path::new("/tmp/concurrent-host-test"));
        let note = Note {
            workspace: ws.clone(),
            session: "s1".into(),
            entry: "e1".into(),
            timestamp: "2026-12-06T12:00:00.000Z".into(),
            status: Status::Finished,
            summary: "Title: Concurrent host check".into(),
            activity: "test".into(),
            files: vec![],
            topics: vec!["concurrent".into()],
        };
        let recorded = timeout(Duration::from_millis(500), roundtrip(&root, &secret, &Request::Record(note)))
            .await
            .expect("healthy client timed out behind stalled client")
            .unwrap();
        assert!(matches!(recorded, Response::Recorded));

        let recalled = timeout(
            Duration::from_millis(500),
            roundtrip(
                &root,
                &secret,
                &Request::Recall {
                    workspace: ws,
                    session: "s2".into(),
                    query: "concurrent".into(),
                    include_current: false,
                },
            ),
        )
        .await
        .expect("recall timed out behind stalled client")
        .unwrap();
        match recalled {
            Response::Recall(text) => assert!(text.contains("Concurrent host check"), "{text}"),
            _ => panic!("expected recall response"),
        }

        drop(stalled);
        timeout(Duration::from_secs(3), server).await.unwrap().unwrap().unwrap();
    }

    #[tokio::test]
    async fn concurrent_clients_complete_without_timing_out() {
        let directory = tempfile::tempdir().unwrap();
        let root = private_directory(&directory.path().join("memory")).unwrap();
        let secret = [9u8; SECRET_LEN];
        let server_root = root.clone();
        let server = tokio::spawn(async move { serve(&server_root, &secret, Duration::from_millis(300)).await });

        // Wait for listener to bind.
        loop {
            match transport::connect(&root).await {
                Ok(stream) => {
                    drop(stream);
                    break;
                }
                Err(error) if transport::unavailable(&error) => sleep(Duration::from_millis(10)).await,
                Err(error) => panic!("unexpected connect error: {error}"),
            }
        }

        let ws = workspace_key(Path::new("/tmp/burst-host-test"));
        let mut clients = JoinSet::new();
        for idx in 0..12 {
            let root = root.clone();
            let ws = ws.clone();
            clients.spawn(async move {
                let note = Note {
                    workspace: ws,
                    session: format!("s{idx}"),
                    entry: format!("e{idx}"),
                    timestamp: "2026-12-06T12:00:00.000Z".into(),
                    status: Status::Finished,
                    summary: format!("Title: Burst note {idx}"),
                    activity: "test".into(),
                    files: vec![],
                    topics: vec!["burst".into()],
                };
                let resp = timeout(Duration::from_secs(2), roundtrip(&root, &secret, &Request::Record(note)))
                    .await
                    .expect("burst record timed out")
                    .unwrap();
                assert!(matches!(resp, Response::Recorded));
            });
        }
        while let Some(joined) = clients.join_next().await {
            joined.unwrap();
        }
        timeout(Duration::from_secs(3), server).await.unwrap().unwrap().unwrap();
    }
}

#[cfg(unix)]
mod transport {
    use super::{Path, fs, io};
    use tokio::net::{UnixListener, UnixStream};

    pub(super) type Stream = UnixStream;

    pub(super) struct Listener(UnixListener);

    impl Listener {
        pub(super) fn bind(root: &Path) -> io::Result<Self> {
            let path = root.join("host.sock");
            match fs::remove_file(&path) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
            UnixListener::bind(path).map(Self)
        }

        pub(super) async fn accept(&mut self) -> io::Result<UnixStream> {
            self.0.accept().await.map(|(stream, _)| stream)
        }

        pub(super) fn close(self, root: &Path) {
            let _ = fs::remove_file(root.join("host.sock"));
            drop(self);
        }
    }

    pub(super) async fn connect(root: &Path) -> io::Result<UnixStream> {
        UnixStream::connect(root.join("host.sock")).await
    }

    pub(super) fn endpoint_present(root: &Path) -> bool {
        root.join("host.sock").exists()
    }

    pub(super) fn unavailable(error: &io::Error) -> bool {
        matches!(error.kind(), io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused)
    }
}

#[cfg(windows)]
mod transport {
    use super::{Path, io};
    use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions};

    pub(super) type Stream = NamedPipeClient;

    pub(super) struct Listener {
        name: String,
        pipe: NamedPipeServer,
    }

    impl Listener {
        pub(super) fn bind(root: &Path) -> io::Result<Self> {
            let name = name(root);
            let pipe = ServerOptions::new().first_pipe_instance(true).reject_remote_clients(true).create(&name)?;
            Ok(Self { name, pipe })
        }

        pub(super) async fn accept(&mut self) -> io::Result<NamedPipeServer> {
            self.pipe.connect().await?;
            let next = ServerOptions::new().reject_remote_clients(true).create(&self.name)?;
            Ok(std::mem::replace(&mut self.pipe, next))
        }

        pub(super) fn close(self, _root: &Path) {
            drop(self);
        }
    }

    fn name(root: &Path) -> String {
        format!(r"\\.\pipe\dusk-memory-{}", crate::workspace_key(root))
    }

    pub(super) async fn connect(root: &Path) -> io::Result<NamedPipeClient> {
        ClientOptions::new().open(name(root))
    }

    pub(super) fn endpoint_present(_root: &Path) -> bool {
        false
    }

    pub(super) fn unavailable(error: &io::Error) -> bool {
        const ERROR_PIPE_BUSY: i32 = 231;
        error.kind() == io::ErrorKind::NotFound || error.raw_os_error() == Some(ERROR_PIPE_BUSY)
    }
}
