//! Host pipelines are made by workers, not by the title thread that first
//! records a draw with them. Translating a shader and the host driver's
//! compile take from milliseconds to seconds each (structurisation of the
//! biggest compute programs ~0.4 s, some driver compiles 3.4 s), and
//! the title's first world frame wants over 1,200 new pipelines: made
//! on its recording threads, that frame took more than 30 s and the
//! title's GPU watchdog ended the run (decision 0007, "Pipelines made off
//! the title's threads").
//!
//! A first use queues the pipeline and waits for it within a budget per
//! frame, so the cheap ones (menus, one-off passes such as a colour-grading
//! bake) are there at once as before; past the budget a draw or dispatch
//! whose pipeline is not ready is dropped, as an untranslated one is.
//!
//! The default budget is half a second per title frame. A pass the title
//! runs only once and whose pipeline takes longer is lost. Passes over the
//! screen (no vertex input, no depth) have workers and a longer budget of
//! their own ([`screen_budget`]): the title fills its lighting tables with
//! such draws once, at the world's first frame, and behind a world's worth of
//! pipelines they were dropped; that run had no lamps and no diffuse light to
//! its end (run textures-d2, the first after a new translation; Belobug
//! 18e57db8 found the same).

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use super::Shader;
use super::host::{GraphicsState, HostPipeline};

/// What a host pipeline is made from, and the host pipeline once made.
pub(crate) struct Pending {
    shaders: Vec<Arc<Shader>>,
    pub(crate) graphics: Option<Box<GraphicsState>>,
    queue_state: AtomicU8,
    /// Taken by a worker from [`Queue::slow`].
    was_slow: AtomicBool,
    /// Timed out waiting on a previous frame; skip repeating per-frame waits
    /// for slow non-screen pipelines while a worker finishes compiling them.
    waited_out: AtomicBool,
    made: OnceLock<Option<HostPipeline>>,
    /// Its own waiters' lock and wake ([`wakes`], AVZ #448).
    done: (Mutex<()>, Condvar),
    /// What identifies it across runs (shader containers and state), and
    /// whether a draw or dispatch has requested it yet.
    key: String,
    used: AtomicBool,
    /// A pass over the screen ([`GraphicsState::screen_pass`]) or a confirmed
    /// opening-scene / bake producer that must never sit behind cold RT shaders.
    screen: bool,
    /// Confirmed first-scene / bake producer prepared early even on a cold cache.
    scene_input: bool,
    /// Why this pipeline is intentionally skipped (e.g. RT resolve without BVH).
    left_out: Option<&'static str>,
    /// The frame of its first draw-time request (`u64::MAX`: none yet).
    first_frame: AtomicU64,
    /// The latest frame a draw found it still pending, past its first
    /// ([`demand`]; only with `pso_demand_first`).
    demand_frame: AtomicU64,
    /// In [`Queue::demand`] now.
    in_demand: AtomicBool,
    /// Taken by a worker from [`Queue::demand`].
    from_demand: AtomicBool,
    /// [`now_us`] when first requested by a draw, and when first put in
    /// [`Queue::demand`] (0: not yet): the claim waits of [`stats`].
    asked_us: AtomicU64,
    demand_us: AtomicU64,
    /// Draws dropped for it on `blocked_frame` and on the frame before that
    /// one ([`note_blocked`]; the order of `pso_demand_most`).
    blocked_frame: AtomicU64,
    blocked_now: AtomicU64,
    blocked_last: AtomicU64,
    /// PIPE-SPEED-2: its tier in `VICTORY_PREFETCH_ORDER` (0: the first-scene
    /// set; [`NO_TIER`]: none), and whether the prefetch holds it back until
    /// the first-scene set is out of the queue ([`early`]).
    tier: AtomicU8,
    deferred: AtomicBool,
    /// Counted as made in the first-scene set ([`count_scene_made`]).
    scene_counted: AtomicBool,
    /// Gate: what a draw dropped for want of it leaves out
    /// ([`hole_class`], a [`Hole`]), and whether it is in [`Queue::holes`].
    hole: u8,
    in_holes: AtomicBool,
}

/// [`left_out`]'s reasons (also told apart by [`why_none`]).
const LEFT_OUT_RT_RESOLVE: &str = "shades ray-tracing hits without BVH, left out";
const LEFT_OUT_WATER: &str = "water transmission left out (VICTORY_WATER_TRANSMISSION=0)";
const LEFT_OUT_ACTIVATE_RAYS: &str = "ray activation shader left out (VICTORY_ACTIVATE_RAYS=0)";

fn left_out(shaders: &[Arc<Shader>]) -> Option<&'static str> {
    static SKIP_RT_RESOLVE: OnceLock<bool> = OnceLock::new();
    let skip_rt = *SKIP_RT_RESOLVE.get_or_init(|| {
        // (Hardware ray tracing, `VICTORY_HW_RT`, has real structures too.)
        let builder = std::env::var_os("VICTORY_BVH_BUILDER").is_some_and(|v| v == "1") || crate::hwrt::requested();
        if builder {
            return false;
        }
        // Without BVH, ~1,000 CS_RaytracingResolve shaders shade no hits while
        // clogging the cold compiler queue; skip unless VICTORY_RT_RESOLVE=1.
        std::env::var_os("VICTORY_RT_RESOLVE").is_none_or(|v| v == "0")
    });
    if skip_rt && shaders.iter().any(|s| s.is_rt_resolve) {
        return Some(LEFT_OUT_RT_RESOLVE);
    }
    // water_shading:CS_Transmission (cad2edef5ecea3ba) lights the water from
    // below in 16x16 tiles; here its result is far too bright (light turquoise
    // sea with the correct dark water showing only in the tiles it skips, and
    // those flicker: run Y's walk, run Z). VICTORY_WATER_TRANSMISSION=0 leaves
    // it out (uniform dark sea), but every run with it left out (Z, AA1, AA2)
    // came up without clouds and with calm mirror water, so it is kept by
    // default until that is understood.
    static SKIP_TRANSMISSION: OnceLock<bool> = OnceLock::new();
    let skip_transmission = *SKIP_TRANSMISSION
        .get_or_init(|| std::env::var_os("VICTORY_WATER_TRANSMISSION").is_some_and(|v| v == "0"));
    if skip_transmission && shaders.iter().any(|s| s.hash == "cad2edef5ecea3ba") {
        return Some(LEFT_OUT_WATER);
    }
    static SKIP_ACTIVATE_RAYS: OnceLock<bool> = OnceLock::new();
    let skip_activate = *SKIP_ACTIVATE_RAYS
        .get_or_init(|| std::env::var_os("VICTORY_ACTIVATE_RAYS").is_some_and(|v| v == "0"));
    if skip_activate && shaders.iter().any(|s| s.is_activate_rays) {
        return Some(LEFT_OUT_ACTIVATE_RAYS);
    }
    None
}

/// Confirmed first-scene producers. Prepare these at creation even on a cold
/// launch so cutscene lighting, tiling, and bakes never miss their first frame.
fn scene_input(shaders: &[Arc<Shader>]) -> bool {
    shaders.iter().any(|s| {
        matches!(
            s.hash.as_str(),
            "970c4fbb3b017c0e"
                | "068c90badc86f1fd"
                | "e4a7e088c7780ce8"
                | "ebe4e53f031f5249"
                | "2cc4c197ee29e291"
                | "369cbe906ea72764"
        ) || crate::draw::BAKE_PIXEL_SHADERS.contains(&s.hash.as_str())
    })
}

// SAFETY: D3D12 objects are free-threaded; the graphics state (whose input
// elements point into its own names) is only read after creation.
unsafe impl Send for Pending {}
// SAFETY: as above.
unsafe impl Sync for Pending {}

impl Pending {
    pub(crate) fn new(shaders: Vec<Arc<Shader>>, graphics: Option<Box<GraphicsState>>) -> Pending {
        let mut key = blake3::Hasher::new();
        for s in &shaders {
            key.update(s.stage.as_bytes());
            key.update(s.hash.as_bytes());
        }
        key.update(graphics.as_ref().map(|g| g.describe()).unwrap_or_default().as_bytes());
        let scene_input = scene_input(&shaders);
        let screen = (graphics.as_ref().is_some_and(|g| g.screen_pass())
            && shaders.iter().all(|s| s.stage != "mesh"))
            || scene_input;
        let left_out = left_out(&shaders);
        let hole = hole_class(graphics.as_deref()) as u8;
        Pending {
            hole,
            in_holes: AtomicBool::new(false),
            screen,
            scene_input,
            left_out,
            shaders,
            graphics,
            queue_state: AtomicU8::new(NOT_QUEUED),
            was_slow: AtomicBool::new(false),
            waited_out: AtomicBool::new(false),
            made: OnceLock::new(),
            done: (Mutex::new(()), Condvar::new()),
            key: key.finalize().to_hex()[..32].to_owned(),
            used: AtomicBool::new(false),
            first_frame: AtomicU64::new(u64::MAX),
            demand_frame: AtomicU64::new(0),
            in_demand: AtomicBool::new(false),
            from_demand: AtomicBool::new(false),
            asked_us: AtomicU64::new(0),
            demand_us: AtomicU64::new(0),
            blocked_frame: AtomicU64::new(0),
            blocked_now: AtomicU64::new(0),
            blocked_last: AtomicU64::new(0),
            tier: AtomicU8::new(NO_TIER),
            deferred: AtomicBool::new(false),
            scene_counted: AtomicBool::new(false),
        }
    }

    pub(super) fn key(&self) -> &str {
        &self.key
    }

    fn make(&self) {
        self.made.get_or_init(|| {
            let began = Instant::now();
            let made = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                HostPipeline::new(&self.shaders, self.graphics.as_deref())
            })) {
                Ok(made) => made,
                Err(_) => {
                    tracing::error!(key = %self.key, "panic while making host pipeline");
                    None
                }
            };
            super::library::note_time(&self.key, began.elapsed().as_millis() as u64);
            note_stage(Stage::Make, began.elapsed());
            made
        });
        count_scene_made(self);
        // Taking the lock keeps a waiter from missing the wake between
        // looking at the result and going to sleep.
        let (lock, done) = wakes(self);
        let _held = lock.lock().unwrap_or_else(|e| e.into_inner());
        done.notify_all();
    }
}

/// Where the waiters for `p` sleep: its own lock and wake, so a pipeline
/// made wakes only the threads waiting for it, not every waiting thread
/// (avatarmanz/VIctory-7900XTX #448). `VICTORY_PIPELINE_OWN_WAKE=0`: one
/// lock and wake for all ([`DONE`]), as before. Read once, so the maker and
/// the waiters always agree.
fn wakes(p: &Pending) -> &(Mutex<()>, Condvar) {
    // Read once, never flipped while the title runs (not `toggled!`, which
    // `VICTORY_AB` flips): maker and waiters must use the same pair.
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let own = *ON.get_or_init(|| std::env::var_os("VICTORY_PIPELINE_OWN_WAKE").is_none_or(|v| v != "0"));
    if own { &p.done } else { &DONE }
}

/// Where a pipeline is, looked at without starting or waiting for anything
/// (diagnostics: the flicker counters).
#[cfg(feature = "diagnostics")]
pub(crate) fn peek(p: &Pending) -> crate::flicker::Twin {
    use crate::flicker::Twin;
    if p.left_out.is_some() {
        return Twin::LeftOut;
    }
    match p.made.get() {
        None => Twin::Pending,
        Some(None) => Twin::Refused,
        Some(Some(_)) => Twin::Made,
    }
}

/// Why a pipeline has no host pipeline (diagnostics): its shaders that do
/// not translate, else "refused" or "being made"; `None` if it has one.
#[cfg(feature = "diagnostics")]
pub(crate) fn missing(p: &Pending) -> Option<String> {
    // Left out on purpose ([`left_out`]): never queued, so not "being made".
    if let Some(why) = p.left_out {
        return Some(why.to_owned());
    }
    match p.made.get() {
        Some(Some(_)) => None,
        None => Some("being made".into()),
        Some(None) => {
            let failed: Vec<String> = p
                .shaders
                .iter()
                .filter(|s| matches!(s.translated.get(), Some(None)))
                .map(|s| format!("{} {}", s.stage, s.hash))
                .collect();
            Some(if failed.is_empty() {
                format!("refused {:?}", p.shaders)
            } else {
                failed.join(" + ")
            })
        }
    }
}

/// Why `p` has no host pipeline, looked at after a draw or dispatch found
/// none ([`ready`] returned `None`): left out on purpose (and which),
/// refused, or still being made. One made since counts as being made: it
/// was not there when asked. Starts and waits for nothing.
pub(crate) fn why_none(p: &Pending) -> crate::dropwhy::Why {
    use crate::dropwhy::Why;
    match p.left_out {
        Some(LEFT_OUT_RT_RESOLVE) => Why::LeftOutRtResolve,
        Some(LEFT_OUT_WATER) => Why::LeftOutWater,
        Some(LEFT_OUT_ACTIVATE_RAYS) => Why::LeftOutActivateRays,
        Some(_) => Why::LeftOutOther,
        None => match p.made.get() {
            Some(None) => Why::Refused,
            _ => Why::Pending,
        },
    }
}

/// The hashes of the shaders `p` is made of.
pub(crate) fn hashes(p: &Pending) -> String {
    let hashes: Vec<&str> = p.shaders.iter().map(|s| s.hash.as_str()).collect();
    hashes.join("+")
}

/// Signalled whenever a worker has made a pipeline.
static DONE: (Mutex<()>, Condvar) = (Mutex::new(()), Condvar::new());

/// Waiting allowed per title frame, over all threads.
fn wait_budget() -> Duration {
    static BUDGET: OnceLock<Duration> = OnceLock::new();
    *BUDGET.get_or_init(|| {
        let millis = std::env::var("VICTORY_PIPELINE_WAIT_MS")
            .ok()
            .and_then(|value| value.trim().parse::<u64>().ok())
            .unwrap_or(500);
        tracing::info!(millis, "host pipeline wait budget per frame");
        Duration::from_millis(millis)
    })
}

/// As [`wait_budget`], for passes over the screen (`VICTORY_SCREEN_WAIT_MS`,
/// 10 s; 0: like the others). Below the title's 30 s watchdog.
fn screen_budget() -> Duration {
    static BUDGET: OnceLock<Duration> = OnceLock::new();
    *BUDGET.get_or_init(|| {
        let millis = std::env::var("VICTORY_SCREEN_WAIT_MS").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(10_000);
        Duration::from_millis(millis)
    })
}

/// Whether passes over the screen go before the others.
fn screens_first() -> bool {
    !screen_budget().is_zero()
}

/// Pipelines queued and not made yet.
static WAITING: AtomicU64 = AtomicU64::new(0);

/// Pipelines a worker is making right now (a count for the allocation-failure
/// record; nothing reads it to decide anything).
static COMPILING: AtomicU64 = AtomicU64::new(0);

/// (compiling now, queued) from two counters: no lock, safe in any context.
pub(crate) fn counts() -> (u64, u64) {
    let compiling = COMPILING.load(Ordering::Relaxed);
    (compiling, WAITING.load(Ordering::Relaxed).saturating_sub(compiling))
}

/// Pipelines queued and not made yet (for the frame line).
pub(crate) fn waiting() -> u64 {
    WAITING.load(Ordering::Relaxed)
}

/// The host pipeline if it is made (or is made within the frame's budget);
/// queues it on first use.
pub(crate) fn ready(p: &Arc<Pending>) -> Option<&HostPipeline> {
    if p.left_out.is_some() {
        return None;
    }
    // A still-pending pipeline was requested by the title too. Prewarm it
    // on the next launch, even if this run never got to use it.
    if !p.used.load(Ordering::Relaxed) && !p.used.swap(true, Ordering::Relaxed) {
        super::library::note_used(&p.key);
    }
    // Gate level 3: draws per frame, to tell a loading screen from the world.
    if crate::perf::gate_always() >= 3 {
        note_lookup(crate::frame::current());
    }
    if p.made.get().is_none() {
        let frame = crate::frame::current();
        start(p, REQUESTED);
        if p.first_frame.compare_exchange(u64::MAX, frame, Ordering::Relaxed, Ordering::Relaxed).is_ok() {
            note_first_request(frame);
        }
        if crate::perf::pso_demand_first() {
            demand(p, frame);
        }
        wait(p, frame);
        if p.made.get().is_none() {
            note_pending_drop(frame);
            note_blocked(p, frame);
        }
    }
    p.made.get()?.as_ref()
}

/// A draw on `frame` found `p` still pending, requested on an earlier frame
/// and not taken by a worker yet: the title is still waiting for it (its
/// draws are being dropped), unlike a pipeline asked for once and not since,
/// or a sample-mask twin whose draws have their plain pipeline meanwhile
/// ([`made_or_start`]). Such pipelines go to [`Queue::demand`], before the
/// requested FIFO (BLACKOUT-1: a cutscene's lighting waited 11.7-20.3 s
/// there behind ~700 others while its own make took 38-149 ms, and its
/// frames were black). Passes over the screen have their own lane already.
fn demand(p: &Arc<Pending>, frame: u64) {
    if p.screen && screens_first() {
        return;
    }
    if frame <= p.first_frame.load(Ordering::Relaxed) || p.queue_state.load(Ordering::Relaxed) != REQUESTED {
        return;
    }
    p.demand_frame.fetch_max(frame, Ordering::Relaxed);
    if p.in_demand.load(Ordering::Relaxed) {
        return;
    }
    let mut queue = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
    if queue.push_demand(p, now_us()) {
        AVAILABLE.notify_all();
    }
}

/// Counts a draw dropped for `p` on `frame`: the score of the demand lane's
/// most-blocking order ([`blocked`]). Races between recording threads only
/// blur the order, never what is made.
fn note_blocked(p: &Pending, frame: u64) {
    let at = p.blocked_frame.load(Ordering::Relaxed);
    if at != frame && p.blocked_frame.compare_exchange(at, frame, Ordering::Relaxed, Ordering::Relaxed).is_ok() {
        let n = p.blocked_now.swap(0, Ordering::Relaxed);
        p.blocked_last.store(if at + 1 == frame { n } else { 0 }, Ordering::Relaxed);
    }
    p.blocked_now.fetch_add(1, Ordering::Relaxed);
}

/// Draws `p` dropped in its last two frames of drops, if the later is
/// within a frame of `frame`; else 0.
fn blocked(p: &Pending, frame: u64) -> u64 {
    if p.blocked_frame.load(Ordering::Relaxed).saturating_add(1) < frame {
        return 0;
    }
    p.blocked_now.load(Ordering::Relaxed) + p.blocked_last.load(Ordering::Relaxed)
}

/// What a pipeline job spends its time on (PSO-THROUGHPUT-1), always counted.
#[derive(Clone, Copy)]
pub(crate) enum Stage {
    /// A worker's whole job: claim to made (wall).
    Job,
    /// Its thread's CPU time over the same span (`GetThreadTimes`): far
    /// below `Job` = the worker waited (a lock, another's translation, or
    /// no core to run on).
    JobCpu,
    /// `Pending::make`'s pipeline creation, by whatever thread runs it.
    Make,
    /// A shader's translation (or its read from the shader cache), once a shader.
    Translate,
    /// A pipeline's wait for its shaders' translations (its own, or one
    /// another thread is running).
    TranslateWait,
    /// The pipeline library's load (a miss on a cold cache).
    LibraryLoad,
    /// The driver's `Create*PipelineState`.
    Driver,
    /// The pipeline library's store.
    LibraryStore,
}

const STAGES: usize = 8;
const STAGE_STAT_NAMES: [[&str; 4]; STAGES] = [
    ["pso_job_n", "pso_job_p50_ms", "pso_job_p99_ms", "pso_job_total_s"],
    ["pso_job_cpu_n", "pso_job_cpu_p50_ms", "pso_job_cpu_p99_ms", "pso_job_cpu_total_s"],
    ["pso_make_n", "pso_make_p50_ms", "pso_make_p99_ms", "pso_make_total_s"],
    ["pso_translate_n", "pso_translate_p50_ms", "pso_translate_p99_ms", "pso_translate_total_s"],
    ["pso_translate_wait_n", "pso_translate_wait_p50_ms", "pso_translate_wait_p99_ms", "pso_translate_wait_total_s"],
    ["pso_library_load_n", "pso_library_load_p50_ms", "pso_library_load_p99_ms", "pso_library_load_total_s"],
    ["pso_driver_n", "pso_driver_p50_ms", "pso_driver_p99_ms", "pso_driver_total_s"],
    ["pso_library_store_n", "pso_library_store_p50_ms", "pso_library_store_p99_ms", "pso_library_store_total_s"],
];
/// Each stage's durations (us) since the start, at most a million each.
static STAGE_US: [Mutex<Vec<u32>>; STAGES] = [const { Mutex::new(Vec::new()) }; STAGES];

pub(crate) fn note_stage(stage: Stage, took: Duration) {
    let mut v = STAGE_US[stage as usize].lock().unwrap_or_else(|e| e.into_inner());
    if v.len() < 1 << 20 {
        v.push(took.as_micros().min(u128::from(u32::MAX)) as u32);
    }
}

/// (count, p50 ms, p99 ms, sum s) of stage `i`.
fn stage_stats(i: usize) -> (usize, f64, f64, f64) {
    let mut v = STAGE_US[i].lock().unwrap_or_else(|e| e.into_inner()).clone();
    let sum: u64 = v.iter().map(|&u| u64::from(u)).sum();
    let p50 = f64::from(quantile(&mut v, 0.5)) / 1000.0;
    (v.len(), p50, f64::from(quantile(&mut v, 0.99)) / 1000.0, sum as f64 / 1e6)
}

/// This thread's CPU time (kernel + user), for [`Stage::JobCpu`].
fn thread_cpu() -> Duration {
    use windows::Win32::Foundation::FILETIME;
    use windows::Win32::System::Threading::{GetCurrentThread, GetThreadTimes};
    let (mut a, mut b, mut kernel, mut user) =
        (FILETIME::default(), FILETIME::default(), FILETIME::default(), FILETIME::default());
    // SAFETY: a plain call on this thread's pseudo handle with four out structures.
    if unsafe { GetThreadTimes(GetCurrentThread(), &mut a, &mut b, &mut kernel, &mut user) }.is_err() {
        return Duration::ZERO;
    }
    let t = |f: FILETIME| (u64::from(f.dwHighDateTime) << 32) | u64::from(f.dwLowDateTime);
    Duration::from_nanos((t(kernel) + t(user)) * 100)
}

/// Jobs workers finished: in all, and the [`now_us`] of those in the last
/// 10 s (jobs per second).
static JOBS_DONE: AtomicU64 = AtomicU64::new(0);
static JOB_TIMES: Mutex<VecDeque<u64>> = Mutex::new(VecDeque::new());

fn note_job_done() {
    JOBS_DONE.fetch_add(1, Ordering::Relaxed);
    let now = now_us();
    let mut t = JOB_TIMES.lock().unwrap_or_else(|e| e.into_inner());
    t.push_back(now);
    while t.front().is_some_and(|&f| f + 10_000_000 < now) {
        t.pop_front();
    }
}

fn jobs_per_s() -> f64 {
    let now = now_us();
    let t = JOB_TIMES.lock().unwrap_or_else(|e| e.into_inner());
    t.iter().filter(|&&f| f + 10_000_000 >= now).count() as f64 / 10.0
}

/// Title pipelines created with the key of one still alive, in all, and how
/// many of them shared its job (`pso_dedupe`).
static DUP_KEYS: AtomicU64 = AtomicU64::new(0);
static DUP_SHARED: AtomicU64 = AtomicU64::new(0);
/// Requested pipelines not claimed by a worker yet.
static REQ_BACKLOG: AtomicU64 = AtomicU64::new(0);

type Live = std::collections::HashMap<String, std::sync::Weak<Pending>>;

/// The live job for `p`'s key if there is one (counted as a duplicate) and
/// `pso_dedupe` is on, else `p` itself, kept for later ones.
pub(crate) fn shared(p: Pending) -> Arc<Pending> {
    let mut live = LIVE.lock().unwrap_or_else(|e| e.into_inner());
    // PIPE-SPEED-2: one made ready by the prefetch is the title's too (looked
    // up under the same lock the prefetch keeps its jobs under).
    if prefetch_on() {
        if let Some(ready) = kept(&p.key) {
            ADOPTED.fetch_add(1, Ordering::Relaxed);
            return ready;
        }
        let tier = tier_of(&p.key);
        let job = shared_in(live.get_or_insert_default(), p, crate::perf::pso_dedupe());
        set_tier(&job, tier);
        return job;
    }
    shared_in(live.get_or_insert_default(), p, crate::perf::pso_dedupe())
}

