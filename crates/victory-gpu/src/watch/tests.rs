use super::*;
use windows_sys::Win32::System::Memory::{
    MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc, VirtualFree,
};
const MEM_WRITE_WATCH: u32 = 0x20_0000;

#[test]
fn a_block_with_a_smaller_mapping_opens_the_pages_that_exist() {
    use windows_sys::Win32::System::Memory::{PAGE_READONLY, VirtualProtect};
    // Two blocks reserved; only the first two 4 KiB pages of the first
    // are committed (read-only, as guarded): a protection change over the
    // whole block fails.
    // SAFETY: a fresh allocation, freed at the end.
    let base = unsafe { VirtualAlloc(std::ptr::null(), 2 * BLOCK, MEM_RESERVE, PAGE_READWRITE) } as usize;
    assert_ne!(base, 0);
    assert_eq!(base % BLOCK, 0);
    // SAFETY: inside our reservation.
    unsafe {
        assert!(!VirtualAlloc(base as _, 8192, MEM_COMMIT, PAGE_READWRITE).is_null());
        let mut old = 0;
        assert_ne!(VirtualProtect(base as _, 8192, PAGE_READONLY, &mut old), 0);
        assert_eq!(VirtualProtect(base as _, BLOCK, PAGE_READWRITE, &mut old), 0, "the whole block fails");
    }
    assert!(!writable(base));
    assert!(open_small_map(base / BLOCK));
    assert!(writable(base) && writable(base + 4096));
    // Nothing left to open.
    assert!(!open_small_map(base / BLOCK));
    // The counter only counts (other tests' faults share it: no exact
    // numbers here).
    assert!((0..8).all(|_| note_refault(base / BLOCK) >= 1));
    // SAFETY: ours.
    unsafe { VirtualFree(base as _, 0, MEM_RELEASE) };
}

#[test]
fn written_pages_are_reported_to_every_asker() {
    // SAFETY: a fresh write-watched allocation, freed at the end.
    let p = unsafe {
        VirtualAlloc(
            std::ptr::null(),
            4 * PAGE,
            MEM_RESERVE | MEM_COMMIT | MEM_WRITE_WATCH,
            PAGE_READWRITE,
        )
    } as usize;
    assert_ne!(p, 0);
    let (start, end) = (p, p + 4 * PAGE);
    // The journal may hold pages of another test's memory that was here.
    let (none, before) = writes(start, end, false).expect("watched");
    assert!(before.iter().all(|&(_, w)| w < none), "{before:?}");
    // SAFETY: committed pages of ours.
    unsafe { ((p + PAGE + 8) as *mut u8).write(1) };
    let (now, after) = writes(start, end, false).expect("watched");
    let new = |w: Vec<(usize, u64)>| w.into_iter().filter(|w| w.1 > none).collect::<Vec<_>>();
    assert_eq!(new(after), [(p / PAGE + 1, now)]);
    // Another asker after the kernel's bit was cleared still sees it.
    let (later, again) = writes(p + PAGE, p + 2 * PAGE, false).expect("watched");
    assert!(later > now);
    assert_eq!(new(again), [(p / PAGE + 1, now)]);
    let mut plain = vec![0u8; PAGE];
    assert!(
        writes(
            plain.as_mut_ptr() as usize,
            plain.as_ptr() as usize + PAGE,
            true
        )
        .is_none()
    );
    // SAFETY: our allocation.
    unsafe { VirtualFree(p as *mut _, 0, MEM_RELEASE) };
}

/// A kernel read into a guarded view block fails; opened first, it
/// lands and the block counts as written.
#[test]
fn kernel_reads_into_guarded_blocks_after_opening() {
    use std::io::{Read, Seek, Write};
    use windows_sys::Win32::System::Memory::{
        CreateFileMappingW, FILE_MAP_WRITE, MapViewOfFile, UnmapViewOfFile,
    };
    // SAFETY: a pagefile section of two blocks, mapped read-write.
    let view = unsafe {
        let section = CreateFileMappingW(
            -1isize as _,
            std::ptr::null(),
            PAGE_READWRITE,
            0,
            (2 * BLOCK) as u32,
            std::ptr::null(),
        );
        assert!(!section.is_null());
        MapViewOfFile(section, FILE_MAP_WRITE, 0, 0, 2 * BLOCK).Value as usize
    };
    assert_ne!(view, 0);
    assert!(guard(view, view + 2 * BLOCK).is_some()); // now read-only
    let mut file = tempfile::tempfile().unwrap();
    file.write_all(b"from the disk").unwrap();
    // `ReadFile` inside: the kernel writes the view.
    let read = |file: &mut std::fs::File| {
        file.rewind().unwrap();
        // SAFETY: 13 bytes of our view, nothing else refers to them.
        let into = unsafe { std::slice::from_raw_parts_mut((view + 100) as *mut u8, 13) };
        file.read(into).is_ok_and(|n| n == 13)
    };
    assert!(
        !read(&mut file),
        "the kernel does not fault into our handler"
    );
    writing(view + 100, 13);
    assert!(read(&mut file));
    // SAFETY: the bytes just read.
    let landed = unsafe { std::slice::from_raw_parts((view + 100) as *const u8, 13) };
    assert_eq!(landed, b"from the disk");
    assert_eq!(
        guard(view, view + 2 * BLOCK),
        Some((view / PAGE..view / PAGE + 1).collect())
    );
    // Before the view goes, as the runtime does: the address may be
    // another test's the moment it is free.
    title_memory_unmapping(view, 2 * BLOCK);
    // SAFETY: our view.
    unsafe {
        UnmapViewOfFile(
            windows_sys::Win32::System::Memory::MEMORY_MAPPED_VIEW_ADDRESS {
                Value: view as *mut _,
            },
        )
    };
}

/// With the protection changed outside the lock (`guard_outside`) the
/// answers are those of the change under it, and the blocks stand
/// read-only when the asking returns: a write faults, opens its block
/// and is told at the next asking; one written while a block is armed
/// and opened ([`writing`]) ends writable.
#[test]
fn guarding_outside_the_lock_answers_the_same() {
    use windows_sys::Win32::System::Memory::{
        CreateFileMappingW, FILE_MAP_WRITE, MapViewOfFile, UnmapViewOfFile,
    };
    for mode in [1u8, 2] {
        GUARD_OUTSIDE_TEST.store(mode, std::sync::atomic::Ordering::Relaxed);
        // SAFETY: a pagefile section of three blocks, mapped read-write.
        let view = unsafe {
            let section = CreateFileMappingW(
                -1isize as _,
                std::ptr::null(),
                PAGE_READWRITE,
                0,
                (3 * BLOCK) as u32,
                std::ptr::null(),
            );
            assert!(!section.is_null());
            MapViewOfFile(section, FILE_MAP_WRITE, 0, 0, 3 * BLOCK).Value as usize
        };
        assert_ne!(view, 0);
        let all: Vec<usize> = (view / PAGE..view / PAGE + 3).collect();
        assert_eq!(guard(view, view + 3 * BLOCK), Some(all.clone()), "mode {mode}");
        assert!(!writable(view) && !writable(view + 2 * BLOCK), "read-only on return, mode {mode}");
        assert!(guards().arming.range(view / BLOCK..view / BLOCK + 3).next().is_none());
        assert_eq!(guard(view, view + 3 * BLOCK), Some(Vec::new()), "nothing written since, mode {mode}");
        // A write faults and opens its block.
        // SAFETY: our view; the handler opens the block.
        unsafe { ((view + BLOCK + 8) as *mut u8).write(7) };
        assert!(writable(view + BLOCK));
        assert_eq!(guard(view, view + 3 * BLOCK), Some(vec![view / PAGE + 1]), "mode {mode}");
        assert!(!writable(view + BLOCK));
        // Opened while noted for arming: writable when the arming is done.
        {
            let mut g = guards();
            let mut arming = Arming::new(false);
            g.protected.remove(view / BLOCK + 2);
            g.clean.remove(view / BLOCK + 2);
            PROTECTED.clear(view / BLOCK + 2);
            guard_run(&mut g, view / BLOCK + 2, view / BLOCK + 3, true, &mut arming);
            drop(g);
            // (On a thread of its own: it waits for the arming.)
            let ours = std::thread::spawn(move || writing(view + 2 * BLOCK, 4));
            std::thread::sleep(std::time::Duration::from_millis(50));
            assert!(!ours.is_finished(), "our write waits for the arming, mode {mode}");
            arming.finish();
            ours.join().unwrap();
        }
        assert!(writable(view + 2 * BLOCK), "opened meanwhile, mode {mode}");
        assert!(guards().disturbed.range(view / BLOCK..view / BLOCK + 3).next().is_none());
        // A kernel write that begins while its block is armed waits for
        // the arming, and finds the block writable.
        {
            let b0 = view / BLOCK;
            let mut g = guards();
            let mut arming = Arming::new(false);
            g.protected.remove(b0);
            g.clean.remove(b0);
            PROTECTED.clear(b0);
            guard_run(&mut g, b0, b0 + 1, true, &mut arming);
            drop(g);
            let kernel = std::thread::spawn(move || {
                let k = kernel_writing(view, 16);
                let ok = writable(view);
                drop(k);
                ok
            });
            std::thread::sleep(std::time::Duration::from_millis(50));
            assert!(!kernel.is_finished(), "waits for the arming, mode {mode}");
            arming.finish();
            assert!(kernel.join().unwrap(), "writable for the kernel, mode {mode}");
        }
        assert_eq!(guard(view, view + 3 * BLOCK), Some(vec![view / PAGE, view / PAGE + 2]), "mode {mode}");
        title_memory_unmapping(view, 3 * BLOCK);
        // SAFETY: our view.
        unsafe {
            UnmapViewOfFile(windows_sys::Win32::System::Memory::MEMORY_MAPPED_VIEW_ADDRESS { Value: view as *mut _ });
        }
    }
    GUARD_OUTSIDE_TEST.store(0, std::sync::atomic::Ordering::Relaxed);
}

/// With the guards' lock kept from look to look ([`one_take`]) an asking
/// answers as with a take for each, and leaves the same blocks guarded,
/// clean, absent and read-only: of a view whole and written in part,
/// of a reservation with nothing there (a hole Windows is asked about
/// again), of a placeholder (no question), and of a page shown at two
/// views. It takes the lock once where nothing is asked of Windows.
#[test]
fn one_take_of_the_guards_answers_the_same() {
    use windows_sys::Win32::System::Memory::{CreateFileMappingW, FILE_MAP_WRITE, MapViewOfFile, UnmapViewOfFile};
    const N: usize = 3;
    // What each step answered and left, by block from the range's start,
    // and the takes of the lock it made.
    fn state(at: usize) -> String {
        let g = guards();
        let b = at / BLOCK;
        let of = |set: &Blocks| set.range(b..b + N).map(|x| x - b).collect::<Vec<_>>();
        let protections: Vec<u32> = (0..N).map(|k| protection(at + k * BLOCK)).collect();
        format!(
            "protected {:?} clean {:?} absent {:?} held {:?} aliased {:?} protections {protections:?}",
            of(&g.protected),
            of(&g.clean),
            of(&g.absent),
            of(&g.held),
            of(&g.aliased)
        )
    }
    fn ask(at: usize, steps: &mut Vec<String>, takes: &mut Vec<u64>) {
        let before = TAKES.get();
        let answer = guard(at, at + N * BLOCK).map(|pages| pages.into_iter().map(|p| p - at / PAGE).collect::<Vec<_>>());
        takes.push(TAKES.get() - before);
        steps.push(format!("{answer:?} {}", state(at)));
    }
    let run = |mode: u8| -> (Vec<String>, Vec<u64>) {
        ONE_TAKE_IN_TEST.set(mode);
        let (mut steps, mut takes) = (Vec::new(), Vec::new());
        // A view, asked about whole, then written in its middle block.
        // SAFETY: a pagefile section of three blocks, mapped read-write.
        let view = unsafe {
            let section = CreateFileMappingW(-1isize as _, std::ptr::null(), PAGE_READWRITE, 0, (N * BLOCK) as u32, std::ptr::null());
            assert!(!section.is_null());
            MapViewOfFile(section, FILE_MAP_WRITE, 0, 0, N * BLOCK).Value as usize
        };
        assert_ne!(view, 0);
        ask(view, &mut steps, &mut takes);
        ask(view, &mut steps, &mut takes);
        // SAFETY: our view; the handler opens the block.
        unsafe { ((view + BLOCK + 8) as *mut u8).write(7) };
        ask(view, &mut steps, &mut takes);
        ask(view, &mut steps, &mut takes);
        // A reservation with nothing in it: its blocks are noted absent,
        // and each asking asks Windows whether they still are.
        // SAFETY: a plain reservation, never committed.
        let hole = unsafe { VirtualAlloc(std::ptr::null(), N * BLOCK, MEM_RESERVE, PAGE_READWRITE) } as usize;
        assert_ne!(hole, 0);
        ask(hole, &mut steps, &mut takes);
        ask(hole, &mut steps, &mut takes);
        // A placeholder: nothing comes there but by the runtime's word.
        let held = placeholder(N);
        ask(held, &mut steps, &mut takes);
        ask(held, &mut steps, &mut takes);
        // A page at two views: the other is guarded with the one asked
        // about, and a write through it is told at the one.
        let (section, one, two) = two_views(N * BLOCK);
        ask(one, &mut steps, &mut takes);
        steps.push(format!("other view {}", state(two)));
        // SAFETY: our view; the handler opens the block and its other view.
        unsafe { ((two + 2 * BLOCK + 8) as *mut u8).write(7) };
        ask(one, &mut steps, &mut takes);
        steps.push(format!("other view {}", state(two)));
        ask(one, &mut steps, &mut takes);
        drop_views(section, &[one, two], N * BLOCK);
        title_memory_unmapping(view, N * BLOCK);
        // SAFETY: our view.
        unsafe { UnmapViewOfFile(windows_sys::Win32::System::Memory::MEMORY_MAPPED_VIEW_ADDRESS { Value: view as *mut _ }) };
        title_memory_freed(hole, N * BLOCK);
        // SAFETY: our reservation.
        unsafe { VirtualFree(hole as *mut _, 0, MEM_RELEASE) };
        ONE_TAKE_IN_TEST.set(0);
        (steps, takes)
    };
    let (before, takes_before) = run(1);
    let (now, takes_now) = run(2);
    assert_eq!(before, now);
    // The steps: whole view new, clean, written, clean; hole new, hole
    // again; placeholder new, again; two views new, written, clean.
    assert_eq!(&before[..4], ["Some([0, 1, 2]) protected [0, 1, 2] clean [0, 1, 2] absent [] held [] aliased [] protections [2, 2, 2]", "Some([]) protected [0, 1, 2] clean [0, 1, 2] absent [] held [] aliased [] protections [2, 2, 2]", "Some([1]) protected [0, 1, 2] clean [0, 1, 2] absent [] held [] aliased [] protections [2, 2, 2]", "Some([]) protected [0, 1, 2] clean [0, 1, 2] absent [] held [] aliased [] protections [2, 2, 2]"]);
    assert!(before[5].starts_with("Some([]) protected [] clean [] absent [0, 1, 2] held []"), "{}", before[5]);
    assert!(before[7].starts_with("Some([]) protected [] clean [] absent [0, 1, 2] held [0, 1, 2]"), "{}", before[7]);
    assert!(before[10].starts_with("Some([2])"), "{}", before[10]);
    // Whole and clean: one take either way. Written: the walk's take is
    // the look's. The hole: the first block's take is the look's, and
    // the walk takes it again after Windows is asked. The placeholder:
    // one take for all three.
    assert_eq!(takes_before[1], 1);
    assert_eq!(takes_now[1], 1);
    assert_eq!(takes_now[2] + 1, takes_before[2], "{takes_before:?} {takes_now:?}");
    assert_eq!((takes_before[5], takes_now[5]), (3, 2), "{takes_before:?} {takes_now:?}");
    assert_eq!((takes_before[7], takes_now[7]), (3, 1), "{takes_before:?} {takes_now:?}");
    assert!(takes_now.iter().zip(&takes_before).all(|(n, b)| n <= b), "{takes_before:?} {takes_now:?}");
}

/// [`Blocks::all`] says what a count of the range says.
#[test]
fn all_of_a_range_is_its_count() {
    let mut set = Blocks::new();
    set.insert_all(60..200);
    set.insert_all(Blocks::IN_PIECE - 3..Blocks::IN_PIECE + 70);
    set.remove(130);
    for (first, last) in [(60, 130), (60, 131), (61, 64), (63, 129), (131, 200), (131, 201), (5, 5), (0, 1), (Blocks::IN_PIECE - 3, Blocks::IN_PIECE + 70), (Blocks::IN_PIECE - 4, Blocks::IN_PIECE + 2), (Blocks::IN_PIECE, Blocks::IN_PIECE + 71)] {
        assert_eq!(set.all(first, last), set.range(first..last).count() == last - first, "{first}..{last}");
    }
}

