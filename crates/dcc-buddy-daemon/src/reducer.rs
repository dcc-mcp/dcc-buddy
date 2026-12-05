//! Deterministic RFC-0002 §3.2 state-machine reducer for `dcc-buddy-daemon`.

use std::collections::{BTreeMap, HashMap, VecDeque};

use dcc_buddy_protocol::{
    BuddyEvent, BuddyRole, BuddyStatus, DEFAULT_DONE_DECAY_MS, DEFAULT_FAILED_DECAY_MS,
    DEFAULT_INTERACTION_TTL_MS, DEFAULT_SPAWN_STAGGER_MS, DEFAULT_YIELD_TTL_MS, DaemonSnapshot,
    InteractionPhase, InteractionState, PROTOCOL_VERSION, RECENT_EVENTS_CAPACITY, SessionSnapshot,
    TargetRef, TimestampedBuddyEvent, YieldOverlayRequest,
};

/// Default fail-safe timeout (ms) for active statuses (`Busy`/`Capture`/`Search`/`Connecting`)
/// that never receive a terminal `Done`/`Failed`/`SessionEnd` event.
pub const DEFAULT_ACTIVE_STATUS_TTL_MS: u64 = 12_000;

/// Configurable timing invariants for [`BuddyReducer`] (defaults match RFC-0002).
#[derive(Debug, Clone, Copy)]
pub struct ReducerConfig {
    pub spawn_stagger_ms: u64,
    pub done_decay_ms: u64,
    pub failed_decay_ms: u64,
    pub interaction_ttl_ms: u64,
    pub active_status_ttl_ms: u64,
    pub recent_events_capacity: usize,
}

impl Default for ReducerConfig {
    fn default() -> Self {
        Self {
            spawn_stagger_ms: DEFAULT_SPAWN_STAGGER_MS,
            done_decay_ms: DEFAULT_DONE_DECAY_MS,
            failed_decay_ms: DEFAULT_FAILED_DECAY_MS,
            interaction_ttl_ms: DEFAULT_INTERACTION_TTL_MS,
            active_status_ttl_ms: DEFAULT_ACTIVE_STATUS_TTL_MS,
            recent_events_capacity: RECENT_EVENTS_CAPACITY,
        }
    }
}

#[derive(Debug, Clone)]
struct SessionRecord {
    snapshot: SessionSnapshot,
    decay_at_ms: Option<u64>,
    tracked_pid: Option<(u32, bool)>,
    last_pid_check_ms: u64,
}

const PID_LIVENESS_SWEEP_MS: u64 = 500;

#[cfg(windows)]
fn is_process_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const STILL_ACTIVE: u32 = 259;
    unsafe extern "system" {
        fn OpenProcess(
            dwDesiredAccess: u32,
            bInheritHandle: i32,
            dwProcessId: u32,
        ) -> *mut core::ffi::c_void;
        fn GetExitCodeProcess(hProcess: *mut core::ffi::c_void, lpExitCode: *mut u32) -> i32;
        fn CloseHandle(hObject: *mut core::ffi::c_void) -> i32;
    }
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return std::io::Error::last_os_error().raw_os_error() == Some(5);
        }
        let mut exit_code: u32 = 0;
        let ok = GetExitCodeProcess(handle, &mut exit_code);
        let _ = CloseHandle(handle);
        ok != 0 && exit_code == STILL_ACTIVE
    }
}

#[cfg(unix)]
fn is_process_alive(pid: u32) -> bool {
    if pid == 0 || pid > i32::MAX as u32 {
        return false;
    }
    unsafe extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    let rc = unsafe { kill(pid as i32, 0) };
    if rc == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() == Some(1)
}

#[cfg(not(any(windows, unix)))]
fn is_process_alive(_pid: u32) -> bool {
    false
}

