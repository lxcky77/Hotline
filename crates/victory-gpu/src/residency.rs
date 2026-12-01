//! Host-memory admission for speculative texture work and reusable upload storage.
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};

const MIB: u64 = 1 << 20;
const GIB: u64 = 1 << 30;
static PRESSURED: AtomicBool = AtomicBool::new(false);
static HEADROOM: AtomicU64 = AtomicU64::new(u64::MAX);
static LAST_PHYSICAL: AtomicU64 = AtomicU64::new(u64::MAX);
static LAST_COMMIT: AtomicU64 = AtomicU64::new(u64::MAX);

/// The PC's memory as the pressure logic sees it: the system's numbers, or
/// with `VICTORY_SIMULATE_RAM_MB` those of a PC with that much RAM
/// ([`simulate`]). Unset: exactly the system's.
pub(crate) fn memory_status() -> Option<MEMORYSTATUSEX> {
    let mut status = real_memory_status()?;
    let (total, avail) = simulate(status.ullTotalPhys, status.ullAvailPhys, simulated_total());
    status.ullTotalPhys = total;
    status.ullAvailPhys = avail;
    Some(status)
}

fn real_memory_status() -> Option<MEMORYSTATUSEX> {
    // SAFETY: the API initializes the fields of a correctly sized structure.
    let mut status: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    status.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
    (unsafe { GlobalMemoryStatusEx(&mut status) } != 0).then_some(status)
}

// ---- Low RAM (LOWRAM-3): shed windows and host texture copies by the PC's free RAM ----

/// `VICTORY_SIMULATE_RAM_MB`: the PC is taken to have this much RAM, the
/// rest of the PC using what it uses now (to try 16 GB behaviour on a
/// larger PC). Unset or 0: the real numbers.
fn simulated_total() -> Option<u64> {
    static SIM: OnceLock<Option<u64>> = OnceLock::new();
    *SIM.get_or_init(|| mb_from(std::env::var("VICTORY_SIMULATE_RAM_MB").ok().as_deref()).filter(|&b| b > 0))
}

fn mb_from(raw: Option<&str>) -> Option<u64> {
    raw.and_then(|v| v.trim().parse::<u64>().ok()).map(|mb| mb.saturating_mul(MIB))
}

fn mb_env(name: &str, default_mb: u64) -> u64 {
    mb_from(std::env::var(name).ok().as_deref()).unwrap_or(default_mb * MIB)
}

/// (total, free) of a PC with `sim` bytes of RAM whose other users hold what
/// they hold on this one: free less the RAM this PC has beyond `sim`.
pub(crate) fn simulate(total: u64, avail: u64, sim: Option<u64>) -> (u64, u64) {
    match sim {
        Some(s) if s < total => (s, avail.saturating_sub(total - s)),
        _ => (total, avail),
    }
}

/// `VICTORY_LOW_RAM`: `1` on; `auto` on when the PC has at most 20 GB of
/// RAM; else (the default) off.
pub(crate) fn low_ram_from(raw: Option<&str>, total: Option<u64>) -> bool {
    match raw.map(str::trim) {
        Some("1") | Some("on") => true,
        Some("auto") => total.is_some_and(|t| t <= 20 * GIB),
        _ => false,
    }
}

victory_core::launch_var!("VICTORY_LOW_RAM", "0", "The low-RAM mode: 1 on, auto with 20 GiB of RAM or less");

pub(crate) fn low_ram_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let total = memory_status().map(|s| s.ullTotalPhys);
        let on = low_ram_from(std::env::var("VICTORY_LOW_RAM").ok().as_deref(), total);
        let real = real_memory_status();
        tracing::info!(
            on,
            floor_mb = low_ram_floor() >> 20,
            target_mb = low_ram_target() >> 20,
            per_pass_mb = low_ram_pass_budget() >> 20,
            windows_cap_mb = low_ram_windows_cap() >> 20,
            textures_cap_mb = low_ram_textures_cap() >> 20,
            total_mb = total.unwrap_or(0) >> 20,
            real_total_mb = real.map_or(0, |s| s.ullTotalPhys >> 20),
            real_free_mb = real.map_or(0, |s| s.ullAvailPhys >> 20),
            simulated_mb = simulated_total().unwrap_or(0) >> 20,
            last_ditch_frames = last_ditch_frames_from(on, std::env::var("VICTORY_LOW_RAM_ROOM_FRAMES").ok().as_deref()),
            "low RAM shedding (VICTORY_LOW_RAM)"
        );
        on
    })
}

/// `VICTORY_LOW_RAM_FLOOR_MB` (1536): under this much free RAM the shedding starts.
fn low_ram_floor() -> u64 {
    static V: OnceLock<u64> = OnceLock::new();
    *V.get_or_init(|| mb_env("VICTORY_LOW_RAM_FLOOR_MB", 1536))
}

/// `VICTORY_LOW_RAM_TARGET_MB` (512): the shedding stops once free RAM is
/// this much above the floor.
fn low_ram_target() -> u64 {
    static V: OnceLock<u64> = OnceLock::new();
    *V.get_or_init(|| mb_env("VICTORY_LOW_RAM_TARGET_MB", 512))
}

/// `VICTORY_LOW_RAM_SHED_MB` (256): at most this much is let go by the
/// shedding in one pass (a second), the least lately used first.
fn low_ram_pass_budget() -> u64 {
    static V: OnceLock<u64> = OnceLock::new();
    *V.get_or_init(|| mb_env("VICTORY_LOW_RAM_SHED_MB", 256))
}

/// `VICTORY_LOW_RAM_WINDOWS_MB` (2048): windows past this many bytes are
/// still made (counted, never refused: a refused window was a draw skipped).
fn low_ram_windows_cap() -> u64 {
    static V: OnceLock<u64> = OnceLock::new();
    *V.get_or_init(|| mb_env("VICTORY_LOW_RAM_WINDOWS_MB", 2048))
}

/// `VICTORY_LOW_RAM_TEXTURES_MB` (1024): host texture copies past this many
/// bytes are still made (counted, never refused: a texture left waiting was
/// drawn as nothing).
fn low_ram_textures_cap() -> u64 {
    static V: OnceLock<u64> = OnceLock::new();
    *V.get_or_init(|| mb_env("VICTORY_LOW_RAM_TEXTURES_MB", 1024))
}

