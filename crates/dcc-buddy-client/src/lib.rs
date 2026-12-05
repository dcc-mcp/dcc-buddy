//! Thin, non-blocking IPC client SDK for `dcc-buddy` (RFC-0002 v2).
//!
//! Designed to be embedded inside DCC adapters (Maya, Blender, Houdini, 3ds Max,
//! Unreal, Photoshop), `dcc-mcp-core` Gateway, `dccmcp` CLI, and `dcc-cua` hosts
//! without risking host UI-thread stalls or async-runtime coupling.
//!
//! - When `DCC_BUDDY_DISABLE=1` is set or no daemon is listening, [`BuddyClient`]
//!   operates in headless no-op mode gated by a single relaxed atomic load (`< 2 ns`).
//! - Fire-and-forget [`BuddyClient::emit`] / [`BuddyClient::emit_with`] calls never
//!   block the caller; if the bounded outbound queue is full or the daemon
//!   disconnects, events are dropped silently and the client transitions to
//!   disconnected state.
//! - Transport is backed by [`ipckit::LocalFrameStream`] (Windows overlapped
//!   named pipes with `CancelIoEx` + `GetOverlappedResult` and POSIX non-blocking
//!   Unix domain sockets) so `YieldOverlay` strictly honors its 15 ms timeout
//!   budget across all platforms without hanging host threads.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use dcc_buddy_protocol::{
    resolve_endpoint, BuddyCommand, BuddyEvent, BuddyRole, BuddyStatus, DaemonSnapshot,
    InteractionKind, InteractionPhase, OravPhase, PongAck, QuerySnapshotAck, TargetRef,
    YieldOverlayAck, YieldOverlayRequest, DEFAULT_QUERY_TIMEOUT_MS, DEFAULT_YIELD_TIMEOUT_MS,
    DEFAULT_YIELD_TTL_MS, ENV_DISABLE, MAX_FRAME_BYTES, PROTOCOL_VERSION,
};

const OUTBOUND_QUEUE_CAPACITY: usize = 256;
const RECONNECT_COOLDOWN_MS: u64 = 2_000;

fn epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Trait abstracting the underlying IPC stream so unit tests can inject
/// deterministic in-memory transports alongside OS pipes/sockets.
pub trait BuddyTransport: Send + 'static {
    fn write_frame(&mut self, jsonl: &str) -> std::io::Result<()>;
    fn read_line_timeout(&mut self, timeout: Duration) -> std::io::Result<Option<String>>;
}

/// Cross-platform OS stream transport backed by [`ipckit::LocalFrameStream`].
struct OsTransport {
    stream: ipckit::LocalFrameStream,
}

impl OsTransport {
    fn connect(endpoint: &str) -> std::io::Result<Self> {
        let stream = ipckit::LocalFrameStream::connect(endpoint)
            .map_err(|e| std::io::Error::other(e.to_string()))?;
        Ok(Self { stream })
    }
}

impl BuddyTransport for OsTransport {
    fn write_frame(&mut self, jsonl: &str) -> std::io::Result<()> {
        self.stream
            .write_all_timeout(jsonl.as_bytes(), ipckit::DEFAULT_WRITE_TIMEOUT)
    }

    fn read_line_timeout(&mut self, timeout: Duration) -> std::io::Result<Option<String>> {
        self.stream.read_line_timeout(timeout, MAX_FRAME_BYTES)
    }
}

struct ConnectedInner {
    tx: mpsc::SyncSender<String>,
    sync_transport: Mutex<Box<dyn BuddyTransport>>,
}

struct ReconnectState {
    endpoint: String,
    auto_ensure: bool,
    next_retry_at_ms: AtomicU64,
    in_flight: AtomicBool,
}

/// Non-blocking visual companion client with automatic headless no-op fallback,
/// self-healing background reconnection, and optional guardian auto-ensure.
#[derive(Clone)]
pub struct BuddyClient {
    connected: Arc<AtomicBool>,
    next_token: Arc<AtomicU64>,
    endpoint_str: Option<Arc<str>>,
    slot: Arc<RwLock<Option<Arc<ConnectedInner>>>>,
    reconnect: Option<Arc<ReconnectState>>,
}

static GLOBAL_CLIENT: OnceLock<BuddyClient> = OnceLock::new();

