//! Host memory for the textures the title fills, and for their staging
//! buffers, cut from blocks made once.
//!
//! Each such texture had an allocation of its own and its staging buffer
//! another. On an RX 7900 XTX an allocation takes about 310 microseconds
//! whatever its size, on one thread (`texture::allocation_costs`), and a
//! texture cut from a block 6: the pass that makes the textures shaders
//! pick by index (`draw.rs` `heap_textures`) got through 350-500 of the
//! 24,000 queued when the world loads in each of its 250 ms turns, some
//! forty seconds of a world without its textures.
//! `VICTORY_TEXTURE_POOL=0` makes every one an allocation of its own again.
//!
//! A piece given back is used again only two seconds later (nothing the card
//! was told before that is still running: Windows resets a card that takes
//! that long over one submission), and by then no list names it (the owners' rule, as for allocations of their own): a
//! texture's piece comes back when the last reference to the host texture
//! goes (an object of ours the texture holds says so), a staging buffer's
//! when the last list that recorded its copy is reset.

use std::collections::{BTreeMap, VecDeque};
use std::ffi::c_void;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};

use windows::Win32::Graphics::Direct3D12::*;
use windows::core::{GUID, HRESULT, IUnknown, Interface};

/// Bytes of a block; pieces of more than half of one are not pooled (with
/// blocks made ahead, [`ahead`]: of more than one).
const BLOCK: u64 = 64 << 20;
/// Blocks with nothing in them that are kept.
const SPARE: usize = 2;
/// The same while the card has room ([`room`]): 4 GiB of them.
const SPARE_KEPT: usize = 64;
/// The same of blocks of staging buffers, which are the PC's memory: run
/// crash-1 held 5.2 GB of them.
const STAGING_KEPT: usize = 8;
/// How many are kept now.
static SPARES: AtomicUsize = AtomicUsize::new(SPARE);
static STAGING_SPARES: AtomicUsize = AtomicUsize::new(SPARE);

/// Sets how many empty blocks stay, by the card's memory (budget and use):
/// [`SPARE_KEPT`] below 85 % ([`crate::host::keep_freed`]), else [`SPARE`].
/// Asked once a second.
pub(crate) fn room(memory: Option<[u64; 4]>) {
    let pressure = crate::residency::pressured();
    let limit = spares(memory, crate::host::keep_freed() && !pressure);
    SPARES.store(limit, Ordering::Relaxed);
    let staging_limit = if crate::residency::critical_commit() {
        0
    } else if pressure || crate::perf::staging_trim() {
        1
    } else {
        limit
    };
    STAGING_SPARES.store(staging_limit, Ordering::Relaxed);
    let tick = now();
    // A full pool can become idle while another subsystem needs the VRAM.
    // A busy allocator observes the new limit on its next allocation or tick.
    // (The blocks let go of: dropped under the lock, as before; or after it
    // with `VICTORY_POOL_SWEEP_UNLOCK=1` or `sweep_aside`, `crate::host::sweep_spares`.)
    let unlock = crate::perf::sweep_aside() || pool_sweep_unlock();
    sweep_pool(&TEXTURES, tick, limit, unlock);
    sweep_pool(&STAGING, tick, staging_limit, unlock);
}

victory_core::launch_var!("VICTORY_POOL_SWEEP_UNLOCK", "0", "A pool's sweep drops its retired blocks after it lets go of the pool's lock, even with sweep_aside off (1)");

/// `VICTORY_POOL_SWEEP_UNLOCK=1` (off by default; `VICTORY_AB` can switch it):
/// lets go of a pool's allocator mutex before the sweep drops retired blocks
/// (after trustno1-coder/VIctory-NVIDIA#4393), even when `sweep_aside` is off.
/// Off: retired blocks are dropped under the lock, as before (unless
/// `sweep_aside` is on).
fn pool_sweep_unlock() -> bool {
    #[cfg(feature = "diagnostics")]
    if let Some(on) = crate::ab::pick("VICTORY_POOL_SWEEP_UNLOCK") {
        return on;
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| parse_pool_sweep_unlock(std::env::var("VICTORY_POOL_SWEEP_UNLOCK").ok().as_deref()))
}

fn parse_pool_sweep_unlock(value: Option<&str>) -> bool {
    value.is_some_and(|v| v.trim() == "1")
}

/// Reclaims empty blocks past `limit` under `try_lock()`, then releases the
/// allocator mutex before invoking `release` on the retired blocks.
fn reclaim_outside_lock<B: Clone>(
    pool: &Mutex<Pool<'_, B>>,
    tick: u64,
    limit: usize,
    release: impl FnOnce(Vec<Block<B>>),
) {
    let gone = match pool.try_lock() {
        Ok(mut pool) => pool.reclaim(tick, limit, true),
        Err(_) => return,
    };
    // D3D12 Release may enter the driver for milliseconds. The allocator
    // lock has gone, so other threads can allocate/return pieces meanwhile.
    release(gone);
}

fn sweep_pool<B: Clone + 'static>(pool: &Mutex<Pool<'_, B>>, tick: u64, limit: usize, unlock: bool) {
    if unlock {
        reclaim_outside_lock(pool, tick, limit, |gone| {
            crate::host::sweep_spares(crate::host::swept::BLOCKS, gone.len(), gone);
        });
    } else if let Ok(mut pool) = pool.try_lock() {
        let gone = pool.reclaim(tick, limit, true);
        crate::host::sweep_spares(crate::host::swept::BLOCKS, gone.len(), gone);
    }
}

fn spares(memory: Option<[u64; 4]>, keep: bool) -> usize {
    match memory {
        Some([budget, used, ..]) if keep && u128::from(used) * 100 < u128::from(budget) * 85 => SPARE_KEPT,
        _ => SPARE,
    }
}

/// Milliseconds until a piece given back is used again. (It was three
/// frames, a tenth of a second while the title shows a loading screen at 30
/// a second, with up to 18 submissions in the air.)
const REST: u64 = 2500;

fn now() -> u64 {
    crate::host::now_ms()
}

