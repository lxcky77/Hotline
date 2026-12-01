//! Hardware presets and the settings file the launchers read. Pure.
//!
//! Files in play-coolfox\ (Mangrove) or play-hotline\ (Hotline; the window
//! uses whichever family it finds, see `flavor.rs`):
//! - `presets\<id>.txt`: one `NAME=VALUE` a line; lines starting with `#` are
//!   comments. The first comment line that is not a directive is the title
//!   shown in the window. Directives: `# status: tested|untested` (no line =
//!   untested), `# launcher: <Play launcher>.cmd` (the .cmd PLAY runs; none =
//!   Play-mangrove.cmd), `# console: s|x` (the next setting line applies only
//!   in that console mode).
//! - `my-settings.txt`: the same format (its launcher line is not used),
//!   applied last so it wins.
//!
//! Order, a later line of the same name winning: the preset(s), the thread
//! counts from this CPU, my-settings.txt. The window writes the result to
//! `bvh-runs\launcher-applied-settings.txt` and passes its path in
//! `MANGROVE_SETTINGS_FILE`; each launcher applies the file's lines after its
//! own defaults. Both sides keep only lines that pass [`check`]; the .cmd does
//! it with the findstr patterns of [`findstr_patterns`] (the drift tests
//! compare the two).

use crate::choices::{Console, Memory};
use std::collections::BTreeMap;

pub const PRESETS_DIR: &str = "presets";
pub const MY_SETTINGS: &str = "my-settings.txt";
pub const APPLIED_FILE: &str = "launcher-applied-settings.txt";
/// The variable the launcher passes (not `VICTORY_*`: the .cmd wipes those).
pub const ENV_FILE: &str = "MANGROVE_SETTINGS_FILE";
pub const DEFAULT_ID: &str = "16gb-card";
pub const CARD8_ID: &str = "8gb-card";
pub const RAM16_ID: &str = "16gb-ram";
/// Hotline's NVIDIA tiers (play-hotline\presets\): picked for an NVIDIA card by
/// its own memory; the flagship preset sits on top of the 24 GB one.
pub const FLAGSHIP_ID: &str = "rtx4090-13900k";
pub const NV24_ID: &str = "nvidia-24gb";
pub const NV16_ID: &str = "nvidia-16gb";
pub const NV12_ID: &str = "nvidia-12gb";
pub const NV8_ID: &str = "nvidia-8gb";
/// Every preset id the pick can name, in the order the window lists them
/// (the Mangrove three first, then Hotline's NVIDIA tiers from the top).
pub const KNOWN_IDS: [&str; 8] = [DEFAULT_ID, CARD8_ID, FLAGSHIP_ID, NV24_ID, NV16_ID, NV12_ID, NV8_ID, RAM16_ID];
/// The PCI vendor id of NVIDIA.
pub const VENDOR_NVIDIA: u32 = 0x10DE;
/// A card with this much memory of its own or more (MB, as DXGI reports it:
/// an RTX 4090 shows 24,564, an RTX 3090 24,576) is the 24 GB class.
pub const NVIDIA_24GB_MIN_MB: u64 = 20_000;
/// The flagship preset's CPU: performance and efficiency cores of an i9-13900K
/// (8 + 16); other hybrid CPUs with at least this many of each qualify too.
pub const FLAGSHIP_MIN_P: u32 = 8;
pub const FLAGSHIP_MIN_E: u32 = 16;
/// A card with this much memory or less (rounded to whole GB) is 8 GB-class.
pub const CARD8_MAX_GB: u64 = 8;
/// A PC with this much installed RAM or less (whole GB) gets the 16 GB RAM preset.
pub const RAM16_MAX_GB: u64 = 16;
/// Preset files listed in the window; more are counted, not listed.
pub const MAX_SHOWN: usize = 5;

/// What a name may hold after `VICTORY_` (at least one).
pub const NAME_CHARS: &str = "ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789_";
/// What a value may hold (it may be empty: the name is then unset). The
/// first character may not be `=`: cmd's `delims==` would drop it.
pub const VALUE_CHARS: &str = "-ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789_.,:+=";

pub const WIDE_THREADS: &str = "VICTORY_WIDE_THREADS";
pub const PSO_EXTRA_WORKERS: &str = "VICTORY_PSO_EXTRA_WORKERS";
pub const THIN_THREADS: &str = "VICTORY_THIN_THREADS";
/// The logical processor count the launchers' thread counts were judged on
/// (what the default preset's "tested" covers); from it on, each count is at
/// its top, 8. Below it the counts are untested.
pub const TESTED_THREADS: u32 = 32;

/// Why a line was skipped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    NoEquals,
    NotVictory,
    NameChar,
    LeadingEquals,
    ValueChar,
    Launcher,
    Console,
}

impl Refusal {
    /// Short, to fit one line of the window's settings list.
    pub fn text(self) -> &'static str {
        match self {
            Refusal::NoEquals => "not NAME=VALUE",
            Refusal::NotVictory => "name must start with VICTORY_",
            Refusal::NameChar => "name: only A-Z 0-9 _",
            Refusal::LeadingEquals => "value starts with =",
            Refusal::ValueChar => "value: only a-z A-Z 0-9 _ . , : = + -",
            Refusal::Launcher => "not a Play launcher",
            Refusal::Console => "console must be s or x",
        }
    }
}

/// The skipped lines as comment lines (where and why; never the line's own
/// text), for the end of the window's list and of the settings file.
pub fn skip_comments(skips: &[Skip]) -> Vec<String> {
    skips.iter().flat_map(|s| [format!("# skipped: {} line {}", s.file, s.line), format!("#   {}", s.why.text())]).collect()
}

/// The one line rule, the same as the .cmd's: `VICTORY_[A-Z0-9_]+=` and a
/// value of [`VALUE_CHARS`] that does not start with `=`. No trimming here.
pub fn check(line: &str) -> Result<(&str, &str), Refusal> {
    let (name, value) = line.split_once('=').ok_or(Refusal::NoEquals)?;
    let rest = name.strip_prefix("VICTORY_").ok_or(Refusal::NotVictory)?;
    if rest.is_empty() || !rest.chars().all(|c| NAME_CHARS.contains(c)) {
        return Err(Refusal::NameChar);
    }
    if value.starts_with('=') {
        return Err(Refusal::LeadingEquals);
    }
    if !value.chars().all(|c| VALUE_CHARS.contains(c)) {
        return Err(Refusal::ValueChar);
    }
    Ok((name, value))
}

/// The findstr `/r /x` patterns the .cmd uses for [`check`]: a value that
/// starts with a non-`=` character, or an empty value. Character lists, not
/// ranges: findstr's `[A-Z]` also matches lower-case letters.
pub fn findstr_patterns() -> [String; 2] {
    let first: String = VALUE_CHARS.chars().filter(|&c| c != '=').collect();
    [
        format!("VICTORY_[{NAME_CHARS}][{NAME_CHARS}]*=[{first}][{VALUE_CHARS}]*"),
        format!("VICTORY_[{NAME_CHARS}][{NAME_CHARS}]*="),
    ]
}

/// File bytes as text: UTF-8 (with or without its mark) or UTF-16 LE with its
/// mark (Notepad's "Unicode").
pub fn decode(bytes: &[u8]) -> String {
    if let Some(b) = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        return String::from_utf8_lossy(b).into_owned();
    }
    if let Some(b) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        let u: Vec<u16> = b.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        return String::from_utf16_lossy(&u);
    }
    String::from_utf8_lossy(bytes).into_owned()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Setting {
    pub name: String,
    pub value: String,
    /// Only in this console mode (a `# console:` line just before it).
    pub console: Option<Console>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Skip {
    /// As shown: `my-settings.txt` or `presets\8gb-card.txt`.
    pub file: String,
    pub line: usize,
    pub why: Refusal,
}

/// One preset file or my-settings.txt, read.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SettingsFile {
    pub id: String,
    pub title: String,
    pub tested: bool,
    pub launcher: Option<Memory>,
    pub settings: Vec<Setting>,
    pub skipped: Vec<Skip>,
}

impl SettingsFile {
    /// The title with "(untested)" unless the file says it is tested.
    pub fn label(&self) -> String {
        if self.tested { self.title.clone() } else { format!("{} (untested)", self.title) }
    }
}

fn directive(comment: &str) -> Option<(&'static str, &str)> {
    let (k, v) = comment.split_once(':')?;
    let key = match k.trim().to_ascii_lowercase().as_str() {
        "status" => "status",
        "launcher" => "launcher",
        "console" => "console",
        _ => return None,
    };
    Some((key, v.trim()))
}

