//! Our threads on a processor with two kinds of cores (Intel 12th to 14th
//! generation, Core Ultra): the ones a frame waits for on its fast cores
//! (P), the ones whose work can wait on its slow ones (E).
//! `VICTORY_OWN_CPUS=hybrid`, `ecores` or `pcores`; nothing on a processor
//! whose cores are all of one class.
//!
//! Each of our threads is asked for by itself (`SetThreadSelectedCpuSets`,
//! a preference, not a mask). The process's default is never given here: the
//! driver's threads, Streamline's and the title's without a mask of their
//! own would follow it onto the slow cores.

use super::{Place, runs};

/// The processor sets of a processor with two kinds of cores.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Hybrid {
    /// Set ids of the fastest class.
    pub p_ids: Vec<u32>,
    /// Set ids of every slower class (the low-power island's too).
    pub e_ids: Vec<u32>,
    /// Cores the fast sets are on.
    pub p_cores: usize,
    /// Cores the slow sets are on.
    pub e_cores: usize,
}

/// Fewer fast logical processors than this are not enough for the title's
/// threads and ours.
const LEAST_P: usize = 8;
/// Fewer slow ones than this do not carry our background threads.
const LEAST_E: usize = 4;

/// The fastest class there is (0 where there is no set).
fn best_class(places: &[Place]) -> u8 {
    places.iter().map(|p| p.efficiency_class).max().unwrap_or(0)
}

/// Whether `places` are of more than one class, however many of each.
pub(super) fn mixed(places: &[Place]) -> bool {
    places.iter().any(|p| p.efficiency_class != places[0].efficiency_class)
}

/// The two kinds of cores among `places`; `None` where all are of one class
/// (every dual-die Ryzen) or there are too few of either kind.
pub(super) fn hybrid_of(places: &[Place]) -> Option<Hybrid> {
    if !mixed(places) {
        return None;
    }
    let best = best_class(places);
    let (p, e): (Vec<&Place>, Vec<&Place>) = places.iter().partition(|s| s.efficiency_class == best);
    if p.len() < LEAST_P || e.len() < LEAST_E {
        return None;
    }
    let ids = |sets: &[&Place]| sets.iter().map(|s| s.id).collect::<Vec<u32>>();
    let cores = |sets: &[&Place]| sets.iter().map(|s| s.core_index).collect::<std::collections::BTreeSet<u8>>().len();
    Some(Hybrid { p_ids: ids(&p), e_ids: ids(&e), p_cores: cores(&p), e_cores: cores(&e) })
}

/// How soon a thread's work is waited for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Tier {
    /// A frame waits for this one thread: on P in every mode, never on E.
    Critical,
    /// Shares one piece of work with the thread that waits for it: the
    /// slowest helper is what is waited for.
    ForkJoin,
    /// Works ahead of what a frame waits for (list translators).
    Ahead,
    /// Nothing in the frame waits for it: on E in every mode.
    Background,
}

/// `name` without a worker's number (`victory-list-3`, `dstorage 12`).
fn unnumbered(name: &str) -> &str {
    let name = name.trim();
    let bare = name.trim_end_matches(|c: char| c.is_ascii_digit());
    if bare.len() == name.len() { name } else { bare.trim_end_matches(['-', ' ']) }
}

/// The tier of one of our threads by its name; `None`: not a thread this
/// places (`mapping`, `dstorage real-time`, sound, input, the window's, the
/// watchers', and every thread not ours): the scheduler's, in every mode.
fn known(name: &str) -> Option<Tier> {
    Some(match unnumbered(name) {
        // (`victory-aside` and `victory-ask-beside` work beside a
        // submission, which waits for them.)
        "victory-submit" | "victory-send" | "victory-relay" | "victory-heap-sync" | "heap-sync" | "victory-aside"
        | "aside" | "victory-ask-beside" | "ask-beside" => Tier::Critical,
        // (The last three are `land::Pool`s, as `victory-land` is.)
        "victory-wide" | "victory-land" | "victory-under" | "victory-records" | "victory-views" => Tier::ForkJoin,
        "victory-list" => Tier::Ahead,
        "victory-pipelines" | "victory-pipeline-prefetch" | "victory-known" | "victory-library-save"
        | "victory-library-trim" | "dstorage" | "uploads ahead" | "texture ahead" | "victory-bury" | "bury"
        | "victory-drops" | "victory-ask-early" | "ask-early" | "victory-late-wait" | "late-wait"
        | "victory-auto-trim" | "victory-memory-map" | "title-prewarm" => Tier::Background,
        _ => return None,
    })
}

