#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""victory-mcp: a stdio MCP server that lets agents drive a VIctory session.

Hand-rolled JSON-RPC 2.0 over stdio (one JSON message a line), standard
library only: initialize, ping, tools/list, tools/call. Nothing but
JSON-RPC goes to stdout; diagnostics go to stderr.

Tools that talk to the running emulator use its control port
(VICTORY_CONTROL=1, 127.0.0.1:VICTORY_CONTROL_PORT, default 47800; see
crates/victory-gpu/src/host/modmenu/control.rs): get_stats, list_switches,
set_switch, get_log_tail, press_keys, screenshot (copies the screen), capture_frames
(our own frames), read_memory, scan_memory,
write_memory (VICTORY_CONTROL_WRITE=1 and an allow-list). Session tools work on the
rig: session_status, launch_session (a Play-*.cmd in play-coolfox, refused
while a game runs), stop_session (play-coolfox\\STOP-RUN, the rig's stop).

Environment: VICTORY_WORK (the work folder; default: three folders above
this file's), VICTORY_CONTROL_PORT.
"""

import base64
import csv
import io
import json
import os
import re
import socket
import struct
import subprocess
import sys
import time

PROTOCOL = "2025-06-18"
SERVER = {"name": "victory", "version": "1.1.0"}

HERE = os.path.dirname(os.path.abspath(__file__))
WORK = os.environ.get("VICTORY_WORK") or os.path.abspath(os.path.join(HERE, "..", "..", ".."))
PLAY = os.path.join(WORK, "play-coolfox")
RUNS = os.path.join(WORK, "bvh-runs")
STOP = os.path.join(PLAY, "STOP-RUN")
WATCHER = os.path.join(HERE, "stop-watch.ps1")

LAUNCHER = re.compile(r"^Play-[A-Za-z0-9_.-]{1,60}\.cmd$")
ARG = re.compile(r"^[A-Za-z0-9-]{1,8}$")
GAME = re.compile(r"^victory(-[A-Za-z0-9_.-]*)?\.exe$", re.IGNORECASE)


def log(*parts):
    print("victory-mcp:", *parts, file=sys.stderr, flush=True)


def port():
    try:
        p = int(os.environ.get("VICTORY_CONTROL_PORT", "47800"))
        return p if 1024 <= p <= 65535 else 47800
    except ValueError:
        return 47800


# --- The emulator's control port ------------------------------------------

class ControlError(Exception):
    pass


def control(cmd, timeout=10.0, **args):
    """One request to the control port; its result, or ControlError."""
    request = dict(args, id=1, cmd=cmd)
    try:
        with socket.create_connection(("127.0.0.1", port()), timeout=2.0) as s:
            s.settimeout(timeout)
            s.sendall((json.dumps(request) + "\n").encode("utf-8"))
            data = b""
            while not data.endswith(b"\n"):
                chunk = s.recv(65536)
                if not chunk:
                    break
                data += chunk
                if len(data) > 64 << 20:
                    raise ControlError("reply too long")
    except OSError as e:
        raise ControlError(
            f"no control port on 127.0.0.1:{port()} ({e}); is a session running with "
            "VICTORY_CONTROL=1 (Play-mod1.cmd), and past its first frames?")
    try:
        reply = json.loads(data.decode("utf-8"))
    except ValueError:
        raise ControlError("the control port's reply is not JSON")
    if not reply.get("ok"):
        raise ControlError(reply.get("error") or "refused")
    return reply.get("result")


# --- The rig ----------------------------------------------------------------

def games():
    """Running game processes: [(name, pid)] (victory.exe / victory-*.exe;
    test binaries are victory_*)."""
    try:
        out = subprocess.run(["tasklist", "/FO", "CSV", "/NH"], capture_output=True, text=True,
                             timeout=15, creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0)).stdout
    except (OSError, subprocess.SubprocessError) as e:
        log("tasklist failed:", e)
        return []
    found = []
    for row in csv.reader(io.StringIO(out)):
        if len(row) >= 2 and GAME.match(row[0]):
            try:
                found.append((row[0], int(row[1])))
            except ValueError:
                pass
    return found


def newest_run():
    try:
        dirs = [os.path.join(RUNS, d) for d in os.listdir(RUNS)]
    except OSError:
        return None
    dirs = [d for d in dirs if os.path.isdir(d) and re.match(r"^\d{8}-\d{6}-", os.path.basename(d))]
    return max(dirs, key=os.path.getmtime) if dirs else None


def check_launcher(name):
    """The launcher's path, or ValueError: a Play-*.cmd in play-coolfox,
    no folders."""
    if not isinstance(name, str) or not LAUNCHER.match(name) or "/" in name or "\\" in name or ".." in name:
        raise ValueError(f"launcher must be a Play-*.cmd name in play-coolfox, not {name!r}")
    path = os.path.join(PLAY, name)
    if not os.path.isfile(path):
        raise ValueError(f"no launcher {name} in {PLAY}")
    return path


def check_args(args):
    if args is None:
        return ["x"]
    if isinstance(args, str):
        args = args.split()
    if not isinstance(args, list) or len(args) > 3 or not all(isinstance(a, str) and ARG.match(a) for a in args):
        raise ValueError("args: up to 3 short words (e.g. [\"x\"], [\"x\", \"-\", \"30\"])")
    return args


# NEW_PROCESS_GROUP | NO_WINDOW: cmd.exe gets a console of its own with no
# window, which the game it starts shares, so the launcher's ">> victory.log
# 2>&1" reaches the game. Not DETACHED_PROCESS: a console program started by a
# cmd.exe without a console gets a new console, whose handles replace the
# redirected ones, and every MCP-launched run's victory.log stayed 0 bytes
# (where.exe under both flags, 2026-11-27: 0 bytes detached, 2589 here).
DETACHED = 0x00000200 | 0x08000000


def spawn(argv, cwd):
    """Starts a process that outlives us, with no handle on our stdio."""
    subprocess.Popen(argv, cwd=cwd, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                     stderr=subprocess.DEVNULL, close_fds=True,
                     creationflags=DETACHED if os.name == "nt" else 0)


# --- Tools ----------------------------------------------------------------

def t_session_status(args):
    running = games()
    status = {
        "running": bool(running),
        "processes": [{"name": n, "pid": p} for n, p in running],
        "build_hold": os.path.exists(os.path.join(PLAY, "BUILD-HOLD")),
        "stop_run_pending": os.path.exists(STOP),
        "newest_run_dir": newest_run(),
    }
    try:
        hello = control("hello", timeout=3.0)
        status["control"] = hello
        if hello and hello.get("run_dir"):
            status["run_dir"] = hello["run_dir"]
    except ControlError as e:
        status["control"] = None
        status["control_error"] = str(e)
    return status


def t_launch_session(args):
    path = check_launcher(args.get("launcher"))
    words = check_args(args.get("args"))
    running = games()
    if running:
        raise ValueError(f"a game is running already: {running}; one game at a time")
    if os.path.exists(STOP):
        # Left from before: it would stop this run (or the rig's next) at once.
        os.remove(STOP)
    spawn(["cmd.exe", "/c", path] + words, PLAY)
    if os.path.isfile(WATCHER):
        spawn(["powershell.exe", "-NoProfile", "-ExecutionPolicy", "Bypass", "-WindowStyle", "Hidden",
               "-File", WATCHER, "-Work", WORK], PLAY)
    return {"started": os.path.basename(path), "args": words,
            "note": "the control port answers from the first frame line (some seconds in); "
                    "session_status shows the run folder"}


def t_stop_session(args):
    force = bool(args.get("force"))
    before = games()
    if not before:
        if os.path.exists(STOP):
            os.remove(STOP)
        return {"stopped": False, "note": "no game was running"}
    with open(STOP, "w", encoding="utf-8") as f:
        f.write("victory-mcp stop_session %s\n" % time.strftime("%H:%M:%S"))
    deadline = time.time() + 12
    while time.time() < deadline and games():
        time.sleep(1)
    left = games()
    killed = []
    if left and force:
        for name, pid in left:
            subprocess.run(["taskkill", "/F", "/PID", str(pid)], capture_output=True, timeout=15,
                           creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0))
            killed.append(pid)
        time.sleep(2)
        left = games()
    # Never leave it behind: it would stop the next rig run at once.
    if os.path.exists(STOP):
        os.remove(STOP)
    result = {"stopped": not left, "killed": killed, "still_running": [{"name": n, "pid": p} for n, p in left]}
    if left:
        result["note"] = "no watcher took STOP-RUN (a run started by hand?); call again with force=true to end it"
    return result


def t_get_stats(args):
    return control("get_stats")


def t_list_switches(args):
    return control("list_switches")


def t_list_registry(args):
    return control("list_registry")


def t_set_switch(args):
    name, value = args.get("name"), args.get("value")
    if not isinstance(name, str) or value is None:
        raise ValueError("set_switch needs name and value")
    return control("set_switch", name=name, value=str(value))


def t_set_time(args):
    hour, minute = args.get("hour"), args.get("minute")
    if not isinstance(hour, int) or isinstance(hour, bool) or not 0 <= hour <= 23:
        raise ValueError("hour: 0 to 23")
    if minute is not None and (not isinstance(minute, int) or isinstance(minute, bool) or not 0 <= minute <= 59):
        raise ValueError("minute: 0 to 59")
    value = str(hour) if minute is None else "%d:%02d" % (hour, minute)
    return control("set_switch", name="time_of_day", value=value)


def t_set_time_scale(args):
    scale = args.get("scale")
    if not isinstance(scale, (int, float)) or isinstance(scale, bool) or not 0.1 <= scale <= 2.0:
        raise ValueError("scale: 0.1 to 2.0")
    return control("set_switch", name="time_scale", value=repr(float(scale)))


def t_get_log_tail(args):
    n = args.get("n", 50)
    flt = args.get("filter")
    if not isinstance(n, int) or not 1 <= n <= 2000:
        raise ValueError("n: 1 to 2000")
    if flt is not None and not isinstance(flt, str):
        raise ValueError("filter: a string")
    request = {"n": n}
    if flt:
        request["filter"] = flt
    try:
        return control("get_log_tail", **request)
    except ControlError as e:
        # No port (yet): the newest run's log, read here.
        run = newest_run()
        path = run and os.path.join(run, "victory.log")
        if not path or not os.path.isfile(path):
            raise
        return {"log": path, "lines": tail(path, n, flt), "note": f"read from the file: {e}"}


def tail(path, n, flt=None):
    with open(path, "rb") as f:
        f.seek(0, os.SEEK_END)
        size = f.tell()
        f.seek(max(0, size - (8 << 20)))
        lines = f.read().decode("utf-8", "replace").splitlines()
    if size > 8 << 20 and lines:
        lines = lines[1:]
    if flt:
        lines = [l for l in lines if flt in l]
    return [l[:2000] for l in lines[-n:]]


def t_press_keys(args):
    keys = args.get("keys")
    if isinstance(keys, str):
        keys = [k for k in keys.split(",") if k.strip()]
    if not isinstance(keys, list) or not keys or not all(isinstance(k, str) for k in keys):
        raise ValueError("keys: a list of key names, e.g. [\"Enter\"]")
    request = {"keys": keys}
    for k in ("hold_ms", "gap_ms"):
        if k in args:
            if not isinstance(args[k], int):
                raise ValueError(f"{k}: milliseconds")
            request[k] = args[k]
    return control("press_keys", **request)


def t_capture_frames(args):
    request = {}
    for key, low, high in (("count", 1, 16), ("every", 1, 8)):
        v = args.get(key)
        if v is not None:
            if isinstance(v, bool) or not isinstance(v, int) or not low <= v <= high:
                raise ValueError(f"{key}: a whole number {low} to {high}")
            request[key] = v
    crop = args.get("crop")
    if crop is not None:
        if not isinstance(crop, dict) or set(crop) != {"x", "y", "w", "h"} or any(
                isinstance(v, bool) or not isinstance(v, int) or v < 0 for v in crop.values()) or crop["w"] < 1 or crop["h"] < 1:
            raise ValueError("crop: {x, y, w, h} whole numbers, w and h at least 1")
        request["crop"] = crop
    wait = 40.0 + 2.0 * request.get("count", 1) * request.get("every", 1)
    return control("capture_frames", timeout=wait + 30.0, **request)


def t_screenshot(args):
    result = control("screenshot", timeout=20.0)
    path = result.get("path") if isinstance(result, dict) else None
    content = [{"type": "text", "text": json.dumps(result)}]
    if args.get("inline") and path and os.path.isfile(path) and os.path.getsize(path) <= 6 << 20:
        with open(path, "rb") as f:
            data = base64.b64encode(f.read()).decode("ascii")
        mime = "image/png" if path.lower().endswith(".png") else "image/bmp"
        content.append({"type": "image", "data": data, "mimeType": mime})
    return Content(content)


ADDRESS = re.compile(r"^(0x[0-9a-fA-F]{1,16}|image\+(0x)?[0-9a-fA-F]{1,16})$")
TYPES = ("u8", "u32", "i32", "f32")
FILTERS = ("changed", "unchanged", "equals", "increased", "decreased")


def check_address(v, what="addr"):
    if not isinstance(v, str) or not ADDRESS.match(v.strip()):
        raise ValueError(f"{what}: \"0x...\" (absolute) or \"image+0x...\" (from the title image's base), not {v!r}")
    return v.strip()


def check_type(v):
    if v is None:
        return "u32"
    if v not in TYPES:
        raise ValueError(f"type: one of {', '.join(TYPES)}")
    return v


def check_number(v, what="value"):
    if isinstance(v, bool) or not isinstance(v, (int, float)):
        raise ValueError(f"{what}: a number")
    return v


def decode(hexdump, typ):
    """The hex of read_memory as values of typ (None where unreadable)."""
    size = 1 if typ == "u8" else 4
    out = []
    for i in range(0, len(hexdump) // (2 * size) * 2 * size, 2 * size):
        part = hexdump[i:i + 2 * size]
        if "?" in part:
            out.append(None)
            continue
        raw = bytes.fromhex(part)
        if typ == "u8":
            out.append(raw[0])
        elif typ == "u32":
            out.append(int.from_bytes(raw, "little"))
        elif typ == "i32":
            out.append(int.from_bytes(raw, "little", signed=True))
        else:
            out.append(round(struct.unpack("<f", raw)[0], 6))
    return out


def t_read_memory(args):
    addr = check_address(args.get("addr"))
    n = args.get("len", 64)
    if not isinstance(n, int) or isinstance(n, bool) or not 1 <= n <= 65536:
        raise ValueError("len: 1 to 65536 bytes")
    result = control("read_memory", addr=addr, len=n)
    typ = args.get("type")
    if typ is not None:
        result["values"] = decode(result.get("hex", ""), check_type(typ))
        result["values_type"] = typ
    return result


def t_scan_memory(args):
    request = {}
    flt = args.get("filter")
    if flt is not None:
        if flt not in FILTERS:
            raise ValueError(f"filter: one of {', '.join(FILTERS)}")
        request["filter"] = flt
        if flt == "equals":
            request["value"] = check_number(args.get("value"))
        if "start" in args or "end" in args:
            raise ValueError("a filter narrows the last scan's hits: no start/end")
        if "type" in args:
            request["type"] = check_type(args["type"])
    else:
        request["value"] = check_number(args.get("value"))
        request["type"] = check_type(args.get("type"))
        if ("start" in args) != ("end" in args):
            raise ValueError("give both start and end, or neither (the title image's writable pages)")
        if "start" in args:
            request["start"] = check_address(args["start"], "start")
            request["end"] = check_address(args["end"], "end")
    for k in ("max", "tolerance"):
        if k in args:
            request[k] = check_number(args[k], k)
    if "max" in request and not 0 <= request["max"] <= 1000:
        raise ValueError("max: 0 to 1000")
    return control("scan_memory", timeout=300.0, **request)


def t_write_memory(args):
    addr = check_address(args.get("addr"))
    request = {"addr": addr}
    if "hex" in args:
        h = args["hex"]
        if not isinstance(h, str) or not re.fullmatch(r"(\s*[0-9a-fA-F]{2})+\s*", h):
            raise ValueError("hex: bytes as hexadecimal pairs, e.g. \"0e000000\"")
        if len(re.sub(r"\s", "", h)) > 512:
            raise ValueError("hex: at most 256 bytes")
        request["hex"] = h
    else:
        request["value"] = check_number(args.get("value"))
        request["type"] = check_type(args.get("type"))
    return control("write_memory", **request)


def t_get_position(args):
    return control("get_position")


def t_get_camera(args):
    return control("get_camera")


def t_set_camera(args):
    request = {}
    for k in ("yaw", "heading", "pitch", "hold_ms"):
        if k in args and args[k] is not None:
            request[k] = check_number(args[k], k)
    if args.get("degrees"):
        request["degrees"] = True
    if args.get("clear"):
        request["clear"] = True
    return control("set_camera", **request)


def t_teleport(args):
    x = check_number(args.get("x"), "x")
    y = check_number(args.get("y"), "y")
    request = {"x": x, "y": y}
    for k in ("z", "heading", "hold_frames"):
        if k in args and args[k] is not None:
            request[k] = check_number(args[k], k)
    return control("teleport", timeout=10.0, **request)


class Content:
    """A tool's MCP content as it is (not JSON text)."""

    def __init__(self, items):
        self.items = items


S = {"type": "object", "properties": {}, "additionalProperties": False}

TOOLS = [
    ("session_status", "Whether a VIctory game process runs, its run folder, the control port's hello, "
                       "BUILD-HOLD and STOP-RUN.", S, t_session_status),
    ("launch_session", "Start a play-coolfox Play-*.cmd launcher (refused while a game runs). "
                       "args default [\"x\"] (Series X). Use Play-mod1.cmd for the control port, Play-mod2.cmd for memory writes too, Play-mod3.cmd for bvh_no_hit, ambient and the clock/time scale switches.",
     {"type": "object", "properties": {
         "launcher": {"type": "string", "description": "e.g. Play-mod1.cmd"},
         "args": {"type": "array", "items": {"type": "string"}, "description": "e.g. [\"x\"] or [\"x\", \"-\", \"30\"]"}},
      "required": ["launcher"], "additionalProperties": False}, t_launch_session),
    ("stop_session", "End the running game: play-coolfox\\STOP-RUN (the rig's stop; its watcher ends it within ~5 s). "
                     "force=true kills the game process if nothing took it.",
     {"type": "object", "properties": {"force": {"type": "boolean"}}, "additionalProperties": False}, t_stop_session),
    ("get_stats", "The running session's numbers: fps, ms/frame, preparing ms, GPU wait, draws, VRAM used/budget, "
                  "process RAM, frames begun.", S, t_get_stats),
    ("list_switches", "The emulator switches that can change while the game runs, with values and choices.", S,
     t_list_switches),
    ("list_registry", "Every live switch with its default, all its choices, what it does and when it is live, "
                      "and the launch variables of the GPU crate with their values now (the switch registry).", S,
     t_list_registry),
    ("set_switch", "Change a live switch by name: list_switches gives every switch shown now with its value and "
                   "choices, list_registry what each does and its default. The value is one of its choices, or "
                   "for these a form beyond them: ambient (a share like 0.8, constant:<level> e.g. constant:100), "
                   "reflection_miss (grey:<level>), time_of_day (an hour 0-23 or hh:mm), time_scale (any 0.1 to "
                   "2.0), mesh_yz_old_only (16-digit shader hashes, comma-separated). A value is checked before "
                   "anything changes; a switch that is not live now (frame_cap before an uncapped launch, the "
                   "clock without its addresses) refuses and says why.",
     {"type": "object", "properties": {"name": {"type": "string"}, "value": {"type": "string"}},
      "required": ["name", "value"], "additionalProperties": False}, t_set_switch),
    ("set_time", "Set the game's clock (hour 0-23, optional minute): the time_of_day switch. Needs a launch with "
                 "VICTORY_CONTROL_WRITE=1 and the clock's offset in the local address file.",
     {"type": "object", "properties": {"hour": {"type": "integer", "minimum": 0, "maximum": 23},
                                       "minute": {"type": "integer", "minimum": 0, "maximum": 59}},
      "required": ["hour"], "additionalProperties": False}, t_set_time),
    ("set_time_scale", "Set the game's time scale (0.1 slow motion to 2.0; 1.0 normal): the time_scale switch. "
                       "Same needs as set_time.",
     {"type": "object", "properties": {"scale": {"type": "number", "minimum": 0.1, "maximum": 2.0}},
      "required": ["scale"], "additionalProperties": False}, t_set_time_scale),
    ("get_log_tail", "The last n lines of the run's victory.log, optionally only those containing filter.",
     {"type": "object", "properties": {"n": {"type": "integer", "minimum": 1, "maximum": 2000},
                                       "filter": {"type": "string"}}, "additionalProperties": False},
     t_get_log_tail),
    ("press_keys", "Press keys in the game one after another (each held hold_ms, default 200, gap_ms 100 apart): "
                   "letters, digits, Enter, Esc, Tab, Back, Up, Down, Left, Right, Space, LShift, LCtrl, F1-F12 (not F8).",
     {"type": "object", "properties": {"keys": {"type": "array", "items": {"type": "string"}},
                                       "hold_ms": {"type": "integer"}, "gap_ms": {"type": "integer"}},
      "required": ["keys"], "additionalProperties": False}, t_press_keys),
    ("capture_frames", "Capture our OWN presented frames (not the screen): the composed image read back from the "
                       "GPU before it reaches the swap chain or desktop, so no other window can appear. count 1-16, "
                       "every 1-8 presents, optional crop {x,y,w,h}. Lossless PNGs plus frames.json (frame number, "
                       "size, format, crop) in a new capture-* folder of the run folder; feed it to tools/flicker_meter.py. "
                       "Our menu panel is left out; the title's own interface plane is in (see title_interface_plane_included). "
                       "Taken after the title's own TAA/upscaling and DLSS Super Resolution (both are in the image); "
                       "frame generation's extra frames are not. Each frame also has flicker_counters (draw counts with a basis). "
                       "Needs a diagnostics build; otherwise an error (no screen fallback). Holds at most 400 MiB.",
     {"type": "object", "properties": {"count": {"type": "integer", "minimum": 1, "maximum": 16},
                                       "every": {"type": "integer", "minimum": 1, "maximum": 8},
                                       "crop": {"type": "object",
                                                "properties": {"x": {"type": "integer", "minimum": 0},
                                                               "y": {"type": "integer", "minimum": 0},
                                                               "w": {"type": "integer", "minimum": 1},
                                                               "h": {"type": "integer", "minimum": 1}},
                                                "required": ["x", "y", "w", "h"], "additionalProperties": False}},
      "additionalProperties": False}, t_capture_frames),
    ("screenshot", "WARNING: copies the SCREEN (the game window's area as the desktop shows it), so any window over "
                   "the game, including private ones, is in the picture. PNG in the run folder; returns its path "
                   "(inline=true also returns the image). Prefer capture_frames.",
     {"type": "object", "properties": {"inline": {"type": "boolean"}}, "additionalProperties": False}, t_screenshot),
    ("read_memory", "Read title memory (at most 64 KiB) as hex; '??' where a page cannot be read (never faults). "
                    "addr \"0x...\" or \"image+0x...\"; type (u8/u32/i32/f32) also decodes the values.",
     {"type": "object", "properties": {"addr": {"type": "string"}, "len": {"type": "integer", "minimum": 1, "maximum": 65536},
                                       "type": {"type": "string", "enum": list(TYPES)}},
      "required": ["addr"], "additionalProperties": False}, t_read_memory),
    ("scan_memory", "Scan title memory for a value (type u32 default, u8, i32, f32 with tolerance; naturally aligned). "
                    "Default range: the title image's writable pages (its globals); start/end for another range. "
                    "With filter (changed, unchanged, equals + value, increased, decreased) the last scan's hits are "
                    "narrowed instead. All hits are kept server-side; max (100, at most 1000) are listed.",
     {"type": "object", "properties": {"value": {"type": "number"}, "type": {"type": "string", "enum": list(TYPES)},
                                       "filter": {"type": "string", "enum": list(FILTERS)},
                                       "start": {"type": "string"}, "end": {"type": "string"},
                                       "max": {"type": "integer", "minimum": 0, "maximum": 1000},
                                       "tolerance": {"type": "number"}},
      "additionalProperties": False}, t_scan_memory),
    ("write_memory", "Write title memory: hex bytes, or value + type. Only in a launch with VICTORY_CONTROL_WRITE=1 "
                     "(Play-mod2.cmd), and only inside a line of the run folder's memory-write-allow.txt "
                     "(lines like 'image+0x1234:4', re-read at each write). Returns the bytes before and after.",
     {"type": "object", "properties": {"addr": {"type": "string"}, "hex": {"type": "string"},
                                       "value": {"type": "number"}, "type": {"type": "string", "enum": list(TYPES)}},
      "required": ["addr"], "additionalProperties": False}, t_write_memory),
    ("get_position", "Read the live local player world coordinates (x, y, z) and whether the teleport hook is active.",
     S, t_get_position),
    ("get_camera", "Follow camera absolute yaw/pitch (radians and degrees) as the native mouse hook last saw them, plus accumulated look deltas.",
     S, t_get_camera),
    ("set_camera", "Turn the camera to absolute yaw/pitch (radians, or degrees with degrees=true) through the mouse hook look block; "
                   "hold_ms keeps correcting against drift. clear=true cancels. Use after teleport to restore a saved view.",
     {"type": "object", "properties": {"yaw": {"type": "number"}, "pitch": {"type": "number"}, "degrees": {"type": "boolean"},
                                       "hold_ms": {"type": "integer", "minimum": 0, "maximum": 60000}, "clear": {"type": "boolean"}},
      "additionalProperties": False}, t_set_camera),
    ("teleport", "Teleport the local player ped to (x, y, optional z) on the main game thread. "
                 "If z is omitted, samples the world fallback heightmap (+3 m). "
                 "Optional heading (radians) and hold_frames (0..600) to pin while collision streams in.",
     {"type": "object", "properties": {"x": {"type": "number"}, "y": {"type": "number"},
                                       "z": {"type": "number"}, "heading": {"type": "number"},
                                       "hold_frames": {"type": "integer", "minimum": 0, "maximum": 600}},
      "required": ["x", "y"], "additionalProperties": False}, t_teleport),
]
BY_NAME = {t[0]: t for t in TOOLS}


def tools_list():
    return {"tools": [{"name": n, "description": d, "inputSchema": schema} for n, d, schema, _ in TOOLS]}


def call_tool(params):
    name = params.get("name")
    args = params.get("arguments") or {}
    if name not in BY_NAME:
        raise RpcError(-32602, f"unknown tool {name!r}")
    if not isinstance(args, dict):
        raise RpcError(-32602, "arguments must be an object")
    try:
        result = BY_NAME[name][3](args)
    except (ValueError, ControlError, OSError) as e:
        return {"content": [{"type": "text", "text": str(e)}], "isError": True}
    if isinstance(result, Content):
        return {"content": result.items, "isError": False}
    return {"content": [{"type": "text", "text": json.dumps(result, indent=1)}], "isError": False}


class RpcError(Exception):
    def __init__(self, code, message):
        super().__init__(message)
        self.code = code
        self.message = message


def handle(message):
    """The reply to one JSON-RPC message (a dict), or None for a
    notification."""
    if not isinstance(message, dict) or message.get("jsonrpc") != "2.0" or not isinstance(message.get("method"), str):
        return {"jsonrpc": "2.0", "id": message.get("id") if isinstance(message, dict) else None,
                "error": {"code": -32600, "message": "invalid request"}}
    method = message["method"]
    is_request = "id" in message
    params = message.get("params") or {}
    try:
        if method == "initialize":
            asked = params.get("protocolVersion") if isinstance(params, dict) else None
            result = {"protocolVersion": asked if isinstance(asked, str) else PROTOCOL,
                      "capabilities": {"tools": {"listChanged": False}},
                      "serverInfo": SERVER,
                      "instructions": "Drive a VIctory (console emulator) session: launch_session Play-mod1.cmd, "
                                      "get_stats, set_switch, press_keys, capture_frames, stop_session; Play-mod2.cmd adds "
                                      "read_memory/scan_memory/write_memory. One game at a time."}
        elif method == "ping":
            result = {}
        elif method == "tools/list":
            result = tools_list()
        elif method == "tools/call":
            if not isinstance(params, dict):
                raise RpcError(-32602, "params must be an object")
            result = call_tool(params)
        elif method.startswith("notifications/"):
            return None
        else:
            raise RpcError(-32601, f"method not found: {method}")
    except RpcError as e:
        return {"jsonrpc": "2.0", "id": message.get("id"), "error": {"code": e.code, "message": e.message}} if is_request else None
    if not is_request:
        return None
    return {"jsonrpc": "2.0", "id": message["id"], "result": result}


def handle_line(line):
    """The reply line to one input line ('' for none)."""
    line = line.strip().lstrip("\ufeff").strip()
    if not line:
        return ""
    try:
        message = json.loads(line)
    except ValueError:
        return json.dumps({"jsonrpc": "2.0", "id": None, "error": {"code": -32700, "message": "parse error"}})
    if isinstance(message, list):
        replies = [r for r in (handle(m) for m in message) if r is not None]
        return json.dumps(replies) if replies else ""
    reply = handle(message)
    return json.dumps(reply) if reply is not None else ""


def main():
    stdin = io.TextIOWrapper(sys.stdin.buffer, encoding="utf-8")
    out = sys.stdout.buffer
    for line in stdin:
        try:
            reply = handle_line(line)
        except Exception as e:  # never let one message end the server
            log("internal error:", repr(e))
            reply = json.dumps({"jsonrpc": "2.0", "id": None, "error": {"code": -32603, "message": "internal error"}})
        if reply:
            out.write(reply.encode("utf-8") + b"\n")
            out.flush()


if __name__ == "__main__":
    main()
