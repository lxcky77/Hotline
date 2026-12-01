//! The control port (`VICTORY_CONTROL=1`): JSON lines on 127.0.0.1 only
//! (`VICTORY_CONTROL_PORT`, 47800), for agents (`tools\victory-mcp`). One
//! client at a time on this thread of its own; a client idle for 30 s, or a
//! line longer than 64 KiB, is dropped. Nothing here takes a lock the
//! presenting or submitting threads hold for long: the numbers are atomics
//! the frame line stores, the switches atomics, the keys a list the input
//! poll reads, and a screenshot is the screen's copy of the window (GDI),
//! not the title's frames: it shows whatever is on the screen over the
//! game, including other windows. `capture_frames` is the private way.
//!
//! A request is one object a line: `{"id": any, "cmd": "<name>", ...}`, and
//! the reply `{"id": .., "ok": true, "result": ..}` or `{"id": .., "ok":
//! false, "error": "<why>"}`. Commands:
//! - `get_stats`: the menu's numbers;
//! - `list_switches`; `set_switch` {`name`, `value`}: only the live ones
//!   (v3: also `bvh_no_hit`, `ambient`, `dump_next_frame`, and
//!   `time_of_day` / `time_scale` where `super::clock` shows them; a hidden
//!   one is not listed and refused), in the switch index's order
//!   (`crate::switches`);
//! - `list_registry`: every live switch with its default, all its choices,
//!   what it does and when it is live, and the launch variables declared in
//!   this crate with their values now;
//! - `get_log_tail` {`n` (50, at most 2000), `filter` (a substring)}: from
//!   the run's log (`VICTORY_CONTROL_LOG`, else `VICTORY_RUN_DIR\victory.log`);
//! - `press_keys` {`keys`: ["Enter", "A"] or "Enter,A", `hold_ms` (200),
//!   `gap_ms` (100)}: through the scripted keys' path (`VICTORY_KEYS`);
//! - `screenshot`: WARNING, it copies the SCREEN (GDI BitBlt of the window's
//!   area, with CAPTUREBLT): any window over the game, a private one too, is
//!   in the picture. A PNG in the run folder (`VICTORY_RUN_DIR`, else beside
//!   the exe); its path. Use `capture_frames` to see only our own output;
//! - `capture_frames` {`count` (1, 1-16), `every` (1, 1-8 presents), `crop`
//!   as `x`,`y`,`w`,`h` (all four, else the whole frame)}: our composed
//!   image read back from the GPU in the present, before the swap chain
//!   (`crate::grab`); never the screen, a window or the desktop. Without
//!   that readback (no diagnostics build, a non-8-bit format) it is an
//!   error, with no screen fallback. Lossless PNGs and `frames.json`
//!   (frame number, size, format, crop) go in a new `capture-<secs>-<n>`
//!   folder of the run folder. Our menu panel is not in them; the title's
//!   own interface plane is when `composed` is true. The title's own
//!   temporal anti-aliasing and upscaling (FidelityFX), and ours (DLSS
//!   Super Resolution, which runs in place of the title's FidelityFX
//!   dispatch inside the title's own command list: `streamline::upscale`),
//!   come BEFORE this point and are IN the frames. Only frame generation's
//!   extra frames (made inside the swap chain's Present) and the desktop's
//!   own composition come after and are not. Each frame's entry also has
//!   `flicker_counters` (draw counts, `crate::flicker`) with a `basis` that
//!   says which lists they cover. At most 400 MiB of RGB is held per request;
//! - `read_memory` {`addr`, `len` (64, at most 64 KiB)}: title memory as
//!   hex (`??` where a page cannot be read);
//! - `scan_memory` {`value`, `type` (u8/u32/i32/f32), `start`/`end` (else
//!   the image's writable pages), `max`}: a new scan; or {`filter`
//!   (changed/unchanged/equals/increased/decreased), `value`}: the last
//!   scan's hits narrowed. All hits are kept, `max` (100, at most 1000)
//!   shown;
//! - `write_memory` {`addr`, `hex` | `value` + `type`}: only with
//!   `VICTORY_CONTROL_WRITE=1` and inside the allow-list (`memory`);
//! - `get_position`: the player's x, y, z; `teleport` {`x`, `y`, `z`?,
//!   `heading`? (radians, default 0: the ped's facing), `hold_frames`?};
//! - `get_camera`: the follow camera's absolute `yaw` (heading) and `pitch`
//!   in radians (and degrees) as the native mouse hook last saw them
//!   (`valid` false until the hook has; needs `VICTORY_NATIVE_MOUSE` on),
//!   `accum_yaw`/`accum_pitch` (all look deltas summed since the first look
//!   call: a relative value that also moves with the pad), `looks` (look
//!   calls seen), `locked` (a `set_camera` still being applied);
//! - `set_camera` {`yaw` | `heading`, `pitch`, `degrees` (false), `hold_ms`
//!   (0), `clear`}: turns the camera to those absolute angles by injecting
//!   the missing delta through the mouse hook's look block (once per new
//!   observation, learning the block's sign from the first correction), and
//!   with `hold_ms` keeps correcting for about that long (16 ms a look call)
//!   against drift (the title's follow camera falling in behind a walking
//!   player). `pitch` alone or `yaw` alone leaves the other as it is.
//!   `clear` true drops a pending one. Pair it with `teleport`: move, then
//!   `set_camera` with the angles `get_camera` gave before;
//! - `hello`: the run folder, the log's path, the port's version, the
//!   image's base and whether writes are on.

use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::json::{self, Value, n, obj, s};

/// The default port.
pub(crate) const PORT: u16 = 47800;
/// The protocol's version, said by `hello`.
const VERSION: u32 = 3;
const LONGEST_LINE: u64 = 64 << 10;
const IDLE: Duration = Duration::from_secs(30);