/// Read one file. `file` names it in skip notes. Spaces at the start and end
/// of a line are ignored; everything else follows [`check`].
pub fn parse(file: &str, id: &str, text: &str) -> SettingsFile {
    let mut f = SettingsFile { id: id.to_string(), ..Default::default() };
    let mut console = None;
    for (i, raw) in text.lines().enumerate() {
        let line = raw.trim();
        let skip = |why| Skip { file: file.to_string(), line: i + 1, why };
        if line.is_empty() {
            continue;
        }
        if let Some(c) = line.strip_prefix('#') {
            let c = c.trim();
            match directive(c) {
                Some(("status", v)) => f.tested = v.eq_ignore_ascii_case("tested"),
                Some(("launcher", v)) => match Memory::ALL.into_iter().find(|m| m.cmd_file().eq_ignore_ascii_case(v)) {
                    Some(m) => f.launcher = Some(m),
                    None => f.skipped.push(skip(Refusal::Launcher)),
                },
                Some((_, v)) => match v.to_ascii_lowercase().as_str() {
                    "s" => console = Some(Console::S),
                    "x" => console = Some(Console::X),
                    _ => f.skipped.push(skip(Refusal::Console)),
                },
                None => {
                    if f.title.is_empty() && !c.is_empty() {
                        f.title = c.to_string();
                    }
                }
            }
            continue;
        }
        let only = console.take();
        match check(line) {
            Ok((name, value)) => {
                f.settings.push(Setting { name: name.to_string(), value: value.to_string(), console: only })
            }
            Err(why) => f.skipped.push(skip(why)),
        }
    }
    if f.title.is_empty() {
        f.title = id.to_string();
    }
    f
}

/// The order of the preset list: the known ids first ([`KNOWN_IDS`]: default,
/// card, then Hotline's NVIDIA tiers, RAM), then the others by name.
pub fn order(ids: &mut [String]) {
    let rank = |id: &str| KNOWN_IDS.iter().position(|k| *k == id).unwrap_or(KNOWN_IDS.len());
    ids.sort_by(|a, b| rank(a).cmp(&rank(b)).then_with(|| a.cmp(b)));
}

/// [`order`], but the presets Automatic picks for this PC come first (the
/// window lists only [`MAX_SHOWN`] of them: this PC's own must be among them).
pub fn order_for(ids: &mut [String], picked: &[&str]) {
    order(ids);
    ids.sort_by_key(|id| !picked.contains(&id.as_str()));
}

/// What this PC has (0 / empty = not found).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Hw {
    pub card: String,
    pub maker: String,
    pub card_mb: u64,
    pub ram_mb: u64,
    pub cores: u32,
    pub threads: u32,
    pub build: u32,
    /// Performance cores of a hybrid CPU (Intel 12th gen on: the cores of the
    /// highest efficiency class Windows reports); 0 when every core is alike
    /// or the topology is not known.
    pub p_cores: u32,
    /// Efficiency cores of a hybrid CPU (every lower class); 0 as above.
    pub e_cores: u32,
}

/// MB to whole GB, rounded.
pub fn gb(mb: u64) -> u64 {
    (mb + 512) / 1024
}

/// The card maker from the PCI vendor id.
pub fn maker(vendor: u32) -> String {
    match vendor {
        0 => String::new(),
        VENDOR_NVIDIA => "NVIDIA".into(),
        0x1002 | 0x1022 => "AMD".into(),
        0x8086 => "Intel".into(),
        v => format!("vendor {v:04X}"),
    }
}

/// (performance, efficiency) cores from each physical core's Windows
/// efficiency class (`PROCESSOR_RELATIONSHIP.EfficiencyClass`): the highest
/// class is the performance cores, every lower one efficiency cores. All
/// classes alike (or no cores) is not hybrid: (0, 0).
pub fn hybrid_split(classes: &[u8]) -> (u32, u32) {
    let Some(&top) = classes.iter().max() else { return (0, 0) };
    let low = classes.iter().filter(|&&c| c < top).count() as u32;
    if low == 0 { (0, 0) } else { (classes.len() as u32 - low, low) }
}

impl Hw {
    /// The card is NVIDIA's.
    pub fn is_nvidia(&self) -> bool {
        self.maker == "NVIDIA"
    }

    /// NVIDIA with 24 GB or more of its own memory (RTX 3090 / 4090 / 5090 class).
    pub fn nvidia_24gb(&self) -> bool {
        self.is_nvidia() && self.card_mb >= NVIDIA_24GB_MIN_MB
    }

    /// An Ada-generation 24 GB+ card: an RTX 4090 (or 4090 D) or one of the
    /// Ada workstation cards.
    pub fn ada_24gb(&self) -> bool {
        let n = self.card.to_ascii_lowercase();
        self.nvidia_24gb() && (n.contains("4090") || n.contains(" ada"))
    }

    /// The CPU has performance and efficiency cores.
    pub fn hybrid(&self) -> bool {
        self.p_cores > 0 && self.e_cores > 0
    }

    /// An Ada 24 GB+ card with a hybrid CPU of at least [`FLAGSHIP_MIN_P`]
    /// performance and [`FLAGSHIP_MIN_E`] efficiency cores (an i9-13900K is
    /// 8 + 16): Hotline's Phase 1 tier.
    pub fn flagship(&self) -> bool {
        self.ada_24gb() && self.p_cores >= FLAGSHIP_MIN_P && self.e_cores >= FLAGSHIP_MIN_E
    }

    /// "This PC: <card>, <N> GB card, <N> GB RAM, <cores> cores, Windows build <n>"
    /// (a hybrid CPU adds its split: "24 cores (8P+16E)").
    pub fn line(&self) -> String {
        let card = if self.card.is_empty() { "graphics card not found".to_string() } else { self.card.clone() };
        let vram =
            if self.card_mb == 0 { "card memory unknown".to_string() } else { format!("{} GB card", gb(self.card_mb)) };
        let ram = if self.ram_mb == 0 { "RAM unknown".to_string() } else { format!("{} GB RAM", gb(self.ram_mb)) };
        let cores = match (self.cores, self.hybrid()) {
            (0, _) => "cores unknown".to_string(),
            (n, true) => format!("{n} cores ({}P+{}E)", self.p_cores, self.e_cores),
            (n, false) => format!("{n} cores"),
        };
        let build =
            if self.build == 0 { "Windows build unknown".to_string() } else { format!("Windows build {}", self.build) };
        format!("This PC: {card}, {vram}, {ram}, {cores}, {build}")
    }
}

/// `--snapshot-hw <card GB>,<RAM GB>,<cores>,<threads>[,<P cores>,<E cores>[,<maker>]]`:
/// made-up hardware (maker `nvidia`, `amd` or `intel`; none = unknown; the
/// card's name is then "Snapshot RTX 4090 (24 GB)" for NVIDIA 24 GB+, else
/// "Snapshot card (N GB)"). The Windows build is left 0 for the caller.
pub fn parse_snapshot_hw(spec: &str) -> Option<Hw> {
    let parts: Vec<&str> = spec.split(',').map(str::trim).collect();
    if !(4..=7).contains(&parts.len()) {
        return None;
    }
    let n = |i: usize| -> Option<u64> { parts.get(i).map(|s| s.parse().ok()).unwrap_or(Some(0)) };
    let (card, ram, cores, threads, p, e) = (n(0)?, n(1)?, n(2)?, n(3)?, n(4)?, n(5)?);
    let maker = match parts.get(6).map(|s| s.to_ascii_lowercase()).as_deref() {
        None | Some("") => String::new(),
        Some("nvidia") => "NVIDIA".into(),
        Some("amd") => "AMD".into(),
        Some("intel") => "Intel".into(),
        Some(_) => return None,
    };
    let name = if maker == "NVIDIA" && card * 1024 >= NVIDIA_24GB_MIN_MB {
        format!("Snapshot RTX 4090 ({card} GB)")
    } else {
        format!("Snapshot card ({card} GB)")
    };
    Some(Hw {
        card: name,
        maker,
        card_mb: card * 1024,
        ram_mb: ram * 1024,
        cores: cores as u32,
        threads: threads as u32,
        build: 0,
        p_cores: p as u32,
        e_cores: e as u32,
    })
}

/// The preset(s) for this PC and why.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pick {
    pub ids: Vec<&'static str>,
    pub why: String,
}

/// An NVIDIA card's Hotline tier by its own memory: flagship (on top of the
/// 24 GB preset) for an RTX 4090 with a hybrid 8P+16E CPU, 24 GB+ (20,000 MB
/// or more), 16 GB class (14 GB or more), 12 GB class (10 GB or more),
/// else 8 GB.
fn nvidia_tier(hw: &Hw) -> (Vec<&'static str>, String) {
    let card = gb(hw.card_mb);
    if hw.flagship() {
        let why = format!("NVIDIA flagship: card {card} GB (Ada), CPU {}P+{}E", hw.p_cores, hw.e_cores);
        return (vec![NV24_ID, FLAGSHIP_ID], why);
    }
    if hw.nvidia_24gb() {
        let cpu = if hw.ada_24gb() && hw.hybrid() {
            format!("hybrid CPU {}P+{}E is below the flagship's {FLAGSHIP_MIN_P}P+{FLAGSHIP_MIN_E}E", hw.p_cores, hw.e_cores)
        } else if hw.ada_24gb() {
            "CPU topology not hybrid or not found".to_string()
        } else {
            "not an Ada card".to_string()
        };
        return (vec![NV24_ID], format!("NVIDIA card {card} GB (24 GB or more; {cpu})"));
    }
    match card {
        14.. => (vec![NV16_ID], format!("NVIDIA card {card} GB (16 GB class)")),
        10..=13 => (vec![NV12_ID], format!("NVIDIA card {card} GB (12 GB class)")),
        _ => (vec![NV8_ID], format!("NVIDIA card {card} GB (8 GB class)")),
    }
}

