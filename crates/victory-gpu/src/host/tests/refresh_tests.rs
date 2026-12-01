use super::Batch;
use crate::shadow::Shadow;
use std::sync::Arc;
use windows_sys::Win32::System::Memory::{
    CreateFileMappingW, FILE_MAP_WRITE, MEM_COMMIT, MEM_RESERVE, MapViewOfFile, PAGE_READWRITE,
    VirtualAlloc,
};

const PAGE: usize = 64 << 10;
const MEM_WRITE_WATCH: u32 = 0x20_0000;

/// Title memory for the tests (never given back: copies of it stay in
/// the guards): write-watched, or a view of a section.
fn title(len: usize, view: bool) -> usize {
    // SAFETY: plain allocations.
    let at = unsafe {
        if view {
            let section =
                CreateFileMappingW(-1isize as _, std::ptr::null(), PAGE_READWRITE, 0, len as u32, std::ptr::null());
            let at = MapViewOfFile(section, FILE_MAP_WRITE, 0, 0, len).Value as usize;
            // As the runtime tells of it.
            crate::title_memory_section(section as usize, len as u64, true);
            crate::title_memory_remapped(at, len);
            crate::title_memory_view(at, len, section as usize, 0);
            at
        } else {
            VirtualAlloc(std::ptr::null(), len, MEM_RESERVE | MEM_COMMIT | MEM_WRITE_WATCH, PAGE_READWRITE) as usize
        }
    };
    assert_ne!(at, 0);
    at
}