fn sync_tracked_pid(rec: &mut SessionRecord, now_ms: u64) {
    if let Some(pid) = rec
        .snapshot
        .target
        .as_ref()
        .and_then(|t| t.pid)
        .filter(|&pid| rec.tracked_pid.map(|(p, _)| p) != Some(pid))
    {
        rec.tracked_pid = Some((pid, is_process_alive(pid)));
        rec.last_pid_check_ms = now_ms;
    }
}

#[derive(Debug, Clone, Copy)]
struct YieldLease {
    #[allow(dead_code)]
    hwnd: Option<u64>,
    deadline_ms: u64,
}

/// Deterministic, clock-injectable state reducer enforcing RFC-0002 §3.2 invariants.
#[derive(Debug)]
pub struct BuddyReducer {
    config: ReducerConfig,
    seq: u64,
    sessions: BTreeMap<String, SessionRecord>,
    pending_spawns: VecDeque<SessionRecord>,
    last_spawn_at_ms: Option<u64>,
    active_focus: Option<TargetRef>,
    active_yields: HashMap<u64, YieldLease>,
    recent_events: VecDeque<TimestampedBuddyEvent>,
}

impl Default for BuddyReducer {
    fn default() -> Self {
        Self::new(ReducerConfig::default())
    }
}

impl BuddyReducer {
    pub fn new(config: ReducerConfig) -> Self {
        Self {
            config,
            seq: 0,
            sessions: BTreeMap::new(),
            pending_spawns: VecDeque::new(),
            last_spawn_at_ms: None,
            active_focus: None,
            active_yields: HashMap::new(),
            recent_events: VecDeque::with_capacity(config.recent_events_capacity),
        }
    }

    pub fn seq(&self) -> u64 {
        self.seq
    }

    pub fn is_yielded(&self) -> bool {
        !self.active_yields.is_empty()
    }

    pub fn role_for_session(&self, session: &str) -> BuddyRole {
        if let Some(rec) = self.sessions.get(session) {
            return rec.snapshot.role;
        }
        if let Some(rec) = self
            .pending_spawns
            .iter()
            .find(|r| r.snapshot.session == session)
        {
            return rec.snapshot.role;
        }
        BuddyRole::Lead
    }

    /// Advance internal timers (spawn stagger release, status decay, stuck interaction
    /// expiration, and yield lease TTL sweep). Returns `true` if any observable
    /// state changed.
    pub fn tick(&mut self, now_ms: u64) -> bool {
        let mut changed = false;

        // 1. Release queued SessionStart spawns respecting >= spawn_stagger_ms interval.
        while let Some(front) = self.pending_spawns.front() {
            let release_at = match self.last_spawn_at_ms {
                None => now_ms,
                Some(last) => last.saturating_add(self.config.spawn_stagger_ms),
            };
            if now_ms < release_at {
                break;
            }
            let _ = front;
            if let Some(mut rec) = self.pending_spawns.pop_front() {
                rec.snapshot.spawned_at_ms = release_at;
                if rec.snapshot.updated_at_ms < release_at {
                    rec.snapshot.updated_at_ms = release_at;
                }
                let id = rec.snapshot.session.clone();
                self.sessions.insert(id, rec);
                self.last_spawn_at_ms = Some(release_at);
                changed = true;
            }
        }

        // 2. Reap sessions whose verified-alive OS host process terminated abruptly (SIGKILL / TerminateProcess).
        let before_sessions = self.sessions.len();
        self.sessions.retain(|_, rec| {
            if let Some((pid, true)) = rec.tracked_pid
                && now_ms >= rec.last_pid_check_ms.saturating_add(PID_LIVENESS_SWEEP_MS)
            {
                rec.last_pid_check_ms = now_ms;
                if !is_process_alive(pid) {
                    return false;
                }
            }
            true
        });
        if self.sessions.len() != before_sessions {
            changed = true;
        }

        // 3. Decay Done (2.4 s) / Failed (6.0 s), expire stuck active statuses, and expire stuck Interactions (5.0 s).
        for rec in self.sessions.values_mut() {
            if let Some(decay_at) = rec.decay_at_ms
                && now_ms >= decay_at
            {
                reset_session_to_idle(&mut rec.snapshot, decay_at);
                rec.decay_at_ms = None;
                changed = true;
            } else if rec.snapshot.status != BuddyStatus::Idle
                && rec.decay_at_ms.is_none()
                && self.config.active_status_ttl_ms > 0
                && now_ms
                    >= rec
                        .snapshot
                        .updated_at_ms
                        .saturating_add(self.config.active_status_ttl_ms)
            {
                reset_session_to_idle(&mut rec.snapshot, now_ms);
                changed = true;
            }
            if let Some(ref inter) = rec.snapshot.active_interaction
                && now_ms
                    >= inter
                        .updated_at_ms
                        .saturating_add(self.config.interaction_ttl_ms)
            {
                rec.snapshot.active_interaction = None;
                rec.snapshot.updated_at_ms = now_ms;
                changed = true;
            }
        }

        // 3. Sweep expired YieldOverlay leases.
        let before_yields = self.active_yields.len();
        self.active_yields
            .retain(|_, lease| now_ms < lease.deadline_ms);
        if self.active_yields.len() != before_yields {
            changed = true;
        }

        if changed {
            self.seq = self.seq.saturating_add(1);
        }
        changed
    }