/// Title pipelines' jobs by key ([`shared`]).
static LIVE: Mutex<Option<Live>> = Mutex::new(None);

fn shared_in(live: &mut Live, p: Pending, dedupe: bool) -> Arc<Pending> {
    if let Some(alive) = live.get(&p.key).and_then(std::sync::Weak::upgrade) {
        DUP_KEYS.fetch_add(1, Ordering::Relaxed);
        if dedupe {
            DUP_SHARED.fetch_add(1, Ordering::Relaxed);
            return alive;
        }
        // Off: its own job, as before; the first stays the one shared.
        return Arc::new(p);
    }
    // Now and then, the keys of jobs no title pipeline holds any more go.
    if live.len() >= 4096 && live.len().is_power_of_two() {
        live.retain(|_, w| w.strong_count() > 0);
    }
    let p = Arc::new(p);
    live.insert(p.key.clone(), Arc::downgrade(&p));
    p
}

/// Microseconds since the first call, never 0 (claim waits).
fn now_us() -> u64 {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    EPOCH.get_or_init(Instant::now).elapsed().as_micros() as u64 + 1
}

/// Draw-time lookups that found their pipeline still pending (the draw or
/// dispatch is dropped): in all, frames that had any, the last such frame
/// finished and the worst; and the frame being counted.
static DROPS_TOTAL: AtomicU64 = AtomicU64::new(0);
static DROP_FRAMES: AtomicU64 = AtomicU64::new(0);
static DROPS_LAST: AtomicU64 = AtomicU64::new(0);
static DROPS_WORST: AtomicU64 = AtomicU64::new(0);
static DROPS_NOW: AtomicU64 = AtomicU64::new(0);
static DROP_FRAME: AtomicU64 = AtomicU64::new(u64::MAX);

fn note_pending_drop(frame: u64) {
    DROPS_TOTAL.fetch_add(1, Ordering::Relaxed);
    let at = DROP_FRAME.load(Ordering::Relaxed);
    if at != frame && DROP_FRAME.compare_exchange(at, frame, Ordering::Relaxed, Ordering::Relaxed).is_ok() {
        let n = DROPS_NOW.swap(0, Ordering::Relaxed);
        if n > 0 {
            DROPS_LAST.store(n, Ordering::Relaxed);
            DROPS_WORST.fetch_max(n, Ordering::Relaxed);
        }
        DROP_FRAMES.fetch_add(1, Ordering::Relaxed);
        log_stats();
    }
    let n = DROPS_NOW.fetch_add(1, Ordering::Relaxed) + 1;
    gate_note_drops(n, frame);
}

/// Request -> claim waits (ms) of pipelines a draw asked for, and demand ->
/// claim waits of those taken from [`Queue::demand`], since the start
/// (capped at a million each).
static REQUEST_WAITS: Mutex<Vec<u32>> = Mutex::new(Vec::new());
static DEMAND_WAITS: Mutex<Vec<u32>> = Mutex::new(Vec::new());

fn note_claim(p: &Pending, now: u64) {
    let push = |to: &Mutex<Vec<u32>>, since: u64| {
        if since != 0 {
            let mut v = to.lock().unwrap_or_else(|e| e.into_inner());
            if v.len() < 1 << 20 {
                v.push((now.saturating_sub(since) / 1000).min(u64::from(u32::MAX)) as u32);
            }
        }
    };
    push(&REQUEST_WAITS, p.asked_us.load(Ordering::Relaxed));
    if p.from_demand.load(Ordering::Relaxed) {
        push(&DEMAND_WAITS, p.demand_us.load(Ordering::Relaxed));
    }
}

/// The `q` quantile (0..=1) of `v`, sorted in place; 0 for none.
fn quantile(v: &mut [u32], q: f64) -> u32 {
    if v.is_empty() {
        return 0;
    }
    v.sort_unstable();
    v[((v.len() - 1) as f64 * q).round() as usize]
}

/// (count, p50, p99) of the waits in `of`, ms.
fn waits(of: &Mutex<Vec<u32>>) -> (usize, u32, u32) {
    let mut v = of.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let p50 = quantile(&mut v, 0.5);
    (v.len(), p50, quantile(&mut v, 0.99))
}

/// For `get_stats`: the pending-drop counters and the claim waits.
pub(crate) fn stats() -> [(&'static str, f64); 11] {
    let (claims, req50, req99) = waits(&REQUEST_WAITS);
    let (demands, dem50, dem99) = waits(&DEMAND_WAITS);
    [
        ("pso_pending_drops_total", DROPS_TOTAL.load(Ordering::Relaxed) as f64),
        ("pso_pending_frames", DROP_FRAMES.load(Ordering::Relaxed) as f64),
        ("pso_pending_drops_last_frame", DROPS_LAST.load(Ordering::Relaxed) as f64),
        ("pso_pending_drops_worst_frame", DROPS_WORST.load(Ordering::Relaxed) as f64),
        ("pso_request_claims", claims as f64),
        ("pso_request_wait_p50_ms", f64::from(req50)),
        ("pso_request_wait_p99_ms", f64::from(req99)),
        ("pso_demand_claims", demands as f64),
        ("pso_demand_wait_p50_ms", f64::from(dem50)),
        ("pso_demand_wait_p99_ms", f64::from(dem99)),
        ("pso_queued", WAITING.load(Ordering::Relaxed) as f64),
    ]
}

/// For `get_stats`: throughput (PSO-THROUGHPUT-1): jobs, jobs/s over the
/// last 10 s, backlog, workers, duplicates, and each stage's count, p50 and
/// p99 ms and total s.
pub(crate) fn throughput_stats() -> Vec<(&'static str, f64)> {
    let mut out = vec![
        ("pso_jobs_done", JOBS_DONE.load(Ordering::Relaxed) as f64),
        ("pso_jobs_per_s", jobs_per_s()),
        ("pso_request_backlog", REQ_BACKLOG.load(Ordering::Relaxed) as f64),
        ("pso_compiling", COMPILING.load(Ordering::Relaxed) as f64),
        ("pso_workers", BASE_WORKERS.load(Ordering::Relaxed) as f64),
        ("pso_extra_spawned", EXTRA_SPAWNED.load(Ordering::Relaxed) as f64),
        ("pso_dup_keys", DUP_KEYS.load(Ordering::Relaxed) as f64),
        ("pso_dup_shared", DUP_SHARED.load(Ordering::Relaxed) as f64),
    ];
    for (i, names) in STAGE_STAT_NAMES.iter().enumerate() {
        let (n, p50, p99, sum) = stage_stats(i);
        out.extend([(names[0], n as f64), (names[1], p50), (names[2], p99), (names[3], sum)]);
    }
    out
}

/// At most every 10 s while workers finish jobs: the throughput line.
fn log_throughput() {
    static LAST: AtomicU64 = AtomicU64::new(0);
    let now = now_us();
    let last = LAST.load(Ordering::Relaxed);
    if (last != 0 && now.saturating_sub(last) < 10_000_000)
        || LAST.compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed).is_err()
    {
        return;
    }
    let f = |i: usize| {
        let (n, p50, p99, sum) = stage_stats(i);
        format!("{n}/{p50:.1}/{p99:.1}/{sum:.1}")
    };
    tracing::info!(
        jobs_done = JOBS_DONE.load(Ordering::Relaxed),
        jobs_per_s = jobs_per_s(),
        backlog = REQ_BACKLOG.load(Ordering::Relaxed),
        queued = WAITING.load(Ordering::Relaxed),
        compiling = COMPILING.load(Ordering::Relaxed),
        workers = BASE_WORKERS.load(Ordering::Relaxed),
        extra = EXTRA_SPAWNED.load(Ordering::Relaxed).min(crate::perf::pso_extra_workers() as u64),
        boost = crate::perf::pso_boost(),
        demand_most = crate::perf::pso_demand_most(),
        dup_keys = DUP_KEYS.load(Ordering::Relaxed),
        dup_shared = DUP_SHARED.load(Ordering::Relaxed),
        job = %f(0),
        job_cpu = %f(1),
        make = %f(2),
        translate = %f(3),
        translate_wait = %f(4),
        library_load = %f(5),
        driver = %f(6),
        library_store = %f(7),
        "pso throughput (stages: n/p50 ms/p99 ms/total s)"
    );
}

/// At most every 10 s, at a frame with pending drops: the line that says
/// whether draws still wait for pipelines (BLACKOUT-1).
fn log_stats() {
    static LAST: AtomicU64 = AtomicU64::new(0);
    let now = now_us();
    let last = LAST.load(Ordering::Relaxed);
    if (last != 0 && now.saturating_sub(last) < 10_000_000)
        || LAST.compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed).is_err()
    {
        return;
    }
    let s = stats();
    tracing::info!(
        demand_first = crate::perf::pso_demand_first(),
        drops_total = s[0].1 as u64,
        frames = s[1].1 as u64,
        last_frame = s[2].1 as u64,
        worst_frame = s[3].1 as u64,
        request_claims = s[4].1 as u64,
        request_p50_ms = s[5].1 as u64,
        request_p99_ms = s[6].1 as u64,
        demand_claims = s[7].1 as u64,
        demand_p50_ms = s[8].1 as u64,
        demand_p99_ms = s[9].1 as u64,
        queued = s[10].1 as u64,
        "pso pending: draws dropped waiting for pipelines, request/demand -> claim waits"
    );
}

/// The host pipeline if it is made; otherwise queues it (on first use) and
/// returns `None` at once, for a draw that has another pipeline to fall back
/// on meanwhile.
pub(crate) fn made_or_start(p: &Arc<Pending>) -> Option<&HostPipeline> {
    if p.left_out.is_some() {
        return None;
    }
    if !p.used.load(Ordering::Relaxed) && !p.used.swap(true, Ordering::Relaxed) {
        super::library::note_used(&p.key);
    }
    match p.made.get() {
        Some(made) => made.as_ref(),
        None => {
            start(p, REQUESTED);
            None
        }
    }
}

/// Makes `p` on this thread if it is not made yet (waiting for a worker
/// that is making it); whether it has a host pipeline.
pub(crate) fn now(p: &Arc<Pending>) -> bool {
    if p.left_out.is_some() {
        return false;
    }
    p.make();
    p.made.get().is_some_and(|made| made.is_some())
}

/// At the title's creation of a pipeline: starts it at once if an earlier
/// run drew with it (during loading, so the world's first frames find it),
/// or if it is a confirmed opening-scene / bake producer, or a small pass
/// over the screen ([`early_screen`], opt-in).
pub(crate) fn early(p: &Arc<Pending>) {
    if p.left_out.is_some() {
        return;
    }
    // PIPE-SPEED-2: the prefetch starts at the title's first pipeline; one it
    // holds back behind the first-scene set it starts itself later.
    if prefetch_on() {
        prefetch();
        if p.deferred.load(Ordering::Relaxed) && !LATER_FED.load(Ordering::Relaxed) {
            return;
        }
    }
    if !p.shaders.is_empty() && (p.scene_input || super::library::wanted_early(&p.key)) {
        super::library::EARLY.fetch_add(1, Ordering::Relaxed);
        start(p, if p.scene_input { REQUESTED } else { EARLY });
    } else if early_screen(p) {
        super::library::EARLY.fetch_add(1, Ordering::Relaxed);
        start(p, EARLY);
        note_early_screen();
    }
}

/// `VICTORY_EARLY_SCREEN_MAX_BYTES=<n>` (unset or 0: off, as before): a pass
/// over the screen whose shader containers together are at most `n` bytes
/// joins the normal early queue at its creation, as one an earlier run drew
/// with does (avatarmanz/VIctory-7900XTX #450, upstream's value 6144). The
/// reserved screen workers stay for the passes the title already needs.
fn early_screen(p: &Pending) -> bool {
    if !p.screen || !screens_first() {
        return false;
    }
    static LIMIT: OnceLock<usize> = OnceLock::new();
    let limit = *LIMIT.get_or_init(|| {
        let bytes = std::env::var("VICTORY_EARLY_SCREEN_MAX_BYTES")
            .ok()
            .and_then(|value| value.trim().parse().ok())
            .unwrap_or(0);
        if bytes > 0 {
            tracing::info!(bytes, "small passes over the screen started at creation (VICTORY_EARLY_SCREEN_MAX_BYTES)");
        }
        bytes
    });
    within_early_screen_limit(p.shaders.iter().map(|shader| shader.container_len), limit)
}

fn within_early_screen_limit(sizes: impl IntoIterator<Item = usize>, limit: usize) -> bool {
    let mut used = 0;
    for bytes in sizes {
        if bytes == 0 || bytes > limit - used {
            return false;
        }
        used += bytes;
    }
    used != 0
}

fn note_early_screen() {
    static SAID: std::sync::Once = std::sync::Once::new();
    SAID.call_once(|| tracing::info!("first small screen pipeline started at creation"));
}

/// Whether the frame's budget is one for all threads together: a thread
/// that waits takes what is left of it and gives back what it did not
/// use. Counted only when a wait had ended, the budget was one per thread:
/// each of the title's five recording threads began its first wait of a
/// frame with nothing counted yet and waited the whole half second, 2.5 s
/// of waiting in every frame in which pipelines were being made (runs
/// 34-49: "2504 ms waiting for pipelines" in each such frame).
/// On by default; `VICTORY_PIPELINE_WAIT_SHARED=0` counts as before.
fn shared_budget() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_PIPELINE_WAIT_SHARED").is_none_or(|v| v != "0"))
}

victory_core::launch_var!("VICTORY_PIPELINE_WAIT_ONCE", "0", "A slow non-screen pipeline that timed out once is not waited for again each frame (1)");

/// Whether a slow non-screen pipeline that timed out waiting once stops
/// repeating per-frame waits on subsequent frames while its worker finishes
/// (`VICTORY_PIPELINE_WAIT_ONCE=1`, launch only; off by default: wait on every frame).
fn wait_once() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_PIPELINE_WAIT_ONCE").is_some_and(|v| v == "1"))
}

/// Waits for `p` while frame `frame` has budget left.
fn wait(p: &Arc<Pending>, frame: u64) {
    wait_inner(p, frame, wait_once());
}

fn wait_inner(p: &Arc<Pending>, frame: u64, once: bool) {
    let screen = p.screen && screens_first();
    // PIPE-SPEED-1 world-entry gate: while it is open every draw waits
    // (`VICTORY_PIPELINE_WAIT_ONCE` included) within its larger budget.
    let gate = if screen { None } else { gate_budget() };
    // Gate `gate_always`: holes wait at any time, blends never.
    let always = if screen { 0 } else { crate::perf::gate_always() };
    if always != 0 {
        // Gate level 3: no frame budget at a load transition.
        if always >= 3 && wait_hold(p, frame, gate) {
            return;
        }
        wait_always(p, frame, gate, always, always_budget(), [POOL_DRAWS, POOL_SLOW]);
        return;
    }
    // PIPE-SPEED-2 `VICTORY_GATE_HOLES=1`: in the gate only a draw whose drop
    // leaves a hole waits; one that only blends on top is dropped at once.
    if gate.is_some() && gate_holes() && !leaves_hole(p.graphics.as_deref()) {
        GATE[3].fetch_add(1, Ordering::Relaxed);
        return;
    }
    if gate.is_none() && !screen && once && p.waited_out.load(Ordering::Relaxed) {
        return;
    }
    let budget = if screen { screen_budget() } else { gate.unwrap_or_else(wait_budget) };
    let began = Instant::now();
    wait_with_budget(p, frame, usize::from(screen), budget);
    if gate.is_some() {
        let us = began.elapsed().as_micros() as u64;
        GATE[0].fetch_add(1, Ordering::Relaxed);
        GATE[1].fetch_add(u64::from(p.made.get().is_some()), Ordering::Relaxed);
        GATE[2].fetch_add(us, Ordering::Relaxed);
        note_gate_wait(p, us);
    }
}

/// `VICTORY_FIRST_FRAMES_WAIT=<s>[,<ms a frame>[,<drops>]]` (PIPE-SPEED-1,
/// unset or 0: off, as before): once a title frame has dropped `drops` draws
/// (64 unset) for pipelines still being made (the world's first frames on a
/// cold cache), for `s` seconds draws wait for their pipeline within `ms` a
/// frame (4000 unset, at most 20000: below the title's 30 s watchdog) over
/// all threads, instead of the 500 ms budget after which they are dropped. A
/// character drawn while its pipelines are made then stalls the frame
/// instead of coming up without a head.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Gate {
    seconds: u64,
    frame_ms: u64,
    drops: u64,
}

fn parse_gate(spec: Option<&str>) -> Option<Gate> {
    let mut parts = spec?.split(',').map(|p| p.trim().parse::<u64>().ok());
    let seconds = parts.next().flatten().unwrap_or(0).min(600);
    if seconds == 0 {
        return None;
    }
    let frame_ms = parts.next().flatten().unwrap_or(4000).clamp(1, 20_000);
    let drops = parts.next().flatten().unwrap_or(64).max(1);
    Some(Gate { seconds, frame_ms, drops })
}

victory_core::launch_var!("VICTORY_FIRST_FRAMES_WAIT", "", "The world-entry pipeline gate: seconds[,frame ms[,drops]] (unset: no gate)");

fn gate() -> Option<Gate> {
    static GATE_SPEC: OnceLock<Option<Gate>> = OnceLock::new();
    *GATE_SPEC.get_or_init(|| {
        let gate = parse_gate(std::env::var("VICTORY_FIRST_FRAMES_WAIT").ok().as_deref());
        if let Some(g) = gate {
            tracing::info!(
                seconds = g.seconds,
                frame_ms = g.frame_ms,
                drops = g.drops,
                "world-entry gate armed: draws wait for their pipelines once a frame drops this many (VICTORY_FIRST_FRAMES_WAIT)"
            );
        }
        gate
    })
}

/// [`now_us`] when the gate opened (0: not yet), and whether it closed.
static GATE_OPENED: AtomicU64 = AtomicU64::new(0);
static GATE_CLOSED: AtomicBool = AtomicBool::new(false);
/// Waits in the gate, those that ended with the pipeline made, and the
/// microseconds waited.
/// [3]: draws dropped at once in the gate because they only blend
/// (`VICTORY_GATE_HOLES`).
static GATE: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

/// Whether a gate opened at `opened` is open at `now` for `seconds`.
fn gate_open_at(opened: u64, now: u64, seconds: u64) -> bool {
    opened != 0 && now.saturating_sub(opened) < seconds.saturating_mul(1_000_000)
}

/// The frame budget while the gate is open; `None` otherwise (closed, not
/// opened yet, or off).
fn gate_budget() -> Option<Duration> {
    if GATE_CLOSED.load(Ordering::Relaxed) {
        return None;
    }
    let g = gate()?;
    let opened = GATE_OPENED.load(Ordering::Relaxed);
    if opened == 0 {
        return None;
    }
    let timed_out = !gate_open_at(opened, now_us(), g.seconds);
    // PIPE-SPEED-2 `VICTORY_GATE_UNTIL_SCENE=1`: it also closes once the
    // first-scene set has nothing left to make.
    let scene_made = gate_until_scene() && scene_made_all();
    if !timed_out && !scene_made {
        log_gate_waits(false);
        return Some(Duration::from_millis(g.frame_ms));
    }
    if !GATE_CLOSED.swap(true, Ordering::Relaxed) {
        tracing::info!(
            waits = GATE[0].load(Ordering::Relaxed),
            made = GATE[1].load(Ordering::Relaxed),
            waited_s = GATE[2].load(Ordering::Relaxed) as f64 / 1e6,
            blending_dropped = GATE[3].load(Ordering::Relaxed),
            open_s = now_us().saturating_sub(opened) as f64 / 1e6,
            why = if timed_out { "its seconds" } else { "first-scene set made (VICTORY_GATE_UNTIL_SCENE)" },
            drops_total = DROPS_TOTAL.load(Ordering::Relaxed),
            queued = WAITING.load(Ordering::Relaxed),
            "world-entry gate closed: draws are dropped past the frame budget again (VICTORY_FIRST_FRAMES_WAIT)"
        );
        log_gate_waits(true);
    }
    None
}

/// A frame has dropped `n` draws for pending pipelines so far: opens the
/// gate at its threshold (once).
fn gate_note_drops(n: u64, frame: u64) {
    let Some(g) = gate() else { return };
    if n >= g.drops && GATE_OPENED.compare_exchange(0, now_us(), Ordering::Relaxed, Ordering::Relaxed).is_ok() {
        let (scene_set, scene_left) = scene_counts();
        tracing::info!(
            scene_set,
            scene_left,
            holes_only = gate_holes(),
            until_scene = gate_until_scene(),
            frame,
            drops_this_frame = n,
            drops_total = DROPS_TOTAL.load(Ordering::Relaxed),
            queued = WAITING.load(Ordering::Relaxed),
            seconds = g.seconds,
            frame_ms = g.frame_ms,
            "world-entry gate open: draws wait for their pipelines (VICTORY_FIRST_FRAMES_WAIT)"
        );
    }
}

/// The budgets [`wait_with_budget`] counts apart: the draws', the passes
/// over the screen, `gate_always=2`'s known-slow pipelines, and the unit
/// tests' own.
const POOL_DRAWS: usize = 0;
const POOL_SCREEN: usize = 1;
const POOL_SLOW: usize = 2;
#[cfg(test)]
const POOL_TEST: usize = 3;

fn wait_with_budget(p: &Pending, frame: u64, pool: usize, budget: Duration) {
    if budget.is_zero() {
        return;
    }
    let screen = pool == POOL_SCREEN;
    // The frame the budget belongs to, and what was waited of it (or is
    // taken by a thread waiting now); of the passes over the screen too.
    static SPENT: [Mutex<(u64, Duration)>; 4] = [const { Mutex::new((u64::MAX, Duration::ZERO)) }; 4];
    let spent_of = &SPENT[pool.min(3)];
    let shared = shared_budget();
    let left = {
        let mut spent = spent_of.lock().unwrap_or_else(|e| e.into_inner());
        // An older frame (a delayed request) must not refund the budget of
        // a newer one: it gets none.
        if spent.0 == u64::MAX || frame > spent.0 {
            *spent = (frame, Duration::ZERO);
        }
        let left = if spent.0 == frame { budget.saturating_sub(spent.1) } else { Duration::ZERO };
        if shared {
            spent.1 += left;
        }
        left
    };
    if left.is_zero() {
        return;
    }
    let started = Instant::now();
    let (lock, done) = wakes(p);
    let mut held = lock.lock().unwrap_or_else(|e| e.into_inner());
    while p.made.get().is_none() {
        let rest = left.saturating_sub(started.elapsed());
        if rest.is_zero() {
            break;
        }
        held = done.wait_timeout(held, rest).unwrap_or_else(|e| e.into_inner()).0;
    }
    drop(held);
    if !screen && p.made.get().is_none() {
        p.waited_out.store(true, Ordering::Relaxed);
    }
    let waited = started.elapsed().min(left);
    if screen && waited > Duration::from_millis(500) {
        tracing::info!(
            ms = waited.as_millis() as u64,
            made = p.made.get().is_some(),
            shaders = ?p.shaders,
            "a pass over the screen was waited for (VICTORY_SCREEN_WAIT_MS=0: dropped past half a second a frame)"
        );
    }
    {
        let mut spent = spent_of.lock().unwrap_or_else(|e| e.into_inner());
        // A frame that began meanwhile has its own budget.
        if spent.0 == frame {
            if shared {
                spent.1 = spent.1.saturating_sub(left - waited);
            } else {
                spent.1 += waited;
            }
        }
    }
    #[cfg(feature = "diagnostics")]
    crate::copystat::add(
        crate::copystat::C::PipelineWaitUs,
        started.elapsed().as_micros() as u64,
    );
}

const NOT_QUEUED: u8 = 0;
const EARLY: u8 = 1;
const REQUESTED: u8 = 2;
const MAKING: u8 = 3;

/// A demand-lane entry not asked for in this many frames is left to the
/// requested FIFO it is still in.
const DEMAND_FRESH_FRAMES: u64 = 4;

