//! Memory classes of title memory, and copy-back by class (`unified_back`,
//! live, default 0: every declared shader write is copied back, as before).
//!
//! After x86's trustno1-coder PR #3838 ("copy-back by memory class":
//! `VICTORY_UNIFIED_BACK`, `VICTORY_WC_PIECES`, `VICTORY_WC_NO_BACK_MIN_BYTES`,
//! `VICTORY_UNIFIED_ALIAS`), ported by hand.
//!
//! The title says how each processor reaches each range of its memory in
//! the protection it passes to `XMemVirtualAlloc` (the console's rules for
//! graphics memory and for that call, in our words):
//! - GPU read-only (`PAGE_GRAPHICS_READONLY`, `_EXECUTE`, `_EXECUTE_READ`):
//!   shaders cannot write it. Nothing there is to come back: the only class
//!   whose copy-back the console contract lets us leave out.
//! - write-combined and GPU-writable ("garlic"): the CPU writes it combined
//!   and reads it uncached. Reads are slow and advised against, never
//!   forbidden; this title reads GPU-written pages of its 1.3 GB pool of this
//!   kind (reader probe, 2026-11-28).
//! - coherent ("onion"): made for the CPU to read what the GPU wrote.
//! - cached, GPU-writable, not coherent ("cached garlic"): the CPU may read
//!   GPU writes once both sides' caches are flushed; advised against for GPU
//!   writes the CPU reads, not forbidden.
//! - GPU-uncached (`PAGE_GRAPHICS_NOCACHE`) or CPU-uncached, GPU-writable:
//!   the GPU's writes are to be seen by the CPU at once (fence and label
//!   write-backs). Always copied back here.
//! - no GPU bits: the GPU reaches the pages only through another mapping of
//!   them, and the CPU reads what it wrote there.
//!
//! Choices of `unified_back`:
//! - `0`: as before.
//! - `ro`: pieces of GPU read-only memory are not declared. By the contract
//!   the title cannot tell: its memory there holds what its CPU stored.
//! - `1`: #3838's measured set, whole: the classes named in
//!   `VICTORY_UNIFIED_BACK_CLASSES` (`wc,coherent,cpu-only,unknown` if not
//!   given; `uncached` always) are copied back, and of the write-combined
//!   pieces only those of copies under the floor (`VICTORY_WC_NO_BACK_MIN_BYTES`,
//!   1024 bytes) or that [`crate::perf::WC_PIECES`] leaves out. NOT the
//!   console's contract: write-combined and cached non-coherent memory may be
//!   read by the title's CPU, which then sees the bytes from before the
//!   shaders wrote. What keeps it to memory the title does not read:
//!   - the floor (small write-combined results the title reads back, such
//!     as exposure, stay copied back: #3838's 64-256 byte finding);
//!   - [`crate::perf::UNIFIED_ALIAS`]: a piece another host copy holds is
//!     copied back (that copy is refreshed from title memory; faces' skinning
//!     data went stale without it, #3838);
//!   - `VICTORY_UNIFIED_READ_BLOCKS` (a learned-blocks file of the reader
//!     probe, `attr-learned-6.txt`): a piece in a 64 KiB block the title was
//!     seen reading is copied back;
//!   - [`crate::perf::UNIFIED_KEEP_STORES`] (default 0, upstream's way): a
//!     page the title wrote in a copy with writes left goes up whole, over
//!     what shaders left beside it (the 11-28 "write hole"); 1 sends only the
//!     dwords the title changed, which loses a reset to a value the copy held
//!     before (a counter set to 0 again: run 20261130-144357's growing mesh
//!     dispatches). Whole sends are counted ([`card_whole_over_left`],
//!     [`refreshed_over_left`]).
//!
//! With `unified_back` on it owns every declared shader write; `wc_no_back`
//! (`crate::wcnoback`) is looked at only while it is `0`.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{OnceLock, RwLock};

/// No protection known for the address (not the title's `XMemVirtualAlloc`
/// memory, or memory we asked for on its behalf).
pub(crate) const UNKNOWN: usize = 0;
/// Shaders cannot write it.
pub(crate) const GPU_RO: usize = 1;
/// Write-combined for the CPU, GPU-writable, not coherent ("garlic").
pub(crate) const WC: usize = 2;
/// CPU cached, GPU coherent ("onion").
pub(crate) const COHERENT: usize = 3;
/// CPU cached, GPU-writable, not coherent ("cached garlic", 0x2004).
pub(crate) const NONCOHERENT: usize = 4;
/// No GPU bits.
pub(crate) const CPU_ONLY: usize = 5;
/// GPU-writable and uncached on one side (`PAGE_GRAPHICS_NOCACHE`, or the
/// CPU's `PAGE_NOCACHE` without write-combining): written for the CPU to see.
pub(crate) const UNCACHED: usize = 6;
pub(crate) const COUNT: usize = 7;
pub(crate) const NAMES: [&str; COUNT] = ["unknown", "gpu-ro", "wc", "coherent", "noncoherent", "cpu-only", "uncached"];