/// `VICTORY_CONTROL_PORT`'s value: a port from 1024 up, else [`PORT`].
pub(crate) fn port(value: Option<&str>) -> u16 {
    value.and_then(|v| v.trim().parse::<u16>().ok()).filter(|&p| p >= 1024).unwrap_or(PORT)
}

/// Listens and answers, one client after the other.
pub(crate) fn serve(port: u16) {
    let listener = match TcpListener::bind(("127.0.0.1", port)) {
        Ok(l) => l,
        Err(e) => {
            tracing::warn!(port, error = %e, "control port: cannot listen (VICTORY_CONTROL)");
            return;
        }
    };
    tracing::info!(port, "control port listening on 127.0.0.1 (VICTORY_CONTROL=1)");
    for conn in listener.incoming() {
        let Ok(stream) = conn else { continue };
        if let Err(e) = client(stream) {
            tracing::debug!(error = %e, "control port: client dropped");
        }
    }
}

fn client(stream: TcpStream) -> std::io::Result<()> {
    stream.set_read_timeout(Some(IDLE))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    let _ = stream.set_nodelay(true);
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut writer = stream;
    // A client speaks JSON lines, so its first byte is `{`. Anything else (an
    // HTTP request from a web page: `POST`, `GET`, `Host:`) is closed
    // without an answer and without reading on, so no command in a body runs.
    match reader.fill_buf()?.first() {
        Some(b'{') => {}
        _ => return Ok(()),
    }
    loop {
        let mut line = Vec::new();
        let read = reader.by_ref().take(LONGEST_LINE).read_until(b'\n', &mut line)?;
        if read == 0 {
            return Ok(());
        }
        if line.last() != Some(&b'\n') && read as u64 >= LONGEST_LINE {
            let reply = refused(&Value::Null, "line longer than 64 KiB");
            writer.write_all(reply.as_bytes())?;
            return Ok(());
        }
        let text = String::from_utf8_lossy(&line);
        if text.trim().is_empty() {
            continue;
        }
        let reply = handle(&text);
        writer.write_all(reply.as_bytes())?;
        writer.flush()?;
    }
}

fn refused(id: &Value, why: &str) -> String {
    obj(vec![("id", id.clone()), ("ok", Value::Bool(false)), ("error", s(why))]).to_json() + "\n"
}

/// The reply to one request line (with its newline).
pub(crate) fn handle(line: &str) -> String {
    let request = match json::parse(line.trim()) {
        Ok(v @ Value::Obj(_)) => v,
        Ok(_) => return refused(&Value::Null, "a request is a JSON object"),
        Err(e) => return refused(&Value::Null, &format!("not JSON: {e}")),
    };
    let id = request.get("id").cloned().unwrap_or(Value::Null);
    let Some(cmd) = request.get("cmd").and_then(Value::as_str) else {
        return refused(&id, "no \"cmd\"");
    };
    match command(cmd, &request) {
        Ok(result) => obj(vec![("id", id), ("ok", Value::Bool(true)), ("result", result)]).to_json() + "\n",
        Err(why) => refused(&id, &why),
    }
}

fn command(cmd: &str, request: &Value) -> Result<Value, String> {
    let text = |key: &str| request.get(key).and_then(Value::as_str);
    let number = |key: &str| request.get(key).and_then(Value::as_f64);
    match cmd {
        "hello" => Ok(obj(vec![
            ("version", n(VERSION)),
            ("pid", n(std::process::id())),
            ("run_dir", run_dir().map_or(Value::Null, |p| s(p.display().to_string()))),
            ("log", log_path().map_or(Value::Null, |p| s(p.display().to_string()))),
            ("menu", Value::Bool(super::menu_on())),
            (
                "image",
                super::memory::image().map_or(Value::Null, |(base, size)| {
                    obj(vec![("base", s(super::memory::hex(base))), ("size", s(super::memory::hex(size)))])
                }),
            ),
            ("memory_write", Value::Bool(super::memory::write_on())),
            ("allow_list", super::memory::allow_path().map_or(Value::Null, |p| s(p.display().to_string()))),
        ])),
        "read_memory" => super::memory::read_command(request),
        "scan_memory" => super::memory::scan_command(request),
        "write_memory" => super::memory::write_command(request),
        "get_position" => Ok(get_position()),
        "teleport" => teleport_command(request),
        "get_camera" => Ok(get_camera()),
        "set_camera" => set_camera_command(request),
        "get_stats" => Ok(super::stats().json()),
        "list_switches" => Ok(switches()),
        "list_registry" => Ok(registry()),
        "set_switch" => {
            let name = text("name").ok_or("set_switch needs \"name\"")?;
            let value = match request.get("value") {
                Some(Value::Str(v)) => v.clone(),
                Some(Value::Num(v)) => format!("{v}"),
                Some(Value::Bool(b)) => u8::from(*b).to_string(),
                _ => return Err("set_switch needs \"value\"".into()),
            };
            super::set_switch(name, &value)?;
            Ok(obj(vec![("name", s(name)), ("value", s(super::switch_value(name).unwrap_or_default()))]))
        }
        "get_log_tail" => {
            let lines = number("n").map_or(50, |v| v.clamp(1.0, 2000.0) as usize);
            let path = log_path().ok_or("no log known: VICTORY_RUN_DIR (or VICTORY_CONTROL_LOG) is not set")?;
            let found = tail(&path, lines, text("filter")).map_err(|e| format!("{}: {e}", path.display()))?;
            Ok(obj(vec![("log", s(path.display().to_string())), ("lines", Value::Arr(found.into_iter().map(Value::Str).collect()))]))
        }
        "press_keys" => {
            let names: Vec<String> = match request.get("keys") {
                Some(Value::Str(list)) => list.split(',').map(str::to_owned).collect(),
                Some(Value::Arr(items)) => items.iter().map(|v| v.as_str().unwrap_or("?").to_owned()).collect(),
                _ => return Err("press_keys needs \"keys\": [\"Enter\", ...] or \"Enter,A\"".into()),
            };
            let keys = parse_keys(&names)?;
            let hold = Duration::from_millis(number("hold_ms").map_or(200, |v| v.clamp(20.0, 5000.0) as u64));
            let gap = Duration::from_millis(number("gap_ms").map_or(100, |v| v.clamp(0.0, 5000.0) as u64));
            let took = super::press(&keys, hold, gap);
            Ok(obj(vec![("keys", n(keys.len() as f64)), ("takes_ms", n(took.as_millis() as f64))]))
        }
        "screenshot" => screenshot().map(|path| obj(vec![("path", s(path.display().to_string()))])),
        "capture_frames" => capture_frames(request),
        other => Err(format!(
            "unknown cmd {other:?} (hello, get_stats, list_switches, list_registry, set_switch, get_log_tail, press_keys, screenshot, capture_frames, read_memory, scan_memory, write_memory, get_position, teleport, get_camera, set_camera)"
        )),
    }
}

