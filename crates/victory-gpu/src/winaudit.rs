//! `VICTORY_WINDOW_AUDIT=1` (default off): what the windows of title memory
//! (`crate::shadow`) are made of, how long they stay cold, how often one is
//! let go and made again, and what a burst of new host objects (the world's
//! entry) costs.
//!
//! Why: with `VICTORY_OTHER_COUNT=1` windows were 6.9 of 10.4 GB of the PC's
//! memory shared with the card, but that line says nothing about which of
//! them any frame still reads.
//!
//! Three kinds of lines, target `victory_gpu::winaudit`:
//! - every 5 s: the windows alive by how long ago they were last asked for,
//!   what holds the idle ones, the other host caches at rest, and the windows
//!   made, let go and made again since the last line;
//! - at the end of a burst of new host objects: how long, how many of each
//!   kind, the time spent making them resident and mapped, the longest frame,
//!   the most shared memory in use and the least RAM free during it;
//! - a frame that took half a second or more, with what was made during it.
//!
//! Off, one cached look at the environment per hook and nothing else.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Mutex, Once, OnceLock};
use std::time::{Duration, Instant};

const MB: u64 = 1 << 20;

/// `VICTORY_WINDOW_AUDIT=1`, read once.
pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("VICTORY_WINDOW_AUDIT").is_ok_and(|v| v.trim() == "1"))
}

/// How a window's copy was made.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Made {
    /// A buffer in the PC's memory shared with the card.
    Shared,
    /// In card memory the CPU maps (`VICTORY_WINDOWS_BAR_MB`).
    Mapped,
    /// The title's own memory (`crate::inplace`).
    Placed,
    /// A view's own bytes (`shadow::exact`).
    Exact,
    /// A copy of memory shaders find by address (`shadow::by_address`).
    ByAddress,
}

const MADE_NAMES: [&str; 5] = ["shared", "card-mapped", "in place", "view bytes", "by address"];

/// Why a window was let go.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Gone {
    /// The sweep once a second: idle long enough.
    Idle,
    /// The idle ones over `window_budget_mb`.
    Budget,
    /// For room: a new allocation found the shared memory short or full.
    Room,
    /// The title's memory under it went (in-place copies).
    Unmapped,
}

const GONE_NAMES: [&str; 4] = ["idle", "over budget", "for room", "unmapped"];

/// Windows made and their bytes, by [`Made`].
static MADE: [[AtomicU64; 2]; 5] = [const { [const { AtomicU64::new(0) }; 2] }; 5];
/// Windows let go and their bytes, by [`Gone`].
static GONE: [[AtomicU64; 2]; 4] = [const { [const { AtomicU64::new(0) }; 2] }; 4];
/// Windows made again after being let go, and their bytes, by how long they
/// were gone ([`again_class`]).
static AGAIN: [[AtomicU64; 2]; 6] = [const { [const { AtomicU64::new(0) }; 2] }; 6];
const AGAIN_NAMES: [&str; 6] = ["<1 s", "1-5 s", "5-10 s", "10-60 s", "1-5 min", "5 min+"];
/// Microseconds spent in the host's buffer creation (shared, upload),
/// `MakeResident` and mapping included.
static CREATE_US: AtomicU64 = AtomicU64::new(0);
/// Longest frame since the last 5 s line, microseconds.
static LONGEST_US: AtomicU64 = AtomicU64::new(0);

/// How long a window was gone before it was made again.
fn again_class(ms: u64) -> usize {
    match ms {
        0..1_000 => 0,
        1_000..5_000 => 1,
        5_000..10_000 => 2,
        10_000..60_000 => 3,
        60_000..300_000 => 4,
        _ => 5,
    }
}

/// The keys of windows let go, and when (ms).
#[derive(Default)]
struct Churn(HashMap<(u64, u64), u64>);

/// More keys than this are forgotten at once (the count of windows made
/// again is then low for a while).
const CHURN_MOST: usize = 200_000;

