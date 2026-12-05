//! Standalone cross-platform visual AI companion daemon & CLI (`dcc-buddy-daemon` / `dcc-buddy`).

pub mod http;
pub mod ipc;
pub mod reducer;
pub mod renderer;

use std::io::{self, BufRead, Write};
use std::sync::Arc;
use std::time::Duration;

use dcc_buddy_client::BuddyClient;
use dcc_buddy_protocol::{
    BuddyCommand, BuddyEvent, BuddyRole, BuddyStatus, DEFAULT_ENDPOINT, DEFAULT_HTTP_ADDR,
    ENV_DISABLE, ENV_HEADLESS, ENV_HTTP_ADDR, PROTOCOL_VERSION, resolve_endpoint,
};
use serde_json::json;
use tokio::sync::watch;

use crate::http::{DiscoveryFileGuard, bind_http, discovery_path_for_endpoint, serve_http};
use crate::ipc::{
    DAEMON_VERSION, DaemonCore, LockAcquisition, acquire_or_adopt, serve_ipc,
    try_acquire_guardian_lock,
};
use crate::renderer::{HeadlessRenderer, NativeOverlayRenderer, OverlayRenderer};

#[derive(Debug, Clone, PartialEq)]
pub struct DaemonOptions {
    pub endpoint: String,
    pub http_addr: String,
    pub stdio: bool,
    pub headless: bool,
    pub capture_visible: bool,
    pub guardian: bool,
    pub skin: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct EnsureOptions {
    pub endpoint: String,
    pub http_addr: String,
    pub skin: Option<String>,
    pub capture_visible: bool,
    pub guardian: bool,
    pub json: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct StatusOptions {
    pub endpoint: String,
    pub http_addr: Option<String>,
    pub json: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct EmitOptions {
    pub endpoint: String,
    pub raw_json: Option<String>,
    pub status: Option<BuddyStatus>,
    pub session: Option<String>,
    pub role: BuddyRole,
    pub detail: Option<String>,
    pub progress: Option<f32>,
    pub label: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum CliCommand {
    Version,
    Help,
    Manifest,
    Daemon(DaemonOptions),
    Ensure(EnsureOptions),
    Status(StatusOptions),
    Emit(EmitOptions),
}

pub fn default_http_addr() -> String {
    std::env::var(ENV_HTTP_ADDR)
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_HTTP_ADDR.to_owned())
}

fn env_flag_truthy(name: &str) -> bool {
    std::env::var(name)
        .map(|v| {
            let t = v.trim();
            t == "1" || t.eq_ignore_ascii_case("true") || t.eq_ignore_ascii_case("yes")
        })
        .unwrap_or(false)
}

/// Pure, testable decision helper for whether `dcc-buddy-daemon` should bypass
/// native GUI window/layer initialization and use [`HeadlessRenderer`].
pub fn detect_headless_environment(
    explicit_headless: bool,
    env_headless: bool,
    env_disable: bool,
    has_unix_display: bool,
    is_windows_session_zero: bool,
) -> bool {
    if explicit_headless || env_headless || env_disable || is_windows_session_zero {
        return true;
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if !has_unix_display {
            return true;
        }
    }
    let _ = has_unix_display;
    false
}

/// Determines at runtime whether `dcc-buddy-daemon` must run in zero-GUI
/// [`HeadlessRenderer`] mode (e.g. `--headless`, `DCC_BUDDY_HEADLESS=1`,
/// headless Linux Docker/CI without `DISPLAY`/`WAYLAND_DISPLAY`, or Windows
/// non-interactive Session 0 services).
pub fn should_use_headless_renderer(explicit_headless: bool) -> bool {
    let env_headless = env_flag_truthy(ENV_HEADLESS);
    let env_disable = env_flag_truthy(ENV_DISABLE);
    let has_unix_display = std::env::var("DISPLAY")
        .map(|v| !v.trim().is_empty())
        .unwrap_or(false)
        || std::env::var("WAYLAND_DISPLAY")
            .map(|v| !v.trim().is_empty())
            .unwrap_or(false);

    #[cfg(windows)]
    let is_windows_session_zero = {
        unsafe extern "system" {
            fn ProcessIdToSessionId(dwProcessId: u32, pSessionId: *mut u32) -> i32;
        }
        let mut session_id = u32::MAX;
        let ok = unsafe { ProcessIdToSessionId(std::process::id(), &mut session_id) != 0 };
        ok && session_id == 0
    };
    #[cfg(not(windows))]
    let is_windows_session_zero = false;

    detect_headless_environment(
        explicit_headless,
        env_headless,
        env_disable,
        has_unix_display,
        is_windows_session_zero,
    )
}

pub fn parse_cli_args<I: IntoIterator<Item = String>>(
    args: I,
    default_to_daemon: bool,
) -> Result<CliCommand, String> {
    let raw: Vec<String> = args.into_iter().skip(1).collect();
    if raw.is_empty() {
        if default_to_daemon {
            return Ok(CliCommand::Daemon(DaemonOptions {
                endpoint: resolve_endpoint(),
                http_addr: default_http_addr(),
                stdio: false,
                headless: false,
                capture_visible: env_flag_truthy("DCC_BUDDY_CAPTURE_VISIBLE"),
                guardian: env_flag_truthy("DCC_BUDDY_GUARDIAN"),
                skin: None,
            }));
        }
        return Ok(CliCommand::Help);
    }

    let first = raw[0].as_str();
    let (subcmd, rest) = match first {
        "-V" | "--version" => return Ok(CliCommand::Version),
        "-h" | "--help" | "help" => return Ok(CliCommand::Help),
        "manifest" => return Ok(CliCommand::Manifest),
        "daemon" | "ensure" | "status" | "emit" => (first, &raw[1..]),
        _ if default_to_daemon => ("daemon", &raw[..]),
        other => return Err(format!("unknown subcommand or flag: {other}")),
    };

    match subcmd {
        "daemon" => parse_daemon_opts(rest),
        "ensure" => parse_ensure_opts(rest),
        "status" => parse_status_opts(rest),
        "emit" => parse_emit_opts(rest),
        _ => unreachable!(),
    }
}

fn take_opt_val(iter: &mut std::slice::Iter<'_, String>, flag: &str) -> Result<String, String> {
    iter.next()
        .cloned()
        .ok_or_else(|| format!("missing value for {flag}"))
}

fn parse_daemon_opts(args: &[String]) -> Result<CliCommand, String> {
    let mut opts = DaemonOptions {
        endpoint: resolve_endpoint(),
        http_addr: default_http_addr(),
        stdio: false,
        headless: false,
        capture_visible: env_flag_truthy("DCC_BUDDY_CAPTURE_VISIBLE"),
        guardian: env_flag_truthy("DCC_BUDDY_GUARDIAN"),
        skin: None,
    };
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "-V" | "--version" => return Ok(CliCommand::Version),
            "-h" | "--help" => return Ok(CliCommand::Help),
            "--stdio" => opts.stdio = true,
            "--headless" => opts.headless = true,
            "--capture-visible" => opts.capture_visible = true,
            "--guardian" => opts.guardian = true,
            "--no-guardian" => opts.guardian = false,
            "--endpoint" => opts.endpoint = take_opt_val(&mut iter, "--endpoint")?,
            "--http-addr" => opts.http_addr = take_opt_val(&mut iter, "--http-addr")?,
            "--skin" => opts.skin = Some(take_opt_val(&mut iter, "--skin")?),
            other => {
                if let Some(v) = other.strip_prefix("--endpoint=") {
                    opts.endpoint = v.to_owned();
                } else if let Some(v) = other.strip_prefix("--http-addr=") {
                    opts.http_addr = v.to_owned();
                } else if let Some(v) = other.strip_prefix("--skin=") {
                    opts.skin = Some(v.to_owned());
                } else {
                    return Err(format!("unknown argument for daemon: {other}"));
                }
            }
        }
    }
    Ok(CliCommand::Daemon(opts))
}

fn parse_ensure_opts(args: &[String]) -> Result<CliCommand, String> {
    let mut opts = EnsureOptions {
        endpoint: resolve_endpoint(),
        http_addr: default_http_addr(),
        skin: None,
        capture_visible: env_flag_truthy("DCC_BUDDY_CAPTURE_VISIBLE"),
        guardian: true,
        json: false,
    };
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "-h" | "--help" => return Ok(CliCommand::Help),
            "--json" => opts.json = true,
            "--capture-visible" => opts.capture_visible = true,
            "--guardian" => opts.guardian = true,
            "--no-guardian" => opts.guardian = false,
            "--endpoint" => opts.endpoint = take_opt_val(&mut iter, "--endpoint")?,
            "--http-addr" => opts.http_addr = take_opt_val(&mut iter, "--http-addr")?,
            "--skin" => opts.skin = Some(take_opt_val(&mut iter, "--skin")?),
            other => {
                if let Some(v) = other.strip_prefix("--endpoint=") {
                    opts.endpoint = v.to_owned();
                } else if let Some(v) = other.strip_prefix("--http-addr=") {
                    opts.http_addr = v.to_owned();
                } else if let Some(v) = other.strip_prefix("--skin=") {
                    opts.skin = Some(v.to_owned());
                } else {
                    return Err(format!("unknown argument for ensure: {other}"));
                }
            }
        }
    }
    Ok(CliCommand::Ensure(opts))
}