/// The tier of one of our threads. A name nobody classified is
/// [`Tier::ForkJoin`]: never E, and [`Tiered::sets`] places it nowhere.
pub(super) fn tier_of(name: &str) -> Tier {
    known(name).unwrap_or(Tier::ForkJoin)
}

/// Which threads `VICTORY_OWN_CPUS` places.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Mode {
    /// Critical on P, background on E, the rest the scheduler's.
    Hybrid,
    /// And the list translators on E.
    Ecores,
    /// Everything on P but the background threads.
    Pcores,
}

impl Mode {
    /// The mode `asked` names, if it names one (else `auto`, a range, or
    /// nothing known).
    pub(super) fn of(asked: &str) -> Option<Mode> {
        let asked = asked.trim();
        [Mode::Hybrid, Mode::Ecores, Mode::Pcores].into_iter().find(|m| asked.eq_ignore_ascii_case(m.name()))
    }

    fn name(self) -> &'static str {
        match self {
            Mode::Hybrid => "hybrid",
            Mode::Ecores => "ecores",
            Mode::Pcores => "pcores",
        }
    }

    fn says(self) -> &'static str {
        match self {
            Mode::Hybrid => "critical on P, background on E, fork-join and list translators left to the scheduler",
            Mode::Ecores => "critical on P, list translators and background on E, fork-join left to the scheduler",
            Mode::Pcores => "critical, fork-join and list translators on P, background on E",
        }
    }
}

/// One kind of cores.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    P,
    E,
}

/// Where `mode` puts `tier` (`None`: the scheduler's).
fn kind_of(mode: Mode, tier: Tier) -> Option<Kind> {
    match (tier, mode) {
        (Tier::Critical, _) => Some(Kind::P),
        (Tier::Background, _) | (Tier::Ahead, Mode::Ecores) => Some(Kind::E),
        (Tier::Ahead | Tier::ForkJoin, Mode::Pcores) => Some(Kind::P),
        (Tier::Ahead | Tier::ForkJoin, _) => None,
    }
}

/// A mode on this processor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Tiered {
    pub mode: Mode,
    pub hybrid: Hybrid,
}

impl Tiered {
    /// The sets the thread `name` is asked to keep to, if any.
    fn sets(&self, name: &str) -> Option<&[u32]> {
        Some(match kind_of(self.mode, known(name)?)? {
            Kind::P => &self.hybrid.p_ids,
            Kind::E => &self.hybrid.e_ids,
        })
    }

    /// Asks the system to run the calling thread, `name`, on its tier's
    /// cores; nothing where the mode leaves it to the scheduler.
    pub(super) fn keep(&self, name: &str) {
        use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadSelectedCpuSets};
        let Some(ids) = self.sets(name) else {
            return;
        };
        // SAFETY: our own thread and a list of the system's own set ids.
        let ok = unsafe { SetThreadSelectedCpuSets(GetCurrentThread(), ids.as_ptr(), ids.len() as u32) };
        if ok == 0 {
            tracing::warn!(name, error = %std::io::Error::last_os_error(), "the thread could not be kept on its tier's cores");
        } else {
            tracing::debug!(name, tier = ?tier_of(name), sets = ids.len(), "the thread is kept on its tier's cores");
        }
    }

    /// [`Tiered::keep`] for a background thread. Refused for a name of any
    /// other tier: a call site cannot put one on E by mistake.
    pub(super) fn keep_background(&self, name: &str) {
        if known(name) == Some(Tier::Background) {
            self.keep(name);
        } else {
            tracing::warn!(name, "not a background thread: left to the scheduler");
        }
    }
}

/// The launch line of a mode.
pub(super) fn line(tiered: &Tiered, all: &[Place]) -> String {
    let Tiered { mode, hybrid } = tiered;
    let best = best_class(all);
    let (p, e): (Vec<Place>, Vec<Place>) = all.iter().partition(|s| s.efficiency_class == best);
    // The cores the system itself would rather use (Turbo Boost Max 3.0).
    let most = p.iter().map(|s| s.scheduling_class).max().unwrap_or(0);
    let favoured: Vec<Place> = p.iter().filter(|s| s.scheduling_class == most).copied().collect();
    let favoured = if favoured.len() == p.len() { String::new() } else { format!(", favoured {}", runs(&favoured)) };
    format!(
        "hybrid processor (VICTORY_OWN_CPUS={}): P {} ({} logical, {} cores{favoured}), E {} ({} logical, {} cores); {}; \
         no process default: title, driver and real-time streaming threads are asked nothing",
        mode.name(),
        runs(&p),
        p.len(),
        hybrid.p_cores,
        runs(&e),
        e.len(),
        hybrid.e_cores,
        mode.says(),
    )
}

