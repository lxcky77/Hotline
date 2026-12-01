//! Long-lived small buffers placed in heaps of [`HEAP`] bytes, each heap made
//! resident and waited for once, instead of committed resources of their own
//! (all default off):
//!
//! - `VICTORY_CARD_BUFFER_HEAPS=1`: the card sides of title buffers' copies
//!   and the hashes of their pieces (the card's memory);
//! - `VICTORY_TITLE_BUFFER_HEAPS=1`: title buffers' copies in the PC's memory
//!   shared with the card (the CPU maps them);
//! - `VICTORY_BAR_BUFFER_HEAPS=1`: windows of title memory in card memory the
//!   CPU maps (`crate::shadow::bar_windows`, `VICTORY_WINDOWS_BAR_MB`).
//!
//! Why: every committed one is a `MakeResident` and a mapping wait of its own
//! (a round trip on a queue of ours), and the world's entry makes thousands
//! in a second or two.
//!
//! A heap's bytes are handed out from a list of free spans ([`LINE`] apart),
//! best fit, spans that touch joined again. A piece goes back to the list in
//! two steps:
//!
//! 1. its buffer is destroyed (the last release of our private data on it);
//! 2. every submission that was running or in line at that moment has
//!    finished, and `VICTORY_BURY_LAG` more (the ticket `crate::host::retire`
//!    waits for). Direct3D 12 does not hold a resource's memory for the card:
//!    without this a new buffer could be made over bytes the card still reads.
//!
//! No aliasing barrier is recorded for a piece used again: buffers have no
//! layout or compression state, and the work on the old buffer ended
//! submissions ago.
//!
//! The wait has a floor of two submissions even with `VICTORY_BURY_LAG=0`
//! ([`crate::host::heap_landed_ticket`]): a title buffer's copy is dropped
//! straight from its table, so a list recorded and not yet counted may still
//! name its address.
//!
//! The title kind's heaps are shared memory: each is counted once, whole, as
//! it is made (the budget's "made since the last look", and
//! `VICTORY_OTHER_COUNT`'s "title buffers" until the heap itself goes). A
//! buffer placed in one is not counted again. The other kinds' heaps are the
//! card's memory and are in neither count.
//!
//! A piece used before still holds the old buffer's bytes, while a committed
//! buffer starts as zeros, and the compare on the card takes every byte that
//! differs between a copy's two sides for a shader's write. So [`Placed`]
//! says when a piece is stale and the caller makes it good: a mapped one is
//! zeroed by the CPU (through the bus for a window's, outside every lock), a copy's card side is sent up whole from its CPU side
//! before anything reads it, and the hashes are made whole anyway.
//!
//! A heap with no buffer alive and no piece waiting goes after [`REST_MS`],
//! but for the newest of its kind, which stays as the spare ([`trim`]); when
//! shared memory is short every empty title heap goes at once
//! ([`trim_for_room`]). Heaps are released on the drop thread, never on the
//! submitting one. A heap with one live buffer stays whole; its free pieces
//! are used again first ([`totals`] says how full the heaps are).

use std::collections::VecDeque;
use std::ffi::c_void;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::*;
use windows::core::{GUID, HRESULT, IUnknown, Interface};

/// A heap's bytes.
const HEAP: u64 = 32 << 20;
/// Larger buffers are committed ones as before.
pub(crate) const MOST: u64 = 4 << 20;
/// Buffers are placed on this line.
const LINE: u64 = 64 << 10;
/// An empty heap that is not the newest goes this long after its last buffer
/// did.
const REST_MS: u64 = 2500;

victory_core::launch_var!("VICTORY_CARD_BUFFER_HEAPS", "0", "The card sides of title buffers' copies lie in shared heaps, not a committed resource each (1)");
victory_core::launch_var!("VICTORY_TITLE_BUFFER_HEAPS", "0", "Title buffers' copies in the PC's memory lie in shared heaps, not a committed resource each (1)");
victory_core::launch_var!("VICTORY_BAR_BUFFER_HEAPS", "0", "Windows of title memory in card memory the CPU maps (VICTORY_WINDOWS_BAR_MB) lie in shared heaps, not a committed resource each (1)");

