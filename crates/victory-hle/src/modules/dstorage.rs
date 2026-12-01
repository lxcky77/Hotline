//! The console's DirectStorage (`XCRDAPI.dll`): a factory that opens files
//! and creates request queues and status arrays the title polls. Its
//! interfaces have grown since 2020 (new interface ids, new slots); the
//! slots here are the ones the title calls, read from its call
//! sites. Slots nobody has needed yet log their offset.
//!
//! A request starts once it is submitted, not before: the title maps the
//! pages a batch is read into, and fills in their page lists, in its own
//! submit (`submit`).
//!
//! Submitted requests of every queue run on one pool of workers, as the
//! console's hardware runs them: in parallel, started in queue order,
//! queues served by weighted round robin over their priorities (about 10x
//! per level, counted in bytes), with at most the staging buffer's worth of
//! compressed source in flight. Each request reads its source (a file or
//! memory), inflates zlib data and/or unpacks BCPack data, and writes the
//! destination (an address, or physical pages). Completion is what stays
//! in order: a status entry is written once every request enqueued before
//! it on its queue has finished, with the first failure (in queue order)
//! since the previous status entry, or success.
//!
//! Two switches, read at launch, default 0;
//! `VICTORY_DSTORAGE_EXPLICIT=1` honours the
//! auto-submit-disabled option of a queue made by `CreateQueue1` (a full
//! queue then waits for the title's `Submit`; queues without the option
//! behave exactly as with 0), and `VICTORY_DSTORAGE_EVENTS=1` lets a
//! set-event entry (queue slot 0x60) be enqueued, signalled once every
//! request before it has finished. With both off nothing differs from
//! before; one info line says which queue interface the title asked for
//! and whether it used the option or the event entry.
#![allow(non_snake_case)]
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::ffi::{CStr, c_char, c_void};
use std::os::windows::fs::FileExt;
use std::os::windows::io::FromRawHandle;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard, OnceLock};

use victory_formats::bcpack::{self, Tables};

use super::xasync::{E_INVALIDARG, E_NOTIMPL, E_PENDING};
use super::xgameruntime::{Guid, HRESULT, Methods, Object, S_OK, add_ref, missing, put};
use crate::{HleModule, hle_export};

/// The factory interface the title asks for.
const FACTORY: Guid = Guid::new(
    0x6295_9d11,
    0xd45f,
    0x4884,
    [0xa0, 0xa3, 0xf7, 0x86, 0x2e, 0xa2, 0x43, 0xae],
);
const E_NOINTERFACE: HRESULT = 0x8000_4002_u32 as i32;
const E_OUTOFMEMORY: HRESULT = 0x8007_000E_u32 as i32;
/// `HRESULT_FROM_WIN32(ERROR_HANDLE_EOF)`: the source ends early.
const END_OF_FILE: HRESULT = 0x8007_0026_u32 as i32;
/// `HRESULT_FROM_WIN32(ERROR_INVALID_DATA)`: a bad compressed stream.
const INVALID_DATA: HRESULT = 0x8007_000D_u32 as i32;

type Out = *mut *mut c_void;

static FACTORY_OBJECT: Object = Object::new("dstorage factory", &FACTORY_VTABLE);

pub extern "system" fn DStorageGetFactory(iid: *const Guid, out: Out) -> HRESULT {
    // SAFETY: the title passes a GUID (null tolerated).
    match unsafe { iid.as_ref() } {
        Some(&iid) if iid == FACTORY => {
            put(out, std::ptr::from_ref(&FACTORY_OBJECT).cast_mut().cast())
        }
        iid => {
            tracing::warn!(iid = ?iid.map(Guid::to_string), "DStorageGetFactory: unknown interface");
            E_NOINTERFACE
        }
    }
}

/// One of our objects with state: the runtime's object header (method
/// table first), a reference count, then `T`.
#[repr(C)]
struct Instance<T> {
    base: Object,
    refs: AtomicU32,
    state: T,
}

impl<T> Instance<T> {
    fn create(base: Object, state: T) -> *mut c_void {
        Box::into_raw(Box::new(Instance {
            base,
            refs: AtomicU32::new(1),
            state,
        }))
        .cast()
    }
}

extern "system" fn add_ref_instance<T>(this: *const Instance<T>) -> u32 {
    // SAFETY: an instance we created and the title still holds.
    unsafe { &*this }.refs.fetch_add(1, Ordering::Relaxed) + 1
}

extern "system" fn release<T>(this: *mut Instance<T>) -> u32 {
    // SAFETY: as above.
    let left = unsafe { &*this }.refs.fetch_sub(1, Ordering::AcqRel) - 1;
    if left == 0 {
        // SAFETY: the last reference; created by `Instance::create`.
        drop(unsafe { Box::from_raw(this) });
    }
    left
}

fn iid_text(iid: *const Guid) -> String {
    // SAFETY: the title passes a GUID (null tolerated).
    unsafe { iid.as_ref() }.map_or_else(|| "null".into(), Guid::to_string)
}

/// `HRESULT_FROM_WIN32` of a host error.
fn from_win32(error: &std::io::Error) -> HRESULT {
    error
        .raw_os_error()
        .map_or(E_INVALIDARG, |e| (0x8007_0000 | (e as u32 & 0xffff)) as i32)
}

// The factory.

type Factory = *const Object;

/// Opens `path` for reading; the file object owns the handle.
extern "system" fn open_file(_: Factory, path: *const u16, iid: *const Guid, out: Out) -> HRESULT {
    const GENERIC_READ: u32 = 0x8000_0000;
    const FILE_SHARE_READ: u32 = 1;
    const OPEN_EXISTING: u32 = 3;
    if path.is_null() {
        return E_INVALIDARG;
    }
    // Goes through `files`, so paths on our virtual drives work too.
    let handle = super::files::CreateFileW(
        path,
        GENERIC_READ,
        FILE_SHARE_READ,
        std::ptr::null(),
        OPEN_EXISTING,
        0,
        std::ptr::null_mut(),
    );
    // SAFETY: the title passes a NUL-terminated path.
    let name = unsafe {
        let len = (0..).take_while(|&i| *path.add(i) != 0).count();
        String::from_utf16_lossy(std::slice::from_raw_parts(path, len))
    };
    if handle as isize == -1 {
        let error = std::io::Error::last_os_error();
        tracing::warn!(path = name, %error, "dstorage: opening a file failed");
        return from_win32(&error);
    }
    let kept = name.clone();
    tracing::info!(path = name, iid = iid_text(iid), "dstorage: file opened");
    // SAFETY: a handle we just opened and nobody else owns.
    let file = unsafe { std::fs::File::from_raw_handle(handle) };
    let files = Files::new(file, Io::chosen());
    let file = Instance::create(Object::new("dstorage file", &FILE_VTABLE), File { files });
    if stream_log::on() {
        stream_log::line(format_args!("F\t{:x}\t{kept}", file as usize));
    }
    WALLS_FILES.lock().unwrap_or_else(|e| e.into_inner()).push((file as usize, kept));
    put(out, file)
}

/// `(capacity, name, iid, out)`.
extern "system" fn create_status_array(
    _: Factory,
    capacity: u32,
    name: *const c_char,
    iid: *const Guid,
    out: Out,
) -> HRESULT {
    tracing::info!(
        capacity,
        name = text(name),
        iid = iid_text(iid),
        "dstorage: status array"
    );
    let entries = (0..capacity).map(|_| AtomicI32::new(S_OK)).collect();
    let written = (0..capacity).map(|_| AtomicU64::new(0)).collect();
    let array = Instance::create(
        Object::new("dstorage status array", &STATUS_VTABLE),
        StatusArray { entries, written },
    );
    put(out, array)
}

/// The queue's description as `CreateQueue1` takes it: the base 0x18 bytes
/// (8-byte source type, capacity, 1-byte priority, name) plus the options at
/// 0x18; bit 0 disables auto-submit.
#[repr(C)]
#[derive(Clone, Copy)]
struct QueueDesc {
    source_type: u64,
    capacity: u16,
    priority: i8,
    name: *const c_char,
    options: u64,
}

/// What `Query1` fills: the description, then the count of empty slots and
/// the entries still needed for auto-submit (size 0x28).
#[repr(C)]
struct QueueInfo1 {
    desc: QueueDesc,
    empty_slot_count: u16,
    request_count_until_auto_submit: u16,
}

/// Options bit 0 of the extended queue description: no auto-submit.
const QUEUE_NO_AUTO_SUBMIT: u64 = 1;

/// Logs once what the first queue asked for (interface and option), so a
/// run shows whether the title uses explicit submit.
fn log_queue_use(iid: *const Guid, options: u64) {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        tracing::info!(
            queue_iid = iid_text(iid),
            explicit_submit_requested = options & QUEUE_NO_AUTO_SUBMIT != 0,
            explicit_honoured = explicit_on(),
            events_honoured = events_on(),
            "dstorage: queue use (first queue)"
        );
    });
}

/// Logs once that the title called `EnqueueSetEvent`.
fn log_event_use(on: bool) {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        tracing::info!(honoured = on, "dstorage: queue use: EnqueueSetEvent called by the title");
    });
}

extern "system" fn create_queue(
    _: Factory,
    desc: *const QueueDesc,
    iid: *const Guid,
    out: Out,
) -> HRESULT {
    // SAFETY: the title passes its description (null tolerated).
    let Some(desc) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    let name = text(desc.name);
    tracing::info!(
        source = desc.source_type,
        capacity = desc.capacity,
        priority = desc.priority,
        name,
        options = desc.options,
        iid = iid_text(iid),
        "dstorage: queue"
    );
    let Some(scheduler) = scheduler() else {
        return E_OUTOFMEMORY;
    };
    let mut lanes = scheduler.lock();
    let id = lanes.next_id;
    lanes.next_id += 1;
    let mut lane = Lane::new(desc.priority, desc.capacity);
    lane.auto_submit_disabled = desc.options & QUEUE_NO_AUTO_SUBMIT != 0;
    lane.desc = *desc;
    log_queue_use(iid, desc.options);
    lanes.lanes.insert(id, lane);
    drop(lanes);
    put(
        out,
        Instance::create(Object::new("dstorage queue", &QUEUE_VTABLE), Queue { id }),
    )
}

/// The title asks for 32 MiB and stops if this fails. Give PC worker threads
/// enough staging headroom (default 256 MiB) so multi-MB RPF chunks don't
/// starve the remaining cores.
extern "system" fn set_staging_buffer_size(_: Factory, size: u32) -> HRESULT {
    static FLOOR_MB: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    let floor = *FLOOR_MB.get_or_init(|| {
        std::env::var("VICTORY_DSTORAGE_STAGING_MB")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(256)
    }) << 20;
    tracing::info!(size, floor, "dstorage: staging buffer size");
    if let Some(scheduler) = scheduler() {
        scheduler.lock().staging = u64::from(size).max(floor);
    }
    S_OK
}

fn text(name: *const c_char) -> String {
    if name.is_null() {
        return String::new();
    }
    // SAFETY: a NUL-terminated name from the title.
    unsafe { CStr::from_ptr(name) }
        .to_string_lossy()
        .into_owned()
}

/// The queue description of the first factory's `CreateQueue` (0x18 bytes:
/// the extended one without its options).
#[repr(C)]
#[derive(Clone, Copy)]
struct BaseQueueDesc {
    source_type: u64,
    capacity: u16,
    priority: i8,
    name: *const c_char,
}

/// Factory slot 0x18, `CreateQueue`: as `CreateQueue1` with no options.
/// Only the base description is read (the title's may end there).
extern "system" fn create_queue_base(
    factory: Factory,
    desc: *const BaseQueueDesc,
    iid: *const Guid,
    out: Out,
) -> HRESULT {
    // SAFETY: the title passes its description (null tolerated).
    let Some(base) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    let full = QueueDesc {
        source_type: base.source_type,
        capacity: base.capacity,
        priority: base.priority,
        name: base.name,
        options: 0,
    };
    create_queue(factory, &full, iid, out)
}

/// Factory slot 0x30, `SetCpuAffinity`: our readers are host threads the
/// system schedules; the mask is taken and changes nothing.
extern "system" fn set_cpu_affinity(_: Factory, affinity: u64) -> HRESULT {
    tracing::info!(affinity = format_args!("{affinity:#x}"), "dstorage: CPU affinity (not applied)");
    S_OK
}

/// Factory slot 0x38, `SetDebugFlags`: debug output choices; none apply.
extern "system" fn set_debug_flags(_: Factory, _flags: u32) {}

/// Size of the statistics `GetStats` fills: four per-priority blocks of
/// 0x30 bytes, then two bytes and fifteen 32-bit counters.
const STATS_BYTES: usize = 0x100;

/// Factory slot 0x48 (`IDStorageFactoryX1::GetStats`): no counters are
/// kept in that form, so all read zero rather than whatever the title's
/// memory held.
extern "system" fn get_stats(_: Factory, stats: *mut u8) {
    if !stats.is_null() {
        // SAFETY: the title passes room for the whole structure.
        unsafe { stats.write_bytes(0, STATS_BYTES) };
    }
}

static FACTORY_VTABLE: Methods<16> = Methods([
    missing::<0> as *const (),
    add_ref as *const (),
    add_ref as *const (),
    create_queue_base as *const (),       // 0x18
    open_file as *const (),               // 0x20
    create_status_array as *const (),     // 0x28
    set_cpu_affinity as *const (),        // 0x30
    set_debug_flags as *const (),         // 0x38
    set_staging_buffer_size as *const (), // 0x40
    get_stats as *const (),               // 0x48 (X1)
    create_queue as *const (), // 0x50 (X2)
    missing::<11> as *const (),
    missing::<12> as *const (),
    missing::<13> as *const (),
    missing::<14> as *const (),
    missing::<15> as *const (),
]);

// Files.

struct File {
    files: Files,
}

/// How files are read (`VICTORY_DSTORAGE_IO`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Io {
    /// `one`: all workers through the one handle, as before. The host does
    /// the reads of a handle one after the other.
    One,
    /// `handles`: a handle for each worker.
    Handles,
    /// `overlapped`: one handle, whose reads the host does side by side.
    Overlapped,
    /// `direct`: a handle for each worker, past the host's file cache.
    Direct,
}

impl Io {
    fn chosen() -> Io {
        static CHOSEN: OnceLock<Io> = OnceLock::new();
        *CHOSEN.get_or_init(|| {
            let io = match std::env::var("VICTORY_DSTORAGE_IO").as_deref().map(str::trim) {
                Ok("one") => Io::One,
                Ok("handles") => Io::Handles,
                Ok("overlapped") => Io::Overlapped,
                Ok("direct") => Io::Direct,
                _ => Io::DEFAULT,
            };
            tracing::info!(?io, "dstorage: how files are read (VICTORY_DSTORAGE_IO)");
            io
        })
    }

    const DEFAULT: Io = Io::Handles;
}

/// A file as the workers read it: the handle the title opened, and those
/// made from it when a worker first reads.
struct Files {
    first: std::fs::File,
    others: Box<[OnceLock<Option<std::fs::File>>]>,
    io: Io,
}

impl Files {
    fn new(first: std::fs::File, io: Io) -> Files {
        let workers = std::thread::available_parallelism().map_or(4, |n| n.get());
        let others = match io {
            Io::One => 0,
            Io::Overlapped => 1,
            Io::Handles | Io::Direct => workers,
        };
        Files { first, others: (0..others).map(|_| OnceLock::new()).collect(), io }
    }

    #[cfg(test)]
    fn open_for_test(path: &str, io: Io) -> Files {
        Files::new(std::fs::File::open(path).unwrap(), io)
    }

    /// Reads at `offset`; as [`FileExt::seek_read`].
    fn read_at(&self, out: &mut [u8], offset: u64) -> std::io::Result<usize> {
        use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_NO_BUFFERING, FILE_FLAG_OVERLAPPED};
        let flags = match self.io {
            Io::One | Io::Handles => 0,
            Io::Overlapped => FILE_FLAG_OVERLAPPED,
            Io::Direct => FILE_FLAG_OVERLAPPED | FILE_FLAG_NO_BUFFERING,
        };
        let other = match self.others.len() {
            0 => None,
            n => self.others[this_thread() % n].get_or_init(|| reopen(&self.first, flags)).as_ref(),
        };
        match (other, self.io) {
            (Some(file), Io::Overlapped) => read_overlapped(file, out, offset),
            (Some(file), Io::Direct) => read_direct(file, out, offset),
            (file, _) => file.unwrap_or(&self.first).seek_read(out, offset),
        }
    }
}

/// A number for this thread: 0 for the first that asks, and so on.
fn this_thread() -> usize {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    thread_local! {
        static NUMBER: usize = NEXT.fetch_add(1, Ordering::Relaxed) as usize;
    }
    NUMBER.with(|n| *n)
}

/// Another handle to `file`, for reading; `None` if the host gives none
/// (then the first one is used).
fn reopen(file: &std::fs::File, flags: u32) -> Option<std::fs::File> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::{GENERIC_READ, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, ReOpenFile};
    // SAFETY: a file we hold open.
    let handle = unsafe { ReOpenFile(file.as_raw_handle(), GENERIC_READ, FILE_SHARE_READ, flags) };
    if handle == INVALID_HANDLE_VALUE {
        tracing::warn!(error = %std::io::Error::last_os_error(), flags, "dstorage: a file could not be opened again");
        return None;
    }
    // SAFETY: a handle just opened, ours alone.
    Some(unsafe { std::fs::File::from_raw_handle(handle) })
}

/// A read through a handle opened for overlapped reads, waited for.
fn read_overlapped(file: &std::fs::File, out: &mut [u8], offset: u64) -> std::io::Result<usize> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::{CloseHandle, ERROR_HANDLE_EOF, ERROR_IO_PENDING, HANDLE};
    use windows_sys::Win32::Storage::FileSystem::ReadFile;
    use windows_sys::Win32::System::IO::{GetOverlappedResult, OVERLAPPED};
    use windows_sys::Win32::System::Threading::CreateEventW;
    /// Set when this thread's read is done.
    struct Event(HANDLE);
    impl Drop for Event {
        fn drop(&mut self) {
            // SAFETY: our own event.
            unsafe { CloseHandle(self.0) };
        }
    }
    thread_local! {
        static DONE: Event =
            // SAFETY: a plain manual-reset event.
            Event(unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) });
    }
    DONE.with(|done| {
        if done.0.is_null() {
            return Err(std::io::Error::last_os_error());
        }
        let mut overlapped = OVERLAPPED { hEvent: done.0, ..Default::default() };
        overlapped.Anonymous.Anonymous.Offset = offset as u32;
        overlapped.Anonymous.Anonymous.OffsetHigh = (offset >> 32) as u32;
        let len = out.len().min(1 << 30) as u32;
        let mut n = 0;
        // SAFETY: `out` and `overlapped` stay until the read is done, which
        // is waited for.
        let mut read = unsafe {
            ReadFile(file.as_raw_handle(), out.as_mut_ptr(), len, std::ptr::null_mut(), &mut overlapped)
        } != 0;
        let mut error = std::io::Error::last_os_error();
        if read || error.raw_os_error() == Some(ERROR_IO_PENDING as i32) {
            // SAFETY: as above.
            read = unsafe { GetOverlappedResult(file.as_raw_handle(), &overlapped, &mut n, 1) } != 0;
            error = std::io::Error::last_os_error();
        }
        match error.raw_os_error() {
            _ if read => Ok(n as usize),
            Some(code) if code == ERROR_HANDLE_EOF as i32 => Ok(0),
            _ => Err(error),
        }
    })
}