/// Title memory of `blocks` pages in a placeholder, one view to a page,
/// and every fourth page not there: as a title that streams has it.
fn with_holes(blocks: usize) -> usize {
    use windows_sys::Win32::System::Memory::{
        MEM_PRESERVE_PLACEHOLDER, MEM_RELEASE, MEM_REPLACE_PLACEHOLDER, MEM_RESERVE_PLACEHOLDER, MapViewOfFile3, PAGE_NOACCESS,
        VirtualAlloc2, VirtualFree,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    // SAFETY: a placeholder and a section of our own.
    unsafe {
        let at = VirtualAlloc2(
            GetCurrentProcess(),
            std::ptr::null(),
            blocks * PAGE,
            MEM_RESERVE | MEM_RESERVE_PLACEHOLDER,
            PAGE_NOACCESS,
            std::ptr::null_mut(),
            0,
        ) as usize;
        assert_ne!(at, 0);
        let len = blocks * PAGE;
        let section =
            CreateFileMappingW(-1isize as _, std::ptr::null(), PAGE_READWRITE, (len >> 32) as u32, len as u32, std::ptr::null());
        for block in (0..blocks).filter(|b| b % 4 != 3) {
            let to = at + block * PAGE;
            VirtualFree(to as *mut _, PAGE, MEM_RELEASE | MEM_PRESERVE_PLACEHOLDER);
            let view = MapViewOfFile3(
                section,
                GetCurrentProcess(),
                to as *const _,
                (block * PAGE) as u64,
                PAGE,
                MEM_REPLACE_PLACEHOLDER,
                PAGE_READWRITE,
                std::ptr::null_mut(),
                0,
            );
            assert_eq!(view.Value as usize, to);
            crate::title_memory_remapped(to, PAGE);
        }
        at
    }
}

fn memory(len: usize) -> *mut u8 {
    // SAFETY: a plain allocation.
    unsafe { VirtualAlloc(std::ptr::null(), len, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE).cast() }
}

#[test]
fn narrow_title_write_keeps_only_unaffected_refreshes() {
    let private = title(PAGE, false);
    let mapped = title(PAGE, true);
    for (at, keep, retained) in [(private, true, 2), (private, false, 0), (mapped, true, 0)] {
        let mut batch = Batch::default();
        for (key, from, to) in [(1, 0, 16), (2, 16, 32), (3, 32, 48), (4, 24, 40)] {
            batch.ahead.insert(key, (at + from, at + to));
        }
        let texture = Arc::new(());
        assert!(batch.texture_due(&texture));
        batch.title_wrote(at + 16, 16, keep);
        assert_eq!(batch.ahead.len(), retained);
        if retained != 0 {
            assert!(batch.ahead.contains_key(&1));
            assert!(batch.ahead.contains_key(&3));
        }
        assert!(batch.texture_due(&texture));
    }
}

#[test]
fn narrow_title_write_refreshes_changed_bytes_with_the_switch_on_and_off() {
    for keep in [false, true] {
        let region = title(PAGE, false);
        let copies = [(0, 128), (256, 128)].map(|(offset, len)| {
            let start = region + offset;
            let data = memory(len);
            assert!(!data.is_null());
            // SAFETY: these bytes are in the test's private allocation.
            unsafe { std::ptr::write_bytes(start as *mut u8, 0x19, len) };
            (Shadow::unbacked(start as u64, data, len as u64, false), data, start, len)
        });
        crate::watch::ask_once(&[(region, region + PAGE)]);
        let mut batch = Batch::default();
        for (shadow, _, start, len) in &copies {
            batch.add(shadow, *start, *len);
        }
        batch.flush();
        for (shadow, _, start, len) in &copies {
            batch.ahead.insert(Arc::as_ptr(shadow) as usize, (*start, *start + *len));
        }
        let bytes = [0xA5u8; 32];
        let dst = region + 96;
        batch.title_wrote(dst, bytes.len(), keep);
        super::copy_mapped(dst as *mut u8, bytes.as_ptr(), bytes.len(), true);
        crate::watch::wrote(dst, bytes.len());
        for (shadow, _, start, len) in &copies {
            batch.add(shadow, *start, *len);
        }
        assert_eq!(batch.refreshes.len(), if keep { 1 } else { 2 });
        batch.flush();
        crate::watch::ask_once_end();
        for (_, data, start, len) in &copies {
            // SAFETY: the private test allocations remain live, and flush has finished.
            unsafe {
                assert_eq!(
                    std::slice::from_raw_parts(*data, *len),
                    std::slice::from_raw_parts(*start as *const u8, *len)
                );
            }
        }
    }
}

/// `VICTORY_WRITTEN_AT` (`Batch::title_written_at`, #3524 a8ef506): over
/// random submissions of refreshes, fills and copies of ours into title
/// memory, everything a refresh or a fill asked for before a copy that
/// writes its bytes was done before that copy (the bytes it holds are
/// those of before), and at the end every refresh and fill holds the
/// bytes of the time it was asked: no write lost, none seen early. The
/// old path (all done before each copy) is run the same way, and
/// `VICTORY_CHEAP_PREP`'s (what a copy touches found by index).
#[test]
fn written_at_does_first_whatever_reads_the_written_bytes() {
    const SPAN: usize = 4096;
    let mut random = Random(0x9E37_79B9_7F4A_7C15);
    for round in 0..60 {
        // 0: written_at; 1: the old path; 2: written_at with the index.
        let mode = round % 3;
        let scoped = mode != 1;
        let region = title(PAGE, false);
        for i in 0..SPAN {
            // SAFETY: the test's own private allocation.
            unsafe { (region as *mut u8).add(i).write((i * 7 + round) as u8) };
        }
        // Copies of four ranges, refreshed whole and given as ahead (as
        // `refresh_front` does), then asked for in pieces.
        let ranges = [(0usize, 1024usize), (768, 1024), (2048, 512), (2560, 1536)];
        let copies: Vec<(Arc<Shadow>, *mut u8, usize, usize)> = ranges
            .iter()
            .map(|&(offset, len)| {
                let data = memory(len);
                assert!(!data.is_null());
                (Shadow::unbacked((region + offset) as u64, data, len as u64, false), data, region + offset, len)
            })
            .collect();
        crate::watch::ask_once(&[(region, region + PAGE)]);
        let mut batch = Batch::default();
        if mode == 2 {
            batch.keyed = Some(Box::default());
        }
        for (shadow, _, start, len) in &copies {
            batch.add(shadow, *start, *len);
        }
        batch.flush();
        if random.below(2) == 0 {
            for (shadow, _, start, len) in &copies {
                batch.ahead_insert(Arc::as_ptr(shadow) as usize, (*start, *start + *len));
            }
        }
        // What was asked and not yet seen done: refreshes (copy, from,
        // to, the bytes then), fills (destination, from, to, the bytes).
        let mut refreshes: Vec<(usize, usize, usize, Vec<u8>)> = Vec::new();
        let mut fills: Vec<(*mut u8, usize, usize, Vec<u8>)> = Vec::new();
        let held = |c: usize, from: usize, to: usize| -> Vec<u8> {
            let (_, data, start, _) = &copies[c];
            // SAFETY: inside the copy's own allocation.
            unsafe { std::slice::from_raw_parts(data.add(from - start), to - from).to_vec() }
        };
        // SAFETY: inside the test's title memory.
        let now = |from: usize, to: usize| unsafe { std::slice::from_raw_parts(from as *const u8, to - from).to_vec() };
        for _ in 0..40 {
            match random.below(3) {
                0 => {
                    let c = random.below(copies.len());
                    let (shadow, _, start, len) = &copies[c];
                    let from = start + random.below(*len);
                    let to = (from + 1 + random.below(256)).min(start + len);
                    batch.add(shadow, from, to - from);
                    refreshes.push((c, from, to, now(from, to)));
                }
                1 => {
                    let from = region + random.below(SPAN - 64);
                    let len = 1 + random.below(64);
                    let dst = memory(len);
                    batch.push_fill(dst as usize, from, len);
                    fills.push((dst, from, from + len, now(from, from + len)));
                }
                _ => {
                    let dst = region + random.below(SPAN - 128);
                    let len = 1 + random.below(128);
                    if scoped {
                        batch.title_written_at(dst, len);
                    } else {
                        batch.fill();
                        batch.title_wrote(dst, len, false);
                    }
                    let over = |from: usize, to: usize| from < dst + len && dst < to;
                    refreshes.retain(|(c, from, to, then)| {
                        if !over(*from, *to) {
                            return true;
                        }
                        assert_eq!(&held(*c, *from, *to), then, "round {round}: a refresh over the write was not done before it");
                        false
                    });
                    fills.retain(|(dst, from, to, then)| {
                        if !over(*from, *to) {
                            return true;
                        }
                        // SAFETY: the fill's own allocation.
                        let got = unsafe { std::slice::from_raw_parts(*dst, to - from) };
                        assert_eq!(got, &then[..], "round {round}: a fill over the write was not done before it");
                        false
                    });
                    let bytes: Vec<u8> = (0..len).map(|_| random.below(256) as u8).collect();
                    super::copy_mapped(dst as *mut u8, bytes.as_ptr(), len, true);
                    crate::watch::wrote(dst, len);
                }
            }
        }
        batch.fill();
        batch.flush();
        crate::watch::ask_once_end();
        for (c, from, to, then) in &refreshes {
            assert_eq!(&held(*c, *from, *to), then, "round {round}: a refresh holds other bytes than when asked");
        }
        for (dst, from, to, then) in &fills {
            // SAFETY: the fill's own allocation.
            let got = unsafe { std::slice::from_raw_parts(*dst, to - from) };
            assert_eq!(got, &then[..], "round {round}: a fill holds other bytes than when asked");
        }
    }
}

/// `VICTORY_WRITTEN_AT` and pages the title shows twice: a write through
/// one address is a write of the bytes at the other, so a refresh pending
/// there is done before it, though the addresses do not overlap.
#[test]
fn written_at_does_all_first_for_pages_shown_twice() {
    use windows_sys::Win32::System::Memory::{FILE_MAP_WRITE, MapViewOfFile};
    let len = PAGE;
    // SAFETY: a section of the test's own, shown at two addresses.
    let (a, b) = unsafe {
        let section = CreateFileMappingW(-1isize as _, std::ptr::null(), PAGE_READWRITE, 0, len as u32, std::ptr::null());
        let a = MapViewOfFile(section, FILE_MAP_WRITE, 0, 0, len).Value as usize;
        let b = MapViewOfFile(section, FILE_MAP_WRITE, 0, 0, len).Value as usize;
        assert!(a != 0 && b != 0);
        crate::title_memory_section(section as usize, len as u64, true);
        for at in [a, b] {
            crate::title_memory_remapped(at, len);
            crate::title_memory_view(at, len, section as usize, 0);
        }
        (a, b)
    };
    assert!(crate::inplace::has_alias(a, a + 64));
    // SAFETY: the views above.
    unsafe { std::ptr::write_bytes(a as *mut u8, 0x11, 256) };
    let data = memory(256);
    let shadow = Shadow::unbacked(b as u64, data, 256, false);
    let mut batch = Batch::default();
    batch.add(&shadow, b, 256);
    // At `a`, the same bytes as `b`.
    batch.title_written_at(a + 64, 32);
    // SAFETY: the copy's allocation.
    let held = unsafe { std::slice::from_raw_parts(data, 256) };
    assert_eq!(held, &[0x11u8; 256][..], "the refresh at the other address was done before the write");
    assert!(batch.refreshes.is_empty());
}

/// `VICTORY_CHEAP_PREP` (`super::Where`): over random items (empty,
/// reversed, short, long, over the top of the address space) and random
/// writes, every item whose range overlaps a write (`from < end && dst <
/// to`) is among those the write finds, whatever the blocks.
#[test]
fn cheap_prep_index_finds_every_item_a_write_overlaps() {
    use super::Where;
    let mut random = Random(0x2545_F491_4F6C_DD1D);
    const MIB: usize = 1 << 20;
    let base = 0x7_0000_0000usize;
    for round in 0..200 {
        let mut at = Where::default();
        let mut items: Vec<(usize, usize)> = Vec::new();
        for item in 0..(1 + random.below(300)) {
            let from = match random.below(8) {
                0 => usize::MAX - random.below(4 * MIB),
                _ => base + random.below(256 * MIB),
            };
            let to = match random.below(6) {
                0 => from,
                1 => from.saturating_sub(random.below(3 * MIB)),
                2 => from.saturating_add(random.below(128 * MIB)),
                3 => usize::MAX,
                _ => from.saturating_add(random.below(3 * MIB)),
            };
            at.note(item, from, to);
            items.push((from, to));
        }
        for _ in 0..200 {
            let dst = match random.below(8) {
                0 => usize::MAX - random.below(4 * MIB),
                _ => base + random.below(260 * MIB),
            };
            let most = if random.below(4) == 0 { 2 * MIB } else { 4096 };
            let end = dst.saturating_add(1 + random.below(most));
            if end == dst || !Where::narrow(dst, end) {
                continue;
            }
            let mut seen = vec![false; items.len()];
            at.find(dst, end, |item| {
                seen[item] = true;
                false
            });
            for (item, &(from, to)) in items.iter().enumerate() {
                if from < end && dst < to {
                    assert!(seen[item], "round {round}: item {item} [{from:#x}, {to:#x}) not found by [{dst:#x}, {end:#x})");
                }
            }
        }
        at.clear();
        assert!(!at.find(base, base + 1, |_| true));
    }
}

/// `VICTORY_CHEAP_PREP`: a copy of ours into title memory forgets the
/// same kept ranges and textures with the index as without, over random
/// ranges spread over 256 MiB (many blocks), writes narrow and wide, and
/// textures that read all of title memory; and the frame line's counters
/// count the writes found by index.
#[test]
fn cheap_prep_title_writes_forget_the_same_as_the_walk() {
    use std::sync::atomic::Ordering;
    const MIB: usize = 1 << 20;
    let base = 0x6_0000_0000usize;
    let mut random = Random(0x9E37_79B9_7F4A_7C15 ^ 0x51);
    let sorted = |m: &super::ByCopy<(usize, usize)>| {
        let mut v: Vec<(usize, (usize, usize))> = m.iter().map(|(&k, &r)| (k, r)).collect();
        v.sort_unstable();
        v
    };
    let keyed_before = super::KEYED[0].load(Ordering::Relaxed);
    // Narrow writes that made the index forget something, so that the
    // test is not one of writes that touch nothing.
    let mut forgot = 0;
    for round in 0..40 {
        let mut plain = Batch::default();
        let mut keyed = Batch::default();
        keyed.keyed = Some(Box::default());
        let textures: Vec<Arc<u64>> = (0..64).map(Arc::new).collect();
        for step in 0..400 {
            match random.below(10) {
                0..=3 => {
                    let key = 1 + random.below(500);
                    let from = base + random.below(256 * MIB);
                    let most = if random.below(8) == 0 { 96 * MIB } else { 64 << 10 };
                    let to = from + random.below(most);
                    plain.ahead_insert(key, (from, to));
                    keyed.ahead_insert(key, (from, to));
                }
                4..=5 => {
                    let t = &textures[random.below(textures.len())];
                    if random.below(16) == 0 {
                        assert_eq!(plain.texture_due(t), keyed.texture_due(t));
                    } else {
                        let at = base + random.below(256 * MIB);
                        let len = random.below(4 * MIB);
                        assert_eq!(plain.texture_due_at(t, (at, len)), keyed.texture_due_at(t, (at, len)));
                    }
                }
                _ => {
                    let dst = base + random.below(256 * MIB);
                    let most = if random.below(10) == 0 { 128 * MIB } else { 8192 };
                    let len = 1 + random.below(most);
                    let held = keyed.ahead.len() + keyed.textures.len();
                    plain.title_written_at(dst, len);
                    keyed.title_written_at(dst, len);
                    if len <= 8192 && keyed.ahead.len() + keyed.textures.len() < held {
                        forgot += 1;
                    }
                }
            }
            assert_eq!(sorted(&plain.ahead), sorted(&keyed.ahead), "round {round} step {step}: kept ranges");
            assert_eq!(sorted(&plain.textures), sorted(&keyed.textures), "round {round} step {step}: textures");
        }
    }
    assert!(super::KEYED[0].load(Ordering::Relaxed) > keyed_before);
    assert!(forgot >= 100, "only {forgot} narrow writes forgot anything");
}

struct Random(u64);

impl Random {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) as usize % n
    }
}