/// With `VICTORY_LOW_RAM`: no window or texture copy asked for in the last
/// so many frames (the frames in flight with them) is let go for RAM.
pub(crate) const SHED_IDLE_FRAMES: u64 = 4;
/// ... nor one asked for in the last so many milliseconds (the shedding sweep).
pub(crate) const SHED_IDLE_MS: u64 = 500;
/// A pass that let go less than this freed nothing useful: the shedding pauses.
const USEFUL_PASS: u64 = 32 * MIB;
const PAUSE_MIN_MS: u64 = 2_000;
const PAUSE_MAX_MS: u64 = 30_000;

/// The shedding's state: on (free RAM went under the floor and has not come
/// back to floor + target), paused until (ms; 0 not paused), the last pause.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Shed {
    pub(crate) on: bool,
    pub(crate) paused_until: u64,
    pub(crate) backoff: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ShedEvent {
    None,
    Started,
    Stopped,
    Paused(u64),
    Resumed,
}

impl Shed {
    pub(crate) fn active(&self) -> bool {
        self.on && self.paused_until == 0
    }
}

/// One step of the shedding (each refresh, once a second): starts under
/// `floor`, stops at `floor + target`; `freed` is what the last whole pass
/// let go while active. A pass that freed nothing useful pauses it (2 s,
/// doubling to 30 s); a useful one resets the pause. With a simulated PC
/// whose free RAM sits under the floor for good, it so sheds in short
/// bursts and rests, not without end.
pub(crate) fn next_shed(s: Shed, physical: u64, floor: u64, target: u64, now: u64, freed: Option<u64>) -> (Shed, ShedEvent) {
    if !s.on {
        return if physical < floor {
            (Shed { on: true, paused_until: 0, backoff: 0 }, ShedEvent::Started)
        } else {
            (s, ShedEvent::None)
        };
    }
    if physical >= floor.saturating_add(target) {
        return (Shed::default(), ShedEvent::Stopped);
    }
    if s.paused_until != 0 {
        return if now >= s.paused_until {
            (Shed { paused_until: 0, ..s }, ShedEvent::Resumed)
        } else {
            (s, ShedEvent::None)
        };
    }
    match freed {
        Some(f) if f < USEFUL_PASS => {
            let backoff = s.backoff.saturating_mul(2).clamp(PAUSE_MIN_MS, PAUSE_MAX_MS);
            (Shed { on: true, paused_until: now.saturating_add(backoff).max(1), backoff }, ShedEvent::Paused(backoff))
        }
        Some(_) => (Shed { backoff: 0, ..s }, ShedEvent::None),
        None => (s, ShedEvent::None),
    }
}

/// The state and whether it was active at the last step.
static SHED: std::sync::Mutex<(Shed, bool)> = std::sync::Mutex::new((
    Shed { on: false, paused_until: 0, backoff: 0 },
    false,
));
static SHEDDING: AtomicBool = AtomicBool::new(false);
/// Bytes let go by the shedding in this pass.
static PASS_FREED: AtomicU64 = AtomicU64::new(0);

/// Indexes of [`LOW_RAM_COUNTS`].
pub(crate) const WINDOWS_SHED: usize = 0;
pub(crate) const WINDOWS_SHED_BYTES: usize = 1;
/// Draws that went without their window (its memory could not be made): must be 0.
pub(crate) const DRAWS_SKIPPED: usize = 2;
/// Windows made past `VICTORY_LOW_RAM_WINDOWS_MB` (overcommitted).
pub(crate) const WINDOWS_OVER_CAP: usize = 3;
pub(crate) const PRELUDES_DROPPED: usize = 4;
pub(crate) const TEXTURES_SHED: usize = 5;
pub(crate) const TEXTURES_SHED_BYTES: usize = 6;
/// Let go while used in the last [`SHED_IDLE_FRAMES`] frames: must be 0.
pub(crate) const RECENT_EVICTIONS: usize = 7;
/// Host texture copies made past `VICTORY_LOW_RAM_TEXTURES_MB` (overcommitted).
pub(crate) const TEXTURES_OVER_CAP: usize = 8;
pub(crate) const PAUSES: usize = 9;
pub(crate) const LOW_RAM_N: usize = 10;
pub(crate) static LOW_RAM_COUNTS: [AtomicU64; LOW_RAM_N] = [const { AtomicU64::new(0) }; LOW_RAM_N];

fn count(i: usize, by: u64) {
    LOW_RAM_COUNTS[i].fetch_add(by, Ordering::Relaxed);
}

/// Whether the shedding is on and not paused now (with `VICTORY_LOW_RAM`
/// only; decided once a second by [`shed_refresh`]).
pub(crate) fn shedding() -> bool {
    low_ram_on() && SHEDDING.load(Ordering::Relaxed)
}

/// The shedding's step, from [`refresh`]; says so when it changes.
fn shed_refresh(physical: u64, commit: u64) {
    if !low_ram_on() {
        return;
    }
    let now = crate::host::coarse_ms();
    let mut guard = SHED.lock().unwrap_or_else(|e| e.into_inner());
    let (s, was_active) = *guard;
    let freed = PASS_FREED.swap(0, Ordering::Relaxed);
    let (next, event) = next_shed(s, physical, low_ram_floor(), low_ram_target(), now, was_active.then_some(freed));
    *guard = (next, next.active());
    SHEDDING.store(next.active(), Ordering::Relaxed);
    drop(guard);
    let c = low_ram_counts();
    match event {
        ShedEvent::None => {}
        ShedEvent::Started => tracing::warn!(
            frame = crate::frame::current(),
            physical_free_mib = physical >> 20,
            available_commit_mib = commit >> 20,
            until_free_mib = (low_ram_floor() + low_ram_target()) >> 20,
            per_pass_mib = low_ram_pass_budget() >> 20,
            idle_frames = SHED_IDLE_FRAMES,
            "low RAM: shedding idle windows and host texture copies, least lately used first"
        ),
        ShedEvent::Stopped => tracing::info!(
            physical_free_mib = physical >> 20,
            counts = %counts_text(&c),
            "low RAM: shedding stopped"
        ),
        ShedEvent::Paused(ms) => {
            count(PAUSES, 1);
            let n = c[PAUSES] + 1;
            if n <= 20 || n % 50 == 0 {
                tracing::info!(
                    physical_free_mib = physical >> 20,
                    pass_freed_mib = freed >> 20,
                    pause_ms = ms,
                    counts = %counts_text(&c),
                    "low RAM: shedding paused (the last pass freed nothing useful)"
                );
            }
        }
        ShedEvent::Resumed => tracing::debug!(physical_free_mib = physical >> 20, "low RAM: shedding resumed"),
    }
}

