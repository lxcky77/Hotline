//! Host copies of title buffers (decision 0007, step 3 and "Copies of title
//! memory"). Title buffers are title memory, which the host GPU cannot
//! read, so a buffer a draw uses gets a persistent host buffer of its size
//! on first use (system memory shaders may also write), and the ranges each
//! submission reads (vertex, index and constant data, buffer views) are
//! brought up to date from title memory before it runs: the 64 KiB pages
//! the title wrote since they were last copied ([`crate::watch`]: write
//! watching, or read-only guards on physical-page views), all of it where
//! neither works. A title GPU address inside the buffer is the same offset
//! in its copy. Ranges shaders write go back to title memory after the
//! submission ([`Shadow::gpu_writes`]).
//!
//! shortcut: only the ranges draws are known to read are brought up to
//! date (vertex and index buffer views, constant buffers in tables, root
//! descriptors, buffer views in tables); buffers read through directly
//! indexed heaps keep what their first use copied.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use windows::Win32::Graphics::Direct3D12::ID3D12Resource;

use crate::host::{HostList, host};
use crate::watch::PAGE;

pub(crate) struct CopiedState {
    pages: Vec<u64>,
    ranged: [(usize, usize, u64); 2],
    /// With `range_memo` (after trustno1-coder/VIctory-NVIDIA
    /// #3818): more ranges taken whole, one slot each by the hash of the
    /// range's ends ([`memo_slot`]), [`MEMO_SLOTS`] once the first is noted.
    /// Empty with the switch off: it is dropped at the next note then.
    memo: Vec<(usize, usize, u64)>,
}

/// Slots of a copy's memo ([`CopiedState::memo`]): 64 of 24 bytes.
const MEMO_SLOTS: usize = 64;

/// Copies of this many bytes or fewer keep no memo (as upstream).
const MEMO_MIN_LEN: usize = 4096;

/// The memo's slot of `[from, to)`.
pub(crate) fn memo_slot(from: usize, to: usize) -> usize {
    let h = (from as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ (to as u64).wrapping_mul(0xC2B2_AE3D_27D4_EB4F);
    ((h ^ (h >> 29)) as usize) & (MEMO_SLOTS - 1)
}

/// Since the last frame line, what the memo answered (`range_memo`): 0 the
/// ranges it alone knew as taken whole (looks that copied nothing by it,
/// and refreshes it kept pages of), 1 their bytes not read again.
pub(crate) static MEMO_SERVED: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

fn memo_served(bytes: usize) {
    MEMO_SERVED[0].fetch_add(1, Ordering::Relaxed);
    MEMO_SERVED[1].fetch_add(bytes as u64, Ordering::Relaxed);
}

impl CopiedState {
    pub(crate) fn new(pages: usize) -> Self {
        Self { pages: vec![0; pages], ranged: [(0, 0, 0); 2], memo: Vec::new() }
    }

    /// The latest asking after which a range that holds `[from, to)` was
    /// taken whole (0: none is known), by the two slots alone.
    pub(crate) fn ranged(&self, from: usize, to: usize) -> u64 {
        self.ranged.iter().filter(|r| r.0 <= from && to <= r.1).map(|r| r.2).max().unwrap_or(0)
    }

    /// [`CopiedState::ranged`], and what the memo's slot of `[from, to)` says
    /// (0 off, or where it holds another range or none).
    fn ranged_parts(&self, from: usize, to: usize, memo: bool) -> (u64, u64) {
        let slots = self.ranged(from, to);
        let memo = if memo {
            self.memo.get(memo_slot(from, to)).filter(|r| r.0 <= from && to <= r.1).map_or(0, |r| r.2)
        } else {
            0
        };
        (slots, memo)
    }

    /// The two slots and, with `memo`, the memo: the latest asking after
    /// which a range that holds `[from, to)` was taken whole (the tests'
    /// question; the code asks [`CopiedState::ranged_parts`] for the count).
    #[cfg(test)]
    pub(crate) fn ranged_with(&self, from: usize, to: usize, memo: bool) -> u64 {
        let (slots, memo) = self.ranged_parts(from, to, memo);
        slots.max(memo)
    }

    /// All of `[from, to)` is in the copy as of asking `now`: the last, the
    /// longest, and with `memo` (a copy of more than [`MEMO_MIN_LEN`] bytes,
    /// `copy_len`) the range's memo slot. With `memo` off a memo is let go.
    pub(crate) fn took_whole(&mut self, from: usize, to: usize, now: u64, memo: bool, copy_len: usize) {
        self.ranged[0] = (from, to, now);
        if to - from >= self.ranged[1].1 - self.ranged[1].0 {
            self.ranged[1] = (from, to, now);
        }
        if memo && copy_len > MEMO_MIN_LEN {
            if self.memo.is_empty() {
                self.memo = vec![(0, 0, 0); MEMO_SLOTS];
            }
            self.memo[memo_slot(from, to)] = (from, to, now);
        } else if !memo && !self.memo.is_empty() {
            self.memo = Vec::new();
        }
    }

    /// What [`Shadow::copy_stale`] decides for `[from, to)` of a copy of
    /// title memory `[start, end)`, given this asking `now` and the pages'
    /// last writes `written` (in page order): the runs to take (from, to,
    /// taken before), the pages taken before and written since, and the
    /// bytes the memo alone kept from being taken. Notes the pages taken.
    /// `light`: the slots (and with `memo` the memo) count.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn stale_runs(
        &mut self,
        (start, end): (usize, usize),
        from: usize,
        to: usize,
        now: u64,
        written: &[(usize, u64)],
        light: bool,
        memo: bool,
    ) -> (Vec<(usize, usize, bool)>, Vec<(usize, u64)>, usize) {
        let base = start / PAGE;
        let mut writes = written.iter().peekable();
        // Pages the range holds in part are never noted in `copied`, and
        // were copied again at every refresh of the range, written or not:
        // of the heap's buffer views alone two ends for each of 4,400
        // copies, every frame. A range that was taken whole, and not written
        // since, is as it was.
        let (ranged, ranged_slots) = if light {
            let (slots, memo) = self.ranged_parts(from, to, memo);
            (slots.max(memo), slots)
        } else {
            (0, 0)
        };
        let mut memo_kept = 0usize;
        let (mut runs, mut run) = (Vec::new(), None::<(usize, bool)>);
        // Pages taken before and written since: in the order of their runs.
        let mut again_at: Vec<(usize, u64)> = Vec::new();
        let last = (to - 1) / PAGE;
        for page in from / PAGE..=last {
            let write = match writes.peek() {
                Some(&&(p, w)) if p == page => {
                    writes.next();
                    w
                }
                _ => 0,
            };
            let at = &mut self.pages[page - base];
            let taken = (*at).max(ranged);
            if ranged > ranged_slots && !(taken == 0 || write > taken) {
                // Left alone by the memo alone: the slots would have taken it.
                let without = (*at).max(ranged_slots);
                if without == 0 || write > without {
                    memo_kept += ((page + 1) * PAGE).min(to) - (page * PAGE).max(from);
                }
            }
            if taken == 0 || write > taken {
                // A page only partly in the range is copied in part: it
                // stays stale for the rest.
                if (page * PAGE).max(start) >= from && ((page + 1) * PAGE).min(end) <= to {
                    *at = now;
                }
                // Cut where pages taken before meet pages never taken.
                let again = taken != 0;
                if again {
                    again_at.push((page, taken));
                }
                if let Some((first, known)) = run
                    && known != again
                {
                    runs.push(((first * PAGE).max(from), (page * PAGE).min(to), known));
                    run = None;
                }
                run.get_or_insert((page, again));
            } else if let Some((first, known)) = run.take() {
                runs.push(((first * PAGE).max(from), (page * PAGE).min(to), known));
            }
        }
        // Cut to the range: next to it shaders may be writing the copy.
        if let Some((first, known)) = run {
            runs.push(((first * PAGE).max(from), ((last + 1) * PAGE).min(to), known));
        }
        (runs, again_at, memo_kept)
    }
}

/// `Shadow::ucls`'s low byte for a copy over memory of more than one class.
const MIXED: u64 = 0xff;

/// A title buffer's host copy.
pub(crate) struct Shadow {
    /// Title memory's pages of 4 KiB (from the one `start` lies in on), a bit
    /// each, that what shaders wrote was put into since a refresh last looked
    /// at them ([`Shadow::take_landed`]); empty until then ([`LandBits`]).
    landings: LandBits,
    /// Whether any is.
    landing: std::sync::atomic::AtomicBool,
    /// The bytes of `buffer`, once asked.
    width: std::sync::OnceLock<u64>,
    pub(crate) buffer: ID3D12Resource,
    data: *mut u8,
    gpu: u64,
    /// Where the title buffer starts and how long it is.
    start: u64,
    len: u64,
    /// Per page of title memory from `start`'s on: the write-watch asking
    /// after which it was last copied (0: never), plus the last and longest
    /// whole-taken ranges ([`Shadow::copy_stale`]) under the same lock.
    copied: Mutex<CopiedState>,
    /// Whether the memory is write-watched: unknown, yes, no.
    watched: AtomicU8,
    /// Lock-free mirror of `!pending.is_empty()` for common non-writing reads.
    has_pending: AtomicBool,
    /// Ranges shaders of a submission not yet copied back may be writing:
    /// title memory there is older than the copy.
    pending: Mutex<Vec<(usize, usize)>>,
    /// With [`relay`]: how many submissions not yet copied back declared
    /// each range of `pending` ([`Flights`]). Locked inside `pending`'s
    /// lock.
    flights: Mutex<Flights>,
    /// The copy's bytes before the submission ran, for the ranges its
    /// shaders write (`pending`), each at its offset in the copy: what the
    /// GPU wrote differs. Room for the whole copy; only those ranges' bytes
    /// are set (and read).
    before: Mutex<Option<Vec<u8>>>,
    /// Held shared while pieces of the copy are landed (`crate::land`), each
    /// its own bytes of it on several threads, and alone while title bytes
    /// go in under shader writes ([`Shadow::merge_under_writes`]), which
    /// takes `before`'s lock too. Taken ahead of that one.
    merging: RwLock<()>,
    /// With snapshots kept ([`keeps`]): which 64 KiB pieces of the snapshot
    /// hold the copy's bytes as they are now, and whether the snapshot is
    /// counted in [`KEPT_BYTES`].
    kept: Mutex<(Vec<bool>, bool)>,
    /// When the copy was last asked for (`crate::host::moment`): a window
    /// outside buffers nothing asked for in a while, and nothing holds, is
    /// let go ([`let_go_idle`]).
    used: AtomicU64,
    /// The lowest and highest title address asked for in the copy (a
    /// window is 4 MiB whatever was asked: measured for the memory line).
    asked: [AtomicU64; 2],
    /// Asks for the copy that gave no length (root views: they read from
    /// their address to the copy's end, whatever lies there).
    unsized_asks: AtomicU64,
    /// Whether shaders were ever declared to write it.
    written: std::sync::atomic::AtomicBool,
    /// A number no other copy has had. Its address is no name for a copy:
    /// one let go and another made may share it.
    id: u64,
    /// With [`cards`], for a big title buffer: `buffer` is in the card's
    /// own memory, and this is the rest of the copy.
    card: Option<Card>,
    /// A window of title memory outside buffers, not a title buffer's copy.
    window: bool,
    /// Of a copy with two sides: only the dwords the title changed go up,
    /// as with [`send_changed`] ([`by_address`]).
    changes_only: std::sync::atomic::AtomicBool,
    /// A window in card memory the CPU maps ([`bar_windows`]).
    mapped: bool,
    /// Whether [`AHEAD`] holds ranges of this copy ([`Shadow::card_ahead`]):
    /// set and cleared under its lock, looked at before it is taken.
    ahead: std::sync::atomic::AtomicBool,
    /// With `crate::inplace`: not a copy at all. `buffer` is placed in a
    /// heap opened on the title memory itself, so shaders read and write
    /// the title's own bytes and nothing is copied either way. The heap,
    /// and the bytes from the buffer's first byte to `start` (the heap
    /// begins on a 64 KiB line; a title buffer need not).
    place: Option<(windows::Win32::Graphics::Direct3D12::ID3D12Heap, u64)>,
    /// With `crate::lazy`: 0 not known yet, 1 not lazy, else its slot + 2.
    lazy: std::sync::atomic::AtomicUsize,
    /// `wc_no_back` (`crate::wcnoback`): `UNKNOWN` until a shader write is
    /// declared with the switch on, then whether that write stays on the
    /// card (`CARD_ONLY`) or why not.
    wcnb: AtomicU8,
    /// `wc_no_back=2` (upstream's rule, `crate::wcnoback::upstream`): 0 not
    /// looked at, 1 not in write-combined memory, 2 is, 3 is and counted.
    wcnb_up: AtomicU8,
    /// `unified_back` (`crate::memclass`): the memory class of the whole
    /// copy as last looked up, with the records' generation then (above
    /// 8 bits; below: 0 not known, the class + 1, or [`MIXED`]).
    ucls: AtomicU64,
    /// `unified_back`: shader writes of this copy were left on the card
    /// (not copied back) at least once.
    ub_left: AtomicBool,
}

/// What a copy in the card's memory ([`cards`]) has beside the buffer
/// shaders see.
struct Card {
    /// The CPU's side, in the PC's memory: what `data` maps. Title memory
    /// is copied into it as into any copy, and what changed in it goes to
    /// the card's side before the next submission.
    staging: ID3D12Resource,
    /// The card side's bytes as they were when the submission's shaders
    /// started, in the card's memory too: made when shader writes are
    /// first declared for the copy, and compared with the card's side, on
    /// the card, after each submission that declares some.
    before: std::sync::OnceLock<Before>,
    /// Serializes the one-time making of `before` ([`Shadow::card_make_before`]).
    before_lock: Mutex<()>,
    /// Offsets of the copy whose bytes changed on the CPU's side and have
    /// not gone to the card's side yet.
    dirty: Mutex<Vec<(usize, usize)>>,
    /// With [`relay`]: the offsets that went from `dirty` to the card's
    /// side, each with the number of the send that took it
    /// ([`card_dirty`]), kept until a fetch sent after it has been merged.
    /// Locked inside `dirty`'s lock.
    sent: Mutex<SentRuns>,
    /// Whether something was put into `dirty` since it was last taken.
    touched: std::sync::atomic::AtomicBool,
    /// The copy itself, for [`CHANGED`]: set once it is shared
    /// ([`note_carded`]).
    me: std::sync::OnceLock<std::sync::Weak<Shadow>>,
    /// `VICTORY_FLIGHT_CAPTURE` (`crate::host::flight`): until when
    /// ([`crate::host::coarse_ms`]) the copy is in the class whose flagged
    /// pieces the compare captures at each flight's end. Set by title bytes
    /// put in under ranges several flights declared, and by a fetch found
    /// not to be what its flight ended with. 0: never.
    capture_until: AtomicU64,
    /// The buffers' bytes (the title buffer's, rounded up to 64 KiB).
    size: u64,
}

/// Whether the host copies of big title buffers are in the card's own
/// memory (on by default since run 75 showed it holds: the BVH skinning
/// list went from 50.5 to 4.5 ms on the card; `VICTORY_CARD_BUFFERS=0`
/// keeps every copy in the PC's memory, as before. Read when a copy is
/// made, so it takes a fresh start).
///
/// Every host copy was a buffer in the PC's memory that the card reads
/// and writes over the bus, so that our code can fill it and compare it.
/// The title's shaders read almost all their buffer data from a few big
/// title buffers (in the gameplay frame of run 69, 190-330 MB of distinct
/// ranges of the 174 MB heap per list against 0-13 MB elsewhere), and a
/// skinning dispatch of ONE group of 32 threads took 1.8 ms on the card
/// (run 70): the time of some 170 loads one after the other, not of the
/// arithmetic.
///
/// With the switch, a title buffer of [`card_limits`]' size or more has two
/// sides. Shaders see `Shadow::buffer`, in the card's memory. The CPU's
/// side (`Card::staging`, what `Shadow::data` maps) takes title memory as
/// before, and the ranges that changed in it are copied to the card's side
/// before each submission (`Host::card_before`). What shaders wrote is
/// found on the card: after the submission's lists a compute pass of ours
/// compares each declared range, by 64 KiB piece, with the card side's
/// bytes from before (`Card::before`), and only the pieces that differ are
/// fetched and merged into title memory, byte by byte as
/// [`Shadow::copy_back`] does (`Host::card_back`, [`Shadow::card_merge`]).
/// No snapshot is taken and nothing is compared on the CPU for such a copy.
///
/// What it assumes is what [`keeps`] assumes: shaders write a copy only in
/// ranges declared as written. A write outside them is seen by later
/// shaders, as before, and goes back to the title the next time a declared
/// range holds its piece (before: never).
pub(crate) fn cards() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_CARD_BUFFERS").is_none_or(|v| v != "0"))
}

/// Default `(min_mb, max_mb)` for [`card_limits`] chosen from the adapter's
/// local VRAM budget (`DXGI_QUERY_VIDEO_MEMORY_INFO.Budget`), in bytes.
///
/// - Unknown (`None`, e.g. WARP) or `<= 12 GiB` (8–12 GB cards, whose WDDM
///   budget is below 12 GiB): `(16, 512)` MiB, matching the 12 GB baseline.
/// - `> 12 GiB` and `< 20 GiB` (16 GB cards, whose WDDM budget is typically
///   ~13.5–15.2 GiB): `(4, 2048)` MiB.
/// - `>= 20 GiB` (24–32+ GB cards): `(1, (budget_mb / 4).min(8192))` MiB,
///   capping at 25% of local budget (at most 8 GiB) so "before" twins (up to 2x)
///   still leave headroom for textures and render targets.
fn default_card_limits_mb(local_vram_budget: Option<u64>) -> (u64, u64) {
    let Some(budget_bytes) = local_vram_budget else {
        return (16, 512);
    };
    let budget_mb = budget_bytes >> 20;
    const TWELVE_GIB_MB: u64 = 12 * 1024;
    const TWENTY_GIB_MB: u64 = 20 * 1024;
    if budget_mb <= TWELVE_GIB_MB {
        (16, 512)
    } else if budget_mb < TWENTY_GIB_MB {
        (4, 2048)
    } else {
        (1, (budget_mb / 4).min(8192))
    }
}

/// Resolve `(min_bytes, max_bytes)` from the adapter's local VRAM budget and
/// optional explicit MiB overrides from `VICTORY_CARD_BUFFERS_MIN_MB` /
/// `VICTORY_CARD_BUFFERS_MB`.
fn resolve_card_limits(
    local_vram_budget: Option<u64>,
    min_mb_override: Option<u64>,
    max_mb_override: Option<u64>,
) -> (u64, u64) {
    const MIB: u64 = 1 << 20;
    let (default_min_mb, default_max_mb) = default_card_limits_mb(local_vram_budget);
    let min_bytes = min_mb_override.unwrap_or(default_min_mb).saturating_mul(MIB).max(MIB);
    let max_bytes = max_mb_override.unwrap_or(default_max_mb).saturating_mul(MIB);
    (min_bytes, max_bytes)
}

victory_core::launch_var!("VICTORY_CARD_BUFFERS_MIN_KB", "", "The smallest title buffer copied to the card's memory, in KiB (unset: scaled by the card's budget)");
victory_core::launch_var!("VICTORY_CARD_BUFFERS_MB", "", "The most MiB of title buffer copies in the card's memory (unset: scaled by the card's budget, 512 up to 12 GiB, 2048 on 16 GB cards)");

/// The smallest title buffer whose copy goes to the card's memory, and the
/// most bytes of such copies (their "before" twins not counted: a copy
/// shaders write takes its size twice), both in bytes:
/// `VICTORY_CARD_BUFFERS_MIN_MB` and `VICTORY_CARD_BUFFERS_MB`.
/// Defaults scale with the adapter's local VRAM budget (16 MiB / 512 MiB on
/// `<= 12 GiB` budgets, 4 MiB / 2048 MiB on 16 GB cards, 1 MiB / up to 8192 MiB
/// on `>= 20 GiB` budgets), and explicit env vars always override.
fn card_limits() -> (u64, u64) {
    static LIMITS: std::sync::OnceLock<(u64, u64)> = std::sync::OnceLock::new();
    *LIMITS.get_or_init(|| {
        let env_mb = |name: &str| std::env::var(name).ok().and_then(|v| v.trim().parse::<u64>().ok());
        let vram_budget = crate::host::host().and_then(|h| h.video_memory()).map(|[budget, ..]| budget);
        let (mut min_bytes, max_bytes) = resolve_card_limits(
            vram_budget,
            env_mb("VICTORY_CARD_BUFFERS_MIN_MB"),
            env_mb("VICTORY_CARD_BUFFERS_MB"),
        );
        // `VICTORY_CARD_BUFFERS_MIN_KB` (after fxceless c36971b2) says the
        // least size in KiB, so that it can go under 1 MiB: 64 is every title
        // buffer. Copies under 1 MiB are nearly all there are and few bytes;
        // in the PC's memory every load, store and atomic a shader does on
        // them crosses the bus.
        if let Some(kib) = std::env::var("VICTORY_CARD_BUFFERS_MIN_KB").ok().and_then(|v| v.trim().parse::<u64>().ok())
            && kib > 0
        {
            min_bytes = kib << 10;
        }
        if card_all() {
            min_bytes = 0;
        }
        // Under the host's target, which every launcher's VICTORY_LOG has on:
        // on an 8 GB card the cap (512 MB) bounds the copies, and the line was
        // in no tester's log.
        tracing::info!(
            target: "victory_gpu::host",
            vram_budget_mb = vram_budget.map(|b| b >> 20),
            card_buffers_min_kb = min_bytes >> 10,
            card_buffers_max_mb = max_bytes >> 20,
            "card buffer limits"
        );
        (min_bytes, max_bytes)
    })
}

/// Bytes alive of copies' card sides, and of their "before" twins.
static CARD_BYTES: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// The bytes of the CPU's sides of title buffers' copies that have a card
/// side: in the PC's memory shared with the card, and until now only in the
/// memory lines' "other". Each such copy's CPU side is the buffer of `size`
/// bytes its card side was made for ([`copied_buffer`]: `card_for(size)`
/// counts `size` in `CARD_BYTES[0]`, and the copy's drop takes the same off),
/// so they are `CARD_BYTES[0]`. (With `VICTORY_CARD_ALL` a small copy's card
/// side is in the PC's memory too; that half stays in "other".)
pub(crate) fn card_cpu_side_bytes() -> u64 {
    CARD_BYTES[0].load(Ordering::Relaxed)
}

/// Title buffers whose copy the card's memory had room for but the byte cap
/// ([`card_limits`]' second number) turned down, since the start, and their
/// bytes: said nowhere before (`card_cap_text`).
static CARD_CAPPED: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// "; the cap N MB: M turned down by it (B MB), R for want of room on the
/// card (S MB)", for the per-second line of the copies in the card's memory.
pub(crate) fn card_cap_text() -> String {
    format!(
        "; the cap {} MB: {} turned down by it ({} MB), {} for want of room on the card ({} MB)",
        card_limits().1 >> 20,
        CARD_CAPPED[0].load(Ordering::Relaxed),
        CARD_CAPPED[1].load(Ordering::Relaxed) >> 20,
        CARD_REFUSED[0].load(Ordering::Relaxed),
        CARD_REFUSED[1].load(Ordering::Relaxed) >> 20
    )
}

/// Whether the texture queue leaves room on the card for the card copies
/// of title buffers that are not made yet
/// (`VICTORY_CARD_ROOM_FOR_BUFFERS=1`; off by default).
///
/// The copies are made in one burst when the world loads (run 189: 94 of
/// its 95 within two seconds, right before the first world frame), and
/// [`card_for`] makes one only while the card is under eight tenths of its
/// budget. That held as long as the textures picked by index filled the
/// card after the burst. Since the texture queue keeps packed neighbours
/// (52b8060) it fills the card while the world loads: 85% and more at the
/// burst in runs 190 to 192, so one copy of 95 was made, the CPU looked
/// for shader writes in 600 to 720 MB a frame where it had been 30, and
/// the frame went from about 240 to 370-470 ms.
///
/// With the switch, the texture queue's rule (`resource::room`) counts the
/// part of [`card_limits`]' second number that no copy has taken yet as
/// used, and a copy may be made up to nine tenths of the budget: the room
/// it takes was kept for it. After the burst what is kept is what the
/// burst left of the limit (87 MB of 1,024 in run 189).
///
/// On by default from the build after run 199
/// (`VICTORY_CARD_ROOM_FOR_BUFFERS=0`: off, as before). Run 193 had it on and still made 31 copies of 95: the copies
/// and the world's render targets (+1,603 MB) arrive in the same first
/// world frame and raced for the 448 MB left under the line, and a copy
/// turned down is not asked for again (`lookup` asks once), while its room
/// went on being kept (616 MB to the end of the run). So now: the texture
/// queue also keeps room for the targets (`resource::targets_room_kept`),
/// a copy is made up to 97 hundredths of the budget (its room was kept),
/// and the room of a copy turned down is given up ([`CARD_REFUSED`]).
fn card_room_kept_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_CARD_ROOM_FOR_BUFFERS").is_none_or(|v| v != "0"))
}

/// Title buffers big enough for a copy in the card's memory that were
/// turned down for want of room, since the start, and their bytes: their
/// copies stay in the PC's memory for as long as the title keeps the
/// buffers, so no room is kept for them any more.
static CARD_REFUSED: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// The bytes of the card's memory the texture queue leaves free for card
/// copies of title buffers not made yet ([`card_room_kept_on`]): 0 with
/// the switch off or without card copies.
pub(crate) fn card_room_kept() -> u64 {
    if !card_room_kept_on() || !cards() {
        return 0;
    }
    // Not more than such copies came to in any session, whatever they may
    // come to: on a card of 24 GB a quarter of its budget was kept for them,
    // 5 GB that never came (941 MB in 97 copies after fifteen minutes), and
    // no texture was made any more with 5 GB of the card free (session
    // play-1125-0127: 1,453 passes refused, the ground and people black).
    const SEEN: u64 = 1 << 30;
    card_limits().1.min(SEEN).saturating_sub(CARD_BYTES[0].load(Ordering::Relaxed) + CARD_REFUSED[1].load(Ordering::Relaxed))
}

/// The copies in the card's memory.
static CARDED: Mutex<Vec<std::sync::Weak<Shadow>>> = Mutex::new(Vec::new());

/// A copy with a card side is shared: it goes into [`CARDED`], and knows
/// itself for [`CHANGED`]. Changed before that (nothing should be), it is
/// put on the list at once.
fn note_carded(shadow: &Arc<Shadow>) {
    CARDED.lock().unwrap_or_else(|e| e.into_inner()).push(Arc::downgrade(shadow));
    if let Some(card) = &shadow.card {
        let _ = card.me.set(Arc::downgrade(shadow));
        if changed_kept() && card.touched.load(Ordering::Acquire) {
            CHANGED.lock().unwrap_or_else(|e| e.into_inner()).push(Arc::downgrade(shadow));
        }
    }
}

/// The copies in the card's memory whose CPU side changed since
/// [`card_dirty`] last took their ranges: each is put here when its
/// `touched` goes from unset to set (`Shadow::card_changed_runs`). A copy may
/// be in it twice, or with nothing left to take; never missing while it has
/// ranges not taken.
///
/// Why: [`card_dirty`] walked every copy in the card's memory at every
/// submission (an upgrade and an atomic swap each) to find the few that
/// changed. With every title buffer's copy on the card
/// (`VICTORY_CARD_BUFFERS_MIN_KB=64`) that is about 3,400 copies, some 16
/// times a frame, all on the submitting thread (part of the preparing line's
/// "for copies in the card's memory", 7 ms a frame in runs CG1/T0).
static CHANGED: Mutex<Vec<std::sync::Weak<Shadow>>> = Mutex::new(Vec::new());

victory_core::launch_var!("VICTORY_CARD_CHANGED_LIST", "0", "card_dirty takes the changed copies from a list, not a walk over every copy (1; alt in turn)");

/// Whether [`card_dirty`] takes the changed copies from [`CHANGED`]
/// (`VICTORY_CARD_CHANGED_LIST=1`; `alt`: twenty seconds so, twenty the walk
/// over every copy, in turn, each change said in the log; in diagnostics
/// builds `VICTORY_AB` may name it). Off by default. Both give the same
/// ranges of the same copies; only the order of the copies may differ.
///
/// From fxceless/victory-fork commit 6d20eed6 (GPL-3.0-or-later), its
/// `VICTORY_CARD_CHANGED_LIST` part, carried by hand to this tree's
/// `touched` flag.
fn changed_list() -> bool {
    #[cfg(feature = "diagnostics")]
    if let Some(on) = crate::ab::pick("VICTORY_CARD_CHANGED_LIST") {
        return on;
    }
    /// 0 the walk, 1 the list, 2 in turn.
    static MODE: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
    match *MODE.get_or_init(|| match std::env::var("VICTORY_CARD_CHANGED_LIST").as_deref().map(str::trim) {
        Ok("1") => 1,
        Ok("alt") => 2,
        _ => 0,
    }) {
        0 => false,
        1 => true,
        _ => {
            static EPOCH: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
            let on = (EPOCH.get_or_init(std::time::Instant::now).elapsed().as_secs() / 20) % 2 == 1;
            static LAST: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(2);
            if LAST.swap(u8::from(on), Ordering::Relaxed) != u8::from(on) {
                tracing::info!(
                    "the changed copies in the card's memory are taken from a list from now (VICTORY_CARD_CHANGED_LIST=alt): {}",
                    if on { "ON" } else { "off, every copy is walked as usual" }
                );
            }
            on
        }
    }
}

/// Whether [`CHANGED`] is kept at all (the switch is set to `1` or `alt`, or
/// `VICTORY_AB` names it).
fn changed_kept() -> bool {
    static KEPT: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *KEPT.get_or_init(|| {
        #[cfg(feature = "diagnostics")]
        if crate::ab::bit("VICTORY_CARD_CHANGED_LIST").is_some() {
            return true;
        }
        std::env::var("VICTORY_CARD_CHANGED_LIST").is_ok_and(|v| matches!(v.trim(), "1" | "alt"))
    })
}

/// Since the last frame line: bytes copied to card sides and the ranges
/// they were; pieces compared on the card, pieces fetched and their
/// bytes; the waits for the card the fetches added and their microseconds.
pub(crate) static CARD_STATS: [AtomicU64; 7] = [const { AtomicU64::new(0) }; 7];

pub(crate) fn live_span_bytes() -> u64 {
    CARD_BYTES[0].load(Ordering::Relaxed)
        + WINDOW_CARD_BYTES.load(Ordering::Relaxed)
        + bar_windows::live_bytes()
}

/// (windows alive, their bytes), each window once, for the allocation-failure
/// record: `None` if the table is busy (never waits, so it cannot deadlock
/// with the thread that is allocating while it holds the table).
pub(crate) fn windows_try() -> Option<(u64, u64)> {
    let loose = LOOSE.try_read().ok()?;
    let mut seen: Vec<(usize, u64)> = loose.values().map(|s| (Arc::as_ptr(s) as usize, s.len)).collect();
    seen.sort_unstable();
    seen.dedup_by_key(|e| e.0);
    Some((seen.len() as u64, seen.iter().map(|e| e.1).sum()))
}

/// [`CARD_STATS`], taken; then the copies in the card's memory, their
/// bytes and their "before" twins' bytes.
pub(crate) fn card_stats() -> [u64; 10] {
    let mut out = [0u64; 10];
    for (i, stat) in CARD_STATS.iter().enumerate() {
        out[i] = stat.swap(0, Ordering::Relaxed);
    }
    out[7] = {
        let mut carded = CARDED.lock().unwrap_or_else(|e| e.into_inner());
        if changed_kept() {
            // (The walk over every copy drops the ones that are gone; with
            // the list nothing else does.)
            carded.retain(|w| w.strong_count() > 0);
        }
        carded.iter().filter(|w| w.strong_count() > 0).count() as u64
    };
    out[8] = CARD_BYTES[0].load(Ordering::Relaxed)
        + WINDOW_CARD_BYTES.load(Ordering::Relaxed)
        + bar_windows::live_bytes();
    out[9] = CARD_BYTES[1].load(Ordering::Relaxed);
    out
}

/// The bytes of the hashes kept on the card for a copy of `size` bytes: 16
/// for each 64 KiB piece (a copy that does not start on a piece boundary
/// has one piece more).
pub(crate) fn card_hash_bytes(size: u64) -> u64 {
    (size / PIECE as u64 + 2) * 16
}

/// Where a copy's hashes on the card are, with their GPU virtual address.
/// With `VICTORY_HASH_SLICES` (live `hash_slices`) a slice of a buffer
/// shared with other copies' hashes (`class` is its size class; it goes back
/// to [`HASH_POOL`] when the copy is dropped), else, and for hashes larger
/// than a shared buffer, a buffer of their own (`class` is `None`), as
/// before. After trustno1 #3592 (fl4rion): a copy's hashes are a few hundred
/// bytes, and a committed buffer each (a driver allocation, a residency wait
/// and 64 KiB of the card's memory at the least) took up to 871 ms of a frame
/// on the submitting thread as 3,686 copies were made at world entry, and
/// some 240 MB of the card's memory.
struct Before {
    buffer: ID3D12Resource,
    gpu: u64,
    class: Option<usize>,
}

/// The shared buffers' size: one wait for residency per 4 MiB of hashes.
pub(crate) const HASH_BLOCK: u64 = 4 << 20;
/// The smallest slice; slices are powers of two from it up to a block, and
/// start on a multiple of it (root views take any 4-byte aligned
/// address).
const HASH_SMALLEST: u64 = 256;

/// Slices of the shared buffers: those given back, by size class, and what
/// is left of the newest buffer (the buffer, the address of what is left,
/// and how many bytes). `B` is the buffer (a resource; a number in tests).
struct HashPool<B> {
    free: Vec<Vec<(B, u64)>>,
    rest: Option<(B, u64, u64)>,
    /// Shared buffers made since the start.
    blocks: u64,
}

static HASH_POOL: Mutex<HashPool<ID3D12Resource>> = Mutex::new(HashPool::new());

/// The size class of a slice for `bytes` of hashes, if a block holds it.
fn hash_class(bytes: u64) -> Option<usize> {
    let size = bytes.max(HASH_SMALLEST).next_power_of_two();
    (size <= HASH_BLOCK).then(|| (size / HASH_SMALLEST).trailing_zeros() as usize)
}

impl<B: Clone> HashPool<B> {
    const fn new() -> Self {
        HashPool { free: Vec::new(), rest: None, blocks: 0 }
    }

    fn list(&mut self, class: usize) -> &mut Vec<(B, u64)> {
        if self.free.len() <= class {
            self.free.resize_with(class + 1, Vec::new);
        }
        &mut self.free[class]
    }

    /// A slice for `bytes` of hashes (its buffer, address and class): one
    /// given back, or cut from the newest shared buffer, or from a new one
    /// made with `make` (bytes to buffer and its address).
    fn take(&mut self, bytes: u64, make: impl FnOnce(u64) -> Option<(B, u64)>) -> Option<(B, u64, usize)> {
        let class = hash_class(bytes)?;
        let size = HASH_SMALLEST << class;
        if let Some((buffer, gpu)) = self.list(class).pop() {
            return Some((buffer, gpu, class));
        }
        if self.rest.as_ref().is_none_or(|r| r.2 < size) {
            let (buffer, gpu) = make(HASH_BLOCK)?;
            // What is left of the buffer before goes to the free lists, in
            // the largest slices it holds (each as aligned as its place
            // allows, and every cut is on a multiple of the smallest).
            if let Some((old, mut at, mut left)) = self.rest.replace((buffer, gpu, HASH_BLOCK)) {
                let smallest = HASH_SMALLEST.trailing_zeros() as usize;
                while left >= HASH_SMALLEST {
                    let by_left = (63 - left.leading_zeros()) as usize - smallest;
                    let by_place = (at.trailing_zeros() as usize).saturating_sub(smallest);
                    let c = by_left.min(by_place);
                    self.list(c).push((old.clone(), at));
                    at += HASH_SMALLEST << c;
                    left -= HASH_SMALLEST << c;
                }
            }
            self.blocks += 1;
        }
        let rest = self.rest.as_mut()?;
        let taken = (rest.0.clone(), rest.1, class);
        rest.1 += size;
        rest.2 -= size;
        Some(taken)
    }

    fn give(&mut self, class: usize, buffer: B, gpu: u64) {
        self.list(class).push((buffer, gpu));
    }
}

/// A slice for `bytes` of hashes from the shared buffers, or from a new one
/// made with `make` (bytes to buffer).
fn hash_take(bytes: u64, make: impl FnOnce(u64) -> Option<ID3D12Resource>) -> Option<Before> {
    let mut pool = HASH_POOL.lock().unwrap_or_else(|e| e.into_inner());
    let (buffer, gpu, class) = pool.take(bytes, |block| {
        let buffer = make(block)?;
        // SAFETY: a live buffer just made.
        let gpu = unsafe { buffer.GetGPUVirtualAddress() };
        Some((buffer, gpu))
    })?;
    Some(Before { buffer, gpu, class: Some(class) })
}

/// A slice of class `class` is free again: its copy was dropped, which is
/// after the card ran the last submission that used it (the submission's
/// `CardPlan` holds the copies it used until it has run).
fn hash_give(class: usize, buffer: ID3D12Resource, gpu: u64) {
    HASH_POOL.lock().unwrap_or_else(|e| e.into_inner()).give(class, buffer, gpu);
}

/// A buffer of `size` bytes in the card's memory for a title buffer's
/// copy, if the copy is to be there: [`cards`] is on, the size is within
/// [`card_limits`] and below 1 GiB (the compare counts in 32 bits), and the
/// host has what it takes (`Host::card_ready`).
///
/// With it, whether the buffer holds an older one's bytes
/// (`crate::bufferheaps`): then the whole of it goes up from the CPU's side
/// before anything reads it ([`Shadow::card_send_whole`]).
fn card_for(size: u64) -> Option<(ID3D12Resource, bool)> {
    let there = card_room_for(size);
    if there.is_some() || !card_all() || size >= 1 << 30 {
        return there;
    }
    // Two sides all the same, the card's in the PC's memory.
    let host = host()?;
    if !cards() || !host.card_ready() {
        return None;
    }
    let (buffer, _) = host.shared_buffer(size)?;
    CARD_BYTES[0].fetch_add(size, Ordering::Relaxed);
    Some((buffer, false))
}

/// Whether every title buffer's copy has two sides, however small
/// (`VICTORY_CARD_ALL=1`; off by default).
///
/// A copy with one side, in the PC's memory, is what the card reads while
/// our refreshes write it: a submission that is prepared changes it under
/// the ones in the air ahead of it. The title's CPU does not write what they
/// still read, but its own buffer copies are done by us at preparing
/// (`crate::host::send` has the order of those right for copies with two
/// sides), and so are the bytes put in beside shaders' writes.
fn card_all() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_CARD_ALL").is_some_and(|v| v == "1"))
}

/// [`card_for`] in the card's own memory.
fn card_room_for(size: u64) -> Option<(ID3D12Resource, bool)> {
    if !cards() {
        return None;
    }
    let (least, most) = card_limits();
    if size < least || size >= 1 << 30 {
        return None;
    }
    let host = host()?;
    if !host.card_ready() {
        return None;
    }
    // Only while the card has room: with this copy on it, a fifth of the
    // budget the system gives us must still be free. Copies are made when
    // the world loads, before the textures fill the card; the texture
    // queue's own rule (`resource::room`: nine tenths of the budget) counts
    // them, so the card's use stays where it was and the textures' share
    // shrinks by the copies' bytes, at most `card_limits`' second number.
    // (With `card_room_kept_on` the texture queue kept this copy's room
    // free, and the copy may go up to the queue's own line.)
    let hundredths = if card_room_kept_on() { 97 } else { 80 };
    if let Some([budget, used, ..]) = host.video_memory()
        && used + size > budget / 100 * hundredths
    {
        // Said, with the numbers it was decided by: run 193 made 31 copies
        // of 95 and no line named the others. The first 64, then every
        // 32nd.
        let n = CARD_REFUSED[0].fetch_add(1, Ordering::Relaxed) + 1;
        let bytes = CARD_REFUSED[1].fetch_add(size, Ordering::Relaxed) + size;
        if n <= 64 || n.is_multiple_of(32) {
            tracing::info!(
                "no card copy for a title buffer of {} KiB: the card has {} MB in use of a budget of {} MB and a copy is made up to \
                 {} MB; the copies made hold {} MB of at most {} MB; {} buffers turned down so far ({} MB), frame {}",
                size >> 10,
                used >> 20,
                budget >> 20,
                (budget / 100 * hundredths) >> 20,
                CARD_BYTES[0].load(Ordering::Relaxed) >> 20,
                most >> 20,
                n,
                bytes >> 20,
                crate::frame::current()
            );
        }
        return None;
    }
    if CARD_BYTES[0].fetch_add(size, Ordering::Relaxed) + size > most {
        CARD_BYTES[0].fetch_sub(size, Ordering::Relaxed);
        CARD_CAPPED[0].fetch_add(1, Ordering::Relaxed);
        CARD_CAPPED[1].fetch_add(size, Ordering::Relaxed);
        return None;
    }
    let buffer = host.title_card_buffer(size);
    if buffer.is_none() {
        CARD_BYTES[0].fetch_sub(size, Ordering::Relaxed);
    }
    buffer
}

/// The most bytes of windows outside buffers whose copies go to the card's
/// memory (`VICTORY_CARD_WINDOWS_MB`; 0, the default, none).
///
/// Windows are two thirds of the PC memory the card shares (run 104: 861
/// windows, 3,552 MB of 5,400), and every draw that takes vertices, indices
/// or constants from the title's own allocator reads them over the bus.
/// Shaders write none of them (run 91: "0.0 MB compared in 0 ranges of
/// windows"), so a window on the card needs only what a card copy has
/// already: the CPU's side takes title memory as before, and what changed
/// in it goes up before each submission. No hashes, no compare, no fetch,
/// unless a shader does declare a write to it one day.
///
/// A window goes to the card while there is room under this number and
/// while a fifth of the card's budget is free, as title buffers do
/// (`card_for`): textures keep their room, and once they have filled the
/// card later windows stay where they are. The CPU's side stays in the PC's
/// memory, so the memory shared with the card does not shrink by this
/// alone; what moves is what shaders read.
fn window_card_most() -> u64 {
    static MOST: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *MOST.get_or_init(|| {
        std::env::var("VICTORY_CARD_WINDOWS_MB").ok().and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(0) << 20
    })
}

/// Bytes alive of windows' card sides ([`window_card_most`]).
static WINDOW_CARD_BYTES: AtomicU64 = AtomicU64::new(0);

/// A buffer in the card's memory for a window of `size` bytes, if it is to
/// be there ([`window_card_most`]).
fn window_card_for(size: u64) -> Option<ID3D12Resource> {
    let there = window_room_for(size);
    if there.is_some() || !windows_own() || !cards() {
        return there;
    }
    // Two sides all the same, the card's in the PC's memory.
    let host = host()?;
    if !host.card_ready() {
        return None;
    }
    let (buffer, _) = host.shared_buffer(size)?;
    WINDOW_CARD_BYTES.fetch_add(size, Ordering::Relaxed);
    Some(buffer)
}

// Windows in card memory the CPU maps (`VICTORY_WINDOWS_BAR_MB`).
pub(crate) mod bar_windows;

/// Whether windows outside buffers have two sides too, so that submissions
/// in the air read the bytes they were prepared with (`VICTORY_WINDOWS_OWN=1`;
/// off by default: it takes the windows' bytes again, 3.3 GB in capture
/// replay2, and what changes in them under submissions in the air is what the
/// title's CPU writes, which it does not while they read it).
fn windows_own() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_WINDOWS_OWN").is_some_and(|v| v == "1"))
}

/// [`window_card_for`] in the card's own memory.
fn window_room_for(size: u64) -> Option<ID3D12Resource> {
    let most = window_card_most();
    if most == 0 || !cards() {
        return None;
    }
    let host = host()?;
    if !host.card_ready() {
        return None;
    }
    if let Some([budget, used, ..]) = host.video_memory()
        && used + size > budget / 10 * 8
    {
        return None;
    }
    if WINDOW_CARD_BYTES.fetch_add(size, Ordering::Relaxed) + size > most {
        WINDOW_CARD_BYTES.fetch_sub(size, Ordering::Relaxed);
        return None;
    }
    let buffer = host.uav_buffer(size);
    if buffer.is_none() {
        WINDOW_CARD_BYTES.fetch_sub(size, Ordering::Relaxed);
    }
    buffer
}

/// What went up, by send: its number, and the offsets, in order and joined
/// (a refresh sends thousands of runs of a few words).
#[derive(Default)]
struct SentRuns(Vec<(u64, DirtyRanges)>);

/// Ranges taken for a send, shared with the note of it (`SentRuns`) instead
/// of copied for it (`VICTORY_BATCH_DEDUP=0`: copied, as before).
pub(crate) type DirtyRanges = Arc<Vec<(usize, usize)>>;

/// Whether the batch's repeated work is saved (`VICTORY_BATCH_DEDUP=0`: as
/// before).
pub(crate) fn batch_dedup() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_BATCH_DEDUP").is_none_or(|v| v != "0"))
}

impl SentRuns {
    #[cfg(test)]
    fn note(&mut self, number: u64, ranges: Vec<(usize, usize)>) {
        self.note_joined(number, Arc::new(joined(ranges)));
    }

    /// `ranges` are in order and joined.
    fn note_joined(&mut self, number: u64, ranges: DirtyRanges) {
        if ranges.is_empty() {
            return;
        }
        match self.0.iter_mut().find(|s| s.0 == number) {
            Some((_, all)) => {
                let mut merged = Vec::with_capacity(all.len() + ranges.len());
                merged.extend_from_slice(all);
                merged.extend_from_slice(&ranges);
                *all = Arc::new(joined(merged));
            }
            None => self.0.push((number, ranges)),
        }
    }

    /// Sends up to `number` are of no use any more.
    fn forget(&mut self, number: u64) {
        self.0.retain(|s| s.0 > number);
    }

    /// Adds to `out` what sends after `number` took of `[from, to)`.
    fn near(&self, number: u64, from: usize, to: usize, out: &mut Vec<(usize, usize)>) {
        for (_, ranges) in self.0.iter().filter(|s| s.0 > number) {
            let first = ranges.partition_point(|r| r.1 <= from);
            out.extend(ranges[first..].iter().take_while(|r| r.0 < to).copied());
        }
    }

    #[cfg(test)]
    fn of(all: &[(usize, usize, u64)]) -> SentRuns {
        let mut sent = SentRuns::default();
        for &(a, b, number) in all {
            sent.note(number, vec![(a, b)]);
        }
        sent
    }
}

/// The copies in the card's memory whose CPU side changed since they were
/// last asked: each with the changed offsets, in order and joined where
/// they touch. The ranges are taken: the caller copies them to the card's
/// side (`Host::card_before`).
///
/// With [`relay`], `sent_as` is the number of the send that takes them
/// (`crate::host`'s order of the queue): each range is noted with it, in
/// the same lock that took it, so that a merge of pieces fetched before
/// that send knows the card did not hold these bytes yet
/// ([`Shadow::card_merge_relay`]). Notes of sends that every fetch still to
/// be merged came after are dropped.
pub(crate) fn card_dirty(sent_as: u64) -> Vec<(Arc<Shadow>, DirtyRanges)> {
    let mut out = Vec::new();
    let take = |c: &Card, fetched: u64| -> DirtyRanges {
        let mut dirty = c.dirty.lock().unwrap_or_else(|e| e.into_inner());
        let ranges = Arc::new(joined(std::mem::take(&mut *dirty)));
        if relay() {
            let mut sent = c.sent.lock().unwrap_or_else(|e| e.into_inner());
            sent.forget(fetched);
            sent.note_joined(sent_as, if batch_dedup() { ranges.clone() } else { Arc::new((*ranges).clone()) });
        }
        ranges
    };
    if changed_kept() {
        // Taken either way: the walk takes every changed copy's ranges, so
        // what the list holds then names copies with nothing left to take.
        let changed = std::mem::take(&mut *CHANGED.lock().unwrap_or_else(|e| e.into_inner()));
        if changed_list() {
            let fetched = RELAY_FETCHED.load(Ordering::Acquire);
            for weak in changed {
                let Some(shadow) = weak.upgrade() else {
                    continue;
                };
                let ranges = shadow
                    .card
                    .as_ref()
                    .filter(|c| c.touched.swap(false, Ordering::AcqRel))
                    .map(|c| take(c, fetched))
                    .unwrap_or_default();
                if !ranges.is_empty() {
                    out.push((shadow, ranges));
                }
            }
            return out;
        }
    }
    let mut carded = CARDED.lock().unwrap_or_else(|e| e.into_inner());
    let fetched = RELAY_FETCHED.load(Ordering::Acquire);
    carded.retain(|weak| {
        let Some(shadow) = weak.upgrade() else {
            return false;
        };
        let ranges = shadow
            .card
            .as_ref()
            .filter(|c| c.touched.swap(false, Ordering::AcqRel))
            .map(|c| take(c, fetched))
            .unwrap_or_default();
        if !ranges.is_empty() {
            out.push((shadow, ranges));
        }
        true
    });
    out
}

/// Diagnostics (`crate::host::upcheck`, nothing in the air): copies whose
/// pages the write watch and the guards hold for unchanged since they were
/// taken, compared with title memory, `most` bytes a call in turn. `say` gets
/// the copy, the title address of a page that is not the same, the words that
/// differ and the first of them (its address, the copy's value, title
/// memory's). Returns the bytes compared.
pub(crate) fn stale_pages(most: usize, say: &mut dyn FnMut(&Shadow, usize, usize, (usize, u32, u32))) -> usize {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let mut all: Vec<Arc<Shadow>> = buffers_read().values().filter_map(|e| e.shadow.clone()).collect();
    all.extend(LOOSE.write().unwrap_or_else(|e| e.into_inner()).values().cloned());
    all.retain(|s| s.place.is_none() && s.watched.load(Ordering::Relaxed) == 1);
    all.sort_by_key(|s| s.id);
    let next = NEXT.load(Ordering::Relaxed);
    let turn = all.partition_point(|s| s.id < next);
    let mut done = 0;
    let mut title = vec![0u8; PAGE];
    for shadow in all[turn..].iter().chain(&all[..turn]) {
        if done >= most {
            NEXT.store(shadow.id, Ordering::Relaxed);
            break;
        }
        let (start, end) = (shadow.start as usize, (shadow.start + shadow.len) as usize);
        // (What it finds written stays noted for the next refresh.)
        let Some((_, written)) = crate::watch::writes(start, end, true) else {
            continue;
        };
        let written: std::collections::HashMap<usize, u64> = written.into_iter().collect();
        let copied = shadow.copied.lock().unwrap_or_else(|e| e.into_inner()).pages.clone();
        for (i, &at) in copied.iter().enumerate() {
            let page = start / PAGE + i;
            if at == 0 || written.get(&page).is_some_and(|&w| w > at) {
                continue;
            }
            let (lo, hi) = ((page * PAGE).max(start), ((page + 1) * PAGE).min(end));
            let title = &mut title[..hi - lo];
            if !crate::host::read_into(lo as *const u8, title) {
                continue;
            }
            done += hi - lo;
            // SAFETY: inside the mapping; nothing is in the air and the
            // submission lock is held.
            let held = unsafe { std::slice::from_raw_parts(shadow.data.add(lo - start).cast_const(), hi - lo) };
            if held == title {
                continue;
            }
            let word = |b: &[u8], k: usize| u32::from_le_bytes([b[k], b[k + 1], b[k + 2], b[k + 3]]);
            let differ: Vec<usize> = (0..(hi - lo) & !3).step_by(4).filter(|&k| word(held, k) != word(title, k)).collect();
            // Written meanwhile: not stale, and the next refresh sees it.
            let again = crate::watch::writes(lo, hi, true).is_none_or(|(_, w)| w.iter().any(|&(p, w)| p == page && w > at));
            if let Some(&k) = differ.first()
                && !again
            {
                say(shadow, lo, differ.len(), (lo + k, word(held, k), word(title, k)));
            }
        }
    }
    done
}

/// Copies of memory (from, to, bytes: apart), on several threads if they are
/// many.
pub(crate) fn copy_all(copies: Vec<(usize, usize, usize)>) {
    copy_all_from(copies, 4 << 20);
}

/// [`copy_all`], spread over the kept threads from more than `from` bytes on.
pub(crate) fn copy_all_from(copies: Vec<(usize, usize, usize)>, from: usize) {
    let bytes: usize = copies.iter().map(|c| c.2).sum();
    if bytes > from {
        // (Asked to spread less: about a piece for each thread, up to a
        // megabyte, as from 4 MiB on.)
        let job = if from < 4 << 20 { (bytes / (wide_threads() + 1)).next_multiple_of(4096).clamp(64 << 10, WIDE_JOB) } else { WIDE_JOB };
        wide(copy_jobs_of(copies, job));
        return;
    }
    for (src, dst, len) in copies {
        // SAFETY: the caller's ranges.
        unsafe { std::ptr::copy_nonoverlapping(src as *const u8, dst as *mut u8, len) };
    }
}

/// A title buffer copy was done on the CPU into `[dst, dst + len)`: all of it
/// goes up to the copies in the card's memory that hold it, whether their
/// CPU side held the same before or not. Left out is what shaders in the air
/// may be writing (such a copy waits for them, or is done on the card).
pub(crate) fn send_copied(dst: usize, len: usize) {
    for shadow in carded_copies() {
        let (start, end) = (shadow.start as usize, (shadow.start + shadow.len) as usize);
        let (from, to) = (dst.max(start), (dst + len).min(end));
        if from >= to {
            continue;
        }
        let busy: Vec<(usize, usize)> = if shadow.has_pending.load(Ordering::Acquire) {
            shadow.pending.lock().unwrap_or_else(|e| e.into_inner()).iter().copied().filter(|&(a, b)| a < to && b > from).collect()
        } else {
            Vec::new()
        };
        for (a, b) in outside(from, to, busy) {
            shadow.copy(a, b);
        }
    }
}

/// The copies in the card's memory (diagnostics: `crate::host::upcheck`).
pub(crate) fn carded_copies() -> Vec<Arc<Shadow>> {
    CARDED.lock().unwrap_or_else(|e| e.into_inner()).iter().filter_map(std::sync::Weak::upgrade).collect()
}

/// Ranges in order, those that overlap or touch as one.
fn joined(mut ranges: Vec<(usize, usize)>) -> Vec<(usize, usize)> {
    // In order and apart already (what one stretch of them is): as they are,
    // without the sort and the pass that joins (TaynanGT/Vice-Tay#286, with
    // `crate::perf::send_one_pass`).
    if ranges.len() < 2 || crate::perf::send_one_pass() && ranges.windows(2).all(|w| w[0].1 < w[1].0) {
        return ranges;
    }
    // (The sort that finds what is in order already: they come as a few
    // stretches of tens of thousands in order, put behind one another.)
    ranges.sort();
    // Joined in place, in the ranges' own storage (TaynanGT/Vice-Tay PR #166
    // 876a02f8, fxceless/victory-fork PR #1431 9342db15): a range that
    // starts inside or at the end of the one kept before it widens that one.
    ranges.dedup_by(|next, kept| {
        if next.0 > kept.1 {
            return false;
        }
        kept.1 = kept.1.max(next.1);
        true
    });
    ranges
}

/// Runs of pieces to hash again (`Host::card_before`), those that overlap
/// or touch as one, in order: every piece of `runs` is in the result once
/// and no other piece is. Ranges sent up lie close together (514 a frame
/// for 87 MB in run 102), and each had a pass of its own over its pieces,
/// so a piece that held several ranges was hashed once for each.
pub(crate) fn joined_piece_runs(mut runs: Vec<CardSpan>) -> Vec<CardSpan> {
    runs.sort_unstable_by_key(|r| r.first);
    let mut out: Vec<CardSpan> = Vec::new();
    for run in runs {
        match out.last_mut() {
            Some(last) if run.first <= last.first + last.pieces => {
                last.pieces = last.pieces.max(run.first + run.pieces - last.first);
                last.to = last.to.max(run.to);
            }
            _ => out.push(run),
        }
    }
    out
}

/// A declared range of a copy in the card's memory, as the compare on the
/// card takes it: its offsets in the copy, its first 64 KiB piece (pieces
/// are cut at multiples of 64 KiB of title memory; piece 0 holds offset
/// 0), how many pieces hold it, and where the copy starts in piece 0.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CardSpan {
    pub(crate) from: u32,
    pub(crate) to: u32,
    pub(crate) first: u32,
    pub(crate) pieces: u32,
    pub(crate) skew: u32,
}

/// [`CardSpan`] for offsets `[from, to)` (`from < to`) of a copy of title
/// memory from `start` on.
fn card_span_of(start: usize, from: usize, to: usize) -> CardSpan {
    let pieces = pieces_of(start, from, to);
    CardSpan {
        from: from as u32,
        to: to as u32,
        first: pieces.start as u32,
        pieces: pieces.len() as u32,
        skew: (start % PIECE) as u32,
    }
}

/// The offsets of piece `i` of `span` that lie in the span, for a copy of
/// `len` bytes of title memory from `start` on: what is fetched and merged
/// of a piece the compare found differing.
fn card_piece_of(start: usize, len: usize, span: &CardSpan, i: u32) -> (usize, usize) {
    let (lo, hi) = piece_at(start, len, (span.first + i) as usize);
    (lo.max(span.from as usize), hi.min(span.to as usize))
}

/// The offsets [`Shadow::card_hashed`] gives, for a card's buffer of `size`
/// bytes for title memory from `start` on.
fn card_hashed_of(start: usize, size: usize, piece: usize) -> (usize, usize) {
    let (lo, hi) = piece_at(start, size, piece);
    (lo & !15, hi.next_multiple_of(16))
}

#[cfg(test)]
mod card_tests {
    use super::{CardSpan, PIECE, card_hashed_of, card_piece_of, card_span_of, joined, joined_piece_runs};

    /// Joined runs hold every piece of the runs given, once, and no other.
    #[test]
    fn piece_runs_join_without_losing_or_adding_pieces() {
        let run = |first: u32, pieces: u32| CardSpan {
            from: first * 65536,
            to: (first + pieces) * 65536,
            first,
            pieces,
            skew: 7,
        };
        let runs = vec![run(40, 1), run(3, 2), run(4, 1), run(5, 3), run(40, 1), run(9, 1), run(41, 2), run(100, 1)];
        let mut wanted: Vec<u32> = runs.iter().flat_map(|r| r.first..r.first + r.pieces).collect();
        wanted.sort_unstable();
        wanted.dedup();
        let joined = joined_piece_runs(runs);
        let got: Vec<u32> = joined.iter().flat_map(|r| r.first..r.first + r.pieces).collect();
        assert_eq!(got, wanted);
        assert_eq!(joined.iter().map(|r| (r.first, r.pieces)).collect::<Vec<_>>(), [(3, 5), (9, 1), (40, 3), (100, 1)]);
        assert!(joined.iter().all(|r| r.skew == 7));
        assert!(joined_piece_runs(Vec::new()).is_empty());
    }

    #[test]
    fn shared_sent_notes_merge_as_copied_ones_did() {
        let first = std::sync::Arc::new(vec![(0usize, 8usize), (16, 24)]);
        let mut sent = super::SentRuns::default();
        sent.note_joined(3, first.clone());
        // The note shares the taken ranges instead of copying them.
        assert!(std::sync::Arc::ptr_eq(&sent.0[0].1, &first));
        sent.note_joined(3, std::sync::Arc::new(vec![(8, 12), (40, 48)]));
        assert_eq!(*sent.0[0].1, vec![(0, 12), (16, 24), (40, 48)]);
        assert_eq!(*first, vec![(0, 8), (16, 24)], "what was handed out is not changed");
        let mut out = Vec::new();
        sent.near(2, 0, 100, &mut out);
        assert_eq!(out, vec![(0, 12), (16, 24), (40, 48)]);
    }

    /// The offsets the compare's shader takes for a piece (`CARD_COMPARE`
    /// in host.rs), before it widens them to 16 bytes.
    fn shader_piece(span: &CardSpan, i: u32) -> (u32, u32) {
        let piece = span.first + i;
        let lo = piece * 65536;
        let lo = if lo > span.skew { lo - span.skew } else { 0 };
        let hi = (piece + 1) * 65536 - span.skew;
        (lo.max(span.from), hi.min(span.to))
    }

    /// The pieces of a span cover it without gaps, and the shader's
    /// arithmetic names the same bytes as ours.
    #[test]
    fn the_shader_and_the_merge_cut_the_same_pieces() {
        for start in [0usize, 4096, PIECE - 16, PIECE, 3 * PIECE + 0x1f00, 0xd_b790_df00] {
            let len = 5 * PIECE + 4096;
            for (from, to) in [(0, len), (0, 1), (16, PIECE), (PIECE - 4, PIECE + 4), (2 * PIECE, len), (12345, 4 * PIECE + 7)] {
                let span = card_span_of(start, from, to);
                let mut at = from;
                for i in 0..span.pieces {
                    let (lo, hi) = card_piece_of(start, len, &span, i);
                    assert_eq!(lo, at, "{start:#x} {from} {to} piece {i}");
                    assert!(hi > lo && hi - lo <= PIECE);
                    assert_eq!(shader_piece(&span, i), (lo as u32, hi as u32), "{start:#x} {from} {to} piece {i}");
                    at = hi;
                }
                assert_eq!(at, to, "{start:#x} {from} {to}");
            }
        }
    }

    /// Changed ranges are joined where they overlap or touch, and only there.
    /// What is fetched of a piece to hash it is what the shader hashes.
    #[test]
    fn a_piece_is_hashed_here_as_on_the_card() {
        for start in [0usize, 0x10_0000, 0xd_5edb_c780, 0x12_3456_7008] {
            for size in [1usize << 16, 5 << 16, 0x20_0000] {
                let span = card_span_of(start, 0, size);
                for i in 0..span.pieces {
                    // As `CARD_COMPARE` has it.
                    let (piece, skew, size) = (span.first + i, span.skew, size as u32);
                    let lo = (piece * 65536).saturating_sub(skew);
                    let hi = ((piece + 1) * 65536 - skew).min(size);
                    let shader = (lo & !15, (hi + 15) & !15);
                    let here = card_hashed_of(start, size as usize, piece as usize);
                    assert_eq!((here.0 as u32, here.1 as u32), shader, "start {start:#x} size {size:#x} piece {piece}");
                }
            }
        }
    }

    #[test]
    fn ranges_join_where_they_touch() {
        assert_eq!(joined(vec![(8, 12), (0, 4), (4, 6), (10, 20), (30, 31)]), [(0, 6), (8, 20), (30, 31)]);
        assert!(joined(Vec::new()).is_empty());
        // In order and apart: as they are. In order and touching, or out of
        // order: joined as before (TaynanGT/Vice-Tay#286).
        assert_eq!(joined(vec![(0, 10), (20, 30), (40, 50)]), [(0, 10), (20, 30), (40, 50)]);
        assert_eq!(joined(vec![(0, 10), (10, 20), (30, 40)]), [(0, 20), (30, 40)]);
        assert_eq!(joined(vec![(0, 10), (5, 8), (30, 40)]), [(0, 10), (30, 40)]);
        assert_eq!(joined(vec![(20, 30), (0, 10), (5, 25)]), [(0, 30)]);
        // The in-place join gives what a fresh list built range by range does.
        let mut seed = 0x9e37_79b9_u64;
        for round in 0..2000 {
            let n = round % 40;
            let ranges: Vec<(usize, usize)> = (0..n)
                .map(|_| {
                    seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                    let from = (seed >> 33) as usize % 512;
                    (from, from + (seed >> 20) as usize % 24)
                })
                .collect();
            let mut sorted = ranges.clone();
            sorted.sort();
            let mut want: Vec<(usize, usize)> = Vec::new();
            for (from, to) in sorted {
                match want.last_mut() {
                    Some(last) if from <= last.1 => last.1 = last.1.max(to),
                    _ => want.push((from, to)),
                }
            }
            assert_eq!(joined(ranges), want, "round {round}");
        }
    }
}

victory_core::launch_var!("VICTORY_RELAY", "2", "The relay: a submission waits only for the flights whose memory it reads (2), for everything in the air (1), or no relay (0)");

/// Whether the copy-back of what shaders wrote runs on a thread of its own,
/// beside the submitting thread and outside the submission lock
/// (`VICTORY_RELAY=1` or `2`; off by default; not with kept snapshots,
/// [`keeps`]). `crate::host::relay` says what it does; here it changes
/// what a copy keeps:
///
/// - the ranges shaders may be writing are counted per submission
///   ([`Flights`]): a range two flights declared stays closed to refreshes
///   until both have been copied back;
/// - the merge of what the card wrote never stores into memory the card
///   may be writing ([`merge_piece`]): what it learns goes into title
///   memory and into the copy's reference (the snapshot, or the CPU's side
///   of a copy in the card's memory), under that reference's lock;
/// - what goes up to a copy in the card's memory is numbered
///   ([`card_dirty`]), so that a merge can tell the title's bytes the card
///   had not received from bytes the card wrote.
pub(crate) fn relay() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    // On by default (stage 2, `crate::host::relay_exact`); `VICTORY_RELAY=0`
    // turns it off, `=1` asks for the first stage.
    // The crate's own tests run without it unless they ask: several of
    // them look at title memory right after a submission, which the
    // relay's landing thread may still be writing.
    *ON.get_or_init(|| std::env::var("VICTORY_RELAY").map_or(!cfg!(test), |v| v == "1" || v == "2") && !keeps())
}

/// The submission being prepared (its number among those started): what
/// [`Shadow::writing`] counts a declared range for ([`Flights`]).
static PREPARED: AtomicU64 = AtomicU64::new(0);

/// A submission's preparing begins (`crate::host`, under the submission
/// lock).
pub(crate) fn preparing(number: u64) {
    PREPARED.store(number, Ordering::Relaxed);
}

/// With [`relay`]: the number of the last send of changed ranges to the
/// card (`crate::host`'s order of the queue) that every fetch still to be
/// merged came after. Notes of sends up to it are of no use any more.
static RELAY_FETCHED: AtomicU64 = AtomicU64::new(0);

/// A fetch sent after send `number` is the oldest one that may still be
/// merged ([`RELAY_FETCHED`]).
pub(crate) fn relay_fetched(number: u64) {
    RELAY_FETCHED.fetch_max(number, Ordering::AcqRel);
}

/// With [`relay`]: how many submissions that are not copied back yet
/// declared each range shaders may be writing (range, count, the last
/// submission that declared it).
///
/// Without it a range declared by two flights was one entry, and the end
/// of the first flight's copy-back removed it while the second was still
/// writing: the next refresh would have put title bytes over what the
/// second flight's shaders were writing.
#[derive(Default)]
struct Flights(std::collections::HashMap<(usize, usize), (u32, u64)>);

impl Flights {
    /// Submission `number` declares `range`: counted once for it, however
    /// often it declares it.
    fn declare(&mut self, range: (usize, usize), number: u64) {
        let f = self.0.entry(range).or_insert((0, number));
        if f.0 == 0 || f.1 != number {
            *f = (f.0 + 1, number);
        }
    }

    /// One submission that declared `ranges` (each once) is copied back:
    /// the ranges no other submission still holds, in order.
    fn done(&mut self, ranges: &[(usize, usize)]) -> Vec<(usize, usize)> {
        let mut free = Vec::new();
        for range in ranges {
            match self.0.get_mut(range) {
                Some(f) if f.0 > 1 => f.0 -= 1,
                Some(_) => {
                    self.0.remove(range);
                    free.push(*range);
                }
                // Not counted (declared before anything counted): free.
                None => free.push(*range),
            }
        }
        free.sort_unstable();
        free
    }

    /// Whether more than one submission not landed yet declared ranges that
    /// meet `[from, to)`: one range counted twice, or two ranges declared
    /// by different submissions (`VICTORY_FLIGHT_CAPTURE`'s class).
    fn shared(&self, from: usize, to: usize) -> bool {
        let mut last = None;
        for (&(a, b), &(count, number)) in &self.0 {
            if a >= to || b <= from || count == 0 {
                continue;
            }
            if count > 1 || last.is_some_and(|l| l != number) {
                return true;
            }
            last = Some(number);
        }
        false
    }
}

/// The relay's merge of a stretch of a copy ([`relay`]). `now` is what the
/// card's memory holds, read once; `held` is the copy's reference for the
/// stretch (its snapshot, or the CPU's side of a copy in the card's
/// memory): what the card's memory held when it was last looked at;
/// `title` is title memory as just read. Every byte the card changed
/// (`now` differs from `held`) goes into `title` and into `held`; every
/// other byte of both stays as it is, so a byte the title wrote and the
/// card did not keeps the title's value. Whether `title` changed.
///
/// Nothing is stored into `now`'s source: the card may be writing it for a
/// later flight at this moment, and a store there, even of the value just
/// read, could undo that write. (The merge of a waited-for submission
/// stores every byte of a differing stretch back into the copy.)
fn merge_piece(now: &[u8], held: &mut [u8], title: &mut [u8]) -> bool {
    let mut differs = 0u8;
    for ((n, h), t) in now.iter().zip(held.iter_mut()).zip(title.iter_mut()) {
        let wrote = if *n != *h { 0xffu8 } else { 0 };
        let merged = (*t & !wrote) | (*n & wrote);
        differs |= merged ^ *t;
        *t = merged;
        *h = (*h & !wrote) | (*n & wrote);
    }
    differs != 0
}

/// `[from, to)` without the ranges of `skip`, in order.
fn outside(from: usize, to: usize, mut skip: Vec<(usize, usize)>) -> Vec<(usize, usize)> {
    skip.sort_unstable();
    let mut out = Vec::new();
    for_outside(from, to, skip, |a, b| out.push((a, b)));
    out
}

/// [`outside`] of ranges sorted by their start, each part handed to `part`
/// (TaynanGT/Vice-Tay PR #166, f0019f2e).
fn for_outside(from: usize, to: usize, skip: impl IntoIterator<Item = (usize, usize)>, mut part: impl FnMut(usize, usize)) {
    let mut at = from;
    for (a, b) in skip {
        if b <= at {
            continue;
        }
        if a >= to {
            break;
        }
        if a > at {
            part(at, a);
        }
        at = at.max(b);
    }
    if at < to {
        part(at, to);
    }
}

fn push_dirty_runs(dirty: &mut Vec<(usize, usize)>, runs: impl IntoIterator<Item = (usize, usize)>) {
    for (from, to) in runs {
        if from >= to {
            continue;
        }
        match dirty.last_mut() {
            Some(last) if from <= last.1 && to >= last.0 => *last = (last.0.min(from), last.1.max(to)),
            _ => dirty.push((from, to)),
        }
    }
}

#[cfg(test)]
mod relay_tests {
    use super::{Flights, changed_runs, merge_piece, outside, push_dirty_runs};

    #[test]
    fn push_dirty_runs_coalesces_adjacent_and_overlapping_ranges() {
        let mut dirty = Vec::new();
        push_dirty_runs(&mut dirty, [(10, 20), (20, 30), (25, 40), (50, 50), (60, 70), (55, 65)]);
        assert_eq!(dirty, vec![(10, 40), (55, 70)]);
    }

    /// A range two flights declared is free only when both are done, in
    /// either order; a submission that declares it many times counts once.
    #[test]
    fn a_range_stays_closed_until_every_flight_that_declared_it_is_done() {
        let (a, b) = ((0x1000, 0x2000), (0x1800, 0x3000));
        let mut flights = Flights::default();
        for _ in 0..3 {
            flights.declare(a, 7);
        }
        flights.declare(b, 7);
        flights.declare(a, 8);
        // Flight 7 lands: `a` is still flight 8's, `b` was only flight 7's.
        assert_eq!(flights.done(&[a, b]), vec![b]);
        // Declared again meanwhile by a third.
        flights.declare(a, 9);
        assert_eq!(flights.done(&[a]), vec![]);
        assert_eq!(flights.done(&[a]), vec![a]);
        assert!(flights.0.is_empty());
        // The later flight first: the same.
        flights.declare(a, 1);
        flights.declare(a, 2);
        assert_eq!(flights.done(&[a]), vec![]);
        assert_eq!(flights.done(&[a]), vec![a]);
        // A range never counted is free at once.
        assert_eq!(flights.done(&[b]), vec![b]);
    }

    /// `VICTORY_FLIGHT_CAPTURE`'s class: a range counted twice, or ranges
    /// of two submissions that meet, are shared by more than one flight; a
    /// range one submission declared many times, or ranges that do not
    /// meet, are not.
    #[test]
    fn ranges_of_more_than_one_flight_in_the_air_are_shared() {
        let mut flights = Flights::default();
        for _ in 0..4 {
            flights.declare((0x1000, 0x2000), 7);
        }
        assert!(!flights.shared(0x1000, 0x2000), "one submission, many times");
        flights.declare((0x3000, 0x4000), 8);
        assert!(!flights.shared(0x1800, 0x2800), "a range of 7 only");
        assert!(flights.shared(0x1800, 0x3800), "7's and 8's");
        flights.declare((0x1000, 0x2000), 9);
        assert!(flights.shared(0x1f00, 0x2000), "counted twice");
        assert!(!flights.shared(0x2000, 0x3000), "between them");
        let _ = flights.done(&[(0x1000, 0x2000)]);
        let _ = flights.done(&[(0x1000, 0x2000)]);
        assert!(!flights.shared(0x1000, 0x2000), "both landed");
    }

    /// The merge moves exactly the bytes the card changed, into title
    /// memory and into the reference, and stores nothing else.
    #[test]
    fn the_merge_stores_only_what_the_card_changed() {
        let held0: Vec<u8> = (0..200u32).map(|i| (i * 5 + 1) as u8).collect();
        let mut now = held0.clone();
        for at in [0usize, 3, 4, 5, 64, 199] {
            now[at] ^= 0x33;
        }
        // The title wrote other bytes meanwhile, and one the card wrote too.
        let mut title = held0.clone();
        for at in [1usize, 5, 100] {
            title[at] = 0xee;
        }
        let title0 = title.clone();
        let mut held = held0.clone();
        assert!(merge_piece(&now, &mut held, &mut title));
        for at in 0..200 {
            if now[at] != held0[at] {
                assert_eq!((title[at], held[at]), (now[at], now[at]), "the card's byte at {at}");
            } else {
                assert_eq!((title[at], held[at]), (title0[at], held0[at]), "untouched at {at}");
            }
        }
        // Again with nothing new: nothing changes and nothing is reported.
        let (title1, held1) = (title.clone(), held.clone());
        assert!(!merge_piece(&now, &mut held, &mut title));
        assert_eq!((title, held), (title1, held1));
    }

    #[test]
    fn ranges_are_cut_out() {
        assert_eq!(outside(10, 50, vec![]), vec![(10, 50)]);
        assert_eq!(outside(10, 50, vec![(0, 10), (50, 60)]), vec![(10, 50)]);
        assert_eq!(outside(10, 50, vec![(30, 35), (0, 12), (34, 40), (48, 99)]), vec![(12, 30), (40, 48)]);
        assert_eq!(outside(10, 50, vec![(0, 99)]), vec![]);
        // land_card's form: one joined set, each piece from its first range
        // by end address, gives the parts of the per-piece filter.
        let mut seed = 0x2545_f491_u64;
        let mut next = |m: usize| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (seed >> 33) as usize % m
        };
        for _ in 0..3000 {
            let skip: Vec<(usize, usize)> = (0..next(12)).map(|_| { let a = next(300); (a, a + next(40)) }).collect();
            let joined_skip = if skip.len() > 1 { super::joined(skip.clone()) } else { skip.clone() };
            let lo = next(300);
            let hi = lo + next(80);
            let near: Vec<(usize, usize)> = skip.iter().copied().filter(|&(a, b)| a < hi && b > lo).collect();
            let want = outside(lo, hi, near);
            let mut got = Vec::new();
            let from = &joined_skip[joined_skip.partition_point(|&(_, end)| end <= lo)..];
            super::for_outside(lo, hi, from.iter().copied(), |a, b| got.push((a, b)));
            assert_eq!(got, want, "{skip:?} {lo}..{hi}");
        }
    }

    /// A model of a copy in the PC's memory under the relay: the card
    /// writes `copy` directly; `snap` is the snapshot; `title` is title
    /// memory. Flight A and flight B declare overlapping ranges and both
    /// are in the air; the title's CPU writes in between and its bytes are
    /// put in beside the flights' (`merge_under_writes`: into the copy and
    /// the snapshot); A lands while B is still writing; then B lands.
    #[test]
    fn two_flights_overlapping_ranges_and_a_cpu_write_in_between() {
        const N: usize = 64;
        let base: Vec<u8> = (0..N as u32).map(|i| i as u8).collect();
        let (mut copy, mut title) = (base.clone(), base.clone());
        // A declares [0, 40), B declares [24, 64): each byte's snapshot is
        // taken when the first range that holds it is declared.
        let (a, b) = ((0usize, 40usize), (24usize, 64usize));
        let mut snap = base.clone();
        // The card runs A: writes 4..12 and 30..34.
        for at in (4..12).chain(30..34) {
            copy[at] = 0xa0;
        }
        // The title's CPU writes 8..10 (over A's bytes), 20 and 50, after
        // A's refresh: the next submission's preparing finds them against
        // the snapshot and puts them in, into the copy and the snapshot.
        for at in [8usize, 9, 20, 50] {
            title[at] = 0x77;
        }
        for (at, n) in changed_runs(&title, &snap) {
            copy[at..at + n].copy_from_slice(&title[at..at + n]);
            snap[at..at + n].copy_from_slice(&title[at..at + n]);
        }
        // The card starts B: it has written 32..36 so far, over A's 32..34.
        for at in 32..36 {
            copy[at] = 0xb0;
        }
        // A lands (B still on the card): its range is merged. The copy is
        // read once and not written.
        let seen = copy.clone();
        {
            let mut t = title[a.0..a.1].to_vec();
            assert!(merge_piece(&seen[a.0..a.1], &mut snap[a.0..a.1], &mut t));
            title[a.0..a.1].copy_from_slice(&t);
        }
        assert_eq!(copy, seen, "the merge stores nothing into the copy");
        // A's bytes are in title memory, except where the title wrote
        // after A's shaders did (8, 9: the title's); B's first bytes came
        // along; nothing of B's range beyond A's was touched.
        for at in (4..8).chain(10..12).chain(30..32) {
            assert_eq!(title[at], 0xa0, "A's byte at {at}");
        }
        assert_eq!((title[8], title[9], title[20], title[50]), (0x77, 0x77, 0x77, 0x77));
        for at in 32..36 {
            assert_eq!(title[at], 0xb0, "B's byte so far at {at}");
        }
        // The card finishes B: 36..44.
        for at in 36..44 {
            copy[at] = 0xb1;
        }
        // The title's CPU writes 40 after B's shader did: found against
        // the snapshot at the next preparing, which is before B lands.
        title[40] = 0x55;
        for (at, n) in changed_runs(&title[b.0..b.1], &snap[b.0..b.1]) {
            let at = at + b.0;
            copy[at..at + n].copy_from_slice(&title[at..at + n]);
            snap[at..at + n].copy_from_slice(&title[at..at + n]);
        }
        // B lands.
        let seen = copy.clone();
        {
            let mut t = title[b.0..b.1].to_vec();
            assert!(merge_piece(&seen[b.0..b.1], &mut snap[b.0..b.1], &mut t));
            title[b.0..b.1].copy_from_slice(&t);
        }
        // B's results are there, never replaced by A's older ones.
        for at in 32..36 {
            assert_eq!(title[at], 0xb0);
        }
        for at in (36..40).chain(41..44) {
            assert_eq!(title[at], 0xb1, "B's byte at {at}");
        }
        assert_eq!(title[40], 0x55, "the title wrote it last");
        // In the declared ranges the copy, the snapshot and title memory
        // now agree byte for byte: nothing is left to hand back, and
        // nothing was lost.
        assert_eq!(copy[a.0..b.1], title[a.0..b.1]);
        assert_eq!(snap[a.0..b.1], title[a.0..b.1]);
        // A third merge finds nothing.
        let mut t = title.clone();
        assert!(!merge_piece(&copy, &mut snap, &mut t));
    }

    /// A model of a copy in the card's memory under the relay: `card` is
    /// the card's side, `cpu` the CPU's side, `title` title memory. The
    /// title's changed bytes go into the CPU's side at once and up to the
    /// card with a later send; pieces fetched before that send must not
    /// take the card's older bytes there for something the card wrote.
    #[test]
    fn title_bytes_not_yet_on_the_card_are_not_taken_for_shader_writes() {
        const N: usize = 48;
        let base: Vec<u8> = (0..N as u32).map(|i| (i + 100) as u8).collect();
        let (mut card, mut cpu, mut title) = (base.clone(), base.clone(), base.clone());
        // Flight A's shaders write 10..14 on the card.
        for at in 10..14 {
            card[at] = 0xa0;
        }
        // The title's CPU writes 12 (over A's) and 30; the preparing of
        // the next submission puts both into the CPU's side and notes them
        // to go up (send 5). They are not on the card yet.
        title[12] = 0x77;
        title[30] = 0x78;
        let mut noted = Vec::new();
        for (at, n) in changed_runs(&title, &cpu) {
            cpu[at..at + n].copy_from_slice(&title[at..at + n]);
            noted.push((at, at + n, 5u64));
        }
        // A's pieces are fetched after send 4, before send 5: the fetch
        // holds A's bytes and the card's old bytes at 12 and 30.
        let fetched = card.clone();
        let fetched_after = 4u64;
        // Send 5 goes up behind it.
        for &(a, b, _) in &noted {
            card[a..b].copy_from_slice(&cpu[a..b]);
        }
        // The merge leaves out what went up after the fetch.
        let skip: Vec<(usize, usize)> = noted.iter().filter(|s| s.2 > fetched_after).map(|s| (s.0, s.1)).collect();
        let mut changed = false;
        for (a, b) in outside(0, N, skip) {
            let mut t = title[a..b].to_vec();
            changed |= merge_piece(&fetched[a..b], &mut cpu[a..b], &mut t);
            title[a..b].copy_from_slice(&t);
        }
        assert!(changed);
        // A's bytes arrived; the title's two writes stand, in title memory
        // and on both sides of the copy.
        for at in [10usize, 11, 13] {
            assert_eq!((title[at], cpu[at]), (0xa0, 0xa0));
        }
        assert_eq!((title[12], cpu[12], card[12]), (0x77, 0x77, 0x77));
        assert_eq!((title[30], cpu[30], card[30]), (0x78, 0x78, 0x78));
        assert_eq!(card, cpu);
        assert_eq!(card, title);
        // Without the leaving out, the card's old byte at 30 would have
        // been taken for a shader write and put over the title's.
        let mut wrong_title = title.clone();
        let mut wrong_cpu = cpu.clone();
        merge_piece(&fetched, &mut wrong_cpu, &mut wrong_title);
        assert_eq!(wrong_title[30], base[30]);
    }
}

/// Snapshot memory kept for reuse (already touched, so no page faults).
static POOL: Mutex<Vec<Vec<u8>>> = Mutex::new(Vec::new());

/// An empty buffer with room for `n` bytes, from the pool if it has one
/// of about that size: a small copy's snapshot took the 174 MB buffer kept
/// for the big heap's, which then got another, until eight of them were
/// reserved (1.4 GB in run 24).
fn pooled(n: usize) -> Vec<u8> {
    let mut pool = POOL.lock().unwrap_or_else(|e| e.into_inner());
    let most = n.saturating_mul(4).max(1 << 20);
    if snapshot_pool_sorted() {
        return take_sorted(&mut pool, n, most);
    }
    let fit = pool
        .iter()
        .enumerate()
        .filter(|(_, v)| v.capacity() >= n && v.capacity() <= most)
        .min_by_key(|(_, v)| v.capacity())
        .map(|(i, _)| i);
    let mut v = match fit {
        Some(i) => pool.swap_remove(i),
        None => Vec::with_capacity(n),
    };
    v.clear();
    v
}

victory_core::launch_var!("VICTORY_SNAPSHOT_POOL", "1024", "Snapshot buffers kept");

/// How many snapshot buffers are kept (`VICTORY_SNAPSHOT_POOL`; `8`: as
/// before).
///
/// A frame gives some 330 ranges of copies in the PC's memory to shaders, and
/// most are of copies of their own; with two or three frames in the air eight
/// buffers were the eight largest, and every other snapshot was memory fresh
/// from the kernel and given back to it: 11 % of the submitting thread in the
/// opening (profile cpu-1: `NtAllocateVirtualMemory` under
/// [`Shadow::writing`]), and the page faults of filling it.
fn snapshots_kept() -> usize {
    static MOST: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *MOST.get_or_init(|| std::env::var("VICTORY_SNAPSHOT_POOL").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(1024))
}

/// Returns a snapshot buffer to the pool: at most [`snapshots_kept`] kept,
/// the largest, and of those the largest one and the next ones up to `KEPT`
/// bytes in all.
fn give_back(v: Vec<u8>) {
    let mut pool = POOL.lock().unwrap_or_else(|e| e.into_inner());
    if snapshot_pool_sorted() {
        // The pool stays sorted, largest first: in at the place of its size
        // (after those as large, where the stable sort put it).
        let at = pool.partition_point(|b| b.capacity() >= v.capacity());
        pool.insert(at, v);
    } else {
        pool.push(v);
        pool.sort_by_key(|v| std::cmp::Reverse(v.capacity()));
    }
    let gone = trim_pool(&mut pool);
    // (Given back to the kernel without the lock: milliseconds.)
    drop(pool);
    drop(gone);
}

/// `VICTORY_SNAPSHOT_SORTED` (on unless `0`): the snapshot pool is kept
/// sorted, largest first, so a buffer is taken and given back by a binary
/// search instead of a scan and a sort of up to [`snapshots_kept`] (1,024)
/// buffers under its lock; and a fresh buffer that cannot be reserved frees
/// the idle pool (none of it fits) for one last try instead of ending the
/// process (Marvisak/VIctory #3384, with #2153's out-of-memory retry). Same
/// buffers taken and kept as before. `0`: the scan and the sort.
fn snapshot_pool_sorted() -> bool {
    {
        // Read once, never flipped while the title runs (not `toggled!`, which
        // `VICTORY_AB` flips): the two ways keep different state.
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var_os("VICTORY_SNAPSHOT_SORTED").is_none_or(|v| v != "0"))
    }
}

/// [`pooled`] on the sorted pool: the smallest buffer with room for `n`, if
/// it is at most `most`; else fresh memory.
fn take_sorted(pool: &mut Vec<Vec<u8>>, n: usize, most: usize) -> Vec<u8> {
    let cut = pool.partition_point(|v| v.capacity() >= n);
    if let Some(at) = cut.checked_sub(1)
        && pool[at].capacity() <= most
    {
        let mut v = pool.remove(at);
        v.clear();
        return v;
    }
    let mut v = Vec::new();
    if v.try_reserve_exact(n).is_err() {
        if !pool.is_empty() {
            tracing::warn!(bytes = n, "snapshot allocation failed; freeing the idle pool");
            pool.clear();
        }
        v.reserve_exact(n);
    }
    v
}

/// What [`give_back`] keeps of the pool (sorted, largest first): at most
/// [`snapshots_kept`], the largest one and the next ones up to 512 MiB in
/// all; returns the rest.
fn trim_pool(pool: &mut Vec<Vec<u8>>) -> Vec<Vec<u8>> {
    const KEPT: usize = 512 << 20;
    let (mut kept, mut total) = (0, 0usize);
    for v in pool.iter().take(snapshots_kept()) {
        total = total.saturating_add(v.capacity());
        if kept > 0 && total > KEPT {
            break;
        }
        kept += 1;
    }
    pool.split_off(kept)
}

#[cfg(test)]
mod snapshot_pool_tests {
    use super::*;

    /// UP #3384: the sorted pool takes the smallest fit, stays sorted, and
    /// gives back to the same order; as the scan and sort did.
    #[test]
    fn the_snapshot_pool_preserves_best_fit_and_order() {
        let mut pool: Vec<Vec<u8>> = Vec::new();
        for i in 0..64 {
            let mut buffer = Vec::with_capacity(4096 + i * 1024);
            buffer.push(1);
            let at = pool.partition_point(|b| b.capacity() >= buffer.capacity());
            pool.insert(at, buffer);
        }
        let capacities = |pool: &Vec<Vec<u8>>| pool.iter().map(Vec::capacity).collect::<Vec<_>>();
        let before = capacities(&pool);
        assert_eq!(before.len(), 64);
        assert!(before.windows(2).all(|w| w[0] >= w[1]));
        let smallest_fit = before.iter().copied().filter(|&n| n >= 8192).min().unwrap();
        let buffer = take_sorted(&mut pool, 8192, usize::MAX);
        assert_eq!(buffer.capacity(), smallest_fit);
        assert!(buffer.is_empty());
        let after = capacities(&pool);
        assert_eq!(after.len(), 63);
        assert!(after.windows(2).all(|w| w[0] >= w[1]));
        let at = pool.partition_point(|b| b.capacity() >= buffer.capacity());
        pool.insert(at, buffer);
        assert_eq!(capacities(&pool), before);
        // Larger than any: fresh, the pool untouched.
        let fresh = take_sorted(&mut pool, before[0] + 1, usize::MAX);
        assert!(fresh.capacity() > before[0] && fresh.is_empty());
        assert_eq!(capacities(&pool), before);
        // Our cap: a fit more than `most` is not taken (as the scan's filter).
        let fresh = take_sorted(&mut pool, 100, 1000);
        assert!(fresh.capacity() >= 100 && fresh.capacity() < 4096);
        assert_eq!(capacities(&pool), before);
    }
}

const NOT_WATCHED: u8 = 2;
/// Watched, not by the kernel but by the guards, when last asked about.
const GUARDED: u8 = 3;

// Fixed-size equality compiles to two SIMD comparisons on Windows x64.
// Only the first or last unequal chunk needs a byte-wise search.
const DIFF_CHUNK: usize = 32;

/// Where `a` and `b` first differ within their common length.
fn first_difference(a: &[u8], b: &[u8]) -> Option<usize> {
    let len = a.len().min(b.len());
    let (a_chunks, a_tail) = a[..len].as_chunks::<DIFF_CHUNK>();
    let (b_chunks, b_tail) = b[..len].as_chunks::<DIFF_CHUNK>();
    let (offset, a, b) = match a_chunks.iter().zip(b_chunks).position(|(x, y)| x != y) {
        Some(i) => (i * DIFF_CHUNK, &a_chunks[i][..], &b_chunks[i][..]),
        None => (len - a_tail.len(), a_tail, b_tail),
    };
    a.iter().zip(b).position(|(x, y)| x != y).map(|i| offset + i)
}

/// Where `a` and `b` last differ within their common length.
fn last_difference(a: &[u8], b: &[u8]) -> Option<usize> {
    let len = a.len().min(b.len());
    let (a_chunks, a_tail) = a[..len].as_chunks::<DIFF_CHUNK>();
    let (b_chunks, b_tail) = b[..len].as_chunks::<DIFF_CHUNK>();
    if let Some(i) = a_tail.iter().zip(b_tail).rposition(|(x, y)| x != y) {
        return Some(len - a_tail.len() + i);
    }
    let chunk = a_chunks.iter().zip(b_chunks).rposition(|(x, y)| x != y)?;
    a_chunks[chunk]
        .iter()
        .zip(&b_chunks[chunk])
        .rposition(|(x, y)| x != y)
        .map(|i| chunk * DIFF_CHUNK + i)
}

#[cfg(test)]
mod difference_tests {
    use super::{PIECE, Shadow, first_difference, last_difference};

    #[test]
    fn parallel_compare_includes_the_first_partial_piece() {
        const LEN: usize = 48 << 20;
        const START: u64 = 0x0012_3456_8000;
        let before = vec![0u8; LEN];
        let mut data = before.clone();
        let changed = [0, PIECE - 1, 3 << 20, 20 << 20, 40 << 20, LEN - 1];
        for at in changed {
            data[at] = 1;
        }

        // The compare reads the copy directly, so it needs no D3D12 device.
        let shadow = Shadow::unbacked(START, data.as_mut_ptr(), LEN as u64, false);
        let found = shadow.differing(0, LEN, &before);
        for at in changed {
            assert!(
                found.iter().any(|&(start, len)| (start..start + len).contains(&at)),
                "missed change at {at:#x}"
            );
        }
        for (start, len) in found {
            assert!(changed.iter().any(|at| (start..start + len).contains(at)));
            let end = start + len;
            assert!(end == LEN || (START as usize + end).is_multiple_of(PIECE));
        }
    }

    /// The chunk searches agree with a byte-wise scan across chunk boundaries.
    #[test]
    fn differences_are_found_as_byte_by_byte() {
        let base: Vec<u8> = (0..98u32).map(|i| (i * 7 + 3) as u8).collect();
        for len in [0, 1, 31, 32, 33, 63, 64, 65, 97] {
            let a = &base[1..1 + len];
            let same = a.to_vec();
            assert_eq!(first_difference(&same, a), None);
            assert_eq!(last_difference(&same, a), None);
            for at in 0..len {
                for other in at..len {
                    let mut b = a.to_vec();
                    b[at] ^= 0x80;
                    b[other] ^= 0x01;
                    let first = a.iter().zip(&b).position(|(x, y)| x != y);
                    let last = a.iter().zip(&b).rposition(|(x, y)| x != y);
                    assert_eq!(first_difference(a, &b), first, "{len} {at} {other}");
                    assert_eq!(last_difference(a, &b), last, "{len} {at} {other}");
                }
            }
        }
    }

    #[test]
    fn differences_ignore_bytes_past_the_shorter_slice() {
        let a = [0; 65];
        let mut b = [0; 67];
        b[65] = 1;
        assert_eq!(first_difference(&a, &b), None);
        assert_eq!(last_difference(&b, &a), None);
        b[32] = 1;
        b[64] = 1;
        assert_eq!(first_difference(&b, &a), Some(32));
        assert_eq!(last_difference(&a, &b), Some(64));
    }
}

/// The unit shader writes are looked for and put back in.
const PIECE: usize = 64 << 10;

/// How long a copy stays in `VICTORY_FLIGHT_CAPTURE`'s class after what put
/// it there ([`Shadow::capture_mark`]).
pub(crate) const CAPTURE_HOLD_MS: u64 = 1000;

/// Calls `f` with `[from, to)` cut at multiples of [`PIECE`].
fn for_pieces_of(from: usize, to: usize, mut f: impl FnMut(usize, usize)) {
    let mut at = from;
    while at < to {
        let next = ((at / PIECE + 1) * PIECE).min(to);
        f(at, next);
        at = next;
    }
}

/// Copies `len` bytes, on several threads if they are many: a snapshot of
/// the world's big heap is 100-170 MB per submission, 2-4 GB a frame, and
/// one thread copies some 8 GB/s.
///
/// # Safety
/// Both ranges are valid for `len` bytes and do not overlap.
unsafe fn copy_wide(src: *const u8, dst: *mut u8, len: usize) {
    const PER_THREAD: usize = 16 << 20;
    let threads = (len / PER_THREAD).clamp(1, 6);
    if threads == 1 {
        // SAFETY: the caller's.
        unsafe { std::ptr::copy_nonoverlapping(src, dst, len) };
        return;
    }
    let (src, dst, each) = (src as usize, dst as usize, len.div_ceil(threads));
    std::thread::scope(|s| {
        for i in 0..threads {
            let at = (i * each).min(len);
            let n = each.min(len - at);
            s.spawn(move || {
                // SAFETY: a part of the caller's ranges.
                unsafe { std::ptr::copy_nonoverlapping((src + at) as *const u8, (dst + at) as *mut u8, n) };
            });
        }
    });
}

victory_core::launch_var!("VICTORY_WIDE_BACK", "1", "A submission's snapshots taken together just before it goes to the card, and its compares run together after it, on a few kept threads (0: off)");

/// Whether the snapshots of a submission's shader-written ranges, and the
/// compare that finds what the shaders wrote, run on several threads
/// across ranges (`VICTORY_WIDE_BACK=1`; off by default).
///
/// Both ran range by range on the submitting thread, a range on several
/// threads only if it was 16 MiB or more. The ranges left on the CPU's side
/// since the big buffers went to the card are small and many: in run 86,
/// 7,024 declared ranges a frame, 375 MB of them compared after the card
/// ran in 563 pieces of work, none of 16 MiB: 51 ms a frame of snapshots
/// and 35 ms of comparing, one thread, bound by one core's memory speed.
///
/// With the switch a submission's snapshots are noted as it is prepared
/// and taken together when its refreshes are done, just before it goes to
/// the card ([`take_snapshots`]), and the compares of everything declared
/// run together after the card ([`find_all`]), both cut into pieces of
/// work of about 1 MiB for a few threads that are kept ([`wide`]). The
/// bytes taken and the bytes compared are the same ones: a range's bytes
/// cannot change between the moment it is declared and the end of the
/// preparing (a declared range is left alone by every refresh, the title's
/// own copies write title memory and not the copy, and the card runs the
/// lists only afterwards).
pub(crate) fn wide_back() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    // On by default; `VICTORY_WIDE_BACK=0` turns it off.
    *ON.get_or_init(|| std::env::var_os("VICTORY_WIDE_BACK").is_none_or(|v| v != "0"))
}

type Job = Box<dyn FnOnce() + Send>;

/// Threads kept for [`wide`]: what they are to do, and the word that there
/// is something.
struct Workers {
    jobs: Mutex<std::collections::VecDeque<Job>>,
    more: std::sync::Condvar,
    /// How many jobs there are, for [`spin`].
    there: std::sync::atomic::AtomicUsize,
}

/// Waits awake until `there` says so, `VICTORY_WIDE_SPIN` microseconds at
/// most (0, the default: not at all): asleep, a thread is woken in 50 us and
/// more, 95 times a frame.
fn spin(there: impl Fn() -> bool) {
    static MOST: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    let most = *MOST.get_or_init(|| std::env::var("VICTORY_WIDE_SPIN").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(0));
    spin_for(most, there);
}

/// Wait awake briefly for the submitter's helpers (trustno1 #125).
pub(crate) fn spin_for(most: u64, there: impl Fn() -> bool) {
    if most == 0 {
        return;
    }
    let began = std::time::Instant::now();
    while !there() && (began.elapsed().as_micros() as u64) < most {
        for _ in 0..16 {
            std::hint::spin_loop();
        }
    }
}

victory_core::launch_var!("VICTORY_WAIT_SPIN", "0", "Microseconds a thread that spread work over helpers waits awake for the last of it, at most 2000");

/// `VICTORY_WAIT_SPIN=<microseconds>` (0, the default: not at all): how long
/// the thread that spread work over helpers ([`wide`], `crate::land`'s
/// pools) waits awake for the last of it before it sleeps.
///
/// Why: that thread is the one a frame waits for (the submitting thread, 50
/// to 54 ms of a 57 ms frame in session 2026-11-28 00:45). It does its own
/// share, and then sleeps until a helper is done with its last piece, which
/// is microseconds away more often than not; woken, it is not running for 50
/// us and more (2 to 4 ms a frame of "woken, not running yet" on the frame's
/// chain, timeline of 2026-11-27). `VICTORY_WIDE_SPIN` keeps the helpers awake
/// too, after every job, on cores the title's threads want; this is the one
/// waiting thread, for a bounded time, and only while helpers are at work.
pub(crate) fn wait_spin() -> u64 {
    static MOST: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *MOST.get_or_init(|| {
        let most = std::env::var("VICTORY_WAIT_SPIN").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(0u64).min(2000);
        if most > 0 {
            tracing::info!(
                micros = most,
                "the thread that spreads work over helpers waits awake for the last of it (VICTORY_WAIT_SPIN)"
            );
        }
        most
    })
}

/// How many threads are kept for [`wide`] (`PR #139`: `VICTORY_WIDE_THREADS=1..16`,
/// defaulting up to 8 on 16-core/32-thread CPUs).
fn parse_wide_threads(raw: Option<&str>, available: usize) -> usize {
    if let Some(n) = raw.and_then(|v| v.trim().parse::<usize>().ok()).filter(|&n| n > 0) {
        return n.clamp(1, 16);
    }
    (available / 4).clamp(2, 8)
}

victory_core::launch_var!("VICTORY_WIDE_THREADS", "", "Kept helper threads for wide work (unset: by the CPU)");

fn wide_threads() -> usize {
    static THREADS: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *THREADS.get_or_init(|| {
        let available = std::thread::available_parallelism().map_or(16, |n| n.get());
        let raw = std::env::var("VICTORY_WIDE_THREADS").ok();
        parse_wide_threads(raw.as_deref(), available)
    })
}

fn workers() -> &'static Workers {
    static WORKERS: std::sync::OnceLock<Workers> = std::sync::OnceLock::new();
    static STARTED: std::sync::Once = std::sync::Once::new();
    let workers = WORKERS.get_or_init(|| Workers {
        jobs: Mutex::new(std::collections::VecDeque::new()),
        more: std::sync::Condvar::new(),
        there: std::sync::atomic::AtomicUsize::new(0),
    });
    STARTED.call_once(|| {
        for i in 0..wide_threads() {
            let _ = std::thread::Builder::new().name(format!("victory-wide-{i}")).spawn(move || {
                crate::cores::keep_helper_on_fast_cores("victory-wide");
                let workers = WORKERS.get().expect("made above");
                loop {
                    let job = {
                        // A little while awake first: the next work comes
                        // within microseconds more often than not.
                        spin(|| workers.there.load(Ordering::Acquire) > 0);
                        let mut jobs = workers.jobs.lock().unwrap_or_else(|e| e.into_inner());
                        loop {
                            if let Some(job) = jobs.pop_front() {
                                workers.there.fetch_sub(1, Ordering::AcqRel);
                                break job;
                            }
                            jobs = workers.more.wait(jobs).unwrap_or_else(|e| e.into_inner());
                        }
                    };
                    let _working = crate::timeline::span("a job for another thread");
                    job();
                }
            });
        }
    });
    workers
}

/// Runs `jobs` on the kept threads and on this one, and returns when all
/// of them are done. The jobs copy and compare memory; they do not panic.
fn wide(jobs: Vec<Job>) {
    wide_with(jobs, None);
}

/// [`wide`]; with `wake` (`crate::perf::CHEAP_PREP`'s passes) only that
/// many kept threads are woken, not all of them, and the nanoseconds this
/// thread waited for the others after the jobs were all taken come back (0
/// without).
fn wide_with(jobs: Vec<Job>, wake: Option<usize>) -> u64 {
    if jobs.len() < 2 {
        crate::prepsplit::fan_inline();
        for job in jobs {
            job();
        }
        return 0;
    }
    // `prep_split`: a spread of the submitting thread's preparing, timed
    // from handing out to the last done, and each job where it runs.
    let fan = crate::prepsplit::fan_begin();
    let timed = fan.is_some();
    let count = jobs.len();
    // `VICTORY_GUARD_SUBMIT_WAIT`: jobs of a submission are marked as such on
    // the threads that run them.
    let jobs: Vec<Job> = if crate::watch::submitwait::in_submission() {
        jobs.into_iter()
            .map(|job| {
                Box::new(move || {
                    let _helping = crate::watch::submitwait::helping();
                    job()
                }) as Job
            })
            .collect()
    } else {
        jobs
    };
    struct Done {
        remaining: AtomicUsize,
        wait: (Mutex<()>, std::sync::Condvar),
    }
    let workers = workers();
    let _wide = crate::timeline::span("work spread over threads");
    let done = Arc::new(Done {
        remaining: AtomicUsize::new(jobs.len()),
        wait: (Mutex::new(()), std::sync::Condvar::new()),
    });
    {
        let mut queue = workers.jobs.lock().unwrap_or_else(|e| e.into_inner());
        for job in jobs {
            let done = done.clone();
            workers.there.fetch_add(1, Ordering::AcqRel);
            queue.push_back(Box::new(move || {
                let begun = crate::prepsplit::job_begin(timed);
                job();
                crate::prepsplit::job_end(begun);
                if done.remaining.fetch_sub(1, Ordering::AcqRel) == 1 {
                    let _guard = done.wait.0.lock().unwrap_or_else(|e| e.into_inner());
                    done.wait.1.notify_all();
                }
            }));
        }
    }
    match wake {
        None => workers.more.notify_all(),
        // (A helper not woken that is free takes what is left all the same,
        // and so does this thread, below.)
        Some(n) => (0..n).for_each(|_| workers.more.notify_one()),
    }
    loop {
        let job = workers.jobs.lock().unwrap_or_else(|e| e.into_inner()).pop_front();
        match job {
            Some(job) => {
                workers.there.fetch_sub(1, Ordering::AcqRel);
                job()
            }
            None => break,
        }
    }
    let since = wake.map(|_| std::time::Instant::now());
    let waiting = || done.remaining.load(Ordering::Acquire) == 0;
    spin_for(wait_spin(), waiting);
    spin(waiting);
    if done.remaining.load(Ordering::Acquire) > 0 {
        let mut guard = done.wait.0.lock().unwrap_or_else(|e| e.into_inner());
        while done.remaining.load(Ordering::Acquire) > 0 {
            guard = done.wait.1.wait(guard).unwrap_or_else(|e| e.into_inner());
        }
    }
    let waited = since.map_or(0, |since| since.elapsed().as_nanos() as u64);
    crate::prepsplit::fan_end(fan, count);
    waited
}

/// [`wide`], for the host's own work on host copies (a submission's
/// refreshes, the merge of what shaders wrote to card copies).
pub(crate) fn wide_run(jobs: Vec<Box<dyn FnOnce() + Send>>) {
    wide(jobs);
}

/// Calls `work` with every number under `n`, on the kept threads and on
/// this one, the next number to whichever is free: for thousands of small
/// pieces of work, where a job each ([`wide`]) is mostly the jobs' queue.
pub(crate) fn wide_each(n: usize, work: impl Fn(usize) + Send + Sync + 'static) {
    if n == 0 {
        return;
    }
    // Vice-Tay#396: fewer than two pieces need no hand-off to the workers.
    if n == 1 && crate::perf::WIDE_EACH_INLINE.on() {
        crate::prepsplit::fan_inline();
        work(0);
        return;
    }
    let next = Arc::new(AtomicUsize::new(0));
    let work = Arc::new(work);
    let max_threads = wide_threads() + 1;
    let chunk = if n > max_threads * 4 { (n / (max_threads * 4)).clamp(1, 32) } else { 1 };
    let threads = max_threads.min(n.div_ceil(chunk));
    let jobs = (0..threads)
        .map(|_| {
            let (next, work) = (next.clone(), work.clone());
            Box::new(move || {
                loop {
                    let start = next.fetch_add(chunk, Ordering::Relaxed);
                    if start >= n {
                        break;
                    }
                    let end = (start + chunk).min(n);
                    for i in start..end {
                        work(i);
                    }
                }
            }) as Job
        })
        .collect();
    wide(jobs);
}

victory_core::launch_var!("VICTORY_WIDE_CHUNK", "1", "Refreshes of copies handed to the kept threads this many at a time, 1 to 256");

// Refresh scheduling from trustno1 #126.
/// `VICTORY_WIDE_CHUNK=<n>` (1, the default: as before): a submission's
/// refreshes of copies go to the kept threads `n` at a time, and a thread is
/// woken for every `n` of them ([`wide_each_from`]).
///
/// Why: 9,584 refreshes a frame in 38 flushes, 8,438 of them known to copy
/// nothing and 9,086 of them told so on the threads (session 2026-11-28
/// 00:45): each took its number from one counter all the threads share, and
/// a flush of a few small ones woke as many threads as it had pieces.
pub(crate) fn wide_chunk() -> usize {
    static CHUNK: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *CHUNK.get_or_init(|| {
        let chunk =
            std::env::var("VICTORY_WIDE_CHUNK").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(1usize).clamp(1, 256);
        if chunk > 1 {
            tracing::info!(chunk, "refreshes of copies go to the kept threads several at a time (VICTORY_WIDE_CHUNK)");
        }
        chunk
    })
}

/// [`wide_each`] for many small pieces behind a few long ones: the numbers
/// under `single` go one at a time (the long pieces: each may be a thread's
/// whole share), the others `chunk` at a time, and no more threads take part
/// than there are such shares. With `chunk` 1 it is [`wide_each`].
pub(crate) fn wide_each_from(n: usize, single: usize, chunk: usize, work: impl Fn(usize) + Send + Sync + 'static) {
    let (single, chunk) = (single.min(n), chunk.max(1));
    if chunk == 1 {
        return wide_each(n, work);
    }
    let threads = (wide_threads() + 1).min(shares(n, single, chunk));
    if threads < 2 {
        crate::prepsplit::fan_inline();
        (0..n).for_each(work);
        return;
    }
    let next = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let work = Arc::new(work);
    let jobs = (0..threads)
        .map(|_| {
            let (next, work) = (next.clone(), work.clone());
            Box::new(move || {
                while let Some((from, to)) = claim(&next, n, single, chunk) {
                    (from..to).for_each(|i| work(i));
                }
            }) as Job
        })
        .collect();
    wide(jobs);
}

/// How many shares [`claim`] cuts `n` numbers into.
fn shares(n: usize, single: usize, chunk: usize) -> usize {
    let single = single.min(n);
    single + (n - single).div_ceil(chunk.max(1))
}

/// The next numbers under `n` for one thread, counted on in `next`: one while
/// they are under `single`, then up to `chunk`. `None`: all are taken.
fn claim(next: &std::sync::atomic::AtomicUsize, n: usize, single: usize, chunk: usize) -> Option<(usize, usize)> {
    let mut from = next.load(Ordering::Relaxed);
    loop {
        if from >= n {
            return None;
        }
        let to = if from < single { from + 1 } else { (from + chunk).min(n) };
        match next.compare_exchange_weak(from, to, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return Some((from, to)),
            Err(now) => from = now,
        }
    }
}

/// Where a pass of [`wide_each_at`] or [`wide_each_from_at`] comes from:
/// each place learns its own cost of an item ([`crate::perf::CHEAP_PREP`]).
/// Places whose items are 32 copies, not one, are places of their own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Fanout {
    /// A submission's refreshes in front of its steps (and its textures).
    Front = 0,
    /// The same, 32 copies an item.
    FrontChunked = 1,
    /// The copies a submission's shaders write, before its steps.
    Ahead = 2,
    /// Fills of upload memory, 64 an item.
    Fills = 3,
    /// Textures due.
    Textures = 4,
    /// A flush of refreshes, one copy an item.
    Flush = 5,
    /// The same, 32 copies an item.
    FlushChunked = 6,
}

/// How many [`Fanout`] places there are.
const FANOUT_PLACES: usize = 7;

/// Of each [`Fanout`] place: nanoseconds of work an item, learnt from its
/// passes while [`crate::perf::CHEAP_PREP`] is on ([`learn`]); 0 until one
/// was measured.
static PER_ITEM_NS: [AtomicU64; FANOUT_PLACES] = [const { AtomicU64::new(0) }; FANOUT_PLACES];

/// Since the last frame line, with [`crate::perf::CHEAP_PREP`]: passes
/// spread over helpers, passes that would have been and were done on the
/// calling thread alone, helpers woken, and nanoseconds the calling thread
/// waited for helpers after the last piece was taken.
static FANOUT: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

/// What a woken helper takes before it runs, in nanoseconds: 50 us and
/// more (timeline of 2026-11-27; dyshay's profile in #3905).
const WAKE_NS: u64 = 50_000;

/// Helpers worth waking for `est_ns` of work cut into `jobs` shares, with
/// `threads` kept: with `h` woken a pass of `E` ends at about
/// `(E + h * WAKE) / (h + 1)`, which a helper shortens while that stays above
/// `2 * WAKE`, so `E / WAKE - 2` of them, none under three wakes of work,
/// never more than the shares beyond this thread's or the helpers kept.
/// After dyshay's fork, commit fb8b0cc9f7 (`helpers_for`).
fn helpers_for(est_ns: u64, jobs: usize, threads: usize) -> usize {
    usize::try_from((est_ns / WAKE_NS).saturating_sub(2)).unwrap_or(usize::MAX).min(jobs.saturating_sub(1)).min(threads)
}

/// A pass of `items` items at `place` took `ns` of work in all (the
/// threads' sum, not the time it took): the place's cost of an item moves
/// half the way up to a dearer one and an eighth of the way down to a
/// cheaper one, so that a pass misjudged small is not done alone again.
fn learn(place: Fanout, ns: u64, items: usize) {
    let per = (ns / items.max(1) as u64).max(1);
    let cell = &PER_ITEM_NS[place as usize];
    let was = cell.load(Ordering::Relaxed);
    let now = if was == 0 {
        per
    } else if per > was {
        was + (per - was) / 2
    } else {
        was - (was - per) / 8
    };
    cell.store(now.max(1), Ordering::Relaxed);
}

/// [`FANOUT`], taken: passes spread, passes done alone, helpers woken,
/// nanoseconds waited for helpers.
pub(crate) fn fanout_take() -> [u64; 4] {
    FANOUT.each_ref().map(|c| c.swap(0, Ordering::Relaxed))
}

/// [`wide_each`] at `place`. With [`crate::perf::CHEAP_PREP`] the pass is
/// sized by what its work is measured to cost ([`wide_tuned`]); without,
/// it is [`wide_each`], as before.
pub(crate) fn wide_each_at(place: Fanout, n: usize, work: impl Fn(usize) + Send + Sync + 'static) {
    if !crate::perf::CHEAP_PREP.on() {
        return wide_each(n, work);
    }
    if n == 0 {
        return;
    }
    // The shares as `wide_each` cuts them.
    let max_threads = wide_threads() + 1;
    let chunk = if n > max_threads * 4 { (n / (max_threads * 4)).clamp(1, 32) } else { 1 };
    wide_tuned(place, n, 0, chunk, work);
}

/// [`wide_each_from`] at `place`, as [`wide_each_at`] is [`wide_each`].
pub(crate) fn wide_each_from_at(
    place: Fanout,
    n: usize,
    single: usize,
    chunk: usize,
    work: impl Fn(usize) + Send + Sync + 'static,
) {
    if !crate::perf::CHEAP_PREP.on() {
        return wide_each_from(n, single, chunk, work);
    }
    let (single, chunk) = (single.min(n), chunk.max(1));
    if chunk == 1 {
        return wide_each_at(place, n, work);
    }
    if n == 0 {
        return;
    }
    wide_tuned(place, n, single, chunk, work);
}

/// [`crate::perf::CHEAP_PREP`]'s pass: every number under `n` once, cut
/// as [`claim`] cuts them (`single` one at a time, then `chunk`), the next
/// share to whichever thread is free, as before. What is new is how many
/// threads take part: the pass's work is estimated from the place's cost of
/// an item ([`learn`]); under three wakes of a helper ([`helpers_for`]) it
/// is done here, nothing woken and nothing waited for; above, only the
/// helpers that pay are woken. A place whose cost is not known yet is
/// spread over as many threads as before. Every pass is measured.
///
/// Why (#3905, a static scene): the submitting thread did 3.0 ms a
/// frame of the passes' work itself, waited 2.1 ms for helpers that did 2.6
/// ms between eight of them, and spent 0.6 ms waking them: 4.7 ms of work
/// took 6.6 ms of the frame's one critical thread.
fn wide_tuned(place: Fanout, n: usize, single: usize, chunk: usize, work: impl Fn(usize) + Send + Sync + 'static) {
    let threads = wide_threads();
    // The threads the pass had before (this one counted).
    let before = (threads + 1).min(shares(n, single, chunk));
    let per = PER_ITEM_NS[place as usize].load(Ordering::Relaxed);
    let wake = if per == 0 {
        before.saturating_sub(1)
    } else {
        helpers_for(per.saturating_mul(n as u64), before, threads)
    };
    if wake == 0 {
        let began = std::time::Instant::now();
        (0..n).for_each(&work);
        learn(place, began.elapsed().as_nanos() as u64, n);
        if before >= 2 {
            FANOUT[1].fetch_add(1, Ordering::Relaxed);
        }
        return;
    }
    let next = Arc::new(AtomicUsize::new(0));
    let spent = Arc::new(AtomicU64::new(0));
    let work = Arc::new(work);
    let jobs: Vec<Job> = (0..=wake)
        .map(|_| {
            let (next, spent, work) = (next.clone(), spent.clone(), work.clone());
            Box::new(move || {
                let began = std::time::Instant::now();
                while let Some((from, to)) = claim(&next, n, single, chunk) {
                    (from..to).for_each(|i| work(i));
                }
                spent.fetch_add(began.elapsed().as_nanos() as u64, Ordering::Relaxed);
            }) as Job
        })
        .collect();
    // (Every job is done, and its time added, before this returns.)
    let waited = wide_with(jobs, Some(wake));
    learn(place, spent.load(Ordering::Acquire), n);
    FANOUT[0].fetch_add(1, Ordering::Relaxed);
    FANOUT[2].fetch_add(wake as u64, Ordering::Relaxed);
    FANOUT[3].fetch_add(waited, Ordering::Relaxed);
}

/// About this many bytes to a piece of work for [`wide`].
const WIDE_JOB: usize = 1 << 20;

/// With [`wide_back`]: the snapshots noted while a submission is prepared
/// (from, to, bytes), taken by [`take_snapshots`].
static SNAPS: Mutex<Vec<(usize, usize, usize)>> = Mutex::new(Vec::new());

/// With [`wide_back`], when a submission's refreshes are done and before
/// its lists go to the card: takes the snapshots [`Shadow::writing`] noted.
/// Nothing to do without the switch.
pub(crate) fn take_snapshots() {
    let snaps = std::mem::take(&mut *SNAPS.lock().unwrap_or_else(|e| e.into_inner()));
    if snaps.is_empty() {
        return;
    }
    wide(copy_jobs(snaps));
}

/// `copies` (from, to, bytes) as pieces of work of about [`WIDE_JOB`]
/// bytes each: long ones cut, short ones together.
fn copy_jobs(copies: Vec<(usize, usize, usize)>) -> Vec<Job> {
    copy_jobs_of(copies, WIDE_JOB)
}

/// [`copy_jobs`] with `job` bytes to a piece of work.
fn copy_jobs_of(copies: Vec<(usize, usize, usize)>, job: usize) -> Vec<Job> {
    let mut jobs: Vec<Job> = Vec::new();
    let mut group: Vec<(usize, usize, usize)> = Vec::new();
    let mut bytes = 0;
    let flush = |group: &mut Vec<(usize, usize, usize)>, jobs: &mut Vec<Job>| {
        let group = std::mem::take(group);
        if !group.is_empty() {
            jobs.push(Box::new(move || {
                for (src, dst, len) in group {
                    // SAFETY: the caller's ranges: a host copy's mapping and
                    // its snapshot, which do not overlap.
                    unsafe { std::ptr::copy_nonoverlapping(src as *const u8, dst as *mut u8, len) };
                }
            }));
        }
    };
    for (src, dst, len) in copies {
        let mut at = 0;
        while at < len {
            let n = (job - bytes).min(len - at);
            group.push((src + at, dst + at, n));
            at += n;
            bytes += n;
            if bytes >= job {
                flush(&mut group, &mut jobs);
                bytes = 0;
            }
        }
    }
    flush(&mut group, &mut jobs);
    jobs
}

/// With [`wide_back`]: for each of `work` (a copy not in the card's memory
/// and a range `[address, end)` its shaders may have written, declared and
/// not yet done), the 64 KiB pieces that differ from the snapshot, as
/// [`Shadow::copy_back_with`] takes them; found on several threads.
pub(crate) fn find_all(work: &[(Arc<Shadow>, usize, usize)]) -> Vec<Vec<(usize, usize)>> {
    let scans = work
        .iter()
        .map(|(shadow, address, end)| {
            let (from, to) = shadow.inside(*address, end.saturating_sub(*address));
            // The snapshot's memory stays until the range is done with
            // (`copy_back_done`), which comes after this.
            match shadow.before.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
                Some(before) => (shadow.data as usize, before.as_ptr() as usize, shadow.start as usize, from, to),
                None => (0, 0, 0, 0, 0),
            }
        })
        .collect();
    find_pieces(scans)
}

victory_core::launch_var!("VICTORY_CPU2_DIFFER", "1", "Pieces compared with the wide compare (0: the slice compare)");

/// Whether [`find_pieces`] compares a piece with [`crate::safecopy::differ`]
/// (on unless `VICTORY_CPU2_DIFFER=0`; AVZ PR #376 measured a 64 KiB equal
/// piece 1.6 times faster than the slice compare). The same answer: whether
/// any byte differs.
fn avx2_differ() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("VICTORY_CPU2_DIFFER").map_or(true, |v| v.trim() != "0"))
}

/// For each of `scans` (where a copy's bytes are, where its snapshot's
/// are, the title address the copy starts at, offsets from and to): the
/// 64 KiB pieces (cut at multiples of 64 KiB of title memory, as
/// [`Shadow::differing`] cuts them) of `[from, to)` whose bytes differ, as
/// (offset, bytes) in order. On several threads ([`wide`]), in pieces of
/// work of about [`WIDE_JOB`] bytes that hold whole pieces.
fn find_pieces(scans: Vec<(usize, usize, usize, usize, usize)>) -> Vec<Vec<(usize, usize)>> {
    // What a job finds: (which scan, its place among that scan's jobs, the
    // pieces).
    type Found = Vec<(usize, usize, Vec<(usize, usize)>)>;
    // A job's part of a scan: the scan, then which and place.
    type Part = (usize, usize, usize, usize, usize, usize, usize);
    let found: Arc<Mutex<Found>> = Arc::default();
    let mut jobs: Vec<Job> = Vec::new();
    let mut group: Vec<Part> = Vec::new();
    let mut bytes = 0;
    let flush = |group: &mut Vec<Part>, jobs: &mut Vec<Job>| {
        let group = std::mem::take(group);
        if group.is_empty() {
            return;
        }
        let found = found.clone();
        jobs.push(Box::new(move || {
            let mut mine: Found = Vec::with_capacity(group.len());
            for (data, before, start, from, to, which, place) in group {
                let mut pieces = Vec::new();
                let mut at = from;
                while at < to {
                    let n = (PIECE - (start + at) % PIECE).min(to - at);
                    // SAFETY: inside the copy's mapping and its snapshot
                    // (which holds the copy's bytes at the copy's offsets);
                    // nothing writes either while a submission's results
                    // are compared.
                    let (now, old) = unsafe {
                        (
                            std::slice::from_raw_parts((data + at) as *const u8, n),
                            std::slice::from_raw_parts((before + at) as *const u8, n),
                        )
                    };
                    // Compared with `safecopy::differ` (AVX2, the answer of
                    // the slice compare: AVZ PR #376, 4cb48b40);
                    // `VICTORY_CPU2_DIFFER=0` compares the slices, as before.
                    let changed = if avx2_differ() {
                        // SAFETY: the same `n` readable bytes as `now` and `old`.
                        unsafe { crate::safecopy::differ(now.as_ptr(), old.as_ptr(), n) }
                    } else {
                        now != old
                    };
                    if changed {
                        pieces.push((at, n));
                    }
                    at += n;
                }
                mine.push((which, place, pieces));
            }
            found.lock().unwrap_or_else(|e| e.into_inner()).extend(mine);
        }));
    };
    let count = scans.len();
    for (which, (data, before, start, from, to)) in scans.into_iter().enumerate() {
        let (mut at, mut place) = (from, 0);
        while at < to {
            // Cut where pieces end, so that every job sees whole pieces.
            let room = (WIDE_JOB - bytes).max(PIECE);
            let mut next = (at + room).min(to);
            if next < to {
                next -= (start + next) % PIECE;
                if next <= at {
                    next = (at + PIECE - (start + at) % PIECE).min(to);
                }
            }
            group.push((data, before, start, at, next, which, place));
            bytes += next - at;
            place += 1;
            at = next;
            if bytes >= WIDE_JOB {
                flush(&mut group, &mut jobs);
                bytes = 0;
            }
        }
    }
    flush(&mut group, &mut jobs);
    wide(jobs);
    let mut found = std::mem::take(&mut *found.lock().unwrap_or_else(|e| e.into_inner()));
    found.sort_unstable_by_key(|f| (f.0, f.1));
    let mut out = vec![Vec::new(); count];
    for (which, _, pieces) in found {
        out[which].extend(pieces);
    }
    out
}

/// Since the last frame-rate line, of the shader-written ranges looked for
/// on the CPU (copies not in the card's memory): bytes snapshotted in
/// windows outside buffers and in title buffers' copies; bytes compared in
/// windows, in buffers' copies, and of those in copies of 1 MiB or more;
/// ranges compared in windows and in buffers' copies.
static BACK_CLASS: [AtomicU64; 7] = [const { AtomicU64::new(0) }; 7];

/// For the frame-rate line: where the CPU's search for shader writes goes
/// (per frame). A copy of a title buffer can go to the card's memory,
/// where the card does the search (`VICTORY_CARD_BUFFERS_MIN_MB`); a
/// window outside buffers cannot as the code stands.
pub(crate) fn back_line(frames: f64) {
    let c: Vec<f64> = BACK_CLASS.iter().map(|c| c.swap(0, Ordering::Relaxed) as f64 / frames).collect();
    if c.iter().all(|&v| v == 0.0) {
        return;
    }
    let mb = |v: f64| v / (1 << 20) as f64;
    tracing::info!(
        "shader writes looked for on the CPU per frame: {:.1} MB compared in {:.0} ranges of windows outside buffers ({:.1} MB \
         snapshotted), {:.1} MB in {:.0} ranges of title buffers' copies ({:.1} MB snapshotted), of them {:.1} MB in copies \
         of 1 MiB or more (VICTORY_CARD_BUFFERS_MIN_MB=1 would have the card look there)",
        mb(c[2]),
        c[5],
        mb(c[0]),
        mb(c[3]),
        c[6],
        mb(c[1]),
        mb(c[4]),
    );
}

#[cfg(test)]
mod wide_tests {
    use super::{Job, PIECE, WIDE_JOB, copy_jobs, find_pieces, wide};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// `VICTORY_CHEAP_PREP`: no helper below three wakes of work, then one
    /// for each wake beyond two, never more than the shares beyond the
    /// calling thread's or the helpers kept (after dyshay fb8b0cc9f7).
    #[test]
    fn cheap_prep_helpers_follow_the_work() {
        use super::{WAKE_NS, helpers_for};
        assert_eq!(helpers_for(0, 100, 8), 0);
        assert_eq!(helpers_for(3 * WAKE_NS - 1, 100, 8), 0);
        assert_eq!(helpers_for(3 * WAKE_NS, 100, 8), 1);
        assert_eq!(helpers_for(6 * WAKE_NS, 100, 8), 4);
        assert_eq!(helpers_for(100 * WAKE_NS, 100, 8), 8);
        assert_eq!(helpers_for(100 * WAKE_NS, 3, 8), 2);
        assert_eq!(helpers_for(100 * WAKE_NS, 1, 8), 0);
        assert_eq!(helpers_for(u64::MAX, usize::MAX, 8), 8);
    }

    /// `VICTORY_CHEAP_PREP`'s passes, cost unknown (spread as before),
    /// small (done here) and large (spread over the helpers that pay), with
    /// the shares of `wide_each` and of `wide_each_from`: every number
    /// once, from several threads at a time.
    #[test]
    fn cheap_prep_passes_visit_every_number_once() {
        use super::{Fanout, PER_ITEM_NS, wide_tuned};
        let place = Fanout::Textures;
        for per in [0u64, 1, 1_000_000] {
            let threads: Vec<_> = (0..4)
                .map(|t| {
                    std::thread::spawn(move || {
                        for round in 0..40usize {
                            PER_ITEM_NS[place as usize].store(per, Ordering::Relaxed);
                            let (n, single, chunk) =
                                [(1, 0, 1), (2, 0, 1), (9, 2, 2), (64, 0, 1), (1003, 5, 13), (300, 0, 8)][(round + t) % 6];
                            let hits: Arc<Vec<AtomicUsize>> = Arc::new((0..n).map(|_| AtomicUsize::new(0)).collect());
                            let h = hits.clone();
                            wide_tuned(place, n, single, chunk, move |i| {
                                h[i].fetch_add(1, Ordering::Relaxed);
                            });
                            for (i, slot) in hits.iter().enumerate() {
                                assert_eq!(slot.load(Ordering::Relaxed), 1, "per={per} n={n} number {i}");
                            }
                        }
                    })
                })
                .collect();
            threads.into_iter().for_each(|t| t.join().unwrap());
        }
    }

    /// `VICTORY_CHEAP_PREP`: a place's cost of an item is learnt, half the
    /// way up at once, an eighth of the way down; a dear pass is spread
    /// and the cost it shows is near what its items took.
    #[test]
    fn cheap_prep_learns_what_an_item_costs() {
        use super::{Fanout, PER_ITEM_NS, learn, wide_tuned};
        let place = Fanout::Fills;
        let cell = &PER_ITEM_NS[place as usize];
        cell.store(0, Ordering::Relaxed);
        learn(place, 8_000, 8);
        assert_eq!(cell.load(Ordering::Relaxed), 1_000);
        learn(place, 3_000 * 8, 8);
        assert_eq!(cell.load(Ordering::Relaxed), 2_000);
        learn(place, 0, 8);
        assert_eq!(cell.load(Ordering::Relaxed), 2_000 - 1_999 / 8);
        cell.store(0, Ordering::Relaxed);
        let spin = |us: u64| {
            let began = std::time::Instant::now();
            while began.elapsed().as_micros() < u128::from(us) {
                std::hint::spin_loop();
            }
        };
        wide_tuned(place, 64, 0, 1, move |_| spin(200));
        let per = cell.load(Ordering::Relaxed);
        assert!((150_000..2_000_000).contains(&per), "{per} ns an item");
    }

    /// Every job runs once, however many there are, and `wide` returns
    /// only when all have.
    #[test]
    fn all_jobs_run_before_wide_returns() {
        for n in [0usize, 1, 2, 7, 300] {
            let ran = Arc::new(AtomicUsize::new(0));
            let jobs: Vec<Job> = (0..n)
                .map(|i| {
                    let ran = ran.clone();
                    Box::new(move || {
                        ran.fetch_add(i + 1, Ordering::Relaxed);
                    }) as Job
                })
                .collect();
            wide(jobs);
            assert_eq!(ran.load(Ordering::Relaxed), n * (n + 1) / 2, "{n} jobs");
        }
    }

    /// Copies cut into jobs copy every byte once: long ones, short ones
    /// and empty ones.
    #[test]
    fn copies_cut_into_jobs_copy_the_same_bytes() {
        let len = 3 * WIDE_JOB + 12345;
        let src: Vec<u8> = (0..len).map(|i| (i * 31 + i / 977) as u8).collect();
        let mut dst = vec![0u8; len];
        let (s, d) = (src.as_ptr() as usize, dst.as_mut_ptr() as usize);
        // Ranges of the buffer, each to the same offsets of the other.
        let cuts = [0, 1, 1, 4096, 70_000, WIDE_JOB + 3, 2 * WIDE_JOB + 3, 2 * WIDE_JOB + 9, len];
        let copies: Vec<(usize, usize, usize)> = cuts.windows(2).map(|w| (s + w[0], d + w[0], w[1] - w[0])).collect();
        let jobs = copy_jobs(copies);
        assert!(jobs.len() >= 3);
        wide(jobs);
        assert!(src == dst);
    }

    /// The pieces found on several threads are the ones a walk piece by
    /// piece finds, for copies that start anywhere in a 64 KiB piece of
    /// title memory and ranges that start and end anywhere.
    #[test]
    fn pieces_found_wide_are_those_found_one_by_one() {
        let len = 5 * WIDE_JOB / 2 + 777;
        let old: Vec<u8> = (0..len).map(|i| (i * 7 + i / 513) as u8).collect();
        let mut now = old.clone();
        // Changes: single bytes at piece edges, a run across two pieces,
        // the last byte, and nothing in between.
        for at in [0usize, 1, PIECE - 1, PIECE, 3 * PIECE + 5, WIDE_JOB - 1, WIDE_JOB, WIDE_JOB + PIECE / 2, 2 * WIDE_JOB + 9, len - 1] {
            now[at] ^= 0x5a;
        }
        for byte in &mut now[9 * PIECE - 40..9 * PIECE + 40] {
            *byte ^= 0x01;
        }
        let (data, before) = (now.as_ptr() as usize, old.as_ptr() as usize);
        let mut scans = Vec::new();
        let mut wanted = Vec::new();
        for start in [0usize, 4096, PIECE - 16, 0xd_b790_df00] {
            for (from, to) in [(0, len), (0, 1), (1, 2), (PIECE - 1, PIECE + 1), (3 * PIECE, 3 * PIECE), (12345, len - 1), (WIDE_JOB - 3, 2 * WIDE_JOB + 10)] {
                scans.push((data, before, start, from, to));
                let mut pieces = Vec::new();
                let mut at = from;
                while at < to {
                    let n = (PIECE - (start + at) % PIECE).min(to - at);
                    if now[at..at + n] != old[at..at + n] {
                        pieces.push((at, n));
                    }
                    at += n;
                }
                wanted.push(pieces);
            }
        }
        // A scan of nothing (a range whose snapshot is gone).
        scans.push((0, 0, 0, 0, 0));
        wanted.push(Vec::new());
        assert_eq!(find_pieces(scans), wanted);
    }
}

/// What [`Shadow::copy_back`] does with a piece that differs from the
/// snapshot: `host` is the copy's bytes there, `old` the snapshot's. From
/// the first byte that differs to the last, title memory is read into
/// `title` (scratch, sized to that stretch) by `read` (the stretch's offset
/// in the piece, where to), the GPU's bytes are put in and `host` takes the
/// result. The stretch's offset in the piece and its length if that changed
/// title memory; none if nothing differs or title memory is not there.
/// `runs` takes the runs of the stretch (offsets into `title`, lengths)
/// whose bytes are the GPU's and differ from the title's as read: only
/// those are to be written, so a title write that lands between the read
/// and the write elsewhere in the stretch stays (upstream VIctory #2009).
/// `mask` is scratch.
fn back_piece(
    host: &mut [u8],
    old: &[u8],
    title: &mut Vec<u8>,
    mask: &mut Vec<u8>,
    runs: &mut Vec<(usize, usize)>,
    read: impl FnOnce(usize, &mut [u8]) -> bool,
) -> Option<(usize, usize)> {
    runs.clear();
    // From the first byte that differs to the last: title memory is read
    // and written there only (a shader that sets a few words of a piece
    // cost a read, a walk and a write of all 64 KiB of it).
    let first = first_difference(host, old)?;
    let last = last_difference(host, old).unwrap_or(first);
    let n = last + 1 - first;
    let (host, old) = (&mut host[first..=last], &old[first..=last]);
    title.clear();
    title.resize(n, 0);
    if !read(first, title) {
        return None;
    }
    // Title memory with the GPU's bytes put in; the copy takes the title's
    // bytes in turn.
    // Without a branch, so the loop runs many bytes at a time: the GPU's
    // byte where the copy's byte is not what it was before the submission
    // and the title left its byte as it was, else the title's. (With the
    // two searches above this was 44 ms a frame for 970 pieces.)
    // Where the shader and the title both changed a byte while the GPU ran,
    // the title's stays: the shader computed its byte from the copy's older
    // data (one cleared a bit of a record the title had already replaced,
    // and copying it back broke the title's object: an access violation
    // through 0xffffffff00000000; PalmVIDev e0b70476, VIctory f39c6c2).
    mask.clear();
    mask.resize(n, 0);
    let mut differs = 0u8;
    for (((t, h), o), m) in title.iter_mut().zip(host.iter_mut()).zip(old).zip(mask.iter_mut()) {
        let gpu = if (*h != *o) & (*t == *o) { 0xffu8 } else { 0 };
        let merged = (*t & !gpu) | (*h & gpu);
        *m = merged ^ *t;
        differs |= *m;
        *t = merged;
        *h = merged;
    }
    if differs == 0 {
        return None;
    }
    let mut i = 0;
    while i < n {
        while i < n && mask[i] == 0 {
            i += 1;
        }
        let start = i;
        while i < n && mask[i] != 0 {
            i += 1;
        }
        if i > start {
            runs.push((start, i - start));
        }
    }
    Some((first, n))
}

/// Since the last frame-rate line, of [`Shadow::merge_under_writes`]: pages
/// compared, changed runs put in, and their bytes.
static MERGED: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

/// Why [`Shadow::merge_under_writes`] last left the caller to wait.
static STALE_WHY: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

fn note_stale(why: usize) {
    STALE_WHY.store(why, Ordering::Relaxed);
}

/// [`STALE_WHY`] in words (diagnostics).
#[cfg(feature = "diagnostics")]
pub(crate) fn stale_why() -> &'static str {
    const WHY: [&str; 4] = [
        "the memory is not watched",
        "the journal does not say what was written",
        "more changed runs than a submission sends up",
        "no snapshot",
    ];
    WHY[STALE_WHY.load(Ordering::Relaxed).min(3)]
}

/// [`MERGED`], taken.
pub(crate) fn merged_stats() -> [u64; 3] {
    [0, 1, 2].map(|i| MERGED[i].swap(0, Ordering::Relaxed))
}

/// The runs of bytes where `now` differs from `was` (of one length), as
/// (offset, bytes) in order: every differing byte is in a run and no equal
/// byte is.
fn changed_runs(now: &[u8], was: &[u8]) -> Vec<(usize, usize)> {
    if crate::perf::CHANGED_RUNS.on() {
        changed_runs_wide(now, was)
    } else {
        changed_runs_scalar(now, was)
    }
}

fn changed_runs_scalar(now: &[u8], was: &[u8]) -> Vec<(usize, usize)> {
    let n = now.len().min(was.len());
    let mut runs = Vec::new();
    let mut i = 0;
    while i < n {
        // Equal bytes, many at a time while they last (a page looked at
        // under a flight's writes hardly ever differs at all).
        while i + 512 <= n && now[i..i + 512] == was[i..i + 512] {
            i += 512;
        }
        while i + 8 <= n && now[i..i + 8] == was[i..i + 8] {
            i += 8;
        }
        while i < n && now[i] == was[i] {
            i += 1;
        }
        if i >= n {
            break;
        }
        let first = i;
        while i < n && now[i] != was[i] {
            i += 1;
        }
        runs.push((first, i - first));
    }
    runs
}

// SSE2 mask walk from fxceless/victory-fork c36971b2 (GPL-3.0).
#[cfg(target_arch = "x86_64")]
fn changed_runs_wide(now: &[u8], was: &[u8]) -> Vec<(usize, usize)> {
    use core::arch::x86_64::{__m128i, _mm_cmpeq_epi8, _mm_loadu_si128, _mm_movemask_epi8};
    let n = now.len().min(was.len());
    let (now, was) = (&now[..n], &was[..n]);
    let mut runs = Vec::with_capacity(64);
    // The first byte of a run not yet ended.
    let mut open: Option<usize> = None;
    let mut base = 0;
    while base + 64 <= n {
        // Bit `k`: byte `base + k` differs.
        let mut differ = 0u64;
        for part in 0..4 {
            let at = base + 16 * part;
            // SAFETY: `at + 16 <= base + 64 <= n`, the length of both
            // slices; the loads are unaligned ones. SSE2 is part of x86-64.
            let equal = unsafe {
                let a = _mm_loadu_si128(now.as_ptr().add(at).cast::<__m128i>());
                let b = _mm_loadu_si128(was.as_ptr().add(at).cast::<__m128i>());
                _mm_movemask_epi8(_mm_cmpeq_epi8(a, b)) as u32 & 0xffff
            };
            differ |= u64::from(!equal & 0xffff) << (16 * part);
        }
        if differ == 0 {
            if let Some(first) = open.take() {
                runs.push((first, base - first));
            }
        } else if differ != u64::MAX || open.is_none() {
            let mut at = 0u32;
            while at < 64 {
                match open {
                    None => {
                        // The next byte that differs, if any.
                        let skip = (differ >> at).trailing_zeros();
                        if skip >= 64 - at {
                            break;
                        }
                        at += skip;
                        open = Some(base + at as usize);
                    }
                    Some(first) => {
                        // The next byte that is equal, if any.
                        let skip = (!differ >> at).trailing_zeros();
                        if skip >= 64 - at {
                            break;
                        }
                        at += skip;
                        runs.push((first, base + at as usize - first));
                        open = None;
                    }
                }
            }
        }
        base += 64;
    }
    for i in base..n {
        match (open, now[i] != was[i]) {
            (None, true) => open = Some(i),
            (Some(first), false) => {
                runs.push((first, i - first));
                open = None;
            }
            _ => {}
        }
    }
    if let Some(first) = open {
        runs.push((first, n - first));
    }
    runs
}

#[cfg(not(target_arch = "x86_64"))]
fn changed_runs_wide(now: &[u8], was: &[u8]) -> Vec<(usize, usize)> {
    changed_runs_scalar(now, was)
}

/// The kernel's page.
const KERNEL_PAGE: usize = 4096;

/// Whether a refresh looks if what counts as written is only what a landing
/// put there, and then sends nothing of it up (`VICTORY_LAND_ECHO=0`: it copies
/// and sends it, as before).
///
/// What shaders wrote comes down, goes into title memory and into the CPU's
/// side of the copy alike. In memory the kernel watches that is a write like
/// any other (it cannot be told as the guards' blocks can, `crate::land`), and
/// the next refresh of it copied the pages and sent them up again: in the dorm
/// 14.4 MB a frame of one copy of 90 MB whose 263 pieces were all fetched and
/// all sent, 28 of 72 MB over the bus in all (run submit-2). Only pages a
/// landing was noted in are compared, 4 KiB at a time: a page that is not the
/// same goes up whole, as before, and so does every other.
fn land_echo() -> bool {
    crate::toggled!("VICTORY_LAND_ECHO")
}

/// Since the last frame-rate line: bytes found to be a landing's alone, and
/// bytes a landing was noted in that were the title's too.
pub(crate) static ECHO: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// Since the last frame-rate line, of what refreshes gave
/// [`Shadow::take_landed`]: the bytes, the bytes it went through 4 KiB at a
/// time, and the nanoseconds it took (with the copies it made).
pub(crate) static LANDED_LOOK: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

/// Whether a refresh looks at the landing bits of a copy without a lock,
/// a word of 64 pages at a time, and copies a stretch with none set in one
/// go (`land_free`, `VICTORY_LAND_FREE`, live; 0: under the lock, page by
/// page, as before). After trustno1-coder/VIctory-NVIDIA #3753 c9d75052.
fn land_free() -> bool {
    crate::perf::LAND_FREE.on()
}

/// [`Shadow`]'s landing bits: title memory's pages of 4 KiB (from the one
/// the copy starts in on), a bit each, that what shaders wrote was put into
/// since a refresh last looked at them; none until the first landing.
///
/// One store for both ways of looking ([`land_free`]): off, every note and
/// every look holds `lock` while it goes through the bits, as the
/// `Mutex<Vec<u64>>` this was did; on, nothing is locked. The bits are the
/// same either way, so the switch flips with no landing lost or left over.
///
/// What a look may rely on: a bit is set (release) after the landing's bytes
/// are in title memory and in the copy, and a look clears the bits of whole
/// pages it takes with one read-and-clear (acquire) of their word before it
/// reads those pages, so the bytes it reads are those of every landing whose
/// bit it cleared. A bit set after that stays for the next look. A page
/// whose bit a look does not see is copied and sent up whole, as any page
/// no landing was noted in.
#[derive(Default)]
pub(crate) struct LandBits {
    words: std::sync::OnceLock<Box<[AtomicU64]>>,
    lock: Mutex<()>,
}

/// The bits `at..at + n` of a word (`n` in 1..=64, `at + n` <= 64).
fn word_bits(at: usize, n: usize) -> u64 {
    (u64::MAX >> (64 - n)) << at
}

impl LandBits {
    /// A landing was put into `pages` (counted from the copy's first page);
    /// the copy has `all` pages. `free`: [`land_free`].
    fn note(&self, pages: std::ops::Range<usize>, all: usize, free: bool) {
        let _held = (!free).then(|| self.lock.lock().unwrap_or_else(|e| e.into_inner()));
        let words = self.words.get_or_init(|| (0..all.div_ceil(64)).map(|_| AtomicU64::new(0)).collect());
        let mut page = pages.start;
        while page < pages.end {
            let until = ((page / 64 + 1) * 64).min(pages.end);
            if let Some(word) = words.get(page / 64) {
                word.fetch_or(word_bits(page % 64, until - page), Ordering::Release);
            }
            page = until;
        }
    }

    /// `land_free` 0: runs of `[from, to)` (title addresses; `first`, the
    /// copy's first page) noted and not, the bits of whole pages noted
    /// cleared, under the lock and a page at a time, as before. Runs are of
    /// 64 KiB at most.
    fn take_locked(&self, from: usize, to: usize, first: usize) -> Vec<(usize, usize, bool)> {
        let _held = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let words = self.words.get();
        let mut runs: Vec<(usize, usize, bool)> = Vec::new();
        let mut at = from;
        while at < to {
            let next = ((at / KERNEL_PAGE + 1) * KERNEL_PAGE).min(to);
            let page = at / KERNEL_PAGE - first;
            let bit = 1u64 << (page % 64);
            let word = words.and_then(|w| w.get(page / 64));
            let mut noted = word.is_some_and(|w| w.load(Ordering::Acquire) & bit != 0);
            // (A page looked at in part is looked at again.) What clears the
            // bit says whether it was set: under the lock always (nothing
            // else clears it then); while `land_free` flips, a look without
            // the lock may have taken it meanwhile.
            if noted
                && next - at == KERNEL_PAGE
                && let Some(word) = word
            {
                noted = word.fetch_and(!bit, Ordering::AcqRel) & bit != 0;
            }
            match runs.last_mut() {
                Some(last) if last.2 == noted && next - last.0 <= PAGE => last.1 = next,
                _ => runs.push((at, next, noted)),
            }
            at = next;
        }
        runs
    }

    /// `land_free` 1: [`LandBits::take_locked`] without the lock, a word at
    /// a time: `None` if no page of `[from, to)` is noted (the caller copies
    /// it whole); else the runs, those not noted as long as they come,
    /// those noted of 64 KiB at most. Also the bytes gone through a page at
    /// a time (those of words with a bit set).
    fn take_free(&self, from: usize, to: usize, first: usize) -> Option<(Vec<(usize, usize, bool)>, usize)> {
        let words = self.words.get()?;
        if from >= to {
            return Some((Vec::new(), 0));
        }
        let (p0, p1) = (from / KERNEL_PAGE - first, to.div_ceil(KERNEL_PAGE) - first);
        let span = |w: usize| {
            let (lo, hi) = (p0.max(w * 64), p1.min(w * 64 + 64));
            word_bits(lo - w * 64, hi - lo)
        };
        let (w0, w1) = (p0 / 64, p1.div_ceil(64));
        if (w0..w1).all(|w| words.get(w).is_none_or(|word| word.load(Ordering::Acquire) & span(w) == 0)) {
            return None;
        }
        let mut runs: Vec<(usize, usize, bool)> = Vec::new();
        let mut push = |a: usize, b: usize, noted: bool| match runs.last_mut() {
            Some(last) if last.2 == noted && (!noted || b - last.0 <= PAGE) => last.1 = b,
            _ => runs.push((a, b, noted)),
        };
        let mut walked = 0;
        for w in w0..w1 {
            let (lo, hi) = (p0.max(w * 64), p1.min(w * 64 + 64));
            let bounds = |page: usize| (((first + page) * KERNEL_PAGE).max(from), ((first + page + 1) * KERNEL_PAGE).min(to));
            let word = words.get(w);
            if word.is_none_or(|word| word.load(Ordering::Acquire) & span(w) == 0) {
                push(bounds(lo).0, bounds(hi - 1).1, false);
                continue;
            }
            let word = word.expect("set");
            // The whole pages of the word inside: looked at and cleared in
            // one go (a page looked at in part is looked at again).
            let whole = (lo..hi).filter(|&p| bounds(p).1 - bounds(p).0 == KERNEL_PAGE).fold(0u64, |m, p| m | 1 << (p % 64));
            let was = if whole != 0 { word.fetch_and(!whole, Ordering::AcqRel) } else { word.load(Ordering::Acquire) };
            for page in lo..hi {
                let (a, b) = bounds(page);
                push(a, b, was >> (page % 64) & 1 != 0);
                walked += b - a;
            }
        }
        Some((runs, walked))
    }
}

/// Whether a refresh of a copy in the card's memory takes, and sends up,
/// the dwords that title memory changed and no others
/// (`VICTORY_SEND_CHANGED=1`; off: the 64 KiB pages written since it last
/// took them, whole). Off since run tile1-0: the room lost its indirect light
/// and geometry exploded; run bis1-0, the same but for this, was right.
///
/// A page that counts as written is mostly not the title's doing, or not all
/// of it: a word the title wrote, and around it what shaders wrote and the
/// title never touched; or only what the relay put into title memory, which
/// the card and the CPU's side hold already ([`Shadow::card_merge_relay`]).
/// Sent up whole, such a page goes over whatever the card holds there that
/// did not come back yet, or never will (a write through a view nobody
/// declared): what stood on the card, newer, was gone.
///
/// What it rests on: the CPU's side is what the card's side was last known
/// to hold, for every range no shader may be writing (no refresh touches
/// the others). So a dword goes up only if title memory holds another value
/// of it than the CPU's side, which then holds it too; title memory is read
/// once, what is compared is what is stored and sent. Dwords, not bytes:
/// no shader writes less, and the title's bytes beside a changed one in its
/// dword are those the CPU's side holds.
///
/// A page never taken goes up whole as long as no shader's write was ever
/// declared for the copy. After that it is compared as any other: the CPU's
/// side and the card's began as zeros, both.
///
/// What it cannot know: that the title wrote a value over the same value.
/// Where a shader wrote in between, through a view nobody declared, the
/// shader's stays.
fn send_changed() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        #[cfg(feature = "diagnostics")]
        if crate::copystat::mode() != 0 {
            return false;
        }
        std::env::var_os("VICTORY_SEND_CHANGED").is_some_and(|v| v != "0")
    })
}

/// Since the last frame-rate line, of pages taken into copies in the
/// card's memory ([`send_changed`]): bytes compared, those of pages that
/// held the same, bytes to go up, and the runs they are.
static SEND: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

/// [`SEND`], taken.
#[cfg(feature = "diagnostics")]
pub(crate) fn send_stats() -> [u64; 4] {
    [0, 1, 2, 3].map(|i| SEND[i].swap(0, Ordering::Relaxed))
}

/// Whether what shaders wrote goes into title memory run by run
/// ([`put_changed`]; on by default, `VICTORY_EXACT_BACK=0` writes the whole
/// stretch from the first changed byte to the last, as before).
pub(crate) fn exact_back() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_EXACT_BACK").is_none_or(|v| v != "0"))
}

/// Since the last frame-rate line: pieces put back by [`put_changed`], the
/// writes they took, the bytes written, and the pieces whose runs were
/// joined over bytes that had not changed.
pub(crate) static PUT: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

/// The dwords (of title memory from `at` on) where `merged` differs from
/// `title`, as (offset, bytes) in order, joined where at most `gap` bytes
/// lie between.
fn dword_runs(at: usize, title: &[u8], merged: &[u8], gap: usize) -> Vec<(usize, usize)> {
    let mut runs: Vec<(usize, usize)> = Vec::new();
    for (from, n) in changed_runs(merged, title) {
        // Shaders write dwords: the whole of each.
        let lo = ((at + from) & !3).max(at) - at;
        let hi = ((at + from + n + 3) & !3).min(at + title.len()) - at;
        match runs.last_mut() {
            Some((a, len)) if lo <= *a + *len + gap => *len = (*len).max(hi - *a),
            _ => runs.push((lo, hi - lo)),
        }
    }
    runs
}

/// [`dword_runs`] with no gap, the fast way where it can be: a frame compares
/// 12 MB this way and finds 80,000 runs.
fn word_runs(at: usize, title: &[u8], held: &[u8]) -> Vec<(usize, usize)> {
    #[cfg(target_arch = "x86_64")]
    if at % 4 == 0 && title.len() % 4 == 0 && title.len() == held.len() && std::arch::is_x86_feature_detected!("avx2") {
        // SAFETY: the processor has AVX2, and the lengths are the same.
        return unsafe { word_runs_avx2(title, held) };
    }
    dword_runs(at, title, held, 0)
}

/// # Safety
/// AVX2, and two slices of one length, whole words.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn word_runs_avx2(title: &[u8], held: &[u8]) -> Vec<(usize, usize)> {
    use std::arch::x86_64::*;
    let mut runs: Vec<(usize, usize)> = Vec::new();
    let mut push = |from: usize, len: usize| match runs.last_mut() {
        Some((a, n)) if *a + *n == from => *n += len,
        _ => {
            if runs.is_empty() {
                runs.reserve(128);
            }
            runs.push((from, len));
        }
    };
    let n = title.len();
    let mut i = 0;
    while i + 256 <= n {
        let mut differ = 0u64;
        for k in 0..8 {
            // SAFETY: inside both slices (`i + 256 <= n`).
            let same = unsafe {
                _mm256_cmpeq_epi32(
                    _mm256_loadu_si256(title.as_ptr().add(i + 32 * k).cast()),
                    _mm256_loadu_si256(held.as_ptr().add(i + 32 * k).cast()),
                )
            };
            differ |= u64::from(!_mm256_movemask_ps(_mm256_castsi256_ps(same)) as u8) << (8 * k);
        }
        while differ != 0 {
            let first = differ.trailing_zeros();
            let count = (differ >> first).trailing_ones();
            push(i + 4 * first as usize, 4 * count as usize);
            if first + count >= 64 {
                break;
            }
            differ &= u64::MAX << (first + count);
        }
        i += 256;
    }
    while i + 4 <= n {
        if title[i..i + 4] != held[i..i + 4] {
            push(i, 4);
        }
        i += 4;
    }
    runs
}

/// Whether the pages of [`Shadow::merge_under_writes`] are compared on several
/// threads (`VICTORY_UNDER_WIDE=0`: on the submitting one).
fn under_wide() -> bool {
    crate::toggled!("VICTORY_UNDER_WIDE")
}

/// What shaders wrote goes into title memory from `at` on: `title` is what
/// was read there, `merged` the same with their bytes put in. Only the
/// dwords that differ are written. The whole stretch from the first changed
/// byte to the last was: between the read and the write the title's own
/// threads, or data streamed in, may have written the bytes between (a heap
/// holds what shaders write beside what the CPU does), and those writes were
/// undone. Beside running title threads (the relay) that is a piece of
/// memory going back in time now and then: runs pool1, blame1 and seriess2
/// ended in the title decoding garbage.
///
/// shortcut: a piece with very many runs has them joined over small gaps,
/// where the old race is left.
fn put_changed(at: usize, title: &[u8], merged: &[u8]) -> usize {
    crate::watch::landing(at, title.len());
    if !exact_back() {
        crate::host::write_mapped(at as *mut u8, merged.as_ptr(), merged.len());
        return merged.len();
    }
    if crate::safecopy::on() {
        PUT[0].fetch_add(1, Ordering::Relaxed);
        PUT[2].fetch_add(merged.len() as u64, Ordering::Relaxed);
        let since = crate::watch::changes();
        // SAFETY: title memory; a page of it that is not there fails the
        // put, and the rest is put page by page.
        if unsafe { crate::safecopy::put_changed(at as *mut u8, title, merged) } {
            return merged.len();
        }
        let mut from = 0;
        while from < merged.len() {
            let n = (4096 - (at + from) % 4096).min(merged.len() - from);
            let (was, now) = (&title[from..from + n], &merged[from..from + n]);
            // SAFETY: as above.
            let put = || unsafe { crate::safecopy::put_changed((at + from) as *mut u8, was, now) };
            // A page that is away only while the runtime changes a mapping
            // beside it gets its bytes when that is done.
            if !put() && !crate::watch::again_after_change(since, put) {
                crate::watch::lost("what shaders wrote", at + from, n);
            }
            from += n;
        }
        return merged.len();
    }
    let mut runs = word_runs(at, title, merged);
    if runs.len() > 64 {
        runs = dword_runs(at, title, merged, 32);
        PUT[3].fetch_add(1, Ordering::Relaxed);
    }
    let mut written = 0;
    for &(from, n) in &runs {
        crate::host::write_mapped((at + from) as *mut u8, merged[from..].as_ptr(), n);
        written += n;
    }
    PUT[0].fetch_add(1, Ordering::Relaxed);
    PUT[1].fetch_add(runs.len() as u64, Ordering::Relaxed);
    PUT[2].fetch_add(written as u64, Ordering::Relaxed);
    written
}

/// For `crate::land`'s measurement: a piece as [`Shadow::card_merge_relay`]
/// lands it without `VICTORY_LAND`: `n` bytes at `now`, `held` what the CPU's
/// side held, both the caller's alone.
#[cfg(test)]
pub(crate) fn land_as_before(start: usize, now: usize, held: usize, n: usize, title: &mut Vec<u8>) {
    // SAFETY: the caller's.
    let (gpu, held) = unsafe { (std::slice::from_raw_parts(now as *const u8, n), std::slice::from_raw_parts_mut(held as *mut u8, n)) };
    let Some(first) = first_difference(gpu, held) else {
        return;
    };
    let last = last_difference(gpu, held).unwrap_or(first);
    let n = last + 1 - first;
    title.clear();
    title.resize(n, 0);
    assert!(crate::host::read_into((start + first) as *const u8, title));
    let was = title.clone();
    if merge_piece(&gpu[first..=last], &mut held[first..=last], title) {
        put_changed(start + first, &was, title);
    }
}

#[cfg(test)]
mod merge_tests {
    use super::{PIECE, back_piece, changed_runs, dword_runs, put_changed, word_runs};

    /// A piece put back takes the GPU's bytes where the copy changed and
    /// the title's everywhere else, reads and writes title memory only from
    /// the first change to the last, and its scratch holds that stretch and
    /// no more: not the 64 KiB per range it once was.
    #[test]
    fn a_piece_put_back_reads_only_its_stretch() {
        let old: Vec<u8> = (0..PIECE).map(|i| (i * 7 + i / 251) as u8).collect();
        // The title wrote 7 and 40,000 since the snapshot; the GPU wrote 5,
        // 9 and 40,000 (the GPU's byte wins where both wrote).
        let mut title_memory = old.clone();
        title_memory[7] ^= 0x11;
        title_memory[40_000] ^= 0x22;
        let mut host = old.clone();
        for at in [5, 9] {
            host[at] ^= 0x33;
        }
        let gpu = host.clone();
        let mut scratch = Vec::new();
        let (mut mask, mut runs) = (Vec::new(), Vec::new());
        let mut asked = None;
        let read = |first: usize, into: &mut [u8]| {
            asked = Some((first, into.len()));
            into.copy_from_slice(&title_memory[first..first + into.len()]);
            true
        };
        assert_eq!(back_piece(&mut host, &old, &mut scratch, &mut mask, &mut runs, read), Some((5, 5)));
        assert_eq!(asked, Some((5, 5)));
        let mut wanted = title_memory[5..10].to_vec();
        wanted[0] = gpu[5];
        wanted[4] = gpu[9];
        assert_eq!(scratch, wanted);
        assert_eq!(host[5..10], wanted);
        // Only the GPU's two bytes are written back (upstream #2009).
        assert_eq!(runs, [(0, 1), (4, 1)]);
        // The copy outside the stretch is left as it was.
        assert!(host[..5] == gpu[..5] && host[10..] == gpu[10..]);
        assert!(scratch.capacity() < PIECE / 2, "scratch of {} bytes for a stretch of 5", scratch.capacity());

        // Nothing differs: title memory is not read.
        let mut same = old.clone();
        assert_eq!(back_piece(&mut same, &old, &mut scratch, &mut mask, &mut runs, |_, _| unreachable!()), None);
        // Title memory not there: nothing to write, the copy unchanged.
        let mut host = gpu.clone();
        assert_eq!(back_piece(&mut host, &old, &mut scratch, &mut mask, &mut runs, |_, _| false), None);
        assert!(host == gpu);
        // The GPU wrote what the title holds already: nothing to write.
        let mut title_memory = old.clone();
        title_memory[5] = gpu[5];
        title_memory[9] = gpu[9];
        let mut host = gpu.clone();
        let read = |first: usize, into: &mut [u8]| {
            into.copy_from_slice(&title_memory[first..first + into.len()]);
            true
        };
        assert_eq!(back_piece(&mut host, &old, &mut scratch, &mut mask, &mut runs, read), None);
        // A whole piece changed: the scratch grows to it.
        let mut host: Vec<u8> = old.iter().map(|b| !b).collect();
        assert_eq!(back_piece(&mut host, &old, &mut scratch, &mut mask, &mut runs, |_, into| into.len() == PIECE), Some((0, PIECE)));
        assert_eq!(scratch.len(), PIECE);
    }

    /// A byte the shader and the title both changed while the GPU ran keeps
    /// the title's (the shader computed it from the copy's older data); a
    /// byte only the shader changed goes back, and only such bytes are in
    /// the runs to write (PalmVIDev e0b70476, upstream #2009).
    #[test]
    fn a_byte_both_changed_keeps_the_titles_and_only_gpu_bytes_are_written() {
        let old = vec![1u8, 2, 3, 4, 5, 6];
        let mut host = old.clone();
        host[1] = 20; // the GPU alone
        host[3] = 40; // both
        host[4] = 50; // the GPU alone
        let mut title_memory = old.clone();
        title_memory[3] = 44;
        title_memory[5] = 66; // the title alone
        let (mut scratch, mut mask, mut runs) = (Vec::new(), Vec::new(), Vec::new());
        let read = |first: usize, into: &mut [u8]| {
            into.copy_from_slice(&title_memory[first..first + into.len()]);
            true
        };
        assert_eq!(back_piece(&mut host, &old, &mut scratch, &mut mask, &mut runs, read), Some((1, 4)));
        assert_eq!(scratch, [20, 3, 44, 50], "the title's byte where both changed");
        assert_eq!(host[1..5], [20, 3, 44, 50], "the copy takes the result");
        assert_eq!(runs, [(0, 1), (3, 1)], "the GPU's bytes only");
    }


    /// What shaders wrote reaches a page that is away only while the runtime
    /// changes a mapping; a page that stays away loses it, and nothing else.
    #[test]
    fn a_put_waits_for_a_change_of_mapping() {
        use windows_sys::Win32::System::Memory::{
            MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_NOACCESS, PAGE_READWRITE, VirtualAlloc, VirtualFree,
        };
        // SAFETY: a reservation of ours, nothing of it committed.
        let at = unsafe { VirtualAlloc(std::ptr::null(), 1 << 16, MEM_RESERVE, PAGE_NOACCESS) } as usize;
        assert_ne!(at, 0);
        put_changed(at, &[0; 64], &[3; 64]);
        let (began, wait) = std::sync::mpsc::channel();
        let change = std::thread::spawn(move || {
            let _changing = crate::watch::title_memory_remapping();
            began.send(()).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(50));
            // SAFETY: the reservation's first page.
            assert!(!unsafe { VirtualAlloc(at as _, 4096, MEM_COMMIT, PAGE_READWRITE) }.is_null());
        });
        wait.recv().unwrap();
        put_changed(at, &[0; 64], &[1; 64]);
        change.join().unwrap();
        // SAFETY: committed by now.
        assert_eq!(unsafe { std::slice::from_raw_parts(at as *const u8, 64) }, [1; 64]);
        // SAFETY: our reservation.
        unsafe { VirtualFree(at as _, 0, MEM_RELEASE) };
    }

    /// Whole dwords around every changed byte and no other, whatever the
    /// alignment; small gaps joined only when asked.
    #[test]
    fn dword_runs_hold_the_dwords_that_changed() {
        let title: Vec<u8> = (0..200u32).map(|i| (i * 7 + 3) as u8).collect();
        for at in [0x1000usize, 0x1001, 0x1002, 0x1003] {
            for changes in [vec![0], vec![199], vec![5, 6], vec![8, 12, 40, 41, 43, 120]] {
                let mut merged = title.clone();
                for &c in &changes {
                    merged[c] ^= 0x55;
                }
                let runs = dword_runs(at, &title, &merged, 0);
                let held: Vec<usize> = runs.iter().flat_map(|&(a, n)| a..a + n).collect();
                let mut expect: Vec<usize> = (0..200).filter(|i| changes.iter().any(|c| (at + c) / 4 == (at + i) / 4)).collect();
                expect.dedup();
                assert_eq!(held, expect, "{at:#x} {changes:?}");
                let joined = dword_runs(at, &title, &merged, 32);
                assert!(joined.len() <= runs.len());
                assert!(runs.iter().all(|r| joined.iter().any(|j| j.0 <= r.0 && r.0 + r.1 <= j.0 + j.1)));
            }
        }
        assert!(dword_runs(0, &title, &title, 0).is_empty());
    }

    /// The runs hold exactly the bytes that differ: putting them into the
    /// old bytes gives the new ones, and no run holds an equal byte.
    /// What looking at a page that did not change costs, against the look
    /// eight bytes at a time that it was (a frame has some 250 of them, on
    /// the submitting thread). Run with `--ignored --nocapture`.
    #[test]
    #[ignore]
    fn runs_of_equal_pages() {
        let (a, b) = (vec![7u8; 64 << 10], vec![7u8; 64 << 10]);
        let eights = || {
            let (now, was) = (std::hint::black_box(&a), std::hint::black_box(&b));
            let mut i = 0;
            while i + 8 <= now.len() && now[i..i + 8] == was[i..i + 8] {
                i += 8;
            }
            std::hint::black_box(i);
        };
        let best = |f: &dyn Fn()| {
            (0..500)
                .map(|_| {
                    let t = std::time::Instant::now();
                    f();
                    t.elapsed().as_secs_f64() * 1e6
                })
                .fold(f64::MAX, f64::min)
        };
        let runs = || drop(std::hint::black_box(changed_runs(std::hint::black_box(&a), std::hint::black_box(&b))));
        println!("64 KiB that are the same: {:.1} us by eights, {:.1} us now", best(&eights), best(&runs));
    }

    #[test]
    fn word_runs_are_the_dword_runs() {
        let mut seed = 7u32;
        let mut random = move || {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            seed >> 8
        };
        for round in 0..200 {
            let n = 4 * (random() as usize % 400);
            let was: Vec<u8> = (0..n).map(|_| random() as u8).collect();
            let mut now = was.clone();
            for _ in 0..random() % 200 {
                if n == 0 {
                    break;
                }
                let at = random() as usize % n;
                let len = (random() as usize % 24).min(n - at);
                for b in &mut now[at..at + len] {
                    *b = random() as u8;
                }
            }
            assert_eq!(word_runs(0x1000, &now, &was), dword_runs(0x1000, &now, &was, 0), "round {round}");
        }
    }

    #[test]
    fn changed_runs_sse_matches_scalar_on_randomized_unaligned_slices() {
        let mut seed = 0x93ae_12ef_329d_fa51_u64;
        let mut random = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed as usize
        };
        for trial in 0..4096 {
            let len = if trial < 260 { trial } else { random() % 4097 };
            let left = random() % 16;
            let right = random() % 16;
            let tail = random() % 16;
            let base: Vec<u8> = (0..len + tail).map(|_| random() as u8).collect();
            let mut now = vec![0; left];
            now.extend_from_slice(&base[..len]);
            let mut was = vec![0; right];
            was.extend_from_slice(&base);
            for i in 0..len {
                let changed = match trial % 6 {
                    0 => false,
                    1 => true,
                    2 => random() % 64 == 0,
                    3 => random() % 2 == 0,
                    4 => i % 79 < 68,
                    _ => i >= 63 && i <= 129,
                };
                if changed {
                    now[left + i] ^= 1;
                }
            }
            let (now, was) = (&now[left..], &was[right..]);
            assert_eq!(super::changed_runs_wide(now, was), super::changed_runs_scalar(now, was), "trial {trial}");
            if trial % 2 == 0 {
                assert_eq!(super::changed_runs_wide(was, now), super::changed_runs_scalar(was, now), "swapped trial {trial}");
            }
        }
    }

    #[test]
    fn changed_runs_are_exactly_the_bytes_that_differ() {
        let was: Vec<u8> = (0..300u32).map(|i| (i * 13 + 5) as u8).collect();
        for changes in [vec![], vec![0], vec![299], vec![7, 8, 9], vec![7, 9], vec![15, 16, 17, 23, 24, 64, 65, 66, 67, 68, 69, 70, 71, 72, 298, 299]] {
            let mut now = was.clone();
            for &at in &changes {
                now[at] ^= 0x41;
            }
            let runs = changed_runs(&now, &was);
            let mut put = was.clone();
            let mut held = Vec::new();
            for &(at, n) in &runs {
                assert!(n > 0);
                put[at..at + n].copy_from_slice(&now[at..at + n]);
                held.extend(at..at + n);
            }
            assert_eq!(put, now, "{changes:?}");
            assert_eq!(held, changes, "{changes:?}");
            // Runs do not touch: two that did would be one.
            assert!(runs.windows(2).all(|w| w[0].0 + w[0].1 < w[1].0), "{changes:?}");
        }
        assert!(changed_runs(&[], &[]).is_empty());
    }
}

/// Host copies alive (also those only a list, a descriptor pass or a
/// snapshot still holds) and the bytes of title memory they copy.
static LIVE: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

impl Drop for Shadow {
    fn drop(&mut self) {
        if *self.ahead.get_mut() {
            let mut ahead = AHEAD.lock().unwrap_or_else(|e| e.into_inner());
            ahead.retain(|(id, _)| *id != self.id);
            AHEAD_COUNT.store(ahead.len() as u64, Ordering::Release);
        }
        // What it holds ahead of title memory goes there while the CPU
        // side is still mapped.
        if let Some(slot) = self.lazy.get_mut().checked_sub(2) {
            crate::lazy::release(slot, self.id);
        }
        crate::lazy::copy_gone(self.id, self.start as usize);
        if self.place.is_some() {
            // Never counted with the copies (`Shadow::placed`).
            crate::inplace::gone(self.window, self.len);
            return;
        }
        LIVE[0].fetch_sub(1, Ordering::Relaxed);
        LIVE[1].fetch_sub(self.len, Ordering::Relaxed);
        if self.kept.get_mut().unwrap_or_else(|e| e.into_inner()).1 {
            KEPT_BYTES.fetch_sub(self.len, Ordering::Relaxed);
        }
        let window = self.window;
        if self.mapped {
            bar_windows::gone(self.len);
        }
        if let Some(card) = &mut self.card {
            if window {
                WINDOW_CARD_BYTES.fetch_sub(card.size, Ordering::Relaxed);
            } else {
                CARD_BYTES[0].fetch_sub(card.size, Ordering::Relaxed);
            }
            if let Some(before) = card.before.take() {
                CARD_BYTES[1].fetch_sub(card_hash_bytes(card.size), Ordering::Relaxed);
                if let Some(class) = before.class {
                    hash_give(class, before.buffer, before.gpu);
                }
            }
        }
    }
}

/// Whether a copy's snapshot is kept from one submission to the next and
/// only the pieces that changed in between are taken again
/// (`VICTORY_KEEP_SNAPSHOTS=1`; off by default).
///
/// A snapshot is the copy's bytes before a submission, to find what its
/// shaders wrote. Taken anew for every submission it is 1,050 MB of copying
/// a frame (72-86 ms in gameplay, runs 61 and 62) for buffers of which
/// 100 MB changed. Kept, a piece of it is taken again only after something
/// changed the copy there: a refresh from title memory ([`Shadow::copy`]),
/// shader writes found after a submission, or the bytes put back then
/// ([`Shadow::copy_back`]).
///
/// What it assumes, and why it is not on by default: that nothing else
/// writes a copy. A shader that writes a buffer through a view we did not
/// declare as written (we declare the unordered-access views of shaders
/// that can store) changes the copy unseen; with a fresh snapshot that
/// write is simply never put back, with a kept one it would be taken for a
/// write of a later submission and put back then, over whatever the title
/// wrote there since.
fn keeps() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_KEEP_SNAPSHOTS").is_some_and(|v| v == "1"))
}

/// Bytes of the snapshots kept, and the most that may be.
static KEPT_BYTES: AtomicU64 = AtomicU64::new(0);
/// `VICTORY_KEEP_SNAPSHOTS_MB`, 256 unless set (it was 768: run 80, with
/// kept snapshots beside copies in the card's memory, ran the PC out of
/// memory in 27 s; kept snapshots are the PC's memory, all of it resident).
fn kept_most() -> u64 {
    static MOST: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *MOST.get_or_init(|| {
        std::env::var("VICTORY_KEEP_SNAPSHOTS_MB").ok().and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(256) << 20
    })
}

/// The 64 KiB pieces, cut at multiples of 64 KiB of title memory, that
/// hold offsets `[from, to)` of a copy of memory from `start` on
/// (`from < to`); piece 0 holds offset 0.
fn pieces_of(start: usize, from: usize, to: usize) -> std::ops::Range<usize> {
    let first = start / PIECE;
    (start + from) / PIECE - first..(start + to - 1) / PIECE - first + 1
}

/// The offsets that piece `piece` holds of a copy of `len` bytes of memory
/// from `start` on.
fn piece_at(start: usize, len: usize, piece: usize) -> (usize, usize) {
    let first = start / PIECE;
    let lo = ((first + piece) * PIECE).saturating_sub(start);
    let hi = ((first + piece + 1) * PIECE - start).min(len);
    (lo, hi)
}

#[cfg(test)]
mod piece_tests {
    use super::{PIECE, piece_at, pieces_of};

    /// The pieces cover a copy without gaps, each cut where the compare
    /// cuts (at multiples of 64 KiB of title memory).
    #[test]
    fn pieces_cover_the_copy_as_the_compare_cuts_it() {
        for start in [0usize, 1, 4096, PIECE - 1, PIECE, PIECE + 77, 5 * PIECE + 12345] {
            for len in [1usize, 100, PIECE - 1, PIECE, PIECE + 1, 3 * PIECE + 500] {
                let count = pieces_of(start, 0, len).end;
                let mut at = 0;
                for piece in 0..count {
                    let (lo, hi) = piece_at(start, len, piece);
                    assert_eq!(lo, at, "{start} {len} {piece}");
                    // As `Shadow::differing` cuts: to the next multiple.
                    let n = (PIECE - (start + at) % PIECE).min(len - at);
                    assert_eq!(hi, at + n, "{start} {len} {piece}");
                    assert_eq!(pieces_of(start, lo, hi), piece..piece + 1);
                    assert_eq!(pieces_of(start, hi - 1, hi), piece..piece + 1);
                    at = hi;
                }
                assert_eq!(at, len, "{start} {len}");
                assert_eq!(pieces_of(start, 0, len), 0..count);
            }
        }
    }
}

/// The pages of `[a, e)` (title addresses, `a < e`) that a copy whose
/// first page is `base` must take from title memory before it holds the
/// title's bytes: those it never took (`copied` 0), whether or not the
/// title wrote them since tracking began, and those `written` (as
/// `crate::watch::writes` gives it, by page in order) shows written after
/// the copy took them. As [`Shadow::copy_stale`] decides it.
///
/// [`Shadow::stale_under_writes`] and [`Shadow::merge_under_writes`] looked
/// at `written` alone, so a page of a range shaders may be writing that the
/// copy never took, and the title had not written lately, was neither
/// merged nor a reason to settle; the refresh leaves such ranges alone, and
/// shaders read zeros there (fxceless/victory-fork#206: missing geometry
/// with `VICTORY_LATE_WAIT`/`VICTORY_RELAY`).
fn stale_pages_in(base: usize, copied: &[u64], a: usize, e: usize, written: &[(usize, u64)]) -> Vec<usize> {
    (a / PAGE..e.div_ceil(PAGE))
        .filter(|&page| page >= base)
        .filter(|&page| match copied.get(page - base) {
            None => false,
            Some(0) => true,
            Some(&at) => written
                .binary_search_by_key(&page, |&(p, _)| p)
                .is_ok_and(|i| written[i].1 > at),
        })
        .collect()
}

/// Per copy (its number), title ranges its buffer got from another copy's
/// on the card ([`Shadow::card_ahead`]): from, to, the host fence's value
/// when the copy is done, the submission it was sent ahead of. Only copies
/// with some are in it (`Shadow::ahead` says so).
#[allow(clippy::type_complexity)]
static AHEAD: Mutex<Vec<(u64, Vec<(usize, usize, u64, u64)>)>> = Mutex::new(Vec::new());

/// Number of copies currently in [`AHEAD`], for lockless fast checks.
static AHEAD_COUNT: AtomicU64 = AtomicU64::new(0);

/// Whether [`AHEAD`] holds any ranges on any copy.
pub(crate) fn any_ahead() -> bool {
    AHEAD_COUNT.load(Ordering::Acquire) != 0
}

/// Submissions in the current frame (`frame`) that recorded [`AHEAD`] marks.
static AHEAD_FRAMES: Mutex<(u64, Vec<u64>)> = Mutex::new((u64::MAX, Vec::new()));

/// Notes that submission `number` recorded [`AHEAD`] marks in `frame`.
pub(crate) fn record_ahead_frame(frame: u64, number: u64) {
    let mut frames = AHEAD_FRAMES.lock().unwrap_or_else(|e| e.into_inner());
    if frames.0 != frame {
        *frames = (frame, vec![number]);
    } else if !frames.1.contains(&number) {
        frames.1.push(number);
    }
}

/// Extends `done` fences on all [`AHEAD`] marks created during `frame` to at
/// least `done` (`mode 2`: `heap_buffers` skips re-emitting refreshes on later
/// submissions of the same frame, so prior frame marks must outlive them too).
pub(crate) fn extend_ahead_for_frame(frame: u64, done: u64) {
    if !any_ahead() {
        return;
    }
    let numbers = {
        let frames = AHEAD_FRAMES.lock().unwrap_or_else(|e| e.into_inner());
        if frames.0 != frame || frames.1.is_empty() {
            return;
        }
        frames.1.clone()
    };
    let mut ahead = AHEAD.lock().unwrap_or_else(|e| e.into_inner());
    for (_, marks) in ahead.iter_mut() {
        for m in marks.iter_mut() {
            if numbers.contains(&m.3) && m.2 < done {
                m.2 = done;
            }
        }
    }
}

/// Since the last frame line ([`ahead_stats`]): marks a refresh left alone
/// because the copy had not run or its submission not finished (0), because
/// older flights write them (1); the bytes left alone (2); marks taken from
/// title memory whole (3); the oldest held, in submissions (4).
static AHEAD_STATS: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];

/// [`AHEAD_STATS`] since the last call, and the marks and bytes marked now.
pub(crate) fn ahead_stats() -> [u64; 7] {
    let mut out = [0; 7];
    for (o, s) in out.iter_mut().zip(&AHEAD_STATS) {
        *o = s.swap(0, Ordering::Relaxed);
    }
    let ahead = AHEAD.lock().unwrap_or_else(|e| e.into_inner());
    out[5] = ahead.iter().map(|(_, m)| m.len() as u64).sum();
    out[6] = ahead.iter().flat_map(|(_, m)| m.iter()).map(|m| (m.1 - m.0) as u64).sum();
    out
}

/// `marks` (from, to, done, number; apart) with `mark` over them: the bytes
/// it holds taken out of those it meets, the rest of those left as they
/// were.
fn mark_over(marks: &mut Vec<(usize, usize, u64, u64)>, mark: (usize, usize, u64, u64)) {
    // (An empty mark would cut the one it lies in and never be taken.)
    if mark.0 >= mark.1 {
        return;
    }
    let mut kept = Vec::with_capacity(marks.len() + 2);
    for m in marks.drain(..) {
        if m.1 <= mark.0 || mark.1 <= m.0 {
            kept.push(m);
            continue;
        }
        if m.0 < mark.0 {
            kept.push((m.0, mark.0, m.2, m.3));
        }
        if mark.1 < m.1 {
            kept.push((mark.1, m.1, m.2, m.3));
        }
    }
    kept.push(mark);
    kept.sort_unstable();
    *marks = kept;
}

/// What [`Shadow::title_wrote_in`] found of a writer's bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TitleWrote {
    /// The journal: no page of them written since the copy took them.
    Untouched,
    /// A page of them written (or the journal cannot say), the bytes the
    /// same as the copy holds as the title's.
    PageNotBytes,
    /// The bytes differ.
    Bytes,
    /// It cannot be told.
    Unknown,
}

impl TitleWrote {
    /// Whether the writer's copy may stand for title memory there.
    pub(crate) fn holds(self) -> bool {
        matches!(self, TitleWrote::Untouched | TitleWrote::PageNotBytes)
    }
}

/// [`Shadow::title_wrote_in`] by what the journal said (`untouched`) and, only
/// if it did not, by the bytes (`same`).
fn title_wrote_by(untouched: bool, same: impl FnOnce() -> Option<bool>) -> TitleWrote {
    if untouched {
        return TitleWrote::Untouched;
    }
    match same() {
        Some(true) => TitleWrote::PageNotBytes,
        Some(false) => TitleWrote::Bytes,
        None => TitleWrote::Unknown,
    }
}

/// `ranges` (in order, joined) with `r`, joined where they meet or touch.
fn join_into(ranges: &mut Vec<(usize, usize)>, r: (usize, usize)) {
    let mut all: Vec<(usize, usize)> = ranges.drain(..).chain(std::iter::once(r)).filter(|r| r.0 < r.1).collect();
    all.sort_unstable();
    for (a, e) in all {
        match ranges.last_mut() {
            Some(last) if a <= last.1 => last.1 = last.1.max(e),
            _ => ranges.push((a, e)),
        }
    }
}

/// Of marked `ranges` (in order, joined): the parts in `[from, to)` outside
/// `busy`, taken; and what stays marked.
fn take_ahead(ranges: &[(usize, usize)], from: usize, to: usize, busy: &[(usize, usize)]) -> (Vec<(usize, usize)>, Vec<(usize, usize)>) {
    let (mut taken, mut left) = (Vec::new(), Vec::new());
    for &(a, e) in ranges {
        let (lo, hi) = (a.max(from), e.min(to));
        if lo >= hi {
            left.push((a, e));
            continue;
        }
        if a < lo {
            left.push((a, lo));
        }
        // The part inside, less what shaders write.
        let mut at = lo;
        let mut cut: Vec<(usize, usize)> = busy.iter().filter(|b| b.0 < hi && lo < b.1).map(|b| (b.0.max(lo), b.1.min(hi))).collect();
        cut.sort_unstable();
        for (b0, b1) in cut {
            if b0 > at {
                taken.push((at, b0));
            }
            if b1 > b0.max(at) {
                left.push((b0.max(at), b1));
            }
            at = at.max(b1);
        }
        if at < hi {
            taken.push((at, hi));
        }
        if hi < e {
            left.push((hi, e));
        }
    }
    let mut joined = Vec::new();
    for r in left {
        join_into(&mut joined, r);
    }
    (taken, joined)
}

/// `runs` (from, to, whether the copy held it before), cut in those of pages
/// held before (`pages`: page number and asking, in order) to the parts of
/// each page that were written since (`parts`: a bit for each 4 KiB).
fn by_parts(runs: Vec<(usize, usize, bool)>, pages: &[(usize, u64)], parts: &[u16]) -> Vec<(usize, usize, bool)> {
    const PART: usize = PAGE / 16;
    if parts.iter().all(|&p| p == u16::MAX) {
        return runs;
    }
    let mut out: Vec<(usize, usize, bool)> = Vec::with_capacity(runs.len() + pages.len());
    let mut pages = pages.iter().zip(parts).peekable();
    for (from, to, known) in runs {
        if !known {
            out.push((from, to, known));
            continue;
        }
        while let Some((&(page, _), &parts)) = pages.next_if(|((page, _), _)| page * PAGE < to) {
            for k in (0..16).filter(|k| parts >> k & 1 != 0) {
                let (a, b) = ((page * PAGE + k * PART).max(from), (page * PAGE + (k + 1) * PART).min(to));
                if a >= b {
                    continue;
                }
                match out.last_mut() {
                    Some((_, end, true)) if *end == a => *end = b,
                    _ => out.push((a, b, true)),
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod landing_tests {
    use super::{KERNEL_PAGE, LandBits, PAGE, Shadow};
    use std::sync::atomic::{AtomicU64, Ordering};

    /// A page that only a landing wrote is not sent up again; one the title
    /// wrote too is, and so is every page no landing was noted in.
    #[test]
    fn what_a_landing_wrote_is_not_sent_up_again() {
        landed_once(false);
    }

    /// The same, the bits looked at without the lock (`land_free` 1).
    #[test]
    fn what_a_landing_wrote_is_not_sent_up_again_without_the_lock() {
        landed_once(true);
    }

    fn landed_once(free: bool) {
        const PAGES: usize = 6;
        let room = vec![7u8; (PAGES + 1) * KERNEL_PAGE];
        let title = room.as_ptr() as usize;
        let title = title.next_multiple_of(KERNEL_PAGE);
        let mut side = vec![7u8; PAGES * KERNEL_PAGE];
        let copy = Shadow::unbacked(title as u64, side.as_mut_ptr(), side.len() as u64, true);
        let write = |page: usize| {
            // SAFETY: in `room`.
            unsafe { ((title + page * KERNEL_PAGE + 9) as *mut u8).write_volatile(8) }
        };
        let page = |from: usize, to: usize| (title + from * KERNEL_PAGE, title + to * KERNEL_PAGE);
        copy.note_landing(KERNEL_PAGE, 4 * KERNEL_PAGE);
        // Page 2: the title's too.
        write(2);
        let (from, to) = page(0, 6);
        copy.take_landed_in(from, to, free);
        let mut dirty = copy.take_dirty();
        dirty.sort_unstable();
        let part = |a: usize, b: usize| (a * KERNEL_PAGE, b * KERNEL_PAGE);
        assert_eq!(super::joined(dirty), [part(0, 1), part(2, 3), part(4, 6)]);
        assert_eq!(side[2 * KERNEL_PAGE + 9], 8);
        // Looked at: from here on as any other.
        let (from, to) = page(1, 2);
        copy.take_landed_in(from, to, free);
        assert_eq!(copy.take_dirty(), [part(1, 2)]);
        // In part: looked at again when the rest is.
        copy.note_landing(3 * KERNEL_PAGE, 3 * KERNEL_PAGE + 1);
        let (from, to) = page(3, 4);
        copy.take_landed_in(from, from + 100, free);
        copy.take_landed_in(from, to, free);
        assert_eq!(copy.take_dirty(), []);
        drop(room);
    }

    /// A small random source (xorshift), seeded.
    struct Dice(u64);

    impl Dice {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }

        fn below(&mut self, n: usize) -> usize {
            (self.next() % n as u64) as usize
        }
    }

    /// The copy's first page, as a title address's page: not on a word.
    const FIRST: usize = 0x1_2345;

    /// A random `[from, to)` of title addresses over a copy of `pages`
    /// pages: mostly on pages, now and then in the middle of one.
    fn some_range(dice: &mut Dice, pages: usize) -> (usize, usize) {
        let a = dice.below(pages);
        let b = a + 1 + dice.below(pages - a);
        let (mut from, mut to) = ((FIRST + a) * KERNEL_PAGE, (FIRST + b) * KERNEL_PAGE);
        if dice.below(4) == 0 {
            from += dice.below(KERNEL_PAGE);
        }
        if dice.below(4) == 0 && to - from > KERNEL_PAGE {
            to -= 1 + dice.below(KERNEL_PAGE - 1);
        }
        (from, to)
    }

    /// The runs a look gave, 4 KiB at a time: (page, noted, whole).
    fn by_page(runs: &[(usize, usize, bool)]) -> Vec<(usize, bool, bool)> {
        let mut out = Vec::new();
        for &(a, b, noted) in runs {
            let mut at = a;
            while at < b {
                let next = ((at / KERNEL_PAGE + 1) * KERNEL_PAGE).min(b);
                out.push((at / KERNEL_PAGE - FIRST, noted, next - at == KERNEL_PAGE));
                at = next;
            }
        }
        out
    }

    /// A look at `[from, to)`, under the lock or not; with none noted (no
    /// lock), the one run the caller copies.
    fn look(bits: &LandBits, from: usize, to: usize, free: bool) -> Vec<(usize, usize, bool)> {
        if free {
            bits.take_free(from, to, FIRST).map_or_else(|| vec![(from, to, false)], |(runs, _)| runs)
        } else {
            bits.take_locked(from, to, FIRST)
        }
    }

    fn words(bits: &LandBits) -> Vec<u64> {
        bits.words.get().map_or_else(Vec::new, |w| w.iter().map(|w| w.load(Ordering::Relaxed)).collect())
    }

    /// Both ways of looking tell the same pages noted and clear the same
    /// bits; their runs are in order, touching, over the whole range, and
    /// of 64 KiB at most where noted (under the lock, all of them).
    #[test]
    fn both_ways_of_looking_at_landing_bits_agree() {
        let mut dice = Dice(0x9e37_79b9_7f4a_7c15);
        for _ in 0..2000 {
            let pages = 1 + dice.below(300);
            let (locked, free) = (LandBits::default(), LandBits::default());
            for _ in 0..dice.below(6) {
                let a = dice.below(pages);
                let b = a + 1 + dice.below((pages - a).min(80));
                locked.note(a..b, pages, false);
                free.note(a..b, pages, true);
            }
            for _ in 0..4 {
                let (from, to) = some_range(&mut dice, pages);
                let (one, two) = (look(&locked, from, to, false), look(&free, from, to, true));
                assert_eq!(by_page(&one), by_page(&two), "{pages} pages, [{from:#x}, {to:#x})");
                assert_eq!(words(&locked), words(&free));
                for (runs, all_capped) in [(&one, true), (&two, false)] {
                    assert_eq!(runs.first().map(|r| r.0), Some(from));
                    assert_eq!(runs.last().map(|r| r.1), Some(to));
                    assert!(runs.windows(2).all(|w| w[0].1 == w[1].0));
                    assert!(runs.iter().all(|r| r.0 < r.1 && (!(r.2 || all_capped) || r.1 - r.0 <= PAGE)));
                }
                // Without the lock, runs not noted are never cut.
                assert!(two.windows(2).all(|w| w[0].2 || w[1].2));
            }
        }
    }

    /// Landers on three threads and a looker on another, each note and
    /// each look under the lock or not at random (`land_free` flipping all
    /// the while): no landing is lost (the last bytes of every page landed
    /// are what some look read after clearing its bit) and none is taken
    /// twice (a page's bit is cleared no more often than it was set).
    #[test]
    fn landing_bits_lose_and_double_nothing_with_landers_and_a_looker() {
        const ROUNDS: u64 = 600;
        // Looks made while landers were still at it, over all rounds.
        let mut meanwhile = 0;
        for round in 0..ROUNDS {
            let mut dice = Dice(0x2545_f491_4f6c_dd1d ^ (round + 1).wrapping_mul(0x9e37_79b9));
            let pages = 1 + dice.below(260);
            let bits = LandBits::default();
            // Per page: the bytes landed last (a sequence number) and how
            // many notes it was in; how many looks cleared it, and the
            // newest bytes such a look read.
            let bytes: Vec<AtomicU64> = (0..pages).map(|_| AtomicU64::new(0)).collect();
            let notes: Vec<AtomicU64> = (0..pages).map(|_| AtomicU64::new(0)).collect();
            let mut taken = vec![0u64; pages];
            let mut seen = vec![0u64; pages];
            let landers_done = AtomicU64::new(0);
            let sequence = AtomicU64::new(1);
            std::thread::scope(|s| {
                for lander in 0..3u64 {
                    let (bits, bytes, notes, done, sequence) = (&bits, &bytes, &notes, &landers_done, &sequence);
                    let mut dice = Dice(dice.next() ^ lander);
                    s.spawn(move || {
                        for _ in 0..150 {
                            let a = dice.below(pages);
                            let b = a + 1 + dice.below((pages - a).min(70));
                            let n = sequence.fetch_add(1, Ordering::Relaxed);
                            for p in a..b {
                                // (The landing's bytes, in before its note.)
                                bytes[p].fetch_max(n, Ordering::Relaxed);
                                notes[p].fetch_add(1, Ordering::Relaxed);
                            }
                            bits.note(a..b, pages, dice.below(2) == 0);
                            if dice.below(3) == 0 {
                                std::thread::yield_now();
                            }
                        }
                        done.fetch_add(1, Ordering::Release);
                    });
                }
                let mut read = |runs: &[(usize, usize, bool)]| {
                    for (p, noted, whole) in by_page(runs) {
                        if noted && whole {
                            taken[p] += 1;
                            seen[p] = seen[p].max(bytes[p].load(Ordering::Relaxed));
                        }
                    }
                };
                while landers_done.load(Ordering::Acquire) < 3 {
                    let (from, to) = some_range(&mut dice, pages);
                    read(&look(&bits, from, to, dice.below(2) == 0));
                    meanwhile += 1;
                }
                let all = (FIRST * KERNEL_PAGE, (FIRST + pages) * KERNEL_PAGE);
                read(&look(&bits, all.0, all.1, dice.below(2) == 0));
            });
            assert!(words(&bits).iter().all(|&w| w == 0), "round {round}: bits left after the last look");
            for p in 0..pages {
                let (landed, noted) = (bytes[p].load(Ordering::Relaxed), notes[p].load(Ordering::Relaxed));
                assert_eq!(seen[p], landed, "round {round}, page {p}: the last landing's bytes were never read");
                assert!(taken[p] <= noted, "round {round}, page {p}: taken {} times for {noted} notes", taken[p]);
                assert_eq!(taken[p] == 0, noted == 0, "round {round}, page {p}");
            }
        }
        assert!(meanwhile > 10 * ROUNDS, "{meanwhile} looks while landing: not at the same time");
    }
}

#[cfg(test)]
mod parts_tests {
    use super::{PAGE, by_parts};

    #[test]
    fn runs_are_cut_to_the_parts_written() {
        const P: usize = PAGE / 16;
        let at = |page: usize, part: usize| page * PAGE + part * P;
        // Pages 10 and 11 again (from the middle of 10's part 1 on), 12
        // never taken, 14 again.
        let runs = vec![
            (at(10, 1) + 100, at(12, 0), true),
            (at(12, 0), at(13, 0), false),
            (at(14, 0), at(14, 9) + 7, true),
        ];
        let pages = [(10, 5), (11, 5), (14, 6)];
        assert_eq!(by_parts(runs.clone(), &pages, &[u16::MAX; 3]), runs);
        assert_eq!(
            by_parts(runs, &pages, &[0b1000_0000_0000_0011, 0b11, 0b10_0000_0000]),
            [
                (at(10, 1) + 100, at(10, 2), true),
                (at(10, 15), at(11, 2), true),
                (at(12, 0), at(13, 0), false),
                (at(14, 9), at(14, 9) + 7, true),
            ]
        );
    }
}

#[cfg(test)]
mod stale_tests {
    use super::*;

    #[test]
    fn pages_never_taken_are_stale_written_or_not() {
        let base = 0x100;
        let copied = [5, 0, 5, 5];
        let at = |page: usize| page * PAGE;
        // Page 0x101 was never taken; page 0x102 was written after it was
        // taken, page 0x103 before.
        let written = [(0x102, 6), (0x103, 4)];
        assert_eq!(stale_pages_in(base, &copied, at(0x100), at(0x104), &written), [0x101, 0x102]);
        // Part of a page counts as the page; pages outside the copy do not.
        assert_eq!(stale_pages_in(base, &copied, at(0x101) + 8, at(0x101) + 16, &[]), [0x101]);
        assert!(stale_pages_in(base, &copied, at(0x104), at(0x106), &[(0x104, 9)]).is_empty());
    }
}

/// Copies of windows outside buffers let go since the start, and their
/// bytes.
static LET_GO: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// For the memory line: the windows let go since the start and their
/// bytes, and of the bytes of the windows alive, how many lie between the
/// lowest and the highest address ever asked for in each.
#[cfg(feature = "diagnostics")]
pub(crate) fn windows() -> [u64; 3] {
    let asked: u64 = {
        let loose = LOOSE.write().unwrap_or_else(|e| e.into_inner());
        loose
            .values()
            .map(|s| {
                let low = s.asked[0].load(Ordering::Relaxed);
                let high = s.asked[1].load(Ordering::Relaxed);
                high.saturating_sub(low)
            })
            .sum()
    };
    [LET_GO[0].load(Ordering::Relaxed), LET_GO[1].load(Ordering::Relaxed), asked]
}

/// For the memory line, of the windows alive: the bytes of their pages
/// ever copied from title memory (the rest of each window is memory the
/// host zeroed and nothing read: what a window made no bigger than what is
/// read would not hold); the windows a descriptor slot shows and their
/// bytes (they stay until the title writes the slot again); the windows a
/// list or a pass over the heap holds and their bytes; the windows asked
/// for without a length (root views, which keep the 4 MiB grid) and their
/// bytes; and the window grid in bytes ([`window`]).
#[cfg(feature = "diagnostics")]
pub(crate) fn window_use() -> [u64; 8] {
    let mut out = [0u64; 8];
    let loose = LOOSE.write().unwrap_or_else(|e| e.into_inner());
    for s in loose.values() {
        let copied = s.copied.lock().unwrap_or_else(|e| e.into_inner());
        let pages = copied.pages.iter().filter(|&&at| at != 0).count() as u64;
        out[0] += (pages * PAGE as u64).min(s.len);
        if crate::host::references(&s.buffer) > 1 {
            out[1] += 1;
            out[2] += s.len;
        }
        if Arc::strong_count(s) > 1 {
            out[3] += 1;
            out[4] += s.len;
        }
        if s.unsized_asks.load(Ordering::Relaxed) > 0 {
            out[5] += 1;
            out[6] += s.len;
        }
    }
    out[7] = window();
    out
}

/// Lets go of the copies of windows outside buffers that nothing names any
/// more. They were never freed, and the world's streaming keeps asking for
/// new ones: 648 windows (2.8 GB) when the cutscene began, 974 (4.3 GB)
/// eight minutes later (run 24). A window goes when
/// - only the table of windows holds its copy: no list not yet reset reads
///   or writes it, no pass over the heap keeps its range, no submission is
///   comparing it;
/// - only the copy holds its host buffer: no descriptor slot views it (a
///   slot keeps the buffer it views, `HostHeap::kept`), so no draw can read
///   it through a slot made earlier;
/// - nothing asked for it for `IDLE_MS` and `IDLE_FRAMES` frames.
///
/// The next read of that memory makes a new copy and copies the window
/// again. Called before a submission starts, by the thread that submits.
pub(crate) fn let_go_idle() {
    const IDLE_FRAMES: u64 = 4;
    let (gone, over): (Vec<Arc<Shadow>>, usize) = {
        // Held from the look to the removal: `loose` hands a copy out
        // under the same lock, so none is handed out in between.
        let mut map = LOOSE.write().unwrap_or_else(|e| e.into_inner());
        if map.is_empty() {
            return;
        }
        let idle_ms = crate::host::ram_idle_ms(crate::host::available_physical_ram());
        // Short of the PC's shared memory: windows go after 1.5 s unasked.
        let idle_ms = if crate::shared::is_low() { idle_ms.min(1_500) } else { idle_ms };
        // `window_idle_s`: no longer than that, whatever the PC's memory.
        let idle_ms = crate::perf::window_idle_ms().map_or(idle_ms, |most| idle_ms.min(most));
        // Short of RAM (`VICTORY_LOW_RAM`): those idle for 500 ms and
        // `SHED_IDLE_FRAMES` frames too, the least lately used first, at most
        // the pass's budget of them; none that shaders write (`shed_keeps`).
        let shedding = crate::residency::shedding();
        let (shed_ms, shed_frames) = crate::residency::window_sweep_idle(shedding, idle_ms, IDLE_FRAMES);
        let idle: Vec<((u64, u64), u64, u64, bool)> = map
            .iter()
            .filter_map(|(key, s)| {
                let used = s.used.load(Ordering::Relaxed);
                let demoted = bar_windows::demoted(s);
                let old = demoted || crate::host::long_ago(used, idle_ms, IDLE_FRAMES);
                let take = Arc::strong_count(s) == 1
                    && crate::host::references(&s.buffer) == 1
                    && (old || (shedding && !shed_keeps(s) && crate::host::long_ago(used, shed_ms, shed_frames)));
                if take && demoted {
                    bar_windows::note_demoted();
                }
                take.then_some((*key, used, s.len, old))
            })
            .collect();
        let shed_bytes: u64 = idle.iter().filter(|c| !c.3).map(|c| c.2).sum();
        let budget = (shedding && shed_bytes > 0).then(crate::residency::pass_room);
        let keys = crate::residency::pick_lru(idle.clone(), budget);
        let fresh: std::collections::HashSet<(u64, u64)> = idle.iter().filter(|c| !c.3).map(|c| c.0).collect();
        let mut shed = (0u64, 0u64);
        let mut gone: Vec<Arc<Shadow>> = keys
            .into_iter()
            .filter_map(|key| {
                let s = map.remove(&key)?;
                if fresh.contains(&key) {
                    shed = (shed.0 + 1, shed.1 + s.len);
                }
                crate::residency::note_let_go(s.used.load(Ordering::Relaxed));
                Some(s)
            })
            .collect();
        crate::residency::note_windows_shed(shed.0, shed.1);
        // `window_budget_mb`: over it, the least lately asked for of what is
        // left and nothing holds go too, whatever their idle time past
        // [`BUDGET_IDLE_MS`]; not what shaders write ([`shed_keeps`]).
        let mut over = 0;
        if let Some(most) = crate::perf::window_budget_bytes() {
            let total: u64 = map.values().filter(|s| !s.mapped).map(|s| s.len).sum();
            if total > most {
                let candidates: Vec<((u64, u64), u64, u64)> = map
                    .iter()
                    .filter(|(_, s)| {
                        !s.mapped
                            && Arc::strong_count(s) == 1
                            && crate::host::references(&s.buffer) == 1
                            && !shed_keeps(s)
                            && crate::host::long_ago(s.used.load(Ordering::Relaxed), BUDGET_IDLE_MS, IDLE_FRAMES)
                    })
                    .map(|(key, s)| (*key, s.used.load(Ordering::Relaxed), s.len))
                    .collect();
                for key in over_budget(candidates, total - most) {
                    if let Some(s) = map.remove(&key) {
                        crate::residency::note_let_go(s.used.load(Ordering::Relaxed));
                        gone.push(s);
                        over += 1;
                    }
                }
            }
        }
        (gone, over)
    };
    if !gone.is_empty() {
        let (went, bytes) = (gone.len(), gone.iter().map(|s| s.len).sum::<u64>());
        crate::host::trail(|| {
            format!("sweep: {went} host copies of windows of title memory let go ({} KiB), held by no list and no slot", bytes >> 10)
        });
    }
    // (Those over the budget are the last ones.)
    let by_time = gone.len() - over;
    for (i, shadow) in gone.iter().enumerate() {
        let why = if i < by_time { crate::winaudit::Gone::Idle } else { crate::winaudit::Gone::Budget };
        crate::winaudit::window_gone(shadow.start, shadow.len, why);
    }
    for shadow in gone {
        LET_GO[0].fetch_add(1, Ordering::Relaxed);
        LET_GO[1].fetch_add(shadow.len, Ordering::Relaxed);
        // Nothing runs now and nothing names it: freed at once unless a
        // submission is running after all.
        crate::host::retire(shadow);
    }
}

/// The shortest time a window is unasked before `window_budget_mb` may take
/// it.
const BUDGET_IDLE_MS: u64 = 500;

/// Of `candidates` (key, last use moment, bytes), the least lately used until
/// `excess` bytes are among them.
fn over_budget<K: Copy>(mut candidates: Vec<(K, u64, u64)>, excess: u64) -> Vec<K> {
    // (A moment is frame << 32 | tenths of a second.)
    candidates.sort_by_key(|c| c.1);
    let mut freed = 0u64;
    candidates
        .into_iter()
        .take_while(|c| {
            let take = freed < excess;
            freed = freed.saturating_add(c.2);
            take
        })
        .map(|c| c.0)
        .collect()
}

/// `VICTORY_WINDOW_AUDIT`: each window copy alive, once.
pub(crate) fn audit_windows(mut each: impl FnMut(crate::winaudit::Seen)) {
    let loose = LOOSE.read().unwrap_or_else(|e| e.into_inner());
    // A window may stand under several keys.
    let mut keys: std::collections::HashMap<*const Shadow, usize> = Default::default();
    for s in loose.values() {
        *keys.entry(Arc::as_ptr(s)).or_default() += 1;
    }
    let now = crate::host::moment();
    let mut done = std::collections::HashSet::new();
    for s in loose.values() {
        if !done.insert(Arc::as_ptr(s)) {
            continue;
        }
        let used = s.used.load(Ordering::Relaxed);
        let (low, high) = (s.asked[0].load(Ordering::Relaxed), s.asked[1].load(Ordering::Relaxed));
        each(crate::winaudit::Seen {
            bytes: s.len,
            idle_frames: (now >> 32).saturating_sub(used >> 32),
            idle_ms: (now & 0xffff_ffff).saturating_sub(used & 0xffff_ffff) * 100,
            held: Arc::strong_count(s) > keys.get(&Arc::as_ptr(s)).copied().unwrap_or(1)
                || crate::host::references(&s.buffer) > 1,
            written: s.written(),
            two_sided: s.card.is_some(),
            mapped: s.mapped,
            asked: high.min(s.start + s.len).saturating_sub(low.max(s.start)),
        });
    }
}

/// `VICTORY_WINDOW_AUDIT`: the copies of views' own bytes alive and theirs,
/// and the buffers resting in their pool and theirs.
pub(crate) fn audit_exact() -> [u64; 4] {
    let (live, live_bytes) = {
        let store = EXACT.read().unwrap_or_else(|e| e.into_inner());
        let bytes = store.map.keys().filter_map(|k| exact_bucket_size(k.1)).map(|(_, size)| size).sum();
        (store.map.len() as u64, bytes)
    };
    let pool = EXACT_POOL.lock().unwrap_or_else(|e| e.into_inner());
    let pooled = pool.buckets.iter().map(|q| q.len()).sum::<usize>() + pool.small.values().map(|q| q.len()).sum::<usize>();
    [live, live_bytes, pooled as u64, pool.bytes]
}

/// `VICTORY_WINDOW_AUDIT`: the bytes of the copies by address alive (one
/// side's).
pub(crate) fn audit_by_address() -> u64 {
    carded_copies().iter().filter(|s| s.window && s.changes_only.load(Ordering::Relaxed)).map(|s| s.len).sum()
}

/// `VICTORY_WINDOW_AUDIT`: the bytes of private memory the kept snapshots
/// take.
pub(crate) fn audit_kept() -> u64 {
    KEPT_BYTES.load(Ordering::Relaxed)
}

/// For the memory line: host copies alive and their bytes, of them the
/// windows of memory outside buffers and their bytes, and the snapshot
/// buffers kept for reuse and the bytes they reserve.
#[cfg(feature = "diagnostics")]
pub(crate) fn memory() -> [u64; 6] {
    let (windows, window_bytes) = {
        let loose = LOOSE.write().unwrap_or_else(|e| e.into_inner());
        // Each copy once: a window may stand under several keys.
        let mut seen = std::collections::HashSet::new();
        let bytes: u64 = loose
            .values()
            .filter(|s| seen.insert(Arc::as_ptr(s) as usize))
            .map(|s| s.len)
            .sum();
        (seen.len() as u64, bytes)
    };
    let (kept, kept_bytes) = {
        let pool = POOL.lock().unwrap_or_else(|e| e.into_inner());
        (pool.len() as u64, pool.iter().map(|v| v.capacity() as u64).sum::<u64>())
    };
    [
        LIVE[0].load(Ordering::Relaxed),
        LIVE[1].load(Ordering::Relaxed),
        windows,
        window_bytes,
        kept,
        kept_bytes,
    ]
}

// SAFETY: D3D12 resources are free-threaded; `data` is a persistent mapping
// written only on the submitting thread.
unsafe impl Send for Shadow {}
// SAFETY: as above.
unsafe impl Sync for Shadow {}

impl Shadow {
    /// The host GPU address of a title address inside the buffer.
    pub(crate) fn gpu(&self, address: u64) -> u64 {
        self.gpu + (address - self.start)
    }

    /// The title memory the copy is of: its start and length.
    pub(crate) fn span(&self) -> (u64, u64) {
        (self.start, self.len)
    }

    /// The offset of a title address in the copy, if it lies in it.
    pub(crate) fn offset_in(&self, address: u64) -> Option<u64> {
        address.checked_sub(self.start).filter(|&at| at < self.len)
    }

    /// Bytes from a title address to the buffer's end.
    pub(crate) fn left(&self, address: u64) -> u64 {
        (self.start + self.len).saturating_sub(address)
    }

    /// Whether the memory behind the copy turned out not to be write-watched:
    /// every refresh then copies its whole range.
    pub(crate) fn unwatched(&self) -> bool {
        self.watched.load(Ordering::Relaxed) == NOT_WATCHED
    }

    /// Whether a submission asks the kernel about the copy's ranges ahead:
    /// not of memory that is not watched, nor of view memory, which the
    /// kernel would refuse (and with it the ranges asked about together).
    pub(crate) fn asked_ahead(&self) -> bool {
        let watched = self.watched.load(Ordering::Relaxed);
        watched != NOT_WATCHED && (watched != GUARDED || !crate::watch::light())
    }

    /// The copy's own number (see the field).
    pub(crate) fn id(&self) -> u64 {
        self.id
    }

    /// Whether it is no copy but title memory in place (`crate::inplace`).
    pub(crate) fn in_place(&self) -> bool {
        self.place.is_some()
    }

    /// Offset of a title address from the buffer's start.
    pub(crate) fn offset(&self, address: u64) -> u64 {
        address - self.start + self.place.as_ref().map_or(0, |place| place.1)
    }

    /// Title memory `[start, start + len)` in place: `placed` is a buffer
    /// over it in a heap opened on it. Shaped as a copy so that everything
    /// that binds, views or keeps a copy works on it unchanged; what
    /// copies does nothing ([`Shadow::update`], [`Shadow::gpu_writes`]).
    fn placed(placed: crate::inplace::Placed, start: u64, len: u64, window: bool) -> Shadow {
        crate::host::name(&placed.buffer, || format!("title memory {start:#x}+{len:#x} in place"));
        let mut shadow = Shadow::new(placed.buffer, start as *mut u8, placed.gpu, start, len);
        // Not a copy: not counted with them, and nothing asks what the
        // title wrote there.
        LIVE[0].fetch_sub(1, Ordering::Relaxed);
        LIVE[1].fetch_sub(len, Ordering::Relaxed);
        *shadow.watched.get_mut() = NOT_WATCHED;
        shadow.window = window;
        shadow.place = Some((placed.heap, placed.bias));
        shadow
    }

    /// Brings `len` bytes at `address` up to date when `list` is submitted,
    /// and keeps the copy alive until the list is reset.
    pub(crate) fn refresh(self: &Arc<Self>, list: &HostList, address: u64, len: u64) {
        let len = len.min(self.start + self.len - address);
        list.defer_refresh(self, address as usize, len as usize);
    }

    /// The bytes of the host buffer.
    pub(crate) fn width(&self) -> u64 {
        // SAFETY: a live buffer.
        *self.width.get_or_init(|| unsafe { self.buffer.GetDesc() }.Width)
    }

    fn new(buffer: ID3D12Resource, data: *mut u8, gpu: u64, start: u64, len: u64) -> Shadow {
        let pages = (start + len).div_ceil(PAGE as u64) - start / PAGE as u64;
        LIVE[0].fetch_add(1, Ordering::Relaxed);
        LIVE[1].fetch_add(len, Ordering::Relaxed);
        let id = {
            static NEXT: AtomicU64 = AtomicU64::new(1);
            NEXT.fetch_add(1, Ordering::Relaxed)
        };
        // Copies of the same memory: none of them is lazy (`crate::lazy`),
        // and none leaves its shader writes on the card (`crate::wcnoback`).
        crate::lazy::copy_made(id, start as usize, len as usize);
        crate::wcnoback::copy_made(id, start as usize, len as usize);
        Shadow {
            landings: LandBits::default(),
            landing: Default::default(),
            width: Default::default(),
            buffer,
            data,
            gpu,
            start,
            len,
            copied: Mutex::new(CopiedState::new(pages as usize)),
            watched: AtomicU8::new(0),
            has_pending: AtomicBool::new(false),
            pending: Mutex::default(),
            flights: Mutex::default(),
            before: Mutex::default(),
            merging: RwLock::default(),
            kept: Mutex::default(),
            used: AtomicU64::new(crate::host::moment()),
            asked: [AtomicU64::new(u64::MAX), AtomicU64::new(0)],
            unsized_asks: AtomicU64::new(0),
            written: Default::default(),
            id,
            card: None,
            window: false,
            changes_only: Default::default(),
            mapped: false,
            place: None,
            ahead: Default::default(),
            lazy: std::sync::atomic::AtomicUsize::new(0),
            wcnb: AtomicU8::new(crate::wcnoback::UNKNOWN),
            wcnb_up: AtomicU8::new(0),
            ucls: AtomicU64::new(0),
            ub_left: AtomicBool::new(false),
        }
    }

    /// `[address, address + len)` cut to the buffer, as offsets in the copy.
    fn inside(&self, address: usize, len: usize) -> (usize, usize) {
        let (start, end) = (self.start as usize, (self.start + self.len) as usize);
        let from = address.clamp(start, end);
        (from - start, (address + len).clamp(from, end) - start)
    }

    /// Shaders of `list` may write `[address, address + len)` of the copy
    /// (unordered access): after the list's submission has run, the range
    /// is copied back into title memory, where the title reads it; until
    /// then no refresh copies title memory over it. Call after the
    /// [`Shadow::refresh`] that gives the shaders the title's data.
    ///
    /// shortcut: what shaders wrote is found by keeping the range's bytes
    /// before the submission (a copy per declared range and submission);
    /// a GPU-side dirty mask would save that if big ranges make it slow.
    pub(crate) fn gpu_writes(self: &Arc<Self>, list: &HostList, address: u64, len: u64) {
        // In place the shaders write title memory itself: no snapshot, no
        // compare, nothing to copy back, and no wait on its account.
        // shortcut: another host copy of the same bytes (a title buffer
        // inside this one with a copy of its own, a texture in it) is not
        // told: the card's writes are not seen by write watching.
        if self.place.is_some() {
            list.forget_placed_constants(address as usize, len.min(self.left(address)) as usize);
            return;
        }
        self.written.store(true, Ordering::Relaxed);
        let len = len.min(self.left(address));
        if self.mapped {
            bar_windows::declared(self, address, len);
        }
        // `unified_back` (`crate::memclass`): the memory class of each piece
        // decides; while it is on it owns the decision (`wc_no_back` is not
        // looked at).
        if let Some(pieces) = self.unified_pieces(address, len) {
            for (a, b) in pieces {
                list.defer_gpu_write(self, a as usize, (b - a) as usize);
            }
            return;
        }
        // `wc_no_back`: big write-combined title buffers keep what shaders
        // write on the card (`crate::wcnoback`): nothing declared, so no
        // hashes, compare, fetch or landing in title memory.
        if self.wc_keeps() || self.wc_upstream_keeps() {
            crate::wcnoback::left(len);
            return;
        }
        list.defer_gpu_write(self, address as usize, len as usize);
    }

    /// `wc_no_back=2`: upstream's test (trustno1-coder/VIctory-NVIDIA
    /// `Shadow::gpu_writes`): the copy is in the card's memory, at least
    /// `VICTORY_WC_NO_BACK_MIN_KB` long and whole in write-combined title
    /// memory (found once, kept), and no hardware ray tracing
    /// ([`crate::wcnoback::upstream`]). Nothing else is asked: windows,
    /// views of physical pages, shared copies, unwatched memory and lazy
    /// copies are left on the card too, no `keep_stores`, no spoiling.
    fn wc_upstream_keeps(self: &Arc<Self>) -> bool {
        if !crate::wcnoback::upstream_launched() || !crate::wcnoback::upstream() {
            return false;
        }
        if self.card.is_none() || self.len < crate::wcnoback::min_bytes() {
            return false;
        }
        let (start, end) = (self.start as usize, (self.start + self.len) as usize);
        let seen = match self.wcnb_up.load(Ordering::Relaxed) {
            0 => {
                let wc = crate::wcnoback::write_combined(start, end);
                let _ = self.wcnb_up.compare_exchange(0, if wc { 2 } else { 1 }, Ordering::Relaxed, Ordering::Relaxed);
                self.wcnb_up.load(Ordering::Relaxed)
            }
            s => s,
        };
        if seen < 2 {
            return false;
        }
        if seen == 2 && self.wcnb_up.compare_exchange(2, 3, Ordering::Relaxed, Ordering::Relaxed).is_ok() {
            crate::wcnoback::upstream_copy(self.len, self.wc_strict_refusal());
        }
        true
    }

    /// Why `wc_no_back=1`'s rule would refuse this copy (counting only,
    /// nothing is changed): `None` where it would keep it or cannot tell yet.
    fn wc_strict_refusal(&self) -> Option<crate::wcnoback::Refused> {
        use crate::wcnoback::Refused;
        let (start, end) = (self.start as usize, (self.start + self.len) as usize);
        if self.window || self.mapped || self.place.is_some() {
            return Some(Refused::Kind);
        }
        match self.watched.load(Ordering::Relaxed) {
            0 => None,
            NOT_WATCHED => Some(Refused::Unwatched),
            _ if crate::inplace::shown_bytes(start, end - start).is_some() => Some(Refused::Views),
            _ if self.lazy.load(Ordering::Relaxed) >= 2 => Some(Refused::Shared),
            _ => others_hold(self.id, start, end).unwrap_or(false).then_some(Refused::Shared),
        }
    }

    /// Whether a shader write declared now stays on the card (`wc_no_back`
    /// on, and [`Shadow::wc_card_only`]); with the switch off nothing is
    /// looked at or changed.
    fn wc_keeps(self: &Arc<Self>) -> bool {
        crate::wcnoback::on() && self.wc_card_only()
    }

    /// `wc_no_back` is on: whether what shaders write in this copy stays on
    /// the card, decided at the first declared write that can tell
    /// (`crate::wcnoback`'s rules), and from then on until it is spoiled.
    fn wc_card_only(self: &Arc<Self>) -> bool {
        use crate::wcnoback::{CARD_ONLY, NOT_WC, REFUSED, Refused, SMALL, UNKNOWN};
        let state = self.wcnb.load(Ordering::Relaxed);
        if state != UNKNOWN {
            crate::wcnoback::declared(state);
            return state == CARD_ONLY;
        }
        let (start, end) = (self.start as usize, (self.start + self.len) as usize);
        let settle = |state: u8| {
            let _ = self.wcnb.compare_exchange(UNKNOWN, state, Ordering::Relaxed, Ordering::Relaxed);
            crate::wcnoback::declared(state);
            false
        };
        if !crate::wcnoback::write_combined(start, end) {
            return settle(NOT_WC);
        }
        if self.len < crate::wcnoback::min_bytes() {
            return settle(SMALL);
        }
        let why = if self.card.is_none() || self.window || self.mapped || self.place.is_some() {
            Some(Refused::Kind)
        } else {
            match self.watched.load(Ordering::Relaxed) {
                // Not refreshed yet: asked again at the next write.
                0 => return false,
                NOT_WATCHED => Some(Refused::Unwatched),
                _ if crate::inplace::shown_bytes(start, end - start).is_some() => Some(Refused::Views),
                _ if self.lazy.load(Ordering::Relaxed) >= 2 => Some(Refused::Shared),
                _ => match others_hold(self.id, start, end) {
                    // The tables were busy: asked again at the next write.
                    None => return false,
                    Some(true) => Some(Refused::Shared),
                    Some(false) => None,
                },
            }
        };
        if let Some(why) = why {
            crate::wcnoback::refused(why);
            return settle(REFUSED);
        }
        // Only the dwords the title changes go up from here on: a title
        // write into a page does not take back what shaders wrote beside it.
        self.keep_stores();
        if self.wcnb.compare_exchange(UNKNOWN, CARD_ONLY, Ordering::Relaxed, Ordering::Relaxed).is_err() {
            return self.wcnb.load(Ordering::Relaxed) == CARD_ONLY;
        }
        crate::wcnoback::card_only(self, self.id, start, end);
        // A copy made over it since the look above: spoiled at once.
        if others_hold(self.id, start, end) != Some(false) {
            crate::wcnoback::copy_made(u64::MAX, start, end - start);
        }
        self.wcnb.load(Ordering::Relaxed) == CARD_ONLY
    }

    /// `wc_no_back`: another copy, a texture or a change of the memory met
    /// this one ([`crate::wcnoback`]): its shader writes are copied back
    /// again from the next one declared.
    pub(crate) fn wc_spoil(&self) {
        self.wcnb.store(crate::wcnoback::SPOILED, Ordering::Relaxed);
    }

    /// `unified_back` (`crate::memclass`): of a shader write of
    /// `[address, address + len)` (cut to the copy), the ranges still to be
    /// declared, so copied back; `None` with the switch at 0 (nothing is
    /// looked at: declared whole, as before). What it leaves out stays in
    /// the copy: the title's CPU does not see it.
    pub(crate) fn unified_pieces(self: &Arc<Self>, address: u64, len: u64) -> Option<Vec<(u64, u64)>> {
        use crate::memclass as m;
        let mode = m::mode();
        if mode == m::Mode::Off || len == 0 {
            return None;
        }
        let (pieces, whole) = self.unified_classes(address, len);
        let floor = mode == m::Mode::Set
            && m::floor_takes(
                m::wc_pieces(),
                &m::Facts {
                    card: self.card.is_some(),
                    window: self.window,
                    mapped: self.mapped,
                    len: self.len,
                    whole_wc: whole == Some(m::WC),
                },
                m::floor_bytes(),
            );
        let keep = if mode == m::Mode::Set { m::kept_now() } else { [true; m::COUNT] };
        let keep = &keep;
        let mut out: Vec<(u64, u64)> = Vec::with_capacity(pieces.len());
        let mut left_any = false;
        for (a, b, class) in pieces {
            let mut back = !m::leaves(mode, class, keep, floor);
            // The guards, for what the title's CPU could read (GPU read-only
            // memory the GPU cannot write on the console: its title bytes
            // are the console's).
            if !back && class != m::GPU_RO {
                if m::title_read(a, b) {
                    m::guarded(false, b - a);
                    back = true;
                } else if self.unified_shared(a, b) {
                    m::guarded(true, b - a);
                    back = true;
                }
            }
            m::declared(class, b - a, back);
            if back {
                match out.last_mut() {
                    Some(last) if last.1 == a => last.1 = b,
                    _ => out.push((a, b)),
                }
            } else if class != m::GPU_RO {
                left_any = true;
            }
        }
        m::range_looked(out.is_empty());
        if left_any {
            // From here on its refreshes are counted, and with
            // `unified_keep_stores` 1 a card copy sends only the dwords the
            // title changed (`Shadow::take_now`); at 0 a page the title
            // wrote goes up whole, as upstream (a reset to a value the copy
            // held before is sent).
            self.ub_left.store(true, Ordering::Release);
        }
        Some(out)
    }

    /// The memory classes of `[address, address + len)` (inside the copy),
    /// and the class of the whole copy if it has one. Looked up once per
    /// copy and change of the records (`crate::memclass::generation`).
    fn unified_classes(&self, address: u64, len: u64) -> (Vec<(u64, u64, usize)>, Option<usize>) {
        let generation = crate::memclass::generation();
        let mut known = self.ucls.load(Ordering::Relaxed);
        if known >> 8 != generation & (u64::MAX >> 8) || known & 0xff == 0 {
            let all = crate::memclass::pieces(self.start, self.len);
            let tag = match all[..] {
                [(_, _, class)] => class as u64 + 1,
                _ => MIXED,
            };
            known = (generation << 8) | tag;
            self.ucls.store(known, Ordering::Relaxed);
        }
        match known & 0xff {
            MIXED => (crate::memclass::pieces(address, len), None),
            tag => (vec![(address, address + len, tag as usize - 1)], Some(tag as usize - 1)),
        }
    }

    /// `unified_alias`: whether another host copy (and with `2` another
    /// address, through views of physical pages) holds some of `[a, b)`. A
    /// table that is busy counts as yes.
    fn unified_shared(&self, a: u64, b: u64) -> bool {
        match crate::memclass::alias_rule() {
            0 => false,
            1 => self.len < crate::memclass::alias_max() && others_hold(self.id, a as usize, b as usize) != Some(false),
            _ => {
                others_hold(self.id, a as usize, b as usize) != Some(false)
                    || crate::inplace::shown_bytes(a as usize, (b - a) as usize).is_some()
            }
        }
    }

    /// At submission, after the range's refresh: a submitted list's shaders
    /// write this range. Its bytes are kept to tell later what the GPU wrote:
    /// one snapshot per copy and submission, each byte taken once, when the
    /// first range holding it is declared (the world declares overlapping
    /// views of its 174 MB heap dozens of times, from different offsets: a
    /// snapshot grown to cover each was copied whole every time), in reused
    /// memory (fresh snapshots cost ~2.3 million page faults per world
    /// frame).
    pub(crate) fn writing(&self, address: usize, len: usize) {
        if self.place.is_some() {
            return;
        }
        if self.mapped {
            bar_windows::shader_write(self, address, len);
        }
        let range = (address, address + len);
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        // With the copy-back on its own thread: counted for this submission
        // (once), whether or not an earlier one still holds the range.
        if relay() {
            self.flights.lock().unwrap_or_else(|e| e.into_inner()).declare(range, PREPARED.load(Ordering::Relaxed));
        }
        // Dispatches declare the same ranges thousands of times.
        if pending.contains(&range) {
            return;
        }
        // In the card's memory: no snapshot. What shaders wrote is found on
        // the card (`Host::card_before` reads the declared ranges from the
        // lists).
        if self.card.is_some() {
            pending.push(range);
            self.has_pending.store(true, Ordering::Release);
            return;
        }
        // The parts no declared range holds yet: their bytes are taken now,
        // just after the range's refresh (a part declared earlier has not
        // been refreshed since, and keeps the bytes taken then).
        let mut parts = vec![self.inside(address, len)];
        for &(a, e) in pending.iter() {
            let (a, e) = self.inside(a, e - a);
            let mut rest = Vec::with_capacity(parts.len() + 1);
            for (from, to) in parts {
                if e <= from || a >= to {
                    rest.push((from, to));
                    continue;
                }
                if from < a {
                    rest.push((from, a));
                }
                if e < to {
                    rest.push((e, to));
                }
            }
            parts = rest;
        }
        pending.push(range);
        self.has_pending.store(true, Ordering::Release);
        let taken: usize = parts.iter().map(|&(from, to)| to.saturating_sub(from)).sum();
        BACK_CLASS[usize::from(!self.window)].fetch_add(taken as u64, Ordering::Relaxed);
        let total = self.len as usize;
        let mut before = self.before.lock().unwrap_or_else(|e| e.into_inner());
        let snapshot = before.get_or_insert_with(|| pooled(total));
        if keeps() {
            // Piece by piece, and only the pieces not known current. A
            // piece the part holds whole is current from now on; of a
            // piece it holds partly only the part's bytes are taken, as
            // without the switch, and it is taken again next time (the
            // rest of it may belong to a range declared earlier, whose
            // bytes stay as they were taken).
            let mut kept = self.kept.lock().unwrap_or_else(|e| e.into_inner());
            if kept.0.is_empty() {
                kept.0 = vec![false; self.pieces(0, total.max(1)).end];
            }
            for (from, to) in parts {
                if from >= to {
                    continue;
                }
                for piece in self.pieces(from, to) {
                    if kept.0[piece] {
                        continue;
                    }
                    let (lo, hi) = self.piece(piece);
                    let whole = from <= lo && hi <= to;
                    let (lo, hi) = (lo.max(from), hi.min(to));
                    // SAFETY: as below; `hi <= total`.
                    unsafe {
                        std::ptr::copy_nonoverlapping(self.data.add(lo), snapshot.as_mut_ptr().add(lo), hi - lo);
                    }
                    kept.0[piece] = whole;
                }
            }
            return;
        }
        if wide_back() {
            // Noted, and taken with the submission's other snapshots when
            // its refreshes are done (`take_snapshots`): the range is
            // declared from here on, so nothing changes its bytes before
            // then. The snapshot's memory stays where it is until the
            // range is done with (`copy_back_done`).
            let mut snaps = SNAPS.lock().unwrap_or_else(|e| e.into_inner());
            let (data, snapshot) = (self.data as usize, snapshot.as_mut_ptr() as usize);
            snaps.extend(parts.into_iter().filter(|&(from, to)| from < to).map(|(from, to)| (data + from, snapshot + from, to - from)));
            return;
        }
        for (from, to) in parts {
            if from < to {
                // SAFETY: the copy's mapping and the snapshot's allocation
                // (`pooled`) both hold `total` bytes, and `to <= total`.
                unsafe {
                    copy_wide(self.data.add(from), snapshot.as_mut_ptr().add(from), to - from);
                }
            }
        }
    }

    /// After the submission ran: copies the bytes its shaders wrote back
    /// into title memory (unmapped pages left alone), and only those: the
    /// title's threads write the same buffers while the GPU runs (its
    /// command memory shares the big GPU heap with what shaders write), and
    /// putting back the copy's older bytes there broke the title's own
    /// records (a fence list read as -1, title+0x4e9b54a). Returns the bytes
    /// written. The range must lie in ranges declared with
    /// [`Shadow::writing`] and not yet done: `Host::execute` passes the
    /// union of a submission's ranges, each byte once, then calls
    /// [`Shadow::copy_back_done`].
    pub(crate) fn copy_back(&self, address: usize, len: usize) -> usize {
        self.copy_back_with(address, len, None)
    }

    /// [`Shadow::copy_back`]; `found`, if given, is the pieces of the range
    /// that differ from the snapshot, found beforehand ([`find_all`]).
    pub(crate) fn copy_back_with(&self, address: usize, len: usize, found: Option<Vec<(usize, usize)>>) -> usize {
        if self.place.is_some() {
            return 0;
        }
        let snapshot = self.before.lock().unwrap_or_else(|e| e.into_inner());
        let mut written = 0;
        let (from, to) = self.inside(address, len);
        let start = self.start as usize;
        self.compared(from, to);
        if let Some(before) = &*snapshot
            && from < to
        {
            // SAFETY: `writing` set the snapshot's bytes of every declared
            // range, at the copy's offsets.
            let before = unsafe { std::slice::from_raw_parts(before.as_ptr().add(from), to - from) };
            // By 64 KiB piece: the copy compared with its bytes before the
            // submission (on several threads: gigabytes a frame, bound by
            // memory speed), title memory read only where the GPU wrote.
            #[cfg(feature = "diagnostics")]
            let scanning = std::time::Instant::now();
            let differing = match found {
                Some(found) => found,
                None => self.differing(from, to, before),
            };
            #[cfg(feature = "diagnostics")]
            let syncing = {
                use crate::copystat::{C, add};
                add(C::BackScanUs, scanning.elapsed().as_micros() as u64);
                add(C::BackDiffer, differing.len() as u64);
                std::time::Instant::now()
            };
            // Where the copy changes (the GPU wrote, and below the title's
            // bytes come in), a kept snapshot is no longer current.
            for &(at, n) in &differing {
                self.changed(at, at + n);
            }
            // Sized to each stretch read (`back_piece`): a zeroed 64 KiB per
            // range, most of whose ranges differ nowhere, was most of the
            // work for small ranges.
            let (mut title, mut mask, mut runs) = (Vec::new(), Vec::new(), Vec::new());
            for (at, n) in differing {
                // SAFETY: inside the mapping; only the submitting thread
                // writes it.
                let host = unsafe { std::slice::from_raw_parts_mut(self.data.add(at), n) };
                let old = &before[at - from..at - from + n];
                let read = |first: usize, title: &mut [u8]| crate::host::read_into((start + at + first) as *const u8, title);
                let Some((first, n)) = back_piece(host, old, &mut title, &mut mask, &mut runs, read) else {
                    continue;
                };
                // Title memory as read, beside it with the card's bytes put
                // in: only the dwords that differ are written.
                let was: Vec<u8> = title.iter().zip(&mask).map(|(now, changed)| now ^ changed).collect();
                if !runs.is_empty() {
                    written += put_changed(start + at + first, &was[..n], &title[..n]);
                }
            }
            // Our write shows as a title write at the copy's next refresh,
            // which copies those pages once more (some dozens of MB a
            // frame). Asking about the whole range here, to note them
            // current, cost more: 19-31 askings a frame over 110-174 MB of
            // view memory, each a walk of its guards.
            #[cfg(feature = "diagnostics")]
            crate::copystat::add(crate::copystat::C::BackSyncUs, syncing.elapsed().as_micros() as u64);
        }
        written
    }

    /// Offsets `[from, to)` of the copy are compared with the snapshot: for
    /// the frame line's counts.
    fn compared(&self, from: usize, to: usize) {
        #[cfg(feature = "diagnostics")]
        crate::copystat::add(crate::copystat::C::BackCompared, (to - from) as u64);
        let (bytes, ranges) = if self.window { (2, 5) } else { (3, 6) };
        BACK_CLASS[bytes].fetch_add((to - from) as u64, Ordering::Relaxed);
        BACK_CLASS[ranges].fetch_add(1, Ordering::Relaxed);
        if !self.window && self.len >= 1 << 20 {
            BACK_CLASS[4].fetch_add((to - from) as u64, Ordering::Relaxed);
        }
    }

    /// [`relay`]: the declared range `[address, address + len)` of a copy
    /// in the PC's memory is about to be looked through
    /// (`crate::shadow::find_all`) by the thread that settles: counted as
    /// [`Shadow::copy_back_with`] counts it.
    pub(crate) fn relay_compared(&self, address: usize, len: usize) {
        let (from, to) = self.inside(address, len);
        self.compared(from, to);
    }

    /// [`relay`], for a copy in the PC's memory: offsets `[at, at + n)`
    /// are a 64 KiB piece of a declared range that differed from the
    /// snapshot when it was looked through. What the card wrote there
    /// since the snapshot was last brought up goes into title memory, from
    /// the first to the last such byte, and into the snapshot, so that the
    /// next flight's merge finds only what the card writes from now on.
    /// The copy is read once and never written: a later flight's shaders
    /// may be writing it at this moment. Under the snapshot's lock, which
    /// [`Shadow::merge_under_writes`] holds while it reads title memory
    /// and puts the title's bytes into the copy and the snapshot: the two
    /// never see each other half done. `now` and `title` are scratch
    /// memory. Returns the bytes written to title memory.
    pub(crate) fn relay_merge(&self, at: usize, n: usize, now: &mut Vec<u8>, title: &mut Vec<u8>) -> usize {
        let start = self.start as usize;
        if self.card.is_some() || n == 0 || at + n > self.len as usize {
            return 0;
        }
        let mut snapshot = self.before.lock().unwrap_or_else(|e| e.into_inner());
        let Some(before) = snapshot.as_mut() else {
            return 0;
        };
        now.clear();
        now.reserve(n);
        // SAFETY: inside the copy's mapping (checked above), read into
        // room just reserved; the card may write the mapping meanwhile, and
        // each byte read is one it held at some moment.
        unsafe {
            std::ptr::copy_nonoverlapping(self.data.add(at), now.as_mut_ptr(), n);
            now.set_len(n);
        }
        // SAFETY: the snapshot's allocation holds the copy's length
        // (`writing`), and these offsets are in a range declared and not
        // done with, whose bytes it holds; nothing else touches them
        // without the lock held here.
        let held = unsafe { std::slice::from_raw_parts_mut(before.as_mut_ptr().add(at), n) };
        let Some(first) = first_difference(now, held) else {
            return 0;
        };
        let last = last_difference(now, held).unwrap_or(first);
        let (at, n) = (at + first, last + 1 - first);
        let (now, held) = (&now[first..=last], &mut held[first..=last]);
        title.clear();
        title.resize(n, 0);
        // Title memory not there: looked at again when the next flight
        // that declared the range lands (the snapshot stays as it is).
        if !crate::host::read_into((start + at) as *const u8, title) {
            return 0;
        }
        thread_local! {
            static MERGE_WAS: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
        }
        MERGE_WAS.with(|cell| {
            let mut was = cell.borrow_mut();
            was.clear();
            was.extend_from_slice(title);
            if !merge_piece(now, held, title) {
                return 0;
            }
            // `stretch_route` L: what lands, before it is put.
            crate::stretchroute::landing_put(self.id, start + at, &was, title);
            put_changed(start + at, &was, title)
        })
    }

    /// The 64 KiB pieces (cut at multiples of 64 KiB of title memory) of
    /// `[from, to)` of the copy that differ from `before` (the bytes from
    /// `from` on), as (offset, bytes) in order; compared on several threads
    /// when the range is big.
    fn differing(&self, from: usize, to: usize, before: &[u8]) -> Vec<(usize, usize)> {
        let differing_cut = |start: usize, from: usize, to: usize, threads: usize, i: usize| -> usize {
            if i == threads {
                return to;
            }
            let at = from + (to - from) / threads * i;
            at.saturating_sub(start.wrapping_add(at) % PIECE).max(from)
        };
        let (start, data) = (self.start as usize, self.data as usize);
        let scan = |a: usize, b: usize| -> Vec<(usize, usize)> {
            let mut found = Vec::new();
            let mut at = a;
            while at < b {
                let n = (PIECE - (start + at) % PIECE).min(b - at);
                // SAFETY: inside the mapping, which nothing writes while a
                // submission's results are compared.
                let host = unsafe { std::slice::from_raw_parts((data + at) as *const u8, n) };
                if host != &before[at - from..at - from + n] {
                    found.push((at, n));
                }
                at += n;
            }
            found
        };
        const PER_THREAD: usize = 16 << 20;
        let threads = ((to - from) / PER_THREAD).clamp(1, 8);
        if threads == 1 {
            return scan(from, to);
        }
        // Cut on piece boundaries, so that every thread sees whole pieces.
        let scan = &scan;
        std::thread::scope(|s| {
            let parts: Vec<_> = (0..threads)
                .map(|i| {
                    let a = differing_cut(start, from, to, threads, i);
                    let b = differing_cut(start, from, to, threads, i + 1);
                    s.spawn(move || if a < b { scan(a, b) } else { Vec::new() })
                })
                .collect();
            parts
                .into_iter()
                .flat_map(|part| match part.join() {
                    Ok(found) => found,
                    Err(panic) => std::panic::resume_unwind(panic),
                })
                .collect()
        })
    }

    /// After [`Shadow::copy_back`] of a submission's ranges: every submitted
    /// step that declared one of `ranges` (`(address, end)`, as declared) is
    /// done with it (one submission runs at a time), and the snapshot with
    /// the last range.
    ///
    /// With [`relay`] several submissions may hold a range: `ranges` are
    /// those of one of them (each once), and a range is done with when the
    /// last submission that declared it is ([`Flights`]).
    pub(crate) fn copy_back_done(&self, ranges: &[(usize, usize)]) {
        if self.place.is_some() {
            return;
        }
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        if relay() {
            let free = self.flights.lock().unwrap_or_else(|e| e.into_inner()).done(ranges);
            pending.retain(|r| free.binary_search(r).is_err());
        } else {
            pending.retain(|r| !ranges.contains(r));
        }
        self.has_pending.store(!pending.is_empty(), Ordering::Release);
        if !pending.is_empty() || self.card.is_some() {
            return;
        }
        if keeps() {
            // Kept for the next submission, if it is worth it (a megabyte
            // or more) and there is room.
            let mut kept = self.kept.lock().unwrap_or_else(|e| e.into_inner());
            if !kept.1 && self.len >= 1 << 20 {
                if KEPT_BYTES.fetch_add(self.len, Ordering::Relaxed) + self.len <= kept_most() {
                    kept.1 = true;
                } else {
                    KEPT_BYTES.fetch_sub(self.len, Ordering::Relaxed);
                }
            }
            if kept.1 {
                return;
            }
            // Given back: nothing of it is current next time. (The lock
            // on the pieces ends here: `copy_back` takes it while it holds
            // the snapshot's.)
            kept.0.clear();
        }
        if let Some(bytes) = self.before.lock().unwrap_or_else(|e| e.into_inner()).take() {
            give_back(bytes);
        }
    }

    /// The 64 KiB pieces (cut at multiples of 64 KiB of title memory, as
    /// [`Shadow::differing`] cuts them) that hold offsets `[from, to)` of
    /// the copy; `from < to`.
    fn pieces(&self, from: usize, to: usize) -> std::ops::Range<usize> {
        pieces_of(self.start as usize, from, to)
    }

    /// The offsets in the copy that piece `piece` holds.
    fn piece(&self, piece: usize) -> (usize, usize) {
        piece_at(self.start as usize, self.len as usize, piece)
    }

    /// The copy's bytes at offsets `[from, to)` change: a kept snapshot is
    /// not current there any more.
    fn changed(&self, from: usize, to: usize) {
        if !keeps() || from >= to {
            return;
        }
        let mut kept = self.kept.lock().unwrap_or_else(|e| e.into_inner());
        if kept.0.is_empty() {
            return;
        }
        for piece in self.pieces(from, to) {
            kept.0[piece] = false;
        }
    }

    /// Whether shaders of a submission not yet copied back may be writing
    /// the copy.
    pub(crate) fn writes_pending(&self) -> bool {
        self.has_pending.load(Ordering::Acquire)
            && !self.pending.lock().unwrap_or_else(|e| e.into_inner()).is_empty()
    }

    /// Whether one of those submissions may be writing in title memory
    /// `[from, to)`.
    pub(crate) fn writes_pending_in(&self, from: usize, to: usize) -> bool {
        self.has_pending.load(Ordering::Acquire)
            && self.pending.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|&(a, e)| a < to && e > from)
    }

    /// Whether the title wrote `[address, address + len)` since the copy
    /// last took it, whether or not shaders are still declared to write it
    /// (after a landing has emptied `pending`, [`Shadow::stale_under_writes`]
    /// says no whatever the title wrote). `crate::host::refresh_from_writers`
    /// asks it of a writer's bytes, which must be the title's where its
    /// shaders did not write.
    ///
    /// First the journal, as `stale_under_writes` asks it: no page of the
    /// range written since the copy took it, and that is the answer.
    /// Otherwise (a page written, or the journal cannot say) the bytes
    /// decide ([`Shadow::same_as_reference`]): title memory against what the
    /// copy holds as the title's.
    pub(crate) fn title_wrote_in(&self, address: usize, len: usize) -> TitleWrote {
        let (start, end) = (self.start as usize, (self.start + self.len) as usize);
        let (from, to) = (address.max(start), (address + len).min(end));
        if from >= to {
            return TitleWrote::Untouched;
        }
        let untouched = self.watched.load(Ordering::Relaxed) != NOT_WATCHED
            && crate::watch::asked(from, to).is_some_and(|(_, written)| {
                let copied = self.copied.lock().unwrap_or_else(|e| e.into_inner());
                stale_pages_in(start / PAGE, &copied.pages, from, to, &written).is_empty()
            });
        title_wrote_by(untouched, || self.same_as_reference(from, to))
    }

    /// Whether title memory `[from, to)` (inside the copy) is byte for byte
    /// what the copy holds as the title's bytes there: the CPU's side of a
    /// copy in the card's memory, the snapshot of the declared ranges for
    /// one in the PC's memory (whose mapping is what the card writes).
    /// Both take title memory when the copy is refreshed, the title's bytes
    /// put in under shader writes ([`Shadow::merge_under_writes`]), and what
    /// a landing puts into title memory ([`Shadow::card_merge_relay`],
    /// [`Shadow::relay_merge`]), under the locks taken here. `None` if it
    /// cannot tell: in place, no snapshot or a range no declared one holds
    /// (its bytes there are not the title's), title memory not readable.
    fn same_as_reference(&self, from: usize, to: usize) -> Option<bool> {
        if self.place.is_some() {
            return None;
        }
        let (at, n) = (from - self.start as usize, to - from);
        // (Before the locks below: `copy_back_done` takes `pending`'s, then
        // the snapshot's.)
        if self.card.is_none() {
            let declared = joined(self.pending.lock().unwrap_or_else(|e| e.into_inner()).clone());
            if !declared.iter().any(|&(a, e)| a <= from && to <= e) {
                return None;
            }
        }
        let mut title = vec![0u8; n];
        // As `merge_under_writes`: what lands or goes in under shader writes
        // waits until the compare is done.
        let _merging = self.merging.write().unwrap_or_else(|e| e.into_inner());
        let before = self.before.lock().unwrap_or_else(|e| e.into_inner());
        if !crate::host::read_into(from as *const u8, &mut title) {
            return None;
        }
        if self.card.is_some() {
            // SAFETY: inside the mapping (the caller cut the range to the
            // copy); what writes these bytes holds the locks held here, or
            // is this thread (a refresh).
            let held = unsafe { std::slice::from_raw_parts(self.data.add(at), n) };
            return Some(title == held);
        }
        // (Given back when the last declared range was done with.)
        let snapshot = before.as_ref()?;
        Some(snapshot.get(at..at + n)? == &title[..])
    }

    /// Title memory `[address, address + len)` was copied into this copy's
    /// buffer from another copy's, on the card, by the list sent ahead of
    /// submission `number`, done when the host's fence reaches `done`
    /// (`crate::host::refresh_from_writers`).
    ///
    /// In the card's memory: the CPU's side keeps the bytes from before, so a
    /// refresh that sends only what changed against it could leave the
    /// card's bytes where the title has others. The next refresh of any of it
    /// copies it from title memory and sends it whole ([`Shadow::update`]).
    /// (What the CPU sends goes up on the card behind the copy: no hold.)
    ///
    /// In the PC's memory (a window outside buffers, as in the game): the
    /// mapping is what the card reads and what a refresh writes on the CPU.
    /// A refresh leaves the bytes alone ([`Shadow::held_in`]) while the copy
    /// has not run, or submission `number`'s draws may still read it (the
    /// fence has not reached `done`: a CPU write now would be overwritten by
    /// the older bytes of the copy, or seen by those draws), and while a
    /// flight from before `number` that writes them through another copy is
    /// in the air or being landed (title memory is the older one there).
    /// Flights of `number` and later do not hold it: a submission that reads
    /// the bytes while they are in the air is under their writes and gets
    /// them copied again. Then the next refresh takes them whole.
    ///
    /// Each byte keeps the copy that wrote it last: a new mark takes its
    /// bytes out of older ones, whose other bytes keep their own copy's fence
    /// and submission (a neighbour copied again and again does not hold a
    /// piece copied once).
    pub(crate) fn card_ahead(&self, address: usize, len: usize, done: u64, number: u64) {
        if len == 0 {
            return;
        }
        let mut ahead = AHEAD.lock().unwrap_or_else(|e| e.into_inner());
        let marks = match ahead.iter_mut().position(|(id, _)| *id == self.id) {
            Some(at) => &mut ahead[at].1,
            None => {
                ahead.push((self.id, Vec::new()));
                &mut ahead.last_mut().expect("just pushed").1
            }
        };
        mark_over(marks, (address, address + len, done, number));
        AHEAD_COUNT.store(ahead.len() as u64, Ordering::Release);
        self.ahead.store(true, Ordering::Release);
    }

    /// Of [`Shadow::card_ahead`]'s ranges, whether one meets `[from, to)`.
    /// One relaxed load of the copy's own flag when it has none (set under
    /// the table's lock by the submitting thread; refreshes that could see
    /// it are of later submissions, behind the submission lock).
    fn ahead_in(&self, from: usize, to: usize) -> bool {
        self.ahead.load(Ordering::Relaxed)
            && AHEAD
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .any(|(id, marks)| *id == self.id && marks.iter().any(|m| m.0 < to && from < m.1))
    }

    /// Of [`Shadow::card_ahead`]'s ranges of a copy, the parts in `[from, to)`
    /// a refresh leaves alone (`crate::host::from_writers_held`).
    fn held_in(&self, from: usize, to: usize) -> Vec<(usize, usize)> {
        self.held_in_with(crate::host::refresh_from_writers_mode() == 2, from, to)
    }

    fn held_in_with(&self, mode2: bool, from: usize, to: usize) -> Vec<(usize, usize)> {
        let has_ahead = self.ahead.load(Ordering::Relaxed);
        let on_card = self.card.is_some();
        if !mode2 {
            if !has_ahead || on_card {
                return Vec::new();
            }
        } else if !has_ahead && on_card {
            return Vec::new();
        }
        let mut held = if mode2 && !on_card {
            crate::host::planned_from_writers_in(self.id, from, to)
        } else {
            Vec::new()
        };
        if !has_ahead {
            return held;
        }
        let marks: Vec<(usize, usize, u64, u64)> = {
            let ahead = AHEAD.lock().unwrap_or_else(|e| e.into_inner());
            ahead
                .iter()
                .filter(|(id, _)| *id == self.id)
                .flat_map(|(_, marks)| marks.iter())
                .filter(|m| m.0 < to && from < m.1)
                .copied()
                .collect()
        };
        let now = PREPARED.load(Ordering::Relaxed);
        // (The line's lock outside the table's.)
        for (a, e, done, number) in marks {
            let Some(by) = crate::host::from_writers_held(done, number, a, e, self.id, now) else {
                continue;
            };
            // Copies in card memory upload queue-ordered on the card (by == 0
            // is safe); only unlanded older flights (by == 1) hold them.
            if on_card && by != 1 {
                continue;
            }
            AHEAD_STATS[by as usize].fetch_add(1, Ordering::Relaxed);
            AHEAD_STATS[2].fetch_add((e.min(to) - a.max(from)) as u64, Ordering::Relaxed);
            AHEAD_STATS[4].fetch_max(now.saturating_sub(number), Ordering::Relaxed);
            held.push((a.max(from), e.min(to)));
        }
        held
    }

    /// [`Shadow::card_ahead`]'s ranges in `[from, to)` outside `busy` (shaders
    /// write them, or [`Shadow::held_in`]), copied from title memory and sent
    /// whole; the rest stays marked, and a copy with none left is out of the
    /// table. The bytes copied.
    fn resend_ahead(&self, from: usize, to: usize, busy: &[(usize, usize)]) -> usize {
        if !self.ahead.load(Ordering::Relaxed) {
            return 0;
        }
        let taken = {
            let mut ahead = AHEAD.lock().unwrap_or_else(|e| e.into_inner());
            let Some(at) = ahead.iter().position(|(id, _)| *id == self.id) else {
                self.ahead.store(false, Ordering::Release);
                return 0;
            };
            let mut taken = Vec::new();
            let mut left = Vec::new();
            for (a, e, done, number) in std::mem::take(&mut ahead[at].1) {
                let (took, kept) = take_ahead(&[(a, e)], from, to, busy);
                if !took.is_empty() && self.card.is_none() {
                    crate::host::fence_let_go(done);
                }
                taken.extend(took);
                left.extend(kept.into_iter().map(|(a, e)| (a, e, done, number)));
            }
            if left.is_empty() {
                ahead.swap_remove(at);
                AHEAD_COUNT.store(ahead.len() as u64, Ordering::Release);
                self.ahead.store(false, Ordering::Release);
            } else {
                ahead[at].1 = left;
            }
            taken
        };
        AHEAD_STATS[3].fetch_add(taken.len() as u64, Ordering::Relaxed);
        // `stretch_route` L: title bytes over what the card copied in.
        if crate::stretchroute::on() {
            for &(a, e) in &taken {
                crate::stretchroute::gave(crate::stretchroute::RESEND, self.id, a, e, 0, crate::stretchroute::Src::Title);
            }
        }
        taken.into_iter().map(|(a, e)| self.copy(a, e)).sum()
    }

    /// Whether [`AHEAD`] holds any of this copy (tests).
    #[cfg(test)]
    fn ahead_marked(&self) -> bool {
        self.ahead.load(Ordering::Relaxed)
    }

    /// Whether [`Shadow::update`] of `[address, address + len)` would leave
    /// title bytes behind: a range shaders may be writing holds a page the
    /// title wrote since the copy last took it. The answer comes from the
    /// write-watch journal alone, as the submission's one asking left it
    /// (`crate::watch::asked`); where the journal cannot say (memory not
    /// write-watched, a range not asked about) it is yes. A page the copy
    /// never took whole counts as written if the title ever wrote it.
    ///
    /// For submissions sent to the card without a wait
    /// (`crate::host::late`): the ranges are those of flights in the air,
    /// which are then settled before this refresh.
    pub(crate) fn stale_under_writes(&self, address: usize, len: usize) -> bool {
        let (start, end) = (self.start as usize, (self.start + self.len) as usize);
        let (from, to) = (address.max(start), (address + len).min(end));
        if from >= to || !self.has_pending.load(Ordering::Acquire) {
            return false;
        }
        let busy: Vec<(usize, usize)> = self
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|&&(a, e)| a < to && e > from)
            .map(|&(a, e)| (a.max(from), e.min(to)))
            .collect();
        let busy = tile_lists_kept(busy, false);
        if busy.is_empty() {
            return false;
        }
        if self.watched.load(Ordering::Relaxed) == NOT_WATCHED {
            return true;
        }
        let base = start / PAGE;
        let copied = self.copied.lock().unwrap_or_else(|e| e.into_inner());
        busy.into_iter().any(|(a, e)| match crate::watch::asked(a, e) {
            Some((_, written)) => !stale_pages_in(base, &copied.pages, a, e, &written).is_empty(),
            None => true,
        })
    }

    /// Where [`Shadow::stale_under_writes`] says yes: puts the bytes the
    /// title changed into the copy, in the ranges shaders may be writing,
    /// and only those bytes, so that what the shaders write beside them
    /// stays (`crate::host::late_exact`). For each page of such a range
    /// that the title wrote since the copy last took it, title memory as
    /// it is now is compared with what the copy held when the range was
    /// given to the shaders: the copy's CPU side for a copy in the card's
    /// memory (the changed runs go up before the next submission, each a
    /// copy of its own bytes, `runs_left` of them at most), the snapshot
    /// for the others (the changed bytes go into the copy and into the
    /// snapshot, so the compare after the card ran takes them for the
    /// title's and not the shaders').
    ///
    /// Whether the caller must still settle the flights: the journal
    /// cannot say what was written, a snapshot is missing, or `runs_left`
    /// ran out. Pages done before that stay done.
    pub(crate) fn merge_under_writes(&self, address: usize, len: usize, runs_left: &mut usize) -> bool {
        let (start, end) = (self.start as usize, (self.start + self.len) as usize);
        let (from, to) = (address.max(start), (address + len).min(end));
        if from >= to || !self.has_pending.load(Ordering::Acquire) {
            return false;
        }
        let busy: Vec<(usize, usize)> = self
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|&&(a, e)| a < to && e > from)
            .map(|&(a, e)| (a.max(from), e.min(to)))
            .collect();
        let busy = tile_lists_kept(busy, true);
        if busy.is_empty() {
            return false;
        }
        if self.watched.load(Ordering::Relaxed) == NOT_WATCHED {
            note_stale(0);
            return true;
        }
        // `stretch_route` A' and L (switch off: none, nothing looked at).
        let route = crate::stretchroute::MergeCtx::new(self.id, from, to);
        let route = route.as_ref();
        // The declared ranges overlap (views of the title's whole heap from
        // dozens of offsets): as one range each page is asked about and
        // compared once. Every byte of it is in a declared range, and of a
        // copy in the PC's memory in the snapshot.
        let busy = if crate::watch::light() { joined(busy) } else { busy };
        let base = start / PAGE;
        for (a, e) in busy {
            // As the refresh itself asks (`update_free`): the journal if
            // the submission's asking covered the range, else the kernel,
            // else the guards. The journal alone said nothing for copies
            // of view memory, which is guarded and not write-watched, and
            // those were all of run 99's cases: the flights were settled
            // 4-5 times a frame for "0 pages looked at".
            let Some((now, written)) = crate::watch::writes(a, e, true) else {
                note_stale(1);
                return true;
            };
            let stale: Vec<usize> = {
                let copied = self.copied.lock().unwrap_or_else(|e| e.into_inner());
                stale_pages_in(base, &copied.pages, a, e, &written)
            };
            if stale.is_empty() {
                continue;
            }
            // Title bytes about to go in under the card's over the title's
            // GPU-made tile lists (`crate::tile_lists`; with `keep` they
            // were taken out of `busy` above).
            if stale.iter().any(|&page| {
                !crate::tile_lists::owned_in((page * PAGE).max(a), ((page + 1) * PAGE).min(e)).is_empty()
            }) {
                crate::tile_lists::add(crate::tile_lists::C::Under, 1);
            }
            // The lock of the copy's reference (the snapshot, or the
            // CPU's side of a copy in the card's memory), from before
            // title memory is read until the title's bytes are in: with
            // the copy-back on its own thread ([`relay`]) that thread
            // puts what the card wrote into title memory and into the
            // reference under the same lock, and a page read before
            // such a merge and compared after it would take the card's
            // bytes for the title's.
            let merging = self.merging.write().unwrap_or_else(|e| e.into_inner());
            let mut before = self.before.lock().unwrap_or_else(|e| e.into_inner());
            let held = if self.card.is_some() {
                self.data as usize
            } else {
                before.as_mut().map_or(0, |snapshot| snapshot.as_mut_ptr() as usize)
            };
            if held == 0 {
                note_stale(3);
                return true;
            }
            // A page's part in the range, compared and put in: the runs it
            // changed; unread if the page is not there (left as it is, and
            // looked at again next time), or over if it had too many.
            enum PageMerge {
                Unread,
                Over,
                Merged(Vec<(usize, usize)>, u64),
            }
            struct UnderSlots(Vec<std::cell::UnsafeCell<PageMerge>>);
            // SAFETY: each worker writes exclusively to its own index `i`.
            unsafe impl Sync for UnderSlots {}
            impl UnderSlots {
                unsafe fn write(&self, index: usize, value: PageMerge) {
                    // SAFETY: caller guarantees exclusive access to `index`.
                    unsafe { *self.0[index].get() = value };
                }
            }
            let left = std::sync::atomic::AtomicI64::new(*runs_left as i64);
            let over = std::sync::atomic::AtomicBool::new(false);
            let done = UnderSlots((0..stale.len()).map(|_| std::cell::UnsafeCell::new(PageMerge::Unread)).collect());
            let page_of = |i: usize| -> (usize, usize) { ((stale[i] * PAGE).max(a), ((stale[i] + 1) * PAGE).min(e)) };
            let one = |i: usize| {
                let (lo, hi) = page_of(i);
                if lo < hi && !over.load(Ordering::Relaxed) {
                    // SAFETY: the reference holds the copy's bytes at the
                    // copy's offsets, and these are in a declared range; the
                    // locks held above keep out what else writes them, and
                    // no two pages are the same.
                    let outcome = match unsafe { self.merge_page_under_writes(lo, hi - lo, held as *mut u8, &left, route) } {
                        Ok(Some((runs, bytes))) => PageMerge::Merged(runs, bytes),
                        Ok(None) => PageMerge::Unread,
                        Err(()) => {
                            over.store(true, Ordering::Relaxed);
                            PageMerge::Over
                        }
                    };
                    // SAFETY: index `i` is written exclusively by this worker.
                    unsafe { done.write(i, outcome) };
                }
            };
            // (Not on the threads of `wide`: the thread that waits there
            // takes whatever work comes, and a landing's takes the lock.)
            if stale.len() > 2 && under_wide() {
                crate::land::each_under(stale.len(), &one);
            } else {
                (0..stale.len()).for_each(one);
            }
            *runs_left = left.into_inner().max(0) as usize;
            let done: Vec<PageMerge> = done.0.into_iter().map(std::cell::UnsafeCell::into_inner).collect();
            let mut total_runs = 0usize;
            for entry in &done {
                if let PageMerge::Merged(runs, _) = entry {
                    total_runs += runs.len();
                }
            }
            if total_runs > 0
                && let Some(card) = &self.card
            {
                if crate::perf::under_lockfree() {
                    // All pages' runs under one take of the list's lock
                    // (`VICTORY_UNDER_LOCKFREE`, after trustno1-coder/
                    // VIctory-NVIDIA#1400; =0: a take for each page).
                    let mut dirty = card.dirty.lock().unwrap_or_else(|e| e.into_inner());
                    dirty.reserve(total_runs);
                    for (i, entry) in done.iter().enumerate() {
                        let PageMerge::Merged(runs, _) = entry else {
                            continue;
                        };
                        if runs.is_empty() {
                            continue;
                        }
                        let base_off = (stale[i] * PAGE).max(a) - start;
                        push_dirty_runs(&mut dirty, runs.iter().map(|&(r, m)| (base_off + r, base_off + r + m)));
                    }
                    // (Under the lock: what takes the list sees it or finds it set,
                    // as in `card_changed_runs`.)
                    let was = card.touched.swap(true, Ordering::AcqRel);
                    if !was
                        && changed_kept()
                        && let Some(me) = card.me.get()
                    {
                        CHANGED.lock().unwrap_or_else(|e| e.into_inner()).push(me.clone());
                    }
                } else {
                    for (i, entry) in done.iter().enumerate() {
                        if let PageMerge::Merged(runs, _) = entry {
                            let base_off = (stale[i] * PAGE).max(a) - start;
                            self.card_changed_runs(runs.iter().map(|&(r, m)| (base_off + r, base_off + r + m)));
                        }
                    }
                }
            }
            drop(before);
            drop(merging);
            // Title bytes went in under a range more than one flight in the
            // air declared: the class whose pieces are captured at each
            // flight's end (`VICTORY_FLIGHT_CAPTURE`).
            if total_runs > 0 && self.card.is_some() && crate::host::flight_capture_on() && self.flights_share(a, e) {
                self.capture_mark(crate::host::coarse_ms());
            }
            let mut pages_read = 0u64;
            let mut total_bytes = 0u64;
            {
                let mut copied = self.copied.lock().unwrap_or_else(|e| e.into_inner());
                for (i, entry) in done.iter().enumerate() {
                    match entry {
                        PageMerge::Unread => continue,
                        PageMerge::Over => {
                            pages_read += 1;
                            continue;
                        }
                        PageMerge::Merged(_, bytes) => {
                            pages_read += 1;
                            total_bytes += *bytes;
                        }
                    }
                    let (lo, hi) = ((stale[i] * PAGE).max(a), ((stale[i] + 1) * PAGE).min(e));
                    // Taken, if the range holds all of the page that is in the
                    // copy; else the rest of it is the refresh's, which notes
                    // only whole pages, and the page is looked at again.
                    if lo < hi && (stale[i] * PAGE).max(start) >= a && ((stale[i] + 1) * PAGE).min(end) <= e
                        && let Some(at) = copied.pages.get_mut(stale[i] - base)
                    {
                        *at = now;
                    }
                }
            }
            if pages_read > 0 {
                MERGED[0].fetch_add(pages_read, Ordering::Relaxed);
            }
            if total_runs > 0 {
                MERGED[1].fetch_add(total_runs as u64, Ordering::Relaxed);
            }
            if total_bytes > 0 {
                MERGED[2].fetch_add(total_bytes, Ordering::Relaxed);
            }
            drop(done);
            if over.into_inner() {
                note_stale(2);
                return true;
            }
        }
        false
    }

    /// Of [`Shadow::merge_under_writes`]: title memory `[lo, lo + n)`, in one
    /// page, compared with the reference, which begins at `held`, and put in.
    /// The runs that changed and their total bytes, none if it cannot be read,
    /// and an error if there were more to copy one by one than `left`.
    ///
    /// # Safety
    /// The reference holds the copy's length, and nothing else writes these
    /// bytes of it during the call.
    unsafe fn merge_page_under_writes(
        &self,
        lo: usize,
        n: usize,
        held: *mut u8,
        left: &std::sync::atomic::AtomicI64,
        route: Option<&crate::stretchroute::MergeCtx>,
    ) -> Result<Option<(Vec<(usize, usize)>, u64)>, ()> {
        thread_local! {
            static TITLE: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
        }
        TITLE.with_borrow_mut(|title| {
            title.resize(PAGE, 0);
            let title = &mut title[..n];
            if !crate::host::read_into(lo as *const u8, title) {
                return Ok(None);
            }
            let at = lo - self.start as usize;
            // SAFETY: the caller's.
            let held = unsafe { std::slice::from_raw_parts_mut(held.add(at), n) };
            if self.card.is_some() {
                // Whole words go up as pairs, all of them in one
                // dispatch: only what is a copy of its own counts.
                let words_under = crate::host::words_under();
                let runs = if words_under { word_runs(lo, title, held) } else { changed_runs(title, held) };
                let copies = if words_under {
                    runs.iter().filter(|&&(r, m)| !crate::host::goes_as_words(at + r, m)).count() as i64
                } else {
                    runs.len() as i64
                };
                if copies > 0 && left.fetch_sub(copies, Ordering::Relaxed) < copies {
                    return Err(());
                }
                // `stretch_route`: before they go in (the CPU's side is
                // what the copy held).
                if let Some(route) = route {
                    route.page(lo, &runs, held, title);
                }
                let was = (!runs.is_empty() && crate::host::upcheck::on()).then(|| held.to_vec());
                let mut bytes = 0u64;
                for &(r, m) in &runs {
                    held[r..r + m].copy_from_slice(&title[r..r + m]);
                    bytes += m as u64;
                }
                if let Some(was) = was {
                    crate::host::upcheck::note(self.id, at, &was, held);
                }
                return Ok(Some((runs, bytes)));
            }
            let runs = changed_runs(title, held);
            // `stretch_route`: before they go in, against the copy's
            // mapping as it is now.
            if let Some(route) = route
                && !runs.is_empty()
            {
                // SAFETY: inside the copy's mapping; read once (the card may
                // be writing beside these bytes).
                let old = unsafe { std::slice::from_raw_parts(self.data.add(at).cast_const(), n) };
                route.page(lo, &runs, old, title);
            }
            let mut bytes = 0u64;
            for &(r, m) in &runs {
                // SAFETY: inside the copy's mapping. The card may be
                // writing the copy beside these bytes; they are
                // written here and nothing around them.
                unsafe { std::ptr::copy_nonoverlapping(title.as_ptr().add(r), self.data.add(at + r), m) };
                held[r..r + m].copy_from_slice(&title[r..r + m]);
                bytes += m as u64;
            }
            Ok(Some((runs, bytes)))
        })
    }

    /// `stretch_route` L: a refresh step of `[address, address + len)` in
    /// the submission `snap` stands for: what it gives the copy is title
    /// memory there, less the ranges its own flights declared (left alone by
    /// the refresh: the card's bytes). In place: nothing (the card reads
    /// title memory itself).
    pub(crate) fn stretch_refresh(&self, snap: &crate::stretchroute::Snap, address: usize, len: usize) {
        let (start, end) = (self.start as usize, (self.start + self.len) as usize);
        let (from, to) = (address.max(start), (address + len).min(end));
        if from >= to
            || self.place.is_some()
            || !snap.touches(from, to)
            || crate::stretchroute::seen_lately(crate::stretchroute::STEP, self.id, 0, snap.stamp(), from, to)
        {
            return;
        }
        let give = |a: usize, b: usize| {
            crate::stretchroute::gave_in(snap, crate::stretchroute::REFRESH, self.id, a, b, 0, crate::stretchroute::Src::Title);
        };
        if !self.has_pending.load(Ordering::Acquire) {
            give(from, to);
            return;
        }
        let mut busy: Vec<(usize, usize)> = self
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .copied()
            .filter(|&(a, e)| a < to && e > from)
            .collect();
        busy.sort_unstable();
        let mut at = from;
        for (a, e) in busy {
            if a > at {
                give(at, a.min(to));
            }
            at = at.max(e);
        }
        if at < to {
            give(at, to);
        }
    }

    /// At submission: copies what changed of `[address, address + len)`
    /// since it was last copied (all of it if the memory is not
    /// write-watched). Returns the bytes copied.
    pub(crate) fn update(&self, address: usize, len: usize) -> usize {
        // In place: the card reads title memory itself.
        if self.place.is_some() {
            return 0;
        }
        let (start, end) = (self.start as usize, (self.start + self.len) as usize);
        let (from, to) = (address.max(start), (address + len).min(end));
        if from >= to {
            return 0;
        }
        // The title's GPU-made tile lists in a copy shaders wrote
        // (`crate::tile_lists`): counted, and with `keep` left out as the
        // ranges shaders are writing are.
        let owned = if self.written.load(Ordering::Relaxed) {
            crate::tile_lists::owned_in(from, to)
        } else {
            Vec::new()
        };
        if owned.is_empty() {
            return self.update_around(from, to, &[]);
        }
        let keep = crate::tile_lists::keeps();
        let bytes = self.update_around(from, to, if keep { &owned } else { &[] });
        use crate::tile_lists::{C, add};
        add(C::Asks, 1);
        if keep {
            add(C::Kept, 1);
        }
        if bytes > 0 {
            add(C::Copied, 1);
            add(C::Bytes, bytes as u64);
        }
        bytes
    }

    /// [`Shadow::update`] of `[from, to)` (inside the copy), leaving out
    /// `kept` as well as the ranges shaders are writing.
    fn update_around(&self, from: usize, to: usize, kept: &[(usize, usize)]) -> usize {
        let mut busy: Vec<(usize, usize)> = if self.has_pending.load(Ordering::Acquire) {
            self.pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .copied()
                .filter(|&(a, e)| a < to && e > from)
                .collect()
        } else {
            Vec::new()
        };
        // Bytes another copy's flights still write that the card copied in
        // ([`Shadow::card_ahead`]): left alone as these are.
        busy.extend(self.held_in(from, to));
        busy.extend_from_slice(kept);
        if !busy.is_empty() {
            // Around ranges shaders are writing: the gaps, each as below
            // (in the world most submissions have such ranges; copying the
            // gaps whole cost ~1 s per frame).
            busy.sort_unstable();
            let (mut at, mut bytes) = (from, 0);
            for &(a, e) in &busy {
                if a > at {
                    bytes += self.update_free(at, a);
                }
                at = at.max(e);
            }
            if at < to {
                bytes += self.update_free(at, to);
            }
            return bytes + self.resend_ahead(from, to, &busy);
        }
        self.update_free(from, to) + self.resend_ahead(from, to, &[])
    }

    /// Whether [`Shadow::update`] of `[address, address + len)` would copy
    /// nothing, and knows it without asking anything
    /// (`crate::watch::nothing_new`). `false` if it would have to ask.
    pub(crate) fn nothing_new(&self, address: usize, len: usize) -> bool {
        if self.place.is_some() {
            return true;
        }
        let (start, end) = (self.start as usize, (self.start + self.len) as usize);
        let (from, to) = (address.max(start), (address + len).min(end));
        if from >= to {
            return true;
        }
        if !matches!(self.watched.load(Ordering::Relaxed), 1 | GUARDED) || self.ahead_in(from, to) {
            return false;
        }
        // Around ranges shaders are writing the refresh asks gap by gap.
        if self.has_pending.load(Ordering::Acquire)
            && self.pending.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|&(a, e)| a < to && e > from)
        {
            return false;
        }
        let copied = self.copied.lock().unwrap_or_else(|e| e.into_inner());
        let memo = crate::watch::light() && crate::perf::range_memo();
        let (slots, by_memo) = copied.ranged_parts(from, to, memo);
        let same = crate::watch::nothing_new(from, to, start / PAGE, &copied.pages, slots.max(by_memo));
        // Known by the memo alone: the slots would have had it refreshed.
        if same && by_memo > slots && !crate::watch::nothing_new(from, to, start / PAGE, &copied.pages, slots) {
            memo_served(to - from);
        }
        #[cfg(feature = "diagnostics")]
        if same {
            use crate::copystat::{C, add};
            add(C::Checked, (to - from) as u64);
            add(C::Unchanged, (to - from) as u64);
        }
        same
    }

    /// [`Shadow::nothing_new`] up to the journal: what it asks of the copy's
    /// own locks, taken and let go before the journal is read.
    fn nothing_new_snap(&self, address: usize, len: usize) -> CopySnap {
        if self.place.is_some() {
            return CopySnap::Skip;
        }
        let (start, end) = (self.start as usize, (self.start + self.len) as usize);
        let (from, to) = (address.max(start), (address + len).min(end));
        if from >= to {
            return CopySnap::Skip;
        }
        if !matches!(self.watched.load(Ordering::Relaxed), 1 | GUARDED) || self.ahead_in(from, to) {
            return CopySnap::Update;
        }
        if self.has_pending.load(Ordering::Acquire)
            && self.pending.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|&(a, e)| a < to && e > from)
        {
            return CopySnap::Update;
        }
        let copied = self.copied.lock().unwrap_or_else(|e| e.into_inner());
        let base = start / PAGE;
        let (first, last) = (from / PAGE, to.div_ceil(PAGE));
        let Some(taken) = first.checked_sub(base).and_then(|at| copied.pages.get(at..last - base)) else {
            return CopySnap::Update;
        };
        let memo = crate::watch::light() && crate::perf::range_memo();
        let (slots, by_memo) = copied.ranged_parts(from, to, memo);
        let ranged = slots.max(by_memo);
        let (mut min_taken, mut max_taken) = (u64::MAX, 0u64);
        // Whether the slots alone would have had a page never taken: the
        // memo alone keeps it from the refresh, if the journal agrees.
        let mut memo_alone = false;
        for &at in taken {
            let effective = at.max(ranged);
            if effective == 0 {
                return CopySnap::Update;
            }
            memo_alone |= at.max(slots) == 0;
            min_taken = min_taken.min(effective);
            max_taken = max_taken.max(effective);
        }
        if min_taken == u64::MAX {
            return CopySnap::Update;
        }
        CopySnap::Check { from, to, min_taken, exact: min_taken == max_taken, memo_alone }
    }

    /// [`Shadow::update`] of `[from, to)` (inside the buffer) where no
    /// shader writes.
    fn update_free(&self, from: usize, to: usize) -> usize {
        if self.watched.load(Ordering::Relaxed) != NOT_WATCHED {
            // `prep_split`: a refresh's asking, timed by call.
            let asking = crate::prepsplit::any(crate::prepsplit::any::REFRESH_ASK);
            let asked = crate::watch::writes(from, to, true);
            drop(asking);
            if let Some((now, written)) = asked {
                // (A range whose blocks rest after a write has no guard now.)
                let guarded = crate::watch::guarded(from, to) || self.watched.load(Ordering::Relaxed) == GUARDED;
                self.watched.store(if guarded { GUARDED } else { 1 }, Ordering::Relaxed);
                let copied = self.copy_stale(from, to, now, &written);
                self.refresh_check(from, to);
                #[cfg(feature = "diagnostics")]
                {
                    use crate::copystat::{C, add};
                    add(C::Checked, (to - from) as u64);
                    add(C::Unchanged, (to - from).saturating_sub(copied) as u64);
                }
                return copied;
            }
            self.watched.store(NOT_WATCHED, Ordering::Relaxed);
        }
        #[cfg(feature = "diagnostics")]
        crate::copystat::add(crate::copystat::C::WholeBytes, (to - from) as u64);
        #[cfg(feature = "diagnostics")]
        let started = std::time::Instant::now();
        self.copy(from, to);
        #[cfg(feature = "diagnostics")]
        crate::copystat::whole(from, to - from, started.elapsed().as_micros() as u64);
        to - from
    }

    /// Diagnostic (`VICTORY_REFRESH_CHECK=1`; off by default): after a
    /// refresh of `[from, to)` that trusted the write watch or the guards,
    /// the first 256 bytes of every 64 KiB block of it are read from title
    /// memory and compared with the copy. A block that differs on three
    /// refreshes in a row was changed with nothing to tell of it (a write
    /// through another view of its pages, as DirectStorage's page
    /// destinations make) and the card reads old bytes there: said with
    /// the copy and the address. One that differs once is a write of the
    /// title's that arrived between the refresh and the look.
    fn refresh_check(&self, from: usize, to: usize) {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if !*ON.get_or_init(|| std::env::var_os("VICTORY_REFRESH_CHECK").is_some_and(|v| v == "1")) || bar_windows::no_refresh_check(self) {
            return;
        }
        const SAMPLE: usize = 256;
        // Blocks found differing: how many refreshes in a row.
        static DIFFERING: Mutex<Option<std::collections::HashMap<usize, u32>>> = Mutex::new(None);
        static SAID: AtomicU64 = AtomicU64::new(0);
        let start = self.start as usize;
        let mut title = [0u8; SAMPLE];
        let mut at = from;
        while at < to {
            let n = SAMPLE.min(to - at);
            if crate::host::read_into(at as *const u8, &mut title[..n]) {
                // SAFETY: `[from, to)` lies inside the buffer (`update`),
                // so these bytes are inside the copy's mapping.
                let copy = unsafe { std::slice::from_raw_parts(self.data.add(at - start).cast_const(), n) };
                let mut map = DIFFERING.lock().unwrap_or_else(|e| e.into_inner());
                let map = map.get_or_insert_with(Default::default);
                if copy == &title[..n] {
                    map.remove(&at);
                } else {
                    let times = map.entry(at).or_insert(0);
                    *times += 1;
                    if *times == 3 {
                        let said = SAID.fetch_add(1, Ordering::Relaxed) + 1;
                        if said <= 64 || said.is_power_of_two() {
                            tracing::warn!(
                                said,
                                copy = self.id,
                                copy_start = format_args!("{start:#x}"),
                                copy_bytes = self.len,
                                address = format_args!("{at:#x}"),
                                refreshed = format_args!("{from:#x}..{to:#x}"),
                                on_the_card = self.card.is_some(),
                                window = self.window,
                                "a host copy of title memory is stale after its refresh, three times in a row:                                  the memory changed with nothing to tell of it (VICTORY_REFRESH_CHECK=1)"
                            );
                        }
                    }
                }
            }
            // The first bytes of the next 64 KiB block.
            at = (at / PAGE + 1) * PAGE;
        }
    }

    /// Copies the pages of `[from, to)` written after their last copy
    /// (`written`: last writes by page, in page order; `now`: this
    /// asking), whole pages within the buffer.
    fn copy_stale(&self, from: usize, to: usize, now: u64, written: &[(usize, u64)]) -> usize {
        let mut copied = self.copied.lock().unwrap_or_else(|e| e.into_inner());
        let light = crate::watch::light();
        // Read once: the runs and the note agree (`range_memo` is live).
        let memo = light && crate::perf::range_memo();
        let span = (self.start as usize, (self.start + self.len) as usize);
        // `prep_split`: the bookkeeping, then the bytes taken.
        let finding = crate::prepsplit::any(crate::prepsplit::any::STALE_RUNS);
        let (runs, again_at, memo_kept) = copied.stale_runs(span, from, to, now, written, light, memo);
        let runs = by_parts(runs, &again_at, &crate::watch::parts_written(&again_at));
        drop(finding);
        let taking = crate::prepsplit::any(crate::prepsplit::any::TAKE);
        let bytes = self.take_all(runs);
        drop(taking);
        if light {
            // All of the range is in the copy as of this asking.
            copied.took_whole(from, to, now, memo, self.len as usize);
        }
        if memo_kept != 0 {
            memo_served(memo_kept);
        }
        bytes
    }

    /// [`Shadow::take`] of `runs` (from, to, known), on several threads if
    /// they are long: the big heap's copy has some 4 MB of them in each of
    /// 14 refreshes a frame, on one thread while the others had nothing.
    fn take_all(&self, runs: Vec<(usize, usize, bool)>) -> usize {
        const LONG: usize = 1 << 20;
        const PART: usize = 256 << 10;
        let bytes = runs.iter().map(|r| r.1 - r.0).sum();
        if bytes < LONG || !crate::watch::light() {
            for (from, to, known) in runs {
                self.take(from, to, known);
            }
            return bytes;
        }
        let mut parts = Vec::with_capacity(bytes / PART + runs.len());
        for (from, to, known) in runs {
            let mut at = from;
            while at < to {
                // Whole pages to a part.
                let next = ((at / PAGE) * PAGE + PART).min(to);
                parts.push((at, next, known));
                at = next;
            }
        }
        let this = std::ptr::from_ref(self) as usize;
        wide_each(parts.len(), move |i| {
            // SAFETY: `wide_each` returns when every part is done, before
            // the borrow of `self` ends. The parts lie apart.
            let this = unsafe { &*(this as *const Shadow) };
            let (from, to, known) = parts[i];
            this.take(from, to, known);
        });
        bytes
    }

    /// What shaders wrote in `[from, to)` (offsets) was put into title memory.
    fn note_landing(&self, from: usize, to: usize) {
        let first = self.start as usize / KERNEL_PAGE;
        let pages = (self.start as usize + from) / KERNEL_PAGE - first..(self.start as usize + to).div_ceil(KERNEL_PAGE) - first;
        let all = (self.start + self.len).div_ceil(KERNEL_PAGE as u64) as usize - first;
        self.landings.note(pages, all, land_free());
        self.landing.store(true, Ordering::Release);
    }

    /// [`Shadow::take`] of `[from, to)`, which the copy held before and which
    /// is written since: where it may be only the landing that wrote it, the
    /// 4 KiB that title memory and the CPU's side have alike are left as they
    /// are, and nothing of them is sent ([`land_echo`]).
    fn take_landed(&self, from: usize, to: usize) -> usize {
        self.take_landed_in(from, to, land_free())
    }

    /// [`Shadow::take_landed`], with [`land_free`] as `free`.
    fn take_landed_in(&self, from: usize, to: usize, free: bool) -> usize {
        thread_local! {
            static TITLE: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
        }
        // (Given what is not ahead by `take`; asked again all the same: a
        // page ahead is never read back, whatever its landing bit says.)
        if let Some(runs) = self.lazy_runs(from, to) {
            for (a, b) in runs {
                self.take_landed_in(a, b, free);
            }
            return to - from;
        }
        let took = std::time::Instant::now();
        let looked = |walked: usize| {
            LANDED_LOOK[0].fetch_add((to - from) as u64, Ordering::Relaxed);
            LANDED_LOOK[1].fetch_add(walked as u64, Ordering::Relaxed);
            LANDED_LOOK[2].fetch_add(took.elapsed().as_nanos() as u64, Ordering::Relaxed);
        };
        let start = self.start as usize;
        let first = start / KERNEL_PAGE;
        // Runs of pages noted, and not noted (any more).
        let (runs, walked) = if free {
            let Some(runs) = self.landings.take_free(from, to, first) else {
                self.copy(from, to);
                looked(0);
                return to - from;
            };
            runs
        } else {
            (self.landings.take_locked(from, to, first), to - from)
        };
        TITLE.with_borrow_mut(|title| {
            for (from, to, noted) in runs {
                if !noted {
                    self.copy(from, to);
                    continue;
                }
                title.resize(to - from, 0);
                // (Pages that are not there read as zeros.)
                crate::host::copy_mapped(title.as_mut_ptr(), from as *const u8, to - from, false);
                let mut at = from;
                while at < to {
                    let next = ((at / KERNEL_PAGE + 1) * KERNEL_PAGE).min(to);
                    let title = &title[at - from..next - from];
                    // SAFETY: inside the mapping of the copy's CPU side, which
                    // nothing else reads or writes there: no shader's range
                    // holds it, and the parts of a refresh lie apart.
                    let held = unsafe { std::slice::from_raw_parts_mut(self.data.add(at - start), next - at) };
                    // (Not read through the bus to be left alone.)
                    if !self.mapped && title == held {
                        ECHO[0].fetch_add((next - at) as u64, Ordering::Relaxed);
                    } else {
                        ECHO[1].fetch_add((next - at) as u64, Ordering::Relaxed);
                        held.copy_from_slice(title);
                        self.changed(at - start, next - start);
                        self.card_changed(at - start, next - start);
                    }
                    at = next;
                }
            }
        });
        looked(walked);
        to - from
    }

    /// Of title memory `[from, to)`, the runs that are not ahead of it in
    /// this copy (`crate::lazy`: the copy holds the truth there, title
    /// memory is older and not to be read); `None` if none is.
    fn lazy_runs(&self, from: usize, to: usize) -> Option<Vec<(usize, usize)>> {
        let slot = self.lazy.load(Ordering::Acquire).checked_sub(2)?;
        crate::lazy::not_ahead(slot, self.id, from, to)
    }

    /// Copies title memory `[from, to)` (inside the buffer) into the copy;
    /// `known`: the copy held it before ([`send_changed`]). Pages ahead of
    /// title memory (`crate::lazy`) are left out: neither read nor sent, and
    /// so never compared as a landing's echo ([`Shadow::take_landed`] is
    /// given what is left).
    fn take(&self, from: usize, to: usize, known: bool) -> usize {
        // `VICTORY_WRITE_TRACK_AUDIT`: title bytes copied in, and the time.
        let _timed = crate::wtaudit::copying(from, to.saturating_sub(from));
        if let Some(runs) = self.lazy_runs(from, to) {
            for (a, b) in runs {
                self.take_now(a, b, known);
            }
            return to - from;
        }
        self.take_now(from, to, known)
    }

    /// [`Shadow::take`] of what is not ahead.
    fn take_now(&self, from: usize, to: usize, known: bool) -> usize {
        if self.wcnb_up.load(Ordering::Relaxed) == 3 {
            crate::wcnoback::upstream_sent((to - from) as u64);
        }
        thread_local! {
            /// A page of title memory, as read.
            static TITLE: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
        }
        let Some(card) = self.card.as_ref().filter(|_| {
            self.changes_only.load(Ordering::Relaxed)
                || send_changed()
                || self.ub_left.load(Ordering::Relaxed) && crate::perf::UNIFIED_KEEP_STORES.on()
        }) else {
            if known && self.card.is_some() && self.landing.load(Ordering::Acquire) && land_echo() && !crate::host::upcheck::on() {
                return self.take_landed(from, to);
            }
            return self.copy(from, to);
        };
        let whole = !known && card.before.get().is_none();
        let start = self.start as usize;
        TITLE.with_borrow_mut(|title| {
            title.resize(PAGE, 0);
            let mut at = from;
            while at < to {
                let n = (PAGE - at % PAGE).min(to - at);
                let title = &mut title[..n];
                // (Pages that are not there read as zeros.)
                crate::host::copy_mapped(title.as_mut_ptr(), at as *const u8, n, false);
                // SAFETY: inside the mapping of the copy's CPU side, which
                // nothing else reads or writes there (the card copies from
                // it): no shader's range holds it, and the parts of a
                // refresh lie apart.
                let held = unsafe { std::slice::from_raw_parts_mut(self.data.add(at - start), n) };
                let was = crate::host::upcheck::on().then(|| held.to_vec());
                let runs = if whole { vec![(0, n)] } else { word_runs(at, held, title) };
                if !runs.is_empty() && self.wcnb.load(Ordering::Relaxed) == crate::wcnoback::CARD_ONLY {
                    crate::wcnoback::title_changed(runs.len());
                }
                if !runs.is_empty() && self.ub_left.load(Ordering::Relaxed) {
                    crate::memclass::title_changed(runs.len());
                }
                for &(a, len) in &runs {
                    held[a..a + len].copy_from_slice(&title[a..a + len]);
                    self.changed(at - start + a, at - start + a + len);
                }
                self.card_changed_runs(runs.iter().map(|&(a, len)| (at - start + a, at - start + a + len)));
                if let Some(was) = was {
                    crate::host::upcheck::note(self.id, at - start, &was, held);
                }
                SEND[0].fetch_add(n as u64, Ordering::Relaxed);
                if runs.is_empty() {
                    SEND[1].fetch_add(n as u64, Ordering::Relaxed);
                }
                SEND[2].fetch_add(runs.iter().map(|r| r.1 as u64).sum(), Ordering::Relaxed);
                SEND[3].fetch_add(runs.len() as u64, Ordering::Relaxed);
                at += n;
            }
        });
        to - from
    }

    /// Copies title memory `[from, to)`, cut to the buffer, into the copy,
    /// but for pages ahead of it (`crate::lazy`).
    fn copy(&self, from: usize, to: usize) -> usize {
        let (start, end) = (self.start as usize, (self.start + self.len) as usize);
        let (from, to) = (from.max(start), to.min(end));
        if from < to
            && let Some(runs) = self.lazy_runs(from, to)
        {
            for (a, b) in runs {
                self.copy_now(a, b);
            }
            return to - from;
        }
        self.copy_now(from, to)
    }

    /// [`Shadow::copy`] of what is not ahead.
    fn copy_now(&self, from: usize, to: usize) -> usize {
        let (start, end) = (self.start as usize, (self.start + self.len) as usize);
        let (from, to) = (from.max(start), to.min(end));
        // SAFETY: inside the mapping (`from` and `to` are within the buffer).
        let at = unsafe { self.data.add(from - start) };
        if self.card.is_some() && from < to && crate::host::upcheck::on() {
            for_pieces_of(from - start, to - start, |a, b| {
                let was = self.card_held(a, b - a);
                // SAFETY: inside the mapping, as above.
                crate::host::copy_mapped(unsafe { self.data.add(a) }, (start + a) as *const u8, b - a, false);
                crate::host::upcheck::note(self.id, a, &was, &self.card_held(a, b - a));
            });
        } else {
            crate::host::copy_mapped(at, from as *const u8, to - from, false);
        }
        // `unified_back`: shader writes left in a copy in the PC's memory
        // are under what title memory just put over them.
        if from < to && self.ub_left.load(Ordering::Relaxed) {
            if self.card.is_none() {
                crate::memclass::refreshed_over_left((to - from) as u64);
            } else {
                crate::memclass::card_whole_over_left((to - from) as u64);
            }
        }
        // After the bytes are in: a snapshot taken meanwhile is not current.
        self.changed(from - start, to - start);
        self.card_changed(from - start, to - start);
        to - from
    }

    /// Whether shaders read and write this copy in the card's own memory
    /// ([`cards`]).
    pub(crate) fn carded(&self) -> bool {
        self.card.is_some()
    }

    /// Shaders store in it what is not declared: from here on only the dwords
    /// the title changes go up ([`by_address`]).
    pub(crate) fn keep_stores(&self) {
        self.changes_only.store(true, Ordering::Relaxed);
    }

    /// Whether shaders store in it by address what is not declared
    /// ([`Shadow::keep_stores`], a window by address).
    pub(crate) fn stores_kept(&self) -> bool {
        self.changes_only.load(Ordering::Relaxed)
    }

    /// The whole of the card's side (the buffer's own length, past the
    /// copy's end too) goes up from the CPU's side before the next
    /// submission's lists: for a card buffer that holds another's bytes
    /// (`crate::bufferheaps`). The compare on the card takes every byte that
    /// differs between the two sides for a shader's write, so they must
    /// start the same, as two new buffers' zeros are.
    pub(crate) fn card_send_whole(&self) {
        if let Some(card) = &self.card {
            self.card_changed(0, card.size as usize);
        }
    }

    /// Offsets `[from, to)` go up again whole, as the CPU's side has them.
    pub(crate) fn resend(&self, from: usize, to: usize) {
        if from < to && self.card.is_some() && self.ub_left.load(Ordering::Relaxed) {
            crate::memclass::card_whole_over_left((to - from) as u64);
        }
        self.card_changed(from, to);
    }

    /// The CPU side's bytes at offsets `[from, to)` changed: they go to the
    /// card's side before the next submission.
    fn card_changed(&self, from: usize, to: usize) {
        self.card_changed_runs(std::iter::once((from, to)));
    }

    /// [`Shadow::card_changed`] of each of `runs`.
    fn card_changed_runs(&self, runs: impl Iterator<Item = (usize, usize)>) {
        let Some(card) = &self.card else {
            return;
        };
        let mut runs = runs.filter(|r| r.0 < r.1).peekable();
        if runs.peek().is_none() {
            return;
        }
        let mut dirty = card.dirty.lock().unwrap_or_else(|e| e.into_inner());
        push_dirty_runs(&mut dirty, runs);
        // (Under the lock: what takes the list sees it or finds it set.)
        let was = card.touched.swap(true, Ordering::AcqRel);
        // From unset to set: [`card_dirty`] finds the copy in [`CHANGED`]
        // (still under the lock, so it is there whenever the flag is set).
        if !was
            && changed_kept()
            && let Some(me) = card.me.get()
        {
            CHANGED.lock().unwrap_or_else(|e| e.into_inner()).push(me.clone());
        }
    }

    /// Whether shaders were ever declared to write it.
    pub(crate) fn written(&self) -> bool {
        self.written.load(Ordering::Relaxed)
    }

    /// `bytes` were put into title memory at `address`, and the submission
    /// being prepared copies the same to the copy at that copy's place in its
    /// list: the reference (the CPU's side of a copy in the card's memory, the
    /// snapshot) takes them and nothing is sent. What the card makes of them
    /// is then what differs from them when the submission has run. The range
    /// is declared written by it, and its sends are taken.
    pub(crate) fn placed_copy(&self, address: usize, bytes: &[u8]) {
        let (from, to) = self.inside(address, bytes.len());
        if from >= to || self.place.is_some() {
            return;
        }
        let bytes = &bytes[self.start as usize + from - address..][..to - from];
        let _merging = self.merging.write().unwrap_or_else(|e| e.into_inner());
        if self.card.is_some() {
            // SAFETY: inside the mapping of the CPU's side, in a range no
            // refresh writes; the lock keeps the landing out.
            unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), self.data.add(from), bytes.len()) };
        } else if let Some(snapshot) = self.before.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            // SAFETY: the snapshot's allocation holds the copy's length.
            unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), snapshot.as_mut_ptr().add(from), bytes.len()) };
        }
        self.changed(from, to);
    }

    /// Of a copy in the card's memory: where its CPU side is.
    pub(crate) fn card_data(&self) -> *const u8 {
        self.data
    }

    /// Diagnostics: of a copy in the card's memory, what its CPU side holds
    /// at offsets `[at, at + len)` (cut to the copy).
    pub(crate) fn card_held(&self, at: usize, len: usize) -> Vec<u8> {
        let to = (at + len).min(self.len as usize);
        if self.card.is_none() || at >= to {
            return Vec::new();
        }
        // SAFETY: inside the mapping; the caller holds the submission lock,
        // under which it is written but for what is being landed.
        unsafe { std::slice::from_raw_parts(self.data.add(at).cast_const(), to - at) }.to_vec()
    }

    /// Diagnostics: the offsets whose bytes have not gone to the card's side
    /// yet.
    pub(crate) fn card_dirty_now(&self) -> Vec<(usize, usize)> {
        self.card.as_ref().map_or_else(Vec::new, |c| c.dirty.lock().unwrap_or_else(|e| e.into_inner()).clone())
    }

    /// Of a copy in the card's memory: the CPU's side (PC memory), the
    /// card side's bytes from before if made yet, and their size.
    pub(crate) fn card_sides(&self) -> Option<(&ID3D12Resource, Option<&ID3D12Resource>, u64)> {
        let card = self.card.as_ref()?;
        let before = card.before.get().map(|b| &b.buffer);
        Some((&card.staging, before, card.size))
    }

    /// The GPU virtual address of a copy's hashes, if made: the start of its
    /// slice, which is not the start of its buffer ([`Before`]).
    pub(crate) fn card_before_gpu(&self) -> Option<u64> {
        self.card.as_ref()?.before.get().map(|b| b.gpu)
    }

    /// Shader writes are declared for a copy in the card's memory: makes
    /// its hashes' place with `make` (bytes to buffer, the hashes' bytes) if
    /// it has none: a slice of a shared buffer with `hash_slices`, else a
    /// buffer of its own.
    /// Whether one was made now: the caller fills it, whole, from the
    /// card's side before the submission's lists run. Without one (no
    /// memory) every piece of a declared range is fetched.
    pub(crate) fn card_make_before(&self, make: impl FnOnce(u64) -> Option<ID3D12Resource>) -> bool {
        let Some(card) = &self.card else {
            return false;
        };
        if card.before.get().is_some() {
            return false;
        }
        // (Made once, by one thread, as under the lock before: the reads
        // above and in `card_sides` take none.)
        let _making = card.before_lock.lock().unwrap_or_else(|e| e.into_inner());
        if card.before.get().is_some() {
            return false;
        }
        let bytes = card_hash_bytes(card.size);
        let made = if crate::perf::hash_slices() && hash_class(bytes).is_some() {
            hash_take(bytes, make)
        } else {
            make(bytes).map(|buffer| {
                // SAFETY: `buffer` is a live D3D12 buffer created by `make`.
                let gpu = unsafe { buffer.GetGPUVirtualAddress() };
                Before { buffer, gpu, class: None }
            })
        };
        let Some(made) = made else {
            return false;
        };
        let _ = card.before.set(made);
        CARD_BYTES[1].fetch_add(card_hash_bytes(card.size), Ordering::Relaxed);
        true
    }

    /// The declared range `[address, end)` as the compare on the card
    /// takes it; `None` if none of it lies in the copy.
    pub(crate) fn card_span(&self, address: usize, end: usize) -> Option<CardSpan> {
        let (from, to) = self.inside(address, end.saturating_sub(address));
        (from < to).then(|| card_span_of(self.start as usize, from, to))
    }

    /// The pieces that hold offsets `[from, to)` of the copy (cut to it),
    /// as the card's hashing takes them.
    pub(crate) fn card_run(&self, from: usize, to: usize) -> CardSpan {
        let to = to.min(self.len as usize);
        card_span_of(self.start as usize, from.min(to.saturating_sub(1)), to)
    }

    /// The offsets of piece `i` of `span` that lie in the span.
    pub(crate) fn card_piece(&self, span: &CardSpan, i: u32) -> (usize, usize) {
        card_piece_of(self.start as usize, self.len as usize, span, i)
    }

    /// The piece that holds offset `at`.
    pub(crate) fn card_piece_of(&self, at: usize) -> u32 {
        self.pieces(at, at + 1).start as u32
    }

    /// `VICTORY_FLIGHT_CAPTURE`: the copy's flagged pieces are captured at
    /// each flight's end for [`CAPTURE_HOLD_MS`] from `now` on
    /// ([`crate::host::coarse_ms`]). A copy in the PC's memory has no card
    /// side to capture: never.
    pub(crate) fn capture_mark(&self, now: u64) {
        if let Some(card) = &self.card {
            card.capture_until.fetch_max(now + CAPTURE_HOLD_MS, Ordering::Relaxed);
        }
    }

    /// Whether the copy is in the captured class at `now` ([`Shadow::capture_mark`]).
    pub(crate) fn capture_wanted(&self, now: u64) -> bool {
        self.card.as_ref().is_some_and(|card| card.capture_until.load(Ordering::Relaxed) > now)
    }

    /// Whether more than one flight in the air declared ranges that meet
    /// title addresses `[from, to)`.
    fn flights_share(&self, from: usize, to: usize) -> bool {
        let _pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        self.flights.lock().unwrap_or_else(|e| e.into_inner()).shared(from, to)
    }

    /// The offsets the compare on the card hashes of a piece: what lies of
    /// it in the card's buffer (which may be longer than the copy), widened
    /// to 16 bytes.
    pub(crate) fn card_hashed(&self, piece: u32) -> (usize, usize) {
        let size = self.card_hash_size() as usize;
        card_hashed_of(self.start as usize, size, piece as usize)
    }

    /// The bytes of the copy the card's hashes cover: the title buffer's own,
    /// rounded up to the hash's 16-byte step. The card's buffer is the title
    /// buffer rounded up to 64 KiB, of which a title buffer of 288 bytes can
    /// give nothing back but those (after fxceless c36971b2).
    /// `VICTORY_CARD_HASH_LEN=0`: the whole buffer.
    pub(crate) fn card_hash_size(&self) -> u64 {
        static OWN: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let size = self.card.as_ref().map_or(self.len, |c| c.size);
        if *OWN.get_or_init(|| std::env::var_os("VICTORY_CARD_HASH_LEN").is_none_or(|v| v != "0")) {
            self.len.next_multiple_of(16).min(size)
        } else {
            size
        }
    }

    /// The walls trace (`crate::host::walls_trace`): a piece of `fetched`
    /// bytes of this copy came back from the card and `written` of them
    /// went into title memory. Summed per buffer and logged once a frame:
    /// which shader-written buffers the title's CPU could see fresh in
    /// that frame, and how much of each changed.
    pub(crate) fn walls_merged(&self, fetched: usize, written: usize) {
        if !crate::host::walls_trace() {
            return;
        }
        static SEEN: Mutex<(u64, BTreeMap<u64, (u64, u32, u64, u64)>)> = Mutex::new((0, BTreeMap::new()));
        let frame = crate::frame::current();
        let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
        if seen.0 != frame {
            let buffers: Vec<String> = seen
                .1
                .iter()
                .map(|(at, v)| format!("{at:#x}+{:#x}: {} pieces, {} fetched, {} written", v.0, v.1, v.2, v.3))
                .take(32)
                .collect();
            if !buffers.is_empty() {
                tracing::info!(
                    frame = seen.0,
                    count = seen.1.len(),
                    buffers = ?buffers,
                    "walls trace: shader-written card buffers merged into title memory in this frame"
                );
            }
            seen.1.clear();
            seen.0 = frame;
        }
        let entry = seen.1.entry(self.start).or_insert((self.len, 0, 0, 0));
        entry.1 += 1;
        entry.2 += fetched as u64;
        entry.3 += written as u64;
    }

    /// Whether `gpu`, the card's bytes at offset `at`, differ from the CPU
    /// side's (a read only: `attr_skip`'s verify mode).
    pub(crate) fn card_differs(&self, at: usize, gpu: &[u8]) -> bool {
        if self.card.is_none() || at + gpu.len() > self.len as usize {
            return false;
        }
        // SAFETY: inside the mapping (checked above); read only, and a stale
        // read only skews a count.
        let held = unsafe { std::slice::from_raw_parts(self.data.add(at), gpu.len()) };
        first_difference(gpu, held).is_some()
    }

    /// After a submission, for a copy in the card's memory: `gpu` is what
    /// the card's side holds at offset `at` on, in a piece the compare
    /// found differing. The bytes shaders wrote (those that differ from the
    /// CPU's side, which is what the card's side held when they started)
    /// go into title memory, from the first to the last of them, as
    /// [`Shadow::copy_back`] puts them; the CPU's side takes the result and
    /// sends it up before the next submission. `title` is scratch memory.
    /// Returns the bytes written to title memory.
    pub(crate) fn card_merge(&self, at: usize, gpu: &[u8], title: &mut Vec<u8>) -> usize {
        let start = self.start as usize;
        if self.card.is_none() || at + gpu.len() > self.len as usize {
            return 0;
        }
        // SAFETY: inside the mapping (checked above); only the submitting
        // thread writes it.
        let old = unsafe { std::slice::from_raw_parts_mut(self.data.add(at), gpu.len()) };
        let Some(first) = first_difference(gpu, old) else {
            return 0;
        };
        let last = last_difference(gpu, old).unwrap_or(first);
        let (at, n) = (at + first, last + 1 - first);
        let (gpu, old) = (&gpu[first..=last], &mut old[first..=last]);
        title.clear();
        title.resize(n, 0);
        let mut written = 0;
        if crate::host::read_into((start + at) as *const u8, title) {
            // The stretch as read: what the card did not change is the
            // title's, and may have been written again since.
            // As in `copy_back`: the card's byte where it is not what it
            // was before the submission, else the title's.
            let mut differs = 0u8;
            let was = title.clone();
            for ((t, g), o) in title.iter_mut().zip(gpu).zip(old.iter_mut()) {
                let wrote = if *g != *o { 0xffu8 } else { 0 };
                let merged = (*t & !wrote) | (*g & wrote);
                differs |= merged ^ *t;
                *t = merged;
                *o = merged;
            }
            if differs != 0 {
                written = put_changed(start + at, &was, title);
            }
        } else {
            // Title memory is not mapped there: the copy keeps what the
            // card wrote, as before.
            old.copy_from_slice(gpu);
        }
        // The card's side and its "before" take the result.
        self.card_changed(at, at + n);
        written
    }

    /// [`relay`], for a copy in the card's memory: `gpu` is what the
    /// card's side held at offset `at` on when a fetch sent after send
    /// `fetched_after` (`crate::host`'s order of the queue) ran, in a piece
    /// the compare found differing. The bytes that differ from the CPU's
    /// side are what shaders wrote; they go into title memory, from the
    /// first to the last of them, and into the CPU's side. Nothing is sent
    /// up afterwards (the card holds these bytes or newer ones: sending
    /// them up could undo a later flight's write), and the title's other
    /// bytes are left to the refresh.
    ///
    /// Left out: bytes of the CPU's side that hold title bytes the card
    /// had not received when the fetch ran, those still to go up and those
    /// that went up with a later send. There the card's side is the older
    /// one, and taking it for a shader's write would put it over what the
    /// title wrote. Under the CPU side's lock (the snapshot's, which such
    /// a copy has no other use for), as [`Shadow::merge_under_writes`].
    /// `title` is scratch memory. Returns the bytes written to title
    /// memory.
    pub(crate) fn card_merge_relay(&self, at: usize, gpu: &[u8], fetched_after: u64, title: &mut Vec<u8>) -> usize {
        let start = self.start as usize;
        let Some(card) = &self.card else {
            return 0;
        };
        if at + gpu.len() > self.len as usize {
            return 0;
        }
        let _side = self.before.lock().unwrap_or_else(|e| e.into_inner());
        // SAFETY: inside the mapping (checked above). The offsets are in a
        // range declared and not done with, which no refresh writes; what
        // does write it (the title's bytes put in under shader writes)
        // holds the lock held here.
        let held = unsafe { std::slice::from_raw_parts_mut(self.data.add(at), gpu.len()) };
        let Some(first) = first_difference(gpu, held) else {
            return 0;
        };
        let last = last_difference(gpu, held).unwrap_or(first);
        let (at, n) = (at + first, last + 1 - first);
        let (gpu, held) = (&gpu[first..=last], &mut held[first..=last]);
        let skip: Vec<(usize, usize)> = {
            let dirty = card.dirty.lock().unwrap_or_else(|e| e.into_inner());
            let sent = card.sent.lock().unwrap_or_else(|e| e.into_inner());
            let mut skip: Vec<(usize, usize)> = dirty.iter().copied().filter(|&(a, b)| a < at + n && b > at).collect();
            sent.near(fetched_after, at, at + n, &mut skip);
            skip
        };
        title.clear();
        title.resize(n, 0);
        let mapped = crate::host::read_into((start + at) as *const u8, title);
        let was = title.clone();
        // Nothing to keep out: the whole stretch in one piece, without the
        // list `outside` makes (fxceless/victory-fork PR #1427, 3a3463bb).
        let changed = if skip.is_empty() {
            merge_piece(gpu, held, &mut title[..])
        } else {
            let mut changed = false;
            for (a, b) in outside(at, at + n, skip) {
                let (a, b) = (a - at, b - at);
                // Title memory that is not mapped: the CPU's side keeps what
                // the card wrote, as before; `title` is scratch then.
                changed |= merge_piece(&gpu[a..b], &mut held[a..b], &mut title[a..b]);
            }
            changed
        };
        if !mapped || !changed {
            return 0;
        }
        // `stretch_route` L: what lands, before it is put.
        crate::stretchroute::landing_put(self.id, start + at, &was, title);
        put_changed(start + at, &was, title)
    }
}

/// For tests: copies with no host buffer behind them.
#[cfg(test)]
impl Shadow {
    /// A copy at `data` of title memory `[start, start + len)`, with a card
    /// side if `card`. It is never let go: there is no buffer to release.
    pub(crate) fn unbacked(start: u64, data: *mut u8, len: u64, card: bool) -> Arc<Shadow> {
        Shadow::unbacked_kind(start, data, len, card, false, false)
    }

    /// [`Shadow::unbacked`] that is a window or mapped.
    pub(crate) fn unbacked_kind(start: u64, data: *mut u8, len: u64, card: bool, window: bool, mapped: bool) -> Arc<Shadow> {
        // SAFETY: an interface pointer nothing calls.
        let none = || unsafe { std::mem::transmute::<usize, ID3D12Resource>(8) };
        let mut shadow = Shadow::new(none(), data, 0, start, len);
        shadow.window = window;
        shadow.mapped = mapped;
        if card {
            shadow.card = Some(Card {
                staging: none(),
                before: std::sync::OnceLock::new(),
                before_lock: Mutex::default(),
                dirty: Mutex::default(),
                sent: Mutex::default(),
                touched: Default::default(),
                me: std::sync::OnceLock::new(),
                capture_until: AtomicU64::new(0),
                size: len.next_multiple_of(PIECE as u64),
            });
        }
        let shadow = Arc::new(shadow);
        std::mem::forget(shadow.clone());
        shadow
    }

    /// What shaders wrote goes into title memory ([`put_changed`]).
    pub(crate) fn put(at: usize, title: &[u8], merged: &[u8]) {
        put_changed(at, title, merged);
    }

    /// What is to go up to the card, noted as sent with `number`, as
    /// [`card_dirty`] does; notes of sends up to `merged` go.
    pub(crate) fn send_up(&self, number: u64, merged: u64) -> Vec<(usize, usize)> {
        let card = self.card.as_ref().unwrap();
        let mut dirty = card.dirty.lock().unwrap();
        let ranges = std::mem::take(&mut *dirty);
        let mut sent = card.sent.lock().unwrap();
        sent.forget(merged);
        sent.note(number, ranges.clone());
        ranges
    }

    /// What is to go up to the card, taken.
    pub(crate) fn take_dirty(&self) -> Vec<(usize, usize)> {
        std::mem::take(&mut *self.card.as_ref().unwrap().dirty.lock().unwrap())
    }
}

impl Shadow {
    /// [`Shadow::card_merge_relay`] of several pieces, each within one
    /// 64 KiB block of title memory: from and to (offsets in the copy), and
    /// where the fetched bytes are. On any thread: several may land pieces
    /// of one copy, no two the same bytes. Returns the bytes put into title
    /// memory.
    ///
    /// What is left out is as there, asked once for all of them: the notes
    /// of bytes that went up (or are to go up) behind the fetch only move
    /// from `dirty` to `sent`, with a later number, and grow only by
    /// [`Shadow::merge_under_writes`], which the lock held here keeps out.
    ///
    /// # Safety
    /// The third of each piece is the address of its bytes, which stay as
    /// they are during the call.
    pub(crate) unsafe fn land_card(&self, pieces: &[(usize, usize, usize)], fetched_after: u64, notes: &mut crate::land::Notes) -> u64 {
        let Some(card) = &self.card else {
            return 0;
        };
        let waiting = std::time::Instant::now();
        let _merging = self.merging.read().unwrap_or_else(|e| e.into_inner());
        crate::land::spent(crate::land::stat::LOCK, waiting);
        let (from, to) = pieces.iter().fold((usize::MAX, 0), |(a, b), p| (a.min(p.0), b.max(p.1)));
        let skip: Vec<(usize, usize)> = {
            let dirty = card.dirty.lock().unwrap_or_else(|e| e.into_inner());
            let sent = card.sent.lock().unwrap_or_else(|e| e.into_inner());
            let mut skip: Vec<(usize, usize)> = dirty.iter().copied().filter(|&(a, b)| a < to && b > from).collect();
            sent.near(fetched_after, from, to, &mut skip);
            skip
        };
        // One sorted set of the protected ranges for all pieces, joined
        // where they overlap or touch (TaynanGT/Vice-Tay PR #166, f0019f2e):
        // each piece finds its first by end address. The parts outside are
        // those of the per-piece filter before (same union, same parts).
        let skip = if skip.len() > 1 { joined(skip) } else { skip };
        let mut partial: Vec<(usize, usize)> = Vec::new();
        let mut put = 0;
        let lazy = self.lazy_lander();
        for &(lo, hi, now) in pieces {
            if lo >= hi || hi > self.len as usize {
                continue;
            }
            let near = &skip[skip.partition_point(|&(_, end)| end <= lo)..];
            let whole = [(0, hi - lo)];
            let parts: &[(usize, usize)] = if near.first().is_none_or(|&(start, _)| start >= hi) {
                &whole
            } else {
                partial.clear();
                for_outside(lo, hi, near.iter().copied(), |a, b| partial.push((a - lo, b - lo)));
                &partial
            };
            let lazy_parts;
            let parts: &[(usize, usize)] = if let Some(lazy) = &lazy {
                // The pages that may stay behind take the card's bytes into
                // the CPU's side alone; the rest lands below, with the
                // lazy copy's lock let go again.
                // SAFETY: as below.
                lazy_parts = unsafe { lazy.land(self.start as usize + lo, now as *const u8, self.data.add(lo), parts, notes, self) };
                &lazy_parts
            } else {
                parts
            };
            // SAFETY: inside the mapping (checked above), in a range
            // declared and not done with, which no refresh writes; the
            // title's bytes are kept out by the lock; the caller's.
            // Where title memory is not mapped the CPU's side keeps what
            // the card wrote, as before.
            let merged =
                unsafe { crate::land::piece(self.start as usize + lo, now as *const u8, self.data.add(lo), parts, true, notes, self) };
            self.walls_merged(hi - lo, merged as usize);
            if merged > 0 {
                self.note_landing(lo, hi);
            }
            put += merged;
        }
        if lazy.is_some() {
            crate::lazy::tell();
        }
        put
    }

    /// With `crate::lazy`: what lands this copy's pieces lazily, while it
    /// may (decided at its first landing).
    fn lazy_lander(&self) -> Option<crate::lazy::Lander> {
        let mut state = self.lazy.load(Ordering::Acquire);
        if state == 0 {
            // Asked again a second later if not now (another copy holds some
            // of its memory, say).
            static ASKED: Mutex<Option<(u64, std::time::Instant)>> = Mutex::new(None);
            if ASKED.lock().unwrap_or_else(|e| e.into_inner()).is_some_and(|(id, at)| id == self.id && at.elapsed().as_secs() < 1) {
                return None;
            }
            // Private title memory the CPU may not touch, landed through the
            // CPU's side of a copy in the card's memory (`crate::lazy`).
            let allowed = self.card.is_some() && self.place.is_none() && !self.window && !self.mapped;
            let next = match crate::lazy::slot_for(self.id, self.start as usize, self.len as usize, self.data as usize, allowed) {
                crate::lazy::Lazy::Slot(slot) => slot + 2,
                crate::lazy::Lazy::Never => 1,
                crate::lazy::Lazy::NotNow => {
                    *ASKED.lock().unwrap_or_else(|e| e.into_inner()) = Some((self.id, std::time::Instant::now()));
                    return None;
                }
            };
            // (Two jobs may ask at once: they are given the same slot.)
            let _ = self.lazy.compare_exchange(0, next, Ordering::AcqRel, Ordering::Acquire);
            state = self.lazy.load(Ordering::Acquire);
        }
        let slot = state.checked_sub(2)?;
        let lander = crate::lazy::lander(slot, self.id);
        if lander.is_none() {
            // Let go (read too often, or its memory gone): as before now.
            self.lazy.store(1, Ordering::Release);
        }
        lander
    }

    /// [`Shadow::relay_merge`] of a piece `[at, at + n)` (within one 64 KiB
    /// block of title memory) of a copy in the PC's memory; on any thread,
    /// as [`Shadow::land_card`]. The copy is read once and never written.
    /// Returns the bytes put into title memory.
    pub(crate) fn land_back(&self, at: usize, n: usize, notes: &mut crate::land::Notes) -> u64 {
        if self.card.is_some() || n == 0 || at + n > self.len as usize {
            return 0;
        }
        let waiting = std::time::Instant::now();
        let _merging = self.merging.read().unwrap_or_else(|e| e.into_inner());
        crate::land::spent(crate::land::stat::LOCK, waiting);
        // The snapshot's memory stays where it is until the range is done
        // with (`copy_back_done`), which comes after this.
        let Some(held) = self.before.lock().unwrap_or_else(|e| e.into_inner()).as_mut().map(Vec::as_mut_ptr) else {
            return 0;
        };
        // SAFETY: inside the copy's mapping (checked above), which only the
        // card writes there, and inside the snapshot's allocation, which
        // holds the copy's length (`writing`): these offsets are in a range
        // declared and not done with, whose bytes it holds, and the lock
        // keeps out what else writes them. Title memory that is not there
        // is looked at again when the next flight that declared the range
        // lands.
        unsafe { crate::land::piece(self.start as usize + at, self.data.add(at), held.add(at), &[(0, n)], false, notes, self) }
    }

    /// What shaders wrote in 64 KiB block `block` (of title memory) of this
    /// copy was put into title memory beside the guard, which was noted as a
    /// write with number `now`, `before` the number of the block's last write
    /// before. If the copy held title memory's bytes of the block ahead of
    /// that it holds them still, and is noted to ([`crate::land`] says why);
    /// whether it was.
    ///
    /// That it did: it took the whole block after that write, and no other
    /// came that is not noted yet. Looked at after the note, whatever comes
    /// later has a number above it: a write of the title's takes the block's
    /// bit, until an asking has noted it.
    pub(crate) fn landed(&self, block: usize, before: u64, now: u64) -> bool {
        let Some(page) = block.checked_sub(self.start as usize / PAGE) else {
            return false;
        };
        let mut copied = self.copied.lock().unwrap_or_else(|e| e.into_inner());
        let Some(at) = copied.pages.get_mut(page) else {
            return false;
        };
        let held = *at != 0 && *at >= before && crate::watch::block_published(block);
        if held {
            *at = (*at).max(now);
        }
        held
    }

    /// [`Shadow::landed`] of what this lazy copy holds ahead of title memory
    /// (`crate::lazy`): its pages in 64 KiB block `block` were noted as
    /// written with number `now` for everything else that reads the memory;
    /// this copy holds exactly the card's bytes there, and is noted as up to
    /// date with the block if it was with the block's last write before
    /// (`before`). Without that it would take its whole span as written at
    /// every refresh, only to skip what is ahead.
    ///
    /// The guards' bit [`Shadow::landed`] asks for is not: lazy copies are
    /// of write-watched private memory, never guarded. A write of the
    /// title's there that no asking has noted yet (the block's other pages,
    /// landed as before in this job, say) is in the kernel's bits, and the
    /// next asking notes it with a number above `now`; one noted already has
    /// a number up to `before`, which the copy took, or it is not noted as
    /// up to date.
    pub(crate) fn landed_ahead(&self, block: usize, before: u64, now: u64) -> bool {
        if self.lazy.load(Ordering::Acquire) < 2 {
            return false;
        }
        let Some(page) = block.checked_sub(self.start as usize / PAGE) else {
            return false;
        };
        let mut copied = self.copied.lock().unwrap_or_else(|e| e.into_inner());
        let Some(at) = copied.pages.get_mut(page) else {
            return false;
        };
        let held = *at != 0 && *at >= before;
        if held {
            *at = (*at).max(now);
        }
        held
    }
}

#[derive(Clone, Copy)]
enum CopySnap {
    Skip,
    Update,
    /// `memo_alone`: with the two slots alone it would have been `Update`.
    Check { from: usize, to: usize, min_taken: u64, exact: bool, memo_alone: bool },
}

/// [`Shadow::nothing_new`] of up to 32 spans under one read of the journal
/// (`VICTORY_JOURNAL_BATCH`). Bit `i` of the first answer is set if
/// `batch[i]` is to be updated; the second is how many are known to copy
/// nothing. The same answers as one check each.
pub(crate) fn nothing_new_chunk(batch: &[(Arc<Shadow>, usize, usize)]) -> (u32, u64) {
    debug_assert!(batch.len() <= 32);
    let (mut dirty, mut skipped) = (0u32, 0u64);
    if !crate::watch::journal_batch() {
        for (i, (shadow, from, to)) in batch.iter().enumerate() {
            if shadow.nothing_new(*from, *to - *from) {
                skipped += 1;
            } else {
                dirty |= 1 << i;
            }
        }
        return (dirty, skipped);
    }
    let mut snaps = [CopySnap::Skip; 32];
    let mut any = false;
    for (i, (shadow, from, to)) in batch.iter().enumerate() {
        let snap = shadow.nothing_new_snap(*from, *to - *from);
        snaps[i] = snap;
        match snap {
            CopySnap::Skip => skipped += 1,
            CopySnap::Update => dirty |= 1 << i,
            CopySnap::Check { .. } => any = true,
        }
    }
    let mut exact_ones = 0u32;
    if any {
        let journal = crate::watch::journal_read();
        for (i, snap) in snaps.iter().enumerate().take(batch.len()) {
            let CopySnap::Check { from, to, min_taken, exact, memo_alone } = *snap else { continue };
            if journal.nothing_new_min(from, to, min_taken) {
                skipped += 1;
                if memo_alone {
                    memo_served(to - from);
                }
                #[cfg(feature = "diagnostics")]
                {
                    use crate::copystat::{C, add};
                    add(C::Checked, (to - from) as u64);
                    add(C::Unchanged, (to - from) as u64);
                }
            } else if exact {
                dirty |= 1 << i;
            } else {
                exact_ones |= 1 << i;
            }
        }
    }
    // Pages taken at different times: the exact check, outside the journal.
    while exact_ones != 0 {
        let i = exact_ones.trailing_zeros() as usize;
        exact_ones &= exact_ones - 1;
        let (shadow, from, to) = &batch[i];
        if shadow.nothing_new(*from, *to - *from) {
            skipped += 1;
        } else {
            dirty |= 1 << i;
        }
    }
    (dirty, skipped)
}

#[cfg(test)]
mod land_tests {
    use super::{Card, PAGE, PIECE, Shadow, TitleWrote, join_into, mark_over, take_ahead, title_wrote_by};
    use std::sync::Arc;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

    /// A copy in the card's memory of title memory at `title` (its card side
    /// is never looked at here), all bytes 0 on the CPU's side.
    fn copy_of(title: usize, len: usize) -> Option<Shadow> {
        let (buffer, data) = crate::host::host()?.shared_buffer(len as u64)?;
        // SAFETY: the mapping, `len` bytes.
        unsafe { std::ptr::write_bytes(data, 0, len) };
        let mut shadow = Shadow::new(buffer.clone(), data, 0, title as u64, len as u64);
        shadow.card = Some(Card {
            staging: buffer,
            before: std::sync::OnceLock::new(),
            before_lock: Mutex::default(),
            dirty: Mutex::default(),
            sent: Mutex::default(),
                touched: Default::default(),
                me: std::sync::OnceLock::new(),
                capture_until: std::sync::atomic::AtomicU64::new(0),
            size: len as u64,
        });
        Some(shadow)
    }

    /// SHADOW-TILES-1: with `tile_lists` keeping, a refresh of a copy
    /// shaders wrote leaves the title's GPU-made tile lists as the card
    /// made them (title bytes go everywhere else, and everywhere in a copy
    /// no shader wrote); not keeping, the refresh is as before.
    #[test]
    fn kept_tile_lists_take_no_title_bytes() {
        let len = 2 * PAGE;
        let title = memory(len, false);
        let copy = copy_of(title, len).expect("a D3D12 device: this test runs on the adapter");
        let (at, n) = (title + 256, 512);
        assert!(crate::tile_lists::note_range(at as u64, n as u64));
        // SAFETY: the test's own memory; the title (or a late landing) over all of it.
        unsafe { std::ptr::write_bytes(title as *mut u8, 0x77, len) };
        let cpu = |copy: &Shadow, i: usize| -> u8 {
            // SAFETY: inside the copy's mapping.
            unsafe { *copy.data.add(i) }
        };
        crate::tile_lists::KEEP_HERE.with(|k| k.set(Some(true)));
        assert_eq!(copy.update(title, len), len, "never written by shaders: all of it");
        // SAFETY: the copy's CPU side, `len` bytes: the card's lists, as zeros.
        unsafe { std::ptr::write_bytes(copy.data, 0, len) };
        copy.written.store(true, Ordering::Relaxed);
        assert_eq!(copy.update(title, len), len - n);
        assert_eq!((cpu(&copy, 255), cpu(&copy, 256), cpu(&copy, 767), cpu(&copy, 768)), (0x77, 0, 0, 0x77));
        crate::tile_lists::KEEP_HERE.with(|k| k.set(Some(false)));
        assert_eq!(copy.update(title, len), len, "not keeping: as before");
        assert_eq!(cpu(&copy, 300), 0x77);
        crate::tile_lists::KEEP_HERE.with(|k| k.set(None));
        crate::tile_lists::forget(at as u64, n as u64);
    }

    /// Bytes put into a copy's card side from another copy's buffer
    /// (`Shadow::card_ahead`, `VICTORY_REFRESH_FROM_WRITERS`) go up whole from
    /// title memory at the next refresh of them, whatever the CPU side held;
    /// a part shaders write stays marked, and is taken once they are done.
    #[test]
    fn bytes_copied_on_the_card_go_up_whole_at_the_next_refresh() {
        let len = 2 * PAGE;
        let title = memory(len, false);
        let copy = copy_of(title, len).expect("a D3D12 device: this test runs on the adapter");
        copy.update(title, len);
        let _ = copy.take_dirty();
        assert!(!copy.ahead_marked());
        copy.card_ahead(title + 100, 400, 0, 0);
        copy.card_ahead(title + 600, 100, 0, 0);
        assert!(copy.ahead_in(title + 120, title + 130));
        assert!(!copy.ahead_in(title, title + 100));
        assert!(!copy.nothing_new(title, 1000), "a marked range is never known unchanged");
        copy.pending.lock().unwrap().push((title + 300, title + 400));
        copy.has_pending.store(true, Ordering::Release);
        copy.update(title + 50, 1000);
        let dirty = copy.card_dirty_now();
        for (a, e) in [(100, 300), (400, 500), (600, 700)] {
            assert!(dirty.iter().any(|&(x, y)| x <= a && y >= e), "{a}..{e} not sent: {dirty:?}");
        }
        assert!(!copy.ahead_in(title + 100, title + 300));
        assert!(copy.ahead_in(title + 300, title + 400), "what shaders write stays marked");
        assert!(!copy.ahead_in(title + 400, title + 700));
        copy.pending.lock().unwrap().clear();
        copy.has_pending.store(false, Ordering::Release);
        let _ = copy.take_dirty();
        copy.update(title, len);
        assert!(copy.card_dirty_now().iter().any(|&(x, y)| x <= 300 && y >= 400));
        assert!(!copy.ahead_in(title, title + len));
        assert!(!copy.ahead_marked(), "a copy with nothing marked is out of the table, its flag clear");
        assert!(!super::AHEAD.lock().unwrap().iter().any(|(id, _)| *id == copy.id));
    }

    /// The title-wrote test with nothing declared any more (a landing emptied
    /// `pending`): the old test (`stale_under_writes`) says no whatever the
    /// title wrote. By the bytes, against the copy's CPU side: a write beside
    /// the range holds, one inside it is refused, and a landing's own bytes
    /// (put into title memory and the CPU side alike) hold.
    #[test]
    fn the_title_wrote_test_goes_by_the_writers_bytes() {
        let len = 2 * PAGE;
        let title = memory(len, false);
        let copy = copy_of(title, len).expect("a D3D12 device: this test runs on the adapter");
        let (at, n) = (title + 0x1000, 0x1910);
        assert!(copy.pending.lock().unwrap().is_empty());
        let poke = |a: usize, v: u8| {
            // SAFETY: our own memory, `len` bytes from `title`.
            unsafe { *(a as *mut u8) = v };
        };
        let side = |a: usize, v: u8| {
            // SAFETY: the copy's mapping, `len` bytes.
            unsafe { *copy.data.add(a - title) = v };
        };
        // Both zeros: the same.
        assert!(copy.title_wrote_in(at, n).holds());
        // (i) the title writes beside the range, in its page.
        poke(at + n + 16, 7);
        assert!(!copy.stale_under_writes(at, n), "the old test: nothing declared, so nothing stale");
        assert_eq!(copy.title_wrote_in(at, n), TitleWrote::PageNotBytes);
        // (ii) inside it.
        poke(at + 100, 9);
        assert!(!copy.stale_under_writes(at, n), "the old test says no here too: the hole");
        assert_eq!(copy.title_wrote_in(at, n), TitleWrote::Bytes);
        // (iii) a landing: the shader's bytes into title memory and the CPU
        // side alike.
        side(at + 100, 9);
        poke(at + 200, 0x55);
        side(at + 200, 0x55);
        assert_eq!(copy.title_wrote_in(at, n), TitleWrote::PageNotBytes);
        // Memory that cannot be read: it cannot be told.
        assert_eq!(title_wrote_by(false, || None), TitleWrote::Unknown);
        assert_eq!(title_wrote_by(true, || panic!("the journal said untouched: no compare")), TitleWrote::Untouched);
        assert!(!TitleWrote::Bytes.holds() && !TitleWrote::Unknown.holds());
    }

    /// A copy in the PC's memory (the game's windows outside buffers) whose
    /// buffer got a writer's bytes on the card ahead of submission 7 (done at
    /// fence value 10): a refresh leaves them alone until the fence reaches
    /// 10, then takes them from title memory whole, although the writer is
    /// declared again all along (by later submissions and the one being
    /// prepared: `pending` never empties, as with skinning every frame).
    /// Marks that meet are joined, holding as long as the longest.
    #[test]
    fn a_window_keeps_the_writers_bytes_until_its_copy_is_done() {
        let _fence = crate::host::fence_test_lock();
        let len = 2 * PAGE;
        let title = memory(len, false);
        let host = crate::host::host().expect("a D3D12 device: this test runs on the adapter");
        let (buffer, data) = host.shared_buffer(len as u64).expect("a buffer");
        let window = Arc::new(Shadow::new(buffer, data, 0, title as u64, len as u64));
        assert!(!window.carded());
        let writer = Arc::new(copy_of(title + 0x1000, 0x1910).expect("a writer's copy"));
        let (at, n) = (title + 0x1000, 0x1910);
        writer.pending.lock().unwrap().push((at, at + n));
        writer.has_pending.store(true, Ordering::Release);
        // SAFETY: the window's mapping, `len` bytes; our own title memory.
        unsafe {
            std::ptr::write_bytes(data.add(0x1000), 0xAB, n);
            std::ptr::write_bytes(title as *mut u8, 0x11, len);
        }
        window.card_ahead(at, 0x100, 9, 6);
        window.card_ahead(at + 0x80, n - 0x80, 10, 7);
        {
            let ahead = super::AHEAD.lock().unwrap();
            let marks = &ahead.iter().find(|(id, _)| *id == window.id).unwrap().1;
            assert_eq!(marks, &vec![(at, at + 0x80, 9, 6), (at + 0x80, at + n, 10, 7)], "the later copy's bytes are its own");
        }
        crate::host::fence_seen_for_tests(8);
        window.update(title, len);
        // SAFETY: as above.
        let held = unsafe { std::slice::from_raw_parts(data.add(0x1000), n) };
        assert!(held.iter().all(|&b| b == 0xAB), "a refresh wrote the window's mapping before the card's copy was done");
        // The copy and its submission are done; the writer is still declared
        // (by later submissions): title memory has its bytes by now.
        crate::host::fence_seen_for_tests(10);
        // SAFETY: as above.
        unsafe { std::ptr::write_bytes((title + 0x1000) as *mut u8, 0xCD, n) };
        // A refresh of part of them takes that part; the rest stays marked.
        window.update(title + 0x800, 0x1000);
        assert!(window.ahead_marked());
        window.update(title + 0x800, 0x3000);
        // SAFETY: as above.
        let now = unsafe { std::slice::from_raw_parts(data.add(0x1000), n) };
        assert!(now.iter().all(|&b| b == 0xCD), "the mark must clear although the writer is declared again");
        assert!(!window.ahead_marked());
        assert!(writer.writes_pending_in(at, at + n));
        crate::host::fence_seen_for_tests(0);
    }

    /// A piece copied once (X) next to one copied again every submission
    /// (Y): X is let go once its own copy is done, while Y stays held for
    /// each new copy (the marks are not joined into one held for the newest).
    #[test]
    fn a_piece_copied_once_is_let_go_beside_one_copied_again() {
        let _fence = crate::host::fence_test_lock();
        let len = 2 * PAGE;
        let title = memory(len, false);
        let host = crate::host::host().expect("a D3D12 device: this test runs on the adapter");
        let (buffer, data) = host.shared_buffer(len as u64).expect("a buffer");
        let window = Arc::new(Shadow::new(buffer, data, 0, title as u64, len as u64));
        let (x, y) = (title + 0x1000, title + 0x1100);
        // SAFETY: the window's mapping, `len` bytes; our own title memory.
        unsafe {
            std::ptr::write_bytes(data.add(0x1000), 0xAB, 0x200);
            std::ptr::write_bytes(title as *mut u8, 0x11, len);
        }
        window.card_ahead(x, 0x100, 9, 6);
        for (done, number) in [(20, 15), (21, 16), (22, 17)] {
            window.card_ahead(y, 0x100, done, number);
        }
        crate::host::fence_seen_for_tests(10);
        window.update(title, len);
        // SAFETY: as above.
        let (xb, yb) = unsafe { (std::slice::from_raw_parts(data.add(0x1000), 0x100), std::slice::from_raw_parts(data.add(0x1100), 0x100)) };
        assert!(xb.iter().all(|&b| b == 0x11), "X's own copy is done: taken from title memory");
        assert!(yb.iter().all(|&b| b == 0xAB), "Y's latest copy is not done: left alone");
        assert!(window.ahead_marked());
        crate::host::fence_seen_for_tests(22);
        window.update(title, len);
        assert!(!window.ahead_marked());
        crate::host::fence_seen_for_tests(0);
        let mut marks = vec![(0, 100, 1, 1), (200, 300, 1, 1)];
        mark_over(&mut marks, (50, 250, 2, 2));
        assert_eq!(marks, vec![(0, 50, 1, 1), (50, 250, 2, 2), (250, 300, 1, 1)]);
        mark_over(&mut marks, (250, 300, 3, 3));
        assert_eq!(marks, vec![(0, 50, 1, 1), (50, 250, 2, 2), (250, 300, 3, 3)], "a neighbour is not joined");
        // Inside one: two remainders around it.
        let mut marks = vec![(0, 300, 1, 1)];
        mark_over(&mut marks, (100, 200, 2, 2));
        assert_eq!(marks, vec![(0, 100, 1, 1), (100, 200, 2, 2), (200, 300, 1, 1)]);
        // Covering several: they go.
        mark_over(&mut marks, (0, 300, 3, 3));
        assert_eq!(marks, vec![(0, 300, 3, 3)]);
        // The same bounds: replaced.
        mark_over(&mut marks, (0, 300, 4, 4));
        assert_eq!(marks, vec![(0, 300, 4, 4)]);
        // Empty: nothing cut, nothing added.
        mark_over(&mut marks, (150, 150, 5, 5));
        assert_eq!(marks, vec![(0, 300, 4, 4)]);
        // Bytes kept exactly once whatever the order.
        let mut marks = Vec::new();
        for (i, m) in [(10, 90), (0, 40), (60, 100), (30, 70), (95, 120)].into_iter().enumerate() {
            mark_over(&mut marks, (m.0, m.1, i as u64, i as u64));
        }
        let mut at = 0;
        for m in &marks {
            assert_eq!(m.0, at, "apart and without gaps: {marks:?}");
            at = m.1;
        }
        assert_eq!(at, 120);
    }

    #[test]
    fn extend_ahead_for_frame_and_card_older_writes_in_mode_2() {
        let _fence = crate::host::fence_test_lock();
        let len = 2 * PAGE;
        let title = memory(len, false);
        let host = crate::host::host().expect("a D3D12 device: this test runs on the adapter");
        let (buffer, data) = host.shared_buffer(len as u64).expect("a buffer");
        let window = Arc::new(Shadow::new(buffer, data, 0, title as u64, len as u64));
        let card = Arc::new(copy_of(title, len).expect("card copy"));
        let (at, n) = (title + 0x1000, 0x200);

        // Mode 2: record frame and extend fence on subsequent same-frame submission.
        window.card_ahead(at, n, 10, 42);
        assert!(super::any_ahead());
        super::record_ahead_frame(500, 42);
        super::extend_ahead_for_frame(501, 25); // different frame: untouched
        crate::host::fence_seen_for_tests(10);
        assert!(window.held_in_with(true, at, at + n).is_empty(), "done=10 released before extend");

        super::extend_ahead_for_frame(500, 20);
        assert_eq!(window.held_in_with(true, at, at + n), vec![(at, at + n)], "extended done=20 holds across later frame lists");

        // Card copy: mode 1 never holds; mode 2 holds only for by==1 (older writes), not by==0 (fence).
        card.card_ahead(at, n, 20, 42);
        assert!(card.held_in_with(false, at, at + n).is_empty());
        assert!(card.held_in_with(true, at, at + n).is_empty(), "by==0 (fence only) does not hold card copy");

        crate::host::fence_seen_for_tests(20);
        crate::host::landing_floor_for_tests(41);
        assert!(card.held_in_with(false, at, at + n).is_empty(), "mode 1 skips card copy even under older writes");
        assert_eq!(card.held_in_with(true, at, at + n), vec![(at, at + n)], "mode 2 holds card copy under unlanded older writes");

        // Clear up marks so later tests see a clean state.
        crate::host::landing_floor_for_tests(u64::MAX);
        crate::host::fence_seen_for_tests(25);
        window.resend_ahead(at, at + n, &[]);
        card.resend_ahead(at, at + n, &[]);
        crate::host::fence_seen_for_tests(0);
    }

    #[test]
    fn marked_ranges_are_taken_around_what_shaders_write() {
        let ranges = vec![(100, 500), (600, 700)];
        let (taken, left) = take_ahead(&ranges, 150, 650, &[(200, 250), (640, 900)]);
        assert_eq!(taken, vec![(150, 200), (250, 500), (600, 640)]);
        assert_eq!(left, vec![(100, 150), (200, 250), (640, 700)]);
        let mut joined = vec![(10, 20)];
        join_into(&mut joined, (20, 30));
        join_into(&mut joined, (40, 50));
        assert_eq!(joined, vec![(10, 30), (40, 50)]);
    }

    /// Memory that stays (`crate::watch` knows its addresses): private, or a
    /// view noted as the runtime notes the title's.
    fn memory(len: usize, view: bool) -> usize {
        use windows_sys::Win32::System::Memory as mem;
        // SAFETY: plain allocations of our own.
        unsafe {
            if !view {
                return mem::VirtualAlloc(std::ptr::null(), len, mem::MEM_RESERVE | mem::MEM_COMMIT, mem::PAGE_READWRITE) as usize;
            }
            let section = mem::CreateFileMappingW(-1isize as _, std::ptr::null(), mem::PAGE_READWRITE, 0, len as u32, std::ptr::null());
            let at = mem::MapViewOfFile(section, mem::FILE_MAP_WRITE, 0, 0, len).Value as usize;
            crate::inplace::title_memory_section(section as usize, len as u64, true);
            crate::title_memory_remapped(at, len);
            crate::inplace::title_memory_view(at, len, section as usize, 0);
            at
        }
    }

    fn random(seed: &mut u64) -> usize {
        *seed ^= *seed << 13;
        *seed ^= *seed >> 7;
        *seed ^= *seed << 17;
        (*seed >> 8) as usize
    }

    /// `VICTORY_FLIGHT_CAPTURE`: a copy goes into the class for a second
    /// from what put it there, again from each later mark; a copy in the
    /// PC's memory never does.
    #[test]
    fn the_class_holds_a_second_from_each_mark_and_never_a_pc_copy() {
        let (a, b) = (memory(PIECE, false), memory(PIECE, false));
        let card = Shadow::unbacked(a as u64, memory(PIECE, false) as *mut u8, PIECE as u64, true);
        let plain = Shadow::unbacked(b as u64, memory(PIECE, false) as *mut u8, PIECE as u64, false);
        assert!(!card.capture_wanted(0), "never marked");
        card.capture_mark(5_000);
        plain.capture_mark(5_000);
        assert!(card.capture_wanted(5_000) && card.capture_wanted(5_999));
        assert!(!card.capture_wanted(5_000 + super::CAPTURE_HOLD_MS), "a second on");
        assert!(!plain.capture_wanted(5_500), "no card side");
        // A later mark holds it longer; an earlier one never shortens it.
        card.capture_mark(5_800);
        card.capture_mark(4_000);
        assert!(card.capture_wanted(6_700) && !card.capture_wanted(6_800));
    }

    /// `VICTORY_FLIGHT_CAPTURE` (d): merged from what flight
    /// N left (its capture), behind N's sends, title memory takes exactly the
    /// bytes N's shaders wrote, whatever went up later (title bytes sent for
    /// the next flight, already in the CPU's side) and whatever the next
    /// flight's shaders write meanwhile. The live side, read while the next
    /// flight is at it, gives title memory what that flight is writing.
    #[test]
    fn a_capture_merged_behind_its_sends_changes_only_what_its_flight_wrote() {
        assert!(crate::safecopy::on());
        const LEN: usize = 2 * PIECE;
        let mut seed = 0x51ed_270b_9e37u64;
        for round in 0..20u32 {
            let base: Vec<u8> = (0..LEN).map(|_| random(&mut seed) as u8).collect();
            // N's shaders, the title bytes sent behind N, the next flight's
            // shaders (a part it cleared and has not filled again).
            let span = |seed: &mut u64| {
                let at = random(seed) % (LEN - 1024) / 16 * 16;
                (at, at + 16 + random(seed) % 900 / 16 * 16)
            };
            let (wrote, sent, next) = (span(&mut seed), span(&mut seed), span(&mut seed));
            let mut end = base.clone();
            end[wrote.0..wrote.1].iter_mut().for_each(|b| *b = !*b);
            // The CPU's side and title memory: as before N, with the title's
            // bytes put in under the flights' writes and sent.
            let mut before = base.clone();
            before[sent.0..sent.1].iter_mut().for_each(|b| *b ^= 0x5a);
            let mut live = end.clone();
            live[sent.0..sent.1].copy_from_slice(&before[sent.0..sent.1]);
            live[next.0..next.1].fill(0);
            for (fetched, exact) in [(&end, true), (&live, false)] {
                let (title, data) = (memory(LEN, false), memory(LEN, false));
                // SAFETY: the test's own memory.
                let bytes = |at: usize| unsafe { std::slice::from_raw_parts_mut(at as *mut u8, LEN) };
                crate::watch::writing(title, LEN);
                bytes(title).copy_from_slice(&before);
                bytes(data).copy_from_slice(&before);
                let copy = Shadow::unbacked(title as u64, data as *mut u8, LEN as u64, true);
                // Sent with 11, behind N's 10.
                copy.card.as_ref().unwrap().dirty.lock().unwrap().push(sent);
                copy.send_up(11, 0);
                let mut scratch = Vec::new();
                for p in 0..2 {
                    let (lo, hi) = (p * PIECE, (p + 1) * PIECE);
                    copy.card_merge_relay(lo, &fetched[lo..hi], 10, &mut scratch);
                }
                let mut want = before.clone();
                want[wrote.0..wrote.1].copy_from_slice(&end[wrote.0..wrote.1]);
                // (Bytes N wrote and the title sent later stay the title's.)
                want[sent.0..sent.1].copy_from_slice(&before[sent.0..sent.1]);
                let changed_outside =
                    (0..LEN).filter(|&i| bytes(title)[i] != before[i] && !(wrote.0..wrote.1).contains(&i)).count();
                if exact {
                    assert!(bytes(title) == &want[..], "round {round}: title memory");
                    assert!(bytes(data) == &want[..], "round {round}: the CPU's side");
                    assert_eq!(changed_outside, 0, "round {round}");
                } else if (next.0..next.1).any(|i| !(sent.0..sent.1).contains(&i) && !(wrote.0..wrote.1).contains(&i) && before[i] != 0) {
                    assert!(changed_outside > 0, "round {round}: the live side brings the next flight's bytes");
                }
            }
        }
    }

    /// `parallel_copy_back`: one landing of fetched pieces, as `Host::relay_card_back`
    /// lands them (`crate::land::ordered`, `crate::land::jobs`, a run per copy
    /// within a job), on `threads` threads (1: on this one alone). Two copies
    /// that hold the same title memory (`b` over the middle of `a`'s), pieces
    /// of any size, overlapping and in the same blocks. Returns title memory
    /// and the two CPU sides afterwards.
    fn parback_landing(seed: u64, threads: usize) -> (Vec<u8>, Vec<u8>, Vec<u8>, bool) {
        const LEN: usize = 12 * PIECE;
        const B_AT: usize = 4 * PIECE + 4096;
        const B_LEN: usize = 6 * PIECE;
        let mut seed = seed;
        let base: Vec<u8> = (0..LEN).map(|_| random(&mut seed) as u8).collect();
        let (title, a_data, b_data) = (memory(LEN, false), memory(LEN, false), memory(B_LEN, false));
        // SAFETY: the test's own memory.
        let bytes = |at: usize, len: usize| unsafe { std::slice::from_raw_parts_mut(at as *mut u8, len) };
        crate::watch::writing(title, LEN);
        bytes(title, LEN).copy_from_slice(&base);
        bytes(a_data, LEN).copy_from_slice(&base);
        bytes(b_data, B_LEN).copy_from_slice(&base[B_AT..B_AT + B_LEN]);
        let a = Shadow::unbacked(title as u64, a_data as *mut u8, LEN as u64, true);
        let b = Shadow::unbacked((title + B_AT) as u64, b_data as *mut u8, B_LEN as u64, true);
        // What each copy's card holds now: its bytes, some runs changed.
        let mut a_now = base.clone();
        let mut b_now = base[B_AT..B_AT + B_LEN].to_vec();
        for k in 0..200 {
            let now = if k % 3 == 0 { &mut b_now } else { &mut a_now };
            let at = random(&mut seed) % now.len() / 4 * 4;
            let n = (4 + random(&mut seed) % 3000 / 4 * 4).min(now.len() - at);
            now[at..at + n].fill(random(&mut seed) as u8);
        }
        // The pieces flagged (copy, offsets), each within one block of title
        // memory, any length, overlapping one another.
        let mut flagged: Vec<(usize, usize, usize)> = Vec::new();
        for _ in 0..random(&mut seed) % 120 + 1 {
            let which = random(&mut seed) % 3 / 2;
            let (start, len) = if which == 0 { (title, LEN) } else { (title + B_AT, B_LEN) };
            let lo = random(&mut seed) % len / 4 * 4;
            let block_end = ((start + lo) / PIECE + 1) * PIECE - start;
            let hi = (lo + 4 + random(&mut seed) % PIECE / 4 * 4).min(block_end).min(len);
            if lo < hi {
                flagged.push((which, lo, hi));
            }
        }
        let copies = [(&a, &a_now), (&b, &b_now)];
        let keys: Vec<crate::land::Piece> =
            flagged.iter().map(|&(w, lo, hi)| (copies[w].0.id(), copies[w].0.span().0 as usize + lo, hi - lo)).collect();
        // Fetched bytes, one after the other, as the fetch lays them down.
        let mut fetched: Vec<u8> = Vec::new();
        let pieces: Vec<(usize, usize, usize, usize)> = crate::land::ordered(&keys)
            .into_iter()
            .map(|(i, at, len)| {
                let w = flagged[i].0;
                let lo = at - copies[w].0.span().0 as usize;
                let off = fetched.len();
                fetched.extend_from_slice(&copies[w].1[lo..lo + len]);
                (w, lo, lo + len, off)
            })
            .collect();
        let data = fetched.as_ptr() as usize;
        let titles: Vec<(usize, usize)> = pieces.iter().map(|&(w, lo, hi, _)| (copies[w].0.span().0 as usize + lo, hi - lo)).collect();
        let jobs = crate::land::jobs(&titles);
        crate::land::each_on(threads, jobs.len(), &|j| {
            let mut notes = crate::land::Notes::default();
            for run in pieces[jobs[j].clone()].chunk_by(|x, y| x.0 == y.0) {
                let addressed: Vec<(usize, usize, usize)> = run.iter().map(|&(_, lo, hi, off)| (lo, hi, data + off)).collect();
                // SAFETY: the fetched bytes are `fetched`'s, which stay.
                unsafe { copies[run[0].0].0.land_card(&addressed, 0, &mut notes) };
            }
            notes.flush();
        });
        let landed = bytes(title, LEN) != &base[..];
        (bytes(title, LEN).to_vec(), bytes(a_data, LEN).to_vec(), bytes(b_data, B_LEN).to_vec(), landed)
    }

    /// `parallel_copy_back`: a landing leaves the same title memory and the same
    /// CPU sides on one thread, on the launch count (4) and on the counts
    /// `parallel_copy_back` asks for (8, 16), whatever the pieces.
    #[test]
    fn a_landing_leaves_the_same_bytes_on_any_count_of_threads() {
        assert!(crate::safecopy::on());
        let mut landed = 0;
        for round in 0..20u64 {
            let seed = 0x5eed_0000 + round * 7919;
            let one = parback_landing(seed, 1);
            landed += usize::from(one.3);
            for threads in [4, 8, 16] {
                let many = parback_landing(seed, threads);
                assert!(one.0 == many.0, "round {round}, {threads} threads: title memory");
                assert!(one.1 == many.1 && one.2 == many.2, "round {round}, {threads} threads: the CPU's sides");
            }
        }
        assert!(landed >= 15, "the landings changed title memory in {landed} of 20 rounds");
    }

    /// `parallel_copy_back`: what tells the title a flight is done (here a value
    /// stored after `crate::land::each_on` returns, as `Host::relay_land`
    /// sets fences after its landing) is never seen before every job's
    /// bytes: a thread that sees the value finds every piece in title
    /// memory, however slow the last job is.
    #[test]
    fn the_title_is_told_only_after_every_piece_landed() {
        use std::sync::atomic::AtomicU64;
        const JOBS: usize = 24;
        const SPAN: usize = 4096;
        let title = memory(JOBS * SPAN, false);
        let (told, looked) = (AtomicU64::new(0), AtomicU64::new(0));
        std::thread::scope(|s| {
            let watcher = s.spawn(|| {
                for round in 1..=200u64 {
                    while told.load(Ordering::Acquire) < round {
                        std::hint::spin_loop();
                    }
                    for j in 0..JOBS {
                        // SAFETY: the test's memory; every job writes its span
                        // before the value is stored.
                        let at = unsafe { std::slice::from_raw_parts((title + j * SPAN) as *const u8, SPAN) };
                        assert!(at.iter().all(|&b| b == round as u8), "told {round} before job {j} landed");
                    }
                    looked.store(round, Ordering::Release);
                }
            });
            for round in 1..=200u64 {
                crate::land::each_on(8, JOBS, &|j| {
                    if j == JOBS - 1 || j as u64 == round % JOBS as u64 {
                        std::thread::sleep(std::time::Duration::from_micros(300));
                    }
                    // SAFETY: the test's memory, a span per job.
                    unsafe { std::ptr::write_bytes((title + j * SPAN) as *mut u8, round as u8, SPAN) };
                });
                told.store(round, Ordering::Release);
                // The next landing once the watcher has looked at this one.
                while looked.load(Ordering::Acquire) < round && !watcher.is_finished() {
                    std::hint::spin_loop();
                }
            }
            watcher.join().expect("never told early");
        });
    }

    /// [`Shadow::land_card`] leaves title memory and the CPU's side as
    /// [`Shadow::card_merge_relay`] does, with title bytes that went up
    /// behind the fetch, or have not gone up, left out.
    #[test]
    fn pieces_land_as_the_merge_one_by_one_lands_them() {
        assert!(crate::safecopy::on());
        const LEN: usize = 3 * PIECE;
        let mut seed = 0x1234_5678_9abcu64;
        for view in [false, true] {
            let (a, b) = (memory(LEN, view), memory(LEN, view));
            let (Some(one), Some(many)) = (copy_of(a, LEN), copy_of(b, LEN)) else {
                return; // no host GPU
            };
            // SAFETY: the two memories and the two mappings.
            let bytes = |at: usize| unsafe { std::slice::from_raw_parts_mut(at as *mut u8, LEN) };
            for round in 0..40u32 {
                let base: Vec<u8> = (0..LEN).map(|_| random(&mut seed) as u8).collect();
                let (mut held, mut title, mut now) = (base.clone(), base.clone(), base);
                let (mut dirty, mut sent) = (Vec::new(), Vec::new());
                for k in 0..120 {
                    let at = random(&mut seed) % LEN / 4 * 4;
                    let n = (random(&mut seed) % 900 / 4 * 4).min(LEN - at);
                    match k % 4 {
                        0 | 1 => now[at..at + n].fill(random(&mut seed) as u8),
                        2 => title[at..at + n].fill(random(&mut seed) as u8),
                        // Title bytes put into the CPU's side meanwhile.
                        _ => {
                            let byte = random(&mut seed) as u8;
                            held[at..at + n].fill(byte);
                            title[at..at + n].fill(byte);
                            if k % 8 == 3 {
                                dirty.push((at, at + n));
                            } else {
                                sent.push((at, at + n, u64::from(round % 3) + (k as u64 / 16)));
                            }
                        }
                    }
                }
                let after = 4u64;
                for (shadow, at) in [(&one, a), (&many, b)] {
                    crate::watch::writing(at, LEN);
                    bytes(at).copy_from_slice(&title);
                    bytes(shadow.data as usize).copy_from_slice(&held);
                    let card = shadow.card.as_ref().expect("made with one");
                    *card.dirty.lock().unwrap() = dirty.clone();
                    *card.sent.lock().unwrap() = super::SentRuns::of(&sent);
                }
                let pieces: Vec<(usize, usize)> = (0..3).map(|p| (p * PIECE + 16, (p + 1) * PIECE - 4)).collect();
                let mut scratch = Vec::new();
                for &(lo, hi) in &pieces {
                    one.card_merge_relay(lo, &now[lo..hi], after, &mut scratch);
                }
                let addressed: Vec<(usize, usize, usize)> =
                    pieces.iter().map(|&(lo, hi)| (lo, hi, now.as_ptr() as usize + lo)).collect();
                let mut notes = crate::land::Notes::default();
                // SAFETY: the fetched bytes are `now`'s.
                unsafe { many.land_card(&addressed, after, &mut notes) };
                notes.flush();
                assert!(bytes(a) == bytes(b), "title memory, round {round}");
                assert!(bytes(one.data as usize) == bytes(many.data as usize), "the CPU's side, round {round}");
            }
        }
    }

    /// Landings of one copy on several threads, the title writing dwords of
    /// the same blocks, and the title's bytes put into the CPU's side under
    /// the shaders' writes ([`Shadow::merge_under_writes`]), all at once. The
    /// card has never received the title's bytes: what is fetched holds older
    /// ones there, which must not be taken for shaders' writes.
    #[test]
    fn landings_and_title_bytes_going_in_keep_each_others_bytes() {
        assert!(crate::safecopy::on());
        const BLOCKS: usize = 16;
        const LEN: usize = BLOCKS * PIECE;
        let title = memory(LEN, true);
        let Some(shadow) = copy_of(title, LEN) else {
            return; // no host GPU
        };
        shadow.pending.lock().unwrap().push((title, title + LEN));
        shadow.has_pending.store(true, Ordering::Release);
        // SAFETY: committed, aligned; touched as atomics or by the landing's
        // stores of whole dwords.
        let dword = |i: usize| unsafe { &*((title + i * 4) as *const AtomicU32) };
        let stop = AtomicBool::new(false);
        std::thread::scope(|s| {
            let writer = s.spawn(|| {
                let mut value = 1u32;
                while !stop.load(Ordering::Relaxed) {
                    for i in (1..LEN / 4).step_by(4 * 331) {
                        assert_eq!(dword(i).swap(value, Ordering::Relaxed), value - 1, "dword {i}: undone");
                    }
                    value += 1;
                    std::thread::sleep(std::time::Duration::from_micros(200));
                }
                value - 1
            });
            s.spawn(|| {
                while !stop.load(Ordering::Relaxed) {
                    let mut runs = usize::MAX;
                    assert!(!shadow.merge_under_writes(title, LEN, &mut runs));
                    // Sent up, as the preparing of a submission would: noted
                    // with a number behind the fetches'.
                    let card = shadow.card.as_ref().expect("made with one");
                    let mut dirty = card.dirty.lock().unwrap();
                    let mut sent = card.sent.lock().unwrap();
                    sent.note(9, std::mem::take(&mut *dirty));
                }
            });
            let mut now = vec![0u8; LEN];
            for round in 1..200u32 {
                for block in (0..BLOCKS).filter(|b| (*b as u32 * 5 + round) % 3 != 0) {
                    for i in (block * PIECE / 4 + 3..(block + 1) * PIECE / 4).step_by(4) {
                        now[i * 4..i * 4 + 4].copy_from_slice(&(round << 20 | i as u32).to_le_bytes());
                    }
                }
                let at = now.as_ptr() as usize;
                crate::land::each(BLOCKS, &|b| {
                    let mut notes = crate::land::Notes::default();
                    let (lo, hi) = (b * PIECE, (b + 1) * PIECE);
                    // SAFETY: the fetched bytes are `now`'s; each block once.
                    unsafe { shadow.land_card(&[(lo, hi, at + lo)], 8, &mut notes) };
                    notes.flush();
                });
                for i in (3..LEN / 4).step_by(4 * 53) {
                    let expect = u32::from_le_bytes(now[i * 4..i * 4 + 4].try_into().expect("four"));
                    assert_eq!(dword(i).load(Ordering::Relaxed), expect, "round {round} dword {i}");
                }
            }
            stop.store(true, Ordering::Relaxed);
            let last = writer.join().expect("nothing undone");
            assert!((1..LEN / 4).step_by(4 * 331).all(|i| dword(i).load(Ordering::Relaxed) == last));
        });
    }
}

#[cfg(test)]
mod lazy_tests {
    use super::{PIECE, Shadow};
    use crate::lazy::PAGE;
    use std::sync::atomic::Ordering;
    use windows_sys::Win32::System::Memory as mem;

    const LEN: usize = 1 << 20;

    /// Private memory registered as an `XMemAllocDefault` block, a copy in
    /// the card's memory of its `LEN` bytes from 64 KiB on (CPU side as
    /// title memory: `pattern`), and the block's start.
    fn lazy_copy(pattern: u8) -> (std::sync::Arc<Shadow>, usize) {
        assert!(crate::lazy::on());
        // SAFETY: plain allocations of our own.
        let (block, data) = unsafe {
            (
                mem::VirtualAlloc(std::ptr::null(), LEN + 2 * PIECE, mem::MEM_RESERVE | mem::MEM_COMMIT | 0x20_0000, mem::PAGE_READWRITE) as usize,
                mem::VirtualAlloc(std::ptr::null(), LEN, mem::MEM_RESERVE | mem::MEM_COMMIT, mem::PAGE_READWRITE) as usize,
            )
        };
        assert!(block != 0 && data != 0);
        // (Other tests' copies are never dropped: those of memory that was
        // where this is now.)
        crate::lazy::forget_copies(block, block + LEN + 2 * PIECE);
        crate::lazy::title_memory_private(block, LEN + 2 * PIECE);
        let title = block + PIECE;
        for i in 0..LEN {
            // SAFETY: inside the two allocations.
            unsafe {
                ((title + i) as *mut u8).write((i as u8).wrapping_mul(pattern));
                ((data + i) as *mut u8).write((i as u8).wrapping_mul(pattern));
            }
        }
        (Shadow::unbacked(title as u64, data as *mut u8, LEN as u64, true), block)
    }

    fn protection(at: usize) -> u32 {
        // SAFETY: plain data filled in by the query.
        let mut info: mem::MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: a valid out pointer of the right size.
        unsafe { mem::VirtualQuery(at as *const _, &mut info, size_of_val(&info)) };
        info.Protect
    }

    fn land(shadow: &Shadow, now: &[u8], blocks: std::ops::Range<usize>) {
        let pieces: Vec<(usize, usize, usize)> =
            blocks.map(|b| (b * PIECE, (b + 1) * PIECE, now.as_ptr() as usize + b * PIECE)).collect();
        let mut notes = crate::land::Notes::default();
        // SAFETY: the fetched bytes are `now`'s.
        unsafe { shadow.land_card(&pieces, 0, &mut notes) };
        notes.flush();
    }

    fn held(shadow: &Shadow) -> &[u8] {
        // SAFETY: the copy's CPU side, `LEN` bytes.
        unsafe { std::slice::from_raw_parts(shadow.data, LEN) }
    }

    fn ahead(shadow: &Shadow) -> usize {
        let start = shadow.start as usize;
        shadow.lazy_runs(start, start + LEN).map_or(0, |runs| LEN - runs.iter().map(|r| r.1 - r.0).sum::<usize>())
    }

    /// A landing leaves title memory as it was where the copy may hold the
    /// card's bytes ahead of it; the title's read of such a page, and ours,
    /// fault and see the card's bytes; a refresh does not read them; a page
    /// the title wrote since the copy took it lands as before; a copy read
    /// too often lands as before from then on, all of it put into title
    /// memory first.
    #[test]
    fn a_lazy_landing_is_put_in_title_memory_when_the_cpu_reads_it() {
        let (shadow, block) = lazy_copy(3);
        let title = shadow.start as usize;
        // The title wrote a byte of page 40 that the copy has not taken.
        // SAFETY: inside the allocation.
        unsafe { ((title + 40 * PAGE + 5) as *mut u8).write(0xEE) };
        let mut now = held(&shadow).to_vec();
        for (i, byte) in now.iter_mut().enumerate() {
            if i % 512 == 7 {
                *byte ^= 0x5A;
            }
        }
        let before: Vec<u8> = held(&shadow).to_vec();
        land(&shadow, &now, 0..LEN / PIECE);
        assert!(shadow.lazy.load(Ordering::Relaxed) >= 2, "the copy is lazy");
        assert_eq!(held(&shadow), &now[..], "the CPU's side holds the card's bytes");
        // Page 40 landed as before: the title's byte and the card's.
        let page40 = |i: usize| {
            // SAFETY: inside the allocation, read-write.
            unsafe { ((title + 40 * PAGE + i) as *const u8).read_volatile() }
        };
        assert_eq!(protection(title + 40 * PAGE), mem::PAGE_READWRITE);
        assert_eq!(page40(5), 0xEE);
        assert_eq!(page40(7), now[40 * PAGE + 7]);
        assert_eq!(ahead(&shadow), LEN - PAGE, "every other page is ahead");
        assert_eq!(protection(title), mem::PAGE_NOACCESS);

        // A refresh of all of it reads no page ahead (and takes page 40,
        // which then goes up).
        shadow.copy(title, title + LEN);
        assert_eq!(ahead(&shadow), LEN - PAGE);
        assert_eq!(held(&shadow)[..40 * PAGE], now[..40 * PAGE]);
        shadow.take_dirty();

        // A second landing: into the copy alone, page 40 too now.
        for byte in now.iter_mut().step_by(1000) {
            *byte = byte.wrapping_add(1);
        }
        land(&shadow, &now, 0..LEN / PIECE);
        assert_eq!(ahead(&shadow), LEN);
        assert_eq!(held(&shadow), &now[..]);

        // The title's read: the card's bytes, the page read-write again.
        // SAFETY: inside the allocation; the fault is taken by the lazy copy.
        let read = unsafe { ((title + 3 * PAGE + 1000) as *const u8).read_volatile() };
        assert_eq!(read, now[3 * PAGE + 1000]);
        assert_eq!(protection(title + 3 * PAGE), mem::PAGE_READWRITE);
        // SAFETY: as above.
        let page = unsafe { std::slice::from_raw_parts((title + 3 * PAGE) as *const u8, PAGE) };
        assert_eq!(page, &now[3 * PAGE..4 * PAGE]);
        // A write lands the page first, then goes in.
        // SAFETY: as above.
        unsafe { ((title + 9 * PAGE + 4) as *mut u8).write_volatile(0x11) };
        // SAFETY: as above.
        let page = unsafe { std::slice::from_raw_parts((title + 9 * PAGE) as *const u8, PAGE) };
        assert_eq!(page[4], 0x11);
        assert_eq!(page[..4], now[9 * PAGE..9 * PAGE + 4]);
        assert_eq!(page[5..], now[9 * PAGE + 5..10 * PAGE]);
        // Ours: a copy that faults, and a read asked through the kernel's way.
        let mut got = vec![0u8; 2 * PAGE];
        assert!(crate::host::read_into((title + 20 * PAGE + 100) as *const u8, &mut got));
        assert_eq!(got, now[20 * PAGE + 100..22 * PAGE + 100]);
        // Pages 3, 9, 20, 21 and 22 landed.
        assert_eq!(ahead(&shadow), LEN - 5 * PAGE);
        assert_ne!(before, now);

        // Read too often: 64 more pages in this second turn it off.
        for p in 50..130 {
            // SAFETY: as above.
            let read = unsafe { ((title + p * PAGE) as *const u8).read_volatile() };
            assert_eq!(read, now[p * PAGE]);
        }
        land(&shadow, &now, 0..1);
        assert_eq!(shadow.lazy.load(Ordering::Relaxed), 1, "lands as before");
        assert_eq!(ahead(&shadow), 0);
        // SAFETY: inside the allocation, all of it read-write now.
        let all = unsafe { std::slice::from_raw_parts(title as *const u8, LEN) };
        for p in 0..LEN / PAGE {
            assert_eq!(protection(title + p * PAGE), mem::PAGE_READWRITE, "page {p}");
            if p != 9 && p != 40 {
                assert_eq!(all[p * PAGE..(p + 1) * PAGE], now[p * PAGE..(p + 1) * PAGE], "page {p}");
            }
        }
        crate::lazy::freed(block, 0);
        // (Kept: its pages were noted as landed, which another test's memory
        // at the same addresses would be taken for, `watch::landed_lately`.)
        let _ = block;
    }

    /// Landings on the landing threads, blocks of one lazy copy at once,
    /// while another thread reads pages of it (each fault waits for the
    /// landing of its page, never for ever): what is read is never older
    /// than the last landing done, and each landing done is all there. (No
    /// refresh meanwhile: a refresh never takes ranges being landed.)
    #[test]
    fn lazy_landings_and_reads_on_several_threads() {
        let (shadow, block) = lazy_copy(7);
        let title = shadow.start as usize;
        let stop = std::sync::atomic::AtomicBool::new(false);
        let done = std::sync::atomic::AtomicU32::new(0);
        std::thread::scope(|s| {
            s.spawn(|| {
                let mut seed = 0x9e37_79b9u64;
                while !stop.load(Ordering::Relaxed) {
                    seed ^= seed << 13;
                    seed ^= seed >> 7;
                    seed ^= seed << 17;
                    let at = title + (seed as usize % (LEN / 8)) * 8;
                    let landed = done.load(Ordering::Acquire);
                    // SAFETY: inside the allocation; a fault is the lazy
                    // copy's.
                    let round = unsafe { (at as *const u32).read_volatile() };
                    assert!(round >= landed, "{round} read after landing {landed} at {at:#x}");
                    // (Few enough a second to stay lazy.)
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
            });
            // (Stops the reader on a panic too: the scope waits for it.)
            struct Stop<'a>(&'a std::sync::atomic::AtomicBool);
            impl Drop for Stop<'_> {
                fn drop(&mut self) {
                    self.0.store(true, Ordering::Relaxed);
                }
            }
            let _stop = Stop(&stop);
            let mut now = vec![0u8; LEN];
            for round in 1..120u32 {
                for word in now.chunks_exact_mut(4) {
                    word.copy_from_slice(&round.to_le_bytes());
                }
                let at = now.as_ptr() as usize;
                crate::land::each(LEN / PIECE, &|b| {
                    let mut notes = crate::land::Notes::default();
                    let (lo, hi) = (b * PIECE, (b + 1) * PIECE);
                    // SAFETY: the fetched bytes are `now`'s; each block once.
                    unsafe { shadow.land_card(&[(lo, hi, at + lo)], 0, &mut notes) };
                    notes.flush();
                });
                done.store(round, Ordering::Release);
                if round < 60 {
                    assert!(shadow.lazy.load(Ordering::Relaxed) >= 2, "lazy still at landing {round}");
                }
                // A page every other round in the first half (lazy all
                // along), seven a round in the second (read too often then:
                // as before).
                let pages: Vec<usize> = match round {
                    60.. => (round as usize % 37..LEN / PAGE).step_by(37).collect(),
                    _ if round % 2 == 0 => vec![round as usize * 13 % (LEN / PAGE)],
                    _ => Vec::new(),
                };
                for p in pages {
                    // SAFETY: as above.
                    let got = unsafe { ((title + p * PAGE + 4 * (round as usize % 1024)) as *const u32).read_volatile() };
                    assert_eq!(got, round, "page {p} after landing {round}");
                }
                std::thread::sleep(std::time::Duration::from_millis(if round < 60 { 8 } else { 1 }));
            }
            assert_eq!(shadow.lazy.load(Ordering::Relaxed), 1, "read too often in the end");
            stop.store(true, Ordering::Relaxed);
        });
        crate::lazy::freed(block, 0);
        // (Kept: its pages were noted as landed, which another test's memory
        // at the same addresses would be taken for, `watch::landed_lately`.)
        let _ = block;
    }

    /// The write watch makes a whole block read-write or read-only, over the
    /// pages a lazy copy holds ahead too: those are shut again (`keep_ahead`),
    /// or the title would read their stale bytes with no fault.
    #[test]
    fn a_protection_over_pages_ahead_does_not_open_them() {
        use windows_sys::Win32::System::Memory::{PAGE_READWRITE, VirtualProtect};
        let (shadow, block) = lazy_copy(10);
        let title = shadow.start as usize;
        assert_eq!(shadow.update(title, LEN), LEN);
        shadow.take_dirty();
        let mut now = held(&shadow).to_vec();
        now[..PIECE].iter_mut().step_by(64).for_each(|b| *b ^= 0x5A);
        land(&shadow, &now, 0..1);
        assert_eq!(ahead(&shadow), PIECE, "left behind");
        let mut old = 0;
        // SAFETY: the test's own memory; what the watch's unguard does.
        unsafe { VirtualProtect(title as *const _, PIECE, PAGE_READWRITE, &mut old) };
        crate::lazy::keep_ahead(title, PIECE);
        let mut got = vec![0u8; PAGE];
        // SAFETY: a faulting read here lands the page (the handler).
        unsafe { std::ptr::copy_nonoverlapping(title as *const u8, got.as_mut_ptr(), PAGE) };
        assert_eq!(got, now[..PAGE], "the card's bytes, by a fault");
        let _ = block;
    }

    /// What a lazy landing leaves behind is told as written to what else
    /// reads the memory by the write journal (textures, descriptors: here a
    /// tracker), though nothing wrote the memory; reading it then gets the
    /// card's bytes.
    #[test]
    fn what_is_left_behind_is_told_as_written() {
        let (shadow, block) = lazy_copy(9);
        let title = shadow.start as usize;
        let tracker = crate::watch::track(title, LEN, false).expect("write-watched memory");
        // What the copy was made of, taken, by both.
        tracker.take(title, title + LEN);
        assert_eq!(tracker.take(title, title + LEN), vec![]);
        assert_eq!(shadow.update(title, LEN), LEN);
        // (Sent up, as before the next submission.)
        shadow.take_dirty();
        assert_eq!(shadow.update(title, LEN), 0);
        let mut now = held(&shadow).to_vec();
        for round in 0..3u8 {
            now[..3 * PIECE].iter_mut().step_by(64).for_each(|b| *b ^= 0x81 ^ round);
            land(&shadow, &now, 0..3);
            assert_eq!(ahead(&shadow), 3 * PIECE, "left behind");
            let told = tracker.take(title, title + LEN);
            assert!(told.iter().any(|&(a, b)| a <= title && title + 3 * PIECE <= b), "told {told:x?}, round {round}");
            // The lazy copy is up to date with it: nothing to refresh.
            assert_eq!(shadow.update(title, LEN), 0, "round {round}");
            assert_eq!(held(&shadow)[..3 * PIECE], now[..3 * PIECE]);
        }
        // A block with pages ahead and one the title wrote, landed as before:
        // the copy takes that page again (the kernel names it), and holds
        // the title's byte beside the card's.
        let page = PIECE + 2 * PAGE;
        crate::lazy::land_range(title + page, PAGE, crate::lazy::Who::Other);
        // SAFETY: inside the allocation, read-write now.
        unsafe { ((title + page + 5) as *mut u8).write_volatile(0xEE) };
        now[..3 * PIECE].iter_mut().step_by(64).for_each(|b| *b ^= 0x42);
        land(&shadow, &now, 0..3);
        assert_eq!(ahead(&shadow), 3 * PIECE - PAGE);
        assert!(shadow.update(title, LEN) > 0, "the title's write is taken");
        assert_eq!(held(&shadow)[page + 5], 0xEE);
        assert_eq!(held(&shadow)[page + 64], now[page + 64]);
        now[page + 5] = 0xEE;
        let mut got = vec![0u8; 3 * PIECE];
        crate::host::copy_mapped(got.as_mut_ptr(), title as *const u8, got.len(), false);
        assert_eq!(got, now[..3 * PIECE]);
        assert_eq!(ahead(&shadow), 0, "landed for the reader");
        crate::lazy::freed(block, 0);
    }

    /// Memory freed under a lazy copy keeps no page of ours inaccessible,
    /// and the copy is lazy no more.
    #[test]
    fn freed_memory_keeps_no_page_ahead() {
        let (shadow, block) = lazy_copy(5);
        let title = shadow.start as usize;
        let mut now = held(&shadow).to_vec();
        now.iter_mut().step_by(300).for_each(|b| *b ^= 0xFF);
        land(&shadow, &now, 0..4);
        assert_eq!(ahead(&shadow), 4 * PIECE);
        assert_eq!(protection(title + PAGE), mem::PAGE_NOACCESS);
        crate::title_memory_freed(block, 0);
        assert_eq!(ahead(&shadow), 0);
        for p in 0..4 * PIECE / PAGE {
            assert_eq!(protection(title + p * PAGE), mem::PAGE_READWRITE, "page {p}");
        }
        // Lands as before: into title memory.
        now.iter_mut().step_by(301).for_each(|b| *b ^= 0x0F);
        land(&shadow, &now, 0..1);
        assert_eq!(shadow.lazy.load(Ordering::Relaxed), 1);
        // SAFETY: inside the allocation.
        let page = unsafe { std::slice::from_raw_parts(title as *const u8, PIECE) };
        assert!(page.iter().zip(&now).enumerate().all(|(i, (a, b))| i % 301 != 0 || a == b));
        // (Kept: its pages were noted as landed, which another test's memory
        // at the same addresses would be taken for, `watch::landed_lately`.)
        let _ = block;
    }
}

struct Entry {
    end: u64,
    shadow: Option<Arc<Shadow>>,
    /// A pending maker of its copy and the identity of this registration
    /// until the copy is published ([`shadow_tickets`]).
    building: Option<Arc<Mutex<()>>>,
}

/// Title buffers by (start address, resource), with their copy once made.
///
/// Read by every view a draw names, on all recording threads at once, and
/// written when a buffer comes, goes or gets its copy: readers share it.
static BUFFERS: std::sync::RwLock<BTreeMap<(u64, usize), Entry>> = std::sync::RwLock::new(BTreeMap::new());

fn buffers() -> std::sync::RwLockWriteGuard<'static, BTreeMap<(u64, usize), Entry>> {
    let map = BUFFERS.write().unwrap_or_else(|e| e.into_inner());
    // What threads remember of it ([`FOUND`]) is of before.
    BUFFERS_CHANGED.fetch_add(1, Ordering::SeqCst);
    map
}

/// How often [`BUFFERS`] was taken to be changed.
static BUFFERS_CHANGED: AtomicU64 = AtomicU64::new(1);

/// Answers a thread remembers.
const FOUND_MOST: usize = 1024;

/// An ask (address, bytes), the count of changes it was answered at, and the
/// answer.
type Found = (u64, u64, u64, std::sync::Weak<Shadow>);

thread_local! {
    /// The last answers of [`lookup`] out of [`BUFFERS`], by a hash of the
    /// ask: the same buffers are asked about draw after draw, from five
    /// threads, each time through the map's lock and a dozen of its nodes
    /// (7 % of the recording threads' time, profile waits-1).
    static FOUND: std::cell::RefCell<Vec<Found>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Whether [`FOUND`] is kept (`VICTORY_QUICK_FIND=0`: not).
fn quick_find() -> bool {
    crate::toggled!("VICTORY_QUICK_FIND")
}

fn found_at(address: u64, len: u64) -> usize {
    let h = (address ^ len.rotate_left(32)).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    (h >> 54) as usize % FOUND_MOST
}

/// What this thread remembers of an ask, if nothing changed since.
fn found(address: u64, len: u64) -> Option<Arc<Shadow>> {
    let changed = BUFFERS_CHANGED.load(Ordering::SeqCst);
    let shadow = FOUND.with(|f| {
        let f = f.borrow();
        let (a, n, at, shadow) = f.get(found_at(address, len))?;
        ((*a, *n, *at) == (address, len, changed)).then(|| shadow.upgrade()).flatten()
    })?;
    // Whoever takes the map to let a copy go that nobody holds finds it held
    // now, or had counted before: then it is not handed out.
    std::sync::atomic::fence(Ordering::SeqCst);
    (BUFFERS_CHANGED.load(Ordering::SeqCst) == changed).then_some(shadow)
}

/// Remembers an answer given while `changed` was the count.
fn remember(address: u64, len: u64, changed: u64, shadow: &Arc<Shadow>) {
    FOUND.with(|f| {
        let mut f = f.borrow_mut();
        if f.is_empty() {
            f.resize_with(FOUND_MOST, || (0, 0, 0, std::sync::Weak::new()));
        }
        f[found_at(address, len)] = (address, len, changed, Arc::downgrade(shadow));
    });
}

fn buffers_read() -> std::sync::RwLockReadGuard<'static, BTreeMap<(u64, usize), Entry>> {
    BUFFERS.read().unwrap_or_else(|e| e.into_inner())
}

/// A title buffer exists at `start` (`len` bytes).
pub(crate) fn register(resource: usize, start: u64, len: u64) {
    buffers().insert(
        (start, resource),
        Entry {
            end: start + len,
            shadow: None,
            building: None,
        },
    );
}

/// The title released it; lists that still hold its copy keep it alive.
pub(crate) fn unregister(resource: usize, start: u64) {
    buffers().remove(&(start, resource));
}

/// The title buffer holding `address`, as (start, length), without making
/// its copy (diagnostics: which buffer a dropped program's root view names).
#[cfg(feature = "diagnostics")]
pub(crate) fn extent(address: u64) -> Option<(u64, u64)> {
    buffers()
        .range(..=(address, usize::MAX))
        .rev()
        .take(64)
        .find(|(_, e)| e.end > address)
        .map(|(k, e)| (k.0, e.end - k.0))
}

/// `wc_no_back`: whether a host copy other than `id` holds any of title
/// memory `[start, end)` (a title buffer's, as `lookup` finds them among the
/// 256 that start below, or a window); `None` if a table was busy.
fn others_hold(id: u64, start: usize, end: usize) -> Option<bool> {
    let (start, end) = (start as u64, end as u64);
    {
        let map = BUFFERS.try_read().ok()?;
        let other = map.range(..(end, 0)).rev().take(256).any(|(_, e)| {
            e.end > start && e.shadow.as_ref().is_some_and(|s| s.id != id)
        });
        if other {
            return Some(true);
        }
    }
    let loose = LOOSE.try_read().ok()?;
    Some(loose.range((start.saturating_sub(WINDOW), 0)..(end, 0)).any(|(key, s)| key.0 + key.1 > start && s.id != id))
}

/// Title memory `[at, at + len)` is about to show something else or be
/// given up: what is in place there (`crate::inplace`) is taken out of the
/// tables, so that the next ask makes a copy or opens the memory anew, and
/// goes when no list and no slot holds it any more. Returns how many.
pub(crate) fn in_place_let_go(at: u64, len: u64) -> u64 {
    let end = at.saturating_add(len);
    let mut gone: Vec<Arc<Shadow>> = Vec::new();
    {
        let mut map = LOOSE.write().unwrap_or_else(|e| e.into_inner());
        let keys: Vec<(u64, u64)> = map
            .range((at.saturating_sub(WINDOW), 0)..(end, 0))
            .filter(|(key, shadow)| shadow.place.is_some() && key.0 + key.1 > at)
            .map(|(key, _)| *key)
            .collect();
        gone.extend(keys.into_iter().filter_map(|key| map.remove(&key)));
    }
    {
        // As `lookup` finds a buffer: among the 256 that start below.
        let mut map = buffers();
        for (_, entry) in map.range_mut(..(end, 0)).rev().take(256) {
            if entry.end > at && entry.shadow.as_ref().is_some_and(|s| s.place.is_some()) {
                gone.extend(entry.shadow.take());
            }
        }
    }
    let n = gone.len() as u64;
    for shadow in gone {
        if shadow.window {
            crate::winaudit::window_gone(shadow.start, shadow.len, crate::winaudit::Gone::Unmapped);
        }
        crate::host::retire(shadow);
    }
    n
}

/// For the in-place census (`crate::inplace`): the title buffers (start,
/// bytes, false) and the windows outside buffers that have a copy (start,
/// bytes, true).
pub(crate) fn spans() -> Vec<(u64, u64, bool)> {
    let mut spans: Vec<(u64, u64, bool)> = buffers_read().iter().map(|(key, entry)| (key.0, entry.end - key.0, false)).collect();
    let loose = LOOSE.write().unwrap_or_else(|e| e.into_inner());
    spans.extend(loose.keys().map(|&(start, len)| (start, len, true)));
    spans
}

/// `busy` (ranges shaders are writing) without the title's GPU-made tile
/// lists while `tile_lists` keeps them (`crate::tile_lists`): no title
/// bytes go in under the card's there. `count`: the leaving out is counted.
fn tile_lists_kept(busy: Vec<(usize, usize)>, count: bool) -> Vec<(usize, usize)> {
    let owned: Vec<(usize, usize)> = busy.iter().flat_map(|&(a, e)| crate::tile_lists::owned_in(a, e)).collect();
    if owned.is_empty() || !crate::tile_lists::keeps() {
        return busy;
    }
    if count {
        crate::tile_lists::add(crate::tile_lists::C::UnderKept, 1);
    }
    crate::tile_lists::without(busy, &owned)
}

/// The copy of the innermost title buffer holding `[address, address +
/// len)`, made on first use. A `len` of 0 or 1 is an ask without a length
/// (a root view: the caller reads on to the copy's end).
pub(crate) fn find(address: u64, len: u64) -> Option<Arc<Shadow>> {
    lookup(address, len, false)
}

/// As [`find`], for an ask that is done with the copy when its list has
/// run (a draw's vertex and index buffers, indirect arguments): outside
/// buffer objects it takes a window that is there already and holds the
/// range ([`holder`]), and makes one of its own only if none does.
///
/// [`find`] names a window by the ask alone, which a descriptor slot needs
/// (the slot shows the window its view found when it was made, and the
/// pass that brings it up to date must find the same one). A draw needs no
/// such thing: it binds the copy it found and brings that copy up to date.
/// Named by the ask alone, every draw's range was a window of its own
/// wherever the windows are cut finer than 4 MiB: draws that bind
/// different ranges of the same memory then each copied their range, and
/// windows nothing asked for again for ten seconds were let go and made
/// (and copied) anew. Run 71, on a 256 KiB grid: 350 MB copied per frame
/// against 120 MB, 7,087 write-watch askings against 2,600, and 5,263
/// windows (4.5 GB) let go in two minutes against 393 in a whole run.
pub(crate) fn find_any(address: u64, len: u64) -> Option<Arc<Shadow>> {
    // With whole windows (the default) there is one window to a cell and
    // nothing to choose: exactly `find`.
    if !fine() {
        return find(address, len);
    }
    lookup(address, len, true)
}

/// The copy [`find`] gives for a range inside a title buffer, if it was made.
pub(crate) fn peek(address: u64, len: u64) -> Option<Arc<Shadow>> {
    let end = address.checked_add(len.max(1))?;
    buffers_read().range(..=(address, usize::MAX)).rev().take(64).find(|(_, e)| e.end >= end).and_then(|(_, e)| e.shadow.clone())
}

fn lookup(address: u64, len: u64, any: bool) -> Option<Arc<Shadow>> {
    lookup_with(address, len, any, |size| host()?.title_shared_buffer(size))
}

/// [`lookup`], with `make` making a new buffer and its mapping.
fn lookup_with(
    address: u64,
    len: u64,
    any: bool,
    make: impl Fn(u64) -> Option<(ID3D12Resource, *mut u8)>,
) -> Option<Arc<Shadow>> {
    let quick = quick_find();
    if quick && let Some(shadow) = found(address, len) {
        return Some(shadow);
    }
    let end = address.checked_add(len.max(1))?;
    {
        let map = buffers_read();
        match map.range(..=(address, usize::MAX)).rev().take(64).find(|(_, e)| e.end >= end) {
            // The copy is made already (nearly always).
            Some((_, Entry { shadow: Some(shadow), .. })) => {
                if quick {
                    // (Nobody changes the map while this lock is held.)
                    remember(address, len, BUFFERS_CHANGED.load(Ordering::SeqCst), shadow);
                }
                return Some(shadow.clone());
            }
            Some(_) => {}
            None => {
                drop(map);
                return loose(address, end, len <= 1, any);
            }
        }
    }
    loop {
        let mut map = buffers();
        let Some(key) = buffer_key(&map, address, end) else {
            drop(map);
            return loose(address, end, len <= 1, any);
        };
        let entry = map.get_mut(&key)?;
        if let Some(shadow) = &entry.shadow {
            return Some(shadow.clone());
        }
        let len = entry.end - key.0;
        // Rounded up so that views ending in the buffer's last 256 bytes fit.
        // Shaders write some buffers (unordered access), so not upload memory.
        let size = len.next_multiple_of(1 << 16);
        // In place, if asked for and the memory can be opened
        // (`crate::inplace::place_for`): the buffer is the title's own
        // memory. Not the big ones `cards` puts in the card's memory: those
        // are read too often to stay in the PC's.
        let big = cards() && (size >= card_limits().0 || card_all());
        if !big && let Some(placed) = crate::inplace::place_for(key.0, len, false) {
            let shadow = Arc::new(Shadow::placed(placed, key.0, len, false));
            entry.shadow = Some(shadow.clone());
            return Some(shadow);
        }
        // The old transaction (made under the table's writer): with the
        // switch off, and for in-place level 2, whose memory may be the
        // title's own (only independent, untouched backing is made below).
        if !shadow_tickets() || crate::inplace::level() >= 2 {
            let (buffer, data) = make(size)?;
            let shadow = copied_buffer(key.0, len, size, buffer, data);
            entry.shadow = Some(shadow.clone());
            return Some(shadow);
        }
        let ticket = entry.building.get_or_insert_with(Default::default).clone();
        drop(map);
        // Never wait for an entry while holding the global table. Other
        // lookups can proceed; followers of this entry cannot allocate twins.
        let _only = ticket.lock().unwrap_or_else(|e| e.into_inner());
        {
            let map = buffers_read();
            if buffer_key(&map, address, end) != Some(key) || !map.get(&key).is_some_and(|e| still_building(e, &ticket)) {
                continue;
            }
        }
        let backing = make(size);
        let mut map = buffers();
        if buffer_key(&map, address, end) != Some(key) || !map.get(&key).is_some_and(|e| still_building(e, &ticket)) {
            // Registration was replaced or an overlapping buffer now wins.
            // Drop an unpublished buffer without blocking table readers.
            drop(map);
            drop(backing);
            continue;
        }
        let (buffer, data) = backing?;
        let entry = map.get_mut(&key)?;
        let shadow = copied_buffer(key.0, len, size, buffer, data);
        entry.shadow = Some(shadow.clone());
        entry.building = None;
        return Some(shadow);
    }
}

/// `VICTORY_SHADOW_TICKETS` (on unless `0`): a title buffer's first copy is
/// made outside the table's writer (TaynanGT/Vice-Tay #199, ISS #196): the
/// entry gets a ticket under the writer, the D3D12 allocation, residency
/// wait and mapping run with only that ticket held, and the copy is
/// published under the writer again if the same registration still holds
/// that ticket (else the copy is dropped and the lookup starts over).
/// Upstream on an RTX 5070 Ti, Series X: the table's read-lock wait to the
/// first heavy present 21.945 s -> 0.202 s. `0`: made under the writer, as
/// before.
fn shadow_tickets() -> bool {
    {
        // Read once, never flipped while the title runs (not `toggled!`, which
        // `VICTORY_AB` flips): the two ways keep different state.
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var_os("VICTORY_SHADOW_TICKETS").is_none_or(|v| v != "0"))
    }
}

/// The table as [`BUFFERS`] holds it.
type BufferTable = BTreeMap<(u64, usize), Entry>;

/// The registration a view of `address..end` reads, selected the same way
/// before and after a slow allocation.
fn buffer_key(map: &BufferTable, address: u64, end: u64) -> Option<(u64, usize)> {
    map.range(..=(address, usize::MAX)).rev().take(64).find(|(_, e)| e.end >= end).map(|(k, _)| *k)
}

fn still_building(entry: &Entry, ticket: &Arc<Mutex<()>>) -> bool {
    entry.building.as_ref().is_some_and(|id| Arc::ptr_eq(id, ticket))
}

/// A title buffer's copy in a new buffer of `size` bytes (the card's
/// bookkeeping made before the copy is attached to its entry).
fn copied_buffer(start: u64, len: u64, size: u64, buffer: ID3D12Resource, data: *mut u8) -> Arc<Shadow> {
    crate::host::name(&buffer, || format!("title buffer {start:#x}+{len:#x}"));
    // A big one, with `cards`: shaders get a buffer in the card's own
    // memory, and the one just made is the CPU's side.
    let mut stale = false;
    let (buffer, card) = match card_for(size) {
        Some((on_card, holds_old)) => {
            stale = holds_old;
            crate::host::name(&on_card, || format!("title buffer {start:#x}+{len:#x} on the card"));
            tracing::info!(start = format_args!("{start:#x}"), len, "a buffer's host copy is in the card's memory");
            let card = Card {
                staging: buffer,
                before: std::sync::OnceLock::new(),
                before_lock: Mutex::default(),
                dirty: Mutex::default(),
                sent: Mutex::default(),
                touched: Default::default(),
                me: std::sync::OnceLock::new(),
                capture_until: AtomicU64::new(0),
                size,
            };
            (on_card, Some(card))
        }
        None => (buffer, None),
    };
    // SAFETY: a live buffer.
    let gpu = unsafe { buffer.GetGPUVirtualAddress() };
    if len >= 16 << 20 {
        tracing::info!(start = format_args!("{start:#x}"), len, "large buffer copied to the host");
    } else {
        tracing::debug!(start = format_args!("{start:#x}"), len, "buffer copied to the host");
    }
    let mut shadow = Shadow::new(buffer, data, gpu, start, len);
    shadow.card = card;
    let shadow = Arc::new(shadow);
    if shadow.card.is_some() {
        note_carded(&shadow);
        if stale {
            shadow.card_send_whole();
        }
    }
    shadow
}

#[cfg(test)]
mod title_allocation_tests;

/// Titles also use memory outside any buffer object as GPU memory (
/// the title's interface vertices, from its own allocator). Such memory
/// gets copies of the aligned windows it touches.
/// A window nothing names any more is let go ([`let_go_idle`]).
/// shortcut: a window is 4 MiB however little of it is read (the memory
/// line says how much was ever asked for, and how much was ever copied);
/// [`window`] cuts the windows of asks that give a length on a finer grid.
const WINDOW: u64 = 4 << 20;

/// The grid the windows of asks with a length are cut on, in bytes: 4 MiB
/// unless `VICTORY_WINDOW_KB` names a smaller power of two (64 at least).
/// A window is the PC's memory, all of it, however little of it is read:
/// 803 windows held 3.3 GB in run 60's gameplay, and all that was ever
/// asked for in them lay within 1.6 GB. On a grid of 1 MiB or 256 KiB a
/// window ends nearer to what is read. An ask without a length keeps the
/// 4 MiB grid whatever is set: a root view reads from its address to its
/// window's end, and mesh streams bound that way reach megabytes.
/// shortcut: the default stays 4 MiB until a run with the memory line's
/// window counts has shown what the finer grids give; the same memory
/// asked for with different ranges then lies in more than one window.
fn window() -> u64 {
    static GRID: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *GRID.get_or_init(|| {
        let kb = std::env::var("VICTORY_WINDOW_KB").ok().and_then(|v| v.trim().parse::<u64>().ok());
        grid(kb)
    })
}

/// The window grid in bytes for a setting in KiB: a power of two from
/// 64 KiB to 4 MiB, 4 MiB for anything else.
fn grid(kb: Option<u64>) -> u64 {
    match kb {
        Some(kb) if kb.is_power_of_two() && (64..=4096).contains(&kb) => kb << 10,
        _ => WINDOW,
    }
}

/// The window (start, bytes) of title memory for an ask of `[address,
/// end)` on a grid of `grid` bytes.
fn window_of(address: u64, end: u64, grid: u64) -> (u64, u64) {
    let start = address & !(grid - 1);
    (start, end.next_multiple_of(grid) - start)
}

/// Whether the window of an ask without a length begins at the ask instead
/// of at the 4 MiB line below it. Such an ask (a root view) reads from its
/// address to the end of its 4 MiB cell; what lies below the lowest
/// address ever asked for in the cell is memory the host zeroed and nothing
/// reads (513 of run 65's 782 windows were asked for that way, 2,052 MB;
/// of all windows' 3,236 MB, 1,988 MB were ever copied). With this on, the
/// window is the cell's tail from the ask's step on ([`TAIL_STEP`]); an ask
/// lower in the cell later makes a longer tail, which every ask from then
/// on takes, and the shorter one goes when nothing holds it any more.
/// shortcut: off unless `VICTORY_WINDOW_TAILS=1`. A longer tail is another
/// host buffer than the shorter one: what was bound to the shorter stays
/// right only because every list brings up to date the copy it bound
/// (`draw.rs` keeps a root view's copy with its slot). It pays only
/// together with `VICTORY_WINDOW_KB` below 4096: on the 4 MiB grid an ask
/// with a length in the same cell makes the whole cell's window, and the
/// tail is that.
fn tails() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_WINDOW_TAILS").is_some_and(|v| v == "1"))
}

/// Tails begin on multiples of this. A longer tail is a new host buffer,
/// filled from title memory from its first byte to its last: begun on the
/// 64 KiB page of each ask, a cell whose asks came from the top down made
/// up to 63 of them, one after the other (part of run 71's copies). On
/// this step it is 15 at most, and a tail holds up to 192 KiB it did not
/// need.
const TAIL_STEP: u64 = 256 << 10;

/// The window (start, bytes) a tail ask at `address` makes: from the ask's
/// step ([`TAIL_STEP`]) to the end of its 4 MiB cell.
fn tail_of(address: u64, end: u64) -> (u64, u64) {
    let (cell, len) = window_of(address, end, WINDOW);
    let start = address & !(TAIL_STEP - 1);
    (start, cell + len - start)
}

/// Of `windows` (start, bytes), the one an ask of `[address, end)` that
/// may take any window takes ([`find_any`]): the longest that holds the
/// whole range.
fn holder(windows: impl Iterator<Item = (u64, u64)>, address: u64, end: u64) -> Option<(u64, u64)> {
    windows
        .filter(|&(start, bytes)| start <= address && start + bytes >= end)
        .max_by_key(|&(start, bytes)| (bytes, std::cmp::Reverse(start)))
}

/// Whether windows may be smaller than their 4 MiB cell (a finer grid, or
/// tails): only then is there more than one window to choose from.
fn fine() -> bool {
    tails() || window() < WINDOW
}

/// For the memory line: the bytes of title memory the windows alive lie
/// over (each byte once), beside the windows' own bytes in
/// [`memory`]: the difference is memory that is in more than one window,
/// which is copied once for each.
#[cfg(feature = "diagnostics")]
pub(crate) fn window_cover() -> u64 {
    let loose = LOOSE.write().unwrap_or_else(|e| e.into_inner());
    cover(loose.keys().copied())
}

/// The bytes `windows` (start, bytes; in order of start) lie over, each
/// byte once.
#[cfg_attr(not(any(test, feature = "diagnostics")), allow(dead_code))]
fn cover(windows: impl Iterator<Item = (u64, u64)>) -> u64 {
    let (mut covered, mut reached) = (0, 0);
    for (start, bytes) in windows {
        let end = start + bytes;
        if end > reached {
            covered += end - start.max(reached);
            reached = end;
        }
    }
    covered
}

/// Of `windows` (start, bytes; in order), the longest tail a tail ask at
/// `address` can take: the first that begins in the ask's cell at or below
/// the ask's page and ends where the cell ends.
fn longest_tail(windows: impl Iterator<Item = (u64, u64)>, address: u64, end: u64) -> Option<(u64, u64)> {
    let (cell, len) = window_of(address, end, WINDOW);
    let step = address & !(TAIL_STEP - 1);
    windows
        .filter(|&(start, bytes)| start >= cell && start <= step && start + bytes == cell + len)
        .min()
}

/// Whether `[address, address + len)` lies in one title buffer.
pub(crate) fn in_buffer(address: u64, len: u64) -> Option<(u64, u64)> {
    let end = address.checked_add(len)?;
    let map = buffers_read();
    let found = map.range(..=(address, usize::MAX)).rev().take(64).find(|(_, e)| e.end >= end);
    found.map(|(k, e)| (k.0, e.end - k.0))
}

/// Whether a title buffer of at most `most` bytes lies in `[address, address
/// + len)`, all of it or in part.
pub(crate) fn small_buffer_in(address: u64, len: u64, most: u64) -> bool {
    let map = buffers_read();
    map.range((address.saturating_sub(most), 0)..(address + len, 0))
        .any(|(key, entry)| entry.end > address && entry.end - key.0 <= most)
}

/// A copy of the memory `[start, start + len)` (an arena of
/// [`crate::memory`]'s, its directory, title memory around a small buffer)
/// for the programs that find memory by address, on the card: the structures
/// rays are traced through, read with every step of every ray.
///
/// What shaders write there by address is not brought back, so the copy is
/// the only place that has it. The CPU's side holds the bytes as they were
/// last taken, and only dwords that changed since go up.
pub(crate) fn by_address(start: u64, len: u64) -> Option<Arc<Shadow>> {
    let host = host()?;
    if !cards() || !host.card_ready() {
        return None;
    }
    // At most so much on the card's own memory (4 GiB unless
    // `VICTORY_MEMORY_CARD_MB` says otherwise), and while it has room; past
    // that the side shaders see is in the PC's memory.
    static MOST: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    static USED: AtomicU64 = AtomicU64::new(0);
    let most = *MOST.get_or_init(|| {
        let mb = std::env::var("VICTORY_MEMORY_CARD_MB").ok().and_then(|v| v.trim().parse::<u64>().ok());
        mb.unwrap_or(4096) << 20
    });
    let room = host.video_memory().is_none_or(|[budget, used, ..]| used + len < budget / 100 * 97);
    // Short of RAM (`VICTORY_LOW_RAM`): idle windows go first (the table if
    // free), the least lately used first, within the pass's budget.
    if crate::residency::shedding() && crate::residency::shed_due() {
        shed_for_ram(None);
    }
    host.ensure_shared_room(len.saturating_mul(2), None);
    let Some((staging, data)) = host.shared_buffer(len) else {
        crate::residency::note_draw_skipped(len);
        return None;
    };
    crate::shared::note(crate::shared::Site::Windows, len);
    let on_card = if room && USED.fetch_add(len, Ordering::Relaxed) + len <= most {
        host.uav_buffer(len)
    } else {
        None
    };
    let buffer = match on_card {
        Some(buffer) => buffer,
        None => host.shared_buffer(len)?.0,
    };
    crate::host::name(&staging, || format!("title memory {start:#x}+{len:#x} by address, the CPU's side"));
    crate::host::name(&buffer, || format!("title memory {start:#x}+{len:#x} by address"));
    crate::winaudit::window_made(start, len, crate::winaudit::Made::ByAddress);
    // (Counted down with the windows' on the card when it goes.)
    WINDOW_CARD_BYTES.fetch_add(len, Ordering::Relaxed);
    // SAFETY: a live buffer.
    let gpu = unsafe { buffer.GetGPUVirtualAddress() };
    let mut shadow = Shadow::new(buffer, data, gpu, start, len);
    shadow.window = true;
    shadow.changes_only.store(true, Ordering::Relaxed);
    shadow.card = Some(Card {
        staging,
        before: std::sync::OnceLock::new(),
        before_lock: Mutex::default(),
        dirty: Mutex::default(),
        sent: Mutex::default(),
        touched: Default::default(),
        me: std::sync::OnceLock::new(),
        capture_until: AtomicU64::new(0),
        size: len,
    });
    let shadow = Arc::new(shadow);
    note_carded(&shadow);
    Some(shadow)
}

/// Windows nothing holds that were not asked for since the frame before, let
/// go for room in the PC's shared memory ([`crate::shared`]), without the idle
/// wait. With `held` the table the caller has locked already (`loose`); else
/// the table is tried and left alone if it is busy. Returns the bytes let go.
/// (With `VICTORY_LOW_RAM`: not asked for in the last `SHED_IDLE_FRAMES`
/// frames, `residency::room_frames`.)
pub(crate) fn let_go_for_room(held: Option<&mut BTreeMap<(u64, u64), Arc<Shadow>>>) -> u64 {
    let_go_for_room_after(held, crate::residency::room_frames())
}

/// [`let_go_for_room`] with windows idle for `frames` frames (the
/// last-ditch trim: `crate::residency::last_ditch_frames`).
pub(crate) fn let_go_for_room_after(held: Option<&mut BTreeMap<(u64, u64), Arc<Shadow>>>, frames: u64) -> u64 {
    let_go_idle_windows(held, frames, None, false)
}

/// What the shedding keeps whatever its idle time: windows shaders write
/// (a submission not yet copied back, or one on the card that shaders were
/// declared to write: its bytes there may be newer than the title's).
fn shed_keeps(s: &Shadow) -> bool {
    s.has_pending.load(Ordering::Acquire) || s.ub_left.load(Ordering::Acquire) || (s.card.is_some() && s.written())
}

/// Short of RAM (`VICTORY_LOW_RAM`): windows not asked for in the last
/// `SHED_IDLE_FRAMES` frames, the least lately used first, up to what the
/// pass may still let go. Returns the bytes let go.
fn shed_for_ram(held: Option<&mut BTreeMap<(u64, u64), Arc<Shadow>>>) -> u64 {
    let budget = crate::residency::pass_room();
    if budget == 0 {
        return 0;
    }
    let (n, bytes) = {
        let before = WINDOWS_LET_GO.load(Ordering::Relaxed);
        let bytes = let_go_idle_windows(held, crate::residency::SHED_IDLE_FRAMES, Some(budget), true);
        (WINDOWS_LET_GO.load(Ordering::Relaxed).saturating_sub(before), bytes)
    };
    crate::residency::note_windows_shed(n, bytes);
    bytes
}

/// Windows let go by [`let_go_idle_windows`] (for the shedding's count).
static WINDOWS_LET_GO: AtomicU64 = AtomicU64::new(0);

/// Windows nothing holds, not asked for in the last `frames` frames; with a
/// budget the least lately used first while under it (`shed`: not those
/// [`shed_keeps`]). Returns the bytes let go.
fn let_go_idle_windows(
    held: Option<&mut BTreeMap<(u64, u64), Arc<Shadow>>>,
    frames: u64,
    budget: Option<u64>,
    shed: bool,
) -> u64 {
    let take = |map: &mut BTreeMap<(u64, u64), Arc<Shadow>>| -> Vec<Arc<Shadow>> {
        let idle: Vec<((u64, u64), u64, u64, bool)> = map
            .iter()
            .filter(|(_, s)| {
                !s.mapped
                    && Arc::strong_count(s) == 1
                    && crate::host::long_ago(s.used.load(Ordering::Relaxed), 0, frames)
                    && crate::host::references(&s.buffer) == 1
                    && !(shed && shed_keeps(s))
            })
            .map(|(key, s)| (*key, s.used.load(Ordering::Relaxed), s.len, false))
            .collect();
        crate::residency::pick_lru(idle, budget)
            .into_iter()
            .filter_map(|key| map.remove(&key))
            .inspect(|s| crate::residency::note_let_go(s.used.load(Ordering::Relaxed)))
            .collect()
    };
    let gone = match held {
        Some(map) => take(map),
        None => match LOOSE.try_write() {
            Ok(mut map) => take(&mut map),
            Err(_) => return 0,
        },
    };
    WINDOWS_LET_GO.fetch_add(gone.len() as u64, Ordering::Relaxed);
    // (One in the card's memory gives none of the PC's back.)
    let (n, bytes) = gone.iter().filter(|s| !s.mapped).fold((0, 0), |(n, bytes), s| (n + 1, bytes + s.len));
    crate::shared::freed(n, bytes);
    for shadow in gone {
        crate::winaudit::window_gone(shadow.start, shadow.len, crate::winaudit::Gone::Room);
        LET_GO[0].fetch_add(1, Ordering::Relaxed);
        LET_GO[1].fetch_add(shadow.len, Ordering::Relaxed);
        crate::host::retire(shadow);
    }
    bytes
}

/// Copies of title memory outside buffers, by (start, length).
static LOOSE: std::sync::RwLock<BTreeMap<(u64, u64), Arc<Shadow>>> = std::sync::RwLock::new(BTreeMap::new());

fn loose(address: u64, end: u64, unsized_ask: bool, any: bool) -> Option<Arc<Shadow>> {
    let (cell, _) = window_of(address, end, WINDOW);
    let named = window_of(address, end, if unsized_ask { WINDOW } else { window() });
    // Under the lock, with the handing out: see `let_go_idle`.
    let note = |shadow: &Shadow| {
        // (Read first: the lines are shared by all recording threads.)
        let now = crate::host::moment();
        if shadow.used.load(Ordering::Relaxed) != now {
            shadow.used.store(now, Ordering::Relaxed);
        }
        if shadow.asked[0].load(Ordering::Relaxed) > address {
            shadow.asked[0].fetch_min(address, Ordering::Relaxed);
        }
        if shadow.asked[1].load(Ordering::Relaxed) < end {
            shadow.asked[1].fetch_max(end, Ordering::Relaxed);
        }
        if unsized_ask {
            shadow.unsized_asks.fetch_add(1, Ordering::Relaxed);
        }
    };
    // The window is there already (nearly always): readers share the lock.
    if !(unsized_ask && tails()) && !(any && fine() && !unsized_ask) {
        let map = LOOSE.read().unwrap_or_else(|e| e.into_inner());
        if let Some(shadow) = map.get(&named) {
            note(shadow);
            return Some(shadow.clone());
        }
    }
    let mut map = LOOSE.write().unwrap_or_else(|e| e.into_inner());
    let (start, len) = if unsized_ask && tails() {
        let there = map.range((cell, 0)..=(address, u64::MAX)).map(|(key, _)| *key);
        longest_tail(there, address, end).unwrap_or_else(|| tail_of(address, end))
    } else if any && fine() && !unsized_ask {
        // The windows that begin in the ask's cell at or below the ask (one
        // that begins in a cell below and reaches this far is passed over:
        // the ask then makes its own).
        let there = map.range((cell, 0)..=(address, u64::MAX)).map(|(key, _)| *key);
        holder(there, address, end).unwrap_or(named)
    } else {
        named
    };
    if let Some(shadow) = map.get(&(start, len)) {
        note(shadow);
        return Some(shadow.clone());
    }
    // In place, if asked for and the window's memory can be opened: the
    // window is the title's own memory, with nothing to copy.
    if let Some(placed) = crate::inplace::place_for(start, len, true) {
        let shadow = Arc::new(Shadow::placed(placed, start, len, true));
        note(&shadow);
        map.insert((start, len), shadow.clone());
        crate::winaudit::window_made(start, len, crate::winaudit::Made::Placed);
        return Some(shadow);
    }
    // One buffer in the card's memory, filled by the CPU through the bus, if
    // it is to be there: only looked at here, made with the table free.
    let bar = bar_windows::wanted(start, len);
    // Room in the PC's shared memory first: what nothing holds is let go
    // (`map` is locked here, so the sweep takes it as it is).
    let h = host()?;
    if !bar {
        // Short of RAM (`VICTORY_LOW_RAM`): idle windows go first, the least
        // lately used first and none used in the last frames; past the windows'
        // cap a new one is made all the same (counted): a window refused was a
        // draw skipped.
        if crate::residency::shedding() {
            if crate::residency::shed_due() {
                shed_for_ram(Some(&mut *map));
            }
            crate::residency::note_new_window(map.len() as u64 * WINDOW);
        }
        h.ensure_shared_room(len, Some(&mut || let_go_for_room(Some(&mut *map))));
    }
    // `entry_burst` 2: the window (and its card side) is made outside the
    // table's writer, with a ticket for it alone ([`loose_ticketed`]); one in
    // card memory the CPU maps always is.
    if bar || crate::host::entry_burst::level() >= 2 {
        return loose_ticketed(map, (start, len), &note, || new_window(start, len, bar), || loose(address, end, unsized_ask, any));
    }
    let shadow = new_window(start, len, false)?;
    if shadow.card.is_some() {
        note_carded(&shadow);
    }
    note(&shadow);
    map.insert((start, len), shadow.clone());
    Some(shadow)
}

/// Tickets of windows being made outside [`LOOSE`]'s writer
/// (`entry_burst` 2), by (start, length): one maker per window; the others
/// wait for its ticket, not for the table.
static WINDOW_TICKETS: Mutex<BTreeMap<(u64, u64), Arc<Mutex<()>>>> = Mutex::new(BTreeMap::new());

/// `entry_burst` 2, for [`loose`]: the window `key` is not in `map` (the
/// table, write-locked, its room made). A ticket for `key` is taken under
/// the writer, the writer let go, and with the ticket alone held the window
/// and its card side are made (`make`: allocation, residency wait, mapping
/// wait, [`new_window`]); then under the writer again it is published, unless one
/// was published meanwhile (that one is taken, and ours dropped unseen).
/// One that waited for the ticket takes what its maker published. If the
/// maker made none (no memory), the next to hold the ticket makes it, or,
/// if its ticket is no longer the window's, starts over (`again`).
fn loose_ticketed(
    map: std::sync::RwLockWriteGuard<'_, BTreeMap<(u64, u64), Arc<Shadow>>>,
    key: (u64, u64),
    note: &dyn Fn(&Shadow),
    make: impl FnOnce() -> Option<Arc<Shadow>>,
    again: impl FnOnce() -> Option<Arc<Shadow>>,
) -> Option<Arc<Shadow>> {
    #[cfg(test)]
    TICKETED_HERE.set(TICKETED_HERE.get() + 1);
    let ticket = WINDOW_TICKETS.lock().unwrap_or_else(|e| e.into_inner()).entry(key).or_default().clone();
    drop(map);
    // Never wait for a ticket while holding the table.
    let waited = std::time::Instant::now();
    let only = ticket.lock().unwrap_or_else(|e| e.into_inner());
    let waited_us = waited.elapsed().as_micros() as u64;
    {
        let map = LOOSE.read().unwrap_or_else(|e| e.into_inner());
        if let Some(shadow) = map.get(&key) {
            note(shadow);
            crate::host::entry_burst::note_window(false, waited_us);
            return Some(shadow.clone());
        }
    }
    let current = WINDOW_TICKETS.lock().unwrap_or_else(|e| e.into_inner()).get(&key).is_some_and(|t| Arc::ptr_eq(t, &ticket));
    if !current {
        drop(only);
        return again();
    }
    let made = make();
    crate::host::entry_burst::note_window(true, waited_us);
    let mut map = LOOSE.write().unwrap_or_else(|e| e.into_inner());
    {
        let mut tickets = WINDOW_TICKETS.lock().unwrap_or_else(|e| e.into_inner());
        if tickets.get(&key).is_some_and(|t| Arc::ptr_eq(t, &ticket)) {
            tickets.remove(&key);
        }
    }
    drop(only);
    // One made meanwhile without a ticket (a thread on the old way, the
    // switch flipped): it is the window, ours goes unseen.
    if let Some(there) = map.get(&key) {
        let there = there.clone();
        note(&there);
        drop(map);
        if let Some(ours) = made {
            if !ours.mapped {
                crate::shared::freed(1, ours.len);
            }
            drop(ours);
        }
        return Some(there);
    }
    let shadow = made?;
    if shadow.card.is_some() {
        note_carded(&shadow);
    }
    note(&shadow);
    map.insert(key, shadow.clone());
    Some(shadow)
}

#[cfg(test)]
thread_local! {
    /// Tests: the windows this thread went to [`loose_ticketed`] for.
    static TICKETED_HERE: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// A new window of title memory `[start, start + len)` in the PC's shared
/// memory, with its card side if it is to have one ([`window_card_for`]);
/// not yet in the table. `None` (counted as a draw skipped) if no memory.
/// With `bar` in card memory the CPU maps if it can be ([`bar_windows`]): the
/// table is not locked then, and no room was made in the shared memory.
fn new_window(start: u64, len: u64, bar: bool) -> Option<Arc<Shadow>> {
    let h = host()?;
    if bar {
        if let Some(shadow) = bar_windows::window(start, len) {
            return Some(shadow);
        }
        bar_windows::shared_room(h, len);
    }
    let Some((buffer, data)) = h.shared_buffer(len) else {
        crate::residency::note_draw_skipped(len);
        return None;
    };
    crate::shared::note(crate::shared::Site::Windows, len);
    crate::winaudit::window_made(start, len, crate::winaudit::Made::Shared);
    crate::host::name(&buffer, || format!("title memory {start:#x}+{len:#x}"));
    // With room for windows on the card (`window_card_most`): shaders get a
    // buffer there, and the one just made is the CPU's side.
    let (buffer, card) = match window_card_for(len) {
        Some(on_card) => {
            crate::host::name(&on_card, || format!("title memory {start:#x}+{len:#x} on the card"));
            let card = Card {
                staging: buffer,
                before: std::sync::OnceLock::new(),
                before_lock: Mutex::default(),
                dirty: Mutex::default(),
                sent: Mutex::default(),
                touched: Default::default(),
                me: std::sync::OnceLock::new(),
                capture_until: AtomicU64::new(0),
                size: len,
            };
            (on_card, Some(card))
        }
        None => (buffer, None),
    };
    // SAFETY: a live buffer.
    let gpu = unsafe { buffer.GetGPUVirtualAddress() };
    tracing::debug!(
        start = format_args!("{start:#x}"),
        len,
        "loose memory copied to the host"
    );
    let mut shadow = Shadow::new(buffer, data, gpu, start, len);
    shadow.window = true;
    shadow.card = card;
    Some(Arc::new(shadow))
}

/// Copies of single buffer views' own bytes ([`exact`]), by (start,
/// bytes), behind a read-mostly lock with lock-free last-used ticks and an
/// external power-of-2 recycled buffer pool (`PR #181`).
struct ExactEntry {
    shadow: Arc<Shadow>,
    used: AtomicU64,
}

struct ExactStore {
    tick: AtomicU64,
    map: BTreeMap<(u64, u64), ExactEntry>,
}

impl ExactStore {
    const fn new() -> Self {
        Self {
            tick: AtomicU64::new(0),
            map: BTreeMap::new(),
        }
    }
}

static EXACT: RwLock<ExactStore> = RwLock::new(ExactStore::new());

const EXACT_POOL_MIN: u64 = 64 << 10;
const EXACT_POOL_MAX: u64 = 64 << 20;
const EXACT_POOL_BUCKETS: usize = 11;
const EXACT_POOL_CAP_BYTES: u64 = 256 << 20;

fn exact_bucket_size(len: u64) -> Option<(usize, u64)> {
    let min_bytes = len.checked_next_multiple_of(256)?;
    if min_bytes == 0 || min_bytes > EXACT_POOL_MAX {
        return None;
    }
    if min_bytes < EXACT_POOL_MIN {
        return Some((usize::MAX, min_bytes));
    }
    let size = min_bytes.next_power_of_two();
    Some(((size.trailing_zeros() - 16) as usize, size))
}

struct ExactPool {
    bytes: u64,
    buckets: [std::collections::VecDeque<(u64, ID3D12Resource, usize)>; EXACT_POOL_BUCKETS],
    small: BTreeMap<u64, std::collections::VecDeque<(u64, ID3D12Resource, usize)>>,
}

impl ExactPool {
    const fn new() -> Self {
        Self {
            bytes: 0,
            buckets: [const { std::collections::VecDeque::new() }; EXACT_POOL_BUCKETS],
            small: BTreeMap::new(),
        }
    }

    fn take(&mut self, bucket: usize, size: u64, landed_ticket: u64) -> Option<(ID3D12Resource, *mut u8)> {
        let q = if bucket < EXACT_POOL_BUCKETS {
            &mut self.buckets[bucket]
        } else {
            self.small.get_mut(&size)?
        };
        if q.front().is_none_or(|(ticket, _, _)| *ticket > landed_ticket) {
            return None;
        }
        let (_, buffer, ptr) = q.pop_front()?;
        self.bytes = self.bytes.saturating_sub(size);
        Some((buffer, ptr as *mut u8))
    }

    fn give(&mut self, bucket: usize, size: u64, ticket: u64, buffer: ID3D12Resource, data: *mut u8) {
        if self.bytes + size > EXACT_POOL_CAP_BYTES {
            return;
        }
        self.bytes += size;
        let q = if bucket < EXACT_POOL_BUCKETS {
            &mut self.buckets[bucket]
        } else {
            self.small.entry(size).or_default()
        };
        q.push_back((ticket, buffer, data as usize));
    }
}

static EXACT_POOL: Mutex<ExactPool> = Mutex::new(ExactPool::new());

/// Since the last frame line: askings for such copies, and copies made.
static EXACT_STATS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// A copy of the title memory `[address, address + len)` that starts at
/// `address` itself: for a buffer view whose bytes do not start on an
/// element of the copy its buffer has (`descriptor/host.rs` `view_home`).
pub(crate) fn exact(address: u64, len: u64) -> Option<Arc<Shadow>> {
    /// Copies kept before the idle ones are looked for, and the askings an
    /// idle one stays for.
    const MANY: usize = 256;
    const LATELY: u64 = 512;
    /// The largest, and no view the title made on purpose: off its dwords.
    const MOST: u64 = 64 << 20;
    if len == 0 || len > MOST || !address.is_multiple_of(4) {
        return None;
    }
    EXACT_STATS[0].fetch_add(1, Ordering::Relaxed);
    {
        let store = EXACT.read().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = store.map.get(&(address, len)) {
            let now = store.tick.fetch_add(1, Ordering::Relaxed) + 1;
            entry.used.store(now, Ordering::Relaxed);
            entry.shadow.used.store(crate::host::moment(), Ordering::Relaxed);
            return Some(entry.shadow.clone());
        }
    }
    let (bucket, alloc_bytes) = exact_bucket_size(len)?;
    let landed = crate::host::landed_ticket();
    let pooled = EXACT_POOL
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take(bucket, alloc_bytes, landed);
    let (buffer, data) = match pooled {
        Some(pair) => pair,
        None => host()?.shared_buffer(alloc_bytes)?,
    };
    crate::host::name(&buffer, || format!("title view {address:#x}+{len:#x}"));
    // SAFETY: a live buffer.
    let gpu = unsafe { buffer.GetGPUVirtualAddress() };
    let shadow = Arc::new(Shadow::new(buffer, data, gpu, address, len));
    let mut recycle: Vec<(usize, u64, ID3D12Resource, usize)> = Vec::new();
    let mut existing = None;
    {
        let mut store = EXACT.write().unwrap_or_else(|e| e.into_inner());
        let now = store.tick.fetch_add(1, Ordering::Relaxed) + 1;
        if let Some(entry) = store.map.get(&(address, len)) {
            entry.used.store(now, Ordering::Relaxed);
            entry.shadow.used.store(crate::host::moment(), Ordering::Relaxed);
            existing = Some(entry.shadow.clone());
        } else {
            if store.map.len() >= MANY {
                let stale_keys: Vec<(u64, u64)> = store
                    .map
                    .iter()
                    .filter(|(_, entry)| {
                        Arc::strong_count(&entry.shadow) == 1
                            && crate::host::references(&entry.shadow.buffer) == 1
                            && entry.used.load(Ordering::Relaxed) + LATELY <= now
                    })
                    .map(|(k, _)| *k)
                    .collect();
                for k in stale_keys {
                    if let Some(entry) = store.map.remove(&k)
                        && let Some((b, sz)) = exact_bucket_size(k.1)
                    {
                        let buf = entry.shadow.buffer.clone();
                        let ptr = entry.shadow.data as usize;
                        drop(entry);
                        recycle.push((b, sz, buf, ptr));
                    }
                }
            }
            store.map.insert(
                (address, len),
                ExactEntry {
                    shadow: shadow.clone(),
                    used: AtomicU64::new(now),
                },
            );
        }
    }
    if !recycle.is_empty() {
        let ticket = crate::host::next_flight_ticket();
        let mut pool = EXACT_POOL.lock().unwrap_or_else(|e| e.into_inner());
        for (b, sz, buf, ptr) in recycle {
            pool.give(b, sz, ticket, buf, ptr as *mut u8);
        }
    }
    if let Some(winner) = existing {
        let buf = shadow.buffer.clone();
        let ptr = shadow.data;
        drop(shadow);
        let ticket = crate::host::next_flight_ticket();
        EXACT_POOL
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .give(bucket, alloc_bytes, ticket, buf, ptr);
        return Some(winner);
    }
    EXACT_STATS[1].fetch_add(1, Ordering::Relaxed);
    OWN_MADE.fetch_add(1, Ordering::Relaxed);
    crate::winaudit::window_made(address, alloc_bytes, crate::winaudit::Made::Exact);
    Some(shadow)
}

/// Copies of single views' bytes made since the start.
pub(crate) static OWN_MADE: AtomicU64 = AtomicU64::new(0);

/// With the frame line: the buffer views that got a copy of their own
/// bytes ([`exact`]), per frame over `frames`, and the copies kept now.
/// Nothing while there are none.
pub(crate) fn exact_line(frames: f64) {
    let [asked, made] = [0, 1].map(|i| EXACT_STATS[i].swap(0, Ordering::Relaxed));
    if asked == 0 {
        return;
    }
    let kept = EXACT.read().unwrap_or_else(|e| e.into_inner()).map.len();
    tracing::info!(
        "buffer views off their copy's elements (they were refused and read zeros; VICTORY_VIEW_BYTES=0 refuses them again): \
         {:.1} asked for per frame, {:.1} copies of their own bytes made per frame, {kept} kept",
        asked as f64 / frames,
        made as f64 / frames
    );
}

#[cfg(test)]
mod window_tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::{
        CopiedState, WINDOW, cover, default_card_limits_mb, grid, holder, longest_tail,
        resolve_card_limits, tail_of, wide_each, window_of,
    };

    /// `window_budget_mb`: the least lately asked for first, until enough.
    #[test]
    fn a_window_budget_takes_the_coldest_until_the_excess_is_covered() {
        let moment = |frame: u64, tenths: u64| frame << 32 | tenths;
        let windows = vec![(1, moment(50, 0), 4u64), (2, moment(10, 900), 4), (3, moment(30, 0), 4), (4, moment(40, 5), 4)];
        assert_eq!(super::over_budget(windows.clone(), 5), [2, 3]);
        assert_eq!(super::over_budget(windows.clone(), 4), [2]);
        assert!(super::over_budget(windows.clone(), 0).is_empty());
        assert_eq!(super::over_budget(windows, u64::MAX), [2, 3, 4, 1]);
    }

    /// The memory switches: numbers, off first.
    #[test]
    fn the_window_switches_start_off_and_take_numbers() {
        for live in [&crate::perf::WINDOW_IDLE, &crate::perf::WINDOW_BUDGET, &crate::perf::STAGING_TRIM] {
            assert_eq!(live.choices[0], "0", "{}", live.name);
            assert!(live.choices.iter().all(|c| c.parse::<u64>().is_ok()), "{}", live.name);
        }
    }

    #[test]
    fn card_limits_scale_with_local_vram_budget() {
        const GIB: u64 = 1 << 30;
        const MIB: u64 = 1 << 20;

        // Unknown (WARP / query failure) and <= 12 GiB keep the 12 GB baseline.
        assert_eq!(default_card_limits_mb(None), (16, 512));
        assert_eq!(default_card_limits_mb(Some(8 * GIB)), (16, 512));
        assert_eq!(default_card_limits_mb(Some(11 * GIB)), (16, 512));
        assert_eq!(default_card_limits_mb(Some(12 * GIB)), (16, 512));

        // 16 GB tier (> 12 GiB, < 20 GiB), including WDDM budgets around 13.5–15 GiB.
        assert_eq!(default_card_limits_mb(Some(13 * GIB)), (4, 2048));
        assert_eq!(default_card_limits_mb(Some(14 * GIB)), (4, 2048));
        assert_eq!(default_card_limits_mb(Some(15 * GIB)), (4, 2048));
        assert_eq!(default_card_limits_mb(Some(16 * GIB)), (4, 2048));

        // 24–32+ GB tier (>= 20 GiB): 1 MiB min, 25% of budget capped at 8192 MiB.
        assert_eq!(default_card_limits_mb(Some(20 * GIB)), (1, 5120));
        assert_eq!(default_card_limits_mb(Some(24 * GIB)), (1, 6144));
        assert_eq!(default_card_limits_mb(Some(32 * GIB)), (1, 8192));
        assert_eq!(default_card_limits_mb(Some(48 * GIB)), (1, 8192));

        // Explicit env overrides always win, clamp min to >= 1 MiB, and saturate on overflow.
        assert_eq!(resolve_card_limits(Some(32 * GIB), Some(8), Some(4096)), (8 * MIB, 4096 * MIB));
        assert_eq!(resolve_card_limits(Some(12 * GIB), Some(0), Some(1024)), (MIB, 1024 * MIB));
        assert_eq!(resolve_card_limits(None, Some(u64::MAX), Some(u64::MAX)), (u64::MAX, u64::MAX));
        assert_eq!(resolve_card_limits(None, None, None), (16 * MIB, 512 * MIB));
    }

    /// An ask that may take any window takes the longest that holds all of
    /// it, and none that holds only a part.
    #[test]
    fn an_ask_takes_the_longest_window_that_holds_it() {
        let cell = 0xd_1200_0000u64;
        let (ask, end) = (cell + 0x9_0000, cell + 0xb_0000);
        assert_eq!(holder([].into_iter(), ask, end), None);
        let there = [
            (cell, 0x4_0000),            // ends below the ask
            (cell + 0x8_0000, 0x2_0000), // holds its first half only
            (cell + 0x8_0000, 0x4_0000), // holds it
            (cell + 0x4_0000, 0x10_0000), // holds it, longer
            (cell + 0xa_0000, 0x40_0000), // begins above it
        ];
        assert_eq!(holder(there.into_iter(), ask, end), Some((cell + 0x4_0000, 0x10_0000)));
        // Of two as long, the one that begins lower.
        let two = [(cell + 0x8_0000, 0x8_0000), (cell + 0x4_0000, 0x8_0000)];
        assert_eq!(holder(two.into_iter(), ask, end), Some((cell + 0x4_0000, 0x8_0000)));
    }

    /// What windows lie over counts each byte once.
    #[test]
    fn overlapping_windows_cover_their_memory_once() {
        assert_eq!(cover([].into_iter()), 0);
        let apart = [(0x10_0000u64, 0x4_0000u64), (0x20_0000, 0x4_0000)];
        assert_eq!(cover(apart.into_iter()), 0x8_0000);
        // One inside another, one overlapping its end, one touching.
        let over = [
            (0x10_0000u64, 0x10_0000u64),
            (0x14_0000, 0x4_0000),
            (0x1c_0000, 0x8_0000),
            (0x24_0000, 0x4_0000),
        ];
        assert_eq!(cover(over.into_iter()), 0x18_0000);
    }

    /// A tail runs from the ask's page to the end of its 4 MiB cell, and an
    /// ask takes the longest tail there is that holds it.
    #[test]
    fn tails_run_to_the_cells_end_and_the_longest_is_taken() {
        let cell = 0xd_1200_0000u64;
        let ask = cell + 0x12_3456;
        assert_eq!(tail_of(ask, ask + 1), (cell + 0x10_0000, WINDOW - 0x10_0000));
        // The cell's first page: the whole cell, the window there always was.
        assert_eq!(tail_of(cell + 0xffff, cell + 0x1_0000), (cell, WINDOW));
        let end = cell + WINDOW;
        let tail = |from: u64| (cell + from, WINDOW - from);
        // Nothing there, or only tails that begin above the ask.
        assert_eq!(longest_tail([].into_iter(), ask, ask + 1), None);
        assert_eq!(longest_tail([tail(0x20_0000)].into_iter(), ask, ask + 1), None);
        // The longest of those that hold the ask; windows that do not reach
        // the cell's end (cut on a finer grid for asks with a length) and
        // windows of other cells are not tails.
        let there = [
            (cell - WINDOW, WINDOW),
            (cell, 0x4_0000),
            tail(0x8_0000),
            tail(0x10_0000),
            (cell + 0x10_0000, 0x4_0000),
            tail(0x20_0000),
        ];
        assert_eq!(longest_tail(there.into_iter(), ask, ask + 1), Some(tail(0x8_0000)));
        let (start, bytes) = tail(0x8_0000);
        assert!(start <= ask && start + bytes == end);
        // The whole cell's window is the longest tail of all.
        let with_whole = [(cell, WINDOW), tail(0x8_0000)];
        assert_eq!(longest_tail(with_whole.into_iter(), ask, ask + 1), Some((cell, WINDOW)));
    }

    /// The setting takes powers of two from 64 KiB to 4 MiB; anything else
    /// leaves the grid as it was.
    #[test]
    fn the_grid_is_a_power_of_two_or_the_default() {
        assert_eq!(grid(None), WINDOW);
        assert_eq!(grid(Some(4096)), WINDOW);
        assert_eq!(grid(Some(1024)), 1 << 20);
        assert_eq!(grid(Some(256)), 256 << 10);
        assert_eq!(grid(Some(64)), 64 << 10);
        for bad in [0, 32, 100, 1000, 8192] {
            assert_eq!(grid(Some(bad)), WINDOW, "{bad}");
        }
    }

    /// A window holds its ask and is cut on the grid; on the default grid
    /// it is the window there always was.
    #[test]
    fn windows_hold_their_ask_on_the_grid() {
        let (address, end) = (0xd_1234_5678u64, 0xd_1234_5678u64 + 0x9000);
        assert_eq!(window_of(address, end, WINDOW), (0xd_1200_0000, 4 << 20));
        assert_eq!(window_of(address, end, 1 << 20), (0xd_1230_0000, 1 << 20));
        assert_eq!(window_of(address, end, 256 << 10), (0xd_1234_0000, 256 << 10));
        // An ask across a grid line takes both cells.
        let end = address + 0x4_0000;
        assert_eq!(window_of(address, end, 256 << 10), (0xd_1234_0000, 512 << 10));
        for g in [64u64 << 10, 256 << 10, 1 << 20, WINDOW] {
            let (start, len) = window_of(address, end, g);
            assert!(start <= address && start + len >= end);
            assert!(start % g == 0 && len % g == 0);
        }
    }

    #[test]
    fn wide_each_covers_every_index_once_across_chunk_boundaries() {
        for n in [0usize, 1, 2, 7, 17, 1000] {
            let hits: Arc<Vec<AtomicUsize>> = Arc::new((0..n).map(|_| AtomicUsize::new(0)).collect());
            let seen = hits.clone();
            wide_each(n, move |i| {
                seen[i].fetch_add(1, Ordering::Relaxed);
            });
            for (i, hit) in hits.iter().enumerate() {
                assert_eq!(hit.load(Ordering::Relaxed), 1, "n={n}, i={i}");
            }
        }
    }

    #[test]
    fn copied_state_ranged_selects_latest_containing_interval() {
        let state = CopiedState {
            pages: Vec::new(),
            ranged: [(100, 300, 10), (150, 500, 25)],
            memo: Vec::new(),
        };
        assert_eq!(state.ranged(150, 300), 25);
        assert_eq!(state.ranged(100, 200), 10);
        assert_eq!(state.ranged(300, 450), 25);
        assert_eq!(state.ranged(50, 300), 0);
    }
}

/// `range_memo`: the memo of ranges taken whole (`range_memo`) against a
/// model of title memory, its copy and the write journal.
#[cfg(test)]
mod memo_tests {
    use std::collections::{BTreeMap, BTreeSet};

    use super::{CopiedState, MEMO_SLOTS, PAGE, memo_slot};

    /// A tiny xorshift, so that a failure repeats.
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn below(&mut self, n: usize) -> usize {
            (self.next() % n as u64) as usize
        }
    }

    /// `copy_stale`'s decision before the memo, word for word (with the
    /// copy's span given): the memo switched off must decide the same.
    #[allow(clippy::type_complexity)]
    fn old_stale_runs(
        pages: &mut [u64],
        ranged_slots: &mut [(usize, usize, u64); 2],
        (start, end): (usize, usize),
        from: usize,
        to: usize,
        now: u64,
        written: &[(usize, u64)],
    ) -> (Vec<(usize, usize, bool)>, Vec<(usize, u64)>) {
        let base = start / PAGE;
        let mut writes = written.iter().peekable();
        let ranged = ranged_slots.iter().filter(|r| r.0 <= from && to <= r.1).map(|r| r.2).max().unwrap_or(0);
        let (mut runs, mut run) = (Vec::new(), None::<(usize, bool)>);
        let mut again_at: Vec<(usize, u64)> = Vec::new();
        let last = (to - 1) / PAGE;
        for page in from / PAGE..=last {
            let write = match writes.peek() {
                Some(&&(p, w)) if p == page => {
                    writes.next();
                    w
                }
                _ => 0,
            };
            let at = &mut pages[page - base];
            let taken = (*at).max(ranged);
            if taken == 0 || write > taken {
                if (page * PAGE).max(start) >= from && ((page + 1) * PAGE).min(end) <= to {
                    *at = now;
                }
                let again = taken != 0;
                if again {
                    again_at.push((page, taken));
                }
                if let Some((first, known)) = run
                    && known != again
                {
                    runs.push(((first * PAGE).max(from), (page * PAGE).min(to), known));
                    run = None;
                }
                run.get_or_insert((page, again));
            } else if let Some((first, known)) = run.take() {
                runs.push(((first * PAGE).max(from), (page * PAGE).min(to), known));
            }
        }
        if let Some((first, known)) = run {
            runs.push(((first * PAGE).max(from), ((last + 1) * PAGE).min(to), known));
        }
        ranged_slots[0] = (from, to, now);
        if to - from >= ranged_slots[1].1 - ranged_slots[1].0 {
            ranged_slots[1] = (from, to, now);
        }
        (runs, again_at)
    }

    /// Title memory, a copy of it, and the journal of writes, as
    /// `crate::watch` keeps it: a page's last write is the number of the
    /// asking that found it; writes not asked about yet are `dirty`.
    struct World {
        start: usize,
        title: Vec<u8>,
        copy: Vec<u8>,
        state: CopiedState,
        journal: BTreeMap<usize, u64>,
        dirty: BTreeSet<usize>,
        asking: u64,
        /// Bytes written since the asking that stands: a refresh under way
        /// may or may not hold them (the title wrote after its
        /// submission), the next asking owes them.
        late: Vec<(usize, usize)>,
    }

    impl World {
        fn new(start: usize, len: usize) -> Self {
            let pages = (start + len - 1) / PAGE - start / PAGE + 1;
            Self {
                start,
                title: vec![0; len],
                // Not the title's bytes: a page never taken is seen.
                copy: vec![0xEE; len],
                state: CopiedState::new(pages),
                journal: BTreeMap::new(),
                dirty: BTreeSet::new(),
                asking: 0,
                late: Vec::new(),
            }
        }
        fn end(&self) -> usize {
            self.start + self.title.len()
        }
        /// The title writes `[at, at + len)` (any byte, any time).
        fn write(&mut self, rng: &mut Rng, at: usize, len: usize) {
            let len = len.min(self.end() - at);
            for a in at..at + len {
                self.title[a - self.start] = rng.next() as u8;
            }
            for page in at / PAGE..=(at + len - 1) / PAGE {
                self.dirty.insert(page);
            }
        }
        /// A submission's asking: what was written since is noted.
        fn ask(&mut self) -> u64 {
            self.asking += 1;
            for page in std::mem::take(&mut self.dirty) {
                self.journal.insert(page, self.asking);
            }
            self.late.clear();
            self.asking
        }
        fn written(&self, from: usize, to: usize) -> Vec<(usize, u64)> {
            self.journal.range(from / PAGE..to.div_ceil(PAGE)).map(|(&p, &w)| (p, w)).collect()
        }
        /// `Shadow::nothing_new`: known to copy nothing, with what it uses.
        fn nothing_new(&self, from: usize, to: usize, memo: bool) -> bool {
            let base = self.start / PAGE;
            let (first, last) = (from / PAGE, to.div_ceil(PAGE));
            let taken = &self.state.pages[first - base..last - base];
            let ranged = self.state.ranged_with(from, to, memo);
            crate::watch::taken_holds(first, taken, ranged, self.written(from, to).into_iter())
        }
        /// `Shadow::copy_stale` at asking `now`; `late` writes land between
        /// the decision and the copy. Returns the bytes the memo kept.
        fn refresh(&mut self, rng: &mut Rng, from: usize, to: usize, now: u64, memo: bool, late: bool) -> usize {
            let span = (self.start, self.end());
            let written = self.written(from, to);
            let (runs, _, kept) = self.state.stale_runs(span, from, to, now, &written, true, memo);
            if late {
                let at = from + rng.below(to - from);
                let len = 1 + rng.below(64);
                self.write(rng, at, len);
                self.late.push((at, at + len));
            }
            for (a, b, _) in runs {
                let (a, b) = (a - self.start, b - self.start);
                self.copy[a..b].copy_from_slice(&self.title[a..b]);
            }
            self.state.took_whole(from, to, now, memo, self.title.len());
            kept
        }
        /// The copy holds the title's bytes in `[from, to)`, but for bytes
        /// written after the asking that stands.
        fn assert_holds(&self, from: usize, to: usize, what: &str) {
            for a in from..to {
                if self.late.iter().any(|&(x, y)| (x..y).contains(&a)) {
                    continue;
                }
                let i = a - self.start;
                assert_eq!(self.copy[i], self.title[i], "{what}: stale byte at {a:#x} of {from:#x}..{to:#x}");
            }
        }
    }

    /// Ranges inside the copy: within a page, across a page's end, over
    /// several pages; more of them than the memo has slots.
    fn ranges(rng: &mut Rng, start: usize, end: usize, n: usize) -> Vec<(usize, usize)> {
        (0..n)
            .map(|_| {
                let len = match rng.below(4) {
                    0 => 1 + rng.below(256),
                    1 => 1 + rng.below(PAGE / 4),
                    2 => PAGE / 2 + rng.below(PAGE),
                    _ => 1 + rng.below(3 * PAGE),
                };
                let from = start + rng.below(end - start - 1);
                (from, (from + len).min(end))
            })
            .collect()
    }

    /// Submissions with title writes before each, at random, a refresh or
    /// a look for each range a draw asks for, writes now and then between a
    /// refresh's decision and its copy: no byte is ever stale, with the memo
    /// on, off, or switched while the title runs. With it off the refresh
    /// decides exactly as before.
    #[derive(Clone, Copy, PartialEq)]
    enum Memo {
        On,
        Off,
        /// Off first, switched every so many submissions.
        Every(u64),
    }

    fn run(seed: u64, mode: Memo) -> (u64, u64) {
        let mut rng = Rng(seed);
        // A copy that starts and ends inside pages, as title buffers do.
        let start = 5 * PAGE + 0x340;
        let mut world = World::new(start, 11 * PAGE - 0x520);
        let end = world.end();
        let pool = ranges(&mut rng, start, end, 3 * MEMO_SLOTS);
        // The old decision, beside: fed the same with the memo off.
        let mut old_pages = world.state.pages.clone();
        let mut old_slots = [(0, 0, 0); 2];
        let (mut kept, mut looks_by_memo) = (0u64, 0u64);
        let mut memo = mode == Memo::On;
        // With it off throughout: the old decision is asked too.
        let old = mode == Memo::Off;
        for sub in 0..2500u64 {
            if let Memo::Every(every) = mode
                && sub > 0
                && sub % every == 0
            {
                memo = !memo;
            }
            for _ in 0..rng.below(4) {
                let at = start + rng.below(end - start);
                let len = if rng.below(8) == 0 { 1 + rng.below(2 * PAGE) } else { 1 + rng.below(128) };
                world.write(&mut rng, at, len);
            }
            let now = world.ask();
            for _ in 0..1 + rng.below(24) {
                let (from, to) = pool[rng.below(pool.len())];
                if world.nothing_new(from, to, memo) {
                    if memo && !world.nothing_new(from, to, false) {
                        looks_by_memo += 1;
                    }
                    world.assert_holds(from, to, "looked at");
                    continue;
                }
                if old {
                    let written = world.written(from, to);
                    let (runs, again) =
                        old_stale_runs(&mut old_pages, &mut old_slots, (start, end), from, to, now, &written);
                    let mut probe = CopiedState {
                        pages: world.state.pages.clone(),
                        ranged: world.state.ranged,
                        memo: Vec::new(),
                    };
                    let (new_runs, new_again, k) = probe.stale_runs((start, end), from, to, now, &written, true, false);
                    assert_eq!((new_runs, new_again, k), (runs, again, 0), "off: as before");
                }
                let late = rng.below(10) == 0;
                kept += world.refresh(&mut rng, from, to, now, memo, late) as u64;
                if old {
                    assert_eq!(world.state.pages, old_pages, "off: the same pages noted");
                    assert_eq!(world.state.ranged, old_slots, "off: the same slots");
                }
                world.assert_holds(from, to, "refreshed");
            }
        }
        (kept, looks_by_memo)
    }

    #[test]
    fn the_memo_never_serves_stale_bytes_under_random_title_writes() {
        for seed in [0x9E37_79B9_7F4A_7C15, 0x1234_5678_9ABC_DEF1, 0xDEAD_BEEF_0BAD_F00D, 7] {
            let (kept, looks) = run(seed, Memo::On);
            assert!(kept > 0 && looks > 0, "seed {seed:#x}: the memo served nothing (kept {kept}, looks {looks})");
        }
    }

    #[test]
    fn with_the_memo_off_the_refresh_decides_as_before() {
        for seed in [3, 0xFEED_FACE_CAFE_BEEF] {
            assert_eq!(run(seed, Memo::Off), (0, 0));
        }
    }

    #[test]
    fn switching_the_memo_while_the_title_runs_serves_no_stale_bytes() {
        for seed in [11, 0x0F0F_F0F0_1357_9BDF] {
            let (kept, looks) = run(seed, Memo::Every(37));
            assert!(kept > 0 && looks > 0, "seed {seed:#x}: the memo's halves served nothing");
        }
    }

    /// One range taken whole, then pushed out of both slots by others: the
    /// memo alone knows it, and a write to any of its bytes, or to the rest
    /// of a page it holds in part, has it taken again.
    #[test]
    fn any_write_in_a_memoized_range_has_it_taken_again() {
        let mut rng = Rng(5);
        let start = 2 * PAGE;
        let mut world = World::new(start, 6 * PAGE);
        // In part of two pages: never noted page by page.
        let r = (start + PAGE + 100, start + 2 * PAGE + 50);
        let longest = (start + 3 * PAGE + 10, start + 6 * PAGE - 10);
        let other = (start + 10, start + 20);
        assert_ne!(memo_slot(r.0, r.1), memo_slot(longest.0, longest.1));
        assert_ne!(memo_slot(r.0, r.1), memo_slot(other.0, other.1));
        let probes = [r.0, r.0 + 1, start + 2 * PAGE - 1, start + 2 * PAGE, r.1 - 1, start + PAGE + 3, start + 2 * PAGE + 60];
        for &at in &probes {
            world.write(&mut rng, start, 6 * PAGE);
            let now = world.ask();
            for (from, to) in [r, longest, other] {
                world.refresh(&mut rng, from, to, now, true, false);
            }
            let now = world.ask();
            assert!(world.state.ranged(r.0, r.1) == 0, "out of both slots");
            assert!(world.nothing_new(r.0, r.1, true), "the memo knows it");
            assert!(!world.nothing_new(r.0, r.1, false), "the slots alone do not");
            let kept = world.refresh(&mut rng, r.0, r.1, now, true, false);
            assert_eq!(kept, r.1 - r.0, "nothing of it taken again");
            world.assert_holds(r.0, r.1, "memo");
            // One byte written: in it, or beside it in a page it holds in part.
            world.write(&mut rng, at, 1);
            let now = world.ask();
            assert!(!world.nothing_new(r.0, r.1, true), "a write at {at:#x} is seen");
            world.refresh(&mut rng, r.0, r.1, now, true, false);
            world.assert_holds(r.0, r.1, "after a write");
        }
    }

    /// The memo keeps one range a slot; another range in the same slot
    /// takes it over (forgetting the first), and one that holds a range
    /// answers for it only if its whole span holds it.
    #[test]
    fn a_memo_slot_answers_only_for_ranges_it_holds() {
        let mut state = CopiedState::new(16);
        let len = 16 * PAGE;
        state.took_whole(1000, 5000, 7, true, len);
        assert_eq!(state.ranged_with(1000, 5000, true), 7);
        assert_eq!(state.ranged_with(1000, 5000, false), 7, "the last slot");
        // Find another range in the same slot, and one in another.
        let same = (1..).map(|i| (1000 + i, 5000 + i)).find(|&(a, b)| memo_slot(a, b) == memo_slot(1000, 5000)).unwrap();
        for (a, b) in [(20_000, 30_000), (40_000, 90_000)] {
            assert_ne!(memo_slot(a, b), memo_slot(1000, 5000), "the test's ranges need slots of their own");
        }
        state.took_whole(20_000, 30_000, 8, true, len);
        state.took_whole(40_000, 90_000, 9, true, len);
        assert_eq!(state.ranged(1000, 5000), 0);
        assert_eq!(state.ranged_with(1000, 5000, true), 7);
        assert_eq!(state.ranged_with(1000, 5001, true), 0, "not held whole");
        state.took_whole(same.0, same.1, 10, true, len);
        state.took_whole(40_000, 90_000, 11, true, len);
        assert_eq!(state.ranged_with(1000, 5000, true), 0, "its slot was taken over: forgotten");
        // Off: a note lets the memo go.
        state.took_whole(1, 2, 12, false, len);
        assert!(state.memo.is_empty());
        // Small copies keep none.
        let mut small = CopiedState::new(1);
        small.took_whole(0, 100, 1, true, 4096);
        assert!(small.memo.is_empty());
    }
}

/// For device-removed reports: the copy of title memory whose host range
/// starts closest below host GPU address `va`, and where `va` is in it.
pub(crate) fn near(va: u64) -> String {
    let mut all: Vec<(u64, u64, u64)> = buffers()
        .values()
        .filter_map(|e| e.shadow.as_deref().map(|s| (s.gpu, s.start, s.len)))
        .collect();
    all.extend(
        LOOSE
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .map(|s| (s.gpu, s.start, s.len)),
    );
    let below = all.iter().filter(|c| c.0 <= va).max();
    let above = all.iter().filter(|c| c.0 > va).min();
    let mut text = match below {
        Some(&(gpu, start, len)) => format!(
            "; the nearest title memory copy below it: {start:#x}+{len:#x} at host {gpu:#x}, offset {:#x}",
            va - gpu
        ),
        None => "; no title memory copy below it".into(),
    };
    if let Some(&(gpu, start, len)) = above {
        text.push_str(&format!(
            "; the nearest above: {start:#x}+{len:#x} at host {gpu:#x} ({} copies in all)",
            all.len()
        ));
    }
    text
}

#[cfg(test)]
mod wide_copy_tests {
    use super::*;

    /// Copies spread over the kept threads from a lower size on
    /// (`VICTORY_SEND_WIDE`) put every byte where it goes.
    #[test]
    fn copies_spread_from_a_lower_size_are_whole() {
        let from: Vec<u8> = (0..3_000_000u32).map(|i| (i * 7 + i / 251) as u8).collect();
        let mut to = vec![0u8; from.len() + 256];
        let (src, dst) = (from.as_ptr() as usize, to.as_mut_ptr() as usize);
        // Runs of odd sizes and places, as a submission's sends are.
        let copies = vec![
            (src, dst + 3, 700_001),
            (src + 700_001, dst + 700_100, 1_299_999),
            (src + 2_000_000, dst + 2_000_150, 1_000_000),
        ];
        copy_all_from(copies, 256 << 10);
        assert_eq!(&to[3..700_004], &from[..700_001]);
        assert_eq!(&to[700_100..2_000_099], &from[700_001..2_000_000]);
        assert_eq!(&to[2_000_150..3_000_150], &from[2_000_000..]);
        assert!(to[..3].iter().all(|&b| b == 0));
    }
}

#[cfg(test)]
mod wide_chunk_tests {
    use super::{claim, shares, wide_each_from};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

    /// The long pieces go one at a time, the others by the chunk, each
    /// number once.
    #[test]
    fn numbers_are_claimed_once_each_the_single_ones_first() {
        let next = AtomicUsize::new(0);
        let mut got = Vec::new();
        while let Some(range) = claim(&next, 23, 3, 8) {
            got.push(range);
        }
        assert_eq!(got, [(0, 1), (1, 2), (2, 3), (3, 11), (11, 19), (19, 23)]);
        assert_eq!(shares(23, 3, 8), 6);
        // More single ones named than there are numbers.
        assert_eq!(shares(2, 5, 8), 2);
        assert_eq!(shares(0, 0, 8), 0);
        assert_eq!(shares(7, 0, 8), 1);
        assert!(claim(&AtomicUsize::new(0), 0, 0, 8).is_none());
        assert_eq!(claim(&AtomicUsize::new(0), 2, 5, 8), Some((0, 1)));
    }

    /// Every number is worked once, whatever the chunk and however few.
    #[test]
    fn every_number_is_worked_once_whatever_the_chunk() {
        for (n, single, chunk) in [(0, 0, 8), (1, 0, 8), (7, 0, 8), (100, 0, 8), (1000, 3, 16), (300, 300, 4), (257, 1, 1), (9, 2, 256)] {
            let worked: Arc<Vec<AtomicU32>> = Arc::new((0..n).map(|_| AtomicU32::new(0)).collect());
            let counted = worked.clone();
            wide_each_from(n, single, chunk, move |i| {
                counted[i].fetch_add(1, Ordering::Relaxed);
            });
            assert!(worked.iter().all(|w| w.load(Ordering::Relaxed) == 1), "n {n}, single {single}, chunk {chunk}");
        }
    }

    #[test]
    fn differing_cut_covers_unaligned_range_without_underflow() {
        let cut = |start: usize, from: usize, to: usize, threads: usize, i: usize| -> usize {
            if i == threads {
                return to;
            }
            let at = from + (to - from) / threads * i;
            at.saturating_sub(start.wrapping_add(at) % super::PIECE).max(from)
        };
        let (start, from, to, threads) = (usize::MAX - 0x2000, 0x100, 0x4000, 4);
        let bounds: Vec<(usize, usize)> = (0..threads)
            .map(|i| (cut(start, from, to, threads, i), cut(start, from, to, threads, i + 1)))
            .collect();
        assert_eq!(bounds.first().unwrap().0, from);
        assert_eq!(bounds.last().unwrap().1, to);
        for w in bounds.windows(2) {
            assert_eq!(w[0].1, w[1].0);
        }
    }

    #[test]
    fn exact_pool_buckets_and_wide_thread_caps() {
        assert_eq!(super::exact_bucket_size(128), Some((usize::MAX, 256)));
        assert_eq!(super::exact_bucket_size(4 * 456), Some((usize::MAX, (4 * 456u64).next_multiple_of(256))));
        assert_eq!(super::exact_bucket_size(64 << 10), Some((0, 64 << 10)));
        assert_eq!(super::exact_bucket_size((64 << 10) + 1), Some((1, 128 << 10)));
        assert_eq!(super::exact_bucket_size(64 << 20), Some((10, 64 << 20)));
        assert_eq!(super::exact_bucket_size((64 << 20) + 1), None);

        assert_eq!(super::parse_wide_threads(None, 32), 8);
        assert_eq!(super::parse_wide_threads(Some("12"), 32), 12);
        assert_eq!(super::parse_wide_threads(Some("32"), 32), 16);
        assert_eq!(super::parse_wide_threads(Some("0"), 32), 8);
    }
}

/// `entry_burst` 2: windows made outside the windows' table writer.
#[cfg(test)]
mod entry_window_tests {
    use super::*;
    use crate::host::entry_burst::set_here;
    use std::time::{Duration, Instant};

    /// Title addresses no test touches (nothing reads them: a window's
    /// bytes are taken only when a list is recorded).
    const BASE: u64 = 0x7e40_0000_0000;

    fn forget(key: (u64, u64)) {
        LOOSE.write().unwrap_or_else(|e| e.into_inner()).remove(&key);
    }

    #[test]
    fn a_window_is_made_alike_off_and_on_and_only_on_through_a_ticket() {
        if host().is_none() {
            return;
        }
        for (i, level) in [0u8, 1, 2].into_iter().enumerate() {
            set_here(Some(level));
            let address = BASE + i as u64 * (16 << 20) + 0x1230;
            let before = TICKETED_HERE.get();
            let Some(w) = loose(address, address + 256, false, false) else {
                set_here(None);
                return;
            };
            assert!(w.window, "level {level}");
            assert_eq!((w.start, w.len), window_of(address, address + 256, window()), "level {level}");
            let again = loose(address + 512, address + 1024, false, false).unwrap();
            assert!(Arc::ptr_eq(&w, &again), "level {level}: one window for the cell");
            assert_eq!(TICKETED_HERE.get() - before, u64::from(level >= 2), "level {level}");
            let key = (w.start, w.len);
            assert!(!WINDOW_TICKETS.lock().unwrap().contains_key(&key), "level {level}: no ticket left");
            assert!(LOOSE.read().unwrap().get(&key).is_some_and(|s| Arc::ptr_eq(s, &w)));
            forget(key);
        }
        set_here(None);
    }

    #[test]
    fn makers_of_one_window_make_it_once() {
        if host().is_none() {
            return;
        }
        let key = (BASE + (64 << 20), WINDOW);
        let made = Arc::new(AtomicUsize::new(0));
        let threads: Vec<_> = (0..6)
            .map(|_| {
                let made = made.clone();
                std::thread::spawn(move || {
                    let map = LOOSE.write().unwrap_or_else(|e| e.into_inner());
                    if let Some(there) = map.get(&key) {
                        return there.clone();
                    }
                    let make = || {
                        made.fetch_add(1, Ordering::SeqCst);
                        std::thread::sleep(Duration::from_millis(100));
                        new_window(key.0, key.1, false)
                    };
                    loose_ticketed(map, key, &|_| {}, make, || None).expect("a window")
                })
            })
            .collect();
        let got: Vec<_> = threads.into_iter().map(|t| t.join().unwrap()).collect();
        assert_eq!(made.load(Ordering::SeqCst), 1);
        assert!(got.iter().all(|w| Arc::ptr_eq(w, &got[0])));
        assert!(!WINDOW_TICKETS.lock().unwrap().contains_key(&key));
        forget(key);
    }

    #[test]
    fn the_table_is_free_while_a_window_is_made() {
        if host().is_none() {
            return;
        }
        let key = (BASE + (96 << 20), WINDOW);
        let slept = Arc::new(AtomicBool::new(false));
        let (started, at_make) = std::sync::mpsc::channel();
        let maker = {
            let slept = slept.clone();
            std::thread::spawn(move || {
                let map = LOOSE.write().unwrap_or_else(|e| e.into_inner());
                let make = || {
                    started.send(()).unwrap();
                    // As a residency wait under low memory.
                    std::thread::sleep(Duration::from_millis(600));
                    slept.store(true, Ordering::SeqCst);
                    new_window(key.0, key.1, false)
                };
                loose_ticketed(map, key, &|_| {}, make, || None)
            })
        };
        at_make.recv().unwrap();
        // The table's writer is free while the window is made (other tests
        // may hold it a moment: tried until the make is over).
        let t = Instant::now();
        let mut free = false;
        while !slept.load(Ordering::SeqCst) {
            if LOOSE.try_write().is_ok() && !slept.load(Ordering::SeqCst) {
                free = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        let took = t.elapsed();
        let w = maker.join().unwrap().expect("a window");
        assert!(free, "the table was held through the make ({took:?})");
        assert!(LOOSE.read().unwrap().get(&key).is_some_and(|s| Arc::ptr_eq(s, &w)));
        forget(key);
    }

    #[test]
    fn a_maker_that_made_none_leaves_the_window_to_the_next() {
        if host().is_none() {
            return;
        }
        let key = (BASE + (128 << 20), WINDOW);
        let map = LOOSE.write().unwrap_or_else(|e| e.into_inner());
        assert!(loose_ticketed(map, key, &|_| {}, || None, || None).is_none());
        assert!(!WINDOW_TICKETS.lock().unwrap().contains_key(&key));
        assert!(LOOSE.read().unwrap().get(&key).is_none());
        let map = LOOSE.write().unwrap_or_else(|e| e.into_inner());
        let w = loose_ticketed(map, key, &|_| {}, || new_window(key.0, key.1, false), || None).expect("a window");
        assert!(LOOSE.read().unwrap().get(&key).is_some_and(|s| Arc::ptr_eq(s, &w)));
        forget(key);
    }
}

#[cfg(test)]
mod hash_pool_tests {
    use super::*;

    /// Slices are powers of two from 256 bytes, up to a shared buffer.
    #[test]
    fn hash_classes() {
        assert_eq!(hash_class(1), Some(0));
        assert_eq!(hash_class(256), Some(0));
        assert_eq!(hash_class(257), Some(1));
        // 288 bytes for a copy of 1 MiB.
        assert_eq!(hash_class(card_hash_bytes(1 << 20)), Some(1));
        // The largest copy in the card's memory is under 1 GiB.
        assert!(hash_class(card_hash_bytes((1 << 30) - 1)).is_some());
        assert_eq!(hash_class(HASH_BLOCK), Some(14));
        assert_eq!(hash_class(HASH_BLOCK + 1), None);
    }

    /// A fake buffer for the pool: block `n` is at address `n << 24`, so an
    /// address names its block.
    fn block(n: &mut u64) -> impl FnMut(u64) -> Option<(u64, u64)> + '_ {
        move |size| {
            assert_eq!(size, HASH_BLOCK);
            *n += 1;
            Some((*n, *n << 24))
        }
    }

    /// Slices taken together lie apart (none overlaps another, each on a
    /// 256-byte boundary inside its block), a few shared buffers hold
    /// thousands of them, and one given back is the next of its size taken.
    #[test]
    fn hash_slices_lie_apart_and_come_back() {
        let mut pool = HashPool::<u64>::new();
        let mut made = 0;
        let mut taken = Vec::new();
        // 3,000 copies of mixed sizes of hashes.
        for i in 0..3000u64 {
            let bytes = [288, 600, 1100, 300][(i % 4) as usize];
            let (buffer, gpu, class) = pool.take(bytes, block(&mut made)).unwrap();
            let size = HASH_SMALLEST << class;
            assert!(size >= bytes && size < 2 * bytes.max(HASH_SMALLEST));
            assert_eq!(buffer, gpu >> 24);
            assert_eq!(gpu % HASH_SMALLEST, 0, "on a 256-byte boundary");
            assert!((gpu & 0xff_ffff) + size <= HASH_BLOCK, "inside its block");
            taken.push((gpu, gpu + size));
        }
        taken.sort_unstable();
        assert!(taken.windows(2).all(|w| w[0].1 <= w[1].0), "no two overlap");
        assert_eq!(made, 1, "one shared buffer where a buffer each was 3,000");
        assert_eq!(pool.blocks, made);
        let (buffer, gpu, class) = pool.take(288, block(&mut made)).unwrap();
        pool.give(class, buffer, gpu);
        let again = pool.take(300, block(&mut made)).unwrap();
        assert_eq!(again, (buffer, gpu, class));
    }

    /// What a new block leaves of the one before goes to the free lists,
    /// whole, in slices that are then taken.
    #[test]
    fn the_end_of_a_block_is_not_lost() {
        let mut pool = HashPool::<u64>::new();
        let mut made = 0;
        // 1 MiB twice from block 1, then 4 MiB: no room, a second block, and
        // the 2 MiB left of the first goes to the free lists.
        let a = pool.take(1 << 20, block(&mut made)).unwrap();
        let b = pool.take(1 << 20, block(&mut made)).unwrap();
        assert_eq!((a.0, b.0, made), (1, 1, 1));
        let c = pool.take(4 << 20, block(&mut made)).unwrap();
        assert_eq!((c.0, made), (2, 2));
        let left: u64 = pool.free.iter().enumerate().map(|(c, l)| l.len() as u64 * (HASH_SMALLEST << c)).sum();
        assert_eq!(left, 2 << 20, "the 2 MiB left of block 1");
        let d = pool.take(2 << 20, block(&mut made)).unwrap();
        assert_eq!((d.0, d.1 & 0xff_ffff), (1, 2 << 20), "taken from the end of block 1");
        assert_eq!(made, 2);
    }
}

#[cfg(test)]
mod wc_no_back_tests {
    use super::*;
    use crate::wcnoback::{CARD_ONLY, NOT_WC, SMALL, SPOILED, UNKNOWN};

    const MIB: usize = 1 << 20;

    /// These tests set the process-wide switches: one at a time.
    pub(super) static WC_TEST: Mutex<()> = Mutex::new(());

    /// Write-watched private memory of our own (as the title's reservations
    /// are), never freed.
    fn memory(len: usize) -> usize {
        use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc};
        const WRITE_WATCH: u32 = 0x20_0000;
        // SAFETY: a fresh allocation of our own.
        let at = unsafe { VirtualAlloc(std::ptr::null(), len, MEM_RESERVE | MEM_COMMIT | WRITE_WATCH, PAGE_READWRITE) };
        assert!(!at.is_null());
        at as usize
    }

    /// A copy in the card's memory of `[at, at + len)`, as refreshed once.
    fn card_copy(at: usize, len: usize) -> Arc<Shadow> {
        let data = memory(len) as *mut u8;
        let shadow = Shadow::unbacked(at as u64, data, len as u64, true);
        shadow.watched.store(1, Ordering::Relaxed);
        shadow
    }

    /// With the switch on, a big write-combined copy keeps its shader writes
    /// on the card (nothing is declared, so nothing is compared, fetched or
    /// landed in title memory); one below the minimum, one outside
    /// write-combined memory and one in the PC's memory are declared as
    /// before; with the switch off none is looked at.
    #[test]
    fn wc_no_back_keeps_only_big_write_combined_card_copies() {
        let _only = WC_TEST.lock().unwrap_or_else(|e| e.into_inner());
        let wc = memory(4 * MIB);
        crate::wcnoback::title_memory_write_combined(wc, 4 * MIB);
        let plain = memory(2 * MIB);
        let (big, small, other) = (card_copy(wc, 2 * MIB), card_copy(wc + 3 * MIB, 64 << 10), card_copy(plain, 2 * MIB));
        let in_pc = Shadow::unbacked((wc + 2 * MIB) as u64, memory(MIB) as *mut u8, MIB as u64, false);
        in_pc.watched.store(1, Ordering::Relaxed);

        crate::perf::WC_NO_BACK.set("0").unwrap();
        for copy in [&big, &small, &other, &in_pc] {
            assert!(!copy.wc_keeps(), "switch off: declared as before");
            assert_eq!(copy.wcnb.load(Ordering::Relaxed), UNKNOWN, "switch off: not even looked at");
            assert!(!copy.stores_kept());
        }

        crate::perf::WC_NO_BACK.set("1").unwrap();
        assert!(big.wc_keeps(), "a big write-combined card copy keeps its writes on the card");
        assert_eq!(big.wcnb.load(Ordering::Relaxed), CARD_ONLY);
        assert!(big.stores_kept(), "only the dwords the title changes go up from then on");
        assert!(big.wc_keeps(), "and again");
        assert!(!small.wc_keeps(), "below VICTORY_WC_NO_BACK_MIN_KB: declared as before");
        assert_eq!(small.wcnb.load(Ordering::Relaxed), SMALL);
        assert!(!other.wc_keeps(), "not write-combined: declared as before");
        assert_eq!(other.wcnb.load(Ordering::Relaxed), NOT_WC);
        assert!(!in_pc.wc_keeps(), "a copy in the PC's memory: declared as before");
        assert!(!small.stores_kept() && !other.stores_kept() && !in_pc.stores_kept());

        // Another copy over its memory: copied back again from then on.
        let _over = card_copy(wc + MIB, 4096);
        assert_eq!(big.wcnb.load(Ordering::Relaxed), SPOILED);
        assert!(!big.wc_keeps(), "spoiled: declared as before");

        // A texture or the memory going spoils one too.
        let wc2 = memory(2 * MIB);
        crate::wcnoback::title_memory_write_combined(wc2, 2 * MIB);
        let second = card_copy(wc2, 2 * MIB);
        assert!(second.wc_keeps());
        crate::wcnoback::texture_reads(wc2 + 4096, 4096);
        assert!(!second.wc_keeps(), "a texture over it");
        let wc3 = memory(2 * MIB);
        crate::wcnoback::title_memory_write_combined(wc3, 2 * MIB);
        let third = card_copy(wc3, 2 * MIB);
        assert!(third.wc_keeps());
        crate::wcnoback::memory_gone(wc3, wc3 + 4096);
        assert!(!third.wc_keeps(), "its memory freed in part");

        // Released write-combined memory is not taken for such any more.
        let wc4 = memory(2 * MIB);
        crate::wcnoback::title_memory_write_combined(wc4, 2 * MIB);
        crate::wcnoback::title_memory_write_combined_released(wc4, 0);
        assert!(!card_copy(wc4, 2 * MIB).wc_keeps());

        crate::perf::WC_NO_BACK.set("0").unwrap();
        crate::wcnoback::forget_all_spans();
    }

    /// A copy left on the card is refreshed by the dwords the title changed:
    /// a title write into a page does not send the page's other bytes (which
    /// may be older than what shaders wrote on the card). A copy as before
    /// (not left on the card, no `send_changed`) sends the page whole.
    #[test]
    fn a_copy_left_on_the_card_sends_only_what_the_title_changed() {
        let _only = WC_TEST.lock().unwrap_or_else(|e| e.into_inner());
        let wc = memory(2 * MIB);
        crate::wcnoback::title_memory_write_combined(wc, 2 * MIB);
        let plain = memory(2 * MIB);
        crate::perf::WC_NO_BACK.set("1").unwrap();
        let kept = card_copy(wc, 2 * MIB);
        assert!(kept.wc_keeps());
        let before = card_copy(plain, 2 * MIB);
        crate::perf::WC_NO_BACK.set("0").unwrap();
        for (copy, at) in [(&kept, wc), (&before, plain)] {
            // Both sides hold what title memory holds.
            copy.take(at, at + PAGE, true);
            copy.take_dirty();
            // The title writes one dword of the page.
            // SAFETY: the test's own memory.
            unsafe { (at as *mut u32).add(100).write(0xdead_beef) };
            copy.take(at, at + PAGE, true);
            let dirty = copy.take_dirty();
            if Arc::ptr_eq(copy, &kept) {
                assert_eq!(dirty, vec![(400, 404)], "only the title's dword goes up");
            } else {
                assert_eq!(dirty, vec![(0, PAGE)], "as before: the page goes up whole");
            }
        }
        crate::wcnoback::forget_all_spans();
    }

    /// What upstream's `gpu_writes` asks, as its own test reads: a copy in the
    /// card's memory, at least the minimum long, whole in write-combined
    /// memory, no hardware ray tracing (its `wc_no_back()` includes that).
    fn upstream_oracle(card: bool, len: usize, wc: bool, rt: bool) -> bool {
        !rt && card && len as u64 >= crate::wcnoback::min_bytes() && wc
    }

    /// `VICTORY_WC_NO_BACK=2` skips exactly the copies upstream's test
    /// takes, whatever our own rule refuses (windows, mapped, unwatched,
    /// shared); the control (a table row with ray tracing on) must skip none;
    /// `0` and `1` never take the upstream path.
    #[test]
    fn wc_no_back_2_skips_what_upstream_skips() {
        use std::sync::atomic::Ordering::Relaxed;
        let _only = WC_TEST.lock().unwrap_or_else(|e| e.into_inner());
        let wc = memory(8 * MIB);
        crate::wcnoback::title_memory_write_combined(wc, 6 * MIB);
        let plain = memory(2 * MIB);
        // (name, copy, in write-combined memory)
        let mk = |at: usize, len: usize, card: bool, window: bool, mapped: bool| {
            let c = Shadow::unbacked_kind(at as u64, memory(len) as *mut u8, len as u64, card, window, mapped);
            c.watched.store(1, Relaxed);
            c
        };
        let mut table: Vec<(&str, Arc<Shadow>, bool)> = vec![
            ("big card copy", mk(wc, 2 * MIB, true, false, false), true),
            ("exactly the minimum", mk(wc + 2 * MIB, MIB, true, false, false), true),
            ("a page under the minimum", mk(wc + 3 * MIB, MIB - 4096, true, false, false), true),
            ("small", mk(wc + 4 * MIB, 64 << 10, true, false, false), true),
            ("in the PC's memory", mk(wc + 4 * MIB + (64 << 10), 2 * MIB, false, false, false), true),
            ("not write-combined", mk(plain, 2 * MIB, true, false, false), false),
            ("past the region's end", mk(wc + 5 * MIB, 2 * MIB, true, false, false), false),
            ("window (ours refuses)", mk(wc, 2 * MIB, true, true, false), true),
            ("mapped (ours refuses)", mk(wc, 2 * MIB, true, false, true), true),
        ];
        let unwatched = mk(wc, 2 * MIB, true, false, false);
        unwatched.watched.store(NOT_WATCHED, Relaxed);
        table.push(("unwatched (ours refuses)", unwatched, true));
        let shared = mk(wc, 2 * MIB, true, false, false);
        shared.lazy.store(2, Relaxed);
        table.push(("lazy / shared (ours refuses)", shared, true));

        crate::wcnoback::TEST_UPSTREAM.store(true, Relaxed);
        for (rt, value) in [(false, "0"), (false, "1"), (false, "2"), (true, "2")] {
            crate::wcnoback::TEST_RT.store(rt, Relaxed);
            crate::perf::WC_NO_BACK.set(value).unwrap();
            for (name, copy, in_wc) in &table {
                let want = value == "2" && upstream_oracle(copy.card.is_some(), copy.len as usize, *in_wc, rt);
                assert_eq!(copy.wc_upstream_keeps(), want, "{name}: value {value}, ray tracing {rt}");
                assert!(!copy.stores_kept(), "{name}: upstream's rule sends whole pages (no keep_stores)");
                assert_eq!(copy.wcnb.load(Relaxed), UNKNOWN, "{name}: our own rule's state is not touched");
                // Our own rule is not asked while 2 is the value.
                if value != "1" {
                    assert!(!copy.wc_keeps(), "{name}: wc_keeps is value 1's");
                }
            }
        }
        // The positive control of the ray-tracing row: without it, the big copy skips.
        crate::wcnoback::TEST_RT.store(false, Relaxed);
        assert!(table[0].1.wc_upstream_keeps(), "control: no ray tracing, it skips");
        // Ours stays as it was under 1: it refuses what upstream's takes.
        crate::perf::WC_NO_BACK.set("1").unwrap();
        assert!(!table[0].1.wc_upstream_keeps(), "value 1: the upstream path is off");
        let window = &table[7].1;
        assert!(window.wc_strict_refusal().is_some(), "ours refuses a window");
        assert!(table[10].1.wc_strict_refusal().is_some(), "ours refuses a shared copy");
        assert!(table[9].1.wc_strict_refusal().is_some(), "ours refuses an unwatched one");
        assert!(table[0].1.wc_strict_refusal().is_none(), "ours takes the plain one");
        // Launch-only: a live 2 is refused unless the launch gave it.
        crate::wcnoback::TEST_UPSTREAM.store(false, Relaxed);
        if !crate::wcnoback::upstream_launched() {
            assert!(crate::perf::WC_NO_BACK.set("2").is_err());
        }
        crate::perf::WC_NO_BACK.set("0").unwrap();
        crate::wcnoback::forget_all_spans();
    }

    /// Ray-traced lighting (`memclass::held_off`: hardware ray tracing or the
    /// title's builder) turns both rules off, and the stricter rule is on at
    /// `1` only: `2` never takes its path.
    #[test]
    fn wc_no_back_does_nothing_under_ray_traced_lighting() {
        use std::sync::atomic::Ordering::Relaxed;
        let _only = WC_TEST.lock().unwrap_or_else(|e| e.into_inner());
        let wc = memory(2 * MIB);
        crate::wcnoback::title_memory_write_combined(wc, 2 * MIB);
        let copy = Shadow::unbacked(wc as u64, memory(2 * MIB) as *mut u8, 2 * MIB as u64, true);
        copy.watched.store(1, Relaxed);
        crate::wcnoback::TEST_UPSTREAM.store(true, Relaxed);
        for (value, strict, upstream) in [("0", false, false), ("1", true, false), ("2", false, true)] {
            crate::perf::WC_NO_BACK.set(value).unwrap();
            crate::memclass::HELD_OFF_HERE.set(Some(true));
            assert!(!crate::wcnoback::on() && !crate::wcnoback::upstream(), "{value}: held off");
            assert!(!copy.wc_keeps() && !copy.wc_upstream_keeps(), "{value}: held off, every write is copied back");
            assert_eq!((copy.wcnb.load(Relaxed), copy.wcnb_up.load(Relaxed)), (UNKNOWN, 0), "{value}: nothing looked at");
            crate::memclass::HELD_OFF_HERE.set(Some(false));
            assert_eq!((crate::wcnoback::on(), crate::wcnoback::upstream()), (strict, upstream), "{value}: not held off");
        }
        assert!(copy.wc_upstream_keeps(), "control: not held off, 2 leaves it on the card");
        crate::memclass::HELD_OFF_HERE.set(None);
        crate::wcnoback::TEST_UPSTREAM.store(false, Relaxed);
        crate::perf::WC_NO_BACK.set("0").unwrap();
        crate::wcnoback::forget_all_spans();
    }
}

#[cfg(test)]
mod unified_back_tests {
    use super::*;
    use crate::memclass as m;

    const REGION: usize = 64 << 10;

    /// The regions of the test's title memory, in order: the protection
    /// recorded for each (0: none) and its class. The last region is a
    /// write-combined one the title was seen reading.
    const PROTECT: [(u32, usize); 8] = [
        (0, m::UNKNOWN),
        (0x2404, m::WC),
        (0x22004, m::COHERENT),
        (0x2004, m::NONCOHERENT),
        (0x1004, m::GPU_RO),
        (0x4, m::CPU_ONLY),
        (0x42404, m::UNCACHED),
        (0x2404, m::WC),
    ];

    /// Write-watched private memory of our own, never freed.
    fn memory(len: usize) -> usize {
        use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc};
        const WRITE_WATCH: u32 = 0x20_0000;
        // SAFETY: a fresh allocation of our own.
        let at = unsafe { VirtualAlloc(std::ptr::null(), len, MEM_RESERVE | MEM_COMMIT | WRITE_WATCH, PAGE_READWRITE) };
        assert!(!at.is_null());
        at as usize
    }

    /// Title memory of the regions, each recorded with its protection, the
    /// last noted as read by the title (as `VICTORY_UNIFIED_READ_BLOCKS`
    /// notes the reader probe's blocks).
    fn title() -> usize {
        let at = memory(PROTECT.len() * REGION);
        for (i, &(p, _)) in PROTECT.iter().enumerate() {
            if p != 0 {
                m::title_memory_protection(at + i * REGION, REGION, p, 0x283, true, false);
            }
        }
        m::note_read_blocks((at + 7 * REGION) as u64, (at + 8 * REGION) as u64);
        at
    }

    /// One submission over a copy in the PC's memory of `[at, at + len)`:
    /// title memory and the copy hold 0x11; a shader write of all of it is
    /// declared (`Shadow::gpu_writes`' choice: whole with the switch at 0,
    /// else `Shadow::unified_pieces`); the GPU writes 0x22 over all of the
    /// copy; the copy-back runs for what was declared. Title memory after.
    fn submit(at: usize, len: usize) -> Vec<u8> {
        let data = memory(len) as *mut u8;
        // SAFETY (both): the test's own memory.
        unsafe { std::ptr::write_bytes(at as *mut u8, 0x11, len) };
        unsafe { std::ptr::write_bytes(data, 0x11, len) };
        let copy = Shadow::unbacked(at as u64, data, len as u64, false);
        let declared: Vec<(usize, usize)> = match copy.unified_pieces(at as u64, len as u64) {
            None => vec![(at, at + len)],
            Some(pieces) => pieces.into_iter().map(|(a, b)| (a as usize, b as usize)).collect(),
        };
        for &(a, b) in &declared {
            copy.writing(a, b - a);
        }
        take_snapshots();
        // SAFETY: the copy's memory: the GPU writes all of it.
        unsafe { std::ptr::write_bytes(data, 0x22, len) };
        for &(a, b) in &declared {
            copy.copy_back(a, b - a);
        }
        copy.copy_back_done(&declared);
        // SAFETY: the test's own memory.
        unsafe { std::slice::from_raw_parts(at as *const u8, len) }.to_vec()
    }

    fn defaults() {
        crate::perf::WC_PIECES.set("2").unwrap();
        crate::perf::UNIFIED_ALIAS.set("1").unwrap();
    }

    /// At 0 nothing is looked at (declared whole, as before). On, the class
    /// rule answers for every declared write, so `Shadow::gpu_writes`
    /// returns before `wc_no_back` is asked: its state stays untouched.
    #[test]
    fn off_looks_at_nothing_and_on_it_owns_the_decision() {
        let _only = wc_no_back_tests::WC_TEST.lock().unwrap_or_else(|e| e.into_inner());
        let at = title();
        defaults();
        let wc = at + REGION;
        let copy = Shadow::unbacked(wc as u64, memory(REGION) as *mut u8, REGION as u64, true);
        copy.watched.store(1, Ordering::Relaxed);
        crate::perf::UNIFIED_BACK.set("0").unwrap();
        assert_eq!(copy.unified_pieces(wc as u64, REGION as u64), None);
        assert_eq!(copy.ucls.load(Ordering::Relaxed), 0, "not even looked up");
        assert!(!copy.stores_kept() && !copy.ub_left.load(Ordering::Relaxed));
        crate::perf::WC_NO_BACK.set("1").unwrap();
        for on in ["1", "ro"] {
            crate::perf::UNIFIED_BACK.set(on).unwrap();
            assert!(copy.unified_pieces(wc as u64, REGION as u64).is_some(), "{on}: the class rule decides");
            assert_eq!(copy.wcnb.load(Ordering::Relaxed), crate::wcnoback::UNKNOWN, "{on}: wc_no_back not asked");
        }
        crate::perf::WC_NO_BACK.set("0").unwrap();
        crate::perf::UNIFIED_BACK.set("0").unwrap();
        crate::wcnoback::forget_all_spans();
    }

    /// Ray-traced lighting holds `unified_back` at 0 (`memclass::held_off`):
    /// with the switch at `1`, nothing is looked at and the real copy-back
    /// brings back every byte the shaders wrote, as at 0; without it the
    /// set leaves its classes on the card.
    #[test]
    fn ray_traced_lighting_copies_everything_back_with_the_switch_at_1() {
        let at = title();
        defaults();
        let len = PROTECT.len() * REGION;
        crate::perf::UNIFIED_BACK.set("1").unwrap();
        m::HELD_OFF_HERE.set(Some(true));
        let wc = at + REGION;
        let copy = Shadow::unbacked(wc as u64, memory(REGION) as *mut u8, REGION as u64, true);
        assert_eq!(copy.unified_pieces(wc as u64, REGION as u64), None, "held off: declared whole");
        assert_eq!(copy.ucls.load(Ordering::Relaxed), 0, "not even looked up");
        let held = submit(at, len);
        assert!(held.iter().all(|&b| b == 0x22), "held off: all the shaders wrote comes back");
        m::HELD_OFF_HERE.set(Some(false));
        let set = submit(at, len);
        assert!(set.iter().any(|&b| b == 0x11), "not held: the set leaves its classes on the card");
        m::HELD_OFF_HERE.set(None);
        crate::perf::UNIFIED_BACK.set("0").unwrap();
    }

    /// The contract question of `unified_back`, by the real copy-back: title memory
    /// after a submission, region by region, with the switch at 0, `ro` and
    /// `1`. `ro` leaves out only GPU read-only memory (the console's GPU
    /// cannot write it; its title bytes are what the console has), so every
    /// class the title can read lands byte for byte as at 0. `1` (#3838's
    /// set) also leaves out write-combined memory above the floor and cached
    /// non-coherent memory, which the title's CPU may read by the contract:
    /// it is not the contract, and the test says so. Under `1`, unknown,
    /// coherent, CPU-only and uncached memory, write-combined copies below
    /// the floor and blocks the title was seen reading land as at 0.
    #[test]
    fn the_class_rule_never_skips_a_copy_back_the_title_can_read() {
        let at = title();
        defaults();
        let len = PROTECT.len() * REGION;
        let region = |bytes: &[u8], i: usize| bytes[i * REGION..(i + 1) * REGION].to_vec();
        crate::perf::UNIFIED_BACK.set("0").unwrap();
        let off = submit(at, len);
        assert!(off.iter().all(|&b| b == 0x22), "0: all the shaders wrote comes back");

        crate::perf::UNIFIED_BACK.set("ro").unwrap();
        let ro = submit(at, len);
        for (i, &(_, class)) in PROTECT.iter().enumerate() {
            if class == m::GPU_RO {
                assert!(region(&ro, i).iter().all(|&b| b == 0x11), "ro: GPU read-only memory keeps the title's bytes");
            } else {
                assert_eq!(region(&ro, i), region(&off, i), "ro: {} memory as at 0", m::NAMES[class]);
            }
        }

        crate::perf::UNIFIED_BACK.set("1").unwrap();
        let set = submit(at, len);
        for (i, &(_, class)) in PROTECT.iter().enumerate() {
            let same = region(&set, i) == region(&off, i);
            match class {
                _ if i == 7 => assert!(same, "1: a write-combined block the title was seen reading comes back"),
                m::WC | m::NONCOHERENT | m::GPU_RO => {
                    assert!(!same, "1 leaves {} memory out (title-readable but gpu-ro: not the contract)", m::NAMES[class])
                }
                _ => assert!(same, "1: {} memory as at 0", m::NAMES[class]),
            }
        }
        // `unified_noncoherent` 1: cached non-coherent memory comes back too.
        crate::perf::UNIFIED_NONCOHERENT.set("1").unwrap();
        let nc = submit(at, len);
        crate::perf::UNIFIED_NONCOHERENT.set("0").unwrap();
        assert_eq!(region(&nc, 3), region(&off, 3), "unified_noncoherent 1: non-coherent memory as at 0");
        assert_ne!(region(&nc, 1), region(&off, 1), "write-combined above the floor still left");
        // Below the floor (1024 bytes) write-combined memory comes back
        // under `1`: small results the title reads back (exposure).
        assert!(submit(at + REGION, 512).iter().all(|&b| b == 0x22), "1: below the floor as at 0");
        crate::perf::UNIFIED_BACK.set("0").unwrap();
    }

    /// `unified_alias`: a piece `1` would leave is copied back when another
    /// host copy holds some of it (`1`: only for copies under 1 MiB, #3838's
    /// rule; `0` never; `2` any copy).
    #[test]
    fn what_another_copy_holds_comes_back() {
        let at = title();
        defaults();
        crate::perf::UNIFIED_BACK.set("1").unwrap();
        let wc = at + REGION;
        let window = Shadow::unbacked(wc as u64, memory(REGION) as *mut u8, REGION as u64, false);
        let big_len = 1 << 20;
        let big_title = memory(big_len);
        m::title_memory_protection(big_title, big_len, 0x2404, 0x283, true, false);
        let other = Shadow::unbacked(big_title as u64, memory(4096) as *mut u8, 4096, false);
        let keys = [(wc as u64, REGION as u64), (big_title as u64, 4096u64)];
        {
            let mut loose = LOOSE.write().unwrap();
            loose.insert(keys[0], window.clone());
            loose.insert(keys[1], other.clone());
        }
        struct Out([(u64, u64); 2]);
        impl Drop for Out {
            fn drop(&mut self) {
                let mut loose = LOOSE.write().unwrap_or_else(|e| e.into_inner());
                for k in self.0 {
                    loose.remove(&k);
                }
            }
        }
        let _out = Out(keys);
        let small = Shadow::unbacked((wc + 4096) as u64, memory(8192) as *mut u8, 8192, false);
        let big = Shadow::unbacked(big_title as u64, memory(big_len) as *mut u8, big_len as u64, false);
        let alone_at = (big_title + (512 << 10)) as u64;
        let alone = Shadow::unbacked(alone_at, memory(4096) as *mut u8, 4096, false);
        for (rule, small_back, big_back) in [("1", true, false), ("0", false, false), ("2", true, true)] {
            crate::perf::UNIFIED_ALIAS.set(rule).unwrap();
            let s = small.unified_pieces((wc + 4096) as u64, 8192).unwrap();
            assert_eq!(s.is_empty(), !small_back, "unified_alias={rule}, a small copy under a window: {s:?}");
            let b = big.unified_pieces(big_title as u64, 4096).unwrap();
            assert_eq!(b.is_empty(), !big_back, "unified_alias={rule}, a 1 MiB copy another holds: {b:?}");
            let a = alone.unified_pieces(alone_at, 4096).unwrap();
            assert!(a.is_empty(), "unified_alias={rule}: a copy no other holds stays on the card");
        }
        crate::perf::UNIFIED_ALIAS.set("1").unwrap();
        crate::perf::UNIFIED_BACK.set("0").unwrap();
    }

    /// A refresh of a card copy whose writes `1` left on the card, after a
    /// title write into one dword of a page: with `unified_keep_stores` 0
    /// (the default, upstream #3838's way) the page goes up whole, exactly
    /// as for a copy no switch touched; with 1 only the dword goes up (what
    /// shaders left beside it stays). Nothing stays switched on the copy, and
    /// `ro` changes nothing in how a copy is refreshed.
    #[test]
    fn a_card_copy_with_writes_left_sends_written_pages_whole_unless_keep_stores() {
        let at = title();
        defaults();
        crate::perf::UNIFIED_BACK.set("1").unwrap();
        let wc = at + REGION;
        let copy = Shadow::unbacked(wc as u64, memory(REGION) as *mut u8, REGION as u64, true);
        copy.watched.store(1, Ordering::Relaxed);
        assert_eq!(copy.unified_pieces(wc as u64, REGION as u64), Some(vec![]), "left on the card whole");
        assert!(copy.ub_left.load(Ordering::Relaxed));
        assert!(!copy.stores_kept(), "nothing switched on the copy itself");
        // A copy no switch touched, over other memory, for the old path.
        let plain_at = at + 2 * REGION;
        let plain = Shadow::unbacked(plain_at as u64, memory(REGION) as *mut u8, REGION as u64, true);
        plain.watched.store(1, Ordering::Relaxed);
        let mut value = 0xdead_beefu32;
        for keep in ["0", "1"] {
            crate::perf::UNIFIED_KEEP_STORES.set(keep).unwrap();
            for (c, a) in [(&copy, wc), (&plain, plain_at)] {
                // Both sides hold what title memory holds.
                c.take(a, a + PAGE, true);
                c.take_dirty();
                value += 1;
                // SAFETY: the test's own memory: the title writes one dword.
                unsafe { (a as *mut u32).add(100).write(value) };
                c.take(a, a + PAGE, true);
                let dirty = c.take_dirty();
                if keep == "1" && Arc::ptr_eq(c, &copy) {
                    assert_eq!(dirty, vec![(400, 404)], "keep_stores 1: only the title's dword goes up");
                } else {
                    assert_eq!(dirty, vec![(0, PAGE)], "keep_stores {keep}: the page goes up whole, as upstream and as before");
                }
            }
        }
        crate::perf::UNIFIED_KEEP_STORES.set("0").unwrap();

        crate::perf::UNIFIED_BACK.set("ro").unwrap();
        let ro_at = at + 4 * REGION;
        let ro = Shadow::unbacked(ro_at as u64, memory(REGION) as *mut u8, REGION as u64, true);
        assert_eq!(ro.unified_pieces(ro_at as u64, REGION as u64), Some(vec![]), "GPU read-only: left");
        assert!(!ro.ub_left.load(Ordering::Relaxed) && !ro.stores_kept(), "refreshed as before");
        crate::perf::UNIFIED_BACK.set("0").unwrap();
    }

    /// Run 20261130-144357's reproducer. Each frame the title sets a counter
    /// back to 0 (the value the copy's CPU side already holds) and a shader
    /// counts up in the card's copy, its writes left there by `1`. With
    /// `unified_keep_stores` 1 the reset compares equal and is never sent: the
    /// card keeps last frame's count and the shader counts on from it (the
    /// growing mesh dispatches). With 0 the written page goes up whole, so the
    /// reset reaches the card. The frame line counts those whole sends.
    #[test]
    fn a_counter_reset_reaches_the_card_only_without_keep_stores() {
        let at = title();
        defaults();
        crate::perf::UNIFIED_BACK.set("1").unwrap();
        let wc = at + REGION;
        let copy = Shadow::unbacked(wc as u64, memory(REGION) as *mut u8, REGION as u64, true);
        copy.watched.store(1, Ordering::Relaxed);
        assert_eq!(copy.unified_pieces(wc as u64, REGION as u64), Some(vec![]), "the count is left on the card");
        let counter = 100 * 4;
        // The card's side, as sends and the shader leave it.
        let mut card = vec![0u8; REGION];
        let send = |card: &mut Vec<u8>, dirty: Vec<(usize, usize)>| {
            for (a, b) in dirty {
                // SAFETY: inside the copy's CPU side, `REGION` bytes.
                let side = unsafe { std::slice::from_raw_parts(copy.data.add(a), b - a) };
                card[a..b].copy_from_slice(side);
            }
        };
        for (keep, last) in [("1", 3u32), ("0", 1u32)] {
            crate::perf::UNIFIED_KEEP_STORES.set(keep).unwrap();
            card.fill(0);
            // SAFETY: the test's own memory.
            unsafe { std::ptr::write_bytes(wc as *mut u8, 0, REGION) };
            copy.take(wc, wc + PAGE, true);
            let first = copy.take_dirty();
            send(&mut card, first);
            let mut count = 0;
            for _frame in 0..3 {
                // The title resets the counter (to the 0 it held before).
                // SAFETY: the test's own memory.
                unsafe { ((wc + counter) as *mut u32).write_volatile(0) };
                copy.take(wc, wc + PAGE, true);
                let dirty = copy.take_dirty();
                send(&mut card, dirty);
                // The shader counts one up on the card; its write is left there.
                count = u32::from_le_bytes(card[counter..counter + 4].try_into().unwrap()) + 1;
                card[counter..counter + 4].copy_from_slice(&count.to_le_bytes());
            }
            assert_eq!(count, last, "unified_keep_stores={keep}: the count after three frames");
        }
        // The whole sends of the `0` frames are on the frame line.
        let line = m::line(1.0).expect("unified_back is on");
        assert!(line.contains("indirect mesh largest group count"), "{line}");
        assert!(!line.contains(" 0.0 runs, 0 KB sent whole"), "{line}");
        crate::perf::UNIFIED_KEEP_STORES.set("0").unwrap();
        crate::perf::UNIFIED_BACK.set("0").unwrap();
    }
}