/// What `auto` says on a processor with two kinds of cores.
pub(super) fn hint(hybrid: &Hybrid) -> String {
    format!(
        "hybrid CPU detected ({} P-cores / {} E-cores); set VICTORY_OWN_CPUS=hybrid for tiered P/E placement",
        hybrid.p_cores, hybrid.e_cores
    )
}

#[cfg(test)]
mod tests {
    use super::super::{Own, Policy, own_of, settle};
    use super::*;

    /// `n` cores of `threads` logical processors each, from logical `from`.
    fn cores(from: u8, n: u8, threads: u8, class: u8, llc: u8) -> Vec<Place> {
        (0..n * threads)
            .map(|i| Place {
                id: 256 + u32::from(from + i),
                logical: from + i,
                llc,
                l3: 36 << 20,
                efficiency_class: class,
                core_index: from + i / threads * threads,
                scheduling_class: 0,
            })
            .collect()
    }

    fn i9_13900k() -> Vec<Place> {
        let mut all = [cores(0, 8, 2, 1, 0), cores(16, 16, 1, 0, 0)].concat();
        for p in &mut all {
            p.core_index = if p.logical < 16 { p.logical / 2 } else { p.logical - 8 };
            p.scheduling_class = match p.logical {
                8..=11 => 2,
                0..=15 => 1,
                _ => 0,
            };
        }
        all
    }

    /// P and E clusters listed in turn (no SMT): 2 P, 4 E, 2 P, 4 E, ...
    fn ultra_265k() -> Vec<Place> {
        let mut all = Vec::new();
        for (n, class) in [(2, 1), (4, 0), (2, 1), (4, 0), (2, 1), (4, 0), (2, 1)] {
            let from = all.len() as u8;
            all.extend(cores(from, n, 1, class, 0));
        }
        all
    }

    /// 6 P with SMT, 8 E, and 2 E of the low-power island, which is on a
    /// last-level cache of its own (`lp_lower`: and of a class of its own).
    fn meteor_lake(lp_lower: bool) -> Vec<Place> {
        let e = u8::from(lp_lower);
        [cores(0, 6, 2, e + 1, 0), cores(12, 8, 1, e, 0), cores(20, 2, 1, 0, 20)].concat()
    }

    fn ryzen(dies: u8) -> Vec<Place> {
        (0..dies).flat_map(|d| cores(16 * d, 8, 2, 0, 16 * d)).collect()
    }

    fn logical(all: &[Place], ids: &[u32]) -> Vec<u8> {
        ids.iter().map(|id| all.iter().find(|p| p.id == *id).unwrap().logical).collect()
    }

    const MODES: [Mode; 3] = [Mode::Hybrid, Mode::Ecores, Mode::Pcores];

    #[test]
    fn a_13900k_is_16_fast_and_16_slow_processors() {
        let all = i9_13900k();
        let h = hybrid_of(&all).expect("hybrid");
        assert_eq!(logical(&all, &h.p_ids), (0..16).collect::<Vec<_>>());
        assert_eq!(logical(&all, &h.e_ids), (16..32).collect::<Vec<_>>());
        assert_eq!((h.p_cores, h.e_cores), (8, 16));
        let said = line(&Tiered { mode: Mode::Hybrid, hybrid: h.clone() }, &all);
        assert!(said.contains("P 0-15 (16 logical, 8 cores, favoured 8-11), E 16-31 (16 logical, 16 cores)"), "{said}");
        assert_eq!(
            hint(&h),
            "hybrid CPU detected (8 P-cores / 16 E-cores); set VICTORY_OWN_CPUS=hybrid for tiered P/E placement"
        );
    }

    #[test]
    fn interleaved_processors_are_told_apart_by_class() {
        let all = ultra_265k();
        let h = hybrid_of(&all).expect("hybrid");
        assert_eq!(logical(&all, &h.p_ids), [0, 1, 6, 7, 12, 13, 18, 19]);
        assert_eq!(logical(&all, &h.e_ids), [2, 3, 4, 5, 8, 9, 10, 11, 14, 15, 16, 17]);
        assert_eq!((h.p_cores, h.e_cores), (8, 12));
        let said = line(&Tiered { mode: Mode::Hybrid, hybrid: h }, &all);
        assert!(said.contains("P 0-1, 6-7, 12-13, 18-19 (8 logical, 8 cores), E"), "{said}");
    }

