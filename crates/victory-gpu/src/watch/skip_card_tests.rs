use super::*;
use std::sync::atomic::Ordering::SeqCst;

static SKIP_CARD_TEST_LOCK: Mutex<()> = Mutex::new(());

struct SkipCardGuard {
    _lock: std::sync::MutexGuard<'static, ()>,
    prev_skip: u8,
    prev_census: u8,
    prev_min: Option<usize>,
    prev_quiet: Option<u64>,
    prev_cooldown: Option<u64>,
}

impl SkipCardGuard {
    fn new(skip_mode: u8, census_mode: u8) -> Self {
        let lock = SKIP_CARD_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        ask_once_end();
        ask_ahead_done();
        card_drain_faults();
        let _ = SKIP_CARD.take();
        let _ = CENSUS.take();
        let prev_skip = SKIP_CARD_IN_TEST.replace(skip_mode);
        let prev_census = CENSUS_IN_TEST.replace(census_mode);
        let prev_min = SKIP_CARD_MIN_BLOCKS_IN_TEST.replace(None);
        let prev_quiet = SKIP_CARD_QUIET_FRAMES_IN_TEST.replace(None);
        let prev_cooldown = SKIP_CARD_COOLDOWN_IN_TEST.replace(None);
        Self {
            _lock: lock,
            prev_skip,
            prev_census,
            prev_min,
            prev_quiet,
            prev_cooldown,
        }
    }
}

impl Drop for SkipCardGuard {
    fn drop(&mut self) {
        ask_once_end();
        ask_ahead_done();
        card_drain_faults();
        SKIP_CARD_IN_TEST.set(self.prev_skip);
        CENSUS_IN_TEST.set(self.prev_census);
        SKIP_CARD_MIN_BLOCKS_IN_TEST.set(self.prev_min);
        SKIP_CARD_QUIET_FRAMES_IN_TEST.set(self.prev_quiet);
        SKIP_CARD_COOLDOWN_IN_TEST.set(self.prev_cooldown);
        let _ = SKIP_CARD.take();
        let _ = CENSUS.take();
    }
}

struct WatchedRegion {
    ptr: *mut u8,
    len: usize,
}

impl WatchedRegion {
    fn new(pages: usize) -> Self {
        use windows_sys::Win32::System::Memory::{
            MEM_COMMIT, MEM_RESERVE, PAGE_READWRITE, ResetWriteWatch, VirtualAlloc,
        };
        const MEM_WRITE_WATCH: u32 = 0x20_0000;
        let len = pages * PAGE;
        // SAFETY: fresh write-watched private allocation sized to `len`, touched and reset before use.
        let ptr = unsafe {
            let p = VirtualAlloc(std::ptr::null(), len, MEM_RESERVE | MEM_COMMIT | MEM_WRITE_WATCH, PAGE_READWRITE).cast::<u8>();
            assert!(!p.is_null(), "VirtualAlloc(MEM_WRITE_WATCH) failed");
            p.write_bytes(0, len);
            assert_eq!(ResetWriteWatch(p.cast(), len), 0, "ResetWriteWatch failed");
            p
        };
        Self { ptr, len }
    }

    fn addr(&self) -> usize {
        self.ptr as usize
    }
}

impl Drop for WatchedRegion {
    fn drop(&mut self) {
        use windows_sys::Win32::System::Memory::{MEM_RELEASE, PAGE_READWRITE, VirtualFree, VirtualProtect};
        card_memory_invalidated(self.addr(), self.len);
        census_clear_card_blocks(self.addr(), self.len);
        // SAFETY: restore RW on any test-modified pages before releasing.
        unsafe {
            let mut old = 0u32;
            let _ = VirtualProtect(self.ptr.cast(), self.len, PAGE_READWRITE, &mut old);
            VirtualFree(self.ptr.cast(), 0, MEM_RELEASE);
        }
    }
}

fn query_protect(addr: usize) -> u32 {
    use windows_sys::Win32::System::Memory::{MEMORY_BASIC_INFORMATION, VirtualQuery};
    // SAFETY: plain out struct.
    let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: valid out-pointer of matching size.
    let n = unsafe { VirtualQuery(addr as *const _, &mut info, size_of_val(&info)) };
    assert_ne!(n, 0, "VirtualQuery failed at {addr:#x}");
    info.Protect
}