/// A placeholder of `blocks` blocks, each its own.
fn placeholder(blocks: usize) -> usize {
    use windows_sys::Win32::System::Memory::{
        MEM_PRESERVE_PLACEHOLDER, MEM_RESERVE_PLACEHOLDER, PAGE_NOACCESS, VirtualAlloc2,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    // SAFETY: a fresh placeholder, split.
    unsafe {
        let p = VirtualAlloc2(
            GetCurrentProcess(),
            std::ptr::null(),
            blocks * BLOCK,
            MEM_RESERVE | MEM_RESERVE_PLACEHOLDER,
            PAGE_NOACCESS,
            std::ptr::null_mut(),
            0,
        ) as usize;
        assert_ne!(p, 0);
        for block in 0..blocks - 1 {
            assert_ne!(
                VirtualFree((p + block * BLOCK) as *mut _, BLOCK, MEM_RELEASE | MEM_PRESERVE_PLACEHOLDER),
                0
            );
        }
        p
    }
}

/// Private memory of `protect` in place of the placeholder of one block.
fn private_at(at: usize, protect: u32) {
    use windows_sys::Win32::System::Memory::{MEM_REPLACE_PLACEHOLDER, VirtualAlloc2};
    // SAFETY: our placeholder.
    let got = unsafe {
        VirtualAlloc2(
            windows_sys::Win32::System::Threading::GetCurrentProcess(),
            at as *const _,
            BLOCK,
            MEM_RESERVE | MEM_COMMIT | MEM_REPLACE_PLACEHOLDER,
            protect,
            std::ptr::null_mut(),
            0,
        )
    };
    assert_eq!(got as usize, at);
}

fn protection(at: usize) -> u32 {
    use windows_sys::Win32::System::Memory::{MEMORY_BASIC_INFORMATION, VirtualQuery};
    // SAFETY: plain data the query fills in.
    unsafe {
        let mut info: MEMORY_BASIC_INFORMATION = std::mem::zeroed();
        VirtualQuery(at as *const _, &mut info, size_of_val(&info));
        info.Protect
    }
}

/// `VICTORY_SKIP_VIEW_ASK` (TaynanGT/Vice-Tay#294): only blocks the
/// kernel calls view memory are noted, the kernel refuses every asking
/// with one of them (alone or joined with write-watched memory), a
/// write-watched reservation is never noted, the runtime's unmapping
/// forgets the note, and a stale note is found out and asked as before.
#[test]
fn known_views_skip_only_askings_the_kernel_refuses() {
    use windows_sys::Win32::System::Memory::{
        CreateFileMappingW, FILE_MAP_WRITE, MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, MapViewOfFile,
        UnmapViewOfFile, VirtualAlloc, VirtualFree,
    };
    const MEM_WRITE_WATCH: u32 = 0x20_0000;
    crate::perf::SKIP_VIEW_ASK.set("1").unwrap();
    // SAFETY: a pagefile section of two blocks, mapped read-write.
    let view = unsafe {
        let section =
            CreateFileMappingW(-1isize as _, std::ptr::null(), PAGE_READWRITE, 0, (2 * BLOCK) as u32, std::ptr::null());
        assert!(!section.is_null());
        MapViewOfFile(section, FILE_MAP_WRITE, 0, 0, 2 * BLOCK)
    };
    let at = view.Value as usize;
    assert_ne!(at, 0);
    let (first, last) = (at / BLOCK, at / BLOCK + 2);
    assert!(kernel_written(first, last).is_none(), "the kernel refuses a view");
    assert!(is_view(at, at + 2 * BLOCK));
    assert!(VIEWS.all(first, last) && known_view(first, last));
    assert!(kernel_written(first + 1, last).is_none(), "and each noted block of it");
    // SAFETY: a write-watched reservation of our own, committed.
    let ww = unsafe { VirtualAlloc(std::ptr::null(), 2 * BLOCK, MEM_RESERVE | MEM_COMMIT | MEM_WRITE_WATCH, PAGE_READWRITE) }
        as usize;
    assert_ne!(ww, 0);
    let (wf, wl) = (ww / BLOCK, ww / BLOCK + 2);
    assert!(!is_view(ww, ww + 2 * BLOCK));
    assert!(!VIEWS.any(wf, wl) && !known_view(wf, wl), "write-watched memory is asked");
    assert!(kernel_written(wf, wl).is_some());
    // A joined asking across both lies in two reservations: refused.
    let (lo, hi) = (first.min(wf), last.max(wl));
    if hi - lo < AHEAD_MAX {
        assert!(kernel_written(lo, hi).is_none());
    }
    title_memory_unmapping(at, 2 * BLOCK);
    assert!(!VIEWS.any(first, last), "forgotten with the unmapping");
    // A stale note (no word of the change came): asked as before.
    VIEWS.set(wf);
    // SAFETY: committed memory of ours.
    unsafe { (ww as *mut u8).write_volatile(7) };
    let (_, found) = writes(ww, ww + BLOCK, true).expect("write-watched");
    assert!(found.iter().any(|&(page, _)| page == ww / PAGE), "the write is found");
    assert!(!VIEWS.any(wf, wl), "and the note forgotten");
    // SAFETY: ours.
    unsafe {
        UnmapViewOfFile(view);
        VirtualFree(ww as *mut _, 0, MEM_RELEASE);
    }
    crate::perf::SKIP_VIEW_ASK.set("0").unwrap();
}

/// A refresh between the opening of a kernel read's destination and the
/// read itself leaves it open: the read lands, and is seen.
#[test]
fn a_refresh_leaves_open_what_the_kernel_is_writing() {
    use std::io::{Read, Seek, Write};
    use windows_sys::Win32::System::Memory::{CreateFileMappingW, FILE_MAP_WRITE, MapViewOfFile, UnmapViewOfFile};
    // SAFETY: a pagefile section of two blocks, mapped read-write.
    let view = unsafe {
        let section = CreateFileMappingW(
            -1isize as _,
            std::ptr::null(),
            PAGE_READWRITE,
            0,
            (2 * BLOCK) as u32,
            std::ptr::null(),
        );
        assert!(!section.is_null());
        MapViewOfFile(section, FILE_MAP_WRITE, 0, 0, 2 * BLOCK)
    };
    let at = view.Value as usize;
    assert_ne!(at, 0);
    let pages = |block: usize| at / PAGE + block..at / PAGE + block + 1;
    assert!(writes(at, at + 2 * BLOCK, true).is_some());
    assert!(published(at, at + 2 * BLOCK) || !light());
    let mut file = tempfile::tempfile().unwrap();
    file.write_all(b"from the disk").unwrap();
    file.rewind().unwrap();
    let writing = kernel_writing(at + 100, 13);
    // The refresh: the block being written is new to it every time, and
    // stays open; the other is as it was.
    for _ in 0..2 {
        assert_eq!(guard(at, at + 2 * BLOCK), Some(pages(0).collect()));
        let (now, found) = writes(at, at + BLOCK, true).expect("a view");
        assert!(found.contains(&(at / PAGE, now)));
        assert!(writable(at) && !writable(at + BLOCK));
        assert!(!published(at, at + BLOCK));
    }
    // SAFETY: 13 bytes of our view, nothing else refers to them.
    let into = unsafe { std::slice::from_raw_parts_mut((at + 100) as *mut u8, 13) };
    assert_eq!(file.read(into).expect("the kernel's write lands"), 13);
    assert_eq!(into, b"from the disk");
    drop(writing);
    // Seen by the next refresh, and guarded again.
    assert_eq!(guard(at, at + 2 * BLOCK), Some(pages(0).collect()));
    assert!(!writable(at));
    assert_eq!(guard(at, at + 2 * BLOCK), Some(Vec::new()));
    title_memory_unmapping(at, 2 * BLOCK);
    // SAFETY: our view.
    unsafe { UnmapViewOfFile(view) };
}

/// A hole the kernel is to write is no known hole meanwhile, nor is one
/// the runtime has begun to change; after that it is again.
#[test]
fn what_is_left_alone_is_no_known_hole() {
    let p = placeholder(3);
    let known = |block: usize| published(p + block * BLOCK, p + (block + 1) * BLOCK);
    let ask = || writes(p, p + 3 * BLOCK, true).expect("as a view");
    ask();
    let holes = known_holes();
    assert!((0..3).all(known) == holes);
    let writing = kernel_writing(p + BLOCK + 5, 100);
    for _ in 0..2 {
        assert!(known(0) == holes && !known(1) && known(2) == holes);
        let (now, written) = ask();
        assert!(written.contains(&(p / PAGE + 1, now)));
        assert!(written.iter().all(|w| w.0 == p / PAGE + 1 || w.1 < now));
    }
    assert!(!guards().held.contains(p / BLOCK + 1));
    drop(writing);
    ask();
    assert!((0..3).all(known) == holes);
    {
        let _changing = title_memory_remapping();
        title_memory_unmapping(p, BLOCK);
        ask();
        assert!(!known(0) && !guards().held.contains(p / BLOCK));
    }
    ask();
    assert!((0..3).all(known) == holes);
    title_memory_freed(p, BLOCK);
    assert!(!known(0) && !guards().held.contains(p / BLOCK));
    title_memory_unmapping(p, 3 * BLOCK);
    // SAFETY: our placeholders.
    unsafe {
        for block in 0..3 {
            VirtualFree((p + block * BLOCK) as *mut _, 0, MEM_RELEASE);
        }
    }
}

/// A refresh during a change of mapping guards nothing the runtime has
/// begun to unmap: no note of it stays behind.
#[test]
fn nothing_is_guarded_between_our_forgetting_it_and_its_unmapping() {
    use windows_sys::Win32::System::Memory::{CreateFileMappingW, FILE_MAP_WRITE, MapViewOfFile, UnmapViewOfFile};
    // SAFETY: a pagefile section of a block, mapped read-write.
    let view = unsafe {
        let section =
            CreateFileMappingW(-1isize as _, std::ptr::null(), PAGE_READWRITE, 0, BLOCK as u32, std::ptr::null());
        assert!(!section.is_null());
        MapViewOfFile(section, FILE_MAP_WRITE, 0, 0, BLOCK)
    };
    let at = view.Value as usize;
    assert_ne!(at, 0);
    assert!(writes(at, at + BLOCK, true).is_some());
    let changing = title_memory_remapping();
    title_memory_unmapping(at, BLOCK);
    assert!(writes(at, at + BLOCK, true).is_some());
    {
        let g = guards();
        assert!(!g.protected.contains(at / BLOCK) && !g.clean.contains(at / BLOCK));
    }
    assert!(!published(at, at + BLOCK));
    // SAFETY: our view.
    unsafe { UnmapViewOfFile(view) };
    drop(changing);
    assert!(!guards().left_alone(at / BLOCK));
}

/// Memory at an address where blocks were guarded or absent is not
/// taken for them: code stays code, private memory is not guarded.
#[test]
fn other_memory_at_a_guarded_address_keeps_its_protection() {
    use windows_sys::Win32::System::Memory::{
        CreateFileMappingW, MEM_PRESERVE_PLACEHOLDER, MEM_REPLACE_PLACEHOLDER, MapViewOfFile3, PAGE_EXECUTE_READ,
        PAGE_EXECUTE_READWRITE, UnmapViewOfFile2,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let p = placeholder(3);
    // SAFETY: a section's block in place of the first placeholder.
    let view = unsafe {
        let section =
            CreateFileMappingW(-1isize as _, std::ptr::null(), PAGE_READWRITE, 0, BLOCK as u32, std::ptr::null());
        assert!(!section.is_null());
        MapViewOfFile3(
            section,
            GetCurrentProcess(),
            p as *const _,
            0,
            BLOCK,
            MEM_REPLACE_PLACEHOLDER,
            PAGE_READWRITE,
            std::ptr::null_mut(),
            0,
        )
    };
    assert_eq!(view.Value as usize, p);
    // One block guarded, two absent.
    assert_eq!(guard(p, p + 3 * BLOCK).map(|w| w.len()), Some(3));
    // Not told of what comes: the view goes, code is there; and private
    // memory in the holes.
    // SAFETY: our view.
    assert_ne!(unsafe { UnmapViewOfFile2(GetCurrentProcess(), view, MEM_PRESERVE_PLACEHOLDER) }, 0);
    private_at(p, PAGE_EXECUTE_READ);
    private_at(p + BLOCK, PAGE_READWRITE);
    private_at(p + 2 * BLOCK, PAGE_EXECUTE_READWRITE);
    // (The runtime's allocations it tells of, or the holes stay known.)
    title_memory_allocated(p + BLOCK, 2 * BLOCK);
    let as_made = || {
        assert_eq!(protection(p), PAGE_EXECUTE_READ);
        assert_eq!(protection(p + BLOCK), PAGE_READWRITE);
        assert_eq!(protection(p + 2 * BLOCK), PAGE_EXECUTE_READWRITE);
    };
    let holes = [p / PAGE + 1, p / PAGE + 2];
    for _ in 0..2 {
        let written = guard(p, p + 3 * BLOCK).expect("as a view");
        assert!(holes.iter().all(|page| written.contains(page)), "copied every time");
        as_made();
        let g = guards();
        assert!(holes.iter().all(|&block| !g.held.contains(block) && !g.absent.contains(block)));
    }
    writing(p, BLOCK);
    as_made();
    title_memory_unmapping(p, 3 * BLOCK);
    // SAFETY: our allocations.
    unsafe {
        for block in 0..3 {
            VirtualFree((p + block * BLOCK) as *mut _, 0, MEM_RELEASE);
        }
    }
}

/// Memory the title frees leaves no note of its blocks, whether it names
/// its length or the allocation.
#[test]
fn freed_memory_leaves_no_notes() {
    let p = placeholder(3);
    let noted = |block: usize| {
        let g = guards();
        let block = p / BLOCK + block;
        g.protected.contains(block) || g.clean.contains(block) || g.absent.contains(block)
    };
    assert!(guard(p, p + 3 * BLOCK).is_some());
    assert!(noted(0) && noted(1) && noted(2));
    // The middle allocation.
    title_memory_freed(p + BLOCK, 0);
    assert!(noted(0) && !noted(1) && noted(2));
    title_memory_freed(p, BLOCK);
    assert!(!noted(0) && noted(2));
    // Nothing noted there: nothing to do, and nothing beside it.
    title_memory_freed(p + BLOCK, 0);
    assert!(noted(2));
    title_memory_freed(p + 2 * BLOCK, 0);
    assert!(!noted(2));
    // SAFETY: our placeholders.
    unsafe {
        for block in 0..3 {
            VirtualFree((p + block * BLOCK) as *mut _, 0, MEM_RELEASE);
        }
    }
}

/// `map_decouple` (every level): memory the title frees leaves no note
/// of its blocks, as [`freed_memory_leaves_no_notes`] with the switch
/// off.
#[test]
fn freed_memory_leaves_no_notes_at_every_decouple_level() {
    for level in [0u8, 1, 2] {
        map_decouple_here(Some(level));
        let p = placeholder(3);
        let noted = |block: usize| {
            let g = guards();
            let block = p / BLOCK + block;
            g.protected.contains(block) || g.clean.contains(block) || g.absent.contains(block)
        };
        assert!(guard(p, p + 3 * BLOCK).is_some());
        assert!(noted(0) && noted(1) && noted(2), "level {level}");
        title_memory_freed(p + BLOCK, 0);
        assert!(noted(0) && !noted(1) && noted(2), "level {level}");
        title_memory_freed(p, BLOCK);
        assert!(!noted(0) && noted(2), "level {level}");
        title_memory_freed(p + BLOCK, 0);
        assert!(noted(2), "level {level}");
        title_memory_freed(p + 2 * BLOCK, 0);
        assert!(!noted(2), "level {level}");
        // SAFETY: our placeholders.
        unsafe {
            for block in 0..3 {
                VirtualFree((p + block * BLOCK) as *mut _, 0, MEM_RELEASE);
            }
        }
    }
    map_decouple_here(None);
}

/// The walk made before the lock tells what the walk under it told:
/// [`end_within`] is [`allocation_end`] for every place, in an
/// allocation of several regions, before it, after it, and with no
/// allocation at `at`.
#[test]
fn the_walk_before_the_lock_ends_where_the_one_under_it_did() {
    // SAFETY: fresh memory of ours: four blocks reserved, the first and
    // the last two committed (three regions), and one block after.
    let q = unsafe { VirtualAlloc(std::ptr::null(), 5 * BLOCK, MEM_RESERVE, PAGE_READWRITE) } as usize;
    assert_ne!(q, 0);
    // SAFETY: ours; freed and reserved again as two allocations.
    unsafe {
        VirtualFree(q as *mut _, 0, MEM_RELEASE);
        assert_eq!(VirtualAlloc(q as *const _, 4 * BLOCK, MEM_RESERVE, PAGE_READWRITE) as usize, q);
        assert!(!VirtualAlloc(q as *const _, BLOCK, MEM_COMMIT, PAGE_READWRITE).is_null());
        assert!(!VirtualAlloc((q + 2 * BLOCK) as *const _, 2 * BLOCK, MEM_COMMIT, PAGE_READWRITE).is_null());
    }
    let whole = allocation_end(q, q);
    assert_eq!(whole, q + 4 * BLOCK);
    for inside in [0, 1, BLOCK, BLOCK + 8, 2 * BLOCK, 4 * BLOCK - 1, 4 * BLOCK, 5 * BLOCK, 9 * BLOCK] {
        assert_eq!(end_within(q, whole, q + inside), allocation_end(q, q + inside), "{inside:#x}");
    }
    assert_eq!(end_within(q, whole, q - BLOCK), allocation_end(q, q - BLOCK));
    // Not an allocation's base: the end is `at` either way.
    let not = q + BLOCK;
    let none = allocation_end(not, not);
    assert_eq!(none, not);
    for inside in [0, BLOCK, 2 * BLOCK] {
        assert_eq!(end_within(not, none, not + inside), allocation_end(not, not + inside), "{inside:#x}");
    }
    // SAFETY: our reservation.
    unsafe { VirtualFree(q as *mut _, 0, MEM_RELEASE) };
}

/// `map_decouple` on: a free with no length walks the allocation's
/// regions before it takes the guards' lock, never under it. Off: the
/// walk to the noted block's end is under the lock, as before.
#[test]
fn whole_free_walks_outside_the_guards() {
    for level in [0u8, 1, 2] {
        map_decouple_here(Some(level));
        let p = placeholder(3);
        assert!(guard(p, p + 3 * BLOCK).is_some());
        WALKS.with(|w| w.borrow_mut().clear());
        title_memory_freed(p + BLOCK, 0);
        let walks = WALKS.with(|w| w.take());
        if level == 0 {
            assert!(walks.iter().any(|&held| held > 0), "off: under the lock {walks:?}");
        } else {
            assert!(!walks.is_empty() && walks.iter().all(|&held| held == 0), "level {level}: {walks:?}");
        }
        assert_eq!(IN_GUARDS.get(), 0);
        title_memory_freed(p, 0);
        title_memory_freed(p + 2 * BLOCK, 0);
        // SAFETY: our placeholders.
        unsafe {
            for block in 0..3 {
                VirtualFree((p + block * BLOCK) as *mut _, 0, MEM_RELEASE);
            }
        }
    }
    map_decouple_here(None);
}

/// [`urgent_guards`] marks this thread only at `map_decouple=2`, nests,
/// and gives the mark back when dropped.
#[test]
fn urgent_guards_only_at_level_two() {
    for level in [0u8, 1] {
        map_decouple_here(Some(level));
        let _u = urgent_guards();
        assert!(!URGENT.get(), "level {level}");
    }
    map_decouple_here(Some(2));
    {
        let _u = urgent_guards();
        assert!(URGENT.get());
        {
            let _again = urgent_guards();
            assert!(URGENT.get());
        }
        assert!(URGENT.get());
        drop(guards());
    }
    assert!(!URGENT.get());
    map_decouple_here(None);
}

/// `map_decouple=2`: eight threads take and let go of the guards' lock
/// as fast as they can; an urgent taker (a mapping call's notices, a
/// kernel write) still gets it within a few milliseconds every time.
#[test]
fn an_urgent_taker_is_not_starved_by_spinners() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};
    let stop = Arc::new(AtomicBool::new(false));
    let hammers: Vec<_> = (0..8)
        .map(|_| {
            let stop = stop.clone();
            std::thread::spawn(move || {
                let mut takes = 0u64;
                while !stop.load(Ordering::Relaxed) {
                    let g = guards();
                    let held = Instant::now();
                    while held.elapsed() < Duration::from_micros(20) {
                        std::hint::spin_loop();
                    }
                    drop(g);
                    takes += 1;
                }
                takes
            })
        })
        .collect();
    std::thread::sleep(Duration::from_millis(20));
    map_decouple_here(Some(2));
    let urgent = urgent_guards();
    let mut waits: Vec<Duration> = (0..1000)
        .map(|_| {
            let asked = Instant::now();
            let g = guards();
            let waited = asked.elapsed();
            drop(g);
            let free = Instant::now();
            while free.elapsed() < Duration::from_micros(50) {
                std::hint::spin_loop();
            }
            waited
        })
        .collect();
    drop(urgent);
    map_decouple_here(None);
    stop.store(true, Ordering::Relaxed);
    let takes: u64 = hammers.into_iter().map(|h| h.join().unwrap()).sum();
    assert!(takes > 1000, "the others took it too: {takes}");
    waits.sort();
    let (p99, longest) = (waits[989], waits[999]);
    assert_eq!(URGENT_WAITERS.load(Ordering::SeqCst), 0);
    // (Other tests of this process take the lock too, some for longer:
    // the longest is bounded loosely, the 99th of 100 tightly.)
    assert!(p99 < Duration::from_millis(5), "p99 {p99:?}, longest {longest:?}");
    assert!(longest < Duration::from_millis(100), "p99 {p99:?}, longest {longest:?}");
}

/// What a submission's standing asking holds is as old as that asking:
/// a take of what was written up to now (the heaps' rounds with
/// `VICTORY_HEAP_TICKET`) finds a write made after it.
#[test]
fn a_take_of_now_does_not_go_by_a_standing_asking() {
    // SAFETY: a fresh write-watched allocation, freed at the end.
    let p = unsafe {
        VirtualAlloc(std::ptr::null(), 2 * PAGE, MEM_RESERVE | MEM_COMMIT | MEM_WRITE_WATCH, PAGE_READWRITE)
    } as usize;
    assert_ne!(p, 0);
    let tracked = track(p, 2 * PAGE, false).expect("watched");
    tracked.take(p, p + 2 * PAGE);
    let mut seen = false;
    // (Another test may end a standing asking meanwhile: again.)
    for _ in 0..100 {
        ask_once(&[(p, p + 2 * PAGE)]);
        // SAFETY: committed pages of ours.
        unsafe { ((p + PAGE + 8) as *mut u8).write_volatile(1) };
        let standing = asked(p, p + 2 * PAGE).is_some();
        let old = tracked.take(p, p + 2 * PAGE);
        let now = tracked.take_now(p, p + 2 * PAGE);
        let still = asked(p, p + 2 * PAGE).is_some();
        ask_once_end();
        let has = |r: &[(usize, usize)]| r.iter().any(|&(a, b)| a <= p + PAGE + 8 && p + PAGE + 8 < b);
        // (Another test may end the standing asking in between: then
        // the first take asks the kernel itself, and this round says
        // nothing.)
        if standing && still {
            assert!(has(&now), "a take of now missed the write: {now:?}");
            // What the heaps' rounds took before (`take`): the standing
            // asking, older than the write, said nothing was written.
            assert!(!has(&old), "a take that goes by the asking that stands: {old:?}");
            seen = true;
            break;
        }
    }
    assert!(seen, "the asking never stood");
    // SAFETY: our allocation.
    unsafe { VirtualFree(p as *mut _, 0, MEM_RELEASE) };
}

/// Under a standing asking [`ask_ahead`] asks nothing, whether it looks
/// for the asking first or last: a range the asking does not hold is
/// still left to `writes`, and its write is found there.
#[test]
fn nothing_is_asked_ahead_under_a_standing_asking() {
    for mode in [1u8, 2] {
        KEPT_FIRST_IN_TEST.set(mode);
        // SAFETY: a fresh write-watched allocation, freed at the end.
        let p = unsafe {
            VirtualAlloc(std::ptr::null(), 2 * PAGE, MEM_RESERVE | MEM_COMMIT | MEM_WRITE_WATCH, PAGE_READWRITE)
        } as usize;
        assert_ne!(p, 0);
        let mut seen = false;
        // (Another test may end a standing asking meanwhile: again.)
        for _ in 0..100 {
            ask_once(&[(p, p + PAGE)]);
            // SAFETY: committed pages of ours.
            unsafe { ((p + PAGE + 8) as *mut u8).write_volatile(1) };
            let standing = asked(p, p + PAGE).is_some();
            ask_ahead(&[(p, p + PAGE), (p + PAGE, p + 2 * PAGE)]);
            let left = asked(p + PAGE, p + 2 * PAGE).is_none();
            let still = asked(p, p + PAGE).is_some();
            let (now, found) = writes(p + PAGE, p + 2 * PAGE, false).expect("watched");
            ask_once_end();
            if standing && still {
                assert!(left, "asked ahead under a standing asking, mode {mode}");
                assert!(found.contains(&(p / PAGE + 1, now)), "the write is found by writes, mode {mode}: {found:?}");
                seen = true;
                break;
            }
        }
        assert!(seen, "the asking never stood, mode {mode}");
        // SAFETY: our allocation.
        unsafe { VirtualFree(p as *mut _, 0, MEM_RELEASE) };
    }
    KEPT_FIRST_IN_TEST.set(0);
}

/// The ranges a submission's asking stands for are found by halving:
/// one that holds the range, never two that only touch.
#[test]
fn standing_ranges_are_found_in_order() {
    let ahead = disjoint(vec![(30, 40), (10, 20), (20, 25), (12, 18), (39, 50)]);
    assert_eq!(ahead, [(10, 20), (20, 25), (30, 50)]);
    assert!(covers(&ahead, 10, 20));
    assert!(covers(&ahead, 12, 13));
    assert!(covers(&ahead, 20, 25));
    assert!(!covers(&ahead, 15, 22), "across two that touch");
    assert!(covers(&ahead, 35, 50));
    assert!(!covers(&ahead, 25, 31));
    assert!(!covers(&ahead, 5, 11));
    assert!(!covers(&ahead, 49, 51));
    assert!(!covers(&[], 1, 2));
}

/// A submission's one asking made by the thread beside it
/// (`VICTORY_ASK_BESIDE`) finds what was written and stands for its
/// ranges, and for what is asked after it ([`ask_also`]) too.
#[test]
fn an_asking_made_beside_stands_with_what_is_asked_after_it() {
    asking_beside_stands(|_, second| ask_also(&[second]));
}

#[test]
fn ask_first_completes_uncovered_ranges_and_leaves_full_coverage_standing() {
    asking_beside_stands(|first, second| {
        let before = asked(first.0, first.1).map(|(stamp, _)| stamp);
        ask_uncovered(&[first]);
        if let (Some(before), Some((after, _))) = (before, asked(first.0, first.1)) {
            assert_eq!(before, after);
        }
        ask_uncovered(&[first, second]);
    });
}