/// The protection bits a commit cannot change: the CPU's cache mode is
/// fixed when the range is reserved (the console's `XMemVirtualAlloc`).
const CACHE_BITS: u32 = 0x200 | 0x400;

/// The class of a console protection.
pub(crate) fn of_protection(p: u32) -> usize {
    const RO: u32 = 0x1000 | 0x4000 | 0x8000;
    const RW: u32 = 0x2000 | 0x1_0000;
    if p & RW != 0 {
        if p & 0x4_0000 != 0 || p & 0x600 == 0x200 {
            UNCACHED
        } else if p & 0x2_0000 != 0 {
            COHERENT
        } else if p & 0x400 != 0 {
            WC
        } else {
            NONCOHERENT
        }
    } else if p & RO != 0 {
        GPU_RO
    } else {
        CPU_ONLY
    }
}

/// What the title asked: the protection of each range (`start -> (end,
/// protection)`, not overlapping), its reservations (`start -> end`), and
/// how many reservations of each (XMem memory type, length) it made, for
/// the learned blocks' keys.
struct Records {
    ranges: BTreeMap<u64, (u64, u32)>,
    reservations: BTreeMap<u64, u64>,
    counts: BTreeMap<(u8, u64), u32>,
}

static RECORDS: RwLock<Records> =
    RwLock::new(Records { ranges: BTreeMap::new(), reservations: BTreeMap::new(), counts: BTreeMap::new() });

/// Raised by every change of [`RECORDS`]: a copy's cached class
/// (`Shadow::unified_classes`) is good while it is the same.
static GENERATION: AtomicU64 = AtomicU64::new(1);

pub(crate) fn generation() -> u64 {
    GENERATION.load(Relaxed)
}

/// The title asked for `[at, at + len)` with `protect` (the console's flags,
/// GPU bits included). `reserve`: the call reserves the range (its cache
/// mode stands); otherwise it commits in a reservation, whose cache mode
/// stays. `fresh`: a reservation at an address of our choosing, numbered
/// among those of the same XMem memory type (`flags`' low byte) and length
/// for `VICTORY_UNIFIED_READ_BLOCKS`.
pub fn title_memory_protection(at: usize, len: usize, protect: u32, flags: u64, reserve: bool, fresh: bool) {
    if len == 0 {
        return;
    }
    let (a, b) = (at as u64, (at as u64).saturating_add(len as u64));
    let mut r = RECORDS.write().unwrap_or_else(|e| e.into_inner());
    let protect = if reserve {
        protect
    } else {
        match r.ranges.range(..=a).next_back().filter(|(_, (e, _))| *e > a) {
            Some((_, &(_, was))) => protect & !CACHE_BITS | was & CACHE_BITS,
            None => protect,
        }
    };
    cut(&mut r.ranges, a, b);
    r.ranges.insert(a, (b, protect));
    if reserve {
        let over: Vec<u64> = r.reservations.range(..b).filter(|(_, e)| **e > a).map(|(s, _)| *s).collect();
        for s in over {
            r.reservations.remove(&s);
        }
        r.reservations.insert(a, b);
    }
    let ordinal = fresh.then(|| {
        let n = r.counts.entry(((flags & 0xff) as u8, len as u64)).or_insert(0);
        *n += 1;
        *n - 1
    });
    drop(r);
    if let Some(ordinal) = ordinal {
        read_blocks_for(a, len as u64, (flags & 0xff) as u8, ordinal);
    }
    GENERATION.fetch_add(1, Relaxed);
}