impl BuddyClient {
    /// Process-wide singleton initialized lazily via [`BuddyClient::try_connect`].
    pub fn global() -> &'static Self {
        GLOBAL_CLIENT.get_or_init(Self::try_connect)
    }

    /// Returns a permanently disconnected headless no-op client.
    pub fn noop() -> Self {
        Self {
            connected: Arc::new(AtomicBool::new(false)),
            next_token: Arc::new(AtomicU64::new(1)),
            endpoint_str: None,
            slot: Arc::new(RwLock::new(None)),
            reconnect: None,
        }
    }

    /// Attempts to connect to the default platform endpoint (`DCC_BUDDY_ENDPOINT`
    /// or `DEFAULT_ENDPOINT`). If no daemon is listening yet on an interactive
    /// desktop, retains a self-healing reconnect handle (and optionally spawns
    /// `dcc-buddy-daemon --guardian` asynchronously without blocking the caller).
    pub fn try_connect() -> Self {
        if is_disabled_by_env() {
            return Self::noop();
        }
        Self::connect_with_policy(resolve_endpoint(), should_auto_ensure_daemon())
    }

    /// Attempts to connect to a specific IPC endpoint. Returns a self-healing
    /// disconnected client on initial miss (without auto-spawning a global daemon),
    /// or a permanent no-op client when `DCC_BUDDY_DISABLE` is active.
    pub fn try_connect_to(endpoint: impl Into<String>) -> Self {
        if is_disabled_by_env() {
            return Self::noop();
        }
        Self::connect_with_policy(endpoint.into(), false)
    }

    fn connect_with_policy(endpoint: String, auto_ensure: bool) -> Self {
        let reconnect = Arc::new(ReconnectState {
            endpoint: endpoint.clone(),
            auto_ensure,
            next_retry_at_ms: AtomicU64::new(0),
            in_flight: AtomicBool::new(false),
        });
        match (
            OsTransport::connect(&endpoint),
            OsTransport::connect(&endpoint),
        ) {
            (Ok(emit_transport), Ok(sync_transport)) => Self::from_transports_with_reconnect(
                endpoint,
                Box::new(emit_transport),
                Box::new(sync_transport),
                Some(reconnect),
            ),
            _ => {
                reconnect
                    .next_retry_at_ms
                    .store(epoch_ms().saturating_add(250), Ordering::Relaxed);
                let client = Self {
                    connected: Arc::new(AtomicBool::new(false)),
                    next_token: Arc::new(AtomicU64::new(1)),
                    endpoint_str: Some(Arc::from(endpoint.as_str())),
                    slot: Arc::new(RwLock::new(None)),
                    reconnect: Some(reconnect),
                };
                if auto_ensure {
                    client.maybe_schedule_reconnect();
                }
                client
            }
        }
    }

    /// Builds a connected client from custom transports (useful for tests and
    /// embedded loopback bridges).
    pub fn from_transports(
        endpoint: impl Into<String>,
        emit_transport: Box<dyn BuddyTransport>,
        sync_transport: Box<dyn BuddyTransport>,
    ) -> Self {
        Self::from_transports_with_reconnect(endpoint.into(), emit_transport, sync_transport, None)
    }

    fn from_transports_with_reconnect(
        endpoint: String,
        emit_transport: Box<dyn BuddyTransport>,
        sync_transport: Box<dyn BuddyTransport>,
        reconnect: Option<Arc<ReconnectState>>,
    ) -> Self {
        let ep_arc: Arc<str> = Arc::from(endpoint.as_str());
        let connected = Arc::new(AtomicBool::new(false));
        let Some(inner) = Self::spawn_connected_inner(emit_transport, sync_transport, &connected)
        else {
            return Self::noop();
        };
        connected.store(true, Ordering::Release);
        Self {
            connected,
            next_token: Arc::new(AtomicU64::new(1)),
            endpoint_str: Some(ep_arc),
            slot: Arc::new(RwLock::new(Some(inner))),
            reconnect,
        }
    }

    fn spawn_connected_inner(
        mut emit_transport: Box<dyn BuddyTransport>,
        sync_transport: Box<dyn BuddyTransport>,
        connected: &Arc<AtomicBool>,
    ) -> Option<Arc<ConnectedInner>> {
        let (tx, rx) = mpsc::sync_channel::<String>(OUTBOUND_QUEUE_CAPACITY);
        let worker_connected = Arc::clone(connected);
        std::thread::Builder::new()
            .name("dcc-buddy-emit".into())
            .spawn(move || {
                while let Ok(frame) = rx.recv() {
                    if emit_transport.write_frame(&frame).is_err() {
                        worker_connected.store(false, Ordering::Release);
                        break;
                    }
                }
            })
            .ok()?;

        Some(Arc::new(ConnectedInner {
            tx,
            sync_transport: Mutex::new(sync_transport),
        }))
    }

    #[cold]
    fn maybe_schedule_reconnect(&self) {
        let Some(ref reconn) = self.reconnect else {
            return;
        };
        let now = epoch_ms();
        let next_allowed = reconn.next_retry_at_ms.load(Ordering::Relaxed);
        if now < next_allowed {
            return;
        }
        if reconn
            .in_flight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
            .is_err()
        {
            return;
        }
        reconn
            .next_retry_at_ms
            .store(now.saturating_add(RECONNECT_COOLDOWN_MS), Ordering::Relaxed);

        let reconn_clone = Arc::clone(reconn);
        let connected_clone = Arc::clone(&self.connected);
        let slot_clone = Arc::clone(&self.slot);
        let spawned = std::thread::Builder::new()
            .name("dcc-buddy-reconn".into())
            .spawn(move || {
                let ep = &reconn_clone.endpoint;
                let mut pair = match (OsTransport::connect(ep), OsTransport::connect(ep)) {
                    (Ok(a), Ok(b)) => Some((a, b)),
                    _ => None,
                };
                if pair.is_none() && reconn_clone.auto_ensure {
                    try_spawn_guardian_daemon_silent(ep);
                    std::thread::sleep(Duration::from_millis(180));
                    if let (Ok(a), Ok(b)) = (OsTransport::connect(ep), OsTransport::connect(ep)) {
                        pair = Some((a, b));
                    }
                }
                if let Some((emit_t, sync_t)) = pair {
                    if let Some(inner) = Self::spawn_connected_inner(
                        Box::new(emit_t),
                        Box::new(sync_t),
                        &connected_clone,
                    ) {
                        if let Ok(mut guard) = slot_clone.write() {
                            *guard = Some(inner);
                            connected_clone.store(true, Ordering::Release);
                        }
                    }
                }
                reconn_clone.in_flight.store(false, Ordering::Release);
            });
        if spawned.is_err() {
            reconn.in_flight.store(false, Ordering::Release);
        }
    }

    fn current_inner(&self) -> Option<Arc<ConnectedInner>> {
        self.slot.read().ok().and_then(|g| g.clone())
    }

    /// Fast atomic check (`< 2ns`) indicating whether a live daemon link is active.
    #[inline(always)]
    pub fn is_connected(&self) -> bool {
        self.connected.load(Ordering::Acquire)
    }

    /// Returns the connected endpoint path, or `None` when disconnected / no-op.
    pub fn endpoint(&self) -> Option<&str> {
        if !self.is_connected() {
            return None;
        }
        self.endpoint_str.as_deref()
    }

    /// Zero-allocation headless no-op fire-and-forget emitter.
    ///
    /// When disconnected or disabled, returns `false` in `< 2 ns` without
    /// invoking `build` or allocating `String`/`TargetRef` payloads (scheduling a
    /// non-blocking background reconnect check at most once per 2 s when eligible).
    #[inline(always)]
    pub fn emit_with<F: FnOnce() -> BuddyEvent>(&self, build: F) -> bool {
        if !self.is_connected() {
            if self.reconnect.is_some() {
                self.maybe_schedule_reconnect();
            }
            return false;
        }
        self.emit(build())
    }

    /// Fire-and-forget event emission. Never blocks; drops on full queue or
    /// disconnected daemon. Returns `true` if enqueued, `false` if no-op/dropped.
    #[inline(always)]
    pub fn emit(&self, event: BuddyEvent) -> bool {
        if !self.is_connected() {
            if self.reconnect.is_some() {
                self.maybe_schedule_reconnect();
            }
            return false;
        }
        self.emit_connected(event)
    }

    #[cold]
    fn emit_connected(&self, event: BuddyEvent) -> bool {
        let Some(inner) = self.current_inner() else {
            return false;
        };
        let Ok(frame) = BuddyCommand::emit(event).to_jsonl() else {
            return false;
        };
        if frame.len() > MAX_FRAME_BYTES {
            return false;
        };
        match inner.tx.try_send(frame) {
            Ok(()) => true,
            Err(mpsc::TrySendError::Full(_)) => false,
            Err(mpsc::TrySendError::Disconnected(_)) => {
                self.connected.store(false, Ordering::Release);
                self.maybe_schedule_reconnect();
                false
            }
        }
    }

    /// Ergonomic v2 helper: emit `BuddyEvent::SessionStart`.
    #[inline(always)]
    pub fn session_start(
        &self,
        session: &str,
        role: BuddyRole,
        parent: Option<&str>,
        label: &str,
        dcc_type: Option<&str>,
        target: Option<TargetRef>,
    ) -> bool {
        self.emit_with(|| BuddyEvent::SessionStart {
            session: session.to_owned(),
            role,
            parent: parent.map(str::to_owned),
            label: label.to_owned(),
            dcc_type: dcc_type.map(str::to_owned),
            target,
        })
    }

    /// Ergonomic v2 helper: emit `BuddyEvent::SessionEnd`.
    #[inline(always)]
    pub fn session_end(&self, session: &str) -> bool {
        self.emit_with(|| BuddyEvent::SessionEnd {
            session: session.to_owned(),
        })
    }

    /// Ergonomic v2 helper: emit `BuddyEvent::Status`.
    #[inline(always)]
    pub fn status(
        &self,
        session: &str,
        status: BuddyStatus,
        detail: Option<&str>,
        progress: Option<f32>,
        target: Option<TargetRef>,
    ) -> bool {
        self.emit_with(|| BuddyEvent::Status {
            session: session.to_owned(),
            status,
            detail: detail.map(str::to_owned),
            progress,
            target,
        })
    }

    /// Ergonomic v2 helper: emit `BuddyEvent::Interaction`.
    #[inline(always)]
    pub fn interaction(
        &self,
        session: &str,
        kind: InteractionKind,
        target: TargetRef,
        phase: InteractionPhase,
    ) -> bool {
        self.emit_with(|| BuddyEvent::Interaction {
            session: session.to_owned(),
            kind,
            target,
            phase,
        })
    }

    /// Ergonomic v2 helper: emit `BuddyEvent::Orav`.
    #[inline(always)]
    pub fn orav(
        &self,
        session: &str,
        phase: OravPhase,
        ok: Option<bool>,
        detail: Option<&str>,
        target: Option<TargetRef>,
    ) -> bool {
        self.emit_with(|| BuddyEvent::Orav {
            session: session.to_owned(),
            phase,
            ok,
            detail: detail.map(str::to_owned),
            target,
        })
    }

    /// Ergonomic v2 helper: emit `BuddyEvent::Focus`.
    #[inline(always)]
    pub fn focus(&self, session: &str, target: TargetRef) -> bool {
        self.emit_with(|| BuddyEvent::Focus {
            session: session.to_owned(),
            target,
        })
    }

    /// Atomically asks the daemon to hide occluding overlays for `hwnd` (or all
    /// monitors when `None`) within `timeout` (default 15ms).
    ///
    /// In headless/disconnected mode, immediately returns `yielded: true` so CUA
    /// `pixels_only` captures proceed with zero delay.
    pub fn yield_overlay(&self, hwnd: Option<u64>, timeout: Duration) -> YieldOverlayAck {
        let token = self.next_token.fetch_add(1, Ordering::Relaxed);
        if !self.is_connected() {
            return YieldOverlayAck {
                token,
                yielded: true,
                elapsed_ms: 0,
            };
        }
        let Some(inner) = self.current_inner() else {
            return YieldOverlayAck {
                token,
                yielded: true,
                elapsed_ms: 0,
            };
        };

        let start = Instant::now();
        let req_timeout_ms = timeout.as_millis().clamp(1, 5_000) as u64;
        let cmd = BuddyCommand::YieldOverlay {
            protocol_version: PROTOCOL_VERSION,
            request: YieldOverlayRequest {
                hwnd,
                token,
                ttl_ms: DEFAULT_YIELD_TTL_MS,
                timeout_ms: Some(req_timeout_ms),
            },
        };
        let Ok(frame) = cmd.to_jsonl() else {
            return YieldOverlayAck {
                token,
                yielded: false,
                elapsed_ms: start.elapsed().as_millis() as u64,
            };
        };

        let Ok(mut transport) = inner.sync_transport.lock() else {
            return YieldOverlayAck {
                token,
                yielded: false,
                elapsed_ms: start.elapsed().as_millis() as u64,
            };
        };

        if transport.write_frame(&frame).is_err() {
            self.connected.store(false, Ordering::Relaxed);
            return YieldOverlayAck {
                token,
                yielded: true,
                elapsed_ms: start.elapsed().as_millis() as u64,
            };
        }

        match Self::read_matching_ack(&mut **transport, token, "token", timeout) {
            Ok(Some(val)) => {
                if let Ok(mut ack) = serde_json::from_value::<YieldOverlayAck>(val) {
                    if ack.elapsed_ms == 0 {
                        ack.elapsed_ms = start.elapsed().as_millis() as u64;
                    }
                    return ack;
                }
                YieldOverlayAck {
                    token,
                    yielded: false,
                    elapsed_ms: start.elapsed().as_millis() as u64,
                }
            }
            Ok(None) => YieldOverlayAck {
                token,
                yielded: false,
                elapsed_ms: start.elapsed().as_millis() as u64,
            },
            Err(_) => {
                self.connected.store(false, Ordering::Relaxed);
                YieldOverlayAck {
                    token,
                    yielded: true,
                    elapsed_ms: start.elapsed().as_millis() as u64,
                }
            }
        }
    }

    fn read_matching_ack(
        transport: &mut dyn BuddyTransport,
        expected_token: u64,
        token_key: &str,
        timeout: Duration,
    ) -> std::io::Result<Option<serde_json::Value>> {
        let deadline = Instant::now() + timeout;
        loop {
            let now = Instant::now();
            if now >= deadline {
                return Ok(None);
            }
            let rem = deadline
                .saturating_duration_since(now)
                .max(Duration::from_millis(1));
            let Some(line) = transport.read_line_timeout(rem)? else {
                return Ok(None);
            };
            let Ok(val) = serde_json::from_str::<serde_json::Value>(line.trim()) else {
                return Ok(None);
            };
            let Some(frame_token) = val
                .get("token")
                .or_else(|| val.get("pong"))
                .and_then(|v| v.as_u64())
            else {
                return Ok(None);
            };
            if frame_token < expected_token {
                // Late reply from an earlier timed-out sync call (yield/query/ping); drain and keep reading.
                continue;
            }
            if frame_token == expected_token
                && val.get(token_key).and_then(|v| v.as_u64()) == Some(expected_token)
            {
                return Ok(Some(val));
            }
            return Ok(None);
        }
    }

    /// Convenience wrapper using the RFC default 15ms occlusion-handoff budget.
    pub fn yield_overlay_default(&self, hwnd: Option<u64>) -> YieldOverlayAck {
        self.yield_overlay(hwnd, Duration::from_millis(DEFAULT_YIELD_TIMEOUT_MS))
    }

    /// Releases a previously yielded overlay early.
    pub fn restore_overlay(&self, token: u64) -> bool {
        if !self.is_connected() {
            return false;
        }
        let Some(inner) = self.current_inner() else {
            return false;
        };
        let Ok(frame) = (BuddyCommand::RestoreOverlay {
            protocol_version: PROTOCOL_VERSION,
            token,
        })
        .to_jsonl() else {
            return false;
        };
        inner.tx.try_send(frame).is_ok()
    }

    /// Queries the live reduced daemon state snapshot within `timeout`.
    pub fn query(&self, session: Option<&str>, timeout: Duration) -> Option<DaemonSnapshot> {
        if !self.is_connected() {
            return None;
        }
        let inner = self.current_inner()?;
        let token = self.next_token.fetch_add(1, Ordering::Relaxed);
        let cmd = BuddyCommand::Query {
            protocol_version: PROTOCOL_VERSION,
            token,
            session: session.map(str::to_owned),
        };
        let frame = cmd.to_jsonl().ok()?;
        let mut transport = inner.sync_transport.lock().ok()?;
        if transport.write_frame(&frame).is_err() {
            self.connected.store(false, Ordering::Relaxed);
            return None;
        }
        match Self::read_matching_ack(&mut **transport, token, "token", timeout) {
            Ok(Some(val)) => {
                let ack: QuerySnapshotAck = serde_json::from_value(val).ok()?;
                Some(ack.snapshot)
            }
            Ok(None) => None,
            Err(_) => {
                self.connected.store(false, Ordering::Relaxed);
                None
            }
        }
    }

    /// Convenience wrapper using [`DEFAULT_QUERY_TIMEOUT_MS`].
    pub fn query_default(&self, session: Option<&str>) -> Option<DaemonSnapshot> {
        self.query(session, Duration::from_millis(DEFAULT_QUERY_TIMEOUT_MS))
    }

    /// Probes daemon liveness and returns [`PongAck`] (including `http_addr`).
    pub fn ping(&self, timeout: Duration) -> Option<PongAck> {
        if !self.is_connected() {
            return None;
        }
        let inner = self.current_inner()?;
        let token = self.next_token.fetch_add(1, Ordering::Relaxed);
        let frame = BuddyCommand::Ping { token }.to_jsonl().ok()?;
        let mut transport = inner.sync_transport.lock().ok()?;
        if transport.write_frame(&frame).is_err() {
            self.connected.store(false, Ordering::Relaxed);
            return None;
        }
        match Self::read_matching_ack(&mut **transport, token, "pong", timeout) {
            Ok(Some(val)) => serde_json::from_value::<PongAck>(val).ok(),
            Ok(None) => None,
            Err(_) => {
                self.connected.store(false, Ordering::Relaxed);
                None
            }
        }
    }

    /// Convenience wrapper using [`DEFAULT_QUERY_TIMEOUT_MS`].
    pub fn ping_default(&self) -> Option<PongAck> {
        self.ping(Duration::from_millis(DEFAULT_QUERY_TIMEOUT_MS))
    }

    /// Sends a [`BuddyEvent`] on the synchronous channel followed by a `Ping`
    /// barrier so one-shot CLI callers (`dcc-buddy emit`) know the daemon has
    /// reduced the event before exiting.
    pub fn emit_sync(&self, event: BuddyEvent, timeout: Duration) -> bool {
        if !self.is_connected() {
            return false;
        }
        let Some(inner) = self.current_inner() else {
            return false;
        };
        let Ok(emit_frame) = BuddyCommand::emit(event).to_jsonl() else {
            return false;
        };
        if emit_frame.len() > MAX_FRAME_BYTES {
            return false;
        }
        let token = self.next_token.fetch_add(1, Ordering::Relaxed);
        let Ok(ping_frame) = (BuddyCommand::Ping { token }).to_jsonl() else {
            return false;
        };
        let Ok(mut transport) = inner.sync_transport.lock() else {
            return false;
        };
        if transport.write_frame(&emit_frame).is_err()
            || transport.write_frame(&ping_frame).is_err()
        {
            self.connected.store(false, Ordering::Relaxed);
            return false;
        }
        match Self::read_matching_ack(&mut **transport, token, "pong", timeout) {
            Ok(Some(val)) => serde_json::from_value::<PongAck>(val)
                .map(|ack| ack.pong == token)
                .unwrap_or(false),
            Ok(None) => false,
            Err(_) => {
                self.connected.store(false, Ordering::Relaxed);
                false
            }
        }
    }
}