/// The counts as one line's text.
pub(crate) fn counts_text(c: &[u64; LOW_RAM_N]) -> String {
    format!(
        "windows shed {} ({} MB), textures shed {} ({} MB), used lately when let go {}, draws without their window {}, \
         made past the caps {} windows / {} texture copies, pauses {}, preludes dropped {}",
        c[WINDOWS_SHED],
        c[WINDOWS_SHED_BYTES] >> 20,
        c[TEXTURES_SHED],
        c[TEXTURES_SHED_BYTES] >> 20,
        c[RECENT_EVICTIONS],
        c[DRAWS_SKIPPED],
        c[WINDOWS_OVER_CAP],
        c[TEXTURES_OVER_CAP],
        c[PAUSES],
        c[PRELUDES_DROPPED]
    )
}

pub(crate) fn low_ram_counts() -> [u64; LOW_RAM_N] {
    std::array::from_fn(|i| LOW_RAM_COUNTS[i].load(Ordering::Relaxed))
}

/// (ms, frames) a window must be idle for the sweep to let it go: while
/// shedding at most `SHED_IDLE_MS`, never fewer than `SHED_IDLE_FRAMES`.
pub(crate) fn window_sweep_idle(shedding: bool, idle_ms: u64, frames: u64) -> (u64, u64) {
    if shedding { (idle_ms.min(SHED_IDLE_MS), frames.max(SHED_IDLE_FRAMES)) } else { (idle_ms, frames) }
}

/// Frames a window must be idle to go for room in the shared memory
/// (`shadow::let_go_for_room`): with `VICTORY_LOW_RAM` never fewer than
/// `SHED_IDLE_FRAMES`; else the frame before, as always.
pub(crate) fn room_idle_frames(low_ram: bool) -> u64 {
    if low_ram { SHED_IDLE_FRAMES } else { 1 }
}

/// [`room_idle_frames`] now.
pub(crate) fn room_frames() -> u64 {
    room_idle_frames(low_ram_on())
}

/// Frames a window must be idle to go in the last-ditch trim after the
/// shared memory ran out (`Host::recover_shared`): 1, the frame before, with
/// `VICTORY_LOW_RAM` too, where [`room_frames`] waits 4. At world entry the
/// scene asks for every window every frame, so in a 16 GB PC's log every
/// "shared memory full" trim at 4 frames gave back 0 MB, and the allocation
/// failed. Now a window used one to three frames ago goes and is copied again
/// when asked for. `VICTORY_LOW_RAM_ROOM_FRAMES` (1 to 64) sets it under
/// `VICTORY_LOW_RAM`; 4 is the old rule. Without `VICTORY_LOW_RAM` it is 1,
/// as it always was.
pub(crate) fn last_ditch_frames() -> u64 {
    static V: OnceLock<u64> = OnceLock::new();
    *V.get_or_init(|| last_ditch_frames_from(low_ram_on(), std::env::var("VICTORY_LOW_RAM_ROOM_FRAMES").ok().as_deref()))
}

/// [`last_ditch_frames`] for `VICTORY_LOW_RAM` on or off and
/// `VICTORY_LOW_RAM_ROOM_FRAMES`' text.
pub(crate) fn last_ditch_frames_from(low_ram: bool, raw: Option<&str>) -> u64 {
    if !low_ram {
        return 1;
    }
    raw.and_then(|v| v.trim().parse::<u64>().ok()).filter(|&n| n >= 1).map_or(1, |n| n.min(64))
}

/// Which of `candidates` (key, last use moment, bytes, idle by the normal
/// rule) go: all idle by the normal rule, and the rest the least lately used
/// first while under `budget` bytes. `None`: no budget (all go).
pub(crate) fn pick_lru<K: Copy>(mut candidates: Vec<(K, u64, u64, bool)>, budget: Option<u64>) -> Vec<K> {
    let Some(budget) = budget else {
        return candidates.into_iter().map(|c| c.0).collect();
    };
    // Least lately used first (a moment is frame << 32 | tenths of a second).
    candidates.sort_by_key(|c| c.1);
    let mut spent = 0u64;
    let mut out = Vec::new();
    for (key, _, bytes, old) in candidates {
        if old {
            out.push(key);
        } else if spent < budget {
            spent = spent.saturating_add(bytes);
            out.push(key);
        }
    }
    out
}

/// What the shedding may still let go in this pass.
pub(crate) fn pass_room() -> u64 {
    low_ram_pass_budget().saturating_sub(PASS_FREED.load(Ordering::Relaxed))
}

/// While shedding: at most once in 20 ms, idle windows go before a new one is made.
pub(crate) fn shed_due() -> bool {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let now = crate::host::coarse_ms();
    let next = NEXT.load(Ordering::Relaxed);
    now >= next && NEXT.compare_exchange(next, now + 20, Ordering::Relaxed, Ordering::Relaxed).is_ok()
}

pub(crate) fn note_windows_shed(n: u64, bytes: u64) {
    if n > 0 {
        count(WINDOWS_SHED, n);
        count(WINDOWS_SHED_BYTES, bytes);
        PASS_FREED.fetch_add(bytes, Ordering::Relaxed);
    }
}

/// Host texture copies let go by the sweep (counted while shedding).
pub(crate) fn note_textures_shed(n: u64, bytes: u64) {
    if n > 0 && shedding() {
        count(TEXTURES_SHED, n);
        count(TEXTURES_SHED_BYTES, bytes);
        PASS_FREED.fetch_add(bytes, Ordering::Relaxed);
    }
}

/// Whether a copy last used at `moment` (`crate::host::moment`) was used in
/// the last `SHED_IDLE_FRAMES` frames, at frame `now_frame`.
pub(crate) fn used_lately_at(moment: u64, now_frame: u64) -> bool {
    moment != 0 && now_frame.saturating_sub(moment >> 32) < SHED_IDLE_FRAMES
}

