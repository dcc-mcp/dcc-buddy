"""Zero-dependency thin IPC client SDK for dcc-buddy (RFC-0002 v2).

Designed for DCC Python runtimes (Maya 2022+ / Python 3.7+, Blender, Houdini,
3ds Max, Unreal, Nuke) and agent hosts where blocking the main thread or holding
the GIL on IPC is unacceptable. When ``dcc-buddy-daemon`` is absent or
``DCC_BUDDY_DISABLE=1`` is set, all methods degrade immediately to an in-memory
no-op.
"""

from __future__ import annotations

import dataclasses
import enum
import hashlib
import json
import math
import os
import queue
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import time
from typing import Any, Dict, List, Optional, Tuple, Union

PROTOCOL_VERSION = 2
MAX_FRAME_BYTES = 262_144
ENV_ENDPOINT = "DCC_BUDDY_ENDPOINT"
ENV_DISABLE = "DCC_BUDDY_DISABLE"
DEFAULT_YIELD_TIMEOUT_MS = 15
DEFAULT_YIELD_TTL_MS = 500
DEFAULT_QUERY_TIMEOUT_MS = 200
DEFAULT_ENDPOINT = (
    r"\\.\pipe\dcc-buddy-v1" if sys.platform == "win32" else "~/.dcc-mcp/buddy.sock"
)


class BuddyRole(str, enum.Enum):
    """Canonical specialist role in a DCC / creative-studio pipeline."""

    LEAD = "lead"
    MODEL = "model"
    RIG = "rig"
    SKIN = "skin"
    ANIM = "anim"
    PARAM = "param"
    LOOKDEV = "lookdev"
    CODE = "code"


class BuddyStatus(str, enum.Enum):
    """Seven core companion statuses defined by RFC-0002 section 3.1."""

    IDLE = "idle"
    CAPTURE = "capture"
    SEARCH = "search"
    BUSY = "busy"
    CONNECTING = "connecting"
    DONE = "done"
    FAILED = "failed"

    @property
    def priority(self) -> int:
        """RFC-0002 priority rank (`failed=6 > connecting=5 > capture=4 > busy=3 > search=2 > done=1 > idle=0`)."""
        return _STATUS_PRIORITY[self]


_STATUS_PRIORITY: Dict[BuddyStatus, int] = {
    BuddyStatus.IDLE: 0,
    BuddyStatus.DONE: 1,
    BuddyStatus.SEARCH: 2,
    BuddyStatus.BUSY: 3,
    BuddyStatus.CAPTURE: 4,
    BuddyStatus.CONNECTING: 5,
    BuddyStatus.FAILED: 6,
}


class OravPhase(str, enum.Enum):
    """Closed-loop ORAV (Observe -> Reflect -> Act -> Verify) lifecycle phase."""

    OBSERVE = "observe"
    REFLECT = "reflect"
    ACT = "act"
    VERIFY = "verify"


class InteractionPhase(str, enum.Enum):
    """Lifecycle phase of an agent-attributed UI interaction."""

    BEGIN = "begin"
    UPDATE = "update"
    END = "end"
    CANCEL = "cancel"


@dataclasses.dataclass(frozen=True)
class ScreenPoint:
    x: float
    y: float

    def to_dict(self) -> Dict[str, float]:
        return {"x": float(self.x), "y": float(self.y)}

    @classmethod
    def from_dict(cls, data: Dict[str, Any]) -> "ScreenPoint":
        return cls(x=float(data["x"]), y=float(data["y"]))


@dataclasses.dataclass(frozen=True)
class ScreenRect:
    x: float
    y: float
    width: float
    height: float

    def to_dict(self) -> Dict[str, float]:
        return {
            "x": float(self.x),
            "y": float(self.y),
            "width": float(self.width),
            "height": float(self.height),
        }

    @classmethod
    def from_dict(cls, data: Dict[str, Any]) -> "ScreenRect":
        return cls(
            x=float(data["x"]),
            y=float(data["y"]),
            width=float(data["width"]),
            height=float(data["height"]),
        )


@dataclasses.dataclass(frozen=True)
class TargetRef:
    pid: Optional[int] = None
    hwnd: Optional[int] = None
    app: Optional[str] = None
    rect: Optional[ScreenRect] = None
    element_ref: Optional[str] = None
    label: Optional[str] = None

    def to_dict(self) -> Dict[str, Any]:
        out: Dict[str, Any] = {}
        if self.pid is not None:
            out["pid"] = int(self.pid)
        if self.hwnd is not None:
            out["hwnd"] = int(self.hwnd)
        if self.app is not None:
            out["app"] = str(self.app)
        if self.rect is not None:
            out["rect"] = self.rect.to_dict()
        if self.element_ref is not None:
            out["element_ref"] = str(self.element_ref)
        if self.label is not None:
            out["label"] = str(self.label)
        return out

    @classmethod
    def from_dict(cls, data: Dict[str, Any]) -> "TargetRef":
        raw_hwnd = data.get("hwnd")
        if raw_hwnd is None:
            raw_hwnd = data.get("window_id")
        rect_raw = data.get("rect")
        return cls(
            pid=data.get("pid"),
            hwnd=raw_hwnd,
            app=data.get("app"),
            rect=ScreenRect.from_dict(rect_raw) if isinstance(rect_raw, dict) else None,
            element_ref=data.get("element_ref"),
            label=data.get("label"),
        )


def make_interaction_type(text_len: int) -> Dict[str, Any]:
    return {"kind": "type", "text_len": int(text_len)}


def make_interaction_click(button: str = "left") -> Dict[str, Any]:
    return {"kind": "click", "button": str(button)}


def make_interaction_long_press(hold_ms: int) -> Dict[str, Any]:
    return {"kind": "long_press", "hold_ms": int(hold_ms)}


def make_interaction_drag(from_pt: ScreenPoint, to_pt: ScreenPoint) -> Dict[str, Any]:
    return {"kind": "drag", "from": from_pt.to_dict(), "to": to_pt.to_dict()}


def make_interaction_scrub(value: float) -> Dict[str, Any]:
    return {"kind": "scrub", "value": float(value)}