fn parse_status_opts(args: &[String]) -> Result<CliCommand, String> {
    let mut opts = StatusOptions {
        endpoint: resolve_endpoint(),
        http_addr: None,
        json: false,
    };
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "-h" | "--help" => return Ok(CliCommand::Help),
            "--json" => opts.json = true,
            "--endpoint" => opts.endpoint = take_opt_val(&mut iter, "--endpoint")?,
            "--http-addr" => opts.http_addr = Some(take_opt_val(&mut iter, "--http-addr")?),
            other => {
                if let Some(v) = other.strip_prefix("--endpoint=") {
                    opts.endpoint = v.to_owned();
                } else if let Some(v) = other.strip_prefix("--http-addr=") {
                    opts.http_addr = Some(v.to_owned());
                } else {
                    return Err(format!("unknown argument for status: {other}"));
                }
            }
        }
    }
    Ok(CliCommand::Status(opts))
}

fn parse_emit_opts(args: &[String]) -> Result<CliCommand, String> {
    let mut opts = EmitOptions {
        endpoint: resolve_endpoint(),
        raw_json: None,
        status: None,
        session: None,
        role: BuddyRole::Lead,
        detail: None,
        progress: None,
        label: None,
    };
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "-h" | "--help" => return Ok(CliCommand::Help),
            "--endpoint" => opts.endpoint = take_opt_val(&mut iter, "--endpoint")?,
            "--json" => opts.raw_json = Some(take_opt_val(&mut iter, "--json")?),
            "--status" => {
                let val = take_opt_val(&mut iter, "--status")?;
                opts.status = Some(val.parse::<BuddyStatus>()?);
            }
            "--session" => opts.session = Some(take_opt_val(&mut iter, "--session")?),
            "--role" => {
                let val = take_opt_val(&mut iter, "--role")?;
                opts.role = val.parse::<BuddyRole>()?;
            }
            "--detail" => opts.detail = Some(take_opt_val(&mut iter, "--detail")?),
            "--progress" => {
                let val = take_opt_val(&mut iter, "--progress")?;
                let p = val
                    .parse::<f32>()
                    .map_err(|_| format!("invalid --progress float: {val}"))?;
                opts.progress = Some(p.clamp(0.0, 1.0));
            }
            "--label" => opts.label = Some(take_opt_val(&mut iter, "--label")?),
            other => {
                if let Some(v) = other.strip_prefix("--endpoint=") {
                    opts.endpoint = v.to_owned();
                } else if let Some(v) = other.strip_prefix("--json=") {
                    opts.raw_json = Some(v.to_owned());
                } else if let Some(v) = other.strip_prefix("--status=") {
                    opts.status = Some(v.parse::<BuddyStatus>()?);
                } else if let Some(v) = other.strip_prefix("--session=") {
                    opts.session = Some(v.to_owned());
                } else if let Some(v) = other.strip_prefix("--role=") {
                    opts.role = v.parse::<BuddyRole>()?;
                } else if let Some(v) = other.strip_prefix("--detail=") {
                    opts.detail = Some(v.to_owned());
                } else if let Some(v) = other.strip_prefix("--progress=") {
                    let p = v
                        .parse::<f32>()
                        .map_err(|_| format!("invalid --progress float: {v}"))?;
                    opts.progress = Some(p.clamp(0.0, 1.0));
                } else if let Some(v) = other.strip_prefix("--label=") {
                    opts.label = Some(v.to_owned());
                } else {
                    return Err(format!("unknown argument for emit: {other}"));
                }
            }
        }
    }
    if opts.raw_json.is_none() && (opts.status.is_none() || opts.session.is_none()) {
        return Err(
            "emit requires either --json <FRAME> or --status <STATUS> --session <ID>".into(),
        );
    }
    Ok(CliCommand::Emit(opts))
}

