//! Live switches of the CPU-preparing work (PERFBIG, 2026-11-27): each is
//! a runtime value, read first from its launch variable and set while the
//! title runs by the mod menu and the control port (`set_switch`,
//! `list_switches`), so that one session measures both sides in the same
//! scene.
//!
//! The first choice of each is its launch default: what the code did
//! before the switch, or (PERF7's descriptor-copy switches, whose tests
//! prove the same slots either way) the faster way, `1`. A switch whose choices end in `alt` takes its first two
//! choices in turn, [`ALT_SECONDS`] each, from the moment `alt` was chosen
//! (the first of them first); [`line`], on the frame lines, says which one
//! the frames of that line ran under, or that they ran under both.

use std::sync::atomic::{AtomicU8, AtomicU64, Ordering::Relaxed};

/// How long each half of an `alt` lasts.
pub(crate) const ALT_SECONDS: u64 = 20;

/// A live switch.
pub(crate) struct Live {
    /// The control port's and the menu's name.
    pub name: &'static str,
    /// The launch variable.
    pub var: &'static str,
    /// The values it takes, as text; the first is what the code did before
    /// the switch, and the launch default.
    pub choices: &'static [&'static str],
    /// What it does, for the menu.
    pub what: &'static str,
    /// 0: not read yet; else one more than the choice.
    state: AtomicU8,
}

impl Live {
    const fn new(name: &'static str, var: &'static str, choices: &'static [&'static str], what: &'static str) -> Self {
        Self { name, var, choices, what, state: AtomicU8::new(0) }
    }

    /// The choice made (`alt` itself, if that is it).
    pub(crate) fn chosen(&self) -> usize {
        match self.state.load(Relaxed) {
            0 => {
                let at = parse(self.choices, std::env::var(self.var).ok().as_deref()).unwrap_or(0);
                // A value set meanwhile (the menu, the port) is kept.
                if self.state.compare_exchange(0, at as u8 + 1, Relaxed, Relaxed).is_ok() && self.is_alt(at) {
                    alt_begin();
                }
                usize::from(self.state.load(Relaxed)).saturating_sub(1)
            }
            s => usize::from(s) - 1,
        }
    }

    fn is_alt(&self, at: usize) -> bool {
        self.choices.get(at) == Some(&"alt")
    }

    /// The choice in effect now: with `alt`, the first or the second.
    pub(crate) fn now(&self) -> usize {
        let at = self.chosen();
        if self.is_alt(at) { usize::from(alt_second()) } else { at }
    }

    /// [`Live::now`] as its text.
    pub(crate) fn now_text(&self) -> &'static str {
        self.choices[self.now()]
    }

    /// Whether the choice in effect is not the first (for on/off switches:
    /// on).
    pub(crate) fn on(&self) -> bool {
        self.now() != 0
    }

    /// Sets the switch from `value` (one of its choices), or says why not.
    pub(crate) fn set(&self, value: &str) -> Result<(), String> {
        let Some(at) = parse(self.choices, Some(value)) else {
            return Err(format!("{}: {value:?} is not one of {}", self.name, self.choices.join(", ")));
        };
        if self.name == "wc_no_back" && self.choices[at] == "2" && !crate::wcnoback::upstream_launched() {
            return Err(format!("{}: 2 (upstream's rule) is a launch value only: start with {}=2", self.name, self.var));
        }
        if self.is_alt(at) {
            alt_begin();
        }
        self.state.store(at as u8 + 1, Relaxed);
        Ok(())
    }

    /// What `list_switches` shows: the choice, and with `alt` the half now.
    pub(crate) fn text(&self) -> String {
        let at = self.chosen();
        if self.is_alt(at) { format!("alt (now {})", self.now_text()) } else { self.choices[at].to_string() }
    }

    /// The choice after the one made, for the menu's button.
    pub(crate) fn next(&self) -> &'static str {
        self.choices[(self.chosen() + 1) % self.choices.len()]
    }
}

/// `value` as one of `choices`: the choice itself; for a switch of `0` and
/// `1`, also `off`/`on`/`false`/`true`.
fn parse(choices: &[&str], value: Option<&str>) -> Option<usize> {
    let v = value?.trim();
    choices.iter().position(|c| *c == v).or_else(|| {
        let flag = match v {
            "off" | "false" => "0",
            "on" | "true" => "1",
            _ => return None,
        };
        choices.iter().position(|c| *c == flag)
    })
}

/// When the `alt` halves began ([`crate::host::coarse_ms`]); `u64::MAX`: no
/// switch has been `alt`.
static ALT_FROM: AtomicU64 = AtomicU64::new(u64::MAX);

/// The halves begin again from now, the first first.
fn alt_begin() {
    ALT_FROM.store(alt_clock(), Relaxed);
}

/// [`crate::host::coarse_ms`] an hour on: a moment before it (a test's) is
/// a plain subtraction away even in a process's first seconds.
fn alt_clock() -> u64 {
    crate::host::coarse_ms() + 3_600_000
}

/// The number of the `alt` half under way (0, 1, 2 ...: even ones are the
/// first choice), if any switch has been `alt`. A few nanoseconds: the
/// system's tick.
fn alt_half() -> Option<u64> {
    let from = ALT_FROM.load(Relaxed);
    (from != u64::MAX).then(|| alt_clock().saturating_sub(from) / (ALT_SECONDS * 1000))
}

/// Whether an `alt` switch takes its second choice now.
fn alt_second() -> bool {
    alt_half().is_some_and(|h| h % 2 == 1)
}

/// How many frames after a draw last read a title slot through a table the
/// heaps' records pass and the buffer pass leave what the title copies
/// there to the draws (`VICTORY_TABLED_FRAMES`; FX #1414's
/// `VICTORY_TABLED_ALL_FRAMES`, on this tree's own table stamps). 8: as
/// before. A longer window leaves more of the title's per-draw table records
/// unmirrored (the title makes its tables in a ring of slots that comes
/// round some frames later); a slot it leaves is looked at again when its
/// window ends, whether or not anything writes its page again
/// (`descriptor::host::Retries`, after Filip722's fix of #1414's expiry).
pub(crate) static TABLED_FRAMES: Live = Live::new(
    "tabled_frames",
    "VICTORY_TABLED_FRAMES",
    TABLED_CHOICES,
    "Table slots left to their draws, frames (VICTORY_TABLED_FRAMES)",
);

/// Whether the title memory a submission's texture read-backs (`backs`, a
/// texture copied to a buffer, then into title memory when its flight lands)
/// fill counts as written by that flight in the air, as its texture
/// copy-backs do (`VICTORY_READBACK_PENDING=1`; off: as before). Then a
/// later CPU copy of those bytes waits for the flight instead of reading what
/// was there before it landed (gomeaw, avatarmanz/VIctory#150, picked in
/// notquiteog/victory-nvidia f99ea56b).
pub(crate) static READBACK_PENDING: Live = Live::new(
    "readback_pending",
    "VICTORY_READBACK_PENDING",
    ON_OFF_ALT,
    "Texture read-backs count as in the air (VICTORY_READBACK_PENDING)",
);

/// Whether a draw's table fill gathers its listed views' descriptor copies
/// into one `CopyDescriptors` call (`VICTORY_LIST_COPY_BATCH`, default 1;
/// 0: one `CopyDescriptorsSimple` each, as before). PERF7's own take of
/// TaynanGT/Vice-Tay#272 (3caeac1f): `descriptor::host::ListCopies`.
pub(crate) static LIST_COPY_BATCH: Live = Live::new(
    "list_copy_batch",
    "VICTORY_LIST_COPY_BATCH",
    ON_FIRST_ALT,
    "Table fills: one descriptor-copy call per table (VICTORY_LIST_COPY_BATCH)",
);

/// Whether the title's contiguous descriptor copies (`CopyDescriptorsSimple`
/// of `n`, and each range of `CopyDescriptors`) are mirrored to the host
/// under one look-up of their heap (`VICTORY_COPY_RUN_MIRROR`, default 1;
/// 0: a look-up per slot, as before). After Marvisak/VIctory#3265
/// (6c8fc754), on this tree's own mirroring: `descriptor::mirror_run`.
pub(crate) static COPY_RUN_MIRROR: Live = Live::new(
    "copy_run_mirror",
    "VICTORY_COPY_RUN_MIRROR",
    ON_FIRST_ALT,
    "Title descriptor copies mirrored per run (VICTORY_COPY_RUN_MIRROR)",
);

/// Whether a new arena of lists' upload memory is reserved (and its shadow
/// registered) with the arenas' lock let go (`VICTORY_UPLOAD_RESERVE_UNLOCKED`,
/// default 1; 0: under it, as before). After whiteh4cker-tr/foxhound_sm86
/// 6efeeee1, without its smaller reservations: the same arenas, made while
/// other threads take and free blocks.
pub(crate) static UPLOAD_RESERVE_UNLOCKED: Live = Live::new(
    "upload_reserve_unlocked",
    "VICTORY_UPLOAD_RESERVE_UNLOCKED",
    ON_FIRST_ALT,
    "Upload arenas reserved outside their lock (VICTORY_UPLOAD_RESERVE_UNLOCKED)",
);

/// Whether a submission's sends to the card's memory are laid out in one
/// pass over each copy's ranges (`VICTORY_SEND_ONE_PASS`, default 0: the
/// three passes as before; 1: one pass). After TaynanGT/Vice-Tay#286 (a9b49046, PREP8):
/// `host::send::laid_out`, whose test proves the same places.
pub(crate) static SEND_ONE_PASS: Live = Live::new(
    "send_one_pass",
    "VICTORY_SEND_ONE_PASS",
    ON_OFF_ALT,
    "Card sends laid out in one pass (VICTORY_SEND_ONE_PASS)",
);

/// Whether a submission's upload copies are filled while the lists of its
/// card sync and compare are recorded (`VICTORY_SEND_OVERLAP`, default 1;
/// 0: taken first, then recorded, as before). After
/// trustno1-coder/VIctory-NVIDIA#1403: `host::send::prepare`.
pub(crate) static SEND_OVERLAP: Live = Live::new(
    "send_overlap",
    "VICTORY_SEND_OVERLAP",
    ON_FIRST_ALT,
    "Card sends: copies overlap list recording (VICTORY_SEND_OVERLAP)",
);

/// Whether the shadow's under-writes slots are read without their lock
/// (`VICTORY_UNDER_LOCKFREE`, default 1; 0: under it, as before). After
/// trustno1-coder/VIctory-NVIDIA#1400 (qlfu): `shadow::UnderSlots`.
pub(crate) static UNDER_LOCKFREE: Live = Live::new(
    "under_lockfree",
    "VICTORY_UNDER_LOCKFREE",
    ON_FIRST_ALT,
    "Under-writes slots read lock-free (VICTORY_UNDER_LOCKFREE)",
);

/// Whether the host lists of landed flights are reset and given back by
/// the thread that settles flights (`victory-late-wait`) instead of by the
/// submitting thread after each flight it sends (`VICTORY_LAND_ON_HELPER=1`;
/// 0: as before). After TaynanGT/Vice-Tay#284 fc5c64bd (PREP8).
pub(crate) static LAND_ON_HELPER: Live = Live::new(
    "land_on_helper",
    "VICTORY_LAND_ON_HELPER",
    ON_OFF_ALT,
    "Landed lists reset on the helper thread (VICTORY_LAND_ON_HELPER)",
);

/// Whether resources let go on threads other than the submitting one wait
/// in a batch of the thread's own before they join the retired list, which
/// every recording thread locks (`VICTORY_BATCH_RETIRE=1`; 0: one lock a
/// resource, as before). After TaynanGT/Vice-Tay#295 (3e83d9d1, f31478fc;
/// PREP8): `host::RetiredBatch`.
pub(crate) static BATCH_RETIRE: Live = Live::new(
    "batch_retire",
    "VICTORY_BATCH_RETIRE",
    ON_OFF_ALT,
    "Retired resources batched per thread (VICTORY_BATCH_RETIRE)",
);

/// Whether a texture's refresh first reads its memory through the kernel
/// with no lock on the runtime's mappings, kept only if no change of
/// mapping began or ended meanwhile (`crate::watch::changes`), and takes
/// the lock (as before) only if that read failed or a level on demand
/// changed (`VICTORY_REFRESH_LOCKLESS=1`; 0: as before). After
/// trustno1-coder/VIctory-NVIDIA#59 (9d7eda84): `texture::Staging::refresh_lockless`.
pub(crate) static REFRESH_LOCKLESS: Live = Live::new(
    "refresh_lockless",
    "VICTORY_REFRESH_LOCKLESS",
    ON_OFF_ALT,
    "Texture refreshes read without the mapping lock (VICTORY_REFRESH_LOCKLESS)",
);