/// The title released the reservation at `at` (`len` 0: all of it), or
/// gave back `[at, at + len)`: what was recorded there is forgotten
/// (unknown memory is copied back). A decommit keeps the record: the cache
/// mode stays with the reservation, and a commit there records again.
pub fn title_memory_protection_freed(at: usize, len: usize, release: bool) {
    if !release {
        return;
    }
    let a = at as u64;
    let mut r = RECORDS.write().unwrap_or_else(|e| e.into_inner());
    if r.ranges.is_empty() && r.reservations.is_empty() {
        return;
    }
    let b = if len != 0 {
        a.saturating_add(len as u64)
    } else if let Some(&end) = r.reservations.get(&a) {
        end
    } else {
        // (Part of a placeholder the title split: up to where its record ends.)
        r.ranges.range(..=a).next_back().filter(|(_, (e, _))| *e > a).map_or(a + 1, |(_, (e, _))| *e)
    };
    cut(&mut r.ranges, a, b);
    let gone: Vec<u64> = r.reservations.range(a..b).map(|(s, _)| *s).collect();
    for s in gone {
        r.reservations.remove(&s);
    }
    drop(r);
    if READ_ANY.load(Relaxed) {
        let mut blocks = READ_BLOCKS.write().unwrap_or_else(|e| e.into_inner());
        cut_spans(&mut blocks, a, b);
        READ_ANY.store(!blocks.is_empty(), Relaxed);
    }
    GENERATION.fetch_add(1, Relaxed);
}

/// Memory we asked for on the title's behalf with a protection of our own
/// (`XMemAllocDefault`'s 32-bit blocks): not the title's word, so unknown.
pub fn title_memory_protection_unknown(at: usize, len: usize) {
    if len == 0 {
        return;
    }
    let (a, b) = (at as u64, (at as u64).saturating_add(len as u64));
    let mut r = RECORDS.write().unwrap_or_else(|e| e.into_inner());
    cut(&mut r.ranges, a, b);
    drop(r);
    GENERATION.fetch_add(1, Relaxed);
}

/// Takes `[a, b)` out of the records, keeping the parts of ranges outside it.
fn cut(all: &mut BTreeMap<u64, (u64, u32)>, a: u64, b: u64) {
    let hit: Vec<(u64, u64, u32)> =
        all.range(..b).rev().take_while(|(_, (e, _))| *e > a).map(|(&s, &(e, p))| (s, e, p)).collect();
    for (s, e, p) in hit {
        all.remove(&s);
        if s < a {
            all.insert(s, (a, p));
        }
        if e > b {
            all.insert(b, (e, p));
        }
    }
}

/// [`cut`] for spans without a value.
fn cut_spans(all: &mut BTreeMap<u64, u64>, a: u64, b: u64) {
    let hit: Vec<(u64, u64)> = all.range(..b).rev().take_while(|(_, e)| **e > a).map(|(&s, &e)| (s, e)).collect();
    for (s, e) in hit {
        all.remove(&s);
        if s < a {
            all.insert(s, a);
        }
        if e > b {
            all.insert(b, e);
        }
    }
}

/// `[address, address + len)` cut where its class changes, in order; what no
/// record covers is [`UNKNOWN`].
pub(crate) fn pieces(address: u64, len: u64) -> Vec<(u64, u64, usize)> {
    let end = address.saturating_add(len);
    let all = RECORDS.read().unwrap_or_else(|e| e.into_inner());
    let mut out: Vec<(u64, u64, usize)> = Vec::new();
    let mut push = |a: u64, b: u64, c: usize| {
        if a >= b {
            return;
        }
        match out.last_mut() {
            Some(last) if last.2 == c && last.1 == a => last.1 = b,
            _ => out.push((a, b, c)),
        }
    };
    let mut at = address;
    let first = all.ranges.range(..=address).next_back().filter(|(_, (e, _))| *e > address).map(|(&s, _)| s);
    for (&s, &(e, p)) in all.ranges.range(first.unwrap_or(address)..end) {
        if s > at {
            push(at, s.min(end), UNKNOWN);
        }
        push(s.max(at), e.min(end), of_protection(p));
        at = e.max(at);
        if at >= end {
            break;
        }
    }
    if at < end {
        push(at, end, UNKNOWN);
    }
    out
}

/// `unified_back` now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Mode {
    /// `0`: every declared write copied back, as before.
    Off,
    /// `1`: #3838's measured set.
    Set,
    /// `ro`: only GPU read-only pieces left out.
    ReadOnly,
}

pub(crate) fn mode() -> Mode {
    mode_of(crate::perf::UNIFIED_BACK.now_text(), held_off())
}

/// [`mode`] of the switch's text, and whether ray-traced lighting holds it
/// off ([`held_off`]): then `0`, whatever the switch says.
pub(crate) fn mode_of(text: &str, held_off: bool) -> Mode {
    if held_off {
        return Mode::Off;
    }
    match text {
        "1" => Mode::Set,
        "ro" => Mode::ReadOnly,
        _ => Mode::Off,
    }
}

