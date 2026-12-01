//! The release launchers' defaults (0.4.5-dev.2: `play-coolfox\Play-mangrove.cmd`,
//! its 16 GB and 8 GB variants and `Warm-mangrove.cmd`), read as cmd reads
//! them and checked against the switch registry: what each launch starts
//! with, what the `rt`, `fastcopy` and `copyall` arguments change, what stays unset, and
//! that copy-back by memory class is off under ray-traced lighting, in the
//! launchers and in the exe.

use std::collections::BTreeMap;

const LAUNCHERS: [&str; 4] = ["Play-mangrove.cmd", "Play-mangrove-16gb.cmd", "Play-mangrove-sweep.cmd", "Warm-mangrove.cmd"];
const HOTLINE_LAUNCHERS: [&str; 2] = ["Play-hotline.cmd", "Warm-hotline.cmd"];

/// The `rt` argument's condition (the launchers' 2nd argument).
const RT: &str = r#"if /i "%~2"=="rt""#;
/// The `fastcopy` argument's condition (any place): the opt-in fast pair.
const FASTCOPY: &str = r#"for %%a in (%*) do if /i "%%~a"=="fastcopy""#;
/// The `copyall` argument's condition (any place): accepted, sets nothing.
const COPYALL: &str = r#"for %%a in (%*) do if /i "%%~a"=="copyall""#;
/// The `fg` argument's condition (any place).
const FG: &str = r#"for %%a in (%*) do if /i "%%~a"=="fg""#;

/// A launcher's `set "VICTORY_X=V"` lines: those that always run (the last
/// one of a name wins, as in cmd), and those behind a condition; each with
/// its line number.
struct Launch {
    always: BTreeMap<String, (String, usize)>,
    when: Vec<(String, String, String, usize)>,
}

impl Launch {
    fn read(name: &str) -> Launch {
        Self::read_in("../../play-coolfox", name)
    }

    fn read_in(dir: &str, name: &str) -> Launch {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(dir).join(name);
        let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{name}: {e}"));
        let mut launch = Launch { always: BTreeMap::new(), when: Vec::new() };
        for (n, line) in text.lines().enumerate() {
            let line = line.trim();
            if line.starts_with("rem ") || line == "rem" {
                continue;
            }
            let Some(at) = line.find("set \"VICTORY_") else { continue };
            let rest = &line[at + "set \"".len()..];
            let Some(end) = rest.rfind('"') else { continue };
            let Some((key, value)) = rest[..end].split_once('=') else { continue };
            let cond = line[..at].trim();
            if cond.is_empty() {
                launch.always.insert(key.to_string(), (value.to_string(), n));
            } else {
                launch.when.push((cond.to_string(), key.to_string(), value.to_string(), n));
            }
        }
        launch
    }

    /// The value every launch starts with, if any.
    fn value(&self, key: &str) -> Option<&str> {
        self.always.get(key).map(|(v, _)| v.as_str())
    }

    /// The lines behind `cond` that set `key`.
    fn under(&self, cond: &str, key: &str) -> Vec<(&str, usize)> {
        self.when.iter().filter(|(c, k, _, _)| c == cond && k == key).map(|(_, _, v, n)| (v.as_str(), *n)).collect()
    }

    /// Every name set anywhere, always or behind a condition.
    fn names(&self) -> impl Iterator<Item = &str> {
        self.always.keys().map(String::as_str).chain(self.when.iter().map(|(_, k, _, _)| k.as_str()))
    }
}

/// What 0.4.5-dev.2 starts with: the safe pair, 32 lists in the air and
/// copy-back by memory class off (everything is copied back: correct faces;
/// the fast pair, 256 and 1, stretches faces and is opt-in with `fastcopy`);
/// the memory-class sub-switches as judged in the batch 11 run; the
/// baseline's launch set (own CPUs, table_same, written_at, wrote_parts,
/// fence_narrow, alias_protect_unlocked); show_new_only off.
const RELEASE: [(&str, &str); 13] = [
    ("VICTORY_LATE_WAIT_LISTS", "32"),
    ("VICTORY_UNIFIED_BACK", "0"),
    ("VICTORY_UNIFIED_KEEP_STORES", "0"),
    ("VICTORY_UNIFIED_NONCOHERENT", "0"),
    ("VICTORY_WC_PIECES", "2"),
    ("VICTORY_UNIFIED_ALIAS", "1"),
    ("VICTORY_OWN_CPUS", "auto"),
    ("VICTORY_TABLE_SAME", "1"),
    ("VICTORY_WRITTEN_AT", "1"),
    ("VICTORY_WROTE_PARTS", "1"),
    ("VICTORY_FENCE_NARROW", "1"),
    ("VICTORY_ALIAS_PROTECT_UNLOCKED", "1"),
    ("VICTORY_SHOW_NEW_ONLY", "0"),
];