impl Churn {
    fn gone(&mut self, key: (u64, u64), now: u64) {
        if self.0.len() >= CHURN_MOST {
            self.0.clear();
        }
        self.0.insert(key, now);
    }

    /// How long `key` was gone, if it was let go before.
    fn made(&mut self, key: (u64, u64), now: u64) -> Option<u64> {
        self.0.remove(&key).map(|at| now.saturating_sub(at))
    }
}

static CHURN: Mutex<Option<Churn>> = Mutex::new(None);

fn churn<T>(f: impl FnOnce(&mut Churn) -> T) -> T {
    f(CHURN.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(Default::default))
}

/// A window of title memory `[start, start + len)` was made.
pub(crate) fn window_made(start: u64, len: u64, how: Made) {
    if !on() {
        return;
    }
    MADE[how as usize][0].fetch_add(1, Relaxed);
    MADE[how as usize][1].fetch_add(len, Relaxed);
    if matches!(how, Made::Shared | Made::Mapped)
        && let Some(gone_for) = churn(|c| c.made((start, len), crate::host::now_ms()))
    {
        let class = again_class(gone_for);
        AGAIN[class][0].fetch_add(1, Relaxed);
        AGAIN[class][1].fetch_add(len, Relaxed);
    }
}

/// A window of title memory `[start, start + len)` was let go.
pub(crate) fn window_gone(start: u64, len: u64, why: Gone) {
    if !on() {
        return;
    }
    GONE[why as usize][0].fetch_add(1, Relaxed);
    GONE[why as usize][1].fetch_add(len, Relaxed);
    if matches!(why, Gone::Idle | Gone::Budget | Gone::Room) {
        churn(|c| c.gone((start, len), crate::host::now_ms()));
    }
}

/// What a thread did since the last frame began, microseconds: buffer
/// creation, `MakeResident`, mapping waits.
#[derive(Clone, Copy)]
pub(crate) enum In {
    Creating,
    Resident,
    Mapped,
}

static BY_THREAD: Mutex<Option<HashMap<String, [u64; 3]>>> = Mutex::new(None);

/// This thread spent `us` microseconds in `what`.
pub(crate) fn thread_spent(what: In, us: u64) {
    if !on() {
        return;
    }
    let thread = std::thread::current();
    let name = thread.name().map_or_else(|| format!("{:?}", thread.id()), str::to_string);
    let mut by = BY_THREAD.lock().unwrap_or_else(|e| e.into_inner());
    by.get_or_insert_with(Default::default).entry(name).or_default()[what as usize] += us;
}

/// The threads that spent most, for the line of a long frame.
fn busiest(by: HashMap<String, [u64; 3]>) -> String {
    let mut by: Vec<(String, [u64; 3])> = by.into_iter().collect();
    by.sort_by_key(|(name, t)| (std::cmp::Reverse(t[0].max(t[1] + t[2])), name.clone()));
    let ms = |us: u64| us as f64 / 1000.0;
    let parts: Vec<String> = by
        .iter()
        .take(4)
        .map(|(name, t)| format!("{name} {:.0} ms creating buffers, {:.0} ms in MakeResident, {:.0} ms in mapping waits", ms(t[0]), ms(t[1]), ms(t[2])))
        .collect();
    if parts.is_empty() { "none".to_string() } else { parts.join("; ") }
}

/// Times a buffer creation; counted when dropped. `None` with the audit off.
pub(crate) fn creating() -> Option<Creating> {
    on().then(|| Creating(Instant::now()))
}

pub(crate) struct Creating(Instant);

impl Drop for Creating {
    fn drop(&mut self) {
        let us = self.0.elapsed().as_micros() as u64;
        CREATE_US.fetch_add(us, Relaxed);
        thread_spent(In::Creating, us);
    }
}