/// Which memory a heap is.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Kind {
    /// The card's own (shaders write the buffers).
    Card = 0,
    /// The PC's, shared with the card, mapped by the CPU (write-back).
    Title = 1,
    /// The card's own, mapped by the CPU (`D3D12_HEAP_TYPE_GPU_UPLOAD`: a
    /// resizable BAR; the caller has asked that the device offers it).
    Bar = 2,
}

/// The kinds, as they are numbered.
const KINDS: [Kind; 3] = [Kind::Card, Kind::Title, Kind::Bar];
const SWITCH: [&str; 3] = ["VICTORY_CARD_BUFFER_HEAPS", "VICTORY_TITLE_BUFFER_HEAPS", "VICTORY_BAR_BUFFER_HEAPS"];
const WHAT: [&str; 3] = ["card", "title", "card-mapped"];

/// Whether `kind`'s switch is `1`, read once.
pub(crate) fn on(kind: Kind) -> bool {
    #[cfg(test)]
    if kind == Kind::Bar
        && let Some(on) = BAR_HERE.get()
    {
        return on;
    }
    static ON: [OnceLock<bool>; 3] = [const { OnceLock::new() }; 3];
    *ON[kind as usize].get_or_init(|| std::env::var(SWITCH[kind as usize]).is_ok_and(|v| v.trim() == "1"))
}

#[cfg(test)]
thread_local! {
    static BAR_HERE: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// Tests: this thread's `VICTORY_BAR_BUFFER_HEAPS`, or `None` for the
/// environment's.
#[cfg(test)]
pub(crate) fn set_bar_here(on: Option<bool>) {
    BAR_HERE.set(on);
}

/// Free bytes of one heap as spans `(offset, length)`, in order, no two
/// touching.
#[derive(Debug, Default, PartialEq)]
struct Free(Vec<(u64, u64)>);

impl Free {
    /// All of a new heap.
    fn all() -> Self {
        Free(vec![(0, HEAP)])
    }

    /// The smallest span that holds `size`, the lowest of those: its index
    /// and length.
    fn best(&self, size: u64) -> Option<(usize, u64)> {
        self.0.iter().enumerate().filter(|(_, s)| s.1 >= size).min_by_key(|(_, s)| (s.1, s.0)).map(|(i, s)| (i, s.1))
    }

    /// `size` bytes from the front of span `i`: their offset.
    fn cut(&mut self, i: usize, size: u64) -> u64 {
        let (offset, len) = self.0[i];
        if len == size {
            self.0.remove(i);
        } else {
            self.0[i] = (offset + size, len - size);
        }
        offset
    }

    /// `[offset, offset + size)` is free again: joined with what touches it.
    fn give(&mut self, offset: u64, size: u64) {
        let at = self.0.partition_point(|s| s.0 < offset);
        debug_assert!(at == 0 || self.0[at - 1].0 + self.0[at - 1].1 <= offset, "given back twice");
        debug_assert!(at == self.0.len() || offset + size <= self.0[at].0, "given back twice");
        let before = at > 0 && self.0[at - 1].0 + self.0[at - 1].1 == offset;
        let after = at < self.0.len() && offset + size == self.0[at].0;
        match (before, after) {
            (true, true) => {
                self.0[at - 1].1 += size + self.0[at].1;
                self.0.remove(at);
            }
            (true, false) => self.0[at - 1].1 += size,
            (false, true) => self.0[at] = (offset, size + self.0[at].1),
            (false, false) => self.0.insert(at, (offset, size)),
        }
    }

    fn bytes(&self) -> u64 {
        self.0.iter().map(|s| s.1).sum()
    }
}

struct Block<H> {
    heap: H,
    free: Free,
    /// The end of the highest piece ever handed out: below it lie bytes a
    /// buffer has had, above it the new heap's zeros.
    high: u64,
    /// Buffers alive, and their pieces' bytes.
    alive: u32,
    alive_bytes: u64,
    /// Pieces whose buffer went and that still wait for the card, and their
    /// bytes.
    waiting: u32,
    waiting_bytes: u64,
    /// When the last buffer in it went (or it was made), ms.
    emptied: u64,
}

impl<H> Block<H> {
    fn idle(&self) -> bool {
        self.alive == 0 && self.waiting == 0
    }
}

/// A piece whose buffer went, to be free once the card is done with
/// everything up to `ticket`.
#[derive(Clone, Copy)]
struct Waiting {
    ticket: u64,
    block: usize,
    offset: u64,
    size: u64,
}

/// A piece handed out.
#[derive(Debug, PartialEq)]
struct Piece<H> {
    block: usize,
    offset: u64,
    heap: H,
    /// Another buffer had (some of) these bytes: they are not zeros.
    stale: bool,
}

/// Which heaps are there, what is free in each and what lives in it. The
/// heaps themselves are `H`.
struct Heaps<H> {
    blocks: Vec<Option<Block<H>>>,
    waiting: VecDeque<Waiting>,
    /// The heap added last: kept even when empty.
    newest: Option<usize>,
    /// Since the start: pieces handed out that another buffer had had, and
    /// empty heaps let go.
    reused: u64,
    released: u64,
}

/// What [`Heaps`] holds now.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Totals {
    pub heaps: u64,
    /// The heaps' bytes.
    pub capacity: u64,
    /// Buffers alive and their pieces' bytes.
    pub buffers: u64,
    pub live: u64,
    /// Bytes on the free lists, and bytes still waiting for the card.
    pub free: u64,
    pub waiting: u64,
    /// Since the start.
    pub reused: u64,
    pub released: u64,
}