fn is_disabled_by_env() -> bool {
    std::env::var(ENV_DISABLE)
        .map(|v| {
            let trimmed = v.trim();
            trimmed == "1"
                || trimmed.eq_ignore_ascii_case("true")
                || trimmed.eq_ignore_ascii_case("yes")
        })
        .unwrap_or(false)
}

fn should_auto_ensure_daemon() -> bool {
    if is_disabled_by_env() {
        return false;
    }
    if let Ok(v) = std::env::var("DCC_BUDDY_AUTO_ENSURE") {
        let t = v.trim();
        if t == "0" || t.eq_ignore_ascii_case("false") || t.eq_ignore_ascii_case("no") {
            return false;
        }
    }
    if std::env::var(dcc_buddy_protocol::ENV_HEADLESS)
        .map(|v| {
            let t = v.trim();
            t == "1" || t.eq_ignore_ascii_case("true") || t.eq_ignore_ascii_case("yes")
        })
        .unwrap_or(false)
    {
        return false;
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let has_display = std::env::var("DISPLAY")
            .map(|v| !v.trim().is_empty())
            .unwrap_or(false)
            || std::env::var("WAYLAND_DISPLAY")
                .map(|v| !v.trim().is_empty())
                .unwrap_or(false);
        if !has_display {
            return false;
        }
    }
    #[cfg(windows)]
    {
        unsafe extern "system" {
            fn ProcessIdToSessionId(dwProcessId: u32, pSessionId: *mut u32) -> i32;
        }
        let mut session_id = u32::MAX;
        let ok = unsafe { ProcessIdToSessionId(std::process::id(), &mut session_id) != 0 };
        if ok && session_id == 0 {
            return false;
        }
    }
    true
}

