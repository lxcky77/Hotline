//! `xmem.dll`: console memory, served from host memory. The GPU side works
//! from CPU addresses (unified memory), so memory types and bandwidth
//! classes change nothing here; what constrains addresses (alignment,
//! 2 MiB pages, address-bit limits) is honoured.
#![allow(non_snake_case)]
// Title code calls these through its import table, passing pointers the real
// API would trust.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::alloc::{Layout, alloc, dealloc};
use std::collections::{BTreeMap, HashMap};
use std::ffi::c_void;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, OnceLock, RwLock, RwLockReadGuard, RwLockWriteGuard};

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_COMMITMENT_LIMIT, HANDLE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::System::Memory::{
    CreateFileMappingW, MEM_ADDRESS_REQUIREMENTS, MEM_COMMIT, MEM_EXTENDED_PARAMETER,
    MEM_PRESERVE_PLACEHOLDER, MEM_RELEASE, MEM_REPLACE_PLACEHOLDER, MEM_RESERVE,
    MEM_RESERVE_PLACEHOLDER, MEMORY_BASIC_INFORMATION, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile3,
    MemExtendedParameterAddressRequirements, PAGE_NOACCESS, PAGE_READWRITE, SEC_COMMIT,
    SEC_RESERVE, UnmapViewOfFile2, VirtualAlloc, VirtualAlloc2, VirtualFree, VirtualQueryEx,
};
use windows_sys::Win32::System::ProcessStatus::{
    K32GetPerformanceInfo, K32GetProcessMemoryInfo, PERFORMANCE_INFORMATION,
    PROCESS_MEMORY_COUNTERS,
};
use windows_sys::Win32::System::Threading::GetCurrentProcess;
use windows_sys::core::BOOL;

use crate::{HleModule, hle_export};

const MIB: usize = 1 << 20;

/// Whether we run under Wine (its ntdll exports `wine_get_version`).
pub(crate) fn on_wine() -> bool {
    static WINE: LazyLock<bool> = LazyLock::new(|| {
        use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleA, GetProcAddress};
        // SAFETY: plain lookups in ntdll, always loaded.
        unsafe {
            let ntdll = GetModuleHandleA(c"ntdll.dll".as_ptr().cast());
            !ntdll.is_null() && GetProcAddress(ntdll, c"wine_get_version".as_ptr().cast()).is_some()
        }
    });
    *WINE
}

/// Standard memory the title has handed to the system.
static TRANSFERRED: AtomicUsize = AtomicUsize::new(0);

/// What the title holds through its own calls, for the working-set
/// statistics: bytes of `XMemAllocDefault` blocks, bytes of committed
/// `XMemVirtualAlloc` blocks (with their sizes, for the free that names
/// none), and the highest total seen. Physical pages are counted from the
/// page table.
static HEAP_BYTES: AtomicUsize = AtomicUsize::new(0);
static VIRTUAL_BYTES: AtomicUsize = AtomicUsize::new(0);
static VIRTUAL_BLOCKS: Mutex<BTreeMap<usize, usize>> = Mutex::new(BTreeMap::new());
static USED_PEAK: AtomicUsize = AtomicUsize::new(0);

/// Bytes the title holds now by its own calls: heap blocks, committed
/// virtual blocks, physical pages it allocated. Also raises the peak.
fn title_used() -> usize {
    let pages = PAGES.read().unwrap_or_else(|e| e.into_inner()).pages.len();
    let used = HEAP_BYTES
        .load(Ordering::Relaxed)
        .saturating_add(VIRTUAL_BYTES.load(Ordering::Relaxed))
        .saturating_add(pages.saturating_mul(PAGE));
    USED_PEAK.fetch_max(used, Ordering::Relaxed);
    used
}

fn track_virtual(at: usize, size: usize) {
    if let Some(old) = VIRTUAL_BLOCKS.lock().unwrap_or_else(|e| e.into_inner()).insert(at, size) {
        VIRTUAL_BYTES.fetch_sub(old.min(VIRTUAL_BYTES.load(Ordering::Relaxed)), Ordering::Relaxed);
    }
    VIRTUAL_BYTES.fetch_add(size, Ordering::Relaxed);
    if size >= MIB {
        title_used();
    }
}

fn untrack_virtual(at: usize) {
    if let Some(size) = VIRTUAL_BLOCKS.lock().unwrap_or_else(|e| e.into_inner()).remove(&at) {
        VIRTUAL_BYTES.fetch_sub(size.min(VIRTUAL_BYTES.load(Ordering::Relaxed)), Ordering::Relaxed);
    }
}

// Console additions to the host's flags.
/// 2 MiB pages; the host reads this bit as large pages, which need a
/// privilege.
const PAGES_2M: u32 = 0x2000_0000;
/// With `PAGES_2M`: 64 KiB pages; the host reads it as AWE memory.
const PAGES_64K_BIT: u32 = 0x40_0000;
const PAGES_64K: u32 = PAGES_2M | PAGES_64K_BIT;
/// The host's protection constants and `PAGE_GUARD`. Above them the console
/// adds GPU access bits (0x800-0x40000). Write-combining and uncached are
/// dropped too: our GPU side reads this memory through the CPU.
const HOST_PROTECTION: u32 = 0x1ff;
/// XMem flags of memory both processors reach: all of ours.
const GRAPHICS: u64 = 3;
/// XMem flag bit of 32-bit graphics memory.
const ADDRESS_32BIT: u64 = 4;
/// The host's write watching (not in windows-sys' memory module).
const MEM_WRITE_WATCH: u32 = 0x20_0000;
/// The last address bit the GPU's by-address directory reaches
/// (`victory_shader::emit::MEMORY_PAGES` = 2^21 pages of 64 KiB = 128 GiB).
/// Title memory above it is read as 0 by shaders that reach it by address
/// (page 0x1fffff, "pages that had no copy"); placed there it loses vehicle
/// panels and faces (#218). Kept here: this crate does not depend on the shader crate.
const TITLE_TOP_BITS: u32 = 37;

victory_core::launch_var!("VICTORY_TITLE_SPARE_MB", "8192", "MiB of address space kept for the title from the start, given back when a reservation is refused (0: none)");

/// Address space kept free for the title in [4 GiB, 2^37) from the start
/// (`VICTORY_TITLE_SPARE_MB`, 8,192 by default, 0: none). On some PCs (e.g.
/// with Streamline/DLSS loaded) the window is fragmented by the time the title
/// asks for its 6.5 GB heap (`XMemVirtualAlloc refused size=6538919936 ... os
/// error 8`, then the crash at +0x1e6c284). The spare is given back and the
/// title's request is tried again.
static TITLE_SPARE: Mutex<usize> = Mutex::new(0);

/// Reserves [`TITLE_SPARE`] (address space only); call it first thing.
pub fn reserve_title_spare() {
    const MEM_TOP_DOWN: u32 = 0x10_0000;
    let mb = std::env::var("VICTORY_TITLE_SPARE_MB")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(8192);
    if mb == 0 {
        return;
    }
    let (lowest, highest) = address_range(0);
    let mut requirements = MEM_ADDRESS_REQUIREMENTS {
        LowestStartingAddress: lowest as *mut c_void,
        HighestEndingAddress: highest as *mut c_void,
        Alignment: 0,
    };
    let mut parameter = MEM_EXTENDED_PARAMETER::default();
    parameter.Anonymous1._bitfield = MemExtendedParameterAddressRequirements as u64;
    parameter.Anonymous2.Pointer = (&raw mut requirements).cast();
    // SAFETY: a fresh reservation; the parameter points at `requirements`,
    // which outlives the call.
    let at = unsafe {
        VirtualAlloc2(
            GetCurrentProcess(),
            std::ptr::null(),
            mb << 20,
            MEM_RESERVE | MEM_TOP_DOWN,
            PAGE_NOACCESS,
            &mut parameter,
            1,
        )
    };
    if at.is_null() {
        tracing::warn!(mb, error = %std::io::Error::last_os_error(), "title spare not reserved");
        return;
    }
    *TITLE_SPARE.lock().unwrap_or_else(|e| e.into_inner()) = at as usize;
    tracing::info!(mb, at = format_args!("{at:p}"), "address space kept for the title (VICTORY_TITLE_SPARE_MB)");
}

/// Gives [`TITLE_SPARE`] back: whether there was one.
fn release_title_spare() -> bool {
    let mut spare = TITLE_SPARE.lock().unwrap_or_else(|e| e.into_inner());
    if *spare == 0 {
        return false;
    }
    // SAFETY: our own reservation, nothing in it.
    let freed = unsafe { VirtualFree(*spare as *mut c_void, 0, MEM_RELEASE) } != 0;
    *spare = 0;
    freed
}

/// The largest free run of addresses in [`lowest`, `highest`], and how many
/// free runs there are: said when a reservation there is refused.
fn largest_free_gap(lowest: usize, highest: usize) -> (usize, usize) {
    const MEM_FREE: u32 = 0x1_0000;
    let (mut at, mut best, mut runs) = (lowest, 0usize, 0usize);
    while at < highest {
        // SAFETY: plain data, filled by the call.
        let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: `info` is an out-parameter of the right size.
        let n = unsafe {
            VirtualQueryEx(GetCurrentProcess(), at as *const c_void, &mut info, size_of::<MEMORY_BASIC_INFORMATION>())
        };
        if n == 0 || info.RegionSize == 0 {
            break;
        }
        let end = (info.BaseAddress as usize).saturating_add(info.RegionSize).min(highest);
        if info.State == MEM_FREE {
            runs += 1;
            best = best.max(end - at);
        }
        at = end;
    }
    (best, runs)
}

victory_core::launch_var!("VICTORY_XMEM_OWN_SEARCH", "1", "The title's reservations in its window are placed by a first-fit walk of it (0: the system's search)");

/// Whether the title's reservations in its window are placed at an address
/// our own walk of the window found ([`reserve_first_fit`]), not by the
/// system's search (`VICTORY_XMEM_OWN_SEARCH=0`: the system's, as before).
/// Avoids a long kernel `MiFindEmptyAddressRange` stall under the process
/// address-space lock (trustno1-coder/VIctory-NVIDIA#3765).
fn own_search() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = !std::env::var_os("VICTORY_XMEM_OWN_SEARCH").is_some_and(|v| v == "0");
        tracing::info!(
            on,
            "the title's reservations in its window are placed by our own walk of it, not the system's search (VICTORY_XMEM_OWN_SEARCH=0: the system's)"
        );
        on
    })
}

/// The first address from `from` at which `size` bytes, `align`ed (64 KiB at
/// least, the allocation granularity), fit inside one free region of
/// `regions` (start, length, free; in address order) and end by `highest`
/// (the window's last address, inclusive).
fn first_fit(
    regions: impl IntoIterator<Item = (usize, usize, bool)>,
    from: usize,
    highest: usize,
    size: usize,
    align: usize,
) -> Option<usize> {
    let align = align.max(64 << 10).next_power_of_two();
    let limit = highest.saturating_add(1);
    regions.into_iter().filter(|&(_, _, free)| free).find_map(|(start, len, _)| {
        let end = start.saturating_add(len).min(limit);
        let at = start.max(from).checked_add(align - 1)? & !(align - 1);
        (at < end && end - at >= size).then_some(at)
    })
}

/// This process's regions of addresses from `from` up to `highest`: start,
/// length and whether free, in address order, each asked for as it is read.
fn regions(from: usize, highest: usize) -> impl Iterator<Item = (usize, usize, bool)> {
    const MEM_FREE: u32 = 0x1_0000;
    let mut at = from;
    std::iter::from_fn(move || {
        if at > highest {
            return None;
        }
        // SAFETY: plain data, filled by the call.
        let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: `info` is an out-parameter of the right size.
        let n = unsafe {
            VirtualQueryEx(GetCurrentProcess(), at as *const c_void, &mut info, size_of::<MEMORY_BASIC_INFORMATION>())
        };
        let start = info.BaseAddress as usize;
        let next = start.saturating_add(info.RegionSize);
        if n == 0 || info.RegionSize == 0 || next <= at {
            return None;
        }
        at = next;
        Some((start, info.RegionSize, info.State == MEM_FREE))
    })
}

/// Reserves (or reserves and commits, as `kind` says) `size` bytes in
/// [`lowest`, `highest`] at the first place [`first_fit`] finds there, the
/// address given to the system so that it searches nothing.
fn reserve_first_fit(
    lowest: usize,
    highest: usize,
    size: usize,
    align: usize,
    kind: u32,
    protect: u32,
) -> Option<*mut c_void> {
    let step = align.max(64 << 10).next_power_of_two();
    // Not from 0 (the 32-bit window's start): a null address is the system's
    // to choose, anywhere.
    let mut from = lowest.max(step);
    for _ in 0..4 {
        let at = first_fit(regions(from, highest), from, highest, size, align)?;
        // SAFETY: a free range of our own addresses, as the walk just found
        // it; the system refuses it if it has been taken since.
        let got = unsafe { VirtualAlloc2(GetCurrentProcess(), at as *const c_void, size, kind, protect, std::ptr::null_mut(), 0) };
        if !got.is_null() {
            return Some(got);
        }
        from = at.saturating_add(step);
    }
    None
}

victory_core::launch_var!("VICTORY_TEST_REFUSE_MB", "", "For tests: the title's first reservation of this many MiB at an address of our choice is refused");

/// For tests: `VICTORY_TEST_REFUSE_MB=<n>` acts as if Windows refused the
/// title's first reservation of `n` MiB (rounded down) at an address of our
/// choice: 6236 for its 6.5 GB heap.
fn refuse_for_test(size: usize) -> bool {
    static AT_LEAST: OnceLock<Option<usize>> = OnceLock::new();
    static DONE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    let Some(at_least) = *AT_LEAST.get_or_init(|| {
        std::env::var("VICTORY_TEST_REFUSE_MB").ok()?.trim().parse::<usize>().ok().map(|mb| mb << 20)
    }) else {
        return false;
    };
    size >> 20 == at_least >> 20 && !DONE.swap(true, Ordering::Relaxed)
}

/// The addresses XMem `flags` allow, first and last: the low 4 GiB for
/// 32-bit memory; else from 4 GiB (kept for 32-bit requests, which the
/// title's big pools would otherwise crowd out) up to 46 down to 40 bits
/// from the field at bit 12, or 40 bits without one: the console keeps
/// title memory there, and its ray-tracing structures must be (
/// the title's BVH builder refuses one above; the title asks for its GPU heap
/// with no field). Decision 0001.
fn address_range(flags: u64) -> (usize, usize) {
    let bits = match (flags & ADDRESS_32BIT, flags >> 12 & 7) {
        (0, 0) => 40,
        (0, field) => 47 - field,
        _ => return (0, u32::MAX as usize),
    };
    // Below the by-address directory's reach: the title's pools fit there
    // many times over, and shaders read nothing above it.
    (1 << 32, (1 << bits.min(TITLE_TOP_BITS as u64)) - 1)
}

pub extern "system" fn XMemVirtualAlloc(
    base: *mut c_void,
    size: usize,
    kind: u32,
    flags: u64,
    protect: u32,
) -> *mut c_void {
    let (lowest, highest) = address_range(flags);
    let mut requirements = MEM_ADDRESS_REQUIREMENTS {
        LowestStartingAddress: lowest as *mut c_void,
        HighestEndingAddress: highest as *mut c_void,
        Alignment: if kind & (PAGES_2M | PAGES_64K_BIT) == PAGES_2M {
            2 * MIB
        } else {
            0
        },
    };
    let asked = protect;
    // (For the allocation classes, ALLOCATTR: what the title asked.)
    let asked_kind = kind;
    let mut protect = match protect & HOST_PROTECTION {
        0 => PAGE_NOACCESS,
        p => p,
    };
    // A reservation of 64 KiB pages takes physical pages later
    // (`XMemMapPhysicalPages`); on the host only a placeholder can.
    // shortcut: committing part of such a reservation later would fail
    // (the title's 23 calls never do); replace that part of the
    // placeholder then.
    let placeholder = kind & PAGES_64K == PAGES_64K && kind & MEM_COMMIT == 0;
    if placeholder {
        if kind & MEM_REPLACE_PLACEHOLDER != 0 {
            // Part of a placeholder the title split: it stays one. (Its
            // memory class: what the title asked for it.)
            victory_gpu::title_memory_protection(base as usize, size, asked, flags, true, false);
            return base;
        }
        protect = PAGE_NOACCESS;
    }
    let mut kind = kind & !(PAGES_2M | PAGES_64K_BIT);
    if placeholder {
        kind |= MEM_RESERVE | MEM_RESERVE_PLACEHOLDER;
    }
    let mut parameter = MEM_EXTENDED_PARAMETER::default();
    parameter.Anonymous1._bitfield = MemExtendedParameterAddressRequirements as u64;
    parameter.Anonymous2.Pointer = (&raw mut requirements).cast();
    // Address requirements apply to reservations at an address of our choice.
    let constrained = base.is_null();
    if constrained {
        kind |= MEM_RESERVE;
        // The GPU side copies only the pages the title wrote since its last
        // copy (`victory_gpu`, decision 0007); placeholders cannot be
        // watched (their physical-page views are copied whole).
        if kind & MEM_RESERVE_PLACEHOLDER == 0 {
            kind |= MEM_WRITE_WATCH;
        }
    }
    const MEM_TOP_DOWN: u32 = 0x10_0000;
    let align = requirements.Alignment;
    let mut allocate = |kind: u32| {
        // In the window, at the place our own walk of it found (see
        // [`own_search`]); from its top, as the system finds it.
        if constrained
            && kind & MEM_TOP_DOWN == 0
            && own_search()
            && let Some(at) = reserve_first_fit(lowest, highest, size, align, kind, protect)
        {
            return at;
        }
        // SAFETY: the title's own arguments, cleaned of console bits; the
        // parameter points at `requirements`, which outlives the call.
        unsafe {
            VirtualAlloc2(
                GetCurrentProcess(),
                base,
                size,
                kind,
                protect,
                if constrained {
                    &mut parameter
                } else {
                    std::ptr::null_mut()
                },
                constrained.into(),
            )
        }
    };
    let mut at = if constrained && refuse_for_test(size) { std::ptr::null_mut() } else { allocate(kind) };
    if at.is_null() && constrained {
        let error = std::io::Error::last_os_error();
        let (gap, runs) = largest_free_gap(lowest, highest);
        let spare = release_title_spare();
        if spare {
            at = allocate(kind);
        }
        tracing::warn!(
            size,
            kind = format_args!("{kind:#x}"),
            flags = format_args!("{flags:#x}"),
            %error,
            largest_free_mb = gap >> 20,
            free_runs = runs,
            spare_given_back = spare,
            at = format_args!("{at:p}"),
            "XMemVirtualAlloc: no room at first in the title's window"
        );
    }
    if at.is_null() {
        let error = std::io::Error::last_os_error();
        if kind & MEM_COMMIT != 0 {
            commit_refused(size, "virtual memory", error);
        } else {
            tracing::warn!(
                size,
                kind = format_args!("{kind:#x}"),
                flags = format_args!("{flags:#x}"),
                %error,
                "XMemVirtualAlloc refused"
            );
        }
    }
    if base.is_null() {
        tracing::debug!(
            size,
            kind = format_args!("{kind:#x}"),
            flags = format_args!("{flags:#x}"),
            at = format_args!("{at:p}"),
            "XMemVirtualAlloc"
        );
    }
    if !at.is_null() && !placeholder {
        victory_gpu::title_memory_allocated(at as usize, size);
        if base.is_null() && asked_kind & MEM_COMMIT != 0 {
            track_virtual(at as usize, size);
        }
    }
    note_protection(asked, kind, flags, at as usize, size);
    // The memory class of the range (`victory_gpu`'s `unified_back`): the
    // protection asked, with the cache mode of its reservation (a commit
    // cannot change that on the console).
    if !at.is_null() {
        let reserve = base.is_null() || asked_kind & MEM_RESERVE != 0;
        victory_gpu::title_memory_protection(at as usize, size, asked, flags, reserve, base.is_null());
    }
    // Reserved write-combined (0x400): memory the title's CPU writes and the
    // GPU reads. Fixed at reserve time on the console (a commit cannot change
    // it), so noted only for a reservation (`victory_gpu`'s `wc_no_back`).
    if !at.is_null() && asked & 0x400 != 0 && (base.is_null() || asked_kind & MEM_RESERVE != 0) {
        victory_gpu::title_memory_write_combined(at as usize, size);
    }
    if !at.is_null() && base.is_null() {
        victory_gpu::allocclass::note(
            at as usize,
            size,
            victory_gpu::allocclass::Attrs::of_virtual(
                asked_kind & PAGES_2M != 0,
                asked_kind & PAGES_64K == PAGES_64K,
                flags,
                asked,
            ),
        );
    }
    at
}