    /// The low-power island's own cache is not a second die: the class is
    /// looked at first, and `auto` does not move us onto two slow cores.
    #[test]
    fn a_low_power_island_is_no_second_die() {
        for lp_lower in [false, true] {
            let all = meteor_lake(lp_lower);
            assert!(all.iter().any(|p| p.llc != all[0].llc), "two last-level caches");
            let h = hybrid_of(&all).expect("hybrid");
            assert_eq!((h.p_ids.len(), h.e_ids.len(), h.p_cores, h.e_cores), (12, 10, 6, 10));
            assert!(matches!(own_of(Some("auto"), &all), Own::Refused(_)));
            assert!(matches!(own_of(Some("hybrid"), &all), Own::Tiered(_)));
        }
        // Nor where there are too few fast processors for a mode (2 P).
        let small = [cores(0, 2, 2, 2, 0), cores(4, 8, 1, 1, 0), cores(12, 2, 1, 0, 12)].concat();
        assert_eq!(hybrid_of(&small), None);
        assert!(matches!(own_of(Some("auto"), &small), Own::Refused(_)));
    }

    #[test]
    fn processors_of_one_class_are_not_hybrid() {
        // 9950X3D: the split by last-level cache is as it was.
        let two = ryzen(2);
        assert_eq!(hybrid_of(&two), None);
        let Own::Split { ours, title } = own_of(Some("auto"), &two) else { panic!("split") };
        assert_eq!(runs(&ours), "16-31");
        assert_eq!(runs(&title), "0-15");
        // 9800X3D: nothing to split, as before.
        let one = ryzen(1);
        assert_eq!(hybrid_of(&one), None);
        assert_eq!(own_of(Some("auto"), &one), Own::Refused("one last-level cache: nothing to split"));
        // A mode asked for there is refused, not turned into something else.
        for cpu in [&two, &one] {
            for mode in MODES {
                assert!(matches!(own_of(Some(mode.name()), cpu), Own::Refused(_)), "{mode:?}");
            }
        }
        assert_eq!(hybrid_of(&[]), None);
    }

    #[test]
    fn too_few_of_either_kind_are_refused() {
        let small = [cores(0, 4, 1, 1, 0), cores(4, 2, 1, 0, 0)].concat();
        assert_eq!(hybrid_of(&small), None);
        assert!(matches!(own_of(Some("hybrid"), &small), Own::Refused(_)));
        // The least of each, and one under it.
        let least = [cores(0, 4, 2, 1, 0), cores(8, 4, 1, 0, 0)].concat();
        assert!(hybrid_of(&least).is_some());
        assert_eq!(hybrid_of(&least[1..]), None);
        assert_eq!(hybrid_of(&least[..11]), None);
    }

    // Every name a thread of `victory-gpu` or `victory-hle` is made with
    // (a worker's number: any), by tier.
    const CRITICAL: [&str; 9] = [
        "victory-submit",
        "victory-send",
        "victory-relay",
        "victory-heap-sync",
        "heap-sync",
        "victory-aside",
        "aside",
        "victory-ask-beside",
        "ask-beside",
    ];
    const FORK_JOIN: [&str; 10] = [
        "victory-wide",
        "victory-wide-3",
        "victory-land",
        "victory-land-1",
        "victory-under",
        "victory-under-5",
        "victory-records",
        "victory-records-2",
        "victory-views",
        "victory-views-3",
    ];
    const AHEAD: [&str; 3] = ["victory-list", "victory-list-0", "victory-list-31"];
    const BACKGROUND: [&str; 23] = [
        "victory-pipelines",
        "victory-pipelines-0",
        "victory-pipelines-108",
        "victory-pipeline-prefetch",
        "victory-known",
        "victory-library-save",
        "victory-library-trim",
        "dstorage",
        "dstorage 0",
        "dstorage 31",
        "uploads ahead",
        "uploads ahead 1",
        "texture ahead",
        "victory-bury",
        "bury",
        "victory-drops",
        "victory-ask-early",
        "ask-early",
        "victory-late-wait",
        "late-wait",
        "victory-auto-trim",
        "victory-memory-map",
        "title-prewarm",
    ];
    /// Placed nowhere in any mode.
    const LEFT_ALONE: [&str; 31] = [
        "mapping",
        "mapping 0",
        "mapping 7",
        "dstorage real-time",
        "dstorage real-time 0",
        "dstorage real-time 7",
        "victory XMA decoder",
        "victory timing probe",
        "victory-mouse",
        "victory-window",
        "victory-mute",
        "victory-card-awake",
        "victory-card-clock",
        "victory-caption",
        "victory-mod-menu",
        "victory-control",
        "victory-start",
        "victory-taskbar",
        "victory-image-watch",
        "victory-picked",
        "victory-sample",
        "victory-timeline",
        "window-audit",
        "card accounting",
        "slot check",
        "pop watch",
        "freeze counters",
        "freeze holder",
        // The title's and others'.
        "main",
        "Worker 1",
        "",
    ];