/// Default-off invariance: when `VICTORY_WATCH_SKIP_CARD` is off, zero
/// blocks are guarded, zero `VirtualProtect` calls occur, and `census_line`
/// produces `None`.
#[test]
fn skip_card_default_off_zero_guards_zero_overhead() {
    use windows_sys::Win32::System::Memory::PAGE_READWRITE;
    let _guard = SkipCardGuard::new(1, 1);
    assert!(!skip_card_on());
    assert!(!card_flag_tracking_on());

    let region = WatchedRegion::new(22);
    let base = region.addr();
    census_note_card_flagged(base + PAGE, 20 * PAGE);
    ask_once(&[(base, base + PAGE), (base + PAGE, base + 21 * PAGE), (base + 21 * PAGE, base + 22 * PAGE)]);
    ask_once_end();
    assert!(writes(base + PAGE, base + 21 * PAGE, false).is_some());

    assert_eq!(CARD_GUARDED_N.load(SeqCst), 0);
    assert_eq!(CARD_ACTIVE_N.load(SeqCst), 0);
    assert_eq!(CARD_CANDIDATE.count_set_relaxed(base / PAGE, base / PAGE + 22), 0);
    for i in 0..22 {
        assert_eq!(query_protect(base + i * PAGE), PAGE_READWRITE, "block {i} must stay RW");
    }
    assert!(census_line(1.0).is_none());
    assert_eq!(SKIP_CARD.take(), SkipCardSnapshot::default());
}

/// 20 contiguous card-flagged 64 KiB blocks between 2 normal blocks:
/// - Pass 1 observes clean and arms the 20 middle blocks (`PAGE_READONLY`).
/// - Pass 2 (`ask_once`) punches the 20 middle blocks out of `GetWriteWatch`,
///   querying only the 2 outer normal blocks.
/// - `writes()` on the punched blocks answers clean from `j.ahead` and from
///   `CARD_GUARDED` (after `ask_once_end`) without re-calling `GetWriteWatch`.
/// - A short run (`< MIN_BLOCKS`) between normal blocks is NOT punched.
#[test]
fn skip_card_guard_and_subrange_punch_skips_middle_run() {
    use windows_sys::Win32::System::Memory::{PAGE_READONLY, PAGE_READWRITE};
    let _guard = SkipCardGuard::new(2, 2);
    assert!(skip_card_on());
    assert!(card_flag_tracking_on());

    let region = WatchedRegion::new(22);
    let base = region.addr();
    let b0 = base / PAGE;
    census_note_card_flagged(base + PAGE, 20 * PAGE);

    let ranges = [
        (base, base + PAGE),
        (base + PAGE, base + 21 * PAGE),
        (base + 21 * PAGE, base + 22 * PAGE),
    ];

    // Pass 1: initial clean ask arms the 20 middle blocks.
    ask_once(&ranges);
    let sc1 = SKIP_CARD.take();
    let _ = CENSUS.take();
    assert_eq!(sc1.arms, 20, "expected 20 middle blocks armed: {sc1:?}");
    assert_eq!(sc1.guarded_blocks, 20);
    assert_eq!(sc1.punched_blocks, 0);
    assert_eq!(query_protect(base), PAGE_READWRITE);
    for i in 1..21 {
        assert_eq!(query_protect(base + i * PAGE), PAGE_READONLY, "block {i} should be RO");
    }
    assert_eq!(query_protect(base + 21 * PAGE), PAGE_READWRITE);

    // Pass 2: `ask_once` punches the middle 20 blocks and asks Windows ONLY
    // for the 2 outer normal blocks (block 0 and block 21).
    ask_once(&ranges);
    let sc2 = SKIP_CARD.take();
    let cen2 = CENSUS.take();
    assert_eq!(sc2.punched_blocks, 20, "middle 20 blocks must be punched: {sc2:?}");
    assert_eq!(sc2.kernel_asked_bytes, (2 * PAGE) as u64);
    assert_eq!(cen2.calls, 2, "only the 2 outer normal blocks hit GetWriteWatch: {cen2:?}");
    assert_eq!(cen2.asked_bytes, (2 * PAGE) as u64);

    // While `ask_once` stands (`j.kept == true`), `writes()` on punched
    // blocks and across the whole coalesced span hits `j.ahead` with 0 syscalls.
    assert!(writes(base + 5 * PAGE, base + 12 * PAGE, false).is_some());
    assert!(writes(base, base + 22 * PAGE, false).is_some());
    let cen_standing = CENSUS.take();
    assert_eq!(cen_standing.calls, 0, "standing ask_once must cover punched blocks: {cen_standing:?}");

    // After `ask_once_end()`, `writes()` on guarded middle blocks STILL
    // answers clean from `CARD_GUARDED` with 0 `GetWriteWatch` calls.
    ask_once_end();
    let _ = SKIP_CARD.take();
    let _ = CENSUS.take();
    assert!(writes(base + 4 * PAGE, base + 9 * PAGE, false).is_some());
    let cen_after = CENSUS.take();
    let sc_after = SKIP_CARD.take();
    assert_eq!(cen_after.calls, 0, "CARD_GUARDED fast path must avoid GetWriteWatch: {cen_after:?}");
    assert_eq!(sc_after.punched_blocks, 5);

    // Short guarded run (< MIN_BLOCKS = 16) between 2 normal blocks must NOT
    // be punched out so syscalls are not multiplied.
    let short = WatchedRegion::new(12);
    let sbase = short.addr();
    census_note_card_flagged(sbase + PAGE, 10 * PAGE);
    let sranges = [
        (sbase, sbase + PAGE),
        (sbase + PAGE, sbase + 11 * PAGE),
        (sbase + 11 * PAGE, sbase + 12 * PAGE),
    ];
    ask_once(&sranges);
    let sc_s1 = SKIP_CARD.take();
    let _ = CENSUS.take();
    assert_eq!(sc_s1.arms, 10);
    ask_once(&sranges);
    let sc_s2 = SKIP_CARD.take();
    let cen_s2 = CENSUS.take();
    assert_eq!(sc_s2.punched_blocks, 0, "run of 10 < 16 must not be punched: {sc_s2:?}");
    assert_eq!(cen_s2.calls, 1, "single coalesced GetWriteWatch call: {cen_s2:?}");
    assert_eq!(cen_s2.asked_bytes, (12 * PAGE) as u64);
    assert!(CARD_GUARDED.all(b0 + 1, b0 + 21));
}