fn asking_beside_stands(complete: impl Fn((usize, usize), (usize, usize))) {
    // SAFETY: fresh write-watched allocations, freed at the end.
    let alloc = || unsafe {
        VirtualAlloc(std::ptr::null(), 2 * PAGE, MEM_RESERVE | MEM_COMMIT | MEM_WRITE_WATCH, PAGE_READWRITE)
    } as usize;
    let (p, q) = (alloc(), alloc());
    assert!(p != 0 && q != 0);
    let (first, second) = ((p, p + 2 * PAGE), (q, q + 2 * PAGE));
    // (Another test may end a standing asking meanwhile: again.)
    let mut stood = false;
    for _ in 0..100 {
        // SAFETY: committed pages of ours.
        unsafe {
            ((p + 8) as *mut u8).write_volatile(1);
            ((q + PAGE + 8) as *mut u8).write_volatile(1);
        }
        let before = ASKED.load(std::sync::atomic::Ordering::Relaxed);
        let asking = AskBeside::start(vec![first]).expect("the asking thread");
        assert!(asking.end());
        let p_known = asked(first.0, first.1).is_some();
        complete(first, second);
        let both = asked(first.0, first.1).zip(asked(second.0, second.1));
        ask_once_end();
        let noted = |page: usize| noted_at(page).is_some_and(|at| at > before);
        assert!(noted(p / PAGE), "the write beside was not found");
        if p_known && both.is_some() {
            assert!(noted(q / PAGE + 1), "the write asked after was not found");
            let ((p_at, _), (q_at, _)) = both.unwrap();
            assert_eq!(p_at, q_at, "both stand under one number");
            stood = true;
            break;
        }
    }
    assert!(stood, "the asking never stood");
    // SAFETY: our allocations.
    unsafe {
        VirtualFree(p as *mut _, 0, MEM_RELEASE);
        VirtualFree(q as *mut _, 0, MEM_RELEASE);
    }
}

/// A write between another thread's asking about a range and the second
/// part of a submission's one asking is later than what that thread
/// copied.
#[test]
fn the_rest_of_the_one_asking_has_a_number_of_its_own() {
    // SAFETY: a fresh write-watched allocation, freed at the end.
    let p = unsafe {
        VirtualAlloc(std::ptr::null(), 4 * PAGE, MEM_RESERVE | MEM_COMMIT | MEM_WRITE_WATCH, PAGE_READWRITE)
    } as usize;
    assert_ne!(p, 0);
    // One range: `ask_ahead` leaves it.
    let ranges = [(p, p + 4 * PAGE)];
    ask_ahead(&ranges);
    let (copied, _) = writes(p, p + 4 * PAGE, false).expect("watched");
    // SAFETY: committed pages of ours.
    unsafe { ((p + PAGE) as *mut u8).write_volatile(1) };
    ask_rest(&ranges);
    let last = noted_at(p / PAGE + 1);
    ask_once_end();
    assert!(last.is_some_and(|last| last > copied), "{last:?} is not after {copied}");
    // SAFETY: our allocation.
    unsafe { VirtualFree(p as *mut _, 0, MEM_RELEASE) };
}

/// The runtime maps a view and then tells us; a copy's refresh on another
/// thread can guard it in between. Told, it is the title's to write: a
/// block left read-only and forgotten would be an access violation in
/// title code.
#[test]
fn a_block_guarded_before_we_were_told_of_its_view_can_be_written() {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Memory::{
        CreateFileMappingW, FILE_MAP_WRITE, MapViewOfFile, UnmapViewOfFile,
    };
    // SAFETY: a pagefile section of two blocks, mapped read-write; the
    // view holds it.
    let view = unsafe {
        let section = CreateFileMappingW(
            INVALID_HANDLE_VALUE,
            std::ptr::null(),
            PAGE_READWRITE,
            0,
            (2 * BLOCK) as u32,
            std::ptr::null(),
        );
        assert!(!section.is_null());
        let view = MapViewOfFile(section, FILE_MAP_WRITE, 0, 0, 2 * BLOCK);
        CloseHandle(section);
        view
    };
    let at = view.Value as usize;
    assert_ne!(at, 0);
    // The refresh, then the runtime's word.
    assert!(guard(at, at + 2 * BLOCK).is_some());
    assert!(!writable(at) && !writable(at + BLOCK));
    title_memory_remapped(at, 2 * BLOCK);
    assert!(writable(at) && writable(at + BLOCK));
    // SAFETY: inside the view; a fault would end the process.
    unsafe { ((at + 8) as *mut u8).write_volatile(1) };
    // Looked at again as new, and guarded again.
    assert_eq!(
        guard(at, at + 2 * BLOCK),
        Some((at / PAGE..at / PAGE + 2).collect())
    );
    assert!(!writable(at));
    title_memory_unmapping(at, 2 * BLOCK);
    // SAFETY: our view.
    unsafe { UnmapViewOfFile(view) };
}

#[test]
fn writes_in_partly_committed_view_blocks_are_reported() {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Memory::{
        CreateFileMappingW, FILE_MAP_WRITE, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile,
        SEC_RESERVE, UnmapViewOfFile,
    };

    const SIZE: usize = 3 * BLOCK;
    struct View(MEMORY_MAPPED_VIEW_ADDRESS);
    impl Drop for View {
        fn drop(&mut self) {
            title_memory_unmapping(self.0.Value as usize, SIZE);
            // SAFETY: our view is still mapped.
            unsafe { UnmapViewOfFile(self.0) };
        }
    }
    // SAFETY: a new reserved pagefile section. The view holds its own
    // reference after we close the handle, including on assertion failure.
    let view = unsafe {
        let section = CreateFileMappingW(
            INVALID_HANDLE_VALUE,
            std::ptr::null(),
            PAGE_READWRITE | SEC_RESERVE,
            0,
            SIZE as u32,
            std::ptr::null(),
        );
        assert!(!section.is_null());
        let view = MapViewOfFile(section, FILE_MAP_WRITE, 0, 0, SIZE);
        CloseHandle(section);
        assert!(!view.Value.is_null());
        View(view)
    };
    let start = view.0.Value as usize;
    let commit = |at: usize, len| {
        // SAFETY: these pages belong to our reserved view.
        let committed = unsafe { VirtualAlloc(at as _, len, MEM_COMMIT, PAGE_READWRITE) };
        assert_eq!(committed as usize, at);
    };
    let early = start + BLOCK + 3 * KERNEL_PAGE;
    let late = start + 2 * BLOCK + 3 * KERNEL_PAGE;
    commit(start, BLOCK);
    commit(early, KERNEL_PAGE);
    let refresh = || guard(start, start + SIZE).unwrap();
    assert_eq!(refresh(), [start / PAGE, early / PAGE, late / PAGE]);
    // The last block is still entirely reserved.
    assert!(!refresh().contains(&(late / PAGE)));

    commit(late, KERNEL_PAGE); // Ordinary commit, without a runtime mapping notification.
    for at in [early, late] {
        assert!(writable(at));
        // SAFETY: each address is inside its committed read-write page.
        unsafe { (at as *mut u8).write_volatile(1) };
    }
    assert_eq!(refresh(), [early / PAGE, late / PAGE]);
}