/// What the title asks its memory to be (the console's protection, with the
/// bits that say how each processor reaches it: 0x200 uncached, 0x400
/// write-combined, 0x800 and on the GPU's): said for the 1st, 2nd, 4th.. time of
/// each, with how much so far. (For placing it: memory the CPU reaches
/// uncached or write-combined is memory it does not read.)
fn note_protection(protect: u32, kind: u32, flags: u64, at: usize, size: usize) {
    type Seen = std::collections::HashMap<(u32, u32, u64), (u64, usize)>;
    static SEEN: std::sync::Mutex<Option<Seen>> = std::sync::Mutex::new(None);
    let (n, bytes) = {
        let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
        let e = seen.get_or_insert_with(Default::default).entry((protect, kind, flags)).or_default();
        *e = (e.0 + 1, e.1 + size);
        *e
    };
    if n.is_power_of_two() {
        tracing::info!(
            "title memory asked for as protection {protect:#x}, kind {kind:#x}, flags {flags:#x}: {n} times, {} MB, last {at:#x}+{size:#x}",
            bytes >> 20
        );
    }
}

/// `MEMORY_BASIC_INFORMATION` (the console's first 0x30 bytes are the
/// same), then the XMem flags and tag.
#[repr(C)]
pub struct BasicInformation {
    host: MEMORY_BASIC_INFORMATION,
    flags: u64,
    tag_code: u32,
    tag: [u8; 4],
}

// shortcut: every committed page reports graphics memory and no tag, since
// all of it is GPU-reachable here (the title's BVH builder, the
// only caller, wants graphics memory); remember the flags of
// `XMemVirtualAlloc` regions if a title tells CPU-only memory apart.
pub extern "system" fn XMemVirtualQuery(
    process: HANDLE,
    address: *const c_void,
    out: *mut BasicInformation,
) -> BOOL {
    let size = size_of::<MEMORY_BASIC_INFORMATION>();
    // SAFETY: the title passes room for the whole structure; the host
    // fails on a null one.
    unsafe {
        if VirtualQueryEx(process, address, out.cast(), size) == 0 {
            return 0;
        }
        let info = &mut *out;
        info.flags = if info.host.State == MEM_COMMIT {
            GRAPHICS
        } else {
            0
        };
        info.tag_code = 0;
        info.tag = [0; 4];
    }
    1
}

// `XMemAlloc` attributes: alignment as log2 (5 bits at 24, 4 bytes and up
// from 2), then the memory type, then bit 33: a 32-bit address.
const ALIGNMENT_SHIFT: u64 = 24;
const ALLOC_32BIT: u64 = 1 << 33;
/// Our block header: the block's size and alignment, just below the
/// pointer handed out.
const HEADER: usize = 2 * size_of::<usize>();

/// The Series S FidelityFX buffer's allocation request, including its
/// padding. Its D3D buffer covers 0x1412200 of these bytes.
const FIDELITYFX_ALLOC_BYTES: usize = 0x1420000;
static GUARDED_UNWATCHED: Mutex<BTreeMap<usize, usize>> = Mutex::new(BTreeMap::new());

fn guard_unwatched() -> bool {
    static ENABLED: LazyLock<bool> = LazyLock::new(|| {
        std::env::var_os("VICTORY_GUARD_UNWATCHED").is_some_and(|setting| setting == "1")
            && std::env::var_os("VICTORY_LAND_BESIDE").is_none_or(|setting| setting != "0")
            && !on_wine()
    });
    *ENABLED
}

/// Give the guard a title view and give the relay a writable alias of the
/// same bytes. Guarding a private heap block in place would force every
/// landing to open it and the next refresh to treat it as a title write.
fn alloc_guarded_unwatched() -> Option<*mut c_void> {
    use windows_sys::Win32::System::Memory::{FILE_MAP_WRITE, MapViewOfFile, UnmapViewOfFile};
    let size = FIDELITYFX_ALLOC_BYTES;
    // SAFETY: a new pagefile-backed section and a view of the whole section.
    unsafe {
        let section = CreateFileMappingW(
            INVALID_HANDLE_VALUE, std::ptr::null(), PAGE_READWRITE | SEC_RESERVE,
            0, size as u32, std::ptr::null(),
        );
        if section.is_null() {
            return None;
        }
        let view = MapViewOfFile(section, FILE_MAP_WRITE, 0, 0, size);
        if view.Value.is_null() {
            CloseHandle(section);
            return None;
        }
        if (view.Value as usize) % PAGE != 0 || VirtualAlloc(view.Value, size, MEM_COMMIT, PAGE_READWRITE).is_null() {
            UnmapViewOfFile(view);
            CloseHandle(section);
            return None;
        }
        let at = view.Value as usize;
        {
            let _mapping = victory_gpu::title_memory_remapping();
            victory_gpu::title_memory_section(section as usize, size as u64, false);
            victory_gpu::title_memory_remapped(at, size);
            victory_gpu::title_memory_view(at, size, section as usize, 0);
        }
        GUARDED_UNWATCHED.lock().unwrap_or_else(|e| e.into_inner()).insert(at, section as usize);
        tracing::info!(at = format_args!("{at:#x}"), size, "section-backed XMem allocation for VICTORY_GUARD_UNWATCHED");
        Some(view.Value)
    }
}

fn free_guarded_unwatched(address: *mut c_void) -> bool {
    use windows_sys::Win32::System::Memory::{UnmapViewOfFile, VirtualProtect};
    let at = address as usize;
    let Some(section) = GUARDED_UNWATCHED.lock().unwrap_or_else(|e| e.into_inner()).remove(&at) else {
        return false;
    };
    let size = FIDELITYFX_ALLOC_BYTES;
    let _mapping = victory_gpu::title_memory_remapping();
    victory_gpu::title_memory_unmapping(at, size);
    // SAFETY: the table supplies the address and handle of our section view.
    if unsafe { UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS { Value: address }) } != 0 {
        victory_gpu::title_memory_section_gone(section);
        unsafe { CloseHandle(section as HANDLE) };
    } else {
        let error = std::io::Error::last_os_error();
        // A failed unmap leaves a live view. Restore write access before
        // registering it again because the guard records were cleared.
        let mut old = 0;
        unsafe { VirtualProtect(address, size, PAGE_READWRITE, &mut old) };
        victory_gpu::title_memory_remapped(at, size);
        victory_gpu::title_memory_view(at, size, section, 0);
        GUARDED_UNWATCHED.lock().unwrap_or_else(|e| e.into_inner()).insert(at, section);
        tracing::warn!(at = format_args!("{at:#x}"), %error, "section-backed XMem allocation could not be unmapped");
    }
    true
}

/// Bit of the header's alignment word that marks a block reserved by
/// [`watched_reservation`]: its block base is the reservation to release.
const WATCHED_BIT: usize = 1 << (usize::BITS - 1);

/// Reserves a large block so the kernel can report which pages the title
/// wrote (`VICTORY_WATCH_LARGE_XMEM=1`, after trustno1 PR #1038). Uses
/// [`address_range`] so allocations stay within the 4 GiB..128 GiB GPU
/// address bounds ([`TITLE_TOP_BITS`]). The GPU rounds its write-watch
/// queries out to 64 KiB boundaries.
fn watched_reservation(layout: Layout) -> *mut c_void {
    let large_align = layout.align() > PAGE;
    let (lowest, highest) = address_range(0);
    let mut requirements = MEM_ADDRESS_REQUIREMENTS {
        LowestStartingAddress: lowest as *mut c_void,
        HighestEndingAddress: highest as *mut c_void,
        Alignment: if large_align { layout.align() } else { 0 },
    };
    let mut parameter = MEM_EXTENDED_PARAMETER::default();
    parameter.Anonymous1._bitfield = MemExtendedParameterAddressRequirements as u64;
    parameter.Anonymous2.Pointer = (&raw mut requirements).cast();
    // SAFETY: the host chooses an address within `requirements`, which
    // outlives the call via `parameter`.
    unsafe {
        VirtualAlloc2(
            GetCurrentProcess(),
            std::ptr::null_mut(),
            layout.size().next_multiple_of(PAGE),
            MEM_RESERVE | MEM_COMMIT | MEM_WRITE_WATCH,
            PAGE_READWRITE,
            &mut parameter,
            1,
        )
    }
}

fn layout(size: usize, attributes: u64) -> Option<Layout> {
    // An alignment of at least 16 leaves room for the header.
    let align = 1usize << (attributes >> ALIGNMENT_SHIFT & 0x1f).max(4);
    Layout::from_size_align(size.checked_add(align)?, align).ok()
}

type AllocRoutine = extern "system" fn(usize, u64) -> *mut c_void;
type FreeRoutine = extern "system" fn(*mut c_void, u64);

/// The allocation and free routines the title's exe exports as
/// `__XMemAllocationHooks__` (the title does): `XMemAlloc` and
/// `XMemFree` call them, for the title's own calls and its middleware's;
/// the `…Default` exports do not.
fn hooks() -> [usize; 2] {
    static AT: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    let at = match AT.get() {
        Some(&at) => at,
        // Looked up once the title is mapped, which is before it runs.
        None => match crate::runtime::main_image() {
            Some(base) => *AT.get_or_init(|| {
                use windows_sys::Win32::System::LibraryLoader::GetProcAddress;
                // SAFETY: a mapped image and a NUL-terminated name.
                let at = unsafe {
                    GetProcAddress(base as _, c"__XMemAllocationHooks__".as_ptr().cast())
                }
                .map_or(0, |f| f as usize);
                tracing::info!(found = at != 0, "xmem allocation hooks");
                at
            }),
            None => 0,
        },
    };
    if at == 0 {
        return [0; 2];
    }
    // SAFETY: the export is two routine pointers.
    unsafe { (at as *const [usize; 2]).read() }
}

/// The title's general allocator, for middleware too: its hook if it has
/// one, else [`XMemAllocDefault`].
pub extern "system" fn XMemAlloc(size: usize, attributes: u64) -> *mut c_void {
    let at = match hooks()[0] {
        0 => XMemAllocDefault(size, attributes),
        hook => {
            // SAFETY: the title's own routine of this type.
            let alloc: AllocRoutine = unsafe { std::mem::transmute(hook) };
            alloc(size, attributes)
        }
    };
    note_alloc(at, size, attributes);
    at
}

/// The allocation classes (ALLOCATTR, `victory_gpu::allocclass`): a block
/// of 4 KiB or more `XMemAlloc` handed out, with its attributes (memory
/// type, allocator id, page size). Smaller ones fall in what holds them.
fn note_alloc(at: *mut c_void, size: usize, attributes: u64) {
    if !at.is_null() && size >= 0x1000 && victory_gpu::allocclass::on() {
        victory_gpu::allocclass::note(
            at as usize,
            size,
            victory_gpu::allocclass::Attrs::of_alloc(victory_gpu::allocclass::ALLOC, attributes),
        );
    }
}

/// See [`XMemAlloc`].
pub extern "system" fn XMemFree(address: *mut c_void, attributes: u64) {
    if !address.is_null() {
        victory_gpu::allocclass::forget(address as usize);
    }
    match hooks()[1] {
        0 => XMemFreeDefault(address, attributes),
        hook => {
            // SAFETY: the title's own routine of this type.
            let free: FreeRoutine = unsafe { std::mem::transmute(hook) };
            free(address, attributes)
        }
    }
}

/// The system allocator behind [`XMemAlloc`].
pub extern "system" fn XMemAllocDefault(size: usize, attributes: u64) -> *mut c_void {
    if attributes & ALLOC_32BIT != 0 {
        let at = XMemVirtualAlloc(
            std::ptr::null_mut(),
            size,
            MEM_RESERVE | MEM_COMMIT,
            GRAPHICS | ADDRESS_32BIT,
            PAGE_READWRITE,
        );
        // Our protection, not the title's: its memory class is not known.
        if !at.is_null() {
            victory_gpu::title_memory_protection_unknown(at as usize, size);
        }
        return at;
    }
    let Some(layout) = layout(size, attributes) else {
        return std::ptr::null_mut();
    };
    if size == FIDELITYFX_ALLOC_BYTES && layout.align() == PAGE && guard_unwatched()
        && let Some(address) = alloc_guarded_unwatched()
    {
        return address;
    }
    // shortcut: the host heap's addresses lie above 2^40, unlike the
    // console's; nothing seen builds ray-tracing structures in this memory
    // (the title uses its GPU heap). Sub-allocate from a
    // reservation below 2^40 if one does.
    let reservation = if layout.size() >= MIB && victory_gpu::watch_large_xmem() {
        watched_reservation(layout)
    } else {
        std::ptr::null_mut()
    };
    let block = if reservation.is_null() {
        // SAFETY: the layout has a non-zero size.
        unsafe { alloc(layout) }
    } else {
        victory_gpu::title_memory_allocated(reservation as usize, layout.size());
        // Private memory no other address shows: copies of it may hold what
        // shaders wrote ahead of it (`VICTORY_LAZY_LAND`). Forgotten by
        // `title_memory_freed` in [`XMemFreeDefault`].
        victory_gpu::title_memory_private(reservation as usize, layout.size());
        reservation.cast()
    };
    if block.is_null() {
        tracing::warn!(size, "XMemAllocDefault: the host heap is out of memory");
        return block.cast();
    }
    HEAP_BYTES.fetch_add(layout.size(), Ordering::Relaxed);
    if layout.size() >= MIB {
        title_used();
    }
    // SAFETY: the block holds the alignment (at least the header) and then
    // `size` bytes.
    unsafe {
        let user = block.add(layout.align());
        user.sub(HEADER)
            .cast::<[usize; 2]>()
            .write([layout.size(), layout.align() | if reservation.is_null() { 0 } else { WATCHED_BIT }]);
        user.cast()
    }
}

/// Frees what [`XMemAllocDefault`] returned, given the same attributes.
pub extern "system" fn XMemFreeDefault(address: *mut c_void, attributes: u64) {
    if address.is_null() {
        return;
    }
    if guard_unwatched() && free_guarded_unwatched(address) {
        return;
    }
    // SAFETY: the address came from `XMemAlloc` with these attributes: a
    // whole reservation, or a header-prefixed block.
    unsafe {
        if attributes & ALLOC_32BIT != 0 {
            untrack_virtual(address as usize);
            VirtualFree(address, 0, MEM_RELEASE);
            return;
        }
        let user = address.cast::<u8>();
        let [size, align] = user.sub(HEADER).cast::<[usize; 2]>().read();
        HEAP_BYTES.fetch_sub(size.min(HEAP_BYTES.load(Ordering::Relaxed)), Ordering::Relaxed);
        if align & WATCHED_BIT != 0 {
            let align = align & !WATCHED_BIT;
            victory_gpu::title_memory_freed(user.sub(align) as usize, size);
            VirtualFree(user.sub(align).cast(), 0, MEM_RELEASE);
            return;
        }
        dealloc(
            user.sub(align),
            Layout::from_size_align_unchecked(size, align),
        );
    }
}

/// A retail console has no tools memory.
pub extern "system" fn XMemIsToolsMemAvailable() -> BOOL {
    0
}

// Physical pages: on the console, 64 KiB frames a title maps into its own
// reservations, at more than one address if it likes. Here each allocation
// is a pagefile-backed section, its pages are 64 KiB slices of it, and a
// mapping is a view of consecutive slices in place of a host placeholder.

const PAGE: usize = 64 << 10;

struct Section {
    handle: HANDLE,
    pages: usize,
    /// The flags `XMemAllocatePhysicalPages` was given (for the allocation
    /// classes, ALLOCATTR).
    flags: u64,
    /// A view of the whole section, kept ([`Section::window`]); 0 if the
    /// host gave none.
    window: std::sync::OnceLock<usize>,
    /// A bit per page: committed, as far as [`Section::window`] asked.
    committed: Box<[std::sync::atomic::AtomicU64]>,
}

impl Section {
    /// Where bytes of `n` pages from page `index` on can be written,
    /// whether or not the pages are mapped anywhere, committed.
    ///
    /// Every DirectStorage write mapped a view of its pages, committed it,
    /// faulted each of its 4 KiB pages in and unmapped it again, all of it
    /// under the process's one address-space lock, with 24 workers, the
    /// title's own mapping calls (about 100,000 views of one page) and our
    /// guards asking for the same lock. One view of the section, kept,
    /// costs that once per page.
    /// `VICTORY_SECTION_WINDOW=0`: a view for each write, as before.
    fn window(&self, index: usize, n: usize) -> Option<usize> {
        use std::sync::atomic::Ordering;
        use windows_sys::Win32::System::Memory::{FILE_MAP_WRITE, MapViewOfFile};
        static ON: LazyLock<bool> =
            LazyLock::new(|| std::env::var_os("VICTORY_SECTION_WINDOW").is_none_or(|v| v != "0"));
        if !*ON || index + n > self.pages {
            return None;
        }
        let base = *self.window.get_or_init(|| {
            // SAFETY: the whole of a section we own.
            unsafe { MapViewOfFile(self.handle, FILE_MAP_WRITE, 0, 0, self.pages * PAGE) }.Value as usize
        });
        if base == 0 {
            return None;
        }
        let missing = |page: usize| self.committed[page / 64].load(Ordering::Acquire) >> (page % 64) & 1 == 0;
        let mut page = index;
        while page < index + n {
            if !missing(page) {
                page += 1;
                continue;
            }
            let run = (page..index + n).take_while(|&p| missing(p)).count();
            if run == 0 {
                continue; // another worker committed it meanwhile
            }
            if !commit(base + page * PAGE, run * PAGE) {
                return None;
            }
            for p in page..page + run {
                self.committed[p / 64].fetch_or(1 << (p % 64), Ordering::AcqRel);
            }
            page += run;
        }
        Some(base + index * PAGE)
    }
}

impl Section {
    /// Commits the pages from `index` on that a view at `base` shows, unless
    /// all of them are ([`lean`]): committed for one view is for all.
    fn commit_shown(&self, index: usize, base: usize, len: usize) -> bool {
        use std::sync::atomic::Ordering;
        let pages = index..(index + len / PAGE).min(self.pages);
        let bit = |p: usize| (&self.committed[p / 64], 1 << (p % 64));
        let done = || {
            pages.clone().all(|p| {
                let (word, bit) = bit(p);
                word.load(Ordering::Acquire) & bit != 0
            })
        };
        if lean() && done() {
            return true;
        }
        if !counted(Call::Commit, || commit(base, len)) {
            return false;
        }
        for p in pages {
            let (word, bit) = bit(p);
            word.fetch_or(bit, Ordering::AcqRel);
        }
        true
    }
}

// SAFETY: a section handle may be used from any thread.
unsafe impl Send for Section {}
// SAFETY: as above.
unsafe impl Sync for Section {}

impl Drop for Section {
    fn drop(&mut self) {
        use windows_sys::Win32::System::Memory::UnmapViewOfFile;
        if let Some(&base) = self.window.get()
            && base != 0
        {
            // SAFETY: our view; whoever writes through it holds the section.
            unsafe {
                UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS {
                    Value: base as *mut c_void,
                })
            };
        }
        victory_gpu::title_memory_section_gone(self.handle as usize);
        // SAFETY: our handle; views keep the section alive on their own.
        unsafe { CloseHandle(self.handle) };
    }
}

/// Where a page lives, or what a view starts with: a section and a page
/// index in it.
#[derive(Clone)]
struct Slice {
    section: Arc<Section>,
    index: usize,
}

#[derive(Default)]
struct Physical {
    /// Mapped views by address: their length and what they show.
    views: BTreeMap<usize, (usize, Slice)>,
    /// Placeholders that are some view's own, left by its unmapping: address
    /// and length. The title may have joined one with others since.
    holes: HashMap<usize, usize>,
}

impl Physical {
    /// What the page at `at` shows.
    fn slice_at(&self, at: usize) -> Option<Slice> {
        self.views
            .range(..=at)
            .next_back()
            .filter(|(base, (size, _))| at < *base + size)
            .map(|(base, (_, s))| Slice {
                index: s.index + (at - base) / PAGE,
                section: s.section.clone(),
            })
    }
}

/// The title's pages by number.
struct Pages {
    next_page: usize,
    pages: HashMap<usize, Slice>,
}

/// The first page number given out; 0 stays unused.
const FIRST_PAGE: usize = 0x10_0000;
/// Numbers from here on do not survive the title's 21-bit `number >> 4`
/// ([`FRAMES`]).
const PAGE_LIMIT: usize = 1 << 25;

victory_core::launch_var!("VICTORY_PAGE_RECYCLE", "0", "Freed page numbers given out again (1)");

impl Pages {
    /// The first of `n` numbers, [`FRAMES`] apart, for new pages: after the
    /// last given while they fit the title's 21 bits (as before), then the
    /// lowest run of `n` freed ones. `None` if there is no such run.
    fn take(&mut self, n: usize) -> Option<usize> {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let on = *ON.get_or_init(|| std::env::var("VICTORY_PAGE_RECYCLE").is_ok_and(|v| v == "1"));
        self.take_with(n, on)
    }