/// MANDATORY VEH WRITE-SAFETY TEST:
/// CPU write to a guarded + punched card-owned 64 KiB block triggers VEH ->
/// restores `PAGE_READWRITE`, clears guard, sets cooldown, preserves the
/// written byte, and reports that EXACT 4 KiB subpage as dirty to both
/// standing and subsequent `writes()` / `ask_once()` (0 dropped writes!).
#[test]
fn skip_card_veh_write_safety_exact_4k_page_zero_dropped_writes() {
    use windows_sys::Win32::System::Memory::{PAGE_READONLY, PAGE_READWRITE};
    let _guard = SkipCardGuard::new(2, 2);
    SKIP_CARD_COOLDOWN_IN_TEST.set(Some(8));

    let region = WatchedRegion::new(22);
    let base = region.addr();
    let b0 = base / PAGE;
    census_note_card_flagged(base + PAGE, 20 * PAGE);

    let ranges = [
        (base, base + PAGE),
        (base + PAGE, base + 21 * PAGE),
        (base + 21 * PAGE, base + 22 * PAGE),
    ];

    // Arm the 20 middle blocks, then run a punched `ask_once` that stands.
    ask_once(&ranges);
    ask_once(&ranges);
    let sc_setup = SKIP_CARD.take();
    assert_eq!(sc_setup.punched_blocks, 20);
    assert_eq!(CARD_GUARDED_N.load(SeqCst), 20);
    assert_eq!(query_protect(base + 5 * PAGE), PAGE_READONLY);
    assert_eq!(query_protect(base + 8 * PAGE), PAGE_READONLY);

    let (taken_before, _) = writes(base + 5 * PAGE, base + 9 * PAGE, false).expect("watched");

    // 1. CPU write to block 5, 4 KiB subpage 7, followed immediately by a write
    //    to sibling subpage 8 (no second VEH fault since the block is now RW),
    //    WHILE `ask_once` is standing.
    let addr_b5 = base + 5 * PAGE + 7 * KERNEL_PAGE + 123;
    let addr_b5_sib = base + 5 * PAGE + 8 * KERNEL_PAGE + 17;
    // SAFETY: committed write-watched page guarded by card-skip; VEH restores RW.
    unsafe { (addr_b5 as *mut u8).write_volatile(0xAB) };
    unsafe { (addr_b5_sib as *mut u8).write_volatile(0xEF) };
    // SAFETY: just written above.
    assert_eq!(unsafe { (addr_b5 as *const u8).read_volatile() }, 0xAB);
    assert_eq!(unsafe { (addr_b5_sib as *const u8).read_volatile() }, 0xEF);

    assert_eq!(query_protect(base + 5 * PAGE), PAGE_READWRITE, "VEH must restore PAGE_READWRITE");
    assert!(!CARD_GUARDED.any(b0 + 5, b0 + 6), "VEH must clear CARD_GUARDED");
    assert_eq!(CARD_GUARDED_N.load(SeqCst), 19);
    let sc_f1 = SKIP_CARD.take();
    assert_eq!(sc_f1.veh_faults, 1, "VEH fault must be counted: {sc_f1:?}");

    // Even while `ask_once` stands, `writes()` MUST see block 5 dirty and
    // `parts_written` MUST cover the full 64 KiB block (`WHOLE`) so the sibling
    // subpage 8 write after `card_restore_rw` is never missed.
    let (now1, list1) = writes(base + 5 * PAGE, base + 6 * PAGE, false).expect("watched");
    let dirty1: Vec<(usize, u64)> = list1.into_iter().filter(|&(_, w)| w > taken_before).collect();
    assert_eq!(dirty1, vec![(b0 + 5, now1)], "standing writes() must report VEH-faulted block dirty");
    assert_eq!(parts_written(&[(b0 + 5, taken_before)]), vec![WHOLE], "full 64 KiB block marked dirty on VEH fault");

    // 2. CPU write to block 8, 4 KiB subpage 11, then `ask_once_end()` +
    //    next `ask_once()` must report block 8 dirty (`WHOLE`) and keep
    //    blocks 5 and 8 unguarded during cooldown.
    let addr_b8 = base + 8 * PAGE + 11 * KERNEL_PAGE + 45;
    // SAFETY: committed write-watched page guarded by card-skip; VEH restores RW.
    unsafe { (addr_b8 as *mut u8).write_volatile(0xCD) };
    // SAFETY: just written above.
    assert_eq!(unsafe { (addr_b8 as *const u8).read_volatile() }, 0xCD);
    assert_eq!(query_protect(base + 8 * PAGE), PAGE_READWRITE);
    assert!(!CARD_GUARDED.any(b0 + 8, b0 + 9));

    ask_once_end();
    ask_once(&ranges);
    let (now2, list2) = writes(base + 8 * PAGE, base + 9 * PAGE, false).expect("watched");
    let dirty2: Vec<(usize, u64)> = list2.into_iter().filter(|&(_, w)| w > taken_before).collect();
    assert_eq!(dirty2.len(), 1);
    assert_eq!(dirty2[0].0, b0 + 8);
    assert!(dirty2[0].1 > taken_before && dirty2[0].1 <= now2);
    assert_eq!(parts_written(&[(b0 + 8, taken_before)]), vec![WHOLE], "block 8 marked WHOLE dirty");

    // Next clean `ask_once()` while still inside cooldown: blocks 5 and 8
    // must be skipped due to cooldown and stay RW.
    let _ = SKIP_CARD.take();
    ask_once(&ranges);
    let sc_cd = SKIP_CARD.take();
    assert!(sc_cd.cooldown_skips >= 2, "blocks 5 & 8 must stay in cooldown: {sc_cd:?}");
    assert_eq!(query_protect(base + 5 * PAGE), PAGE_READWRITE);
    assert_eq!(query_protect(base + 8 * PAGE), PAGE_READWRITE);

    // Advance past the 8-frame cooldown -> next clean `ask_once` re-arms both!
    for _ in 0..8 {
        crate::frame::test_advance();
    }
    ask_once(&ranges);
    let sc_rearm = SKIP_CARD.take();
    assert_eq!(sc_rearm.arms, 2, "blocks 5 & 8 should re-arm after cooldown: {sc_rearm:?}");
    assert_eq!(CARD_GUARDED_N.load(SeqCst), 20);
    assert_eq!(query_protect(base + 5 * PAGE), PAGE_READONLY);
    assert_eq!(query_protect(base + 8 * PAGE), PAGE_READONLY);
}