fn get_position() -> Value {
    let hooked = victory_core::teleport::is_hooked();
    match victory_core::teleport::live_pos() {
        Some((x, y, z)) => obj(vec![
            ("hooked", Value::Bool(hooked)),
            ("valid", Value::Bool(true)),
            ("x", n(f64::from(x))),
            ("y", n(f64::from(y))),
            ("z", n(f64::from(z))),
        ]),
        None => obj(vec![
            ("hooked", Value::Bool(hooked)),
            ("valid", Value::Bool(false)),
            ("x", Value::Null),
            ("y", Value::Null),
            ("z", Value::Null),
        ]),
    }
}

fn get_camera() -> Value {
    let o = victory_core::camera::observed();
    let (yaw, pitch) = o.angles.map_or((Value::Null, Value::Null), |(h, p)| (n(f64::from(h)), n(f64::from(p))));
    let (yaw_deg, pitch_deg) = o
        .angles
        .map_or((Value::Null, Value::Null), |(h, p)| (n(f64::from(h.to_degrees())), n(f64::from(p.to_degrees()))));
    obj(vec![
        ("valid", Value::Bool(o.angles.is_some())),
        ("yaw", yaw),
        ("pitch", pitch),
        ("yaw_deg", yaw_deg),
        ("pitch_deg", pitch_deg),
        ("accum_yaw", n(f64::from(o.accum.0))),
        ("accum_pitch", n(f64::from(o.accum.1))),
        ("observations", n(o.seq as f64)),
        ("looks", n(o.looks as f64)),
        ("locked", Value::Bool(victory_core::camera::is_locked())),
    ])
}

/// `set_camera`'s target `(yaw, pitch)` in radians from the request; a
/// missing one is `None` (kept as it is).
pub(crate) fn camera_target(request: &Value) -> Result<(Option<f32>, Option<f32>), String> {
    let degrees = matches!(request.get("degrees"), Some(Value::Bool(true)));
    let angle = |keys: &[&str]| -> Result<Option<f32>, String> {
        for k in keys {
            match request.get(k) {
                None | Some(Value::Null) => {}
                Some(Value::Num(v)) if v.is_finite() => {
                    let r = if degrees { v.to_radians() } else { *v };
                    return Ok(Some(r as f32));
                }
                Some(_) => return Err(format!("{k} must be a finite number")),
            }
        }
        Ok(None)
    };
    let yaw = angle(&["yaw", "heading"])?;
    let pitch = angle(&["pitch"])?;
    if let Some(p) = pitch
        && p.abs() > 1.6
    {
        return Err("pitch must be within -1.6..=1.6 radians".into());
    }
    Ok((yaw, pitch))
}

fn set_camera_command(request: &Value) -> Result<Value, String> {
    if matches!(request.get("clear"), Some(Value::Bool(true))) {
        victory_core::camera::clear();
        return Ok(get_camera());
    }
    let (yaw, pitch) = camera_target(request)?;
    if yaw.is_none() && pitch.is_none() {
        return Err("set_camera needs \"yaw\" and/or \"pitch\" (or \"clear\": true)".into());
    }
    let hold_ms = match request.get("hold_ms") {
        None | Some(Value::Null) => 0,
        Some(Value::Num(v)) if v.is_finite() && *v >= 0.0 => (*v as u32).min(60_000),
        Some(_) => return Err("hold_ms must be a non-negative number (0..=60000)".into()),
    };
    let o = victory_core::camera::observed();
    let Some((cur_yaw, cur_pitch)) = o.angles else {
        return Err("camera angles not seen yet (native mouse hook off, or no camera update since launch)".into());
    };
    victory_core::camera::set(yaw.unwrap_or(cur_yaw), pitch.unwrap_or(cur_pitch), hold_ms, None);
    Ok(get_camera())
}

