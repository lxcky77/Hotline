//! Which processors our own threads run on, where a processor has two kinds
//! of cores. `cpu_sets` and `keep_on_fast_cores` are fxceless/victory-fork's
//! (`framelog.rs`, commit 0b0074e0, GPL-3.0-or-later, as this). The fast
//! sets by last-level cache (`VICTORY_CACHE_CORES`) are avatarmanz/
//! VIctory-7900XTX's (commit 7c3d839c, with PR #284's b7deaecd reading the
//! cache records to the last one; GPL-3.0, as this). `VICTORY_OWN_CPUS`
//! (our processors apart from the title's) is ported by hand from
//! DoubleGhosty/cool_fox PR #183 (waldyss, after KyleS98/VIctory-Neo
//! `cores.rs`; GPL-3.0, as this). Two kinds of cores (`hybrid`, `ecores`,
//! `pcores`): [`hybrid`].

mod hybrid;

/// The system's processor sets of group 0: each one's id and its efficiency
/// class (higher is faster).
fn cpu_sets() -> Vec<(u32, u8)> {
    use windows_sys::Win32::System::SystemInformation::{GetSystemCpuSetInformation, SYSTEM_CPU_SET_INFORMATION};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let mut bytes = 0u32;
    // SAFETY: a size query, then the call into a buffer of that size.
    unsafe { GetSystemCpuSetInformation(std::ptr::null_mut(), 0, &mut bytes, GetCurrentProcess(), 0) };
    let mut buffer = vec![0u64; (bytes as usize).div_ceil(8).max(1)];
    // SAFETY: as above; the buffer holds `bytes` bytes, aligned for the records.
    let ok = unsafe { GetSystemCpuSetInformation(buffer.as_mut_ptr().cast(), bytes, &mut bytes, GetCurrentProcess(), 0) };
    let mut sets = Vec::new();
    let mut at = 0usize;
    while ok != 0 && at + size_of::<SYSTEM_CPU_SET_INFORMATION>() <= bytes as usize {
        // SAFETY: a record inside the buffer; each says its own size.
        let info = unsafe { &*(buffer.as_ptr().cast::<u8>().add(at).cast::<SYSTEM_CPU_SET_INFORMATION>()) };
        if info.Size == 0 {
            break;
        }
        // SAFETY: the record's type is CpuSet (the only one there is).
        let set = unsafe { &info.Anonymous.CpuSet };
        if set.Group == 0 {
            sets.push((set.Id, set.EfficiencyClass));
        }
        at += info.Size as usize;
    }
    sets
}

/// The bytes of the last-level cache each processor set of group 0 shares,
/// by set id (none known: empty).
fn l3_of_sets() -> Vec<(u32, u32)> {
    use windows_sys::Win32::System::SystemInformation::{GetSystemCpuSetInformation, SYSTEM_CPU_SET_INFORMATION};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let by_processor = l3_by_processor();
    // Processor indices to set ids.
    let mut bytes = 0u32;
    // SAFETY: as for `cpu_sets`.
    unsafe { GetSystemCpuSetInformation(std::ptr::null_mut(), 0, &mut bytes, GetCurrentProcess(), 0) };
    let mut buffer = vec![0u64; (bytes as usize).div_ceil(8).max(1)];
    // SAFETY: as above.
    let ok = unsafe { GetSystemCpuSetInformation(buffer.as_mut_ptr().cast(), bytes, &mut bytes, GetCurrentProcess(), 0) };
    let mut sizes = Vec::new();
    let mut at = 0usize;
    while ok != 0 && at + size_of::<SYSTEM_CPU_SET_INFORMATION>() <= bytes as usize {
        // SAFETY: a record inside the buffer; each says its own size.
        let info = unsafe { &*(buffer.as_ptr().cast::<u8>().add(at).cast::<SYSTEM_CPU_SET_INFORMATION>()) };
        if info.Size == 0 {
            break;
        }
        // SAFETY: the record's type is CpuSet (the only one there is).
        let set = unsafe { &info.Anonymous.CpuSet };
        if set.Group == 0
            && let Some(&size) = by_processor.get(set.LogicalProcessorIndex as usize)
        {
            sizes.push((set.Id, size));
        }
        at += info.Size as usize;
    }
    sizes
}

/// The largest cache of each logical processor of group 0, by its index
/// (none known: zeroes).
fn l3_by_processor() -> [u32; 64] {
    use windows_sys::Win32::System::SystemInformation::{GetLogicalProcessorInformationEx, RelationCache};
    let mut bytes = 0u32;
    // SAFETY: a size query, then the call into a buffer of that size.
    unsafe { GetLogicalProcessorInformationEx(RelationCache, std::ptr::null_mut(), &mut bytes) };
    let mut buffer = vec![0u8; (bytes as usize).max(1)];
    // SAFETY: as above; the buffer holds `bytes` bytes.
    let ok = unsafe { GetLogicalProcessorInformationEx(RelationCache, buffer.as_mut_ptr().cast(), &mut bytes) };
    if ok != 0 { largest_caches(&buffer[..(bytes as usize).min(buffer.len())]) } else { [0; 64] }
}