/// What a worker takes from [`Queue::demand`] (`pso_demand_first`), with the
/// title's frame now.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Demand {
    /// Not used: as before the switch.
    Off,
    /// Before the requested FIFO.
    First(u64),
    /// Only it (and passes over the screen): the one general worker kept
    /// for pipelines the title is waiting for.
    Only(u64),
}

/// How many workers may make pipelines at once that are known to take long
/// and that no draw has asked for: a quarter of them. On a fresh cache (a
/// change of the translator or the driver) the early list begins with
/// programs that take tens of seconds each: all 16 workers were in them
/// through the whole of the title's loading, 97 pipelines made in 20 s, and
/// the first minute and a half of the world ran at 0.5 to 1.6 s a frame,
/// dropping up to 2,900 draws a frame (run shaders-1).
/// `VICTORY_PIPELINE_SLOW=0`: in the order the title creates them, as before.
fn slow_limit_for(asked: Option<&str>, processors: usize) -> usize {
    match asked.map(str::trim) {
        Some("0") => usize::MAX,
        Some(v) => v.parse::<usize>().ok().unwrap_or_else(|| if processors >= 24 { 1 } else { (worker_count(None, processors) / 4).max(1) }).max(1),
        None if processors >= 24 => 1,
        None => (worker_count(None, processors) / 4).max(1),
    }
}

victory_core::launch_var!("VICTORY_PIPELINE_SLOW", "", "Slow pipelines made at once (0: no limit; unset: 1 from 24 processors, else a quarter of the workers)");

fn slow_limit() -> usize {
    static LIMIT: OnceLock<usize> = OnceLock::new();
    *LIMIT.get_or_init(|| {
        let processors = std::thread::available_parallelism().map_or(2, |n| n.get());
        slow_limit_for(std::env::var("VICTORY_PIPELINE_SLOW").ok().as_deref(), processors)
    })
}

fn slow_forced() -> bool {
    static FORCED: OnceLock<bool> = OnceLock::new();
    *FORCED.get_or_init(|| std::env::var_os("VICTORY_PIPELINE_SLOW").is_some_and(|v| v == "1"))
}

struct Queue {
    /// Requested passes over the screen: before all others, and the only ones
    /// [`SCREEN_WORKERS`] take.
    screen: VecDeque<Arc<Pending>>,
    early: VecDeque<Arc<Pending>>,
    /// Those of the early ones known to take long, and how many of them are
    /// being made ([`slow_limit`]).
    slow: VecDeque<Arc<Pending>>,
    slow_now: usize,
    /// How many non-screen general workers are currently compiling a pipeline.
    active_now: usize,
    requested: VecDeque<Arc<Pending>>,
    /// Requested pipelines draws are still waiting for ([`demand`]); each
    /// is in `requested` too (taken from either, skipped in the other).
    demand: VecDeque<Arc<Pending>>,
    /// `pso_demand_most`: [`Queue::pop_demand`] gives out the most-blocking.
    most: bool,
    /// `pso_base_first` (PIPE-SPEED-1), read at each push: prewarmed compute
    /// pipelines go to `early_first` / `slow_first`, the first pipeline of a
    /// shader set ([`shader_set`]) to `early`, its state-only variants to
    /// `early_variants`; the slow lane is taken beside the early ones, not
    /// after them. All empty with the switch off: the lanes as before.
    base_first: bool,
    early_first: VecDeque<Arc<Pending>>,
    early_variants: VecDeque<Arc<Pending>>,
    slow_first: VecDeque<Arc<Pending>>,
    /// PIPE-SPEED-2: known-slow pipelines of the prefetch's later tiers
    /// (`deferred`), after the other slow lanes; empty without an order.
    slow_later: VecDeque<Arc<Pending>>,
    /// The shader sets queued so far with `pso_base_first`.
    sets: Option<std::collections::HashSet<u64>>,
    /// Gate `gate_always`: requested pipelines a draw that would leave a
    /// hole is waiting for ([`hole_first`]), each in `requested` too; taken
    /// after the passes over the screen and before everything else, past
    /// the memory policy's worker limit too. `holes_first`: the switch, read
    /// by each worker's look (off: the lane is not taken, as before).
    holes: VecDeque<Arc<Pending>>,
    holes_first: bool,
}

/// What identifies `p`'s code without its state: its stages and their
/// shaders' hashes (variants differ only in state).
fn shader_set(p: &Pending) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    for s in &p.shaders {
        s.stage.hash(&mut h);
        s.hash.hash(&mut h);
    }
    h.finish()
}

impl Queue {
    const fn new() -> Self {
        Self {
            screen: VecDeque::new(),
            early: VecDeque::new(),
            slow: VecDeque::new(),
            slow_now: 0,
            active_now: 0,
            requested: VecDeque::new(),
            demand: VecDeque::new(),
            most: false,
            base_first: false,
            early_first: VecDeque::new(),
            early_variants: VecDeque::new(),
            slow_first: VecDeque::new(),
            slow_later: VecDeque::new(),
            sets: None,
            holes: VecDeque::new(),
            holes_first: false,
        }
    }

    /// Puts a requested, unclaimed pipeline in the hole lane once; whether
    /// it was put there.
    fn push_hole(&mut self, p: &Arc<Pending>, now: u64) -> bool {
        if p.queue_state.load(Ordering::Relaxed) != REQUESTED || p.in_holes.swap(true, Ordering::Relaxed) {
            return false;
        }
        let _ = p.demand_us.compare_exchange(0, now, Ordering::Relaxed, Ordering::Relaxed);
        self.holes.push_back(p.clone());
        true
    }

    /// The first hole-lane entry still unclaimed (the others leave it).
    fn pop_hole(&mut self) -> Option<Arc<Pending>> {
        while let Some(p) = self.holes.pop_front() {
            p.in_holes.store(false, Ordering::Relaxed);
            if p.queue_state.load(Ordering::Relaxed) == REQUESTED {
                p.from_demand.store(true, Ordering::Relaxed);
                return Some(p);
            }
        }
        None
    }

    /// Whether prewarm entries (early or slow, any lane) are queued.
    fn has_prewarm(&self) -> bool {
        !self.early.is_empty()
            || !self.slow.is_empty()
            || !self.early_first.is_empty()
            || !self.early_variants.is_empty()
            || !self.slow_first.is_empty()
            || !self.slow_later.is_empty()
    }

    /// PIPE-SPEED-2: whether the prewarm lanes other than the slow ones are
    /// empty (the prefetch's first tier has workers for all of its quick
    /// pipelines).
    fn quick_prewarm_empty(&self) -> bool {
        self.early.is_empty() && self.early_first.is_empty() && self.early_variants.is_empty()
    }

    /// With `pso_base_first`: whether `p` is the first of its shader set
    /// queued (any priority counts: a requested base is coming too).
    fn first_of_set(&mut self, p: &Pending) -> bool {
        self.sets.get_or_insert_with(Default::default).insert(shader_set(p))
    }

    /// Puts a requested, unclaimed pipeline in the demand lane once;
    /// whether it was put there.
    fn push_demand(&mut self, p: &Arc<Pending>, now: u64) -> bool {
        if p.queue_state.load(Ordering::Relaxed) != REQUESTED || p.in_demand.swap(true, Ordering::Relaxed) {
            return false;
        }
        let _ = p.demand_us.compare_exchange(0, now, Ordering::Relaxed, Ordering::Relaxed);
        self.demand.push_back(p.clone());
        true
    }

    /// The first demand entry still unclaimed and asked for within
    /// [`DEMAND_FRESH_FRAMES`] of `frame`; the others leave the lane.
    fn pop_demand(&mut self, frame: u64) -> Option<Arc<Pending>> {
        if self.most {
            return self.pop_most_blocking(frame);
        }
        while let Some(p) = self.demand.pop_front() {
            p.in_demand.store(false, Ordering::Relaxed);
            if p.queue_state.load(Ordering::Relaxed) != REQUESTED {
                continue;
            }
            if p.demand_frame.load(Ordering::Relaxed).saturating_add(DEMAND_FRESH_FRAMES) < frame {
                continue;
            }
            p.from_demand.store(true, Ordering::Relaxed);
            return Some(p);
        }
        None
    }

    /// [`Queue::pop_demand`] with `pso_demand_most`: the same entries leave
    /// the lane, and of the rest the one with the most draws dropped in its
    /// last two frames ([`blocked`]) is given out; ties: the earliest.
    fn pop_most_blocking(&mut self, frame: u64) -> Option<Arc<Pending>> {
        self.demand.retain(|p| {
            let keep = p.queue_state.load(Ordering::Relaxed) == REQUESTED
                && p.demand_frame.load(Ordering::Relaxed).saturating_add(DEMAND_FRESH_FRAMES) >= frame;
            if !keep {
                p.in_demand.store(false, Ordering::Relaxed);
            }
            keep
        });
        let mut best: Option<(usize, u64)> = None;
        for (i, p) in self.demand.iter().enumerate() {
            let score = blocked(p, frame);
            if best.is_none_or(|(_, b)| score > b) {
                best = Some((i, score));
            }
        }
        let p = self.demand.remove(best?.0)?;
        p.in_demand.store(false, Ordering::Relaxed);
        p.from_demand.store(true, Ordering::Relaxed);
        Some(p)
    }

    /// Queues an unrequested pipeline or promotes one queued at creation.
    /// Returns whether it is new to the queue, or `None` if nothing changed.
    fn push(&mut self, p: &Arc<Pending>, priority: u8) -> Option<bool> {
        let throttle = slow_limit() != usize::MAX
            && (!super::library::warm() || slow_forced())
            && super::library::slow(&p.key);
        self.base_first = crate::perf::pso_base_first();
        self.push_as(p, priority, throttle)
    }

    fn push_as(&mut self, p: &Arc<Pending>, priority: u8, slow: bool) -> Option<bool> {
        let prev = p.queue_state.load(Ordering::Relaxed);
        if prev >= priority {
            return None;
        }
        p.queue_state.store(priority, Ordering::Relaxed);
        if priority == REQUESTED {
            let _ = p.asked_us.compare_exchange(0, now_us(), Ordering::Relaxed, Ordering::Relaxed);
            REQ_BACKLOG.fetch_add(1, Ordering::Relaxed);
        }
        // (`pso_base_first`: a set is counted at its first queueing, so a
        // pipeline promoted from the early lanes was counted there already.)
        let first_of_set = self.base_first && prev == NOT_QUEUED && self.first_of_set(p);
        let compute = self.base_first && p.graphics.is_none();
        if priority == REQUESTED && p.screen && screens_first() {
            self.screen.push_back(p.clone());
        } else if priority == REQUESTED {
            self.requested.push_back(p.clone());
        } else if slow {
            let lane = if p.deferred.load(Ordering::Relaxed) {
                &mut self.slow_later
            } else if compute {
                &mut self.slow_first
            } else {
                &mut self.slow
            };
            lane.push_back(p.clone());
        } else if compute {
            self.early_first.push_back(p.clone());
        } else if self.base_first && !first_of_set {
            self.early_variants.push_back(p.clone());
        } else {
            self.early.push_back(p.clone());
        }
        Some(prev == NOT_QUEUED)
    }

    #[cfg(test)]
    fn pop(&mut self, screens_only: bool, slow_limit: usize) -> Option<Arc<Pending>> {
        self.pop_with(screens_only, slow_limit, usize::MAX, true, Demand::Off)
    }

    fn pop_with(
        &mut self,
        screens_only: bool,
        slow_limit: usize,
        active_limit: usize,
        allow_prewarm: bool,
        demand: Demand,
    ) -> Option<Arc<Pending>> {
        // Gate `gate_always`: past the memory policy's limit the hole
        // lane alone is taken (with the switch off: nothing, as before).
        let limited = !screens_only && self.active_now >= active_limit.max(1);
        if limited && !(self.holes_first && !self.holes.is_empty()) {
            return None;
        }
        // An early entry can have been promoted and claimed already.
        let unclaimed = |list: &mut VecDeque<Arc<Pending>>| {
            std::iter::from_fn(|| list.pop_front()).find(|p| p.queue_state.load(Ordering::Relaxed) == EARLY)
        };
        let mut p = if limited { None } else { self.screen.pop_front() };
        if p.is_none() && !screens_only && self.holes_first {
            p = self.pop_hole();
            if p.is_some() {
                HOLE_LANE[0].fetch_add(1, Ordering::Relaxed);
                HOLE_LANE[1].fetch_add(u64::from(limited), Ordering::Relaxed);
            }
        }
        if limited && p.is_none() {
            return None;
        }
        if p.is_none() && !screens_only {
            if let Demand::First(frame) | Demand::Only(frame) = demand {
                p = self.pop_demand(frame);
            }
            if p.is_none() && matches!(demand, Demand::Only(_)) {
                return None;
            }
        }
        if p.is_none() && !screens_only {
            // With the demand lane, some here were taken from it already
            // (never otherwise: all are `REQUESTED`, as before).
            p = std::iter::from_fn(|| self.requested.pop_front())
                .find(|p| p.queue_state.load(Ordering::Relaxed) == REQUESTED);
            if p.is_none() && allow_prewarm {
                // `pso_base_first`: the slow lane beside the others from the
                // start (compute first), within its limit.
                if self.base_first && self.slow_now < slow_limit {
                    p = unclaimed(&mut self.slow_first)
                        .or_else(|| unclaimed(&mut self.slow))
                        .or_else(|| unclaimed(&mut self.slow_later));
                    if let Some(p) = &p {
                        p.was_slow.store(true, Ordering::Relaxed);
                        self.slow_now += 1;
                    }
                }
                // (The first and the variants' lanes are empty with the
                // switch off: `early` alone, as before.)
                if p.is_none() {
                    p = unclaimed(&mut self.early_first)
                        .or_else(|| unclaimed(&mut self.early))
                        .or_else(|| unclaimed(&mut self.early_variants));
                }
                if p.is_none() && self.slow_now < slow_limit {
                    p = unclaimed(&mut self.slow_first)
                        .or_else(|| unclaimed(&mut self.slow))
                        .or_else(|| unclaimed(&mut self.slow_later));
                    if let Some(p) = &p {
                        p.was_slow.store(true, Ordering::Relaxed);
                        self.slow_now += 1;
                    }
                }
            }
        }
        let p = p?;
        if !screens_only {
            self.active_now += 1;
        }
        if p.queue_state.swap(MAKING, Ordering::Relaxed) == REQUESTED {
            let _ = REQ_BACKLOG.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1));
        }
        Some(p)
    }
}

static QUEUE: Mutex<Queue> = Mutex::new(Queue::new());
static AVAILABLE: Condvar = Condvar::new();

/// Start or promote work for a draw without waiting behind the entire early
/// list. Queue changes and worker claims happen under the same lock.
fn start(p: &Arc<Pending>, priority: u8) {
    if p.queue_state.load(Ordering::Relaxed) >= priority {
        return;
    }
    if !workers() {
        if p.queue_state.swap(MAKING, Ordering::Relaxed) == NOT_QUEUED {
            p.make();
        }
        return;
    }
    let mut queue = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(new) = queue.push(p, priority) {
        if new {
            PEAK.fetch_max(WAITING.fetch_add(1, Ordering::Relaxed) + 1, Ordering::Relaxed);
        }
        // (One woken could be a worker that takes passes over the screen
        // alone: it would leave the pipeline to nobody.)
        AVAILABLE.notify_all();
    }
}

/// Workers that make passes over the screen alone, besides the others.
const SCREEN_WORKERS: usize = 2;

/// Wakes sleeping pipeline workers when host memory pressure clears so deferred
/// speculative prewarming (`early` / `slow`) can resume.
pub(crate) fn wake_workers() {
    AVAILABLE.notify_all();
}

/// Which pipeline worker a thread is.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Worker {
    /// [`SCREEN_WORKERS`]: passes over the screen only.
    Screen,
    /// The general workers ([`worker_count`]); `reserved`: the first, kept
    /// for the demand lane with `pso_demand_first`.
    General { reserved: bool },
    /// The `n`th of `pso_extra_workers` (from 0): pipelines draws asked for
    /// only (screen, demand, requested FIFO), while `n` is below the switch.
    Extra(usize),
}

/// Whether the `n`th extra worker may take work with `pso_extra_workers` at `now`.
fn extra_on(n: usize, now: usize) -> bool {
    n < now
}

/// Whether an extra worker may take the prewarm: never (as before), or with
/// `pso_extra_prewarm` when the memory policy lets the others (`allowed`).
fn extra_prewarm(allowed: bool, switch: bool) -> bool {
    allowed && switch
}

fn next(worker: Worker, total_workers: usize) -> Arc<Pending> {
    let screens_only = worker == Worker::Screen;
    let reserved = worker == (Worker::General { reserved: true });
    let mut queue = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
    loop {
        let (active_limit, mut allow_prewarm) = if screens_only {
            (usize::MAX, false)
        } else {
            crate::residency::pipeline_limits(total_workers)
        };
        let extra_off = matches!(worker, Worker::Extra(n) if !extra_on(n, crate::perf::pso_extra_workers()));
        if matches!(worker, Worker::Extra(_)) {
            allow_prewarm = extra_prewarm(allow_prewarm, crate::perf::pso_extra_prewarm());
        }
        queue.most = crate::perf::pso_demand_most();
        queue.holes_first = crate::perf::gate_always() != 0;
        let demand = demand_lane(screens_only, reserved, total_workers);
        if !extra_off {
            if let Some(p) = queue.pop_with(screens_only, slow_limit_now(), active_limit, allow_prewarm, demand) {
                note_claim(&p, now_us());
                return p;
            }
        }
        let throttled = !screens_only
            && ((!allow_prewarm && queue.has_prewarm())
                || (queue.active_now >= active_limit.max(1)
                    && (!queue.screen.is_empty() || !queue.requested.is_empty())));
        // (The demand lane's workers look again soon: for the switch too;
        // an extra worker switched off looks at the switch again.)
        queue = if throttled || extra_off || demand != Demand::Off {
            AVAILABLE
                .wait_timeout(queue, Duration::from_millis(250))
                .unwrap_or_else(|e| e.into_inner())
                .0
        } else {
            AVAILABLE.wait(queue).unwrap_or_else(|e| e.into_inner())
        };
    }
}

/// What a worker takes from the demand lane: nothing with the switch off; the
/// first general worker (`reserved`, of two or more) only it.
fn demand_lane(screens_only: bool, reserved: bool, total_workers: usize) -> Demand {
    if screens_only || !crate::perf::pso_demand_first() {
        return Demand::Off;
    }
    let frame = crate::frame::current();
    if reserved && total_workers > 1 { Demand::Only(frame) } else { Demand::First(frame) }
}

/// How many workers make pipelines: `asked` (`VICTORY_PIPELINE_WORKERS`, 1 to
/// 64), else three quarters of the logical processors, 2 to 24. They run below
/// the title's own threads, and a cold cache queues hundreds at once. The
/// driver compiles each pipeline on one thread, so after a translator change
/// thousands of compute pipelines wait on the workers; with a warm library
/// they sit idle (two thirds, at most 16, before).
fn worker_count(asked: Option<usize>, processors: usize) -> usize {
    worker_count_for(asked, processors, false)
}

fn worker_count_for(asked: Option<usize>, processors: usize, limited_ram: bool) -> usize {
    match asked {
        Some(n) => n.clamp(1, 64),
        None if limited_ram => (processors * 3 / 4).clamp(2, 8),
        None => (processors * 3 / 4).clamp(2, 24),
    }
}

/// The general workers started ([`workers`]) and the extra ones spawned so
/// far ([`spawn_extra`]).
static BASE_WORKERS: AtomicU64 = AtomicU64::new(0);
static EXTRA_SPAWNED: AtomicU64 = AtomicU64::new(0);

victory_core::launch_var!("VICTORY_PIPELINE_WORKERS", "", "Pipeline workers, 1 to 64 (unset: two thirds of the logical processors, 2 to 16)");

/// Starts the workers ([`worker_count`]) on first use.
fn workers() -> bool {
    static RUNNING: OnceLock<bool> = OnceLock::new();
    let running = *RUNNING.get_or_init(|| {
        let mut running = false;
        let asked = std::env::var("VICTORY_PIPELINE_WORKERS").ok().and_then(|v| v.trim().parse().ok());
        let processors = std::thread::available_parallelism().map_or(2, |n| n.get());
        let limited_ram = crate::residency::limited_host_ram();
        let workers = worker_count_for(asked, processors, limited_ram);
        tracing::info!(workers, "pipeline workers");
        // PIPE-SPEED-1: the switch is the count, past the limited-RAM cap
        // too (a 31 GB box counts as <= 32 GiB: 8 workers on 32 threads).
        let capped = worker_count_for(None, processors, limited_ram);
        if workers > capped {
            tracing::info!(
                workers,
                default = capped,
                limited_ram,
                processors,
                slow_at_once = slow_limit(),
                "pipeline workers above the default count (VICTORY_PIPELINE_WORKERS; slow at once: VICTORY_PIPELINE_SLOW)"
            );
        }
        BASE_WORKERS.store(workers as u64, Ordering::Relaxed);
        let screens = if screens_first() { SCREEN_WORKERS } else { 0 };
        for i in 0..workers + screens {
            let worker = if i >= workers { Worker::Screen } else { Worker::General { reserved: i == 0 } };
            running |= spawn_worker(i, worker, workers);
        }
        running
    });
    if running {
        spawn_extra();
    }
    running
}

/// Spawns the extra workers `pso_extra_workers` asks for beyond those
/// spawned already (none while it is 0: as before).
fn spawn_extra() {
    let want = crate::perf::pso_extra_workers() as u64;
    let mut have = EXTRA_SPAWNED.load(Ordering::Relaxed);
    while have < want {
        match EXTRA_SPAWNED.compare_exchange(have, have + 1, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => {
                let base = BASE_WORKERS.load(Ordering::Relaxed) as usize;
                if spawn_worker(base + 100 + have as usize, Worker::Extra(have as usize), base) {
                    if have + 1 == want {
                        tracing::info!(extra = want, "pipeline workers: extra ones for draw-requested pipelines (pso_extra_workers)");
                    }
                } else {
                    EXTRA_SPAWNED.fetch_sub(1, Ordering::Relaxed);
                    return;
                }
                have += 1;
            }
            Err(now) => have = now,
        }
    }
}

/// Sets this thread's priority.
fn set_priority(priority: windows::Win32::System::Threading::THREAD_PRIORITY) {
    // SAFETY: a plain call on our own thread.
    unsafe {
        use windows::Win32::System::Threading::*;
        let _ = SetThreadPriority(GetCurrentThread(), priority);
    }
}

/// One worker thread named after `i`; whether it started.
fn spawn_worker(i: usize, worker: Worker, workers: usize) -> bool {
    let screens_only = worker == Worker::Screen;
    let spawned = std::thread::Builder::new()
        .name(format!("victory-pipelines-{i}"))
        .spawn(move || {
            use windows::Win32::System::Threading::*;
            if !screens_only {
                crate::keep_background_thread("victory-pipelines");
            }
            // Below the title's own threads (loading, recording),
            // and the streaming one, which is below normal itself
            // (`VICTORY_PIPELINE_LOWEST=0`: level with it, as before).
            let lowest = !screens_only && std::env::var_os("VICTORY_PIPELINE_LOWEST").is_none_or(|v| v != "0");
            let base = if lowest { THREAD_PRIORITY_LOWEST } else { THREAD_PRIORITY_BELOW_NORMAL };
            set_priority(base);
            loop {
                let p = next(worker, workers);
                // `pso_boost`: a pipeline a draw asked for at normal priority.
                let boost = crate::perf::pso_boost() && p.asked_us.load(Ordering::Relaxed) != 0;
                if boost {
                    set_priority(THREAD_PRIORITY_NORMAL);
                }
                COMPILING.fetch_add(1, Ordering::Relaxed);
                let (began, cpu) = (Instant::now(), thread_cpu());
                p.make();
                note_stage(Stage::Job, began.elapsed());
                note_stage(Stage::JobCpu, thread_cpu().saturating_sub(cpu));
                COMPILING.fetch_sub(1, Ordering::Relaxed);
                if boost {
                    set_priority(base);
                }
                note_job_done();
                log_throughput();
                if !screens_only || p.was_slow.load(Ordering::Relaxed) {
                    let mut queue = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
                    if !screens_only {
                        queue.active_now = queue.active_now.saturating_sub(1);
                    }
                    if p.was_slow.load(Ordering::Relaxed) {
                        queue.slow_now = queue.slow_now.saturating_sub(1);
                    }
                    AVAILABLE.notify_all();
                }
                if WAITING.fetch_sub(1, Ordering::Relaxed) == 1 {
                    drained();
                } else {
                    super::library::save(false);
                }
            }
        });
    match spawned {
        Err(e) => {
            tracing::warn!(error = %e, "no pipeline worker");
            false
        }
        Ok(_) => true,
    }
}

