//! What this PC has, read once at start, no network: the high-performance
//! graphics adapter's DXGI description (name, maker, its own memory),
//! installed RAM, physical cores and logical processors (and, for a hybrid
//! Intel CPU, how many of the cores are performance and how many efficiency
//! cores), the Windows build.
//! Anything not found stays 0 / empty (the preset pick then uses the default).

use mangrove::presets::{Hw, hybrid_split, maker, parse_snapshot_hw};
use std::ffi::c_void;
use std::ptr::null_mut;
use windows_sys::Win32::System::SystemInformation::{
    GROUP_AFFINITY, GetLogicalProcessorInformationEx, GetPhysicallyInstalledSystemMemory, GlobalMemoryStatusEx,
    MEMORYSTATUSEX, OSVERSIONINFOW, RelationProcessorCore,
};
use windows_sys::core::GUID;

// dxgi.dll and ntdll.dll are system DLLs; imported by name like windows-sys does.
#[link(name = "dxgi.dll", kind = "raw-dylib", modifiers = "+verbatim")]
unsafe extern "system" {
    fn CreateDXGIFactory1(riid: *const GUID, factory: *mut *mut c_void) -> i32;
}
#[link(name = "ntdll.dll", kind = "raw-dylib", modifiers = "+verbatim")]
unsafe extern "system" {
    fn RtlGetVersion(info: *mut OSVERSIONINFOW) -> i32;
}

const IID_IDXGI_FACTORY1: GUID = GUID::from_u128(0x770aae78_f26f_4dba_a829_253c83d1b387);
const IID_IDXGI_FACTORY6: GUID = GUID::from_u128(0xc1b6694f_ff09_44a9_b03c_77900a0a1d17);
const IID_IDXGI_ADAPTER1: GUID = GUID::from_u128(0x29038f61_3839_4626_91fd_086879011a05);
const DXGI_GPU_PREFERENCE_HIGH_PERFORMANCE: i32 = 2;
const DXGI_ADAPTER_FLAG_SOFTWARE: u32 = 2;
// Vtable slots: IUnknown 0-2, IDXGIObject 3-6, IDXGIFactory 7-11,
// IDXGIFactory1 12-13 (EnumAdapters1 = 12), IDXGIFactory2 14-24, 3: 25,
// 4: 26-27, 5: 28, IDXGIFactory6 29 (EnumAdapterByGpuPreference).
// IDXGIAdapter 7-9, IDXGIAdapter1 10 (GetDesc1).
const RELEASE: usize = 2;
const ENUM_ADAPTERS1: usize = 12;
const ENUM_BY_PREFERENCE: usize = 29;
const GET_DESC1: usize = 10;

#[repr(C)]
struct AdapterDesc1 {
    description: [u16; 128],
    vendor_id: u32,
    device_id: u32,
    sub_sys_id: u32,
    revision: u32,
    dedicated_video_memory: usize,
    dedicated_system_memory: usize,
    shared_system_memory: usize,
    luid_low: u32,
    luid_high: i32,
    flags: u32,
}

/// Slot `i` of a COM object's vtable as the function type `F`.
///
/// # Safety
/// `obj` is a live COM object whose vtable has slot `i` of type `F`.
unsafe fn slot<F: Copy>(obj: *mut c_void, i: usize) -> F {
    // SAFETY: by the caller; the vtable is an array of function pointers.
    unsafe {
        let vtbl = *(obj as *const *const usize);
        std::mem::transmute_copy(&*vtbl.add(i))
    }
}

/// # Safety
/// `obj` is null or a live COM object this code owns one reference of.
unsafe fn release(obj: *mut c_void) {
    if !obj.is_null() {
        // SAFETY: slot 2 of every COM vtable is IUnknown::Release.
        unsafe { slot::<unsafe extern "system" fn(*mut c_void) -> u32>(obj, RELEASE)(obj) };
    }
}

/// # Safety
/// `adapter` is a live IDXGIAdapter1.
unsafe fn desc(adapter: *mut c_void) -> Option<AdapterDesc1> {
    let mut d: AdapterDesc1 = unsafe { std::mem::zeroed() };
    type GetDesc1 = unsafe extern "system" fn(*mut c_void, *mut AdapterDesc1) -> i32;
    // SAFETY: slot 10 of IDXGIAdapter1 is GetDesc1.
    let hr = unsafe { slot::<GetDesc1>(adapter, GET_DESC1)(adapter, &mut d) };
    (hr >= 0).then_some(d)
}