    /// [`Self::take`] with the switch given: off, numbers only grow.
    fn take_with(&mut self, n: usize, recycle: bool) -> Option<usize> {
        if !recycle {
            let first = self.next_page;
            self.next_page += n * FRAMES;
            return Some(first);
        }
        let len = n.checked_mul(FRAMES)?;
        let end = self.next_page.checked_add(len);
        if let Some(end) = end.filter(|&end| end <= PAGE_LIMIT) {
            let first = self.next_page;
            self.next_page = end;
            return Some(first);
        }
        static REUSING: std::sync::Once = std::sync::Once::new();
        REUSING.call_once(|| {
            tracing::info!("page numbers reach the title's 21 bits: freed ones given again");
        });
        let mut used: Vec<usize> = self.pages.keys().copied().collect();
        used.sort_unstable();
        free_run(used, len)
    }
}

/// The lowest `start` from [`FIRST_PAGE`] where `len` (a multiple of
/// [`FRAMES`]) numbers up to [`PAGE_LIMIT`] are all outside `used`
/// (sorted).
fn free_run(used: impl IntoIterator<Item = usize>, len: usize) -> Option<usize> {
    let mut start = FIRST_PAGE;
    for at in used.into_iter().chain([PAGE_LIMIT]) {
        if at.checked_sub(start).is_some_and(|gap| gap >= len) {
            return Some(start);
        }
        start = start.max(at.checked_add(FRAMES)?);
    }
    None
}

/// Where the title sees its pages: [`Physical::views`] the other way.
/// Locked apart from them, and only for a moment ([`PAGES`]).
#[derive(Default)]
struct Shown {
    /// The addresses that show a page, by the page's section and index.
    /// Views of more than [`SHORT`] pages are in `long`.
    pages: HashMap<(usize, usize), Vec<usize>>,
    /// Address, bytes, section, first page.
    long: Vec<(usize, usize, usize, usize)>,
}

/// Pages of a view noted page by page in [`Shown::pages`].
const SHORT: usize = 64;

/// Taken after [`PHYSICAL`] where both are.
static SHOWN: LazyLock<RwLock<Shown>> = LazyLock::new(Default::default);

fn shown_mut() -> RwLockWriteGuard<'static, Shown> {
    SHOWN.write().unwrap_or_else(|e| e.into_inner())
}

impl Shown {
    fn note(&mut self, base: usize, len: usize, slice: &Slice) {
        let section = Arc::as_ptr(&slice.section) as usize;
        if len / PAGE > SHORT {
            self.long.push((base, len, section, slice.index));
            return;
        }
        for k in 0..len / PAGE {
            self.pages.entry((section, slice.index + k)).or_default().push(base + k * PAGE);
        }
    }

    fn forget(&mut self, base: usize, len: usize, slice: &Slice) {
        if len / PAGE > SHORT {
            self.long.retain(|view| view.0 != base);
            return;
        }
        let section = Arc::as_ptr(&slice.section) as usize;
        for k in 0..len / PAGE {
            let key = (section, slice.index + k);
            if let Some(at) = self.pages.get_mut(&key) {
                at.retain(|&at| at != base + k * PAGE);
                if at.is_empty() {
                    self.pages.remove(&key);
                }
            }
        }
    }

    /// Where the title sees the page at `slice`: addresses and bytes.
    fn at(&self, slice: &Slice) -> Vec<(usize, usize)> {
        let section = Arc::as_ptr(&slice.section) as usize;
        let mut out: Vec<(usize, usize)> =
            self.pages.get(&(section, slice.index)).into_iter().flatten().map(|&at| (at, PAGE)).collect();
        for &(base, len, of, index) in &self.long {
            if of == section && (index..index + len / PAGE).contains(&slice.index) {
                out.push((base + (slice.index - index) * PAGE, PAGE));
            }
        }
        out
    }
}

/// See [`pages_written`].
pub(crate) fn stream_notice() -> bool {
    static ON: LazyLock<bool> =
        LazyLock::new(|| std::env::var_os("VICTORY_STREAM_NOTICE").is_none_or(|v| v != "0"));
    *ON
}

/// The views, changed by the title's mapping calls; held for as long as
/// those take (the host maps, commits and unmaps under it).
static PHYSICAL: LazyLock<Mutex<Physical>> = LazyLock::new(Default::default);

/// Threads waiting for [`PHYSICAL`] now (counted only: a batch of
/// page-mapping copies with `map_decouple` on lets them go first between
/// its ranges, [`let_the_waiters_in`]).
static PHYSICAL_WAITERS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

#[track_caller]
fn physical() -> Noted<MutexGuard<'static, Physical>> {
    use victory_gpu::holders::{Lock, holding, waiting};
    let site = std::panic::Location::caller();
    // `title_raise`: a title thread below normal waits for and holds the
    // views' lock at above normal.
    let raised = victory_gpu::title_raise();
    let waiter = waiting(Lock::Views, true, site);
    PHYSICAL_WAITERS.fetch_add(1, Ordering::SeqCst);
    let g = PHYSICAL.lock().unwrap_or_else(|e| e.into_inner());
    PHYSICAL_WAITERS.fetch_sub(1, Ordering::SeqCst);
    drop(waiter);
    Noted { g, _holder: holding(Lock::Views, true, site), _raised: raised }
}

/// A lock guard and, with `VICTORY_FREEZE_HOLDER=1`, this thread noted as
/// its holder (`victory_gpu::holders`); the guard is let go first. With
/// `title_raise` on, a title thread below normal runs at above normal while
/// it holds it (put back last, after the lock is let go).
struct Noted<G> {
    g: G,
    _holder: victory_gpu::holders::Token,
    _raised: victory_gpu::TitleRaise,
}

impl<G: std::ops::Deref> std::ops::Deref for Noted<G> {
    type Target = G::Target;
    fn deref(&self) -> &G::Target {
        &self.g
    }
}

impl<G: std::ops::DerefMut> std::ops::DerefMut for Noted<G> {
    fn deref_mut(&mut self) -> &mut G::Target {
        &mut self.g
    }
}

/// The title's pages. Apart from the views: DirectStorage looks pages up at
/// every request, from 24 workers, and used to wait there for the title's
/// mapping calls (12,000 waits of 1 to 170 ms in a load of 90 s). Written
/// only where the title allocates or frees pages. Taken after [`PHYSICAL`]
/// where both are.
static PAGES: LazyLock<RwLock<Pages>> = LazyLock::new(|| {
    RwLock::new(Pages {
        // Page numbers are opaque to titles.
        next_page: FIRST_PAGE,
        pages: HashMap::new(),
    })
});

#[track_caller]
fn page_table() -> Noted<RwLockReadGuard<'static, Pages>> {
    use victory_gpu::holders::{Lock, holding, waiting};
    let site = std::panic::Location::caller();
    let raised = victory_gpu::title_raise();
    let waiter = waiting(Lock::Pages, false, site);
    let g = PAGES.read().unwrap_or_else(|e| e.into_inner());
    drop(waiter);
    Noted { g, _holder: holding(Lock::Pages, false, site), _raised: raised }
}

#[track_caller]
fn page_table_mut() -> Noted<RwLockWriteGuard<'static, Pages>> {
    use victory_gpu::holders::{Lock, holding, waiting};
    let site = std::panic::Location::caller();
    let raised = victory_gpu::title_raise();
    let waiter = waiting(Lock::Pages, true, site);
    let g = PAGES.write().unwrap_or_else(|e| e.into_inner());
    drop(waiter);
    Noted { g, _holder: holding(Lock::Pages, true, site), _raised: raised }
}

/// `count` is in and out (pages wanted, pages given); all or nothing here.
pub extern "system" fn XMemAllocatePhysicalPages(
    flags: u64,
    count: *mut usize,
    pages: *mut usize,
) -> BOOL {
    if count.is_null() || pages.is_null() {
        return 0;
    }
    // SAFETY: checked non-null.
    let n = unsafe { *count };
    let Some(size) = n.checked_mul(PAGE).filter(|&s| s > 0) else {
        return 0;
    };
    // A pagefile-backed section of `size` bytes, its pages committed when
    // first mapped or written (`commit`): the title asks for 6.1
    // GiB at once, which a busy host often cannot commit (error 1450).
    // SAFETY: plain section creation.
    let handle = unsafe {
        CreateFileMappingW(
            INVALID_HANDLE_VALUE,
            std::ptr::null(),
            // Under Wine a committed section is a sparse file, free until
            // touched, and committing a reserved one page by page costs a
            // wineserver request each that scans every range committed so
            // far: commit it whole there.
            PAGE_READWRITE | if on_wine() { SEC_COMMIT } else { SEC_RESERVE },
            (size as u64 >> 32) as u32,
            size as u32,
            std::ptr::null(),
        )
    };
    if handle.is_null() {
        let error = std::io::Error::last_os_error();
        tracing::warn!(n, %error, "XMemAllocatePhysicalPages failed");
        // SAFETY: checked non-null.
        unsafe { count.write(0) };
        return 0;
    }
    tracing::debug!(
        n,
        flags = format_args!("{flags:#x}"),
        "XMemAllocatePhysicalPages"
    );
    // For the GPU side's in-place census: only a committed section can be
    // opened as a host heap.
    victory_gpu::title_memory_section(handle as usize, size as u64, on_wine());
    let section = Arc::new(Section {
        handle,
        pages: n,
        flags,
        window: std::sync::OnceLock::new(),
        committed: (0..n.div_ceil(64)).map(|_| std::sync::atomic::AtomicU64::new(0)).collect(),
    });
    let mut table = page_table_mut();
    let Some(first) = table.take(n) else {
        drop(table);
        // The title keeps 21 bits of a number (`FRAMES`).
        tracing::warn!(n, "XMemAllocatePhysicalPages: out of page numbers");
        // SAFETY: checked non-null. The section goes with `section`.
        unsafe { count.write(0) };
        return 0;
    };
    for index in 0..n {
        let slice = Slice {
            section: section.clone(),
            index,
        };
        table.pages.insert(first + index * FRAMES, slice);
    }
    // Title memory is touched without our locks: a fault there may wait for
    // a mapping call, which takes them.
    drop(table);
    for index in 0..n {
        // SAFETY: the title passes room for `n` page numbers.
        unsafe { pages.add(index).write(first + index * FRAMES) };
    }
    1
}

/// The allocation classes (ALLOCATTR): physical pages of `flags` mapped at
/// `[at, at + len)`, with the protection bits of the view they went into.
fn note_physical(at: usize, len: usize, flags: u64) {
    use victory_gpu::allocclass::{self, Attrs};
    if !allocclass::on() {
        return;
    }
    let mut attrs = Attrs::of_alloc(allocclass::PHYSICAL, flags);
    if let Some(view) = allocclass::class_at(at) {
        (attrs.wc, attrs.nocache, attrs.gpu) = (view.wc, view.nocache, view.gpu);
    }
    allocclass::note(at, len, attrs);
}

/// Page numbers count 4 KiB frames, so a 64 KiB page's is a multiple of
/// 16: the title keeps them as 21-bit `number >> 4` and rebuilds
/// them with `<< 4` (128 GiB of pages at most).
const FRAMES: usize = PAGE >> 12;

/// Pages still mapped stay readable through their views until unmapped.
pub extern "system" fn XMemFreePhysicalPages(n: usize, pages: *const usize) -> BOOL {
    if pages.is_null() {
        return 0;
    }
    // SAFETY: the title passes `n` page numbers.
    let numbers = unsafe { std::slice::from_raw_parts(pages, n) }.to_vec();
    let mut table = page_table_mut();
    // Dropped without the lock: the last page of a section unmaps its window.
    let gone: Vec<Slice> = numbers.iter().filter_map(|number| table.pages.remove(number)).collect();
    drop(table);
    drop(gone);
    1
}

/// A view of our own on consecutive slices of one section, committed and
/// writable, unmapped when dropped.
struct View {
    at: MEMORY_MAPPED_VIEW_ADDRESS,
    len: usize,
}

impl View {
    /// Maps `n` slices from `slice` on.
    fn map(slice: &Slice, n: usize) -> Option<View> {
        use windows_sys::Win32::System::Memory::{FILE_MAP_WRITE, MapViewOfFile};
        let (offset, len) = ((slice.index * PAGE) as u64, n * PAGE);
        // SAFETY: slices of a section we own; the view is ours until dropped.
        let at = unsafe {
            MapViewOfFile(
                slice.section.handle,
                FILE_MAP_WRITE,
                (offset >> 32) as u32,
                offset as u32,
                len,
            )
        };
        if at.Value.is_null() {
            tracing::warn!(error = %std::io::Error::last_os_error(), n, "physical pages not mapped for a write");
            return None;
        }
        let view = View { at, len };
        if !commit(at.Value as usize, len) {
            tracing::warn!(error = %std::io::Error::last_os_error(), n, "physical pages not committed for a write");
            return None;
        }
        Some(view)
    }

    fn bytes(&mut self) -> &mut [u8] {
        // SAFETY: the view holds `len` committed read-write bytes, ours
        // alone while `self` lives (other views of the slices only alias
        // them, as the console's do).
        unsafe { std::slice::from_raw_parts_mut(self.at.Value.cast(), self.len) }
    }
}

impl Drop for View {
    fn drop(&mut self) {
        use windows_sys::Win32::System::Memory::UnmapViewOfFile;
        // SAFETY: our view.
        unsafe { UnmapViewOfFile(self.at) };
    }
}

/// The pages behind bytes `[offset, offset + len)` of `pages` (64 KiB
/// each), as runs of consecutive slices of one section: each run's first
/// slice and its length in pages. One look at the page table. `None`
/// if a page is unknown or `pages` ends early.
fn runs(pages: &[usize], offset: usize, len: usize) -> Option<Vec<(Slice, usize)>> {
    let end = offset.checked_add(len)?;
    let pages = pages.get(offset / PAGE..end.div_ceil(PAGE))?;
    let table = page_table();
    let mut runs: Vec<(Slice, usize)> = Vec::new();
    for page in pages {
        let Some(slice) = table.pages.get(page) else {
            tracing::warn!(page, offset, len, "a physical page the title does not own (any more)");
            return None;
        };
        match runs.last_mut() {
            Some((first, n))
                if Arc::ptr_eq(&first.section, &slice.section)
                    && slice.index == first.index + *n =>
            {
                *n += 1;
            }
            _ => runs.push((slice.clone(), 1)),
        }
    }
    Some(runs)
}

/// Whether the title owns every page under bytes `[offset, offset + len)`.
pub(crate) fn pages_known(pages: &[usize], offset: usize, len: usize) -> bool {
    let table = page_table();
    pages
        .get(offset / PAGE..(offset + len).div_ceil(PAGE))
        .is_some_and(|pages| pages.iter().all(|page| table.pages.contains_key(page)))
}

/// Where the title sees the pages under bytes `[offset, offset + len)` now,
/// in order (for the streaming trace: whether that changed while a request
/// wrote them).
pub(crate) fn pages_shown(pages: &[usize], offset: usize, len: usize) -> Vec<(usize, usize)> {
    let numbers = pages.get(offset / PAGE..(offset + len).div_ceil(PAGE)).unwrap_or_default();
    let slices: Vec<Slice> = {
        let table = page_table();
        numbers.iter().filter_map(|n| table.pages.get(n)).cloned().collect()
    };
    let shown = SHOWN.read().unwrap_or_else(|e| e.into_inner());
    let mut at: Vec<(usize, usize)> = slices.iter().flat_map(|slice| shown.at(slice)).collect();
    at.sort_unstable();
    at
}

/// Copies `data` into physical pages, from `offset` bytes into the first,
/// whether or not they are mapped anywhere (DirectStorage destinations).
/// One view per run of consecutive pages, not one per page: each view
/// costs a map, a commit and an unmap (which flushes every core's TLB).
/// False if a page is unknown or the host fails.
pub(crate) fn write_physical(pages: &[usize], offset: usize, data: &[u8]) -> bool {
    let Some(runs) = runs(pages, offset, data.len()) else {
        return false;
    };
    let (mut within, mut done) = (offset % PAGE, 0);
    for (slice, n) in &runs {
        let k = (n * PAGE - within).min(data.len() - done);
        if let Some(at) = slice.section.window(slice.index, *n) {
            // SAFETY: committed bytes of the section's view, which `runs`
            // holds; the title's other uses of them race as on the console.
            unsafe { std::ptr::copy_nonoverlapping(data[done..].as_ptr(), (at + within) as *mut u8, k) };
        } else {
            let Some(mut view) = View::map(slice, *n) else {
                return false;
            };
            view.bytes()[within..within + k].copy_from_slice(&data[done..done + k]);
        }
        (within, done) = (0, done + k);
    }
    true
}

/// Bytes `[offset, offset + len)` of physical pages, writable in place
/// until dropped: DirectStorage decodes into it instead of a buffer it
/// would then copy.
pub(crate) struct PageWindow {
    view: Window,
    within: usize,
    len: usize,
}

