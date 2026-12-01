#[test]
fn write_states_stand_alone_when_asked() {
    use super::{legal_for, write_alone_with};
    // Copy source with copy destination (console: copies inside one
    // subresource): kept as is by default, the write alone when asked.
    assert_eq!(write_alone_with(0xc00, false), 0xc00);
    assert_eq!(write_alone_with(0xc00, true), 0x400);
    // Read-only combinations and single states are never changed.
    assert_eq!(write_alone_with(0x20 | 0x40 | 0x80, true), 0xe0);
    assert_eq!(write_alone_with(0x8, true), 0x8);
    assert_eq!(write_alone_with(0, true), 0);
    // A forbidden write is dropped first, so the reads stay
    // (render target on a texture without the flag).
    assert_eq!(legal_for(0, 0x4 | 0x80), 0x80);
}

#[test]
fn ballast_parses_and_splits() {
    assert_eq!(super::ballast_from(None), None);
    assert_eq!(super::ballast_from(Some("0")), None);
    assert_eq!(super::ballast_from(Some("x")), None);
    assert_eq!(super::ballast_from(Some(" 8192 ")), Some(8192));
    let c = super::ballast_chunks(8192);
    assert_eq!((c.len(), c.iter().sum::<u64>()), (32, 8192));
    assert_eq!(super::ballast_chunks(300), vec![256, 44]);
    assert!(super::ballast_chunks(100) == vec![100]);
}

use super::{SPARE_BIG, SPARE_KEPT, SPARE_MOST, Spare, spare_limit, upload_alloc_size};

#[test]
fn spare_limit_honors_big_pool_on_limited_hosts_and_explicit_override() {
    assert_eq!(spare_limit(None, true, false, false), SPARE_KEPT);
    assert_eq!(spare_limit(None, true, true, true), SPARE_BIG);
    assert_eq!(spare_limit(None, true, true, false), SPARE_MOST);
    assert_eq!(spare_limit(Some(64), true, true, true), 64 << 20);
}

#[test]
fn spare_trim_to_keeps_newest_entries_up_to_floor() {
    let mut s = Spare::new();
    assert!(s.give(1, 30, 100).is_none());
    assert!(s.give(2, 40, 100).is_none());
    assert!(s.give(3, 25, 100).is_none());
    assert_eq!(s.trim_to(65), vec![(1, 30)]);
    assert_eq!(s.bytes, 65);
    assert_eq!(s.take(25), Some(3));
    assert_eq!(s.take(40), Some(2));
    assert_eq!(s.bytes, 0);
}

#[test]
fn upload_alloc_size_rounds_to_power_of_two_and_megabytes() {
    assert_eq!(upload_alloc_size(1), 4096);
    assert_eq!(upload_alloc_size(4096), 4096);
    assert_eq!(upload_alloc_size(4097), 8192);
    assert_eq!(upload_alloc_size(512 << 10), 512 << 10);
    assert_eq!(upload_alloc_size((1 << 20) + 1), 2 << 20);
}

/// (UP #3379's test.) A list keeps an object once until its reset when
/// asked to; every time when not.
#[test]
fn keep_once_keeps_an_object_once_until_the_reset() {
    let Some(host) = super::host() else { return };
    let list = host.new_list().unwrap();
    let (a, _) = host.upload_buffer(256).unwrap();
    let (b, _) = host.upload_buffer(256).unwrap();
    for _ in 0..100 {
        list.keep_as(&a, true);
    }
    assert_eq!(list.deferred().kept.len(), 1);
    list.keep_as(&b, true);
    assert_eq!(list.deferred().kept.len(), 2);
    list.close();
    host.execute(&[&list]);
    list.reset();
    assert!(list.deferred().kept.is_empty() && list.deferred().kept_once.is_empty());
    list.keep_as(&a, true);
    list.keep_as(&a, false);
    list.keep_as(&a, false);
    assert_eq!(list.deferred().kept.len(), 3, "off: kept every time, as before");
    list.close();
}

/// (avatarmanz PR #474.) A list whose submission has landed holds no
/// scratch chunks until its reset: they go to the spare pool; the next
/// list and the list itself after its reset still get scratch.
#[test]
fn a_landed_list_gives_its_scratch_back_before_its_reset() {
    let Some(host) = super::host() else { return };
    if !super::scratch_pool() || !super::scratch_at_landing() {
        return;
    }
    let list = host.new_list().unwrap();
    for _ in 0..3 {
        assert!(list.scratch(1 << 20).is_some());
    }
    assert!(!list.scratch.lock().unwrap().chunks.is_empty());
    list.close();
    host.execute(&[&list]);
    list.release_scratch();
    {
        let s = list.scratch.lock().unwrap();
        assert!(s.chunks.is_empty(), "a landed list kept {} chunks", s.chunks.len());
        assert_eq!((s.current, s.used), (0, 0));
    }
    let next = host.new_list().unwrap();
    assert!(next.scratch(1 << 20).is_some());
    next.close();
    list.reset();
    assert!(list.scratch(256).is_some());
    list.close();
}