/// Prepares as a submission does: one asking for all the ranges, the
/// refreshes in several flushes, the asking's end.
fn submission(ranges: &[(Arc<Shadow>, usize, usize)], flushes: usize) {
    // One at a time, as submissions are.
    static ONE: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    let asked: Vec<(usize, usize)> = ranges.iter().filter(|r| !r.0.unwatched()).map(|r| (r.1, r.1 + r.2)).collect();
    crate::watch::ask_once(&asked);
    let mut batch = Batch::default();
    for part in ranges.chunks(ranges.len().div_ceil(flushes).max(1)) {
        for (shadow, at, len) in part {
            batch.add(shadow, *at, *len);
        }
        batch.flush();
    }
    crate::watch::ask_once_end();
}

/// Whatever is written where, by the title or by us, and whichever
/// copies (of both kinds of memory, over one another, none on a page
/// line) are refreshed in which ranges: a refreshed range holds what
/// title memory holds.
#[test]
fn refreshed_ranges_hold_title_memory() {
    // SAFETY (all blocks): title memory and copies of the test's own,
    // written by this thread and, in `Batch::flush`, by the threads that
    // refresh, which are done when it returns.
    let mut random = Random(0x1234_5678_9ABC_DEF1);
    const LEN: usize = 24 * PAGE;
    let regions = [title(LEN, false), title(LEN, true)];
    let mut copies = Vec::new();
    for &region in &regions {
        for (from, to) in [(0, LEN), (100, LEN - 5000), (3 * PAGE + 777, 9 * PAGE + 10), (8 * PAGE, 8 * PAGE + 300), (PAGE, 20 * PAGE)] {
            let data = memory(to - from);
            copies.push((Shadow::unbacked((region + from) as u64, data, (to - from) as u64, false), data));
        }
    }
    let byte = |at: usize| unsafe { (at as *const u8).read_volatile() };
    for round in 0..600 {
        for _ in 0..random.below(4) {
            let at = regions[random.below(2)] + random.below(LEN - 64);
            let n = 1 + random.below(60);
            if random.below(3) == 0 {
                // What shaders wrote.
                let was: Vec<u8> = (0..n).map(|i| byte(at + i)).collect();
                let now: Vec<u8> = was.iter().map(|b| if random.below(2) == 0 { *b } else { random.below(256) as u8 }).collect();
                Shadow::put(at, &was, &now);
                assert!(now.iter().enumerate().all(|(i, &b)| byte(at + i) == b), "not put");
                continue;
            }
            for i in 0..n {
                unsafe { ((at + i) as *mut u8).write_volatile(random.below(256) as u8) };
            }
        }
        let mut ranges = Vec::new();
        for (shadow, _) in &copies {
            if random.below(3) == 0 {
                continue;
            }
            let (start, len) = shadow.span();
            let (start, len) = (start as usize, len as usize);
            // Often the range of the time before, as a list's is.
            let from = if random.below(2) == 0 { 0 } else { random.below(len) };
            let n = if random.below(2) == 0 { len - from } else { 1 + random.below(len - from) };
            ranges.push((shadow.clone(), start + from, n));
        }
        if ranges.is_empty() {
            continue;
        }
        let flushes = 1 + random.below(3);
        submission(&ranges, flushes);
        for (shadow, at, n) in &ranges {
            let data = copies.iter().find(|c| Arc::ptr_eq(&c.0, shadow)).unwrap().1;
            let start = shadow.span().0 as usize;
            let same = unsafe {
                std::slice::from_raw_parts(*at as *const u8, *n) == std::slice::from_raw_parts(data.add(at - start), *n)
            };
            assert!(same, "round {round}: {at:#x}+{n:#x} of a copy at {start:#x}; first byte {}", byte(*at));
        }
    }
}

