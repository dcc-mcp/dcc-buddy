# RFC-0001: dcc-buddy Architecture

- **Status**: Draft
- **Target**: `dcc-mcp/dcc-buddy` v0.1+
- **Consumers**: `dcc-mcp-core` (Gateway & adapters), `dcc-cua` (Computer Use host), `dcc-mcp-obs`

## 1. Motivation

AI agents operating creative DCC applications (Maya, Blender, Houdini, 3ds Max, Unreal, Photoshop, browser surfaces) need live, legible visual feedback so artists can see what the agent is observing, planning, and manipulating in real time.

Embedding overlay rendering directly inside DCC plugins or CUA hosts creates severe drawbacks:
- Host UI-thread / Python GIL contention and crash coupling.
- Duplicate overlay windows when multiple DCCs or parallel agents run simultaneously.
- Overlay self-occlusion during CUA screenshot verification (`pixels_only` proofs).
- Tight coupling of skin assets and cursor choreography to a single host repo.

`dcc-buddy` solves this by introducing a **single-process, machine-wide visual companion daemon** paired with **ultra-thin, non-blocking IPC client SDKs** for Rust and Python.

---

## 2. Single-Process Machine-Wide Daemon

`dcc-buddy-daemon` runs as a single user-session process that owns the OS transparent click-through overlay surface(s), animation clock, skin asset cache, and audio/visual state machine.

### 2.1 Transport Endpoints

| Platform | Default IPC Endpoint | Override Environment Variable |
|---|---|---|
| Windows | `\\.\pipe\dcc-buddy-v1` | `DCC_BUDDY_ENDPOINT` |
| macOS | `~/.dcc-mcp/buddy.sock` | `DCC_BUDDY_ENDPOINT` |
| Linux | `~/.dcc-mcp/buddy.sock` | `DCC_BUDDY_ENDPOINT` |

### 2.2 Framing Protocol

- Transport carries **newline-delimited JSON (JSONL)** UTF-8 frames (`\n` terminated), versioned via the `protocol_version` field (`1`).
- **One-way events** (`BuddyEvent`) are fire-and-forget: the daemon never sends a response frame, eliminating round-trip stalls on the hot path.
- **Request/Response commands** (`BuddyCommand`) carry a caller-generated `token` (monotonic `u64` or UUID) and receive a single matched response frame (e.g., `YieldOverlayAck`).
- Single-instance enforcement uses an OS lock / exclusive pipe or socket bind so multiple gateways or CUA hosts share one daemon seamlessly.

---

## 3. Thin Fire-and-Forget Client SDK (`< 5µs` Emit, `< 2ns` Headless No-Op)

Both `dcc-buddy-client` (Rust) and `dcc_buddy` (Python, zero external dependencies) follow strict non-blocking guarantees:

1. **Headless / Disconnected Fast Path (`< 2ns`)**:
   - An atomic boolean / cached connection flag gates all event emissions.
   - If `DCC_BUDDY_DISABLE=1` is set, or the daemon endpoint is unavailable during `try_connect()`, `emit()` returns immediately without allocating, locking, or touching syscalls.
2. **Connected Hot Path (`< 5µs`)**:
   - Events are serialized and pushed into a bounded non-blocking channel or non-blocking IPC write.
   - If the daemon is momentarily saturated or disconnects, the client drops the visual event and transitions to disconnected state—**never** blocking the DCC main thread, MCP request handler, or Python GIL.
3. **Zero Host Dependencies**:
   - `dcc-buddy-protocol` depends only on `serde` and `serde_json`.
   - `dcc-buddy-client` has zero async runtime requirement (works identically inside sync Maya/Blender/Houdini plugins and async Tokio gateways).
   - `python/dcc_buddy` uses only the Python standard library (`json`, `os`, `socket`, `time`, `dataclasses`, `enum`).

---

## 4. Unified 3-State Voxy Lifecycle

The companion presents a coherent spatial presence across three primary visual states:

1. **State 1 — Docked Standby (Top-Bezel Concave-Fillet Ear-Tab + Commander Crown)**:
   - Rests cleanly docked to the active DCC window's top bezel using a concave-fillet ear-tab silhouette so it never obscures menus, viewports, or tool shelves.
   - Displays the **Commander Crown** badge when orchestrating multi-agent or gateway-wide tasks, with subtle breathing/mood tint (`Idle`, `Curious`, `Focused`, `Success`, `Warning`, `Error`).
2. **State 2 — Window / Desktop LiDAR Laser Scan (on Snapshot / Observe)**:
   - Triggered automatically when an agent emits `BuddyPhase::Observe` or a `LidarScan` event (e.g., viewport capture, scene graph query, or CUA desktop snapshot).
   - Projects a brief directional LiDAR laser sweep across the target `hwnd` or screen region, communicating *what* the agent is inspecting.