/// Whether the textures due are refreshed in groups of
/// [`REFRESH_GROUP`], a group under one take of the mapping lock
/// (`VICTORY_REFRESH_BATCH=1`; 0: one take each, as before). After
/// trustno1-coder/VIctory-NVIDIA#59 (0c6a6364): `texture::refresh_group`.
pub(crate) static REFRESH_BATCH: Live = Live::new(
    "refresh_batch",
    "VICTORY_REFRESH_BATCH",
    ON_OFF_ALT,
    "Texture refreshes grouped under one mapping lock (VICTORY_REFRESH_BATCH)",
);

/// Of [`REFRESH_BATCH`]: textures a group.
pub(crate) const REFRESH_GROUP: usize = 8;

/// Whether a write-watch asking about a range with a block known to be
/// view memory (`crate::watch` `VIEWS`, from the kernel's own word) is not
/// made: the kernel refuses such a range (`VICTORY_SKIP_VIEW_ASK=1`; 0: asked
/// and refused, as before). After TaynanGT/Vice-Tay#294 (2349734c).
pub(crate) static SKIP_VIEW_ASK: Live = Live::new(
    "skip_view_ask",
    "VICTORY_SKIP_VIEW_ASK",
    ON_OFF_ALT,
    "Write-watch askings of known views skipped (VICTORY_SKIP_VIEW_ASK)",
);

/// [`REFRESH_LOCKLESS`] in effect now.
pub(crate) fn refresh_lockless() -> bool {
    REFRESH_LOCKLESS.now_text() == "1"
}

/// Textures a refresh group: [`REFRESH_GROUP`] with [`REFRESH_BATCH`] on, else 1.
pub(crate) fn refresh_group() -> usize {
    if REFRESH_BATCH.now_text() == "1" { REFRESH_GROUP } else { 1 }
}

/// [`SKIP_VIEW_ASK`] in effect now.
pub(crate) fn skip_view_ask() -> bool {
    SKIP_VIEW_ASK.now_text() == "1"
}

/// [`SEND_ONE_PASS`] in effect now.
pub(crate) fn send_one_pass() -> bool {
    SEND_ONE_PASS.now_text() == "1"
}

/// [`SEND_OVERLAP`] in effect now.
pub(crate) fn send_overlap() -> bool {
    SEND_OVERLAP.now_text() == "1"
}

/// [`UNDER_LOCKFREE`] in effect now.
pub(crate) fn under_lockfree() -> bool {
    UNDER_LOCKFREE.now_text() == "1"
}

/// [`LAND_ON_HELPER`] in effect now.
pub(crate) fn land_on_helper() -> bool {
    LAND_ON_HELPER.now_text() == "1"
}

/// [`BATCH_RETIRE`] in effect now.
pub(crate) fn batch_retire() -> bool {
    BATCH_RETIRE.now_text() == "1"
}

/// [`UPLOAD_RESERVE_UNLOCKED`] in effect now.
pub(crate) fn upload_reserve_unlocked() -> bool {
    UPLOAD_RESERVE_UNLOCKED.now_text() == "1"
}

/// [`LIST_COPY_BATCH`] in effect now.
pub(crate) fn list_copy_batch() -> bool {
    LIST_COPY_BATCH.now_text() == "1"
}

/// [`COPY_RUN_MIRROR`] in effect now.
pub(crate) fn copy_run_mirror() -> bool {
    COPY_RUN_MIRROR.now_text() == "1"
}

/// The choices of an on/off switch that is on by default.
pub(crate) const ON_FIRST_ALT: &[&str] = &["1", "0", "alt"];

/// Of [`copied`]: the descriptor copies of table fills' listed views
/// (`ListCopies`).
pub(crate) const COPY_LISTED: usize = 0;
/// Of [`copied`]: the host's other single copies (`HostHeap::copy_to`: views
/// made in its staging slots).
pub(crate) const COPY_MADE: usize = 1;

/// Per kind of copy: driver calls, descriptors, time-stamp ticks in them.
static COPIES: [[AtomicU64; 3]; 2] = [const { [const { AtomicU64::new(0) }; 3] }; 2];

thread_local! {
    /// This thread's [`COPIES`] not added yet (added each 64 calls: a
    /// shared counter per call would cost more than it measures).
    static COPIES_HERE: std::cell::Cell<[[u64; 3]; 2]> = const { std::cell::Cell::new([[0; 3]; 2]) };
}

/// The processor's time stamp (a few nanoseconds to read).
#[inline]
pub(crate) fn ticks() -> u64 {
    #[cfg(target_arch = "x86_64")]
    // SAFETY: every x86-64 processor has the time-stamp counter.
    unsafe {
        core::arch::x86_64::_rdtsc()
    }
    #[cfg(not(target_arch = "x86_64"))]
    0
}

/// A driver descriptor-copy call of kind `kind` made `descriptors`, begun at
/// [`ticks`] `from`.
#[inline]
pub(crate) fn copied(kind: usize, descriptors: u64, from: u64) {
    let spent = ticks().wrapping_sub(from);
    let _ = COPIES_HERE.try_with(|here| {
        let mut all = here.get();
        let mine = &mut all[kind];
        mine[0] += 1;
        mine[1] += descriptors;
        mine[2] += spent;
        if mine[0] >= 64 {
            for (to, n) in COPIES[kind].iter().zip(*mine) {
                to.fetch_add(n, Relaxed);
            }
            *mine = [0; 3];
        }
        here.set(all);
    });
}

/// The last frame line's copies a frame: of [`COPY_LISTED`] and
/// [`COPY_MADE`], ms, calls, descriptors (as `f64` bits), for `get_stats`.
static COPY_LINE: [[AtomicU64; 3]; 2] = [const { [const { AtomicU64::new(0) }; 3] }; 2];

/// [`COPY_LINE`]: per kind, ms, calls and descriptors a frame.
pub(crate) fn copy_line() -> [[f64; 3]; 2] {
    COPY_LINE.each_ref().map(|k| k.each_ref().map(|v| f64::from_bits(v.load(Relaxed))))
}

/// Since the last call: per kind, ms, calls and descriptors a frame (time
/// stamps turned into time against the clock since then).
fn copies_per_frame(frames: f64) -> Option<[[f64; 3]; 2]> {
    static LAST: std::sync::Mutex<Option<(u64, std::time::Instant)>> = std::sync::Mutex::new(None);
    let (now_ticks, now) = (ticks(), std::time::Instant::now());
    let last = LAST.lock().unwrap_or_else(|e| e.into_inner()).replace((now_ticks, now));
    let taken = COPIES.each_ref().map(|k| k.each_ref().map(|v| v.swap(0, Relaxed)));
    let (from_ticks, from) = last?;
    let ns = now.duration_since(from).as_nanos() as f64;
    let per_ns = now_ticks.wrapping_sub(from_ticks) as f64 / ns.max(1.0);
    if frames <= 0.0 || per_ns <= 0.0 {
        return None;
    }
    Some(taken.map(|[calls, descriptors, spent]| {
        [spent as f64 / per_ns / 1e6 / frames, calls as f64 / frames, descriptors as f64 / frames]
    }))
}

/// The names (for `get_stats`) of the last frame line's split of the
/// preparing, a frame: the release frame line's copies, textures and
/// copying back, then the diagnostics split of the submitting thread
/// (`host::split_line`, 0 in a plain release build), then the descriptor
/// heaps' sync and the GPU-direct sync engine (`VICTORY_GPU_SYNC`).
pub(crate) const PREP_NAMES: [&str; 30] = [
    "prep_copies_ms",
    "prep_copies_mb",
    "prep_textures_ms",
    "prep_textures_mb",
    "copy_back_ms",
    "copy_back_mb",
    "split_write_watch_ms",
    "split_write_watch_finding_ms",
    "split_under_writes_ms",
    "split_list_steps_ms",
    "split_refreshes_ms",
    "split_copies_fills_ms",
    "split_snapshots_ms",
    "split_card_copies_ms",
    "split_sending_ms",
    "split_lock_wait_ms",
    "split_card_planning_ms",
    "split_flight_wait_ms",
    "split_heaps_records_ms",
    "split_heaps_end_ms",
    "heap_sync_ms",
    "gpu_sync_prepare_ms",
    "gpu_sync_finish_ms",
    "gpu_sync_mb",
    "copy_back_wait_ms",
    "copy_back_fetch_mb",
    "host_buffers_made_per_s",
    "host_buffers_reused_per_s",
    "new_memory_wait_ms",
    "mapping_lock_wait_ms",
];

/// Indices into [`PREP_NAMES`].
pub(crate) mod prep {
    pub(crate) const COPIES_MS: usize = 0;
    pub(crate) const SPLIT: usize = 6;
    pub(crate) const HEAP_SYNC_MS: usize = 20;
    pub(crate) const GPU_SYNC: usize = 21;
    pub(crate) const COPY_BACK_WAIT_MS: usize = 24;
    pub(crate) const BUFFERS: usize = 26;
}

/// [`PREP_NAMES`]' values (`f64` bits), stored when the frame line is made.
static PREP: [AtomicU64; 30] = [const { AtomicU64::new(0) }; 30];

/// Stores `values` from [`PREP_NAMES`] index `at` on.
pub(crate) fn set_prep(at: usize, values: &[f64]) {
    for (to, v) in PREP.iter().skip(at).zip(values) {
        to.store(v.to_bits(), Relaxed);
    }
}

/// The last frame line's split of the preparing, as named by [`PREP_NAMES`].
pub(crate) fn prep_line() -> [f64; 30] {
    PREP.each_ref().map(|v| f64::from_bits(v.load(Relaxed)))
}

/// [`TABLED_FRAMES`]'s choices.
pub(crate) const TABLED_CHOICES: &[&str] = &["8", "60", "240", "alt"];

pub(crate) static ASK_FIRST: Live = Live::new(
    "ask_first",
    "VICTORY_ASK_FIRST",
    ON_OFF_ALT,
    "Overlap the submission's write-watch queries with planning (VICTORY_ASK_FIRST)",
);

pub(crate) static CARD_PASS_BATCH: Live = Live::new(
    "card_pass_batch",
    "VICTORY_CARD_PASS_BATCH",
    ON_OFF_ALT,
    "Batch card hash and compare passes (VICTORY_CARD_PASS_BATCH)",
);

pub(crate) static CHANGED_RUNS: Live = Live::new(
    "changed_runs",
    "VICTORY_CHANGED_RUNS",
    ON_OFF_ALT,
    "Find changed byte runs with SSE2 (VICTORY_CHANGED_RUNS)",
);

/// Host lists pooled deeper, and new ones taken from the pool
/// (`VICTORY_LIST_POOL_BIG=1`; 0: as before). After RAZDA4A-XEN 659d074 and
/// 4e6f7ed (GPL-3.0-or-later): idle lists may hold 512 MiB of scratch (256),
/// idle preludes up to 512 (128), and `list::boxed` takes an idle list
/// through `fresh_list` instead of always making one.
pub(crate) static LIST_POOL_BIG: Live = Live::new(
    "list_pool_big",
    "VICTORY_LIST_POOL_BIG",
    ON_OFF_ALT,
    "Deeper idle host-list pool, new lists taken from it (VICTORY_LIST_POOL_BIG)",
);

/// [`LIST_POOL_BIG`] in effect now.
pub(crate) fn list_pool_big() -> bool {
    LIST_POOL_BIG.now_text() == "1"
}

/// Readable-span look-ups of the card copies' places kept between
/// submissions (`VICTORY_MAPPED_CACHE=1`; 0: a kernel read of each page per
/// submission, as before). After RAZDA4A-XEN 98beb49 / 3609aa7:
/// `host::card_steps::MappedCache`.
pub(crate) static MAPPED_CACHE: Live = Live::new(
    "mapped_cache",
    "VICTORY_MAPPED_CACHE",
    ON_OFF_ALT,
    "Readable-span cache across submissions (VICTORY_MAPPED_CACHE)",
);

/// [`MAPPED_CACHE`] in effect now.
pub(crate) fn mapped_cache() -> bool {
    MAPPED_CACHE.now_text() == "1"
}

/// Mapped upload/shared buffers of `HostList::upload` kept at `HostList::reset`
/// for later lists (`VICTORY_UPLOAD_POOL=1`; 0: freed at reset, as before).
/// After RAZDA4A-XEN 659d074 / 98beb49 (GPL-3.0-or-later): `host::UPLOAD_POOL`.
pub(crate) static UPLOAD_POOL: Live = Live::new(
    "upload_pool",
    "VICTORY_UPLOAD_POOL",
    ON_OFF_ALT,
    "Reuse mapped list upload buffers after reset (VICTORY_UPLOAD_POOL)",
);

/// [`UPLOAD_POOL`] in effect now.
pub(crate) fn upload_pool() -> bool {
    UPLOAD_POOL.now_text() == "1"
}

/// Modes of [`REFRESH_FROM_WRITERS`]: off, PR #7 exact, or PR #7 with the
/// three-part cap-512 hold and front-refresh fix.
pub(crate) const FROM_WRITERS_CHOICES: &[&str] = &["0", "1", "2"];

