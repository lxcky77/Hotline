//! A small mod menu (`VICTORY_MOD_MENU=1`) and a control port for agents
//! (`VICTORY_CONTROL=1`); both off by default, and then nothing here runs
//! but [`publish`]'s few stores once a second and two loads that find
//! nothing ([`log_paused`], [`injected_keys`]).
//!
//! The menu: F8, while one of our windows is in front, shows or hides a
//! window of our own (its own thread, always on top, not drawn into the
//! title's frames) with the frame line's numbers twice a second and the
//! switches below, which apply at once, and a button that writes them as
//! `set "VICTORY_..."` lines for a launcher (`window`). With
//! `VICTORY_MENU_INPUT=1` the window never takes the foreground: F6 shows it
//! passive, F8 interactive, and the title's input stays whole or reads as
//! without focus (`input`).
//!
//! The control port: JSON lines on 127.0.0.1 (`VICTORY_CONTROL_PORT`,
//! 47800), one client at a time, for the same numbers and switches, the
//! log's tail, keys to press and a screenshot (`control`).
//!
//! Live switches, each safe to change at any moment (why: at its setter):
//! - lists in the air before the flights are settled
//!   (`VICTORY_LATE_WAIT_LISTS`, `crate::host::set_late_most`);
//! - guards that tell the texture pass (`VICTORY_GUARD_TELLS_TEXTURES`,
//!   `crate::watch::set_tells_textures`);
//! - the frame cap, 30 or the launch's, only after an uncapped launch
//!   (`VICTORY_FRAME_UNCAP=1`, `crate::frame::set_live_interval`);
//! - the frame line and its siblings paused in the log ([`log_paused`]);
//! - ray node tests answering no hit (`VICTORY_BVH_NO_HIT`,
//!   `crate::pipeline::set_no_hit`: the host word is computed at each bind);
//! - the stand-in for the indirect light (`VICTORY_AMBIENT`,
//!   `crate::ambient::set_live`: read at each dispatch it follows);
//! - the next frame captured as a listed one (diagnostics builds with
//!   `VICTORY_CAPTURE`, `crate::capture::dump_next`);
//! - the title's clock and time scale (`clock`: only with
//!   `VICTORY_CONTROL_WRITE=1` and their offsets in a local file);
//! - refreshes under other copies' writes in the air wait for them
//!   (`VICTORY_REFRESH_WAITS_WRITERS`, `crate::host::set_refresh_waits_writers`);
//! - the alpha cascade shadow pass f133e35e skipped (`VICTORY_CASCADE_ALPHA_SKIP`,
//!   `crate::pipeline::set_cascade_alpha_skipped`): stair steps back, its
//!   tile blocks gone, for an A/B in one session;
//! - the water's tiled transmission passes reading their never-written
//!   in-scatter term s1+80 as black (`VICTORY_WATER_INSCATTER`,
//!   `crate::draw::set_water_inscatter_null`: their tables are keyed apart);
//! - CS_Transmission reading its in-scatter s1+40 as black (`VICTORY_WATER_SCATTER`,
//!   `crate::draw::set_water_scatter_null`, the same way).
//!
//! The menu and the control port read every switch through [`switch_value`]
//! and change it through [`apply`]; the menu's buttons that step through
//! choices step from the value now ([`next_choice`]), whoever set it.
//!
//! Everything else stays a launch setting: most switches are read once and
//! shape state made from them (pools, threads, patched title code).

pub(crate) mod clock;
pub(crate) mod control;
pub(crate) mod frame;
pub(crate) mod input;
pub(crate) mod json;
pub(crate) mod memory;
pub(crate) mod controls;
mod start_state;
mod window;
pub(crate) mod wired;

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// One second's numbers from the frame line (`Meter`).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) struct Frame {
    pub fps: f64,
    /// Milliseconds a frame.
    pub ms: f64,
    /// Of a frame, ms preparing submissions.
    pub preparing: f64,
    /// Of a frame, ms waiting for the GPU.
    pub gpu: f64,
    pub draws: f64,
}

/// [`Frame`]'s fields as bits, and when they came (ms since [`epoch`], 0:
/// never).
static FRAME: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];
static FRAME_AT: AtomicU64 = AtomicU64::new(0);
/// The window the title's frames are shown in.
static GAME_WINDOW: AtomicUsize = AtomicUsize::new(0);
/// The menu's window, once made.
static MENU_WINDOW: AtomicUsize = AtomicUsize::new(0);
static PAUSED: AtomicBool = AtomicBool::new(false);
/// The menu's frame cap is 30 (see [`set_cap30`]).
static CAP30: AtomicBool = AtomicBool::new(false);

fn epoch() -> Instant {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    *EPOCH.get_or_init(Instant::now)
}

victory_core::launch_var!("VICTORY_MOD_MENU", "0", "The mod menu, F8 (1)");

/// Whether the menu is asked for.
fn menu_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| crate::switch::on("VICTORY_MOD_MENU"))
}

victory_core::launch_var!("VICTORY_CONTROL", "0", "The control port for agents, JSON lines on 127.0.0.1 (1)");

/// Whether the control port is asked for.
fn control_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| crate::switch::on("VICTORY_CONTROL"))
}

/// The frame line's numbers, from the thread that presents (once a second).
/// The first time with the menu or the control port asked for, their
/// threads start.
pub(crate) fn publish(frame: Frame, game_window: usize) {
    let fields = [frame.fps, frame.ms, frame.preparing, frame.gpu, frame.draws];
    for (slot, v) in FRAME.iter().zip(fields) {
        slot.store(v.to_bits(), Ordering::Relaxed);
    }
    FRAME_AT.store((epoch().elapsed().as_millis() as u64).max(1), Ordering::Relaxed);
    GAME_WINDOW.store(game_window, Ordering::Relaxed);
    static STARTED: std::sync::Once = std::sync::Once::new();
    if menu_on() || control_on() {
        STARTED.call_once(start);
    }
    // The launch-time start state (`VICTORY_START_*`): its thread, once.
    static START_STATE: std::sync::Once = std::sync::Once::new();
    if victory_core::start::config().is_some() || victory_core::start::config_error().is_some() {
        START_STATE.call_once(start_state::spawn);
    }
}

victory_core::launch_var!("VICTORY_CONTROL_PORT", "47800", "The control port's TCP port (1024 and up)");

fn start() {
    let _ = epoch();
    if menu_on() {
        match std::thread::Builder::new().name("victory-mod-menu".into()).spawn(window::run) {
            Ok(_) => tracing::info!("mod menu ready: F8 shows and hides it (VICTORY_MOD_MENU=1)"),
            Err(e) => tracing::warn!(error = %e, "no thread for the mod menu"),
        }
    }
    if control_on() {
        let port = control::port(std::env::var("VICTORY_CONTROL_PORT").ok().as_deref());
        if let Err(e) = std::thread::Builder::new().name("victory-control".into()).spawn(move || control::serve(port)) {
            tracing::warn!(error = %e, "no thread for the control port");
        }
    }
}

/// The newest [`Frame`] and how old it is (`None` before the first).
pub(crate) fn last_frame() -> Option<(Frame, Duration)> {
    let at = FRAME_AT.load(Ordering::Relaxed);
    if at == 0 {
        return None;
    }
    let [fps, ms, preparing, gpu, draws] = [0, 1, 2, 3, 4].map(|i| f64::from_bits(FRAME[i].load(Ordering::Relaxed)));
    let age = Duration::from_millis((epoch().elapsed().as_millis() as u64).saturating_sub(at));
    Some((Frame { fps, ms, preparing, gpu, draws }, age))
}

/// Whether the frame line and its siblings are kept out of the log now.
pub(crate) fn log_paused() -> bool {
    PAUSED.load(Ordering::Relaxed)
}

pub(crate) fn game_window() -> usize {
    GAME_WINDOW.load(Ordering::Relaxed)
}

/// Whether `hwnd` is the menu's window: the title's input does not take it
/// for the title's focus (`victory-hle`'s `gameinput`), so clicks and keys
/// in the menu stay out of the game and the cursor is let go.
pub fn is_menu_window(hwnd: usize) -> bool {
    hwnd != 0 && MENU_WINDOW.load(Ordering::Relaxed) == hwnd
}

// --- Keys pressed for agents -------------------------------------------

/// Keys pressed through the control port: (from, to, virtual key).
static HELD: Mutex<Vec<(Instant, Instant, u8)>> = Mutex::new(Vec::new());
static HELD_ANY: AtomicBool = AtomicBool::new(false);

/// Keys the control port holds down now, read by the title's input with the
/// scripted keys (`VICTORY_KEYS`, `victory-hle`'s `gameinput`): they count
/// with or without focus and press the stand-in pad's buttons too. Empty at
/// one load while nothing was pressed.
pub fn injected_keys() -> Vec<u8> {
    if !HELD_ANY.load(Ordering::Relaxed) {
        return Vec::new();
    }
    let now = Instant::now();
    let mut held = HELD.lock().unwrap_or_else(|e| e.into_inner());
    held.retain(|&(_, to, _)| to > now);
    if held.is_empty() {
        HELD_ANY.store(false, Ordering::Relaxed);
    }
    held.iter().filter(|&&(from, _, _)| from <= now).map(|&(_, _, vk)| vk).collect()
}