    /// Apply a fire-and-forget [`BuddyEvent`] at timestamp `now_ms`.
    pub fn apply_event(&mut self, event: BuddyEvent, now_ms: u64) -> TimestampedBuddyEvent {
        let _ = self.tick(now_ms);
        self.seq = self.seq.saturating_add(1);
        let stamped = TimestampedBuddyEvent {
            seq: self.seq,
            timestamp_ms: now_ms,
            event: event.clone(),
        };
        if self.config.recent_events_capacity > 0 {
            if self.recent_events.len() >= self.config.recent_events_capacity {
                self.recent_events.pop_front();
            }
            self.recent_events.push_back(stamped.clone());
        }

        match event {
            BuddyEvent::SessionStart {
                session,
                role,
                parent,
                label,
                dcc_type,
                target,
            } => {
                if let Some(existing) = self.sessions.get_mut(&session) {
                    existing.snapshot.role = role;
                    existing.snapshot.parent = parent;
                    existing.snapshot.label = label;
                    existing.snapshot.dcc_type = dcc_type;
                    reset_session_to_idle(&mut existing.snapshot, now_ms);
                    existing.decay_at_ms = None;
                    if target.is_some() {
                        existing.snapshot.target = target;
                        sync_tracked_pid(existing, now_ms);
                    }
                    existing.snapshot.updated_at_ms = now_ms;
                } else if let Some(queued) = self
                    .pending_spawns
                    .iter_mut()
                    .find(|r| r.snapshot.session == session)
                {
                    queued.snapshot.role = role;
                    queued.snapshot.parent = parent;
                    queued.snapshot.label = label;
                    queued.snapshot.dcc_type = dcc_type;
                    reset_session_to_idle(&mut queued.snapshot, now_ms);
                    queued.decay_at_ms = None;
                    if target.is_some() {
                        queued.snapshot.target = target;
                        sync_tracked_pid(queued, now_ms);
                    }
                    queued.snapshot.updated_at_ms = now_ms;
                } else {
                    let mut rec = SessionRecord {
                        snapshot: SessionSnapshot {
                            session: session.clone(),
                            role,
                            parent,
                            label,
                            dcc_type,
                            status: BuddyStatus::Idle,
                            detail: None,
                            progress: None,
                            orav_phase: None,
                            orav_ok: None,
                            active_interaction: None,
                            target,
                            spawned_at_ms: now_ms,
                            updated_at_ms: now_ms,
                        },
                        decay_at_ms: None,
                        tracked_pid: None,
                        last_pid_check_ms: now_ms,
                    };
                    sync_tracked_pid(&mut rec, now_ms);
                    let can_spawn_now = self.pending_spawns.is_empty()
                        && self.last_spawn_at_ms.is_none_or(|last| {
                            now_ms >= last.saturating_add(self.config.spawn_stagger_ms)
                        });
                    if can_spawn_now {
                        self.sessions.insert(session, rec);
                        self.last_spawn_at_ms = Some(now_ms);
                    } else {
                        self.pending_spawns.push_back(rec);
                    }
                }
            }
            BuddyEvent::SessionEnd { session } => {
                self.sessions.remove(&session);
                self.pending_spawns
                    .retain(|r| r.snapshot.session != session);
            }
            BuddyEvent::Status {
                session,
                status,
                detail,
                progress,
                target,
            } => {
                let config = self.config;
                let rec = self.ensure_session_mut(&session, now_ms);
                apply_status_update(rec, status, detail, progress, target, now_ms, &config);
            }
            BuddyEvent::Interaction {
                session,
                kind,
                target,
                phase,
            } => {
                let rec = self.ensure_session_mut(&session, now_ms);
                rec.snapshot.updated_at_ms = now_ms;
                rec.snapshot.target = Some(target.clone());
                sync_tracked_pid(rec, now_ms);
                match phase {
                    InteractionPhase::Begin | InteractionPhase::Update => {
                        let started_at_ms = rec
                            .snapshot
                            .active_interaction
                            .as_ref()
                            .map_or(now_ms, |prev| prev.started_at_ms);
                        rec.snapshot.active_interaction = Some(InteractionState {
                            kind,
                            target,
                            phase,
                            started_at_ms,
                            updated_at_ms: now_ms,
                        });
                    }
                    InteractionPhase::End | InteractionPhase::Cancel => {
                        rec.snapshot.active_interaction = None;
                    }
                }
            }
            BuddyEvent::Orav {
                session,
                phase,
                ok,
                detail,
                target,
            } => {
                let rec = self.ensure_session_mut(&session, now_ms);
                rec.snapshot.orav_phase = Some(phase);
                rec.snapshot.orav_ok = ok;
                if let Some(d) = detail {
                    rec.snapshot.detail = Some(d);
                }
                if target.is_some() {
                    rec.snapshot.target = target;
                    sync_tracked_pid(rec, now_ms);
                }
                rec.snapshot.updated_at_ms = now_ms;
            }
            BuddyEvent::Focus { session, target } => {
                self.active_focus = Some(target.clone());
                let rec = self.ensure_session_mut(&session, now_ms);
                rec.snapshot.target = Some(target);
                sync_tracked_pid(rec, now_ms);
                rec.snapshot.updated_at_ms = now_ms;
            }
            BuddyEvent::Spotlight { .. } => {}
        }

        stamped
    }