/// The largest cache of each logical processor of group 0, by its index, of
/// the cache records `GetLogicalProcessorInformationEx` wrote. Each says its
/// own size, less than the structure's (whose union is as large as its
/// largest member): the last one, left out where a whole structure was
/// asked for (an L3 listed last with it), is read too.
fn largest_caches(records: &[u8]) -> [u32; 64] {
    use windows_sys::Win32::System::SystemInformation::{RelationCache, SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX};
    let mut by_processor = [0u32; 64];
    let mut at = 0usize;
    while let Some(rest) = records.get(at..).filter(|r| r.len() >= 8) {
        let size = u32::from_ne_bytes([rest[4], rest[5], rest[6], rest[7]]) as usize;
        if size == 0 || size > rest.len() {
            break;
        }
        // SAFETY: plain data, of which zeroes are a value.
        let mut info: SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX = unsafe { std::mem::zeroed() };
        // The record's own bytes; the rest of the structure stays zero.
        let n = size.min(size_of_val(&info));
        // SAFETY: `n` bytes inside both.
        unsafe { std::ptr::copy_nonoverlapping(rest.as_ptr(), (&raw mut info).cast::<u8>(), n) };
        if info.Relationship == RelationCache {
            // SAFETY: a cache record (asked for), with at least its first group mask.
            let cache = unsafe { &info.Anonymous.Cache };
            let mask = unsafe { cache.Anonymous.GroupMask };
            if mask.Group == 0 {
                for (p, size) in by_processor.iter_mut().enumerate() {
                    if mask.Mask >> p & 1 != 0 {
                        *size = (*size).max(cache.CacheSize);
                    }
                }
            }
        }
        at += size;
    }
    by_processor
}

/// Whether the cores of the largest last-level cache count as the fast
/// ones where all cores are of one class (`VICTORY_CACHE_CORES=1`; off by
/// default here, on in avatarmanz's fork). On a processor with two core
/// complexes of which one has the stacked cache (Ryzen 7900X3D, 7950X3D,
/// 9900X3D, 9950X3D) every core reports the same efficiency class, so
/// nothing was asked for: our threads ran on either complex. Their work
/// (compares, hashes, copies of tens of megabytes a frame) is the kind the
/// larger cache serves. Nothing changes on a processor whose caches are all
/// alike, or with two kinds of cores.
fn cache_cores() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_CACHE_CORES").is_some_and(|v| v == "1"))
}

/// The sets of the fastest class, if there are slower ones too.
fn fast_by_class(sets: &[(u32, u8)]) -> Vec<u32> {
    let best = sets.iter().map(|c| c.1).max().unwrap_or(0);
    let fast: Vec<u32> = sets.iter().filter(|c| c.1 == best).map(|c| c.0).collect();
    if fast.len() == sets.len() { Vec::new() } else { fast }
}

/// The sets on the largest last-level cache (`l3`: bytes by set id), if
/// another one is smaller and the largest serves at least eight sets.
fn fast_by_cache(sets: &[(u32, u8)], l3: &[(u32, u32)]) -> Vec<u32> {
    let size = |id: u32| l3.iter().find(|s| s.0 == id).map_or(0, |s| s.1);
    let sizes: Vec<u32> = sets.iter().map(|s| size(s.0)).collect();
    let (Some(&most), Some(&least)) = (sizes.iter().max(), sizes.iter().min()) else {
        return Vec::new();
    };
    if least == 0 || least == most {
        return Vec::new();
    }
    let fast: Vec<u32> = sets.iter().filter(|s| size(s.0) == most).map(|s| s.0).collect();
    if fast.len() < 8 { Vec::new() } else { fast }
}

/// The fast sets: those of the fastest class if there are slower ones, else
/// those of the largest cache where [`cache_cores`] asks for that.
fn fast_of(sets: &[(u32, u8)]) -> Vec<u32> {
    let by_class = fast_by_class(sets);
    if !by_class.is_empty() || !cache_cores() {
        return by_class;
    }
    let fast = fast_by_cache(sets, &l3_of_sets());
    tracing::info!(fast = fast.len(), of = sets.len(), "fast sets by last-level cache (VICTORY_CACHE_CORES=1)");
    fast
}

/// `VICTORY_FAST_CORES`: 0: no thread asks; 1: the threads a frame waits for
/// one by one; 2 (the default): the threads they share their work with too;
/// 3: those that work beside the rest as well (lists translated, descriptors
/// made): more threads by then than the fast cores run at a time, while the
/// slow ones stood idle.
fn stage() -> u32 {
    static STAGE: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *STAGE.get_or_init(|| std::env::var("VICTORY_FAST_CORES").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(2))
}

/// Asks the system to run the calling thread, which a frame waits for, on
/// the fast cores only, where the processor has two kinds. That fork's submit
/// thread was found on a slow one in 1,529 looks of 24,021. (A selection of
/// processors is a preference the scheduler keeps unless nothing of it is
/// free.) The title's threads are not asked for.
pub(crate) fn keep_on_fast_cores(what: &str) {
    ask(what, 1);
}

/// [`keep_on_fast_cores`] for one of the threads a submission's preparing or
/// a landing shares its work with.
pub(crate) fn keep_helper_on_fast_cores(what: &str) {
    ask(what, 2);
}

/// [`keep_on_fast_cores`] for one of many threads whose work is ahead of what
/// a frame waits for.
pub(crate) fn keep_many_on_fast_cores(what: &str) {
    ask(what, 3);
}