/// Batch 10 and 11 switches (and the earlier batches' measured-neutral
/// ones) that stay on the old path: never set, or set to their first
/// choice.
const OLD_PATH: [&str; 18] = [
    "port_guard",
    "cheap_prep",
    "written_epochs",
    "bury_aside",
    "sweep_aside",
    "unified_noncoherent",
    "prep_split",
    "stretch_route",
    "submit_split",
    "pass_frame",
    "frame_throttle",
    "range_memo",
    "parallel_copy_back",
    "texback_whole",
    "texback_dedupe",
    "open_unlocked",
    "wc_no_back",
    "land_free",
];

/// Variables that would change what runs or what is logged although their
/// value is the old path's: given at all, the burying and sweep lines print
/// and their clocks are read (`host::burial::measuring`); the lists unlock
/// lets the menu step to 512; the test-run variables drive the title.
fn never_given(name: &str) -> bool {
    matches!(
        name,
        "VICTORY_BURY_ASIDE"
            | "VICTORY_SWEEP_ASIDE"
            | "VICTORY_LATE_WAIT_LISTS_UNLOCK"
            | "VICTORY_CUTSCENE_WATCH"
            | "VICTORY_CAMERA_KEEP"
            | "VICTORY_WINDOW"
            | "VICTORY_PREP_SPLIT"
            | "VICTORY_STRETCH_ROUTE"
    ) || name.starts_with("VICTORY_START_")
}

/// Each release launcher starts with the release set; every value of a live
/// switch is one of its choices; the switches that stay on the old path are
/// not given (or given their first choice), the lines that print when given
/// are not given at all, and no test-run variable is set; frame generation
/// only with `fg`; `fast` and `copyall` set nothing; the lists in the air
/// go to 256 only with `fastcopy` (never in the 16 GB launcher) and back to 32 with `rt`.
#[test]
fn the_release_launchers_start_with_the_release_defaults() {
    for name in LAUNCHERS {
        let l = Launch::read(name);
        for (key, want) in RELEASE {
            assert_eq!(l.value(key), Some(want), "{name}: {key}");
        }
        assert_eq!(crate::host::parse_late_most(l.value("VICTORY_LATE_WAIT_LISTS")), 32, "{name}: lists in the air as asked");
        // Beside the launcher (`%~dp0` ends in a backslash), as packed.
        assert_eq!(l.value("VICTORY_UNIFIED_READ_BLOCKS"), Some("%~dp0unified-read-blocks.txt"), "{name}: read blocks");
        // (The warm launcher logs everything at info.)
        assert!(l.value("VICTORY_LOG").is_some_and(|v| v.contains("victory_gpu::memclass=info") || v == "info"), "{name}: memclass lines");
        for (key, (value, _)) in &l.always {
            if let Some(live) = crate::perf::ALL.iter().find(|s| s.var == key.as_str()) {
                assert!(live.choices.contains(&value.as_str()), "{name}: {key}={value} is not one of {:?}", live.choices);
            }
        }
        for switch in OLD_PATH {
            let live = crate::perf::find(switch).unwrap_or_else(|| panic!("{switch} registered"));
            assert_eq!(live.choices[0], "0", "{switch}: the old path first");
            assert!(l.value(live.var).is_none_or(|v| v == "0"), "{name}: {switch} off");
            assert!(l.when.iter().all(|(_, k, _, _)| k != live.var), "{name}: no argument turns {switch} on");
        }
        for key in l.names() {
            assert!(!never_given(key), "{name}: {key} is given");
        }
        assert_eq!(l.value("VICTORY_FRAMEGEN"), None, "{name}: frame generation off by default");
        assert!(l.when.iter().all(|(c, k, v, _)| k != "VICTORY_FRAMEGEN" || c == FG && v == "1"), "{name}: frame generation only with fg");
        for key in ["VICTORY_WROTE_PARTS", "VICTORY_FENCE_NARROW"] {
            assert!(l.when.iter().all(|(_, k, _, _)| k != key), "{name}: {key} the same with every argument (fast sets nothing)");
        }
        // Lists in the air: 32; only `fastcopy` raises them (not in the 16 GB
        // launcher), only `rt` lowers them; `copyall` sets nothing.
        let raise = name != "Play-mangrove-16gb.cmd";
        assert!(
            l.when.iter().all(|(c, k, v, _)| k != "VICTORY_LATE_WAIT_LISTS" || (c == RT && v == "32") || (raise && c == FASTCOPY && v == "256")),
            "{name}: lists in the air change only with fastcopy (to 256) or rt (to 32)"
        );
        assert_eq!(l.under(FASTCOPY, "VICTORY_LATE_WAIT_LISTS").len(), usize::from(raise), "{name}: fastcopy lists");
        assert!(l.when.iter().all(|(c, _, _, _)| c != COPYALL), "{name}: copyall sets nothing");
    }
}