impl<H: Clone> Heaps<H> {
    const fn new() -> Self {
        Heaps { blocks: Vec::new(), waiting: VecDeque::new(), newest: None, reused: 0, released: 0 }
    }

    /// Frees the pieces whose wait is over: everything up to `landed` has
    /// finished. Pieces come in the order their buffers went; one that
    /// overtook another waits behind it.
    fn settle(&mut self, landed: u64) {
        while self.waiting.front().is_some_and(|w| w.ticket <= landed) {
            let Some(w) = self.waiting.pop_front() else { break };
            if let Some(block) = self.blocks.get_mut(w.block).and_then(Option::as_mut) {
                block.free.give(w.offset, w.size);
                block.waiting -= 1;
                block.waiting_bytes -= w.size;
            }
        }
    }

    /// `size` bytes (a multiple of [`LINE`]) of a heap there is, best fit.
    /// A heap with nothing in it is taken only when no other has the room, so
    /// that it can go.
    fn take(&mut self, size: u64, landed: u64) -> Option<Piece<H>> {
        self.settle(landed);
        let (block, span, _) = self
            .blocks
            .iter()
            .enumerate()
            .filter_map(|(i, b)| b.as_ref().and_then(|b| b.free.best(size).map(|(span, len)| ((i, span, len), b.idle()))))
            .min_by_key(|&((i, _, len), idle)| (idle, len, i))
            .map(|(found, _)| found)?;
        let b = self.blocks[block].as_mut()?;
        let offset = b.free.cut(span, size);
        let stale = offset < b.high;
        b.high = b.high.max(offset + size);
        b.alive += 1;
        b.alive_bytes += size;
        self.reused += u64::from(stale);
        Some(Piece { block, offset, heap: b.heap.clone(), stale })
    }

    /// Whether a heap there is has `size` bytes (a multiple of [`LINE`]) in
    /// one piece.
    fn has(&mut self, size: u64, landed: u64) -> bool {
        self.settle(landed);
        self.blocks.iter().flatten().any(|b| b.free.best(size).is_some())
    }

    /// A new heap.
    fn add(&mut self, heap: H, now: u64) {
        let block =
            Block { heap, free: Free::all(), high: 0, alive: 0, alive_bytes: 0, waiting: 0, waiting_bytes: 0, emptied: now };
        let at = match self.blocks.iter().position(Option::is_none) {
            Some(at) => {
                self.blocks[at] = Some(block);
                at
            }
            None => {
                self.blocks.push(Some(block));
                self.blocks.len() - 1
            }
        };
        self.newest = Some(at);
    }