/// A read past the file cache: of the whole sectors around the bytes, into
/// a buffer of this thread's, unless `out` takes them as they are.
fn read_direct(file: &std::fs::File, out: &mut [u8], offset: u64) -> std::io::Result<usize> {
    /// Every disk's sectors are at most this; offsets, sizes and addresses
    /// are multiples of it.
    const SECTOR: usize = 4096;
    /// Read at a time.
    const MOST: usize = 1 << 20;
    let sector = SECTOR as u64;
    if offset % sector == 0 && out.len() % SECTOR == 0 && out.as_ptr() as usize % SECTOR == 0 {
        return read_overlapped(file, out, offset);
    }
    thread_local! {
        static BUFFER: std::cell::RefCell<Vec<u8>> = std::cell::RefCell::new(vec![0; MOST + SECTOR]);
    }
    BUFFER.with_borrow_mut(|buffer| {
        let skip = buffer.as_ptr().align_offset(SECTOR);
        let before = (offset % sector) as usize;
        let len = (before + out.len()).next_multiple_of(SECTOR).min(MOST);
        let aligned = &mut buffer[skip..skip + len];
        let read = read_overlapped(file, aligned, offset - before as u64)?;
        let n = read.saturating_sub(before).min(out.len());
        out[..n].copy_from_slice(&aligned[before..before + n]);
        Ok(n)
    })
}

static FILE_VTABLE: Methods<8> = Methods([
    missing::<0> as *const (),
    add_ref_instance::<File> as *const (),
    release::<File> as *const (),
    missing::<3> as *const (),
    missing::<4> as *const (),
    missing::<5> as *const (),
    missing::<6> as *const (),
    missing::<7> as *const (),
]);

// Status arrays.

struct StatusArray {
    entries: Box<[AtomicI32]>,
    /// For the log: when each entry was written ([`stream_log::now`]); 0
    /// once the title has seen it.
    written: Box<[AtomicU64]>,
}

type Array = *mut Instance<StatusArray>;

/// The result of the requests before entry `index`: pending, the first
/// failure, or success.
extern "system" fn status_result(this: Array, index: u32) -> HRESULT {
    // SAFETY: an array we created and the title still holds.
    let entries = &unsafe { &*this }.state.entries;
    entries
        .get(index as usize)
        .map_or(E_INVALIDARG, |e| e.load(Ordering::Acquire))
}

/// The title polls this (entry 0, a `Sleep(1)` loop) and never
/// reads the result itself.
extern "system" fn is_complete(this: Array, index: u32) -> bool {
    let done = status_result(this, index) != E_PENDING;
    if done && stream_log::on() {
        // SAFETY: as above.
        let written = &unsafe { &*this }.state.written;
        if let Some(at) = written.get(index as usize).map(|w| w.swap(0, Ordering::Relaxed)).filter(|&at| at != 0) {
            stream_log::line(format_args!("P\t{:x}\t{at}\t{}", this as usize, stream_log::now()));
        }
    }
    done
}

static STATUS_VTABLE: Methods<5> = Methods([
    missing::<0> as *const (),
    add_ref_instance::<StatusArray> as *const (),
    release::<StatusArray> as *const (),
    is_complete as *const (),   // 0x18
    status_result as *const (), // 0x20
]);

// Queues.

/// A queue object: its lane in the scheduler.
struct Queue {
    id: u64,
}

impl Drop for Queue {
    fn drop(&mut self) {
        close_lane(self.id);
    }
}

type QueueRef = *const Instance<Queue>;

/// Every queue's requests, run by a pool of workers.
struct Scheduler {
    lanes: Mutex<Lanes>,
    /// Requests to start, or staging space freed.
    work: Condvar,
    /// A request finished (for full queues and `close`).
    finished: Condvar,
}

/// Priority weights per class (low, normal, high and real-time), as the
/// console's: about 10x per level, counted against request sizes.
const COST: [u64; 3] = [100, 10, 1];
/// The console's default staging buffer.
const STAGING: u64 = 32 << 20;

struct Lanes {
    lanes: HashMap<u64, Lane>,
    next_id: u64,
    /// Submission order over all queues.
    next_seq: u64,
    /// Bytes of staging held by running requests, and the limit.
    staged: u64,
    staging: u64,
    /// A start waited for staging space since the last finish.
    starved: bool,
    /// Weighted round robin: each class's virtual time (bytes × cost), and
    /// the time of the last start; within a class, the lane clock of the
    /// last start.
    clock: [u64; 3],
    now: u64,
    lane_now: [u64; 3],
    /// Since the last debug summary: requests, bytes written, time spent
    /// running them.
    done: (u64, u64, std::time::Duration),
    refused: u64,
    /// BCPack bytes written and time spent on them.
    bcpack: (u64, std::time::Duration),
    since: Option<std::time::Instant>,
}

/// A queue's requests in the scheduler.
struct Lane {
    class: usize,
    capacity: usize,
    /// Bytes started, for round robin among the lanes of a class.
    clock: u64,
    /// Enqueued, not yet submitted.
    unsubmitted: Vec<Command>,
    /// Submitted, by sequence number: reads not started, status entries
    /// not written, reads running, and failures not yet reported.
    reads: VecDeque<(u64, Read)>,
    statuses: VecDeque<(u64, Signal)>,
    running: BTreeSet<u64>,
    failures: BTreeMap<u64, HRESULT>,
    closed: bool,
    /// The queue has the auto-submit-disabled option; only looked at with
    /// `VICTORY_DSTORAGE_EXPLICIT=1` ([`explicit_on`]). Nothing in a real
    /// run sets it (`create_queue` is disconnected); tests do.
    auto_submit_disabled: bool,
    /// The description the queue was created with, as `Query1` reports it
    /// (the name pointer stays the title's).
    desc: QueueDesc,
}

// SAFETY: requests point into title memory and our own objects, which stay
// valid until the title has seen them complete; status arrays count their
// references atomically.
unsafe impl Send for Lane {}

/// A read a worker runs.
struct Job {
    lane: u64,
    seq: u64,
    request: Request,
    note: Note,
    staging: u64,
    /// The file the read is of, held until the worker has read it
    /// ([`FileHold`]; none with the switch off or a memory source).
    file: Option<FileHold>,
}

// SAFETY: as for `Lane`.
unsafe impl Send for Job {}

victory_core::launch_var!("VICTORY_DSTORAGE_PRIORITY", "", "DirectStorage workers at below-normal priority (below; unset: normal)");

/// The scheduler, with its workers started on first use; `None` if not
/// even one worker could start.
fn scheduler() -> Option<&'static Scheduler> {
    static SCHEDULER: OnceLock<Option<Scheduler>> = OnceLock::new();
    static STARTED: std::sync::Once = std::sync::Once::new();
    let scheduler = SCHEDULER
        .get_or_init(|| {
            Some(Scheduler {
                lanes: Mutex::new(Lanes {
                    lanes: HashMap::new(),
                    next_id: 0,
                    next_seq: 0,
                    staged: 0,
                    staging: STAGING,
                    starved: false,
                    clock: [0; 3],
                    now: 0,
                    lane_now: [0; 3],
                    done: Default::default(),
                    refused: 0,
                    bcpack: Default::default(),
                    since: None,
                }),
                work: Condvar::new(),
                finished: Condvar::new(),
            })
        })
        .as_ref()?;
    STARTED.call_once(|| {
        let workers = std::thread::available_parallelism().map_or(4, |n| n.get());
        // `VICTORY_DSTORAGE_PRIORITY=below`: workers below normal, behind the
        // frame threads. `VICTORY_DSTORAGE_BOOST_MS` ([`boost_ms`]) lifts them
        // again while requests wait, and works only from this base.
        let below = std::env::var("VICTORY_DSTORAGE_PRIORITY").is_ok_and(|v| v.trim() == "below");
        let rt_count = if below { rt_workers() } else { 0 };
        let started = (0..workers)
            .filter(|i| {
                std::thread::Builder::new()
                    .name(format!("dstorage {i}"))
                    .spawn(move || {
                        // Only move plain workers to E-cores when real-time queues have dedicated workers.
                        if rt_count > 0 {
                            victory_gpu::keep_background_thread("dstorage");
                        }
                        let mut priority = 0;
                        if below {
                            use windows_sys::Win32::System::Threading::{
                                GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
                            };
                            priority = THREAD_PRIORITY_BELOW_NORMAL;
                            // SAFETY: the pseudo-handle of the calling thread.
                            unsafe { SetThreadPriority(GetCurrentThread(), priority) };
                        }
                        work(scheduler, priority, false)
                    })
                    .is_ok()
            })
            .count();
        // `VICTORY_DSTORAGE_RT_WORKERS`: workers of the real-time queues'
        // own, at normal priority from the start, beside the others.
        let reserved = (0..rt_count)
            .filter(|i| {
                std::thread::Builder::new()
                    .name(format!("dstorage real-time {i}"))
                    .spawn(move || work(scheduler, 0, true))
                    .is_ok()
            })
            .count();
        victory_gpu::stream_trace::fix::set(victory_gpu::stream_trace::fix::RT_WORKERS, reserved as u64);
        if rt_workers() > 0 && !below {
            tracing::info!("dstorage: VICTORY_DSTORAGE_RT_WORKERS has no effect without VICTORY_DSTORAGE_PRIORITY=below (every worker is at normal priority)");
        }
        tracing::info!(workers = started, below, boost_ms = boost_ms(), reserved, "dstorage: workers");
    });
    Some(scheduler)
}

impl Scheduler {
    fn lock(&self) -> MutexGuard<'_, Lanes> {
        self.lanes.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// The walls trace (`VICTORY_WALLS_TRACE`): 0 or unset: off; 1: a line for
/// every read request that fails, with its file; 2: for every request (the
/// list of a launch's reads, by file and offset, is what a launch with the
/// first room's walls and one without are compared by).
fn walls_trace() -> u8 {
    static ON: OnceLock<u8> = OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var("VICTORY_WALLS_TRACE").ok().and_then(|v| v.trim().parse::<u8>().ok()).unwrap_or(0)
    })
}

/// The files opened, by the address of our file object, with their paths
/// (for the walls trace: a request names its file by that address).
static WALLS_FILES: Mutex<Vec<(usize, String)>> = Mutex::new(Vec::new());

/// The walls trace's line for a request that is done.
fn walls_request(request: &Request, result: &Result<(), HRESULT>, started: std::time::Instant) {
    let level = walls_trace();
    if level == 0 || (level == 1 && result.is_ok()) {
        return;
    }
    let file = if request.options & MEMORY_SOURCE != 0 {
        "memory".to_string()
    } else {
        let files = WALLS_FILES.lock().unwrap_or_else(|e| e.into_inner());
        let source = request.source as usize;
        files.iter().find(|f| f.0 == source).map_or_else(|| "?".to_string(), |f| f.1.clone())
    };
    let hr = match result {
        Ok(()) => 0,
        Err(hr) => *hr as u32,
    };
    tracing::info!(
        file,
        offset = request.offset,
        source_size = request.source_size,
        destination_size = request.destination_size,
        to_pages = request.options & PAGE_DESTINATION != 0,
        options = format_args!("{:#x}", request.options),
        ms = started.elapsed().as_millis() as u64,
        ok = result.is_ok(),
        hr = format_args!("{hr:#010x}"),
        "walls trace: a read request is done"
    );
}

/// The streaming log (`VICTORY_DSTORAGE_LOG=<file>`): a line for every
/// request (`R`: queue, number, file, offset, source bytes, destination
/// bytes, options, when enqueued, submitted, started, done, result), every
/// status entry written (`S`: array, number, when enqueued, when written),
/// the title's first look at it after (`P`: array, when written, when
/// seen), every file opened (`F`), and each second what the title's mapping
/// calls cost (`M`, `xmem::map_costs`). Times are milliseconds since the
/// Unix epoch.
pub(crate) mod stream_log {
    use super::*;
    use std::io::Write;

    type Log = Mutex<std::io::BufWriter<std::fs::File>>;

    fn log() -> Option<&'static Log> {
        static LOG: OnceLock<Option<Log>> = OnceLock::new();
        LOG.get_or_init(|| {
            let path = std::env::var_os("VICTORY_DSTORAGE_LOG")?;
            let file = std::fs::File::create(&path).ok()?;
            std::thread::spawn(|| {
                loop {
                    std::thread::sleep(std::time::Duration::from_secs(1));
                    if let Some(costs) = super::super::xmem::map_costs() {
                        line(format_args!("M\t{}\t{costs}", now()));
                    }
                    if let Some(log) = log() {
                        let _ = log.lock().unwrap_or_else(|e| e.into_inner()).flush();
                    }
                }
            });
            Some(Mutex::new(std::io::BufWriter::with_capacity(1 << 20, file)))
        })
        .as_ref()
    }

    pub(crate) fn on() -> bool {
        static ON: OnceLock<bool> = OnceLock::new();
        *ON.get_or_init(|| std::env::var_os("VICTORY_DSTORAGE_LOG").is_some())
    }

    /// Milliseconds since the Unix epoch.
    pub(super) fn now() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |t| t.as_millis() as u64)
    }

    pub(super) fn line(text: std::fmt::Arguments) {
        if let Some(log) = log() {
            let _ = writeln!(log.lock().unwrap_or_else(|e| e.into_inner()), "{text}");
        }
    }

    pub(super) fn request(job: &Job, started: std::time::Instant, result: &Result<(), HRESULT>) {
        if !on() {
            return;
        }
        let now = now();
        let ago = |t: Option<std::time::Instant>| now - t.map_or(0, |t| t.elapsed().as_millis() as u64);
        let r = &job.request;
        line(format_args!(
            "R\t{}\t{}\t{:x}\t{}\t{}\t{}\t{:x}\t{}\t{}\t{}\t{now}\t{:x}",
            job.lane,
            job.seq,
            r.source as usize,
            r.offset,
            r.source_size,
            r.destination_size,
            r.options,
            ago(job.note.enqueued),
            ago(job.note.submitted),
            ago(Some(started)),
            result.err().unwrap_or(0)
        ));
    }
}

/// `VICTORY_STREAM_TRACE=1` (`victory_gpu::stream_trace`): a finished
/// request's times and where the title sees its bytes (an address, or each
/// address showing its destination pages), for the request -> texture
/// refresh -> present trace. Log-only.
fn stream_trace_done(job: &Job, started: std::time::Instant) {
    let r = &job.request;
    let len = r.destination_size as usize;
    let ranges = if r.options & PAGE_DESTINATION == 0 {
        vec![(r.destination as usize, len)]
    } else {
        let offset = (r.page_offset & 0xffff) as usize;
        // (The list as it is now, with no wait: the write used it.)
        super::xmem::shown_at(&read_list(r.destination.cast(), offset, len), offset, len)
    };
    victory_gpu::stream_trace::request_done(job.note.enqueued, job.note.submitted, started, &ranges);
}

victory_core::launch_var!("VICTORY_DSTORAGE_BOOST_MS", "0", "A request waiting this many ms lifts the DirectStorage workers from their low priority (0: never)");

/// How long a request may wait for a worker before the workers leave their
/// low priority (`VICTORY_DSTORAGE_BOOST_MS=<ms>`, 16 is a frame; unset or 0:
/// never, as before). Only for workers below normal
/// (`VICTORY_DSTORAGE_PRIORITY=below`): the low priority keeps the frame's
/// threads ahead of the unpacking, but on a processor the frame keeps busy it
/// starves the streaming (requests waited 61 ms at the 90th percentile and
/// 618 ms at most, with 11 of 12 workers preempted). While requests wait
/// longer than this, a worker runs at normal priority; it goes back down once
/// they wait less than a quarter.
fn boost_ms() -> u64 {
    static MS: OnceLock<u64> = OnceLock::new();
    *MS.get_or_init(|| std::env::var("VICTORY_DSTORAGE_BOOST_MS").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(0))
}

victory_core::launch_var!("VICTORY_DSTORAGE_RT_WORKERS", "0", "Workers of their own for real-time DirectStorage queues, 1 to 8 (with VICTORY_DSTORAGE_PRIORITY=below)");

/// Stream fix 4: workers of their own for the real-time queues
/// (`VICTORY_DSTORAGE_RT_WORKERS=<n>`, 1 to 8, 2 to 4 meant; unset or 0:
/// none, as before). Only with `VICTORY_DSTORAGE_PRIORITY=below`: they run
/// at normal priority from the start and take requests of real-time queues
/// alone, beside the workers below normal (which take every queue's, and
/// are lifted by [`boost_ms`] only after one has taken a request that
/// waited). The console (real-time queues): a submit on a real-time queue sends its requests to
/// the hardware at once, with no heartbeat between the stages; the title's
/// streaming queues are all real-time.
fn rt_workers() -> usize {
    static N: OnceLock<usize> = OnceLock::new();
    *N.get_or_init(|| {
        std::env::var("VICTORY_DSTORAGE_RT_WORKERS").ok().and_then(|v| v.trim().parse::<usize>().ok()).unwrap_or(0).min(8)
    })
}

/// Whether a worker at the `boosted` state runs at normal priority for a
/// request that waited `waited` ms ([`boost_ms`] `boost`).
fn boost_wanted(boost: u64, waited: u64, boosted: bool) -> bool {
    boost > 0 && (waited >= boost || boosted && waited.saturating_mul(4) >= boost)
}

/// Times a worker went up to normal priority for waiting requests, and the
/// most a request waited for a worker (ms), since the last 5-second line.
static BOOSTS: AtomicU64 = AtomicU64::new(0);
static MOST_WAITED: AtomicU64 = AtomicU64::new(0);