fn teleport_command(request: &Value) -> Result<Value, String> {
    if !victory_core::teleport::is_hooked() {
        return Err("teleport hook is not active (requires VICTORY_CONTROL_WRITE=1 on supported build)".into());
    }
    let x = request.get("x").and_then(Value::as_f64).ok_or("teleport needs \"x\" and \"y\"")?;
    let y = request.get("y").and_then(Value::as_f64).ok_or("teleport needs \"x\" and \"y\"")?;
    if !x.is_finite() || x.abs() > 130_000.0 || !y.is_finite() || y.abs() > 130_000.0 {
        return Err("x and y must be finite coordinates within -130000..=130000".into());
    }
    let z = match request.get("z") {
        None | Some(Value::Null) => None,
        Some(Value::Num(v)) if v.is_finite() && (-500.0..=10_000.0).contains(v) => Some(*v as f32),
        Some(_) => return Err("z must be a finite number in -500..=10000".into()),
    };
    let heading = match request.get("heading") {
        None | Some(Value::Null) => 0.0f32,
        Some(Value::Num(v)) if v.is_finite() => *v as f32,
        Some(_) => return Err("heading must be a finite number".into()),
    };
    let hold_frames = match request.get("hold_frames") {
        None | Some(Value::Null) => {
            if let Some((cx, cy, _)) = victory_core::teleport::live_pos()
                && (x - f64::from(cx)).hypot(y - f64::from(cy)) > 300.0
            {
                45
            } else {
                0
            }
        }
        Some(Value::Num(v)) if v.is_finite() && *v >= 0.0 => (*v as u32).min(600),
        Some(_) => return Err("hold_frames must be a non-negative number (0..=600)".into()),
    };
    let seq = victory_core::teleport::submit(x as f32, y as f32, z, heading, hold_frames);
    match victory_core::teleport::wait_for(seq, Duration::from_secs(4)) {
        Some(Ok((tx, ty, tz))) => Ok(obj(vec![
            ("x", n(f64::from(tx))),
            ("y", n(f64::from(ty))),
            ("z", n(f64::from(tz))),
            ("hold_frames", n(f64::from(hold_frames))),
        ])),
        Some(Err(why)) => Err(why),
        None => Err("timed out waiting for main game tick".into()),
    }
}

/// Key names to codes; at most 32 keys, all known, or none at all.
pub(crate) fn parse_keys(names: &[String]) -> Result<Vec<u8>, String> {
    if names.is_empty() || names.len() > 32 {
        return Err("press_keys takes 1 to 32 keys".into());
    }
    names
        .iter()
        .map(|name| {
            super::key_code(name).ok_or_else(|| {
                format!("key {name:?} not known (a letter, a digit, Enter, Esc, Tab, Back, Up, Down, Left, Right, Space, LShift, LCtrl, F1-F12 but F8)")
            })
        })
        .collect()
}

/// `list_switches`: the switches shown now, in the index's order, each
/// with its value now, the choices on offer and whether it can change now.
fn switches() -> Value {
    Value::Arr(
        super::SWITCHES
            .iter()
            .filter(|sw| sw.entry.shown())
            .map(|sw| {
                obj(vec![
                    ("name", s(sw.name)),
                    ("var", s(sw.var)),
                    ("value", s(sw.entry.value())),
                    ("choices", Value::Arr(sw.entry.offered().iter().map(|c| s(*c)).collect())),
                    ("live", Value::Bool(sw.entry.live())),
                ])
            })
            .collect(),
    )
}

/// `list_registry`: every live switch with what `list_switches` gives and
/// its default, every choice, what it does, when it is live and whether it
/// is shown now; and this crate's launch variables, each with its value now
/// (`null`: not set). The other crates' launch variables are in the docs
/// the registry writes (`crate::switches`).
fn registry() -> Value {
    let switches = super::SWITCHES
        .iter()
        .map(|sw| {
            let e = sw.entry;
            obj(vec![
                ("name", s(sw.name)),
                ("var", s(sw.var)),
                ("value", s(e.value())),
                ("default", s(e.default())),
                ("choices", Value::Arr(e.offered().iter().map(|c| s(*c)).collect())),
                ("all_choices", Value::Arr(sw.choices.iter().map(|c| s(*c)).collect())),
                ("live", Value::Bool(e.live())),
                ("when", s(e.when())),
                ("shown", Value::Bool(e.shown())),
                ("what", s(e.what())),
            ])
        })
        .collect();
    let launch = crate::switches::LAUNCH
        .iter()
        .map(|l| {
            obj(vec![
                ("var", s(l.var)),
                ("value", std::env::var(l.var).map_or(Value::Null, s)),
                ("default", s(l.default)),
                ("what", s(l.what)),
                ("file", s(l.file)),
            ])
        })
        .collect();
    obj(vec![("switches", Value::Arr(switches)), ("launch", Value::Arr(launch))])
}

victory_core::launch_var!("VICTORY_RUN_DIR", "", "The run folder: the log, screenshots, captures (unset: beside the exe)");

fn run_dir() -> Option<PathBuf> {
    std::env::var_os("VICTORY_RUN_DIR").map(PathBuf::from)
}

victory_core::launch_var!("VICTORY_CONTROL_LOG", "", "The log get_log_tail reads (unset: victory.log in VICTORY_RUN_DIR)");

fn log_path() -> Option<PathBuf> {
    std::env::var_os("VICTORY_CONTROL_LOG").map(PathBuf::from).or_else(|| run_dir().map(|d| d.join("victory.log")))
}

/// The last `lines` lines of the file at `path` that hold `filter` (all
/// without one), from at most its last 8 MB; each cut at 2,000 characters.
pub(crate) fn tail(path: &Path, lines: usize, filter: Option<&str>) -> std::io::Result<Vec<String>> {
    const MOST: u64 = 8 << 20;
    const LONGEST: usize = 2000;
    let mut file = std::fs::File::open(path)?;
    let len = file.metadata()?.len();
    let from = len.saturating_sub(MOST);
    file.seek(SeekFrom::Start(from))?;
    let mut bytes = Vec::with_capacity((len - from) as usize);
    file.take(MOST).read_to_end(&mut bytes)?;
    let text = String::from_utf8_lossy(&bytes);
    let mut all: Vec<&str> = text.lines().collect();
    // A line cut by the start of the window is not whole.
    if from > 0 && !all.is_empty() {
        all.remove(0);
    }
    let picked: Vec<String> = all
        .iter()
        .rev()
        .filter(|l| filter.is_none_or(|f| l.contains(f)))
        .take(lines)
        .map(|l| l.chars().take(LONGEST).collect())
        .collect();
    Ok(picked.into_iter().rev().collect())
}

