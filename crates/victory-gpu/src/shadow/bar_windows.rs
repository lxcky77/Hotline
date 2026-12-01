//! Windows of title memory in card memory the CPU maps
//! (`VICTORY_WINDOWS_BAR_MB`; 0, the default, none): one buffer
//! (`D3D12_HEAP_TYPE_GPU_UPLOAD`), no CPU's side, no copy to send and no list
//! of changes, unlike [`super::window_card_most`]. In a captured frame the
//! lists take 26 ms of the card instead of 29, the frame 32 instead of 36;
//! filling them costs the CPU what it did.
//!
//! Three rules:
//!
//! - **Where they are made.** [`wanted`] only looks and is the one thing here
//!   that may be called with the windows' table locked; [`window`] makes the
//!   buffer (creation, residency wait, mapping wait, mapping) and is called
//!   with the window's ticket alone held (`super::loose_ticketed`), whatever
//!   `entry_burst` says. Without card memory the CPU maps (no resizable BAR)
//!   both return at once (after trustno1-coder/VIctory-NVIDIA ae8fa941).
//! - **The CPU only writes them.** A shader that writes one makes
//!   `Shadow::writing` snapshot it and the copy-back compare it through the
//!   bus: right, but slow. Each such write is counted
//!   ([`mapped_window_writes`]), the first is said, and the range never lies
//!   in card memory the CPU maps again ([`NeverBar`]); the window itself goes
//!   as soon as nothing holds it ([`demoted`]).
//! - **How much.** At most `VICTORY_WINDOWS_BAR_MB`, and only while a fifth of
//!   the card's budget is free, counting what other threads are making right
//!   now ([`Room`]).
//!
//! With `VICTORY_BAR_BUFFER_HEAPS=1` windows of up to 4 MiB are placed in the
//! 32 MiB heaps of [`crate::bufferheaps`] instead of being resources of their
//! own; what the heaps hold, free bytes included, stays under the same two
//! limits.

use std::sync::Once;

use windows::Win32::Graphics::Direct3D12::*;

use super::*;
use crate::bufferheaps::{self, Kind};
use crate::host::Host;

victory_core::launch_var!("VICTORY_WINDOWS_BAR_MB", "0", "The most MB of title memory windows that lie in the card's memory, filled by the CPU through the bus (Resizable BAR; 0: none)");

/// `VICTORY_WINDOWS_BAR_MB` in bytes: the most bytes of windows in card memory
/// the CPU maps.
fn most() -> u64 {
    #[cfg(test)]
    if let Some(most) = tests::MOST_HERE.get() {
        return most;
    }
    static MOST: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *MOST.get_or_init(|| {
        std::env::var("VICTORY_WINDOWS_BAR_MB").ok().and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(0) << 20
    })
}

/// Whether the card has memory the CPU maps.
fn upload_heaps(host: &Host) -> bool {
    #[cfg(test)]
    if let Some(there) = tests::UPLOAD_HERE.get() {
        return there;
    }
    host.mapped_card_memory()
}

/// What is taken of the room for these windows, and what is being made.
struct Room {
    /// Bytes of windows alive, and of those being made.
    live: AtomicU64,
    /// Card memory asked for at this moment and perhaps not yet in the
    /// system's count of what is in use.
    making: AtomicU64,
}

impl Room {
    const fn new() -> Room {
        Room { live: AtomicU64::new(0), making: AtomicU64::new(0) }
    }

    /// `size` bytes for a window, given back when dropped unless kept; `None`
    /// if there would be more than `most`.
    fn take(&self, size: u64, most: u64) -> Option<Taken<'_>> {
        self.live
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |live| live.checked_add(size).filter(|&sum| sum <= most))
            .ok()?;
        Some(Taken { room: self, size })
    }

    /// A window of `size` bytes went.
    fn give(&self, size: u64) {
        let before = self.live.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |live| Some(live.saturating_sub(size)));
        debug_assert!(before.is_ok_and(|live| live >= size), "a window's bytes given back twice");
    }

    /// `bytes` of card memory are being asked for until the guard goes; with
    /// them what all threads are asking for now.
    fn make(&self, bytes: u64) -> (Making<'_>, u64) {
        let all = self.making.fetch_add(bytes, Ordering::SeqCst) + bytes;
        (Making { room: self, bytes }, all)
    }
}

struct Taken<'a> {
    room: &'a Room,
    size: u64,
}

impl Taken<'_> {
    /// The window is there: its end gives the bytes back ([`gone`]).
    fn keep(self) {
        std::mem::forget(self);
    }
}

impl Drop for Taken<'_> {
    fn drop(&mut self) {
        self.room.give(self.size);
    }
}

struct Making<'a> {
    room: &'a Room,
    bytes: u64,
}