/// Refreshes under other copies' writes served via card-to-card copy from
/// the writer (`VICTORY_REFRESH_FROM_WRITERS`: `0` off, `1` PR #7, `2` fixed).
pub(crate) static REFRESH_FROM_WRITERS: Live = Live::new(
    "refresh_from_writers",
    "VICTORY_REFRESH_FROM_WRITERS",
    FROM_WRITERS_CHOICES,
    "Serve refreshes under other writers on card (VICTORY_REFRESH_FROM_WRITERS)",
);

/// [`REFRESH_FROM_WRITERS`] mode in effect now: `0` off, `1` PR #7, `2` fixed.
pub(crate) fn refresh_from_writers_mode() -> u8 {
    match REFRESH_FROM_WRITERS.now_text().trim() {
        "1" => 1,
        "2" => 2,
        _ => 0,
    }
}

/// The choices of an on/off switch.
pub(crate) const ON_OFF_ALT: &[&str] = &["0", "1", "alt"];

/// [`ALIAS_PROTECT_UNLOCKED`]'s: off, both sides, the faults' side alone,
/// the askings' side alone, both and off in turn.
pub(crate) const ALIAS_PROTECT_CHOICES: &[&str] = &["0", "1", "fault", "guard", "alt"];

/// Keep refreshes that a narrow title-memory write leaves untouched (Vice-Tay #388).
pub(crate) static KEEP_AHEAD: Live = Live::new(
    "keep_ahead",
    "VICTORY_KEEP_AHEAD",
    ON_OFF_ALT,
    "Keep unaffected refreshes after title writes (VICTORY_KEEP_AHEAD)",
);

/// A copy of ours into title memory at submission does first only the fills
/// and refreshes that read the bytes it writes, and forgets only the ahead
/// spans over them (`Batch::title_written_at`; after trustno1-coder/
/// VIctory-NVIDIA pull request #3524, commit a8ef506, Maverick0351a). A write
/// to pages the title shows at another address too does all of them, as
/// before.
pub(crate) static WRITTEN_AT: Live = Live::new(
    "written_at",
    "VICTORY_WRITTEN_AT",
    ON_OFF_ALT,
    "Title writes flush only the fills/refreshes they overlap (VICTORY_WRITTEN_AT)",
);

/// Limit short-timeout host-pressure reclaim to unmapped placed textures (trustno1 #394).
pub(crate) static HOST_TEXTURE_SCOPE: Live = Live::new(
    "host_texture_scope",
    "VICTORY_HOST_TEXTURE_SCOPE",
    &["0", "1"],
    "Limit host-pressure reclaim to unmapped placed textures (VICTORY_HOST_TEXTURE_SCOPE)",
);

/// Skip the synchronous full-heap texture pass before a decoration bake draw
/// (`VICTORY_BAKE_PASS_SKIP`, default 0: the pass runs, up to
/// `VICTORY_BAKE_TEXTURES_MS`, as before; 1: skipped, the draw uploads only
/// its own sources, `VICTORY_BAKE_SOURCES`). After trustno1 #423 (ec2fac516).
/// An explicit `VICTORY_BAKE_TEXTURES_MS` still wins.
pub(crate) static BAKE_PASS_SKIP: Live = Live::new(
    "bake_pass_skip",
    "VICTORY_BAKE_PASS_SKIP",
    ON_OFF_ALT,
    "Skip the ~1.5 s full-heap texture pass before bakes (VICTORY_BAKE_PASS_SKIP)",
);

/// Run a refresh `wide_each` of fewer than two pieces on the calling thread
/// instead of handing it to the workers (`VICTORY_WIDE_EACH_INLINE`, default
/// 0: as before; 1: inline). After TaynanGT/Vice-Tay#396 (3d840dbdc); its
/// page-scan half needs that tree's populated-page bitmap, not ported.
pub(crate) static WIDE_EACH_INLINE: Live = Live::new(
    "wide_each_inline",
    "VICTORY_WIDE_EACH_INLINE",
    ON_OFF_ALT,
    "Refresh jobs of 0-1 pieces run inline, no worker hand-off (VICTORY_WIDE_EACH_INLINE)",
);

/// Route `XMemAllocDefault` blocks of 1 MiB or more to a reservation with
/// `MEM_WRITE_WATCH`, so the GPU side copies only the pages the title wrote
/// (`VICTORY_WATCH_LARGE_XMEM`, default 0: the host heap, as before; 1:
/// watched). Read at each allocation: a change holds for later blocks (a
/// block frees the way it was made). After trustno1 #1038 (783242121).
pub(crate) static WATCH_LARGE_XMEM: Live = Live::new(
    "watch_large_xmem",
    "VICTORY_WATCH_LARGE_XMEM",
    &["0", "1"],
    "Write-watch large XMemAllocDefault blocks, later blocks only (VICTORY_WATCH_LARGE_XMEM)",
);

/// Slots one texture pass looks at and can only hold back for room before
/// it stops (`VICTORY_TEXTURE_HELD_CAP`, default 1024: as before; 128: each
/// such look costs the recording thread 15-20 us and makes nothing, 150-550
/// ms/s in a cutscene at the texture line; the slots not reached stay due).
/// After trustno1 #1095 (17e656855), which made 128 the default.
pub(crate) static TEXTURE_HELD_CAP: Live = Live::new(
    "texture_held_cap",
    "VICTORY_TEXTURE_HELD_CAP",
    &["1024", "128", "256"],
    "Texture pass stops after this many slots held back for room (VICTORY_TEXTURE_HELD_CAP)",
);

/// [`TEXTURE_HELD_CAP`] in effect now.
pub(crate) fn texture_held_cap() -> i32 {
    TEXTURE_HELD_CAP.now_text().trim().parse().unwrap_or(1024)
}

/// With the relay: whether a settle (a present, a blocking fence wait)
/// waits for the landings of what was in the line when it began, without
/// the submission lock (`VICTORY_SETTLE_UNLOCKED`, default 0: under it,
/// for the line to empty, as before). After trustno1-coder/VIctory-NVIDIA#1802
/// (101Leafy): `host::settle_now`.
pub(crate) static SETTLE_UNLOCKED: Live = Live::new(
    "settle_unlocked",
    "VICTORY_SETTLE_UNLOCKED",
    ON_OFF_ALT,
    "Settles wait for landings without the submission lock (VICTORY_SETTLE_UNLOCKED)",
);

/// With the present sent ahead (`VICTORY_LATE_WAIT` stage 3)
/// (`VICTORY_PRESENT_DRAIN`, default 0: the present flies with the others,
/// as before): at 1 every flight in the air is settled at the present,
/// before the next frame's first submission, so lists overlap freely inside
/// a frame (up to `late_wait_lists`) and never across a present; at 2 the
/// title's present returns only once the frame `VICTORY_PRESENT_GATE_FRAMES`
/// (1) before it has landed, as the console's frame period holds the title
/// back, and the card still overlaps frames. After
/// trustno1-coder/VIctory-NVIDIA#2185 (bemfavivaEC807E52, MagroDaniel):
/// `host::drain`.
/// [`PRESENT_DRAIN`]'s choices (also the mod menu's).
pub(crate) const PRESENT_DRAIN_CHOICES: &[&str] = &["0", "1", "2", "alt"];

pub(crate) static PRESENT_DRAIN: Live = Live::new(
    "present_drain",
    "VICTORY_PRESENT_DRAIN",
    PRESENT_DRAIN_CHOICES,
    "Flights settled at each present (1), or the title held to the landed frame before (2) (VICTORY_PRESENT_DRAIN)",
);

/// Whether a submission sends the lists in front of the first one that
/// waits for flights before it waits (`VICTORY_SEND_FREE_FIRST`, default 0:
/// as before). After trustno1-coder/VIctory-NVIDIA#1728 (101Leafy).
pub(crate) static SEND_FREE_FIRST: Live = Live::new(
    "send_free_first",
    "VICTORY_SEND_FREE_FIRST",
    ON_OFF_ALT,
    "Lists in front of the first one that waits are sent before the wait (VICTORY_SEND_FREE_FIRST)",
);

/// Whether a texture read-back puts only the bytes that differ from title
/// memory (`VICTORY_TEXBACK_SAME`, default 0: all, as before). After
/// trustno1-coder/VIctory-NVIDIA#1714 (101Leafy): `texback::land_with`.
/// Leave it off: on it causes white and black flashes.
pub(crate) static TEXBACK_SAME: Live = Live::new(
    "texback_same",
    "VICTORY_TEXBACK_SAME",
    ON_OFF_ALT,
    "Texture read-backs write only the differing bytes (VICTORY_TEXBACK_SAME)",
);

/// Whether a texture read-back that covers every byte of its title
/// allocation (one mip, no padding, every slice: `Layout::mip0_fills_whole`)
/// skips reading the title's bytes first (`VICTORY_TEXBACK_WHOLE`, default
/// 0: read, as before). The same bytes land (texback tests). After
/// trustno1-coder/VIctory-NVIDIA#3524 (4ff3f85d): `texback::land_with`.
pub(crate) static TEXBACK_WHOLE: Live = Live::new(
    "texback_whole",
    "VICTORY_TEXBACK_WHOLE",
    ON_OFF_ALT,
    "Texture read-backs covering their whole allocation skip reading title memory (VICTORY_TEXBACK_WHOLE)",
);

/// Whether a texture read-back is dropped when a later one of the same
/// allocation, layout and at least its subresources lands after it with no
/// bottom-of-pipe write or fence the title could see in between (one
/// flight; `VICTORY_TEXBACK_DEDUPE`, default 0: every one lands, as
/// before). The same bytes at every point the title may look (texback
/// tests). After trustno1-coder/VIctory-NVIDIA#3524 (4ff3f85d), which drops
/// by range alone; here the later one must cover the earlier's
/// subresources too.
pub(crate) static TEXBACK_DEDUPE: Live = Live::new(
    "texback_dedupe",
    "VICTORY_TEXBACK_DEDUPE",
    ON_OFF_ALT,
    "Texture read-backs a later one in the same flight overwrites are dropped (VICTORY_TEXBACK_DEDUPE)",
);

/// Which memory the fetch back from the card leaves alone, by what the title
/// said of it (`VICTORY_ATTR_SKIP`, default 0: all that differs is fetched, as
/// before; 1: memory only the CPU writes and the GPU reads, `XMemAlloc` types
/// 2, 4, 5, 6, 0xB, 0xC; 2: write-combined memory too; 3: as 2, but one piece
/// in eight is fetched anyway and compared with the CPU side's bytes, to count
/// `attr_skip_mismatch`). Unsafe: memory the GPU reads can still change on the
/// CPU side, so leave it at 0. The write guard and watch stay as they are. Needs a
/// diagnostics build (the allocation classes): otherwise nothing is left out.
pub(crate) static ATTR_SKIP: Live = Live::new(
    "attr_skip",
    "VICTORY_ATTR_SKIP",
    &["0", "1", "2", "3"],
    "Fetch back nothing from GPU-read-only (1) / and write-combined (2) memory; 3 verifies (VICTORY_ATTR_SKIP)",
);

/// Whether what shaders write into the card copies of big title buffers in
/// memory the title reserved write-combined stays on the card, not copied
/// back into title memory (`VICTORY_WC_NO_BACK`, default 0: copied back, as
/// before; `VICTORY_WC_NO_BACK_MIN_KB`, 1024, the smallest such copy).
/// `crate::wcnoback`. After TaynanGT/Vice-Tay #462 (trustno1-coder/
/// VIctory-NVIDIA 50c15a145, 2f81d0c85).
///
/// `2`: upstream's own rule (readmet3xt-lab, trustno1-coder/VIctory-NVIDIA),
/// looser than `1`: every copy in the card's memory that lies whole in
/// write-combined memory and is at least `VICTORY_WC_NO_BACK_MIN_KB` long,
/// not under ray-traced lighting. Launch-only, as upstream's is: it is
/// refused as a live value unless the launch gave it (`wcnoback::upstream`).
pub(crate) static WC_NO_BACK: Live = Live::new(
    "wc_no_back",
    "VICTORY_WC_NO_BACK",
    WC_NO_BACK_CHOICES,
    "Shader writes into big write-combined buffers stay on the card, no copy-back; 2 = upstream's looser rule, launch only (VICTORY_WC_NO_BACK)",
);

/// [`WC_NO_BACK`]'s choices: off, ours, upstream's rule, and ours with off in turn.
pub(crate) const WC_NO_BACK_CHOICES: &[&str] = &["0", "1", "2", "alt"];

/// Whether a refresh looks at a host copy's landing bits without a lock, a
/// word of 64 pages at a time, and copies a stretch with none set in one go
/// (`VICTORY_LAND_FREE`, default 0: under the copy's lock, page by page, in
/// pieces of 64 KiB, as before). `crate::shadow::LandBits`. After
/// trustno1-coder/VIctory-NVIDIA #3753 (c9d75052).
pub(crate) static LAND_FREE: Live = Live::new(
    "land_free",
    "VICTORY_LAND_FREE",
    ON_OFF_ALT,
    "Landing bits of host copies looked at without a lock, a word at a time (VICTORY_LAND_FREE)",
);