/// One window copy as the 5 s line looks at it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Seen {
    pub bytes: u64,
    /// Frames and milliseconds since it was last asked for.
    pub idle_frames: u64,
    pub idle_ms: u64,
    /// Something besides the table holds it: a list, a pass, a descriptor slot.
    pub held: bool,
    /// Shaders were declared to write it.
    pub written: bool,
    /// It has a second side (in card memory, or in the PC's).
    pub two_sided: bool,
    /// It lies in card memory the CPU maps.
    pub mapped: bool,
    /// Bytes between the lowest and highest address ever asked for in it.
    pub asked: u64,
}

/// "Asked for lately": in the last so many frames.
const HOT_FRAMES: u64 = 4;
const IDLE_NAMES: [&str; 6] = ["in the last 4 frames", "idle <1 s", "1-5 s", "5-10 s", "10-60 s", "60 s+"];

fn idle_class(seen: &Seen) -> usize {
    if seen.idle_frames < HOT_FRAMES {
        return 0;
    }
    match seen.idle_ms {
        0..1_000 => 1,
        1_000..5_000 => 2,
        5_000..10_000 => 3,
        10_000..60_000 => 4,
        _ => 5,
    }
}

/// The windows of one look, summed.
#[derive(Default, Debug, PartialEq)]
pub(crate) struct Ages {
    pub count: u64,
    pub bytes: u64,
    /// (count, bytes) by [`idle_class`].
    pub by_idle: [[u64; 2]; 6],
    /// Bytes idle 1 s or more that something else holds (they cannot go).
    pub idle_held: u64,
    /// Bytes idle 1 s or more that only the table holds.
    pub idle_free: u64,
    pub written: u64,
    pub two_sided: u64,
    pub mapped: u64,
    pub asked: u64,
}

impl Ages {
    pub(crate) fn add(&mut self, seen: &Seen) {
        self.count += 1;
        self.bytes += seen.bytes;
        let class = idle_class(seen);
        self.by_idle[class][0] += 1;
        self.by_idle[class][1] += seen.bytes;
        if class >= 2 {
            if seen.held {
                self.idle_held += seen.bytes;
            } else {
                self.idle_free += seen.bytes;
            }
        }
        if seen.written {
            self.written += seen.bytes;
        }
        if seen.two_sided {
            self.two_sided += seen.bytes;
        }
        if seen.mapped {
            self.mapped += seen.bytes;
        }
        self.asked += seen.asked.min(seen.bytes);
    }

    fn text(&self) -> String {
        let by: Vec<String> = IDLE_NAMES
            .iter()
            .zip(self.by_idle)
            .map(|(name, [n, bytes])| format!("{name} {} MB ({n})", bytes / MB))
            .collect();
        format!(
            "{} windows {} MB: {}; of those idle 1 s or more, {} MB held by a list or slot and {} MB held by nothing; shaders may write {} MB; two-sided {} MB; card-mapped {} MB; between the lowest and highest address asked for {} MB",
            self.count,
            self.bytes / MB,
            by.join(", "),
            self.idle_held / MB,
            self.idle_free / MB,
            self.written / MB,
            self.two_sided / MB,
            self.mapped / MB,
            self.asked / MB,
        )
    }
}

/// What the process has made so far, for telling what a stretch of time made.
#[derive(Clone, Copy, Default, Debug)]
pub(crate) struct Totals {
    pub windows: u64,
    pub window_bytes: u64,
    pub shared: u64,
    pub shared_bytes: u64,
    pub upload: u64,
    pub upload_bytes: u64,
    pub card: u64,
    pub card_bytes: u64,
    pub textures: u64,
    pub resident_us: u64,
    pub mapped_n: u64,
    pub mapped_us: u64,
    pub create_us: u64,
    pub frames: u64,
}

