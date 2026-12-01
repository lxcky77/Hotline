//! Which title memory the title wrote since a host copy took it (decision
//! 0007, "Copies of title memory"). The runtime reserves title GPU memory
//! with write watching (`victory-hle` xmem), so the kernel keeps a dirty bit
//! per 4 KiB page; asking for a range's written pages also clears them. Host
//! copies of the same memory can overlap (nested buffers, textures in
//! buffers), so what one asks is kept here for the others: a journal of
//! each page's last write, numbered by the asking.
//!
//! Physical-page views (xmem's sections) cannot be write-watched. There a
//! copy leaves each 64 KiB block it took read-only, and our vectored handler
//! takes the first write to it: it notes the block as written and gives the
//! write access back. The runtime tells us when it maps or unmaps views
//! ([`title_memory_remapped`]), which resets their protection. Blocks found
//! wholly uncommitted are skipped while they remain so; one query can
//! confirm a whole region, including ordinary reservations between views.
//!
//! The title shows one physical page at several addresses, and writes it
//! through one while the card reads it at another. So a block is clean, and
//! known by its bit, only while every view of its page is read-only
//! ([`cover`]): a write through any of them faults, opens them all and takes
//! clean and bit from all of them ([`open`]). A view mapped anew of a page
//! that is guarded elsewhere has the others looked at again
//! ([`views_mapped`]). What we write ourselves is told at one address and
//! counts at all ([`writing`], [`landed_beside`], [`wrote`]). Not so for a
//! page shown in more than [`MANY_VIEWS`] places (what the title shows where
//! it has nothing). `VICTORY_VIEW_GUARD=0`: each address for itself, as
//! before.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::{Bound, RangeBounds};
use std::sync::{Condvar, Mutex, RwLock};

/// The unit tracked and copied: 64 KiB, the console's page (the kernel's
/// 4 KiB pages fold into it). Finer units made the checks of the world's
/// big buffers cost more than the copies they saved.
pub(crate) const PAGE: usize = 64 << 10;
/// The kernel's page, the unit of its answers.
const KERNEL_PAGE: usize = 4096;

/// The parts of a page.
const PARTS: usize = PAGE / KERNEL_PAGE;
/// All of them.
const WHOLE: u16 = u16::MAX;

/// Whether the parts of a page that the kernel names are kept, and a refresh
/// copies those (`VICTORY_PAGE_PARTS=0`: the 64 KiB page, as before).
///
/// The kernel says which 4 KiB pages were written, and a copy took the 64 KiB
/// around each: 29 MB a frame written so were most of 114 MB copied, and as
/// much sent up and hashed again on the card (session play-1125-0203, run
/// cpu-2). What is checked is as before, a page.
fn parts_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_PAGE_PARTS").is_none_or(|v| v != "0"))
}

impl Journal {
    /// Page `page` was found written by asking `now`: the parts in `parts`
    /// (a bit each). The asking that found it written before (0: none).
    fn note(&mut self, page: usize, parts: u16, now: u64) -> u64 {
        let before = self.written.insert(page, now).unwrap_or(0);
        if parts == WHOLE || !parts_on() {
            self.parts.remove(&page);
            return before;
        }
        let all = self.parts.entry(page).or_insert([before; PARTS]);
        for (k, at) in all.iter_mut().enumerate() {
            if parts >> k & 1 != 0 {
                *at = now;
            }
        }
        before
    }

    /// [`Journal::note`], or into [`EPOCHS`] where the notes are kept there
    /// (the journal is held for writing, and the caller counted in on the
    /// page's leaf: [`epochs_noting`]).
    fn note_any(&mut self, page: usize, parts: u16, now: u64) -> u64 {
        if on_locked(self) {
            return EPOCHS.note(page, epochs_parts(parts), now);
        }
        self.note(page, parts, now)
    }

    /// The parts of `page` written by an asking after `taken`.
    fn parts_since(&self, page: usize, taken: u64) -> u16 {
        match self.parts.get(&page) {
            Some(all) => all.iter().enumerate().filter(|(_, at)| **at > taken).fold(0, |m, (k, _)| m | 1 << k),
            None => WHOLE,
        }
    }
}

/// Of the pages of a copy that were written after it took them (page number,
/// the asking it took the page at): the parts to take again, a bit for each
/// 4 KiB, in the same order.
pub(crate) fn parts_written(pages: &[(usize, u64)]) -> Vec<u16> {
    card_drain_faults();
    if epochs_on() {
        return pages.iter().map(|&(page, taken)| EPOCHS.parts_since(page, taken)).collect();
    }
    let j = journal();
    if on_locked(&j) {
        drop(j);
        return pages.iter().map(|&(page, taken)| EPOCHS.parts_since(page, taken)).collect();
    }
    pages.iter().map(|&(page, taken)| j.parts_since(page, taken)).collect()
}

/// Numbers the askings; 0 is "never". Counted up with the journal held
/// (shared will do: what notes an answer holds it alone), or, with
/// `written_epochs`, by a writer counted in on the leaves it notes into
/// ([`EPOCHS`]).
static ASKED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn next_asking() -> u64 {
    // Sequentially consistent (the same instruction as before on x86): with
    // `written_epochs` what a writer did before its number is seen by a
    // reader that took a higher one.
    ASKED.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1
}

/// The journal's page notes with the live switch `written_epochs`
/// (`crate::epochs`, after trustno1-coder/VIctory-NVIDIA #3756): read and
/// noted without the journal's lock. Its `ahead`, `ahead_asked` and `kept`
/// stay under the lock.
static EPOCHS: crate::epochs::Table = crate::epochs::Table::new();

/// Even: the notes are in the journal's map (as before); odd: in [`EPOCHS`].
/// Changed only with the journal held for writing ([`epochs_follow`]), so
/// stable for whoever holds the journal.
static EPOCHS_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Whether the launch value of `written_epochs` was taken up.
static EPOCHS_STARTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The launch value of `written_epochs` is taken up at the first use of the
/// journal (by whoever finds it free: no wait, so callable with nothing of
/// the journal held by this thread or not).
fn epochs_start() {
    use std::sync::atomic::Ordering::{Acquire, Release};
    if EPOCHS_STARTED.load(Acquire) {
        return;
    }
    if let Ok(mut j) = JOURNAL.try_write()
        && !EPOCHS_STARTED.load(Acquire)
    {
        epochs_follow(&mut j);
        EPOCHS_STARTED.store(true, Release);
    }
}

/// Whether the notes are in [`EPOCHS`] now (for a reader or writer that
/// holds nothing of the journal: it may change just after).
fn epochs_on() -> bool {
    epochs_start();
    EPOCHS_GEN.load(std::sync::atomic::Ordering::SeqCst) & 1 == 1
}

/// [`epochs_on`] for one that holds the journal (shared or alone): stable.
fn on_locked(_held: &Journal) -> bool {
    EPOCHS_GEN.load(std::sync::atomic::Ordering::Relaxed) & 1 == 1
}

/// What a note's parts are kept as: all of them unless the parts are
/// ([`parts_on`]), as [`Journal::note`] does.
fn epochs_parts(parts: u16) -> u16 {
    if parts_on() { parts } else { WHOLE }
}

/// For one that holds the journal alone and is about to take a number and
/// note `pages`: with the notes in [`EPOCHS`], counts it in on their leaves.
fn epochs_noting(held: &Journal, pages: impl Iterator<Item = usize>) -> Option<crate::epochs::Noting<'static>> {
    on_locked(held).then(|| EPOCHS.noting(pages))
}

/// For one that holds nothing of the journal and is about to take a number
/// and note `pages`: with the notes in [`EPOCHS`], counts it in on their
/// leaves and makes sure they stay there; `None`: the journal's lock is
/// needed.
fn epochs_noting_free(pages: impl Iterator<Item = usize>) -> Option<crate::epochs::Noting<'static>> {
    use std::sync::atomic::Ordering::SeqCst;
    if !epochs_on() {
        return None;
    }
    let at = EPOCHS_GEN.load(SeqCst);
    if at & 1 == 0 {
        return None;
    }
    let noting = EPOCHS.noting(pages);
    // A change of mode says so before it waits for writers counted in: seen
    // here, or this one is waited for.
    (EPOCHS_GEN.load(SeqCst) == at).then_some(noting)
}

/// Since the last frame line, with `written_epochs`: answers and notes made
/// without the journal's lock, leaves waited for (notes under way), the
/// nanoseconds of it, quick answers given up on for a note under way,
/// changes of where the notes are kept.
#[cfg(feature = "diagnostics")]
static EPOCH_STATS: [std::sync::atomic::AtomicU64; 6] = [const { std::sync::atomic::AtomicU64::new(0) }; 6];

#[cfg_attr(not(feature = "diagnostics"), allow(unused_variables))]
fn epoch_stat(what: usize, n: u64) {
    #[cfg(feature = "diagnostics")]
    if n != 0 {
        EPOCH_STATS[what].fetch_add(n, std::sync::atomic::Ordering::Relaxed);
    }
}

fn epoch_waits(waits: crate::epochs::Waits) {
    epoch_stat(2, waits.waited);
    epoch_stat(3, waits.ns);
    epoch_stat(4, waits.gave_up);
    for (i, n) in [waits.waited, waits.ns, waits.gave_up].into_iter().enumerate() {
        if n != 0 {
            EPOCH_WAITS[i].fetch_add(n, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

/// Since the last frame line, with `written_epochs`, in every build (the
/// host's frame lines, [`epochs_line`]): leaves waited for (notes under
/// way), the nanoseconds of it, quick answers given up on for a note under
/// way, changes of where the notes are kept. Counted only where a read
/// waited or gave up, and at a change: nothing on the way of an answer or a
/// note that met none (those are [`EPOCH_STATS`]', with diagnostics).
static EPOCH_WAITS: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// For the host's frame lines, in every build: what readers waited for
/// notes under way with `written_epochs` ([`EPOCH_WAITS`], taken). `None`
/// with the notes in the map and nothing counted (the switch at 0).
pub(crate) fn epochs_line(frames: f64) -> Option<String> {
    use std::sync::atomic::Ordering::Relaxed;
    let on = EPOCHS_GEN.load(Relaxed) & 1 == 1;
    let now: [u64; 4] = std::array::from_fn(|i| EPOCH_WAITS[i].swap(0, Relaxed));
    (on || now.iter().any(|&n| n != 0)).then(|| epochs_part(on, now, frames))
}

fn epochs_part(on: bool, [waited, ns, gave_up, changes]: [u64; 4], frames: f64) -> String {
    let per = |n: u64| n as f64 / frames.max(1.0);
    format!(
        "written_epochs {}, per frame, all threads: {:.1} waits for notes under way {:.3} ms, {:.1} quick answers given up; {changes} changes of where the notes are kept",
        u8::from(on),
        per(waited),
        per(ns) / 1e6,
        per(gave_up),
    )
}

/// The pages of `[first, last)` noted written and their last notes, from
/// [`EPOCHS`], with every note under a number taken before this was called.
fn epochs_list(first: usize, last: usize) -> Vec<(usize, u64)> {
    let mut waits = crate::epochs::Waits::default();
    let list = EPOCHS.list(first, last, &mut waits);
    epoch_waits(waits);
    list
}

/// [`taken_holds`] from [`EPOCHS`]: `false` (ask) where a note is under way.
fn epochs_holds(first: usize, last: usize, taken: &[u64], ranged: u64) -> bool {
    if !(ranged != 0 || taken.iter().all(|&at| at != 0)) {
        return false;
    }
    let mut waits = crate::epochs::Waits::default();
    let held = EPOCHS.scan(first, last, crate::epochs::Under::GiveUp, &mut waits, |page, write| write <= taken[page - first].max(ranged));
    epoch_waits(waits);
    held == Some(true)
}

/// With the journal held for writing: the notes go where the live switch
/// `written_epochs` says, and move there if they were in the other place.
/// (A writer in the table counted in before the change says so is waited
/// for; one after sees it. A reader that took a number before it reads
/// what it would have; one after takes the lock.)
fn epochs_follow(j: &mut Journal) {
    use std::sync::atomic::Ordering::{Relaxed, SeqCst};
    let on = EPOCHS_GEN.load(Relaxed) & 1 == 1;
    if crate::perf::written_epochs() == on {
        return;
    }
    let began = std::time::Instant::now();
    let mut pages = 0usize;
    if on {
        // To the map: said first, then the writers under way are waited for.
        EPOCHS_GEN.fetch_add(1, SeqCst);
        EPOCHS.settle_all();
        j.written.clear();
        j.parts.clear();
        EPOCHS.for_each_noted(|page, last, whole, parts| {
            pages += 1;
            j.written.insert(page, last);
            // A part's number is the larger of its own and the page's
            // whole-page number; all of them the last note: held whole.
            if let Some(parts) = parts.map(|parts| parts.map(|at| at.max(whole)))
                && parts.iter().any(|&at| at != last)
            {
                j.parts.insert(page, parts);
            }
        });
    } else {
        // To the table (nobody notes there now: the journal is held, and
        // the writers of the last time in it were waited for then).
        for (&page, &last) in &j.written {
            pages += 1;
            EPOCHS.put(page, last, j.parts.get(&page));
        }
        EPOCHS_GEN.fetch_add(1, SeqCst);
    }
    epoch_stat(5, 1);
    EPOCH_WAITS[3].fetch_add(1, Relaxed);
    tracing::info!(
        target: "victory_gpu::watch",
        "written_epochs {}: the write journal's notes of {pages} pages are now in {} ({} ms)",
        u8::from(!on),
        if on { "the map behind its lock" } else { "the table, read and noted without the lock" },
        began.elapsed().as_millis()
    );
}

/// A fresh asking's number and what the journal holds of `[first, last)`
/// (every note under a lower number), with nothing asked: [`writes`] for
/// memory whose writes are all noted.
fn journal_now(first: usize, last: usize) -> (u64, Vec<(usize, u64)>) {
    use std::sync::atomic::Ordering::SeqCst;
    let at = EPOCHS_GEN.load(SeqCst);
    if at & 1 == 1 {
        let now = next_asking();
        // Still in the table: a note in the map alone came after a change
        // that this would see, and has a higher number.
        if EPOCHS_GEN.load(SeqCst) == at {
            epoch_stat(0, 1);
            return (now, epochs_list(first, last));
        }
    }
    let j = journal();
    let now = next_asking();
    if on_locked(&j) {
        drop(j);
        return (now, epochs_list(first, last));
    }
    (now, j.written.range(first..last).map(|(&p, &w)| (p, w)).collect())
}

/// [`writes`] from a submission's asking that stands, if it holds `[first,
/// last)` (and the caller takes that: `standing`): its number and the pages.
fn answer_ahead(standing: bool, first: usize, last: usize) -> Option<(u64, Vec<(usize, u64)>)> {
    let j = journal();
    if !(standing && covers(&j.ahead, first, last)) {
        return None;
    }
    if on_locked(&j) {
        let at = j.ahead_asked;
        drop(j);
        epoch_stat(0, 1);
        return Some((at, epochs_list(first, last)));
    }
    Some((j.ahead_asked, j.written.range(first..last).map(|(&p, &w)| (p, w)).collect()))
}

/// Notes `pages` (page, parts) found written by a fresh asking, and gives its
/// number and what the journal then holds of `[first, last)`.
fn note_found(pages: &[(usize, u16)], first: usize, last: usize) -> (u64, Vec<(usize, u64)>) {
    if let Some(noting) = epochs_noting_free(pages.iter().map(|p| p.0)) {
        let now = next_asking();
        for &(page, parts) in pages {
            EPOCHS.note(page, epochs_parts(parts), now);
        }
        drop(noting);
        epoch_stat(1, 1);
        return (now, epochs_list(first, last));
    }
    let mut j = journal_mut();
    if on_locked(&j) {
        let noting = EPOCHS.noting(pages.iter().map(|p| p.0));
        let now = next_asking();
        for &(page, parts) in pages {
            EPOCHS.note(page, epochs_parts(parts), now);
        }
        drop(noting);
        drop(j);
        return (now, epochs_list(first, last));
    }
    let now = next_asking();
    for &(page, parts) in pages {
        j.note(page, parts, now);
    }
    (now, j.written.range(first..last).map(|(&p, &w)| (p, w)).collect())
}

/// The last note of `page` where the journal keeps it now (tests).
#[cfg(test)]
fn noted_at(page: usize) -> Option<u64> {
    let j = journal();
    if on_locked(&j) {
        return Some(EPOCHS.last(page)).filter(|&at| at != 0);
    }
    j.written.get(&page).copied()
}

/// Page ranges `(first, last)` of memory of ours that only its owner writes,
/// and whose owner tells every write ([`owner_wrote`]): the kernel is not
/// asked about them, the journal alone answers.
///
/// The arenas of title memory by address (`crate::memory`) are such memory:
/// 64 MiB each, 18-21 of them with the title's ray tracing on, and every
/// list that reaches them refreshes all of them whole. Asked of the kernel
/// that was 5-9 GB of page tables walked a frame, 6.5-11 ms of the
/// submitting thread (i7-13700K, the office and the boat of the opening;
/// the time follows the megabytes, not the number of askings), to find the
/// few pages `crate::memory` itself had just written.
static OWNED: RwLock<Vec<(usize, usize)>> = RwLock::new(Vec::new());

/// Whether memory of ours is taken out of the kernel's askings when its
/// owner tells its writes (`VICTORY_MEMORY_OWNED=0`: asked of the kernel, as
/// before).
fn owned_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_MEMORY_OWNED").is_none_or(|v| v != "0"))
}

/// `[start, start + len)` (whole pages) is written by its owner alone from
/// here on, and every write of it is told with [`owner_wrote`], after the
/// bytes are in. Whether it was taken: if not, the kernel goes on answering.
pub(crate) fn own(start: usize, len: usize) -> bool {
    if !owned_on() || len == 0 || !start.is_multiple_of(PAGE) || !len.is_multiple_of(PAGE) {
        return false;
    }
    {
        let mut owned = OWNED.write().unwrap_or_else(|e| e.into_inner());
        owned.push((start / PAGE, (start + len) / PAGE));
    }
    card_memory_invalidated(start, len);
    true
}

/// [`own`] undone: the memory is given back.
pub(crate) fn disown(start: usize) {
    let mut owned = OWNED.write().unwrap_or_else(|e| e.into_inner());
    owned.retain(|r| r.0 != start / PAGE);
}

/// Whether the pages `[first, last)` lie in one range that is [`own`]ed.
fn owned(first: usize, last: usize) -> bool {
    let owned = OWNED.read().unwrap_or_else(|e| e.into_inner());
    owned.iter().any(|&(a, b)| a <= first && last <= b)
}

/// The owner of memory wrote `[at, at + len)` of it: noted as a write found
/// by an asking of its own, so the refreshes that follow copy it. For memory
/// that is not [`own`]ed this is [`wrote`].
///
/// Called after the bytes are in. A copy that began before them took its
/// asking's number before this one was counted, so it finds the pages
/// written since and takes them again; one that began after has the bytes.
pub(crate) fn owner_wrote(at: usize, len: usize) {
    if len == 0 {
        return;
    }
    let (first, last) = (at / PAGE, (at + len).div_ceil(PAGE));
    if !owned(first, last) {
        return wrote(at, len);
    }
    epochs_start();
    let mut j = journal_mut();
    let _noting = epochs_noting(&j, first..last);
    let now = next_asking();
    // As in `wrote`: what is copied from now on is copied after this write.
    if j.kept {
        j.ahead_asked = now;
    }
    for page in first..last {
        let (from, to) = (at.max(page * PAGE) - page * PAGE, (at + len).min((page + 1) * PAGE) - page * PAGE);
        let (a, b) = (from / KERNEL_PAGE, to.div_ceil(KERNEL_PAGE));
        let parts = if b - a >= PARTS { WHOLE } else { (((1u32 << (b - a)) - 1) << a) as u16 };
        j.note_any(page, parts, now);
    }
}

/// A title-memory range whose changed pages another subsystem needs to read.
pub(crate) struct Tracked {
    start: usize,
    end: usize,
    seen: Mutex<BTreeMap<usize, u64>>,
}

/// Tracks a runtime GPU-memory range, including physical-page views when
/// `views` is true. Other process memory is not tracked.
pub(crate) fn track(start: usize, len: usize, views: bool) -> Option<Tracked> {
    let end = start.checked_add(len)?;
    if len == 0 || writes(start, end, views).is_none() {
        return None;
    }
    Some(Tracked {
        start,
        end,
        seen: Mutex::default(),
    })
}

struct Journal {
    /// Page number → the asking that last found it written.
    written: BTreeMap<usize, u64>,
    /// The same for each of a page's sixteen parts ([`KERNEL_PAGE`]), where
    /// the parts are known ([`parts_on`]); a page that is not here was
    /// written whole, as far as anyone knows.
    parts: std::collections::HashMap<usize, [u64; PARTS], std::hash::BuildHasherDefault<PageHash>>,
    /// Page ranges asked ahead for a submission's refreshes ([`ask_ahead`])
    /// and the asking that did: `writes` answers for a range inside one
    /// from the journal, without another kernel call.
    ahead: Vec<(usize, usize)>,
    ahead_asked: u64,
    /// The ahead asking stands for a whole submission ([`ask_once`]): no
    /// other ahead asking is made, and `ahead` stays, until
    /// [`ask_once_end`].
    kept: bool,
}

/// Read by many threads at once (a submission's refreshes run on several),
/// written only to note an answer: the kernel is asked, and view memory
/// guarded, with the range held in [`ASKING`] and not under this lock. Under
/// one lock for all of it those threads ran one at a time: 22 of 96 looks at
/// the submitting thread, and one in six of those at the six threads beside
/// it, found it waiting for that lock (run pooloff1).
static JOURNAL: RwLock<Journal> = RwLock::new(Journal {
    written: BTreeMap::new(),
    parts: std::collections::HashMap::with_hasher(std::hash::BuildHasherDefault::new()),
    ahead: Vec::new(),
    ahead_asked: 0,
    kept: false,
});

fn journal() -> std::sync::RwLockReadGuard<'static, Journal> {
    if let Ok(j) = JOURNAL.try_read() {
        return j;
    }
    waited(1, || JOURNAL.read().unwrap_or_else(|e| e.into_inner()))
}

fn journal_mut() -> std::sync::RwLockWriteGuard<'static, Journal> {
    if let Ok(j) = JOURNAL.try_write() {
        return j;
    }
    waited(2, || JOURNAL.write().unwrap_or_else(|e| e.into_inner()))
}

/// Since the last line: waits and nanoseconds of waiting, of all threads, for
/// the ranges held ([`ASKING`]), the journal to read it, the journal to note
/// in it, and the guards (faults of the title's among them).
#[cfg(feature = "diagnostics")]
static WAITS: [[std::sync::atomic::AtomicU64; 2]; 4] = [const { [const { std::sync::atomic::AtomicU64::new(0) }; 2] }; 4];

#[cfg(feature = "diagnostics")]
fn waited<T>(what: usize, f: impl FnOnce() -> T) -> T {
    use std::sync::atomic::Ordering::Relaxed;
    let began = std::time::Instant::now();
    let got = f();
    WAITS[what][0].fetch_add(1, Relaxed);
    WAITS[what][1].fetch_add(began.elapsed().as_nanos() as u64, Relaxed);
    got
}

#[cfg(not(feature = "diagnostics"))]
fn waited<T>(_: usize, f: impl FnOnce() -> T) -> T {
    f()
}

/// [`WAITS`], taken, for the log: per frame.
#[cfg(feature = "diagnostics")]
pub(crate) fn lock_waits(frames: f64) -> String {
    let of = |what: usize| {
        let [n, ns] = [0, 1].map(|i| WAITS[what][i].swap(0, std::sync::atomic::Ordering::Relaxed));
        format!("{:.0} {:.2} ms", n as f64 / frames, ns as f64 / 1e6 / frames)
    };
    let [answers, notes, waited, ns, gave_up, changes] = std::array::from_fn(|i| EPOCH_STATS[i].swap(0, std::sync::atomic::Ordering::Relaxed));
    let per = |n: u64| n as f64 / frames;
    format!(
        "ranges held {}, journal read {}, journal noted in {}, guards {}; written_epochs {}: {:.0} answers and {:.0} notes without the journal's lock, {:.0} waits for notes under way {:.2} ms, {:.0} quick answers given up, {changes} changes",
        of(0),
        of(1),
        of(2),
        of(3),
        u8::from(EPOCHS_GEN.load(std::sync::atomic::Ordering::Relaxed) & 1 == 1),
        per(answers),
        per(notes),
        per(waited),
        per(ns) / 1e6,
        per(gave_up),
    )
}

/// The page ranges some thread is asking about: asking forgets what it
/// answers, so until the answer is in the journal no other thread may ask
/// about any of the same pages (it would be told they were not written).
/// Taken before the journal's lock, never under it.
static ASKING: (Mutex<Vec<(usize, usize)>>, Condvar) = (Mutex::new(Vec::new()), Condvar::new());

/// Pages `[first, last)` held in [`ASKING`] until dropped.
struct Asking(usize, usize);

impl Asking {
    fn hold(first: usize, last: usize) -> Asking {
        let mut held = ASKING.0.lock().unwrap_or_else(|e| e.into_inner());
        if held.iter().any(|&(a, b)| a < last && first < b) {
            held = waited(0, || {
                let mut held = held;
                while held.iter().any(|&(a, b)| a < last && first < b) {
                    held = ASKING.1.wait(held).unwrap_or_else(|e| e.into_inner());
                }
                held
            });
        }
        held.push((first, last));
        Asking(first, last)
    }

    /// Only `spans` (trustno1 #207's fine-grained hold, `VICTORY_ASK_FINE=1`);
    /// everything, as before, with the switch off. All spans are taken at
    /// once, so two holders cannot wait on each other.
    fn hold_spans(spans: &[(usize, usize)]) -> AskingMany {
        let spans = if ask_fine() { disjoint(spans.to_vec()) } else { vec![(0, usize::MAX)] };
        let clash = |held: &Vec<(usize, usize)>| {
            spans.iter().any(|&(f, l)| held.iter().any(|&(a, b)| a < l && f < b))
        };
        let mut held = ASKING.0.lock().unwrap_or_else(|e| e.into_inner());
        if clash(&held) {
            held = waited(0, || {
                let mut held = held;
                while clash(&held) {
                    held = ASKING.1.wait(held).unwrap_or_else(|e| e.into_inner());
                }
                held
            });
        }
        held.extend(spans.iter().copied());
        AskingMany(spans)
    }
}

victory_core::launch_var!("VICTORY_ASK_FINE", "0", "ask_ahead and ask_rest hold only the pages they ask about (1; or VICTORY_CPU_CARD=1)");

/// Whether [`ask_ahead`] and `ask_rest` hold only the pages they ask about
/// ([`Asking::hold_spans`]) instead of everything (`VICTORY_ASK_FINE=1`).
fn ask_fine() -> bool {
    crate::opted!("VICTORY_ASK_FINE")
}

/// Spans held in [`ASKING`] until dropped (`(0, MAX)` for everything).
struct AskingMany(Vec<(usize, usize)>);

impl Drop for AskingMany {
    fn drop(&mut self) {
        let mut held = ASKING.0.lock().unwrap_or_else(|e| e.into_inner());
        for r in &self.0 {
            if let Some(i) = held.iter().position(|h| h == r) {
                held.swap_remove(i);
            }
        }
        drop(held);
        ASKING.1.notify_all();
    }
}

impl Drop for Asking {
    fn drop(&mut self) {
        let mut held = ASKING.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(i) = held.iter().position(|&r| r == (self.0, self.1)) {
            held.swap_remove(i);
        }
        drop(held);
        ASKING.1.notify_all();
    }
}

thread_local! {
    /// Room for the kernel's answer.
    static FOUND: std::cell::RefCell<Vec<usize>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// The pages of `[first, last)` the kernel says were written since it was
/// last asked, in order, each once, with their written parts; `None` if the range is not write-watched
/// memory of one reservation. The caller holds the range ([`Asking`]).
fn kernel_written(first: usize, last: usize) -> Option<Vec<(usize, u16)>> {
    use windows_sys::Win32::System::Memory::GetWriteWatch;
    const WRITE_WATCH_FLAG_RESET: u32 = 1;
    FOUND.with(|found| {
        let mut found = found.borrow_mut();
        let mut count = (last - first) * PAGE / KERNEL_PAGE;
        if found.len() < count {
            found.resize(count, 0);
        }
        let mut granularity = 0;
        let census = census_on();
        #[cfg(feature = "diagnostics")]
        let started = std::time::Instant::now();
        #[cfg(not(feature = "diagnostics"))]
        let started = census.then(std::time::Instant::now);
        // `prep_split`: the kernel's call, timed.
        let asking = crate::prepsplit::any(crate::prepsplit::any::KERNEL_ASKS);
        // SAFETY: the answer buffer holds `count` entries.
        let failed = unsafe {
            GetWriteWatch(
                WRITE_WATCH_FLAG_RESET,
                (first * PAGE) as *const _,
                (last - first) * PAGE,
                found.as_mut_ptr().cast(),
                &mut count,
                &mut granularity,
            )
        } != 0;
        drop(asking);
        #[cfg(feature = "diagnostics")]
        let elapsed_ns = started.elapsed().as_nanos() as u64;
        #[cfg(not(feature = "diagnostics"))]
        let elapsed_ns = started.map_or(0, |s| s.elapsed().as_nanos() as u64);
        #[cfg(feature = "diagnostics")]
        {
            tally(11, elapsed_ns);
            if failed {
                tally(10, 1);
                tally(13, elapsed_ns);
            }
        }
        if failed {
            if census {
                census_record_refused(elapsed_ns);
            }
            return None;
        }
        #[cfg(feature = "diagnostics")]
        {
            tally(12, count as u64);
            use crate::copystat::{C, add};
            add(C::Watches, 1);
            add(C::WatchUs, started.elapsed().as_micros() as u64);
            slow(started.elapsed().as_micros() as u64);
            tally(0, 1);
            tally(1, ((last - first) * (PAGE >> 10)) as u64);
        }
        let mut pages: Vec<(usize, u16)> = Vec::new();
        for &at in &found[..count] {
            let (page, part) = (at / PAGE, 1u16 << (at % PAGE / KERNEL_PAGE));
            match pages.last_mut() {
                Some((last, parts)) if *last == page => *parts |= part,
                _ => pages.push((page, part)),
            }
        }
        if census {
            census_record_ask(current_ask_kind(), first, last, count, elapsed_ns, &pages);
        }
        if skip_card_on() {
            SKIP_CARD
                .kernel_asked_bytes
                .fetch_add((last.saturating_sub(first) as u64).saturating_mul(PAGE as u64), std::sync::atomic::Ordering::Relaxed);
        }
        crate::wtaudit::watch_written(&pages);
        Some(pages)
    })
}

/// Ranges of one submission closer than this are asked about together:
/// walking the pages between them costs less than another kernel call (a
/// call that resets written pages costs 30-70 microseconds whatever the
/// range).
const AHEAD_GAP: usize = (8 << 20) / PAGE;
/// The most one asking covers (its answer needs 8 bytes per 4 KiB page).
const AHEAD_MAX: usize = (1 << 30) / PAGE;

/// Whether a submission's ranges are asked about each by itself, or with
/// those that touch it, instead of with every range less than 8 MiB away
/// (`VICTORY_ASK_TIGHT=1`, or `VICTORY_CPU_CARD=1`; off by default).
///
/// An asking costs by the memory it walks, not by the calls: over 1,065
/// one-second lines of runs P3-AB1, UC2 and TB1, 2.5 microseconds per MB
/// asked (R2 0.96), next to nothing per call or per page found written. A
/// submission asked 1.5 GB a frame, gaps between copies among it; and
/// asked across two reservations, an asking is refused and made again by
/// halves (360 refused a frame beside 265 made).
fn ask_tight() -> bool {
    crate::opted!("VICTORY_ASK_TIGHT")
}

/// Since the last frame line: KiB the askings of submissions were asked
/// for (before they were joined), beside those walked (`asks()[1]`).
#[cfg(feature = "diagnostics")]
static WANTED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// [`WANTED`], taken.
#[cfg(feature = "diagnostics")]
pub(crate) fn wanted_kib() -> u64 {
    WANTED.swap(0, std::sync::atomic::Ordering::Relaxed)
}

/// Page ranges in order, those that overlap as one (those that only touch
/// stay apart: a range across two of them is no more held than before).
fn disjoint(mut ranges: Vec<(usize, usize)>) -> Vec<(usize, usize)> {
    ranges.sort_unstable();
    let mut out: Vec<(usize, usize)> = Vec::with_capacity(ranges.len());
    for (a, b) in ranges {
        match out.last_mut() {
            Some(last) if a < last.1 => last.1 = last.1.max(b),
            _ => out.push((a, b)),
        }
    }
    out
}

/// `ranges` in order, those that overlap or touch made one, empty ones
/// left out.
fn merged(mut ranges: Vec<(usize, usize)>) -> Vec<(usize, usize)> {
    ranges.retain(|r| r.0 < r.1);
    ranges.sort_unstable();
    let mut out: Vec<(usize, usize)> = Vec::with_capacity(ranges.len());
    for (a, b) in ranges {
        match out.last_mut() {
            Some(last) if a <= last.1 => last.1 = last.1.max(b),
            _ => out.push((a, b)),
        }
    }
    out
}

/// Whether one of `ahead` (in order, apart: [`disjoint`]) holds pages
/// `[first, last)`.
fn covers(ahead: &[(usize, usize)], first: usize, last: usize) -> bool {
    let at = ahead.partition_point(|r| r.0 <= first);
    at > 0 && ahead[at - 1].1 >= last
}

/// Asks the kernel about many ranges `(start, end)` at once, before the
/// [`writes`] of each: ranges close together are one asking, and `writes`
/// then answers from the journal until [`ask_ahead_done`]. The world's
/// submissions refresh thousands of host copies (6,664 askings a frame,
/// 456 ms, in run 14). Ranges that are not write-watched, or lie alone, are
/// left to `writes`.
pub(crate) fn ask_ahead(ranges: &[(usize, usize)]) {
    card_drain_faults();
    // The submission's one asking stands ([`ask_once`]): nothing is asked
    // here. Looked at first (`VICTORY_AHEAD_KEPT_FIRST=0`: after the
    // ranges are filtered and sorted, as before, for the same answer): a
    // flush of the heap's views hands thousands of ranges in, each looked
    // at by its bits and then sorted, and the one asking stands at nearly
    // every flush. (What comes before the look below reads bits and sorts
    // a list of its own, and changes nothing anyone sees.)
    if kept_first() && ranges.len() >= 2 && journal().kept {
        return;
    }
    let mut pieces: Vec<(usize, usize)> = ranges
        .iter()
        // Not view memory known by its bits: the kernel would refuse the
        // asking (and, asked together with others, theirs).
        .filter(|r| r.0 < r.1 && !published(r.0, r.1))
        .map(|&(start, end)| (start / PAGE, end.div_ceil(PAGE)))
        // Nor memory whose owner tells its writes.
        .filter(|&(first, last)| !owned(first, last))
        .collect();
    if pieces.len() < 2 {
        return;
    }
    pieces.sort_unstable();
    // The submission's one asking stands ([`ask_once`]): what it does not
    // hold is left to `writes`.
    if journal().kept {
        return;
    }
    let gap = if ask_tight() { 0 } else { AHEAD_GAP };
    #[cfg(feature = "diagnostics")]
    WANTED.fetch_add(
        disjoint(pieces.clone()).iter().map(|&(a, b)| ((b - a) * (PAGE >> 10)) as u64).sum(),
        std::sync::atomic::Ordering::Relaxed,
    );
    let mut spans = Vec::new();
    let mut i = 0;
    while i < pieces.len() {
        let first = pieces[i].0;
        let mut last = pieces[i].1;
        let mut k = i + 1;
        while k < pieces.len()
            && pieces[k].0 <= last + gap
            && last.max(pieces[k].1) - first <= AHEAD_MAX
        {
            last = last.max(pieces[k].1);
            k += 1;
        }
        spans.push((i, k, first, last));
        i = k;
    }
    let _census_ask = census_ask_scope(AskKind::AskAhead);
    let _arm_budget = card_arm_budget_scope(SKIP_CARD_ARM_CAP);
    let _all = Asking::hold_spans(&spans.iter().map(|g| (g.2, g.3)).collect::<Vec<_>>());
    let (mut asked, mut written) = (Vec::new(), Vec::new());
    for (i, k, _, _) in spans {
        ask_run(&pieces[i..k], &mut asked, &mut written);
    }
    note_hot(&written);
    epochs_start();
    let mut j = journal_mut();
    let _noting = epochs_noting(&j, written.iter().map(|w| w.0));
    j.ahead_asked = next_asking();
    j.ahead = disjoint(asked);
    let now = j.ahead_asked;
    for (page, parts) in written {
        j.note_any(page, parts, now);
    }
}

/// Whether [`ask_ahead`] looks for a standing asking before anything else
/// (`VICTORY_AHEAD_KEPT_FIRST=0`: last, as before).
fn kept_first() -> bool {
    #[cfg(test)]
    match KEPT_FIRST_IN_TEST.get() {
        1 => return false,
        2 => return true,
        _ => {}
    }
    crate::toggled!("VICTORY_AHEAD_KEPT_FIRST")
}

#[cfg(test)]
thread_local! {
    /// [`kept_first`] for what this thread asks: as the environment says
    /// (0), off (1), on (2).
    static KEPT_FIRST_IN_TEST: std::cell::Cell<u8> = const { std::cell::Cell::new(0) };
}

/// Since the last frame line: the kernel askings that took a millisecond
/// or more, their microseconds, and the longest asking's. An asking walks
/// page tables, some ten microseconds for most ranges; in run 75 the 2,644
/// askings of a frame took 219 ms in the lines where the pass over the
/// heap's views ran long, 25-50 ms in the others. These numbers say
/// whether a few askings wait for something or all of them are slow.
#[cfg(feature = "diagnostics")]
static SLOW: [std::sync::atomic::AtomicU64; 3] = [const { std::sync::atomic::AtomicU64::new(0) }; 3];

#[cfg(feature = "diagnostics")]
fn slow(us: u64) {
    use std::sync::atomic::Ordering::Relaxed;
    if us >= 1000 {
        SLOW[0].fetch_add(1, Relaxed);
        SLOW[1].fetch_add(us, Relaxed);
    }
    SLOW[2].fetch_max(us, Relaxed);
}

/// [`SLOW`], taken.
#[cfg(feature = "diagnostics")]
pub(crate) fn slow_asks() -> [u64; 3] {
    [0, 1, 2].map(|i| SLOW[i].swap(0, std::sync::atomic::Ordering::Relaxed))
}

victory_core::launch_var!("VICTORY_ASK_EARLY", "0", "A thread asks between a submission's askings about memory found written, every <ms> (unset: off)");

/// Whether a thread asks, between a submission's askings, about the memory
/// they found written (`VICTORY_ASK_EARLY=<ms>` between its rounds; off
/// unless given: in run cpu-2 the submissions' own askings were none the
/// cheaper for its 650 a frame, 12 to 18 ms where 9 were).
///
/// An asking's cost is the pages it finds written and resets, some 1.4
/// microseconds each, and the title writes 7,000 a frame: the first
/// submission that refreshes its 174 MB heap stood 8 to 10 ms in one call
/// (session play-1125-0203). Asked a little at a time while the title
/// records, the same pages are in the journal when the submission comes, and
/// its own asking finds those written since.
///
/// Nothing is seen later than before: a page goes into the journal as found
/// written by an asking of its own number, as from any thread that asks, and
/// the submission still asks for itself. A page the title writes again after
/// such a round faults once more.
fn early() -> Option<std::time::Duration> {
    static EVERY: std::sync::OnceLock<Option<std::time::Duration>> = std::sync::OnceLock::new();
    *EVERY.get_or_init(|| {
        let ms = match std::env::var("VICTORY_ASK_EARLY") {
            Ok(v) => v.trim().parse::<f64>().unwrap_or(2.0),
            Err(_) => 0.0,
        };
        std::time::Duration::try_from_secs_f64(ms / 1000.0).ok().filter(|d| !d.is_zero())
    })
}

/// The pieces of memory (by [`EARLY_PIECE`] pages) that submissions' askings
/// found written lately: how many pages each, halved every round of 64.
static HOT: Mutex<BTreeMap<usize, u32>> = Mutex::new(BTreeMap::new());
/// The pieces asked in a round, at most.
const EARLY_MOST: usize = 24;
/// The pages of a piece: 2 MiB.
const EARLY_PIECE: usize = (2 << 20) / PAGE;
/// Told when a submission asked.
static HOT_MOVED: Condvar = Condvar::new();

/// Since the last frame line: pieces asked early, the microseconds of it.
static EARLY: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// [`EARLY`], taken.
#[cfg(feature = "diagnostics")]
pub(crate) fn early_asks() -> [u64; 2] {
    [0, 1].map(|i| EARLY[i].swap(0, std::sync::atomic::Ordering::Relaxed))
}

/// A submission's asking found `written` (pages).
fn note_hot(written: &[(usize, u16)]) {
    let Some(every) = early() else {
        return;
    };
    let mut hot = HOT.lock().unwrap_or_else(|e| e.into_inner());
    for (page, _) in written {
        let n = hot.entry(page / EARLY_PIECE).or_default();
        *n = (*n + 1).min(1 << 10);
    }
    HOT_MOVED.notify_one();
    drop(hot);
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        let _ = std::thread::Builder::new().name("victory-ask-early".into()).spawn(move || ask_early(every));
    });
}

fn ask_early(every: std::time::Duration) {
    use std::sync::atomic::Ordering::Relaxed;
    // So many rounds without a submission's asking: wait for one.
    const IDLE: u32 = 100;
    let mut round = 0u32;
    let mut idle = 0;
    let mut last = 0u64;
    loop {
        std::thread::sleep(every);
        let pieces: Vec<usize> = {
            let mut hot = HOT.lock().unwrap_or_else(|e| e.into_inner());
            let now = ASKED.load(Relaxed);
            idle = if now == last { idle + 1 } else { 0 };
            while idle > IDLE {
                hot = HOT_MOVED.wait(hot).unwrap_or_else(|e| e.into_inner());
                idle = 0;
            }
            round += 1;
            if round % 64 == 0 {
                hot.retain(|_, n| {
                    *n /= 2;
                    *n > 0
                });
            }
            // The most written: a piece with a few pages is as dear to ask as
            // one with many.
            let mut most: Vec<(u32, usize)> = hot.iter().filter(|h| *h.1 >= 16).map(|(&p, &n)| (n, p)).collect();
            most.sort_unstable_by(|a, b| b.cmp(a));
            most.into_iter().take(EARLY_MOST).map(|(_, p)| p).collect()
        };
        let began = std::time::Instant::now();
        let mut asked = 0;
        for piece in pieces {
            // (A submission's asking stands: what it holds is answered from
            // the journal, and costs nothing here.)
            if published(piece * EARLY_PIECE * PAGE, (piece + 1) * EARLY_PIECE * PAGE) {
                continue;
            }
            asked += 1;
            let _ = writes(piece * EARLY_PIECE * PAGE, (piece + 1) * EARLY_PIECE * PAGE, false);
        }
        EARLY[0].fetch_add(asked, Relaxed);
        EARLY[1].fetch_add(began.elapsed().as_micros() as u64, Relaxed);
        last = ASKED.load(Relaxed);
    }
}

/// The submission's refreshes are done: `writes` asks the kernel again.
pub(crate) fn ask_ahead_done() {
    let mut j = journal_mut();
    if !j.kept {
        j.ahead.clear();
    }
    // (`written_epochs` changes between submissions.)
    epochs_follow(&mut j);
}

/// Whether a submission asks the kernel once, before its first refresh,
/// about every range its lists refresh (`VICTORY_ASK_ONCE=1`; off by
/// default).
///
/// A submission's refreshes are done in groups, between the title's own
/// buffer copies (each copy flushes the refreshes recorded before it), and
/// every group asked the kernel again: 2,644 askings a frame, 70 a
/// submission. With the switch the journal answers all of them from one
/// asking made when the submission starts.
///
/// What changes: memory the title's other threads write while the
/// submission is being prepared is seen by the next submission's asking,
/// not by this one's later groups. What this submission's lists read was
/// written before they were submitted, so before the asking. Our own
/// writes into title memory while preparing are told to the journal
/// ([`wrote`]) or end the asking ([`ask_once_end`]).
pub(crate) fn once() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    // On by default since run 81 (with card buffers: 375-450 ms a frame
    // against 573-647, the picture unchanged over four minutes);
    // `VICTORY_ASK_ONCE=0` asks per range, as before.
    *ON.get_or_init(|| std::env::var_os("VICTORY_ASK_ONCE").is_none_or(|v| v != "0"))
}

/// With [`once`]: asks about `ranges` (everything a submission's lists
/// refresh) as [`ask_ahead`] does, and lets that asking stand until
/// [`ask_once_end`].
pub(crate) fn ask_once(ranges: &[(usize, usize)]) {
    if !once() {
        return;
    }
    let _census_ask = census_ask_scope(AskKind::AskOnce);
    let _arm_budget = card_arm_budget_scope(SKIP_CARD_ARM_CAP);
    ask_once_end();
    ask_ahead(ranges);
    ask_rest(ranges);
}

/// [`ask_once`] after its [`ask_ahead`]: what that left to `writes`, and the
/// asking stands.
fn ask_rest(ranges: &[(usize, usize)]) {
    card_drain_faults();
    let _arm_budget = card_arm_budget_scope(SKIP_CARD_ARM_CAP);
    let _all = Asking::hold_spans(
        &ranges
            .iter()
            .filter(|r| r.0 < r.1)
            .map(|&(a, b)| (a / PAGE, b.div_ceil(PAGE)))
            .collect::<Vec<_>>(),
    );
    let mut ahead = {
        let mut j = journal_mut();
        std::mem::take(&mut j.ahead)
    };
    // `ask_ahead` leaves a range that lies alone to `writes`, which asks
    // once per flush: with one asking for the submission that was every
    // such range asked again at each of its 70 flushes (run 76: 2,300
    // askings a frame with the switch on, as without it). They are asked
    // here, once; what is not write-watched stays with `writes`.
    let mut written = Vec::new();
    let skip_card = skip_card_on();
    for &(start, end) in ranges {
        if start >= end || published(start, end) {
            continue;
        }
        let (first, last) = (start / PAGE, end.div_ceil(PAGE));
        if !covers(&ahead, first, last) {
            #[cfg(feature = "diagnostics")]
            WANTED.fetch_add(((last - first) * (PAGE >> 10)) as u64, std::sync::atomic::Ordering::Relaxed);
            if known_view(first, last) || owned(first, last) {
                continue;
            }
            if skip_card {
                let (subranges, punched) = punch_card_guarded(first, last);
                if punched != 0 {
                    SKIP_CARD.punched_blocks.fetch_add(punched as u64, std::sync::atomic::Ordering::Relaxed);
                    if subranges.is_empty() {
                        ahead = disjoint(ahead.into_iter().chain([(first, last)]).collect());
                        continue;
                    }
                    let mut all_ok = true;
                    let mut covered = punched_runs_of(first, last, &subranges);
                    for (sa, sb) in subranges {
                        if !known_view(sa, sb)
                            && !owned(sa, sb)
                            && let Some(mut pages) = kernel_written(sa, sb)
                        {
                            card_after_kernel_ask(sa, sb, &mut pages, true);
                            written.extend(pages);
                            covered.push((sa, sb));
                        } else {
                            all_ok = false;
                        }
                    }
                    if all_ok {
                        ahead = disjoint(ahead.into_iter().chain([(first, last)]).collect());
                    } else if !covered.is_empty() {
                        ahead = disjoint(ahead.into_iter().chain(merged(covered)).collect());
                    }
                    continue;
                }
            }
            if let Some(mut pages) = kernel_written(first, last) {
                if skip_card {
                    card_after_kernel_ask(first, last, &mut pages, true);
                }
                written.extend(pages);
                ahead = disjoint(ahead.into_iter().chain([(first, last)]).collect());
            }
        }
    }
    note_hot(&written);
    epochs_start();
    let mut j = journal_mut();
    let _noting = epochs_noting(&j, written.iter().map(|w| w.0));
    // A number of its own, and the one this asking stands under: between
    // the two parts another thread may have asked about a range of the
    // second, copied it, and the title written it since. Under the first
    // part's number that write was older than the copy, and never copied.
    let now = next_asking();
    j.ahead_asked = now;
    for (page, parts) in written {
        j.note_any(page, parts, now);
    }
    j.kept = !ahead.is_empty();
    j.ahead = ahead;
}

/// Whether a submission's one asking ([`ask_once`]) is made by a thread of
/// its own while the submitting thread plans the steps done on the card and
/// waits for flights (`VICTORY_ASK_BESIDE=1`, or `VICTORY_CPU_CARD=1`; off by
/// default).
///
/// Why: the asking took 3.8-4.0 ms a frame of the submitting thread in the
/// heavy scenes (265 kernel askings over 1.5 GB, run P3-AB1), and planning
/// the steps on the card 4.0-4.9 ms right in front of it; neither needs the
/// other. The ranges asked are those of the submission's lists; those of
/// the list of steps done on the card, made meanwhile, are asked after it
/// ([`ask_also`]). Where the submitting thread settles flights or waits for
/// them in between, the asking is made again as before (title memory may
/// have been written by their landing).
///
/// Not under `VICTORY_CPU_CARD` (since 2026-11-26 20:00): runs CC1/CC2, which
/// had it in the umbrella, showed corrupted face and clothing textures, and
/// while the cause found is the heaps' rounds of `VICTORY_HEAP_TICKET`
/// (fixed), an asking that stands longer also answers other threads'
/// questions from older news for longer. Its net gain was about 0.5 ms (the
/// planning beside it slowed by 0.75). Its own variable only.
pub(crate) fn ask_beside() -> bool {
    #[cfg(feature = "diagnostics")]
    if let Some(on) = crate::ab::pick("VICTORY_ASK_BESIDE") {
        return on;
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("VICTORY_ASK_BESIDE").is_ok_and(|v| v.trim() == "1"))
}

/// [`ask_rest`] for `ranges` while a submission's asking stands: the
/// ranges it does not hold yet are asked, and it stands for all of them.
/// With none standing, [`ask_once`].
pub(crate) fn ask_also(ranges: &[(usize, usize)]) {
    if !once() || ranges.is_empty() {
        return;
    }
    let _census_ask = census_ask_scope(AskKind::AskOnce);
    if !journal().kept {
        ask_once(ranges);
        return;
    }
    ask_rest(ranges);
}

/// Complete an early asking (trustno1 #127) only when it lacks coverage.
pub(crate) fn ask_uncovered(ranges: &[(usize, usize)]) {
    let _census_ask = census_ask_scope(AskKind::AskOnce);
    let held = {
        let journal = journal();
        journal.kept.then(|| journal.ahead.clone())
    };
    let Some(held) = held else {
        ask_once(ranges);
        return;
    };
    if ranges.iter().any(|&(start, end)| {
        start < end && !published(start, end) && !covers(&held, start / PAGE, end.div_ceil(PAGE))
    }) {
        ask_rest(ranges);
    }
}

/// A submission's [`ask_once`] under way on the thread of [`ask_beside`].
pub(crate) struct AskBeside(u64);

/// The asking thread's work: the ranges of the asking asked for and its
/// number; asked for, done (done counts those that panicked too).
struct BesideWork {
    ranges: Vec<(usize, usize)>,
    asked: u64,
    done: u64,
    failed: u64,
}

static ASKING_BESIDE: (Mutex<BesideWork>, Condvar) = (
    Mutex::new(BesideWork {
        ranges: Vec::new(),
        asked: 0,
        done: 0,
        failed: 0,
    }),
    Condvar::new(),
);

impl AskBeside {
    /// Hands `ranges` to the asking thread; `None` if it cannot be made
    /// (the caller asks itself).
    pub(crate) fn start(ranges: Vec<(usize, usize)>) -> Option<AskBeside> {
        static STARTED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let made = *STARTED.get_or_init(|| {
            std::thread::Builder::new()
                .name("victory-ask-beside".into())
                .spawn(|| {
                    crate::cores::keep_on_fast_cores("victory-ask-beside");
                    loop {
                        let ranges = {
                            let mut w = ASKING_BESIDE.0.lock().unwrap_or_else(|e| e.into_inner());
                            while w.asked == w.done {
                                w = ASKING_BESIDE.1.wait(w).unwrap_or_else(|e| e.into_inner());
                            }
                            std::mem::take(&mut w.ranges)
                        };
                        let _asking = crate::timeline::span("submit: asking the write watch, beside");
                        let ok = std::panic::catch_unwind(|| ask_once(&ranges)).is_ok();
                        let mut w = ASKING_BESIDE.0.lock().unwrap_or_else(|e| e.into_inner());
                        w.done += 1;
                        if !ok {
                            w.failed = w.done;
                        }
                        drop(w);
                        ASKING_BESIDE.1.notify_all();
                    }
                })
                .is_ok()
        });
        if !made {
            return None;
        }
        let mut w = ASKING_BESIDE.0.lock().unwrap_or_else(|e| e.into_inner());
        // One at a time (submissions are, under their lock; a `AskBeside`
        // waits for its asking when dropped).
        while w.asked != w.done {
            w = ASKING_BESIDE.1.wait(w).unwrap_or_else(|e| e.into_inner());
        }
        w.ranges = ranges;
        w.asked += 1;
        let mine = w.asked;
        drop(w);
        ASKING_BESIDE.1.notify_all();
        Some(AskBeside(mine))
    }

    /// Waits for the asking; whether it was made (`false`: it panicked, and
    /// the caller asks again).
    pub(crate) fn end(self) -> bool {
        self.wait()
    }

    fn wait(&self) -> bool {
        let mut w = ASKING_BESIDE.0.lock().unwrap_or_else(|e| e.into_inner());
        while w.done < self.0 {
            w = ASKING_BESIDE.1.wait(w).unwrap_or_else(|e| e.into_inner());
        }
        w.failed != self.0
    }
}

impl Drop for AskBeside {
    fn drop(&mut self) {
        self.wait();
    }
}

#[cfg(test)]
thread_local! {
    /// [`guard_first_on`] for what this thread asks: as the environment says
    /// (`None`), off (`Some(false)`), or on (`Some(true)`).
    static GUARD_FIRST_IN_TEST: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

victory_core::launch_var!("VICTORY_GUARD_FIRST", "0", "Before a flush's updates are spread over threads, the view memory only guarding can answer is guarded on one thread, once per run (1)");

/// `VICTORY_GUARD_FIRST`'s value as [`guard_first_on`] takes it: off unless `1`.
fn parse_guard_first(value: Option<&str>) -> bool {
    value.is_some_and(|v| v.trim() == "1")
}

/// Whether [`guard_first`] is enabled (`VICTORY_GUARD_FIRST=1`; off by default,
/// `VICTORY_AB` may name it in diagnostics builds).
pub(crate) fn guard_first_on() -> bool {
    #[cfg(test)]
    if let Some(on) = GUARD_FIRST_IN_TEST.get() {
        return on;
    }
    #[cfg(feature = "diagnostics")]
    if let Some(on) = crate::ab::pick("VICTORY_GUARD_FIRST") {
        return on;
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| parse_guard_first(std::env::var("VICTORY_GUARD_FIRST").ok().as_deref()))
}

/// `VICTORY_GUARD_FIRST` (off unless set to `1`): before a flush's updates are
/// spread over the threads, the view memory of its spans that only guarding
/// can answer is guarded here, on one thread, once per run of touching
/// spans. What it finds is noted and published, as [`writes`] does, so each
/// span's own `writes` after it is answered by the bits ([`published`]) and
/// does not call [`guard`] again.
///
/// After trustno1-coder/VIctory-NVIDIA#4247: each such span called `guard`
/// on its own worker, under the guards' one lock. Only touching block-aligned
/// spans are joined, so the same blocks are guarded; a block the title writes
/// between this and its span's `writes` faults, is no longer published, and
/// that span guards it itself, as before.
pub(crate) fn guard_first(ranges: &mut Vec<(usize, usize)>) {
    if !guard_first_on() || !light() {
        return;
    }
    let ahead = journal().ahead.clone();
    ranges.retain(|&(start, end)| {
        if start >= end {
            return false;
        }
        let (first, last) = (start / PAGE, end.div_ceil(PAGE));
        guarded(start, end) && !published(start, end) && !covers(&ahead, first, last) && !owned(first, last)
    });
    if ranges.is_empty() {
        return;
    }
    // Whole blocks, those that touch made one.
    let runs = merged(ranges.iter().map(|&(start, end)| (start / BLOCK * BLOCK, end.div_ceil(BLOCK) * BLOCK)).collect());
    for (start, end) in runs {
        let _ = writes(start, end, true);
    }
}

/// The submission's one asking stands no longer: its refreshes are done,
/// or title memory was written in a way the journal was not told.
pub(crate) fn ask_once_end() {
    card_drain_faults();
    let mut j = journal_mut();
    if j.kept {
        j.kept = false;
        j.ahead.clear();
    }
    // (`written_epochs` changes between submissions.)
    epochs_follow(&mut j);
}

/// We wrote title memory `[at, at + len)` while a submission's one asking
/// stands (the title's buffer copies, done at submission): its pages count
/// as written after that asking, so the refreshes that follow copy them.
pub(crate) fn wrote(at: usize, len: usize) {
    epochs_start();
    let mut j = journal_mut();
    if !j.kept || len == 0 {
        return;
    }
    if on_locked(&j) {
        return wrote_epochs(j, at, len);
    }
    let now = next_asking();
    // What is copied from now on counts as copied after these writes (fork
    // PR 410): answers older than the writes in them made every refresh
    // until the next asking copy the pages again.
    j.ahead_asked = now;
    // Live switch `wrote_parts` (after trustno1-coder/VIctory-NVIDIA#3500,
    // SackDipo): the 4 KiB parts the write met, else the whole page.
    let by_parts = crate::perf::wrote_parts();
    let parts = |page: usize| if by_parts { parts_met(page, at, len) } else { WHOLE };
    for page in at / PAGE..at.saturating_add(len).div_ceil(PAGE) {
        j.note(page, parts(page), now);
    }
    for (page, others) in elsewhere(at, len) {
        // The same bytes of the page, wherever else it is shown (views
        // are whole 64 KiB pages at both addresses).
        let parts = parts(page / PAGE);
        for other in others {
            j.note(other / PAGE, parts, now);
        }
    }
}

/// [`wrote`] with the notes in [`EPOCHS`] (the journal held, a submission's
/// asking standing).
fn wrote_epochs(mut j: std::sync::RwLockWriteGuard<'static, Journal>, at: usize, len: usize) {
    let others = elsewhere(at, len);
    let pages = at / PAGE..at.saturating_add(len).div_ceil(PAGE);
    let noting = EPOCHS.noting(pages.clone().chain(others.iter().flat_map(|(_, o)| o.iter().map(|&o| o / PAGE))));
    let now = next_asking();
    j.ahead_asked = now;
    let by_parts = crate::perf::wrote_parts();
    let parts = |page: usize| if by_parts { parts_met(page, at, len) } else { WHOLE };
    for page in pages {
        EPOCHS.note(page, epochs_parts(parts(page)), now);
    }
    for (page, others) in others {
        let parts = parts(page / PAGE);
        for other in others {
            EPOCHS.note(other / PAGE, epochs_parts(parts), now);
        }
    }
    drop(noting);
    drop(j);
}

/// The 4 KiB parts of page `page` (a number of [`PAGE`]s) that
/// `[at, at + len)` meets, a bit each ([`WHOLE`] if all); none if it does
/// not meet the page. Every byte written lies in a part that is named, so a
/// refresh that takes the named parts again (`parts_written`) loses none.
///
/// The title's buffer copies done at submission are many small writes
/// (about 14,000 a frame of about 480 bytes in #3500's count). Marked
/// whole, each made the next refresh of every copy holding its page take
/// all 16 parts again, where one changed. The parts are what the kernel's
/// answers keep already (`VICTORY_PAGE_PARTS`).
fn parts_met(page: usize, at: usize, len: usize) -> u16 {
    let start = page.saturating_mul(PAGE);
    let (from, to) = (at.max(start), at.saturating_add(len).min(start.saturating_add(PAGE)));
    if from >= to {
        return 0;
    }
    let (first, last) = ((from - start) / KERNEL_PAGE, (to - 1 - start) / KERNEL_PAGE);
    let bits = (1u32 << (last + 1)) - (1u32 << first);
    if bits as u16 == WHOLE { WHOLE } else { bits as u16 }
}

/// The 64 KiB blocks at other addresses that show pages of `[at, at +
/// len)` ([`elsewhere`]), each once.
fn other_blocks(at: usize, len: usize) -> Vec<usize> {
    let mut others: Vec<usize> = elsewhere(at, len).into_iter().flat_map(|(_, others)| others).collect();
    others.sort_unstable();
    others.dedup();
    others
}

/// `[at, at + len)` is written in a way the guards do not see (our own
/// write, a file read the kernel does): the placed textures there change
/// with no descriptor written, and so do those at every other address that
/// shows the same pages (cool_fox #136).
fn written_unseen(at: usize, len: usize) {
    crate::descriptor::host::remapped(at, len);
    for other in other_blocks(at, len) {
        crate::descriptor::host::remapped(other, BLOCK);
    }
}

/// The blocks of `[at, at + len)` whose pages the title shows at other
/// addresses too, and there.
fn elsewhere(at: usize, len: usize) -> Vec<(usize, Vec<usize>)> {
    if !view_guard() || len == 0 {
        return Vec::new();
    }
    crate::inplace::shown_elsewhere(at / BLOCK * BLOCK, at.saturating_add(len))
}

/// One kernel asking for `pieces` (page ranges in order); by halves if it
/// fails, as a run across two reservations or into memory that is not
/// write-watched does. A piece alone is left to [`writes`]. Adds what was
/// asked to `asked` and the pages found written to `written`.
fn ask_run(pieces: &[(usize, usize)], asked: &mut Vec<(usize, usize)>, written: &mut Vec<(usize, u16)>) {
    if pieces.len() < 2 {
        return;
    }
    let first = pieces[0].0;
    let last = pieces.iter().map(|p| p.1).max().unwrap_or(first);
    let skip_card = skip_card_on();
    if skip_card && CARD_GUARDED_N.load(std::sync::atomic::Ordering::Acquire) != 0 {
        let (subranges, punched) = punch_card_guarded(first, last);
        if punched != 0 {
            SKIP_CARD.punched_blocks.fetch_add(punched as u64, std::sync::atomic::Ordering::Relaxed);
            if subranges.is_empty() {
                asked.push((first, last));
                return;
            }
            let mut all_ok = true;
            let mut covered = punched_runs_of(first, last, &subranges);
            let mut failed_subs = Vec::new();
            for (sa, sb) in subranges {
                if !known_view(sa, sb)
                    && let Some(mut pages) = kernel_written(sa, sb)
                {
                    card_after_kernel_ask(sa, sb, &mut pages, true);
                    written.extend(pages);
                    covered.push((sa, sb));
                } else {
                    all_ok = false;
                    failed_subs.push((sa, sb));
                }
            }
            if all_ok {
                asked.push((first, last));
                return;
            }
            asked.extend(merged(covered));
            for (sa, sb) in failed_subs {
                let sub_pieces: Vec<(usize, usize)> = pieces
                    .iter()
                    .filter_map(|&(a, b)| {
                        let lo = a.max(sa);
                        let hi = b.min(sb);
                        (lo < hi).then_some((lo, hi))
                    })
                    .collect();
                if sub_pieces.len() >= 2 {
                    let (a, b) = sub_pieces.split_at(sub_pieces.len() / 2);
                    ask_run(a, asked, written);
                    ask_run(b, asked, written);
                }
            }
            return;
        }
    }
    if !known_view(first, last)
        && let Some(mut pages) = kernel_written(first, last)
    {
        if skip_card {
            card_after_kernel_ask(first, last, &mut pages, true);
        }
        written.extend(pages);
        asked.push((first, last));
        return;
    }
    let (a, b) = pieces.split_at(pieces.len() / 2);
    ask_run(a, asked, written);
    ask_run(b, asked, written);
}

/// What [`writes`] would say of `[start, end)` from the journal alone, if
/// the range lies in one asked ahead ([`ask_ahead`], [`ask_once`]): the
/// pages written since tracking began and the asking that last found each
/// written, with the number of the asking that stands (as [`writes`] gives
/// it). `None` if the kernel would have to be asked.
pub(crate) fn asked(start: usize, end: usize) -> Option<(u64, Vec<(usize, u64)>)> {
    let (first, last) = (start / PAGE, end.div_ceil(PAGE));
    card_drain_faults();
    epochs_start();
    let j = journal();
    if on_locked(&j) {
        if covers(&j.ahead, first, last) {
            let at = j.ahead_asked;
            drop(j);
            epoch_stat(0, 1);
            return Some((at, epochs_list(first, last)));
        }
        drop(j);
        return (owned(first, last) || (skip_card_on() && card_all_guarded(first, last)))
            .then(|| journal_now(first, last));
    }
    let of = |j: &Journal| j.written.range(first..last).map(|(&p, &w)| (p, w)).collect();
    if covers(&j.ahead, first, last) {
        return Some((j.ahead_asked, of(&j)));
    }
    // Its owner tells its writes, or every block is card-skip guarded clean:
    // an asking of its own, with nothing asked.
    (owned(first, last) || (skip_card_on() && card_all_guarded(first, last))).then(|| (next_asking(), of(&j)))
}

/// The pages of `[start, end)` (whole pages) as last written, for pages
/// written since tracking began: `(page number, asking)` in page order, and
/// this asking's number, which is higher than any in the list but those the
/// kernel just reported. `None` if the memory is not write-watched (nor,
/// with `guarded`, view memory, which is then guarded).
pub(crate) fn writes(start: usize, end: usize, guarded: bool) -> Option<(u64, Vec<(usize, u64)>)> {
    writes_with(start, end, guarded, true)
}

/// [`writes`]; with `standing` false not from a submission's asking that
/// stands, which may be older than what the caller has to see (the kernel
/// is asked, or the guards' bits looked at, as for a range none holds).
fn writes_with(start: usize, end: usize, guarded: bool, standing: bool) -> Option<(u64, Vec<(usize, u64)>)> {
    let (first, last) = (start / PAGE, end.div_ceil(PAGE));
    card_drain_faults();
    epochs_start();
    // Asked ahead with the submission's other ranges: the journal has it.
    if let Some(known) = answer_ahead(standing, first, last) {
        return Some(known);
    }
    // Memory of ours whose owner tells its writes: the journal has them.
    if owned(first, last) {
        return Some(journal_now(first, last));
    }
    // Card-owned write-watched blocks currently guarded read-only: clean since
    // armed (any CPU write faults in VEH, clears `CARD_GUARDED`, and queues a
    // dirty record drained above).
    let skip_card = skip_card_on();
    if skip_card && card_all_guarded(first, last) {
        SKIP_CARD.punched_blocks.fetch_add((last - first) as u64, std::sync::atomic::Ordering::Relaxed);
        return Some(journal_now(first, last));
    }
    // Read-only since an asking noted it: the bits first, then the journal.
    if guarded && published(start, end) {
        #[cfg(feature = "diagnostics")]
        {
            tally(2, 1);
            crate::faultbook::note(crate::faultbook::What::Known, first, last, 0);
        }
        return Some(journal_now(first, last));
    }
    // Asked unguarded, view memory read-only by our hand keeps no written
    // pages: the kernel refuses the asking, and the answer is `None` without
    // it. Textures in view memory ask so before asking guarded (after
    // victory-nvidia `b36fff9e`, complementary to `VICTORY_SKIP_VIEW_ASK`).
    if !guarded && light() && PROTECTED.any(first, last) {
        return None;
    }
    // Asked, and the answer noted, with the range held: nothing else asks
    // about any of it in between.
    let _range = Asking::hold(first, last);
    if let Some(known) = answer_ahead(standing, first, last) {
        return Some(known);
    }
    if skip_card && card_all_guarded(first, last) {
        SKIP_CARD.punched_blocks.fetch_add((last - first) as u64, std::sync::atomic::Ordering::Relaxed);
        return Some(journal_now(first, last));
    }
    let mut guards_asked = false;
    // (View memory read-only by our hand: the kernel would refuse.)
    let refused = guarded && light() && PROTECTED.any(first, last);
    // (Known view memory, `VICTORY_SKIP_VIEW_ASK`: the kernel would refuse.)
    let skipped = !refused && known_view(first, last);
    if !refused && !skipped && skip_card && CARD_GUARDED_N.load(std::sync::atomic::Ordering::Acquire) != 0 {
        let (subranges, punched) = punch_card_guarded(first, last);
        if punched != 0 {
            SKIP_CARD.punched_blocks.fetch_add(punched as u64, std::sync::atomic::Ordering::Relaxed);
            if subranges.is_empty() {
                return Some(journal_now(first, last));
            }
            let mut all_pages: Vec<(usize, u16)> = Vec::new();
            let mut guard_publish: Vec<usize> = Vec::new();
            for (sa, sb) in subranges {
                if let Some(mut sub_pages) = kernel_written(sa, sb) {
                    card_after_kernel_ask(sa, sb, &mut sub_pages, false);
                    all_pages.extend(sub_pages);
                } else {
                    if !guarded {
                        if !all_pages.is_empty() {
                            let _ = note_found(&all_pages, first, last);
                        }
                        return None;
                    }
                    let Some(g_pages) = guard(sa * PAGE, sb * PAGE) else {
                        if !all_pages.is_empty() {
                            let _ = note_found(&all_pages, first, last);
                        }
                        return None;
                    };
                    guard_publish.extend(g_pages.iter().copied());
                    all_pages.extend(g_pages.into_iter().map(|p| (p, WHOLE)));
                }
            }
            if all_pages.is_empty() {
                return Some(journal_now(first, last));
            }
            let answer = note_found(&all_pages, first, last);
            if !guard_publish.is_empty() && light() {
                publish(&guard_publish);
            }
            return Some(answer);
        }
    }
    let pages = match if refused || skipped { None } else { kernel_written(first, last) } {
        Some(mut pages) => {
            if skip_card {
                card_after_kernel_ask(first, last, &mut pages, false);
            }
            pages
        }
        None => {
            guards_asked = true;
            if !guarded {
                return None;
            }
            #[cfg(feature = "diagnostics")]
            let guarding = std::time::Instant::now();
            let written = guard(first * PAGE, last * PAGE).map(|pages| pages.into_iter().map(|p| (p, WHOLE)).collect::<Vec<_>>());
            #[cfg(feature = "diagnostics")]
            {
                use crate::copystat::{C, add};
                let us = guarding.elapsed().as_micros() as u64;
                add(C::GuardUs, us);
                if written.is_some() {
                    add(C::Watches, 1);
                    add(C::WatchUs, us);
                    slow(us);
                }
            }
            match written {
                Some(written) => written,
                // Not a view (any more), though noted one: the runtime's word
                // of the change did not come. Forgotten, and asked as before.
                None if skipped => {
                    views_forget(first, last);
                    guards_asked = false;
                    let mut pages = kernel_written(first, last)?;
                    if skip_card {
                        card_after_kernel_ask(first, last, &mut pages, false);
                    }
                    pages
                }
                None => return None,
            }
        }
    };
    if pages.is_empty() {
        // Nothing to note: the others may go on reading.
        return Some(journal_now(first, last));
    }
    let answer = note_found(&pages, first, last);
    // Noted: what the guards made clean of it is known by its bits from
    // now on. (The range is still held: no other asking of any of it came
    // between.)
    if guards_asked && light() {
        publish(&pages.iter().map(|p| p.0).collect::<Vec<_>>());
    }
    Some(answer)
}

/// Whether nothing of `[start, end)` was written that a copy with the notes
/// `copied` (the asking after which each page from page `base` on was taken)
/// and `ranged` (the asking after which a range that holds this one was
/// taken whole, or 0) does not hold, as [`writes`] would answer with nothing
/// asked: the submission's asking covers the range, or its blocks are known
/// by their bits. `false` if something would have to be asked.
pub(crate) fn nothing_new(start: usize, end: usize, base: usize, copied: &[u64], ranged: u64) -> bool {
    let (first, last) = (start / PAGE, end.div_ceil(PAGE));
    card_drain_faults();
    // The bits first, then the journal, as in `writes`.
    let known = published(start, end);
    #[cfg(feature = "diagnostics")]
    if known {
        crate::faultbook::note(crate::faultbook::What::Known, first, last, 1);
    }
    let known = known || owned(first, last) || (skip_card_on() && card_all_guarded(first, last));
    // Known without the journal's `ahead`: nothing of the journal is held.
    if known && epochs_on() {
        let Some(taken) = first.checked_sub(base).and_then(|from| copied.get(from..last - base)) else {
            return false;
        };
        if CARD_FAULTED_N.load(std::sync::atomic::Ordering::Acquire) != 0 && CARD_FAULTED.any(first, last) {
            return false;
        }
        return epochs_holds(first, last, taken, ranged);
    }
    let j = journal();
    if !known && !covers(&j.ahead, first, last) {
        return false;
    }
    if CARD_FAULTED_N.load(std::sync::atomic::Ordering::Acquire) != 0 {
        return false;
    }
    let Some(taken) = first.checked_sub(base).and_then(|from| copied.get(from..last - base)) else {
        return false;
    };
    if on_locked(&j) {
        drop(j);
        return epochs_holds(first, last, taken, ranged);
    }
    taken_holds(first, taken, ranged, j.written.range(first..last).map(|(&page, &write)| (page, write)))
}

/// [`nothing_new`] once the journal may be read: whether a copy whose pages
/// from page `first` on were taken after the askings `taken`, and of which a
/// range that holds them all was taken whole after `ranged` (or 0), holds
/// every page's last write in `written` (page, asking; pages from `first`).
pub(crate) fn taken_holds(first: usize, taken: &[u64], ranged: u64, mut written: impl Iterator<Item = (usize, u64)>) -> bool {
    (ranged != 0 || taken.iter().all(|&at| at != 0)) && written.all(|(page, write)| write <= taken[page - first].max(ranged))
}

/// Whether many `nothing_new` checks run under one shared read of the
/// journal (`VICTORY_JOURNAL_BATCH=0`: one read each, as before).
pub(crate) fn journal_batch() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_JOURNAL_BATCH").is_none_or(|v| v != "0"))
}

/// One shared read of the journal, for a batch of [`nothing_new`] checks.
pub(crate) struct JournalRead(std::sync::RwLockReadGuard<'static, Journal>);

pub(crate) fn journal_read() -> JournalRead {
    card_drain_faults();
    epochs_start();
    JournalRead(journal())
}

impl JournalRead {
    /// [`nothing_new`] when every page of `[start, end)` was taken at
    /// `min_taken` or later (the least of the pages' notes, the `ranged` one
    /// counted). What is true of it is true of the exact check, so `false`
    /// means "ask the exact one", not "something is new".
    pub(crate) fn nothing_new_min(&self, start: usize, end: usize, min_taken: u64) -> bool {
        if min_taken == 0 {
            return false;
        }
        if CARD_FAULTED_N.load(std::sync::atomic::Ordering::Acquire) != 0 {
            return false;
        }
        let (first, last) = (start / PAGE, end.div_ceil(PAGE));
        let known = published(start, end);
        #[cfg(feature = "diagnostics")]
        if known {
            crate::faultbook::note(crate::faultbook::What::Known, first, last, 1);
        }
        let known = known || owned(first, last) || (skip_card_on() && card_all_guarded(first, last));
        let j = &*self.0;
        if !known && !covers(&j.ahead, first, last) {
            return false;
        }
        if on_locked(j) {
            // (No wait under the lock: a note under way means "ask".)
            let mut waits = crate::epochs::Waits::default();
            let held = EPOCHS.scan(first, last, crate::epochs::Under::GiveUp, &mut waits, |_, write| write <= min_taken);
            epoch_waits(waits);
            return held == Some(true);
        }
        j.written.range(first..last).all(|(_, &write)| write <= min_taken)
    }
}

impl Tracked {
    /// Takes changed pages of `[from, to)`, cut to the tracked range. A
    /// partial page stays changed so a later take can read its other bytes.
    pub(crate) fn take(&self, from: usize, to: usize) -> Vec<(usize, usize)> {
        self.take_with(from, to, true)
    }

    /// [`Tracked::take`] of what was written up to now: never answered from
    /// a submission's asking that stands (`crate::descriptor::heap_ticket`:
    /// a round of the heaps' records stands for every submission put in the
    /// line before it began, and an asking that stands may be older).
    pub(crate) fn take_now(&self, from: usize, to: usize) -> Vec<(usize, usize)> {
        self.take_with(from, to, false)
    }

    fn take_with(&self, from: usize, to: usize, standing: bool) -> Vec<(usize, usize)> {
        let (from, to) = (from.max(self.start), to.min(self.end));
        if from >= to {
            return Vec::new();
        }
        let Some((_, pages)) = writes_with(from, to, true, standing) else {
            return Vec::new();
        };
        let mut seen = self.seen.lock().unwrap_or_else(|e| e.into_inner());
        let mut new: Vec<(usize, u64)> = Vec::new();
        for (page, write) in pages {
            let last = seen.get(&page).copied();
            if last.is_some_and(|last| last >= write) || (page * PAGE).max(from) >= ((page + 1) * PAGE).min(to) {
                continue;
            }
            // Keep partial pages dirty: the caller has not taken the rest.
            if (page * PAGE).max(self.start) >= from
                && ((page + 1) * PAGE).min(self.end) <= to
            {
                seen.insert(page, write);
            }
            new.push((page, last.unwrap_or(0)));
        }
        // Of a page taken before, the parts written since, where they are
        // known (`VICTORY_TAKE_PARTS=0`: the page).
        let parts = if crate::toggled!("VICTORY_TAKE_PARTS") { parts_written(&new) } else { vec![WHOLE; new.len()] };
        let mut ranges: Vec<(usize, usize)> = Vec::new();
        for (&(page, last), &parts) in new.iter().zip(&parts) {
            let mut parts = if last == 0 { WHOLE } else { parts };
            while parts != 0 {
                let first = parts.trailing_zeros() as usize;
                let past = first + (!(parts >> first)).trailing_zeros() as usize;
                parts &= if past >= PARTS { 0 } else { u16::MAX << past };
                let (start, end) = ((page * PAGE + first * KERNEL_PAGE).max(from), (page * PAGE + past.min(PARTS) * KERNEL_PAGE).min(to));
                if start >= end {
                    continue;
                }
                match ranges.last_mut() {
                    Some((_, last)) if *last == start => *last = end,
                    _ => ranges.push((start, end)),
                }
            }
        }
        ranges
    }
}

/// Guarded blocks of view memory.
const BLOCK: usize = PAGE;

/// Whether the refreshes of host copies go the light way
/// (`VICTORY_LIGHT_REFRESH=0`: as before): view memory nothing wrote since
/// it was last asked about is known by its bits ([`PUBLISHED`]), a copy
/// nothing of whose range changed is told so before any thread is woken
/// for it (`crate::host`, `Shadow::nothing_new`), and the ends of a range,
/// pages the range holds in part, are not copied again at every refresh
/// (`Shadow::copy_stale`).
///
/// A frame asked about view memory some 1,500 times, for nearly all of it
/// to hear that nothing was written, on up to seven threads at once, each
/// asking under the guards' one lock and behind [`ASKING`]'s: 94 ms a frame
/// of all threads' time (run record-1), most of it waiting.
pub(crate) fn light() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_LIGHT_REFRESH").is_none_or(|v| v != "0"))
}

/// A bit per block of the address space, in pieces made when first needed
/// and never let go.
struct Bits([std::sync::atomic::AtomicPtr<BitsPiece>; Bits::PIECES]);

/// The bits of 4 GiB.
type BitsPiece = [std::sync::atomic::AtomicU64; Bits::WORDS];

impl Bits {
    const WORDS: usize = 1 << 10;
    /// 128 TiB, what a process has.
    const PIECES: usize = 1 << 15;

    const fn new() -> Bits {
        Bits([const { std::sync::atomic::AtomicPtr::new(std::ptr::null_mut()) }; Bits::PIECES])
    }

    fn piece(&self, word: usize) -> Option<&BitsPiece> {
        let piece = self.0.get(word / Bits::WORDS)?.load(std::sync::atomic::Ordering::Acquire);
        // SAFETY: null, or a piece made by `set`, which is never freed.
        unsafe { piece.as_ref() }
    }

    fn set(&self, block: usize) {
        self.claim(block);
    }

    /// [`Bits::set`]; whether it was not set before (of threads setting it
    /// at once, one alone gets `true`: one `fetch_or` decides).
    fn claim(&self, block: usize) -> bool {
        use std::sync::atomic::Ordering::{AcqRel, Acquire, SeqCst};
        let word = block / 64;
        let Some(place) = self.0.get(word / Bits::WORDS) else {
            return false;
        };
        if place.load(Acquire).is_null() {
            let piece: Box<BitsPiece> = Box::new([const { std::sync::atomic::AtomicU64::new(0) }; Bits::WORDS]);
            let piece = Box::into_raw(piece);
            if place.compare_exchange(std::ptr::null_mut(), piece, AcqRel, Acquire).is_err() {
                // SAFETY: made just now, and another thread's is there.
                drop(unsafe { Box::from_raw(piece) });
            }
        }
        let bit = 1u64 << (block % 64);
        self.piece(word).is_some_and(|piece| piece[word % Bits::WORDS].fetch_or(bit, SeqCst) & bit == 0)
    }

    /// Sixty-four of them.
    fn word(&self, word: usize) -> u64 {
        self.piece(word).map_or(0, |piece| piece[word % Bits::WORDS].load(std::sync::atomic::Ordering::SeqCst))
    }

    /// Whether it was set, and is no more.
    fn take(&self, block: usize) -> bool {
        self.any(block, block + 1) && {
            let (word, bit) = (block / 64, 1 << (block % 64));
            self.piece(word)
                .is_some_and(|piece| piece[word % Bits::WORDS].fetch_and(!bit, std::sync::atomic::Ordering::SeqCst) & bit != 0)
        }
    }

    fn clear(&self, block: usize) {
        let word = block / 64;
        if let Some(piece) = self.piece(word) {
            // Ahead of the protection's change, and seen by whoever the
            // writer tells of its write.
            piece[word % Bits::WORDS].fetch_and(!(1 << (block % 64)), std::sync::atomic::Ordering::SeqCst);
        }
    }

    /// Whether a bit of `[first, last)` is set.
    fn any(&self, first: usize, last: usize) -> bool {
        let mut block = first;
        while block < last {
            let word = block / 64;
            let until = ((word + 1) * 64).min(last);
            let mask = (u64::MAX >> (64 - (until - block))) << (block % 64);
            match self.piece(word) {
                Some(piece) => {
                    if piece[word % Bits::WORDS].load(std::sync::atomic::Ordering::SeqCst) & mask != 0 {
                        return true;
                    }
                    block = until;
                }
                // None of the piece's.
                None => block = (word / Bits::WORDS + 1) * Bits::WORDS * 64,
            }
        }
        false
    }

    /// Whether the bits of all of `[first, last)` are set (not so of none).
    fn all(&self, first: usize, last: usize) -> bool {
        let mut block = first;
        while block < last {
            let word = block / 64;
            let until = ((word + 1) * 64).min(last);
            let mask = (u64::MAX >> (64 - (until - block))) << (block % 64);
            let Some(piece) = self.piece(word) else {
                return false;
            };
            if piece[word % Bits::WORDS].load(std::sync::atomic::Ordering::Acquire) & mask != mask {
                return false;
            }
            block = until;
        }
        first < last
    }

    /// Sets every bit of `[first, last)` with relaxed ordering (observational).
    fn set_range_relaxed(&self, first: usize, last: usize) {
        use std::sync::atomic::Ordering::{AcqRel, Acquire, Relaxed};
        let mut block = first;
        while block < last {
            let word = block / 64;
            let Some(place) = self.0.get(word / Bits::WORDS) else {
                break;
            };
            if place.load(Acquire).is_null() {
                let piece: Box<BitsPiece> = Box::new([const { std::sync::atomic::AtomicU64::new(0) }; Bits::WORDS]);
                let piece = Box::into_raw(piece);
                if place.compare_exchange(std::ptr::null_mut(), piece, AcqRel, Acquire).is_err() {
                    // SAFETY: allocated here and another thread installed its piece first.
                    drop(unsafe { Box::from_raw(piece) });
                }
            }
            let Some(piece) = self.piece(word) else {
                break;
            };
            let piece_end = (word / Bits::WORDS + 1).saturating_mul(Bits::WORDS * 64).min(last);
            while block < piece_end {
                let w = block / 64;
                let until = ((w + 1) * 64).min(piece_end);
                let mask = (u64::MAX >> (64 - (until - block))) << (block % 64);
                piece[w % Bits::WORDS].fetch_or(mask, Relaxed);
                block = until;
            }
        }
    }

    /// Clears every bit of `[first, last)` with relaxed ordering without
    /// allocating unallocated 4 GiB pieces.
    fn clear_range_relaxed(&self, first: usize, last: usize) {
        use std::sync::atomic::Ordering::Relaxed;
        let mut block = first;
        while block < last {
            let word = block / 64;
            let Some(piece) = self.piece(word) else {
                let next = (word / Bits::WORDS + 1).saturating_mul(Bits::WORDS * 64);
                if next <= block {
                    break;
                }
                block = next;
                continue;
            };
            let piece_end = (word / Bits::WORDS + 1).saturating_mul(Bits::WORDS * 64).min(last);
            while block < piece_end {
                let w = block / 64;
                let until = ((w + 1) * 64).min(piece_end);
                let mask = (u64::MAX >> (64 - (until - block))) << (block % 64);
                let cell = &piece[w % Bits::WORDS];
                if cell.load(Relaxed) & mask != 0 {
                    cell.fetch_and(!mask, Relaxed);
                }
                block = until;
            }
        }
    }

    /// Clears `block` with relaxed ordering; returns whether it was set.
    fn take_relaxed(&self, block: usize) -> bool {
        use std::sync::atomic::Ordering::Relaxed;
        let word = block / 64;
        let bit = 1u64 << (block % 64);
        let Some(piece) = self.piece(word) else {
            return false;
        };
        let cell = &piece[word % Bits::WORDS];
        cell.load(Relaxed) & bit != 0 && cell.fetch_and(!bit, Relaxed) & bit != 0
    }

    /// Counts bits set in `[first, last)` with relaxed ordering without
    /// allocating unallocated 4 GiB pieces.
    fn count_set_relaxed(&self, first: usize, last: usize) -> usize {
        use std::sync::atomic::Ordering::Relaxed;
        let mut count = 0usize;
        let mut block = first;
        while block < last {
            let word = block / 64;
            let Some(piece) = self.piece(word) else {
                let next = (word / Bits::WORDS + 1).saturating_mul(Bits::WORDS * 64);
                if next <= block {
                    break;
                }
                block = next;
                continue;
            };
            let piece_end = (word / Bits::WORDS + 1).saturating_mul(Bits::WORDS * 64).min(last);
            while block < piece_end {
                let w = block / 64;
                let until = ((w + 1) * 64).min(piece_end);
                let mask = (u64::MAX >> (64 - (until - block))) << (block % 64);
                count += (piece[w % Bits::WORDS].load(Relaxed) & mask).count_ones() as usize;
                block = until;
            }
        }
        count
    }

    /// Allocates the 4 GiB piece holding `block` if not yet present.
    /// Call only outside the vectored exception handler.
    fn ensure_piece(&self, block: usize) -> Option<&BitsPiece> {
        use std::sync::atomic::Ordering::{AcqRel, Acquire};
        let word = block / 64;
        let place = self.0.get(word / Bits::WORDS)?;
        if place.load(Acquire).is_null() {
            let piece: Box<BitsPiece> = Box::new([const { std::sync::atomic::AtomicU64::new(0) }; Bits::WORDS]);
            let piece = Box::into_raw(piece);
            if place.compare_exchange(std::ptr::null_mut(), piece, AcqRel, Acquire).is_err() {
                // SAFETY: allocated here and another thread installed its piece first.
                drop(unsafe { Box::from_raw(piece) });
            }
        }
        self.piece(word)
    }

    /// Sets `block` with `SeqCst` only if its 4 GiB piece is already allocated
    /// (allocation-free; safe inside the vectored exception handler).
    /// Returns whether the bit transitioned from 0 to 1.
    fn claim_existing(&self, block: usize) -> bool {
        let word = block / 64;
        let bit = 1u64 << (block % 64);
        self.piece(word)
            .is_some_and(|piece| piece[word % Bits::WORDS].fetch_or(bit, std::sync::atomic::Ordering::SeqCst) & bit == 0)
    }

    /// Sets `block` with `SeqCst` only if its 4 GiB piece is already allocated
    /// (allocation-free; safe inside the vectored exception handler).
    fn set_existing(&self, block: usize) {
        let _ = self.claim_existing(block);
    }

    /// Sixty-four bits loaded with relaxed ordering (0 if unallocated).
    fn word_relaxed(&self, word: usize) -> u64 {
        self.piece(word).map_or(0, |piece| piece[word % Bits::WORDS].load(std::sync::atomic::Ordering::Relaxed))
    }

    /// Clears every bit of `[first, last)` with `SeqCst` ordering without
    /// allocating unallocated 4 GiB pieces.
    fn clear_range_seqcst(&self, first: usize, last: usize) {
        use std::sync::atomic::Ordering::SeqCst;
        let mut block = first;
        while block < last {
            let word = block / 64;
            let Some(piece) = self.piece(word) else {
                let next = (word / Bits::WORDS + 1).saturating_mul(Bits::WORDS * 64);
                if next <= block {
                    break;
                }
                block = next;
                continue;
            };
            let piece_end = (word / Bits::WORDS + 1).saturating_mul(Bits::WORDS * 64).min(last);
            while block < piece_end {
                let w = block / 64;
                let until = ((w + 1) * 64).min(piece_end);
                let mask = (u64::MAX >> (64 - (until - block))) << (block % 64);
                let cell = &piece[w % Bits::WORDS];
                if cell.load(SeqCst) & mask != 0 {
                    cell.fetch_and(!mask, SeqCst);
                }
                block = until;
            }
        }
    }
}

// ---- Opt-in write-watch census & counterfactual card-owned skip estimator
// (`VICTORY_WATCH_CENSUS=1`, strictly default off, observational only).

#[cfg(test)]
thread_local! {
    static CENSUS_IN_TEST: std::cell::Cell<u8> = const { std::cell::Cell::new(0) };
}

victory_core::launch_var!("VICTORY_WATCH_CENSUS", "0", "Counts write-watch queries per frame by caller and memory class, and what a card-owned skip would save (1; observation only)");

/// `VICTORY_WATCH_CENSUS=1` (default off): per-frame write-watch attribution
/// by caller context and memory class, plus counterfactual card-owned skip
/// counts. Zero behavior change and a single cached check when off.
#[inline]
pub(crate) fn census_on() -> bool {
    #[cfg(test)]
    match CENSUS_IN_TEST.get() {
        1 => return false,
        2 => return true,
        _ => {}
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("VICTORY_WATCH_CENSUS").is_ok_and(|v| v.trim() == "1"))
}

/// Whether `host.rs` should report compare-flagged 64 KiB card-written pieces
/// into `watch.rs` (true when `VICTORY_WATCH_CENSUS` or `VICTORY_WATCH_SKIP_CARD`
/// is enabled; single cached check when off).
#[inline]
pub(crate) fn card_flag_tracking_on() -> bool {
    census_on() || skip_card_on()
}

/// Caller context of a `GetWriteWatch` kernel ask.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
enum AskKind {
    AskOnce = 0,
    AskAhead = 1,
    WritesSubmit = 2,
    WritesWorker = 3,
}

const ASK_KINDS: usize = 4;

thread_local! {
    /// Active outer ask scope (`AskOnce` or `AskAhead`) on this thread.
    static CENSUS_ASK_CTX: std::cell::Cell<Option<AskKind>> = const { std::cell::Cell::new(None) };
    /// Nesting depth of `Host::submit` on this thread (`submit_scope`).
    static CENSUS_SUBMIT_DEPTH: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// RAII tag marking this thread as inside the submission path for exact
/// submit-thread vs worker-thread `writes` attribution.
pub(crate) struct SubmitScope;

impl Drop for SubmitScope {
    fn drop(&mut self) {
        CENSUS_SUBMIT_DEPTH.set(CENSUS_SUBMIT_DEPTH.get().saturating_sub(1));
    }
}

/// Marks this thread as executing the submission path until dropped; returns
/// `None` with zero TLS writes when `VICTORY_WATCH_CENSUS` is off.
#[inline]
pub(crate) fn submit_scope() -> Option<SubmitScope> {
    if !census_on() {
        return None;
    }
    CENSUS_SUBMIT_DEPTH.set(CENSUS_SUBMIT_DEPTH.get() + 1);
    Some(SubmitScope)
}

/// RAII scope setting the outer caller context (`AskOnce` / `AskAhead`).
/// An outer `AskOnce` is preserved across its inner `ask_ahead` call.
struct AskScope(Option<AskKind>);

impl Drop for AskScope {
    fn drop(&mut self) {
        CENSUS_ASK_CTX.set(self.0);
    }
}

#[inline]
fn census_ask_scope(kind: AskKind) -> Option<AskScope> {
    if !census_on() {
        return None;
    }
    let prev = CENSUS_ASK_CTX.get();
    if prev.is_none() {
        CENSUS_ASK_CTX.set(Some(kind));
    }
    Some(AskScope(prev))
}

#[inline]
fn current_ask_kind() -> AskKind {
    match CENSUS_ASK_CTX.get() {
        Some(kind) => kind,
        None if CENSUS_SUBMIT_DEPTH.get() > 0 => AskKind::WritesSubmit,
        None => AskKind::WritesWorker,
    }
}

/// Observational 64 KiB block bitmaps of declared shader writes and
/// GPU-compare-flagged pieces. Never allocated while `VICTORY_WATCH_CENSUS` is
/// off; cleared on any `GetWriteWatch` dirty hit or memory free/remap.
static CARD_DECLARED: Bits = Bits::new();
static CARD_FLAGGED: Bits = Bits::new();

/// Records 64 KiB blocks declared as shader-written in `host.rs` for the
/// counterfactual card-owned skip estimator (no-op when census is off).
#[inline]
pub(crate) fn census_note_card_write(address: usize, len: usize) {
    if !census_on() || len == 0 {
        return;
    }
    CARD_DECLARED.set_range_relaxed(address / PAGE, address.saturating_add(len).div_ceil(PAGE));
}

/// Records 64 KiB blocks flagged as changed by card compare in `host.rs` for
/// the counterfactual card-owned skip estimator and/or `VICTORY_WATCH_SKIP_CARD`
/// (no-op when both switches are off).
#[inline]
pub(crate) fn census_note_card_flagged(address: usize, len: usize) {
    if len == 0 {
        return;
    }
    let census = census_on();
    let skip = skip_card_on();
    if !census && !skip {
        return;
    }
    let (first, last) = (address / PAGE, address.saturating_add(len).div_ceil(PAGE));
    if census {
        CARD_FLAGGED.set_range_relaxed(first, last);
    }
    if skip {
        CARD_CANDIDATE.set_range_relaxed(first, last);
    }
}

/// Clears counterfactual card-owned bits when title memory is freed or remapped.
#[inline]
fn census_clear_card_blocks(at: usize, len: usize) {
    if len == 0 {
        return;
    }
    let (first, last) = (at / PAGE, at.saturating_add(len).div_ceil(PAGE));
    CARD_DECLARED.clear_range_relaxed(first, last);
    CARD_FLAGGED.clear_range_relaxed(first, last);
}

struct CensusCounters {
    calls: std::sync::atomic::AtomicU64,
    asked_bytes: std::sync::atomic::AtomicU64,
    dirty_bytes: std::sync::atomic::AtomicU64,
    ns: std::sync::atomic::AtomicU64,
    refused_calls: std::sync::atomic::AtomicU64,
    refused_ns: std::sync::atomic::AtomicU64,
    by_kind_calls: [std::sync::atomic::AtomicU64; ASK_KINDS],
    by_kind_asked: [std::sync::atomic::AtomicU64; ASK_KINDS],
    by_kind_ns: [std::sync::atomic::AtomicU64; ASK_KINDS],
    by_class_bytes: [std::sync::atomic::AtomicU64; crate::memclass::COUNT],
    card_decl_skip_blocks: std::sync::atomic::AtomicU64,
    card_decl_dirty_clears: std::sync::atomic::AtomicU64,
    card_decl_own_land_blocks: std::sync::atomic::AtomicU64,
    card_flag_skip_blocks: std::sync::atomic::AtomicU64,
    card_flag_dirty_clears: std::sync::atomic::AtomicU64,
    card_flag_own_land_blocks: std::sync::atomic::AtomicU64,
}

#[derive(Default, Debug, Clone, PartialEq, Eq)]
struct CensusSnapshot {
    calls: u64,
    asked_bytes: u64,
    dirty_bytes: u64,
    ns: u64,
    refused_calls: u64,
    refused_ns: u64,
    by_kind_calls: [u64; ASK_KINDS],
    by_kind_asked: [u64; ASK_KINDS],
    by_kind_ns: [u64; ASK_KINDS],
    by_class_bytes: [u64; crate::memclass::COUNT],
    card_decl_skip_blocks: u64,
    card_decl_dirty_clears: u64,
    card_decl_own_land_blocks: u64,
    card_flag_skip_blocks: u64,
    card_flag_dirty_clears: u64,
    card_flag_own_land_blocks: u64,
}

impl CensusCounters {
    const fn new() -> Self {
        use std::sync::atomic::AtomicU64;
        Self {
            calls: AtomicU64::new(0),
            asked_bytes: AtomicU64::new(0),
            dirty_bytes: AtomicU64::new(0),
            ns: AtomicU64::new(0),
            refused_calls: AtomicU64::new(0),
            refused_ns: AtomicU64::new(0),
            by_kind_calls: [const { AtomicU64::new(0) }; ASK_KINDS],
            by_kind_asked: [const { AtomicU64::new(0) }; ASK_KINDS],
            by_kind_ns: [const { AtomicU64::new(0) }; ASK_KINDS],
            by_class_bytes: [const { AtomicU64::new(0) }; crate::memclass::COUNT],
            card_decl_skip_blocks: AtomicU64::new(0),
            card_decl_dirty_clears: AtomicU64::new(0),
            card_decl_own_land_blocks: AtomicU64::new(0),
            card_flag_skip_blocks: AtomicU64::new(0),
            card_flag_dirty_clears: AtomicU64::new(0),
            card_flag_own_land_blocks: AtomicU64::new(0),
        }
    }

    fn take(&self) -> CensusSnapshot {
        use std::sync::atomic::Ordering::Relaxed;
        CensusSnapshot {
            calls: self.calls.swap(0, Relaxed),
            asked_bytes: self.asked_bytes.swap(0, Relaxed),
            dirty_bytes: self.dirty_bytes.swap(0, Relaxed),
            ns: self.ns.swap(0, Relaxed),
            refused_calls: self.refused_calls.swap(0, Relaxed),
            refused_ns: self.refused_ns.swap(0, Relaxed),
            by_kind_calls: std::array::from_fn(|i| self.by_kind_calls[i].swap(0, Relaxed)),
            by_kind_asked: std::array::from_fn(|i| self.by_kind_asked[i].swap(0, Relaxed)),
            by_kind_ns: std::array::from_fn(|i| self.by_kind_ns[i].swap(0, Relaxed)),
            by_class_bytes: std::array::from_fn(|i| self.by_class_bytes[i].swap(0, Relaxed)),
            card_decl_skip_blocks: self.card_decl_skip_blocks.swap(0, Relaxed),
            card_decl_dirty_clears: self.card_decl_dirty_clears.swap(0, Relaxed),
            card_decl_own_land_blocks: self.card_decl_own_land_blocks.swap(0, Relaxed),
            card_flag_skip_blocks: self.card_flag_skip_blocks.swap(0, Relaxed),
            card_flag_dirty_clears: self.card_flag_dirty_clears.swap(0, Relaxed),
            card_flag_own_land_blocks: self.card_flag_own_land_blocks.swap(0, Relaxed),
        }
    }
}

static CENSUS: CensusCounters = CensusCounters::new();

fn census_record_refused(elapsed_ns: u64) {
    use std::sync::atomic::Ordering::Relaxed;
    CENSUS.refused_calls.fetch_add(1, Relaxed);
    CENSUS.refused_ns.fetch_add(elapsed_ns, Relaxed);
}

/// Whether every dirty 4 KiB subpage in `parts` of 64 KiB block `page` was
/// stamped by our own copy-back (`watch::landing`) within `[since, now]`.
#[inline]
fn census_parts_all_own_landing(page: usize, parts: u16, since: u64, now: u64) -> bool {
    if parts == 0 {
        return false;
    }
    let base = page.saturating_mul(PAGE / KERNEL_PAGE);
    (0..(PAGE / KERNEL_PAGE)).all(|i| parts & (1u16 << i) == 0 || LANDED.since(base + i, since, now))
}

fn census_record_ask(kind: AskKind, first: usize, last: usize, dirty_kernel_pages: usize, elapsed_ns: u64, pages: &[(usize, u16)]) {
    use std::sync::atomic::Ordering::Relaxed;
    let asked_bytes = (last.saturating_sub(first) as u64).saturating_mul(PAGE as u64);
    let dirty_bytes = (dirty_kernel_pages as u64).saturating_mul(KERNEL_PAGE as u64).min(asked_bytes);
    let k = kind as usize;
    CENSUS.calls.fetch_add(1, Relaxed);
    CENSUS.asked_bytes.fetch_add(asked_bytes, Relaxed);
    CENSUS.dirty_bytes.fetch_add(dirty_bytes, Relaxed);
    CENSUS.ns.fetch_add(elapsed_ns, Relaxed);
    CENSUS.by_kind_calls[k].fetch_add(1, Relaxed);
    CENSUS.by_kind_asked[k].fetch_add(asked_bytes, Relaxed);
    CENSUS.by_kind_ns[k].fetch_add(elapsed_ns, Relaxed);

    if asked_bytes != 0 {
        let start = (first as u64).saturating_mul(PAGE as u64);
        for (a, b, class) in crate::memclass::pieces(start, asked_bytes) {
            if class < crate::memclass::COUNT {
                CENSUS.by_class_bytes[class].fetch_add(b.saturating_sub(a), Relaxed);
            }
        }
    }

    // Counterfactual card-owned skip: count 64 KiB blocks marked card-owned in
    // this asked span, then clear any block where `GetWriteWatch` reported a
    // dirty 4 KiB page that was NOT stamped by our own copy-back (`LANDED`).
    // Under `UNIFIED_BACK=0` (e.g. RT), our own CPU copy-backs dirty Windows'
    // write-watch bits; keeping card ownership on those blocks (and reporting
    // `own_land` separately) prevents our landings from masquerading as title
    // CPU writes. Strictly observational; never skips real asks.
    let decl_marked = CARD_DECLARED.count_set_relaxed(first, last) as u64;
    let flag_marked = CARD_FLAGGED.count_set_relaxed(first, last) as u64;
    let (mut decl_clears, mut flag_clears) = (0u64, 0u64);
    let (mut decl_own_land, mut flag_own_land) = (0u64, 0u64);
    if !pages.is_empty() && (decl_marked != 0 || flag_marked != 0) {
        let now = crate::frame::current();
        let since = now.saturating_sub(2);
        for &(page, parts) in pages {
            if census_parts_all_own_landing(page, parts, since, now) {
                if CARD_DECLARED.count_set_relaxed(page, page + 1) != 0 {
                    decl_own_land += 1;
                }
                if CARD_FLAGGED.count_set_relaxed(page, page + 1) != 0 {
                    flag_own_land += 1;
                }
            } else {
                if CARD_DECLARED.take_relaxed(page) {
                    decl_clears += 1;
                }
                if CARD_FLAGGED.take_relaxed(page) {
                    flag_clears += 1;
                }
            }
        }
    }
    let decl_skip = decl_marked.saturating_sub(decl_clears);
    let flag_skip = flag_marked.saturating_sub(flag_clears);
    if decl_skip != 0 {
        CENSUS.card_decl_skip_blocks.fetch_add(decl_skip, Relaxed);
    }
    if decl_clears != 0 {
        CENSUS.card_decl_dirty_clears.fetch_add(decl_clears, Relaxed);
    }
    if decl_own_land != 0 {
        CENSUS.card_decl_own_land_blocks.fetch_add(decl_own_land, Relaxed);
    }
    if flag_skip != 0 {
        CENSUS.card_flag_skip_blocks.fetch_add(flag_skip, Relaxed);
    }
    if flag_clears != 0 {
        CENSUS.card_flag_dirty_clears.fetch_add(flag_clears, Relaxed);
    }
    if flag_own_land != 0 {
        CENSUS.card_flag_own_land_blocks.fetch_add(flag_own_land, Relaxed);
    }
}

fn format_census_line(s: &CensusSnapshot, frames: f64) -> String {
    const MIB: f64 = (1024 * 1024) as f64;
    let frames = frames.max(1.0);
    let per = |n: u64| n as f64 / frames;
    let asked_mib = per(s.asked_bytes) / MIB;
    let dirty_mib = per(s.dirty_bytes) / MIB;
    let unchanged_pct = if s.asked_bytes > 0 {
        100.0 * (1.0 - (s.dirty_bytes as f64 / s.asked_bytes as f64).min(1.0))
    } else {
        0.0
    };
    let kind_part = |k: AskKind| {
        let i = k as usize;
        format!("({:.1}, {:.1} MiB, {:.0} us)", per(s.by_kind_calls[i]), per(s.by_kind_asked[i]) / MIB, per(s.by_kind_ns[i]) / 1e3)
    };
    let class_mib = |c: usize| per(s.by_class_bytes[c]) / MIB;
    let decl_bytes = s.card_decl_skip_blocks.saturating_mul(PAGE as u64);
    let flag_bytes = s.card_flag_skip_blocks.saturating_mul(PAGE as u64);
    let pct = |bytes: u64| {
        if s.asked_bytes > 0 { 100.0 * (bytes as f64 / s.asked_bytes as f64).min(1.0) } else { 0.0 }
    };
    format!(
        "watch_census: per frame: calls={:.1} asked={asked_mib:.1} MiB dirty={dirty_mib:.2} MiB unchanged={unchanged_pct:.2}% \
         time={:.0} us (refused {:.1} calls {:.0} us) | by_caller: ask_once={} ask_ahead={} writes_submit={} writes_worker={} \
         | by_class_mib: gpu-ro={:.1} wc={:.1} coherent={:.1} noncoherent={:.1} cpu-only={:.1} uncached={:.1} unknown={:.1} \
         | card_skip: decl={:.1} MiB ({:.1}%, clears={:.1}, own_land={:.1}) flag={:.1} MiB ({:.1}%, clears={:.1}, own_land={:.1})",
        per(s.calls),
        per(s.ns) / 1e3,
        per(s.refused_calls),
        per(s.refused_ns) / 1e3,
        kind_part(AskKind::AskOnce),
        kind_part(AskKind::AskAhead),
        kind_part(AskKind::WritesSubmit),
        kind_part(AskKind::WritesWorker),
        class_mib(crate::memclass::GPU_RO),
        class_mib(crate::memclass::WC),
        class_mib(crate::memclass::COHERENT),
        class_mib(crate::memclass::NONCOHERENT),
        class_mib(crate::memclass::CPU_ONLY),
        class_mib(crate::memclass::UNCACHED),
        class_mib(crate::memclass::UNKNOWN),
        per(decl_bytes) / MIB,
        pct(decl_bytes),
        per(s.card_decl_dirty_clears),
        per(s.card_decl_own_land_blocks),
        per(flag_bytes) / MIB,
        pct(flag_bytes),
        per(s.card_flag_dirty_clears),
        per(s.card_flag_own_land_blocks),
    )
}

/// For the host's frame-rate line: drains the per-frame write-watch census
/// and/or card-skip telemetry counters and formats the summary line(s);
/// `None` when both `VICTORY_WATCH_CENSUS` and `VICTORY_WATCH_SKIP_CARD` are off.
pub(crate) fn census_line(frames: f64) -> Option<String> {
    let census = census_on();
    let skip = skip_card_on();
    match (census, skip) {
        (true, true) => {
            let skip_line = format_skip_card_line(&SKIP_CARD.take(), frames);
            tracing::info!(target: "victory_gpu::host", "{skip_line}");
            Some(format_census_line(&CENSUS.take(), frames))
        }
        (true, false) => Some(format_census_line(&CENSUS.take(), frames)),
        (false, true) => Some(format_skip_card_line(&SKIP_CARD.take(), frames)),
        (false, false) => None,
    }
}

// ---- Opt-in VEH-guarded card-owned 64 KiB write-watch sub-range punching
// (`VICTORY_WATCH_SKIP_CARD=1`, strictly default off).
//
// Targets write-watched private read-write memory (`MEM_PRIVATE`,
// `PAGE_READWRITE`, disjoint from view-memory `GUARDS` and `OWNED`) that GPU
// compare confirmed card-written (`census_note_card_flagged`) and that has
// stayed quiet (no recent `LANDED` copy-back and not in CPU-write cooldown).
//
// Safety contract (zero silently dropped CPU writes):
// 1. A 64 KiB block is never punched out of `GetWriteWatch` until:
//    (a) `VirtualQuery` confirms the entire 64 KiB block lies inside a single
//        `MEM_COMMIT | MEM_PRIVATE | PAGE_READWRITE` region (never `MEM_MAPPED`,
//        `MEM_IMAGE`, executable, `PAGE_NOACCESS`, `PAGE_GUARD`, or WC/NC),
//    (b) `VirtualProtect(..., PAGE_READONLY, &mut old)` succeeds with
//        `old == PAGE_READWRITE` (else `old` is restored and the block is
//        blacklisted),
//    (c) a draining `GetWriteWatch(WRITE_WATCH_FLAG_RESET)` on that block
//        succeeds and returns zero dirty pages (if any write raced before the
//        TLB shootdown, the block is restored to `PAGE_READWRITE`, left
//        unguarded, and its drained dirty pages are returned to the caller to
//        note in `JOURNAL`/`EPOCHS`).
// 2. While `PAGE_READONLY` is in effect, at least one of `CARD_ARMING`,
//    `CARD_GUARDED`, or `CARD_OPENING` is set (`SeqCst` handoff order) and
//    `CARD_ACTIVE_N > 0`.
// 3. The VEH handler (`card_handle_write_fault`) is 100% lock-free and
//    allocation-free (all metadata pieces are pre-allocated before arming):
//    it clears `CARD_GUARDED`, restores `PAGE_READWRITE`, sets cooldown, and
//    records the exact faulted 4 KiB subpage in lock-free `CARD_META` +
//    `CARD_FAULTED` + `CARD_FAULT_QUEUE`.
// 4. Non-VEH entry points drain pending faults into `JOURNAL`/`EPOCHS` under
//    `CARD_DRAIN_LOCK` (outermost, never nested under `JOURNAL`/`GUARDS`/`ASKING`),
//    keeping `CARD_FAULTED_N > 0` until all notes are visible.
// 5. Our own writes (`writing`, `landing`, `kernel_writing`, `title_memory_written`)
//    and memory lifecycle changes (`title_memory_{freed,unmapping,remapped,allocated}`,
//    `own`) proactively unarm overlapping blocks and wait for any in-flight
//    arming/opening to complete before proceeding.

/// Default minimum contiguous guarded 64 KiB blocks before punching a sub-range
/// out of a larger `GetWriteWatch` span (16 blocks = 1 MiB).
const SKIP_CARD_DEFAULT_MIN_BLOCKS: usize = 16;
/// Default quiet frames without `LANDED` before arming a card-flagged block.
const SKIP_CARD_DEFAULT_QUIET_FRAMES: u64 = 4;
/// Default cooldown frames after a title CPU write before re-arming a block.
const SKIP_CARD_DEFAULT_COOLDOWN: u64 = 60;
/// Maximum blocks armed per `ask_once` / `ask_ahead` submission so arming
/// amortizes without stalling a frame.
const SKIP_CARD_ARM_CAP: usize = 64;
/// Maximum blocks armed per standalone `writes_with` call.
const SKIP_CARD_WRITES_ARM_CAP: usize = 16;

#[cfg(test)]
thread_local! {
    /// Test override for `skip_card_on()`: 0 = env, 1 = off, 2 = on.
    static SKIP_CARD_IN_TEST: std::cell::Cell<u8> = const { std::cell::Cell::new(0) };
    static SKIP_CARD_MIN_BLOCKS_IN_TEST: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
    static SKIP_CARD_QUIET_FRAMES_IN_TEST: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
    static SKIP_CARD_COOLDOWN_IN_TEST: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}

victory_core::launch_var!("VICTORY_WATCH_SKIP_CARD", "0", "Write-watch queries leave out runs of quiet 64 KiB blocks whose bytes the card owns, guarded against title writes (1; not with the reader probe)");
victory_core::launch_var!("VICTORY_WATCH_SKIP_CARD_MIN_BLOCKS", "16", "VICTORY_WATCH_SKIP_CARD: the fewest 64 KiB blocks in a run left out");
victory_core::launch_var!("VICTORY_WATCH_SKIP_CARD_QUIET_FRAMES", "4", "VICTORY_WATCH_SKIP_CARD: frames a block must go without a title write before it is left out");
victory_core::launch_var!("VICTORY_WATCH_SKIP_CARD_COOLDOWN", "60", "VICTORY_WATCH_SKIP_CARD: frames a block the title wrote is not left out again");

/// `VICTORY_WATCH_SKIP_CARD=1` (default off): VEH-guarded 64 KiB card-owned
/// write-watch sub-range punching. Single cached check when off.
#[inline]
pub(crate) fn skip_card_on() -> bool {
    #[cfg(test)]
    match SKIP_CARD_IN_TEST.get() {
        1 => return false,
        2 => return true,
        _ => {}
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var("VICTORY_WATCH_SKIP_CARD").is_ok_and(|v| v.trim() == "1")
            && std::env::var_os("VICTORY_READER_PROBE_LEN").is_none()
    })
}

/// `VICTORY_WATCH_SKIP_CARD_MIN_BLOCKS` (default 16 = 1 MiB).
#[inline]
fn skip_card_min_blocks() -> usize {
    #[cfg(test)]
    if let Some(v) = SKIP_CARD_MIN_BLOCKS_IN_TEST.get() {
        return v.max(1);
    }
    static VAL: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *VAL.get_or_init(|| {
        std::env::var("VICTORY_WATCH_SKIP_CARD_MIN_BLOCKS")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .map_or(SKIP_CARD_DEFAULT_MIN_BLOCKS, |n| n.max(1))
    })
}

/// `VICTORY_WATCH_SKIP_CARD_QUIET_FRAMES` (default 4).
#[inline]
fn skip_card_quiet_frames() -> u64 {
    #[cfg(test)]
    if let Some(v) = SKIP_CARD_QUIET_FRAMES_IN_TEST.get() {
        return v;
    }
    static VAL: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *VAL.get_or_init(|| {
        std::env::var("VICTORY_WATCH_SKIP_CARD_QUIET_FRAMES")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(SKIP_CARD_DEFAULT_QUIET_FRAMES)
    })
}

/// `VICTORY_WATCH_SKIP_CARD_COOLDOWN` (default 60).
#[inline]
fn skip_card_cooldown() -> u64 {
    #[cfg(test)]
    if let Some(v) = SKIP_CARD_COOLDOWN_IN_TEST.get() {
        return v;
    }
    static VAL: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *VAL.get_or_init(|| {
        std::env::var("VICTORY_WATCH_SKIP_CARD_COOLDOWN")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(SKIP_CARD_DEFAULT_COOLDOWN)
    })
}

/// Blocks per 4 GiB metadata piece (65,536 × 64 KiB).
const CARD_META_BLOCKS: usize = Bits::WORDS * 64;

/// Per-block atomic metadata for one 4 GiB address window, heap-allocated
/// zeroed on demand outside VEH and never freed.
struct CardMetaPiece {
    /// Frame number until which arming is suppressed (`0`: no cooldown).
    cooldown_until: [std::sync::atomic::AtomicU64; CARD_META_BLOCKS],
    /// Pending 4 KiB subpage dirty bitmask recorded by VEH before drain.
    fault_parts: [std::sync::atomic::AtomicU16; CARD_META_BLOCKS],
}

struct CardMeta([std::sync::atomic::AtomicPtr<CardMetaPiece>; Bits::PIECES]);

impl CardMeta {
    const fn new() -> Self {
        Self([const { std::sync::atomic::AtomicPtr::new(std::ptr::null_mut()) }; Bits::PIECES])
    }

    #[inline]
    fn piece(&self, block: usize) -> Option<&CardMetaPiece> {
        let p = self.0.get(block / CARD_META_BLOCKS)?.load(std::sync::atomic::Ordering::Acquire);
        // SAFETY: null, or a piece allocated by `ensure_piece`, which is never freed.
        unsafe { p.as_ref() }
    }

    /// Allocates the 4 GiB piece holding `block` if not yet present and records
    /// its index in `CARD_META_PIECES`. Call only outside VEH.
    fn ensure_piece(&self, block: usize) -> Option<&CardMetaPiece> {
        use std::sync::atomic::Ordering::{AcqRel, Acquire};
        let piece_idx = block / CARD_META_BLOCKS;
        let place = self.0.get(piece_idx)?;
        let cur = place.load(Acquire);
        if !cur.is_null() {
            // SAFETY: allocated piece, never freed.
            return unsafe { cur.as_ref() };
        }
        let layout = std::alloc::Layout::new::<CardMetaPiece>();
        // SAFETY: `CardMetaPiece` contains only `AtomicU64` and `AtomicU16`,
        // for which all-zero bit patterns are valid; layout size is non-zero.
        let raw = unsafe { std::alloc::alloc_zeroed(layout) }.cast::<CardMetaPiece>();
        if raw.is_null() {
            std::alloc::handle_alloc_error(layout);
        }
        match place.compare_exchange(std::ptr::null_mut(), raw, AcqRel, Acquire) {
            Ok(_) => {
                CARD_META_PIECES.lock().unwrap_or_else(|e| e.into_inner()).push(piece_idx);
                // SAFETY: just installed into `place`, never freed.
                unsafe { raw.as_ref() }
            }
            Err(existing) => {
                // SAFETY: allocated above with `layout` and never shared.
                unsafe { std::alloc::dealloc(raw.cast(), layout) };
                // SAFETY: installed by another thread, never freed.
                unsafe { existing.as_ref() }
            }
        }
    }
}

/// Per-block atomic cooldown and pending VEH fault subpage masks (zero memory
/// allocated while `VICTORY_WATCH_SKIP_CARD` is off).
static CARD_META: CardMeta = CardMeta::new();
/// Piece indices installed in `CARD_META` (bounded overflow-scan list).
static CARD_META_PIECES: Mutex<Vec<usize>> = Mutex::new(Vec::new());

/// Compare-flagged candidate 64 KiB blocks eligible for quiet-block arming.
static CARD_CANDIDATE: Bits = Bits::new();
/// Blocks permanently ineligible until freed/remapped (non-RW, non-private,
/// non-write-watch, executable, guard, or special cache attribute).
static CARD_BLACKLIST: Bits = Bits::new();
/// Blocks currently `PAGE_READONLY` by card-skip, drained clean, and safe to
/// punch out of `GetWriteWatch`.
static CARD_GUARDED: Bits = Bits::new();
/// Blocks currently mid-arming (`VirtualProtect(RO)` + drain `GetWriteWatch`).
static CARD_ARMING: Bits = Bits::new();
/// Set when VEH, `writing`, `kernel_writing`, or memory invalidation collides
/// with an in-flight `CARD_ARMING` block.
static CARD_DISTURBED: Bits = Bits::new();
/// Blocks currently mid-unarming (`VirtualProtect(RW)`).
static CARD_OPENING: Bits = Bits::new();
/// Blocks with pending VEH write faults awaiting drain into `JOURNAL`/`EPOCHS`.
static CARD_FAULTED: Bits = Bits::new();

/// Exact count of blocks currently in `CARD_GUARDED` (for `guarded_mib` and
/// fast-path skip).
static CARD_GUARDED_N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
/// Upper bound on blocks in `CARD_GUARDED | CARD_ARMING | CARD_OPENING`
/// (strictly `>= 1` whenever any card-skip block is `PAGE_READONLY`; `0` makes
/// VEH and `writing`/`title_memory_*` a single atomic load).
static CARD_ACTIVE_N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
/// Pending VEH faults awaiting or currently completing drain into `JOURNAL`/`EPOCHS`.
static CARD_FAULTED_N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Lock-free queue of faulted blocks (`block + 1`, `0` = empty) for O(1) drain.
static CARD_FAULT_QUEUE: [std::sync::atomic::AtomicUsize; 256] =
    [const { std::sync::atomic::AtomicUsize::new(0) }; 256];
static CARD_FAULT_QUEUE_NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static CARD_FAULT_OVERFLOW: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// Serializes non-VEH drain into `JOURNAL`/`EPOCHS` so no reader observes
/// `CARD_FAULTED_N == 0` before a fault's note is visible. Outermost lock
/// (never taken inside VEH or under `JOURNAL`/`GUARDS`/`ASKING`).
static CARD_DRAIN_LOCK: Mutex<()> = Mutex::new(());

/// Active `kernel_writing` ranges that must not be armed by card-skip.
/// Leaf mutex (never taken inside VEH).
static CARD_KERNEL: Mutex<Vec<(usize, usize)>> = Mutex::new(Vec::new());
static CARD_KERNEL_N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

struct SkipCardCounters {
    kernel_asked_bytes: std::sync::atomic::AtomicU64,
    punched_blocks: std::sync::atomic::AtomicU64,
    arms: std::sync::atomic::AtomicU64,
    unarms_writing: std::sync::atomic::AtomicU64,
    veh_faults: std::sync::atomic::AtomicU64,
    cooldown_skips: std::sync::atomic::AtomicU64,
    bad_prot_skips: std::sync::atomic::AtomicU64,
}

#[derive(Default, Debug, Clone, PartialEq, Eq)]
struct SkipCardSnapshot {
    guarded_blocks: usize,
    kernel_asked_bytes: u64,
    punched_blocks: u64,
    arms: u64,
    unarms_writing: u64,
    veh_faults: u64,
    cooldown_skips: u64,
    bad_prot_skips: u64,
}

impl SkipCardCounters {
    const fn new() -> Self {
        use std::sync::atomic::AtomicU64;
        Self {
            kernel_asked_bytes: AtomicU64::new(0),
            punched_blocks: AtomicU64::new(0),
            arms: AtomicU64::new(0),
            unarms_writing: AtomicU64::new(0),
            veh_faults: AtomicU64::new(0),
            cooldown_skips: AtomicU64::new(0),
            bad_prot_skips: AtomicU64::new(0),
        }
    }

    fn take(&self) -> SkipCardSnapshot {
        use std::sync::atomic::Ordering::Relaxed;
        SkipCardSnapshot {
            guarded_blocks: CARD_GUARDED_N.load(Relaxed),
            kernel_asked_bytes: self.kernel_asked_bytes.swap(0, Relaxed),
            punched_blocks: self.punched_blocks.swap(0, Relaxed),
            arms: self.arms.swap(0, Relaxed),
            unarms_writing: self.unarms_writing.swap(0, Relaxed),
            veh_faults: self.veh_faults.swap(0, Relaxed),
            cooldown_skips: self.cooldown_skips.swap(0, Relaxed),
            bad_prot_skips: self.bad_prot_skips.swap(0, Relaxed),
        }
    }
}

static SKIP_CARD: SkipCardCounters = SkipCardCounters::new();

fn format_skip_card_line(s: &SkipCardSnapshot, frames: f64) -> String {
    const MIB: f64 = (1024 * 1024) as f64;
    let frames = frames.max(1.0);
    let per = |n: u64| n as f64 / frames;
    let guarded_mib = (s.guarded_blocks as u64).saturating_mul(PAGE as u64) as f64 / MIB;
    let punched_bytes = s.punched_blocks.saturating_mul(PAGE as u64);
    let punched_mib = per(punched_bytes) / MIB;
    let total_asked = s.kernel_asked_bytes.saturating_add(punched_bytes);
    let punched_pct = if total_asked > 0 {
        100.0 * (punched_bytes as f64 / total_asked as f64).min(1.0)
    } else {
        0.0
    };
    format!(
        "watch_skip_card: guarded_mib={guarded_mib:.1} | per frame: punched_mib={punched_mib:.1} ({punched_pct:.1}% of asked) \
         arms={:.1} unarms_writing={:.1} veh_faults={:.1} cooldown_skips={:.1} bad_prot_skips={:.1}",
        per(s.arms),
        per(s.unarms_writing),
        per(s.veh_faults),
        per(s.cooldown_skips),
        per(s.bad_prot_skips),
    )
}

thread_local! {
    /// Remaining arm budget for the active `ask_once` / `ask_ahead` submission
    /// on this thread (`None` outside a submission ask).
    static CARD_ARM_BUDGET: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

/// RAII scope establishing an amortized per-submission arm cap (preserving an
/// outer `ask_once` budget across its inner `ask_ahead` and `ask_rest`).
struct CardArmBudgetScope(Option<usize>);

impl Drop for CardArmBudgetScope {
    fn drop(&mut self) {
        CARD_ARM_BUDGET.set(self.0);
    }
}

#[inline]
fn card_arm_budget_scope(cap: usize) -> Option<CardArmBudgetScope> {
    if !skip_card_on() {
        return None;
    }
    let prev = CARD_ARM_BUDGET.get();
    if prev.is_none() {
        CARD_ARM_BUDGET.set(Some(cap));
    }
    Some(CardArmBudgetScope(prev))
}

#[inline]
fn card_claim_arming(block: usize) -> bool {
    use std::sync::atomic::Ordering::SeqCst;
    CARD_ACTIVE_N.fetch_add(1, SeqCst);
    if CARD_ARMING.claim(block) {
        true
    } else {
        CARD_ACTIVE_N.fetch_sub(1, SeqCst);
        false
    }
}

#[inline]
fn card_release_arming(block: usize) {
    use std::sync::atomic::Ordering::SeqCst;
    if CARD_ARMING.take(block) {
        CARD_ACTIVE_N.fetch_sub(1, SeqCst);
    }
}

#[inline]
fn card_claim_guarded(block: usize) -> bool {
    use std::sync::atomic::Ordering::SeqCst;
    CARD_ACTIVE_N.fetch_add(1, SeqCst);
    if CARD_GUARDED.claim(block) {
        CARD_GUARDED_N.fetch_add(1, SeqCst);
        true
    } else {
        CARD_ACTIVE_N.fetch_sub(1, SeqCst);
        false
    }
}

#[inline]
fn card_take_guarded(block: usize) -> bool {
    use std::sync::atomic::Ordering::SeqCst;
    if CARD_GUARDED.take(block) {
        CARD_GUARDED_N.fetch_sub(1, SeqCst);
        CARD_ACTIVE_N.fetch_sub(1, SeqCst);
        true
    } else {
        false
    }
}

#[inline]
fn card_claim_opening(block: usize) -> bool {
    use std::sync::atomic::Ordering::SeqCst;
    CARD_ACTIVE_N.fetch_add(1, SeqCst);
    if CARD_OPENING.claim(block) {
        true
    } else {
        CARD_ACTIVE_N.fetch_sub(1, SeqCst);
        false
    }
}

#[inline]
fn card_claim_opening_existing(block: usize) -> bool {
    use std::sync::atomic::Ordering::SeqCst;
    CARD_ACTIVE_N.fetch_add(1, SeqCst);
    if CARD_OPENING.claim_existing(block) {
        true
    } else {
        CARD_ACTIVE_N.fetch_sub(1, SeqCst);
        false
    }
}

#[inline]
fn card_release_opening(block: usize) {
    use std::sync::atomic::Ordering::SeqCst;
    if CARD_OPENING.take(block) {
        CARD_ACTIVE_N.fetch_sub(1, SeqCst);
    }
}

fn card_wait_bit(bits: &Bits, block: usize) {
    let mut spins = 0u32;
    while bits.any(block, block + 1) {
        spins += 1;
        if spins < 64 {
            std::hint::spin_loop();
        } else {
            std::thread::yield_now();
        }
    }
}

#[inline]
fn card_in_cooldown(block: usize, frame: u64) -> bool {
    let Some(meta) = CARD_META.piece(block) else {
        return false;
    };
    let until = meta.cooldown_until[block % CARD_META_BLOCKS].load(std::sync::atomic::Ordering::Relaxed);
    until != 0 && frame < until
}

#[inline]
fn card_set_cooldown(block: usize, until: u64) {
    if until == 0 {
        return;
    }
    if let Some(meta) = CARD_META.ensure_piece(block) {
        meta.cooldown_until[block % CARD_META_BLOCKS].fetch_max(until, std::sync::atomic::Ordering::Relaxed);
    }
}

/// VEH-safe cooldown update (never allocates).
#[inline]
fn card_set_cooldown_existing(block: usize, until: u64) {
    if until == 0 {
        return;
    }
    if let Some(meta) = CARD_META.piece(block) {
        meta.cooldown_until[block % CARD_META_BLOCKS].fetch_max(until, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Whether any 4 KiB subpage of 64 KiB `block` was stamped by `watch::landing`
/// within the last `quiet_frames` frames.
#[inline]
fn card_landed_lately(block: usize, frame: u64, quiet_frames: u64) -> bool {
    if quiet_frames == 0 {
        return false;
    }
    let since = frame.saturating_sub(quiet_frames.saturating_sub(1));
    let base = block.saturating_mul(PARTS);
    (0..PARTS).any(|i| LANDED.since(base + i, since, frame))
}

#[inline]
fn card_kernel_active(block: usize) -> bool {
    if CARD_KERNEL_N.load(std::sync::atomic::Ordering::Acquire) == 0 {
        return false;
    }
    let k = CARD_KERNEL.lock().unwrap_or_else(|e| e.into_inner());
    k.iter().any(|&(a, b)| (a..b).contains(&block))
}

fn card_kernel_enter(first: usize, last: usize) {
    use std::sync::atomic::Ordering::{Acquire, SeqCst};
    if first >= last || (!skip_card_on() && CARD_ACTIVE_N.load(Acquire) == 0) {
        return;
    }
    {
        let mut k = CARD_KERNEL.lock().unwrap_or_else(|e| e.into_inner());
        k.push((first, last));
        CARD_KERNEL_N.fetch_add(1, SeqCst);
    }
    card_unarm_range(first * PAGE, (last - first) * PAGE, true, false);
}

fn card_kernel_leave(first: usize, last: usize) {
    use std::sync::atomic::Ordering::{Acquire, SeqCst};
    if first >= last || CARD_KERNEL_N.load(Acquire) == 0 {
        return;
    }
    let mut k = CARD_KERNEL.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(i) = k.iter().position(|&r| r == (first, last)) {
        k.swap_remove(i);
        CARD_KERNEL_N.fetch_sub(1, SeqCst);
    }
}

/// Whether every 64 KiB block of `[first, last)` is currently guarded by
/// card-skip (`CARD_GUARDED`). Fast single-load false when no blocks are guarded.
#[inline]
fn card_all_guarded(first: usize, last: usize) -> bool {
    first < last
        && CARD_GUARDED_N.load(std::sync::atomic::Ordering::Acquire) != 0
        && CARD_GUARDED.all(first, last)
}

/// Splits `[first, last)` around contiguous runs of `>= skip_card_min_blocks()`
/// guarded card-skip blocks (`CARD_GUARDED`), or skips the whole span when all
/// of `[first, last)` is guarded.
///
/// Returns `(unpunched_subranges, punched_blocks)`.
fn punch_card_guarded(first: usize, last: usize) -> (Vec<(usize, usize)>, usize) {
    if first >= last {
        return (Vec::new(), 0);
    }
    if !skip_card_on() || CARD_GUARDED_N.load(std::sync::atomic::Ordering::Acquire) == 0 {
        return (vec![(first, last)], 0);
    }
    if CARD_GUARDED.all(first, last) {
        return (Vec::new(), last - first);
    }
    let min_blocks = skip_card_min_blocks();
    let mut subranges: Vec<(usize, usize)> = Vec::new();
    let mut punched = 0usize;
    let mut unpunched_start = first;
    let mut run_start: Option<usize> = None;
    let mut block = first;
    while block < last {
        let word = block / 64;
        let Some(piece) = CARD_GUARDED.piece(word) else {
            if let Some(rs) = run_start.take()
                && block - rs >= min_blocks
            {
                if unpunched_start < rs {
                    subranges.push((unpunched_start, rs));
                }
                punched += block - rs;
                unpunched_start = block;
            }
            let next = (word / Bits::WORDS + 1).saturating_mul(Bits::WORDS * 64);
            if next <= block {
                break;
            }
            block = next.min(last);
            continue;
        };
        let piece_end = (word / Bits::WORDS + 1).saturating_mul(Bits::WORDS * 64).min(last);
        while block < piece_end {
            let w = block / 64;
            let until = ((w + 1) * 64).min(piece_end);
            let bits = piece[w % Bits::WORDS].load(std::sync::atomic::Ordering::Acquire);
            let low = block % 64;
            let len = until - block;
            let mask = (u64::MAX >> (64 - len)) << low;
            let relevant = bits & mask;
            if relevant == mask {
                if run_start.is_none() {
                    run_start = Some(block);
                }
                block = until;
            } else if relevant == 0 {
                if let Some(rs) = run_start.take()
                    && block - rs >= min_blocks
                {
                    if unpunched_start < rs {
                        subranges.push((unpunched_start, rs));
                    }
                    punched += block - rs;
                    unpunched_start = block;
                }
                block = until;
            } else {
                let mut pos = block;
                while pos < until {
                    let bit_idx = pos % 64;
                    if (bits >> bit_idx) & 1 != 0 {
                        if run_start.is_none() {
                            run_start = Some(pos);
                        }
                        let ones = (!(bits >> bit_idx)).trailing_zeros() as usize;
                        pos = (pos + ones).min(until);
                    } else {
                        if let Some(rs) = run_start.take()
                            && pos - rs >= min_blocks
                        {
                            if unpunched_start < rs {
                                subranges.push((unpunched_start, rs));
                            }
                            punched += pos - rs;
                            unpunched_start = pos;
                        }
                        let zeros = (bits >> bit_idx).trailing_zeros() as usize;
                        pos = (pos + zeros).min(until);
                    }
                }
                block = until;
            }
        }
    }
    if let Some(rs) = run_start.take()
        && last - rs >= min_blocks
    {
        if unpunched_start < rs {
            subranges.push((unpunched_start, rs));
        }
        punched += last - rs;
        unpunched_start = last;
    }
    if unpunched_start < last {
        subranges.push((unpunched_start, last));
    }
    (subranges, punched)
}

/// Complement of sorted disjoint `subranges` inside `[first, last)`: the
/// punched runs that were skipped.
fn punched_runs_of(first: usize, last: usize, subranges: &[(usize, usize)]) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut cur = first;
    for &(a, b) in subranges {
        if cur < a {
            out.push((cur, a));
        }
        cur = b;
    }
    if cur < last {
        out.push((cur, last));
    }
    out
}

/// Restores `PAGE_READWRITE` on a card-skip block we made `PAGE_READONLY`.
/// Safe inside VEH (heap-free; `lazy::keep_ahead` only takes a slot read lock
/// when a lazy slot is active, and card-skip refuses to arm lazy-slot ranges).
fn card_restore_rw(block: usize) {
    use windows_sys::Win32::System::Memory::{PAGE_READONLY, PAGE_READWRITE, VirtualProtect};
    let mut old = 0u32;
    // SAFETY: block we previously protected from `PAGE_READWRITE` to `PAGE_READONLY`.
    let ok = unsafe { VirtualProtect((block * PAGE) as *const _, PAGE, PAGE_READWRITE, &mut old) != 0 };
    if ok && old != PAGE_READONLY && old != PAGE_READWRITE {
        // Unexpected protection appeared: restore it untouched and blacklist.
        // SAFETY: restoring the protection Windows reported.
        unsafe { VirtualProtect((block * PAGE) as *const _, PAGE, old, &mut old) };
        CARD_BLACKLIST.set_existing(block);
    }
    crate::lazy::keep_ahead(block * PAGE, PAGE);
}

/// Pushes `block` into the lock-free VEH fault queue (`false` if full).
fn card_fault_queue_push(block: usize) -> bool {
    use std::sync::atomic::Ordering::{Relaxed, SeqCst};
    let from = CARD_FAULT_QUEUE_NEXT.fetch_add(1, Relaxed);
    let val = block.saturating_add(1);
    for i in 0..CARD_FAULT_QUEUE.len() {
        let slot = &CARD_FAULT_QUEUE[(from + i) % CARD_FAULT_QUEUE.len()];
        if slot.load(Relaxed) == 0 && slot.compare_exchange(0, val, SeqCst, Relaxed).is_ok() {
            return true;
        }
    }
    false
}

/// Lock-free, allocation-free VEH fault recording for `(block, part)`.
fn card_record_fault_lockfree(block: usize, part: u16) {
    use std::sync::atomic::Ordering::SeqCst;
    let Some(meta) = CARD_META.piece(block) else {
        return;
    };
    meta.fault_parts[block % CARD_META_BLOCKS].fetch_or(part, SeqCst);
    // Increment pending count before claiming the bitmap bit so `CARD_FAULTED_N`
    // can never underflow against a concurrent drain.
    CARD_FAULTED_N.fetch_add(1, SeqCst);
    if CARD_FAULTED.claim_existing(block) {
        if !card_fault_queue_push(block) {
            CARD_FAULT_OVERFLOW.store(true, SeqCst);
        }
    } else {
        CARD_FAULTED_N.fetch_sub(1, SeqCst);
    }
}

/// VEH write-fault entry point for card-skip guarded blocks.
///
/// 100% lock-free and allocation-free: never acquires `JOURNAL`, `ASKING`,
/// `GUARDS`, or the heap allocator. Returns `true` if the fault belonged to a
/// card-skip block and execution should continue.
fn card_handle_write_fault(at: usize) -> bool {
    use std::sync::atomic::Ordering::{Acquire, Relaxed};
    if CARD_ACTIVE_N.load(Acquire) == 0 {
        return false;
    }
    let block = at / PAGE;
    // `card_restore_rw` opens the entire 64 KiB block to `PAGE_READWRITE`, so
    // subsequent writes to sibling 4 KiB subpages in the same block will not
    // fault while a standing `ask_once` (`j.ahead`) still covers `block`. Mark
    // the full block (`WHOLE`) dirty so no sibling subpage write is missed.
    let part = WHOLE;
    let until = crate::frame::current().saturating_add(skip_card_cooldown());
    loop {
        if CARD_ARMING.any(block, block + 1) {
            // An armer is mid-transition (`VirtualProtect(RO)` + 1-block drain
            // `GetWriteWatch`, no locks held): disturb it, record our faulted
            // subpage, and wait for it to finish/abort.
            CARD_DISTURBED.set_existing(block);
            card_set_cooldown_existing(block, until);
            card_record_fault_lockfree(block, part);
            card_wait_bit(&CARD_ARMING, block);
            if !CARD_GUARDED.any(block, block + 1) && !CARD_OPENING.any(block, block + 1) {
                SKIP_CARD.veh_faults.fetch_add(1, Relaxed);
                return true;
            }
            continue;
        }
        if CARD_GUARDED.any(block, block + 1) {
            if !card_claim_opening_existing(block) {
                card_set_cooldown_existing(block, until);
                card_record_fault_lockfree(block, part);
                card_wait_bit(&CARD_OPENING, block);
                SKIP_CARD.veh_faults.fetch_add(1, Relaxed);
                return true;
            }
            if !card_take_guarded(block) {
                card_release_opening(block);
                continue;
            }
            // Order: `CARD_OPENING` is held, `CARD_GUARDED` is already clear,
            // cooldown + faulted subpage are recorded before restoring RW.
            card_set_cooldown_existing(block, until);
            card_record_fault_lockfree(block, part);
            card_restore_rw(block);
            card_release_opening(block);
            SKIP_CARD.veh_faults.fetch_add(1, Relaxed);
            return true;
        }
        if CARD_OPENING.any(block, block + 1) {
            card_set_cooldown_existing(block, until);
            card_record_fault_lockfree(block, part);
            card_wait_bit(&CARD_OPENING, block);
            SKIP_CARD.veh_faults.fetch_add(1, Relaxed);
            return true;
        }
        return false;
    }
}

/// Collects one pending faulted block under `CARD_DRAIN_LOCK` (clearing
/// `CARD_FAULTED` before swapping `fault_parts`, `SeqCst` Dekker handoff).
fn card_collect_fault_block(block: usize, drained: &mut Vec<(usize, u16)>, taken: &mut usize) {
    use std::sync::atomic::Ordering::SeqCst;
    if !CARD_FAULTED.take(block) {
        return;
    }
    *taken += 1;
    let parts = CARD_META
        .piece(block)
        .map_or(WHOLE, |meta| meta.fault_parts[block % CARD_META_BLOCKS].swap(0, SeqCst));
    if parts != 0 {
        drained.push((block, parts));
    }
}

/// Drains lock-free VEH fault records into `JOURNAL` / `EPOCHS`.
///
/// Must only be called outside VEH with no `JOURNAL`, `GUARDS`, or `ASKING`
/// lock held. Keeps `CARD_FAULTED_N > 0` until all drained notes are visible in
/// `JOURNAL`/`EPOCHS`.
fn card_drain_faults() {
    use std::sync::atomic::Ordering::{Acquire, SeqCst};
    if CARD_FAULTED_N.load(Acquire) == 0 {
        return;
    }
    let _drain = CARD_DRAIN_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if CARD_FAULTED_N.load(Acquire) == 0 {
        return;
    }
    let mut drained: Vec<(usize, u16)> = Vec::new();
    let mut taken = 0usize;
    for slot in &CARD_FAULT_QUEUE {
        let v = slot.load(Acquire);
        if v != 0 && slot.compare_exchange(v, 0, SeqCst, Acquire).is_ok() {
            card_collect_fault_block(v - 1, &mut drained, &mut taken);
        }
    }
    if CARD_FAULT_OVERFLOW.swap(false, SeqCst) || CARD_FAULTED_N.load(SeqCst) > taken {
        let pieces: Vec<usize> = CARD_META_PIECES.lock().unwrap_or_else(|e| e.into_inner()).clone();
        for piece_idx in pieces {
            let base = piece_idx * CARD_META_BLOCKS;
            for w in 0..Bits::WORDS {
                let word = CARD_FAULTED.word(piece_idx * Bits::WORDS + w);
                if word == 0 {
                    continue;
                }
                for bit in BitsOf(word) {
                    card_collect_fault_block(base + w * 64 + bit, &mut drained, &mut taken);
                }
            }
        }
    }
    if !drained.is_empty() {
        epochs_start();
        let mut j = journal_mut();
        let _noting = epochs_noting(&j, drained.iter().map(|d| d.0));
        let now = next_asking();
        if j.kept {
            j.ahead_asked = now;
        }
        for &(page, parts) in &drained {
            j.note_any(page, parts, now);
        }
    }
    if taken != 0 {
        CARD_FAULTED_N.fetch_sub(taken, SeqCst);
    }
}

/// Proactively unarms a single card-skip block (restoring `PAGE_READWRITE`) and
/// waits for any in-flight arming or opening to finish.
fn card_unarm_block(block: usize, count_writing: bool, apply_cooldown: bool) {
    use std::sync::atomic::Ordering::Relaxed;
    loop {
        if CARD_ARMING.any(block, block + 1) {
            CARD_DISTURBED.set_existing(block);
            card_wait_bit(&CARD_ARMING, block);
            continue;
        }
        if !CARD_GUARDED.any(block, block + 1) {
            card_wait_bit(&CARD_OPENING, block);
            return;
        }
        if !card_claim_opening(block) {
            card_wait_bit(&CARD_OPENING, block);
            continue;
        }
        if !card_take_guarded(block) {
            card_release_opening(block);
            continue;
        }
        if count_writing {
            SKIP_CARD.unarms_writing.fetch_add(1, Relaxed);
        }
        if apply_cooldown {
            // Hold off re-arming through the current frame (and quiet window)
            // so the caller's subsequent write cannot race an immediate re-arm.
            card_set_cooldown(block, crate::frame::current().saturating_add(skip_card_quiet_frames().max(1)));
        }
        card_restore_rw(block);
        card_release_opening(block);
        return;
    }
}

/// Proactively unarms every card-skip block overlapping `[at, at + len)`.
/// When `apply_cooldown` is set, also puts any unarmed `CARD_CANDIDATE` blocks
/// in `[at, at + len)` on cooldown so a caller writing through the kernel
/// outside `kernel_writing` cannot race a fresh `card_try_arm_block`.
fn card_unarm_range(at: usize, len: usize, count_writing: bool, apply_cooldown: bool) {
    if len == 0 {
        return;
    }
    let (first, last) = (at / PAGE, at.saturating_add(len).div_ceil(PAGE));
    if apply_cooldown && skip_card_on() {
        let until = crate::frame::current().saturating_add(skip_card_quiet_frames().max(1));
        let mut block = first;
        while block < last {
            let word = block / 64;
            let Some(piece) = CARD_CANDIDATE.piece(word) else {
                let next = (word / Bits::WORDS + 1).saturating_mul(Bits::WORDS * 64);
                if next <= block {
                    break;
                }
                block = next;
                continue;
            };
            let piece_end = (word / Bits::WORDS + 1).saturating_mul(Bits::WORDS * 64).min(last);
            while block < piece_end {
                let w = block / 64;
                let until_blk = ((w + 1) * 64).min(piece_end);
                let mask = (u64::MAX >> (64 - (until_blk - block))) << (block % 64);
                let cands = piece[w % Bits::WORDS].load(std::sync::atomic::Ordering::Acquire) & mask;
                if cands != 0 {
                    for bit in BitsOf(cands) {
                        card_set_cooldown(w * 64 + bit, until);
                    }
                }
                block = until_blk;
            }
        }
    }
    if CARD_ACTIVE_N.load(std::sync::atomic::Ordering::Acquire) == 0 {
        return;
    }
    let mut block = first;
    while block < last {
        let word = block / 64;
        let g = CARD_GUARDED.piece(word);
        let a = CARD_ARMING.piece(word);
        let o = CARD_OPENING.piece(word);
        if g.is_none() && a.is_none() && o.is_none() {
            let next = (word / Bits::WORDS + 1).saturating_mul(Bits::WORDS * 64);
            if next <= block {
                break;
            }
            block = next;
            continue;
        }
        let piece_end = (word / Bits::WORDS + 1).saturating_mul(Bits::WORDS * 64).min(last);
        while block < piece_end {
            let w = block / 64;
            let until = ((w + 1) * 64).min(piece_end);
            let mask = (u64::MAX >> (64 - (until - block))) << (block % 64);
            // Forward state-machine order (`ARMING` -> `GUARDED` -> `OPENING`)
            // so an overlapping `SeqCst` handoff cannot slip between reads.
            let active = (CARD_ARMING.word(w) | CARD_GUARDED.word(w) | CARD_OPENING.word(w)) & mask;
            if active != 0 {
                for bit in BitsOf(active) {
                    card_unarm_block(w * 64 + bit, count_writing, apply_cooldown);
                }
            }
            block = until;
        }
    }
}

/// Clears all card-skip state (candidates, guards, blacklist, cooldown, pending
/// fault bits) for `[at, at + len)` when title memory is freed, unmapped,
/// remapped, allocated anew, or taken over by `watch::own`.
pub(crate) fn card_memory_invalidated(at: usize, len: usize) {
    use std::sync::atomic::Ordering::{Acquire, Relaxed};
    if len == 0 {
        return;
    }
    if !skip_card_on()
        && CARD_ACTIVE_N.load(Acquire) == 0
        && CARD_FAULTED_N.load(Acquire) == 0
    {
        return;
    }
    let (first, last) = (at / PAGE, at.saturating_add(len).div_ceil(PAGE));
    // Dekker barrier: clear candidates (`SeqCst`) before unarming/waiting so no
    // armer can start a new `VirtualProtect` after this returns.
    CARD_CANDIDATE.clear_range_seqcst(first, last);
    card_unarm_range(at, len, false, false);
    CARD_BLACKLIST.clear_range_relaxed(first, last);
    LANDED.clear_range(at, len);
    // Clear cooldowns and any pending fault bits in already-allocated pieces.
    let mut block = first;
    while block < last {
        let Some(meta) = CARD_META.piece(block) else {
            let next = (block / CARD_META_BLOCKS + 1).saturating_mul(CARD_META_BLOCKS);
            if next <= block {
                break;
            }
            block = next;
            continue;
        };
        let piece_end = (block / CARD_META_BLOCKS + 1).saturating_mul(CARD_META_BLOCKS).min(last);
        for b in block..piece_end {
            meta.cooldown_until[b % CARD_META_BLOCKS].store(0, Relaxed);
        }
        block = piece_end;
    }
    // Drain any pending VEH write faults into JOURNAL/EPOCHS rather than
    // silently discarding them (protects standing submissions & `watch::own`).
    if CARD_FAULTED_N.load(Acquire) != 0 {
        card_drain_faults();
    }
}

/// Attempts to arm a single clean, quiet, non-cooldown card-flagged 64 KiB
/// block with `PAGE_READONLY` + mandatory post-protect `GetWriteWatch` drain.
///
/// Caller MUST hold `ASKING` covering `block`. Any writes that raced before
/// `VirtualProtect` took effect are appended to `extra_written` and the block
/// is restored to `PAGE_READWRITE` and left unguarded.
///
/// Returns `true` if the block was armed (or consumed a protection probe).
fn card_try_arm_block(
    block: usize,
    frame: u64,
    quiet_frames: u64,
    cooldown: u64,
    extra_written: &mut Vec<(usize, u16)>,
) -> bool {
    use std::sync::atomic::Ordering::Relaxed;
    use windows_sys::Win32::System::Memory::{
        GetWriteWatch, MEM_COMMIT, MEM_PRIVATE, MEMORY_BASIC_INFORMATION, PAGE_READONLY, PAGE_READWRITE,
        VirtualProtect, VirtualQuery,
    };
    const WRITE_WATCH_FLAG_RESET: u32 = 1;

    let addr = block * PAGE;
    if CARD_GUARDED.any(block, block + 1)
        || CARD_BLACKLIST.any(block, block + 1)
        || CARD_OPENING.any(block, block + 1)
        || PROTECTED.any(block, block + 1)
        || PUBLISHED.any(block, block + 1)
        || owned(block, block + 1)
        || card_kernel_active(block)
        || crate::lazy::has_slot(addr, PAGE)
    {
        return false;
    }
    if card_in_cooldown(block, frame) {
        SKIP_CARD.cooldown_skips.fetch_add(1, Relaxed);
        return false;
    }
    if card_landed_lately(block, frame, quiet_frames) {
        return false;
    }

    // Ensure the VEH handler is installed before any card-skip PAGE_READONLY exists.
    if !installed() {
        install();
    }

    // Pre-allocate all 4 GiB pieces before arming so VEH is 100% allocation-free.
    if CARD_META.ensure_piece(block).is_none()
        || CARD_FAULTED.ensure_piece(block).is_none()
        || CARD_OPENING.ensure_piece(block).is_none()
        || CARD_DISTURBED.ensure_piece(block).is_none()
        || CARD_BLACKLIST.ensure_piece(block).is_none()
        || CARD_GUARDED.ensure_piece(block).is_none()
    {
        return false;
    }

    // Verify uniform `MEM_COMMIT | MEM_PRIVATE | PAGE_READWRITE` over the
    // entire 64 KiB block before touching page protection at all.
    // SAFETY: plain data filled by `VirtualQuery`.
    let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: valid out-pointer of matching size.
    let queried = unsafe { VirtualQuery(addr as *const _, &mut info, size_of_val(&info)) };
    let region_end = (info.BaseAddress as usize).saturating_add(info.RegionSize);
    if queried == 0
        || info.State != MEM_COMMIT
        || info.Type != MEM_PRIVATE
        || info.Protect != PAGE_READWRITE
        || region_end < addr.saturating_add(PAGE)
    {
        CARD_BLACKLIST.set(block);
        SKIP_CARD.bad_prot_skips.fetch_add(1, Relaxed);
        return true;
    }

    CARD_DISTURBED.clear(block);
    if !card_claim_arming(block) {
        return false;
    }
    // Re-check Dekker candidate bit and disqualifiers after claiming `CARD_ARMING`.
    if !CARD_CANDIDATE.any(block, block + 1)
        || CARD_GUARDED.any(block, block + 1)
        || CARD_BLACKLIST.any(block, block + 1)
        || CARD_OPENING.any(block, block + 1)
        || PROTECTED.any(block, block + 1)
        || PUBLISHED.any(block, block + 1)
        || owned(block, block + 1)
        || card_kernel_active(block)
        || card_in_cooldown(block, frame)
        || card_landed_lately(block, frame, quiet_frames)
        || crate::lazy::has_slot(addr, PAGE)
    {
        card_release_arming(block);
        return false;
    }

    let mut old = 0u32;
    // SAFETY: verified committed private read-write 64 KiB block above.
    let ok = unsafe { VirtualProtect(addr as *const _, PAGE, PAGE_READONLY, &mut old) != 0 };
    if !ok {
        CARD_BLACKLIST.set(block);
        SKIP_CARD.bad_prot_skips.fetch_add(1, Relaxed);
        card_release_arming(block);
        return true;
    }
    if old != PAGE_READWRITE {
        // Race changed protection away from plain `PAGE_READWRITE`: restore
        // immediately untouched and blacklist this block.
        // SAFETY: restoring the protection Windows reported.
        unsafe { VirtualProtect(addr as *const _, PAGE, old, &mut old) };
        crate::lazy::keep_ahead(addr, PAGE);
        CARD_BLACKLIST.set(block);
        SKIP_CARD.bad_prot_skips.fetch_add(1, Relaxed);
        card_release_arming(block);
        return true;
    }

    // Mandatory post-`VirtualProtect` drain: catch any CPU write that raced
    // before the TLB shootdown completed, using a 16-entry stack buffer (zero
    // allocation).
    let mut drained = [0usize; PARTS];
    let mut count = PARTS;
    let mut granularity = 0u32;
    // SAFETY: `drained` holds `PARTS` entries covering all 4 KiB subpages of `PAGE`.
    let drain_failed = unsafe {
        GetWriteWatch(
            WRITE_WATCH_FLAG_RESET,
            addr as *const _,
            PAGE,
            drained.as_mut_ptr().cast(),
            &mut count,
            &mut granularity,
        ) != 0
    };
    if drain_failed {
        card_restore_rw(block);
        CARD_BLACKLIST.set(block);
        SKIP_CARD.bad_prot_skips.fetch_add(1, Relaxed);
        card_release_arming(block);
        return true;
    }
    if count > 0 {
        let mut parts = 0u16;
        for &at in &drained[..count] {
            parts |= 1u16 << ((at % PAGE) / KERNEL_PAGE);
        }
        if parts != 0 {
            extra_written.push((block, parts));
            if !census_parts_all_own_landing(block, parts, frame.saturating_sub(2), frame) {
                card_set_cooldown(block, frame.saturating_add(cooldown));
            }
        }
        card_restore_rw(block);
        card_release_arming(block);
        return true;
    }

    // Fast abort if disturbed before handoff: restore RW while still holding
    // `CARD_ARMING` so `CARD_GUARDED` never flickers on.
    if CARD_DISTURBED.take(block)
        || !CARD_CANDIDATE.any(block, block + 1)
        || card_kernel_active(block)
        || card_in_cooldown(block, frame)
        || PROTECTED.any(block, block + 1)
    {
        card_restore_rw(block);
        card_release_arming(block);
        return true;
    }

    // Handoff `CARD_ARMING` -> `CARD_GUARDED` with `SeqCst` overlap so VEH
    // always sees at least one bit set while `PAGE_READONLY` is active.
    let claimed = card_claim_guarded(block);
    card_release_arming(block);
    if !claimed {
        return true;
    }
    if CARD_DISTURBED.take(block)
        || !CARD_CANDIDATE.any(block, block + 1)
        || card_kernel_active(block)
        || card_in_cooldown(block, frame)
        || PROTECTED.any(block, block + 1)
    {
        card_unarm_block(block, false, false);
        return true;
    }
    SKIP_CARD.arms.fetch_add(1, Relaxed);
    true
}

/// Runs after a successful `kernel_written(first, last)` while `ASKING` is held:
/// 1. Sets CPU-write cooldown on any card-candidate block that had a genuine
///    non-`LANDED` dirty page.
/// 2. Amortized-arms eligible clean, quiet, non-cooldown card-candidate blocks
///    in `[first, last)` within the active budget.
fn card_after_kernel_ask(first: usize, last: usize, pages: &mut Vec<(usize, u16)>, in_submit_batch: bool) {
    if !skip_card_on() || first >= last {
        return;
    }
    let frame = crate::frame::current();
    let cooldown = skip_card_cooldown();
    let quiet_frames = skip_card_quiet_frames();

    // 1. Cooldown any card-candidate block that received a genuine CPU write.
    if !pages.is_empty() {
        let since = frame.saturating_sub(2);
        for &(page, parts) in pages.iter() {
            if CARD_CANDIDATE.any(page, page + 1) && !census_parts_all_own_landing(page, parts, since, frame) {
                card_set_cooldown(page, frame.saturating_add(cooldown));
            }
        }
    }

    // 2. Determine remaining arm budget for this call/submission.
    let mut budget = if in_submit_batch {
        CARD_ARM_BUDGET.get().unwrap_or(SKIP_CARD_ARM_CAP)
    } else {
        CARD_ARM_BUDGET.get().unwrap_or(SKIP_CARD_WRITES_ARM_CAP)
    };
    if budget == 0 {
        return;
    }

    // Sort a copy of dirty page numbers only when `pages` is non-empty so we
    // can test cleanliness in O(log D).
    let dirty_pages: Vec<usize> = if pages.is_empty() {
        Vec::new()
    } else {
        let mut d: Vec<usize> = pages.iter().map(|p| p.0).collect();
        d.sort_unstable();
        d
    };

    let mut extra_written: Vec<(usize, u16)> = Vec::new();
    let mut block = first;
    while block < last && budget > 0 {
        let word = block / 64;
        if CARD_CANDIDATE.piece(word).is_none() {
            let next = (word / Bits::WORDS + 1).saturating_mul(Bits::WORDS * 64);
            if next <= block {
                break;
            }
            block = next;
            continue;
        }
        let piece_end = (word / Bits::WORDS + 1).saturating_mul(Bits::WORDS * 64).min(last);
        while block < piece_end && budget > 0 {
            let w = block / 64;
            let until = ((w + 1) * 64).min(piece_end);
            let mask = (u64::MAX >> (64 - (until - block))) << (block % 64);
            let eligible = CARD_CANDIDATE.word_relaxed(w)
                & !CARD_GUARDED.word_relaxed(w)
                & !CARD_BLACKLIST.word_relaxed(w)
                & mask;
            if eligible != 0 {
                for bit in BitsOf(eligible) {
                    if budget == 0 {
                        break;
                    }
                    let b = w * 64 + bit;
                    if !dirty_pages.is_empty() && dirty_pages.binary_search(&b).is_ok() {
                        continue;
                    }
                    if card_try_arm_block(b, frame, quiet_frames, cooldown, &mut extra_written) {
                        budget -= 1;
                    }
                }
            }
            block = until;
        }
    }

    if CARD_ARM_BUDGET.get().is_some() {
        CARD_ARM_BUDGET.set(Some(budget));
    }
    if !extra_written.is_empty() {
        pages.extend(extra_written);
    }
}

/// The blocks that are read-only by our hand, not written since, and of
/// which the journal holds every write from before that: for those, what
/// [`writes`] answers is in the journal, and neither the kernel, nor the
/// guards' lock, nor [`ASKING`] need be asked.
///
/// Why that is so: a block's bit is set under the guards' lock while the
/// block is clean, by the asking that made it clean, after that asking noted
/// in the journal what it found ([`publish`]). It is cleared under the same
/// lock, before the block becomes writable again ([`open`]) or is forgotten
/// ([`title_memory_remapped`]). So while the bit is set nothing can have
/// written the block through this address, and who sees the bit and looks
/// at the journal after that finds every earlier write in it. A write that
/// comes while the bit is looked at is no different from one that comes just
/// after an asking: the next asking finds the block open.
///
/// So too for the blocks of placeholders that were copied as zeros
/// (`Guards::held`): nothing can be there before the runtime maps it, and
/// it tells of that ([`title_memory_remapped`]) before the title is.
static PUBLISHED: Bits = Bits::new();

/// The blocks read-only by our hand, or about to be: set under the guards'
/// lock ahead of the protection, cleared under it when the block is open
/// again. Who finds none set has no guard to open and need not wait for the
/// lock ([`writing`]): some 700 pieces a frame are landed in memory that is
/// no view.
static PROTECTED: Bits = Bits::new();

/// The blocks the title's bytes were put in beside their guards
/// ([`put_beside`]) and that no asking has told as written since. Such a
/// block is as it was else: read-only, clean, and an asking that finds its
/// bit here takes the bit and tells it as written.
///
/// The bit is set when the bytes are in, at every view of the page, and
/// [`PUBLISHED`]'s is cleared after that. So an asking either finds the bit
/// or came before the title's thread went on from its write; and who takes
/// the bit reads the bytes after.
static BESIDE: Bits = Bits::new();

/// The blocks the kernel said are view memory (`MEM_MAPPED`, [`is_view`]),
/// noted with `VICTORY_SKIP_VIEW_ASK` on (TaynanGT/Vice-Tay#294) and
/// forgotten when the runtime changes what is there. A block is
/// allocation-sized, so a range with one of them is not one write-watched
/// reservation and the kernel refuses to be asked about it: it is not
/// asked ([`known_view`]).
static VIEWS: Bits = Bits::new();

/// Since the last frame line: write-watch askings not made for known views.
#[cfg(feature = "diagnostics")]
static VIEW_SKIPS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// [`VIEW_SKIPS`], taken.
#[cfg(feature = "diagnostics")]
pub(crate) fn view_skips() -> u64 {
    VIEW_SKIPS.swap(0, std::sync::atomic::Ordering::Relaxed)
}

/// With `VICTORY_SKIP_VIEW_ASK`: whether a block of `[first, last)` is
/// known view memory ([`VIEWS`]), which the kernel would refuse to be asked
/// about. Counted as a skip.
fn known_view(first: usize, last: usize) -> bool {
    let known = crate::perf::skip_view_ask() && VIEWS.any(first, last);
    #[cfg(feature = "diagnostics")]
    if known {
        VIEW_SKIPS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
    known
}

/// What was noted of `[first, last)` in [`VIEWS`] is forgotten (whatever
/// the switch: a note of the switch's earlier time is not kept).
fn views_forget(first: usize, last: usize) {
    if VIEWS.any(first, last) {
        (first..last).for_each(|block| VIEWS.clear(block));
    }
}

/// How much was put into a block beside its guard since it was last told as
/// written (`crate::titlewrite::MOST`), by a few bits of its number.
static PUT: [std::sync::atomic::AtomicU32; 1 << 13] = [const { std::sync::atomic::AtomicU32::new(0) }; 1 << 13];

fn put_count(block: usize) -> &'static std::sync::atomic::AtomicU32 {
    &PUT[block % PUT.len()]
}

/// Whether [`put_beside`] put it there.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Beside {
    Done,
    /// The block has had its share.
    Full,
    /// Not guarded, or there is no other way to its page, or the runtime is
    /// changing a mapping.
    Cannot,
}

/// Whether a block of `[at, at + len)` is (or is about to be) read-only by
/// our hand. `len` is not 0.
#[inline]
pub(crate) fn guards_any(at: usize, len: usize) -> bool {
    PROTECTED.any(at / BLOCK, (at.saturating_add(len) - 1) / BLOCK + 1)
}

/// The title's bytes for a guarded block, put in by `put` at our own view of
/// the same page: it is given what to add to an address of the block (as by
/// `wrapping_add`). `weight`: how much of the block's share it is.
pub(crate) fn put_beside(block: usize, weight: u32, put: impl FnOnce(usize)) -> Beside {
    use std::sync::atomic::Ordering::Relaxed;
    if !light() || !view_guard() || !PROTECTED.any(block, block + 1) {
        return Beside::Cannot;
    }
    let count = put_count(block);
    if count.load(Relaxed) + weight > crate::titlewrite::MOST {
        return Beside::Full;
    }
    // No mapping changes until all is told: a view of the page that came
    // after the look at them would not be.
    let Some(_reading) = title_memory_reading_now() else {
        return Beside::Cannot;
    };
    let Some((page, shown)) = crate::inplace::beside_page(block * BLOCK) else {
        return Beside::Cannot;
    };
    put(page.wrapping_sub(block * BLOCK));
    count.fetch_add(weight, Relaxed);
    for view in shown.iter().filter(|&&view| view != 0) {
        BESIDE.set(view / BLOCK);
    }
    for view in shown.iter().filter(|&&view| view != 0) {
        PUBLISHED.clear(view / BLOCK);
    }
    Beside::Done
}

/// A faulting store of the title's leaves `block` as it is: whether it may be
/// left out (until that has been so often, since the block was taken, that
/// the faults cost more than opening it).
pub(crate) fn nothing_put(block: usize) -> bool {
    use std::sync::atomic::Ordering::Relaxed;
    let count = put_count(block);
    count.load(Relaxed) < crate::titlewrite::MOST && count.fetch_add(1, Relaxed) < crate::titlewrite::MOST
}

/// The title is about to write block by block around `at`: as by a fault.
///
/// With [`open_unlocked_on`] (`VICTORY_OPEN_UNLOCKED`): a block guarded
/// alone is opened with no take of the guards' lock ([`open_unlocked`]); one
/// that is not (another view shows its pages, an asking is arming it, its
/// last opening outside the lock is not settled) falls back to the lock, as
/// before. Counted for the frame line ([`OPENS`]).
pub(crate) fn opened_for_writing(at: usize) {
    use std::sync::atomic::Ordering::Relaxed;
    if open_unlocked_on() {
        let block = at / BLOCK;
        match open_unlocked(block) {
            Unlocked::Opened => {
                OPENS[0].fetch_add(1, Relaxed);
                if tells_textures() {
                    tell_textures(block);
                }
                return;
            }
            Unlocked::Open => {
                OPENS[1].fetch_add(1, Relaxed);
                return;
            }
            Unlocked::Another => {
                // Writable once that is done (or guarded anew since: then
                // the write faults, as any).
                OPENS[1].fetch_add(1, Relaxed);
                wait_opening(block, block + 1);
                return;
            }
            Unlocked::Declined => {
                OPENS[3].fetch_add(1, Relaxed);
            }
        }
    }
    OPENS[2].fetch_add(1, Relaxed);
    let mut g = guards();
    if open(&mut g, at, at + 1) != 0 {
        g.opened(at / BLOCK);
        drop(g);
        if tells_textures() {
            tell_textures(at / BLOCK);
        }
    }
}

/// Whether a write of the title's that opens a guard tells the texture pass
/// (`VICTORY_GUARD_TELLS_TEXTURES=1`; off unless asked for), and the pass
/// guards the memory of the textures picked by index it uploads or finds as
/// they were ([`arm_for_textures`]).
///
/// Why: such a texture is uploaded without asking the guards
/// (`crate::texture` `once`), and then only looks at its fingerprint, at 4,
/// 12, 40, 120 and 400 frames, find that the title wrote it (its own copy,
/// with no descriptor written and nothing mapped): 26,000 times in a play of
/// 7.7 minutes (run 030601-mem5n), found a median 18 frames and up to 14,690
/// frames after the upload, the old texture on screen until then. A write of
/// the title's to guarded view memory faults once and opens the block; that
/// fault now also tells the pass, at every address the page is shown at
/// (`crate::descriptor::host::guard_told`), as [`writing`] and
/// [`kernel_writing`] tell of ours and the kernel's. The slots there are
/// looked at two frames on, from the bytes title memory holds then
/// (`crate::texture::unchanged` digests them whole), with the guard made
/// again before that read. Nothing but when they are read changes.
pub(crate) fn tells_textures() -> bool {
    #[cfg(test)]
    {
        TELLS_IN_TEST.get()
    }
    #[cfg(not(test))]
    {
        tells_textures_asked()
    }
}

/// [`tells_textures`] outside the tests: 0 off, 1 on, 2 not read yet (the
/// variable is read at the first call; the mod menu may set it since,
/// [`set_tells_textures`]). One load in the fault handler, as the
/// `OnceLock` before it.
static TELLS: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(2);

/// `VICTORY_GUARD_TELLS_TEXTURES`'s value as [`tells_textures`] takes it:
/// on only for `1`.
pub(crate) fn parse_tells_textures(value: Option<&std::ffi::OsStr>) -> bool {
    value.is_some_and(|v| v == "1")
}

/// [`TELLS`] as a switch: the variable's value until the menu sets it.
pub(crate) fn tells_textures_asked() -> bool {
    use std::sync::atomic::Ordering::Relaxed;
    match TELLS.load(Relaxed) {
        0 => false,
        1 => true,
        _ => {
            let read = u8::from(parse_tells_textures(std::env::var_os("VICTORY_GUARD_TELLS_TEXTURES").as_deref()));
            // A value the menu set meanwhile is kept.
            match TELLS.compare_exchange(2, read, Relaxed, Relaxed) {
                Ok(_) => read == 1,
                Err(now) => now == 1,
            }
        }
    }
}

/// Turns [`tells_textures`] on or off while the title runs (the mod menu).
/// Safe at any moment: the fault handler, the texture pass's arming (`draw`)
/// and the 5-second line each read it on their own, and nothing kept depends
/// on it having been the same before. Turned on, only textures uploaded or
/// looked at from then on are guarded for the pass (those before are found
/// by their fingerprint looks, as with it off); turned off, the guards the
/// pass made stay as ordinary guards (a write opens one, untold), and the
/// ranges told already are still taken by the next pass.
pub(crate) fn set_tells_textures(on: bool) {
    TELLS.store(u8::from(on), std::sync::atomic::Ordering::Relaxed);
}

#[cfg(test)]
thread_local! {
    /// [`tells_textures`], for the faults of this thread (the handler runs
    /// on the thread that faulted): off but in the tests that ask for it.
    static TELLS_IN_TEST: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Since the start ([`tells_textures`]): title writes that opened a guard and
/// were told to the texture pass; the addresses told for them (every view of
/// the page); texture spans guarded by the pass; spans found guarded already.
pub(crate) static TEXTURE_TELLS: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// The blocks told to the texture pass, by their address: for the tests.
#[cfg(test)]
static TOLD: Mutex<Vec<usize>> = Mutex::new(Vec::new());

/// Every address at which the title shows the page of the block at `at`: the
/// block's own when it is no view (or one of very many: what the title shows
/// where it has nothing, told at one view as the guards keep it).
fn told_views(at: usize, views: Vec<usize>) -> Vec<usize> {
    if views.is_empty() || views.len() > MANY_VIEWS {
        return vec![at];
    }
    views
}

/// The title wrote block `block`, whose guard opened: the placed textures in
/// its page, at every address the title shows the page at, are looked at by
/// the texture pass soon (`crate::descriptor::host::guard_told`). Not under
/// the guards' lock; it takes the views' (read) and the told ranges' lock, as
/// [`open`] and [`writing`] take theirs.
fn tell_textures(block: usize) {
    use std::sync::atomic::Ordering::Relaxed;
    let at = block * BLOCK;
    let views = told_views(at, crate::inplace::pages_of(at));
    TEXTURE_TELLS[0].fetch_add(1, Relaxed);
    TEXTURE_TELLS[1].fetch_add(views.len() as u64, Relaxed);
    for &view in &views {
        crate::descriptor::host::guard_told(view, BLOCK);
    }
    #[cfg(test)]
    TOLD.lock().unwrap_or_else(|e| e.into_inner()).extend(views);
}

/// Guards the view memory `[start, end)` of a texture the pass picked by
/// index, unless it is so already, before the pass reads it
/// ([`tells_textures`]): the title's next write to any of its blocks faults
/// and tells the pass. An asking as any refresh's ([`writes`], with no
/// standing asking taken for it), whose answer is noted for every other copy
/// as usual. Memory the kernel watches for writes (no view) is left alone:
/// nothing of it faults. Whether it asked.
pub(crate) fn arm_for_textures(start: usize, end: usize) -> bool {
    use std::sync::atomic::Ordering::Relaxed;
    if start >= end || !view_guard() || crate::inplace::pages_of(start / BLOCK * BLOCK).is_empty() {
        return false;
    }
    if published(start, end) {
        TEXTURE_TELLS[3].fetch_add(1, Relaxed);
        return false;
    }
    TEXTURE_TELLS[2].fetch_add(1, Relaxed);
    writes_with(start, end, true, false).is_some()
}

/// An asking made blocks of `pages` clean and noted them in the journal.
fn publish(pages: &[usize]) {
    let g = guards();
    for &page in pages {
        if (g.clean.contains(page) || g.held.contains(page)) && !g.arming.contains(page) {
            PUBLISHED.set(page);
            // (Put there since: whoever did clears the bit after this is
            // set, or its own bit is found here.)
            if BESIDE.any(page, page + 1) {
                PUBLISHED.clear(page);
            }
        }
    }
}

/// Whether placeholders are known for what they are (`VICTORY_KNOWN_HOLES=0`:
/// every hole is looked at at every asking, as before).
///
/// Most ranges asked about have holes, reservations the title maps its pages
/// into as it streams (231,000 regions, 1,125 of a frame's 1,530 asked view
/// ranges, run next1-1). Such a range was never known whole: each asking put
/// a question to Windows for each of its holes, under the guards' lock, and
/// 111 ms a frame of all threads' time went into waiting for that lock.
fn known_holes() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_KNOWN_HOLES").is_none_or(|v| v != "0") && light())
}

/// Whether `block` lies in a placeholder: a reservation in which pages come
/// to be only by mapping a view (or an allocation) in its place, which an
/// ordinary commit cannot do.
fn placeholder(block: usize) -> bool {
    /// `MEMORY_REGION_INFORMATION` (ntddk).
    #[repr(C)]
    #[derive(Default)]
    struct Region {
        allocation_base: usize,
        allocation_protect: u32,
        region_type: u32,
        region_size: usize,
        commit_size: usize,
        partition_id: usize,
        node_preference: usize,
    }
    #[link(name = "ntdll", kind = "raw-dylib")]
    unsafe extern "system" {
        fn NtQueryVirtualMemory(
            process: *mut std::ffi::c_void,
            at: *const std::ffi::c_void,
            class: u32,
            out: *mut std::ffi::c_void,
            len: usize,
            returned: *mut usize,
        ) -> i32;
    }
    // (Class 3 answers with the kind of memory in that word, not the flags.)
    const MEMORY_REGION_INFORMATION_EX: u32 = 7;
    const PLACEHOLDER_RESERVATION: u32 = 1 << 8;
    let mut region = Region::default();
    // SAFETY: the answer's room and its size.
    let status = unsafe {
        NtQueryVirtualMemory(
            windows_sys::Win32::System::Threading::GetCurrentProcess(),
            (block * BLOCK) as *const _,
            MEMORY_REGION_INFORMATION_EX,
            (&raw mut region).cast(),
            size_of::<Region>(),
            std::ptr::null_mut(),
        )
    };
    status >= 0 && region.region_type & PLACEHOLDER_RESERVATION != 0
}

/// The runtime gave the title memory at `[at, at + len)`, allocated or
/// committed: what was known of holes there is asked again.
pub fn title_memory_allocated(at: usize, len: usize) {
    if len != 0 {
        card_memory_invalidated(at, len);
        views_forget(at / BLOCK, at.saturating_add(len).div_ceil(BLOCK));
        // Reserved anew: no tile list of before is kept there.
        crate::tile_lists::let_go(at, at.saturating_add(len));
    }
    if len == 0 || !known_holes() {
        return;
    }
    let mut g = guards();
    let blocks: Vec<usize> = g.held.range(at / BLOCK..at.saturating_add(len).div_ceil(BLOCK)).collect();
    for block in blocks {
        g.held.remove(block);
        PUBLISHED.clear(block);
    }
}

/// Once a frame: a hundredth of the known holes are looked at, in case one
/// was filled with nobody telling ([`title_memory_allocated`],
/// [`title_memory_remapped`]), which no title we know does.
pub(crate) fn look_at_holes() {
    const PARTS: usize = 100;
    if !known_holes() {
        return;
    }
    static FROM: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let blocks: Vec<usize> = {
        let g = guards();
        let from = FROM.load(std::sync::atomic::Ordering::Relaxed);
        let part: Vec<usize> = g.held.range(from..).take(g.held.len() / PARTS + 1).collect();
        FROM.store(part.last().map_or(0, |b| b + 1), std::sync::atomic::Ordering::Relaxed);
        part
    };
    let mut until = 0;
    for block in blocks {
        if block >= until {
            until = uncommitted_end(block);
        }
        if block >= until {
            // (Or unmapped memory was mapped since the part was taken: told
            // already, and forgotten.)
            let mut g = guards();
            if g.held.remove(block) {
                PUBLISHED.clear(block);
                static SAID: std::sync::Once = std::sync::Once::new();
                SAID.call_once(|| {
                    tracing::warn!(
                        address = format_args!("{:#x}", block * BLOCK),
                        "a placeholder of the title's was filled with nobody telling (VICTORY_KNOWN_HOLES=0 asks every time)"
                    );
                });
            }
        }
    }
}

/// Whether a block of `[start, end)` is view memory read-only by our hand:
/// the kernel keeps no written pages of it and would refuse an asking.
pub(crate) fn guarded(start: usize, end: usize) -> bool {
    PROTECTED.any(start / BLOCK, end.div_ceil(BLOCK))
}

/// Whether nothing of `[start, end)` can have been written since an asking
/// noted it in the journal ([`PUBLISHED`]).
fn published(start: usize, end: usize) -> bool {
    let (first, last) = (start / BLOCK, end.div_ceil(BLOCK));
    // (In this order: who puts something in beside a guard sets the one bit,
    // then clears the other, which an asking that is publishing the block may
    // just be setting.)
    light() && PUBLISHED.all(first, last) && !BESIDE.any(first, last)
}

/// Since the last frame line: what asking about title memory was. Kernel
/// askings and the KiB they walked; view ranges answered by their bits, by
/// the guards whole clean, and block by block; blocks made read-only; blocks
/// opened by ourselves; nanoseconds waiting for the guards' lock and
/// nanoseconds of changing protections (all threads); questions to Windows
/// about holes; kernel askings refused; nanoseconds in kernel askings; the
/// 4 KiB pages they found written; nanoseconds spent in refused kernel askings.
#[cfg(feature = "diagnostics")]
static ASKS: [std::sync::atomic::AtomicU64; 14] = [const { std::sync::atomic::AtomicU64::new(0) }; 14];

#[cfg(feature = "diagnostics")]
fn tally(what: usize, n: u64) {
    ASKS[what].fetch_add(n, std::sync::atomic::Ordering::Relaxed);
}

/// [`ASKS`], taken.
#[cfg(feature = "diagnostics")]
pub(crate) fn asks() -> [u64; 14] {
    std::array::from_fn(|i| ASKS[i].swap(0, std::sync::atomic::Ordering::Relaxed))
}

/// The guards' lock, the wait for it counted.
#[track_caller]
fn guards_timed() -> Held {
    #[cfg(test)]
    TAKES.with(|n| n.set(n.get() + 1));
    #[cfg(feature = "diagnostics")]
    let started = std::time::Instant::now();
    let g = guards();
    #[cfg(feature = "diagnostics")]
    tally(7, started.elapsed().as_nanos() as u64);
    g
}

/// A set of blocks, a bit each: a fault, or a look at a range of thousands of
/// blocks, is a few words of it and no walk through a tree of every guarded
/// block there is.
struct Blocks(BTreeMap<usize, Box<[u64; Blocks::WORDS]>>);

impl Blocks {
    /// The words of 4 GiB.
    const WORDS: usize = 1 << 10;
    const IN_PIECE: usize = Blocks::WORDS * 64;

    const fn new() -> Blocks {
        Blocks(BTreeMap::new())
    }

    fn word(&self, word: usize) -> u64 {
        self.0.get(&(word / Blocks::WORDS)).map_or(0, |piece| piece[word % Blocks::WORDS])
    }

    fn contains(&self, block: usize) -> bool {
        self.word(block / 64) >> (block % 64) & 1 != 0
    }

    /// Whether it was not there.
    fn insert(&mut self, block: usize) -> bool {
        let piece = self.0.entry(block / Blocks::IN_PIECE).or_insert_with(|| Box::new([0; Blocks::WORDS]));
        let word = &mut piece[block % Blocks::IN_PIECE / 64];
        let was = *word;
        *word |= 1 << (block % 64);
        was != *word
    }

    /// Whether it was there.
    fn remove(&mut self, block: usize) -> bool {
        let Some(piece) = self.0.get_mut(&(block / Blocks::IN_PIECE)) else {
            return false;
        };
        let word = &mut piece[block % Blocks::IN_PIECE / 64];
        let was = *word;
        *word &= !(1 << (block % 64));
        was != *word
    }

    fn insert_all(&mut self, blocks: std::ops::Range<usize>) {
        for block in blocks {
            self.insert(block);
        }
    }

    /// Those of `range`, in order.
    fn range(&self, range: impl RangeBounds<usize>) -> impl Iterator<Item = usize> + '_ {
        let first = match range.start_bound() {
            Bound::Included(&first) => first,
            Bound::Excluded(&before) => before.saturating_add(1),
            Bound::Unbounded => 0,
        };
        // (Exclusive. No block's number is near the top.)
        let last = match range.end_bound() {
            Bound::Included(&last) => last.saturating_add(1),
            Bound::Excluded(&last) => last,
            Bound::Unbounded => usize::MAX,
        }
        .max(first);
        self.0.range(first / Blocks::IN_PIECE..=last / Blocks::IN_PIECE).flat_map(move |(&piece, words)| {
            let base = piece * Blocks::IN_PIECE;
            let from = first.max(base) - base;
            let to = last.min(base + Blocks::IN_PIECE).saturating_sub(base);
            let words = if from < to { &words[from / 64..to.div_ceil(64)] } else { &[][..] };
            words.iter().enumerate().flat_map(move |(k, &bits)| {
                let at = (from / 64 + k) * 64;
                BitsOf(bits & in_word(at, from, to)).map(move |bit| base + at + bit)
            })
        })
    }

    /// Whether all of `[first, last)` are in it (so of none): what
    /// `range(first..last).count() == last - first` says, a word at a time.
    fn all(&self, first: usize, last: usize) -> bool {
        let mut word = first / 64;
        while word * 64 < last {
            let mask = in_word(word * 64, first, last);
            if self.word(word) & mask != mask {
                return false;
            }
            word += 1;
        }
        true
    }

    fn len(&self) -> usize {
        self.0.values().flat_map(|piece| piece.iter()).map(|word| word.count_ones() as usize).sum()
    }
}

/// Of the 64 blocks from `at` on, those in `[from, to)`, a bit each.
fn in_word(at: usize, from: usize, to: usize) -> u64 {
    let low = from.saturating_sub(at).min(64);
    let high = to.saturating_sub(at).min(64);
    if low >= high { 0 } else { (u64::MAX >> (64 - (high - low))) << low }
}

/// The bits of a word that are set, by number.
struct BitsOf(u64);

impl Iterator for BitsOf {
    type Item = usize;
    fn next(&mut self) -> Option<usize> {
        let bit = (self.0 != 0).then(|| self.0.trailing_zeros() as usize)?;
        self.0 &= self.0 - 1;
        Some(bit)
    }
}

/// Whether a write fault opens the view that was written and leaves the
/// page's other views read-only, not clean any more
/// (`VICTORY_OPEN_ONE_VIEW=0`: opens them all, as before).
///
/// The others were opened (a change of protection each, under the guards'
/// lock, with other faults waiting) and made read-only again when the page
/// was next taken, though the title writes through one of them: 586 faults a
/// frame opened 880 blocks (run faults-1). A write through one left as it was
/// faults, and opens it.
fn open_one_view() -> bool {
    crate::toggled!("VICTORY_OPEN_ONE_VIEW")
}

/// How long a block the title has just opened by a write is left open by
/// those that take it (`VICTORY_GUARD_REST=<microseconds>`, 3,000 unless
/// given; `0`: not at all, as before).
///
/// 220 of a frame's 586 faults came within 3 ms after a refresh had taken the
/// block and made it read-only, while the title was still writing it, and
/// what a refresh takes is asked about again by the next within a millisecond
/// (run faults-1): made read-only, written, opened, up to a dozen times a
/// frame. A block that rests counts as written at each asking, so nothing is
/// missed; it is read-only at the first asking after its rest, which the
/// title's later writes are seen by.
fn rest() -> std::time::Duration {
    #[cfg(test)]
    {
        REST_IN_TEST.get()
    }
    #[cfg(not(test))]
    {
        static US: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
        if !crate::toggled!("VICTORY_GUARD_REST") {
            return std::time::Duration::ZERO;
        }
        let us = *US.get_or_init(|| {
            std::env::var("VICTORY_GUARD_REST").ok().and_then(|v| v.trim().parse().ok()).filter(|us| *us > 1).unwrap_or(3000)
        });
        std::time::Duration::from_micros(us)
    }
}

#[cfg(test)]
thread_local! {
    /// [`rest`], for what this thread asks.
    static REST_IN_TEST: std::cell::Cell<std::time::Duration> = const { std::cell::Cell::new(std::time::Duration::ZERO) };
}

struct Guards {
    /// Blocks we made read-only.
    protected: Blocks,
    /// Of those, the ones not written since a copy took them.
    clean: Blocks,
    /// Blocks already copied as zeros. While they remain wholly uncommitted,
    /// the copy can skip hundreds of MB of failing kernel reads per world frame.
    absent: Blocks,
    /// Of those, the ones in placeholders ([`known_holes`]).
    held: Blocks,
    /// Blocks that were absent and turned out to be other memory than views
    /// when something was there again: never guarded, copied every time.
    foreign: BTreeSet<usize>,
    /// Blocks (first, past the last) the kernel writes now
    /// ([`kernel_writing`]), and blocks the runtime has unmapped in a change
    /// not yet done ([`title_memory_unmapping`]). Not in the sets above, and
    /// left as they are by [`guard`], which reports them written.
    kernel: Vec<(usize, usize)>,
    changing: Vec<(usize, usize)>,
    /// Blocks whose page is shown at other addresses too and that were made
    /// read-only together with those (which are in it as well): what opens
    /// one opens them all. (A write's range can be huge, `fread`'s, so only
    /// these are looked up.)
    aliased: Blocks,
    /// Blocks opened by a write fault, and when ([`rest`]).
    opened: std::collections::HashMap<usize, std::time::Instant, std::hash::BuildHasherDefault<PageHash>>,
    /// With [`absent_once`]: for blocks of `absent`, when ([`guard_ms`])
    /// Windows last said they are uncommitted.
    verified: std::collections::HashMap<usize, u64, std::hash::BuildHasherDefault<PageHash>>,
    /// Blocks noted read-only and clean whose protection an asking is
    /// changing outside the lock ([`Arming`], [`guard_outside`]).
    arming: Blocks,
    /// Of those, the ones an opening met meanwhile: made writable again
    /// when the asking is done.
    disturbed: Blocks,
}

impl Guards {
    fn left_alone(&self, block: usize) -> bool {
        self.kernel.iter().chain(&self.changing).any(|&(first, last)| (first..last).contains(&block))
    }

    /// Whether an asking that found `block` written (and not guarded) makes
    /// it read-only again: ours to guard, not left alone, not resting, and
    /// not being opened outside the lock or unsettled since ([`busy`]), and
    /// not being armed by another asking as another view of its own blocks
    /// (opened since: that asking makes it writable again when done).
    fn rearmable(&self, block: usize, rest: std::time::Duration) -> bool {
        !self.foreign.contains(&block)
            && !self.left_alone(block)
            && !self.rests(block, rest)
            && !busy(block)
            && !armed_with_aliases(self, block)
    }

    /// Whether `block` is left open for now: the title has just written it.
    fn rests(&self, block: usize, rest: std::time::Duration) -> bool {
        !rest.is_zero() && self.opened.get(&block).is_some_and(|at| at.elapsed() < rest)
    }

    /// A write fault opened `block`.
    fn opened(&mut self, block: usize) {
        const MANY: usize = 1 << 13;
        if self.opened.len() >= MANY {
            self.opened.retain(|_, at| at.elapsed().as_millis() < 50);
            if self.opened.len() >= MANY {
                self.opened.clear();
            }
        }
        put_count(block).store(0, std::sync::atomic::Ordering::Relaxed);
        self.opened.insert(block, std::time::Instant::now());
    }

    /// `block` is no longer noted absent: its note ([`absent_once`]) goes
    /// with it. Whether it was.
    fn unabsent(&mut self, block: usize) -> bool {
        self.verified.remove(&block);
        self.absent.remove(block)
    }

    /// Whether Windows said `block` is uncommitted less than `keep` ms
    /// before `now` ([`absent_once`]).
    fn noted_absent(&self, block: usize, now: u64, keep: u64) -> bool {
        keep != 0 && self.verified.get(&block).is_some_and(|&at| now < at.saturating_add(keep))
    }

    /// Windows said at `now` that `block` is uncommitted ([`absent_once`]).
    fn note_absent(&mut self, block: usize, now: u64, keep: u64) {
        const MANY: usize = 1 << 16;
        if self.verified.len() >= MANY {
            self.verified.retain(|_, at| now < at.saturating_add(keep));
            if self.verified.len() >= MANY {
                self.verified.clear();
            }
        }
        self.verified.insert(block, now);
    }
}

static GUARDS: Mutex<Guards> = Mutex::new(Guards {
    protected: Blocks::new(),
    clean: Blocks::new(),
    absent: Blocks::new(),
    held: Blocks::new(),
    foreign: BTreeSet::new(),
    kernel: Vec::new(),
    changing: Vec::new(),
    aliased: Blocks::new(),
    opened: std::collections::HashMap::with_hasher(std::hash::BuildHasherDefault::new()),
    verified: std::collections::HashMap::with_hasher(std::hash::BuildHasherDefault::new()),
    arming: Blocks::new(),
    disturbed: Blocks::new(),
});

#[track_caller]
fn guards() -> Held {
    let site = std::panic::Location::caller();
    // `map_decouple=2` ([`UrgentGuards`]); with it off no thread is urgent
    // and none waits as such: one thread-local and one relaxed load.
    if URGENT.get() {
        return guards_urgent(site);
    }
    if URGENT_WAITERS.load(std::sync::atomic::Ordering::Relaxed) != 0 {
        let_the_urgent_go_first();
    }
    if !lock_profile() {
        if let Ok(g) = GUARDS.try_lock() {
            return Held::new(g, None).noted(site);
        }
        let began = std::time::Instant::now();
        let waiting = crate::holders::waiting(crate::holders::Lock::Guards, true, site);
        let g = waited(3, || take_spinning(&GUARDS, lock_spin()));
        drop(waiting);
        split_note(SPLIT_WAITS, began);
        submitwait::note(began);
        return Held::new(g, None).noted(site);
    }
    let asked = std::time::Instant::now();
    let (g, contended) = match GUARDS.try_lock() {
        Ok(g) => (g, false),
        Err(_) => {
            let waiting = crate::holders::waiting(crate::holders::Lock::Guards, true, site);
            let g = waited(3, || take_spinning(&GUARDS, lock_spin()));
            drop(waiting);
            split_note(SPLIT_WAITS, asked);
            submitwait::note(asked);
            (g, true)
        }
    };
    let took = std::time::Instant::now();
    Held::new(g, Some((site, took, (took - asked).as_nanos() as u64, contended))).noted(site)
}

/// `m`, taken; if another thread holds it, tried again for up to `spin`
/// before this thread sleeps until it is let go. (A poisoned lock is taken
/// as it is, as everywhere here.)
///
/// What it is for ([`lock_spin`]): run 082858 (`VICTORY_GUARD_LOCK_PROFILE`)
/// held the guards' lock 6 ms a frame in all, some 1,100 takes of 5-20 us
/// each, and its takers waited 44-53 ms a frame for it: a thread that
/// finds it held goes to sleep in the kernel, and is woken tens of
/// microseconds after it is let go, while the lock stands free or is taken
/// by the next sleeper woken the same way (the faulting title threads of
/// one block, the threads of one submission's refreshes).
///
/// Same output: the lock still lets one thread at a time hold it, and it
/// never ruled out any order in which waiting threads get it; what changes
/// is only how soon a waiting thread sees it free.
fn take_spinning<T>(m: &Mutex<T>, spin: std::time::Duration) -> std::sync::MutexGuard<'_, T> {
    use std::sync::TryLockError;
    match m.try_lock() {
        Ok(g) => return g,
        Err(TryLockError::Poisoned(e)) => return e.into_inner(),
        Err(TryLockError::WouldBlock) => {}
    }
    if !spin.is_zero() {
        let began = std::time::Instant::now();
        // Longer pauses between tries as it goes on: fewer stores to the
        // lock's line while its holder works.
        let mut pause = 4u32;
        loop {
            for _ in 0..pause {
                std::hint::spin_loop();
            }
            match m.try_lock() {
                Ok(g) => return g,
                Err(TryLockError::Poisoned(e)) => return e.into_inner(),
                Err(TryLockError::WouldBlock) => {}
            }
            if began.elapsed() >= spin {
                break;
            }
            pause = (pause * 2).min(256);
        }
    }
    m.lock().unwrap_or_else(|e| e.into_inner())
}

// Freeze fix `map_decouple` (`crate::perf::MAP_DECOUPLE`, live, default 0:
// all as before). 1: a free of a whole allocation finds the allocation's
// end before it takes the guards' lock ([`title_memory_freed`]), and the
// runtime's batches of page-mapping copies take the views' lock one range
// at a time (`victory_hle` `map_aliases`). 2: that, and the takes of the
// guards' lock made by mapping calls (which hold the views' lock the
// title's next mapping call waits for) and by kernel writes into title
// memory ([`writing`], [`kernel_writing`]) go before the others
// ([`UrgentGuards`]). 3: that, and a write fault on one guarded block no
// other view shows (and no asking arms) changes the block's protection
// after it lets go of the guards' lock, as with [`guard_lock_split`]; a
// wait for such an opening sleeps after 20 ms ([`wait_opening`]); and what
// still changes protections under the lock is counted. What the notices of
// a mapping call do under the guards' lock, and that they are done before
// the call returns, is the same at every level.

thread_local! {
    /// Tests: this thread's `map_decouple`, in place of the live switch.
    static DECOUPLE_HERE: std::cell::Cell<Option<u8>> = const { std::cell::Cell::new(None) };
    /// This thread's takes of the guards' lock go first ([`UrgentGuards`]).
    static URGENT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
thread_local! {
    /// Tests: how many takes of the guards' lock this thread holds.
    static IN_GUARDS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    /// Tests: how many takes of the guards' lock this thread made.
    static TAKEN_HERE: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// Tests: per walk of [`allocation_end`] on this thread, the takes of
    /// the guards' lock it held then.
    static WALKS: std::cell::RefCell<Vec<u32>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// The `map_decouple` level in effect for this thread: 0 to 3.
pub fn map_decouple() -> u8 {
    if let Some(level) = DECOUPLE_HERE.get() {
        return level;
    }
    crate::perf::MAP_DECOUPLE.now() as u8
}

/// Tests (of this crate and of the runtime's): this thread's
/// [`map_decouple`] level, or `None` for the live switch's.
#[doc(hidden)]
pub fn map_decouple_here(level: Option<u8>) {
    DECOUPLE_HERE.set(level);
}

/// Threads waiting for the guards' lock as urgent ([`guards_urgent`]).
static URGENT_WAITERS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// With `map_decouple=2`, until dropped: this thread's takes of the guards'
/// lock go before those of threads that are not urgent. A mapping call holds
/// the views' lock while its notices take the guards' lock, and the title's
/// next mapping call waits for the views' lock; a kernel write into title
/// memory holds up the title's file or streaming request. Below 2: nothing.
pub struct UrgentGuards(Option<bool>);

/// [`UrgentGuards`] for this thread, from now.
pub fn urgent_guards() -> UrgentGuards {
    if map_decouple() >= 2 { UrgentGuards(Some(URGENT.replace(true))) } else { UrgentGuards(None) }
}

impl Drop for UrgentGuards {
    fn drop(&mut self) {
        if let Some(was) = self.0 {
            URGENT.set(was);
        }
    }
}

/// [`guards`] for an urgent thread: if the lock is held, it is tried again
/// and again rather than slept for, while threads that are not urgent hold
/// back ([`let_the_urgent_go_first`]): a sleeping waiter of the lock can be
/// passed over by spinning takers again and again.
fn guards_urgent(site: &'static std::panic::Location<'static>) -> Held {
    let asked = std::time::Instant::now();
    let (g, contended) = match GUARDS.try_lock() {
        Ok(g) => (g, false),
        Err(_) => {
            let waiting = crate::holders::waiting(crate::holders::Lock::Guards, true, site);
            URGENT_WAITERS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let g = waited(3, || take_urgent(&GUARDS));
            URGENT_WAITERS.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            drop(waiting);
            split_note(SPLIT_WAITS, asked);
            (g, true)
        }
    };
    let took = std::time::Instant::now();
    if contended {
        let ns = (took - asked).as_nanos() as u64;
        DECOUPLED[8].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        DECOUPLED[9].fetch_add(ns, std::sync::atomic::Ordering::Relaxed);
        DECOUPLED[10].fetch_max(ns, std::sync::atomic::Ordering::Relaxed);
    }
    let since = lock_profile().then(|| (site, took, (took - asked).as_nanos() as u64, contended));
    Held::new(g, since).noted(site)
}

/// `m`, tried until taken: spinning for 200 us, then giving the processor
/// up between tries, after 20 ms sleeping a moment between them.
fn take_urgent<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    use std::sync::TryLockError;
    let began = std::time::Instant::now();
    let mut pause = 4u32;
    loop {
        match m.try_lock() {
            Ok(g) => return g,
            Err(TryLockError::Poisoned(e)) => return e.into_inner(),
            Err(TryLockError::WouldBlock) => {}
        }
        let waited = began.elapsed();
        if waited < std::time::Duration::from_micros(200) {
            for _ in 0..pause {
                std::hint::spin_loop();
            }
            pause = (pause * 2).min(256);
        } else if waited < std::time::Duration::from_millis(20) {
            std::thread::yield_now();
        } else {
            std::thread::sleep(std::time::Duration::from_micros(200));
        }
    }
}

/// A thread that is not urgent, while an urgent one waits for the guards'
/// lock: holds back for up to 1 ms first.
fn let_the_urgent_go_first() {
    let began = std::time::Instant::now();
    while URGENT_WAITERS.load(std::sync::atomic::Ordering::Relaxed) != 0
        && began.elapsed() < std::time::Duration::from_millis(1)
    {
        std::thread::yield_now();
    }
}

/// With `map_decouple` on, since the last line: 0 mapping calls, 1 their
/// wait for the views' lock (ns), 2 the longest such wait, 3 the longest
/// hold of it, 4 batches of page-mapping copies taken a range at a time, 5
/// their ranges, 6 frees of a whole allocation walked before the guards'
/// lock, 7 the longest walk (ns), 8 urgent takes of the guards' lock that
/// found it held, 9 their wait (ns), 10 the longest. Level 3: 11 write
/// faults that opened their block outside the guards' lock, 12 write faults
/// that still opened under it, 13 of them at an aliased block, 14 at a block
/// being armed, 15 the longest such opening (ns, under the lock), 16 waits
/// for an opening outside the lock, 17 the longest (ns), 18 waits that
/// slept, 19 protection changes over 50 ms, 20 the longest (ns).
static DECOUPLED: [std::sync::atomic::AtomicU64; 21] = [const { std::sync::atomic::AtomicU64::new(0) }; 21];

/// Of the longest protection change over 50 ms since the last line
/// ([`protection_changed`]): its thread, its priority and whether it was
/// made under the guards' lock, packed (one store, so a race leaves another
/// slow change's, never a mix).
static SLOW_CHANGE_WHO: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// With `map_decouple=3`: now, to time a protection change by.
fn protection_timed() -> Option<std::time::Instant> {
    (map_decouple() >= 3).then(std::time::Instant::now)
}

/// A protection change timed from `began` ([`protection_timed`]) is done;
/// one over 50 ms is counted, with who made it and whether `under` the
/// guards' lock.
fn protection_changed(began: Option<std::time::Instant>, under: bool) {
    use std::sync::atomic::Ordering::Relaxed;
    let Some(began) = began else {
        return;
    };
    let ns = began.elapsed().as_nanos() as u64;
    if ns < 50_000_000 {
        return;
    }
    use windows_sys::Win32::System::Threading::{GetCurrentThread, GetCurrentThreadId, GetThreadPriority};
    // SAFETY: plain queries of this thread.
    let (tid, priority) = unsafe { (GetCurrentThreadId(), GetThreadPriority(GetCurrentThread())) };
    DECOUPLED[19].fetch_add(1, Relaxed);
    if DECOUPLED[20].fetch_max(ns, Relaxed) < ns {
        SLOW_CHANGE_WHO.store(u64::from(tid) | (u64::from((priority.clamp(-64, 63) + 64) as u8) << 32) | (u64::from(under) << 40), Relaxed);
    }
}

/// With `map_decouple=3`: a write fault opened its block under the guards'
/// lock (aliased, being armed, or neither: no longer guarded alone), the
/// opening timed from `began`.
fn decouple_opened_under(aliased: bool, arming: bool, began: std::time::Instant) {
    use std::sync::atomic::Ordering::Relaxed;
    DECOUPLED[12].fetch_add(1, Relaxed);
    DECOUPLED[13].fetch_add(u64::from(aliased), Relaxed);
    DECOUPLED[14].fetch_add(u64::from(arming), Relaxed);
    DECOUPLED[15].fetch_max(began.elapsed().as_nanos() as u64, Relaxed);
}

/// The runtime: a mapping call with `map_decouple` on waited `waited` ns
/// for the views' lock and held it `held` ns.
pub fn map_decouple_noted(waited: u64, held: u64) {
    use std::sync::atomic::Ordering::Relaxed;
    DECOUPLED[0].fetch_add(1, Relaxed);
    DECOUPLED[1].fetch_add(waited, Relaxed);
    DECOUPLED[2].fetch_max(waited, Relaxed);
    DECOUPLED[3].fetch_max(held, Relaxed);
}

/// The runtime: a batch of page-mapping copies took the views' lock once
/// for each of its `ranges`.
pub fn map_decouple_batch(ranges: usize) {
    use std::sync::atomic::Ordering::Relaxed;
    DECOUPLED[4].fetch_add(1, Relaxed);
    DECOUPLED[5].fetch_add(ranges as u64, Relaxed);
}

/// When the last [`map_decouple_say`] line was said (ms from the first ask).
static DECOUPLE_SAID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// With `map_decouple` on, at most once a second and only if anything was
/// counted: the line of what it did since the last one (target
/// `victory_hle::modules::dstorage`, on in every launcher's log).
pub fn map_decouple_say() {
    use std::sync::atomic::Ordering::Relaxed;
    let level = map_decouple();
    if level == 0 {
        return;
    }
    static FROM: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    let now = FROM.get_or_init(std::time::Instant::now).elapsed().as_millis() as u64;
    let last = DECOUPLE_SAID.load(Relaxed);
    if now < last + 1000 || DECOUPLE_SAID.compare_exchange(last, now, Relaxed, Relaxed).is_err() {
        return;
    }
    let n: [u64; 21] = std::array::from_fn(|i| DECOUPLED[i].swap(0, Relaxed));
    if n.iter().all(|&n| n == 0) {
        return;
    }
    let ms = |ns: u64| ns as f64 / 1e6;
    // (Below 3 the line is what it was.)
    let three = if level >= 3 { level_three_said(&n, SLOW_CHANGE_WHO.load(Relaxed)) } else { String::new() };
    tracing::info!(
        target: "victory_hle::modules::dstorage",
        "map decouple={level} per {:.1} s: {} mapping calls, the views' lock waited {:.2} ms (the longest {:.2} ms), held at most {:.2} ms; {} page-mapping copy batches as {} ranges one at a time; {} whole frees walked before the guards' lock (the longest walk {:.2} ms); {} urgent guards' takes found it held, waited {:.2} ms (the longest {:.2} ms){three}",
        (now - last) as f64 / 1000.0,
        n[0],
        ms(n[1]),
        ms(n[2]),
        ms(n[3]),
        n[4],
        n[5],
        n[6],
        ms(n[7]),
        n[8],
        ms(n[9]),
        ms(n[10]),
    );
}

/// The part of the [`map_decouple_say`] line level 3 adds, from its counts
/// and [`SLOW_CHANGE_WHO`].
fn level_three_said(n: &[u64; 21], who: u64) -> String {
    let ms = |ns: u64| ns as f64 / 1e6;
    let mut s = format!(
        "; level 3: {} write faults opened their block outside the guards' lock, {} still under it ({} aliased, {} being armed; the longest {:.2} ms); {} waits for an opening outside the lock (the longest {:.2} ms, {} slept); {} protection changes over 50 ms",
        n[11],
        n[12],
        n[13],
        n[14],
        ms(n[15]),
        n[16],
        ms(n[17]),
        n[18],
        n[19]
    );
    if n[19] != 0 {
        s += &format!(
            " (the longest {:.2} ms by thread {} at priority {}, {})",
            ms(n[20]),
            who as u32,
            i32::from((who >> 32) as u8) - 64,
            if (who >> 40) & 1 != 0 { "under the guards' lock" } else { "outside it" }
        );
    }
    s
}

/// How long a thread that finds the guards' lock held tries again before
/// it sleeps ([`take_spinning`]): `VICTORY_GUARD_SPIN` on by default, 20 us
/// (`VICTORY_GUARD_SPIN_US`; `VICTORY_GUARD_SPIN=0` sleeps at once, as
/// before; `=alt`: twenty seconds on, twenty off, in turn, from the first
/// contended take, for an A/B in one session: the frame line of
/// [`lock_profile`] says which).
fn lock_spin() -> std::time::Duration {
    static US: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    let us = *US.get_or_init(|| parse_spin_us(std::env::var("VICTORY_GUARD_SPIN_US").ok().as_deref()));
    if spin_on() { std::time::Duration::from_micros(us) } else { std::time::Duration::ZERO }
}

/// `VICTORY_GUARD_SPIN_US` as [`lock_spin`] takes it: a number of
/// microseconds, at most 1000; unset or not a number, 20.
fn parse_spin_us(value: Option<&str>) -> u64 {
    value.and_then(|v| v.trim().parse().ok()).unwrap_or(20).min(1000)
}

/// `VICTORY_GUARD_SPIN` as [`spin_on`] takes it: 0 off, 1 on (the default:
/// unset or anything else), 2 in turn (`alt`).
fn parse_spin(value: Option<&str>) -> u8 {
    match value.map(str::trim) {
        Some("0") => 0,
        Some("alt") => 2,
        _ => 1,
    }
}

victory_core::launch_var!("VICTORY_GUARD_SPIN", "1", "The guards' lock spins before it sleeps (0 off; alt in turn)");

/// Whether [`lock_spin`] spins now.
fn spin_on() -> bool {
    static MODE: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
    match *MODE.get_or_init(|| parse_spin(std::env::var("VICTORY_GUARD_SPIN").ok().as_deref())) {
        0 => false,
        1 => true,
        _ => {
            static EPOCH: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
            let on = (EPOCH.get_or_init(std::time::Instant::now).elapsed().as_secs() / 20) % 2 == 0;
            // (Not said in the log here: a faulting title thread asks this.
            // The frame line of [`lock_profile`] says which it was.)
            on
        }
    }
}

victory_core::launch_var!("VICTORY_GUARD_LOCK_PROFILE", "0", "The guards' lock timed by where it is taken and what runs under it (1)");

/// Whether the guards' lock is timed by where it is taken and by what runs
/// under it (`VICTORY_GUARD_LOCK_PROFILE=1`; off by default: one relaxed load
/// a take, nothing timed or noted). Diagnostics, same output: what the lock
/// guards and the order of its takes are as without it. For the frame line
/// "the guards' lock per frame" ([`lock_profile_line`]): per place it is
/// taken (file:line, through [`guards`] and [`guards_timed`]) the takes, the
/// time held (from the take to the let-go, less waits on [`ARMED`]) and
/// waited for it; and the time of what runs under it (inclusive: a
/// [`guard_run`] holds its [`protect`], which holds [`protect_here`] and
/// [`cover`], which holds [`protect_alias`]).
pub(crate) fn lock_profile() -> bool {
    match LOCK_PROFILE.load(std::sync::atomic::Ordering::Relaxed) {
        0 => {
            let on = parse_lock_profile(std::env::var("VICTORY_GUARD_LOCK_PROFILE").ok().as_deref());
            let _ = LOCK_PROFILE.compare_exchange(0, 1 + u8::from(on), std::sync::atomic::Ordering::Relaxed, std::sync::atomic::Ordering::Relaxed);
            LOCK_PROFILE.load(std::sync::atomic::Ordering::Relaxed) == 2
        }
        v => v == 2,
    }
}

/// [`lock_profile`]: 0 not read yet, 1 off, 2 on.
static LOCK_PROFILE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// `VICTORY_GUARD_LOCK_PROFILE`'s value as [`lock_profile`] takes it: on only for `1`.
fn parse_lock_profile(value: Option<&str>) -> bool {
    value.is_some_and(|v| v.trim() == "1")
}

/// The guards' lock as [`guards`] gives it: with [`lock_profile`], where it
/// was taken, when, and how long that waited; its time held is noted when
/// it is let go.
struct Held {
    g: std::mem::ManuallyDrop<std::sync::MutexGuard<'static, Guards>>,
    since: Option<Since>,
    /// With `VICTORY_FREEZE_HOLDER=1`: this thread as the holder, and where
    /// it took the lock ([`crate::holders`]).
    holder: (crate::holders::Token, Option<&'static std::panic::Location<'static>>),
    /// With `title_raise` on: a title thread below normal runs at above
    /// normal while it holds the lock (put back after it is let go: the
    /// field is dropped after [`Held`]'s own drop lets go of the lock).
    raised: Option<crate::title_raise::TitleRaise>,
}

/// With [`lock_profile`], of a take of the guards' lock: where it was taken,
/// when, how long it waited for it, and whether it found it held.
type Since = (&'static std::panic::Location<'static>, std::time::Instant, u64, bool);

impl Held {
    fn new(mut g: std::sync::MutexGuard<'static, Guards>, since: Option<Since>) -> Self {
        #[cfg(test)]
        IN_GUARDS.set(IN_GUARDS.get() + 1);
        #[cfg(test)]
        TAKEN_HERE.set(TAKEN_HERE.get() + 1);
        // Openings outside the lock settled before anything is looked at
        // (`open_unlocked`; none: one load).
        if SETTLE_N.load(std::sync::atomic::Ordering::SeqCst) != 0 {
            settle_unlocked(&mut g);
        }
        // And the notes of armings left to the lock's next holder
        // (`port_guard` `free`; none: one load).
        if ARM_DONE_N.load(std::sync::atomic::Ordering::SeqCst) != 0 {
            settle_armings_left(&mut g);
        }
        Self { g: std::mem::ManuallyDrop::new(g), since, holder: (crate::holders::Token::none(), None), raised: Some(crate::title_raise::title_raise()) }
    }

    /// Noted as this thread's, taken at `site` (`VICTORY_FREEZE_HOLDER=1`; off: nothing).
    fn noted(mut self, site: &'static std::panic::Location<'static>) -> Self {
        if crate::holders::on() {
            self.holder = (crate::holders::holding(crate::holders::Lock::Guards, true, site), Some(site));
        }
        self
    }

    /// Waits on `cv` with the lock let go meanwhile, as `Condvar::wait`: the
    /// time held is noted up to the wait and counted again after it.
    fn wait(mut self, cv: &Condvar) -> Self {
        let since = self.since.take();
        if let Some((site, took, waited, contended)) = since {
            note_held(site, took.elapsed().as_nanos() as u64, waited, contended);
        }
        // SAFETY: taken once; `self` is forgotten below, so it is not
        // dropped again.
        let g = unsafe { std::mem::ManuallyDrop::take(&mut self.g) };
        // Not held while waiting: the holder noted goes now, and comes again
        // with the lock (forgetting `self` would keep its slot).
        let (holder, noted_at) = std::mem::replace(&mut self.holder, (crate::holders::Token::none(), None));
        drop(holder);
        // (Not forgotten with `self`: its count of raises would stay.)
        let raised = self.raised.take();
        std::mem::forget(self);
        #[cfg(test)]
        IN_GUARDS.set(IN_GUARDS.get() - 1);
        // (Once `port_guard` `free` was on: timed, a holder that settles
        // what an arming left may tell before this waits.)
        let timed = FREE_EVER.load(std::sync::atomic::Ordering::Relaxed);
        #[cfg(test)]
        let timed = timed && !FREE_FIRST_HERE.get();
        let g = if timed {
            let (g, timeout) = cv.wait_timeout(g, std::time::Duration::from_micros(500)).unwrap_or_else(|e| e.into_inner());
            if timeout.timed_out() {
                port_count(PS_TIMED_OUT, 1);
            }
            g
        } else {
            // (Read as off with the lock held, which only the wait lets go:
            // the first arming with `free` takes the lock, so it tells
            // after this waits ([`free_before`]).)
            #[cfg(test)]
            BEFORE_UNTIMED_WAIT_HERE.with(|hook| {
                if let Some(hook) = &*hook.borrow() {
                    hook();
                }
            });
            cv.wait(g).unwrap_or_else(|e| e.into_inner())
        };
        let again = Held::new(g, since.map(|(site, ..)| (site, std::time::Instant::now(), 0, false)));
        // (The raise taken again with it: this one ends without a change.)
        drop(raised);
        match noted_at {
            Some(site) => again.noted(site),
            None => again,
        }
    }
}

impl std::ops::Deref for Held {
    type Target = Guards;
    fn deref(&self) -> &Guards {
        &self.g
    }
}

impl std::ops::DerefMut for Held {
    fn deref_mut(&mut self) -> &mut Guards {
        &mut self.g
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        let held = self.since.map(|(_, took, ..)| took.elapsed().as_nanos() as u64);
        // SAFETY: dropped once, here (`wait` forgets what it takes).
        unsafe { std::mem::ManuallyDrop::drop(&mut self.g) };
        #[cfg(test)]
        IN_GUARDS.set(IN_GUARDS.get() - 1);
        if let (Some((site, _, waited, contended)), Some(held)) = (self.since, held) {
            // Noted with the lock let go (`HELD_AT` is a leaf: nothing is
            // taken under it).
            note_held(site, held, waited, contended);
        }
    }
}

/// With [`lock_profile`], per place the guards' lock is taken: the place,
/// takes, nanoseconds held, the longest hold, nanoseconds waited for it,
/// takes that found it held, the longest wait.
#[allow(clippy::type_complexity)]
static HELD_AT: Mutex<Vec<(&'static std::panic::Location<'static>, u64, u64, u64, u64, u64, u64)>> = Mutex::new(Vec::new());

fn note_held(site: &'static std::panic::Location<'static>, held: u64, waited: u64, contended: bool) {
    let mut at = HELD_AT.lock().unwrap_or_else(|e| e.into_inner());
    match at.iter_mut().find(|e| std::ptr::eq(e.0, site) || (e.0.line() == site.line() && e.0.file() == site.file())) {
        Some(e) => {
            e.1 += 1;
            e.2 += held;
            e.3 = e.3.max(held);
            e.4 += waited;
            e.5 += u64::from(contended);
            e.6 = e.6.max(waited);
        }
        None => at.push((site, 1, held, held, waited, u64::from(contended), waited)),
    }
}

/// What [`lock_profile`] times under the guards' lock, by name.
const UNDER_LOCK: [&str; 6] = ["guard_run", "protect", "protect_here", "cover", "protect_alias", "open"];
const RUN: usize = 0;
const PROTECT: usize = 1;
const HERE: usize = 2;
const COVER: usize = 3;
const ALIAS: usize = 4;
const OPEN: usize = 5;

/// With [`lock_profile`]: per [`UNDER_LOCK`], calls, nanoseconds, the longest.
static UNDER: [[std::sync::atomic::AtomicU64; 3]; 6] =
    [const { [const { std::sync::atomic::AtomicU64::new(0) }; 3] }; 6];

/// A call of what [`UNDER_LOCK`] names, timed with [`lock_profile`] until it
/// is dropped.
struct Under(usize, Option<std::time::Instant>);

fn under(what: usize) -> Under {
    Under(what, lock_profile().then(std::time::Instant::now))
}

impl Drop for Under {
    fn drop(&mut self) {
        use std::sync::atomic::Ordering::Relaxed;
        if let Some(began) = self.1 {
            let ns = began.elapsed().as_nanos() as u64;
            UNDER[self.0][0].fetch_add(1, Relaxed);
            UNDER[self.0][1].fetch_add(ns, Relaxed);
            UNDER[self.0][2].fetch_max(ns, Relaxed);
        }
    }
}

/// With [`lock_profile`], the frame line of what it timed since the last one
/// (taken): the places that held the lock longest, and what ran under it.
/// `None` when off.
pub(crate) fn lock_profile_line(frames: f64) -> Option<String> {
    use std::sync::atomic::Ordering::Relaxed;
    if !lock_profile() {
        return None;
    }
    let mut at = std::mem::take(&mut *HELD_AT.lock().unwrap_or_else(|e| e.into_inner()));
    at.sort_unstable_by_key(|e| std::cmp::Reverse(e.2));
    let ms = |ns: u64| ns as f64 / 1e6;
    let (held, waited): (u64, u64) = at.iter().fold((0, 0), |(h, w), e| (h + e.2, w + e.4));
    let places: Vec<String> = at
        .iter()
        .take(10)
        .map(|e| {
            let file = e.0.file().rsplit(['/', '\\']).next().unwrap_or(e.0.file());
            format!(
                "{file}:{} {:.0}x held {:.2} ms (longest {:.2}) waited {:.2} ms ({:.0}x found it held, the longest {:.2})",
                e.0.line(),
                e.1 as f64 / frames,
                ms(e.2) / frames,
                ms(e.3),
                ms(e.4) / frames,
                e.5 as f64 / frames,
                ms(e.6)
            )
        })
        .collect();
    let inside: Vec<String> = UNDER_LOCK
        .iter()
        .enumerate()
        .map(|(i, name)| {
            let [n, ns, most] = [0, 1, 2].map(|k| UNDER[i][k].swap(0, Relaxed));
            format!("{name} {:.0}x {:.2} ms (longest {:.2})", n as f64 / frames, ms(ns) / frames, ms(most))
        })
        .collect();
    Some(format!(
        "the guards' lock per frame (VICTORY_GUARD_LOCK_PROFILE=1, VICTORY_GUARD_SPIN {}): held {:.2} ms, waited for {:.2} ms in \
         all; by where it is taken: {}; under it (inclusive): {}",
        if lock_spin().is_zero() { "off" } else { "on" },
        ms(held) / frames,
        ms(waited) / frames,
        if places.is_empty() { "nothing".to_string() } else { places.join(", ") },
        inside.join(", ")
    ))
}

/// The 4 KiB pages of title memory that what shaders wrote was put into,
/// and the frame it last was: in pieces made when first needed and never let
/// go. Some 20,000 pages a frame are noted by the relay and the landing
/// threads: in a map behind one lock that was 309 waits for it and 280 looks
/// at its table in the 40 s of a profile, as many as all else of the landings'
/// notes (run faults-5).
struct Landed([std::sync::atomic::AtomicPtr<LandedPiece>; Landed::PIECES]);

/// Of 256 MiB: the frame (its low 31 bits and one), 0 for never.
type LandedPiece = [std::sync::atomic::AtomicU32; Landed::PAGES];

impl Landed {
    const PAGES: usize = 1 << 16;
    /// 128 TiB, what a process has.
    const PIECES: usize = 1 << 19;

    fn stamp(frame: u64) -> u32 {
        (frame as u32 & 0x7fff_ffff) + 1
    }

    fn note(&self, page: usize, frame: u64) {
        use std::sync::atomic::Ordering::{AcqRel, Acquire, Relaxed};
        let Some(place) = self.0.get(page / Landed::PAGES) else {
            return;
        };
        let mut piece = place.load(Acquire);
        if piece.is_null() {
            let made: Box<LandedPiece> = Box::new([const { std::sync::atomic::AtomicU32::new(0) }; Landed::PAGES]);
            let made = Box::into_raw(made);
            piece = match place.compare_exchange(std::ptr::null_mut(), made, AcqRel, Acquire) {
                Ok(_) => made,
                Err(there) => {
                    // SAFETY: made just now, and another thread's is there.
                    drop(unsafe { Box::from_raw(made) });
                    there
                }
            };
        }
        // SAFETY: a piece, which is never freed.
        let at = unsafe { &(&*piece)[page % Landed::PAGES] };
        let stamp = Landed::stamp(frame);
        // (Most are noted several times a frame: no write then.)
        if at.load(Relaxed) != stamp {
            at.store(stamp, Relaxed);
        }
    }

    /// Whether `page` was noted in a frame from `since` on, up to `now`.
    fn since(&self, page: usize, since: u64, now: u64) -> bool {
        let Some(place) = self.0.get(page / Landed::PAGES) else {
            return false;
        };
        // SAFETY: null, or a piece, which is never freed.
        let Some(piece) = (unsafe { place.load(std::sync::atomic::Ordering::Acquire).as_ref() }) else {
            return false;
        };
        let stamp = piece[page % Landed::PAGES].load(std::sync::atomic::Ordering::Relaxed);
        stamp != 0 && u64::from(Landed::stamp(now).wrapping_sub(stamp) & 0x7fff_ffff) <= now.saturating_sub(since)
    }

    /// Clears stamps for 4 KiB pages overlapping `[at, at + len)` without
    /// allocating unallocated pieces.
    fn clear_range(&self, at: usize, len: usize) {
        use std::sync::atomic::Ordering::{Acquire, Relaxed};
        if len == 0 {
            return;
        }
        let mut page = at / KERNEL_PAGE;
        let last = at.saturating_add(len).div_ceil(KERNEL_PAGE);
        while page < last {
            let piece_idx = page / Landed::PAGES;
            let Some(place) = self.0.get(piece_idx) else {
                break;
            };
            let piece_end = (piece_idx + 1).saturating_mul(Landed::PAGES).min(last);
            // SAFETY: null, or a piece allocated by `note`, which is never freed.
            if let Some(piece) = unsafe { place.load(Acquire).as_ref() } {
                for p in page..piece_end {
                    let slot = &piece[p % Landed::PAGES];
                    if slot.load(Relaxed) != 0 {
                        slot.store(0, Relaxed);
                    }
                }
            }
            page = piece_end;
        }
    }
}

static LANDED: Landed = Landed([const { std::sync::atomic::AtomicPtr::new(std::ptr::null_mut()) }; Landed::PIECES]);

/// A page's number, spread.
#[derive(Default)]
struct PageHash(u64);

impl std::hash::Hasher for PageHash {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.write_u64(u64::from(byte));
        }
    }
    fn write_u64(&mut self, n: u64) {
        self.0 = (self.0 ^ n).wrapping_mul(0x9e37_79b9_7f4a_7c15).rotate_left(26).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    }
    fn write_usize(&mut self, n: usize) {
        self.write_u64(n as u64);
    }
}

/// What shaders wrote is about to go into title memory at `[at, at + len)`.
pub(crate) fn landing(at: usize, len: usize) {
    {
        let frame = crate::frame::current();
        let (first, last) = (at / KERNEL_PAGE, (at + len.max(1) - 1) / KERNEL_PAGE);
        (first..=last).for_each(|page| LANDED.note(page, frame));
        for (block, others) in elsewhere(at, len) {
            let block = block / KERNEL_PAGE;
            let here = first.max(block)..=last.min(block + BLOCK / KERNEL_PAGE - 1);
            for other in others {
                here.clone().for_each(|page| LANDED.note(page - block + other / KERNEL_PAGE, frame));
            }
        }
    }
    writing(at, len);
}


/// What shaders wrote went into title memory through another view of the
/// same pages (`crate::inplace::beside`): `pages` (of 4 KiB, by number)
/// hold some of it, all of them in `spans` (address, bytes).
///
/// Nothing faulted and no guard was opened. A guarded block stays read-only,
/// clean, and known by its bit ([`PUBLISHED`]), all of which say that the
/// title wrote nothing there: our write is an entry of the journal, which
/// every answer about the block comes from, the quick ones and the guards'
/// alike (a block whose guard is off they report anyway). So neither the
/// guards' lock nor a protection is touched here, or by the next refresh.
/// Noted after the bytes are in, never before: a copy that read the block
/// before they were did so with the number of an asking made before that,
/// which is under the one given here, and takes it again; noted before, a
/// copy could read the older bytes with a number above the note's.
///
/// Returns the note's number, and for each 64 KiB block noted the number of
/// the block's last write before (0: none is known).
pub(crate) fn landed_beside(pages: &[usize], spans: &[(usize, usize)]) -> (u64, Vec<(usize, u64)>) {
    // The same pages at other addresses: copies of the memory there have not
    // what was put in either.
    let elsewhere: Vec<(usize, Vec<usize>)> = spans.iter().flat_map(|&(at, len)| elsewhere(at, len)).collect();
    {
        let frame = crate::frame::current();
        for &page in pages {
            LANDED.note(page, frame);
        }
        for (block, others) in &elsewhere {
            let first = block / KERNEL_PAGE;
            for &page in pages.iter().filter(|&&page| (first..first + BLOCK / KERNEL_PAGE).contains(&page)) {
                others.iter().for_each(|other| LANDED.note(page - first + other / KERNEL_PAGE, frame));
            }
        }
    }
    let mut blocks: Vec<(usize, u16)> = Vec::with_capacity(spans.len());
    for &page in pages {
        let (block, part) = (page / PARTS, 1u16 << (page % PARTS));
        match blocks.last_mut() {
            Some((last, parts)) if *last == block => *parts |= part,
            _ => blocks.push((block, part)),
        }
    }
    let others: Vec<usize> = elsewhere.iter().flat_map(|(_, others)| others.iter().map(|&other| other / PAGE)).collect();
    let (noted, before) = note_landed(&blocks, &others);
    for &(at, len) in spans {
        // A placed texture there changes with no descriptor written.
        crate::descriptor::host::remapped(at, len);
    }
    for other in elsewhere.into_iter().flat_map(|(_, others)| others) {
        crate::descriptor::host::remapped(other, BLOCK);
    }
    (noted, before)
}

/// [`landed_beside`]'s notes: the blocks `blocks` (64 KiB page, parts) and
/// the pages `others` that show them elsewhere (whole). The note's number,
/// and for each block the number of its last note before.
fn note_landed(blocks: &[(usize, u16)], others: &[usize]) -> (u64, Vec<(usize, u64)>) {
    epochs_start();
    let mut before = Vec::with_capacity(blocks.len());
    let pages = || blocks.iter().map(|b| b.0).chain(others.iter().copied());
    if let Some(noting) = epochs_noting_free(pages()) {
        let now = landed_epochs(&noting, blocks, others, &mut before);
        drop(noting);
        epoch_stat(1, 1);
        return (now, before);
    }
    let mut j = journal_mut();
    if let Some(noting) = epochs_noting(&j, pages()) {
        let now = landed_epochs(&noting, blocks, others, &mut before);
        drop(noting);
        return (now, before);
    }
    let now = next_asking();
    for &(block, parts) in blocks {
        before.push((block, j.note(block, parts, now)));
    }
    for &other in others {
        j.note(other, WHOLE, now);
    }
    (now, before)
}

/// [`landed_beside`]'s notes in [`EPOCHS`], counted in (`noting`): its
/// number. A block's last note before is known only where no other note
/// is under way into its leaf once this number is taken (one under a lower
/// number may not be in yet): else it is given as `u64::MAX`, which no copy
/// holds, and the copy takes the block again.
fn landed_epochs(
    noting: &crate::epochs::Noting<'_>,
    blocks: &[(usize, u16)],
    others: &[usize],
    before: &mut Vec<(usize, u64)>,
) -> u64 {
    let now = next_asking();
    // Looked at before the notes: what was noted under a lower number is
    // in by then where none is under way.
    let unknown: Vec<bool> = blocks.iter().map(|&(block, _)| noting.others_under_way(block)).collect();
    for (&(block, parts), unknown) in blocks.iter().zip(unknown) {
        let was = EPOCHS.note(block, epochs_parts(parts), now);
        before.push((block, if unknown { u64::MAX } else { was }));
    }
    for &other in others {
        EPOCHS.note(other, WHOLE, now);
    }
    now
}

/// Whether every write of the title's to 64 KiB block `block` so far is in
/// the journal ([`PUBLISHED`]).
pub(crate) fn block_published(block: usize) -> bool {
    published(block * BLOCK, (block + 1) * BLOCK)
}

/// Whether shaders' writes went into a page of `[at, at + len)` in the last
/// `frames` frames.
pub(crate) fn landed_lately(at: usize, len: usize, frames: u64) -> bool {
    let now = crate::frame::current();
    (at / 4096..=(at + len.max(1) - 1) / 4096).any(|page| LANDED.since(page, now.saturating_sub(frames), now))
}

/// Whether every block of `[at, at + len)` is view memory written since a
/// host copy last took it: guarded then, and the guard is off. (Written by
/// the title, or by us putting a flight's shader writes into it, if not
/// beside the guard, [`landed_beside`].) Not for
/// blocks no copy ever took, which were never guarded: the caller's range
/// lies in a copy a flight was given, which took all of it. (Nor for blocks
/// read-only by way of another view of their page: whether they were written
/// since is not known.)
pub(crate) fn written_since_taken(at: usize, len: usize) -> bool {
    if len == 0 {
        return false;
    }
    let g = guards();
    (at / BLOCK..=(at + len - 1) / BLOCK)
        .all(|b| !g.clean.contains(b) && !g.absent.contains(b) && !g.protected.contains(b))
}

victory_core::launch_var!("VICTORY_ABSENT_ONCE", "0", "0 off, 1 on, alt in turn: see absent_once");

/// `VICTORY_ABSENT_ONCE`: 0 off, 1 on, 2 in turn ([`absent_once`]).
fn absent_mode() -> u8 {
    static MODE: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
    *MODE.get_or_init(|| match std::env::var("VICTORY_ABSENT_ONCE").as_deref().map(str::trim) {
        Ok("1") => 1,
        Ok("alt") => 2,
        _ => 0,
    })
}

/// Whether a block of view memory that Windows said is uncommitted is not
/// asked about again for [`absent_keep_ms`] (`VICTORY_ABSENT_ONCE=1`; off
/// by default: every asking asks, as before).
///
/// After fxceless/victory-fork commit 44bff61b (GPL-3.0-or-later, as this),
/// put into this tree's [`guard`], which asks Windows with the guards' lock
/// released already.
///
/// A block noted absent is never "clean", so a range that holds one is
/// walked at every asking, and each region of such blocks is a question to
/// Windows (`uncommitted_end`; "questions about holes" in the asking line).
/// What the runtime maps there it tells ([`title_memory_remapped`]), and
/// that forgets the block and its note at once, with or without the
/// switch. What changes: memory that appears at such an address without
/// the runtime's word (a commit that is not a page mapping) is seen up to
/// [`absent_keep_ms`] later than before; until then its copy holds zeros,
/// as it did while nothing was there.
///
/// `VICTORY_ABSENT_ONCE=alt`: twenty seconds with, twenty without, in
/// turn, each change said in the log with the counts of the phase before.
fn absent_once() -> bool {
    match absent_mode() {
        0 => false,
        1 => true,
        _ => {
            static EPOCH: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
            let on = (EPOCH.get_or_init(std::time::Instant::now).elapsed().as_secs() / 20) % 2 == 1;
            static LAST: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(2);
            if LAST.swap(u8::from(on), std::sync::atomic::Ordering::Relaxed) != u8::from(on) {
                let [asked, kept] = absent_looks();
                tracing::info!(
                    "blocks of view memory found uncommitted are asked of Windows again only after {} ms from now (VICTORY_ABSENT_ONCE=alt): {}; since the change before: {asked} questions to Windows about such blocks, {kept} blocks answered from their note",
                    absent_keep_ms(),
                    if on { "ON" } else { "off, at every asking as usual" }
                );
            }
            on
        }
    }
}

/// How long a block found uncommitted is not asked about again
/// ([`absent_once`]): `VICTORY_ABSENT_MS`, 100 by default (about three
/// frames), 1 to 1000.
fn absent_keep_ms() -> u64 {
    static MS: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *MS.get_or_init(|| std::env::var("VICTORY_ABSENT_MS").ok().and_then(|v| v.trim().parse::<u64>().ok()).map_or(100, |n| n.clamp(1, 1000)))
}

/// Since they were last taken ([`absent_looks`]): questions to Windows
/// about blocks noted absent, and such blocks answered from their note
/// ([`absent_once`]). Counted with the switch off too.
static ABSENT_LOOKS: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// [`ABSENT_LOOKS`], taken.
fn absent_looks() -> [u64; 2] {
    [0, 1].map(|i| ABSENT_LOOKS[i].swap(0, std::sync::atomic::Ordering::Relaxed))
}

/// With `VICTORY_ABSENT_ONCE=1`: the counts said every 65,536 askings of
/// the guards (in turn they are said at each change).
fn absent_said() {
    if absent_mode() != 1 {
        return;
    }
    static CALLS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    if (CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1).is_multiple_of(65_536) {
        let [asked, kept] = absent_looks();
        tracing::info!(
            "blocks of view memory found uncommitted are asked of Windows again only after {} ms (VICTORY_ABSENT_ONCE=1): in the last 65536 askings of the guards {asked} questions to Windows about such blocks, {kept} blocks answered from their note",
            absent_keep_ms()
        );
    }
}

/// Milliseconds since the first noted asking: the clock of
/// [`absent_once`]'s notes.
fn guard_ms() -> u64 {
    static EPOCH: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    EPOCH.get_or_init(std::time::Instant::now).elapsed().as_millis() as u64
}

/// Whether an asking of view memory ([`guard`]) keeps the guards' lock from
/// one look to the next where nothing comes between them that the lock let
/// go of was for (`VICTORY_GUARD_ONE_TAKE=0`: takes it for each, as before).
///
/// It was taken three times an asking: to see whether the first block is
/// known, to look at the range's holes, and to walk its blocks; let go in
/// between to ask Windows about a range that is not known and about holes
/// that may have been filled. Most askings have neither to ask (some two
/// questions about holes a frame): then it is one take. And whether the
/// range is clean is looked at a word of blocks at a time, not a block.
///
/// Why the answers are those of before: the code between two takes that
/// are made one here touches nothing the lock keeps and asks nothing of
/// Windows ([`install`] once it is done, the clock and switches read; the
/// log line of [`absent_said`] waits for the lock's end). So an asking now
/// is an asking of before in which no other thread took the lock between
/// those takes, which the lock never ruled out. No lock is taken under the
/// guards' that was not taken under them before.
fn one_take() -> bool {
    #[cfg(test)]
    match ONE_TAKE_IN_TEST.get() {
        1 => return false,
        2 => return true,
        _ => {}
    }
    crate::toggled!("VICTORY_GUARD_ONE_TAKE")
}

#[cfg(test)]
thread_local! {
    /// [`one_take`] for what this thread asks: as the environment says (0),
    /// off (1), on (2).
    static ONE_TAKE_IN_TEST: std::cell::Cell<u8> = const { std::cell::Cell::new(0) };
    /// Takes of the guards' lock by this thread ([`guards_timed`]: those of
    /// [`guard`], and of what opens and changes blocks for the runtime).
    static TAKES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// For view memory: the pages of `[start, end)`'s blocks written since
/// they were last guarded (all of a block's pages), guarding them again
/// before the caller copies them. `None` if the memory is not a view.
fn guard(start: usize, end: usize) -> Option<Vec<usize>> {
    // `prep_split`: the guards asked and armed again, timed by call.
    let _guarding = crate::prepsplit::any(crate::prepsplit::any::GUARDS);
    // A range whose first block the guards hold already (read-only by our
    // hand, or noted absent) is a view: no question to Windows. The
    // question walks the page tables to the end of the pages that share the
    // first one's state, and a guarded view is one long run of read-only
    // pages: 0.6 ms for the title's 174 MB heap, 16 times a frame, and most
    // of the 68 ms a frame of "guards" (run 58).
    // `VICTORY_GUARD_ASK=1` asks every time, as before.
    static ASK: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let (first, last) = (start / BLOCK, end.div_ceil(BLOCK));
    // With [`one_take`]: the guards as a take of them found the first
    // block, kept for the looks below when nothing is asked of Windows in
    // between (and the handler is in: [`install`] asks for nothing then).
    let one = one_take();
    // `port_guard` `skip`: another asking's armed blocks
    // told as written and left, not waited for.
    let skip = port_parts().0;
    let mut held: Option<Held> = None;
    let known = !*ASK.get_or_init(|| std::env::var_os("VICTORY_GUARD_ASK").is_some_and(|v| v == "1"))
        && (PROTECTED.any(first, first + 1) || {
            let g = guards_timed();
            let known = g.protected.contains(first) || g.absent.contains(first);
            if known && one && installed() {
                held = Some(g);
            }
            known
        });
    if !known && !is_view(start, end) {
        return None;
    }
    install();
    // With `VICTORY_ABSENT_ONCE`: how long a block Windows said is
    // uncommitted is not asked about again, and the clock of those notes.
    let keep = if absent_once() { absent_keep_ms() } else { 0 };
    let now = if keep != 0 { guard_ms() } else { 0 };
    // (It may write the log: not with the lock held, so after it then.)
    let said_later = held.is_some();
    if !said_later {
        absent_said();
    }
    // With [`one_take`]: the guards of the look at the holes, kept for the
    // walk below when there is no hole to ask Windows about.
    let mut kept_guards: Option<Held> = None;
    // The holes that an ordinary commit may have filled, with no word of the
    // runtime's. Windows is asked with the lock not held (the range is, no
    // other thread asks about it: `ASKING`); what the runtime tells meanwhile
    // takes the block out of the set, and it is looked at as any other.
    let unsure: Vec<usize> = {
        let g = asked_settled(held.take().unwrap_or_else(|| guards_timed()), first, last, skip, false);
        if (if one { g.clean.all(first, last) } else { g.clean.range(first..last).count() == last - first })
            && !BESIDE.any(first, last)
            && !(skip && g.arming.range(first..last).next().is_some())
        {
            // Nothing written, mapped or new since the range was last taken.
            #[cfg(feature = "diagnostics")]
            tally(3, 1);
            drop(g);
            if said_later {
                absent_said();
            }
            return Some(Vec::new());
        }
        let mut kept = 0u64;
        let unsure: Vec<usize> = g
            .absent
            .range(first..last)
            .filter(|block| !g.held.contains(*block))
            .filter(|&block| {
                // Found uncommitted a moment ago: Windows is not asked again
                // yet. What the runtime maps there it tells, and that takes
                // the block out of `absent` and its note away.
                let noted = g.noted_absent(block, now, keep);
                kept += u64::from(noted);
                !noted
            })
            .collect();
        if kept != 0 {
            ABSENT_LOOKS[1].fetch_add(kept, std::sync::atomic::Ordering::Relaxed);
        }
        if one && unsure.is_empty() {
            kept_guards = Some(g);
        }
        unsure
    };
    let mut came: Vec<(usize, bool)> = Vec::new();
    // With notes kept: the blocks Windows says are still uncommitted.
    let mut still: Vec<usize> = Vec::new();
    let mut uncommitted_until = first;
    for block in unsure {
        // One question for the blocks of a region.
        if block >= uncommitted_until {
            uncommitted_until = uncommitted_end(block);
            ABSENT_LOOKS[0].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            #[cfg(feature = "diagnostics")]
            tally(9, 1);
        }
        if block >= uncommitted_until {
            // The hole may have been given up, and its address be the
            // title's heap's, or code's, now: not ours to guard.
            came.push((block, is_view(block * BLOCK, (block + 1) * BLOCK)));
        } else if keep != 0 {
            still.push(block);
        }
    }
    let rest = rest();
    let mut g = asked_settled(kept_guards.unwrap_or_else(|| guards_timed()), first, last, skip, true);
    // With [`guard_outside`]: the blocks to make read-only once the lock is
    // let go, before the caller reads them.
    let later = guard_outside();
    // With `alias_protect_unlocked` too: runs with other views are armed
    // outside the lock as well, with those views ([`cover_armed`]).
    let mut arming = Arming::new(later && alias_sides().1);
    #[cfg(feature = "diagnostics")]
    tally(4, 1);
    for &(block, view) in &came {
        if g.unabsent(block) && !view {
            g.foreign.insert(block);
        }
    }
    for block in still {
        // (Unless the runtime told of a mapping there meanwhile.)
        if g.absent.contains(block) {
            g.note_absent(block, now, keep);
        }
    }
    // The range's blocks that are neither clean nor known to be holes. A
    // frame asks about some 10 GB of view memory, 150,000 blocks, nearly all
    // clean.
    let mut written = Vec::new();
    for word in first / 64..last.div_ceil(64) {
        let mut known = g.clean.word(word) & !BESIDE.word(word) | g.absent.word(word);
        if skip {
            // (Being armed by another: told as written, `skip`.)
            known &= !g.arming.word(word);
        }
        written.extend(BitsOf(!known & in_word(word * 64, first, last)).map(|bit| word * 64 + bit));
    }
    let mut run: Option<(usize, usize)> = None;
    for &block in &written {
        if let Some((from, to)) = run
            && to != block
        {
            guard_run(&mut g, from, to, later, &mut arming);
            run = None;
            // Faults of the title's wait for the lock: each block is done on
            // its own, and looked at anew below.
            drop(g);
            g = guards_timed();
        }
        // Told as written by this, and read by the caller after.
        if BESIDE.take(block) {
            put_count(block).store(0, std::sync::atomic::Ordering::Relaxed);
        }
        // `skip`: being armed by another asking: told as written and left as
        // it is, neither covered nor noted (G1 above `port_parts`).
        if skip && g.arming.contains(block) && !arming.owns(block) {
            if let Some((from, to)) = run.take() {
                guard_run(&mut g, from, to, later, &mut arming);
            }
            port_count(PS_LEFT, 1);
            continue;
        }
        if g.protected.contains(block) {
            // Read-only by way of another view of its page, or not clean
            // because one could not be made so. (Or clean, and bytes were put
            // in beside the guard: it stays.)
            if let Some((from, to)) = run.take() {
                guard_run(&mut g, from, to, later, &mut arming);
            }
            if g.clean.contains(block) {
                continue;
            }
            let covered = if arming.aliases { cover_armed(&mut g, block, block + 1, &mut arming) } else { cover(&mut g, block, block + 1) };
            if covered {
                g.clean.insert(block);
            }
        } else if g.rearmable(block, rest) {
            run = Some((run.map_or(block, |r| r.0), block + 1));
        } else if let Some((from, to)) = run.take() {
            guard_run(&mut g, from, to, later, &mut arming);
        }
    }
    if let Some((from, to)) = run {
        guard_run(&mut g, from, to, later, &mut arming);
    }
    drop(g);
    if said_later {
        absent_said();
    }
    arming.finish();
    #[cfg(feature = "diagnostics")]
    crate::faultbook::note(crate::faultbook::What::Asked, first, last, written.len() as u64);
    Some(written)
}

/// Whether `[start, end)` is view memory. The title's views lie in
/// placeholders, mapped and unmapped block by block as it streams, so a
/// range can begin in a block that is not mapped right now: the first
/// pages of the range that are there decide. A range with nothing there
/// counts as a view (its blocks are noted absent, and looked at again when
/// the runtime maps them).
///
/// Looking at the first address only took such a range for "not a view":
/// its copy was marked not watched for good and copied whole at every
/// refresh, around its unmapped pages (run 54: 300 such ranges, 570 MB
/// copied a frame for them, 255 copies a frame reading around holes).
/// `VICTORY_GUARD_HOLES=0` looks at the first address only, as before.
fn is_view(start: usize, end: usize) -> bool {
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEM_MAPPED, MEMORY_BASIC_INFORMATION, VirtualQuery,
    };
    static HOLES: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let holes = *HOLES.get_or_init(|| std::env::var_os("VICTORY_GUARD_HOLES").is_none_or(|v| v != "0"));
    let mut at = start;
    loop {
        // SAFETY: plain data filled in by the query.
        let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: a valid out pointer of the right size.
        let n = unsafe { VirtualQuery(at as *const _, &mut info, size_of_val(&info)) };
        if n == 0 {
            return false;
        }
        if info.Type == MEM_MAPPED {
            if crate::perf::skip_view_ask() {
                let base = info.BaseAddress as usize;
                (base / BLOCK..base.saturating_add(info.RegionSize).div_ceil(BLOCK)).for_each(|block| VIEWS.set(block));
            }
            return true;
        }
        // Committed memory that is no view (the title's heaps, ours), or
        // the answer as it was before.
        if info.State == MEM_COMMIT || !holes {
            return false;
        }
        // A hole (a placeholder, or free): on to what follows it.
        let next = (info.BaseAddress as usize).saturating_add(info.RegionSize);
        if next <= at || next >= end {
            return true;
        }
        at = next;
    }
}

/// Makes blocks `[from, to)` read-only and notes them guarded and clean;
/// block by block if they span views, leaving out any that fail, and
/// noting those not committed (unmapped) absent. The same physical pages
/// at every other view of them are made read-only too: a write through
/// one of those is this memory written, and only a fault can say so.
/// `VICTORY_VIEW_GUARD=0` leaves the other views as they are, as before.
fn protect(g: &mut Guards, from: usize, to: usize) {
    let _timed = under(PROTECT);
    #[cfg(feature = "diagnostics")]
    crate::faultbook::note(crate::faultbook::What::Taken, from, to, 0);
    protect_here(g, from, to);
    cover(g, from, to);
    // Read-only now, and what has no other view is guarded alone
    // (`open_unlocked`).
    note_sole(g, from, to);
}

/// [`protect`] of a run [`guard`] found written; with `later`
/// ([`guard_outside`]) and no other view of its pages known, the run is
/// noted read-only and clean now and made so by [`Arming::finish`] once the
/// guards' lock is let go. (Runs with other views are guarded together,
/// under the lock, as before.)
fn guard_run(g: &mut Guards, from: usize, to: usize, later: bool, arming: &mut Arming) {
    let _timed = under(RUN);
    if !later || !elsewhere(from * BLOCK, (to - from) * BLOCK).is_empty() {
        if !later || !arming.aliases {
            if later {
                ALIAS_STATS[ALIAS_RUNS_UNDER].fetch_add((to - from) as u64, std::sync::atomic::Ordering::Relaxed);
            }
            protect(g, from, to);
            return;
        }
        // `alias_protect_unlocked`: the run and its other views, armed.
        arming.with_aliases();
        ALIAS_STATS[ALIAS_RUNS_OUT].fetch_add((to - from) as u64, std::sync::atomic::Ordering::Relaxed);
        arm_run(g, from, to, arming);
        cover_armed(g, from, to, arming);
        return;
    }
    arm_run(g, from, to, arming);
}

/// [`guard_run`]'s notes of a run armed outside the lock.
fn arm_run(g: &mut Guards, from: usize, to: usize, arming: &mut Arming) {
    #[cfg(feature = "diagnostics")]
    crate::faultbook::note(crate::faultbook::What::Taken, from, to, 0);
    // Ahead of the protection (`PROTECTED`), as `protect_here` notes them.
    (from..to).for_each(|block| PROTECTED.set(block));
    g.protected.insert_all(from..to);
    g.clean.insert_all(from..to);
    g.arming.insert_all(from..to);
    arming.runs.push((from, to));
}

/// Told, under the guards' lock, when an asking's blocks are made read-only
/// ([`Arming::finish`]).
static ARMED: Condvar = Condvar::new();

/// `g`, once no block of `[first, last)` is being made read-only by another
/// asking outside the lock ([`Arming`]): such a block is noted clean, and may
/// be writable still. Taken for unwritten now, a write that lands before its
/// guard stands would be in nobody's copy.
fn settled(mut g: Held, first: usize, last: usize) -> Held {
    while g.arming.range(first..last).next().is_some() {
        g = g.wait(&ARMED);
    }
    g
}

/// Runs of blocks `[from, to)` an asking noted read-only and clean, and in
/// `Guards::arming`, whose protection it has yet to change
/// ([`guard_outside`]). After fxceless/victory-fork pull request #1315
/// (`VICTORY_GUARD_OUTSIDE`, by KainanP, GPL-3.0-or-later), carried by hand
/// to this tree's guards.
///
/// Why the answers stay what they were. Until `finish` has made a block
/// read-only, a write to it lands with no fault: the asking's own copy,
/// which reads after `finish` (before [`guard`] returns), holds it. No other
/// asking reads the block meanwhile (they wait, [`settled`]; and the range
/// is held, `ASKING`), and no bit of the light refresh is set for it before
/// ([`publish`]). Whatever opens the block meanwhile ([`open`], [`unguard`],
/// [`title_memory_unmapping`]) notes it in `Guards::disturbed` and leaves it
/// writable; `finish` makes it writable again after its own change, and a
/// write that faults on it in between finds it in `arming` and opens it
/// ([`open`]) like any guarded block. Writes by the kernel do not fault:
/// [`writing`] and [`kernel_writing`] wait until the arming is done.
///
/// With `alias_protect_unlocked` runs with other views
/// are armed too, with the other views they make read-only (`views`, not
/// clean): see the argument above [`ALIAS_STATS`].
#[derive(Default)]
struct Arming {
    /// Runs noted read-only and clean.
    runs: Vec<(usize, usize)>,
    /// Other views of their pages noted read-only (not clean).
    views: Vec<usize>,
    /// (armed block, block whose cleanness rests on its being read-only).
    rests_on: Vec<(usize, usize)>,
    /// Runs with other views are armed too (`alias_protect_unlocked` ([`alias_sides`])).
    aliases: bool,
    /// Counted in [`ALIAS_ARMINGS`] until done.
    counted: bool,
}

impl Arming {
    fn new(aliases: bool) -> Arming {
        let mut arming = Arming::default();
        arming.aliases = aliases;
        arming
    }

    /// Under the guards' lock: this asking arms a run with other views.
    fn with_aliases(&mut self) {
        if !self.counted {
            self.counted = true;
            ALIAS_ARMINGS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }

    /// Whether `block` is armed by this asking.
    fn owns(&self, block: usize) -> bool {
        self.views.contains(&block) || self.runs.iter().any(|&(from, to)| (from..to).contains(&block))
    }

    /// Makes the blocks read-only and takes them out of `arming`. Called
    /// with no lock of the guards held.
    fn finish(mut self) {
        Self::arm(&mut self);
    }

    /// (What is taken of `this` is done; a second call does nothing.)
    fn arm(this: &mut Arming) {
        use windows_sys::Win32::System::Memory::{PAGE_READONLY, VirtualProtect};
        let (runs, views, rests_on, counted) = (
            std::mem::take(&mut this.runs),
            std::mem::take(&mut this.views),
            std::mem::take(&mut this.rests_on),
            std::mem::take(&mut this.counted),
        );
        if runs.is_empty() && views.is_empty() {
            if counted {
                ALIAS_ARMINGS.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            }
            return;
        }
        let set = |from: usize, to: usize| {
            let mut old = 0;
            let timed = protection_timed();
            #[cfg(feature = "diagnostics")]
            let started = std::time::Instant::now();
            // SAFETY: title view memory; only its protection changes.
            let mut done = unsafe {
                VirtualProtect((from * BLOCK) as *const _, (to - from) * BLOCK, PAGE_READONLY, &mut old) != 0
            };
            if done && !crate::lazy::guardable(from * BLOCK, old) {
                // Not for us to guard (as `protect_here`): as it was.
                // SAFETY: as above.
                unsafe { VirtualProtect((from * BLOCK) as *const _, (to - from) * BLOCK, old, &mut old) };
                done = false;
            }
            if done {
                crate::lazy::keep_ahead(from * BLOCK, (to - from) * BLOCK);
            }
            #[cfg(feature = "diagnostics")]
            {
                tally(5, (to - from) as u64);
                tally(8, started.elapsed().as_nanos() as u64);
            }
            protection_changed(timed, false);
            crate::wtaudit::protected(from, to - from, true);
            done
        };
        let mut failed = Vec::new();
        for &(from, to) in &runs {
            if set(from, to) {
                continue;
            }
            // Across views, or a block not there: one at a time.
            for block in from..to {
                if !set(block, block + 1) {
                    failed.push(block);
                }
            }
        }
        // The other views, one block each (as `protect_alias`).
        let mut views_failed = Vec::new();
        let changing = (!views.is_empty()).then(std::time::Instant::now);
        for &block in &views {
            #[cfg(test)]
            if block == FAIL_VIEW_TEST.load(std::sync::atomic::Ordering::SeqCst) {
                views_failed.push(block);
                continue;
            }
            if set(block, block + 1) {
                #[cfg(feature = "diagnostics")]
                crate::faultbook::note(crate::faultbook::What::Alias, block, 0, 0);
            } else {
                views_failed.push(block);
            }
        }
        if let Some(changing) = changing {
            ALIAS_STATS[ALIAS_VIEWS_OUT].fetch_add(views.len() as u64, std::sync::atomic::Ordering::Relaxed);
            ALIAS_STATS[ALIAS_VIEWS_NS].fetch_add(changing.elapsed().as_nanos() as u64, std::sync::atomic::Ordering::Relaxed);
        }
        let done = ArmDone { runs, views, rests_on, failed, views_failed, counted };
        // `port_guard` `free`: the notes now if the lock is
        // free, else by its next holder ([`Held::new`]); not waited for.
        // (But for the first arming with it, which takes the lock as before:
        // [`free_before`].)
        if port_parts().1 && free_before() {
            if let Some(mut held) = guards_if_free() {
                settle_arming(&mut held, done);
                drop(held);
                port_count(PS_NOW, 1);
            } else {
                {
                    let mut left = ARM_DONE.lock().unwrap_or_else(|e| e.into_inner());
                    left.push(done);
                    ARM_DONE_N.store(left.len(), std::sync::atomic::Ordering::SeqCst);
                }
                port_count(PS_QUEUED, 1);
            }
            // (Who waits for it takes the lock again, and settles it first.)
            ARMED.notify_all();
            return;
        }
        let began = std::time::Instant::now();
        let mut held = guards();
        port_count(PS_TAKEN, 1);
        port_count(PS_TAKEN_NS, began.elapsed().as_nanos() as u64);
        settle_arming(&mut held, done);
        drop(held);
        ARMED.notify_all();
    }
}

/// What an arming did with the lock let go ([`Arming::arm`]), for its notes
/// to be settled under the lock ([`settle_arming`]).
struct ArmDone {
    runs: Vec<(usize, usize)>,
    views: Vec<usize>,
    rests_on: Vec<(usize, usize)>,
    /// Blocks of `runs` whose change failed.
    failed: Vec<usize>,
    /// Blocks of `views` whose change failed.
    views_failed: Vec<usize>,
    counted: bool,
}

/// Under the guards' lock: the notes of an arming that is done ([`ArmDone`]),
/// by the arming asking itself or (`port_guard` `free`) by the lock's next
/// holder ([`Held::new`]); the caller tells [`ARMED`] after.
fn settle_arming(g: &mut Guards, done: ArmDone) {
    use windows_sys::Win32::System::Memory::{PAGE_READWRITE, VirtualProtect};
    let ArmDone { runs, views, rests_on, failed, views_failed, counted } = done;
    {
        // What rested on a change that failed is clean no longer (before the
        // asking returns: nothing of it is published yet).
        if !rests_on.is_empty() && !(failed.is_empty() && views_failed.is_empty()) {
            for &(on, block) in &rests_on {
                if failed.contains(&on) || views_failed.contains(&on) {
                    g.clean.remove(block);
                    PUBLISHED.clear(block);
                }
            }
        }
        for &block in &views_failed {
            if g.disturbed.contains(block) {
                // Opened meanwhile: not guarded any more already (and what
                // rested on it was told as written by that).
                continue;
            }
            // Not read-only: as `protect_alias` leaves it.
            g.protected.remove(block);
            g.clean.remove(block);
            PUBLISHED.clear(block);
            SOLE.clear(block);
            PROTECTED.clear(block);
        }
        for &block in &views {
            g.arming.remove(block);
            if g.disturbed.remove(block) {
                let mut old = 0;
                // SAFETY: a block of ours opened while it was being made
                // read-only: writable, as the opening left it.
                unsafe {
                    if VirtualProtect((block * BLOCK) as *const _, BLOCK, PAGE_READWRITE, &mut old) != 0
                        && !crate::lazy::guardable(block * BLOCK, old)
                    {
                        VirtualProtect((block * BLOCK) as *const _, BLOCK, old, &mut old);
                    }
                    crate::lazy::keep_ahead(block * BLOCK, BLOCK);
                }
            }
        }
        let mut uncommitted_until = 0;
        for &block in &failed {
            if g.disturbed.contains(block) {
                // Opened meanwhile: not guarded any more already.
                continue;
            }
            // Not read-only: written at every asking, as `protect_here`
            // leaves it; one that is not there is noted absent.
            g.protected.remove(block);
            g.clean.remove(block);
            PUBLISHED.clear(block);
            SOLE.clear(block);
            PROTECTED.clear(block);
            if block >= uncommitted_until {
                uncommitted_until = uncommitted_end(block);
            }
            if block < uncommitted_until {
                g.absent.insert(block);
                if known_holes() && placeholder(block) {
                    g.held.insert(block);
                }
            }
        }
        for &(from, to) in &runs {
            for block in from..to {
                g.arming.remove(block);
                if g.disturbed.remove(block) {
                    let mut old = 0;
                    // SAFETY: a block of ours opened while it was being made
                    // read-only: writable, as the opening left it.
                    unsafe {
                        if VirtualProtect((block * BLOCK) as *const _, BLOCK, PAGE_READWRITE, &mut old) != 0
                            && !crate::lazy::guardable(block * BLOCK, old)
                        {
                            VirtualProtect((block * BLOCK) as *const _, BLOCK, old, &mut old);
                        }
                        crate::lazy::keep_ahead(block * BLOCK, BLOCK);
                    }
                    crate::wtaudit::protected(block, 1, false);
                }
            }
            // Read-only now, those still guarded (`open_unlocked`).
            note_sole(g, from, to);
        }
        if counted {
            ALIAS_ARMINGS.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        }
    }
}

impl Drop for Arming {
    /// Not finished (a panic on the way): made read-only all the same, or
    /// every later asking of the blocks would wait for good.
    fn drop(&mut self) {
        Self::arm(self);
    }
}

/// Tests: [`guard_outside`] as the environment says (0), off (1), on (2).
#[cfg(test)]
static GUARD_OUTSIDE_TEST: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

#[cfg(test)]
thread_local! {
    /// Tests: [`guard_outside`] for this thread, whatever the others say.
    static GUARD_OUTSIDE_HERE: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// Tests: the other view whose arming fails as if Windows refused it (0: none).
#[cfg(test)]
static FAIL_VIEW_TEST: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

victory_core::launch_var!("VICTORY_GUARD_OUTSIDE", "0", "An asking of view memory protects the blocks it found written outside the guards' lock (1; alt in turn)");

/// Whether an asking of view memory makes the blocks it found written
/// read-only again outside the guards' lock (`VICTORY_GUARD_OUTSIDE=1`; off
/// by default: under it, as before; `alt`: twenty seconds with, twenty
/// without, in turn, each change said in the log; in diagnostics builds
/// `VICTORY_AB` may name it).
///
/// Why (fxceless/victory-fork issue #1083, pull request #1315): the
/// protection changes are most of the time an asking holds the guards'
/// lock, the title's threads wait for that lock at every write fault, and
/// the refreshes spread over the helper threads (`VICTORY_WIDE_REFRESH`)
/// take turns at it, though Windows makes protection changes side by side
/// (there: a wide flush of ~89 MB 11 -> 5.6 ms, all threads' lock waits
/// 61-66 -> 3 ms, in a benchmark). Here runs CG1/T0 show the submitting
/// thread's refreshes at 11.8 ms a frame (97 MB), 5.7 ms a frame of all
/// threads waiting for the guards and 3.5 ms changing protections.
fn guard_outside() -> bool {
    #[cfg(test)]
    if let Some(on) = GUARD_OUTSIDE_HERE.get() {
        return on;
    }
    #[cfg(test)]
    match GUARD_OUTSIDE_TEST.load(std::sync::atomic::Ordering::Relaxed) {
        1 => return false,
        2 => return true,
        _ => {}
    }
    #[cfg(feature = "diagnostics")]
    if let Some(on) = crate::ab::pick("VICTORY_GUARD_OUTSIDE") {
        return on;
    }
    /// 0 off, 1 on, 2 in turn.
    static MODE: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
    match *MODE.get_or_init(|| match std::env::var("VICTORY_GUARD_OUTSIDE").as_deref().map(str::trim) {
        Ok("1") => 1,
        Ok("alt") => 2,
        _ => 0,
    }) {
        0 => false,
        1 => true,
        _ => {
            static EPOCH: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
            let on = (EPOCH.get_or_init(std::time::Instant::now).elapsed().as_secs() / 20) % 2 == 1;
            static LAST: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(2);
            if LAST.swap(u8::from(on), std::sync::atomic::Ordering::Relaxed) != u8::from(on) {
                tracing::info!(
                    "blocks are made read-only again outside the guards' lock from now (VICTORY_GUARD_OUTSIDE=alt): {}",
                    if on { "ON" } else { "off, under the lock as usual" }
                );
            }
            on
        }
    }
}

/// Views of one page past which its views are not guarded together.
pub(crate) const MANY_VIEWS: usize = 64;

/// Whether all the views of a guarded page are guarded together
/// (`VICTORY_VIEW_GUARD`).
fn view_guard() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_VIEW_GUARD").is_none_or(|v| v != "0"))
}

/// Diagnostics: blocks guarded together with their other views, blocks
/// opened because another view of theirs was written, and blocks opened
/// because a view of theirs was mapped; since the start.
#[cfg(feature = "diagnostics")]
pub(crate) static ALIASES: [std::sync::atomic::AtomicU64; 3] = [const { std::sync::atomic::AtomicU64::new(0) }; 3];

/// Of the blocks `[from, to)`, which are read-only by our hand where they
/// can be: every other view of their pages is made read-only too. Where one
/// cannot be (the kernel writes through it now, or the runtime is changing
/// it), a write through it would not be seen: that block is not clean, and
/// told as written at every asking, until it can. Whether all are covered.
fn cover(g: &mut Guards, from: usize, to: usize) -> bool {
    let _timed = under(COVER);
    let mut all = true;
    for (page, others) in elsewhere(from * BLOCK, (to - from) * BLOCK) {
        let block = page / BLOCK;
        if !g.protected.contains(block) {
            continue; // not there, or not ours to guard
        }
        #[cfg(feature = "diagnostics")]
        ALIASES[0].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        // Not guarded alone from here on; one being opened outside the lock
        // is writable at this view soon, so not covered.
        let opened_outside = unsole(block);
        g.aliased.insert(block);
        let mut covered = !opened_outside;
        for other in others {
            covered &= protect_alias(g, other / BLOCK);
        }
        if !covered {
            all = false;
            g.clean.remove(block);
        }
    }
    all
}

/// Makes `block` read-only: another view of a page a copy is about to take
/// through its own, so that a write through this one faults too. It is not
/// noted clean: the copies of title memory at this view have not taken the
/// page ([`guard`] tells such a block as written, then notes it clean).
/// One that is clean stays so: had the page been written since its copies
/// took it, [`open`] would have opened it. Whether it is read-only now.
fn protect_alias(g: &mut Guards, block: usize) -> bool {
    let _timed = under(ALIAS);
    use windows_sys::Win32::System::Memory::{PAGE_READONLY, PAGE_READWRITE, VirtualProtect};
    g.aliased.insert(block);
    if g.protected.contains(block) {
        // (Unless it is being opened outside the lock, `open_unlocked`: its
        // notes may not be settled yet. Nor while an asking makes it
        // read-only outside the lock with other views, `alias_protect_unlocked`:
        // should that fail, this would not be told.)
        return !unsole(block) && !armed_with_aliases(g, block);
    }
    // (Nor one an asking is making read-only outside the lock with other
    // views under way, opened meanwhile: that asking makes it writable
    // again when it is done, `Arming`.)
    if g.left_alone(block) || g.rests(block, rest()) || busy(block) || armed_with_aliases(g, block) {
        return false;
    }
    // Ahead of the protection.
    PROTECTED.set(block);
    let mut old = 0;
    let timed = protection_timed();
    #[cfg(feature = "diagnostics")]
    let started = std::time::Instant::now();
    // SAFETY: title view memory; only its protection changes.
    let done = unsafe { VirtualProtect((block * BLOCK) as *const _, BLOCK, PAGE_READONLY, &mut old) } != 0;
    #[cfg(feature = "diagnostics")]
    {
        tally(5, 1);
        tally(8, started.elapsed().as_nanos() as u64);
    }
    protection_changed(timed, true);
    crate::wtaudit::protected(block, 1, true);
    if done && crate::lazy::guardable(block * BLOCK, old) {
        crate::lazy::keep_ahead(block * BLOCK, BLOCK);
        g.protected.insert(block);
        #[cfg(feature = "diagnostics")]
        crate::faultbook::note(crate::faultbook::What::Alias, block, 0, 0);
        return true;
    }
    if done {
        // Not for us to guard: as it was.
        // SAFETY: as above.
        unsafe { VirtualProtect((block * BLOCK) as *const _, BLOCK, old, &mut old) };
    }
    PROTECTED.clear(block);
    false
}

/// [`protect`] for one range, without the other views of its pages.
fn protect_here(g: &mut Guards, from: usize, to: usize) {
    let _timed = under(HERE);
    use windows_sys::Win32::System::Memory::{PAGE_READONLY, PAGE_READWRITE, VirtualProtect};
    let set = |from: usize, to: usize| {
        let mut old = 0;
        let timed = protection_timed();
        #[cfg(feature = "diagnostics")]
        let started = std::time::Instant::now();
        // SAFETY: title view memory; only its protection changes.
        let mut done = unsafe {
            VirtualProtect(
                (from * BLOCK) as *const _,
                (to - from) * BLOCK,
                PAGE_READONLY,
                &mut old,
            ) != 0
        };
        if done && !crate::lazy::guardable(from * BLOCK, old) {
            // What is there is not for us to guard (code, or memory the
            // title protects itself): as it was.
            // SAFETY: as above.
            unsafe { VirtualProtect((from * BLOCK) as *const _, (to - from) * BLOCK, old, &mut old) };
            done = false;
        }
        if done {
            crate::lazy::keep_ahead(from * BLOCK, (to - from) * BLOCK);
        }
        #[cfg(feature = "diagnostics")]
        {
            tally(5, (to - from) as u64);
            tally(8, started.elapsed().as_nanos() as u64);
        }
        protection_changed(timed, true);
        crate::wtaudit::protected(from, to - from, true);
        done
    };
    let note = |g: &mut Guards, from: usize, to: usize| {
        g.protected.insert_all(from..to);
        g.clean.insert_all(from..to);
    };
    // Ahead of the protection (`PROTECTED`).
    (from..to).for_each(|block| PROTECTED.set(block));
    if set(from, to) {
        note(g, from, to);
        return;
    }
    let mut uncommitted_until = from;
    for block in from..to {
        // (Not one question a block of a region that is not there.)
        if block >= uncommitted_until && set(block, block + 1) {
            note(g, block, block + 1);
            continue;
        }
        PROTECTED.clear(block);
        if block >= uncommitted_until {
            uncommitted_until = uncommitted_end(block);
            #[cfg(feature = "diagnostics")]
            tally(9, 1);
        }
        if block < uncommitted_until {
            g.absent.insert(block);
            if known_holes() && placeholder(block) {
                g.held.insert(block);
            }
        }
    }
}

/// The end (exclusive) of the whole uncommitted blocks starting at `block`.
fn uncommitted_end(block: usize) -> usize {
    use windows_sys::Win32::System::Memory::{
        MEM_FREE, MEM_RESERVE, MEMORY_BASIC_INFORMATION, VirtualQuery,
    };
    // SAFETY: plain data filled in by the query.
    let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: a valid out pointer of the right size.
    let n = unsafe { VirtualQuery((block * BLOCK) as *const _, &mut info, size_of_val(&info)) };
    if n != 0 && matches!(info.State, MEM_RESERVE | MEM_FREE) {
        (info.BaseAddress as usize).saturating_add(info.RegionSize) / BLOCK
    } else {
        block
    }
}

/// Gives write access back to the guarded blocks of `[start, end)` and
/// notes them written; how many there were. The same physical pages at
/// every other view of them are written by that too (the write that faulted,
/// or is ours, `crate::host::copy_mapped`, goes through one view): they are
/// clean no longer, whether they are opened as well ([`open_one_view`]) or
/// not.
fn open(g: &mut Guards, start: usize, end: usize) -> usize {
    let _timed = under(OPEN);
    let (first, last) = (start / BLOCK, end.div_ceil(BLOCK));
    if first >= last {
        return 0;
    }
    // One block no other view shows, that no asking is making read-only
    // outside the lock: what the rest does for it, without gathering lists
    // (the fault handler's case; fxceless #1400 via Vice-Tay #101).
    if first + 1 == last && !g.aliased.contains(first) && !g.arming.contains(first) {
        if g.protected.contains(first) {
            unguard(g, &[first]);
            return 1;
        }
        return 0;
    }
    let mut blocks: Vec<usize> = g.protected.range(first..last).collect();
    // Being made read-only by an asking outside the lock ([`Arming`]) and
    // no longer noted guarded (opened before, and perhaps read-only again):
    // opened as any guarded block.
    if g.arming.range(first..last).next().is_some() {
        let arming: Vec<usize> = g.arming.range(first..last).filter(|&b| !g.protected.contains(b)).collect();
        blocks.extend(arming);
        blocks.sort_unstable();
    }
    let here = blocks.len();
    let aliased: Vec<usize> = g.aliased.range(first..last).collect();
    if !aliased.is_empty() {
        let one = open_one_view();
        for block in aliased {
            g.aliased.remove(block);
            for other in crate::inplace::pages_of(block * BLOCK) {
                let other = other / BLOCK;
                if one {
                    // Before the first can be written.
                    g.clean.remove(other);
                    PUBLISHED.clear(other);
                    continue;
                }
                g.aliased.remove(other);
                if !(first..last).contains(&other) && g.protected.contains(other) {
                    blocks.push(other);
                }
            }
        }
        #[cfg(feature = "diagnostics")]
        ALIASES[1].fetch_add((blocks.len() - here) as u64, std::sync::atomic::Ordering::Relaxed);
    }
    unguard(g, &blocks);
    here
}

/// The blocks a write fault noted open under the guards' lock and whose
/// protection it changes after letting go ([`open_alone_finish`],
/// [`guard_lock_split`]), and how many there are (none: no look at the
/// bits). Set under the lock, cleared with no lock held once the block is
/// writable.
///
/// Why the answers stay what they were. Every note (`protected`, `clean`,
/// [`PUBLISHED`]) changes under the lock before the page turns writable, as
/// [`unguard`] does it; [`PROTECTED`] stays set until it is, as there. While
/// the bit is set nobody makes the block read-only again: [`guard`] tells it
/// as written and leaves it (as a block the kernel writes), and
/// [`protect_alias`] does not cover with it. So no re-arm can come between
/// our note and our protection change and be undone by it (a block noted
/// clean and left writable: a lost write). Who needs the block writable
/// waits for the bit: another fault on it ([`install`]), the kernel's writes
/// ([`writing`], [`kernel_writing`]), and a change of what is mapped there
/// ([`title_memory_changed`]), so our change never lands on other memory.
/// Aliased blocks and blocks being armed outside the lock keep the locked
/// path (Biskwit 7dfa5eb9 lost a write opening aliased pages without it).
static OPENING: Bits = Bits::new();
static OPENING_N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Of the guards' lock since the last line, all threads: takes that waited
/// and nanoseconds waited ([`guards`]); openings outside the lock (their
/// protection changes); waits for such an opening and their nanoseconds.
static SPLIT_STATS: [std::sync::atomic::AtomicU64; 5] = [const { std::sync::atomic::AtomicU64::new(0) }; 5];
const SPLIT_WAITS: usize = 0;
const SPLIT_OPENS: usize = 2;
const SPLIT_OPENING_WAITS: usize = 3;

fn split_note(what: usize, began: std::time::Instant) {
    use std::sync::atomic::Ordering::Relaxed;
    SPLIT_STATS[what].fetch_add(1, Relaxed);
    SPLIT_STATS[what + 1].fetch_add(began.elapsed().as_nanos() as u64, Relaxed);
}

/// Tests: [`guard_lock_split`] on while a test asks for it (not 0).
#[cfg(test)]
static GUARD_LOCK_SPLIT_TEST: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

#[cfg(test)]
thread_local! {
    /// Tests: [`guard_lock_split`] off on this thread whatever other tests
    /// ask (to show the old path's behaviour beside theirs).
    static SPLIT_OFF_HERE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Tests: the block whose opening (under the lock or outside it) takes
/// that many ms longer, as a starved thread's protection change would (0:
/// none).
#[cfg(test)]
static SLOW_OPEN_TEST: [std::sync::atomic::AtomicUsize; 2] = [const { std::sync::atomic::AtomicUsize::new(0) }; 2];

/// Tests: held by the test that sets [`SLOW_OPEN_TEST`].
#[cfg(test)]
static SLOW_OPEN_ONE: Mutex<()> = Mutex::new(());

#[cfg(test)]
fn slow_open_in_test(block: usize) {
    use std::sync::atomic::Ordering::SeqCst;
    if block != 0 && SLOW_OPEN_TEST[0].load(SeqCst) == block {
        std::thread::sleep(std::time::Duration::from_millis(SLOW_OPEN_TEST[1].load(SeqCst) as u64));
    }
}

/// Whether a write fault on one guarded block no other view shows changes
/// its protection outside the guards' lock (`crate::perf::guard_lock_split`,
/// off by default: under it, as before).
fn guard_lock_split() -> bool {
    #[cfg(test)]
    {
        !SPLIT_OFF_HERE.get() && GUARD_LOCK_SPLIT_TEST.load(std::sync::atomic::Ordering::SeqCst) != 0
    }
    #[cfg(not(test))]
    {
        crate::perf::guard_lock_split()
    }
}

fn opening(block: usize) -> bool {
    opening_any(block, block + 1)
}

fn opening_any(first: usize, last: usize) -> bool {
    OPENING_N.load(std::sync::atomic::Ordering::SeqCst) != 0 && OPENING.any(first, last)
}

/// Waits, with no lock of the guards held, until no block of
/// `[first, last)` is being opened outside the lock; whether one was.
#[track_caller]
fn wait_opening(first: usize, last: usize) -> bool {
    if !opening_any(first, last) {
        return false;
    }
    let began = std::time::Instant::now();
    if map_decouple() >= 3 {
        wait_opening_sleeping(first, last, began, std::panic::Location::caller());
        split_note(SPLIT_OPENING_WAITS, began);
        return true;
    }
    let mut spins = 0u32;
    while opening_any(first, last) {
        spins += 1;
        if spins < 64 {
            std::hint::spin_loop();
        } else {
            std::thread::yield_now();
        }
    }
    split_note(SPLIT_OPENING_WAITS, began);
    submitwait::note_opening(began);
    true
}

/// [`wait_opening`] with `map_decouple=3`: spinning, then giving the
/// processor up, and after 20 ms sleeping 0.2 ms between looks (the opener
/// may be a thread at idle priority that waits for a processor: waiters
/// that spin take it from it). Noted for the freeze holder as a wait for
/// "an opening" at `site`, whose holder is the opener; counted.
fn wait_opening_sleeping(first: usize, last: usize, began: std::time::Instant, site: &'static std::panic::Location<'static>) {
    use std::sync::atomic::Ordering::Relaxed;
    let waiting = crate::holders::waiting(crate::holders::Lock::Opening, true, site);
    let (mut spins, mut slept) = (0u32, false);
    while opening_any(first, last) {
        spins += 1;
        if spins < 64 {
            std::hint::spin_loop();
        } else if began.elapsed() < std::time::Duration::from_millis(20) {
            std::thread::yield_now();
        } else {
            slept = true;
            std::thread::sleep(std::time::Duration::from_micros(200));
        }
    }
    drop(waiting);
    DECOUPLED[16].fetch_add(1, Relaxed);
    DECOUPLED[17].fetch_max(began.elapsed().as_nanos() as u64, Relaxed);
    DECOUPLED[18].fetch_add(u64::from(slept), Relaxed);
}

/// Whether a fault's opening of `block` may change the protection outside
/// the lock: [`open`]'s one-block case (guarded, no other view, not being
/// armed outside the lock).
fn open_alone_here(g: &Guards, block: usize) -> bool {
    g.protected.contains(block) && !g.aliased.contains(block) && !g.arming.contains(block)
}

/// [`unguard`]'s notes for `block`, under the lock, and the block noted in
/// [`OPENING`] before the lock is let go. Whether it was: not if an opening
/// outside the lock ([`open_unlocked`]) claimed the bit meanwhile (it finds
/// [`SOLE`] cleared here and lets it go; the caller opens under the lock).
fn open_alone_note(g: &mut Guards, block: usize) -> bool {
    let _timed = under(OPEN);
    OPENING_N.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    SOLE.clear(block);
    if !OPENING.claim(block) {
        OPENING_N.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        return false;
    }
    g.protected.remove(block);
    g.clean.remove(block);
    PUBLISHED.clear(block);
    true
}

victory_core::launch_var!("VICTORY_SMALL_MAP_OPEN", "0", "A block mapped smaller than itself opens the pages that exist, a run at a time (1)");

/// Whether a block whose mapping is smaller than the block opens the pages
/// that exist, one run at a time (`VICTORY_SMALL_MAP_OPEN=1`; unset: as
/// before, a failed protection change over the whole block is not looked at
/// again, the write faults again and again).
fn small_map_open() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("VICTORY_SMALL_MAP_OPEN").is_ok_and(|v| v == "1"))
}

/// `VirtualProtect` over all of `block` failed: part of it is not committed
/// (the title's mapping there is smaller than a block). Gives write access
/// to the committed read-only runs inside the block, the block's own and no
/// further; whether any opened.
fn open_small_map(block: usize) -> bool {
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEMORY_BASIC_INFORMATION, PAGE_READONLY, PAGE_READWRITE, VirtualProtect, VirtualQuery,
    };
    let (start, end) = (block * BLOCK, block * BLOCK + BLOCK);
    let mut page = start;
    let mut any = false;
    while page < end {
        // SAFETY: plain data filled in by the query.
        let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: a valid out pointer of the right size.
        let asked = unsafe { VirtualQuery(page as *const _, &mut info, size_of_val(&info)) };
        let next = if asked == 0 {
            page + 4096
        } else {
            (info.BaseAddress as usize).saturating_add(info.RegionSize).max(page + 4096)
        };
        if asked != 0 && info.State == MEM_COMMIT && info.Protect == PAGE_READONLY {
            let run = next.min(end) - page;
            let mut old = 0;
            // SAFETY: committed read-only pages inside our block, asked about
            // just above.
            if unsafe { VirtualProtect(page as *const _, run, PAGE_READWRITE, &mut old) } != 0 {
                any = true;
            }
        }
        page = next;
    }
    any
}

/// Log only: write faults at one block base in a row ([`note_refault`]).
static REFAULT_BASE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(usize::MAX);
static REFAULT_N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Counts the write faults one after another at the same block base, and
/// says so at 8, 16, 32 ... of them: a block whose protection change did not
/// take (a mapping smaller than the block, `VICTORY_SMALL_MAP_OPEN`) writes
/// and faults again at once. Returns the count. Counts only, changes nothing.
fn note_refault(block: usize) -> u64 {
    use std::sync::atomic::Ordering::Relaxed;
    if REFAULT_BASE.swap(block * BLOCK, Relaxed) != block * BLOCK {
        REFAULT_N.store(1, Relaxed);
        return 1;
    }
    let n = REFAULT_N.fetch_add(1, Relaxed) + 1;
    if n >= 8 && n.is_power_of_two() {
        tracing::warn!(base = format_args!("{:#x}", block * BLOCK), "a write fault at the same block base refaulted {n} times");
    }
    n
}

/// [`unguard`]'s protection change for `block`, with no lock held, after
/// [`open_alone_note`].
fn open_alone_finish(block: usize) {
    use windows_sys::Win32::System::Memory::{PAGE_READWRITE, VirtualProtect};
    let mut old = 0;
    let timed = protection_timed();
    #[cfg(test)]
    slow_open_in_test(block);
    // SAFETY: a block we made read-only; nobody guards it again or maps
    // other memory there before `OPENING` is cleared.
    unsafe {
        if VirtualProtect((block * BLOCK) as *const _, BLOCK, PAGE_READWRITE, &mut old) != 0 {
            if !crate::lazy::guardable(block * BLOCK, old) {
                VirtualProtect((block * BLOCK) as *const _, BLOCK, old, &mut old);
            }
        } else if small_map_open() {
            open_small_map(block);
        }
        crate::lazy::keep_ahead(block * BLOCK, BLOCK);
    }
    protection_changed(timed, false);
    crate::wtaudit::protected(block, 1, false);
    PROTECTED.clear(block);
    OPENING.clear(block);
    OPENING_N.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    SPLIT_STATS[SPLIT_OPENS].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

// --- Opening for writing with no take of the guards' lock ----------------
//
// `open_unlocked` (`VICTORY_OPEN_UNLOCKED`, live, default
// 0: as before). After trustno1-coder/VIctory-NVIDIA #3604 (mstrmoos): the
// title's copies that open a guarded block before writing it
// ([`opened_for_writing`]) waited 346 ms for the guards' lock over three
// frames, for protection changes of 0.2 ms.
//
// The console's contract: a store of the title's to memory the GPU reads never traps and never
// waits for another thread; the GPU is owed it from the next point the
// title orders it by (a submission, or a GPU wait on a value it wrote). So
// an opening outside the lock must keep two things: the write is never
// lost (every asking that begins after the write lands tells the block as
// written, through this view and every other view of its pages), and no
// asking takes the block for clean and leaves it writable.
//
// How (the argument, step by step):
// 1. Only a block in [`SOLE`] is opened so: guarded by our hand, read-only,
//    its notes settled, no other view of its pages known, not being armed.
//    The bit is set under the lock and taken by one thread alone: an
//    opener's take, or a clear under the lock by whatever changes one of
//    those facts ([`unsole`]).
// 2. The opener claims the block's [`OPENING`] bit (one owner, the faults'
//    openings under the lock claim it too) before it takes [`SOLE`]. Under
//    the lock, [`unsole`] clears [`SOLE`] before it looks at [`OPENING`] and
//    [`UNSETTLED`] ([`busy`]). All four are sequentially consistent: either
//    the lock's clear came first and the opener's take fails (it lets go of
//    its claim and goes the locked way), or the opener's claim came first
//    and the lock sees the block busy.
// 3. Before the protection changes, the block is told as written where no
//    lock is needed: [`UNSETTLED`] is set and queued ([`SETTLE`]), [`BESIDE`]
//    is set and [`PUBLISHED`] cleared after it (as [`put_beside`] tells a
//    write: an asking that is publishing the block finds the one or the
//    other). Then the protection changes ([`open_alone_finish`]), and
//    [`PROTECTED`] and [`OPENING`] are cleared.
// 4. The next take of the lock, whoever's, settles the notes first
//    ([`settle_unlocked`] in `Held::new`): `protected` and `clean` go, the
//    block rests as after a fault. Only a holder that took the lock before
//    the opener's step 3 sees the old notes: whatever it reads of the block
//    meanwhile is a read that came before the write; whatever it tells clean
//    is settled by the next take before anyone asks again; whatever it
//    publishes after the step is cleared by the [`BESIDE`] rule. What it
//    may not do is take the block for read-only for another view's sake:
//    [`cover`] and [`protect_alias`] ask [`unsole`] first.
// 5. A busy block is not guarded again ([`guard`], [`protect_alias`]): no
//    arming comes between the opener's notes and its protection change, and
//    the settling never lands on a block guarded anew (whose notes it would
//    take away while it is read-only).
// 6. A change of what is mapped there, or a free, waits for openings of its
//    range after it has cleared their [`SOLE`] bits ([`title_memory_changed`],
//    [`title_memory_freed`]); kernel writes open under the lock and wait
//    after, as before. So no protection change lands on other memory.
// Aliased blocks, blocks being armed, and a full queue keep the locked path.

/// The blocks [`open_unlocked`] may open: see the argument above. Set under
/// the guards' lock with the switch on ([`note_sole`]); taken by an opener;
/// cleared under the lock wherever a block stops being guarded alone.
static SOLE: Bits = Bits::new();

/// Whether a bit of [`SOLE`] was ever set (until then the clears over the
/// ranges of a change of mapping are skipped).
static SOLE_EVER: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The blocks opened outside the lock whose notes no take of the lock has
/// settled yet ([`settle_unlocked`]). Set before the protection change,
/// cleared when settled, only then.
static UNSETTLED: Bits = Bits::new();

/// The openings outside the lock to settle: the block + 1; 0 a free slot;
/// [`RESERVED`] one an opener is filling.
static SETTLE: [std::sync::atomic::AtomicUsize; 256] = [const { std::sync::atomic::AtomicUsize::new(0) }; 256];
const RESERVED: usize = usize::MAX;
/// Slots of [`SETTLE`] filled (or about to be): none, no look at them.
static SETTLE_N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
/// Where the next opener begins to look for a free slot.
static SETTLE_NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Of [`opened_for_writing`] since the last frame line: blocks opened with
/// no take of the lock; blocks found open or being opened (no take either);
/// takes of the lock (the old path, the switch off or declined); of those,
/// declined by [`open_unlocked`] (aliased, being armed, not settled, the
/// queue full).
static OPENS: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];

#[cfg(test)]
static OPEN_UNLOCKED_TEST: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

#[cfg(test)]
thread_local! {
    /// Tests: [`open_unlocked_on`] for this thread, whatever the others say.
    static OPEN_UNLOCKED_HERE: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
    /// Tests: the views' race (`writes_to_views_are_not_lost`) runs with
    /// the switch on, and its writers open blocks for writing at times.
    static OPEN_FIRST_IN_TEST: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// `open_unlocked` (`crate::perf::OPEN_UNLOCKED`): read at each opening for
/// writing and wherever a block is noted guarded alone.
fn open_unlocked_on() -> bool {
    #[cfg(test)]
    {
        if let Some(on) = OPEN_UNLOCKED_HERE.get() {
            return on;
        }
        if OPEN_UNLOCKED_TEST.load(std::sync::atomic::Ordering::SeqCst) != 0 {
            return true;
        }
    }
    crate::perf::OPEN_UNLOCKED.on()
}

/// Whether `block` is being opened outside the lock, or was and is not
/// settled: not to be guarded again yet.
fn busy(block: usize) -> bool {
    opening(block) || UNSETTLED.any(block, block + 1)
}

/// Under the guards' lock: `block` is no longer to be opened outside it;
/// whether such an opening has it already ([`busy`]). (In this order: see
/// the argument above, step 2.)
fn unsole(block: usize) -> bool {
    SOLE.clear(block);
    busy(block)
}

/// Under the guards' lock, with the switch on: the blocks of `[from, to)`
/// that are guarded alone (read-only by our hand, no other view of their
/// pages known, not being armed, not busy) may be opened outside it.
fn note_sole(g: &Guards, from: usize, to: usize) {
    if !open_unlocked_on() {
        return;
    }
    for block in g.protected.range(from..to) {
        if !g.aliased.contains(block) && !g.arming.contains(block) && !busy(block) {
            SOLE.set(block);
            SOLE_EVER.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

/// Under the guards' lock, before what is mapped at `[first, last)`
/// changes: none of its blocks is opened outside the lock from now on (the
/// caller still waits for those under way, [`opening_any`]).
fn shut_unlocked(g: &Guards, first: usize, last: usize) {
    if SOLE_EVER.load(std::sync::atomic::Ordering::Relaxed) {
        for block in g.protected.range(first..last) {
            SOLE.clear(block);
        }
    }
}

/// A free slot of [`SETTLE`], reserved.
fn settle_reserve() -> Option<&'static std::sync::atomic::AtomicUsize> {
    use std::sync::atomic::Ordering::{Relaxed, SeqCst};
    let from = SETTLE_NEXT.fetch_add(1, Relaxed);
    (0..SETTLE.len()).map(|i| &SETTLE[(from + i) % SETTLE.len()]).find(|slot| {
        slot.load(Relaxed) == 0 && slot.compare_exchange(0, RESERVED, SeqCst, Relaxed).is_ok()
    })
}

/// Under the guards' lock, at every take ([`Held::new`]): the notes of the
/// blocks opened outside it, as [`open_alone_note`] makes them.
fn settle_unlocked(g: &mut Guards) {
    use std::sync::atomic::Ordering::SeqCst;
    for slot in &SETTLE {
        let v = slot.load(SeqCst);
        if v == 0 || v == RESERVED || slot.compare_exchange(v, 0, SeqCst, SeqCst).is_err() {
            continue;
        }
        SETTLE_N.fetch_sub(1, SeqCst);
        let block = v - 1;
        if UNSETTLED.take(block) {
            g.protected.remove(block);
            g.clean.remove(block);
            PUBLISHED.clear(block);
            g.opened(block);
        }
    }
}

/// What [`open_unlocked`] did.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Unlocked {
    /// Opened, with no take of the lock.
    Opened,
    /// Not guarded: nothing to open.
    Open,
    /// Another thread is opening it.
    Another,
    /// Not guarded alone (or the queue is full): for the locked path.
    Declined,
}

/// Opens `block` for a write of the title's with no take of the guards'
/// lock, if it is guarded alone ([`SOLE`]); the steps of the argument above.
#[track_caller]
fn open_unlocked(block: usize) -> Unlocked {
    use std::sync::atomic::Ordering::SeqCst;
    if !PROTECTED.any(block, block + 1) {
        return Unlocked::Open;
    }
    if !SOLE.any(block, block + 1) {
        return Unlocked::Declined;
    }
    let Some(slot) = settle_reserve() else {
        return Unlocked::Declined;
    };
    OPENING_N.fetch_add(1, SeqCst);
    if !OPENING.claim(block) {
        OPENING_N.fetch_sub(1, SeqCst);
        slot.store(0, SeqCst);
        return Unlocked::Another;
    }
    if !SOLE.take(block) {
        // Not alone any more (or another opener's): the claim let go.
        OPENING.clear(block);
        OPENING_N.fetch_sub(1, SeqCst);
        slot.store(0, SeqCst);
        return Unlocked::Declined;
    }
    UNSETTLED.set(block);
    SETTLE_N.fetch_add(1, SeqCst);
    slot.store(block + 1, SeqCst);
    BESIDE.set(block);
    PUBLISHED.clear(block);
    // For the freeze holder, as a fault's opening at `map_decouple=3`.
    let opener = if map_decouple() >= 3 {
        crate::holders::holding(crate::holders::Lock::Opening, true, std::panic::Location::caller())
    } else {
        crate::holders::Token::none()
    };
    open_alone_finish(block);
    drop(opener);
    Unlocked::Opened
}

/// For the frame line: the guards' lock per frame, all threads.
pub(crate) fn guard_lock_line(frames: f64) -> String {
    let [waits, wait_ns, opens, opening_waits, opening_ns] =
        [0, 1, 2, 3, 4].map(|i| SPLIT_STATS[i].swap(0, std::sync::atomic::Ordering::Relaxed) as f64 / frames.max(1.0));
    let opens_now = [0, 1, 2, 3].map(|i| OPENS[i].swap(0, std::sync::atomic::Ordering::Relaxed) as f64 / frames.max(1.0));
    let aliased_now = [0, 1, 2, 3, 4, 5, 6, 7].map(|i| ALIAS_STATS[i].swap(0, std::sync::atomic::Ordering::Relaxed) as f64 / frames.max(1.0));
    let port_now: [f64; 10] = std::array::from_fn(|i| PORT_STATS[i].swap(0, std::sync::atomic::Ordering::Relaxed) as f64 / frames.max(1.0));
    format!(
        "guards' lock per frame, all threads: {waits:.0} takes waited {:.2} ms; guard_lock_split={}: {opens:.0} protection changes outside the lock, {opening_waits:.1} waits for such an opening {:.3} ms; {}; {}; {}",
        wait_ns / 1e6,
        u8::from(guard_lock_split()),
        opening_ns / 1e6,
        open_unlocked_part(open_unlocked_on(), opens_now),
        alias_protect_part(alias_protect_text(), aliased_now),
        port_guard_part(port_text(), port_now),
    )
}

// --- Aliased blocks: protection changes outside the guards' lock -----------
//
// `alias_protect_unlocked` (`VICTORY_ALIAS_PROTECT_UNLOCKED`,
// live, default 0: as before). After trustno1-coder/VIctory-NVIDIA #3760
// (ScymicX): the protection changes of blocks whose page other views show
// too (primary and other views) were all made under the guards' lock. Batch 8
// (heavy spot): 482 takes of the lock waited 27.2 ms a frame, and 5,040 of
// the 5,081 faults a frame that still opened under the lock were of such
// blocks (the split, `open_alone`, leaves them under it).
//
// The console's contract (mapping physical pages): one physical page may show at several addresses, with the same caching; a
// store through one is there, at once, through every other; mapping over
// mapped pages replaces them. So what an asking tells must be true of every
// view at once, and a protection change must never land on what the runtime
// maps at the address after it unmapped or freed the view.
//
// What is kept, step by step:
// 1. A fault (with the split on) on an aliased block notes, under the lock,
//    what [`open`] notes for it: the block and, if [`open_one_view`] is off,
//    every other guarded view of its page are no longer guarded nor clean,
//    nor known by their bits; with it on, the other views stay read-only and
//    are no longer clean. All before any view is writable. Each block whose
//    protection changes has its [`OPENING`] bit claimed under the lock (all
//    or none: one already claimed, or a view being armed, and the locked
//    path runs), and the changes are made after letting go
//    ([`open_aliased_note`], [`open_alone_finish`]). While the bit is set
//    nobody guards the block again ([`busy`]), [`protect_alias`] does not
//    take it for read-only, a fault on it waits, and so do the kernel's
//    writes and a change of mapping or a free of its range
//    ([`title_memory_changed`], [`title_memory_freed`]): no protection lands
//    on other memory.
// 2. An asking (with [`guard_outside`]) arms a run with other views as it
//    arms one without ([`Arming`]): the run is noted read-only and clean and
//    in `arming` under the lock; so is each other view it makes read-only
//    ([`alias_note`]), which is not clean. Who takes a block for read-only
//    for the sake of another (its cover) and finds it armed by another
//    asking does not count it ([`protect_alias`]); the asking's own armed
//    blocks are counted, and noted as what that block's cleanness rests on
//    (`Arming::rests_on`). Every change is made after letting go. Then,
//    under the lock: a change that failed takes the block out (not guarded,
//    not clean) and every block that rested on it is clean no longer, before
//    the asking returns and before anything is published of it; a block
//    opened meanwhile is made writable again.
// 3. Until then a write through any view lands with no fault and is in the
//    asking's own copy, which reads after the changes (the views are the
//    same bytes); other askings of the blocks wait ([`settled`]); the kernel's
//    writes wait; a change of mapping or a free of a range with an armed
//    block waits for the arming while one with other views is under way
//    (`ALIAS_ARMINGS`), so no protection lands on other memory there either.

/// Of `alias_protect_unlocked` ([`alias_sides`]) since the last line: aliased blocks a write
/// fault opened outside the lock; aliased blocks a fault opened under it
/// (the switch off, the split off, or fallen back: a view being armed or
/// being opened by another); blocks of runs with other views an asking
/// armed outside the lock; other views it made read-only outside the lock;
/// blocks of runs with other views made read-only under the lock.
/// And nanoseconds: of those faults' notes under the lock (the views looked
/// up, `open_aliased_note`), of their protection changes outside it, of the
/// other views' changes of the askings.
static ALIAS_STATS: [std::sync::atomic::AtomicU64; 8] = [const { std::sync::atomic::AtomicU64::new(0) }; 8];
const ALIAS_FAULTS_OUT: usize = 0;
const ALIAS_FAULTS_UNDER: usize = 1;
const ALIAS_RUNS_OUT: usize = 2;
const ALIAS_VIEWS_OUT: usize = 3;
const ALIAS_RUNS_UNDER: usize = 4;
const ALIAS_NOTES_NS: usize = 5;
const ALIAS_CHANGES_NS: usize = 6;
const ALIAS_VIEWS_NS: usize = 7;

/// Askings with an arming of a run with other views under way ([`Arming`]):
/// while there are any, a change of mapping and a free wait for the armings
/// of their range, and [`protect_alias`] does not count an armed block.
/// Always 0 with the switch off.
static ALIAS_ARMINGS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

#[cfg(test)]
thread_local! {
    /// Tests: `alias_protect_unlocked` ([`alias_sides`]) for this thread, whatever the switch says.
    static ALIAS_HERE: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// `alias_protect_unlocked` (`crate::perf::ALIAS_PROTECT_UNLOCKED`), read once
/// a fault and once an asking: whether a fault's side (opening) and an
/// asking's side (arming) change the protection of aliased blocks outside
/// the lock (`1`: both; `fault`, `guard`: that side alone).
fn alias_sides() -> (bool, bool) {
    #[cfg(test)]
    if let Some(on) = ALIAS_HERE.get() {
        return (on, on);
    }
    match crate::perf::ALIAS_PROTECT_UNLOCKED.now_text() {
        "1" => (true, true),
        "fault" => (true, false),
        "guard" => (false, true),
        _ => (false, false),
    }
}

/// For the frame line: the switch's choice now.
fn alias_protect_text() -> &'static str {
    #[cfg(test)]
    if let Some(on) = ALIAS_HERE.get() {
        return if on { "1" } else { "0" };
    }
    crate::perf::ALIAS_PROTECT_UNLOCKED.now_text()
}

/// [`guard_lock_line`]'s part of [`ALIAS_STATS`], per frame.
fn alias_protect_part(
    on: &str,
    [faults_out, faults_under, runs_out, views_out, runs_under, notes_ns, changes_ns, views_ns]: [f64; 8],
) -> String {
    format!(
        "alias_protect_unlocked={on}: aliased faults {faults_out:.1} protected unlocked (notes {:.3} ms under the lock, changes {:.3} ms outside), {faults_under:.1} under the lock (fell back or off); aliased guards {runs_out:.1} blocks armed outside the lock ({views_out:.1} other views, {:.3} ms), {runs_under:.1} under it",
        notes_ns / 1e6,
        changes_ns / 1e6,
        views_ns / 1e6,
    )
}

/// Whether `block` is being made read-only by an asking outside the lock
/// with other views under way: not to be counted on as read-only by another.
fn armed_with_aliases(g: &Guards, block: usize) -> bool {
    ALIAS_ARMINGS.load(std::sync::atomic::Ordering::SeqCst) != 0 && g.arming.contains(block)
}

/// Under the guards' lock, with the switch on: a fault on aliased `block`
/// noted as [`open`] notes it (all views before any is writable), each block
/// whose protection is to change claimed in [`OPENING`]; those blocks, to be
/// opened by [`open_alone_finish`] with the lock let go. `None` (nothing
/// changed) where the locked path must run: not guarded, being armed, a view
/// being armed or opened by another.
fn open_aliased_note(g: &mut Guards, block: usize) -> Option<Vec<usize>> {
    use std::sync::atomic::Ordering::SeqCst;
    let _timed = under(OPEN);
    if !g.protected.contains(block) || !g.aliased.contains(block) || g.arming.contains(block) {
        return None;
    }
    let one = open_one_view();
    let others: Vec<usize> = crate::inplace::pages_of(block * BLOCK).into_iter().map(|other| other / BLOCK).collect();
    let mut opened = vec![block];
    if !one {
        opened.extend(others.iter().copied().filter(|&other| other != block && g.protected.contains(other)));
        opened.sort_unstable();
        opened.dedup();
    }
    if opened.iter().any(|&b| g.arming.contains(b)) {
        return None;
    }
    // Claimed all, or none (as `open_alone_note`, each).
    OPENING_N.fetch_add(opened.len(), SeqCst);
    for (i, &b) in opened.iter().enumerate() {
        SOLE.clear(b);
        if !OPENING.claim(b) {
            for &mine in &opened[..i] {
                OPENING.clear(mine);
            }
            OPENING_N.fetch_sub(opened.len(), SeqCst);
            return None;
        }
    }
    // [`open`]'s notes of the other views.
    g.aliased.remove(block);
    for &other in &others {
        if one {
            g.clean.remove(other);
            PUBLISHED.clear(other);
            continue;
        }
        g.aliased.remove(other);
    }
    #[cfg(feature = "diagnostics")]
    ALIASES[1].fetch_add((opened.len() - 1) as u64, std::sync::atomic::Ordering::Relaxed);
    // [`unguard`]'s, of every block opened (none is being armed).
    for &b in &opened {
        g.protected.remove(b);
        g.clean.remove(b);
        PUBLISHED.clear(b);
    }
    Some(opened)
}

/// Under the guards' lock, in an asking with the switch on: [`cover`] of
/// `[from, to)` whose protection changes of other views wait for
/// `arming` ([`alias_note`]). Whether all are covered.
fn cover_armed(g: &mut Guards, from: usize, to: usize, arming: &mut Arming) -> bool {
    let _timed = under(COVER);
    // (Counted before any view is armed: a mapping change or a free of a
    // view's range waits for it, and nobody else counts on it.)
    arming.with_aliases();
    let mut all = true;
    for (page, others) in elsewhere(from * BLOCK, (to - from) * BLOCK) {
        let block = page / BLOCK;
        if !g.protected.contains(block) {
            continue; // not there, or not ours to guard
        }
        #[cfg(feature = "diagnostics")]
        ALIASES[0].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let opened_outside = unsole(block);
        g.aliased.insert(block);
        let mut covered = !opened_outside;
        for other in others {
            covered &= alias_note(g, other / BLOCK, block, arming);
        }
        if !covered {
            all = false;
            g.clean.remove(block);
        }
    }
    all
}

/// [`protect_alias`] with the protection change left to `arming`: `block`
/// (another view of `rests`'s page) is noted read-only and armed, not clean;
/// `rests` rests on it. Whether it counts as read-only.
fn alias_note(g: &mut Guards, block: usize, rests: usize, arming: &mut Arming) -> bool {
    let _timed = under(ALIAS);
    g.aliased.insert(block);
    if g.arming.contains(block) {
        // Being made read-only outside the lock. By this asking and still
        // guarded: counted, and undone with it if its change fails. By
        // another (its failure would not be told here), or opened meanwhile
        // (that asking makes it writable again when it is done): not.
        if g.protected.contains(block) && arming.owns(block) && !unsole(block) {
            arming.rests_on.push((block, rests));
            return true;
        }
        return false;
    }
    if g.protected.contains(block) {
        // (Unless it is being opened outside the lock: as `protect_alias`.)
        return !unsole(block);
    }
    if g.left_alone(block) || g.rests(block, rest()) || busy(block) {
        return false;
    }
    // Ahead of the protection, as `protect_alias`.
    PROTECTED.set(block);
    g.protected.insert(block);
    g.arming.insert(block);
    arming.views.push(block);
    arming.rests_on.push((block, rests));
    true
}

// --- What of renderer port 6 this tree lacked: `port_guard` --------------
//
// `port_guard` (`VICTORY_PORT_GUARD`, live, default 0: as
// before). After dyshay ca21195b (`VICTORY_PORT_GUARD`, trustno1-coder/
// VIctory-NVIDIA #2415), by hand. That port makes a refresh's protection
// changes with the guards' lock let go, each block it changes claimed by a
// bit. Here [`guard_outside`] and `alias_protect_unlocked` ([`Arming`]) do
// that already, runs and other views alike. What it has that this tree had
// not, two parts:
// - `skip`: an asking that meets a block another asking is arming tells it
//   as written and leaves it as it is (no cover, no note, no change), where
//   this tree's askings waited for that arming ([`settled`]). Askings of
//   overlapping ranges go one after another anyway ([`Asking`]), so what is
//   met is another view of an arming's pages: the aliased pool.
// - `free`: an arming that is done settles its notes (out of `arming`,
//   what failed, what was opened meanwhile) only if the guards' lock is
//   free; else they are left to the lock's next holder, who settles them
//   before it looks at anything ([`Held::new`]), where this tree's arming
//   waited for the lock.
//
// The console's contract: the GPU is owed every CPU store made before the
// submission that reads it, through any view of the page; the console has
// no fault and no wait in a store. Both parts are host bookkeeping (which
// thread waits, and who settles notes when), and must keep what
// `alias_protect_unlocked` kept:
// G1, no lost write: an asking that met another's armed block told it as
// written and the caller reads it after; a write after that read and before
// the arming's change is in the arming's own copy, which reads after the
// change, and every page an asking tells is noted in the journal with a
// later number than any noted before, so whichever of the two askings noted
// its pages first, the other's copy is the later one or is taken again. The
// met block is not noted clean, guarded or covered by the asking that met
// it: an armed view noted clean on the strength of a change not made yet
// would let a write through it be missed for good.
// G2, no window: the notes of an arming are settled under the lock before
// anything is published of them; a holder settles what was left before it
// looks ([`Held::new`]), and the asking's own publish takes the lock.
// G3, no protection change on other memory: with `free` (ever), a change of
// mapping or a free waits for every arming of its range, not only those
// with other views ([`armed_and_opened`]), so no arming's notes (nor a
// restore of a block opened meanwhile) are settled after the range went.

/// `port_guard` (`crate::perf::PORT_GUARD`), read once an asking (`skip`)
/// and once an arming (`free`): (skip, free).
fn port_parts() -> (bool, bool) {
    #[cfg(test)]
    if let Some(parts) = PORT_HERE.get() {
        return parts;
    }
    match crate::perf::PORT_GUARD.now_text() {
        "1" => (true, true),
        "skip" => (true, false),
        "free" => (false, true),
        _ => (false, false),
    }
}

/// For the frame line: the switch's choice now.
fn port_text() -> &'static str {
    #[cfg(test)]
    if let Some(parts) = PORT_HERE.get() {
        return match parts {
            (true, true) => "1",
            (true, false) => "skip",
            (false, true) => "free",
            (false, false) => "0",
        };
    }
    crate::perf::PORT_GUARD.now_text()
}

#[cfg(test)]
thread_local! {
    /// Tests: [`port_parts`] for this thread, whatever the switch says.
    static PORT_HERE: std::cell::Cell<Option<(bool, bool)>> = const { std::cell::Cell::new(None) };
}

/// Of `port_guard` since the last line: askings that went past another's
/// arming (`skip`), blocks of it they told as written and left; askings that
/// waited for another's arming, their nanoseconds (at 0 as well: the load
/// `skip` takes away); armings settled at once with the lock free (`free`),
/// left to the next holder, of those settled by a holder; armings settled
/// after a take of the lock that may wait (as before), the nanoseconds of
/// those takes; waits on [`ARMED`] that ran out (timed once `free` was on).
static PORT_STATS: [std::sync::atomic::AtomicU64; 10] = [const { std::sync::atomic::AtomicU64::new(0) }; 10];
const PS_PASSED: usize = 0;
const PS_LEFT: usize = 1;
const PS_WAITS: usize = 2;
const PS_WAIT_NS: usize = 3;
const PS_NOW: usize = 4;
const PS_QUEUED: usize = 5;
const PS_APPLIED: usize = 6;
const PS_TAKEN: usize = 7;
const PS_TAKEN_NS: usize = 8;
const PS_TIMED_OUT: usize = 9;

fn port_count(what: usize, n: u64) {
    PORT_STATS[what].fetch_add(n, std::sync::atomic::Ordering::Relaxed);
}

/// Armings done whose notes wait for the guards' lock's next holder
/// (`port_guard` `free`), and how many (none: one load a take).
static ARM_DONE: Mutex<Vec<ArmDone>> = Mutex::new(Vec::new());
static ARM_DONE_N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Whether `free` was ever in effect for an arming: from then on waits on
/// [`ARMED`] are timed (a holder that settles what was left tells them, but
/// one may begin to wait just after), and a change of mapping or a free
/// waits for every arming of its range ([`armed_and_opened`]).
static FREE_EVER: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// An arming with `free`: [`FREE_EVER`] on from here, and whether it was on
/// before. The first one (it was not) settles its notes as before, after a
/// take of the guards' lock that may wait: a waiter may have read
/// [`FREE_EVER`] off under the lock and not be waiting yet ([`Held::wait`],
/// untimed), and a telling before it waits would be lost on it until the
/// next arming. The lock is let go only by its wait, so whoever takes the
/// lock after tells it while it waits (a review's finding).
fn free_before() -> bool {
    let before = FREE_EVER.swap(true, std::sync::atomic::Ordering::SeqCst);
    #[cfg(test)]
    let before = before && !FREE_FIRST_HERE.get();
    before
}

#[cfg(test)]
thread_local! {
    /// Tests: this thread as before `free` was ever on, whatever
    /// [`FREE_EVER`] says (its waits on [`ARMED`] untimed, its arming the
    /// first with `free`).
    static FREE_FIRST_HERE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Tests: called on this thread just before an untimed wait on
    /// [`ARMED`], the guards' lock still held.
    static BEFORE_UNTIMED_WAIT_HERE: std::cell::RefCell<Option<Box<dyn Fn()>>> = const { std::cell::RefCell::new(None) };
}

/// The guards' lock if nobody holds it (nor waits for it as urgent:
/// [`UrgentGuards`] go first), as [`guards`] gives it; else `None`.
#[track_caller]
fn guards_if_free() -> Option<Held> {
    use std::sync::TryLockError;
    let site = std::panic::Location::caller();
    if URGENT_WAITERS.load(std::sync::atomic::Ordering::Relaxed) != 0 {
        return None;
    }
    let g = match GUARDS.try_lock() {
        Ok(g) => g,
        Err(TryLockError::Poisoned(e)) => e.into_inner(),
        Err(TryLockError::WouldBlock) => return None,
    };
    let since = lock_profile().then(|| (site, std::time::Instant::now(), 0, false));
    Some(Held::new(g, since).noted(site))
}

/// Under the guards' lock, at every take while there are any ([`Held::new`]):
/// the notes of the armings left to it ([`ARM_DONE`]), then [`ARMED`] told.
fn settle_armings_left(g: &mut Guards) {
    let left = {
        let mut left = ARM_DONE.lock().unwrap_or_else(|e| e.into_inner());
        ARM_DONE_N.store(0, std::sync::atomic::Ordering::SeqCst);
        std::mem::take(&mut *left)
    };
    if left.is_empty() {
        return;
    }
    port_count(PS_APPLIED, left.len() as u64);
    for done in left {
        settle_arming(g, done);
    }
    ARMED.notify_all();
}

/// [`guard`]'s look before it walks `[first, last)` (`walk`) or before its
/// first look: with `skip`, past another's arming there (counted once, not
/// waited for); else [`settled`], a wait counted.
fn asked_settled(g: Held, first: usize, last: usize, skip: bool, walk: bool) -> Held {
    if g.arming.range(first..last).next().is_none() {
        return g;
    }
    if skip {
        if walk {
            port_count(PS_PASSED, 1);
        }
        return g;
    }
    let began = std::time::Instant::now();
    let g = settled(g, first, last);
    port_count(PS_WAITS, 1);
    port_count(PS_WAIT_NS, began.elapsed().as_nanos() as u64);
    g
}

/// [`guard_lock_line`]'s part of [`PORT_STATS`], per frame.
fn port_guard_part(
    on: &str,
    [passed, left, waits, wait_ns, now, queued, applied, taken, taken_ns, timed_out]: [f64; 10],
) -> String {
    format!(
        "port_guard={on}: askings past another's arming {passed:.1} ({left:.1} blocks told as written and left), askings that waited for one {waits:.1} ({:.3} ms); armings settled at once {now:.1}, left to the next holder {queued:.1} ({applied:.1} settled by it, {timed_out:.1} timed waits ran out), settled after a take that may wait {taken:.1} (waited {:.3} ms)",
        wait_ns / 1e6,
        taken_ns / 1e6,
    )
}

/// [`guard_lock_line`]'s part of [`OPENS`], per frame.
fn open_unlocked_part(on: bool, [unlocked, found, locked, declined]: [f64; 4]) -> String {
    format!(
        "open_unlocked={}: opens for writing {:.1} taken unlocked ({unlocked:.1} opened, {found:.1} found open or opening), {locked:.1} under the lock ({declined:.1} fell back: aliased, being armed or not settled)",
        u8::from(on),
        unlocked + found
    )
}

/// Gives write access back to `blocks`, guarded ones.
fn unguard(g: &mut Guards, blocks: &[usize]) {
    use windows_sys::Win32::System::Memory::{PAGE_READONLY, PAGE_READWRITE, VirtualProtect};
    #[cfg(feature = "diagnostics")]
    let started = std::time::Instant::now();
    // All of them before the first can be written: a write through one is a
    // write of the others' bytes.
    for &block in blocks {
        g.protected.remove(block);
        g.clean.remove(block);
        PUBLISHED.clear(block);
        // (Opened here: an opening outside the lock under way changes the
        // protection to the same, and is settled to the same notes.)
        SOLE.clear(block);
        // (Being made read-only outside the lock: writable again when that
        // is done, [`Arming`].)
        if g.arming.contains(block) {
            g.disturbed.insert(block);
        }
    }
    let timed = map_decouple() >= 3;
    for &block in blocks {
        let mut old = 0;
        let began = timed.then(std::time::Instant::now);
        #[cfg(test)]
        slow_open_in_test(block);
        // SAFETY: a block we made read-only.
        unsafe {
            if VirtualProtect((block * BLOCK) as *const _, BLOCK, PAGE_READWRITE, &mut old) != 0 {
                if !crate::lazy::guardable(block * BLOCK, old) {
                    // Not what we left there: the address is other memory's
                    // (code's, say), which keeps its protection.
                    VirtualProtect((block * BLOCK) as *const _, BLOCK, old, &mut old);
                }
            } else if small_map_open() {
                open_small_map(block);
            }
            crate::lazy::keep_ahead(block * BLOCK, BLOCK);
        }
        protection_changed(began, true);
        crate::wtaudit::protected(block, 1, false);
        PROTECTED.clear(block);
    }
    #[cfg(feature = "diagnostics")]
    if !blocks.is_empty() {
        tally(8, started.elapsed().as_nanos() as u64);
    }
}

/// Before our own write into title memory `[at, at + len)` through the
/// kernel (which does not fault into our handler): opens its guarded blocks.
/// The runtime calls it (as `kernel_will_write`) before the title's kernel
/// reads into its own memory.
pub fn writing(at: usize, len: usize) {
    card_unarm_range(at, len, true, true);
    let _urgent = urgent_guards();
    // The length is the title's (`fread`'s size times count, saturated).
    let last = at.saturating_add(len).div_ceil(BLOCK);
    if !light() || PROTECTED.any(at / BLOCK, last) {
        let mut g = guards_timed();
        let opened = open(&mut g, at, at.saturating_add(len));
        #[cfg(feature = "diagnostics")]
        {
            tally(6, opened as u64);
            crate::faultbook::note(crate::faultbook::What::Ours, at / BLOCK, last, opened as u64);
        }
        let _ = opened;
        // The kernel's write must not meet a block an asking is still making
        // read-only outside the lock ([`Arming`]): it would fail, not fault.
        drop(settled(g, at / BLOCK, last));
        // Nor one a fault is opening outside the lock ([`open_alone_note`]).
        wait_opening(at / BLOCK, last);
    }
    // A placed texture there (or at another view of its pages) changes with no descriptor written.
    written_unseen(at, len);
}

/// The runtime's [`writing`]: the kernel is about to write title memory
/// `[at, at + len)`. Pages a lazy copy holds ahead of it are landed first
/// (`crate::lazy`): the kernel's write would fail there, and a part of a
/// page written would be put under the copy's bytes later.
pub fn kernel_will_write(at: usize, len: usize) {
    crate::lazy::land_range(at, len, crate::lazy::Who::KernelWrite);
    writing(at, len);
}

/// The kernel writes title memory `[at, at + len)` until what this returns
/// is dropped ([`kernel_writing`]).
pub struct KernelWrite(usize, usize);

/// The runtime is about to have the kernel write title memory
/// `[at, at + len)` (a file read): its guarded blocks are opened, as by
/// [`writing`], and no refresh guards them again before what this returns is
/// dropped, at the end of that call. One that did would make the kernel's
/// write fail (the kernel does not fault into our handler): a read cut
/// short, which the title takes for what the file holds.
pub fn kernel_writing(at: usize, len: usize) -> KernelWrite {
    let _urgent = urgent_guards();
    crate::lazy::land_range(at, len, crate::lazy::Who::KernelFile);
    let (first, last) = (at / BLOCK, at.saturating_add(len).div_ceil(BLOCK));
    if len != 0 {
        card_kernel_enter(first, last);
    }
    {
        let mut g = guards_timed();
        open(&mut g, at, at.saturating_add(len));
        if len != 0 {
            // Nothing known of them stands while they are left alone.
            let absent: Vec<usize> = g.absent.range(first..last).collect();
            for block in absent {
                g.unabsent(block);
                if g.held.remove(block) {
                    PUBLISHED.clear(block);
                }
            }
            g.kernel.push((first, last));
        }
        // Not before no asking is making a block of it read-only outside
        // the lock ([`Arming`]): the kernel's write would fail on it. (Left
        // alone from here on: no asking takes it up again.)
        drop(settled(g, first, last));
        // Nor one a fault is opening outside the lock ([`open_alone_note`]).
        wait_opening(first, last);
    }
    written_unseen(at, len);
    KernelWrite(first, if len == 0 { first } else { last })
}

impl Drop for KernelWrite {
    fn drop(&mut self) {
        if self.0 == self.1 {
            return;
        }
        card_kernel_leave(self.0, self.1);
        let _urgent = urgent_guards();
        let mut g = guards();
        if let Some(i) = g.kernel.iter().position(|&r| r == (self.0, self.1)) {
            g.kernel.swap_remove(i);
        }
    }
}

/// What `VICTORY_PAGE_WRITES` asks to be done with a write the guards do
/// not see once its bytes are there ([`title_memory_written`]), as bits:
/// 1, the guarded blocks under it are opened and count as written (host
/// copies of buffers and textures read through tables take them again);
/// 2, the placed textures picked by index that lie under it are due again;
/// 4, both also for reads to plain addresses when they have finished.
/// Unset or `guards`: bit 1 alone. `0`: nothing, counted only (the default
/// until run 199). `1`: bits 1 and 2. `slots`: bit 2 alone. `all`:
/// everything.
/// (Bit 1 by default: in every run 10,000 to 50,000 guarded blocks of host
/// copies lay under such writes and kept the bytes from before; runs 197
/// and 198 opened them, 9,766 and 10,796 blocks, with nothing worse for
/// it. Bit 2 makes texture slots due and is the one that flooded the
/// queue in an earlier form: still asked for by name.)
pub(crate) fn page_writes() -> u8 {
    static MODE: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
    *MODE.get_or_init(|| match std::env::var("VICTORY_PAGE_WRITES").as_deref().map(str::trim) {
        Ok("0") => 0,
        Ok("1") => 3,
        Ok("slots") => 2,
        Ok("all") => 7,
        _ => 1,
    })
}

/// Since the start: writes into physical pages through the runtime's own
/// views that landed at addresses the title has mapped (one for each run
/// of addresses); their bytes; guarded blocks that lay under them (host
/// copies that would otherwise keep the bytes from before); reads to
/// plain addresses that finished.
pub(crate) static WRITTEN: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// The bytes of a write the guards do not see are there: title memory
/// `[at, at + len)`. `pages`: DirectStorage wrote them into physical pages
/// through a view of the runtime's own, and this is an address where the
/// title has those pages mapped (no title address faulted, nothing was
/// mapped or unmapped; the shortcut this file's header names). Otherwise a
/// read to a plain address has finished, of which [`writing`] was told
/// before it began.
///
/// Upstream's c75fdba does the same for its trackers (its `Writing` marks
/// the pages once more when dropped; page destinations are reported at
/// each address showing them). Here it is counted always and acted on as
/// [`page_writes`] says. Called without the runtime's page-table lock;
/// takes the guards' lock, then, alone, the lock of the ranges kept for
/// the texture pass.
pub fn title_memory_written(at: usize, len: usize, pages: bool) {
    use std::sync::atomic::Ordering::Relaxed;
    if len == 0 {
        return;
    }
    card_unarm_range(at, len, true, true);
    let mode = page_writes();
    let end = at.saturating_add(len);
    if pages {
        WRITTEN[0].fetch_add(1, Relaxed);
        WRITTEN[1].fetch_add(len as u64, Relaxed);
    } else {
        WRITTEN[3].fetch_add(1, Relaxed);
        if mode & 4 == 0 {
            return;
        }
    }
    {
        let mut g = guards();
        let guarded = g.protected.range(at / BLOCK..end.div_ceil(BLOCK)).count() as u64;
        if pages {
            WRITTEN[2].fetch_add(guarded, Relaxed);
        }
        if mode & 1 != 0 && guarded != 0 {
            open(&mut g, at, end);
        }
    }
    // A placed texture there changed with no descriptor written.
    crate::descriptor::host::page_written(at, len);
}

/// The runtime mapped a view of the physical bytes `[offset, offset + len)`
/// of `section` (`crate::inplace::title_memory_view`): the view is
/// writable, so the same bytes guarded at another view must be checked
/// again - and are, the pages noted written, which also has the next check
/// guard the new view ([`cover`]).
pub(crate) fn views_mapped(section: usize, offset: u64, len: usize) {
    if !view_guard() {
        return;
    }
    let ranges = crate::inplace::views_of_section(section, offset, len);
    // (A block is noted in `PROTECTED` ahead of the look at its page's views
    // that did not find this one yet.)
    if !ranges.iter().any(|&(at, n)| PROTECTED.any(at / BLOCK, (at + n).div_ceil(BLOCK))) {
        return;
    }
    // All of them, once one is guarded: another may have been made clean
    // since that look, relying on those that are opened here. And all
    // together: none may be writable while another is clean (who asks about
    // that one by its bits takes no lock).
    let mut g = guards();
    let blocks: Vec<usize> =
        ranges.iter().flat_map(|&(at, n)| g.protected.range(at / BLOCK..(at + n).div_ceil(BLOCK)).collect::<Vec<_>>()).collect();
    #[cfg(feature = "diagnostics")]
    ALIASES[2].fetch_add(blocks.len() as u64, std::sync::atomic::Ordering::Relaxed);
    unguard(&mut g, &blocks);
}

/// The runtime is about to unmap a view of which it maps a part again at
/// once ([`title_memory_unmapping`] of all of it comes next): the title's
/// threads may write through that part before we are told of it
/// ([`views_mapped`]). What is guarded of its pages at other views is opened,
/// and not guarded again before the change is done ([`Remapping`]).
pub fn title_memory_splitting(at: usize, len: usize) {
    let others: Vec<usize> = elsewhere(at, len).into_iter().flat_map(|(_, others)| others).collect();
    if others.is_empty() {
        return;
    }
    let mut g = guards();
    // (The view itself too: the part that stays is read-only until then. And
    // all of them told as written before the first is writable.)
    for &other in &others {
        g.clean.remove(other / BLOCK);
        PUBLISHED.clear(other / BLOCK);
    }
    open(&mut g, at, at.saturating_add(len));
    for other in others {
        open(&mut g, other, other + BLOCK);
        if CHANGING.get().0 {
            CHANGING.set((true, true));
            g.changing.push((other / BLOCK, other / BLOCK + 1));
        }
    }
}

/// Held shared by a read of title memory in place, and alone by the runtime
/// while it changes what title memory shows.
///
/// The runtime does not change a mapping in one step. To unmap one page of
/// a view it unmaps the whole view and maps what stays again
/// (`xmem.rs` `unmap`), and a view it maps is a reservation until the next
/// call commits it (`map`, then `commit`). For that moment pages the title
/// never gave up are "reserved, never committed", and a thread reading
/// them in place takes an access violation: run 71 in `Layout::detile`,
/// run 74 in the hash before it, both under `Staging::refresh_now`, which
/// had asked whether the texture was all mapped and been told yes. Asking
/// cannot help; not changing the mapping while such a read is under way
/// does.
static MAPPING: std::sync::RwLock<()> = std::sync::RwLock::new(());

/// What the runtime holds while it changes what title memory shows
/// ([`title_memory_remapping`]).
#[allow(dead_code)]
pub struct Remapping {
    legacy: Option<std::sync::RwLockWriteGuard<'static, ()>>,
    stripes: Vec<mapping::Permit>,
    /// `VICTORY_FREEZE_HOLDER=1`: this thread noted as the holder.
    holder: crate::holders::Token,
}
mod mapping;

/// `VICTORY_GUARD_SUBMIT_WAIT`: the guards' lock waits split by who waited.
pub(crate) mod submitwait;
pub use mapping::{MappingRanges, mapping_stripes};
pub(crate) use mapping::take_waits as take_mapping_waits;

impl Drop for Remapping {
    fn drop(&mut self) {
        // The change is done: what is there now may be guarded.
        if CHANGING.replace((false, false)).1 {
            guards().changing.clear();
        }
        CHANGES.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
}

/// How often the runtime began or ended a change of what title memory
/// shows: odd while one is under way.
static CHANGES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

thread_local! {
    /// This thread holds [`Remapping`]; and put blocks in
    /// [`Guards::changing`].
    static CHANGING: std::cell::Cell<(bool, bool)> = const { std::cell::Cell::new((false, false)) };
}

/// For [`again_after_change`]: to be asked before what may fail.
pub(crate) fn changes() -> u64 {
    CHANGES.load(std::sync::atomic::Ordering::SeqCst)
}

/// `f` failed to read or write title memory, at some time since [`changes`]
/// said `since`. If the runtime changed a mapping in that time, the pages
/// may have been away for that moment only ([`MAPPING`]): again, when the
/// change is done. Whether `f` did it.
pub(crate) fn again_after_change(since: u64, mut f: impl FnMut() -> bool) -> bool {
    let mut since = since;
    for _ in 0..4 {
        let now = change_done();
        if now == since {
            return false;
        }
        since = now;
        if f() {
            return true;
        }
    }
    false
}

/// Returns when the change of a mapping that is under way, if one is, is
/// over (or has been going on for 2 ms): pages it took away for its moment
/// are back. Another may have begun.
pub(crate) fn change_over() {
    let now = changes();
    if now.is_multiple_of(2) {
        return;
    }
    let started = std::time::Instant::now();
    while changes() == now && started.elapsed().as_millis() < 2 {
        for _ in 0..50 {
            std::hint::spin_loop();
        }
    }
}

/// [`changes`], when no change is under way (or one has been for a second).
fn change_done() -> u64 {
    let mut tries = 0;
    let mut started = None;
    loop {
        let now = changes();
        if now.is_multiple_of(2) {
            return now;
        }
        tries += 1;
        if tries < 100 {
            std::hint::spin_loop();
            continue;
        }
        if started.get_or_insert_with(std::time::Instant::now).elapsed().as_secs() >= 1 {
            return now;
        }
        // SAFETY: gives the processor to another thread.
        unsafe { windows_sys::Win32::System::Threading::Sleep(u32::from(tries > 200)) };
    }
}

/// Faults of title threads that met a change of mapping and went on after
/// it ([`came_back`]).
static MET: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// A title thread's access to `at` (`write`: a write) faulted. Whether it
/// can be made now: if a change of mapping is under way, after it.
///
/// The console changes one page's mapping and no other's. Here the rest of
/// a view is unmapped and mapped again ([`MAPPING`]), and a title thread that
/// uses a page of it just then, which the title never gave up, faulted
/// ("reserved, never committed", or read-only for the moment between our
/// forgetting a guarded block and its unmapping). It waits here instead.
/// Memory that is not there with no change under way is not waited for.
fn came_back(at: usize, write: bool) -> bool {
    let there = || {
        if !write {
            return readable_view(at);
        }
        // (A refresh may have guarded the page that came back.)
        open(&mut guards(), at, at + 1) != 0 || writable(at)
    };
    let before = changes();
    if there() || again_after_change(before, there) {
        MET.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        return true;
    }
    false
}

/// Whether `at` is in a committed page of a view that can be read.
fn readable_view(at: usize) -> bool {
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEM_MAPPED, MEMORY_BASIC_INFORMATION, PAGE_READONLY, PAGE_READWRITE, VirtualQuery,
    };
    // SAFETY: plain data filled in by the query.
    let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: a valid out pointer of the right size.
    let n = unsafe { VirtualQuery(at as *const _, &mut info, size_of_val(&info)) };
    n != 0
        && info.State == MEM_COMMIT
        && info.Type == MEM_MAPPED
        && matches!(info.Protect, PAGE_READONLY | PAGE_READWRITE)
}

/// Title memory that could not be written with what was to go there (what a
/// shader wrote, a title's copy): counted, and said at the 1st, 2nd, 4th, 8th
/// and so on. A page the title unmapped loses nothing by it; a page that is
/// there does.
pub(crate) fn lost(what: &'static str, at: usize, len: usize) {
    static LOST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = LOST.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
    if n.is_power_of_two() {
        let there = writable(at);
        tracing::warn!(n, what, at = format_args!("{at:#x}"), len, there, "title memory not written");
    }
}


thread_local! {
    /// Tests: this thread's `map_first`, in place of the live switch.
    static MAP_FIRST_HERE: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// Stream fix 1 (`crate::perf::MAP_FIRST`, live, default off: all as
/// before): the title's mapping calls do not queue behind texture
/// refreshes. A change of mapping counts itself as waiting while it waits
/// for the mapping lock ([`remap_waiting`]); a refresh group lets go of its
/// take between textures while one waits, and a refresh whose bytes changed
/// copies them out and lets go before it detiles (`crate::texture`). The
/// runtime's mapping calls leave pages that already show the page asked for
/// in place, and a batch of page changes unmaps what it cuts out of one
/// larger view with one unmap (`victory_hle` `xmem`).
///
/// The console contract (its page-mapping call): a map call
/// over mapped pages replaces them, and a page may be shown at several
/// addresses; it is a page-table edit, and nothing of the title's waits for
/// it. Readers of ours are not in the console's contract at all.
pub fn map_first() -> bool {
    if let Some(on) = MAP_FIRST_HERE.get() {
        return on;
    }
    crate::perf::MAP_FIRST.now_text() == "1"
}

/// Tests (of this crate and of the runtime's): this thread's [`map_first`],
/// or `None` for the live switch's.
#[doc(hidden)]
pub fn map_first_here(on: Option<bool>) {
    MAP_FIRST_HERE.set(on);
}

/// Changes of mapping waiting for the mapping lock now, counted with
/// [`map_first`] on ([`ChangeWaiting`]).
static REMAP_WAITING: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Whether a change of mapping waits for the mapping lock now (counted only
/// with [`map_first`] on at the changing thread).
pub(crate) fn remap_waiting() -> bool {
    REMAP_WAITING.load(std::sync::atomic::Ordering::Relaxed) != 0
}

/// A change of mapping waiting for the mapping lock, while it lives, with
/// [`map_first`] on; told to the stream trace's counters when dropped.
struct ChangeWaiting(Option<std::time::Instant>);

impl ChangeWaiting {
    fn begin() -> ChangeWaiting {
        if !map_first() {
            return ChangeWaiting(None);
        }
        REMAP_WAITING.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        ChangeWaiting(Some(std::time::Instant::now()))
    }
}

impl Drop for ChangeWaiting {
    fn drop(&mut self) {
        use crate::stream_trace::fix;
        if let Some(asked) = self.0 {
            REMAP_WAITING.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            let us = asked.elapsed().as_micros() as u64;
            if us >= 50 {
                fix::add(fix::CHANGE_WAITS, 1);
                fix::most(fix::CHANGE_WAIT_MOST_US, us);
            }
        }
    }
}

/// The runtime is about to map, unmap or move physical pages of title
/// memory: until what it returns is dropped, no read of title memory in
/// place is under way and none begins ([`title_memory_reading`]). Taken
/// around the whole change, the unmapping and the mapping again.
#[track_caller]
pub fn title_memory_remapping() -> Remapping {
    let site = std::panic::Location::caller();
    prepare_remapping();
    let waiting = crate::holders::waiting(crate::holders::Lock::Mapping, true, site);
    let change = ChangeWaiting::begin();
    let (legacy, stripes) = if mapping_stripes() == 1 {
        let started = std::time::Instant::now();
        let guard = MAPPING.write().unwrap_or_else(|e| e.into_inner());
        mapping::waited(started);
        (Some(guard), Vec::new())
    } else {
        (None, mapping::take(MappingRanges::all(), true, false).unwrap())
    };
    drop(change);
    drop(waiting);
    begin_remapping(legacy, stripes, crate::holders::holding(crate::holders::Lock::Mapping, true, site))
}

/// [`title_memory_remapping`] for a change that touches only `needed`'s
/// address ranges: with `VICTORY_MAPPING_STRIPES` above one, only the stripes
/// they cover are taken, so reads elsewhere go on. One stripe: the global lock
/// (`needed` is not called). The caller holds the view table, so the ranges
/// cannot change while the stripes are taken.
#[track_caller]
pub fn title_memory_remapping_in(needed: impl FnOnce() -> MappingRanges) -> Remapping {
    if mapping_stripes() == 1 {
        return title_memory_remapping();
    }
    let site = std::panic::Location::caller();
    prepare_remapping();
    let started = std::time::Instant::now();
    let ranges = needed().nonempty();
    let waiting = crate::holders::waiting(crate::holders::Lock::Mapping, true, site);
    let change = ChangeWaiting::begin();
    let pins = mapping::take(ranges, true, false).unwrap();
    drop(change);
    drop(waiting);
    mapping::waited(started);
    begin_remapping(None, pins, crate::holders::holding(crate::holders::Lock::Mapping, true, site))
}

fn prepare_remapping() {
    // For the title's own threads ([`came_back`]).
    install();
    let met = MET.load(std::sync::atomic::Ordering::Relaxed);
    if met != 0 {
        static SAID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        if met >= 2 * SAID.load(std::sync::atomic::Ordering::Relaxed) {
            SAID.store(met, std::sync::atomic::Ordering::Relaxed);
            tracing::info!(met, "accesses of title threads that waited for a change of mapping");
        }
    }
}

fn begin_remapping(
    legacy: Option<std::sync::RwLockWriteGuard<'static, ()>>,
    stripes: Vec<mapping::Permit>,
    holder: crate::holders::Token,
) -> Remapping {
    CHANGES.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    CHANGING.set((true, false));
    Remapping { legacy, stripes, holder }
}

/// What a read of title memory in place holds ([`title_memory_reading`]).
pub struct Reading {
    #[allow(dead_code)]
    legacy: Option<std::sync::RwLockReadGuard<'static, ()>>,
    #[allow(dead_code)]
    stripes: Vec<mapping::Permit>,
    ranges: MappingRanges,
    /// `VICTORY_FREEZE_HOLDER=1`: this thread noted as a reader.
    #[allow(dead_code)]
    holder: crate::holders::Token,
}

impl Reading {
    pub(crate) fn covers(&self, at: usize, len: usize) -> bool {
        self.legacy.is_some() || self.ranges.contains(MappingRanges::of(at, len))
    }
}

/// For reading title memory in place: until what it returns is dropped,
/// the runtime changes no mapping, so memory found mapped stays mapped.
/// Not to be taken twice by one thread, nor held across anything that
/// maps title memory.
#[track_caller]
pub fn title_memory_reading() -> Reading {
    read_mapping(MappingRanges::all(), false).unwrap()
}

#[track_caller]
pub(crate) fn reading_range(at: usize, len: usize) -> Reading {
    read_mapping(MappingRanges::of(at, len), false).unwrap()
}

#[track_caller]
pub(crate) fn reading_range_now(at: usize, len: usize) -> Option<Reading> {
    read_mapping(MappingRanges::of(at, len), true)
}

#[track_caller]
pub fn title_memory_reading_now() -> Option<Reading> {
    read_mapping(MappingRanges::all(), true)
}

#[track_caller]
fn read_mapping(ranges: MappingRanges, now: bool) -> Option<Reading> {
    use crate::holders::{Lock, Token, holding, waiting};
    let site = std::panic::Location::caller();
    if mapping_stripes() != 1 {
        let started = std::time::Instant::now();
        let waiter = if now { Token::none() } else { waiting(Lock::Mapping, false, site) };
        let stripes = mapping::take(ranges, false, now)?;
        drop(waiter);
        mapping::waited(started);
        return Some(Reading { stripes, legacy: None, ranges, holder: holding(Lock::Mapping, false, site) });
    }
    let guard = if now {
        match MAPPING.try_read() {
            Ok(g) => g,
            Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => return None,
        }
    } else {
        let started = std::time::Instant::now();
        let waiter = waiting(Lock::Mapping, false, site);
        let guard = MAPPING.read().unwrap_or_else(|e| e.into_inner());
        drop(waiter);
        mapping::waited(started);
        guard
    };
    Some(Reading { legacy: Some(guard), stripes: Vec::new(), ranges, holder: holding(Lock::Mapping, false, site) })
}

/// Bumped whenever title memory is unmapped, freed or remapped (RAZDA4A-XEN 98beb49's
/// REMAP_EPOCH): a readable-span look-up that began before cannot be kept.
static REMAP_EPOCH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

pub(crate) fn remap_epoch() -> u64 {
    REMAP_EPOCH.load(std::sync::atomic::Ordering::Acquire)
}

/// The epoch moves on and the cross-submission readable-span cache lets go of the range.
fn remap_invalidate(at: usize, len: usize) {
    REMAP_EPOCH.fetch_add(1, std::sync::atomic::Ordering::Release);
    #[cfg(windows)]
    crate::host::card_steps::invalidate_mapped_range(at, len);
    #[cfg(not(windows))]
    let _ = (at, len);
}

/// The runtime mapped title memory `[at, at + len)`: what it shows is new,
/// so it is no longer guarded (nor known unmapped), and read-write.
///
/// The view is there before we are told of it, and a copy's refresh on
/// another thread may have guarded its blocks in between (it finds blocks
/// it knew absent committed, and holds [`GUARDS`], which we wait for).
/// Forgetting such a block and leaving it read-only would make the title's
/// next write to it an access violation nobody takes (`on_write` finds it
/// neither guarded nor writable) and a kernel read into it fail, so the
/// write access is given back.
pub fn title_memory_remapped(at: usize, len: usize) {
    if len != 0 && census_on() {
        census_clear_card_blocks(at, len);
    }
    if len != 0 {
        card_memory_invalidated(at, len);
    }
    remap_invalidate(at, len);
    views_forget(at / BLOCK, at.saturating_add(len).div_ceil(BLOCK));
    crate::texback::remapped(at, len);
    // The memory is mapped again: recorded unmapped ranges under it said the
    // opposite of what is true now.
    crate::resource::remapped(at as u64, len as u64);
    open(&mut title_memory_changed(at, len), at, at.saturating_add(len));
}

/// The runtime is about to unmap title memory `[at, at + len)`: it is
/// nothing of ours any more. Its protection goes with it. Until the change
/// is done ([`Remapping`]) no refresh guards what is there: one that did
/// before the unmapping would leave the address guarded, clean and known by
/// its bits ([`PUBLISHED`]) with no view behind it.
pub fn title_memory_unmapping(at: usize, len: usize) {
    if len != 0 && census_on() {
        census_clear_card_blocks(at, len);
    }
    if len != 0 {
        card_memory_invalidated(at, len);
    }
    if len != 0 && crate::wcnoback::any() {
        crate::wcnoback::memory_gone(at, at.saturating_add(len));
    }
    remap_invalidate(at, len);
    views_forget(at / BLOCK, at.saturating_add(len).div_ceil(BLOCK));
    crate::texback::remapped(at, len);
    if len != 0 {
        crate::lazy::freed(at, len);
    }
    // Placed host copies over this range have lost their source. Recorded in
    // O(1) here; the sweep walks them -- a walk on this thread cost 975 ms of
    // every second of a load.
    crate::resource::unmapped(at as u64, len as u64);
    // Host acceleration structures keyed there go too (`VICTORY_HW_RT`).
    crate::hwrt::title_memory_freed(at, len);
    let mut g = title_memory_changed(at, len);
    if CHANGING.get().0 && len != 0 {
        CHANGING.set((true, true));
        let (first, last) = (at / BLOCK, at.saturating_add(len).div_ceil(BLOCK));
        match g.changing.last_mut() {
            Some(before) if before.1 == first => before.1 = last,
            _ => g.changing.push((first, last)),
        }
    }
    let blocks: Vec<usize> = g.protected.range(at / BLOCK..at.saturating_add(len).div_ceil(BLOCK)).collect();
    for block in blocks {
        g.protected.remove(block);
        g.clean.remove(block);
        PUBLISHED.clear(block);
        SOLE.clear(block);
        PROTECTED.clear(block);
    }
    // Being made read-only outside the lock ([`Arming`]): writable again
    // when that is done, whatever is mapped there then.
    let arming: Vec<usize> = g.arming.range(at / BLOCK..at.saturating_add(len).div_ceil(BLOCK)).collect();
    for block in arming {
        g.disturbed.insert(block);
    }
}

/// The title is about to free or decommit memory of its own,
/// `[at, at + len)`, or with no length the whole allocation at `at`: what
/// was noted of its blocks (guarded, clean, absent) would be taken for true
/// of the next memory at the address.
pub fn title_memory_freed(at: usize, len: usize) {
    if census_on() {
        let end = if len != 0 { at.saturating_add(len) } else { allocation_end(at, at).max(at.saturating_add(1)) };
        census_clear_card_blocks(at, end.saturating_sub(at));
    }
    if skip_card_on()
        || CARD_ACTIVE_N.load(std::sync::atomic::Ordering::Acquire) != 0
        || CARD_FAULTED_N.load(std::sync::atomic::Ordering::Acquire) != 0
    {
        let end = if len != 0 { at.saturating_add(len) } else { allocation_end(at, at).max(at.saturating_add(1)) };
        card_memory_invalidated(at, end.saturating_sub(at));
    }
    if crate::wcnoback::any() {
        let end = if len != 0 { at.saturating_add(len) } else { allocation_end(at, at).max(at.saturating_add(1)) };
        crate::wcnoback::memory_gone(at, end);
    }
    if map_decouple() != 0 {
        title_memory_freed_walked_first(at, len);
        map_decouple_say();
        return;
    }
    remap_invalidate(at, len);
    // Tile lists kept there go with the memory (with no length: the whole
    // allocation, asked of the system only while any is kept; at least the
    // byte at `at` should the system not know it as one).
    if crate::tile_lists::held() {
        let end = if len != 0 { at.saturating_add(len) } else { allocation_end(at, at).max(at.saturating_add(1)) };
        crate::tile_lists::let_go(at, end);
    }
    if len != 0 {
        views_forget(at / BLOCK, at.saturating_add(len).div_ceil(BLOCK));
    } else if VIEWS.any(at / BLOCK, at / BLOCK + 1) {
        views_forget(at / BLOCK, allocation_end(at, at).div_ceil(BLOCK).max(at / BLOCK + 1));
    }
    // No page of it stays inaccessible for the next memory there.
    crate::lazy::freed(at, len);
    let first = at / BLOCK;
    let mut g = guards();
    // Not while a fault opens a block of it outside the lock
    // ([`open_alone_note`]): the caller frees the memory next, and the
    // protection change would land on what is there then. The block is no
    // longer in `protected`, so the looks below do not find it. (None under
    // way, as always with the split off: one load.)
    while OPENING_N.load(std::sync::atomic::Ordering::SeqCst) != 0 {
        let end = if len != 0 { at.saturating_add(len) } else { allocation_end(at, at) };
        let end = end.div_ceil(BLOCK).max(first + 1);
        if !opening_any(first, end) {
            break;
        }
        drop(g);
        wait_opening(first, end);
        g = guards();
    }
    // (And for armings with other views: `alias_protect_unlocked`; none:
    // one load.)
    if ALIAS_ARMINGS.load(std::sync::atomic::Ordering::SeqCst) != 0 {
        let end = if len != 0 { at.saturating_add(len) } else { allocation_end(at, at) };
        g = armed_and_opened(g, first, end.div_ceil(BLOCK).max(first + 1), false);
    }
    let noted = [g.protected.range(first..).next(), g.absent.range(first..).next(), g.foreign.range(first..).next().copied()];
    let Some(noted) = noted.into_iter().flatten().min() else {
        return;
    };
    let end = if len != 0 {
        at.saturating_add(len).div_ceil(BLOCK)
    } else {
        allocation_end(at, noted * BLOCK).div_ceil(BLOCK)
    };
    if noted >= end {
        return;
    }
    let absent: Vec<usize> = g.absent.range(first..end).collect();
    for block in absent {
        g.unabsent(block);
        if g.held.remove(block) {
            PUBLISHED.clear(block);
        }
    }
    let foreign: Vec<usize> = g.foreign.range(first..end).copied().collect();
    for block in foreign {
        g.foreign.remove(&block);
    }
    // (Memory that is still a view is not freed by that call, which fails:
    // it must not stay read-only.)
    open(&mut g, at, end * BLOCK);
    freed_after_unlocked(g, first, end);
}

/// `g`, once no block of `[first, last)` is being made read-only by an
/// asking outside the lock while one with other views is under way
/// ([`ALIAS_ARMINGS`]; none: one load, `g` as it is), nor opened outside it
/// (looked at again after each wait: one may have begun meanwhile; `shut`:
/// the range's blocks are no longer opened so, [`shut_unlocked`]). The
/// caller frees or unmaps the memory next: no protection change may land on
/// what is there after it.
fn armed_and_opened(mut g: Held, first: usize, last: usize, shut: bool) -> Held {
    use std::sync::atomic::Ordering::SeqCst;
    // (Once it has waited, openings are looked at again whatever the count
    // says by then: one may have begun while the lock was let go.)
    let mut waited = false;
    loop {
        // (Once `port_guard` `free` was on, every arming: its notes may be
        // settled by whoever takes the lock next, after the range went.)
        if (ALIAS_ARMINGS.load(SeqCst) != 0 || FREE_EVER.load(SeqCst)) && g.arming.range(first..last).next().is_some() {
            g = g.wait(&ARMED);
        } else if (waited || ALIAS_ARMINGS.load(SeqCst) != 0) && opening_any(first, last) {
            drop(g);
            wait_opening(first, last);
            g = guards();
        } else {
            break;
        }
        waited = true;
        if shut {
            shut_unlocked(&g, first, last);
        }
    }
    g
}

/// After a free's [`open`] (which took the range's blocks out of [`SOLE`]):
/// an opening outside the lock ([`open_unlocked`]) that took one before is
/// waited for, with the lock let go, before the caller frees the memory.
fn freed_after_unlocked(g: Held, first: usize, end: usize) {
    if opening_any(first, end) {
        drop(g);
        wait_opening(first, end);
    }
}

/// [`title_memory_freed`] with `map_decouple` on: the same, but with no
/// length the end of the allocation is asked of the system once, before
/// the guards' lock is taken, not under it. That walk goes region by region
/// to the allocation's end (tens of thousands of regions for guarded or
/// view memory) and held the lock every other thread waits for. Only the
/// freeing thread changes that allocation, so its end stays where it is.
fn title_memory_freed_walked_first(at: usize, len: usize) {
    remap_invalidate(at, len);
    let whole = if len != 0 {
        at
    } else {
        let began = std::time::Instant::now();
        let end = allocation_end(at, at);
        let ns = began.elapsed().as_nanos() as u64;
        DECOUPLED[6].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        DECOUPLED[7].fetch_max(ns, std::sync::atomic::Ordering::Relaxed);
        end
    };
    if crate::tile_lists::held() {
        let end = if len != 0 { at.saturating_add(len) } else { whole.max(at.saturating_add(1)) };
        crate::tile_lists::let_go(at, end);
    }
    if len != 0 {
        views_forget(at / BLOCK, at.saturating_add(len).div_ceil(BLOCK));
    } else if VIEWS.any(at / BLOCK, at / BLOCK + 1) {
        views_forget(at / BLOCK, whole.div_ceil(BLOCK).max(at / BLOCK + 1));
    }
    crate::lazy::freed(at, len);
    let first = at / BLOCK;
    let mut g = guards();
    while OPENING_N.load(std::sync::atomic::Ordering::SeqCst) != 0 {
        let end = if len != 0 { at.saturating_add(len) } else { whole };
        let end = end.div_ceil(BLOCK).max(first + 1);
        if !opening_any(first, end) {
            break;
        }
        drop(g);
        wait_opening(first, end);
        g = guards();
    }
    {
        let end = if len != 0 { at.saturating_add(len) } else { whole };
        g = armed_and_opened(g, first, end.div_ceil(BLOCK).max(first + 1), false);
    }
    let noted = [g.protected.range(first..).next(), g.absent.range(first..).next(), g.foreign.range(first..).next().copied()];
    let Some(noted) = noted.into_iter().flatten().min() else {
        return;
    };
    let end = if len != 0 { at.saturating_add(len).div_ceil(BLOCK) } else { end_within(at, whole, noted * BLOCK).div_ceil(BLOCK) };
    if noted >= end {
        return;
    }
    let absent: Vec<usize> = g.absent.range(first..end).collect();
    for block in absent {
        g.unabsent(block);
        if g.held.remove(block) {
            PUBLISHED.clear(block);
        }
    }
    let foreign: Vec<usize> = g.foreign.range(first..end).copied().collect();
    for block in foreign {
        g.foreign.remove(&block);
    }
    // (Memory that is still a view is not freed by that call, which fails:
    // it must not stay read-only.)
    open(&mut g, at, end * BLOCK);
    freed_after_unlocked(g, first, end);
}

/// [`allocation_end`]`(at, inside)` from the end `whole` of the allocation
/// at `at` (`allocation_end(at, at)`): `whole` if `inside` (or `at`, if
/// before it) lies in the allocation, else `at`.
fn end_within(at: usize, whole: usize, inside: usize) -> usize {
    if inside.max(at) < whole { whole } else { at }
}

/// The end of the allocation at `at`, if `inside` lies in it; else `at`.
fn allocation_end(at: usize, inside: usize) -> usize {
    use windows_sys::Win32::System::Memory::{MEMORY_BASIC_INFORMATION, VirtualQuery};
    let ask = |address: usize| {
        // SAFETY: plain data filled in by the query.
        let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: a valid out pointer of the right size.
        let n = unsafe { VirtualQuery(address as *const _, &mut info, size_of_val(&info)) };
        (n != 0 && info.AllocationBase as usize == at)
            .then(|| (info.BaseAddress as usize).saturating_add(info.RegionSize))
    };
    #[cfg(test)]
    WALKS.with(|w| w.borrow_mut().push(IN_GUARDS.get()));
    let mut end = at;
    let mut next = ask(inside.max(at));
    while let Some(to) = next {
        end = to;
        next = ask(to);
    }
    end
}

/// Tells what keeps track of what title memory shows; the guards, with no
/// block of the range known unmapped.
#[track_caller]
fn title_memory_changed(at: usize, len: usize) -> Held {
    // A placed texture there arrives, goes or changes with no descriptor
    // written.
    crate::descriptor::host::remapped(at, len);
    // Unmapped or mapped anew: tile lists kept there go (the makers' next
    // bind takes them again if they are still there).
    crate::tile_lists::let_go(at, at.saturating_add(len));
    // The views the runtime told us of there are no longer what it shows.
    crate::inplace::views_gone(at, len);
    // And nothing stays in place over it.
    crate::inplace::title_memory_freeing(at, len);
    let range = at / BLOCK..at.saturating_add(len).div_ceil(BLOCK);
    // Not while a fault opens a block of it outside the lock
    // ([`open_alone_note`]): its protection change would land on what the
    // runtime puts there next. (None begins once the lock is held and none
    // is under way: they begin under it, at guarded blocks, which the
    // caller's change opens or forgets under this same take.)
    // (Openings outside the lock begin anywhere, `open_unlocked`: none of the
    // range's from here on, then those under way are waited for.)
    let mut g = guards();
    shut_unlocked(&g, range.start, range.end);
    while opening_any(range.start, range.end) {
        drop(g);
        wait_opening(range.start, range.end);
        g = guards();
        shut_unlocked(&g, range.start, range.end);
    }
    // Nor while an asking makes a block of it read-only outside the lock
    // with other views under way (`alias_protect_unlocked`; none: one load).
    g = armed_and_opened(g, range.start, range.end, true);
    let absent: Vec<usize> = g.absent.range(range.clone()).collect();
    for block in absent {
        g.unabsent(block);
        if g.held.remove(block) {
            PUBLISHED.clear(block);
        }
    }
    let foreign: Vec<usize> = g.foreign.range(range.clone()).copied().collect();
    for block in foreign {
        g.foreign.remove(&block);
    }
    let aliased: Vec<usize> = g.aliased.range(range).collect();
    for block in aliased {
        g.aliased.remove(block);
    }
    g
}

/// Registers the handler that takes writes to guarded blocks, once, ahead
/// of the crash reporter's.
/// The write-fault handler is in ([`install`]).
static INSTALLED: std::sync::Once = std::sync::Once::new();

/// Whether [`install`] is done: then it changes nothing, and asks for no
/// lock of Windows', and may be called with the guards' lock held.
fn installed() -> bool {
    INSTALLED.is_completed()
}

pub(crate) fn install() {
    use windows_sys::Win32::Foundation::{EXCEPTION_ACCESS_VIOLATION, NTSTATUS};
    use windows_sys::Win32::System::Diagnostics::Debug::{
        AddVectoredExceptionHandler, EXCEPTION_CONTINUE_EXECUTION, EXCEPTION_CONTINUE_SEARCH,
        EXCEPTION_POINTERS,
    };
    unsafe extern "system" fn on_write(info: *mut EXCEPTION_POINTERS) -> i32 {
        let _fault = crate::timeline::span("a fault looked at");
        // SAFETY: the system passes the exception being dispatched.
        let r = unsafe { &*(*info).ExceptionRecord };
        const READ: usize = 0;
        const WRITE: usize = 1;
        // A fault of our own copies (`crate::safecopy`): whatever it is, if
        // it is not a block we guard, the copy fails and goes on from there.
        let ours = crate::safecopy::failing_exit(r.ExceptionAddress as usize);
        // SAFETY: as above.
        let context = unsafe { (*info).ContextRecord };
        let fail = move |exit: usize| {
            // SAFETY: the context the system passes, to go on from.
            unsafe { (*context).Rip = exit as u64 };
            EXCEPTION_CONTINUE_EXECUTION
        };
        if r.ExceptionCode != EXCEPTION_ACCESS_VIOLATION as NTSTATUS
            || r.NumberParameters < 2
            || r.ExceptionInformation[0] != WRITE
        {
            return match ours {
                Some(exit) => fail(exit),
                None if r.ExceptionCode == EXCEPTION_ACCESS_VIOLATION as NTSTATUS
                    && r.NumberParameters >= 2
                    && r.ExceptionInformation[0] == READ
                    && came_back(r.ExceptionInformation[1], false) =>
                {
                    EXCEPTION_CONTINUE_EXECUTION
                }
                None => EXCEPTION_CONTINUE_SEARCH,
            };
        }
        let at = r.ExceptionInformation[1];
        let block = at / BLOCK;
        // Card-skip guarded private write-watched blocks (`VICTORY_WATCH_SKIP_CARD`):
        // 100% lock-free & allocation-free (single atomic load when inactive).
        if card_handle_write_fault(at) {
            return EXCEPTION_CONTINUE_EXECUTION;
        }
        // `prep_split`: a write fault handled (our guards' opening), timed.
        let _handled = crate::prepsplit::any(crate::prepsplit::any::FAULTS);
        // `VICTORY_WRITE_TRACK_AUDIT` (read by `install` already).
        let audit = crate::wtaudit::on().then(std::time::Instant::now);
        if ours.is_none()
            && PROTECTED.any(block, block + 1)
            // SAFETY: the context the system passes, to go on from.
            && crate::titlewrite::store(unsafe { &mut *context }, at)
        {
            crate::wtaudit::beside(at);
            crate::throttle::probe::wrote(at);
            return EXCEPTION_CONTINUE_EXECUTION;
        }
        // With `map_decouple=3` (read once a fault), the block is opened
        // outside the guards' lock where `guard_lock_split` would: a
        // protection change that takes seconds (a thread of the title's at
        // idle priority, waiting for a processor) holds nobody else up.
        let level = map_decouple();
        // `alias_protect_unlocked` (read once a fault too): an aliased block
        // is opened outside the lock where the split would open a lone one.
        let aliases = alias_sides().0;
        // Another thread may have opened the block since this one faulted
        // (then nothing waits for the lock), and a copy may have guarded it
        // again since that (then it is ours again, not read-only for some
        // other reason).
        for _ in 0..3 {
            if card_handle_write_fault(at) {
                return EXCEPTION_CONTINUE_EXECUTION;
            }
            if !PROTECTED.any(block, block + 1) && writable(at) {
                #[cfg(feature = "diagnostics")]
                crate::faultbook::note(crate::faultbook::What::Open, block, 0, 0);
                crate::wtaudit::spurious(at);
                return EXCEPTION_CONTINUE_EXECUTION;
            }
            // Another thread is opening it outside the lock
            // ([`open_alone_note`]): once that is done the write is tried
            // again (and faults again if the block was guarded anew since).
            if wait_opening(block, block + 1) {
                crate::wtaudit::spurious(at);
                return EXCEPTION_CONTINUE_EXECUTION;
            }
            // `title_raise`: a title thread below normal runs this at above
            // normal from its take of the guards' lock until the block is
            // writable, the opening outside the lock (level 3) included.
            // (Not while it waits for another's opening above: a raised
            // waiter there would only spin.)
            let _raised = crate::title_raise::title_raise();
            #[cfg(feature = "diagnostics")]
            let began = std::time::Instant::now();
            // (Let go again before the next look: the runtime wants the
            // guards to end a change.)
            let mut g = guards();
            #[cfg(feature = "diagnostics")]
            let waited = began.elapsed();
            // An opening for writing outside the lock ([`open_unlocked`])
            // has the block: once it is done the write is tried again. (Not
            // to be opened so from here on otherwise.)
            if unsole(block) {
                drop(g);
                wait_opening(block, block + 1);
                continue;
            }
            let split = guard_lock_split() || level >= 3;
            let alone = split && open_alone_here(&g, block) && open_alone_note(&mut g, block);
            // An aliased block: all its views noted, their protection changed
            // after letting go ([`open_aliased_note`]), or under the lock.
            let aliased = !alone && g.aliased.contains(block);
            let together = if aliased && aliases && split {
                let noting = std::time::Instant::now();
                let together = open_aliased_note(&mut g, block);
                ALIAS_STATS[ALIAS_NOTES_NS].fetch_add(noting.elapsed().as_nanos() as u64, std::sync::atomic::Ordering::Relaxed);
                together
            } else {
                None
            };
            // (Level 3: what still opens under the lock, counted.)
            let under = (level >= 3 && !alone && together.is_none())
                .then(|| (g.aliased.contains(block), g.arming.contains(block), std::time::Instant::now()));
            let mut opener = crate::holders::Token::none();
            let opened = if alone || together.is_some() {
                if level >= 3 {
                    // For the freeze holder: the holder of "an opening"
                    // until the block is writable.
                    opener = crate::holders::holding(crate::holders::Lock::Opening, true, std::panic::Location::caller());
                }
                1
            } else {
                open(&mut g, at, at + 1)
            };
            if let Some((aliased, arming, began)) = under
                && opened != 0
            {
                decouple_opened_under(aliased, arming, began);
            }
            if opened != 0 {
                if aliased && together.is_none() {
                    ALIAS_STATS[ALIAS_FAULTS_UNDER].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                g.opened(block);
                drop(g);
                if alone {
                    open_alone_finish(block);
                    drop(opener);
                    if level >= 3 {
                        DECOUPLED[11].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                } else if let Some(blocks) = together {
                    let changing = std::time::Instant::now();
                    for b in blocks {
                        open_alone_finish(b);
                    }
                    ALIAS_STATS[ALIAS_CHANGES_NS].fetch_add(changing.elapsed().as_nanos() as u64, std::sync::atomic::Ordering::Relaxed);
                    drop(opener);
                    ALIAS_STATS[ALIAS_FAULTS_OUT].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    if level >= 3 {
                        DECOUPLED[11].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                }
                note_refault(block);
                if tells_textures() {
                    tell_textures(block);
                }
                #[cfg(feature = "diagnostics")]
                {
                    crate::copystat::add(crate::copystat::C::GuardFaults, 1);
                    let ns = waited.as_nanos().min(u128::from(u32::MAX)) as usize;
                    let held = (began.elapsed() - waited).as_nanos() as u64;
                    crate::faultbook::note(crate::faultbook::What::Fault, block, opened << 32 | ns, held);
                    crate::faultbook::note(crate::faultbook::What::Site, r.ExceptionAddress as usize, block, 0);
                }
                crate::wtaudit::fault(at, audit);
                crate::throttle::probe::wrote(at);
                return EXCEPTION_CONTINUE_EXECUTION;
            }
        }
        if card_handle_write_fault(at) || writable(at) {
            return EXCEPTION_CONTINUE_EXECUTION;
        }
        match ours {
            Some(exit) => fail(exit),
            None if came_back(at, true) => EXCEPTION_CONTINUE_EXECUTION,
            None => EXCEPTION_CONTINUE_SEARCH,
        }
    }
    // SAFETY: the handler only touches our guard state and protections.
    INSTALLED.call_once(|| unsafe {
        // (Read the environment here, not first inside the handler.)
        crate::wtaudit::on();
        AddVectoredExceptionHandler(1, Some(on_write));
    });
}

/// Whether `at` is committed read-write memory now.
fn writable(at: usize) -> bool {
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEMORY_BASIC_INFORMATION, PAGE_READWRITE, VirtualQuery,
    };
    // SAFETY: plain data filled in by the query.
    let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: a valid out pointer of the right size.
    let n = unsafe { VirtualQuery(at as *const _, &mut info, size_of_val(&info)) };
    n != 0 && info.State == MEM_COMMIT && info.Protect == PAGE_READWRITE
}

#[cfg(test)]
mod parts_tests {
    use super::*;

    #[test]
    fn the_parts_of_a_page_written_since_it_was_taken() {
        let mut j = Journal {
            written: BTreeMap::new(),
            parts: std::collections::HashMap::with_hasher(std::hash::BuildHasherDefault::new()),
            ahead: Vec::new(),
            ahead_asked: 0,
            kept: false,
        };
        assert_eq!(j.parts_since(7, 0), WHOLE);
        assert_eq!(j.note(7, WHOLE, 3), 0);
        // Parts 0 and 5 at 4, part 5 again at 6: at 2 the whole page is due.
        assert_eq!(j.note(7, 0b10_0001, 4), 3);
        assert_eq!(j.note(7, 0b10_0000, 6), 4);
        assert_eq!(j.parts_since(7, 2), WHOLE);
        assert_eq!(j.parts_since(7, 3), 0b10_0001);
        assert_eq!(j.parts_since(7, 4), 0b10_0000);
        assert_eq!(j.parts_since(7, 5), 0b10_0000);
        assert_eq!(j.parts_since(7, 6), 0);
        // Written whole: all of it, whoever took it before.
        assert_eq!(j.note(7, WHOLE, 8), 6);
        assert_eq!(j.parts_since(7, 7), WHOLE);
        // A page never written before: what was not named was never written.
        assert_eq!(j.note(9, 0b100, 9), 0);
        assert_eq!(j.parts_since(9, 5), 0b100);
    }

    /// `wrote_parts` (#3500): the parts a write of ours meets.
    #[test]
    fn a_write_of_ours_meets_only_its_parts() {
        let page = 5;
        let start = page * PAGE;
        // 480 bytes inside part 3.
        assert_eq!(parts_met(page, start + 3 * KERNEL_PAGE + 16, 480), 0b1000);
        // Across the line between parts 3 and 4.
        assert_eq!(parts_met(page, start + 4 * KERNEL_PAGE - 8, 16), 0b1_1000);
        // Ending right at a part's end: that part only.
        assert_eq!(parts_met(page, start, KERNEL_PAGE), 0b1);
        // From the page before into part 0, and from part 15 into the next page.
        assert_eq!(parts_met(page, start - 100, 200), 0b1);
        assert_eq!(parts_met(page, start + PAGE - 1, 2), 1 << 15);
        // The whole page, and more.
        assert_eq!(parts_met(page, start, PAGE), WHOLE);
        assert_eq!(parts_met(page, start - 1, PAGE + 2), WHOLE);
        // Not on the page.
        assert_eq!(parts_met(page, start + PAGE, 64), 0);
        assert_eq!(parts_met(page, start - 64, 64), 0);
    }

    /// No lost writes: for any write, every byte's 4 KiB part is named on
    /// its page, and no part the write does not touch is.
    #[test]
    fn every_byte_a_write_of_ours_touched_is_in_a_named_part() {
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let base = 40 * PAGE;
        for _ in 0..4000 {
            let at = base + (next() as usize % (3 * PAGE));
            let len = 1 + next() as usize % (PAGE + 2 * KERNEL_PAGE);
            for page in at / PAGE..(at + len).div_ceil(PAGE) {
                let parts = parts_met(page, at, len);
                for k in 0..PARTS {
                    let (lo, hi) = (page * PAGE + k * KERNEL_PAGE, page * PAGE + (k + 1) * KERNEL_PAGE);
                    let touched = at < hi && lo < at + len;
                    assert_eq!(parts >> k & 1 != 0, touched, "at {at:#x} len {len} page {page} part {k}");
                }
            }
        }
    }

    /// A refresh that took the page before our write takes again the parts
    /// the write met and keeps what was named before it; one taken after
    /// takes nothing (the journal's side of "no lost writes").
    #[test]
    fn a_partial_note_keeps_earlier_parts_due() {
        let mut j = Journal {
            written: BTreeMap::new(),
            parts: std::collections::HashMap::with_hasher(std::hash::BuildHasherDefault::new()),
            ahead: Vec::new(),
            ahead_asked: 0,
            kept: false,
        };
        let page = 11;
        // The kernel named parts 1 and 2 at asking 3; our write met part 9 at 5.
        j.note(page, 0b110, 3);
        j.note(page, parts_met(page, page * PAGE + 9 * KERNEL_PAGE + 100, 480), 5);
        assert_eq!(j.parts_since(page, 2), 0b10_0000_0110);
        assert_eq!(j.parts_since(page, 4), 1 << 9);
        assert_eq!(j.parts_since(page, 5), 0);
        // Written whole before (no parts kept): a partial write after keeps
        // the earlier whole-page asking for every other part.
        j.note(page + 1, WHOLE, 7);
        j.note(page + 1, 1 << 4, 8);
        assert_eq!(j.parts_since(page + 1, 6), WHOLE);
        assert_eq!(j.parts_since(page + 1, 7), 1 << 4);
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod mapping_tests {
    use super::{title_memory_reading, title_memory_remapping};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, mpsc};
    use std::time::Duration;

    /// A change of mapping waits for a read in place that is under way, and
    /// a read in place waits for a change of mapping.
    #[test]
    fn reads_in_place_and_remappings_wait_for_each_other() {
        // A reader holds; the change does not begin until it lets go.
        let changed = Arc::new(AtomicBool::new(false));
        let reading = title_memory_reading();
        let (began, wait) = mpsc::channel();
        let change = {
            let changed = changed.clone();
            std::thread::spawn(move || {
                began.send(()).unwrap();
                let _changing = title_memory_remapping();
                changed.store(true, Ordering::SeqCst);
            })
        };
        wait.recv().unwrap();
        std::thread::sleep(Duration::from_millis(100));
        assert!(!changed.load(Ordering::SeqCst), "the mapping changed under a read in place");
        drop(reading);
        change.join().unwrap();
        assert!(changed.load(Ordering::SeqCst));
        // A change holds; the read does not begin until it is done.
        let read = Arc::new(AtomicBool::new(false));
        let changing = title_memory_remapping();
        let (began, wait) = mpsc::channel();
        let reader = {
            let read = read.clone();
            std::thread::spawn(move || {
                began.send(()).unwrap();
                let _reading = title_memory_reading();
                read.store(true, Ordering::SeqCst);
            })
        };
        wait.recv().unwrap();
        std::thread::sleep(Duration::from_millis(100));
        assert!(!read.load(Ordering::SeqCst), "a read in place began during a change of mapping");
        drop(changing);
        reader.join().unwrap();
        assert!(read.load(Ordering::SeqCst));
    }

    /// Stream fix 1: with `map_first` a change that waits for a read in
    /// place is seen waiting (a refresh group then lets go between textures,
    /// `crate::texture::refresh_group`), and is not once it has its turn.
    /// Off, nothing is counted.
    #[test]
    fn a_change_waiting_for_a_reader_is_seen_with_map_first() {
        for on in [false, true] {
            let reading = title_memory_reading();
            let (began, wait) = mpsc::channel();
            let change = std::thread::spawn(move || {
                super::map_first_here(Some(on));
                began.send(()).unwrap();
                let _changing = title_memory_remapping();
            });
            wait.recv().unwrap();
            let asked = std::time::Instant::now();
            while on && !super::remap_waiting() {
                assert!(asked.elapsed() < Duration::from_secs(5), "the change is not seen waiting");
                std::thread::yield_now();
            }
            if !on {
                std::thread::sleep(Duration::from_millis(50));
                assert!(!super::remap_waiting(), "counted with map_first off");
            }
            // The reader lets go, as a group does when it sees the change.
            drop(reading);
            change.join().unwrap();
            assert!(!super::remap_waiting());
        }
    }
}

#[cfg(test)]
mod many_askers_tests {
    use super::{PAGE, writes};
    use windows_sys::Win32::System::Memory::*;

    /// Threads that write pages and ask about overlapping ranges at the same
    /// time: whoever wrote a page before asking is told of that write (by
    /// its own asking or by one that took the kernel's answer before it).
    #[test]
    fn no_write_is_lost_between_askers() {
        const MEM_WRITE_WATCH: u32 = 0x20_0000;
        const PAGES: usize = 48;
        const THREADS: usize = 8;
        // SAFETY: a reservation of our own, freed at the end.
        let at = unsafe {
            VirtualAlloc(std::ptr::null(), PAGES * PAGE, MEM_RESERVE | MEM_COMMIT | MEM_WRITE_WATCH, PAGE_READWRITE)
        } as usize;
        assert!(at != 0 && at.is_multiple_of(PAGE));
        std::thread::scope(|s| {
            for t in 0..THREADS {
                s.spawn(move || {
                    let mut last = [0u64; PAGES];
                    let mut seed = t as u64 * 7919 + 1;
                    let mut next = |n: usize| {
                        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                        (seed >> 33) as usize % n
                    };
                    for _ in 0..4000 {
                        let page = next(PAGES);
                        let from = page - next(page.min(12) + 1);
                        let to = page + 1 + next((PAGES - page).min(12));
                        // SAFETY: committed memory of ours; what the racing
                        // writers leave in it does not matter.
                        unsafe { ((at + page * PAGE + t * 8) as *mut u64).write_volatile(1) };
                        let (now, written) = writes(at + from * PAGE, at + to * PAGE, false).expect("write-watched");
                        let number = written.iter().find(|w| w.0 == at / PAGE + page).map_or(0, |w| w.1);
                        assert!(number > last[page], "page {page}: {number} is not after {}", last[page]);
                        for l in &mut last[from..to] {
                            *l = now;
                        }
                    }
                });
            }
        });
        // SAFETY: the reservation made above.
        unsafe { VirtualFree(at as *mut _, 0, MEM_RELEASE) };
    }

    /// The same of view memory, which is guarded: what its bits answer
    /// misses no write either, however often blocks are opened and guarded
    /// again between.
    #[test]
    fn no_write_to_views_is_lost_between_askers() {
        writes_to_views_are_not_lost::<1>(0);
    }

    /// The same with blocks that rest after a write ([`super::rest`]).
    #[test]
    fn no_write_to_resting_views_is_lost_between_askers() {
        writes_to_views_are_not_lost::<1>(50);
        writes_to_views_are_not_lost::<3>(50);
    }

    /// The same of pages shown at three addresses, each of which has copies
    /// of its own: a write through any of them, or put past the guards, is
    /// told at all. A fourth view comes and goes meanwhile, and is written
    /// too. (The first assertion fails within a few rounds if a guard holds
    /// for one address only, `VICTORY_VIEW_GUARD=0`.)
    #[test]
    fn no_write_through_another_view_is_lost_between_askers() {
        writes_to_views_are_not_lost::<3>(0);
    }

    /// With [`super::guard_lock_split`]: eight threads write the blocks of a view
    /// and ask about them, as many at once as can be (faults opening alone
    /// race askings that guard again and kernel writes): every write is
    /// told by the next asking of every thread.
    #[test]
    fn no_write_is_lost_between_askers_when_faults_open_alone() {
        super::GUARD_LOCK_SPLIT_TEST.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let opens = super::SPLIT_STATS[super::SPLIT_OPENS].load(std::sync::atomic::Ordering::Relaxed);
        writes_to_views_are_not_lost::<1>(0);
        writes_to_views_are_not_lost::<1>(50);
        writes_to_views_are_not_lost::<3>(0);
        assert!(super::SPLIT_STATS[super::SPLIT_OPENS].load(std::sync::atomic::Ordering::Relaxed) > opens, "no fault opened alone");
        super::GUARD_LOCK_SPLIT_TEST.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }

    /// The same with every thread at `map_decouple=3` in place of
    /// [`super::guard_lock_split`].
    #[test]
    fn no_write_is_lost_between_askers_when_faults_open_alone_at_level_3() {
        super::map_decouple_here(Some(3));
        let opens = super::SPLIT_STATS[super::SPLIT_OPENS].load(std::sync::atomic::Ordering::Relaxed);
        writes_to_views_are_not_lost::<1>(0);
        writes_to_views_are_not_lost::<1>(50);
        writes_to_views_are_not_lost::<3>(0);
        assert!(super::SPLIT_STATS[super::SPLIT_OPENS].load(std::sync::atomic::Ordering::Relaxed) > opens, "no fault opened alone");
        super::map_decouple_here(None);
    }

    /// `open_unlocked`: the same, every thread with the switch on and the
    /// writers opening blocks for writing at times, as the title's copies do
    /// (with three views every block is aliased: the locked path; with one,
    /// most go outside the lock).
    #[test]
    fn no_write_is_lost_between_askers_when_copies_open_unlocked() {
        use std::sync::atomic::Ordering::SeqCst;
        super::OPEN_FIRST_IN_TEST.set(true);
        let opened = super::OPENS[0].load(SeqCst);
        writes_to_views_are_not_lost::<1>(0);
        writes_to_views_are_not_lost::<1>(50);
        assert!(super::OPENS[0].load(SeqCst) > opened, "none opened outside the lock");
        let declined = super::OPENS[3].load(SeqCst);
        writes_to_views_are_not_lost::<3>(0);
        assert!(super::OPENS[3].load(SeqCst) > declined, "no aliased block fell back to the lock");
        super::OPEN_FIRST_IN_TEST.set(false);
    }

    /// `alias_protect_unlocked`: the same, every thread at `map_decouple=3`,
    /// with the protection changed outside the lock (`guard_outside`) and
    /// the switch on: pages shown at three addresses (a fourth comes and
    /// goes) are opened and armed with all their views outside the lock.
    #[test]
    fn no_write_is_lost_between_askers_when_aliased_blocks_protect_unlocked() {
        use std::sync::atomic::Ordering::Relaxed;
        super::map_decouple_here(Some(3));
        super::ALIAS_HERE.set(Some(true));
        super::GUARD_OUTSIDE_HERE.set(Some(true));
        let [faults, runs] = [super::ALIAS_FAULTS_OUT, super::ALIAS_RUNS_OUT].map(|i| super::ALIAS_STATS[i].load(Relaxed));
        writes_to_views_are_not_lost::<3>(0);
        writes_to_views_are_not_lost::<3>(50);
        writes_to_views_are_not_lost::<1>(0);
        // (Other tests take the counters for their lines: more, not equal.)
        assert!(super::ALIAS_STATS[super::ALIAS_FAULTS_OUT].load(Relaxed) > faults, "no aliased fault opened outside the lock");
        assert!(super::ALIAS_STATS[super::ALIAS_RUNS_OUT].load(Relaxed) > runs, "no aliased run armed outside the lock");
        super::GUARD_OUTSIDE_HERE.set(None);
        super::ALIAS_HERE.set(None);
        super::map_decouple_here(None);
    }

    /// `port_guard`: the same with both its parts on every thread, at
    /// `map_decouple=3`, with `guard_outside` and `alias_protect_unlocked`
    /// on: askings pass others' armings, and armings settle their notes the
    /// `free` way.
    #[test]
    fn no_write_is_lost_between_askers_when_askings_pass_armings() {
        use std::sync::atomic::Ordering::Relaxed;
        super::map_decouple_here(Some(3));
        super::ALIAS_HERE.set(Some(true));
        super::GUARD_OUTSIDE_HERE.set(Some(true));
        super::PORT_HERE.set(Some((true, true)));
        let count = || [super::PS_NOW, super::PS_QUEUED, super::PS_LEFT].map(|i| super::PORT_STATS[i].load(Relaxed));
        let before = count();
        writes_to_views_are_not_lost::<3>(0);
        writes_to_views_are_not_lost::<3>(50);
        writes_to_views_are_not_lost::<1>(0);
        let after = count();
        assert!(after[0] + after[1] > before[0] + before[1], "no arming settled the free way");
        eprintln!(
            "views race with port_guard: settled at once {}, left {}, blocks passed {}",
            after[0] - before[0],
            after[1] - before[1],
            after[2] - before[2]
        );
        super::PORT_HERE.set(None);
        super::GUARD_OUTSIDE_HERE.set(None);
        super::ALIAS_HERE.set(None);
        super::map_decouple_here(None);
    }

    /// (Every thread at the caller's `map_decouple` level.)
    fn writes_to_views_are_not_lost<const VIEWS: usize>(rest: u64) {
        let level = super::DECOUPLE_HERE.get();
        let open_first = super::OPEN_FIRST_IN_TEST.get();
        // (`alias_protect_unlocked` and `guard_outside` as the caller's.)
        let (aliases, outside) = (super::ALIAS_HERE.get(), super::GUARD_OUTSIDE_HERE.get());
        // (`port_guard`'s parts as the caller's.)
        let port = super::PORT_HERE.get();
        let rest = std::time::Duration::from_micros(rest);
        const PAGES: usize = 12;
        const THREADS: usize = 8;
        // SAFETY: views of a section of our own.
        let (section, all): (usize, [usize; VIEWS]) = unsafe {
            let section = CreateFileMappingW(
                -1isize as _,
                std::ptr::null(),
                PAGE_READWRITE,
                0,
                (PAGES * PAGE) as u32,
                std::ptr::null(),
            );
            crate::title_memory_section(section as usize, (PAGES * PAGE) as u64, true);
            let all = std::array::from_fn(|_| {
                let at = MapViewOfFile(section, FILE_MAP_WRITE, 0, 0, PAGES * PAGE).Value as usize;
                assert!(at != 0 && at.is_multiple_of(PAGE));
                super::title_memory_remapped(at, PAGES * PAGE);
                crate::title_memory_view(at, PAGES * PAGE, section as usize, 0);
                at
            });
            (section as usize, all)
        };
        let by_bits = std::sync::atomic::AtomicUsize::new(0);
        let past = std::sync::atomic::AtomicUsize::new(0);
        let title_beside = std::sync::atomic::AtomicUsize::new(0);
        std::thread::scope(|s| {
            // (With `open_unlocked`, one view too: blocks guarded alone
            // become aliased and are opened as such while it comes and goes.)
            if VIEWS > 1 || open_first {
                s.spawn(move || {
                    super::map_decouple_here(level);
                    super::REST_IN_TEST.set(rest);
                    super::OPEN_UNLOCKED_HERE.set(open_first.then_some(true));
                    super::ALIAS_HERE.set(aliases);
                    super::GUARD_OUTSIDE_HERE.set(outside);
                    super::PORT_HERE.set(port);
                    let mut last = [0u64; VIEWS];
                    for round in 0..300usize {
                        let (page, asked) = (round * 5 % PAGES, round % VIEWS);
                        // SAFETY (all): a view of one page of the section,
                        // this thread's alone.
                        let one = unsafe {
                            MapViewOfFile(section as _, FILE_MAP_WRITE, 0, (page * PAGE) as u32, PAGE).Value as usize
                        };
                        assert_ne!(one, 0);
                        super::title_memory_remapped(one, PAGE);
                        crate::title_memory_view(one, PAGE, section, (page * PAGE) as u64);
                        unsafe { ((one + THREADS * 8) as *mut u64).write_volatile(round as u64) };
                        let (now, written) =
                            writes(all[asked] + page * PAGE, all[asked] + (page + 1) * PAGE, true).expect("a view");
                        let number = written.first().map_or(0, |w| w.1);
                        assert!(number > last[asked], "page {page}, through a new view: {number} is not after {}", last[asked]);
                        last[asked] = now.max(last[asked]);
                        {
                            let _changing = super::title_memory_remapping();
                            super::title_memory_unmapping(one, PAGE);
                            unsafe { UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS { Value: one as *mut _ }) };
                        }
                        last = [last[asked]; VIEWS];
                    }
                });
            }
            for t in 0..THREADS {
                let (by_bits, past, title_beside) = (&by_bits, &past, &title_beside);
                s.spawn(move || {
                    super::map_decouple_here(level);
                    super::REST_IN_TEST.set(rest);
                    super::OPEN_UNLOCKED_HERE.set(open_first.then_some(true));
                    super::ALIAS_HERE.set(aliases);
                    super::GUARD_OUTSIDE_HERE.set(outside);
                    super::PORT_HERE.set(port);
                    let mut last = [[0u64; PAGES]; VIEWS];
                    let mut seed = t as u64 * 7919 + 1;
                    let mut next = |n: usize| {
                        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                        (seed >> 33) as usize % n
                    };
                    for _ in 0..500 {
                        let page = next(PAGES);
                        let from = page - next(page.min(3) + 1);
                        let to = page + 1 + next((PAGES - page).min(3));
                        // Written through one view, asked about at another.
                        let (through, asked) = (all[next(VIEWS)], next(VIEWS));
                        #[allow(unused_assignments)]
                        let mut how = 0;
                        let (at, last) = (all[asked], &mut last[asked]);
                        if next(4) != 0 {
                            // As in the test above, or after a word of ours,
                            // or past the guard.
                            let word = through + page * PAGE + t * 8;
                            // SAFETY (both): as above.
                            // (Waited for: other tests hold changes of mapping.)
                            // (Some as a copy of the title's, or a store of it, does.)
                            if next(3) == 0
                                && super::put_beside(word / PAGE, 1, |delta| unsafe {
                                    (word.wrapping_add(delta) as *mut u64).write_volatile(3);
                                }) == super::Beside::Done
                            {
                                title_beside.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                let (now, written) = writes(at + from * PAGE, at + to * PAGE, true).expect("a view");
                                let number = written.iter().find(|w| w.0 == at / PAGE + page).map_or(0, |w| w.1);
                                assert!(number > last[page], "page {page}, beside: {number} is not after {}", last[page]);
                                for l in &mut last[from..to] {
                                    *l = now;
                                }
                                continue;
                            }
                            let reading = (next(3) == 0).then(super::title_memory_reading);
                            how = usize::from(reading.is_some());
                            let beside = reading.as_ref().and_then(|_| crate::inplace::beside(word, 8));
                            if let Some(to) = beside {
                                unsafe { (to as *mut u64).write_volatile(2) };
                                super::landed_beside(&[word / 4096], &[(word, 8)]);
                                past.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                assert_eq!(unsafe { (word as *const u64).read_volatile() }, 2, "put elsewhere");
                            } else {
                                how += 2;
                                if next(4) == 0 {
                                    super::writing(word, 8);
                                    how += 4;
                                }
                                // (As a copy of the title's that opens the
                                // block first, `open_unlocked`.)
                                if open_first && next(2) == 0 {
                                    super::opened_for_writing(word);
                                    how += 8;
                                }
                                unsafe { (word as *mut u64).write_volatile(1) };
                            }
                        } else {
                            // Nothing written: what is asked counts as before.
                            by_bits.fetch_add(
                                usize::from(super::published(at + from * PAGE, at + to * PAGE)),
                                std::sync::atomic::Ordering::Relaxed,
                            );
                            let (now, _) = writes(at + from * PAGE, at + to * PAGE, true).expect("a view");
                            for l in &mut last[from..to] {
                                *l = now;
                            }
                            continue;
                        }
                        let (now, written) = writes(at + from * PAGE, at + to * PAGE, true).expect("a view");
                        let number = written.iter().find(|w| w.0 == at / PAGE + page).map_or(0, |w| w.1);
                        assert!(
                            number > last[page],
                            "{VIEWS} views, page {page}, through {:x} ({how}), asked at {:x}: {number} is not after {}",
                            through / PAGE + page,
                            at / PAGE + page,
                            last[page]
                        );
                        for l in &mut last[from..to] {
                            *l = now;
                        }
                    }
                });
            }
        });
        assert!(by_bits.into_inner() > 0, "the bits answered none");
        assert!(past.into_inner() > 0, "nothing was put past the guards");
        assert!(title_beside.into_inner() > 0, "nothing of the title's was put in beside the guards");
        // (The view stays: at its address other tests' memory would be told
        // of these writes.)
    }

    /// A range of a placeholder with views in it is known whole, its holes
    /// among it, until something is mapped into one, unmapped from it or
    /// allocated there. A hole that is no placeholder's is asked about.
    #[test]
    fn holes_are_known_until_the_runtime_tells() {
        use windows_sys::Win32::System::Threading::GetCurrentProcess;
        const BLOCKS: usize = 8;
        // SAFETY (all): a placeholder and a section of our own, which stay.
        let (at, section) = unsafe {
            let at = VirtualAlloc2(
                GetCurrentProcess(),
                std::ptr::null(),
                BLOCKS * PAGE,
                MEM_RESERVE | MEM_RESERVE_PLACEHOLDER,
                PAGE_NOACCESS,
                std::ptr::null_mut(),
                0,
            ) as usize;
            let section =
                CreateFileMappingW(-1isize as _, std::ptr::null(), PAGE_READWRITE, 0, (BLOCKS * PAGE) as u32, std::ptr::null());
            (at, section)
        };
        let map = |block: usize| unsafe {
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
            super::title_memory_remapped(to, PAGE);
        };
        map(1);
        map(5);
        assert!(super::placeholder(at / PAGE) && super::placeholder(at / PAGE + 7) && !super::placeholder(at / PAGE + 5));
        let end = at + BLOCKS * PAGE;
        let ask = |since: u64| -> (u64, Vec<usize>) {
            let (now, written) = writes(at, end, true).expect("a view");
            (now, written.into_iter().filter(|w| w.1 > since).map(|w| w.0 - at / PAGE).collect())
        };
        let (first, all) = ask(0);
        assert_eq!(all, (0..BLOCKS).collect::<Vec<_>>());
        assert!(super::published(at, end), "with its holes");
        // Written; mapped into; unmapped.
        unsafe { ((at + 5 * PAGE) as *mut u8).write_volatile(1) };
        assert!(!super::published(at, end));
        let (second, all) = ask(first);
        assert_eq!(all, [5]);
        map(2);
        assert!(!super::published(at, end));
        let (third, all) = ask(second);
        assert_eq!(all, [2]);
        unsafe { ((at + 2 * PAGE) as *mut u8).write_volatile(1) };
        let (fourth, all) = ask(third);
        assert_eq!(all, [2]);
        super::title_memory_unmapping(at + 5 * PAGE, PAGE);
        unsafe {
            let view = MEMORY_MAPPED_VIEW_ADDRESS { Value: (at + 5 * PAGE) as *mut _ };
            UnmapViewOfFile2(GetCurrentProcess(), view, MEM_PRESERVE_PLACEHOLDER);
        }
        let (fifth, all) = ask(fourth);
        assert_eq!(all, [5]);
        assert!(super::published(at, end));
        // Told of memory there, though there is none: asked about again.
        super::title_memory_allocated(at, PAGE);
        assert!(!super::published(at, end));
        let (_, all) = ask(fifth);
        assert_eq!(all, []);
        // A reservation of the ordinary kind is no placeholder.
        let plain = unsafe { VirtualAlloc(std::ptr::null(), PAGE, MEM_RESERVE, PAGE_NOACCESS) } as usize;
        assert!(!super::placeholder(plain / PAGE));
        super::look_at_holes();
        assert!(!super::published(at, end), "block 0 stays asked about");
        assert!(super::published(at + PAGE, end), "the others are as they were");
        super::title_memory_unmapping(at, BLOCKS * PAGE);
    }

    /// Pages mapped into a placeholder, written and unmapped again, each by a
    /// thread of its own as the runtime does it, while others ask about all
    /// of it: what was written, and that a page came or went, is told to
    /// whoever asks after it, and blocks are known by their bits meanwhile.
    #[test]
    fn no_mapping_is_lost_between_askers() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use windows_sys::Win32::System::Threading::GetCurrentProcess;
        const BLOCKS: usize = 12;
        // SAFETY (all): a placeholder and a section of our own, which stay.
        let (at, section) = unsafe {
            let at = VirtualAlloc2(
                GetCurrentProcess(),
                std::ptr::null(),
                BLOCKS * PAGE,
                MEM_RESERVE | MEM_RESERVE_PLACEHOLDER,
                PAGE_NOACCESS,
                std::ptr::null_mut(),
                0,
            ) as usize;
            for block in 0..BLOCKS - 1 {
                VirtualFree((at + block * PAGE) as *mut _, PAGE, MEM_RELEASE | MEM_PRESERVE_PLACEHOLDER);
            }
            let section =
                CreateFileMappingW(-1isize as _, std::ptr::null(), PAGE_READWRITE, 0, (BLOCKS * PAGE) as u32, std::ptr::null());
            (at, section as usize)
        };
        let end = at + BLOCKS * PAGE;
        let (stop, by_bits) = (AtomicBool::new(false), AtomicUsize::new(0));
        let number = |written: &[(usize, u64)], block: usize| written.iter().find(|w| w.0 == at / PAGE + block).map_or(0, |w| w.1);
        std::thread::scope(|s| {
            let mappers: Vec<_> = (0..4usize)
                .map(|t| {
                    let number = &number;
                    s.spawn(move || {
                        for round in 0..120 {
                            let block = t * 3 + round % 3;
                            let to = at + block * PAGE;
                            let (before, _) = writes(at, end, true).expect("a view");
                            unsafe {
                                let view = MapViewOfFile3(
                                    section as _,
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
                                super::title_memory_remapped(to, PAGE);
                                (to as *mut u8).write_volatile(round as u8);
                            }
                            let (mapped, written) = writes(at, end, true).expect("a view");
                            assert!(number(&written, block) > before, "mapped and written: not told");
                            unsafe { ((to + 9) as *mut u8).write_volatile(round as u8) };
                            let (again, written) = writes(to, to + PAGE, true).expect("a view");
                            assert!(number(&written, block) > mapped, "written again: not told");
                            super::title_memory_unmapping(to, PAGE);
                            unsafe {
                                let view = MEMORY_MAPPED_VIEW_ADDRESS { Value: to as *mut _ };
                                assert_ne!(UnmapViewOfFile2(GetCurrentProcess(), view, MEM_PRESERVE_PLACEHOLDER), 0);
                            }
                            let _ = again;
                        }
                    })
                })
                .collect();
            for t in 0..3usize {
                let (stop, by_bits) = (&stop, &by_bits);
                s.spawn(move || {
                    let mut k = t;
                    while !stop.load(Ordering::Relaxed) {
                        k = (k * 5 + 3) % 64;
                        let (from, to) = (at + k % 6 * PAGE, end - k / 8 % 5 * PAGE);
                        by_bits.fetch_add(usize::from(super::published(from, to)), Ordering::Relaxed);
                        assert!(writes(from, to, true).is_some());
                    }
                });
            }
            let failed = mappers.into_iter().map(|m| m.join()).filter(Result::is_err).count();
            stop.store(true, Ordering::Relaxed);
            assert_eq!(failed, 0);
        });
        assert!(by_bits.into_inner() > 0, "the bits answered none");
        // All unmapped: known whole, and nothing but holes.
        writes(at, end, true).expect("a view");
        assert!(super::published(at, end));
        super::title_memory_unmapping(at, BLOCKS * PAGE);
    }

    /// A block's bit goes with everything that makes it the title's to write,
    /// or forgets it.
    #[test]
    fn bits_go_with_the_guard() {
        // SAFETY: a view of a section of our own, which stays.
        let at = unsafe {
            let section =
                CreateFileMappingW(-1isize as _, std::ptr::null(), PAGE_READWRITE, 0, (2 * PAGE) as u32, std::ptr::null());
            MapViewOfFile(section, FILE_MAP_WRITE, 0, 0, 2 * PAGE).Value as usize
        };
        let end = at + 2 * PAGE;
        let takes: [&dyn Fn(); 4] = [
            &|| super::title_memory_remapped(at, PAGE),
            // SAFETY: the view.
            &|| unsafe { ((at + 8) as *mut u8).write_volatile(1) },
            &|| super::writing(at, 1),
            // (Told again, as of a view mapped there next: it is read-only.)
            &|| {
                super::title_memory_unmapping(at, PAGE);
                assert!(!super::published(at, end), "forgotten");
                super::title_memory_remapped(at, PAGE);
                let mut old = 0;
                // SAFETY: the view.
                unsafe { VirtualProtect(at as *const _, PAGE, PAGE_READWRITE, &mut old) };
            },
        ];
        for (i, take) in takes.iter().enumerate() {
            writes(at, end, true).expect("a view");
            assert!(super::published(at, end), "{i}");
            take();
            assert!(!super::published(at, end), "{i}");
            assert!(super::published(at + PAGE, end), "{i}: the other block");
        }
        super::title_memory_unmapping(at, 2 * PAGE);
    }

    /// A range's bits are all of its blocks', whatever lies beside them.
    #[test]
    fn bits_of_ranges() {
        static BITS: super::Bits = super::Bits::new();
        let blocks = [0usize, 1, 63, 64, 65, 127, 128, 200, 65535, 65536, 65537, 1 << 20, (1 << 31) - 1];
        for &b in &blocks {
            assert!(!BITS.all(b, b + 1));
            BITS.set(b);
            assert!(BITS.all(b, b + 1));
        }
        assert!(BITS.all(0, 2) && BITS.all(63, 66) && BITS.all(127, 129) && BITS.all(65535, 65538));
        assert!(!BITS.all(0, 3) && !BITS.all(62, 64) && !BITS.all(65534, 65536) && !BITS.all(5, 5));
        for b in 300..700 {
            BITS.set(b);
        }
        assert!(BITS.all(300, 700) && !BITS.all(299, 700) && !BITS.all(300, 701));
        BITS.clear(511);
        assert!(!BITS.all(300, 700) && BITS.all(300, 511) && BITS.all(512, 700));
        assert!(!BITS.all(1 << 40, (1 << 40) + 1), "outside the address space");
    }
}

#[cfg(test)]
mod lock_profile_tests {
    use super::*;

    /// The spin's switches: on by default with 20 us; `0` off; `alt` in
    /// turn; the microseconds bounded.
    #[test]
    fn the_guard_spin_is_on_by_default() {
        assert_eq!(parse_spin(None), 1);
        assert_eq!(parse_spin(Some("1")), 1);
        assert_eq!(parse_spin(Some(" 0 ")), 0);
        assert_eq!(parse_spin(Some("alt")), 2);
        assert_eq!(parse_spin_us(None), 20);
        assert_eq!(parse_spin_us(Some("50")), 50);
        assert_eq!(parse_spin_us(Some("x")), 20);
        assert_eq!(parse_spin_us(Some("99999")), 1000);
        if std::env::var_os("VICTORY_GUARD_SPIN").is_none() && std::env::var_os("VICTORY_GUARD_SPIN_US").is_none() {
            assert_eq!(lock_spin(), std::time::Duration::from_micros(20));
        }
    }

    /// One holder at a time, spinning or not: eight threads add to a count
    /// that is not atomic, under a lock taken with and without the spin, and
    /// no addition is lost; a holder that keeps the lock past the spin is
    /// waited for asleep, and the waiter then gets it.
    #[test]
    fn a_spinning_take_still_lets_one_thread_hold_the_lock() {
        for spin in [std::time::Duration::ZERO, std::time::Duration::from_micros(20), std::time::Duration::from_micros(200)] {
            let m = std::sync::Arc::new(Mutex::new((0u64, 0u32)));
            let threads: Vec<_> = (0..8)
                .map(|_| {
                    let m = m.clone();
                    std::thread::spawn(move || {
                        for _ in 0..2000 {
                            let mut g = take_spinning(&m, spin);
                            // Read, give the others a chance, write back.
                            let (n, inside) = *g;
                            assert_eq!(inside, 0, "two holders at once");
                            g.1 = 1;
                            std::hint::spin_loop();
                            *g = (n + 1, 0);
                        }
                    })
                })
                .collect();
            threads.into_iter().for_each(|t| t.join().expect("no panic"));
            assert_eq!(m.lock().unwrap().0, 8 * 2000, "spin {spin:?}");
        }
        // Held past the spin: the waiter sleeps and gets it once let go.
        let m = std::sync::Arc::new(Mutex::new(0u32));
        let g = m.lock().unwrap();
        let waiter = {
            let m = m.clone();
            std::thread::spawn(move || {
                let mut g = take_spinning(&m, std::time::Duration::from_micros(50));
                *g += 1;
            })
        };
        std::thread::sleep(std::time::Duration::from_millis(20));
        drop(g);
        waiter.join().expect("no panic");
        assert_eq!(*m.lock().unwrap(), 1);
        // A poisoned lock is taken as it is.
        let p = std::sync::Arc::new(Mutex::new(5u32));
        let q = p.clone();
        let _ = std::thread::spawn(move || {
            let _g = q.lock().unwrap();
            panic!("poisons the lock");
        })
        .join();
        assert_eq!(*take_spinning(&p, std::time::Duration::from_micros(20)), 5);
    }

    /// `VICTORY_GUARD_LOCK_PROFILE`: off unless `1`; off, a take of the
    /// guards' lock notes nothing; on, it is noted where it was taken with the
    /// time held, what runs under it is counted, and the frame line names
    /// both and empties the notes.
    #[test]
    fn the_guard_lock_profile_is_off_by_default_and_counts() {
        use std::sync::atomic::Ordering::Relaxed;
        assert!(parse_lock_profile(Some("1")) && parse_lock_profile(Some(" 1 ")));
        assert!(!parse_lock_profile(None) && !parse_lock_profile(Some("0")) && !parse_lock_profile(Some("on")));
        if std::env::var_os("VICTORY_GUARD_LOCK_PROFILE").is_none() {
            assert!(!lock_profile(), "off by default");
            assert!(lock_profile_line(1.0).is_none());
        }
        let noted = |line: u32| {
            HELD_AT.lock().unwrap_or_else(|e| e.into_inner()).iter().find(|e| e.0.file().ends_with("watch.rs") && e.0.line() == line).map(|e| (e.1, e.2))
        };
        // Off: nothing noted, nothing timed.
        LOCK_PROFILE.store(1, Relaxed);
        let off = line!() + 1;
        let g = guards();
        drop(g);
        drop(under(COVER));
        assert_eq!(noted(off), None);
        // On.
        LOCK_PROFILE.store(2, Relaxed);
        let on = line!() + 1;
        let g = guards();
        std::thread::sleep(std::time::Duration::from_millis(3));
        drop(g);
        let timed = line!() + 1;
        let g = guards_timed();
        drop(g);
        {
            let _cover = under(COVER);
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        let (takes, held) = noted(on).expect("noted where it was taken");
        assert!(takes >= 1 && held >= 3_000_000, "{takes} takes, {held} ns");
        assert!(noted(timed).is_some(), "through guards_timed: its caller's place");
        assert!(UNDER[COVER][0].load(Relaxed) >= 1 && UNDER[COVER][1].load(Relaxed) >= 1_000_000);
        let said = lock_profile_line(1.0).expect("on");
        assert!(said.contains(&format!("watch.rs:{on} ")) && said.contains("cover "), "{said}");
        assert_eq!(noted(on), None, "the line takes the notes");
        LOCK_PROFILE.store(0, Relaxed);
    }
}

#[cfg(test)]
mod guard_first_tests {
    use super::*;

    struct GuardFirstTestGuard(Option<bool>);

    impl GuardFirstTestGuard {
        fn set(on: Option<bool>) -> Self {
            let prev = GUARD_FIRST_IN_TEST.replace(on);
            Self(prev)
        }
    }

    impl Drop for GuardFirstTestGuard {
        fn drop(&mut self) {
            GUARD_FIRST_IN_TEST.set(self.0);
        }
    }

    struct MappedView {
        addr: windows_sys::Win32::System::Memory::MEMORY_MAPPED_VIEW_ADDRESS,
        size: usize,
    }

    impl MappedView {
        fn new(blocks: usize) -> Self {
            use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
            use windows_sys::Win32::System::Memory::{CreateFileMappingW, FILE_MAP_WRITE, MapViewOfFile, PAGE_READWRITE};
            let size = blocks * BLOCK;
            // SAFETY: fresh pagefile-backed section mapped read-write; closing
            // the section handle leaves the view holding the section alive.
            let addr = unsafe {
                let section = CreateFileMappingW(
                    INVALID_HANDLE_VALUE,
                    std::ptr::null(),
                    PAGE_READWRITE,
                    0,
                    size as u32,
                    std::ptr::null(),
                );
                assert!(!section.is_null());
                let view = MapViewOfFile(section, FILE_MAP_WRITE, 0, 0, size);
                CloseHandle(section);
                view
            };
            assert!(!addr.Value.is_null());
            Self { addr, size }
        }

        fn base(&self) -> usize {
            self.addr.Value as usize
        }
    }

    impl Drop for MappedView {
        fn drop(&mut self) {
            use windows_sys::Win32::System::Memory::UnmapViewOfFile;
            title_memory_unmapping(self.base(), self.size);
            // SAFETY: our view is still mapped until dropped here.
            unsafe { UnmapViewOfFile(self.addr) };
        }
    }

    static GUARD_FIRST_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn guard_first_is_off_by_default_and_noops_when_disabled() {
        let _serial = GUARD_FIRST_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        for off in [None, Some(""), Some("0"), Some(" 0 "), Some("false"), Some("true"), Some("2")] {
            assert!(!parse_guard_first(off), "{off:?}");
        }
        for on in [Some("1"), Some(" 1 ")] {
            assert!(parse_guard_first(on), "{on:?}");
        }
        if std::env::var_os("VICTORY_GUARD_FIRST").is_none() {
            assert!(!guard_first_on(), "VICTORY_GUARD_FIRST must default to off");
        }
        let view = MappedView::new(2);
        let v = view.base();
        writes(v, v + 2 * BLOCK, true).expect("a view");
        assert!(published(v, v + 2 * BLOCK));
        // Fault block 1 so the span is guarded (block 0) and unpublished (block 1).
        // SAFETY: inside our mapped view; the handler opens block 1.
        unsafe { ((v + BLOCK + 8) as *mut u8).write_volatile(0x11) };
        assert!(guarded(v, v + 2 * BLOCK) && !published(v, v + 2 * BLOCK));

        let _off = GuardFirstTestGuard::set(Some(false));
        let original = vec![(v + 32, v + BLOCK + 64)];
        let mut ranges = original.clone();
        let before = TAKES.get();
        guard_first(&mut ranges);
        assert_eq!(TAKES.get() - before, 0, "disabled guard_first must not lock guards");
        assert_eq!(ranges, original, "disabled guard_first must return immediately");
        assert!(!published(v, v + 2 * BLOCK));
        assert!(writable(v + BLOCK));
    }

    #[test]
    fn guard_first_merges_touching_block_spans_and_publishes() {
        let _serial = GUARD_FIRST_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(
            merged(vec![(30, 40), (10, 10), (20, 10), (10, 20), (20, 25), (15, 22), (40, 50)]),
            vec![(10, 25), (30, 50)]
        );

        let view = MappedView::new(4);
        let v = view.base();
        writes(v, v + 4 * BLOCK, true).expect("a view");
        assert!(published(v, v + 4 * BLOCK));
        // Open blocks 1 and 2 via writes; blocks 0 and 3 remain guarded.
        // SAFETY: inside our mapped view; the handler opens blocks 1 and 2.
        unsafe {
            ((v + BLOCK + 8) as *mut u8).write_volatile(0x21);
            ((v + 2 * BLOCK + 8) as *mut u8).write_volatile(0x22);
        }
        let span_a = (v + 64, v + BLOCK + 128); // blocks 0..2
        let span_b = (v + 2 * BLOCK + 32, v + 3 * BLOCK + 64); // blocks 2..4 (touches 0..2 at block 2)
        assert!(guarded(span_a.0, span_a.1) && !published(span_a.0, span_a.1));
        assert!(guarded(span_b.0, span_b.1) && !published(span_b.0, span_b.1));

        let _on = GuardFirstTestGuard::set(Some(true));
        let mut ranges = vec![span_b, span_a];
        let before = TAKES.get();
        guard_first(&mut ranges);
        let during = TAKES.get() - before;
        // One merged run [0..4) whose first block is protected takes the lock
        // once under one_take (or twice without it), not once per span.
        assert_eq!(during, if one_take() { 1 } else { 2 }, "expected one merged guard run");
        assert!(published(v, v + 4 * BLOCK));
        assert!(!writable(v + BLOCK) && !writable(v + 2 * BLOCK));

        // Subsequent per-span `writes` answer from published bits without locking guards.
        let before_writes = TAKES.get();
        assert!(writes(span_a.0, span_a.1, true).is_some());
        assert!(writes(span_b.0, span_b.1, true).is_some());
        assert_eq!(TAKES.get() - before_writes, 0, "published spans must not re-guard");
    }

    #[test]
    fn guard_first_keeps_non_touching_spans_apart_and_leaves_gap_unguarded() {
        let _serial = GUARD_FIRST_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let view = MappedView::new(7);
        let v = view.base();
        writes(v, v + 7 * BLOCK, true).expect("a view");
        assert!(published(v, v + 7 * BLOCK));
        // Fault block 1 (span A), block 3 (unrequested gap), and block 5 (span B).
        // SAFETY: inside our mapped view; the handler opens those blocks.
        unsafe {
            ((v + BLOCK + 8) as *mut u8).write_volatile(0x31);
            ((v + 3 * BLOCK + 8) as *mut u8).write_volatile(0x33);
            ((v + 5 * BLOCK + 8) as *mut u8).write_volatile(0x35);
        }
        let span_a = (v + 100, v + BLOCK + 200); // blocks 0..2
        let span_b = (v + 5 * BLOCK + 10, v + 6 * BLOCK + 100); // blocks 5..7
        let gap = (v + 3 * BLOCK, v + 4 * BLOCK);

        let _on = GuardFirstTestGuard::set(Some(true));
        let mut ranges = vec![span_b, span_a];
        guard_first(&mut ranges);

        assert!(published(span_a.0, span_a.1));
        assert!(published(span_b.0, span_b.1));
        assert!(!writable(v + BLOCK) && !writable(v + 5 * BLOCK));
        // Block 3 in the unrequested gap must remain unguarded and writable.
        assert!(!published(gap.0, gap.1), "gap block must not be published");
        assert!(!guarded(gap.0, gap.1), "gap block must not be guarded");
        assert!(writable(gap.0), "gap block must stay writable");
    }

    #[test]
    fn guard_first_skips_published_owned_ahead_unguarded_and_empty_spans() {
        let _serial = GUARD_FIRST_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let pub_view = MappedView::new(2);
        let owned_view = MappedView::new(2);
        let ahead_view = MappedView::new(2);
        let fresh_view = MappedView::new(2);

        let (p, o, a, f) = (pub_view.base(), owned_view.base(), ahead_view.base(), fresh_view.base());
        writes(p, p + 2 * BLOCK, true).expect("pub view");
        writes(o, o + 2 * BLOCK, true).expect("owned view");
        writes(a, a + 2 * BLOCK, true).expect("ahead view");
        // Open block 1 on owned_view and ahead_view so both are guarded && !published.
        // SAFETY: inside our mapped views; the handler opens block 1.
        unsafe {
            ((o + BLOCK + 8) as *mut u8).write_volatile(0x41);
            ((a + BLOCK + 8) as *mut u8).write_volatile(0x42);
        }
        assert!(published(p, p + 2 * BLOCK));
        assert!(guarded(o, o + 2 * BLOCK) && !published(o, o + 2 * BLOCK));
        assert!(guarded(a, a + 2 * BLOCK) && !published(a, a + 2 * BLOCK));
        assert!(!guarded(f, f + 2 * BLOCK));

        struct OwnedCleanup(usize, bool);
        impl Drop for OwnedCleanup {
            fn drop(&mut self) {
                if self.1 {
                    disown(self.0);
                }
            }
        }
        let owned_ok = own(o, 2 * BLOCK);
        assert!(owned_ok, "expected watch::own to succeed");
        let _owned_guard = OwnedCleanup(o, owned_ok);

        struct AheadCleanup(Vec<(usize, usize)>, bool);
        impl Drop for AheadCleanup {
            fn drop(&mut self) {
                let mut j = journal_mut();
                j.ahead = std::mem::take(&mut self.0);
                j.kept = self.1;
            }
        }
        let _ahead_guard = {
            let mut j = journal_mut();
            let prev = (std::mem::take(&mut j.ahead), j.kept);
            j.ahead = disjoint(vec![(a / PAGE, (a + 2 * BLOCK).div_ceil(PAGE))]);
            j.kept = true;
            AheadCleanup(prev.0, prev.1)
        };

        let _on = GuardFirstTestGuard::set(Some(true));
        let mut ranges = vec![
            (p, p + 2 * BLOCK),
            (o, o + 2 * BLOCK),
            (a, a + 2 * BLOCK),
            (f, f + 2 * BLOCK),
            (p, p),
            (p + 64, p),
        ];
        let before = TAKES.get();
        guard_first(&mut ranges);
        assert_eq!(TAKES.get() - before, 0, "all skipped spans must not lock guards");
        assert!(ranges.is_empty(), "expected every span to be filtered out, left {ranges:?}");
        assert!(!published(o, o + 2 * BLOCK) && writable(o + BLOCK), "owned span must stay untouched");
        assert!(!published(a, a + 2 * BLOCK) && writable(a + BLOCK), "ahead span must stay untouched");
    }

    #[test]
    fn guard_first_keeps_coherence_when_written_before_writes() {
        let _serial = GUARD_FIRST_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let view = MappedView::new(2);
        let v = view.base();
        writes(v, v + 2 * BLOCK, true).expect("a view");
        // First write opens block 1.
        // SAFETY: inside our mapped view; the handler opens block 1.
        unsafe { ((v + BLOCK + 8) as *mut u8).write_volatile(0x51) };
        assert!(guarded(v, v + 2 * BLOCK) && !published(v, v + 2 * BLOCK));

        let _on = GuardFirstTestGuard::set(Some(true));
        let mut ranges = vec![(v, v + 2 * BLOCK)];
        guard_first(&mut ranges);
        assert!(published(v, v + 2 * BLOCK));
        let before_clean = TAKES.get();
        let (after_prepass, _) = writes(v, v + 2 * BLOCK, true).expect("published answer");
        assert_eq!(TAKES.get() - before_clean, 0);

        // Title writes block 1 again AFTER guard_first and BEFORE the span's writes.
        // SAFETY: inside our mapped view; the handler faults, opens, and unpublishes block 1.
        unsafe { ((v + BLOCK + 16) as *mut u8).write_volatile(0x52) };
        assert!(!published(v, v + 2 * BLOCK), "write after guard_first must unpublish block 1");
        assert!(writable(v + BLOCK));

        let before_dirty = TAKES.get();
        let (asking, written) = writes(v, v + 2 * BLOCK, true).expect("re-guarded answer");
        assert!(TAKES.get() - before_dirty > 0, "dirty block must re-enter guard");
        assert!(asking > after_prepass);
        assert!(
            written.iter().any(|&(page, at)| page == v / PAGE + 1 && at > after_prepass),
            "expected dirty page {} after {after_prepass}, got {written:?}",
            v / PAGE + 1
        );
        assert!(!writable(v + BLOCK));
        assert!(published(v, v + 2 * BLOCK));
    }
}

#[cfg(test)]
mod journal_read_tests {
    use super::*;

    /// The batch's check agrees with the exact one where the notes are one
    /// number, and never says "nothing new" where the exact one does not.
    #[test]
    fn nothing_new_min_agrees_with_the_exact_check() {
        let start = 0x7d00_0000_0000usize;
        let len = 4 * PAGE;
        assert!(own(start, len));
        let (first, _) = writes(start, start + len, false).expect("answered from the journal");
        owner_wrote(start + PAGE, 8);
        let (second, _) = writes(start, start + len, false).expect("answered from the journal");
        for taken in [0, first, second, second + 5] {
            let exact = nothing_new(start, start + len, start / PAGE, &[taken; 4], 0);
            let min = journal_read().nothing_new_min(start, start + len, taken);
            assert_eq!(min, exact, "taken {taken}");
        }
        let mixed = [second, first, second, second];
        let exact = nothing_new(start, start + len, start / PAGE, &mixed, 0);
        assert!(!journal_read().nothing_new_min(start, start + len, first) || exact);
        assert!(!exact);
        disown(start);
    }
}

/// `written_epochs` (after trustno1-coder/VIctory-NVIDIA
/// #3756): the journal's notes without its lock lose none, answer as the
/// map did, and move with the switch. Run alone (`--exact`,
/// `--test-threads=1`): they change the switch for the process.
#[cfg(test)]
mod epochs_tests {
    use super::*;
    use crate::epochs::LEAF;
    use std::collections::BTreeMap;

    /// Sets `written_epochs` and moves the notes, as a submission's end does.
    fn set_epochs(on: bool) {
        crate::perf::WRITTEN_EPOCHS.set(if on { "1" } else { "0" }).expect("a choice");
        epochs_follow(&mut journal_mut());
    }

    /// The frame line in every build says what readers waited for notes
    /// under way, and nothing while the switch is off and nothing was
    /// counted; a wait and a change are counted for it.
    #[test]
    fn the_lean_frame_line_counts_waits_for_notes_under_way() {
        use std::sync::atomic::Ordering::Relaxed;
        assert_eq!(
            epochs_part(true, [30, 4_500_000, 20, 1], 10.0),
            "written_epochs 1, per frame, all threads: 3.0 waits for notes under way 0.450 ms, 2.0 quick answers given up; 1 changes of where the notes are kept"
        );
        assert!(epochs_part(false, [0, 0, 0, 2], 0.0).starts_with("written_epochs 0, per frame, all threads: 0.0 waits"));
        let before: [u64; 4] = std::array::from_fn(|i| EPOCH_WAITS[i].load(Relaxed));
        epoch_waits(crate::epochs::Waits { waited: 2, ns: 700, gave_up: 1 });
        epoch_waits(crate::epochs::Waits::default());
        let after: [u64; 4] = std::array::from_fn(|i| EPOCH_WAITS[i].load(Relaxed));
        assert!(after[0] >= before[0] + 2 && after[1] >= before[1] + 700 && after[2] >= before[2] + 1);
    }

    /// Puts `written_epochs` back as it was, when dropped.
    struct Back(bool);

    impl Back {
        fn new() -> Self {
            epochs_start();
            Self(crate::perf::written_epochs())
        }
    }

    impl Drop for Back {
        fn drop(&mut self) {
            set_epochs(self.0);
        }
    }

    fn rng(mut seed: u64) -> impl FnMut() -> u64 {
        move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        }
    }

    /// Pages far from any memory of the process's: only the journal knows
    /// them. Across the line between two leaves.
    const SPAN: usize = 24;
    fn base() -> usize {
        (1 << 30) + 5 * LEAF - SPAN / 2
    }

    /// Some distinct pages of the span, in order, each with parts.
    fn some_pages(next: &mut dyn FnMut() -> u64, most: u64) -> Vec<(usize, u16)> {
        let mut pages: Vec<(usize, u16)> = (0..1 + next() % most)
            .map(|_| {
                let parts = if next() % 3 == 0 { WHOLE } else { (next() as u16).max(1) };
                (base() + next() as usize % SPAN, parts)
            })
            .collect();
        pages.sort_unstable_by_key(|p| p.0);
        pages.dedup_by_key(|p| p.0);
        pages
    }

    /// An answer: its number, the range, what it said, and for pages it said
    /// were written after `taken` the parts said to be.
    struct Answer {
        n: u64,
        first: usize,
        last: usize,
        list: Vec<(usize, u64)>,
        taken: u64,
        parts: Vec<(usize, u16)>,
    }

    impl Answer {
        fn new(n: u64, first: usize, last: usize, list: Vec<(usize, u64)>, taken: u64) -> Self {
            let stale: Vec<(usize, u64)> = list.iter().filter(|w| w.1 > taken).map(|w| (w.0, taken)).collect();
            let bits = parts_written(&stale);
            Answer { n, first, last, list, taken, parts: stale.iter().map(|s| s.0).zip(bits).collect() }
        }
    }

    /// What one round saw.
    #[derive(Default)]
    struct Seen {
        notes: Vec<(usize, u16, u64)>,
        answers: Vec<Answer>,
        landings: Vec<(u64, Vec<(usize, u64)>)>,
        flips: usize,
    }

    /// Every note under a lower number than an answer's is in it (the
    /// page's number at least the note's), with its parts named where the
    /// note came after `taken`; every landing's "before" holds every note
    /// under a lower number on its block (or is unknown: `u64::MAX`).
    fn check(seen: &Seen) -> Result<(), String> {
        let mut by_page: BTreeMap<usize, Vec<(u64, u16)>> = BTreeMap::new();
        for &(page, parts, at) in &seen.notes {
            by_page.entry(page).or_default().push((at, parts));
        }
        for notes in by_page.values_mut() {
            notes.sort_unstable();
        }
        let below = |page: usize, n: u64| by_page.get(&page).map(|v| &v[..v.partition_point(|w| w.0 < n)]).unwrap_or(&[]);
        for a in &seen.answers {
            for page in a.first..a.last {
                let Some(&(last, _)) = below(page, a.n).last() else {
                    continue;
                };
                let said = a.list.iter().find(|w| w.0 == page).map_or(0, |w| w.1);
                if said < last {
                    return Err(format!("lost: page {page:#x} noted at {last}, answer {} said {said}", a.n));
                }
                if last > a.taken {
                    let bits = a.parts.iter().find(|p| p.0 == page).map(|p| p.1);
                    let due = below(page, a.n).iter().filter(|w| w.0 > a.taken).fold(0u16, |m, w| m | w.1);
                    if bits.is_none_or(|bits| bits & due != due) {
                        return Err(format!("parts lost: page {page:#x} due {due:#06x} after {}, answer {} said {bits:?}", a.taken, a.n));
                    }
                }
            }
        }
        for (at, before) in &seen.landings {
            for &(block, was) in before {
                let last = below(block, *at).last().map_or(0, |w| w.0);
                if was != u64::MAX && was < last {
                    return Err(format!("landing {at}: block {block:#x} said last noted {was}, was {last}"));
                }
            }
        }
        Ok(())
    }

    /// One round: three writers that note what an asking found (without the
    /// lock where the notes are in the table), one under the journal's lock
    /// (as the owner's and our own writes are), one landing, three readers;
    /// with `flip`, a thread moving the notes between map and table.
    fn round(seed: u64, flip: bool) -> Seen {
        const WRITES: usize = 40;
        const READS: usize = 60;
        let notes = Mutex::new(Vec::new());
        let answers = Mutex::new(Vec::new());
        let landings = Mutex::new(Vec::new());
        let flips = std::sync::atomic::AtomicUsize::new(0);
        let running = std::sync::atomic::AtomicUsize::new(8);
        std::thread::scope(|s| {
            for w in 0..3u64 {
                let (notes, answers, running) = (&notes, &answers, &running);
                s.spawn(move || {
                    let mut next = rng(seed ^ (w + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15));
                    for _ in 0..WRITES {
                        let pages = some_pages(&mut next, 3);
                        let (first, last) = (pages[0].0, pages[pages.len() - 1].0 + 1);
                        let (now, list) = note_found(&pages, first, last);
                        notes.lock().unwrap().extend(pages.iter().map(|&(p, parts)| (p, parts, now)));
                        // Its answer is an answer too.
                        let taken = now.saturating_sub(1 + next() % 200);
                        answers.lock().unwrap().push(Answer::new(now, first, last, list, taken));
                    }
                    running.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
                });
            }
            {
                let (notes, running) = (&notes, &running);
                s.spawn(move || {
                    let mut next = rng(seed ^ 0x51);
                    for _ in 0..WRITES {
                        let pages = some_pages(&mut next, 3);
                        let mut j = journal_mut();
                        let noting = epochs_noting(&j, pages.iter().map(|p| p.0));
                        let now = next_asking();
                        for &(page, parts) in &pages {
                            j.note_any(page, parts, now);
                        }
                        drop(noting);
                        drop(j);
                        notes.lock().unwrap().extend(pages.iter().map(|&(p, parts)| (p, parts, now)));
                    }
                    running.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
                });
            }
            {
                let (notes, landings, running) = (&notes, &landings, &running);
                s.spawn(move || {
                    let mut next = rng(seed ^ 0x77);
                    for _ in 0..WRITES {
                        let blocks = some_pages(&mut next, 2);
                        let others: Vec<usize> = if next() % 3 == 0 { vec![base() + next() as usize % SPAN] } else { Vec::new() };
                        let others: Vec<usize> = others.into_iter().filter(|o| blocks.iter().all(|b| b.0 != *o)).collect();
                        let (now, before) = note_landed(&blocks, &others);
                        let mut n = notes.lock().unwrap();
                        n.extend(blocks.iter().map(|&(p, parts)| (p, parts, now)));
                        n.extend(others.iter().map(|&p| (p, WHOLE, now)));
                        drop(n);
                        landings.lock().unwrap().push((now, before));
                    }
                    running.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
                });
            }
            for r in 0..3u64 {
                let (answers, running) = (&answers, &running);
                s.spawn(move || {
                    let mut next = rng(seed ^ (r + 11).wrapping_mul(0xd1b5_4a32_d192_ed03));
                    for _ in 0..READS {
                        let a = base() + next() as usize % SPAN;
                        let b = a + 1 + next() as usize % (base() + SPAN - a);
                        let (n, list) = journal_now(a, b);
                        let taken = n.saturating_sub(1 + next() % 200);
                        answers.lock().unwrap().push(Answer::new(n, a, b, list, taken));
                    }
                    running.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
                });
            }
            if flip {
                let (flips, running) = (&flips, &running);
                s.spawn(move || {
                    let mut next = rng(seed ^ 0xf1);
                    while running.load(std::sync::atomic::Ordering::Relaxed) != 0 {
                        std::thread::sleep(std::time::Duration::from_micros(next() % 300));
                        let was = EPOCHS_GEN.load(std::sync::atomic::Ordering::SeqCst);
                        set_epochs(next() % 2 == 0);
                        if EPOCHS_GEN.load(std::sync::atomic::Ordering::SeqCst) != was {
                            flips.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        }
                    }
                });
            }
        });
        Seen {
            notes: notes.into_inner().unwrap(),
            answers: answers.into_inner().unwrap(),
            landings: landings.into_inner().unwrap(),
            flips: flips.into_inner(),
        }
    }

    /// No answer misses a note under a lower number, whoever noted it and
    /// wherever the notes were kept: 500 randomized rounds of concurrent
    /// writers and readers, in the table, in the map, and moving between
    /// them while they run. (Run alone: `--exact`.)
    #[test]
    fn no_note_is_lost_under_concurrent_writers_and_readers() {
        let _back = Back::new();
        let waited_before = crate::epochs::WAITED_IN_TESTS.load(std::sync::atomic::Ordering::Relaxed);
        let (mut answers, mut notes, mut flips) = (0, 0, 0);
        for round_no in 0..500u64 {
            // A fifth in the map alone (as before), two fifths in the table
            // alone, two fifths moving between them.
            let (on, flip) = match round_no % 5 {
                0 => (false, false),
                1 | 2 => (true, false),
                _ => (round_no % 2 == 0, true),
            };
            set_epochs(on);
            let seen = round(0x2545_f491_4f6c_dd1d ^ round_no.wrapping_mul(0x9e37_79b9), flip);
            if let Err(why) = check(&seen) {
                panic!("round {round_no} (table {on}, moving {flip}): {why}");
            }
            answers += seen.answers.len();
            notes += seen.notes.len();
            flips += seen.flips;
        }
        let waited = crate::epochs::WAITED_IN_TESTS.load(std::sync::atomic::Ordering::Relaxed) - waited_before;
        println!("500 rounds: {answers} answers, {notes} page notes, {flips} moves, {waited} waits for notes under way");
        assert!(waited > 0, "no reader ever met a note under way: the rounds did not test the race");
    }

    /// The launch value is taken up at the first use of the journal (the
    /// suite runs with `VICTORY_WRITTEN_EPOCHS=1` and without).
    #[test]
    fn the_launch_value_is_taken_up() {
        epochs_start();
        let j = journal();
        assert_eq!(on_locked(&j), crate::perf::written_epochs());
    }

    /// The interleaving that loses a note in the order upstream used (an
    /// answer reads, then takes its number; a writer takes its number, then
    /// notes), played step by step: there the answer's number is above the
    /// note's and the page is missing from it; here the answer waits for the
    /// note under way and has it.
    #[test]
    fn an_answer_after_a_writer_s_number_has_its_note() {
        let _back = Back::new();
        set_epochs(true);
        // (Pages none of the other tests note.)
        let (page, other) = (base() + SPAN + 3, base() + SPAN + 4);
        // Ours: the writer is counted in, has its number, and has not noted.
        let (number, took) = std::sync::mpsc::channel();
        let (go, went) = std::sync::mpsc::channel::<()>();
        let (n, list, m) = std::thread::scope(|s| {
            s.spawn(move || {
                let noting = epochs_noting_free([page].into_iter()).expect("in the table");
                let m = next_asking();
                number.send(m).unwrap();
                went.recv().unwrap();
                std::thread::sleep(std::time::Duration::from_millis(20));
                EPOCHS.note(page, WHOLE, m);
                drop(noting);
            });
            let m = took.recv().unwrap();
            let n = next_asking();
            go.send(()).unwrap();
            let list = epochs_list(page, page + 1);
            (n, list, m)
        });
        assert!(m < n);
        assert_eq!(list, [(page, m)], "the answer under {n} lacks the note under {m}");
        // Upstream's order, same steps: lost.
        let (number, took) = std::sync::mpsc::channel();
        let (go, went) = std::sync::mpsc::channel::<()>();
        let (n, list, m) = std::thread::scope(|s| {
            s.spawn(move || {
                let m = next_asking();
                number.send(m).unwrap();
                went.recv().unwrap();
                EPOCHS.note(other, WHOLE, m);
            });
            let m = took.recv().unwrap();
            let mut waits = crate::epochs::Waits::default();
            let list = EPOCHS.list(other, other + 1, &mut waits);
            let n = next_asking();
            go.send(()).unwrap();
            (n, list, m)
        });
        assert!(m < n && list.iter().all(|w| w.0 != other), "upstream's order kept the note here");
        // (A copy taken under that answer holds the page as of `n`, after
        // the write noted under `m`, which it never copied.)
        assert_eq!(EPOCHS.last(other), m);
    }

    /// A move of the notes to the map waits for a writer counted in on the
    /// table: its note is in the map after; a writer after the move goes to
    /// the map.
    #[test]
    fn a_move_to_the_map_waits_for_a_note_under_way() {
        let _back = Back::new();
        set_epochs(true);
        let page = base() + SPAN + 8;
        let noting = epochs_noting_free([page].into_iter()).expect("in the table");
        let m = next_asking();
        std::thread::scope(|s| {
            let mover = s.spawn(|| set_epochs(false));
            std::thread::sleep(std::time::Duration::from_millis(30));
            EPOCHS.note(page, WHOLE, m);
            drop(noting);
            mover.join().unwrap();
        });
        assert_eq!(noted_at(page), Some(m), "the note under way is not in the map");
        assert!(epochs_noting_free([page].into_iter()).is_none());
    }

    /// A quick answer (`nothing_new`) gives up where a note is under way
    /// (the exact refresh then asks), and says "nothing new" once it is in
    /// only if it is not newer.
    #[test]
    fn a_quick_answer_gives_up_on_a_note_under_way() {
        let _back = Back::new();
        set_epochs(true);
        let page = base() + SPAN + 6;
        let taken = next_asking();
        assert!(epochs_holds(page, page + 1, &[taken], 0));
        let noting = epochs_noting_free([page].into_iter()).expect("in the table");
        assert!(!epochs_holds(page, page + 1, &[taken], 0), "a note under way, and nothing new said");
        let now = next_asking();
        EPOCHS.note(page, WHOLE, now);
        drop(noting);
        assert!(!epochs_holds(page, page + 1, &[taken], 0));
        assert!(epochs_holds(page, page + 1, &[now], 0));
        assert!(epochs_holds(page, page + 1, &[0], now));
        assert!(!epochs_holds(page, page + 1, &[0], 0));
    }

    /// The map (as before) and the table, given the same notes in the same
    /// order, answer alike: pages and numbers of a range, a page's last note
    /// before, the parts written after any number.
    #[test]
    fn the_table_answers_as_the_map_did() {
        for seed in 1..=40u64 {
            let mut next = rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15));
            let mut j = Journal {
                written: BTreeMap::new(),
                parts: std::collections::HashMap::with_hasher(std::hash::BuildHasherDefault::new()),
                ahead: Vec::new(),
                ahead_asked: 0,
                kept: false,
            };
            let t = Box::new(crate::epochs::Table::new());
            let base = 3 * LEAF - 20;
            let mut now = 0;
            for _ in 0..600 {
                now += 1 + next() % 3;
                let page = base + next() as usize % 40;
                let parts = match next() % 4 {
                    0 => WHOLE,
                    1 => 0,
                    _ => next() as u16,
                };
                assert_eq!(t.note(page, epochs_parts(parts), now), j.note(page, parts, now), "seed {seed}: the last note before");
                if next() % 4 == 0 {
                    let a = base + next() as usize % 40;
                    let b = a + next() as usize % (base + 41 - a);
                    let mut w = crate::epochs::Waits::default();
                    let map: Vec<(usize, u64)> = j.written.range(a..b).map(|(&p, &w)| (p, w)).collect();
                    assert_eq!(t.list(a, b, &mut w), map, "seed {seed}");
                    let taken = now.saturating_sub(next() % 30);
                    for &(page, write) in &map {
                        if write > taken {
                            assert_eq!(t.parts_since(page, taken), j.parts_since(page, taken), "seed {seed} page {page} after {taken}");
                        }
                    }
                }
            }
        }
    }

    /// Notes made in the map are in the table when the switch goes on, and
    /// those made in the table are in the map when it goes off: the same
    /// answers before and after each move.
    #[test]
    fn the_notes_move_with_the_switch_and_answer_alike() {
        let _back = Back::new();
        set_epochs(false);
        let mut next = rng(0x1234_5678);
        let (first, last) = (base(), base() + SPAN);
        let answer = |taken: u64| {
            let (_, list) = journal_now(first, last);
            let stale: Vec<(usize, u64)> = list.iter().filter(|w| w.1 > taken).map(|w| (w.0, taken)).collect();
            let parts = parts_written(&stale);
            (list, parts)
        };
        let note_some = |next: &mut dyn FnMut() -> u64| -> u64 {
            let mut taken = 0;
            for i in 0..60 {
                let pages = some_pages(next, 4);
                let (now, _) = if i % 3 == 0 { note_landed(&pages, &[]) } else { note_found(&pages, pages[0].0, pages[pages.len() - 1].0 + 1) };
                if i == 30 {
                    taken = now;
                }
            }
            taken
        };
        let taken = note_some(&mut next);
        let in_map = answer(taken);
        set_epochs(true);
        assert_eq!(answer(taken), in_map, "map to table");
        let taken = note_some(&mut next);
        let in_table = answer(taken);
        set_epochs(false);
        assert_eq!(answer(taken), in_table, "table to map");
        set_epochs(true);
        assert_eq!(answer(taken), in_table, "map to table again");
        // And a landing's "before" is the last note either way.
        let blocks = [(base() + 2, 0b1u16)];
        let (noted, _) = note_found(&blocks, base() + 2, base() + 3);
        let (at_table, before_table) = note_landed(&blocks, &[]);
        assert_eq!(before_table, [(base() + 2, noted)]);
        set_epochs(false);
        let (_, before_map) = note_landed(&blocks, &[]);
        assert_eq!(before_map, [(base() + 2, at_table)]);
    }
}

#[cfg(test)]
mod census_tests;
#[cfg(test)]
mod skip_card_tests;