/// A worker: runs the next read of the most deserving queue (`realtime`:
/// of a real-time queue, [`rt_workers`]).
fn work(scheduler: &'static Scheduler, base: i32, realtime: bool) {
    let mut lanes = scheduler.lock();
    let mut boosted = false;
    loop {
        let Some(mut job) = lanes.start_in(realtime) else {
            lanes = scheduler.work.wait(lanes).unwrap_or_else(|e| e.into_inner());
            continue;
        };
        drop(lanes);
        if realtime {
            victory_gpu::stream_trace::fix::add(victory_gpu::stream_trace::fix::RT_JOBS, 1);
        }
        let boost = boost_ms();
        if boost > 0 && base < 0 {
            let waited = job.note.submitted.map_or(0, |t| t.elapsed().as_millis() as u64);
            MOST_WAITED.fetch_max(waited, Ordering::Relaxed);
            let want = boost_wanted(boost, waited, boosted);
            if want != boosted {
                boosted = want;
                if want {
                    BOOSTS.fetch_add(1, Ordering::Relaxed);
                }
                use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority};
                // SAFETY: this thread's own priority.
                unsafe { SetThreadPriority(GetCurrentThread(), if want { 0 } else { base }) };
            }
        }
        let started = std::time::Instant::now();
        let traced = Traced::start(&job);
        let reading = victory_gpu::timeline::span("streaming: a request");
        let result = execute(&job.request);
        reading.end();
        walls_request(&job.request, &result, started);
        stream_log::request(&job, started, &result);
        if result.is_ok() && victory_gpu::stream_trace::on() {
            stream_trace_done(&job, started);
        }
        if let Some(traced) = traced {
            traced.end(&job, &result);
        }
        // Done with the file: if the title has released it, it closes here,
        // not under the lock.
        drop(job.file.take());
        lanes = scheduler.lock();
        lanes.finish(&job, result);
        lanes.count(&job, started);
        if std::mem::take(&mut lanes.starved) {
            scheduler.work.notify_all();
        }
        scheduler.finished.notify_all();
    }
}

impl Lanes {
    /// Counts a finished request; every 5 s a debug line sums them up.
    fn count(&mut self, job: &Job, started: std::time::Instant) {
        let (requests, bytes, busy) = &mut self.done;
        *requests += 1;
        *bytes += u64::from(job.request.destination_size);
        *busy += started.elapsed();
        if job.request.options & BCPACK != 0 {
            self.bcpack.0 += u64::from(job.request.destination_size);
            self.bcpack.1 += started.elapsed();
        }
        let since = *self.since.get_or_insert(started);
        let elapsed = since.elapsed();
        if elapsed.as_secs() >= 5 {
            let waiting: usize = self.lanes.values().map(|l| l.reads.len()).sum();
            let reading = READING.swap(0, Ordering::Relaxed) as f64 / 1e9;
            tracing::debug!(
                requests = *requests,
                mb_per_s = format_args!("{:.1}", *bytes as f64 / elapsed.as_secs_f64() / 1e6),
                busy_workers = format_args!("{:.2}", busy.as_secs_f64() / elapsed.as_secs_f64()),
                reading_workers = format_args!("{:.2}", reading / elapsed.as_secs_f64()),
                staging_waits = std::mem::take(&mut self.refused),
                bcpack_mb = self.bcpack.0 / 1_000_000,
                bcpack_workers = format_args!("{:.2}", self.bcpack.1.as_secs_f64() / elapsed.as_secs_f64()),
                waiting,
                "dstorage: last {:.1} s",
                elapsed.as_secs_f64()
            );
            if boost_ms() > 0 {
                tracing::info!(
                    boosts = BOOSTS.swap(0, Ordering::Relaxed),
                    most_waited_ms = MOST_WAITED.swap(0, Ordering::Relaxed),
                    "dstorage: workers leaving low priority for waiting requests"
                );
            }
            self.done = Default::default();
            self.bcpack = Default::default();
            self.since = None;
        }
    }

    /// Starts the next read of the class with the least virtual time, from
    /// its lane that has started the fewest bytes, if the staging buffer
    /// has room for it (or nothing else holds any).
    #[cfg(test)]
    fn start(&mut self) -> Option<Job> {
        self.start_in(false)
    }

    /// [`Lanes::start`]; `realtime`: among the real-time queues alone
    /// ([`rt_workers`]).
    fn start_in(&mut self, realtime: bool) -> Option<Job> {
        let busy = || self.lanes.iter().filter(|(_, l)| !l.reads.is_empty() && (!realtime || l.realtime()));
        let (_, class) = busy().map(|(_, l)| (self.clock[l.class], l.class)).min()?;
        let (_, _, id) = busy()
            .filter(|(_, l)| l.class == class)
            .filter_map(|(&id, l)| Some((l.clock, l.reads.front()?.0, id)))
            .min()?;
        let lane = self.lanes.get_mut(&id)?;
        let staging = staging_bytes(&lane.reads.front()?.1.request);
        if self.staged > 0 && self.staged + staging > self.staging {
            self.starved = true;
            self.refused += 1;
            return None;
        }
        let (seq, Read { request, note, file }) = lane.reads.pop_front()?;
        lane.running.insert(seq);
        self.staged += staging;
        let size = u64::from(request.destination_size.max(request.source_size)).max(1);
        self.now = self.clock[class];
        self.clock[class] += size * COST[class];
        self.lane_now[class] = lane.clock;
        lane.clock += size;
        Some(Job {
            lane: id,
            seq,
            request,
            note,
            staging,
            file,
        })
    }

    fn finish(&mut self, job: &Job, result: Result<(), HRESULT>) {
        self.staged -= job.staging;
        if let Some(lane) = self.lanes.get_mut(&job.lane) {
            lane.running.remove(&job.seq);
            if let Err(hr) = result {
                lane.failures.insert(job.seq, hr);
            }
            lane.flush();
        }
    }

    /// Moves a queue's enqueued commands to the workers; `early` when the
    /// title has not asked for it ([`queue`]).
    fn submit(&mut self, id: u64, early: bool) {
        let Some(class) = self.lanes.get(&id).map(|l| l.class) else {
            return;
        };
        // A class that had nothing waiting starts from now, not from the
        // credit it left behind.
        if !self
            .lanes
            .values()
            .any(|l| l.class == class && !l.reads.is_empty())
        {
            self.clock[class] = self.clock[class].max(self.now);
        }
        let Some(lane) = self.lanes.get_mut(&id) else {
            return;
        };
        if lane.reads.is_empty() {
            lane.clock = lane.clock.max(self.lane_now[class]);
        }
        trace_batch(id, &lane.unsubmitted, early);
        for command in std::mem::take(&mut lane.unsubmitted) {
            let seq = self.next_seq;
            self.next_seq += 1;
            match command {
                Command::Read(mut read) => {
                    read.note.submitted(&read.request, early);
                    lane.reads.push_back((seq, read));
                }
                Command::Status(status) => lane.statuses.push_back((seq, Signal::Status(status))),
                Command::Event(event) => lane.statuses.push_back((seq, Signal::Event(event))),
            }
        }
        lane.flush();
    }
}

impl Lane {
    fn new(priority: i8, capacity: u16) -> Lane {
        Lane {
            class: priority.clamp(-1, 1).wrapping_add(1) as usize,
            capacity: usize::from(capacity),
            clock: 0,
            unsubmitted: Vec::new(),
            reads: VecDeque::new(),
            statuses: VecDeque::new(),
            running: BTreeSet::new(),
            failures: BTreeMap::new(),
            closed: false,
            auto_submit_disabled: false,
            desc: QueueDesc { source_type: 0, capacity, priority, name: std::ptr::null(), options: 0 },
        }
    }

    /// Whether the queue is real-time (priority 2, which the scheduler
    /// weighs as high).
    fn realtime(&self) -> bool {
        self.desc.priority >= 2
    }

    /// Requests and status entries held, submitted or not.
    fn entries(&self) -> usize {
        self.unsubmitted.len() + self.reads.len() + self.statuses.len() + self.running.len()
    }

    /// Writes the status entries whose earlier reads have all finished.
    fn flush(&mut self) {
        while let Some(&(seq, _)) = self.statuses.front() {
            let waiting = self.reads.front().map(|r| r.0);
            if waiting.into_iter().chain(self.running.first().copied()).any(|s| s < seq) {
                return;
            }
            let Some((_, signal)) = self.statuses.pop_front() else {
                return;
            };
            let status = match signal {
                Signal::Status(status) => status,
                // An event reports no result: failures stay for the next
                // status entry. A failed read counts as finished.
                Signal::Event(event) => {
                    event.signal();
                    continue;
                }
            };
            let later = self.failures.split_off(&seq);
            let first = std::mem::replace(&mut self.failures, later)
                .into_values()
                .next();
            if stream_log::on() {
                let at = stream_log::now();
                stream_log::line(format_args!("S\t{:x}\t{seq}\t{}\t{at}", status.array as usize, status.enqueued));
                status.written().store(at, Ordering::Relaxed);
            }
            status
                .entry()
                .store(first.unwrap_or(S_OK), Ordering::Release);
        }
    }
}

/// Staging bytes a request holds while it runs: what it buffers between
/// the file and the destination. Raw reads go straight to their
/// destination, memory sources need none (as on the console).
fn staging_bytes(request: &Request) -> u64 {
    let buffered = request.options & (ZLIB | BCPACK | PAGE_DESTINATION) != 0;
    if buffered && request.options & MEMORY_SOURCE == 0 {
        u64::from(request.source_size)
    } else {
        0
    }
}

/// Ends a queue: what was not started is dropped, and this waits for the
/// reads already running (they write title memory).
fn close_lane(id: u64) {
    let Some(scheduler) = scheduler() else {
        return;
    };
    let mut lanes = scheduler.lock();
    let Some(lane) = lanes.lanes.get_mut(&id) else {
        return;
    };
    lane.closed = true;
    lane.unsubmitted.clear();
    lane.reads.clear();
    // Releases their arrays; pending events are dropped unsignalled (their
    // handle copies closed), like a status that is never written.
    lane.statuses.clear();
    // An enqueue waiting on this queue returns.
    scheduler.finished.notify_all();
    while lanes.lanes.get(&id).is_some_and(|l| !l.running.is_empty()) {
        lanes = scheduler
            .finished
            .wait(lanes)
            .unwrap_or_else(|e| e.into_inner());
    }
    lanes.lanes.remove(&id);
    scheduler.finished.notify_all();
}

/// A read request as the title builds it, 0x48 bytes.
#[repr(C)]
#[derive(Clone, Copy)]
struct Request {
    options: u64,
    /// An address, or with `PAGE_DESTINATION` an array of 64 KiB page
    /// numbers.
    destination: *mut c_void,
    /// With `PAGE_DESTINATION`, the low 16 bits are where in the first page
    /// the destination starts.
    page_offset: u64,
    destination_size: u32,
    /// Our file object, or with `MEMORY_SOURCE` an address.
    source: *const c_void,
    offset: u64,
    source_size: u32,
    /// Compressed size between two decompression stages; unused here.
    intermediate_size: u32,
    /// Matched by cancellation; the title leaves it 0.
    tag: u64,
    name: *const c_char,
}

// Request options.
/// Inflate zlib (RFC 1950) data.
const ZLIB: u64 = 1;
/// Bits 1-4: decode BCPack data of this BC format number (0: none).
const BCPACK: u64 = 0xf << 1;
const PAGE_DESTINATION: u64 = 1 << 21;
const MEMORY_SOURCE: u64 = 1 << 22;
// Bits 5-20 select a further transform, bit 23 a source in physical pages;
// The title's packages need neither, so requests with them fail.

const PAGE: usize = 64 * 1024;

enum Command {
    Read(Read),
    Status(Status),
    Event(Event),
}

/// An entry that is signalled once every request before it has finished.
enum Signal {
    Status(Status),
    Event(Event),
}

/// An enqueued request, and what the trace knows of it.
struct Read {
    request: Request,
    note: Note,
    /// Its file, held until the read is done or dropped.
    file: Option<FileHold>,
}

impl Read {
    fn new(request: Request, note: Note) -> Read {
        Read { request, note, file: FileHold::of(&request) }
    }
}

/// A reference on the file a read is of, so that the title releasing its
/// last one with reads of the file in flight does not free the file under
/// the workers. On the console `IDStorageFileX::Close` waits for the
/// reads of the file, and they complete with its bytes. Only with `VICTORY_DSTORAGE_FILE_HOLD`
/// (live `dstorage_file_hold`); trustno1 #3586.
struct FileHold(*mut Instance<File>);

/// Tests turn the hold on without the live switch.
#[cfg(test)]
static HOLD_FORCED: AtomicBool = AtomicBool::new(false);

fn file_hold_on() -> bool {
    #[cfg(test)]
    if HOLD_FORCED.load(Ordering::Relaxed) {
        return true;
    }
    victory_gpu::dstorage_file_hold()
}

impl FileHold {
    /// The request's file, unless its source is memory (or the switch is off).
    fn of(request: &Request) -> Option<FileHold> {
        FileHold::with(request, file_hold_on())
    }

    fn with(request: &Request, on: bool) -> Option<FileHold> {
        if request.options & MEMORY_SOURCE != 0 || request.source.is_null() || !on {
            return None;
        }
        let file = request.source.cast::<Instance<File>>().cast_mut();
        add_ref_instance(file);
        Some(FileHold(file))
    }
}

impl Drop for FileHold {
    fn drop(&mut self) {
        release(self.0);
    }
}

/// The streaming trace (`VICTORY_DSTORAGE_TRACE`): 0 or unset: off; 1: a
/// line for every batch, and for every request whose page list, or whose
/// pages' mapping, changed when it should not have, or whose bytes another
/// running request writes too; 2: a line for every request.
fn trace() -> u8 {
    static ON: OnceLock<u8> = OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var("VICTORY_DSTORAGE_TRACE").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(0)
    })
}

/// When a request was enqueued and submitted, and what its page list held
/// then (a hash; 0 without a list). Only filled in for the trace, but for
/// `early`.
#[derive(Clone, Copy, Default)]
struct Note {
    enqueued: Option<std::time::Instant>,
    at_enqueue: u64,
    submitted: Option<std::time::Instant>,
    at_submit: u64,
    /// Started before the title's submit.
    early: bool,
}

impl Note {
    fn enqueued(request: &Request) -> Note {
        match trace() {
            0 if stream_log::on() || victory_gpu::stream_trace::on() => {
                Note { enqueued: Some(std::time::Instant::now()), ..Note::default() }
            }
            0 => Note::default(),
            _ => Note {
                enqueued: Some(std::time::Instant::now()),
                at_enqueue: list_hash(request),
                ..Note::default()
            },
        }
    }

    fn submitted(&mut self, request: &Request, early: bool) {
        self.early = early;
        if trace() > 0 || stream_log::on() || boost_ms() > 0 || victory_gpu::stream_trace::on() {
            self.submitted = Some(std::time::Instant::now());
        }
        if trace() > 0 {
            self.at_submit = list_hash(request);
        }
    }
}

/// A hash of the page numbers a request's list holds now; 0 without one.
fn list_hash(request: &Request) -> u64 {
    list_of(request).map_or(0, |pages| {
        // FNV-1a; never 0.
        pages.iter().fold(0xcbf2_9ce4_8422_2325_u64, |h, &p| (h ^ p as u64).wrapping_mul(0x100_0000_01b3)) | 1
    })
}

/// The page numbers a request's list holds now.
fn list_of(request: &Request) -> Option<Vec<usize>> {
    (request.options & PAGE_DESTINATION != 0 && !request.destination.is_null()).then(|| {
        let (offset, len) = Traced::bytes(request);
        read_list(request.destination.cast(), offset, len)
    })
}

/// The trace's line for a batch: how much of it goes to pages, and how many
/// of those lists the title filled in since it enqueued them (its protocol:
/// most of them; a batch started `early` runs on what they held before).
fn trace_batch(queue: u64, commands: &[Command], early: bool) {
    if trace() == 0 {
        return;
    }
    let reads = || {
        commands.iter().filter_map(|c| match c {
            Command::Read(read) => Some(read),
            Command::Status(_) | Command::Event(_) => None,
        })
    };
    let (mut to_pages, mut filled, mut empty) = (0, 0, 0);
    for read in reads().filter(|r| r.request.options & PAGE_DESTINATION != 0) {
        to_pages += 1;
        filled += usize::from(list_hash(&read.request) != read.note.at_enqueue);
        empty += usize::from(list_of(&read.request).is_some_and(|l| l.contains(&0)));
    }
    tracing::info!(
        queue,
        early,
        commands = commands.len(),
        to_pages,
        lists_filled_since_enqueued = filled,
        lists_not_filled = empty,
        oldest_ms = reads().next().and_then(|r| r.note.enqueued).map_or(0, |t| t.elapsed().as_millis() as u64),
        "dstorage trace: a batch"
    );
}

/// The bytes of pages that running requests write, for the trace: by page
/// number, the request and its bytes in the page.
type Writers = HashMap<usize, Vec<(u64, usize, usize)>>;
static WRITERS: Mutex<Option<Writers>> = Mutex::new(None);

/// A running request in the trace.
struct Traced {
    pages: Vec<usize>,
    at_start: u64,
    shown: Vec<(usize, usize)>,
}

impl Traced {
    fn start(job: &Job) -> Option<Traced> {
        if trace() == 0 {
            return None;
        }
        let at_start = list_hash(&job.request);
        let pages = list_of(&job.request).unwrap_or_default();
        let (offset, len) = Traced::bytes(&job.request);
        {
            let mut writers = WRITERS.lock().unwrap_or_else(|e| e.into_inner());
            let writers = writers.get_or_insert_with(Writers::new);
            for (i, &page) in pages.iter().enumerate().filter(|(_, p)| **p != 0) {
                let from = offset.max(i * PAGE) - i * PAGE;
                let to = (offset + len).min((i + 1) * PAGE) - i * PAGE;
                let others = writers.entry(page).or_default();
                for &(other, a, b) in others.iter().filter(|&&(_, a, b)| a < to && from < b) {
                    tracing::warn!(
                        page,
                        from,
                        to,
                        seq = job.seq,
                        other,
                        other_from = a,
                        other_to = b,
                        "dstorage trace: two running requests write the same bytes of a page"
                    );
                }
                others.push((job.seq, from, to));
            }
        }
        let shown = super::xmem::pages_shown(&pages, offset, len);
        Some(Traced { pages, at_start, shown })
    }

    /// Where in its first page a request's destination starts, and its size.
    fn bytes(request: &Request) -> (usize, usize) {
        ((request.page_offset & 0xffff) as usize, request.destination_size as usize)
    }