enum Window {
    /// In the section's own view, which the section holds.
    Kept(usize, #[expect(dead_code, reason = "held for the view")] Arc<Section>),
    Own(View),
}

impl PageWindow {
    pub(crate) fn bytes(&mut self) -> &mut [u8] {
        let (within, len) = (self.within, self.len);
        match &mut self.view {
            // SAFETY: committed bytes of the section's view, ours alone as
            // far as the runtime goes (other views alias them, as the
            // console's do).
            Window::Kept(at, _) => unsafe { std::slice::from_raw_parts_mut((*at + within) as *mut u8, len) },
            Window::Own(view) => &mut view.bytes()[within..within + len],
        }
    }
}

/// A window on bytes `[offset, offset + len)` of `pages` when they are
/// consecutive pages of one allocation (how titles usually hand them out);
/// `None` otherwise (pages of several allocations, out of order, or
/// unknown, or a host failure), which `write_physical` then handles or
/// reports.
pub(crate) fn page_window(pages: &[usize], offset: usize, len: usize) -> Option<PageWindow> {
    let runs = runs(pages, offset, len)?;
    let [(slice, n)] = runs.as_slice() else {
        return None;
    };
    let view = match slice.section.window(slice.index, *n) {
        Some(at) => Window::Kept(at, slice.section.clone()),
        None => Window::Own(View::map(slice, *n)?),
    };
    Some(PageWindow {
        view,
        within: offset % PAGE,
        len,
    })
}

/// The title addresses that show bytes `[offset, offset + len)` of `pages`
/// now, byte for byte, as runs (address, bytes) in address order: a write
/// to the pages through a view of our own ([`page_window`],
/// [`write_physical`]) lands there too, and nothing that watches those
/// addresses sees it. Empty if no view shows them. Byte for byte, not by
/// whole pages: the title packs several small textures into one page and
/// fills each with a request of its own.
pub(crate) fn shown_at(pages: &[usize], offset: usize, len: usize) -> Vec<(usize, usize)> {
    let Some(end) = offset.checked_add(len) else {
        return Vec::new();
    };
    let first = offset / PAGE;
    let Some(touched) = pages.get(first..end.div_ceil(PAGE)) else {
        return Vec::new();
    };
    let slices: Vec<Option<Slice>> = {
        let table = page_table();
        touched.iter().map(|page| table.pages.get(page).cloned()).collect()
    };
    let mut pieces: Vec<(usize, usize)> = Vec::new();
    {
        let shown = SHOWN.read().unwrap_or_else(|e| e.into_inner());
        for (i, slice) in slices.iter().enumerate() {
            let Some(slice) = slice else { continue };
            // The bytes of this page that the write covers.
            let lo = if i == 0 { offset % PAGE } else { 0 };
            let hi = (end - (first + i) * PAGE).min(PAGE);
            pieces.extend(shown.at(slice).into_iter().map(|(at, _)| (at + lo, hi - lo)));
        }
    }
    pieces.sort_unstable();
    let mut runs: Vec<(usize, usize)> = Vec::new();
    for (at, bytes) in pieces {
        match runs.last_mut() {
            Some((start, n)) if *start + *n == at => *n += bytes,
            _ => runs.push((at, bytes)),
        }
    }
    runs
}

/// DirectStorage has put bytes `[offset, offset + len)` of `pages` into
/// memory, through a view of our own: the GPU side is told where the title
/// sees them, so that what it copied there before they arrived (a texture
/// uploaded when its view was written holds whatever the pages held then)
/// is copied again. Call when the bytes are there.
/// `VICTORY_STREAM_NOTICE=0`: not told; what is then done is
/// `VICTORY_PAGE_WRITES`' to say (`victory_gpu::title_memory_written`).
pub(crate) fn pages_written(pages: &[usize], offset: usize, len: usize) {
    if len == 0 {
        return;
    }
    for (at, bytes) in shown_at(pages, offset, len) {
        if stream_notice() {
            victory_gpu::kernel_will_write(at, bytes);
        } else {
            victory_gpu::title_memory_written(at, bytes, true);
        }
        // `stream_first`: the textures there go first (off: nothing).
        victory_gpu::stream_written(at, bytes);
    }
}

/// What the title's mapping calls cost since the last asking, for the
/// streaming log, counted only while that log is on: calls, pages,
/// milliseconds in all, the longest one's and waiting for the lock; the same
/// of the GPU's page-mapping copies ([`map_alias`]; calls and milliseconds);
/// and by system call (unmap, split, map, commit) how many and their
/// milliseconds.
static MAPPING: [std::sync::atomic::AtomicU64; 15] = [const { std::sync::atomic::AtomicU64::new(0) }; 15];

pub(crate) fn map_costs() -> Option<String> {
    let n: [u64; 15] = std::array::from_fn(|i| MAPPING[i].swap(0, Ordering::Relaxed));
    let time = |i: usize| matches!(i, 2 | 3 | 4 | 6 | 8 | 10 | 12 | 14);
    (n[0] + n[5] > 0).then(|| {
        let all: Vec<String> = n
            .iter()
            .enumerate()
            .map(|(i, &n)| if time(i) { n / 1_000_000 } else { n })
            .map(|n| n.to_string())
            .collect();
        all.join("\t")
    })
}

/// The system calls that change a mapping, as [`MAPPING`] counts them.
#[derive(Clone, Copy)]
enum Call {
    Unmap = 7,
    Split = 9,
    Map = 11,
    Commit = 13,
}

/// Runs `f`, a system call, and counts it while the streaming log is on.
fn counted<T>(call: Call, f: impl FnOnce() -> T) -> T {
    if !super::dstorage::stream_log::on() {
        return f();
    }
    let started = std::time::Instant::now();
    let done = f();
    MAPPING[call as usize].fetch_add(1, Ordering::Relaxed);
    MAPPING[call as usize + 1].fetch_add(started.elapsed().as_nanos() as u64, Ordering::Relaxed);
    done
}

/// Counts a mapping call when dropped.
struct Costed {
    started: std::time::Instant,
    /// `None`: a copy of mappings.
    pages: Option<usize>,
    waited: u64,
}

impl Costed {
    fn begin(pages: Option<usize>) -> Option<Costed> {
        super::dstorage::stream_log::on().then(|| Costed { started: std::time::Instant::now(), pages, waited: 0 })
    }
}

impl Drop for Costed {
    fn drop(&mut self) {
        let ns = self.started.elapsed().as_nanos() as u64;
        let Some(pages) = self.pages else {
            MAPPING[5].fetch_add(1, Ordering::Relaxed);
            MAPPING[6].fetch_add(ns, Ordering::Relaxed);
            return;
        };
        for (i, n) in [1, pages as u64, ns].into_iter().enumerate() {
            MAPPING[i].fetch_add(n, Ordering::Relaxed);
        }
        MAPPING[3].fetch_max(ns, Ordering::Relaxed);
        MAPPING[4].fetch_add(self.waited, Ordering::Relaxed);
    }
}

/// Whether a mapping change asks the host only for what it needs: no split
/// of a placeholder that is already the view's own, no commit of section
/// pages that are committed (`VICTORY_MAP_LEAN=0`: both every time, as
/// before).
///
/// All of the title's streaming goes through one thread, which maps the
/// pages of a batch and then submits it. Each call waits for the process's
/// one address-space lock, behind the guards' and the driver's: 200 to 400
/// us a page in the world against 10 in a menu, 2 to 4 s of every 5 s of
/// that thread (runs stream-1 and -2; all six stacks taken of it in the
/// opening were in these calls), so that models came as fast as their pages
/// could be mapped. A page took up to four calls (unmap, split, map,
/// commit), twice: the title maps a page into its pool and then has the GPU
/// map it into its tiled heap.
fn lean() -> bool {
    static ON: LazyLock<bool> = LazyLock::new(|| std::env::var_os("VICTORY_MAP_LEAN").is_none_or(|v| v != "0"));
    *ON
}

/// The title's streaming thread runs below normal priority, as do sixteen
/// workers of ours when pipelines are made; on the console nothing else
/// wants its core. Called where that thread maps and submits: lifts a
/// thread that is below normal to above it (`VICTORY_STREAM_PRIORITY=0`:
/// left as the title set it).
pub(crate) fn lift_thread() {
    use windows_sys::Win32::System::Threading::{
        GetCurrentThread, GetThreadPriority, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL,
    };
    static ON: LazyLock<bool> =
        LazyLock::new(|| std::env::var_os("VICTORY_STREAM_PRIORITY").is_none_or(|v| v != "0"));
    if !*ON {
        return;
    }
    // SAFETY: plain calls on this thread.
    unsafe {
        let thread = GetCurrentThread();
        if matches!(GetThreadPriority(thread), -2..0) {
            SetThreadPriority(thread, THREAD_PRIORITY_ABOVE_NORMAL);
        }
    }
}

/// With `map_decouple` on (`victory_gpu::map_decouple`): a mapping call's
/// wait for [`PHYSICAL`] and its hold of it, told when dropped (declared
/// before the lock, so dropped after it), with the line said at most once
/// a second. Off: `None`, nothing timed.
struct Decoupled {
    asked: std::time::Instant,
    took: Option<std::time::Instant>,
}

impl Decoupled {
    fn begin() -> Option<Decoupled> {
        (victory_gpu::map_decouple() != 0).then(|| Decoupled { asked: std::time::Instant::now(), took: None })
    }

    fn took(this: &mut Option<Decoupled>) {
        if let Some(d) = this {
            d.took = Some(std::time::Instant::now());
        }
    }
}

impl Drop for Decoupled {
    fn drop(&mut self) {
        if let Some(took) = self.took {
            let waited = (took - self.asked).as_nanos() as u64;
            victory_gpu::map_decouple_noted(waited, took.elapsed().as_nanos() as u64);
        }
        victory_gpu::map_decouple_say();
    }
}

#[cfg(test)]
thread_local! {
    /// Tests: each range of a page-mapping copy sleeps this long (ms) with
    /// the views' lock held, as a slow host unmap would.
    static RANGE_SLEEP: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// A partial unmap removes whole old views, so the stripes (`VICTORY_MAPPING_STRIPES`)
/// a change takes are those of the ranges and of the views their ends cut.
/// The caller holds the view table.
fn changing_ranges(views: &Physical, ranges: impl IntoIterator<Item = (usize, usize)>) -> victory_gpu::MappingRanges {
    let mut out = victory_gpu::MappingRanges::default();
    for (at, len) in ranges {
        if len == 0 {
            continue;
        }
        out.add(at, len);
        for endpoint in [at, at.saturating_add(len - 1)] {
            if let Some((&base, (size, _))) = views.views.range(..=endpoint).next_back()
                && endpoint - base < *size
            {
                out.add(base, *size);
            }
        }
    }
    out
}

/// Maps `n` pages at `address`, in place of what is mapped there; null
/// `pages` unmaps. Returns `address`, or null if a page or the host fails.
pub extern "system" fn XMemMapPhysicalPages(
    address: *mut c_void,
    n: usize,
    pages: *const usize,
) -> *mut c_void {
    let base = address as usize;
    // Read before any lock is taken: a fault in title memory may wait for
    // the mapping call that holds them.
    // SAFETY: the title passes `n` page numbers, or null.
    let pages = (!pages.is_null()).then(|| unsafe { std::slice::from_raw_parts(pages, n) }.to_vec());
    let mut costed = Costed::begin(Some(n));
    let _called = victory_gpu::timeline::span("the title's XMemMapPhysicalPages");
    let _busy = Busy::begin();
    // `map_decouple=2`: its notices' takes of the guards' lock go first.
    let _urgent = victory_gpu::urgent_guards();
    let mut decoupled = Decoupled::begin();
    let mut physical = physical();
    Decoupled::took(&mut decoupled);
    if let Some(costed) = &mut costed {
        costed.waited = costed.started.elapsed().as_nanos() as u64;
    }
    // `map_first`: the pages that show what is asked already stay.
    if victory_gpu::map_first()
        && let Some(pages) = &pages
        && let Some(done) = map_kept(&mut physical, base, pages)
    {
        return if done { address } else { std::ptr::null_mut() };
    }
    // Until the pages are mapped again: `unmap` takes whole views away and
    // maps what stays of them again, and a mapped view is a reservation
    // until it is committed. A read of title memory in place must not fall
    // into that gap (`victory_gpu::title_memory_remapping`).
    let _changing = victory_gpu::title_memory_remapping_in(|| changing_ranges(&physical, [(base, n.saturating_mul(PAGE))]));
    unmap(&mut physical, base, n * PAGE);
    victory_gpu::allocclass::forget_within(base, n * PAGE);
    let Some(pages) = pages else {
        return address;
    };
    let slices: Vec<Option<Slice>> = {
        let table = page_table();
        pages.iter().map(|page| table.pages.get(page).cloned()).collect()
    };
    let mut i = 0;
    while i < n {
        let Some(first) = slices[i].clone() else {
            tracing::warn!(page = pages[i], "XMemMapPhysicalPages: unknown page");
            return std::ptr::null_mut();
        };
        // One view per run of consecutive slices of one section.
        let run = 1 + slices[i + 1..]
            .iter()
            .zip(1..)
            .take_while(|&(slice, k)| {
                slice.as_ref().is_some_and(|s| {
                    Arc::ptr_eq(&s.section, &first.section) && s.index == first.index + k
                })
            })
            .count();
        note_physical(base + i * PAGE, run * PAGE, first.section.flags);
        if !map(&mut physical, base + i * PAGE, run * PAGE, first) {
            return std::ptr::null_mut();
        }
        i += run;
    }
    address
}

/// Whether the page at `at` shows `slice` now.
fn shows(physical: &Physical, at: usize, slice: &Slice) -> bool {
    physical.slice_at(at).is_some_and(|s| Arc::ptr_eq(&s.section, &slice.section) && s.index == slice.index)
}

/// `map_first` (`victory_gpu::map_first`) in [`XMemMapPhysicalPages`] of
/// `pages` at `base`, with [`PHYSICAL`] held: the pages at the ends of the
/// call that show the page asked for already are left as they are; from
/// the first page that changes to the last one, all is as before (unmapped,
/// then mapped by runs). A call all of whose pages show what is asked
/// changes nothing and does not take the mapping lock, so it waits for no
/// reader. The console's map over mapped pages replaces them:
/// a page replaced by itself holds what it held, and so does it here.
/// `None`: the old path does the call (a page unknown, or none to keep);
/// else whether the host did it.
fn map_kept(physical: &mut Physical, base: usize, pages: &[usize]) -> Option<bool> {
    use victory_gpu::stream_trace::fix;
    let n = pages.len();
    if n == 0 {
        return None;
    }
    let slices: Vec<Slice> = {
        let table = page_table();
        pages.iter().map(|page| table.pages.get(page).cloned()).collect::<Option<Vec<Slice>>>()?
    };
    let (first, last) = {
        let changed = |i: &usize| !shows(physical, base + i * PAGE, &slices[*i]);
        let Some(first) = (0..n).find(changed) else {
            fix::add(fix::CALLS_KEPT, 1);
            fix::add(fix::PAGES_KEPT, n as u64);
            return Some(true);
        };
        (first, (first..n).rev().find(changed).unwrap_or(first))
    };
    let kept = n - (last + 1 - first);
    if kept == 0 {
        return None;
    }
    fix::add(fix::PAGES_KEPT, kept as u64);
    let (at, len) = (base + first * PAGE, (last + 1 - first) * PAGE);
    // As in the old path, for the pages that change.
    let _changing = victory_gpu::title_memory_remapping_in(|| changing_ranges(physical, [(at, len)]));
    unmap(physical, at, len);
    victory_gpu::allocclass::forget_within(at, len);
    let slices = &slices[first..=last];
    let mut i = 0;
    while i < slices.len() {
        let first = &slices[i];
        // One view per run of consecutive slices of one section.
        let run = 1 + slices[i + 1..]
            .iter()
            .zip(1..)
            .take_while(|&(s, k)| Arc::ptr_eq(&s.section, &first.section) && s.index == first.index + k)
            .count();
        note_physical(at + i * PAGE, run * PAGE, first.section.flags);
        if !map(physical, at + i * PAGE, run * PAGE, first.clone()) {
            return Some(false);
        }
        i += run;
    }
    Some(true)
}

/// One page at each address; null `pages`, or a page number 0, unmaps
/// (the title passes 0 for addresses to clear).
pub extern "system" fn XMemMapPhysicalPagesScatter(
    addresses: *const *mut c_void,
    n: usize,
    pages: *const usize,
) -> BOOL {
    if addresses.is_null() {
        return 0;
    }
    lift_thread();
    if side_by_side() > 1 && n > 1 {
        // Read before any lock is taken, as in `XMemMapPhysicalPages`.
        let wanted: Vec<(usize, usize)> = (0..n)
            // SAFETY: the title passes `n` addresses and, unless null, `n` pages.
            .map(|i| unsafe { (*addresses.add(i) as usize, if pages.is_null() { 0 } else { *pages.add(i) }) })
            .collect();
        if wanted.iter().all(|w| w.0 % PAGE == 0) {
            return scatter(&wanted).into();
        }
    }
    for i in 0..n {
        // SAFETY: the title passes `n` addresses and, unless null, `n` pages.
        let (address, page) = unsafe {
            (
                *addresses.add(i),
                if pages.is_null() || *pages.add(i) == 0 {
                    std::ptr::null()
                } else {
                    pages.add(i)
                },
            )
        };
        if XMemMapPhysicalPages(address, 1, page).is_null() {
            return 0;
        }
    }
    1
}

/// Whether `CopyPageMappingsBatchX` coalesces contiguous source/destination
/// section slices into one view and reuses exact-match views (`=0`: per-page).
fn page_map_coalesce() -> bool {
    static ON: LazyLock<bool> =
        LazyLock::new(|| std::env::var_os("VICTORY_PAGE_MAP_COALESCE").is_none_or(|v| v != "0"));
    *ON
}

fn view_matches(physical: &Physical, at: usize, len: usize, slice: &Slice) -> bool {
    physical.views.get(&at).is_some_and(|(size, cur)| {
        *size == len && Arc::ptr_eq(&cur.section, &slice.section) && cur.index == slice.index
    })
}

fn map_alias_coalesced(physical: &mut Physical, to: usize, from: usize, len: usize) -> bool {
    #[cfg(test)]
    std::thread::sleep(std::time::Duration::from_millis(RANGE_SLEEP.get()));
    let aligned_len = len - len % PAGE;
    if aligned_len == 0 {
        return true;
    }
    if from == 0 {
        if physical
            .views
            .range(..=to)
            .next_back()
            .is_some_and(|(base, (size, _))| *base + size > to)
            || physical.views.range(to..to + aligned_len).next().is_some()
        {
            unmap(physical, to, aligned_len);
        }
        return true;
    }
    let pages = aligned_len / PAGE;
    let mut slices: Vec<Slice> = Vec::with_capacity(pages);
    for k in 0..pages {
        let Some(slice) = physical.slice_at(from + k * PAGE) else {
            return false;
        };
        slices.push(slice);
    }
    let mut i = 0;
    while i < pages {
        let first = &slices[i];
        let run = 1 + slices[i + 1..]
            .iter()
            .zip(1..)
            .take_while(|&(s, k)| Arc::ptr_eq(&s.section, &first.section) && s.index == first.index + k)
            .count();
        let run_to = to + i * PAGE;
        let run_len = run * PAGE;
        if !view_matches(physical, run_to, run_len, first) {
            unmap(physical, run_to, run_len);
            if !map(physical, run_to, run_len, first.clone()) {
                return false;
            }
        }
        i += run;
    }
    true
}

/// Between two ranges of a batch of page-mapping copies (`map_decouple`):
/// a thread waiting for [`PHYSICAL`] (the title's mapping call) gets it
/// before the next range is begun, rather than the batch taking it again
/// at once (a lock let go and taken again by the same thread is seldom
/// given to the one asleep on it). At most 5 ms.
fn let_the_waiters_in() {
    let began = std::time::Instant::now();
    while PHYSICAL_WAITERS.load(Ordering::SeqCst) != 0 && began.elapsed() < std::time::Duration::from_millis(5) {
        std::thread::yield_now();
    }
}

/// Maps the physical pages shown at `[from, from + len)` at `to` as well,
/// in place of what `to` shows; `from` 0 unmaps. The GPU's page-mapping
/// copies (`victory_gpu`, queue `CopyPageMappingsBatchX`):
/// the title maps pages into a pool view, then has the GPU map them into its tiled
/// heap. False if a source page is not mapped physical memory.
pub fn map_alias(to: u64, from: u64, len: u64) -> bool {
    let (to, from, len) = (to as usize, from as usize, len as usize);
    let _costed = Costed::begin(None);
    let _busy = Busy::begin();
    let _urgent = victory_gpu::urgent_guards();
    let mut decoupled = Decoupled::begin();
    let mut physical = physical();
    Decoupled::took(&mut decoupled);
    // As in `XMemMapPhysicalPages`: no read in place meets the gap.
    let _changing = victory_gpu::title_memory_remapping_in(|| changing_ranges(&physical, [(to, len)]));
    if page_map_coalesce() && to % PAGE == 0 && (from == 0 || from % PAGE == 0) {
        return map_alias_coalesced(&mut physical, to, from, len);
    }
    unmap(&mut physical, to, len);
    for k in (0..len).step_by(PAGE) {
        if from == 0 {
            break;
        }
        let at = from + k;
        let Some(slice) = physical.slice_at(at) else {
            return false;
        };
        if !map(&mut physical, to + k, PAGE, slice) {
            return false;
        }
    }
    true
}

/// [`map_alias`] of many ranges, in order.
pub fn map_aliases(ranges: &[(u64, u64, u64)]) -> bool {
    let _costed = Costed::begin(None);
    lift_thread();
    let _urgent = victory_gpu::urgent_guards();
    if page_map_coalesce()
        && ranges
            .iter()
            .all(|&(to, from, len)| to as usize % PAGE == 0 && (from == 0 || from as usize % PAGE == 0) && len as usize % PAGE == 0)
    {
        if victory_gpu::map_decouple() != 0 {
            // `map_decouple`: the views' lock and the stripes one range at
            // a time, in the batch's order, so that the title's own mapping
            // calls go between ranges instead of waiting for the whole
            // batch (one batch held the lock across 467 host unmaps, 1.74
            // s). On the console the GPU makes these changes on its own
            // timeline and the calling thread only queues them. A reader
            // in place still never meets a range's gap: each range holds
            // its stripes from before its unmap to after its map, as
            // `map_alias` does for each range.
            victory_gpu::map_decouple_batch(ranges.len());
            return ranges.iter().enumerate().all(|(i, &(to, from, len))| {
                let (to, from, len) = (to as usize, from as usize, len as usize);
                if i != 0 {
                    let_the_waiters_in();
                }
                let _busy = Busy::begin();
                let mut decoupled = Decoupled::begin();
                let mut physical = physical();
                Decoupled::took(&mut decoupled);
                let _changing = victory_gpu::title_memory_remapping_in(|| changing_ranges(&physical, [(to, len)]));
                map_alias_coalesced(&mut physical, to, from, len)
            });
        }
        let _busy = Busy::begin();
        let mut physical = physical();
        let _changing = victory_gpu::title_memory_remapping_in(|| {
            changing_ranges(&physical, ranges.iter().map(|&(to, _, len)| (to as usize, len as usize)))
        });
        return ranges
            .iter()
            .all(|&(to, from, len)| map_alias_coalesced(&mut physical, to as usize, from as usize, len as usize));
    }
    if side_by_side() <= 1 {
        return ranges.iter().all(|&(to, from, len)| map_alias(to, from, len));
    }
    // By the page: the address, and the one whose page it is to show.
    let pages: Vec<(usize, Option<usize>)> = ranges
        .iter()
        .flat_map(|&(to, from, len)| {
            (0..len as usize).step_by(PAGE).map(move |k| (to as usize + k, (from != 0).then_some(from as usize + k)))
        })
        .collect();
    if pages.iter().any(|p| p.0 % PAGE != 0 || p.1.is_some_and(|from| from % PAGE != 0)) {
        return ranges.iter().all(|&(to, from, len)| map_alias(to, from, len));
    }
    let mut ok = true;
    let mut at = 0;
    while at < pages.len() {
        let _busy = Busy::begin();
        let mut physical = physical();
        let mut ops: Vec<Op> = Vec::new();
        let mut touched = std::collections::HashSet::new();
        for &(to, from) in &pages[at..] {
            // A page the group changes already, or one it would be mapped
            // from: after it.
            if ops.len() == GROUP || touched.contains(&to) || from.is_some_and(|from| touched.contains(&from)) {
                break;
            }
            let slice = from.map(|from| physical.slice_at(from));
            ok &= !matches!(slice, Some(None));
            touched.insert(to);
            ops.push(Op::new(to, slice.flatten()));
            at += 1;
        }
        let _changing = victory_gpu::title_memory_remapping_in(|| changing_ranges(&physical, ops.iter().map(|o| (o.at, PAGE))));
        ok &= change(&mut physical, ops);
    }
    ok
}

/// Maps (page number not 0) or unmaps each address; false if a page is not
/// the title's or the host refuses one.
fn scatter(wanted: &[(usize, usize)]) -> bool {
    let mut ok = true;
    let mut at = 0;
    let _urgent = victory_gpu::urgent_guards();
    while at < wanted.len() {
        let _busy = Busy::begin();
        let mut costed = Costed::begin(None);
        let mut ops: Vec<Op> = Vec::new();
        let mut decoupled = Decoupled::begin();
        let mut physical = physical();
        Decoupled::took(&mut decoupled);
        if let Some(costed) = &mut costed {
            costed.waited = costed.started.elapsed().as_nanos() as u64;
        }
        {
            let table = page_table();
            let mut touched = std::collections::HashSet::new();
            for &(to, page) in &wanted[at..] {
                if ops.len() == GROUP || !touched.insert(to) {
                    break;
                }
                let slice = table.pages.get(&page).cloned();
                if page != 0 && slice.is_none() {
                    tracing::warn!(page, "XMemMapPhysicalPagesScatter: unknown page");
                    ok = false;
                }
                ops.push(Op::new(to, slice));
                at += 1;
            }
        }
        if let Some(costed) = &mut costed {
            costed.pages = Some(ops.len());
        }
        // `map_first`: an address that shows the page asked already stays
        // as it is ([`map_kept`]); a group with nothing left takes no lock.
        if victory_gpu::map_first() {
            use victory_gpu::stream_trace::fix;
            let asked = ops.len();
            ops.retain(|op| !op.slice.as_ref().is_some_and(|slice| shows(&physical, op.at, slice)));
            fix::add(fix::PAGES_KEPT, (asked - ops.len()) as u64);
            if ops.is_empty() {
                fix::add(fix::CALLS_KEPT, 1);
                continue;
            }
        }
        let _changing = victory_gpu::title_memory_remapping_in(|| changing_ranges(&physical, ops.iter().map(|o| (o.at, PAGE))));
        ok &= change(&mut physical, ops);
    }
    ok
}

/// Pages changed under the locks at once.
const GROUP: usize = 64;

victory_core::launch_var!("VICTORY_MAP_THREADS", "8", "Threads that map a group of pages side by side (1: the caller alone; auto)");

/// How many threads map a group of pages side by side (`VICTORY_MAP_THREADS`;
/// 8 unless set; 1: the caller alone, a page after the other; `auto`: 1 while
/// mapping takes little of the time, [`WIDE`] while the title streams as fast
/// as its pages are mapped, [`Busy`]).
///
/// shortcut: `auto` is not the default. The intro's diner was there in time
/// with it (one run, textures-d3), but in the dorm, where each call takes 0.3
/// ms of something that only one at a time gets (until a step of the mission,
/// after which it takes 0.01), 16 threads map no more pages than one, and the
/// groups hold the mapping lock: 260 ms a frame against 125 (textures-d4, -d2).
///
/// Mapping and unmapping a view wait for a lock that every protection change
/// of a view takes too, and our guards make 100,000 of those a second, from
/// many threads, in the world: 0.2 to 4 ms a page. One thread stands in that
/// queue once at a time. In a bench (60,000 views, five threads changing
/// protections) one thread mapped 1,500 pages a second, eight 30,000.
fn side_by_side() -> usize {
    // Diagnostics: 1 and 8 by turns.
    #[cfg(all(windows, feature = "diagnostics"))]
    if let Some(on) = victory_gpu::switched("VICTORY_MAP_THREADS") {
        return if on { 8 } else { 1 };
    }
    match asked_threads() {
        Some(n) => n,
        None if BUSY.2.load(Ordering::Relaxed) => WIDE,
        None => 1,
    }
}

/// Threads while the title streams fast: they stand in the host's queue side
/// by side, each for a millisecond or two a page in the world's first seconds.
const WIDE: usize = 16;

/// `VICTORY_MAP_THREADS` as a number; `None`: by how much there is to map.
fn asked_threads() -> Option<usize> {
    static ASKED: LazyLock<Option<usize>> = LazyLock::new(|| {
        match std::env::var("VICTORY_MAP_THREADS") {
            Ok(v) if v.trim() == "auto" => None,
            v => Some(v.ok().and_then(|v| v.trim().parse().ok()).unwrap_or(8).clamp(1, 32)),
        }
    });
    *ASKED
}

/// Of the window under way: when it began, the nanoseconds spent mapping in
/// it; and whether the last one was busy.
static BUSY: (Mutex<Option<std::time::Instant>>, AtomicU64, std::sync::atomic::AtomicBool) =
    (Mutex::new(None), AtomicU64::new(0), std::sync::atomic::AtomicBool::new(false));

/// Counts the time a mapping call of the title's takes, as long as it lives.
/// More than a quarter of a window, and the calls are what loading waits for
/// (one thread of the title's makes them); less than a twentieth, they are
/// not any more.
struct Busy(std::time::Instant);

impl Busy {
    fn begin() -> Busy {
        Busy(std::time::Instant::now())
    }
}

/// Whether mapping is busy after a window of `window` with `spent` in it.
fn busy_after(was: bool, spent: std::time::Duration, window: std::time::Duration) -> bool {
    spent * if was { 20 } else { 4 } > window
}

impl Drop for Busy {
    fn drop(&mut self) {
        const WINDOW: std::time::Duration = std::time::Duration::from_millis(250);
        let now = std::time::Instant::now();
        let all = BUSY.1.fetch_add((now - self.0).as_nanos() as u64, Ordering::Relaxed) + (now - self.0).as_nanos() as u64;
        let mut began = BUSY.0.lock().unwrap_or_else(|e| e.into_inner());
        let window = now - *began.get_or_insert(self.0);
        if window < WINDOW {
            return;
        }
        *began = Some(now);
        BUSY.1.store(0, Ordering::Relaxed);
        let was = BUSY.2.load(Ordering::Relaxed);
        let is = busy_after(was, std::time::Duration::from_nanos(all), window);
        if was != is {
            BUSY.2.store(is, Ordering::Relaxed);
            static SAID: AtomicU64 = AtomicU64::new(0);
            if asked_threads().is_none() && SAID.fetch_add(1, Ordering::Relaxed) < 200 {
                tracing::info!(
                    "title pages are mapped by {} (VICTORY_MAP_THREADS): {:.0} ms of the last {:.0} ms went into mapping calls",
                    if is { "several threads" } else { "the caller alone" },
                    all as f64 / 1e6,
                    window.as_secs_f64() * 1e3
                );
            }
        }
    }
}

/// A page of address space to unmap and, with a slice, map anew.
struct Op {
    at: usize,
    slice: Option<Slice>,
    /// A view of this page alone is there, to be unmapped.
    had: bool,
    /// The placeholder is the page's own (or will be, after the unmapping).
    own: bool,
}

impl Op {
    fn new(at: usize, slice: Option<Slice>) -> Op {
        Op { at, slice, had: false, own: false }
    }

    /// The system calls; whether the host did as asked.
    fn run(&self) -> bool {
        if self.had {
            // SAFETY: a view we mapped; it becomes a placeholder again.
            let gone = counted(Call::Unmap, || unsafe {
                UnmapViewOfFile2(
                    GetCurrentProcess(),
                    MEMORY_MAPPED_VIEW_ADDRESS { Value: self.at as *mut c_void },
                    MEM_PRESERVE_PLACEHOLDER,
                )
            });
            if gone == 0 {
                return false;
            }
        }
        let Some(slice) = &self.slice else {
            return true;
        };
        show(self.at, PAGE, slice, self.own)
    }
}

/// Does `ops`, each of another page, side by side: first what is noted of
/// the pages goes, then the system calls, then what is there now is noted.
/// With [`PHYSICAL`] and the change of mapping (`title_memory_remapping`)
/// held.
fn change(physical: &mut Physical, mut ops: Vec<Op>) -> bool {
    // `map_first`: the next ops of the pages after this one, in one larger
    // view with it, are cut out of it by the same unmap (which maps what
    // stays of the view again once, not once a page).
    let join = victory_gpu::map_first();
    let mut joined = 0;
    for i in 0..ops.len() {
        if joined > 0 {
            // Unmapped with an op before it.
            joined -= 1;
        } else {
            let at = ops[i].at;
            let there = physical
                .views
                .range(..=at)
                .next_back()
                .filter(|(base, view)| at < **base + view.0)
                .map(|(base, view)| (*base, view.0));
            match there {
                Some((base, PAGE)) if base == at => {
                    if let Some((size, slice)) = physical.views.remove(&at) {
                        shown_mut().forget(at, size, &slice);
                    }
                    victory_gpu::title_memory_unmapping(at, PAGE);
                    physical.holes.remove(&at);
                    (ops[i].had, ops[i].own) = (true, lean());
                }
                // Part of a larger view.
                Some((base, size)) => {
                    if join {
                        joined = joined_pages(&ops[i + 1..], at, base + size);
                    }
                    unmap(physical, at, (1 + joined) * PAGE);
                    if joined > 0 {
                        use victory_gpu::stream_trace::fix;
                        fix::add(fix::UNMAPS_JOINED, joined as u64);
                    }
                }
                None => {}
            }
        }
        let op = &mut ops[i];
        if op.had {
            continue;
        }
        op.own = physical.holes.remove(&op.at) == Some(PAGE) && lean();
        if op.slice.is_some() && !op.own {
            // Cut out of a larger placeholder here, not side by side: a
            // thread that maps a piece while others cut the same one can
            // fail.
            split(op.at, PAGE);
            op.own = true;
        }
    }
    let done = pool::all(ops);
    let mut ok = true;
    for (op, done) in done {
        match op.slice {
            Some(slice) if done => {
                // As in `map`.
                shown_mut().note(op.at, PAGE, &slice);
                victory_gpu::title_memory_remapped(op.at, PAGE);
                victory_gpu::title_memory_view(op.at, PAGE, slice.section.handle as usize, (slice.index * PAGE) as u64);
                physical.views.insert(op.at, (PAGE, slice));
            }
            None if op.had && done => {
                physical.holes.insert(op.at, PAGE);
            }
            _ => ok &= done,
        }
    }
    ok
}

/// Of `next` (the ops after one at `at` in a view that ends at `end`): how
/// many follow it page after page inside that view ([`change`]).
fn joined_pages(next: &[Op], at: usize, end: usize) -> usize {
    next.iter().zip(1..).take_while(|&(op, k)| op.at == at + k * PAGE && op.at < end).count()
}

/// The threads that do the system calls of [`change`].
mod pool {
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Condvar, Mutex, OnceLock};

    use super::{Op, side_by_side};

    struct Batch {
        ops: Vec<(Op, AtomicBool)>,
        next: AtomicUsize,
        /// Ops not done yet.
        left: AtomicUsize,
        over: (Mutex<bool>, Condvar),
    }

    impl Batch {
        /// Does ops until none is left to begin.
        fn work(&self) {
            loop {
                let i = self.next.fetch_add(1, Ordering::Relaxed);
                let Some((op, done)) = self.ops.get(i) else {
                    return;
                };
                done.store(op.run(), Ordering::Release);
                if self.left.fetch_sub(1, Ordering::AcqRel) == 1 {
                    *self.over.0.lock().unwrap_or_else(|e| e.into_inner()) = true;
                    self.over.1.notify_all();
                }
            }
        }
    }

    struct Pool {
        batches: Mutex<VecDeque<Arc<Batch>>>,
        more: Condvar,
    }

    fn pool() -> &'static Pool {
        static POOL: OnceLock<Pool> = OnceLock::new();
        static STARTED: std::sync::Once = std::sync::Once::new();
        let pool = POOL.get_or_init(|| Pool { batches: Mutex::default(), more: Condvar::new() });
        STARTED.call_once(|| {
            let started = (1..super::asked_threads().unwrap_or(super::WIDE).max(side_by_side()))
                .filter(|i| std::thread::Builder::new().name(format!("mapping {i}")).spawn(|| serve(pool)).is_ok())
                .count();
            tracing::info!(started, "threads that map pages side by side (VICTORY_MAP_THREADS=1: none)");
        });
        pool
    }