3. **State 3 — In-Scene Dive (Voxel Hands + Precision Param Ray + Parallel Swarm Split)**:
   - Triggered during `BuddyPhase::Act` when executing tool calls, parameter edits, or UI interactions.
   - **Voxel Hands**: Expressive cursor presence anchored to screen coordinates or viewport targets.
   - **Precision Param Ray**: Crisp vector tether from the companion to the exact parameter slider, node, or gizmo being modified.
   - **Parallel Swarm Split**: When multiple subagents or concurrent DCC tools execute simultaneously (keyed by `agent_id`), Voxy splits into synchronized color-coded swarm cursors with distinct labels and trails, re-merging cleanly on completion.

---

## 5. Atomic `YieldOverlay` 15ms Occlusion-Handoff ACK Protocol

Computer Use (`dcc-cua`) workflows rely on `pixels_only` zero-trust visual proofs where screenshots **must not** contain companion overlays, cursors, or scan beams.

### 5.1 Protocol Flow

```text
CUA Host / Capture Engine                    dcc-buddy-daemon
         |                                           |
         |--- YieldOverlay { hwnd, token, ttl_ms } ->|
         |                                           |-- Hide overlay layers for hwnd
         |                                           |-- Flush compositor frame (DWM/Quartz/Wayland)
         |<-- YieldOverlayAck { token, yielded } ----|  (target latency <= 15ms)
         |                                           |
   [Capture clean pixels_only frame]                 |
         |                                           |
         |--- RestoreOverlay { token } ------------->|  (or auto-restore after ttl_ms)
```

### 5.2 Guarantees

- **Bounded Wait (15ms Budget)**: The client waits up to `timeout_ms` (default `15ms`). If the daemon is not running, `yield_overlay()` immediately returns an implicit `yielded = true` (nothing to hide).
- **Idempotent Auto-Restore**: Every `YieldOverlayRequest` carries a `ttl_ms` fail-safe (default `500ms`) so a crashed capture client can never leave the companion permanently invisible.
- **Window-Scoped Precision**: Specifying `hwnd` (or `None` for full-desktop capture) allows the daemon to hide only occluding layers while keeping unrelated monitors active.

---

## 6. Closed-Loop ORAV Lifecycle Events

Both **DCC-MCP Gateway** and **DCC-CUA Host** emit native **ORAV** (`Observe -> Reflect -> Act -> Verify`) phase events so the visual narrative stays synchronized regardless of whether an action runs over typed MCP tools or GUI automation:

| Phase | Typical Emitter | Visual Behavior |
|---|---|---|
| `Observe` | Gateway `search` / `describe`, CUA screenshot, scene inspection | LiDAR laser scan + `Curious` mood |
| `Reflect` | Agent planning / tool selection / verification diff | Top-bezel Commander Crown pulse + concise thought caption |
| `Act` | Gateway `POST /v1/call`, `call_batch`, CUA click/type/drag | In-Scene Dive, Voxel Hands, Precision Param Ray, Swarm Split |
| `Verify` | Post-action render check, `pixels_only` proof, assertion pass/fail | Brief verification ring (`Success` / `Warning` / `Error`) → return to Standby |

Each event carries optional `agent_id`, `dcc_type`, `hwnd`, `tool_name`, `summary`, and normalized screen coordinates so multi-DCC sessions (e.g., Maya + Photoshop + Chrome) route seamlessly.

---

## 7. `dcc-mcp-obs` Native Zero-Plugin Privacy-Blur Spotlight Integration

For live demos, tutorials, and showcase recordings via `dcc-mcp-obs`, `dcc-buddy-daemon` exposes a native spotlight & privacy-mask mode without requiring third-party OBS plugins:

- **Spotlight Geometry**: Tracks active `hwnd`, Voxel Hand coordinates, and Param Ray targets to render a soft vignette or focus frame directly on the overlay surface.
- **Privacy Blur Regions**: Sensitive windows or regions (e.g., terminal credentials, unrelated desktop panels, chat sidebars) can be declared via `SpotlightMask` regions so recordings stay clean out of the box.
- **Recording Sync**: `dcc-mcp-obs` emits start/stop recording markers over the same IPC endpoint, automatically switching Voxy into high-contrast showcase framing when recording is active.

---

## 8. Migration Plan: Extracting `swarm_cursors` & `assets/skins` from `dcc-cua`

To transition existing `dcc-cua` overlay code into `dcc-buddy` without breaking downstream users:

1. **Phase 1 — Protocol & Thin Client Foundation (This Scaffold)**:
   - Publish `dcc-buddy-protocol`, `dcc-buddy-client`, `dcc-buddy-daemon`, and `python/dcc_buddy` in `dcc-mcp/dcc-buddy`.
   - Wire optional `BuddyClient` hooks into `dcc-mcp-core` Gateway (`/v1/search`, `/v1/describe`, `/v1/call`) and `dcc-cua` host behind headless-safe auto-detection.
2. **Phase 2 — Extract Renderer & Assets from `dcc-cua`**:
   - Move `swarm_cursors` (Win32/DirectComposition, macOS CoreAnimation, Linux layer-shell renderers) into `crates/dcc-buddy-daemon/src/renderer/`.
   - Migrate `assets/skins` (Voxy, Codex-Pet, custom studio skins, shaders, sound packs) into `dcc-buddy/assets/skins/` with a versioned skin manifest.