    /// The buffer on the piece `[offset, offset + size)` of heap `at` went;
    /// the piece is free once everything up to `ticket` has finished.
    fn gone(&mut self, at: usize, offset: u64, size: u64, ticket: u64, now: u64) {
        let Some(block) = self.blocks.get_mut(at).and_then(Option::as_mut) else { return };
        block.alive = block.alive.saturating_sub(1);
        block.alive_bytes = block.alive_bytes.saturating_sub(size);
        block.waiting += 1;
        block.waiting_bytes += size;
        if block.alive == 0 {
            block.emptied = now;
        }
        self.waiting.push_back(Waiting { ticket, block: at, offset, size });
    }

    /// A piece [`Self::take`] gave that no buffer was made on: free at once.
    fn unused(&mut self, piece: &Piece<H>, size: u64, now: u64) {
        let Some(block) = self.blocks.get_mut(piece.block).and_then(Option::as_mut) else { return };
        block.alive = block.alive.saturating_sub(1);
        block.alive_bytes = block.alive_bytes.saturating_sub(size);
        block.free.give(piece.offset, size);
        if block.alive == 0 {
            block.emptied = now;
        }
    }

    /// The heaps that can go now: no buffer alive, no piece waiting, rested,
    /// and not the newest.
    fn trim(&mut self, now: u64, landed: u64) -> Vec<H> {
        self.settle(landed);
        let mut gone = Vec::new();
        for (at, slot) in self.blocks.iter_mut().enumerate() {
            if self.newest == Some(at) {
                continue;
            }
            if slot.as_ref().is_some_and(|b| b.idle() && now >= b.emptied + REST_MS)
                && let Some(block) = slot.take()
            {
                gone.push(block.heap);
            }
        }
        self.released += gone.len() as u64;
        gone
    }

    /// Every heap with nothing in it and nothing waiting, rested or not, the
    /// spare too: for memory needed now.
    fn trim_idle(&mut self, landed: u64) -> Vec<H> {
        self.settle(landed);
        let mut gone = Vec::new();
        for (at, slot) in self.blocks.iter_mut().enumerate() {
            if slot.as_ref().is_some_and(Block::idle)
                && let Some(block) = slot.take()
            {
                gone.push(block.heap);
                if self.newest == Some(at) {
                    self.newest = None;
                }
            }
        }
        self.released += gone.len() as u64;
        gone
    }

    fn totals(&self) -> Totals {
        let mut t = Totals { reused: self.reused, released: self.released, ..Totals::default() };
        for b in self.blocks.iter().flatten() {
            t.heaps += 1;
            t.capacity += HEAP;
            t.buffers += u64::from(b.alive);
            t.live += b.alive_bytes;
            t.free += b.free.bytes();
            t.waiting += b.waiting_bytes;
        }
        t
    }
}

static HEAPS: [Mutex<Heaps<ID3D12Heap>>; 3] = [const { Mutex::new(Heaps::new()) }; 3];

/// Since the start, by kind: buffers placed, heaps made.
static MADE: [[AtomicU64; 2]; 3] = [const { [const { AtomicU64::new(0) }; 2] }; 3];

fn lock(kind: Kind) -> std::sync::MutexGuard<'static, Heaps<ID3D12Heap>> {
    HEAPS[kind as usize].lock().unwrap_or_else(|e| e.into_inner())
}