fn find_daemon_executable() -> Option<std::path::PathBuf> {
    if let Ok(explicit) = std::env::var("DCC_BUDDY_DAEMON_BIN") {
        let p = std::path::PathBuf::from(explicit.trim());
        if p.exists() {
            return Some(p);
        }
    }
    let bin_name = if cfg!(windows) {
        "dcc-buddy-daemon.exe"
    } else {
        "dcc-buddy-daemon"
    };
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let sibling = dir.join(bin_name);
            if sibling.exists() {
                return Some(sibling);
            }
        }
    }
    #[cfg(windows)]
    if let Ok(local_app) = std::env::var("LOCALAPPDATA") {
        let candidate = std::path::PathBuf::from(local_app)
            .join("dcc-mcp")
            .join("bin")
            .join(bin_name);
        if candidate.exists() {
            return Some(candidate);
        }
    }
    if let Ok(home) = std::env::var("HOME").or_else(|_| std::env::var("USERPROFILE")) {
        let candidate = std::path::PathBuf::from(home)
            .join(".dcc-mcp")
            .join("bin")
            .join(bin_name);
        if candidate.exists() {
            return Some(candidate);
        }
    }
    None
}

fn try_spawn_guardian_daemon_silent(endpoint: &str) {
    let Some(bin) = find_daemon_executable() else {
        return;
    };
    let mut cmd = std::process::Command::new(bin);
    cmd.arg("daemon")
        .arg("--guardian")
        .arg("--endpoint")
        .arg(endpoint)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let _ = cmd.spawn();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    struct MockTransport {
        sent: Arc<Mutex<Vec<String>>>,
        replies: VecDeque<String>,
    }

    impl BuddyTransport for MockTransport {
        fn write_frame(&mut self, jsonl: &str) -> std::io::Result<()> {
            self.sent.lock().unwrap().push(jsonl.to_string());
            Ok(())
        }

        fn read_line_timeout(&mut self, _timeout: Duration) -> std::io::Result<Option<String>> {
            Ok(self.replies.pop_front())
        }
    }

    #[test]
    fn noop_client_is_headless_safe_and_skips_closure() {
        let client = BuddyClient::noop();
        assert!(!client.is_connected());
        assert!(client.endpoint().is_none());

        let mut called = false;
        let emitted = client.emit_with(|| {
            called = true;
            BuddyEvent::Status {
                session: "s1".into(),
                status: BuddyStatus::Busy,
                detail: None,
                progress: None,
                target: None,
            }
        });
        assert!(!emitted);
        assert!(!called);

        assert!(!client.status("s1", BuddyStatus::Search, Some("q"), None, None));
        assert!(client.query_default(None).is_none());
        assert!(client.ping_default().is_none());

        let ack = client.yield_overlay_default(Some(0xBEEF));
        assert!(ack.yielded);
        assert_eq!(ack.elapsed_ms, 0);
    }

    #[test]
    fn try_connect_to_missing_endpoint_falls_back_to_noop() {
        let client = BuddyClient::try_connect_to(r"\\.\pipe\dcc-buddy-nonexistent-test-9999");
        assert!(!client.is_connected());
        let ack = client.yield_overlay_default(None);
        assert!(ack.yielded);
    }

    #[test]
    fn connected_client_emits_v2_and_handles_yield_query_ping() {
        let emit_log = Arc::new(Mutex::new(Vec::new()));
        let sync_log = Arc::new(Mutex::new(Vec::new()));

        let yield_ack = serde_json::to_string(&YieldOverlayAck {
            token: 1,
            yielded: true,
            elapsed_ms: 2,
        })
        .unwrap()
            + "\n";
        let query_ack = serde_json::to_string(&QuerySnapshotAck {
            token: 2,
            snapshot: DaemonSnapshot {
                protocol_version: PROTOCOL_VERSION,
                seq: 10,
                timestamp_ms: 1000,
                yielded: false,
                aggregate_status: BuddyStatus::Idle,
                active_focus: None,
                sessions: vec![],
                recent_events: vec![],
            },
        })
        .unwrap()
            + "\n";
        let pong_ack = serde_json::to_string(&PongAck {
            pong: 3,
            version: "0.2.0".into(),
            protocol_version: PROTOCOL_VERSION,
            pid: 999,
            http_addr: Some("127.0.0.1:9770".into()),
        })
        .unwrap()
            + "\n";

        let client = BuddyClient::from_transports(
            "mock://buddy",
            Box::new(MockTransport {
                sent: Arc::clone(&emit_log),
                replies: VecDeque::new(),
            }),
            Box::new(MockTransport {
                sent: Arc::clone(&sync_log),
                replies: VecDeque::from([yield_ack, query_ack, pong_ack]),
            }),
        );

        assert!(client.is_connected());
        assert_eq!(client.endpoint(), Some("mock://buddy"));

        assert!(client.session_start(
            "rig-1",
            BuddyRole::Rig,
            Some("lead"),
            "Rigging Agent",
            Some("maya"),
            None,
        ));
        assert!(client.status(
            "rig-1",
            BuddyStatus::Busy,
            Some("Binding skin"),
            Some(0.5),
            None,
        ));
        assert!(client.orav("rig-1", OravPhase::Act, None, Some("Apply"), None));
        assert!(client.interaction(
            "rig-1",
            InteractionKind::Click {
                button: "left".into(),
            },
            TargetRef::default(),
            InteractionPhase::Begin,
        ));
        assert!(client.focus(
            "rig-1",
            TargetRef {
                app: Some("maya".into()),
                ..Default::default()
            }
        ));

        let ack = client.yield_overlay_default(Some(42));
        assert_eq!(ack.token, 1);
        assert!(ack.yielded);
        assert_eq!(ack.elapsed_ms, 2);
        assert!(client.restore_overlay(ack.token));

        let snap = client.query_default(None).expect("snapshot");
        assert_eq!(snap.seq, 10);
        assert_eq!(snap.protocol_version, 2);

        let pong = client.ping_default().expect("pong");
        assert_eq!(pong.http_addr.as_deref(), Some("127.0.0.1:9770"));
        assert_eq!(pong.protocol_version, 2);

        assert!(client.session_end("rig-1"));
        assert_eq!(sync_log.lock().unwrap().len(), 3);
    }

    struct OptionalReplyTransport {
        sent: Arc<Mutex<Vec<String>>>,
        replies: VecDeque<Option<String>>,
    }

    impl BuddyTransport for OptionalReplyTransport {
        fn write_frame(&mut self, jsonl: &str) -> std::io::Result<()> {
            self.sent.lock().unwrap().push(jsonl.to_string());
            Ok(())
        }

        fn read_line_timeout(&mut self, _timeout: Duration) -> std::io::Result<Option<String>> {
            Ok(self.replies.pop_front().flatten())
        }
    }

    #[test]
    fn stale_timed_out_yield_reply_is_drained_by_subsequent_ping_and_yield() {
        let emit_log = Arc::new(Mutex::new(Vec::new()));
        let sync_log = Arc::new(Mutex::new(Vec::new()));

        let late_yield_1 = serde_json::to_string(&YieldOverlayAck {
            token: 1,
            yielded: true,
            elapsed_ms: 19,
        })
        .unwrap()
            + "\n";
        let pong_2 = serde_json::to_string(&PongAck {
            pong: 2,
            version: "0.2.1".into(),
            protocol_version: PROTOCOL_VERSION,
            pid: 777,
            http_addr: None,
        })
        .unwrap()
            + "\n";
        let yield_3 = serde_json::to_string(&YieldOverlayAck {
            token: 3,
            yielded: true,
            elapsed_ms: 1,
        })
        .unwrap()
            + "\n";

        let client = BuddyClient::from_transports(
            "mock://drain",
            Box::new(MockTransport {
                sent: Arc::clone(&emit_log),
                replies: VecDeque::new(),
            }),
            Box::new(OptionalReplyTransport {
                sent: Arc::clone(&sync_log),
                replies: VecDeque::from([
                    None, // token=1 yield_overlay times out
                    Some(late_yield_1),
                    Some(pong_2),
                    Some(yield_3),
                ]),
            }),
        );

        let first = client.yield_overlay(Some(0x100), Duration::from_millis(5));
        assert_eq!(first.token, 1);
        assert!(!first.yielded);

        let pong = client
            .ping(Duration::from_millis(50))
            .expect("ping must drain stale token=1 yield ack");
        assert_eq!(pong.pong, 2);

        let third = client.yield_overlay(Some(0x100), Duration::from_millis(50));
        assert_eq!(third.token, 3);
        assert!(third.yielded);
    }

    #[test]
    fn ipckit_local_frame_stream_respects_15ms_timeout_on_silent_server() {
        let endpoint = if cfg!(windows) {
            format!(r"\\.\pipe\dcc-buddy-timeout-test-{}", std::process::id())
        } else {
            let dir = std::env::temp_dir();
            format!(
                "{}/dcc-buddy-timeout-{}.sock",
                dir.to_string_lossy().trim_end_matches('/'),
                std::process::id()
            )
        };

        let listener = ipckit::LocalFrameListener::bind(&endpoint).expect("bind silent listener");
        let acceptor = std::thread::spawn(move || {
            let _s1 = listener.accept_timeout(Duration::from_secs(2));
            let _s2 = listener.accept_timeout(Duration::from_secs(2));
            // Hold accepted streams open silently while client times out
            std::thread::sleep(Duration::from_millis(120));
        });

        let client = BuddyClient::try_connect_to(&endpoint);
        assert!(client.is_connected());

        let start = Instant::now();
        let ack = client.yield_overlay_default(Some(1234));
        let elapsed = start.elapsed();

        assert!(
            !ack.yielded,
            "silent server must time out instead of hanging"
        );
        assert!(
            elapsed < Duration::from_millis(100),
            "yield_overlay exceeded bounded timeout: {elapsed:?}"
        );

        let _ = acceptor.join();
    }

    #[test]
    fn disconnected_client_self_heals_when_daemon_comes_online() {
        let endpoint = if cfg!(windows) {
            format!(r"\\.\pipe\dcc-buddy-reconn-test-{}", std::process::id())
        } else {
            let dir = std::env::temp_dir();
            format!(
                "{}/dcc-buddy-reconn-{}.sock",
                dir.to_string_lossy().trim_end_matches('/'),
                std::process::id()
            )
        };

        // 1. Client created BEFORE daemon starts -> initially disconnected
        let client = BuddyClient::try_connect_to(&endpoint);
        assert!(!client.is_connected());

        // 2. Now bind listener (simulating daemon starting or restarting via guardian)
        let listener = ipckit::LocalFrameListener::bind(&endpoint).expect("bind reconn listener");
        let server = std::thread::spawn(move || {
            let mut emit_s = listener
                .accept_timeout(Duration::from_secs(3))
                .expect("accept emit");
            let _sync_s = listener
                .accept_timeout(Duration::from_secs(3))
                .expect("accept sync");
            emit_s
                .read_line_timeout(Duration::from_secs(2), MAX_FRAME_BYTES)
                .expect("read emitted line")
        });

        // Wait past initial 250ms retry backoff, then trigger non-blocking reconnect via emit()
        std::thread::sleep(Duration::from_millis(280));
        let _ = client.status("s1", BuddyStatus::Busy, Some("healed"), None, None);

        let deadline = Instant::now() + Duration::from_secs(2);
        while !client.is_connected() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(15));
        }
        assert!(
            client.is_connected(),
            "client must self-heal once daemon starts"
        );
        assert!(client.status("s1", BuddyStatus::Done, Some("ok"), None, None));

        let received = server.join().unwrap();
        assert!(received.unwrap_or_default().contains("\"status\":\"done\""));
    }
}