/// A copy in the card's memory, with the card's side and the sends to it
/// played by the test.
struct Carded {
    shadow: Arc<Shadow>,
    data: usize,
    start: usize,
    len: usize,
    /// The last send, the last send every fetch to come is behind, and
    /// the card's bytes: the queue's order is the order it is locked in.
    card: std::sync::Mutex<(u64, u64, Vec<u8>)>,
    /// Whether a flight that writes it has not landed.
    flying: std::sync::atomic::AtomicBool,
    /// The dword of each eight its shaders write.
    class: usize,
}

impl Carded {
    fn new(start: usize, len: usize, class: usize) -> Carded {
        let data = memory(len);
        Carded {
            shadow: Shadow::unbacked(start as u64, data, len as u64, true),
            data: data as usize,
            start,
            len,
            card: std::sync::Mutex::new((0, 0, vec![0; len])),
            flying: std::sync::atomic::AtomicBool::new(false),
            class,
        }
    }

    /// What changed on the CPU's side goes up.
    fn send(&self) {
        let mut card = self.card.lock().unwrap();
        card.0 += 1;
        let (number, merged) = (card.0, card.1);
        for (a, b) in self.shadow.send_up(number, merged) {
            // SAFETY: the copy's bytes; nothing writes those that are to
            // go up.
            unsafe { std::ptr::copy_nonoverlapping((self.data + a) as *const u8, card.2[a..b].as_mut_ptr(), b - a) };
        }
    }
}