/// Whether ray-traced lighting is on: the structure builder runs and shaders
/// walk what it built (`VICTORY_BVH_BUILDER=1`, the launchers' `rt`), or the
/// card traces the host's structures (`hardware`: `VICTORY_HW_RT=1`,
/// [`crate::hwrt`]; with writes left on the card its lighting swapped between
/// two states every frame, trustno1-coder/VIctory-NVIDIA 9a427c14).
pub(crate) fn ray_traced_lighting(builder: Option<&std::ffi::OsStr>, hardware: bool) -> bool {
    hardware || builder.is_some_and(|v| v == "1")
}

/// `unified_back` is held at `0` for the whole run with ray-traced lighting
/// on ([`ray_traced_lighting`]: the title's builder or hardware ray tracing),
/// whatever the switch, the mod menu or the control port say: upstream
/// made #3838's set its default but not under hardware ray tracing, after
/// testers saw the ray-traced lighting blink with it (the first case seen of
/// the title reading memory the set leaves on the card). Read once.
pub(crate) fn held_off() -> bool {
    #[cfg(test)]
    if let Some(here) = HELD_OFF_HERE.get() {
        return here;
    }
    static HELD: OnceLock<bool> = OnceLock::new();
    *HELD.get_or_init(|| {
        // (First: with both set it makes `VICTORY_BVH_BUILDER` `0`.)
        let hardware = crate::hwrt::requested();
        let held = ray_traced_lighting(std::env::var_os("VICTORY_BVH_BUILDER").as_deref(), hardware);
        if held {
            let by = if hardware { "VICTORY_HW_RT=1" } else { "VICTORY_BVH_BUILDER=1" };
            tracing::info!("unified_back is held at 0 for this run: ray-traced lighting is on ({by})");
        }
        held
    })
}

#[cfg(test)]
thread_local! {
    /// Tests: [`held_off`] for this thread, whatever the variable says.
    pub(crate) static HELD_OFF_HERE: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// The classes `1` copies back (`VICTORY_UNIFIED_BACK_CLASSES`, a comma list
/// of [`NAMES`]; #3838's measured `wc,coherent,cpu-only,unknown` if not
/// given). [`UNCACHED`] always.
pub(crate) fn kept() -> &'static [bool; COUNT] {
    static KEPT: OnceLock<[bool; COUNT]> = OnceLock::new();
    KEPT.get_or_init(|| {
        let v = std::env::var("VICTORY_UNIFIED_BACK_CLASSES").ok().filter(|v| !v.trim().is_empty());
        let k = parse_kept(v.as_deref().unwrap_or("wc,coherent,cpu-only,unknown"));
        tracing::info!(
            kept = NAMES.iter().zip(k).filter(|(_, k)| *k).map(|(n, _)| *n).collect::<Vec<_>>().join(","),
            "unified_back=1 copies shader writes back in these memory classes"
        );
        k
    })
}

/// [`kept`] as `1` uses it now: with [`crate::perf::UNIFIED_NONCOHERENT`] 1,
/// cached non-coherent memory is copied back too.
pub(crate) fn kept_now() -> [bool; COUNT] {
    let mut keep = *kept();
    if crate::perf::UNIFIED_NONCOHERENT.on() {
        keep[NONCOHERENT] = true;
    }
    keep
}

/// [`kept`] of a comma list.
pub(crate) fn parse_kept(v: &str) -> [bool; COUNT] {
    let mut keep = [false; COUNT];
    if v.trim() == "all" {
        return [true; COUNT];
    }
    for name in v.split(',').map(str::trim).filter(|n| !n.is_empty()) {
        match NAMES.iter().position(|n| *n == name) {
            Some(i) => keep[i] = true,
            None => tracing::warn!(name, "VICTORY_UNIFIED_BACK_CLASSES: no such memory class"),
        }
    }
    keep[UNCACHED] = true;
    keep
}

/// The floor (`VICTORY_WC_NO_BACK_MIN_BYTES`, 1024 bytes if not given): the
/// write-combined pieces of copies this long or longer are left on the card
/// under `1`. #3838: what the title reads back from write-combined memory
/// (exposure) lies in copies of 64-256 bytes. `wc_no_back`'s own minimum
/// (`VICTORY_WC_NO_BACK_MIN_KB`) is not changed by it.
pub(crate) fn floor_bytes() -> u64 {
    static MIN: OnceLock<u64> = OnceLock::new();
    *MIN.get_or_init(|| {
        std::env::var("VICTORY_WC_NO_BACK_MIN_BYTES").ok().and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(1024)
    })
}