pub(crate) fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_TEXTURE_POOL").is_none_or(|v| v != "0"))
}

/// How many blocks of textures are made ahead, so that one has been there
/// for a while when its first piece is taken (`VICTORY_RIPE_BLOCKS`, 12;
/// 0: none, and new blocks are used at once, as before).
///
/// A page fault of lists already on the card, in a texture made the same
/// tenth of a second as the first piece of a block made for it, lost the
/// device in runs n08 and n11 (2026-11-25): the title gives a slot that
/// those lists read by index a new texture. Why the card does not have the
/// new block's addresses yet is not known (n11 waited for `MakeResident`;
/// `indirect::tests::new_blocks_under_readers` never loses it). A block that
/// every submission begun before its making has left behind ([`Ripe`]) has
/// no such lists: pieces are cut from those first.
fn ahead() -> usize {
    static AHEAD: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *AHEAD.get_or_init(|| std::env::var("VICTORY_RIPE_BLOCKS").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(12))
}

/// Submissions begun and finished ([`crate::host::submissions`]), and how
/// many blocks to make ahead (0: every block is ripe at once).
#[derive(Clone, Copy)]
struct Ripe {
    started: u64,
    finished: u64,
    ahead: usize,
    /// Pieces from the fullest ripe block with room ([`fullest`]).
    fullest: bool,
}

impl Ripe {
    const ALL: Ripe = Ripe { started: 0, finished: 0, ahead: 0, fullest: false };

    fn now() -> Ripe {
        let (started, finished) = crate::host::submissions();
        // Not more than are kept ([`room`]): they would go and be made again.
        Ripe { started, finished, ahead: ahead().min(SPARES.load(Ordering::Relaxed)), fullest: fullest() }
    }

    fn is<B>(self, block: &Block<B>) -> bool {
        self.ahead == 0 || block.made <= self.finished
    }
}

/// Pieces cut from blocks that were not ripe, for want of a ripe one.
static UNRIPE: AtomicU64 = AtomicU64::new(0);

/// `VICTORY_POOL_FULLEST=1` (off by default; `VICTORY_AB` can switch it): a
/// texture's piece comes from the ripe block with the fewest bytes free that
/// has room for it, instead of the first such block by number. What a
/// texture shows is the same either way (every piece is uploaded whole
/// before anything reads it); only where it lies changes. The sweep lets go
/// of textures all over the blocks, and a block goes back to the system only
/// once it is empty: run 20261127-022457 held 137 to 141 blocks (8.8 to 9.0
/// GB) for eleven minutes with 1.6 to 2.6 GB of them free, the card at 94 to
/// 100 % of its budget. Filling the fullest blocks first leaves the emptiest
/// to drain and go. Its gain is not measured yet, so it is off.
fn fullest() -> bool {
    #[cfg(feature = "diagnostics")]
    if let Some(on) = crate::ab::pick("VICTORY_POOL_FULLEST") {
        return on;
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("VICTORY_POOL_FULLEST").is_ok_and(|v| v.trim() == "1"))
}

/// The free ranges of a block: start and length, never two that touch; and
/// their bytes together.
struct Ranges(BTreeMap<u64, u64>, u64);

impl Ranges {
    fn new(size: u64) -> Ranges {
        Ranges(BTreeMap::from([(0, size)]), size)
    }

    /// The bytes of all free ranges.
    fn free(&self) -> u64 {
        self.1
    }

    /// The lowest place for `len` bytes at a multiple of `align`.
    fn take(&mut self, len: u64, align: u64) -> Option<u64> {
        let (start, size, at) = self.0.iter().find_map(|(&start, &size)| {
            let at = start.next_multiple_of(align);
            (at + len <= start + size).then_some((start, size, at))
        })?;
        self.0.remove(&start);
        if at > start {
            self.0.insert(start, at - start);
        }
        if at + len < start + size {
            self.0.insert(at + len, start + size - at - len);
        }
        self.1 -= len;
        Some(at)
    }

    fn give(&mut self, mut start: u64, mut len: u64) {
        self.1 += len;
        if let Some((&before, &size)) = self.0.range(..start).next_back()
            && before + size == start
        {
            self.0.remove(&before);
            (start, len) = (before, len + size);
        }
        if let Some(size) = self.0.remove(&(start + len)) {
            len += size;
        }
        self.0.insert(start, len);
    }

    fn whole(&self, size: u64) -> bool {
        self.0.get(&0) == Some(&size)
    }
}

/// A part of a block.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Piece {
    block: usize,
    start: u64,
    len: u64,
}

struct Block<B> {
    memory: B,
    free: Ranges,
    /// The end of the highest piece ever taken: above it the memory is as
    /// it was made (zeros).
    used_to: u64,
    /// The newest submission begun when it was made ([`Ripe`]).
    made: u64,
    /// When that was (ms).
    #[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
    since: u64,
}

struct Pool<'a, B> {
    limit: &'a AtomicUsize,
    /// `None`: a block let go, its place to be used again.
    blocks: Vec<Option<Block<B>>>,
    /// Pieces given back, and when each may be used again.
    resting: VecDeque<(u64, Piece)>,
    /// The empty blocks it was last told to keep, and the most it keeps.
    spare: usize,
    most: usize,
    retry_growth_at: u64,
    /// Since the start, for the line of [`brief`]: blocks made for a piece
    /// none had room for; of them, made while one block had at least the
    /// piece's bytes free (in ranges too small or badly aligned for it), and
    /// while all blocks together had; blocks made ahead ([`ahead`]); blocks
    /// let go.
    counts: [u64; 5],
}

impl<'a, B: Clone> Pool<'a, B> {
    const fn new(most: usize, limit: &'a AtomicUsize) -> Self {
        Pool { limit, blocks: Vec::new(), resting: VecDeque::new(), spare: 0, most, retry_growth_at: 0, counts: [0; 5] }
    }