/// Everything at once: the title writes its memory on two threads, the
/// submitting thread puts its bytes in under shader writes
/// (`Shadow::merge_under_writes`), refreshes copies that overlap (two in
/// the card's memory, one not), sends up what changed and declares what
/// the next flight's shaders write, and what flights wrote is landed
/// meanwhile (`crate::land`, beside the guards). When all of it stands
/// still and the copies are refreshed once more, each of them, and the
/// card's side of those that have one, hold what title memory holds, and
/// title memory what was written last.
///
/// Into the first copy shaders write besides through a view nobody
/// declared, words the title does not write: nothing that goes up ever
/// puts an older value over those.
///
/// (It fails in the first rounds if `landed_beside` notes nothing, or
/// only takes the block out of the guards' clean ones and leaves its bit,
/// or if a fault leaves the bit; in some thousand rounds,
/// `VICTORY_TEST_ROUNDS`, if what is landed is noted before it is in.)
#[test]
fn landings_title_writes_and_light_refreshes_at_once() {
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    assert!(crate::safecopy::on());
    const LEN: usize = 24 * PAGE;
    let rounds: usize = std::env::var("VICTORY_TEST_ROUNDS").ok().and_then(|v| v.parse().ok()).unwrap_or(120);
    let region = title(LEN, true);
    let dword = |at: usize| unsafe { &*((region + at) as *const AtomicU32) };
    let carded = [Carded::new(region, LEN, 3), Carded::new(region + 4 * PAGE + 1000, LEN - 6 * PAGE - 4, 5)];
    let plain = {
        let (start, len) = (region + 700, LEN - 9000);
        let data = memory(len);
        (Shadow::unbacked(start as u64, data, len as u64, false), start, len, data as usize)
    };
    // What was last written so, by offset.
    let mut undeclared = std::collections::HashMap::new();
    let exact = std::env::var_os("VICTORY_SEND_CHANGED").is_some_and(|v| v != "0");
    let stop = AtomicBool::new(false);
    // Also when an assertion fails on one of the threads.
    struct Stop<'a>(&'a AtomicBool);
    impl Drop for Stop<'_> {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Relaxed);
        }
    }
    // Held shared by who writes title memory, alone while it is looked at.
    let still = std::sync::RwLock::new(());
    let (fly, flights) = std::sync::mpsc::channel::<(usize, Vec<(usize, usize)>, u32)>();
    std::thread::scope(|s| {
        for t in 0..2usize {
            let (stop, still) = (&stop, &still);
            s.spawn(move || {
                let mut random = Random(0x7777_1234_0000_0001 + t as u64 * 0x1111);
                let mut value = 0u32;
                while !stop.load(Ordering::Relaxed) {
                    {
                        let _moving = still.read().unwrap();
                        for _ in 0..3 {
                            value += 1;
                            // Of each eight dwords, one a thread.
                            let at = random.below(LEN / 32) * 32 + 4 * (1 + t);
                            dword(at).store(value, Ordering::Relaxed);
                        }
                    }
                    std::thread::sleep(std::time::Duration::from_micros(20));
                }
            });
        }
        // Lands flights.
        {
            let (carded, stop) = (&carded, &stop);
            s.spawn(move || {
                let _stop = Stop(stop);
                while let Ok((which, ranges, value)) = flights.recv() {
                    let c = &carded[which];
                    // Fetched: the card's bytes, behind every send so far.
                    let (after, now) = {
                        let card = c.card.lock().unwrap();
                        (card.0, card.2.clone())
                    };
                    // By piece: 64 KiB of title memory.
                    let mut pieces = Vec::new();
                    for &(from, to) in &ranges {
                        let mut at = from;
                        while at < to {
                            let next = ((c.start + at) / PAGE * PAGE + PAGE - c.start).min(to);
                            pieces.push((at, next, now.as_ptr() as usize + at));
                            at = next;
                        }
                    }
                    let parts: Vec<_> = pieces.chunks(3).collect();
                    crate::land::each(parts.len(), &|i| {
                        let mut notes = crate::land::Notes::default();
                        // SAFETY: the bytes of `now`; each piece once.
                        unsafe { c.shadow.land_card(parts[i], after, &mut notes) };
                        notes.flush();
                    });
                    for &(from, to) in &ranges {
                        for at in (from..to).filter(|at| (c.start - region + at) % 32 == 4 * c.class) {
                            // (The next fetch may have brought more.)
                            assert!(dword(c.start - region + at).load(Ordering::Relaxed) >= value, "not landed");
                        }
                    }
                    let done: Vec<_> = ranges.iter().map(|&(a, b)| (c.start + a, c.start + b)).collect();
                    c.shadow.copy_back_done(&done);
                    c.card.lock().unwrap().1 = after;
                    c.flying.store(false, Ordering::Release);
                }
            });
        }
        let _stop = Stop(&stop);
        let mut random = Random(0xABCD_EF01_2345_6789);
        let check = |round: usize, random: &mut Random, quiet: bool| {
            for c in &carded {
                if c.shadow.writes_pending() {
                    let mut runs = usize::MAX;
                    assert!(!c.shadow.merge_under_writes(c.start, c.len, &mut runs), "round {round}");
                }
            }
            let mut ranges = Vec::new();
            for (shadow, start, len) in
                carded.iter().map(|c| (&c.shadow, c.start, c.len)).chain([(&plain.0, plain.1, plain.2)])
            {
                // All of it, or a part; often the same part.
                let (from, n) = match random.below(3) {
                    _ if quiet => (0, len),
                    0 => (0, len),
                    1 => (len / 3 / 4 * 4, len / 2 / 4 * 4),
                    _ => {
                        let from = random.below(len / 4) * 4;
                        (from, (4 + random.below((len - from) / 4) * 4).min(len - from))
                    }
                };
                ranges.push((shadow.clone(), start + from, n));
            }
            submission(&ranges, 1 + random.below(3));
            carded.iter().for_each(Carded::send);
        };
        let mut value = 1u32;
        for round in 0..rounds {
            check(round, &mut random, false);
            if exact {
                let c = &carded[0];
                let mut card = c.card.lock().unwrap();
                for _ in 0..40 {
                    value += 1;
                    let at = random.below(LEN / 32) * 32 + 4 * 6;
                    card.2[at..at + 4].copy_from_slice(&value.to_le_bytes());
                    undeclared.insert(at, value);
                }
            }
            // The flight of this submission: its shaders' writes.
            for (which, c) in carded.iter().enumerate() {
                if c.flying.swap(true, Ordering::Acquire) {
                    continue;
                }
                value += 1;
                let mut ranges: Vec<(usize, usize)> = Vec::new();
                let first = random.below(6) * PAGE / 2;
                for k in 0..2 {
                    let from = first + k * 9 * PAGE + 4 * random.below(9000);
                    let to = (from + 4 * (1 + random.below(7 * PAGE / 4))).min(c.len);
                    if from < to {
                        ranges.push((from, to));
                    }
                }
                for &(from, to) in &ranges {
                    c.shadow.writing(c.start + from, to - from);
                }
                {
                    let mut card = c.card.lock().unwrap();
                    for &(from, to) in &ranges {
                        for at in (from..to).filter(|at| (c.start - region + at) % 32 == 4 * c.class) {
                            card.2[at..at + 4].copy_from_slice(&value.to_le_bytes());
                        }
                    }
                }
                fly.send((which, ranges, value)).unwrap();
            }
            if round % 20 != 19 {
                continue;
            }
            // Still: no flight in the air, no title write.
            let _still = still.write().unwrap();
            while carded.iter().any(|c| c.flying.load(Ordering::Acquire)) {
                assert!(!stop.load(Ordering::Relaxed), "the landing thread failed");
                std::thread::yield_now();
            }
            check(round, &mut random, true);
            // SAFETY: the test's own memory, written by nobody now.
            let bytes = |at: usize, len: usize| unsafe { std::slice::from_raw_parts(at as *const u8, len) };
            let first = |a: &[u8], b: &[u8]| a.iter().zip(b).position(|(x, y)| x != y);
            for c in &carded {
                let (held, there) = (bytes(c.data, c.len), bytes(c.start, c.len));
                assert_eq!(first(held, there), None, "round {round}: a card copy's CPU side (class {})", c.class);
                let card = c.card.lock().unwrap();
                let mut side = card.2.clone();
                if c.class == carded[0].class {
                    // (They may have been landed meanwhile, by a flight
                    // that declared their range, and may not.)
                    for (&at, &value) in &undeclared {
                        let on_card = u32::from_le_bytes(side[at..at + 4].try_into().unwrap());
                        assert_eq!(on_card, value, "round {round}: an older value at {at:#x}");
                        side[at..at + 4].copy_from_slice(&there[at..at + 4]);
                    }
                }
                assert_eq!(first(&side, there), None, "round {round}: a card copy's card side (class {})", c.class);
            }
            assert_eq!(first(bytes(plain.3, plain.2), bytes(plain.1, plain.2)), None, "round {round}: the other copy");
        }
        drop(fly);
    });
}