/// The public launchers (both `play-coolfox` and `play-hotline`): the local
/// control port does not listen (`VICTORY_CONTROL=0`), the frame menu is on
/// (`VICTORY_MENU_INPUT=1`, `VICTORY_MENU_FRAME=1`), and memory writes stay
/// available to the teleport and cash hook (`VICTORY_CONTROL_WRITE=1`). Each
/// value has its opposite as the case that must fail: a launcher that changes
/// one fails.
#[test]
fn the_public_launchers_pin_the_control_port_off_and_the_frame_menu_on() {
    const PINNED: [(&str, &str, &str); 4] =
        [("VICTORY_CONTROL", "0", "1"), ("VICTORY_MENU_INPUT", "1", "0"), ("VICTORY_MENU_FRAME", "1", "0"), ("VICTORY_CONTROL_WRITE", "1", "0")];
    let all = LAUNCHERS
        .into_iter()
        .map(|name| ("../../play-coolfox", name))
        .chain(HOTLINE_LAUNCHERS.into_iter().map(|name| ("../../play-hotline", name)));
    for (dir, name) in all {
        let l = Launch::read_in(dir, name);
        for (key, want, opposite) in PINNED {
            assert_eq!(l.value(key), Some(want), "{name}: {key}");
            assert_ne!(l.value(key), Some(opposite), "{name}: {key} must fail on the opposite");
            assert!(l.when.iter().all(|(_, k, _, _)| k != key), "{name}: no argument changes {key}");
        }
    }
}

