//! `VICTORY_OTHER_COUNT=1` (default off): the live bytes of the buffers we make
//! in the PC's memory shared with the card, by who asked for them, against
//! what DXGI says this process uses there.
//!
//! Why: the memory line's "other" is what is left after taking away the parts
//! it can name, and those parts overlap or miss things (staging counts the
//! pieces in use, not the blocks that hold them; "made since the start" is
//! never taken down again). It cannot say who holds the memory.
//!
//! Every buffer of [`crate::host::Host::upload_buffer`] and
//! `Host::shared_buffer` (and the title prewarm's) is counted once, at the
//! size the device allocates for it, and taken off exactly once: when the
//! object of ours attached to it as private data is released, which is when
//! the resource itself goes. A buffer resting in a pool stays counted; a
//! piece inside a block is never counted on its own (a heap of title buffers'
//! copies is counted whole, until the heap goes). The class is the file that
//! asked.
//!
//! The line (with the memory line, and after an allocation failure):
//! `non-local X MB = our live buffers Y MB (...) + unexplained Z MB`, where
//! `Z = X - Y` keeps its sign. Not counted, so inside Z: read-backs, imported
//! title heaps, default heaps, descriptor and query heaps, allocators,
//! pipelines, the swap chain, buffers made outside the two functions, the
//! driver's own. A buffer whose private data could not be set is listed apart
//! as made, an upper bound: nothing takes it off again.
//!
//! Off, nothing is attached, counted or printed.

use std::ffi::c_void;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use windows::Win32::Graphics::Direct3D12::{ID3D12Device, ID3D12Heap, ID3D12Object, ID3D12Resource};
use windows::core::{GUID, HRESULT, IUnknown, Interface};

/// Who asked for a buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Class {
    Windows,
    TitleBuffers,
    StagingBlocks,
    TextureStaging,
    Sends,
    Host,
    Other,
}

const CLASSES: usize = 7;
const NAMES: [&str; CLASSES] =
    ["windows", "title buffers", "staging blocks", "texture staging", "submission sends", "host.rs (list scratch, list uploads, fetches)", "other"];

/// Live bytes and buffers by class; and those made without a way to take them
/// off again.
pub(crate) struct Counts {
    live: [[AtomicU64; 2]; CLASSES],
    unhooked: [AtomicU64; 2],
}

impl Counts {
    pub(crate) const fn new() -> Counts {
        Counts { live: [const { [const { AtomicU64::new(0) }; 2] }; CLASSES], unhooked: [const { AtomicU64::new(0) }; 2] }
    }

    fn live(&self) -> [[u64; 2]; CLASSES] {
        std::array::from_fn(|c| std::array::from_fn(|i| self.live[c][i].load(Ordering::Relaxed)))
    }
}

static COUNTS: Counts = Counts::new();

victory_core::launch_var!("VICTORY_OTHER_COUNT", "0", "Who holds the memory shared with the card is counted and said (1)");

/// `VICTORY_OTHER_COUNT=1`, read once.
pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("VICTORY_OTHER_COUNT").is_ok_and(|v| v.trim() == "1"))
}

/// The class of a buffer asked for in `file` (a `Location`'s).
fn class_of(file: &str) -> Class {
    let file = file.replace('\\', "/");
    let is = |end: &str| file.ends_with(end);
    if is("src/shadow.rs") || file.contains("src/shadow/") {
        Class::Windows
    } else if is("host/title_stock.rs") {
        Class::TitleBuffers
    } else if is("src/pool.rs") {
        Class::StagingBlocks
    } else if is("src/texture.rs") {
        Class::TextureStaging
    } else if is("host/send.rs") {
        Class::Sends
    } else if is("src/host.rs") {
        Class::Host
    } else {
        Class::Other
    }
}

/// Our private data on a resource: a COM object with nothing but its count.
#[repr(C)]
struct Mark {
    methods: &'static [*const (); 3],
    references: AtomicU32,
    class: usize,
    bytes: u64,
    /// Added to the live count (and so to be taken off at the last release).
    counted: AtomicBool,
    counts: &'static Counts,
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
    unsafe { (*this.cast::<Mark>()).references.fetch_add(1, Ordering::Relaxed) + 1 }
}

unsafe extern "system" fn release(this: *mut c_void) -> u32 {
    // SAFETY: as above; the last reference frees the box it was made as.
    unsafe {
        let left = (*this.cast::<Mark>()).references.fetch_sub(1, Ordering::AcqRel) - 1;
        if left == 0 {
            let mark = Box::from_raw(this.cast::<Mark>());
            if mark.counted.load(Ordering::Acquire) {
                mark.counts.live[mark.class][0].fetch_sub(mark.bytes, Ordering::Relaxed);
                mark.counts.live[mark.class][1].fetch_sub(1, Ordering::Relaxed);
            }
        }
        left
    }
}