fn ask(what: &str, from: u32) {
    use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadSelectedCpuSets};
    // `VICTORY_OWN_CPUS=hybrid`, `ecores`, `pcores`: by the thread's tier,
    // whatever `VICTORY_FAST_CORES` says.
    if let Policy::Tiered(tiered) = policy() {
        tiered.keep(what);
        return;
    }
    if let Policy::Own(own) = policy() {
        // `VICTORY_OWN_CPUS`: every thread of ours that asks keeps to our
        // processors, whatever `VICTORY_FAST_CORES` says (as #183).
        // SAFETY: our own thread and a list of the system's own set ids.
        let ok = unsafe { SetThreadSelectedCpuSets(GetCurrentThread(), own.as_ptr(), own.len() as u32) };
        if ok == 0 {
            tracing::warn!(what, error = %std::io::Error::last_os_error(), "the thread could not be kept on VICTORY_OWN_CPUS");
        }
        return;
    }
    if stage() < from {
        return;
    }
    static FAST: std::sync::OnceLock<(Vec<u32>, usize)> = std::sync::OnceLock::new();
    let (fast, of) = FAST.get_or_init(|| {
        let sets = cpu_sets();
        (fast_of(&sets), sets.len())
    });
    // All alike (or nothing known): nothing to ask for.
    if fast.is_empty() {
        return;
    }
    // SAFETY: our own thread and a list of the system's own set ids.
    let ok = unsafe { SetThreadSelectedCpuSets(GetCurrentThread(), fast.as_ptr(), fast.len() as u32) };
    if ok == 0 {
        tracing::warn!(what, error = %std::io::Error::last_os_error(), "the thread could not be kept on the fast cores");
    } else {
        tracing::info!(what, fast = fast.len(), of, "the thread is kept on the fast cores (VICTORY_FAST_CORES=0: not)");
    }
}

/// For one of our threads whose work no frame waits for, on its own thread:
/// the slow cores under `VICTORY_OWN_CPUS=hybrid`, `ecores` or `pcores`
/// (`name`: as [`hybrid`] knows it). Otherwise nothing, as before: these
/// threads never asked, and follow a split's process default by themselves.
pub fn keep_background_thread(name: &str) {
    if let Policy::Tiered(tiered) = policy() {
        tiered.keep_background(name);
    }
}

/// One processor set of group 0, as `VICTORY_OWN_CPUS` sees it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Place {
    /// The set's id (what the system is given).
    id: u32,
    /// Its logical processor number.
    logical: u8,
    /// Which last-level cache it is on (one value for all the sets of one).
    llc: u8,
    /// That cache's bytes (0: not known).
    l3: u32,
    /// Its core's class (higher is faster).
    efficiency_class: u8,
    /// Its core (one value for all the sets of one).
    core_index: u8,
    /// How much the system would rather use it, within its class.
    scheduling_class: u8,
}

/// What `VICTORY_OWN_CPUS` comes to.
#[derive(Debug, PartialEq, Eq)]
enum Own {
    /// Not set (the default): nothing is asked, as before.
    Unset,
    /// Set, but not understood, or naming no processor or every one:
    /// nothing is asked; why.
    Refused(&'static str),
    /// Our processors, and the title's (the rest).
    Split { ours: Vec<Place>, title: Vec<Place> },
    /// Our threads by tier, on a processor with two kinds of cores.
    Tiered(hybrid::Tiered),
}

/// Which processors `asked` names among `all`, and which that leaves the
/// title.
///
/// `auto` (#183): every processor whose last-level cache is not processor
/// 0's. On a two-die Ryzen that is the second die: the title keeps the die
/// of processor 0, which on a 7950X3D / 9950X3D is the die with the stacked
/// cache. The title's own masks number processors from 0 for the console's
/// seven cores (14 logical with SMT), so they fall on that die whatever
/// its cache is; the choice follows processor 0, not the larger cache.
/// One last-level cache (one die, or a processor with two kinds of cores
/// on one cache): nothing to split. Two kinds of cores are looked for
/// first: the low-power island of some has a last-level cache of its own,
/// and is no second die.
///
/// `hybrid`, `ecores`, `pcores`: see [`hybrid`].
///
/// `<first>-<last>` (#183): those logical processors, by number.
fn own_of(asked: Option<&str>, all: &[Place]) -> Own {
    let Some(asked) = asked.map(str::trim).filter(|a| !a.is_empty()) else {
        return Own::Unset;
    };
    if let Some(mode) = hybrid::Mode::of(asked) {
        return match hybrid::hybrid_of(all) {
            Some(hybrid) => Own::Tiered(hybrid::Tiered { mode, hybrid }),
            None => Own::Refused("not two kinds of cores, or too few of either (8 fast and 4 slow logical processors)"),
        };
    }
    let ours: Vec<Place> = if asked.eq_ignore_ascii_case("auto") {
        if hybrid::mixed(all) {
            return Own::Refused("two kinds of cores: not split by last-level cache");
        }
        let Some(first) = all.iter().find(|p| p.logical == 0) else {
            return Own::Refused("processor 0 is not among the sets");
        };
        all.iter().filter(|p| p.llc != first.llc).copied().collect()
    } else {
        let Some((from, to)) = asked.split_once('-') else {
            return Own::Refused("not understood: auto, hybrid, ecores, pcores, or <first>-<last>");
        };
        let (Ok(from), Ok(to)) = (from.trim().parse::<u8>(), to.trim().parse::<u8>()) else {
            return Own::Refused("not understood: auto, hybrid, ecores, pcores, or <first>-<last>");
        };
        all.iter().filter(|p| (from..=to).contains(&p.logical)).copied().collect()
    };
    if ours.is_empty() {
        return Own::Refused(if asked.eq_ignore_ascii_case("auto") {
            "one last-level cache: nothing to split"
        } else {
            "names no processor"
        });
    }
    if ours.len() >= all.len() {
        return Own::Refused("names every processor");
    }
    let title = all.iter().filter(|p| !ours.contains(p)).copied().collect();
    Own::Split { ours, title }
}

/// Logical processor numbers in runs: `0-13, 16`.
fn runs(places: &[Place]) -> String {
    let mut numbers: Vec<u8> = places.iter().map(|p| p.logical).collect();
    numbers.sort_unstable();
    numbers.dedup();
    let mut out: Vec<String> = Vec::new();
    let mut at = 0;
    while at < numbers.len() {
        let mut end = at;
        while end + 1 < numbers.len() && numbers[end + 1] == numbers[end] + 1 {
            end += 1;
        }
        out.push(if end == at { numbers[at].to_string() } else { format!("{}-{}", numbers[at], numbers[end]) });
        at = end + 1;
    }
    out.join(", ")
}

/// The largest last-level cache among `places`, in MiB (0: not known).
fn cache_mib(places: &[Place]) -> u32 {
    places.iter().map(|p| p.l3).max().unwrap_or(0) >> 20
}

/// Which side has the larger last-level cache (the stacked one).
fn stacked(ours: &[Place], title: &[Place]) -> &'static str {
    match (cache_mib(ours), cache_mib(title)) {
        (0, _) | (_, 0) => "not known",
        (o, t) if t > o => "the title's",
        (o, t) if o > t => "ours (the title's die has the smaller cache)",
        _ => "neither (the caches are alike)",
    }
}