/// NVIDIA card (memory known) -> Hotline's tier ([`nvidia_tier`]); else 8 GB-class
/// card -> 8gb-card; RAM <= 16 GB -> 16gb-ram added (after the card's, so it
/// wins); both -> both, card first; else the default. Unknown sizes count as
/// large.
pub fn pick(hw: &Hw) -> Pick {
    let (card, ram) = (gb(hw.card_mb), gb(hw.ram_mb));
    let card8 = hw.card_mb > 0 && card <= CARD8_MAX_GB;
    let ram16 = hw.ram_mb > 0 && ram <= RAM16_MAX_GB;
    let card_why = match (hw.card_mb, card8) {
        (0, _) => "card memory unknown".to_string(),
        (_, true) => format!("card {card} GB ({CARD8_MAX_GB} GB or less)"),
        _ => format!("card {card} GB (more than {CARD8_MAX_GB})"),
    };
    let ram_why = match (hw.ram_mb, ram16) {
        (0, _) => "RAM unknown".to_string(),
        (_, true) => format!("RAM {ram} GB ({RAM16_MAX_GB} GB or less)"),
        _ => format!("RAM {ram} GB (more than {RAM16_MAX_GB})"),
    };
    let (mut ids, card_why) = if hw.is_nvidia() && hw.card_mb > 0 {
        nvidia_tier(hw)
    } else {
        (vec![if card8 { CARD8_ID } else { DEFAULT_ID }], card_why)
    };
    if ram16 {
        // The default sets nothing: with it, only RAM's preset applies.
        if ids == [DEFAULT_ID] {
            ids.clear();
        }
        ids.push(RAM16_ID);
    }
    let mut why = format!("{card_why}, {ram_why}");
    if ids.len() > 1 {
        why.push_str("; card first, then RAM");
    }
    Pick { ids, why }
}

/// Thread counts from the logical processor count (0 = unknown: none, the
/// .cmd's own stay), by the launchers' own rule, so the window lists what a
/// launcher started by hand computes too (tests run the launchers' lines in
/// cmd.exe and compare): wide threads/4 within 2..8 (also the exe's own rule
/// when unset, shadow.rs `parse_wide_threads`); extra pipeline workers 8 from
/// 24 threads on, 4 from 12, else 0 (each one of the F8 menu's choices);
/// thin threads/2 within 2..8. [`TESTED_THREADS`] or more give (8, 8, 8).
pub fn thread_settings(threads: u32) -> Vec<(&'static str, u32)> {
    if threads == 0 {
        return Vec::new();
    }
    let extra = match threads {
        24.. => 8,
        12..=23 => 4,
        _ => 0,
    };
    vec![
        (WIDE_THREADS, (threads / 4).clamp(2, 8)),
        (PSO_EXTRA_WORKERS, extra),
        (THIN_THREADS, (threads / 2).clamp(2, 8)),
    ]
}

/// The window's thread line: the counts, and whether they were tested.
pub fn threads_line(threads: u32) -> String {
    let t = thread_settings(threads);
    let &[(_, w), (_, p), (_, n)] = &t[..] else {
        return "Threads: logical processor count not found; the launchers' own counts stay.".into();
    };
    let tail = if threads >= TESTED_THREADS {
        format!("the launchers' own rule, tested on {TESTED_THREADS} threads")
    } else {
        format!("the launchers' own rule; untested below {TESTED_THREADS} threads")
    };
    format!("Threads from this CPU ({threads}): wide {w}, extra pipeline workers {p}, thin {n} ({tail})")
}

/// The settings list's comment line over the thread counts.
pub fn threads_label(threads: u32) -> String {
    if threads >= TESTED_THREADS {
        format!("this CPU: {threads} threads")
    } else {
        format!("this CPU: {threads} threads (untested below {TESTED_THREADS})")
    }
}

/// One source of lines, in merge order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Source {
    /// The group's comment line.
    pub label: String,
    pub settings: Vec<Setting>,
}

/// One source's lines after the merge.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Group {
    pub label: String,
    /// The lines this source decides (a name set again later moves on).
    pub lines: Vec<(String, String)>,
    /// Lines of this source a later line of the same name replaced.
    pub replaced: usize,
    /// Lines for the other console mode, left out.
    pub left_out: usize,
}

impl Group {
    /// `# <label>`, then one indented comment line per note.
    fn comments(&self) -> Vec<String> {
        let plural = |n: usize| if n == 1 { "line" } else { "lines" };
        let mut out = Vec::new();
        if self.lines.is_empty() && self.replaced == 0 && self.left_out == 0 {
            out.push(format!("# {}: nothing to set", self.label));
            return out;
        }
        out.push(format!("# {}", self.label));
        if self.replaced > 0 {
            out.push(format!("#   {} {} set again below", self.replaced, plural(self.replaced)));
        }
        if self.left_out > 0 {
            out.push(format!("#   {} {} left out: other console mode", self.left_out, plural(self.left_out)));
        }
        out
    }
}

/// "Experimental: skip large copy-back": exactly these four settings when it
/// is on, nothing when it is off.
pub const EXP_COPY_BACK: [(&str, &str); 4] = [
    ("VICTORY_LATE_WAIT_LISTS", "256"),
    ("VICTORY_WC_NO_BACK", "2"),
    ("VICTORY_WC_NO_BACK_MIN_KB", "256"),
    ("VICTORY_UNIFIED_BACK", "0"),
];
pub const EXP_LABEL: &str = "Experimental: skip large copy-back";
pub const EXP_REFUSED_RAM: &str = "Off: this option needs more than 16 GB of RAM; with 16 GB or less it can run the PC out of memory.";
pub const EXP_REFUSED_RT: &str = "Off: ray-traced lighting needs the safe copy-back, so nothing is skipped.";
pub const EXP_REFUSED_FASTCOPY: &str = "Off: Fast copy is on and already changes the copy-back; use one of the two.";
/// Shown while the option is in effect.
pub const EXP_HINT: &str = "Skip large copy-back is on: faster on the test PC, but textures can flicker and brightness can be wrong. Not the console's behaviour. If the picture breaks, turn it off; to report a problem, send the log.";