/// The title's bytes put in under shader writes, for a copy of 174 MB
/// whose shader writes were declared as 40 ranges that overlap, with 12
/// pages written since. Run with `--ignored --nocapture`, and with
/// `VICTORY_LIGHT_REFRESH=0` for the way it was.
#[test]
#[ignore]
fn bytes_under_overlapping_ranges() {
    const BIG: usize = 174 << 20;
    let big = title(BIG, true);
    // SAFETY (both): the test's own memory.
    unsafe { std::ptr::write_bytes(big as *mut u8, 1, BIG) };
    let copy = Shadow::unbacked(big as u64, memory(BIG), BIG as u64, true);
    copy.update(big, BIG);
    copy.take_dirty();
    for i in 0..40 {
        copy.writing(big + i * 5920, BIG - i * 5920);
    }
    let mut best = f64::MAX;
    for round in 0..30 {
        for i in 0..12 {
            unsafe { ((big + (i * 211 + round) % 2700 * PAGE + 64) as *mut u8).write_volatile(round as u8) };
        }
        let started = std::time::Instant::now();
        let mut runs = usize::MAX;
        assert!(!copy.merge_under_writes(big, BIG, &mut runs));
        best = best.min(started.elapsed().as_secs_f64() * 1e3);
        copy.take_dirty();
    }
    println!("VICTORY_LIGHT_REFRESH {}: best {best:.3} ms", crate::watch::light());
}

/// What the refreshes known to copy nothing cost: 8,192 small copies of
/// view memory and of write-watched memory, all taken, looked at under
/// the submission's one asking as a flush of more than 256 does (on the
/// threads) and as one of fewer does (here). Run with `--ignored
/// --nocapture`.
#[test]
#[ignore]
fn known_unchanged_refreshes_cost() {
    const N: usize = 8192;
    const PAGES: usize = 2048;
    for view in [true, false] {
        let region = title(PAGES * PAGE, view);
        // SAFETY: the test's own memory.
        unsafe { std::ptr::write_bytes(region as *mut u8, 1, PAGES * PAGE) };
        let copies: Arc<Vec<(Arc<Shadow>, usize, usize)>> = Arc::new(
            (0..N)
                .map(|i| {
                    let (at, len) = (region + (i % PAGES) * PAGE + (i / PAGES) * 8192, 3000);
                    (Shadow::unbacked(at as u64, memory(len), len as u64, false), at, len)
                })
                .collect(),
        );
        let asked: Vec<(usize, usize)> = copies.iter().map(|r| (r.1, r.1 + r.2)).collect();
        crate::watch::ask_once(&asked);
        for (copy, at, len) in copies.iter() {
            copy.update(*at, *len);
        }
        crate::watch::ask_once_end();
        let (mut serial, mut wide) = (f64::MAX, f64::MAX);
        for _ in 0..20 {
            crate::watch::ask_once(&asked);
            let started = std::time::Instant::now();
            let known = copies.iter().filter(|(copy, at, len)| copy.nothing_new(*at, *len)).count();
            serial = serial.min(started.elapsed().as_secs_f64() * 1e6);
            assert_eq!(known, N, "view {view}");
            let all = copies.clone();
            let started = std::time::Instant::now();
            crate::shadow::wide_each(N, move |i| {
                let (copy, at, len) = &all[i];
                assert!(copy.nothing_new(*at, *len));
            });
            wide = wide.min(started.elapsed().as_secs_f64() * 1e6);
            crate::watch::ask_once_end();
        }
        println!(
            "view {view}: {N} known unchanged: one thread {serial:.0} us ({:.2} us each), on the threads {wide:.0} us",
            serial / N as f64
        );
    }
}