pub fn manifest_json() -> serde_json::Value {
    json!({
        "schema_version": 1,
        "name": "dcc-buddy",
        "version": DAEMON_VERSION,
        "protocol_version": PROTOCOL_VERSION,
        "daemon": {
            "binary": "dcc-buddy-daemon",
            "default_endpoint": DEFAULT_ENDPOINT,
        }
    })
}

pub fn run_cli(bin_name: &str, default_to_daemon: bool) -> i32 {
    let cmd = match parse_cli_args(std::env::args(), default_to_daemon) {
        Ok(c) => c,
        Err(err) => {
            eprintln!("error: {err}");
            return 2;
        }
    };

    match cmd {
        CliCommand::Version => {
            println!("{bin_name} {DAEMON_VERSION}");
            0
        }
        CliCommand::Help => {
            print_help(bin_name);
            0
        }
        CliCommand::Manifest => {
            let pretty =
                serde_json::to_string_pretty(&manifest_json()).unwrap_or_else(|_| "{}".into());
            println!("{pretty}");
            0
        }
        CliCommand::Status(opts) => run_status(opts),
        CliCommand::Ensure(opts) => run_ensure(opts),
        CliCommand::Emit(opts) => run_emit(opts),
        CliCommand::Daemon(opts) => {
            if opts.stdio {
                let renderer: Arc<dyn OverlayRenderer> =
                    if should_use_headless_renderer(opts.headless) {
                        Arc::new(HeadlessRenderer::new())
                    } else {
                        Arc::new(NativeOverlayRenderer::with_options(
                            opts.skin.as_deref(),
                            opts.capture_visible,
                        ))
                    };
                if let Err(err) = run_stdio_loop(DaemonCore::new(renderer)) {
                    eprintln!("{bin_name}: stdio loop error: {err}");
                    return 1;
                }
                return 0;
            }
            if opts.guardian {
                return run_guardian_supervisor(opts, bin_name);
            }
            run_daemon(opts, bin_name)
        }
    }
}

fn print_help(bin_name: &str) {
    println!(
        "{bin_name} {DAEMON_VERSION}\n\n\
        USAGE:\n    \
        {bin_name} daemon [--endpoint <PATH>] [--http-addr <ADDR>] [--stdio] [--headless] [--capture-visible] [--guardian] [--skin <SPEC>]\n    \
        {bin_name} ensure [--endpoint <PATH>] [--http-addr <ADDR>] [--capture-visible] [--no-guardian] [--skin <SPEC>] [--json]\n    \
        {bin_name} status [--endpoint <PATH>] [--http-addr <ADDR>] [--json]\n    \
        {bin_name} emit [--endpoint <PATH>] (--json <FRAME> | --status <STATUS> --session <ID> [--role <ROLE>] [--detail <TEXT>] [--progress <0..1>] [--label <LABEL>])\n    \
        {bin_name} manifest\n    \
        {bin_name} --version"
    );
}

fn run_stdio_loop(core: Arc<DaemonCore>) -> io::Result<()> {
    let stdin = io::stdin();
    let mut stdout = io::stdout();
    for line in stdin.lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        match core.handle_jsonl(&line) {
            Ok(Some(resp)) => {
                stdout.write_all(resp.as_bytes())?;
                stdout.flush()?;
            }
            Ok(None) => {}
            Err(err) => {
                eprintln!("dcc-buddy-daemon: invalid frame: {err}");
            }
        }
    }
    Ok(())
}

