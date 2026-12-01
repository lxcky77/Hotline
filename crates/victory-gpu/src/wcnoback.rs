//! `wc_no_back` (`VICTORY_WC_NO_BACK`, live, default 0): what shaders write
//! into the copy in the card's memory of a big title buffer that lies whole
//! in memory the title reserved write-combined (console protection 0x400)
//! stays on the card. It is not declared, so not hashed, compared, fetched or
//! landed in title memory: the card's copy holds the truth.
//!
//! After TaynanGT/Vice-Tay #462 (trustno1-coder/VIctory-NVIDIA 50c15a145 and
//! 2f81d0c85, `VICTORY_WC_NO_BACK`, `VICTORY_WC_NO_BACK_MIN_KB`).
//!
//! What the console does: one copy of each byte. A shader's write is in the
//! title's memory once the GPU's caches are written back; nothing copies it
//! anywhere. The CPU may read write-combined memory (uncached, slow, which
//! the platform documentation tells titles to avoid), and it then sees the
//! GPU's bytes. So this is not the console's contract: it holds only where
//! the title's CPU does not read (or rewrite) what shaders wrote there. What
//! keeps it to such memory:
//! - only copies of at least `VICTORY_WC_NO_BACK_MIN_KB` (1024): with every
//!   write-combined copy left on the card the tester's cutscenes went dark
//!   (small results the title reads back, such as exposure);
//! - only title buffers' copies in the card's memory, write-watched, not
//!   views of physical pages (which another address may show), not
//!   windows (4 MiB whatever the title's buffer is, and let go when idle),
//!   not lazy and not in place, and no other host copy over the memory when
//!   it starts;
//! - the copy then sends only the dwords the title changes
//!   (`Shadow::keep_stores`), so a title write into the buffer does not send
//!   the whole page back over what shaders wrote beside it;
//! - a later host copy or texture over the memory, or the memory freed or
//!   remapped, spoils the copy: from its next declared write it is copied
//!   back as before. What shaders wrote before that and do not write again
//!   stays on the card alone (counted).
//!
//! Not seen by anything here: the title's CPU reading those bytes. The
//! frame line counts what can be counted.
//!
//! While `unified_back` (`crate::memclass`) is not 0 it decides for every
//! declared shader write, and this switch is not looked at.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, OnceLock, RwLock, Weak};

use crate::shadow::Shadow;

/// Title memory reserved write-combined: start -> end.
static REGIONS: RwLock<BTreeMap<usize, usize>> = RwLock::new(BTreeMap::new());

/// The title reserved `[at, at + len)` write-combined (console protection
/// 0x400). The cache mode is fixed at reserve time on the console: a commit
/// later does not change it.
pub fn title_memory_write_combined(at: usize, len: usize) {
    if len != 0 {
        REGIONS.write().unwrap_or_else(|e| e.into_inner()).insert(at, at.saturating_add(len));
    }
}

/// The title released memory at `at` (`len` 0: the allocation there): the
/// write-combined regions in it are forgotten, and one that `at` lies inside
/// of is forgotten whole (its end is not known: fewer copies left on the card,
/// never more).
pub fn title_memory_write_combined_released(at: usize, len: usize) {
    let mut all = REGIONS.write().unwrap_or_else(|e| e.into_inner());
    if all.is_empty() {
        return;
    }
    let end = if len == 0 { at.saturating_add(1) } else { at.saturating_add(len) };
    let gone: Vec<usize> = all.range(..end).filter(|(_, to)| **to > at).map(|(from, _)| *from).collect();
    for from in gone {
        all.remove(&from);
    }
}

/// Whether all of `[start, end)` lies in one write-combined region.
pub(crate) fn write_combined(start: usize, end: usize) -> bool {
    let all = REGIONS.read().unwrap_or_else(|e| e.into_inner());
    all.range(..=start).next_back().is_some_and(|(_, to)| end <= *to)
}

/// The smallest copy left on the card, in bytes (`VICTORY_WC_NO_BACK_MIN_KB`,
/// 1024 unset).
pub(crate) fn min_bytes() -> u64 {
    static MIN: OnceLock<u64> = OnceLock::new();
    *MIN.get_or_init(|| {
        std::env::var("VICTORY_WC_NO_BACK_MIN_KB").ok().and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(1024) << 10
    })
}