/// `capture_frames`: our own composed frames, read back in the present.
fn capture_frames(request: &Value) -> Result<Value, String> {
    let number = |key: &str| request.get(key).and_then(Value::as_f64);
    let crop = match request.get("crop") {
        Some(c @ Value::Obj(_)) => ["x", "y", "w", "h"].map(|k| c.get(k).and_then(Value::as_f64)),
        Some(Value::Null) | None => ["x", "y", "w", "h"].map(number),
        Some(_) => return Err("crop is an object {x, y, w, h}".into()),
    };
    let req = crate::grab::parse_request(number("count"), number("every"), crop)?;
    #[cfg(not(feature = "diagnostics"))]
    {
        let _ = req;
        Err("capture_frames needs a diagnostics build (it reads our own frame back); the screenshot command copies the screen instead and is not used as a fallback".into())
    }
    #[cfg(feature = "diagnostics")]
    {
        let dir = run_dir()
            .or_else(|| std::env::current_exe().ok().and_then(|p| p.parent().map(Path::to_path_buf)))
            .unwrap_or_default();
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
        let folder = dir.join(format!("capture-{secs}-{}", N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
        let rx = crate::grab::start(req)?;
        // Flicker counters for the frames taken; ends when this returns.
        let flicker = crate::flicker::Capture::begin(crate::queue::presented());
        // Frames can only come when the title presents; wait a bounded time.
        let wait = Duration::from_secs(30 + u64::from(req.count) * u64::from(req.every) * 2);
        let taken = match rx.recv_timeout(wait) {
            Ok(Ok(frames)) => frames,
            Ok(Err(why)) => return Err(why),
            Err(_) => {
                crate::grab::cancel();
                return Err(format!("no frames after {} s: is the title presenting?", wait.as_secs()));
            }
        };
        let numbers: Vec<u64> = taken.iter().map(|t| t.frame).collect();
        let counters = flicker.reports(&numbers);
        let thin = crate::list::thin::on();
        std::fs::create_dir_all(&folder).map_err(|e| format!("{}: {e}", folder.display()))?;
        let mut files = Vec::new();
        let mut meta = Vec::new();
        for (i, t) in taken.iter().enumerate() {
            let name = format!("cap-{i:02}-f{}.png", t.frame);
            let png = crate::capture::png(t.crop.w, t.crop.h, &t.rgb);
            std::fs::write(folder.join(&name), png).map_err(|e| format!("{name}: {e}"))?;
            files.push(s(folder.join(&name).display().to_string()));
            meta.push(obj(vec![
                ("file", s(name)),
                ("index", n(i as u32)),
                ("frame", n(t.frame as f64)),
                ("width", n(t.crop.w)),
                ("height", n(t.crop.h)),
                ("source_width", n(t.source_width)),
                ("source_height", n(t.source_height)),
                ("format", s(t.format)),
                ("crop", obj(vec![("x", n(t.crop.x)), ("y", n(t.crop.y)), ("w", n(t.crop.w)), ("h", n(t.crop.h))])),
                ("title_interface_plane_included", Value::Bool(t.composed)),
                ("flicker_counters", counters.get(i).and_then(|c| json::parse(&c.to_json(thin)).ok()).unwrap_or(Value::Null)),
            ]));
        }
        let index = obj(vec![
            (
                "source",
                s("our composed image, read back from the GPU in the present before the swap chain; not the screen"),
            ),
            ("our_menu_panel_included", Value::Bool(false)),
            (
                "captured_after",
                s("the title's temporal AA and upscaling, and DLSS Super Resolution if on; frame generation's extra frames are not in these images"),
            ),
            ("every", n(req.every)),
            ("frames", Value::Arr(meta)),
        ]);
        std::fs::write(folder.join("frames.json"), index.to_json()).map_err(|e| format!("frames.json: {e}"))?;
        Ok(obj(vec![
            ("folder", s(folder.display().to_string())),
            ("index", s(folder.join("frames.json").display().to_string())),
            ("count", n(files.len() as u32)),
            ("files", Value::Arr(files)),
            ("our_menu_panel_included", Value::Bool(false)),
        ]))
    }
}

/// The title's window as the screen shows it, saved; its path. This
/// copies the SCREEN: windows over the game are in it.
fn screenshot() -> Result<PathBuf, String> {
    let hwnd = super::game_window();
    if hwnd == 0 {
        return Err("no game window yet".into());
    }
    let (w, h, rgb) = grab(hwnd)?;
    let first = &rgb[..3];
    let one_colour = rgb.chunks_exact(3).all(|p| p == first);
    let dir = run_dir()
        .or_else(|| std::env::current_exe().ok().and_then(|p| p.parent().map(Path::to_path_buf)))
        .unwrap_or_default();
    static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let shot = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    #[cfg(feature = "diagnostics")]
    let (bytes, ext) = (crate::capture::png(w, h, &rgb), "png");
    #[cfg(not(feature = "diagnostics"))]
    let (bytes, ext) = (bmp(w, h, &rgb), "bmp");
    let path = dir.join(format!("shot-{secs}-{shot}.{ext}"));
    std::fs::write(&path, bytes).map_err(|e| format!("{}: {e}", path.display()))?;
    if one_colour {
        return Err(format!(
            "the capture is one colour ({first:?}): the screen did not show the window (minimised or covered?); saved anyway at {}",
            path.display()
        ));
    }
    Ok(path)
}

/// A BMP of RGB rows, for builds without the PNG writer (`crate::capture`).
#[cfg(not(feature = "diagnostics"))]
fn bmp(w: u32, h: u32, rgb: &[u8]) -> Vec<u8> {
    let row = (w as usize * 3).next_multiple_of(4);
    let size = 54 + row * h as usize;
    let mut out = Vec::with_capacity(size);
    out.extend(b"BM");
    out.extend((size as u32).to_le_bytes());
    out.extend([0u8; 4]);
    out.extend(54u32.to_le_bytes());
    out.extend(40u32.to_le_bytes());
    out.extend((w as i32).to_le_bytes());
    out.extend((-(h as i32)).to_le_bytes());
    out.extend(1u16.to_le_bytes());
    out.extend(24u16.to_le_bytes());
    out.extend([0u8; 24]);
    for line in rgb.chunks_exact(w as usize * 3) {
        for p in line.chunks_exact(3) {
            out.extend([p[2], p[1], p[0]]);
        }
        out.resize(out.len() + row - w as usize * 3, 0);
    }
    out
}

/// The window's client area from the screen (what the compositor shows),
/// as RGB rows.
fn grab(hwnd: usize) -> Result<(u32, u32, Vec<u8>), String> {
    use windows_sys::Win32::Foundation::{POINT, RECT};
    use windows_sys::Win32::Graphics::Gdi::*;
    use windows_sys::Win32::UI::WindowsAndMessaging::GetClientRect;
    let hwnd = hwnd as windows_sys::Win32::Foundation::HWND;
    // SAFETY: GDI calls on the screen and objects of our own, each made
    // object let go before returning; the bits buffer is the size asked.
    unsafe {
        let mut client: RECT = std::mem::zeroed();
        if GetClientRect(hwnd, &mut client) == 0 {
            return Err("the game window is gone".into());
        }
        let mut corner = POINT { x: 0, y: 0 };
        ClientToScreen(hwnd, &mut corner);
        let (w, h) = (client.right - client.left, client.bottom - client.top);
        if w <= 0 || h <= 0 || w > 16384 || h > 16384 {
            return Err(format!("the game window has no picture to take ({w}x{h}: minimised?)"));
        }
        let screen = GetDC(std::ptr::null_mut());
        let memory = CreateCompatibleDC(screen);
        let bitmap = CreateCompatibleBitmap(screen, w, h);
        let old = SelectObject(memory, bitmap);
        let copied = BitBlt(memory, 0, 0, w, h, screen, corner.x, corner.y, SRCCOPY | CAPTUREBLT);
        SelectObject(memory, old);
        let mut info: BITMAPINFO = std::mem::zeroed();
        info.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
        info.bmiHeader.biWidth = w;
        info.bmiHeader.biHeight = -h;
        info.bmiHeader.biPlanes = 1;
        info.bmiHeader.biBitCount = 32;
        info.bmiHeader.biCompression = BI_RGB;
        let mut bgra = vec![0u8; w as usize * h as usize * 4];
        let rows = GetDIBits(screen, bitmap, 0, h as u32, bgra.as_mut_ptr().cast(), &mut info, DIB_RGB_COLORS);
        DeleteObject(bitmap);
        DeleteDC(memory);
        ReleaseDC(std::ptr::null_mut(), screen);
        if copied == 0 || rows != h {
            return Err("the screen would not give the window's picture".into());
        }
        let rgb = bgra.chunks_exact(4).flat_map(|p| [p[2], p[1], p[0]]).collect();
        Ok((w as u32, h as u32, rgb))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What a client that sends `bytes` gets back (all of it, until the port
    /// closes the connection), through a real loopback connection.
    fn exchange(bytes: &[u8]) -> Vec<u8> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let _ = client(stream);
        });
        let mut c = TcpStream::connect(addr).unwrap();
        c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        c.write_all(bytes).unwrap();
        c.shutdown(std::net::Shutdown::Write).unwrap();
        let mut got = Vec::new();
        let _ = c.read_to_end(&mut got);
        server.join().unwrap();
        got
    }

    /// A web page can reach 127.0.0.1 with a form POST or a request line; a
    /// valid command in the body or after a header line must not run: the
    /// port closes without a byte of answer. (Must fail if the guard is gone:
    /// the same command as a bare JSON line is answered, below.)
    #[test]
    fn an_http_request_cannot_deliver_a_command() {
        let command = r#"{"id":1,"cmd":"set_switch","name":"no_such_switch","value":"1"}"#;
        let post = format!(
            "POST / HTTP/1.1\r\nHost: 127.0.0.1:47800\r\nContent-Type: text/plain\r\nContent-Length: {}\r\n\r\n{command}\n",
            command.len()
        );
        let get = format!("GET / HTTP/1.1\r\nHost: x\r\n\r\n{command}\n");
        let host = format!("Host: x\r\n{command}\n");
        let blank = format!("\n{command}\n");
        let space = format!(" {command}\n");
        for request in [post, get, host, blank, space] {
            assert!(exchange(request.as_bytes()).is_empty(), "answered: {request:?}");
        }
        assert!(exchange(b"").is_empty());
        // The same command as a bare JSON line is answered (it is refused as
        // a command, not dropped): the guard is what the others hit.
        assert!(!exchange(format!("{command}\n").as_bytes()).is_empty());
    }

    /// Control: a JSON client (the MCP tool sends `json.dumps(request) + "\n"`)
    /// is answered, one line a request.
    #[test]
    fn a_json_line_client_is_answered() {
        let got = exchange(b"{\"id\": 7, \"cmd\": \"hello\"}\n{\"id\": 8, \"cmd\": \"nope\"}\n");
        let text = String::from_utf8(got).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2, "{text:?}");
        assert!(lines[0].contains("\"ok\":true") && lines[0].contains("\"id\":7"), "{}", lines[0]);
        assert!(lines[1].contains("\"ok\":false"), "{}", lines[1]);
    }

    fn reply(line: &str) -> Value {
        let text = handle(line);
        assert!(text.ends_with('\n') && !text[..text.len() - 1].contains('\n'), "one line: {text:?}");
        json::parse(&text).unwrap()
    }

    /// The switch's value in `list_switches`.
    fn listed(name: &str) -> String {
        let r = reply(r#"{"cmd":"list_switches"}"#);
        let Some(Value::Arr(list)) = r.get("result") else { panic!("{r:?}") };
        let sw = list.iter().find(|v| v.get("name").and_then(Value::as_str) == Some(name)).expect(name);
        sw.get("value").and_then(Value::as_str).unwrap().to_string()
    }

    /// One state for the menu and the control port: a change the menu makes
    /// (its buttons call `super::apply`) shows in `list_switches`, and one
    /// set here shows in what the menu draws (`super::Settings::now`) and in
    /// where its button steps from (`super::next_choice`).
    #[test]
    fn the_menu_and_the_port_see_one_state() {
        let launched = crate::host::late_most_asked();
        // The menu's click on "Lists in the air".
        super::super::apply(super::super::Change::Lists(512)).unwrap();
        assert_eq!(listed("late_wait_lists"), "512");
        // The control port's set.
        let r = reply(r#"{"cmd":"set_switch","name":"late_wait_lists","value":"32"}"#);
        assert_eq!(r.get("ok"), Some(&Value::Bool(true)), "{r:?}");
        assert_eq!(super::super::Settings::now().lists, 32);
        assert_eq!(super::super::next_choice("late_wait_lists", &["16", "32", "64", "512"]), "64");
        assert_eq!(listed("late_wait_lists"), "32");
        crate::host::set_late_most(launched);
        assert_eq!(crate::host::late_most_asked(), launched);
    }

    /// A frame's `flicker_counters` entry parses as JSON with the key names
    /// the meter reads (`tools/flicker_meter.py`).
    #[cfg(feature = "diagnostics")]
    #[test]
    fn flicker_counters_entry_is_json() {
        let mut counts = crate::flicker::Counts::default();
        counts.bind(1);
        counts.add(crate::flicker::C::Draws);
        counts.skip(crate::flicker::C::SkipIndexShadow, 0xfeed);
        let report = crate::flicker::Report { frame: 77, counts, twins: Some([4, 3, 1, 0, 0]), partial_start: true, kept: true };
        let v = json::parse(&report.to_json(false)).unwrap();
        assert_eq!(v.get("draws"), Some(&n(1)));
        assert_eq!(v.get("skip_index_shadow"), Some(&n(1)));
        assert_eq!(v.get("partial_start"), Some(&Value::Bool(true)));
        assert!(v.get("basis").and_then(Value::as_str).unwrap().contains("ExecuteCommandLists"));
        assert_eq!(v.get("twins").and_then(|t| t.get("made")), Some(&n(3)));
        let Some(Value::Arr(list)) = v.get("skipped_or_unshadowed_pipelines") else { panic!("{v:?}") };
        assert_eq!(list[0].get("pipeline").and_then(Value::as_str), Some("000000000000feed"));
    }

    #[test]
    fn requests_and_refusals() {
        let r = reply("not json");
        assert_eq!(r.get("ok"), Some(&Value::Bool(false)));
        assert!(r.get("error").and_then(Value::as_str).unwrap().starts_with("not JSON"));
        let r = reply("[1,2]");
        assert_eq!(r.get("error").and_then(Value::as_str), Some("a request is a JSON object"));
        let r = reply(r#"{"id":"x1"}"#);
        assert_eq!(r.get("id"), Some(&s("x1")));
        assert_eq!(r.get("error").and_then(Value::as_str), Some("no \"cmd\""));
        let r = reply(r#"{"id":3,"cmd":"format_disk"}"#);
        assert_eq!(r.get("id"), Some(&n(3)));
        assert!(r.get("error").and_then(Value::as_str).unwrap().starts_with("unknown cmd"));
        // Switches: only the live ones, values checked first.
        let r = reply(r#"{"cmd":"set_switch","name":"VICTORY_RELAY","value":"1"}"#);
        assert_eq!(r.get("ok"), Some(&Value::Bool(false)));
        let r = reply(r#"{"cmd":"set_switch","name":"late_wait_lists","value":"zero"}"#);
        assert_eq!(r.get("ok"), Some(&Value::Bool(false)));
        let r = reply(r#"{"cmd":"set_switch","name":"late_wait_lists"}"#);
        assert_eq!(r.get("error").and_then(Value::as_str), Some("set_switch needs \"value\""));
        let r = reply(r#"{"id":1,"cmd":"list_switches"}"#);
        let Some(Value::Arr(list)) = r.get("result") else { panic!("{r:?}") };
        let names: Vec<&str> = list.iter().filter_map(|v| v.get("name").and_then(Value::as_str)).collect();
        assert_eq!(&names[..6], ["late_wait_lists", "guard_tells_textures", "frame_cap", "pause_log_stats", "bvh_no_hit", "ambient"]);
        // Without writes on and an image (tests), the clock is not listed.
        assert!(!names.contains(&"time_of_day") && !names.contains(&"time_scale"), "{names:?}");
        let r = reply(r#"{"cmd":"set_switch","name":"time_of_day","value":"22"}"#);
        assert_eq!(r.get("ok"), Some(&Value::Bool(false)));
        assert_eq!(list[0].get("name"), Some(&s("late_wait_lists")));
        assert_eq!(list[0].get("live"), Some(&Value::Bool(true)));
        // Keys: all known or nothing pressed.
        let r = reply(r#"{"cmd":"press_keys","keys":["Enter","Win"]}"#);
        assert!(r.get("error").and_then(Value::as_str).unwrap().contains("\"Win\""));
        let r = reply(r#"{"cmd":"press_keys","keys":[]}"#);
        assert_eq!(r.get("ok"), Some(&Value::Bool(false)));
        let r = reply(r#"{"cmd":"get_stats"}"#);
        assert_eq!(r.get("ok"), Some(&Value::Bool(true)));
        assert!(r.get("result").and_then(|v| v.get("ram_working_mb")).is_some());
        let r = reply(r#"{"cmd":"hello"}"#);
        assert_eq!(r.get("result").and_then(|v| v.get("version")), Some(&n(3)));
        // Memory: checked before anything is touched.
        let r = reply(r#"{"cmd":"read_memory","addr":"1234"}"#);
        assert_eq!(r.get("ok"), Some(&Value::Bool(false)));
        let r = reply(r#"{"cmd":"scan_memory","filter":"changed"}"#);
        assert_eq!(r.get("ok"), Some(&Value::Bool(false)));
        let r = reply(r#"{"cmd":"write_memory","addr":"0x10","hex":"00"}"#);
        assert_eq!(r.get("ok"), Some(&Value::Bool(false)));
        let r = reply(r#"{"cmd":"get_position"}"#);
        assert_eq!(r.get("ok"), Some(&Value::Bool(true)));
        assert_eq!(r.get("result").and_then(|v| v.get("valid")), Some(&Value::Bool(false)));
        let r = reply(r#"{"cmd":"teleport","x":0,"y":0}"#);
        assert_eq!(r.get("ok"), Some(&Value::Bool(false)));
    }

    #[test]
    fn camera_commands() {
        let (y, p) = camera_target(&json::parse(r#"{"yaw":90,"pitch":-10,"degrees":true}"#).unwrap()).unwrap();
        assert!((y.unwrap() - std::f32::consts::FRAC_PI_2).abs() < 1e-5);
        assert!((p.unwrap() + 10f32.to_radians()).abs() < 1e-5);
        assert_eq!(camera_target(&json::parse(r#"{"heading":1.5}"#).unwrap()), Ok((Some(1.5), None)));
        assert!(camera_target(&json::parse(r#"{"pitch":3}"#).unwrap()).is_err());
        assert!(camera_target(&json::parse(r#"{"yaw":"x"}"#).unwrap()).is_err());
        let r = reply(r#"{"cmd":"set_camera"}"#);
        assert_eq!(r.get("ok"), Some(&Value::Bool(false)));
        let r = reply(r#"{"cmd":"get_camera"}"#);
        assert_eq!(r.get("ok"), Some(&Value::Bool(true)));
    }

    #[test]
    fn keys_parse_as_a_list() {
        let names = |l: &[&str]| l.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(parse_keys(&names(&["Enter", " a ", "Down"])), Ok(vec![0x0D, b'A', 0x28]));
        assert!(parse_keys(&names(&["F8"])).is_err());
        assert!(parse_keys(&vec!["A".to_string(); 33]).is_err());
    }

    #[test]
    fn ports() {
        assert_eq!(port(None), PORT);
        assert_eq!(port(Some("48000")), 48000);
        assert_eq!(port(Some("80")), PORT);
        assert_eq!(port(Some("x")), PORT);
    }

    #[test]
    fn the_logs_tail_with_a_filter() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("victory.log");
        let mut text = String::new();
        for i in 0..100 {
            text.push_str(&format!("line {i} {}\r\n", if i % 10 == 0 { "fps" } else { "other" }));
        }
        text.push_str(&"x".repeat(5000));
        text.push('\n');
        std::fs::write(&path, &text).unwrap();
        let last = tail(&path, 3, None).unwrap();
        assert_eq!(last.len(), 3);
        assert_eq!(last[0], "line 98 other");
        assert_eq!(last[2].len(), 2000);
        let fps = tail(&path, 4, Some("fps")).unwrap();
        assert_eq!(fps, ["line 60 fps", "line 70 fps", "line 80 fps", "line 90 fps"]);
        assert!(tail(&dir.path().join("none.log"), 3, None).is_err());
    }

    /// A real client over the loopback: a line in, a line out, in order.
    #[test]
    fn a_client_over_the_loopback() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let _ = client(stream);
        });
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream.write_all(b"{\"id\":1,\"cmd\":\"hello\"}\n\n{\"id\":2,\"cmd\":\"nope\"}\n").unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut first = String::new();
        reader.read_line(&mut first).unwrap();
        let mut second = String::new();
        reader.read_line(&mut second).unwrap();
        assert_eq!(json::parse(&first).unwrap().get("id"), Some(&n(1)));
        let second = json::parse(&second).unwrap();
        assert_eq!(second.get("id"), Some(&n(2)));
        assert_eq!(second.get("ok"), Some(&Value::Bool(false)));
    }

    /// A non-JSON first byte (such as an HTTP request from a browser) is closed
    /// immediately without answering or executing anything in its body.
    #[test]
    fn http_request_is_dropped_without_answer() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let _ = client(stream);
        });
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream
            .write_all(b"POST / HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n{\"id\":1,\"cmd\":\"hello\"}\n")
            .unwrap();
        let mut out = String::new();
        let _ = stream.read_to_string(&mut out);
        assert!(out.is_empty(), "expected closed empty response, got: {out:?}");
    }
}