3. **Phase 3 — Cutover & Compatibility Shim**:
   - Replace `dcc-cua`'s embedded overlay loop with `dcc-buddy-client` calls + `YieldOverlay` before every `pixels_only` capture.
   - Keep a thin compatibility wrapper in `dcc-cua` for one minor release cycle that auto-spawns `dcc-buddy-daemon` if installed, then deprecate the legacy embedded renderer.
4. **Phase 4 — `dcc-mcp-obs` & Multi-DCC Showcase**:
   - Enable native privacy-blur spotlight and multi-agent swarm recording presets shared across Maya, Blender, Houdini, 3ds Max, and browser tabs.

## Window Z-Order, Multi-Lead Hierarchy & Keepalive Invariants (v0.2.3+)

1. **Target-Scoped Z-Order & Occlusion Sync**:
   - Companion overlays (`DCC Buddy Overlay`) MUST NOT force `WS_EX_TOPMOST` when attached to normal non-topmost DCC windows.
   - Each overlay HWND tracks its exact `target_hwnd`'s Z-band (`HWND_NOTOPMOST` vs `HWND_TOPMOST`) and positions itself immediately above `target_hwnd` (`GW_HWNDPREV`), hiding automatically when `target_hwnd` is minimized, hidden, or DWM-cloaked (`DWMWA_CLOAKED`), and allowing any foreground window brought in front of the DCC application to naturally occlude the overlay via DWM.
2. **Per-Window Lead Coalescing + Multi-DCC Parallel Leads**:
   - Each distinct DCC window (`hwnd`) supports its own independent `Lead` companion (`voxy-primary-<hwnd>`), allowing concurrent multi-DCC workflows (e.g. Blender + Maya active simultaneously) to display parallel Lead companions alongside their active specialist sub-agents (`model`, `rig`, `anim`, `lookdev`, etc.).
   - Multiple low-level producers (`dcc-mcp-gateway`, `dccmcp` CLI, `dcc-cua`, per-DCC sidecars) targeting the *same* `hwnd` coalesce into that window's single Lead companion so duplicate Mother bodies never stack on one window.
   - When tasks finish (`Done` -> 2.4 s celebration -> `Idle`), specialist sub-agents merge back in, the 4-edge breathing frame turns off, floating status pills hide, inactive background windows clear immediately, and only the single focused/most-recent window retains a quiet pill-free resting companion perched in its top header strip.
3. **Maximized-Window Ergonomics & Live Human-Pointer Dodge**:
   - **DWM Visible Work-Area Clamping**: On Windows, target bounds use `DWMWA_EXTENDED_FRAME_BOUNDS` intersected with `MONITORINFO::rcWork` when `IsZoomed(hwnd)` is active, preventing `-8 px` off-screen border clipping, taskbar overlap, and multi-monitor bleed.
   - **DPI-Safe Header Dock Slots**: Header perches (`compute_header_dock_px`) use DPI-scaled pixel offsets from the top-right edge (`216 DIP` maximized / `172 DIP` windowed, `y = 20..28 DIP`) rather than proportional window fractions, clearing Windows `— □ ×` caption controls and DCC workspace switchers without drifting over Shelf, Outliner, or Attribute/Channel panels on 2K/4K maximized windows. Non-pointing sub-agents fan horizontally along header slots instead of blocking `(0.5, 0.5)` viewport center.
   - **Slim Maximized Chrome**: Maximized/fullscreen windows automatically switch from the `26 DIP` windowed frame to a subtle `9 DIP` micro-glow at `55%` alpha and apply a `0.85x` companion scale damper.
   - **60 fps Human-Pointer Ghost-Fade & Soft Dodge**: Whenever the user's physical OS cursor approaches within `108 DIP` of a companion or pill, `step_interactive` smoothly fades its opacity down to `18%` translucent glass and gently shifts header-docked companions `±30 DIP` aside so underlying DCC buttons and menus remain 100% legible and clickable.
4. **Zero-Console Windows GUI Subsystem**:
   - `dcc-buddy-daemon.exe` compiles with `#![cfg_attr(all(windows, not(test)), windows_subsystem = "windows")]` (attaching to a parent console only for explicit `--help`/`--version`/`manifest`/`status` invocations), and all daemon spawners pass `CREATE_NO_WINDOW` (`0x0800_0000`) so background startup never flashes a `conhost.exe` or `WindowsTerminal.exe` window.
5. **Guardian Supervisor & Self-Healing Client Keepalive**:
   - `dcc-buddy ensure` idempotently verifies or launches `dcc-buddy-daemon --guardian` on interactive desktops (skipping headless CI / Session 0).
   - `--guardian` supervises the overlay worker with 2 s `Ping` heartbeats, exponential restart backoff (`250 ms .. 5 s`), and a `5 crashes / 60 s` circuit breaker.
   - `BuddyClient` retains a non-blocking throttled (`2 s` cooldown) background reconnect + auto-ensure state so producers started *before* the daemon (or across daemon restarts) self-heal automatically without blocking DCC UI threads.