/// `alias_protect_unlocked`: protection changes of guarded blocks whose pages other
/// views show too go outside the guards' lock (`VICTORY_ALIAS_PROTECT_UNLOCKED`,
/// default 0: under it, as before). A write fault on such a block (with the
/// split on, `guard_lock_split` or `map_decouple=3`) notes all its views under
/// the lock and changes the protection after letting go; an asking (with
/// `VICTORY_GUARD_OUTSIDE`) arms such runs and their other views outside the
/// lock. `crate::watch` `open_aliased_note`, `Arming`. After
/// trustno1-coder/VIctory-NVIDIA #3760 (ScymicX, 2789218a0d6a). `fault` and
/// `guard` turn one side on alone (to tell their gains apart).
pub(crate) static ALIAS_PROTECT_UNLOCKED: Live = Live::new(
    "alias_protect_unlocked",
    "VICTORY_ALIAS_PROTECT_UNLOCKED",
    ALIAS_PROTECT_CHOICES,
    "Aliased blocks change protection outside the guards' lock (VICTORY_ALIAS_PROTECT_UNLOCKED)",
);

/// `submit_split`: a submission sent ahead is prepared by the line's
/// thread and sent by a thread of its own (`victory-send`), the next one
/// prepared meanwhile (`VICTORY_SUBMIT_SPLIT`, default 0: one thread does
/// both, as before). Only with the relay's second stage, its fetches on the
/// copy queue and the sends taken at preparing (`crate::host::split_send`).
/// After trustno1-coder/VIctory-NVIDIA #1418 (Biskwit, yeedgrthfgv) and
/// #3103 (qlfu); `alt` switches it in one session.
pub(crate) static SUBMIT_SPLIT: Live = Live::new(
    "submit_split",
    "VICTORY_SUBMIT_SPLIT",
    ON_OFF_ALT,
    "Submissions prepared on one thread and sent by another (VICTORY_SUBMIT_SPLIT)",
);

/// `table_same`: an entry of a table not made afresh, read again in a
/// list for the same reader with nothing changed in the list since, is left
/// as it is (`VICTORY_TABLE_SAME`, default 0: every entry is gone through
/// again at every draw). Not entries read as unordered access. After
/// trustno1-coder/VIctory-NVIDIA 426f5764a (101Leafy).
pub(crate) static TABLE_SAME: Live = Live::new(
    "table_same",
    "VICTORY_TABLE_SAME",
    ON_OFF_ALT,
    "Table entries a list already brought up to date are left as they are (VICTORY_TABLE_SAME)",
);

/// `tabled_keep`: a slot whose texture memory was remapped or streamed, that
/// a draw read through a table in the last frames, is not dropped from the
/// slots made due: it is queued, due after the grace for such slots, so a
/// later read of it picked by index gets the new texels (`VICTORY_TABLED_KEEP`,
/// default 0: such a slot is left out for good).
pub(crate) static TABLED_KEEP: Live = Live::new(
    "tabled_keep",
    "VICTORY_TABLED_KEEP",
    ON_OFF_ALT,
    "Slots remapped or streamed that a table read lately are queued after the grace, not dropped (VICTORY_TABLED_KEEP)",
);

/// `pass_frame`: what our once-a-frame passes (the heap pass, the
/// picked-view turn, the frame of `refresh_from_writers` 2's marks) take as
/// "a frame" (`VICTORY_PASS_FRAME`, default 0: the title's origin count, as
/// before; `1`: the frame of the lists they serve). `crate::passframe`.
pub(crate) static PASS_FRAME: Live = Live::new(
    "pass_frame",
    "VICTORY_PASS_FRAME",
    ON_OFF_ALT,
    "Once-a-frame passes keyed by their lists' frame, not the title's origin count (VICTORY_PASS_FRAME)",
);

/// [`FRAME_THROTTLE`]'s choices (also the mod menu's).
pub(crate) const FRAME_THROTTLE_CHOICES: &[&str] = &["0", "flip", "gate", "writer", "writer_n"];

/// `frame_throttle`: the title's frame waits held on
/// the card's landings (`VICTORY_FRAME_THROTTLE`, default 0: the clock, as
/// before). `flip`: a flip wait returns once the oldest presented frame not
/// landed yet has landed. `gate`: the origin wait that hands out token T
/// returns once the present whose plane token was T-1 has landed.
/// `frame_throttle`: `writer`: that origin wait returns once frame T-1's (and
/// older frames') flights that write title memory have landed; `writer_n`:
/// frame T-2's. `crate::throttle`.
pub(crate) static FRAME_THROTTLE: Live = Live::new(
    "frame_throttle",
    "VICTORY_FRAME_THROTTLE",
    FRAME_THROTTLE_CHOICES,
    "The title's flip (flip) or origin (gate; writer, writer_n: its title-memory writers) wait held until its frame landed (VICTORY_FRAME_THROTTLE)",
);

/// `parallel_copy_back` (Marvisak/VIctory #3878, luciano-repetti, by hand): how
/// many threads merge a landing's pieces into title memory
/// (`VICTORY_PARALLEL_COPY_BACK`, default 0: the landing pool's launch
/// count, `VICTORY_LAND_THREADS`, as before). `1`: up to
/// `VICTORY_PARALLEL_COPY_BACK_THREADS` (8 by default, 2-16), the landing
/// thread counted. The compare #3878 spreads is spread here already
/// (`crate::shadow::find_all`, the card's compare); what is left on the
/// copy-back line is the merge. The flights' fence values, bottom-of-pipe
/// writes and read-backs still wait for every piece (`crate::land`).
pub(crate) static PARALLEL_COPY_BACK: Live = Live::new(
    "parallel_copy_back",
    "VICTORY_PARALLEL_COPY_BACK",
    ON_OFF_ALT,
    "A landing's merges into title memory on more threads (VICTORY_PARALLEL_COPY_BACK; _THREADS, 8)",
);

/// [`PORT_GUARD`]'s: off, both parts, one part alone, both and off in turn.
pub(crate) const PORT_GUARD_CHOICES: &[&str] = &["0", "1", "skip", "free", "alt"];

/// `port_guard` (after dyshay ca21195b, trustno1-coder/VIctory-NVIDIA
/// #2415, `VICTORY_PORT_GUARD`, by hand): what of that port this tree lacked
/// beside `guard_outside` and `alias_protect_unlocked`, which already make
/// the askings' protection changes outside the guards' lock
/// (`crate::watch` `Arming`). `skip`: an asking that meets blocks another
/// asking is arming tells them as written and leaves them as they are,
/// rather than waiting for that arming (`settled`). `free`: an arming that
/// is done settles its notes only if the guards' lock is free, else leaves
/// them to the lock's next holder (`Held::new`), rather than waiting for
/// it. `1`: both. Default 0: both wait, as before.
pub(crate) static PORT_GUARD: Live = Live::new(
    "port_guard",
    "VICTORY_PORT_GUARD",
    PORT_GUARD_CHOICES,
    "Askings neither wait for another's arming nor for the guards' lock when theirs is done (VICTORY_PORT_GUARD; skip, free: one part)",
);

/// [`PREP_SPLIT`]'s choices (also the mod menu's).
pub(crate) const PREP_SPLIT_CHOICES: &[&str] = &["0", "1", "2"];

/// `prep_split` (measure only): where the frame line's "preparing" goes
/// (`VICTORY_PREP_SPLIT`, default 0: no clock is read). `1`: the preparing
/// cut into its stages, each with the copies inside it, and parts of them
/// timed by call; `2`: also every list step by kind and each draw's parts on
/// the recording threads. One line a second (`crate::prepsplit`).
pub(crate) static PREP_SPLIT: Live = Live::new(
    "prep_split",
    "VICTORY_PREP_SPLIT",
    PREP_SPLIT_CHOICES,
    "Time the preparing's stages (1), and list steps and draws too (2); measure only (VICTORY_PREP_SPLIT)",
);

/// `unified_back` (x86's trustno1-coder PR #3838, by hand):
/// which declared shader writes are copied back, by the memory class of
/// their title memory (`crate::memclass`; `VICTORY_UNIFIED_BACK`, default 0:
/// all of them, as before). `1`: #3838's measured set, whole
/// (`VICTORY_UNIFIED_BACK_CLASSES`, `wc,coherent,cpu-only,unknown`; the
/// write-combined floor `VICTORY_WC_NO_BACK_MIN_BYTES`, 1024; [`WC_PIECES`];
/// [`UNIFIED_ALIAS`]); not the console's contract. `ro`: only GPU read-only
/// memory left out, which shaders cannot write on the console. While not 0
/// it decides for every declared write, and [`WC_NO_BACK`] is not looked at.
/// With ray-traced lighting on it is held at 0 for the whole run
/// (`crate::memclass::held_off`). The release launchers start it at `1`.
pub(crate) static UNIFIED_BACK: Live = Live::new(
    "unified_back",
    "VICTORY_UNIFIED_BACK",
    UNIFIED_BACK_CHOICES,
    "Shader writes copied back by memory class: 1 #3838's set, ro GPU read-only only; held at 0 with ray-traced lighting (VICTORY_UNIFIED_BACK)",
);

/// With [`UNIFIED_BACK`] on: how a card copy whose shader writes were left
/// on the card is refreshed (`VICTORY_UNIFIED_KEEP_STORES`; `0` first,
/// upstream #3838's way: a page the title wrote goes up whole, over what
/// shaders left beside it; `1`: only the dwords the title changed, which
/// keeps those bytes but loses a reset to a value the copy held before, a
/// counter set to 0 again). Live: read at each
/// refresh, nothing stays switched on a copy.
pub(crate) static UNIFIED_KEEP_STORES: Live = Live::new(
    "unified_keep_stores",
    "VICTORY_UNIFIED_KEEP_STORES",
    ON_OFF_ALT,
    "With unified_back: card copies with writes left send only changed dwords (1) or written pages whole (0, upstream) (VICTORY_UNIFIED_KEEP_STORES)",
);

/// With [`UNIFIED_BACK`] `1`: cached non-coherent memory is copied back too
/// (`VICTORY_UNIFIED_NONCOHERENT`, `0` first: as `VICTORY_UNIFIED_BACK_CLASSES`
/// says, #3838's set leaves it out).
pub(crate) static UNIFIED_NONCOHERENT: Live = Live::new(
    "unified_noncoherent",
    "VICTORY_UNIFIED_NONCOHERENT",
    ON_OFF_ALT,
    "With unified_back=1: cached non-coherent memory copied back too (VICTORY_UNIFIED_NONCOHERENT)",
);

/// [`UNIFIED_BACK`]'s choices: `alt` takes `0` and `1` in turn.
pub(crate) const UNIFIED_BACK_CHOICES: &[&str] = &["0", "1", "ro", "alt"];

/// With [`UNIFIED_BACK`] `1`: which copies' write-combined pieces the floor
/// takes (`VICTORY_WC_PIECES`; #3838's measured `2` first: any copy at least
/// the floor long, in the card's memory or not; `1`: copies in the card's
/// memory; `0`: those only when all of the copy is write-combined). Not
/// looked at otherwise.
pub(crate) static WC_PIECES: Live = Live::new(
    "wc_pieces",
    "VICTORY_WC_PIECES",
    &["2", "1", "0"],
    "With unified_back=1: write-combined pieces of any copy (2), card copies (1), all-write-combined card copies (0) (VICTORY_WC_PIECES)",
);

/// With [`UNIFIED_BACK`] on: a piece it would leave on the card is copied
/// back when another host copy holds some of it (`VICTORY_UNIFIED_ALIAS`;
/// `1` first, #3838's rule: for copies shorter than
/// `VICTORY_UNIFIED_ALIAS_MAX`, 1 MiB; `0`: never; `2`: any copy, and memory
/// views of physical pages show at another address too). Not looked at
/// otherwise.
pub(crate) static UNIFIED_ALIAS: Live = Live::new(
    "unified_alias",
    "VICTORY_UNIFIED_ALIAS",
    &["1", "0", "2"],
    "With unified_back: what another copy holds is copied back (1 #3838's, 0 off, 2 any copy and views) (VICTORY_UNIFIED_ALIAS)",
);

/// The threads, the landing thread counted, that `VICTORY_PARALLEL_COPY_BACK=1`
/// merges on (`VICTORY_PARALLEL_COPY_BACK_THREADS`, 2-16, 8 if not given).
pub(crate) fn parallel_copy_back_threads() -> usize {
    static THREADS: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *THREADS.get_or_init(|| parse_parallel_copy_back_threads(std::env::var("VICTORY_PARALLEL_COPY_BACK_THREADS").ok().as_deref()))
}