/// The adapter Windows gives a game that asks for high performance, or (before
/// IDXGIFactory6) the hardware adapter with the most memory of its own.
fn card() -> Option<AdapterDesc1> {
    let mut factory = null_mut();
    // SAFETY: plain out-pointer call; the factory is released below.
    if unsafe { CreateDXGIFactory1(&IID_IDXGI_FACTORY1, &mut factory) } < 0 || factory.is_null() {
        return None;
    }
    let mut best: Option<AdapterDesc1> = None;
    let mut f6 = null_mut();
    type Qi = unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> i32;
    // SAFETY: slot 0 is QueryInterface.
    if unsafe { slot::<Qi>(factory, 0)(factory, &IID_IDXGI_FACTORY6, &mut f6) } >= 0 && !f6.is_null() {
        type ByPref = unsafe extern "system" fn(*mut c_void, u32, i32, *const GUID, *mut *mut c_void) -> i32;
        for i in 0..8u32 {
            let mut a = null_mut();
            // SAFETY: slot 29 of IDXGIFactory6 is EnumAdapterByGpuPreference.
            let hr = unsafe {
                slot::<ByPref>(f6, ENUM_BY_PREFERENCE)(f6, i, DXGI_GPU_PREFERENCE_HIGH_PERFORMANCE, &IID_IDXGI_ADAPTER1, &mut a)
            };
            if hr < 0 || a.is_null() {
                break;
            }
            // SAFETY: `a` is the adapter just returned; released right after.
            let d = unsafe { desc(a) };
            unsafe { release(a) };
            if let Some(d) = d
                && d.flags & DXGI_ADAPTER_FLAG_SOFTWARE == 0
            {
                best = Some(d);
                break;
            }
        }
        // SAFETY: the reference QueryInterface added.
        unsafe { release(f6) };
    }
    if best.is_none() {
        type Enum1 = unsafe extern "system" fn(*mut c_void, u32, *mut *mut c_void) -> i32;
        for i in 0..16u32 {
            let mut a = null_mut();
            // SAFETY: slot 12 of IDXGIFactory1 is EnumAdapters1.
            if unsafe { slot::<Enum1>(factory, ENUM_ADAPTERS1)(factory, i, &mut a) } < 0 || a.is_null() {
                break;
            }
            // SAFETY: as above.
            let d = unsafe { desc(a) };
            unsafe { release(a) };
            if let Some(d) = d
                && d.flags & DXGI_ADAPTER_FLAG_SOFTWARE == 0
                && best.as_ref().is_none_or(|b| d.dedicated_video_memory > b.dedicated_video_memory)
            {
                best = Some(d);
            }
        }
    }
    // SAFETY: the factory made above.
    unsafe { release(factory) };
    best
}

/// Installed RAM in MB (what the firmware reports), else the usable size.
fn ram_mb() -> u64 {
    let mut kb = 0u64;
    // SAFETY: out-pointer call.
    if unsafe { GetPhysicallyInstalledSystemMemory(&mut kb) } != 0 && kb > 0 {
        return kb / 1024;
    }
    let mut m: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    m.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
    // SAFETY: dwLength set as the call asks.
    if unsafe { GlobalMemoryStatusEx(&mut m) } == 0 {
        return 0;
    }
    m.ullTotalPhys >> 20
}

