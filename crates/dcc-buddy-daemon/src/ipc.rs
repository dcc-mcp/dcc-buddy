//! Async multi-instance IPC server (Windows Named Pipe / Unix Socket) and
//! single-instance lock + `Ping` adoption for `dcc-buddy-daemon`.

use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use dcc_buddy_client::BuddyClient;
use dcc_buddy_protocol::{
    BuddyCommand, DEFAULT_ENDPOINT, DaemonSnapshot, MAX_FRAME_BYTES, PROTOCOL_VERSION, PongAck,
    QuerySnapshotAck, TimestampedBuddyEvent, YieldOverlayAck, resolve_lock_path,
    resolve_runtime_dir,
};
use serde::Serialize;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{broadcast, watch};

use crate::reducer::BuddyReducer;
use crate::renderer::OverlayRenderer;

pub const DAEMON_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Broadcast event payload consumed by HTTP SSE and WebSocket subscribers.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[allow(clippy::large_enum_variant)]
pub enum StreamMessage {
    Event {
        seq: u64,
        event: TimestampedBuddyEvent,
        snapshot: DaemonSnapshot,
    },
    Snapshot {
        seq: u64,
        snapshot: DaemonSnapshot,
    },
}

/// Shared runtime state passed to IPC servers, HTTP/WS/SSE handlers, and tick loops.
pub struct DaemonCore {
    reducer: Mutex<BuddyReducer>,
    renderer: Arc<dyn OverlayRenderer>,
    stream_tx: broadcast::Sender<StreamMessage>,
    http_addr: Mutex<Option<String>>,
    pid: u32,
}

impl DaemonCore {
    pub fn new(renderer: Arc<dyn OverlayRenderer>) -> Arc<Self> {
        let (stream_tx, _) = broadcast::channel(256);
        Arc::new(Self {
            reducer: Mutex::new(BuddyReducer::default()),
            renderer,
            stream_tx,
            http_addr: Mutex::new(None),
            pid: std::process::id(),
        })
    }

    pub fn set_http_addr(&self, addr: Option<String>) {
        if let Ok(mut guard) = self.http_addr.lock() {
            *guard = addr;
        }
    }

    pub fn http_addr(&self) -> Option<String> {
        self.http_addr.lock().ok().and_then(|g| g.clone())
    }

    pub fn subscribe(&self) -> broadcast::Receiver<StreamMessage> {
        self.stream_tx.subscribe()
    }

    pub fn snapshot(&self, session: Option<&str>) -> DaemonSnapshot {
        let now = now_ms();
        let mut guard = self
            .reducer
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _ = guard.tick(now);
        guard.snapshot(now, session)
    }

    pub fn tick_timers(&self) {
        let now = now_ms();
        let (changed, was_yielded, now_yielded, snapshot) = {
            let mut guard = self
                .reducer
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let before_yield = guard.is_yielded();
            let changed = guard.tick(now);
            let after_yield = guard.is_yielded();
            let snap = if changed {
                Some(guard.snapshot(now, None))
            } else {
                None
            };
            (changed, before_yield, after_yield, snap)
        };
        if was_yielded && !now_yielded {
            self.renderer.restore_overlay();
        }
        if changed && let Some(snap) = snapshot {
            self.renderer.on_snapshot(&snap);
            let _ = self.stream_tx.send(StreamMessage::Snapshot {
                seq: snap.seq,
                snapshot: snap,
            });
        }
    }