fn parse_parallel_copy_back_threads(raw: Option<&str>) -> usize {
    raw.and_then(|v| v.trim().parse::<usize>().ok()).unwrap_or(8).clamp(2, 16)
}

/// [`PARALLEL_COPY_BACK`] in effect now: the threads a landing merges on,
/// or `None` for the landing pool's own count (the old path).
pub(crate) fn parallel_copy_back() -> Option<usize> {
    PARALLEL_COPY_BACK.on().then(parallel_copy_back_threads)
}

/// [`PASS_FRAME`] in effect now.
pub(crate) fn pass_frame() -> bool {
    PASS_FRAME.now_text() == "1"
}

/// [`FRAME_THROTTLE`] in effect now: 0, 1 (flip), 2 (gate), 3 (writer) or 4
/// (writer_n).
pub(crate) fn frame_throttle() -> u8 {
    match FRAME_THROTTLE.now_text() {
        "flip" => 1,
        "gate" => 2,
        "writer" => 3,
        "writer_n" => 4,
        _ => 0,
    }
}

/// [`SUBMIT_SPLIT`] in effect now.
pub(crate) fn submit_split() -> bool {
    SUBMIT_SPLIT.now_text() == "1"
}

/// [`TABLE_SAME`] in effect now.
pub(crate) fn table_same() -> bool {
    TABLE_SAME.now_text() == "1"
}

/// `range_memo`: a host copy remembers more of the ranges it took whole
/// than the last one and the longest (a memo of 64 slots by the hash of the
/// range's ends, `shadow::CopiedState`), so a range the next submission
/// asks for again is not read and compared again unless a page of it was
/// written since (`VICTORY_RANGE_MEMO`, default 0: the two slots alone, as
/// before; upstream has it on). After trustno1-coder/VIctory-NVIDIA#3818
/// (stasadance).
pub(crate) static RANGE_MEMO: Live = Live::new(
    "range_memo",
    "VICTORY_RANGE_MEMO",
    ON_OFF_ALT,
    "Copies remember the ranges they took whole, unwritten ones not read again (VICTORY_RANGE_MEMO)",
);

/// [`RANGE_MEMO`] in effect now.
pub(crate) fn range_memo() -> bool {
    RANGE_MEMO.now_text() == "1"
}

/// `cheap_prep`, after trustno1-coder #3905 (dyshay's frame
/// profile of the submitting thread) and dyshay's fork, commit fb8b0cc9f7
/// (`VICTORY_FANOUT_TUNED`): two pieces of the submitting thread's preparing
/// made cheaper (`VICTORY_CHEAP_PREP`, default 0: as before).
///
/// - The refresh fan-outs of a submission (`crate::shadow::wide_each_at`)
///   learn what an item of each place costs, run a pass estimated under 150
///   us on the submitting thread alone, and wake only as many helpers as the
///   rest of the work pays for (not all of them).
/// - A copy of ours into title memory (`Batch::title_written_at`) finds the
///   pending fills, refreshes, textures and ranges it touches through an
///   index by 1 MiB block of title memory, in place of a walk over all of
///   them (the same ones are found: see `host::Where`).
///
/// Read per submission (the index) and per pass (the fan-outs).
pub(crate) static CHEAP_PREP: Live = Live::new(
    "cheap_prep",
    "VICTORY_CHEAP_PREP",
    ON_OFF_ALT,
    "Fan-outs sized by measured work; title writes find what they touch by index (VICTORY_CHEAP_PREP)",
);

/// `stretch_route`: the counters L (bytes copies were given before the
/// flight that changes them landed, by route) and A' (the title's bytes put
/// in under a copy's declared writes over another copy's), measure only
/// (`VICTORY_STRETCH_ROUTE`, default 0: nothing is looked at, kept or
/// counted). `crate::stretchroute`.
pub(crate) static STRETCH_ROUTE: Live = Live::new(
    "stretch_route",
    "VICTORY_STRETCH_ROUTE",
    ON_OFF_ALT,
    "Count bytes copies are given before the flight that changes them landed (VICTORY_STRETCH_ROUTE)",
);

/// [`BURY_ASIDE`]'s: as before, the thread posts a number, the thread
/// hands a batch over, the first two in turn.
pub(crate) const BURY_ASIDE_CHOICES: &[&str] = &["0", "1", "2", "alt"];

/// `bury_aside`, after trustno1-coder #1358 (qlfu) and #3476 (nyxctura,
/// its `VICTORY_BURY_ASIDE` half): retired host objects past their lag are
/// taken out of their lists and dropped by a thread of their own
/// (`VICTORY_BURY_ASIDE`, default 0: the thread that lands takes them out
/// and `victory-drops` drops them, as before). `1`: the landing thread
/// posts the number buried up to, nothing more. `2`: it takes them out and
/// hands the batch over (#1358's shape). Both: that thread at most 64
/// buries behind, else the caller buries in place. `crate::host::burial`.
/// Read at each bury.
pub(crate) static BURY_ASIDE: Live = Live::new(
    "bury_aside",
    "VICTORY_BURY_ASIDE",
    BURY_ASIDE_CHOICES,
    "Retired host objects taken out and dropped by a thread of their own, at most 64 buries behind (VICTORY_BURY_ASIDE)",
);

/// `bury_aside`, after trustno1-coder #3951 (Colej1921): the spares the
/// once-a-second sweep trims (scratch chunks, upload buffers, pool blocks,
/// staging buffers of textures) are not dropped by the submitting thread
/// in the sweep but listed with the retired objects, and dropped by
/// whoever buries, once every submission begun or queued at the sweep has
/// finished and the lag after it (`VICTORY_SWEEP_ASIDE`, default 0: in the
/// sweep, as before). What the sweep already retired or sent to the drop
/// thread (windows, replaced textures, buffer heaps) is as it was. Read at
/// each trim.
pub(crate) static SWEEP_ASIDE: Live = Live::new(
    "sweep_aside",
    "VICTORY_SWEEP_ASIDE",
    ON_OFF_ALT,
    "Spares the sweep trims are dropped apart, after the lag, not by the submitting thread (VICTORY_SWEEP_ASIDE)",
);

/// [`SWEEP_ASIDE`] in effect now.
pub(crate) fn sweep_aside() -> bool {
    SWEEP_ASIDE.on()
}

/// [`BURY_ASIDE`] in effect now: 0, 1 or 2.
pub(crate) fn bury_aside() -> usize {
    BURY_ASIDE.now()
}

/// With [`TABLE_SAME`]: table entries not made afresh, and those of them
/// left as they were, since the last frame line (`crate::draw`).
pub(crate) static TABLE_SAME_COUNTS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// [`ATTR_SKIP`] in effect now.
pub(crate) fn attr_skip() -> u8 {
    ATTR_SKIP.now_text().parse().unwrap_or(0)
}

/// Whether pipelines a draw is still asking for on a later frame than its
/// first request (its draws dropped as pending meanwhile) are made before the
/// other requested and prewarm jobs, with one general worker kept for them
/// (`VICTORY_PSO_DEMAND_FIRST`, default 0: one requested FIFO, as before).
/// `pipeline::make` (BLACKOUT-1).
pub(crate) static PSO_DEMAND_FIRST: Live = Live::new(
    "pso_demand_first",
    "VICTORY_PSO_DEMAND_FIRST",
    ON_OFF_ALT,
    "Pipelines that draws keep waiting for are made first (VICTORY_PSO_DEMAND_FIRST)",
);

pub(crate) fn pso_demand_first() -> bool {
    PSO_DEMAND_FIRST.now_text() == "1"
}

/// Extra pipeline workers (beyond `VICTORY_PIPELINE_WORKERS`' count) that take
/// only pipelines draws asked for (screen, demand, requested FIFO; never the
/// speculative prewarm), so they are idle without a draw backlog
/// (`VICTORY_PSO_EXTRA_WORKERS`, default 0: none, as before). Spawned the first
/// time the value rises; lowered, the ones past it take nothing more.
/// `pipeline::make` (PSO-THROUGHPUT-1).
pub(crate) static PSO_EXTRA_WORKERS: Live = Live::new(
    "pso_extra_workers",
    "VICTORY_PSO_EXTRA_WORKERS",
    &["0", "4", "8", "16"],
    "Extra pipeline workers for draw-requested pipelines (VICTORY_PSO_EXTRA_WORKERS)",
);

pub(crate) fn pso_extra_workers() -> usize {
    PSO_EXTRA_WORKERS.now_text().parse().unwrap_or(0)
}

/// Whether a pipeline worker runs a pipeline a draw asked for at normal
/// thread priority (prewarm jobs stay at the workers' low priority)
/// (`VICTORY_PSO_BOOST`, default 0: all at the workers' priority, as before).
pub(crate) static PSO_BOOST: Live = Live::new(
    "pso_boost",
    "VICTORY_PSO_BOOST",
    ON_OFF_ALT,
    "Draw-requested pipelines made at normal thread priority (VICTORY_PSO_BOOST)",
);

pub(crate) fn pso_boost() -> bool {
    PSO_BOOST.now_text() == "1"
}

/// With `pso_demand_first`: the demand lane gives out the pipeline that
/// dropped the most draws in its last two frames first (ties: the earliest)
/// (`VICTORY_PSO_DEMAND_MOST`, default 0: the lane in entry order, as before).
pub(crate) static PSO_DEMAND_MOST: Live = Live::new(
    "pso_demand_most",
    "VICTORY_PSO_DEMAND_MOST",
    ON_OFF_ALT,
    "Demand lane: most-blocking pipeline first (VICTORY_PSO_DEMAND_MOST)",
);

pub(crate) fn pso_demand_most() -> bool {
    PSO_DEMAND_MOST.now_text() == "1"
}

/// Title pipelines created with the same key (shaders and state) as one still
/// alive share its host pipeline job instead of making their own
/// (`VICTORY_PSO_DEDUPE`, default 0: one job per title pipeline, as before).
pub(crate) static PSO_DEDUPE: Live = Live::new(
    "pso_dedupe",
    "VICTORY_PSO_DEDUPE",
    &["0", "1"],
    "Identical title pipelines share one host pipeline job (VICTORY_PSO_DEDUPE)",
);

pub(crate) fn pso_dedupe() -> bool {
    PSO_DEDUPE.now_text() == "1"
}

/// Whether the title's write fault on one guarded block no other view shows
/// notes it open under the guards' lock and changes its protection after
/// letting go (`VICTORY_GUARD_LOCK_SPLIT`, default 0: the protection changes
/// under the lock, as before). `crate::watch` `open_alone`.
pub(crate) static GUARD_LOCK_SPLIT: Live = Live::new(
    "guard_lock_split",
    "VICTORY_GUARD_LOCK_SPLIT",
    ON_OFF_ALT,
    "Write faults open their block outside the guards' lock (VICTORY_GUARD_LOCK_SPLIT)",
);

pub(crate) fn guard_lock_split() -> bool {
    GUARD_LOCK_SPLIT.now_text() == "1"
}

/// `open_unlocked`: a copy of the title's that opens a guarded block
/// before it writes (`crate::watch::opened_for_writing`) does so with no take
/// of the guards' lock, when the block is guarded alone (no other view of
/// its pages, not being armed); else under the lock as before
/// (`VICTORY_OPEN_UNLOCKED`, default 0: always under the lock). After the
/// finding of trustno1-coder/VIctory-NVIDIA #3604 (mstrmoos): those takes
/// waited 346 ms over three frames while their protection changes took 0.2.
pub(crate) static OPEN_UNLOCKED: Live = Live::new(
    "open_unlocked",
    "VICTORY_OPEN_UNLOCKED",
    ON_OFF_ALT,
    "The title's copies open a lone guarded block with no take of the guards' lock (VICTORY_OPEN_UNLOCKED)",
);

/// PIPE-SPEED-1: the extra pipeline workers (`pso_extra_workers`) also take
/// the speculative prewarm (early list, slow lane) when no draw is waiting
/// (`VICTORY_PSO_EXTRA_PREWARM`, default 0: draw-asked pipelines only, as
/// before). On a cold start the base workers were saturated while the
/// extra ones sat idle (PIPELINE-SPEED-MEASURE section 3). `pipeline::make`.
pub(crate) static PSO_EXTRA_PREWARM: Live = Live::new(
    "pso_extra_prewarm",
    "VICTORY_PSO_EXTRA_PREWARM",
    &["0", "1"],
    "Extra pipeline workers also prewarm the early list (VICTORY_PSO_EXTRA_PREWARM)",
);

pub(crate) fn pso_extra_prewarm() -> bool {
    PSO_EXTRA_PREWARM.now_text() == "1"
}