/// Whether the "Experimental: skip large copy-back" option is refused for
/// this RAM class: the 16 GB RAM launcher is the one chosen (by preset), or
/// the PC itself has [`RAM16_MAX_GB`] GB of RAM or less (so 8 GB too). An
/// unknown RAM size (0) does not refuse by itself.
pub fn low_ram(hw: &Hw, memory: Memory) -> bool {
    memory == Memory::Ram16 || (hw.ram_mb > 0 && gb(hw.ram_mb) <= RAM16_MAX_GB)
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Merged {
    pub groups: Vec<Group>,
}

#[cfg(test)]
mod exp_copy_back_tests {
    use super::*;

    fn src(settings: &[(&str, &str)]) -> Vec<Source> {
        vec![Source {
            label: "preset: x".into(),
            settings: settings
                .iter()
                .map(|(n, v)| Setting { name: n.to_string(), value: v.to_string(), console: None })
                .collect(),
        }]
    }

    fn lines(m: &Merged) -> Vec<(String, String)> {
        m.lines().into_iter().map(|(n, v)| (n.to_string(), v.to_string())).collect()
    }

    fn is_exp(n: &str) -> bool {
        EXP_COPY_BACK.iter().any(|(k, _)| *k == n)
    }

    #[test]
    fn off_changes_nothing_for_every_preset_file_and_choice() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../play-coolfox/presets");
        let mut files = 0;
        for e in std::fs::read_dir(dir).unwrap() {
            let path = e.unwrap().path();
            let text = decode(&std::fs::read(&path).unwrap());
            let id = path.file_stem().unwrap().to_string_lossy().to_string();
            let f = parse(&path.file_name().unwrap().to_string_lossy(), &id, &text);
            files += 1;
            for console in [Console::S, Console::X] {
                let base = merge(&[Source { label: id.clone(), settings: f.settings.clone() }], console);
                for (rt, fast) in [(false, false), (true, false), (false, true), (true, true)] {
                    let mut m = base.clone();
                    assert_eq!(m.skip_copy_back(false, rt, fast, false), None);
                    assert_eq!(m, base, "{id} {console:?} off must not touch the merge");
                    let mut m = base.clone();
                    let refused = m.skip_copy_back(true, rt, fast, false);
                    if rt || fast {
                        assert!(refused.is_some());
                        assert_eq!(m, base, "refused leaves the merge alone");
                    } else {
                        assert_eq!(refused, None);
                        for (n, v) in EXP_COPY_BACK {
                            assert_eq!(m.lines().iter().filter(|(k, _)| *k == n).count(), 1, "{n} once");
                            assert!(m.lines().contains(&(n, v)), "{n}={v}");
                        }
                        let rest: Vec<_> = lines(&m).into_iter().filter(|(n, _)| !is_exp(n)).collect();
                        let want: Vec<_> = lines(&base).into_iter().filter(|(n, _)| !is_exp(n)).collect();
                        assert_eq!(rest, want);
                    }
                }
            }
        }
        assert!(files >= 3, "the shipped presets were read");
    }

    #[test]
    fn low_ram_refuses_and_a_big_pc_does_not() {
        let hw = |ram_gb: u64| Hw { ram_mb: ram_gb * 1024 - 300, ..Default::default() };
        // Control: 32 GB and 24 GB RAM on the normal launcher are not refused; unknown RAM is not either.
        assert!(!low_ram(&hw(32), Memory::Normal));
        assert!(!low_ram(&hw(24), Memory::Card8));
        assert!(!low_ram(&Hw::default(), Memory::Normal));
        // Must fail without the rule: 16 GB and 8 GB RAM, and the 16 GB launcher on any PC.
        assert!(low_ram(&hw(16), Memory::Normal));
        assert!(low_ram(&hw(8), Memory::Normal));
        assert!(low_ram(&hw(32), Memory::Ram16));
        for (big, memory) in [(true, Memory::Normal), (false, Memory::Normal), (true, Memory::Ram16)] {
            let mut m = merge(&src(&[("VICTORY_OTHER_COUNT", "1")]), Console::S);
            let base = m.clone();
            let refused = m.skip_copy_back(true, false, false, !big || memory == Memory::Ram16);
            if !big || memory == Memory::Ram16 {
                assert_eq!(refused, Some(EXP_REFUSED_RAM));
                assert_eq!(m, base, "refused: nothing set");
                assert!(m.lines().iter().all(|(n, _)| !is_exp(n)));
            }
        }
        // Control: the same call on a big PC sets the four lines.
        let mut m = merge(&src(&[]), Console::S);
        assert_eq!(m.skip_copy_back(true, false, false, low_ram(&hw(32), Memory::Normal)), None);
        assert!(EXP_COPY_BACK.iter().all(|(n, v)| m.lines().contains(&(*n, *v))));
        // Off stays off, whatever the RAM.
        let mut m = merge(&src(&[]), Console::S);
        let base = m.clone();
        assert_eq!(m.skip_copy_back(false, false, false, true), None);
        assert_eq!(m, base);
        assert!(EXP_REFUSED_RAM.len() < 120 && !EXP_REFUSED_RAM.contains(char::from(10)), "one plain line");
    }

    #[test]
    fn on_sets_exactly_four_lines() {
        let mut m = merge(&src(&[("VICTORY_OTHER_COUNT", "1")]), Console::S);
        assert_eq!(m.skip_copy_back(true, false, false, false), None);
        assert_eq!(
            m.lines(),
            [
                ("VICTORY_OTHER_COUNT", "1"),
                ("VICTORY_LATE_WAIT_LISTS", "256"),
                ("VICTORY_WC_NO_BACK", "2"),
                ("VICTORY_WC_NO_BACK_MIN_KB", "256"),
                ("VICTORY_UNIFIED_BACK", "0"),
            ]
        );
    }

    #[test]
    fn on_wins_over_a_preset_line_of_the_same_name_once() {
        let mut m = merge(&src(&[("VICTORY_WC_NO_BACK", "1"), ("VICTORY_LATE_WAIT_LISTS", "32")]), Console::X);
        assert_eq!(m.skip_copy_back(true, false, false, false), None);
        assert_eq!(m.lines().iter().filter(|(n, _)| *n == "VICTORY_WC_NO_BACK").count(), 1);
        assert!(m.lines().contains(&("VICTORY_WC_NO_BACK", "2")));
        assert!(m.lines().contains(&("VICTORY_LATE_WAIT_LISTS", "256")));
        assert_eq!(m.groups[0].replaced, 2, "the window says the preset lines were set again");
    }

    #[test]
    fn rt_and_fast_copy_refuse_and_set_nothing() {
        for (rt, fast, why) in [(true, false, EXP_REFUSED_RT), (false, true, EXP_REFUSED_FASTCOPY), (true, true, EXP_REFUSED_RT)] {
            let mut m = merge(&src(&[("VICTORY_WC_NO_BACK", "1")]), Console::S);
            let before = m.clone();
            assert_eq!(m.skip_copy_back(true, rt, fast, false), Some(why));
            assert_eq!(m, before);
        }
    }

    #[test]
    fn a_fresh_merge_for_another_preset_has_none_of_it() {
        let a = src(&[("VICTORY_OTHER_COUNT", "1")]);
        let b = src(&[("VICTORY_CARD_BUFFERS_MB", "1024")]);
        let mut m = merge(&a, Console::S);
        assert_eq!(m.skip_copy_back(true, false, false, false), None);
        let m2 = merge(&b, Console::S);
        assert!(m2.lines().iter().all(|(n, _)| !is_exp(n)));
        for on in [true, false, true] {
            let mut m = merge(&a, Console::S);
            m.skip_copy_back(on, false, false, false);
            assert_eq!(m.lines().len(), if on { 5 } else { 1 });
        }
    }

    #[test]
    fn file_text_lines_pass_check() {
        let mut m = merge(&src(&[]), Console::S);
        m.skip_copy_back(true, false, false, false);
        for l in m.display().into_iter().filter(|l| !l.starts_with('#')) {
            assert!(check(&l).is_ok(), "{l}");
        }
        assert!(m.display().iter().any(|l| l == "# Experimental: skip large copy-back"));
    }
}

#[cfg(test)]
mod blur_toggle_tests {
    use super::*;
    const KEY: &str = "VICTORY_ZERO_VIEW";
    const EXACT: &str = "6318f669e4f17d65:s1+80";

    fn preset(rule: &str) -> Merged {
        Merged {
            groups: vec![Group {
                label: "My settings".into(),
                lines: vec![
                    (KEY.into(), rule.into()),
                    ("VICTORY_FRAMEGEN".into(), "0".into()),
                ],
                ..Default::default()
            }],
        }
    }

    #[test]
    fn blur_on_keeps_exact_preset_rule_and_warns() {
        for rule in [EXACT, "abc:s2+88,6318F669E4F17D65:S01+080"] {
            let mut m = preset(rule);
            let original = m.clone();
            assert!(m.motion_blur(true).is_some());
            assert_eq!(m, original);
        }
    }

    #[test]
    fn broader_rule_covers_off_without_an_extra_rule() {
        let mut m = preset("abc:s2+88,6318:s1+80");
        let original = m.clone();
        assert_eq!(m.motion_blur(false), None);
        assert_eq!(m, original);
    }

    #[test]
    fn broader_rule_warns_on_but_does_not_modify_output() {
        let mut m = preset("abc:s2+88,6318:s1+80");
        let original = m.clone();
        assert!(m.motion_blur(true).is_some());
        assert_eq!(m, original);
    }

    #[test]
    fn off_does_not_duplicate_exact_or_change_fg() {
        let mut m = preset("abc:s2+88");
        for _ in 0..2 {
            assert_eq!(m.motion_blur(false), None);
        }
        assert_eq!(
            m.lines(),
            [
                (KEY, "abc:s2+88,6318f669e4f17d65:s1+80"),
                ("VICTORY_FRAMEGEN", "0")
            ]
        );
    }

    #[test]
    fn fresh_merge_restores_selected_console_settings_on_off_on() {
        let sources = [Source {
            label: "User".into(),
            settings: [(Console::S, "aaa:s0+8"), (Console::X, "bbb:s0+8")]
                .map(|(console, value)| Setting {
                    name: KEY.into(),
                    value: value.into(),
                    console: Some(console),
                })
                .into(),
        }];
        for (console, rule) in [(Console::S, "aaa:s0+8"), (Console::X, "bbb:s0+8")] {
            for on in [true, false, true] {
                let mut m = merge(&sources, console);
                assert_eq!(m.motion_blur(on), None);
                let expected = if on {
                    rule.to_owned()
                } else {
                    format!("{rule},{EXACT}")
                };
                assert_eq!(m.lines(), [(KEY, expected.as_str())]);
            }
        }
    }