/// A list of ours is found by its name, with the debug layer's note or not.
#[cfg(feature = "diagnostics")]
#[test]
fn a_list_is_found_by_the_number_in_its_name() {
    assert_eq!(super::list_number("victory host list 7"), Some(7));
    assert_eq!(super::list_number("victory host list 158 (debug layer indirect)"), Some(158));
    assert_eq!(super::list_number("victory host list 7x"), None);
    assert_eq!(super::list_number("victory host list 7 x"), None);
    assert_eq!(super::list_number("another list 7"), None);
    assert_eq!(super::list_number(""), None);
}

/// What is there of a range some of whose pages are not: those bytes,
/// counted, and zeros for the rest, whatever the buffer held.
#[test]
fn what_is_there_is_read_and_the_rest_is_zeros() {
    use windows_sys::Win32::System::Memory::*;
    const SIZE: usize = 0x8_0000;
    // SAFETY: a reservation of ours; only committed pages are written.
    unsafe {
        let at = VirtualAlloc(std::ptr::null(), SIZE, MEM_RESERVE, PAGE_NOACCESS).cast::<u8>();
        assert!(!at.is_null());
        // 0-0x1_1000 and 0x3_0000-0x4_0000 are there.
        for (from, len) in [(0, 0x1_1000), (0x3_0000, 0x1_0000)] {
            assert!(!VirtualAlloc(at.add(from).cast(), len, MEM_COMMIT, PAGE_READWRITE).is_null());
            at.add(from).write_bytes(0x5a, len);
        }
        // From an address inside a page, as textures are packed.
        let mut out = vec![0x77u8; SIZE - 0x300];
        assert_eq!(super::read_there(at.add(0x300), &mut out), 0x1_1000 - 0x300 + 0x1_0000);
        for (i, &b) in out.iter().enumerate() {
            let from = i + 0x300;
            let there = from < 0x1_1000 || (0x3_0000..0x4_0000).contains(&from);
            assert_eq!(b, if there { 0x5a } else { 0 }, "byte {from:#x}");
        }
        // All there: one read.
        let mut out = vec![0x77u8; 0x1_0000];
        assert_eq!(super::read_there(at.add(0x1000), &mut out), 0x1_0000);
        assert!(out.iter().all(|&b| b == 0x5a));
        // Nothing there.
        let mut out = vec![0x77u8; 0x1_0000];
        assert_eq!(super::read_there(at.add(0x5_0000), &mut out), 0);
        assert!(out.iter().all(|&b| b == 0));
        assert_ne!(VirtualFree(at.cast(), 0, MEM_RELEASE), 0);
    }
}

/// mem5 (#47): zeroing only the gaps and then reading the runs gives
/// the same bytes as the old zero-everything-first, for runs that cover
/// a buffer in part (gaps over memory that is there and holds data,
/// runs over pages that are not there, touching and lone runs), from a
/// buffer full of other bytes.
#[test]
fn gaps_only_zeroing_equals_zeroing_everything_first() {
    use windows_sys::Win32::System::Memory::*;
    const SIZE: usize = 0x8_0000;
    // SAFETY: a reservation of ours; only committed pages are written.
    unsafe {
        let at = VirtualAlloc(std::ptr::null(), SIZE, MEM_RESERVE, PAGE_NOACCESS).cast::<u8>();
        assert!(!at.is_null());
        for (from, len) in [(0, 0x2_1000), (0x3_0000, 0x1_0000), (0x6_0000, 0x2_0000)] {
            assert!(!VirtualAlloc(at.add(from).cast(), len, MEM_COMMIT, PAGE_READWRITE).is_null());
            for i in 0..len {
                at.add(from + i).write((from + i) as u8 | 1);
            }
        }
        let start = at as usize + 0x300;
        let len = SIZE - 0x300 - 0x500;
        let r = |from: usize, n: usize| (start + from, n);
        let cases: Vec<Vec<(usize, usize)>> = vec![
            vec![(start, len)],
            vec![r(0, 0x100)],
            vec![r(0x40, 0x1_0000), r(0x1_0040, 0x800), r(0x2_8000, 0x1_4000)],
            vec![r(0x1000, 0x2000), r(0x5_0000, 0x1_8000), r(len - 0x10, 0x10)],
            vec![r(0x2_f000, 0x3000), r(0x7_0000, len - 0x7_0000)],
            vec![],
        ];
        for runs in cases {
            let mut old = vec![0xa5u8; len];
            old.fill(0);
            let got_old = super::read_runs(&mut old, start, runs.clone());
            let mut new = vec![0xa5u8; len];
            super::zero_between(&mut new, start, &runs);
            let got_new = super::read_runs(&mut new, start, runs.clone());
            assert_eq!(got_old, got_new, "{runs:x?}");
            assert!(old == new, "bytes differ for runs {runs:x?}");
        }
        assert_ne!(VirtualFree(at.cast(), 0, MEM_RELEASE), 0);
    }
}