/// A range nothing wrote is known to be as it was, at its ends too, and
/// is so no more once something wrote it.
#[test]
fn unchanged_ranges_are_known() {
    for view in [false, true] {
        let region = title(8 * PAGE, view);
        // (A page read for the first time counts as written.)
        // SAFETY: the test's own memory.
        unsafe { std::ptr::write_bytes(region as *mut u8, 1, 8 * PAGE) };
        let data = memory(8 * PAGE);
        let copy = Shadow::unbacked(region as u64, data, (8 * PAGE) as u64, false);
        // Ends in the middle of pages.
        let (at, len) = (region + 500, 5 * PAGE);
        let look = |expected: bool, what: &str| {
            // The submission's one asking, which takes two ranges. (Again
            // if a submission of another test ended it.)
            let mut known = false;
            for _ in 0..100 {
                crate::watch::ask_once(&[(at, at + len), (region + 7 * PAGE, region + 8 * PAGE)]);
                known = copy.nothing_new(at, len);
                if known || !expected {
                    break;
                }
            }
            assert_eq!(known, expected, "view {view}: {what}");
            let copied = copy.update(at, len);
            crate::watch::ask_once_end();
            copied
        };
        assert_eq!(look(false, "never taken"), len);
        assert_eq!(look(true, "taken"), 0);
        assert_eq!(look(true, "taken"), 0);
        // SAFETY: the test's own memory.
        unsafe { ((region + 600) as *mut u8).write_volatile(1) };
        // (The kernel names the 4 KiB, the guards only the block.)
        assert_eq!(look(false, "written at its end"), if view { PAGE } else { 4096 } - 500);
        assert_eq!(look(true, "taken again"), 0);
        // Outside the range, on its last page.
        // SAFETY: as above.
        unsafe { ((region + 5 * PAGE + 600) as *mut u8).write_volatile(1) };
        assert_eq!(look(false, "written on its last page"), 500);
        // A longer range was never taken whole.
        assert!(!copy.nothing_new(region, 6 * PAGE));
    }
}

/// The checks of a chunk, under one read of the journal, say what one
/// check each says, for every state a range goes through; and the
/// chunk's drop of the known ones keeps the order of the rest.
#[test]
fn chunked_checks_agree_with_single_ones() {
    for view in [false, true] {
        let region = title(8 * PAGE, view);
        // SAFETY: the test's own memory.
        unsafe { std::ptr::write_bytes(region as *mut u8, 1, 8 * PAGE) };
        let data = memory(8 * PAGE);
        let copy = Shadow::unbacked(region as u64, data, (8 * PAGE) as u64, false);
        let (at, len) = (region + 500, 5 * PAGE);
        let spans = vec![
            (copy.clone(), at, at + len),
            (copy.clone(), region, region + 6 * PAGE),
            (copy.clone(), region + 7 * PAGE, region + 8 * PAGE),
            (copy.clone(), region + 100, region + 200),
        ];
        let mut step = |what: &str, take: bool| {
            for _ in 0..100 {
                crate::watch::ask_once(&[(at, at + len), (region + 7 * PAGE, region + 8 * PAGE)]);
                let single: Vec<bool> = spans.iter().map(|(s, a, b)| s.nothing_new(*a, *b - *a)).collect();
                let (dirty, skipped) = crate::shadow::nothing_new_chunk(&spans);
                let chunk: Vec<bool> = (0..spans.len()).map(|i| dirty >> i & 1 == 0).collect();
                // (The submission's asking may end between the two.)
                let agreed = single == chunk && skipped == single.iter().filter(|k| **k).count() as u64;
                let mut kept = spans.clone();
                let dropped = super::retain_changed(&mut kept);
                if agreed {
                    let expected: Vec<usize> = (0..spans.len()).filter(|i| !single[*i]).collect();
                    let got: Vec<usize> = kept.iter().map(|k| spans.iter().position(|s| s.1 == k.1 && s.2 == k.2).unwrap()).collect();
                    assert_eq!(got, expected, "view {view}: {what}: order");
                    assert_eq!(dropped, skipped, "view {view}: {what}");
                    if take {
                        crate::watch::ask_once_end();
                    }
                    return;
                }
                crate::watch::ask_once_end();
            }
            panic!("view {view}: {what}: chunk and single checks never agreed");
        };
        step("never taken", false);
        for (s, a, b) in &spans {
            s.update(*a, *b - *a);
        }
        step("taken", false);
        // SAFETY: the test's own memory.
        unsafe { ((region + 600) as *mut u8).write_volatile(2) };
        step("written", false);
        for (s, a, b) in &spans {
            s.update(*a, *b - *a);
        }
        step("taken again", false);
        // SAFETY: as above.
        unsafe { ((region + 5 * PAGE + 600) as *mut u8).write_volatile(2) };
        step("written on a last page", true);
    }
}

/// Of a copy in the card's memory only the dwords title memory changed go
/// up, and none beside them, not even between two in 64 bytes; a page
/// never taken goes up whole.
#[test]
fn only_what_differs_goes_up() {
    let region = title(4 * PAGE, true);
    let data = memory(4 * PAGE);
    let copy = Shadow::unbacked(region as u64, data, (4 * PAGE) as u64, true);
    copy.update(region, 4 * PAGE);
    assert_eq!(copy.take_dirty(), [(0, 4 * PAGE)], "all of it, though zeros are no change");
    // What the relay does: shader writes into title memory, and into the
    // CPU's side.
    crate::watch::landing(region + PAGE + 640, 64);
    // SAFETY: the test's own memory.
    unsafe {
        std::ptr::write_bytes((region + PAGE + 640) as *mut u8, 7, 64);
        std::ptr::write_bytes(data.add(PAGE + 640), 7, 64);
    }
    copy.update(region, 4 * PAGE);
    let again = copy.take_dirty();
    // SAFETY: as above.
    unsafe {
        ((region + 2 * PAGE + 129) as *mut u8).write_volatile(9);
        ((region + 2 * PAGE + 136) as *mut u32).write_volatile(9);
        ((region + 2 * PAGE + 140) as *mut u32).write_volatile(9);
        // The value that was there.
        ((region + 2 * PAGE + 132) as *mut u32).write_volatile(0);
    }
    copy.update(region, 4 * PAGE);
    let written = copy.take_dirty();
    if std::env::var_os("VICTORY_SEND_CHANGED").is_some_and(|v| v != "0") {
        assert_eq!(again, []);
        assert_eq!(written, [(2 * PAGE + 128, 2 * PAGE + 132), (2 * PAGE + 136, 2 * PAGE + 144)]);
    } else {
        assert_eq!(again, [(PAGE, 2 * PAGE)]);
        assert_eq!(written, [(2 * PAGE, 3 * PAGE)]);
    }
    // SAFETY: as above.
    assert_eq!(unsafe { data.add(2 * PAGE + 129).read() }, 9);
}