/// `watch::landing`, `watch::writing`, and `watch::kernel_writing` unarm
/// guarded blocks cleanly without faulting; `landing` enforces quiet-frame
/// hysteresis (`QUIET_FRAMES`) before re-arming, and `kernel_writing` blocks
/// re-arming until dropped.
#[test]
fn skip_card_landing_writing_and_kernel_writing_unguard_cleanly() {
    use windows_sys::Win32::System::Memory::{PAGE_READONLY, PAGE_READWRITE};
    let _guard = SkipCardGuard::new(2, 1);
    SKIP_CARD_QUIET_FRAMES_IN_TEST.set(Some(4));

    let region = WatchedRegion::new(6);
    let base = region.addr();
    let b0 = base / PAGE;
    census_note_card_flagged(base, 6 * PAGE);

    // Arm all 6 blocks.
    ask_once(&[(base, base + 6 * PAGE)]);
    let sc0 = SKIP_CARD.take();
    assert_eq!(sc0.arms, 6);
    assert_eq!(CARD_GUARDED_N.load(SeqCst), 6);

    // 1. `landing` on block 1 unarms cleanly -> CPU write causes 0 VEH faults.
    landing(base + PAGE, KERNEL_PAGE);
    assert_eq!(query_protect(base + PAGE), PAGE_READWRITE);
    assert!(!CARD_GUARDED.any(b0 + 1, b0 + 2));
    // SAFETY: block 1 was unarmed by `landing`.
    unsafe { ((base + PAGE) as *mut u8).write_volatile(0x11) };
    let sc_land = SKIP_CARD.take();
    assert_eq!(sc_land.unarms_writing, 1);
    assert_eq!(sc_land.veh_faults, 0, "landing must not trigger VEH");

    // Drain the landing's dirty write-watch bit on the same frame; block 1
    // must NOT re-arm while within `QUIET_FRAMES` (frames 0..3).
    ask_once(&[(base, base + 6 * PAGE)]);
    let _ = SKIP_CARD.take();
    for _ in 0..3 {
        crate::frame::test_advance();
        ask_once(&[(base, base + 6 * PAGE)]);
        let sc = SKIP_CARD.take();
        assert_eq!(sc.arms, 0, "block 1 must stay quiet-delayed before QUIET_FRAMES: {sc:?}");
        assert_eq!(query_protect(base + PAGE), PAGE_READWRITE);
    }
    // Frame +4: 4 frames elapsed since landing -> re-arms cleanly!
    crate::frame::test_advance();
    ask_once(&[(base, base + 6 * PAGE)]);
    let sc_re = SKIP_CARD.take();
    assert_eq!(sc_re.arms, 1, "block 1 should re-arm after QUIET_FRAMES: {sc_re:?}");
    assert_eq!(query_protect(base + PAGE), PAGE_READONLY);

    // 2. `writing` on block 2 unarms cleanly without faulting.
    writing(base + 2 * PAGE, PAGE);
    assert_eq!(query_protect(base + 2 * PAGE), PAGE_READWRITE);
    // SAFETY: block 2 was unarmed by `writing`.
    unsafe { ((base + 2 * PAGE) as *mut u8).write_volatile(0x22) };
    let sc_w = SKIP_CARD.take();
    assert_eq!(sc_w.unarms_writing, 1);
    assert_eq!(sc_w.veh_faults, 0, "writing must not trigger VEH");

    // 3. `kernel_writing` on block 3 unarms and suppresses re-arming until drop.
    let kw = kernel_writing(base + 3 * PAGE, PAGE);
    assert_eq!(query_protect(base + 3 * PAGE), PAGE_READWRITE);
    assert!(!CARD_GUARDED.any(b0 + 3, b0 + 4));
    ask_once(&[(base, base + 6 * PAGE)]);
    assert_eq!(query_protect(base + 3 * PAGE), PAGE_READWRITE, "must not re-arm while KernelWrite lives");
    drop(kw);
    ask_once(&[(base, base + 6 * PAGE)]);
    assert_eq!(query_protect(base + 3 * PAGE), PAGE_READONLY, "re-arms once KernelWrite drops");
}