/// Only what lies between, before and after the runs is zeroed.
#[test]
fn only_bytes_outside_the_runs_are_zeroed() {
    let mut dst = [7u8; 16];
    super::zero_between(&mut dst, 100, &[(102, 3), (104, 2), (110, 4)]);
    assert_eq!(dst, [0, 0, 7, 7, 7, 7, 0, 0, 0, 0, 7, 7, 7, 7, 0, 0]);
    let mut dst = [7u8; 4];
    super::zero_between(&mut dst, 100, &[(100, 4)]);
    assert_eq!(dst, [7; 4]);
    super::zero_between(&mut dst, 100, &[]);
    assert_eq!(dst, [0; 4]);
}

/// Zeros for a title destination that went meanwhile are no fault.
#[test]
fn zeros_where_nothing_is_are_lost() {
    use windows_sys::Win32::System::Memory::*;
    // SAFETY: a reservation of ours, its first page committed.
    unsafe {
        let at = VirtualAlloc(std::ptr::null(), 1 << 16, MEM_RESERVE, PAGE_NOACCESS).cast::<u8>();
        assert!(!VirtualAlloc(at.cast(), 4096, MEM_COMMIT, PAGE_READWRITE).is_null());
        at.write_bytes(7, 4096);
        super::zero(at, 4096);
        assert!(std::slice::from_raw_parts(at, 4096).iter().all(|&b| b == 0));
        super::zero(at.add(4096), 4096);
        VirtualFree(at.cast(), 0, MEM_RELEASE);
    }
}

#[test]
fn sparse_copies_preserve_islands_and_observe_remaps() {
    use windows_sys::Win32::System::Memory::*;
    const N: usize = 5 << 16;
    // SAFETY: we reserve a private region, commit selected pages inside it,
    // and only directly access the pages while they are writable.
    unsafe {
        let base = VirtualAlloc(std::ptr::null(), N, MEM_RESERVE, PAGE_NOACCESS).cast::<u8>();
        assert!(!base.is_null());
        let mut expected = vec![0; N];
        for (offset, value) in [(0, 9), (2 << 16, 37), (N - 4096, 85)] {
            let at = base.add(offset);
            assert_eq!(VirtualAlloc(at.cast(), 4096, MEM_COMMIT, PAGE_READWRITE), at.cast());
            at.write_bytes(value, 4096);
            expected[offset..offset + 4096].fill(value);
        }
        for remap in [false, true] {
            if remap {
                let mut old = 0;
                assert_ne!(VirtualProtect(base.cast(), 4096, PAGE_NOACCESS, &mut old), 0);
                expected[..4096].fill(0);
                let at = base.add(1 << 16);
                assert_eq!(VirtualAlloc(at.cast(), 4096, MEM_COMMIT, PAGE_READWRITE), at.cast());
                at.write_bytes(0xc7, 4096);
                expected[1 << 16..(1 << 16) + 4096].fill(0xc7);
            }
            let mut out = vec![0xee; N];
            super::copy_mapped(out.as_mut_ptr().add(27), base.add(27), N - 54, false);
            assert_eq!(out[27..N - 27], expected[27..N - 27]);
            assert!(out[..27].iter().chain(&out[N - 27..]).all(|&v| v == 0xee));
        }
        assert_ne!(VirtualFree(base.cast(), 0, MEM_RELEASE), 0);
    }
}

use super::*;

#[test]
fn warp_adapter_accepts_only_software() {
    // This probes DXGI without creating a D3D12 device or running a title.
    // SAFETY: plain DXGI adapter queries.
    let raw = unsafe {
        let Ok(factory) = CreateDXGIFactory2::<IDXGIFactory4>(DXGI_CREATE_FACTORY_FLAGS(0))
        else {
            return;
        };
        factory.EnumWarpAdapter::<IDXGIAdapter>()
    };
    let Ok(raw) = raw else { return };
    // SAFETY: EnumWarpAdapter returns a DXGI adapter, which implements
    // IDXGIAdapter1; `raw` owns that interface.
    let desc = unsafe { raw.cast::<IDXGIAdapter1>().unwrap().GetDesc1().unwrap() };
    eprintln!(
        "EnumWarpAdapter: vendor={:#x}, flags={:#x}",
        desc.VendorId, desc.Flags
    );
    assert_eq!(
        warp_adapter().is_ok(),
        desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0,
    );
}