/// Counts `bytes` of `class` until the object `attach` is handed (and keeps a
/// reference to) is released; if `attach` fails, as made without a hook.
fn record(counts: &'static Counts, class: Class, bytes: u64, attach: impl FnOnce(&IUnknown) -> bool) {
    let mark = Box::into_raw(Box::new(Mark {
        methods: &METHODS.0,
        references: AtomicU32::new(1),
        class: class as usize,
        bytes,
        counted: AtomicBool::new(false),
        counts,
    }));
    // SAFETY: a COM object of ours with one reference, which dropping
    // `object` gives up.
    let object = unsafe { IUnknown::from_raw(mark.cast()) };
    if attach(&object) {
        counts.live[class as usize][0].fetch_add(bytes, Ordering::Relaxed);
        counts.live[class as usize][1].fetch_add(1, Ordering::Relaxed);
        // SAFETY: alive: our own reference is still held.
        unsafe { (*mark).counted.store(true, Ordering::Release) };
    } else {
        counts.unhooked[0].fetch_add(bytes, Ordering::Relaxed);
        counts.unhooked[1].fetch_add(1, Ordering::Relaxed);
    }
    drop(object);
}

/// What the device allocates for `resource` (`size` bytes asked), up to
/// 64 KiB where it does not say.
fn allocated(device: &ID3D12Device, resource: &ID3D12Resource, size: u64) -> u64 {
    // SAFETY: plain queries on a live resource.
    let info = unsafe {
        let desc = resource.GetDesc();
        device.GetResourceAllocationInfo(0, &[desc])
    };
    match info.SizeInBytes {
        0 | u64::MAX => size.max(1).next_multiple_of(64 << 10),
        n => n,
    }
}

/// A heap of `bytes` of the shared memory was made (nothing with the switch
/// off): counted until the heap itself goes. What is placed in it is not
/// counted.
pub(crate) fn made_heap(heap: &ID3D12Heap, class: Class, bytes: u64) {
    if on() {
        watch_object(&COUNTS, heap.cast::<ID3D12Object>(), class, bytes);
    }
}

/// Attaches the count of `bytes` to `object`.
fn watch_object(counts: &'static Counts, object: windows::core::Result<ID3D12Object>, class: Class, bytes: u64) {
    const KEY: GUID = GUID::from_u128(0x6f1b0a3e_4a51_4f0e_9f3a_2b6c7d1e8a55);
    record(counts, class, bytes, |mark| {
        let Ok(object) = object else { return false };
        // SAFETY: the object takes its own reference to the mark.
        unsafe { object.SetPrivateDataInterface(&KEY, mark) }.is_ok()
    });
}

/// Attaches the count to `resource`.
fn watch(counts: &'static Counts, device: &ID3D12Device, resource: &ID3D12Resource, class: Class, size: u64) {
    let bytes = allocated(device, resource, size);
    watch_object(counts, resource.cast::<ID3D12Object>(), class, bytes);
}

/// A buffer of `size` bytes was made for `caller` (nothing with the switch off).
pub(crate) fn made(device: &ID3D12Device, resource: &ID3D12Resource, caller: &std::panic::Location<'_>, size: u64) {
    if on() {
        watch(&COUNTS, device, resource, class_of(caller.file()), size);
    }
}

/// [`made`] for a buffer whose class is known without a caller.
pub(crate) fn made_as(device: &ID3D12Device, resource: &ID3D12Resource, class: Class, size: u64) {
    if on() {
        watch(&COUNTS, device, resource, class, size);
    }
}

/// The line's text for `nonlocal` bytes in use by DXGI's count.
fn text(counts: &Counts, nonlocal: u64) -> String {
    use std::fmt::Write;
    const MB: u64 = 1 << 20;
    let live = counts.live();
    let bytes: u64 = live.iter().map(|c| c[0]).sum();
    let buffers: u64 = live.iter().map(|c| c[1]).sum();
    let unexplained = (i128::from(nonlocal) - i128::from(bytes)) / i128::from(MB);
    let mut out = format!(
        "non-local memory (VICTORY_OTHER_COUNT=1): non-local {} MB = our live buffers {} MB ({buffers} buffers:",
        nonlocal / MB,
        bytes / MB,
    );
    for (name, [b, n]) in NAMES.iter().zip(live) {
        let _ = write!(out, " {name} {} MB ({n}),", b / MB);
    }
    out.pop();
    let _ = write!(
        out,
        ") + unexplained {unexplained} MB{}; made without a hook (upper bound, not in the live sum) {} MB ({})",
        if unexplained < 0 { " NEGATIVE" } else { "" },
        counts.unhooked[0].load(Ordering::Relaxed) / MB,
        counts.unhooked[1].load(Ordering::Relaxed),
    );
    out
}