/// The refreshes of a frame as run record-1 had them: 30 submissions, the
/// first with a copy for each of 4,400 ranges, the others with 60 and a
/// big copy that 55 landed pieces and 9 title writes opened, while a
/// thread lands what shaders wrote. Run with `--ignored --nocapture`,
/// and with `VICTORY_LIGHT_REFRESH=0` for the way it was.
#[test]
#[ignore]
fn frame_of_refreshes() {
    let mut random = Random(0x9876_5432_1234_5671);
    const EACH: usize = 224 << 10;
    const BIG: usize = 174 << 20;
    let watched = title(3000 * EACH, false);
    // `VICTORY_BENCH_HOLES=0`: views without holes.
    let holes = std::env::var_os("VICTORY_BENCH_HOLES").is_none_or(|v| v != "0");
    let views = if holes { with_holes(1400 * EACH / PAGE) } else { title(1400 * EACH, true) };
    let there = |at: usize| !holes || (at - views) / PAGE % 4 != 3;
    let big = title(BIG, true);
    // SAFETY: the test's own memory.
    unsafe {
        std::ptr::write_bytes(watched as *mut u8, 1, 3000 * EACH);
        for at in (views..views + 1400 * EACH).step_by(PAGE).filter(|&at| there(at)) {
            std::ptr::write_bytes(at as *mut u8, 1, PAGE);
        }
        std::ptr::write_bytes(big as *mut u8, 1, BIG);
    }
    let mut small = Vec::new();
    for i in 0..4400 {
        let (start, at) = if i < 3000 { (watched, i * EACH) } else { (views, (i - 3000) * EACH) };
        let data = memory(EACH);
        // The range views read, not all of the copy.
        small.push((Shadow::unbacked((start + at) as u64, data, EACH as u64, false), start + at + 4000, EACH - 9000));
    }
    let heap = (Shadow::unbacked(big as u64, memory(BIG), BIG as u64, true), big, BIG);
    // The same memory, as another copy: what is landed is landed through
    // it, and the refreshes are of the first.
    let lands = Shadow::unbacked(big as u64, memory(BIG), BIG as u64, true);
    let (mut best, mut asking) = ([f64::MAX; 2], [0f64; 2]);
    let (mut sum, mut landing) = (0.0, 0.0);
    const FRAMES: usize = 12;
    for frame in 0..FRAMES {
        let mut took = [0f64; 2];
        for i in 0..30 {
            // The title's writes, and the relay's beside the submission.
            for _ in 0..9 {
                let at = views + random.below(1400 * EACH / 8) * 8;
                if there(at) {
                    // SAFETY: the test's own memory.
                    unsafe { (at as *mut u64).write_volatile(frame as u64) };
                }
            }
            for _ in 0..60 {
                let at = watched + random.below(3000 * EACH / 8) * 8;
                // SAFETY: the test's own memory.
                unsafe { (at as *mut u64).write_volatile(frame as u64) };
            }
            let first = random.below(BIG / PAGE - 60);
            let lands = lands.clone();
            let land = std::thread::spawn(move || {
                let now = vec![frame as u8 ^ i as u8 ^ 0x55; PAGE];
                let started = std::time::Instant::now();
                for pieces in (first..first + 55).collect::<Vec<_>>().chunks(4) {
                    let pieces: Vec<_> =
                        pieces.iter().map(|p| (p * PAGE + 8, (p + 1) * PAGE - 8, now.as_ptr() as usize)).collect();
                    let mut notes = crate::land::Notes::default();
                    // SAFETY: the bytes of `now`; nothing else lands here.
                    unsafe { lands.land_card(&pieces, 0, &mut notes) };
                    notes.flush();
                }
                started.elapsed().as_secs_f64() * 1e3
            });
            let ranges: Vec<(Arc<Shadow>, usize, usize)> = if i == 0 {
                small.iter().cloned().chain([heap.clone()]).collect()
            } else {
                (0..60).map(|_| small[random.below(4400)].clone()).chain([heap.clone()]).collect()
            };
            let started = std::time::Instant::now();
            submission(&ranges, 3);
            took[usize::from(i != 0)] += started.elapsed().as_secs_f64() * 1e3;
            let put = land.join().unwrap();
            if frame >= 2 {
                landing += put;
            }
            heap.0.take_dirty();
        }
        if frame >= 2 {
            sum += took[0] + took[1];
            for k in 0..2 {
                best[k] = best[k].min(took[k]);
                asking[k] += took[k];
            }
        }
    }
    println!(
        "VICTORY_LIGHT_REFRESH {}: a frame's refreshes {:.2} ms in the mean; the submission of all copies {:.2} (best {:.2}), the 29 \
         others {:.2} (best {:.2}); the landing thread's puts {:.2}",
        crate::watch::light(),
        sum / (FRAMES - 2) as f64,
        asking[0] / (FRAMES - 2) as f64,
        best[0],
        asking[1] / (FRAMES - 2) as f64,
        best[1],
        landing / (FRAMES - 2) as f64,
    );
    #[cfg(feature = "diagnostics")]
    println!("per frame, as `crate::watch::asks`: {:?}", crate::watch::asks().map(|n| n / FRAMES as u64));
}