    /// Record an active `YieldOverlay` lease with fail-safe TTL.
    pub fn request_yield(&mut self, req: &YieldOverlayRequest, now_ms: u64) {
        let _ = self.tick(now_ms);
        let ttl = if req.ttl_ms == 0 {
            DEFAULT_YIELD_TTL_MS
        } else {
            req.ttl_ms
        };
        self.active_yields.insert(
            req.token,
            YieldLease {
                hwnd: req.hwnd,
                deadline_ms: now_ms.saturating_add(ttl),
            },
        );
        self.seq = self.seq.saturating_add(1);
    }

    /// Release a `YieldOverlay` lease early. Returns `true` if the token existed.
    pub fn restore_yield(&mut self, token: u64, now_ms: u64) -> bool {
        let removed = self.active_yields.remove(&token).is_some();
        let _ = self.tick(now_ms);
        if removed {
            self.seq = self.seq.saturating_add(1);
        }
        removed
    }

    /// Produce a [`DaemonSnapshot`] (optionally filtered to one `session`).
    pub fn snapshot(&self, now_ms: u64, filter_session: Option<&str>) -> DaemonSnapshot {
        let sessions: Vec<SessionSnapshot> = self
            .sessions
            .values()
            .filter(|rec| filter_session.is_none_or(|wanted| rec.snapshot.session == wanted))
            .map(|rec| rec.snapshot.clone())
            .collect();
        let aggregate_status = DaemonSnapshot::compute_aggregate_status(&sessions);

        DaemonSnapshot {
            protocol_version: PROTOCOL_VERSION,
            seq: self.seq,
            timestamp_ms: now_ms,
            yielded: self.is_yielded(),
            aggregate_status,
            active_focus: self.active_focus.clone(),
            sessions,
            recent_events: self.recent_events.iter().cloned().collect(),
        }
    }