/// Each release launcher takes its helper thread counts from the CPU (the
/// 16-core figures were fixed before: 8 wide helpers and 8 extra pipeline
/// workers on a 6-core CPU too), keeps 1,536 MB of the card for Series S's
/// targets (not the Series X figure), and the 16 GB one names who holds the
/// memory shared with the card (`VICTORY_OTHER_COUNT=1`).
#[test]
fn the_launchers_fit_the_cpu_and_the_console() {
    let values = |l: &Launch, cond: &str, key: &str| l.under(cond, key).into_iter().map(|(v, _)| v.to_owned()).collect::<Vec<_>>();
    for name in LAUNCHERS {
        let l = Launch::read(name);
        assert_eq!(l.value("VICTORY_WIDE_THREADS"), None, "{name}: wide helpers not fixed");
        assert_eq!(values(&l, "if not defined VICTORY_WIDE_THREADS", "VICTORY_WIDE_THREADS"), ["%WT%"], "{name}");
        assert_eq!(l.value("VICTORY_THIN_THREADS"), Some("%TT%"), "{name}");
        // 8 from 24 logical processors on, 4 from 12, else 0: each a menu choice.
        assert_eq!(l.value("VICTORY_PSO_EXTRA_WORKERS"), Some("8"), "{name}");
        assert_eq!(values(&l, "if %NUMBER_OF_PROCESSORS% lss 24", "VICTORY_PSO_EXTRA_WORKERS"), ["4"], "{name}");
        assert_eq!(values(&l, "if %NUMBER_OF_PROCESSORS% lss 12", "VICTORY_PSO_EXTRA_WORKERS"), ["0"], "{name}");
        for v in ["8", "4", "0"] {
            assert!(crate::perf::PSO_EXTRA_WORKERS.choices.contains(&v), "{v}");
        }
        assert_eq!(l.value("VICTORY_CARD_ROOM_FOR_TARGETS_MB"), None, "{name}: the exe's figure on Series X");
        assert_eq!(values(&l, r#"if "%CONSOLE%"=="series-s""#, "VICTORY_CARD_ROOM_FOR_TARGETS_MB"), ["1536"], "{name}");
        let other = (name == "Play-mangrove-16gb.cmd").then_some("1");
        assert_eq!(l.value("VICTORY_OTHER_COUNT"), other, "{name}: VICTORY_OTHER_COUNT");
    }
}

/// Copy-back by memory class is off by default and opt-in with `fastcopy`
/// (which also raises the lists in the air to 256, except in the 16 GB
/// launcher, which keeps 32); under ray-traced lighting each release
/// launcher's `rt` sets it to 0 and the lists to 32 after everything else, so
/// `rt` wins even with `fastcopy` (and turns the structure builder on); the
/// `rt` launcher passes `rt` as the 2nd argument; and the exe holds it at 0
/// whenever the builder is on, whatever the switch says.
#[test]
fn unified_back_is_off_by_default_and_under_ray_traced_lighting() {
    use crate::memclass as m;
    for name in LAUNCHERS {
        let l = Launch::read(name);
        let (back, set_at) = &l.always["VICTORY_UNIFIED_BACK"];
        let (lists, lists_at) = &l.always["VICTORY_LATE_WAIT_LISTS"];
        assert_eq!((back.as_str(), lists.as_str()), ("0", "32"), "{name}: the safe pair by default");
        // fastcopy: copy-back on, after the defaults.
        let on = l.under(FASTCOPY, "VICTORY_UNIFIED_BACK");
        assert!(on.len() == 1 && on[0].0 == "1" && on[0].1 > *set_at, "{name}: fastcopy -> unified_back 1 ({on:?})");
        let more = l.under(FASTCOPY, "VICTORY_LATE_WAIT_LISTS");
        if name == "Play-mangrove-16gb.cmd" {
            assert!(more.is_empty(), "{name}: fastcopy keeps 32 lists ({more:?})");
        } else {
            assert!(more.len() == 1 && more[0].0 == "256" && more[0].1 > *lists_at, "{name}: fastcopy -> 256 lists ({more:?})");
        }
        // rt: the safe pair, after fastcopy (the last line of a name wins).
        let off = l.under(RT, "VICTORY_UNIFIED_BACK");
        assert!(!off.is_empty() && off.iter().all(|&(v, n)| v == "0" && n > on[0].1), "{name}: rt -> unified_back 0 after fastcopy ({off:?})");
        let safe = l.under(RT, "VICTORY_LATE_WAIT_LISTS");
        let last_fast = more.iter().map(|&(_, n)| n).chain([on[0].1]).max().unwrap();
        assert!(!safe.is_empty() && safe.iter().all(|&(v, n)| v == "32" && n > last_fast), "{name}: rt -> 32 lists after fastcopy ({safe:?})");
        assert_eq!(l.under(RT, "VICTORY_BVH_BUILDER").first().map(|&(v, _)| v), Some("1"), "{name}: rt is the structure builder");
        assert_eq!(l.value("VICTORY_BVH_BUILDER"), None, "{name}: no builder without rt");
    }
    let rt = std::fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../play-coolfox/Play-mangrove-rt.cmd"))
        .expect("the rt launcher");
    assert!(rt.contains(r#"Play-mangrove.cmd" s rt)"#) && rt.contains(r#"Play-mangrove.cmd" %1 rt)"#), "rt is the 2nd argument");

    // The exe: the builder's variable as the launchers set it.
    assert!(m::ray_traced_lighting(Some(std::ffi::OsStr::new("1")), false));
    // Hardware ray tracing (`VICTORY_HW_RT=1`) holds it too, whatever the builder's says.
    assert!(m::ray_traced_lighting(None, true) && m::ray_traced_lighting(Some(std::ffi::OsStr::new("0")), true));
    for v in [None, Some(""), Some("0"), Some("2")] {
        assert!(!m::ray_traced_lighting(v.map(std::ffi::OsStr::new), false), "{v:?}");
    }
    for text in crate::perf::UNIFIED_BACK.choices {
        assert_eq!(m::mode_of(text, true), m::Mode::Off, "{text} held off");
    }
    assert_eq!(m::mode_of("1", false), m::Mode::Set);
    assert_eq!(m::mode_of("ro", false), m::Mode::ReadOnly);
    // Through the live switch, as the menu and the port set it.
    let launched = crate::perf::UNIFIED_BACK.text();
    crate::perf::UNIFIED_BACK.set("1").unwrap();
    m::HELD_OFF_HERE.set(Some(true));
    assert_eq!(m::mode(), m::Mode::Off, "1 with ray-traced lighting: 0");
    m::HELD_OFF_HERE.set(Some(false));
    assert_eq!(m::mode(), m::Mode::Set, "1 without it: the set");
    m::HELD_OFF_HERE.set(None);
    crate::perf::UNIFIED_BACK.set(launched.split(' ').next().unwrap_or("0")).unwrap();
}