impl Totals {
    /// What was made between `earlier` and `self`.
    pub(crate) fn since(&self, earlier: &Totals) -> Totals {
        Totals {
            windows: self.windows.saturating_sub(earlier.windows),
            window_bytes: self.window_bytes.saturating_sub(earlier.window_bytes),
            shared: self.shared.saturating_sub(earlier.shared),
            shared_bytes: self.shared_bytes.saturating_sub(earlier.shared_bytes),
            upload: self.upload.saturating_sub(earlier.upload),
            upload_bytes: self.upload_bytes.saturating_sub(earlier.upload_bytes),
            card: self.card.saturating_sub(earlier.card),
            card_bytes: self.card_bytes.saturating_sub(earlier.card_bytes),
            textures: self.textures.saturating_sub(earlier.textures),
            resident_us: self.resident_us.saturating_sub(earlier.resident_us),
            mapped_n: self.mapped_n.saturating_sub(earlier.mapped_n),
            mapped_us: self.mapped_us.saturating_sub(earlier.mapped_us),
            create_us: self.create_us.saturating_sub(earlier.create_us),
            frames: self.frames.saturating_sub(earlier.frames),
        }
    }

    /// Host objects made: buffers of every heap, and texture copies.
    pub(crate) fn objects(&self) -> u64 {
        self.shared + self.upload + self.card + self.textures
    }

    fn text(&self) -> String {
        format!(
            "{} windows ({} MB), {} shared buffers ({} MB), {} upload buffers ({} MB), {} card buffers ({} MB), {} texture copies; \
             all threads: {:.0} ms creating buffers (residency and mapping waits included), {:.0} ms in MakeResident and {} mapping waits of {:.0} ms \
             (these two for every kind of memory, the buffers' among them)",
            self.windows,
            self.window_bytes / MB,
            self.shared,
            self.shared_bytes / MB,
            self.upload,
            self.upload_bytes / MB,
            self.card,
            self.card_bytes / MB,
            self.textures,
            self.create_us as f64 / 1000.0,
            self.resident_us as f64 / 1000.0,
            self.mapped_n,
            self.mapped_us as f64 / 1000.0,
        )
    }
}

#[cfg(windows)]
fn totals() -> Totals {
    let host = |i: usize| crate::host::MADE[i].load(Relaxed);
    let mut windows = 0;
    let mut window_bytes = 0;
    for made in &MADE {
        windows += made[0].load(Relaxed);
        window_bytes += made[1].load(Relaxed);
    }
    Totals {
        windows,
        window_bytes,
        upload: host(0),
        upload_bytes: host(1),
        shared: host(2),
        shared_bytes: host(3),
        card: host(4),
        card_bytes: host(5),
        textures: crate::resource::KINDS[6].load(Relaxed),
        resident_us: crate::host::resident_waited_us(),
        mapped_n: crate::host::MAPPED[0].load(Relaxed),
        mapped_us: crate::host::MAPPED[1].load(Relaxed),
        create_us: CREATE_US.load(Relaxed),
        frames: crate::frame::current(),
    }
}

/// Memory as the system counts it at one moment, MB.
#[derive(Clone, Copy, Default, Debug)]
pub(crate) struct Probes {
    pub shared_mb: u64,
    pub card_mb: u64,
    pub free_ram_mb: u64,
    pub private_mb: u64,
}

#[cfg(windows)]
fn probes() -> Probes {
    let [local, shared] = crate::host::host().map_or([None, None], |h| h.video_memory_raw());
    let free = crate::residency::memory_status().map_or(0, |m| m.ullAvailPhys);
    // SAFETY: plain data the call fills in.
    let mut c: windows_sys::Win32::System::ProcessStatus::PROCESS_MEMORY_COUNTERS = unsafe { std::mem::zeroed() };
    c.cb = std::mem::size_of_val(&c) as u32;
    // SAFETY: our own process and a sized structure.
    unsafe {
        windows_sys::Win32::System::ProcessStatus::K32GetProcessMemoryInfo(
            windows_sys::Win32::System::Threading::GetCurrentProcess(),
            &mut c,
            c.cb,
        );
    }
    Probes {
        shared_mb: shared.map_or(0, |m| m[1] / MB),
        card_mb: local.map_or(0, |m| m[1] / MB),
        free_ram_mb: free / MB,
        private_mb: c.PagefileUsage as u64 / MB,
    }
}