/// A range of view memory whose first block is not mapped is a view
/// all the same: its blocks are reported once, then the ones written
/// or mapped since.
#[test]
fn a_range_that_begins_in_an_unmapped_block_is_guarded() {
    use windows_sys::Win32::System::Memory::{
        CreateFileMappingW, MEM_PRESERVE_PLACEHOLDER, MEM_REPLACE_PLACEHOLDER,
        MEM_RESERVE_PLACEHOLDER, MapViewOfFile3, PAGE_NOACCESS, UnmapViewOfFile2,
        VirtualAlloc2,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    // SAFETY: a fresh placeholder of three blocks and a pagefile
    // section of three; the middle block is mapped first.
    let (p, section) = unsafe {
        let p = VirtualAlloc2(
            GetCurrentProcess(),
            std::ptr::null(),
            3 * BLOCK,
            MEM_RESERVE | MEM_RESERVE_PLACEHOLDER,
            PAGE_NOACCESS,
            std::ptr::null_mut(),
            0,
        ) as usize;
        assert_ne!(p, 0);
        let section = CreateFileMappingW(
            -1isize as _,
            std::ptr::null(),
            PAGE_READWRITE,
            0,
            (3 * BLOCK) as u32,
            std::ptr::null(),
        );
        assert!(!section.is_null());
        (p, section)
    };
    let map = |block: usize| {
        // SAFETY: splits the placeholder at the block and maps the
        // section's block there.
        let view = unsafe {
            VirtualFree(
                (p + block * BLOCK) as *mut _,
                BLOCK,
                MEM_RELEASE | MEM_PRESERVE_PLACEHOLDER,
            );
            MapViewOfFile3(
                section,
                GetCurrentProcess(),
                (p + block * BLOCK) as *const _,
                (block * BLOCK) as u64,
                BLOCK,
                MEM_REPLACE_PLACEHOLDER,
                PAGE_READWRITE,
                std::ptr::null_mut(),
                0,
            )
        };
        assert_eq!(view.Value as usize, p + block * BLOCK);
        view
    };
    let pages = |block: usize| (p + block * BLOCK) / PAGE..(p + (block + 1) * BLOCK) / PAGE;
    let all: Vec<usize> = (0..3).flat_map(pages).collect();
    // Nothing mapped at all: a view with every block absent.
    assert!(is_view(p, p + 3 * BLOCK));
    let middle = map(1);
    title_memory_remapped(p + BLOCK, BLOCK);
    // The range begins in the placeholder, its middle block is a view.
    assert!(is_view(p, p + 3 * BLOCK));
    assert_eq!(guard(p, p + 3 * BLOCK), Some(all));
    assert_eq!(guard(p, p + 3 * BLOCK), Some(Vec::new()), "nothing written since");
    // SAFETY: inside the mapped middle block.
    unsafe { ((p + BLOCK + 8) as *mut u8).write_volatile(1) };
    assert_eq!(guard(p, p + 3 * BLOCK), Some(pages(1).collect()));
    let first = map(0);
    title_memory_remapped(p, BLOCK);
    assert_eq!(guard(p, p + 3 * BLOCK), Some(pages(0).collect()));
    assert_eq!(guard(p, p + 3 * BLOCK), Some(Vec::new()));
    // Memory of ours that is no view stays none.
    let mut local = [0u8; 16];
    let at = local.as_mut_ptr() as usize;
    assert!(!is_view(at, at + local.len()));
    title_memory_unmapping(p, 3 * BLOCK);
    // SAFETY: our views and placeholder.
    unsafe {
        UnmapViewOfFile2(GetCurrentProcess(), first, MEM_PRESERVE_PLACEHOLDER);
        UnmapViewOfFile2(GetCurrentProcess(), middle, MEM_PRESERVE_PLACEHOLDER);
        for block in 0..3 {
            VirtualFree((p + block * BLOCK) as *mut _, 0, MEM_RELEASE);
        }
        windows_sys::Win32::Foundation::CloseHandle(section);
    }
}

/// Blocks of a placeholder between views are reported once, then not
/// again (they cannot be guarded) until the runtime maps them.
#[test]
fn unmapped_blocks_are_reported_once_until_mapped() {
    use windows_sys::Win32::System::Memory::{
        CreateFileMappingW, MEM_PRESERVE_PLACEHOLDER, MEM_REPLACE_PLACEHOLDER,
        MEM_RESERVE_PLACEHOLDER, MapViewOfFile3, PAGE_NOACCESS, UnmapViewOfFile2,
        VirtualAlloc2,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    // SAFETY: a fresh placeholder of three blocks and a pagefile
    // section of two; block 0 shows the section's first block, as the
    // runtime maps physical pages.
    let (p, section) = unsafe {
        let p = VirtualAlloc2(
            GetCurrentProcess(),
            std::ptr::null(),
            3 * BLOCK,
            MEM_RESERVE | MEM_RESERVE_PLACEHOLDER,
            PAGE_NOACCESS,
            std::ptr::null_mut(),
            0,
        ) as usize;
        assert_ne!(p, 0);
        let section = CreateFileMappingW(
            -1isize as _,
            std::ptr::null(),
            PAGE_READWRITE,
            0,
            (2 * BLOCK) as u32,
            std::ptr::null(),
        );
        assert!(!section.is_null());
        (p, section)
    };
    let map = |block: usize| {
        // SAFETY: splits the placeholder at the block and maps the
        // section's block there.
        let view = unsafe {
            VirtualFree(
                (p + block * BLOCK) as *mut _,
                BLOCK,
                MEM_RELEASE | MEM_PRESERVE_PLACEHOLDER,
            );
            MapViewOfFile3(
                section,
                GetCurrentProcess(),
                (p + block * BLOCK) as *const _,
                (block * BLOCK) as u64,
                BLOCK,
                MEM_REPLACE_PLACEHOLDER,
                PAGE_READWRITE,
                std::ptr::null_mut(),
                0,
            )
        };
        assert_eq!(view.Value as usize, p + block * BLOCK);
        view
    };
    let first = map(0);
    let pages = |block: usize| (p + block * BLOCK) / PAGE..(p + (block + 1) * BLOCK) / PAGE;
    let all: Vec<usize> = (0..3).flat_map(pages).collect();
    assert_eq!(guard(p, p + 3 * BLOCK), Some(all));
    assert_eq!(
        guard(p, p + 3 * BLOCK),
        Some(Vec::new()),
        "nothing written since"
    );
    let second = map(1);
    title_memory_remapped(p + BLOCK, BLOCK);
    assert_eq!(guard(p, p + 3 * BLOCK), Some(pages(1).collect()));
    assert_eq!(guard(p, p + 3 * BLOCK), Some(Vec::new()));
    title_memory_unmapping(p, 3 * BLOCK);
    // SAFETY: our views and placeholder.
    unsafe {
        UnmapViewOfFile2(GetCurrentProcess(), first, MEM_PRESERVE_PLACEHOLDER);
        UnmapViewOfFile2(GetCurrentProcess(), second, MEM_PRESERVE_PLACEHOLDER);
        for block in 0..3 {
            VirtualFree((p + block * BLOCK) as *mut _, 0, MEM_RELEASE);
        }
        windows_sys::Win32::Foundation::CloseHandle(section);
    }
}

/// A pagefile section mapped twice: two views of the same physical
/// pages, the second left for the test; the section handle, the two
/// addresses.
fn two_views(bytes: usize) -> (usize, usize, usize) {
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::System::Memory::{
        CreateFileMappingW, FILE_MAP_WRITE, MapViewOfFile,
    };
    // SAFETY: a fresh pagefile section, mapped twice; the views keep
    // the section alive and the handle is closed by the caller.
    unsafe {
        let section = CreateFileMappingW(
            INVALID_HANDLE_VALUE,
            std::ptr::null(),
            PAGE_READWRITE,
            0,
            bytes as u32,
            std::ptr::null(),
        );
        assert!(!section.is_null());
        let one = MapViewOfFile(section, FILE_MAP_WRITE, 0, 0, bytes).Value as usize;
        let two = MapViewOfFile(section, FILE_MAP_WRITE, 0, 0, bytes).Value as usize;
        assert_ne!(one, 0);
        assert_ne!(two, 0);
        crate::inplace::title_memory_view(one, bytes, section as usize, 0);
        crate::inplace::title_memory_view(two, bytes, section as usize, 0);
        (section as usize, one, two)
    }
}

/// A guarded block no other view shows is opened by itself, and one that
/// is not guarded is left alone (Vice-Tay #101: no list gathered).
#[test]
fn a_lone_guarded_block_opens_alone() {
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::System::Memory::{CreateFileMappingW, FILE_MAP_WRITE, MapViewOfFile};
    const SIZE: usize = 2 * BLOCK;
    // SAFETY: a fresh pagefile section mapped once; closed by `drop_views`.
    let (section, view) = unsafe {
        let section = CreateFileMappingW(INVALID_HANDLE_VALUE, std::ptr::null(), PAGE_READWRITE, 0, SIZE as u32, std::ptr::null());
        assert!(!section.is_null());
        let view = MapViewOfFile(section, FILE_MAP_WRITE, 0, 0, SIZE).Value as usize;
        assert_ne!(view, 0);
        crate::inplace::title_memory_view(view, SIZE, section as usize, 0);
        (section as usize, view)
    };
    assert!(guard(view, view + SIZE).is_some());
    assert!(!writable(view) && !writable(view + BLOCK));
    {
        let mut g = guards();
        assert!(!g.aliased.contains(view / BLOCK + 1));
        assert_eq!(open(&mut g, view + BLOCK + 8, view + BLOCK + 9), 1);
        assert_eq!(open(&mut g, view + BLOCK + 8, view + BLOCK + 9), 0, "open already");
    }
    assert!(writable(view + BLOCK) && !writable(view), "only that block");
    drop_views(section, &[view], SIZE);
}

/// With [`guard_lock_split`]: a fault on a lone guarded block opens it
/// outside the lock; while that is under way the block is told as
/// written and not guarded again, a kernel write waits for it, and once
/// it is done the next asking guards it as before.
#[test]
fn a_block_opened_outside_the_lock_is_not_guarded_again_before_it_is_writable() {
    opened_outside_the_lock_not_guarded_again(None);
}

/// The same with `map_decouple=3` in place of [`guard_lock_split`].
#[test]
fn a_block_opened_outside_the_lock_is_not_guarded_again_before_it_is_writable_at_level_3() {
    opened_outside_the_lock_not_guarded_again(Some(3));
}

/// `level`: `None` for [`guard_lock_split`] on for the fault, else the
/// `map_decouple` level of every thread of the test.
fn opened_outside_the_lock_not_guarded_again(level: Option<u8>) {
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::System::Memory::{CreateFileMappingW, FILE_MAP_WRITE, MapViewOfFile};
    const SIZE: usize = 2 * BLOCK;
    // SAFETY: a fresh pagefile section mapped once; closed by `drop_views`.
    let (section, view) = unsafe {
        let section = CreateFileMappingW(INVALID_HANDLE_VALUE, std::ptr::null(), PAGE_READWRITE, 0, SIZE as u32, std::ptr::null());
        assert!(!section.is_null());
        let view = MapViewOfFile(section, FILE_MAP_WRITE, 0, 0, SIZE).Value as usize;
        assert_ne!(view, 0);
        crate::inplace::title_memory_view(view, SIZE, section as usize, 0);
        (section as usize, view)
    };
    let b = view / BLOCK + 1;
    map_decouple_here(level);
    assert!(guard(view, view + SIZE).is_some());
    assert_eq!(guard(view, view + SIZE), Some(Vec::new()));
    assert!(!writable(view + BLOCK));
    // The note under the lock, the protection not changed yet.
    {
        let mut g = guards();
        assert!(open_alone_here(&g, b));
        open_alone_note(&mut g, b);
        g.opened(b);
    }
    assert!(!writable(view + BLOCK) && PROTECTED.any(b, b + 1) && opening(b));
    // Asked meanwhile: written, and left as it is (not read-only again
    // by our hand, not clean).
    assert_eq!(guard(view, view + SIZE), Some(vec![view / PAGE + 1]));
    {
        let g = guards();
        assert!(!g.protected.contains(b) && !g.clean.contains(b));
    }
    assert_eq!(guard(view, view + SIZE), Some(vec![view / PAGE + 1]), "still written");
    // A kernel write waits until the block is writable.
    let kernel = std::thread::spawn(move || {
        map_decouple_here(level);
        writing(view + BLOCK, 16);
        writable(view + BLOCK)
    });
    std::thread::sleep(std::time::Duration::from_millis(50));
    assert!(!kernel.is_finished(), "the kernel's write waits for the opening");
    open_alone_finish(b);
    assert!(kernel.join().unwrap(), "writable for the kernel");
    assert!(!opening(b) && !PROTECTED.any(b, b + 1));
    // Guarded again by the next asking, and a write faults and is seen.
    assert_eq!(guard(view, view + SIZE), Some(vec![view / PAGE + 1]));
    assert!(!writable(view + BLOCK));
    if level.is_none() {
        GUARD_LOCK_SPLIT_TEST.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
    let opens = SPLIT_STATS[SPLIT_OPENS].load(std::sync::atomic::Ordering::Relaxed);
    // SAFETY: our view; the handler opens the block.
    unsafe { ((view + BLOCK + 8) as *mut u8).write(7) };
    assert!(writable(view + BLOCK) && !writable(view));
    assert!(SPLIT_STATS[SPLIT_OPENS].load(std::sync::atomic::Ordering::Relaxed) > opens, "opened outside the lock");
    assert_eq!(guard(view, view + SIZE), Some(vec![view / PAGE + 1]));
    if level.is_none() {
        GUARD_LOCK_SPLIT_TEST.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
    drop_views(section, &[view], SIZE);
    map_decouple_here(None);
}

/// The free hook waits for an opening outside the lock, with a length
/// and without one: the caller frees the memory right after it.
#[test]
fn freeing_waits_for_a_block_being_opened_outside_the_lock() {
    freeing_waits_for_an_opening(None);
}

/// The same, the freeing thread at `map_decouple=3` (its free walks
/// before the lock, and its wait sleeps after 20 ms).
#[test]
fn freeing_waits_for_a_block_being_opened_outside_the_lock_at_level_3() {
    freeing_waits_for_an_opening(Some(3));
}

fn freeing_waits_for_an_opening(level: Option<u8>) {
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::System::Memory::{CreateFileMappingW, FILE_MAP_WRITE, MapViewOfFile};
    const SIZE: usize = 2 * BLOCK;
    for len in [SIZE, 0] {
        // SAFETY: a fresh pagefile section mapped once; closed by `drop_views`.
        let (section, view) = unsafe {
            let section =
                CreateFileMappingW(INVALID_HANDLE_VALUE, std::ptr::null(), PAGE_READWRITE, 0, SIZE as u32, std::ptr::null());
            assert!(!section.is_null());
            let view = MapViewOfFile(section, FILE_MAP_WRITE, 0, 0, SIZE).Value as usize;
            assert_ne!(view, 0);
            crate::inplace::title_memory_view(view, SIZE, section as usize, 0);
            (section as usize, view)
        };
        let b = view / BLOCK + 1;
        assert!(guard(view, view + SIZE).is_some());
        assert_eq!(guard(view, view + SIZE), Some(Vec::new()));
        {
            let mut g = guards();
            assert!(open_alone_here(&g, b));
            open_alone_note(&mut g, b);
            g.opened(b);
        }
        let freeing = std::thread::spawn(move || {
            map_decouple_here(level);
            title_memory_freed(view, len)
        });
        std::thread::sleep(std::time::Duration::from_millis(50));
        let waited = !freeing.is_finished();
        // Before any assertion: other tests wait for openings too.
        open_alone_finish(b);
        freeing.join().unwrap();
        assert!(waited, "the free hook waits for the opening (len {len})");
        assert!(!opening(b) && writable(view + BLOCK));
        drop_views(section, &[view], SIZE);
    }
}

/// A fresh pagefile section of `size` bytes mapped once, told as title
/// memory; closed by `drop_views`.
fn one_view(size: usize) -> (usize, usize) {
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::System::Memory::{CreateFileMappingW, FILE_MAP_WRITE, MapViewOfFile};
    // SAFETY: a fresh section, mapped once.
    unsafe {
        let section = CreateFileMappingW(INVALID_HANDLE_VALUE, std::ptr::null(), PAGE_READWRITE, 0, size as u32, std::ptr::null());
        assert!(!section.is_null());
        let view = MapViewOfFile(section, FILE_MAP_WRITE, 0, 0, size).Value as usize;
        assert_ne!(view, 0);
        crate::inplace::title_memory_view(view, size, section as usize, 0);
        (section as usize, view)
    }
}

/// `open_unlocked`: a copy's opening of a block guarded alone takes no
/// lock; the block is writable, told as written by the next asking
/// (which settles its notes) and not by its bits meanwhile, and guarded
/// again after that. With the switch off on the thread, the old path.
#[test]
fn an_opening_for_writing_outside_the_lock_is_told_and_settled() {
    use std::sync::atomic::Ordering::SeqCst;
    const SIZE: usize = 2 * BLOCK;
    OPEN_UNLOCKED_HERE.set(Some(true));
    let (section, view) = one_view(SIZE);
    let b = view / BLOCK + 1;
    assert!(guard(view, view + SIZE).is_some());
    assert_eq!(guard(view, view + SIZE), Some(Vec::new()));
    assert!(!writable(view + BLOCK) && SOLE.any(b, b + 1), "guarded alone");
    let (taken, opened) = (TAKEN_HERE.get(), OPENS[0].load(SeqCst));
    opened_for_writing(view + BLOCK + 8);
    assert_eq!(TAKEN_HERE.get(), taken, "no take of the guards' lock");
    assert!(OPENS[0].load(SeqCst) > opened);
    assert!(writable(view + BLOCK) && !writable(view), "that block only");
    // (Settled by the next take of the lock, which another test's thread
    // may make first: `UNSETTLED` is not looked at here.)
    assert!(!PROTECTED.any(b, b + 1) && !opening(b) && !SOLE.any(b, b + 1));
    assert!(!published(view + BLOCK, view + SIZE), "not known by its bits");
    // SAFETY: our view, writable.
    unsafe { ((view + BLOCK + 8) as *mut u8).write_volatile(9) };
    // Told by the next asking, which settles it first; guarded again.
    assert_eq!(guard(view, view + SIZE), Some(vec![view / PAGE + 1]));
    assert!(!UNSETTLED.any(b, b + 1));
    assert!(!writable(view + BLOCK) && SOLE.any(b, b + 1), "guarded alone again");
    assert_eq!(guard(view, view + SIZE), Some(Vec::new()));
    // The second time with the switch off: a take of the lock, as before.
    OPEN_UNLOCKED_HERE.set(Some(false));
    let taken = TAKEN_HERE.get();
    opened_for_writing(view + BLOCK + 8);
    assert!(TAKEN_HERE.get() > taken && writable(view + BLOCK));
    assert_eq!(guard(view, view + SIZE), Some(vec![view / PAGE + 1]));
    OPEN_UNLOCKED_HERE.set(None);
    drop_views(section, &[view], SIZE);
}

/// `open_unlocked`: a block whose pages another view shows is never
/// guarded alone; its copy's opening takes the lock (counted as fallen
/// back), and the other view is told as written.
#[test]
fn an_aliased_block_opens_for_writing_under_the_lock() {
    use std::sync::atomic::Ordering::SeqCst;
    const SIZE: usize = 2 * BLOCK;
    OPEN_UNLOCKED_HERE.set(Some(true));
    let (section, one, two) = two_views(SIZE);
    let b = one / BLOCK + 1;
    for _ in 0..4 {
        let _ = (guard(one, one + SIZE), guard(two, two + SIZE));
    }
    assert_eq!(guard(two, two + SIZE), Some(Vec::new()));
    assert!(!writable(one + BLOCK) && !writable(two + BLOCK));
    assert!(!SOLE.any(b, b + 1) && !SOLE.any(two / BLOCK + 1, two / BLOCK + 2), "aliased: not alone");
    let (taken, declined) = (TAKEN_HERE.get(), OPENS[3].load(SeqCst));
    opened_for_writing(one + BLOCK + 8);
    assert!(TAKEN_HERE.get() > taken, "under the lock");
    assert!(OPENS[3].load(SeqCst) > declined, "counted as fallen back");
    assert!(writable(one + BLOCK));
    // SAFETY: our view, writable.
    unsafe { ((one + BLOCK + 8) as *mut u8).write_volatile(5) };
    assert!(guard(two, two + SIZE).unwrap().contains(&(two / PAGE + 1)), "the other view is told");
    OPEN_UNLOCKED_HERE.set(None);
    drop_views(section, &[one, two], SIZE);
}

/// `alias_protect_unlocked`: a write fault on a block whose page another
/// view shows notes every view under the lock (before any is writable,
/// none clean, none known by its bits) and changes the protection after
/// letting go. Meanwhile both views are told as written, the block is not
/// guarded again, and a kernel write and a free of the range wait. Then a
/// real fault goes the same way (counted), and with the switch off it
/// opens under the lock (counted as such).
#[test]
fn an_aliased_fault_notes_every_view_and_opens_outside_the_lock() {
    use std::sync::atomic::Ordering::SeqCst;
    const SIZE: usize = 2 * BLOCK;
    map_decouple_here(Some(3));
    ALIAS_HERE.set(Some(true));
    let (section, one, two) = two_views(SIZE);
    let (b, o) = (one / BLOCK + 1, two / BLOCK + 1);
    // (Asked as a refresh asks: what turns clean is known by its bits,
    // which a light refresh reads with no lock.)
    let settle = || {
        for _ in 0..4 {
            let _ = (writes(one, one + SIZE, true), writes(two, two + SIZE, true));
        }
        assert_eq!(guard(one, one + SIZE), Some(Vec::new()));
        assert_eq!(guard(two, two + SIZE), Some(Vec::new()));
        assert!(!writable(one + BLOCK) && !writable(two + BLOCK));
    };
    settle();
    assert!(published(two + BLOCK, two + SIZE), "the other view known by its bits before");
    let one_view = open_one_view();
    let opened = {
        let mut g = guards();
        assert!(g.aliased.contains(b));
        let opened = open_aliased_note(&mut g, b).expect("noted outside the lock");
        g.opened(b);
        opened
    };
    assert_eq!(opened, if one_view { vec![b] } else { vec![b.min(o), b.max(o)] });
    {
        let g = guards();
        assert!(!g.protected.contains(b) && !g.clean.contains(b) && !g.clean.contains(o), "every view noted first");
        assert_eq!(g.protected.contains(o), one_view, "the other view stays read-only only with open_one_view");
    }
    assert!(!writable(one + BLOCK) && opening(b) && PROTECTED.any(b, b + 1), "not writable yet");
    assert!(!published(one + BLOCK, one + SIZE) && !published(two + BLOCK, two + SIZE), "not known by its bits");
    // Asked meanwhile: written at both views, and not guarded again.
    assert!(guard(one, one + SIZE).unwrap().contains(&(one / PAGE + 1)));
    assert!(guard(two, two + SIZE).unwrap().contains(&(two / PAGE + 1)));
    assert!(!guards().protected.contains(b) && opening(b) && !writable(one + BLOCK));
    // A kernel write of the range and a free of it wait for the change.
    let kernel = std::thread::spawn(move || {
        writing(one + BLOCK, 16);
        writable(one + BLOCK)
    });
    let freeing = std::thread::spawn(move || {
        title_memory_freed(one + BLOCK, BLOCK);
        !opening(one / BLOCK + 1)
    });
    std::thread::sleep(std::time::Duration::from_millis(50));
    let waiting = (!kernel.is_finished(), !freeing.is_finished());
    for &block in &opened {
        open_alone_finish(block);
    }
    assert!(kernel.join().unwrap() && freeing.join().unwrap());
    assert_eq!(waiting, (true, true), "the kernel's write and the free wait for the opening");
    assert!(!opening(b) && !PROTECTED.any(b, b + 1) && writable(one + BLOCK));
    // A real fault, the same way.
    settle();
    let (out, under) = (ALIAS_STATS[ALIAS_FAULTS_OUT].load(SeqCst), ALIAS_STATS[ALIAS_FAULTS_UNDER].load(SeqCst));
    // SAFETY: our view; the handler opens the block.
    unsafe { ((one + BLOCK + 8) as *mut u8).write_volatile(7) };
    assert!(writable(one + BLOCK) && !opening(b));
    assert!(ALIAS_STATS[ALIAS_FAULTS_OUT].load(SeqCst) > out, "opened outside the lock");
    assert!(guard(two, two + SIZE).unwrap().contains(&(two / PAGE + 1)), "the other view is told");
    // SAFETY: the same bytes through the other view.
    assert_eq!(unsafe { ((two + BLOCK + 8) as *const u8).read_volatile() }, 7);
    // The switch off: under the lock, as before.
    ALIAS_HERE.set(Some(false));
    settle();
    // SAFETY: our view; the handler opens the block.
    unsafe { ((two + BLOCK + 16) as *mut u8).write_volatile(8) };
    assert!(writable(two + BLOCK));
    assert!(ALIAS_STATS[ALIAS_FAULTS_UNDER].load(SeqCst) > under, "under the lock with the switch off");
    assert!(guard(one, one + SIZE).unwrap().contains(&(one / PAGE + 1)), "the first view is told");
    ALIAS_HERE.set(None);
    map_decouple_here(None);
    drop_views(section, &[one, two], SIZE);
}

/// `alias_protect_unlocked`: an asking that arms a run with another view
/// outside the lock, whose change of that view fails, leaves the run's
/// block that rests on it not clean (told as written until it can be
/// covered), and the view not guarded; once the view can be made
/// read-only the block is clean, and a write through the view is told.
#[test]
fn an_armed_view_that_fails_leaves_what_rests_on_it_written() {
    use std::sync::atomic::Ordering::SeqCst;
    const SIZE: usize = 2 * BLOCK;
    ALIAS_HERE.set(Some(true));
    GUARD_OUTSIDE_HERE.set(Some(true));
    let (section, one, two) = two_views(SIZE);
    let (b, o) = (one / BLOCK + 1, two / BLOCK + 1);
    // (One test at a time makes a view fail: the setting is shared.)
    let _fail = SLOW_OPEN_ONE.lock().unwrap_or_else(|e| e.into_inner());
    FAIL_VIEW_TEST.store(o, SeqCst);
    let runs = ALIAS_STATS[ALIAS_RUNS_OUT].load(SeqCst);
    let first = guard(one, one + SIZE).unwrap();
    assert!(first.contains(&(one / PAGE + 1)));
    assert!(ALIAS_STATS[ALIAS_RUNS_OUT].load(SeqCst) > runs, "armed outside the lock");
    let notes = {
        let g = guards();
        (g.protected.contains(b), g.clean.contains(b), g.protected.contains(o), g.arming.contains(o), g.arming.contains(b))
    };
    assert_eq!(notes, (true, false, false, false, false), "read-only, not clean; the view not guarded; nothing armed left");
    assert!(!writable(one + BLOCK) && writable(two + BLOCK) && !PROTECTED.any(o, o + 1));
    assert!(guard(one, one + SIZE).unwrap().contains(&(one / PAGE + 1)), "still told as written");
    // SAFETY: the other view, writable: no fault, and told.
    unsafe { ((two + BLOCK + 8) as *mut u8).write_volatile(3) };
    assert!(guard(one, one + SIZE).unwrap().contains(&(one / PAGE + 1)), "a write through the view is told");
    FAIL_VIEW_TEST.store(0, SeqCst);
    for _ in 0..4 {
        let _ = guard(one, one + SIZE);
    }
    assert_eq!(guard(one, one + SIZE), Some(Vec::new()), "covered now");
    assert!(!writable(two + BLOCK), "the view read-only");
    // SAFETY: the other view; the handler opens it.
    unsafe { ((two + BLOCK + 8) as *mut u8).write_volatile(4) };
    assert!(guard(one, one + SIZE).unwrap().contains(&(one / PAGE + 1)), "a write through the view is told");
    GUARD_OUTSIDE_HERE.set(None);
    ALIAS_HERE.set(None);
    drop_views(section, &[one, two], SIZE);
}

/// `alias_protect_unlocked`: while an asking arms a block and another view
/// of its page outside the lock, another asking's cover does not count the
/// armed view, and a change of mapping of the view's range and a free of
/// the block's range wait until the arming is done: no protection change
/// lands on what is mapped there next.
#[test]
fn a_change_of_mapping_and_a_free_wait_for_an_arming_with_other_views() {
    const SIZE: usize = 2 * BLOCK;
    ALIAS_HERE.set(Some(true));
    let (section, one, two) = two_views(SIZE);
    let (p, x) = (one / BLOCK, two / BLOCK);
    let mut arming = Arming::new(true);
    {
        let mut g = guards();
        guard_run(&mut g, p, p + 1, true, &mut arming);
        assert!(ALIAS_ARMINGS.load(std::sync::atomic::Ordering::SeqCst) > 0);
        assert!(g.arming.contains(p) && g.arming.contains(x) && g.protected.contains(x));
        assert!(!protect_alias(&mut g, x), "armed by another asking: not counted as read-only");
    }
    let unmapping = std::thread::spawn(move || {
        let _changing = title_memory_remapping();
        title_memory_unmapping(two, BLOCK);
        let g = guards();
        g.arming.range(x..x + 1).next().is_none()
    });
    let freeing = std::thread::spawn(move || {
        title_memory_freed(one, BLOCK);
        let g = guards();
        g.arming.range(p..p + 1).next().is_none()
    });
    std::thread::sleep(std::time::Duration::from_millis(50));
    let waiting = (!unmapping.is_finished(), !freeing.is_finished());
    arming.finish();
    let (unmapped, freed) = (unmapping.join().unwrap(), freeing.join().unwrap());
    assert_eq!(waiting, (true, true), "both wait for the arming");
    assert!(unmapped && freed, "nothing armed there when they went on");
    // The free opened the block; the unmapping took the view's notes
    // (and left it read-only until it goes).
    assert!(writable(one));
    ALIAS_HERE.set(None);
    drop_views(section, &[one, two], SIZE);
}

/// `port_guard` `skip`: while an asking arms a block
/// and another view of its page outside the lock, another asking of
/// either view does not wait for it: both blocks are told as written and
/// left as they are (nothing published, the armed view not covered nor
/// noted clean, and a third view of the page, which that arming does not
/// hold, not made read-only for the armed view's sake). Once the arming
/// is done the view is told as written again, then covered. Without
/// `skip` the asking waits for the arming (the old path) and the run's
/// block is clean by then.
#[test]
fn an_asking_passes_another_askings_arming_and_tells_it_written() {
    use std::sync::atomic::Ordering::SeqCst;
    use windows_sys::Win32::System::Memory::{FILE_MAP_WRITE, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile, UnmapViewOfFile};
    const SIZE: usize = 2 * BLOCK;
    let told_at = |told: &(u64, Vec<(usize, u64)>), page: usize| told.1.iter().find(|w| w.0 == page).map_or(0, |w| w.1);
    for skip in [true, false] {
        ALIAS_HERE.set(Some(true));
        GUARD_OUTSIDE_HERE.set(Some(true));
        PORT_HERE.set(Some((skip, false)));
        let (section, one, two) = two_views(SIZE);
        let (p, x) = (one / BLOCK, two / BLOCK);
        // A third view of the first block (a fresh view is writable).
        // SAFETY: a view of the section's first block, unmapped below.
        let third = unsafe { MapViewOfFile(section as _, FILE_MAP_WRITE, 0, 0, BLOCK).Value as usize };
        assert_ne!(third, 0);
        title_memory_remapped(third, BLOCK);
        crate::inplace::title_memory_view(third, BLOCK, section, 0);
        // Another asking's arming of the run `p` and of its view `x`
        // only, as `guard_run` notes them (`arm_run`, `alias_note`).
        let mut arming = Arming::new(true);
        {
            let mut g = guards();
            arming.with_aliases();
            arm_run(&mut g, p, p + 1, &mut arming);
            assert!(alias_note(&mut g, x, p, &mut arming));
            assert!(g.arming.contains(p) && g.arming.contains(x), "skip {skip}: armed with its view");
            assert!(g.clean.contains(p) && !g.clean.contains(x) && !g.arming.contains(third / BLOCK));
        }
        let [left, waits] = [PS_LEFT, PS_WAITS].map(|i| PORT_STATS[i].load(SeqCst));
        let asking = std::thread::spawn(move || {
            PORT_HERE.set(Some((skip, false)));
            ALIAS_HERE.set(Some(true));
            GUARD_OUTSIDE_HERE.set(Some(true));
            let told = [one, two].map(|v| writes(v, v + BLOCK, true).expect("a view"));
            PORT_HERE.set(None);
            ALIAS_HERE.set(None);
            GUARD_OUTSIDE_HERE.set(None);
            told
        });
        let began = std::time::Instant::now();
        let patience = std::time::Duration::from_millis(if skip { 2000 } else { 200 });
        while !asking.is_finished() && began.elapsed() < patience {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let went_on = asking.is_finished();
        if went_on {
            let g = guards();
            let notes = (g.arming.contains(p), g.arming.contains(x), g.clean.contains(p), g.clean.contains(x), g.protected.contains(x));
            assert_eq!(notes, (true, true, true, false, true), "skip {skip}: the arming's notes as they were");
            assert!(!PUBLISHED.any(p, p + 1) && !PUBLISHED.any(x, x + 1), "skip {skip}: nothing published of it");
            assert!(writable(third), "skip {skip}: the third view left as it is");
        }
        arming.finish();
        let told = asking.join().unwrap();
        assert_eq!(went_on, skip, "skip {skip}: waited for the arming only without skip");
        if skip {
            assert_eq!(told_at(&told[0], p), told[0].0, "the run's block told as written");
            assert_eq!(told_at(&told[1], x), told[1].0, "the armed view told as written");
            assert!(PORT_STATS[PS_LEFT].load(SeqCst) >= left + 2, "both left as they are");
            // The view is not clean yet: told again, then covered.
            let again = writes(two, two + BLOCK, true).expect("a view");
            assert!(told_at(&again, x) > told[1].0, "the view told again once armed");
        } else {
            assert!(told_at(&told[0], p) < told[0].0, "clean once the arming was waited for");
            assert!(PORT_STATS[PS_WAITS].load(SeqCst) > waits, "the wait counted");
        }
        assert!(!writable(one) && !writable(two), "skip {skip}: read-only");
        {
            let g = guards();
            assert!(!g.arming.contains(p) && !g.arming.contains(x), "skip {skip}: nothing armed left");
        }
        {
            let _changing = title_memory_remapping();
            title_memory_unmapping(third, BLOCK);
            // SAFETY: the third view mapped above.
            unsafe { UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS { Value: third as *mut _ }) };
        }
        PORT_HERE.set(None);
        ALIAS_HERE.set(None);
        GUARD_OUTSIDE_HERE.set(None);
        drop_views(section, &[one, two], SIZE);
    }
}

/// `port_guard` `free`: an arming that is done with the guards' lock free
/// settles its notes at once; one done while another thread holds the
/// lock does not wait for it: its run is read-only when it returns, and
/// its notes are settled by the lock's next holder before that looks at
/// anything (here a view whose change failed: not guarded, the block that
/// rested on it not clean, nothing armed left). The holder of before
/// still saw the notes of the arming as they were.
#[test]
fn an_arming_done_while_the_lock_is_held_is_settled_by_its_next_holder() {
    use std::sync::atomic::Ordering::SeqCst;
    const SIZE: usize = 2 * BLOCK;
    ALIAS_HERE.set(Some(true));
    GUARD_OUTSIDE_HERE.set(Some(true));
    PORT_HERE.set(Some((false, true)));
    // (Not the first arming with `free`, which takes the lock as before:
    // the test of it is below.)
    FREE_EVER.store(true, SeqCst);
    // (One test at a time makes a view fail: the setting is shared.)
    let _fail = SLOW_OPEN_ONE.lock().unwrap_or_else(|e| e.into_inner());
    {
        let (section, one, two) = two_views(SIZE);
        let (p, x) = (one / BLOCK, two / BLOCK);
        let now = PORT_STATS[PS_NOW].load(SeqCst);
        let mut arming = Arming::new(true);
        {
            let mut g = guards();
            guard_run(&mut g, p, p + 1, true, &mut arming);
        }
        arming.finish();
        assert!(PORT_STATS[PS_NOW].load(SeqCst) > now, "settled at once");
        assert!(!writable(one) && !writable(two));
        {
            let g = guards();
            assert!(!g.arming.contains(p) && !g.arming.contains(x) && g.clean.contains(p) && g.protected.contains(x));
        }
        drop_views(section, &[one, two], SIZE);
    }
    let (section, one, two) = two_views(SIZE);
    let (p, x) = (one / BLOCK, two / BLOCK);
    FAIL_VIEW_TEST.store(x, SeqCst);
    let mut arming = Arming::new(true);
    {
        let mut g = guards();
        guard_run(&mut g, p, p + 1, true, &mut arming);
    }
    let (held_tx, held_rx) = std::sync::mpsc::channel::<()>();
    let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
    let holder = std::thread::spawn(move || {
        let g = guards();
        held_tx.send(()).unwrap();
        // (Let go after 2 s at most: a failing test does not hang.)
        let _ = go_rx.recv_timeout(std::time::Duration::from_secs(2));
        (g.arming.contains(p), g.arming.contains(x))
    });
    held_rx.recv().unwrap();
    let [queued, applied] = [PS_QUEUED, PS_APPLIED].map(|i| PORT_STATS[i].load(SeqCst));
    let began = std::time::Instant::now();
    arming.finish();
    let took = began.elapsed();
    let left = ARM_DONE_N.load(SeqCst);
    let protections = (writable(one), writable(two));
    go_tx.send(()).unwrap();
    let seen = holder.join().unwrap();
    FAIL_VIEW_TEST.store(0, SeqCst);
    assert!(took < std::time::Duration::from_secs(1), "the arming did not wait for the lock: {took:?}");
    assert!(PORT_STATS[PS_QUEUED].load(SeqCst) > queued && left > 0, "left to the next holder");
    assert_eq!(protections, (false, true), "the run read-only, the view's change failed");
    assert_eq!(seen, (true, true), "the holder of before saw the arming's notes as they were");
    {
        let g = guards();
        assert!(!g.arming.contains(p) && !g.arming.contains(x), "settled before the next holder looks");
        assert!(!g.protected.contains(x) && !g.clean.contains(x), "the failed view not guarded");
        assert!(g.protected.contains(p) && !g.clean.contains(p), "what rested on it not clean");
    }
    assert!(PORT_STATS[PS_APPLIED].load(SeqCst) > applied);
    assert_eq!(ARM_DONE_N.load(SeqCst), 0);
    assert!(!PROTECTED.any(x, x + 1) && !PUBLISHED.any(p, p + 1));
    // Told as written until the view can be covered.
    assert!(guard(one, one + SIZE).unwrap().contains(&(one / PAGE)));
    PORT_HERE.set(None);
    ALIAS_HERE.set(None);
    GUARD_OUTSIDE_HERE.set(None);
    drop_views(section, &[one, two], SIZE);
}

/// `port_guard` `free`: our write that waits for an arming of its block
/// ([`settled`]) goes on when the arming's notes are left to the lock's
/// next holder (it takes the lock again, which settles them first) and
/// finds its block writable; once `free` was on, a change of mapping
/// waits for an arming of its range with no other view too (G3: its
/// notes, and a restore of a block opened meanwhile, never come after
/// the range went).
#[test]
fn waiters_for_an_arming_go_on_when_its_notes_are_left_to_the_next_holder() {
    const SIZE: usize = 2 * BLOCK;
    GUARD_OUTSIDE_HERE.set(Some(true));
    ALIAS_HERE.set(Some(false));
    PORT_HERE.set(Some((false, true)));
    // (Not the first arming with `free`, which takes the lock as before:
    // the test of it is below.)
    FREE_EVER.store(true, std::sync::atomic::Ordering::SeqCst);
    let (section, view) = one_view(SIZE);
    let b = view / BLOCK;
    let arm = |b: usize| {
        let mut arming = Arming::new(false);
        let mut g = guards();
        g.protected.remove(b);
        g.clean.remove(b);
        PROTECTED.clear(b);
        guard_run(&mut g, b, b + 1, true, &mut arming);
        assert!(g.arming.contains(b));
        arming
    };
    let arming = arm(b);
    let ours = std::thread::spawn(move || {
        writing(view, 8);
        writable(view)
    });
    std::thread::sleep(std::time::Duration::from_millis(50));
    let waited = !ours.is_finished();
    let (held_tx, held_rx) = std::sync::mpsc::channel::<()>();
    let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
    let holder = std::thread::spawn(move || {
        let g = guards();
        held_tx.send(()).unwrap();
        let _ = go_rx.recv_timeout(std::time::Duration::from_secs(2));
        drop(g);
    });
    held_rx.recv().unwrap();
    arming.finish();
    let left = ARM_DONE_N.load(std::sync::atomic::Ordering::SeqCst);
    std::thread::sleep(std::time::Duration::from_millis(20));
    let still = !ours.is_finished();
    go_tx.send(()).unwrap();
    holder.join().unwrap();
    assert!(ours.join().unwrap(), "writable for our write");
    assert!(waited && still, "ours waited for the arming, then for the lock");
    assert!(left > 0, "the arming's notes were left to the next holder");
    assert!(guards().arming.range(b..b + 1).next().is_none());
    // A change of mapping and a lone arming of its range.
    let arming = arm(b + 1);
    let unmapping = std::thread::spawn(move || {
        let _changing = title_memory_remapping();
        title_memory_unmapping(view + BLOCK, BLOCK);
        let g = guards();
        g.arming.range(b + 1..b + 2).next().is_none() && g.disturbed.range(b + 1..b + 2).next().is_none()
    });
    std::thread::sleep(std::time::Duration::from_millis(50));
    let waiting = !unmapping.is_finished();
    arming.finish();
    assert!(unmapping.join().unwrap(), "nothing armed there when it went on");
    assert!(waiting, "the change of mapping waited for the lone arming");
    PORT_HERE.set(None);
    ALIAS_HERE.set(None);
    GUARD_OUTSIDE_HERE.set(None);
    drop_views(section, &[view], SIZE);
}

/// `port_guard` `free`, the first time it is on (a review's
/// P1): our write that waits for an arming read `free` as never on yet
/// and holds the guards' lock, about to wait untimed, when that arming
/// is done as the first with `free`. The arming takes the lock as before
/// (which our write lets go only by waiting), so its telling finds our
/// write waiting: it goes on. (Left to the next holder instead, the
/// telling came before the wait, and our write slept until some other
/// arming.) The next arming with `free` does not wait for the lock.
#[test]
fn the_first_arming_with_free_tells_a_waiter_that_was_about_to_wait_untimed() {
    use std::sync::atomic::Ordering::SeqCst;
    const SIZE: usize = BLOCK;
    GUARD_OUTSIDE_HERE.set(Some(true));
    ALIAS_HERE.set(Some(false));
    PORT_HERE.set(Some((false, true)));
    // (As the first with `free`, whatever ran in this process before.)
    FREE_FIRST_HERE.set(true);
    let (section, view) = one_view(SIZE);
    let b = view / BLOCK;
    let arm = |b: usize| {
        let mut arming = Arming::new(false);
        let mut g = guards();
        g.protected.remove(b);
        g.clean.remove(b);
        PROTECTED.clear(b);
        guard_run(&mut g, b, b + 1, true, &mut arming);
        assert!(g.arming.contains(b));
        arming
    };
    let arming = arm(b);
    let (about_tx, about_rx) = std::sync::mpsc::channel::<()>();
    let (done_tx, done_rx) = std::sync::mpsc::channel::<bool>();
    let ours = std::thread::spawn(move || {
        FREE_FIRST_HERE.set(true);
        // Kept with the lock between its read of `free` and its wait,
        // long enough for the arming to be done meanwhile.
        BEFORE_UNTIMED_WAIT_HERE.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || {
                let _ = about_tx.send(());
                std::thread::sleep(std::time::Duration::from_millis(300));
            }));
        });
        writing(view, 8);
        let _ = done_tx.send(writable(view));
    });
    about_rx.recv_timeout(std::time::Duration::from_secs(5)).expect("our write waits for the arming");
    let [queued, taken] = [PS_QUEUED, PS_TAKEN].map(|i| PORT_STATS[i].load(SeqCst));
    let began = std::time::Instant::now();
    arming.finish();
    let took = began.elapsed();
    let woken = done_rx.recv_timeout(std::time::Duration::from_secs(2));
    // (A failing test does not hang: told once more.)
    ARMED.notify_all();
    ours.join().unwrap();
    assert_eq!(woken, Ok(true), "our write was told, and found its block writable");
    assert!(took >= std::time::Duration::from_millis(100), "the first arming with `free` waited for the lock: {took:?}");
    assert!(PORT_STATS[PS_TAKEN].load(SeqCst) > taken, "settled after a take that may wait");
    assert!(guards().arming.range(b..b + 1).next().is_none());
    // The next arming with `free` is not the first: with the lock held
    // by another it does not wait, its notes are left to the next
    // holder.
    FREE_FIRST_HERE.set(false);
    assert!(FREE_EVER.load(SeqCst), "`free` was on");
    let arming = arm(b);
    let (held_tx, held_rx) = std::sync::mpsc::channel::<()>();
    let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
    let holder = std::thread::spawn(move || {
        let g = guards();
        held_tx.send(()).unwrap();
        let _ = go_rx.recv_timeout(std::time::Duration::from_secs(2));
        drop(g);
    });
    held_rx.recv().unwrap();
    let began = std::time::Instant::now();
    arming.finish();
    let took = began.elapsed();
    go_tx.send(()).unwrap();
    holder.join().unwrap();
    assert!(took < std::time::Duration::from_secs(1), "the next one did not wait for the lock: {took:?}");
    assert!(PORT_STATS[PS_QUEUED].load(SeqCst) > queued, "left to the next holder");
    assert!(guards().arming.range(b..b + 1).next().is_none(), "settled before the next holder looks");
    PORT_HERE.set(None);
    ALIAS_HERE.set(None);
    GUARD_OUTSIDE_HERE.set(None);
    drop_views(section, &[view], SIZE);
}