    /// A piece of `len` bytes and the memory it lies in, and whether that
    /// part was ever used before; `make` makes a block when none has room.
    fn take(&mut self, len: u64, align: u64, now: u64, make: impl FnMut() -> Option<B>) -> Option<(Piece, B, bool)> {
        self.take_ripe(len, align, now, Ripe::ALL, make)
    }

    /// The same from a block that is ripe, if one has room; `make` makes one
    /// ahead too, when few are empty.
    fn take_ripe(
        &mut self,
        len: u64,
        align: u64,
        now: u64,
        ripe: Ripe,
        mut make: impl FnMut() -> Option<B>,
    ) -> Option<(Piece, B, bool)> {
        // With blocks made ahead, what would be an allocation of its own (and
        // new when the card first reads it) lies in one of those too.
        if len == 0 || len > if ripe.ahead > 0 { BLOCK } else { BLOCK / 2 } {
            return None;
        }
        let limit = self.limit.load(Ordering::Relaxed);
        let became_empty = self.release_ready(now);
        if limit != 0 {
            self.trim(limit, became_empty);
        }
        let mut found = None;
        if ripe.fullest {
            // The ripe blocks that may have room, fullest first (then by
            // number): the first of them with a range that fits.
            let mut order: Vec<(u64, usize)> = self
                .blocks
                .iter()
                .enumerate()
                .filter_map(|(i, b)| b.as_ref().filter(|b| ripe.is(b) && b.free.free() >= len).map(|b| (b.free.free(), i)))
                .collect();
            order.sort_unstable();
            found = order.into_iter().find_map(|(_, i)| Some((i, self.blocks[i].as_mut()?.free.take(len, align)?)));
        } else {
            for (i, block) in self.blocks.iter_mut().enumerate() {
                if let Some(block) = block
                    && ripe.is(block)
                    && let Some(start) = block.free.take(len, align)
                {
                    found = Some((i, start));
                    break;
                }
            }
        }
        if found.is_none() && ripe.ahead > 0 {
            // The one that has been there the longest.
            let mut unripe: Vec<(u64, usize)> =
                self.blocks.iter().enumerate().filter_map(|(i, b)| Some((b.as_ref()?.made, i))).collect();
            unripe.sort_unstable();
            found = unripe.into_iter().find_map(|(_, i)| Some((i, self.blocks[i].as_mut()?.free.take(len, align)?)));
        }
        // Reserve the range before trimming. Even a zero idle-block budget
        // permits reusing a newly available block for this request.
        if limit == 0 {
            self.trim(0, became_empty);
        }
        // A failed 64 MiB block must not trigger another driver call for each
        // small texture. Existing free ranges remain usable during backoff.
        let (i, start) = match found {
            Some(found) => found,
            None => {
                let memory = self.grow(now, &mut make)?;
                let (one, all) = self.blocks.iter().flatten().fold((0, 0), |(most, sum), b| (most.max(b.free.free()), sum + b.free.free()));
                self.counts[0] += 1;
                self.counts[1] += u64::from(one >= len);
                self.counts[2] += u64::from(all >= len);
                let i = self.add(memory, ripe.started);
                (i, self.blocks[i].as_mut()?.free.take(len, align)?)
            }
        };
        if ripe.ahead > 0 {
            if !ripe.is(self.blocks[i].as_ref()?) {
                let n = UNRIPE.fetch_add(1, Ordering::Relaxed) + 1;
                if n.is_power_of_two() {
                    tracing::info!("textures cut from blocks made while lists ran that still run: {n}");
                }
            }
            let empty = self.blocks.iter().flatten().filter(|b| b.free.whole(BLOCK)).count();
            if empty < ripe.ahead
                && let Some(memory) = self.grow(now, &mut make)
            {
                self.counts[3] += 1;
                self.add(memory, ripe.started);
            }
        }
        let block = self.blocks[i].as_mut()?;
        let again = start < block.used_to;
        block.used_to = block.used_to.max(start + len);
        Some((Piece { block: i, start, len }, block.memory.clone(), again))
    }

    fn grow(&mut self, now: u64, make: &mut impl FnMut() -> Option<B>) -> Option<B> {
        if now < self.retry_growth_at {
            return None;
        }
        let block = make();
        if block.is_none() {
            self.retry_growth_at = now.saturating_add(500);
        }
        block
    }

    fn add(&mut self, memory: B, made: u64) -> usize {
        let i = match self.blocks.iter().position(Option::is_none) {
            Some(i) => i,
            None => {
                self.blocks.push(None);
                self.blocks.len() - 1
            }
        };
        self.blocks[i] = Some(Block { memory, free: Ranges::new(BLOCK), used_to: 0, made, since: crate::host::now_ms() });
        i
    }

    fn give(&mut self, piece: Piece, now: u64) {
        self.resting.push_back((now + REST, piece));
    }

    /// Makes the pieces that rested long enough free, and lets go of empty
    /// blocks past the limit.
    #[cfg(test)]
    fn rested(&mut self, now: u64) {
        self.reclaim(now, self.limit.load(Ordering::Relaxed), false);
    }

    /// Return ready ranges and trim empty blocks to the current budget.
    /// The blocks let go of come back: dropped where the caller drops
    /// them (at once, unless it keeps them).
    fn reclaim(&mut self, now: u64, limit: usize, sweep: bool) -> Vec<Block<B>> {
        let became_empty = self.release_ready(now);
        self.trim(limit, sweep || became_empty)
    }

    fn release_ready(&mut self, now: u64) -> bool {
        let mut any = false;
        while let Some(&(ready, piece)) = self.resting.front()
            && ready <= now
        {
            self.resting.pop_front();
            if let Some(block) = self.blocks[piece.block].as_mut() {
                block.free.give(piece.start, piece.len);
                any |= block.free.whole(BLOCK);
            }
        }
        any
    }

    fn trim(&mut self, limit: usize, sweep: bool) -> Vec<Block<B>> {
        let mut gone = Vec::new();
        let most = limit.min(self.most);
        let previous = std::mem::replace(&mut self.spare, most);
        if sweep || most < previous {
            let mut spare = 0;
            for block in &mut self.blocks {
                if block.as_ref().is_some_and(|b| b.free.whole(BLOCK)) {
                    spare += 1;
                    if spare > most {
                        gone.extend(block.take());
                        self.counts[4] += 1;
                    }
                }
            }
        }
        gone
    }