/// The launch line of a split.
fn split_line(asked: &str, ours: &[Place], title: &[Place], default_set: bool) -> String {
    format!(
        "own processors (VICTORY_OWN_CPUS={asked}): ours {} ({} of {}, last-level cache {} MiB), the title's {} ({} MiB); \
         the larger cache is {}; process default set: {default_set}. Our threads that ask (victory-submit, -send, -relay, \
         -late-wait, -aside, -heap-sync, -ask-beside, -wide, -list, landing helpers) and every thread that asks nothing \
         (pipeline and DirectStorage workers, mapping threads, driver threads, title threads without a mask of their own) \
         run on ours; title threads with a mask of their own keep it",
        runs(ours),
        ours.len(),
        ours.len() + title.len(),
        cache_mib(ours),
        runs(title),
        cache_mib(title),
        stacked(ours, title),
    )
}

/// The system's processor sets of group 0, with their places.
fn places() -> Vec<Place> {
    use windows_sys::Win32::System::SystemInformation::{GetSystemCpuSetInformation, SYSTEM_CPU_SET_INFORMATION};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let l3 = l3_by_processor();
    let mut bytes = 0u32;
    // SAFETY: a size query, then the call into a buffer of that size.
    unsafe { GetSystemCpuSetInformation(std::ptr::null_mut(), 0, &mut bytes, GetCurrentProcess(), 0) };
    let mut buffer = vec![0u64; (bytes as usize).div_ceil(8).max(1)];
    // SAFETY: as above; the buffer holds `bytes` bytes, aligned for the records.
    let ok = unsafe { GetSystemCpuSetInformation(buffer.as_mut_ptr().cast(), bytes, &mut bytes, GetCurrentProcess(), 0) };
    let mut places = Vec::new();
    let mut at = 0usize;
    while ok != 0 && at + size_of::<SYSTEM_CPU_SET_INFORMATION>() <= bytes as usize {
        // SAFETY: a record inside the buffer; each says its own size.
        let info = unsafe { &*(buffer.as_ptr().cast::<u8>().add(at).cast::<SYSTEM_CPU_SET_INFORMATION>()) };
        if info.Size == 0 {
            break;
        }
        // SAFETY: the record's type is CpuSet (the only one there is).
        let set = unsafe { &info.Anonymous.CpuSet };
        if set.Group == 0 {
            places.push(Place {
                id: set.Id,
                logical: set.LogicalProcessorIndex,
                llc: set.LastLevelCacheIndex,
                l3: l3.get(set.LogicalProcessorIndex as usize).copied().unwrap_or(0),
                efficiency_class: set.EfficiencyClass,
                core_index: set.CoreIndex,
                // SAFETY: the one use the system makes of these bytes.
                scheduling_class: unsafe { set.Anonymous2.SchedulingClass },
            });
        }
        at += info.Size as usize;
    }
    places
}

/// What `VICTORY_OWN_CPUS` (launch only; see [`own_of`]) is for the threads
/// that ask.
#[derive(Debug)]
enum Policy {
    /// Not set, or refused: as before it was there.
    Nothing,
    /// The set ids our threads keep to.
    Own(Vec<u32>),
    /// Each thread by its tier.
    Tiered(hybrid::Tiered),
}

victory_core::launch_var!("VICTORY_OWN_CPUS", "", "The CPU sets our threads keep to (auto, hybrid|ecores|pcores by the thread's tier, or <first>-<last>; unset: none)");

/// What `VICTORY_OWN_CPUS` comes to. Once a split's ids are chosen they are also the process's default, which every
/// thread that asks nothing follows: our workers that never ask, the
/// driver's threads, and the title's threads that set no mask. A title
/// thread with a mask of its own (the title imports `SetThreadGroupAffinity`)
/// keeps it: a mask wins over a default it does not overlap. The modes of
/// [`hybrid`] give no default (see there).
fn policy() -> &'static Policy {
    static POLICY: std::sync::OnceLock<Policy> = std::sync::OnceLock::new();
    POLICY.get_or_init(|| {
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, SetProcessDefaultCpuSets};
        let asked = std::env::var("VICTORY_OWN_CPUS").ok();
        let Some(asked) = asked.as_deref().map(str::trim).filter(|a| !a.is_empty()) else {
            return Policy::Nothing;
        };
        settle(Some(asked), &places(), |ids| {
            // SAFETY: our own process and a list of the system's own set ids.
            unsafe { SetProcessDefaultCpuSets(GetCurrentProcess(), ids.as_ptr(), ids.len() as u32) != 0 }
        })
    })
}