    #[test]
    fn default_and_unset_are_not_preset_conflicts() {
        for mut m in [Merged::default(), preset("")] {
            let before = m.clone();
            assert_eq!(m.motion_blur(true), None);
            assert_eq!(m, before);
            assert_eq!(m.motion_blur(false), None);
            assert!(m.lines().contains(&(KEY, EXACT)));
        }
    }

    #[test]
    fn empty_hash_is_not_a_conflict() {
        let mut m = preset(":s1+80");
        let original = m.clone();
        assert_eq!(m.motion_blur(true), None);
        assert_eq!(m, original);
        assert_eq!(m.motion_blur(false), None);
        assert_eq!(m.lines()[0], (KEY, ":s1+80,6318f669e4f17d65:s1+80"));
    }
}

impl Merged {
    /// Apply to a fresh preset merge for this launch. On never edits a preset:
    /// it reports a non-blocking warning if the renderer would still zero the layer.
    pub fn motion_blur(&mut self, enabled: bool) -> Option<&'static str> {
        const KEY: &str = "VICTORY_ZERO_VIEW";
        const HASH: &str = "6318f669e4f17d65";
        const TARGET: &str = "6318f669e4f17d65:s1+80";
        let existing = self
            .groups
            .iter_mut()
            .flat_map(|g| &mut g.lines)
            .find(|(key, _)| key == KEY);
        if let Some((_, value)) = existing {
            // Match the renderer's nonempty hash prefix and numeric slot/offset.
            let covered = value.split(',').any(|entry| {
                let lower = entry.trim().to_ascii_lowercase();
                let Some((hash, addr)) = lower.split_once(":s") else {
                    return false;
                };
                let Some((slot, word)) = addr.split_once('+') else {
                    return false;
                };
                !hash.is_empty()
                    && HASH.starts_with(hash)
                    && slot.parse::<u8>() == Ok(1)
                    && word.parse::<u32>() == Ok(80)
            });
            if covered {
                return enabled.then_some("Preset disables motion blur; its rule is kept.");
            }
            if !enabled {
                if !value.is_empty() && !value.ends_with(',') {
                    value.push(',');
                }
                value.push_str(TARGET);
            }
        } else if !enabled {
            self.groups.push(Group {
                label: "Picture: Motion blur".into(),
                lines: vec![(KEY.into(), TARGET.into())],
                ..Default::default()
            });
        }
        None
    }

    /// "Experimental: skip large copy-back". Apply to a fresh preset merge for
    /// this launch, like [`Merged::motion_blur`]. Off touches nothing. On sets
    /// exactly [`EXP_COPY_BACK`] (a line of the same name from a preset or
    /// my-settings is dropped, so each name is set once) in a group of its own,
    /// except on a 16 GB or 8 GB RAM setup (`low_ram`, see [`low_ram`]), with
    /// ray-traced lighting or with Fast copy: then nothing is set and the
    /// reason comes back.
    pub fn skip_copy_back(&mut self, on: bool, rt: bool, fastcopy: bool, low_ram: bool) -> Option<&'static str> {
        if !on {
            return None;
        }
        if low_ram {
            return Some(EXP_REFUSED_RAM);
        }
        if rt {
            return Some(EXP_REFUSED_RT);
        }
        if fastcopy {
            return Some(EXP_REFUSED_FASTCOPY);
        }
        for g in &mut self.groups {
            let before = g.lines.len();
            g.lines.retain(|(n, _)| !EXP_COPY_BACK.iter().any(|(k, _)| k == n));
            g.replaced += before - g.lines.len();
        }
        self.groups.push(Group {
            label: EXP_LABEL.into(),
            lines: EXP_COPY_BACK.iter().map(|(n, v)| (n.to_string(), v.to_string())).collect(),
            ..Default::default()
        });
        None
    }

    /// Settings that will be applied (each name once).
    pub fn count(&self) -> usize {
        self.groups.iter().map(|g| g.lines.len()).sum()
    }

    /// The final lines in file order.
    pub fn lines(&self) -> Vec<(&str, &str)> {
        self.groups.iter().flat_map(|g| g.lines.iter().map(|(n, v)| (n.as_str(), v.as_str()))).collect()
    }

    /// What the window shows: each source as comments, then its lines.
    pub fn display(&self) -> Vec<String> {
        let mut out = Vec::new();
        for g in &self.groups {
            out.extend(g.comments());
            out.extend(g.lines.iter().map(|(n, v)| format!("{n}={v}")));
        }
        out
    }

    /// The file the launcher reads: `header` as comment lines, then
    /// [`Merged::display`], then `tail` (comment lines, e.g. [`skip_comments`]);
    /// CRLF. Comment lines (they carry preset titles and file names) are made
    /// printable ASCII, so the file holds nothing but plain comments and lines
    /// that passed [`check`].
    pub fn file_text(&self, header: &[String], tail: &[String]) -> String {
        let clean = |s: &str| -> String {
            s.chars().map(|c| if c.is_ascii() && !c.is_ascii_control() { c } else { '?' }).collect()
        };
        let mut s = String::new();
        for h in header {
            s.push_str("# ");
            s.push_str(&clean(h));
            s.push_str("\r\n");
        }
        let tail = tail.iter().map(|t| if t.starts_with('#') { t.clone() } else { format!("# {t}") });
        for l in self.display().into_iter().chain(tail) {
            s.push_str(&if l.starts_with('#') { clean(&l) } else { l });
            s.push_str("\r\n");
        }
        s
    }
}

/// Later sources win; a name set twice keeps only its last line, in the
/// group of the source that set it last. Lines for the other console mode
/// are left out.
pub fn merge(sources: &[Source], console: Console) -> Merged {
    let mut groups: Vec<Group> =
        sources.iter().map(|s| Group { label: s.label.clone(), ..Default::default() }).collect();
    for (gi, s) in sources.iter().enumerate() {
        for st in &s.settings {
            if st.console.is_some_and(|c| c != console) {
                groups[gi].left_out += 1;
                continue;
            }
            for g in groups.iter_mut() {
                if let Some(p) = g.lines.iter().position(|(n, _)| *n == st.name) {
                    g.lines.remove(p);
                    g.replaced += 1;
                }
            }
            groups[gi].lines.push((st.name.clone(), st.value.clone()));
        }
    }
    Merged { groups }
}

/// What the presets folder holds, by id (file name without `.txt`).
pub type Presets = BTreeMap<String, SettingsFile>;

/// The .cmd for these presets: the last one that names a launcher, else
/// Play-mangrove.cmd.
pub fn launcher<'a>(files: impl IntoIterator<Item = &'a SettingsFile>) -> Memory {
    files.into_iter().filter_map(|f| f.launcher).last().unwrap_or(Memory::Normal)
}

/// my-settings.txt as first made by "Edit settings": the format and three
/// examples, all commented out.
pub const MY_SETTINGS_TEMPLATE: &str = "\
# My settings for the launcher window. PLAY applies them last (after the preset and the thread
# counts from this CPU), so a line here wins. Starting a .cmd file by hand does not read this file.
#
# Format: one NAME=VALUE a line. NAME is VICTORY_ followed by capitals, digits or _. VALUE holds only
# letters, digits and _ . , : = + - (no spaces, quotes, %, !, ^, &, |, <, >, or parentheses), and
# NAME= with nothing after it unsets the name. Lines starting with # are comments. A line
# \"# console: s\" (or x) just before a setting applies that one only in that console mode.
# Spaces at the start and end of a line are ignored. Any other line is skipped, and the window
# shows how many lines it skipped and where.
#
# Examples: remove the # at the start of a line to use it.
# Fewer threads translating the title's command lists (the launchers pick half this CPU's threads, 2 to 8):
# VICTORY_THIN_THREADS=4
# Save the pipeline library every 120 s instead of every 300 s (keeps more of a short run's pipelines):
# VICTORY_LIBRARY_SAVE_S=120
# Every few seconds, write our shared memory by owner to the log (diagnostics only):
# VICTORY_OTHER_COUNT=1
";

#[cfg(test)]
mod tests {
    use super::*;

    fn hw(card_gb: u64, ram_gb: u64) -> Hw {
        Hw { card_mb: card_gb * 1024, ram_mb: ram_gb * 1024, threads: 12, ..Default::default() }
    }