/// The most pipelines waiting at once since the workers last ran out.
static PEAK: AtomicU64 = AtomicU64::new(0);

/// The workers ran out of work: logged after a batch of 10 or more, and
/// the cache saved: at once after a large batch not yet written, else at
/// most every `VICTORY_LIBRARY_SAVE_S` (`library::save_drained`).
fn drained() {
    use super::library::{EARLY, LOADED, MADE};
    if PEAK.swap(0, Ordering::Relaxed) >= 10 {
        tracing::info!(
            made = MADE.load(Ordering::Relaxed),
            loaded = LOADED.load(Ordering::Relaxed),
            started_early = EARLY.load(Ordering::Relaxed),
            "host pipelines all made"
        );
    }
    super::library::save_drained();
}

// PIPE-SPEED-2: the world's first scene is built while the title shows its
// logos and menus. A new user's run (pipe-speed-1 on): the title
// creates ~2,000 of the early list's pipelines at its start (made by +58 s),
// then nothing for 48 s of menus with the workers idle, then ~1,600 more
// only as it loads the game, a few seconds before the world's first frame;
// those were queued at world entry (the gate held frames up to 4 s).

/// No tier in `VICTORY_PREFETCH_ORDER`.
const NO_TIER: u8 = u8::MAX;
/// The order file's tiers: 0 the first-scene set (the menus, the new
/// game's opening and its first minute), 1 later in a new game, 2 seen in
/// other runs, 3 the rest of the early list.
const TIERS: usize = 4;

victory_core::launch_var!("VICTORY_PIPELINE_PREFETCH", "0", "The early list's pipelines described from the books and started at the title's first pipeline (1)");

/// `VICTORY_PIPELINE_PREFETCH=1` (unset or 0: off, as before; trustno1
/// #1268's idea): at the title's first pipeline, the early list's pipelines
/// (with `VICTORY_EARLY_SEED`) are described from the pipeline books
/// ([`prefetch_books`]) on a thread of their own and started, so that they
/// are made during the logos and menus, not when the title creates them; a
/// title pipeline created with such a key gets the same job ([`shared`]).
fn prefetch_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_PIPELINE_PREFETCH").is_some_and(|v| v == "1"))
}

/// The books the prefetch reads, first come first: the cache's own
/// (`own`), then the folders of `VICTORY_PREFETCH_BOOK` (`;` between; read
/// only). A new user's cache has no book: a book made on this machine from
/// the user's own game (a cache's `pipelines` folder) stands in for a
/// prepare step that finds the shaders in the game files.
fn prefetch_books(own: Option<std::path::PathBuf>, extra: Option<&str>) -> Vec<std::path::PathBuf> {
    let mut dirs: Vec<std::path::PathBuf> = own.into_iter().collect();
    for dir in extra.unwrap_or_default().split(';').map(str::trim).filter(|d| !d.is_empty()) {
        let dir = std::path::PathBuf::from(dir);
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    dirs
}

/// `VICTORY_PREFETCH_ORDER=<file>` (rig-scripts\first-use-order.py): a line
/// `<key> <tier> [ms from world entry]` per pipeline in first-use order
/// ('#': a note). Key -> (tier, line); a key's first line counts.
fn parse_order(text: &str) -> std::collections::HashMap<String, (u8, u32)> {
    let mut out = std::collections::HashMap::new();
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')) {
        let mut parts = line.split_whitespace();
        let (Some(key), Some(Ok(tier))) = (parts.next(), parts.next().map(str::parse::<u8>)) else { continue };
        if key.len() != 32 || !key.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let n = out.len() as u32;
        out.entry(key.to_ascii_lowercase()).or_insert((tier.min(TIERS as u8 - 1), n));
    }
    out
}

victory_core::launch_var!("VICTORY_PREFETCH_ORDER", "", "The first-use order file for the pipeline prefetch (unset: none)");

fn order() -> &'static std::collections::HashMap<String, (u8, u32)> {
    static ORDER: OnceLock<std::collections::HashMap<String, (u8, u32)>> = OnceLock::new();
    ORDER.get_or_init(|| {
        let Some(path) = std::env::var_os("VICTORY_PREFETCH_ORDER").filter(|p| !p.is_empty()) else {
            return Default::default();
        };
        match std::fs::read_to_string(&path) {
            Ok(text) => {
                let order = parse_order(&text);
                tracing::info!(
                    file = %std::path::Path::new(&path).display(),
                    pipelines = order.len(),
                    first_scene = order.values().filter(|t| t.0 == 0).count(),
                    "prefetch order read: the first-scene set first (VICTORY_PREFETCH_ORDER)"
                );
                order
            }
            Err(e) => {
                tracing::warn!(file = %std::path::Path::new(&path).display(), error = %e, "prefetch order not read (VICTORY_PREFETCH_ORDER)");
                Default::default()
            }
        }
    })
}

fn tier_of(key: &str) -> u8 {
    order().get(key).map_or(NO_TIER, |t| t.0)
}

/// The prefetch's jobs by key, kept for the run; looked up under [`LIVE`].
static KEPT: Mutex<Option<std::collections::HashMap<String, Arc<Pending>>>> = Mutex::new(None);
/// Title pipelines given a job of the prefetch.
static ADOPTED: AtomicU64 = AtomicU64::new(0);
/// Whether the prefetch has started the tiers after the first-scene set.
static LATER_FED: AtomicBool = AtomicBool::new(false);
/// The prefetch: pipelines described, started by it, created by the title
/// before it came to them, described under another key than the book's.
static PREFETCH: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

/// The prefetch's job for `key`, if it has one.
fn kept(key: &str) -> Option<Arc<Pending>> {
    KEPT.lock().unwrap_or_else(|e| e.into_inner()).as_ref()?.get(key).cloned()
}

/// The job for a pipeline the prefetch described: its own if it has one for
/// the key, else the title's live one (created first), else `p`; kept for
/// the run, in `tier`. Whether it is new.
fn keep(p: Pending, tier: u8) -> (Arc<Pending>, bool) {
    let mut live = LIVE.lock().unwrap_or_else(|e| e.into_inner());
    let live = live.get_or_insert_default();
    let mut kept = KEPT.lock().unwrap_or_else(|e| e.into_inner());
    let kept = kept.get_or_insert_default();
    if let Some(job) = kept.get(&p.key) {
        return (job.clone(), false);
    }
    let (job, new) = match live.get(&p.key).and_then(std::sync::Weak::upgrade) {
        Some(alive) => (alive, false),
        None => {
            let job = Arc::new(p);
            live.insert(job.key.clone(), Arc::downgrade(&job));
            (job, true)
        }
    };
    set_tier(&job, tier);
    kept.insert(job.key.clone(), job.clone());
    (job, new)
}

/// The first-scene set this run: jobs known in it, and those made.
static SCENE: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// Puts `p` in `tier` (once; never one left out of the host).
fn set_tier(p: &Pending, tier: u8) {
    if tier == NO_TIER || p.left_out.is_some() {
        return;
    }
    if p.tier.compare_exchange(NO_TIER, tier, Ordering::Relaxed, Ordering::Relaxed).is_ok() && tier == 0 {
        SCENE[0].fetch_add(1, Ordering::Relaxed);
        count_scene_made(p);
    }
}

/// Counts `p` made in the first-scene set, once (after either its make or
/// its tier, whichever comes last).
fn count_scene_made(p: &Pending) {
    if p.tier.load(Ordering::Relaxed) != 0 || p.made.get().is_none() || p.scene_counted.swap(true, Ordering::Relaxed) {
        return;
    }
    let made = SCENE[1].fetch_add(1, Ordering::Relaxed) + 1;
    let at = WORLD_AT.load(Ordering::Relaxed);
    if at != 0 && made >= SCENE[0].load(Ordering::Relaxed) {
        static SAID: std::sync::Once = std::sync::Once::new();
        SAID.call_once(|| {
            tracing::info!(
                made,
                after_world_entry_s = now_us().saturating_sub(at) as f64 / 1e6,
                queued = WAITING.load(Ordering::Relaxed),
                "first-scene set all made (VICTORY_PREFETCH_ORDER)"
            );
        });
    }
}

/// (first-scene jobs known, of them not made yet).
fn scene_counts() -> (u64, u64) {
    let known = SCENE[0].load(Ordering::Relaxed);
    (known, known.saturating_sub(SCENE[1].load(Ordering::Relaxed)))
}

/// Whether the world has come and its first-scene set is all made.
fn scene_made_all() -> bool {
    let (known, left) = scene_counts();
    WORLD_AT.load(Ordering::Relaxed) != 0 && known > 0 && left == 0
}

/// At the title's first pipeline: the prefetch's thread (once).
fn prefetch() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let _ = now_us();
        if let Err(e) = std::thread::Builder::new().name("victory-pipeline-prefetch".into()).spawn(prefetch_run) {
            tracing::warn!(error = %e, "no pipeline prefetch (VICTORY_PIPELINE_PREFETCH)");
            LATER_FED.store(true, Ordering::Relaxed);
        }
    });
}

/// Starts those of `jobs` not made or queued yet; how many.
fn feed(jobs: &[Arc<Pending>]) -> u64 {
    let mut started = 0;
    for p in jobs {
        if p.left_out.is_some() || p.shaders.is_empty() || p.made.get().is_some() {
            continue;
        }
        if p.queue_state.load(Ordering::Relaxed) == NOT_QUEUED {
            started += 1;
        }
        start(p, if p.scene_input { REQUESTED } else { EARLY });
    }
    PREFETCH[1].fetch_add(started, Ordering::Relaxed);
    started
}

/// The tier a described pipeline goes in: its order's, the last one for a
/// key the order has not; all in one without an order file.
fn feed_tier(order: Option<(u8, u32)>, ordered: bool) -> usize {
    match (ordered, order) {
        (false, _) => 0,
        (true, Some((tier, _))) => usize::from(tier).min(TIERS - 1),
        (true, None) => TIERS - 1,
    }
}

fn prefetch_run() {
    // Below the title's loading threads while it reads the books.
    set_priority(windows::Win32::System::Threading::THREAD_PRIORITY_BELOW_NORMAL);
    let began = Instant::now();
    let wanted = super::library::early_keys();
    let dirs = prefetch_books(super::library::folder(), std::env::var("VICTORY_PREFETCH_BOOK").ok().as_deref());
    let (recipes, count) = super::known::recipes(&dirs, &wanted);
    let read_ms = began.elapsed().as_millis() as u64;
    let order = order();
    let ordered = !order.is_empty();
    let mut tiers: [Vec<(u32, usize, Arc<Pending>)>; TIERS] = Default::default();
    for (n, recipe) in recipes.into_iter().enumerate() {
        let p = Pending::new(recipe.shaders, recipe.graphics);
        if p.key != recipe.key {
            PREFETCH[3].fetch_add(1, Ordering::Relaxed);
        }
        let place = order.get(&p.key).copied();
        let tier = feed_tier(place, ordered);
        let (job, new) = keep(p, if ordered { tier as u8 } else { NO_TIER });
        if !new {
            PREFETCH[2].fetch_add(1, Ordering::Relaxed);
        }
        if tier > 0 {
            job.deferred.store(true, Ordering::Relaxed);
        }
        PREFETCH[0].fetch_add(1, Ordering::Relaxed);
        tiers[tier].push((place.map_or(u32::MAX, |p| p.1), n, job));
    }
    let tiers: Vec<Vec<Arc<Pending>>> = tiers
        .into_iter()
        .map(|mut t| {
            t.sort_by_key(|e| (e.0, e.1));
            t.into_iter().map(|e| e.2).collect()
        })
        .collect();
    let started = feed(&tiers[0]);
    let (scene_known, scene_left) = scene_counts();
    tracing::info!(
        books = count.books,
        wanted = wanted.len(),
        found = count.found,
        no_shader = count.no_shader,
        bad = count.bad,
        described = PREFETCH[0].load(Ordering::Relaxed),
        first_tier = tiers[0].len(),
        started,
        created_first = PREFETCH[2].load(Ordering::Relaxed),
        other_key = PREFETCH[3].load(Ordering::Relaxed),
        scene_known,
        scene_left,
        read_ms,
        ms = began.elapsed().as_millis() as u64,
        "pipeline prefetch: the early list described from the books and its first tier started (VICTORY_PIPELINE_PREFETCH)"
    );
    if !ordered {
        LATER_FED.store(true, Ordering::Relaxed);
        return;
    }
    // The later tiers once the first-scene set's quick pipelines are all
    // taken (its slow ones stay ahead of theirs: `Queue::slow_later`), at
    // most 5 minutes after.
    loop {
        std::thread::sleep(Duration::from_millis(250));
        let drained = QUEUE.lock().unwrap_or_else(|e| e.into_inner()).quick_prewarm_empty();
        if drained || began.elapsed() > Duration::from_secs(300) {
            break;
        }
    }
    LATER_FED.store(true, Ordering::Relaxed);
    let later: Vec<u64> = tiers[1..].iter().map(|t| feed(t)).collect();
    let (scene_known, scene_left) = scene_counts();
    tracing::info!(
        after_s = began.elapsed().as_secs_f64(),
        started = ?later,
        scene_known,
        scene_left,
        world_entered = WORLD_AT.load(Ordering::Relaxed) != 0,
        queued = WAITING.load(Ordering::Relaxed),
        "pipeline prefetch: later tiers started, the first-scene set's quick ones taken (VICTORY_PREFETCH_ORDER)"
    );
}

victory_core::launch_var!("VICTORY_PREFETCH_SLOW", "", "Known-slow pipelines made at once until world entry (0: no limit; unset: as VICTORY_PIPELINE_SLOW)");

/// `VICTORY_PREFETCH_SLOW=<n>` (unset: as before): known-slow pipelines at
/// once until world entry ([`WORLD_AT`], or the gate opening), 0 for no
/// limit; `VICTORY_PIPELINE_SLOW` after. Before the world the title is in
/// its logos and menus and the cores are idle: the slow compiles (compute
/// first) take them all, longest first.
fn prefetch_slow() -> Option<usize> {
    static N: OnceLock<Option<usize>> = OnceLock::new();
    *N.get_or_init(|| {
        let n = std::env::var("VICTORY_PREFETCH_SLOW").ok()?.trim().parse::<usize>().ok()?;
        let n = if n == 0 { usize::MAX } else { n };
        tracing::info!(slow_at_once = n, "slow pipelines at once until world entry (VICTORY_PREFETCH_SLOW)");
        Some(n)
    })
}

fn slow_limit_choice(prefetch: Option<usize>, before_world: bool, base: usize) -> usize {
    match prefetch {
        Some(n) if before_world => n,
        _ => base,
    }
}

fn slow_limit_now() -> usize {
    let before_world = WORLD_AT.load(Ordering::Relaxed) == 0 && GATE_OPENED.load(Ordering::Relaxed) == 0;
    // Gate level 3: every later loading screen too, at level 3.
    slow_limit_choice(prefetch_slow(), before_world || loading_now(), slow_limit())
}

/// [`now_us`] at world entry (0: not yet), the frame being counted and its
/// first requests.
static WORLD_AT: AtomicU64 = AtomicU64::new(0);
static FIRSTS: [AtomicU64; 2] = [AtomicU64::new(u64::MAX), AtomicU64::new(0)];

victory_core::launch_var!("VICTORY_WORLD_ENTRY_LINE", "", "The line at world entry: 1 (256 pipelines), or n (unset: no line)");

/// `VICTORY_WORLD_ENTRY_LINE=1` (or `=<n>`, unset: no line): the line at
/// world entry, the first frame whose draws ask for `n` (256 with 1)
/// pipelines for the first time (measured: 1,205 at the world's first
/// frame, never more than 30 in a menu frame).
fn world_line() -> Option<u64> {
    static N: OnceLock<Option<u64>> = OnceLock::new();
    *N.get_or_init(|| world_threshold(std::env::var("VICTORY_WORLD_ENTRY_LINE").ok().as_deref()))
}

fn world_threshold(spec: Option<&str>) -> Option<u64> {
    match spec.map(str::trim)?.parse::<u64>().ok()? {
        0 => None,
        1 => Some(256),
        n => Some(n),
    }
}

/// A draw on `frame` asked for a pipeline for the first time.
fn note_first_request(frame: u64) {
    note_scene_first(frame);
    if WORLD_AT.load(Ordering::Relaxed) != 0 {
        return;
    }
    let at = FIRSTS[0].load(Ordering::Relaxed);
    let n = if at != frame && FIRSTS[0].compare_exchange(at, frame, Ordering::Relaxed, Ordering::Relaxed).is_ok() {
        FIRSTS[1].store(1, Ordering::Relaxed);
        1
    } else {
        FIRSTS[1].fetch_add(1, Ordering::Relaxed) + 1
    };
    let threshold = world_line().unwrap_or(256);
    if n >= threshold && WORLD_AT.compare_exchange(0, now_us(), Ordering::Relaxed, Ordering::Relaxed).is_ok() {
        world_entered(frame);
    }
}

fn world_entered(frame: u64) {
    if world_line().is_none() {
        return;
    }
    let (known, left) = scene_counts();
    let ready = known - left;
    let queued = WAITING.load(Ordering::Relaxed);
    tracing::info!(
        frame,
        s = now_us() as f64 / 1e6,
        scene_ready = ready,
        scene_set = known,
        scene_listed = order().values().filter(|t| t.0 == 0).count(),
        queued,
        compiling = COMPILING.load(Ordering::Relaxed),
        prefetched = PREFETCH[0].load(Ordering::Relaxed),
        prefetch_started = PREFETCH[1].load(Ordering::Relaxed),
        adopted = ADOPTED.load(Ordering::Relaxed),
        later_started = LATER_FED.load(Ordering::Relaxed),
        jobs_done = JOBS_DONE.load(Ordering::Relaxed),
        drops_total = DROPS_TOTAL.load(Ordering::Relaxed),
        "pipelines ready at world entry: {ready} of {known} first-scene set, {queued} queued (VICTORY_WORLD_ENTRY_LINE)"
    );
}

victory_core::launch_var!("VICTORY_GATE_HOLES", "0", "In the world-entry gate only draws whose drop leaves a hole wait (1)");

/// `VICTORY_GATE_HOLES=1` (unset: every draw waits in the gate, as
/// PIPE-SPEED-1): in the world-entry gate only draws whose drop leaves a
/// hole wait ([`leaves_hole`]); those that only blend on top are dropped at
/// once.
fn gate_holes() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_GATE_HOLES").is_some_and(|v| v == "1"))
}

victory_core::launch_var!("VICTORY_GATE_UNTIL_SCENE", "0", "The world-entry gate also closes once the first scene's pipelines are made (1)");

/// `VICTORY_GATE_UNTIL_SCENE=1` (unset: its seconds, as PIPE-SPEED-1): the
/// gate also closes once the first-scene set is all made.
fn gate_until_scene() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_GATE_UNTIL_SCENE").is_some_and(|v| v == "1"))
}

/// Whether a draw dropped for want of this pipeline leaves a hole: compute
/// (its results feed others: skinning, light tiles), depth-only and opaque
/// draws do; one whose every target blends does not.
fn leaves_hole(graphics: Option<&GraphicsState>) -> bool {
    graphics.is_none_or(|g| !g.only_blends())
}

/// What a pipeline waited for in the gate is: compute, depth only, opaque
/// or blending.
fn gate_class(graphics: Option<&GraphicsState>) -> &'static str {
    match graphics {
        None => "compute",
        Some(g) if g.targets.NumRenderTargets == 0 => "depth",
        Some(g) if g.only_blends() => "blend",
        Some(_) => "opaque",
    }
}