/// New host objects in one sample (100 ms) that make it part of a burst.
const HEAVY: u64 = 50;
/// Samples under [`HEAVY`] in a row that end a burst.
const QUIET: u32 = 10;
/// A burst is said only if it made this many objects, or had a frame this
/// long: play makes a few dozen at a time all along.
const SAY_OBJECTS: u64 = 1_000;
const SAY_FRAME_MS: u64 = 500;

struct Burst {
    began_ms: u64,
    last_heavy_ms: u64,
    from: Totals,
    to: Totals,
    quiet: u32,
    longest_frame_ms: u64,
    start: Probes,
    most: Probes,
    least_free_ram_mb: u64,
}

/// Finds bursts of new host objects in samples taken every 100 ms.
#[derive(Default)]
struct Detector {
    previous: Option<(u64, Totals, Probes)>,
    burst: Option<Burst>,
}

/// A burst that ended.
struct Over {
    ms: u64,
    made: Totals,
    longest_frame_ms: u64,
    start: Probes,
    most: Probes,
    least_free_ram_mb: u64,
}

impl Detector {
    /// A sample at `now_ms`; `longest_frame_ms` since the last one.
    fn sample(&mut self, now_ms: u64, totals: Totals, probes: Probes, longest_frame_ms: u64) -> Option<Over> {
        let (before_ms, before, before_probes) = self.previous.replace((now_ms, totals, probes))?;
        let heavy = totals.since(&before).objects() >= HEAVY;
        if heavy && self.burst.is_none() {
            self.burst = Some(Burst {
                began_ms: before_ms,
                last_heavy_ms: now_ms,
                from: before,
                to: totals,
                quiet: 0,
                longest_frame_ms: 0,
                start: before_probes,
                most: before_probes,
                least_free_ram_mb: before_probes.free_ram_mb,
            });
        }
        let burst = self.burst.as_mut()?;
        burst.longest_frame_ms = burst.longest_frame_ms.max(longest_frame_ms);
        burst.most.shared_mb = burst.most.shared_mb.max(probes.shared_mb);
        burst.most.card_mb = burst.most.card_mb.max(probes.card_mb);
        burst.most.private_mb = burst.most.private_mb.max(probes.private_mb);
        burst.least_free_ram_mb = burst.least_free_ram_mb.min(probes.free_ram_mb);
        if heavy {
            (burst.last_heavy_ms, burst.to, burst.quiet) = (now_ms, totals, 0);
            return None;
        }
        burst.quiet += 1;
        if burst.quiet < QUIET {
            return None;
        }
        let burst = self.burst.take()?;
        (burst.to.since(&burst.from).objects() >= SAY_OBJECTS || burst.longest_frame_ms >= SAY_FRAME_MS).then(|| Over {
            ms: burst.last_heavy_ms - burst.began_ms,
            made: burst.to.since(&burst.from),
            longest_frame_ms: burst.longest_frame_ms,
            start: burst.start,
            most: burst.most,
            least_free_ram_mb: burst.least_free_ram_mb,
        })
    }
}

/// Longest frame since the sampler last asked, milliseconds.
static SINCE_SAMPLE_MS: AtomicU64 = AtomicU64::new(0);