    /// Process a single JSONL frame and return `Some(response_jsonl)` for
    /// synchronous commands (`YieldOverlay`, `Query`, `Ping`).
    pub fn handle_jsonl(&self, line: &str) -> Result<Option<String>, serde_json::Error> {
        let cmd = BuddyCommand::from_jsonl(line)?;
        let now = now_ms();
        match cmd {
            BuddyCommand::Emit { event, .. } => {
                let (stamped, snap) = {
                    let mut guard = self
                        .reducer
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    let stamped = guard.apply_event(event, now);
                    let snap = guard.snapshot(now, None);
                    (stamped, snap)
                };
                self.renderer.on_snapshot(&snap);
                let _ = self.stream_tx.send(StreamMessage::Event {
                    seq: snap.seq,
                    event: stamped,
                    snapshot: snap,
                });
                Ok(None)
            }
            BuddyCommand::YieldOverlay { request, .. } => {
                let start = Instant::now();
                {
                    let mut guard = self
                        .reducer
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    guard.request_yield(&request, now);
                }
                let budget =
                    Duration::from_millis(request.timeout_ms.unwrap_or(25).clamp(1, 5_000));
                let yielded = self.renderer.yield_overlay(request.hwnd, budget);
                let ack = YieldOverlayAck {
                    token: request.token,
                    yielded,
                    elapsed_ms: start.elapsed().as_millis() as u64,
                };
                let mut json = serde_json::to_string(&ack)?;
                json.push('\n');
                Ok(Some(json))
            }
            BuddyCommand::RestoreOverlay { token, .. } => {
                let (changed, still_yielded, snap) = {
                    let mut guard = self
                        .reducer
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    let changed = guard.restore_yield(token, now);
                    let still_yielded = guard.is_yielded();
                    let snap = guard.snapshot(now, None);
                    (changed, still_yielded, snap)
                };
                if !still_yielded {
                    self.renderer.restore_overlay();
                }
                if changed {
                    self.renderer.on_snapshot(&snap);
                    let _ = self.stream_tx.send(StreamMessage::Snapshot {
                        seq: snap.seq,
                        snapshot: snap,
                    });
                }
                Ok(None)
            }
            BuddyCommand::Query { token, session, .. } => {
                let snap = self.snapshot(session.as_deref());
                let ack = QuerySnapshotAck {
                    token,
                    snapshot: snap,
                };
                let mut json = serde_json::to_string(&ack)?;
                json.push('\n');
                Ok(Some(json))
            }
            BuddyCommand::Ping { token } => {
                let ack = PongAck {
                    pong: token,
                    version: DAEMON_VERSION.to_owned(),
                    protocol_version: PROTOCOL_VERSION,
                    pid: self.pid,
                    http_addr: self.http_addr(),
                };
                let mut json = serde_json::to_string(&ack)?;
                json.push('\n');
                Ok(Some(json))
            }
        }
    }
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Exclusive single-instance lock held for the daemon lifetime.
pub struct InstanceLockGuard {
    _file: File,
    lock_path: PathBuf,
    endpoint_to_cleanup: Option<PathBuf>,
}

impl Drop for InstanceLockGuard {
    fn drop(&mut self) {
        if let Some(ref sock) = self.endpoint_to_cleanup {
            let _ = std::fs::remove_file(sock);
        }
        let _ = std::fs::remove_file(&self.lock_path);
    }
}

pub enum LockAcquisition {
    Acquired(InstanceLockGuard),
    Adopted(PongAck),
}

pub fn guardian_lock_path_for_endpoint(endpoint: &str) -> PathBuf {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in endpoint.as_bytes() {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    resolve_runtime_dir().join(format!("buddy-guardian-{hash:016x}.lock"))
}

pub fn try_acquire_guardian_lock(endpoint: &str) -> Option<InstanceLockGuard> {
    let lock_path = guardian_lock_path_for_endpoint(endpoint);
    let file = try_open_exclusive_lock(&lock_path).ok()?;
    Some(InstanceLockGuard {
        _file: file,
        lock_path,
        endpoint_to_cleanup: None,
    })
}

pub fn lock_path_for_endpoint(endpoint: &str) -> PathBuf {
    let default_expanded = dcc_buddy_protocol::resolve_endpoint();
    if endpoint == DEFAULT_ENDPOINT || endpoint == default_expanded {
        resolve_lock_path()
    } else {
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        for b in endpoint.as_bytes() {
            hash ^= u64::from(*b);
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
        resolve_runtime_dir().join(format!("buddy-daemon-{hash:016x}.lock"))
    }
}

fn probe_existing_daemon(endpoint: &str) -> Option<PongAck> {
    let client = BuddyClient::try_connect_to(endpoint);
    if !client.is_connected() {
        return None;
    }
    client.ping(Duration::from_millis(150))
}

fn try_open_exclusive_lock(lock_path: &Path) -> io::Result<File> {
    if let Some(parent) = lock_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .share_mode(0)
            .open(lock_path)
    }
    #[cfg(not(windows))]
    {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(lock_path)?;
        file.try_lock()?;
        Ok(file)
    }
}

/// Acquire the single-instance lock for `endpoint`, or adopt an already-running
/// daemon verified via `Ping`.
pub fn acquire_or_adopt(endpoint: &str) -> io::Result<LockAcquisition> {
    if let Some(pong) = probe_existing_daemon(endpoint) {
        return Ok(LockAcquisition::Adopted(pong));
    }

    let mut lock_path = lock_path_for_endpoint(endpoint);
    let open_res = match try_open_exclusive_lock(&lock_path) {
        Ok(f) => Ok(f),
        Err(err)
            if err.kind() == io::ErrorKind::PermissionDenied || err.raw_os_error() == Some(30) =>
        {
            // Read-only rootfs Docker container where HOME is read-only (/root)
            // while /tmp is a writable tmpfs: fall back to temp_dir()/dcc-mcp.
            let fallback_name = lock_path
                .file_name()
                .map(|n| n.to_owned())
                .unwrap_or_else(|| "buddy-daemon.lock".into());
            let fallback = std::env::temp_dir().join("dcc-mcp").join(fallback_name);
            if fallback != lock_path {
                lock_path = fallback;
                try_open_exclusive_lock(&lock_path)
            } else {
                Err(err)
            }
        }
        Err(err) => Err(err),
    };
    match open_res {
        Ok(file) => {
            #[cfg(not(windows))]
            let endpoint_to_cleanup = {
                let sock = PathBuf::from(endpoint);
                if let Some(parent) = sock.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                if sock.exists() {
                    if let Some(pong) = probe_existing_daemon(endpoint) {
                        return Ok(LockAcquisition::Adopted(pong));
                    }
                    let _ = std::fs::remove_file(&sock);
                }
                Some(sock)
            };
            #[cfg(windows)]
            let endpoint_to_cleanup = None;

            Ok(LockAcquisition::Acquired(InstanceLockGuard {
                _file: file,
                lock_path,
                endpoint_to_cleanup,
            }))
        }
        Err(err) => {
            // Another daemon won the lock race; probe Ping briefly for adoption.
            let deadline = Instant::now() + Duration::from_millis(400);
            while Instant::now() < deadline {
                if let Some(pong) = probe_existing_daemon(endpoint) {
                    return Ok(LockAcquisition::Adopted(pong));
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(io::Error::new(
                err.kind(),
                format!(
                    "single-instance lock '{}' is held and existing daemon did not respond to Ping: {err}",
                    lock_path.display()
                ),
            ))
        }
    }
}

async fn handle_client_stream<S>(stream: S, core: Arc<DaemonCore>)
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let (reader, mut writer) = tokio::io::split(stream);
    let mut buf_reader = BufReader::new(reader);
    let mut line_buf = Vec::with_capacity(512);

    loop {
        line_buf.clear();
        let n = match read_line_bounded(&mut buf_reader, &mut line_buf, MAX_FRAME_BYTES).await {
            Ok(n) => n,
            Err(err) => {
                tracing::debug!("ipc client read terminated: {err}");
                break;
            }
        };
        if n == 0 {
            break;
        }
        let Ok(line) = std::str::from_utf8(&line_buf) else {
            tracing::warn!("ipc client sent non-UTF8 frame");
            continue;
        };
        if line.trim().is_empty() {
            continue;
        }
        match core.handle_jsonl(line) {
            Ok(Some(resp)) => {
                if let Err(err) = writer.write_all(resp.as_bytes()).await {
                    tracing::debug!("ipc client write error: {err}");
                    break;
                }
                if let Err(err) = writer.flush().await {
                    tracing::debug!("ipc client flush error: {err}");
                    break;
                }
            }
            Ok(None) => {}
            Err(err) => {
                tracing::warn!("ipc invalid JSONL frame: {err}");
            }
        }
    }
}

async fn read_line_bounded<R: AsyncBufReadExt + Unpin>(
    reader: &mut R,
    out: &mut Vec<u8>,
    max_bytes: usize,
) -> io::Result<usize> {
    let mut total = 0usize;
    loop {
        let avail = reader.fill_buf().await?;
        if avail.is_empty() {
            return Ok(total);
        }
        if let Some(pos) = avail.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if total + take > max_bytes {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "IPC frame exceeds MAX_FRAME_BYTES",
                ));
            }
            out.extend_from_slice(&avail[..take]);
            reader.consume(take);
            return Ok(total + take);
        }
        let len = avail.len();
        if total + len > max_bytes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "IPC frame exceeds MAX_FRAME_BYTES",
            ));
        }
        out.extend_from_slice(avail);
        reader.consume(len);
        total += len;
    }
}