@dataclasses.dataclass(frozen=True)
class InteractionState:
    kind: Dict[str, Any]
    target: TargetRef
    phase: InteractionPhase
    started_at_ms: int
    updated_at_ms: int

    @classmethod
    def from_dict(cls, data: Dict[str, Any]) -> "InteractionState":
        return cls(
            kind=dict(data.get("kind", {})),
            target=TargetRef.from_dict(data.get("target", {})),
            phase=InteractionPhase(data["phase"]),
            started_at_ms=int(data["started_at_ms"]),
            updated_at_ms=int(data["updated_at_ms"]),
        )


@dataclasses.dataclass(frozen=True)
class TimestampedBuddyEvent:
    seq: int
    timestamp_ms: int
    event: Dict[str, Any]

    @classmethod
    def from_dict(cls, data: Dict[str, Any]) -> "TimestampedBuddyEvent":
        return cls(
            seq=int(data["seq"]),
            timestamp_ms=int(data["timestamp_ms"]),
            event=dict(data.get("event", {})),
        )


@dataclasses.dataclass(frozen=True)
class SessionSnapshot:
    session: str
    role: BuddyRole
    label: str
    status: BuddyStatus
    spawned_at_ms: int
    updated_at_ms: int
    parent: Optional[str] = None
    dcc_type: Optional[str] = None
    detail: Optional[str] = None
    progress: Optional[float] = None
    orav_phase: Optional[OravPhase] = None
    orav_ok: Optional[bool] = None
    active_interaction: Optional[InteractionState] = None
    target: Optional[TargetRef] = None

    @classmethod
    def from_dict(cls, data: Dict[str, Any]) -> "SessionSnapshot":
        orav_raw = data.get("orav_phase")
        inter_raw = data.get("active_interaction")
        tgt_raw = data.get("target")
        prog_raw = data.get("progress")
        return cls(
            session=str(data["session"]),
            role=BuddyRole(data.get("role", "lead")),
            parent=data.get("parent"),
            label=str(data.get("label", "")),
            dcc_type=data.get("dcc_type"),
            status=BuddyStatus(data.get("status", "idle")),
            detail=data.get("detail"),
            progress=float(prog_raw) if prog_raw is not None else None,
            orav_phase=OravPhase(orav_raw) if orav_raw is not None else None,
            orav_ok=data.get("orav_ok"),
            active_interaction=(
                InteractionState.from_dict(inter_raw)
                if isinstance(inter_raw, dict)
                else None
            ),
            target=TargetRef.from_dict(tgt_raw) if isinstance(tgt_raw, dict) else None,
            spawned_at_ms=int(data.get("spawned_at_ms", 0)),
            updated_at_ms=int(data.get("updated_at_ms", 0)),
        )


@dataclasses.dataclass(frozen=True)
class DaemonSnapshot:
    protocol_version: int
    seq: int
    timestamp_ms: int
    yielded: bool
    sessions: List[SessionSnapshot]
    recent_events: List[TimestampedBuddyEvent]
    active_focus: Optional[TargetRef] = None
    aggregate_status: BuddyStatus = BuddyStatus.IDLE

    @classmethod
    def from_dict(cls, data: Dict[str, Any]) -> "DaemonSnapshot":
        focus_raw = data.get("active_focus")
        sessions = [
            SessionSnapshot.from_dict(s)
            for s in data.get("sessions", [])
            if isinstance(s, dict)
        ]
        agg_raw = data.get("aggregate_status")
        if agg_raw is not None:
            agg_status = BuddyStatus(agg_raw)
        elif sessions:
            agg_status = max((s.status for s in sessions), key=lambda st: st.priority)
        else:
            agg_status = BuddyStatus.IDLE
        return cls(
            protocol_version=int(data.get("protocol_version", PROTOCOL_VERSION)),
            seq=int(data.get("seq", 0)),
            timestamp_ms=int(data.get("timestamp_ms", 0)),
            yielded=bool(data.get("yielded", False)),
            active_focus=(
                TargetRef.from_dict(focus_raw) if isinstance(focus_raw, dict) else None
            ),
            sessions=sessions,
            recent_events=[
                TimestampedBuddyEvent.from_dict(e)
                for e in data.get("recent_events", [])
                if isinstance(e, dict)
            ],
            aggregate_status=agg_status,
        )


@dataclasses.dataclass(frozen=True)
class YieldOverlayAck:
    """Synchronous acknowledgment returned by ``yield_overlay``."""

    token: int
    yielded: bool
    elapsed_ms: int = 0


@dataclasses.dataclass(frozen=True)
class QuerySnapshotAck:
    token: int
    snapshot: DaemonSnapshot

    @classmethod
    def from_dict(cls, data: Dict[str, Any]) -> "QuerySnapshotAck":
        return cls(
            token=int(data["token"]),
            snapshot=DaemonSnapshot.from_dict(data["snapshot"]),
        )


@dataclasses.dataclass(frozen=True)
class PongAck:
    pong: int
    version: str
    protocol_version: int
    pid: int
    http_addr: Optional[str] = None

    @classmethod
    def from_dict(cls, data: Dict[str, Any]) -> "PongAck":
        return cls(
            pong=int(data["pong"]),
            version=str(data.get("version", "")),
            protocol_version=int(data.get("protocol_version", PROTOCOL_VERSION)),
            pid=int(data.get("pid", 0)),
            http_addr=data.get("http_addr"),
        )


def _shorten_unix_socket_path(path: str) -> str:
    """Keep POSIX AF_UNIX socket paths within sockaddr_un.sun_path limits."""
    if sys.platform == "win32" or path.startswith("\\\\.\\pipe\\"):
        return path
    encoded = path.encode("utf-8", errors="surrogateescape")
    if len(encoded) <= 103:
        return path
    digest = hashlib.sha256(encoded).hexdigest()[:16]
    try:
        tmp_base = tempfile.gettempdir().rstrip("/\\")
    except Exception:
        tmp_base = "/tmp"
    candidate = "{}/dcc-buddy-{}.sock".format(tmp_base or "/tmp", digest)
    if len(candidate.encode("utf-8", errors="surrogateescape")) <= 103:
        return candidate
    return "/tmp/dcc-buddy-{}.sock".format(digest)