/// A frame began (the title's frame wait). Starts the sampler on the first.
#[cfg(windows)]
pub(crate) fn frame_begun() {
    if !on() {
        return;
    }
    static START: Once = Once::new();
    START.call_once(|| {
        let spawned = std::thread::Builder::new().name("window-audit".into()).spawn(sampler);
        if let Err(error) = spawned {
            tracing::warn!(%error, "window audit: no sampler thread");
        }
    });
    static LAST: Mutex<Option<(Instant, Totals)>> = Mutex::new(None);
    let now = Instant::now();
    let totals = totals();
    let before = LAST.lock().unwrap_or_else(|e| e.into_inner()).replace((now, totals));
    let by_thread = BY_THREAD.lock().unwrap_or_else(|e| e.into_inner()).take();
    let Some((began, then)) = before else { return };
    let us = now.duration_since(began).as_micros() as u64;
    LONGEST_US.fetch_max(us, Relaxed);
    SINCE_SAMPLE_MS.fetch_max(us / 1000, Relaxed);
    if us >= 500_000 {
        let p = probes();
        tracing::info!(
            frame = crate::frame::current(),
            "window audit: a frame took {:.0} ms; made during it: {}; the threads busiest at it: {}; at its end: shared memory in use {} MB, free RAM {} MB, private {} MB",
            us as f64 / 1000.0,
            totals.since(&then).text(),
            busiest(by_thread.unwrap_or_default()),
            p.shared_mb,
            p.free_ram_mb,
            p.private_mb,
        );
    }
}

#[cfg(windows)]
fn sampler() {
    let mut detector = Detector::default();
    let mut said = Instant::now();
    let mut last = (totals(), counters());
    loop {
        std::thread::sleep(Duration::from_millis(100));
        let longest = SINCE_SAMPLE_MS.swap(0, Relaxed);
        if let Some(over) = detector.sample(crate::host::now_ms(), totals(), probes(), longest) {
            tracing::info!(
                frame = crate::frame::current(),
                "window audit: burst of new host objects over {} ms ({} frames begun, the longest {} ms): {}; shared memory in use {} -> at most {} MB, card {} -> at most {} MB, private at most {} MB, least free RAM {} MB",
                over.ms,
                over.made.frames,
                over.longest_frame_ms,
                over.made.text(),
                over.start.shared_mb,
                over.most.shared_mb,
                over.start.card_mb,
                over.most.card_mb,
                over.most.private_mb,
                over.least_free_ram_mb,
            );
        }
        if said.elapsed() >= Duration::from_secs(5) {
            said = Instant::now();
            let now = (totals(), counters());
            report(&now.0.since(&last.0), &last.1, &now.1);
            last = now;
        }
    }
}

/// [`GONE`] and [`AGAIN`] as they are.
fn counters() -> ([[u64; 2]; 4], [[u64; 2]; 6], [[u64; 2]; 5]) {
    let read = |c: &[AtomicU64; 2]| [c[0].load(Relaxed), c[1].load(Relaxed)];
    (
        std::array::from_fn(|i| read(&GONE[i])),
        std::array::from_fn(|i| read(&AGAIN[i])),
        std::array::from_fn(|i| read(&MADE[i])),
    )
}

/// Counts of one kind since the last line: those that are not zero.
fn named(names: &[&str], before: &[[u64; 2]], after: &[[u64; 2]]) -> String {
    let parts: Vec<String> = names
        .iter()
        .zip(before.iter().zip(after))
        .filter(|(_, (b, a))| a[0] > b[0])
        .map(|(name, (b, a))| format!("{name} {} ({} MB)", a[0] - b[0], (a[1] - b[1]) / MB))
        .collect();
    if parts.is_empty() { "none".to_string() } else { parts.join(", ") }
}