/// Presses `keys` one after the other, each held `hold` with `gap` between
/// them; how long it takes in all.
pub(crate) fn press(keys: &[u8], hold: Duration, gap: Duration) -> Duration {
    let start = Instant::now();
    let mut held = HELD.lock().unwrap_or_else(|e| e.into_inner());
    let mut at = start;
    for &vk in keys {
        held.push((at, at + hold, vk));
        at += hold + gap;
    }
    HELD_ANY.store(!held.is_empty(), Ordering::Relaxed);
    at - start
}

/// A key's virtual-key code by name: those of `VICTORY_KEYS` (a letter, a
/// digit, `Enter`, `Esc`, `Tab`, `Back`, the arrows) and `Space`, `LShift`,
/// `LCtrl`, `F1`..`F12` (`F8` excepted: the menu's). Nothing else.
pub(crate) fn key_code(name: &str) -> Option<u8> {
    let name = name.trim();
    let named = match name.to_ascii_lowercase().as_str() {
        "enter" => Some(0x0D),
        "esc" | "escape" => Some(0x1B),
        "tab" => Some(0x09),
        "back" | "backspace" => Some(0x08),
        "up" => Some(0x26),
        "down" => Some(0x28),
        "left" => Some(0x25),
        "right" => Some(0x27),
        "space" => Some(0x20),
        "lshift" | "shift" => Some(0xA0),
        "lctrl" | "ctrl" => Some(0xA2),
        f if f.len() >= 2 && f.starts_with('f') => match f[1..].parse::<u8>() {
            Ok(n @ 1..=12) if n != 8 => Some(0x70 + n - 1),
            _ => None,
        },
        _ => None,
    };
    named.or_else(|| match name.as_bytes() {
        [c] if c.is_ascii_alphanumeric() => Some(c.to_ascii_uppercase()),
        _ => None,
    })
}

// --- Switches -----------------------------------------------------------

/// The lists-in-the-air choices the menu steps through (32: the stretch fix
/// of mem10, the shipped launcher's; 32 is the default unset).
pub(crate) const LISTS: [usize; 4] = [16, 32, 64, 512];

/// The most lists in the air the menu and the control port offer without
/// `VICTORY_LATE_WAIT_LISTS_UNLOCK=1`: 64 and 512 cause stale data and a
/// title crash (a read of 0xffffffffffffffff).
pub(crate) const LISTS_LOCKED_MAX: usize = 32;

victory_core::launch_var!("VICTORY_LATE_WAIT_LISTS_UNLOCK", "0", "The menu and the port may set late_wait_lists to 64 and 512 (1; stale data, a title crash)");

/// Whether `VICTORY_LATE_WAIT_LISTS_UNLOCK=1` lifts [`LISTS_LOCKED_MAX`].
pub(crate) fn lists_unlocked() -> bool {
    static UNLOCKED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *UNLOCKED.get_or_init(|| std::env::var("VICTORY_LATE_WAIT_LISTS_UNLOCK").is_ok_and(|v| v.trim() == "1"))
}

/// The lists-in-the-air choices on offer now.
pub(crate) fn lists_choices() -> &'static [&'static str] {
    if lists_unlocked() { &["16", "32", "64", "512"] } else { &["16", "32"] }
}

/// A lists-in-the-air value from the port, checked against the lock.
fn parse_lists(value: &str, unlocked: bool) -> Result<Change, String> {
    match value.trim().parse::<usize>() {
        Ok(n @ 1..=4096) if unlocked || n <= LISTS_LOCKED_MAX => Ok(Change::Lists(n)),
        Ok(1..=4096) => Err(format!(
            "late_wait_lists: {value:?} is above {LISTS_LOCKED_MAX} (stale data, title crash); VICTORY_LATE_WAIT_LISTS_UNLOCK=1 allows it"
        )),
        _ => Err(format!("late_wait_lists: {value:?} is not a number from 1 to 4096 (menu: 16, 32)")),
    }
}

/// The interval of the menu's 30.
const THIRTY: Duration = Duration::from_micros(33_333);

/// Whether the frame cap may change while the title runs: the launch asked
/// for an interval of its own shorter than 30's (`VICTORY_FRAME_UNCAP=1`,
/// `max` or `VICTORY_FRAME_INTERVAL_MS`), see
/// `crate::frame::set_live_interval`.
pub(crate) fn cap_live() -> bool {
    crate::frame::launch_interval().is_some_and(|d| d < THIRTY)
}

/// Caps frames at 30 (our clock's interval) or back at the launch's.
pub(crate) fn set_cap30(on: bool) -> bool {
    if !cap_live() {
        return false;
    }
    let done = crate::frame::set_live_interval(on.then_some(THIRTY));
    if done {
        CAP30.store(on, Ordering::Relaxed);
    }
    done
}

/// The switches the menu and the control port show, as they are now, and
/// the launch's frame settings, for the settings file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Settings {
    /// `VICTORY_LATE_WAIT_LISTS` (before `VICTORY_SETTLE_ROOM` doubles it).
    pub lists: usize,
    /// `VICTORY_GUARD_TELLS_TEXTURES=1`.
    pub tells: bool,
    /// The menu's 30 (only after an uncapped launch).
    pub cap30: bool,
    /// The frame lines kept out of the log (the menu's; no variable).
    pub log_paused: bool,
    /// `VICTORY_BVH_NO_HIT` (as `crate::pipeline::parse_no_hit` reads it).
    pub no_hit: bool,
    /// `VICTORY_AMBIENT` (its value: `0.8`, `constant:100`, `0`, empty).
    pub ambient: String,
    /// `VICTORY_REFRESH_WAITS_WRITERS=1`.
    pub waits_writers: bool,
    /// `VICTORY_CASCADE_ALPHA_SKIP=1`.
    pub cascade_skip: bool,
    /// `VICTORY_WATER_INSCATTER` other than `title`: s1+80 of the water passes read as black.
    pub water_null: bool,
    /// `VICTORY_WATER_SCATTER` other than `title` (the default): CS_Transmission's in-scatter read as black.
    pub scatter_null: bool,
    /// The launch's `VICTORY_FRAME_UNCAP` and `VICTORY_FRAME_INTERVAL_MS`.
    pub uncap: Option<String>,
    pub interval_ms: Option<String>,
}

impl Settings {
    /// As the variables `var` gives would set them at launch: the values the
    /// switches start from.
    pub(crate) fn from_vars(var: impl Fn(&str) -> Option<String>) -> Settings {
        Settings {
            lists: crate::host::parse_late_most(var("VICTORY_LATE_WAIT_LISTS").as_deref()),
            tells: crate::watch::parse_tells_textures(var("VICTORY_GUARD_TELLS_TEXTURES").as_deref().map(std::ffi::OsStr::new)),
            cap30: false,
            log_paused: false,
            no_hit: crate::pipeline::parse_no_hit(
                var("VICTORY_BVH_NO_HIT").as_deref().map(std::ffi::OsStr::new),
                var("VICTORY_BVH_BUILDER").as_deref().map(std::ffi::OsStr::new),
            ),
            ambient: var("VICTORY_AMBIENT").unwrap_or_default(),
            waits_writers: crate::host::parse_refresh_waits(var("VICTORY_REFRESH_WAITS_WRITERS").as_deref()),
            cascade_skip: crate::pipeline::parse_cascade_alpha_skip(
                var("VICTORY_CASCADE_ALPHA_SKIP").as_deref().map(std::ffi::OsStr::new),
            ),
            water_null: crate::draw::parse_water_inscatter(var("VICTORY_WATER_INSCATTER").as_deref()).unwrap_or(true),
            scatter_null: crate::draw::parse_water_scatter(var("VICTORY_WATER_SCATTER").as_deref()).unwrap_or(true),
            uncap: var("VICTORY_FRAME_UNCAP"),
            interval_ms: var("VICTORY_FRAME_INTERVAL_MS"),
        }
    }

    /// As they are now.
    pub(crate) fn now() -> Settings {
        Settings {
            lists: crate::host::late_most_asked(),
            tells: crate::watch::tells_textures_asked(),
            cap30: CAP30.load(Ordering::Relaxed),
            log_paused: log_paused(),
            no_hit: crate::pipeline::no_hit(),
            ambient: crate::ambient::env_text(),
            waits_writers: crate::host::refresh_waits_writers(),
            cascade_skip: crate::pipeline::cascade_alpha_skipped(),
            water_null: crate::draw::water_inscatter_null(),
            scatter_null: crate::draw::water_scatter_null(),
            uncap: std::env::var("VICTORY_FRAME_UNCAP").ok(),
            interval_ms: std::env::var("VICTORY_FRAME_INTERVAL_MS").ok(),
        }
    }