/// Copies shorter than this are looked at by `unified_alias=1`
/// (`VICTORY_UNIFIED_ALIAS_MAX`, bytes; 1 MiB if not given).
pub(crate) fn alias_max() -> u64 {
    static MAX: OnceLock<u64> = OnceLock::new();
    *MAX.get_or_init(|| {
        std::env::var("VICTORY_UNIFIED_ALIAS_MAX").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(1 << 20)
    })
}

/// What decides for a copy whether the floor takes its write-combined
/// pieces.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Facts {
    /// In the card's memory.
    pub card: bool,
    /// A window of title memory, not a title buffer's copy.
    pub window: bool,
    /// A window in card memory the CPU maps.
    pub mapped: bool,
    /// Its length.
    pub len: u64,
    /// All of it is write-combined memory.
    pub whole_wc: bool,
}

/// #3838's floor rule: whether `copy`'s write-combined pieces are left on
/// the card, by [`crate::perf::WC_PIECES`] (`pieces`: 2 any copy at least
/// `min` long; 1 copies in the card's memory; 0 those too, only when all of
/// the copy is write-combined; a mapped window, which the CPU would read
/// through the bus, always).
pub(crate) fn floor_takes(pieces: u8, copy: &Facts, min: u64) -> bool {
    let big = copy.len >= min;
    let bar = copy.mapped && !copy.window;
    match pieces {
        2 => big || bar,
        1 => copy.card && big || bar,
        _ => (copy.card && big || bar) && copy.whole_wc,
    }
}

/// Whether `mode` leaves a piece of `class` on the card (before the guards:
/// shared with another copy, seen read). `floor`: [`floor_takes`] of its copy.
pub(crate) fn leaves(mode: Mode, class: usize, keep: &[bool; COUNT], floor: bool) -> bool {
    match mode {
        Mode::Off => false,
        Mode::ReadOnly => class == GPU_RO,
        Mode::Set => class != UNCACHED && (!keep[class] || class == WC && floor),
    }
}

/// [`crate::perf::WC_PIECES`] now.
pub(crate) fn wc_pieces() -> u8 {
    crate::perf::WC_PIECES.now_text().parse().unwrap_or(2)
}

/// [`crate::perf::UNIFIED_ALIAS`] now: 0 off, 1 #3838's rule, 2 strict.
pub(crate) fn alias_rule() -> u8 {
    crate::perf::UNIFIED_ALIAS.now_text().parse().unwrap_or(1)
}

// ---- 64 KiB blocks the title was seen reading (`VICTORY_UNIFIED_READ_BLOCKS`).

/// Blocks the title read, by reservation key (memory type, length,
/// ordinal): the reader probe's `blocks read 1 <memtype> <len> <ordinal>
/// <blocks>` lines.
type ReadFile = HashMap<(u8, u64, u32), Vec<(u64, u64)>>;

/// Absolute spans of title memory the title was seen reading: start -> end.
static READ_BLOCKS: RwLock<BTreeMap<u64, u64>> = RwLock::new(BTreeMap::new());
static READ_ANY: AtomicBool = AtomicBool::new(false);
const BLOCK: u64 = 64 << 10;

victory_core::launch_var!("VICTORY_UNIFIED_READ_BLOCKS", "", "The file of blocks unified_back always copies back (unset: none)");

fn read_file() -> &'static ReadFile {
    static FILE: OnceLock<ReadFile> = OnceLock::new();
    FILE.get_or_init(|| {
        let Some(path) = std::env::var_os("VICTORY_UNIFIED_READ_BLOCKS").filter(|p| !p.is_empty()) else {
            return ReadFile::new();
        };
        match std::fs::read_to_string(&path) {
            Ok(text) => {
                let file = parse_read_blocks(&text);
                tracing::info!(
                    path = %std::path::Path::new(&path).display(),
                    allocations = file.len(),
                    blocks = file.values().flatten().map(|(a, b)| b - a).sum::<u64>(),
                    "unified_back: blocks the title was seen reading are copied back"
                );
                file
            }
            Err(error) => {
                tracing::warn!(%error, "VICTORY_UNIFIED_READ_BLOCKS: not read");
                ReadFile::new()
            }
        }
    })
}