    #[test]
    fn every_thread_has_its_tier() {
        for (names, tier) in [
            (&CRITICAL[..], Tier::Critical),
            (&FORK_JOIN, Tier::ForkJoin),
            (&AHEAD, Tier::Ahead),
            (&BACKGROUND, Tier::Background),
        ] {
            for name in names {
                assert_eq!(known(name), Some(tier), "{name}");
                assert_eq!(tier_of(name), tier, "{name}");
            }
        }
        for name in LEFT_ALONE {
            assert_eq!(known(name), None, "{name}");
            assert!(!matches!(tier_of(name), Tier::Background | Tier::Ahead), "{name}: never E");
        }
    }

    /// Where each name goes, in each mode, by set ids.
    #[test]
    fn a_frames_threads_are_never_on_slow_cores() {
        let all = i9_13900k();
        let hybrid = hybrid_of(&all).unwrap();
        let (p, e) = (hybrid.p_ids.clone(), hybrid.e_ids.clone());
        for mode in MODES {
            let t = Tiered { mode, hybrid: hybrid.clone() };
            for name in CRITICAL {
                assert_eq!(t.sets(name), Some(&p[..]), "{mode:?} {name}");
                assert!(t.sets(name).unwrap().iter().all(|id| !e.contains(id)));
            }
            for name in BACKGROUND {
                assert_eq!(t.sets(name), Some(&e[..]), "{mode:?} {name}");
            }
            for name in LEFT_ALONE {
                assert_eq!(t.sets(name), None, "{mode:?} {name}");
            }
            for name in FORK_JOIN {
                assert_eq!(t.sets(name), (mode == Mode::Pcores).then_some(&p[..]), "{mode:?} {name}");
            }
            let ahead = match mode {
                Mode::Hybrid => None,
                Mode::Ecores => Some(&e[..]),
                Mode::Pcores => Some(&p[..]),
            };
            for name in AHEAD {
                assert_eq!(t.sets(name), ahead, "{mode:?} {name}");
            }
        }
    }

    #[test]
    fn the_modes_are_read_by_name() {
        for mode in MODES {
            assert_eq!(Mode::of(&format!(" {} ", mode.name().to_uppercase())), Some(mode));
            assert!(matches!(own_of(Some(mode.name()), &i9_13900k()), Own::Tiered(t) if t.mode == mode));
        }
        for other in ["auto", "0-15", "", "1", "e-cores"] {
            assert_eq!(Mode::of(other), None, "{other}");
        }
        // `auto` places nothing there (as before); a range is as it was.
        assert!(matches!(own_of(Some("auto"), &i9_13900k()), Own::Refused(_)));
        assert!(matches!(own_of(Some("16-31"), &i9_13900k()), Own::Split { .. }));
    }

    /// The process default is given for a split by die or range only.
    #[test]
    fn no_mode_gives_the_process_a_default() {
        fn given(asked: &str, all: &[Place]) -> (Policy, Vec<Vec<u32>>) {
            let mut calls = Vec::new();
            let policy = settle(Some(asked), all, |ids| {
                calls.push(ids.to_vec());
                true
            });
            (policy, calls)
        }
        for all in [i9_13900k(), ultra_265k(), meteor_lake(true)] {
            for mode in MODES {
                let (policy, calls) = given(mode.name(), &all);
                assert!(matches!(policy, Policy::Tiered(_)), "{mode:?}");
                assert!(calls.is_empty(), "{mode:?}: {calls:?}");
            }
            let (policy, calls) = given("auto", &all);
            assert!(matches!(policy, Policy::Nothing) && calls.is_empty());
        }
        // Refused modes neither.
        for mode in MODES {
            let (policy, calls) = given(mode.name(), &ryzen(2));
            assert!(matches!(policy, Policy::Nothing) && calls.is_empty());
        }
        // The dual-die split gives it, once, as before.
        let (policy, calls) = given("auto", &ryzen(2));
        let second: Vec<u32> = (272..288).collect();
        assert_eq!(calls, [second.clone()]);
        assert!(matches!(policy, Policy::Own(ids) if ids == second));
    }