    /// The settings as launcher lines (`set "NAME=value"`, the launchers'
    /// own form; an empty value unsets, as `Play-cfplay.cmd`'s capped 30
    /// does), with `stamp` in the heading.
    pub(crate) fn to_cmd(&self, stamp: &str) -> String {
        let mut out = String::new();
        out.push_str(&format!("rem VIctory mod menu settings, {stamp}: paste into a Play-*.cmd after its own set lines\r\n"));
        out.push_str(&format!("set \"VICTORY_LATE_WAIT_LISTS={}\"\r\n", self.lists));
        out.push_str(&format!("set \"VICTORY_GUARD_TELLS_TEXTURES={}\"\r\n", if self.tells { "1" } else { "" }));
        out.push_str(&format!("set \"VICTORY_BVH_NO_HIT={}\"\r\n", u8::from(self.no_hit)));
        out.push_str(&format!("set \"VICTORY_AMBIENT={}\"\r\n", self.ambient));
        out.push_str(&format!("set \"VICTORY_REFRESH_WAITS_WRITERS={}\"\r\n", u8::from(self.waits_writers)));
        if self.cascade_skip {
            out.push_str("set \"VICTORY_CASCADE_ALPHA_SKIP=1\"\r\n");
        }
        if !self.water_null {
            out.push_str("set \"VICTORY_WATER_INSCATTER=title\"\r\n");
        }
        if !self.scatter_null {
            out.push_str("set \"VICTORY_WATER_SCATTER=title\"\r\n");
        }
        if self.cap30 {
            out.push_str("rem frame cap 30: the title's own 30\r\n");
            out.push_str("set \"VICTORY_FRAME_UNCAP=\"\r\n");
            if self.interval_ms.is_some() {
                out.push_str("set \"VICTORY_FRAME_INTERVAL_MS=\"\r\n");
            }
        } else {
            out.push_str(&format!("set \"VICTORY_FRAME_UNCAP={}\"\r\n", self.uncap.as_deref().unwrap_or("")));
            if let Some(ms) = &self.interval_ms {
                out.push_str(&format!("set \"VICTORY_FRAME_INTERVAL_MS={ms}\"\r\n"));
            }
        }
        if self.log_paused {
            out.push_str("rem the frame lines were paused in the log (menu only, no variable)\r\n");
        }
        out
    }
}

victory_core::launch_var!("VICTORY_MOD_SETTINGS", "", "Where the menu's export writes launcher lines (unset: mod-menu-settings.txt beside the exe)");

/// Where the settings file goes: `VICTORY_MOD_SETTINGS`, else
/// `mod-menu-settings.txt` beside the exe (the launchers' `play-coolfox`).
pub(crate) fn settings_path() -> std::path::PathBuf {
    if let Some(path) = std::env::var_os("VICTORY_MOD_SETTINGS") {
        return path.into();
    }
    let dir = std::env::current_exe().ok().and_then(|p| p.parent().map(std::path::Path::to_path_buf));
    dir.unwrap_or_default().join("mod-menu-settings.txt")
}

/// Writes [`Settings::now`] to [`settings_path`]; the path.
pub(crate) fn save_settings() -> std::io::Result<std::path::PathBuf> {
    let path = settings_path();
    let stamp = format!("{:?}", std::time::SystemTime::now());
    std::fs::write(&path, Settings::now().to_cmd(&stamp))?;
    tracing::info!(path = %path.display(), "mod menu: settings written");
    Ok(path)
}

/// Every live switch, by the name the control port uses, in the control
/// port's order (`name`, `var`: the launch variable it stands for,
/// `choices`): the switch index (`crate::switches`), made from each
/// switch's own declaration. Nothing to add here for a new switch.
pub(crate) static SWITCHES: crate::switches::Table = crate::switches::Table::new();

/// Where `now` (a [`switch_value`]) stands in `choices`: the choice itself,
/// or one followed by what it stands for (`launch (black)`, `estimate 0.8`).
pub(crate) fn choice_index(now: &str, choices: &[&str]) -> Option<usize> {
    choices.iter().position(|c| now == *c).or_else(|| {
        choices.iter().position(|c| now.strip_prefix(c).is_some_and(|rest| rest.starts_with(' ')))
    })
}