/// The `blocks read` lines of an `attr_skip` learned file (source 1: an
/// `XMemVirtualAlloc` reservation); block numbers as `[first, end)`.
pub(crate) fn parse_read_blocks(text: &str) -> ReadFile {
    let num = |s: &str| -> Option<u64> {
        match s.strip_prefix("0x") {
            Some(hex) => u64::from_str_radix(hex, 16).ok(),
            None => s.parse().ok(),
        }
    };
    let mut out = ReadFile::new();
    for line in text.lines() {
        let f: Vec<&str> = line.split_whitespace().collect();
        let &["blocks", "read", source, memtype, len, ordinal, list] = f.as_slice() else {
            continue;
        };
        let (Some(1), Some(memtype), Some(len), Some(ordinal)) = (num(source), num(memtype), num(len), num(ordinal)) else {
            continue;
        };
        let mut spans = Vec::new();
        for part in list.split(',') {
            let (a, b) = match part.split_once('-') {
                Some((a, b)) => (num(a), num(b)),
                None => (num(part), num(part)),
            };
            if let (Some(a), Some(b)) = (a, b)
                && a <= b
            {
                spans.push((a, b + 1));
            }
        }
        out.entry((memtype as u8, len, ordinal as u32)).or_default().extend(spans);
    }
    out
}

/// A fresh reservation `[at, at + len)`: the blocks the file says the
/// title read in the reservation of the same key are noted.
fn read_blocks_for(at: u64, len: u64, memtype: u8, ordinal: u32) {
    let file = read_file();
    if file.is_empty() {
        return;
    }
    let Some(spans) = file.get(&(memtype, len, ordinal)) else {
        return;
    };
    let mut blocks = READ_BLOCKS.write().unwrap_or_else(|e| e.into_inner());
    for &(a, b) in spans {
        let (from, to) = (at.saturating_add(a * BLOCK), at.saturating_add(b * BLOCK).min(at + len));
        if from < to {
            cut_spans(&mut blocks, from, to);
            blocks.insert(from, to);
        }
    }
    READ_ANY.store(!blocks.is_empty(), Relaxed);
}

/// Whether the title was seen reading any of `[a, b)`.
pub(crate) fn title_read(a: u64, b: u64) -> bool {
    if !READ_ANY.load(Relaxed) {
        return false;
    }
    let blocks = READ_BLOCKS.read().unwrap_or_else(|e| e.into_inner());
    blocks.range(..b).next_back().is_some_and(|(_, e)| *e > a)
}

#[cfg(test)]
pub(crate) fn note_read_blocks(at: u64, end: u64) {
    READ_BLOCKS.write().unwrap().insert(at, end);
    READ_ANY.store(true, Relaxed);
}

// ---- What the frame line says.

/// Bytes of declared shader writes per class: [0] declared, [1] copied back,
/// [2] left on the card.
static BYTES: [[AtomicU64; COUNT]; 3] = [const { [const { AtomicU64::new(0) }; COUNT] }; 3];
/// [0] declared ranges looked at, [1] of those left whole (no snapshot, no
/// compare), [2] bytes copied back as another copy holds them, [3] as the
/// title was seen reading there, [4] runs of dwords the title changed in
/// card copies with writes left (sent alone with `unified_keep_stores` 1),
/// [5] bytes of copies in the PC's memory with writes left taken whole from
/// title memory, [6] runs and [7] bytes taken or sent whole to the card side
/// of card copies with writes left (over what shaders left there).
static LINE: [AtomicU64; 8] = [const { AtomicU64::new(0) }; 8];

/// The largest mesh-dispatch group count the title asked for in the last
/// second (`crate::host`'s "indirect mesh dispatches" line): a few hundred
/// here while the title's culling counts are right; tens of thousands when
/// a count was not reset.
static INDIRECT_LARGEST: AtomicU64 = AtomicU64::new(0);

pub(crate) fn indirect_largest(groups: u64) {
    INDIRECT_LARGEST.store(groups, Relaxed);
}

/// `bytes` of a card copy with writes left went to its card side whole
/// (a whole refresh, a landing's un-noted run, a resend).
pub(crate) fn card_whole_over_left(bytes: u64) {
    LINE[6].fetch_add(1, Relaxed);
    LINE[7].fetch_add(bytes, Relaxed);
}

pub(crate) fn declared(class: usize, bytes: u64, back: bool) {
    BYTES[0][class].fetch_add(bytes, Relaxed);
    BYTES[if back { 1 } else { 2 }][class].fetch_add(bytes, Relaxed);
}

pub(crate) fn range_looked(left_whole: bool) {
    LINE[0].fetch_add(1, Relaxed);
    if left_whole {
        LINE[1].fetch_add(1, Relaxed);
    }
}

pub(crate) fn guarded(by_alias: bool, bytes: u64) {
    LINE[if by_alias { 2 } else { 3 }].fetch_add(bytes, Relaxed);
}

pub(crate) fn title_changed(runs: usize) {
    LINE[4].fetch_add(runs as u64, Relaxed);
}

/// A copy in the PC's memory that holds shader writes left there took
/// `bytes` whole from title memory: where shaders wrote in them, title
/// memory's older bytes went over theirs.
pub(crate) fn refreshed_over_left(bytes: u64) {
    LINE[5].fetch_add(bytes, Relaxed);
}