fn run_status(opts: StatusOptions) -> i32 {
    let client = BuddyClient::try_connect_to(&opts.endpoint);
    if !client.is_connected() {
        if opts.json {
            let out = json!({
                "running": false,
                "endpoint": opts.endpoint,
                "protocol_version": PROTOCOL_VERSION,
                "version": DAEMON_VERSION,
            });
            println!("{}", serde_json::to_string_pretty(&out).unwrap());
        } else {
            println!(
                "dcc-buddy-daemon: not running (endpoint: {})",
                opts.endpoint
            );
        }
        return 1;
    }

    let pong = client.ping_default();
    let snapshot = client.query_default(None);

    if opts.json {
        let out = json!({
            "running": pong.is_some(),
            "endpoint": opts.endpoint,
            "protocol_version": pong.as_ref().map_or(PROTOCOL_VERSION, |p| p.protocol_version),
            "version": pong.as_ref().map_or(DAEMON_VERSION, |p| p.version.as_str()),
            "pid": pong.as_ref().map(|p| p.pid),
            "http_addr": pong.as_ref().and_then(|p| p.http_addr.clone()).or(opts.http_addr),
            "snapshot": snapshot,
        });
        println!("{}", serde_json::to_string_pretty(&out).unwrap());
    } else {
        match (pong, snapshot) {
            (Some(p), Some(s)) => {
                println!(
                    "dcc-buddy-daemon v{} (protocol v{}, pid {}, endpoint {}, http {:?}): {} active session(s), seq={}",
                    p.version,
                    p.protocol_version,
                    p.pid,
                    opts.endpoint,
                    p.http_addr,
                    s.sessions.len(),
                    s.seq
                );
            }
            (Some(p), None) => {
                println!(
                    "dcc-buddy-daemon v{} (protocol v{}, pid {}, endpoint {})",
                    p.version, p.protocol_version, p.pid, opts.endpoint
                );
            }
            _ => {
                println!("dcc-buddy-daemon: unreachable at {}", opts.endpoint);
                return 1;
            }
        }
    }
    0
}

fn run_emit(opts: EmitOptions) -> i32 {
    let events: Vec<BuddyEvent> = if let Some(ref raw) = opts.raw_json {
        if let Ok(cmd) = BuddyCommand::from_jsonl(raw) {
            match cmd {
                BuddyCommand::Emit { event, .. } => vec![event],
                _ => {
                    eprintln!("error: --json must describe a BuddyEvent or Emit command");
                    return 2;
                }
            }
        } else if let Ok(ev) = serde_json::from_str::<BuddyEvent>(raw) {
            vec![ev]
        } else {
            eprintln!("error: invalid --json BuddyEvent payload");
            return 2;
        }
    } else {
        let session = opts.session.clone().unwrap();
        let status = opts.status.unwrap();
        let mut out = Vec::new();
        if let Some(label) = opts.label.clone() {
            out.push(BuddyEvent::SessionStart {
                session: session.clone(),
                role: opts.role,
                parent: None,
                label,
                dcc_type: None,
                target: None,
            });
        }
        out.push(BuddyEvent::Status {
            session,
            status,
            detail: opts.detail,
            progress: opts.progress,
            target: None,
        });
        out
    };

    let client = BuddyClient::try_connect_to(&opts.endpoint);
    if !client.is_connected() {
        return 0; // RFC-0002 zero-cost no-op when daemon is absent
    }
    for ev in events {
        let _ = client.emit_sync(ev, Duration::from_millis(200));
    }
    0
}

fn configure_detached_no_window(cmd: &mut std::process::Command) {
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        unsafe extern "system" {
            fn GetStdHandle(nStdHandle: u32) -> *mut core::ffi::c_void;
            fn SetHandleInformation(
                hObject: *mut core::ffi::c_void,
                dwMask: u32,
                dwFlags: u32,
            ) -> i32;
        }
        const STD_INPUT_HANDLE: u32 = -10i32 as u32;
        const STD_OUTPUT_HANDLE: u32 = -11i32 as u32;
        const STD_ERROR_HANDLE: u32 = -12i32 as u32;
        const HANDLE_FLAG_INHERIT: u32 = 0x0000_0001;
        // Clear HANDLE_FLAG_INHERIT on our own stdio handles before CreateProcessW so
        // callers capturing `dcc-buddy ensure --json` via pipes never block on EOF!
        unsafe {
            for kind in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
                let h = GetStdHandle(kind);
                if !h.is_null() && h != (-1isize as *mut core::ffi::c_void) {
                    let _ = SetHandleInformation(h, HANDLE_FLAG_INHERIT, 0);
                }
            }
        }
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
}

fn resolve_daemon_binary_path() -> std::path::PathBuf {
    if let Ok(explicit) = std::env::var("DCC_BUDDY_DAEMON_BIN") {
        let p = std::path::PathBuf::from(explicit.trim());
        if p.exists() {
            return p;
        }
    }
    let bin_name = if cfg!(windows) {
        "dcc-buddy-daemon.exe"
    } else {
        "dcc-buddy-daemon"
    };
    if let Ok(exe) = std::env::current_exe() {
        if exe
            .file_stem()
            .and_then(|s| s.to_str())
            .is_some_and(|s| s.eq_ignore_ascii_case("dcc-buddy-daemon"))
        {
            return exe;
        }
        if let Some(dir) = exe.parent() {
            let sibling = dir.join(bin_name);
            if sibling.exists() {
                return sibling;
            }
        }
    }
    std::path::PathBuf::from(bin_name)
}