impl Drop for Making<'_> {
    fn drop(&mut self) {
        self.room.making.fetch_sub(self.bytes, Ordering::SeqCst);
    }
}

static ROOM: Room = Room::new();

/// Whether `more` bytes still leave a fifth of the card's `budget` free.
fn under_ceiling(budget: u64, used: u64, more: u64) -> bool {
    used.saturating_add(more) <= budget / 10 * 8
}

/// Whether heaps of `capacity` bytes, of which windows live in `placed`, and
/// windows outside them (of all `live` bytes, the one being made is `own`)
/// may take `more` bytes of card memory under `most`.
fn under_most(most: u64, capacity: u64, placed: u64, live: u64, own: u64, more: u64) -> bool {
    let outside = live.saturating_sub(own).saturating_sub(placed);
    capacity.saturating_add(outside).saturating_add(more) <= most
}

/// What is answered to a window that could lie in card memory the CPU maps.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Answer {
    Off,
    /// No resizable BAR, or a system or driver without it.
    NoUploadHeaps,
    /// `VICTORY_WINDOWS_BAR_MB` is reached.
    Full,
    /// Shaders wrote there once ([`NeverBar`]).
    Written,
    Yes,
}

fn answer(most: u64, upload_heaps: impl FnOnce() -> bool, live: u64, len: u64, written: impl FnOnce() -> bool) -> Answer {
    if most == 0 {
        Answer::Off
    } else if !upload_heaps() {
        Answer::NoUploadHeaps
    } else if live.saturating_add(len) > most {
        Answer::Full
    } else if written() {
        Answer::Written
    } else {
        Answer::Yes
    }
}

/// Windows turned down since the start: at the most, shader-written, too
/// little of the card's budget left, not made.
static REFUSED: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

/// Whether the window `[start, start + len)` is to be in card memory the CPU
/// maps, as far as a look tells: nothing is made or waited for, so the caller
/// may hold the windows' table.
pub(super) fn wanted(start: u64, len: u64) -> bool {
    let most = most();
    if most == 0 {
        return false;
    }
    let Some(host) = host() else { return false };
    match answer(most, || upload_heaps(host), ROOM.live.load(Ordering::Relaxed), len, || HAZARD.never.holds(start, len)) {
        Answer::Yes => true,
        Answer::Full => {
            REFUSED[0].fetch_add(1, Ordering::Relaxed);
            false
        }
        Answer::Written => {
            REFUSED[1].fetch_add(1, Ordering::Relaxed);
            false
        }
        Answer::NoUploadHeaps => {
            static SAID: Once = Once::new();
            SAID.call_once(|| {
                tracing::warn!(
                    "VICTORY_WINDOWS_BAR_MB is set but the card has no memory the CPU maps (no Resizable BAR, or a system or driver \
                     without GPU upload heaps): windows stay in the PC's shared memory"
                );
            });
            false
        }
        Answer::Off => false,
    }
}

/// The window `[start, start + len)` in card memory the CPU maps; not yet in
/// the table. `None`: the caller makes one in the PC's memory.
///
/// Waits for the card: never called with the windows' table locked.
pub(super) fn window(start: u64, len: u64) -> Option<Arc<Shadow>> {
    let host = host()?;
    if most() == 0 || !upload_heaps(host) {
        return None;
    }
    #[cfg(test)]
    tests::at_make();
    // (Written, or the room gone, since the look.)
    if HAZARD.never.holds(start, len) {
        REFUSED[1].fetch_add(1, Ordering::Relaxed);
        return None;
    }
    let Some(taken) = ROOM.take(len, most()) else {
        REFUSED[0].fetch_add(1, Ordering::Relaxed);
        return None;
    };
    let (buffer, data) = buffer(host, len)?;
    crate::winaudit::window_made(start, len, crate::winaudit::Made::Mapped);
    crate::host::name(&buffer, || format!("title memory {start:#x}+{len:#x} mapped on the card"));
    // SAFETY: a live buffer.
    let gpu = unsafe { buffer.GetGPUVirtualAddress() };
    let mut shadow = Shadow::new(buffer, data, gpu, start, len);
    shadow.window = true;
    shadow.mapped = true;
    taken.keep();
    Some(Arc::new(shadow))
}

/// A window of `len` bytes in card memory the CPU maps went (`Shadow`'s end).
pub(super) fn gone(len: u64) {
    ROOM.give(len);
}

/// Bytes alive of windows in card memory the CPU maps.
pub(super) fn live_bytes() -> u64 {
    ROOM.live.load(Ordering::Relaxed)
}