/// A window or texture copy let go with `VICTORY_LOW_RAM` on: counted (and
/// said, the first times) when it was used lately -- which must not happen.
pub(crate) fn note_let_go(moment: u64) {
    if low_ram_on() && used_lately_at(moment, crate::host::moment() >> 32) {
        count(RECENT_EVICTIONS, 1);
        if LOW_RAM_COUNTS[RECENT_EVICTIONS].load(Ordering::Relaxed) <= 10 {
            tracing::error!(frame = crate::frame::current(), used = moment >> 32, "low RAM: let go a copy used in the last frames");
        }
    }
}

/// A draw that goes without its window (its memory could not be made).
pub(crate) fn note_draw_skipped(len: u64) {
    count(DRAWS_SKIPPED, 1);
    let n = LOW_RAM_COUNTS[DRAWS_SKIPPED].load(Ordering::Relaxed);
    if n <= 20 || n % 1000 == 0 {
        tracing::warn!(len, n, low_ram = low_ram_on(), "low RAM: a window could not be made; the draw goes without it");
    }
}

/// Whether `bytes` are past `cap` while shedding (then what is new is made
/// all the same: counted, said once).
pub(crate) fn over_cap_for(shedding: bool, bytes: u64, cap: u64) -> bool {
    shedding && bytes >= cap
}

/// [`over_cap_for`] now, for a new window of windows already `window_bytes`:
/// counted; never refuses.
pub(crate) fn note_new_window(window_bytes: u64) {
    if over_cap_for(shedding(), window_bytes, low_ram_windows_cap()) {
        count(WINDOWS_OVER_CAP, 1);
        static SAID: AtomicBool = AtomicBool::new(false);
        if !SAID.swap(true, Ordering::Relaxed) {
            tracing::warn!(
                window_mb = window_bytes >> 20,
                "low RAM: windows past VICTORY_LOW_RAM_WINDOWS_MB; made all the same (overcommit, counted)"
            );
        }
    }
}

/// Host texture copies of `filled` bytes may always grow; past the cap
/// while shedding that is counted (said once). True always: a copy refused
/// left its texture drawn as nothing.
pub(crate) fn texture_copy_room(filled: u64) -> bool {
    if over_cap_for(shedding(), filled, low_ram_textures_cap()) {
        count(TEXTURES_OVER_CAP, 1);
        static SAID: AtomicBool = AtomicBool::new(false);
        if !SAID.swap(true, Ordering::Relaxed) {
            tracing::warn!(
                filled_mb = filled >> 20,
                "low RAM: host texture copies past VICTORY_LOW_RAM_TEXTURES_MB; made all the same (overcommit, counted)"
            );
        }
    }
    true
}

/// `VICTORY_SIMULATE_RAM_BALLAST_MB`: so much RAM committed and written
/// once at the first sweep and held (the OS may page it out later).
fn ballast_once() {
    static DONE: std::sync::Once = std::sync::Once::new();
    DONE.call_once(|| {
        let bytes = mb_env("VICTORY_SIMULATE_RAM_BALLAST_MB", 0);
        if bytes == 0 {
            return;
        }
        use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc};
        // SAFETY: a fresh private allocation, written inside its bounds and never freed.
        let at = unsafe { VirtualAlloc(std::ptr::null(), bytes as usize, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE) };
        if at.is_null() {
            tracing::warn!(mb = bytes >> 20, "ballast not allocated (VICTORY_SIMULATE_RAM_BALLAST_MB)");
            return;
        }
        let at = at.cast::<u8>();
        for page in (0..bytes as usize).step_by(4096) {
            // SAFETY: inside the allocation.
            unsafe { at.add(page).write_volatile(1) };
        }
        tracing::info!(mb = bytes >> 20, "ballast held (VICTORY_SIMULATE_RAM_BALLAST_MB)");
    });
}

// The texture sweep may run for seconds inside a single submitted frame.
static NEXT_COMMIT_SAMPLE: AtomicU64 = AtomicU64::new(0);
static AVAILABLE_COMMIT: AtomicU64 = AtomicU64::new(u64::MAX);
static AVAILABLE_PHYS: AtomicU64 = AtomicU64::new(u64::MAX);
static RETRY_UPLOAD_AT: AtomicU64 = AtomicU64::new(0);

/// Back off on every out-of-memory code, not only `E_OUTOFMEMORY`
/// (`VICTORY_OOM_BACKOFF_ALL`, default 1; 0 = as before). ad3lre run 11-27
/// 08:02: 38,079 refusals with "Not enough memory resources are available"
/// in two minutes, then the driver crashed.
fn backoff_all() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_OOM_BACKOFF_ALL").is_none_or(|v| v != "0"))
}

static OOM_SEEN: AtomicU64 = AtomicU64::new(0);

pub(crate) fn allocation_error(error: &windows::core::Error) {
    let code = error.code();
    // ERROR_NOT_ENOUGH_MEMORY, ERROR_OUTOFMEMORY, ERROR_NO_SYSTEM_RESOURCES
    // and ERROR_COMMITMENT_LIMIT as HRESULTs, besides E_OUTOFMEMORY.
    let other_oom = matches!(code.0 as u32, 0x8007_0008 | 0x8007_000E | 0x8007_05AA | 0x8007_05AD);
    if code == windows::Win32::Foundation::E_OUTOFMEMORY || (backoff_all() && other_oom) {
        RETRY_UPLOAD_AT.fetch_max(crate::host::coarse_ms().saturating_add(500), Ordering::Relaxed);
    }
    // Which memory ran out: said at the first refusal and every 2,000th after.
    let n = OOM_SEEN.fetch_add(1, Ordering::Relaxed);
    if n % 2000 == 0 {
        let pc = memory_status();
        let card = crate::host::host().and_then(|h| h.video_memory_groups());
        tracing::warn!(
            refusals = n + 1,
            code = format_args!("{:#010x}", code.0 as u32),
            "out of memory: PC commit free {} of {} MB, RAM free {} of {} MB; card own: budget {} MB, in use {} MB; PC shared with the card: budget {} MB, in use {} MB",
            pc.map_or(0, |s| s.ullAvailPageFile / MIB),
            pc.map_or(0, |s| s.ullTotalPageFile / MIB),
            pc.map_or(0, |s| s.ullAvailPhys / MIB),
            pc.map_or(0, |s| s.ullTotalPhys / MIB),
            card.map_or(0, |c| c[0][0] >> 20),
            card.map_or(0, |c| c[0][1] >> 20),
            card.map_or(0, |c| c[1][0] >> 20),
            card.map_or(0, |c| c[1][1] >> 20),
        );
    }
}