    fn serve(pool: &Pool) {
        use windows_sys::Win32::System::Threading::{
            GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL,
        };
        // SAFETY: a plain call on our own thread.
        unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL) };
        let mut batches = pool.batches.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            let Some(batch) = batches.front().cloned() else {
                batches = pool.more.wait(batches).unwrap_or_else(|e| e.into_inner());
                continue;
            };
            if batch.next.load(Ordering::Relaxed) >= batch.ops.len() {
                // All begun: nobody needs to see it any more.
                if batches.front().is_some_and(|b| Arc::ptr_eq(b, &batch)) {
                    batches.pop_front();
                }
                continue;
            }
            drop(batches);
            batch.work();
            batches = pool.batches.lock().unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Runs `ops`; each with whether the host did it.
    pub(super) fn all(ops: Vec<Op>) -> Vec<(Op, bool)> {
        // Waking the others takes longer than a few quick calls.
        if ops.len() < 3 {
            return ops
                .into_iter()
                .map(|op| {
                    let done = op.run();
                    (op, done)
                })
                .collect();
        }
        let n = ops.len();
        let batch = Arc::new(Batch {
            ops: ops.into_iter().map(|op| (op, AtomicBool::new(false))).collect(),
            next: AtomicUsize::new(0),
            left: AtomicUsize::new(n),
            over: Default::default(),
        });
        let pool = pool();
        pool.batches.lock().unwrap_or_else(|e| e.into_inner()).push_back(batch.clone());
        if n > side_by_side() {
            pool.more.notify_all();
        } else {
            (1..n).for_each(|_| pool.more.notify_one());
        }
        batch.work();
        let mut over = batch.over.0.lock().unwrap_or_else(|e| e.into_inner());
        while !*over {
            over = batch.over.1.wait(over).unwrap_or_else(|e| e.into_inner());
        }
        drop(over);
        // No worker changes it any more (one may still hold it for a moment).
        batch
            .ops
            .iter()
            .map(|(op, done)| {
                let op = Op { at: op.at, slice: op.slice.clone(), had: op.had, own: op.own };
                (op, done.load(Ordering::Acquire))
            })
            .collect()
    }
}

/// Maps `slice` and the slices after it over `[base, base + len)`, which
/// must lie in one placeholder.
fn map(physical: &mut Physical, base: usize, len: usize, slice: Slice) -> bool {
    let own = physical.holes.remove(&base) == Some(len) && lean();
    if !show(base, len, &slice, own) {
        return false;
    }
    // Noted before the GPU side is told: bytes DirectStorage put in earlier,
    // without notice at these addresses ([`pages_written`]), are there by
    // the time the copies of them go.
    shown_mut().note(base, len, &slice);
    // New contents, read-write: the GPU side's copies no longer guard it.
    victory_gpu::title_memory_remapped(base, len);
    // What the range shows now, for the GPU side's in-place census.
    victory_gpu::title_memory_view(base, len, slice.section.handle as usize, (slice.index * PAGE) as u64);
    physical.views.insert(base, (len, slice));
    true
}

/// Cuts `[base, base + len)` out of the placeholder it is in (which fails
/// harmlessly when the range is the whole placeholder).
fn split(base: usize, len: usize) {
    // SAFETY: acts only on a placeholder.
    counted(Call::Split, || unsafe {
        VirtualFree(
            base as *mut c_void,
            len,
            MEM_RELEASE | MEM_PRESERVE_PLACEHOLDER,
        )
    });
}

/// The system calls of [`map`]; `own`: the placeholder at `base` is `len`
/// long already.
fn show(base: usize, len: usize, slice: &Slice, own: bool) -> bool {
    let map_view = || {
        // SAFETY: maps the section over a placeholder; acts only on one.
        counted(Call::Map, || unsafe {
            MapViewOfFile3(
                slice.section.handle,
                GetCurrentProcess(),
                base as *const c_void,
                (slice.index * PAGE) as u64,
                len,
                MEM_REPLACE_PLACEHOLDER,
                PAGE_READWRITE,
                std::ptr::null_mut(),
                0,
            )
        })
    };
    let mut view = if own { map_view() } else { MEMORY_MAPPED_VIEW_ADDRESS { Value: std::ptr::null_mut() } };
    if view.Value as usize != base {
        split(base, len);
        view = map_view();
    }
    if view.Value as usize != base {
        tracing::warn!(
            address = format_args!("{base:#x}"),
            len,
            error = %std::io::Error::last_os_error(),
            "mapping physical pages failed (not a placeholder?)"
        );
        return false;
    }
    if !slice.section.commit_shown(slice.index, base, len) {
        // SAFETY: the view just mapped, back to a placeholder.
        unsafe { UnmapViewOfFile2(GetCurrentProcess(), view, MEM_PRESERVE_PLACEHOLDER) };
        return false;
    }
    true
}

/// Commits the section pages a view shows (once per page, whichever view).
fn commit(base: usize, len: usize) -> bool {
    if on_wine() {
        return true; // sections are committed whole there
    }
    // SAFETY: `[base, base + len)` is a view of a reserved section.
    if !unsafe { VirtualAlloc(base as *const c_void, len, MEM_COMMIT, PAGE_READWRITE) }.is_null() {
        return true;
    }
    // Memory pressure (16 GB hosts streaming): drop the spare upload buffers
    // and retry the commit once (trustno1 #1118, fixes #1049).
    if victory_gpu::trim_spare_all() > 0
        // SAFETY: as above.
        && !unsafe { VirtualAlloc(base as *const c_void, len, MEM_COMMIT, PAGE_READWRITE) }.is_null()
    {
        return true;
    }
    commit_refused(len, "physical pages", std::io::Error::last_os_error());
    false
}

/// Reports memory the host would not give: at the Windows commit limit to
/// `crashes.log`, since the title usually faults soon after on the null it
/// gets; otherwise as a warning.
fn commit_refused(len: usize, what: &str, error: std::io::Error) {
    if error.raw_os_error() == Some(ERROR_COMMITMENT_LIMIT as i32) {
        let mut info = PERFORMANCE_INFORMATION {
            cb: size_of::<PERFORMANCE_INFORMATION>() as u32,
            ..Default::default()
        };
        // SAFETY: the buffer and size describe a writable PERFORMANCE_INFORMATION.
        let queried = unsafe { K32GetPerformanceInfo(&mut info, info.cb) } != 0;
        victory_loader::log_crash(&commit_limit_message(
            len,
            what,
            &error,
            queried.then_some(&info),
        ));
    } else {
        tracing::warn!(len, %error, "committing {what} failed");
    }
}

fn commit_limit_message(
    len: usize,
    what: &str,
    error: &std::io::Error,
    info: Option<&PERFORMANCE_INFORMATION>,
) -> String {
    let mut message = format!(
        "VIctory: Windows commit limit reached while committing {len} bytes of {what}: {error}.\n"
    );
    if let Some(info) = info {
        use std::fmt::Write;

        let committed = info.CommitTotal * info.PageSize / MIB;
        let limit = info.CommitLimit * info.PageSize / MIB;
        let _ = writeln!(
            message,
            "System commit: {committed} MiB of {limit} MiB in use."
        );
    }
    message.push_str(
        "Close other applications or increase the Windows paging file size, then retry.\n",
    );
    message
}

/// Returns `[base, base + len)` to placeholders; views reaching past it
/// are mapped again outside it.
fn unmap(physical: &mut Physical, base: usize, len: usize) {
    // No bytes: no view to return. The search below would still find the
    // view holding `base` and cut it in two there, and its range of views
    // starting inside would run backwards (which `BTreeMap` panics on).
    if len == 0 {
        return;
    }
    let end = base + len;
    // Views do not overlap: the one holding `base`, then those starting
    // inside (the GPU's page mappings make one view per page).
    let first = physical
        .views
        .range(..=base)
        .next_back()
        .filter(|(at, (size, _))| *at + size > base)
        .map(|(at, _)| *at);
    let hit: Vec<usize> = first
        .into_iter()
        .chain(physical.views.range(base + 1..end).map(|(at, _)| *at))
        .collect();
    for at in hit {
        let Some((size, slice)) = physical.views.remove(&at) else {
            continue;
        };
        shown_mut().forget(at, size, &slice);
        if at < base || at + size > end {
            // Parts of it stay, and are mapped again below.
            victory_gpu::title_memory_splitting(at, size);
        }
        victory_gpu::title_memory_unmapping(at, size);
        // SAFETY: a view we mapped; it becomes a placeholder again.
        let gone = counted(Call::Unmap, || unsafe {
            UnmapViewOfFile2(
                GetCurrentProcess(),
                MEMORY_MAPPED_VIEW_ADDRESS {
                    Value: at as *mut c_void,
                },
                MEM_PRESERVE_PLACEHOLDER,
            )
        });
        if gone != 0 && at >= base && at + size <= end {
            physical.holes.insert(at, size);
        }
        if at < base {
            map(physical, at, base - at, slice.clone());
        }
        if at + size > end {
            let index = slice.index + (end - at) / PAGE;
            map(physical, end, at + size - end, Slice { index, ..slice });
        }
    }
}