/// Per pipeline waited for in the gate: (waits, µs, made, class, shaders).
type GateWaits = std::collections::HashMap<String, (u64, u64, bool, &'static str, String)>;
static GATE_WAITS: Mutex<Option<GateWaits>> = Mutex::new(None);

fn note_gate_wait(p: &Pending, us: u64) {
    let mut waits = GATE_WAITS.lock().unwrap_or_else(|e| e.into_inner());
    let waits = waits.get_or_insert_default();
    if waits.len() >= 8192 && !waits.contains_key(&p.key) {
        return;
    }
    let e = waits.entry(p.key.clone()).or_insert_with(|| (0, 0, false, gate_class(p.graphics.as_deref()), hashes(p)));
    e.0 += 1;
    e.1 += us;
    e.2 = p.made.get().is_some();
}

/// The gate's waits by pipeline, most time first, in one line: every 10 s
/// while it is open, and when it closes (`last`).
fn log_gate_waits(last: bool) {
    static AT: AtomicU64 = AtomicU64::new(0);
    let now = now_us();
    let at = AT.load(Ordering::Relaxed);
    if !last && (now.saturating_sub(at) < 10_000_000 || AT.compare_exchange(at, now, Ordering::Relaxed, Ordering::Relaxed).is_err()) {
        return;
    }
    let waits = GATE_WAITS.lock().unwrap_or_else(|e| e.into_inner());
    let Some(waits) = waits.as_ref() else { return };
    let mut by_class: std::collections::BTreeMap<&str, (u64, u64)> = Default::default();
    for e in waits.values() {
        let c = by_class.entry(e.3).or_default();
        c.0 += 1;
        c.1 += e.1 / 1000;
    }
    let mut top: Vec<_> = waits.values().collect();
    top.sort_by(|a, b| b.1.cmp(&a.1));
    let top: Vec<String> = top
        .iter()
        .take(12)
        .map(|e| format!("{} {} {}ms/{}{}", e.3, e.4, e.1 / 1000, e.0, if e.2 { "" } else { " not made" }))
        .collect();
    tracing::info!(
        pipelines = waits.len(),
        by_class = ?by_class,
        last,
        top = %top.join("; "),
        "world-entry gate waited for (class pipelines/ms; most ms first: class shaders ms/waits)"
    );
}

// Gate (`gate_always`, `VICTORY_GATE_ALWAYS`). On the console a
// pipeline the title creates is usable at its first draw and a draw is never
// skipped for it. The world-entry gate
// kept that promise only once, so on a cold cache the first frames of a new
// area or a cutscene still lost their shadow casters and heads. With the
// switch a draw whose drop leaves a hole waits at any time (bounded per
// frame), its pipeline goes to the front of the build queue, and a draw that
// only blends on top is dropped at once so it never takes the holes' time.

/// What a draw dropped for want of its pipeline leaves out.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
enum Hole {
    /// A dispatch: what it writes feeds later passes (skinning, light tiles).
    Compute = 0,
    /// Depth only, with a depth bias: a shadow map or cascade caster.
    Shadow = 1,
    /// Depth only, no bias: a depth pre-pass or an occluder.
    Depth = 2,
    /// Colour that replaces what is there, or a blend that writes depth.
    Opaque = 3,
    /// Neither colour nor depth (stencil, queries): kept as a hole to be safe.
    Other = 4,
    /// Only blends on top of what is there: no hole.
    Blend = 5,
}

const HOLES: usize = 6;
const HOLE_NAMES: [&str; HOLES] = ["compute", "shadow", "depth", "opaque", "other", "blend"];

/// The [`Hole`] of a pipeline (`None`: compute). Unlike [`leaves_hole`]
/// (`VICTORY_GATE_HOLES` without this switch), a blend that writes depth
/// (hair, foliage cards), one that throws the target away and targets bound
/// with every channel masked off (a depth or shadow pass) are holes
/// ([`GraphicsState::adds_on_top`]).
fn hole_class(graphics: Option<&GraphicsState>) -> Hole {
    let Some(g) = graphics else { return Hole::Compute };
    if g.adds_on_top() {
        return Hole::Blend;
    }
    match (g.writes_colour(), g.writes_depth()) {
        (false, true) if g.depth_biased() => Hole::Shadow,
        (false, true) => Hole::Depth,
        (false, false) => Hole::Other,
        (true, _) => Hole::Opaque,
    }
}

/// The frame budget of the holes' waits outside the world-entry gate: the
/// gate's (`VICTORY_FIRST_FRAMES_WAIT`), else 250 ms.
fn always_budget() -> Duration {
    Duration::from_millis(gate().map_or(250, |g| g.frame_ms))
}

/// Per [`Hole`], since the last [`gate_tick`] line: waits, µs waited, waits
/// that ended with the pipeline made, draws dropped (past the budget, or at
/// once for [`Hole::Blend`]).
static ALWAYS: [[AtomicU64; 4]; HOLES] = [const { [const { AtomicU64::new(0) }; 4] }; HOLES];
/// The same for the open scene ([`scene_open`]).
static SCENE_WAITS: [[AtomicU64; 4]; HOLES] = [const { [const { AtomicU64::new(0) }; 4] }; HOLES];
/// Since the last line: pipelines taken from [`Queue::holes`], and of them
/// those taken past the memory policy's worker limit.
static HOLE_LANE: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// Counts a draw of `class`: waited `waited_us` (`None`: not at all), its
/// pipeline then made or not, the draw dropped or not.
fn note_always(class: usize, waited_us: Option<u64>, made: bool, dropped: bool) {
    let add = |to: &[AtomicU64; 4]| {
        if let Some(us) = waited_us {
            to[0].fetch_add(1, Ordering::Relaxed);
            to[1].fetch_add(us, Ordering::Relaxed);
        }
        to[2].fetch_add(u64::from(made), Ordering::Relaxed);
        to[3].fetch_add(u64::from(dropped), Ordering::Relaxed);
    };
    let class = class.min(HOLES - 1);
    add(&ALWAYS[class]);
    if SCENE_ON.load(Ordering::Relaxed) {
        add(&SCENE_WAITS[class]);
        let now = now_us();
        if scene_due(now) {
            scene_close(now, "its seconds");
        }
    }
}

/// `gate_always`: the wait of a draw whose pipeline is still being made.
/// A blend is dropped at once. A hole puts its pipeline at the front of the
/// build queue and waits within `budget` a frame (the gate's while it is
/// open), shared by all threads, in `pools[0]`; with `mode` 2 a pipeline
/// known to take long waits in `pools[1]` within a quarter of it. Unlike
/// `VICTORY_PIPELINE_WAIT_ONCE` it waits again on every frame.
fn wait_always(p: &Arc<Pending>, frame: u64, gate: Option<Duration>, mode: u8, budget: Duration, pools: [usize; 2]) {
    let class = usize::from(p.hole).min(HOLES - 1);
    if class == Hole::Blend as usize {
        if gate.is_some() {
            GATE[3].fetch_add(1, Ordering::Relaxed);
        }
        note_always(class, None, false, true);
        return;
    }
    hole_first(p);
    let budget = gate.unwrap_or(budget);
    let slow = mode >= 2 && super::library::slow(&p.key);
    let (pool, budget) = if slow { (pools[1], budget / 4) } else { (pools[0], budget) };
    let began = Instant::now();
    wait_with_budget(p, frame, pool, budget);
    let us = began.elapsed().as_micros() as u64;
    let made = p.made.get().is_some();
    note_always(class, Some(us), made, !made);
    if gate.is_some() {
        GATE[0].fetch_add(1, Ordering::Relaxed);
        GATE[1].fetch_add(u64::from(made), Ordering::Relaxed);
        GATE[2].fetch_add(us, Ordering::Relaxed);
        note_gate_wait(p, us);
    }
}

/// Puts a requested pipeline a hole waits for in [`Queue::holes`] (once).
fn hole_first(p: &Arc<Pending>) {
    if p.in_holes.load(Ordering::Relaxed) || p.queue_state.load(Ordering::Relaxed) != REQUESTED {
        return;
    }
    let mut queue = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
    if queue.push_hole(p, now_us()) {
        AVAILABLE.notify_all();
    }
}

/// A scene starts at a frame whose draws ask for this many pipelines for
/// the first time: the world's first frame asked for 1,061, a new area or
/// cutscene for 30-90 (cold run of 30 Nov), menu frames for fewer.
const SCENE_FIRSTS: u64 = 32;
/// Its line comes this long after its start, or at the next one's.
const SCENE_WINDOW_US: u64 = 10_000_000;
/// A scene starts no sooner than this after the one before.
const SCENE_GAP_US: u64 = 3_000_000;

/// The frame whose first requests are being counted, and their count.
static SCENE_FIRST: [AtomicU64; 2] = [AtomicU64::new(u64::MAX), AtomicU64::new(0)];
/// Whether a scene's window is open, since when ([`now_us`]), its frame, and
/// the first requests in it.
static SCENE_ON: AtomicBool = AtomicBool::new(false);
static SCENE_AT: AtomicU64 = AtomicU64::new(0);
static SCENE_FRAME: AtomicU64 = AtomicU64::new(0);
static SCENE_FIRSTS_IN: AtomicU64 = AtomicU64::new(0);
/// Taken while a scene opens or closes.
static SCENE_LOCK: Mutex<()> = Mutex::new(());
/// Whether the open scene began under a load hold (`gate_always=3`).
static SCENE_HELD: AtomicBool = AtomicBool::new(false);

/// Whether the `n`th first request of a frame starts a scene, `since_us`
/// after the last one began (`None`: none yet).
fn scene_starts(n: u64, since_us: Option<u64>) -> bool {
    n == SCENE_FIRSTS && since_us.is_none_or(|s| s >= SCENE_GAP_US)
}

/// `gate_always`: a draw on `frame` asked for a pipeline for the first time.
fn note_scene_first(frame: u64) {
    if crate::perf::gate_always() == 0 {
        return;
    }
    if SCENE_ON.load(Ordering::Relaxed) {
        SCENE_FIRSTS_IN.fetch_add(1, Ordering::Relaxed);
    }
    let at = SCENE_FIRST[0].load(Ordering::Relaxed);
    let n = if at != frame && SCENE_FIRST[0].compare_exchange(at, frame, Ordering::Relaxed, Ordering::Relaxed).is_ok() {
        SCENE_FIRST[1].store(1, Ordering::Relaxed);
        1
    } else {
        SCENE_FIRST[1].fetch_add(1, Ordering::Relaxed) + 1
    };
    // Gate level 3: the frame's first new pipeline after a loading screen opens
    // the hold before any of its draws waits; Gate level 3 (b): at any new
    // pipeline, a hold past its tail closes first, and the world's first
    // frame and the streaming in after a load open one too.
    if crate::perf::gate_always() >= 3 {
        hold_first_request(frame, n);
    }
    if n == SCENE_FIRSTS {
        scene_open(frame, now_us());
    }
}

fn scene_open(frame: u64, now: u64) {
    let _held = SCENE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let last = SCENE_AT.load(Ordering::Relaxed);
    if !scene_starts(SCENE_FIRSTS, (last != 0).then(|| now.saturating_sub(last))) {
        return;
    }
    if SCENE_ON.load(Ordering::Relaxed) {
        scene_line(now, "the next scene began");
    }
    SCENE_AT.store(now, Ordering::Relaxed);
    SCENE_FRAME.store(frame, Ordering::Relaxed);
    SCENE_FIRSTS_IN.store(SCENE_FIRSTS, Ordering::Relaxed);
    SCENE_HELD.store(HOLD_ON.load(Ordering::Relaxed), Ordering::Relaxed);
    SCENE_ON.store(true, Ordering::Relaxed);
}

/// Whether the open scene's window has passed at `now`; one that began under
/// a load hold stays open while the hold does (its line then has it all).
fn scene_due(now: u64) -> bool {
    now.saturating_sub(SCENE_AT.load(Ordering::Relaxed)) >= SCENE_WINDOW_US
        && !(SCENE_HELD.load(Ordering::Relaxed) && HOLD_ON.load(Ordering::Relaxed))
}

fn scene_close(now: u64, why: &str) {
    let _held = SCENE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if SCENE_ON.swap(false, Ordering::Relaxed) {
        scene_line(now, why);
    }
}

/// Takes the counts of `of`: per class "class waits/ms (made, dropped)"
/// (classes with none left out), and the totals.
fn class_text(of: &[[AtomicU64; 4]; HOLES]) -> (String, [[u64; 4]; HOLES]) {
    let mut each = [[0u64; 4]; HOLES];
    let mut text = Vec::new();
    for ((name, c), v) in HOLE_NAMES.iter().zip(of).zip(&mut each) {
        *v = [0, 1, 2, 3].map(|i| c[i].swap(0, Ordering::Relaxed));
        if v.iter().any(|&n| n != 0) {
            text.push(format!("{name} {}/{}ms ({} made, {} dropped)", v[0], v[1] / 1000, v[2], v[3]));
        }
    }
    (text.join("; "), each)
}

/// Sums the classes of `each`, the blends left out or not.
fn class_sum(each: &[[u64; 4]; HOLES], holes_only: bool) -> [u64; 4] {
    let mut all = [0u64; 4];
    for (class, v) in each.iter().enumerate() {
        if holes_only && class == Hole::Blend as usize {
            continue;
        }
        for i in 0..4 {
            all[i] += v[i];
        }
    }
    all
}

/// The open scene's line (under [`SCENE_LOCK`]); its counts start again.
fn scene_line(now: u64, why: &str) {
    let (by_class, each) = class_text(&SCENE_WAITS);
    let holes = class_sum(&each, true);
    let blend_dropped = each[Hole::Blend as usize][3];
    tracing::info!(
        frame = SCENE_FRAME.load(Ordering::Relaxed),
        first_requests = SCENE_FIRSTS_IN.load(Ordering::Relaxed),
        window_s = now.saturating_sub(SCENE_AT.load(Ordering::Relaxed)) as f64 / 1e6,
        made = holes[2],
        by_class = %by_class,
        queued = WAITING.load(Ordering::Relaxed),
        load_hold = SCENE_HELD.load(Ordering::Relaxed),
        why,
        "scene start: {} hole draws waited {} ms, {blend_dropped} dropped (non-hole); {} hole draws dropped past the budget (VICTORY_GATE_ALWAYS)",
        holes[0],
        holes[1] / 1000,
        holes[3]
    );
}

/// At every frame line (about 5 s, `crate::host`): `gate_always`'s waits by
/// class since the last line, if any; closes a scene whose window has passed.
pub(crate) fn gate_tick() {
    let now = now_us();
    hold_tick(now);
    if SCENE_ON.load(Ordering::Relaxed) && scene_due(now) {
        scene_close(now, "its seconds");
    }
    let (by_class, each) = class_text(&ALWAYS);
    let holes = class_sum(&each, true);
    let lane = [0, 1].map(|i| HOLE_LANE[i].swap(0, Ordering::Relaxed));
    let blend_dropped = each[Hole::Blend as usize][3];
    if holes.iter().all(|&n| n == 0) && blend_dropped == 0 && lane == [0, 0] {
        return;
    }
    tracing::info!(
        mode = crate::perf::gate_always(),
        budget_ms = always_budget().as_millis() as u64,
        waits = holes[0],
        waited_ms = holes[1] / 1000,
        made = holes[2],
        dropped_past_budget = holes[3],
        blend_dropped,
        hole_lane_claims = lane[0],
        past_memory_limit = lane[1],
        queued = WAITING.load(Ordering::Relaxed),
        "hole draws waited for their pipelines since the last line (VICTORY_GATE_ALWAYS; class waits/ms): {by_class}"
    );
}

// Gate level 3 (`gate_always=3`): the load hold. The console never shows a
// draw without its pipeline: a pipeline the title created is usable at its
// first draw, and a slow driver compile pauses the game instead of skipping
// the draw. Within a 250 ms
// frame budget a cold world entry still dropped ~3,000 hole draws (missing
// heads and shadows). Level 3 holds the first frames after a load transition
// (the player still sees the loading or fade screen) until every hole draw
// has its pipeline: no frame budget, only safety limits.
//
// - A load transition: the first draw that asks for a new pipeline on a frame
//   that follows at least `quiet_us` of frames with at most `quiet_draws`
//   pipeline lookups each (a loading screen draws 4-10 a frame, the world
//   2,000-8,000). A camera or cutscene cut in the world has busy frames just
//   before it: it stays at level 2 (budgeted), so the picture never freezes
//   in play.
// - Gate level 3 (b) (run 025444: world entry was not held). Every new pipeline
//   first closes a hold whose tail or cap has passed, then looks for a load
//   transition; any new pipeline of the frame may open it, not only the
//   first. Also a load: the world's first frame (`burst`, 256 new pipelines
//   in one frame) at the first entry or within `recent_us` of a loading
//   screen's end (a loading screen whose last frames were busy). For
//   `settle_us` after a load began (60 s, never past its cap) a frame with
//   `scene` (8) new pipelines opens a hold again: the world streaming in
//   after the load (the old 6 s and 12 s staircase). Such holds share the
//   load's cap (60 s in all). After that, cuts are level 2 again.
// - Limits. The console sets no GPU or hang time-out for a console title, but the
//   title has its own: a frame over 30 s ended a run (decision 0007), and
//   certification fails a static screen over 20 s. So one continuous stall
//   (waits with less than `gap_us` of free running between them) is cut at
//   `stall_us` (20 s): the frame goes out with what is missing, the title
//   runs `rest_us` at level 2, then holds again. The wait is on the CPU before
//   the draw is recorded: no GPU work is outstanding while we wait, so neither
//   the host's TDR nor a GPU fence time-out can trip. A hold ends `tail_us`
//   after its last wait, or at `cap_us` (60 s) after it began, which falls
//   back to level 2 until the world has drawn a busy frame again.

/// The load hold's settings ([`hold_cfg`]).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct HoldCfg {
    /// `VICTORY_GATE_MAX_S` (60, 1 to 600): the most a hold lasts.
    cap_us: u64,
    /// `VICTORY_GATE_HOLD_FRAME_S` (20, 1 to 25): the longest stall.
    stall_us: u64,
    /// After a stall cut, this long at level 2 before holding again.
    rest_us: u64,
    /// Free running between two waits that starts a new stall.
    gap_us: u64,
    /// `VICTORY_GATE_HOLD_TAIL_S` (2, 0 to 30): a hold ends this long after
    /// its last wait.
    tail_us: u64,
    /// `VICTORY_GATE_LOAD_DRAWS` (500): a frame with at most this many
    /// pipeline lookups is quiet.
    quiet_draws: u64,
    /// `VICTORY_GATE_LOAD_QUIET_MS` (1000): quiet frames for this long make
    /// the next new pipeline a load transition.
    quiet_us: u64,
    /// Gate level 3 (b) `VICTORY_GATE_LOAD_FIRSTS` (256, 32 to 100,000): a frame
    /// asking for this many new pipelines is the world's first frame (1,061
    /// to 1,205 measured; a menu frame never more than 30). It opens a load at
    /// the first world entry, or within `recent_us` of a loading screen.
    burst: u64,
    /// `VICTORY_GATE_LOAD_RECENT_MS` (5000, 0 to 60,000): how long after the
    /// end of a loading screen such a frame still counts as its end.
    recent_us: u64,
    /// `VICTORY_GATE_LOAD_SETTLE_S` (60, 0 to 600; never past the cap): how
    /// long after a load began a frame asking for `scene` new pipelines holds
    /// again (the world streaming in after it; 0: never).
    settle_us: u64,
    /// `VICTORY_GATE_LOAD_SCENE` (8, 1 to 256): new pipelines in one frame
    /// that hold again within `settle_us`.
    scene: u64,
}

fn hold_cfg_from(var: impl Fn(&str) -> Option<String>) -> HoldCfg {
    let num = |name: &str, unset: u64, lo: u64, hi: u64| {
        var(name).and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(unset).clamp(lo, hi)
    };
    HoldCfg {
        cap_us: num("VICTORY_GATE_MAX_S", 60, 1, 600) * 1_000_000,
        stall_us: num("VICTORY_GATE_HOLD_FRAME_S", 20, 1, 25) * 1_000_000,
        rest_us: 1_000_000,
        gap_us: 250_000,
        tail_us: num("VICTORY_GATE_HOLD_TAIL_S", 2, 0, 30) * 1_000_000,
        quiet_draws: num("VICTORY_GATE_LOAD_DRAWS", 500, 0, 1_000_000),
        quiet_us: num("VICTORY_GATE_LOAD_QUIET_MS", 1000, 100, 60_000) * 1000,
        burst: num("VICTORY_GATE_LOAD_FIRSTS", 256, 32, 100_000),
        recent_us: num("VICTORY_GATE_LOAD_RECENT_MS", 5000, 0, 60_000) * 1000,
        settle_us: num("VICTORY_GATE_LOAD_SETTLE_S", 60, 0, 600) * 1_000_000,
        scene: num("VICTORY_GATE_LOAD_SCENE", 8, 1, 256),
    }
}

fn hold_cfg() -> HoldCfg {
    static CFG: OnceLock<HoldCfg> = OnceLock::new();
    *CFG.get_or_init(|| {
        let c = hold_cfg_from(|name| std::env::var(name).ok());
        tracing::info!(
            cap_s = c.cap_us / 1_000_000,
            stall_s = c.stall_us / 1_000_000,
            tail_s = c.tail_us / 1_000_000,
            quiet_draws = c.quiet_draws,
            quiet_ms = c.quiet_us / 1000,
            world_firsts = c.burst,
            recent_ms = c.recent_us / 1000,
            settle_s = c.settle_us / 1_000_000,
            settle_firsts = c.scene,
            "load hold armed: after a loading or fade screen hole draws wait for their pipelines with no frame budget (VICTORY_GATE_ALWAYS=3)"
        );
        c
    })
}

/// Pipeline lookups (draws and dispatches) per frame ([`note_lookup`]): the
/// frame being counted and its count; the count of the last frame finished;
/// [`now_us`] of the last busy frame finished (0: none yet).
static LOOK: [AtomicU64; 2] = [AtomicU64::new(u64::MAX), AtomicU64::new(0)];
static LOOK_LAST: AtomicU64 = AtomicU64::new(0);
static LOOK_BUSY_AT: AtomicU64 = AtomicU64::new(0);

/// A pipeline lookup on `frame` (level 3 only).
fn note_lookup(frame: u64) {
    let at = LOOK[0].load(Ordering::Relaxed);
    if at != frame && LOOK[0].compare_exchange(at, frame, Ordering::Relaxed, Ordering::Relaxed).is_ok() {
        let n = LOOK[1].swap(1, Ordering::Relaxed);
        let now = now_us();
        // The first count (at launch, or the switch just set live): no
        // history yet, so quiet has to be seen from now on.
        let _ = LOOK_BUSY_AT.compare_exchange(0, now, Ordering::Relaxed, Ordering::Relaxed);
        if at != u64::MAX {
            let mut sig = LoadSig::now();
            if sig.frame_done(n, now, &hold_cfg()) {
                LOOK_BUSY_AT.store(sig.busy_at, Ordering::Relaxed);
                QUIET_END_AT.store(sig.quiet_end_at, Ordering::Relaxed);
                HOLD_REARM.store(true, Ordering::Relaxed);
            }
            LOOK_LAST.store(n, Ordering::Relaxed);
        }
        return;
    }
    LOOK[1].fetch_add(1, Ordering::Relaxed);
}

/// Whether the title is at a load transition at `now`: the last frame it
/// finished was quiet and no busy one finished for `quiet_us`.
fn quiet_at(last_count: u64, busy_at: u64, now: u64, cfg: &HoldCfg) -> bool {
    busy_at != 0 && last_count <= cfg.quiet_draws && now.saturating_sub(busy_at) >= cfg.quiet_us
}

fn quiet_now(now: u64) -> bool {
    quiet_at(LOOK_LAST.load(Ordering::Relaxed), LOOK_BUSY_AT.load(Ordering::Relaxed), now, &hold_cfg())
}

/// Gate level 3 (b): [`now_us`] when the last quiet run of at least `quiet_us`
/// ended (its first busy frame finished; 0: none yet), and when the load
/// being held began (0: none yet).
static QUIET_END_AT: AtomicU64 = AtomicU64::new(0);
static LOAD_AT: AtomicU64 = AtomicU64::new(0);

/// Why a hold opens (its line's `opened_by`).
const BY_QUIET: &str = "a loading screen";
const BY_BURST: &str = "the world's first frame";
const BY_SETTLE: &str = "streaming in after a load";

/// Gate level 3 (b): what tells a load transition, read together ([`LoadSig::now`]).
/// Batch4 opened a hold only at a frame's first new pipeline and only if no
/// hold was on: a menu moment's hold whose tail had passed (it was closed
/// lazily, at the next hole wait or 5 s frame line) still counted as on at
/// the world's first frame, then closed at that frame's first hole wait, and
/// the next frame was busy, so world entry was never held (run 025444).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct LoadSig {
    /// Lookups of the last frame finished; the last busy frame's end.
    last: u64,
    busy_at: u64,
    quiet_end_at: u64,
    /// The load being held (0: none), cap and settle counted from it.
    load_at: u64,
    /// False after a cap was hit, until a busy frame.
    rearm: bool,
    /// The world was entered once (`WORLD_AT`).
    world: bool,
}

impl LoadSig {
    fn now() -> LoadSig {
        LoadSig {
            last: LOOK_LAST.load(Ordering::Relaxed),
            busy_at: LOOK_BUSY_AT.load(Ordering::Relaxed),
            quiet_end_at: QUIET_END_AT.load(Ordering::Relaxed),
            load_at: LOAD_AT.load(Ordering::Relaxed),
            rearm: HOLD_REARM.load(Ordering::Relaxed),
            world: WORLD_AT.load(Ordering::Relaxed) != 0,
        }
    }

    /// A frame with `n` lookups finished at `now`; true if it was busy. The
    /// first busy frame after quiet ones for `quiet_us` ends a loading
    /// screen (not one after a long busy frame: a held frame in the world).
    fn frame_done(&mut self, n: u64, now: u64, cfg: &HoldCfg) -> bool {
        let was_quiet = self.last <= cfg.quiet_draws;
        self.last = n;
        if n <= cfg.quiet_draws {
            return false;
        }
        if was_quiet && self.busy_at != 0 && now.saturating_sub(self.busy_at) >= cfg.quiet_us {
            self.quiet_end_at = now;
        }
        self.busy_at = now;
        self.rearm = true;
        true
    }

    /// Whether the `n`th new pipeline of a frame at `now` opens a hold (no
    /// hold being on): why, and where its cap counts from. A new load: after
    /// a loading screen (quiet frames, as batch4), or the world's first frame
    /// (`burst` new pipelines) at the first entry or within `recent_us` of a
    /// loading screen's end. Within `settle_us` of a load: a frame with
    /// `scene` new pipelines (the world streaming in), its cap shared.
    fn opens(&self, n: u64, now: u64, cfg: &HoldCfg) -> Option<(&'static str, u64)> {
        if !self.rearm {
            return None;
        }
        if quiet_at(self.last, self.busy_at, now, cfg) {
            return Some((BY_QUIET, now));
        }
        let settling = self.load_at != 0 && now < self.load_at.saturating_add(cfg.settle_us.min(cfg.cap_us));
        if settling && (n == cfg.scene || n == cfg.burst) {
            return Some((BY_SETTLE, self.load_at));
        }
        let after_loading = !self.world || (self.quiet_end_at != 0 && now.saturating_sub(self.quiet_end_at) <= cfg.recent_us);
        (n == cfg.burst && after_loading).then_some((BY_BURST, now))
    }
}

/// What a hole draw does under the load hold ([`Hold::begin`]).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Begin {
    /// No hold: level 2.
    Off,
    /// Wait until the pipeline is made or until this [`now_us`].
    Wait(u64),
    /// Resting after a stall cut: level 2 for now.
    Budget,
    /// The hold ends here (why): level 2.
    Closed(&'static str),
}