/// A new heap of `kind` for buffers, resident and mapped.
///
/// Called with no lock of [`HEAPS`] held, and it must stay so: it waits for
/// the card and takes `kind`'s lock for its log line. (That lock is a leaf: a
/// buffer's release takes it from inside whatever table the caller holds, so
/// nothing may take another lock or release a resource or heap under it.)
fn heap(device: &ID3D12Device, kind: Kind) -> Option<ID3D12Heap> {
    let properties = match kind {
        Kind::Card => D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
        Kind::Title => D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_CUSTOM,
            CPUPageProperty: D3D12_CPU_PAGE_PROPERTY_WRITE_BACK,
            MemoryPoolPreference: D3D12_MEMORY_POOL_L0,
            ..Default::default()
        },
        Kind::Bar => D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_GPU_UPLOAD, ..Default::default() },
    };
    let desc = D3D12_HEAP_DESC {
        SizeInBytes: HEAP,
        Properties: properties,
        Alignment: 0,
        Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS | crate::host::not_resident(),
    };
    let mut made: Option<ID3D12Heap> = None;
    // SAFETY: plain creation.
    if let Err(e) = unsafe { device.CreateHeap(&desc, &mut made) } {
        // (For a window there is the PC's memory still: no reason for what
        // uploads there to hold back.)
        if kind != Kind::Bar {
            crate::residency::allocation_error(&e);
        }
        tracing::warn!(error = %e, kind = WHAT[kind as usize], "no heap of buffers");
        return None;
    }
    let made = made?;
    if let Err(e) = crate::host::resident(device, &made).and_then(|()| crate::host::mapped(device)) {
        tracing::warn!(error = %e, kind = WHAT[kind as usize], "a heap of buffers is not resident");
        return None;
    }
    if kind == Kind::Title {
        // Shared memory, whole and once: the buffers placed in it are not
        // counted again. A heap that goes unused takes its mark with it.
        crate::shared::made(HEAP);
        crate::othercount::made_heap(&made, crate::othercount::Class::TitleBuffers, HEAP);
    }
    let n = MADE[kind as usize][1].fetch_add(1, Ordering::Relaxed) + 1;
    if n.is_power_of_two() {
        let t = lock(kind).totals();
        tracing::info!(
            "{} buffers placed in heaps of {} MB ({}=1): {n} heaps made, {} buffers placed so far; before this one {} heaps alive with {} buffers, {} MB; {} pieces used again, {} empty heaps let go",
            WHAT[kind as usize],
            HEAP >> 20,
            SWITCH[kind as usize],
            MADE[kind as usize][0].load(Ordering::Relaxed),
            t.heaps,
            t.buffers,
            t.live >> 20,
            t.reused,
            t.released,
        );
    }
    Some(made)
}

/// A buffer placed in a heap.
pub(crate) struct Placed {
    pub resource: ID3D12Resource,
    /// Its bytes are not zeros: another buffer had them.
    pub stale: bool,
}

/// A buffer of `desc` (at most [`MOST`] bytes) in one of `kind`'s heaps;
/// `None`: the switch is off or it did not work, and the caller makes a
/// committed one.
///
/// # Safety
/// `desc` is a valid description of a buffer.
pub(crate) unsafe fn buffer(device: &ID3D12Device, kind: Kind, desc: &D3D12_RESOURCE_DESC) -> Option<Placed> {
    if !on(kind) || desc.Width > MOST {
        return None;
    }
    // SAFETY: as the caller's.
    unsafe { place(device, &HEAPS[kind as usize], kind, desc, crate::host::heap_landed_ticket, crate::host::next_flight_ticket) }
}

/// The bytes of memory a buffer of `size` bytes would add to what `kind`'s
/// heaps hold already: 0 where one has the room (unless another thread takes
/// it first), else a heap.
pub(crate) fn growth(kind: Kind, size: u64) -> u64 {
    let landed = crate::host::heap_landed_ticket();
    if lock(kind).has(size.max(1).next_multiple_of(LINE), landed) { 0 } else { HEAP }
}