/// [`policy`] of `asked` on a processor of `all`, and its launch line;
/// `set_default` gives the process its default (for a split, nothing else).
fn settle(asked: Option<&str>, all: &[Place], set_default: impl FnOnce(&[u32]) -> bool) -> Policy {
    let said = asked.map_or("", str::trim);
    let (ours, title) = match own_of(asked, all) {
        Own::Unset => return Policy::Nothing,
        Own::Refused(why) => {
            match hybrid::hybrid_of(all) {
                // (`auto` is the default: nothing to warn of.)
                Some(hybrid) if said.eq_ignore_ascii_case("auto") => tracing::info!("{}", hybrid::hint(&hybrid)),
                _ => tracing::warn!(asked = said, of = all.len(), why, "VICTORY_OWN_CPUS: nothing is asked, as before"),
            }
            return Policy::Nothing;
        }
        Own::Tiered(tiered) => {
            tracing::info!("{}", hybrid::line(&tiered, all));
            return Policy::Tiered(tiered);
        }
        Own::Split { ours, title } => (ours, title),
    };
    let ids: Vec<u32> = ours.iter().map(|p| p.id).collect();
    let ok = set_default(&ids);
    tracing::info!("{}", split_line(said, &ours, &title, ok));
    if std::env::var("VICTORY_TITLE_AFFINITY").is_ok_and(|v| v.trim().eq_ignore_ascii_case("ignore")) {
        tracing::warn!(
            "VICTORY_OWN_CPUS with VICTORY_TITLE_AFFINITY=ignore: no title thread keeps a mask, so all of them follow \
             the process default onto our processors and the title's are left idle"
        );
    }
    if cache_cores() {
        tracing::info!("VICTORY_OWN_CPUS is set: VICTORY_CACHE_CORES and VICTORY_FAST_CORES ask nothing");
    }
    Policy::Own(ids)
}

/// At launch, before any title thread runs: `VICTORY_OWN_CPUS` is read, and
/// if set its line is said and a split's process default given. Unset:
/// nothing.
pub fn own_cpus_at_launch() {
    let _ = policy();
}

/// The priority `victory-submit` runs at (`queue::behind`).
pub(crate) const SUBMIT_PRIORITY: i32 = windows_sys::Win32::System::Threading::THREAD_PRIORITY_ABOVE_NORMAL;

/// A translator priority (`None`: normal, as set by nobody) that is not
/// below the submitting thread's is put one below it; one below already is
/// kept. After trustno1-coder/VIctory-NVIDIA#3500 (SackDipo): there the
/// eight translators could run at the submitting thread's own priority,
/// 653 ms of translation a frame beside it on 12 logical processors.
fn below_submit(priority: Option<i32>, submit: i32) -> Option<i32> {
    if priority.unwrap_or(0) >= submit { Some((submit - 1).max(-2)) } else { priority }
}

/// Whether list translators are kept below the submitting thread
/// (`VICTORY_LIST_BELOW_SUBMIT=1`, launch-only; default 0: as before). Here
/// they set no priority (normal) and `victory-submit` runs above normal,
/// so this changes nothing unless one of the two is changed.
fn list_below_submit() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_LIST_BELOW_SUBMIT").is_some_and(|v| v == "1"))
}