/// `port_guard`, randomized: the race of the aliased blocks
/// ([`aliased_race`]) with the switch's parts mixed over the threads
/// (both, `skip`, `free`, neither), as a live switch leaves them.
#[test]
fn port_guard_races_writers_refreshers_and_mappings() {
    use std::sync::atomic::Ordering::SeqCst;
    let before = [PS_NOW, PS_QUEUED, PS_LEFT, PS_PASSED].map(|i| PORT_STATS[i].load(SeqCst));
    aliased_race_ported(None, true);
    let after = [PS_NOW, PS_QUEUED, PS_LEFT, PS_PASSED].map(|i| PORT_STATS[i].load(SeqCst));
    assert!(after[0] + after[1] > before[0] + before[1], "no arming settled the `free` way");
    eprintln!(
        "port_guard race: settled at once {}, left {}, blocks passed {}, askings passed {}",
        after[0] - before[0],
        after[1] - before[1],
        after[2] - before[2],
        after[3] - before[3]
    );
}

/// The frame line says what `port_guard` did (its part alone).
#[test]
fn the_guard_lock_line_counts_port_guard() {
    assert_eq!(
        port_guard_part("1", [12.0, 30.0, 0.0, 0.0, 200.0, 25.0, 25.0, 0.0, 0.0, 1.0]),
        "port_guard=1: askings past another's arming 12.0 (30.0 blocks told as written and left), askings that waited for one 0.0 (0.000 ms); armings settled at once 200.0, left to the next holder 25.0 (25.0 settled by it, 1.0 timed waits ran out), settled after a take that may wait 0.0 (waited 0.000 ms)"
    );
    assert!(port_guard_part("0", [0.0, 0.0, 3.0, 1_500_000.0, 0.0, 0.0, 0.0, 225.0, 2_250_000.0, 0.0]).contains(
        "askings that waited for one 3.0 (1.500 ms); armings settled at once 0.0, left to the next holder 0.0 (0.0 settled by it, 0.0 timed waits ran out), settled after a take that may wait 225.0 (waited 2.250 ms)"
    ));
}

/// The frame line says how aliased blocks went (its part alone).
#[test]
fn the_guard_lock_line_counts_aliased_protection_changes() {
    assert_eq!(
        alias_protect_part("1", [228.0, 4.0, 230.0, 12.0, 5.0, 300_000.0, 1_500_000.0, 60_000.0]),
        "alias_protect_unlocked=1: aliased faults 228.0 protected unlocked (notes 0.300 ms under the lock, changes 1.500 ms outside), 4.0 under the lock (fell back or off); aliased guards 230.0 blocks armed outside the lock (12.0 other views, 0.060 ms), 5.0 under it"
    );
    // The sides alone, as the switch names them.
    assert!(alias_protect_part("fault", [0.0; 8]).starts_with("alias_protect_unlocked=fault: "));
}

/// `alias_protect_unlocked`, randomized: one page range shown at two
/// views, writer threads write through either (faulting, or opened for
/// the kernel first) and ask at either, each turning the switch on and
/// off for itself; a refresher keeps a copy of each view from what its
/// askings tell; askers guard both again; a mapper maps a third view of
/// one block at a time, writes it, asks, and unmaps it. Every write is
/// told by the writer's next asking at either view, the unmapping finds
/// nothing being opened or armed in its range, and the copies end equal
/// to the views (and the views to each other).
#[test]
fn aliased_protection_outside_the_lock_races_writers_refreshers_and_mappings() {
    aliased_race(None);
}

/// The same with the switch off on every thread (the old path).
#[test]
fn aliased_protection_under_the_lock_races_writers_refreshers_and_mappings() {
    aliased_race(Some(false));
}

/// `fixed`: the switch as given on every thread; `None`: flipped as
/// above.
fn aliased_race(fixed: Option<bool>) {
    aliased_race_ported(fixed, false);
}

/// [`aliased_race`]; `ported`: each thread with `port_guard`'s parts of
/// its own (both, `skip`, `free`, neither, in turn by thread).
fn aliased_race_ported(fixed: Option<bool>, ported: bool) {
    use std::sync::atomic::Ordering::{Relaxed, SeqCst};
    /// Counts a thread done however it ends (a panic would leave the
    /// others waiting for good).
    struct Done<'a>(&'a std::sync::atomic::AtomicUsize);
    impl Drop for Done<'_> {
        fn drop(&mut self) {
            self.0.fetch_add(1, Relaxed);
        }
    }
    use windows_sys::Win32::System::Memory::{FILE_MAP_WRITE, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile, UnmapViewOfFile};
    const BLOCKS: usize = 8;
    const SIZE: usize = BLOCKS * BLOCK;
    const WRITERS: usize = 6;
    const MAPS: usize = 200;
    let here = move |on: bool| {
        map_decouple_here(Some(3));
        ALIAS_HERE.set(Some(fixed.unwrap_or(on)));
        GUARD_OUTSIDE_HERE.set(Some(true));
    };
    let pick = move |on: bool| ALIAS_HERE.set(Some(fixed.unwrap_or(on)));
    let gone = || {
        map_decouple_here(None);
        ALIAS_HERE.set(None);
        GUARD_OUTSIDE_HERE.set(None);
        PORT_HERE.set(None);
    };
    let port = move |k: usize| {
        if ported {
            PORT_HERE.set(Some([(true, true), (true, false), (false, true), (false, false)][k % 4]));
        }
    };
    here(true);
    port(0);
    let (section, one, two) = two_views(SIZE);
    let views = [one, two];
    let before = [ALIAS_FAULTS_OUT, ALIAS_RUNS_OUT].map(|i| ALIAS_STATS[i].load(SeqCst));
    for v in views {
        assert!(guard(v, v + SIZE).is_some());
    }
    let stop = std::sync::atomic::AtomicUsize::new(0);
    let copies = std::sync::Mutex::new([vec![0u8; SIZE], vec![0u8; SIZE]]);
    // What a refresh's askings told: the copy is taken of those blocks,
    // after the asking (as a refresh reads them).
    let refresh = |view: usize, copy: &mut Vec<u8>, last: &mut [u64; BLOCKS]| {
        let (now, written) = writes(view, view + SIZE, true).expect("a view");
        for (page, number) in written {
            let i = page.wrapping_sub(view / PAGE);
            if i < BLOCKS && number > last[i] {
                // SAFETY: our view, readable.
                let bytes = unsafe { std::slice::from_raw_parts((view + i * BLOCK) as *const u8, BLOCK) };
                copy[i * BLOCK..(i + 1) * BLOCK].copy_from_slice(bytes);
            }
        }
        *last = [now; BLOCKS];
    };
    let mut last_copied = [[0u64; BLOCKS]; 2];
    let unmapped_clean = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|s| {
        let (stop, copies, unmapped_clean) = (&stop, &copies, &unmapped_clean);
        let refresher = {
            let refresh = &refresh;
            s.spawn(move || {
                here(true);
                port(0);
                let mut last = [[0u64; BLOCKS]; 2];
                let mut copies = copies.lock().unwrap();
                let mut flip = false;
                while stop.load(Relaxed) < WRITERS + 1 {
                    flip = !flip;
                    pick(flip || stop.load(Relaxed) % 2 == 0);
                    for (k, &v) in views.iter().enumerate() {
                        refresh(v, &mut copies[k], &mut last[k]);
                    }
                }
                gone();
                last
            })
        };
        for t in 0..WRITERS {
            s.spawn(move || {
                let _done = Done(stop);
                here(true);
                port(t + 1);
                let mut seed = t as u64 * 104729 + 11;
                let mut next = |n: u64| {
                    seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                    (seed >> 33) % n
                };
                let mut last = [[0u64; BLOCKS]; 2];
                for round in 1..=2500u64 {
                    let block = next(BLOCKS as u64) as usize;
                    let (through, asked) = (next(2) as usize, next(2) as usize);
                    let word = views[through] + block * BLOCK + t * 8;
                    pick(next(4) != 0);
                    if next(8) == 0 {
                        writing(word, 8);
                    }
                    // SAFETY: our view; a write faults into the handler
                    // when the block is guarded (again) by now.
                    unsafe { (word as *mut u64).write_volatile(round) };
                    let at = views[asked] + block * BLOCK;
                    let (now, written) = writes(at, at + BLOCK, true).expect("a view");
                    let number = written.first().map_or(0, |w| w.1);
                    assert!(
                        number > last[asked][block],
                        "block {block}, through view {through}, asked at {asked}: {number} is not after {}",
                        last[asked][block]
                    );
                    last[asked][block] = now;
                }
                gone();
            });
        }
        // A third view of one block at a time, mapped and unmapped.
        s.spawn(move || {
            let _done = Done(stop);
            here(true);
            port(2);
            let mut last = [[0u64; BLOCKS]; 2];
            for round in 0..MAPS {
                let block = round * 3 % BLOCKS;
                // SAFETY (all): a view of one block of the section, this
                // thread's alone.
                let third = unsafe { MapViewOfFile(section as _, FILE_MAP_WRITE, 0, (block * BLOCK) as u32, BLOCK).Value as usize };
                assert_ne!(third, 0);
                title_memory_remapped(third, BLOCK);
                crate::inplace::title_memory_view(third, BLOCK, section, (block * BLOCK) as u64);
                if round % 2 == 0 {
                    let _ = writes(third, third + BLOCK, true);
                }
                unsafe { ((third + WRITERS * 8) as *mut u64).write_volatile(round as u64) };
                let k = round % 2;
                let at = views[k] + block * BLOCK;
                let (now, written) = writes(at, at + BLOCK, true).expect("a view");
                let number = written.first().map_or(0, |w| w.1);
                assert!(number > last[k][block], "block {block}, through a third view: {number} is not after {}", last[k][block]);
                last[k][block] = now;
                {
                    let _changing = title_memory_remapping();
                    title_memory_unmapping(third, BLOCK);
                    let b = third / BLOCK;
                    let clean = !opening(b) && guards().arming.range(b..b + 1).next().is_none();
                    unmapped_clean.fetch_add(usize::from(clean), Relaxed);
                    unsafe { UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS { Value: third as *mut _ }) };
                }
            }
            gone();
        });
        for a in 0..2usize {
            s.spawn(move || {
                here(a == 0);
                port(a);
                let mut flip = a == 0;
                while stop.load(Relaxed) < WRITERS + 1 {
                    pick(flip);
                    flip = !flip;
                    let _ = writes(views[0], views[0] + SIZE, true);
                    let _ = writes(views[1], views[1] + SIZE, true);
                }
                gone();
            });
        }
        last_copied = refresher.join().unwrap();
    });
    assert_eq!(unmapped_clean.into_inner(), MAPS, "an unmapping found a block of its range being opened or armed");
    // All writes done: one more refresh each, then the copies are the views.
    {
        let mut copies = copies.lock().unwrap();
        for (k, &v) in views.iter().enumerate() {
            refresh(v, &mut copies[k], &mut last_copied[k]);
        }
        // SAFETY: our views, readable.
        let (a, b) = unsafe { (std::slice::from_raw_parts(one as *const u8, SIZE), std::slice::from_raw_parts(two as *const u8, SIZE)) };
        assert!(a == b, "the views show the same bytes");
        for (k, now) in [a, b].into_iter().enumerate() {
            let differ = (0..BLOCKS).filter(|&i| copies[k][i * BLOCK..(i + 1) * BLOCK] != now[i * BLOCK..(i + 1) * BLOCK]).count();
            assert_eq!(differ, 0, "view {k}: blocks whose last write no refresh was told of");
        }
    }
    if fixed.is_none() {
        assert!(ALIAS_STATS[ALIAS_FAULTS_OUT].load(SeqCst) > before[0], "no aliased fault opened outside the lock");
        assert!(ALIAS_STATS[ALIAS_RUNS_OUT].load(SeqCst) > before[1], "no aliased run armed outside the lock");
    }
    for v in views {
        assert!(!opening_any(v / BLOCK, v / BLOCK + BLOCKS));
        assert!(guards().arming.range(v / BLOCK..v / BLOCK + BLOCKS).next().is_none());
    }
    gone();
    drop_views(section, &[one, two], SIZE);
}