/// [`buffer`] in `heaps`, whatever the switches; `landed` says up to which
/// ticket the card is done, `ticket` what a buffer destroyed now waits for.
///
/// # Safety
/// `desc` is a valid description of a buffer of at most [`MOST`] bytes.
unsafe fn place(
    device: &ID3D12Device,
    heaps: &'static Mutex<Heaps<ID3D12Heap>>,
    kind: Kind,
    desc: &D3D12_RESOURCE_DESC,
    landed: fn() -> u64,
    ticket: fn() -> u64,
) -> Option<Placed> {
    let lock = || heaps.lock().unwrap_or_else(|e| e.into_inner());
    let size = desc.Width.max(1).next_multiple_of(LINE);
    let piece = lock().take(size, landed());
    let piece = match piece {
        Some(piece) => piece,
        None => {
            // Made outside the lock (it waits for the card). Where room came
            // meanwhile (another thread's heap, a piece freed) that is used
            // and the new heap goes unused.
            let new = heap(device, kind)?;
            let mut heaps = lock();
            match heaps.take(size, landed()) {
                Some(piece) => piece,
                None => {
                    heaps.add(new, crate::host::now_ms());
                    heaps.take(size, landed())?
                }
            }
        }
    };
    let mut made: Option<ID3D12Resource> = None;
    // SAFETY: the caller's description; the piece is no one else's, and the
    // heap is held while a buffer of it is alive or a piece of it waits.
    let result = unsafe { device.CreatePlacedResource(&piece.heap, piece.offset, desc, D3D12_RESOURCE_STATE_COMMON, None, &mut made) };
    match (result, made) {
        (Ok(()), Some(made)) => {
            MADE[kind as usize][0].fetch_add(1, Ordering::Relaxed);
            tell_when_gone(&made, heaps, ticket, piece.block, piece.offset, size);
            Some(Placed { resource: made, stale: piece.stale })
        }
        (result, _) => {
            lock().unused(&piece, size, crate::host::now_ms());
            if let Err(e) = result {
                tracing::warn!(error = %e, size, kind = WHAT[kind as usize], "no buffer in a heap");
            }
            None
        }
    }
}

/// Lets go of the heaps nothing is alive in (the sweep, once a second).
pub(crate) fn trim() {
    for kind in KINDS {
        if on(kind) {
            // (A statement of its own: the lock is not held for the release.)
            let gone = lock(kind).trim(crate::host::now_ms(), crate::host::heap_landed_ticket());
            if !gone.is_empty() {
                crate::host::drop_later(gone);
            }
        }
    }
}

/// Shared memory is short: every empty title heap goes now. Their bytes.
pub(crate) fn trim_for_room() -> u64 {
    if !on(Kind::Title) {
        return 0;
    }
    let gone = lock(Kind::Title).trim_idle(crate::host::heap_landed_ticket());
    let bytes = gone.len() as u64 * HEAP;
    if !gone.is_empty() {
        crate::host::drop_later(gone);
    }
    bytes
}

/// `kind`'s heaps as they are (the audit's line). Frees what has waited long
/// enough first.
pub(crate) fn totals(kind: Kind) -> Totals {
    let landed = crate::host::heap_landed_ticket();
    let mut heaps = lock(kind);
    heaps.settle(landed);
    heaps.totals()
}

/// Our private data on a placed buffer: a COM object whose last release, as
/// the buffer goes, tells its heap.
#[repr(C)]
struct Gone {
    methods: &'static [*const (); 3],
    references: AtomicU32,
    heaps: &'static Mutex<Heaps<ID3D12Heap>>,
    ticket: fn() -> u64,
    block: usize,
    offset: u64,
    size: u64,
}

struct Methods([*const (); 3]);
// SAFETY: function addresses only.
unsafe impl Sync for Methods {}
static METHODS: Methods = Methods([query as *const (), add_ref as *const (), release as *const ()]);

unsafe extern "system" fn query(this: *mut c_void, iid: *const GUID, out: *mut *mut c_void) -> HRESULT {
    // SAFETY: COM's arguments.
    unsafe {
        if out.is_null() {
            return HRESULT(0x8000_4003_u32 as i32);
        }
        if iid.as_ref().is_some_and(|iid| *iid == IUnknown::IID) {
            add_ref(this);
            *out = this;
            return HRESULT(0);
        }
        *out = std::ptr::null_mut();
    }
    HRESULT(0x8000_4002_u32 as i32)
}

unsafe extern "system" fn add_ref(this: *mut c_void) -> u32 {
    // SAFETY: one of ours, alive while a reference to it is.
    unsafe { (*this.cast::<Gone>()).references.fetch_add(1, Ordering::Relaxed) + 1 }
}

unsafe extern "system" fn release(this: *mut c_void) -> u32 {
    // SAFETY: as above; the last reference frees the box it was made as.
    unsafe {
        let left = (*this.cast::<Gone>()).references.fetch_sub(1, Ordering::AcqRel) - 1;
        if left == 0 {
            let gone = Box::from_raw(this.cast::<Gone>());
            // Only put in line here: nothing is freed or released from inside
            // a release. (The ticket is two atomic loads.)
            let ticket = (gone.ticket)();
            let now = crate::host::now_ms();
            gone.heaps.lock().unwrap_or_else(|e| e.into_inner()).gone(gone.block, gone.offset, gone.size, ticket, now);
        }
        left
    }
}