/// The line, given DXGI's non-local use; `None` with the switch off.
pub(crate) fn line(nonlocal: Option<u64>) -> Option<String> {
    if !on() {
        return None;
    }
    Some(match nonlocal {
        Some(used) => text(&COUNTS, used),
        None => format!("{} (DXGI's non-local use unknown)", text(&COUNTS, 0)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const MB: u64 = 1 << 20;

    fn counts() -> &'static Counts {
        Box::leak(Box::new(Counts::new()))
    }

    #[test]
    fn a_buffer_is_counted_until_its_last_holder_lets_go() {
        let counts = counts();
        let mut resource = None;
        record(counts, Class::Windows, 3 * MB, |mark| {
            resource = Some(mark.clone());
            true
        });
        assert_eq!(counts.live()[Class::Windows as usize], [3 * MB, 1]);
        // Another holder (a pool, a clone): still counted once, and off once.
        let holder = resource.as_ref().unwrap().clone();
        drop(resource.take());
        assert_eq!(counts.live()[Class::Windows as usize], [3 * MB, 1]);
        drop(holder);
        assert_eq!(counts.live()[Class::Windows as usize], [0, 0]);
    }

    #[test]
    fn a_failed_hook_is_listed_apart_and_takes_nothing_off() {
        let counts = counts();
        record(counts, Class::Sends, 8 * MB, |_| false);
        assert_eq!(counts.live()[Class::Sends as usize], [0, 0]);
        let line = text(counts, 10 * MB);
        assert!(line.contains("our live buffers 0 MB (0 buffers:"), "{line}");
        assert!(line.contains("upper bound, not in the live sum) 8 MB (1)"), "{line}");
        // A hook that takes a reference and gives it back at once holds
        // nothing: counted and taken off, not left below nothing.
        record(counts, Class::Sends, MB, |mark| {
            drop(mark.clone());
            true
        });
        assert_eq!(counts.live()[Class::Sends as usize], [0, 0]);
    }

    #[test]
    fn the_unexplained_part_keeps_its_sign() {
        let counts = counts();
        let mut kept = Vec::new();
        for (class, mb) in [(Class::Windows, 300), (Class::TitleBuffers, 20), (Class::Host, 5)] {
            record(counts, class, mb * MB, |mark| {
                kept.push(mark.clone());
                true
            });
        }
        let line = text(counts, 1000 * MB);
        assert!(line.contains("non-local 1000 MB = our live buffers 325 MB (3 buffers: windows 300 MB (1), title buffers 20 MB (1),"), "{line}");
        assert!(line.contains("+ unexplained 675 MB;"), "{line}");
        let line = text(counts, 100 * MB);
        assert!(line.contains("+ unexplained -225 MB NEGATIVE;"), "{line}");
    }

    #[test]
    fn the_class_is_the_file_that_asked() {
        for (file, class) in [
            ("crates\\victory-gpu\\src\\shadow.rs", Class::Windows),
            ("crates/victory-gpu/src/host/title_stock.rs", Class::TitleBuffers),
            ("crates\\victory-gpu\\src\\pool.rs", Class::StagingBlocks),
            ("crates\\victory-gpu\\src\\texture.rs", Class::TextureStaging),
            ("crates\\victory-gpu\\src\\host\\send.rs", Class::Sends),
            ("crates\\victory-gpu\\src\\host.rs", Class::Host),
            ("crates\\victory-gpu\\src\\descriptor\\host.rs", Class::Other),
            ("crates\\victory-gpu\\src\\memory.rs", Class::Other),
        ] {
            assert_eq!(class_of(file), class, "{file}");
        }
    }

    /// A real resource of a software device: the hook is set, the size is the
    /// device's, and the count goes when the resource does.
    #[test]
    fn a_resource_takes_its_count_with_it() {
        use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_11_0;
        use windows::Win32::Graphics::Direct3D12::*;
        use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;
        use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIAdapter, IDXGIFactory4};
        // SAFETY: plain creation of a software adapter, device and buffer.
        let (device, buffer) = unsafe {
            let factory: IDXGIFactory4 = CreateDXGIFactory1().expect("a factory");
            let warp: IDXGIAdapter = factory.EnumWarpAdapter().expect("the software adapter");
            let mut device: Option<ID3D12Device> = None;
            D3D12CreateDevice(&warp, D3D_FEATURE_LEVEL_11_0, &mut device).expect("a device");
            let device = device.expect("a device");
            let heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_UPLOAD, ..Default::default() };
            let desc = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                Width: 100_000,
                Height: 1,
                DepthOrArraySize: 1,
                MipLevels: 1,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                ..Default::default()
            };
            let mut buffer: Option<ID3D12Resource> = None;
            device
                .CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, D3D12_RESOURCE_STATE_GENERIC_READ, None, &mut buffer)
                .expect("an upload buffer");
            (device, buffer.expect("an upload buffer"))
        };
        let counts = counts();
        watch(counts, &device, &buffer, Class::StagingBlocks, 100_000);
        // 100,000 bytes take two 64 KiB units.
        assert_eq!(counts.live()[Class::StagingBlocks as usize], [128 << 10, 1]);
        let clone = buffer.clone();
        drop(buffer);
        assert_eq!(counts.live()[Class::StagingBlocks as usize], [128 << 10, 1]);
        drop(clone);
        assert_eq!(counts.live()[Class::StagingBlocks as usize], [0, 0]);
        assert_eq!(counts.unhooked[1].load(Ordering::Relaxed), 0);
    }
}