/// (physical cores, logical processors, performance cores, efficiency cores)
/// over all processor groups. The last two come from each core's
/// `EfficiencyClass` (the highest class is the performance cores, see
/// [`hybrid_split`]) and are 0, 0 for a CPU whose cores are all alike.
fn cores_threads() -> (u32, u32, u32, u32) {
    let mut len = 0u32;
    // SAFETY: size query with a null buffer.
    unsafe { GetLogicalProcessorInformationEx(RelationProcessorCore, null_mut(), &mut len) };
    if len == 0 {
        return (0, 0, 0, 0);
    }
    // u64 elements keep the records 8-byte aligned.
    let mut buf = vec![0u64; (len as usize).div_ceil(8)];
    let base = buf.as_mut_ptr() as *mut u8;
    // SAFETY: the buffer holds `len` bytes.
    if unsafe { GetLogicalProcessorInformationEx(RelationProcessorCore, base.cast(), &mut len) } == 0 {
        return (0, 0, 0, 0);
    }
    let (mut cores, mut threads) = (0u32, 0u32);
    let mut classes: Vec<u8> = Vec::new();
    let len = len as usize;
    let mut off = 0usize;
    // Records are as long as their own Size says (a core record is shorter
    // than the struct, whose union is sized for the largest kind): read the
    // 8-byte head first, then only the bytes the record has.
    while off + 8 <= len {
        // SAFETY: the 8-byte head (Relationship, Size) is inside the buffer.
        let (rel, size) = unsafe { (*(base.add(off) as *const i32), *(base.add(off + 4) as *const u32) as usize) };
        if size < 8 || off + size > len {
            break;
        }
        // Flags (u8), EfficiencyClass (u8), Reserved[20], GroupCount, then GroupMask (8-aligned) after the head.
        const CLASS_AT: usize = 8 + 1;
        const GROUP_COUNT_AT: usize = 8 + 22;
        const MASKS_AT: usize = 8 + 24;
        if rel == RelationProcessorCore && size >= MASKS_AT {
            cores += 1;
            // SAFETY: inside this record (checked against its Size).
            classes.push(unsafe { *base.add(off + CLASS_AT) });
            // SAFETY: inside this record (checked against its Size).
            let groups = unsafe { (base.add(off + GROUP_COUNT_AT) as *const u16).read_unaligned() } as usize;
            for g in 0..groups {
                let at = off + MASKS_AT + g * std::mem::size_of::<GROUP_AFFINITY>();
                if at + std::mem::size_of::<GROUP_AFFINITY>() > off + size {
                    break;
                }
                // SAFETY: checked to lie inside this record.
                let m: GROUP_AFFINITY = unsafe { (base.add(at) as *const GROUP_AFFINITY).read_unaligned() };
                threads += m.Mask.count_ones();
            }
        }
        off += size;
    }
    let (p, e) = hybrid_split(&classes);
    (cores, threads, p, e)
}

fn build() -> u32 {
    let mut v: OSVERSIONINFOW = unsafe { std::mem::zeroed() };
    v.dwOSVersionInfoSize = std::mem::size_of::<OSVERSIONINFOW>() as u32;
    // SAFETY: size field set; RtlGetVersion ignores the manifest (GetVersionEx does not).
    if unsafe { RtlGetVersion(&mut v) } < 0 { 0 } else { v.dwBuildNumber }
}

pub fn detect() -> Hw {
    let (cores, threads, p_cores, e_cores) = cores_threads();
    let mut hw = Hw { ram_mb: ram_mb(), cores, threads, build: build(), p_cores, e_cores, ..Default::default() };
    if let Some(d) = card() {
        let n = d.description.iter().position(|&c| c == 0).unwrap_or(d.description.len());
        hw.card = String::from_utf16_lossy(&d.description[..n]).trim().to_string();
        hw.maker = maker(d.vendor_id);
        hw.card_mb = (d.dedicated_video_memory as u64) >> 20;
    }
    hw
}

/// `--snapshot-hw <card GB>,<RAM GB>,<cores>,<threads>[,<P cores>,<E cores>[,<maker>]]`:
/// made-up hardware for a snapshot of another PC's choice
/// (see [`mangrove::presets::parse_snapshot_hw`]).
pub fn fake(spec: &str) -> Option<Hw> {
    parse_snapshot_hw(spec).map(|hw| Hw { build: build(), ..hw })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// This PC's CPU topology, whatever it is, is self-consistent.
    #[test]
    fn detected_topology_is_consistent() {
        let (cores, threads, p, e) = cores_threads();
        assert!(cores > 0 && threads >= cores, "{cores} cores, {threads} threads");
        assert!(p + e <= cores, "{p}P+{e}E of {cores} cores");
        // Either hybrid (both kinds present) or not (neither counted).
        assert_eq!(p == 0, e == 0, "{p}P+{e}E");
    }

    #[test]
    fn snapshot_spec_gets_the_build() {
        let h = fake("24,64,24,32,8,16,nvidia").unwrap();
        assert!(h.flagship());
        assert_eq!(h.build, build());
        assert!(fake("nonsense").is_none());
    }
}