thread_local! {
    static STAGING_DEFERRED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub(crate) fn note_staging_deferred() {
    STAGING_DEFERRED.set(true);
}

pub(crate) fn take_staging_deferred() -> bool {
    STAGING_DEFERRED.replace(false)
}

pub(crate) fn upload_refused() -> bool {
    crate::host::coarse_ms() < RETRY_UPLOAD_AT.load(Ordering::Relaxed)
}

pub(crate) fn effective_commit(physical: u64, pagefile: u64) -> u64 {
    // Dynamic Windows pagefiles can report < 4 GiB before expanding even when
    // plenty of physical RAM is free; include free physical headroom above 2 GiB
    // when > 6 GiB RAM is free so speculative prefetch isn't falsely clamped.
    if physical > 6 * GIB {
        pagefile.max(physical.saturating_sub(2 * GIB))
    } else {
        pagefile
    }
}

fn sample_memory(now: u64) -> (u64, u64) {
    let next = NEXT_COMMIT_SAMPLE.load(Ordering::Relaxed);
    if now >= next
        && NEXT_COMMIT_SAMPLE
            .compare_exchange(next, now.saturating_add(32), Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
        && let Some(status) = memory_status()
    {
        AVAILABLE_PHYS.store(status.ullAvailPhys, Ordering::Relaxed);
        AVAILABLE_COMMIT.store(
            effective_commit(status.ullAvailPhys, status.ullAvailPageFile),
            Ordering::Relaxed,
        );
    }
    (
        AVAILABLE_PHYS.load(Ordering::Relaxed),
        AVAILABLE_COMMIT.load(Ordering::Relaxed),
    )
}

fn sample_commit(now: u64) -> u64 {
    sample_memory(now).1
}

fn has_upload_reserve(commit: u64, bake: bool) -> bool {
    // Keep a protective floor against Rust/game OOM aborts without starving
    // bindless world textures or one-shot ped decoration bakes when steady-state
    // commit headroom sits in the 1-4 GiB range on 32 GiB hosts.
    commit >= if bake { 256 * MIB } else { 512 * MIB }
}

fn has_growth_reserve(commit: u64, bake: bool) -> bool {
    // Growing a fresh 64 MiB upload block for speculative bindless prefetch
    // requires more headroom than reusing slices already committed inside the
    // staging pool.
    commit >= if bake { 256 * MIB } else { 1024 * MIB }
}

/// Leave commit for game allocations and submissions already in flight while
/// still letting bindless textures and one-shot material bakes upload.
pub(crate) fn admit_texture_pass(bake: bool) -> bool {
    let now = crate::host::coarse_ms();
    if now < RETRY_UPLOAD_AT.load(Ordering::Relaxed) {
        return false;
    }
    has_upload_reserve(sample_commit(now), bake)
}

/// Whether the staging allocator may commit a brand-new OS upload buffer
/// (reusing existing free ranges in already-committed pool blocks stays open
/// whenever `admit_texture_pass` is true).
pub(crate) fn allow_staging_growth(bake: bool) -> bool {
    let now = crate::host::coarse_ms();
    if now < RETRY_UPLOAD_AT.load(Ordering::Relaxed) {
        return false;
    }
    // Short of RAM (`VICTORY_LOW_RAM`): reuse what the pool has; bakes still grow it.
    if !bake && shedding() {
        return false;
    }
    has_growth_reserve(sample_commit(now), bake)
}

pub(crate) fn limited_host_ram() -> bool {
    static LIMITED: OnceLock<bool> = OnceLock::new();
    *LIMITED.get_or_init(|| memory_status().is_some_and(|s| s.ullTotalPhys <= 32 * GIB))
}

victory_core::launch_var!("VICTORY_PRESSURE_PHYSICAL", "0", "Host memory pressure judged by physical memory only (1)");

fn physical_only() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_PRESSURE_PHYSICAL").is_some_and(|v| v == "1"))
}

fn next_pressure_for(was: bool, physical: u64, commit: u64, physical_low: bool) -> bool {
    if physical_low {
        if was {
            physical < 2560 * MIB || commit < 6 * GIB
        } else {
            physical <= 1536 * MIB || commit <= 4 * GIB
        }
    } else if was {
        physical < 5 * GIB || commit < 6 * GIB
    } else {
        physical <= 3 * GIB || commit <= 4 * GIB
    }
}

fn next_pressure(was: bool, physical: u64, commit: u64) -> bool {
    next_pressure_for(was, physical, commit, physical_only())
}

/// Host-RAM-pressure idle timeout override for unmapped host texture copies
/// (trustno1 PR #394). Stops private RAM from climbing to ~28 GB when VRAM
/// sits below `vram_keep`'s 88% threshold.
pub(crate) fn host_texture_idle_for(
    pressure: bool,
    critical: bool,
    physical: u64,
    commit: u64,
) -> Option<u64> {
    if critical || physical < 1024 * MIB || commit < 8 * GIB {
        Some(1_500)
    } else if pressure {
        Some(5_000)
    } else {
        None
    }
}

/// Effective host-pressure idle timeout for `resource::let_go_idle`, if any
/// (`VICTORY_HOST_TEXTURE_RECLAIM=0` disables).
pub(crate) fn host_texture_idle_ms() -> Option<u64> {
    static ON: OnceLock<bool> = OnceLock::new();
    if !*ON.get_or_init(|| std::env::var_os("VICTORY_HOST_TEXTURE_RECLAIM").is_none_or(|v| v != "0")) {
        return None;
    }
    let physical = LAST_PHYSICAL.load(Ordering::Relaxed);
    let commit = LAST_COMMIT.load(Ordering::Relaxed);
    if physical == u64::MAX || commit == u64::MAX {
        return None;
    }
    host_texture_idle_for(pressured(), critical_commit() || shedding(), physical, commit)
}

/// Called by the once-per-second submission sweep. A failed sample keeps the last good state.
pub(crate) fn refresh() {
    ballast_once();
    let Some(status) = memory_status() else { return };
    let physical = status.ullAvailPhys;
    let commit = effective_commit(physical, status.ullAvailPageFile);
    shed_refresh(physical, commit);
    LAST_PHYSICAL.store(physical, Ordering::Relaxed);
    LAST_COMMIT.store(commit, Ordering::Relaxed);
    HEADROOM.store(physical.min(commit), Ordering::Relaxed);
    shared_pressure();
    let was = PRESSURED.load(Ordering::Relaxed);
    let pressure = next_pressure(was, physical, commit);
    if pressure != was {
        PRESSURED.store(pressure, Ordering::Relaxed);
        if pressure {
            tracing::warn!(
                pid = std::process::id(),
                frame = crate::frame::current(),
                physical_free_mib = physical >> 20,
                available_commit_mib = commit >> 20,
                buffer_mirror_span_mib = crate::shadow::live_span_bytes() >> 20,
                texture_staging_mib = crate::texture::live_staging_bytes() >> 20,
                spare_scratch_mib = crate::host::ALIVE[4].load(Ordering::Relaxed) >> 20,
                game_filled_gpu_texture_mib = crate::resource::KINDS[1].load(Ordering::Relaxed) >> 20,
                "host memory pressure: limiting texture prefetch and idle upload storage"
            );
        } else {
            tracing::info!(physical_free_mib = physical >> 20, available_commit_mib = commit >> 20, "host memory pressure cleared");
            crate::pipeline::wake_workers();
        }
    }
}

pub(crate) fn headroom() -> Option<u64> {
    let bytes = HEADROOM.load(Ordering::Relaxed);
    (bytes != u64::MAX).then_some(bytes)
}

pub(crate) fn pressured() -> bool {
    PRESSURED.load(Ordering::Relaxed) || crate::shared::is_low()
}

/// Low room in the PC's memory shared with the card (`crate::shared::low`)
/// is a third source of pressure, next to physical memory and commit.
fn shared_pressure() {
    let Some([_, _, budget, used]) = crate::host::host().and_then(|h| h.video_memory()) else { return };
    let was = crate::shared::is_low();
    let now = crate::shared::low(was, budget, used, crate::shared::reserve());
    if now == was {
        return;
    }
    crate::shared::set_low(now);
    if now {
        tracing::warn!(
            frame = crate::frame::current(),
            shared_budget_mb = budget >> 20,
            shared_used_mb = used >> 20,
            "shared memory low: limiting texture prefetch and idle upload storage, sweeping idle windows"
        );
    } else {
        tracing::info!(shared_budget_mb = budget >> 20, shared_used_mb = used >> 20, "shared memory low cleared");
        crate::pipeline::wake_workers();
    }
}

/// True when OS commit headroom is critically low (< 1.5 GiB) or an allocation
/// just failed with `E_OUTOFMEMORY`, requiring emergency throttling.
pub(crate) fn critical_commit() -> bool {
    let now = crate::host::coarse_ms();
    now < RETRY_UPLOAD_AT.load(Ordering::Relaxed) || sample_commit(now) < 1536 * MIB
}

/// A soft per-frame admission limit. A single texture can cross it. The
/// queue retains unserved slots so they can be retried on later frames.
pub(crate) fn prefetch_limit(bytes: u64, pressure: bool, critical: bool, limited: bool, staging: u64) -> u64 {
    if critical {
        bytes.min(16 << 20)
    } else if pressure || (limited && staging >= GIB) {
        bytes.min(64 << 20)
    } else {
        bytes
    }
}

victory_core::launch_var!("VICTORY_PIPELINE_PRESSURE", "0", "Pipeline workers and the speculative prewarm follow host memory (1)");

/// `VICTORY_PIPELINE_PRESSURE=1` (trustno1-coder/VIctory-NVIDIA #1173; off by
/// default): pipeline workers and speculative prewarming follow host memory.
fn pipeline_pressure_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("VICTORY_PIPELINE_PRESSURE").is_ok_and(|v| v.trim() == "1"))
}