/// For a command-list translator (`victory-list-*`), on its own thread: its
/// processors ([`keep_many_on_fast_cores`]) and, with
/// [`list_below_submit`], a priority below the submitting thread's.
pub(crate) fn keep_list_worker(what: &str) {
    use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority};
    keep_many_on_fast_cores(what);
    if !list_below_submit() {
        return;
    }
    // Translators set no priority of their own.
    let was = None;
    let now = below_submit(was, SUBMIT_PRIORITY);
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        tracing::info!(
            was = was.unwrap_or(0),
            now = now.unwrap_or(0),
            submit = SUBMIT_PRIORITY,
            "list translators run below the submitting thread (VICTORY_LIST_BELOW_SUBMIT=1; 0: as before)"
        );
    });
    if let Some(priority) = now.filter(|_| now != was) {
        // SAFETY: this thread's own priority.
        unsafe { SetThreadPriority(GetCurrentThread(), priority) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_fast_cores_are_those_of_the_best_class_if_there_is_a_worse_one() {
        assert_eq!(fast_by_class(&[(256, 1), (257, 1), (258, 0)]), [256, 257]);
        assert!(fast_by_class(&[(256, 0), (257, 0)]).is_empty());
        assert!(fast_by_class(&[]).is_empty());
        assert!(!cpu_sets().is_empty());
        std::thread::spawn(|| keep_on_fast_cores("test")).join().unwrap();
    }

    /// `VICTORY_LIST_BELOW_SUBMIT` (#3500): one below the submitting
    /// thread unless already below it; here (normal under above normal)
    /// nothing changes.
    #[test]
    fn translators_are_put_below_the_submitting_thread() {
        use windows_sys::Win32::System::Threading::{THREAD_PRIORITY_ABOVE_NORMAL, THREAD_PRIORITY_BELOW_NORMAL};
        assert_eq!(below_submit(Some(1), 1), Some(0));
        assert_eq!(below_submit(None, 1), None);
        assert_eq!(below_submit(None, 0), Some(-1));
        assert_eq!(below_submit(Some(THREAD_PRIORITY_BELOW_NORMAL), 2), Some(THREAD_PRIORITY_BELOW_NORMAL));
        assert_eq!(below_submit(Some(2), 2), Some(1));
        assert_eq!(below_submit(Some(-2), -2), Some(-2));
        assert_eq!(SUBMIT_PRIORITY, THREAD_PRIORITY_ABOVE_NORMAL);
        assert_eq!(below_submit(None, SUBMIT_PRIORITY), None, "our translators are below it already");
        // Never at or above the submitting thread, whatever it was.
        for submit in -1..=2 {
            for p in [None, Some(-2), Some(-1), Some(0), Some(1), Some(2)] {
                assert!(below_submit(p, submit).unwrap_or(0) < submit, "{p:?} under {submit}");
            }
        }
        std::thread::spawn(|| keep_list_worker("test")).join().unwrap();
    }

    const MB: u32 = 1 << 20;

    /// A cache record as the system writes it: as many bytes as it says.
    fn cache_record(level: u8, bytes: u32, mask: usize) -> Vec<u8> {
        use windows_sys::Win32::System::SystemInformation::{
            CACHE_RELATIONSHIP, RelationCache, SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX,
        };
        // SAFETY: plain data.
        let mut info: SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX = unsafe { std::mem::zeroed() };
        let size = std::mem::offset_of!(SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX, Anonymous) + size_of::<CACHE_RELATIONSHIP>();
        info.Relationship = RelationCache;
        info.Size = size as u32;
        info.Anonymous.Cache.Level = level;
        info.Anonymous.Cache.CacheSize = bytes;
        info.Anonymous.Cache.Anonymous.GroupMask.Mask = mask;
        // SAFETY: the structure's first `size` bytes.
        unsafe { std::slice::from_raw_parts((&raw const info).cast::<u8>(), size) }.to_vec()
    }

    #[test]
    fn the_last_cache_record_is_read_too() {
        // Two complexes of eight processors, two to a core; the second
        // one's L3, the stacked one, listed last.
        let l2 = |core: usize| cache_record(2, MB, 0x3 << (2 * core));
        let records: Vec<u8> = (0..4)
            .map(l2)
            .chain([cache_record(3, 32 * MB, 0xff)])
            .chain((4..8).map(l2))
            .chain([cache_record(3, 96 * MB, 0xff00)])
            .collect::<Vec<_>>()
            .concat();
        // (Shorter than the structure: the last one holds no whole one.)
        let whole = size_of::<windows_sys::Win32::System::SystemInformation::SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX>();
        assert!(cache_record(3, 0, 0).len() < whole);
        let by_processor = largest_caches(&records);
        assert_eq!(by_processor[..16], [[32 * MB; 8], [96 * MB; 8]].concat()[..]);
        assert!(by_processor[16..].iter().all(|&s| s == 0));
        // The stacked complex is the fast one (with the last record left
        // out, its processors had their L2s and the other one was).
        let sets: Vec<(u32, u8)> = (0..16).map(|i| (i, 0)).collect();
        let l3: Vec<(u32, u32)> = (0..16).map(|i| (i, by_processor[i as usize])).collect();
        assert_eq!(fast_by_cache(&sets, &l3), (8..16).collect::<Vec<_>>());
        // A record cut short, or one of no size: nothing of it, nor after.
        assert_eq!(largest_caches(&records[..records.len() - 1])[8], MB);
        let mut none = cache_record(3, 64 * MB, 0xffff);
        none[4..8].fill(0);
        assert_eq!(largest_caches(&[none, records].concat()), [0; 64]);
        assert_eq!(largest_caches(&[]), [0; 64]);
    }

    /// `n` sets of one class, from id 256.
    fn alike(n: u32) -> Vec<(u32, u8)> {
        (0..n).map(|i| (256 + i, 0)).collect()
    }

    #[test]
    fn the_largest_cache_is_fast_only_where_the_caches_differ() {
        // Two complexes, one with the stacked cache (9950X3D: 16 sets each).
        let sets = alike(32);
        let l3: Vec<(u32, u32)> = (0..32).map(|i| (256 + i, if i < 16 { 96 * MB } else { 32 * MB })).collect();
        assert_eq!(fast_by_cache(&sets, &l3), (256..272).collect::<Vec<_>>());
        // The stacked cache on the second complex: that one.
        let flipped: Vec<(u32, u32)> = (0..32).map(|i| (256 + i, if i < 16 { 32 * MB } else { 96 * MB })).collect();
        assert_eq!(fast_by_cache(&sets, &flipped), (272..288).collect::<Vec<_>>());
        // Two complexes alike (9950X): nothing.
        let even: Vec<(u32, u32)> = (0..32).map(|i| (256 + i, 32 * MB)).collect();
        assert!(fast_by_cache(&sets, &even).is_empty());
        // One complex (7800X3D, 9800X3D): nothing.
        let one: Vec<(u32, u32)> = (0..16).map(|i| (256 + i, 96 * MB)).collect();
        assert!(fast_by_cache(&alike(16), &one).is_empty());
        // Caches not known: nothing.
        assert!(fast_by_cache(&sets, &[]).is_empty());
        assert!(fast_by_cache(&sets, &l3[..16]).is_empty());
        // A larger cache of under eight sets: nothing.
        let few: Vec<(u32, u32)> = (0..32).map(|i| (256 + i, if i < 4 { 64 * MB } else { 32 * MB })).collect();
        assert!(fast_by_cache(&sets, &few).is_empty());
    }

    /// A processor's sets as the system lists them: `cores` cores of
    /// `threads` logical processors each, numbered from 0 with a core's
    /// threads side by side; set ids from 256; a die (one last-level cache,
    /// listed by its first processor's number) every `per_die` cores, with
    /// that die's cache in MiB.
    fn processor(cores: u8, threads: u8, per_die: u8, mib: &[u32]) -> Vec<Place> {
        (0..cores * threads)
            .map(|logical| {
                let die = logical / threads / per_die;
                Place { id: 256 + u32::from(logical), logical, llc: die * per_die * threads, l3: mib[die as usize] * MB, core_index: logical / threads * threads, ..Place::default() }
            })
            .collect()
    }

    fn logical(places: &[Place]) -> Vec<u8> {
        places.iter().map(|p| p.logical).collect()
    }

    /// `VICTORY_OWN_CPUS=auto` on two dies of eight cores, 32 logical
    /// processors (9950X3D, 7950X3D, 9950X): ours are the die without
    /// processor 0, the title keeps processor 0's (the stacked one on an X3D);
    /// the line says which side has the larger cache.
    #[test]
    fn own_cpus_auto_on_two_dies_is_the_die_without_processor_0() {
        // 9950X3D: the stacked cache on the first die.
        let x3d = processor(16, 2, 8, &[96, 32]);
        let Own::Split { ours, title } = own_of(Some("auto"), &x3d) else { panic!("split") };
        assert_eq!(logical(&ours), (16..32).collect::<Vec<_>>());
        assert_eq!(ours.iter().map(|p| p.id).collect::<Vec<_>>(), (272..288).collect::<Vec<_>>(), "set ids, not numbers");
        assert_eq!(logical(&title), (0..16).collect::<Vec<_>>());
        assert_eq!(stacked(&ours, &title), "the title's");
        let line = split_line("auto", &ours, &title, true);
        assert!(line.contains("ours 16-31 (16 of 32, last-level cache 32 MiB), the title's 0-15 (96 MiB)"), "{line}");
        assert!(line.contains("the larger cache is the title's; process default set: true"), "{line}");
        // The title's masks for the console's 14 logical processors (0-13)
        // all fall on its die.
        assert!((0..14).all(|n| title.iter().any(|p| p.logical == n)));
        // Case and spaces as #183's.
        assert_eq!(own_of(Some(" AUTO "), &x3d), own_of(Some("auto"), &x3d));

        // Two dies alike (9950X): the same split, no larger cache.
        let even = processor(16, 2, 8, &[32, 32]);
        let Own::Split { ours, title } = own_of(Some("auto"), &even) else { panic!("split") };
        assert_eq!(logical(&ours), (16..32).collect::<Vec<_>>());
        assert_eq!(stacked(&ours, &title), "neither (the caches are alike)");

        // The stacked cache on the second die: the split still follows
        // processor 0 (where the title's masks fall); the line says so.
        let flipped = processor(16, 2, 8, &[32, 96]);
        let Own::Split { ours, title } = own_of(Some("auto"), &flipped) else { panic!("split") };
        assert_eq!(logical(&ours), (16..32).collect::<Vec<_>>());
        assert_eq!(stacked(&ours, &title), "ours (the title's die has the smaller cache)");

        // Cache sizes not known: the split is the same, the size unknown.
        let unknown = processor(16, 2, 8, &[0, 0]);
        let Own::Split { ours, title } = own_of(Some("auto"), &unknown) else { panic!("split") };
        assert_eq!(ours.len(), 16);
        assert_eq!(stacked(&ours, &title), "not known");
    }

    /// One die (8 cores, 16 logical: 9800X3D, 7800X3D; 6 cores, 12 logical:
    /// 7600X): `auto` has nothing to split and asks nothing.
    #[test]
    fn own_cpus_auto_on_one_die_asks_nothing() {
        for cpu in [processor(8, 2, 8, &[96]), processor(6, 2, 6, &[32]), processor(8, 1, 8, &[32])] {
            assert_eq!(own_of(Some("auto"), &cpu), Own::Refused("one last-level cache: nothing to split"), "{} processors", cpu.len());
        }
    }

    /// Unset or empty: nothing (the old path); a range by number; ranges
    /// naming no processor or all of them, and words not known, are refused.
    #[test]
    fn own_cpus_unset_is_nothing_and_a_range_is_by_number() {
        let x3d = processor(16, 2, 8, &[96, 32]);
        assert_eq!(own_of(None, &x3d), Own::Unset);
        assert_eq!(own_of(Some(""), &x3d), Own::Unset);
        assert_eq!(own_of(Some("  "), &x3d), Own::Unset);
        // A range across the dies: the rest is the title's.
        let Own::Split { ours, title } = own_of(Some("12-19"), &x3d) else { panic!("split") };
        assert_eq!(logical(&ours), (12..20).collect::<Vec<_>>());
        assert_eq!(runs(&title), "0-11, 20-31");
        assert_eq!(own_of(Some(" 16 - 31 "), &x3d), own_of(Some("auto"), &x3d));
        // On one die a range still splits (6 cores: the last two for us).
        let six = processor(6, 2, 6, &[32]);
        let Own::Split { ours, .. } = own_of(Some("8-11"), &six) else { panic!("split") };
        assert_eq!(logical(&ours), [8, 9, 10, 11]);
        assert_eq!(own_of(Some("0-31"), &x3d), Own::Refused("names every processor"));
        assert_eq!(own_of(Some("0-11"), &six), Own::Refused("names every processor"));
        assert_eq!(own_of(Some("40-50"), &x3d), Own::Refused("names no processor"));
        assert_eq!(own_of(Some("9-3"), &x3d), Own::Refused("names no processor"));
        for word in ["1", "x", "on", "16-", "-3", "a-b", "0-300"] {
            assert_eq!(own_of(Some(word), &x3d), Own::Refused("not understood: auto, hybrid, ecores, pcores, or <first>-<last>"), "{word}");
        }
        assert_eq!(own_of(Some("auto"), &[]), Own::Refused("processor 0 is not among the sets"));
    }

    #[test]
    fn processor_numbers_are_said_in_runs() {
        let place = |logical| Place { logical, ..Place::default() };
        assert_eq!(runs(&[]), "");
        assert_eq!(runs(&[place(3)]), "3");
        assert_eq!(runs(&[16, 17, 18, 0, 2, 3, 3].map(place)), "0, 2-3, 16-18");
    }

    /// This machine as `VICTORY_OWN_CPUS=auto` takes it (printed:
    /// `--nocapture`); nothing is asked of the system.
    #[test]
    fn this_machines_own_cpus() {
        let all = places();
        assert!(!all.is_empty());
        match own_of(Some("auto"), &all) {
            Own::Split { ours, title } => println!("{}", split_line("auto", &ours, &title, false)),
            other => println!("{} sets: {other:?}", all.len()),
        }
    }

    /// What the system does with a process default (run alone, it changes
    /// the process: `--ignored --exact --nocapture`): whether a thread made
    /// before it follows it, and whether a thread's own mask that does not
    /// overlap it wins. Prints where each thread ran.
    #[test]
    #[ignore = "changes the process's default processors; run alone"]
    fn a_process_default_and_a_threads_mask() {
        use windows_sys::Win32::System::Kernel::PROCESSOR_NUMBER;
        use windows_sys::Win32::System::Threading::{
            GetCurrentProcess, GetCurrentProcessorNumberEx, GetCurrentThread, SetProcessDefaultCpuSets, SetThreadAffinityMask,
        };
        let all = places();
        let Own::Split { ours, title } = own_of(Some("auto"), &all) else {
            println!("one last-level cache here: nothing to show");
            return;
        };
        // Where a busy thread ran, over about 300 ms.
        fn ran_on() -> Vec<u8> {
            let mut seen = std::collections::BTreeSet::new();
            let start = std::time::Instant::now();
            while start.elapsed() < std::time::Duration::from_millis(300) {
                let mut n = PROCESSOR_NUMBER { Group: 0, Number: 0, Reserved: 0 };
                // SAFETY: an output of the right type.
                unsafe { GetCurrentProcessorNumberEx(&mut n) };
                seen.insert(n.Number);
                std::hint::spin_loop();
            }
            seen.into_iter().collect()
        }
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
        let before = std::thread::spawn(move || {
            go_rx.recv().unwrap();
            ran_on()
        });
        let ids: Vec<u32> = ours.iter().map(|p| p.id).collect();
        // SAFETY: our own process and the system's own set ids.
        assert_ne!(unsafe { SetProcessDefaultCpuSets(GetCurrentProcess(), ids.as_ptr(), ids.len() as u32) }, 0);
        go_tx.send(()).unwrap();
        let made_before = before.join().unwrap();
        let made_after = std::thread::spawn(ran_on).join().unwrap();
        let title_mask: usize = title.iter().filter(|p| p.logical < 14).map(|p| 1usize << p.logical).sum();
        let masked = std::thread::spawn(move || {
            // SAFETY: this thread's own mask.
            assert_ne!(unsafe { SetThreadAffinityMask(GetCurrentThread(), title_mask) }, 0);
            ran_on()
        })
        .join()
        .unwrap();
        println!("ours {}, the title's {}", runs(&ours), runs(&title));
        println!("a thread made before the default ran on {made_before:?}");
        println!("a thread made after it ran on {made_after:?}");
        println!("a thread with a mask on 0-13 ran on {masked:?}");
        // SAFETY: back to no default.
        unsafe { SetProcessDefaultCpuSets(GetCurrentProcess(), std::ptr::null(), 0) };
        let mine = |seen: &[u8]| seen.iter().all(|n| ours.iter().any(|p| p.logical == *n));
        assert!(mine(&made_after), "a thread made after the default follows it");
        assert!(mine(&made_before), "so does one made before it (here: 3 runs of 3)");
        assert!(masked.iter().all(|&n| n < 14), "a mask that does not overlap the default wins");
    }

    /// This machine's sets by last-level cache, as `VICTORY_CACHE_CORES=1`
    /// takes them (printed: `--nocapture`).
    #[test]
    fn this_machines_sets_by_cache() {
        let sets = cpu_sets();
        let l3 = l3_of_sets();
        let fast = fast_by_cache(&sets, &l3);
        let mut sizes: Vec<u32> = l3.iter().map(|s| s.1 / MB).collect();
        sizes.dedup();
        println!("sets {} l3 MiB runs {sizes:?} fast by cache {} {fast:?}", sets.len(), fast.len());
    }
}