/// `open_unlocked`: while a copy's opening outside the lock is under
/// way (its protection change slowed to 300 ms), the guards' lock is
/// free, an asking tells the block as written and does not guard it
/// again, and a kernel write and a free of the range wait until it is
/// writable.
#[test]
fn a_block_being_opened_for_writing_outside_the_lock_holds_nobody() {
    use std::sync::atomic::Ordering::SeqCst;
    const SIZE: usize = 2 * BLOCK;
    OPEN_UNLOCKED_HERE.set(Some(true));
    let (section, view) = one_view(SIZE);
    let b = view / BLOCK + 1;
    assert!(guard(view, view + SIZE).is_some());
    assert_eq!(guard(view, view + SIZE), Some(Vec::new()));
    assert!(SOLE.any(b, b + 1));
    // (One test at a time slows an opening: the setting is shared.)
    let _slow = SLOW_OPEN_ONE.lock().unwrap_or_else(|e| e.into_inner());
    SLOW_OPEN_TEST[1].store(300, SeqCst);
    SLOW_OPEN_TEST[0].store(b, SeqCst);
    let opener = std::thread::spawn(move || {
        OPEN_UNLOCKED_HERE.set(Some(true));
        let taken = TAKEN_HERE.get();
        opened_for_writing(view + BLOCK + 8);
        (TAKEN_HERE.get() - taken, writable(view + BLOCK))
    });
    // Until it is in its protection change (told as written by then).
    while !(opening(b) && BESIDE.any(b, b + 1)) && !opener.is_finished() {
        std::thread::yield_now();
    }
    let during = opening(b);
    let began = std::time::Instant::now();
    drop(guards());
    let free_lock = began.elapsed() < std::time::Duration::from_millis(100);
    let asked = guard(view, view + SIZE);
    let left = (opening(b), !writable(view + BLOCK));
    let notes = {
        let g = guards();
        (g.protected.contains(b), g.clean.contains(b))
    };
    let kernel = std::thread::spawn(move || {
        writing(view + BLOCK, 16);
        writable(view + BLOCK)
    });
    let freeing = std::thread::spawn(move || {
        title_memory_freed(view + BLOCK, BLOCK);
        writable(view + BLOCK)
    });
    std::thread::sleep(std::time::Duration::from_millis(50));
    let waiting = (!kernel.is_finished(), !freeing.is_finished(), opening(b));
    // Before any assertion: other tests wait for openings too.
    let opened = opener.join().unwrap();
    SLOW_OPEN_TEST[0].store(0, SeqCst);
    let (kernel, freeing) = (kernel.join().unwrap(), freeing.join().unwrap());
    assert!(during, "under way");
    assert_eq!(opened, (0, true), "no take of the lock, writable");
    assert!(free_lock, "the guards' lock is free meanwhile");
    assert_eq!(asked, Some(vec![view / PAGE + 1]), "told as written meanwhile");
    assert_eq!(left, (true, true), "not guarded again, still opening");
    assert_eq!(notes, (false, false), "settled at the take");
    assert_eq!(waiting, (true, true, true), "the kernel's write and the free wait");
    assert!(kernel && freeing && !opening(b));
    OPEN_UNLOCKED_HERE.set(None);
    drop_views(section, &[view], SIZE);
}

/// `open_unlocked`: an opening that runs whole while another thread
/// holds the guards' lock (taken before it, so not settled at that take)
/// leaves the block writable, its notes old, and busy: that holder does
/// not guard it again, nor take it for read-only for another view; the
/// next take settles it, and it may be guarded again.
#[test]
fn an_opening_done_but_not_settled_is_not_guarded_again() {
    const SIZE: usize = 2 * BLOCK;
    OPEN_UNLOCKED_HERE.set(Some(true));
    let (section, view) = one_view(SIZE);
    let b = view / BLOCK + 1;
    assert!(guard(view, view + SIZE).is_some());
    assert_eq!(guard(view, view + SIZE), Some(Vec::new()));
    let mut g = guards();
    let opened = std::thread::spawn(move || {
        OPEN_UNLOCKED_HERE.set(Some(true));
        opened_for_writing(view + BLOCK + 8);
        writable(view + BLOCK)
    })
    .join()
    .unwrap();
    let stale = (g.protected.contains(b), opening(b), busy(b));
    let rearm = g.rearmable(b, std::time::Duration::ZERO);
    let alias = protect_alias(&mut g, b);
    g.aliased.remove(b);
    drop(g);
    let settled = {
        let g = guards();
        (g.protected.contains(b), g.clean.contains(b), busy(b), g.rearmable(b, std::time::Duration::ZERO))
    };
    assert!(opened, "opened with the lock held by another thread");
    assert_eq!(stale, (true, false, true), "old notes, done, busy");
    assert!(!rearm, "not guarded again by that holder");
    assert!(!alias && writable(view + BLOCK), "not taken for read-only for another view");
    assert_eq!(settled, (false, false, false, true), "settled by the next take");
    assert_eq!(guard(view, view + SIZE), Some(vec![view / PAGE + 1]));
    assert!(!writable(view + BLOCK), "guarded again");
    OPEN_UNLOCKED_HERE.set(None);
    drop_views(section, &[view], SIZE);
}

/// `open_unlocked`, randomized: writer threads open blocks of one view
/// for writing and write them (or let the write fault, or open them for
/// the kernel first), each thread turning the switch on and off for
/// itself as it goes, while askers guard the blocks again and a refresher
/// keeps a copy of the view from what its askings tell: every write is
/// told by the writer's next asking, and the copy ends equal to the
/// view (no refresh missed a write).
#[test]
fn openings_for_writing_outside_the_lock_race_askings_without_a_lost_write() {
    use std::sync::atomic::Ordering::{Relaxed, SeqCst};
    const BLOCKS: usize = 8;
    const SIZE: usize = BLOCKS * BLOCK;
    const WRITERS: usize = 6;
    let (section, view) = one_view(SIZE);
    let opened = OPENS[0].load(SeqCst);
    OPEN_UNLOCKED_HERE.set(Some(true));
    assert!(guard(view, view + SIZE).is_some());
    let stop = std::sync::atomic::AtomicUsize::new(0);
    let copy = std::sync::Mutex::new(vec![0u8; SIZE]);
    // What the refresher's askings told: the copy is taken of those
    // blocks, after the asking (as a refresh reads them).
    let refresh = |copy: &mut Vec<u8>, last: &mut [u64; BLOCKS]| {
        let (now, written) = writes(view, view + SIZE, true).expect("a view");
        for (page, number) in written {
            let i = page - view / PAGE;
            if i < BLOCKS && number > last[i] {
                // SAFETY: our view, readable.
                let bytes = unsafe { std::slice::from_raw_parts((view + i * BLOCK) as *const u8, BLOCK) };
                copy[i * BLOCK..(i + 1) * BLOCK].copy_from_slice(bytes);
            }
        }
        *last = [now; BLOCKS];
    };
    let mut last_copied = [0u64; BLOCKS];
    std::thread::scope(|s| {
        let (stop, copy) = (&stop, &copy);
        let refresher = {
            let refresh = &refresh;
            s.spawn(move || {
                OPEN_UNLOCKED_HERE.set(Some(true));
                let mut last = [0u64; BLOCKS];
                let mut copy = copy.lock().unwrap();
                while stop.load(Relaxed) < WRITERS {
                    refresh(&mut copy, &mut last);
                }
                OPEN_UNLOCKED_HERE.set(None);
                last
            })
        };
        for t in 0..WRITERS {
            s.spawn(move || {
                let mut seed = t as u64 * 104729 + 7;
                let mut next = |n: u64| {
                    seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                    (seed >> 33) % n
                };
                let mut last = [0u64; BLOCKS];
                for round in 1..=3000u64 {
                    let block = next(BLOCKS as u64) as usize;
                    let word = view + block * BLOCK + t * 8;
                    OPEN_UNLOCKED_HERE.set(Some(next(4) != 0));
                    match next(8) {
                        0 => writing(word, 8),
                        1 => {}
                        _ => opened_for_writing(word),
                    }
                    // SAFETY: our view; a write faults into the handler
                    // when the block is guarded (again) by now.
                    unsafe { (word as *mut u64).write_volatile(round) };
                    let (now, written) = writes(view + block * BLOCK, view + (block + 1) * BLOCK, true).expect("a view");
                    let number = written.first().map_or(0, |w| w.1);
                    assert!(number > last[block], "block {block}: {number} is not after {}", last[block]);
                    last[block] = now;
                }
                OPEN_UNLOCKED_HERE.set(None);
                stop.fetch_add(1, Relaxed);
            });
        }
        for a in 0..2 {
            s.spawn(move || {
                let mut flip = a == 0;
                while stop.load(Relaxed) < WRITERS {
                    OPEN_UNLOCKED_HERE.set(Some(flip));
                    flip = !flip;
                    let _ = writes(view, view + SIZE, true);
                }
                OPEN_UNLOCKED_HERE.set(None);
            });
        }
        last_copied = refresher.join().unwrap();
    });
    // All writes done: one more refresh, then the copy is the view.
    {
        let mut copy = copy.lock().unwrap();
        refresh(&mut copy, &mut last_copied);
        // SAFETY: our view, readable.
        let now = unsafe { std::slice::from_raw_parts(view as *const u8, SIZE) };
        let differ = (0..BLOCKS).filter(|&i| copy[i * BLOCK..(i + 1) * BLOCK] != now[i * BLOCK..(i + 1) * BLOCK]).count();
        assert_eq!(differ, 0, "blocks whose last write no refresh was told of");
    }
    assert!(OPENS[0].load(SeqCst) > opened, "none opened outside the lock");
    assert!(!opening_any(view / BLOCK, view / BLOCK + BLOCKS));
    drop(guards());
    assert!(!UNSETTLED.any(view / BLOCK, view / BLOCK + BLOCKS), "all settled by a take");
    OPEN_UNLOCKED_HERE.set(None);
    drop_views(section, &[view], SIZE);
}

/// The frame line says how the openings for writing went (its part
/// alone: the line itself takes the counters other tests look at).
#[test]
fn the_guard_lock_line_counts_openings_for_writing() {
    assert_eq!(
        open_unlocked_part(true, [500.0, 10.0, 90.0, 40.0]),
        "open_unlocked=1: opens for writing 510.0 taken unlocked (500.0 opened, 10.0 found open or opening), 90.0 under the lock (40.0 fell back: aliased, being armed or not settled)"
    );
}

/// With [`guard_lock_split`]: writer threads fault on the blocks of one
/// view as fast as they can while askers take them again, each writer
/// stamping its own word: an asking after a write always tells its block.
#[test]
fn faults_opening_alone_race_askings_without_a_lost_write() {
    faults_opening_alone_race_askings(None);
}

/// The same with every thread at `map_decouple=3` in place of
/// [`guard_lock_split`].
#[test]
fn faults_opening_alone_race_askings_without_a_lost_write_at_level_3() {
    faults_opening_alone_race_askings(Some(3));
}

fn faults_opening_alone_race_askings(level: Option<u8>) {
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::System::Memory::{CreateFileMappingW, FILE_MAP_WRITE, MapViewOfFile};
    const BLOCKS: usize = 8;
    const SIZE: usize = BLOCKS * BLOCK;
    const WRITERS: usize = 6;
    if level.is_none() {
        GUARD_LOCK_SPLIT_TEST.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
    map_decouple_here(level);
    // SAFETY: a fresh pagefile section mapped once; closed by `drop_views`.
    let (section, view) = unsafe {
        let section = CreateFileMappingW(INVALID_HANDLE_VALUE, std::ptr::null(), PAGE_READWRITE, 0, SIZE as u32, std::ptr::null());
        assert!(!section.is_null());
        let view = MapViewOfFile(section, FILE_MAP_WRITE, 0, 0, SIZE).Value as usize;
        assert_ne!(view, 0);
        crate::inplace::title_memory_view(view, SIZE, section as usize, 0);
        (section as usize, view)
    };
    assert!(guard(view, view + SIZE).is_some());
    let stop = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|s| {
        for t in 0..WRITERS {
            let stop = &stop;
            s.spawn(move || {
                map_decouple_here(level);
                let mut seed = t as u64 * 104729 + 3;
                let mut last = [0u64; BLOCKS];
                for round in 0..3000u64 {
                    seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                    let block = (seed >> 33) as usize % BLOCKS;
                    // SAFETY: our view; a write faults into the handler
                    // when the block is guarded.
                    unsafe { ((view + block * BLOCK + t * 8) as *mut u64).write_volatile(round) };
                    // Asked by the writer itself: the write must be told.
                    let (now, written) = writes(view + block * BLOCK, view + (block + 1) * BLOCK, true).expect("a view");
                    let number = written.first().map_or(0, |w| w.1);
                    assert!(number > last[block], "block {block}: {number} is not after {}", last[block]);
                    last[block] = now;
                }
                stop.store(true, std::sync::atomic::Ordering::Relaxed);
            });
        }
        // Askers of the whole view, guarding again what is written.
        for _ in 0..2 {
            let stop = &stop;
            s.spawn(move || {
                map_decouple_here(level);
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    let _ = writes(view, view + SIZE, true);
                }
            });
        }
    });
    if level.is_none() {
        GUARD_LOCK_SPLIT_TEST.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
    assert!(!opening_any(view / BLOCK, view / BLOCK + BLOCKS));
    drop_views(section, &[view], SIZE);
    map_decouple_here(None);
}

/// `map_decouple=3`: a write fault whose protection change takes half a
/// second (as one of a starved thread does) holds up nobody who does not
/// need its block: the guards' lock is taken at once, and an asking of
/// other blocks ends. A change of what is mapped at the block and a
/// second writer wait until it is writable, and no byte is lost. At 0
/// (the old path, the split off on its thread) the guards' lock waits
/// that half second out.
#[test]
fn a_slow_protection_change_does_not_hold_the_guards() {
    use std::sync::atomic::Ordering::SeqCst;
    use std::time::{Duration, Instant};
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::System::Memory::{CreateFileMappingW, FILE_MAP_WRITE, MapViewOfFile};
    const SIZE: usize = 3 * BLOCK;
    for level in [3u8, 0] {
        // SAFETY: a fresh pagefile section mapped once; closed by `drop_views`.
        let (section, view) = unsafe {
            let section =
                CreateFileMappingW(INVALID_HANDLE_VALUE, std::ptr::null(), PAGE_READWRITE, 0, SIZE as u32, std::ptr::null());
            assert!(!section.is_null());
            let view = MapViewOfFile(section, FILE_MAP_WRITE, 0, 0, SIZE).Value as usize;
            assert_ne!(view, 0);
            crate::inplace::title_memory_view(view, SIZE, section as usize, 0);
            (section as usize, view)
        };
        let b = view / BLOCK + 1;
        assert!(guard(view, view + SIZE).is_some());
        assert_eq!(guard(view, view + SIZE), Some(Vec::new()));
        assert!(!writable(view + BLOCK));
        // (One test at a time slows an opening: the setting is shared.)
        let _slow = SLOW_OPEN_ONE.lock().unwrap_or_else(|e| e.into_inner());
        SLOW_OPEN_TEST[1].store(500, SeqCst);
        SLOW_OPEN_TEST[0].store(b, SeqCst);
        let began = Instant::now();
        let writer = std::thread::spawn(move || {
            map_decouple_here(Some(level));
            SPLIT_OFF_HERE.set(true);
            // SAFETY: our view; the handler opens the block.
            unsafe { ((view + BLOCK + 8) as *mut u64).write_volatile(0x1111) };
        });
        if level == 0 {
            std::thread::sleep(Duration::from_millis(100));
            let asked = Instant::now();
            drop(guards());
            let waited = asked.elapsed();
            writer.join().unwrap();
            SLOW_OPEN_TEST[0].store(0, SeqCst);
            assert!(waited > Duration::from_millis(200), "at 0 the guards' lock waits for the change: {waited:?}");
            // SAFETY: our view, writable now.
            assert_eq!(unsafe { ((view + BLOCK + 8) as *const u64).read_volatile() }, 0x1111);
            drop_views(section, &[view], SIZE);
            continue;
        }
        while !opening(b) {
            assert!(began.elapsed() < Duration::from_secs(5), "the fault never began its opening");
            std::thread::yield_now();
        }
        // The guards' lock is free, and an asking of the other blocks
        // ends, while the change is under way.
        let asked = Instant::now();
        drop(guards());
        let took = asked.elapsed();
        let asked = Instant::now();
        assert!(writes(view, view + BLOCK, true).is_some());
        assert!(writes(view + 2 * BLOCK, view + 3 * BLOCK, true).is_some());
        let asking = asked.elapsed();
        let during = opening(b);
        // A second writer of the block, and a change of what is mapped
        // there, wait for it.
        let second = std::thread::spawn(move || {
            map_decouple_here(Some(3));
            // SAFETY: as above.
            unsafe { ((view + BLOCK + 16) as *mut u64).write_volatile(0x2222) };
        });
        let changing = std::thread::spawn(move || {
            map_decouple_here(Some(3));
            let g = title_memory_changed(view + BLOCK, BLOCK);
            let after = (writable(view + BLOCK), opening(b));
            drop(g);
            after
        });
        std::thread::sleep(Duration::from_millis(50));
        let waiting = (!second.is_finished(), !changing.is_finished(), opening(b));
        // Before any assertion: other tests wait for openings too.
        writer.join().unwrap();
        second.join().unwrap();
        let (writable_then, opening_then) = changing.join().unwrap();
        SLOW_OPEN_TEST[0].store(0, SeqCst);
        assert!(began.elapsed() >= Duration::from_millis(450), "the change was slowed");
        assert!(took < Duration::from_millis(50), "the guards' lock waited {took:?} for a change outside it");
        assert!(asking < Duration::from_millis(100) && during, "an asking of other blocks took {asking:?}");
        assert_eq!(waiting, (true, true, true), "the second writer and the change of mapping wait for the opening");
        assert!(writable_then && !opening_then, "the change of mapping waited until the block was writable");
        // SAFETY: our view, writable now.
        unsafe {
            assert_eq!(((view + BLOCK + 8) as *const u64).read_volatile(), 0x1111, "the first write");
            assert_eq!(((view + BLOCK + 16) as *const u64).read_volatile(), 0x2222, "the second write");
        }
        drop_views(section, &[view], SIZE);
    }
}

/// This thread's priority now.
fn priority_here() -> i32 {
    use windows_sys::Win32::System::Threading::{GetCurrentThread, GetThreadPriority};
    // SAFETY: a plain query of this thread.
    unsafe { GetThreadPriority(GetCurrentThread()) }
}

/// This thread as a title thread the shim gave `p`, and `title_raise`
/// on for it.
fn title_thread_at(p: i32) {
    use windows_sys::Win32::System::Threading::{GetCurrentThread, GetCurrentThreadId, SetThreadPriority};
    // SAFETY: plain calls on this thread.
    let tid = unsafe { GetCurrentThreadId() };
    crate::title_raise::title_priority_forget(tid);
    crate::title_raise::title_raise_here(Some(true));
    // SAFETY: as above.
    assert_eq!(crate::title_raise::title_priority_set(tid, p, |p| unsafe { SetThreadPriority(GetCurrentThread(), p) }), 1);
    assert_eq!(priority_here(), p);
}

/// `title_raise`: a title thread below normal holds the guards' lock at
/// above normal, and is back where the shim left it once it lets go
/// (an outer raise kept: back only at the outermost end).
#[test]
fn a_title_thread_below_normal_holds_the_guards_raised() {
    std::thread::spawn(|| {
        title_thread_at(-15);
        {
            let g = guards();
            assert_eq!(priority_here(), crate::title_raise::RAISED_TO);
            drop(g);
        }
        assert_eq!(priority_here(), -15);
        {
            let _outer = crate::title_raise::title_raise();
            drop(guards());
            assert_eq!(priority_here(), crate::title_raise::RAISED_TO, "the outer raise stands");
            drop(guards_timed());
        }
        assert_eq!(priority_here(), -15);
        // Off: as before.
        crate::title_raise::title_raise_here(Some(false));
        drop(guards());
        let g = guards();
        assert_eq!(priority_here(), -15);
        drop(g);
        crate::title_raise::title_raise_here(None);
    })
    .join()
    .unwrap();
}

/// `title_raise` with `map_decouple=3`: a title thread at idle that
/// faults on a guarded block runs at above normal while it opens the
/// block outside the guards' lock, and is at idle again after.
#[test]
fn a_title_thread_at_idle_opens_its_block_raised_and_comes_back() {
    use std::os::windows::io::AsRawHandle;
    use std::sync::atomic::Ordering::SeqCst;
    use std::time::{Duration, Instant};
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::System::Memory::{CreateFileMappingW, FILE_MAP_WRITE, MapViewOfFile};
    use windows_sys::Win32::System::Threading::GetThreadPriority;
    const SIZE: usize = 2 * BLOCK;
    // SAFETY: a fresh pagefile section mapped once; closed by `drop_views`.
    let (section, view) = unsafe {
        let section = CreateFileMappingW(INVALID_HANDLE_VALUE, std::ptr::null(), PAGE_READWRITE, 0, SIZE as u32, std::ptr::null());
        assert!(!section.is_null());
        let view = MapViewOfFile(section, FILE_MAP_WRITE, 0, 0, SIZE).Value as usize;
        assert_ne!(view, 0);
        crate::inplace::title_memory_view(view, SIZE, section as usize, 0);
        (section as usize, view)
    };
    let b = view / BLOCK + 1;
    assert!(guard(view, view + SIZE).is_some());
    assert_eq!(guard(view, view + SIZE), Some(Vec::new()));
    assert!(!writable(view + BLOCK));
    // (One test at a time slows an opening: the setting is shared.)
    let _slow = SLOW_OPEN_ONE.lock().unwrap_or_else(|e| e.into_inner());
    SLOW_OPEN_TEST[1].store(300, SeqCst);
    SLOW_OPEN_TEST[0].store(b, SeqCst);
    let began = Instant::now();
    let writer = std::thread::spawn(move || {
        title_thread_at(-15);
        map_decouple_here(Some(3));
        // SAFETY: our view; the handler opens the block.
        unsafe { ((view + BLOCK + 8) as *mut u64).write_volatile(0x3333) };
        let after = priority_here();
        crate::title_raise::title_raise_here(None);
        after
    });
    while !opening(b) && !writer.is_finished() {
        assert!(began.elapsed() < Duration::from_secs(5), "the fault never began its opening");
        std::thread::yield_now();
    }
    // SAFETY: the writer's handle, alive until joined.
    let during = unsafe { GetThreadPriority(writer.as_raw_handle() as _) };
    let was_opening = opening(b);
    let after = writer.join().unwrap();
    SLOW_OPEN_TEST[0].store(0, SeqCst);
    assert!(was_opening, "read while the block was being opened");
    assert_eq!(during, crate::title_raise::RAISED_TO, "raised while it opened the block");
    assert_eq!(after, -15, "back at idle after the fault");
    // SAFETY: our view, writable now.
    assert_eq!(unsafe { ((view + BLOCK + 8) as *const u64).read_volatile() }, 0x3333);
    drop_views(section, &[view], SIZE);
}