    fn blocks(&self) -> usize {
        self.blocks.iter().flatten().count()
    }
}

/// A mapped upload buffer's memory.
#[derive(Clone)]
struct Upload(ID3D12Resource, *mut u8);
// SAFETY: the mapping is written by the owners of its pieces, each its own.
unsafe impl Send for Upload {}

static TEXTURES: Mutex<Pool<'static, ID3D12Heap>> = Mutex::new(Pool::new(SPARE_KEPT, &SPARES));
static STAGING: Mutex<Pool<'static, Upload>> = Mutex::new(Pool::new(STAGING_KEPT, &STAGING_SPARES));

fn lock<T>(m: &'static Mutex<T>) -> std::sync::MutexGuard<'static, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Bytes of the pieces textures hold now.
static HELD: AtomicU64 = AtomicU64::new(0);

/// Bytes of the texture blocks no texture holds: the card's memory in use
/// by us that new textures take first.
pub(crate) fn texture_room() -> u64 {
    (lock(&TEXTURES).blocks() as u64 * BLOCK).saturating_sub(HELD.load(Ordering::Relaxed))
}

/// For the line beside the memory line in brief (`crate::copystat`), of the
/// blocks of textures: how many; of them empty; the bytes of their free
/// ranges; the largest range; the bytes of ranges under 1 MiB; pieces given
/// back that rest before they are used again ([`REST`]) and their bytes;
/// and [`Pool`]'s counts since the start.
#[cfg(feature = "diagnostics")]
pub(crate) fn brief() -> ([u64; 7], [u64; 5]) {
    let pool = lock(&TEXTURES);
    let mut c = [0u64; 7];
    for block in pool.blocks.iter().flatten() {
        c[0] += 1;
        c[1] += u64::from(block.free.whole(BLOCK));
        c[2] += block.free.free();
        for &len in block.free.0.values() {
            c[3] = c[3].max(len);
            if len < 1 << 20 {
                c[4] += len;
            }
        }
    }
    c[5] = pool.resting.len() as u64;
    c[6] = pool.resting.iter().map(|(_, p)| p.len).sum();
    (c, pool.counts)
}

/// `VICTORY_WINDOW_AUDIT`: blocks of staging buffers, and of them empty.
pub(crate) fn audit_staging() -> [u64; 2] {
    let pool = lock(&STAGING);
    let empty = pool.blocks.iter().flatten().filter(|b| b.free.whole(BLOCK)).count();
    [pool.blocks() as u64, empty as u64]
}

/// For the memory line: blocks of textures and of staging buffers, in MiB.
#[cfg(feature = "diagnostics")]
pub(crate) fn memory() -> [u64; 2] {
    [lock(&TEXTURES).blocks() as u64 * (BLOCK >> 20), lock(&STAGING).blocks() as u64 * (BLOCK >> 20)]
}

/// Part of a block of mapped upload memory, back in the pool when dropped.
pub(crate) struct StagingPiece(Piece);

impl Drop for StagingPiece {
    fn drop(&mut self) {
        lock(&STAGING).give(self.0, now());
    }
}

/// `bytes` of upload memory, all zeros: the buffer it lies in, where in
/// that buffer, and its mapping. `None`: not pooled.
pub(crate) fn staging(host: &crate::host::Host, bytes: u64) -> Option<(StagingPiece, ID3D12Resource, u64, *mut u8)> {
    if !on() {
        return None;
    }
    // Copies from a buffer begin at multiples of 512.
    let bytes = bytes.next_multiple_of(512);
    let (piece, memory, again) = lock(&STAGING).take(bytes, 512, now(), || {
        // Only gate speculative bindless prefetch on staging-pool growth
        // headroom; table-bound textures and decoration bakes are sampled
        // immediately and would otherwise read uninitialized/reused VRAM.
        let speculative = crate::texture::PICKING.get().is_some() && !crate::texture::BAKING.get();
        if speculative && !crate::residency::allow_staging_growth(false) {
            return None;
        }
        host.ensure_shared_room(BLOCK, None);
        crate::shared::note(crate::shared::Site::Staging, BLOCK);
        let (buffer, data) = host.upload_buffer(BLOCK)?;
        crate::host::name(&buffer, || "staging of textures (a block)".into());
        Some(Upload(buffer, data))
    })?;
    let owned = StagingPiece(piece);
    // SAFETY: the piece lies in the block's mapping.
    let data = unsafe { memory.1.add(piece.start as usize) };
    if again {
        // What is not detiled into it (an unmapped texture) uploads zeros,
        // as from a buffer of its own.
        // SAFETY: the piece is ours alone.
        unsafe { std::ptr::write_bytes(data, 0, bytes as usize) };
    }
    Some((owned, memory.0, piece.start, data))
}

/// An object the host texture holds and releases when it goes: its piece
/// is free then.
#[repr(C)]
struct Reclaim {
    methods: &'static [*const (); 3],
    references: AtomicU32,
    piece: Piece,
}

struct Methods([*const (); 3]);
// SAFETY: function addresses only.
unsafe impl Sync for Methods {}

static RECLAIM: Methods = Methods([query as *const (), add_ref as *const (), release as *const ()]);

unsafe extern "system" fn query(this: *mut c_void, iid: *const GUID, out: *mut *mut c_void) -> HRESULT {
    const E_NOINTERFACE: HRESULT = HRESULT(0x8000_4002_u32 as i32);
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
    E_NOINTERFACE
}

unsafe extern "system" fn add_ref(this: *mut c_void) -> u32 {
    // SAFETY: one of ours, alive while a reference to it is.
    unsafe { (*this.cast::<Reclaim>()).references.fetch_add(1, Ordering::Relaxed) + 1 }
}

unsafe extern "system" fn release(this: *mut c_void) -> u32 {
    // SAFETY: as above; the last reference frees the box it was made as.
    unsafe {
        let left = (*this.cast::<Reclaim>()).references.fetch_sub(1, Ordering::AcqRel) - 1;
        if left == 0 {
            let gone = Box::from_raw(this.cast::<Reclaim>());
            HELD.fetch_sub(gone.piece.len, Ordering::Relaxed);
            lock(&TEXTURES).give(gone.piece, now());
        }
        left
    }
}

/// Textures made in the last second ([`fresh`]), and when.
static RECENT: Mutex<VecDeque<(usize, u64)>> = Mutex::new(VecDeque::new());

/// Whether `texture` was made in a block in the last second.
pub(crate) fn fresh(texture: &ID3D12Resource) -> bool {
    let raw = texture.as_raw() as usize;
    let since = now().saturating_sub(1000);
    RECENT.lock().unwrap_or_else(|e| e.into_inner()).iter().rev().take_while(|r| r.1 >= since).any(|r| r.0 == raw)
}

fn made_now(texture: &ID3D12Resource) {
    let now = now();
    let mut recent = RECENT.lock().unwrap_or_else(|e| e.into_inner());
    while recent.front().is_some_and(|r| r.1 + 1000 < now) {
        recent.pop_front();
    }
    recent.push_back((texture.as_raw() as usize, now));
}

/// Makes `texture` give `piece` back when the last reference to it goes.
fn give_back_with(texture: &ID3D12Resource, piece: Piece) {
    const KEY: GUID = GUID::from_u128(0x6f0e2f0c_5a59_4b1e_9a3f_7f4d2c9be713);
    let made = Box::into_raw(Box::new(Reclaim { methods: &RECLAIM.0, references: AtomicU32::new(1), piece }));
    // SAFETY: a COM object of ours with one reference, which this takes and
    // drops at the end; the texture takes its own.
    unsafe {
        let object = IUnknown::from_raw(made.cast());
        if texture.SetPrivateDataInterface(&KEY, &object).is_err() {
            // Never given back: the piece stays taken, nothing is reused
            // under a texture that may be alive.
            std::mem::forget(object);
        }
    }
}

/// A texture of `desc` (no target, depth or unordered access) in a block;
/// `None`: not pooled, or the host refused.
///
/// # Safety
/// `desc` is a valid description.
pub(crate) unsafe fn texture(
    device: &ID3D12Device,
    desc: *const D3D12_RESOURCE_DESC,
    state: D3D12_RESOURCE_STATES,
) -> Option<ID3D12Resource> {
    if !on() {
        return None;
    }
    // Small textures lie at multiples of 4 KiB where the host allows it
    // (the top mip is 64 KiB at most): 64 KiB each otherwise.
    // SAFETY: the caller's description.
    let mut d = unsafe { *desc };
    d.Alignment = u64::from(D3D12_SMALL_RESOURCE_PLACEMENT_ALIGNMENT);
    // SAFETY: plain queries.
    let mut info = unsafe { device.GetResourceAllocationInfo(0, &[d]) };
    if info.SizeInBytes == u64::MAX || info.Alignment != d.Alignment {
        d.Alignment = 0;
        info = unsafe { device.GetResourceAllocationInfo(0, &[d]) };
    }
    if info.SizeInBytes == u64::MAX {
        return None;
    }
    #[cfg_attr(not(feature = "diagnostics"), allow(unused_variables))]
    let (piece, heap, again) = lock(&TEXTURES).take_ripe(info.SizeInBytes, info.Alignment.max(1), now(), Ripe::now(), || {
        let desc = D3D12_HEAP_DESC {
            SizeInBytes: BLOCK,
            Properties: D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
            Alignment: 0,
            Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_NON_RT_DS_TEXTURES | crate::host::not_resident(),
        };
        let mut heap: Option<ID3D12Heap> = None;
        // SAFETY: plain creation.
        if let Err(e) = unsafe { device.CreateHeap(&desc, &mut heap) } {
            crate::residency::allocation_error(&e);
            tracing::warn!(error = %e, "no block of texture memory");
        }
        if let Some(h) = &heap
            && let Err(e) = crate::host::resident(device, h).and_then(|()| crate::host::mapped(device))
        {
            tracing::warn!(error = %e, "a block of texture memory is not resident");
            return None;
        }
        heap
    })?;
    let mut made: Option<ID3D12Resource> = None;
    // SAFETY: the piece is no one else's; the heap lives while a piece of
    // it is taken.
    let result = unsafe { device.CreatePlacedResource(&heap, piece.start, &d, state, None, &mut made) };
    match (result, made) {
        (Ok(()), Some(made)) => {
            HELD.fetch_add(piece.len, Ordering::Relaxed);
            give_back_with(&made, piece);
            made_now(&made);
            #[cfg(feature = "diagnostics")]
            {
                crate::book::made(&made, || "a texture in a block".into());
                crate::book::block(&heap, &made, piece.start, BLOCK);
                crate::book::note(made.as_raw() as usize, || {
                    let block = lock(&TEXTURES).blocks.get(piece.block).and_then(Option::as_ref).map(|b| (b.made, b.since));
                    let (submission, since) = block.unwrap_or_default();
                    format!(
                        "; piece {:#x}+{:#x} of block {} {:#x} made {:.1} s before it at submission {submission}, used before: {again}, made at submissions {:?}",
                        piece.start,
                        piece.len,
                        piece.block,
                        heap.as_raw() as usize,
                        now().saturating_sub(since) as f64 / 1e3,
                        crate::host::submissions()
                    )
                });
            }
            Some(made)
        }
        _ => {
            lock(&TEXTURES).give(piece, now());
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges_are_cut_aligned_and_join_again() {
        let mut r = Ranges::new(1024);
        assert_eq!(r.take(100, 64), Some(0));
        assert_eq!(r.take(100, 64), Some(128));
        assert_eq!(r.take(28, 4), Some(100));
        assert_eq!(r.take(2000, 4), None);
        r.give(128, 100);
        r.give(0, 100);
        assert!(!r.whole(1024));
        r.give(100, 28);
        assert!(r.whole(1024));
    }

    #[test]
    fn free_bytes_follow_takes_and_gives() {
        let mut r = Ranges::new(1024);
        let a = r.take(100, 64).unwrap();
        let b = r.take(100, 64).unwrap();
        // The 28 bytes of filler before `b` stay free.
        assert_eq!(r.free(), 824);
        assert_eq!(r.free(), r.0.values().sum::<u64>());
        r.give(a, 100);
        r.give(b, 100);
        assert_eq!(r.free(), 1024);
        assert!(r.whole(1024));
    }

    /// With [`fullest`] a piece goes to the fullest ripe block that has room
    /// and pieces never overlap; without it to the first by number, as
    /// before. No block is made while one has room either way.
    #[test]
    fn the_fullest_block_with_room_takes_the_piece() {
        let made = std::cell::Cell::new(0);
        let make = || {
            made.set(made.get() + 1);
            Some(made.get())
        };
        let ripe = |fullest| Ripe { started: 0, finished: 0, ahead: 0, fullest };
        let quarter = BLOCK / 4;
        let small = 65536;
        let mut pool: Pool<u64> = Pool::new(SPARE, &SPARES);
        let mut live: Vec<Piece> = (0..12).map(|_| pool.take_ripe(quarter, small, 0, ripe(false), make).unwrap().0).collect();
        assert_eq!(pool.blocks(), 3);
        // Block 0 keeps one quarter, block 1 three, block 2 two.
        let give: Vec<Piece> = [0, 1, 2, 7, 10, 11].iter().map(|&i| live[i]).collect();
        live.retain(|p| !give.contains(p));
        for p in &give {
            pool.give(*p, 0);
        }
        pool.rested(REST);
        let free: Vec<u64> = pool.blocks.iter().flatten().map(|b| b.free.free()).collect();
        assert_eq!(free, [3 * quarter, quarter, 2 * quarter]);
        // As before: the first block with room.
        let (p, _, _) = pool.take_ripe(small, small, REST, ripe(false), make).unwrap();
        assert_eq!(p.block, 0);
        pool.give(p, REST);
        // Fullest first: block 1 until it is full, then block 2; never 0.
        for n in 0..3 * quarter / small {
            let (p, _, _) = pool.take_ripe(small, small, REST, ripe(true), make).unwrap();
            assert_eq!(p.block, if n < quarter / small { 1 } else { 2 }, "piece {n}");
            assert!(live.iter().all(|q| q.block != p.block || p.start + p.len <= q.start || q.start + q.len <= p.start));
            live.push(p);
        }
        assert_eq!(made.get(), 3);
        // Block 0 then drains: its last piece back, it is empty.
        let last = *live.iter().find(|p| p.block == 0).unwrap();
        pool.give(last, REST);
        pool.rested(3 * REST);
        assert!(pool.blocks[0].as_ref().unwrap().free.whole(BLOCK));
        assert_eq!(pool.counts[..3], [3, 0, 0]);
    }

    /// A block made while another had the piece's bytes free, in ranges
    /// that do not fit it, is counted so.
    #[test]
    fn blocks_made_beside_scattered_free_bytes_are_counted() {
        let mut pool: Pool<u64> = Pool::new(SPARE, &SPARES);
        let quarter = BLOCK / 4;
        let pieces: Vec<Piece> = (0..4).map(|n| pool.take(quarter, 65536, 0, || Some(n)).unwrap().0).collect();
        assert_eq!(pool.counts[..3], [1, 0, 0]);
        pool.give(pieces[0], 0);
        pool.give(pieces[2], 0);
        pool.rested(REST);
        assert_eq!(pool.blocks[0].as_ref().unwrap().free.free(), 2 * quarter);
        let (p, _, _) = pool.take(2 * quarter, 65536, REST, || Some(9)).unwrap();
        assert_eq!(p.block, 1);
        assert_eq!(pool.counts[..3], [2, 1, 1]);
    }

    #[test]
    fn empty_blocks_stay_while_the_card_has_room() {
        assert_eq!(spares(Some([100, 84, 0, 0]), true), SPARE_KEPT);
        assert_eq!(spares(Some([100, 85, 0, 0]), true), SPARE);
        assert_eq!(spares(Some([100, 10, 0, 0]), false), SPARE);
        assert_eq!(spares(None, true), SPARE);
    }

    #[test]
    fn a_failed_block_is_not_retried_for_each_small_upload() {
        let mut pool: Pool<u32> = Pool::new(2, &SPARES);
        let calls = std::cell::Cell::new(0);
        let refuse = || { calls.set(calls.get() + 1); None };
        for size in [704008, 179720, 179720, 24080, 48648, 524288, 89616, 351760] {
            assert!(pool.take(size, 512, 12, refuse).is_none());
        }
        assert_eq!(calls.get(), 1);
        assert!(pool.take(24080, 512, 1012, || Some(1)).is_some());
    }

    #[test]
    fn budget_tick_reclaims_idle_blocks_without_reusing_live_or_resting_pieces() {
        let mut pool = Pool::new(STAGING_KEPT, &SPARES);
        let (held, _, _) = pool.take(BLOCK / 2, 1, 0, || Some(1)).unwrap();
        let (resting, _, _) = pool.take(BLOCK / 2, 1, 0, || Some(2)).unwrap();
        pool.give(resting, 0);
        for i in 0..12 {
            pool.add(i, 0);
        }
        pool.reclaim(0, SPARE_KEPT, true);
        assert_eq!(pool.blocks(), STAGING_KEPT + 1);
        pool.reclaim(REST - 1, SPARE, true);
        assert_eq!(pool.blocks(), SPARE + 1);
        assert_eq!(pool.resting.len(), 1);
        pool.reclaim(REST, 0, true);
        assert_eq!(pool.blocks(), 1);
        assert!(pool.resting.is_empty());
        pool.give(held, REST);
        pool.reclaim(2 * REST, 0, true);
        assert_eq!(pool.blocks(), 0);
    }

    /// The blocks a reclaim lets go of come back to its caller (the sweep
    /// hands them on, `sweep_aside`): as many as the pool is short of, all
    /// of them empty.
    #[test]
    fn the_blocks_a_reclaim_lets_go_of_come_back() {
        let mut pool = Pool::new(STAGING_KEPT, &SPARES);
        let (held, _, _) = pool.take(BLOCK / 2, 1, 0, || Some(100)).unwrap();
        for i in 0..12 {
            pool.add(i, 0);
        }
        let before = pool.blocks();
        let gone = pool.reclaim(0, 2, true);
        assert_eq!(pool.blocks(), 2 + 1);
        assert_eq!(gone.len(), before - pool.blocks());
        assert!(gone.iter().all(|b| b.free.whole(BLOCK) && b.memory != 100));
        assert!(pool.reclaim(0, 2, true).is_empty());
        pool.give(held, 0);
        let gone = pool.reclaim(REST, 0, true);
        assert_eq!((gone.len(), pool.blocks()), (3, 0));
        assert_eq!(gone.iter().filter(|b| b.memory == 100).count(), 1);
    }

    #[test]
    fn pieces_never_overlap_and_rest_before_they_are_used_again() {
        let mut pool: Pool<u32> = Pool::new(SPARE, &SPARES);
        let made = std::cell::Cell::new(0);
        let make = || {
            made.set(made.get() + 1);
            Some(made.get())
        };
        let mut taken: Vec<Piece> = Vec::new();
        for i in 0..500u64 {
            let (p, _, again) = pool.take(65536 * (1 + i % 7), 65536, 0, make).unwrap();
            assert!(!again);
            assert!(taken.iter().all(|q| q.block != p.block || p.start + p.len <= q.start || q.start + q.len <= p.start));
            taken.push(p);
        }
        let blocks = pool.blocks();
        assert!(blocks >= 2);
        // Given back at 10: not used again before 10 + REST.
        let first = taken[0];
        pool.give(first, 10);
        let (p, _, _) = pool.take(first.len, 65536, 10 + REST - 1, make).unwrap();
        assert_ne!((p.block, p.start), (first.block, first.start));
        let (q, _, again) = pool.take(first.len, 65536, 10 + REST, make).unwrap();
        assert_eq!((q.block, q.start, again), (first.block, first.start, true));
        // Everything back: the empty blocks past the spare ones go.
        for p in taken.drain(1..).chain([p, q]) {
            pool.give(p, 20);
        }
        pool.rested(20 + REST);
        assert_eq!(pool.blocks(), blocks.min(SPARE));
        // Too big for a block, and a block that cannot be made.
        assert!(pool.take(BLOCK, 65536, 30, make).is_none());
        let mut none: Pool<u32> = Pool::new(SPARE, &SPARES);
        assert!(none.take(65536, 65536, 0, || None).is_none());
    }

    #[test]
    fn pieces_come_from_blocks_older_than_the_lists_that_run() {
        let mut pool: Pool<u64> = Pool::new(SPARE_KEPT, &SPARES);
        let made = std::cell::Cell::new(0);
        let make = || {
            made.set(made.get() + 1);
            Some(made.get())
        };
        let at = |started, finished| Ripe { started, finished, ahead: 2, fullest: false };
        let take = |pool: &mut Pool<u64>, ripe| pool.take_ripe(BLOCK / 2, 65536, 0, ripe, make).unwrap().1;
        // Nothing runs: at once, and two are made ahead, one a time.
        assert_eq!(take(&mut pool, at(0, 0)), 1);
        assert_eq!(made.get(), 2);
        assert_eq!(take(&mut pool, at(0, 0)), 1);
        assert_eq!(made.get(), 3);
        // 4 is made while submission 5 runs.
        assert_eq!(take(&mut pool, at(5, 4)), 2);
        assert_eq!(made.get(), 4);
        assert_eq!(take(&mut pool, at(5, 4)), 2);
        assert_eq!(take(&mut pool, at(6, 4)), 3);
        assert_eq!(take(&mut pool, at(6, 4)), 3);
        // None is ripe: the oldest; it is ripe once 5 has finished.
        assert_eq!(take(&mut pool, at(7, 4)), 4);
        assert_eq!(take(&mut pool, at(7, 5)), 4);
        // A whole block's worth too.
        assert_eq!(pool.take_ripe(BLOCK, 65536, 0, at(8, 7), make).unwrap().1, 5);
        // Off: the first with room, whatever its age, none ahead.
        let n = made.get();
        assert_eq!(pool.take(BLOCK / 2, 65536, 0, make).unwrap().1, 6);
        assert_eq!(made.get(), n);
        assert!(pool.take(BLOCK, 65536, 0, make).is_none());
    }

    /// A pooled texture's piece comes back when its last reference goes, not
    /// before; its staging piece begins as zeros.
    #[test]
    fn a_texture_gives_its_piece_back_when_it_goes() {
        let Some(host) = crate::host::host() else { return };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: 256,
            Height: 256,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R8G8B8A8_UNORM,
            SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            ..Default::default()
        };
        // SAFETY: a valid description.
        let Some(t) = (unsafe { texture(&host.device, &desc, D3D12_RESOURCE_STATE_COMMON) }) else { return };
        assert_eq!(crate::host::references(&t), 1, "what the texture holds is no reference to it");
        let resting = || lock(&TEXTURES).resting.len();
        let before = resting();
        let other = t.clone();
        drop(t);
        assert_eq!(resting(), before);
        drop(other);
        assert_eq!(resting(), before + 1);
        // SAFETY: the piece's mapping, 4096 bytes of it ours.
        unsafe {
            let (piece, _, at, data) = staging(host, 4096).unwrap();
            assert!(at.is_multiple_of(512));
            std::ptr::write_bytes(data, 0xAB, 4096);
            drop(piece);
            lock(&STAGING).rested(u64::MAX);
            let (_piece, _, _, data) = staging(host, 4096).unwrap();
            assert!((0..4096).all(|i| *data.add(i) == 0));
            // SAFETY: plain query.
            assert!(host.device.GetDeviceRemovedReason().is_ok());
        }
    }

    #[test]
    fn staging_reuse_releases_idle_blocks_at_the_published_limit() {
        let limit = AtomicUsize::new(SPARE);
        let mut pool = Pool::new(STAGING_KEPT, &limit);
        let mut pieces = Vec::new();
        for _ in 0..8 {
            pieces.push(pool.take(BLOCK / 2, 512, 0, || Some(())).unwrap().0);
        }
        // Keep the first half block live. The next allocation can use its other half.
        for &piece in &pieces[1..] {
            pool.give(piece, 0);
        }
        limit.store(0, Ordering::Relaxed);
        pool.reclaim(REST - 1, 0, true);
        assert_eq!(pool.blocks(), 4);
        let (piece, _, reused) = pool.take(BLOCK / 2, 512, REST, || None).unwrap();
        assert_eq!(piece, pieces[1]);
        assert!(reused);
    }

    #[test]
    fn a_busy_pool_can_reuse_a_whole_block_at_zero_budget_and_keep_spares_after_recovery() {
        let limit = AtomicUsize::new(2);
        let mut pool = Pool::new(STAGING_KEPT, &limit);
        let mut pieces = Vec::new();
        for _ in 0..6 {
            pieces.push(pool.take(BLOCK / 2, 512, 0, || Some(())).unwrap().0);
        }
        for piece in pieces {
            pool.give(piece, 0);
        }
        // A pressure tick publishes its cap while the pool lock is busy.
        limit.store(0, Ordering::Relaxed);
        let (used, _, again) = pool.take(BLOCK / 2, 512, REST, || None).unwrap();
        assert!(again);
        assert_eq!(pool.blocks(), 1);
        pool.give(used, REST);
        limit.store(2, Ordering::Relaxed);
        let pieces: Vec<_> = (0..6).map(|_| pool.take(BLOCK / 2, 512, 2 * REST, || Some(())).unwrap().0).collect();
        for piece in pieces {
            pool.give(piece, 2 * REST);
        }
        let _ = pool.take(BLOCK / 2, 512, 3 * REST, || None).unwrap();
        assert_eq!(pool.blocks(), 2);
    }

    #[test]
    fn slow_block_release_keeps_the_allocator_lock_available() {
        use std::sync::{Arc, mpsc};
        use std::time::Duration;
        struct Release {
            entered: mpsc::Sender<()>,
            finish: Mutex<mpsc::Receiver<()>>,
        }
        impl Drop for Release {
            fn drop(&mut self) {
                self.entered.send(()).unwrap();
                self.finish.lock().unwrap().recv().unwrap();
            }
        }
        static LIMIT: AtomicUsize = AtomicUsize::new(0);
        let (entered, entered_rx) = mpsc::channel();
        let (finish, finish_rx) = mpsc::channel();
        let pool = Arc::new(Mutex::new(Pool::new(0, &LIMIT)));
        pool.lock().unwrap().add(Arc::new(Release { entered, finish: Mutex::new(finish_rx) }), 0);
        let working = pool.clone();
        let thread = std::thread::spawn(move || reclaim_outside_lock(&working, REST, 0, drop));
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        // The simulated driver is still inside Release. Its block has
        // already left the index, and an allocator can proceed meanwhile.
        let observed = pool.try_lock().ok().map(|p| (p.blocks(), p.counts[4]));
        finish.send(()).unwrap();
        thread.join().unwrap();
        assert_eq!(observed, Some((0, 1)));
    }

    #[test]
    fn pool_sweep_unlock_defaults_off_and_controls_lock_lifetime() {
        use std::sync::{Arc, TryLockError, mpsc};
        use std::time::Duration;
        for off in [None, Some(""), Some("0"), Some(" 0 "), Some("false"), Some("true"), Some("2")] {
            assert!(!parse_pool_sweep_unlock(off), "{off:?}");
        }
        for on in [Some("1"), Some(" 1 ")] {
            assert!(parse_pool_sweep_unlock(on), "{on:?}");
        }
        if std::env::var_os("VICTORY_POOL_SWEEP_UNLOCK").is_none() {
            assert!(!pool_sweep_unlock(), "VICTORY_POOL_SWEEP_UNLOCK must default to off");
        }
        // Busy pool stays skipped without blocking.
        static LIMIT: AtomicUsize = AtomicUsize::new(0);
        let busy = Mutex::new(Pool::new(0, &LIMIT));
        busy.lock().unwrap().add(42u64, 0);
        {
            let _held = busy.lock().unwrap();
            reclaim_outside_lock(&busy, REST, 0, drop);
        }
        assert_eq!(busy.lock().unwrap().blocks(), 1);

        if crate::perf::sweep_aside() {
            return;
        }
        struct Release {
            entered: mpsc::Sender<()>,
            finish: Mutex<mpsc::Receiver<()>>,
        }
        impl Drop for Release {
            fn drop(&mut self) {
                self.entered.send(()).unwrap();
                self.finish.lock().unwrap().recv().unwrap();
            }
        }
        for unlock in [false, true] {
            let (entered, entered_rx) = mpsc::channel();
            let (finish, finish_rx) = mpsc::channel();
            let pool = Arc::new(Mutex::new(Pool::new(0, &LIMIT)));
            pool.lock().unwrap().add(Arc::new(Release { entered, finish: Mutex::new(finish_rx) }), 0);
            let working = pool.clone();
            let thread = std::thread::spawn(move || sweep_pool(&working, REST, 0, unlock));
            entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
            if unlock {
                let observed = pool.try_lock().ok().map(|p| (p.blocks(), p.counts[4]));
                assert_eq!(observed, Some((0, 1)), "unlocked sweep must release lock before drop");
            } else {
                assert!(
                    matches!(pool.try_lock(), Err(TryLockError::WouldBlock)),
                    "default locked sweep must preserve holding lock during drop"
                );
            }
            finish.send(()).unwrap();
            thread.join().unwrap();
            assert_eq!(pool.lock().unwrap().blocks(), 0);
        }
    }
}