/// What a new pipeline does to the hold ([`Hold::step`]).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Step {
    /// Nothing changes.
    Stay,
    /// The hold's tail or cap has passed: close it (why), then step again.
    Close(&'static str),
    /// A hold opened (why).
    Opened(&'static str),
}

/// The load hold's state and counts; under [`HOLD`].
#[derive(Debug)]
struct Hold {
    on: bool,
    /// [`now_us`] when it opened; its frame; the quiet before it.
    at: u64,
    frame: u64,
    quiet_us: u64,
    /// Gate level 3 (b): where its cap counts from (the load it belongs to: a hold
    /// that opens again while the world streams in shares its load's cap),
    /// and why it opened.
    cap_at: u64,
    by: &'static str,
    /// [`JOBS_DONE`] when it opened.
    jobs_at: u64,
    /// The current stall's start (0: none), the end of a rest, the end of
    /// the last wait, waits in progress.
    stall_at: u64,
    rest_until: u64,
    last_end: u64,
    active: u32,
    /// Hole draws that waited, µs waited (summed over threads), those whose
    /// pipeline was made, those dropped at a limit; stalls cut; waits sent
    /// to level 2 while resting; first requests while on.
    waits: u64,
    waited_us: u64,
    made: u64,
    dropped: u64,
    cuts: u64,
    budgeted: u64,
    firsts: u64,
    /// The frame whose waits are being spanned, from its first wait; the
    /// longest such span.
    span_frame: u64,
    span_from: u64,
    longest_us: u64,
    cap_hit: bool,
}

impl Hold {
    const IDLE: Hold = Hold {
        on: false,
        at: 0,
        frame: 0,
        quiet_us: 0,
        cap_at: 0,
        by: BY_QUIET,
        jobs_at: 0,
        stall_at: 0,
        rest_until: 0,
        last_end: 0,
        active: 0,
        waits: 0,
        waited_us: 0,
        made: 0,
        dropped: 0,
        cuts: 0,
        budgeted: 0,
        firsts: 0,
        span_frame: 0,
        span_from: 0,
        longest_us: 0,
        cap_hit: false,
    };

    fn open(&mut self, now: u64, frame: u64, quiet_us: u64, jobs: u64) {
        *self = Hold { on: true, at: now, frame, quiet_us, cap_at: now, jobs_at: jobs, ..Hold::IDLE };
    }

    /// A new pipeline (the `n`th of `frame`) at `now`: a hold whose tail or
    /// cap has passed is to close first (batch4 left it on until the next
    /// hole wait, which hid world entry); with none on, `sig` may open one.
    fn step(&mut self, sig: &LoadSig, n: u64, now: u64, frame: u64, jobs: u64, cfg: &HoldCfg) -> Step {
        if self.on {
            return self.idle(now, cfg).map_or(Step::Stay, Step::Close);
        }
        let Some((by, cap_at)) = sig.opens(n, now, cfg) else { return Step::Stay };
        self.open(now, frame, now.saturating_sub(sig.busy_at), jobs);
        self.cap_at = cap_at;
        self.by = by;
        Step::Opened(by)
    }

    /// Ends it; true if it was on.
    fn close(&mut self) -> bool {
        std::mem::replace(&mut self.on, false)
    }

    fn begin(&mut self, now: u64, cfg: &HoldCfg) -> Begin {
        if !self.on {
            return Begin::Off;
        }
        if now >= self.cap_at.saturating_add(cfg.cap_us) {
            self.cap_hit = true;
            return Begin::Closed("its cap (VICTORY_GATE_MAX_S)");
        }
        if let Some(why) = self.idle(now, cfg) {
            return Begin::Closed(why);
        }
        if now < self.rest_until {
            self.budgeted += 1;
            return Begin::Budget;
        }
        if self.stall_at == 0 || (self.active == 0 && now.saturating_sub(self.last_end) >= cfg.gap_us) {
            self.stall_at = now;
        }
        let stall_end = self.stall_at.saturating_add(cfg.stall_us);
        if now >= stall_end {
            self.stall_at = 0;
            self.rest_until = now + cfg.rest_us;
            self.cuts += 1;
            self.budgeted += 1;
            return Begin::Budget;
        }
        self.active += 1;
        self.waits += 1;
        Begin::Wait(stall_end.min(self.cap_at.saturating_add(cfg.cap_us)))
    }

    fn end(&mut self, now: u64, began: u64, frame: u64, made: bool) {
        self.active = self.active.saturating_sub(1);
        self.last_end = self.last_end.max(now);
        self.waited_us += now.saturating_sub(began);
        self.made += u64::from(made);
        self.dropped += u64::from(!made);
        if frame != self.span_frame || self.span_from == 0 {
            self.span_frame = frame;
            self.span_from = began;
        }
        self.span_from = self.span_from.min(began);
        self.longest_us = self.longest_us.max(now.saturating_sub(self.span_from));
    }

    /// At a frame line: whether it is to end (why), with no wait in progress.
    fn idle(&mut self, now: u64, cfg: &HoldCfg) -> Option<&'static str> {
        if !self.on || self.active != 0 {
            return None;
        }
        if now >= self.cap_at.saturating_add(cfg.cap_us) {
            self.cap_hit = true;
            return Some("its cap (VICTORY_GATE_MAX_S)");
        }
        (now.saturating_sub(self.last_end.max(self.at)) >= cfg.tail_us).then_some("no hole draw waited for its tail")
    }
}

static HOLD: Mutex<Hold> = Mutex::new(Hold::IDLE);
/// [`Hold::on`], read without the lock.
static HOLD_ON: AtomicBool = AtomicBool::new(false);
/// False after a hold reached its cap, until a busy frame was drawn: no new
/// hold meanwhile.
static HOLD_REARM: AtomicBool = AtomicBool::new(true);
/// Holds that ended with nothing to say (no wait), since the last line.
static HOLD_SMALL: AtomicU64 = AtomicU64::new(0);

fn hold_lock() -> std::sync::MutexGuard<'static, Hold> {
    HOLD.lock().unwrap_or_else(|e| e.into_inner())
}

/// Level 3, the `n`th draw of `frame` that asks for a new pipeline: closes a
/// hold whose tail or cap has passed and opens one at a load transition
/// ([`LoadSig::opens`]); counts it in the hold that is on.
fn hold_first_request(frame: u64, n: u64) {
    let now = now_us();
    let cfg = hold_cfg();
    if !HOLD_ON.load(Ordering::Relaxed) && LoadSig::now().opens(n, now, &cfg).is_none() {
        return;
    }
    let mut h = hold_lock();
    hold_step(&mut h, n, now, frame, &cfg);
    if h.on {
        h.firsts += 1;
    }
}

/// Under the hold's lock: [`Hold::step`] until nothing changes; true if a
/// hold opened.
fn hold_step(h: &mut Hold, n: u64, now: u64, frame: u64, cfg: &HoldCfg) -> bool {
    loop {
        match h.step(&LoadSig::now(), n, now, frame, JOBS_DONE.load(Ordering::Relaxed), cfg) {
            Step::Stay => return false,
            Step::Close(why) => hold_close(h, now, why),
            Step::Opened(by) => {
                if by != BY_SETTLE {
                    LOAD_AT.store(now, Ordering::Relaxed);
                }
                HOLD_ON.store(true, Ordering::Relaxed);
                return true;
            }
        }
    }
}

/// Ends the hold (under its lock) with its line, if anything waited.
fn hold_close(h: &mut Hold, now: u64, why: &str) {
    if !h.close() {
        return;
    }
    HOLD_ON.store(false, Ordering::Relaxed);
    if h.cap_hit {
        HOLD_REARM.store(false, Ordering::Relaxed);
    }
    if h.waits == 0 && h.budgeted == 0 {
        HOLD_SMALL.fetch_add(1, Ordering::Relaxed);
        return;
    }
    tracing::info!(
        frame = h.frame,
        quiet_before_ms = h.quiet_us / 1000,
        first_requests = h.firsts,
        held_ms = h.last_end.saturating_sub(h.at) / 1000,
        open_ms = now.saturating_sub(h.at) / 1000,
        waits_made = h.made,
        stalls_cut = h.cuts,
        level2_waits = h.budgeted,
        holds_without_waits = HOLD_SMALL.swap(0, Ordering::Relaxed),
        queued = WAITING.load(Ordering::Relaxed),
        opened_by = h.by,
        load_s = h.at.saturating_sub(h.cap_at) as f64 / 1e6,
        why,
        "load hold: {} hole draws waited {} ms with no frame budget, {} pipelines made meanwhile, longest frame {} ms, {} hole draws dropped, cap hit: {} (VICTORY_GATE_ALWAYS=3)",
        h.waits,
        h.waited_us / 1000,
        JOBS_DONE.load(Ordering::Relaxed).saturating_sub(h.jobs_at),
        h.longest_us / 1000,
        h.dropped,
        if h.cap_hit { "yes" } else { "no" }
    );
}

/// Level 3: waits for `p` under the load hold. False: no hold (or resting
/// or just ended): the caller waits as level 2.
fn wait_hold(p: &Arc<Pending>, frame: u64, gate: Option<Duration>) -> bool {
    if !HOLD_ON.load(Ordering::Relaxed) {
        return false;
    }
    let class = usize::from(p.hole).min(HOLES - 1);
    if class == Hole::Blend as usize {
        return false;
    }
    let cfg = hold_cfg();
    let began = now_us();
    let until = {
        let mut h = hold_lock();
        let mut begin = h.begin(began, &cfg);
        if let Begin::Closed(why) = begin {
            hold_close(&mut h, began, why);
            // Gate level 3 (b): a hold closed here (its tail passed) does not hide
            // a loading screen just before this draw.
            begin = if hold_step(&mut h, 0, began, frame, &cfg) { h.begin(began, &cfg) } else { Begin::Off };
        }
        match begin {
            Begin::Wait(until) => until,
            _ => return false,
        }
    };
    hole_first(p);
    wait_until(p, until);
    let end = now_us();
    let made = p.made.get().is_some();
    hold_lock().end(end, began, frame, made);
    let us = end.saturating_sub(began);
    note_always(class, Some(us), made, !made);
    if gate.is_some() {
        GATE[0].fetch_add(1, Ordering::Relaxed);
        GATE[1].fetch_add(u64::from(made), Ordering::Relaxed);
        GATE[2].fetch_add(us, Ordering::Relaxed);
        note_gate_wait(p, us);
    }
    #[cfg(feature = "diagnostics")]
    crate::copystat::add(crate::copystat::C::PipelineWaitUs, us);
    true
}

/// Waits until `p` is made or [`now_us`] reaches `until`.
fn wait_until(p: &Pending, until: u64) {
    let (lock, done) = wakes(p);
    let mut held = lock.lock().unwrap_or_else(|e| e.into_inner());
    while p.made.get().is_none() {
        let rest = until.saturating_sub(now_us());
        if rest == 0 {
            break;
        }
        held = done.wait_timeout(held, Duration::from_micros(rest)).unwrap_or_else(|e| e.into_inner()).0;
    }
}

/// At a frame line: ends a hold whose tail or cap has passed.
fn hold_tick(now: u64) {
    if !HOLD_ON.load(Ordering::Relaxed) {
        return;
    }
    let cfg = hold_cfg();
    let mut h = hold_lock();
    if let Some(why) = h.idle(now, &cfg) {
        hold_close(&mut h, now, why);
    }
}

/// [`crate::pipeline::held_or_loading`].
pub(super) fn held_or_loading() -> bool {
    HOLD_ON.load(Ordering::Relaxed) || (world_line().is_some() && WORLD_AT.load(Ordering::Relaxed) == 0) || loading_now()
}