/// `title_raise`: title threads at idle that fault again and again on
/// blocks guarded again and again (level 3 and level 0) each end at
/// idle, none still counted as raised, and every write is there.
#[test]
fn raised_faulting_threads_all_come_back_to_idle() {
    use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
    use std::sync::Arc;
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::System::Memory::{CreateFileMappingW, FILE_MAP_WRITE, MapViewOfFile};
    const BLOCKS: usize = 4;
    const SIZE: usize = BLOCKS * BLOCK;
    for level in [3u8, 0] {
        // SAFETY: a fresh pagefile section mapped once; closed by `drop_views`.
        let (section, view) = unsafe {
            let section =
                CreateFileMappingW(INVALID_HANDLE_VALUE, std::ptr::null(), PAGE_READWRITE, 0, SIZE as u32, std::ptr::null());
            assert!(!section.is_null());
            let view = MapViewOfFile(section, FILE_MAP_WRITE, 0, 0, SIZE).Value as usize;
            assert_ne!(view, 0);
            crate::inplace::title_memory_view(view, SIZE, section as usize, 0);
            (section as usize, view)
        };
        let stop = Arc::new(AtomicBool::new(false));
        let writers: Vec<_> = (0..6usize)
            .map(|w| {
                let stop = stop.clone();
                std::thread::spawn(move || {
                    title_thread_at(-15);
                    map_decouple_here(Some(level));
                    let mut n = 0u64;
                    while !stop.load(SeqCst) || n < 64 {
                        n += 1;
                        let at = view + (n as usize % BLOCKS) * BLOCK + w * 8;
                        // SAFETY: our view; the handler opens a guarded block.
                        unsafe { (at as *mut u64).write_volatile(n) };
                    }
                    let after = (priority_here(), crate::title_raise::depth_here());
                    crate::title_raise::title_raise_here(None);
                    (n, after)
                })
            })
            .collect();
        for _ in 0..200 {
            let _ = guard(view, view + SIZE);
            std::thread::yield_now();
        }
        stop.store(true, SeqCst);
        for (w, writer) in writers.into_iter().enumerate() {
            let (n, after) = writer.join().unwrap();
            assert_eq!(after, (-15, 0), "writer {w} at level {level}: back at idle, no raise left");
            let last = view + (n as usize % BLOCKS) * BLOCK + w * 8;
            // SAFETY: our view.
            assert_eq!(unsafe { (last as *const u64).read_volatile() }, n, "writer {w}'s last write at level {level}");
        }
        drop_views(section, &[view], SIZE);
    }
}

/// `map_decouple=3`: a wait for an opening that lasts sleeps after
/// 20 ms (its thread's processor time stays well under the wait), and
/// the freeze holder's tables name it, with the opener as its holder.
#[test]
fn wait_for_an_opening_sleeps_after_20_ms() {
    use std::sync::atomic::Ordering::SeqCst;
    use std::time::{Duration, Instant};
    use windows_sys::Win32::Foundation::{FILETIME, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Memory::{CreateFileMappingW, FILE_MAP_WRITE, MapViewOfFile};
    use windows_sys::Win32::System::Threading::{GetCurrentThread, GetCurrentThreadId, GetThreadTimes};
    const SIZE: usize = 2 * BLOCK;
    fn cpu() -> Duration {
        let z = || FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
        let (mut a, mut b, mut k, mut u) = (z(), z(), z(), z());
        // SAFETY: this thread's times into locals.
        assert!(unsafe { GetThreadTimes(GetCurrentThread(), &mut a, &mut b, &mut k, &mut u) } != 0);
        let t = |f: FILETIME| (u64::from(f.dwHighDateTime) << 32 | u64::from(f.dwLowDateTime)) * 100;
        Duration::from_nanos(t(k) + t(u))
    }
    crate::holders::on_for_tests();
    // SAFETY: a fresh pagefile section mapped once; closed by `drop_views`.
    let (section, view) = unsafe {
        let section = CreateFileMappingW(INVALID_HANDLE_VALUE, std::ptr::null(), PAGE_READWRITE, 0, SIZE as u32, std::ptr::null());
        assert!(!section.is_null());
        let view = MapViewOfFile(section, FILE_MAP_WRITE, 0, 0, SIZE).Value as usize;
        assert_ne!(view, 0);
        crate::inplace::title_memory_view(view, SIZE, section as usize, 0);
        (section as usize, view)
    };
    let b = view / BLOCK + 1;
    assert!(guard(view, view + SIZE).is_some());
    assert_eq!(guard(view, view + SIZE), Some(Vec::new()));
    // (One test at a time slows an opening: the setting is shared.)
    let _slow = SLOW_OPEN_ONE.lock().unwrap_or_else(|e| e.into_inner());
    SLOW_OPEN_TEST[1].store(300, SeqCst);
    SLOW_OPEN_TEST[0].store(b, SeqCst);
    let began = Instant::now();
    let (tx, rx) = std::sync::mpsc::channel();
    let opener = std::thread::spawn(move || {
        map_decouple_here(Some(3));
        // SAFETY: a plain query.
        tx.send(unsafe { GetCurrentThreadId() }).unwrap();
        // SAFETY: our view; the handler opens the block.
        unsafe { ((view + BLOCK + 8) as *mut u8).write(7) };
    });
    let otid = rx.recv().unwrap();
    while !opening(b) {
        assert!(began.elapsed() < Duration::from_secs(5), "the fault never began its opening");
        std::thread::yield_now();
    }
    let (tx, rx) = std::sync::mpsc::channel();
    let waiter = std::thread::spawn(move || {
        map_decouple_here(Some(3));
        // SAFETY: a plain query.
        tx.send(unsafe { GetCurrentThreadId() }).unwrap();
        let (cpu_from, from) = (cpu(), Instant::now());
        let waited = wait_opening(b, b + 1);
        (waited, cpu() - cpu_from, from.elapsed())
    });
    let wtid = rx.recv().unwrap();
    std::thread::sleep(Duration::from_millis(120));
    let said: Vec<_> = crate::holders::long_waits(Instant::now(), Duration::from_millis(50))
        .into_iter()
        .filter(|(l, w, _)| *l == crate::holders::Lock::Opening && w.tid == wtid)
        .collect();
    let (waited, cpu, wall) = waiter.join().unwrap();
    opener.join().unwrap();
    SLOW_OPEN_TEST[0].store(0, SeqCst);
    assert!(waited && wall >= Duration::from_millis(100), "{waited} {wall:?}");
    assert!(cpu < wall / 2, "the wait spun: {cpu:?} of processor time in {wall:?}");
    assert_eq!(said.len(), 1, "the wait is noted for the freeze holder");
    let (lock, w, holders) = &said[0];
    let opener_noted = holders.iter().find(|h| h.tid == otid).copied().expect("the opener holds the opening");
    let line = crate::holders::wait_line(*lock, w, "waiter", &[(opener_noted, "opener".into(), None)], Instant::now());
    assert!(line.contains("an opening outside the guards' lock waited for ") && line.contains(&format!("held by thread {otid} \"opener\" at ")), "{line}");
    assert!(!opening(b) && writable(view + BLOCK));
    drop_views(section, &[view], SIZE);
}

/// The level-3 part of the `map decouple=` line, from its counts.
#[test]
fn the_level_three_line_says_what_still_waits() {
    let mut n = [0u64; 21];
    n[11] = 240;
    n[12] = 5;
    n[13] = 4;
    n[14] = 1;
    n[15] = 1_500_000;
    n[16] = 3;
    n[17] = 25_000_000;
    n[18] = 1;
    let line = level_three_said(&n, 0);
    assert_eq!(
        line,
        "; level 3: 240 write faults opened their block outside the guards' lock, 5 still under it (4 aliased, 1 being armed; the longest 1.50 ms); 3 waits for an opening outside the lock (the longest 25.00 ms, 1 slept); 0 protection changes over 50 ms"
    );
    n[19] = 2;
    n[20] = 4_240_000_000;
    let who = 36700u64 | (u64::from((-15i32 + 64) as u8) << 32);
    assert!(level_three_said(&n, who).ends_with("; 2 protection changes over 50 ms (the longest 4240.00 ms by thread 36700 at priority -15, outside it)"));
    assert!(level_three_said(&n, who | 1 << 40).ends_with(", under the guards' lock)"));
}

/// The section of [`two_views`] is closed and its views unmapped; the
/// guard is told they are gone first.
fn drop_views(section: usize, views: &[usize], bytes: usize) {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Memory::{MEMORY_MAPPED_VIEW_ADDRESS, UnmapViewOfFile};
    for &view in views {
        title_memory_remapped(view, bytes);
        // SAFETY: a view of the section mapped by `two_views`.
        unsafe {
            UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS {
                Value: view as *mut _,
            })
        };
    }
    // SAFETY: the section's last reference.
    unsafe { CloseHandle(section as *mut std::ffi::c_void) };
}

/// A write the guards do not see (our own, a file read) at one view of
/// some pages names the other views of them too, so that the textures
/// placed there are looked at again.
#[test]
fn a_write_unseen_at_one_view_names_the_other_views() {
    const SIZE: usize = 2 * BLOCK;
    let (section, one, two) = two_views(SIZE);
    assert_eq!(other_blocks(one, SIZE), vec![two, two + BLOCK]);
    assert_eq!(other_blocks(two + BLOCK, 16), vec![one + BLOCK]);
    drop_views(section, &[one, two], SIZE);
}

/// The title wrote the pages of a guarded texture through another view
/// of them: the fault at that view is the guard's to see, and the
/// guarded view's next check reports the pages written.
#[test]
fn a_write_through_another_view_is_reported_at_the_guarded_one() {
    const SIZE: usize = 2 * BLOCK;
    let (section, guarded, other) = two_views(SIZE);
    let pages = |block: usize| (guarded + block * BLOCK) / PAGE;
    // The first check takes it in (and every view of its pages).
    assert_eq!(guard(guarded, guarded + SIZE), Some(vec![pages(0), pages(1)]));
    assert_eq!(guard(guarded, guarded + SIZE), Some(Vec::new()), "nothing written yet");
    // Writing through the other view faults into the handler, which
    // opens that view and the guarded one: the next check sees it.
    // SAFETY: the second view, read-write once the handler has opened it.
    unsafe { ((other + BLOCK + 8) as *mut u8).write(1) };
    assert_eq!(guard(guarded, guarded + SIZE), Some(vec![pages(1)]));
    assert_eq!(guard(guarded, guarded + SIZE), Some(Vec::new()));
    drop_views(section, &[guarded, other], SIZE);
}

/// `range_memo`: a range of a copy at one view that the copy's memo
/// alone knows as taken whole (`range_memo`) is taken again once the
/// title writes its pages through the other view, both ways round.
#[test]
fn a_memoized_range_is_taken_again_after_a_write_through_another_view() {
    use crate::shadow::{CopiedState, memo_slot};
    const SIZE: usize = 4 * BLOCK;
    let (section, one, two) = two_views(SIZE);
    let read = |at: usize, len: usize| -> Vec<u8> {
        // SAFETY: inside a view, readable whatever the guards made it.
        unsafe { std::slice::from_raw_parts(at as *const u8, len) }.to_vec()
    };
    struct HostCopy {
        at: usize,
        state: CopiedState,
        bytes: Vec<u8>,
    }
    let mut copies = [one, two].map(|at| HostCopy { at, state: CopiedState::new(SIZE / PAGE), bytes: vec![0xEE; SIZE] });
    // `Shadow::copy_stale` with the memo: the bytes it took.
    let refresh = |c: &mut HostCopy, from: usize, to: usize| -> usize {
        let (now, written) = writes(from, to, true).expect("view memory is guarded");
        let (runs, _, _) = c.state.stale_runs((c.at, c.at + SIZE), from, to, now, &written, true, true);
        let mut taken = 0;
        for (a, b, _) in runs {
            c.bytes[a - c.at..b - c.at].copy_from_slice(&read(a, b - a));
            taken += b - a;
        }
        c.state.took_whole(from, to, now, true, SIZE);
        taken
    };
    // Copy `i` is memoized; the title writes through `writer`.
    for (i, writer) in [(0usize, two), (1, one)] {
        let at = copies[i].at;
        // In part of two pages (never noted page by page), then pushed
        // out of both slots by a longer range and a last one, each in a
        // memo slot of its own.
        let r = (at + BLOCK + 100, at + 2 * BLOCK + 50);
        let slot = memo_slot(r.0, r.1);
        let longest = (0..).map(|k| (at + 2 * BLOCK + 100 + k, at + 4 * BLOCK - 10)).find(|&(a, b)| memo_slot(a, b) != slot).unwrap();
        let last = (0..).map(|k| (at + 10 + k, at + 20 + k)).find(|&(a, b)| memo_slot(a, b) != slot).unwrap();
        for (from, to) in [r, longest, last] {
            refresh(&mut copies[i], from, to);
        }
        assert_eq!(copies[i].state.ranged(r.0, r.1), 0, "out of both slots");
        assert_eq!(refresh(&mut copies[i], r.0, r.1), 0, "the memo alone knows it");
        assert_eq!(&copies[i].bytes[r.0 - at..r.1 - at], &read(r.0, r.1 - r.0)[..]);
        // One byte of it written through the other view.
        let off = BLOCK + 200 + i;
        let value = 0x5A + i as u8;
        // SAFETY: the other view, read-write once the handler opened it.
        unsafe { ((writer + off) as *mut u8).write(value) };
        assert!(refresh(&mut copies[i], r.0, r.1) > 0, "taken again");
        assert_eq!(copies[i].bytes[off], value);
        assert_eq!(&copies[i].bytes[r.0 - at..r.1 - at], &read(r.0, r.1 - r.0)[..]);
        // And known again by the memo, with nothing written since.
        refresh(&mut copies[i], longest.0, longest.1);
        refresh(&mut copies[i], last.0, last.1);
        assert_eq!(refresh(&mut copies[i], r.0, r.1), 0);
    }
    drop_views(section, &[one, two], SIZE);
}

/// The told blocks of `[at, at + len)` (for the tests that write there),
/// forgotten first by `forget`: other tests may have had these addresses.
fn told_in(views: &[(usize, usize)], forget: bool) -> Vec<usize> {
    let mut told = TOLD.lock().unwrap_or_else(|e| e.into_inner());
    let inside = |a: &usize| views.iter().any(|&(at, len)| (at..at + len).contains(a));
    if forget {
        told.retain(|a| !inside(a));
        return Vec::new();
    }
    let mut found: Vec<usize> = told.iter().copied().filter(inside).collect();
    found.sort_unstable();
    found
}

/// The title writes a guarded block through another view of its page:
/// the fault that opens it tells the texture pass of the block at both
/// views (each has slots of its own), and of no other block. A second
/// write to the open block faults no more and tells nothing.
#[test]
fn a_title_write_that_opens_a_guard_tells_the_texture_pass_at_every_view() {
    const SIZE: usize = 2 * BLOCK;
    let (section, guarded, other) = two_views(SIZE);
    let both = [(guarded, SIZE), (other, SIZE)];
    TELLS_IN_TEST.set(true);
    assert!(guard(guarded, guarded + SIZE).is_some());
    told_in(&both, true);
    // SAFETY: the second view, read-write once the handler has opened it.
    unsafe { ((other + BLOCK + 8) as *mut u8).write(1) };
    let mut want = vec![guarded + BLOCK, other + BLOCK];
    want.sort_unstable();
    assert_eq!(told_in(&both, false), want);
    // SAFETY: as above.
    unsafe { ((other + BLOCK + 16) as *mut u8).write(2) };
    assert_eq!(told_in(&both, false), want, "told once");
    TELLS_IN_TEST.set(false);
    drop_views(section, &[guarded, other], SIZE);
}

/// The texture pass guards a texture's view memory before it reads it:
/// the title's next write there is told, at every view. Memory with the
/// kernel's write watch (no view) is not guarded: nothing of it faults.
#[test]
fn view_memory_the_texture_pass_guards_tells_of_the_next_write() {
    let (section, one, two) = two_views(BLOCK);
    let both = [(one, BLOCK), (two, BLOCK)];
    TELLS_IN_TEST.set(true);
    assert!(arm_for_textures(one, one + BLOCK), "asked");
    assert!(!writable(one) && !writable(two), "every view read-only");
    told_in(&both, true);
    // SAFETY: the first view, read-write once the handler has opened it.
    unsafe { ((one + 64) as *mut u8).write(3) };
    let mut want = vec![one, two];
    want.sort_unstable();
    assert_eq!(told_in(&both, false), want);
    // Guarded again for the pass, and written again: told again.
    told_in(&both, true);
    arm_for_textures(one, one + BLOCK);
    assert!(!writable(one));
    // SAFETY: as above.
    unsafe { ((one + 64) as *mut u8).write(4) };
    assert_eq!(told_in(&both, false), want);
    TELLS_IN_TEST.set(false);
    drop_views(section, &[one, two], BLOCK);
    // SAFETY: a fresh write-watched allocation, freed at the end.
    let p = unsafe {
        VirtualAlloc(std::ptr::null(), 2 * PAGE, MEM_RESERVE | MEM_COMMIT | MEM_WRITE_WATCH, PAGE_READWRITE)
    } as usize;
    assert_ne!(p, 0);
    assert!(!arm_for_textures(p, p + 2 * PAGE), "no view: not guarded");
    assert!(writable(p));
    // SAFETY: the allocation above.
    unsafe { VirtualFree(p as *mut _, 0, MEM_RELEASE) };
}

/// Of a page shown at one address, that one is told; of one shown at
/// very many (what the title shows where it has nothing), the written
/// one alone.
#[test]
fn the_views_told_of_a_write() {
    assert_eq!(told_views(0x5_0000, Vec::new()), vec![0x5_0000]);
    assert_eq!(told_views(0x5_0000, vec![0x5_0000, 0x9_0000]), vec![0x5_0000, 0x9_0000]);
    let many: Vec<usize> = (0..=MANY_VIEWS).map(|i| i * BLOCK).collect();
    assert_eq!(told_views(0x5_0000, many), vec![0x5_0000]);
}

/// A view of guarded pages is mapped anew: it is writable, so the
/// guarded view checks its pages again (and guards the new view).
#[test]
fn a_view_mapped_beside_a_guarded_one_makes_it_check_again() {
    const SIZE: usize = 2 * BLOCK;
    let (section, guarded, other) = two_views(SIZE);
    let pages = |block: usize| (guarded + block * BLOCK) / PAGE;
    assert_eq!(guard(guarded, guarded + SIZE), Some(vec![pages(0), pages(1)]));
    assert_eq!(guard(guarded, guarded + SIZE), Some(Vec::new()), "nothing written yet");
    title_memory_remapped(other, SIZE);
    crate::inplace::title_memory_view(other, SIZE, section, 0);
    assert_eq!(guard(guarded, guarded + SIZE), Some(vec![pages(0), pages(1)]));
    assert_eq!(guard(guarded, guarded + SIZE), Some(Vec::new()));
    drop_views(section, &[guarded, other], SIZE);
}

/// A write of the runtime's own, told at one view of the pages
/// (`writing`): the other views' next checks report the pages written.
#[test]
fn a_write_told_at_one_view_is_reported_at_the_others() {
    const SIZE: usize = 2 * BLOCK;
    let (section, guarded, other) = two_views(SIZE);
    let pages = |block: usize| (guarded + block * BLOCK) / PAGE;
    assert_eq!(guard(guarded, guarded + SIZE), Some(vec![pages(0), pages(1)]));
    assert_eq!(guard(guarded, guarded + SIZE), Some(Vec::new()), "nothing written yet");
    writing(other + BLOCK, BLOCK);
    assert_eq!(guard(guarded, guarded + SIZE), Some(vec![pages(1)]));
    assert_eq!(guard(guarded, guarded + SIZE), Some(Vec::new()));
    // Half a page and the next: both blocks, not just the first's.
    writing(other + BLOCK / 2, BLOCK);
    assert_eq!(guard(guarded, guarded + SIZE), Some(vec![pages(0), pages(1)]));
    drop_views(section, &[guarded, other], SIZE);
}

/// Both views of the pages are checked, each for a copy of its own
/// (the title shows one physical page at several addresses, and each
/// address has its host copy): a write through either is reported at
/// both, whichever is checked first. Guarding the pages for the first
/// view's check must not note the second view clean, or its copy would
/// keep the bytes from before the write.
#[test]
fn a_write_is_reported_at_every_checked_view() {
    const SIZE: usize = 2 * BLOCK;
    let (section, one, two) = two_views(SIZE);
    let pages = |view: usize, block: usize| (view + block * BLOCK) / PAGE;
    assert_eq!(guard(one, one + SIZE), Some(vec![pages(one, 0), pages(one, 1)]));
    assert_eq!(guard(two, two + SIZE), Some(vec![pages(two, 0), pages(two, 1)]), "the second view's first check");
    assert_eq!(guard(one, one + SIZE), Some(Vec::new()), "nothing written yet");
    assert_eq!(guard(two, two + SIZE), Some(Vec::new()), "nothing written yet");
    // SAFETY: the second view, read-write once the handler has opened it.
    unsafe { ((two + BLOCK + 8) as *mut u8).write(1) };
    assert_eq!(guard(one, one + SIZE), Some(vec![pages(one, 1)]));
    assert_eq!(guard(two, two + SIZE), Some(vec![pages(two, 1)]), "written through this view, checked second");
    // SAFETY: the first view, as above.
    unsafe { ((one + 8) as *mut u8).write(1) };
    assert_eq!(guard(two, two + SIZE), Some(vec![pages(two, 0)]));
    assert_eq!(guard(one, one + SIZE), Some(vec![pages(one, 0)]), "written through this view, checked second");
    assert_eq!(guard(one, one + SIZE), Some(Vec::new()));
    assert_eq!(guard(two, two + SIZE), Some(Vec::new()));
    drop_views(section, &[one, two], SIZE);
}

/// A write opens the view it goes through and no other: the others stay
/// read-only, are told as written, and take writes of their own.
#[test]
fn a_write_opens_the_view_it_goes_through() {
    let (section, one, two) = two_views(BLOCK);
    let page = |view: usize| view / PAGE;
    for view in [one, two] {
        assert_eq!(guard(view, view + BLOCK), Some(vec![page(view)]));
    }
    // SAFETY (all): a view, opened by the handler.
    unsafe { ((two + 8) as *mut u8).write(1) };
    assert!(writable(two) && !writable(one));
    unsafe { ((one + 8) as *mut u8).write(1) };
    assert!(writable(two) && writable(one));
    assert_eq!(guard(one, one + BLOCK), Some(vec![page(one)]));
    assert_eq!(guard(two, two + BLOCK), Some(vec![page(two)]));
    // Written at the view that was left as it was, after the other.
    unsafe { ((two + 8) as *mut u8).write(1) };
    assert_eq!(guard(one, one + BLOCK), Some(vec![page(one)]), "not clean, though never opened");
    assert!(!writable(two) && !writable(one));
    assert_eq!(guard(two, two + BLOCK), Some(vec![page(two)]));
    assert_eq!(guard(one, one + BLOCK), Some(Vec::new()));
    // Of a page that was told at one view, a kernel write to the other
    // finds it open.
    unsafe { ((two + 8) as *mut u8).write(1) };
    assert!(!writable(one));
    writing(one, 8);
    assert!(writable(one));
    drop_views(section, &[one, two], BLOCK);
}