/// Whether the switch is on now with our own (stricter) rule: `1`, or the
/// `alt` half that is on. (`2`, upstream's rule, is [`upstream`].) Never with
/// ray-traced lighting ([`rt_requested`]).
pub(crate) fn on() -> bool {
    crate::perf::WC_NO_BACK.now() == 1 && !rt_requested()
}

/// Test only: pretend the launch gave `VICTORY_WC_NO_BACK=2`.
#[cfg(test)]
pub(crate) static TEST_UPSTREAM: AtomicBool = AtomicBool::new(false);
/// Test only: pretend ray-traced lighting was asked for.
#[cfg(test)]
pub(crate) static TEST_RT: AtomicBool = AtomicBool::new(false);

/// Whether the launch gave `VICTORY_WC_NO_BACK=2` (read once, as upstream
/// reads its switch: it cannot be turned on while the title runs).
pub(crate) fn upstream_launched() -> bool {
    #[cfg(test)]
    if TEST_UPSTREAM.load(Relaxed) {
        return true;
    }
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("VICTORY_WC_NO_BACK").is_ok_and(|v| v.trim() == "2"))
}

/// Whether ray-traced lighting is on, by hardware ray tracing
/// (`VICTORY_HW_RT=1`) or the title's builder (`VICTORY_BVH_BUILDER=1`):
/// every shader write is copied back then, under either rule, as
/// [`crate::memclass::held_off`] holds it for `unified_back`. Asked only with
/// the switch on; said once.
fn rt_requested() -> bool {
    #[cfg(test)]
    if TEST_RT.load(Relaxed) {
        return true;
    }
    let held = crate::memclass::held_off();
    if held {
        static SAID: std::sync::Once = std::sync::Once::new();
        SAID.call_once(|| tracing::info!("wc_no_back does nothing in this run: ray-traced lighting is on"));
    }
    held
}

/// Whether upstream's rule (`VICTORY_WC_NO_BACK=2`) is in force: given at
/// launch, not turned off since (the menu may set `0`), no ray-traced
/// lighting. A copy it applies to is decided in `Shadow::wc_upstream_keeps`.
pub(crate) fn upstream() -> bool {
    upstream_launched() && crate::perf::WC_NO_BACK.now_text() == "2" && !rt_requested()
}

/// A copy's state (`Shadow::wc_state`).
pub(crate) const UNKNOWN: u8 = 0;
/// Not in write-combined memory, or not a kind this is for: as before.
pub(crate) const NOT_WC: u8 = 1;
/// Its shader writes stay on the card.
pub(crate) const CARD_ONLY: u8 = 2;
/// Was [`CARD_ONLY`]; copied back again since another copy, a texture or a
/// change of the memory met it.
pub(crate) const SPOILED: u8 = 3;
/// Write-combined, but shorter than [`min_bytes`]: as before.
pub(crate) const SMALL: u8 = 4;
/// Write-combined and long enough, but not left on the card
/// ([`Refused`]): as before.
pub(crate) const REFUSED: u8 = 5;

/// Why a write-combined copy long enough is copied back all the same.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Refused {
    /// A window, a copy in the PC's memory, in place or mapped.
    Kind = 0,
    /// Its memory is not write-watched (a refresh would send it whole).
    Unwatched = 1,
    /// Views of physical pages: another address may show the same bytes.
    Views = 2,
    /// Another host copy holds some of its memory, or it is lazy.
    Shared = 3,
}

/// Copies that left their writes on the card: start -> (end, copy's id,
/// the copy). Kept after the copy is gone (its bytes went with it) until
/// the memory is freed or a copy is made over it.
static SPANS: RwLock<BTreeMap<usize, (usize, u64, Weak<Shadow>)>> = RwLock::new(BTreeMap::new());

/// Whether [`SPANS`] holds any: one load where it does not.
static ANY: AtomicBool = AtomicBool::new(false);

/// Since the last line: declared ranges left on the card, their bytes;
/// declared ranges in write-combined copies below the minimum; in copies
/// refused; runs of dwords the title changed in copies left on the card.
static LINE: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];
const LEFT: usize = 0;
const LEFT_BYTES: usize = 1;
const BELOW_MIN: usize = 2;
const REFUSED_RANGES: usize = 3;
const TITLE_CHANGED: usize = 4;
/// Bytes of title memory sent up over a copy upstream's rule left on the card.
const UP_SENT: usize = 5;

