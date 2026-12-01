//! Hardware presets and the settings file the launchers read. Pure.
//!
//! Files in play-coolfox\:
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

/// The order of the preset list: the shipped three first (default, card,
/// RAM: the pick's order), then the others by name.
pub fn order(ids: &mut [String]) {
    let rank = |id: &str| [DEFAULT_ID, CARD8_ID, RAM16_ID].iter().position(|k| *k == id).unwrap_or(3);
    ids.sort_by(|a, b| rank(a).cmp(&rank(b)).then_with(|| a.cmp(b)));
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
}

/// MB to whole GB, rounded.
pub fn gb(mb: u64) -> u64 {
    (mb + 512) / 1024
}

/// The card maker from the PCI vendor id.
pub fn maker(vendor: u32) -> String {
    match vendor {
        0 => String::new(),
        0x10DE => "NVIDIA".into(),
        0x1002 | 0x1022 => "AMD".into(),
        0x8086 => "Intel".into(),
        v => format!("vendor {v:04X}"),
    }
}

impl Hw {
    /// "This PC: <card>, <N> GB card, <N> GB RAM, <cores> cores, Windows build <n>".
    pub fn line(&self) -> String {
        let card = if self.card.is_empty() { "graphics card not found".to_string() } else { self.card.clone() };
        let vram =
            if self.card_mb == 0 { "card memory unknown".to_string() } else { format!("{} GB card", gb(self.card_mb)) };
        let ram = if self.ram_mb == 0 { "RAM unknown".to_string() } else { format!("{} GB RAM", gb(self.ram_mb)) };
        let cores = if self.cores == 0 { "cores unknown".to_string() } else { format!("{} cores", self.cores) };
        let build =
            if self.build == 0 { "Windows build unknown".to_string() } else { format!("Windows build {}", self.build) };
        format!("This PC: {card}, {vram}, {ram}, {cores}, {build}")
    }
}

/// The preset(s) for this PC and why.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pick {
    pub ids: Vec<&'static str>,
    pub why: String,
}

/// 8 GB-class card -> 8gb-card; RAM <= 16 GB -> 16gb-ram; both -> both,
/// card first; else the default. Unknown sizes count as large.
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
    let ids = match (card8, ram16) {
        (true, true) => vec![CARD8_ID, RAM16_ID],
        (true, false) => vec![CARD8_ID],
        (false, true) => vec![RAM16_ID],
        (false, false) => vec![DEFAULT_ID],
    };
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

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Merged {
    pub groups: Vec<Group>,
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
        };
        assert_eq!(h.line(), "This PC: NVIDIA GeForce RTX 5080, 16 GB card, 32 GB RAM, 16 cores, Windows build 26200");
        assert_eq!(
            Hw::default().line(),
            "This PC: graphics card not found, card memory unknown, RAM unknown, cores unknown, Windows build unknown"
        );
        assert_eq!(maker(0x1002), "AMD");
        assert_eq!(maker(0x1234), "vendor 1234");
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