/// Level 3 while the title shows a loading screen (no hold): the slow
/// prewarm runs as before world entry (`VICTORY_PREFETCH_SLOW`).
fn loading_now() -> bool {
    crate::perf::gate_always() >= 3 && !HOLD_ON.load(Ordering::Relaxed) && quiet_now(now_us())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn early_screen_limit_counts_all_nonempty_stages() {
        assert!(!within_early_screen_limit([], 6144));
        assert!(!within_early_screen_limit([1], 0));
        assert!(!within_early_screen_limit([4096, 0], 6144));
        assert!(within_early_screen_limit([4096, 2048], 6144));
        assert!(!within_early_screen_limit([4096, 2049], 6144));
        assert!(!within_early_screen_limit([usize::MAX, 1], usize::MAX));
    }

    /// AVZ #448: a pipeline made does not take another pipeline's wait lock.
    #[test]
    fn completing_one_pipeline_does_not_take_another_pipelines_wait_lock() {
        let pending = Pending::new(Vec::new(), None);
        let held = pending.done.0.lock().unwrap();
        let (send, finished) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let unrelated = Pending::new(Vec::new(), None);
            unrelated.make();
            send.send(unrelated.made.get().is_some()).unwrap();
        });
        let result = finished.recv_timeout(Duration::from_secs(5));
        drop(held);
        worker.join().unwrap();
        assert_eq!(result, Ok(true));
        assert!(pending.made.get().is_none());
    }

    #[test]
    fn worker_count_follows_the_processors_and_the_switch() {
        assert_eq!(worker_count(None, 1), 2);
        assert_eq!(worker_count(None, 24), 18);
        assert_eq!(worker_count(None, 32), 24);
        assert_eq!(worker_count_for(None, 32, false), 24);
        assert_eq!(worker_count(None, 64), 24);
        assert_eq!(worker_count(Some(0), 24), 1);
        assert_eq!(worker_count(Some(20), 24), 20);
        assert_eq!(worker_count_for(None, 8, true), 6);
        assert_eq!(worker_count_for(None, 16, true), 8);
        assert_eq!(worker_count_for(None, 24, true), 8);
        assert_eq!(worker_count_for(Some(12), 8, true), 12);
    }

    /// A first use queues the pipeline and, within the budget, gets the
    /// worker's answer (here: no host pipeline for no shaders).
    #[test]
    fn first_use_is_made_by_a_worker() {
        let p = Arc::new(Pending::new(Vec::new(), None));
        assert!(ready(&p).is_none());
        assert_ne!(p.queue_state.load(Ordering::Relaxed), NOT_QUEUED);
        let started = Instant::now();
        while p.made.get().is_none() && started.elapsed() < Duration::from_secs(10) {
            std::thread::yield_now();
        }
        assert!(matches!(p.made.get(), Some(None)));
    }

    #[test]
    fn pending_pipeline_is_recorded_for_the_next_launch() {
        let mut p = Pending::new(Vec::new(), None);
        p.key = "pending-pipeline-test".to_owned();
        // Simulate a worker that has taken the job but cannot finish it yet.
        p.queue_state.store(MAKING, Ordering::Relaxed);
        let p = Arc::new(p);

        assert!(!super::super::library::wanted_early(&p.key));
        assert!(ready(&p).is_none());
        assert!(p.made.get().is_none());
        assert!(super::super::library::wanted_early(&p.key));
    }

    #[test]
    fn draws_promote_early_pipelines_without_claiming_them_twice() {
        let earlier = Arc::new(Pending::new(Vec::new(), None));
        let promoted = Arc::new(Pending::new(Vec::new(), None));
        let requested = Arc::new(Pending::new(Vec::new(), None));
        let mut queue = Queue::new();

        assert_eq!(queue.push(&earlier, EARLY), Some(true));
        assert_eq!(queue.push(&promoted, EARLY), Some(true));
        assert_eq!(queue.push(&requested, REQUESTED), Some(true));
        assert_eq!(queue.push(&promoted, REQUESTED), Some(false));
        assert_eq!(queue.push(&promoted, REQUESTED), None);

        assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &requested));
        assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &promoted));
        assert_eq!(queue.push(&promoted, REQUESTED), None);
        assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &earlier));
        assert!(queue.pop(false, 1).is_none());
    }

    #[test]
    fn pipelines_known_to_take_long_leave_workers_for_the_others() {
        let new = || Arc::new(Pending::new(Vec::new(), None));
        let (long, longer, asked, quick) = (new(), new(), new(), new());
        let mut queue = Queue::new();
        for p in [&long, &longer, &asked] {
            assert_eq!(queue.push_as(p, EARLY, true), Some(true));
        }
        assert_eq!(queue.push_as(&quick, EARLY, false), Some(true));
        // The quick one first, then one long one at a time; one a draw asks
        // for waits for nobody.
        assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &quick));
        assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &long));
        assert!(queue.pop(false, 1).is_none());
        assert_eq!(queue.push_as(&asked, REQUESTED, true), Some(false));
        assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &asked));
        assert!(!asked.was_slow.load(Ordering::Relaxed));
        assert!(queue.pop(false, 1).is_none());
        queue.slow_now -= 1;
        assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &longer));
        assert!(queue.pop(false, 1).is_none());
    }

    /// Passes over the screen go before all others, and workers of their own
    /// take nothing else.
    #[test]
    fn passes_over_the_screen_go_first() {
        let of = |screen| {
            let mut p = Pending::new(Vec::new(), None);
            p.screen = screen;
            Arc::new(p)
        };
        let (world, screen) = (of(false), of(true));
        let mut queue = Queue::new();
        assert_eq!(queue.push(&world, REQUESTED), Some(true));
        assert_eq!(queue.push(&screen, REQUESTED), Some(true));
        assert!(Arc::ptr_eq(&queue.pop(true, 1).unwrap(), &screen));
        assert!(queue.pop(true, 1).is_none());
        assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &world));
    }

    #[test]
    fn slow_limit_caps_high_core_cold_compiles_to_one() {
        assert_eq!(slow_limit_for(None, 32), 1);
        assert_eq!(slow_limit_for(None, 24), 1);
        assert_eq!(slow_limit_for(None, 16), 3);
        assert_eq!(slow_limit_for(Some("0"), 32), usize::MAX);
        assert_eq!(slow_limit_for(Some("3"), 32), 3);
    }

    #[test]
    fn panicking_pipeline_make_still_initializes_and_wakes() {
        // Pending with no shaders completes without panicking; catch_unwind in
        // Pending::make guarantees waiters wake even if HostPipeline::new panics.
        let p = Arc::new(Pending::new(Vec::new(), None));
        p.make();
        assert!(matches!(p.made.get(), Some(None)));
    }

    #[test]
    fn slow_non_screen_pipeline_does_not_repeat_frame_waits() {
        let p = Pending::new(Vec::new(), None);
        p.queue_state.store(MAKING, Ordering::Relaxed);
        let p = Arc::new(p);
        // First wait on frame 1000 times out and marks `waited_out`.
        wait_with_budget(&p, 1000, POOL_DRAWS, Duration::from_millis(10));
        assert!(p.waited_out.load(Ordering::Relaxed));
        // Second call on a later frame returns immediately without spending another budget.
        let started = Instant::now();
        wait_inner(&p, 1001, true);
        assert!(
            started.elapsed() < Duration::from_millis(50),
            "repeated wait stalled for {:?}",
            started.elapsed()
        );
    }

    /// Under commit pressure, speculative `EARLY` and `slow` prewarming pauses while
    /// explicitly `REQUESTED` and `screen` pipelines continue up to the active worker cap.
    #[test]
    fn pressure_pauses_prewarming_and_caps_active_general_workers() {
        let new = |screen| {
            let mut p = Pending::new(Vec::new(), None);
            p.screen = screen;
            Arc::new(p)
        };
        let (early, slow, req1, req2, screen) = (new(false), new(false), new(false), new(false), new(true));
        let mut queue = Queue::new();
        assert_eq!(queue.push_as(&early, EARLY, false), Some(true));
        assert_eq!(queue.push_as(&slow, EARLY, true), Some(true));
        assert_eq!(queue.push_as(&req1, REQUESTED, false), Some(true));
        assert_eq!(queue.push_as(&req2, REQUESTED, false), Some(true));
        assert_eq!(queue.push_as(&screen, REQUESTED, false), Some(true));

        // Dedicated screen workers are never blocked by the general active worker cap.
        assert!(Arc::ptr_eq(&queue.pop_with(true, 1, 1, false, Demand::Off).unwrap(), &screen));
        assert_eq!(queue.active_now, 0);

        // With active_limit = 1 and allow_prewarm = false, one requested pipeline runs,
        // and the second waits until the first general worker finishes.
        assert!(Arc::ptr_eq(&queue.pop_with(false, 1, 1, false, Demand::Off).unwrap(), &req1));
        assert_eq!(queue.active_now, 1);
        assert!(queue.pop_with(false, 1, 1, false, Demand::Off).is_none());

        // First general worker finishes: the second requested pipeline can now run.
        queue.active_now -= 1;
        assert!(Arc::ptr_eq(&queue.pop_with(false, 1, 1, false, Demand::Off).unwrap(), &req2));
        queue.active_now -= 1;

        // Speculative early and slow entries stay paused while allow_prewarm is false.
        assert!(queue.pop_with(false, 1, 2, false, Demand::Off).is_none());

        // Promoting an early entry on draw makes it eligible immediately even while prewarming is paused.
        assert_eq!(queue.push_as(&early, REQUESTED, false), Some(false));
        assert!(Arc::ptr_eq(&queue.pop_with(false, 1, 2, false, Demand::Off).unwrap(), &early));
        queue.active_now -= 1;

        // Once pressure clears (allow_prewarm = true), remaining prewarm entries resume.
        assert!(Arc::ptr_eq(&queue.pop_with(false, 1, 2, true, Demand::Off).unwrap(), &slow));
        assert_eq!(queue.slow_now, 1);
    }

    fn demanded(frame: u64) -> Arc<Pending> {
        let p = Pending::new(Vec::new(), None);
        p.first_frame.store(frame.saturating_sub(1), Ordering::Relaxed);
        p.demand_frame.store(frame, Ordering::Relaxed);
        Arc::new(p)
    }

    /// BLACKOUT-1: a pipeline draws are still waiting for goes before the
    /// requested FIFO, is made once, and the FIFO keeps its order.
    #[test]
    fn demanded_pipelines_jump_the_requested_fifo_once() {
        let (a, b, c) = (demanded(10), demanded(10), demanded(10));
        let mut queue = Queue::new();
        for p in [&a, &b, &c] {
            assert_eq!(queue.push(p, REQUESTED), Some(true));
        }
        assert!(queue.push_demand(&c, 5));
        assert!(!queue.push_demand(&c, 6), "in the lane once");
        assert_eq!(c.demand_us.load(Ordering::Relaxed), 5);
        let take = |q: &mut Queue| q.pop_with(false, 1, usize::MAX, true, Demand::First(10));
        assert!(Arc::ptr_eq(&take(&mut queue).unwrap(), &c));
        assert!(c.from_demand.load(Ordering::Relaxed));
        assert!(!c.in_demand.load(Ordering::Relaxed));
        assert!(Arc::ptr_eq(&take(&mut queue).unwrap(), &a));
        assert!(Arc::ptr_eq(&take(&mut queue).unwrap(), &b));
        assert!(take(&mut queue).is_none(), "c is not taken again from the FIFO");
        assert!(!a.from_demand.load(Ordering::Relaxed));
    }

    /// With the switch off the lane is not looked at: the FIFO as before.
    #[test]
    fn demand_off_keeps_the_requested_order() {
        let (a, c) = (demanded(10), demanded(10));
        let mut queue = Queue::new();
        queue.push(&a, REQUESTED);
        queue.push(&c, REQUESTED);
        queue.push_demand(&c, 1);
        assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &a));
        assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &c));
        assert!(!c.from_demand.load(Ordering::Relaxed));
        assert!(queue.pop(false, 1).is_none());
    }

    /// The kept worker takes passes over the screen and demanded pipelines,
    /// never the requested FIFO or prewarming.
    #[test]
    fn the_kept_worker_takes_only_what_draws_wait_for() {
        let mut screen = Pending::new(Vec::new(), None);
        screen.screen = true;
        let screen = Arc::new(screen);
        let (asked, early, wanted) = (demanded(10), demanded(10), demanded(10));
        let mut queue = Queue::new();
        queue.push_as(&early, EARLY, false);
        queue.push(&asked, REQUESTED);
        queue.push(&wanted, REQUESTED);
        queue.push(&screen, REQUESTED);
        let only = |q: &mut Queue| q.pop_with(false, 1, usize::MAX, true, Demand::Only(10));
        assert!(Arc::ptr_eq(&only(&mut queue).unwrap(), &screen));
        assert!(only(&mut queue).is_none(), "nothing demanded: the FIFO is left to the others");
        assert_eq!(queue.active_now, 1);
        queue.push_demand(&wanted, 1);
        assert!(Arc::ptr_eq(&only(&mut queue).unwrap(), &wanted));
        assert!(only(&mut queue).is_none());
        assert!(Arc::ptr_eq(&queue.pop_with(false, 1, usize::MAX, true, Demand::First(10)).unwrap(), &asked));
        assert!(Arc::ptr_eq(&queue.pop_with(false, 1, usize::MAX, true, Demand::First(10)).unwrap(), &early));
    }

    /// A demanded pipeline no draw asked for lately, or one claimed or not
    /// requested, leaves the lane; it is still made from the FIFO.
    #[test]
    fn stale_or_claimed_demand_leaves_the_lane() {
        let (stale, fresh) = (demanded(10), demanded(18));
        let mut queue = Queue::new();
        queue.push(&stale, REQUESTED);
        queue.push(&fresh, REQUESTED);
        assert!(queue.push_demand(&stale, 1));
        assert!(queue.push_demand(&fresh, 1));
        let first = |q: &mut Queue| q.pop_with(false, 1, usize::MAX, true, Demand::First(20));
        assert!(Arc::ptr_eq(&first(&mut queue).unwrap(), &fresh), "frame 10 is past 4 frames before 20");
        assert!(!stale.in_demand.load(Ordering::Relaxed), "can come back if asked for again");
        assert!(queue.demand.is_empty());
        assert!(Arc::ptr_eq(&first(&mut queue).unwrap(), &stale));
        // Not requested yet, or already being made: not put in the lane.
        let early = demanded(20);
        queue.push_as(&early, EARLY, false);
        assert!(!queue.push_demand(&early, 1));
        assert!(!queue.push_demand(&stale, 1));
    }

    /// PSO-THROUGHPUT-1: with `pso_demand_most` the lane gives out the
    /// pipeline that dropped the most draws in its last two frames; ties go
    /// in entry order; stale entries still leave.
    #[test]
    fn most_blocking_demand_goes_first() {
        let (a, b, c, stale) = (demanded(10), demanded(10), demanded(10), demanded(2));
        for _ in 0..3 {
            note_blocked(&a, 9);
        }
        note_blocked(&a, 10); // a: 3 + 1
        for _ in 0..7 {
            note_blocked(&b, 10); // b: 7
        }
        for _ in 0..50 {
            note_blocked(&stale, 2); // many, but long ago
        }
        note_blocked(&c, 10); // c: 1
        let mut queue = Queue::new();
        for p in [&stale, &c, &a, &b] {
            queue.push(p, REQUESTED);
            assert!(queue.push_demand(p, 1));
        }
        queue.most = true;
        let take = |q: &mut Queue| q.pop_with(false, 1, usize::MAX, true, Demand::First(10));
        assert!(Arc::ptr_eq(&take(&mut queue).unwrap(), &b));
        assert!(Arc::ptr_eq(&take(&mut queue).unwrap(), &a));
        assert!(!stale.in_demand.load(Ordering::Relaxed), "stale left the lane");
        assert!(Arc::ptr_eq(&take(&mut queue).unwrap(), &c));
        assert!(c.from_demand.load(Ordering::Relaxed));
        assert!(queue.demand.is_empty());
        // Then the FIFO, without the ones taken from the lane.
        assert!(Arc::ptr_eq(&take(&mut queue).unwrap(), &stale));
        assert!(take(&mut queue).is_none());
    }

    /// Equal scores (none counted): the lane's entry order, as without the switch.
    #[test]
    fn most_blocking_ties_keep_entry_order() {
        let (a, b) = (demanded(10), demanded(10));
        let mut queue = Queue::new();
        queue.most = true;
        for p in [&a, &b] {
            queue.push(p, REQUESTED);
            queue.push_demand(p, 1);
        }
        let take = |q: &mut Queue| q.pop_with(false, 1, usize::MAX, true, Demand::First(10));
        assert!(Arc::ptr_eq(&take(&mut queue).unwrap(), &a));
        assert!(Arc::ptr_eq(&take(&mut queue).unwrap(), &b));
    }

    #[test]
    fn blocked_counts_the_last_two_frames() {
        let p = demanded(10);
        assert_eq!(blocked(&p, 10), 0);
        note_blocked(&p, 5);
        note_blocked(&p, 5);
        assert_eq!(blocked(&p, 6), 2);
        assert_eq!(blocked(&p, 7), 0, "two frames on: not blocking now");
        note_blocked(&p, 6);
        assert_eq!(blocked(&p, 6), 3);
        note_blocked(&p, 9); // a gap: the earlier frames do not count
        assert_eq!(blocked(&p, 9), 1);
    }

    /// Identical title pipelines share one job with `pso_dedupe`; off, each
    /// has its own (counted); a key no title pipeline holds is not reused.
    #[test]
    fn identical_pipelines_share_one_job_only_when_asked() {
        let mut live = Live::new();
        let first = shared_in(&mut live, Pending::new(Vec::new(), None), true);
        let off = shared_in(&mut live, Pending::new(Vec::new(), None), false);
        assert!(!Arc::ptr_eq(&first, &off));
        let on = shared_in(&mut live, Pending::new(Vec::new(), None), true);
        assert!(Arc::ptr_eq(&first, &on));
        drop((first, on));
        let again = shared_in(&mut live, Pending::new(Vec::new(), None), true);
        assert!(!Arc::ptr_eq(&again, &off), "the first is gone; the new one is kept");
        let other = Pending::new(Vec::new(), Some(Box::new(GraphicsState::default())));
        assert!(!Arc::ptr_eq(&shared_in(&mut live, other, true), &again), "another key");
    }

    /// Extra workers take work only while their number is below the switch,
    /// and never the speculative prewarm.
    #[test]
    fn extra_workers_follow_the_switch_and_skip_prewarm() {
        assert!(!extra_on(0, 0));
        assert!(extra_on(3, 4));
        assert!(!extra_on(4, 4));
        let early = demanded(10);
        let mut queue = Queue::new();
        queue.push_as(&early, EARLY, false);
        assert!(queue.pop_with(false, 1, usize::MAX, false, Demand::First(10)).is_none());
    }

    /// PIPE-SPEED-1: `pso_extra_prewarm` lets extra workers prewarm, only
    /// when the memory policy lets the others.
    #[test]
    fn extra_workers_prewarm_only_with_the_switch() {
        assert!(!extra_prewarm(true, false), "off: as before");
        assert!(extra_prewarm(true, true));
        assert!(!extra_prewarm(false, true), "memory pressure still pauses it");
        let early = demanded(10);
        let mut queue = Queue::new();
        queue.push_as(&early, EARLY, false);
        assert!(Arc::ptr_eq(
            &queue.pop_with(false, 1, usize::MAX, extra_prewarm(true, true), Demand::First(10)).unwrap(),
            &early
        ));
    }

    /// PIPE-SPEED-1: `VICTORY_PIPELINE_WORKERS` is the count past the
    /// limited-RAM cap (a 31 GB, 32-thread box: 8 by default).
    #[test]
    fn the_worker_switch_is_honoured_above_the_ram_cap() {
        assert_eq!(worker_count_for(None, 32, true), 8);
        assert_eq!(worker_count_for(Some(24), 32, true), 24);
        assert_eq!(worker_count_for(Some(28), 32, true), 28);
        assert_eq!(slow_limit_for(Some("12"), 32), 12);
    }

    /// PIPE-SPEED-1 `pso_base_first`: the slow lane from the start (compute
    /// first, within its limit), then compute, then the first pipeline of
    /// each shader set in creation order, then the variants. Off: creation
    /// order, the slow lane after the early one, as before.
    #[test]
    fn base_first_orders_compute_then_one_per_set_then_variants() {
        let set = |bytes: &[u8]| vec![super::super::shader("pixel", bytes)];
        let graphics = || Some(Box::new(GraphicsState::default()));
        let new = |bytes: Option<&[u8]>| {
            Arc::new(match bytes {
                Some(b) => Pending::new(set(b), graphics()),
                None => Pending::new(Vec::new(), None),
            })
        };
        for on in [true, false] {
            let (a1, a2, b1, c) = (new(Some(b"pipespeed-a")), new(Some(b"pipespeed-a")), new(Some(b"pipespeed-b")), new(None));
            let (slow_g, slow_c) = (new(Some(b"pipespeed-s")), new(None));
            let mut queue = Queue::new();
            queue.base_first = on;
            for p in [&a1, &a2, &b1, &c] {
                assert_eq!(queue.push_as(p, EARLY, false), Some(true));
            }
            for p in [&slow_g, &slow_c] {
                assert_eq!(queue.push_as(p, EARLY, true), Some(true));
            }
            let mut order = Vec::new();
            while let Some(p) = queue.pop_with(false, 1, usize::MAX, true, Demand::Off) {
                order.push(p);
                if order.len() == 5 {
                    queue.slow_now -= 1;
                }
            }
            let want = if on {
                [&slow_c, &c, &a1, &b1, &a2, &slow_g]
            } else {
                [&a1, &a2, &b1, &c, &slow_g, &slow_c]
            };
            assert_eq!(order.len(), want.len(), "base_first={on}");
            for (got, want) in order.iter().zip(want) {
                assert!(Arc::ptr_eq(got, want), "base_first={on}");
            }
            assert!(!queue.has_prewarm());
        }
    }

    /// PIPE-SPEED-1 `VICTORY_FIRST_FRAMES_WAIT`: read with its defaults and
    /// limits; open only once opened and for its seconds; off unset.
    #[test]
    fn the_world_entry_gate_is_read_and_times_out() {
        assert_eq!(parse_gate(None), None);
        assert_eq!(parse_gate(Some("0")), None);
        assert_eq!(parse_gate(Some("x")), None);
        assert_eq!(parse_gate(Some("60")), Some(Gate { seconds: 60, frame_ms: 4000, drops: 64 }));
        assert_eq!(parse_gate(Some(" 30 , 25000 , 0")), Some(Gate { seconds: 30, frame_ms: 20_000, drops: 1 }));
        assert_eq!(parse_gate(Some("9999,100")), Some(Gate { seconds: 600, frame_ms: 100, drops: 64 }));
        assert!(!gate_open_at(0, 5, 60), "not opened");
        assert!(gate_open_at(1, 59_999_999, 60));
        assert!(!gate_open_at(1, 60_000_002, 60));
        assert!(gate_budget().is_none(), "unset: off");
    }

    /// PIPE-SPEED-2: the cache's own book first, then the extra ones, each
    /// once; none without either.
    #[test]
    fn prefetch_books_are_the_own_then_the_extra_ones() {
        use std::path::PathBuf;
        assert!(prefetch_books(None, None).is_empty());
        assert_eq!(prefetch_books(Some(PathBuf::from("own")), None), [PathBuf::from("own")]);
        assert_eq!(
            prefetch_books(Some(PathBuf::from("own")), Some(" a ; ;own;b;a")),
            [PathBuf::from("own"), PathBuf::from("a"), PathBuf::from("b")]
        );
    }

    /// PIPE-SPEED-2 `VICTORY_PREFETCH_ORDER`: keys with their tier and line,
    /// the first line of a key counts; notes, bad keys and bad tiers are not
    /// read; a key the order has not goes last, all in one without an order.
    #[test]
    fn the_prefetch_order_is_read_in_its_order() {
        let (a, b, c) = ("aa".repeat(16), "BB".repeat(16), "cc".repeat(16));
        let text = format!("# note\n{a} 0 -1000\n\n{b} 2 5\nzz 0\n{c} x\n{a} 3 0\n{c} 9 1\n");
        let order = parse_order(&text);
        assert_eq!(order.len(), 3);
        assert_eq!(order[&a], (0, 0));
        assert_eq!(order[&"bb".repeat(16)], (2, 1), "lower case");
        assert_eq!(order[&c], (3, 2), "tier at most the last");
        assert_eq!(feed_tier(Some((0, 4)), true), 0);
        assert_eq!(feed_tier(Some((2, 4)), true), 2);
        assert_eq!(feed_tier(None, true), TIERS - 1);
        assert_eq!(feed_tier(Some((2, 4)), false), 0, "no order: one batch");
    }

    /// PIPE-SPEED-2: a described pipeline is kept for its key: described
    /// again it is the same job, and one the title created first is taken
    /// over (one job per key, as #1268's adopt).
    #[test]
    fn a_described_pipeline_is_one_job_with_the_titles() {
        let set = |bytes: &[u8]| vec![super::super::shader("pixel", bytes)];
        let (job, new) = keep(Pending::new(set(b"pipespeed2-keep-a"), None), NO_TIER);
        assert!(new);
        assert!(Arc::ptr_eq(&kept(&job.key).unwrap(), &job));
        let (again, new) = keep(Pending::new(set(b"pipespeed2-keep-a"), None), NO_TIER);
        assert!(!new && Arc::ptr_eq(&again, &job));
        let title = shared(Pending::new(set(b"pipespeed2-keep-b"), None));
        let (described, new) = keep(Pending::new(set(b"pipespeed2-keep-b"), None), NO_TIER);
        assert!(!new && Arc::ptr_eq(&described, &title), "the title's job is taken over");
        assert!(kept(&"00".repeat(16)).is_none());
    }

    /// PIPE-SPEED-2: a first-scene job is counted once when known and once
    /// when made, whichever comes last; other tiers are not counted.
    #[test]
    fn the_first_scene_set_is_counted_once() {
        let set = |bytes: &[u8]| vec![super::super::shader("pixel", bytes)];
        let (known, made) = (SCENE[0].load(Ordering::Relaxed), SCENE[1].load(Ordering::Relaxed));
        let p = Pending::new(set(b"pipespeed2-scene-a"), None);
        set_tier(&p, 0);
        set_tier(&p, 0);
        assert_eq!(SCENE[0].load(Ordering::Relaxed), known + 1);
        assert_eq!(SCENE[1].load(Ordering::Relaxed), made);
        let _ = p.made.set(None);
        count_scene_made(&p);
        count_scene_made(&p);
        assert_eq!(SCENE[1].load(Ordering::Relaxed), made + 1);
        let q = Pending::new(set(b"pipespeed2-scene-b"), None);
        let _ = q.made.set(None);
        set_tier(&q, 0);
        assert_eq!((SCENE[0].load(Ordering::Relaxed), SCENE[1].load(Ordering::Relaxed)), (known + 2, made + 2), "made first");
        let r = Pending::new(set(b"pipespeed2-scene-c"), None);
        set_tier(&r, 2);
        set_tier(&r, 0);
        assert_eq!(r.tier.load(Ordering::Relaxed), 2);
        assert_eq!(SCENE[0].load(Ordering::Relaxed), known + 2);
    }

    /// PIPE-SPEED-2 `VICTORY_GATE_HOLES`: compute, depth-only and opaque
    /// draws leave a hole when dropped; one whose every target blends does
    /// not (with independent blending, each target counts).
    #[test]
    fn only_blending_draws_leave_no_hole() {
        assert!(leaves_hole(None));
        assert_eq!(gate_class(None), "compute");
        let mut g = GraphicsState::default();
        assert!(leaves_hole(Some(&g)));
        assert_eq!(gate_class(Some(&g)), "depth");
        g.targets.NumRenderTargets = 2;
        assert!(leaves_hole(Some(&g)));
        assert_eq!(gate_class(Some(&g)), "opaque");
        g.blend.RenderTarget[0].BlendEnable = true.into();
        assert!(!leaves_hole(Some(&g)), "not independent: the first target's blend for all");
        assert_eq!(gate_class(Some(&g)), "blend");
        g.blend.IndependentBlendEnable = true.into();
        assert!(leaves_hole(Some(&g)), "the second target does not blend");
        g.blend.RenderTarget[1].BlendEnable = true.into();
        assert!(!leaves_hole(Some(&g)));
    }

    /// PIPE-SPEED-2: a later tier's slow pipeline (even compute) waits
    /// behind the first tier's slow ones; the quick lanes count as empty
    /// with only slow ones left.
    #[test]
    fn later_tiers_slow_ones_go_after_the_first_tiers() {
        let graphics = Arc::new(Pending::new(vec![super::super::shader("pixel", b"pipespeed2-slow-g")], Some(Box::default())));
        let later = Arc::new(Pending::new(Vec::new(), None));
        later.deferred.store(true, Ordering::Relaxed);
        let mut queue = Queue::new();
        queue.base_first = true;
        assert_eq!(queue.push_as(&later, EARLY, true), Some(true));
        assert_eq!(queue.push_as(&graphics, EARLY, true), Some(true));
        assert!(queue.quick_prewarm_empty() && queue.has_prewarm());
        let first = queue.pop_with(false, 4, usize::MAX, true, Demand::Off).unwrap();
        assert!(Arc::ptr_eq(&first, &graphics));
        let second = queue.pop_with(false, 4, usize::MAX, true, Demand::Off).unwrap();
        assert!(Arc::ptr_eq(&second, &later));
        assert!(!queue.has_prewarm());
    }

    /// PIPE-SPEED-2: the world-entry threshold and the slow limit before
    /// and after it.
    #[test]
    fn world_entry_threshold_and_the_slow_limit_before_it() {
        assert_eq!(world_threshold(None), None);
        assert_eq!(world_threshold(Some("0")), None);
        assert_eq!(world_threshold(Some("x")), None);
        assert_eq!(world_threshold(Some("1")), Some(256));
        assert_eq!(world_threshold(Some(" 400 ")), Some(400));
        assert_eq!(slow_limit_choice(None, true, 10), 10, "unset: as before");
        assert_eq!(slow_limit_choice(Some(24), true, 10), 24);
        assert_eq!(slow_limit_choice(Some(24), false, 10), 10, "after world entry");
        assert_eq!(slow_limit_choice(Some(usize::MAX), true, 1), usize::MAX);
        assert!(prefetch_slow().is_none() || std::env::var_os("VICTORY_PREFETCH_SLOW").is_some());
        assert!(!prefetch_on() || std::env::var_os("VICTORY_PIPELINE_PREFETCH").is_some());
    }

    #[test]
    fn claim_wait_quantiles() {
        assert_eq!(quantile(&mut [], 0.5), 0);
        let mut v: Vec<u32> = (1..=100).rev().collect();
        assert_eq!(quantile(&mut v, 0.5), 51);
        assert_eq!(quantile(&mut v, 0.99), 99);
        assert_eq!(quantile(&mut v, 1.0), 100);
        assert_eq!(quantile(&mut [7], 0.99), 7);
    }

    /// Gate: a graphics state for the classing tests: one target of
    /// `format` (or none), `blend` on it, depth written if `depth_write`, `bias`.
    fn state(
        format: Option<windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT>,
        blend: bool,
        depth_write: bool,
        bias: i32,
    ) -> GraphicsState {
        use windows::Win32::Graphics::Direct3D12::*;
        use windows::Win32::Graphics::Dxgi::Common::*;
        let mut g = GraphicsState::default();
        if let Some(f) = format {
            g.targets.NumRenderTargets = 1;
            g.targets.RTFormats[0] = f;
        }
        let t = &mut g.blend.RenderTarget[0];
        t.BlendEnable = blend.into();
        if blend {
            t.SrcBlend = D3D12_BLEND_SRC_ALPHA;
            t.DestBlend = D3D12_BLEND_INV_SRC_ALPHA;
        }
        g.depth_format = DXGI_FORMAT_D32_FLOAT;
        g.depth.DepthWriteMask = if depth_write { D3D12_DEPTH_WRITE_MASK_ALL } else { D3D12_DEPTH_WRITE_MASK_ZERO };
        g.rasterizer.DepthBias = bias;
        g
    }

    /// Gate: what a dropped draw leaves out, by its state; the old
    /// `VICTORY_GATE_HOLES` rule is unchanged (and dropped the cases marked).
    #[test]
    fn holes_are_classed_by_what_their_drop_leaves_out() {
        use windows::Win32::Graphics::Direct3D12::*;
        use windows::Win32::Graphics::Dxgi::Common::*;
        let colour = Some(DXGI_FORMAT_R8G8B8A8_UNORM);
        assert_eq!(hole_class(None), Hole::Compute);
        // Shadow casters and depth passes: no target, depth written.
        let shadow = state(None, false, true, 64);
        assert_eq!(hole_class(Some(&shadow)), Hole::Shadow);
        assert!(leaves_hole(Some(&shadow)));
        let mut sloped = state(None, false, true, 0);
        assert_eq!(hole_class(Some(&sloped)), Hole::Depth);
        sloped.rasterizer.SlopeScaledDepthBias = 1.5;
        assert_eq!(hole_class(Some(&sloped)), Hole::Shadow);
        // A cascade drawn with a colour target bound but every channel masked
        // off and blending left on: the old rule took it for a blend.
        let mut masked = state(colour, true, true, 64);
        masked.blend.RenderTarget[0].RenderTargetWriteMask = 0;
        assert_eq!(hole_class(Some(&masked)), Hole::Shadow);
        assert!(!leaves_hole(Some(&masked)), "old rule: dropped at once");
        // A blend that writes depth (hair, foliage cards) is a hole too.
        let hair = state(colour, true, true, 0);
        assert_eq!(hole_class(Some(&hair)), Hole::Opaque);
        assert!(!leaves_hole(Some(&hair)), "old rule: dropped at once");
        // Glass, decals, particles: blend on top, depth tested only.
        let glass = state(colour, true, false, 0);
        assert_eq!(hole_class(Some(&glass)), Hole::Blend);
        assert!(!leaves_hole(Some(&glass)));
        // Opaque colour.
        let body = state(colour, false, false, 0);
        assert_eq!(hole_class(Some(&body)), Hole::Opaque);
        assert!(leaves_hole(Some(&body)));
        // The host turns blending off on integer targets: it overwrites.
        let ids = state(Some(DXGI_FORMAT_R8_UINT), true, false, 0);
        assert_eq!(hole_class(Some(&ids)), Hole::Opaque);
        // A blend whose destination factor is zero throws the target away;
        // min and max keep it whatever the factors.
        let mut replace = state(colour, true, false, 0);
        replace.blend.RenderTarget[0].DestBlend = D3D12_BLEND_ZERO;
        assert_eq!(hole_class(Some(&replace)), Hole::Opaque);
        replace.blend.RenderTarget[0].BlendOp = D3D12_BLEND_OP_MAX;
        assert_eq!(hole_class(Some(&replace)), Hole::Blend);
        // Stencil written: a hole.
        let mut stencil = state(colour, true, false, 0);
        stencil.depth.StencilEnable = true.into();
        assert_eq!(hole_class(Some(&stencil)), Hole::Opaque);
        // Nothing written at all (no target, no depth write): kept as a hole.
        let none = state(None, false, false, 0);
        assert_eq!(hole_class(Some(&none)), Hole::Other);
        // Per target: one opaque target of two makes it opaque.
        let mut two = state(colour, true, false, 0);
        two.targets.NumRenderTargets = 2;
        two.targets.RTFormats[1] = DXGI_FORMAT_R16G16B16A16_FLOAT;
        two.blend.IndependentBlendEnable = true.into();
        two.blend.RenderTarget[1].BlendEnable = false.into();
        assert_eq!(hole_class(Some(&two)), Hole::Opaque);
        two.blend.RenderTarget[1].RenderTargetWriteMask = 0;
        assert_eq!(hole_class(Some(&two)), Hole::Blend, "the opaque target is masked off");
        // The class is kept with the job.
        let p = Pending::new(Vec::new(), Some(Box::new(masked)));
        assert_eq!(p.hole, Hole::Shadow as u8);
    }

    /// Gate: a hole waits within its budget on every frame (not once),
    /// the budget is shared within a frame, a pipeline made meanwhile ends
    /// the wait, and a blend never waits.
    #[test]
    fn a_hole_waits_within_its_frame_budget_on_every_frame() {
        let budget = Duration::from_millis(80);
        let pools = [POOL_TEST, POOL_TEST];
        let new = |g: GraphicsState| {
            let p = Pending::new(Vec::new(), Some(Box::new(g)));
            // Taken by a worker that never finishes: nothing makes it.
            p.queue_state.store(MAKING, Ordering::Relaxed);
            Arc::new(p)
        };
        let colour = Some(windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R8G8B8A8_UNORM);
        let hole = new(state(colour, false, true, 0));
        let before = ALWAYS[Hole::Opaque as usize][0].load(Ordering::Relaxed);
        let timed = |p: &Arc<Pending>, frame: u64| {
            let began = Instant::now();
            wait_always(p, frame, None, 1, budget, pools);
            began.elapsed()
        };
        let first = timed(&hole, 9_000_001);
        assert!(first >= Duration::from_millis(70) && first < Duration::from_secs(2), "{first:?}");
        let again = timed(&hole, 9_000_001);
        assert!(again < Duration::from_millis(30), "the frame's budget is spent: {again:?}");
        assert!(hole.waited_out.load(Ordering::Relaxed));
        let next = timed(&hole, 9_000_002);
        assert!(next >= Duration::from_millis(70), "waits again on the next frame: {next:?}");
        assert!(ALWAYS[Hole::Opaque as usize][0].load(Ordering::Relaxed) >= before + 3);
        // Made while it waits: the wait ends then.
        let soon = new(state(colour, false, false, 0));
        let maker = {
            let soon = soon.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(20));
                soon.make();
            })
        };
        let waited = timed(&soon, 9_000_003);
        maker.join().unwrap();
        assert!(soon.made.get().is_some());
        assert!(waited < Duration::from_millis(75), "{waited:?}");
        // A blend is dropped at once.
        let blend = new(state(colour, true, false, 0));
        let dropped = ALWAYS[Hole::Blend as usize][3].load(Ordering::Relaxed);
        assert!(timed(&blend, 9_000_004) < Duration::from_millis(5));
        assert!(ALWAYS[Hole::Blend as usize][3].load(Ordering::Relaxed) > dropped);
    }

    /// Gate: the hole lane goes before the demand lane and the requested
    /// FIFO, each pipeline once, and past the memory policy's worker limit;
    /// with the switch off neither.
    #[test]
    fn the_hole_lane_goes_first_and_past_the_memory_limit() {
        let new = || Arc::new(Pending::new(Vec::new(), None));
        let (a, b, c, d) = (new(), new(), new(), new());
        let mut queue = Queue::new();
        queue.holes_first = true;
        for p in [&a, &b, &c] {
            assert_eq!(queue.push_as(p, REQUESTED, false), Some(true));
        }
        assert!(queue.push_hole(&c, 1));
        assert!(!queue.push_hole(&c, 2), "in the lane once");
        assert!(Arc::ptr_eq(&queue.pop_with(false, 1, usize::MAX, true, Demand::Off).unwrap(), &c));
        assert!(!queue.push_hole(&c, 3), "claimed: not again");
        assert!(Arc::ptr_eq(&queue.pop_with(false, 1, usize::MAX, true, Demand::Off).unwrap(), &a));
        // Two at work with a limit of one: the hole lane alone is taken.
        assert_eq!(queue.active_now, 2);
        assert!(queue.pop_with(false, 1, 1, false, Demand::Off).is_none());
        assert!(queue.push_hole(&b, 4));
        assert!(Arc::ptr_eq(&queue.pop_with(false, 1, 1, false, Demand::Off).unwrap(), &b));
        assert!(queue.pop_with(false, 1, 1, false, Demand::Off).is_none());
        // The workers that take passes over the screen alone never take it.
        assert_eq!(queue.push_as(&d, REQUESTED, false), Some(true));
        assert!(queue.push_hole(&d, 5));
        assert!(queue.pop_with(true, 1, 1, false, Demand::Off).is_none());
        // Switch off: the limit holds and the lane is not looked at.
        queue.holes_first = false;
        assert!(queue.pop_with(false, 1, 1, false, Demand::Off).is_none());
        queue.active_now = 0;
        assert!(Arc::ptr_eq(&queue.pop_with(false, 1, 1, false, Demand::Off).unwrap(), &d));
        assert_eq!(queue.holes.len(), 1, "left in the lane, skipped when taken");
        queue.holes_first = true;
        queue.active_now = 0;
        assert!(queue.pop_with(false, 1, 1, false, Demand::Off).is_none());
        assert!(queue.holes.is_empty());
    }

    #[test]
    fn a_scene_starts_at_its_first_requests_and_not_twice_in_a_row() {
        assert!(!scene_starts(SCENE_FIRSTS - 1, None));
        assert!(scene_starts(SCENE_FIRSTS, None));
        assert!(!scene_starts(SCENE_FIRSTS + 1, None), "once a frame");
        assert!(!scene_starts(SCENE_FIRSTS, Some(SCENE_GAP_US - 1)));
        assert!(scene_starts(SCENE_FIRSTS, Some(SCENE_GAP_US)));
    }

    /// Gate level 3: the hold's settings, their defaults and bounds; level 3 is
    /// a choice of the live switch.
    #[test]
    fn the_load_hold_settings_default_and_stay_in_bounds() {
        let c = hold_cfg_from(|_| None);
        assert_eq!(
            c,
            HoldCfg {
                cap_us: 60_000_000,
                stall_us: 20_000_000,
                rest_us: 1_000_000,
                gap_us: 250_000,
                tail_us: 2_000_000,
                quiet_draws: 500,
                quiet_us: 1_000_000,
                burst: 256,
                recent_us: 5_000_000,
                settle_us: 60_000_000,
                scene: 8,
            }
        );
        let set = |pairs: &'static [(&'static str, &'static str)]| {
            hold_cfg_from(move |name| pairs.iter().find(|(n, _)| *n == name).map(|(_, v)| (*v).to_owned()))
        };
        let c = set(&[("VICTORY_GATE_MAX_S", "90"), ("VICTORY_GATE_HOLD_FRAME_S", "5"), ("VICTORY_GATE_LOAD_DRAWS", "200")]);
        assert_eq!((c.cap_us, c.stall_us, c.quiet_draws), (90_000_000, 5_000_000, 200));
        // Below the title's 30 s watchdog whatever is asked; never no cap.
        let c = set(&[("VICTORY_GATE_HOLD_FRAME_S", "99"), ("VICTORY_GATE_MAX_S", "0"), ("VICTORY_GATE_LOAD_QUIET_MS", "x")]);
        assert_eq!((c.stall_us, c.cap_us, c.quiet_us), (25_000_000, 1_000_000, 1_000_000));
        let c = set(&[("VICTORY_GATE_LOAD_FIRSTS", "4"), ("VICTORY_GATE_LOAD_SETTLE_S", "0"), ("VICTORY_GATE_LOAD_SCENE", "999")]);
        assert_eq!((c.burst, c.settle_us, c.scene), (32, 0, 256));
        assert_eq!(crate::perf::GATE_ALWAYS_CHOICES, ["0", "1", "2", "3"]);
    }

    /// Gate level 3: a load transition is a new pipeline after quiet frames (a
    /// loading screen draws 4-10 a frame); a cut in the world, whose frames
    /// just before were busy, is not.
    #[test]
    fn a_load_transition_follows_quiet_frames_only() {
        let c = hold_cfg_from(|_| None);
        let s = 1_000_000;
        assert!(!quiet_at(5, 0, 100 * s, &c), "no history: not yet");
        assert!(quiet_at(5, 10 * s, 11 * s, &c), "a second of loading screen");
        assert!(!quiet_at(5, 10 * s, 10 * s + 999_999, &c), "under a second");
        assert!(!quiet_at(7_500, 10 * s, 60 * s, &c), "the last frame drew the world (a long in-game frame)");
        assert!(quiet_at(500, 10 * s, 12 * s, &c));
        assert!(!quiet_at(501, 10 * s, 12 * s, &c));
    }

    /// Gate level 3 (b): the level-3 hold on a clock of its own, driven as the
    /// title drives it (frames, new pipelines, hole draws, frame lines) with
    /// the same steps as the code ([`Hold::step`], [`Hold::begin`],
    /// [`LoadSig`]); only the globals are left out.
    struct Sim {
        cfg: HoldCfg,
        sig: LoadSig,
        h: Hold,
        frame: u64,
        n: u64,
        /// Per hold closed: why it opened, waits, dropped, cap hit.
        lines: Vec<(&'static str, u64, u64, bool)>,
    }

    impl Sim {
        /// Lookups first counted at `at`.
        fn new(at: u64, world: bool) -> Sim {
            let sig = LoadSig { busy_at: at, rearm: true, world, ..LoadSig::default() };
            Sim { cfg: hold_cfg_from(|_| None), sig, h: Hold::IDLE, frame: 1, n: 0, lines: Vec::new() }
        }

        fn end_frame(&mut self, lookups: u64, now: u64) {
            self.sig.frame_done(lookups, now, &self.cfg);
            self.frame += 1;
            self.n = 0;
        }

        /// Frames of `lookups` each, one every `every`, after `from` up to `to`.
        fn frames(&mut self, lookups: u64, from: u64, to: u64, every: u64) {
            let mut t = from;
            while t + every <= to {
                t += every;
                self.end_frame(lookups, t);
            }
        }

        fn close(&mut self) {
            if self.h.close() {
                if self.h.cap_hit {
                    self.sig.rearm = false;
                }
                self.lines.push((self.h.by, self.h.waits, self.h.dropped, self.h.cap_hit));
            }
        }

        /// As [`hold_step`].
        fn step(&mut self, n: u64, now: u64) -> bool {
            loop {
                match self.h.step(&self.sig, n, now, self.frame, 0, &self.cfg) {
                    Step::Stay => return false,
                    Step::Close(_) => self.close(),
                    Step::Opened(by) => {
                        if by != BY_SETTLE {
                            self.sig.load_at = now;
                        }
                        return true;
                    }
                }
            }
        }

        /// A new pipeline of this frame at `now` (as [`hold_first_request`]):
        /// whether a hold is on after it.
        fn first(&mut self, now: u64) -> bool {
            self.n += 1;
            self.step(self.n, now);
            self.h.on
        }

        /// A hole draw at `now` whose pipeline is made `make` later (as
        /// [`wait_hold`]): when its wait ended, `None` for level 2.
        fn hole(&mut self, now: u64, make: u64) -> Option<u64> {
            let mut begin = self.h.begin(now, &self.cfg);
            if let Begin::Closed(_) = begin {
                self.close();
                begin = if self.step(0, now) { self.h.begin(now, &self.cfg) } else { Begin::Off };
            }
            let Begin::Wait(until) = begin else { return None };
            let end = (now + make).min(until);
            self.h.end(end, now, self.frame, now + make <= until);
            Some(end)
        }

        /// The 5 s frame line (as [`hold_tick`]).
        fn tick(&mut self, now: u64) {
            if self.h.idle(now, &self.cfg).is_some() {
                self.close();
            }
        }
    }

    const MS: u64 = 1_000;
    const S: u64 = 1_000_000;

    /// Gate level 3 (b): run 20261130-025444 replayed (seconds after 00:54:45;
    /// loading and menu frames draw 5-13 lookups, the world 1,000-4,000).
    /// Batch4 held three menu moments and not world entry: the third hold's
    /// tail had passed but it was still on at the world's first new
    /// pipeline, so no hold opened there, and that frame's first hole wait
    /// closed it; the next frame was busy. Now world entry holds, 0 dropped,
    /// and the world streaming in after it holds again, within the cap.
    #[test]
    fn world_entry_holds_right_after_a_menu_hold() {
        let mut sim = Sim::new(1_200 * MS, false);
        sim.frames(5, 1_200 * MS, 3_390 * MS, 10 * MS);
        // 00:54:50: 2 draws, 1,045 ms (here one of 524 ms).
        assert!(sim.first(3_390 * MS));
        assert_eq!(sim.h.by, BY_QUIET);
        assert_eq!(sim.hole(3_390 * MS, 524 * MS), Some(3_914 * MS), "no frame budget");
        sim.frames(5, 3_914 * MS, 5_940 * MS, 10 * MS);
        sim.tick(5_940 * MS);
        assert!(!sim.h.on);
        // 00:55:06-11: 187 ms.
        sim.frames(5, 5_940 * MS, 21 * S, 10 * MS);
        assert!(sim.first(21 * S));
        assert_eq!(sim.hole(21 * S, 187 * MS), Some(21_187 * MS));
        sim.frames(5, 21_187 * MS, 26 * S, 10 * MS);
        sim.tick(26 * S);
        // 00:55:31.5: 1 ms; no frame line or hole wait closes it in time.
        sim.frames(5, 26 * S, 46_520 * MS, 10 * MS);
        assert!(sim.first(46_520 * MS));
        assert_eq!(sim.hole(46_520 * MS, MS), Some(46_521 * MS));
        sim.frames(5, 46_521 * MS, 49_277 * MS, 2 * MS);
        assert_eq!(sim.lines.len(), 2);

        // 00:55:34.34, frame 14218, its first new pipeline. The menu hold is
        // still on with its tail passed (batch4 stopped here).
        let entry = 49_341 * MS;
        assert!(sim.h.on);
        assert_eq!(sim.h.idle(entry, &sim.cfg), Some("no hole draw waited for its tail"));
        assert!(sim.first(entry), "world entry holds");
        assert_eq!(sim.lines.len(), 3, "the menu hold is written first");
        assert_eq!((sim.h.by, sim.h.at, sim.h.cap_at, sim.sig.load_at), (BY_QUIET, entry, entry, entry));
        // Its 361 new pipelines; the world is entered at the 256th.
        for n in 2..=361 {
            assert!(sim.first(entry + n * 10));
            if n == 256 {
                sim.sig.world = true;
            }
        }
        // 1,000 hole draws wait until made (12 ms each here): no frame budget.
        let mut t = entry + 4 * MS;
        for _ in 0..1_000 {
            let end = sim.hole(t, 12 * MS).expect("held");
            assert_eq!(end, t + 12 * MS, "made, not cut");
            t = end;
        }
        assert!(t < entry + 20 * S, "inside one stall");
        // The frame ends; the world runs on with all its pipelines made.
        sim.end_frame(4_000, t + MS);
        sim.frames(4_000, t + MS, t + 2_100 * MS, 100 * MS);
        sim.tick(t + 2_100 * MS);
        assert!(!sim.h.on);
        assert_eq!(sim.lines[3], (BY_QUIET, 1_000, 0, false), "load hold: 0 hole draws dropped, cap hit: no");

        // Streaming in (frame 14224, 5 s on, 122 new pipelines): its 8th
        // holds again, its cap counted from world entry.
        let more = t + 5 * S;
        sim.frames(1_058, t + 2_100 * MS, more, 100 * MS);
        for _ in 1..8 {
            assert!(!sim.first(more));
        }
        assert!(sim.first(more));
        assert_eq!((sim.h.by, sim.h.cap_at), (BY_SETTLE, entry));
        assert_eq!(sim.hole(more, 300 * MS), Some(more + 300 * MS));
        sim.end_frame(3_996, more + 400 * MS);
        sim.frames(3_996, more + 400 * MS, more + 2_400 * MS, 100 * MS);
        sim.tick(more + 2_400 * MS);
        assert_eq!(sim.lines[4], (BY_SETTLE, 1, 0, false));
        // Frame 14314 (16 s on; later here, the holds stretch the clock).
        let again = entry + 45 * S;
        sim.frames(2_563, more + 2_400 * MS, again, 100 * MS);
        for _ in 0..88 {
            sim.first(again);
        }
        assert_eq!((sim.h.on, sim.h.by), (true, BY_SETTLE));
        assert_eq!(sim.hole(again, 2 * S), Some(again + 2 * S));
        sim.end_frame(2_563, again + 2_100 * MS);
        sim.frames(2_563, again + 2_100 * MS, again + 4_200 * MS, 100 * MS);
        sim.tick(again + 4_200 * MS);
        assert_eq!(sim.lines.len(), 6);

        // A camera cut in play past the load's first minute: level 2.
        let cut = entry + 61 * S;
        sim.frames(4_000, again + 4_200 * MS, cut, 100 * MS);
        for _ in 0..300 {
            assert!(!sim.first(cut), "in play: no hold");
        }
        assert_eq!(sim.hole(cut, 300 * MS), None);
        assert_eq!(sim.lines.len(), 6);
    }

    /// Gate level 3 (b): the world's first frame (256 new pipelines) is a load at
    /// the first entry even if the loading screen was never quiet, and at a
    /// later one within 5 s of a loading screen's end; a cut in play is not.
    #[test]
    fn the_worlds_first_frame_is_a_load_after_a_loading_screen_only() {
        let mut sim = Sim::new(MS, false);
        sim.frames(600, MS, 10 * S, 10 * MS);
        for _ in 1..256 {
            assert!(!sim.first(10 * S));
        }
        assert!(sim.first(10 * S), "the first world entry");
        assert_eq!(sim.h.by, BY_BURST);

        let late = |end_busy: u64| {
            let mut sim = Sim::new(MS, true);
            sim.frames(4_000, MS, 10 * S, 100 * MS);
            sim.frames(5, 10 * S, 20 * S, 10 * MS);
            // The loading screen's last frames are busy (over 500).
            sim.frames(600, 20 * S, end_busy, 50 * MS);
            assert_eq!(sim.sig.quiet_end_at, 20_050 * MS);
            for _ in 1..256 {
                assert!(!sim.first(end_busy));
            }
            sim.first(end_busy)
        };
        assert!(late(22 * S), "2 s after the loading screen");
        assert!(!late(26 * S), "6 s after: in play");

        let mut sim = Sim::new(MS, true);
        sim.frames(4_000, MS, 60 * S, 50 * MS);
        for _ in 0..300 {
            assert!(!sim.first(60 * S), "a cut in play");
        }
    }

    /// Gate level 3 (b): holds that open again after a load share its 60 s cap; at
    /// the cap the rest is level 2 until the world draws a busy frame.
    #[test]
    fn holds_after_a_load_share_its_cap() {
        let mut sim = Sim::new(MS, true);
        sim.frames(5, MS, 3 * S, 10 * MS);
        let load = 3 * S;
        assert!(sim.first(load));
        assert_eq!(sim.hole(load, 100 * MS), Some(load + 100 * MS));
        sim.end_frame(4_000, load + 200 * MS);
        sim.frames(4_000, load + 200 * MS, load + 2_200 * MS, 100 * MS);
        sim.tick(load + 2_200 * MS);
        assert!(!sim.h.on);
        let late = load + 59 * S;
        sim.frames(4_000, load + 2_200 * MS, late, 100 * MS);
        for _ in 0..8 {
            sim.first(late);
        }
        assert_eq!((sim.h.on, sim.h.by), (true, BY_SETTLE));
        assert_eq!(sim.hole(late, 5 * S), Some(load + 60 * S), "never past the load's cap");
        assert_eq!(sim.hole(load + 60 * S, MS), None);
        assert_eq!(*sim.lines.last().unwrap(), (BY_SETTLE, 1, 1, true));
        assert!(!sim.sig.rearm);
        sim.frames(5, load + 60 * S, load + 63 * S, 10 * MS);
        assert!(!sim.first(load + 63 * S), "after a cap hit: none until a busy frame");
        sim.end_frame(4_000, load + 63_100 * MS);
        assert!(sim.sig.rearm);
        // With the settle window off nothing opens again.
        let mut sim = Sim::new(MS, true);
        sim.cfg.settle_us = 0;
        sim.frames(5, MS, 3 * S, 10 * MS);
        assert!(sim.first(3 * S));
        sim.hole(3 * S, MS);
        sim.end_frame(4_000, 3_100 * MS);
        sim.frames(4_000, 3_100 * MS, 10 * S, 100 * MS);
        for _ in 0..40 {
            sim.first(10 * S);
        }
        assert!(!sim.h.on);
    }

    /// Gate level 3: the hold's level logic on a clock of its own: a wait has
    /// no frame budget (only the stall bound and the cap), a stall is cut at
    /// its bound and rests at level 2, a hold ends after its tail, and at its
    /// cap it falls back to level 2 for good.
    #[test]
    fn the_load_hold_waits_unbudgeted_within_its_stall_and_cap() {
        let c = hold_cfg_from(|_| None);
        let s = 1_000_000;
        let mut h = Hold::IDLE;
        assert_eq!(h.begin(5 * s, &c), Begin::Off, "no hold: level 2");
        let t0 = 10 * s;
        h.open(t0, 7, 3 * s, 100);
        // The first wait: until the stall's bound (20 s), far past 250 ms.
        assert_eq!(h.begin(t0, &c), Begin::Wait(t0 + 20 * s));
        // A second thread waits beside it in the same stall.
        assert_eq!(h.begin(t0 + 100, &c), Begin::Wait(t0 + 20 * s));
        h.end(t0 + 8 * s, t0, 7, true);
        h.end(t0 + 8 * s, t0 + 100, 7, true);
        assert_eq!(h.longest_us, 8 * s);
        // The next frame's waits come within the gap: the same stall.
        assert_eq!(h.begin(t0 + 8 * s + 100_000, &c), Begin::Wait(t0 + 20 * s));
        h.end(t0 + 20 * s, t0 + 8 * s + 100_000, 8, false);
        // Its bound is reached: cut, rest at level 2, then hold again.
        assert_eq!(h.begin(t0 + 20 * s + 10, &c), Begin::Budget);
        assert_eq!(h.cuts, 1);
        assert_eq!(h.begin(t0 + 20 * s + 500_000, &c), Begin::Budget, "resting");
        assert_eq!(h.begin(t0 + 21 * s + 20, &c), Begin::Wait(t0 + 41 * s + 20), "a new stall");
        h.end(t0 + 21 * s + 30, t0 + 21 * s + 20, 9, true);
        // After a pause longer than the gap, a new stall begins.
        assert_eq!(h.begin(t0 + 22 * s, &c), Begin::Wait(t0 + 42 * s));
        h.end(t0 + 22 * s + 10, t0 + 22 * s, 10, true);
        assert_eq!((h.waits, h.made, h.dropped, h.budgeted), (5, 4, 1, 2));
        // Nothing waited for its tail: the hold ends.
        assert_eq!(h.idle(t0 + 23 * s, &c), None);
        let mut tail = Hold::IDLE;
        tail.open(t0, 7, 0, 0);
        assert_eq!(tail.idle(t0 + 2 * s, &c), Some("no hole draw waited for its tail"));
        assert!(!tail.cap_hit);
        // The cap: a wait never runs past it, and at it the hold ends.
        let mut cap = Hold::IDLE;
        cap.open(t0, 7, 0, 0);
        let mut at = t0;
        for frame in 0..3 {
            match cap.begin(at, &c) {
                Begin::Wait(until) => {
                    assert!(until <= t0 + 60 * s);
                    cap.end(until, at, frame, false);
                    at = until + 1;
                }
                Begin::Budget => at += 1_000_001,
                other => panic!("{other:?}"),
            }
        }
        let late = t0 + 60 * s;
        assert_eq!(cap.begin(late, &c), Begin::Closed("its cap (VICTORY_GATE_MAX_S)"));
        assert!(cap.cap_hit);
        // While a wait is in progress the frame line leaves it be.
        let mut busy = Hold::IDLE;
        busy.open(t0, 7, 0, 0);
        assert!(matches!(busy.begin(t0, &c), Begin::Wait(_)));
        assert_eq!(busy.idle(t0 + 70 * s, &c), None);
    }

    /// Gate level 3: under a hold a hole draw waits past the level-2 budget
    /// until its pipeline is made; a blend and no hold go to level 2; a
    /// deadline ends a wait for one never made. Timing: run alone (`--exact`).
    #[test]
    fn a_held_hole_draw_waits_for_its_pipeline_past_the_budget() {
        let new = |blend: bool| {
            let colour = Some(windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R8G8B8A8_UNORM);
            let p = Pending::new(Vec::new(), Some(Box::new(state(colour, blend, false, 0))));
            p.queue_state.store(MAKING, Ordering::Relaxed);
            Arc::new(p)
        };
        let slow = new(false);
        assert!(!wait_hold(&slow, 9_100_001, None), "no hold: level 2");
        {
            let mut h = hold_lock();
            h.open(now_us(), 9_100_001, 2_000_000, JOBS_DONE.load(Ordering::Relaxed));
            HOLD_ON.store(true, Ordering::Relaxed);
        }
        let maker = {
            let slow = slow.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(600));
                slow.make();
            })
        };
        let began = Instant::now();
        assert!(wait_hold(&slow, 9_100_001, None));
        let waited = began.elapsed();
        maker.join().unwrap();
        assert!(slow.made.get().is_some());
        assert!(waited >= Duration::from_millis(550) && waited < Duration::from_secs(5), "{waited:?}");
        let blend = new(true);
        let began = Instant::now();
        assert!(!wait_hold(&blend, 9_100_001, None), "a blend goes to level 2 (dropped there)");
        assert!(began.elapsed() < Duration::from_millis(50));
        {
            let h = hold_lock();
            assert_eq!((h.waits, h.made, h.dropped, h.active), (1, 1, 0, 0));
            assert!(h.longest_us >= 550_000);
        }
        // A deadline ends the wait of one never made.
        let never = new(false);
        let began = Instant::now();
        wait_until(&never, now_us() + 120_000);
        let waited = began.elapsed();
        assert!(waited >= Duration::from_millis(110) && waited < Duration::from_secs(2), "{waited:?}");
        let mut h = hold_lock();
        hold_close(&mut h, now_us(), "test");
        assert!(!HOLD_ON.load(Ordering::Relaxed));
    }
}