/// `XMEM_WORKING_SET_STATISTICS` (0x78 bytes): the fields in the order of
/// the console's header, each of those we do not model zero.
#[repr(C)]
#[derive(Debug, Default)]
pub struct WorkingSet {
    pub title_limit: usize,
    pub title_used: usize,
    pub tools_limit: usize,
    pub tools_used: usize,
    pub stack_used: u32,
    pub physical_pages: u32,
    pub gpu_optimal_limit: usize,
    pub gpu_optimal_used: usize,
    pub tools_gpu_optimal_limit: usize,
    pub tools_gpu_optimal_used: usize,
    pub kernel_pool_used: u32,
    pub kernel_pool_limit: u32,
    pub direct_storage_used: u32,
    pub frame_preserve_buffer: u32,
    pub title_used_peak: usize,
    pub gpu_page_table: u32,
    pub cpu_page_table: u32,
    pub reserved: [usize; 2],
}

/// The selector bit of the title's own figures (`XMEM_WORKING_SET_TITLE`).
const WORKING_SET_TITLE: u32 = 1;

/// The title's budget and the bytes it holds through its own calls (heap
/// blocks, committed virtual blocks, physical pages: not the process's
/// commit, which holds the layer's and the card's memory too). The whole
/// 0x78-byte structure is written; what we do not model (tools memory,
/// stack, kernel pool, page tables, DirectStorage) reads zero. The
/// call takes no size, so there is no shorter buffer to respect. The title's
/// own figures are filled when the selector asks for them or names nothing.
// shortcut: use is not split by bandwidth class (GPU-optimal use reads
// 0); track allocations per class if a title budgets from that field.
pub extern "system" fn XMemGetWorkingSetStatistics(which: u32, out: *mut WorkingSet) -> BOOL {
    if out.is_null() {
        return 0;
    }
    let (gpu_optimal, standard) = victory_gpu::console::current().title_memory();
    let mut stats = WorkingSet::default();
    if which & 0x1f == 0 || which & WORKING_SET_TITLE != 0 {
        let used = title_used();
        let pages = PAGES.read().unwrap_or_else(|e| e.into_inner()).pages.len();
        stats = WorkingSet {
            title_limit: (gpu_optimal + standard).saturating_sub(TRANSFERRED.load(Ordering::Relaxed)),
            title_used: used,
            physical_pages: u32::try_from(pages).unwrap_or(u32::MAX),
            gpu_optimal_limit: gpu_optimal,
            title_used_peak: USED_PEAK.load(Ordering::Relaxed).max(used),
            ..Default::default()
        };
    }
    // What the title is told, logged at the first asking and at every
    // 1,024th, with the process's commit for comparison (it holds the
    // layer's own memory and the card's too: 27 GB in run 60's gameplay
    // against a limit of 13.5 GB, what this used to report as "used").
    static ASKED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let asked = ASKED.fetch_add(1, Ordering::Relaxed);
    if asked.is_multiple_of(1024) {
        let mut counters = PROCESS_MEMORY_COUNTERS {
            cb: size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
            ..Default::default()
        };
        // SAFETY: our own process and a sized structure.
        unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, counters.cb) };
        tracing::info!(
            asked = asked + 1,
            which,
            limit_mb = stats.title_limit >> 20,
            used_mb = stats.title_used >> 20,
            peak_mb = stats.title_used_peak >> 20,
            process_commit_mb = counters.PagefileUsage >> 20,
            "the title asks how much memory it uses"
        );
    }
    // SAFETY: checked non-null; the title passes room for the structure.
    unsafe { out.write(stats) };
    1
}

/// Hands title memory (standard, in 2 MiB pages) to the system. The other
/// transfers involve tools memory, which a retail console has none of.
pub extern "system" fn XMemTransferMemory(kind: u32, size: usize) -> BOOL {
    const TITLE_TO_SYSTEM: u32 = 0;
    tracing::info!(kind, size, "XMemTransferMemory");
    if size == 0 {
        return 1;
    }
    let Some(size) = size.checked_next_multiple_of(2 * MIB) else {
        return 0;
    };
    let standard = victory_gpu::console::current().title_memory().1;
    let moved = kind == TITLE_TO_SYSTEM
        && TRANSFERRED
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |t| {
                t.checked_add(size).filter(|&t| t <= standard)
            })
            .is_ok();
    moved.into()
}

/// The title's own `VirtualFree`. What the GPU side noted of the memory goes
/// first: the address may be other memory's the moment it is free.
extern "system" fn title_virtual_free(address: *mut c_void, size: usize, kind: u32) -> BOOL {
    const MEM_COALESCE_PLACEHOLDERS: u32 = 1;
    // Splitting and joining placeholders changes nothing they show.
    if kind & (MEM_PRESERVE_PLACEHOLDER | MEM_COALESCE_PLACEHOLDERS) == 0 {
        victory_gpu::title_memory_freed(address as usize, size);
        if kind & MEM_RELEASE != 0 {
            victory_gpu::title_memory_write_combined_released(address as usize, size);
        }
        victory_gpu::title_memory_protection_freed(address as usize, size, kind & MEM_RELEASE != 0);
    }
    if kind & MEM_RELEASE != 0 {
        untrack_virtual(address as usize);
    }
    // SAFETY: the title's own arguments.
    unsafe { VirtualFree(address, size, kind) }
}