/// `VICTORY_LOW_RAM_PIPELINES=1`: the pipeline workers follow the shedding
/// too (off by default).
fn low_ram_pipelines() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("VICTORY_LOW_RAM_PIPELINES").is_ok_and(|v| v.trim() == "1"))
}

/// Maximum number of concurrent general pipeline workers allowed and whether
/// speculative `EARLY` / `slow` prewarming may run under the given host memory state.
///
/// - Critical commit (`refused`, `commit < 1536 MiB`, or `physical < 1536 MiB`):
///   one general worker for requested draws, no speculative prewarming.
/// - Host memory pressure (`pressured`, `physical <= 3 GiB`, or `commit <= 4 GiB`):
///   at most 2 general workers (`(workers / 4).clamp(1, 2)`), no speculative prewarming.
/// - Moderate headroom on limited-RAM hosts (`limited && (physical <= 4 GiB || commit <= 6 GiB)`):
///   half of the general workers (`(workers / 2).max(2)`), prewarming allowed.
/// - Otherwise: all `workers` and prewarming allowed.
pub(crate) fn pipeline_policy(
    workers: usize,
    physical: u64,
    commit: u64,
    pressured: bool,
    refused: bool,
    limited: bool,
) -> (usize, bool) {
    let workers = workers.max(1);
    if refused || commit < 1536 * MIB || physical < 1536 * MIB {
        (1, false)
    } else if pressured || physical <= 3 * GIB || commit <= 4 * GIB {
        ((workers / 4).clamp(1, 2).min(workers), false)
    } else if limited && (physical <= 4 * GIB || commit <= 6 * GIB) {
        ((workers / 2).max(2).min(workers), true)
    } else {
        (workers, true)
    }
}