/// The choice after the switch's value now (the first if the value is none
/// of them): the menu's buttons step from what the control port set too.
pub(crate) fn next_choice(name: &str, choices: &[&'static str]) -> &'static str {
    let now = switch_value(name).unwrap_or_default();
    choices[choice_index(&now, choices).map_or(0, |i| (i + 1) % choices.len())]
}

/// Whether a switch is shown: the clock's only with their addresses and
/// writes on, the capture only with a capture folder (each switch's own
/// `shown`, `wired`).
pub(crate) fn shown(name: &str) -> bool {
    crate::switches::find(name).is_none_or(|e| e.shown())
}

/// Whether frames can be captured (`VICTORY_CAPTURE`, diagnostics builds).
pub(crate) fn capture_on() -> bool {
    #[cfg(feature = "diagnostics")]
    return crate::capture::folder().is_some();
    #[cfg(not(feature = "diagnostics"))]
    false
}

/// A switch's value now, as text (each switch's own `value`).
pub(crate) fn switch_value(name: &str) -> Option<String> {
    crate::switches::find(name).map(|e| e.value())
}

/// Sets a switch by name from text (the control port's `set_switch`): each
/// switch's own check and setter, said in the log.
pub(crate) fn set_switch(name: &str, value: &str) -> Result<(), String> {
    crate::switches::find(name).ok_or_else(|| crate::switches::not_a_switch(name))?.set(value)
}

/// What `value` asks a switch for, checked; nothing is changed.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Change {
    Lists(usize),
    Tells(bool),
    Cap30(bool),
    Paused(bool),
    NoHit(bool),
    /// `None`: as launched.
    Ambient(Option<(&'static str, f32)>),
    DumpNext,
    /// DLSS Frame Generation: 0 off, 2..=6 frames shown for each one rendered.
    Framegen(u32),
    /// What a two-plane present tags as the interface (`VICTORY_FRAMEGEN_UI`).
    FramegenUi(crate::streamline::UiMode),
    /// DLSS from the next upscaling on (`dlss_mode`): auto, off or a mode.
    DlssMode(crate::streamline::plan::LiveMode),
    Time(u32, Option<u32>),
    Scale(f32),
    Reflection(crate::reflection::Live),
    /// `None`: as launched.
    Batches(Option<u8>),
    Windows(Option<bool>),
    WaitsWriters(bool),
    /// Whether f133e35e's dispatches are skipped.
    CascadeSkip(bool),
    /// Whether the water passes read s1+80 as black.
    WaterNull(bool),
    /// Whether CS_Transmission reads its in-scatter as black.
    ScatterNull(bool),
    /// A switch of `crate::perf` (its name) to one of its choices.
    Perf(&'static str, &'static str),
    /// A0-RIGHT `mesh_yz_old_only`: the shader hashes (the first `.1`).
    MeshYzOldOnly([u64; crate::indirect::OLD_ONLY_MOST], u8),
}

pub(crate) fn parse_change(name: &str, value: &str) -> Result<Change, String> {
    let flag = |v: &str| match v.trim() {
        "1" | "on" | "true" => Ok(true),
        "0" | "off" | "false" => Ok(false),
        other => Err(format!("{name}: {other:?} is not 0 or 1")),
    };
    match name {
        "late_wait_lists" => parse_lists(value, lists_unlocked()),
        "guard_tells_textures" => flag(value).map(Change::Tells),
        "frame_cap" => match value.trim() {
            "30" => Ok(Change::Cap30(true)),
            "launch" | "60" | "uncap" => Ok(Change::Cap30(false)),
            other => Err(format!("frame_cap: {other:?} is not 30 or launch")),
        },
        "pause_log_stats" => flag(value).map(Change::Paused),
        "bvh_no_hit" => flag(value).map(Change::NoHit),
        "ambient" => crate::ambient::parse_live(value).map(Change::Ambient),
        "framegen" => crate::streamline::parse_live(value).map(Change::Framegen),
        "framegen_ui" => crate::streamline::parse_ui(value).map(Change::FramegenUi),
        "dlss_mode" => crate::streamline::plan::parse_dlss_mode(value).map(Change::DlssMode),
        "dump_next_frame" => match value.trim() {
            "1" | "on" | "true" => Ok(Change::DumpNext),
            other => Err(format!("dump_next_frame: {other:?} is not 1")),
        },
        "time_of_day" => clock::parse_time(value).map(|(h, m)| Change::Time(h, m)),
        "time_scale" => clock::parse_scale(value).map(Change::Scale),
        "reflection_miss" => crate::reflection::parse_live(value).map(Change::Reflection),
        "indirect_batch" => match value.trim() {
            "launch" => Ok(Change::Batches(None)),
            "0" => Ok(Change::Batches(Some(0))),
            "1" => Ok(Change::Batches(Some(1))),
            "2" => Ok(Change::Batches(Some(2))),
            other => Err(format!("indirect_batch: {other:?} is not launch, 0, 1 or 2")),
        },
        "indirect_window" => match value.trim() {
            "launch" => Ok(Change::Windows(None)),
            other => flag(other).map(|on| Change::Windows(Some(on))),
        },
        "refresh_waits_writers" => flag(value).map(Change::WaitsWriters),
        "cascade_alpha" => match value.trim() {
            "run" | "0" | "off" => Ok(Change::CascadeSkip(false)),
            "skip" | "1" | "on" => Ok(Change::CascadeSkip(true)),
            other => Err(format!("cascade_alpha: {other:?} is not run or skip")),
        },
        "water_inscatter" => match value.trim() {
            "null" | "black" => Ok(Change::WaterNull(true)),
            "title" => Ok(Change::WaterNull(false)),
            other => Err(format!("water_inscatter: {other:?} is not null or title")),
        },
        "water_scatter" => match value.trim() {
            "null" | "black" => Ok(Change::ScatterNull(true)),
            "title" => Ok(Change::ScatterNull(false)),
            other => Err(format!("water_scatter: {other:?} is not null or title")),
        },
        "mesh_yz_old_only" => crate::indirect::parse_hashes(value).map(|list| {
            let mut hashes = [0u64; crate::indirect::OLD_ONLY_MOST];
            hashes[..list.len()].copy_from_slice(&list);
            Change::MeshYzOldOnly(hashes, list.len() as u8)
        }),
        other => match crate::perf::find(other) {
            Some(live) => {
                let v = value.trim();
                // Checked as the switch checks it, then kept as its own text.
                let choice = live
                    .choices
                    .iter()
                    .copied()
                    .find(|c| *c == v || matches!((v, *c), ("on" | "true", "1") | ("off" | "false", "0")));
                choice.map(|c| Change::Perf(live.name, c)).ok_or_else(|| {
                    format!("{}: {v:?} is not one of {}", live.name, live.choices.join(", "))
                })
            }
            None => Err(crate::switches::not_a_switch(other)),
        },
    }
}

/// Teleport presets for the F8 mod menu and `parse_teleport_coords`.
pub(crate) const TELEPORT_PRESETS: [(&str, &str, f32, f32, Option<f32>); 4] = [
    ("1", "Preset 1  ·  (-115, 3460, 4.2)", -115.0, 3460.0, Some(4.2)),
    ("2", "Preset 2  ·  (-74, 3598, 4.5)", -74.0, 3598.0, Some(4.5)),
    ("3", "Preset 3  ·  (102, 3568, 4.5)", 102.0, 3568.0, Some(4.5)),
    ("4", "Preset 4  ·  (152, 3382, 4.5)", 152.0, 3382.0, Some(4.5)),
];

pub(crate) fn parse_teleport_coords(text: &str) -> Result<(f32, f32, Option<f32>), String> {
    let trimmed = text.trim();
    if trimmed.eq_ignore_ascii_case("waypoint") {
        return victory_core::teleport::saved_waypoint()
            .map(|(x, y, z)| (x, y, Some(z)))
            .ok_or_else(|| "No saved waypoint yet.".to_string());
    }
    let preset_key = trimmed.strip_prefix("preset ").or_else(|| trimmed.strip_prefix("Preset ")).unwrap_or(trimmed).trim();
    if let Some(&(_, _, x, y, z)) = TELEPORT_PRESETS.iter().find(|&&(k, _, _, _, _)| k == preset_key) {
        return Ok((x, y, z));
    }
    if let Some((axis, delta_str)) = trimmed.split_once(':') {
        let delta: f32 = delta_str.trim().parse().map_err(|_| format!("Invalid nudge distance: {delta_str:?}"))?;
        if !delta.is_finite() || delta.abs() > 10_000.0 {
            return Err("Nudge distance must be within -10000..=10000 m.".into());
        }
        let (cx, cy, cz) = victory_core::teleport::live_pos()
            .ok_or_else(|| "Current position is unavailable (enter the world first).".to_string())?;
        return match axis.trim().to_ascii_lowercase().as_str() {
            "+x" => Ok((cx + delta, cy, Some(cz))),
            "-x" => Ok((cx - delta, cy, Some(cz))),
            "+y" => Ok((cx, cy + delta, Some(cz))),
            "-y" => Ok((cx, cy - delta, Some(cz))),
            "+z" => Ok((cx, cy, Some(cz + delta))),
            "-z" => Ok((cx, cy, Some(cz - delta))),
            _ => Err(format!("Unknown teleport axis {axis:?}")),
        };
    }
    let inner = trimmed.strip_prefix('(').and_then(|s| s.strip_suffix(')')).unwrap_or(trimmed);
    let parts: Vec<&str> = inner
        .split(|c: char| c == ',' || c.is_whitespace())
        .filter(|s| !s.is_empty())
        .collect();
    if !(2..=3).contains(&parts.len()) {
        return Err("Expected \"x, y\" or \"x, y, z\" coordinates.".into());
    }
    let x: f32 = parts[0].parse().map_err(|_| format!("Invalid x coordinate: {:?}", parts[0]))?;
    let y: f32 = parts[1].parse().map_err(|_| format!("Invalid y coordinate: {:?}", parts[1]))?;
    let z: Option<f32> = if parts.len() == 3 {
        let v: f32 = parts[2].parse().map_err(|_| format!("Invalid z coordinate: {:?}", parts[2]))?;
        if !v.is_finite() || !(-500.0..=10_000.0).contains(&v) {
            return Err("z must be between -500 and 10000.".into());
        }
        Some(v)
    } else {
        None
    };
    if !x.is_finite() || x.abs() > 130_000.0 || !y.is_finite() || y.abs() > 130_000.0 {
        return Err("x and y must be finite coordinates within -130000..=130000.".into());
    }
    Ok((x, y, z))
}

pub(crate) fn trigger_teleport(x: f32, y: f32, z: Option<f32>) -> Result<(f32, f32, f32), String> {
    if !victory_core::teleport::is_hooked() {
        return Err("Teleport hook is inactive (requires VICTORY_CONTROL_WRITE=1 on supported build).".into());
    }
    if !x.is_finite() || x.abs() > 130_000.0 || !y.is_finite() || y.abs() > 130_000.0 {
        return Err("x and y must be finite coordinates within -130000..=130000.".into());
    }
    if let Some(zv) = z
        && (!zv.is_finite() || !(-500.0..=10_000.0).contains(&zv))
    {
        return Err("z must be between -500 and 10000.".into());
    }
    let hold_frames = if z.is_none()
        || victory_core::teleport::live_pos()
            .is_some_and(|(cx, cy, _)| (f64::from(x) - f64::from(cx)).hypot(f64::from(y) - f64::from(cy)) > 300.0)
    {
        45
    } else {
        0
    };
    let seq = victory_core::teleport::submit(x, y, z, 0.0, hold_frames);
    match victory_core::teleport::wait_for(seq, Duration::from_millis(350)) {
        Some(result) => result,
        None => Ok((x, y, z.unwrap_or(0.0))),
    }
}

/// Applies a checked change; said in the log.
pub(crate) fn apply(change: Change) -> Result<(), String> {
    match change {
        Change::Lists(n) => crate::host::set_late_most(n),
        Change::Tells(on) => crate::watch::set_tells_textures(on),
        Change::Cap30(on) => {
            if !set_cap30(on) {
                return Err("frame_cap: live only after an uncapped launch (VICTORY_FRAME_UNCAP=1); a restart setting otherwise".into());
            }
        }
        Change::Paused(on) => PAUSED.store(on, Ordering::Relaxed),
        Change::NoHit(on) => crate::pipeline::set_no_hit(on),
        Change::Ambient(choice) => crate::ambient::set_live(choice),
        Change::Framegen(times) => crate::streamline::switch_framegen(times)?,
        Change::DlssMode(mode) => crate::streamline::set_dlss_mode(mode)?,
        Change::DumpNext => {
            #[cfg(feature = "diagnostics")]
            let asked = crate::capture::dump_next();
            #[cfg(not(feature = "diagnostics"))]
            let asked: Option<u64> = None;
            if asked.is_none() {
                return Err("dump_next_frame: needs a capture folder (VICTORY_CAPTURE) in a diagnostics build".into());
            }
        }
        Change::Time(h, m) => clock::set_time(h, m)?,
        Change::Scale(v) => clock::set_scale(v)?,
        Change::FramegenUi(m) => crate::streamline::set_ui_mode(m),
        Change::Reflection(to) => crate::reflection::set_live(to),
        Change::Batches(to) => crate::draw::set_live_batches(to),
        Change::Windows(to) => crate::draw::set_live_windows(to),
        Change::WaitsWriters(on) => crate::host::set_refresh_waits_writers(on),
        Change::CascadeSkip(on) => crate::pipeline::set_cascade_alpha_skipped(on),
        Change::WaterNull(on) => crate::draw::set_water_inscatter_null(on),
        Change::ScatterNull(on) => crate::draw::set_water_scatter_null(on),
        Change::Perf(name, value) => match crate::perf::find(name) {
            Some(live) => {
                live.set(value)?;
                // The clamps' mesh rule changes: open batches and windows
                // are clamped anew.
                if matches!(name, "a0_count" | "mesh_yz_old") {
                    crate::draw::indirect_rules_changed();
                }
            }
            None => return Err(format!("{name:?} is not a live switch")),
        },
        Change::MeshYzOldOnly(hashes, n) => {
            crate::indirect::set_mesh_yz_old_only(&hashes[..usize::from(n)]);
            crate::draw::indirect_rules_changed();
        }
    }
    // Said even when the frame lines are paused (another thread, or a line
    // of its own between them).
    tracing::info!(?change, "mod menu: switch changed while the title runs");
    Ok(())
}

// --- Numbers ------------------------------------------------------------

/// Keep each pacing snapshot coherent even if `get_stats` races publication.
/// Only the enabled presenter writes this, once per completed meter window.
static LAST_PACE: Mutex<Option<super::pace::Summary>> = Mutex::new(None);

pub(super) fn publish_pace(second: super::pace::Summary) {
    *LAST_PACE.lock().unwrap_or_else(|e| e.into_inner()) = Some(second);
}

/// Draws a frame not drawn for want of a host pipeline, as the last frame
/// line counted them (bits; `u64::MAX`: not yet). Only with the menu drawn in
/// the frame, whose plate shows it.
static DROPPED: AtomicU64 = AtomicU64::new(u64::MAX);

pub(super) fn publish_dropped(a_frame: f64) {
    if frame::asked() {
        DROPPED.store(a_frame.to_bits(), Ordering::Relaxed);
    }
}

pub(crate) fn dropped() -> Option<f64> {
    let bits = DROPPED.load(Ordering::Relaxed);
    (bits != u64::MAX).then(|| f64::from_bits(bits))
}

/// The last whole second's frame times (`VICTORY_FRAME_PACE=1`).
fn last_pace() -> Option<super::pace::Summary> {
    *LAST_PACE.lock().unwrap_or_else(|e| e.into_inner())
}

/// What the menu and `get_stats` show.
#[derive(Debug, Clone, Default)]
pub(crate) struct Stats {
    pub frame: Option<(Frame, Duration)>,
    pace: Option<super::pace::Summary>,
    /// MB: the card's budget and use, the PC's memory shared with it in use.
    pub vram: Option<[u64; 3]>,
    /// MB: the process's working set and committed (private) memory.
    pub ram: (u64, u64),
    /// Frames the title has begun.
    pub frames: u64,
}

pub(crate) fn stats() -> Stats {
    let vram = crate::host::host()
        .and_then(|h| h.video_memory_groups())
        .map(|[own, shared]| [own[0] >> 20, own[1] >> 20, shared[1] >> 20]);
    let pace = last_pace();
    Stats { frame: last_frame(), pace, vram, ram: process_memory_mb(), frames: crate::frame::current() }
}

impl Stats {
    /// Lines for the menu.
    pub(crate) fn text(&self) -> String {
        let mut out = String::new();
        match self.frame {
            Some((f, age)) => {
                out.push_str(&format!("{:.1} fps   {:.1} ms/frame   ({:.1} s old)\r\n", f.fps, f.ms, age.as_secs_f64()));
                out.push_str(&format!("preparing {:.1} ms   waiting for the GPU {:.1} ms\r\n", f.preparing, f.gpu));
                out.push_str(&format!("{:.0} draws a frame   frame {}\r\n", f.draws, self.frames));
            }
            None => out.push_str("no frame line yet\r\n\r\n\r\n"),
        }
        match self.vram {
            Some([budget, used, shared]) => out.push_str(&format!("VRAM {used} / {budget} MB budget, {shared} MB shared\r\n")),
            None => out.push_str("VRAM: not known\r\n"),
        }
        out.push_str(&format!("RAM {} MB in use, {} MB committed\r\n", self.ram.0, self.ram.1));
        if let Some((x, y, z)) = victory_core::teleport::live_pos() {
            out.push_str(&format!("Pos ({x:.1}, {y:.1}, {z:.1})\r\n"));
        }
        out
    }

    /// For `get_stats`.
    pub(crate) fn json(&self) -> json::Value {
        use json::{n, obj};
        let mut members = Vec::new();
        if let Some((f, age)) = self.frame {
            members.extend([
                ("fps", n(round(f.fps, 10.0))),
                ("ms_per_frame", n(round(f.ms, 10.0))),
                ("preparing_ms", n(round(f.preparing, 10.0))),
                ("gpu_wait_ms", n(round(f.gpu, 10.0))),
                ("draws_per_frame", n(f.draws.round())),
                ("age_s", n(round(age.as_secs_f64(), 10.0))),
            ]);
        }
        if let Some(p) = self.pace {
            members.extend([
                ("pace_p50_ms", n(round(p.p50, 10.0))),
                ("pace_p90_ms", n(round(p.p90, 10.0))),
                ("pace_p99_ms", n(round(p.p99, 10.0))),
                ("pace_max_ms", n(round(p.max, 10.0))),
                ("pace_over33", n(p.over[0] as f64)),
                ("pace_over50", n(p.over[1] as f64)),
                ("pace_over100", n(p.over[2] as f64)),
                ("pace_frames", n(p.frames as f64)),
            ]);
        }
        if let Some([budget, used, shared]) = self.vram {
            members.extend([("vram_budget_mb", n(budget as f64)), ("vram_used_mb", n(used as f64)), ("shared_used_mb", n(shared as f64))]);
        }
        members.extend([
            ("ram_working_mb", n(self.ram.0 as f64)),
            ("ram_committed_mb", n(self.ram.1 as f64)),
            ("frames_begun", n(self.frames as f64)),
        ]);
        if let Some((x, y, z)) = victory_core::teleport::live_pos() {
            members.extend([
                ("player_x", n(round(f64::from(x), 100.0))),
                ("player_y", n(round(f64::from(y), 100.0))),
                ("player_z", n(round(f64::from(z), 100.0))),
            ]);
        }
        // The start state, the cutscene watch and the seat (`start_state`), when on.
        start_state::members(&mut members);
        // The live switches of `crate::perf` as they are now (the `alt`
        // half too), for samples binned by them.
        let perf: Vec<String> = crate::perf::ALL.iter().map(|l| format!("{}={}", l.name, l.now_text())).collect();
        members.push(("perf_switches", json::s(perf.join(" "))));
        // The last frame line's descriptor copies a frame (PERF7).
        let [listed, made] = crate::perf::copy_line();
        members.extend([
            ("desc_copy_listed_ms", n(round(listed[0], 100.0))),
            ("desc_copy_listed_calls", n(listed[1].round())),
            ("desc_copy_listed_descriptors", n(listed[2].round())),
            ("desc_copy_made_ms", n(round(made[0], 100.0))),
            ("desc_copy_made_calls", n(made[1].round())),
        ]);
        // The last frame line's split of the preparing a frame (GPUSYNC).
        for (name, v) in crate::perf::PREP_NAMES.iter().zip(crate::perf::prep_line()) {
            members.push((*name, n(round(v, 100.0))));
        }
        // The last traffic line's allocation classes (ALLOCATTR,
        // diagnostics builds): MB refreshed and fetched a frame.
        for (i, (name, up, back)) in crate::allocclass::top(4).into_iter().enumerate() {
            members.push((["alloc_class_1", "alloc_class_2", "alloc_class_3", "alloc_class_4"][i], json::s(name)));
            members.push((["alloc_class_1_up_mb", "alloc_class_2_up_mb", "alloc_class_3_up_mb", "alloc_class_4_up_mb"][i], n(round(up, 100.0))));
            members.push((["alloc_class_1_fetched_mb", "alloc_class_2_fetched_mb", "alloc_class_3_fetched_mb", "alloc_class_4_fetched_mb"][i], n(round(back, 100.0))));
        }
        members.push(("uav_clears", n(crate::list::uav_clears_last() as f64)));
        // Fetched back a frame by the kind of memory (the last traffic
        // line), and what `attr_skip` left out.
        for (name, mb) in
            ["copy_back_mb_wc", "copy_back_mb_gpu_ro", "copy_back_mb_cached", "copy_back_mb_cpu_heap", "copy_back_mb_unknown"]
                .into_iter()
                .zip(crate::allocclass::back_by_kind())
        {
            members.push((name, n(round(mb, 100.0))));
        }
        {
            use std::sync::atomic::Ordering::Relaxed;
            let s = &crate::allocclass::SKIPPED;
            members.extend([
                ("attr_skip_pieces", n(s[crate::allocclass::SKIPPED_PIECES].load(Relaxed) as f64)),
                ("attr_skip_mb", n((s[crate::allocclass::SKIPPED_BYTES].load(Relaxed) >> 20) as f64)),
                ("attr_skip_verified", n(s[crate::allocclass::VERIFIED].load(Relaxed) as f64)),
                ("attr_skip_mismatch", n(s[crate::allocclass::MISMATCH].load(Relaxed) as f64)),
                ("attr_skip_cpu_reads", n(round(crate::probe::reads_per_frame(), 100.0))),
                ("attr_skip_cpu_reads_total", n(crate::probe::reads_total() as f64)),
                ("attr_skip_cpu_reads_written_total", n(crate::probe::reads_after_write_total() as f64)),
            ]);
        }
        // Draws dropped for pending pipelines, request / demand -> claim
        // waits (BLACKOUT-1, `pso_demand_first`).
        for (name, v) in crate::pipeline::pso_stats() {
            members.push((name, n(v)));
        }
        // Pipeline job throughput and stage times (PSO-THROUGHPUT-1).
        for (name, v) in crate::pipeline::pso_throughput_stats() {
            members.push((name, n(v)));
        }
        obj(members)
    }
}

fn round(v: f64, by: f64) -> f64 {
    (v * by).round() / by
}

/// The process's working set and committed memory, in MB.
fn process_memory_mb() -> (u64, u64) {
    use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    // SAFETY: a plain structure of integers.
    let mut c: PROCESS_MEMORY_COUNTERS = unsafe { std::mem::zeroed() };
    c.cb = size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
    // SAFETY: our own process and a sized structure.
    unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut c, c.cb) };
    ((c.WorkingSetSize as u64) >> 20, (c.PagefileUsage as u64) >> 20)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vars(list: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
        move |name| list.iter().find(|(k, _)| *k == name).map(|(_, v)| v.to_string())
    }

    /// The switches start from what the variables say, read as the switches
    /// themselves read them.
    #[test]
    fn the_switches_start_from_the_launch_variables() {
        let shipped = Settings::from_vars(vars(&[
            ("VICTORY_LATE_WAIT_LISTS", "32"),
            ("VICTORY_GUARD_TELLS_TEXTURES", "1"),
            ("VICTORY_FRAME_UNCAP", "1"),
        ]));
        assert_eq!(shipped.lists, 32);
        assert!(shipped.tells);
        assert_eq!(shipped.uncap.as_deref(), Some("1"));
        assert!(!shipped.cap30 && !shipped.log_paused);
        assert!(!shipped.no_hit, "no hit is off without the builder or the variable");
        assert_eq!(shipped.ambient, "");
        assert!(!shipped.waits_writers, "off unless asked");
        assert!(Settings::from_vars(vars(&[("VICTORY_REFRESH_WAITS_WRITERS", "1")])).waits_writers);
        let unset = Settings::from_vars(vars(&[]));
        assert_eq!(unset.lists, 32);
        assert!(!unset.tells);
        assert_eq!(unset.uncap, None);
        // The switches' own parsing, odd values too.
        assert_eq!(crate::host::parse_late_most(Some(" 64 ")), 64);
        assert_eq!(crate::host::parse_late_most(Some("0")), 1);
        assert_eq!(crate::host::parse_late_most(Some("lots")), 32);
        assert_eq!(crate::host::parse_late_most(None), 32);
        let tells = |v: &str| crate::watch::parse_tells_textures(Some(std::ffi::OsStr::new(v)));
        assert!(tells("1"));
        assert!(!tells("0") && !tells("yes") && !tells(""));
        assert!(!crate::watch::parse_tells_textures(None));
        // And what the code read before (OnceLock): the same answers.
        let before = |v: Option<&str>| v.and_then(|v| v.trim().parse().ok()).unwrap_or(32usize).max(1);
        for v in [None, Some("16"), Some("0"), Some(" 512"), Some("x")] {
            assert_eq!(crate::host::parse_late_most(v), before(v));
        }
    }

    #[test]
    fn the_settings_file_is_launcher_lines() {
        let mut s = Settings::from_vars(vars(&[
            ("VICTORY_LATE_WAIT_LISTS", "32"),
            ("VICTORY_GUARD_TELLS_TEXTURES", "1"),
            ("VICTORY_FRAME_UNCAP", "1"),
            ("VICTORY_AMBIENT", "0.8"),
        ]));
        assert_eq!(
            s.to_cmd("now"),
            "rem VIctory mod menu settings, now: paste into a Play-*.cmd after its own set lines\r\n\
             set \"VICTORY_LATE_WAIT_LISTS=32\"\r\n\
             set \"VICTORY_GUARD_TELLS_TEXTURES=1\"\r\n\
             set \"VICTORY_BVH_NO_HIT=0\"\r\n\
             set \"VICTORY_AMBIENT=0.8\"\r\n\
             set \"VICTORY_REFRESH_WAITS_WRITERS=0\"\r\n\
             set \"VICTORY_FRAME_UNCAP=1\"\r\n"
        );
        s.lists = 512;
        s.tells = false;
        s.cap30 = true;
        s.log_paused = true;
        s.no_hit = true;
        s.ambient = "constant:100".into();
        s.waits_writers = true;
        let text = s.to_cmd("now");
        let lines: Vec<&str> = text.split("\r\n").filter(|l| !l.is_empty()).collect();
        assert_eq!(
            lines,
            [
                "rem VIctory mod menu settings, now: paste into a Play-*.cmd after its own set lines",
                "set \"VICTORY_LATE_WAIT_LISTS=512\"",
                "set \"VICTORY_GUARD_TELLS_TEXTURES=\"",
                "set \"VICTORY_BVH_NO_HIT=1\"",
                "set \"VICTORY_AMBIENT=constant:100\"",
                "set \"VICTORY_REFRESH_WAITS_WRITERS=1\"",
                "rem frame cap 30: the title's own 30",
                "set \"VICTORY_FRAME_UNCAP=\"",
                "rem the frame lines were paused in the log (menu only, no variable)",
            ]
        );
        // Every line is a comment or a set of a VICTORY_ variable.
        for line in &lines {
            assert!(line.starts_with("rem ") || line.starts_with("set \"VICTORY_") && line.ends_with('"'), "{line}");
        }
        let capped_launch = Settings::from_vars(vars(&[("VICTORY_FRAME_INTERVAL_MS", "8.333")]));
        assert!(capped_launch.to_cmd("t").contains("set \"VICTORY_FRAME_INTERVAL_MS=8.333\"\r\n"));
        assert!(capped_launch.to_cmd("t").contains("set \"VICTORY_FRAME_UNCAP=\"\r\n"));
    }

    #[test]
    fn changes_are_checked_before_anything_changes() {
        assert_eq!(parse_change("late_wait_lists", "32"), Ok(Change::Lists(32)));
        assert_eq!(parse_lists(" 512 ", true), Ok(Change::Lists(512)));
        assert!(parse_lists("64", false).is_err());
        assert!(parse_lists("512", false).is_err());
        assert_eq!(parse_lists("32", false), Ok(Change::Lists(32)));
        assert!(parse_change("late_wait_lists", "0").is_err());
        assert!(parse_change("late_wait_lists", "-1").is_err());
        assert!(parse_change("late_wait_lists", "99999").is_err());
        assert_eq!(parse_change("guard_tells_textures", "on"), Ok(Change::Tells(true)));
        assert_eq!(parse_change("guard_tells_textures", "0"), Ok(Change::Tells(false)));
        assert!(parse_change("guard_tells_textures", "maybe").is_err());
        assert_eq!(parse_change("frame_cap", "30"), Ok(Change::Cap30(true)));
        assert_eq!(parse_change("frame_cap", "launch"), Ok(Change::Cap30(false)));
        assert!(parse_change("frame_cap", "45").is_err());
        assert_eq!(parse_change("pause_log_stats", "1"), Ok(Change::Paused(true)));
        assert!(parse_change("VICTORY_RELAY", "1").is_err());
        assert_eq!(parse_change("bvh_no_hit", "1"), Ok(Change::NoHit(true)));
        assert_eq!(parse_change("bvh_no_hit", "off"), Ok(Change::NoHit(false)));
        assert!(parse_change("bvh_no_hit", "2").is_err());
        assert_eq!(parse_change("ambient", "constant:100"), Ok(Change::Ambient(Some(("constant", 100.0)))));
        assert_eq!(parse_change("ambient", "off"), Ok(Change::Ambient(Some(("off", 0.0)))));
        assert_eq!(parse_change("ambient", "launch"), Ok(Change::Ambient(None)));
        assert!(parse_change("ambient", "loud").is_err());
        assert_eq!(parse_change("dump_next_frame", "1"), Ok(Change::DumpNext));
        assert!(parse_change("dump_next_frame", "0").is_err());
        assert_eq!(parse_change("framegen", "off"), Ok(Change::Framegen(0)));
        assert_eq!(parse_change("framegen", "4"), Ok(Change::Framegen(4)));
        assert_eq!(parse_change("framegen", "3x"), Ok(Change::Framegen(3)));
        assert!(parse_change("framegen", "1").is_err() && parse_change("framegen", "7").is_err());
        assert_eq!(parse_change("framegen", "on"), Ok(Change::Framegen(2)));
        use crate::streamline::plan::{LiveMode, Mode};
        assert_eq!(parse_change("dlss_mode", "performance"), Ok(Change::DlssMode(LiveMode::Mode(Mode::Performance))));
        assert_eq!(parse_change("dlss_mode", "off"), Ok(Change::DlssMode(LiveMode::Off)));
        assert_eq!(parse_change("dlss_mode", "auto"), Ok(Change::DlssMode(LiveMode::Auto)));
        assert!(parse_change("dlss_mode", "fastest").is_err());
        assert_eq!(parse_change("time_of_day", "22"), Ok(Change::Time(22, None)));
        assert_eq!(parse_change("time_of_day", "5:45"), Ok(Change::Time(5, Some(45))));
        assert!(parse_change("time_of_day", "25").is_err());
        assert_eq!(parse_change("time_scale", "0.5"), Ok(Change::Scale(0.5)));
        assert!(parse_change("time_scale", "3").is_err());
        use crate::reflection::Live;
        assert_eq!(parse_change("reflection_miss", "black"), Ok(Change::Reflection(Live::Level(0.0))));
        assert_eq!(parse_change("reflection_miss", "title"), Ok(Change::Reflection(Live::Title)));
        assert_eq!(parse_change("reflection_miss", "grey:0.3"), Ok(Change::Reflection(Live::Level(0.3))));
        assert_eq!(parse_change("reflection_miss", "launch"), Ok(Change::Reflection(Live::Launch)));
        assert!(parse_change("reflection_miss", "grey:-1").is_err());
        assert!(parse_change("reflection_miss", "shiny").is_err());
        assert_eq!(parse_change("indirect_batch", "1"), Ok(Change::Batches(Some(1))));
        assert_eq!(parse_change("indirect_batch", "launch"), Ok(Change::Batches(None)));
        assert!(parse_change("indirect_batch", "3").is_err());
        assert_eq!(parse_change("indirect_window", "0"), Ok(Change::Windows(Some(false))));
        assert_eq!(parse_change("indirect_window", "launch"), Ok(Change::Windows(None)));
        assert!(parse_change("indirect_window", "2").is_err());
        assert_eq!(parse_change("refresh_waits_writers", "1"), Ok(Change::WaitsWriters(true)));
        assert_eq!(parse_change("refresh_waits_writers", "off"), Ok(Change::WaitsWriters(false)));
        assert!(parse_change("refresh_waits_writers", "2").is_err());
        for s in &SWITCHES {
            let on_offer = if s.name == "late_wait_lists" { lists_choices() } else { s.choices };
            for choice in on_offer {
                assert!(parse_change(s.name, choice).is_ok(), "{} {choice}", s.name);
            }
        }
    }

    /// The no-hit rule as before it was live (`VICTORY_BVH_NO_HIT`, else on
    /// only with `VICTORY_BVH_BUILDER=1`), and the live flip.
    #[test]
    fn no_hit_starts_as_the_launch_says_and_flips() {
        use std::ffi::OsStr;
        let before = |no_hit: Option<&str>, builder: Option<&str>| match no_hit {
            Some(v) => v == "1",
            None => builder.is_some_and(|v| v == "1"),
        };
        for no_hit in [None, Some("1"), Some("0"), Some("yes")] {
            for builder in [None, Some("1"), Some("0")] {
                assert_eq!(
                    crate::pipeline::parse_no_hit(no_hit.map(OsStr::new), builder.map(OsStr::new)),
                    before(no_hit, builder),
                    "{no_hit:?} {builder:?}"
                );
            }
        }
        let launched = crate::pipeline::no_hit();
        apply(Change::NoHit(!launched)).unwrap();
        assert_eq!(crate::pipeline::no_hit(), !launched);
        assert_eq!(crate::pipeline::structures_walked(), launched);
        assert_eq!(switch_value("bvh_no_hit").as_deref(), Some(if launched { "0" } else { "1" }));
        apply(Change::NoHit(launched)).unwrap();
        assert_eq!(crate::pipeline::no_hit(), launched);
    }

    /// The reflection and indirect switches flip and come back to the
    /// launch's value (`launch`).
    #[test]
    fn reflection_and_indirect_switches_flip_and_come_back() {
        let launch = [switch_value("reflection_miss"), switch_value("indirect_batch"), switch_value("indirect_window")];
        assert!(launch.iter().all(|v| v.as_deref().is_some_and(|v| v.starts_with("launch"))), "{launch:?}");
        apply(Change::Reflection(crate::reflection::Live::Title)).unwrap();
        assert_eq!(switch_value("reflection_miss").as_deref(), Some("title"));
        apply(Change::Reflection(crate::reflection::Live::Level(0.3))).unwrap();
        assert_eq!(switch_value("reflection_miss").as_deref(), Some("grey:0.3"));
        apply(Change::Batches(Some(1))).unwrap();
        assert_eq!(switch_value("indirect_batch").as_deref(), Some("1"));
        apply(Change::Windows(Some(false))).unwrap();
        assert_eq!(switch_value("indirect_window").as_deref(), Some("0"));
        apply(Change::Reflection(crate::reflection::Live::Launch)).unwrap();
        apply(Change::Batches(None)).unwrap();
        apply(Change::Windows(None)).unwrap();
        assert_eq!([switch_value("reflection_miss"), switch_value("indirect_batch"), switch_value("indirect_window")], launch);
    }

    /// The targeted wait for refreshes flips while the title runs and says
    /// so everywhere the switches are read.
    #[test]
    fn refresh_waits_writers_flips_live() {
        let launched = crate::host::refresh_waits_writers();
        apply(Change::WaitsWriters(!launched)).unwrap();
        assert_eq!(crate::host::refresh_waits_writers(), !launched);
        assert_eq!(switch_value("refresh_waits_writers").as_deref(), Some(if launched { "0" } else { "1" }));
        assert_eq!(Settings::now().waits_writers, !launched);
        assert!(shown("refresh_waits_writers"));
        apply(Change::WaitsWriters(launched)).unwrap();
        assert_eq!(crate::host::refresh_waits_writers(), launched);
    }

    /// The alpha cascade pass's switch: runs unless the launch says `1`,
    /// flips live, and is written for a launcher only when it skips.
    #[test]
    fn cascade_alpha_skip_flips_live() {
        use std::ffi::OsStr;
        assert!(!crate::pipeline::parse_cascade_alpha_skip(None));
        assert!(crate::pipeline::parse_cascade_alpha_skip(Some(OsStr::new("1"))));
        assert!(!crate::pipeline::parse_cascade_alpha_skip(Some(OsStr::new("0"))));
        assert!(!crate::pipeline::parse_cascade_alpha_skip(Some(OsStr::new("skip"))));
        assert_eq!(parse_change("cascade_alpha", "skip"), Ok(Change::CascadeSkip(true)));
        assert_eq!(parse_change("cascade_alpha", "run"), Ok(Change::CascadeSkip(false)));
        assert!(parse_change("cascade_alpha", "maybe").is_err());
        let launched = crate::pipeline::cascade_alpha_skipped();
        apply(Change::CascadeSkip(!launched)).unwrap();
        assert_eq!(crate::pipeline::cascade_alpha_skipped(), !launched);
        assert_eq!(switch_value("cascade_alpha").as_deref(), Some(if launched { "run" } else { "skip" }));
        assert_eq!(Settings::now().cascade_skip, !launched);
        // The menu's next step: from the value whoever set it.
        let choices = SWITCHES.iter().find(|s| s.name == "cascade_alpha").unwrap().choices;
        apply(Change::CascadeSkip(false)).unwrap();
        assert_eq!(next_choice("cascade_alpha", choices), "skip");
        apply(Change::CascadeSkip(true)).unwrap();
        assert_eq!(next_choice("cascade_alpha", choices), "run");
        apply(Change::CascadeSkip(launched)).unwrap();
        assert_eq!(crate::pipeline::cascade_alpha_skipped(), launched);
        let mut s = Settings::from_vars(vars(&[("VICTORY_CASCADE_ALPHA_SKIP", "1")]));
        assert!(s.cascade_skip);
        assert!(s.to_cmd("t").contains("set \"VICTORY_CASCADE_ALPHA_SKIP=1\"\r\n"));
        s.cascade_skip = false;
        assert!(!s.to_cmd("t").contains("CASCADE_ALPHA"));
    }

    /// `water_inscatter`: null (black) unless the launch says `title`; flips live and is
    /// written for a launcher both ways; the two water passes get s1+80 zeroed only when null.
    #[test]
    fn water_inscatter_flips_live() {
        assert_eq!(crate::draw::parse_water_inscatter(None), Ok(true));
        assert_eq!(crate::draw::parse_water_inscatter(Some("null")), Ok(true));
        assert_eq!(crate::draw::parse_water_inscatter(Some("title")), Ok(false));
        assert!(crate::draw::parse_water_inscatter(Some("grey")).is_err());
        assert_eq!(parse_change("water_inscatter", "title"), Ok(Change::WaterNull(false)));
        assert_eq!(parse_change("water_inscatter", "null"), Ok(Change::WaterNull(true)));
        assert!(parse_change("water_inscatter", "maybe").is_err());
        let launched = crate::draw::water_inscatter_null();
        apply(Change::WaterNull(false)).unwrap();
        assert_eq!(switch_value("water_inscatter").as_deref(), Some("title"));
        assert!(crate::draw::zero_views_of("5dc3b25986622949").is_empty());
        apply(Change::WaterNull(true)).unwrap();
        assert_eq!(switch_value("water_inscatter").as_deref(), Some("null"));
        assert_eq!(crate::draw::zero_views_of("5dc3b25986622949"), vec![(1, 80)]);
        assert_eq!(crate::draw::zero_views_of("6F225B641C5B0708"), vec![(1, 80)]);
        // (CS_Transmission: its own s1+40 by `water_scatter`, never s1+80.)
        assert!(!crate::draw::zero_views_of("cad2edef5ecea3ba").contains(&(1, 80)));
        let choices = SWITCHES.iter().find(|s| s.name == "water_inscatter").unwrap().choices;
        assert_eq!(next_choice("water_inscatter", choices), "title");
        apply(Change::WaterNull(launched)).unwrap();
        let s = Settings::from_vars(vars(&[("VICTORY_WATER_INSCATTER", "title")]));
        assert!(!s.water_null);
        assert!(s.to_cmd("t").contains("set \"VICTORY_WATER_INSCATTER=title\"\r\n"));
        assert!(!Settings::from_vars(vars(&[])).to_cmd("t").contains("WATER_INSCATTER"));
        assert!(Settings::from_vars(vars(&[])).water_null);
        // `water_scatter`: CS_Transmission's s1+40, black unless `title` is asked.
        assert_eq!(crate::draw::parse_water_scatter(None), Ok(true));
        assert_eq!(crate::draw::parse_water_scatter(Some("title")), Ok(false));
        assert_eq!(parse_change("water_scatter", "null"), Ok(Change::ScatterNull(true)));
        assert!(parse_change("water_scatter", "grey").is_err());
        let launched = crate::draw::water_scatter_null();
        apply(Change::ScatterNull(true)).unwrap();
        assert_eq!(switch_value("water_scatter").as_deref(), Some("null"));
        assert!(crate::draw::zero_views_of("cad2edef5ecea3ba").contains(&(1, 40)));
        apply(Change::ScatterNull(false)).unwrap();
        assert!(!crate::draw::zero_views_of("cad2edef5ecea3ba").contains(&(1, 40)));
        apply(Change::ScatterNull(launched)).unwrap();
        assert!(Settings::from_vars(vars(&[("VICTORY_WATER_SCATTER", "title")])).to_cmd("t").contains("VICTORY_WATER_SCATTER=title"));
        assert!(!Settings::from_vars(vars(&[])).to_cmd("t").contains("WATER_SCATTER"));
        assert!(Settings::from_vars(vars(&[])).scatter_null);
    }

    /// The menu's stepping buttons find the value now among their choices,
    /// in the forms [`switch_value`] gives.
    #[test]
    fn choices_are_found_from_the_value_now() {
        let reflection = &crate::reflection::LIVE_CHOICES;
        assert_eq!(choice_index("launch (black)", reflection), Some(0));
        assert_eq!(choice_index("black", reflection), Some(1));
        assert_eq!(choice_index("title", reflection), Some(2));
        assert_eq!(choice_index("grey:0.3", reflection), Some(4));
        assert_eq!(choice_index("grey:0.7", reflection), None);
        let ambient = &crate::ambient::CHOICES;
        assert_eq!(choice_index("estimate 0.8", ambient), Some(0));
        assert_eq!(choice_index("constant:100", ambient), Some(2));
        assert_eq!(choice_index("constant:1000", ambient), Some(3));
        assert_eq!(choice_index("off", ambient), Some(4));
        assert_eq!(choice_index("launch (2)", &["launch", "0", "1", "2"]), Some(0));
        assert_eq!(choice_index("2", &["launch", "0", "1", "2"]), Some(3));
        // Every value a switch shows for one of its choices is found again.
        for s in &SWITCHES {
            assert!(switch_value(s.name).is_some(), "{}", s.name);
        }
    }

    /// The controls that need what tests do not have are hidden and
    /// refused, the others shown.
    #[test]
    fn controls_without_their_needs_are_hidden() {
        // Frame generation is refused without the launch having made it ready.
        if !crate::streamline::framegen_live() {
            assert!(apply(Change::Framegen(2)).is_err());
            assert!(apply(Change::Framegen(0)).is_err());
        }
        // DLSS modes are refused without DLSS running; auto is always taken.
        if !crate::streamline::dlss_ready() {
            use crate::streamline::plan::{LiveMode, Mode};
            assert!(apply(Change::DlssMode(LiveMode::Mode(Mode::Quality))).is_err());
            assert!(apply(Change::DlssMode(LiveMode::Off)).is_err());
            assert!(apply(Change::DlssMode(LiveMode::Auto)).is_ok());
            assert!(switch_value("dlss_mode").unwrap().starts_with("not running"));
        }
        assert!(shown("late_wait_lists") && shown("bvh_no_hit") && shown("ambient"));
        if !memory::write_on() {
            assert!(!shown("time_of_day") && !shown("time_scale"));
            assert!(apply(Change::Time(22, None)).is_err());
            assert!(apply(Change::Scale(1.0)).is_err());
        }
        if !capture_on() {
            assert!(!shown("dump_next_frame"));
            assert!(apply(Change::DumpNext).is_err());
        }
    }

    #[test]
    fn keys_by_name() {
        assert_eq!(key_code("Enter"), Some(0x0D));
        assert_eq!(key_code("esc"), Some(0x1B));
        assert_eq!(key_code("a"), Some(b'A'));
        assert_eq!(key_code("7"), Some(b'7'));
        assert_eq!(key_code("Space"), Some(0x20));
        assert_eq!(key_code("F1"), Some(0x70));
        assert_eq!(key_code("F12"), Some(0x7B));
        assert_eq!(key_code("F8"), None);
        assert_eq!(key_code("F13"), None);
        assert_eq!(key_code("Win"), None);
        assert_eq!(key_code("ab"), None);
        assert_eq!(key_code("!"), None);
    }

    /// Keys pressed one after the other, each only while it is held.
    #[test]
    fn pressed_keys_are_held_in_turn() {
        let took = press(&[b'Q', b'Z'], Duration::from_millis(150), Duration::from_millis(50));
        assert_eq!(took, Duration::from_millis(400));
        let now = injected_keys();
        assert!(now.contains(&b'Q') && !now.contains(&b'Z'), "{now:?}");
        std::thread::sleep(Duration::from_millis(250));
        let later = injected_keys();
        assert!(later.contains(&b'Z') && !later.contains(&b'Q'), "{later:?}");
        std::thread::sleep(Duration::from_millis(250));
        assert!(injected_keys().iter().all(|k| ![b'Q', b'Z'].contains(k)));
    }

    /// The tests that publish frames, one at a time.
    static PUBLISHING: Mutex<()> = Mutex::new(());

    /// Paused, the frame line is made as ever: its counters drained, its
    /// numbers published; only nothing is logged.
    #[test]
    fn paused_frame_lines_still_drain_and_publish() {
        let _one = PUBLISHING.lock().unwrap_or_else(|e| e.into_inner());
        PAUSED.store(true, Ordering::Relaxed);
        let mut meter = crate::host::Meter::new();
        meter.frames = 9;
        meter.since = Instant::now() - Duration::from_secs(2);
        crate::host::SUBMISSION_US[0].store(50_000, Ordering::Relaxed);
        meter.frame(windows::Win32::Foundation::HWND(std::ptr::null_mut()));
        PAUSED.store(false, Ordering::Relaxed);
        let (f, _) = last_frame().unwrap();
        // 50 ms over the 10 frames counted.
        assert!(f.preparing >= 4.99 && f.fps > 4.0 && f.fps < 5.1, "{f:?}");
        assert_eq!(meter.frames, 0, "the meter started again");
    }

    /// A capped launch (no interval of its own, as in the tests) cannot be
    /// changed to another cap while it runs.
    #[test]
    fn the_frame_cap_is_live_only_after_an_uncapped_launch() {
        assert!(!cap_live());
        assert!(!set_cap30(true));
        assert!(apply(Change::Cap30(true)).is_err());
        assert!(!CAP30.load(Ordering::Relaxed));
    }

    #[test]
    fn stats_read_what_the_frame_line_published() {
        let _one = PUBLISHING.lock().unwrap_or_else(|e| e.into_inner());
        let f = Frame { fps: 19.8, ms: 50.5, preparing: 31.5, gpu: 2.0, draws: 11000.0 };
        publish(f, 0);
        let (got, age) = last_frame().unwrap();
        assert_eq!(got, f);
        assert!(age < Duration::from_secs(5));
        let text = Stats { frame: Some((f, age)), pace: None, vram: Some([15000, 9000, 300]), ram: (12000, 20000), frames: 5 }.text();
        assert!(text.contains("19.8 fps") && text.contains("preparing 31.5 ms") && text.contains("VRAM 9000 / 15000 MB"), "{text}");
        let j = Stats { frame: Some((f, age)), pace: None, vram: None, ram: (1, 2), frames: 5 }.json().to_json();
        assert!(j.contains("\"fps\":19.8") && j.contains("\"preparing_ms\":31.5") && j.contains("\"draws_per_frame\":11000"), "{j}");
    }

    #[test]
    fn frame_pace_get_stats_reports_only_a_completed_second() {
        let mut stats = Stats { frame: None, pace: None, vram: None, ram: (0, 0), frames: 0 };
        assert!(!stats.json().to_json().contains("\"pace_"));
        stats.pace = Some(super::super::pace::Summary {
            frames: 4,
            p50: 16.5,
            p90: 52.0,
            p99: 110.0,
            max: 111.75,
            over: [3, 2, 1],
            ..Default::default()
        });
        let j = stats.json().to_json();
        for expected in [
            "\"pace_frames\":4", "\"pace_p50_ms\":16.5", "\"pace_p90_ms\":52",
            "\"pace_p99_ms\":110", "\"pace_max_ms\":111.8", "\"pace_over33\":3",
            "\"pace_over50\":2", "\"pace_over100\":1",
        ] {
            assert!(j.contains(expected), "missing {expected}: {j}");
        }
    }

    #[test]
    fn the_menu_window_is_none_until_made() {
        assert!(!is_menu_window(0));
        assert!(!is_menu_window(0x1234));
    }

    /// The live switches of `crate::perf` are in the list under their own
    /// names, variables and choices, and a value is checked before anything
    /// changes. (Only refusals here: setting one would change the switch for
    /// the other tests of this process.)
    #[test]
    fn perf_switches_match_their_module() {
        for live in crate::perf::ALL {
            let s = SWITCHES.iter().find(|s| s.name == live.name).expect(live.name);
            assert_eq!((s.var, s.choices), (live.var, live.choices));
            assert_eq!(switch_value(live.name), Some(live.text()));
            assert!(parse_change(live.name, "no such choice").is_err());
            for &c in live.choices {
                assert_eq!(parse_change(live.name, c), Ok(Change::Perf(live.name, c)));
            }
        }
        assert_eq!(parse_change("readback_pending", " on "), Ok(Change::Perf("readback_pending", "1")));
        assert_eq!(parse_change("tabled_frames", "60"), Ok(Change::Perf("tabled_frames", "60")));
        assert!(parse_change("tabled_frames", "on").is_err());
        assert!(parse_change("nothing_such", "1").unwrap_err().contains("tabled_frames"));
    }

    #[test]
    fn teleport_coords_parse_presets_pairs_triples_and_bounds() {
        assert_eq!(parse_teleport_coords("1"), Ok((-115.0, 3460.0, Some(4.2))));
        assert_eq!(parse_teleport_coords("preset 2"), Ok((-74.0, 3598.0, Some(4.5))));
        assert_eq!(parse_teleport_coords("102.5, 3568.25"), Ok((102.5, 3568.25, None)));
        assert_eq!(parse_teleport_coords("(-115, 3460, 4.2)"), Ok((-115.0, 3460.0, Some(4.2))));
        assert!(parse_teleport_coords("200000, 0").is_err());
        assert!(parse_teleport_coords("10, 20, 99999").is_err());
        assert!(parse_teleport_coords("not coords").is_err());
        assert!(trigger_teleport(0.0, 0.0, None).is_err());
    }
}
