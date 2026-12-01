use super::*;

static CENSUS_TEST_LOCK: Mutex<()> = Mutex::new(());

struct CensusGuard {
    _lock: std::sync::MutexGuard<'static, ()>,
    prev: u8,
}

impl CensusGuard {
    fn new(mode: u8) -> Self {
        let lock = CENSUS_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        ask_once_end();
        ask_ahead_done();
        let _ = CENSUS.take();
        let prev = CENSUS_IN_TEST.replace(mode);
        Self { _lock: lock, prev }
    }
}

impl Drop for CensusGuard {
    fn drop(&mut self) {
        ask_once_end();
        ask_ahead_done();
        CENSUS_IN_TEST.set(self.prev);
        let _ = CENSUS.take();
    }
}

struct WatchedBuf {
    ptr: *mut u8,
    len: usize,
}

impl WatchedBuf {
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

impl Drop for WatchedBuf {
    fn drop(&mut self) {
        use windows_sys::Win32::System::Memory::{MEM_RELEASE, VirtualFree};
        census_clear_card_blocks(self.addr(), self.len);
        // SAFETY: releases our `VirtualAlloc` reservation.
        unsafe {
            VirtualFree(self.ptr.cast(), 0, MEM_RELEASE);
        }
    }
}

struct MemClassCleanup {
    base: usize,
}

impl Drop for MemClassCleanup {
    fn drop(&mut self) {
        crate::memclass::title_memory_protection_freed(self.base, 0, true);
    }
}

/// With `VICTORY_WATCH_CENSUS` off (the default), census hooks are no-ops:
/// no counters move, no card-owned bits are set, and no log line is produced.
#[test]
fn census_default_off_leaves_counters_and_card_bits_untouched() {
    let _guard = CensusGuard::new(1);
    assert!(!census_on());
    assert!(submit_scope().is_none());
    assert_eq!(CENSUS_SUBMIT_DEPTH.get(), 0);

    let buf = WatchedBuf::new(2);
    let base = buf.addr();
    census_note_card_write(base, PAGE);
    census_note_card_flagged(base, PAGE);
    ask_once(&[(base, base + PAGE), (base + PAGE, base + 2 * PAGE)]);
    ask_once_end();
    ask_ahead(&[(base, base + PAGE), (base + PAGE, base + 2 * PAGE)]);
    ask_ahead_done();
    assert!(writes(base, base + PAGE, false).is_some());

    assert!(census_line(1.0).is_none());
    assert_eq!(CENSUS.take(), CensusSnapshot::default());
    assert_eq!(CARD_DECLARED.count_set_relaxed(base / PAGE, base / PAGE + 2), 0);
    assert_eq!(CARD_FLAGGED.count_set_relaxed(base / PAGE, base / PAGE + 2), 0);
}

/// Attributes `GetWriteWatch` calls cleanly across `ask_once`, standalone
/// `ask_ahead`, submit-thread `writes`, worker-thread `writes`, and
/// `memclass` regions.
#[test]
fn census_attributes_ask_once_ask_ahead_submit_and_worker_writes() {
    let _guard = CensusGuard::new(2);
    assert!(census_on());

    let buf = WatchedBuf::new(3);
    let base = buf.addr();
    crate::memclass::title_memory_protection(base, 3 * PAGE, 0x2404, 0x283, true, false);
    crate::memclass::title_memory_protection(base + 2 * PAGE, PAGE, 0x22004, 0x283, false, false);
    let _mc_cleanup = MemClassCleanup { base };

    // 1. `ask_once` (submit thread): inner `ask_ahead` stays attributed to `AskOnce`.
    {
        let _sub = submit_scope().expect("census is on");
        ask_once(&[(base, base + PAGE), (base + PAGE, base + 2 * PAGE)]);
    }
    let snap_once = CENSUS.take();
    assert_eq!(snap_once.calls, 1, "coalesced ask_once call: {snap_once:?}");
    assert_eq!(snap_once.asked_bytes, (2 * PAGE) as u64);
    assert_eq!(snap_once.by_kind_calls[AskKind::AskOnce as usize], 1);
    assert_eq!(snap_once.by_kind_asked[AskKind::AskOnce as usize], (2 * PAGE) as u64);
    assert_eq!(snap_once.by_kind_calls[AskKind::AskAhead as usize], 0);
    assert_eq!(snap_once.by_kind_calls[AskKind::WritesSubmit as usize], 0);
    assert_eq!(snap_once.by_kind_calls[AskKind::WritesWorker as usize], 0);
    assert_eq!(snap_once.by_class_bytes[crate::memclass::WC], (2 * PAGE) as u64);
    ask_once_end();

    // 2. Standalone `ask_ahead` (front/flush refresh when no `ask_once` stands).
    {
        let _sub = submit_scope().expect("census is on");
        ask_ahead(&[(base, base + PAGE), (base + PAGE, base + 2 * PAGE)]);
    }
    let snap_ahead = CENSUS.take();
    assert_eq!(snap_ahead.calls, 1, "standalone ask_ahead call: {snap_ahead:?}");
    assert_eq!(snap_ahead.by_kind_calls[AskKind::AskAhead as usize], 1);
    assert_eq!(snap_ahead.by_kind_asked[AskKind::AskAhead as usize], (2 * PAGE) as u64);
    assert_eq!(snap_ahead.by_kind_calls[AskKind::AskOnce as usize], 0);
    assert_eq!(snap_ahead.by_kind_calls[AskKind::WritesSubmit as usize], 0);
    assert_eq!(snap_ahead.by_kind_calls[AskKind::WritesWorker as usize], 0);
    ask_ahead_done();

    // 3. Direct `writes` fallback: submit-thread scope vs spawned worker thread.
    {
        let _sub = submit_scope().expect("census is on");
        assert!(writes(base, base + PAGE, false).is_some());
    }
    let worker_addr = base + 2 * PAGE;
    std::thread::spawn(move || {
        CENSUS_IN_TEST.set(2);
        assert!(writes(worker_addr, worker_addr + PAGE, false).is_some());
        CENSUS_IN_TEST.set(0);
    })
    .join()
    .expect("worker thread joined");

    let snap_writes = CENSUS.take();
    assert_eq!(snap_writes.calls, 2, "submit + worker writes: {snap_writes:?}");
    assert_eq!(snap_writes.asked_bytes, (2 * PAGE) as u64);
    assert_eq!(snap_writes.dirty_bytes, 0);
    assert_eq!(snap_writes.by_kind_calls[AskKind::AskOnce as usize], 0);
    assert_eq!(snap_writes.by_kind_calls[AskKind::AskAhead as usize], 0);
    assert_eq!(snap_writes.by_kind_calls[AskKind::WritesSubmit as usize], 1);
    assert_eq!(snap_writes.by_kind_asked[AskKind::WritesSubmit as usize], PAGE as u64);
    assert_eq!(snap_writes.by_kind_calls[AskKind::WritesWorker as usize], 1);
    assert_eq!(snap_writes.by_kind_asked[AskKind::WritesWorker as usize], PAGE as u64);
    assert_eq!(snap_writes.by_class_bytes[crate::memclass::WC], PAGE as u64);
    assert_eq!(snap_writes.by_class_bytes[crate::memclass::COHERENT], PAGE as u64);

    let line = format_census_line(&snap_writes, 1.0);
    assert!(line.starts_with("watch_census:"), "{line}");
    assert!(line.contains("writes_submit=(1.0,"), "{line}");
    assert!(line.contains("writes_worker=(1.0,"), "{line}");
    assert!(line.contains("by_class_mib: gpu-ro=0.0 wc=0.1 coherent=0.1"), "{line}");
    assert!(line.contains("unchanged=100.00%"), "{line}");
}

/// Counterfactual card-owned skip: a card-marked 64 KiB block is counted as
/// skippable while clean; a CPU write returning dirty from `GetWriteWatch`
/// clears card ownership so subsequent asks no longer count it as skippable.
#[test]
fn census_card_owned_counterfactual_skip_and_dirty_clear() {
    let _guard = CensusGuard::new(2);
    assert!(census_on());

    let buf = WatchedBuf::new(2);
    let base = buf.addr();
    census_note_card_write(base, PAGE);
    census_note_card_flagged(base, PAGE);

    // Pass 1: clean ask over 2 blocks (block 0 card-owned, block 1 not).
    assert!(writes(base, base + 2 * PAGE, false).is_some());
    let snap1 = CENSUS.take();
    assert_eq!(snap1.calls, 1);
    assert_eq!(snap1.asked_bytes, (2 * PAGE) as u64);
    assert_eq!(snap1.dirty_bytes, 0);
    assert_eq!(snap1.card_decl_skip_blocks, 1);
    assert_eq!(snap1.card_decl_dirty_clears, 0);
    assert_eq!(snap1.card_flag_skip_blocks, 1);
    assert_eq!(snap1.card_flag_dirty_clears, 0);
    let line1 = format_census_line(&snap1, 1.0);
    assert!(line1.contains("decl=0.1 MiB (50.0%, clears=0.0, own_land=0.0)"), "{line1}");
    assert!(line1.contains("flag=0.1 MiB (50.0%, clears=0.0, own_land=0.0)"), "{line1}");

    // Pass 2: CPU writes into block 0 -> `GetWriteWatch` returns 1 dirty 4 KiB
    // page and clears card ownership for block 0.
    // SAFETY: `base` is a committed read-write allocation of 2 * PAGE bytes.
    unsafe { (base as *mut u8).write_volatile(0x5A) };
    assert!(writes(base, base + 2 * PAGE, false).is_some());
    let snap2 = CENSUS.take();
    assert_eq!(snap2.calls, 1);
    assert_eq!(snap2.asked_bytes, (2 * PAGE) as u64);
    assert_eq!(snap2.dirty_bytes, KERNEL_PAGE as u64);
    assert_eq!(snap2.card_decl_skip_blocks, 0);
    assert_eq!(snap2.card_decl_dirty_clears, 1);
    assert_eq!(snap2.card_flag_skip_blocks, 0);
    assert_eq!(snap2.card_flag_dirty_clears, 1);

    // Pass 3: clean ask again -> block 0 is no longer card-owned, so 0 skipped.
    assert!(writes(base, base + 2 * PAGE, false).is_some());
    let snap3 = CENSUS.take();
    assert_eq!(snap3.calls, 1);
    assert_eq!(snap3.dirty_bytes, 0);
    assert_eq!(snap3.card_decl_skip_blocks, 0);
    assert_eq!(snap3.card_decl_dirty_clears, 0);
    assert_eq!(snap3.card_flag_skip_blocks, 0);
    assert_eq!(snap3.card_flag_dirty_clears, 0);

    // Pass 4: explicit clear on range invalidation clears set bits cleanly.
    census_note_card_write(base, PAGE);
    assert_eq!(CARD_DECLARED.count_set_relaxed(base / PAGE, base / PAGE + 1), 1);
    census_clear_card_blocks(base, PAGE);
    assert_eq!(CARD_DECLARED.count_set_relaxed(base / PAGE, base / PAGE + 1), 0);
}

/// Our own copy-back (`watch::landing`) dirties Windows' write-watch bits
/// under `UNIFIED_BACK=0`. `watch_census` must NOT mistake those landings
/// for game CPU writes: card ownership stays set and `own_land` is counted,
/// whereas a subsequent non-landed CPU write still clears ownership.
#[test]
fn census_own_landing_keeps_card_owned_bits_and_counts_own_land() {
    let _guard = CensusGuard::new(2);
    assert!(census_on());

    let buf = WatchedBuf::new(2);
    let base = buf.addr();
    census_note_card_write(base, PAGE);
    census_note_card_flagged(base, PAGE);

    // Simulate our own copy-back landing into the first 4 KiB page of block 0.
    landing(base, KERNEL_PAGE);
    // SAFETY: `base` is a committed read-write allocation of 2 * PAGE bytes.
    unsafe { (base as *mut u8).write_volatile(0x33) };

    assert!(writes(base, base + 2 * PAGE, false).is_some());
    let snap1 = CENSUS.take();
    assert_eq!(snap1.calls, 1);
    assert_eq!(snap1.dirty_bytes, KERNEL_PAGE as u64);
    assert_eq!(snap1.card_decl_dirty_clears, 0, "own landing must not clear CARD_DECLARED");
    assert_eq!(snap1.card_flag_dirty_clears, 0, "own landing must not clear CARD_FLAGGED");
    assert_eq!(snap1.card_decl_own_land_blocks, 1);
    assert_eq!(snap1.card_flag_own_land_blocks, 1);
    assert_eq!(snap1.card_decl_skip_blocks, 1);
    assert_eq!(snap1.card_flag_skip_blocks, 1);
    assert_eq!(CARD_DECLARED.count_set_relaxed(base / PAGE, base / PAGE + 1), 1);
    assert_eq!(CARD_FLAGGED.count_set_relaxed(base / PAGE, base / PAGE + 1), 1);

    // Now simulate a genuine title CPU write into a DIFFERENT (non-landed) 4 KiB page of block 0.
    // SAFETY: `base + KERNEL_PAGE` is inside block 0 of our 2 * PAGE allocation.
    unsafe { ((base + KERNEL_PAGE) as *mut u8).write_volatile(0x77) };
    assert!(writes(base, base + 2 * PAGE, false).is_some());
    let snap2 = CENSUS.take();
    assert_eq!(snap2.calls, 1);
    assert_eq!(snap2.card_decl_dirty_clears, 1, "non-landed CPU write must clear CARD_DECLARED");
    assert_eq!(snap2.card_flag_dirty_clears, 1, "non-landed CPU write must clear CARD_FLAGGED");
    assert_eq!(snap2.card_decl_own_land_blocks, 0);
    assert_eq!(snap2.card_flag_own_land_blocks, 0);
    assert_eq!(snap2.card_decl_skip_blocks, 0);
    assert_eq!(snap2.card_flag_skip_blocks, 0);
    assert_eq!(CARD_DECLARED.count_set_relaxed(base / PAGE, base / PAGE + 1), 0);
    assert_eq!(CARD_FLAGGED.count_set_relaxed(base / PAGE, base / PAGE + 1), 0);
}