    #[test]
    fn pick_rule() {
        assert_eq!(pick(&hw(16, 32)).ids, [DEFAULT_ID]);
        assert_eq!(pick(&hw(8, 32)).ids, [CARD8_ID]);
        assert_eq!(pick(&hw(16, 16)).ids, [RAM16_ID]);
        assert_eq!(pick(&hw(8, 16)).ids, [CARD8_ID, RAM16_ID], "both: card first");
        assert_eq!(pick(&hw(6, 8)).ids, [CARD8_ID, RAM16_ID]);
        assert_eq!(pick(&hw(12, 24)).ids, [DEFAULT_ID]);
        assert_eq!(pick(&hw(10, 32)).ids, [DEFAULT_ID]);
        // What DXGI and Windows report: an 8 GB card as 8188 MB, 16 GB RAM as 16310 MB usable.
        let real = Hw { card_mb: 8188, ram_mb: 16310, ..Default::default() };
        assert_eq!(pick(&real).ids, [CARD8_ID, RAM16_ID]);
        let near = Hw { card_mb: 16_303, ram_mb: 32_563, ..Default::default() };
        assert_eq!(pick(&near).ids, [DEFAULT_ID]);
        // Not found counts as large: the default.
        assert_eq!(pick(&Hw::default()).ids, [DEFAULT_ID]);
        assert!(pick(&Hw::default()).why.contains("unknown"));
        assert_eq!(pick(&hw(0, 16)).ids, [RAM16_ID]);
        let w = pick(&hw(8, 16)).why;
        assert!(w.contains("card 8 GB (8 GB or less)") && w.contains("RAM 16 GB (16 GB or less)") && w.contains("card first"), "{w}");
        assert!(pick(&hw(16, 32)).why.contains("more than 8"));
    }

    #[test]
    fn thread_counts() {
        let t = |n| thread_settings(n).into_iter().map(|(_, v)| v).collect::<Vec<_>>();
        assert_eq!(t(32), [8, 8, 8], "32 threads = the tested set");
        assert_eq!(t(12), [3, 4, 6], "6 cores / 12 threads");
        assert_eq!(t(16), [4, 4, 8]);
        assert_eq!(t(24), [6, 8, 8]);
        assert_eq!(t(64), [8, 8, 8], "never above 8");
        assert_eq!(t(8), [2, 0, 4]);
        assert_eq!(t(4), [2, 0, 2]);
        assert_eq!(t(1), [2, 0, 2]);
        assert!(thread_settings(0).is_empty());
        for n in 1..=256 {
            let v = t(n);
            let &[w, p, th] = &v[..] else { panic!("{n}") };
            assert!([0, 4, 8].contains(&p), "{n}: extra workers {p} is one of the F8 menu's choices");
            assert!((2..=8).contains(&w) && (2..=8).contains(&th), "{n}");
            assert_eq!(n >= TESTED_THREADS, [w, p, th] == [8, 8, 8], "{n}: the tested set from 32 threads on");
        }
        let names: Vec<_> = thread_settings(8).into_iter().map(|(n, _)| n).collect();
        assert_eq!(names, [WIDE_THREADS, PSO_EXTRA_WORKERS, THIN_THREADS]);
        for (n, _) in thread_settings(8) {
            assert!(check(&format!("{n}=1")).is_ok());
        }
        assert!(threads_line(32).contains("(the launchers' own rule, tested on 32 threads)"));
        assert!(!threads_line(64).contains("untested") && !threads_label(32).contains("untested"));
        assert!(threads_line(12).contains("wide 3, extra pipeline workers 4, thin 6"));
        assert!(threads_line(12).contains("untested below 32 threads"), "{}", threads_line(12));
        assert!(threads_line(31).contains("untested below 32 threads"));
        assert_eq!(threads_label(12), "this CPU: 12 threads (untested below 32)");
        assert!(threads_line(0).contains("not found"));
    }

    #[test]
    fn line_filter() {
        for ok in [
            "VICTORY_A=1",
            "VICTORY_B=1.5",
            "VICTORY_C=warn,victory_gpu::shadow=info",
            "VICTORY_D=",
            "VICTORY_E=a-b+c:d,e_f",
            "VICTORY_AA=a=b",
            "VICTORY__=x",
            "VICTORY_X9=series-s",
        ] {
            assert!(check(ok).is_ok(), "{ok}");
        }
        let hostile = [
            ("VICTORY_F==x", Refusal::LeadingEquals),
            ("VICTORY_G=1 5", Refusal::ValueChar),
            ("VICTORY_H=1&echo PWNED>pwned.txt", Refusal::ValueChar),
            ("VICTORY_I=(x)", Refusal::ValueChar),
            ("VICTORY_J=%PATH%", Refusal::ValueChar),
            ("VICTORY_K=\"q\"", Refusal::ValueChar),
            ("victory_l=1", Refusal::NotVictory),
            ("VICTORY_M =1", Refusal::NameChar),
            (" VICTORY_N=1", Refusal::NotVictory),
            ("VICTORY_O=1 ", Refusal::ValueChar),
            ("VICTORY_P=a^b", Refusal::ValueChar),
            ("VICTORY_Q=a!b", Refusal::ValueChar),
            ("VICTORY_R=a|b", Refusal::ValueChar),
            ("VICTORY_S=a<b", Refusal::ValueChar),
            ("VICTORY_T=a>b", Refusal::ValueChar),
            ("VICTORY_U=Zo\u{eb}", Refusal::ValueChar),
            ("VICTORY_=1", Refusal::NameChar),
            ("VICTORY_a=1", Refusal::NameChar),
            ("OTHER_X=1", Refusal::NotVictory),
            ("PATH=x", Refusal::NotVictory),
            ("VICTORY_V=a\\b", Refusal::ValueChar),
            ("VICTORY_W=a;b", Refusal::ValueChar),
            ("VICTORY_X=a*b", Refusal::ValueChar),
            ("VICTORY_Y=a\tb", Refusal::ValueChar),
            ("VICTORY_Z=a\u{0}b", Refusal::ValueChar),
            ("VICTORY_AB=a$b", Refusal::ValueChar),
            ("VICTORY_AC=a#b", Refusal::ValueChar),
            ("VICTORY_AD=a`b", Refusal::ValueChar),
            ("VICTORY_AE=a'b", Refusal::ValueChar),
            ("VICTORY_AF=a/b", Refusal::ValueChar),
            ("VICTORY_AG", Refusal::NoEquals),
            ("set \"VICTORY_AH=1\"", Refusal::NotVictory),
        ];
        for (line, why) in hostile {
            assert_eq!(check(line), Err(why), "{line:?}");
        }
        let [p1, p2] = findstr_patterns();
        assert!(p1.starts_with("VICTORY_[ABC") && p1.ends_with(":+=]*"), "{p1}");
        assert!(p1.contains("=[-ABC") && !p1.contains("=[-A-Z"), "a list, never a range: {p1}");
        assert!(p2.ends_with("]*="), "{p2}");
        for p in [&p1, &p2] {
            assert!(!p.contains(['"', '%', '^', '&', '|', '<', '>', '!', ' ']), "pattern is safe inside cmd quotes: {p}");
        }
    }

    #[test]
    fn parse_presets_and_directives() {
        let text = "# 8 GB card\r\n# status: Untested\r\n# launcher: Play-mangrove-sweep.cmd\r\n\
# a comment: not a directive\r\nVICTORY_CARD_BUFFERS_MB=1024\r\n  VICTORY_TRIM=1  \r\n\
# console: s\r\nVICTORY_ROOM=1536\r\nVICTORY_AFTER=1\r\n# console: q\r\n# launcher: Other.cmd\r\n\
VICTORY_BAD=1 & calc\r\n\r\n# VICTORY_COMMENTED=1\r\n";
        let f = parse(r"presets\8gb-card.txt", "8gb-card", text);
        assert_eq!(f.title, "8 GB card");
        assert!(!f.tested);
        assert_eq!(f.label(), "8 GB card (untested)");
        assert_eq!(f.launcher, Some(Memory::Card8));
        let got: Vec<_> = f.settings.iter().map(|s| (s.name.as_str(), s.value.as_str(), s.console)).collect();
        assert_eq!(
            got,
            [
                ("VICTORY_CARD_BUFFERS_MB", "1024", None),
                ("VICTORY_TRIM", "1", None),
                ("VICTORY_ROOM", "1536", Some(Console::S)),
                ("VICTORY_AFTER", "1", None),
            ]
        );
        let skipped: Vec<_> = f.skipped.iter().map(|s| (s.line, s.why)).collect();
        assert_eq!(skipped, [(10, Refusal::Console), (11, Refusal::Launcher), (12, Refusal::ValueChar)]);
        assert_eq!(f.skipped[0].file, r"presets\8gb-card.txt");

        let t = parse("x.txt", "x", "# status: tested\r\n# Title after status\r\n");
        assert!(t.tested);
        assert_eq!(t.title, "Title after status");
        assert_eq!(parse("y.txt", "y", "VICTORY_A=1\n").title, "y", "no comment: the id is the title");
        assert_eq!(parse("y.txt", "y", "# launcher: play-mangrove-16GB.cmd\n").launcher, Some(Memory::Ram16));
    }

    #[test]
    fn decode_marks() {
        assert_eq!(decode(b"\xEF\xBB\xBF# t\r\nVICTORY_A=1"), "# t\r\nVICTORY_A=1");
        let utf16: Vec<u8> = [0xFF, 0xFE].into_iter().chain("# t\r\n".encode_utf16().flat_map(u16::to_le_bytes)).collect();
        assert_eq!(decode(&utf16), "# t\r\n");
        assert_eq!(decode(b"VICTORY_A=1\n"), "VICTORY_A=1\n");
    }