/// Since the start: copies left on the card and their bytes; refused by
/// [`Refused`]; spoiled by a copy, a texture, the memory going.
static TOTAL: [AtomicU64; 15] = [const { AtomicU64::new(0) }; 15];
const COPIES: usize = 0;
const COPY_BYTES: usize = 1;
const REFUSED_BY: usize = 2;
const SPOILED_BY: usize = 6;
/// Upstream's rule (`2`): copies left on the card, their bytes, and of those
/// the ones our own rule would have refused, by [`Refused`].
const UP_COPIES: usize = 9;
const UP_BYTES: usize = 10;
const UP_STRICT_REFUSED: usize = 11;

/// Whether any copy left its writes on the card ([`SPANS`]).
pub(crate) fn any() -> bool {
    ANY.load(Relaxed)
}

/// `shadow` (its title memory `[start, end)`, its `id`) leaves its writes
/// on the card from now on.
pub(crate) fn card_only(shadow: &Arc<Shadow>, id: u64, start: usize, end: usize) {
    SPANS.write().unwrap_or_else(|e| e.into_inner()).insert(start, (end, id, Arc::downgrade(shadow)));
    ANY.store(true, Relaxed);
    TOTAL[COPIES].fetch_add(1, Relaxed);
    TOTAL[COPY_BYTES].fetch_add((end - start) as u64, Relaxed);
    tracing::info!(
        start = format_args!("{start:#x}"),
        len = end - start,
        "write-combined title memory: what shaders write in its card copy is not copied back (wc_no_back)"
    );
}

/// A write-combined copy at least as long as the minimum was refused.
pub(crate) fn refused(why: Refused) {
    TOTAL[REFUSED_BY + why as usize].fetch_add(1, Relaxed);
}

/// Upstream's rule left the copy of `bytes` on the card (first time seen);
/// `strict`: why our own rule would have refused it, if it would.
pub(crate) fn upstream_copy(bytes: u64, strict: Option<Refused>) {
    TOTAL[UP_COPIES].fetch_add(1, Relaxed);
    TOTAL[UP_BYTES].fetch_add(bytes, Relaxed);
    if let Some(why) = strict {
        TOTAL[UP_STRICT_REFUSED + why as usize].fetch_add(1, Relaxed);
    }
}

/// A refresh sent `bytes` of title memory up over a copy upstream's rule
/// leaves on the card (the title wrote them, or a first fill): over what
/// shaders wrote there, if the same pages. Reads by the title are not seen.
pub(crate) fn upstream_sent(bytes: u64) {
    LINE[UP_SENT].fetch_add(bytes, Relaxed);
}

/// A shader write of `bytes` was left on the card.
pub(crate) fn left(bytes: u64) {
    LINE[LEFT].fetch_add(1, Relaxed);
    LINE[LEFT_BYTES].fetch_add(bytes, Relaxed);
}

/// A shader write was declared, as before, in a copy in state `state`
/// ([`SMALL`] or [`REFUSED`]).
pub(crate) fn declared(state: u8) {
    match state {
        SMALL => LINE[BELOW_MIN].fetch_add(1, Relaxed),
        REFUSED => LINE[REFUSED_RANGES].fetch_add(1, Relaxed),
        _ => 0,
    };
}

/// A refresh of a copy left on the card sent `runs` runs of dwords the
/// title changed.
pub(crate) fn title_changed(runs: usize) {
    LINE[TITLE_CHANGED].fetch_add(runs as u64, Relaxed);
}

/// Spoils what [`SPANS`] holds over `[start, end)` but the copy `but`
/// (`why`: 0 a copy, 1 a texture, 2 the memory went), and forgets it: a
/// spoiled copy is copied back for good.
fn spoil(start: usize, end: usize, but: u64, why: usize) {
    if !any() || start >= end {
        return;
    }
    {
        let spans = SPANS.read().unwrap_or_else(|e| e.into_inner());
        if !spans.range(..end).any(|(_, (to, id, _))| *to > start && *id != but) {
            return;
        }
    }
    let mut spans = SPANS.write().unwrap_or_else(|e| e.into_inner());
    let met: Vec<usize> =
        spans.range(..end).filter(|(_, (to, id, _))| *to > start && *id != but).map(|(from, _)| *from).collect();
    for from in met {
        // (A copy over a span whose copy is gone reads what title memory
        // holds: not what the shaders wrote there last. Counted the same.)
        if let Some((_, _, copy)) = spans.remove(&from)
            && let Some(copy) = copy.upgrade()
        {
            copy.wc_spoil();
        }
        TOTAL[SPOILED_BY + why].fetch_add(1, Relaxed);
    }
    ANY.store(!spans.is_empty(), Relaxed);
}