def resolve_endpoint() -> str:
    """Resolve the active IPC endpoint safely even in rootless Docker/CI containers."""
    raw = os.environ.get(ENV_ENDPOINT, "").strip()
    target = raw if raw else DEFAULT_ENDPOINT
    if target.startswith("~/"):
        rest = target[2:]
        home = ""
        for var in ("HOME", "USERPROFILE"):
            val = os.environ.get(var, "").strip().rstrip("/\\")
            if val:
                home = val
                break
        if not home:
            try:
                expanded = os.path.expanduser("~").strip().rstrip("/\\")
                if expanded and not expanded.startswith("~"):
                    home = expanded
            except Exception:
                home = ""
        if home:
            return _shorten_unix_socket_path("{}/{}".format(home, rest))
        xdg = os.environ.get("XDG_RUNTIME_DIR", "").strip().rstrip("/\\")
        if xdg:
            return _shorten_unix_socket_path("{}/{}".format(xdg, rest))
        try:
            tmp_base = tempfile.gettempdir().rstrip("/\\")
        except Exception:
            tmp_base = "/tmp"
        return _shorten_unix_socket_path(
            "{}/{}".format(tmp_base or "/tmp", rest.lstrip("."))
        )
    return _shorten_unix_socket_path(target)


def _is_disabled_by_env() -> bool:
    val = os.environ.get(ENV_DISABLE, "").strip().lower()
    return val in {"1", "true", "yes"}


class _BaseTransport:
    def write_frame(self, jsonl: str) -> None:
        raise NotImplementedError

    def read_line_timeout(self, timeout_s: float) -> Optional[str]:
        raise NotImplementedError

    def close(self) -> None:
        pass


if sys.platform == "win32":
    import ctypes
    from ctypes import wintypes

    _kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)

    _GENERIC_READ = 0x80000000
    _GENERIC_WRITE = 0x40000000
    _OPEN_EXISTING = 3
    _FILE_ATTRIBUTE_NORMAL = 0x80
    _FILE_FLAG_OVERLAPPED = 0x40000000
    _SECURITY_SQOS_PRESENT = 0x00100000
    _SECURITY_IDENTIFICATION = 0x00010000
    _PIPE_READMODE_BYTE = 0x00000000
    _ERROR_FILE_NOT_FOUND = 2
    _ERROR_PIPE_BUSY = 231
    _ERROR_MORE_DATA = 234
    _ERROR_IO_PENDING = 997
    _WAIT_OBJECT_0 = 0x00000000
    _WAIT_TIMEOUT = 0x00000102
    _INVALID_HANDLE_VALUE = wintypes.HANDLE(-1).value

    class _OVERLAPPED(ctypes.Structure):
        _fields_ = [
            ("Internal", ctypes.c_size_t),
            ("InternalHigh", ctypes.c_size_t),
            ("Offset", wintypes.DWORD),
            ("OffsetHigh", wintypes.DWORD),
            ("hEvent", wintypes.HANDLE),
        ]

    _kernel32.CreateFileW.argtypes = [
        wintypes.LPCWSTR,
        wintypes.DWORD,
        wintypes.DWORD,
        ctypes.c_void_p,
        wintypes.DWORD,
        wintypes.DWORD,
        wintypes.HANDLE,
    ]
    _kernel32.CreateFileW.restype = wintypes.HANDLE

    _kernel32.WaitNamedPipeW.argtypes = [wintypes.LPCWSTR, wintypes.DWORD]
    _kernel32.WaitNamedPipeW.restype = wintypes.BOOL

    _kernel32.SetNamedPipeHandleState.argtypes = [
        wintypes.HANDLE,
        ctypes.POINTER(wintypes.DWORD),
        ctypes.c_void_p,
        ctypes.c_void_p,
    ]
    _kernel32.SetNamedPipeHandleState.restype = wintypes.BOOL

    _kernel32.CreateEventW.argtypes = [
        ctypes.c_void_p,
        wintypes.BOOL,
        wintypes.BOOL,
        wintypes.LPCWSTR,
    ]
    _kernel32.CreateEventW.restype = wintypes.HANDLE

    _kernel32.ReadFile.argtypes = [
        wintypes.HANDLE,
        ctypes.c_void_p,
        wintypes.DWORD,
        ctypes.POINTER(wintypes.DWORD),
        ctypes.POINTER(_OVERLAPPED),
    ]
    _kernel32.ReadFile.restype = wintypes.BOOL

    _kernel32.WriteFile.argtypes = [
        wintypes.HANDLE,
        ctypes.c_void_p,
        wintypes.DWORD,
        ctypes.POINTER(wintypes.DWORD),
        ctypes.POINTER(_OVERLAPPED),
    ]
    _kernel32.WriteFile.restype = wintypes.BOOL

    _kernel32.WaitForSingleObject.argtypes = [wintypes.HANDLE, wintypes.DWORD]
    _kernel32.WaitForSingleObject.restype = wintypes.DWORD

    _kernel32.GetOverlappedResult.argtypes = [
        wintypes.HANDLE,
        ctypes.POINTER(_OVERLAPPED),
        ctypes.POINTER(wintypes.DWORD),
        wintypes.BOOL,
    ]
    _kernel32.GetOverlappedResult.restype = wintypes.BOOL

    _kernel32.CancelIoEx.argtypes = [wintypes.HANDLE, ctypes.POINTER(_OVERLAPPED)]
    _kernel32.CancelIoEx.restype = wintypes.BOOL

    _kernel32.CloseHandle.argtypes = [wintypes.HANDLE]
    _kernel32.CloseHandle.restype = wintypes.BOOL