    fn ensure_session_mut(&mut self, session: &str, now_ms: u64) -> &mut SessionRecord {
        if let Some(idx) = self
            .pending_spawns
            .iter()
            .position(|r| r.snapshot.session == session)
        {
            return &mut self.pending_spawns[idx];
        }
        self.sessions
            .entry(session.to_owned())
            .or_insert_with(|| SessionRecord {
                snapshot: SessionSnapshot {
                    session: session.to_owned(),
                    role: BuddyRole::Lead,
                    parent: None,
                    label: session.to_owned(),
                    dcc_type: None,
                    status: BuddyStatus::Idle,
                    detail: None,
                    progress: None,
                    orav_phase: None,
                    orav_ok: None,
                    active_interaction: None,
                    target: None,
                    spawned_at_ms: now_ms,
                    updated_at_ms: now_ms,
                },
                decay_at_ms: None,
                tracked_pid: None,
                last_pid_check_ms: now_ms,
            })
    }
}

fn reset_session_to_idle(snapshot: &mut SessionSnapshot, at_ms: u64) {
    snapshot.status = BuddyStatus::Idle;
    snapshot.progress = None;
    snapshot.detail = None;
    snapshot.orav_phase = None;
    snapshot.orav_ok = None;
    snapshot.active_interaction = None;
    snapshot.updated_at_ms = at_ms;
}