/// PIPE-SPEED-1: the order of the prewarm (pipelines started at the title's
/// creation): compute pipelines first, then one pipeline per shader set
/// (its stages' hashes), then the state-only variants of sets already
/// queued; the slow lane runs beside them from the start (bounded by
/// `VICTORY_PIPELINE_SLOW`) instead of after the early list
/// (`VICTORY_PSO_BASE_FIRST`, default 0: creation order, slow lane last, as
/// before). The driver's cost goes with the code, not the variant
/// (measured). `pipeline::make`.
pub(crate) static PSO_BASE_FIRST: Live = Live::new(
    "pso_base_first",
    "VICTORY_PSO_BASE_FIRST",
    &["0", "1"],
    "Prewarm order: compute, then one per shader set, then variants (VICTORY_PSO_BASE_FIRST)",
);

pub(crate) fn pso_base_first() -> bool {
    PSO_BASE_FIRST.now_text() == "1"
}

pub(crate) fn settle_unlocked() -> bool {
    SETTLE_UNLOCKED.now_text() == "1"
}

/// [`PRESENT_DRAIN`]'s level in effect now (`alt`: 0 and 1 in turn).
pub(crate) fn present_drain() -> u8 {
    PRESENT_DRAIN.now_text().parse().unwrap_or(0)
}

pub(crate) fn send_free_first() -> bool {
    SEND_FREE_FIRST.now_text() == "1"
}

pub(crate) fn texback_same() -> bool {
    TEXBACK_SAME.now_text() == "1"
}

pub(crate) fn texback_whole() -> bool {
    TEXBACK_WHOLE.now_text() == "1"
}

pub(crate) fn texback_dedupe() -> bool {
    TEXBACK_DEDUPE.now_text() == "1"
}

/// FLICKER-REGRESS-3 (leaf and power-line flicker since dev.22): live
/// switches that each bring back dev.21's (28810ce13) behaviour for one
/// change in dev.23. All 0 by default: dev.23's behaviour, as before.
pub(crate) const DEV21_CHOICES: &[&str] = &["0", "1"];

/// A0, #996 (6326642c4): 1 = mesh indirect records clamped to
/// (x, min(y,1), min(z,1)) as in dev.21, so a record with Y or Z of 0 runs
/// nothing; 0 = (x,1,1) as now (`crate::indirect::clamp_now`).
pub(crate) static MESH_YZ_OLD: Live = Live::new(
    "mesh_yz_old",
    "VICTORY_MESH_YZ_OLD",
    DEV21_CHOICES,
    "dev.21 mesh indirect rule: Y or Z of 0 runs nothing (VICTORY_MESH_YZ_OLD)",
);

/// D1, c21cd6dbf: 1 = a placed view keeps its console words 12 to 15 (they
/// tell views apart again), as in dev.21; 0 = set to zero, as now.
pub(crate) static VIEW_WORDS_KEPT: Live = Live::new(
    "view_words_kept",
    "VICTORY_VIEW_WORDS_KEPT",
    DEV21_CHOICES,
    "dev.21 placed views: console words 12-15 kept (VICTORY_VIEW_WORDS_KEPT)",
);

/// A1, #1183 (6326642c4): 1 = no small unordered-access texture gets its
/// host copy when its view is written (dev.21; as VICTORY_UNORDERED_NOW_KB=0);
/// 0 = by VICTORY_UNORDERED_NOW_KB, as now.
pub(crate) static UNORDERED_NOW_OFF: Live = Live::new(
    "unordered_now_off",
    "VICTORY_UNORDERED_NOW_OFF",
    DEV21_CHOICES,
    "dev.21: small UAV textures not made with their views (VICTORY_UNORDERED_NOW_OFF)",
);

/// D2, 38f8c6366: 1 = a copy the sweep lets go keeps its `used` stamp, as
/// in dev.21; 0 = the stamp is cleared, as now.
pub(crate) static LET_GO_STAMP_KEPT: Live = Live::new(
    "let_go_stamp_kept",
    "VICTORY_LET_GO_STAMP_KEPT",
    DEV21_CHOICES,
    "dev.21 sweep: a copy let go keeps its used stamp (VICTORY_LET_GO_STAMP_KEPT)",
);

/// A0-RIGHT's counter choices: `log` (the launch default) counts while the
/// log takes `victory_gpu::indirect=info`, where its line goes.
pub(crate) const A0_COUNT_CHOICES: &[&str] = &["log", "0", "1"];

/// A0-RIGHT: per mesh pipeline, the indirect records drawn only because of
/// the (X,1,1) rule (X in 1..=65535 with word 1 or 2 of 0) and those of
/// 65535 < X < 0xFFFFFFFF, logged every 5 s as `a0 added:`
/// (`crate::indirect::a0_line`).
pub(crate) static A0_COUNT: Live = Live::new(
    "a0_count",
    "VICTORY_A0_COUNT",
    A0_COUNT_CHOICES,
    "A0-RIGHT: count mesh records drawn only because of (X,1,1), per pipeline (log: with victory_gpu::indirect=info)",
);

/// Whether [`A0_COUNT`] counts now.
pub(crate) fn a0_counting() -> bool {
    match A0_COUNT.now_text() {
        "1" => true,
        "0" => false,
        _ => {
            static LOGGED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
            *LOGGED.get_or_init(|| tracing::enabled!(target: "victory_gpu::indirect", tracing::Level::INFO))
        }
    }
}

/// The choices of [`TILE_LISTS`].
pub(crate) const TILE_LISTS_CHOICES: &[&str] = &["off", "keep", "fence", "both"];

/// SHADOW-TILES-1: the title's GPU-made tile lists, per-tile flags and
/// their indirect arguments (the cascade shadow tiles of
/// CS_ShadowTileClassify and the passes after it, the fog and cloud ray
/// tiles of CS_ResetRayTileArgs / CS_GenerateRayCoords;
/// `crate::tile_lists`). `off`: as before (counted only); `keep`: once
/// shaders wrote their host copy, title bytes never go into those ranges
/// (no refresh, nothing put in under flights' writes): the card's bytes
/// stay; `fence`: a wait for every earlier shader write before each pass
/// of the chains; `both`.
pub(crate) static TILE_LISTS: Live = Live::new(
    "tile_lists",
    "VICTORY_TILE_LISTS",
    TILE_LISTS_CHOICES,
    "GPU tile lists kept from title bytes / fenced (VICTORY_TILE_LISTS)",
);

/// The choices of [`MAP_DECOUPLE`].
pub(crate) const MAP_DECOUPLE_CHOICES: &[&str] = &["0", "1", "2", "3"];

/// Freeze fix: how mapping calls and frees meet the guards' lock and the
/// views' lock (`VICTORY_MAP_DECOUPLE`, default 0: as before). `1`: a free
/// of a whole allocation finds its end before it takes the guards' lock,
/// and a batch of page-mapping copies takes the views' lock one range at a
/// time; `2`: that, and the takes of the guards' lock made by mapping calls
/// and by kernel writes into title memory go before the others;
/// `3`: that, and a write fault on one guarded block no other view shows
/// changes its protection after it lets go of the guards' lock (the path
/// of `guard_lock_split`), and waits for such an opening sleep after 20 ms
/// (`crate::watch::map_decouple`).
pub(crate) static MAP_DECOUPLE: Live = Live::new(
    "map_decouple",
    "VICTORY_MAP_DECOUPLE",
    MAP_DECOUPLE_CHOICES,
    "Mapping calls and frees off the guards' lock (VICTORY_MAP_DECOUPLE)",
);

/// The choices of [`ENTRY_BURST`].
pub(crate) const ENTRY_BURST_CHOICES: &[&str] = &["0", "1", "2"];

/// Entry burst: the world-entry burst of new host memory
/// (`VICTORY_ENTRY_BURST`, default 0: as before). `1`: the prewarmed title
/// stock is kept (never trimmed), a line says when it runs out, and the
/// residency waits are counted by caller site; `2`: that, and new windows
/// of title memory are made outside the windows' table writer and the
/// mapping waits spread over queues of their own
/// (`crate::host::entry_burst`).
pub(crate) static ENTRY_BURST: Live = Live::new(
    "entry_burst",
    "VICTORY_ENTRY_BURST",
    ENTRY_BURST_CHOICES,
    "World-entry memory burst: stock kept, windows off the table lock (VICTORY_ENTRY_BURST)",
);

/// Threads: a title thread our priority shim left below normal runs
/// at above normal while it is inside our locked code, and goes back to
/// what the shim gave it after (`VICTORY_TITLE_RAISE`, default 0: as
/// before; `crate::title_raise`).
pub(crate) static TITLE_RAISE: Live = Live::new(
    "title_raise",
    "VICTORY_TITLE_RAISE",
    ON_OFF_ALT,
    "Title threads below normal run our locked code at above normal (VICTORY_TITLE_RAISE)",
);

/// The choices of [`GATE_ALWAYS`].
pub(crate) const GATE_ALWAYS_CHOICES: &[&str] = &["0", "1", "2", "3"];

/// Gate: a draw whose drop leaves a hole (compute, depth and shadow
/// passes, opaque colour, depth-writing blends) waits for its pipeline at
/// any time, not only in the world-entry gate, within a shared frame budget
/// (the gate's milliseconds, 250 unset), and its pipeline goes to the front
/// of the build queue, past the memory policy's worker limit too; a draw that
/// only blends on top is dropped at once (`VICTORY_GATE_ALWAYS`, default 0:
/// as before). `2`: as 1, and pipelines known to take long wait from a
/// quarter budget of their own, so they cannot use up the quick ones' time.
/// `3` (gate level 3): as 2, and after a loading or fade screen hole draws wait
/// with no frame budget until their pipeline is made (within a 20 s stall
/// and a cap of `VICTORY_GATE_MAX_S`, 60 s), and loading screens run the slow
/// prewarm as before world entry. `pipeline::make` (`wait_always`,
/// `wait_hold`, `Queue::holes`).
pub(crate) static GATE_ALWAYS: Live = Live::new(
    "gate_always",
    "VICTORY_GATE_ALWAYS",
    GATE_ALWAYS_CHOICES,
    "Draws that would leave a hole wait for their pipeline at every scene (VICTORY_GATE_ALWAYS)",
);

/// Flight capture: with the relay's fetches on the copy
/// queue (`VICTORY_RELAY_COPY=1`), the compare after each flight's lists
/// also copies the pieces it flags, of copies in the card's memory that
/// several flights in the air write, into an arena of ours in the card's
/// memory; the landing fetches them from there, as the flight left them,
/// not from the live side later flights are changing
/// (`VICTORY_FLIGHT_CAPTURE`, default 0: as before; arena
/// `VICTORY_FLIGHT_CAPTURE_MB`, 64). `crate::host::flight`.
pub(crate) static FLIGHT_CAPTURE: Live = Live::new(
    "flight_capture",
    "VICTORY_FLIGHT_CAPTURE",
    ON_OFF_ALT,
    "Landings read card copies as their flight left them (VICTORY_FLIGHT_CAPTURE)",
);

/// [`GATE_ALWAYS`] in effect now (0: off).
pub(crate) fn gate_always() -> u8 {
    GATE_ALWAYS.now() as u8
}

/// With the relay: a title thread blocked on a fence (`SetEventOnCompletion`
/// with no event) waits for that value alone, without settling every
/// flight first; the settle still runs once if the value is not reached in
/// 250 ms (`VICTORY_FENCE_NARROW`, default 0: it settles first, as before).
/// The landing thread sets the fence when the flight that signals it has
/// landed, behind every flight before it, so the settle moved nothing and
/// only stood (under the submission lock unless `settle_unlocked`). After
/// trustno1-coder/VIctory-NVIDIA#3500 (SackDipo): `fence::set_event_on_completion`.
pub(crate) static FENCE_NARROW: Live = Live::new(
    "fence_narrow",
    "VICTORY_FENCE_NARROW",
    ON_OFF_ALT,
    "Blocking fence waits wait for their value alone, no settle (VICTORY_FENCE_NARROW)",
);

/// [`FENCE_NARROW`] in effect now.
pub(crate) fn fence_narrow() -> bool {
    FENCE_NARROW.now_text() == "1"
}

/// `watch::wrote` (our writes of title memory while a submission's asking
/// stands, the title's buffer copies done at submission) marks only the
/// 4 KiB parts a write met, not the whole 64 KiB page (`VICTORY_WROTE_PARTS`,
/// default 0: the whole page, as before). After
/// trustno1-coder/VIctory-NVIDIA#3500 (SackDipo).
pub(crate) static WROTE_PARTS: Live = Live::new(
    "wrote_parts",
    "VICTORY_WROTE_PARTS",
    ON_OFF_ALT,
    "Our own writes of title memory mark their 4 KiB parts, not the 64 KiB page (VICTORY_WROTE_PARTS)",
);

/// [`WROTE_PARTS`] in effect now.
pub(crate) fn wrote_parts() -> bool {
    WROTE_PARTS.now_text() == "1"
}