/// [`window`] made none: room in the PC's shared memory for it there, as
/// `super::loose` makes it for other windows, with no lock held.
pub(super) fn shared_room(host: &Host, len: u64) {
    if crate::residency::shedding() {
        if crate::residency::shed_due() {
            shed_for_ram(None);
        }
        let windows = LOOSE.read().unwrap_or_else(|e| e.into_inner()).len() as u64;
        crate::residency::note_new_window(windows * WINDOW);
    }
    host.ensure_shared_room(len, None);
}

/// A buffer of `len` bytes (its bytes are taken of [`ROOM`]) in card memory,
/// mapped, zeros: in a heap with `VICTORY_BAR_BUFFER_HEAPS`, else its own.
fn buffer(host: &Host, len: u64) -> Option<(ID3D12Resource, *mut u8)> {
    let heaps = bufferheaps::on(Kind::Bar);
    let mut short = false;
    for in_heap in [true, false] {
        if in_heap && !(heaps && len <= bufferheaps::MOST) {
            continue;
        }
        // The card memory this takes that nothing holds yet: none where a
        // heap has the room, a whole heap where none has.
        let grows = if in_heap { bufferheaps::growth(Kind::Bar, len) } else { len };
        // (Its own bytes at the least, so the ceiling is never softer than
        // for a resource of its own.) Counted before the heaps are looked
        // at: another thread's is in one of the two counts.
        let (_making, all) = ROOM.make(grows.max(len));
        if heaps && grows > 0 {
            let t = bufferheaps::totals(Kind::Bar);
            if !under_most(most(), t.capacity, t.live, ROOM.live.load(Ordering::Relaxed), len, all) {
                short = true;
                continue;
            }
        }
        if let Some([budget, used, ..]) = host.video_memory()
            && !under_ceiling(budget, used, all)
        {
            short = true;
            continue;
        }
        let _timed = crate::winaudit::creating();
        let made = if in_heap { placed(host, len) } else { host.mapped_card_buffer(len, true) };
        if made.is_some() {
            return made;
        }
    }
    REFUSED[if short { 2 } else { 3 }].fetch_add(1, Ordering::Relaxed);
    None
}

/// The description of a window's buffer, as `Host::mapped_card_buffer`'s.
fn desc(len: u64) -> D3D12_RESOURCE_DESC {
    D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: len.max(1),
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
        ..Default::default()
    }
}

/// [`buffer`] in a heap. (Card memory: not counted as shared memory.)
fn placed(host: &Host, len: u64) -> Option<(ID3D12Resource, *mut u8)> {
    // SAFETY: a buffer's description.
    let placed = unsafe { bufferheaps::buffer(&host.device, Kind::Bar, &desc(len)) }?;
    let mut data = std::ptr::null_mut();
    // SAFETY: a CPU-visible buffer; mapped while it lives.
    if let Err(e) = unsafe { placed.resource.Map(0, None, Some(&mut data)) } {
        tracing::warn!(error = %e, len, "a buffer in a heap of card memory the CPU maps is not mapped");
        return None;
    }
    let data: *mut u8 = data.cast();
    if placed.stale {
        // As a new resource: zeros where title memory is not there to copy.
        // SAFETY: the buffer's own mapped bytes, handed to no one yet.
        unsafe { std::ptr::write_bytes(data, 0, len as usize) };
    }
    crate::host::MADE[4].fetch_add(1, Ordering::Relaxed);
    crate::host::MADE[5].fetch_add(len, Ordering::Relaxed);
    Some((placed.resource, data))
}

/// Title memory shaders were seen to write in a window in card memory the CPU
/// maps: no window over any of it is made there again. Ranges `start -> end`
/// on 64 KiB lines, apart.
struct NeverBar {
    /// Whether there is any: looked at before the lock.
    any: AtomicBool,
    ranges: Mutex<BTreeMap<u64, u64>>,
}

impl NeverBar {
    const LINE: u64 = 64 << 10;