    fn end(self, job: &Job, result: &Result<(), HRESULT>) {
        let (offset, len) = Traced::bytes(&job.request);
        let at_end = list_hash(&job.request);
        let moved = super::xmem::pages_shown(&self.pages, offset, len) != self.shown;
        {
            let mut writers = WRITERS.lock().unwrap_or_else(|e| e.into_inner());
            let writers = writers.get_or_insert_with(Writers::new);
            for page in &self.pages {
                if let Some(others) = writers.get_mut(page) {
                    others.retain(|w| w.0 != job.seq);
                    if others.is_empty() {
                        writers.remove(page);
                    }
                }
            }
        }
        let note = &job.note;
        // A request of the title's submit: its list is filled in by then,
        // and stays.
        let late = note.at_submit != self.at_start || self.at_start != at_end;
        if trace() < 2 && !late && !moved && !note.early && result.is_ok() {
            return;
        }
        let since = |t: Option<std::time::Instant>| t.map_or(0, |t| t.elapsed().as_millis() as u64);
        tracing::info!(
            seq = job.seq,
            queue = job.lane,
            early = note.early,
            list = format_args!("{:p}", job.request.destination),
            page_offset = job.request.page_offset,
            size = len,
            enqueued_ms_ago = since(note.enqueued),
            submitted_ms_ago = since(note.submitted),
            at_enqueue = format_args!("{:016x}", note.at_enqueue),
            at_submit = format_args!("{:016x}", note.at_submit),
            at_start = format_args!("{:016x}", self.at_start),
            at_end = format_args!("{at_end:016x}"),
            list_changed_late = late,
            mapping_changed = moved,
            first_page = self.pages.first().copied().unwrap_or(0),
            ok = result.is_ok(),
            "dstorage trace: a request"
        );
    }
}

/// A status entry to write, holding a reference on its array.
struct Status {
    array: Array,
    index: u32,
    /// For the log.
    enqueued: u64,
}

impl Drop for Status {
    fn drop(&mut self) {
        release(self.array);
    }
}

impl Status {
    fn entry(&self) -> &AtomicI32 {
        // SAFETY: we hold a reference; the index was checked when enqueued.
        &unsafe { &*self.array }.state.entries[self.index as usize]
    }

    fn written(&self) -> &AtomicU64 {
        // SAFETY: as above.
        &unsafe { &*self.array }.state.written[self.index as usize]
    }
}

/// A set-event entry: our own copy of the title's event handle.
struct Event {
    handle: *mut c_void,
}

// SAFETY: a kernel handle, usable from any thread.
unsafe impl Send for Event {}

impl Event {
    /// Copies the handle into this process (same access). `None` for a null
    /// or invalid handle.
    fn copy_of(handle: *mut c_void) -> Option<Event> {
        use windows_sys::Win32::Foundation::{DUPLICATE_SAME_ACCESS, DuplicateHandle};
        use windows_sys::Win32::System::Threading::GetCurrentProcess;
        if handle.is_null() {
            return None;
        }
        let mut copy = std::ptr::null_mut();
        // SAFETY: duplicating within this process; a bad handle just fails.
        let ok = unsafe {
            let me = GetCurrentProcess();
            DuplicateHandle(me, handle, me, &mut copy, 0, 0, DUPLICATE_SAME_ACCESS)
        };
        (ok != 0 && !copy.is_null()).then_some(Event { handle: copy })
    }

    /// Sets the event; called once the writes of every request before it
    /// are done and noted (the workers' own steps, before they finish).
    fn signal(&self) {
        use windows_sys::Win32::System::Threading::SetEvent;
        // SAFETY: our own copy of the handle.
        if unsafe { SetEvent(self.handle) } != 0 {
            bump(&COUNTERS.events_signalled);
        } else {
            bump(&COUNTERS.events_lost);
            tracing::warn!(error = %std::io::Error::last_os_error(), "dstorage: SetEvent failed");
        }
    }
}

impl Drop for Event {
    fn drop(&mut self) {
        // SAFETY: our own copy.
        unsafe { windows_sys::Win32::Foundation::CloseHandle(self.handle) };
    }
}

extern "system" fn enqueue_request(this: QueueRef, request: *const Request) {
    // SAFETY: the title passes its request (null tolerated).
    let Some(&request) = (unsafe { request.as_ref() }) else {
        return;
    };
    let note = Note::enqueued(&request);
    queue(this, Command::Read(Read::new(request, note)));
}

extern "system" fn enqueue_status(this: QueueRef, array: Array, index: u32) {
    // SAFETY: the title passes an array we created (null tolerated).
    let Some(entries) = (unsafe { array.as_ref() }).map(|a| &a.state.entries) else {
        return;
    };
    let Some(entry) = entries.get(index as usize) else {
        tracing::warn!(index, "dstorage: status entry out of range");
        return;
    };
    entry.store(E_PENDING, Ordering::Release);
    add_ref_instance(array);
    let enqueued = stream_log::now();
    queue(this, Command::Status(Status { array, index, enqueued }));
}

/// Whether a queue submits itself once half of it is enqueued
/// (`VICTORY_DSTORAGE_HALF=1`), as DirectStorage for the PC does and as ours
/// did. The title's batches (up to 4,095 requests, in queues of 4,159) hold
/// more than half now and then, and it maps the pages they go to and fills
/// in their page lists in its own submit, after it has enqueued them all
/// (image +0xe88f0: the batch's mapping list first, at +0xf2c470, which
/// writes the page lists at +0x55aa6a0; then the status entry; then our
/// submit). So 2,079 requests, three or four times a load, ran on lists of
/// page 0, or, worse, of the pages the addresses had shown before: their
/// data went into whatever those pages belonged to by then, and the pages it
/// was for stayed as they were.
fn half_submits() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_DSTORAGE_HALF").is_some_and(|v| v == "1"))
}

victory_core::launch_var!("VICTORY_DSTORAGE_EXPLICIT", "0", "DirectStorage queues with auto-submit off wait for the title's Submit (1)");

/// Whether queues with the auto-submit-disabled option are honoured
/// (`VICTORY_DSTORAGE_EXPLICIT=1`, read at launch, default off): such a queue
/// starts nothing before the title's `Submit`, and a full one waits for it
/// (the title calls it from another thread) instead of submitting itself.
/// Queues without the option are not affected at all (they behave as with 0,
/// whatever `VICTORY_DSTORAGE_HALF` says). No queue created in a real run has
/// the option, so the switch changes nothing there.
fn explicit_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_DSTORAGE_EXPLICIT").is_some_and(|v| v == "1"))
}

victory_core::launch_var!("VICTORY_DSTORAGE_EVENTS", "0", "DirectStorage set-event entries can be enqueued (1)");

/// Whether a set-event entry can be enqueued (`VICTORY_DSTORAGE_EVENTS=1`,
/// read at launch, default off).
fn events_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_DSTORAGE_EVENTS").is_some_and(|v| v == "1"))
}

/// How long a full explicit queue waits for the title's `Submit` before it
/// submits itself (our choice, not the console's: there the thread waits for
/// good, so a title that submits from the enqueuing thread would hang the
/// whole emulator instead).
const STALL_RESCUE: std::time::Duration = std::time::Duration::from_secs(30);

/// Low-volume counters of the two switches.
struct Counters {
    /// Commands that sat enqueued until a `Submit` released them.
    held: AtomicU64,
    submits: AtomicU64,
    /// Enqueues that had to wait for room.
    capacity_waits: AtomicU64,
    /// Full queues that submitted themselves.
    rescues: AtomicU64,
    events_queued: AtomicU64,
    events_signalled: AtomicU64,
    /// Events that could not be copied or set.
    events_lost: AtomicU64,
}

static COUNTERS: Counters = Counters {
    held: AtomicU64::new(0),
    submits: AtomicU64::new(0),
    capacity_waits: AtomicU64::new(0),
    rescues: AtomicU64::new(0),
    events_queued: AtomicU64::new(0),
    events_signalled: AtomicU64::new(0),
    events_lost: AtomicU64::new(0),
};

fn bump(counter: &AtomicU64) {
    counter.fetch_add(1, Ordering::Relaxed);
}

/// Logs the counters every 64 submits, when a switch is on.
fn log_counters() {
    if !(explicit_on() || events_on()) || COUNTERS.submits.load(Ordering::Relaxed) % 64 != 0 {
        return;
    }
    let get = |c: &AtomicU64| c.load(Ordering::Relaxed);
    tracing::debug!(
        held = get(&COUNTERS.held),
        submits = get(&COUNTERS.submits),
        capacity_waits = get(&COUNTERS.capacity_waits),
        rescues = get(&COUNTERS.rescues),
        events_queued = get(&COUNTERS.events_queued),
        events_signalled = get(&COUNTERS.events_signalled),
        events_lost = get(&COUNTERS.events_lost),
        "dstorage: explicit submit and event counters"
    );
}

/// What an enqueue finds on its queue.
#[derive(Debug, PartialEq, Eq)]
enum Room {
    Closed,
    Free,
    /// Full of commands nobody submitted, with nothing running: submit them
    /// (today's rescue).
    SubmitSelf,
    /// Full: wait for requests to finish.
    Wait,
    /// A full queue with the auto-submit-disabled option (honoured) and
    /// commands nobody submitted, nothing running: wait for the title's
    /// `Submit` (from another thread).
    WaitSubmit,
}

impl Lanes {
    fn room(&self, id: u64, explicit: bool) -> Room {
        let Some(lane) = self.lanes.get(&id).filter(|l| !l.closed) else {
            return Room::Closed;
        };
        // One slot stays free, as the console's count of empty slots says.
        if lane.entries() + 1 < lane.capacity.max(2) {
            return Room::Free;
        }
        let stuck = !lane.unsubmitted.is_empty() && lane.reads.is_empty() && lane.running.is_empty();
        if !stuck {
            Room::Wait
        } else if explicit && lane.auto_submit_disabled {
            Room::WaitSubmit
        } else {
            Room::SubmitSelf
        }
    }

    /// After a command was added: submits a queue that may submit itself
    /// once enough was enqueued: only `half` (`VICTORY_DSTORAGE_HALF`, at
    /// half), as before, for every queue; the one change is that a queue with
    /// the auto-submit-disabled option never does when `explicit`. (The
    /// public "more than half" automatic submission is not implemented: it
    /// sent data to the wrong pages, see [`half_submits`].)
    fn auto_submit(&mut self, id: u64, explicit: bool, half: bool) -> bool {
        let Some(lane) = self.lanes.get(&id) else {
            return false;
        };
        let held = lane.unsubmitted.len();
        let due = half
            && !(explicit && lane.auto_submit_disabled)
            && held >= (lane.capacity / 2).max(1);
        if due {
            self.submit(id, true);
        }
        due
    }
}

/// Adds a command to the queue; blocks while the queue is full. A queue
/// that is full of commands nobody submitted submits itself, since nothing
/// else could make room (but not one with the auto-submit-disabled option
/// when [`explicit_on`]).
fn queue(this: QueueRef, command: Command) {
    queue_with(this, command, explicit_on());
}

fn queue_with(this: QueueRef, command: Command, explicit: bool) {
    // SAFETY: a queue we created and the title still holds.
    let id = unsafe { &*this }.state.id;
    let Some(scheduler) = scheduler() else {
        return;
    };
    let mut lanes = scheduler.lock();
    let mut waiting: Option<std::time::Instant> = None;
    loop {
        match lanes.room(id, explicit) {
            Room::Closed => return, // closed: dropped (a status releases its array)
            Room::Free => break,
            Room::SubmitSelf => {
                tracing::warn!(
                    queue = id,
                    "dstorage: a queue full of commands that are not submitted submits itself"
                );
                bump(&COUNTERS.rescues);
                lanes.submit(id, true);
                scheduler.work.notify_all();
            }
            Room::Wait => {
                waiting.get_or_insert_with(|| {
                    bump(&COUNTERS.capacity_waits);
                    std::time::Instant::now()
                });
                lanes = scheduler.finished.wait(lanes).unwrap_or_else(|e| e.into_inner());
            }
            Room::WaitSubmit => {
                let since = *waiting.get_or_insert_with(|| {
                    bump(&COUNTERS.capacity_waits);
                    std::time::Instant::now()
                });
                let (guard, _) = scheduler
                    .finished
                    .wait_timeout(lanes, std::time::Duration::from_millis(500))
                    .unwrap_or_else(|e| e.into_inner());
                lanes = guard;
                let stuck = lanes.lanes.get(&id).is_some_and(|l| {
                    !l.unsubmitted.is_empty() && l.reads.is_empty() && l.running.is_empty()
                });
                if stuck && since.elapsed() >= STALL_RESCUE {
                    tracing::error!(
                        queue = id,
                        "dstorage: a full queue with auto-submit disabled waited 30 s for a Submit; submitting it"
                    );
                    bump(&COUNTERS.rescues);
                    lanes.submit(id, true);
                    scheduler.work.notify_all();
                    waiting = Some(std::time::Instant::now());
                }
            }
        }
    }
    let Some(lane) = lanes.lanes.get_mut(&id) else {
        return;
    };
    lane.unsubmitted.push(command);
    if lanes.auto_submit(id, explicit, half_submits()) {
        scheduler.work.notify_all();
    }
}

/// The title's submit, where its page lists become valid ([`half_submits`]):
/// the pages are mapped just before, also those under addresses without a
/// list (memory only the CPU sees).
extern "system" fn submit(this: QueueRef) {
    let _called = victory_gpu::timeline::span("the title's DirectStorage Submit");
    // SAFETY: as above.
    let id = unsafe { &*this }.state.id;
    let Some(scheduler) = scheduler() else {
        return;
    };
    let mut lanes = scheduler.lock();
    let pending = lanes.lanes.get(&id).map_or(0, |l| l.unsubmitted.len());
    tracing::debug!(commands = pending, "dstorage: submit");
    COUNTERS.held.fetch_add(pending as u64, Ordering::Relaxed);
    bump(&COUNTERS.submits);
    lanes.submit(id, false);
    scheduler.work.notify_all();
    drop(lanes);
    log_counters();
}

/// The title's `EnqueueSetEvent(handle)`: the event is set once every
/// request enqueued before it has finished (failed ones count). Our own
/// copy of the handle is kept (the docs do not say how long the title's must
/// stay open), closed once set or dropped. Off unless
/// `VICTORY_DSTORAGE_EVENTS=1`. Queue slot 0x60 (`IDStorageQueueX1`).
extern "system" fn enqueue_event(this: QueueRef, handle: *mut c_void) {
    enqueue_event_with(this, handle, events_on());
}

fn enqueue_event_with(this: QueueRef, handle: *mut c_void, on: bool) {
    log_event_use(on);
    if !on {
        tracing::warn!("dstorage: EnqueueSetEvent ignored (VICTORY_DSTORAGE_EVENTS is off)");
        return;
    }
    let Some(event) = Event::copy_of(handle) else {
        bump(&COUNTERS.events_lost);
        tracing::warn!(handle = format_args!("{handle:p}"), "dstorage: EnqueueSetEvent with a handle that cannot be copied; ignored");
        return;
    };
    bump(&COUNTERS.events_queued);
    queue(this, Command::Event(event));
}

/// `IDStorageQueueX2::Query1` (queue slot 0x68): the creation description
/// with its options, the empty slots (one stays reserved) and the entries
/// still needed to trigger auto-submit (half the capacity, at least one).
extern "system" fn query1(this: QueueRef, info: *mut QueueInfo1) {
    if this.is_null() || info.is_null() {
        return;
    }
    // SAFETY: a queue we created; the title passes room for the structure.
    let id = unsafe { &*this }.state.id;
    let Some(scheduler) = scheduler() else {
        return;
    };
    let lanes = scheduler.lock();
    let Some(lane) = lanes.lanes.get(&id) else {
        return;
    };
    let entries = lane.entries();
    let free = lane.capacity.saturating_sub(1).saturating_sub(entries);
    let threshold = (lane.capacity / 2).max(1);
    let out = QueueInfo1 {
        desc: lane.desc,
        empty_slot_count: free.min(usize::from(u16::MAX)) as u16,
        request_count_until_auto_submit: threshold
            .saturating_sub(lane.unsubmitted.len())
            .min(usize::from(u16::MAX)) as u16,
    };
    drop(lanes);
    // SAFETY: see above.
    unsafe { info.write(out) };
}

/// `IDStorageQueueX::Query` (queue slot 0x58): [`query1`] with the base
/// description (no options), 0x20 bytes.
#[repr(C)]
struct QueueInfo {
    desc: BaseQueueDesc,
    empty_slot_count: u16,
    request_count_until_auto_submit: u16,
}

extern "system" fn query(this: QueueRef, info: *mut QueueInfo) {
    if info.is_null() {
        return;
    }
    let mut full = std::mem::MaybeUninit::<QueueInfo1>::zeroed();
    query1(this, full.as_mut_ptr());
    // SAFETY: zeroed or filled by `query1`; all fields are plain data.
    let full = unsafe { full.assume_init() };
    let out = QueueInfo {
        desc: BaseQueueDesc {
            source_type: full.desc.source_type,
            capacity: full.desc.capacity,
            priority: full.desc.priority,
            name: full.desc.name,
        },
        empty_slot_count: full.empty_slot_count,
        request_count_until_auto_submit: full.request_count_until_auto_submit,
    };
    // SAFETY: the title passes room for the structure.
    unsafe { info.write(out) };
}

/// `CancelRequestsWithTag(mask, value)` (queue slot 0x38). The interface
/// lets a cancelled request still complete its read, and a cancelled one
/// counts as no failure: running every request to its end, as here, is one
/// of the allowed outcomes. Logged once.
extern "system" fn cancel_with_tag(_: QueueRef, mask: u64, value: u64) {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        tracing::info!(
            mask = format_args!("{mask:#x}"),
            value = format_args!("{value:#x}"),
            "dstorage: cancel by tag asked (requests run to their end, which the interface allows)"
        );
    });
}

/// `GetErrorEvent` (queue slot 0x48): an event set when a request fails.
/// Failures are reported through the status entries only, so the event
/// (one for all queues, manual reset) is never set.
extern "system" fn error_event(_: QueueRef) -> *mut c_void {
    static EVENT: OnceLock<usize> = OnceLock::new();
    *EVENT.get_or_init(|| {
        // SAFETY: a plain event, never closed (it lives as long as the
        // process, as queues may hand it out at any time).
        unsafe { windows_sys::Win32::System::Threading::CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) as usize }
    }) as *mut c_void
}

/// `RetrieveErrorRecord` (queue slot 0x50): to be called after the error
/// event is set, which it never is: a record of no failures (the count, the
/// first 4 bytes, is 0; the rest describes the first failure only).
extern "system" fn error_record(_: QueueRef, record: *mut u32) {
    if !record.is_null() {
        // SAFETY: the title passes room for the record.
        unsafe { record.write(0) };
    }
}