/// A host copy `id` of `[start, start + len)` is being made.
pub(crate) fn copy_made(id: u64, start: usize, len: usize) {
    spoil(start, start.saturating_add(len), id, 0);
}

/// A texture reads `[at, at + len)` of title memory.
pub(crate) fn texture_reads(at: usize, len: usize) {
    spoil(at, at.saturating_add(len), 0, 1);
}

/// Title memory `[at, end)` is freed, decommitted or unmapped.
pub(crate) fn memory_gone(at: usize, end: usize) {
    spoil(at, end, 0, 2);
}

/// The frame line, if the switch is on or something was counted (logged
/// by `crate::host`, whose lines the launchers' log keeps).
pub(crate) fn line(frames: f64) -> Option<String> {
    let [left, bytes, below, refused, changed, sent] = LINE.each_ref().map(|n| n.swap(0, Relaxed));
    if !on() && !upstream() && left + below + refused + changed + sent == 0 {
        return None;
    }
    let t = TOTAL.each_ref().map(|n| n.load(Relaxed));
    let per = |n: u64| n as f64 / frames.max(1.0);
    let up = if upstream_launched() {
        format!(
            "; upstream's rule (2): {} copies left on the card ({} MB), of which our own rule would have refused {} kind / {} \
             unwatched / {} views / {} shared; {:.2} MB a frame of title memory sent up over them (what the title wrote, or a \
             first fill); the title's reads of them are not seen",
            t[UP_COPIES],
            t[UP_BYTES] >> 20,
            t[UP_STRICT_REFUSED],
            t[UP_STRICT_REFUSED + 1],
            t[UP_STRICT_REFUSED + 2],
            t[UP_STRICT_REFUSED + 3],
            per(sent) / 1e6,
        )
    } else {
        String::new()
    };
    Some(format!(
        "write-combined copies per frame (wc_no_back={}, VICTORY_WC_NO_BACK_MIN_KB={}): {:.1} ranges skipped, {:.1} MB not copied \
         back, {:.1} ranges below MIN_KB copied back, {:.1} ranges refused copied back, {:.1} runs the title changed in them; \
         since the start {} copies left on the card ({} MB), refused {} kind / {} unwatched / {} views / {} shared, \
         spoiled by {} copies / {} textures / {} memory changes{up}",
        crate::perf::WC_NO_BACK.now_text(),
        min_bytes() >> 10,
        per(left),
        per(bytes) / 1e6,
        per(below),
        per(refused),
        per(changed),
        t[COPIES],
        t[COPY_BYTES] >> 20,
        t[REFUSED_BY],
        t[REFUSED_BY + 1],
        t[REFUSED_BY + 2],
        t[REFUSED_BY + 3],
        t[SPOILED_BY],
        t[SPOILED_BY + 1],
        t[SPOILED_BY + 2],
    ))
}

#[cfg(test)]
pub(crate) fn forget_all_spans() {
    SPANS.write().unwrap_or_else(|e| e.into_inner()).clear();
    ANY.store(false, Relaxed);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A copy counts as write-combined only inside one region, and not after
    /// the region is released (whole, or by an address inside it).
    #[test]
    fn write_combined_regions_are_whole_and_go_on_release() {
        let base = 0x7e00_0000_0000usize;
        title_memory_write_combined(base, 0x100_0000);
        assert!(write_combined(base, base + 0x1000));
        assert!(write_combined(base + 0xff_f000, base + 0x100_0000));
        assert!(!write_combined(base + 0xff_f000, base + 0x100_1000), "past its end");
        assert!(!write_combined(base - 0x1000, base + 0x1000), "before its start");
        title_memory_write_combined_released(base, 0);
        assert!(!write_combined(base, base + 0x1000));
        title_memory_write_combined(base, 0x100_0000);
        title_memory_write_combined_released(base + 0x10_0000, 0x1000);
        assert!(!write_combined(base, base + 0x1000), "a release inside forgets it whole");
    }
}