/// `written_epochs`: the write journal's page notes (`crate::watch`) are kept in
/// a table of atomics and read and noted without the journal's lock
/// (`VICTORY_WRITTEN_EPOCHS`, default 0: the map behind the lock, as
/// before; `crate::epochs`). The notes move between the two when it is
/// changed, at the next submission's end. After
/// trustno1-coder/VIctory-NVIDIA #3756 (ScymicX), with a count of notes
/// under way so that no answer misses a note under a lower number.
pub(crate) static WRITTEN_EPOCHS: Live = Live::new(
    "written_epochs",
    "VICTORY_WRITTEN_EPOCHS",
    ON_OFF_ALT,
    "Write journal notes in a lock-free table, not the locked map (VICTORY_WRITTEN_EPOCHS)",
);

/// [`WRITTEN_EPOCHS`] in effect now.
pub(crate) fn written_epochs() -> bool {
    WRITTEN_EPOCHS.now_text() == "1"
}

/// [`MESH_YZ_OLD`] in effect now.
pub(crate) fn mesh_yz_old() -> bool {
    MESH_YZ_OLD.now_text() == "1"
}

/// [`VIEW_WORDS_KEPT`] in effect now.
pub(crate) fn view_words_kept() -> bool {
    VIEW_WORDS_KEPT.now_text() == "1"
}

/// [`UNORDERED_NOW_OFF`] in effect now.
pub(crate) fn unordered_now_off() -> bool {
    UNORDERED_NOW_OFF.now_text() == "1"
}

/// [`LET_GO_STAMP_KEPT`] in effect now.
pub(crate) fn let_go_stamp_kept() -> bool {
    LET_GO_STAMP_KEPT.now_text() == "1"
}

/// Stream fix 1: the title's page-mapping calls do not queue behind
/// texture refreshes (`VICTORY_MAP_FIRST`, default 0: as before). With it
/// on, a refresh group lets go of its take of the mapping lock between
/// textures while a change of mapping waits, and a refresh whose bytes
/// changed copies them out and lets go before it detiles; a mapping call
/// leaves the pages that already show the page asked for as they are (the
/// host unmaps and maps only from the first page that changes to the last),
/// and a batch of page changes unmaps the pages it cuts out of one larger
/// view with one unmap (`crate::watch::map_first`).
pub(crate) static MAP_FIRST: Live = Live::new(
    "map_first",
    "VICTORY_MAP_FIRST",
    ON_OFF_ALT,
    "Mapping calls go before texture refreshes; same pages kept in place (VICTORY_MAP_FIRST)",
);

/// Stream fix 2: slots of textures picked by index whose memory a
/// DirectStorage write just covered are served first, due at once, at most
/// [`stream_first_cap`] a pass on top of the queue's own cap
/// (`VICTORY_STREAM_FIRST`, default 0: as before;
/// `crate::descriptor::host` `TextureQueue::due`).
pub(crate) static STREAM_FIRST: Live = Live::new(
    "stream_first",
    "VICTORY_STREAM_FIRST",
    ON_OFF_ALT,
    "Index-picked textures a DirectStorage write just covered go first (VICTORY_STREAM_FIRST)",
);

/// Stream fix 3: with `VICTORY_SHOW_AFTER=1`, a slot shows the neutral
/// texture until the upload has run only if its host texture is made in
/// this frame; a slot of a host texture that exists already shows it at
/// once, as with `SHOW_AFTER` off (`VICTORY_SHOW_NEW_ONLY`, default 0: as
/// before; `crate::descriptor::host::neutral_wanted`).
pub(crate) static SHOW_NEW_ONLY: Live = Live::new(
    "show_new_only",
    "VICTORY_SHOW_NEW_ONLY",
    ON_OFF_ALT,
    "SHOW_AFTER neutral texture only for host textures made this frame (VICTORY_SHOW_NEW_ONLY)",
);

/// [`STREAM_FIRST`] in effect now.
pub(crate) fn stream_first() -> bool {
    STREAM_FIRST.now_text() == "1"
}

/// Of [`STREAM_FIRST`]: streamed slots served a pass at most
/// (`VICTORY_STREAM_FIRST_CAP`, default 1024).
pub(crate) fn stream_first_cap() -> usize {
    static CAP: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *CAP.get_or_init(|| {
        std::env::var("VICTORY_STREAM_FIRST_CAP").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(1024).max(1)
    })
}

/// [`SHOW_NEW_ONLY`] in effect now.
pub(crate) fn show_new_only() -> bool {
    SHOW_NEW_ONLY.now_text() == "1"
}

/// DirectStorage requests keep a spare source buffer and a spare zlib
/// intermediate per worker thread and do not zero them before the read or
/// the inflate writes over them (`VICTORY_DSTORAGE_OVERWRITE`, default 0: a
/// fresh zeroed `vec` each, as before). After trustno1 #3607 (tphira612;
/// his micro numbers: 8 MiB read 1,559 -> 845 us). Read per request.
pub(crate) static DSTORAGE_OVERWRITE: Live = Live::new(
    "dstorage_overwrite",
    "VICTORY_DSTORAGE_OVERWRITE",
    &["0", "1"],
    "DirectStorage source and zlib buffers reused, not zeroed first (VICTORY_DSTORAGE_OVERWRITE)",
);

/// A DirectStorage read holds a reference on its file object from enqueue
/// until a worker has read it, so a title that releases the file right after
/// submitting reads of it does not free it under them
/// (`VICTORY_DSTORAGE_FILE_HOLD`, default 0: no hold, as before). After
/// trustno1 #3586 (fl4rion). Read at each enqueue.
pub(crate) static DSTORAGE_FILE_HOLD: Live = Live::new(
    "dstorage_file_hold",
    "VICTORY_DSTORAGE_FILE_HOLD",
    &["0", "1"],
    "A file released with DirectStorage reads in flight stays open until they are done (VICTORY_DSTORAGE_FILE_HOLD)",
);

/// The hashes of a card copy's pieces are slices of shared 4 MiB buffers, not
/// a committed buffer each (`VICTORY_HASH_SLICES`, default 0: a buffer each,
/// as before). Read when a copy first gets its hashes. After trustno1 #3592
/// (fl4rion).
pub(crate) static HASH_SLICES: Live = Live::new(
    "hash_slices",
    "VICTORY_HASH_SLICES",
    &["0", "1"],
    "Card copies' piece hashes are slices of shared buffers (VICTORY_HASH_SLICES)",
);

/// [`HASH_SLICES`] in effect now.
pub(crate) fn hash_slices() -> bool {
    HASH_SLICES.now_text() == "1"
}

/// Windows of title memory go once unasked for so many seconds, if that is
/// sooner than the rule for this PC's RAM (`VICTORY_WINDOW_IDLE_S`; default
/// 0: that rule alone, `crate::host::ram_idle_ms` -- five minutes with more
/// than 32 GiB of RAM and 12 free, else 10 s or less).
pub(crate) static WINDOW_IDLE: Live = Live::new(
    "window_idle_s",
    "VICTORY_WINDOW_IDLE_S",
    &["0", "30", "10", "5", "2"],
    "Let go windows of title memory unasked for N seconds (VICTORY_WINDOW_IDLE_S)",
);

/// Over so many MB of windows, the least lately asked for that nothing holds
/// go at the sweep once a second (`VICTORY_WINDOW_BUDGET_MB`; default 0: no
/// budget).
pub(crate) static WINDOW_BUDGET: Live = Live::new(
    "window_budget_mb",
    "VICTORY_WINDOW_BUDGET_MB",
    &["0", "4096", "3072", "2048", "1024"],
    "Windows of title memory over N MB go, coldest first (VICTORY_WINDOW_BUDGET_MB)",
);

/// One empty 64 MiB block of staging memory is kept instead of up to eight
/// (`VICTORY_STAGING_TRIM=1`; default 0, as before): in the PC's memory, and
/// cold between texture uploads.
pub(crate) static STAGING_TRIM: Live = Live::new(
    "staging_trim",
    "VICTORY_STAGING_TRIM",
    &["0", "1"],
    "Keep one empty staging block instead of up to eight (VICTORY_STAGING_TRIM)",
);

/// [`WINDOW_IDLE`] in effect now, in milliseconds; `None`: the usual rule.
pub(crate) fn window_idle_ms() -> Option<u64> {
    WINDOW_IDLE.now_text().parse::<u64>().ok().filter(|&s| s > 0).map(|s| s * 1000)
}

/// [`WINDOW_BUDGET`] in effect now, in bytes; `None`: no budget.
pub(crate) fn window_budget_bytes() -> Option<u64> {
    WINDOW_BUDGET.now_text().parse::<u64>().ok().filter(|&mb| mb > 0).map(|mb| mb << 20)
}

/// [`STAGING_TRIM`] in effect now.
pub(crate) fn staging_trim() -> bool {
    STAGING_TRIM.on()
}

// Every live switch of this kind in the crate (`ALL`), in the menu's order:
// written by build.rs from the declarations (see `crate::switches`).
include!(concat!(env!("OUT_DIR"), "/perf_all.rs"));

/// The switch named `name`.
pub(crate) fn find(name: &str) -> Option<&'static Live> {
    ALL.iter().copied().find(|l| l.name == name)
}

/// [`TABLED_FRAMES`]'s window in effect now.
pub(crate) fn tabled_frames() -> u32 {
    TABLED_FRAMES.now_text().parse().unwrap_or(8)
}

/// [`tabled_frames`]'s value as before the switch.
pub(crate) const TABLED_FRAMES_BEFORE: u32 = 8;

/// Since the last frame line, of [`TABLED_FRAMES`]'s retries: slots
/// scheduled to be looked at again when their window ends, slots looked at
/// again and left again (bound again meanwhile), slots looked at again and
/// mirrored.
pub(crate) static TABLED_RETRIES: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

/// The `alt` half the last frame line ended in.
static LINE_HALF: AtomicU64 = AtomicU64::new(u64::MAX);