/// Ends the queue whatever its reference count: what was not started never
/// completes, and this returns once the reads already running have
/// finished. The title calls this, not `Release`.
extern "system" fn close(this: QueueRef) {
    // SAFETY: as above.
    close_lane(unsafe { &*this }.state.id);
}

/// Reads, inflates and/or unpacks, and writes one request.
fn execute(request: &Request) -> Result<(), HRESULT> {
    let options = request.options;
    let fail = |hr: HRESULT, why: &str| {
        tracing::warn!(
            options = format_args!("{options:#x}"),
            offset = request.offset,
            source_size = request.source_size,
            destination_size = request.destination_size,
            intermediate_size = request.intermediate_size,
            tag = request.tag,
            name = text(request.name),
            hr = format_args!("{:#010x}", hr as u32),
            "dstorage: request failed: {why}"
        );
        hr
    };
    if options & !(ZLIB | BCPACK | PAGE_DESTINATION | MEMORY_SOURCE) != 0 {
        return Err(fail(E_NOTIMPL, "unsupported options"));
    }
    if request.source.is_null() || request.destination.is_null() {
        return Err(fail(E_INVALIDARG, "no source or destination"));
    }
    let bc = ((options & BCPACK) >> 1) as u8;
    let size = request.destination_size as usize;
    if options & (ZLIB | BCPACK) == 0 {
        if request.source_size > request.destination_size {
            return Err(fail(E_INVALIDARG, "source larger than destination"));
        }
        let size = request.source_size as usize;
        return into_destination(request, size, |out| read_into(request, out).map(|()| size))
            .map_err(|hr| fail(hr, "copying"));
    }
    let tables = if bc != 0 { Some(bcpack_tables()?) } else { None };
    let source = read_source(request).map_err(|hr| fail(hr, "reading the source"))?;
    // The console's order: zlib first, then BCPack.
    let source = if bc != 0 && options & ZLIB != 0 {
        let mut packed = Scratch::for_overwrite(request.intermediate_size as usize, 1);
        let n = inflate(&source, &mut packed).map_err(|hr| fail(hr, "zlib"))?;
        packed.truncate(n);
        Held::Scratch(packed)
    } else {
        source
    };
    into_destination(request, size, |out| match tables {
        Some(tables) => bcpack::decode(bc, &source, out, tables)
            .map(|()| out.len())
            .map_err(|e| fail(INVALID_DATA, &e.to_string())),
        None => inflate(&source, out).map_err(|hr| fail(hr, "zlib")),
    })?;
    tracing::trace!(
        options = format_args!("{options:#x}"),
        offset = request.offset,
        size,
        "dstorage: request done"
    );
    Ok(())
}

/// Inflates a zlib stream into `out`, returning the bytes written. A stream
/// that ends short of `out` passes: the title's chunks fill it exactly, and
/// nothing says that is required.
fn inflate(source: &[u8], out: &mut [u8]) -> Result<usize, HRESULT> {
    thread_local! {
        static INFLATE: std::cell::RefCell<zlib_rs::Inflate> =
            std::cell::RefCell::new(zlib_rs::Inflate::new(true, 15));
    }
    INFLATE.with_borrow_mut(|state| {
        state.reset(true);
        // `Inflate::decompress` cannot distinguish a valid empty stream from
        // an insufficient buffer when `avail_out == 0`, so use a 1-byte scratch
        // destination and verify `written <= out_len` afterward.
        let out_len = out.len();
        let mut scratch = [0u8; 1];
        let dest = if out_len == 0 { &mut scratch[..] } else { out };
        let (mut in_pos, mut out_pos) = (0usize, 0usize);
        let status = loop {
            match state.decompress(
                &source[in_pos..],
                &mut dest[out_pos..],
                zlib_rs::InflateFlush::NoFlush,
            ) {
                Ok(zlib_rs::Status::StreamEnd) => break Ok(zlib_rs::Status::StreamEnd),
                Ok(zlib_rs::Status::Ok) => {
                    let next_in = state.total_in() as usize;
                    let next_out = state.total_out() as usize;
                    if next_in == in_pos && next_out == out_pos {
                        break Ok(zlib_rs::Status::BufError);
                    }
                    in_pos = next_in;
                    out_pos = next_out;
                }
                other => break other,
            }
        };
        let written = state.total_out() as usize;
        match status {
            Ok(zlib_rs::Status::StreamEnd) if written <= out_len => Ok(written),
            other => {
                tracing::debug!(?other, "dstorage: zlib stream");
                Err(INVALID_DATA)
            }
        }
    })
}

/// The BCPack format's constant tables, parsed once for the process. If
/// they do not parse every BCPack request fails: one warning, then debug.
fn bcpack_tables() -> Result<&'static Tables, HRESULT> {
    static TABLES: OnceLock<Result<Tables, String>> = OnceLock::new();
    static WARNED: AtomicBool = AtomicBool::new(false);
    match TABLES.get_or_init(load_bcpack_tables) {
        Ok(tables) => Ok(tables),
        Err(why) if !WARNED.swap(true, Ordering::Relaxed) => {
            tracing::warn!("dstorage: BCPack requests fail: {why} (more at debug)");
            Err(E_NOTIMPL)
        }
        Err(_) => {
            tracing::debug!("dstorage: BCPack request failed: no tables");
            Err(E_NOTIMPL)
        }
    }
}

/// The tables VIctory ships with.
#[cfg(not(test))]
fn load_bcpack_tables() -> Result<Tables, String> {
    Tables::builtin().map_err(|e| format!("the built-in BCPack tables: {e}"))
}

/// Tests decode streams made against tables of their own, from this folder.
#[cfg(test)]
static BCPACK_DIR: OnceLock<std::path::PathBuf> = OnceLock::new();

#[cfg(test)]
fn use_bcpack_tables(dir: std::path::PathBuf) {
    let _ = BCPACK_DIR.set(dir);
}

#[cfg(test)]
fn load_bcpack_tables() -> Result<Tables, String> {
    let dir = BCPACK_DIR.get().ok_or("no folder set for the test tables")?;
    let bytes = std::fs::read(dir.join("tables.bin")).map_err(|e| e.to_string())?;
    Tables::parse(&bytes).map_err(|e| e.to_string())
}

/// A compressed request's source: borrowed from memory, or read from the
/// file.
fn read_source(request: &Request) -> Result<Held, HRESULT> {
    let size = request.source_size as usize;
    if request.options & MEMORY_SOURCE != 0 {
        // SAFETY: the title's source holds `size` bytes until completion.
        let bytes = unsafe { std::slice::from_raw_parts(request.source.cast(), size) };
        return Ok(Held::Borrowed(bytes));
    }
    // `read_into` fills it whole, or the request fails and it is never read.
    let mut bytes = Scratch::for_overwrite(size, 0);
    read_into(request, &mut bytes)?;
    Ok(Held::Scratch(bytes))
}

/// A compressed request's source or zlib intermediate: borrowed title
/// memory, or a buffer of ours.
enum Held {
    Borrowed(&'static [u8]),
    Scratch(Scratch),
}

impl std::ops::Deref for Held {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        match self {
            Held::Borrowed(bytes) => bytes,
            Held::Scratch(bytes) => bytes,
        }
    }
}

/// The most a worker keeps of one spare buffer.
const SPARE_MAX: usize = 16 << 20;

thread_local! {
    /// A worker's spare buffers: 0 for sources, 1 for zlib intermediates.
    static SPARE: std::cell::RefCell<[Vec<u8>; 2]> = const { std::cell::RefCell::new([Vec::new(), Vec::new()]) };
}

/// Tests turn the reuse on without the live switch.
#[cfg(test)]
static OVERWRITE_FORCED: AtomicBool = AtomicBool::new(false);

fn overwrite_on() -> bool {
    #[cfg(test)]
    if OVERWRITE_FORCED.load(Ordering::Relaxed) {
        return true;
    }
    victory_gpu::dstorage_overwrite()
}

/// A buffer a request writes over whole before it reads any of it (or cuts
/// to what it wrote), kept by its worker for the next request. With
/// `VICTORY_DSTORAGE_OVERWRITE` (live `dstorage_overwrite`) off, or above
/// [`SPARE_MAX`], it is `vec![0; len]` and kept for nothing, as before.
///
/// The spare one is not zeroed first: what it held stays, and only a part
/// past what it held is zeroed (every byte of it was written once, so no
/// memory is read before it is initialized). Same output: the source is
/// filled whole by the read or never read, and the intermediate is cut to the
/// `n` bytes the stream wrote before BCPack reads it. After trustno1 #3607.
struct Scratch {
    bytes: Vec<u8>,
    /// The spare slot it goes back to, if it is kept.
    slot: Option<usize>,
}

impl Scratch {
    fn for_overwrite(len: usize, slot: usize) -> Scratch {
        if len > SPARE_MAX || !overwrite_on() {
            return Scratch { bytes: vec![0; len], slot: None };
        }
        let mut bytes = SPARE.with_borrow_mut(|spare| std::mem::take(&mut spare[slot]));
        bytes.resize(len, 0);
        Scratch { bytes, slot: Some(slot) }
    }
}

impl std::ops::Deref for Scratch {
    type Target = Vec<u8>;
    fn deref(&self) -> &Vec<u8> {
        &self.bytes
    }
}

impl std::ops::DerefMut for Scratch {
    fn deref_mut(&mut self) -> &mut Vec<u8> {
        &mut self.bytes
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if let Some(slot) = self.slot {
            let bytes = std::mem::take(&mut self.bytes);
            // A thread that is ending has no slot to give it back to.
            let _ = SPARE.try_with(|spare| {
                if let Ok(mut spare) = spare.try_borrow_mut() {
                    spare[slot] = bytes;
                }
            });
        }
    }
}

/// Nanoseconds workers spent reading files, for the debug summary.
static READING: AtomicU64 = AtomicU64::new(0);

/// How often a read the host refuses is tried again (about 0.25 s in all).
const READ_RETRIES: u32 = 8;

/// Fills `out` (the source size) from the request's file or memory.
fn read_into(request: &Request, out: &mut [u8]) -> Result<(), HRESULT> {
    if request.options & MEMORY_SOURCE != 0 {
        // SAFETY: the title's source holds `out.len()` bytes until completion.
        out.copy_from_slice(unsafe { std::slice::from_raw_parts(request.source.cast(), out.len()) });
        return Ok(());
    }
    // SAFETY: a file object we created; the title keeps it open.
    let files = &unsafe { &*request.source.cast::<Instance<File>>() }
        .state
        .files;
    let started = std::time::Instant::now();
    let (mut done, mut tries) = (0, 0);
    let result = loop {
        if done == out.len() {
            break Ok(());
        }
        let error = match files.read_at(&mut out[done..], request.offset + done as u64) {
            Ok(0) => break Err(END_OF_FILE),
            Ok(n) => {
                done += n;
                continue;
            }
            Err(error) => error,
        };
        // Title memory the GPU side guards again in the moment between our
        // opening it and the kernel's write fails the read (and a busy host
        // can refuse one): opened again and tried again, since the title
        // never learns of a failed read.
        tracing::warn!(
            %error,
            offset = request.offset,
            size = out.len(),
            done,
            tries,
            "dstorage: a read of the file failed"
        );
        if tries == READ_RETRIES {
            break Err(from_win32(&error));
        }
        std::thread::sleep(std::time::Duration::from_millis(1 << tries));
        tries += 1;
        victory_gpu::kernel_will_write(out.as_ptr() as usize + done, out.len() - done);
    };
    READING.fetch_add(started.elapsed().as_nanos() as u64, Ordering::Relaxed);
    result
}

/// Runs `fill` on the destination's first `len` bytes; `fill` returns how
/// many it produced. GPU-visible destinations are host memory like the
/// rest (GPU address = CPU address), so an address is written in place;
/// physical pages are too when they are consecutive pages of one
/// allocation, and otherwise go through a buffer.
fn into_destination(
    request: &Request,
    len: usize,
    mut fill: impl FnMut(&mut [u8]) -> Result<usize, HRESULT>,
) -> Result<(), HRESULT> {
    if request.options & PAGE_DESTINATION == 0 {
        // Raw reads land through the kernel, which does not fault into the
        // GPU side's guard on title buffers; open them first, and until the
        // bytes are there.
        let writing = victory_gpu::kernel_writing(request.destination as usize, len);
        // SAFETY: the title's destination holds `destination_size` bytes, at
        // least `len`, and nothing else writes it until completion.
        let out = unsafe { std::slice::from_raw_parts_mut(request.destination.cast::<u8>(), len) };
        let filled = fill(out).map(drop);
        drop(writing);
        // Again now that the bytes are there: a texture looked at in between
        // was uploaded without them (`xmem::pages_written`).
        if super::xmem::stream_notice() {
            victory_gpu::kernel_will_write(request.destination as usize, len);
        } else {
            victory_gpu::title_memory_written(request.destination as usize, len, false);
        }
        // `stream_first`: the textures there go first (off: nothing).
        if filled.is_ok() {
            victory_gpu::stream_written(request.destination as usize, len);
        }
        return filled;
    }
    let offset = (request.page_offset & 0xffff) as usize;
    let list = request.destination.cast();
    let mut pages = page_list(list, offset, len);
    // The title sees its destination through the pages its list names: if
    // it names others by the time the data is written, they get it as well.
    // (Said aloud: by the title's protocol a submitted request's list stays
    // as it is.)
    for _ in 0..3 {
        into_pages(&pages, offset, len, &mut fill)?;
        let now = read_list(list, offset, len);
        if now == pages || !super::xmem::pages_known(&now, offset, len) {
            break;
        }
        tracing::warn!(
            list = format_args!("{list:p}"),
            offset,
            len,
            first = pages.first(),
            first_now = now.first(),
            "dstorage: a destination's page list changed during the write; written to its new pages too"
        );
        pages = now;
    }
    Ok(())
}

/// Runs `fill` on `len` bytes of `pages`, from `offset` into the first.
fn into_pages(
    pages: &[usize],
    offset: usize,
    len: usize,
    mut fill: impl FnMut(&mut [u8]) -> Result<usize, HRESULT>,
) -> Result<(), HRESULT> {
    // Consecutive pages of one allocation (the usual case): written in
    // place through one view.
    if let Some(mut window) = super::xmem::page_window(pages, offset, len) {
        let filled = fill(window.bytes()).map(drop);
        super::xmem::pages_written(pages, offset, len);
        return filled;
    }
    let mut data = vec![0; len];
    let n = fill(&mut data)?;
    // A page the title has just made, or a view the host refuses for a moment (commit
    // or address space short while a load maps many at once), can come right a little
    // later: tried again before the request fails (`VICTORY_DSTORAGE_RETRIES`, default 12,
    // about 1.5 s in all).
    static RETRIES: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    let retries = *RETRIES.get_or_init(|| {
        std::env::var("VICTORY_DSTORAGE_RETRIES").ok().and_then(|v| v.parse().ok()).unwrap_or(12)
    });
    let mut written = super::xmem::write_physical(pages, offset, &data[..n]);
    let mut tries = 0;
    while !written && tries < retries {
        std::thread::sleep(std::time::Duration::from_millis((2u64 << tries.min(6)).min(128)));
        tries += 1;
        written = super::xmem::write_physical(pages, offset, &data[..n]);
    }
    if written {
        super::xmem::pages_written(pages, offset, n);
        if tries > 0 {
            tracing::info!(offset, len, tries, "dstorage: a destination's physical pages written after a retry");
        }
        Ok(())
    } else {
        let known = super::xmem::pages_known(pages, offset, len);
        tracing::warn!(known, last_error = std::io::Error::last_os_error().raw_os_error(), "dstorage: retries used up");
        // Said aloud: the title never reads a request's result
        // (it only polls for completion), so a destination left unwritten
        // is a model or texture that silently holds whatever its pages
        // held before.
        tracing::warn!(
            offset,
            len,
            pages = pages.len(),
            "dstorage: a destination's physical pages could not be written (unknown page or a host failure); its request fails"
        );
        Err(E_INVALIDARG)
    }
}

/// The page numbers `list` holds now, one per 64 KiB of destination.
fn read_list(list: *const usize, offset: usize, len: usize) -> Vec<usize> {
    (0..(offset + len).div_ceil(PAGE))
        // SAFETY: the title passes a page number per 64 KiB of
        // destination, which holds at least `len` bytes from `offset`;
        // it may be writing them.
        .map(|i| unsafe { list.add(i).read_volatile() })
        .collect()
}

/// The request's page numbers. A list is the part of the title's own page
/// table (one number per 64 KiB of its address range) that describes the
/// destination, filled in when the title submits the batch, so it is valid
/// here. It is only ever overwritten: an address the title unmapped keeps
/// the number of the page it had, which the title maps elsewhere soon after,
/// so a number the title owns says nothing about whether it is the right
/// one ([`half_submits`]). Page 0 does (an address never mapped yet): a list
/// with a page the title does not own is read again for a while, up to
/// 1.5 s; what it holds then is used as it is.
fn page_list(list: *const usize, offset: usize, len: usize) -> Vec<usize> {
    let mut pages = read_list(list, offset, len);
    if super::xmem::pages_known(&pages, offset, len) {
        return pages;
    }
    // Timed from here: what took long before was the lock on the page table
    // (which the title's mapping calls hold), not the list.
    let started = std::time::Instant::now();
    let mut known = false;
    while !known && started.elapsed().as_millis() < 1500 {
        std::thread::sleep(std::time::Duration::from_millis(1));
        pages = read_list(list, offset, len);
        known = super::xmem::pages_known(&pages, offset, len);
    }
    tracing::warn!(
        ms = started.elapsed().as_millis() as u64,
        known,
        "dstorage: a destination's page list was not filled in yet"
    );
    pages
}

/// Slots by the 2020 order, which the argument shapes at
/// the title's call sites match (0x18, 0x20, 0x30 and 0x40 are called).
static QUEUE_VTABLE: Methods<14> = Methods([
    missing::<0> as *const (),
    add_ref_instance::<Queue> as *const (),
    release::<Queue> as *const (),
    enqueue_request as *const (), // 0x18
    enqueue_status as *const (),  // 0x20
    missing::<5> as *const (),    // 0x28 (2020: fence signal)
    submit as *const (),          // 0x30
    cancel_with_tag as *const (), // 0x38
    close as *const (),           // 0x40
    error_event as *const (),     // 0x48
    error_record as *const (),    // 0x50
    query as *const (),           // 0x58
    enqueue_event as *const (),   // 0x60 (X1: EnqueueSetEvent)
    query1 as *const (),          // 0x68 (X2: Query1)
]);

pub(crate) fn module() -> HleModule {
    HleModule {
        name: "dstorage",
        dlls: &["xcrdapi.dll"],
        exports: vec![hle_export!(DStorageGetFactory)],
    }
}