/// A block the title has just written is not made read-only, and is told
/// as written at each asking, at every view of it, until it has rested.
#[test]
fn a_block_just_written_rests() {
    let (section, one, two) = two_views(BLOCK);
    let page = one / PAGE;
    let rests = |rests: bool| REST_IN_TEST.set(std::time::Duration::from_secs(if rests { 3600 } else { 0 }));
    assert_eq!(guard(one, one + BLOCK), Some(vec![page]));
    assert_eq!(guard(one, one + BLOCK), Some(Vec::new()));
    rests(true);
    assert_eq!(guard(one, one + BLOCK), Some(Vec::new()), "nothing written: as it was");
    // SAFETY (all): a view, opened by the handler.
    unsafe { ((two + 8) as *mut u8).write(1) };
    for _ in 0..3 {
        assert_eq!(guard(one, one + BLOCK), Some(vec![page]));
        assert!(writable(two), "no fault for the next write");
        assert!(writes(two, two + BLOCK, true).is_some() && !published(two, two + BLOCK) && !published(one, one + BLOCK));
        unsafe { ((two + 8) as *mut u8).write(1) };
    }
    rests(false);
    assert_eq!(guard(one, one + BLOCK), Some(vec![page]));
    assert!(!writable(two) && !writable(one));
    assert_eq!(guard(one, one + BLOCK), Some(Vec::new()));
    drop_views(section, &[one, two], BLOCK);
}

/// What is put in beside a guard is told at every view, once, and the
/// block stays read-only; until it has had its share.
#[test]
fn what_the_title_puts_in_beside_a_guard_is_told() {
    let (section, one, two) = two_views(BLOCK);
    crate::title_memory_section(section, BLOCK as u64, true);
    let page = |view: usize| view / PAGE;
    for view in [one, two] {
        assert_eq!(guard(view, view + BLOCK), Some(vec![page(view)]));
    }
    assert!(writes(one, one + BLOCK, true).is_some() && writes(two, two + BLOCK, true).is_some());
    put_count(one / BLOCK).store(0, std::sync::atomic::Ordering::Relaxed);
    let put = |byte: u8| loop {
        // SAFETY: a byte of the section's only page.
        let done = put_beside(one / BLOCK, 1, |delta| unsafe { ((one + 100).wrapping_add(delta) as *mut u8).write(byte) });
        // (Other tests hold changes of mapping.)
        if done != Beside::Cannot {
            return done;
        }
    };
    for round in 1..4 {
        assert_eq!(put(round), Beside::Done);
        // SAFETY: the view the title reads it by.
        assert_eq!(unsafe { ((two + 100) as *const u8).read_volatile() }, round);
        assert!(!writable(one) && !writable(two) && !published(one, one + BLOCK) && !published(two, two + BLOCK));
        for view in [two, one] {
            assert_eq!(guard(view, view + BLOCK), Some(vec![page(view)]));
            assert_eq!(guard(view, view + BLOCK), Some(Vec::new()));
        }
    }
    for _ in 0..crate::titlewrite::MOST {
        assert_eq!(put(9), Beside::Done);
    }
    assert_eq!(put(9), Beside::Full);
    // A refresh between gives it its share again.
    assert_eq!(guard(one, one + BLOCK), Some(vec![page(one)]));
    assert_eq!(put(9), Beside::Done);
    // Opened by a fault, it is told by that.
    assert_eq!(guard(one, one + BLOCK), Some(vec![page(one)]));
    // SAFETY: a view, opened by the handler.
    unsafe { ((one + 8) as *mut u8).write(1) };
    assert_eq!(put_beside(one / BLOCK, 1, |_| panic!("it is not guarded")), Beside::Cannot);
    assert_eq!(guard(one, one + BLOCK), Some(vec![page(one)]));
    assert_eq!(guard(one, one + BLOCK), Some(Vec::new()));
    drop_views(section, &[one, two], BLOCK);
    crate::title_memory_section_gone(section);
}

/// Stores that fault, and copies, as the title makes them: what is there
/// after, the block's guard and what the next asking says.
#[test]
fn stores_and_copies_of_the_title_leave_the_guard() {
    use std::sync::atomic::{AtomicU32, Ordering};
    unsafe extern "system-unwind" fn real(to: *mut u8, from: *const u8, n: usize) -> *mut u8 {
        // SAFETY: by the caller.
        unsafe { std::ptr::copy(from, to, n) };
        to
    }
    const SIZE: usize = 2 * BLOCK;
    let (section, one, two) = two_views(SIZE);
    crate::title_memory_section(section, SIZE as u64, true);
    let pages = |view: usize| vec![view / PAGE, view / PAGE + 1];
    assert_eq!(guard(one, one + SIZE), Some(pages(one)));
    assert_eq!(guard(two, two + SIZE), Some(pages(two)));
    let copy = crate::titlewrite::import("memcpy", real as *const () as usize);
    crate::titlewrite::ON_IN_TEST.set(true);
    let copy = if copy == real as *const () as usize {
        crate::titlewrite::copy_for_test(real as *const () as usize)
    } else {
        copy
    };
    // SAFETY: of that signature.
    let copy: unsafe extern "system-unwind" fn(*mut u8, *const u8, usize) -> *mut u8 = unsafe { std::mem::transmute(copy) };
    // No change of mapping meanwhile but the other tests' moments of it:
    // a store that meets one opens the block, as before.
    let mut kept = 0;
    let quiet = || {
        while title_memory_reading_now().is_none() {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    };
    for round in 1..200u32 {
        quiet();
        // SAFETY (all): words of the view.
        unsafe { ((one + 64) as *mut u32).write_volatile(round) };
        let was = unsafe { AtomicU32::from_ptr((two + 64) as *mut u32) }.fetch_sub(1, Ordering::SeqCst);
        assert_eq!((was, unsafe { ((one + 64) as *const u32).read_volatile() }), (round, round - 1));
        let bytes = vec![round as u8; 3000 + round as usize];
        // Over the end of the first block.
        assert_eq!(unsafe { copy((one + BLOCK - 1000) as *mut u8, bytes.as_ptr(), bytes.len()) } as usize, one + BLOCK - 1000);
        let there = unsafe { std::slice::from_raw_parts((two + BLOCK - 1000) as *const u8, bytes.len()) };
        assert!(there == bytes && unsafe { ((two + BLOCK + 2000 + round as usize) as *const u8).read_volatile() } != round as u8);
        kept += usize::from(!writable(one) && !writable(two));
        for view in [one, two] {
            assert_eq!(guard(view, view + SIZE), Some(pages(view)), "round {round}");
            assert_eq!(guard(view, view + SIZE), Some(Vec::new()), "round {round}");
        }
    }
    assert!(kept > 10, "the guard stayed {kept} times: {:?}", crate::titlewrite::DONE);
    // What is there already is not written: nothing to tell.
    for k in 0..10 {
        // SAFETY (all): as above.
        unsafe { ((one + 64) as *mut u32).write_volatile(198) };
        let same = unsafe { std::slice::from_raw_parts((one + BLOCK - 900) as *const u8, 1500) }.to_vec();
        unsafe { copy((one + BLOCK - 900) as *mut u8, same.as_ptr(), same.len()) };
        assert!(!writable(one) && !writable(two), "{k}");
    }
    assert_eq!(guard(one, one + SIZE), Some(Vec::new()));
    // Many stores to a block: it is opened.
    quiet();
    for k in 0..20 {
        unsafe { ((one + 128 + k * 4) as *mut u32).write_volatile(7) };
    }
    assert!(writable(one));
    crate::titlewrite::ON_IN_TEST.set(false);
    drop_views(section, &[one, two], SIZE);
    crate::title_memory_section_gone(section);
}

/// Of a page taken before, what is taken again is the kernel's pages
/// written since; where they are not known, all of it.
#[test]
fn memory_its_owner_tells_of_is_answered_without_the_kernel() {
    // No memory is there: nothing may ask the kernel or read it.
    let start = 0x7e00_0000_0000usize;
    let len = 4 * PAGE;
    assert!(own(start, len));
    let (first, pages) = writes(start, start + len, false).expect("answered from the journal");
    assert!(pages.is_empty());
    assert!(asked(start + PAGE, start + 2 * PAGE).is_some());
    // A copy that took its pages at `first` holds all of it.
    assert!(nothing_new(start, start + len, start / PAGE, &[first; 4], 0));

    // Bytes 0x1100..0x2100 of the second page: its parts 1 and 2.
    owner_wrote(start + PAGE + 0x1100, 0x1000);
    let (second, pages) = writes(start, start + len, false).expect("answered from the journal");
    assert_eq!(pages.len(), 1);
    let (page, write) = pages[0];
    assert_eq!(page, start / PAGE + 1);
    assert!(first < write && write < second);
    assert_eq!(parts_written(&[(page, first)]), [0b110]);
    assert!(!nothing_new(start, start + len, start / PAGE, &[first; 4], 0));
    assert!(nothing_new(start, start + len, start / PAGE, &[second; 4], 0));

    // A write across two pages is told of both; a range that is only
    // partly owned is not owned.
    owner_wrote(start + 3 * PAGE - 4, 8);
    let (_, pages) = writes(start, start + len, false).expect("answered from the journal");
    assert_eq!(pages.iter().map(|p| p.0 - start / PAGE).collect::<Vec<_>>(), [1, 2, 3]);
    assert!(!owned(start / PAGE + 3, start / PAGE + 5));

    disown(start);
    assert!(!owned(start / PAGE, start / PAGE + 1));
}

#[test]
fn what_is_taken_again_is_what_was_written() {
    // SAFETY: a fresh write-watched allocation, freed at the end.
    let p = unsafe {
        VirtualAlloc(std::ptr::null(), 4 * PAGE, MEM_RESERVE | MEM_COMMIT | MEM_WRITE_WATCH, PAGE_READWRITE)
    } as usize;
    assert_ne!(p, 0);
    let write = |at: usize| {
        // SAFETY: committed pages of ours.
        unsafe { ((p + at) as *mut u8).write_volatile(1) }
    };
    let tracked = track(p, 4 * PAGE, false).expect("watched");
    // (Other tests' memory was here.)
    (0..4).for_each(|page| write(page * PAGE + 5));
    assert_eq!(tracked.take(p, p + 4 * PAGE), [(p, p + 4 * PAGE)], "never taken");
    assert!(tracked.take(p, p + 4 * PAGE).is_empty());
    write(PAGE + 5000);
    write(PAGE + 8192);
    write(PAGE + 65535);
    write(2 * PAGE);
    assert_eq!(
        tracked.take(p, p + 4 * PAGE),
        [(p + PAGE + 4096, p + PAGE + 3 * 4096), (p + 2 * PAGE - 4096, p + 2 * PAGE + 4096)]
    );
    write(2 * PAGE + 70);
    // Two askings' writes are in what is taken after both.
    assert!(writes(p, p + 4 * PAGE, false).is_some());
    write(2 * PAGE + 9000);
    assert_eq!(tracked.take(p, p + 4 * PAGE), [(p + 2 * PAGE, p + 2 * PAGE + 4096), (p + 2 * PAGE + 8192, p + 2 * PAGE + 12288)]);
    // SAFETY: our allocation.
    unsafe { VirtualFree(p as *mut _, 0, MEM_RELEASE) };
}

/// The frames pages were last landed in.
#[test]
fn landed_pages_are_known_by_their_frame() {
    static LANDED: Landed = Landed([const { std::sync::atomic::AtomicPtr::new(std::ptr::null_mut()) }; Landed::PIECES]);
    let landed = &LANDED;
    for page in [0, 5, Landed::PAGES - 1, Landed::PAGES, 7 * Landed::PAGES + 3] {
        assert!(!landed.since(page, 0, 100));
        landed.note(page, 100);
        assert!(landed.since(page, 100, 100) && landed.since(page, 0, 100) && landed.since(page, 90, 110));
        assert!(!landed.since(page, 101, 110));
        landed.note(page, 0x1_0000_0005);
        assert!(landed.since(page, 0x1_0000_0000, 0x1_0000_0007) && !landed.since(page, 0x1_0000_0006, 0x1_0000_0007));
        assert!(!landed.since(page + 1, 0, 0x1_0000_0007));
    }
    landed.note(usize::MAX / 4096, 1);
    assert!(!landed.since(usize::MAX / 4096, 0, 1));
}

/// The set of blocks against another of the same.
#[test]
fn blocks_are_a_set() {
    let (mut set, mut other) = (Blocks::new(), BTreeSet::new());
    let mut seed = 1u64;
    let mut next = |n: usize| {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (seed >> 33) as usize % n
    };
    for round in 0..40_000 {
        // About the ends of pieces and words.
        let block = [0, 63, Blocks::IN_PIECE, 3 * Blocks::IN_PIECE - 70][next(4)] + next(140);
        if next(3) == 0 {
            assert_eq!(set.remove(block), other.remove(&block));
        } else {
            assert_eq!(set.insert(block), other.insert(block));
        }
        assert_eq!(set.contains(block), other.contains(&block));
        if round % 64 == 0 {
            let a = [0, 63, Blocks::IN_PIECE, 3 * Blocks::IN_PIECE - 70][next(4)] + next(140);
            let b = a + [next(10), next(300), 2 * Blocks::IN_PIECE + next(100)][next(3)];
            assert!(set.range(a..b).eq(other.range(a..b).copied()), "{a}..{b}");
            assert!(set.range(a..).eq(other.range(a..).copied()) && set.range(..).eq(other.iter().copied()));
            assert!(set.range(a..=b).eq(other.range(a..=b).copied()));
            assert_eq!(set.len(), other.len());
        }
    }
    assert_eq!(set.range(5..usize::MAX).next(), other.range(5..).next().copied());
}

/// What is known of a block by its bit is so at every view of its page:
/// the write through one takes the bits of all.
#[test]
fn bits_go_at_every_view() {
    const SIZE: usize = 2 * BLOCK;
    let (section, one, two) = two_views(SIZE);
    let ask = |at: usize| writes(at, at + SIZE, true).expect("a view");
    for at in [one, two, one, two] {
        ask(at);
    }
    assert!(published(one, one + SIZE) && published(two, two + SIZE));
    let (before, _) = ask(two);
    // SAFETY: the first view, opened by the handler.
    unsafe { ((one + BLOCK + 8) as *mut u8).write(1) };
    assert!(published(one, one + BLOCK) && published(two, two + BLOCK), "the other block is as it was");
    assert!(!published(one + BLOCK, one + SIZE) && !published(two + BLOCK, two + SIZE));
    let told = |at: usize| ask(at).1.iter().find(|w| w.0 == (at + BLOCK) / PAGE).map_or(0, |w| w.1);
    assert!(told(two) > before && told(one) > before);
    drop_views(section, &[one, two], SIZE);
}

/// While the kernel writes through one view, the same page at another
/// is told as written at every asking, and the first is not guarded.
#[test]
fn what_the_kernel_writes_through_is_not_guarded_for_another_view() {
    let (section, one, two) = two_views(BLOCK);
    let page = one / PAGE;
    assert_eq!(guard(one, one + BLOCK), Some(vec![page]));
    assert_eq!(guard(one, one + BLOCK), Some(Vec::new()));
    let writing = kernel_writing(two, 100);
    for _ in 0..3 {
        assert_eq!(guard(one, one + BLOCK), Some(vec![page]), "the kernel may be writing it");
        assert!(writable(two));
    }
    assert!(!written_since_taken(one, 8), "by whom is not known");
    drop(writing);
    assert_eq!(guard(one, one + BLOCK), Some(vec![page]));
    assert!(!writable(two));
    assert_eq!(guard(one, one + BLOCK), Some(Vec::new()));
    // SAFETY: opened by the handler.
    unsafe { ((two + 8) as *mut u8).write(1) };
    assert_eq!(guard(one, one + BLOCK), Some(vec![page]));
    drop_views(section, &[one, two], BLOCK);
}

/// What shaders wrote, put in past the guards and told at one view, is
/// told at the others, whose copies have not got it; and so is what we
/// wrote while a submission's one asking stands.
#[test]
fn what_is_put_in_beside_the_guards_is_told_at_every_view() {
    let (section, one, two) = two_views(BLOCK);
    writes(two, two + BLOCK, true).expect("a view");
    let (before, _) = writes(two, two + BLOCK, true).expect("a view");
    assert!(published(two, two + BLOCK));
    landed_beside(&[one / 4096 + 3], &[(one + 3 * 4096, 16)]);
    let (_, told) = writes(two, two + BLOCK, true).expect("a view");
    assert!(told.iter().any(|w| w.0 == two / PAGE && w.1 > before), "{told:?} after {before}");
    assert!(landed_lately(two + 3 * 4096, 16, 1) && !landed_lately(two + 4 * 4096, 16, 1));
    drop_views(section, &[one, two], BLOCK);
}

/// A view is cut in two by the runtime: until that is done, its pages
/// count as written wherever else they are shown.
#[test]
fn a_view_being_split_leaves_its_pages_unguarded_elsewhere() {
    const SIZE: usize = 3 * BLOCK;
    let (section, one, two) = two_views(SIZE);
    let pages: Vec<usize> = (0..3).map(|k| one / PAGE + k).collect();
    assert_eq!(guard(one, one + SIZE), Some(pages.clone()));
    assert_eq!(guard(one, one + SIZE), Some(Vec::new()));
    let changing = title_memory_remapping();
    title_memory_splitting(two, SIZE);
    title_memory_unmapping(two, SIZE);
    for _ in 0..2 {
        assert_eq!(guard(one, one + SIZE), Some(pages.clone()), "written through the part that stays");
    }
    // The first and last page stay mapped.
    for k in [0, 2] {
        title_memory_remapped(two + k * BLOCK, BLOCK);
        crate::inplace::title_memory_view(two + k * BLOCK, BLOCK, section, (k * BLOCK) as u64);
    }
    drop(changing);
    assert_eq!(guard(one, one + SIZE), Some(pages));
    assert_eq!(guard(one, one + SIZE), Some(Vec::new()));
    assert!(!writable(two) && writable(two + BLOCK) && !writable(two + 2 * BLOCK));
    drop_views(section, &[one, two], SIZE);
}

/// A page shown in more than `MANY_VIEWS` views is guarded at each by
/// itself: the others stay writable, and nothing looks through them all.
#[test]
fn a_page_of_many_views_is_guarded_one_view_at_a_time() {
    let (section, one, two) = two_views(BLOCK);
    let filler = one + (1 << 45);
    for n in 0..MANY_VIEWS {
        crate::inplace::title_memory_view(filler + n * BLOCK, BLOCK, section, 0);
    }
    assert_eq!(guard(one, one + BLOCK), Some(vec![one / PAGE]));
    assert!(writable(two), "another view of it is left alone");
    // SAFETY: the guarded view, opened by the handler.
    unsafe { ((one + 8) as *mut u8).write(1) };
    assert_eq!(guard(one, one + BLOCK), Some(vec![one / PAGE]));
    title_memory_remapped(filler, MANY_VIEWS * BLOCK);
    drop_views(section, &[one, two], BLOCK);
}

/// A write or mapping that runs past the end of the address space (a
/// title's `fread` with a huge count) covers up to the end; the sum used
/// to overflow. Up there no test has guarded blocks.
#[test]
fn ranges_past_the_address_space_end_do_not_overflow() {
    let top = usize::MAX - 16;
    writing(top, PAGE);
    title_memory_remapped(top, usize::MAX);
}

/// Guarded view memory asked about unguarded is not write-watched, and
/// neither waits on `Asking::hold` nor asks the kernel (which would refuse);
/// asked guarded, it answers as before (after victory-nvidia `b36fff9e`).
#[test]
fn guarded_view_memory_asked_unguarded_asks_no_kernel() {
    use std::sync::mpsc;
    use std::time::Duration;
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Memory::{
        CreateFileMappingW, FILE_MAP_WRITE, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile, UnmapViewOfFile,
    };

    const SIZE: usize = 2 * BLOCK;
    struct View(MEMORY_MAPPED_VIEW_ADDRESS);
    impl Drop for View {
        fn drop(&mut self) {
            title_memory_unmapping(self.0.Value as usize, SIZE);
            // SAFETY: our view is still mapped.
            unsafe { UnmapViewOfFile(self.0) };
        }
    }
    // SAFETY: a new committed pagefile section; the view keeps it after the handle closes.
    let view = unsafe {
        let section = CreateFileMappingW(INVALID_HANDLE_VALUE, std::ptr::null(), PAGE_READWRITE, 0, SIZE as u32, std::ptr::null());
        assert!(!section.is_null());
        let view = MapViewOfFile(section, FILE_MAP_WRITE, 0, 0, SIZE);
        CloseHandle(section);
        assert!(!view.Value.is_null());
        View(view)
    };
    let start = view.0.Value as usize;
    let (first, last) = (start / PAGE, (start + SIZE).div_ceil(PAGE));
    // Taken once: its blocks are read-only by our hand from here on.
    assert!(writes(start, start + SIZE, true).is_some());
    assert!(guarded(start, start + SIZE));
    // Hold `Asking` on the range: the unguarded fast-path must return `None`
    // immediately without waiting on `Asking::hold` or calling `GetWriteWatch`.
    let (tx, rx) = mpsc::channel();
    let hold = Asking::hold(first, last);
    let worker = std::thread::spawn(move || {
        let res = writes(start, start + SIZE, false);
        let _ = tx.send(res.is_none());
    });
    let fast_none = rx.recv_timeout(Duration::from_secs(2));
    drop(hold);
    worker.join().unwrap();
    assert_eq!(fast_none, Ok(true), "guarded view memory asked unguarded must return None without Asking::hold or kernel ask");
    assert!(writes(start, start + SIZE, true).is_some(), "guarded, as before");
}