/// For the frame line: the live switches not at their first choice, their
/// values now, and with `alt` which half the line's frames ran under
/// (`mixed`: a half began during them). None while every switch is at its
/// first choice and none has been `alt`.
pub(crate) fn line(frames: f64) -> Option<String> {
    let [scheduled, again, mirrored] = [0, 1, 2].map(|i| TABLED_RETRIES[i].swap(0, Relaxed));
    let half = alt_half();
    let before = half.map_or(u64::MAX, |h| LINE_HALF.swap(h, Relaxed));
    let copies = copies_per_frame(frames);
    if let Some(c) = copies {
        for (to, from) in COPY_LINE.iter().zip(c) {
            for (t, f) in to.iter().zip(from) {
                t.store(f.to_bits(), Relaxed);
            }
        }
    }
    let changed: Vec<&Live> = ALL.iter().copied().filter(|l| l.chosen() != 0).collect();
    let table_same_counts = [0, 1].map(|i| TABLE_SAME_COUNTS[i].swap(0, Relaxed));
    let copied = copies.filter(|c| c[0][1] + c[1][1] > 0.0);
    if changed.is_empty() && scheduled + again + mirrored == 0 && copied.is_none() && table_same_counts[0] == 0 {
        return None;
    }
    let mut out = String::from("live perf switches (PERFBIG/PERF7):");
    for l in ALL {
        out.push_str(&format!(" {}={}", l.name, l.text()));
    }
    if let Some(h) = half.filter(|_| ALL.iter().any(|l| l.is_alt(l.chosen()))) {
        let which = if h % 2 == 1 { "second" } else { "first" };
        let mixed = before != h && before != u64::MAX;
        out.push_str(&format!(
            "; alt half {h} ({which} choice{})",
            if mixed { ", MIXED: a half began during this line's frames" } else { ", the whole line" }
        ));
    }
    if let Some([listed, made]) = copied {
        out.push_str(&format!(
            "; descriptor copies per frame: table fills {:.2} ms in {:.0} calls of {:.0}, others {:.2} ms in {:.0} calls",
            listed[0], listed[1], listed[2], made[0], made[1]
        ));
    }
    let [entries, same] = table_same_counts;
    if entries > 0 {
        out.push_str(&format!(
            "; table entries not made afresh per frame: {:.0}, {:.0} of them left as they were (table_same)",
            entries as f64 / frames,
            same as f64 / frames
        ));
    }
    if scheduled + again + mirrored > 0 {
        out.push_str(&format!(
            "; table-slot retries per frame: {:.0} scheduled, {:.0} looked at again and left, {:.0} mirrored",
            scheduled as f64 / frames,
            again as f64 / frames,
            mirrored as f64 / frames
        ));
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `bury_aside` is in the registry and the menu's
    /// table with the same choices, off first; `alt` goes between the old
    /// path and the posted number.
    #[test]
    fn bury_aside_is_registered_and_off_at_launch() {
        let live = find("bury_aside").expect("registered");
        assert!(std::ptr::eq(live, &BURY_ASIDE));
        assert_eq!(live.var, "VICTORY_BURY_ASIDE");
        assert_eq!(live.choices, ["0", "1", "2", "alt"]);
        assert_eq!(parse(live.choices, None), None, "not given: the first choice, the old path");
        assert_eq!(parse(live.choices, Some("on")), Some(1));
        assert_eq!(parse(live.choices, Some("2")), Some(2));
        assert_eq!(parse(live.choices, Some("batch")), None);
        assert!(live.is_alt(3) && !live.is_alt(2));
        let menu = crate::host::modmenu::SWITCHES.iter().find(|s| s.name == "bury_aside").expect("in the menu's table");
        assert_eq!((menu.var, menu.choices), (live.var, live.choices));
    }

    /// `sweep_aside` is in the registry and the menu's
    /// table, off first.
    #[test]
    fn sweep_aside_is_registered_and_off_at_launch() {
        let live = find("sweep_aside").expect("registered");
        assert!(std::ptr::eq(live, &SWEEP_ASIDE));
        assert_eq!(live.var, "VICTORY_SWEEP_ASIDE");
        assert_eq!(live.choices, ON_OFF_ALT);
        assert_eq!(parse(live.choices, None), None, "not given: the first choice, the old path");
        assert_eq!(parse(live.choices, Some("on")), Some(1));
        let menu = crate::host::modmenu::SWITCHES.iter().find(|s| s.name == "sweep_aside").expect("in the menu's table");
        assert_eq!((menu.var, menu.choices), (live.var, live.choices));
    }

    /// `parallel_copy_back` is off at launch, and its
    /// threads are 8 unless asked, never fewer than 2 nor more than 16.
    #[test]
    fn parallel_copy_back_threads_are_capped() {
        assert_eq!(PARALLEL_COPY_BACK.choices, ON_OFF_ALT);
        assert_eq!(parse_parallel_copy_back_threads(None), 8);
        assert_eq!(parse_parallel_copy_back_threads(Some("4")), 4);
        assert_eq!(parse_parallel_copy_back_threads(Some(" 12 ")), 12);
        assert_eq!(parse_parallel_copy_back_threads(Some("1")), 2);
        assert_eq!(parse_parallel_copy_back_threads(Some("64")), 16);
        assert_eq!(parse_parallel_copy_back_threads(Some("x")), 8);
        assert!(find("parallel_copy_back").is_some());
    }

    #[test]
    fn prep_split_is_stored_by_name_for_get_stats() {
        assert_eq!(PREP_NAMES.len(), PREP.len());
        assert_eq!(PREP_NAMES[prep::COPIES_MS], "prep_copies_ms");
        assert_eq!(PREP_NAMES[prep::SPLIT], "split_write_watch_ms");
        assert_eq!(PREP_NAMES[prep::HEAP_SYNC_MS], "heap_sync_ms");
        assert_eq!(PREP_NAMES[prep::GPU_SYNC], "gpu_sync_prepare_ms");
        assert_eq!(prep::SPLIT + 14, prep::HEAP_SYNC_MS, "host::split_line stores 14 parts");
        set_prep(prep::COPIES_MS, &[16.7, 2.0, 3.5, 1.0, 10.0, 4.0]);
        set_prep(prep::HEAP_SYNC_MS, &[1.25]);
        let line = prep_line();
        assert_eq!(&line[..6], &[16.7, 2.0, 3.5, 1.0, 10.0, 4.0]);
        assert_eq!(line[prep::HEAP_SYNC_MS], 1.25);
        // Past the end: ignored, not a panic.
        set_prep(PREP.len() - 1, &[7.0, 8.0]);
        assert_eq!(prep_line()[PREP.len() - 1], 7.0);
    }

    /// FLICKER-REGRESS-3: off by default (dev.23), set live to 1 (dev.21)
    /// and back.
    #[test]
    fn dev21_switches_are_off_until_set() {
        assert!(!mesh_yz_old() && !view_words_kept() && !unordered_now_off() && !let_go_stamp_kept());
        LET_GO_STAMP_KEPT.set("1").unwrap();
        assert!(let_go_stamp_kept());
        LET_GO_STAMP_KEPT.set("off").unwrap();
        assert!(!let_go_stamp_kept());
        assert!(MESH_YZ_OLD.set("2").is_err());
        assert!(!mesh_yz_old());
    }

    #[test]
    fn values_are_read_as_their_choices() {
        let c = ["8", "60", "240", "alt"];
        assert_eq!(parse(&c, Some(" 60 ")), Some(1));
        assert_eq!(parse(&c, Some("alt")), Some(3));
        assert_eq!(parse(&c, Some("61")), None);
        assert_eq!(parse(&c, None), None);
        let b = ["0", "1", "alt"];
        assert_eq!(parse(&b, Some("on")), Some(1));
        assert_eq!(parse(&b, Some("false")), Some(0));
        assert_eq!(parse(&c, Some("on")), None, "no on/off for a number");
    }

    #[test]
    fn a_switch_is_set_checked_and_alt_takes_the_first_two_in_turn() {
        static S: Live = Live::new("test_switch", "VICTORY_TEST_SWITCH_NONE_SUCH", &["8", "60", "alt"], "test");
        assert_eq!((S.chosen(), S.now_text(), S.on()), (0, "8", false));
        assert!(S.set("61").is_err());
        assert_eq!(S.now(), 0, "a refused value changes nothing");
        S.set("60").unwrap();
        assert_eq!((S.text(), S.on(), S.next()), ("60".to_string(), true, "alt"));
        S.set("alt").unwrap();
        // The first half first (well inside it: the tick is 16 ms).
        assert_eq!(S.now_text(), "8");
        assert_eq!(S.text(), "alt (now 8)");
        assert_eq!(S.next(), "8");
        // Half the second ago: the second half.
        ALT_FROM.store(alt_clock().saturating_sub(ALT_SECONDS * 1000 + 500), Relaxed);
        assert_eq!(S.now_text(), "60");
        ALT_FROM.store(alt_clock().saturating_sub(2 * ALT_SECONDS * 1000 + 500), Relaxed);
        assert_eq!(S.now_text(), "8");
        S.set("8").unwrap();
        assert_eq!(S.now_text(), "8");
    }

    #[test]
    fn the_registry_names_every_switch_once_with_its_old_behaviour_first() {
        for (i, l) in ALL.iter().enumerate() {
            assert_eq!(find(l.name).map(|f| f.var), Some(l.var));
            assert!(ALL[..i].iter().all(|o| o.name != l.name));
            assert!(l.var.starts_with("VICTORY_"));
            assert!(l.choices.len() >= 2);
            assert!(l.choices.iter().position(|c| *c == "alt").is_none_or(|a| a == l.choices.len() - 1 && a >= 2));
        }
        assert_eq!(TABLED_FRAMES.choices[0].parse::<u32>(), Ok(TABLED_FRAMES_BEFORE));
        assert_eq!(READBACK_PENDING.choices[0], "0");
        assert_eq!(LIST_COPY_BATCH.choices[0], "1", "on by default: the same slots (descriptor::host tests)");
        assert_eq!(COPY_RUN_MIRROR.choices[0], "1", "on by default: the same mirroring (descriptor tests)");
        assert_eq!(SEND_OVERLAP.choices[0], "1", "on by default: the same bytes, copied while the lists are recorded");
        assert_eq!(UNDER_LOCKFREE.choices[0], "1", "on by default: the same slots, read without the lock");
        assert_eq!(UPLOAD_RESERVE_UNLOCKED.choices[0], "1", "on by default: the same arenas (upload tests)");
        assert_eq!(SEND_ONE_PASS.choices[0], "0", "off by default; 1 lays out the same (host::send tests)");
        assert_eq!(LAND_ON_HELPER.choices[0], "0");
        assert_eq!(BATCH_RETIRE.choices[0], "0");
        assert_eq!(REFRESH_LOCKLESS.choices[0], "0");
        assert_eq!(REFRESH_BATCH.choices[0], "0");
        assert_eq!(SKIP_VIEW_ASK.choices[0], "0");
        assert_eq!(ASK_FIRST.choices[0], "0");
        assert_eq!(CARD_PASS_BATCH.choices[0], "0");
        assert_eq!(CHANGED_RUNS.choices[0], "0");
        assert_eq!(UPLOAD_POOL.choices[0], "0");
        assert_eq!(REFRESH_FROM_WRITERS.choices[0], "0");
        assert_eq!(KEEP_AHEAD.choices[0], "0");
        assert_eq!(WRITTEN_AT.choices[0], "0");
        assert_eq!(HOST_TEXTURE_SCOPE.choices[0], "0");
        assert_eq!(BAKE_PASS_SKIP.choices[0], "0");
        assert_eq!(WIDE_EACH_INLINE.choices[0], "0");
        assert_eq!(DSTORAGE_OVERWRITE.choices[0], "0");
        assert_eq!(DSTORAGE_FILE_HOLD.choices[0], "0");
        assert_eq!(HASH_SLICES.choices[0], "0");
        assert_eq!(SETTLE_UNLOCKED.choices[0], "0");
        assert_eq!(SEND_FREE_FIRST.choices[0], "0");
        assert_eq!(TEXBACK_SAME.choices[0], "0");
        assert_eq!(TEXBACK_WHOLE.choices[0], "0");
        assert_eq!(TEXBACK_DEDUPE.choices[0], "0");
        assert_eq!(PSO_DEMAND_FIRST.choices[0], "0");
        assert_eq!(PSO_EXTRA_WORKERS.choices[0], "0");
        assert_eq!(PSO_BOOST.choices[0], "0");
        assert_eq!(PSO_DEMAND_MOST.choices[0], "0");
        assert_eq!(PSO_DEDUPE.choices[0], "0");
        assert_eq!(GUARD_LOCK_SPLIT.choices[0], "0");
        assert_eq!(OPEN_UNLOCKED.choices[0], "0");
        assert_eq!(PSO_EXTRA_PREWARM.choices[0], "0");
        assert_eq!(PSO_BASE_FIRST.choices[0], "0");
        assert_eq!(MAP_DECOUPLE.choices[0], "0");
        assert_eq!(ENTRY_BURST.choices[0], "0");
        assert_eq!(GATE_ALWAYS.choices[0], "0");
        assert_eq!(FENCE_NARROW.choices[0], "0");
        assert_eq!(WROTE_PARTS.choices[0], "0");
        assert_eq!(FLIGHT_CAPTURE.choices[0], "0");
        assert_eq!(MAP_FIRST.choices[0], "0");
        assert_eq!(STREAM_FIRST.choices[0], "0");
        assert_eq!(SHOW_NEW_ONLY.choices[0], "0");
        assert_eq!(PRESENT_DRAIN.choices[0], "0");
        assert_eq!(WC_NO_BACK.choices[0], "0");
        assert_eq!(LAND_FREE.choices[0], "0");
        assert_eq!(ALIAS_PROTECT_UNLOCKED.choices[0], "0");
        assert_eq!(SUBMIT_SPLIT.choices[0], "0");
        assert_eq!(TABLE_SAME.choices[0], "0");
        assert_eq!(PASS_FRAME.choices[0], "0", "the title's origin count, as before");
        assert_eq!(FRAME_THROTTLE.choices[0], "0", "the clock, as before");
        assert_eq!(RANGE_MEMO.choices[0], "0", "off by default here, though upstream has it on");
        assert_eq!(PARALLEL_COPY_BACK.choices[0], "0", "the landing pool's launch count, as before");
        assert_eq!(PORT_GUARD.choices[0], "0", "askings wait for armings and for the lock, as before");
        assert_eq!(WRITTEN_EPOCHS.choices[0], "0", "the journal's map behind its lock, as before");
        assert_eq!(PREP_SPLIT.choices[0], "0", "prep_split 0: nothing timed, as before");
        assert_eq!(STRETCH_ROUTE.choices[0], "0", "measure only, off unless asked for");
        assert_eq!(BURY_ASIDE.choices[0], "0", "taken out where flights land, dropped by victory-drops, as before");
        assert_eq!(SWEEP_ASIDE.choices[0], "0", "dropped in the sweep by the submitting thread, as before");
        assert_eq!(UNIFIED_BACK.choices[0], "0", "every declared write copied back, as before");
        assert_eq!(&UNIFIED_BACK.choices[..2], ["0", "1"], "alt takes 0 and #3838's set in turn");
        // (Looked at only while unified_back is not 0: first, #3838's values.)
        assert_eq!(WC_PIECES.choices[0], "2");
        assert_eq!(UNIFIED_ALIAS.choices[0], "1");
        assert_eq!(UNIFIED_KEEP_STORES.choices[0], "0", "upstream's whole-page sends");
        assert_eq!(UNIFIED_NONCOHERENT.choices[0], "0", "the class list as given");
        for l in [&MESH_YZ_OLD, &VIEW_WORDS_KEPT, &UNORDERED_NOW_OFF, &LET_GO_STAMP_KEPT] {
            assert_eq!(l.choices, ["0", "1"], "{}: 0 is dev.23's behaviour, 1 dev.21's", l.name);
        }
        assert!(find("late_wait_lists").is_none());
    }
}