    fn src(label: &str, lines: &[(&str, &str, Option<Console>)]) -> Source {
        Source {
            label: label.into(),
            settings: lines
                .iter()
                .map(|&(n, v, c)| Setting { name: n.into(), value: v.into(), console: c })
                .collect(),
        }
    }

    #[test]
    fn merge_order_later_wins() {
        let card = src(
            "8 GB card (untested)",
            &[("VICTORY_CARD_BUFFERS_MB", "1024", None), ("VICTORY_ROOM", "1536", Some(Console::S))],
        );
        let ram = src("16 GB RAM (untested)", &[("VICTORY_OTHER_COUNT", "1", None)]);
        let cpu = src("this CPU: 12 threads", &[("VICTORY_WIDE_THREADS", "3", None), ("VICTORY_THIN_THREADS", "6", None)]);
        let my = src(
            "my-settings.txt",
            &[("VICTORY_THIN_THREADS", "4", None), ("VICTORY_CARD_BUFFERS_MB", "", None), ("VICTORY_NEW", "x", None)],
        );
        let m = merge(&[card.clone(), ram.clone(), cpu.clone(), my.clone()], Console::S);
        assert_eq!(
            m.lines(),
            [
                ("VICTORY_ROOM", "1536"),
                ("VICTORY_OTHER_COUNT", "1"),
                ("VICTORY_WIDE_THREADS", "3"),
                ("VICTORY_THIN_THREADS", "4"),
                ("VICTORY_CARD_BUFFERS_MB", ""),
                ("VICTORY_NEW", "x"),
            ]
        );
        assert_eq!(m.count(), 6);
        assert_eq!(
            m.display(),
            [
                "# 8 GB card (untested)",
                "#   1 line set again below",
                "VICTORY_ROOM=1536",
                "# 16 GB RAM (untested)",
                "VICTORY_OTHER_COUNT=1",
                "# this CPU: 12 threads",
                "#   1 line set again below",
                "VICTORY_WIDE_THREADS=3",
                "# my-settings.txt",
                "VICTORY_THIN_THREADS=4",
                "VICTORY_CARD_BUFFERS_MB=",
                "VICTORY_NEW=x",
            ]
        );
        // Console X leaves the Series S line out.
        let x = merge(&[card, ram], Console::X);
        assert_eq!(x.lines(), [("VICTORY_CARD_BUFFERS_MB", "1024"), ("VICTORY_OTHER_COUNT", "1")]);
        assert_eq!(x.display()[..2], ["# 8 GB card (untested)", "#   1 line left out: other console mode"]);
        // Same name twice in one file: the last line.
        let twice = merge(&[src("a", &[("VICTORY_A", "1", None), ("VICTORY_A", "2", None)])], Console::S);
        assert_eq!(twice.lines(), [("VICTORY_A", "2")]);
        let empty = merge(&[src("16 GB card (default)", &[])], Console::S);
        assert_eq!(empty.display(), ["# 16 GB card (default): nothing to set"]);
        assert_eq!(empty.count(), 0);
    }

    #[test]
    fn file_text_is_ascii_and_every_line_is_a_comment_or_passes() {
        let m = merge(&[src("Zo\u{eb}\rVICTORY_EVIL=1 (untested)", &[("VICTORY_A", "1", None)])], Console::S);
        let skips = [Skip { file: "presets\\Zo\u{eb}.txt".into(), line: 3, why: Refusal::ValueChar }];
        let tail = skip_comments(&skips);
        assert_eq!(tail, ["# skipped: presets\\Zo\u{eb}.txt line 3", "#   value: only a-z A-Z 0-9 _ . , : = + -"]);
        let t = m.file_text(&["This PC: Radeon\u{2122} 8 GB".into(), "two\r\nlines".into()], &tail);
        assert!(t.ends_with("# skipped: presets\\Zo?.txt line 3\r\n#   value: only a-z A-Z 0-9 _ . , : = + -\r\n"), "{t}");
        assert!(t.is_ascii(), "{t}");
        assert!(t.ends_with("\r\n"));
        for l in t.split("\r\n").filter(|l| !l.is_empty()) {
            assert!(l.starts_with('#') || check(l).is_ok(), "{l:?}");
        }
        assert!(t.contains("VICTORY_A=1\r\n"));
        assert!(t.contains("# Zo??VICTORY_EVIL=1 (untested)\r\n"), "a title cannot start a line of its own: {t}");
    }

    #[test]
    fn launcher_from_presets_and_order() {
        let p = |id: &str, l: Option<Memory>| SettingsFile { id: id.into(), launcher: l, ..Default::default() };
        let card = p(CARD8_ID, Some(Memory::Card8));
        let ram = p(RAM16_ID, Some(Memory::Ram16));
        let none = p("mine", None);
        assert_eq!(launcher([&card, &ram]), Memory::Ram16, "both: the 16 GB launcher (it has the sweep too)");
        assert_eq!(launcher([&card]), Memory::Card8);
        assert_eq!(launcher([&card, &none]), Memory::Card8);
        assert_eq!(launcher([&none]), Memory::Normal);
        assert_eq!(launcher(std::iter::empty()), Memory::Normal);
        let mut ids: Vec<String> = ["zz", RAM16_ID, "aa", CARD8_ID, DEFAULT_ID].map(String::from).to_vec();
        order(&mut ids);
        assert_eq!(ids, [DEFAULT_ID, CARD8_ID, RAM16_ID, "aa", "zz"]);
    }

    #[test]
    fn pc_line_and_maker() {
        let h = Hw {
            card: "NVIDIA GeForce RTX 5080".into(),
            maker: maker(0x10DE),
            card_mb: 16_303,
            ram_mb: 32_768,
            cores: 16,
            threads: 32,
            build: 26200,
            ..Default::default()
        };
        assert_eq!(h.line(), "This PC: NVIDIA GeForce RTX 5080, 16 GB card, 32 GB RAM, 16 cores, Windows build 26200");
        assert_eq!(
            Hw::default().line(),
            "This PC: graphics card not found, card memory unknown, RAM unknown, cores unknown, Windows build unknown"
        );
        assert_eq!(maker(0x1002), "AMD");
        assert_eq!(maker(0x1234), "vendor 1234");
        assert_eq!(maker(VENDOR_NVIDIA), "NVIDIA");
        // A hybrid CPU shows its split.
        assert_eq!(flagship_pc().line(), "This PC: NVIDIA GeForce RTX 4090, 24 GB card, 64 GB RAM, 24 cores (8P+16E), Windows build 26200");
    }

    /// The reference flagship PC: RTX 4090 (24,564 MB as DXGI reports it),
    /// i9-13900K (24 cores = 8 performance + 16 efficiency, 32 threads), 64 GB RAM.
    fn flagship_pc() -> Hw {
        Hw {
            card: "NVIDIA GeForce RTX 4090".into(),
            maker: maker(VENDOR_NVIDIA),
            card_mb: 24_564,
            ram_mb: 65_536,
            cores: 24,
            threads: 32,
            build: 26200,
            p_cores: 8,
            e_cores: 16,
        }
    }

    fn nv(card: &str, card_mb: u64, ram_gb: u64) -> Hw {
        Hw { card: card.into(), maker: maker(VENDOR_NVIDIA), card_mb, ram_mb: ram_gb * 1024, threads: 12, ..Default::default() }
    }

    #[test]
    fn hybrid_cores_from_efficiency_classes() {
        // i9-13900K as Windows reports it: 8 P-cores at class 1, 16 E-cores at class 0.
        let mut k = vec![1u8; 8];
        k.extend([0u8; 16]);
        assert_eq!(hybrid_split(&k), (8, 16));
        // Three classes (a low-power island): the top class is P, every lower one E.
        assert_eq!(hybrid_split(&[2, 2, 2, 2, 1, 1, 0, 0]), (4, 4));
        // All cores alike, or nothing found: not hybrid.
        assert_eq!(hybrid_split(&[0; 16]), (0, 0));
        assert_eq!(hybrid_split(&[1; 8]), (0, 0));
        assert_eq!(hybrid_split(&[]), (0, 0));
        assert_eq!(hybrid_split(&[3]), (0, 0));
    }