class _OsTransport(_BaseTransport):
    def __init__(self, endpoint: str) -> None:
        self._is_win = sys.platform == "win32"
        self._handle: Any = None
        self._sock: Optional[socket.socket] = None
        self._read_buf = bytearray()

        if self._is_win:
            flags = (
                _FILE_ATTRIBUTE_NORMAL
                | _FILE_FLAG_OVERLAPPED
                | _SECURITY_SQOS_PRESENT
                | _SECURITY_IDENTIFICATION
            )
            waited = False
            while True:
                handle = _kernel32.CreateFileW(
                    endpoint,
                    _GENERIC_READ | _GENERIC_WRITE,
                    0,
                    None,
                    _OPEN_EXISTING,
                    flags,
                    None,
                )
                if handle != _INVALID_HANDLE_VALUE:
                    break
                err = ctypes.get_last_error()
                if err == _ERROR_PIPE_BUSY and not waited:
                    waited = True
                    if _kernel32.WaitNamedPipeW(endpoint, 2):
                        continue
                    raise TimeoutError("named pipe busy beyond 2 ms budget")
                raise ctypes.WinError(err)

            mode = wintypes.DWORD(_PIPE_READMODE_BYTE)
            _kernel32.SetNamedPipeHandleState(handle, ctypes.byref(mode), None, None)
            self._handle = handle
        else:
            af_unix = getattr(socket, "AF_UNIX", None)
            if af_unix is None:
                raise OSError("AF_UNIX is unavailable in this environment")
            sock = socket.socket(af_unix, socket.SOCK_STREAM)
            try:
                sock.settimeout(0.05)
                sock.connect(endpoint)
                sock.settimeout(None)
            except BaseException:
                try:
                    sock.close()
                except Exception:
                    pass
                raise
            self._sock = sock

    def write_frame(self, jsonl: str) -> None:
        data = jsonl.encode("utf-8")
        if self._is_win and self._handle is not None:
            mv = memoryview(data)
            offset = 0
            while offset < len(data):
                chunk = bytes(mv[offset:])
                buf = ctypes.create_string_buffer(chunk, len(chunk))
                event = _kernel32.CreateEventW(None, True, False, None)
                if not event:
                    raise ctypes.WinError(ctypes.get_last_error())
                try:
                    ov = _OVERLAPPED()
                    ov.hEvent = event
                    written = wintypes.DWORD(0)
                    ok = _kernel32.WriteFile(
                        self._handle,
                        buf,
                        len(chunk),
                        ctypes.byref(written),
                        ctypes.byref(ov),
                    )
                    if ok:
                        if written.value == 0:
                            raise OSError("pipe write returned 0 bytes")
                        offset += written.value
                        continue
                    err = ctypes.get_last_error()
                    if err != _ERROR_IO_PENDING:
                        raise ctypes.WinError(err)
                    wait = _kernel32.WaitForSingleObject(event, 100)
                    if wait != _WAIT_OBJECT_0:
                        _kernel32.CancelIoEx(self._handle, ctypes.byref(ov))
                        drained = wintypes.DWORD(0)
                        _kernel32.GetOverlappedResult(
                            self._handle, ctypes.byref(ov), ctypes.byref(drained), True
                        )
                        raise TimeoutError("overlapped pipe write timed out")
                    transferred = wintypes.DWORD(0)
                    if not _kernel32.GetOverlappedResult(
                        self._handle, ctypes.byref(ov), ctypes.byref(transferred), True
                    ):
                        raise ctypes.WinError(ctypes.get_last_error())
                    if transferred.value == 0:
                        raise OSError("overlapped pipe write transferred 0 bytes")
                    offset += transferred.value
                finally:
                    _kernel32.CloseHandle(event)
        elif self._sock is not None:
            self._sock.sendall(data)

    def read_line_timeout(self, timeout_s: float) -> Optional[str]:
        nl = self._read_buf.find(b"\n")
        if nl != -1:
            line = bytes(self._read_buf[: nl + 1])
            del self._read_buf[: nl + 1]
            return line.decode("utf-8")

        deadline = time.monotonic() + max(0.0, timeout_s)

        if self._is_win and self._handle is not None:
            buf = ctypes.create_string_buffer(4096)
            while True:
                if len(self._read_buf) >= MAX_FRAME_BYTES:
                    raise ValueError("frame exceeds MAX_FRAME_BYTES")
                rem = deadline - time.monotonic()
                if rem <= 0:
                    return None
                wait_ms = max(1, int(rem * 1000))
                event = _kernel32.CreateEventW(None, True, False, None)
                if not event:
                    raise ctypes.WinError(ctypes.get_last_error())
                try:
                    ov = _OVERLAPPED()
                    ov.hEvent = event
                    read_bytes = wintypes.DWORD(0)
                    ok = _kernel32.ReadFile(
                        self._handle,
                        buf,
                        4096,
                        ctypes.byref(read_bytes),
                        ctypes.byref(ov),
                    )
                    n = 0
                    if ok:
                        n = read_bytes.value
                    else:
                        err = ctypes.get_last_error()
                        if err == _ERROR_MORE_DATA:
                            n = read_bytes.value
                        elif err == _ERROR_IO_PENDING:
                            wait = _kernel32.WaitForSingleObject(event, wait_ms)
                            if wait == _WAIT_OBJECT_0:
                                transferred = wintypes.DWORD(0)
                                got = _kernel32.GetOverlappedResult(
                                    self._handle,
                                    ctypes.byref(ov),
                                    ctypes.byref(transferred),
                                    True,
                                )
                                if not got:
                                    gerr = ctypes.get_last_error()
                                    if gerr != _ERROR_MORE_DATA:
                                        raise ctypes.WinError(gerr)
                                n = transferred.value
                            elif wait == _WAIT_TIMEOUT:
                                _kernel32.CancelIoEx(self._handle, ctypes.byref(ov))
                                drained = wintypes.DWORD(0)
                                _kernel32.GetOverlappedResult(
                                    self._handle,
                                    ctypes.byref(ov),
                                    ctypes.byref(drained),
                                    True,
                                )
                                if drained.value > 0:
                                    self._read_buf.extend(buf.raw[: drained.value])
                                nl = self._read_buf.find(b"\n")
                                if nl != -1:
                                    line = bytes(self._read_buf[: nl + 1])
                                    del self._read_buf[: nl + 1]
                                    return line.decode("utf-8")
                                return None
                            else:
                                _kernel32.CancelIoEx(self._handle, ctypes.byref(ov))
                                drained = wintypes.DWORD(0)
                                _kernel32.GetOverlappedResult(
                                    self._handle,
                                    ctypes.byref(ov),
                                    ctypes.byref(drained),
                                    True,
                                )
                                raise OSError("WaitForSingleObject failed")
                        else:
                            raise ctypes.WinError(err)

                    if n == 0:
                        if not self._read_buf:
                            return None
                        out = bytes(self._read_buf).decode("utf-8")
                        self._read_buf.clear()
                        return out

                    self._read_buf.extend(buf.raw[:n])
                    nl = self._read_buf.find(b"\n")
                    if nl != -1:
                        line = bytes(self._read_buf[: nl + 1])
                        del self._read_buf[: nl + 1]
                        return line.decode("utf-8")
                finally:
                    _kernel32.CloseHandle(event)

        if self._sock is not None:
            while True:
                if len(self._read_buf) >= MAX_FRAME_BYTES:
                    raise ValueError("frame exceeds MAX_FRAME_BYTES")
                rem = deadline - time.monotonic()
                if rem <= 0:
                    return None
                self._sock.settimeout(rem)
                try:
                    chunk = self._sock.recv(4096)
                except (socket.timeout, TimeoutError):
                    return None
                if not chunk:
                    if not self._read_buf:
                        return None
                    out = bytes(self._read_buf).decode("utf-8")
                    self._read_buf.clear()
                    return out
                self._read_buf.extend(chunk)
                nl = self._read_buf.find(b"\n")
                if nl != -1:
                    line = bytes(self._read_buf[: nl + 1])
                    del self._read_buf[: nl + 1]
                    return line.decode("utf-8")
        return None

    def close(self) -> None:
        try:
            if self._is_win and self._handle is not None:
                _kernel32.CloseHandle(self._handle)
                self._handle = None
            if self._sock is not None:
                self._sock.close()
                self._sock = None
        except OSError:
            pass