/// `title_memory_remapped`, `title_memory_freed(at, len)`, and
/// `title_memory_freed(at, 0)` (whole allocation) clear card-skip guards
/// and restore `PAGE_READWRITE` cleanly.
#[test]
fn skip_card_freed_and_remapped_clear_guards_cleanly() {
    use windows_sys::Win32::System::Memory::{PAGE_READONLY, PAGE_READWRITE};
    let _guard = SkipCardGuard::new(2, 1);

    let region = WatchedRegion::new(4);
    let base = region.addr();
    let b0 = base / PAGE;
    census_note_card_flagged(base, 4 * PAGE);
    ask_once(&[(base, base + 4 * PAGE)]);
    assert_eq!(CARD_GUARDED_N.load(SeqCst), 4);

    // `title_memory_remapped` on first 2 blocks clears only those 2.
    title_memory_remapped(base, 2 * PAGE);
    assert_eq!(query_protect(base), PAGE_READWRITE);
    assert_eq!(query_protect(base + PAGE), PAGE_READWRITE);
    assert_eq!(query_protect(base + 2 * PAGE), PAGE_READONLY);
    assert_eq!(query_protect(base + 3 * PAGE), PAGE_READONLY);
    assert!(!CARD_GUARDED.any(b0, b0 + 2));
    assert!(CARD_GUARDED.all(b0 + 2, b0 + 4));
    assert_eq!(CARD_GUARDED_N.load(SeqCst), 2);

    // `title_memory_freed` with explicit length clears remaining 2.
    title_memory_freed(base + 2 * PAGE, 2 * PAGE);
    assert_eq!(query_protect(base + 2 * PAGE), PAGE_READWRITE);
    assert_eq!(query_protect(base + 3 * PAGE), PAGE_READWRITE);
    assert_eq!(CARD_GUARDED_N.load(SeqCst), 0);

    // Re-flag + re-arm all 4, then test whole-allocation `title_memory_freed(base, 0)`.
    census_note_card_flagged(base, 4 * PAGE);
    ask_once(&[(base, base + 4 * PAGE)]);
    assert_eq!(CARD_GUARDED_N.load(SeqCst), 4);
    title_memory_freed(base, 0);
    for i in 0..4 {
        assert_eq!(query_protect(base + i * PAGE), PAGE_READWRITE, "block {i} must be RW after free");
    }
    assert_eq!(CARD_GUARDED_N.load(SeqCst), 0);
    assert_eq!(CARD_ACTIVE_N.load(SeqCst), 0);
}