/// Current `(active_worker_limit, allow_speculative_prewarm)` for the general
/// pipeline worker pool of size `workers`; unlimited unless
/// `VICTORY_PIPELINE_PRESSURE=1`.
pub(crate) fn pipeline_limits(workers: usize) -> (usize, bool) {
    // (`VICTORY_LOW_RAM` while shedding, with `VICTORY_LOW_RAM_PIPELINES=1`
    // only: as with `VICTORY_PIPELINE_PRESSURE=1`. Off by default: the
    // pipelines are not what fills the RAM.)
    let shed = low_ram_pipelines() && shedding();
    if !pipeline_pressure_on() && !shed {
        return (usize::MAX, true);
    }
    let now = crate::host::coarse_ms();
    let (physical, commit) = sample_memory(now);
    let refused = now < RETRY_UPLOAD_AT.load(Ordering::Relaxed);
    pipeline_policy(workers, physical, commit, pressured() || shed, refused, limited_host_ram())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bake_and_lookahead_leave_room_for_live_game_allocations() {
        for (commit, bake, lookahead, growth) in [
            (128 * MIB, false, false, false),
            (256 * MIB, true, false, false),
            (512 * MIB, true, true, false),
            (768 * MIB, true, true, false),
            (1024 * MIB, true, true, true),
        ] {
            assert_eq!(has_upload_reserve(commit, true), bake);
            assert_eq!(has_upload_reserve(commit, false), lookahead);
            assert_eq!(has_growth_reserve(commit, false), growth);
        }
    }

    #[test]
    fn either_constraint_enters_pressure_and_both_must_recover() {
        assert!(next_pressure(false, 12 * GIB, 4 * GIB));
        assert!(next_pressure(false, 3 * GIB, 16 * GIB));
        assert!(next_pressure(true, 4 * GIB, 7 * GIB));
        assert!(next_pressure(true, 6 * GIB, 5 * GIB));
        assert!(!next_pressure(true, 5 * GIB, 6 * GIB));
        assert!(!next_pressure(false, 4 * GIB, 5 * GIB));
    }

    #[test]
    fn prefetch_respects_existing_budgets_and_resumes_after_recovery() {
        assert_eq!(prefetch_limit(512 << 20, false, false, true, GIB), 64 << 20);
        assert_eq!(prefetch_limit(512 << 20, false, false, true, GIB - 1), 512 << 20);
        assert_eq!(prefetch_limit(512 << 20, false, false, false, 2 * GIB), 512 << 20);
        assert_eq!(prefetch_limit(0, true, true, false, 0), 0);
        assert_eq!(prefetch_limit(8 << 20, true, true, false, 0), 8 << 20);
        assert_eq!(prefetch_limit(512 << 20, true, false, false, 0), 64 << 20);
        assert_eq!(prefetch_limit(512 << 20, true, true, false, 0), 16 << 20);
        assert_eq!(prefetch_limit(192 << 20, false, false, false, 0), 192 << 20);
    }

    #[test]
    fn effective_commit_uses_abundant_physical_ram_against_unexpanded_pagefile() {
        assert_eq!(effective_commit(22 * GIB, 1200 * MIB), 20 * GIB);
        assert_eq!(effective_commit(22 * GIB, 24 * GIB), 24 * GIB);
        assert_eq!(effective_commit(5 * GIB, 1200 * MIB), 1200 * MIB);
        assert!(!next_pressure(false, 22 * GIB, effective_commit(22 * GIB, 1200 * MIB)));
    }

    #[test]
    fn physical_pressure_mode_avoids_standby_cache_latch_while_honoring_commit() {
        assert!(!next_pressure_for(false, 2600 * MIB, 41 * GIB, true));
        assert!(next_pressure_for(false, 1536 * MIB, 41 * GIB, true));
        assert!(next_pressure_for(true, 2000 * MIB, 41 * GIB, true));
        assert!(!next_pressure_for(true, 2560 * MIB, 6 * GIB, true));
        assert!(next_pressure_for(false, 8 * GIB, 4 * GIB, true));
    }

    #[test]
    fn host_texture_reclaim_tightens_idle_window_under_host_pressure() {
        assert_eq!(host_texture_idle_for(false, false, 4 * GIB, 16 * GIB), None);
        assert_eq!(host_texture_idle_for(true, false, 2 * GIB, 16 * GIB), Some(5_000));
        assert_eq!(host_texture_idle_for(false, false, 900 * MIB, 16 * GIB), Some(1_500));
        assert_eq!(host_texture_idle_for(false, false, 4 * GIB, 7 * GIB), Some(1_500));
        assert_eq!(host_texture_idle_for(true, true, 4 * GIB, 16 * GIB), Some(1_500));
    }

    #[test]
    fn pipeline_policy_throttles_workers_and_pauses_prewarm_under_pressure() {
        assert_eq!(pipeline_policy(8, 12 * GIB, 12 * GIB, false, false, true), (8, true));
        assert_eq!(pipeline_policy(8, 8 * GIB, 5 * GIB, false, false, true), (4, true));
        assert_eq!(pipeline_policy(16, 8 * GIB, 5 * GIB, false, false, false), (16, true));
        assert_eq!(pipeline_policy(8, 8 * GIB, 4 * GIB, false, false, true), (2, false));
        assert_eq!(pipeline_policy(16, 6 * GIB, 5 * GIB, true, false, false), (2, false));
        assert_eq!(pipeline_policy(8, 8 * GIB, 1024 * MIB, true, false, true), (1, false));
        assert_eq!(pipeline_policy(8, 8 * GIB, 8 * GIB, false, true, true), (1, false));
    }

    #[test]
    fn low_ram_is_off_unless_asked_and_auto_follows_total_ram() {
        assert!(!low_ram_from(None, Some(16 * GIB)));
        assert!(!low_ram_from(Some("0"), Some(16 * GIB)));
        assert!(!low_ram_from(Some(""), Some(8 * GIB)));
        assert!(low_ram_from(Some("1"), Some(64 * GIB)));
        assert!(low_ram_from(Some(" on "), None));
        assert!(low_ram_from(Some("auto"), Some(16 * GIB)));
        assert!(low_ram_from(Some("auto"), Some(20 * GIB)));
        assert!(!low_ram_from(Some("auto"), Some(32 * GIB)));
        assert!(!low_ram_from(Some("auto"), None));
    }

    #[test]
    fn simulated_ram_takes_the_difference_off_free_ram() {
        assert_eq!(simulate(64 * GIB, 40 * GIB, None), (64 * GIB, 40 * GIB));
        assert_eq!(simulate(64 * GIB, 40 * GIB, Some(16 * GIB)), (16 * GIB, 0));
        assert_eq!(simulate(32 * GIB, 20 * GIB, Some(16 * GIB)), (16 * GIB, 4 * GIB));
        // Larger than the PC: the real numbers.
        assert_eq!(simulate(32 * GIB, 20 * GIB, Some(64 * GIB)), (32 * GIB, 20 * GIB));
        assert_eq!(mb_from(Some(" 15000 ")), Some(15000 * MIB));
        assert_eq!(mb_from(Some("x")), None);
    }

    #[test]
    fn shedding_starts_under_the_floor_and_stops_at_the_target() {
        let (floor, target) = (1536 * MIB, 512 * MIB);
        let off = Shed::default();
        assert_eq!(next_shed(off, floor, floor, target, 0, None), (off, ShedEvent::None));
        let (on, e) = next_shed(off, floor - 1, floor, target, 0, None);
        assert_eq!(e, ShedEvent::Started);
        assert!(on.active());
        // Under floor + target it goes on; at it, it stops.
        assert_eq!(next_shed(on, floor + target - 1, floor, target, 1000, None).1, ShedEvent::None);
        let (stopped, e) = next_shed(on, floor + target, floor, target, 1000, None);
        assert_eq!(e, ShedEvent::Stopped);
        assert!(!stopped.active());
    }

    #[test]
    fn shedding_pauses_when_a_pass_frees_nothing_even_with_free_ram_stuck_at_zero() {
        // VICTORY_SIMULATE_RAM_MB: free sits at 0 for good.
        let (floor, target) = (1536 * MIB, 512 * MIB);
        let (mut s, _) = next_shed(Shed::default(), 0, floor, target, 0, None);
        // A useful pass: on, no pause.
        let (s2, e) = next_shed(s, 0, floor, target, 1000, Some(200 * MIB));
        assert_eq!(e, ShedEvent::None);
        assert!(s2.active());
        s = s2;
        // Nothing useful: paused 2 s, then 4, 8, ... at most 30 s.
        let mut now = 2000;
        let mut pauses = Vec::new();
        for _ in 0..6 {
            let (p, e) = next_shed(s, 0, floor, target, now, Some(MIB));
            let ShedEvent::Paused(ms) = e else { panic!("{e:?}") };
            assert!(!p.active());
            pauses.push(ms);
            // Still paused just before the end, resumed at it.
            assert_eq!(next_shed(p, 0, floor, target, now + ms - 1, None).1, ShedEvent::None);
            let (r, e) = next_shed(p, 0, floor, target, now + ms, None);
            assert_eq!(e, ShedEvent::Resumed);
            assert!(r.active());
            s = r;
            now += ms + 1000;
        }
        assert_eq!(pauses, vec![2000, 4000, 8000, 16000, 30000, 30000]);
        // A useful pass resets the pause.
        let (s, _) = next_shed(s, 0, floor, target, now, Some(64 * MIB));
        assert_eq!(s.backoff, 0);
        // Free RAM back: stopped even while paused.
        let (p, _) = next_shed(s, 0, floor, target, now + 1000, Some(0));
        assert_eq!(next_shed(p, floor + target, floor, target, now + 1001, None).1, ShedEvent::Stopped);
    }

    #[test]
    fn shedding_never_takes_what_was_used_in_the_last_frames() {
        // Sweep: at most 500 ms, never fewer than SHED_IDLE_FRAMES (>= 3) frames.
        assert!(SHED_IDLE_FRAMES >= 3);
        assert_eq!(window_sweep_idle(false, 10_000, 4), (10_000, 4));
        assert_eq!(window_sweep_idle(true, 10_000, 4), (SHED_IDLE_MS, SHED_IDLE_FRAMES));
        assert_eq!(window_sweep_idle(true, 10_000, 1), (SHED_IDLE_MS, SHED_IDLE_FRAMES));
        assert_eq!(window_sweep_idle(true, 100, 10), (100, 10));
        // For room: the frame before as always without VICTORY_LOW_RAM.
        assert_eq!(room_idle_frames(false), 1);
        assert_eq!(room_idle_frames(true), SHED_IDLE_FRAMES);
        // The last-ditch trim after shared memory ran out: the frame before,
        // also with VICTORY_LOW_RAM; VICTORY_LOW_RAM_ROOM_FRAMES=4 is the old rule.
        assert_eq!(last_ditch_frames_from(true, None), 1);
        assert_eq!(last_ditch_frames_from(true, Some("4")), SHED_IDLE_FRAMES);
        assert_eq!(last_ditch_frames_from(true, Some(" 2 ")), 2);
        assert_eq!(last_ditch_frames_from(true, Some("0")), 1);
        assert_eq!(last_ditch_frames_from(true, Some("x")), 1);
        assert_eq!(last_ditch_frames_from(true, Some("1000")), 64);
        assert_eq!(last_ditch_frames_from(false, Some("4")), 1);
        assert_eq!(last_ditch_frames_from(false, None), room_idle_frames(false));
        // Used lately: in the last SHED_IDLE_FRAMES frames.
        let at = |frame: u64| (frame << 32) | 7;
        assert!(used_lately_at(at(100), 100));
        assert!(used_lately_at(at(100), 100 + SHED_IDLE_FRAMES - 1));
        assert!(!used_lately_at(at(100), 100 + SHED_IDLE_FRAMES));
        assert!(!used_lately_at(0, 5));
    }

    #[test]
    fn shedding_lets_go_least_lately_used_first_up_to_the_pass_budget() {
        let at = |frame: u64| frame << 32;
        // (key, used, bytes, idle by the normal rule)
        let c = vec![(1, at(50), 100, false), (2, at(10), 100, false), (3, at(30), 100, false), (4, at(60), 100, true)];
        // No budget: all.
        let mut all = pick_lru(c.clone(), None);
        all.sort();
        assert_eq!(all, vec![1, 2, 3, 4]);
        // Budget 150: the oldest two (10, 30) and the one idle anyway.
        let mut some = pick_lru(c.clone(), Some(150));
        some.sort();
        assert_eq!(some, vec![2, 3, 4]);
        // Budget 0: only what is idle by the normal rule.
        assert_eq!(pick_lru(c, Some(0)), vec![4]);
    }

    #[test]
    fn caps_never_refuse_they_count() {
        let cap = 2048 * MIB;
        assert!(!over_cap_for(false, 3 * GIB, cap));
        assert!(!over_cap_for(true, cap - 1, cap));
        assert!(over_cap_for(true, cap, cap));
        // Host texture copies: always room (a refusal drew the texture as nothing).
        assert!(texture_copy_room(0));
        assert!(texture_copy_room(u64::MAX));
    }

    #[test]
    fn shedding_texture_copies_use_the_short_idle_time() {
        assert_eq!(host_texture_idle_for(false, false, 12 * GIB, 30 * GIB), None);
        // `critical || shedding` as host_texture_idle_ms passes it.
        assert_eq!(host_texture_idle_for(false, true, 12 * GIB, 30 * GIB), Some(1_500));
    }
}