/// Run the multi-instance IPC listener until `shutdown` signals `true`.
pub async fn serve_ipc(
    endpoint: String,
    core: Arc<DaemonCore>,
    mut shutdown: watch::Receiver<bool>,
) -> io::Result<()> {
    #[cfg(windows)]
    {
        use tokio::net::windows::named_pipe::{PipeMode, ServerOptions};

        let mut server = ServerOptions::new()
            .first_pipe_instance(true)
            .pipe_mode(PipeMode::Byte)
            .max_instances(254)
            .create(&endpoint)?;

        loop {
            tokio::select! {
                res = server.connect() => {
                    res?;
                    let client_pipe = server;
                    // Immediately create the replacement pipe instance so N concurrent
                    // clients can connect without ERROR_PIPE_BUSY.
                    server = ServerOptions::new()
                        .first_pipe_instance(false)
                        .pipe_mode(PipeMode::Byte)
                        .max_instances(254)
                        .create(&endpoint)?;
                    let core_clone = Arc::clone(&core);
                    tokio::spawn(handle_client_stream(client_pipe, core_clone));
                }
                _ = shutdown.changed() => {
                    if *shutdown.borrow() {
                        break;
                    }
                }
            }
        }
        Ok(())
    }

    #[cfg(not(windows))]
    {
        let listener = tokio::net::UnixListener::bind(&endpoint)?;
        loop {
            tokio::select! {
                res = listener.accept() => {
                    let (stream, _) = res?;
                    let core_clone = Arc::clone(&core);
                    tokio::spawn(handle_client_stream(stream, core_clone));
                }
                _ = shutdown.changed() => {
                    if *shutdown.borrow() {
                        break;
                    }
                }
            }
        }
        Ok(())
    }
}