/// Blocks whose protection is not plain `PAGE_READWRITE` (executable,
/// `PAGE_NOACCESS`, `PAGE_READONLY`, `PAGE_GUARD`) are skipped, blacklisted,
/// and left completely untouched.
#[test]
fn skip_card_non_readwrite_pages_are_blacklisted_and_untouched() {
    use windows_sys::Win32::System::Memory::{
        PAGE_EXECUTE_READWRITE, PAGE_GUARD, PAGE_NOACCESS, PAGE_READONLY, PAGE_READWRITE, VirtualProtect,
    };
    let _guard = SkipCardGuard::new(2, 1);

    let region = WatchedRegion::new(4);
    let base = region.addr();
    let b0 = base / PAGE;
    let prots = [
        PAGE_EXECUTE_READWRITE,
        PAGE_NOACCESS,
        PAGE_READONLY,
        PAGE_READWRITE | PAGE_GUARD,
    ];
    for (i, &prot) in prots.iter().enumerate() {
        let mut old = 0u32;
        // SAFETY: fresh private allocation owned by this test.
        let ok = unsafe { VirtualProtect((base + i * PAGE) as *const _, PAGE, prot, &mut old) != 0 };
        assert!(ok, "VirtualProtect({prot:#x}) failed on block {i}");
    }

    census_note_card_flagged(base, 4 * PAGE);
    ask_once(&[(base, base + 4 * PAGE)]);
    let sc = SKIP_CARD.take();
    assert_eq!(sc.arms, 0, "no non-RW block may be armed: {sc:?}");
    assert_eq!(sc.bad_prot_skips, 4, "all 4 non-RW blocks must be skipped: {sc:?}");
    assert_eq!(CARD_GUARDED_N.load(SeqCst), 0);
    assert!(CARD_BLACKLIST.all(b0, b0 + 4), "all 4 non-RW blocks must be blacklisted");
    for (i, &prot) in prots.iter().enumerate() {
        assert_eq!(query_protect(base + i * PAGE), prot, "block {i} protection must remain untouched");
    }
}

/// Telemetry formatting via `census_line(frames)`:
/// - When only `VICTORY_WATCH_SKIP_CARD=1` is on, returns `watch_skip_card: ...`.
/// - When both `VICTORY_WATCH_CENSUS=1` and `VICTORY_WATCH_SKIP_CARD=1` are on,
///   returns `watch_census: ...` while logging and draining `watch_skip_card:`.
#[test]
fn skip_card_telemetry_line_alone_and_with_census() {
    {
        let _guard = SkipCardGuard::new(2, 1);
        let region = WatchedRegion::new(22);
        let base = region.addr();
        census_note_card_flagged(base + PAGE, 20 * PAGE);
        let ranges = [
            (base, base + PAGE),
            (base + PAGE, base + 21 * PAGE),
            (base + 21 * PAGE, base + 22 * PAGE),
        ];
        ask_once(&ranges);
        ask_once(&ranges);
        let line = census_line(2.0).expect("skip_card line");
        assert!(line.starts_with("watch_skip_card:"), "{line}");
        assert!(line.contains("guarded_mib="), "{line}");
        assert!(line.contains("punched_mib="), "{line}");
        assert!(line.contains("% of asked"), "{line}");
        assert!(line.contains("arms="), "{line}");
        assert!(line.contains("unarms_writing="), "{line}");
        assert!(line.contains("veh_faults="), "{line}");
        assert!(line.contains("cooldown_skips="), "{line}");
        assert!(line.contains("bad_prot_skips="), "{line}");
    }
    {
        let _guard = SkipCardGuard::new(2, 2);
        let region = WatchedRegion::new(2);
        let base = region.addr();
        assert!(writes(base, base + 2 * PAGE, false).is_some());
        let line = census_line(1.0).expect("census line");
        assert!(line.starts_with("watch_census:"), "{line}");
        // `SKIP_CARD` counters were drained when `watch_skip_card:` was logged.
        let after = SKIP_CARD.take();
        assert_eq!(after.kernel_asked_bytes, 0, "SKIP_CARD counters must drain with census_line: {after:?}");
    }
}