fn apply_status_update(
    rec: &mut SessionRecord,
    incoming: BuddyStatus,
    detail: Option<String>,
    progress: Option<f32>,
    target: Option<TargetRef>,
    now_ms: u64,
    config: &ReducerConfig,
) {
    let current = rec.snapshot.status;
    let clamped_progress = progress
        .filter(|v| v.is_finite())
        .map(|v| v.clamp(0.0, 1.0));

    let accept = match incoming {
        BuddyStatus::Idle => current == BuddyStatus::Idle,
        BuddyStatus::Failed => true,
        BuddyStatus::Done => current != BuddyStatus::Failed,
        BuddyStatus::Connecting | BuddyStatus::Capture | BuddyStatus::Busy => true,
        BuddyStatus::Search => current != BuddyStatus::Busy,
    };

    if !accept {
        return;
    }

    rec.snapshot.status = incoming;
    if let Some(d) = detail {
        rec.snapshot.detail = Some(d);
    }
    if clamped_progress.is_some() {
        rec.snapshot.progress = clamped_progress;
    } else if matches!(
        incoming,
        BuddyStatus::Idle | BuddyStatus::Done | BuddyStatus::Failed
    ) {
        rec.snapshot.progress = None;
    }
    if target.is_some() {
        rec.snapshot.target = target;
        sync_tracked_pid(rec, now_ms);
    }
    rec.snapshot.updated_at_ms = now_ms;
    rec.decay_at_ms = match incoming {
        BuddyStatus::Done => Some(now_ms.saturating_add(config.done_decay_ms)),
        BuddyStatus::Failed => Some(now_ms.saturating_add(config.failed_decay_ms)),
        _ => None,
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    use dcc_buddy_protocol::{InteractionKind, ScreenPoint};

    #[test]
    fn enforces_7_status_priority_and_completion_rules() {
        let mut r = BuddyReducer::default();
        r.apply_event(
            BuddyEvent::SessionStart {
                session: "s1".into(),
                role: BuddyRole::Lead,
                parent: None,
                label: "Lead".into(),
                dcc_type: None,
                target: None,
            },
            100,
        );

        // Busy (3) outranks Search (2), and Search cannot overwrite Busy
        r.apply_event(
            BuddyEvent::Status {
                session: "s1".into(),
                status: BuddyStatus::Busy,
                detail: Some("running".into()),
                progress: Some(1.5), // clamped to 1.0
                target: None,
            },
            110,
        );
        r.apply_event(
            BuddyEvent::Status {
                session: "s1".into(),
                status: BuddyStatus::Search,
                detail: Some("lower priority".into()),
                progress: None,
                target: None,
            },
            120,
        );
        let snap = r.snapshot(120, None);
        assert_eq!(snap.sessions[0].status, BuddyStatus::Busy);
        assert_eq!(snap.sessions[0].progress, Some(1.0));
        assert_eq!(snap.sessions[0].detail.as_deref(), Some("running"));

        // Idle never overwrites active Busy
        r.apply_event(
            BuddyEvent::Status {
                session: "s1".into(),
                status: BuddyStatus::Idle,
                detail: None,
                progress: None,
                target: None,
            },
            130,
        );
        assert_eq!(r.snapshot(130, None).sessions[0].status, BuddyStatus::Busy);

        // Capture (4) and Connecting (5) and Failed (6) supersede lower priorities
        r.apply_event(
            BuddyEvent::Status {
                session: "s1".into(),
                status: BuddyStatus::Capture,
                detail: None,
                progress: None,
                target: None,
            },
            140,
        );
        assert_eq!(
            r.snapshot(140, None).sessions[0].status,
            BuddyStatus::Capture
        );

        r.apply_event(
            BuddyEvent::Status {
                session: "s1".into(),
                status: BuddyStatus::Connecting,
                detail: None,
                progress: None,
                target: None,
            },
            150,
        );
        assert_eq!(
            r.snapshot(150, None).sessions[0].status,
            BuddyStatus::Connecting
        );

        // Done resolves Connecting
        r.apply_event(
            BuddyEvent::Status {
                session: "s1".into(),
                status: BuddyStatus::Done,
                detail: Some("ok".into()),
                progress: None,
                target: None,
            },
            160,
        );
        assert_eq!(r.snapshot(160, None).sessions[0].status, BuddyStatus::Done);

        // Failed supersedes Done and cannot be overwritten by Done
        r.apply_event(
            BuddyEvent::Status {
                session: "s1".into(),
                status: BuddyStatus::Failed,
                detail: Some("err".into()),
                progress: None,
                target: None,
            },
            170,
        );
        r.apply_event(
            BuddyEvent::Status {
                session: "s1".into(),
                status: BuddyStatus::Done,
                detail: None,
                progress: None,
                target: None,
            },
            180,
        );
        assert_eq!(
            r.snapshot(180, None).sessions[0].status,
            BuddyStatus::Failed
        );

        // New active retry (Search/Busy) supersedes Failed
        r.apply_event(
            BuddyEvent::Status {
                session: "s1".into(),
                status: BuddyStatus::Search,
                detail: Some("retry".into()),
                progress: None,
                target: None,
            },
            190,
        );
        assert_eq!(
            r.snapshot(190, None).sessions[0].status,
            BuddyStatus::Search
        );
    }

    #[test]
    fn done_decays_at_2400ms_and_failed_at_6000ms() {
        let mut r = BuddyReducer::default();
        r.apply_event(
            BuddyEvent::Status {
                session: "s1".into(),
                status: BuddyStatus::Done,
                detail: None,
                progress: None,
                target: None,
            },
            1_000,
        );
        assert!(!r.tick(3_399));
        assert_eq!(
            r.snapshot(3_399, None).sessions[0].status,
            BuddyStatus::Done
        );
        assert!(r.tick(3_400));
        assert_eq!(
            r.snapshot(3_400, None).sessions[0].status,
            BuddyStatus::Idle
        );

        r.apply_event(
            BuddyEvent::Status {
                session: "s1".into(),
                status: BuddyStatus::Failed,
                detail: None,
                progress: None,
                target: None,
            },
            5_000,
        );
        assert!(!r.tick(10_999));
        assert_eq!(
            r.snapshot(10_999, None).sessions[0].status,
            BuddyStatus::Failed
        );
        assert!(r.tick(11_000));
        assert_eq!(
            r.snapshot(11_000, None).sessions[0].status,
            BuddyStatus::Idle
        );
    }

    #[test]
    fn enforces_220ms_spawn_stagger_and_preserves_queued_updates() {
        let mut r = BuddyReducer::default();
        for (idx, id) in ["a", "b", "c"].iter().enumerate() {
            r.apply_event(
                BuddyEvent::SessionStart {
                    session: (*id).into(),
                    role: if idx == 0 {
                        BuddyRole::Lead
                    } else {
                        BuddyRole::Rig
                    },
                    parent: None,
                    label: (*id).into(),
                    dcc_type: None,
                    target: None,
                },
                1_000 + idx as u64 * 10,
            );
        }
        // Update queued session "b" while it is still waiting for stagger
        r.apply_event(
            BuddyEvent::Status {
                session: "b".into(),
                status: BuddyStatus::Busy,
                detail: Some("queued work".into()),
                progress: Some(0.4),
                target: None,
            },
            1_030,
        );

        assert_eq!(r.snapshot(1_030, None).sessions.len(), 1);
        assert!(!r.tick(1_219));
        assert_eq!(r.snapshot(1_219, None).sessions.len(), 1);

        // At 1000 + 220 = 1220, "b" releases with its preserved Busy status
        assert!(r.tick(1_220));
        let snap = r.snapshot(1_220, None);
        assert_eq!(snap.sessions.len(), 2);
        let b = snap.sessions.iter().find(|s| s.session == "b").unwrap();
        assert_eq!(b.status, BuddyStatus::Busy);
        assert_eq!(b.role, BuddyRole::Rig);
        assert_eq!(b.detail.as_deref(), Some("queued work"));

        // At 1220 + 220 = 1440, "c" releases
        assert!(r.tick(1_440));
        assert_eq!(r.snapshot(1_440, None).sessions.len(), 3);
    }

    #[test]
    fn yield_ttl_and_stuck_interaction_expire_deterministically() {
        let mut r = BuddyReducer::default();
        r.apply_event(
            BuddyEvent::SessionStart {
                session: "anim-1".into(),
                role: BuddyRole::Anim,
                parent: None,
                label: "Anim".into(),
                dcc_type: None,
                target: None,
            },
            100,
        );
        assert_eq!(r.role_for_session("anim-1"), BuddyRole::Anim);

        r.apply_event(
            BuddyEvent::Interaction {
                session: "anim-1".into(),
                kind: InteractionKind::Drag {
                    from: ScreenPoint { x: 1.0, y: 2.0 },
                    to: ScreenPoint { x: 3.0, y: 4.0 },
                },
                target: TargetRef::default(),
                phase: InteractionPhase::Begin,
            },
            200,
        );
        assert!(
            r.snapshot(200, None).sessions[0]
                .active_interaction
                .is_some()
        );
        assert!(r.tick(5_200));
        assert!(
            r.snapshot(5_200, None).sessions[0]
                .active_interaction
                .is_none()
        );

        r.request_yield(
            &YieldOverlayRequest {
                hwnd: Some(99),
                token: 7,
                ttl_ms: 500,
                timeout_ms: Some(25),
            },
            6_000,
        );
        assert!(r.is_yielded());
        assert!(!r.tick(6_499));
        assert!(r.is_yielded());
        assert!(r.tick(6_500));
        assert!(!r.is_yielded());
    }

    #[test]
    fn active_workflow_transitions_connecting_and_capture_to_busy_and_aggregates_priority() {
        let mut r = BuddyReducer::default();
        r.apply_event(
            BuddyEvent::Status {
                session: "houdini-1".into(),
                status: BuddyStatus::Capture,
                detail: Some("Viewport observe".into()),
                progress: None,
                target: None,
            },
            100,
        );
        assert_eq!(r.snapshot(100, None).aggregate_status, BuddyStatus::Capture);

        // Capture (4) -> Busy (3) within the same session must succeed!
        r.apply_event(
            BuddyEvent::Status {
                session: "houdini-1".into(),
                status: BuddyStatus::Busy,
                detail: Some("Post-capture VEX cook".into()),
                progress: Some(0.75),
                target: None,
            },
            150,
        );
        let snap = r.snapshot(150, None);
        assert_eq!(snap.sessions[0].status, BuddyStatus::Busy);
        assert_eq!(
            snap.sessions[0].detail.as_deref(),
            Some("Post-capture VEX cook")
        );
        assert_eq!(snap.sessions[0].progress, Some(0.75));
        assert_eq!(snap.aggregate_status, BuddyStatus::Busy);

        // Second session in Connecting (5) promotes cross-session aggregate_status to Connecting (5),
        // then transitioning maya-1 Connecting (5) -> Search (2) returns aggregate_status to Busy (3)!
        r.apply_event(
            BuddyEvent::Status {
                session: "maya-1".into(),
                status: BuddyStatus::Connecting,
                detail: Some("Handshaking".into()),
                progress: None,
                target: None,
            },
            500,
        );
        assert_eq!(
            r.snapshot(500, None).aggregate_status,
            BuddyStatus::Connecting
        );

        r.apply_event(
            BuddyEvent::Status {
                session: "maya-1".into(),
                status: BuddyStatus::Search,
                detail: Some("Inspecting rig".into()),
                progress: None,
                target: None,
            },
            550,
        );
        let snap2 = r.snapshot(550, None);
        assert_eq!(snap2.aggregate_status, BuddyStatus::Busy);
        let maya = snap2
            .sessions
            .iter()
            .find(|s| s.session == "maya-1")
            .unwrap();
        assert_eq!(maya.status, BuddyStatus::Search);
    }

    #[test]
    fn done_decay_and_active_status_ttl_cleanly_reset_session_to_original_idle_state() {
        let mut r = BuddyReducer::default();
        r.apply_event(
            BuddyEvent::SessionStart {
                session: "lead-1".into(),
                role: BuddyRole::Lead,
                parent: None,
                label: "Maya".into(),
                dcc_type: Some("maya".into()),
                target: None,
            },
            100,
        );
        r.apply_event(
            BuddyEvent::Orav {
                session: "lead-1".into(),
                phase: dcc_buddy_protocol::OravPhase::Verify,
                ok: Some(true),
                detail: Some("Verified mesh".into()),
                target: None,
            },
            120,
        );
        r.apply_event(
            BuddyEvent::Status {
                session: "lead-1".into(),
                status: BuddyStatus::Done,
                detail: Some("Completed".into()),
                progress: Some(1.0),
                target: None,
            },
            130,
        );
        assert!(r.tick(130 + DEFAULT_DONE_DECAY_MS));
        let s = &r.snapshot(130 + DEFAULT_DONE_DECAY_MS, None).sessions[0];
        assert_eq!(s.status, BuddyStatus::Idle);
        assert_eq!(s.detail, None);
        assert_eq!(s.progress, None);
        assert_eq!(s.orav_phase, None);
        assert_eq!(s.orav_ok, None);

        // Stuck Busy without terminal event resets after DEFAULT_ACTIVE_STATUS_TTL_MS
        r.apply_event(
            BuddyEvent::Status {
                session: "lead-1".into(),
                status: BuddyStatus::Busy,
                detail: Some("Long orphan op".into()),
                progress: Some(0.4),
                target: None,
            },
            5_000,
        );
        assert!(r.tick(5_000 + DEFAULT_ACTIVE_STATUS_TTL_MS));
        let s2 = &r
            .snapshot(5_000 + DEFAULT_ACTIVE_STATUS_TTL_MS, None)
            .sessions[0];
        assert_eq!(s2.status, BuddyStatus::Idle);
        assert_eq!(s2.detail, None);
        assert_eq!(s2.progress, None);
    }
}