#[cfg(test)]
mod tests {
    use std::os::windows::ffi::OsStrExt;
    use std::time::{Duration, Instant};

    use super::*;
    use crate::modules::xgameruntime::method;

    fn call<F: Copy>(object: *mut c_void, slot: usize) -> F {
        // SAFETY: every object here starts with the runtime header.
        method(unsafe { &*object.cast::<Object>() }, slot)
    }

    fn factory() -> *mut c_void {
        let mut factory = std::ptr::null_mut();
        assert_eq!(DStorageGetFactory(&FACTORY, &mut factory), S_OK);
        factory
    }

    fn open(path: &std::path::Path) -> *mut c_void {
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        let open: extern "system" fn(*mut c_void, *const u16, *const Guid, Out) -> HRESULT =
            call(factory(), 0x20);
        let mut file = std::ptr::null_mut();
        assert_eq!(
            open(factory(), wide.as_ptr(), std::ptr::null(), &mut file),
            S_OK
        );
        file
    }

    fn status_array(capacity: u32) -> *mut c_void {
        let create: extern "system" fn(
            *mut c_void,
            u32,
            *const c_char,
            *const Guid,
            Out,
        ) -> HRESULT = call(factory(), 0x28);
        let mut array = std::ptr::null_mut();
        let name = c"test".as_ptr();
        assert_eq!(
            create(factory(), capacity, name, std::ptr::null(), &mut array),
            S_OK
        );
        array
    }

    fn new_queue(source_type: u64) -> *mut c_void {
        let create: extern "system" fn(*mut c_void, *const QueueDesc, *const Guid, Out) -> HRESULT =
            call(factory(), 0x50);
        let desc = QueueDesc {
            source_type,
            capacity: 0x80,
            priority: 0,
            name: c"test".as_ptr(),
            options: 1,
        };
        let mut queue = std::ptr::null_mut();
        assert_eq!(create(factory(), &desc, std::ptr::null(), &mut queue), S_OK);
        queue
    }

    fn request(
        options: u64,
        destination: *mut c_void,
        destination_size: usize,
        source: *const c_void,
        offset: u64,
        source_size: usize,
    ) -> Request {
        Request {
            options,
            destination,
            page_offset: 0,
            destination_size: destination_size as u32,
            source,
            offset,
            source_size: source_size as u32,
            intermediate_size: 0,
            tag: 0,
            name: std::ptr::null(),
        }
    }

    fn enqueue(queue: *mut c_void, request: &Request) {
        let f: extern "system" fn(*mut c_void, *const Request) = call(queue, 0x18);
        f(queue, request);
    }

    fn enqueue_status(queue: *mut c_void, array: *mut c_void, index: u32) {
        let f: extern "system" fn(*mut c_void, *mut c_void, u32) = call(queue, 0x20);
        f(queue, array, index);
    }

    fn void(object: *mut c_void, slot: usize) {
        let f: extern "system" fn(*mut c_void) = call(object, slot);
        f(object);
    }

    fn result(array: *mut c_void, index: u32) -> HRESULT {
        let f: extern "system" fn(*mut c_void, u32) -> HRESULT = call(array, 0x20);
        f(array, index)
    }

    /// Polls as the title does, then returns the entry's result.
    fn wait(array: *mut c_void, index: u32) -> HRESULT {
        let done: extern "system" fn(*mut c_void, u32) -> bool = call(array, 0x18);
        let start = Instant::now();
        while !done(array, index) {
            assert!(start.elapsed() < Duration::from_secs(10), "never completed");
            std::thread::sleep(Duration::from_millis(1));
        }
        result(array, index)
    }