/// Multi-threaded concurrency stress test: concurrent CPU writer threads
/// fault on guarded+punched blocks (including multiple threads hitting
/// different 4 KiB subpages of the same 64 KiB block) while the submitting
/// thread runs `ask_once`, `writes`, and `landing` in parallel.
/// Verifies zero crashes, zero deadlocks, and zero dropped writes.
#[test]
fn skip_card_concurrent_veh_writes_and_asks_drop_zero_writes() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    let _guard = SkipCardGuard::new(2, 1);
    SKIP_CARD_MIN_BLOCKS_IN_TEST.set(Some(4));
    SKIP_CARD_QUIET_FRAMES_IN_TEST.set(Some(1));
    SKIP_CARD_COOLDOWN_IN_TEST.set(Some(1));

    const BLOCKS: usize = 20;
    let region = WatchedRegion::new(BLOCKS);
    let base = region.addr();
    let b0 = base / PAGE;
    census_note_card_flagged(base + PAGE, (BLOCKS - 2) * PAGE);
    ask_once(&[(base, base + BLOCKS * PAGE)]);
    assert_eq!(CARD_GUARDED_N.load(SeqCst), BLOCKS - 2);

    let stop = Arc::new(AtomicBool::new(false));
    let writes_done = Arc::new(AtomicU64::new(0));
    let mut threads = Vec::new();
    for tid in 0..4usize {
        let stop = Arc::clone(&stop);
        let writes_done = Arc::clone(&writes_done);
        threads.push(std::thread::spawn(move || {
            SKIP_CARD_IN_TEST.set(2);
            SKIP_CARD_COOLDOWN_IN_TEST.set(Some(1));
            let mut iter = 0u64;
            while !stop.load(Ordering::Relaxed) {
                // Target distinct 4 KiB subpages (`tid * 3`) across blocks `1..BLOCKS-1`,
                // deliberately colliding two threads on the same 64 KiB block.
                let blk = 1 + ((iter as usize + tid / 2) % (BLOCKS - 2));
                let subpage = (tid * 3 + (iter as usize % 3)) % PARTS;
                let addr = base + blk * PAGE + subpage * KERNEL_PAGE + tid * 8;
                let val = ((iter as u8) ^ (tid as u8)).wrapping_add(1);
                // SAFETY: committed write-watched region alive until after join.
                unsafe { (addr as *mut u8).write_volatile(val) };
                writes_done.fetch_add(1, Ordering::Relaxed);
                iter += 1;
                if iter % 32 == 0 {
                    std::thread::yield_now();
                }
            }
            SKIP_CARD_IN_TEST.set(0);
            SKIP_CARD_COOLDOWN_IN_TEST.set(None);
        }));
    }

    // Main thread concurrently runs `ask_once`, `writes`, `nothing_new`,
    // `landing`, and frame advances while writers fault into VEH.
    for round in 0..80usize {
        if round % 5 == 0 {
            crate::frame::test_advance();
        }
        if round % 7 == 0 {
            let land_blk = 1 + (round % (BLOCKS - 2));
            landing(base + land_blk * PAGE, KERNEL_PAGE);
        }
        ask_once(&[
            (base, base + PAGE),
            (base + PAGE, base + (BLOCKS - 1) * PAGE),
            (base + (BLOCKS - 1) * PAGE, base + BLOCKS * PAGE),
        ]);
        let _ = writes(base, base + BLOCKS * PAGE, false).expect("watched");
        let jr = journal_read();
        let _ = jr.nothing_new_min(base + PAGE, base + 5 * PAGE, 1);
        drop(jr);
        ask_once_end();
    }

    stop.store(true, Ordering::Relaxed);
    for t in threads {
        t.join().expect("writer thread finished cleanly");
    }
    assert!(writes_done.load(Ordering::Relaxed) > 0);

    // Final linearizability check after writers stop: re-arm all blocks,
    // write one byte per block from CPU, and assert EVERY single block is
    // reported dirty with exact subpage precision (0 dropped writes).
    crate::frame::test_advance();
    crate::frame::test_advance();
    ask_once(&[(base, base + BLOCKS * PAGE)]);
    ask_once(&[(base, base + BLOCKS * PAGE)]);
    let (baseline, _) = writes(base, base + BLOCKS * PAGE, false).expect("watched");

    for i in 1..(BLOCKS - 1) {
        let sub = i % PARTS;
        let addr = base + i * PAGE + sub * KERNEL_PAGE + 17;
        // SAFETY: committed write-watched region.
        unsafe { (addr as *mut u8).write_volatile(0xEE) };
    }
    ask_once_end();
    ask_once(&[(base, base + BLOCKS * PAGE)]);
    let (_, list) = writes(base, base + BLOCKS * PAGE, false).expect("watched");
    for i in 1..(BLOCKS - 1) {
        let page = b0 + i;
        let entry = list.iter().find(|&&(p, _)| p == page);
        assert!(
            entry.is_some_and(|&(_, w)| w > baseline),
            "block {i} write was dropped! baseline={baseline}, entry={entry:?}"
        );
        let sub = i % PARTS;
        let parts = parts_written(&[(page, baseline)])[0];
        assert_ne!(parts & (1u16 << sub), 0, "block {i} subpage {sub} missing in parts={parts:#x}");
    }
}