    const fn new() -> NeverBar {
        NeverBar { any: AtomicBool::new(false), ranges: Mutex::new(BTreeMap::new()) }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<u64, u64>> {
        self.ranges.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// `[from, to)` was written; whether some of it was not known.
    fn add(&self, from: u64, to: u64) -> bool {
        let (mut from, mut to) = (from & !(Self::LINE - 1), to.checked_next_multiple_of(Self::LINE).unwrap_or(u64::MAX));
        let mut ranges = self.lock();
        if ranges.range(..=from).next_back().is_some_and(|(_, &end)| end >= to) {
            return false;
        }
        // Joined with what it touches.
        while let Some((start, end)) = ranges.range(..=to).next_back().map(|(&start, &end)| (start, end))
            && end >= from
        {
            ranges.remove(&start);
            (from, to) = (from.min(start), to.max(end));
        }
        ranges.insert(from, to);
        self.any.store(true, Ordering::Release);
        true
    }

    /// Whether any of `[start, start + len)` was written.
    fn holds(&self, start: u64, len: u64) -> bool {
        len > 0
            && self.any.load(Ordering::Acquire)
            && self.lock().range(..start.saturating_add(len)).next_back().is_some_and(|(_, &end)| end > start)
    }

    /// The ranges and their bytes.
    fn size(&self) -> (usize, u64) {
        let ranges = self.lock();
        (ranges.len(), ranges.iter().map(|(from, to)| to - from).sum())
    }
}

/// Shaders' writes of windows in card memory the CPU maps.
struct Hazard {
    never: NeverBar,
    /// Declared while lists were recorded (`Shadow::gpu_writes`).
    declared: AtomicU64,
    /// Declared at submission (`Shadow::writing`; each new range is read back
    /// through the bus for its snapshot), and their bytes.
    writes: [AtomicU64; 2],
    said: AtomicBool,
}

impl Hazard {
    const fn new() -> Hazard {
        Hazard {
            never: NeverBar::new(),
            declared: AtomicU64::new(0),
            writes: [const { AtomicU64::new(0) }; 2],
            said: AtomicBool::new(false),
        }
    }

    /// Shaders write `[address, address + len)` of the window of `bytes` from
    /// `start` on, `submitted` or only recorded; whether it was said (the
    /// first time only).
    fn note(&self, (start, bytes): (u64, u64), (address, len): (u64, u64), submitted: bool) -> bool {
        let (from, to) = (address.max(start), address.saturating_add(len).min(start + bytes));
        if from >= to {
            return false;
        }
        if submitted {
            self.writes[0].fetch_add(1, Ordering::Relaxed);
            self.writes[1].fetch_add(to - from, Ordering::Relaxed);
        } else {
            self.declared.fetch_add(1, Ordering::Relaxed);
        }
        self.never.add(from, to);
        let first = !self.said.load(Ordering::Relaxed) && !self.said.swap(true, Ordering::Relaxed);
        if first {
            tracing::warn!(
                window = format_args!("{start:#x}+{bytes:#x}"),
                range = format_args!("{from:#x}..{to:#x}"),
                at = if submitted { "submission" } else { "recording" },
                frame = crate::frame::current(),
                "a shader writes a window in card memory the CPU maps (VICTORY_WINDOWS_BAR_MB): its bytes are read back through the bus, \
                 right but slow; this range goes to the PC's shared memory from its next window on (said once; VICTORY_WINDOW_AUDIT=1 counts them)"
            );
        }
        first
    }
}

static HAZARD: Hazard = Hazard::new();

/// `Shadow::gpu_writes` of a window in card memory the CPU maps: a list being
/// recorded writes it.
pub(super) fn declared(shadow: &Shadow, address: u64, len: u64) {
    HAZARD.note((shadow.start, shadow.len), (address, len), false);
}

/// `Shadow::writing` of a window in card memory the CPU maps: the submission
/// being prepared writes it.
pub(super) fn shader_write(shadow: &Shadow, address: usize, len: usize) {
    HAZARD.note((shadow.start, shadow.len), (address as u64, len as u64), true);
}

/// Shader writes declared at submission for windows in card memory the CPU
/// maps, since the start. 0: no window was ever read back through the bus.
pub(crate) fn mapped_window_writes() -> u64 {
    HAZARD.writes[0].load(Ordering::Relaxed)
}

/// Windows let go as [`demoted`].
static DEMOTED: AtomicU64 = AtomicU64::new(0);

/// Whether the sweep is to let `shadow`, which nothing else holds, go
/// whatever its idle time, so that its next ask makes it in the PC's memory:
/// in card memory the CPU maps, and shaders wrote there. Not with a write
/// still to be copied back, nor with writes left on the card for good
/// (`unified_back`): those bytes are nowhere else.
pub(super) fn demoted(shadow: &Shadow) -> bool {
    shadow.mapped
        && HAZARD.never.holds(shadow.start, shadow.len)
        && !shadow.has_pending.load(Ordering::Acquire)
        && !shadow.ub_left.load(Ordering::Acquire)
}

/// The sweep lets a window go as [`demoted`].
pub(super) fn note_demoted() {
    DEMOTED.fetch_add(1, Ordering::Relaxed);
}

/// `VICTORY_REFRESH_CHECK=1` leaves windows in card memory the CPU maps out:
/// the check reads the copy (the bus, a few bytes at a time, at every
/// refresh), and may read there before another thread's writes have left its
/// write-combining buffers, which looks like a stale copy. Said once.
pub(super) fn no_refresh_check(shadow: &Shadow) -> bool {
    static SAID: Once = Once::new();
    if shadow.mapped {
        SAID.call_once(|| {
            tracing::warn!(
                "VICTORY_REFRESH_CHECK=1 with VICTORY_WINDOWS_BAR_MB: windows in card memory the CPU maps are NOT checked (reading them \
                 crosses the bus and may see bytes not yet written out); for a check of all windows run without VICTORY_WINDOWS_BAR_MB"
            );
        });
    }
    shadow.mapped
}

/// The audit's part on these windows; nothing with the switch off.
pub(crate) fn audit() -> Option<String> {
    (most() > 0).then(|| {
        let refused: [u64; 4] = std::array::from_fn(|i| REFUSED[i].load(Ordering::Relaxed));
        let (ranges, bytes) = HAZARD.never.size();
        format!(
            "windows in card memory the CPU maps {} MB of at most {} MB; turned down since the start: at that most {}, shader-written {}, \
             too little of the card's budget (or of the most, for a heap) left {}, not made {}; shader writes of them: declared by lists {}, \
             by submissions {} ({} MB); title memory kept off for them {ranges} ranges ({} MB), windows let go for them {}",
            ROOM.live.load(Ordering::Relaxed) >> 20,
            most() >> 20,
            refused[0],
            refused[1],
            refused[2],
            refused[3],
            HAZARD.declared.load(Ordering::Relaxed),
            mapped_window_writes(),
            HAZARD.writes[1].load(Ordering::Relaxed) >> 20,
            bytes >> 20,
            DEMOTED.load(Ordering::Relaxed),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    thread_local! {
        /// This thread's `VICTORY_WINDOWS_BAR_MB` (bytes) and answer to
        /// whether the card has memory the CPU maps.
        pub(super) static MOST_HERE: Cell<Option<u64>> = const { Cell::new(None) };
        pub(super) static UPLOAD_HERE: Cell<Option<bool>> = const { Cell::new(None) };
        /// Called as a window is about to be made.
        static AT_MAKE: RefCell<Option<Box<dyn FnMut()>>> = const { RefCell::new(None) };
    }

    pub(super) fn at_make() {
        AT_MAKE.with_borrow_mut(|f| {
            if let Some(f) = f {
                f();
            }
        });
    }

    /// This thread's switches, until it goes.
    struct Here;

    impl Here {
        fn set(most: u64, upload: Option<bool>, heaps: bool) -> Here {
            MOST_HERE.set(Some(most));
            UPLOAD_HERE.set(upload);
            bufferheaps::set_bar_here(Some(heaps));
            Here
        }
    }

    impl Drop for Here {
        fn drop(&mut self) {
            MOST_HERE.set(None);
            UPLOAD_HERE.set(None);
            bufferheaps::set_bar_here(None);
            crate::host::entry_burst::set_here(None);
            AT_MAKE.with_borrow_mut(|f| *f = None);
        }
    }

    /// The tests that look at the process's own counts, one at a time.
    fn one() -> std::sync::MutexGuard<'static, ()> {
        static ONE: Mutex<()> = Mutex::new(());
        ONE.lock().unwrap_or_else(|e| e.into_inner())
    }

    const MB: u64 = 1 << 20;
    /// Title addresses no other test touches.
    const BASE: u64 = 0x7d40_0000_0000;

    fn forget(w: Arc<Shadow>) {
        LOOSE.write().unwrap_or_else(|e| e.into_inner()).remove(&(w.start, w.len));
        assert_eq!(Arc::strong_count(&w), 1);
    }

    /// Whether the windows' table can be locked (other tests hold it a
    /// moment; held by this thread it never can).
    fn table_free() -> bool {
        (0..2_000).any(|_| {
            let free = LOOSE.try_write().is_ok();
            if !free {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            free
        })
    }

    fn live() -> u64 {
        ROOM.live.load(Ordering::Relaxed)
    }

    #[test]
    fn nothing_is_asked_of_the_card_when_off_or_without_mapped_card_memory() {
        // Off: not even the card is asked.
        let no = || -> bool { panic!("asked") };
        assert_eq!(answer(0, no, 0, 4 * MB, no), Answer::Off);
        // No resizable BAR: neither the room nor the written ranges.
        assert_eq!(answer(4096 * MB, || false, 0, 4 * MB, no), Answer::NoUploadHeaps);
        assert_eq!(answer(8 * MB, || true, 4 * MB, 4 * MB, || false), Answer::Yes);
        assert_eq!(answer(8 * MB, || true, 4 * MB + 1, 4 * MB, no), Answer::Full);
        assert_eq!(answer(8 * MB, || true, u64::MAX, 4 * MB, no), Answer::Full);
        assert_eq!(answer(8 * MB, || true, 0, 4 * MB, || true), Answer::Written);
    }

    #[test]
    fn the_room_is_exact_and_given_back_whatever_comes_of_the_window() {
        let room = Room::new();
        let a = room.take(4 * MB, 10 * MB).expect("room");
        let b = room.take(4 * MB, 10 * MB).expect("room");
        assert!(room.take(4 * MB, 10 * MB).is_none());
        assert_eq!(room.live.load(Ordering::Relaxed), 8 * MB, "a refusal takes nothing");
        // Not made: given back by itself. Made: by the window's end.
        drop(a);
        assert_eq!(room.live.load(Ordering::Relaxed), 4 * MB);
        b.keep();
        assert_eq!(room.live.load(Ordering::Relaxed), 4 * MB);
        room.give(4 * MB);
        assert_eq!(room.live.load(Ordering::Relaxed), 0);
        let all = room.take(u64::MAX, u64::MAX).expect("room");
        assert!(room.take(1, u64::MAX).is_none(), "no overflow");
        drop(all);
        // Many threads at the most: never over it, and all of it back.
        let over = AtomicU64::new(0);
        std::thread::scope(|s| {
            for _ in 0..8 {
                s.spawn(|| {
                    for _ in 0..5_000 {
                        let taken = room.take(3 * MB, 10 * MB);
                        if room.live.load(Ordering::Relaxed) > 10 * MB {
                            over.fetch_add(1, Ordering::Relaxed);
                        }
                        if let Some(taken) = taken {
                            taken.keep();
                            room.give(3 * MB);
                        }
                        drop(room.make(MB));
                    }
                });
            }
        });
        assert_eq!(over.load(Ordering::Relaxed), 0);
        assert_eq!((room.live.load(Ordering::Relaxed), room.making.load(Ordering::Relaxed)), (0, 0));
    }

    #[test]
    fn the_ceiling_counts_what_other_threads_are_making() {
        let room = Room::new();
        // Four fifths of the budget, to the byte.
        assert!(under_ceiling(100 * MB, 76 * MB, 4 * MB));
        assert!(!under_ceiling(100 * MB, 76 * MB + 1, 4 * MB));
        assert!(!under_ceiling(100 * MB, u64::MAX, 4 * MB));
        let (a, all) = room.make(4 * MB);
        assert!(under_ceiling(100 * MB, 73 * MB, all));
        // The second thread's look is of the same 73 MB in use.
        let (b, all) = room.make(4 * MB);
        assert_eq!(all, 8 * MB);
        assert!(!under_ceiling(100 * MB, 73 * MB, all));
        drop((a, b));
        assert_eq!(room.making.load(Ordering::Relaxed), 0);
        // The most counts heaps whole, and what lies outside them.
        assert!(under_most(64 * MB, 32 * MB, 4 * MB, 8 * MB, 4 * MB, 32 * MB));
        assert!(!under_most(63 * MB, 32 * MB, 4 * MB, 8 * MB, 4 * MB, 32 * MB));
        assert!(!under_most(64 * MB, 32 * MB, 4 * MB, 16 * MB, 4 * MB, 32 * MB), "8 MB lie outside the heaps");
        // A heap's buffer outlives its window by a moment.
        assert!(under_most(64 * MB, 32 * MB, 12 * MB, 8 * MB, 4 * MB, 32 * MB));
    }

    #[test]
    fn written_ranges_are_kept_on_lines_and_joined() {
        const L: u64 = NeverBar::LINE;
        let never = NeverBar::new();
        assert!(!never.holds(0, u64::MAX));
        assert!(never.add(10 * L + 16, 10 * L + 32));
        assert!(!never.add(10 * L, 11 * L), "known");
        assert_eq!(never.size(), (1, L));
        assert!(never.holds(8 * L, 3 * L) && never.holds(10 * L, 1) && never.holds(11 * L - 1, L));
        assert!(!never.holds(8 * L, 2 * L) && !never.holds(11 * L, L));
        // Apart, then joined from both sides, and over several.
        assert!(never.add(14 * L, 15 * L));
        assert_eq!(never.size(), (2, 2 * L));
        assert!(!never.holds(11 * L, 3 * L));
        assert!(never.add(11 * L, 14 * L));
        assert_eq!(never.size(), (1, 5 * L));
        assert!(never.add(2 * L, 3 * L));
        assert!(never.add(0, 40 * L));
        assert_eq!(never.size(), (1, 40 * L));
        assert!(!never.add(39 * L, 40 * L));
        assert!(!never.holds(40 * L, u64::MAX - 40 * L));
    }

    #[test]
    fn a_shader_write_is_counted_said_once_and_keeps_its_range_off() {
        let hazard = Hazard::new();
        let window = (BASE, 4 * MB);
        assert!(!hazard.note(window, (BASE + 4 * MB, 16), true), "beside the window");
        assert!(!hazard.note(window, (BASE, 0), true), "nothing");
        assert_eq!(hazard.writes[0].load(Ordering::Relaxed), 0);
        assert!(!hazard.never.holds(BASE, 4 * MB));
        assert!(hazard.note(window, (BASE + MB, 256), true), "the first is said");
        assert!(!hazard.note(window, (BASE + MB, 256), true));
        assert!(!hazard.note((BASE + 64 * MB, 4 * MB), (BASE + 64 * MB, 8 * MB), true), "another window: not said again");
        assert_eq!(hazard.writes[0].load(Ordering::Relaxed), 3, "each one");
        assert_eq!(hazard.writes[1].load(Ordering::Relaxed), 512 + 4 * MB, "cut to the window");
        // Only recorded: kept off too, counted apart.
        assert!(!hazard.note((BASE + 8 * MB, 4 * MB), (BASE + 8 * MB, 64), false));
        assert_eq!((hazard.declared.load(Ordering::Relaxed), hazard.writes[0].load(Ordering::Relaxed)), (1, 3));
        // No window over those ranges, however it is cut, is answered yes.
        let asked = |start, len| answer(1 << 40, || true, 0, len, || hazard.never.holds(start, len));
        assert_eq!(asked(BASE, 4 * MB), Answer::Written);
        assert_eq!(asked(BASE + MB, 64 << 10), Answer::Written);
        assert_eq!(asked(BASE + 8 * MB, 4 * MB), Answer::Written);
        assert_eq!(asked(BASE + 2 * MB, 2 * MB), Answer::Yes, "the rest of the cell, as a window of its own");
        assert_eq!(asked(BASE + 4 * MB, 4 * MB), Answer::Yes);
    }

    #[test]
    fn without_mapped_card_memory_a_window_is_made_in_the_pcs_memory() {
        let _one = one();
        if host().is_none() {
            println!("SKIPPED: no device");
            return;
        }
        let _here = Here::set(64 * MB, Some(false), true);
        let tries = Rc::new(Cell::new(0));
        AT_MAKE.with_borrow_mut(|f| {
            let tries = tries.clone();
            *f = Some(Box::new(move || tries.set(tries.get() + 1)));
        });
        let (before, ticketed) = (live(), TICKETED_HERE.get());
        let address = BASE + 256 * MB;
        assert!(!wanted(address, WINDOW));
        assert!(window(address, WINDOW).is_none());
        crate::host::entry_burst::set_here(Some(0));
        let w = loose(address, address + 256, false, false).expect("a window");
        assert!(w.window && !w.mapped);
        assert_eq!(tries.get(), 0);
        assert_eq!(TICKETED_HERE.get(), ticketed, "the way of a window in the PC's memory, as without the switch");
        assert_eq!(live(), before);
        forget(w);
    }

    /// Real windows, as resources of their own and in heaps: made with the
    /// table free, whatever `entry_burst` says, counted, zeros, written by
    /// the CPU, and gone without a trace.
    #[test]
    fn a_window_is_made_outside_the_table_and_counted_until_it_goes() {
        let _one = one();
        let Some(host) = host().filter(|h| h.mapped_card_memory()) else {
            println!("SKIPPED: no card memory the CPU maps");
            return;
        };
        for (i, (level, heaps)) in [(0u8, false), (2, false), (0, true), (2, true)].into_iter().enumerate() {
            let what = format!("level {level} heaps {heaps}");
            let _here = Here::set(128 * MB, None, heaps);
            crate::host::entry_burst::set_here(Some(level));
            let free = Rc::new(Cell::new(None));
            AT_MAKE.with_borrow_mut(|f| {
                let free = free.clone();
                *f = Some(Box::new(move || free.set(Some(table_free()))));
            });
            let (before, buffers, ticketed) = (live(), bufferheaps::totals(Kind::Bar).buffers, TICKETED_HERE.get());
            let address = BASE + 512 * MB + i as u64 * 16 * MB;
            let w = loose(address + 0x1230, address + 0x2000, false, false).expect("a window");
            assert_eq!(free.get(), Some(true), "{what}: the table was locked while the window was made");
            assert_eq!(TICKETED_HERE.get(), ticketed + 1, "{what}");
            assert!(!WINDOW_TICKETS.lock().unwrap().contains_key(&(w.start, w.len)), "{what}");
            assert_eq!(ROOM.making.load(Ordering::Relaxed), 0, "{what}");
            if !w.mapped {
                println!("SKIPPED ({what}): the card has no room now");
                assert_eq!(live(), before);
                forget(w);
                continue;
            }
            println!("{what}: made");
            assert!(w.window && w.card.is_none());
            assert_eq!(live(), before + w.len, "{what}");
            assert_eq!(bufferheaps::totals(Kind::Bar).buffers, buffers + u64::from(heaps), "{what}");
            // SAFETY: the window's mapping.
            unsafe {
                assert!((0..64).all(|k| w.data.add(k * 4099).read_volatile() == 0), "zeros");
                std::ptr::write_bytes(w.data, 0x5a, 4096);
            }
            assert!(Arc::ptr_eq(&w, &loose(address, address + 64, false, false).unwrap()), "one window for the cell");
            forget(w);
            assert_eq!(live(), before, "{what}");
            assert_eq!(bufferheaps::totals(Kind::Bar).buffers, buffers, "{what}");
        }
        // SAFETY: a plain query.
        assert!(unsafe { host.device.GetDeviceRemovedReason() }.is_ok());
    }

    /// Room for one window: the second is in the PC's memory, and its refusal
    /// takes nothing.
    #[test]
    fn over_the_most_a_window_is_made_in_the_pcs_memory() {
        let _one = one();
        if !host().is_some_and(|h| h.mapped_card_memory()) {
            println!("SKIPPED: no card memory the CPU maps");
            return;
        }
        let before = live();
        for heaps in [false, true] {
            // (Too little for a heap: the first is a resource of its own.)
            let _here = Here::set(before + WINDOW + WINDOW / 2, None, heaps);
            let capacity = bufferheaps::totals(Kind::Bar).capacity;
            let at = |i: u64| BASE + 1024 * MB + u64::from(heaps) * 256 * MB + i * 16 * MB;
            let a = loose(at(0), at(0) + 64, false, false).expect("a window");
            let b = loose(at(1), at(1) + 64, false, false).expect("a window");
            assert!(!(a.mapped && b.mapped), "heaps {heaps}");
            assert!(bufferheaps::totals(Kind::Bar).capacity <= capacity, "no heap over the most");
            let mapped: u64 = [&a, &b].iter().filter(|w| w.mapped).map(|w| w.len).sum();
            assert_eq!(live(), before + mapped, "heaps {heaps}");
            assert_eq!(ROOM.making.load(Ordering::Relaxed), 0);
            forget(a);
            forget(b);
            assert_eq!(live(), before, "heaps {heaps}");
        }
    }

    /// A real window's shader write: counted, its range kept off, the window
    /// to go once nothing is pending, and the next one in the PC's memory.
    #[test]
    fn a_window_shaders_write_is_demoted_and_not_made_there_again() {
        let _one = one();
        if !host().is_some_and(|h| h.mapped_card_memory()) {
            println!("SKIPPED: no card memory the CPU maps");
            return;
        }
        let _here = Here::set(64 * MB, None, false);
        let address = BASE + 2048 * MB;
        let w = loose(address, address + 64, false, false).expect("a window");
        if !w.mapped {
            println!("SKIPPED: the card has no room now");
            forget(w);
            return;
        }
        assert!(!demoted(&w) && no_refresh_check(&w));
        let before = mapped_window_writes();
        let range = (address as usize + 4096, 256);
        w.writing(range.0, range.1);
        // (What `writing` noted for the snapshot is taken while the window is
        // there.)
        take_snapshots();
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert_eq!(mapped_window_writes(), before + 1);
        assert!(HAZARD.said.load(Ordering::Relaxed));
        assert!(HAZARD.never.holds(w.start, w.len));
        assert!(!demoted(&w), "a write still to be copied back");
        w.copy_back_done(&[(range.0, range.0 + range.1)]);
        assert!(demoted(&w), "shaders wrote it and nothing is pending");
        // Writes left on the card are nowhere else: it stays.
        w.ub_left.store(true, Ordering::Relaxed);
        assert!(!demoted(&w));
        w.ub_left.store(false, Ordering::Relaxed);
        let (start, len) = (w.start, w.len);
        // The sweep lets it go though it was asked for just now.
        let (gone, weak) = (DEMOTED.load(Ordering::Relaxed), Arc::downgrade(&w));
        drop(w);
        let_go_idle();
        // (Retired until submissions that this test does not make: kept for
        // good, so that it does not go under another test's counts.)
        std::mem::forget(weak.upgrade());
        assert!(LOOSE.read().unwrap().get(&(start, len)).is_none());
        assert_eq!(DEMOTED.load(Ordering::Relaxed), gone + 1);
        assert!(!wanted(start, len));
        assert!(window(start, len).is_none(), "not even when it was asked for by name");
        let again = loose(address, address + 64, false, false).expect("a window");
        assert!(!again.mapped && !demoted(&again) && !no_refresh_check(&again));
        forget(again);
        // Its neighbour is made there as before.
        assert!(wanted(start + len, WINDOW));
    }

    #[test]
    fn the_audit_says_nothing_with_the_switch_off() {
        let _here = Here::set(0, None, false);
        assert!(audit().is_none());
        MOST_HERE.set(Some(3072 * MB));
        let text = audit().expect("on");
        assert!(text.contains("of at most 3072 MB") && text.contains("by submissions"), "{text}");
    }
}