def _target_to_dict(target: Optional[Union[TargetRef, Dict[str, Any]]]) -> Optional[Dict[str, Any]]:
    if target is None:
        return None
    if isinstance(target, TargetRef):
        return target.to_dict()
    return dict(target)


class _IpckitFrameTransport(_BaseTransport):
    """Adapter over native ``ipckit.LocalFrameStream`` when installed."""

    def __init__(self, stream: Any) -> None:
        self._stream = stream

    def write_frame(self, jsonl: str) -> None:
        if self._stream is None:
            raise OSError("ipckit stream closed")
        self._stream.write_all_timeout(jsonl.encode("utf-8"), 100)

    def read_line_timeout(self, timeout_s: float) -> Optional[str]:
        if self._stream is None:
            return None
        timeout_ms = max(1, int(max(0.0, timeout_s) * 1000))
        return self._stream.read_line_timeout(timeout_ms, MAX_FRAME_BYTES)

    def close(self) -> None:
        if self._stream is not None:
            try:
                close_fn = getattr(self._stream, "close", None)
                if callable(close_fn):
                    close_fn()
            except Exception:
                pass
            self._stream = None


def _open_best_transport(endpoint: str) -> _BaseTransport:
    """Prefer native ``ipckit.LocalFrameStream`` when installed; else stdlib."""
    try:
        import ipckit as _ipckit  # type: ignore[import-not-found]

        frame_cls = getattr(_ipckit, "LocalFrameStream", None)
        if frame_cls is not None and hasattr(frame_cls, "connect"):
            connect_ms = 2 if sys.platform == "win32" else 50
            return _IpckitFrameTransport(frame_cls.connect(endpoint, connect_ms))
    except ImportError:
        pass
    except Exception:
        # Native ipckit is installed and rejected the connection (e.g. daemon absent):
        # raise immediately so try_connect degrades to noop without probing twice.
        raise OSError("ipckit LocalFrameStream connect failed")
    return _OsTransport(endpoint)


def _should_auto_ensure_daemon() -> bool:
    if _is_disabled_by_env():
        return False
    auto_env = os.environ.get("DCC_BUDDY_AUTO_ENSURE", "").strip().lower()
    if auto_env in ("0", "false", "no"):
        return False
    headless_env = os.environ.get("DCC_BUDDY_HEADLESS", "").strip().lower()
    if headless_env in ("1", "true", "yes"):
        return False
    if sys.platform.startswith("linux"):
        if not os.environ.get("DISPLAY") and not os.environ.get("WAYLAND_DISPLAY"):
            return False
    return True


def _find_daemon_executable() -> Optional[str]:
    explicit = os.environ.get("DCC_BUDDY_DAEMON_BIN", "").strip()
    if explicit and os.path.isfile(explicit):
        return explicit
    bin_name = "dcc-buddy-daemon.exe" if sys.platform == "win32" else "dcc-buddy-daemon"
    candidates: List[str] = []
    if sys.platform == "win32":
        local_app = os.environ.get("LOCALAPPDATA", "")
        if local_app:
            candidates.append(os.path.join(local_app, "dcc-mcp", "bin", bin_name))
    home = os.path.expanduser("~")
    if home:
        candidates.append(os.path.join(home, ".dcc-mcp", "bin", bin_name))
    for c in candidates:
        if os.path.isfile(c):
            return c
    return shutil.which(bin_name)


def _spawn_guardian_daemon_silent(endpoint: str) -> None:
    exe = _find_daemon_executable()
    if not exe:
        return
    kwargs: Dict[str, Any] = {
        "stdin": subprocess.DEVNULL,
        "stdout": subprocess.DEVNULL,
        "stderr": subprocess.DEVNULL,
        "close_fds": True,
    }
    if sys.platform == "win32":
        kwargs["creationflags"] = 0x08000000  # CREATE_NO_WINDOW
    try:
        subprocess.Popen([exe, "daemon", "--guardian", "--endpoint", endpoint], **kwargs)
    except Exception:
        pass