/// Lazy landing (`VICTORY_LAZY_LAND=1`) and card-skip (`VICTORY_WATCH_SKIP_CARD=1`)
/// target the same private write-watched title memory. Assigning a lazy slot
/// must unarm any overlapping card-skip guards immediately, `card_try_arm_block`
/// must refuse to re-arm blocks in a lazy slot, and subsequent CPU writes must
/// never be silently dropped.
#[test]
fn skip_card_excludes_and_invalidates_lazy_landing_slots() {
    let _guard = SkipCardGuard::new(2, 1);
    SKIP_CARD_MIN_BLOCKS_IN_TEST.set(Some(16));
    SKIP_CARD_QUIET_FRAMES_IN_TEST.set(Some(0));
    SKIP_CARD_COOLDOWN_IN_TEST.set(Some(10));
    const BLOCKS: usize = 16; // 1 MiB == crate::lazy::LEAST
    let buf = WatchedRegion::new(BLOCKS);
    let base = buf.addr();
    let len = BLOCKS * PAGE;
    let b0 = base / PAGE;

    // Arm all 16 card-flagged blocks first.
    census_note_card_flagged(base, len);
    ask_once(&[(base, base + len)]);
    ask_once_end();
    assert_eq!(CARD_GUARDED.count_set_relaxed(b0, b0 + BLOCKS), BLOCKS, "all 16 blocks armed before lazy slot");

    // Now assign a lazy landing slot over the exact same 1 MiB allocation.
    let mut cpu_side = vec![0u8; len];
    let copy_id = 0x5150_7777u64;
    crate::lazy::title_memory_private(base, len);
    crate::lazy::copy_made(copy_id, base, len);
    let slot = match crate::lazy::slot_for(copy_id, base, len, cpu_side.as_mut_ptr() as usize, true) {
        crate::lazy::Lazy::Slot(s) => s,
        other => panic!("expected lazy slot, got {other:?}"),
    };
    struct LazyCleanup {
        slot: usize,
        id: u64,
        base: usize,
        len: usize,
    }
    impl Drop for LazyCleanup {
        fn drop(&mut self) {
            crate::lazy::release(self.slot, self.id);
            crate::lazy::copy_gone(self.id, self.base);
            crate::lazy::freed(self.base, self.len);
        }
    }
    let _lazy_cleanup = LazyCleanup { slot, id: copy_id, base, len };

    // 1. `slot_for` must have unarmed all 16 overlapping card-skip guards.
    assert_eq!(
        CARD_GUARDED.count_set_relaxed(b0, b0 + BLOCKS),
        0,
        "lazy::slot_for must invalidate all overlapping card-skip guards"
    );
    assert!(crate::lazy::has_slot(base, PAGE));

    // 2. Re-flagging and asking must NOT re-arm any block covered by the lazy slot.
    census_note_card_flagged(base, len);
    ask_once(&[(base, base + len)]);
    ask_once_end();
    assert_eq!(
        CARD_GUARDED.count_set_relaxed(b0, b0 + BLOCKS),
        0,
        "card_try_arm_block must refuse blocks overlapping an active lazy slot"
    );

    // 3. A subsequent CPU write inside the lazy slot must be observed cleanly (0 dropped writes).
    let (baseline, _) = writes(base, base + len, false).expect("watched");
    // SAFETY: `base + 3 * PAGE + 2 * KERNEL_PAGE` is inside our 1 MiB committed allocation.
    unsafe { ((base + 3 * PAGE + 2 * KERNEL_PAGE) as *mut u8).write_volatile(0x9C) };
    ask_once(&[(base, base + len)]);
    let (_, list) = writes(base, base + len, false).expect("watched");
    let found = list.iter().find(|&&(p, _)| p == b0 + 3);
    assert!(
        found.is_some_and(|&(_, w)| w > baseline),
        "CPU write inside lazy slot must not be dropped: baseline={baseline}, found={found:?}"
    );
    let parts = parts_written(&[(b0 + 3, baseline)])[0];
    assert_ne!(parts & (1u16 << 2), 0, "subpage 2 must be reported dirty: {parts:#x}");
}

/// Calling `watch::writing` on an unarmed `CARD_CANDIDATE` block must still put
/// that block on cooldown so a concurrent or immediate `ask_once` cannot arm
/// `PAGE_READONLY` underneath a kernel write outside `kernel_writing`.
#[test]
fn skip_card_writing_applies_cooldown_to_unarmed_candidate_blocks() {
    let _guard = SkipCardGuard::new(2, 2);
    SKIP_CARD_COOLDOWN_IN_TEST.set(Some(8));

    let region = WatchedRegion::new(4);
    let base = region.addr();
    let b0 = base / PAGE;
    census_note_card_flagged(base, 4 * PAGE);
    assert_eq!(CARD_GUARDED_N.load(SeqCst), 0, "blocks start unarmed");

    // `writing` on block 1 before it has ever been armed must cooldown block 1.
    writing(base + PAGE, PAGE);

    ask_once(&[(base, base + 4 * PAGE)]);
    ask_once_end();
    assert!(CARD_GUARDED.any(b0, b0 + 1), "untouched block 0 armed");
    assert!(!CARD_GUARDED.any(b0 + 1, b0 + 2), "block 1 must stay unarmed during writing cooldown");
    assert!(CARD_GUARDED.any(b0 + 2, b0 + 3), "untouched block 2 armed");
    assert!(CARD_GUARDED.any(b0 + 3, b0 + 4), "untouched block 3 armed");
}