fn run_ensure(opts: EnsureOptions) -> i32 {
    if should_use_headless_renderer(false) {
        if opts.json {
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "running": false,
                    "skipped_headless": true,
                    "endpoint": opts.endpoint,
                }))
                .unwrap()
            );
        }
        return 0;
    }

    let existing = BuddyClient::try_connect_to(&opts.endpoint);
    if existing.is_connected()
        && let Some(pong) = existing.ping_default()
    {
        if opts.json {
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "running": true,
                    "adopted": true,
                    "pid": pong.pid,
                    "version": pong.version,
                    "http_addr": pong.http_addr,
                    "endpoint": opts.endpoint,
                }))
                .unwrap()
            );
        }
        return 0;
    }

    let daemon_bin = resolve_daemon_binary_path();
    let mut cmd = std::process::Command::new(&daemon_bin);
    cmd.arg("daemon")
        .arg("--endpoint")
        .arg(&opts.endpoint)
        .arg("--http-addr")
        .arg(&opts.http_addr);
    if opts.guardian {
        cmd.arg("--guardian");
    }
    if opts.capture_visible {
        cmd.arg("--capture-visible");
    }
    if let Some(ref skin) = opts.skin {
        cmd.arg("--skin").arg(skin);
    }
    configure_detached_no_window(&mut cmd);

    if let Err(err) = cmd.spawn() {
        if opts.json {
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "running": false,
                    "error": err.to_string(),
                    "endpoint": opts.endpoint,
                }))
                .unwrap()
            );
        } else {
            eprintln!("dcc-buddy ensure: failed to spawn {}: {err}", daemon_bin.display());
        }
        return 1;
    }

    let deadline = std::time::Instant::now() + Duration::from_millis(2_000);
    while std::time::Instant::now() < deadline {
        let probe = BuddyClient::try_connect_to(&opts.endpoint);
        if probe.is_connected()
            && let Some(pong) = probe.ping(Duration::from_millis(120))
        {
            if opts.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "running": true,
                        "adopted": false,
                        "pid": pong.pid,
                        "version": pong.version,
                        "http_addr": pong.http_addr,
                        "endpoint": opts.endpoint,
                    }))
                    .unwrap()
                );
            }
            return 0;
        }
        std::thread::sleep(Duration::from_millis(40));
    }

    if opts.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "running": false,
                "error": "timed out waiting for daemon ping",
                "endpoint": opts.endpoint,
            }))
            .unwrap()
        );
    }
    1
}

/// Guardian watchdog supervisor (`--guardian`): keeps `dcc-buddy-daemon` alive
/// with periodic `Ping` health checks, exponential restart backoff, and a
/// crash-loop circuit breaker (stops after 5 rapid failures within 60 seconds).
fn run_guardian_supervisor(opts: DaemonOptions, bin_name: &str) -> i32 {
    const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(2);
    const MAX_MISSED_PINGS: u32 = 3;
    const CIRCUIT_BREAKER_WINDOW: Duration = Duration::from_secs(60);
    const CIRCUIT_BREAKER_MAX_CRASHES: usize = 5;

    let Some(_guardian_lock) = try_acquire_guardian_lock(&opts.endpoint) else {
        // Another guardian is already supervising this endpoint.
        return 0;
    };

    let daemon_bin = resolve_daemon_binary_path();
    let mut crash_timestamps: std::collections::VecDeque<std::time::Instant> =
        std::collections::VecDeque::new();
    let mut backoff_ms: u64 = 250;

    loop {
        if env_flag_truthy(dcc_buddy_protocol::ENV_DISABLE) {
            return 0;
        }

        // If an external daemon instance is already healthy on this endpoint, monitor it.
        let probe = BuddyClient::try_connect_to(&opts.endpoint);
        if probe.is_connected() && probe.ping(Duration::from_millis(200)).is_some() {
            std::thread::sleep(HEARTBEAT_INTERVAL);
            continue;
        }

        // Circuit breaker check before spawning a new worker
        let now = std::time::Instant::now();
        while let Some(&front) = crash_timestamps.front() {
            if now.saturating_duration_since(front) > CIRCUIT_BREAKER_WINDOW {
                crash_timestamps.pop_front();
            } else {
                break;
            }
        }
        if crash_timestamps.len() >= CIRCUIT_BREAKER_MAX_CRASHES {
            eprintln!(
                "{bin_name}: guardian circuit breaker tripped ({CIRCUIT_BREAKER_MAX_CRASHES} crashes in 60s); stopping supervisor"
            );
            return 1;
        }

        let mut cmd = std::process::Command::new(&daemon_bin);
        cmd.arg("daemon")
            .arg("--no-guardian")
            .arg("--endpoint")
            .arg(&opts.endpoint)
            .arg("--http-addr")
            .arg(&opts.http_addr);
        if opts.headless {
            cmd.arg("--headless");
        }
        if opts.capture_visible {
            cmd.arg("--capture-visible");
        }
        if let Some(ref skin) = opts.skin {
            cmd.arg("--skin").arg(skin);
        }
        configure_detached_no_window(&mut cmd);

        let started_at = std::time::Instant::now();
        let Ok(mut child) = cmd.spawn() else {
            crash_timestamps.push_back(std::time::Instant::now());
            std::thread::sleep(Duration::from_millis(backoff_ms));
            backoff_ms = (backoff_ms * 2).min(5_000);
            continue;
        };

        // Wait briefly for worker startup before heartbeat polling
        std::thread::sleep(Duration::from_millis(350));
        let mut missed_pings: u32 = 0;

        loop {
            if let Ok(Some(status)) = child.try_wait() {
                if status.success() {
                    return 0;
                }
                break;
            }

            let hc = BuddyClient::try_connect_to(&opts.endpoint);
            if hc.is_connected() && hc.ping(Duration::from_millis(250)).is_some() {
                missed_pings = 0;
                if started_at.elapsed() >= Duration::from_secs(15) {
                    backoff_ms = 250;
                }
            } else {
                missed_pings += 1;
                if missed_pings >= MAX_MISSED_PINGS {
                    let _ = child.kill();
                    let _ = child.wait();
                    break;
                }
            }
            std::thread::sleep(HEARTBEAT_INTERVAL);
        }

        crash_timestamps.push_back(std::time::Instant::now());
        std::thread::sleep(Duration::from_millis(backoff_ms));
        backoff_ms = (backoff_ms * 2).min(5_000);
    }
}