class BuddyClient:
    """Thin non-blocking visual companion client with automatic headless no-op and self-healing reconnect."""

    _QUEUE_CAPACITY = 256
    _RECONNECT_COOLDOWN_S = 2.0

    def __init__(
        self,
        *,
        endpoint: Optional[str] = None,
        emit_transport: Optional[_BaseTransport] = None,
        sync_transport: Optional[_BaseTransport] = None,
        auto_reconnect: bool = False,
        auto_ensure: bool = False,
    ) -> None:
        self._endpoint = endpoint
        self._connected = emit_transport is not None and sync_transport is not None
        self._emit_transport = emit_transport
        self._sync_transport = sync_transport
        self._auto_reconnect = auto_reconnect and endpoint is not None
        self._auto_ensure = auto_ensure
        self._next_reconnect_mono = 0.0
        self._reconnecting = False
        self._reconn_lock = threading.Lock()
        self._sync_lock = threading.Lock()
        self._token_lock = threading.Lock()
        self._next_token = 1
        self._queue: Optional[queue.Queue] = None
        self._worker: Optional[threading.Thread] = None

        if self._connected and emit_transport is not None:
            self._start_worker(emit_transport)

    def _start_worker(self, emit_transport: _BaseTransport) -> bool:
        q: queue.Queue = queue.Queue(maxsize=self._QUEUE_CAPACITY)
        worker = threading.Thread(
            target=self._emit_worker,
            args=(emit_transport, q),
            name="dcc-buddy-emit",
            daemon=True,
        )
        try:
            worker.start()
            self._queue = q
            self._worker = worker
            return True
        except Exception:
            self._connected = False
            self._emit_transport = None
            try:
                emit_transport.close()
            except Exception:
                pass
            if self._sync_transport is not None:
                try:
                    self._sync_transport.close()
                except Exception:
                    pass
                self._sync_transport = None
            return False

    @classmethod
    def noop(cls) -> "BuddyClient":
        """Return a permanently disconnected headless no-op client."""
        return cls()

    @classmethod
    def try_connect(cls, endpoint: Optional[str] = None) -> "BuddyClient":
        """Attempt to connect to ``dcc-buddy-daemon``; retains self-healing reconnect on miss."""
        if _is_disabled_by_env():
            return cls.noop()
        is_default = endpoint is None
        target = endpoint if endpoint is not None else resolve_endpoint()
        auto_ensure = is_default and _should_auto_ensure_daemon()
        try:
            emit_t = _open_best_transport(target)
            try:
                sync_t = _open_best_transport(target)
            except BaseException:
                emit_t.close()
                raise
            return cls(
                endpoint=target,
                emit_transport=emit_t,
                sync_transport=sync_t,
                auto_reconnect=True,
                auto_ensure=auto_ensure,
            )
        except Exception:
            client = cls(
                endpoint=target,
                auto_reconnect=True,
                auto_ensure=auto_ensure,
            )
            client._next_reconnect_mono = time.monotonic() + 0.25
            if auto_ensure:
                client._maybe_schedule_reconnect()
            return client

    def _maybe_schedule_reconnect(self) -> None:
        if not self._auto_reconnect or not self._endpoint:
            return
        now = time.monotonic()
        if now < self._next_reconnect_mono:
            return
        with self._reconn_lock:
            if self._reconnecting or now < self._next_reconnect_mono:
                return
            self._reconnecting = True
            self._next_reconnect_mono = now + self._RECONNECT_COOLDOWN_S

        def _bg() -> None:
            try:
                ep = self._endpoint
                if not ep:
                    return
                pair = None
                try:
                    e_t = _open_best_transport(ep)
                    try:
                        s_t = _open_best_transport(ep)
                        pair = (e_t, s_t)
                    except BaseException:
                        e_t.close()
                except Exception:
                    pair = None
                if pair is None and self._auto_ensure:
                    _spawn_guardian_daemon_silent(ep)
                    time.sleep(0.18)
                    try:
                        e_t = _open_best_transport(ep)
                        try:
                            s_t = _open_best_transport(ep)
                            pair = (e_t, s_t)
                        except BaseException:
                            e_t.close()
                    except Exception:
                        pair = None
                if pair is not None:
                    e_t, s_t = pair
                    with self._sync_lock:
                        self._emit_transport = e_t
                        self._sync_transport = s_t
                        if self._start_worker(e_t):
                            self._connected = True
            finally:
                with self._reconn_lock:
                    self._reconnecting = False

        try:
            threading.Thread(target=_bg, name="dcc-buddy-reconn", daemon=True).start()
        except Exception:
            with self._reconn_lock:
                self._reconnecting = False

    @property
    def is_connected(self) -> bool:
        return self._connected

    @property
    def endpoint(self) -> Optional[str]:
        return self._endpoint if self._connected else None

    def _emit_worker(self, transport: _BaseTransport, q: queue.Queue) -> None:
        while self._connected:
            try:
                frame = q.get(timeout=0.5)
            except queue.Empty:
                continue
            if frame is None:
                break
            try:
                transport.write_frame(frame)
            except OSError:
                self._connected = False
                transport.close()
                break
        try:
            transport.close()
        except Exception:
            pass

    def close(self) -> None:
        """Close underlying IPC transports and stop the background emit worker."""
        self._auto_reconnect = False
        self._connected = False
        q = self._queue
        self._queue = None
        if q is not None:
            try:
                q.put_nowait(None)
            except queue.Full:
                try:
                    q.get_nowait()
                except queue.Empty:
                    pass
                try:
                    q.put_nowait(None)
                except Exception:
                    pass
        with self._sync_lock:
            sync_t = self._sync_transport
            self._sync_transport = None
            if sync_t is not None:
                try:
                    sync_t.close()
                except Exception:
                    pass
        emit_t = self._emit_transport
        self._emit_transport = None
        if emit_t is not None:
            try:
                emit_t.close()
            except Exception:
                pass

    def __enter__(self) -> "BuddyClient":
        return self

    def __exit__(self, exc_type: Any, exc_val: Any, exc_tb: Any) -> bool:
        self.close()
        return False

    def _allocate_token(self) -> int:
        with self._token_lock:
            token = self._next_token
            self._next_token += 1
            return token

    def emit(self, event: Dict[str, Any]) -> bool:
        """Fire-and-forget event emit. Never blocks or raises."""
        if not self._connected or self._queue is None:
            self._maybe_schedule_reconnect()
            return False
        payload = {
            "cmd": "emit",
            "protocol_version": PROTOCOL_VERSION,
            "event": event,
        }
        try:
            frame = json.dumps(payload, separators=(",", ":"), allow_nan=False) + "\n"
        except (TypeError, ValueError):
            return False
        if len(frame.encode("utf-8")) > MAX_FRAME_BYTES:
            return False
        try:
            self._queue.put_nowait(frame)
            return True
        except queue.Full:
            return False

    def session_start(
        self,
        session: str,
        *,
        role: Union[BuddyRole, str] = BuddyRole.LEAD,
        parent: Optional[str] = None,
        label: str = "",
        dcc_type: Optional[str] = None,
        target: Optional[Union[TargetRef, Dict[str, Any]]] = None,
    ) -> bool:
        if not self._connected:
            return False
        role_val = role.value if isinstance(role, BuddyRole) else str(role)
        event: Dict[str, Any] = {
            "type": "session_start",
            "session": session,
            "role": role_val,
            "label": label or session,
        }
        if parent is not None:
            event["parent"] = parent
        if dcc_type is not None:
            event["dcc_type"] = dcc_type
        t_dict = _target_to_dict(target)
        if t_dict is not None:
            event["target"] = t_dict
        return self.emit(event)

    def session_end(self, session: str) -> bool:
        if not self._connected:
            return False
        return self.emit({"type": "session_end", "session": session})

    def emit_status(
        self,
        session: str,
        status: Union[BuddyStatus, str],
        *,
        detail: Optional[str] = None,
        progress: Optional[float] = None,
        target: Optional[Union[TargetRef, Dict[str, Any]]] = None,
    ) -> bool:
        if not self._connected:
            return False
        status_val = status.value if isinstance(status, BuddyStatus) else str(status)
        event: Dict[str, Any] = {
            "type": "status",
            "session": session,
            "status": status_val,
        }
        if detail is not None:
            event["detail"] = detail
        if progress is not None:
            p = float(progress)
            if math.isfinite(p):
                event["progress"] = p
        t_dict = _target_to_dict(target)
        if t_dict is not None:
            event["target"] = t_dict
        return self.emit(event)

    def emit_interaction(
        self,
        session: str,
        kind: Dict[str, Any],
        target: Union[TargetRef, Dict[str, Any], None] = None,
        phase: Union[InteractionPhase, str] = InteractionPhase.BEGIN,
    ) -> bool:
        if not self._connected:
            return False
        phase_val = phase.value if isinstance(phase, InteractionPhase) else str(phase)
        event: Dict[str, Any] = {
            "type": "interaction",
            "session": session,
            "kind": dict(kind),
            "target": _target_to_dict(target) or {},
            "phase": phase_val,
        }
        return self.emit(event)

    def emit_orav(
        self,
        session: str,
        phase: Union[OravPhase, str],
        *,
        ok: Optional[bool] = None,
        detail: Optional[str] = None,
        target: Optional[Union[TargetRef, Dict[str, Any]]] = None,
    ) -> bool:
        if not self._connected:
            return False
        phase_val = phase.value if isinstance(phase, OravPhase) else str(phase)
        event: Dict[str, Any] = {
            "type": "orav",
            "session": session,
            "phase": phase_val,
        }
        if ok is not None:
            event["ok"] = bool(ok)
        if detail is not None:
            event["detail"] = detail
        t_dict = _target_to_dict(target)
        if t_dict is not None:
            event["target"] = t_dict
        return self.emit(event)

    def focus(
        self,
        session: str,
        target: Union[TargetRef, Dict[str, Any]],
    ) -> bool:
        if not self._connected:
            return False
        return self.emit(
            {
                "type": "focus",
                "session": session,
                "target": _target_to_dict(target) or {},
            }
        )

    def yield_overlay(
        self,
        *,
        hwnd: Optional[int] = None,
        timeout_ms: int = DEFAULT_YIELD_TIMEOUT_MS,
        ttl_ms: int = DEFAULT_YIELD_TTL_MS,
    ) -> YieldOverlayAck:
        """Atomically request overlay hide before a ``pixels_only`` capture."""
        token = self._allocate_token()
        if not self._connected or self._sync_transport is None:
            return YieldOverlayAck(token=token, yielded=True, elapsed_ms=0)

        start = time.monotonic()
        req_timeout_ms = max(1, int(timeout_ms))
        cmd: Dict[str, Any] = {
            "cmd": "yield_overlay",
            "protocol_version": PROTOCOL_VERSION,
            "token": token,
            "ttl_ms": ttl_ms,
            "timeout_ms": req_timeout_ms,
        }
        if hwnd is not None:
            cmd["hwnd"] = hwnd
        frame = json.dumps(cmd, separators=(",", ":"), allow_nan=False) + "\n"

        ok_io, data = self._request_matching_ack(
            frame,
            expected_token=token,
            token_key="token",
            timeout_ms=req_timeout_ms,
        )
        elapsed = int((time.monotonic() - start) * 1000)
        if not ok_io:
            return YieldOverlayAck(token=token, yielded=True, elapsed_ms=elapsed)
        if data is None:
            return YieldOverlayAck(token=token, yielded=False, elapsed_ms=elapsed)
        return YieldOverlayAck(
            token=token,
            yielded=bool(data.get("yielded", False)),
            elapsed_ms=int(data.get("elapsed_ms", elapsed)),
        )

    def _request_matching_ack(
        self,
        frame: str,
        *,
        expected_token: int,
        token_key: str,
        timeout_ms: int,
    ) -> Tuple[bool, Optional[Dict[str, Any]]]:
        """Write a synchronous command and read until ``expected_token`` arrives,
        draining any stale late reply frames (`< expected_token`) from earlier timeouts.
        Returns ``(io_healthy, matched_dict_or_none)``.
        """
        deadline = time.monotonic() + max(0.001, timeout_ms / 1000.0)
        with self._sync_lock:
            sync_t = self._sync_transport
            if sync_t is None:
                return False, None
            try:
                sync_t.write_frame(frame)
                while True:
                    rem = deadline - time.monotonic()
                    if rem <= 0:
                        return True, None
                    raw = sync_t.read_line_timeout(max(0.001, rem))
                    if not raw:
                        return True, None
                    try:
                        parsed = json.loads(raw.strip())
                    except json.JSONDecodeError:
                        return True, None
                    if not isinstance(parsed, dict):
                        return True, None
                    frame_token = parsed.get("token")
                    if not isinstance(frame_token, int) or isinstance(frame_token, bool):
                        frame_token = parsed.get("pong")
                    if not isinstance(frame_token, int) or isinstance(frame_token, bool):
                        return True, None
                    if frame_token < expected_token:
                        continue
                    got = parsed.get(token_key)
                    if (
                        isinstance(got, int)
                        and not isinstance(got, bool)
                        and got == expected_token
                    ):
                        return True, parsed
                    return True, None
            except OSError:
                self._connected = False
                return False, None

    def restore_overlay(self, token: int) -> bool:
        """Restore a previously yielded overlay early."""
        if not self._connected or self._queue is None:
            return False
        frame = (
            json.dumps(
                {
                    "cmd": "restore_overlay",
                    "protocol_version": PROTOCOL_VERSION,
                    "token": token,
                },
                separators=(",", ":"),
                allow_nan=False,
            )
            + "\n"
        )
        try:
            self._queue.put_nowait(frame)
            return True
        except queue.Full:
            return False

    def query(
        self,
        *,
        session: Optional[str] = None,
        timeout_ms: int = DEFAULT_QUERY_TIMEOUT_MS,
    ) -> Optional[DaemonSnapshot]:
        """Fetch reduced daemon state snapshot."""
        if not self._connected or self._sync_transport is None:
            return None
        token = self._allocate_token()
        cmd: Dict[str, Any] = {
            "cmd": "query",
            "protocol_version": PROTOCOL_VERSION,
            "token": token,
        }
        if session is not None:
            cmd["session"] = session
        frame = json.dumps(cmd, separators=(",", ":"), allow_nan=False) + "\n"
        ok_io, data = self._request_matching_ack(
            frame,
            expected_token=token,
            token_key="token",
            timeout_ms=max(1, int(timeout_ms)),
        )
        if not ok_io or data is None:
            return None
        try:
            ack = QuerySnapshotAck.from_dict(data)
        except (KeyError, TypeError, ValueError):
            return None
        return ack.snapshot

    def ping(self, *, timeout_ms: int = DEFAULT_QUERY_TIMEOUT_MS) -> Optional[PongAck]:
        """Probe daemon liveness and return ``PongAck``."""
        if not self._connected or self._sync_transport is None:
            return None
        token = self._allocate_token()
        frame = (
            json.dumps(
                {"cmd": "ping", "token": token},
                separators=(",", ":"),
                allow_nan=False,
            )
            + "\n"
        )
        ok_io, data = self._request_matching_ack(
            frame,
            expected_token=token,
            token_key="pong",
            timeout_ms=max(1, int(timeout_ms)),
        )
        if not ok_io or data is None:
            return None
        try:
            return PongAck.from_dict(data)
        except (KeyError, TypeError, ValueError):
            return None