fn tell_when_gone(
    buffer: &ID3D12Resource,
    heaps: &'static Mutex<Heaps<ID3D12Heap>>,
    ticket: fn() -> u64,
    block: usize,
    offset: u64,
    size: u64,
) {
    const KEY: GUID = GUID::from_u128(0x9a1c4f57_0e2b_4d7a_8c53_5b9e1f6a2d40);
    let made = Box::into_raw(Box::new(Gone { methods: &METHODS.0, references: AtomicU32::new(1), heaps, ticket, block, offset, size }));
    // SAFETY: a COM object of ours with one reference, which this takes and
    // drops at the end; the buffer takes its own.
    unsafe {
        let object = IUnknown::from_raw(made.cast());
        if buffer.SetPrivateDataInterface(&KEY, &object).is_err() {
            // Never told: the piece stays taken and the heap stays for good,
            // nothing is used again too soon.
            std::mem::forget(object);
        }
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod bar_tests {
    use super::*;

    const MB: u64 = 1 << 20;

    fn desc(width: u64) -> D3D12_RESOURCE_DESC {
        D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: width,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            ..Default::default()
        }
    }

    fn device() -> Option<&'static crate::host::Host> {
        let host = crate::host::host().filter(|h| h.mapped_card_memory());
        if host.is_none() {
            println!("SKIPPED: no card memory the CPU maps");
        }
        host
    }

    #[test]
    fn every_kind_has_its_own_switch_and_name() {
        for (i, kind) in KINDS.into_iter().enumerate() {
            assert_eq!(kind as usize, i);
        }
        assert_eq!(SWITCH[Kind::Bar as usize], "VICTORY_BAR_BUFFER_HEAPS");
        assert_eq!(WHAT[Kind::Bar as usize], "card-mapped");
        set_bar_here(Some(true));
        assert!(on(Kind::Bar));
        set_bar_here(Some(false));
        assert!(!on(Kind::Bar));
        set_bar_here(None);
    }

    /// Eight whole windows fill a heap, and go as they came: the growth asked
    /// for is a heap exactly when none has the room in one piece.
    #[test]
    fn whole_windows_fill_a_heap_and_the_growth_is_what_the_next_takes() {
        assert_eq!(HEAP % MOST, 0, "no bytes left over");
        let mut heaps: Heaps<u32> = Heaps::new();
        assert!(!heaps.has(LINE, u64::MAX), "no heap yet");
        heaps.add(1, 0);
        let pieces: Vec<_> = (0..HEAP / MOST)
            .map(|_| {
                assert!(heaps.has(MOST, 0));
                heaps.take(MOST, 0).expect("room")
            })
            .collect();
        assert!(!heaps.has(LINE, 0));
        // A buffer that went is room only once the card is done with it.
        heaps.gone(pieces[2].block, pieces[2].offset, MOST, 10, 0);
        assert!(!heaps.has(MOST, 9) && heaps.has(MOST, 10));
        assert!(!heaps.has(MOST + LINE, 10), "in one piece");
        // Its neighbour joins it.
        heaps.gone(pieces[3].block, pieces[3].offset, MOST, 11, 0);
        assert!(heaps.has(2 * MOST, 11) && !heaps.has(2 * MOST + LINE, 11));
        let t = heaps.totals();
        assert_eq!((t.heaps, t.buffers, t.live, t.free, t.waiting), (1, 6, 6 * MOST, 2 * MOST, 0));
        // Asking takes nothing.
        assert_eq!(heaps.take(2 * MOST, 11).map(|p| (p.offset, p.stale)), Some((2 * MOST, true)));
    }

    /// Off, nothing is placed and nothing is made, as before there was the
    /// kind.
    #[test]
    fn off_no_buffer_is_placed() {
        let Some(host) = device() else { return };
        set_bar_here(Some(false));
        // SAFETY: a buffer's description.
        assert!(unsafe { buffer(&host.device, Kind::Bar, &desc(MB)) }.is_none());
        set_bar_here(Some(true));
        // SAFETY: as above.
        assert!(unsafe { buffer(&host.device, Kind::Bar, &desc(MOST + 1)) }.is_none(), "larger ones are committed");
        set_bar_here(None);
    }

    /// Real buffers in card memory the CPU maps: placed, mapped, zeros, used
    /// again stale once the ticket has landed, joined, and the empty heaps let
    /// go.
    #[test]
    fn card_mapped_buffers_are_placed_used_again_and_let_go() {
        static HEAPS: Mutex<Heaps<ID3D12Heap>> = Mutex::new(Heaps::new());
        static LANDED: AtomicU64 = AtomicU64::new(0);
        let Some(host) = device() else { return };
        let totals = || HEAPS.lock().unwrap_or_else(|e| e.into_inner()).totals();
        let make = |size: u64| {
            // SAFETY: a buffer's description.
            unsafe { place(&host.device, &HEAPS, Kind::Bar, &desc(size), || LANDED.load(Ordering::SeqCst), || 5) }.expect("placed")
        };
        let map = |b: &ID3D12Resource| {
            let mut data = std::ptr::null_mut();
            // SAFETY: a CPU-visible buffer, mapped while it lives.
            unsafe { b.Map(0, None, Some(&mut data)).expect("mapped") };
            data.cast::<u8>()
        };
        // SAFETY: live buffers.
        let address = |b: &ID3D12Resource| unsafe { b.GetGPUVirtualAddress() };
        let (a, b) = (make(MOST), make(MOST));
        assert!(!a.stale && !b.stale);
        assert_eq!(address(&b.resource) - address(&a.resource), MOST);
        let mut properties = D3D12_HEAP_PROPERTIES::default();
        // SAFETY: a live buffer and our structure.
        unsafe { a.resource.GetHeapProperties(Some(&mut properties), None).expect("a heap's") };
        assert_eq!(properties.Type, D3D12_HEAP_TYPE_GPU_UPLOAD);
        let data = map(&a.resource);
        // SAFETY: the mapping.
        unsafe {
            assert!((0..1024).all(|k| data.add(k * 4096).read_volatile() == 0), "a new heap's zeros");
            std::ptr::write_bytes(data, 0xa5, MOST as usize);
        }
        let at = address(&a.resource);
        drop(a);
        assert_eq!((totals().buffers, totals().waiting), (1, MOST));
        // The card has not got there.
        let c = make(MOST);
        assert_ne!(address(&c.resource), at);
        LANDED.store(5, Ordering::SeqCst);
        let d = make(MOST);
        assert_eq!((address(&d.resource), d.stale), (at, true));
        let data = map(&d.resource);
        // SAFETY: the mapping.
        unsafe { assert_eq!(data.add(12_345).read_volatile(), 0xa5, "the old bytes: the caller zeroes them") };
        // Filled to a second heap, and all let go.
        let more: Vec<Placed> = (0..8).map(|_| make(MOST)).collect();
        let t = totals();
        assert_eq!((t.heaps, t.capacity, t.buffers, t.live, t.free), (2, 2 * HEAP, 11, 11 * MOST, 5 * MOST));
        drop((b, c, d, more));
        let mut heaps = HEAPS.lock().unwrap_or_else(|e| e.into_inner());
        heaps.settle(5);
        assert!(heaps.blocks.iter().flatten().all(|b| b.free == Free::all()), "joined whole");
        let gone = heaps.trim(crate::host::now_ms() + REST_MS, 5);
        assert_eq!((gone.len(), heaps.totals().heaps), (1, 1), "all but the spare");
        let spare = heaps.trim_idle(5);
        let t = heaps.totals();
        assert_eq!((spare.len(), t.heaps, t.capacity, t.buffers, t.live, t.free, t.waiting), (1, 0, 0, 0, 0, 0, 0));
        drop(heaps);
        drop((gone, spare));
        // SAFETY: a plain query.
        assert!(unsafe { host.device.GetDeviceRemovedReason() }.is_ok());
    }
}