pub(crate) fn module() -> HleModule {
    HleModule {
        name: "xmem",
        dlls: &["xmem.dll", "kernel32.dll", "kernelbase.dll", "api-ms-win-core-memory-*"],
        exports: vec![
            crate::HleExport { name: "VirtualFree", address: title_virtual_free as *const () as usize },
            hle_export!(XMemAlloc),
            hle_export!(XMemFree),
            hle_export!(XMemAllocDefault),
            hle_export!(XMemFreeDefault),
            hle_export!(XMemIsToolsMemAvailable),
            hle_export!(XMemAllocatePhysicalPages),
            hle_export!(XMemFreePhysicalPages),
            hle_export!(XMemMapPhysicalPages),
            hle_export!(XMemMapPhysicalPagesScatter),
            hle_export!(XMemVirtualAlloc),
            hle_export!(XMemVirtualQuery),
            hle_export!(XMemGetWorkingSetStatistics),
            hle_export!(XMemTransferMemory),
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn query(address: *const c_void) -> BasicInformation {
        // SAFETY: plain data; zero is a valid value.
        let mut info: BasicInformation = unsafe { std::mem::zeroed() };
        // SAFETY: a pseudo handle needs no closing.
        let process = unsafe { GetCurrentProcess() };
        assert_eq!(XMemVirtualQuery(process, address, &mut info), 1);
        info
    }

    /// The first free region that holds the size from an aligned start, in
    /// the window: taken regions and gaps too small are passed over, the
    /// start is aligned up, and nothing past the window's end is used.
    #[test]
    fn our_own_search_takes_the_first_aligned_room_in_the_window() {
        const M2: usize = 2 << 20;
        let regions = [
            (0x1_0000_0000, 0x1000_0000, false), // taken
            (0x1_1000_0000, 0x10_0000, true),    // 1 MiB free: too small
            (0x1_1010_0000, 0x1000_0000, false), // taken
            (0x1_2010_0000, 0x4000_0000, true),  // 1 GiB free, not 2 MiB aligned
        ];
        let fit = |from, highest, size, align| first_fit(regions, from, highest, size, align);
        // 64 KiB (or no alignment asked): the second free region, at its start.
        assert_eq!(fit(0x1_0000_0000, usize::MAX, 0x2000_0000, PAGE), Some(0x1_2010_0000));
        assert_eq!(fit(0x1_0000_0000, usize::MAX, 0x2000_0000, 0), Some(0x1_2010_0000));
        // 2 MiB: its start rounded up.
        assert_eq!(fit(0x1_0000_0000, usize::MAX, 0x2000_0000, M2), Some(0x1_2020_0000));
        // The 1 MiB gap holds 512 KiB.
        assert_eq!(fit(0x1_0000_0000, usize::MAX, 0x8_0000, PAGE), Some(0x1_1000_0000));
        // Bigger than any free region: nothing.
        assert_eq!(fit(0x1_0000_0000, usize::MAX, 0x8000_0000, PAGE), None);
        // A window that ends inside the free region: only what fits before its end.
        assert_eq!(fit(0x1_0000_0000, 0x1_2010_0000 + 0x2000_0000 - 1, 0x2000_0000, PAGE), Some(0x1_2010_0000));
        assert_eq!(fit(0x1_0000_0000, 0x1_2010_0000 + 0x1000_0000 - 1, 0x2000_0000, PAGE), None);
        // Searching on from further in (a retry): past the first place.
        assert_eq!(fit(0x1_2010_0000 + PAGE, usize::MAX, 0x2000_0000, PAGE), Some(0x1_2011_0000));
    }

    /// On this process's own addresses: a reservation lands in the window,
    /// aligned, at the first room the walk finds, and one made after it at
    /// that room is placed elsewhere. A window with no room gives nothing
    /// (the system's search is asked then).
    #[test]
    fn our_own_search_places_reservations_in_the_window() {
        const M2: usize = 2 << 20;
        let (lowest, highest) = address_range(0);
        let release = |p: *mut c_void| {
            // SAFETY: a reservation of this test's, nothing in it.
            assert!(unsafe { VirtualFree(p, 0, MEM_RELEASE) } != 0);
        };
        let reserve = |size| reserve_first_fit(lowest, highest, size, M2, MEM_RESERVE, PAGE_NOACCESS);
        let a = reserve(8 * M2).expect("room in the title's window");
        let at = a as usize;
        assert!(at >= lowest && at + 8 * M2 - 1 <= highest && at.is_multiple_of(M2), "{at:#x}");
        // The walk sees it taken: a window that is only `a` has no room.
        assert_eq!(regions(at, at).next(), Some((at, 8 * M2, false)));
        assert!(reserve_first_fit(at, at + 8 * M2 - 1, M2, M2, MEM_RESERVE, PAGE_NOACCESS).is_none());
        let b = reserve(8 * M2).expect("more room in the title's window");
        assert!(b as usize >= at + 8 * M2 || (b as usize) + 8 * M2 <= at, "{b:p} overlaps {a:p}");
        release(b);
        release(a);
    }

    #[test]
    fn title_memory_stays_within_the_by_address_directory() {
        // Every 64-bit request: no field (40 bits on the console), and fields 1..=7.
        for field in 0..8u64 {
            let (lowest, highest) = address_range(field << 12);
            assert_eq!(lowest, 1 << 32);
            assert!(highest < 1 << TITLE_TOP_BITS, "field {field}: highest {highest:#x}");
        }
        // 32-bit requests keep the low 4 GiB.
        assert_eq!(address_range(ADDRESS_32BIT), (0, u32::MAX as usize));
    }

    #[test]
    fn alloc_honours_alignment_and_frees() {
        for (field, align) in [(0, 16), (4, 16), (0xc, 4096), (0x10, 64 * 1024)] {
            let attributes = field << ALIGNMENT_SHIFT | 1 << 29; // a graphics type
            let p = XMemAlloc(100, attributes);
            assert!(!p.is_null());
            assert_eq!(p as usize % align, 0, "field {field:#x}");
            // SAFETY: 100 bytes were allocated.
            unsafe { p.cast::<u8>().write_bytes(0xab, 100) };
            XMemFree(p, attributes);
        }
        let p = XMemAlloc(4096, ALLOC_32BIT);
        assert!(!p.is_null() && (p as usize) < 1 << 32);
        XMemFree(p, ALLOC_32BIT);
    }

    #[test]
    fn guarded_unwatched_allocation_has_a_writable_alias() {
        use windows_sys::Win32::System::Memory::{
            FILE_MAP_WRITE, MEM_FREE, MEM_MAPPED, MapViewOfFile, PAGE_READONLY, UnmapViewOfFile, VirtualProtect,
        };
        let enabled = guard_unwatched();
        let title = if enabled {
            XMemAllocDefault(FIDELITYFX_ALLOC_BYTES, 16 << ALIGNMENT_SHIFT)
        } else {
            alloc_guarded_unwatched().expect("a section-backed buffer")
        };
        assert!(!title.is_null());
        assert_eq!(title as usize % PAGE, 0);
        assert_eq!(query(title).host.Type, MEM_MAPPED);
        let section = GUARDED_UNWATCHED.lock().unwrap()[&(title as usize)] as HANDLE;
        // SAFETY: the test owns both views of this committed section.
        unsafe {
            let alias = MapViewOfFile(section, FILE_MAP_WRITE, 0, 0, FIDELITYFX_ALLOC_BYTES);
            assert!(!alias.Value.is_null());
            let title_byte = title.cast::<u8>().add(0x1412200 - 1);
            let alias_byte = alias.Value.cast::<u8>().add(0x1412200 - 1);
            assert_eq!(title_byte.read(), 0);
            title_byte.write(17);
            assert_eq!(alias_byte.read(), 17);

            let mut old = 0;
            assert_ne!(VirtualProtect(title, FIDELITYFX_ALLOC_BYTES, PAGE_READONLY, &mut old), 0);
            alias_byte.write(53);
            assert_eq!(title_byte.read(), 53);
            assert_eq!(query(title).host.Protect, PAGE_READONLY);
            assert_ne!(UnmapViewOfFile(alias), 0);
        }
        if enabled {
            XMemFreeDefault(title, 0);
        } else {
            assert!(free_guarded_unwatched(title));
        }
        assert_eq!(query(title).host.State, MEM_FREE);
        assert!(!free_guarded_unwatched(title));
    }

    #[test]
    fn large_default_allocations_may_be_write_watched() {
        use windows_sys::Win32::System::Memory::{GetWriteWatch, MEM_FREE};
        let size = MIB + 17;
        let (lowest, highest) = address_range(0);
        assert!(lowest >= 1 << 32);
        for watched in [false, true] {
            for (field, align) in [(0u64, 16usize), (16, 64 << 10), (21, 2 * MIB)] {
                let attributes = field << ALIGNMENT_SHIFT;
                let l = layout(size, attributes).unwrap();
                let (p, base) = if watched {
                    let base = watched_reservation(l);
                    assert!(!base.is_null());
                    let reserved = l.size().next_multiple_of(PAGE);
                    assert!(base as usize >= lowest && base as usize + reserved - 1 <= highest, "field {field:#x} base {base:p}");
                    // SAFETY: as in XMemAllocDefault.
                    let user = unsafe { base.cast::<u8>().add(l.align()) };
                    unsafe { user.sub(HEADER).cast::<[usize; 2]>().write([l.size(), l.align() | WATCHED_BIT]) };
                    assert!(user as usize >= lowest && user as usize + size - 1 <= highest, "field {field:#x} p {user:p}");
                    (user.cast::<c_void>(), base)
                } else {
                    (XMemAllocDefault(size, attributes), std::ptr::null_mut())
                };
                assert!(!p.is_null() && p as usize % align == 0, "field {field:#x}");
                // SAFETY: first and last bytes of the allocation.
                unsafe {
                    p.cast::<u8>().write(0xab);
                    p.cast::<u8>().add(size - 1).write(0xcd);
                }
                if watched {
                    let last = p as usize + size - 1;
                    let from = (p as usize) & !(PAGE - 1);
                    let to = (last + 1).next_multiple_of(PAGE);
                    let (mut found, mut count, mut granularity) = ([0usize; 4], 4, 0);
                    // SAFETY: the output has room for `count` addresses.
                    let r = unsafe {
                        GetWriteWatch(0, from as *const _, to - from, found.as_mut_ptr().cast(), &mut count, &mut granularity)
                    };
                    assert_eq!(r, 0, "field {field:#x}");
                    let g = granularity as usize;
                    for at in [p as usize, last] {
                        assert!(found[..count].contains(&(at / g * g)), "field {field:#x}");
                    }
                }
                XMemFreeDefault(p, attributes);
                if watched {
                    assert_eq!(query(base).host.State, MEM_FREE, "field {field:#x}");
                }
            }
        }
    }

    #[test]
    fn virtual_alloc_meets_console_constraints() {
        const GPU_READ_WRITE: u32 = 0x2000;
        let p = XMemVirtualAlloc(
            std::ptr::null_mut(),
            4 * MIB,
            PAGES_2M | MEM_RESERVE | MEM_COMMIT,
            GRAPHICS | 7 << 12, // 40-bit addresses
            PAGE_READWRITE | GPU_READ_WRITE,
        );
        assert!(!p.is_null());
        assert_eq!(p as usize % (2 * MIB), 0);
        assert!((p as usize) < 1 << 40);
        let info = query(p);
        assert_eq!(info.host.State, MEM_COMMIT);
        assert_eq!(info.host.Protect, PAGE_READWRITE);
        assert_eq!(info.flags & GRAPHICS, GRAPHICS);
        // Write-watched, for the GPU side's copies.
        let (mut found, mut count, mut granularity) = ([0usize; 4], 4, 0);
        // SAFETY: room for `count` addresses.
        let watched = unsafe {
            windows_sys::Win32::System::Memory::GetWriteWatch(
                0,
                p,
                4 * MIB,
                found.as_mut_ptr().cast(),
                &mut count,
                &mut granularity,
            )
        };
        assert_eq!(watched, 0);
        // SAFETY: our own reservation.
        assert_ne!(unsafe { VirtualFree(p, 0, MEM_RELEASE) }, 0);
        assert_eq!(query(p).flags, 0);
        // No address field: above the 32-bit range and below 2^40, where
        // the console keeps it.
        let p = XMemVirtualAlloc(
            std::ptr::null_mut(),
            16 << 30,
            MEM_RESERVE,
            GRAPHICS,
            PAGE_NOACCESS,
        );
        assert!(!p.is_null() && (p as usize) >= 1 << 32, "{p:p}");
        assert!((p as usize) + (16 << 30) <= 1 << 40, "{p:p}");
        // SAFETY: our own reservation.
        assert_ne!(unsafe { VirtualFree(p, 0, MEM_RELEASE) }, 0);
    }

    #[test]
    fn transfers_shrink_the_title_budget() {
        let mut before = WorkingSet::default();
        assert_eq!(XMemGetWorkingSetStatistics(0x2000_0001, &mut before), 1);
        let block = XMemAllocDefault(3 * MIB, 0);
        assert!(!block.is_null());
        let mut held = WorkingSet::default();
        XMemGetWorkingSetStatistics(0x2000_0001, &mut held);
        assert!(held.title_used >= before.title_used + 3 * MIB);
        assert!(held.title_used_peak >= held.title_used);
        XMemFreeDefault(block, 0);
        assert_eq!(XMemTransferMemory(0, 128 * MIB - 1), 1);
        assert_eq!(XMemTransferMemory(2, MIB), 0, "no tools memory");
        let standard = victory_gpu::console::current().title_memory().1;
        assert_eq!(XMemTransferMemory(0, standard), 0, "over budget");
        let mut after = WorkingSet::default();
        XMemGetWorkingSetStatistics(0x2000_0001, &mut after);
        assert_eq!(before.title_limit - after.title_limit, 128 * MIB);
    }

    #[test]
    fn statistics_have_the_console_layout() {
        assert_eq!(size_of::<WorkingSet>(), 0x78);
        assert_eq!(size_of::<BasicInformation>(), 0x40);
        assert_eq!(std::mem::offset_of!(WorkingSet, stack_used), 0x20);
        assert_eq!(std::mem::offset_of!(WorkingSet, gpu_optimal_limit), 0x28);
        assert_eq!(std::mem::offset_of!(WorkingSet, kernel_pool_used), 0x48);
        assert_eq!(std::mem::offset_of!(WorkingSet, direct_storage_used), 0x50);
        assert_eq!(std::mem::offset_of!(WorkingSet, title_used_peak), 0x58);
        assert_eq!(std::mem::offset_of!(WorkingSet, gpu_page_table), 0x60);
        assert_eq!(std::mem::offset_of!(WorkingSet, reserved), 0x68);
    }

    /// The whole structure is written: a caller's old bytes are gone, and
    /// what is not modelled reads zero.
    #[test]
    fn statistics_overwrite_the_whole_structure() {
        // SAFETY: plain integers.
        let mut stats: WorkingSet = unsafe { std::mem::zeroed() };
        // SAFETY: the structure's own bytes.
        unsafe { std::ptr::write_bytes((&raw mut stats).cast::<u8>(), 0xcd, size_of::<WorkingSet>()) };
        assert_eq!(XMemGetWorkingSetStatistics(0x2000_001f, &mut stats), 1);
        assert_eq!((stats.tools_used, stats.stack_used, stats.kernel_pool_limit), (0, 0, 0));
        assert_eq!((stats.direct_storage_used, stats.gpu_page_table, stats.cpu_page_table, stats.reserved), (0, 0, 0, [0, 0]));
    }

    #[test]
    fn commit_limit_report_includes_request_and_system_commit() {
        let error = std::io::Error::from_raw_os_error(ERROR_COMMITMENT_LIMIT as i32);
        let info = PERFORMANCE_INFORMATION {
            CommitTotal: 512,
            CommitLimit: 768,
            PageSize: 4096,
            ..Default::default()
        };
        let report = commit_limit_message(4 * MIB, "physical pages", &error, Some(&info));
        assert!(report.contains("4194304 bytes of physical pages"));
        assert!(report.contains("2 MiB of 3 MiB in use"));
        let fallback = commit_limit_message(4 * MIB, "virtual memory", &error, None);
        assert!(fallback.contains("4194304 bytes of virtual memory"));
        for report in [&report, &fallback] {
            assert!(report.contains("os error 1455"));
            assert!(report.contains("Windows paging file size"));
        }
        assert!(!fallback.contains("System commit:"));
    }

    #[test]
    fn page_numbers_freed_are_given_again_past_the_title_s_21_bits() {
        let mut table = Pages {
            next_page: PAGE_LIMIT - 2 * FRAMES,
            pages: HashMap::new(),
        };
        // The last numbers that fit, as before.
        assert_eq!(table.take_with(2, true), Some(PAGE_LIMIT - 2 * FRAMES));
        assert_eq!(table.next_page, PAGE_LIMIT);
        // Then the lowest free run, still packed into 21 bits.
        assert_eq!(table.take_with(3, true), Some(FIRST_PAGE));
        assert_eq!(table.take_with(usize::MAX, true), None);
        let f = |k: usize| FIRST_PAGE + k * FRAMES;
        assert_eq!(free_run([f(0), f(1), f(3)], FRAMES), Some(f(2)));
        assert_eq!(free_run([f(0), f(1), f(3)], 2 * FRAMES), Some(f(4)));
        assert_eq!(free_run([], PAGE_LIMIT - FIRST_PAGE), Some(FIRST_PAGE));
        assert_eq!(free_run([f(0)], PAGE_LIMIT - FIRST_PAGE), None);
        assert_eq!(free_run([], PAGE_LIMIT - FIRST_PAGE + FRAMES), None);
        let p = free_run([PAGE_LIMIT - FRAMES], FRAMES).unwrap();
        assert_eq!((p >> 4 & 0x1f_ffff) << 4, p);
        // Switch off: numbers only grow, as before.
        let mut old = Pages { next_page: PAGE_LIMIT - FRAMES, pages: HashMap::new() };
        assert_eq!(old.take_with(2, false), Some(PAGE_LIMIT - FRAMES));
        assert_eq!(old.next_page, PAGE_LIMIT + FRAMES);
    }

    #[test]
    fn physical_pages_map_alias_and_unmap() {
        let mut pages = [0usize; 3];
        let mut n = 3;
        assert_eq!(XMemAllocatePhysicalPages(0, &mut n, pages.as_mut_ptr()), 1);
        assert_eq!(n, 3);
        // Packed into 21 bits as `number >> 4`, as the title keeps them.
        for p in pages {
            assert_eq!((p >> 4 & 0x1f_ffff) << 4, p);
        }
        // Reservations of 64 KiB pages, as titles make them for mapping.
        let reserve = || {
            XMemVirtualAlloc(
                std::ptr::null_mut(),
                3 * PAGE,
                MEM_RESERVE | PAGES_64K,
                0,
                PAGE_READWRITE,
            )
        };
        let (a, b) = (reserve(), reserve());
        assert!(!a.is_null() && !b.is_null());
        let at = |p: *mut c_void, page: usize| p.wrapping_byte_add(page * PAGE);
        assert_eq!(XMemMapPhysicalPages(a, 3, pages.as_ptr()), a);

        // The same page at a second address shows the same bytes.
        assert_eq!(
            XMemMapPhysicalPages(at(b, 1), 1, pages[2..].as_ptr()),
            at(b, 1)
        );
        // SAFETY: both pages are mapped read-write.
        unsafe {
            at(a, 2).cast::<u8>().write(7);
            assert_eq!(at(b, 1).cast::<u8>().read(), 7);
            a.cast::<u8>().write(1);
        }
        // Writes into pages (DirectStorage's) show through their views.
        assert!(write_physical(&pages[2..], 1, &[9]));
        // SAFETY: mapped read-write.
        assert_eq!(unsafe { at(b, 1).cast::<u8>().add(1).read() }, 9);

        // Unmapping the middle page keeps its neighbours.
        assert_eq!(
            XMemMapPhysicalPages(at(a, 1), 1, std::ptr::null()),
            at(a, 1)
        );
        assert_eq!(query(at(a, 1)).host.State, MEM_RESERVE);
        assert_eq!(query(a).host.State, MEM_COMMIT);
        assert_eq!(query(at(a, 2)).host.State, MEM_COMMIT);
        // SAFETY: still mapped.
        assert_eq!(unsafe { at(a, 2).cast::<u8>().read() }, 7);

        // A scattered page lands in the hole.
        let addresses = [at(a, 1)];
        assert_eq!(
            XMemMapPhysicalPagesScatter(addresses.as_ptr(), 1, pages.as_ptr()),
            1
        );
        // SAFETY: page 0 is now mapped at both `a` and `a + PAGE`.
        assert_eq!(unsafe { at(a, 1).cast::<u8>().read() }, 1);
        // Page number 0 unmaps.
        assert_eq!(
            XMemMapPhysicalPagesScatter(addresses.as_ptr(), 1, [0usize].as_ptr()),
            1
        );
        assert_eq!(query(at(a, 1)).host.State, MEM_RESERVE);
        // The GPU's page-mapping copy: what `a + 2 pages` shows, at `b`.
        assert!(map_alias(b as u64, at(a, 2) as u64, PAGE as u64));
        // SAFETY: mapped read-write.
        assert_eq!(unsafe { b.cast::<u8>().read() }, 7);
        assert!(map_alias(b as u64, 0, PAGE as u64));
        assert_eq!(query(b).host.State, MEM_RESERVE);
        assert!(!map_alias(b as u64, at(a, 1) as u64, PAGE as u64));
        assert_eq!(XMemFreePhysicalPages(3, pages.as_ptr()), 1);
        assert_eq!(XMemIsToolsMemAvailable(), 0);
    }

    #[test]
    fn mapping_stripes_partial_remap_preserves_every_byte() {
        let n = (4 << 20) / PAGE + 2;
        let pages = allocate(n);
        let len = n * PAGE;
        let a = XMemVirtualAlloc(std::ptr::null_mut(), len, MEM_RESERVE | PAGES_64K, 0, PAGE_READWRITE);
        assert!(!a.is_null());
        assert_eq!(XMemMapPhysicalPages(a, n, pages.as_ptr()), a);
        let bytes: Vec<u8> = (0..len).map(|i| ((i / PAGE) ^ (i >> 8) ^ i) as u8).collect();
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), a.cast::<u8>(), len) };
        let middle = n / 2;
        let at = a.wrapping_byte_add(middle * PAGE);
        assert_eq!(XMemMapPhysicalPages(at, 1, pages[middle..].as_ptr()), at);
        assert_eq!(unsafe { std::slice::from_raw_parts(a.cast::<u8>(), len) }, &bytes[..]);
        assert_eq!(XMemMapPhysicalPages(a, n, std::ptr::null()), a);
        assert_eq!(XMemFreePhysicalPages(n, pages.as_ptr()), 1);
    }

    /// A thread that reads a mapped page in place, as the GPU side reads a
    /// texture, never meets the moment in which the runtime has taken the
    /// page's view away to map it again: mapping the same pages at the same
    /// address unmaps the view and maps a new one, and without the lock the
    /// reader faults on a page "reserved, never committed" (the crashes of
    /// runs 71 and 74).
    #[test]
    fn a_read_in_place_never_meets_the_gap_of_a_remapping() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let mut pages = [0usize; 3];
        let mut n = 3;
        assert_eq!(XMemAllocatePhysicalPages(0, &mut n, pages.as_mut_ptr()), 1);
        let a = XMemVirtualAlloc(
            std::ptr::null_mut(),
            3 * PAGE,
            MEM_RESERVE | PAGES_64K,
            0,
            PAGE_READWRITE,
        );
        assert!(!a.is_null());
        assert_eq!(XMemMapPhysicalPages(a, 3, pages.as_ptr()), a);
        // SAFETY: mapped read-write.
        unsafe { a.cast::<u8>().write(1) };
        let first = a as usize;
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let reader = {
            let stop = stop.clone();
            std::thread::spawn(move || {
                let mut reads = 0u64;
                // (Once at least: the mapping thread may be done before this
                // one's first turn.)
                while reads == 0 || !stop.load(Ordering::Relaxed) {
                    let _reading = victory_gpu::title_memory_reading();
                    // SAFETY: the page is mapped whenever no change of
                    // mapping is under way, and none is while `_reading`
                    // is held.
                    assert_eq!(unsafe { (first as *const u8).read_volatile() }, 1);
                    reads += 1;
                }
                reads
            })
        };
        for _ in 0..2000 {
            // The same pages at the same address: the view goes and comes
            // back, with the same bytes.
            assert_eq!(XMemMapPhysicalPages(a, 3, pages.as_ptr()), a);
        }
        stop.store(true, Ordering::Relaxed);
        assert!(reader.join().expect("the reader never faulted") > 0);
        assert_eq!(XMemMapPhysicalPages(a, 3, std::ptr::null()), a);
        assert_eq!(XMemFreePhysicalPages(3, pages.as_ptr()), 1);
    }

    /// A title thread that reads and writes a page of a view while other
    /// pages of the view are unmapped and mapped again, as the console lets
    /// it: the page was never given up.
    #[test]
    fn a_title_thread_goes_on_using_the_rest_of_a_view() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let pages = allocate(4);
        for _ in 0..200 {
            // A new reservation each time: the pieces of a view cut up stay
            // cut up.
            let a = XMemVirtualAlloc(
                std::ptr::null_mut(),
                4 * PAGE,
                MEM_RESERVE | PAGES_64K,
                0,
                PAGE_READWRITE,
            );
            assert!(!a.is_null());
            assert_eq!(XMemMapPhysicalPages(a, 4, pages.as_ptr()), a);
            let (first, stop) = (a as usize, AtomicBool::new(false));
            // SAFETY: mapped read-write.
            unsafe { (first as *mut u64).write_volatile(0) };
            std::thread::scope(|s| {
                let title = s.spawn(|| {
                    let mut n = 0u64;
                    // SAFETY (the block): the first page is the title's all
                    // the time; a fault would end the process.
                    unsafe {
                        while !stop.load(Ordering::Relaxed) {
                            assert_eq!((first as *const u64).read_volatile(), n);
                            n += 1;
                            (first as *mut u64).write_volatile(n);
                        }
                    }
                    n
                });
                // SAFETY: as above.
                while !title.is_finished() && unsafe { (first as *const u64).read_volatile() } < 100 {}
                for page in [3, 2, 1] {
                    let at = a.wrapping_byte_add(page * PAGE);
                    assert_eq!(XMemMapPhysicalPages(at, 1, std::ptr::null()), at);
                    assert_eq!(XMemMapPhysicalPages(at, 1, pages[page..].as_ptr()), at);
                }
                stop.store(true, Ordering::Relaxed);
                assert!(title.join().expect("the title's thread never faulted") > 0);
            });
            assert_eq!(XMemMapPhysicalPages(a, 4, std::ptr::null()), a);
        }
        assert_eq!(XMemFreePhysicalPages(4, pages.as_ptr()), 1);
    }

    /// Many pages in one call: mapped, moved over each other's addresses,
    /// given twice in one list, copied by the GPU's mappings and unmapped.
    #[test]
    fn a_scatter_of_many_pages_is_what_one_after_the_other_is() {
        const N: usize = 200;
        let pages = allocate(N);
        let a = XMemVirtualAlloc(std::ptr::null_mut(), 2 * N * PAGE, MEM_RESERVE | PAGES_64K, 0, PAGE_READWRITE) as usize;
        let at = |k: usize| (a + k * PAGE) as *mut c_void;
        let first = |k: usize| at(k).cast::<u64>();
        for round in 0..4_usize {
            // Every address shows another page each round.
            let to: Vec<*mut c_void> = (0..N).map(|i| at((i + 7 * round) % N)).collect();
            assert_eq!(XMemMapPhysicalPagesScatter(to.as_ptr(), N, pages.as_ptr()), 1);
            for i in 0..N {
                // SAFETY: mapped read-write.
                unsafe {
                    if round > 0 {
                        assert_eq!(first((i + 7 * round) % N).read(), (1000 * (round - 1) + i) as u64);
                    }
                    first((i + 7 * round) % N).write((1000 * round + i) as u64);
                }
            }
        }
        // The GPU's copies of the mappings, in ranges and one by one; a page
        // mapped from one the same call has mapped shows the same.
        let half = (N / 2 * PAGE) as u64;
        let (from, to) = (a as u64, at(N) as u64);
        assert!(map_aliases(&[(to, from, half), (to + half, to, half)]));
        for k in 0..N / 2 {
            // SAFETY: mapped read-write.
            unsafe {
                assert_eq!(first(N + k).read(), first(k).read());
                assert_eq!(first(N + N / 2 + k).read(), first(k).read());
                first(N + k).write(5);
                assert_eq!(first(k).read(), 5);
            }
        }
        // An address twice: the last one counts; page 0 unmaps.
        let to = [at(0), at(1), at(0), at(2), at(3), at(0)];
        let what = [pages[5], pages[6], 0, 0, pages[7], pages[8]];
        assert_eq!(XMemMapPhysicalPagesScatter(to.as_ptr(), 6, what.as_ptr()), 1);
        assert_eq!(query(at(2)).host.State, MEM_RESERVE);
        // SAFETY: mapped read-write; the same page at both.
        unsafe {
            first(0).write(77);
            assert_eq!(XMemMapPhysicalPagesScatter([at(2), at(4), at(6)].as_ptr(), 3, [pages[8]; 3].as_ptr()), 1);
            assert_eq!((first(2).read(), first(4).read(), first(6).read()), (77, 77, 77));
        }
        // A page the title does not own.
        assert_eq!(XMemMapPhysicalPagesScatter([at(0), at(1)].as_ptr(), 2, [pages[0], 1].as_ptr()), 0);
        // All gone, also parts of a larger view.
        assert_eq!(XMemMapPhysicalPages(at(0), 4, std::ptr::null()), at(0));
        // SAFETY: placeholders of ours, nothing mapped in them.
        unsafe { VirtualFree(at(0), 4 * PAGE, MEM_RELEASE | 1 /* MEM_COALESCE_PLACEHOLDERS */) };
        assert_eq!(XMemMapPhysicalPages(at(0), 4, pages.as_ptr()), at(0));
        assert!(map_aliases(&[(a as u64, 0, (2 * N * PAGE) as u64)]));
        assert!((0..2 * N).all(|k| query(at(k)).host.State == MEM_RESERVE));
        assert!(physical().views.range(a..a + 2 * N * PAGE).next().is_none());
        assert_eq!(XMemFreePhysicalPages(N, pages.as_ptr()), 1);
    }

    /// `map_decouple` on: a batch of page-mapping copies takes the views'
    /// lock one range at a time, so the title's mapping call made during
    /// the batch waits for one range, not for the whole batch (off: for the
    /// rest of the batch, as before).
    #[test]
    fn copy_page_mappings_lets_a_title_map_run_between_ranges() {
        use std::sync::{Arc, Barrier};
        use std::time::{Duration, Instant};
        for level in [0u8, 1] {
            let pages = allocate(5);
            let a = XMemVirtualAlloc(std::ptr::null_mut(), 8 * PAGE, MEM_RESERVE | PAGES_64K, 0, PAGE_READWRITE);
            let b = XMemVirtualAlloc(std::ptr::null_mut(), PAGE, MEM_RESERVE | PAGES_64K, 0, PAGE_READWRITE);
            assert!(!a.is_null() && !b.is_null());
            let at = |k: usize| a as usize + k * PAGE;
            assert_eq!(XMemMapPhysicalPages(a, 4, pages.as_ptr()), a);
            for k in 0..4 {
                // SAFETY: mapped read-write.
                unsafe { (at(k) as *mut u8).write(k as u8 + 1) };
            }
            // Four ranges of a page each, each 150 ms under the views' lock.
            let ranges: Vec<(u64, u64, u64)> = (0..4).map(|k| (at(4 + k) as u64, at(k) as u64, PAGE as u64)).collect();
            let begun = Arc::new(Barrier::new(2));
            let copy = {
                let begun = begun.clone();
                std::thread::spawn(move || {
                    victory_gpu::map_decouple_here(Some(level));
                    RANGE_SLEEP.set(150);
                    begun.wait();
                    assert!(map_aliases(&ranges));
                    RANGE_SLEEP.set(0);
                    victory_gpu::map_decouple_here(None);
                })
            };
            begun.wait();
            // In the batch's second range.
            std::thread::sleep(Duration::from_millis(170));
            victory_gpu::map_decouple_here(Some(level));
            let asked = Instant::now();
            assert_eq!(XMemMapPhysicalPages(b, 1, pages[4..].as_ptr()), b);
            let waited = asked.elapsed();
            victory_gpu::map_decouple_here(None);
            copy.join().unwrap();
            if level == 0 {
                assert!(waited > Duration::from_millis(300), "off: behind the whole batch, {waited:?}");
            } else {
                assert!(waited < Duration::from_millis(270), "on: behind one range, {waited:?}");
            }
            // The batch did what it does either way.
            for k in 0..4 {
                // SAFETY: mapped read-write.
                assert_eq!(unsafe { (at(4 + k) as *const u8).read() }, k as u8 + 1, "level {level} page {k}");
            }
            assert_eq!(XMemMapPhysicalPages(a, 8, std::ptr::null()), a);
            assert_eq!(XMemMapPhysicalPages(b, 1, std::ptr::null()), b);
            assert_eq!(XMemFreePhysicalPages(5, pages.as_ptr()), 1);
        }
    }

    /// Every `map_decouple` level makes the same views of the same pages
    /// from one script of maps, unmaps, scatters and page-mapping copies
    /// (level 0 is the old code).
    #[test]
    fn every_decouple_level_maps_the_same() {
        let pages = allocate(6);
        let mut first: Option<Vec<(usize, usize, usize, usize)>> = None;
        for level in [0u8, 1, 2, 3] {
            victory_gpu::map_decouple_here(Some(level));
            let a = XMemVirtualAlloc(std::ptr::null_mut(), 8 * PAGE, MEM_RESERVE | PAGES_64K, 0, PAGE_READWRITE);
            assert!(!a.is_null());
            let at = |k: usize| a as usize + k * PAGE;
            assert_eq!(XMemMapPhysicalPages(a, 4, pages.as_ptr()), a);
            // SAFETY: mapped read-write.
            unsafe { (at(1) as *mut u8).write(11) };
            assert!(map_aliases(&[(at(4) as u64, at(0) as u64, 2 * PAGE as u64), (at(6) as u64, at(2) as u64, PAGE as u64)]));
            let addresses = [at(1) as *mut c_void, at(7) as *mut c_void];
            assert_eq!(XMemMapPhysicalPagesScatter(addresses.as_ptr(), 2, pages[4..].as_ptr()), 1);
            assert_eq!(XMemMapPhysicalPages(at(3) as *mut c_void, 1, std::ptr::null()), at(3) as *mut c_void);
            assert!(map_alias(at(2) as u64, at(5) as u64, PAGE as u64));
            // SAFETY: at(2) now shows the page at(5) shows, page 1.
            assert_eq!(unsafe { (at(2) as *const u8).read() }, 11, "level {level}");
            let made: Vec<(usize, usize, usize, usize)> = physical()
                .views
                .range(at(0)..at(8))
                .map(|(&base, (size, slice))| (base - at(0), *size, Arc::as_ptr(&slice.section) as usize, slice.index))
                .collect();
            let states: Vec<u32> = (0..8).map(|k| query(at(k) as *const c_void).host.State).collect();
            assert_eq!(states[3], MEM_RESERVE, "level {level}");
            match &first {
                None => first = Some(made),
                Some(was) => assert_eq!(&made, was, "level {level}"),
            }
            assert_eq!(XMemMapPhysicalPages(a, 8, std::ptr::null()), a);
        }
        victory_gpu::map_decouple_here(None);
        assert_eq!(XMemFreePhysicalPages(6, pages.as_ptr()), 1);
    }

    /// Stream fix 1: with `map_first` the title's calls leave pages that
    /// show what is asked as they are, and a scatter cuts neighbouring pages
    /// out of one view with one unmap: the views made are those of the old
    /// path, and no byte written is lost.
    #[test]
    fn map_first_keeps_pages_in_place_and_maps_the_same_without_a_lost_write() {
        let pages = allocate(6);
        let mut first: Option<Vec<(usize, usize, usize, usize)>> = None;
        for on in [false, true] {
            victory_gpu::map_first_here(Some(on));
            let a = XMemVirtualAlloc(std::ptr::null_mut(), 10 * PAGE, MEM_RESERVE | PAGES_64K, 0, PAGE_READWRITE);
            assert!(!a.is_null());
            let at = |k: usize| a as usize + k * PAGE;
            let byte = |k: usize| {
                // SAFETY: mapped read-write below before each look.
                unsafe { (at(k) as *const u8).read() }
            };
            assert_eq!(XMemMapPhysicalPages(a, 4, pages.as_ptr()), a);
            for k in 0..4 {
                // SAFETY: mapped read-write.
                unsafe { (at(k) as *mut u8).write(10 + k as u8) };
            }
            // Pages 4 and 5 filled through a view of their own.
            assert_eq!(XMemMapPhysicalPages(at(8) as *mut c_void, 2, pages[4..].as_ptr()), at(8) as *mut c_void);
            // SAFETY: mapped read-write.
            unsafe {
                (at(8) as *mut u8).write(44);
                (at(9) as *mut u8).write(55);
            }
            // The same pages again: nothing changes, every byte stays.
            assert_eq!(XMemMapPhysicalPages(a, 4, pages.as_ptr()), a);
            assert_eq!((0..4).map(byte).collect::<Vec<_>>(), [10, 11, 12, 13], "on {on}");
            // A title thread writes a kept page while the same pages are
            // mapped there again and again: its last write is there. (With
            // `map_first` only: the old path unmaps the page each time, and
            // the write waits in the fault handler, `a_title_thread_goes_on_using_the_rest_of_a_view`.)
            if on {
                let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
                let last = std::thread::spawn({
                    let (stop, to) = (stop.clone(), at(3));
                    move || {
                        let mut n = 0u32;
                        while !stop.load(Ordering::Relaxed) || n < 1000 {
                            n += 1;
                            // SAFETY: page 3 stays mapped read-write (mapped
                            // again over itself only).
                            unsafe { (to as *mut u32).write_volatile(n) };
                        }
                        n
                    }
                });
                for _ in 0..50 {
                    assert_eq!(XMemMapPhysicalPages(a, 4, pages.as_ptr()), a);
                }
                stop.store(true, Ordering::Relaxed);
                let n = last.join().unwrap();
                // SAFETY: mapped read-write.
                assert_eq!(unsafe { (at(3) as *const u32).read_volatile() }, n, "on {on}");
            }
            // SAFETY: mapped read-write.
            unsafe { (at(3) as *mut u8).write(13) };
            // Only the third page changes: the others keep their bytes.
            let mixed = [pages[0], pages[1], pages[4], pages[3]];
            assert_eq!(XMemMapPhysicalPages(a, 4, mixed.as_ptr()), a);
            assert_eq!((0..4).map(byte).collect::<Vec<_>>(), [10, 11, 44, 13], "on {on}");
            // A view of four pages, two of them changed by one scatter: cut
            // out together (with `map_first`, one unmap).
            assert_eq!(XMemMapPhysicalPages(at(4) as *mut c_void, 4, pages.as_ptr()), at(4) as *mut c_void);
            let addresses = [at(5) as *mut c_void, at(6) as *mut c_void];
            assert_eq!(XMemMapPhysicalPagesScatter(addresses.as_ptr(), 2, pages[4..].as_ptr()), 1);
            assert_eq!((4..8).map(byte).collect::<Vec<_>>(), [10, 44, 55, 13], "on {on}");
            // A scatter of pages shown there already changes nothing.
            let same = [at(5) as *mut c_void, at(7) as *mut c_void];
            let again = [pages[4], pages[3]];
            assert_eq!(XMemMapPhysicalPagesScatter(same.as_ptr(), 2, again.as_ptr()), 1);
            assert_eq!((4..8).map(byte).collect::<Vec<_>>(), [10, 44, 55, 13], "on {on}");
            let made: Vec<(usize, usize, usize, usize)> = physical()
                .views
                .range(at(0)..at(10))
                .map(|(&base, (size, slice))| (base - at(0), *size, Arc::as_ptr(&slice.section) as usize, slice.index))
                .collect();
            match &first {
                None => first = Some(made),
                Some(was) => assert_eq!(&made, was, "map_first maps as the old path does"),
            }
            assert_eq!(XMemMapPhysicalPages(a, 10, std::ptr::null()), a);
        }
        victory_gpu::map_first_here(None);
        assert_eq!(XMemFreePhysicalPages(6, pages.as_ptr()), 1);
    }

    #[test]
    fn joined_pages_follow_page_after_page_inside_the_view() {
        let op = |at: usize| Op::new(at, None);
        let next = [op(2 * PAGE), op(3 * PAGE), op(5 * PAGE)];
        assert_eq!(joined_pages(&next, PAGE, 8 * PAGE), 2);
        assert_eq!(joined_pages(&next, PAGE, 3 * PAGE), 1, "not past the view's end");
        assert_eq!(joined_pages(&next[2..], PAGE, 8 * PAGE), 0);
    }

    #[test]
    fn map_aliases_coalesces_contiguous_runs_and_reuses_exact_views() {
        let pages = allocate(4);
        let a = XMemVirtualAlloc(std::ptr::null_mut(), 8 * PAGE, MEM_RESERVE | PAGES_64K, 0, PAGE_READWRITE);
        assert!(!a.is_null());
        let at = |k: usize| a.wrapping_byte_add(k * PAGE);
        assert_eq!(XMemMapPhysicalPages(at(0), 4, pages.as_ptr()), at(0));
        let (from, to, len) = (at(0) as u64, at(4) as u64, (4 * PAGE) as u64);
        assert!(map_aliases(&[(to, from, len)]));
        {
            let phys = physical();
            let view = phys.views.get(&(to as usize));
            assert_eq!(view.map(|(sz, s)| (*sz, s.index)), Some((4 * PAGE, 0)));
        }
        // Calling again with identical mapping keeps the coalesced view intact.
        assert!(map_aliases(&[(to, from, len)]));
        assert_eq!(physical().views.get(&(to as usize)).map(|(sz, _)| *sz), Some(4 * PAGE));
        // Unmapping via from=0 clears the view.
        assert!(map_aliases(&[(to, 0, len)]));
        assert!(physical().views.get(&(to as usize)).is_none());
        assert_eq!(XMemMapPhysicalPages(at(0), 4, std::ptr::null()), at(0));
        assert_eq!(XMemFreePhysicalPages(4, pages.as_ptr()), 1);
    }

    /// Pages keep what they hold however often they are mapped, moved and
    /// unmapped without a commit or a split of their own.
    #[test]
    fn pages_mapped_again_hold_what_they_held() {
        let pages = allocate(3);
        let a = XMemVirtualAlloc(std::ptr::null_mut(), 8 * PAGE, MEM_RESERVE | PAGES_64K, 0, PAGE_READWRITE);
        assert!(!a.is_null());
        let at = |k: usize| a.wrapping_byte_add(k * PAGE);
        for round in 0..6_usize {
            for (k, page) in pages.iter().enumerate() {
                let to = at((round + 2 * k) % 8);
                assert_eq!(XMemMapPhysicalPages(to, 1, page), to);
                let first = to.cast::<u64>();
                // SAFETY: mapped read-write; the far end of the page too.
                unsafe {
                    if round > 0 {
                        assert_eq!(first.read(), (round * 16 + k - 16) as u64);
                        assert_eq!(first.add(PAGE / 8 - 1).read(), k as u64);
                    }
                    first.write((round * 16 + k) as u64);
                    first.add(PAGE / 8 - 1).write(k as u64);
                }
            }
            for k in 0..pages.len() {
                let to = at((round + 2 * k) % 8);
                assert_eq!(XMemMapPhysicalPages(to, 1, std::ptr::null()), to);
                assert_eq!(query(to).host.State, MEM_RESERVE);
            }
            // The title joins what it unmapped: the next view splits it anew.
            if round == 3 {
                // SAFETY: placeholders of ours, nothing mapped in them.
                unsafe {
                    VirtualFree(a, 8 * PAGE, MEM_RELEASE | 1 /* MEM_COALESCE_PLACEHOLDERS */)
                };
            }
        }
        assert_eq!(XMemFreePhysicalPages(3, pages.as_ptr()), 1);
    }

    #[test]
    fn mapping_no_pages_changes_nothing() {
        let pages = allocate(2);
        let a = XMemVirtualAlloc(
            std::ptr::null_mut(),
            2 * PAGE,
            MEM_RESERVE | PAGES_64K,
            0,
            PAGE_READWRITE,
        );
        assert!(!a.is_null());
        assert_eq!(XMemMapPhysicalPages(a, 2, pages.as_ptr()), a);
        // SAFETY: both pages are mapped read-write.
        unsafe { a.cast::<u8>().write(5) };
        let second = a.wrapping_byte_add(PAGE);

        // A count of 0 at the start of a view, inside it and past it: with
        // pages, without (an unmap), and as the GPU's page-mapping copy.
        for at in [a, second, a.wrapping_byte_add(2 * PAGE)] {
            assert_eq!(XMemMapPhysicalPages(at, 0, pages.as_ptr()), at);
            assert_eq!(XMemMapPhysicalPages(at, 0, std::ptr::null()), at);
            assert!(map_alias(at as u64, a as u64, 0));
            assert!(map_alias(at as u64, 0, 0));
        }

        // The view is still the one view it was.
        let view = physical().views.get(&(a as usize)).map(|v| v.0);
        assert_eq!(view, Some(2 * PAGE));
        assert_eq!(query(a).host.State, MEM_COMMIT);
        assert_eq!(query(second).host.State, MEM_COMMIT);
        // SAFETY: still mapped.
        assert_eq!(unsafe { a.cast::<u8>().read() }, 5);

        // A count of 1 still unmaps that page alone.
        assert_eq!(XMemMapPhysicalPages(second, 1, std::ptr::null()), second);
        assert_eq!(query(second).host.State, MEM_RESERVE);
        assert_eq!(query(a).host.State, MEM_COMMIT);
        assert_eq!(XMemMapPhysicalPages(a, 1, std::ptr::null()), a);
        assert_eq!(XMemFreePhysicalPages(2, pages.as_ptr()), 1);
    }

    /// What a title that maps and unmaps pages all the time costs the
    /// workers that write others: 24 threads look pages up, fill one and
    /// tell of it, as a request does, while one maps.
    /// `cargo test --release -p victory-hle --lib map_bench -- --ignored --nocapture`
    #[test]
    #[ignore = "a benchmark"]
    fn map_bench() {
        use std::sync::atomic::AtomicU64;
        use std::time::{Duration, Instant};
        let pages = allocate(1024);
        let a = XMemVirtualAlloc(std::ptr::null_mut(), 1024 * PAGE, MEM_RESERVE | PAGES_64K, 0, PAGE_READWRITE) as usize;
        for mapping in [false, true] {
            let (done, waited, worst, maps) =
                (AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0));
            let until = Instant::now() + Duration::from_secs(3);
            std::thread::scope(|s| {
                if mapping {
                    s.spawn(|| {
                        let at: Vec<*mut c_void> = (0..256).map(|i| (a + i * PAGE) as *mut c_void).collect();
                        while Instant::now() < until {
                            assert_eq!(XMemMapPhysicalPagesScatter(at.as_ptr(), 256, pages.as_ptr()), 1);
                            assert_eq!(XMemMapPhysicalPagesScatter(at.as_ptr(), 256, std::ptr::null()), 1);
                            maps.fetch_add(512, Ordering::Relaxed);
                        }
                    });
                }
                for t in 0..24 {
                    let (pages, done, waited, worst) = (&pages, &done, &waited, &worst);
                    s.spawn(move || {
                        let mut i = 256 + t * 16;
                        while Instant::now() < until {
                            let page = &pages[i..=i];
                            i = if i == 256 + t * 16 + 15 { 256 + t * 16 } else { i + 1 };
                            let began = Instant::now();
                            assert!(pages_known(page, 0, PAGE));
                            let mut window = page_window(page, 0, PAGE).unwrap();
                            let looked = began.elapsed();
                            window.bytes().fill(t as u8);
                            let began = Instant::now();
                            pages_written(page, 0, PAGE);
                            let took = (looked + began.elapsed()).as_nanos() as u64;
                            waited.fetch_add(took, Ordering::Relaxed);
                            worst.fetch_max(took, Ordering::Relaxed);
                            done.fetch_add(1, Ordering::Relaxed);
                        }
                    });
                }
            });
            let n = done.load(Ordering::Relaxed).max(1);
            println!(
                "mapping {mapping}: {:.0} requests/s, {:.1} us of each on lookups and notices (worst {:.1} ms); {:.0} maps/s",
                n as f64 / 3.0,
                waited.load(Ordering::Relaxed) as f64 / n as f64 / 1e3,
                worst.load(Ordering::Relaxed) as f64 / 1e6,
                maps.load(Ordering::Relaxed) as f64 / 3.0
            );
        }
        assert_eq!(XMemFreePhysicalPages(1024, pages.as_ptr()), 1);
    }

    /// `n` pages of one new allocation.
    fn allocate(n: usize) -> Vec<usize> {
        let (mut pages, mut given) = (vec![0; n], n);
        assert_eq!(
            XMemAllocatePhysicalPages(0, &mut given, pages.as_mut_ptr()),
            1
        );
        assert_eq!(given, n);
        pages
    }

    /// The bytes of one page, through a view of our own.
    fn page_bytes(page: usize) -> Vec<u8> {
        let slice = page_table().pages.get(&page).cloned().expect("known page");
        View::map(&slice, 1).expect("mapped").bytes().to_vec()
    }

    #[test]
    fn runs_group_consecutive_pages_of_one_allocation() {
        let (a, b) = (allocate(3), allocate(1));
        let lengths = |pages: &[usize], offset, len| {
            runs(pages, offset, len).map(|r| r.iter().map(|&(_, n)| n).collect::<Vec<_>>())
        };
        assert_eq!(lengths(&a, 0, 3 * PAGE), Some(vec![3]));
        // Only the pages the bytes reach.
        assert_eq!(lengths(&a, PAGE + 5, 10), Some(vec![1]));
        assert_eq!(lengths(&a, PAGE - 1, 2), Some(vec![2]));
        assert_eq!(lengths(&a, 0, 0), Some(vec![]));
        // Out of order, or across allocations: one run each.
        assert_eq!(
            lengths(&[a[0], a[2], a[1]], 0, 3 * PAGE),
            Some(vec![1, 1, 1])
        );
        assert_eq!(lengths(&[a[1], a[2], b[0]], 0, 3 * PAGE), Some(vec![2, 1]));
        // A slice that follows on in another section starts a run.
        assert_eq!(lengths(&[b[0], a[1]], 0, 2 * PAGE), Some(vec![1, 1]));
        // Too few pages for the bytes, or an unknown one.
        assert_eq!(lengths(&a, 0, 3 * PAGE + 1), None);
        assert_eq!(lengths(&[a[0], 0x10], 0, 2 * PAGE), None);
        assert_eq!(lengths(&a, usize::MAX, 2), None);
        assert_eq!(XMemFreePhysicalPages(3, a.as_ptr()), 1);
        assert_eq!(XMemFreePhysicalPages(1, b.as_ptr()), 1);
    }

    #[test]
    fn writes_cross_runs_and_allocations() {
        let (a, b) = (allocate(2), allocate(1));
        let pages = [a[0], a[1], b[0]];
        let data: Vec<u8> = (0..2 * PAGE + 64).map(|i| (i * 7 % 251) as u8).collect();
        let offset = PAGE - 32;
        // Past the third page: the second run is too short.
        assert!(!write_physical(&pages, offset, &data));
        assert!(write_physical(&pages, offset, &data[..2 * PAGE]));
        let seen: Vec<u8> = pages.iter().flat_map(|&p| page_bytes(p)).collect();
        assert!(seen[..offset].iter().all(|&b| b == 0), "before the offset");
        assert_eq!(seen[offset..offset + 2 * PAGE], data[..2 * PAGE]);
        assert!(seen[offset + 2 * PAGE..].iter().all(|&b| b == 0), "after");
        assert!(
            !write_physical(&[a[0], 0x10], 0, &data[..PAGE + 1]),
            "unknown page"
        );
        assert_eq!(XMemFreePhysicalPages(2, a.as_ptr()), 1);
        assert_eq!(XMemFreePhysicalPages(1, b.as_ptr()), 1);
    }

    /// Pages say where the title has them mapped, byte for byte (after
    /// fork PR #571's test; its runs are whole pages).
    #[test]
    fn pages_say_where_they_are_mapped() {
        let pages = allocate(3);
        let reserve = |n: usize| {
            let at = XMemVirtualAlloc(std::ptr::null_mut(), n * PAGE, MEM_RESERVE | PAGES_64K, 0, PAGE_READWRITE);
            assert!(!at.is_null());
            at
        };
        // `b` keeps a page unmapped at either end, so that no run at `b`
        // ever touches one at `a`, wherever the host puts the two.
        let (a, b) = (reserve(3), reserve(4));
        assert!(shown_at(&pages, 0, 3 * PAGE).is_empty(), "mapped nowhere");
        // All three at `a`; the last two at `b`, from its second page on.
        assert_eq!(XMemMapPhysicalPages(a, 3, pages.as_ptr()), a);
        let second = b.wrapping_byte_add(PAGE);
        assert_eq!(XMemMapPhysicalPages(second, 2, pages[1..].as_ptr()), second);
        let (a, second) = (a as usize, second as usize);
        let sorted = |mut runs: Vec<(usize, usize)>| {
            runs.sort_unstable();
            runs
        };
        assert_eq!(shown_at(&pages, 0, PAGE), vec![(a, PAGE)]);
        // A request for part of a page names those bytes alone.
        assert_eq!(shown_at(&pages, 0x4000, 0x3000), vec![(a + 0x4000, 0x3000)]);
        // Across two pages, shown at two addresses each: one run at each.
        assert_eq!(
            shown_at(&pages, PAGE + 1, PAGE),
            sorted(vec![(a + PAGE + 1, PAGE), (second + 1, PAGE)])
        );
        // A page unmapped in the middle of a view: the rest still shows.
        let middle = (a + PAGE) as *mut c_void;
        assert_eq!(XMemMapPhysicalPages(middle, 1, std::ptr::null()), middle);
        assert_eq!(
            shown_at(&pages, 0, 3 * PAGE),
            sorted(vec![(a, PAGE), (a + 2 * PAGE, PAGE), (second, 2 * PAGE)])
        );
        // Too few pages for the bytes: nothing (the write fails too).
        assert!(shown_at(&pages, 0, 3 * PAGE + 1).is_empty());
        for (at, n) in [(a, 3), (second, 2)] {
            let at = at as *mut c_void;
            assert_eq!(XMemMapPhysicalPages(at, n, std::ptr::null()), at);
        }
        assert!(shown_at(&pages, 0, 3 * PAGE).is_empty());
        assert_eq!(XMemFreePhysicalPages(3, pages.as_ptr()), 1);
    }

    #[test]
    fn mapping_is_busy_from_a_quarter_of_the_time_to_a_twentieth() {
        let ms = std::time::Duration::from_millis;
        assert!(!busy_after(false, ms(60), ms(250)) && busy_after(false, ms(70), ms(250)));
        assert!(busy_after(true, ms(15), ms(250)) && !busy_after(true, ms(12), ms(250)));
        // A window without a call, then one short one.
        assert!(!busy_after(true, ms(5), ms(4000)));
    }

    #[test]
    fn page_windows_cover_one_run_in_place() {
        let (a, b) = (allocate(3), allocate(1));
        let mut window = page_window(&a, PAGE + 3, PAGE).expect("one run");
        assert_eq!(window.bytes().len(), PAGE);
        window.bytes().fill(0x5a);
        drop(window);
        let (second, third) = (page_bytes(a[1]), page_bytes(a[2]));
        assert!(second[..3].iter().all(|&b| b == 0));
        assert!(second[3..].iter().all(|&b| b == 0x5a));
        assert!(third[..3].iter().all(|&b| b == 0x5a));
        assert!(third[3..].iter().all(|&b| b == 0));
        // Several runs, or an unknown page: no window.
        assert!(page_window(&[a[0], b[0]], 0, PAGE + 1).is_none());
        assert!(page_window(&[a[1], a[0]], 0, PAGE + 1).is_none());
        assert!(page_window(&[0x10], 0, 1).is_none());
        // One page of several is still one run.
        assert!(page_window(&[a[0], b[0]], 0, PAGE).is_some());
        assert_eq!(XMemFreePhysicalPages(3, a.as_ptr()), 1);
        assert_eq!(XMemFreePhysicalPages(1, b.as_ptr()), 1);
    }
}