_SINGLETON_LOCK = threading.Lock()
_SINGLETON_CLIENT: Optional[BuddyClient] = None


def get_client() -> BuddyClient:
    """Return the lazy process-wide ``BuddyClient`` singleton."""
    global _SINGLETON_CLIENT
    client = _SINGLETON_CLIENT
    if client is not None:
        return client
    with _SINGLETON_LOCK:
        if _SINGLETON_CLIENT is None:
            _SINGLETON_CLIENT = BuddyClient.try_connect()
        return _SINGLETON_CLIENT


def reset_client() -> None:
    """Reset the module-level singleton (intended for tests)."""
    global _SINGLETON_CLIENT
    with _SINGLETON_LOCK:
        old = _SINGLETON_CLIENT
        _SINGLETON_CLIENT = None
    if old is not None:
        old.close()


def emit(event: Dict[str, Any]) -> bool:
    return get_client().emit(event)


def session_start(
    session: str,
    *,
    role: Union[BuddyRole, str] = BuddyRole.LEAD,
    parent: Optional[str] = None,
    label: str = "",
    dcc_type: Optional[str] = None,
    target: Optional[Union[TargetRef, Dict[str, Any]]] = None,
) -> bool:
    return get_client().session_start(
        session,
        role=role,
        parent=parent,
        label=label,
        dcc_type=dcc_type,
        target=target,
    )


