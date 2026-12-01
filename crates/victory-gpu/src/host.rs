//! The host GPU: one D3D12 device and direct queue (decision 0007), and a
//! window to present on.
//!
//! shortcut: every submission is waited for, so CPU and GPU never overlap
//! (unless `VICTORY_LATE_WAIT=1`, see [`late`]);
//! overlap them with per-submission fences once more than clears run.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};

use windows::Win32::Foundation::{HANDLE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{CreateEventW, INFINITE, WaitForSingleObject};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{Interface, PCWSTR, w};

/// Resource states without the console's own bits (compression hints from
/// bit 25 up), which the host rejects.
pub(crate) fn pc_state(state: u32) -> u32 {
    state & 0x01ff_ffff
}

/// A console state as a host texture state: PC bits only, and none of the
/// buffer-only ones the console allows on textures (vertex, constant and
/// index buffer, stream out, indirect arguments, as in "generic read").
pub(crate) fn texture_state(state: u32) -> u32 {
    const BUFFER_ONLY: u32 = 0x1 | 0x2 | 0x100 | 0x200;
    pc_state(state) & !BUFFER_ONLY
}

/// Render target views live only until their command is recorded, so a
/// ring of host descriptors is enough.
const RTV_RING: u32 = 1024;

pub(crate) struct Host {
    pub(crate) device: ID3D12Device,
    queue: ID3D12CommandQueue,
    fence: ID3D12Fence,
    /// The last value signalled on `fence`, behind the submission lock.
    submitted: Mutex<u64>,
    event: HANDLE,
    rtvs: ID3D12DescriptorHeap,
    rtv_cpu: usize,
    rtv_size: u32,
    /// A ring of depth views, used as `rtvs`.
    dsvs: ID3D12DescriptorHeap,
    dsv_cpu: usize,
    dsv_size: u32,
    next_dsv: AtomicU32,
    /// With `VICTORY_D3D12_DEBUG` set (diagnostics builds): the debug
    /// layer's messages.
    messages: Option<ID3D12InfoQueue>,
    next_rtv: AtomicU32,
    presenter: Mutex<Option<Presenter>>,
    title_stock: title_stock::Stock,
    /// The adapter the device is on, for its memory budget
    /// ([`Host::video_memory`]); `None` if the system does not name it.
    adapter: Option<IDXGIAdapter3>,
    /// 1-descriptor shader-visible fallback heaps bound when a command list
    /// omits a view or sampler heap while using directly-indexed root signatures.
    fallback_view: OnceLock<Option<ID3D12DescriptorHeap>>,
    fallback_sampler: OnceLock<Option<ID3D12DescriptorHeap>>,
}

// SAFETY: D3D12 devices, queues, fences and descriptor heaps are
// free-threaded; the event handle is only waited on under `submitted`.
unsafe impl Send for Host {}
// SAFETY: as above.
unsafe impl Sync for Host {}

/// Host objects the title let go of while a submission may still use them
/// (a texture its descriptors name, a descriptor slot's old resource), by
/// the submission count they wait for. The title's descriptor writes and
/// releases reach the host at once, from its own threads, while the host
/// runs a submission: freeing there is a GPU page fault on the freed
/// texture (a device hang).
const RETIRED_SHARDS: usize = 16;
static RETIRED: [Mutex<std::collections::VecDeque<(u64, Retired)>>; RETIRED_SHARDS] =
    [const { Mutex::new(std::collections::VecDeque::new()) }; RETIRED_SHARDS];
static RETIRED_NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
/// Submissions started and finished (waited for).
static STARTED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static FINISHED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// A retired object, dropped on whatever thread finishes the submission.
#[allow(dead_code)]
enum Retired {
    Any(Box<dyn std::any::Any>),
    /// What a descriptor slot showed: 20,000 a frame, without a box each.
    Resource(ID3D12Resource),
}
// SAFETY: what is retired is D3D12 objects (free-threaded) and the
// reference-counted wrappers holding them, dropped once.
unsafe impl Send for Retired {}

/// Milliseconds since the first call.
pub(crate) fn now_ms() -> u64 {
    static EPOCH: OnceLock<std::time::Instant> = OnceLock::new();
    EPOCH.get_or_init(std::time::Instant::now).elapsed().as_millis() as u64
}

/// [`now_ms`] to the system's tick (16 ms): a few nanoseconds, where the
/// performance counter's are 25. For what is noted tens of thousands of
/// times a frame and read in tenths of a second.
pub(crate) fn coarse_ms() -> u64 {
    use windows_sys::Win32::System::SystemInformation::GetTickCount64;
    // The same beginning as `now_ms`.
    static BEGAN: OnceLock<u64> = OnceLock::new();
    // SAFETY: a plain query.
    let now = unsafe { GetTickCount64() };
    now.saturating_sub(*BEGAN.get_or_init(|| now.saturating_sub(now_ms())))
}

/// This moment, for telling later how long ago it was ([`long_ago`]): the
/// frames begun so far (high half, `crate::frame::current`) and tenths of a
/// second since the start. Host copies of title memory, staging buffers and
/// host textures note when they were last used with it.
pub(crate) fn moment() -> u64 {
    (crate::frame::current() << 32) | ((coarse_ms() / 100) & 0xffff_ffff)
}

/// Whether `moment` lies at least `ms` milliseconds and `frames` frames
/// back. Both: at seconds per frame, what every frame uses is not touched
/// for seconds, and at many frames per second not for many frames. (A title
/// that never waits for frames has no frame count: nothing is then idle.)
pub(crate) fn long_ago(moment: u64, ms: u64, frames: u64) -> bool {
    let now = self::moment();
    let tenths = (now & 0xffff_ffff).saturating_sub(moment & 0xffff_ffff);
    (now >> 32).saturating_sub(moment >> 32) >= frames && tenths * 100 >= ms
}

/// Available physical RAM on the host in bytes, from `GlobalMemoryStatusEx`.
/// (`VICTORY_SIMULATE_RAM_MB`: as a PC with that much RAM would have.)
pub(crate) fn available_physical_ram() -> Option<u64> {
    crate::residency::memory_status().map(|m| m.ullAvailPhys)
}

/// Logs the memory line ([`memory_line`]) of this moment. In every build,
/// with the frame-rate line: the card's own budget is the only one the
/// layer checks, and without this line a run that ran out of the PC's
/// shared memory or of Windows commit left nothing in the log to show it.
/// (After flamingo 87afcb05b.)
pub(crate) fn log_memory_line() {
    use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    // SAFETY: plain data the call fills in.
    let mut c: PROCESS_MEMORY_COUNTERS = unsafe { std::mem::zeroed() };
    c.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
    // SAFETY: our own process and a sized structure.
    unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut c, c.cb) };
    // SAFETY: plain data the call fills in.
    let mut m: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    m.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
    // SAFETY: a sized structure.
    unsafe { GlobalMemoryStatusEx(&mut m) };
    let card = host().and_then(|h| h.video_memory()).unwrap_or_default();
    tracing::info!(
        "{}",
        memory_line(
            [c.PagefileUsage as u64, c.WorkingSetSize as u64, m.ullTotalPageFile, m.ullAvailPageFile, m.ullAvailPhys],
            u64::from(c.PageFaultCount),
            card,
            upload_heaps(),
        )
    );
    // `VICTORY_OTHER_COUNT=1`: our live buffers in the shared memory, by who
    // asked, beside the use above.
    if let Some(line) = crate::othercount::line(host().is_some().then_some(card[3])) {
        tracing::info!("{line}");
    }
}

/// The memory line: the process's private bytes and working set, the PC's
/// commit limit, commit left and free physical memory (`bytes`, in that
/// order), the process's page faults so far, the card's own and the PC's
/// shared memory as [`Host::video_memory`] gives them, and whether the card
/// offers GPU upload heaps ([`upload_heaps`]). In MiB, one line shape for
/// log tools to read.
fn memory_line(bytes: [u64; 5], faults: u64, card: [u64; 4], upload: Option<bool>) -> String {
    let [private, working, limit, left, free] = bytes.map(|b| b >> 20);
    let [own_budget, own_use, shared_budget, shared_use] = card.map(|b| b >> 20);
    format!(
        "memory limits: process {private} MB private, {working} MB working set, {faults} page faults; commit {} of {limit} MB, {free} MB physical free; card's own {own_use} of {own_budget} MB; shared with the card {shared_use} of {shared_budget} MB; GPU upload heaps {}",
        limit.saturating_sub(left),
        upload_heaps_text(upload)
    )
}

/// Whether buffers can lie in the card's memory and be mapped by the CPU
/// (`D3D12_HEAP_TYPE_GPU_UPLOAD`: a resizable BAR, and a system and driver
/// that offer it), asked once of the device and logged ("card memory the
/// CPU maps supported=..."): at device creation, and by
/// [`Host::mapped_card_memory`].
static MAPPED_CARD: OnceLock<bool> = OnceLock::new();

fn mapped_card_memory_of(device: &ID3D12Device) -> bool {
    *MAPPED_CARD.get_or_init(|| {
        let mut options = D3D12_FEATURE_DATA_D3D12_OPTIONS16::default();
        // SAFETY: writes `options` of the given size.
        let ok = unsafe {
            device
                .CheckFeatureSupport(D3D12_FEATURE_D3D12_OPTIONS16, (&raw mut options).cast(), size_of_val(&options) as u32)
                .is_ok()
        };
        let supported = ok && options.GPUUploadHeapSupported.as_bool();
        tracing::info!(supported, "card memory the CPU maps");
        supported
    })
}

/// [`MAPPED_CARD`] as asked so far; `None` before the device was asked. Never
/// waits (the memory reports read it while memory runs out).
pub(crate) fn upload_heaps() -> Option<bool> {
    MAPPED_CARD.get().copied()
}

/// "yes", "no" or "unknown".
pub(crate) fn upload_heaps_text(upload: Option<bool>) -> &'static str {
    match upload {
        Some(true) => "yes",
        Some(false) => "no",
        None => "unknown",
    }
}

/// How long host copies of textures the title fills must have been idle to
/// be let go, in milliseconds, and how many bytes of them go at most (the
/// longest idle first): none but those of ten minutes while what is in use
/// of the card (`used`: without what our own blocks have free, with what is
/// kept free for others) is under 88 % of its budget, else enough to come
/// down to 85 %. `VICTORY_TEXTURE_KEEP=0`: [`vram_idle_ms`]' older rule,
/// all that are idle; `=1`: that rule with its two longer times.
///
/// (By those times everything idle for 2.5 s went from 75 % of the budget
/// on: 61,000 of them in the first 300 s of session play-1125-0203, at 78 to
/// 80 %, of which 13,000 were made and uploaded again.)
pub(crate) fn vram_keep(budget: u64, used: u64) -> (u64, u64) {
    const KEPT_MS: u64 = 600_000;
    const IDLE_MS: u64 = 5_000;
    const SHORT_MS: u64 = 1_500;
    if budget == 0 {
        return (IDLE_MS, u64::MAX);
    }
    let share = |percent: u64| budget / 100 * percent;
    if used < share(88) {
        (KEPT_MS, u64::MAX)
    } else if used < share(95) {
        (IDLE_MS, used - share(85))
    } else {
        (SHORT_MS, used - share(85))
    }
}

victory_core::launch_var!("VICTORY_TEXTURE_KEEP", "1", "Card textures idle on a card with room are kept, not let go after 5 s (0: let go)");

/// Effective idle timeout (in milliseconds) for VRAM-backed host textures,
/// scaled down under VRAM pressure. Never returns less than 1,000 ms so
/// handles not yet recorded into a list or slot remain protected.
///
/// With room on the card nothing has to go: in session play-1125-0127 88,000
/// of them (31 GB) went after 5 s with 7 GB of the card free, and 24,700
/// (12 GB) had to be made and uploaded again.
/// `VICTORY_TEXTURE_KEEP=0`: 5 s there too, as before.
pub(crate) fn vram_idle_ms(video_memory: Option<[u64; 4]>) -> u64 {
    static KEEP: OnceLock<bool> = OnceLock::new();
    let keep = *KEEP.get_or_init(|| std::env::var_os("VICTORY_TEXTURE_KEEP").is_none_or(|v| v != "0"));
    vram_idle_for(video_memory, keep)
}

fn vram_idle_for(video_memory: Option<[u64; 4]>, keep: bool) -> u64 {
    const KEPT_MS: u64 = 600_000;
    const LONG_MS: u64 = 30_000;
    const NORMAL_MS: u64 = 5_000;
    const MODERATE_MS: u64 = 2_500;
    const HIGH_MS: u64 = 1_000;
    let Some([budget, used, ..]) = video_memory else {
        return NORMAL_MS;
    };
    if budget == 0 {
        return NORMAL_MS;
    }
    let used_pct = (u128::from(used) * 100) / u128::from(budget);
    if used_pct >= 85 {
        HIGH_MS
    } else if used_pct >= 75 {
        MODERATE_MS
    } else if !keep {
        NORMAL_MS
    } else if used_pct >= 68 {
        LONG_MS
    } else {
        KEPT_MS
    }
}

/// Whether new memory is made resident, and waited for, before anything can
/// name it (on by default; `VICTORY_WAIT_RESIDENT=0`: as before). A heap or
/// resource of the default kind is resident once it is made, but its
/// mapping into the card's address space is work of the system's that runs
/// later: only lists sent after it wait for it. Lists sent before run on,
/// and read our descriptor heaps as they are: a slot that shows a texture
/// in a new block is a page fault for them until the block is mapped. The
/// device losses of the night of 2026-11-25 were that (run n08: the fault
/// lay in a texture made in the same tenth of a second, in a new block).
fn wait_resident() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_WAIT_RESIDENT").is_none_or(|v| v != "0"))
}

/// The flag memory is made with that [`resident`] waits for.
pub(crate) fn not_resident() -> D3D12_HEAP_FLAGS {
    if wait_resident() { D3D12_HEAP_FLAG_CREATE_NOT_RESIDENT } else { D3D12_HEAP_FLAG_NONE }
}

/// A queue of its own that new memory is waited for with ([`mapped`]).
struct Aside {
    queue: ID3D12CommandQueue,
    list: ID3D12CommandList,
    fence: ID3D12Fence,
    event: windows::Win32::Foundation::HANDLE,
    value: u64,
    /// The markers with [`mapping_fence`] (`VICTORY_MAPPED_CONFIRM`, on).
    progress: mapping_fence::Progress,
    _keep: (ID3D12CommandAllocator, [ID3D12Resource; 2]),
}
// SAFETY: D3D12 objects are free-threaded, the event is waited on by one
// thread at a time (the lock).
unsafe impl Send for Aside {}

/// New memory of the card is mapped into its address space when this
/// returns: a copy of a few bytes is sent to a queue of ours after the
/// memory was made, which the system starts only when all mappings asked
/// for so far are done, and waited for. (`MakeResident` came back before
/// that: run n11 was lost as n08 was with it alone.) Best done off a hot
/// path: a tenth of a millisecond to some.
#[track_caller]
pub(crate) fn mapped(device: &ID3D12Device) -> windows::core::Result<()> {
    if !wait_resident() {
        return Ok(());
    }
    let started = std::time::Instant::now();
    // `entry_burst` 2: the waits spread over queues of their own, one lock
    // each; below, the first queue alone, as before.
    let burst = entry_burst::level();
    let lanes = if burst >= 2 { MAPPED_LANES } else { 1 };
    // The copies begun so far: one begun after this moment is started by the
    // system only once the memory made before it is mapped, ours too.
    let seen: [u64; MAPPED_LANES] = std::array::from_fn(|i| if i < lanes { MAPPED_BEGUN[i].load(Ordering::SeqCst) } else { 0 });
    let (lane, mut aside) = mapped_lane(lanes);
    if burst >= 2 {
        entry_burst::note_lane_wait(started.elapsed().as_micros() as u64);
    }
    let begun = &MAPPED_BEGUN[lane];
    // Every holder of the lock waits for its copy before letting go: one
    // begun after `seen` on this queue has ended, and ours is mapped.
    if mapped_share() && begun.load(Ordering::SeqCst) > seen[lane] {
        MAPPED_SHARED.fetch_add(1, Ordering::Relaxed);
        return Ok(());
    }
    // SAFETY: plain object creation; the objects the list names are kept.
    unsafe {
        if aside.is_none() {
            let buffer = |kind: D3D12_HEAP_TYPE, state: D3D12_RESOURCE_STATES| -> windows::core::Result<ID3D12Resource> {
                let mut made: Option<ID3D12Resource> = None;
                device.CreateCommittedResource(
                    &D3D12_HEAP_PROPERTIES { Type: kind, ..Default::default() },
                    D3D12_HEAP_FLAG_NONE,
                    &D3D12_RESOURCE_DESC {
                        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                        Width: 256,
                        Height: 1,
                        DepthOrArraySize: 1,
                        MipLevels: 1,
                        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                        ..Default::default()
                    },
                    state,
                    None,
                    &mut made,
                )?;
                made.ok_or_else(windows::core::Error::empty)
            };
            let from = buffer(D3D12_HEAP_TYPE_UPLOAD, D3D12_RESOURCE_STATE_GENERIC_READ)?;
            let to = buffer(D3D12_HEAP_TYPE_READBACK, D3D12_RESOURCE_STATE_COPY_DEST)?;
            let queue: ID3D12CommandQueue = device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                Type: D3D12_COMMAND_LIST_TYPE_COPY,
                ..Default::default()
            })?;
            let allocator: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_COPY)?;
            let list: ID3D12GraphicsCommandList = device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_COPY, &allocator, None)?;
            list.CopyBufferRegion(&to, 0, &from, 0, 16);
            list.Close()?;
            *aside = Some(Aside {
                queue,
                list: list.cast()?,
                fence: device.CreateFence(0, D3D12_FENCE_FLAG_NONE)?,
                event: CreateEventW(None, false, false, None)?,
                value: 0,
                progress: Default::default(),
                _keep: (allocator, [from, to]),
            });
        }
        let Some(a) = aside.as_mut() else { return Ok(()) };
        if mapped_confirm() {
            // Vice-Tay #203: a fence value of u64::MAX (device removed) or a
            // failed event wait is no mapping; a submission not confirmed is
            // confirmed before the list is sent again.
            let Aside { queue, list, fence, event, progress, .. } = a;
            progress.run(
                || {
                    // (Counted before the copy is sent, as below.)
                    begun.fetch_add(1, Ordering::SeqCst);
                    queue.ExecuteCommandLists(&[Some(list.clone())]);
                },
                |value, recovering| mapping_fence::confirm(device, queue, fence, *event, value, recovering),
            )?;
        } else {
            // (Counted before the copy is sent: a thread that reads the count
            // after it reads an older one.)
            begun.fetch_add(1, Ordering::SeqCst);
            a.queue.ExecuteCommandLists(&[Some(a.list.clone())]);
            a.value += 1;
            a.queue.Signal(&a.fence, a.value)?;
            if a.fence.GetCompletedValue() < a.value {
                a.fence.SetEventOnCompletion(a.value, a.event)?;
                WaitForSingleObject(a.event, INFINITE);
            }
        }
    }
    let us = started.elapsed().as_micros() as u64;
    if burst >= 1 {
        drop(aside);
        entry_burst::note(entry_burst::Kind::Mapped, std::panic::Location::caller(), us, entry_burst::last_size());
    }
    crate::winaudit::thread_spent(crate::winaudit::In::Mapped, us);
    MAPPED[0].fetch_add(1, Ordering::Relaxed);
    MAPPED[1].fetch_add(us, Ordering::Relaxed);
    MAPPED[2].fetch_max(us, Ordering::Relaxed);
    let n = MAPPED[0].load(Ordering::Relaxed);
    if n == 1 || n.is_multiple_of(200) {
        tracing::info!(
            "new card memory waited for until it is mapped (VICTORY_WAIT_RESIDENT=0: not), since the start: {n} times, {:.1} ms, the longest {:.1} ms; {} more covered by a wait another thread began after them (VICTORY_MAPPED_SHARE)",
            MAPPED[1].load(Ordering::Relaxed) as f64 / 1000.0,
            MAPPED[2].load(Ordering::Relaxed) as f64 / 1000.0,
            MAPPED_SHARED.load(Ordering::Relaxed)
        );
    }
    Ok(())
}

/// `VICTORY_MAPPED_CONFIRM` (on unless `0`): [`mapped`] confirms its marker
/// with [`mapping_fence`] (TaynanGT/Vice-Tay #203, ISS #200): a completed
/// value of `u64::MAX` (the device removed) passed `>= value` and a failed
/// `WaitForSingleObject` was ignored, so memory was published as mapped
/// when it was not. `0`: as before. The two never mix: the switch is read once.
fn mapped_confirm() -> bool {
    {
        // Read once, never flipped while the title runs (not `toggled!`, which
        // `VICTORY_AB` flips): the two ways keep different state.
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var_os("VICTORY_MAPPED_CONFIRM").is_none_or(|v| v != "0"))
    }
}

/// Times, microseconds and the longest of [`mapped`].
pub(crate) static MAPPED: [std::sync::atomic::AtomicU64; 3] = [const { std::sync::atomic::AtomicU64::new(0) }; 3];
/// Copies [`mapped`] has begun, per queue.
static MAPPED_BEGUN: [std::sync::atomic::AtomicU64; MAPPED_LANES] = [const { std::sync::atomic::AtomicU64::new(0) }; MAPPED_LANES];

/// The queues [`mapped`] waits with at `entry_burst` 2 (below, the first
/// alone). Each is the one queue of before, with its own lock, list, fence
/// and event: a holder sends its copy and waits for it before letting go,
/// so no list is sent again while it may still run, no event has two
/// waiters, and "a copy begun on this queue after my memory was made has
/// ended" still holds per queue for `VICTORY_MAPPED_SHARE`. The system
/// starts a copy on any queue of the device only once the mappings asked
/// for before it are done, the rule the one queue stood on.
pub(crate) const MAPPED_LANES: usize = 4;

/// The locks of [`MAPPED_LANES`]; the first is the one of before.
static ASIDES: [Mutex<Option<Aside>>; MAPPED_LANES] = [const { Mutex::new(None) }; MAPPED_LANES];

/// A queue of the first `lanes` for [`mapped`]: the first free one, else
/// the first's (one lane: the first's, as before).
fn mapped_lane(lanes: usize) -> (usize, std::sync::MutexGuard<'static, Option<Aside>>) {
    if lanes > 1 {
        for (i, lane) in ASIDES.iter().enumerate().take(lanes) {
            match lane.try_lock() {
                Ok(held) => return (i, held),
                Err(std::sync::TryLockError::Poisoned(e)) => return (i, e.into_inner()),
                Err(std::sync::TryLockError::WouldBlock) => {}
            }
        }
        // All busy: this thread's own, so waiters spread.
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let i = NEXT.fetch_add(1, Ordering::Relaxed) % lanes;
        return (i, ASIDES[i].lock().unwrap_or_else(|e| e.into_inner()));
    }
    (0, ASIDES[0].lock().unwrap_or_else(|e| e.into_inner()))
}
/// Waits of [`mapped`] left out: a copy begun after the caller's memory was
/// made had ended when the caller got the queue.
pub(crate) static MAPPED_SHARED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// `VICTORY_MAPPED_SHARE=1`: a thread that finds, once it has the queue of
/// [`mapped`], that a copy was begun (and waited for) after its memory was
/// made sends none of its own: the system started that copy only once all
/// mappings asked for before it were done, the caller's among them. Off by
/// default (each caller sends and waits for its own copy, as before).
/// TB1: 44,000 waits, 5.8 s, ~5,000 a minute in play.
fn mapped_share() -> bool {
    #[cfg(feature = "diagnostics")]
    if let Some(on) = crate::ab::pick("VICTORY_MAPPED_SHARE") {
        return on;
    }
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("VICTORY_MAPPED_SHARE").is_ok_and(|v| v.trim() == "1"))
}

/// New memory (made with [`not_resident`]) is resident when this returns.
#[track_caller]
pub(crate) fn resident(device: &ID3D12Device, object: &impl Interface) -> windows::core::Result<()> {
    if !wait_resident() {
        return Ok(());
    }
    let started = std::time::Instant::now();
    let object: ID3D12Pageable = object.cast()?;
    let objects = [Some(object)];
    // SAFETY: a live heap or resource of the device's.
    let made = unsafe { device.MakeResident(&objects) };
    let us = started.elapsed().as_micros() as u64;
    if entry_burst::level() >= 1 {
        let size = objects[0].as_ref().and_then(|o| pageable_bytes(device, o));
        entry_burst::note(entry_burst::Kind::Resident, std::panic::Location::caller(), us, size);
    }
    crate::winaudit::thread_spent(crate::winaudit::In::Resident, us);
    RESIDENT[0].fetch_add(1, Ordering::Relaxed);
    RESIDENT[1].fetch_add(us, Ordering::Relaxed);
    RESIDENT[2].fetch_max(us, Ordering::Relaxed);
    static SAID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = RESIDENT[0].load(Ordering::Relaxed);
    if n >= 1000 * (SAID.load(Ordering::Relaxed) + 1) {
        SAID.store(n / 1000, Ordering::Relaxed);
        tracing::info!(
            "new memory waited for (VICTORY_WAIT_RESIDENT=0: not), since the start: {n} times, {:.1} ms, the longest {:.1} ms",
            RESIDENT[1].load(Ordering::Relaxed) as f64 / 1000.0,
            RESIDENT[2].load(Ordering::Relaxed) as f64 / 1000.0
        );
    }
    made
}

/// The bytes of a heap or resource (`entry_burst` lines).
fn pageable_bytes(device: &ID3D12Device, object: &ID3D12Pageable) -> Option<u64> {
    if let Ok(heap) = object.cast::<ID3D12Heap>() {
        // SAFETY: a live heap.
        return Some(unsafe { heap.GetDesc() }.SizeInBytes);
    }
    let resource = object.cast::<ID3D12Resource>().ok()?;
    // SAFETY: a live resource; a plain query of the device.
    unsafe {
        let desc = resource.GetDesc();
        if desc.Dimension == D3D12_RESOURCE_DIMENSION_BUFFER {
            return Some(desc.Width);
        }
        Some(device.GetResourceAllocationInfo(0, &[desc]).SizeInBytes)
    }
}

/// Microseconds [`resident`] has waited since the start.
pub(crate) fn resident_waited_us() -> u64 {
    RESIDENT[1].load(Ordering::Relaxed)
}

/// Times, microseconds and the longest of [`resident`].
static RESIDENT: [std::sync::atomic::AtomicU64; 3] = [const { std::sync::atomic::AtomicU64::new(0) }; 3];

/// Whether memory the card was given stays with it while there is room (on
/// by default; `VICTORY_KEEP_FREED=0`: it is given back as before). A shader
/// that reads past a view (a raw load through a typed, structured or
/// constant buffer view has no end on AMD: `indirect::tests::raw_loads_past_views`)
/// or through a slot that shows wrong data reads whatever lies there, and
/// nothing happens; where memory was given back it is a page fault, and the
/// device is lost. Both losses of 2026-11-25 were reads in memory given back
/// seconds before (a block of textures; a list's scratch and a window of
/// title memory). Kept are: empty blocks of textures ([`crate::pool`]) below
/// 85 % of the card's budget, windows of title memory and staging buffers
/// for five minutes with 12 GiB of the PC's memory free, and 1 GiB of
/// scratch chunks.
pub(crate) fn keep_freed() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_KEEP_FREED").is_none_or(|v| v != "0"))
}

/// Effective idle timeout (in milliseconds) for system-RAM caches (staging
/// buffers, loose shadows, and the mapped pipeline library), scaled down
/// when free physical RAM is low. Never returns less than 2,000 ms.
/// With plenty of it five minutes ([`keep_freed`]).
pub(crate) fn ram_idle_ms(avail_phys: Option<u64>) -> u64 {
    let effective = match (avail_phys, crate::residency::headroom()) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    };
    ram_idle_for(effective, keep_freed() && !crate::residency::limited_host_ram())
}

fn ram_idle_for(avail_phys: Option<u64>, keep: bool) -> u64 {
    const GIB: u64 = 1024 * 1024 * 1024;
    const KEPT_MS: u64 = 300_000;
    if keep && avail_phys.is_some_and(|avail| avail >= 12 * GIB) {
        return KEPT_MS;
    }
    const NORMAL_MS: u64 = 10_000;
    const MODERATE_MS: u64 = 5_000;
    const HIGH_MS: u64 = 2_000;
    let Some(avail) = avail_phys else {
        return NORMAL_MS;
    };
    if avail < 2 * GIB {
        HIGH_MS
    } else if avail < 4 * GIB {
        MODERATE_MS
    } else {
        NORMAL_MS
    }
}

/// How many references are held on a host object (its COM count): ours
/// all, since the host's views and commands hold none. A buffer or texture
/// with one is held by its owner alone: no descriptor slot keeps it
/// (`HostHeap::kept`) and no list (`HostList::keep`).
pub(crate) fn references(object: &impl Interface) -> u32 {
    type Method = unsafe extern "system" fn(*mut std::ffi::c_void) -> u32;
    let raw = object.as_raw();
    // SAFETY: a live COM object, whose first three methods are those of
    // `IUnknown` (query, add a reference, release one); the pair leaves the
    // count as it was, and the release returns it. The first is not called.
    unsafe {
        let methods = *raw.cast::<*const [Method; 3]>();
        ((*methods)[1])(raw);
        ((*methods)[2])(raw)
    }
}

/// Once a second, before a submission starts: lets go of what nothing
/// names any more (copies of windows of title memory, staging buffers,
/// host copies of textures the title fills).
/// `VICTORY_SWEEP=0` keeps everything, as before.
fn sweep() {
    // The in-place probe and census, if asked for (`VICTORY_INPLACE_PROBE`).
    crate::inplace::tick();
    static ON: OnceLock<bool> = OnceLock::new();
    if !*ON.get_or_init(|| std::env::var_os("VICTORY_SWEEP").is_none_or(|v| v != "0")) {
        return;
    }
    static LAST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let now = now_ms();
    let last = LAST.load(Ordering::Relaxed);
    if now < last + 1000
        || LAST
            .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_err()
    {
        return;
    }
    // (Timed step by step for the line of [`burial`], if that is kept.)
    let mut timed = burial::Swept::begin();
    #[cfg(feature = "diagnostics")]
    crate::book::check();
    crate::autotrim::start();
    crate::residency::refresh();
    timed.step(0);
    if crate::residency::pressured() {
        trim_spare_chunks();
    }
    timed.step(1);
    let gone = trim_upload_pool_gone(upload_pool_budget());
    sweep_spares(swept::UPLOADS, gone.len(), gone);
    timed.step(2);
    let host = host();
    let memory = host.and_then(|h| h.video_memory());
    timed.step(3);
    if let Some(host) = host {
        host.trim_title_stock(memory);
    }
    timed.step(4);
    if entry_burst::level() >= 1 {
        entry_burst::tick();
    }
    timed.step(5);
    crate::pool::room(memory);
    timed.step(6);
    crate::bufferheaps::trim();
    timed.step(7);
    crate::pipeline::trim_library();
    timed.step(8);
    crate::shadow::let_go_idle();
    timed.step(9);
    crate::texture::let_go_idle();
    timed.step(10);
    crate::resource::let_go_idle();
    timed.step(11);
    timed.end();
}

pub(crate) use burial::swept;

/// `count` spares of `kind` ([`swept`]) that the sweep trimmed are let go
/// of: dropped here, by the submitting thread, as before; or, with
/// `sweep_aside` (`VICTORY_SWEEP_ASIDE`, [`crate::perf::SWEEP_ASIDE`]),
/// listed with the retired objects ([`retire_spares`]), which whoever
/// buries drops (`victory-drops`, or the thread of [`burial`]). Only for
/// what the sweep trims: who needs the memory back before going on (a
/// commit refused, a hard flush) drops in place.
pub(crate) fn sweep_spares<T: 'static>(kind: usize, count: usize, spares: T) {
    if count == 0 {
        return;
    }
    let aside = crate::perf::sweep_aside();
    burial::trimmed(kind, count, aside);
    if aside {
        retire_spares(spares);
    } else {
        drop(spares);
    }
}

/// `spares` wait with the retired objects for every submission begun or
/// queued by now, and the lag ([`bury_lag`]) after that: never dropped
/// here, whatever is running (not [`retire`]'s shortcut). No list names a
/// spare; this keeps them even from one that would.
fn retire_spares<T: 'static>(spares: T) {
    let number = burial::held_until(STARTED.load(Ordering::Acquire), crate::queue::queued());
    push_retired((number, Retired::Any(Box::new(spares))));
}

/// The number of the newest submission begun, and of the newest of which all
/// before it have finished too.
pub(crate) fn submissions() -> (u64, u64) {
    (STARTED.load(Ordering::Acquire), FINISHED.load(Ordering::Acquire))
}

/// Ticket assigned when retiring a pooled host buffer (`shadow::ExactPool`).
pub(crate) fn next_flight_ticket() -> u64 {
    STARTED.load(Ordering::Acquire) + crate::queue::queued()
}

/// Oldest flight ticket guaranteed finished and past `bury_lag()`.
pub(crate) fn landed_ticket() -> u64 {
    FINISHED.load(Ordering::Acquire).saturating_sub(bury_lag())
}

/// [`landed_ticket`] for memory of heaps handed out again
/// (`crate::bufferheaps`): at least two submissions behind, whatever
/// `VICTORY_BURY_LAG` says.
pub(crate) fn heap_landed_ticket() -> u64 {
    FINISHED.load(Ordering::Acquire).saturating_sub(bury_lag().max(2))
}

/// Releases `object` on the drop thread ([`drop_aside`]), without waiting for
/// any submission: for what the card is known to be done with.
pub(crate) fn drop_later<T: 'static>(object: T) {
    drop_aside(vec![(0, Retired::Any(Box::new(object)))]);
}

fn with_retired_shard(f: impl FnOnce(&mut std::collections::VecDeque<(u64, Retired)>)) {
    let start = RETIRED_NEXT.fetch_add(1, Ordering::Relaxed) & (RETIRED_SHARDS - 1);
    for offset in 0..RETIRED_SHARDS {
        if let Ok(mut shard) = RETIRED[(start + offset) & (RETIRED_SHARDS - 1)].try_lock() {
            f(&mut shard);
            return;
        }
    }
    let mut shard = RETIRED[start].lock().unwrap_or_else(|e| e.into_inner());
    f(&mut shard);
}

fn push_retired(entry: (u64, Retired)) {
    with_retired_shard(|queue| {
        if queue.back().is_none_or(|last| last.0 <= entry.0) {
            queue.push_back(entry);
        } else {
            let at = queue.partition_point(|e| e.0 <= entry.0);
            queue.insert(at, entry);
        }
    });
}

/// Drops `object` once every submission running now has finished: at once
/// if none is.
pub(crate) fn retire<T: 'static>(object: T) {
    // (Those the title made and the host has not begun get the next numbers.)
    let queued = crate::queue::queued();
    let started = STARTED.load(Ordering::Acquire) + queued;
    if bury_lag() == 0 && started <= FINISHED.load(Ordering::Acquire) {
        RETIREMENTS[0].fetch_add(1, Ordering::Relaxed);
        drop(object);
        return;
    }
    RETIREMENTS[1].fetch_add(1, Ordering::Relaxed);
    push_retired((started, Retired::Any(Box::new(object))));
}

/// [`retire`] for a resource.
pub(crate) fn retire_resource(object: ID3D12Resource) {
    let queued = crate::queue::queued();
    let started = STARTED.load(Ordering::Acquire) + queued;
    if bury_lag() == 0 && started <= FINISHED.load(Ordering::Acquire) {
        RETIREMENTS[0].fetch_add(1, Ordering::Relaxed);
        drop(object);
        return;
    }
    RETIREMENTS[1].fetch_add(1, Ordering::Relaxed);
    let entry = (started, Retired::Resource(object));
    let mut entry = Some(entry);
    if crate::perf::batch_retire() {
        // (A thread whose batch is gone already, ending: to the list.)
        let _ = RETIRED_BATCH.try_with(|b| {
            if let Some(e) = entry.take() {
                entry = b.borrow_mut().keep(e);
            }
        });
    }
    if let Some(entry) = entry {
        push_retired(entry);
    }
}

/// With [`crate::perf::batch_retire`] (TaynanGT/Vice-Tay#295, PREP8): the
/// resources a list-translating thread lets go wait here, up to
/// [`RetiredBatch::MOST`], and join [`RETIRED`] together, under one lock
/// instead of one each, at the end of each list it translates
/// ([`flush_retired`]), when full, and when the thread ends. A resource is
/// only ever dropped later this way, never earlier: its number is the one
/// it was let go with, and it goes into [`RETIRED`] in number order
/// ([`merge_retired`]) so [`bury`] finds it in the prefix it drops.
struct RetiredBatch {
    eligible: bool,
    entries: Vec<(u64, Retired)>,
}

impl RetiredBatch {
    const MOST: usize = 256;

    /// Keeps `entry` (None) or gives it back for [`RETIRED`] at once.
    fn keep(&mut self, entry: (u64, Retired)) -> Option<(u64, Retired)> {
        if !self.eligible {
            return Some(entry);
        }
        self.entries.push(entry);
        if self.entries.len() >= Self::MOST {
            self.flush();
        }
        None
    }

    fn flush(&mut self) {
        if self.entries.is_empty() {
            return;
        }
        with_retired_shard(|retired| merge_retired(retired, &mut self.entries));
    }
}

impl Drop for RetiredBatch {
    fn drop(&mut self) {
        self.flush();
    }
}

thread_local! {
    static RETIRED_BATCH: std::cell::RefCell<RetiredBatch> =
        const { std::cell::RefCell::new(RetiredBatch { eligible: false, entries: Vec::new() }) };
}

/// Puts `batch` (taken) into `queue`, which is in number order, keeping it
/// so: each where its number goes, after those of the same number (they
/// are near the end: a batch is at most a list's translation old).
fn merge_retired(queue: &mut std::collections::VecDeque<(u64, Retired)>, batch: &mut Vec<(u64, Retired)>) {
    batch.sort_by_key(|e| e.0);
    for entry in batch.drain(..) {
        if queue.back().is_none_or(|last| last.0 <= entry.0) {
            queue.push_back(entry);
        } else {
            let at = queue.partition_point(|e| e.0 <= entry.0);
            queue.insert(at, entry);
        }
    }
}

/// The calling thread (a list-translating one) batches the resources it
/// lets go while [`crate::perf::batch_retire`] is on.
pub(crate) fn retire_in_batches() {
    let _ = RETIRED_BATCH.try_with(|b| b.borrow_mut().eligible = true);
}

/// The calling thread's batch of retired resources joins [`RETIRED`] (each
/// list it translated; also once the switch is turned off meanwhile).
pub(crate) fn flush_retired() {
    let _ = RETIRED_BATCH.try_with(|b| b.borrow_mut().flush());
}

victory_core::launch_var!("VICTORY_BURY_LAG", "64", "Submissions an object let go waits before it is dropped (16 with little host RAM)");

/// How many submissions later than it could (the last one that may use it
/// has finished) an object let go is dropped, and a host list that has run
/// is reset, about two frames: the device losses of the night of 2026-11-25
/// were page faults in memory nothing of ours named any more, at no command
/// in particular. Objects let go while nothing runs wait as well: lists
/// recorded and not yet sent may name them. `VICTORY_BURY_LAG=0`: not.
fn bury_lag() -> u64 {
    static LAG: OnceLock<u64> = OnceLock::new();
    *LAG.get_or_init(|| {
        let default = if crate::residency::limited_host_ram() { 16 } else { 64 };
        std::env::var("VICTORY_BURY_LAG").ok().and_then(|v| v.parse().ok()).unwrap_or(default)
    })
}

/// Drops what waited for submissions up to `finished` ([`bury_lag`]). The
/// numbers come in order, but for threads that overtake each other: one of
/// those is dropped a little later than it could be.
///
/// `site`: which caller ([`burial::RELAY`] and the others). With
/// `bury_aside` (`VICTORY_BURY_ASIDE`, [`crate::perf::BURY_ASIDE`]) the
/// thread of [`burial`] does it: the caller posts the number (1) or hands
/// over what it took (2).
fn bury(finished: u64, site: usize) {
    let mode = crate::perf::bury_aside();
    let began = burial::began(mode);
    if mode == 0 || !burial::bury(finished.saturating_sub(bury_lag()), mode) {
        bury_lagged(finished, bury_lag());
    }
    burial::spent(site, began);
}

/// [`bury`] for memory the PC's shared budget needs back now: what finished
/// at least two submissions ago (`VICTORY_BURY_LAG` is kept when lower).
pub(crate) fn bury_now() {
    bury_lagged(FINISHED.load(Ordering::Acquire), bury_lag().min(2));
}

fn bury_lagged(finished: u64, lag: u64) {
    let finished = finished.saturating_sub(lag);
    let mut done = Vec::new();
    for shard in &RETIRED {
        let mut retired = shard.lock().unwrap_or_else(|e| e.into_inner());
        let n = retired.iter().take_while(|(at, _)| *at <= finished).count();
        if n > 0 {
            done.extend(retired.drain(..n));
        }
    }
    if !done.is_empty() {
        burial::handed_old(done.len());
        drop_aside(done);
    }
}

/// What [`bury`] lets go is dropped on a thread of its own (after Flamingo's
/// `drop_aside`, realblastex/flamingo run 43, and fxceless issue #1349: on an
/// RTX 5080 the relay spent 50-70 ms a frame in `bury` releasing 70-83k
/// retired objects). The final Release of a D3D12 object can take the
/// driver a while, and [`bury`] runs where a submission lands (the relay's
/// thread or the submitting one), which the next frames wait for. The
/// objects are past [`bury_lag`] already; only the thread that drops them
/// changes. `VICTORY_DROP_THREAD=0`: dropped in place, as before.
fn drop_aside(items: Vec<(u64, Retired)>) {
    use std::sync::mpsc::{Sender, channel};
    type Drops = Mutex<Sender<Vec<(u64, Retired)>>>;
    static DROPS: OnceLock<Option<Drops>> = OnceLock::new();
    let drops = DROPS.get_or_init(|| {
        if std::env::var_os("VICTORY_DROP_THREAD").is_some_and(|v| v == "0") {
            return None;
        }
        let (send, receive) = channel::<Vec<(u64, Retired)>>();
        std::thread::Builder::new()
            .name("victory-drops".into())
            .spawn(move || {
                for items in receive {
                    drop(items);
                }
            })
            .ok()
            .map(|_| Mutex::new(send))
    });
    let items = match drops {
        Some(send) => match send.lock().unwrap_or_else(|e| e.into_inner()).send(items) {
            Ok(()) => return,
            Err(e) => e.0,
        },
        None => items,
    };
    drop(items);
}

/// Objects [`retire`] dropped at once (no submission was running) and
/// kept until a running submission finished, since the start.
static RETIREMENTS: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// What the layer did to the host's objects lately, newest last (sweeps
/// that let host copies go, pipeline library calls, saves and trims): said
/// once when the host device is removed ([`log_removal_context`]), with
/// what the submitting thread and the pipeline workers were doing at that
/// moment. A device the driver removes "internally" names no command, and
/// the pass that happens to notice first names only the view it was at:
/// the three such losses of runs 72, 73 and 82 each came within 5 ms of a
/// pipeline library call that no line of the log tied to them.
/// `VICTORY_TRAIL=0`: nothing is kept and nothing is said.
static TRAIL: Mutex<std::collections::VecDeque<(u64, u32, String)>> = Mutex::new(std::collections::VecDeque::new());
/// The entries kept.
const TRAIL_MOST: usize = 96;

fn trail_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_TRAIL").is_none_or(|v| v != "0"))
}

/// Microseconds since the first call.
pub(crate) fn now_us() -> u64 {
    static EPOCH: OnceLock<std::time::Instant> = OnceLock::new();
    EPOCH.get_or_init(std::time::Instant::now).elapsed().as_micros() as u64
}

/// The calling thread, as the log's other lines name threads.
pub(crate) fn thread_id() -> u32 {
    // SAFETY: a plain query.
    unsafe { windows::Win32::System::Threading::GetCurrentThreadId() }
}

/// Notes something done to the host's objects ([`TRAIL`]); `what` is only
/// run when the trail is kept.
pub(crate) fn trail(what: impl FnOnce() -> String) {
    if !trail_on() {
        return;
    }
    let entry = (now_us(), thread_id(), what());
    let mut trail = TRAIL.lock().unwrap_or_else(|e| e.into_inner());
    if trail.len() >= TRAIL_MOST {
        trail.pop_front();
    }
    trail.push_back(entry);
}

/// What the submitting thread is doing (0 nothing: between submissions,
/// 1 preparing one, 2 waiting for the card to run it, 3 copying back what
/// it wrote), the lists of that submission, and since when ([`now_us`]).
static SUBMITTING: [std::sync::atomic::AtomicU64; 3] = [const { std::sync::atomic::AtomicU64::new(0) }; 3];

fn submitting(phase: u64, lists: usize) {
    SUBMITTING[1].store(lists as u64, Ordering::Relaxed);
    SUBMITTING[2].store(now_us(), Ordering::Relaxed);
    SUBMITTING[0].store(phase, Ordering::Relaxed);
}

/// What was going on when the host device went: whether a submission was
/// on the card, the pipeline library's state and the calls running in it,
/// and the trail.
pub(crate) fn removal_context() -> String {
    use std::fmt::Write;
    let now = now_us();
    let ms = |at: u64| now.saturating_sub(at) as f64 / 1000.0;
    let phase = match SUBMITTING[0].load(Ordering::Relaxed) {
        0 => "between submissions (nothing of ours was running on the card)",
        1 => "preparing a submission (nothing of ours was running on the card)",
        2 => "waiting for the card to run a submission",
        _ => "copying back what a submission wrote (nothing of ours was running on the card)",
    };
    let mut text = format!(
        "the submitting thread was {phase}, of {} lists, for {:.1} ms; {}; objects let go at once {} and after a running submission {}; submissions started {} finished {}",
        SUBMITTING[1].load(Ordering::Relaxed),
        ms(SUBMITTING[2].load(Ordering::Relaxed)),
        crate::pipeline::library_removal_note(),
        RETIREMENTS[0].load(Ordering::Relaxed),
        RETIREMENTS[1].load(Ordering::Relaxed),
        STARTED.load(Ordering::Relaxed),
        FINISHED.load(Ordering::Relaxed),
    );
    let trail = TRAIL.lock().unwrap_or_else(|e| e.into_inner());
    let _ = write!(text, "; the last {} things done, newest last:", trail.len());
    for (at, thread, what) in trail.iter() {
        let _ = write!(text, "\n  {:.1} ms before, thread {thread}: {what}", ms(*at));
    }
    text
}

/// Says [`removal_context`] in the log, once: called by whoever finds the
/// host device removed.
pub(crate) fn log_removal_context() {
    static SAID: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if !(trail_on() || dred_any()) || SAID.swap(true, Ordering::Relaxed) {
        return;
    }
    tracing::error!("when the host device went: {}", removal_context());
    if dred_any() {
        let data = host().map(|h| h.removal_data(&[])).unwrap_or_default();
        tracing::error!("device-removed data{}", if data.is_empty() { "; none" } else { &data });
    }
}

/// Time spent in submissions since the last frame-rate line, in
/// microseconds: preparing them on the CPU (title memory copies, texture
/// detiling), then waiting for the GPU.
static SUBMISSION_US: [std::sync::atomic::AtomicU64; 2] =
    [std::sync::atomic::AtomicU64::new(0), std::sync::atomic::AtomicU64::new(0)];

/// After submissions: shader-written ranges compared and copied back into
/// title memory (microseconds, bytes that differed), since the last
/// frame-rate line.
static COPY_BACK: [std::sync::atomic::AtomicU64; 2] =
    [std::sync::atomic::AtomicU64::new(0), std::sync::atomic::AtomicU64::new(0)];

/// Of [`COPY_BACK`]'s time (PREP8): microseconds waited for the card to
/// fetch what shaders wrote in its memory (the relay's copy-queue round
/// trip, or the submitting thread's in `card_back`), and the bytes fetched.
static COPY_BACK_WAIT: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// The card's clock, for the frame line of every run, in microseconds since
/// the last one: how long the card had nothing of ours queued; how much of
/// that while the thread that holds the submission lock was working (the
/// card idle behind us: preparing and copying back are done with the card
/// standing); and how long that thread stood waiting for the card.
///
/// Every send of lists to the queue is followed by a signal on a fence of
/// the clock's own ([`Host::card_sent`]). A thread of the clock waits for
/// the newest signal and notes the moment the card reached it with nothing
/// newer sent; the next send ends that idle stretch.
static CARD_CLOCK_US: [std::sync::atomic::AtomicU64; 3] = [const { std::sync::atomic::AtomicU64::new(0) }; 3];

/// Of the thread that holds the submission lock: the microseconds it has
/// worked so far (preparing, copying back; not its waits for the card), and
/// since when it works now ([`now_us`] plus one; 0: it does not).
static WORKING: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// The thread that holds the submission lock starts (`on`) or stops
/// working; whether it worked until now.
fn working(on: bool) -> bool {
    let now = now_us() + 1;
    let since = WORKING[1].swap(if on { now } else { 0 }, Ordering::Relaxed);
    if since != 0 {
        WORKING[0].fetch_add(now.saturating_sub(since), Ordering::Relaxed);
    }
    since != 0
}

/// [`WORKING`] as of now: microseconds worked so far.
fn worked() -> u64 {
    let since = WORKING[1].load(Ordering::Relaxed);
    let now = if since != 0 { (now_us() + 1).saturating_sub(since) } else { 0 };
    WORKING[0].load(Ordering::Relaxed) + now
}

/// The thread that holds the submission lock stood waiting for the card
/// from `since` until now ([`CARD_CLOCK_US`]).
fn stood(since: std::time::Instant) {
    CARD_CLOCK_US[2].fetch_add(since.elapsed().as_micros() as u64, Ordering::Relaxed);
}

/// What [`CARD_CLOCK_US`] is measured with.
struct CardClock {
    fence: ID3D12Fence,
    /// Signals sent so far; and, while the card has reached the last of
    /// them, since when and what [`worked`] said then.
    state: Mutex<(u64, Option<(std::time::Instant, u64)>)>,
    sent: std::sync::Condvar,
}

// SAFETY: a fence (free-threaded) behind a lock.
unsafe impl Send for CardClock {}
// SAFETY: as above.
unsafe impl Sync for CardClock {}

/// The clock's thread: waits for the newest signal sent and notes when the
/// card got there with nothing newer behind it.
fn card_clock_watch(clock: &'static CardClock) {
    // SAFETY: a plain event of our own.
    let Ok(event) = (unsafe { CreateEventW(None, false, false, None) }) else {
        return;
    };
    let mut seen = 0;
    loop {
        let target = {
            let mut state = clock.state.lock().unwrap_or_else(|e| e.into_inner());
            while state.0 == seen {
                state = clock.sent.wait(state).unwrap_or_else(|e| e.into_inner());
            }
            state.0
        };
        // SAFETY: the clock's fence and this thread's event.
        unsafe {
            if clock.fence.SetEventOnCompletion(target, event).is_ok() {
                WaitForSingleObject(event, INFINITE);
            }
        }
        seen = target;
        let mut state = clock.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.0 == target && state.1.is_none() {
            state.1 = Some((std::time::Instant::now(), worked()));
        }
    }
}

/// For the frame-rate line: [`CARD_CLOCK_US`] per frame, `ms` being the
/// frame's time.
fn card_clock_line(frames: f64, ms: f64) {
    let [idle, behind, stood] = [0, 1, 2].map(|i| CARD_CLOCK_US[i].swap(0, Ordering::Relaxed) as f64 / 1000.0 / frames);
    tracing::info!(
        "the card's clock per frame: nothing of ours queued {idle:.1} ms (the card about {:.0}% busy by this count), \
         {behind:.1} ms of that while the submitting thread was working (the card idle behind us), the rest while the title \
         had not submitted; the submitting thread stood waiting for the card {stood:.1} ms",
        if ms > 0.0 { (100.0 * (1.0 - idle / ms)).clamp(0.0, 100.0) } else { 0.0 }
    );
}

/// Of the preparing: title memory copies (microseconds, bytes) and texture
/// refreshes (microseconds, bytes hashed), since the last frame-rate line.
pub(crate) static PREPARING: [std::sync::atomic::AtomicU64; 4] = [
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
];

/// Host buffers made since the start, as (count, bytes): in the upload heap
/// (staging, list scratch), shared with the processor (host copies of title
/// memory) and the graphics card's own (indirect arguments, twins' copies).
/// For the memory line: against what is alive, they show what was let go.
pub(crate) static MADE: [std::sync::atomic::AtomicU64; 6] = [const { std::sync::atomic::AtomicU64::new(0) }; 6];

/// What of that is alive now, for the memory line (`MADE` counts what was
/// ever made: 42,607 upload buffers, 77.9 GB, in five minutes of run 60,
/// and nothing said how many were alive): host lists; the lists' scratch
/// chunks and their bytes; of those, the chunks no list holds (kept for the
/// next list, [`Spare`]) and their bytes; chunks taken from those kept
/// instead of made, since the start; and the lists' other upload buffers
/// (texture data copied from buffers, scratch too big for a chunk) and
/// their bytes.
pub(crate) static ALIVE: [std::sync::atomic::AtomicU64; 8] = [const { std::sync::atomic::AtomicU64::new(0) }; 8];

/// About host lists, for the memory line: lists made by the host since the
/// start; preludes made (a list's second allocator and list, made when it
/// first needs one, [`lazy_prelude`]); and, in diagnostics builds, the
/// bytes the process's private memory grew by while lists were being made
/// (what a list costs: host objects with the driver's command memory; 631
/// lists were alive in run 65, each with a prelude it may never use).
/// Then the lists alive that were never reset since they were made: the
/// host sides of title lists the title made and has not used (a host list
/// cost 0.68 MB of private memory in run 69: 431 MB for the 632 the title
/// makes at its start).
pub(crate) static LISTS: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// The process's private bytes (diagnostics: around the making of lists).
#[cfg(feature = "diagnostics")]
fn private_bytes() -> u64 {
    use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let mut c = PROCESS_MEMORY_COUNTERS {
        cb: size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
        ..Default::default()
    };
    // SAFETY: our own process and a sized structure.
    unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut c, c.cb) };
    c.PagefileUsage as u64
}

/// What the runtime does when the host GPU fails for good: report it like a
/// crash and end the run. The console has no such state, and carrying on
/// draws nothing at seconds per frame.
static ON_FAILURE: OnceLock<fn(&str) -> !> = OnceLock::new();

/// Sets what a host GPU failure does (the runtime's crash report).
pub fn on_failure(report: fn(&str) -> !) {
    let _ = ON_FAILURE.set(report);
}

/// Ends the run on a host GPU failure: what failed, the removal reason and
/// the debug layer's first error, if any (`VICTORY_D3D12_DEBUG=1` in a
/// diagnostics build names the command).
pub(crate) fn fail(what: std::fmt::Arguments) -> ! {
    let mut text = what.to_string();
    if let Some(host) = host() {
        // SAFETY: a plain query.
        if let Err(e) = unsafe { host.device.GetDeviceRemovedReason() } {
            text.push_str(&format!("; device removed: {e}"));
            // A snapshot of memory, once; the failure report below is the original error.
            crate::oomrec::state(host, crate::oomrec::StateKind::DeviceRemoved, Some(e.code().0));
            log_removal_context();
        }
        match host.log_messages() {
            Some(first) => text.push_str(&format!("; debug layer: {first}")),
            None if host.messages.is_none() => text.push_str(
                "; a diagnostics build with VICTORY_D3D12_DEBUG=1 names the command",
            ),
            None => {}
        }
    }
    tracing::error!("{text}");
    // Tests have no log: the reason goes to their output.
    #[cfg(test)]
    eprintln!("host GPU failure: {text}");
    match ON_FAILURE.get() {
        Some(report) => report(&text),
        None => std::process::abort(),
    }
}

static HOST: OnceLock<Option<Host>> = OnceLock::new();

/// The host GPU if it is made already.
#[cfg(feature = "diagnostics")]
pub(crate) fn made_host() -> Option<&'static Host> {
    HOST.get()?.as_ref()
}

impl Host {
    /// Ticks a second of the timestamps of the host queue's lists (0 if not
    /// known): `crate::streamline` times DLSS on the card with them.
    pub(crate) fn timestamp_frequency(&self) -> u64 {
        // SAFETY: a plain query.
        unsafe { self.queue.GetTimestampFrequency() }.unwrap_or(0)
    }
}

/// The host GPU, created on first use; `None` without one (a run then
/// behaves as before: nothing executes).
pub(crate) fn host() -> Option<&'static Host> {
    HOST.get_or_init(|| match create() {
        Ok(host) => Some(host),
        Err(e) => {
            tracing::warn!(error = %e, "no host D3D12 device; command lists will not run");
            None
        }
    })
    .as_ref()
}

/// `VICTORY_VRAM_BALLAST_MB=N`: N MB of the card's own memory held from the
/// start to the exit, so a big card behaves as a small one (its usage and the
/// room left are what our gates and sweeps see).
fn vram_ballast_mb() -> Option<u64> {
    ballast_from(std::env::var("VICTORY_VRAM_BALLAST_MB").ok().as_deref())
}

pub(crate) fn ballast_from(raw: Option<&str>) -> Option<u64> {
    raw.and_then(|v| v.trim().parse::<u64>().ok()).filter(|&mb| mb > 0)
}

/// Sizes (MB) of the buffers that make `total_mb`: 256 MB each, the rest last.
pub(crate) fn ballast_chunks(total_mb: u64) -> Vec<u64> {
    let mut v = vec![256; (total_mb / 256) as usize];
    if total_mb % 256 > 0 {
        v.push(total_mb % 256);
    }
    v
}

/// What holds the ballast until the process ends.
static BALLAST: Mutex<Vec<ID3D12Resource>> = Mutex::new(Vec::new());

fn hold_ballast(device: &ID3D12Device, queue: &ID3D12CommandQueue, adapter: Option<&IDXGIAdapter3>, total_mb: u64) {
    let heap = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_DEFAULT,
        ..Default::default()
    };
    let mut held: Vec<ID3D12Resource> = Vec::new();
    let mut mb_held = 0u64;
    for mb in ballast_chunks(total_mb) {
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: mb << 20,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            ..Default::default()
        };
        let mut buffer: Option<ID3D12Resource> = None;
        // SAFETY: plain creation of a device-local buffer, made resident at once.
        let made = unsafe {
            device
                .CreateCommittedResource(
                    &heap,
                    D3D12_HEAP_FLAG_NONE,
                    &desc,
                    D3D12_RESOURCE_STATE_COMMON,
                    None,
                    &mut buffer,
                )
                .and_then(|()| {
                    let b = buffer.as_ref().ok_or_else(windows::core::Error::empty)?;
                    let pageable: ID3D12Pageable = b.cast()?;
                    device.MakeResident(&[Some(pageable)])
                })
        };
        match (made, buffer) {
            (Ok(()), Some(b)) => {
                mb_held += mb;
                held.push(b);
            }
            (Err(e), _) => {
                tracing::warn!(error = %e, mb, "VRAM ballast: a buffer could not be made");
                break;
            }
            _ => break,
        }
    }
    // Touch each once (a copy of 64 KiB from the first) so the driver backs them.
    // SAFETY: a short copy list on the direct queue, waited for.
    let touched = unsafe {
        (|| -> windows::core::Result<()> {
            let allocator: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)?;
            let list: ID3D12GraphicsCommandList =
                device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None)?;
            if let Some((first, rest)) = held.split_first() {
                for b in rest {
                    list.CopyBufferRegion(b, 0, first, 0, 64 << 10);
                }
            }
            list.Close()?;
            queue.ExecuteCommandLists(&[Some(list.cast()?)]);
            let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE)?;
            let event = CreateEventW(None, false, false, None)?;
            queue.Signal(&fence, 1)?;
            fence.SetEventOnCompletion(1, event)?;
            WaitForSingleObject(event, INFINITE);
            let _ = windows::Win32::Foundation::CloseHandle(event);
            Ok(())
        })()
    };
    if let Err(e) = touched {
        tracing::warn!(error = %e, "VRAM ballast: touch failed");
    }
    let mut local = (0u64, 0u64);
    if let Some(a) = adapter {
        let mut info = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
        // SAFETY: a plain query that fills our structure.
        if unsafe { a.QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, &mut info) }.is_ok() {
            local = (info.Budget >> 20, info.CurrentUsage >> 20);
        }
    }
    tracing::info!(
        "VRAM ballast: {} MB held, local budget now {} MB ({} MB in use, {} MB left)",
        mb_held,
        local.0,
        local.1,
        local.0.saturating_sub(local.1)
    );
    BALLAST.lock().unwrap_or_else(|e| e.into_inner()).extend(held);
}

fn create() -> windows::core::Result<Host> {
    // SAFETY: plain D3D12 object creation with valid descriptions.
    unsafe {
        // The debug layer only in builds with diagnostics.
        let debug = cfg!(feature = "diagnostics") && crate::switch::on("VICTORY_D3D12_DEBUG");
        if debug {
            let mut layer: Option<ID3D12Debug> = None;
            match D3D12GetDebugInterface(&mut layer) {
                Ok(()) => layer.iter().for_each(|l| l.EnableDebugLayer()),
                Err(e) => tracing::warn!(error = %e, "no D3D12 debug layer"),
            }
            // GPU-based validation (`VICTORY_D3D12_GBV`): out-of-range
            // descriptor heap indices and the like become messages naming
            // the command instead of page faults. Without state tracking
            // (directly indexed textures are not transitioned).
            if crate::switch::on("VICTORY_D3D12_GBV")
                && let Some(l) = &layer
            {
                if let Ok(d1) = l.cast::<ID3D12Debug1>() {
                    d1.SetEnableGPUBasedValidation(true);
                }
                if let Ok(d2) = l.cast::<ID3D12Debug2>() {
                    d2.SetGPUBasedValidationFlags(
                        D3D12_GPU_BASED_VALIDATION_FLAGS_DISABLE_STATE_TRACKING,
                    );
                }
                tracing::info!("GPU-based validation on");
            }
        }
        // Diagnostics: device-removed data (the command that faulted, the
        // faulting address), read when the device is removed.
        if dred_any() {
            let mut dred: Option<ID3D12DeviceRemovedExtendedDataSettings> = None;
            if D3D12GetDebugInterface(&mut dred).is_ok()
                && let Some(dred) = dred
            {
                if dred_on() || dred_light() {
                    dred.SetAutoBreadcrumbsEnablement(D3D12_DRED_ENABLEMENT_FORCED_ON);
                }
                dred.SetPageFaultEnablement(D3D12_DRED_ENABLEMENT_FORCED_ON);
                tracing::info!(
                    breadcrumbs = dred_on() || dred_light(),
                    markers = dred_on(),
                    "crash tracing on (device-removed data)"
                );
            } else {
                tracing::warn!("crash tracing asked for and not there: no device-removed data settings");
            }
        }
        let mut device: Option<ID3D12Device> = None;
        // Diagnostics: the software adapter, on which a shader's wild access
        // is an access violation in this process (a crash report with the
        // address and instruction) instead of a GPU fault and driver reset.
        if cfg!(feature = "diagnostics") && crate::switch::on("VICTORY_D3D12_WARP") {
            let adapter = warp_adapter()?;
            D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_12_0, &mut device)?;
            tracing::info!("host device on the software adapter (WARP)");
        } else {
            let made = D3D12CreateDevice(None, D3D_FEATURE_LEVEL_12_0, &mut device);
            // The runtime this runs on (`D3D12\` beside the exe or Windows'
            // own), also when the device was refused.
            crate::d3d12core::log();
            made?;
            // Whether a GPU hang ends the run or freezes the PC (#1054).
            crate::tdr::log();
        }
        let device = device.ok_or_else(windows::core::Error::empty)?;
        // Before anything is made with it (`VICTORY_RECORD`).
        #[cfg(feature = "diagnostics")]
        crate::replay::record::from_env(&device);
        // The samplers of the cache's list are the device's first, before
        // any heap, view or root signature (`VICTORY_SAMPLER_FIRST`).
        crate::pipeline::device_made(&device);
        // `VICTORY_D3D12_BACKGROUND=0`: the runtime's background work (the
        // driver compiling shaders again on the "D3D Background Thread"s,
        // for minutes after pipelines were made or loaded) is switched off.
        // An experiment: while those threads ran, the same shot took
        // 1,000-1,200 ms a frame, and 830-950 ms from the moment they
        // stopped (run 54, 08:32:01 to 08:32:06). Left as it is by default:
        // whether the card is slower with the shaders it then keeps is not
        // known.
        if std::env::var_os("VICTORY_D3D12_BACKGROUND").is_some_and(|v| v == "0")
            && let Ok(device6) = device.cast::<ID3D12Device6>()
        {
            let set = device6.SetBackgroundProcessingMode(
                D3D12_BACKGROUND_PROCESSING_MODE_DISABLE_BACKGROUND_WORK,
                D3D12_MEASUREMENTS_ACTION_KEEP_ALL,
                None,
                None,
            );
            tracing::info!(ok = set.is_ok(), "the host's background shader work is switched off (VICTORY_D3D12_BACKGROUND=0)");
        }
        // the widest wave the GPU runs: 32 (NVIDIA) gets console wave64 compute programs whose
        // cross-lane code stays in 32-lane halves translated for waves of 32
        let mut o1 = D3D12_FEATURE_DATA_D3D12_OPTIONS1::default();
        if device
            .CheckFeatureSupport(D3D12_FEATURE_D3D12_OPTIONS1, (&raw mut o1).cast(), size_of_val(&o1) as u32)
            .is_ok()
        {
            tracing::info!(min = o1.WaveLaneCountMin, max = o1.WaveLaneCountMax, "host wave lanes");
            victory_shader::emit::set_host_max_wave(o1.WaveLaneCountMax);
            // (RDNA has waves of 32 and 64, the vendor's older cards of 64 alone.)
            let amd = crate::indirect::amd(&device);
            victory_shader::emit::set_host_rdna(amd && o1.WaveLaneCountMin == 32 && o1.WaveLaneCountMax == 64);
        }
        // What later work depends on, in every run's log (tiers as the API
        // numbers them: 10 is 1.0; 0 where a query fails). After flamingo
        // 87afcb05b.
        {
            let mut o = D3D12_FEATURE_DATA_D3D12_OPTIONS::default();
            let mut o5 = D3D12_FEATURE_DATA_D3D12_OPTIONS5::default();
            let mut o7 = D3D12_FEATURE_DATA_D3D12_OPTIONS7::default();
            let mut o16 = D3D12_FEATURE_DATA_D3D12_OPTIONS16::default();
            let _ = device.CheckFeatureSupport(D3D12_FEATURE_D3D12_OPTIONS, (&raw mut o).cast(), size_of_val(&o) as u32);
            let _ = device.CheckFeatureSupport(D3D12_FEATURE_D3D12_OPTIONS5, (&raw mut o5).cast(), size_of_val(&o5) as u32);
            let _ = device.CheckFeatureSupport(D3D12_FEATURE_D3D12_OPTIONS7, (&raw mut o7).cast(), size_of_val(&o7) as u32);
            let _ = device.CheckFeatureSupport(D3D12_FEATURE_D3D12_OPTIONS16, (&raw mut o16).cast(), size_of_val(&o16) as u32);
            tracing::info!(
                ray_tracing = o5.RaytracingTier.0,
                binding = o.ResourceBindingTier.0,
                mesh = o7.MeshShaderTier.0,
                upload_heaps = o16.GPUUploadHeapSupported.as_bool(),
                "host capabilities"
            );
        }
        // Whether windows can lie in the card's memory (`VICTORY_WINDOWS_BAR_MB`,
        // `VICTORY_SEND_BAR`), said at the start of every run and in every
        // memory line, not only when a switch first asks.
        mapped_card_memory_of(&device);
        let messages = debug
            .then(|| device.cast::<ID3D12InfoQueue>().ok())
            .flatten();
        // Streamline is given the device (DLSS, `VICTORY_DLSS`); for frame
        // generation (`VICTORY_FRAMEGEN`) the direct queue is made through
        // its device proxy.
        let queue: ID3D12CommandQueue = match crate::streamline::device_made(&device) {
            Some(queue) => queue,
            None => device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
                ..Default::default()
            })?,
        };
        let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE)?;
        let event = CreateEventW(None, false, false, None)?;
        let rtvs: ID3D12DescriptorHeap =
            device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_RTV,
                NumDescriptors: RTV_RING,
                ..Default::default()
            })?;
        let rtv_cpu = rtvs.GetCPUDescriptorHandleForHeapStart().ptr;
        let rtv_size = device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_RTV);
        let dsvs: ID3D12DescriptorHeap =
            device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_DSV,
                NumDescriptors: RTV_RING,
                ..Default::default()
            })?;
        let dsv_cpu = dsvs.GetCPUDescriptorHandleForHeapStart().ptr;
        let dsv_size = device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_DSV);
        let adapter = CreateDXGIFactory2::<IDXGIFactory4>(DXGI_CREATE_FACTORY_FLAGS(0))
            .and_then(|factory| factory.EnumAdapterByLuid::<IDXGIAdapter3>(device.GetAdapterLuid()))
            .ok();
        tracing::info!("host D3D12 device ready");
        crate::upload::reserve_early();
        if let Some(mb) = vram_ballast_mb() {
            hold_ballast(&device, &queue, adapter.as_ref(), mb);
        }
        Ok(Host {
            device,
            queue,
            fence,
            submitted: Mutex::new(0),
            event,
            rtvs,
            rtv_cpu,
            rtv_size,
            dsvs,
            dsv_cpu,
            dsv_size,
            next_dsv: AtomicU32::new(0),
            messages,
            next_rtv: AtomicU32::new(0),
            presenter: Mutex::new(None),
            title_stock: Default::default(),
            adapter,
            fallback_view: OnceLock::new(),
            fallback_sampler: OnceLock::new(),
        })
    }
}

impl Host {
    /// The driver's version, as the system counts it (0: not known).
    pub(crate) fn driver(&self) -> i64 {
        let adapter = self.adapter.as_ref();
        // SAFETY: a plain query.
        adapter.map_or(0, |a| unsafe { a.CheckInterfaceSupport(&IDXGIDevice::IID) }.unwrap_or(0))
    }
}

/// DXGI may return hardware for `EnumWarpAdapter` (notably under Proton).
/// Reject it before creating a device in diagnostics' software-only mode.
pub(crate) fn warp_adapter() -> windows::core::Result<IDXGIAdapter> {
    // SAFETY: plain DXGI adapter queries.
    unsafe {
        let factory: IDXGIFactory4 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0))?;
        let adapter: IDXGIAdapter = factory.EnumWarpAdapter()?;
        let desc = adapter.cast::<IDXGIAdapter1>()?.GetDesc1()?;
        if desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 == 0 {
            tracing::warn!(
                vendor = format_args!("{:#x}", desc.VendorId),
                flags = format_args!("{:#x}", desc.Flags),
                "DXGI did not identify the WARP adapter as software; refusing device"
            );
            return Err(windows::core::Error::from_hresult(
                windows::Win32::Foundation::E_FAIL,
            ));
        }
        Ok(adapter)
    }
}

#[cfg(test)]
#[path = "host/tests/tests.rs"]
mod tests;

/// The batches of clamped records in one scratch buffer
/// ([`HostList::batch_place`]).
const BATCHES: u32 = 8;

/// A host command list and its allocator, always used together.
pub(crate) struct HostList {
    allocator: ID3D12CommandAllocator,
    pub(crate) list: ID3D12GraphicsCommandList,
    /// Work for submission time, in recorded order.
    deferred: Mutex<Deferred>,
    /// Upload memory for data the list's draws make (expanded vertices),
    /// reused after a reset.
    scratch: Mutex<Scratch>,
    /// Host texture states the list assumes, by host copy: at its start and
    /// at its end. Lists are recorded on many threads and run in submission
    /// order, so the transitions from a texture's real state are made at
    /// submission, in `prelude`. Holding the copies keeps every texture the
    /// list names alive until it is reset, even if the title releases the
    /// resource first.
    states: Mutex<States>,
    /// What the list does with depth textures that have a colour twin, by
    /// twin ([`TwinUse`]).
    twins: Mutex<ByCopy<TwinUse>>,
    /// Whether the draw or dispatch being recorded writes any twin (`PR #347`
    /// fast-path so `twins_written` skips locking `twins` otherwise).
    twins_writing: std::sync::atomic::AtomicBool,
    /// The list that runs those transitions just before this one, made
    /// when the list first has such transitions ([`lazy_prelude`]).
    prelude: prelude_pool::Slot,
    /// The pipelines the list binds, for reports of slow submissions.
    pipelines: std::sync::Arc<Mutex<std::collections::BTreeSet<String>>>,
    /// What its indirect executions ran, for the report of a removed device.
    #[cfg(feature = "diagnostics")]
    indirects: indirects::Shared,
    /// The work its indirect executions may still do (`indirect`): a
    /// shader-writable word, zeroed when the list is submitted, and after
    /// it what the clamp notes about mesh records. In memory the CPU maps.
    budget: OnceLock<Option<(ID3D12Resource, usize)>>,
    /// The same words in the card's own memory ([`card_budget`]), which the
    /// clamp uses instead when there is one: zeroed in the list before its
    /// first clamp, its notes copied to `budget` when the list closes.
    card_budget: OnceLock<Option<ID3D12Resource>>,
    /// Device-local scratch buffer for clamped indirect arguments (`indirect`),
    /// grown to the largest indirect execution recorded on the list.
    indirect_args: Mutex<Option<(ID3D12Resource, u64)>>,
    /// Scratch buffers of the batched clamps (`crate::indirect::batch`), and
    /// how many batches of this recording have a place in them.
    batch_args: Mutex<(Vec<ID3D12Resource>, u32)>,
    /// Refreshes of host copies that a thread of ours is still finding, and
    /// where among the list's steps they belong ([`aside`]).
    coming: Mutex<Option<(usize, std::sync::Arc<aside::Coming>)>>,
    /// The heap pass asked for and carried since the reset
    /// (`crate::passframe`, counters only).
    pub(crate) pass_note: crate::passframe::Note,
    /// Another number each time something changes that what a draw reads
    /// depends on ([`HostList::changed_something`]); no two lists have the
    /// same.
    epoch: std::sync::atomic::AtomicU64,
    /// The upscaling (`crate::streamline`) recorded in the list, noted for
    /// the present after its submission; 0 for none.
    upscale: std::sync::atomic::AtomicU64,
    /// The copy of the colour without the interface (`crate::streamline`)
    /// recorded in the list, noted likewise; 0 for none.
    hudless: std::sync::atomic::AtomicU64,
    /// Counts the list in [`ALIVE`] while it lives.
    _alive: Counted,
    /// The texts of the markers `note_op` set, in order (for device-removed
    /// data without marker texts), with the host GPU range a copy reads.
    #[cfg(feature = "diagnostics")]
    notes: std::sync::Arc<Mutex<Vec<Note>>>,
    /// With `VICTORY_GPU_TIMING`: a GPU timestamp before each noted command
    /// and at the end, and where they are read back.
    #[cfg(feature = "diagnostics")]
    stamps: OnceLock<Option<(ID3D12QueryHeap, ID3D12Resource)>>,
}

/// A list's prelude: an allocator and a closed list.
type Prelude = (ID3D12CommandAllocator, ID3D12GraphicsCommandList);

/// Whether a host list's prelude is made when the list first needs one. A
/// prelude runs the texture transitions and twin copies a list needs before
/// it; lists that name no texture never have one, and every host list was
/// made with one all the same: twice the host objects per list, for the
/// title's 630 lists and for every list made anew.
/// `VICTORY_LAZY_PRELUDE=0`: made with the list, as before.
fn lazy_prelude() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_LAZY_PRELUDE").is_none_or(|v| v != "0"))
}

/// Timestamps per list (diagnostics); commands past them are not timed.
#[cfg(feature = "diagnostics")]
const STAMPS: u32 = 4096;

/// A marker's text and the host range its command reads (diagnostics).
#[cfg(feature = "diagnostics")]
type Note = (String, Option<(u64, u64)>);

type States = ByCopy<(u32, u32, std::sync::Arc<crate::resource::HostTexture>)>;

/// What a list does with a depth texture that has a colour twin
/// ([`crate::resource::Twin`]). Lists are recorded on many threads and run
/// in submission order, so a list cannot know which side an earlier list
/// leaves behind: it notes which sides it uses as it finds them, and its
/// prelude copies one side into the other at submission if that side is
/// behind then. From its first use of a side on, the list knows.
struct TwinUse {
    /// The depth texture (the title resource's host copy) and its twin.
    depth: std::sync::Arc<crate::resource::HostTexture>,
    twin: std::sync::Arc<crate::resource::Twin>,
    /// The sides (depth texture, twin) the list uses as it finds them.
    needs: [bool; 2],
    /// Whether each side lacks what the other was written last, where the
    /// list is now; `None`: as the list found it.
    behind: [Option<bool>; 2],
    /// The draw or dispatch being prepared writes the twin.
    writing: bool,
    /// The depth plane's twin holds what the plane lacks although the list
    /// copied the twins since: the plane's pass waits for the list's close.
    late: bool,
}

/// The pass that draws the twin of a depth plane into the plane: one
/// triangle over each mip of each slice, its pixel shader writing the
/// twin's texel as the depth, with the depth test "always" and no stencil
/// (the stencil plane is copied through a buffer and not touched here).
///
/// A 16-bit twin holds whole steps of 1/65535, and the depth written is
/// the step times the float nearest 1/65535 (0x37800080). That is how
/// The title's tiled lighting computes the depth of the
/// rectangles it then draws with the test "equal", one class of materials
/// a draw (all six of its vertex shaders multiply the class number by that
/// constant), so the pass and the draw give the host the same float, and
/// the host turns the same float into the same 24 bits. The step divided
/// by 65535 is another float for 512 of the 65,536 steps (none under 257),
/// and lands in another 24-bit step for 127 of them (none under 385).
const PLANE_CORNERS: &str = r#"
float4 corner(uint i : SV_VertexID) : SV_Position {
    return float4(float(i & 1) * 4.0 - 1.0, float(i >> 1) * 4.0 - 1.0, 0.0, 1.0);
}
"#;
const PLANE_STEPS: &str = r#"
#define RS "DescriptorTable(SRV(t0), visibility = SHADER_VISIBILITY_PIXEL)"
Texture2DArray<uint> twin : register(t0);
[RootSignature(RS)]
float plane(float4 p : SV_Position) : SV_Depth {
    return float(twin.Load(int4(int2(p.xy), 0, 0))) * asfloat(0x37800080);
}
"#;
const PLANE_FLOATS: &str = r#"
#define RS "DescriptorTable(SRV(t0), visibility = SHADER_VISIBILITY_PIXEL)"
Texture2DArray<float> twin : register(t0);
[RootSignature(RS)]
float plane(float4 p : SV_Position) : SV_Depth {
    return twin.Load(int4(int2(p.xy), 0, 0));
}
"#;

/// Views of twins the pass reads, in a heap of ours used as a ring.
/// shortcut: a view must last until its list has run; with one or two
/// passes a frame the ring is far from coming round.
const PLANE_VIEWS: u32 = 256;

/// What the pass draws with: the heap of its views of twins, and per kind
/// of twin (16-bit steps or floats) and depth format the root signature
/// and pipeline, made when first needed (`None`: the host refused).
struct PlanePass {
    views: ID3D12DescriptorHeap,
    cpu: usize,
    gpu: u64,
    step: u32,
    next: AtomicU32,
    made: Mutex<Vec<(bool, i32, Option<PlanePipeline>)>>,
}

/// The pass's root signature and pipeline for one kind of twin and one
/// depth format.
type PlanePipeline = (ID3D12RootSignature, ID3D12PipelineState);

// SAFETY: D3D12 objects are free-threaded.
unsafe impl Send for PlanePass {}
// SAFETY: as above.
unsafe impl Sync for PlanePass {}

fn plane_pass() -> Option<&'static PlanePass> {
    static PASS: OnceLock<Option<PlanePass>> = OnceLock::new();
    PASS.get_or_init(|| {
        let host = host()?;
        let kind = D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV;
        // SAFETY: plain heap creation and queries.
        unsafe {
            let views: ID3D12DescriptorHeap = host
                .device
                .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: kind,
                    NumDescriptors: PLANE_VIEWS,
                    Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                    NodeMask: 0,
                })
                .ok()?;
            Some(PlanePass {
                cpu: views.GetCPUDescriptorHandleForHeapStart().ptr,
                gpu: views.GetGPUDescriptorHandleForHeapStart().ptr,
                step: host.device.GetDescriptorHandleIncrementSize(kind),
                views,
                next: AtomicU32::new(0),
                made: Mutex::default(),
            })
        }
    })
    .as_ref()
}

/// Compiles function `entry` of `source` for `target` with the system's
/// compiler, as the indirect-argument clamp is (`crate::indirect`).
pub(crate) fn compile(
    source: &str,
    entry: windows::core::PCSTR,
    target: windows::core::PCSTR,
) -> windows::core::Result<Vec<u8>> {
    use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
    use windows::Win32::Graphics::Direct3D::ID3DBlob;
    let mut code: Option<ID3DBlob> = None;
    let mut errors: Option<ID3DBlob> = None;
    // SAFETY: the source and names live through the call; out pointers ours.
    let compiled = unsafe {
        D3DCompile(
            source.as_ptr().cast(),
            source.len(),
            windows::core::s!("victory"),
            None,
            None,
            entry,
            target,
            0,
            0,
            &mut code,
            Some(&mut errors),
        )
    };
    if let Err(e) = compiled {
        if let Some(errors) = errors {
            // SAFETY: the blob's own bytes.
            let text = unsafe {
                std::slice::from_raw_parts(
                    errors.GetBufferPointer().cast::<u8>(),
                    errors.GetBufferSize(),
                )
            };
            tracing::warn!("a shader of ours: {}", String::from_utf8_lossy(text));
        }
        return Err(e);
    }
    let code = code.ok_or_else(windows::core::Error::empty)?;
    // SAFETY: the blob's own bytes.
    let bytes = unsafe {
        std::slice::from_raw_parts(code.GetBufferPointer().cast::<u8>(), code.GetBufferSize())
    };
    Ok(bytes.to_vec())
}

impl PlanePass {
    /// The root signature and pipeline for a twin of 16-bit steps (`steps`)
    /// or of floats and the depth format `format`.
    fn pipeline(&self, steps: bool, format: DXGI_FORMAT) -> Option<PlanePipeline> {
        let mut made = self.made.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, _, pipeline)) = made.iter().find(|m| (m.0, m.1) == (steps, format.0)) {
            return pipeline.clone();
        }
        let pipeline = match Self::make(steps, format) {
            Ok(pipeline) => Some(pipeline),
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    steps,
                    format = format.0,
                    "no pipeline to draw a depth plane from its twin: such planes stay as they are"
                );
                None
            }
        };
        made.push((steps, format.0, pipeline.clone()));
        pipeline
    }

    fn make(steps: bool, format: DXGI_FORMAT) -> windows::core::Result<PlanePipeline> {
        use windows::core::s;
        let device = &host().ok_or_else(windows::core::Error::empty)?.device;
        let vs = compile(PLANE_CORNERS, s!("corner"), s!("vs_5_1"))?;
        let source = if steps { PLANE_STEPS } else { PLANE_FLOATS };
        let ps = compile(source, s!("plane"), s!("ps_5_1"))?;
        let code = |bytes: &[u8]| D3D12_SHADER_BYTECODE {
            pShaderBytecode: bytes.as_ptr().cast(),
            BytecodeLength: bytes.len(),
        };
        // SAFETY: the root signature is inside the pixel shader; the
        // description points at live data and never releases its pointer.
        unsafe {
            let root: ID3D12RootSignature = crate::pipeline::create_root_signature(&device, &ps[..], "plane")?;
            let desc = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(&root),
                VS: code(&vs[..]),
                PS: code(&ps[..]),
                SampleMask: u32::MAX,
                RasterizerState: D3D12_RASTERIZER_DESC {
                    FillMode: D3D12_FILL_MODE_SOLID,
                    CullMode: D3D12_CULL_MODE_NONE,
                    DepthClipEnable: true.into(),
                    ..Default::default()
                },
                // Every texel is written; stencil stays off.
                DepthStencilState: D3D12_DEPTH_STENCIL_DESC {
                    DepthEnable: true.into(),
                    DepthWriteMask: D3D12_DEPTH_WRITE_MASK_ALL,
                    DepthFunc: D3D12_COMPARISON_FUNC_ALWAYS,
                    ..Default::default()
                },
                PrimitiveTopologyType: D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
                DSVFormat: format,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                ..Default::default()
            };
            let pipeline: ID3D12PipelineState = device.CreateGraphicsPipelineState(&desc)?;
            Ok((root, pipeline))
        }
    }
}

/// Records into `list` the pass that draws `plane`, the twin of the depth
/// plane of `depth`, into that plane: `depth` in the depth-write state,
/// `plane` readable by pixel shaders. The pass sets the list's descriptor
/// heap, graphics root signature, pipeline, depth target, viewport,
/// scissor and topology and puts none of them back: it is for a list that
/// records nothing of the title's after it.
fn record_plane_pass(
    list: &ID3D12GraphicsCommandList,
    depth: &ID3D12Resource,
    plane: &ID3D12Resource,
) {
    let (Some(host), Some(pass)) = (host(), plane_pass()) else {
        return;
    };
    // SAFETY: live resources.
    let (of, twin) = unsafe { (depth.GetDesc(), plane.GetDesc()) };
    // An R16 typeless twin (53) holds steps, read as R16_UINT (57); an R32
    // typeless one floats, read as R32_FLOAT (41). The depth view names
    // the depth-stencil format of the texture's family (44: 45, 19: 20).
    let steps = twin.Format.0 == 53;
    let format = DXGI_FORMAT(match of.Format.0 {
        44 => 45,
        19 => 20,
        typed => typed,
    });
    let Some((root, pipeline)) = pass.pipeline(steps, format) else {
        return;
    };
    for slice in 0..u32::from(of.DepthOrArraySize) {
        for mip in 0..u32::from(of.MipLevels) {
            let slot = pass.next.fetch_add(1, Ordering::Relaxed) % PLANE_VIEWS;
            let view = D3D12_SHADER_RESOURCE_VIEW_DESC {
                Format: DXGI_FORMAT(if steps { 57 } else { 41 }),
                ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2DARRAY,
                Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                    Texture2DArray: D3D12_TEX2D_ARRAY_SRV {
                        MostDetailedMip: mip,
                        MipLevels: 1,
                        FirstArraySlice: slice,
                        ArraySize: 1,
                        ..Default::default()
                    },
                },
            };
            let target = D3D12_DEPTH_STENCIL_VIEW_DESC {
                Format: format,
                ViewDimension: D3D12_DSV_DIMENSION_TEXTURE2DARRAY,
                Anonymous: D3D12_DEPTH_STENCIL_VIEW_DESC_0 {
                    Texture2DArray: D3D12_TEX2D_ARRAY_DSV {
                        MipSlice: mip,
                        FirstArraySlice: slice,
                        ArraySize: 1,
                    },
                },
                ..Default::default()
            };
            let target = host.dsv(depth, Some(&target));
            let (width, height) = ((of.Width >> mip).max(1) as u32, (of.Height >> mip).max(1));
            let cpu = D3D12_CPU_DESCRIPTOR_HANDLE {
                ptr: pass.cpu + (slot * pass.step) as usize,
            };
            let gpu = D3D12_GPU_DESCRIPTOR_HANDLE {
                ptr: pass.gpu + u64::from(slot * pass.step),
            };
            // SAFETY: an open list; a slot of our heap; live resources and
            // objects (the pass's own live as long as the process).
            unsafe {
                host.device
                    .CreateShaderResourceView(plane, Some(&view), cpu);
                list.SetDescriptorHeaps(&[Some(pass.views.clone())]);
                list.SetGraphicsRootSignature(&root);
                list.SetPipelineState(&pipeline);
                list.SetGraphicsRootDescriptorTable(0, gpu);
                list.OMSetRenderTargets(0, None, false, Some(&target));
                list.RSSetViewports(&[D3D12_VIEWPORT {
                    TopLeftX: 0.0,
                    TopLeftY: 0.0,
                    Width: width as f32,
                    Height: height as f32,
                    MinDepth: 0.0,
                    MaxDepth: 1.0,
                }]);
                list.RSSetScissorRects(&[RECT {
                    left: 0,
                    top: 0,
                    right: width as i32,
                    bottom: height as i32,
                }]);
                list.IASetPrimitiveTopology(
                    windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY(4),
                );
                list.DrawInstanced(3, 1, 0, 0);
            }
            crate::resource::PLANES[0].fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// Records into `list` the copy of a depth texture into its colour twin
/// (`colour`) or of the twin into the depth texture, both already in their
/// copy states: whole textures of one size in one format family, which the
/// host copies as they are; or, for the twin of a stencil plane, that plane
/// alone, through the twin's buffer.
fn record_twin_copy(
    list: &ID3D12GraphicsCommandList,
    depth: &ID3D12Resource,
    twin: &crate::resource::Twin,
    colour: bool,
) {
    let (from, to) = if colour {
        (depth, &twin.colour.texture)
    } else {
        (&twin.colour.texture, depth)
    };
    crate::resource::TWINS[2 + usize::from(colour)].fetch_add(1, Ordering::Relaxed);
    // shortcut: the depth plane's twin is not given the plane (that is a
    // pass the other way: the plane read by a shader, the twin as its
    // target). The twin then lacks what draws and clears wrote to the
    // plane since shaders last wrote the twin. In the title
    // nothing writes that plane but the twin's pass (its 192 draws against
    // it only test, run 29), so the twin lacks nothing. Counted.
    if colour && twin.plane.is_some() {
        crate::resource::PLANES[1].fetch_add(1, Ordering::Relaxed);
    }
    let Some(through) = &twin.through else {
        // SAFETY: an open list and two live textures.
        unsafe { list.CopyResource(to, from) };
        return;
    };
    // A stencil plane and its twin: each mip and slice of the plane goes
    // into the buffer, laid out as the host lays the plane out for copies,
    // and from the buffer into the other texture, whole subresources both
    // times. In the depth texture the stencil plane's subresources follow
    // the depth plane's; the twin has the one plane.
    let Some(host) = host() else { return };
    // SAFETY: a live texture.
    let of = unsafe { depth.GetDesc() };
    let planes = u32::from(of.MipLevels) * u32::from(of.DepthOrArraySize);
    let mut rows = vec![D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default(); planes as usize];
    // SAFETY: a plain query writing `planes` footprints.
    unsafe {
        host.device.GetCopyableFootprints(
            &of,
            planes,
            planes,
            0,
            Some(rows.as_mut_ptr()),
            None,
            None,
            None,
        );
    }
    let (first_from, first_to) = if colour { (planes, 0) } else { (0, planes) };
    let subresource = |texture: &ID3D12Resource, index: u32| D3D12_TEXTURE_COPY_LOCATION {
        // SAFETY: a borrowed pointer the location never releases.
        pResource: unsafe { std::mem::transmute_copy(texture) },
        Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
            SubresourceIndex: index,
        },
    };
    let placed = |row: &D3D12_PLACED_SUBRESOURCE_FOOTPRINT| D3D12_TEXTURE_COPY_LOCATION {
        // SAFETY: as above.
        pResource: unsafe { std::mem::transmute_copy(through) },
        Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
            PlacedFootprint: *row,
        },
    };
    let (common, source, dest) = (
        D3D12_RESOURCE_STATE_COMMON,
        D3D12_RESOURCE_STATE_COPY_SOURCE,
        D3D12_RESOURCE_STATE_COPY_DEST,
    );
    // SAFETY: an open list and live resources; the buffer was made as big
    // as these footprints, and rests in the common state between copies.
    unsafe {
        list.ResourceBarrier(&[transition(through, common, dest)]);
        for (i, row) in rows.iter().enumerate() {
            let index = first_from + i as u32;
            list.CopyTextureRegion(&placed(row), 0, 0, 0, &subresource(from, index), None);
        }
        list.ResourceBarrier(&[transition(through, dest, source)]);
        for (i, row) in rows.iter().enumerate() {
            let index = first_to + i as u32;
            list.CopyTextureRegion(&subresource(to, index), 0, 0, 0, &placed(row), None);
        }
        list.ResourceBarrier(&[transition(through, source, common)]);
    }
}

/// Whether device-removed data is on (`VICTORY_D3D12_DRED`, diagnostics
/// builds).
pub(crate) fn dred_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| cfg!(feature = "diagnostics") && crate::switch::on("VICTORY_D3D12_DRED") && !dred_faults() && !dred_light())
}

/// Breadcrumbs and the faulting address, but no markers and no texts
/// (`VICTORY_D3D12_DRED=light`): which list a removed device stopped in, at
/// which of its commands, and the pipelines the list binds; formatting a text
/// for every command is what makes the whole of it slow.
pub(crate) fn dred_light() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        cfg!(feature = "diagnostics") && std::env::var_os("VICTORY_D3D12_DRED").is_some_and(|v| v == "light")
    })
}

/// Any of the three.
pub(crate) fn dred_any() -> bool {
    dred_on() || dred_light() || dred_faults()
}

/// Whether only the faulting address of a removed device is kept
/// (`VICTORY_D3D12_DRED=faults`): no breadcrumbs, no markers and no texts, so
/// it costs next to nothing and can stay on while the title is played.
pub(crate) fn dred_faults() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        cfg!(feature = "diagnostics") && std::env::var_os("VICTORY_D3D12_DRED").is_some_and(|v| v == "faults")
    })
}

/// The lists alive while device-removed data is on, by the number their name
/// ends in, with their marker texts and the pipelines they bind: a report made
/// on another thread than the one that submits has no lists of its own.
#[cfg(feature = "diagnostics")]
#[allow(clippy::type_complexity)]
static LIST_NOTES: Mutex<
    std::collections::BTreeMap<
        u32,
        (
            std::sync::Weak<Mutex<Vec<Note>>>,
            std::sync::Weak<Mutex<std::collections::BTreeSet<String>>>,
            std::sync::Weak<Mutex<indirects::Indirects>>,
        ),
    >,
> = Mutex::new(std::collections::BTreeMap::new());

/// The number in the name of a list of ours ("victory host list 7", which the
/// debug layer ends with a note of its own in brackets).
#[cfg(feature = "diagnostics")]
fn list_number(name: &str) -> Option<u32> {
    let rest = name.strip_prefix("victory host list ")?;
    let digits = rest.split(' ').next()?;
    (rest.len() == digits.len() || rest[digits.len()..].starts_with(" (")).then(|| digits.parse().ok()).flatten()
}

/// Indirect mesh dispatches since the last frame line: the largest group
/// count a record asked for, and the groups asked in all (from the lists'
/// budget buffers, a run late).
static MESH_GROUPS: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// Indirect records that ran empty for want of their list's budget, and the
/// largest cost of one (told from 2^22 on), likewise.
static BUDGET_NOTES: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// Whether a list's indirect-work budget lives in the card's own memory
/// (`VICTORY_INDIRECT_CARD_BUDGET=0` keeps it in memory the CPU maps, as
/// before). The clamp charges it with atomics, at least two in a row for
/// every clamp; in mapped memory on a card of its own each of them
/// crosses the bus.
fn card_budget() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_INDIRECT_CARD_BUDGET").is_none_or(|v| v != "0"))
}

/// Whether each list of a submission runs and is timed on its own, slow
/// ones logged with their commands (`VICTORY_GPU_TIMING`, diagnostics
/// builds; the commands are noted with `VICTORY_D3D12_DRED` on).
#[cfg(feature = "diagnostics")]
fn timing() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| crate::switch::on("VICTORY_GPU_TIMING"))
}

/// Names a host object for the device-removed report, which names the
/// allocations a page fault hit (only with device-removed data on), or for
/// the frame recorder (`VICTORY_RECORD`).
pub(crate) fn name(object: &impl Interface, text: impl FnOnce() -> String) {
    #[cfg(feature = "diagnostics")]
    if crate::book::on()
        && let Ok(resource) = object.cast::<ID3D12Resource>()
    {
        let text = text();
        crate::book::made(&resource, || text.clone());
        return name_it(object, || text);
    }
    name_it(object, text);
}

fn name_it(object: &impl Interface, text: impl FnOnce() -> String) {
    #[cfg(feature = "diagnostics")]
    if crate::replay::record::on() {
        let text = text();
        crate::replay::record::name(object, &text);
        if dred_any()
            && let Ok(object) = object.cast::<ID3D12Object>()
        {
            // SAFETY: a plain call on a live object.
            let _ = unsafe { object.SetName(&windows::core::HSTRING::from(text)) };
        }
        return;
    }
    if dred_any()
        && let Ok(object) = object.cast::<ID3D12Object>()
    {
        // SAFETY: a plain call on a live object.
        let _ = unsafe { object.SetName(&windows::core::HSTRING::from(text())) };
    }
}

/// One in [`ALIVE`]`[0]` while it lives (a host list), and one in
/// [`LISTS`]`[3]` until it is first reset.
struct Counted {
    /// Not reset since it was made.
    fresh: std::sync::atomic::AtomicBool,
}

impl Counted {
    fn new() -> Counted {
        ALIVE[0].fetch_add(1, Ordering::Relaxed);
        LISTS[3].fetch_add(1, Ordering::Relaxed);
        Counted {
            fresh: std::sync::atomic::AtomicBool::new(true),
        }
    }

    /// The list is reset: it is in use.
    fn used(&self) {
        if self.fresh.swap(false, Ordering::Relaxed) {
            LISTS[3].fetch_sub(1, Ordering::Relaxed);
        }
    }
}

impl Drop for Counted {
    fn drop(&mut self) {
        ALIVE[0].fetch_sub(1, Ordering::Relaxed);
        self.used();
    }
}

/// A chunk of upload memory for lists' scratch data: the buffer, its
/// mapping.
struct Chunk {
    buffer: ID3D12Resource,
    data: usize,
}

// SAFETY: a D3D12 resource (free-threaded) and its persistent mapping,
// written only by the list that holds the chunk.
unsafe impl Send for Chunk {}

/// Upload chunks handed out front to back: the chunks (each with its
/// bytes), the one in use and the bytes used in it.
#[derive(Default)]
struct Scratch {
    chunks: Vec<(Chunk, u64)>,
    current: usize,
    used: u64,
}

// SAFETY: the chunk pointers are persistent mappings of upload buffers.
unsafe impl Send for Scratch {}

impl Drop for Scratch {
    fn drop(&mut self) {
        give_chunks(std::mem::take(&mut self.chunks));
    }
}

const SCRATCH_CHUNK: u64 = 4 << 20;
/// A list's first chunk when the chunks are shared ([`scratch_pool`]): most
/// lists put a few constants or a rectangle's corners there, and every
/// list that did took 4 MiB of the PC's memory for it.
const SCRATCH_FIRST: u64 = 256 << 10;
/// The most bytes of chunks kept while no list holds them.
const SPARE_MOST: u64 = 128 << 20;
/// The same with `VICTORY_LIST_POOL_BIG` on <= 32 GiB hosts.
const SPARE_BIG: u64 = 512 << 20;
/// Floor kept under non-critical host pressure when `VICTORY_LIST_POOL_BIG` is on.
const SPARE_PRESSURED_FLOOR: u64 = 64 << 20;
/// The same with [`keep_freed`].
const SPARE_KEPT: u64 = 1 << 30;

victory_core::launch_var!("VICTORY_SCRATCH_SPARE_MB", "", "Spare scratch memory kept, in MB (unset: by host RAM and the pools)");

fn spare_most() -> u64 {
    static ASKED: OnceLock<Option<u64>> = OnceLock::new();
    let asked = *ASKED.get_or_init(|| {
        std::env::var("VICTORY_SCRATCH_SPARE_MB")
            .ok()
            .and_then(|v| v.trim().parse().ok())
    });
    spare_limit(asked, keep_freed(), crate::residency::limited_host_ram(), crate::perf::list_pool_big())
}

/// `VICTORY_WINDOW_AUDIT`: (buffers, bytes) of submission sends kept.
pub(crate) fn audit_send_spare() -> [u64; 2] {
    send::spare_held()
}

/// `VICTORY_WINDOW_AUDIT`: bytes of list scratch at rest, and alive.
pub(crate) fn audit_scratch() -> [u64; 2] {
    [ALIVE[4].load(Ordering::Relaxed), ALIVE[2].load(Ordering::Relaxed)]
}

fn spare_limit(asked_mb: Option<u64>, keep: bool, limited: bool, big: bool) -> u64 {
    match asked_mb {
        Some(mb) => mb.saturating_mul(1 << 20),
        None if keep && !limited => SPARE_KEPT,
        None if big => SPARE_BIG,
        None => SPARE_MOST,
    }
}

/// Whether lists share their scratch chunks: a list takes a chunk when it
/// first needs one, a small one first, and gives all of them back when it
/// is reset or dropped, for the next list. Before, a list kept every chunk
/// it ever took (4 MiB each) for as long as it lived, used or not, and the
/// host lists of held submissions, which live for one submission, each
/// made theirs anew: some 57 upload buffers of 4 MiB made, zeroed and
/// freed per frame of gameplay (run 60).
/// `VICTORY_SCRATCH_POOL=0`: chunks of 4 MiB kept by their list, as before.
fn scratch_pool() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_SCRATCH_POOL").is_none_or(|v| v != "0"))
}

/// Whether a list gives its scratch chunks back when its submission lands
/// ([`HostList::release_scratch`]; on by default, `VICTORY_SCRATCH_AT_LANDING=0`: at its reset).
/// Port of avatarmanz/VIctory-7900XTX PR #474.
fn scratch_at_landing() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_SCRATCH_AT_LANDING").is_none_or(|v| v != "0"))
}

/// Things of some sizes that nothing holds now, kept for whoever next asks
/// for one of the same size.
struct Spare<T> {
    kept: Vec<(T, u64)>,
    bytes: u64,
}

impl<T> Spare<T> {
    const fn new() -> Self {
        Spare { kept: Vec::new(), bytes: 0 }
    }

    /// A kept thing of `size` bytes, the one given last.
    fn take(&mut self, size: u64) -> Option<T> {
        let at = self.kept.iter().rposition(|(_, s)| *s == size)?;
        self.bytes -= size;
        Some(self.kept.remove(at).0)
    }

    /// Keeps `thing` (`size` bytes) unless that takes the kept bytes past
    /// `most`: then it comes back.
    fn give(&mut self, thing: T, size: u64, most: u64) -> Option<T> {
        if self.bytes + size > most {
            return Some(thing);
        }
        self.bytes += size;
        self.kept.push((thing, size));
        None
    }

    /// Drops oldest entries from the front until kept bytes fit within `floor`.
    fn trim_to(&mut self, floor: u64) -> Vec<(T, u64)> {
        if self.kept.is_empty() || self.bytes <= floor {
            return Vec::new();
        }
        let mut drop_count = 0usize;
        let mut remaining = self.bytes;
        while drop_count < self.kept.len() && remaining > floor {
            remaining = remaining.saturating_sub(self.kept[drop_count].1);
            drop_count += 1;
        }
        self.bytes = remaining;
        self.kept.drain(..drop_count).collect()
    }
}

/// Scratch chunks no list holds.
static SPARE: Mutex<Spare<Chunk>> = Mutex::new(Spare::new());

/// A scratch chunk of `size` bytes: one kept ([`SPARE`]) or a new one.
fn take_chunk(host: &Host, size: u64) -> Option<Chunk> {
    if scratch_pool()
        && let Some(chunk) = SPARE.lock().unwrap_or_else(|e| e.into_inner()).take(size)
    {
        ALIVE[3].fetch_sub(1, Ordering::Relaxed);
        ALIVE[4].fetch_sub(size, Ordering::Relaxed);
        ALIVE[5].fetch_add(1, Ordering::Relaxed);
        crate::bufpool::reused();
        return Some(chunk);
    }
    crate::shared::scratch_taken(crate::frame::current(), size);
    host.ensure_shared_room(size, None);
    let Some((buffer, data)) = host.upload_buffer(size) else {
        // No room: wait for submissions in flight to land and give their
        // scratch back, rather than asking the driver again.
        return wait_for_chunk(size);
    };
    crate::shared::note(crate::shared::Site::Scratch, size);
    name(&buffer, || "list scratch".into());
    ALIVE[1].fetch_add(1, Ordering::Relaxed);
    ALIVE[2].fetch_add(size, Ordering::Relaxed);
    Some(Chunk {
        buffer,
        data: data as usize,
    })
}

/// What spare scratch is worth keeping when memory is short: what the last
/// frames took (capped, [`crate::shared::floor_cap`]).
fn scratch_floor() -> u64 {
    let budget = crate::shared::cached().0;
    let cap = if budget == 0 { 256 << 20 } else { crate::shared::floor_cap(budget) };
    crate::shared::scratch_floor(crate::frame::current()).min(cap)
}

/// A chunk of `size` when none could be made: up to 4 waits of 2 ms (one round
/// in 40 ms) for landed submissions to hand theirs back.
fn wait_for_chunk(size: u64) -> Option<Chunk> {
    if !scratch_pool() || !crate::shared::may_wait() {
        return None;
    }
    for _ in 0..4 {
        std::thread::sleep(std::time::Duration::from_millis(2));
        crate::shared::WAITS.fetch_add(1, Ordering::Relaxed);
        bury_now();
        if let Some(chunk) = SPARE.lock().unwrap_or_else(|e| e.into_inner()).take(size) {
            ALIVE[3].fetch_sub(1, Ordering::Relaxed);
            ALIVE[4].fetch_sub(size, Ordering::Relaxed);
            ALIVE[5].fetch_add(1, Ordering::Relaxed);
            crate::bufpool::reused();
            return Some(chunk);
        }
    }
    None
}

/// A list is done with `chunks` (it was reset after its submissions ran,
/// or dropped): kept for the next list, or freed past [`spare_most`] and
/// without the pool.
fn give_chunks(chunks: Vec<(Chunk, u64)>) {
    if chunks.is_empty() {
        return;
    }
    // Short of shared memory a chunk freed here is made again within frames:
    // keep what the last frames used.
    let limit = if crate::shared::is_low() { spare_most().max(scratch_floor()) } else { spare_most() };
    let mut freed = Vec::new();
    {
        let mut spare = SPARE.lock().unwrap_or_else(|e| e.into_inner());
        for (chunk, size) in chunks {
            let back = if scratch_pool() {
                spare.give(chunk, size, limit)
            } else {
                Some(chunk)
            };
            match back {
                None => {
                    ALIVE[3].fetch_add(1, Ordering::Relaxed);
                    ALIVE[4].fetch_add(size, Ordering::Relaxed);
                }
                Some(chunk) => {
                    ALIVE[1].fetch_sub(1, Ordering::Relaxed);
                    ALIVE[2].fetch_sub(size, Ordering::Relaxed);
                    freed.push(chunk);
                }
            }
        }
    }
    // Freed outside the lock.
    crate::shared::freed(freed.len() as u64, 0);
    drop(freed);
}

/// [`give_chunks`] for a list whose submission has landed but which is reset only after the
/// bury lag ([`HostList::release_scratch`]): the chunks the spare pool takes go there, and
/// the others are handed back, to be freed at that reset as before (nothing is freed earlier
/// than it was).
fn spare_what_fits(chunks: Vec<(Chunk, u64)>) -> Vec<(Chunk, u64)> {
    let mut kept = Vec::new();
    let limit = if crate::shared::is_low() { spare_most().max(scratch_floor()) } else { spare_most() };
    let mut spare = SPARE.lock().unwrap_or_else(|e| e.into_inner());
    for (chunk, size) in chunks {
        match spare.give(chunk, size, limit) {
            None => {
                ALIVE[3].fetch_add(1, Ordering::Relaxed);
                ALIVE[4].fetch_add(size, Ordering::Relaxed);
            }
            Some(chunk) => kept.push((chunk, size)),
        }
    }
    kept
}

/// Drops oldest spare scratch chunks down to a budget floor when host memory is pressured.
fn trim_spare_chunks() {
    let floor = if crate::shared::is_low() {
        scratch_floor()
    } else if crate::residency::critical_commit() || !crate::perf::list_pool_big() {
        0
    } else {
        SPARE_PRESSURED_FLOOR
    };
    let freed = SPARE.lock().unwrap_or_else(|e| e.into_inner()).trim_to(floor);
    if freed.is_empty() {
        return;
    }
    let count = freed.len() as u64;
    let bytes: u64 = freed.iter().map(|(_, s)| *s).sum();
    ALIVE[1].fetch_sub(count, Ordering::Relaxed);
    ALIVE[2].fetch_sub(bytes, Ordering::Relaxed);
    ALIVE[3].fetch_sub(count, Ordering::Relaxed);
    ALIVE[4].fetch_sub(bytes, Ordering::Relaxed);
    // (The sweep's alone: dropped here, or with `sweep_aside` apart.)
    sweep_spares(swept::CHUNKS, count as usize, freed);
}

/// Drops every spare scratch chunk, whatever the floor, when a commit was
/// refused (trustno1 #1118). Returns the bytes freed; zero if none were kept.
pub fn trim_spare_all() -> u64 {
    trim_spare_to(0)
}

/// [`trim_spare_all`] down to `floor` bytes kept.
fn trim_spare_to(floor: u64) -> u64 {
    let freed = SPARE.lock().unwrap_or_else(|e| e.into_inner()).trim_to(floor);
    if freed.is_empty() {
        return 0;
    }
    let count = freed.len() as u64;
    let bytes: u64 = freed.iter().map(|(_, s)| *s).sum();
    ALIVE[1].fetch_sub(count, Ordering::Relaxed);
    ALIVE[2].fetch_sub(bytes, Ordering::Relaxed);
    ALIVE[3].fetch_sub(count, Ordering::Relaxed);
    ALIVE[4].fetch_sub(bytes, Ordering::Relaxed);
    crate::shared::freed(count, bytes);
    drop(freed);
    bytes
}

/// What the host keeps for copies in the card's own memory
/// ([`crate::shadow::cards`]): three lists of ours and the compare.
mod card_passes;

struct CardPipeline {
    root: ID3D12RootSignature,
    pso: ID3D12PipelineState,
    pso_wide: ID3D12PipelineState,
}

impl CardPipeline {
    unsafe fn bind(&self, list: &ID3D12GraphicsCommandList, differs: &ID3D12Resource) {
        unsafe {
            list.SetComputeRootSignature(&self.root);
            list.SetPipelineState(if compare_wide() { &self.pso_wide } else { &self.pso });
            list.SetComputeRootUnorderedAccessView(3, differs.GetGPUVirtualAddress());
        }
    }
}

struct CardWork {
    /// Before a submission's lists: what changed on the copies' CPU side
    /// goes to their card side. Those not in use: a plan takes one and
    /// gives it back when its submission has run (`Host::card_done`), so
    /// that submissions sent ahead ([`late`]) each have their own.
    sync: Vec<Prelude>,
    /// After them, in the same submission: the compare of the declared
    /// ranges with their bytes from before. As `sync`.
    check: Vec<Prelude>,
    /// After it ran: the pieces that differ come down.
    fetch: Prelude,
    pipeline: CardPipeline,
    batched: OnceLock<Option<CardPipeline>>,
    /// One dword per piece compared, odd where the piece differs: PC
    /// memory, mapped (buffer, mapping, bytes).
    differs: (ID3D12Resource, usize, u64),
    /// Where the pieces that differ are fetched to: PC memory, mapped.
    fetched: Option<(ID3D12Resource, usize, u64)>,
    /// The dwords of `differs` taken by plans whose results were not read
    /// yet.
    taken: u32,
    /// Plans made and not done with (`Host::card_done`).
    out: u32,
    /// `VICTORY_FLIGHT_CAPTURE` ([`flight`]): made at its first use.
    capture: Option<flight::Gear>,
    /// Whether making it failed (said once; the switch then does nothing).
    capture_failed: bool,
}

// SAFETY: D3D12 objects (free-threaded) and persistent mappings, used only
// under the submission lock.
unsafe impl Send for CardWork {}

static CARD_WORK: Mutex<Option<CardWork>> = Mutex::new(None);

/// The compare of a declared range of a copy in the card's memory with
/// its bytes from before, one group per 64 KiB piece (cut at multiples of
/// 64 KiB of title memory, as `Shadow::card_piece` cuts them): `differs`
/// gets a dword per piece, odd where a byte differs. The offsets are widened
/// to 16 bytes; buffers are multiples of 64 KiB, and a piece flagged for a
/// byte just outside the range costs a fetch that finds nothing.
///
/// A piece's 64 threads walk it side by side, each every 64th 16 bytes, and
/// one of them hashes their 64 hashes: 64 steps after one another. One thread
/// walked the piece before, 4,096 steps; the passes took 24.8 ms of a frame's
/// 82 on the card (capture replay1, 405 of them), most of it waiting for
/// those steps.
pub(crate) const CARD_COMPARE: &str = r#"
#if BATCH
#define RS "RootConstants(num32BitConstants=56, b0), SRV(t0), UAV(u0), UAV(u1)"
#else
#define RS "RootConstants(num32BitConstants=6, b0), SRV(t0), UAV(u0), UAV(u1)"
#endif
cbuffer Span : register(b0) {
    uint first;    // the first piece
    uint skew;     // where the copy starts in its piece 0
    uint size;     // the copy's buffer, in bytes (a multiple of 64 KiB)
    uint pieces;
    uint out_at;   // the first piece's dword in `differs`, in bytes
    uint compare;  // 0: the hashes are stored; else compared with those stored (2: and then stored)
#if BATCH
    uint4 spans[12]; // first piece, exclusive group end, output byte offset, unused
#endif
};
uint2 card_piece(uint group) {
#if BATCH
    uint start = 0u;
    [loop]
    for (uint i = 0u; i < pieces; ++i) {
        uint4 span = spans[i];
        if (group < span.y) {
            uint offset = group - start;
            return uint2(span.x + offset, span.z + offset * 4u);
        }
        start = span.y;
    }
    return uint2(0u, 0u); // CPU dispatches exactly the groups covered by the spans.
#else
    return uint2(first + group, out_at + group * 4u);
#endif
}
ByteAddressBuffer now : register(t0);
// 16 bytes per piece of the copy: the hash of its bytes when they were
// last sent up (or hashed whole, the first time).
RWByteAddressBuffer hashes : register(u0);
RWByteAddressBuffer differs : register(u1);
groupshared uint4 parts[64];
#if !WIDE
[RootSignature(RS)]
[numthreads(64, 1, 1)]
void main(uint3 id : SV_GroupID, uint thread : SV_GroupIndex) {
    uint2 item = card_piece(id.x);
    uint piece = item.x;
    uint lo = piece * 65536u;
    lo = lo > skew ? lo - skew : 0u;
    uint hi = min((piece + 1u) * 65536u - skew, size);
    lo = lo & ~15u;
    hi = (hi + 15u) & ~15u;
    uint4 h = uint4(0x9E3779B9u, 0x85EBCA6Bu, 0xC2B2AE35u, 0x27D4EB2Fu) + thread;
    uint at = lo + thread * 16u;
    // Eight loads at once: one after the other, each waits for memory.
    [loop]
    for (; at + 7168u < hi; at += 8192u) {
        uint4 v0 = now.Load4(at + 0u);
        uint4 v1 = now.Load4(at + 1024u);
        uint4 v2 = now.Load4(at + 2048u);
        uint4 v3 = now.Load4(at + 3072u);
        uint4 v4 = now.Load4(at + 4096u);
        uint4 v5 = now.Load4(at + 5120u);
        uint4 v6 = now.Load4(at + 6144u);
        uint4 v7 = now.Load4(at + 7168u);
        h = (h ^ v0) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
        h = h.yzwx ^ (h >> 15);
        h = (h ^ v1) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
        h = h.yzwx ^ (h >> 15);
        h = (h ^ v2) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
        h = h.yzwx ^ (h >> 15);
        h = (h ^ v3) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
        h = h.yzwx ^ (h >> 15);
        h = (h ^ v4) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
        h = h.yzwx ^ (h >> 15);
        h = (h ^ v5) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
        h = h.yzwx ^ (h >> 15);
        h = (h ^ v6) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
        h = h.yzwx ^ (h >> 15);
        h = (h ^ v7) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
        h = h.yzwx ^ (h >> 15);
    }
    [loop]
    for (; at < hi; at += 1024u) {
        h = (h ^ now.Load4(at)) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
        h = h.yzwx ^ (h >> 15);
    }
    parts[thread] = h;
    GroupMemoryBarrierWithGroupSync();
    if (thread != 0u) return;
    h = parts[0];
    [loop]
    for (uint i = 1u; i < 64u; ++i) {
        h = (h ^ parts[i]) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
        h = h.yzwx ^ (h >> 15);
    }
    if (compare != 0u) {
        // The flag, and above it 31 bits of the hash (`torn`).
        uint folded = h.x ^ (h.y * 3u) ^ (h.z * 5u) ^ (h.w * 7u);
        differs.Store(item.y, (folded << 1u) | (any(h != hashes.Load4(piece * 16u)) ? 1u : 0u));
        // With the copy-back on its own thread: the next compare of the
        // piece finds what is written from here on.
        if (compare == 2u) hashes.Store4(piece * 16u, h);
    } else {
        hashes.Store4(piece * 16u, h);
    }
}
#else
// WIDE (`VICTORY_COMPARE_WIDE=1`): four threads for each of the narrow
// build's, each walking a quarter of the piece (16 rows of 1,024 bytes), so
// a group waits for 16 loads one after another instead of 64. The piece's
// hash is another one, made the same way by `torn::hash` on the CPU.
uint4 mix4(uint4 h, uint4 v) {
    h = (h ^ v) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
    return h.yzwx ^ (h >> 15);
}
groupshared uint4 quarters[256];
[RootSignature(RS)]
[numthreads(256, 1, 1)]
void main(uint3 id : SV_GroupID, uint t : SV_GroupIndex) {
    uint lane = t & 63u;
    uint q = t >> 6u;
    uint2 item = card_piece(id.x);
    uint piece = item.x;
    uint lo = piece * 65536u;
    lo = lo > skew ? lo - skew : 0u;
    uint hi = min((piece + 1u) * 65536u - skew, size);
    lo = lo & ~15u;
    hi = (hi + 15u) & ~15u;
    uint4 h = uint4(0x9E3779B9u, 0x85EBCA6Bu, 0xC2B2AE35u, 0x27D4EB2Fu) + t;
    [loop]
    for (uint s = q * 4u; s < q * 4u + 4u; s += 2u) {
        uint base = lo + s * 4096u + lane * 16u;
        if (base + 7168u < hi) {
            uint4 v0 = now.Load4(base + 0u);
            uint4 v1 = now.Load4(base + 1024u);
            uint4 v2 = now.Load4(base + 2048u);
            uint4 v3 = now.Load4(base + 3072u);
            uint4 v4 = now.Load4(base + 4096u);
            uint4 v5 = now.Load4(base + 5120u);
            uint4 v6 = now.Load4(base + 6144u);
            uint4 v7 = now.Load4(base + 7168u);
            h = mix4(h, v0);
            h = mix4(h, v1);
            h = mix4(h, v2);
            h = mix4(h, v3);
            h = mix4(h, v4);
            h = mix4(h, v5);
            h = mix4(h, v6);
            h = mix4(h, v7);
        } else {
            [loop]
            for (uint i = 0u; i < 8u; ++i) {
                uint one = base + i * 1024u;
                if (one >= hi) break;
                h = mix4(h, now.Load4(one));
            }
        }
    }
    quarters[t] = h;
    GroupMemoryBarrierWithGroupSync();
    // Each lane's four quarters as one, in order.
    if (t < 64u) {
        uint4 l = quarters[t];
        l = mix4(l, quarters[64u + t]);
        l = mix4(l, quarters[128u + t]);
        l = mix4(l, quarters[192u + t]);
        parts[t] = l;
    }
    GroupMemoryBarrierWithGroupSync();
    if (t != 0u) return;
    h = parts[0];
    [loop]
    for (uint i = 1u; i < 64u; ++i) {
        h = mix4(h, parts[i]);
    }
    if (compare != 0u) {
        uint folded = h.x ^ (h.y * 3u) ^ (h.z * 5u) ^ (h.w * 7u);
        differs.Store(item.y, (folded << 1u) | (any(h != hashes.Load4(piece * 16u)) ? 1u : 0u));
        if (compare == 2u) hashes.Store4(piece * 16u, h);
    } else {
        hashes.Store4(piece * 16u, h);
    }
}
#endif
"#;

victory_core::launch_var!("VICTORY_COMPARE_WIDE", "0", "The compare on the card runs four threads per piece (1)");

/// Whether the compare on the card runs four threads for each of the narrow
/// build's ([`CARD_COMPARE`]'s WIDE): a pass waited for 64 loads one after
/// another per piece (dkdknight: ~44 us a dispatch in the city, the card's
/// most costly pipeline, ~6 ms a frame in ~133 dispatches; in-run A/B
/// -4..5 ms a frame, fetches unchanged, picture checked).
/// `VICTORY_COMPARE_WIDE=1`, off by default; with `VICTORY_AB` naming it
/// (diagnostics builds) it changes during a run: a piece hashed one way and
/// compared the other is flagged once, which costs a fetch that finds
/// nothing.
pub(crate) fn compare_wide() -> bool {
    #[cfg(feature = "diagnostics")]
    if let Some(on) = crate::ab::pick("VICTORY_COMPARE_WIDE") {
        return on;
    }
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("VICTORY_COMPARE_WIDE").is_ok_and(|v| v.trim() == "1"))
}

/// The hash [`CARD_COMPARE`] built WIDE gives of a piece with its flag.
#[cfg(test)]
pub(crate) fn piece_hash_wide(bytes: &[u8]) -> u32 {
    torn::hash_wide(bytes)
}

/// The hash [`CARD_COMPARE`] gives of a piece with its flag.
#[cfg(test)]
pub(crate) fn piece_hash(bytes: &[u8]) -> u32 {
    torn::hash(bytes)
}

/// One pass of [`CARD_COMPARE`] over a span's pieces, into `differs` from
/// dword `at` on (`mode` as the shader's `compare`): a group per piece, in
/// parts a dispatch can hold.
///
/// # Safety
/// The list is open with the compare's root signature, pipeline and buffers
/// set, and the pieces lie in the buffer.
unsafe fn card_pass(list: &ID3D12GraphicsCommandList, span: &crate::shadow::CardSpan, size: u32, at: u32, mode: u32) {
    const MOST: u32 = D3D12_CS_DISPATCH_MAX_THREAD_GROUPS_PER_DIMENSION;
    let mut done = 0;
    while done < span.pieces {
        let n = (span.pieces - done).min(MOST);
        let constants = [span.first + done, span.skew, size, n, (at + done) * 4, mode];
        // SAFETY: the caller's.
        unsafe {
            list.SetComputeRoot32BitConstants(0, 6, constants.as_ptr().cast(), 0);
            list.Dispatch(n, 1, 1);
        }
        done += n;
    }
}

/// Records passes with the buffers for one card copy already bound.
pub(crate) unsafe fn record_card_passes<'a>(
    list: &ID3D12GraphicsCommandList,
    spans: impl Iterator<Item = (&'a crate::shadow::CardSpan, u32)>,
    size: u32,
    mode: u32,
    batched: bool,
) -> u64 {
    const MOST: u32 = D3D12_CS_DISPATCH_MAX_THREAD_GROUPS_PER_DIMENSION;
    if !batched {
        let mut count = 0;
        for (span, at) in spans {
            unsafe { card_pass(list, span, size, at, mode) };
            count += u64::from(span.pieces.div_ceil(MOST));
        }
        return count;
    }

    let dispatch = |batch: &card_passes::Batch| unsafe {
        list.SetComputeRoot32BitConstants(0, batch.constants.len() as u32, batch.constants.as_ptr().cast(), 0);
        list.Dispatch(batch.groups, 1, 1);
    };
    let mut count = 0;
    let mut batch = card_passes::Batch::new(size, mode);
    for (span, at) in spans {
        let mut done = 0;
        while done < span.pieces {
            let n = (span.pieces - done).min(MOST);
            if !batch.push(span.first + done, n, span.skew, at + done, MOST) {
                dispatch(&batch);
                count += 1;
                batch = card_passes::Batch::new(size, mode);
                let added = batch.push(span.first + done, n, span.skew, at + done, MOST);
                debug_assert!(added);
            }
            done += n;
        }
    }
    if batch.groups != 0 {
        dispatch(&batch);
        count += 1;
    }
    count
}

victory_core::launch_var!("VICTORY_CARD_REHASH_RUNS", "0", "Pieces hashed again after sends are hashed in runs that touch, each once (1)");

/// Whether the pieces hashed again after ranges were sent up to a copy in
/// the card's memory are hashed in runs of pieces that touch, each piece
/// once (`VICTORY_CARD_REHASH_RUNS=1`; off by default), and not in a pass
/// per range sent up.
///
/// These passes are ours, they run on the card before every submission's
/// lists: a pass takes the time of one piece however few its pieces are.
/// Run 102 sent up 514 ranges a frame: 514 such passes. The same pieces are hashed either way;
/// a piece hashed when it need not be, or not hashed when it should, costs
/// a fetch that finds nothing and loses no shader write.
fn rehash_runs() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_CARD_REHASH_RUNS").is_some_and(|v| v == "1"))
}

/// Since the last frame-rate line, of our own passes over copies in the
/// card's memory: hash passes after ranges were sent up, the pieces they
/// hashed, and compare passes after the lists.
static CARD_PASSES: [std::sync::atomic::AtomicU64; 3] = [const { std::sync::atomic::AtomicU64::new(0) }; 3];

/// Whether what shaders wrote to copies in the card's memory is merged
/// into title memory on several threads (`VICTORY_WIDE_MERGE=1`; off by
/// default). The pieces the card's compare found differing come down in
/// one fetch and were then merged one after the other on the thread that
/// settles: about 630 pieces and 40 MB a frame (run 104), each compared
/// with the copy's CPU side byte by byte and put into title memory through
/// the kernel. A piece is its own bytes of its copy and of title memory,
/// so eight threads take an eighth of them each. (Not with [`relay`], whose
/// landings do not come here: `crate::land` has threads of its own.)
fn wide_merge() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_WIDE_MERGE").is_some_and(|v| v == "1"))
}

/// One declared range of a copy in the card's memory, in a submission.
struct CardRange {
    shadow: std::sync::Arc<crate::shadow::Shadow>,
    /// As declared (title addresses), for the statistics.
    declared: (usize, usize),
    span: crate::shadow::CardSpan,
    /// Its first piece's dword in the compare's results.
    at: u32,
    /// Whether the card compares it; else every piece is fetched.
    compared: bool,
    /// Looked at by `crate::picked`, and not declared: what is found changed
    /// there was written through a view nobody declared. Not landed.
    picked: bool,
    /// Picked by [`lazy`]: compared and stored (mode 2), and what is found
    /// tells `lazy` which pieces were written lately.
    lazy: bool,
    /// Of a copy in [`flight`]'s class, compared: with the plan's room
    /// (`CardPlan::capture`) the compare captures what it flags.
    capture: bool,
}

impl CardPlan {
    /// [`lazy`] is told which of its pieces the compare found written.
    fn lazy_found(&self, differs: &[u32]) {
        for r in self.ranges.iter().filter(|r| r.lazy && r.compared) {
            lazy::found(&r.shadow, &r.span, |p| differs.get((r.at + p) as usize).is_some_and(|&d| torn::flagged(d)));
        }
    }

    /// `crate::picked` is told where what it looked at changed, by the
    /// compare's results.
    fn picked_found(&self, differs: &[u32]) {
        for r in self.ranges.iter().filter(|r| r.picked) {
            let changed = (0..r.span.pieces).find(|p| differs.get((r.at + p) as usize).is_some_and(|&d| torn::flagged(d)));
            if let Some(p) = changed {
                crate::picked::found(&r.shadow, r.shadow.card_piece(&r.span, p).0);
            }
        }
    }
}

/// What a submission does for copies in the card's memory.
struct CardPlan {
    ranges: Vec<CardRange>,
    /// The compare, run after the submission's lists.
    check: Option<ID3D12CommandList>,
    /// The copies whose card side was brought up to date, alive until the
    /// submission has run.
    _synced: Vec<std::sync::Arc<crate::shadow::Shadow>>,
    /// The lists of ours the plan recorded (whether the compare, the
    /// list), given back by `Host::card_done`.
    lists: Vec<(bool, Prelude)>,
    /// With [`relay`]: the number of the send to copies in the card's memory
    /// that the submission ran behind ([`QUEUE_ORDER`]).
    sent_as: u64,
    /// With [`upcheck`]: the look at what it sent up.
    looks: Option<upcheck::Looks>,
    /// With [`send`]: the memory its sends come from.
    sends: Option<send::Memory>,
    /// With [`flight`]: its room in the arena, until `Host::card_done`.
    capture: Option<flight::Taken>,
}

/// One piece of submission-time work, in recorded order.
enum Step {
    /// A copy into title memory (destination, source, bytes): the title's
    /// buffer copies, which later refreshes must see.
    Copy(usize, usize, usize),
    /// A copy of title memory into the list's own upload memory, and how
    /// the card could bring the bytes instead.
    Fill(usize, usize, usize, Option<card_steps::FillTo>),
    /// Brings a range (address, bytes) of a buffer's host copy up to date:
    /// once per submission, whichever lists ask, until a `Copy` or `Run`
    /// intervenes.
    Refresh(std::sync::Arc<crate::shadow::Shadow>, usize, usize),
    /// Work that may write title memory.
    Run(Box<dyn Fn() + Send>),
    /// Work that writes host memory only, and the title memory it reads
    /// (from, to; empty for none).
    Host(Box<dyn Fn() + Send>, (usize, usize)),
    /// Shaders write a range (address, bytes) of a buffer's host copy.
    GpuWrite(std::sync::Arc<crate::shadow::Shadow>, usize, usize),
    /// Brings a texture's staging buffer up to date: once per submission,
    /// whichever lists sample it, until a `Copy` or `Run` intervenes.
    Texture(std::sync::Arc<crate::texture::Staging>),
    /// Reads a CPU-written linear movie plane into a per-list upload buffer.
    Plane((usize, usize), Box<dyn Fn() + Send>),
    /// A title buffer copy that the list does on the card ([`place`]): what
    /// is done on the CPU for it.
    Placed(place::Placed),
}

impl Step {
    /// Its kind for `prep_split` ([`crate::prepsplit::STEP_KINDS`]).
    fn kind(&self) -> usize {
        use crate::prepsplit::step;
        match self {
            Step::Refresh(..) => step::REFRESH,
            Step::Fill(..) => step::FILL,
            Step::Copy(..) => step::COPY,
            Step::Placed(_) => step::PLACED,
            Step::Run(_) => step::RUN,
            Step::Host(..) => step::HOST,
            Step::Texture(_) => step::TEXTURE,
            Step::GpuWrite(..) => step::GPU_WRITE,
            Step::Plane(..) => step::PLANE,
        }
    }
}

/// Largest single buffer kept in [`UPLOAD_POOL`].
const UPLOAD_POOL_MAX_ONE: u64 = 32 << 20;

struct UploadEntry {
    buffer: ID3D12Resource,
    data: usize,
    size: u64,
    shared: bool,
}

// SAFETY: upload/shared buffers hold persistent CPU mappings and D3D12 resources are free-threaded.
unsafe impl Send for UploadEntry {}

#[derive(Default)]
struct UploadPool {
    kept: Vec<UploadEntry>,
    bytes: u64,
}

static UPLOAD_POOL: Mutex<UploadPool> = Mutex::new(UploadPool { kept: Vec::new(), bytes: 0 });

fn upload_pool_budget() -> u64 {
    if !crate::perf::upload_pool() || crate::residency::critical_commit() {
        0
    } else if crate::residency::pressured() {
        64 << 20
    } else if crate::perf::list_pool_big() || !crate::residency::limited_host_ram() {
        256 << 20
    } else {
        128 << 20
    }
}

fn upload_alloc_size(size: u64) -> u64 {
    let s = size.max(4096);
    if s <= (1 << 20) {
        s.next_power_of_two()
    } else {
        s.next_multiple_of(1 << 20)
    }
}

fn take_upload(host: &Host, size: u64, shared: bool) -> Option<(ID3D12Resource, *mut u8, u64)> {
    let pooled = crate::perf::upload_pool();
    if pooled {
        let max_fit = size.saturating_mul(2).max(256 << 10);
        let mut pool = UPLOAD_POOL.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((idx, _)) = pool
            .kept
            .iter()
            .enumerate()
            .filter(|(_, e)| e.shared == shared && e.size >= size && e.size <= max_fit)
            .min_by_key(|(_, e)| e.size)
        {
            let entry = pool.kept.swap_remove(idx);
            pool.bytes = pool.bytes.saturating_sub(entry.size);
            crate::bufpool::reused();
            return Some((entry.buffer, entry.data as *mut u8, entry.size));
        }
    }
    let alloc = if pooled { upload_alloc_size(size) } else { size };
    host.ensure_shared_room(alloc, None);
    crate::shared::note(if pooled { crate::shared::Site::Pools } else { crate::shared::Site::Other }, alloc);
    let (buffer, data) = if shared { host.shared_buffer(alloc)? } else { host.upload_buffer(alloc)? };
    name(&buffer, || format!("list upload {alloc:#x}"));
    Some((buffer, data, alloc))
}

fn give_uploads(entries: Vec<UploadEntry>) {
    if entries.is_empty() {
        return;
    }
    let budget = upload_pool_budget();
    let mut dropped = Vec::new();
    {
        let mut pool = UPLOAD_POOL.lock().unwrap_or_else(|e| e.into_inner());
        for entry in entries {
            if entry.size <= UPLOAD_POOL_MAX_ONE
                && pool.bytes + entry.size <= budget
                && references(&entry.buffer) == 1
            {
                pool.bytes += entry.size;
                pool.kept.push(entry);
            } else {
                dropped.push(entry);
            }
        }
    }
    drop(dropped);
}

/// Drops every upload buffer the pool keeps; the bytes.
fn trim_upload_all() -> u64 {
    let before = UPLOAD_POOL.lock().unwrap_or_else(|e| e.into_inner()).bytes;
    trim_upload_pool(0);
    before
}

/// For the memory line: the bytes the upload pool keeps.
pub(crate) fn upload_pool_bytes() -> u64 {
    UPLOAD_POOL.lock().unwrap_or_else(|e| e.into_inner()).bytes
}

/// The heap kinds named in an allocation-failure record.
const SHARED_HEAP: &str = "custom L0 write-back, UAV-capable buffer (shared with the card)";
const UPLOAD_HEAP: &str = "upload, committed buffer (mapped)";

/// [`upload_pool_bytes`] for the allocation-failure record: `None` if the pool is busy (never waits).
pub(crate) fn upload_pool_try() -> Option<u64> {
    match UPLOAD_POOL.try_lock() {
        Ok(p) => Some(p.bytes),
        Err(std::sync::TryLockError::Poisoned(p)) => Some(p.into_inner().bytes),
        Err(std::sync::TryLockError::WouldBlock) => None,
    }
}

fn trim_upload_pool(budget: u64) {
    drop(trim_upload_pool_gone(budget));
}

/// [`trim_upload_pool`], the buffers let go of handed back (the pool's
/// lock let go): for the sweep ([`sweep_spares`]).
fn trim_upload_pool_gone(budget: u64) -> Vec<UploadEntry> {
    let mut pool = UPLOAD_POOL.lock().unwrap_or_else(|e| e.into_inner());
    if pool.kept.is_empty() || pool.bytes <= budget {
        return Vec::new();
    }
    let mut drop_count = 0usize;
    let mut remaining = pool.bytes;
    while drop_count < pool.kept.len() && remaining > budget {
        remaining = remaining.saturating_sub(pool.kept[drop_count].size);
        drop_count += 1;
    }
    pool.bytes = remaining;
    pool.kept.drain(..drop_count).collect()
}

struct HeldUpload {
    buffer: ID3D12Resource,
    data: usize,
    size: u64,
    shared: bool,
    poolable: bool,
}

/// What a list does on the CPU when it is submitted: copies between host
/// memory regions (title buffers, upload buffers and buffer copies), and
/// the upload buffers its GPU commands read, kept until the list is reset.
#[derive(Default)]
struct Deferred {
    /// Destination, source, bytes.
    copies: Vec<Step>,
    uploads: Vec<HeldUpload>,
    /// Standalone upload footprints kept through this list's fence (movie planes).
    plane_uploads: Vec<(Chunk, u64)>,
    /// The bytes of `uploads` (counted in [`ALIVE`] while they are held).
    upload_bytes: u64,
    /// Host objects the list's commands name (pipelines, root signatures,
    /// descriptor heaps): the title may release its objects before it
    /// submits the list.
    kept: Vec<windows::core::IUnknown>,
    /// The objects [`HostList::keep`] kept, by the interface pointer it was
    /// given: a kept object stays alive, so its address names no other until
    /// the reset (which makes `Deferred` anew).
    kept_once: std::collections::HashSet<usize, std::hash::BuildHasherDefault<AddressHash>>,
    /// The pipelines [`HostList::bind_pipeline`] kept, by address.
    bound: std::collections::HashSet<usize, std::hash::BuildHasherDefault<AddressHash>>,
    /// Buffer ranges refreshed since the last title copy (host copy,
    /// address, bytes): refreshing them again would find the same bytes.
    refreshed: std::collections::HashSet<(usize, usize, usize), std::hash::BuildHasherDefault<AddressHash>>,
    /// Ranges declared written by shaders since the list last wrote title
    /// memory (host copy, address, bytes): declaring them again would
    /// change nothing.
    gpu_written: std::collections::HashSet<(usize, usize, usize), std::hash::BuildHasherDefault<AddressHash>>,
    /// Scratch memory [`HostList::fill_scratch`] fills since the list last
    /// wrote title memory (source, bytes): its host address.
    filled: std::collections::HashMap<(usize, usize), u64, std::hash::BuildHasherDefault<AddressHash>>,
    /// Disjoint placed copies that can supply constants in this recording, sorted by address.
    placed_constants: Vec<place::ConstantSource>,
    /// Reusable snapshots by title address and length.
    constant_values: std::collections::BTreeMap<(usize, usize), place::ConstantSnapshot>,
    /// Changes when a recorded write or reset can invalidate a pending snapshot.
    constant_write_version: u64,
    /// GPU snapshots of constant data, held through every use of the list.
    constant_snapshots: Vec<ID3D12Resource>,
    /// Textures whose contents the list brings up to date.
    textures: std::collections::HashSet<usize, std::hash::BuildHasherDefault<AddressHash>>,
    /// Bottom-of-pipe writes, done once the list has run: address, what,
    /// bytes.
    writes: Vec<(usize, crate::queue::Written, usize)>,
    /// Textures read back (texture to buffer copies), done once the list
    /// has run: the host buffer the list copies the texels into, the title
    /// memory they go to, the bytes of a row, the rows, the title's row
    /// pitch.
    backs: Vec<(ID3D12Resource, usize, [usize; 3])>,
    /// Title textures of the kinds copied back ([`crate::texback`]) that
    /// the list's shaders write, copied when the list closes.
    back_wanted: Vec<crate::texback::Target>,
    /// Those copies, whose texels go to title memory once the list has run.
    texture_backs: Vec<crate::texback::Back>,
    /// Whether the indirect-work budget is zeroed for this recording (a
    /// step on the CPU, or in the list for the card's copy).
    budget_zeroed: bool,
    /// A0-RIGHT (`crate::indirect`): whether this recording's budget words
    /// were zeroed with the counts of `a0_count` (it counted then); only
    /// then are count slots given out and the counts copied back.
    a0_zeroed: bool,
    /// The pipelines of the count slots (`crate::indirect::a0_slot_in`) of
    /// the recording that counted last: kept through the reset, taken when
    /// the next recording zeroes the budget and reads that run's counts.
    a0_slots: Vec<(u64, u64)>,
    /// The indirect scratch buffer (`HostList::indirect_args`, by its
    /// interface pointer) that a clamp in this recording left readable as
    /// indirect arguments; 0 if none. It stays readable until the next
    /// clamp into it ([`HostList::indirect_state`]).
    indirect_readable: usize,
    /// What of ours the list's commands use and that may be used again only
    /// once the list has run its last time: let go when it is reset
    /// ([`HostList::hold`]).
    held: Vec<Box<dyn Send>>,
}

impl Deferred {
    /// Title memory written when this list's flight lands: its texture
    /// copy-backs, and with `backs` its texture read-backs too
    /// (`crate::perf::READBACK_PENDING`; gomeaw, avatarmanz/VIctory#150 via
    /// notquiteog/victory-nvidia f99ea56b: the relay's in-air index left the
    /// read-backs out, so a later CPU copy of those bytes could read what
    /// was there before the flight landed).
    fn readback_ranges(&self, backs: bool) -> impl Iterator<Item = (usize, usize)> + '_ {
        let backs = if backs { &self.backs[..] } else { &[] };
        self.texture_backs
            .iter()
            .map(crate::texback::Back::range)
            .chain(backs.iter().map(|&(_, at, [row, rows, pitch])| (at, at + rows.saturating_sub(1) * pitch + row)))
    }

    /// Holds `buffer` (`size` bytes of upload memory) until the list is
    /// reset.
    fn hold_upload(&mut self, buffer: ID3D12Resource, size: u64) {
        ALIVE[6].fetch_add(1, Ordering::Relaxed);
        ALIVE[7].fetch_add(size, Ordering::Relaxed);
        self.upload_bytes += size;
        self.uploads.push(HeldUpload {
            buffer,
            data: 0,
            size,
            shared: false,
            poolable: false,
        });
    }

    fn hold_pooled_upload(&mut self, buffer: ID3D12Resource, data: *mut u8, size: u64, shared: bool) {
        ALIVE[6].fetch_add(1, Ordering::Relaxed);
        ALIVE[7].fetch_add(size, Ordering::Relaxed);
        self.upload_bytes += size;
        self.uploads.push(HeldUpload {
            buffer,
            data: data as usize,
            size,
            shared,
            poolable: true,
        });
    }

    fn clear_keep_capacity(&mut self) {
        if !self.plane_uploads.is_empty() {
            give_chunks(self.plane_uploads.drain(..).collect());
        }
        ALIVE[6].fetch_sub(self.uploads.len() as u64, Ordering::Relaxed);
        ALIVE[7].fetch_sub(self.upload_bytes, Ordering::Relaxed);
        self.upload_bytes = 0;
        let reusable: Vec<UploadEntry> = self
            .uploads
            .drain(..)
            .filter(|u| u.poolable)
            .map(|u| UploadEntry {
                buffer: u.buffer,
                data: u.data,
                size: u.size,
                shared: u.shared,
            })
            .collect();
        give_uploads(reusable);
        self.copies.clear();
        self.kept.clear();
        self.kept_once.clear();
        self.bound.clear();
        self.refreshed.clear();
        self.gpu_written.clear();
        self.filled.clear();
        self.placed_constants.clear();
        self.constant_values.clear();
        self.constant_write_version = self.constant_write_version.wrapping_add(1);
        self.constant_snapshots.clear();
        self.textures.clear();
        self.writes.clear();
        self.backs.clear();
        self.back_wanted.clear();
        self.texture_backs.clear();
        self.budget_zeroed = false;
        self.a0_zeroed = false;
        self.indirect_readable = 0;
        self.held.clear();
    }

    /// The steps recorded last write title memory. A copy already recorded on the GPU
    /// only replaces sources it overlaps. Deferred CPU writes invalidate them all.
    fn title_written(&mut self, placed: Option<(usize, usize)>) {
        self.refreshed.clear();
        self.gpu_written.clear();
        self.filled.clear();
        if let Some((address, len)) = placed {
            self.forget_placed_constants(address, len);
        } else if !self.placed_constants.is_empty() || !self.constant_values.is_empty() {
            self.constant_write_version = self.constant_write_version.wrapping_add(1);
            self.placed_constants.clear();
            self.constant_values.clear();
        }
    }
}

impl Drop for Deferred {
    fn drop(&mut self) {
        give_chunks(std::mem::take(&mut self.plane_uploads));
        ALIVE[6].fetch_sub(self.uploads.len() as u64, Ordering::Relaxed);
        ALIVE[7].fetch_sub(self.upload_bytes, Ordering::Relaxed);
        let reusable: Vec<UploadEntry> = std::mem::take(&mut self.uploads)
            .into_iter()
            .filter(|u| u.poolable)
            .map(|u| UploadEntry {
                buffer: u.buffer,
                data: u.data,
                size: u.size,
                shared: u.shared,
            })
            .collect();
        give_uploads(reusable);
    }
}

/// Whether a queue's submissions go to the card without a wait for each
/// (`VICTORY_LATE_WAIT=1`; off by default, and off in the timing run, which
/// waits for every list on its own).
///
/// Every submission was prepared, sent, waited for and copied back before
/// the next one was looked at, so the card stood idle while we prepared
/// and we stood idle while it ran: in run 86 a frame of 446 ms is 134 ms of
/// preparing, 194 ms of waiting and 78 ms of copying back, one after the
/// other, on the one thread that submits.
///
/// With the switch a queue's submission is sent and joins a line of
/// "flights" ([`Flight`]); the thread goes on to the next one while the
/// card runs. The flights are settled together ([`Host::settle`]: one wait
/// for the card, what their shaders wrote copied back once per byte, then
/// their bottom-of-pipe writes and the fence signals behind them, in
/// order) at the next point where the title, or our own preparing, can
/// observe what they do. Those points, exactly:
///
/// 1. a synchronous submission of ours ([`Host::execute`]): a present, a
///    read-back or map of a texture, a clear or upload run at once;
/// 2. the next submission reads title memory that a flight's shaders may
///    write: a title buffer copy, a fill of upload memory, a texture's
///    memory, any step that runs code of ours on title memory
///    ([`late_blocked`]);
/// 3. the next submission refreshes a range of a host copy that a flight's
///    shaders may write, and the title wrote a page of it since it was last
///    copied ([`stale_under_flights`]): the refresh leaves such a range
///    alone until the flight's writes are back, as it always did within a
///    submission;
/// 4. a queue stands at a wait for a memory value that no flight's
///    bottom-of-pipe write is known to satisfy, at an address a flight may
///    write ([`late_met`]);
/// 5. the title blocks on a fence without an event;
/// 6. the card has run every flight (a thread of ours waits for that:
///    [`late_helper`]), or the flights hold [`late_most`] host lists.
///
/// What the title is told (bottom-of-pipe writes, fence values) is told
/// when the card has really run the work, later than before and never
/// earlier; a fence signalled on a queue while flights are in the air is
/// set behind them. A wait for a memory value that a flight's
/// bottom-of-pipe write satisfies counts as met: the waiting part goes to
/// the card behind that flight, which is the order the wait asks for.
///
/// What it assumes beyond today: memory the title rewrites between two of
/// its submissions, without waiting for the first, may be seen by the
/// first's shaders (as on the console, where the card reads title memory
/// when it runs, not when the list is submitted).
pub(crate) fn late() -> bool {
    late_stage() > 0
}

/// `VICTORY_LATE_WAIT`: 0 (off), 1, or 2 ([`late_exact`]).
fn late_stage() -> u8 {
    static STAGE: OnceLock<u8> = OnceLock::new();
    *STAGE.get_or_init(|| {
        if std::env::var_os("VICTORY_GPU_TIMING").is_some() {
            return 0;
        }
        match std::env::var("VICTORY_LATE_WAIT").as_deref() {
            Ok("1") => 1,
            Ok("2") => 2,
            Ok("3") => 3,
            // The relay alone: on top of stage 3.
            Err(_) if crate::shadow::relay() => 3,
            _ => 0,
        }
    })
}

/// Stage 2 of [`late`] (`VICTORY_LATE_WAIT=2`): point 3 of its list is no
/// longer a point. Where the title wrote a page that lies in a range a
/// flight's shaders may write, the bytes the title changed are found (the
/// page as it is now against what the copy held when the flight was
/// prepared) and put into the copy, and only those: what the flight's
/// shaders write beside them stays (`Shadow::merge_under_writes`). The
/// flights are settled for it only where that cannot be done: memory that
/// is not write-watched, or a copy in the card's memory with more changed
/// runs than a submission should send up one by one.
///
/// In run 92 (stage 1) this point settled the flights five times a frame
/// of twelve, each time with the card's work still to wait for: 172 ms a
/// frame of waiting were left of 200.
///
/// What differs from settling first: a byte both the title and a flight's
/// shader wrote is the title's if the shader wrote it first, the shader's
/// if it wrote it afterwards; settled first it was always the shader's.
/// The title writing a byte a shader of its own is writing is a race on
/// the console too.
fn late_exact() -> bool {
    late_stage() > 1
}

/// Stage 3 of [`late`] (`VICTORY_LATE_WAIT=3`: stage 2, and the present is
/// no longer a point where flights are settled). The copy to the back
/// buffer is sent as a flight of its own (`Host::execute_own`, a list of
/// its own for each present in the air) and the swap chain is told to
/// present behind it; the queue's call returns, and the card finishes the
/// frame while the title records the next one. What the title is told
/// about the frame (bottom-of-pipe writes, fences) is told when the card
/// has run it, by the settling thread.
///
/// What is left out with it: the look whether the presented frame is black
/// (diagnostics; it reads the frame back at once). A frame that is saved
/// or listed is presented the old way. Once every second and a half a
/// submission settles the flights all the same, for the sweep that lets
/// idle host objects go (it needs nothing in the air).
pub(crate) fn late_free_present() -> bool {
    late_stage() > 2
}

/// The relay's first stage (`VICTORY_RELAY=1`; off by default; it turns
/// [`late`] on at stage 3 unless `VICTORY_LATE_WAIT` says another stage,
/// and is off with it, in the timing run and with kept snapshots).
///
/// With [`late`] alone every settle does three things on the thread that
/// holds the submission lock: it waits for everything in the air, copies
/// back with the card standing, and only then goes on preparing. The frame
/// stays a relay: the card works about 242 ms of it and one thread
/// prepares, waits and copies back for about 220.
///
/// With the switch a thread of its own ([`relay_worker`]) lands flights as
/// soon as the card has run them, in the order they were sent and without
/// the submission lock: it fetches and merges what their shaders wrote to
/// copies in the card's memory, compares and merges the other copies,
/// frees the flights' ranges, and then does their read-backs, their
/// bottom-of-pipe writes and the fence signals behind them, in the line's
/// order. The submitting thread meanwhile prepares and sends the next
/// submissions. [`Host::settle`] no longer settles anything: it waits until
/// that thread has landed everything in the air, at the same points as
/// before (the list in [`late`]), so whoever can observe title memory, a
/// fence or a present still does so only after the flights before it are
/// merged.
///
/// What makes that safe is in `crate::shadow::relay` (ranges counted per
/// flight; a merge that never stores into memory the card may be writing;
/// sends to card copies numbered) and here: flights land in the order of
/// [`LINE`] by one thread, so a later flight's results never reach title
/// memory before an earlier flight's; the compare on the card stores the
/// hash it made, so each flight's compare flags exactly what changed since
/// the compare before it, however late the pieces are fetched; the fetch
/// goes to the queue under [`QUEUE_ORDER`], which says which sends of
/// title bytes the card had received when it ran.
pub(crate) fn relay() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| late_stage() > 0 && crate::shadow::relay())
}

/// The relay's second stage (`VICTORY_RELAY=2`): a submission that reads
/// title memory a flight's shaders may write (a title buffer copy, a fill
/// of upload memory, a texture) waits only until the flights that declared
/// that memory have landed, not for everything in the air; and at
/// [`late_most`] lists in the air it waits until there are fewer. At `1`
/// both wait for everything.
fn relay_exact() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    // Stage 2 unless `VICTORY_RELAY=1` asks for the first one (the default
    // since the walls of the first room were found drawn in every run with
    // this set and in fewer than half without it).
    *ON.get_or_init(|| relay() && std::env::var_os("VICTORY_RELAY").is_none_or(|v| v == "2"))
}

victory_core::launch_var!("VICTORY_RELAY_COPY", "0", "The relay's fetches from the card come over the copy queue (1)");

/// Whether the pieces the relay fetches from the card's memory come over the
/// card's copy queue (`VICTORY_RELAY_COPY=1`) and not over the queue that
/// draws.
///
/// On the drawing queue a fetch runs behind whatever was sent meanwhile,
/// and with the relay that is most of a frame: the thread that lands flights
/// stood 48 ms of a 120 ms frame waiting for seven fetches of 94 MB in all,
/// a few milliseconds of copying, and everything that waits for a landing
/// (the title's fences, reads of memory flights may write) waited with it.
///
/// What changes: the fetch runs when its flights are done and beside later
/// submissions, so of the sends of title bytes it is only known to have run
/// behind those its own flights ran behind (`CardPlan::sent_as`). Bytes sent
/// later are left out of the merge (`Shadow::card_merge_relay`): they are
/// the title's, newer than what the flights wrote. A later flight's bytes
/// may be in what is fetched, as before.
fn relay_copy() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_RELAY_COPY").is_some_and(|v| v == "1"))
}

/// Whether `VICTORY_FLIGHT_CAPTURE` is in effect ([`flight`]): copies in the
/// card's memory are then put in its class (`crate::shadow`).
pub(crate) fn flight_capture_on() -> bool {
    flight::on()
}

/// Told when something joins [`LINE`], for the thread that lands flights
/// ([`relay`]); [`LINE_MOVED`] stays the word for the thread that looks at
/// what queues hold.
static RELAY_MOVED: std::sync::Condvar = std::sync::Condvar::new();

/// Told when flights have landed ([`relay`]): who waits for that looks
/// again.
static LINE_LANDED: std::sync::Condvar = std::sync::Condvar::new();

/// With [`relay`], the order of what we put on the queue: the number of
/// sends of changed ranges to copies in the card's memory so far
/// (`Host::card_before`). Held from the taking of the ranges until their
/// list is on the queue, and while a fetch of pieces goes to the queue: a
/// fetch sent with the count at N ran behind sends 1..N and ahead of every
/// later one.
static QUEUE_ORDER: Mutex<u64> = Mutex::new(0);

/// Since the last frame-rate line, of the thread that lands flights
/// ([`relay`]): landings, flights landed, microseconds it waited for the
/// card with nothing to land, microseconds it waited for fetches of card
/// copies' pieces, microseconds of landing in all.
static RELAY_STATS: [std::sync::atomic::AtomicU64; 5] = [const { std::sync::atomic::AtomicU64::new(0) }; 5];

/// Of the line's things in order (a flight: the value signalled on the
/// host's fence behind it; a write or a signal behind a flight: `None`):
/// how many, from the front, can be landed when the card has reached
/// `completed`: everything ahead of the first flight it has not run. A
/// later flight never lands before an earlier one, and what follows a
/// flight (its bottom-of-pipe writes, signals) never before the flight.
#[inline]
pub(crate) const fn fence_device_removed(completed: u64) -> bool {
    completed == u64::MAX
}

fn landable(line: &[Option<u64>], completed: u64) -> usize {
    line.iter().position(|f| f.is_some_and(|f| f > completed)).unwrap_or(line.len())
}

/// Test only (`VICTORY_LAND_NEVER_LEN`, a copy's length in hex): whether a
/// piece of a copy of that length is not brought back from the card at all,
/// to measure what its landing costs. Unsafe if the CPU reads that memory;
/// the bytes left out are counted for the log.
fn land_never(shadow: &crate::shadow::Shadow, lo: usize, hi: usize) -> bool {
    crate::probe::saw(shadow.span().0, shadow.span().1);
    static LEN: OnceLock<Option<u64>> = OnceLock::new();
    let len = *LEN.get_or_init(|| {
        std::env::var("VICTORY_LAND_NEVER_LEN")
            .ok()
            .and_then(|v| u64::from_str_radix(v.trim().trim_start_matches("0x"), 16).ok())
    });
    // (The copy may be the view's length or rounded up to 64 KiB.)
    if len.is_none_or(|len| !(len..=(len + 0xffff) & !0xffff).contains(&shadow.span().1)) {
        return false;
    }
    static LEFT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    static TOLD: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let left = LEFT.fetch_add(hi.saturating_sub(lo) as u64, Ordering::Relaxed);
    let now = now_ms();
    if now >= TOLD.load(Ordering::Relaxed) + 5_000 {
        TOLD.store(now, Ordering::Relaxed);
        tracing::info!(
            "VICTORY_LAND_NEVER_LEN: {} MB of a copy {:#x} long left on the card since the start (test only)",
            left >> 20,
            shadow.span().1
        );
    }
    true
}

/// `attr_skip` (`crate::perf::ATTR_SKIP`): whether the piece `[lo, hi)` of
/// `shadow` lies in memory the title said only the CPU writes and the GPU
/// reads, or that it maps write-combined, and is not fetched back. Only the
/// fetch is left out: the write guard and the watch of the copy stay.
fn attr_skipped(shadow: &crate::shadow::Shadow, lo: usize, hi: usize) -> bool {
    crate::allocclass::skip_back(shadow.span().0 as usize + lo, hi.saturating_sub(lo))
}

/// `attr_skip` 3: the pieces fetched of the kinds it would leave out
/// (one in eight) against the CPU side's bytes, counting those that differ.
/// `gpu` gives the fetched bytes of a piece (copy, start, end, offset).
fn attr_verify<'a>(pieces: impl Iterator<Item = (&'a crate::shadow::Shadow, usize, usize, &'a [u8])>) {
    for (shadow, lo, _hi, gpu) in pieces {
        let address = shadow.span().0 as usize + lo;
        if crate::allocclass::skippable(2, crate::allocclass::kind_at(address)) {
            crate::allocclass::verify(address, shadow.card_differs(lo, gpu));
        }
    }
}

/// For one plan of copies in the card's memory, with [`relay`]: `flags`
/// holds, for every piece of every range of the plan, the copy, the
/// piece's number in the copy and whether the compare flagged it there (or
/// did not run). The pieces to fetch, under whichever range, in order: all
/// of them flagged under any. Two ranges of a plan may hold parts of the same
/// 64 KiB piece; the compare hashes the whole piece for each and stores
/// the hash, so the second of them may find it stored already and not
/// flag it.
fn flagged_pieces(flags: &[(usize, u32, bool)]) -> Vec<(usize, u32)> {
    let mut pieces: Vec<(usize, u32)> = flags.iter().filter(|f| f.2).map(|f| (f.0, f.1)).collect();
    pieces.sort_unstable();
    pieces.dedup();
    pieces
}

#[cfg(test)]
#[path = "host/tests/relay_tests.rs"]
mod relay_tests;

/// The most host lists in the air before the flights are settled
/// (`VICTORY_LATE_WAIT_LISTS`, 32 when unset, the safe pair's; 256 is the
/// opt-in fast pair's, see [`parse_late_most`]; at `=128`, the value before 256, with the
/// relay it stopped the submitting thread twice a frame for 92-103 ms in
/// all while the card stood idle 64-113 ms a frame, runs 158, 159 and 162;
/// 32 settled the flights three times a
/// frame in run 92 and 64 still 1.3-1.7 times in run 99, with 12,919 tables
/// asked and none refused; watch "tables asked, N refused"): their dynamic
/// descriptor slots, upload
/// memory and scratch chunks are held until then, and a frame's lists held
/// all at once ran the slots out before (run 45).
fn late_most() -> usize {
    let most = late_most_asked();
    if settle_room() { most * 2 } else { most }
}

/// [`late_most`] as asked, before `VICTORY_SETTLE_ROOM` doubles it: the
/// variable, read at the first use, or what the mod menu set since
/// (`VICTORY_MOD_MENU`, [`set_late_most`]). 0 is "not read yet" (a value is
/// at least 1).
static LATE_MOST: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// `VICTORY_LATE_WAIT_LISTS`'s value as [`late_most`] takes it: a number, at
/// least 1; unset or not a number, 32 (the safe pair's; 256 is the opt-in fast pair's, which
/// stretches faces without copy-back by class).
pub(crate) fn parse_late_most(value: Option<&str>) -> usize {
    value.and_then(|v| v.trim().parse().ok()).unwrap_or(32).max(1)
}

/// [`LATE_MOST`], read from the variable at the first call.
pub(crate) fn late_most_asked() -> usize {
    let most = LATE_MOST.load(Ordering::Relaxed);
    if most != 0 {
        return most;
    }
    let read = parse_late_most(std::env::var("VICTORY_LATE_WAIT_LISTS").ok().as_deref());
    // A value the menu set meanwhile is kept.
    match LATE_MOST.compare_exchange(0, read, Ordering::Relaxed, Ordering::Relaxed) {
        Ok(_) => read,
        Err(now) => now,
    }
}

/// Changes [`late_most`] while the title runs (the mod menu). Safe at any
/// moment: each submission compares its count of lists in the air with it
/// as it is sent (the late path, `*flying >= late_most()`), and the relay's wait reads it
/// again each time it looks (`relay_wait(WHY_MOST, ..)`). Lowered, the next
/// submission settles (or waits for fewer) as it would at that cap; raised,
/// more lists stay in the air, holding their dynamic slots, upload memory
/// and scratch chunks longer (a frame's lists all held ran the slots out in
/// run 45: watch "tables asked, N refused" at 512). Nothing is sized from it.
pub(crate) fn set_late_most(most: usize) {
    LATE_MOST.store(most.max(1), Ordering::Relaxed);
}

victory_core::launch_var!("VICTORY_SETTLE_ROOM", "0", "Flights get twice the room before lists in the air settles them (1; alt in turn)");

/// Whether the flights get twice the room before "lists in the air"
/// settles them ([`late_most`]) and eight times the changed runs before
/// the merge under shaders' writes gives up and settles them
/// ([`stale_under_flights`]) (`VICTORY_SETTLE_ROOM=1`; off by default: the
/// caps as set; `alt`: twenty seconds with, twenty without, in turn, each
/// change said in the log).
///
/// From fxceless/victory-fork commit 06702fe8 (GPL-3.0-or-later, as this),
/// which measured 11.5 ms less of the preparing thread's work a frame at
/// its boat save, where the submitting thread waited 4.9 to 6.6 ms a frame
/// in settles for these two reasons. Watch the "settled for" line ("256
/// lists in the air", "title memory changed under shader writes") and the
/// tables line ("N refused": dynamic slots are held while lists fly).
fn settle_room() -> bool {
    /// 0 off, 1 on, 2 in turn.
    static MODE: OnceLock<u8> = OnceLock::new();
    match *MODE.get_or_init(|| match std::env::var("VICTORY_SETTLE_ROOM").as_deref().map(str::trim) {
        Ok("1") => 1,
        Ok("alt") => 2,
        _ => 0,
    }) {
        0 => false,
        1 => true,
        _ => {
            static EPOCH: OnceLock<std::time::Instant> = OnceLock::new();
            let on = (EPOCH.get_or_init(std::time::Instant::now).elapsed().as_secs() / 20) % 2 == 1;
            static LAST: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(2);
            if LAST.swap(u8::from(on), Ordering::Relaxed) != u8::from(on) {
                tracing::info!(
                    "flights get more room (lists in the air x2, changed runs merged x8) before they are settled from now (VICTORY_SETTLE_ROOM=alt): {}",
                    if on { "ON" } else { "off, the caps as set" }
                );
            }
            on
        }
    }
}

/// Whether a submission with bottom-of-pipe writes may fly
/// (`VICTORY_LATE_WAIT_WRITES=0`: it is settled as soon as it is sent, so
/// the title is told at once, as before; for telling a title that polls
/// such a value from one that does not).
fn late_writes() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_LATE_WAIT_WRITES").is_none_or(|v| v != "0"))
}

/// Per host copy, the ranges a submission's shaders may write, as declared
/// (address, end).
type Declared = (std::sync::Arc<crate::shadow::Shadow>, Vec<(usize, usize)>);

/// What [`Host::submit`] hands back for a submission it sent and did not
/// wait for.
struct Sent {
    /// Its number among the submissions started.
    number: u64,
    card: Option<CardPlan>,
    back: Vec<Declared>,
    /// What was taken off it to be done on the card.
    own: Option<card_steps::Taken>,
    /// Title-memory ranges written when its shader textures are copied back.
    texture_back_ranges: Vec<(usize, usize)>,
    /// Its bottom-of-pipe writes.
    writes: Vec<(usize, crate::queue::Written, usize)>,
    /// Published ([`split_send`]): what the thread that sends it does.
    handoff: Option<Box<Handoff>>,
}

/// Whether a submission sent ahead is prepared by the line's thread and
/// sent by [`sender`], the next one prepared meanwhile (the live switch
/// `submit_split`, `VICTORY_SUBMIT_SPLIT`; 0, the default: one thread does
/// both, exactly as before). Only with the relay's second stage, its fetches
/// on the card's copy queue as the thread that lands flights made them
/// ([`RELAY_FETCH_COPY`]) and the sends taken at preparing (`send::own`);
/// not with the diagnostics' look at what goes up (`upcheck`) nor the flight
/// capture, which record on the submitting thread. Asked once per
/// submission ([`Host::send_late`]): with it off a submission waits for every
/// one published ([`wait_sent`]) before anything of its goes to the queue,
/// so it may change while the title runs (`alt` in one session).
///
/// After trustno1-coder/VIctory-NVIDIA #1418 (Biskwit's d5bd9d8 with the
/// review fixes of yeedgrthfgv: the copy queue checked, the wait for every
/// flight ahead, the sender's own counts and its own wait) and #3103 (qlfu:
/// waits for everything go behind the sender's tail).
///
/// What the next submission's preparing may assume of a published one:
/// - It is in the air: in [`LINE`] with its declared ranges and
///   bottom-of-pipe writes, so whatever asks what flights write waits for it
///   or has the card read behind it; the relay lands it only once the card
///   reached its fence, which the sender signals after its lists.
/// - Its CPU work is done: title memory its steps wrote, its refreshes and
///   snapshots, its bytes for copies in the card's memory (taken,
///   [`Host::card_take`]), its placed copies' references, the copies of
///   other flights' bytes it asked for ([`Host::send_from_writers`], recorded,
///   their CPU notes made).
/// - Not done: nothing of it is on the queue, its compare plan is not made
///   (only [`Host::relay_land`] reads it, once the card ran it), the heaps'
///   records it waits for and the slots that wait for textures are the
///   sender's.
///
/// Order on the drawing queue: published ones are sent by [`sender`] alone,
/// in publishing order (their fence values, given under the submission
/// lock, rise in that order); every other submission waits under that lock
/// until every one published was sent ([`wait_sent`]) and gets a higher
/// value. The relay's fetches go to the copy queue and know their order
/// from their plans' numbers, which are given in the same order.
///
/// Locks: the sender never takes the submission lock nor waits for the
/// line's thread, only for landings of flights it sent ([`sender_wait`]) and
/// for the heaps' records' thread. So a holder of the submission lock may
/// wait for published flights to land.
pub(crate) fn split_send() -> bool {
    crate::perf::submit_split()
        && relay_exact()
        && relay_copy()
        && send::own()
        && RELAY_FETCH_COPY.load(Ordering::Acquire) == 1
        && !upcheck::on()
        && !flight::on()
        && !crate::tiles::wanted()
}

/// How the thread that lands flights fetches card copies' pieces
/// ([`Host::make_relay_fetch`]): 0 not made yet, 1 on the card's copy queue,
/// 2 on the drawing queue. [`split_send`] waits for 1: a fetch on the
/// drawing queue takes every flight in the line as given to the queue
/// already (`line().target`), which a published one is not until sent.
static RELAY_FETCH_COPY: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// What [`Host::card_gather`] (and with [`split_send`] [`Host::card_take`])
/// took for copies in the card's memory, for [`Host::card_record`].
struct CardTake {
    declared: Vec<Declared>,
    looked: Vec<crate::picked::Range>,
    sent_as: u64,
    dirty: Vec<(std::sync::Arc<crate::shadow::Shadow>, crate::shadow::DirtyRanges)>,
    /// Copies sent whole, made already ([`Host::card_take`]).
    whole: Option<Vec<std::sync::Arc<crate::shadow::Shadow>>>,
    /// The bytes going up, taken already ([`Host::card_take`]).
    own: Option<Option<send::Own>>,
}

/// A published submission ([`split_send`]), for [`sender`].
struct Handoff {
    /// Its number among the submissions started, and its fence value.
    number: u64,
    fence: u64,
    lists: Vec<Option<ID3D12CommandList>>,
    /// Where each run's lists begin in `lists`, and the runs at which
    /// another part begins.
    firsts: Vec<usize>,
    parts: Vec<usize>,
    take: Option<CardTake>,
    /// The copies of other flights' bytes, recorded ([`Host::send_from_writers`]).
    from_writers: Option<ID3D12CommandList>,
    flown: bool,
    heaps: crate::descriptor::SyncedHeaps,
}

// SAFETY: D3D12 objects are free-threaded; a handoff is touched by the
// thread that publishes it and then by the sender alone.
unsafe impl Send for Handoff {}

/// With [`split_send`]: the submissions published and not taken by [`sender`]
/// yet, oldest first; how many were published, and how many sent.
static SENDS: Mutex<(std::collections::VecDeque<Box<Handoff>>, u64, u64)> =
    Mutex::new((std::collections::VecDeque::new(), 0, 0));
static SENDS_MOVED: std::sync::Condvar = std::sync::Condvar::new();

/// Since the last frame line, of [`sender`]: submissions sent, microseconds
/// it worked, of them waiting for landings; microseconds other submissions
/// waited for it ([`wait_sent`]).
static SEND_STATS: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// Tests: milliseconds [`Host::send_published`] waits before it begins.
#[cfg(test)]
static SENDER_SLOW_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Whether anything was ever published ([`publish`]); until then
/// [`wait_sent`] has nothing to wait for and does not take [`SENDS`], so a run
/// without `VICTORY_SUBMIT_SPLIT` never touches it.
static EVER_PUBLISHED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// A submission is published ([`split_send`]): the sender sends it. Called
/// under the submission lock, after the flight joined [`LINE`].
fn publish(handoff: Box<Handoff>) {
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        if let Err(e) = std::thread::Builder::new().name("victory-send".into()).spawn(sender) {
            fail(format_args!("no thread to send prepared submissions (VICTORY_SUBMIT_SPLIT): {e}"));
        }
        tracing::info!("submissions are sent by a thread of their own, the next one prepared meanwhile (VICTORY_SUBMIT_SPLIT)");
    });
    EVER_PUBLISHED.store(true, Ordering::Release);
    let mut sends = SENDS.lock().unwrap_or_else(|e| e.into_inner());
    sends.0.push_back(handoff);
    sends.1 += 1;
    drop(sends);
    SENDS_MOVED.notify_all();
}

/// Waits until [`sender`] has sent every submission published so far, its
/// tail after the signal included. Every caller holds the submission lock,
/// under which [`publish`] sets [`EVER_PUBLISHED`]: never missed by one that
/// must wait.
fn wait_sent() {
    if !EVER_PUBLISHED.load(Ordering::Acquire) {
        return;
    }
    let mut sends = SENDS.lock().unwrap_or_else(|e| e.into_inner());
    if sends.1 == sends.2 {
        return;
    }
    let waiting = std::time::Instant::now();
    let _waiting = crate::timeline::span("waiting for published submissions to be sent");
    while sends.1 != sends.2 {
        sends = SENDS_MOVED.wait(sends).unwrap_or_else(|e| e.into_inner());
    }
    SEND_STATS[3].fetch_add(waiting.elapsed().as_micros() as u64, Ordering::Relaxed);
}

/// Whether a submission was ever published ([`split_send`]): the waits for
/// everything then go behind the sender too (#3103).
fn ever_published() -> bool {
    EVER_PUBLISHED.load(Ordering::Acquire)
}

/// The thread that sends published submissions ([`split_send`]), in order.
fn sender() {
    use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL};
    // SAFETY: this thread's own priority.
    unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL) };
    crate::cores::keep_on_fast_cores("victory-send");
    // It does work the line of the title's submissions waits for.
    crate::queue::no_drain_here();
    let Some(host) = host() else {
        return;
    };
    let ended = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        loop {
            let handoff = {
                let mut sends = SENDS.lock().unwrap_or_else(|e| e.into_inner());
                loop {
                    if let Some(handoff) = sends.0.pop_front() {
                        break handoff;
                    }
                    sends = SENDS_MOVED.wait(sends).unwrap_or_else(|e| e.into_inner());
                }
            };
            host.send_published(*handoff);
            SENDS.lock().unwrap_or_else(|e| e.into_inner()).2 += 1;
            SENDS_MOVED.notify_all();
        }
    }));
    if ended.is_err() {
        // Nothing published would ever be sent, nor land.
        fail(format_args!("the thread that sends prepared submissions panicked (VICTORY_SUBMIT_SPLIT)"));
    }
}

/// For the frame line: the sender's work ([`split_send`]), once anything
/// was published.
fn send_line(frames: f64) {
    let sends: Vec<f64> = SEND_STATS.iter().map(|s| s.swap(0, Ordering::Relaxed) as f64 / frames).collect();
    if !ever_published() {
        return;
    }
    tracing::info!(
        "the thread that sends prepared submissions, per frame (VICTORY_SUBMIT_SPLIT): {:.1} sent, it worked {:.1} ms, \
         {:.1} of them waiting for landings; other submissions waited {:.1} ms for it",
        sends[0],
        sends[1] / 1000.0,
        sends[2] / 1000.0,
        sends[3] / 1000.0
    );
}

/// Whether a submission sent ahead writes title memory when it lands: a
/// writer flight of the `writer` frame throttle. The same
/// things [`card_steps::writers`] names, and the copies in the card's memory
/// it fetches and merges:
/// - `back`: shader writes declared into host copies, copied back or (copies
///   in the card's memory) compared, fetched and merged ([`Host::relay_land`]);
/// - `card`: those fetches, also the pieces `lazy` left pending and sweeps
///   now (not the ranges only looked at, `picked`);
/// - `texture_back_ranges` and the lists' read-backs (`HostList::defer_read_back`,
///   [`read_backs`]): texels and query or buffer read-backs put into title
///   memory;
/// - `own`: copies into title memory done on the card ([`card_steps`]);
/// - `writes`: its bottom-of-pipe writes (`Late::Write`).
///
/// Not writers: fence signals behind it (whoever reads one waits for it), and
/// everything that only writes the card's own memory (render targets, host
/// textures, the present's copy).
///
/// Which of them, as `crate::throttle::WRITES_` bits (0: not a writer); the
/// frame throttle line counts them.
fn writes_title(sent: &Sent, runs: &[&HostList]) -> u8 {
    use crate::throttle::{WRITES_BACK, WRITES_BOTTOM, WRITES_CARD_COPY, WRITES_READ_BACK};
    let mut w = 0;
    if sent.back.iter().any(|(_, ranges)| !ranges.is_empty())
        || sent.card.as_ref().is_some_and(|c| c.ranges.iter().any(|r| !r.picked))
    {
        w |= WRITES_BACK;
    }
    if !sent.texture_back_ranges.is_empty()
        || runs.iter().any(|list| {
            let d = list.deferred();
            !d.backs.is_empty() || !d.texture_backs.is_empty()
        })
    {
        w |= WRITES_READ_BACK;
    }
    if sent.own.as_ref().is_some_and(card_steps::Taken::copies_any) {
        w |= WRITES_CARD_COPY;
    }
    if !sent.writes.is_empty() {
        w |= WRITES_BOTTOM;
    }
    w
}

/// The title memory `runs` read (or wrote on the CPU) when they were
/// prepared, for the throttle probe (`crate::throttle::probe`).
fn prepared_ranges(runs: &[&HostList]) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    for list in runs {
        for step in &list.deferred().copies {
            match step {
                &Step::Copy(dst, src, len) => {
                    out.push((src, src.saturating_add(len)));
                    out.push((dst, dst.saturating_add(len)));
                }
                &Step::Fill(_, src, len, _) => out.push((src, src.saturating_add(len))),
                &Step::Refresh(_, at, len) => out.push((at, at.saturating_add(len))),
                &Step::Host(_, (from, to)) => out.push((from, to)),
                Step::Texture(staging) => {
                    let (at, len) = staging.memory();
                    out.push((at, at.saturating_add(len)));
                }
                &Step::Plane((at, len), _) => out.push((at, at.saturating_add(len))),
                Step::Placed(p) => {
                    out.push((p.src, p.src.saturating_add(p.len)));
                    out.push((p.dst, p.dst.saturating_add(p.len)));
                }
                Step::Run(_) | Step::GpuWrite(..) => {}
            }
        }
    }
    out
}

/// A submission on the card that has not been waited for ([`late`]): its
/// host lists, taken from the title's (which it may reset meanwhile), and
/// what is to be done once it has run.
struct Flight {
    number: u64,
    /// The value signalled on the host's fence behind it.
    fence: u64,
    lists: Vec<crate::list::Detached>,
    order: Vec<usize>,
    card: Option<CardPlan>,
    back: Vec<Declared>,
    /// The list of ours that ran ahead of them ([`card_steps`]).
    own: Option<card_steps::Taken>,
    texture_back_ranges: Vec<(usize, usize)>,
}

/// One thing in the line of what waits for the card, in order.
enum Late {
    Run(Flight),
    /// A bottom-of-pipe write of the flight before it: address, what, bytes.
    Write(usize, crate::queue::Written, usize),
    /// A fence (its address) signalled behind the flights before it.
    Signal(usize, u64),
}

struct Line {
    line: Vec<Late>,
    /// The title memory the flights' shaders and texture readbacks may write
    /// (address, end), in order and joined.
    written: Vec<(usize, usize)>,
    /// `written`, with big card copies' parts only where written lately
    /// ([`lazy::narrow`]; empty when that is off): what steps wait for.
    narrow: Vec<(usize, usize)>,
    /// Host lists in the flights.
    lists: usize,
    /// The value signalled on the host's fence behind the last flight.
    target: u64,
    /// A settle has taken the line and is not done: a signal still goes
    /// behind it.
    settling: bool,
    /// Something was settled away from a queue's own calls: the helper
    /// thread looks at what queues hold.
    poke: bool,
    /// Host lists of settled flights, reset and given back outside the
    /// submission lock ([`land`]: a settle may run under a caller's own
    /// locks).
    landed: Vec<(Vec<crate::list::Detached>, Vec<usize>)>,
    /// With [`relay`]: the bottom-of-pipe writes of the flights being
    /// landed (taken out of `line`, not done yet), for [`late_met`].
    in_hand: Vec<(usize, crate::queue::Written, usize)>,
    /// With [`card_steps`]: what the flights being landed write.
    landing: Vec<card_steps::Writer>,
    /// `written` per host copy it is written through ([`CopyWrites`]), for
    /// the flights in the air and those being landed, as `written`.
    by_copy: Vec<CopyWrites>,
    /// With [`relay`]: things of the line landed so far, and how many the
    /// landing under way took ([`crate::perf::settle_unlocked`]).
    landed_items: u64,
    taking: u64,
}

// SAFETY: D3D12 objects (free-threaded) and host lists nothing records
// into; touched under the lock.
unsafe impl Send for Line {}

static LINE: Mutex<Line> = Mutex::new(Line {
    line: Vec::new(),
    written: Vec::new(),
    narrow: Vec::new(),
    lists: 0,
    target: 0,
    settling: false,
    poke: false,
    landed: Vec::new(),
    in_hand: Vec::new(),
    landing: Vec::new(),
    by_copy: Vec::new(),
    landed_items: 0,
    taking: 0,
});
/// Told when a flight joins [`LINE`] or it is poked.
static LINE_MOVED: std::sync::Condvar = std::sync::Condvar::new();

/// Host lists in the air, for the menu's plate: `None` while the line is in
/// use (it is never waited for).
pub(crate) fn lists_in_air() -> Option<usize> {
    LINE.try_lock().ok().map(|l| l.lists)
}

fn line() -> std::sync::MutexGuard<'static, Line> {
    LINE.lock().unwrap_or_else(|e| e.into_inner())
}

impl Line {
    /// What steps of a submission wait for (or are done on the card for):
    /// `written`, or with [`lazy::narrow`] its narrowed form.
    fn blocking(&self) -> &Vec<(usize, usize)> {
        if lazy::narrow() { &self.narrow } else { &self.written }
    }

    /// A flight's declared writes and texture read-backs join `written` (and
    /// `narrow`).
    fn joined(&mut self, back: &[Declared], textures: &[(usize, usize)]) {
        join_ranges(&mut self.written, back.iter().flat_map(|(_, r)| r.iter().copied()).chain(textures.iter().copied()));
        if lazy::narrow() {
            let mut more: Vec<(usize, usize)> = textures.to_vec();
            for (shadow, ranges) in back {
                if lazy::on(shadow) {
                    for &(from, to) in ranges {
                        lazy::hot_within(shadow, from, to, &mut more);
                    }
                } else {
                    more.extend(ranges.iter().copied());
                }
            }
            join_ranges(&mut self.narrow, more);
        }
    }
}

/// Why flights were settled ([`LATE_STATS`]' places from 2 on).
const WHY_SYNC: usize = 2;
const WHY_CARD_DONE: usize = 3;
const WHY_VALUE: usize = 4;
const WHY_STALE: usize = 5;
const WHY_READ: usize = 6;
const WHY_RUN: usize = 7;
const WHY_MOST: usize = 8;
const WHY_WRITES: usize = 9;
const WHY_FENCE: usize = 10;

/// Since the last frame-rate line: submissions sent without a wait;
/// settles; settles by reason ([`WHY_SYNC`]..); flights settled;
/// microseconds settles waited for the card; value waits met by a flight's
/// bottom-of-pipe write; fence signals set behind flights.
/// Then: the settles for title memory read, by what read it (a buffer
/// copy, a fill of upload memory, a texture).
static LATE_STATS: [std::sync::atomic::AtomicU64; 18] = [const { std::sync::atomic::AtomicU64::new(0) }; 18];

/// Since the last frame-rate line: the microseconds settles waited for the
/// card, by why they settled (the `WHY_` places).
static LATE_WAITED: [std::sync::atomic::AtomicU64; 11] = [const { std::sync::atomic::AtomicU64::new(0) }; 11];

/// Whether `[from, to)` touches one of `ranges` (in order, joined).
fn touches(ranges: &[(usize, usize)], from: usize, to: usize) -> bool {
    if from >= to {
        return false;
    }
    let at = ranges.partition_point(|r| r.1 <= from);
    ranges.get(at).is_some_and(|r| r.0 < to)
}

/// `ranges` with `more`, in order, joined where they overlap or touch.
fn join_ranges(ranges: &mut Vec<(usize, usize)>, more: impl IntoIterator<Item = (usize, usize)>) {
    ranges.extend(more.into_iter().filter(|r| r.0 < r.1));
    ranges.sort_unstable();
    let mut out: Vec<(usize, usize)> = Vec::with_capacity(ranges.len());
    for &(from, to) in ranges.iter() {
        match out.last_mut() {
            Some(last) if from <= last.1 => last.1 = last.1.max(to),
            _ => out.push((from, to)),
        }
    }
    *ranges = out;
}

/// Whether anything is in the air.
fn flying() -> bool {
    if !late() {
        return false;
    }
    let line = line();
    // (With the relay: also while flights are being landed.)
    line.settling || line.line.iter().any(|l| matches!(l, Late::Run(_)))
}

/// With flights in the air ([`late`]): why `runs` cannot be prepared
/// before they are settled, if so. Preparing reads title memory on the
/// CPU (the title's buffer copies, fills of upload memory, textures) and
/// runs steps of ours that may read or write it anywhere; what the
/// flights' shaders write is not there yet.
fn late_blocked(runs: &[&HostList]) -> Option<usize> {
    let (written, copies) = {
        let line = line();
        if line.blocking().is_empty() {
            return None;
        }
        (line.blocking().clone(), card_steps::copies(&line))
    };
    blocked_by(&written, runs, true).or_else(|| card_steps::copied_read(&copies, runs).then_some(WHY_READ))
}

/// Whether a small fill of upload memory, or copy of a title buffer, goes on without waiting for
/// flights when the title itself wrote the memory since they were given it
/// (`VICTORY_FILL_TITLE=1`; off by default).
///
/// The title's 174 MB heap is declared written as a whole (a root view has
/// no size), and the title keeps a ring of constants in it: one fill of 480
/// bytes a frame, at a new place each time, waited for every flight's
/// copy-back, some 30 ms of a 130 ms frame (run blame1: 38 of the 40 waits
/// named). The title writes those bytes just before the draw that reads
/// them, which takes the block's guard off ([`crate::watch::written_since_taken`]).
///
/// Or no shader's write went into that page in the last 600 frames
/// ([`crate::watch::landed_lately`]): the first alone left two thirds of
/// the wait, for constants at the end of a 64 KiB page that the title wrote
/// before the page was taken.
///
/// What can go wrong: a constant a flight's shader really writes, in a
/// block that the title (or an earlier flight's copy-back) also wrote, or
/// for the first time, is read as it was before that flight.
fn fill_is_titles(src: usize, len: usize) -> bool {
    const SMALL: usize = 64 << 10;
    static ON: OnceLock<bool> = OnceLock::new();
    let on = *ON.get_or_init(|| std::env::var_os("VICTORY_FILL_TITLE").is_some_and(|v| v == "1"));
    on && len <= SMALL && (crate::watch::written_since_taken(src, len) || !crate::watch::landed_lately(src, len, 600))
}

fn fill_title_mode() -> u32 {
    static MODE: OnceLock<u32> = OnceLock::new();
    *MODE.get_or_init(|| u32::from(std::env::var_os("VICTORY_FILL_TITLE").is_some_and(|v| v == "1")))
}

/// Diagnostics: the waits for flights, by what waited, why it was not done
/// on the card ([`card_steps`]), its bytes, and the declared write it lies
/// in (start, bytes).
#[cfg(feature = "diagnostics")]
type Blamed = (&'static str, &'static str, usize, usize, usize);
/// How often and how long, and the address the last one read.
#[cfg(feature = "diagnostics")]
static BLAME: Mutex<Option<std::collections::HashMap<Blamed, (u64, u64, usize)>>> = Mutex::new(None);
/// What the wait that comes next is for, and why not on the card.
#[cfg(feature = "diagnostics")]
static BLAMED: Mutex<(Option<(Blamed, usize)>, &'static str)> = Mutex::new((None, ""));

/// Diagnostics: shader writes declared over a megabyte or more: the range
/// (from, to) and what declares it ([`wide_write`]): how often, and its
/// shaders.
#[cfg(feature = "diagnostics")]
static WIDE_WRITES: Mutex<Option<std::collections::HashMap<(usize, usize, usize), (u64, String)>>> = Mutex::new(None);

/// Diagnostics: a draw or dispatch declares that it writes `len` bytes at
/// `address`, through a root view of `pipeline`, a view in a table (0) or a
/// raw address (1).
#[cfg(feature = "diagnostics")]
pub(crate) fn wide_write(address: u64, len: u64, pipeline: usize) {
    if len < 1 << 20 {
        return;
    }
    let mut all = WIDE_WRITES.lock().unwrap_or_else(|e| e.into_inner());
    let e = all
        .get_or_insert_with(Default::default)
        .entry((address as usize, (address + len) as usize, pipeline))
        .or_insert_with(|| {
            let shaders = match pipeline {
                0 => "a view in a table".into(),
                1 => "a raw address".into(),
                p => crate::pipeline::host_pipeline(p as crate::object::This).map_or_else(String::new, |p| {
                    p.stages.iter().map(|s| s.shader.hash.to_string()).collect::<Vec<_>>().join("+")
                }),
            };
            (0, shaders)
        });
    e.0 += 1;
}

#[cfg(feature = "diagnostics")]
fn blame(kind: &'static str, written: &[(usize, usize)], at: usize, len: usize) {
    let i = written.partition_point(|r| r.1 <= at);
    let (from, to) = written.get(i).copied().unwrap_or((0, 0));
    let mut blamed = BLAMED.lock().unwrap_or_else(|e| e.into_inner());
    let why = blamed.1;
    blamed.0 = Some(((kind, why, len, from, to - from), at));
}

/// Why [`card_steps`] left the submission to the wait that comes next.
#[cfg(feature = "diagnostics")]
fn refused(why: &'static str) {
    *BLAMED.lock().unwrap_or_else(|e| e.into_inner()) = (None, why);
}

/// The wait that comes next is for these ranges ([`stale_under_flights`]).
#[cfg(feature = "diagnostics")]
fn blame_stale(stale: &[(std::sync::Arc<crate::shadow::Shadow>, usize, usize)]) {
    if let Some((shadow, from, _)) = stale.first() {
        let (start, len) = shadow.span();
        let key = ("title memory changed under shader writes", crate::shadow::stale_why(), 0, start as usize, len as usize);
        BLAMED.lock().unwrap_or_else(|e| e.into_inner()).0 = Some((key, *from));
    }
}

/// The wait for what [`blame`] last named, or a wait of another reason than
/// title memory read, took `us`.
#[cfg(feature = "diagnostics")]
fn blamed(why: usize, us: u64) {
    let (named, refused) = std::mem::replace(&mut *BLAMED.lock().unwrap_or_else(|e| e.into_inner()), (None, ""));
    let (key, at) = match (why, named) {
        (WHY_READ | WHY_STALE, Some(named)) => named,
        (WHY_READ, None) => (("a host copy of what a copy done on the card wrote", refused, 0, 0, 0), 0),
        _ => {
            let kind = match why {
                WHY_SYNC => "a synchronous submission, a present or the sweep",
                WHY_VALUE => "a memory value",
                WHY_STALE => "title memory changed under shader writes",
                WHY_RUN => "a step of ours",
                WHY_MOST => "lists in the air",
                WHY_FENCE => "a blocking fence wait",
                _ => "another reason",
            };
            ((kind, "", 0, 0, 0), 0)
        }
    };
    let mut all = BLAME.lock().unwrap_or_else(|e| e.into_inner());
    let e = all.get_or_insert_with(Default::default).entry(key).or_default();
    *e = (e.0 + 1, e.1 + us, at);
}

/// Whether flights that write `written` stop a read of `len` bytes at `src`.
fn read_blocked(written: &[(usize, usize)], src: usize, len: usize) -> bool {
    touches(written, src, src + len) && !fill_is_titles(src, len)
}

/// Whether they stop a title buffer copy, and if so whether by its source.
fn copy_blocked(written: &[(usize, usize)], dst: usize, src: usize, len: usize) -> Option<bool> {
    let read = read_blocked(written, src, len);
    (read || touches(written, dst, dst + len)).then_some(read)
}

/// [`late_blocked`] against `written`, the title memory flights' shaders
/// may write (in order, joined); `count` whether the kind of read is
/// counted for the frame line.
fn blocked_by(written: &[(usize, usize)], runs: &[&HostList], count: bool) -> Option<usize> {
    if written.is_empty() {
        return None;
    }
    // Destinations of copies at their place, if a step reads them.
    let mut placed: Vec<(usize, usize)> = Vec::new();
    for list in runs {
        for step in &list.deferred().copies {
            match step {
                &Step::Copy(dst, src, len) => {
                    if let Some(_read) = copy_blocked(written, dst, src, len) {
                        if count {
                            LATE_STATS[15].fetch_add(1, Ordering::Relaxed);
                            #[cfg(feature = "diagnostics")]
                            if _read {
                                blame("a buffer copy's source", written, src, len);
                            } else {
                                blame("a buffer copy's destination", written, dst, len);
                            }
                        }
                        return Some(WHY_READ);
                    }
                }
                &Step::Fill(_, src, len, _) => {
                    if read_blocked(written, src, len) {
                        if count {
                            LATE_STATS[16].fetch_add(1, Ordering::Relaxed);
                            #[cfg(feature = "diagnostics")]
                            blame("a fill of upload memory", written, src, len);
                        }
                        return Some(WHY_READ);
                    }
                }
                Step::Texture(staging) => {
                    let (at, len) = staging.memory();
                    if touches(written, at, at + len) {
                        if count {
                            LATE_STATS[17].fetch_add(1, Ordering::Relaxed);
                            #[cfg(feature = "diagnostics")]
                            blame("a texture", written, at, len);
                        }
                        return Some(WHY_READ);
                    }
                }
                &Step::Plane((at, len), _) => {
                    if touches(written, at, at.saturating_add(len)) {
                        if count {
                            LATE_STATS[17].fetch_add(1, Ordering::Relaxed);
                            #[cfg(feature = "diagnostics")]
                            blame("a movie plane", written, at, len);
                        }
                        return Some(WHY_READ);
                    }
                }
                Step::Run(_) => return Some(WHY_RUN),
                Step::Placed(p) => match p.waits(written) {
                    place::Waits::No => {}
                    place::Waits::ForReaders => placed.push((p.dst, p.dst + p.len)),
                    place::Waits::Yes => {
                        if count {
                            LATE_STATS[15].fetch_add(1, Ordering::Relaxed);
                            #[cfg(feature = "diagnostics")]
                            blame("a buffer copy at its place", written, p.src, p.len);
                        }
                        return Some(WHY_READ);
                    }
                },
                Step::Refresh(..) | Step::GpuWrite(..) | Step::Host(..) => {}
            }
        }
    }
    (!placed.is_empty() && place::read_by(runs, placed)).then_some(WHY_READ)
}

/// Since the last frame line: submissions whose one asking was made beside
/// them (`crate::watch::ask_beside`), and (from bit 32 on) those for which
/// it was made again after flights landed.
static BESIDE_USED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// What a submission's one write-watch asking (`VICTORY_ASK_ONCE`) takes:
/// per copy that `runs` refresh, the span of its refreshed ranges.
fn asked_spans(runs: &[&HostList]) -> Vec<(usize, usize)> {
    let mut spans: ByCopy<(usize, usize)> = ByCopy::default();
    for list in runs {
        for step in &list.deferred().copies {
            if let Step::Refresh(shadow, address, len) = step
                && shadow.asked_ahead()
            {
                let span = spans.entry(std::sync::Arc::as_ptr(shadow) as usize).or_insert((*address, *address + *len));
                *span = (span.0.min(*address), span.1.max(*address + *len));
            }
        }
    }
    spans.into_values().collect()
}

/// With flights in the air, after the submission's write-watch asking:
/// whether `runs` refresh a range of a host copy that a flight's shaders
/// may write and that the title wrote since it was last copied. The
/// refresh leaves ranges shaders are writing alone (`Shadow::update`), so
/// the title's bytes there would reach the card a submission late.
fn stale_under_flights(runs: &[&HostList]) -> Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize)> {
    use std::sync::Arc;
    // Per copy, the span of what is refreshed (a flush brings that much
    // up to date at most).
    let mut spans: Vec<(Arc<crate::shadow::Shadow>, usize, usize)> = Vec::new();
    // Where each copy is in it, if shaders may be writing it (none begins to
    // while this runs): a frame has 20,000 refreshes of some 4,500 copies.
    let mut places: ByCopy<Option<usize>> = ByCopy::default();
    for list in runs {
        for step in &list.deferred().copies {
            if let Step::Refresh(shadow, address, len) = step {
                let place = places.entry(Arc::as_ptr(shadow) as usize).or_insert_with(|| {
                    shadow.writes_pending().then(|| {
                        spans.push((shadow.clone(), *address, *address + *len));
                        spans.len() - 1
                    })
                });
                if let Some(i) = *place {
                    let s = &mut spans[i];
                    (s.1, s.2) = (s.1.min(*address), s.2.max(*address + *len));
                }
            }
        }
    }
    if late_exact() {
        // The title's bytes are put in beside the flights' writes; a
        // settle is still due where that could not be done. At most this
        // many changed runs go up to copies in the card's memory, each a
        // copy of its own there. With [`card_steps`] the pages of the
        // title's ring of constants come here too, which were waited for
        // before: hundreds of short runs each, at about 1.5 us a run.
        let mut runs_left = if card_steps::stage() > 0 { 4096 } else { 512 };
        if settle_room() {
            runs_left = (runs_left * 8).min(1 << 16);
        }
        spans.retain(|(shadow, from, to)| shadow.merge_under_writes(*from, *to - *from, &mut runs_left));
        return spans;
    }
    spans.retain(|(shadow, from, to)| shadow.stale_under_writes(*from, *to - *from));
    spans
}

/// What flights in the air (and those being landed) may write, per host
/// copy they write it through ([`Line::by_copy`]): the copy's number
/// (`Shadow::id`; 0 for texels copied back into title memory, which no
/// copy holds), its title span (start, bytes) and the declared ranges, in
/// order and joined.
#[derive(Clone, Debug, PartialEq, Eq)]
struct CopyWrites {
    copy: u64,
    span: (u64, u64),
    ranges: Vec<(usize, usize)>,
}

/// `by` with what a flight declares: `back` per copy, `texture` the title
/// ranges its texels go back to.
fn add_copy_writes(by: &mut Vec<CopyWrites>, back: &[Declared], texture: &[(usize, usize)]) {
    let mut add = |copy: u64, span: (u64, u64), ranges: &mut dyn Iterator<Item = (usize, usize)>| {
        let at = match by.iter().position(|w| w.copy == copy) {
            Some(at) => at,
            None => {
                by.push(CopyWrites { copy, span, ranges: Vec::new() });
                by.len() - 1
            }
        };
        join_ranges(&mut by[at].ranges, ranges);
    };
    for (shadow, ranges) in back {
        add(shadow.id(), shadow.span(), &mut ranges.iter().copied());
    }
    if !texture.is_empty() {
        add(0, (0, 0), &mut texture.iter().copied());
    }
}

/// Of a refresh of the host copy `copy` over title memory `[from, to)`: the
/// bytes of it that a flight in the air writes through another host copy
/// (or as texels copied back), outside what it writes through `copy`
/// itself; and which of `by` write them.
///
/// The refresh copies title memory as it is now, before those flights
/// landed: the card reads the bytes they had before the flights ran
/// through this copy, until a refresh after the landing. What a flight
/// writes through `copy` itself the refresh leaves alone
/// (`Shadow::update`, [`stale_under_flights`]): not counted.
fn under_others(by: &[CopyWrites], copy: u64, from: usize, to: usize) -> (usize, Vec<usize>) {
    if from >= to {
        return (0, Vec::new());
    }
    let mut others: Vec<(usize, usize)> = Vec::new();
    let mut writers = Vec::new();
    for (i, w) in by.iter().enumerate() {
        if w.copy == copy || !touches(&w.ranges, from, to) {
            continue;
        }
        let at = w.ranges.partition_point(|r| r.1 <= from);
        let cut = w.ranges[at..].iter().take_while(|r| r.0 < to).map(|r| (r.0.max(from), r.1.min(to)));
        others.extend(cut);
        writers.push(i);
    }
    if others.is_empty() {
        return (0, writers);
    }
    let mut joined = Vec::new();
    join_ranges(&mut joined, others);
    let own: &[(usize, usize)] = by.iter().find(|w| w.copy == copy).map_or(&[][..], |w| w.ranges.as_slice());
    let mut bytes = 0;
    for (a, e) in joined {
        // Less what `copy`'s own declared ranges hold.
        let mut at = a;
        let first = own.partition_point(|r| r.1 <= a);
        for r in own[first..].iter().take_while(|r| r.0 < e) {
            if r.0 > at {
                bytes += r.0 - at;
            }
            at = at.max(r.1);
        }
        if at < e {
            bytes += e - at;
        }
    }
    if bytes == 0 {
        writers.clear();
    }
    (bytes, writers)
}

/// A refresh as [`refreshes_under_others`] looks at it: the copy's number,
/// its span (start, bytes), from, to.
type Refreshed = (u64, (u64, u64), usize, usize);

/// What [`refreshes_under_others`] found in a submission.
#[derive(Debug, Default, PartialEq, Eq)]
struct UnderOthers {
    /// Refreshes with bytes under other copies' writes in the air, and
    /// those bytes.
    refreshes: u64,
    bytes: u64,
    /// The bytes those refreshes span (most are views to the end of their
    /// buffer, `root_view`, so far wider than what is written under them).
    width: u64,
    /// Of them, those under texels copied back only (no host copy).
    textures: u64,
    /// The first of them: from, to.
    first: Option<(usize, usize)>,
    /// Per (refreshed copy, writing copy): their spans, refreshes, bytes.
    pairs: Vec<((u64, (u64, u64)), (u64, (u64, u64)), u64, u64)>,
}

/// Of `refreshes`, those over title bytes that flights in the air write
/// through another host copy ([`under_others`]); `written` is all the line
/// writes (in order, joined), for a quick no. With `first`, it stops at the
/// first one (for a wait: whether there is any).
fn refreshes_under_others(
    by: &[CopyWrites],
    written: &[(usize, usize)],
    refreshes: impl IntoIterator<Item = Refreshed>,
    first: bool,
) -> UnderOthers {
    let mut found = UnderOthers::default();
    if by.is_empty() {
        return found;
    }
    for (copy, span, from, to) in refreshes {
        if !touches(written, from, to) {
            continue;
        }
        let (bytes, writers) = under_others(by, copy, from, to);
        if bytes == 0 {
            continue;
        }
        found.refreshes += 1;
        found.bytes += bytes as u64;
        found.width += (to - from) as u64;
        found.first.get_or_insert((from, to));
        found.textures += u64::from(writers.iter().all(|&i| by[i].copy == 0));
        if first {
            return found;
        }
        for i in writers {
            let (writer, wspan) = (by[i].copy, by[i].span);
            match found.pairs.iter_mut().find(|p| p.0.0 == copy && p.1.0 == writer) {
                Some(p) => {
                    p.2 += 1;
                    p.3 += bytes as u64;
                }
                None => found.pairs.push(((copy, span), (writer, wspan), 1, bytes as u64)),
            }
        }
    }
    found
}

/// Whether none of `refreshes` is under other copies' writes in `by` (all
/// the line writes: `written`): the end of [`Host::wait_for_other_writers`].
fn writers_landed(by: &[CopyWrites], written: &[(usize, usize)], refreshes: &[Refreshed]) -> bool {
    refreshes_under_others(by, written, refreshes.iter().copied(), true).refreshes == 0
}

/// Whether a refresh of a host copy under another copy's writes in the air
/// gets the writer's bytes on the card instead of waiting for it
/// (`VICTORY_REFRESH_FROM_WRITERS=1`; off by default; read once). Unset,
/// everything is as before. Set, it goes ahead of
/// [`refresh_waits_writers`], whose wait stays for what cannot be done so
/// ([`NotOnCard`]).
///
/// What is done ([`card_refs`]): the refresh copies title memory as before
/// (the bytes from before the writers' flights ran), and a list of ours, in
/// a call of its own behind the copies in the card's memory being brought
/// up to date and ahead of the submission's lists, copies the writer's
/// declared bytes inside the refresh from the writer's host copy into the
/// refreshed one. Every flight that writes them is in an earlier call on
/// the queue, so they are done; with one writing copy per byte its buffer
/// holds what its landing will put into title memory: a write is declared
/// only after a refresh of the same range (`Shadow::gpu_writes`), the
/// landing puts back only what the shaders changed, and a writer the title
/// wrote since is refused ([`NotOnCard::TitleWrote`]).
pub(crate) fn refresh_from_writers_mode() -> u8 {
    crate::perf::refresh_from_writers_mode()
}

pub(crate) fn refresh_from_writers() -> bool {
    refresh_from_writers_mode() != 0
}

/// `VICTORY_REFRESH_FROM_WRITERS`'s value: `0` off, `1` PR #7, `2` fixed.
#[cfg(test)]
fn parse_refresh_from_writers(value: Option<&str>) -> u8 {
    match value.map(str::trim) {
        Some("1") => 1,
        Some("2") => 2,
        _ => 0,
    }
}

/// A copy on the card for [`refresh_from_writers`]: title bytes `[at, at +
/// len)`, from the buffer of the host copy numbered `writer` into the
/// refreshed copy's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CardRef {
    writer: u64,
    at: usize,
    len: usize,
}

/// Why a submission's refreshes under other copies' writes are not served on
/// the card ([`refresh_from_writers`]): it waits for the writers instead.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NotOnCard {
    /// Texels copied back: no host copy holds them before the landing.
    Texels,
    /// Two host copies declare the same bytes: the later one's buffer holds
    /// the earlier one's bytes only if its own refresh got them, which the
    /// line cannot tell.
    TwoCopies,
    /// The refreshed copy's own flights declare some of them too: which
    /// flight's bytes are last is not known here.
    OwnWrites,
    /// They lie outside the writing copy or the refreshed one.
    Outside,
    /// Shaders are declared to write the refreshed copy: what it is compared
    /// with after them would take the writer's bytes for its shaders'.
    RefreshedWritten,
    /// The writing copy is not found (let go meanwhile).
    NoWriter,
    /// The writing copy is in place, or its buffer is one the copies write.
    SameBuffer,
    /// The title wrote the writer's bytes since its copy took them (or
    /// there is no one asking of the write watch to tell).
    TitleWrote,
    /// No list of ours to do it.
    NoList,
    /// Views picked from the heap are declared or looked at
    /// (`VICTORY_PICKED_WRITES`): which copies, only known after the
    /// refreshes; their compare would take the copied bytes for shaders'.
    Picked,
    /// Flights were landed or settled after the plan was made, twice: what
    /// it was made against is not what is in the air.
    LineMoved,
}

impl NotOnCard {
    const ALL: [NotOnCard; 11] = [
        NotOnCard::Texels,
        NotOnCard::TwoCopies,
        NotOnCard::OwnWrites,
        NotOnCard::Outside,
        NotOnCard::RefreshedWritten,
        NotOnCard::NoWriter,
        NotOnCard::SameBuffer,
        NotOnCard::TitleWrote,
        NotOnCard::NoList,
        NotOnCard::Picked,
        NotOnCard::LineMoved,
    ];

    fn says(self) -> &'static str {
        match self {
            NotOnCard::Texels => "texels copied back",
            NotOnCard::TwoCopies => "two copies write the same bytes",
            NotOnCard::OwnWrites => "the refreshed copy's own flights write them",
            NotOnCard::Outside => "outside the writing copy",
            NotOnCard::RefreshedWritten => "shaders write the refreshed copy",
            NotOnCard::NoWriter => "no writing copy",
            NotOnCard::SameBuffer => "in place or the same buffer",
            NotOnCard::TitleWrote => "the title wrote the writer's bytes",
            NotOnCard::NoList => "no list",
            NotOnCard::Picked => "views picked from the heap",
            NotOnCard::LineMoved => "flights landed after the plan, again",
        }
    }
}

/// Of a refresh of the host copy `copy` (its title span `span`) over
/// `[from, to)`: the copies on the card that give it the bytes flights in
/// the air write through other host copies (`by`, [`Line::by_copy`]), by
/// address, each cut to the refresh, to the refreshed copy and to the
/// writer's declared ranges; or why that cannot be done. Nothing if no
/// other copy's flight writes any of it.
fn card_refs(by: &[CopyWrites], copy: u64, span: (u64, u64), from: usize, to: usize) -> Result<Vec<CardRef>, NotOnCard> {
    let (from, to) = (from.max(span.0 as usize), to.min((span.0 + span.1) as usize));
    if from >= to {
        return Ok(Vec::new());
    }
    // (from, to, writer, writer's span)
    let mut pieces: Vec<(usize, usize, u64, (u64, u64))> = Vec::new();
    for w in by.iter().filter(|w| w.copy != copy) {
        let at = w.ranges.partition_point(|r| r.1 <= from);
        for r in w.ranges[at..].iter().take_while(|r| r.0 < to) {
            let (a, e) = (r.0.max(from), r.1.min(to));
            if a >= e {
                continue;
            }
            if w.copy == 0 {
                return Err(NotOnCard::Texels);
            }
            pieces.push((a, e, w.copy, w.span));
        }
    }
    pieces.sort_unstable();
    let own: &[(usize, usize)] = by.iter().find(|w| w.copy == copy).map_or(&[][..], |w| w.ranges.as_slice());
    let mut out = Vec::with_capacity(pieces.len());
    // A copy's ranges are joined: a piece that begins before the end of one
    // ahead of it is another copy's.
    let mut end = 0;
    for (a, e, writer, (start, len)) in pieces {
        if a < end {
            return Err(NotOnCard::TwoCopies);
        }
        end = e;
        if touches(own, a, e) {
            return Err(NotOnCard::OwnWrites);
        }
        if (a as u64) < start || e as u64 > start + len {
            return Err(NotOnCard::Outside);
        }
        out.push(CardRef { writer, at: a, len: e - a });
    }
    Ok(out)
}

/// What a submission behind flights does about refreshes under other
/// copies' writes: nothing, the wait ([`refresh_waits_writers`]; with the
/// reason the card could not, if it was asked), or the copies `P` on the
/// card ([`refresh_from_writers`]). `found`: there are such refreshes;
/// `plan` is called only with `from_writers`.
#[derive(Debug, PartialEq, Eq)]
enum UnderOthersDo<P> {
    Nothing,
    Wait(Option<NotOnCard>),
    Card(P),
}

fn under_others_do<P>(
    found: bool,
    waits: bool,
    from_writers: bool,
    plan: impl FnOnce() -> Result<P, NotOnCard>,
) -> UnderOthersDo<P> {
    if !found {
        return UnderOthersDo::Nothing;
    }
    if from_writers {
        return match plan() {
            Ok(p) => UnderOthersDo::Card(p),
            Err(why) => UnderOthersDo::Wait(Some(why)),
        };
    }
    if waits { UnderOthersDo::Wait(None) } else { UnderOthersDo::Nothing }
}

/// A copy on the card planned for a submission ([`refresh_from_writers`]):
/// the refreshed copy, the writing one, the title address, the bytes.
type FromWriter = (std::sync::Arc<crate::shadow::Shadow>, std::sync::Arc<crate::shadow::Shadow>, usize, usize);

/// What [`Host::plan_from_writers`] gives a submission: the copies, the list
/// of ours that does them, the refreshes they serve, and [`line_moves`] when
/// the line was looked at.
type FromWriters = (Vec<FromWriter>, Prelude, u64, u64);

/// Times flights were taken out of the line, to be landed or settled, and
/// times its writes were rebuilt after a landing (`Line::by_copy`): changed
/// under the line's lock at those three places. What it is for: a plan of
/// [`refresh_from_writers`] made before such a move is made again from the
/// line as it is ([`plan_holds`]). What it is not: a guarantee about a
/// writer's copy. Between the take and the rebuild the relay merges into
/// title memory and empties `pending` without the line's lock, so a plan
/// made in that window sees no move; that the plan is still right rests on
/// the title-wrote test (`Shadow::title_wrote_in`), which asks the journal
/// and the bytes, never `pending`. (Not bumped at `copy_back_done` too: it
/// runs per copy on the landing threads, after the merge it would have to
/// stand for, so it would add nothing the test does not already cover.)
static LINE_MOVES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn line_moves() -> u64 {
    LINE_MOVES.load(Ordering::Acquire)
}

fn line_moved() {
    LINE_MOVES.fetch_add(1, Ordering::AcqRel);
}

/// With [`refresh_from_writers`]: the host fence's completed value as the
/// submission being prepared saw it before its refreshes (one look a
/// submission; older is only more careful).
static FENCE_SEEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// With [`refresh_from_writers`] (or the count, [`under_others_counted`]):
/// the lowest number of the flights taken out
/// of the line to be landed (or settled) and not yet let go of; `u64::MAX`
/// when none is. Changed under the line's lock.
static LANDING_FLOOR: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(u64::MAX);

/// Flights `items` taken out of the line: the floor of those being landed.
fn landing_from(items: &[Late]) {
    if let Some(oldest) = items.iter().filter_map(|l| if let Late::Run(f) = l { Some(f.number) } else { None }).min() {
        LANDING_FLOOR.fetch_min(oldest, Ordering::AcqRel);
    }
}

/// The flights taken out are let go of: nothing is being landed.
fn landing_done() {
    LANDING_FLOOR.store(u64::MAX, Ordering::Release);
}

/// Why a refresh of a copy in the PC's memory leaves alone bytes the card
/// copied in for submission `number`, done at fence value `done`
/// (`Shadow::card_ahead`), if it does: 0 the copy may not have run or that
/// submission's draws may still read them (`completed` below `done`), 1 a
/// flight from before `number` that writes them through another copy is in
/// the air or being landed (`older`, asked only if needed).
fn held_by(done: u64, completed: u64, older: impl FnOnce() -> bool) -> Option<u8> {
    if completed < done {
        Some(0)
    } else if older() {
        Some(1)
    } else {
        None
    }
}

/// Whether one of `flights` (number, copy, its declared ranges in order and
/// joined) from before `number` writes `[from, to)` through a copy other
/// than `me`, or a flight from before it is being landed (`floor`,
/// [`LANDING_FLOOR`]). Flights of `number` and later, and declarations of
/// the submission being prepared (not in the line yet), do not count.
fn older_writes(flights: &[(u64, u64, Vec<(usize, usize)>)], floor: u64, number: u64, from: usize, to: usize, me: u64) -> bool {
    floor < number || flights.iter().any(|(n, copy, ranges)| *n < number && *copy != me && touches(ranges, from, to))
}

/// Tests that set the fence as seen take this first (they run on several
/// threads).
#[cfg(test)]
pub(crate) fn fence_test_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
pub(crate) fn landing_floor_for_tests(value: u64) {
    LANDING_FLOOR.store(value, Ordering::Release);
}

/// Tests: the fence as a submission saw it, first and before its refreshes.
#[cfg(test)]
pub(crate) fn fence_seen_for_tests(value: u64) {
    FENCE_FIRST.store(value, Ordering::Release);
    FENCE_SEEN.store(value, Ordering::Release);
}

/// The fence's completed value at the submission's first look (with the
/// switch on), before any wait of its own: for the count of marks the look
/// just before the refreshes ([`FENCE_SEEN`]) released.
static FENCE_FIRST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Since the frame line: looks at the fence before a submission's refreshes,
/// of them those that found it moved since the first look, and marks it
/// released that the first look would have held.
static FENCE_LOOKS: [std::sync::atomic::AtomicU64; 3] = [const { std::sync::atomic::AtomicU64::new(0) }; 3];

/// What flights in the line write, per flight and copy (number, copy,
/// declared ranges joined), as the submission `.0` first looked: one look
/// a submission, not one a mark (flights only leave the line meanwhile:
/// older answers hold longer, never shorter; the floor is read live).
#[allow(clippy::type_complexity)]
static HELD_LINE: Mutex<(u64, Vec<(u64, u64, Vec<(usize, usize)>)>)> = Mutex::new((u64::MAX, Vec::new()));

/// Ranges planned for card-to-card copy in the current submission (`mode 2`)
/// before [`Host::send_from_writers`] submits and records `AHEAD`: held on
/// `self.card.is_none()` windows during CPU `Shadow::update` so CPU `memcpy`
/// does not overwrite slots before card copy + fence tracking take over.
static PLANNED_AHEAD: Mutex<Vec<(u64, usize, usize)>> = Mutex::new(Vec::new());
static PLANNED_AHEAD_ANY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Overlapping `[from, to)` slices of `copy` planned in [`PLANNED_AHEAD`].
pub(crate) fn planned_from_writers_in(copy: u64, from: usize, to: usize) -> Vec<(usize, usize)> {
    if !PLANNED_AHEAD_ANY.load(Ordering::Relaxed) {
        return Vec::new();
    }
    PLANNED_AHEAD
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .filter(|&&(id, a, e)| id == copy && a < to && from < e)
        .map(|&(_, a, e)| (a.max(from), e.min(to)))
        .collect()
}

struct PlannedAheadGuard(bool);

impl PlannedAheadGuard {
    fn new(enabled: bool, planned: &[FromWriter]) -> Self {
        if !enabled || planned.is_empty() {
            return Self(false);
        }
        let mut guard = PLANNED_AHEAD.lock().unwrap_or_else(|e| e.into_inner());
        guard.clear();
        guard.extend(planned.iter().map(|(to, _, at, len)| (to.id(), *at, *at + *len)));
        PLANNED_AHEAD_ANY.store(true, Ordering::Release);
        Self(true)
    }

    fn clear(&mut self) {
        if self.0 {
            PLANNED_AHEAD.lock().unwrap_or_else(|e| e.into_inner()).clear();
            PLANNED_AHEAD_ANY.store(false, Ordering::Release);
            self.0 = false;
        }
    }
}

impl Drop for PlannedAheadGuard {
    fn drop(&mut self) {
        self.clear();
    }
}

/// [`held_by`] for `Shadow::held_in` in submission `now`: the fence as the
/// submission saw it just before its refreshes ([`FENCE_SEEN`]) and the line
/// as it first looked ([`HELD_LINE`]).
pub(crate) fn from_writers_held(done: u64, number: u64, from: usize, to: usize, me: u64, now: u64) -> Option<u8> {
    let seen = FENCE_SEEN.load(Ordering::Acquire);
    held_by(done, seen, || {
        let mut cache = HELD_LINE.lock().unwrap_or_else(|e| e.into_inner());
        let floor = line_then_floor(
            &mut cache,
            now,
            || {
                let line = line();
                let mut flights = Vec::new();
                for f in line.line.iter().filter_map(|l| if let Late::Run(f) = l { Some(f) } else { None }) {
                    for (shadow, ranges) in &f.back {
                        let mut joined = Vec::new();
                        join_ranges(&mut joined, ranges.iter().copied());
                        flights.push((f.number, shadow.id(), joined));
                    }
                }
                // Under the line's guard: a flight taken out of the line
                // before this look is in the floor.
                (flights, LANDING_FLOOR.load(Ordering::Acquire))
            },
            || LANDING_FLOOR.load(Ordering::Acquire),
        );
        older_writes(&cache.1, floor, number, from, to, me)
    })
}

/// `stretch_route` A': what flights in the line (with their numbers) and
/// those being landed ([`crate::stretchroute::BEING_LANDED`]) declare they
/// write through a host copy other than `me` (0: texels copied back) in
/// `[from, to)`. Copies whose span lies outside are passed over unread.
pub(crate) fn stretch_writers(me: u64, from: usize, to: usize) -> Vec<crate::stretchroute::Writer> {
    use crate::stretchroute::{BEING_LANDED, Writer};
    let cut = |ranges: &mut dyn Iterator<Item = (usize, usize)>| -> Vec<(usize, usize)> {
        ranges.filter(|r| r.0 < to && from < r.1).map(|r| (r.0.max(from), r.1.min(to))).collect()
    };
    let line = line();
    let mut out = Vec::new();
    for f in line.line.iter().filter_map(|l| if let Late::Run(f) = l { Some(f) } else { None }) {
        for (shadow, ranges) in &f.back {
            let (start, len) = shadow.span();
            if shadow.id() == me || start as usize >= to || ((start + len) as usize) <= from {
                continue;
            }
            let ranges = cut(&mut ranges.iter().copied());
            if !ranges.is_empty() {
                out.push(Writer::new(shadow.id(), f.number, ranges));
            }
        }
        if me != 0 {
            let ranges = cut(&mut f.texture_back_ranges.iter().copied());
            if !ranges.is_empty() {
                out.push(Writer::new(0, f.number, ranges));
            }
        }
    }
    for w in &line.landing {
        if w.copy_id() == me {
            continue;
        }
        let ranges = cut(&mut std::iter::once(w.span()));
        if !ranges.is_empty() {
            out.push(Writer::new(w.copy_id(), BEING_LANDED, ranges));
        }
    }
    out
}

/// The line, then the floor ([`LANDING_FLOOR`]), never the other way: a
/// flight taken out of the line between a floor read first and the line's
/// look would be in neither. On a miss of `cache` (another submission than
/// `now`) `build` looks at the line and reads the floor under the same
/// guard; on a hit the floor is read after (a flight that left the line
/// since the look is still in the cache, or in the floor until its merge
/// is done).
#[allow(clippy::type_complexity)]
fn line_then_floor(
    cache: &mut (u64, Vec<(u64, u64, Vec<(usize, usize)>)>),
    now: u64,
    build: impl FnOnce() -> (Vec<(u64, u64, Vec<(usize, usize)>)>, u64),
    floor: impl FnOnce() -> u64,
) -> u64 {
    if cache.0 != now {
        let (flights, floor) = build();
        *cache = (now, flights);
        return floor;
    }
    floor()
}

/// A window's mark (copy done at fence value `done`) taken whole by a
/// refresh: counted if only the look before the refreshes let it go
/// ([`FENCE_FIRST`] would have held it).
pub(crate) fn fence_let_go(done: u64) {
    if refresh_from_writers() && done > FENCE_FIRST.load(Ordering::Acquire) {
        FENCE_LOOKS[2].fetch_add(1, Ordering::Relaxed);
    }
}

/// Just before a submission's refreshes (with the switch on): the fence
/// looked at again, after whatever the submission waited for.
fn fence_before_refreshes(completed: u64) {
    FENCE_SEEN.store(completed, Ordering::Release);
    FENCE_LOOKS[0].fetch_add(1, Ordering::Relaxed);
    if completed != FENCE_FIRST.load(Ordering::Acquire) {
        FENCE_LOOKS[1].fetch_add(1, Ordering::Relaxed);
    }
}

/// Whether a plan of [`refresh_from_writers`] made at `made` ([`line_moves`])
/// may be sent. `stale` asks whether the title wrote a writer's bytes since
/// its copy took them (`Shadow::title_wrote_in`); it is asked first, then
/// `now`: if flights were taken out of the line or its writes rebuilt since
/// the plan, the plan is made again from the line as it is (a writer may
/// have landed: then nothing is under it any more). The move only asks for
/// a new plan; the stale test is what keeps a writer's older bytes off newer
/// title bytes, with or without a move.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PlanHolds {
    Holds,
    /// The title wrote a writer's bytes: wait.
    Stale,
    /// The line moved: decide again.
    Moved,
}

fn plan_holds(made: u64, now: impl FnOnce() -> u64, stale: impl FnOnce() -> bool) -> PlanHolds {
    let stale = stale();
    if now() != made {
        return PlanHolds::Moved;
    }
    if stale { PlanHolds::Stale } else { PlanHolds::Holds }
}

/// What [`Host::from_writers_checked`] does with a plan by what
/// [`plan_holds`] said, `again` if it was made again already: sends it, waits
/// for the writers (why), or makes it again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AfterCheck {
    Send,
    Wait(NotOnCard),
    Again,
}

fn after_check(holds: PlanHolds, again: bool) -> AfterCheck {
    match holds {
        PlanHolds::Holds => AfterCheck::Send,
        PlanHolds::Stale => AfterCheck::Wait(NotOnCard::TitleWrote),
        PlanHolds::Moved if again => AfterCheck::Wait(NotOnCard::LineMoved),
        PlanHolds::Moved => AfterCheck::Again,
    }
}

/// How [`Host::from_writers_checked`] ended: the plan to send, nothing
/// (made again, nothing under others any more), or the wait and why.
#[derive(Debug, PartialEq, Eq)]
enum Checked<P> {
    Send(P),
    Nothing,
    Wait(NotOnCard),
}

/// [`Host::from_writers_checked`] without the host: `holds` says what
/// [`plan_holds`] says of a plan, `again` makes one from the line as it is,
/// `unused` takes one that is not sent; `replanned` counts each new plan.
fn checked_flow<P>(
    plan: P,
    mut holds: impl FnMut(&P) -> PlanHolds,
    mut again: impl FnMut() -> Result<Option<P>, NotOnCard>,
    mut unused: impl FnMut(P),
    mut replanned: impl FnMut(),
) -> Checked<P> {
    let mut plan = plan;
    for made_again in [false, true] {
        match after_check(holds(&plan), made_again) {
            AfterCheck::Send => return Checked::Send(plan),
            AfterCheck::Wait(why) => {
                unused(plan);
                return Checked::Wait(why);
            }
            AfterCheck::Again => {
                unused(plan);
                replanned();
                match again() {
                    Ok(Some(next)) => plan = next,
                    Ok(None) => return Checked::Nothing,
                    Err(why) => return Checked::Wait(why),
                }
            }
        }
    }
    unreachable!("the second round sends or waits")
}

/// Why a refreshed copy cannot be given the writers' bytes on the card, if
/// it cannot: views picked from the heap on (`picked`), or shaders declared
/// to write it. A copy in the PC's memory (the game's windows outside
/// buffers) is served: its next refreshes leave the copied bytes alone while
/// the writer's flights declare them (`Shadow::card_ahead`).
fn refreshed_refused(picked: bool, written: bool) -> Option<NotOnCard> {
    if picked {
        Some(NotOnCard::Picked)
    } else if written {
        Some(NotOnCard::RefreshedWritten)
    } else {
        None
    }
}

/// Of pooled lists (`done`: the fence value after which each is free), the
/// copies held by those the card is done with (`completed`) let go.
fn release_done<P, T>(entries: &mut [(u64, P, Vec<T>)], completed: u64) {
    for entry in entries.iter_mut().filter(|e| e.0 <= completed) {
        entry.2.clear();
    }
}

/// A plan that is not sent: its list goes back to the pool, free at once.
fn from_writers_unused((_, list, _, _): FromWriters) {
    FROM_WRITERS_LISTS.lock().unwrap_or_else(|e| e.into_inner()).push((0, list, Vec::new()));
}

/// Since the last frame line ([`log_from_writers`]): refreshes served on
/// the card, bytes copied, copies recorded, submissions served; then
/// submissions that waited instead, by [`NotOnCard::ALL`]; then plans made
/// again because flights left the line after them, and of those the ones
/// that found nothing under others any more.
static FROM_WRITERS: [std::sync::atomic::AtomicU64; 6 + NotOnCard::ALL.len()] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 6 + NotOnCard::ALL.len()];

/// Since the last frame line: writer pieces the title-wrote test found
/// untouched by the journal, written in their page but not in their bytes,
/// written in their bytes, not to be told; and the bytes compared.
static TITLE_WROTE: [std::sync::atomic::AtomicU64; 5] = [const { std::sync::atomic::AtomicU64::new(0) }; 5];

fn from_writers_refused(why: NotOnCard) {
    let i = NotOnCard::ALL.iter().position(|&w| w == why).unwrap_or(0);
    FROM_WRITERS[4 + i].fetch_add(1, Ordering::Relaxed);
}

/// The lists of [`refresh_from_writers`] on the card, each with the value
/// of the host fence after which it is done and the copies it names.
#[allow(clippy::type_complexity)]
static FROM_WRITERS_LISTS: Mutex<Vec<(u64, Prelude, Vec<std::sync::Arc<crate::shadow::Shadow>>)>> = Mutex::new(Vec::new());

/// What one flight writes per host copy ([`CopyWrites`]), as
/// [`add_copy_writes`] adds it to the line's.
fn flight_writes(back: &[Declared], texture: &[(usize, usize)]) -> Vec<CopyWrites> {
    let mut by = Vec::new();
    add_copy_writes(&mut by, back, texture);
    by
}

/// `by` with what one more flight writes (`flight`, [`flight_writes`]),
/// joined per copy as the line keeps it ([`Line::by_copy`]).
fn add_flight_writes(by: &mut Vec<CopyWrites>, flight: &[CopyWrites]) {
    for w in flight {
        match by.iter_mut().find(|b| b.copy == w.copy) {
            Some(b) => join_ranges(&mut b.ranges, w.ranges.iter().copied()),
            None => by.push(w.clone()),
        }
    }
}

/// Diagnostics, same output: of `flights` (what each flight in the line
/// writes, in the order sent, [`flight_writes`]), how many from the front
/// have to land before [`writers_landed`] says so of `refreshes`: the
/// place of the last flight a [`Host::wait_for_other_writers`] waits for.
/// The relay lands flights in that order and rebuilds [`Line::by_copy`]
/// from those left after each landing, so the wait ends as soon as these
/// have landed (or later, when one landing takes several). 0: none of
/// them (only what is being landed, if anything). A settle lands all.
fn flights_to_land(flights: &[Vec<CopyWrites>], refreshes: &[Refreshed]) -> usize {
    // Only refreshes that touch what some flight writes can wait (a frame
    // has thousands of refreshes, a line hundreds of flights).
    let mut all = Vec::new();
    join_ranges(&mut all, flights.iter().flatten().flat_map(|w| w.ranges.iter().copied()));
    let refreshes: Vec<Refreshed> = refreshes.iter().copied().filter(|r| touches(&all, r.2, r.3)).collect();
    if refreshes.is_empty() {
        return 0;
    }
    // From the back: what the flights from `j` on write, for every `j`.
    let (mut by, mut written) = (Vec::new(), Vec::new());
    let mut needed = flights.len();
    for j in (0..flights.len()).rev() {
        add_flight_writes(&mut by, &flights[j]);
        join_ranges(&mut written, flights[j].iter().flat_map(|w| w.ranges.iter().copied()));
        if writers_landed(&by, &written, &refreshes) {
            needed = j;
        }
    }
    needed
}

/// The refreshes of `runs` as [`refreshes_under_others`] takes them; copies
/// in place left out (nothing is copied for them: the card reads title
/// memory when it runs). One list's lock at a time.
fn refreshes_of(runs: &[&HostList]) -> Vec<Refreshed> {
    let mut out = Vec::new();
    for list in runs {
        for step in &list.deferred().copies {
            if let Step::Refresh(shadow, at, len) = step
                && !shadow.in_place()
            {
                out.push((shadow.id(), shadow.span(), *at, *at + *len));
            }
        }
    }
    out
}

/// Refreshes planned for `runs`/`parts`: in mode `2` with [`refresh_front`],
/// includes the coalesced [`front_spans`] bounding boxes (so gaps between two
/// refreshes on one copy are checked against writers) plus any trailing raw
/// [`Step::Refresh`] outside them; otherwise raw non-in-place refreshes.
fn effective_refreshes_with(
    runs: &[&HostList],
    parts: &[usize],
    mode: u8,
    front: bool,
) -> Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize)> {
    let mut out = if mode == 2 && front {
        let mut spans = collect_front_spans(runs, parts, |_| {});
        spans.retain(|(shadow, _, _)| !shadow.in_place());
        spans
    } else {
        Vec::new()
    };
    for list in runs {
        for step in &list.deferred().copies {
            if let Step::Refresh(shadow, at, len) = step
                && !shadow.in_place()
            {
                let end = *at + *len;
                let id = shadow.id();
                if mode == 2 && front && out.iter().any(|(s, a, e)| s.id() == id && *a <= *at && end <= *e) {
                    continue;
                }
                out.push((shadow.clone(), *at, end));
            }
        }
    }
    out
}

fn refreshes_for_submit(runs: &[&HostList], parts: &[usize]) -> Vec<Refreshed> {
    let mode = refresh_from_writers_mode();
    if mode == 2 && refresh_front() {
        effective_refreshes_with(runs, parts, mode, true)
            .into_iter()
            .map(|(shadow, from, to)| (shadow.id(), shadow.span(), from, to))
            .collect()
    } else {
        refreshes_of(runs)
    }
}

/// Whether a submission that refreshes a host copy over title bytes that a
/// flight in the air writes through another host copy waits until the
/// flights that write them have landed (`VICTORY_REFRESH_WAITS_WRITERS=1`;
/// off by default; live in the mod menu: [`set_refresh_waits_writers`]).
///
/// Every other read of title memory that flights may write waits exactly
/// for them ([`late_blocked`]: buffer copies, fills, textures; a copy's own
/// declared ranges, [`stale_under_flights`]; values, [`late_met`]), but a
/// refresh of another host copy of the same bytes did not: the title's
/// 174 MB heap has a copy of its own, declared written whole by the
/// skinning passes, and the buffers inside it copies of theirs. Such a
/// refresh gave the card the bytes from before those flights ran, until a
/// refresh after they landed; how long, only the cap on lists in the air
/// ([`late_most`]) bounded. With the switch the refresh reads what a settle
/// first would give it (title memory with those flights landed), so it is
/// at least as fresh as under any cap, and the cap no longer bounds it.
/// Counted with the waits for title memory read; the count of such
/// refreshes, with and without the switch, has a frame line of its own
/// ([`log_under_others`]).
pub(crate) fn refresh_waits_writers() -> bool {
    match REFRESH_WAITS.load(Ordering::Relaxed) {
        0 => {
            let on = parse_refresh_waits(std::env::var("VICTORY_REFRESH_WAITS_WRITERS").ok().as_deref());
            // A value the menu set meanwhile is kept.
            let _ = REFRESH_WAITS.compare_exchange(0, 1 + u8::from(on), Ordering::Relaxed, Ordering::Relaxed);
            REFRESH_WAITS.load(Ordering::Relaxed) == 2
        }
        v => v == 2,
    }
}

/// [`refresh_waits_writers`]: 0 not read yet, 1 off, 2 on.
static REFRESH_WAITS: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// `VICTORY_REFRESH_WAITS_WRITERS`'s value as [`refresh_waits_writers`]
/// takes it: on only for `1`.
pub(crate) fn parse_refresh_waits(value: Option<&str>) -> bool {
    value.is_some_and(|v| v.trim() == "1")
}

/// Changes [`refresh_waits_writers`] while the title runs (the mod menu).
/// Safe at any moment: each submission looks once, before its write-watch
/// asking; on, it waits for flights that have been sent (never for one not
/// sent yet); off, it goes on as before.
pub(crate) fn set_refresh_waits_writers(on: bool) {
    REFRESH_WAITS.store(1 + u8::from(on), Ordering::Relaxed);
}

/// Whether every submission behind flights is looked at for refreshes
/// under other copies' writes in the air with [`refresh_waits_writers`]
/// off: the frame line's count of them ([`count_under_others`],
/// `VICTORY_UNDER_OTHERS_COUNT=1`; off by default). Same output either
/// way: the count decides nothing while the wait is off. Off, a submission
/// spends no time on it (the frame line's "the heaps' records and what is
/// swept": 0.5-0.9 ms a frame before the count came in mod4, 1.9-2.8 with
/// it, at the spawn by day): the line's ranges were copied out under its
/// lock and every refresh of the submission's lists looked up, each time.
/// With the wait on, the submissions are looked at as before, and counted.
fn under_others_counted() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| parse_under_others_count(std::env::var("VICTORY_UNDER_OTHERS_COUNT").ok().as_deref()))
}

/// `VICTORY_UNDER_OTHERS_COUNT`'s value as [`under_others_counted`] takes
/// it: on only for `1`.
fn parse_under_others_count(value: Option<&str>) -> bool {
    value.is_some_and(|v| v.trim() == "1")
}

/// Whether a submission behind flights looks for refreshes under other
/// copies' writes ([`count_under_others`]): when they are waited for
/// (`waits`, [`refresh_waits_writers`]) or counted for the frame line
/// (`counted`, [`under_others_counted`]). Otherwise nothing it found would
/// change what is done.
fn looks_under_others(waits: bool, counted: bool) -> bool {
    waits || counted
}

/// Since the last frame line ([`log_under_others`]): submissions behind
/// flights looked at; of them with a refresh under other copies' writes;
/// such refreshes; their bytes; of them under texels copied back only;
/// waits for them ([`refresh_waits_writers`]); microseconds waited; over
/// the waits: flights in the line as each began, of them those it needed
/// landed ([`flights_to_land`]), those landed while it waited, those
/// still in the air as it ended; waits that needed none of the line (only
/// a landing in hand); the bytes the refreshes under others span.
static UNDER_OTHERS: [std::sync::atomic::AtomicU64; 13] = [const { std::sync::atomic::AtomicU64::new(0) }; 13];

/// Since the last frame line: per (refreshed copy, writing copy) and their
/// spans, refreshes and bytes.
#[allow(clippy::type_complexity)]
static UNDER_PAIRS: Mutex<Vec<((u64, (u64, u64)), (u64, (u64, u64)), u64, u64)>> = Mutex::new(Vec::new());

/// Diagnostics (`VICTORY_UNDER_OTHERS_COUNT=1`, same output): pieces of
/// refreshes under other copies' writes that a submission sent from title
/// memory as it was (neither waited for nor copied on the card).
///
/// Each piece is hashed as sent, and again in two steps: (1) once the flight
/// that wrote it through its copy and was newest at the decision is no
/// longer in the line nor being landed: a different hash is what that
/// landing (or a title write meanwhile) changed, the bytes the card was
/// given early; (2) once no flight writes it through that copy any more: a
/// different hash from (1) is what later flights of the writer changed.
/// Title writes cannot be told from landings here: the write watch sees the
/// landing's own writes into title memory as writes. Bounded; what does
/// not fit is counted.
#[derive(Clone, Copy, Debug)]
struct SentPiece {
    writer: u64,
    at: usize,
    len: usize,
    sent: u64,
    /// The newest flight writing it through `writer` at the decision.
    first: u64,
    /// The hash after that flight's landing.
    after_first: Option<u64>,
    /// `sent` was taken: just before the submission's refreshes, after its
    /// waits and settles ([`hash_sent_under`]).
    hashed: bool,
    /// [`line_moves`] at the decision.
    moves: u64,
}

static SENT_UNDER: Mutex<Vec<SentPiece>> = Mutex::new(Vec::new());

/// Since the last frame line: pieces noted; changed in the end and their
/// bytes, the same in the end; not noted (no room); not readable; at the
/// first landing changed, the same; by later flights changed, the same;
/// noted before flights were landed or settled ahead of the send.
static SENT_UNDER_N: [std::sync::atomic::AtomicU64; 11] = [const { std::sync::atomic::AtomicU64::new(0) }; 11];

/// The most pieces [`SENT_UNDER`] holds.
const SENT_UNDER_MOST: usize = 4096;

/// What flights in the line write, for [`SENT_UNDER`]: per flight, its
/// number, and per copy the declared ranges.
type LineWrites = Vec<(u64, Vec<(u64, Vec<(usize, usize)>)>)>;

fn line_writes(line: &Line) -> LineWrites {
    line.line
        .iter()
        .filter_map(|l| if let Late::Run(f) = l { Some(f) } else { None })
        .map(|f| {
            let copies = f
                .back
                .iter()
                .map(|(s, r)| {
                    let mut joined = Vec::new();
                    join_ranges(&mut joined, r.iter().copied());
                    (s.id(), joined)
                })
                .collect();
            (f.number, copies)
        })
        .collect()
}

/// The newest of `flights` writing `[at, at + len)` through `writer`.
fn newest_writer(flights: &LineWrites, writer: u64, at: usize, len: usize) -> Option<u64> {
    flights.iter().filter(|(_, c)| c.iter().any(|(id, r)| *id == writer && touches(r, at, at + len))).map(|f| f.0).max()
}

/// A hash of title memory `[at, at + len)`, if it can be read.
fn title_hash(at: usize, len: usize) -> Option<u64> {
    let mut bytes = vec![0u8; len];
    read_into(at as *const u8, &mut bytes).then(|| bytes.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, &b| (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3)))
}

/// [`SENT_UNDER`]: the pieces of `refreshes` under other copies' writes in
/// `by` ([`card_refs`]; those it refuses left out) as sent now.
fn note_sent_under(by: &[CopyWrites], flights: &LineWrites, refreshes: &[Refreshed]) {
    let mut table = SENT_UNDER.lock().unwrap_or_else(|e| e.into_inner());
    for &(copy, span, from, to) in refreshes {
        for r in card_refs(by, copy, span, from, to).unwrap_or_default() {
            if table.len() >= SENT_UNDER_MOST {
                SENT_UNDER_N[4].fetch_add(1, Ordering::Relaxed);
                continue;
            }
            // (Being landed only: its first landing is under way.)
            let first = newest_writer(flights, r.writer, r.at, r.len).unwrap_or(0);
            let moves = line_moves();
            table.push(SentPiece { writer: r.writer, at: r.at, len: r.len, sent: 0, first, after_first: None, hashed: false, moves });
            SENT_UNDER_N[0].fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// Just before a submission's refreshes: [`SENT_UNDER`]'s pieces noted for
/// it hashed as they are sent, after whatever the submission waited for or
/// settled (those whose line moved since the decision are counted: a
/// settle there lands flights before the bytes go out).
fn hash_sent_under() {
    let mut table = SENT_UNDER.lock().unwrap_or_else(|e| e.into_inner());
    let moves = line_moves();
    table.retain_mut(|p| {
        if p.hashed {
            return true;
        }
        if p.moves != moves {
            SENT_UNDER_N[10].fetch_add(1, Ordering::Relaxed);
        }
        match title_hash(p.at, p.len) {
            Some(sent) => {
                (p.sent, p.hashed) = (sent, true);
                true
            }
            None => {
                SENT_UNDER_N[5].fetch_add(1, Ordering::Relaxed);
                false
            }
        }
    });
}

/// [`SENT_UNDER`]'s pieces hashed again where their step is due: `flights`
/// in the line now, `floor` the oldest being landed ([`LANDING_FLOOR`];
/// `u64::MAX` none), `by` what is written in the air per copy.
fn check_sent_under(by: &[CopyWrites], flights: &LineWrites, floor: u64) {
    let mut table = SENT_UNDER.lock().unwrap_or_else(|e| e.into_inner());
    if table.is_empty() {
        return;
    }
    let count = |i: usize| {
        SENT_UNDER_N[i].fetch_add(1, Ordering::Relaxed);
    };
    table.retain_mut(|p| {
        if !p.hashed {
            return true;
        }
        if p.after_first.is_none() {
            // `first` 0: only being landed at the decision; its landing is
            // done when nothing is.
            let flying = if p.first == 0 { floor != u64::MAX } else { flights.iter().any(|f| f.0 == p.first) || floor <= p.first };
            if flying {
                return true;
            }
            let Some(now) = title_hash(p.at, p.len) else {
                count(5);
                return false;
            };
            count(if now != p.sent { 6 } else { 7 });
            p.after_first = Some(now);
        }
        if by.iter().any(|c| c.copy == p.writer && touches(&c.ranges, p.at, p.at + p.len)) {
            return true;
        }
        let Some(now) = title_hash(p.at, p.len) else {
            count(5);
            return false;
        };
        if p.after_first.is_some_and(|h| h != now) {
            count(8);
        } else {
            count(9);
        }
        if now != p.sent {
            count(1);
            SENT_UNDER_N[2].fetch_add(p.len as u64, Ordering::Relaxed);
        } else {
            count(3);
        }
        false
    });
}

/// Diagnostics, same output (step 0 of [`refresh_waits_writers`]): counts
/// `refreshes` (a submission's, [`refreshes_of`]) under other copies' writes
/// in the air. Whether there was one.
fn count_under_others(refreshes: &[Refreshed]) -> bool {
    let (by, written) = {
        let line = line();
        if line.by_copy.is_empty() {
            drop(line);
            UNDER_OTHERS[0].fetch_add(1, Ordering::Relaxed);
            if under_others_counted() {
                check_sent_under(&[], &Vec::new(), LANDING_FLOOR.load(Ordering::Acquire));
            }
            return false;
        }
        (line.by_copy.clone(), line.written.clone())
    };
    if under_others_counted() {
        let (flights, floor) = {
            let line = line();
            (line_writes(&line), LANDING_FLOOR.load(Ordering::Acquire))
        };
        check_sent_under(&by, &flights, floor);
    }
    let found = refreshes_under_others(&by, &written, refreshes.iter().copied(), false);
    UNDER_OTHERS[0].fetch_add(1, Ordering::Relaxed);
    if found.refreshes == 0 {
        return false;
    }
    UNDER_OTHERS[1].fetch_add(1, Ordering::Relaxed);
    UNDER_OTHERS[2].fetch_add(found.refreshes, Ordering::Relaxed);
    UNDER_OTHERS[3].fetch_add(found.bytes, Ordering::Relaxed);
    UNDER_OTHERS[4].fetch_add(found.textures, Ordering::Relaxed);
    UNDER_OTHERS[12].fetch_add(found.width, Ordering::Relaxed);
    let mut pairs = UNDER_PAIRS.lock().unwrap_or_else(|e| e.into_inner());
    for p in found.pairs {
        let room = pairs.len() < 4096;
        match pairs.iter_mut().find(|q| q.0.0 == p.0.0 && q.1.0 == p.1.0) {
            Some(q) => {
                q.2 += p.2;
                q.3 += p.3;
            }
            // (Bounded: a frame line's worth.)
            None if room => pairs.push(p),
            None => {}
        }
    }
    true
}

/// How many parts of submissions, and lists, the line's thread gives to the
/// host as one (`VICTORY_JOIN_PARTS=<n>`; off by default, 1; `VICTORY_JOIN_LISTS`,
/// 48).
///
/// The idea is fxceless/victory-fork's, commit 39731795 (GPL-3.0-or-later, as
/// this): the title's lists wait for memory values, which cuts a frame into
/// some 29 parts, each prepared on its own: the write watch asked, the heaps'
/// records, the title's bytes under the flights' writes, a list that sends
/// what changed and one that compares. (Run submit-1, the dorm, 12 of 28 parts
/// joined, eight at most: the thread works 51.4 ms a frame instead of 54.8, the
/// frame is 0.6 to 3 ms shorter.) What differs here: the parts are taken
/// off one queue's entries of the line (`crate::queue`), still go to the queue
/// in calls of their own, and everything they refresh is brought up to date in
/// front of the first ([`refresh_front`], without which a later part's title
/// bytes under an earlier part's declared writes would go missing).
pub(crate) fn joins() -> (usize, usize) {
    if ahead_of_writes() { joins_asked() } else { (1, 1) }
}

victory_core::launch_var!("VICTORY_JOIN_PARTS", "1", "Parts joined into one when sends are ahead of writes (with VICTORY_JOIN_LISTS, 48)");

fn joins_asked() -> (usize, usize) {
    static MOST: OnceLock<(usize, usize)> = OnceLock::new();
    let of = |name: &str| std::env::var(name).ok().and_then(|v| v.trim().parse::<usize>().ok());
    let (parts, lists) = *MOST.get_or_init(|| (of("VICTORY_JOIN_PARTS").unwrap_or(1).max(1), of("VICTORY_JOIN_LISTS").unwrap_or(48).max(1)));
    #[cfg(feature = "diagnostics")]
    if let Some(on) = crate::ab::pick("VICTORY_JOIN_PARTS") {
        return (if on { 8 } else { 1 }, lists);
    }
    (parts, lists)
}

/// Whether the part `next` can be prepared together with `ahead`, which goes
/// before it and has not been sent: nothing done on the CPU for it reads what
/// those give their shaders, write back or write when they are done, and it
/// changes no title memory that they read ([`Step::Copy`], [`Step::Run`]).
pub(crate) fn joinable<'a>(ahead: impl Iterator<Item = &'a HostList>, next: &[&HostList]) -> bool {
    if next.iter().any(|l| l.deferred().copies.iter().any(|s| matches!(s, Step::Copy(..) | Step::Run(_)))) {
        return false;
    }
    let ahead: Vec<&HostList> = ahead.collect();
    let mut written: Vec<(usize, usize)> = declared_writes(&ahead).into_iter().flat_map(|(_, ranges)| ranges).collect();
    for list in &ahead {
        let deferred = list.deferred();
        written.extend(deferred.writes.iter().map(|&(at, _, bytes)| (at, at + bytes)));
        written.extend(deferred.backs.iter().map(|&(_, at, [row, rows, pitch])| (at, at + rows.saturating_sub(1) * pitch + row)));
    }
    let mut joined = Vec::new();
    join_ranges(&mut joined, written);
    blocked_by(&joined, next, false).is_none()
}

/// Whether a bottom-of-pipe write of `list` meets `wait`.
pub(crate) fn will_meet(list: &HostList, wait: &crate::list::ValueWait) -> bool {
    let (address, bytes) = wait.place();
    // The last write there says.
    let deferred = list.deferred();
    let last = deferred.writes.iter().rev().find(|(at, _, n)| *at < address + bytes && address < *at + *n);
    matches!(last, Some((at, crate::queue::Written::Value(v), n)) if *at == address && *n >= bytes && wait.holds_for(*v))
}

/// Since the last frame-rate line ([`crate::perf::send_free_first`]):
/// submissions cut, the lists sent in front, and all the lists of those
/// submissions.
static FREE_FIRST: [std::sync::atomic::AtomicU64; 3] = [const { std::sync::atomic::AtomicU64::new(0) }; 3];

/// With `VICTORY_SEND_FREE_FIRST=1` (live switch `send_free_first`, off by
/// default): before which of `runs` a submission sent ahead is cut, the
/// first that flights in the air stop, if lists come before it that they
/// stop in no way (taken together, as a submission of their own). Those go
/// to the card at once, behind the flights, while the rest waits for them
/// and is prepared: the card stood with nothing queued during that wait.
/// After trustno1-coder/VIctory-NVIDIA#1728 (101Leafy). Lists with a step
/// done at its place on the card ([`Step::Placed`]) are left whole: their
/// destinations are tracked across the whole submission.
fn free_cut(runs: &[&HostList]) -> Option<usize> {
    if !crate::perf::send_free_first() || runs.len() < 2 {
        return None;
    }
    let (written, copies) = {
        let line = line();
        if line.blocking().is_empty() {
            return None;
        }
        (line.blocking().clone(), card_steps::copies(&line))
    };
    let cut = (0..runs.len()).find(|&n| blocked_by(&written, &runs[n..=n], false).is_some())?;
    let ahead = &runs[..cut];
    if cut == 0
        || ahead.iter().any(|l| l.deferred().copies.iter().any(|s| matches!(s, Step::Placed(_))))
        || blocked_by(&written, ahead, false).is_some()
        || card_steps::copied_read(&copies, ahead)
    {
        return None;
    }
    FREE_FIRST[0].fetch_add(1, Ordering::Relaxed);
    FREE_FIRST[1].fetch_add(cut as u64, Ordering::Relaxed);
    FREE_FIRST[2].fetch_add(runs.len() as u64, Ordering::Relaxed);
    Some(cut)
}

/// Lists and the order they run in.
type Run<T> = (Vec<T>, Vec<usize>);

/// `order`'s first `cut` places and the rest, each with the lists they name;
/// as it was if a list is named on both sides.
fn split<T>(lists: Vec<T>, order: Vec<usize>, cut: usize) -> Result<[Run<T>; 2], Run<T>> {
    let (first, second) = order.split_at(cut);
    if first.is_empty() || second.is_empty() || first.iter().any(|i| second.contains(i)) {
        return Err((lists, order));
    }
    let behind: Vec<bool> = (0..lists.len()).map(|i| second.contains(&i)).collect();
    let place = |i: usize| behind[..i].iter().filter(|&&b| b == behind[i]).count();
    let orders = [first, second].map(|half| half.iter().map(|&i| place(i)).collect::<Vec<_>>());
    let mut halves: [Vec<T>; 2] = [Vec::new(), Vec::new()];
    for (list, behind) in lists.into_iter().zip(&behind) {
        halves[usize::from(*behind)].push(list);
    }
    let [a, b] = halves;
    let [x, y] = orders;
    Ok([(a, x), (b, y)])
}

/// A fence signal on a queue ([`late`]): goes behind the flights in the
/// air, if there are any, and is set when they are settled. Whether it
/// did; if not the caller sets the fence now.
pub(crate) fn late_signal(fence: usize, value: u64) -> bool {
    if !late() {
        return false;
    }
    let mut line = line();
    if line.line.is_empty() && !line.settling {
        return false;
    }
    line.line.push(Late::Signal(fence, value));
    LATE_STATS[14].fetch_add(1, Ordering::Relaxed);
    drop(line);
    // A signal alone (behind a settle under way) has no flight to wake
    // the helper thread for it.
    LINE_MOVED.notify_one();
    RELAY_MOVED.notify_one();
    true
}

/// A queue stands at `wait`, which memory does not meet now ([`late`]):
/// whether it is met once the flights in the air have run. A flight's
/// bottom-of-pipe write of a value that meets it says yes without a wait
/// for the card: the part behind the wait goes to the card behind that
/// flight, which is the order the wait asks for. If the flights may write
/// the value in a way not known here (shaders, a timestamp, another
/// width), they are settled and memory is asked again.
pub(crate) fn late_met(wait: &crate::list::ValueWait) -> bool {
    if let Some(met) = late_met_known(wait) {
        return met;
    }
    settle_now(WHY_VALUE);
    wait.met()
}

/// [`late_met`] without a wait for the card; `None`: it has to be waited for.
pub(crate) fn late_met_known(wait: &crate::list::ValueWait) -> Option<bool> {
    let (address, bytes) = wait.place();
    {
        let line = line();
        if line.line.is_empty() && line.in_hand.is_empty() {
            return Some(false);
        }
        let mut unsure = touches(&line.written, address, address + bytes);
        // (With the relay: first the writes of flights being landed.)
        let writes = line.in_hand.iter().map(|(at, what, n)| (at, what, n)).chain(line.line.iter().filter_map(|item| match item {
            Late::Write(at, what, n) => Some((at, what, n)),
            _ => None,
        }));
        for (at, what, n) in writes {
            if *at >= address + bytes || address >= *at + *n {
                continue;
            }
            match what {
                crate::queue::Written::Value(v) if *at == address && *n >= bytes => {
                    if wait.holds_for(*v) {
                        LATE_STATS[13].fetch_add(1, Ordering::Relaxed);
                        return Some(true);
                    }
                }
                _ => unsure = true,
            }
        }
        if !unsure {
            return Some(false);
        }
    }
    None
}

/// Settles the flights in the air, if any ([`Host::settle`]), for reason
/// `why` (one of the `WHY_` places). Not from inside a submission.
pub(crate) fn settle_now(why: usize) {
    if !late() {
        return;
    }
    let Some(host) = host() else {
        return;
    };
    // Once a submission was published ([`split_send`], #3103): a wait for
    // everything (a present, a resize, a teardown) takes the lock and waits
    // for the sender's tail too; the others leave the lock holder's counts.
    let split = ever_published();
    if relay() && crate::perf::settle_unlocked() && !(split && why == WHY_SYNC) {
        // What was in the line (and being landed) when this was called: the
        // thread that lands flights never takes the submission lock, so this
        // needs none. Flights other threads send meanwhile are not waited
        // for; nothing orders them before this call anyway. A signal in the
        // line counts as an item, so fences behind earlier flights are met.
        let mark = {
            let line = line();
            line.landed_items + line.taking + line.line.len() as u64
        };
        if split {
            relay_wait_unlocked(why, |line| line.landed_items >= mark);
        } else {
            relay_wait(why, |line| line.landed_items >= mark);
        }
        return;
    }
    let mut submitted = host.submitted.lock().unwrap_or_else(|e| e.into_inner());
    host.settle(&mut submitted, why);
    if split && why == WHY_SYNC {
        // Every flight in the line has landed, so the sender passed its
        // signal for each one published and needs nothing here: its tail
        // after the signal ends too.
        wait_sent();
    }
}

/// [`settle_now`] at a present, and for a fence the title blocks on.
pub(crate) fn settle_for_present() {
    settle_now(WHY_SYNC);
}
pub(crate) fn settle_for_fence() {
    settle_now(WHY_FENCE);
}

/// Microseconds a blocking fence wait stood without settling (live switch
/// `fence_narrow`, after trustno1-coder/VIctory-NVIDIA#3500): counted as a
/// blocking fence wait in the waits' line, as its settle was.
pub(crate) fn fence_waited(us: u64) {
    LATE_WAITED[WHY_FENCE].fetch_add(us, Ordering::Relaxed);
}

/// Resets the host lists of settled flights and keeps them for reuse, as
/// a queue does for the lists it ran (`crate::list::recycle`).
fn land() {
    let landed: Vec<_> = {
        let mut line = line();
        let n = line.landed.len().saturating_sub(bury_lag() as usize);
        line.landed.drain(..n).collect()
    };
    for (lists, order) in landed {
        crate::list::recycle(lists, &order);
    }
}

/// Whether `victory-late-wait` runs and answers `line.poke` (then
/// `send_late` can leave landed lists to it: `crate::perf::land_on_helper`).
static LATE_HELPER_LIVE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The thread that settles the flights once the card has run them all
/// ([`late`]): without it a bottom-of-pipe write would reach the title only
/// at the next call that settles, and a title thread that polls such a
/// value while the submitting thread waits for that thread would never
/// see it.
fn late_helper() {
    crate::cores::keep_on_fast_cores("victory-late-wait");
    let Some(host) = host() else {
        return;
    };
    // SAFETY: a plain event of our own.
    let Ok(event) = (unsafe { CreateEventW(None, false, false, None) }) else {
        tracing::warn!("no event for the thread that settles submissions sent ahead");
        return;
    };
    LATE_HELPER_LIVE.store(true, Ordering::Release);
    loop {
        let target = {
            let mut line = line();
            loop {
                if line.poke {
                    line.poke = false;
                    break None;
                }
                // (With the relay the flights are another thread's.)
                if !relay() && !line.line.is_empty() && !line.settling {
                    break Some(line.target);
                }
                line = LINE_MOVED.wait(line).unwrap_or_else(|e| e.into_inner());
            }
        };
        let Some(target) = target else {
            let mut helping = crate::timeline::span("helper: landed lists reset and given back");
            land();
            helping.next("helper: looking at what queues hold");
            crate::queue::release_held(false);
            continue;
        };
        // The card first, without the submission lock: the submitting
        // thread prepares and sends meanwhile.
        // SAFETY: our fence and event.
        unsafe {
            if fence_device_removed(host.fence.GetCompletedValue()) {
                fail(format_args!("host fence reported device removal during late wait"));
            }
            match host.fence.SetEventOnCompletion(target, event) {
                Ok(()) => {
                    #[cfg(feature = "diagnostics")]
                    let _card = crate::timeline::card_wait(Some(target));
                    WaitForSingleObject(event, INFINITE);
                }
                Err(e) => {
                    if fence_device_removed(host.fence.GetCompletedValue()) {
                        fail(format_args!("host fence SetEventOnCompletion failed ({e}) with device removed"));
                    }
                    tracing::warn!(error = %e, target, "late_helper SetEventOnCompletion failed");
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
            }
        }
        {
            let mut submitted = host.submitted.lock().unwrap_or_else(|e| e.into_inner());
            // Something newer went up meanwhile: the card is waited for
            // again, the submitting thread is not held up for it.
            if line().target != target {
                continue;
            }
            host.settle(&mut submitted, WHY_CARD_DONE);
        }
        land();
        crate::queue::release_held(false);
    }
}

/// Starts the threads of [`late`], once: the one that settles flights when
/// the card has run them and looks at what queues hold, and with [`relay`]
/// the one that lands flights.
fn late_threads() {
    static HELPER: std::sync::Once = std::sync::Once::new();
    HELPER.call_once(|| {
        if let Err(e) = std::thread::Builder::new().name("victory-late-wait".into()).spawn(late_helper) {
            tracing::warn!(error = %e, "no thread to settle submissions sent ahead: they are settled by the calls that follow");
        }
        tracing::info!(
            most = late_most(),
            writes = late_writes(),
            "submissions are sent to the card without a wait for each (VICTORY_LATE_WAIT=1)"
        );
        if relay() {
            // Without it nothing would ever land.
            if let Err(e) = std::thread::Builder::new().name("victory-relay".into()).spawn(relay_worker) {
                fail(format_args!("no thread to land submissions sent ahead (VICTORY_RELAY=1): {e}"));
            }
            tracing::info!(
                exact = relay_exact(),
                "what shaders wrote is copied back by a thread of its own, beside the submitting thread (VICTORY_RELAY=1)"
            );
        }
    });
}

/// With [`relay`]: waits until `done` says so of the line, looked at each
/// time flights have landed. Counted as a settle for `why`, and its time
/// as waiting for the card. The caller may hold the submission lock: the
/// thread that lands flights never takes it.
fn relay_wait(why: usize, done: impl Fn(&Line) -> bool) {
    let mut line = line();
    if done(&line) {
        return;
    }
    LATE_STATS[1].fetch_add(1, Ordering::Relaxed);
    LATE_STATS[why].fetch_add(1, Ordering::Relaxed);
    let was_working = working(false);
    let waiting = std::time::Instant::now();
    let _waiting = crate::timeline::span(match why {
        WHY_SYNC => "waiting for landings: everything (a present, the sweep)",
        WHY_VALUE => "waiting for landings: a memory value",
        WHY_STALE => "waiting for landings: title memory changed under shader writes",
        WHY_READ => "waiting for landings: title memory read",
        WHY_MOST => "waiting for landings: lists in the air",
        WHY_FENCE => "waiting for landings: a blocking fence wait",
        _ => "waiting for landings: another reason",
    });
    while !done(&line) {
        line = LINE_LANDED.wait(line).unwrap_or_else(|e| e.into_inner());
    }
    drop(line);
    stood(waiting);
    working(was_working);
    let us = waiting.elapsed().as_micros() as u64;
    drain::settled(us);
    LATE_STATS[12].fetch_add(us, Ordering::Relaxed);
    LATE_WAITED[why.min(10)].fetch_add(us, Ordering::Relaxed);
    SUBMISSION_US[1].fetch_add(us, Ordering::Relaxed);
    #[cfg(feature = "diagnostics")]
    blamed(why, us);
}

/// As [`relay_wait`], for [`sender`], which does not hold the submission
/// lock: the wait alone. None of the lock holder's counts are touched,
/// which may be moving on its thread at this moment: whether it works or
/// stands ([`WORKING`], the card's clock), the settles and their waits by
/// reason, the frame line's wait for the card (`SUBMISSION_US`), what it
/// last named as the memory it waits for (`blamed`). The sender's wait has
/// its own count ([`SEND_STATS`]). (yeedgrthfgv's fix in #1418.)
fn sender_wait(done: impl Fn(&Line) -> bool) {
    let mut line = line();
    if done(&line) {
        return;
    }
    let _waiting = crate::timeline::span("waiting for landings: lists in the air (the sender)");
    while !done(&line) {
        line = LINE_LANDED.wait(line).unwrap_or_else(|e| e.into_inner());
    }
}

/// As [`relay_wait`], for [`settle_now`]'s wait without the submission lock
/// once a submission was published ([`split_send`]): counted as a settle for
/// `why` with its time, but the lock holder's own state is left alone
/// ([`WORKING`] and the card's clock, `SUBMISSION_US`, `blamed`), as that
/// thread or the sender may be working meanwhile (#3103, qlfu).
fn relay_wait_unlocked(why: usize, done: impl Fn(&Line) -> bool) {
    let mut line = line();
    if done(&line) {
        return;
    }
    LATE_STATS[1].fetch_add(1, Ordering::Relaxed);
    LATE_STATS[why].fetch_add(1, Ordering::Relaxed);
    let waiting = std::time::Instant::now();
    let _waiting = crate::timeline::span("waiting for landings without the submission lock");
    while !done(&line) {
        line = LINE_LANDED.wait(line).unwrap_or_else(|e| e.into_inner());
    }
    drop(line);
    let us = waiting.elapsed().as_micros() as u64;
    LATE_STATS[12].fetch_add(us, Ordering::Relaxed);
    LATE_WAITED[why.min(10)].fetch_add(us, Ordering::Relaxed);
}

/// With [`relay`]: things of the line landed so far (`Line::landed_items`);
/// without it everything has landed (`crate::throttle`).
pub(crate) fn landed_items() -> u64 {
    if !relay() {
        return u64::MAX;
    }
    line().landed_items
}

/// The line's count of things once everything in it now has landed (0
/// without [`relay`]: nothing to wait for), for [`wait_landed`].
pub(crate) fn line_mark() -> u64 {
    if !relay() {
        return 0;
    }
    let line = line();
    line.landed_items + line.taking + line.line.len() as u64
}

/// With [`relay`]: waits until the line has landed `mark` things
/// (`Line::landed_items`), or `most` has gone by: whether it has. Not
/// counted as a settle (`drain::gate`). Nothing this waits for needs the
/// caller: landings take neither the submission lock nor the title's.
pub(crate) fn wait_landed(mark: u64, most: std::time::Duration) -> bool {
    if !relay() {
        return true;
    }
    let until = std::time::Instant::now() + most;
    let mut line = line();
    while line.landed_items < mark {
        let now = std::time::Instant::now();
        if now >= until {
            return false;
        }
        line = LINE_LANDED.wait_timeout(line, until - now).unwrap_or_else(|e| e.into_inner()).0;
    }
    true
}

/// What the thread that lands flights fetches card copies' pieces with
/// ([`relay`]): a list, a fence and an event of its own (the host's are
/// behind the submission lock), and the memory the pieces come down to.
struct RelayFetch {
    list: Prelude,
    /// With [`relay_copy`]: the card's copy queue, which `list` is for.
    queue: Option<ID3D12CommandQueue>,
    fence: ID3D12Fence,
    event: HANDLE,
    /// The last value signalled on `fence`.
    sent: u64,
    /// Buffer, mapping, bytes.
    buffer: Option<(ID3D12Resource, usize, u64)>,
    /// Pieces caught while a later flight was writing them.
    suspects: torn::Suspects,
    /// What earlier fetches brought of flights not landed yet.
    had: crate::land::Had,
}

/// The thread that lands flights ([`relay`]): as soon as the card has run
/// the first flights of the line it takes them, with what follows them,
/// and does what they left to do ([`Host::relay_land`]); else it waits for
/// the card, or for a flight. It takes neither the submission lock nor
/// anything a caller of [`Host::settle`] may hold: resetting the landed
/// lists and looking at what queues hold are left to [`late_helper`].
fn relay_worker() {
    crate::cores::keep_on_fast_cores("victory-relay");
    let Some(host) = host() else {
        return;
    };
    // SAFETY: a plain event of our own.
    let Ok(event) = (unsafe { CreateEventW(None, false, false, None) }) else {
        fail(format_args!("no event for the thread that lands submissions sent ahead (VICTORY_RELAY=1)"));
    };
    let mut fetch: Option<RelayFetch> = None;
    loop {
        let next = {
            let mut line = line();
            loop {
                if line.line.is_empty() {
                    line = RELAY_MOVED.wait(line).unwrap_or_else(|e| e.into_inner());
                    continue;
                }
                let fences: Vec<Option<u64>> = line
                    .line
                    .iter()
                    .map(|l| match l {
                        Late::Run(flight) => Some(flight.fence),
                        _ => None,
                    })
                    .collect();
                // SAFETY: a plain query.
                let completed = unsafe { host.fence.GetCompletedValue() };
                if fence_device_removed(completed) {
                    fail(format_args!("host fence reported device removal in relay_worker"));
                }
                let n = landable(&fences, completed);
                if n == 0 {
                    // The first thing is a flight the card has not run.
                    break Err(fences[0].unwrap_or(0));
                }
                line.settling = true;
                let items: Vec<Late> = line.line.drain(..n).collect();
                line.taking = n as u64;
                line_moved();
                landing_from(&items);
                line.in_hand = items
                    .iter()
                    .filter_map(|l| match l {
                        Late::Write(at, what, bytes) => Some((*at, *what, *bytes)),
                        _ => None,
                    })
                    .collect();
                if card_steps::stage() > 0 {
                    line.landing = card_steps::writers(&items);
                }
                break Ok(items);
            }
        };
        match next {
            Ok(items) => host.relay_land(items, &mut fetch),
            Err(target) => {
                let waiting = std::time::Instant::now();
                #[cfg(feature = "diagnostics")]
                let _card = crate::timeline::card_wait(Some(target));
                // SAFETY: the host's fence and this thread's event.
                let waited = unsafe {
                    host.fence.SetEventOnCompletion(target, event).map(|()| {
                        WaitForSingleObject(event, INFINITE);
                    })
                };
                if waited.is_err() {
                    // SAFETY: plain fence completion query.
                    if fence_device_removed(unsafe { host.fence.GetCompletedValue() }) {
                        fail(format_args!("host fence SetEventOnCompletion failed with device removed in relay_worker"));
                    }
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                RELAY_STATS[2].fetch_add(waiting.elapsed().as_micros() as u64, Ordering::Relaxed);
            }
        }
    }
}

/// [`relay`]: what shaders wrote to the declared ranges `back` of copies
/// in the PC's memory goes into title memory. As [`hand_back`], each byte
/// once, the pieces that differ found on several threads; but the merge is
/// `Shadow::relay_merge`, which does not write the copy, and the ranges
/// are not done with here (each flight's are, afterwards). In two steps:
/// what is to be looked through and what of it differs ([`RelayBack::look`],
/// which needs nothing that the fetch from the card's memory brings), and
/// the merge.
struct RelayBack {
    work: Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize)>,
    found: Option<Vec<Vec<(usize, usize)>>>,
}

fn relay_hand_back(back: &[Declared]) -> RelayBack {
    let mut work: Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize)> = Vec::new();
    for (shadow, declared) in back {
        if shadow.carded() {
            continue;
        }
        let mut spans: Vec<(usize, usize)> = Vec::new();
        join_ranges(&mut spans, declared.iter().copied());
        for &(from, to) in &spans {
            shadow.relay_compared(from, to - from);
        }
        work.extend(spans.into_iter().map(|(from, to)| (shadow.clone(), from, to)));
    }
    RelayBack { work, found: None }
}

impl RelayBack {
    /// Looks the ranges through, once; its time counts as `stat`.
    fn look(&mut self, stat: usize) {
        if self.work.is_empty() || self.found.is_some() {
            return;
        }
        let scanning = std::time::Instant::now();
        // Looked through without a lock: a piece that changes meanwhile (a
        // later flight writing, the title's bytes going in) is found now or
        // by that flight's landing, and the merge looks again under the
        // lock.
        self.found = Some(crate::shadow::find_all(&self.work));
        crate::land::spent(stat, scanning);
        #[cfg(feature = "diagnostics")]
        crate::copystat::add(crate::copystat::C::BackScanUs, scanning.elapsed().as_micros() as u64);
    }

    /// What differs goes into title memory.
    fn merge(mut self) {
        use crate::land;
        self.look(land::stat::SCAN);
        let Some(found) = self.found else {
            return;
        };
        let merging = std::time::Instant::now();
        let mut written: Vec<u64> = Vec::new();
        if land::on() {
            // Pieces in the same block of title memory in one job, in order.
            let pieces: Vec<(usize, usize, usize)> =
                found.iter().enumerate().flat_map(|(i, found)| found.iter().map(move |&(at, n)| (i, at, n))).collect();
            let start = |i: usize| self.work[i].0.span().0 as usize;
            let mut order: Vec<usize> = (0..pieces.len()).collect();
            order.sort_by_key(|&p| (start(pieces[p].0) + pieces[p].1) / crate::land::BLOCK);
            let cut: Vec<(usize, usize)> = order.iter().map(|&p| (start(pieces[p].0) + pieces[p].1, pieces[p].2)).collect();
            let jobs = land::jobs(&cut);
            let put: Vec<std::sync::atomic::AtomicU64> = self.work.iter().map(|_| Default::default()).collect();
            land::each(jobs.len(), &|j| {
                let working = std::time::Instant::now();
                let mut notes = land::Notes::default();
                for &p in &order[jobs[j].clone()] {
                    let (i, at, n) = pieces[p];
                    put[i].fetch_add(self.work[i].0.land_back(at, n, &mut notes), Ordering::Relaxed);
                }
                notes.flush();
                land::spent(land::stat::BACK_ALL, working);
            });
            land::count(land::stat::JOBS, jobs.len() as u64);
            written.extend(put.iter().map(|p| p.load(Ordering::Relaxed)));
        } else {
            let (mut now, mut title) = (Vec::new(), Vec::new());
            for ((shadow, ..), found) in self.work.iter().zip(found) {
                let merge = |(at, n)| shadow.relay_merge(at, n, &mut now, &mut title) as u64;
                written.push(found.into_iter().map(merge).sum());
            }
        }
        land::spent(land::stat::BACK, merging);
        for ((_, from, to), written) in self.work.iter().zip(written) {
            COPY_BACK[1].fetch_add(written, Ordering::Relaxed);
            #[cfg(feature = "diagnostics")]
            crate::copystat::compared(*from, to - from, written as usize);
            let _ = (from, to);
        }
    }
}

pub(crate) mod aside;
mod burial;
pub(crate) mod awake;
pub(crate) mod entry_burst;
mod title_stock;
pub(crate) mod card_steps;
pub(crate) mod drain;
mod mapping_fence;
mod prelude_pool;
pub(crate) mod indirects;
pub(crate) mod modmenu;
mod pace;
mod lazy;
#[cfg(feature = "diagnostics")]
mod panel;
pub(crate) mod place;
mod send;
pub(crate) use send::{goes_as_words, words_under};
#[cfg(feature = "diagnostics")]
pub(crate) mod spans;
mod torn;
mod flight;
#[cfg(test)]
pub(crate) use flight::CARD_COMPARE_CAPTURE;
#[cfg(feature = "diagnostics")]
mod traffic;
pub(crate) mod upcheck;
#[cfg(feature = "diagnostics")]
mod stamps;
#[cfg(feature = "diagnostics")]
pub(crate) use stamps::{timeline_ready, timeline_restart, timeline_stamps};

#[cfg(test)]
#[path = "host/tests/split_tests.rs"]
mod split_tests;

#[cfg(test)]
#[path = "host/tests/late_tests.rs"]
mod late_tests;

victory_core::launch_var!("VICTORY_JOIN_COPIES", "0", "A title buffer copy that continues the one before it in its list becomes one step with it (1)");

/// Whether a title buffer copy that continues the one recorded before it
/// in its list becomes one step with it (`VICTORY_JOIN_COPIES=1`; off by
/// default).
///
/// Each copy is done at submission through the kernel, which reports a
/// page that is not there instead of faulting (`copy_mapped`), tells the
/// write watch and the guards, and ends the refreshes gathered so far: a
/// call into the kernel for some 480 bytes, 14,042 times a frame in run 86
/// (6.8 MB; "moves 19 ms" with the refreshes' own reads). How many of them
/// continue the one before is counted either way and said on its own line
/// with the frame rate; the switch is worth that many kernel calls.
///
/// Joined, the same bytes move: [`continues`] joins only copies whose
/// ranges, taken together, do not overlap, and nothing is recorded between
/// two steps that follow each other. What differs: a page that is not
/// mapped now fails the joined copy as a whole (it then goes page by page,
/// zeros for what cannot be read, as a single copy does), where before
/// only the copy that held it did.
fn join_copies() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_JOIN_COPIES").is_some_and(|v| v == "1"))
}

/// Since the last frame-rate line: title buffer copies recorded, and those
/// that continue the one before ([`join_copies`]).
static COPIES_JOINED: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// Whether the copy `next` (destination, source, bytes) goes on exactly
/// where `last` ended, source and destination both, and the two as one do
/// not overlap (source over destination): then one copy of both moves the
/// bytes the two would move in turn.
fn continues(last: (usize, usize, usize), next: (usize, usize, usize)) -> bool {
    let ((d, s, n), (dst, src, len)) = (last, next);
    let Some(all) = n.checked_add(len) else {
        return false;
    };
    d.checked_add(n) == Some(dst)
        && s.checked_add(n) == Some(src)
        && (d.checked_add(all).is_some_and(|end| end <= s) || s.checked_add(all).is_some_and(|end| end <= d))
}

/// See [`HostList::defer_gpu_write`].
fn declare_once() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("VICTORY_DECLARE_ONCE").map_or(true, |v| v != "0"))
}

/// The ranges the shaders of `runs` may write, per host copy, as declared.
/// One list's lock at a time: a submission may name a list twice.
fn declared_writes(runs: &[&HostList]) -> Vec<Declared> {
    let mut back: Vec<Declared> = Vec::new();
    // Where each copy is in it, and the ranges seen: dispatches declare the
    // same ranges thousands of times a frame.
    let mut places: ByCopy<usize> = ByCopy::default();
    let mut seen = std::collections::HashSet::<(usize, usize, usize), std::hash::BuildHasherDefault<AddressHash>>::default();
    for list in runs {
        for step in &list.deferred().copies {
            if let Step::GpuWrite(shadow, address, len) = step {
                let key = std::sync::Arc::as_ptr(shadow) as usize;
                if !seen.insert((key, *address, *len)) {
                    continue;
                }
                let i = *places.entry(key).or_insert_with(|| {
                    back.push((shadow.clone(), Vec::new()));
                    back.len() - 1
                });
                back[i].1.push((*address, *address + *len));
            }
        }
    }
    back
}

/// The walls trace (`VICTORY_WALLS_TRACE=1` or `2`; off by default): log
/// lines that say what the title's CPU was given while it decided whether
/// the camera is in a room. The values of the small read-backs
/// ([`read_backs`]), the frame's main pass by scissor rectangle with its
/// culling dispatches (`draw.rs`, `walls_census`), the shader-written
/// buffers merged into title memory (`shadow.rs`, `walls_merged`), host
/// copies found stale after their refresh (`shadow.rs`; only with
/// `VICTORY_REFRESH_CHECK=1` as well: it costs about 100 ms a frame), and, in the
/// runtime, the read requests that fail (with 2: every request).
pub(crate) fn walls_trace() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_WALLS_TRACE").is_some_and(|v| v == "1" || v == "2"))
}

/// After `list` has run: the texels its read-backs copied into host
/// buffers of ours go to the title's memory (`HostList::defer_read_back`).
///
/// A submission that is waited for did this itself. One sent ahead
/// ([`late`]) did not, at any stage: the flights' lists were settled
/// without it, so the title read a buffer nobody wrote, as before read-backs
/// were made (the exposure metering's two small float targets, every frame).
fn read_backs(list: &HostList) {
    read_backs_but(list, &[]);
}

/// The texture read-backs of `lists`, landing in this order, that can be
/// left out ([`crate::texback::dropped`], live `texback_dedupe`): per list,
/// one flag per read-back. `told_after(list)`: whether something the title
/// may look at (a bottom-of-pipe write, a fence's value) is put after that
/// list's read-backs land and before the next list's; none is dropped
/// across such a point. `None`: all land, as before.
fn texback_plan(lists: &[&HostList], told_after: impl Fn(&HostList) -> bool) -> Option<Vec<Vec<bool>>> {
    if !crate::perf::texback_dedupe() {
        return None;
    }
    let mut shapes = Vec::new();
    let mut counts = Vec::with_capacity(lists.len());
    for list in lists {
        let deferred = list.deferred();
        counts.push(deferred.texture_backs.len());
        shapes.extend(deferred.texture_backs.iter().map(|back| Some(back.shape())));
        drop(deferred);
        if told_after(list) {
            shapes.push(None);
        }
    }
    if counts.iter().sum::<usize>() < 2 {
        return None;
    }
    let flags = crate::texback::dropped(&shapes);
    let mut flags = shapes.iter().zip(flags).filter_map(|(shape, d)| shape.as_ref().map(|_| d));
    Some(counts.into_iter().map(|n| flags.by_ref().take(n).collect()).collect())
}

/// The read-backs of a flight's lists in `order` ([`read_backs`] each): the
/// flight's bottom-of-pipe writes and fence values are put after all of
/// them, so with `texback_dedupe` a texture read-back a later one in the
/// flight overwrites is left out.
fn read_backs_flight(lists: &[crate::list::Detached], order: &[usize]) {
    let hosts: Vec<&HostList> = order.iter().map(|&i| lists[i].host()).collect();
    let plan = texback_plan(&hosts, |_| false);
    for (n, list) in hosts.into_iter().enumerate() {
        read_backs_but(list, plan.as_ref().map_or(&[][..], |p| &p[n][..]));
    }
}

/// [`read_backs`], leaving out the texture read-backs flagged in `dropped`
/// (none past its end).
fn read_backs_but(list: &HostList, dropped: &[bool]) {
    // Textures shaders wrote that the title reads on the CPU
    // ([`crate::texback`]).
    for (i, back) in list.deferred().texture_backs.iter().enumerate() {
        if !dropped.get(i).copied().unwrap_or(false) {
            crate::texback::land(back);
        }
    }
    for (buffer, at, [row, rows, pitch]) in &list.deferred().backs {
        let mut data = std::ptr::null_mut();
        // SAFETY: a read-back buffer of ours, written by the list that has
        // run; the title's destination holds every row (checked when the
        // copy was recorded).
        unsafe {
            if buffer.Map(0, None, Some(&mut data)).is_ok() && !data.is_null() {
                let from = data.cast::<u8>().cast_const();
                for line in 0..*rows {
                    std::ptr::copy_nonoverlapping(from.add(line * row.next_multiple_of(256)), (*at as *mut u8).add(line * pitch), *row);
                }
                // The walls trace: what the title is handed (one row of at
                // most 24 values: its 5x1 and 1x1 float targets).
                if walls_trace() && *rows == 1 && *row <= 96 {
                    let mut values = [0f32; 24];
                    std::ptr::copy_nonoverlapping(from, values.as_mut_ptr().cast::<u8>(), *row & !3);
                    tracing::info!(
                        frame = crate::frame::current(),
                        to = format_args!("{:#x}", *at),
                        bytes = *row,
                        values = ?&values[..*row / 4],
                        "walls trace: a read-back lands in title memory"
                    );
                }
                buffer.Unmap(0, None);
            }
        }
    }
}

/// After the card ran what declared `back`: what shaders wrote there goes
/// into title memory, and the ranges are done with.
fn hand_back(back: &[Declared]) {
    if crate::shadow::wide_back() {
        // Every range first (the pieces that differ, found on several
        // threads), then the merges, in order, as below.
        let mut work: Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize)> = Vec::new();
        for (shadow, declared) in back {
            if shadow.carded() {
                continue;
            }
            let mut sorted = declared.clone();
            sorted.sort_unstable();
            let mut spans: Vec<(usize, usize)> = Vec::new();
            for (from, to) in sorted {
                match spans.last_mut() {
                    Some(last) if from <= last.1 => last.1 = last.1.max(to),
                    _ => spans.push((from, to)),
                }
            }
            work.extend(spans.into_iter().map(|(from, to)| (shadow.clone(), from, to)));
        }
        #[cfg(feature = "diagnostics")]
        let scanning = std::time::Instant::now();
        let found = crate::shadow::find_all(&work);
        #[cfg(feature = "diagnostics")]
        crate::copystat::add(crate::copystat::C::BackScanUs, scanning.elapsed().as_micros() as u64);
        for ((shadow, from, to), found) in work.iter().zip(found) {
            let written = shadow.copy_back_with(*from, to - from, Some(found));
            COPY_BACK[1].fetch_add(written as u64, Ordering::Relaxed);
            #[cfg(feature = "diagnostics")]
            crate::copystat::compared(*from, to - from, written);
        }
        for (shadow, declared) in back {
            shadow.copy_back_done(declared);
        }
        return;
    }
    for (shadow, declared) in back {
        if shadow.carded() {
            // Done before (`Host::card_back`).
            shadow.copy_back_done(declared);
            continue;
        }
        // Each byte compared once: the world declares dozens of views
        // of its 174 MB heap that overlap almost entirely, and comparing
        // every one whole was gigabytes a frame (0.3-0.5 s) for the few
        // MB shaders wrote. Only ranges that overlap or touch are
        // joined: what lies between two was not given to shaders (the
        // snapshot does not hold it).
        let mut sorted = declared.clone();
        sorted.sort_unstable();
        let mut spans: Vec<(usize, usize)> = Vec::new();
        for (from, to) in sorted {
            match spans.last_mut() {
                Some(last) if from <= last.1 => last.1 = last.1.max(to),
                _ => spans.push((from, to)),
            }
        }
        for (from, to) in spans {
            let written = shadow.copy_back(from, to - from);
            COPY_BACK[1].fetch_add(written as u64, Ordering::Relaxed);
            #[cfg(feature = "diagnostics")]
            crate::copystat::compared(from, to - from, written);
        }
        shadow.copy_back_done(declared);
    }
}

impl Host {
    /// Whether the host runs mesh shaders at shader model 6.6 (translated
    /// mesh shaders need both); logged once.
    pub(crate) fn mesh_shaders(&self) -> bool {
        static MESH: OnceLock<bool> = OnceLock::new();
        *MESH.get_or_init(|| {
            let mut options = D3D12_FEATURE_DATA_D3D12_OPTIONS7::default();
            let mut model = D3D12_FEATURE_DATA_SHADER_MODEL {
                HighestShaderModel: D3D_SHADER_MODEL_6_6,
            };
            // SAFETY: each query writes its own structure of the given size.
            let ok = unsafe {
                self.device
                    .CheckFeatureSupport(
                        D3D12_FEATURE_D3D12_OPTIONS7,
                        (&raw mut options).cast(),
                        size_of_val(&options) as u32,
                    )
                    .is_ok()
                    && self
                        .device
                        .CheckFeatureSupport(
                            D3D12_FEATURE_SHADER_MODEL,
                            (&raw mut model).cast(),
                            size_of_val(&model) as u32,
                        )
                        .is_ok()
            };
            let mesh = ok
                && options.MeshShaderTier != D3D12_MESH_SHADER_TIER_NOT_SUPPORTED
                && model.HighestShaderModel.0 >= D3D_SHADER_MODEL_6_6.0;
            tracing::info!(mesh, "host mesh shader support");
            mesh
        })
    }

    /// Whether the host GPU supports the depth bounds test; logged once.
    pub(crate) fn depth_bounds(&self) -> bool {
        static BOUNDS: OnceLock<bool> = OnceLock::new();
        *BOUNDS.get_or_init(|| {
            let mut options = D3D12_FEATURE_DATA_D3D12_OPTIONS2::default();
            // SAFETY: writes `options` of the given size.
            let ok = unsafe {
                self.device
                    .CheckFeatureSupport(
                        D3D12_FEATURE_D3D12_OPTIONS2,
                        (&raw mut options).cast(),
                        size_of_val(&options) as u32,
                    )
                    .is_ok()
            };
            let supported = ok && options.DepthBoundsTestSupported.as_bool();
            tracing::info!(supported, "host depth bounds support");
            supported
        })
    }

    /// A new list, open for recording.
    pub(crate) fn new_list(&self) -> windows::core::Result<HostList> {
        #[cfg(feature = "diagnostics")]
        let started = std::time::Instant::now();
        #[cfg(feature = "diagnostics")]
        let before = private_bytes();
        let list = self.make_list();
        LISTS[0].fetch_add(1, Ordering::Relaxed);
        // (May shrink while a list is made, on another thread's account:
        // added as it is, the sum is what counts.)
        #[cfg(feature = "diagnostics")]
        LISTS[2].fetch_add(private_bytes().wrapping_sub(before), Ordering::Relaxed);
        #[cfg(feature = "diagnostics")]
        {
            use crate::copystat::{C, add};
            add(C::HostLists, 1);
            add(C::HostListNs, started.elapsed().as_nanos() as u64);
        }
        list
    }

    /// An allocator and a closed list for a prelude.
    fn make_prelude(&self) -> Option<Prelude> {
        // SAFETY: plain object creation.
        let made: windows::core::Result<Prelude> = unsafe {
            (|| {
                let allocator: ID3D12CommandAllocator =
                    self.device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)?;
                let list: ID3D12GraphicsCommandList =
                    self.device
                        .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None)?;
                list.Close()?;
                Ok((allocator, list))
            })()
        };
        LISTS[1].fetch_add(1, Ordering::Relaxed);
        match made {
            Ok(prelude) => Some(prelude),
            Err(e) => {
                tracing::warn!(error = %e, "no host list for a prelude");
                None
            }
        }
    }

    fn make_list(&self) -> windows::core::Result<HostList> {
        // SAFETY: plain object creation.
        unsafe {
            let allocator: ID3D12CommandAllocator = self
                .device
                .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)?;
            let list: ID3D12GraphicsCommandList = self.device.CreateCommandList(
                0,
                D3D12_COMMAND_LIST_TYPE_DIRECT,
                &allocator,
                None,
            )?;
            let prelude = prelude_pool::Slot::new(self);
            #[cfg(feature = "diagnostics")]
            let notes = std::sync::Arc::<Mutex<Vec<Note>>>::default();
            let pipelines = std::sync::Arc::<Mutex<std::collections::BTreeSet<String>>>::default();
            #[cfg(feature = "diagnostics")]
            let indirects = indirects::Shared::default();
            #[cfg(feature = "diagnostics")]
            if dred_on() || dred_light() {
                static NUMBER: AtomicU32 = AtomicU32::new(0);
                let number = NUMBER.fetch_add(1, Ordering::Relaxed);
                name(&list, || format!("victory host list {number}"));
                let mut all = LIST_NOTES.lock().unwrap_or_else(|e| e.into_inner());
                if number.is_multiple_of(256) {
                    all.retain(|_, l| l.0.strong_count() > 0);
                }
                all.insert(
                    number,
                    (
                        std::sync::Arc::downgrade(&notes),
                        std::sync::Arc::downgrade(&pipelines),
                        std::sync::Arc::downgrade(&indirects),
                    ),
                );
            }
            Ok(HostList {
                allocator,
                list,
                deferred: Mutex::default(),
                scratch: Mutex::default(),
                states: Mutex::default(),
                twins: Mutex::default(),
                twins_writing: std::sync::atomic::AtomicBool::new(false),
                prelude,
                pipelines,
                #[cfg(feature = "diagnostics")]
                indirects,
                budget: OnceLock::new(),
                card_budget: OnceLock::new(),
                indirect_args: Mutex::default(),
                batch_args: Mutex::default(),
                coming: Mutex::default(),
                pass_note: crate::passframe::Note::default(),
                epoch: std::sync::atomic::AtomicU64::new(next_epoch()),
                upscale: std::sync::atomic::AtomicU64::new(0),
                hudless: std::sync::atomic::AtomicU64::new(0),
                _alive: Counted::new(),
                #[cfg(feature = "diagnostics")]
                notes,
                #[cfg(feature = "diagnostics")]
                stamps: OnceLock::new(),
            })
        }
    }

    /// The card's clock ([`CARD_CLOCK_US`]), made at the first send.
    fn card_clock(&self) -> Option<&'static CardClock> {
        static CLOCK: OnceLock<Option<CardClock>> = OnceLock::new();
        static WATCH: std::sync::Once = std::sync::Once::new();
        let clock = CLOCK
            .get_or_init(|| {
                // SAFETY: a plain fence on our device.
                let fence = unsafe { self.device.CreateFence::<ID3D12Fence>(0, D3D12_FENCE_FLAG_NONE) }.ok()?;
                Some(CardClock {
                    fence,
                    state: Mutex::new((0, None)),
                    sent: std::sync::Condvar::new(),
                })
            })
            .as_ref()?;
        WATCH.call_once(|| {
            if let Err(e) = std::thread::Builder::new().name("victory-card-clock".into()).spawn(move || card_clock_watch(clock)) {
                tracing::warn!(error = %e, "no thread for the card's clock: the frame line's idle times stay 0");
            }
        });
        Some(clock)
    }

    /// Lists of ours just went to the queue: the clock's signal goes
    /// behind them, and an idle stretch of the card, if one was under way,
    /// ends here ([`CARD_CLOCK_US`]).
    fn card_sent(&self) {
        let Some(clock) = self.card_clock() else {
            return;
        };
        let mut state = clock.state.lock().unwrap_or_else(|e| e.into_inner());
        state.0 += 1;
        // SAFETY: our queue and the clock's fence.
        let _ = unsafe { self.queue.Signal(&clock.fence, state.0) };
        if let Some((since, worked_then)) = state.1.take() {
            CARD_CLOCK_US[0].fetch_add(since.elapsed().as_micros() as u64, Ordering::Relaxed);
            CARD_CLOCK_US[1].fetch_add(worked().saturating_sub(worked_then), Ordering::Relaxed);
        }
        drop(state);
        clock.sent.notify_one();
    }

    /// Whether the host has what copies in the card's memory need (three
    /// lists and the compare); made at the first ask. A copy goes to the
    /// card's memory only if it has.
    pub(crate) fn card_ready(&self) -> bool {
        static READY: OnceLock<bool> = OnceLock::new();
        *READY.get_or_init(|| match self.make_card_work() {
            Ok(work) => {
                *CARD_WORK.lock().unwrap_or_else(|e| e.into_inner()) = Some(work);
                true
            }
            Err(e) => {
                tracing::warn!(error = %e, "no host copies in the card's memory: the compare could not be made");
                false
            }
        })
    }

    fn make_card_pipeline(&self, batch: bool) -> windows::core::Result<CardPipeline> {
        use windows::Win32::Graphics::Direct3D::D3D_SHADER_MACRO;
        use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
        use windows::Win32::Graphics::Direct3D::ID3DBlob;
        // Built narrow and wide ([`compare_wide`]).
        let compile = |wide: bool| -> windows::core::Result<ID3DBlob> {
            let bit = |on| if on { windows::core::s!("1") } else { windows::core::s!("0") };
            let defines = [
                D3D_SHADER_MACRO { Name: windows::core::s!("WIDE"), Definition: bit(wide) },
                D3D_SHADER_MACRO { Name: windows::core::s!("BATCH"), Definition: bit(batch) },
                D3D_SHADER_MACRO::default(),
            ];
            let mut code: Option<ID3DBlob> = None;
            // SAFETY: the source, names and defines live through the call;
            // the out pointer is ours.
            unsafe {
                D3DCompile(
                    CARD_COMPARE.as_ptr().cast(),
                    CARD_COMPARE.len(),
                    windows::core::s!("card compare"),
                    Some(defines.as_ptr()),
                    None,
                    windows::core::s!("main"),
                    windows::core::s!("cs_5_1"),
                    0,
                    0,
                    &mut code,
                    None,
                )?;
            }
            code.ok_or_else(windows::core::Error::empty)
        };
        let code = compile(false)?;
        let wide_code = compile(true)?;
        // SAFETY: the blobs' own bytes; the root signature is inside the
        // shader (the same in both builds).
        unsafe {
            let bytes = std::slice::from_raw_parts(code.GetBufferPointer().cast::<u8>(), code.GetBufferSize());
            let wide_bytes = std::slice::from_raw_parts(wide_code.GetBufferPointer().cast::<u8>(), wide_code.GetBufferSize());
            let root: ID3D12RootSignature = crate::pipeline::create_root_signature(&self.device, bytes, "card compare")?;
            let pso: ID3D12PipelineState = self.device.CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(&root),
                CS: D3D12_SHADER_BYTECODE {
                    pShaderBytecode: bytes.as_ptr().cast(),
                    BytecodeLength: bytes.len(),
                },
                ..Default::default()
            })?;
            let pso_wide: ID3D12PipelineState = self.device.CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(&root),
                CS: D3D12_SHADER_BYTECODE {
                    pShaderBytecode: wide_bytes.as_ptr().cast(),
                    BytecodeLength: wide_bytes.len(),
                },
                ..Default::default()
            })?;
            name(&pso_wide, || if batch { "card compare, batched wide" } else { "card compare, wide" }.into());
            #[cfg(feature = "diagnostics")]
            name(&pso, || if batch { "card compare, batched" } else { crate::replay::play::COMPARE }.into());
            Ok(CardPipeline { root, pso, pso_wide })
        }
    }

    fn make_card_work(&self) -> windows::core::Result<CardWork> {
        let pipeline = self.make_card_pipeline(false)?;
        let list = || self.make_prelude().ok_or_else(windows::core::Error::empty);
        // One dword per piece, with room for 16 GB of declared ranges.
        const RESULTS: u64 = 1 << 20;
        let (differs, data) = self.shared_buffer(RESULTS).ok_or_else(windows::core::Error::empty)?;
        name(&differs, || "card compare results".into());
        Ok(CardWork {
            sync: vec![list()?],
            check: vec![list()?],
            fetch: list()?,
            pipeline,
            batched: OnceLock::new(),
            differs: (differs, data as usize, RESULTS),
            fetched: None,
            taken: 0,
            out: 0,
            capture: None,
            capture_failed: false,
        })
    }

    /// Before a submission's lists run, for copies in the card's memory
    /// ([`crate::shadow::cards`]): what changed on their CPU side since
    /// the last submission goes to their card side (a list of ours, run
    /// now; the submission's lists follow it on the queue), and the ranges
    /// this submission's shaders may write get a compare to run after its
    /// lists. `None` if there is nothing to do.
    ///
    /// `flown`: the submission is sent ahead with [`relay`]. Its compare
    /// then stores the hashes it makes (see [`flagged_pieces`] and
    /// `relay`).
    /// `picked`: ranges that may be written too, and ranges to look at
    /// (`crate::picked`).
    fn card_before(&self, declared: &[Declared], picked: &crate::picked::Ranges, flown: bool) -> Option<CardPlan> {
        // `prep_split`: the gathering and the recording, each.
        let gathering = crate::prepsplit::sub(crate::prepsplit::sub::CARD_GATHER);
        let (take, order) = self.card_gather(declared, picked)?;
        drop(gathering);
        let _recording = crate::prepsplit::sub(crate::prepsplit::sub::CARD_RECORD);
        self.card_record(take, order, flown)
    }

    /// [`Host::card_before`]'s first part: the copies' ranges declared and
    /// looked at, and what changed on their CPU sides, numbered (with the
    /// relay the order of the queue is held from here, and comes back with
    /// it, until what is taken is on the queue). `None` if there is nothing
    /// to do.
    fn card_gather(
        &self,
        declared: &[Declared],
        picked: &crate::picked::Ranges,
    ) -> Option<(CardTake, Option<std::sync::MutexGuard<'static, u64>>)> {
        use std::sync::Arc;
        if !crate::shadow::cards() {
            return None;
        }
        // The ranges this submission's shaders may write, per copy.
        let declared: Vec<Declared> = declared.iter().filter(|(shadow, _)| shadow.carded()).cloned().collect();
        let declared = if crate::picked::lands() { crate::picked::with(declared, &picked.written) } else { declared };
        // (Of a copy with a declared range here, that says it.)
        let looked: Vec<crate::picked::Range> =
            picked.looked.iter().filter(|l| !declared.iter().any(|(s, _)| Arc::ptr_eq(s, &l.0))).cloned().collect();
        // With the relay: the order of the queue is held from here until
        // what is taken is on the queue, and the taking is numbered.
        let mut order = relay().then(|| QUEUE_ORDER.lock().unwrap_or_else(|e| e.into_inner()));
        let sent_as = match order.as_mut() {
            Some(order) => {
                **order += 1;
                **order
            }
            None => 0,
        };
        let gathering = crate::timeline::span("copies in the card's memory: what changed");
        let dirty = crate::shadow::card_dirty(sent_as);
        gathering.end();
        if declared.is_empty() && dirty.is_empty() && looked.is_empty() {
            return None;
        }
        Some((CardTake { declared, looked, sent_as, dirty, whole: None, own: None }, order))
    }

    /// With [`split_send`]: [`Host::card_gather`], and then on this thread,
    /// before the submission is published, the copies declared for the first
    /// time get their hashes' buffers and the bytes going up are taken as
    /// they are now ([`send::take`]): the next submission's refreshes of the
    /// CPU sides do not reach them. The order of the queue is let go here;
    /// the numbers are given in publishing order, which is the sender's.
    fn card_take(&self, declared: &[Declared], picked: &crate::picked::Ranges) -> Option<CardTake> {
        // `prep_split`: gathered and taken, together.
        let _taking = crate::prepsplit::sub(crate::prepsplit::sub::CARD_TAKE);
        let (mut take, order) = self.card_gather(declared, picked)?;
        // (Not under CARD_WORK's lock, which the thread that sends holds while
        // it records: the work is made once, before any copy is the card's.)
        if !self.card_ready() {
            return None;
        }
        take.whole = Some(self.card_whole(&take.declared, &take.looked, &mut take.dirty));
        let taking = crate::timeline::span("copies in the card's memory: taken");
        take.own = Some(if send::own() { send::take(self, &take.dirty) } else { None });
        taking.end();
        drop(order);
        Some(take)
    }

    /// A copy whose shader writes are declared (or looked at) for the first
    /// time gets its bytes from before, whole: those copies, each also in
    /// `dirty`.
    fn card_whole(
        &self,
        declared: &[Declared],
        looked: &[crate::picked::Range],
        dirty: &mut Vec<(std::sync::Arc<crate::shadow::Shadow>, crate::shadow::DirtyRanges)>,
    ) -> Vec<std::sync::Arc<crate::shadow::Shadow>> {
        use std::sync::Arc;
        let mut whole: Vec<Arc<crate::shadow::Shadow>> = Vec::new();
        for shadow in declared.iter().map(|d| &d.0).chain(looked.iter().map(|l| &l.0)) {
            if shadow.card_make_before(|bytes| {
                // (Stale or not: every hash is made below, in this prelude;
                // a slice of a shared hash buffer is too.)
                let (before, _) = self.title_card_buffer(bytes)?;
                name(&before, || "title buffers on the card, hashes of their pieces".into());
                Some(before)
            }) {
                whole.push(shadow.clone());
                if !dirty.iter().any(|(s, _)| Arc::ptr_eq(s, shadow)) {
                    dirty.push((shadow.clone(), Default::default()));
                }
            }
        }
        whole
    }

    /// [`Host::card_before`]'s second part: the list that sends what was
    /// taken goes to the queue (`order`, if held, is let go once it is
    /// there), and the compare of the declared ranges is recorded. With
    /// [`split_send`] the thread that sends does it, `take` made by
    /// [`Host::card_take`] (its bytes taken already, `order` `None`).
    fn card_record(
        &self,
        take: CardTake,
        order: Option<std::sync::MutexGuard<'static, u64>>,
        flown: bool,
    ) -> Option<CardPlan> {
        use std::sync::Arc;
        let CardTake { declared, looked, sent_as, mut dirty, whole: taken_whole, own: taken_own } = take;
        let mut work = CARD_WORK.lock().unwrap_or_else(|e| e.into_inner());
        let work = work.as_mut()?;
        let batched = crate::perf::CARD_PASS_BATCH.on()
            && work.batched.get_or_init(|| match self.make_card_pipeline(true) {
                Ok(pipeline) => Some(pipeline),
                Err(error) => {
                    tracing::warn!(%error, "could not make the batched card passes; using single-range passes");
                    None
                }
            }).is_some();
        let pipeline = if batched { work.batched.get().and_then(Option::as_ref).unwrap() } else { &work.pipeline };
        // A copy whose shader writes are declared for the first time gets
        // its bytes from before, whole.
        let whole = match taken_whole {
            Some(whole) => whole,
            None => self.card_whole(&declared, &looked, &mut dirty),
        };
        let mut used: Vec<(bool, Prelude)> = Vec::new();
        let mut looks = None;
        // Each byte once, as the copy-back joins the declared ranges. The
        // results go behind those of plans still in the air.
        let mut ranges: Vec<CardRange> = Vec::new();
        let mut at = work.taken;
        // `VICTORY_FLIGHT_CAPTURE`: only for flights whose pieces the copy
        // queue fetches.
        let capturing = flown && flight::on() && !work.capture_failed;
        let capture_now = coarse_ms();
        for (shadow, decl_ranges) in &declared {
            let mut sorted = decl_ranges.clone();
            sorted.sort_unstable();
            let mut spans: Vec<(usize, usize)> = Vec::new();
            for (from, to) in sorted {
                match spans.last_mut() {
                    Some(last) if from <= last.1 => last.1 = last.1.max(to),
                    _ => spans.push((from, to)),
                }
            }
            let twin = shadow.card_sides().is_some_and(|(_, before, _)| before.is_some());
            // In `flight`'s class: every declared piece is compared (no lazy
            // pick), so that none is fetched unhashed.
            let capture_copy = capturing && twin && shadow.capture_wanted(capture_now);
            let lazy_copy = twin && lazy::on(shadow) && !capture_copy;
            let start = shadow.span().0 as usize;
            for (from, to) in spans {
                let Some(span) = shadow.card_span(from, to) else {
                    continue;
                };
                if lazy_copy {
                    // Only what `lazy` picks; the rest is left pending.
                    for (i0, i1) in lazy::select(shadow, &span) {
                        let (lo, hi) = (shadow.card_piece(&span, i0).0, shadow.card_piece(&span, i1 - 1).1);
                        if lo >= hi {
                            continue;
                        }
                        let span = shadow.card_run(lo, hi);
                        let compared = u64::from(at + span.pieces) * 4 <= work.differs.2;
                        ranges.push(CardRange {
                            shadow: shadow.clone(),
                            declared: (start + lo, start + hi),
                            span,
                            at,
                            compared,
                            picked: false,
                            lazy: true,
                            capture: false,
                        });
                        if compared {
                            at += span.pieces;
                        }
                    }
                    continue;
                }
                let compared = twin && u64::from(at + span.pieces) * 4 <= work.differs.2;
                ranges.push(CardRange {
                    shadow: shadow.clone(),
                    declared: (from, to),
                    span,
                    at,
                    compared,
                    picked: false,
                    lazy: false,
                    capture: capture_copy && compared,
                });
                if compared {
                    at += span.pieces;
                }
            }
        }
        // `lazy`: the pieces forced by a send and the sweep's next ones, of
        // the copies declared or sent up here.
        if lazy::min().is_some() {
            let mut copies: Vec<&Arc<crate::shadow::Shadow>> = Vec::new();
            for shadow in declared.iter().map(|d| &d.0).chain(dirty.iter().map(|d| &d.0)) {
                if lazy::on(shadow)
                    && shadow.card_sides().is_some_and(|(_, before, _)| before.is_some())
                    && !copies.iter().any(|s| Arc::ptr_eq(s, shadow))
                {
                    copies.push(shadow);
                }
            }
            for shadow in copies {
                let start = shadow.span().0 as usize;
                for span in lazy::sweep(shadow) {
                    let compared = u64::from(at + span.pieces) * 4 <= work.differs.2;
                    ranges.push(CardRange {
                        shadow: shadow.clone(),
                        declared: (start + span.from as usize, start + span.to as usize),
                        span,
                        at,
                        compared,
                        picked: false,
                        lazy: true,
                        capture: false,
                    });
                    if compared {
                        at += span.pieces;
                    }
                }
            }
        }
        for (shadow, from, len) in &looked {
            let twin = shadow.card_sides().is_some_and(|(_, before, _)| before.is_some());
            if let Some(span) = shadow.card_span(*from, from + len)
                && twin
                && u64::from(at + span.pieces) * 4 <= work.differs.2
            {
                ranges.push(CardRange {
                    shadow: shadow.clone(),
                    declared: (*from, from + len),
                    span,
                    at,
                    compared: true,
                    picked: true,
                    lazy: false,
                    capture: false,
                });
                at += span.pieces;
            }
        }
        work.taken = at;
        // The plan's room for what its compare captures: as many slots as
        // it compares pieces of the class, or what is left.
        let want: u32 = ranges.iter().filter(|r| r.capture).map(|r| r.span.pieces).sum();
        let capture = if want == 0 {
            None
        } else {
            if work.capture.is_none() {
                work.capture = self.make_capture_gear(work.differs.2);
                work.capture_failed = work.capture.is_none();
            }
            let taken = work.capture.as_mut().and_then(|gear| gear.alloc.reserve(want));
            match taken {
                Some(_) => flight::STATS[flight::PLANS].fetch_add(1, Ordering::Relaxed),
                None => flight::STATS[flight::NO_ROOM].fetch_add(1, Ordering::Relaxed),
            };
            taken
        };
        let gear = capture.and_then(|_| work.capture.as_ref());
        let sync_prelude = if !dirty.is_empty() {
            let Some(sync) = work.sync.pop().or_else(|| self.make_prelude()) else {
                fail(format_args!("no host list to bring host copies in the card's memory up to date"));
            };
            Some(sync)
        } else {
            None
        };
        let check_prelude = if ranges.iter().any(|r| r.compared) {
            let Some(check) = work.check.pop().or_else(|| self.make_prelude()) else {
                fail(format_args!("no host list for the compare of host copies in the card's memory"));
            };
            Some(check)
        } else {
            None
        };

        let record_sync = |sync: &Prelude, own: Option<&send::Own>, with_upcheck: bool| -> windows::core::Result<(ID3D12CommandList, Option<upcheck::Looks>)> {
            let (allocator, list) = sync;
            // SAFETY: the list's last run finished; live buffers, and the ranges lie in them.
            unsafe {
                allocator.Reset()?;
                list.Reset(allocator, None)?;
                let looks = with_upcheck.then(|| upcheck::record(self, list, &dirty)).flatten();
                // Every copy first, then one barrier call, then every
                // pass: a wait between each copy and its pass had the
                // card do them one after the other.
                let mut sent = Vec::new();
                let mut transitioned = Vec::new();
                if let Some(own) = own {
                    own.record(self, list, &dirty, |shadow| looks.as_ref().is_some_and(|l| l.hold(shadow)));
                }
                for (shadow, ranges) in &dirty {
                    let Some((staging, before, _)) = shadow.card_sides() else {
                        continue;
                    };
                    if own.is_none() {
                        for &(a, b) in ranges.iter() {
                            list.CopyBufferRegion(&shadow.buffer, a as u64, staging, a as u64, (b - a) as u64);
                        }
                    }
                    let bytes: u64 = ranges.iter().map(|&(a, b)| (b - a) as u64).sum();
                    crate::shadow::CARD_STATS[0].fetch_add(bytes, Ordering::Relaxed);
                    crate::shadow::CARD_STATS[1].fetch_add(ranges.len() as u64, Ordering::Relaxed);
                    #[cfg(feature = "diagnostics")]
                    traffic::moved(traffic::UP, shadow.span(), ranges.iter().copied());
                    if own.is_none() && before.is_some() && !ranges.is_empty() {
                        let raw = shadow.buffer.as_raw();
                        if !transitioned.contains(&raw) {
                            transitioned.push(raw);
                            sent.push(transition(
                                &shadow.buffer,
                                D3D12_RESOURCE_STATE_COPY_DEST,
                                D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
                            ));
                        }
                    }
                }
                if !sent.is_empty() {
                    list.ResourceBarrier(&sent);
                }
                pipeline.bind(list, &work.differs.0);
                for (shadow, ranges) in &dirty {
                    let (Some((_, Some(before), _)), size) = (shadow.card_sides(), shadow.card_hash_size()) else {
                        continue;
                    };
                    list.SetComputeRootShaderResourceView(1, shadow.buffer.GetGPUVirtualAddress());
                    list.SetComputeRootUnorderedAccessView(2, shadow.card_before_gpu().unwrap_or_else(|| before.GetGPUVirtualAddress()));
                    let joins = rehash_runs() || own.is_some();
                    let runs: Vec<crate::shadow::CardSpan> = if whole.iter().any(|s| Arc::ptr_eq(s, shadow)) {
                        vec![shadow.card_run(0, usize::MAX)]
                    } else {
                        let mut runs: Vec<crate::shadow::CardSpan> = Vec::new();
                        for run in ranges.iter().map(|&(a, b)| shadow.card_run(a, b)) {
                            match runs.last_mut() {
                                Some(last) if joins && (last.first, last.pieces) == (run.first, run.pieces) => last.to = last.to.max(run.to),
                                _ => runs.push(run),
                            }
                        }
                        runs
                    };
                    let runs = if joins { crate::shadow::joined_piece_runs(runs) } else { runs };
                    CARD_PASSES[0].fetch_add(runs.len() as u64, Ordering::Relaxed);
                    CARD_PASSES[1].fetch_add(runs.iter().map(|r| u64::from(r.pieces)).sum::<u64>(), Ordering::Relaxed);
                    for run in runs {
                        card_pass(list, &run, size as u32, 0, 0);
                    }
                }
                list.Close()?;
                Ok((list.cast()?, looks))
            }
        };

        let record_check = |check: &Prelude| -> windows::core::Result<ID3D12CommandList> {
            let (allocator, list) = check;
            // SAFETY: the list's last run finished (its submission was
            // waited for, and it came back after that); live buffers; the
            // compare's own root signature.
            unsafe {
                allocator.Reset()?;
                list.Reset(allocator, None)?;
                // `flight`: the plan's counter cleared, ordered ahead of its
                // passes by the barrier.
                let capture = capture.as_ref().zip(gear);
                if let Some((taken, gear)) = capture {
                    flight::capture_bind(list, gear, &work.differs.0);
                    flight::capture_clear(list, taken);
                }
                // What the submission's shaders wrote, first.
                list.ResourceBarrier(&[D3D12_RESOURCE_BARRIER {
                    Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
                    Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
                    Anonymous: D3D12_RESOURCE_BARRIER_0 {
                        UAV: std::mem::ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER {
                            pResource: std::mem::ManuallyDrop::new(None),
                        }),
                    },
                }]);
                pipeline.bind(list, &work.differs.0);
                let mut capture_bound = false;
                for group in ranges.chunk_by(|a, b| {
                    batched
                        && std::sync::Arc::ptr_eq(&a.shadow, &b.shadow)
                        && a.picked == b.picked
                        && a.lazy == b.lazy
                        && a.capture == b.capture
                }) {
                    let mut compared = group.iter().filter(|r| r.compared).peekable();
                    let Some(first) = compared.peek() else {
                        continue;
                    };
                    let shadow = &first.shadow;
                    let Some((_, Some(before), _)) = shadow.card_sides() else {
                        continue;
                    };
                    // A copy in `flight`'s class, with room: compared and
                    // captured, a pass per range (not batched).
                    if let Some((taken, gear)) = capture.filter(|_| first.capture) {
                        if !capture_bound {
                            flight::capture_bind(list, gear, &work.differs.0);
                            capture_bound = true;
                        }
                        list.SetComputeRootShaderResourceView(1, shadow.buffer.GetGPUVirtualAddress());
                        list.SetComputeRootUnorderedAccessView(2, before.GetGPUVirtualAddress());
                        let size = shadow.card_hash_size() as u32;
                        for r in compared {
                            flight::capture_pass(list, &r.span, size, r.at, 2, taken);
                            CARD_PASSES[2].fetch_add(u64::from(r.span.pieces.div_ceil(D3D12_CS_DISPATCH_MAX_THREAD_GROUPS_PER_DIMENSION)), Ordering::Relaxed);
                        }
                        continue;
                    }
                    if capture_bound {
                        pipeline.bind(list, &work.differs.0);
                        capture_bound = false;
                    }
                    list.SetComputeRootShaderResourceView(1, shadow.buffer.GetGPUVirtualAddress());
                    list.SetComputeRootUnorderedAccessView(2, shadow.card_before_gpu().unwrap_or_else(|| before.GetGPUVirtualAddress()));
                    // Looked-at ranges keep their hashes for the next declared write.
                    let mode = if first.lazy || flown && !first.picked { 2 } else { 1 };
                    let passes = record_card_passes(
                        list, compared.map(|r| (&r.span, r.at)), shadow.card_hash_size() as u32, mode, batched,
                    );
                    CARD_PASSES[2].fetch_add(passes, Ordering::Relaxed);
                }
                list.Close()?;
                list.cast()
            }
        };
        let (own, check_cmd) = if taken_own.is_some() || upcheck::on() || !crate::perf::send_overlap() {
            // Diagnostics path: keep `upcheck::record` before `own.record` on the submitting thread.
            // (With [`split_send`] the bytes were taken before publishing.)
            let own = match taken_own {
                Some(own) => own,
                None => {
                    let taking = crate::timeline::span("copies in the card's memory: taken");
                    let own = if send::own() { send::take(self, &dirty) } else { None };
                    taking.end();
                    own
                }
            };
            if let Some(sync) = sync_prelude {
                let _recording = crate::timeline::span("copies in the card's memory: the list");
                match record_sync(&sync, own.as_ref(), upcheck::on()) {
                    // SAFETY: closed list; live queue.
                    Ok((cmd, recorded_looks)) => {
                        looks = recorded_looks;
                        unsafe { self.queue.ExecuteCommandLists(&[Some(cmd)]) };
                    }
                    Err(e) => fail(format_args!("host copies in the card's memory could not be brought up to date ({e})")),
                }
                used.push((false, sync));
            }
            drop(order);
            let check_cmd = check_prelude.map(|check| {
                let cmd = match record_check(&check) {
                    Ok(list) => list,
                    Err(e) => fail(format_args!("the compare of host copies in the card's memory could not be recorded ({e})")),
                };
                used.push((true, check));
                cmd
            });
            (own, check_cmd)
        } else {
            // Prepare upload buffer layout, then overlap upload copies/scatters
            // with D3D12 recording of both `sync` and `check` command lists.
            let taking = crate::timeline::span("copies in the card's memory: taken");
            let prepared = if send::own() { send::prepare(self, &dirty, true) } else { None };
            let send_jobs = prepared.as_ref().map_or(0, send::Prepared::job_count);
            let sync_idx = sync_prelude.is_some().then_some(0usize);
            let check_idx = check_prelude.is_some().then_some(usize::from(sync_prelude.is_some()));
            let send_base = usize::from(sync_prelude.is_some()) + usize::from(check_prelude.is_some());
            let total_jobs = send_base + send_jobs;
            let sync_res: Mutex<Option<windows::core::Result<ID3D12CommandList>>> = Mutex::new(None);
            let check_res: Mutex<Option<windows::core::Result<ID3D12CommandList>>> = Mutex::new(None);
            let send_end_us = std::sync::atomic::AtomicU64::new(0);
            struct CardJobs<'a, FS, FC> {
                sync: &'a Option<Prelude>,
                check: &'a Option<Prelude>,
                prepared: &'a Option<send::Prepared<'a>>,
                record_sync: FS,
                record_check: FC,
                sync_res: &'a Mutex<Option<windows::core::Result<ID3D12CommandList>>>,
                check_res: &'a Mutex<Option<windows::core::Result<ID3D12CommandList>>>,
                send_end_us: &'a std::sync::atomic::AtomicU64,
                sync_idx: Option<usize>,
                check_idx: Option<usize>,
                send_base: usize,
            }
            // SAFETY: `sync` and `check` are distinct free-threaded D3D12 lists
            // executed by unique job indices; `prepared` fills disjoint upload
            // memory ranges while `record_sync` only reads `memory.buffer` COM handle.
            unsafe impl<FS, FC> Sync for CardJobs<'_, FS, FC> {}
            impl<FS, FC> CardJobs<'_, FS, FC>
            where
                FS: Fn(&Prelude, Option<&send::Own>, bool) -> windows::core::Result<(ID3D12CommandList, Option<upcheck::Looks>)>,
                FC: Fn(&Prelude) -> windows::core::Result<ID3D12CommandList>,
            {
                fn run(&self, i: usize) {
                    if Some(i) == self.sync_idx {
                        if let Some(sync) = self.sync {
                            let res = (self.record_sync)(sync, self.prepared.as_ref().map(send::Prepared::own), false)
                                .map(|(cmd, _)| cmd);
                            *self.sync_res.lock().unwrap_or_else(|e| e.into_inner()) = Some(res);
                        }
                    } else if Some(i) == self.check_idx {
                        if let Some(check) = self.check {
                            let res = (self.record_check)(check);
                            *self.check_res.lock().unwrap_or_else(|e| e.into_inner()) = Some(res);
                        }
                    } else if let Some(prepared) = self.prepared {
                        prepared.run_job(i - self.send_base);
                        self.send_end_us.fetch_max(prepared.elapsed_us(), Ordering::Relaxed);
                    }
                }
            }
            let jobs = CardJobs {
                sync: &sync_prelude,
                check: &check_prelude,
                prepared: &prepared,
                record_sync,
                record_check,
                sync_res: &sync_res,
                check_res: &check_res,
                send_end_us: &send_end_us,
                sync_idx,
                check_idx,
                send_base,
            };
            if total_jobs > 1 {
                crate::land::each_under(total_jobs, &|i| jobs.run(i));
            } else if total_jobs == 1 {
                jobs.run(0);
            }
            taking.end();
            let recorded_us = send_end_us.into_inner();
            let own = prepared.map(|p| {
                let elapsed = if send_jobs > 0 { recorded_us } else { p.elapsed_us() };
                p.finish(elapsed)
            });
            if let Some(sync) = sync_prelude {
                match sync_res.into_inner().unwrap_or_else(|e| e.into_inner()) {
                    // SAFETY: closed list and all upload bytes flushed before `each_under` returned.
                    Some(Ok(cmd)) => unsafe { self.queue.ExecuteCommandLists(&[Some(cmd)]) },
                    Some(Err(e)) => fail(format_args!("host copies in the card's memory could not be brought up to date ({e})")),
                    None => fail(format_args!("host copies in the card's memory sync list did not run")),
                }
                used.push((false, sync));
            }
            drop(order);
            let check_cmd = check_prelude.map(|check| {
                let cmd = match check_res.into_inner().unwrap_or_else(|e| e.into_inner()) {
                    Some(Ok(list)) => list,
                    Some(Err(e)) => fail(format_args!("the compare of host copies in the card's memory could not be recorded ({e})")),
                    None => fail(format_args!("the compare of host copies in the card's memory did not run")),
                };
                used.push((true, check));
                cmd
            });
            (own, check_cmd)
        };
        let plan = CardPlan {
            ranges,
            check: check_cmd,
            _synced: dirty.into_iter().map(|(shadow, _)| shadow).collect(),
            lists: used,
            sent_as,
            looks,
            sends: own.map(send::Own::memory),
            capture,
        };
        work.out += 1;
        Some(plan)
    }

    /// With [`relay`]: whether the compare's result area is half taken by
    /// plans in the air. It starts from the beginning only when no plan is
    /// out, so the caller lets the flights land first.
    fn card_results_low(&self) -> bool {
        CARD_WORK
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .is_some_and(|work| u64::from(work.taken) * 8 > work.differs.2)
    }

    /// The plan's submission has run and its results were read
    /// ([`Host::card_back`]): its lists are free for the next plan. Called
    /// when nothing of ours is on the card, so the compare's results start
    /// from the beginning again.
    fn card_done(&self, plan: CardPlan) {
        if let Some(looks) = plan.looks {
            looks.read();
        }
        if let Some(memory) = plan.sends {
            send::give_back(memory);
        }
        let mut work = CARD_WORK.lock().unwrap_or_else(|e| e.into_inner());
        let Some(work) = work.as_mut() else {
            return;
        };
        for (check, list) in plan.lists {
            if check { work.check.push(list) } else { work.sync.push(list) }
        }
        // `flight`: the landing has merged, its slots are free.
        if let (Some(taken), Some(gear)) = (plan.capture, work.capture.as_mut()) {
            gear.alloc.release(taken.id);
        }
        work.out = work.out.saturating_sub(1);
        // With the relay other plans may be on the card, their results
        // not read yet: the area starts again only when none is out.
        if !relay() || work.out == 0 {
            work.taken = 0;
        }
    }

    /// The relay's own list, fence, event for [`Host::relay_card_back`].
    fn make_relay_fetch(&self) -> Option<RelayFetch> {
        // SAFETY: plain object creation.
        let copying = relay_copy().then(|| unsafe {
            (|| -> windows::core::Result<(Prelude, ID3D12CommandQueue)> {
                let allocator: ID3D12CommandAllocator = self.device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_COPY)?;
                let list: ID3D12GraphicsCommandList =
                    self.device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_COPY, &allocator, None)?;
                list.Close()?;
                let queue: ID3D12CommandQueue = self.device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                    Type: D3D12_COMMAND_LIST_TYPE_COPY,
                    Priority: D3D12_COMMAND_QUEUE_PRIORITY_HIGH.0,
                    ..Default::default()
                })?;
                Ok(((allocator, list), queue))
            })()
        });
        let (list, queue) = match copying {
            Some(Ok((list, queue))) => (list, Some(queue)),
            Some(Err(e)) => {
                tracing::warn!(error = %e, "no copy queue: what shaders wrote to the card's memory is fetched on the drawing queue");
                (self.make_prelude()?, None)
            }
            None => (self.make_prelude()?, None),
        };
        // (For [`split_send`]: set once, before the first submission could be
        // published; never back.)
        RELAY_FETCH_COPY.store(if queue.is_some() { 1 } else { 2 }, Ordering::Release);
        // SAFETY: plain objects of our own.
        unsafe {
            let fence: ID3D12Fence = self.device.CreateFence(0, D3D12_FENCE_FLAG_NONE).ok()?;
            let event = CreateEventW(None, false, false, None).ok()?;
            Some(RelayFetch {
                list,
                queue,
                fence,
                event,
                sent: 0,
                buffer: None,
                suspects: torn::Suspects::default(),
                had: crate::land::Had::default(),
            })
        }
    }

    /// [`relay`], on the thread that lands flights: for the plans of the
    /// flights being landed (the card has run them), the pieces their
    /// compares flagged are fetched, once each, with a list and a wait of
    /// this thread's own, and what shaders wrote in them goes into title
    /// memory (`Shadow::card_merge_relay`). As [`Host::card_back`], but:
    /// no submission lock; a piece flagged under one range of a plan is
    /// fetched under all ([`flagged_pieces`]); the fetch runs behind
    /// whatever was sent meanwhile, so it may bring a later flight's
    /// bytes, which that flight's landing then finds merged already; and
    /// nothing is sent back up. `plans` come with the value signalled behind
    /// their flight. `meanwhile` is called while the fetch is on its way, if
    /// there is one.
    fn relay_card_back(&self, plans: &[(&CardPlan, u64)], fetch: &mut Option<RelayFetch>, meanwhile: &mut dyn FnMut()) {
        use crate::land;
        let gathering = std::time::Instant::now();
        let (differs, gear) = {
            let work = CARD_WORK.lock().unwrap_or_else(|e| e.into_inner());
            let gear = work.as_ref().and_then(|w| w.capture.as_ref());
            (
                work.as_ref().map(|work| (work.differs.1, (work.differs.2 / 4) as usize)),
                gear.map(|g| (g.captured.1, (g.captured.2 / 4) as usize, g.arena.clone())),
            )
        };
        // `flight`: of each piece, the capture to fetch it from.
        let capturing = gear.is_some() && plans.iter().any(|p| p.0.capture.is_some());
        let mut sources = flight::Sources::default();
        let mut class: std::collections::HashSet<torn::Piece> = std::collections::HashSet::new();
        let mut shrinks: Vec<(u64, u32)> = Vec::new();
        let mut pieces: Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize, u64)> = Vec::new();
        let mut total = 0u64;
        if let (Some(fetch), Some(first)) = (fetch.as_mut(), plans.iter().map(|p| p.1).min()) {
            fetch.had.landing(first);
        }
        // SAFETY: the mapping of the results. The compares of these plans
        // have run, and their dwords are given to no other plan before these
        // are done with (`card_done`).
        let differs = differs.map(|(differs, dwords)| unsafe { std::slice::from_raw_parts(differs as *const u32, dwords) });
        if let Some(differs) = differs {
            // Pieces caught while a later flight was at them (`torn`).
            let suspects = fetch.as_ref().map(|f| &f.suspects);
            let mut seen = std::collections::HashSet::new();
            for &(plan, behind) in plans {
                plan.picked_found(differs);
                plan.lazy_found(differs);
                let flags: Vec<(usize, u32, bool)> = plan
                    .ranges
                    .iter()
                    .filter(|r| !r.picked)
                    .flat_map(|r| {
                        (0..r.span.pieces).map(move |p| {
                            let flagged = !r.compared || differs.get((r.at + p) as usize).is_none_or(|&d| torn::flagged(d));
                            let wanted = suspects.map_or(flagged, |s| s.wanted((r.shadow.id(), r.span.first + p), flagged));
                            (std::sync::Arc::as_ptr(&r.shadow) as usize, r.span.first + p, wanted)
                        })
                    })
                    .collect();
                let fetched = flagged_pieces(&flags);
                if let Some((captured, dwords, _)) = gear.as_ref().filter(|_| capturing) {
                    // SAFETY: the mapping of the capture's results, as
                    // `differs` (the same dwords, given out with them).
                    let captured = unsafe { std::slice::from_raw_parts(*captured as *const u32, *dwords) };
                    let mut used = 0u32;
                    for r in plan.ranges.iter().filter(|r| !r.picked) {
                        for p in 0..r.span.pieces {
                            let piece = (r.shadow.id(), r.span.first + p);
                            let flagged = !r.compared || differs.get((r.at + p) as usize).is_none_or(|&d| torn::flagged(d));
                            let seen = match plan.capture.filter(|_| r.capture && r.compared) {
                                Some(taken) => match captured.get((r.at + p) as usize).copied().unwrap_or(0) {
                                    0 if flagged => {
                                        flight::STATS[flight::OVERFLOW].fetch_add(1, Ordering::Relaxed);
                                        flight::Seen::Changed
                                    }
                                    0 => flight::Seen::Same,
                                    slot => {
                                        used = used.max(slot.saturating_sub(taken.base));
                                        flight::Seen::Captured(slot - 1)
                                    }
                                },
                                None if flagged => flight::Seen::Changed,
                                None => flight::Seen::Same,
                            };
                            if r.capture {
                                class.insert(piece);
                            }
                            sources.see(piece, plan.sent_as, seen);
                        }
                    }
                    if let Some(taken) = plan.capture {
                        shrinks.push((taken.id, used));
                    }
                }
                for r in plan.ranges.iter().filter(|r| !r.picked) {
                    let copy = std::sync::Arc::as_ptr(&r.shadow) as usize;
                    if upcheck::on() {
                        upcheck::declared(r.shadow.id(), r.span.from as usize, r.span.to as usize);
                    }
                    for p in 0..r.span.pieces {
                        if fetched.binary_search(&(copy, r.span.first + p)).is_err() {
                            continue;
                        }
                        let (lo, hi) = r.shadow.card_piece(&r.span, p);
                        if r.compared && crate::watch::card_flag_tracking_on() {
                            crate::watch::census_note_card_flagged(r.shadow.span().0 as usize + lo, hi.saturating_sub(lo));
                        }
                        if land_never(&r.shadow, lo, hi) || attr_skipped(&r.shadow, lo, hi) {
                            continue;
                        }
                        if lo < hi && !seen.contains(&(copy, lo, hi)) {
                            let key = (r.shadow.id(), r.shadow.span().0 as usize + lo, hi - lo);
                            if fetch.as_ref().is_some_and(|f| f.had.holds(behind, key)) {
                                land::count(land::stat::HAD, 1);
                                land::count(land::stat::HAD_BYTES, (hi - lo) as u64);
                                if land::skip_on() {
                                    continue;
                                }
                            }
                            if upcheck::on() {
                                upcheck::fetched(r.shadow.id(), lo);
                            }
                            seen.insert((copy, lo, hi));
                            pieces.push((r.shadow.clone(), lo, hi, total));
                            total += (hi - lo) as u64;
                        }
                    }
                    crate::shadow::CARD_STATS[2].fetch_add(u64::from(r.span.pieces), Ordering::Relaxed);
                }
            }
        }
        if land::on() {
            // In the order they are landed, each byte of a copy once.
            let keys: Vec<land::Piece> =
                pieces.iter().map(|(shadow, lo, hi, _)| (shadow.id(), shadow.span().0 as usize + lo, hi - lo)).collect();
            total = 0;
            pieces = land::ordered(&keys)
                .into_iter()
                .map(|(i, title, len)| {
                    let shadow = &pieces[i].0;
                    let lo = title - shadow.span().0 as usize;
                    let at = total;
                    total += len as u64;
                    (shadow.clone(), lo, lo + len, at)
                })
                .collect();
        }
        land::spent(land::stat::GATHER, gathering);
        if fetch.is_none() {
            *fetch = self.make_relay_fetch();
        }
        // On the copy queue a later flight may be at a piece while it is
        // fetched: the pieces come down whole, to be hashed.
        let check = (torn::on() && fetch.as_ref().is_some_and(|f| f.queue.is_some()))
            .then(|| torn::Check::new(plans.iter().map(|p| p.0), differs.unwrap_or_default(), &mut pieces));
        if let Some(check) = &check {
            total = check.total;
        }
        #[cfg(feature = "diagnostics")]
        for (shadow, lo, hi, _) in &pieces {
            traffic::moved(traffic::FETCHED, shadow.span(), std::iter::once((*lo, *hi)));
        }
        // The sends these flights ran behind, all a fetch on the copy queue
        // is known to have run behind.
        let behind = plans.iter().map(|p| p.0.sent_as).max().unwrap_or(0);
        // `flight`: the compares have run; what they did not take of their
        // room is free. Of what is copied down, where each comes from; of
        // what is merged, the sends it ran behind.
        if !shrinks.is_empty()
            && let Some(gear) = CARD_WORK.lock().unwrap_or_else(|e| e.into_inner()).as_mut().and_then(|w| w.capture.as_mut())
        {
            for (id, used) in shrinks {
                gear.alloc.shrink(id, used);
            }
        }
        let (copied_from, merged_after): (Vec<(Option<u64>, u64)>, Vec<u64>) = if capturing && !sources.is_empty() {
            let copies = check.as_ref().map_or(&pieces, |c| &c.copies);
            // Of each part copied down: its piece, the piece's hashed start, the part's.
            let parts: Vec<(u64, u32, usize, usize)> = copies
                .iter()
                .enumerate()
                .map(|(i, (shadow, lo, _, _))| {
                    let piece = check.as_ref().map_or_else(|| (shadow.id(), shadow.card_piece_of(*lo)), |c| c.piece(i));
                    (piece.0, piece.1, shadow.card_hashed(piece.1).0, *lo)
                })
                .collect();
            let from = flight::sourced(parts.iter().copied(), &sources, behind);
            for (i, (((_, lo, hi, _), (arena, _)), part)) in copies.iter().zip(&from).zip(&parts).enumerate() {
                if arena.is_some() {
                    flight::STATS[flight::PIECES].fetch_add(1, Ordering::Relaxed);
                    flight::STATS[flight::BYTES].fetch_add((hi - lo) as u64, Ordering::Relaxed);
                    if let Some(check) = &check {
                        check.exact(i);
                    }
                } else if class.contains(&(part.0, part.1)) {
                    flight::STATS[flight::LIVE].fetch_add(1, Ordering::Relaxed);
                }
            }
            let after = pieces
                .iter()
                .map(|(shadow, lo, _, _)| sources.of((shadow.id(), shadow.card_piece_of(*lo))).map_or(behind, |(_, sent_as)| sent_as))
                .collect();
            (from, after)
        } else {
            if capturing {
                flight::STATS[flight::LIVE].fetch_add(
                    pieces.iter().filter(|(shadow, lo, _, _)| class.contains(&(shadow.id(), shadow.card_piece_of(*lo)))).count() as u64,
                    Ordering::Relaxed,
                );
            }
            (Vec::new(), Vec::new())
        };
        let arena = gear.map(|g| g.2);
        if pieces.is_empty() {
            // Nothing to fetch: every send so far is older than the next
            // fetch, if that goes to the queue the sends went to.
            let after = match fetch.as_ref().is_some_and(|f| f.queue.is_some()) {
                true => behind,
                false => *QUEUE_ORDER.lock().unwrap_or_else(|e| e.into_inner()),
            };
            crate::shadow::relay_fetched(after);
            return;
        }
        let Some(f) = fetch.as_mut() else {
            fail(format_args!("no list, fence or event to fetch what shaders wrote to the card's memory (VICTORY_RELAY=1)"));
        };
        if f.buffer.as_ref().is_none_or(|b| b.2 < total) {
            // The old one, too small, is let go first: its memory may be
            // what the new one needs (the last fetch on it was waited for).
            f.buffer = None;
            f.buffer = self.fetch_buffer(total);
        }
        let Some((buffer, data, _)) = f.buffer.clone() else {
            if !crate::fetchmem::on() {
                fail(format_args!("no memory to fetch what shaders wrote to the card's memory ({total} bytes, VICTORY_RELAY=1)"));
            }
            // Not fatal: the pieces stay as they were in title memory until
            // a later fetch of them, and the sends so far are older than that
            // fetch, as when there is nothing to fetch.
            crate::fetchmem::skipped("relay", total, pieces.len());
            let after = match f.queue.is_some() {
                true => behind,
                false => *QUEUE_ORDER.lock().unwrap_or_else(|e| e.into_inner()),
            };
            crate::shadow::relay_fetched(after);
            return;
        };
        f.sent += 1;
        let ((allocator, list), fence, event, sent) = (f.list.clone(), f.fence.clone(), f.event, f.sent);
        let copy_queue = f.queue.clone();
        let waiting = std::time::Instant::now();
        // The flights the fetch runs behind: those in the line by now have
        // been given to the queue. On the copy queue, those landed here.
        let ahead = match copy_queue {
            Some(_) => 0,
            None => line().target,
        };
        // SAFETY: the list's last run was waited for by this thread; live
        // buffers (the copies are held by the plans); the fence and the
        // event are this thread's.
        let ran = unsafe {
            (|| -> windows::core::Result<u64> {
                allocator.Reset()?;
                list.Reset(&allocator, None)?;
                for (i, (shadow, lo, hi, at)) in check.as_ref().map_or(&pieces, |c| &c.copies).iter().enumerate() {
                    // `flight`: from the slot the piece was captured into at
                    // its flight's end, else from the live side.
                    if let (Some((Some(offset), _)), Some(arena)) = (copied_from.get(i), arena.as_ref()) {
                        list.CopyBufferRegion(&buffer, *at, arena, *offset, (*hi - *lo) as u64);
                        continue;
                    }
                    list.CopyBufferRegion(&buffer, *at, &shadow.buffer, *lo as u64, (*hi - *lo) as u64);
                }
                list.Close()?;
                let lists = [Some(list.cast::<ID3D12CommandList>()?)];
                let _fetching = crate::timeline::span("landing: fetching pieces");
                if let Some(queue) = &copy_queue {
                    queue.ExecuteCommandLists(&lists);
                    queue.Signal(&fence, sent)?;
                    meanwhile();
                    fence.SetEventOnCompletion(sent, event)?;
                    #[cfg(feature = "diagnostics")]
                    let _card = crate::timeline::card_wait(None);
                    WaitForSingleObject(event, INFINITE);
                    return Ok(behind);
                }
                // In the order of the queue: the sends of title bytes so
                // far are ahead of this fetch, every later one behind it.
                let order = QUEUE_ORDER.lock().unwrap_or_else(|e| e.into_inner());
                self.queue.ExecuteCommandLists(&lists);
                let after = *order;
                drop(order);
                self.card_sent();
                self.queue.Signal(&fence, sent)?;
                meanwhile();
                fence.SetEventOnCompletion(sent, event)?;
                #[cfg(feature = "diagnostics")]
                let _card = crate::timeline::card_wait(None);
                WaitForSingleObject(event, INFINITE);
                Ok(after)
            })()
        };
        let after = match ran {
            Ok(after) => after,
            Err(e) => fail(format_args!("what shaders wrote to the card's memory could not be fetched ({e}, VICTORY_RELAY=1)")),
        };
        let us = waiting.elapsed().as_micros() as u64;
        RELAY_STATS[3].fetch_add(us, Ordering::Relaxed);
        {
            use crate::shadow::CARD_STATS;
            CARD_STATS[3].fetch_add(pieces.len() as u64, Ordering::Relaxed);
            CARD_STATS[4].fetch_add(total, Ordering::Relaxed);
            CARD_STATS[5].fetch_add(1, Ordering::Relaxed);
            CARD_STATS[6].fetch_add(us, Ordering::Relaxed);
        }
        COPY_BACK_WAIT[0].fetch_add(us, Ordering::Relaxed);
        COPY_BACK_WAIT[1].fetch_add(total, Ordering::Relaxed);
        if crate::allocclass::verifying() {
            // SAFETY: the mapping of the fetched bytes, `total` of them; the
            // copy into it has run.
            attr_verify(pieces.iter().map(|(shadow, lo, hi, at)| {
                (&**shadow, *lo, *hi, unsafe { std::slice::from_raw_parts((data + *at as usize) as *const u8, hi - lo) })
            }));
        }
        let merging = std::time::Instant::now();
        let _merging = crate::timeline::span("landing: merging fetched pieces");
        let mut written = 0;
        if land::on() {
            let titles: Vec<(usize, usize)> =
                pieces.iter().map(|(shadow, lo, hi, _)| (shadow.span().0 as usize + lo, hi - lo)).collect();
            let jobs = land::jobs(&titles);
            let put = std::sync::atomic::AtomicU64::new(0);
            land::each(jobs.len(), &|j| {
                let working = std::time::Instant::now();
                if let Some(check) = &check {
                    for i in jobs[j].clone() {
                        // SAFETY: as below.
                        unsafe { check.look(i, data) };
                    }
                }
                let mut notes = land::Notes::default();
                if merged_after.is_empty() {
                    for run in pieces[jobs[j].clone()].chunk_by(|a, b| std::sync::Arc::ptr_eq(&a.0, &b.0)) {
                        let addressed: Vec<(usize, usize, usize)> =
                            run.iter().map(|(_, lo, hi, at)| (*lo, *hi, data + *at as usize)).collect();
                        // SAFETY: the mapping of the fetched bytes, `total` of
                        // them; the copy into it has run, and the next waits
                        // for this call.
                        put.fetch_add(unsafe { run[0].0.land_card(&addressed, after, &mut notes) }, Ordering::Relaxed);
                    }
                } else {
                    // `flight`: a run per copy and per sends merged behind.
                    let job: Vec<usize> = jobs[j].clone().collect();
                    for run in job.chunk_by(|&a, &b| std::sync::Arc::ptr_eq(&pieces[a].0, &pieces[b].0) && merged_after[a] == merged_after[b]) {
                        let addressed: Vec<(usize, usize, usize)> =
                            run.iter().map(|&i| (pieces[i].1, pieces[i].2, data + pieces[i].3 as usize)).collect();
                        // SAFETY: as above.
                        put.fetch_add(unsafe { pieces[run[0]].0.land_card(&addressed, merged_after[run[0]], &mut notes) }, Ordering::Relaxed);
                    }
                }
                notes.flush();
                land::spent(land::stat::CARD_ALL, working);
            });
            land::count(land::stat::JOBS, jobs.len() as u64);
            written = put.into_inner();
        } else {
            let mut title = Vec::new();
            for (i, (shadow, lo, hi, at)) in pieces.iter().enumerate() {
                if let Some(check) = &check {
                    // SAFETY: as below.
                    unsafe { check.look(i, data) };
                }
                // SAFETY: the mapping of the fetched bytes, `total` of them;
                // the copy into it has run.
                let gpu = unsafe { std::slice::from_raw_parts((data + *at as usize) as *const u8, hi - lo) };
                let after = merged_after.get(i).copied().unwrap_or(after);
                let merged = shadow.card_merge_relay(*lo, gpu, after, &mut title);
                shadow.walls_merged(gpu.len(), merged);
                written += merged as u64;
            }
        }
        land::spent(land::stat::CARD, merging);
        COPY_BACK[1].fetch_add(written, Ordering::Relaxed);
        if let Some(f) = fetch.as_mut() {
            if let Some(check) = &check {
                check.done(&mut f.suspects);
            }
            f.had.fetched(
                ahead,
                pieces.iter().map(|(shadow, lo, hi, _)| (shadow.id(), shadow.span().0 as usize + lo, hi - lo)),
            );
        }
        // Sends up to `after` are of no use to any later merge.
        crate::shadow::relay_fetched(after);
    }

    /// [`relay`], on the thread that lands flights: `items` are the first
    /// things of the line, flights the card has run and what follows them.
    /// What their shaders wrote goes into title memory (copies in the
    /// card's memory first, then the others, each byte once whichever
    /// flights declared it); then every flight's ranges are done with;
    /// then, in the line's order, each flight's read-backs, its
    /// bottom-of-pipe writes and the fence signals behind it. Title memory
    /// is complete before the title is told anything.
    fn relay_land(&self, items: Vec<Late>, fetch: &mut Option<RelayFetch>) {
        let landing = std::time::Instant::now();
        let mut stage = crate::timeline::span("landing: what is to be looked through");
        {
            let flights: Vec<&Flight> = items
                .iter()
                .filter_map(|l| match l {
                    Late::Run(flight) => Some(flight),
                    _ => None,
                })
                .collect();
            if !flights.is_empty() {
                // `stretch_route` L: per copy, the oldest flight of this
                // landing that declared it (switch off: not looked at).
                let _route = crate::stretchroute::Landing::begin(|| {
                    flights.iter().flat_map(|f| f.back.iter().map(move |(shadow, _)| (shadow.id(), f.number))).collect::<Vec<_>>()
                });
                // SAFETY: a plain query.
                if unsafe { self.device.GetDeviceRemovedReason() }.is_err() {
                    let runs: Vec<&HostList> = flights.iter().flat_map(|f| f.order.iter().map(|&i| f.lists[i].host())).collect();
                    fail(format_args!(
                        "host GPU device removed after {} submissions sent ahead (VICTORY_RELAY=1) of {} lists{}{}",
                        flights.len(),
                        runs.len(),
                        self.removal_data(&runs),
                        last_notes(&runs)
                    ));
                }
                let plans: Vec<(&CardPlan, u64)> = flights.iter().filter_map(|f| Some((f.card.as_ref()?, f.fence))).collect();
                // (Each byte once: the ranges are joined.)
                let mut back: Vec<Declared> = Vec::new();
                for flight in &flights {
                    for (shadow, ranges) in flight.back.iter().filter(|(shadow, _)| !shadow.carded()) {
                        match back.iter_mut().find(|(s, _)| std::sync::Arc::ptr_eq(s, shadow)) {
                            Some((_, all)) => all.extend_from_slice(ranges),
                            None => back.push((shadow.clone(), ranges.clone())),
                        }
                    }
                }
                let mut hand_back = relay_hand_back(&back);
                stage.next("landing: copies in the card's memory");
                self.relay_card_back(&plans, fetch, &mut || {
                    if crate::land::on() {
                        let _looking = crate::timeline::span("landing: looking through copies, beside the fetch");
                        hand_back.look(crate::land::stat::SCAN_BESIDE);
                    }
                });
                stage.next("landing: copies in the PC's memory");
                hand_back.merge();
                stage.next("landing: ranges done with");
                let finishing = std::time::Instant::now();
                // Only now, and flight by flight: a range another flight
                // in the air declared too stays closed to refreshes.
                for flight in &flights {
                    for (shadow, ranges) in &flight.back {
                        shadow.copy_back_done(ranges);
                    }
                }
                crate::land::spent(crate::land::stat::DONE, finishing);
                COPY_BACK[0].fetch_add(landing.elapsed().as_micros() as u64, Ordering::Relaxed);
                RELAY_STATS[0].fetch_add(1, Ordering::Relaxed);
                RELAY_STATS[1].fetch_add(flights.len() as u64, Ordering::Relaxed);
            }
        }
        // In the order given: what tells the title the card is done.
        stage.next("landing: read-backs, telling the title");
        let mut last = 0;
        let mut landed = Vec::new();
        let mut telling = std::time::Instant::now();
        for item in items {
            telling = match item {
                Late::Run(mut flight) => {
                    last = flight.number;
                    read_backs_flight(&flight.lists, &flight.order);
                    if let Some(card) = flight.card {
                        self.card_done(card);
                    }
                    if let Some(own) = flight.own {
                        own.landed();
                    }
                    let giving_back = burial::tables_began();
                    for detached in &mut flight.lists {
                        detached.release_tables();
                        detached.release_scratch();
                    }
                    burial::tables_spent(flight.lists.len(), giving_back);
                    landed.push((flight.lists, flight.order));
                    crate::land::spent(crate::land::stat::READ_BACKS, telling)
                }
                Late::Write(at, what, bytes) => {
                    what.write(at as *mut u8, bytes);
                    crate::land::spent(crate::land::stat::TOLD, telling)
                }
                Late::Signal(fence, value) => {
                    crate::fence::set(fence as crate::object::This, value);
                    crate::land::spent(crate::land::stat::TOLD, telling)
                }
            };
        }
        if last > 0 {
            FINISHED.store(last, Ordering::Release);
            bury(last, burial::RELAY);
        }
        stage.next("landing: the rest");
        self.log_messages();
        crate::land::spent(crate::land::stat::REST, telling);
        RELAY_STATS[4].fetch_add(landing.elapsed().as_micros() as u64, Ordering::Relaxed);
        {
            let mut line = line();
            let Line {
                line: items,
                written,
                narrow,
                lists,
                settling,
                poke,
                landed: kept,
                in_hand,
                landing,
                by_copy,
                landed_items,
                taking,
                ..
            } = &mut *line;
            kept.extend(landed);
            *landed_items += std::mem::take(taking);
            crate::throttle::probe::landed(*landed_items);
            in_hand.clear();
            landing.clear();
            // What is still in the air, from the flights that are.
            written.clear();
            by_copy.clear();
            line_moved();
            landing_done();
            narrow.clear();
            *lists = 0;
            let mut ranges = Vec::new();
            let mut narrowed = Vec::new();
            for item in items.iter() {
                if let Late::Run(flight) = item {
                    *lists += flight.order.len().max(1);
                    ranges.extend(flight.back.iter().flat_map(|(_, r)| r.iter().copied()));
                    ranges.extend(flight.texture_back_ranges.iter().copied());
                    add_copy_writes(by_copy, &flight.back, &flight.texture_back_ranges);
                    if lazy::narrow() {
                        narrowed.extend(flight.texture_back_ranges.iter().copied());
                        for (shadow, r) in &flight.back {
                            if lazy::on(shadow) {
                                for &(from, to) in r {
                                    lazy::hot_within(shadow, from, to, &mut narrowed);
                                }
                            } else {
                                narrowed.extend(r.iter().copied());
                            }
                        }
                    }
                }
            }
            join_ranges(written, ranges);
            join_ranges(narrow, narrowed);
            *settling = false;
            // The landed lists are reset, and what queues hold looked at,
            // by the helper thread (they take locks a waiter may hold).
            *poke = true;
        }
        LINE_MOVED.notify_all();
        LINE_LANDED.notify_all();
    }

    /// After a submission ran, for copies in the card's memory: the pieces
    /// of the declared ranges that the compare found differing (all of a
    /// range it did not compare) are fetched, with one more wait for the
    /// card, and what shaders wrote in them goes into title memory.
    /// `submitted` is the last value signalled on the fence. `seen` holds
    /// the pieces fetched already since the card was last waited for
    /// (several submissions settled together name the same ones).
    fn card_back(
        &self,
        plan: &CardPlan,
        submitted: &mut u64,
        seen: &mut std::collections::HashSet<(usize, usize, usize)>,
    ) {
        if plan.ranges.is_empty() {
            return;
        }
        let mut work = CARD_WORK.lock().unwrap_or_else(|e| e.into_inner());
        let Some(work) = work.as_mut() else {
            return;
        };
        // SAFETY: the mapping of the results, which the compare (it has
        // run) wrote.
        let differs = unsafe { std::slice::from_raw_parts(work.differs.1 as *const u32, (work.differs.2 / 4) as usize) };
        // The pieces to fetch: the range, the offsets in its copy, and
        // where the bytes come down.
        let mut pieces: Vec<(usize, usize, usize, u64)> = Vec::new();
        let mut total = 0u64;
        plan.picked_found(differs);
        plan.lazy_found(differs);
        for (i, r) in plan.ranges.iter().enumerate().filter(|(_, r)| !r.picked) {
            for p in 0..r.span.pieces {
                if r.compared && !torn::flagged(differs[(r.at + p) as usize]) {
                    continue;
                }
                let (lo, hi) = r.shadow.card_piece(&r.span, p);
                if r.compared && crate::watch::card_flag_tracking_on() {
                    crate::watch::census_note_card_flagged(r.shadow.span().0 as usize + lo, hi.saturating_sub(lo));
                }
                if land_never(&r.shadow, lo, hi) || attr_skipped(&r.shadow, lo, hi) {
                    continue;
                }
                if lo < hi && seen.insert((std::sync::Arc::as_ptr(&r.shadow) as usize, lo, hi)) {
                    pieces.push((i, lo, hi, total));
                    total += (hi - lo) as u64;
                }
            }
            crate::shadow::CARD_STATS[2].fetch_add(u64::from(r.span.pieces), Ordering::Relaxed);
        }
        let mut written = vec![0usize; plan.ranges.len()];
        if !pieces.is_empty() {
            if work.fetched.as_ref().is_none_or(|f| f.2 < total) {
                work.fetched = None;
                work.fetched = self.fetch_buffer(total);
            }
            let Some((fetched, data, _)) = &work.fetched else {
                if !crate::fetchmem::on() {
                    fail(format_args!("no memory to fetch what shaders wrote to the card's memory ({total} bytes)"));
                }
                // Not fatal: nothing is merged, and the pieces stay as they
                // were in title memory until a later fetch of them.
                crate::fetchmem::skipped("card back", total, pieces.len());
                return;
            };
            let waiting = std::time::Instant::now();
            let (allocator, list) = &work.fetch;
            // SAFETY: the list's last run was waited for; live buffers; the
            // fence and event are ours, under the submission lock.
            let ran = unsafe {
                (|| -> windows::core::Result<()> {
                    allocator.Reset()?;
                    list.Reset(allocator, None)?;
                    for &(i, lo, hi, at) in &pieces {
                        list.CopyBufferRegion(fetched, at, &plan.ranges[i].shadow.buffer, lo as u64, (hi - lo) as u64);
                    }
                    list.Close()?;
                    self.queue.ExecuteCommandLists(&[Some(list.cast()?)]);
                    self.card_sent();
                    *submitted += 1;
                    self.queue.Signal(&self.fence, *submitted)?;
                    self.fence.SetEventOnCompletion(*submitted, self.event)?;
                    let was_working = working(false);
                    WaitForSingleObject(self.event, INFINITE);
                    stood(waiting);
                    working(was_working);
                    Ok(())
                })()
            };
            if let Err(e) = ran {
                fail(format_args!("what shaders wrote to the card's memory could not be fetched ({e})"));
            }
            {
                use crate::shadow::CARD_STATS;
                CARD_STATS[3].fetch_add(pieces.len() as u64, Ordering::Relaxed);
                CARD_STATS[4].fetch_add(total, Ordering::Relaxed);
                CARD_STATS[5].fetch_add(1, Ordering::Relaxed);
                CARD_STATS[6].fetch_add(waiting.elapsed().as_micros() as u64, Ordering::Relaxed);
            }
            COPY_BACK_WAIT[0].fetch_add(waiting.elapsed().as_micros() as u64, Ordering::Relaxed);
            COPY_BACK_WAIT[1].fetch_add(total, Ordering::Relaxed);
            if crate::allocclass::verifying() {
                // SAFETY: the mapping of the fetched bytes; the copy into it has run.
                attr_verify(pieces.iter().map(|&(i, lo, hi, at)| {
                    (&*plan.ranges[i].shadow, lo, hi, unsafe { std::slice::from_raw_parts((*data + at as usize) as *const u8, hi - lo) })
                }));
            }
            if wide_merge() && pieces.len() >= 8 {
                // The pieces are apart from one another (each its own bytes
                // of its copy and of title memory): several at a time.
                let fetched = *data;
                let counts: std::sync::Arc<Vec<std::sync::atomic::AtomicUsize>> =
                    std::sync::Arc::new((0..plan.ranges.len()).map(|_| std::sync::atomic::AtomicUsize::new(0)).collect());
                let each = pieces.len().div_ceil(8);
                let jobs: Vec<Box<dyn FnOnce() + Send>> = pieces
                    .chunks(each)
                    .map(|chunk| {
                        let chunk: Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize, usize, u64)> =
                            chunk.iter().map(|&(i, lo, hi, at)| (plan.ranges[i].shadow.clone(), i, lo, hi, at)).collect();
                        let counts = counts.clone();
                        Box::new(move || {
                            let mut title = Vec::new();
                            for (shadow, i, lo, hi, at) in chunk {
                                // SAFETY: the mapping of the fetched bytes;
                                // the copy into it has run, and the caller
                                // waits for this job.
                                let gpu = unsafe { std::slice::from_raw_parts((fetched + at as usize) as *const u8, hi - lo) };
                                let merged = shadow.card_merge(lo, gpu, &mut title);
                                shadow.walls_merged(gpu.len(), merged);
                                counts[i].fetch_add(merged, Ordering::Relaxed);
                            }
                        }) as Box<dyn FnOnce() + Send>
                    })
                    .collect();
                crate::shadow::wide_run(jobs);
                for (written, count) in written.iter_mut().zip(counts.iter()) {
                    *written += count.load(Ordering::Relaxed);
                }
            } else {
                let mut title = Vec::new();
                for &(i, lo, hi, at) in &pieces {
                    // SAFETY: the mapping of the fetched bytes, `total` of
                    // them; the copy into it has run.
                    let gpu = unsafe { std::slice::from_raw_parts((*data + at as usize) as *const u8, hi - lo) };
                    let merged = plan.ranges[i].shadow.card_merge(lo, gpu, &mut title);
                    plan.ranges[i].shadow.walls_merged(gpu.len(), merged);
                    written[i] += merged;
                }
            }
        }
        for (r, written) in plan.ranges.iter().zip(written) {
            COPY_BACK[1].fetch_add(written as u64, Ordering::Relaxed);
            let (from, to) = r.declared;
            #[cfg(feature = "diagnostics")]
            crate::copystat::compared(from, to - from, written);
            let _ = (from, to);
        }
    }

    /// Runs closed lists and waits for them, and with [`late`] for
    /// everything sent to the card before them, which is settled first.
    pub(crate) fn execute(&self, runs: &[&HostList]) {
        // `VICTORY_GUARD_SUBMIT_WAIT`: this thread submits.
        let _submitting = crate::watch::submitwait::submitting();
        let _watch_submit = crate::watch::submit_scope();
        // Behind what the title's queues were given before it.
        crate::queue::before_sync();
        let _ = self.submit(runs, &[], false, None, false);
    }

    /// Runs a closed internal upload-only host list synchronously without
    /// draining title queues (`queue::before_sync`), so it is deadlock-safe
    /// when invoked from `VICTORY_THIN=1` worker threads. Settles in-flight
    /// GPU work and waits for the upload list's fence before returning.
    pub(crate) fn execute_sync_internal(&self, list: &HostList) {
        let _ = self.submit(&[list], &[], false, None, false);
    }

    /// A queue's submission with [`late`]: the host lists `lists`, taken
    /// from the title's, go to the card in `order` and are not waited for.
    /// They join the line of flights and are settled, with the others in
    /// the air, at the next point where what they do can be observed
    /// ([`late`] lists those points); their host lists are reset and kept
    /// for reuse then, as a queue does for the lists it ran.
    pub(crate) fn execute_late(&self, lists: Vec<crate::list::Detached>, order: Vec<usize>) {
        self.execute_parts(lists, order, &[]);
    }

    /// [`Host::execute_late`] of parts of submissions in one: another begins
    /// at each place of `order` in `parts` ([`joins`]).
    pub(crate) fn execute_parts(&self, lists: Vec<crate::list::Detached>, order: Vec<usize>, parts: &[usize]) {
        if order.is_empty() {
            crate::list::recycle(lists, &order);
            return;
        }
        let _submitting = crate::watch::submitwait::submitting();
        let _watch_submit = crate::watch::submit_scope();
        late_threads();
        let mut free = None;
        let preplan = {
            let runs: Vec<&HostList> = order.iter().map(|&i| lists[i].host()).collect();
            match card_steps::cut_or_plan(&runs) {
                card_steps::CutOrPlan::Cut(decision) => {
                    let cut = decision.at;
                    match split(lists, order, cut) {
                        Ok([(lists, order), (more, behind)]) => {
                            #[cfg(feature = "diagnostics")]
                            decision.applied();
                            let first: Vec<usize> = parts.iter().copied().filter(|&p| p < cut).collect();
                            let second: Vec<usize> = parts.iter().filter(|&&p| p > cut).map(|p| p - cut).collect();
                            self.execute_parts(lists, order, &first);
                            self.execute_parts(more, behind, &second);
                        }
                        Err((lists, order)) => self.send_late(lists, order, parts, None),
                    }
                    return;
                }
                card_steps::CutOrPlan::Plan(plan) => Some(plan),
                card_steps::CutOrPlan::None => {
                    free = free_cut(&runs);
                    None
                }
            }
        };
        if let Some(cut) = free {
            match split(lists, order, cut) {
                Ok([(lists, order), (more, behind)]) => {
                    let first: Vec<usize> = parts.iter().copied().filter(|&p| p < cut).collect();
                    let second: Vec<usize> = parts.iter().filter(|&&p| p > cut).map(|p| p - cut).collect();
                    self.execute_parts(lists, order, &first);
                    self.execute_parts(more, behind, &second);
                }
                Err((lists, order)) => self.send_late(lists, order, parts, None),
            }
            return;
        }
        self.send_late(lists, order, parts, preplan);
    }

    fn send_late(
        &self,
        lists: Vec<crate::list::Detached>,
        order: Vec<usize>,
        parts: &[usize],
        preplan: Option<card_steps::Preplan>,
    ) {
        // Asked once for the submission ([`split_send`], live).
        let apart = split_send();
        let sent = {
            let runs: Vec<&HostList> = order.iter().map(|&i| lists[i].host()).collect();
            self.submit(&runs, parts, true, preplan, apart)
        };
        let Some((mut submitted, sent)) = sent else {
            // (Not reached: a submission sent ahead always comes back.)
            crate::list::recycle(lists, &order);
            return;
        };
        // `prep_split`: the flight noted and what follows, beside the
        // preparing.
        let after = crate::prepsplit::since();
        let told = !sent.writes.is_empty();
        let sizes = crate::memory::asked_sizes(order.iter().map(|&i| lists[i].host()));
        // `frame_throttle`: whether it lands anything in title memory (the
        // `writer` throttle), and with the probe what it read when prepared.
        let (writer, prepared) = {
            let runs: Vec<&HostList> = order.iter().map(|&i| lists[i].host()).collect();
            (writes_title(&sent, &runs), crate::throttle::probe::on().then(|| prepared_ranges(&runs)))
        };
        crate::throttle::writer_kinds(writer);
        let most = {
            let mut line = line();
            let first = line.line.len();
            line.joined(&sent.back, &sent.texture_back_ranges);
            let Line { line: items, lists: flying, target, by_copy, .. } = &mut *line;
            add_copy_writes(by_copy, &sent.back, &sent.texture_back_ranges);
            *flying += order.len();
            drain::in_air(*flying);
            *target = *submitted;
            items.push(Late::Run(Flight {
                number: sent.number,
                fence: *target,
                lists,
                order,
                card: sent.card,
                back: sent.back,
                own: sent.own,
                texture_back_ranges: sent.texture_back_ranges,
            }));
            items.extend(sent.writes.into_iter().map(|(at, what, bytes)| Late::Write(at, what, bytes)));
            let most = *flying >= late_most();
            // Of the frame the title gave it in, landed at this mark
            // (`crate::throttle`), and whether it writes
            // title memory.
            let mark = line.landed_items + line.taking + line.line.len() as u64;
            crate::throttle::flight(crate::passframe::entry_frame(), mark, writer != 0);
            if let Some(prepared) = prepared {
                let writes: Vec<(usize, usize)> = card_steps::writers(&line.line[first..]).iter().map(card_steps::Writer::span).collect();
                crate::throttle::probe::flight(crate::passframe::entry_frame(), mark, prepared, writes);
            }
            most
        };
        // Published: in the air from here on; the sender sends it.
        if let Some(handoff) = sent.handoff {
            publish(handoff);
        }
        LATE_STATS[0].fetch_add(1, Ordering::Relaxed);
        RELAY_MOVED.notify_one();
        if told && !late_writes() {
            self.settle(&mut submitted, WHY_WRITES);
        } else if sizes {
            self.settle(&mut submitted, WHY_READ);
        } else if most && relay_exact() {
            // Until there are fewer, not until there are none.
            relay_wait(WHY_MOST, |line| line.lists < late_most());
        } else if most {
            self.settle(&mut submitted, WHY_MOST);
        } else {
            LINE_MOVED.notify_one();
        }
        drop(submitted);
        // With `land_on_helper` (TaynanGT/Vice-Tay#284 fc5c64bd) the thread
        // that settles flights resets them, woken once more have landed
        // than the bury lag keeps; without that thread, here as before.
        if crate::perf::land_on_helper() && LATE_HELPER_LIVE.load(Ordering::Acquire) {
            let wake = {
                let mut line = line();
                let many = line.landed.len() > bury_lag() as usize;
                if many {
                    line.poke = true;
                }
                many
            };
            if wake {
                LINE_MOVED.notify_one();
            }
        } else {
            let _landing = crate::timeline::span("landed lists reset and given back");
            land();
        }
        after.beside(crate::prepsplit::beside::AFTER);
    }

    /// [`sender`]: the rest of [`Host::submit`] for a published submission
    /// ([`split_send`]), without the submission lock, in the order the old
    /// path puts them on the queue: the copies in the card's memory brought
    /// up to date, the copies of other flights' bytes, the lists, the
    /// compare, the fence's signal.
    fn send_published(&self, mut h: Handoff) {
        // Tests: a slow sender, so that the order is the waits' doing.
        #[cfg(test)]
        std::thread::sleep(std::time::Duration::from_millis(SENDER_SLOW_MS.load(Ordering::Relaxed)));
        let began = std::time::Instant::now();
        let mut stage = crate::timeline::span("sending: copies in the card's memory");
        // The compare's results start from the beginning only when no plan
        // is out: until every flight ahead of this one has landed (those
        // published behind it have no plan yet, and only this thread sends
        // them). Ahead of it is every flight with a lower fence value, each
        // on the queue by now: the values are given under the submission
        // lock in publishing order, this thread sends the published ones in
        // that order, and one sent under the lock (the present's copy, one
        // from before the switch) was on the queue before the lock was let
        // go, which is before this one was published.
        if h.flown && self.card_results_low() {
            let waiting = std::time::Instant::now();
            sender_wait(|line| !line.settling && !line.line.iter().any(|l| matches!(l, Late::Run(f) if f.fence < h.fence)));
            SEND_STATS[2].fetch_add(waiting.elapsed().as_micros() as u64, Ordering::Relaxed);
        }
        let card = h.take.take().and_then(|take| self.card_record(take, None, h.flown));
        let check = card.as_ref().and_then(|c| c.check.clone()).map(|list| [Some(list)]);
        // The plan goes with its flight before the card can reach it.
        if let Some(card) = card {
            let mut line = line();
            match line.line.iter_mut().find_map(|l| match l {
                Late::Run(f) if f.number == h.number => Some(f),
                _ => None,
            }) {
                Some(flight) => flight.card = Some(card),
                None => fail(format_args!("a published submission is not in the line (VICTORY_SUBMIT_SPLIT)")),
            }
        }
        if let Some(recorded) = h.from_writers.take() {
            // SAFETY: a closed list of ours; its buffers are held until this
            // submission's fence value ([`FROM_WRITERS_LISTS`]).
            unsafe { self.queue.ExecuteCommandLists(&[Some(recorded)]) };
        }
        stage.next("sending: waiting for the heaps' records");
        drop(h.heaps);
        // The slots that waited for a texture's host copy, before the
        // lists that may read them run.
        crate::descriptor::make_waiting();
        stage.next("sending: the lists");
        // When it runs on the card, for the timeline.
        #[cfg(feature = "diagnostics")]
        let stamp = stamps::take();
        #[cfg(feature = "diagnostics")]
        if let Some((ahead, behind)) = stamp.and_then(stamps::lists) {
            h.lists.insert(0, Some(ahead));
            h.lists.push(Some(behind));
            h.firsts.iter_mut().for_each(|first| *first += 1);
        }
        #[cfg(feature = "diagnostics")]
        let sending = crate::timeline::ticks();
        #[cfg(feature = "diagnostics")]
        if let Some([front, behind]) = self.span_lists() {
            h.lists.insert(0, Some(front));
            h.lists.push(Some(behind));
            h.firsts.iter_mut().for_each(|first| *first += 1);
        }
        let cuts: Vec<usize> = h.parts.iter().filter_map(|&n| h.firsts.get(n).copied()).collect();
        // SAFETY: closed lists; the fence is ours, and its value was given
        // under the submission lock, in the order of this thread's sends.
        let signalled = unsafe {
            let mut from = 0;
            for to in cuts.into_iter().chain([h.lists.len()]) {
                self.queue.ExecuteCommandLists(&h.lists[from..to]);
                from = to;
            }
            if let Some(check) = &check {
                self.queue.ExecuteCommandLists(check);
            }
            self.queue.Signal(&self.fence, h.fence)
        };
        awake::sent(&self.device);
        #[cfg(feature = "diagnostics")]
        crate::timeline::sent(sending, h.fence, stamp);
        self.card_sent();
        if let Err(e) = signalled {
            fail(format_args!("a submission sent ahead could not be followed by a signal ({e})"));
        }
        SEND_STATS[0].fetch_add(1, Ordering::Relaxed);
        SEND_STATS[1].fetch_add(began.elapsed().as_micros() as u64, Ordering::Relaxed);
    }

    /// Sends `list`, a closed list of ours (the present's copy), as a
    /// flight ([`late_free_present`]): not waited for, settled with the
    /// others. The caller keeps the list and does not reset it before the
    /// submission whose number comes back has finished ([`FINISHED`]); 0 if
    /// it ran and was waited for after all.
    fn execute_own(&self, list: &HostList) -> u64 {
        self.execute_own_marked(list).0
    }

    /// [`Host::execute_own`], and the line's count of things (with
    /// [`relay`]: `Line::landed_items`) once it has landed (`drain::gate`).
    fn execute_own_marked(&self, list: &HostList) -> (u64, u64) {
        late_threads();
        let Some((submitted, sent)) = self.submit(&[list], &[], true, None, false) else {
            return (0, 0);
        };
        let number = sent.number;
        let writer = writes_title(&sent, &[list]);
        crate::throttle::writer_kinds(writer);
        let prepared = crate::throttle::probe::on().then(|| prepared_ranges(&[list]));
        let mark = {
            let mut line = line();
            let first = line.line.len();
            line.joined(&sent.back, &sent.texture_back_ranges);
            let Line { line: items, lists: flying, target, by_copy, .. } = &mut *line;
            add_copy_writes(by_copy, &sent.back, &sent.texture_back_ranges);
            *flying += 1;
            drain::in_air(*flying);
            *target = *submitted;
            items.push(Late::Run(Flight {
                number,
                fence: *target,
                lists: Vec::new(),
                order: Vec::new(),
                card: sent.card,
                back: sent.back,
                own: sent.own,
                texture_back_ranges: sent.texture_back_ranges,
            }));
            items.extend(sent.writes.into_iter().map(|(at, what, bytes)| Late::Write(at, what, bytes)));
            let mark = line.landed_items + line.taking + line.line.len() as u64;
            // (The present's copy writes no title memory; anything of ours
            // that does is a writer of the frame.)
            if writer != 0 {
                crate::throttle::flight(crate::passframe::entry_frame(), mark, true);
            }
            if let Some(prepared) = prepared {
                let writes: Vec<(usize, usize)> = card_steps::writers(&line.line[first..]).iter().map(card_steps::Writer::span).collect();
                crate::throttle::probe::flight(crate::passframe::entry_frame(), mark, prepared, writes);
            }
            mark
        };
        LATE_STATS[0].fetch_add(1, Ordering::Relaxed);
        LINE_MOVED.notify_one();
        RELAY_MOVED.notify_one();
        drop(submitted);
        (number, mark)
    }

    /// Waits for the card to run every flight in the air ([`late`]) and
    /// does what they left to do, as [`Host::execute`] does for one
    /// submission after its wait: the pieces their shaders wrote in copies
    /// in the card's memory are fetched and merged (each once), the ranges
    /// they declared in the other copies are compared and copied back
    /// (each byte once, whichever flights declared it), and then, in the
    /// order they were given: their bottom-of-pipe writes and the fence
    /// signals behind them. `submitted` is the submission lock's value;
    /// `why` one of the `WHY_` places. Nothing happens if nothing flies.
    ///
    /// Everything in the air is settled, never the first flights alone:
    /// the merge writes the copies' CPU side, which a flight still on the
    /// card may be writing too.
    fn settle(&self, submitted: &mut u64, why: usize) {
        if !late() {
            return;
        }
        if relay() {
            // Nothing is settled here: the thread that lands flights does
            // it, in order, and this waits until nothing is in the air and
            // nothing is being landed. Every point that settled before
            // comes here, so each still sees title memory, fences and
            // bottom-of-pipe values as after a settle.
            relay_wait(why, |line| line.line.is_empty() && !line.settling);
            return;
        }
        let was_working = working(true);
        let _settling = crate::timeline::span("settling flights");
        let mut counted = false;
        loop {
            let items = {
                let mut line = line();
                if line.line.is_empty() {
                    line.settling = false;
                    landing_done();
                    break;
                }
                line.settling = true;
                line.written.clear();
                line.by_copy.clear();
                line_moved();
                line.narrow.clear();
                line.lists = 0;
                let items = std::mem::take(&mut line.line);
                landing_from(&items);
                items
            };
            let flights = items.iter().filter(|i| matches!(i, Late::Run(_))).count();
            if !counted {
                counted = true;
                LATE_STATS[1].fetch_add(1, Ordering::Relaxed);
                LATE_STATS[why].fetch_add(1, Ordering::Relaxed);
            }
            LATE_STATS[11].fetch_add(flights as u64, Ordering::Relaxed);
            if flights > 0 {
                submitting(2, flights);
                let waiting = std::time::Instant::now();
                // SAFETY: the fence and event are ours, under the
                // submission lock; `submitted` is the last value signalled.
                unsafe {
                    match self.fence.SetEventOnCompletion(*submitted, self.event) {
                        Ok(()) => {
                            working(false);
                            #[cfg(feature = "diagnostics")]
                            let _card = crate::timeline::card_wait(Some(*submitted));
                            WaitForSingleObject(self.event, INFINITE);
                            stood(waiting);
                            working(true);
                        }
                        Err(e) => tracing::warn!(error = %e, "submissions sent ahead not waited for"),
                    }
                }
                let gpu = waiting.elapsed();
                drain::settled(gpu.as_micros() as u64);
                LATE_STATS[12].fetch_add(gpu.as_micros() as u64, Ordering::Relaxed);
                LATE_WAITED[why.min(10)].fetch_add(gpu.as_micros() as u64, Ordering::Relaxed);
                SUBMISSION_US[1].fetch_add(gpu.as_micros() as u64, Ordering::Relaxed);
                #[cfg(feature = "diagnostics")]
                crate::copystat::card_waited(gpu.as_micros() as u64, || {
                    format!("{flights} submissions sent ahead, settled together")
                });
                // SAFETY: a plain query.
                if unsafe { self.device.GetDeviceRemovedReason() }.is_err() {
                    let runs: Vec<&HostList> = items
                        .iter()
                        .filter_map(|i| match i {
                            Late::Run(f) => Some(f),
                            _ => None,
                        })
                        .flat_map(|f| f.order.iter().map(|&i| f.lists[i].host()))
                        .collect();
                    fail(format_args!(
                        "host GPU device removed after {flights} submissions sent ahead (VICTORY_LATE_WAIT=1) of {} lists{}{}",
                        runs.len(),
                        self.removal_data(&runs),
                        last_notes(&runs)
                    ));
                }
                submitting(3, flights);
                let copying = std::time::Instant::now();
                let mut seen = std::collections::HashSet::new();
                let mut back: Vec<Declared> = Vec::new();
                for item in &items {
                    let Late::Run(flight) = item else {
                        continue;
                    };
                    if let Some(card) = &flight.card {
                        self.card_back(card, submitted, &mut seen);
                    }
                    for (shadow, ranges) in &flight.back {
                        match back.iter_mut().find(|(s, _)| std::sync::Arc::ptr_eq(s, shadow)) {
                            Some((_, all)) => {
                                for range in ranges {
                                    if !all.contains(range) {
                                        all.push(*range);
                                    }
                                }
                            }
                            None => back.push((shadow.clone(), ranges.clone())),
                        }
                    }
                }
                hand_back(&back);
                COPY_BACK[0].fetch_add(copying.elapsed().as_micros() as u64, Ordering::Relaxed);
            }
            // In the order given: what tells the title the card is done.
            let mut last = 0;
            let mut landed = Vec::new();
            for item in items {
                match item {
                    Late::Run(mut flight) => {
                        last = flight.number;
                        read_backs_flight(&flight.lists, &flight.order);
                        if let Some(card) = flight.card {
                            self.card_done(card);
                        }
                        for detached in &mut flight.lists {
                            detached.release_tables();
                            detached.release_scratch();
                        }
                        landed.push((flight.lists, flight.order));
                    }
                    Late::Write(at, what, bytes) => what.write(at as *mut u8, bytes),
                    Late::Signal(fence, value) => crate::fence::set(fence as crate::object::This, value),
                }
            }
            if last > 0 {
                FINISHED.store(last, Ordering::Release);
                bury(last, burial::SETTLE);
            }
            line().landed.extend(landed);
        }
        if counted {
            self.log_messages();
            submitting(0, 0);
            // What was settled may be what a queue stands at, and the
            // caller may not be one that looks (a read-back, a present).
            if why != WHY_CARD_DONE {
                line().poke = true;
                LINE_MOVED.notify_one();
            }
        }
        working(was_working);
    }

    /// For a submission of `runs` that refreshes the ranges `stale` of host
    /// copies, which flights may be writing and the title wrote too
    /// ([`stale_under_flights`]): the flights land first. `ranges` are
    /// those of the submission's one asking, which is made again.
    ///
    /// With [`card_steps`] only the flights that declared them: a range of
    /// a copy nobody declared any more is refreshed like any other. What
    /// they landed is title memory written, so everything is asked and
    /// looked at again; what is left after three times waits as before.
    fn settle_stale(
        &self,
        submitted: &mut u64,
        runs: &[&HostList],
        mut stale: Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize)>,
        ranges: &[(usize, usize)],
    ) {
        if relay_exact() && card_steps::stage() > 0 {
            for _ in 0..3 {
                #[cfg(feature = "diagnostics")]
                blame_stale(&stale);
                relay_wait(WHY_STALE, |_| stale.iter().all(|(shadow, from, to)| !shadow.writes_pending_in(*from, *to)));
                crate::watch::ask_once(ranges);
                stale = stale_under_flights(runs);
                if stale.is_empty() {
                    return;
                }
            }
        }
        #[cfg(feature = "diagnostics")]
        blame_stale(&stale);
        self.settle(submitted, WHY_STALE);
        crate::watch::ask_once(ranges);
    }

    /// With [`refresh_waits_writers`]: `refreshes` (the submission's) wait
    /// until no flight in the air or being landed writes their title bytes
    /// through another host copy ([`refreshes_under_others`], looked at again
    /// each time flights have landed): with the relay's second stage only
    /// for the flights that do, as a read of title memory waits
    /// ([`late_blocked`]); else everything is settled. Counted as a wait for
    /// title memory read.
    fn wait_for_other_writers(&self, submitted: &mut u64, refreshes: &[Refreshed]) {
        // For the frame line: the flights in the line, and how many of them
        // the wait needs landed (the last writer's place).
        let flights: Vec<Vec<CopyWrites>> = line()
            .line
            .iter()
            .filter_map(|l| match l {
                Late::Run(flight) => Some(flight_writes(&flight.back, &flight.texture_back_ranges)),
                _ => None,
            })
            .collect();
        let needed = flights_to_land(&flights, refreshes);
        let waiting = std::time::Instant::now();
        #[cfg(feature = "diagnostics")]
        {
            let line = line();
            let found = refreshes_under_others(&line.by_copy, &line.written, refreshes.iter().copied(), true);
            if let Some((from, to)) = found.first {
                let written = line.written.clone();
                drop(line);
                blame("a refresh of another host copy", &written, from, to - from);
            }
        }
        if relay_exact() {
            relay_wait(WHY_READ, |line| writers_landed(&line.by_copy, &line.written, refreshes));
        } else {
            self.settle(submitted, WHY_READ);
        }
        UNDER_OTHERS[5].fetch_add(1, Ordering::Relaxed);
        UNDER_OTHERS[6].fetch_add(waiting.elapsed().as_micros() as u64, Ordering::Relaxed);
        // No flight joins the line meanwhile: this thread holds the
        // submission lock.
        let left = line().line.iter().filter(|l| matches!(l, Late::Run(_))).count();
        UNDER_OTHERS[7].fetch_add(flights.len() as u64, Ordering::Relaxed);
        UNDER_OTHERS[8].fetch_add(needed as u64, Ordering::Relaxed);
        UNDER_OTHERS[9].fetch_add(flights.len().saturating_sub(left) as u64, Ordering::Relaxed);
        UNDER_OTHERS[10].fetch_add(left as u64, Ordering::Relaxed);
        UNDER_OTHERS[11].fetch_add(u64::from(needed == 0), Ordering::Relaxed);
    }

    /// With [`refresh_from_writers`]: the copies on the card that give the
    /// refreshes of `runs` the bytes flights in the air write through other
    /// host copies ([`card_refs`]), joined per pair of copies, and the list
    /// of ours that will do them; or why the submission waits instead.
    /// Nothing (and no list) if none is under such writes any more.
    fn plan_from_writers(&self, runs: &[&HostList], parts: &[usize]) -> Result<Option<FromWriters>, NotOnCard> {
        use std::sync::Arc;
        // Whether the title wrote a writer's bytes is told by the
        // submission's one asking of the write watch.
        if !crate::watch::once() {
            return Err(NotOnCard::TitleWrote);
        }
        let refreshed = effective_refreshes_with(runs, parts, refresh_from_writers_mode(), refresh_front());
        let (by, written, writers, moves) = {
            let line = line();
            if line.by_copy.is_empty() {
                return Ok(None);
            }
            // (Under the lock that changes it.)
            let moves = line_moves();
            let mut writers: Vec<Arc<crate::shadow::Shadow>> = Vec::new();
            for item in &line.line {
                if let Late::Run(flight) = item {
                    for (shadow, _) in &flight.back {
                        if !writers.iter().any(|w| w.id() == shadow.id()) {
                            writers.push(shadow.clone());
                        }
                    }
                }
            }
            (line.by_copy.clone(), line.written.clone(), writers, moves)
        };
        // Per (refreshed, writer): the copies and the title ranges, joined.
        let mut pairs: Vec<(Arc<crate::shadow::Shadow>, Arc<crate::shadow::Shadow>, Vec<(usize, usize)>)> = Vec::new();
        let mut served = 0u64;
        for (shadow, from, to) in refreshed {
            if !touches(&written, from, to) || under_others(&by, shadow.id(), from, to).0 == 0 {
                continue;
            }
            let refs = card_refs(&by, shadow.id(), shadow.span(), from, to)?;
            if refs.is_empty() {
                return Err(NotOnCard::Outside);
            }
            if let Some(why) = refreshed_refused(crate::picked::on(), shadow.written()) {
                return Err(why);
            }
            served += 1;
            for r in refs {
                let writer = match writers.iter().find(|w| w.id() == r.writer) {
                    Some(w) => w.clone(),
                    None => {
                        // (Being landed: out of the line, still in `by`.) A
                        // copy that is there, never a new one.
                        let span = by.iter().find(|w| w.copy == r.writer).map(|w| w.span).ok_or(NotOnCard::NoWriter)?;
                        crate::shadow::peek(span.0, span.1).filter(|s| s.id() == r.writer).ok_or(NotOnCard::NoWriter)?
                    }
                };
                if writer.in_place() || writer.buffer.as_raw() == shadow.buffer.as_raw() {
                    return Err(NotOnCard::SameBuffer);
                }
                match pairs.iter_mut().find(|p| Arc::ptr_eq(&p.0, &shadow) && Arc::ptr_eq(&p.1, &writer)) {
                    Some(p) => join_ranges(&mut p.2, [(r.at, r.at + r.len)]),
                    None => pairs.push((shadow.clone(), writer, vec![(r.at, r.at + r.len)])),
                }
            }
        }
        if pairs.is_empty() {
            return Ok(None);
        }
        // A buffer read by one copy and written by another: refused.
        if pairs.iter().any(|(_, w, _)| pairs.iter().any(|(s, ..)| s.buffer.as_raw() == w.buffer.as_raw())) {
            return Err(NotOnCard::SameBuffer);
        }
        let planned: Vec<FromWriter> = pairs
            .into_iter()
            .flat_map(|(s, w, ranges)| ranges.into_iter().map(move |(a, e)| (s.clone(), w.clone(), a, e - a)))
            .collect();
        let pooled = {
            // SAFETY: our fence.
            let completed = unsafe { self.fence.GetCompletedValue() };
            let mut lists = FROM_WRITERS_LISTS.lock().unwrap_or_else(|e| e.into_inner());
            release_done(&mut lists, completed);
            lists.iter().position(|l| l.0 <= completed).map(|i| lists.swap_remove(i).1)
        };
        let list = pooled.or_else(|| self.make_prelude()).ok_or(NotOnCard::NoList)?;
        Ok(Some((planned, list, served, moves)))
    }

    /// Whether the title wrote the bytes of a writer of `planned` since its
    /// copy took them (`Shadow::title_wrote_in`, after the submission's
    /// asking, whether or not its flight is still declared): that copy holds
    /// older title bytes where its shaders did not write.
    fn from_writers_stale(planned: &[FromWriter]) -> bool {
        use crate::shadow::TitleWrote;
        let mut stale = false;
        for (_, writer, at, len) in planned {
            let found = writer.title_wrote_in(*at, *len);
            let i = match found {
                TitleWrote::Untouched => 0,
                TitleWrote::PageNotBytes => 1,
                TitleWrote::Bytes => 2,
                TitleWrote::Unknown => 3,
            };
            TITLE_WROTE[i].fetch_add(1, Ordering::Relaxed);
            if matches!(found, TitleWrote::PageNotBytes | TitleWrote::Bytes | TitleWrote::Unknown) {
                TITLE_WROTE[4].fetch_add(*len as u64, Ordering::Relaxed);
            }
            stale |= !found.holds();
        }
        stale
    }

    /// After the submission's asking, before its refreshes: whether the plan
    /// still holds ([`plan_holds`]); if the line moved, decided again once
    /// from what is in the air now (nothing under others any more: neither
    /// copies nor a wait). Waits where it does not hold.
    fn from_writers_checked(&self, submitted: &mut u64, runs: &[&HostList], parts: &[usize], plan: FromWriters) -> Option<FromWriters> {
        let flow = checked_flow(
            plan,
            |plan| plan_holds(plan.3, line_moves, || Self::from_writers_stale(&plan.0)),
            || self.plan_from_writers(runs, parts),
            from_writers_unused,
            || {
                FROM_WRITERS[4 + NotOnCard::ALL.len()].fetch_add(1, Ordering::Relaxed);
            },
        );
        match flow {
            Checked::Send(plan) => return Some(plan),
            Checked::Nothing => {
                FROM_WRITERS[5 + NotOnCard::ALL.len()].fetch_add(1, Ordering::Relaxed);
                return None;
            }
            Checked::Wait(why) => from_writers_refused(why),
        }
        self.wait_for_other_writers(submitted, &refreshes_for_submit(runs, parts));
        None
    }

    /// Records `planned` into `list` and sends it in a call of its own: after
    /// the copies in the card's memory were brought up to date
    /// ([`Host::card_before`]), ahead of the submission's lists. `done`: the
    /// value of the host fence behind the submission.
    fn send_from_writers(&self, plan: FromWriters, done: u64, number: u64) {
        if let Some(recorded) = self.record_from_writers(plan, done, number, false) {
            // SAFETY: a closed list of ours; live buffers, held until `done`.
            unsafe { self.queue.ExecuteCommandLists(&[Some(recorded)]) };
        }
    }

    /// [`Host::send_from_writers`]'s list recorded and its notes made; with
    /// `keep` ([`split_send`]) it comes back, closed, for the sender to put on
    /// the queue in the submission's place; else it goes to the queue here.
    fn record_from_writers(
        &self,
        (planned, list, served, _): FromWriters,
        done: u64,
        number: u64,
        keep: bool,
    ) -> Option<ID3D12CommandList> {
        let mut kept = None;
        let (sources, dests) = {
            let (mut sources, mut dests): (Vec<&ID3D12Resource>, Vec<&ID3D12Resource>) = (Vec::new(), Vec::new());
            for (to, from, ..) in &planned {
                if !sources.iter().any(|b| b.as_raw() == from.buffer.as_raw()) {
                    sources.push(&from.buffer);
                }
                if !dests.iter().any(|b| b.as_raw() == to.buffer.as_raw()) {
                    dests.push(&to.buffer);
                }
            }
            (sources, dests)
        };
        let mut after: Vec<D3D12_RESOURCE_BARRIER> =
            sources.iter().map(|b| transition(b, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_COMMON)).collect();
        after.extend(dests.iter().map(|b| transition(b, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COMMON)));
        let (allocator, gl) = &list;
        // SAFETY: the list's last run is done (its fence value was reached,
        // or it is new); live buffers, held until this one is done, and the
        // ranges lie in both copies ([`card_refs`]). Each buffer is in the
        // common state at the call's start and promoted by its first use; no
        // buffer is both read and written ([`Host::plan_from_writers`]).
        let recorded = unsafe {
            (|| -> windows::core::Result<()> {
                allocator.Reset()?;
                gl.Reset(allocator, None)?;
                // What earlier lists' shaders wrote, first.
                gl.ResourceBarrier(&[D3D12_RESOURCE_BARRIER {
                    Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
                    Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
                    Anonymous: D3D12_RESOURCE_BARRIER_0 {
                        UAV: std::mem::ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER {
                            pResource: std::mem::ManuallyDrop::new(None),
                        }),
                    },
                }]);
                for (to, from, at, len) in &planned {
                    gl.CopyBufferRegion(&to.buffer, to.offset(*at as u64), &from.buffer, from.offset(*at as u64), *len as u64);
                }
                gl.ResourceBarrier(&after);
                gl.Close()?;
                if keep {
                    kept = Some(gl.cast()?);
                } else {
                    self.queue.ExecuteCommandLists(&[Some(gl.cast()?)]);
                }
                Ok(())
            })()
        };
        if let Err(e) = recorded {
            fail(format_args!("the bytes of other copies' flights could not be copied on the card ({e})"));
        }
        FROM_WRITERS[0].fetch_add(served, Ordering::Relaxed);
        FROM_WRITERS[1].fetch_add(planned.iter().map(|p| p.3 as u64).sum(), Ordering::Relaxed);
        FROM_WRITERS[2].fetch_add(planned.len() as u64, Ordering::Relaxed);
        FROM_WRITERS[3].fetch_add(1, Ordering::Relaxed);
        // Its CPU side does not hold them: sent whole at the next refresh;
        // in the PC's memory left alone until this copy and the flights ahead
        // of it that write them are done (`Shadow::card_ahead`).
        for (to, _, at, len) in &planned {
            to.card_ahead(*at, *len, done, number);
        }
        // `stretch_route` L: what serves the refreshed copies.
        if crate::stretchroute::on() {
            for (to, from, at, len) in &planned {
                crate::stretchroute::served(to.id(), from.id(), *at, *at + *len);
            }
        }
        let held = planned.into_iter().flat_map(|(to, from, ..)| [to, from]).collect();
        FROM_WRITERS_LISTS.lock().unwrap_or_else(|e| e.into_inner()).push((done, list, held));
        kept
    }

    /// [`Host::execute`], or with `late` the first half of
    /// [`Host::execute_late`]: the lists are prepared and sent, and what is
    /// to be done once they have run comes back with the submission lock
    /// still held.
    ///
    /// `parts`: the lists of `runs` at which another part begins
    /// ([`joins`]): those go to the queue in calls of their own, one after the
    /// other, as they would have.
    fn submit<'a>(
        &'a self,
        runs: &[&HostList],
        parts: &[usize],
        late: bool,
        preplan: Option<card_steps::Preplan>,
        publish: bool,
    ) -> Option<(std::sync::MutexGuard<'a, u64>, Sent)> {
        let _submitting = crate::watch::submitwait::submitting();
        let _watch_submit = crate::watch::submit_scope();
        // `prep_split`: this submission's time cut at each stage
        // (`prep_split`; at 0 no clock is read).
        let mut lap = crate::prepsplit::Lap::begin();
        #[cfg(feature = "diagnostics")]
        let called = std::time::Instant::now();
        #[cfg(feature = "diagnostics")]
        crate::copystat::submission_begins();
        // One submission at a time from preparation to copy-back: snapshots
        // and the ranges shaders write are per host copy, not per submission.
        let mut stage = crate::timeline::span("submit: the submission lock");
        let mut submitted = self.submitted.lock().unwrap_or_else(|e| e.into_inner());
        // What goes to the queue from here goes behind what was published
        // ([`split_send`]; unset, nothing ever is and this returns at once).
        if !publish {
            wait_sent();
        }
        // `stretch_route`: this submission's number and what the line's
        // flights declare, for what its preparing gives copies (switch off:
        // not looked at). Flights join the line only under this lock.
        let _route = crate::stretchroute::Submission::begin(|| (STARTED.load(Ordering::Acquire) + 1, line().written.clone()));
        // Upscalings these lists recorded, in submission order: the next
        // present tags the latest (frame generation).
        for run in runs {
            let id = run.take_upscale();
            if id != 0 {
                crate::streamline::submitted(id);
            }
            let id = run.take_hudless();
            if id != 0 {
                crate::streamline::hudless_submitted(id);
            }
        }
        let was_working = working(true);
        submitting(1, runs.len());
        lap.beside(crate::prepsplit::beside::LOCK);
        #[cfg(feature = "diagnostics")]
        let ahead = Split::begin();
        #[cfg(feature = "diagnostics")]
        SPLIT[11].fetch_add(called.elapsed().as_nanos() as u64, Ordering::Relaxed);
        // The submission's one asking, by a thread of its own meanwhile
        // (`crate::watch::ask_beside`); `redo`: it is made again where it
        // was, for what flights landed since.
        let ask_first = crate::perf::ASK_FIRST.on() && !upcheck::on();
        let mut beside = if late && crate::watch::once() && (ask_first || crate::watch::ask_beside()) {
            let early = asked_spans(runs);
            crate::watch::AskBeside::start(early.clone()).map(|asking| (asking, early))
        } else {
            None
        };
        let mut redo = false;
        stage.next("submit: steps given to the card");
        // Flights in the air ([`late`]): a submission that is waited for
        // settles them first, one sent ahead only if preparing it reads
        // what they write.
        // Or the reads are done on the card, behind the flights.
        #[cfg(feature = "diagnostics")]
        let mut redirect_wait = None;
        let own = if late {
            self.card_steps(
                runs, preplan,
                #[cfg(feature = "diagnostics")]
                &mut redirect_wait,
            )
        } else {
            None
        };
        lap.beside(crate::prepsplit::beside::CARD_PLAN);
        #[cfg(feature = "diagnostics")]
        ahead.part(12);
        stage.next("submit: waiting for flights it reads from");
        if !late {
            self.settle(&mut submitted, WHY_SYNC);
        } else if own.is_none()
            && let Some(why) = late_blocked(runs)
        {
            redo = true;
            #[cfg(feature = "diagnostics")]
            let timer = redirect_wait.map(|wait| (wait, std::time::Instant::now()));
            if relay_exact() && why == WHY_READ {
                // Only until the flights that may write what is read have
                // landed: their copy-back's end, not the card's other work.
                relay_wait(why, |line| {
                    blocked_by(line.blocking(), runs, false).is_none() && !card_steps::copied_read(&card_steps::copies(line), runs)
                });
            } else {
                self.settle(&mut submitted, why);
            }
            #[cfg(feature = "diagnostics")]
            if let Some((wait, began)) = timer {
                wait.finished(began.elapsed());
            }
        }
        lap.beside(crate::prepsplit::beside::WAITS);
        #[cfg(feature = "diagnostics")]
        ahead.part(13);
        // Descriptors the title copied into placed heaps directly, before
        // command lists that index those slots are submitted.
        let heaps_synced = crate::descriptor::begin_sync_heaps();
        // That list runs first, and is one of the submission's from here on.
        let with: Vec<&HostList>;
        let runs = match &own {
            Some(own) => {
                with = std::iter::once(own.list()).chain(runs.iter().copied()).collect();
                &with[..]
            }
            None => runs,
        };
        let parts: Vec<usize> = parts.iter().map(|&n| n + usize::from(own.is_some())).collect();
        stage.next("submit: the sweep");
        let behind = late && flying();
        // Before this submission counts as started: what the sweep lets go
        // of is named by no list, and nothing runs now (behind flights the
        // sweep waits for a submission that finds none in the air: there is
        // one at every present).
        static SWEPT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        if !behind {
            if upcheck::on() {
                upcheck::at_rest(self);
            }
            sweep();
            SWEPT.store(now_ms(), Ordering::Relaxed);
        } else if late_free_present()
            && now_ms() > SWEPT.load(Ordering::Relaxed) + Self::sweep_every_ms(crate::residency::pressured())
        {
            // With the present sent ahead nothing else brings a moment
            // with nothing in the air: one is made for the sweep.
            redo = true;
            self.settle(&mut submitted, WHY_SYNC);
            if upcheck::on() {
                upcheck::at_rest(self);
            }
            sweep();
            SWEPT.store(now_ms(), Ordering::Relaxed);
        }
        let behind = late && flying();
        // Refreshes over title bytes that flights write through other host
        // copies: counted (the frame line's "refreshes under other copies'
        // writes in the air") when they are waited for, or with
        // VICTORY_UNDER_OTHERS_COUNT=1; else not looked for.
        // With VICTORY_REFRESH_FROM_WRITERS=1 the writers' bytes are copied
        // on the card instead where that can be done ([`card_refs`]), and
        // waited for where not.
        let mut from_writers: Option<FromWriters> = None;
        if refresh_from_writers() || crate::shadow::any_ahead() {
            // SAFETY: our fence.
            let completed = unsafe { self.fence.GetCompletedValue() };
            FENCE_FIRST.store(completed, Ordering::Release);
            FENCE_SEEN.store(completed, Ordering::Release);
        }
        if behind && looks_under_others(refresh_waits_writers() || refresh_from_writers(), under_others_counted()) {
            let refreshes = refreshes_for_submit(runs, &parts);
            let found = count_under_others(&refreshes);
            match under_others_do(found, refresh_waits_writers(), refresh_from_writers(), || self.plan_from_writers(runs, &parts)) {
                UnderOthersDo::Nothing => {
                    // (Counted: what is sent from title memory under them.)
                    if found && under_others_counted() {
                        let (by, flights) = {
                            let line = line();
                            (line.by_copy.clone(), line_writes(&line))
                        };
                        note_sent_under(&by, &flights, &refreshes);
                    }
                }
                UnderOthersDo::Card(plan) => from_writers = plan,
                UnderOthersDo::Wait(why) => {
                    if let Some(why) = why {
                        from_writers_refused(why);
                    }
                    self.wait_for_other_writers(&mut submitted, &refreshes);
                    // The landings wrote title memory: the asking is made again.
                    redo = true;
                }
            }
        }
        stage.next("submit: gathering what to ask about");
        let this_submission = STARTED.fetch_add(1, Ordering::AcqRel) + 1;
        // The ranges shaders write are counted for it (with the relay).
        crate::shadow::preparing(this_submission);
        let started = std::time::Instant::now();
        // (The frame line's preparing is from here.)
        lap.beside(crate::prepsplit::beside::SWEEP);
        lap.preparing();
        #[cfg(feature = "diagnostics")]
        ahead.part(14);
        #[cfg(feature = "diagnostics")]
        let lock = (started - called).as_micros() as u64;
        #[cfg(feature = "diagnostics")]
        crate::copystat::add(crate::copystat::C::Submissions, 1);
        let mut lists: Vec<Option<ID3D12CommandList>> = Vec::with_capacity(2 * runs.len());
        // Where each run's lists start in `lists`.
        let mut firsts = Vec::with_capacity(runs.len());
        let mut batch = Batch::default();
        // (`VICTORY_CHEAP_PREP`: read once, for the whole submission.)
        if crate::perf::CHEAP_PREP.on() {
            batch.keyed = Some(Box::default());
        }
        #[cfg(feature = "diagnostics")]
        let split = Split::begin();
        // The time a settle of flights takes inside this preparing: the
        // wait for the card and the copy-back have their own places on the
        // frame line (run 92 showed them twice, "preparing" 250 ms for 135).
        let mut settled = std::time::Duration::ZERO;
        // One write-watch asking for everything the submission refreshes
        // (`VICTORY_ASK_ONCE`): per copy, the span of its refreshed ranges.
        if crate::watch::once() {
            // (Asked beside: what the list of steps on the card refreshes
            // is the rest.)
            let (ranges, also) = match &beside {
                Some((_, early)) => {
                    let also = own.as_ref().map(|own| asked_spans(&[own.list()])).unwrap_or_default();
                    (early.iter().chain(&also).copied().collect(), also)
                }
                None => (asked_spans(runs), Vec::new()),
            };
            #[cfg(feature = "diagnostics")]
            SPLIT[8].fetch_add(split.so_far(), Ordering::Relaxed);
            lap.stage(crate::prepsplit::stage::GATHER);
            stage.next("submit: asking the write watch");
            match beside.take().map(|(asking, _)| asking.end() && !redo) {
                Some(true) => {
                    BESIDE_USED.fetch_add(1, Ordering::Relaxed);
                    if ask_first {
                        crate::watch::ask_uncovered(&ranges);
                    } else {
                        crate::watch::ask_also(&also);
                    }
                }
                Some(false) => {
                    BESIDE_USED.fetch_add(1 << 32, Ordering::Relaxed);
                    crate::watch::ask_once(&ranges);
                }
                None => crate::watch::ask_once(&ranges),
            }
            lap.stage(crate::prepsplit::stage::ASK);
            #[cfg(feature = "diagnostics")]
            split.part(0);
            stage.next("submit: title bytes under flights' writes");
            // Behind flights: the title wrote memory that a flight's shaders
            // may write too, and this submission refreshes it. The flights
            // are settled, and the asking made again: the copy-back wrote
            // title memory, which other copies of it must see.
            if upcheck::on() {
                upcheck::order(runs);
                if behind {
                    upcheck::reads(runs);
                }
            }
            let stale = if behind { stale_under_flights(runs) } else { Vec::new() };
            if !stale.is_empty() {
                lap.stage(crate::prepsplit::stage::UNDER);
                let settling = std::time::Instant::now();
                self.settle_stale(&mut submitted, runs, stale, &ranges);
                settled += settling.elapsed();
                lap.beside(crate::prepsplit::beside::SETTLES);
            }
            // The plan holds only for the line it was made against, and
            // for writers the title did not write since: else decided
            // again, or the wait after all and the asking again (as for
            // `stale`).
            if let Some(plan) = from_writers.take() {
                lap.stage(crate::prepsplit::stage::UNDER);
                let settling = std::time::Instant::now();
                from_writers = self.from_writers_checked(&mut submitted, runs, &parts, plan);
                // (Flights may have landed: title memory written.)
                if from_writers.is_none() {
                    crate::watch::ask_once(&ranges);
                }
                settled += settling.elapsed();
                lap.beside(crate::prepsplit::beside::SETTLES);
            }
        } else if behind && !stale_under_flights(runs).is_empty() {
            lap.stage(crate::prepsplit::stage::UNDER);
            let settling = std::time::Instant::now();
            self.settle(&mut submitted, WHY_STALE);
            settled += settling.elapsed();
            lap.beside(crate::prepsplit::beside::SETTLES);
        }
        lap.stage(crate::prepsplit::stage::UNDER);
        #[cfg(feature = "diagnostics")]
        split.part(1);
        // What flights in the air may write.
        let air = line().written.clone();
        stage.next("submit: refreshes ahead of writes");
        // After every wait of this submission (for writers, stale ranges, a
        // settle): what the refreshes leave alone is decided by the fence as
        // it is now, not as it was before those waits.
        if refresh_from_writers() || crate::shadow::any_ahead() {
            // SAFETY: our fence.
            fence_before_refreshes(unsafe { self.fence.GetCompletedValue() });
        }
        if under_others_counted() {
            hash_sent_under();
        }
        let mut _planned_ahead = PlannedAheadGuard::new(
            refresh_from_writers_mode() == 2,
            from_writers.as_ref().map(|p| p.0.as_slice()).unwrap_or(&[]),
        );
        lap.stage(crate::prepsplit::stage::AIR);
        if refresh_front() {
            batch.refresh_front(runs, &parts);
        } else if ahead_of_writes() {
            batch.refresh_ahead(runs, |list, i| own.as_ref().is_some_and(|own| own.takes(list, i)));
        }
        lap.stage(crate::prepsplit::stage::FRONT);
        stage.next("submit: the lists' steps");
        for list in runs {
            list.run_deferred(&mut batch, &air, |i| own.as_ref().is_some_and(|own| own.takes(list, i)));
            firsts.push(lists.len());
            if let Some(prelude) = list.prelude() {
                lists.push(Some(prelude));
            }
            lists.push(list.list.cast().ok());
        }
        lap.stage(crate::prepsplit::stage::STEPS);
        batch.fill();
        stage.next("submit: the last refreshes");
        batch.flush();
        crate::watch::ask_once_end();
        lap.stage(crate::prepsplit::stage::FLUSH);
        #[cfg(feature = "diagnostics")]
        split.part(2);
        stage.next("submit: snapshots");
        // The snapshots of the ranges shaders may write, if they were left
        // for now (`crate::shadow::wide_back`): the refreshes are done, the
        // lists have not gone to the card.
        {
            #[cfg(feature = "diagnostics")]
            let snapshots = std::time::Instant::now();
            crate::shadow::take_snapshots();
            #[cfg(feature = "diagnostics")]
            crate::copystat::add(crate::copystat::C::SnapshotUs, snapshots.elapsed().as_micros() as u64);
        }
        lap.stage(crate::prepsplit::stage::SNAPSHOTS);
        #[cfg(feature = "diagnostics")]
        split.part(3);
        stage.next("submit: copies in the card's memory");
        // Copies in the card's memory: what changed on their CPU side goes
        // up ahead of the lists, and a compare of what the shaders may
        // write follows them in the same submission.
        let flown = late && relay();
        // (Published: the thread that sends it waits, for the flights ahead.)
        if flown && !publish && self.card_results_low() {
            lap.stage(crate::prepsplit::stage::DECLARE);
            let settling = std::time::Instant::now();
            self.settle(&mut submitted, WHY_MOST);
            settled += settling.elapsed();
            lap.beside(crate::prepsplit::beside::SETTLES);
        }
        // What shaders may write through views they pick: last, so that no
        // refresh of this submission leaves it alone.
        crate::passframe::prepared(runs.iter().map(|l| &l.pass_note));
        let picked = crate::picked::declare(runs);
        for (shadow, at, len) in &picked.written {
            shadow.writing(*at, *len);
        }
        let declared = declared_writes(runs);
        if crate::watch::census_on() {
            for (_, ranges) in &declared {
                for &(from, to) in ranges {
                    crate::watch::census_note_card_write(from, to.saturating_sub(from));
                }
            }
            for &(_, at, len) in &picked.written {
                crate::watch::census_note_card_write(at, len);
            }
        }
        lap.stage(crate::prepsplit::stage::DECLARE);
        // Published: what goes up is taken here, before the next
        // submission's steps and refreshes write the CPU sides; the list that
        // sends it is recorded by the thread that sends ([`split_send`]).
        let (card, take) = if publish {
            (None, self.card_take(&declared, &picked))
        } else {
            (self.card_before(&declared, &picked, flown), None)
        };
        lap.stage(crate::prepsplit::stage::CARD);
        // Behind the copies in the card's memory brought up to date, ahead
        // of the lists: the writers' bytes over what the refreshes sent.
        _planned_ahead.clear();
        let mut from_writers_list = None;
        if let Some(plan) = from_writers.take() {
            if publish {
                from_writers_list = self.record_from_writers(plan, *submitted + 1, this_submission, true);
            } else {
                self.send_from_writers(plan, *submitted + 1, this_submission);
            }
            if refresh_from_writers_mode() == 2 && late {
                let key = crate::passframe::key(crate::passframe::Kind::Ahead);
                crate::passframe::fired(crate::passframe::Kind::Ahead, crate::frame::current(), crate::passframe::line_frame());
                crate::shadow::record_ahead_frame(key, this_submission);
            }
        }
        lap.stage(crate::prepsplit::stage::WRITERS);
        // The sends are taken: from here on the references hold what the
        // copies in the lists put.
        for (shadow, at, bytes) in batch.placed.drain(..) {
            shadow.placed_copy(at, &bytes);
        }
        // A title list can leave a buffer promoted to COPY_DEST. Buffers
        // decay to COMMON between ExecuteCommandLists calls, so submit
        // the compare separately before signalling this submission's fence.
        let check = card.as_ref().and_then(|c| c.check.clone()).map(|list| [Some(list)]);
        lap.stage(crate::prepsplit::stage::PLACED);
        #[cfg(feature = "diagnostics")]
        split.part(4);
        if publish {
            // Its fence value now, under the lock: what is sent later, by
            // any thread, signals a higher one. The rest is the sender's
            // ([`Host::send_published`]).
            *submitted += 1;
            if refresh_from_writers_mode() == 2 && crate::shadow::any_ahead() {
                crate::shadow::extend_ahead_for_frame(crate::passframe::key(crate::passframe::Kind::Ahead), *submitted);
            }
            let back = crate::picked::with(declared, &picked.written);
            let mut texture_back_ranges = Vec::new();
            let backs = crate::perf::READBACK_PENDING.on();
            for list in runs {
                texture_back_ranges.extend(list.deferred().readback_ranges(backs));
            }
            let writes = runs.iter().flat_map(|l| l.deferred().writes.clone()).collect();
            SUBMISSION_US[0].fetch_add(started.elapsed().saturating_sub(settled).as_micros() as u64, Ordering::Relaxed);
            lap.stage(crate::prepsplit::stage::TAIL);
            lap.prepared();
            submitting(0, 0);
            #[cfg(feature = "diagnostics")]
            crate::copystat::submission_ends(lock);
            let handoff = Handoff {
                number: this_submission,
                fence: *submitted,
                lists,
                firsts,
                parts,
                take,
                from_writers: from_writers_list,
                flown,
                heaps: heaps_synced,
            };
            let sent = Sent {
                number: this_submission,
                card: None,
                back,
                own,
                texture_back_ranges,
                writes,
                handoff: Some(Box::new(handoff)),
            };
            working(was_working);
            lap.beside(crate::prepsplit::beside::SENDING);
            return Some((submitted, sent));
        }
        stage.next("submit: waiting for the heaps' records");
        {
            let _heaps = crate::prepsplit::sub(crate::prepsplit::sub::HEAPS_WAIT);
            drop(heaps_synced);
        }
        // The slots that waited for a texture's host copy, before the
        // lists that may read them run.
        {
            let _waiting = crate::prepsplit::sub(crate::prepsplit::sub::MAKE_WAITING);
            crate::descriptor::make_waiting();
        }
        #[cfg(feature = "diagnostics")]
        split.part(15);
        let prepared = std::time::Instant::now();
        lap.stage(crate::prepsplit::stage::TAIL);
        lap.prepared();
        stage.next("submit: sending");
        // When it runs on the card, for the timeline.
        #[cfg(feature = "diagnostics")]
        let stamp = stamps::take();
        #[cfg(feature = "diagnostics")]
        if let Some((ahead, behind)) = stamp.and_then(stamps::lists) {
            lists.insert(0, Some(ahead));
            lists.push(Some(behind));
            firsts.iter_mut().for_each(|first| *first += 1);
        }
        #[cfg(feature = "diagnostics")]
        let sending = crate::timeline::ticks();
        if late {
            *submitted += 1;
            #[cfg(feature = "diagnostics")]
            if let Some([front, behind]) = self.span_lists() {
                lists.insert(0, Some(front));
                lists.push(Some(behind));
                firsts.iter_mut().for_each(|first| *first += 1);
            }
            let cuts: Vec<usize> = parts.iter().filter_map(|&n| firsts.get(n).copied()).collect();
            // SAFETY: closed lists; the fence is ours.
            let signalled = unsafe {
                let mut from = 0;
                for to in cuts.into_iter().chain([lists.len()]) {
                    self.queue.ExecuteCommandLists(&lists[from..to]);
                    from = to;
                }
                if let Some(check) = &check {
                    self.queue.ExecuteCommandLists(check);
                }
                self.queue.Signal(&self.fence, *submitted)
            };
            awake::sent(&self.device);
            #[cfg(feature = "diagnostics")]
            crate::timeline::sent(sending, *submitted, stamp);
            self.card_sent();
            stage.next("submit: noting what is in the air");
            if let Err(e) = signalled {
                fail(format_args!("a submission sent ahead could not be followed by a signal ({e})"));
            }
            if refresh_from_writers_mode() == 2 && crate::shadow::any_ahead() {
                crate::shadow::extend_ahead_for_frame(crate::passframe::key(crate::passframe::Kind::Ahead), *submitted);
            }
            #[cfg(feature = "diagnostics")]
            split.part(5);
            let back = crate::picked::with(declared, &picked.written);
            let mut texture_back_ranges = Vec::new();
            let backs = crate::perf::READBACK_PENDING.on();
            for list in runs {
                texture_back_ranges.extend(list.deferred().readback_ranges(backs));
            }
            let writes = runs.iter().flat_map(|l| l.deferred().writes.clone()).collect();
            SUBMISSION_US[0].fetch_add((prepared - started).saturating_sub(settled).as_micros() as u64, Ordering::Relaxed);
            submitting(0, 0);
            #[cfg(feature = "diagnostics")]
            crate::copystat::submission_ends(lock);
            let sent = Sent {
                number: this_submission,
                card,
                back,
                own,
                texture_back_ranges,
                writes,
                handoff: None,
            };
            working(was_working);
            lap.beside(crate::prepsplit::beside::SENDING);
            return Some((submitted, sent));
        }
        // Diagnostics: each list on its own, timed (`VICTORY_GPU_TIMING`).
        #[cfg(feature = "diagnostics")]
        let groups: Vec<&[Option<ID3D12CommandList>]> = if timing() {
            firsts
                .iter()
                .zip(firsts.iter().skip(1).chain([&lists.len()]))
                .map(|(&a, &b)| &lists[a..b])
                .collect()
        } else {
            vec![&lists[..]]
        };
        #[cfg(not(feature = "diagnostics"))]
        let groups = [&lists[..]];
        submitting(2, runs.len());
        for (i, group) in groups.iter().enumerate() {
            *submitted += 1;
            let started = std::time::Instant::now();
            // SAFETY: closed lists; the fence and event are ours.
            unsafe {
                self.queue.ExecuteCommandLists(group);
                if i + 1 == groups.len() && let Some(check) = &check {
                    self.queue.ExecuteCommandLists(check);
                }
                self.card_sent();
                let waited = self
                    .queue
                    .Signal(&self.fence, *submitted)
                    .and_then(|()| self.fence.SetEventOnCompletion(*submitted, self.event));
                #[cfg(feature = "diagnostics")]
                crate::timeline::sent(sending, *submitted, stamp);
                match waited {
                    Ok(()) => {
                        working(false);
                        #[cfg(feature = "diagnostics")]
                        let _card = crate::timeline::card_wait(Some(*submitted));
                        WaitForSingleObject(self.event, INFINITE);
                        stood(started);
                        working(true);
                    }
                    Err(e) => tracing::warn!(error = %e, "host submission not waited for"),
                }
            }
            // With timing on each group is one of `runs`: every
            // command's time on the card goes to the sums by pipeline.
            #[cfg(feature = "diagnostics")]
            if timing() {
                // SAFETY: a plain query.
                let frequency = unsafe { self.queue.GetTimestampFrequency() }.unwrap_or(1);
                for (ms, op) in runs[i].slowest(frequency, usize::MAX) {
                    crate::copystat::command_took(&op, ms);
                }
            }
            // A submission of one list was never named here (`groups.len()
            // > 1` was the test): the two 50 ms lists of the gameplay
            // frame, each a submission of its own, printed nothing.
            #[cfg(feature = "diagnostics")]
            if timing() && started.elapsed() > std::time::Duration::from_millis(50) {
                // SAFETY: a plain query.
                let frequency = unsafe { self.queue.GetTimestampFrequency() }.unwrap_or(1);
                let commands = runs[i].notes.lock().unwrap_or_else(|e| e.into_inner()).len();
                tracing::warn!(ms = started.elapsed().as_millis(), commands, "slow host list");
                for (ms, op) in runs[i].slowest(frequency, 6) {
                    tracing::warn!("slow list command, {ms:.1} ms: {op}");
                }
            }
            let _ = (i, started);
        }
        // (A synchronous submission: its wait for the card with it.)
        lap.beside(crate::prepsplit::beside::SENDING);
        let _ = &firsts;
        FINISHED.store(this_submission, Ordering::Release);
        bury(this_submission, burial::SUBMIT);
        let gpu = prepared.elapsed();
        SUBMISSION_US[0].fetch_add((prepared - started).as_micros() as u64, Ordering::Relaxed);
        SUBMISSION_US[1].fetch_add(gpu.as_micros() as u64, Ordering::Relaxed);
        #[cfg(feature = "diagnostics")]
        crate::copystat::card_waited(gpu.as_micros() as u64, || {
            let pipelines: std::collections::BTreeSet<String> = runs
                .iter()
                .flat_map(|l| l.pipelines.lock().unwrap_or_else(|e| e.into_inner()).clone())
                .collect();
            let text = format!("{} lists, pipelines {pipelines:?}", runs.len());
            text.chars().take(1200).collect()
        });
        // The host resets a device whose submission runs for about 2 s.
        if gpu > std::time::Duration::from_millis(250) {
            let pipelines: std::collections::BTreeSet<String> = runs
                .iter()
                .flat_map(|l| l.pipelines.lock().unwrap_or_else(|e| e.into_inner()).clone())
                .collect();
            tracing::warn!(ms = gpu.as_millis(), lists = runs.len(), ?pipelines, "slow host submission");
        }
        // SAFETY: a plain query.
        if unsafe { self.device.GetDeviceRemovedReason() }.is_err() {
            fail(format_args!(
                "host GPU device removed after a submission of {} lists{}{}",
                runs.len(),
                self.removal_data(runs),
                last_notes(runs)
            ));
        }
        submitting(3, runs.len());
        stage.next("submit: copying back");
        // What shaders wrote goes back before the bottom-of-pipe writes,
        // which tell the title the GPU is done; each range once per
        // submission, however many dispatches declared it (the world's
        // passes declare the same big ranges dozens of times).
        let copying = std::time::Instant::now();
        // For copies in the card's memory the compare has run there: the
        // pieces that differ are fetched and merged.
        if let Some(card) = &card {
            self.card_back(card, &mut submitted, &mut std::collections::HashSet::new());
        }
        let back = crate::picked::with(declared, &picked.written);
        hand_back(&back);
        if let Some(card) = card {
            self.card_done(card);
        }
        #[cfg(feature = "diagnostics")]
        if !back.is_empty() {
            crate::copystat::add(crate::copystat::C::BackSubmissions, 1);
        }
        // Nothing of this submission goes back to the title: no range of
        // shader writes, no value written when it is done. The wait for
        // such a one is only for order and for what the card still holds.
        #[cfg(feature = "diagnostics")]
        if back.is_empty() && runs.iter().all(|l| l.deferred().writes.is_empty()) {
            use crate::copystat::{C, add};
            add(C::NothingBack, 1);
            add(C::NothingBackUs, gpu.as_micros() as u64);
        }
        COPY_BACK[0].fetch_add(copying.elapsed().as_micros() as u64, Ordering::Relaxed);
        // (`texback_dedupe`: not across a list whose values are written.)
        let plan = texback_plan(runs, |list| !list.deferred().writes.is_empty());
        for (n, list) in runs.iter().enumerate() {
            // Read backs first: a value written at the bottom of the pipe
            // may be what tells the title that they are there.
            read_backs_but(list, plan.as_ref().map_or(&[][..], |p| &p[n][..]));
            for &(at, what, bytes) in &list.deferred().writes {
                what.write(at as *mut u8, bytes);
            }
        }
        self.log_messages();
        submitting(0, 0);
        #[cfg(feature = "diagnostics")]
        crate::copystat::submission_ends(lock);
        // With the relay: nothing is in the air now, so no fetch still to
        // be merged is older than the sends to card copies so far, and
        // their notes can go.
        if relay() {
            crate::shadow::relay_fetched(*QUEUE_ORDER.lock().unwrap_or_else(|e| e.into_inner()));
        }
        working(was_working);
        None
    }

    /// With `VICTORY_D3D12_DRED`: the faulting address and the allocations
    /// it lies in (by the names we give them) or the title memory copy just
    /// below it; for each list that did not finish, the command it stopped
    /// at and what the draws and dispatches in flight there run (or, in
    /// lists that never started, the pipelines they bind).
    fn removal_data(&self, runs: &[&HostList]) -> String {
        let Ok(dred) = self.device.cast::<ID3D12DeviceRemovedExtendedData1>() else {
            return String::new();
        };
        let mut text = String::new();
        let mut fault_va = None;
        // SAFETY: the outputs are the runtime's, valid while the device
        // lives; nodes are walked as linked, histories have their counts.
        unsafe {
            if let Ok(fault) = dred.GetPageFaultAllocationOutput1()
                && fault.PageFaultVA != 0
            {
                let va = fault.PageFaultVA;
                fault_va = Some(va);
                text.push_str(&format!("; page fault at {va:#x}"));
                for (what, head) in [
                    ("inside", fault.pHeadExistingAllocationNode),
                    ("inside freed", fault.pHeadRecentFreedAllocationNode),
                ] {
                    let mut names = Vec::new();
                    let mut node = head;
                    while let Some(n) = node.as_ref()
                        && names.len() < 8
                    {
                        let name = if n.ObjectNameW.is_null() {
                            "unnamed".to_owned()
                        } else {
                            n.ObjectNameW.to_string().unwrap_or_default()
                        };
                        names.push(format!("{name} (type {})", n.AllocationType.0));
                        node = n.pNext;
                    }
                    if !names.is_empty() {
                        text.push_str(&format!("; {what} {names:?}"));
                    }
                }
                text.push_str(&crate::shadow::near(va));
                text.push_str(&crate::descriptor::host::near_heaps(va));
                #[cfg(feature = "diagnostics")]
                text.push_str(&crate::book::at_loss(va));
            }
            // The plain output: the extended one (with marker texts) came
            // back without stopped lists on this host.
            if dred_faults() {
                return text;
            }
            let crumbs = match dred.GetAutoBreadcrumbsOutput() {
                Ok(crumbs) => crumbs,
                Err(e) => {
                    text.push_str(&format!("; no breadcrumbs ({e})"));
                    return text;
                }
            };
            // Every list's progress (done/count), in the runtime's order.
            let mut progress = Vec::new();
            let mut node = crumbs.pHeadAutoBreadcrumbNode;
            while let Some(p) = node.as_ref() {
                let done = p.pLastBreadcrumbValue.as_ref().copied().unwrap_or(0);
                let ours = p.pCommandList.as_ref().map(|l| l.as_raw());
                let index = runs.iter().position(|r| Some(r.list.as_raw()) == ours);
                progress.push(format!("{done}/{} {index:?}", p.BreadcrumbCount));
                node = p.pNext;
            }
            text.push_str(&format!("; breadcrumbs (done/count, list) {progress:?}"));
            let mut plain = crumbs.pHeadAutoBreadcrumbNode;
            while let Some(p) = plain.as_ref() {
                let done = p.pLastBreadcrumbValue.as_ref().copied().unwrap_or(0);
                if done < p.BreadcrumbCount && !p.pCommandHistory.is_null() {
                    let history =
                        std::slice::from_raw_parts(p.pCommandHistory, p.BreadcrumbCount as usize);
                    text.push_str(&format!(
                        "; a list stopped at command {done} of {} (op {})",
                        p.BreadcrumbCount, history[done as usize].0
                    ));
                    let list = p.pCommandList.as_ref().map(|l| l.as_raw());
                    let run = runs.iter().find(|r| Some(r.list.as_raw()) == list);
                    let named = [
                        (!p.pCommandListDebugNameW.is_null()).then(|| p.pCommandListDebugNameW.to_string().unwrap_or_default()),
                        (!p.pCommandListDebugNameA.is_null()).then(|| {
                            std::ffi::CStr::from_ptr(p.pCommandListDebugNameA.cast()).to_string_lossy().into_owned()
                        }),
                    ]
                    .into_iter()
                    .flatten()
                    .next()
                    .unwrap_or_default();
                    text.push_str(&format!(" of \"{named}\""));
                    // Not one of the caller's: by the name.
                    #[cfg(feature = "diagnostics")]
                    let by_name = list_number(&named).and_then(|n| {
                        let all = LIST_NOTES.lock().unwrap_or_else(|e| e.into_inner());
                        all.get(&n).map(|(notes, pipelines, _)| (notes.upgrade(), pipelines.upgrade()))
                    });
                    #[cfg(feature = "diagnostics")]
                    let indirects = run.map(|r| r.indirects.clone()).or_else(|| {
                        let n = list_number(&named)?;
                        LIST_NOTES.lock().unwrap_or_else(|e| e.into_inner()).get(&n)?.2.upgrade()
                    });
                    #[cfg(not(feature = "diagnostics"))]
                    #[allow(clippy::type_complexity)]
                    let by_name: Option<(Option<()>, Option<std::sync::Arc<Mutex<std::collections::BTreeSet<String>>>>)> = None;
                    #[cfg(feature = "diagnostics")]
                    let noted = run.map(|r| r.notes.clone()).or_else(|| by_name.as_ref().and_then(|b| b.0.clone()));
                    let bound = run.map(|r| r.pipelines.clone()).or_else(|| by_name.as_ref().and_then(|b| b.1.clone()));
                    // The k-th marker command is the k-th note.
                    #[cfg(feature = "diagnostics")]
                    let markers: Vec<(u32, String)> = noted.map_or_else(Vec::new, |notes| {
                        let notes = notes.lock().unwrap_or_else(|e| e.into_inner());
                        history
                            .iter()
                            .enumerate()
                            .filter(|(_, op)| **op == D3D12_AUTO_BREADCRUMB_OP_SETMARKER)
                            .zip(notes.iter())
                            .map(|((at, _), (note, range))| {
                                let place = fault_va.zip(*range).map(|(va, r)| fault_in(va, r));
                                (at as u32, format!("{note}{}", place.unwrap_or_default()))
                            })
                            .collect()
                    });
                    #[cfg(not(feature = "diagnostics"))]
                    let markers: Vec<(u32, String)> = Vec::new();
                    #[cfg(not(feature = "diagnostics"))]
                    let _ = fault_va;
                    if done > 0 {
                        text.push_str(&in_flight(history, &markers, done as usize));
                    }
                    #[cfg(feature = "diagnostics")]
                    if let Some(indirects) = indirects {
                        text.push_str(&indirects_around(history, done as usize, &indirects));
                    }
                    // (Without markers a list that stopped midway says what
                    // it may have been at only by what it binds.)
                    if (done == 0 || markers.is_empty())
                        && let Some(bound) = bound
                    {
                        let pipelines = bound.lock().unwrap_or_else(|e| e.into_inner());
                        text.push_str(&format!(", its pipelines {pipelines:?}"));
                    }
                }
                plain = p.pNext;
            }
        }
        text
    }

    /// Moves the debug layer's messages into our log; returns the first
    /// error among them.
    pub(crate) fn log_messages(&self) -> Option<String> {
        let Some(queue) = &self.messages else {
            return None;
        };
        let mut first_error = None;
        // SAFETY: each message is read into a buffer of the size the queue
        // reports, then the queue is emptied.
        unsafe {
            for i in 0..queue.GetNumStoredMessages() {
                let mut size = 0;
                if queue.GetMessage(i, None, &mut size).is_err() || size == 0 {
                    continue;
                }
                let mut buffer = vec![0u64; size.div_ceil(8)];
                let message = buffer.as_mut_ptr().cast::<D3D12_MESSAGE>();
                if queue.GetMessage(i, Some(message), &mut size).is_ok() {
                    let m = &*message;
                    let text = std::slice::from_raw_parts(m.pDescription, m.DescriptionByteLength);
                    let text = String::from_utf8_lossy(text);
                    let text = text.trim_end_matches('\0');
                    tracing::warn!(id = m.ID.0, severity = m.Severity.0, "D3D12: {text}");
                    if m.Severity.0 <= D3D12_MESSAGE_SEVERITY_ERROR.0 && first_error.is_none() {
                        first_error = Some(text.to_owned());
                    }
                }
            }
            queue.ClearStoredMessages();
        }
        first_error
    }

    /// Interval (ms) before [`Host::present`] drains all flights for [`sweep`]
    /// when `late_free_present()` is active (`PR #340`: 15 s when unpressured,
    /// 1.5 s under memory pressure, or `VICTORY_SWEEP_EVERY_MS`).
    pub(crate) fn sweep_every_ms(pressured: bool) -> u64 {
        static OVERRIDE: OnceLock<Option<u64>> = OnceLock::new();
        let configured = *OVERRIDE.get_or_init(|| {
            std::env::var("VICTORY_SWEEP_EVERY_MS")
                .ok()
                .and_then(|v| v.trim().parse::<u64>().ok())
                .filter(|&v| v > 0)
        });
        configured.unwrap_or(if pressured { 1_500 } else { 15_000 })
    }

    /// A host render target view of `resource`, valid until it is recorded.
    pub(crate) fn rtv(
        &self,
        resource: Option<&ID3D12Resource>,
        desc: Option<&D3D12_RENDER_TARGET_VIEW_DESC>,
    ) -> D3D12_CPU_DESCRIPTOR_HANDLE {
        let slot = self.next_rtv.fetch_add(1, Ordering::Relaxed) % RTV_RING;
        let handle = D3D12_CPU_DESCRIPTOR_HANDLE {
            ptr: self.rtv_cpu + (slot * self.rtv_size) as usize,
        };
        // SAFETY: a slot of our heap and a live resource, or none with a
        // description (a typed null view).
        unsafe {
            self.device
                .CreateRenderTargetView(resource, desc.map(|d| d as *const _), handle);
        }
        handle
    }

    /// A host depth view of `resource`, valid until it is recorded.
    pub(crate) fn dsv(
        &self,
        resource: &ID3D12Resource,
        desc: Option<&D3D12_DEPTH_STENCIL_VIEW_DESC>,
    ) -> D3D12_CPU_DESCRIPTOR_HANDLE {
        let slot = self.next_dsv.fetch_add(1, Ordering::Relaxed) % RTV_RING;
        let handle = D3D12_CPU_DESCRIPTOR_HANDLE {
            ptr: self.dsv_cpu + (slot * self.dsv_size) as usize,
        };
        // SAFETY: a slot of our heap and a live resource.
        unsafe {
            self.device
                .CreateDepthStencilView(resource, desc.map(|d| d as *const _), handle);
        }
        handle
    }

    /// 1-descriptor shader-visible CBV/SRV/UAV fallback heap for directly-indexed root signatures.
    pub(crate) fn fallback_view_heap(&self) -> Option<&ID3D12DescriptorHeap> {
        self.fallback_view
            .get_or_init(|| {
                // SAFETY: plain 1-descriptor shader-visible heap + null SRV initialization.
                unsafe {
                    let heap: ID3D12DescriptorHeap = self
                        .device
                        .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                            Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                            NumDescriptors: 1,
                            Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                            NodeMask: 0,
                        })
                        .ok()?;
                    let desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
                        Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R32_UINT,
                        ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
                        Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                        Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                            Buffer: D3D12_BUFFER_SRV::default(),
                        },
                    };
                    self.device.CreateShaderResourceView(
                        None,
                        Some(&desc),
                        heap.GetCPUDescriptorHandleForHeapStart(),
                    );
                    Some(heap)
                }
            })
            .as_ref()
    }

    /// 1-descriptor shader-visible Sampler fallback heap for directly-indexed root signatures.
    pub(crate) fn fallback_sampler_heap(&self) -> Option<&ID3D12DescriptorHeap> {
        self.fallback_sampler
            .get_or_init(|| {
                // SAFETY: plain 1-descriptor shader-visible sampler heap initialization.
                unsafe {
                    let heap: ID3D12DescriptorHeap = self
                        .device
                        .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                            Type: D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER,
                            NumDescriptors: 1,
                            Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                            NodeMask: 0,
                        })
                        .ok()?;
                    let desc = D3D12_SAMPLER_DESC {
                        Filter: D3D12_FILTER_MIN_MAG_MIP_POINT,
                        AddressU: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
                        AddressV: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
                        AddressW: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
                        MaxLOD: f32::MAX,
                        ..Default::default()
                    };
                    crate::pipeline::create_sampler(&self.device, &desc, heap.GetCPUDescriptorHandleForHeapStart());
                    Some(heap)
                }
            })
            .as_ref()
    }
}

mod host_list;

/// The numbers of [`HostList::epoch`].
fn next_epoch() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// A table by a copy's address.
pub(crate) type ByCopy<T> = std::collections::HashMap<usize, T, std::hash::BuildHasherDefault<AddressHash>>;

/// A hash for addresses of ours: the bits that tell them apart, spread. The
/// tables it serves are asked 40,000 times a frame, and hold no one's keys
/// but our own.
#[derive(Default)]
pub(crate) struct AddressHash(u64);

impl std::hash::Hasher for AddressHash {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.write_usize(usize::from(b));
        }
    }
    fn write_usize(&mut self, n: usize) {
        let h = (self.0.rotate_left(5) ^ n as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        self.0 = h ^ (h >> 32);
    }
    fn write_u64(&mut self, n: u64) {
        self.write_usize(n as usize);
    }
    fn write_u32(&mut self, n: u32) {
        self.write_usize(n as usize);
    }
}

/// Since the last frame-rate line, nanoseconds of the submitting thread's
/// preparing: the write-watch asking for a submission; the title's bytes put
/// in under flights' writes; the lists' steps, the refreshes among them; the
/// snapshots; what goes to copies in the card's memory; the lists sent; and
/// of the steps: the refreshes, and the copies and fills (those with the
/// refreshes a copy of title memory flushes). Of the asking, which ranges it
/// is of. Of the refreshes, those before ranges are given to shaders, one
/// copy at a time: nanoseconds, and how many. Ahead of all that: the wait for
/// the submission lock, the steps done on the card planned ([`card_steps`]),
/// the flights waited for, the heaps' records and what is swept; and, at the
/// end, the wait for the heaps' records.
#[cfg(feature = "diagnostics")]
static SPLIT: [std::sync::atomic::AtomicU64; 16] = [const { std::sync::atomic::AtomicU64::new(0) }; 16];

/// Since the last frame-rate line: flushes of refreshes, their refreshes,
/// those known to copy nothing, and those done on several threads.
#[cfg(feature = "diagnostics")]
static FLUSHES: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// Since the last frame-rate line, title writes of ours with
/// [`crate::perf::WRITTEN_AT`]: all flushed as before (an alias, or empty);
/// the refreshes flushed (one read the bytes), or else the textures due
/// (one read them); none.
static WRITTEN_AT: [std::sync::atomic::AtomicU64; 3] = [const { std::sync::atomic::AtomicU64::new(0) }; 3];

/// Since the last frame-rate line, with [`crate::perf::CHEAP_PREP`]: copies
/// of ours into title memory that found what they touch by index
/// ([`Batch::title_written_keyed`]), the items they looked at so, and the
/// items pending when they did (what a walk over all would look at, at most).
static KEYED: [std::sync::atomic::AtomicU64; 3] = [const { std::sync::atomic::AtomicU64::new(0) }; 3];

/// For the frame-rate line, while [`crate::perf::CHEAP_PREP`] is or was on
/// since the last: the fan-outs (`crate::shadow::wide_each_at`) spread and
/// those done on the calling thread alone, the helpers woken and the wait
/// for them; the title writes that found what they touch by index.
fn cheap_prep_line(frames: f64) {
    let f = crate::shadow::fanout_take();
    let k = KEYED.each_ref().map(|n| n.swap(0, Ordering::Relaxed));
    if f.iter().chain(&k).all(|&v| v == 0) {
        return;
    }
    tracing::info!(
        "cheap prep per frame (VICTORY_CHEAP_PREP {}): fan-outs {:.1} spread, {:.1} skipped (done on the calling thread \
         alone), {:.1} helpers woken, {:.2} ms waited for helpers; title writes found by index {:.0}, {:.0} items looked at \
         of {:.0} pending",
        crate::perf::CHEAP_PREP.now_text(),
        f[0] as f64 / frames,
        f[1] as f64 / frames,
        f[2] as f64 / frames,
        f[3] as f64 / 1e6 / frames,
        k[0] as f64 / frames,
        k[1] as f64 / frames,
        k[2] as f64 / frames,
    );
}

/// Since the last frame-rate line: refresh ranges examined and retained after narrow writes.
#[cfg(feature = "diagnostics")]
static KEPT_AHEAD: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// Since the last frame-rate line, where the refreshes' time goes: of all
/// threads, nanoseconds and how many of the textures checked beside them
/// ([`Batch::refresh_front`]) and of the refreshes that copy or ask
/// ([`Batch::update`]); the longest of each; nanoseconds of the
/// submitting thread's spread flushes from handing out to the last done;
/// nanoseconds it spent telling those known to copy nothing before the
/// threads were woken, and how many it looked at so.
#[cfg(feature = "diagnostics")]
static REFRESH_SPLIT: [std::sync::atomic::AtomicU64; 9] = [const { std::sync::atomic::AtomicU64::new(0) }; 9];

/// Counts the time from its start to its drop as a spread flush's
/// ([`REFRESH_SPLIT`]).
#[cfg(feature = "diagnostics")]
struct SpreadTimed(std::time::Instant);

#[cfg(feature = "diagnostics")]
impl Drop for SpreadTimed {
    fn drop(&mut self) {
        REFRESH_SPLIT[6].fetch_add(self.0.elapsed().as_nanos() as u64, Ordering::Relaxed);
    }
}

/// Counts into [`SPLIT`].
#[cfg(feature = "diagnostics")]
struct Split(std::cell::Cell<std::time::Instant>);

#[cfg(feature = "diagnostics")]
impl Split {
    fn begin() -> Split {
        Split(std::cell::Cell::new(std::time::Instant::now()))
    }

    /// Nanoseconds since the last part.
    fn so_far(&self) -> u64 {
        self.0.get().elapsed().as_nanos() as u64
    }

    /// What came since the last part was part `i`.
    fn part(&self, i: usize) {
        let now = std::time::Instant::now();
        SPLIT[i].fetch_add((now - self.0.replace(now)).as_nanos() as u64, Ordering::Relaxed);
    }
}

/// Whether a submission's refreshes of host copies run on several threads,
/// a copy to a thread (`VICTORY_WIDE_REFRESH=0` disables it; `=1` forces it).
///
/// A submission brings some sixty copies up to date, one after the other
/// on the submitting thread: for each, the pages the title wrote are asked
/// for and read through the kernel into the copy. That is the frame line's
/// "copies", 45-50 ms a frame, and the copies have nothing to do with one
/// another: each refresh writes its own copy and its own notes, and reads
/// title memory. With the switch the copies of a flush (four or more) are
/// spread over the threads kept for the snapshots (`crate::shadow::wide`).
/// The write-watch journal and the guards are behind their own locks, as
/// they are for the title's threads.
fn wide_refresh() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        wide_refresh_enabled(
            std::env::var("VICTORY_WIDE_REFRESH").ok().as_deref(),
            std::thread::available_parallelism().ok().map(|n| n.get()),
        )
    })
}

fn wide_refresh_enabled(setting: Option<&str>, logical_cpus: Option<usize>) -> bool {
    match setting {
        Some("1") => true,
        Some("0") => false,
        _ => logical_cpus.is_some_and(|n| n >= 4),
    }
}

#[cfg(test)]
#[path = "host/tests/wide_refresh_tests.rs"]
mod wide_refresh_tests;

/// A submission's refreshes not done yet, merged per buffer copy into the
/// range that covers them: done before a step that writes title memory or
/// gives a range to shaders, and before the lists run.
///
/// Also the textures brought up to date in the submission so far: most
/// lists of a world submission sample the same textures, and a texture in
/// physical-page memory is hashed whole each time it is checked. Checked
/// once, it is checked again only after a step that writes title memory.
#[derive(Default)]
struct Batch {
    /// Shader writes declared in this submission so far (copy, address,
    /// bytes): the same declared again changes nothing (`VICTORY_BATCH_DEDUP`).
    gpu_writes_seen: std::collections::HashSet<(usize, usize, usize), std::hash::BuildHasherDefault<AddressHash>>,
    refreshes: Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize)>,
    /// Where each copy (by address) is in `refreshes`: the list that makes
    /// the heap's buffers ready adds some 4,100 copies, and searching them
    /// for every refresh of a submission was tens of millions of
    /// comparisons a frame.
    index: ByCopy<usize>,
    /// Staging buffers (by address) refreshed since the last title write,
    /// or due to be, each with the title memory it reads (from, to): a
    /// write of ours elsewhere leaves them refreshed
    /// ([`Batch::title_written_at`]).
    textures: ByCopy<(usize, usize)>,
    /// Those due ([`Batch::refresh_textures`]).
    due: Vec<std::sync::Arc<crate::texture::Staging>>,
    /// What copies at their place in the submission's lists put into title
    /// memory ([`place`]): the host copy, the title address, the bytes.
    placed: Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, Vec<u8>)>,
    /// Fills not done yet (destination, source, bytes): [`wide_fills`].
    fills: Vec<(usize, usize, usize)>,
    /// Copies (by address) brought up to date ahead of the steps, and the
    /// range (from, to) ([`Batch::refresh_ahead`]).
    ahead: ByCopy<(usize, usize)>,
    /// `ahead` holds everything the submission refreshes
    /// ([`Batch::refresh_front`]).
    front: bool,
    /// With [`crate::perf::CHEAP_PREP`] (read once a submission): where the
    /// ranges of `fills`, `refreshes`, `due`, `ahead` and `textures` lie, for
    /// [`Batch::title_written_at`]. `None`: as before.
    keyed: Option<Box<Keyed>>,
}

/// [`crate::perf::CHEAP_PREP`]: where the ranges of one kind of a
/// [`Batch`]'s pending work lie, by 1 MiB block of title memory, so that a
/// copy of ours into title memory finds the ones it touches without a walk
/// over all of them (after trustno1-coder #3905, dyshay's
/// profile: a linear sweep on the submitting thread at each submission).
///
/// An item is noted with every block from the one its first byte is in to
/// the one its last byte is in (an empty or reversed range: the block of its
/// start); one over more than [`Where::WIDE`] blocks goes to `wide`, which
/// every write looks at. A range that overlaps a write (`from < end && dst <
/// to`) has a byte inside the write, so its block is one of the write's (an
/// empty or reversed one overlaps only when its start is inside the write):
/// the items found are all those that overlap, and maybe others, which the
/// caller checks against the item's range as it is now. Items let go stay
/// noted until [`Where::clear`]; the caller finds them gone or elsewhere.
#[derive(Default)]
struct Where {
    /// Block -> one more than the newest node of it (0: none).
    heads: ByCopy<u32>,
    /// (item, one more than the next node of the same block).
    nodes: Vec<(usize, u32)>,
    /// Items over more than [`Where::WIDE`] blocks.
    wide: Vec<usize>,
}

impl Where {
    /// 1 MiB blocks.
    const SHIFT: u32 = 20;
    /// More blocks than this: [`Where::wide`].
    const WIDE: usize = 64;

    /// The blocks of `[from, to)` as [`Where`] counts them.
    fn blocks(from: usize, to: usize) -> (usize, usize) {
        (from >> Self::SHIFT, (to.max(from.saturating_add(1)) - 1) >> Self::SHIFT)
    }

    /// `item` covers `[from, to)` (from now on, or now more of it).
    fn note(&mut self, item: usize, from: usize, to: usize) {
        let (first, last) = Self::blocks(from, to);
        if last - first >= Self::WIDE {
            self.wide.push(item);
            return;
        }
        for block in first..=last {
            let head = self.heads.entry(block).or_insert(0);
            self.nodes.push((item, *head));
            *head = self.nodes.len() as u32;
        }
    }

    /// Whether a write of `[dst, end)` (not empty) is narrow enough to look
    /// up by block.
    fn narrow(dst: usize, end: usize) -> bool {
        let (first, last) = Self::blocks(dst, end);
        last - first < Self::WIDE
    }

    /// Calls `found` with each item noted in a block of `[dst, end)` (not
    /// empty; an item may come more than once) and each wide one, until it
    /// says yes; whether it did.
    fn find(&self, dst: usize, end: usize, mut found: impl FnMut(usize) -> bool) -> bool {
        if self.wide.iter().any(|&item| found(item)) {
            return true;
        }
        let (first, last) = Self::blocks(dst, end);
        for block in first..=last {
            let mut at = self.heads.get(&block).copied().unwrap_or(0);
            while at != 0 {
                let (item, next) = self.nodes[at as usize - 1];
                if found(item) {
                    return true;
                }
                at = next;
            }
        }
        false
    }

    fn clear(&mut self) {
        if !self.nodes.is_empty() || !self.wide.is_empty() {
            self.heads.clear();
            self.nodes.clear();
            self.wide.clear();
        }
    }
}

/// [`Batch::keyed`]: a [`Where`] for each kind a copy of ours into title
/// memory looks at. Items: a fill's and a texture due's place in its list,
/// a refresh's, a range's and a texture's copy (by address).
#[derive(Default)]
struct Keyed {
    fills: Where,
    refreshes: Where,
    due: Where,
    ahead: Where,
    textures: Where,
    /// Kept for [`Batch::title_written_keyed`]'s keys to forget.
    gone: Vec<usize>,
}

/// Whether the copies that a submission's shaders write are brought up to
/// date together, on several threads, ahead of its steps
/// (`VICTORY_REFRESH_AHEAD=0`: each before the step that gives it to them).
///
/// 580 copies a frame, one after the other on the submitting thread, 3.4 to
/// 6.5 ms (session play-1125-0203).
fn ahead_of_writes() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_REFRESH_AHEAD").is_none_or(|v| v != "0") && wide_refresh() && crate::watch::light())
}

/// Whether everything a submission refreshes is brought up to date in one go,
/// on several threads, ahead of its steps (`VICTORY_REFRESH_FRONT=1`, and with
/// `VICTORY_JOIN_PARTS`, which needs it; else in groups where the steps ask
/// for it). Measured on its own at nothing (run submit-1: refreshes 17.1 ms a
/// frame without, 18.3 with).
///
/// A submission's refreshes were done in up to five groups one after the other
/// (the copies its shaders write, those between its steps, what is left),
/// each ending with the threads waiting for the last copy; and the submitting
/// thread went over all the steps once for each question it has (what to ask
/// about, what flights may write too, what shaders write). A refresh may come
/// earlier than its step: the title's bytes are the same until a step writes
/// title memory, and behind such a step everything is asked for again, as it
/// was.
fn refresh_front() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    ahead_of_writes() && (joins_asked().0 > 1 || *ON.get_or_init(|| crate::switch::on("VICTORY_REFRESH_FRONT")))
}

/// Per copy what is refreshed in front of a submission's steps, as
/// [`written_spans`]'s but of all copies, up to the copy's first write by
/// shaders in each part of the submission (`Touch::Part`: another begins).
/// What a part refreshes of a copy it has given to its shaders stays where it
/// stands: around what they write. What a later part refreshes is the
/// title's bytes of before either.
fn front_spans(steps: impl Iterator<Item = Touch>) -> Vec<(usize, usize, usize)> {
    let mut at: ByCopy<usize> = ByCopy::default();
    // (Copy, from, to), in the order they come, and the part that gave it to
    // shaders last.
    let mut spans: Vec<(usize, usize, usize)> = Vec::new();
    let mut given: Vec<u32> = Vec::new();
    let (mut part, mut last) = (1, usize::MAX);
    for step in steps {
        match step {
            Touch::Refresh(copy, from, to) => {
                // (Most come several times on end.)
                let i = if spans.get(last).is_some_and(|s| s.0 == copy) {
                    last
                } else {
                    *at.entry(copy).or_insert_with(|| {
                        spans.push((copy, usize::MAX, 0));
                        given.push(0);
                        spans.len() - 1
                    })
                };
                last = i;
                if given[i] != part {
                    let span = &mut spans[i];
                    (span.1, span.2) = (span.1.min(from), span.2.max(to));
                }
            }
            Touch::Write(copy) => {
                let i = *at.entry(copy).or_insert_with(|| {
                    spans.push((copy, usize::MAX, 0));
                    given.push(0);
                    spans.len() - 1
                });
                given[i] = part;
            }
            Touch::Part => part += 1,
            Touch::Title | Touch::Nothing => {}
        }
    }
    spans.retain(|s| s.1 < s.2);
    spans
}

/// What a step is to the copies' refreshes, for [`written_spans`].
enum Touch {
    /// A refresh of a copy (by address), from, to.
    Refresh(usize, usize, usize),
    /// The copy is given to shaders.
    Write(usize),
    /// Title memory is written.
    Title,
    Nothing,
    /// Another part of the submission begins.
    Part,
}

/// Of `steps`, up to the first that writes title memory: the copies given to
/// shaders, each with the range its refreshes before that cover.
fn written_spans(steps: impl Iterator<Item = Touch>) -> Vec<(usize, usize, usize)> {
    // (From, to, given to shaders.)
    let mut spans: ByCopy<(usize, usize, bool)> = ByCopy::default();
    for step in steps {
        match step {
            Touch::Refresh(copy, from, to) => {
                let span = spans.entry(copy).or_insert((from, to, false));
                if !span.2 {
                    (span.0, span.1) = (span.0.min(from), span.1.max(to));
                }
            }
            // (Not refreshed before: nothing of it is due.)
            Touch::Write(copy) => {
                if let Some(span) = spans.get_mut(&copy) {
                    span.2 = true;
                }
            }
            Touch::Title => break,
            Touch::Nothing | Touch::Part => {}
        }
    }
    spans.into_iter().filter(|(_, s)| s.2).map(|(copy, (from, to, _))| (copy, from, to)).collect()
}

#[cfg(test)]
#[path = "host/tests/written_spans_tests.rs"]
mod written_spans_tests;

/// Whether the fills of a submission's upload memory are done together on
/// several threads (`VICTORY_WIDE_FILLS=0`: one after the other, where the
/// lists name them).
///
/// They are 7,000 to 12,000 a frame, some 500 bytes each, 5 ms of the
/// submitting thread. Each reads title memory and writes memory of its own
/// that the card alone reads, when the lists run; they are done before the
/// next step that writes title memory or runs code of ours, and before the
/// submission goes on from its steps.
fn wide_fills() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_WIDE_FILLS").is_none_or(|v| v != "0") && wide_refresh())
}

victory_core::launch_var!("VICTORY_CHECKS_BEFORE_HOST", "0", "Textures due a check are checked before each host callback of the submission's steps (1)");

/// Whether the textures due a check ([`wide_textures`]) are checked before
/// each host callback of the submission's steps, as they are one after the
/// other (`VICTORY_CHECKS_BEFORE_HOST=1`; off by default, as before).
///
/// After fxceless/victory-fork pull request #1314 (commit cf3c7717, by
/// cuebert, GPL-3.0-or-later, as this), the fix to the same gathering there
/// (`VICTORY_PARALLEL_REFRESH`): a reserved texture's first upload read the
/// resident levels' mask inside a callback before the check that sets it,
/// and saw 0. Here the callbacks after a texture's check are
/// `Staging::note_held` and, with levels on demand, the upload's
/// `uploaded(detiled)`; with the gathering on (the default) they can run
/// before the check. The cost: most checks then run alone, not side by
/// side, since a texture's callbacks follow its check (compare with
/// `VICTORY_WIDE_TEXTURES=0`).
fn checks_before_host() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_CHECKS_BEFORE_HOST").is_some_and(|v| v == "1"))
}

/// Whether a submission's textures are brought up to date on several
/// threads (`VICTORY_WIDE_TEXTURES=0`: one after the other, where the lists
/// name them, as before).
///
/// They are read, hashed and, if they changed, detiled into their staging
/// buffers: 5 ms a frame of the submitting thread, for some 16 MB. Each has
/// its own buffer, notes and lock, and is refreshed by the title's own
/// threads as it is. They are done before the next step that writes title
/// memory, as the copies' refreshes are, and before the lists go to the
/// card. What is new: the note of a list that its upload takes what the
/// buffer then holds (`texture.rs`, `dirty`) may come ahead of the refresh
/// an earlier list of the submission asked for, not behind it. The texture
/// is then uploaded by a later list too, once more than needed.
fn wide_textures() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_WIDE_TEXTURES").is_none_or(|v| v != "0") && wide_refresh())
}

/// Collects coalesced before-write refresh spans across `runs` and `parts`,
/// invoking `on_texture` for each [`Step::Texture`] seen.
fn collect_front_spans(
    runs: &[&HostList],
    parts: &[usize],
    mut on_texture: impl FnMut(&std::sync::Arc<crate::texture::Staging>),
) -> Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize)> {
    let mut copies: ByCopy<std::sync::Arc<crate::shadow::Shadow>> = ByCopy::default();
    let mut touches = Vec::new();
    for (n, list) in runs.iter().enumerate() {
        if parts.contains(&n) {
            touches.push(Touch::Part);
        }
        let mut last = 0;
        for step in &list.deferred().copies {
            match step {
                Step::Refresh(shadow, at, len) => {
                    let key = std::sync::Arc::as_ptr(shadow) as usize;
                    if key != last {
                        copies.entry(key).or_insert_with(|| shadow.clone());
                        last = key;
                    }
                    touches.push(Touch::Refresh(key, *at, *at + *len));
                }
                Step::GpuWrite(shadow, ..) => touches.push(Touch::Write(std::sync::Arc::as_ptr(shadow) as usize)),
                Step::Texture(staging) => on_texture(staging),
                _ => {}
            }
        }
    }
    front_spans(touches.into_iter())
        .into_iter()
        .filter_map(|(key, from, to)| Some((copies.remove(&key)?, from, to)))
        .collect()
}

/// Spans checked together for [`crate::shadow::nothing_new_chunk`].
const NOTHING_NEW_CHUNK: usize = 32;

/// Drops from `spans` those known to copy nothing, in order, the checks under
/// one read of the journal per chunk (`VICTORY_JOURNAL_BATCH=0`: one each).
fn retain_changed(spans: &mut Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize)>) -> u64 {
    if !crate::watch::journal_batch() {
        let all = spans.len();
        spans.retain(|(shadow, from, to)| !shadow.nothing_new(*from, *to - *from));
        return (all - spans.len()) as u64;
    }
    let (mut write, mut skipped_all, mut start) = (0usize, 0u64, 0usize);
    let len = spans.len();
    while start < len {
        let end = (start + NOTHING_NEW_CHUNK).min(len);
        let (mut dirty, skipped) = crate::shadow::nothing_new_chunk(&spans[start..end]);
        skipped_all += skipped;
        while dirty != 0 {
            let k = dirty.trailing_zeros() as usize;
            dirty &= dirty - 1;
            if write != start + k {
                spans.swap(write, start + k);
            }
            write += 1;
        }
        start = end;
    }
    spans.truncate(write);
    skipped_all
}

/// Updates those of `chunk` (up to 32 spans) not known to copy nothing.
fn update_changed_chunk(chunk: &[(std::sync::Arc<crate::shadow::Shadow>, usize, usize)]) {
    let (mut dirty, _skipped) = crate::shadow::nothing_new_chunk(chunk);
    #[cfg(feature = "diagnostics")]
    if _skipped > 0 {
        FLUSHES[2].fetch_add(_skipped, Ordering::Relaxed);
    }
    while dirty != 0 {
        let k = dirty.trailing_zeros() as usize;
        dirty &= dirty - 1;
        let (shadow, from, to) = &chunk[k];
        Batch::update(shadow, *from, *to);
    }
}

#[path = "host/batch.rs"]
mod batch_impl;

/// Copies title memory at submission. The ranges were checked against their
/// resources when recorded, but the title may since have unmapped pages of
/// them (tiled memory, page mappings), which read as zeros here; a title
/// destination (`title_dst`) that is not all mapped is left alone.
///
/// The source is read through the kernel (`ReadProcessMemory`), which
/// reports an unmapped page instead of faulting. Asking `VirtualQuery` first
/// cost about 2 ms per copy in the title's big pools (it walks the page
/// tables to the region's end), which made copies run at 100-200 MB/s.
pub(crate) fn copy_mapped(dst: *mut u8, src: *const u8, len: usize, title_dst: bool) {
    #[cfg(feature = "diagnostics")]
    match crate::copystat::mode() {
        1 => {
            // SAFETY: timing only: the caller vouches for the source.
            unsafe { std::ptr::copy(src, dst, len) };
            return;
        }
        2 => return,
        _ => {}
    }
    if len == 0 {
        return;
    }
    // A title destination that is not all mapped is left alone. Asking
    // Windows first (`VirtualQuery`) walks the page tables to the end of
    // the destination's region: in the title's big blocks that is
    // milliseconds a copy, and it was a seventh of the submitting thread's
    // time in gameplay (run 60: 71 of 500 looks). The kernel's copy below
    // says the same when it fails, so the question is only asked then.
    // `VICTORY_COPY_ASK=1` asks first, as before.
    static ASK: OnceLock<bool> = OnceLock::new();
    let ask_first = title_dst
        && *ASK.get_or_init(|| std::env::var_os("VICTORY_COPY_ASK").is_some_and(|v| v == "1"));
    if ask_first && !crate::texture::committed(dst, len) {
        return;
    }
    if title_dst {
        // The kernel writes the destination: it must not be guarded, nor a page a lazy copy holds ahead (`crate::lazy`).
        crate::watch::kernel_will_write(dst as usize, len);
    }
    #[cfg(feature = "diagnostics")]
    let moved = std::time::Instant::now();
    let since = crate::watch::changes();
    // (A title destination that is away only while the runtime changes a
    // mapping beside it is written when that is done.)
    let whole = read(src, dst, len) || title_dst && crate::watch::again_after_change(since, || read(src, dst, len));
    #[cfg(feature = "diagnostics")]
    crate::copystat::add(crate::copystat::C::MoveUs, moved.elapsed().as_micros() as u64);
    if whole {
        return;
    }
    // The copy failed: a source page is not there, or the destination is
    // not all mapped. Then the destination stays as it is (the kernel may
    // have written its first pages).
    if title_dst && !ask_first && !crate::texture::committed(dst, len) {
        crate::watch::lost("a copy of the title's", dst as usize, len);
        return;
    }
    #[cfg(feature = "diagnostics")]
    crate::copystat::add(crate::copystat::C::Fallbacks, 1);
    #[cfg(feature = "diagnostics")]
    let sparse = std::time::Instant::now();
    if !title_dst && len >= 64 << 10 {
        read_sparse(src, dst, len);
    } else {
        read_pieces(src, dst, len);
    }
    #[cfg(feature = "diagnostics")]
    crate::copystat::add(crate::copystat::C::SparseUs, sparse.elapsed().as_micros() as u64);
}

/// After a failed bulk read into host memory, skip contiguous holes. Never
/// cache the query across copies: the title may remap the same address.
fn read_sparse(src: *const u8, dst: *mut u8, len: usize) {
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEMORY_BASIC_INFORMATION, PAGE_NOACCESS, VirtualQuery,
    };
    let mut offset = 0;
    while offset < len {
        let at = src.wrapping_add(offset);
        let to = dst.wrapping_add(offset);
        let remaining = len - offset;
        // SAFETY: the query inspects an address and fills a local structure.
        let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        let size = unsafe { VirtualQuery(at.cast(), &mut info, size_of_val(&info)) };
        let n = (info.BaseAddress as usize).saturating_add(info.RegionSize)
            .saturating_sub(at as usize).min(remaining);
        if size != size_of_val(&info) || n == 0 {
            read_pieces(at, to, remaining);
            break;
        }
        if info.State != MEM_COMMIT || info.Protect == PAGE_NOACCESS {
            #[cfg(feature = "diagnostics")]
            crate::copystat::add(crate::copystat::C::Unmapped, n as u64);
            // SAFETY: this path is only used with a writable host destination.
            unsafe { to.write_bytes(0, n) };
        } else if !read(at, to, n) {
            // A mapping may change between query and read.
            read_pieces(at, to, n);
        }
        offset += n;
    }
}

fn read_pieces(src: *const u8, dst: *mut u8, len: usize) {
    // Something is unmapped: page by page (64 KiB, then 4 KiB in a piece
    // that fails), zeros for what cannot be read.
    for_pieces(src as usize, len, 64 << 10, |at, n| {
        let to = dst.wrapping_add(at - src as usize);
        if !read(at as *const u8, to, n) {
            for_pieces(at, n, 4 << 10, |at, n| {
                let to = dst.wrapping_add(at - src as usize);
                if !read(at as *const u8, to, n) {
                    #[cfg(feature = "diagnostics")]
                    crate::copystat::add(crate::copystat::C::Unmapped, n as u64);
                    zero(to, n);
                }
            });
        }
    });
}

/// Zeros at `to`, in one 4 KiB page or two. It may be title memory (the
/// destination of a title's copy), which can go between the question whether
/// it is there and this.
fn zero(to: *mut u8, n: usize) {
    static ZEROS: [u8; 4096] = [0; 4096];
    if n <= ZEROS.len() && crate::safecopy::on() {
        // SAFETY: a destination that is not there fails the copy.
        if !unsafe { crate::safecopy::copy(to, ZEROS.as_ptr(), n) } {
            crate::watch::lost("zeros", to as usize, n);
        }
        return;
    }
    // SAFETY: inside the destination, which is mapped.
    unsafe { to.write_bytes(0, n) };
}

/// Reads title memory at `src` into `dst`; false if a page of it is not
/// readable.
pub(crate) fn read_into(src: *const u8, dst: &mut [u8]) -> bool {
    read(src, dst.as_mut_ptr(), dst.len())
}

/// Reads what is there of the `dst.len()` bytes of title memory at `src`,
/// zeros for the rest; returns how many bytes were there. Safe while the
/// runtime remaps title memory (the kernel, or a copy that takes the fault,
/// reads). What the runtime's record says is mapped is read in one go each,
/// and by pieces where that fails; memory it has no record of by pieces.
pub(crate) fn read_there(src: *const u8, dst: &mut [u8]) -> usize {
    let (start, len) = (src as usize, dst.len());
    let mut runs = crate::inplace::shown_runs(start, len);
    if runs.is_empty() {
        runs.push((start, len));
    }
    // Every byte of a run is read or zeroed below: only the rest is zeroed
    // here, not the whole buffer first (one write over all of it less).
    zero_between(dst, start, &runs);
    read_runs(dst, start, runs)
}

/// Reads each of `runs` (in order, within `dst`: address, bytes) of title
/// memory from `start` into its place in `dst`, by pieces where that fails,
/// zeros where a piece is not there: every byte of every run is written.
/// Returns how many bytes were there.
fn read_runs(dst: &mut [u8], start: usize, runs: Vec<(usize, usize)>) -> usize {
    let mut got = 0;
    for (at, n) in runs {
        let piece = &mut dst[at - start..at - start + n];
        if read_into(at as *const u8, piece) {
            got += n;
            continue;
        }
        // (What failed may have written its first pages.)
        piece.fill(0);
        for_pieces(at, n, 64 << 10, |from, n| {
            let piece = &mut dst[from - start..from - start + n];
            if read_into(from as *const u8, piece) {
                got += n;
                return;
            }
            piece.fill(0);
            for_pieces(from, n, 4 << 10, |from, n| {
                let piece = &mut dst[from - start..from - start + n];
                if read_into(from as *const u8, piece) {
                    got += n;
                } else {
                    piece.fill(0);
                }
            });
        });
    }
    got
}

/// Zeros what of `dst` (title memory from `start`) `runs` (in order,
/// within `dst`: address, bytes) leave out.
fn zero_between(dst: &mut [u8], start: usize, runs: &[(usize, usize)]) {
    let mut done = 0;
    for &(at, n) in runs {
        let from = at - start;
        if from > done {
            dst[done..from].fill(0);
        }
        done = done.max(from + n);
    }
    dst[done..].fill(0);
}

/// Copies `len` bytes from `src` to `dst` unless a source page is not
/// readable.
fn read(src: *const u8, dst: *mut u8, len: usize) -> bool {
    // Pages a lazy copy holds ahead of title memory (`crate::lazy`) would
    // fault into its handler, but a read that fails elsewhere is looked at
    // again by asking Windows, which takes them for pages not there.
    crate::lazy::land_range(src as usize, len, crate::lazy::Who::Read);
    use windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory;
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    if crate::safecopy::on() {
        // SAFETY: the destination is mapped writable memory of `len` bytes;
        // a source page that is not there fails the copy.
        return unsafe { crate::safecopy::copy(dst, src, len) };
    }
    let mut done = 0;
    // SAFETY: the destination is mapped writable memory of `len` bytes; the
    // kernel checks the source.
    unsafe { ReadProcessMemory(GetCurrentProcess(), src.cast(), dst.cast(), len, &mut done) != 0 }
}

#[link(name = "ntdll", kind = "raw-dylib")]
unsafe extern "system" {
    /// The kernel's write into a process's memory, `(process, address,
    /// bytes, length, written out)`: an NTSTATUS, negative when a page of
    /// the range is not there or not writable. It changes no protection.
    fn NtWriteVirtualMemory(
        process: *mut std::ffi::c_void,
        base: *mut std::ffi::c_void,
        buffer: *const std::ffi::c_void,
        size: usize,
        written: *mut usize,
    ) -> i32;
}

/// Whether title memory is written with the kernel's own call
/// (`NtWriteVirtualMemory`) and not `WriteProcessMemory`, which first asks
/// what the pages are (as `VirtualQuery` does: about 2 ms a call in the
/// title's big pools, see [`copy_mapped`]): putting back what shaders wrote
/// cost 1.2-1.9 s a frame for 430-800 pieces, 2 ms each whatever their size
/// (run 24). On by default; `VICTORY_DIRECT_WRITES=0` writes as before.
fn direct_writes() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_DIRECT_WRITES").is_none_or(|v| v != "0"))
}

/// Copies host memory into title memory after a submission (what shaders
/// wrote), leaving pages that are not mapped alone.
pub(crate) fn write_mapped(dst: *mut u8, src: *const u8, len: usize) {
    use windows_sys::Win32::System::Diagnostics::Debug::WriteProcessMemory;
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    // (The kernel's write would fail on a page ahead: `crate::lazy`.)
    crate::lazy::land_range(dst as usize, len, crate::lazy::Who::WriteMapped);
    let direct = direct_writes();
    let since = crate::watch::changes();
    let write = |at: usize, n: usize| {
        let from = src.wrapping_add(at - dst as usize);
        if crate::safecopy::on() {
            // SAFETY: the source is ours; a destination page that is not
            // there, or not writable, fails the copy.
            return unsafe { crate::safecopy::copy(at as *mut u8, from, n) };
        }
        let mut done = 0;
        if direct {
            // SAFETY: as below; the kernel checks the destination and
            // writes nothing it cannot (the caller opened its guards:
            // `crate::watch::writing`).
            return unsafe {
                NtWriteVirtualMemory(GetCurrentProcess(), at as _, from.cast(), n, &mut done) >= 0
            };
        }
        // SAFETY: the source is our mapped host copy; the kernel checks the
        // destination.
        unsafe { WriteProcessMemory(GetCurrentProcess(), at as _, from.cast(), n, &mut done) != 0 }
    };
    if len == 0 || write(dst as usize, len) {
        return;
    }
    for_pieces(dst as usize, len, 64 << 10, |at, n| {
        if !write(at, n) {
            for_pieces(at, n, 4 << 10, |at, n| {
                if write(at, n) {
                    return;
                }
                // The kernel's write (`VICTORY_SAFE_COPY=0`) fails where a
                // refresh guarded the block again since the caller opened
                // it; and any where the runtime was changing a mapping.
                crate::watch::writing(at, n);
                if !write(at, n) && !crate::watch::again_after_change(since, || write(at, n)) {
                    crate::watch::lost("a host copy's bytes", at, n);
                }
            });
        }
    });
}

/// Calls `f` with the pieces of `[start, start + len)` cut at multiples of
/// `step`.
fn for_pieces(start: usize, len: usize, step: usize, mut f: impl FnMut(usize, usize)) {
    let end = start + len;
    let mut at = start;
    while at < end {
        let next = ((at / step + 1) * step).min(end);
        f(at, next - at);
        at = next;
    }
}

impl Host {
    /// The queue everything of ours runs on, for a call that must go to it
    /// in order with the lists (`crate::tiles`: a texture's levels are
    /// given memory ahead of the list that uploads them).
    pub(crate) fn queue(&self) -> &ID3D12CommandQueue {
        &self.queue
    }

    /// A buffer in the upload heap, mapped for writing.
    /// A buffer of `size` bytes the card writes and we read (a read back),
    /// in the state copies into it need.
    pub(crate) fn read_back_buffer(&self, size: u64) -> Option<ID3D12Resource> {
        let heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_READBACK,
            ..Default::default()
        };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: size.max(1),
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            ..Default::default()
        };
        let mut buffer: Option<ID3D12Resource> = None;
        let create = |buffer: &mut Option<ID3D12Resource>| {
            // SAFETY: plain creation of a read-back buffer.
            unsafe {
                self.device.CreateCommittedResource(
                    &heap,
                    D3D12_HEAP_FLAG_NONE,
                    &desc,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    None,
                    buffer,
                )
            }
        };
        let mut made = create(&mut buffer);
        if made.is_err() && crate::fetchmem::on() {
            // A small buffer must not cost the title its life: one more try
            // after a moment, while the card retires what it holds; the
            // caller goes on without a read back.
            std::thread::sleep(std::time::Duration::from_millis(5));
            buffer = None;
            made = create(&mut buffer);
        }
        match made {
            Ok(()) => buffer,
            Err(e) => {
                tracing::warn!(error = %e, size, "no read-back buffer");
                None
            }
        }
    }

    #[track_caller]
    pub(crate) fn upload_buffer(&self, size: u64) -> Option<(ID3D12Resource, *mut u8)> {
        use crate::oomrec::{Retry, Stage, Staged};
        let caller = std::panic::Location::caller();
        crate::bufpool::made(caller, "upload");
        if self.shared_backed_off(size) {
            let record = self.alloc_failed("upload buffer", UPLOAD_HEAP, size, Staged::ours(Stage::RefusedBackoff));
            self.alloc_finished(record, None, Retry::NotTried);
            return None;
        }
        let first = match self.upload_buffer_once(size, true) {
            Ok(pair) => {
                crate::shared::forgiven(size);
                crate::othercount::made(&self.device, &pair.0, caller, size);
                return Some(pair);
            }
            Err(first) => first,
        };
        // The record's first snapshot is taken here, before any trim or retry.
        let record = self.alloc_failed("upload buffer", UPLOAD_HEAP, size, first);
        // Out of the PC's memory shared with the card: give back what is idle, retry.
        let mut again = None;
        if self.recover_shared("upload buffer", size, record, || match self.upload_buffer_once(size, false) {
            Ok(pair) => {
                again = Some(pair);
                Ok(())
            }
            Err(st) => Err(st),
        }) {
            crate::shared::forgiven(size);
            if let Some((buffer, _)) = &again {
                crate::othercount::made(&self.device, buffer, caller, size);
            }
            return again;
        }
        crate::shared::refused(size);
        None
    }

    /// One try at an upload buffer; `loud` says a failure other than running out of memory.
    /// A failure says which stage it was and its HRESULT (none when our own cap refused).
    fn upload_buffer_once(&self, size: u64, loud: bool) -> Result<(ID3D12Resource, *mut u8), crate::oomrec::Staged> {
        use crate::oomrec::{Stage, Staged};
        if self.simulated_full(size) {
            return Err(Staged::ours(Stage::RefusedCap));
        }
        let _timed = crate::winaudit::creating();
        MADE[0].fetch_add(1, Ordering::Relaxed);
        MADE[1].fetch_add(size, Ordering::Relaxed);
        let heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_UPLOAD,
            ..Default::default()
        };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: size.max(1),
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            ..Default::default()
        };
        let mut buffer: Option<ID3D12Resource> = None;
        let mut data = std::ptr::null_mut();
        let stage = std::cell::Cell::new(Stage::Create);
        // SAFETY: plain creation and mapping of an upload buffer.
        let made = unsafe {
            self.device
                .CreateCommittedResource(
                    &heap,
                    not_resident(),
                    &desc,
                    D3D12_RESOURCE_STATE_GENERIC_READ,
                    None,
                    &mut buffer,
                )
                .and_then(|()| {
                    let Some(b) = buffer.as_ref() else {
                        stage.set(Stage::CreateNoObject);
                        return Err(windows::core::Error::empty());
                    };
                    stage.set(Stage::MakeResident);
                    resident(&self.device, b)?;
                    stage.set(Stage::Map);
                    b.Map(0, None, Some(&mut data))
                })
        };
        #[cfg(feature = "diagnostics")]
        if made.is_ok()
            && let Some(b) = &buffer
        {
            crate::book::made(b, || "an upload buffer".into());
        }
        match made {
            Ok(()) => {
                crate::shared::made(size);
                crate::shared::CREATES.fetch_add(1, Ordering::Relaxed);
                match buffer {
                    Some(b) => Ok((b, data.cast())),
                    None => Err(Staged { stage: Stage::CreateNoObject, hr: None }),
                }
            }
            Err(e) => {
                crate::residency::allocation_error(&e);
                if loud && e.code() != windows::Win32::Foundation::E_OUTOFMEMORY {
                    tracing::warn!(error = %e, size, "no upload buffer");
                }
                Err(Staged::driver(stage.get(), &e))
            }
        }
    }
}

/// The swap chain formats a presented texture can be copied into: its own
/// family's.
pub(crate) fn swap_format(format: DXGI_FORMAT) -> Option<DXGI_FORMAT> {
    Some(match format.0 {
        27..=32 => DXGI_FORMAT_R8G8B8A8_UNORM,
        87 | 90 | 91 => DXGI_FORMAT_B8G8R8A8_UNORM,
        23..=25 => DXGI_FORMAT_R10G10B10A2_UNORM,
        9..=14 => DXGI_FORMAT_R16G16B16A16_FLOAT,
        _ => return None,
    })
}

fn swap_buffers_from(raw: Option<&str>) -> u32 {
    raw.and_then(|v| v.trim().parse::<u32>().ok())
        .map_or(2, |n| n.clamp(2, 4))
}

victory_core::launch_var!("VICTORY_DISPLAY_MODE", "", "Display resolution reported to the title, WxH (unset: console default)");
victory_core::launch_var!("VICTORY_SWAP_BUFFERS", "2", "Swap chain back buffers, 2 to 4");

/// Swap chain back buffer count (`VICTORY_SWAP_BUFFERS`, 2..=4; 2 by default
/// = prior path). Setting `3` allows parallel prepare/render/present when
/// presents are sent ahead (`late_free_present`).
pub(crate) fn swap_buffers() -> u32 {
    static BUFFERS: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *BUFFERS.get_or_init(|| {
        let raw = std::env::var("VICTORY_SWAP_BUFFERS").ok();
        swap_buffers_from(raw.as_deref())
    })
}

#[cfg(test)]
#[path = "host/tests/swap_buffers_tests.rs"]
mod swap_buffers_tests;

struct Presenter {
    swap_chain: IDXGISwapChain3,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
    copy: HostList,
    /// With presents sent ahead ([`late_free_present`]): a list for each
    /// present in the air, and the submission it last flew as (it is used
    /// again once that one has finished).
    ahead: Vec<(HostList, u64)>,
    hwnd: HWND,
    meter: Meter,
    composer: Option<crate::compose::Composer>,
    /// The mod menu drawn in the frame (`VICTORY_MENU_FRAME`): nothing made until it is asked for and shown.
    menu: modmenu::frame::drawer::Drawer,
    #[cfg(feature = "diagnostics")]
    panel: panel::Panel,
}

/// The frame rate, shown in the window's caption every second and logged
/// every few seconds.
struct Meter {
    since: std::time::Instant,
    frames: u32,
    #[cfg(feature = "diagnostics")]
    copy_stats_frames: u64,
    drawn: u64,
    logged: std::time::Instant,
    /// Allocated once only when pacing is enabled; the off path checks a null pointer.
    pace: Option<Box<pace::Pacer>>,
    /// The caption the window had, once read.
    caption: Option<Vec<u16>>,
}

mod meter;

impl Host {
    /// Shows `texture`, which is in `state` (a host state) and stays in it,
    /// as frame `frame` (saved if captures are on). `None` if nothing was
    /// shown; else, in diagnostics builds, whether the frame was black.
    #[allow(dead_code)]
    pub(crate) fn present(&self, texture: &ID3D12Resource, state: u32, frame: u64) -> Option<bool> {
        self.present_planes(texture, state, None, frame)
    }

    /// Shows `texture`, optionally alpha-compositing a second `overlay` plane
    /// over it (Series S two-plane presentation), and returns them to their states.
    pub(crate) fn present_planes(
        &self,
        texture: &ID3D12Resource,
        state: u32,
        overlay: Option<(&ID3D12Resource, u32)>,
        frame: u64,
    ) -> Option<bool> {
        // SAFETY: a live resource.
        let desc = unsafe { texture.GetDesc() };
        let planes = overlay.and_then(|(over, over_state)| {
            // SAFETY: a live overlay resource.
            let over_desc = unsafe { over.GetDesc() };
            Some((
                over,
                D3D12_RESOURCE_STATES(over_state as i32),
                crate::compose::view(&desc)?,
                crate::compose::view(&over_desc)?,
            ))
        });
        let format = if planes.is_some() {
            DXGI_FORMAT_R8G8B8A8_UNORM
        } else {
            let Some(format) = swap_format(desc.Format) else {
                tracing::warn!(format = desc.Format.0, "cannot present this format");
                return None;
            };
            format
        };
        let (width, height) = (desc.Width as u32, desc.Height);
        let mut presenter = self.presenter.lock().unwrap_or_else(|e| e.into_inner());
        if presenter.is_none() {
            *presenter = match self.presenter(width, height, format) {
                Ok(p) => Some(p),
                Err(e) => {
                    tracing::warn!(error = %e, "no swap chain");
                    return None;
                }
            };
        }
        let state_u32 = state;
        let p = presenter.as_mut()?;
        if planes.is_some() && p.composer.is_none() {
            match crate::compose::Composer::new(self, format) {
                Ok(c) => p.composer = Some(c),
                Err(e) => {
                    tracing::warn!(error = %e, "two-plane composer not made; showing base plane only");
                    drop(presenter);
                    return self.present_planes(texture, state_u32, None, frame);
                }
            }
        }
        if (p.width, p.height, p.format) != (width, height, format) {
            // Presents sent ahead hold back buffers until they have run.
            settle_now(WHY_SYNC);
            crate::streamline::resizing();
            p.menu.resizing();
            // SAFETY: no back buffer is held; every submission was waited for.
            let resized = unsafe {
                p.swap_chain
                    .ResizeBuffers(swap_buffers(), width, height, format, DXGI_SWAP_CHAIN_FLAG(0))
            };
            match resized {
                Ok(()) => {
                    if p.format != format {
                        p.composer = None;
                    }
                    (p.width, p.height, p.format) = (width, height, format);
                    tracing::info!(
                        width,
                        height,
                        format = format.0,
                        frame,
                        "the swap chain's buffers were made again for another size or format"
                    );
                    self.log_video_memory("right after the swap chain's buffers were made again");
                }
                Err(e) => {
                    tracing::warn!(error = %e, width, height, "swap chain not resized");
                    return None;
                }
            }
        }
        if planes.is_some() && p.composer.is_none() {
            match crate::compose::Composer::new(self, format) {
                Ok(c) => p.composer = Some(c),
                Err(e) => {
                    tracing::warn!(error = %e, "two-plane composer not made after resize; showing base plane only");
                    drop(presenter);
                    return self.present_planes(texture, state_u32, None, frame);
                }
            }
        }
        let state = D3D12_RESOURCE_STATES(state_u32 as i32);
        // SAFETY: our swap chain, list and live source texture(s).
        unsafe {
            let index = p.swap_chain.GetCurrentBackBufferIndex();
            let Ok(back) = p.swap_chain.GetBuffer::<ID3D12Resource>(index) else {
                return None;
            };
            // Sent ahead ([`late_free_present`]) unless the frame is to be
            // read back at once (a saved or listed frame): then a list of
            // its own, one whose last flight has finished or a new one.
            #[cfg(feature = "diagnostics")]
            let grab_due = crate::grab::due(frame);
            #[cfg(feature = "diagnostics")]
            let read_now = crate::capture::wanted(frame) || crate::capture::listed(frame) || grab_due;
            #[cfg(not(feature = "diagnostics"))]
            let read_now = false;
            // With the drain (`VICTORY_PRESENT_DRAIN`, [`drain`]): the old
            // way, so this present settles every flight in the air before
            // the next frame's first submission (trustno1-coder/VIctory-NVIDIA#2185).
            let drained = late_free_present() && drain::on();
            let slot = if late_free_present() && !read_now && !drained {
                let finished = FINISHED.load(Ordering::Acquire);
                p.ahead.iter().position(|(_, flown)| *flown <= finished).or_else(|| {
                    let list = self.new_list().ok()?;
                    list.close();
                    p.ahead.push((list, 0));
                    Some(p.ahead.len() - 1)
                })
            } else {
                None
            };
            let copy = match slot {
                Some(i) => &p.ahead[i].0,
                None => &p.copy,
            };
            copy.reset();
            copy.keep(texture);
            let list = &copy.list;
            let mut converted: Option<(ID3D12Resource, u32)> = None;
            let composed = if let Some((over, over_state, base_fmt, over_fmt)) = planes {
                copy.keep(over);
                if let Some(composer) = p.composer.as_mut() {
                    let mut pre = Vec::with_capacity(3);
                    if state != D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE {
                        pre.push(transition(texture, state, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE));
                    }
                    if over_state != D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE {
                        pre.push(transition(over, over_state, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE));
                    }
                    pre.push(transition(&back, D3D12_RESOURCE_STATE_PRESENT, D3D12_RESOURCE_STATE_RENDER_TARGET));
                    list.ResourceBarrier(&pre);
                    let compose_slot = slot.map_or(0, |i| i + 1);
                    if let Err(err) = composer.record(
                        self,
                        compose_slot,
                        list,
                        [(texture, base_fmt), (over, over_fmt)],
                        &back,
                        (width, height),
                    ) {
                        copy.close();
                        drop(back);
                        drop(presenter);
                        tracing::warn!(%err, "could not record display composite; presenting the base plane");
                        return self.present_planes(texture, state_u32, None, frame);
                    }
                    static ONCE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
                    if !ONCE.swap(true, Ordering::Relaxed) {
                        tracing::info!(
                            frame,
                            width,
                            height,
                            base_format = base_fmt.0,
                            overlay_format = over_fmt.0,
                            "display output: compositing two planes (overlay active)"
                        );
                    }
                    // Frame generation's UI tag: the interface plane at the back
                    // buffer's size (and straight alpha), VICTORY_FRAMEGEN_UI.
                    if let Some(straight) = crate::streamline::ui_convert()
                        && let Some(dst) = crate::streamline::ui_plane([width, height], frame)
                    {
                        copy.keep(&dst);
                        list.ResourceBarrier(&[transition(
                            &dst,
                            D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
                            D3D12_RESOURCE_STATE_RENDER_TARGET,
                        )]);
                        let done = composer.record_convert(
                            self,
                            compose_slot,
                            list,
                            (over, over_fmt),
                            &dst,
                            straight,
                            (width, height),
                        );
                        list.ResourceBarrier(&[transition(
                            &dst,
                            D3D12_RESOURCE_STATE_RENDER_TARGET,
                            D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
                        )]);
                        match done {
                            Ok(()) => converted = Some((dst, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE.0 as u32)),
                            Err(e) => tracing::warn!(error = %e, "interface plane conversion failed; tagging it as it is"),
                        }
                    }
                    let mut post = Vec::with_capacity(3);
                    if state != D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE {
                        post.push(transition(texture, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE, state));
                    }
                    if over_state != D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE {
                        post.push(transition(over, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE, over_state));
                    }
                    post.push(transition(
                        &back,
                        D3D12_RESOURCE_STATE_RENDER_TARGET,
                        D3D12_RESOURCE_STATE_COPY_DEST,
                    ));
                    list.ResourceBarrier(&post);
                    true
                } else {
                    false
                }
            } else {
                false
            };
            if !composed {
                let mut pre = Vec::with_capacity(2);
                if state != D3D12_RESOURCE_STATE_COPY_SOURCE {
                    pre.push(transition(texture, state, D3D12_RESOURCE_STATE_COPY_SOURCE));
                }
                pre.push(transition(
                    &back,
                    D3D12_RESOURCE_STATE_PRESENT,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                ));
                list.ResourceBarrier(&pre);
                list.CopyResource(&back, texture);
            }
            #[cfg(feature = "diagnostics")]
            let capture = (crate::capture::wanted(frame) || grab_due)
                .then(|| {
                    if composed {
                        list.ResourceBarrier(&[transition(
                            &back,
                            D3D12_RESOURCE_STATE_COPY_DEST,
                            D3D12_RESOURCE_STATE_COPY_SOURCE,
                        )]);
                        let res = crate::capture::read_back(&self.device, list, &back);
                        list.ResourceBarrier(&[transition(
                            &back,
                            D3D12_RESOURCE_STATE_COPY_SOURCE,
                            D3D12_RESOURCE_STATE_COPY_DEST,
                        )]);
                        res
                    } else {
                        crate::capture::read_back(&self.device, list, texture)
                    }
                })
                .flatten();
            #[cfg(feature = "diagnostics")]
            let probe = if slot.is_some() || composed || drained {
                None
            } else {
                crate::capture::probe(&self.device, list, texture)
            };
            #[cfg(feature = "diagnostics")]
            let watched = if composed {
                None
            } else {
                crate::popwatch::take(&self.device, list, texture)
            };
            #[cfg(feature = "diagnostics")]
            p.panel.draw(self, copy, &back, (width, height), format);
            #[cfg(not(feature = "diagnostics"))]
            let _ = frame;
            if composed {
                list.ResourceBarrier(&[transition(
                    &back,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    D3D12_RESOURCE_STATE_PRESENT,
                )]);
            } else {
                let mut post = Vec::with_capacity(2);
                if state != D3D12_RESOURCE_STATE_COPY_SOURCE {
                    post.push(transition(texture, D3D12_RESOURCE_STATE_COPY_SOURCE, state));
                }
                post.push(transition(
                    &back,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    D3D12_RESOURCE_STATE_PRESENT,
                ));
                list.ResourceBarrier(&post);
            }
            copy.close();
            // The mod menu in the frame (`VICTORY_MENU_FRAME=1`, shown): a list
            // of its own, recorded here and run right behind the copy list, the
            // same way. Off or hidden: one load, nothing else.
            let menu = if modmenu::frame::shown() { p.menu.record(self, &back, format, (width, height)) } else { None };
            let flown = match slot {
                Some(i) => {
                    let (flown, mut mark) = self.execute_own_marked(copy);
                    p.ahead[i].1 = flown;
                    if let Some(m) = menu {
                        let began = std::time::Instant::now();
                        if flown != 0 {
                            let (menu_flown, menu_mark) = self.execute_own_marked(p.menu.list(m));
                            p.menu.flew(m, menu_flown);
                            if menu_flown != 0 {
                                mark = menu_mark;
                            }
                        } else {
                            self.execute(&[p.menu.list(m)]);
                        }
                        p.menu.add_cpu(began);
                    }
                    if flown != 0 {
                        drain::sent_ahead(frame, mark);
                        // Recorded here, before the host's present and frame
                        // generation.
                        crate::throttle::sent(frame, mark);
                    }
                    flown
                }
                None if drained => {
                    // Settled first (`submit`, not sent ahead), then run and
                    // waited for: the drain's wait.
                    let in_air = line().lists;
                    drain::at_present(in_air, || {
                        self.execute(&[copy]);
                        if let Some(m) = menu {
                            self.execute(&[p.menu.list(m)]);
                        }
                    });
                    0
                }
                None => {
                    self.execute(&[copy]);
                    if let Some(m) = menu {
                        self.execute(&[p.menu.list(m)]);
                    }
                    0
                }
            };
            if flown == 0 {
                crate::throttle::sent(frame, line_mark());
            }
            if !drained {
                drain::presented();
            }
            #[cfg(feature = "diagnostics")]
            if let Some(taken) = watched {
                crate::popwatch::sent(taken, flown, frame);
            }
            #[cfg(not(feature = "diagnostics"))]
            let _ = flown;
            #[cfg(feature = "diagnostics")]
            // `capture_frames` (`grab`): the readback of the composed image (or
            // the title's frame), taken before the copy to the back buffer
            // and before our panel is drawn; never the screen.
            match capture {
                Some((buffer, footprint)) => {
                    if crate::capture::wanted(frame) {
                        crate::capture::save_read_back(frame, &buffer, &footprint);
                    }
                    if grab_due {
                        crate::grab::deliver(frame, &buffer, &footprint, composed);
                    }
                }
                None if grab_due => crate::grab::fail("the frame could not be read back".into()),
                None => {}
            }
            #[cfg(feature = "diagnostics")]
            crate::replay::record::present(texture, state);
            let mut showing = crate::timeline::span("the host's Present");
            // Frame generation: the frame's markers, constants and tags.
            let presenting = crate::streamline::present_begins(
                frame,
                crate::streamline::Planes {
                    base: (texture, state_u32),
                    overlay: converted.as_ref().map(|(r, st)| (r, *st)).or(overlay.filter(|_| composed)),
                    size: [width, height],
                },
            );
            let called = crate::streamline::present_called(&presenting);
            crate::frame::before_present();
            let presented = p.swap_chain.Present(0, DXGI_PRESENT(0));
            // `VICTORY_WINDOW=background`: occluded presents counted (`background`).
            crate::background::presented(presented);
            crate::picture::swap_chain(p.width, p.height);
            crate::streamline::present_returned(called);
            crate::streamline::present_ends(presenting);
            showing.next("the frame meter");
            #[cfg(feature = "diagnostics")]
            p.panel.frame(p.meter.line_due());
            p.meter.frame(p.hwnd);
            showing.end();
            self.start_title_stock();
            #[cfg(feature = "diagnostics")]
            return Some(probe.is_some_and(|b| crate::capture::black(&b)));
            #[cfg(not(feature = "diagnostics"))]
            Some(false)
        }
    }

    /// Lets the swap chain and what presents with it go, once everything
    /// sent has run (`victory upscaler-check`: before Streamline is shut
    /// down; nothing presents afterwards).
    pub(crate) fn drop_presenter(&self) {
        settle_now(WHY_SYNC);
        *self.presenter.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    fn presenter(
        &self,
        width: u32,
        height: u32,
        format: DXGI_FORMAT,
    ) -> windows::core::Result<Presenter> {
        let hwnd = match title_window() {
            Some(hwnd) => hwnd,
            None => window(width, height)?,
        };
        self.log_video_memory("right before the swap chain is made");
        // SAFETY: plain object creation for our window.
        unsafe {
            let factory: IDXGIFactory2 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0))?;
            let buffers = swap_buffers();
            let desc = DXGI_SWAP_CHAIN_DESC1 {
                Width: width,
                Height: height,
                Format: format,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: buffers,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                ..Default::default()
            };
            // With frame generation, through Streamline's factory proxy and
            // on its queue proxy: the swap chain is its proxy.
            let proxied = crate::streamline::swap_chain_factory(&factory).map(|(proxy, queue)| {
                proxy
                    .CreateSwapChainForHwnd(&queue, hwnd, &desc, None, None)
                    .and_then(|s| s.cast::<IDXGISwapChain3>())
            });
            let swap_chain = match proxied {
                Some(Ok(swap_chain)) => {
                    crate::streamline::swap_chain_made(true, None);
                    // Frame generation must be off across a change between
                    // windowed and full screen (Streamline's guide, 12.0):
                    // the system's own Alt+Enter is not taken for this window.
                    if let Ok(parent) = swap_chain.GetParent::<IDXGIFactory1>() {
                        let _ = parent.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER);
                    }
                    swap_chain
                }
                Some(Err(e)) => {
                    crate::streamline::swap_chain_made(false, Some(&e));
                    factory.CreateSwapChainForHwnd(&self.queue, hwnd, &desc, None, None)?.cast::<IDXGISwapChain3>()?
                }
                // (`VICTORY_STREAMLINE_PRESENT=1`, DLSS without frame
                // generation: Streamline's proxy of it, for its present hook.)
                None => crate::streamline::present_hooked(
                    factory.CreateSwapChainForHwnd(&self.queue, hwnd, &desc, None, None)?.cast::<IDXGISwapChain3>()?,
                ),
            };
            let copy = self.new_list()?;
            copy.close();
            tracing::info!(buffers, width, height, format = format.0, "presenting to a window");
            self.log_video_memory("right after the swap chain is made");
            Ok(Presenter {
                swap_chain,
                width,
                height,
                format,
                copy,
                ahead: Vec::new(),
                hwnd,
                meter: Meter::new(),
                composer: None,
                menu: modmenu::frame::drawer::Drawer::new(),
                #[cfg(feature = "diagnostics")]
                panel: panel::Panel::new(),
            })
        }
    }
}

/// A visible top-level window of this process: the one the title made, if
/// it made one.
fn title_window() -> Option<HWND> {
    extern "system" fn visit(hwnd: HWND, found: LPARAM) -> windows::core::BOOL {
        let mut process = 0;
        // SAFETY: a window handle from the enumeration; `found` is ours.
        unsafe {
            GetWindowThreadProcessId(hwnd, Some(&mut process));
            if process == windows::Win32::System::Threading::GetCurrentProcessId()
                && IsWindowVisible(hwnd).as_bool()
            {
                *(found.0 as *mut Option<HWND>) = Some(hwnd);
                return false.into();
            }
        }
        true.into()
    }
    let mut found: Option<HWND> = None;
    // SAFETY: the callback only writes `found`, which outlives the call.
    let _ = unsafe { EnumWindows(Some(visit), LPARAM(&raw mut found as isize)) };
    found
}

/// `state` without the bits the host texture's flags forbid: the console
/// lets the title name states its own resources allow (unordered access on
/// a depth target, whose host copy cannot have both).
pub(crate) fn legal_state(texture: &ID3D12Resource, state: u32) -> u32 {
    // SAFETY: a plain query.
    legal_for(unsafe { texture.GetDesc() }.Flags.0 as u32, state)
}

/// [`legal_state`] for a texture with resource flags `flags`.
pub(crate) fn legal_for(flags: u32, state: u32) -> u32 {
    // (flag, set or clear forbids, state bits): render target, unordered
    // access, depth, denied shader resource.
    const FORBIDDEN: [(u32, bool, u32); 4] = [
        (0x1, false, 0x4),
        (0x4, false, 0x8),
        (0x2, false, 0x10 | 0x20),
        (0x8, true, 0x40 | 0x80),
    ];
    let state = FORBIDDEN
        .iter()
        .filter(|&&(flag, deny, _)| (flags & flag != 0) == deny)
        .fold(state, |s, &(_, _, bits)| s & !bits);
    write_alone(state)
}

/// The host's write states: render target, unordered access, depth write,
/// copy destination and resolve destination.
const WRITE_STATES: [u32; 5] = [0x4, 0x8, 0x10, 0x400, 0x1000];

/// A write state combined with other bits, as the console allows (its
/// barriers accept copy source with copy destination, for copies inside one
/// subresource) and the host does not: on the PC a write state has to stand
/// alone (public D3D12 docs, D3D12_RESOURCE_STATES: "write states" cannot
/// be combined). Counted and said once whatever the switch; with
/// `VICTORY_STATE_WRITE_ALONE=1` the write state alone is kept (our copies
/// and draws move the texture to the state each use needs anyway). Off by
/// default: the host gets the combination as before.
fn write_alone(state: u32) -> u32 {
    write_alone_with(state, write_alone_on())
}

fn write_alone_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_STATE_WRITE_ALONE").is_some_and(|v| v == "1"))
}

/// Combined write states seen so far (see [`write_alone`]).
pub(crate) static WRITE_COMBINED_STATES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn write_alone_with(state: u32, on: bool) -> u32 {
    let Some(&write) = WRITE_STATES.iter().find(|&&w| state & w != 0) else {
        return state;
    };
    if state == write {
        return state;
    }
    if WRITE_COMBINED_STATES.fetch_add(1, Ordering::Relaxed) == 0 {
        tracing::warn!(
            state = format_args!("{state:#x}"),
            kept = format_args!("{:#x}", if on { write } else { state }),
            "a write state combined with others (allowed on the console, not on the host); VICTORY_STATE_WRITE_ALONE=1 keeps the write state alone"
        );
    }
    if on { write } else { state }
}

impl Host {
    /// The card's memory as the system accounts it to this process, in
    /// bytes: the budget and the use of the card's own memory, then of the
    /// PC's memory shared with the card (where the system moves what does
    /// not fit on the card).
    pub(crate) fn video_memory(&self) -> Option<[u64; 4]> {
        let adapter = self.adapter.as_ref()?;
        let mut own = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
        let mut shared = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
        // SAFETY: plain queries that fill our structures.
        unsafe {
            adapter
                .QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, &mut own)
                .ok()?;
            adapter
                .QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL, &mut shared)
                .ok()?;
        }
        // The card's budget moved by 256 MB or more since the last look:
        // said at once, with what was in use at the last look, so the log
        // has the moment. (It fell from 11,242 MB to some 10,300 MB with
        // the first world frame in runs 179 to 185, and the memory line,
        // seconds later, was the first to show it. We reserve nothing
        // and make the swap chain once, at the start.)
        // With `VICTORY_SHARED_BUDGET_MB` the shared budget is the lower of it and the system's.
        shared.Budget = crate::shared::capped(shared.Budget, crate::shared::cap());
        crate::shared::store(shared.Budget, shared.CurrentUsage);
        static LAST: [std::sync::atomic::AtomicU64; 3] = [const { std::sync::atomic::AtomicU64::new(0) }; 3];
        let now = [own.Budget, own.CurrentUsage, shared.CurrentUsage];
        let last = [0, 1, 2].map(|i| LAST[i].swap(now[i], Ordering::Relaxed));
        if last[0] != 0 && last[0].abs_diff(own.Budget) >= (256u64 << 20) {
            tracing::info!(
                "the system changed the budget of the card's memory from {} MB to {} MB (frame {}); at the last look {} MB of the card's and {} MB of the PC's shared memory were in use",
                last[0] >> 20,
                own.Budget >> 20,
                crate::frame::current(),
                last[1] >> 20,
                last[2] >> 20
            );
            self.log_video_memory("right after that change");
        }
        Some([own.Budget, own.CurrentUsage, shared.Budget, shared.CurrentUsage])
    }

    /// Both of the system's memory groups for this process, in bytes: for
    /// the card's own memory and then for the PC's memory shared with the
    /// card, the budget, the use, what could still be reserved and what
    /// is reserved (the layer reserves none).
    pub(crate) fn video_memory_groups(&self) -> Option<[[u64; 4]; 2]> {
        let adapter = self.adapter.as_ref()?;
        let mut own = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
        let mut shared = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
        // SAFETY: plain queries that fill our structures.
        unsafe {
            adapter
                .QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, &mut own)
                .ok()?;
            adapter
                .QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL, &mut shared)
                .ok()?;
        }
        shared.Budget = crate::shared::capped(shared.Budget, crate::shared::cap());
        let all = |m: &DXGI_QUERY_VIDEO_MEMORY_INFO| {
            [m.Budget, m.CurrentUsage, m.AvailableForReservation, m.CurrentReservation]
        };
        Some([all(&own), all(&shared)])
    }

    /// Logs [`Self::video_memory_groups`], with `when` it is said.
    pub(crate) fn log_video_memory(&self, when: &str) {
        let Some([own, shared]) = self.video_memory_groups() else {
            return;
        };
        tracing::info!(
            "video memory as the system counts it, {}: the card's own: budget {} MB, in use {} MB, {} MB could still be reserved, {} MB reserved; the PC's shared with the card: budget {} MB, in use {} MB, {} MB could still be reserved, {} MB reserved (the layer reserves none)",
            when,
            own[0] >> 20,
            own[1] >> 20,
            own[2] >> 20,
            own[3] >> 20,
            shared[0] >> 20,
            shared[1] >> 20,
            shared[2] >> 20,
            shared[3] >> 20
        );
    }

    /// A buffer to fetch `total` bytes into: the usual size (16 MiB steps)
    /// while the PC has room, smaller ones when host memory pressure is on or
    /// the system turns it down, and one more try of the least after a
    /// moment (the card retires what it holds meanwhile). `None` only when
    /// not even the least fits: the caller skips the fetch
    /// (`crate::fetchmem::skipped`). The buffer, its mapping and its size.
    fn fetch_buffer(&self, total: u64) -> Option<(ID3D12Resource, usize, u64)> {
        crate::fetchmem::buffer(
            total,
            crate::residency::pressured(),
            |size| self.shared_buffer(size),
            || std::thread::sleep(std::time::Duration::from_millis(5)),
        )
        .map(|((buffer, data), size)| (buffer, data as usize, size))
    }

    /// A buffer in system memory that the CPU maps (write-back, so reading
    /// it is fast too) and shaders read and write: for host copies of title
    /// memory that shaders write, which upload memory cannot be. Starts in
    /// the common state (buffers move out of it implicitly).
    #[track_caller]
    pub(crate) fn shared_buffer(&self, size: u64) -> Option<(ID3D12Resource, *mut u8)> {
        use crate::oomrec::{Retry, Stage, Staged};
        let caller = std::panic::Location::caller();
        crate::bufpool::made(caller, "shared");
        // (`entry_burst`: the residency waits' lines name this caller.)
        let _for = entry_burst::making_for(caller);
        if self.shared_backed_off(size) {
            let record = self.alloc_failed("shared buffer", SHARED_HEAP, size, Staged::ours(Stage::RefusedBackoff));
            self.alloc_finished(record, None, Retry::NotTried);
            return None;
        }
        let first = match self.shared_buffer_once(size) {
            Ok(pair) => {
                crate::shared::forgiven(size);
                crate::othercount::made(&self.device, &pair.0, caller, size);
                return Some(pair);
            }
            Err(first) => first,
        };
        // The record's first snapshot is taken here, before any trim or retry.
        let record = self.alloc_failed("shared buffer", SHARED_HEAP, size, first);
        if first.is_oom() || first.stage == Stage::RefusedCap {
            crate::residency::allocation_error(&windows::core::Error::from(windows::Win32::Foundation::E_OUTOFMEMORY));
            // Give back what is idle, free what landed, try again.
            let mut again = None;
            if self.recover_shared("shared buffer", size, record, || match self.shared_buffer_once(size) {
                Ok(pair) => {
                    again = Some(pair);
                    Ok(())
                }
                Err(st) => Err(st),
            }) {
                crate::shared::forgiven(size);
                if let Some((buffer, _)) = &again {
                    crate::othercount::made(&self.device, buffer, caller, size);
                }
                return again;
            }
            crate::shared::refused(size);
            return None;
        }
        self.alloc_finished(record, None, Retry::NotTried);
        tracing::warn!(error = %first.error(), size, "no shared buffer");
        None
    }

    fn shared_buffer_once(&self, size: u64) -> Result<(ID3D12Resource, *mut u8), crate::oomrec::Staged> {
        use crate::oomrec::{Stage, Staged};
        let _timed = crate::winaudit::creating();
        if self.simulated_full(size) {
            return Err(Staged::ours(Stage::RefusedCap));
        }
        let buffer = self
            .create_shared_buffer(size)
            .map_err(|e| Staged::driver(if e.code().is_ok() { Stage::CreateNoObject } else { Stage::Create }, &e))?;
        resident(&self.device, &buffer).map_err(|e| Staged::driver(Stage::MakeResident, &e))?;
        mapped(&self.device).map_err(|e| Staged::driver(Stage::MappedWait, &e))?;
        let pair = self.map_shared_buffer(buffer).map_err(|e| Staged::driver(Stage::Map, &e))?;
        crate::shared::made(size);
        crate::shared::CREATES.fetch_add(1, Ordering::Relaxed);
        Ok(pair)
    }

    /// Starts the allocation-failure record (see `oomrec`): the limiter decides, and
    /// when a full record is due the first snapshot is taken now. Only called on a failure.
    fn alloc_failed(
        &self,
        what: &'static str,
        heap: &'static str,
        size: u64,
        first: crate::oomrec::Staged,
    ) -> Option<crate::oomrec::Pending> {
        use crate::oomrec::Removed;
        let n = crate::oomrec::gate(first.stage)?;
        let before = crate::oomrec::take(Some(self));
        let removed = if first.stage.ours() {
            Removed::NotAsked
        } else {
            // SAFETY: a plain query.
            match unsafe { self.device.GetDeviceRemovedReason() } {
                Ok(()) => Removed::Alive,
                Err(e) => Removed::Gone(e.code().0),
            }
        };
        Some(crate::oomrec::Pending { n, what, heap, size, frame: crate::frame::current(), first, removed, before })
    }

    /// Ends the record: a second snapshot if the retry also failed, then the line.
    fn alloc_finished(&self, record: Option<crate::oomrec::Pending>, trimmed: Option<[u64; 4]>, retry: crate::oomrec::Retry) {
        let Some(record) = record else { return };
        let after = matches!(retry, crate::oomrec::Retry::Failed { .. }).then(|| crate::oomrec::take(Some(self)));
        crate::oomrec::emit(&record.into_record(trimmed, retry, after));
        // `VICTORY_OTHER_COUNT=1`: who holds the non-local memory just now.
        if let Some(line) = crate::othercount::line(self.video_memory_raw()[1].map(|m| m[1])) {
            tracing::info!("{line}");
        }
    }

    /// (budget, in use) of the card's own memory and of the PC's shared with it, each read on its
    /// own and not capped, for the record. Changes no counter. `None` where the call failed.
    pub(crate) fn video_memory_raw(&self) -> [Option<[u64; 2]>; 2] {
        let Some(adapter) = self.adapter.as_ref() else { return [None, None] };
        let ask = |group| {
            let mut m = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
            // SAFETY: a plain query that fills our structure.
            unsafe { adapter.QueryVideoMemoryInfo(0, group, &mut m) }.ok().map(|()| [m.Budget, m.CurrentUsage])
        };
        [ask(DXGI_MEMORY_SEGMENT_GROUP_LOCAL), ask(DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL)]
    }

    /// Whether a request for `size` bytes just failed, nothing was freed since,
    /// and the system's numbers show no room: it is not tried (the caller gets
    /// None as after a failed retry, without another call into the driver).
    fn shared_backed_off(&self, size: u64) -> bool {
        let (mut budget, mut used, stale) = crate::shared::cached();
        if stale && self.video_memory().is_some() {
            (budget, used, _) = crate::shared::cached();
        }
        let room = budget == 0 || crate::shared::fits(budget, used, size, 0);
        if crate::shared::backed_off(size, room) {
            crate::shared::WAITS.fetch_add(1, Ordering::Relaxed);
            return true;
        }
        false
    }

    /// With `VICTORY_SHARED_BUDGET_MB`: whether `size` more bytes go past the
    /// capped budget (the system's use read afresh), as they would on the PC
    /// with that much, where the allocation fails with E_OUTOFMEMORY.
    fn simulated_full(&self, size: u64) -> bool {
        if !crate::shared::hard() {
            return false;
        }
        self.video_memory().is_some_and(|[_, _, budget, used]| used.saturating_add(size) > budget)
    }

    /// The PC's shared memory has run out for `size` bytes: everything idle is
    /// given back (title stock, upload pools, spare scratch, windows nothing
    /// holds), what finished is freed, and `retry` is tried, again after short
    /// waits for submissions to land (at most 8 waits of 16 ms, and only if the
    /// last such wait failed more than 200 ms ago). Says so in a counted line.
    /// Returns whether `retry` made it.
    fn recover_shared(
        &self,
        what: &str,
        size: u64,
        record: Option<crate::oomrec::Pending>,
        mut retry: impl FnMut() -> Result<(), crate::oomrec::Staged>,
    ) -> bool {
        use crate::oomrec::Retry;
        static LAST_FAILED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let count = crate::shared::FULL.fetch_add(1, Ordering::Relaxed) + 1;
        let first = record.as_ref().map(|r| r.first);
        let (mut steps, mut tries, mut last) = ([0u64; 4], 1u32, first);
        let mut freed = self.trim_shared_steps(u64::MAX, None, crate::residency::last_ditch_frames(), &mut steps);
        let mut ok = match retry() {
            Ok(()) => true,
            Err(st) => {
                last = Some(st);
                false
            }
        };
        let patient = coarse_ms() >= LAST_FAILED.load(Ordering::Relaxed).saturating_add(200);
        if !ok && patient {
            for _ in 0..8 {
                std::thread::sleep(std::time::Duration::from_millis(16));
                freed += self.trim_shared_steps(u64::MAX, None, crate::residency::last_ditch_frames(), &mut steps);
                tries += 1;
                match retry() {
                    Ok(()) => {
                        ok = true;
                        break;
                    }
                    Err(st) => last = Some(st),
                }
            }
            if !ok {
                LAST_FAILED.store(coarse_ms().max(1), Ordering::Relaxed);
            }
        }
        if count <= 50 || count % 100 == 0 {
            // (-1: unknown; the window table busy.)
            let (physical, commit) = crate::residency::memory_status()
                .map_or((-1, -1), |m| ((m.ullAvailPhys >> 20) as i64, (m.ullAvailPageFile >> 20) as i64));
            let (windows, window_mb) =
                crate::shadow::windows_try().map_or((-1, -1), |(n, b)| (n as i64, (b >> 20) as i64));
            let low = crate::residency::low_ram_counts();
            tracing::warn!(
                count,
                size,
                what,
                frame = crate::frame::current(),
                physical_free_mb = physical,
                commit_left_mb = commit,
                windows,
                window_mb,
                texture_copies = crate::resource::KINDS[0].load(Ordering::Relaxed),
                texture_copy_mb = crate::resource::KINDS[1].load(Ordering::Relaxed) >> 20,
                shedding = crate::residency::shedding(),
                windows_shed = low[crate::residency::WINDOWS_SHED],
                draws_without_window = low[crate::residency::DRAWS_SKIPPED],
                "shared memory full: trimmed {} MB, retry {}",
                freed >> 20,
                if ok { "ok" } else { "failed" }
            );
        }
        let state = match (ok, last) {
            (true, _) => Retry::Ok { tries },
            (false, Some(last)) => Retry::Failed { tries, last },
            (false, None) => Retry::NotTried,
        };
        self.alloc_finished(record, Some(steps), state);
        ok
    }

    /// Whether `size` more bytes fit in the PC's shared budget with the reserve
    /// (`VICTORY_SHARED_RESERVE_MB`, 512) kept free; from a look at most 250 ms
    /// old plus what we made since.
    pub(crate) fn shared_room(&self, size: u64) -> bool {
        let (mut budget, mut used, stale) = crate::shared::cached();
        if stale && self.video_memory().is_some() {
            (budget, used, _) = crate::shared::cached();
        }
        budget == 0 || crate::shared::fits(budget, used, size, crate::shared::reserve())
    }

    /// [`Self::shared_room`] for `size` bytes about to be made; when short, the
    /// pressure trims run first (at most one run in 100 ms; `windows` is the
    /// caller's way to let go windows when it holds their table). The
    /// allocation is tried whatever comes of it.
    pub(crate) fn ensure_shared_room(&self, size: u64, windows: Option<&mut dyn FnMut() -> u64>) {
        if self.shared_room(size) {
            return;
        }
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let now = coarse_ms();
        if now < NEXT.load(Ordering::Relaxed) {
            return;
        }
        NEXT.store(now + 100, Ordering::Relaxed);
        let (budget, used, _) = crate::shared::cached();
        let need = size.saturating_add(crate::shared::reserve()).saturating_sub(budget.saturating_sub(used)).max(size);
        let freed = self.trim_shared(need, windows);
        self.video_memory();
        tracing::debug!(size, need_mb = need >> 20, freed_mb = freed >> 20, "shared memory short: trimmed");
    }

    /// Gives shared memory back in [`crate::shared::ORDER`] until `need` bytes
    /// are let go; what was let go is freed once what finished has landed
    /// ([`bury_now`]). Returns the bytes.
    pub(crate) fn trim_shared(&self, need: u64, windows: Option<&mut dyn FnMut() -> u64>) -> u64 {
        self.trim_shared_steps(need, windows, crate::residency::room_frames(), &mut [0; 4])
    }

    /// [`Self::trim_shared`], adding what each step gave back to `steps` (in [`crate::shared::ORDER`]);
    /// without `windows`, windows idle for `frames` frames go
    /// ([`crate::residency::room_frames`], or [`crate::residency::last_ditch_frames`] after a failure).
    fn trim_shared_steps(
        &self,
        need: u64,
        windows: Option<&mut dyn FnMut() -> u64>,
        frames: u64,
        steps: &mut [u64; 4],
    ) -> u64 {
        use crate::shared::Step;
        let mut windows = windows;
        // Empty heaps of title buffers' copies first (nothing without
        // `VICTORY_TITLE_BUFFER_HEAPS`).
        let heaps = crate::bufferheaps::trim_for_room();
        let (freed, _) = crate::shared::trim(
            need.saturating_sub(heaps),
            |step| {
                let (index, gave) = match step {
                    Step::TitleStock => (0, self.drop_title_stock()),
                    Step::UploadPool => (1, trim_upload_all()),
                    Step::ScratchSpare => (2, trim_spare_to(scratch_floor())),
                    Step::Windows => (
                        3,
                        match windows.as_mut() {
                            Some(f) => f(),
                            None => crate::shadow::let_go_for_room_after(None, frames),
                        },
                    ),
                };
                steps[index] = steps[index].saturating_add(gave);
                gave
            },
            bury_now,
        );
        freed.saturating_add(heaps)
    }

    fn map_shared_buffer(&self, buffer: ID3D12Resource) -> windows::core::Result<(ID3D12Resource, *mut u8)> {
        let mut data = std::ptr::null_mut();
        // SAFETY: CPU-visible L0 memory. The owner keeps the map alive.
        unsafe {
            buffer.Map(0, None, Some(&mut data))?;
        }
        #[cfg(feature = "diagnostics")]
        crate::book::made(&buffer, || "a shared buffer".into());
        Ok((buffer, data.cast()))
    }

    fn create_shared_buffer(&self, size: u64) -> windows::core::Result<ID3D12Resource> {
        MADE[2].fetch_add(1, Ordering::Relaxed);
        MADE[3].fetch_add(size, Ordering::Relaxed);
        let heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_CUSTOM,
            CPUPageProperty: D3D12_CPU_PAGE_PROPERTY_WRITE_BACK,
            MemoryPoolPreference: D3D12_MEMORY_POOL_L0,
            ..Default::default()
        };
        let desc = uav_desc(size);
        let mut buffer: Option<ID3D12Resource> = None;
        // SAFETY: plain creation with a live device and valid descriptor.
        unsafe {
            self.device.CreateCommittedResource(
                &heap,
                not_resident(),
                &desc,
                D3D12_RESOURCE_STATE_COMMON,
                None,
                &mut buffer,
            )?;
        }
        buffer.ok_or_else(windows::core::Error::empty)
    }

    /// Whether buffers can lie in the card's memory and be mapped by the CPU
    /// (`D3D12_HEAP_TYPE_GPU_UPLOAD`: a resizable BAR, and a system and driver
    /// that offer it); logged once.
    pub(crate) fn mapped_card_memory(&self) -> bool {
        mapped_card_memory_of(&self.device)
    }

    /// A buffer in the card's own memory that the CPU maps, shaders read and
    /// (with `written`) may write. The CPU should only write it: a read of the
    /// mapping crosses the bus a few bytes at a time.
    pub(crate) fn mapped_card_buffer(&self, size: u64, written: bool) -> Option<(ID3D12Resource, *mut u8)> {
        if !self.mapped_card_memory() {
            return None;
        }
        MADE[4].fetch_add(1, Ordering::Relaxed);
        MADE[5].fetch_add(size, Ordering::Relaxed);
        let heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_GPU_UPLOAD,
            ..Default::default()
        };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: size.max(1),
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            Flags: if written {
                D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS
            } else {
                D3D12_RESOURCE_FLAG_NONE
            },
            ..Default::default()
        };
        let mut buffer: Option<ID3D12Resource> = None;
        let mut data = std::ptr::null_mut();
        // SAFETY: plain creation and mapping of a CPU-visible buffer.
        let made = unsafe {
            self.device
                .CreateCommittedResource(
                    &heap,
                    not_resident(),
                    &desc,
                    D3D12_RESOURCE_STATE_COMMON,
                    None,
                    &mut buffer,
                )
                .and_then(|()| {
                    let b = buffer.as_ref().ok_or_else(windows::core::Error::empty)?;
                    resident(&self.device, b)?;
                    mapped(&self.device)?;
                    b.Map(0, None, Some(&mut data))
                })
        };
        match made {
            Ok(()) => Some((buffer?, data.cast())),
            Err(e) => {
                tracing::warn!(error = %e, size, "no buffer in card memory the CPU maps");
                None
            }
        }
    }

    /// The card side of a title buffer's copy, or the hashes of its pieces:
    /// buffers that live as long as the title keeps the buffer. In a heap of
    /// ours with `VICTORY_CARD_BUFFER_HEAPS` (`crate::bufferheaps`), else
    /// [`Self::uav_buffer`].
    ///
    /// The flag: the buffer holds an older one's bytes, not zeros (a piece of
    /// a heap used again), and the caller writes all of it before any use.
    pub(crate) fn title_card_buffer(&self, size: u64) -> Option<(ID3D12Resource, bool)> {
        use crate::bufferheaps::{Kind, on};
        if on(Kind::Card) {
            let _timed = crate::winaudit::creating();
            // SAFETY: a buffer's description.
            if let Some(placed) = unsafe { crate::bufferheaps::buffer(&self.device, Kind::Card, &uav_desc(size)) } {
                MADE[4].fetch_add(1, Ordering::Relaxed);
                MADE[5].fetch_add(size, Ordering::Relaxed);
                #[cfg(feature = "diagnostics")]
                crate::book::made(&placed.resource, || "an unordered access buffer in a heap".into());
                return Some((placed.resource, placed.stale));
            }
        }
        self.uav_buffer(size).map(|buffer| (buffer, false))
    }

    /// A device-local buffer shaders may write (unordered access) and indirect
    /// execution may read, starting in the common state.
    #[track_caller]
    pub(crate) fn uav_buffer(&self, size: u64) -> Option<ID3D12Resource> {
        let _for = entry_burst::making_for(std::panic::Location::caller());
        let _timed = crate::winaudit::creating();
        MADE[4].fetch_add(1, Ordering::Relaxed);
        MADE[5].fetch_add(size, Ordering::Relaxed);
        let heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_DEFAULT,
            ..Default::default()
        };
        let desc = uav_desc(size);
        let mut buffer: Option<ID3D12Resource> = None;
        // SAFETY: plain creation of a device-local buffer.
        let made = unsafe {
            self.device.CreateCommittedResource(
                &heap,
                not_resident(),
                &desc,
                D3D12_RESOURCE_STATE_COMMON,
                None,
                &mut buffer,
            )
        };
        #[cfg(feature = "diagnostics")]
        if let Some(b) = &buffer {
            crate::book::made(b, || "an unordered access buffer".into());
        }
        let made = made.and_then(|()| buffer.as_ref().map_or(Ok(()), |b| resident(&self.device, b))).and_then(|()| mapped(&self.device));
        match made {
            Ok(()) => buffer,
            Err(e) => {
                tracing::warn!(error = %e, size, "no unordered-access buffer");
                None
            }
        }
    }
}

/// The description of a buffer of `size` bytes shaders may write.
fn uav_desc(size: u64) -> D3D12_RESOURCE_DESC {
    D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: size.max(1),
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
        ..Default::default()
    }
}

/// For adapters without device-removed data (the software one): the last
/// commands each list of the failed submission noted (diagnostics, with
/// `VICTORY_D3D12_DRED`).
fn last_notes(runs: &[&HostList]) -> String {
    #[cfg(feature = "diagnostics")]
    {
        let mut text = String::new();
        for (i, r) in runs.iter().enumerate() {
            let notes = r.notes.lock().unwrap_or_else(|e| e.into_inner());
            for (n, _) in notes.iter().rev().take(6).rev() {
                text.push_str(&format!("; list {i} of {}, of its {}: {n}", runs.len(), notes.len()));
            }
        }
        text
    }
    #[cfg(not(feature = "diagnostics"))]
    {
        let _ = runs;
        String::new()
    }
}

/// Where the faulting address `va` lies against a range `(start, bytes)` a
/// command reads (diagnostics).
#[cfg(feature = "diagnostics")]
fn fault_in(va: u64, (start, bytes): (u64, u64)) -> String {
    let end = start + bytes;
    if va < start {
        format!(" (fault {:#x} below its source)", start - va)
    } else if va < end {
        format!(" (fault at source +{:#x})", va - start)
    } else {
        format!(" (fault {:#x} past its source's end)", va - end)
    }
}

/// The commands that may have been running where a list stopped at
/// command `done`: those between the barriers around it (work between
/// barriers overlaps on the GPU), by kind, and what the markers just
/// before them say (`HostList::note_op`: diagnostics builds with
/// device-removed data on).
/// For a list that stopped at command `done`: what the indirect executions
/// there ran, from the one before it to the next barrier (four at most), and
/// what the heap slots their user data names hold now.
#[cfg(feature = "diagnostics")]
fn indirects_around(history: &[D3D12_AUTO_BREADCRUMB_OP], done: usize, all: &indirects::Shared) -> String {
    let indirect = |op: &D3D12_AUTO_BREADCRUMB_OP| *op == D3D12_AUTO_BREADCRUMB_OP_EXECUTEINDIRECT;
    let all = all.lock().unwrap_or_else(|e| e.into_inner());
    let mut text = String::new();
    let mut shown = 0;
    let mesh = |op: &D3D12_AUTO_BREADCRUMB_OP| *op == D3D12_AUTO_BREADCRUMB_OP_DISPATCHMESH;
    for (at, op) in history.iter().enumerate().skip(done.saturating_sub(1)) {
        if shown == 4 || (at > done && *op == D3D12_AUTO_BREADCRUMB_OP_RESOURCEBARRIER) {
            break;
        }
        if !indirect(op) && !mesh(op) {
            continue;
        }
        shown += 1;
        let direct = mesh(op);
        let nth = if direct { indirects::before(history, at, mesh) } else { indirects::before(history, at, indirect) };
        let Some((what, words)) = all.nth(nth, direct) else {
            continue;
        };
        text.push_str(&format!("; command {at} ran {what}"));
        for (word, slot, what) in crate::descriptor::host::describe_slots(words) {
            text.push_str(&format!(", word {word} slot {slot}: {what}"));
        }
    }
    text
}

fn in_flight(history: &[D3D12_AUTO_BREADCRUMB_OP], markers: &[(u32, String)], done: usize) -> String {
    let barrier = |op: &D3D12_AUTO_BREADCRUMB_OP| *op == D3D12_AUTO_BREADCRUMB_OP_RESOURCEBARRIER;
    let from = history[..done].iter().rposition(barrier).map_or(0, |b| b + 1);
    let to = history[done..]
        .iter()
        .position(barrier)
        .map_or(history.len(), |b| (done + b).max(done + 1));
    let mut text = format!(", commands {from}..{to} between its barriers:");
    let mut shown = 0;
    // From just before the command the GPU had not finished: the first
    // twelve after the barrier named draws long done when a list of 79
    // mesh draws stopped at its 45th (run 41).
    for i in from.max(done.saturating_sub(4))..to {
        let op = history[i];
        if op == D3D12_AUTO_BREADCRUMB_OP_SETMARKER || shown == 12 {
            continue;
        }
        shown += 1;
        let marker = i
            .checked_sub(1)
            .filter(|&m| history[m] == D3D12_AUTO_BREADCRUMB_OP_SETMARKER)
            .and_then(|m| markers.iter().find(|(at, _)| *at as usize == m))
            .map_or("no marker", |(_, s)| s.as_str());
        text.push_str(&format!("; command {i} (op {}): {marker}", op.0));
    }
    text
}

pub(crate) fn transition(
    resource: &ID3D12Resource,
    before: D3D12_RESOURCE_STATES,
    after: D3D12_RESOURCE_STATES,
) -> D3D12_RESOURCE_BARRIER {
    D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                // SAFETY: a borrowed pointer; the barrier never releases it.
                pResource: unsafe { std::mem::transmute_copy(resource) },
                Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                StateBefore: before,
                StateAfter: after,
            }),
        },
    }
}

/// A window of the given client size, owned by its own message thread.
fn window(width: u32, height: u32) -> windows::core::Result<HWND> {
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("victory-window".into())
        .spawn(move || {
            let made = make_window(width, height);
            let ok = made.is_ok();
            let _ = sender.send(made.map(|h| h.0 as usize));
            if ok {
                pump();
            }
        })
        .map_err(|_| windows::core::Error::empty())?;
    let hwnd = receiver
        .recv()
        .map_err(|_| windows::core::Error::empty())??;
    Ok(HWND(hwnd as *mut _))
}

extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: the default handling for our window.
    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}

fn make_window(width: u32, height: u32) -> windows::core::Result<HWND> {
    const CLASS: PCWSTR = w!("VIctory");
    // SAFETY: registers our class once and creates a window of it.
    unsafe {
        let instance = GetModuleHandleW(None)?;
        let class = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(window_proc),
            hInstance: instance.into(),
            lpszClassName: CLASS,
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            ..Default::default()
        };
        RegisterClassExW(&class);
        let mut rect = RECT {
            left: 0,
            top: 0,
            right: width as i32,
            bottom: height as i32,
        };
        AdjustWindowRect(&mut rect, WS_OVERLAPPEDWINDOW, false)?;
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            CLASS,
            w!("VIctory"),
            WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            rect.right - rect.left,
            rect.bottom - rect.top,
            None,
            None,
            Some(instance.into()),
            None,
        )
    }
}

fn pump() {
    let mut message = MSG::default();
    // SAFETY: the standard message loop of this thread's window.
    unsafe {
        while GetMessageW(&mut message, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
}

#[cfg(test)]
mod trail {
    /// The trail keeps the newest things, and the report made when the
    /// host device is removed says them and the pipeline library's state
    /// (no card is asked for any of it).
    #[test]
    fn the_removal_report_says_the_newest_things_done() {
        for n in 0..super::TRAIL_MOST + 5 {
            super::trail(|| format!("thing {n} done"));
        }
        let text = super::removal_context();
        assert!(text.contains("the submitting thread was"));
        assert!(text.contains("pipeline library: no call running"));
        assert!(text.contains(&format!("thing {} done", super::TRAIL_MOST + 4)));
        assert!(!text.contains("thing 4 done"), "the oldest entries are dropped");
    }
}

#[cfg(test)]
mod spare {
    use super::Spare;

    /// Kept things come back by size, the last given first, and nothing is
    /// kept past the limit.
    #[test]
    fn kept_things_come_back_by_size_within_the_limit() {
        let mut spare: Spare<u32> = Spare::new();
        assert_eq!(spare.take(4), None);
        assert_eq!(spare.give(1, 4, 10), None);
        assert_eq!(spare.give(2, 1, 10), None);
        assert_eq!(spare.give(3, 4, 10), None);
        assert_eq!(spare.bytes, 9);
        // Past the limit: handed back, nothing changes.
        assert_eq!(spare.give(4, 4, 10), Some(4));
        assert_eq!(spare.bytes, 9);
        assert_eq!(spare.take(2), None, "no thing of that size");
        assert_eq!(spare.take(4), Some(3));
        assert_eq!(spare.take(4), Some(1));
        assert_eq!(spare.take(4), None);
        assert_eq!(spare.take(1), Some(2));
        assert_eq!(spare.bytes, 0);
        assert!(spare.kept.is_empty());
    }
}

#[cfg(test)]
#[path = "host/tests/refresh_tests.rs"]
mod refresh_tests;

#[cfg(test)]
#[path = "host/tests/batch.rs"]
mod batch;

#[cfg(test)]
#[path = "host/tests/retired_batch_tests.rs"]
mod retired_batch_tests;