/// The frame line, if the switch is on or something was counted.
pub(crate) fn line(frames: f64) -> Option<String> {
    let take = |k: usize| -> [f64; COUNT] { BYTES[k].each_ref().map(|c| c.swap(0, Relaxed) as f64 / frames.max(1.0) / 1e6) };
    let (declared, back, left) = (take(0), take(1), take(2));
    let l = LINE.each_ref().map(|n| n.swap(0, Relaxed) as f64 / frames.max(1.0));
    let m = mode();
    let indirect = INDIRECT_LARGEST.load(Relaxed);
    if m == Mode::Off && declared.iter().all(|&v| v == 0.0) && l.iter().all(|&v| v == 0.0) {
        return None;
    }
    let row = |v: &[f64; COUNT]| NAMES.iter().zip(v).map(|(n, v)| format!("{n} {v:.2}")).collect::<Vec<_>>().join(", ");
    Some(format!(
        "unified memory per frame (unified_back={}, unified_keep_stores={}, unified_noncoherent={}, wc_pieces={}, floor {} B, \
         unified_alias={} below {} B, read blocks {}; indirect mesh largest group count {}): \
         shader writes by memory class, MB: declared [{}]; copied back [{}]; left on the card [{}]; {:.0} of {:.0} declared \
         ranges left whole (no snapshot, no compare); copied back as another copy holds them {:.2} MB, as the title was seen \
         reading there {:.2} MB; {:.1} runs the title changed in card copies with writes left; {:.2} MB of PC-memory copies \
         with writes left taken whole from title memory; {:.1} runs, {:.0} KB sent whole to card copies with writes left",
        crate::perf::UNIFIED_BACK.now_text(),
        crate::perf::UNIFIED_KEEP_STORES.now_text(),
        crate::perf::UNIFIED_NONCOHERENT.now_text(),
        crate::perf::WC_PIECES.now_text(),
        floor_bytes(),
        crate::perf::UNIFIED_ALIAS.now_text(),
        alias_max(),
        if READ_ANY.load(Relaxed) { "on" } else { "none" },
        indirect,
        row(&declared),
        row(&back),
        row(&left),
        l[1],
        l[0],
        l[2] / 1e6,
        l[3] / 1e6,
        l[4],
        l[5] / 1e6,
        l[6],
        l[7] / 1e3,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The newest protection wins where it lies, ranges split where the class
    /// changes, a commit keeps its reservation's cache mode, and a release
    /// forgets the reservation whole.
    #[test]
    fn classes_follow_the_newest_protection_and_the_reservations_cache_mode() {
        let base = 0x7f10_0000_0000usize;
        title_memory_protection(base, 0x30000, 0x2404, 0x283, true, false);
        title_memory_protection(base + 0x10000, 0x10000, 0x22004, 0x283, false, false);
        let b = base as u64;
        assert_eq!(
            pieces(b - 0x1000, 0x32000),
            vec![
                (b - 0x1000, b, UNKNOWN),
                (b, b + 0x10000, WC),
                (b + 0x10000, b + 0x20000, COHERENT),
                (b + 0x20000, b + 0x30000, WC),
                (b + 0x30000, b + 0x31000, UNKNOWN),
            ]
        );
        // A commit asking for no write-combining in a write-combined
        // reservation: the console keeps the reservation's mode.
        let wc = base + 0x40000;
        title_memory_protection(wc, 0x20000, 0x2404, 0x283, true, false);
        title_memory_protection(wc, 0x10000, 0x2004, 0x283, false, false);
        assert_eq!(pieces(wc as u64, 0x20000), vec![(wc as u64, wc as u64 + 0x20000, WC)]);
        // A commit may change the GPU bits.
        title_memory_protection(wc, 0x10000, 0x1404, 0x283, false, false);
        assert_eq!(pieces(wc as u64, 0x10000), vec![(wc as u64, wc as u64 + 0x10000, GPU_RO)]);
        // A decommit keeps the record, a release forgets the reservation.
        title_memory_protection_freed(wc, 0x10000, false);
        assert_eq!(pieces(wc as u64, 0x1000)[0].2, GPU_RO);
        title_memory_protection_freed(wc, 0, true);
        assert_eq!(pieces(wc as u64, 0x20000), vec![(wc as u64, wc as u64 + 0x20000, UNKNOWN)]);
        title_memory_protection_freed(base, 0, true);
        assert_eq!(pieces(b, 0x100), vec![(b, b + 0x100, UNKNOWN)]);
        // Ours on the title's behalf: unknown.
        title_memory_protection(base, 0x10000, 0x4, 0x7, true, false);
        title_memory_protection_unknown(base, 0x10000);
        assert_eq!(pieces(b, 0x10000)[0].2, UNKNOWN);
    }

    /// The protections this title asks for (its 'title memory asked for as
    /// protection' lines) fall in the classes the console gives them.
    #[test]
    fn the_titles_protections_fall_in_the_kits_classes() {
        assert_eq!(of_protection(0x2404), WC, "garlic: its 1.3 GB and 1.8 GB pools");
        assert_eq!(of_protection(0x22004), COHERENT, "onion");
        assert_eq!(of_protection(0x2004), NONCOHERENT, "cached garlic, GPU read-write");
        assert_eq!(of_protection(0x1004), GPU_RO, "cached garlic, GPU read-only");
        assert_eq!(of_protection(0x1404), GPU_RO);
        assert_eq!(of_protection(0x4), CPU_ONLY, "the page pool's CPU view");
        assert_eq!(of_protection(0x801), CPU_ONLY, "no access either side");
        assert_eq!(of_protection(0x1), CPU_ONLY);
        assert_eq!(of_protection(0x42404), UNCACHED, "GPU-uncached: written for the CPU to see");
        assert_eq!(of_protection(0x62004), UNCACHED, "fence write-back memory");
        assert_eq!(of_protection(0x2204), UNCACHED, "CPU-uncached, GPU-writable");
        assert_eq!(of_protection(0x10404), WC, "a GPU-executable garlic buffer the GPU writes");
    }

    /// Each choice leaves only what it says: `0` nothing, `ro` GPU read-only
    /// pieces alone (the contract's case), `1` the classes outside its set
    /// and write-combined pieces the floor takes; uncached never.
    #[test]
    fn each_choice_leaves_only_its_classes() {
        let set = parse_kept("wc,coherent,cpu-only,unknown");
        for c in 0..COUNT {
            for floor in [false, true] {
                assert!(!leaves(Mode::Off, c, &set, floor));
                assert_eq!(leaves(Mode::ReadOnly, c, &set, floor), c == GPU_RO, "{}", NAMES[c]);
                let want = match c {
                    GPU_RO | NONCOHERENT => true,
                    WC => floor,
                    _ => false,
                };
                assert_eq!(leaves(Mode::Set, c, &set, floor), want, "{} floor {floor}", NAMES[c]);
            }
        }
        let none = parse_kept("");
        assert!(!leaves(Mode::Set, UNCACHED, &none, true), "uncached is always copied back");
        assert_eq!(parse_kept("all"), [true; COUNT]);
    }

    /// The floor by `wc_pieces`: 2 any copy at least the floor long, 1 copies
    /// in the card's memory, 0 only those all write-combined; a mapped
    /// window always.
    #[test]
    fn the_floor_takes_copies_by_wc_pieces() {
        let pc = Facts { len: 4096, ..Facts::default() };
        let card = Facts { card: true, ..pc };
        let card_wc = Facts { whole_wc: true, ..card };
        let small = Facts { len: 512, ..card_wc };
        let bar = Facts { mapped: true, len: 64, ..Facts::default() };
        for (copy, want) in [(pc, [false, false, true]), (card, [false, true, true]), (card_wc, [true, true, true]), (small, [false; 3])] {
            for p in 0..3u8 {
                assert_eq!(floor_takes(p, &copy, 1024), want[p as usize], "{copy:?} pieces {p}");
            }
        }
        assert!(!floor_takes(0, &bar, 1024), "a mapped window not all write-combined, pieces 0");
        assert!(floor_takes(1, &bar, 1024) && floor_takes(2, &bar, 1024));
        assert!(!floor_takes(2, &Facts { window: true, ..bar }, 1024));
    }

    /// The reader probe's learned file: block numbers of reservations by
    /// key, ranges and single blocks; other lines are passed over.
    #[test]
    fn learned_read_blocks_parse_by_reservation_key() {
        let text = "# comment\nread 1 0x83 0x4fd00000 0\nblocks written 1 0x83 0x4fd00000 0 0,5\n\
                    blocks read 1 0x83 0x4fd00000 0 6273-6274,17690\nblocks read 2 0x1 0x1000 0 3\n";
        let file = parse_read_blocks(text);
        assert_eq!(file.len(), 1, "an XMemAlloc key (source 2) is not a reservation");
        assert_eq!(file[&(0x83, 0x4fd0_0000, 0)], vec![(6273, 6275), (17690, 17691)]);
    }
}