def session_end(session: str) -> bool:
    return get_client().session_end(session)


def emit_status(
    session: str,
    status: Union[BuddyStatus, str],
    *,
    detail: Optional[str] = None,
    progress: Optional[float] = None,
    target: Optional[Union[TargetRef, Dict[str, Any]]] = None,
) -> bool:
    return get_client().emit_status(
        session, status, detail=detail, progress=progress, target=target
    )


def emit_interaction(
    session: str,
    kind: Dict[str, Any],
    target: Union[TargetRef, Dict[str, Any], None] = None,
    phase: Union[InteractionPhase, str] = InteractionPhase.BEGIN,
) -> bool:
    return get_client().emit_interaction(session, kind, target=target, phase=phase)


def emit_orav(
    session: str,
    phase: Union[OravPhase, str],
    *,
    ok: Optional[bool] = None,
    detail: Optional[str] = None,
    target: Optional[Union[TargetRef, Dict[str, Any]]] = None,
) -> bool:
    return get_client().emit_orav(
        session, phase, ok=ok, detail=detail, target=target
    )


def focus(session: str, target: Union[TargetRef, Dict[str, Any]]) -> bool:
    return get_client().focus(session, target)


def yield_overlay(
    *,
    hwnd: Optional[int] = None,
    timeout_ms: int = DEFAULT_YIELD_TIMEOUT_MS,
    ttl_ms: int = DEFAULT_YIELD_TTL_MS,
) -> YieldOverlayAck:
    return get_client().yield_overlay(hwnd=hwnd, timeout_ms=timeout_ms, ttl_ms=ttl_ms)


def restore_overlay(token: int) -> bool:
    return get_client().restore_overlay(token)


def query(
    *,
    session: Optional[str] = None,
    timeout_ms: int = DEFAULT_QUERY_TIMEOUT_MS,
) -> Optional[DaemonSnapshot]:
    return get_client().query(session=session, timeout_ms=timeout_ms)


def ping(*, timeout_ms: int = DEFAULT_QUERY_TIMEOUT_MS) -> Optional[PongAck]:
    return get_client().ping(timeout_ms=timeout_ms)


__all__ = [
    "BuddyClient",
    "BuddyRole",
    "BuddyStatus",
    "DaemonSnapshot",
    "DEFAULT_ENDPOINT",
    "DEFAULT_QUERY_TIMEOUT_MS",
    "DEFAULT_YIELD_TIMEOUT_MS",
    "DEFAULT_YIELD_TTL_MS",
    "ENV_DISABLE",
    "ENV_ENDPOINT",
    "InteractionPhase",
    "InteractionState",
    "MAX_FRAME_BYTES",
    "OravPhase",
    "PongAck",
    "PROTOCOL_VERSION",
    "QuerySnapshotAck",
    "ScreenPoint",
    "ScreenRect",
    "SessionSnapshot",
    "TargetRef",
    "TimestampedBuddyEvent",
    "YieldOverlayAck",
    "emit",
    "emit_interaction",
    "emit_orav",
    "emit_status",
    "focus",
    "get_client",
    "make_interaction_click",
    "make_interaction_drag",
    "make_interaction_long_press",
    "make_interaction_scrub",
    "make_interaction_type",
    "ping",
    "query",
    "reset_client",
    "resolve_endpoint",
    "restore_overlay",
    "session_end",
    "session_start",
    "yield_overlay",
]