#[cfg(windows)]
fn report(
    made: &Totals,
    before: &([[u64; 2]; 4], [[u64; 2]; 6], [[u64; 2]; 5]),
    after: &([[u64; 2]; 4], [[u64; 2]; 6], [[u64; 2]; 5]),
) {
    let mut ages = Ages::default();
    crate::shadow::audit_windows(|seen| ages.add(&seen));
    let longest = LONGEST_US.swap(0, Relaxed) / 1000;
    tracing::info!(
        frame = crate::frame::current(),
        "window audit (5 s): {}; since the last line: made {}; let go {}; made again after being let go: {}; {} frames, the longest {longest} ms; {}",
        ages.text(),
        named(&MADE_NAMES, &before.2, &after.2),
        named(&GONE_NAMES, &before.0, &after.0),
        named(&AGAIN_NAMES, &before.1, &after.1),
        made.frames,
        made.text(),
    );
    let [exact, exact_bytes, pooled, pooled_bytes] = crate::shadow::audit_exact();
    let [blocks, empty] = crate::pool::audit_staging();
    let [sends, sends_bytes] = crate::host::audit_send_spare();
    let [scratch_spare, scratch_alive] = crate::host::audit_scratch();
    use crate::bufferheaps::Kind;
    let heaps: String = [(Kind::Card, "card"), (Kind::Title, "title"), (Kind::Bar, "card-mapped")]
        .into_iter()
        .filter(|&(kind, _)| crate::bufferheaps::on(kind))
        .map(|(kind, name)| {
            let t = crate::bufferheaps::totals(kind);
            format!(
                "; {name} buffer heaps {} ({} MB) with {} buffers of {} MB, free {} MB, waiting {} MB, pieces used again {}, empty heaps let go {}",
                t.heaps,
                t.capacity / MB,
                t.buffers,
                t.live / MB,
                t.free / MB,
                t.waiting / MB,
                t.reused,
                t.released,
            )
        })
        .collect();
    if let Some(text) = crate::shadow::bar_windows::audit() {
        tracing::info!(frame = crate::frame::current(), "window audit (5 s), {text}");
    }
    let p = probes();
    tracing::info!(
        "window audit (5 s), other host memory: view-byte copies {exact} ({} MB), resting in their pool {pooled} ({} MB); \
         copies by address {} MB; snapshots kept {} MB; staging blocks {blocks} of 64 MB, {empty} empty; submission sends at rest {sends} ({} MB); \
         list scratch at rest {} MB of {} MB alive; list uploads at rest {} MB; texture staging {} MB; \
         shared memory in use {} MB, card {} MB, private {} MB, free RAM {} MB{heaps}",
        exact_bytes / MB,
        pooled_bytes / MB,
        crate::shadow::audit_by_address() / MB,
        crate::shadow::audit_kept() / MB,
        sends_bytes / MB,
        scratch_spare / MB,
        scratch_alive / MB,
        crate::host::upload_pool_bytes() / MB,
        crate::texture::live_staging_bytes() / MB,
        p.shared_mb,
        p.card_mb,
        p.private_mb,
        p.free_ram_mb,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seen(mb: u64, idle_frames: u64, idle_ms: u64, held: bool) -> Seen {
        Seen { bytes: mb * MB, idle_frames, idle_ms, held, written: false, two_sided: false, mapped: false, asked: mb * MB / 2 }
    }

    #[test]
    fn ages_sort_windows_by_when_they_were_last_asked_for() {
        let mut ages = Ages::default();
        // Asked this frame, however long that frame is.
        ages.add(&seen(4, 0, 3_000, true));
        ages.add(&seen(4, 3, 100, false));
        // Four frames and more: by time.
        ages.add(&seen(4, 4, 200, false));
        ages.add(&seen(4, 40, 2_000, true));
        ages.add(&seen(4, 400, 7_000, false));
        ages.add(&seen(8, 4_000, 30_000, false));
        ages.add(&seen(4, 40_000, 400_000, false));
        assert_eq!((ages.count, ages.bytes), (7, 32 * MB));
        assert_eq!(ages.by_idle.map(|c| c[0]), [2, 1, 1, 1, 1, 1]);
        // Idle one second or more: 4 held, 4 + 8 + 4 free.
        assert_eq!((ages.idle_held, ages.idle_free), (4 * MB, 16 * MB));
        assert_eq!(ages.asked, 16 * MB);
        assert!(ages.text().contains("7 windows 32 MB: in the last 4 frames 8 MB (2), idle <1 s 4 MB (1)"), "{}", ages.text());
        ages.add(&Seen { mapped: true, ..seen(12, 0, 0, true) });
        assert_eq!((ages.mapped, ages.two_sided), (12 * MB, 0));
        assert!(ages.text().contains("two-sided 0 MB; card-mapped 12 MB; between"), "{}", ages.text());
    }

    #[test]
    fn a_window_made_again_is_counted_with_how_long_it_was_gone() {
        let mut churn = Churn::default();
        assert_eq!(churn.made((0x1000, 4), 10), None);
        churn.gone((0x1000, 4), 100);
        churn.gone((0x2000, 4), 100);
        assert_eq!(churn.made((0x1000, 4), 2_600), Some(2_500));
        assert_eq!(churn.made((0x1000, 4), 3_000), None, "once");
        assert_eq!(churn.made((0x1000, 8), 3_000), None, "another size is another window");
        assert_eq!(churn.made((0x2000, 4), 400_100), Some(400_000));
        assert_eq!([again_class(999), again_class(1_000), again_class(9_999), again_class(10_000), again_class(400_000)], [0, 1, 2, 3, 5]);
    }

    #[test]
    fn a_burst_is_summed_from_its_first_heavy_sample_to_its_last() {
        let made = |objects: u64, frames: u64| Totals { shared: objects, frames, ..Totals::default() };
        let probes = |shared_mb: u64, free_ram_mb: u64| Probes { shared_mb, free_ram_mb, card_mb: 1, private_mb: shared_mb * 2 };
        let mut d = Detector::default();
        assert!(d.sample(0, made(0, 0), probes(100, 900), 0).is_none());
        // Quiet: under the threshold.
        assert!(d.sample(100, made(10, 1), probes(110, 880), 16).is_none());
        assert!(d.burst.is_none());
        // Two heavy samples, a quiet one between them.
        assert!(d.sample(200, made(10 + HEAVY, 2), probes(200, 700), 90).is_none());
        assert!(d.sample(300, made(12 + HEAVY, 3), probes(250, 300), 3_400).is_none());
        assert!(d.sample(400, made(12 + 3 * HEAVY, 4), probes(400, 500), 40).is_none());
        let mut over = None;
        for i in 0..u64::from(QUIET) {
            assert!(over.is_none());
            over = d.sample(500 + 100 * i, made(12 + 3 * HEAVY, 5 + i), probes(380, 600), 16);
        }
        let over = over.expect("ended after the quiet samples");
        assert_eq!(over.ms, 300, "from the sample before the first heavy one to the last heavy one");
        assert_eq!(over.made.objects(), 2 + 3 * HEAVY);
        assert_eq!(over.made.frames, 3);
        assert_eq!(over.longest_frame_ms, 3_400);
        assert_eq!((over.start.shared_mb, over.most.shared_mb, over.least_free_ram_mb), (110, 400, 300));
        assert!(d.burst.is_none());
        // A small one with short frames is not said.
        for i in 0..=u64::from(QUIET) + 1 {
            let objects = if i == 0 { 12 + 3 * HEAVY } else { 12 + 4 * HEAVY };
            assert!(d.sample(5_000 + 100 * i, made(objects, 20 + i), probes(380, 600), 30).is_none());
        }
        assert!(d.burst.is_none());
    }

    #[test]
    fn the_busiest_threads_come_first() {
        let by = HashMap::from([("a".to_string(), [1_000, 0, 0]), ("b".to_string(), [0, 3_000, 2_000]), ("c".to_string(), [4_000, 0, 0])]);
        let text = busiest(by);
        assert!(text.starts_with("b 0 ms creating buffers, 3 ms in MakeResident, 2 ms in mapping waits; c 4 ms"), "{text}");
        assert!(text.contains("; a 1 ms"), "{text}");
        assert_eq!(busiest(HashMap::new()), "none");
    }

    #[test]
    fn counts_since_the_last_line_name_only_what_changed() {
        let before = [[1, MB], [2, 2 * MB]];
        let after = [[1, MB], [5, 14 * MB]];
        assert_eq!(named(&["a", "b"], &before, &after), "b 3 (12 MB)");
        assert_eq!(named(&["a", "b"], &after, &after), "none");
    }
}