    /// Every name given to `cores::` in either crate's sources is
    /// classified (an unknown one would be placed nowhere in these modes).
    #[test]
    fn every_caller_in_the_sources_is_classified() {
        fn walk(dir: &std::path::Path, found: &mut Vec<String>) {
            for entry in std::fs::read_dir(dir).unwrap().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    walk(&path, found);
                    continue;
                }
                if path.extension().is_none_or(|x| x != "rs") || path.ends_with("cores.rs") || path.ends_with("cores/hybrid.rs") {
                    continue;
                }
                let text = std::fs::read_to_string(&path).unwrap();
                for call in [
                    "keep_on_fast_cores(\"",
                    "keep_helper_on_fast_cores(\"",
                    "keep_many_on_fast_cores(\"",
                    "keep_list_worker(\"",
                    "keep_background_thread(\"",
                ] {
                    for (at, _) in text.match_indices(call) {
                        let name = text[at + call.len()..].split('"').next().unwrap();
                        if call.starts_with("keep_background") {
                            assert_eq!(known(name), Some(Tier::Background), "{}: {name}", path.display());
                        }
                        found.push(name.to_string());
                    }
                }
            }
        }
        let here = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let mut found = Vec::new();
        walk(&here.join("src"), &mut found);
        walk(&here.join("../victory-hle/src"), &mut found);
        found.sort();
        found.dedup();
        println!("callers: {found:?}");
        for name in ["victory-submit", "victory-send", "victory-relay", "victory-pipelines", "uploads ahead", "dstorage"] {
            assert!(found.iter().any(|f| f == name), "{name} asks");
        }
        for name in &found {
            assert!(known(name).is_some(), "{name} has no tier: see `known`");
        }
    }

    /// This machine (printed: `--nocapture`): each mode's line, and, where
    /// it is hybrid, what the system holds for a thread of each tier. Only
    /// the test's own threads are asked for.
    #[test]
    fn this_machines_tiers() {
        use windows_sys::Win32::System::Threading::{
            GetCurrentProcess, GetCurrentThread, GetProcessDefaultCpuSets, GetThreadSelectedCpuSets,
        };
        let all = super::super::places();
        let Some(hybrid) = hybrid_of(&all) else {
            println!("not hybrid: {} sets", all.len());
            return;
        };
        println!("{}", hint(&hybrid));
        // The sets the system holds for a thread that `asks`.
        fn selected(asks: impl FnOnce() + Send + 'static) -> Vec<u32> {
            std::thread::spawn(move || {
                asks();
                let (mut ids, mut n) = ([0u32; 256], 0u32);
                // SAFETY: this thread, and room for as many ids as said.
                let ok = unsafe { GetThreadSelectedCpuSets(GetCurrentThread(), ids.as_mut_ptr(), 256, &mut n) };
                assert_ne!(ok, 0);
                let mut ids = ids[..n as usize].to_vec();
                ids.sort_unstable();
                ids
            })
            .join()
            .unwrap()
        }
        for mode in MODES {
            let t = Tiered { mode, hybrid: hybrid.clone() };
            println!("{}", line(&t, &all));
            for name in ["victory-submit", "victory-send", "victory-relay", "dstorage 0", "victory-wide-1", "victory-list-0", "mapping 0"] {
                let mut want = t.sets(name).unwrap_or_default().to_vec();
                want.sort_unstable();
                let t = t.clone();
                assert_eq!(selected(move || t.keep(name)), want, "{mode:?} {name}");
            }
            // A call site that names another tier's thread moves nothing.
            let mistaken = selected(move || {
                t.keep_background("victory-submit");
                t.keep_background("dstorage real-time 0");
            });
            assert!(mistaken.is_empty(), "{mode:?}: {mistaken:?}");
        }
        let mut n = 0u32;
        // SAFETY: a size query of our own process.
        unsafe { GetProcessDefaultCpuSets(GetCurrentProcess(), std::ptr::null_mut(), 0, &mut n) };
        assert_eq!(n, 0, "the process has no default");
    }
}
