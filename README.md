# dcc-buddy

Standalone cross-platform visual AI companion daemon & thin IPC SDK for **DCC-MCP** and **DCC-CUA**.

`dcc-buddy` decouples visual AI presence, swarm cursors, LiDAR scan feedback, and occlusion-safe overlay rendering from DCC host processes (Maya, Blender, Houdini, 3ds Max, Unreal, Photoshop, Chrome, etc.) and agent runtimes.

## Install

Install the official `dccmcp` CLI from the [dcc-mcp-cli repository](https://github.com/dcc-mcp/dcc-mcp-cli); `dcc-mcp-cli` remains as a compatibility command alias. The CLI is the standard path for enabling bundled DCC-MCP components, including the companion daemon and its thin client SDK.

Linux and macOS:

```bash
curl -fL https://raw.githubusercontent.com/dcc-mcp/dcc-mcp-cli/main/scripts/install-cli.sh -o install-cli.sh
cat install-cli.sh
sh ./install-cli.sh
```

Windows PowerShell:

```powershell
Invoke-WebRequest https://raw.githubusercontent.com/dcc-mcp/dcc-mcp-cli/main/scripts/install-cli.ps1 -OutFile .\install-cli.ps1
Get-Content -Raw .\install-cli.ps1
& .\install-cli.ps1
```

The installer places `dccmcp` on `PATH` and creates the `dcc-mcp-cli` compatibility alias beside it. To ensure the companion daemon on demand, use the CLI component flow described in [RFC-0002](docs/RFC-0002-product-distribution-and-cli.md):

```bash
dccmcp components ensure dcc-buddy
```

Run `dccmcp update` to keep the CLI on the current release. The daemon itself can also be built from source or started directly as described in [Using `dcc-buddy-daemon`](docs/USING-DAEMON.md).

## Architecture Highlights

- **Single-Process Machine-Wide Daemon (`dcc-buddy-daemon`)**: Owns the OS transparent overlay surface, 60–120 FPS Voxy / custom-skin animation loop, particle FX, and audio cues in one isolated process.
  - Windows endpoint: `\\.\pipe\dcc-buddy-v1`
  - macOS / Linux endpoint: `~/.dcc-mcp/buddy.sock`
- **Ultra-Thin Non-Blocking Client SDKs (Rust & Python)**:
  - `< 5µs` non-blocking fire-and-forget IPC emit path (ring-buffered / immediate drop-on-full so host UI threads and Python GIL are never blocked).
  - `< 2ns` zero-cost headless / no-daemon no-op via atomic availability gate (`DCC_BUDDY_DISABLE=1` or absent daemon).
  - Shared by **DCC-MCP Gateway**, **DCC-CUA Host**, and custom studio adapters.
- **Unified 3-State Voxy Lifecycle**:
  1. **Docked Standby**: Top-bezel concave-fillet ear-tab with Commander Crown.
  2. **LiDAR Scan**: Window / desktop laser sweep triggered on snapshot / observation events.
  3. **In-Scene Dive**: Active Voxel Hands, Precision Param Ray, and Parallel Swarm Split for multi-agent execution.
- **Atomic Occlusion Handoff (`YieldOverlay`)**: 15ms synchronous `YieldOverlay { hwnd, token }` → `YieldOverlayAck` protocol ensuring overlays atomically hide before CUA `pixels_only` zero-trust captures.
- **Native ORAV Closed-Loop Events**: First-class `Observe → Reflect → Act → Verify` lifecycle events emitted by DCC-MCP Gateway and DCC-CUA Host.
- **Zero-Plugin `dcc-mcp-obs` Spotlight Integration**: Native privacy-blur spotlight and cursor-tracked region metadata for clean demo/tutorial recordings without OBS plugins.

## Repository Layout

```text
dcc-buddy/
├── Cargo.toml                              # Rust workspace
├── vx.toml                                 # Unified VX toolchain manifest
├── vx.lock                                 # Pinned VX toolchain lockfile
├── justfile                                # Unified local & CI task runner recipes
├── crates/
│   ├── dcc-buddy-protocol/                 # Wire types (BuddyEvent, BuddyCommand, YieldOverlay, endpoints)
│   ├── dcc-buddy-client/                   # Thin non-blocking Rust client SDK with headless no-op
│   └── dcc-buddy-daemon/                   # Standalone cross-platform companion daemon
├── python/
│   ├── pyproject.toml                      # Zero-dep pure-Python package metadata
│   ├── dcc_buddy/__init__.py               # Zero-dep Python thin client SDK
│   └── tests/test_client.py                # Unit tests
├── brand/                                  # Deterministic Voxy logo family (SVG/PNG/ICO)
├── docs/
│   ├── USING-DAEMON.md                     # How to integrate & reuse dcc-buddy-daemon
│   ├── dcc-buddy-spec.html                 # Interactive visual & interaction spec (with real DCC captures)
│   ├── RFC-0001-dcc-buddy-architecture.md  # Core daemon & IPC architecture specification
│   └── RFC-0002-product-distribution-and-cli.md # Status bridge, desktop display brand & distribution
└── .github/workflows/ci.yml                # Rust + Python CI
```

## Quick Start

### Development (`vx` + `just`)

```bash
vx just --list        # list unified local & CI recipes
vx just test          # fmt-check + clippy + Rust tests + Python tests + daemon smoke
vx just bench         # < 2 ns headless no-op benchmark
```

### Python Thin Client (Zero Dependencies)

```python
from dcc_buddy import BuddyClient, BuddyRole, BuddyStatus, OravPhase

client = BuddyClient.try_connect()
client.session_start("lead", role=BuddyRole.LEAD, label="Lead Orchestrator")
client.emit_status("lead", BuddyStatus.CAPTURE, detail="Scanning Maya viewport")
client.emit_orav("lead", OravPhase.OBSERVE)
ack = client.yield_overlay(hwnd=0x001A0B2C, timeout_ms=15)
```

When `dcc-buddy-daemon` is not running (CI, headless farm, or `DCC_BUDDY_DISABLE=1`), all calls degrade cleanly to an in-memory no-op without raising exceptions or blocking the caller.

## Documentation

- [Using `dcc-buddy-daemon`](docs/USING-DAEMON.md) — start the daemon, emit events from Rust/Python/JSONL, handle `YieldOverlay`, and reuse spec/brand assets in docs pipelines
- [Interactive Visual & Interaction Spec (`dcc-buddy-spec.html`)](docs/dcc-buddy-spec.html)
- [Brand Kit](brand/README.md)
- [RFC-0001: dcc-buddy Architecture](docs/RFC-0001-dcc-buddy-architecture.md)
- [RFC-0002: Universal Status Bridge, Desktop Brand & Distribution](docs/RFC-0002-product-distribution-and-cli.md)

## License

MIT