fn run_daemon(opts: DaemonOptions, bin_name: &str) -> i32 {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .try_init();

    let _lock_guard = match acquire_or_adopt(&opts.endpoint) {
        Ok(LockAcquisition::Acquired(guard)) => guard,
        Ok(LockAcquisition::Adopted(pong)) => {
            tracing::info!(
                "adopted existing dcc-buddy-daemon pid={} version={} http_addr={:?} at {}",
                pong.pid,
                pong.version,
                pong.http_addr,
                opts.endpoint
            );
            return 0;
        }
        Err(err) => {
            eprintln!("{bin_name}: failed to acquire daemon lock: {err}");
            return 1;
        }
    };

    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            eprintln!("{bin_name}: failed to initialize async runtime: {err}");
            return 1;
        }
    };

    let use_headless = should_use_headless_renderer(opts.headless);
    if use_headless && !opts.headless {
        tracing::info!(
            "headless environment detected (no interactive display); using HeadlessRenderer"
        );
    }
    let renderer: Arc<dyn OverlayRenderer> = if use_headless {
        Arc::new(HeadlessRenderer::new())
    } else {
        Arc::new(NativeOverlayRenderer::with_options(
            opts.skin.as_deref(),
            opts.capture_visible,
        ))
    };
    let core = DaemonCore::new(renderer);

    rt.block_on(async move {
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let (http_listener, local_addr) = match bind_http(&opts.http_addr).await {
            Ok(pair) => pair,
            Err(err) => {
                eprintln!(
                    "{bin_name}: failed to bind HTTP address {}: {err}",
                    opts.http_addr
                );
                return 1;
            }
        };
        core.set_http_addr(Some(local_addr.to_string()));

        let disc_path = discovery_path_for_endpoint(&opts.endpoint);
        let _disc_guard = match DiscoveryFileGuard::write_atomic(
            disc_path,
            &opts.endpoint,
            local_addr,
        ) {
            Ok(g) => Some(g),
            Err(err) => {
                tracing::warn!("failed to write discovery file: {err}");
                None
            }
        };

        tracing::info!(
            "dcc-buddy-daemon {DAEMON_VERSION} (protocol v{PROTOCOL_VERSION}) listening on ipc={} http={}",
            opts.endpoint,
            local_addr
        );

        let tick_core = Arc::clone(&core);
        let mut tick_shutdown = shutdown_rx.clone();
        let tick_task = tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_millis(50));
            loop {
                tokio::select! {
                    _ = interval.tick() => tick_core.tick_timers(),
                    _ = tick_shutdown.changed() => {
                        if *tick_shutdown.borrow() {
                            break;
                        }
                    }
                }
            }
        });

        let ipc_task = tokio::spawn(serve_ipc(
            opts.endpoint.clone(),
            Arc::clone(&core),
            shutdown_rx.clone(),
        ));
        let http_task = tokio::spawn(serve_http(
            http_listener,
            Arc::clone(&core),
            shutdown_rx.clone(),
        ));

        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                tracing::info!("received ctrl-c, shutting down");
            }
            res = ipc_task => {
                if let Ok(Err(err)) = res {
                    eprintln!("{bin_name}: IPC server error: {err}");
                }
            }
            res = http_task => {
                if let Ok(Err(err)) = res {
                    eprintln!("{bin_name}: HTTP server error: {err}");
                }
            }
        }

        let _ = shutdown_tx.send(true);
        let _ = tick_task.await;
        0
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use dcc_buddy_protocol::{DaemonSnapshot, PongAck, YieldOverlayAck, YieldOverlayRequest};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn cli_parses_daemon_status_emit_and_manifest() {
        assert_eq!(
            parse_cli_args(["dcc-buddy".into(), "manifest".into()], false).unwrap(),
            CliCommand::Manifest
        );
        assert_eq!(
            parse_cli_args(
                [
                    "dcc-buddy".into(),
                    "daemon".into(),
                    "--headless".into(),
                    "--http-addr".into(),
                    "127.0.0.1:0".into(),
                    "--skin".into(),
                    "voxy".into(),
                ],
                false
            )
            .unwrap(),
            CliCommand::Daemon(DaemonOptions {
                endpoint: resolve_endpoint(),
                http_addr: "127.0.0.1:0".into(),
                stdio: false,
                headless: true,
                capture_visible: false,
                guardian: false,
                skin: Some("voxy".into()),
            })
        );
        assert_eq!(
            parse_cli_args(
                [
                    "dcc-buddy".into(),
                    "emit".into(),
                    "--status".into(),
                    "busy".into(),
                    "--session".into(),
                    "rig-1".into(),
                    "--role".into(),
                    "rig".into(),
                    "--progress".into(),
                    "0.75".into(),
                    "--label".into(),
                    "Rig Agent".into(),
                ],
                false
            )
            .unwrap(),
            CliCommand::Emit(EmitOptions {
                endpoint: resolve_endpoint(),
                raw_json: None,
                status: Some(BuddyStatus::Busy),
                session: Some("rig-1".into()),
                role: BuddyRole::Rig,
                detail: None,
                progress: Some(0.75),
                label: Some("Rig Agent".into()),
            })
        );

        let m = manifest_json();
        assert_eq!(m["schema_version"], 1);
        assert_eq!(m["name"], "dcc-buddy");
        assert_eq!(m["protocol_version"], 2);
        assert_eq!(m["daemon"]["binary"], "dcc-buddy-daemon");
    }

    #[test]
    fn daemon_core_handles_v2_emit_yield_restore_query_and_ping() {
        let renderer = Arc::new(HeadlessRenderer::new());
        let core = DaemonCore::new(renderer.clone());
        core.set_http_addr(Some("127.0.0.1:9770".into()));

        let start = BuddyCommand::emit(BuddyEvent::SessionStart {
            session: "rig-1".into(),
            role: BuddyRole::Rig,
            parent: None,
            label: "Rig Helper".into(),
            dcc_type: Some("maya".into()),
            target: None,
        })
        .to_jsonl()
        .unwrap();
        assert_eq!(core.handle_jsonl(&start).unwrap(), None);

        let status = BuddyCommand::emit(BuddyEvent::Status {
            session: "rig-1".into(),
            status: BuddyStatus::Capture,
            detail: Some("Snapshot".into()),
            progress: Some(0.5),
            target: None,
        })
        .to_jsonl()
        .unwrap();
        assert_eq!(core.handle_jsonl(&status).unwrap(), None);

        let yield_cmd = BuddyCommand::YieldOverlay {
            protocol_version: PROTOCOL_VERSION,
            request: YieldOverlayRequest {
                hwnd: Some(0xABCD),
                token: 7,
                ttl_ms: 500,
                timeout_ms: Some(25),
            },
        }
        .to_jsonl()
        .unwrap();
        let resp = core.handle_jsonl(&yield_cmd).unwrap().unwrap();
        let ack: YieldOverlayAck = serde_json::from_str(resp.trim()).unwrap();
        assert!(ack.yielded);
        assert!(renderer.is_yielded());

        let query_cmd = BuddyCommand::Query {
            protocol_version: PROTOCOL_VERSION,
            token: 8,
            session: None,
        }
        .to_jsonl()
        .unwrap();
        let qresp = core.handle_jsonl(&query_cmd).unwrap().unwrap();
        let qack: dcc_buddy_protocol::QuerySnapshotAck =
            serde_json::from_str(qresp.trim()).unwrap();
        assert_eq!(qack.snapshot.sessions.len(), 1);
        assert_eq!(qack.snapshot.sessions[0].status, BuddyStatus::Capture);
        assert!(qack.snapshot.yielded);

        let restore_cmd = BuddyCommand::RestoreOverlay {
            protocol_version: PROTOCOL_VERSION,
            token: 7,
        }
        .to_jsonl()
        .unwrap();
        assert_eq!(core.handle_jsonl(&restore_cmd).unwrap(), None);
        assert!(!renderer.is_yielded());

        let ping_cmd = BuddyCommand::Ping { token: 9 }.to_jsonl().unwrap();
        let presp = core.handle_jsonl(&ping_cmd).unwrap().unwrap();
        let pong: PongAck = serde_json::from_str(presp.trim()).unwrap();
        assert_eq!(pong.pong, 9);
        assert_eq!(pong.protocol_version, 2);
        assert_eq!(pong.http_addr.as_deref(), Some("127.0.0.1:9770"));
    }

    #[tokio::test]
    async fn ipc_server_lock_adoption_and_http_endpoints_work_end_to_end() {
        #[cfg(windows)]
        let endpoint = format!(r"\\.\pipe\dcc-buddy-daemon-e2e-{}", std::process::id());
        #[cfg(not(windows))]
        let endpoint = std::env::temp_dir()
            .join(format!("dcc-buddy-daemon-e2e-{}.sock", std::process::id()))
            .to_string_lossy()
            .into_owned();

        let _lock = match acquire_or_adopt(&endpoint).expect("acquire lock") {
            LockAcquisition::Acquired(g) => g,
            LockAcquisition::Adopted(_) => panic!("expected fresh lock acquisition"),
        };

        let renderer = Arc::new(HeadlessRenderer::new());
        let core = DaemonCore::new(renderer);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let (http_listener, local_addr) = bind_http("127.0.0.1:0").await.unwrap();
        core.set_http_addr(Some(local_addr.to_string()));

        let ipc_task = tokio::spawn(serve_ipc(
            endpoint.clone(),
            Arc::clone(&core),
            shutdown_rx.clone(),
        ));
        let http_task = tokio::spawn(serve_http(
            http_listener,
            Arc::clone(&core),
            shutdown_rx.clone(),
        ));

        // Give listener a moment to register pipe/socket
        tokio::time::sleep(Duration::from_millis(30)).await;

        // Second process trying to acquire same endpoint adopts the live daemon via Ping
        let ep_clone = endpoint.clone();
        let adopted = tokio::task::spawn_blocking(move || acquire_or_adopt(&ep_clone))
            .await
            .unwrap()
            .unwrap();
        match adopted {
            LockAcquisition::Adopted(pong) => {
                assert_eq!(pong.protocol_version, 2);
                assert_eq!(
                    pong.http_addr.as_deref(),
                    Some(local_addr.to_string().as_str())
                );
            }
            LockAcquisition::Acquired(_) => panic!("second acquirer must adopt existing daemon"),
        }

        // Connect two concurrent BuddyClients (tests multi-instance pipe server)
        let ep1 = endpoint.clone();
        let ep2 = endpoint.clone();
        let (c1, c2) = tokio::task::spawn_blocking(move || {
            let c1 = BuddyClient::try_connect_to(ep1);
            let c2 = BuddyClient::try_connect_to(ep2);
            (c1, c2)
        })
        .await
        .unwrap();
        assert!(c1.is_connected());
        assert!(c2.is_connected());

        let ok = tokio::task::spawn_blocking(move || {
            let emitted = c1.emit_sync(
                BuddyEvent::Status {
                    session: "gw-1".into(),
                    status: BuddyStatus::Search,
                    detail: Some("Searching Maya".into()),
                    progress: None,
                    target: None,
                },
                Duration::from_millis(200),
            );
            let ack = c2.yield_overlay_default(Some(0x1234));
            let snap = c2.query_default(None);
            c2.restore_overlay(ack.token);
            (emitted, ack, snap)
        })
        .await
        .unwrap();

        assert!(ok.0);
        assert!(ok.1.yielded);
        let snap = ok.2.expect("snapshot");
        assert_eq!(snap.sessions.len(), 1);
        assert_eq!(snap.sessions[0].status, BuddyStatus::Search);

        // Verify HTTP GET /health and /v1/snapshot over raw TCP
        let mut health_stream = tokio::net::TcpStream::connect(local_addr).await.unwrap();
        health_stream
            .write_all(b"GET /health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut health_resp = String::new();
        health_stream
            .read_to_string(&mut health_resp)
            .await
            .unwrap();
        assert!(health_resp.starts_with("HTTP/1.1 200 OK"));
        assert!(health_resp.contains("\"protocol_version\":2"));

        let mut stream = tokio::net::TcpStream::connect(local_addr).await.unwrap();
        stream
            .write_all(b"GET /v1/snapshot HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut resp = String::new();
        stream.read_to_string(&mut resp).await.unwrap();
        assert!(resp.starts_with("HTTP/1.1 200 OK"));
        let body = resp.split("\r\n\r\n").nth(1).unwrap();
        let http_snap: DaemonSnapshot = serde_json::from_str(body).unwrap();
        assert_eq!(http_snap.sessions.len(), 1);
        assert_eq!(http_snap.sessions[0].session, "gw-1");

        // Verify SSE /v1/events initial snapshot + live buddy_event push
        let mut sse_stream = tokio::net::TcpStream::connect(local_addr).await.unwrap();
        sse_stream
            .write_all(
                b"GET /v1/events HTTP/1.1\r\nHost: localhost\r\nAccept: text/event-stream\r\n\r\n",
            )
            .await
            .unwrap();
        let mut sse_buf = vec![0u8; 4096];
        let mut sse_text = String::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while !sse_text.contains("event: snapshot") && tokio::time::Instant::now() < deadline {
            let n = tokio::time::timeout(Duration::from_millis(500), sse_stream.read(&mut sse_buf))
                .await
                .unwrap()
                .unwrap();
            assert!(n > 0);
            sse_text.push_str(&String::from_utf8_lossy(&sse_buf[..n]));
        }
        assert!(sse_text.contains("text/event-stream"));
        assert!(sse_text.contains("event: snapshot"));

        // Verify WebSocket /v1/ws initial snapshot + live event push
        let mut ws_stream = tokio::net::TcpStream::connect(local_addr).await.unwrap();
        ws_stream
            .write_all(
                b"GET /v1/ws HTTP/1.1\r\n\
                  Host: localhost\r\n\
                  Upgrade: websocket\r\n\
                  Connection: Upgrade\r\n\
                  Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
                  Sec-WebSocket-Version: 13\r\n\r\n",
            )
            .await
            .unwrap();
        let mut ws_buf = vec![0u8; 8192];
        let mut ws_raw = Vec::new();
        let ws_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while !String::from_utf8_lossy(&ws_raw).contains("\"type\":\"snapshot\"")
            && tokio::time::Instant::now() < ws_deadline
        {
            let n = tokio::time::timeout(Duration::from_millis(500), ws_stream.read(&mut ws_buf))
                .await
                .unwrap()
                .unwrap();
            assert!(n > 0);
            ws_raw.extend_from_slice(&ws_buf[..n]);
        }
        let ws_head = String::from_utf8_lossy(&ws_raw);
        assert!(ws_head.contains("101 Switching Protocols"));
        assert!(ws_head.contains("\"type\":\"snapshot\""));

        // Emit a new event and verify both SSE and WS receive live updates
        let ep3 = endpoint.clone();
        let pushed = tokio::task::spawn_blocking(move || {
            let c3 = BuddyClient::try_connect_to(ep3);
            c3.emit_sync(
                BuddyEvent::Status {
                    session: "sse-ws-live".into(),
                    status: BuddyStatus::Done,
                    detail: Some("Live stream verified".into()),
                    progress: None,
                    target: None,
                },
                Duration::from_millis(200),
            )
        })
        .await
        .unwrap();
        assert!(pushed);

        let mut live_sse = String::new();
        let live_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while !live_sse.contains("sse-ws-live") && tokio::time::Instant::now() < live_deadline {
            let n = tokio::time::timeout(Duration::from_millis(500), sse_stream.read(&mut sse_buf))
                .await
                .unwrap()
                .unwrap();
            if n == 0 {
                break;
            }
            live_sse.push_str(&String::from_utf8_lossy(&sse_buf[..n]));
        }
        assert!(live_sse.contains("event: buddy_event"));
        assert!(live_sse.contains("sse-ws-live"));

        let mut live_ws = Vec::new();
        let ws_live_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while !String::from_utf8_lossy(&live_ws).contains("sse-ws-live")
            && tokio::time::Instant::now() < ws_live_deadline
        {
            let n = tokio::time::timeout(Duration::from_millis(500), ws_stream.read(&mut ws_buf))
                .await
                .unwrap()
                .unwrap();
            if n == 0 {
                break;
            }
            live_ws.extend_from_slice(&ws_buf[..n]);
        }
        let live_ws_str = String::from_utf8_lossy(&live_ws);
        assert!(live_ws_str.contains("\"type\":\"event\""));
        assert!(live_ws_str.contains("sse-ws-live"));

        drop(sse_stream);
        drop(ws_stream);

        let _ = shutdown_tx.send(true);
        let _ = ipc_task.await;
        let _ = http_task.await;
    }

    #[test]
    fn headless_detection_covers_flags_env_and_session_zero() {
        assert!(detect_headless_environment(true, false, false, true, false));
        assert!(detect_headless_environment(false, true, false, true, false));
        assert!(detect_headless_environment(false, false, true, true, false));
        assert!(detect_headless_environment(false, false, false, true, true));
        #[cfg(all(unix, not(target_os = "macos")))]
        assert!(detect_headless_environment(
            false, false, false, false, false
        ));
        #[cfg(any(windows, target_os = "macos"))]
        assert!(!detect_headless_environment(
            false, false, false, false, false
        ));
    }
}