    fn file_with(bytes: &[u8]) -> (tempfile::TempDir, *mut c_void) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data.bin");
        std::fs::write(&path, bytes).unwrap();
        let file = open(&path);
        (dir, file)
    }

    fn pattern(n: usize) -> Vec<u8> {
        (0..n).map(|i| (i * 7 + i / 251) as u8).collect()
    }

    #[test]
    fn request_layout_is_the_titles() {
        assert_eq!(size_of::<Request>(), 0x48);
        assert_eq!(std::mem::offset_of!(Request, destination_size), 0x18);
        assert_eq!(std::mem::offset_of!(Request, source), 0x20);
        assert_eq!(std::mem::offset_of!(Request, source_size), 0x30);
        assert_eq!(std::mem::offset_of!(Request, name), 0x40);
        assert_eq!(std::mem::offset_of!(QueueDesc, options), 0x18);
        assert_eq!(size_of::<QueueDesc>(), 0x20);
        assert_eq!(size_of::<QueueInfo1>(), 0x28);
        assert_eq!(size_of::<BaseQueueDesc>(), 0x18);
        assert_eq!(size_of::<QueueInfo>(), 0x20);
        assert_eq!(std::mem::offset_of!(QueueInfo, empty_slot_count), 0x18);
        assert_eq!(std::mem::offset_of!(QueueInfo1, empty_slot_count), 0x20);
    }

    fn compress_zlib(plain: &[u8]) -> Vec<u8> {
        let mut buf = vec![0u8; zlib_rs::compress_bound(plain.len())];
        let (packed, rc) =
            zlib_rs::compress_slice(&mut buf, plain, zlib_rs::DeflateConfig::new(6));
        assert_eq!(rc, zlib_rs::ReturnCode::Ok);
        packed.to_vec()
    }

    #[test]
    fn raw_and_zlib_reads_from_a_file() {
        let plain = pattern(300_000);
        let packed = compress_zlib(&plain);
        let mut contents = plain.clone();
        contents.extend_from_slice(&packed);
        let (_dir, file) = file_with(&contents);
        let (queue, array) = (new_queue(0), status_array(1));

        let mut raw = vec![0u8; 1000];
        let mut inflated = vec![0u8; plain.len()];
        let at = |b: &mut Vec<u8>| b.as_mut_ptr().cast();
        enqueue(queue, &request(0, at(&mut raw), 1000, file, 5000, 1000));
        let offset = plain.len() as u64;
        let zlib = request(
            ZLIB,
            at(&mut inflated),
            plain.len(),
            file,
            offset,
            packed.len(),
        );
        enqueue(queue, &zlib);
        enqueue_status(queue, array, 0);
        assert_eq!(result(array, 0), E_PENDING, "pending until done");
        void(queue, 0x30);
        assert_eq!(wait(array, 0), S_OK);
        assert_eq!(raw, plain[5000..6000]);
        assert_eq!(inflated, plain);
        void(queue, 0x40);
    }

    /// The title releases its last reference right after submitting reads
    /// of the file: they complete with the file's bytes, as on the console,
    /// where the last release waits for them. (#3586's test.)
    #[test]
    fn a_file_released_with_reads_in_flight_is_read() {
        HOLD_FORCED.store(true, Ordering::Relaxed);
        const READS: usize = 8;
        const SIZE: usize = 64 << 10;
        let contents = pattern(READS * SIZE);
        let (_dir, file) = file_with(&contents);
        let (queue, array) = (new_queue(0), status_array(1));
        let mut out = vec![0u8; contents.len()];
        for (i, chunk) in out.chunks_mut(SIZE).enumerate() {
            enqueue(queue, &request(0, chunk.as_mut_ptr().cast(), SIZE, file, (i * SIZE) as u64, SIZE));
        }
        enqueue_status(queue, array, 0);
        void(queue, 0x30);
        let release: extern "system" fn(*mut c_void) -> u32 = call(file, 0x10);
        release(file);
        assert_eq!(wait(array, 0), S_OK);
        assert!(out == contents, "the reads have the file's bytes");
        void(queue, 0x40);
    }

    /// A read holds one reference on its file until it is done or dropped
    /// unrun; with the switch off, none; a memory source, none.
    #[test]
    fn a_read_holds_its_file_only_with_the_switch() {
        let (_dir, file) = file_with(&pattern(4096));
        let refs = || unsafe { &*file.cast::<Instance<File>>() }.refs.load(Ordering::Relaxed);
        let before = refs();
        let mut out = [0u8; 16];
        let r = request(0, out.as_mut_ptr().cast(), 16, file, 0, 16);
        assert!(FileHold::with(&r, false).is_none());
        assert_eq!(refs(), before, "off: the old path takes nothing");
        let mut memory = r;
        memory.options = MEMORY_SOURCE;
        assert!(FileHold::with(&memory, true).is_none());
        let held = FileHold::with(&r, true).expect("a hold");
        assert_eq!(refs(), before + 1);
        drop(held);
        assert_eq!(refs(), before, "dropped: given back");
    }

    /// A spare buffer to write over keeps what it held and zeroes only the
    /// part past it; with the switch off it is zeroed as before.
    #[test]
    fn a_buffer_to_write_over_is_reused_without_zeroing() {
        OVERWRITE_FORCED.store(true, Ordering::Relaxed);
        std::thread::spawn(|| {
            let mut first = Scratch::for_overwrite(100_000, 0);
            assert!(first.iter().all(|&b| b == 0), "the first is new");
            first.fill(0xAB);
            let at = first.as_ptr();
            drop(first);
            let shorter = Scratch::for_overwrite(90_000, 0);
            assert_eq!(shorter.as_ptr(), at, "the same memory");
            assert_eq!(shorter.len(), 90_000);
            assert!(shorter.iter().all(|&b| b == 0xAB), "not zeroed");
            drop(shorter);
            let longer = Scratch::for_overwrite(95_000, 0);
            assert!(longer[..90_000].iter().all(|&b| b == 0xAB), "what it held stays");
            assert!(longer[90_000..].iter().all(|&b| b == 0), "the part past that is zeroed");
            drop(longer);
            let other = Scratch::for_overwrite(95_000, 1);
            assert!(other.iter().all(|&b| b == 0), "the two kinds keep their own");
            let huge = Scratch::for_overwrite(SPARE_MAX + 1, 0);
            assert!(huge.slot.is_none() && huge.iter().all(|&b| b == 0));
        })
        .join()
        .expect("the worker");
    }

    /// The same output with the reuse: requests of different sizes whose
    /// sources are read into buffers that held other bytes, zlib then BCPack
    /// off (source only) and a zlib file source, all equal to the plain bytes.
    #[test]
    fn requests_through_reused_buffers_give_the_same_bytes() {
        OVERWRITE_FORCED.store(true, Ordering::Relaxed);
        let (queue, array) = (new_queue(0), status_array(1));
        for (round, len) in [150_000usize, 40_000, 90_000, 3, 120_000, 70_000].into_iter().enumerate() {
            let plain: Vec<u8> = pattern(len).iter().map(|b| b ^ round as u8).collect();
            let packed = compress_zlib(&plain);
            let (_dir, file) = file_with(&packed);
            let mut out = vec![0u8; plain.len()];
            let r = request(ZLIB, out.as_mut_ptr().cast(), out.len(), file, 0, packed.len());
            enqueue(queue, &r);
            enqueue_status(queue, array, 0);
            void(queue, 0x30);
            assert_eq!(wait(array, 0), S_OK, "round {round}");
            assert!(out == plain, "round {round}: the bytes of the file's stream");
        }
        void(queue, 0x40);
    }

    #[test]
    fn memory_sources_inflate_too() {
        let plain = pattern(70_000);
        let packed = compress_zlib(&plain);
        let (queue, array) = (new_queue(1), status_array(1));
        let mut out = vec![0u8; plain.len()];
        let options = ZLIB | MEMORY_SOURCE;
        let r = request(
            options,
            out.as_mut_ptr().cast(),
            out.len(),
            packed.as_ptr().cast(),
            0,
            packed.len(),
        );
        enqueue(queue, &r);
        enqueue_status(queue, array, 0);
        void(queue, 0x30);
        assert_eq!(wait(array, 0), S_OK);
        assert_eq!(out, plain);
    }

    #[test]
    fn statuses_complete_in_order_with_the_first_failure() {
        let contents = pattern(4096);
        let (_dir, file) = file_with(&contents);
        let (queue, array) = (new_queue(0), status_array(3));
        // Requests in flight together run in any order, so none of them
        // shares a destination (failed ones leave theirs undefined).
        let mut buffers = [[0u8; 16]; 5];
        let [failed, failed_too, out, other, bcpack] = buffers.each_mut().map(|b| b.as_mut_ptr().cast());

        // Segment 0: a read past the end, then a bad stream; the first wins.
        enqueue(queue, &request(0, failed, 16, file, 4090, 16));
        enqueue(queue, &request(ZLIB, failed_too, 16, file, 0, 16));
        enqueue_status(queue, array, 0);
        // Segment 1: two reads.
        enqueue(queue, &request(0, other, 16, file, 0, 16));
        enqueue(queue, &request(0, out, 16, file, 100, 16));
        enqueue_status(queue, array, 1);
        void(queue, 0x30);
        // Segment 2: a BCPack request (BC7) whose stream is empty fails.
        with_test_tables();
        enqueue(queue, &request(7 << 1, bcpack, 16, file, 0, 0));
        enqueue_status(queue, array, 2);
        void(queue, 0x30);

        assert_eq!(wait(array, 2), INVALID_DATA);
        assert_eq!(result(array, 0), END_OF_FILE);
        assert_eq!(result(array, 1), S_OK);
        assert_eq!(buffers[2], contents[100..116]);
        assert_eq!(buffers[3], contents[..16]);
    }

    #[test]
    fn half_a_queue_waits_for_the_submit() {
        use crate::modules::xmem;
        // Two pages the title owns: the one its list still names from
        // earlier, and the one it maps for this batch when it submits.
        let mut pages = [0usize; 2];
        let mut n = 2;
        assert_eq!(xmem::XMemAllocatePhysicalPages(0, &mut n, pages.as_mut_ptr()), 1);
        let [stale, right] = pages;
        let plain = pattern(64);
        let mut list = [stale];
        let (queue, array) = (new_queue(1), status_array(1));
        // More than half of the queue's 128.
        for i in 0..100 {
            let mut r = request(
                PAGE_DESTINATION | MEMORY_SOURCE,
                list.as_mut_ptr().cast(),
                plain.len(),
                plain.as_ptr().cast(),
                0,
                plain.len(),
            );
            r.page_offset = i * 64;
            enqueue(queue, &r);
        }
        std::thread::sleep(Duration::from_millis(50));
        // SAFETY: our own list, which a worker may be reading.
        unsafe { std::ptr::write_volatile(list.as_mut_ptr(), right) };
        enqueue_status(queue, array, 0);
        void(queue, 0x30);
        assert_eq!(wait(array, 0), S_OK);
        let bytes = |page: usize| -> Vec<u8> {
            xmem::page_window(&[page], 0, 6400).unwrap().bytes().to_vec()
        };
        assert!(bytes(stale) == [0; 6400], "written to the page the list named before");
        assert!(bytes(right) == plain.repeat(100), "not written to the page the list names");
    }

    #[test]
    fn a_full_queue_submits_itself() {
        let (_dir, file) = file_with(&pattern(64));
        let create: extern "system" fn(*mut c_void, *const QueueDesc, *const Guid, Out) -> HRESULT =
            call(factory(), 0x50);
        let desc = QueueDesc {
            source_type: 0,
            capacity: 4,
            priority: 1,
            name: c"small".as_ptr(),
            options: 1,
        };
        let mut queue = std::ptr::null_mut();
        assert_eq!(create(factory(), &desc, std::ptr::null(), &mut queue), S_OK);
        let array = status_array(1);
        let mut outs = [[0u8; 16]; 4];
        for out in &mut outs[..2] {
            enqueue(queue, &request(0, out.as_mut_ptr().cast(), 16, file, 8, 16));
        }
        enqueue_status(queue, array, 0);
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(result(array, 0), E_PENDING, "three of four: not submitted");
        // One more than fits: would wait for good.
        for out in &mut outs[2..] {
            enqueue(queue, &request(0, out.as_mut_ptr().cast(), 16, file, 8, 16));
        }
        assert_eq!(wait(array, 0), S_OK);
        void(queue, 0x40);
        assert!(outs[..2].iter().all(|out| out[..] == pattern(64)[8..24]));
    }

    #[test]
    fn a_list_that_changes_during_the_write_has_its_new_pages_written() {
        use crate::modules::xmem;
        let mut pages = [0usize; 4];
        let mut n = 4;
        assert_eq!(xmem::XMemAllocatePhysicalPages(0, &mut n, pages.as_mut_ptr()), 1);
        // In place (consecutive pages) and through a buffer.
        for old in [[pages[0], pages[1]], [pages[1], pages[0]]] {
            let new = [pages[3], pages[2]];
            let mut list = old;
            let at = list.as_mut_ptr();
            let len = PAGE + 100;
            let r = request(PAGE_DESTINATION, at.cast(), len, std::ptr::null(), 0, len);
            let mut runs = 0;
            let written = into_destination(&r, len, |out| {
                runs += 1;
                out.fill(0xa5);
                // SAFETY: our own list.
                unsafe { at.cast::<[usize; 2]>().write_volatile(new) };
                Ok(out.len())
            });
            assert_eq!((written, runs), (Ok(()), 2));
            assert!(xmem::page_window(&new[..1], 0, PAGE).unwrap().bytes().iter().all(|&b| b == 0xa5));
            assert!(xmem::page_window(&new[1..], 0, 100).unwrap().bytes().iter().all(|&b| b == 0xa5));
            for page in new {
                xmem::page_window(&[page], 0, PAGE).unwrap().bytes().fill(0);
            }
        }
    }

    #[test]
    fn a_read_into_memory_guarded_for_a_moment_is_tried_again() {
        use windows_sys::Win32::System::Memory::{
            MEM_COMMIT, MEM_RESERVE, PAGE_READWRITE, PAGE_READONLY, VirtualAlloc, VirtualProtect,
        };
        let plain = pattern(3 * 4096);
        let (_dir, file) = file_with(&plain);
        // SAFETY: a fresh allocation; its middle page is read-only until the
        // thread opens it, as a guard of the GPU side's would be.
        let at = unsafe {
            VirtualAlloc(std::ptr::null(), plain.len(), MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE)
        } as usize;
        assert_ne!(at, 0);
        let protect = move |to| {
            let mut old = 0;
            // SAFETY: as above.
            unsafe { VirtualProtect((at + 4096) as *const _, 4096, to, &mut old) }
        };
        assert_ne!(protect(PAGE_READONLY), 0);
        let opener = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            protect(PAGE_READWRITE)
        });
        let r = request(0, at as *mut c_void, plain.len(), file, 0, plain.len());
        assert_eq!(execute(&r), Ok(()));
        assert_ne!(opener.join().unwrap(), 0);
        // SAFETY: as above, all of it readable.
        assert_eq!(unsafe { std::slice::from_raw_parts(at as *const u8, plain.len()) }, plain);
    }

    /// What ways of reading a file give, at `VICTORY_BENCH_FILE` (a file of
    /// the title's, only read): 24 threads, requests of 48 KiB at random,
    /// first from places nobody read lately, then the same once more.
    /// `VICTORY_BENCH_FILE=... cargo test --release -p victory-hle --lib
    /// read_bench -- --ignored --nocapture`
    #[test]
    #[ignore = "a benchmark"]
    fn read_bench() {
        const THREADS: usize = 24;
        const SIZE: usize = 48 << 10;
        const READS: usize = 12_000;
        let path = std::env::var("VICTORY_BENCH_FILE").expect("VICTORY_BENCH_FILE");
        let len = std::fs::metadata(&path).unwrap().len();
        let mut seed = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos() as u64 | 1;
        let mut random = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for round in 0..2 {
            for mode in [Io::One, Io::Handles, Io::Overlapped, Io::Direct] {
                let file = Files::open_for_test(&path, mode);
                let at: Vec<u64> = (0..READS).map(|_| random() % (len - SIZE as u64) & !15).collect();
                for pass in ["cold", "again"] {
                    let next = std::sync::atomic::AtomicUsize::new(0);
                    let busy = AtomicU64::new(0);
                    let start = Instant::now();
                    std::thread::scope(|s| {
                        for _ in 0..THREADS {
                            s.spawn(|| {
                                let mut out = vec![0u8; SIZE];
                                while let Some(&at) = at.get(next.fetch_add(1, Ordering::Relaxed)) {
                                    let began = Instant::now();
                                    let mut done = 0;
                                    while done < SIZE {
                                        done += file.read_at(&mut out[done..], at + done as u64).unwrap();
                                    }
                                    busy.fetch_add(began.elapsed().as_micros() as u64, Ordering::Relaxed);
                                }
                            });
                        }
                    });
                    let took = start.elapsed().as_secs_f64();
                    println!(
                        "{round} {mode:?} {pass}: {:.0} MB/s, {:.2} ms a read",
                        (READS * SIZE) as f64 / took / 1e6,
                        busy.load(Ordering::Relaxed) as f64 / READS as f64 / 1e3
                    );
                }
            }
        }
    }

    /// Every way of reading a file gives its bytes, also past its end.
    #[test]
    fn every_way_of_reading_gives_the_same_bytes() {
        let plain = pattern(300_001);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data.bin");
        std::fs::write(&path, &plain).unwrap();
        for mode in [Io::One, Io::Handles, Io::Overlapped, Io::Direct] {
            let file = Files::open_for_test(path.to_str().unwrap(), mode);
            for (at, len) in [(0, 4096), (1, 100), (4095, 2), (8192, 200_000), (12_345, 250_000), (299_990, 11), (300_000, 1)] {
                let mut out = vec![0u8; len];
                let mut done = 0;
                while done < len {
                    let n = file.read_at(&mut out[done..], (at + done) as u64).unwrap();
                    assert_ne!(n, 0, "{mode:?} {at} {len}");
                    done += n;
                }
                assert!(out == plain[at..at + len], "{mode:?} {at} {len}");
            }
            let mut out = [0u8; 16];
            assert_eq!(file.read_at(&mut out, 299_999).unwrap(), 2, "{mode:?}");
            assert_eq!(file.read_at(&mut out, 300_001).unwrap(), 0, "{mode:?}");
            assert_eq!(file.read_at(&mut out, 400_000).unwrap(), 0, "{mode:?}");
        }
    }

    /// Lanes without workers: what `start` picks, and when statuses land.
    fn lanes(staging: u64) -> Lanes {
        Lanes {
            lanes: HashMap::new(),
            next_id: 0,
            next_seq: 0,
            staged: 0,
            staging,
            starved: false,
            clock: [0; 3],
            now: 0,
            lane_now: [0; 3],
            done: Default::default(),
            refused: 0,
            bcpack: Default::default(),
            since: None,
        }
    }

    fn read(lanes: &mut Lanes, id: u64, options: u64, size: u32) {
        let mut r = request(options, std::ptr::null_mut(), 0, std::ptr::null(), 0, 0);
        (r.destination_size, r.source_size) = (size, size);
        let lane = lanes.lanes.get_mut(&id).unwrap();
        let note = Note::default();
        lane.unsubmitted.push(Command::Read(Read::new(r, note)));
    }

    #[test]
    fn priorities_share_by_bytes_about_tenfold() {
        let mut l = lanes(STAGING);
        l.lanes.insert(0, Lane::new(0, 4096));
        l.lanes.insert(1, Lane::new(1, 4096));
        l.lanes.insert(2, Lane::new(2, 4096)); // real-time: as high
        for _ in 0..400 {
            for id in 0..3 {
                read(&mut l, id, 0, 4096);
            }
        }
        (0..3).for_each(|id| l.submit(id, false));
        let mut started = [0u32; 3];
        for _ in 0..330 {
            let job = l.start().unwrap();
            started[job.lane as usize] += 1;
            l.finish(&job, Ok(()));
        }
        // Normal gets about a tenth of what high and real-time get together.
        assert_eq!(started[1] + started[2], 300, "{started:?}");
        assert_eq!(started[0], 30, "{started:?}");
        assert!(started[1].abs_diff(started[2]) <= 1, "{started:?}");
    }

    /// Stream fix 4: a reserved real-time worker takes the real-time
    /// queues' requests alone, oldest first within its queue, and none of
    /// another queue's; the other workers still take every queue's.
    #[test]
    fn reserved_workers_take_real_time_requests_alone() {
        let mut l = lanes(STAGING);
        l.lanes.insert(0, Lane::new(0, 64));
        l.lanes.insert(1, Lane::new(1, 64));
        l.lanes.insert(2, Lane::new(2, 64));
        for id in 0..3 {
            read(&mut l, id, 0, 4096);
            read(&mut l, id, 0, 4096);
        }
        (0..3).for_each(|id| l.submit(id, false));
        let first = l.start_in(true).unwrap();
        let second = l.start_in(true).unwrap();
        assert_eq!((first.lane, second.lane), (2, 2));
        assert!(first.seq < second.seq, "in the queue's order");
        assert!(l.start_in(true).is_none(), "no real-time request left: high and normal wait for the others");
        let mut others: Vec<u64> = std::iter::from_fn(|| l.start_in(false)).map(|job| job.lane).collect();
        others.sort_unstable();
        assert_eq!(others, [0, 0, 1, 1]);
        // A worker of either kind takes a real-time request.
        read(&mut l, 2, 0, 4096);
        l.submit(2, false);
        assert_eq!(l.start_in(false).map(|job| job.lane), Some(2));
    }

    #[test]
    fn staging_bounds_compressed_bytes_in_flight() {
        let mut l = lanes(100);
        l.lanes.insert(0, Lane::new(0, 64));
        read(&mut l, 0, ZLIB, 60);
        read(&mut l, 0, ZLIB, 60);
        read(&mut l, 0, 0, 1000); // raw: straight to its destination
        l.submit(0, false);
        let first = l.start().unwrap();
        assert!(l.start().is_none(), "60 + 60 > 100");
        l.finish(&first, Ok(()));
        let second = l.start().unwrap();
        let raw = l.start().unwrap();
        assert_eq!((second.staging, raw.staging), (60, 0));
        // Alone, a request larger than the buffer still runs.
        read(&mut l, 0, ZLIB, 500);
        l.submit(0, false);
        assert!(l.start().is_none());
        l.finish(&second, Ok(()));
        assert!(l.start().is_some());
    }

    #[test]
    fn workers_leave_low_priority_while_requests_wait() {
        assert!(!boost_wanted(0, 10_000, false)); // switch off: never
        assert!(!boost_wanted(16, 15, false));
        assert!(boost_wanted(16, 16, false));
        assert!(boost_wanted(16, 4, true)); // stays up until a quarter
        assert!(!boost_wanted(16, 3, true));
    }

    #[test]
    fn a_status_waits_for_every_earlier_read() {
        let mut l = lanes(STAGING);
        l.lanes.insert(0, Lane::new(0, 64));
        let array = status_array(2).cast::<Instance<StatusArray>>();
        let status = |index| {
            add_ref_instance(array);
            Command::Status(Status { array, index, enqueued: 0 })
        };
        read(&mut l, 0, 0, 16);
        read(&mut l, 0, 0, 16);
        l.lanes.get_mut(&0).unwrap().unsubmitted.push(status(0));
        read(&mut l, 0, 0, 16);
        l.lanes.get_mut(&0).unwrap().unsubmitted.push(status(1));
        // SAFETY: an array we created.
        for entry in unsafe { &(*array).state.entries }.iter() {
            entry.store(E_PENDING, Ordering::Release);
        }
        l.submit(0, false);
        let jobs: Vec<Job> = (0..3).map(|_| l.start().unwrap()).collect();
        // The last read and the first finish; the second then fails.
        l.finish(&jobs[2], Ok(()));
        l.finish(&jobs[0], Ok(()));
        let results = || (result(array.cast(), 0), result(array.cast(), 1));
        assert_eq!(results(), (E_PENDING, E_PENDING));
        l.finish(&jobs[1], Err(INVALID_DATA));
        assert_eq!(results(), (INVALID_DATA, S_OK));
    }

    #[test]
    fn zlib_then_bcpack() {
        with_test_tables();
        let packed = compress_zlib(&BC4_STREAM);
        let (_dir, file) = file_with(&packed);
        let (queue, array) = (new_queue(0), status_array(1));
        let mut out = [0u8; 16];
        let options = ZLIB | 4 << 1;
        let mut r = request(options, out.as_mut_ptr().cast(), 16, file, 0, packed.len());
        r.intermediate_size = BC4_STREAM.len() as u32;
        enqueue(queue, &r);
        enqueue_status(queue, array, 0);
        void(queue, 0x30);
        assert_eq!(wait(array, 0), S_OK);
        assert_eq!(out, bc4_blocks());
    }

    /// BCPack tables we made (uniform models; BC4 index pairs: low 3 bits,
    /// next 3 bits), in a folder kept for the test process.
    fn with_test_tables() {
        static DIR: OnceLock<()> = OnceLock::new();
        DIR.get_or_init(|| {
            let mut t = Vec::new();
            for m in 0..128 {
                let g = m / 16;
                for b in 0..9 {
                    let f: u16 = if b < g + 2 { 1 << (15 - g) } else { 0 };
                    t.extend_from_slice(&f.to_le_bytes());
                }
            }
            t.extend([0; 256 + 64 + 256]);
            t.extend((0..64u8).map(|v| (v & 7) | (v >> 3) << 4));
            t.resize(bcpack::TABLES_SIZE, 0);
            let dir = tempfile::tempdir().unwrap().keep();
            std::fs::write(dir.join("tables.bin"), t).unwrap();
            use_bcpack_tables(dir);
        });
    }

    /// Two BC4 blocks from the format's test encoder: endpoints 10, -3 with
    /// indices p -> p & 7, then the same block plus 1 everywhere.
    const BC4_STREAM: [u8; 88] = [
        0, 0, 0, 0, 0, 0, 0, 0, 5, 5, 5, 5, 4, 4, 4, 4, 1, 1, 1, 1, 0x10, 0x10, 0x10, 0x10, 2, 1,
        0, 0, 0, 0, 0, 0, 0, 0, 0x14, 5, 0x20, 0x68, 0xb0, 0xf8, 3, 3, 2, 2, 0x24, 0x24, 0x24,
        0x24, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 4, 4, 4, 4, 0x10, 0x10, 0x10, 0x10, 0, 0, 0, 0,
        0x20, 0x68, 0xb0, 0xf8, 0x24, 0x24, 0x24, 0x24, 0, 0, 0, 0, 0, 0, 0, 0,
    ];

    /// What `BC4_STREAM` unpacks to.
    fn bc4_blocks() -> [u8; 16] {
        let code = [0u64, 2, 3, 4, 5, 6, 7, 1];
        let block = |e0: u64, e1: u64, add: usize| {
            let bits = (0..16).fold(0, |a, p| a | code[(p + add) & 7] << (16 + 3 * p));
            (e0 | e1 << 8 | bits).to_le_bytes()
        };
        let mut out = [0; 16];
        out[..8].copy_from_slice(&block(138, 125, 0));
        out[8..].copy_from_slice(&block(139, 126, 1));
        out
    }

    #[test]
    fn bcpack_requests_unpack_into_the_destination() {
        with_test_tables();
        let mut contents = pattern(100);
        contents.extend_from_slice(&BC4_STREAM);
        let (_dir, file) = file_with(&contents);
        let (queue, array) = (new_queue(0), status_array(1));
        let mut out = [0u8; 16];
        enqueue(queue, &request(4 << 1, out.as_mut_ptr().cast(), 16, file, 100, 88));
        enqueue_status(queue, array, 0);
        void(queue, 0x30);
        assert_eq!(wait(array, 0), S_OK);
        assert_eq!(out, bc4_blocks());
    }

    #[test]
    fn a_closed_queue_completes_nothing() {
        let (_dir, file) = file_with(&pattern(64));
        let (queue, array) = (new_queue(0), status_array(1));
        let mut out = [0u8; 16];
        enqueue(queue, &request(0, out.as_mut_ptr().cast(), 16, file, 0, 16));
        enqueue_status(queue, array, 0);
        void(queue, 0x40);
        void(queue, 0x30);
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(result(array, 0), E_PENDING);
        assert_eq!(out, [0; 16]);
    }

    #[test]
    fn physical_page_destinations() {
        use crate::modules::xmem;
        let mut pages = [0usize; 2];
        let mut n = 2;
        assert_eq!(
            xmem::XMemAllocatePhysicalPages(0, &mut n, pages.as_mut_ptr()),
            1
        );
        // Where the title would see them: a reservation of 64 KiB pages.
        let mapped = xmem::XMemVirtualAlloc(
            std::ptr::null_mut(),
            2 * PAGE,
            0x2000 | 0x2040_0000, // reserve, 64 KiB pages
            0,
            0x04,
        );
        assert!(!mapped.is_null());
        assert_eq!(
            xmem::XMemMapPhysicalPages(mapped, 2, pages.as_ptr()),
            mapped
        );

        let plain = pattern(100);
        let (queue, array) = (new_queue(1), status_array(1));
        let mut r = request(
            PAGE_DESTINATION | MEMORY_SOURCE,
            pages.as_mut_ptr().cast(),
            plain.len(),
            plain.as_ptr().cast(),
            0,
            plain.len(),
        );
        r.page_offset = (PAGE - 40) as u64; // across the page boundary
        enqueue(queue, &r);
        enqueue_status(queue, array, 0);
        void(queue, 0x30);
        assert_eq!(wait(array, 0), S_OK);
        // SAFETY: both pages are mapped read-write.
        let seen = unsafe { std::slice::from_raw_parts(mapped.cast::<u8>().add(PAGE - 40), 100) };
        assert_eq!(seen, plain);
    }
    #[test]
    fn zlib_into_pages_in_place_and_across_allocations() {
        use crate::modules::xmem;
        let allocate = |n: usize| {
            let (mut pages, mut given) = (vec![0usize; n], n);
            assert_eq!(
                xmem::XMemAllocatePhysicalPages(0, &mut given, pages.as_mut_ptr()),
                1
            );
            pages
        };
        let (a, b) = (allocate(3), allocate(1));
        let plain = pattern(2 * PAGE + 100);
        let packed = compress_zlib(&plain);
        // One allocation's pages in order (one window), then pages of two
        // (through a buffer), both from 50 bytes into the first.
        let mut destinations = [a.clone(), vec![a[0], a[1], b[0]]];
        let (queue, array) = (new_queue(1), status_array(1));
        for pages in &mut destinations {
            let mut r = request(
                ZLIB | PAGE_DESTINATION | MEMORY_SOURCE,
                pages.as_mut_ptr().cast(),
                plain.len(),
                packed.as_ptr().cast(),
                0,
                packed.len(),
            );
            r.page_offset = 50;
            enqueue(queue, &r);
        }
        enqueue_status(queue, array, 0);
        void(queue, 0x30);
        assert_eq!(wait(array, 0), S_OK);
        for pages in &destinations {
            let mapped = xmem::XMemVirtualAlloc(
                std::ptr::null_mut(),
                3 * PAGE,
                0x2000 | 0x2040_0000, // reserve, 64 KiB pages
                0,
                0x04,
            );
            assert!(!mapped.is_null());
            assert_eq!(
                xmem::XMemMapPhysicalPages(mapped, 3, pages.as_ptr()),
                mapped
            );
            // SAFETY: all three pages are mapped read-write.
            let seen = unsafe { std::slice::from_raw_parts(mapped.cast::<u8>(), 3 * PAGE) };
            assert!(seen[..50].iter().all(|&b| b == 0));
            assert_eq!(seen[50..50 + plain.len()], plain);
            assert_eq!(
                xmem::XMemMapPhysicalPages(mapped, 3, std::ptr::null()),
                mapped
            );
        }
        assert_eq!(xmem::XMemFreePhysicalPages(3, a.as_ptr()), 1);
        assert_eq!(xmem::XMemFreePhysicalPages(1, b.as_ptr()), 1);
    }

    #[test]
    fn zlib_inflate_handles_short_exact_empty_and_bad_streams() {
        let plain = pattern(65_537);
        let packed = compress_zlib(&plain);

        // Exact fit.
        let mut exact = vec![0u8; plain.len()];
        assert_eq!(inflate(&packed, &mut exact), Ok(plain.len()));
        assert_eq!(exact, plain);

        // Short stream into a larger buffer passes and returns bytes written;
        // guard bytes outside the slice passed to `inflate` stay untouched.
        let mut larger = vec![0xAA; plain.len() + 64];
        assert_eq!(
            inflate(&packed, &mut larger[..plain.len() + 32]),
            Ok(plain.len())
        );
        assert_eq!(&larger[..plain.len()], &plain[..]);
        assert!(larger[plain.len() + 32..].iter().all(|&b| b == 0xAA));

        // Empty valid stream passes for empty or non-empty destinations.
        let empty = compress_zlib(&[]);
        assert_eq!(inflate(&empty, &mut []), Ok(0));
        let mut scratch = [0x55u8; 4];
        assert_eq!(inflate(&empty, &mut scratch), Ok(0));

        // Oversized stream (destination too small, including empty) fails.
        let mut small = vec![0u8; plain.len() - 1];
        assert_eq!(inflate(&packed, &mut small), Err(INVALID_DATA));
        assert_eq!(inflate(&packed, &mut []), Err(INVALID_DATA));

        // Truncated stream (missing trailer or payload bytes) fails.
        let mut out = vec![0u8; plain.len()];
        assert_eq!(
            inflate(&packed[..packed.len() - 1], &mut out),
            Err(INVALID_DATA)
        );
        assert_eq!(
            inflate(&packed[..packed.len() / 2], &mut out),
            Err(INVALID_DATA)
        );
        assert_eq!(inflate(&[], &mut out), Err(INVALID_DATA));

        // Corrupt Adler-32 trailer fails.
        let mut bad_adler = packed.clone();
        *bad_adler.last_mut().unwrap() ^= 1;
        assert_eq!(inflate(&bad_adler, &mut out), Err(INVALID_DATA));

        // Corrupt header/payload fails, and subsequent valid inflate on the
        // same thread still succeeds (verifies thread-local state reset).
        let mut bad_body = packed.clone();
        bad_body[2] ^= 0xFF;
        assert_eq!(inflate(&bad_body, &mut out), Err(INVALID_DATA));
        assert_eq!(inflate(&packed, &mut out), Ok(plain.len()));
        assert_eq!(out, plain);
    }

    // Explicit submit and set-event entries (switches off by default).

    use windows_sys::Win32::Foundation::{
        CloseHandle, DUPLICATE_SAME_ACCESS, DuplicateHandle, WAIT_OBJECT_0, WAIT_TIMEOUT,
    };
    use windows_sys::Win32::System::Threading::{CreateEventW, GetCurrentProcess, WaitForSingleObject};

    /// A manual-reset event, and a second handle to it for the test to
    /// wait on after the first is closed.
    fn new_event() -> (*mut c_void, *mut c_void) {
        // SAFETY: plain unnamed events; our own handles.
        unsafe {
            let event = CreateEventW(std::ptr::null(), 1, 0, std::ptr::null());
            assert!(!event.is_null());
            let (me, mut other) = (GetCurrentProcess(), std::ptr::null_mut());
            assert_ne!(DuplicateHandle(me, event, me, &mut other, 0, 0, DUPLICATE_SAME_ACCESS), 0);
            (event, other)
        }
    }

    fn is_set(event: *mut c_void, ms: u32) -> bool {
        // SAFETY: a handle of ours.
        match unsafe { WaitForSingleObject(event, ms) } {
            WAIT_OBJECT_0 => true,
            WAIT_TIMEOUT => false,
            other => panic!("wait returned {other}"),
        }
    }

    fn small_queue(capacity: u16, options: u64) -> *mut c_void {
        let create: extern "system" fn(*mut c_void, *const QueueDesc, *const Guid, Out) -> HRESULT =
            call(factory(), 0x50);
        let desc = QueueDesc { source_type: 0, capacity, priority: 1, name: c"small".as_ptr(), options };
        let mut queue = std::ptr::null_mut();
        assert_eq!(create(factory(), &desc, std::ptr::null(), &mut queue), S_OK);
        queue
    }

    fn lane_entries(queue: *mut c_void) -> usize {
        // SAFETY: a queue we created.
        let id = unsafe { &*queue.cast::<Instance<Queue>>() }.state.id;
        scheduler().unwrap().lock().lanes.get(&id).map_or(0, |l| l.entries())
    }

    fn event_command(handle: *mut c_void) -> Command {
        Command::Event(Event::copy_of(handle).expect("a copy"))
    }

    #[test]
    fn room_follows_capacity_and_the_option() {
        let mut l = lanes(STAGING);
        let mut disabled = Lane::new(0, 4);
        disabled.auto_submit_disabled = true;
        l.lanes.insert(0, disabled);
        l.lanes.insert(1, Lane::new(0, 4));
        let (event, _other) = new_event();
        for id in 0..2 {
            assert_eq!(l.room(id, true), Room::Free);
            read(&mut l, id, 0, 16);
            read(&mut l, id, 0, 16);
            assert_eq!(l.room(id, true), Room::Free, "two of four, one slot kept free");
            // An event takes a slot as a status does.
            l.lanes.get_mut(&id).unwrap().unsubmitted.push(event_command(event));
            assert_eq!(l.lanes[&id].entries(), 3);
        }
        // Full of unsubmitted commands, nothing running.
        assert_eq!(l.room(0, true), Room::WaitSubmit, "auto-submit disabled: waits for the title");
        assert_eq!(l.room(0, false), Room::SubmitSelf, "switch off: today's rescue");
        assert_eq!(l.room(1, true), Room::SubmitSelf, "no option: nothing else can make room");
        assert_eq!(l.room(7, true), Room::Closed);
        // Once submitted and running, even a disabled queue waits for finishes.
        l.submit(1, false);
        assert_eq!(l.room(1, false), Room::Wait);
    }

    #[test]
    fn explicit_queues_start_nothing_before_submit() {
        let mut l = lanes(STAGING);
        let mut lane = Lane::new(0, 64);
        lane.auto_submit_disabled = true;
        l.lanes.insert(0, lane);
        for _ in 0..40 {
            read(&mut l, 0, 0, 16);
            // More than half enqueued: a disabled queue never submits itself.
            assert!(!l.auto_submit(0, true, false));
        }
        assert!(l.start().is_none(), "held until Submit");
        assert_eq!(l.lanes[&0].unsubmitted.len(), 40);
        l.submit(0, false);
        assert!(l.lanes[&0].unsubmitted.is_empty());
        assert!(l.start().is_some());
    }

    #[test]
    fn explicit_does_not_change_queues_without_the_option() {
        // Same answer with the switch on or off, for every HALF setting.
        for half in [false, true] {
            let mut answers = Vec::new();
            for explicit in [false, true] {
                let mut l = lanes(STAGING);
                l.lanes.insert(0, Lane::new(0, 8));
                let mut seen = Vec::new();
                for _ in 0..7 {
                    read(&mut l, 0, 0, 16);
                    seen.push((l.auto_submit(0, explicit, half), l.lanes[&0].unsubmitted.len()));
                }
                answers.push(seen);
            }
            assert_eq!(answers[0], answers[1], "half = {half}");
        }
        // HALF off: never, even past half. HALF on: at half (today's).
        let mut l = lanes(STAGING);
        l.lanes.insert(0, Lane::new(0, 8));
        for _ in 0..7 {
            read(&mut l, 0, 0, 16);
        }
        assert!(!l.auto_submit(0, true, false));
        assert!(l.auto_submit(0, true, true));
        // Full and stuck, no option: today's rescue with the switch on or off.
        let mut l = lanes(STAGING);
        l.lanes.insert(0, Lane::new(0, 4));
        for _ in 0..3 {
            read(&mut l, 0, 0, 16);
        }
        assert_eq!(l.room(0, true), Room::SubmitSelf);
        assert_eq!(l.room(0, false), Room::SubmitSelf);
        // A queue with the option (made up): never when honoured; as today
        // when the switch is off.
        let mut disabled = Lane::new(0, 8);
        disabled.auto_submit_disabled = true;
        l.lanes.insert(1, disabled);
        for _ in 0..7 {
            read(&mut l, 1, 0, 16);
        }
        assert!(!l.auto_submit(1, true, true));
        assert!(l.auto_submit(1, false, true));
    }

    #[test]
    fn create_queue_reads_the_option_bit() {
        let create: extern "system" fn(*mut c_void, *const QueueDesc, *const Guid, Out) -> HRESULT =
            call(factory(), 0x50);
        for (options, disabled) in [(0u64, false), (1, true), (2, false), (3, true)] {
            let desc = QueueDesc { source_type: 0, capacity: 4, priority: 1, name: c"x".as_ptr(), options };
            let mut queue = std::ptr::null_mut();
            assert_eq!(create(factory(), &desc, std::ptr::null(), &mut queue), S_OK);
            // SAFETY: a queue we created.
            let id = unsafe { &*queue.cast::<Instance<Queue>>() }.state.id;
            assert_eq!(scheduler().unwrap().lock().lanes[&id].auto_submit_disabled, disabled);
        }
    }

    #[test]
    fn the_first_factory_and_queue_slots_answer() {
        // 0x18: the base description only (0x18 bytes), no options.
        let create: extern "system" fn(*mut c_void, *const BaseQueueDesc, *const Guid, Out) -> HRESULT =
            call(factory(), 0x18);
        let desc = BaseQueueDesc { source_type: 0, capacity: 8, priority: 0, name: c"b".as_ptr() };
        let mut queue = std::ptr::null_mut();
        assert_eq!(create(factory(), &desc, std::ptr::null(), &mut queue), S_OK);
        // SAFETY: a queue we created.
        let id = unsafe { &*queue.cast::<Instance<Queue>>() }.state.id;
        assert!(!scheduler().unwrap().lock().lanes[&id].auto_submit_disabled);
        // 0x58: the base information (0x20 bytes).
        let query: extern "system" fn(*mut c_void, *mut QueueInfo) = call(queue, 0x58);
        let mut info = std::mem::MaybeUninit::<QueueInfo>::zeroed();
        query(queue, info.as_mut_ptr());
        // SAFETY: filled by the call.
        let info = unsafe { info.assume_init() };
        assert_eq!((info.desc.capacity, info.empty_slot_count, info.request_count_until_auto_submit), (8, 7, 4));
        // 0x30 / 0x38 / 0x48: affinity and debug flags accepted, statistics zeroed.
        let affinity: extern "system" fn(*mut c_void, u64) -> HRESULT = call(factory(), 0x30);
        assert_eq!(affinity(factory(), 0xff), S_OK);
        let debug: extern "system" fn(*mut c_void, u32) = call(factory(), 0x38);
        debug(factory(), 1);
        let stats: extern "system" fn(*mut c_void, *mut u8) = call(factory(), 0x48);
        let mut bytes = [0xcd_u8; STATS_BYTES + 1];
        stats(factory(), bytes.as_mut_ptr());
        assert!(bytes[..STATS_BYTES].iter().all(|&b| b == 0) && bytes[STATS_BYTES] == 0xcd);
        // 0x48 / 0x50 on the queue: an event that is not set, a record of no failures.
        let event: extern "system" fn(*mut c_void) -> *mut c_void = call(queue, 0x48);
        let handle = event(queue);
        assert!(!handle.is_null() && handle == event(queue));
        let record: extern "system" fn(*mut c_void, *mut u32) = call(queue, 0x50);
        let mut count = 7u32;
        record(queue, &mut count);
        assert_eq!(count, 0);
        // 0x38: cancel is accepted (requests run to their end).
        let cancel: extern "system" fn(*mut c_void, u64, u64) = call(queue, 0x38);
        cancel(queue, u64::MAX, 1);
    }

    #[test]
    fn the_queue_table_reaches_enqueue_set_event_at_0x60() {
        let (event, other) = new_event();
        let queue = small_queue(16, 1);
        let enqueue: extern "system" fn(*mut c_void, *mut c_void) = call(queue, 0x60);
        // Switch off (default): ignored through the table, nothing queued or signalled.
        enqueue(queue, event);
        assert_eq!(lane_entries(queue), 0);
        assert!(!is_set(other, 50));
        // Slot 0x68 reports the description and the free room.
        let query: extern "system" fn(*mut c_void, *mut QueueInfo1) = call(queue, 0x68);
        let mut info = std::mem::MaybeUninit::<QueueInfo1>::zeroed();
        query(queue, info.as_mut_ptr());
        // SAFETY: filled by the call.
        let info = unsafe { info.assume_init() };
        assert_eq!((info.desc.capacity, info.desc.options), (16, 1));
        assert_eq!((info.empty_slot_count, info.request_count_until_auto_submit), (15, 8));
    }

    #[test]
    fn a_full_explicit_queue_waits_for_a_submit_from_another_thread() {
        let (_dir, file) = file_with(&pattern(64));
        let queue = small_queue(4, 1) as usize;
        let file = file as usize;
        let waits = COUNTERS.capacity_waits.load(Ordering::Relaxed);
        let mut outs = [[0u8; 16]; 4];
        let out_addrs: Vec<usize> = outs.iter_mut().map(|o| o.as_mut_ptr() as usize).collect();
        // Capacity 4 holds three; the fourth waits.
        let worker = std::thread::spawn(move || {
            for out in out_addrs {
                let r = request(0, out as *mut c_void, 16, file as *const c_void, 8, 16);
                queue_with(queue as QueueRef, Command::Read(Read::new(r, Note::default())), true);
            }
        });
        std::thread::sleep(Duration::from_millis(150));
        assert!(!worker.is_finished(), "the fourth enqueue stalls");
        assert!(COUNTERS.capacity_waits.load(Ordering::Relaxed) > waits);
        assert_eq!(outs[0], [0; 16], "nothing ran before Submit");
        assert_eq!(lane_entries(queue as *mut c_void), 3);
        // The title's Submit, from this other thread: the three run, room
        // appears, and the fourth is enqueued.
        void(queue as *mut c_void, 0x30);
        worker.join().unwrap();
        let array = status_array(1);
        enqueue_status(queue as *mut c_void, array, 0);
        void(queue as *mut c_void, 0x30);
        assert_eq!(wait(array, 0), S_OK);
        assert!(outs.iter().all(|out| out[..] == pattern(64)[8..24]));
    }

    #[test]
    fn events_are_ignored_while_the_switch_is_off() {
        let (event, other) = new_event();
        let queue = small_queue(16, 1);
        enqueue_event_with(queue as QueueRef, event, false);
        assert_eq!(lane_entries(queue), 0);
        void(queue, 0x30);
        assert!(!is_set(other, 50));
        // The real entry point is off too: the switch defaults to 0.
        assert!(!events_on() && !explicit_on());
    }

    #[test]
    fn an_event_signals_after_every_earlier_read_and_not_before() {
        let mut l = lanes(STAGING);
        l.lanes.insert(0, Lane::new(0, 64));
        let (event, other) = new_event();
        let array = status_array(1).cast::<Instance<StatusArray>>();
        read(&mut l, 0, 0, 16); // 0
        read(&mut l, 0, 0, 16); // 1
        l.lanes.get_mut(&0).unwrap().unsubmitted.push(event_command(event));
        add_ref_instance(array);
        // SAFETY: an array we created.
        unsafe { (*array).state.entries[0].store(E_PENDING, Ordering::Release) };
        read(&mut l, 0, 0, 16); // 2, after the event
        l.lanes.get_mut(&0).unwrap().unsubmitted.push(Command::Status(Status { array, index: 0, enqueued: 0 }));
        l.submit(0, false);
        let jobs: Vec<Job> = (0..3).map(|_| l.start().unwrap()).collect();
        l.finish(&jobs[2], Ok(()));
        l.finish(&jobs[1], Ok(()));
        assert!(!is_set(other, 0), "read 0 is still running");
        // A failed read counts as finished: events still signal.
        l.finish(&jobs[0], Err(INVALID_DATA));
        assert!(is_set(other, 0));
        // The status after it reports the failure from before the event.
        assert_eq!(result(array.cast(), 0), INVALID_DATA);
        assert_eq!(lane_entries_of(&l, 0), 0);
    }

    fn lane_entries_of(l: &Lanes, id: u64) -> usize {
        l.lanes[&id].entries()
    }

    #[test]
    fn an_event_keeps_its_own_handle_after_the_title_closes_theirs() {
        let mut l = lanes(STAGING);
        l.lanes.insert(0, Lane::new(0, 64));
        let (event, other) = new_event();
        read(&mut l, 0, 0, 16);
        l.lanes.get_mut(&0).unwrap().unsubmitted.push(event_command(event));
        // SAFETY: our own handle; the copy in the lane is separate.
        unsafe { CloseHandle(event) };
        l.submit(0, false);
        let job = l.start().unwrap();
        assert!(!is_set(other, 0));
        l.finish(&job, Ok(()));
        assert!(is_set(other, 0));
        // Signalled once; our copy is closed with the entry.
        assert!(l.lanes[&0].statuses.is_empty());
    }

    #[test]
    fn a_bad_handle_is_refused_without_a_slot() {
        let queue = small_queue(16, 1);
        let lost = COUNTERS.events_lost.load(Ordering::Relaxed);
        enqueue_event_with(queue as QueueRef, std::ptr::null_mut(), true);
        enqueue_event_with(queue as QueueRef, 0x7fff_fff0usize as *mut c_void, true);
        assert_eq!(lane_entries(queue), 0);
        assert!(COUNTERS.events_lost.load(Ordering::Relaxed) >= lost + 2);
    }

    #[test]
    fn an_event_waits_for_submit_then_signals_with_the_bytes_in_place() {
        let (_dir, file) = file_with(&pattern(4096));
        let queue = small_queue(32, 1);
        let (event, other) = new_event();
        let queued = COUNTERS.events_queued.load(Ordering::Relaxed);
        let mut outs = [[0u8; 16]; 3];
        let [a, b, c] = outs.each_mut().map(|o| o.as_mut_ptr().cast());
        enqueue(queue, &request(0, a, 16, file, 100, 16));
        enqueue(queue, &request(0, b, 16, file, 4090, 16)); // fails: past the end
        enqueue_event_with(queue as QueueRef, event, true);
        enqueue(queue, &request(0, c, 16, file, 200, 16));
        std::thread::sleep(Duration::from_millis(30));
        assert!(!is_set(other, 0), "nothing starts before Submit");
        assert_eq!(outs[0], [0; 16]);
        void(queue, 0x30);
        assert!(is_set(other, 5000));
        assert_eq!(outs[0], pattern(4096)[100..116], "written before the event");
        assert!(COUNTERS.events_queued.load(Ordering::Relaxed) > queued);
        assert!(COUNTERS.events_signalled.load(Ordering::Relaxed) >= 1);
    }

    #[test]
    fn a_closed_queue_never_signals_its_events() {
        let queue = small_queue(16, 1);
        let (event, other) = new_event();
        enqueue_event_with(queue as QueueRef, event, true);
        assert_eq!(lane_entries(queue), 1);
        void(queue, 0x40);
        void(queue, 0x30);
        std::thread::sleep(Duration::from_millis(30));
        assert!(!is_set(other, 0));
        // And an enqueue after the close is dropped, not stuck.
        enqueue_event_with(queue as QueueRef, event, true);
    }

    #[test]
    fn a_waiting_enqueue_returns_when_its_queue_closes() {
        let (_dir, file) = file_with(&pattern(64));
        let queue = small_queue(3, 1) as usize;
        let file = file as usize;
        let mut out = [0u8; 16];
        let out = out.as_mut_ptr() as usize;
        let worker = std::thread::spawn(move || {
            for _ in 0..3 {
                let r = request(0, out as *mut c_void, 16, file as *const c_void, 8, 16);
                queue_with(queue as QueueRef, Command::Read(Read::new(r, Note::default())), true);
            }
        });
        std::thread::sleep(Duration::from_millis(100));
        assert!(!worker.is_finished(), "capacity 3 holds two");
        void(queue as *mut c_void, 0x40);
        worker.join().unwrap();
    }
}