    #[test]
    fn flagship_is_an_ada_24gb_card_with_8p_16e() {
        let f = flagship_pc();
        assert!(f.is_nvidia() && f.nvidia_24gb() && f.ada_24gb() && f.hybrid() && f.flagship());
        assert_eq!(pick(&f).ids, [NV24_ID, FLAGSHIP_ID], "the flagship sits on top of the 24 GB preset");
        let w = pick(&f).why;
        assert!(w.contains("flagship") && w.contains("8P+16E") && w.contains("RAM 64 GB (more than 16)"), "{w}");
        // Same card, other CPUs: 24 GB tier only.
        for (p, e) in [(0, 0), (8, 8), (6, 0), (6, 8), (8, 12)] {
            let h = Hw { p_cores: p, e_cores: e, ..f.clone() };
            assert!(!h.flagship(), "{p}P+{e}E");
            assert_eq!(pick(&h).ids, [NV24_ID], "{p}P+{e}E");
        }
        // More cores than the 13900K (a 14900K is 8+16; a future 8+24) still qualify.
        assert!(Hw { e_cores: 24, ..f.clone() }.flagship());
        // 24 GB cards that are not Ada: the 24 GB tier, whatever the CPU.
        for (name, mb) in [("NVIDIA GeForce RTX 3090", 24_576), ("NVIDIA GeForce RTX 5090", 32_607), ("NVIDIA GeForce RTX 3090 Ti", 24_564)] {
            let h = Hw { card: name.into(), card_mb: mb, ..f.clone() };
            assert!(h.nvidia_24gb() && !h.ada_24gb() && !h.flagship(), "{name}");
            assert_eq!(pick(&h).ids, [NV24_ID], "{name}");
        }
        // A workstation Ada card and the 4090 D count as Ada.
        for (name, mb) in [("NVIDIA RTX 6000 Ada Generation", 49_140), ("NVIDIA GeForce RTX 4090 D", 24_564)] {
            assert!(Hw { card: name.into(), card_mb: mb, ..f.clone() }.flagship(), "{name}");
        }
        // The card needs 20,000 MB or more and must be NVIDIA's.
        assert!(!Hw { card_mb: 19_999, ..f.clone() }.nvidia_24gb());
        assert!(Hw { card_mb: 20_000, ..f.clone() }.nvidia_24gb());
        assert!(!Hw { maker: maker(0x1002), card: "AMD Radeon RTX 4090-class".into(), ..f.clone() }.nvidia_24gb());
        assert!(!Hw { maker: String::new(), ..f.clone() }.flagship());
    }

    #[test]
    fn nvidia_tiers_by_card_memory() {
        let ids = |card: &str, mb: u64| pick(&nv(card, mb, 32)).ids;
        // As DXGI reports them (a little under the marketing size).
        assert_eq!(ids("NVIDIA GeForce RTX 4090", 24_564), [NV24_ID]);
        assert_eq!(ids("NVIDIA GeForce RTX 3090", 24_576), [NV24_ID]);
        assert_eq!(ids("NVIDIA GeForce RTX 5090", 32_607), [NV24_ID]);
        assert_eq!(ids("NVIDIA GeForce RTX 4080", 16_376), [NV16_ID]);
        assert_eq!(ids("NVIDIA GeForce RTX 5080", 16_303), [NV16_ID]);
        assert_eq!(ids("NVIDIA GeForce RTX 4070 Ti SUPER", 16_376), [NV16_ID]);
        assert_eq!(ids("NVIDIA GeForce RTX 4070", 12_282), [NV12_ID]);
        assert_eq!(ids("NVIDIA GeForce RTX 3060", 12_288), [NV12_ID]);
        assert_eq!(ids("NVIDIA GeForce RTX 3080", 10_240), [NV12_ID]);
        assert_eq!(ids("NVIDIA GeForce RTX 4060 Ti", 8_188), [NV8_ID]);
        assert_eq!(ids("NVIDIA GeForce RTX 3060 Laptop GPU", 6_144), [NV8_ID]);
        // The edges: 14 GB (rounded) is the 16 GB class, 10 GB the 12 GB class, 20,000 MB the 24 GB class.
        assert_eq!(ids("x", 13_824), [NV16_ID]);
        assert_eq!(ids("x", 13_823), [NV12_ID]);
        assert_eq!(ids("x", 9_728), [NV12_ID]);
        assert_eq!(ids("x", 9_727), [NV8_ID]);
        assert_eq!(ids("x", 19_999), [NV16_ID]);
        assert_eq!(ids("x", 20_000), [NV24_ID]);
        // 16 GB of RAM adds the RAM preset after the card's.
        assert_eq!(pick(&nv("NVIDIA GeForce RTX 4070", 12_282, 16)).ids, [NV12_ID, RAM16_ID]);
        assert_eq!(pick(&nv("NVIDIA GeForce RTX 4060", 8_188, 16)).ids, [NV8_ID, RAM16_ID]);
        let both = pick(&nv("NVIDIA GeForce RTX 4060", 8_188, 16)).why;
        assert!(both.contains("8 GB class") && both.contains("card first, then RAM"), "{both}");
        let flagship_16gb_ram = Hw { ram_mb: 16 * 1024, ..flagship_pc() };
        assert_eq!(pick(&flagship_16gb_ram).ids, [NV24_ID, FLAGSHIP_ID, RAM16_ID]);
        // Memory not found: the default, as for any maker.
        assert_eq!(pick(&nv("NVIDIA GeForce RTX 4090", 0, 64)).ids, [DEFAULT_ID]);
    }

    #[test]
    fn other_makers_keep_the_original_rule() {
        let amd = |mb: u64, ram_gb: u64| Hw { maker: maker(0x1002), card_mb: mb, ram_mb: ram_gb * 1024, ..Default::default() };
        assert_eq!(pick(&amd(24_560, 64)).ids, [DEFAULT_ID], "an AMD 24 GB card is not a Hotline NVIDIA tier");
        assert_eq!(pick(&amd(8_176, 32)).ids, [CARD8_ID]);
        assert_eq!(pick(&amd(8_176, 16)).ids, [CARD8_ID, RAM16_ID]);
        assert_eq!(pick(&amd(16_368, 16)).ids, [RAM16_ID]);
        let intel = Hw { maker: maker(0x8086), card_mb: 4096, ..Default::default() };
        assert_eq!(pick(&intel).ids, [CARD8_ID]);
    }

    #[test]
    fn known_ids_order_and_picked_first() {
        let mut ids: Vec<String> =
            [NV8_ID, "zz", RAM16_ID, FLAGSHIP_ID, NV12_ID, DEFAULT_ID, NV24_ID, NV16_ID, "aa"].map(String::from).to_vec();
        order(&mut ids);
        assert_eq!(ids, [DEFAULT_ID, FLAGSHIP_ID, NV24_ID, NV16_ID, NV12_ID, NV8_ID, RAM16_ID, "aa", "zz"]);
        // This PC's own presets lead the list the window cuts to MAX_SHOWN.
        order_for(&mut ids, &[NV12_ID, RAM16_ID]);
        assert_eq!(ids[..2], [NV12_ID, RAM16_ID]);
        assert_eq!(ids[2..], [DEFAULT_ID, FLAGSHIP_ID, NV24_ID, NV16_ID, NV8_ID, "aa", "zz"]);
        for id in KNOWN_IDS {
            assert!(id.is_ascii() && !id.contains(' '), "{id}");
        }
        assert_eq!(KNOWN_IDS.len(), 8);
    }

    #[test]
    fn snapshot_hw_specs() {
        let h = parse_snapshot_hw("24,64,24,32,8,16,nvidia").unwrap();
        assert!(h.flagship(), "{h:?}");
        assert_eq!((h.card_mb, h.ram_mb, h.cores, h.threads, h.p_cores, h.e_cores), (24_576, 65_536, 24, 32, 8, 16));
        assert_eq!(pick(&h).ids, [NV24_ID, FLAGSHIP_ID]);
        let old = parse_snapshot_hw("16, 32, 8, 16").unwrap();
        assert_eq!((old.maker.as_str(), old.p_cores, old.e_cores, old.card.as_str()), ("", 0, 0, "Snapshot card (16 GB)"));
        assert_eq!(pick(&old).ids, [DEFAULT_ID]);
        assert_eq!(pick(&parse_snapshot_hw("12,32,8,16,0,0,nvidia").unwrap()).ids, [NV12_ID]);
        assert_eq!(pick(&parse_snapshot_hw("8,16,6,12,0,0,amd").unwrap()).ids, [CARD8_ID, RAM16_ID]);
        for bad in ["", "1,2,3", "a,2,3,4", "16,32,8,16,8,16,nvidia,x", "16,32,8,16,0,0,3dfx", "16,32,8,-16"] {
            assert_eq!(parse_snapshot_hw(bad), None, "{bad:?}");
        }
    }


    #[test]
    fn my_settings_template_sets_nothing() {
        let f = parse(MY_SETTINGS, "my", MY_SETTINGS_TEMPLATE);
        assert!(f.settings.is_empty() && f.skipped.is_empty(), "{f:?}");
        assert!(MY_SETTINGS_TEMPLATE.is_ascii());
        let examples: Vec<&str> =
            MY_SETTINGS_TEMPLATE.lines().filter_map(|l| l.strip_prefix("# VICTORY_")).collect();
        assert_eq!(examples.len(), 3);
        for e in examples {
            assert!(check(&format!("VICTORY_{e}")).is_ok(), "{e}");
        }
    }
}
