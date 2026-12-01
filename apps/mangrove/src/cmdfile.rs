//! Reading a play-coolfox or play-hotline `.cmd` launcher's own text. Pure.
//!
//! Everything the window shows about a launch (version, display paths, the
//! run folder name, the title's file name, the words a launcher reads) comes
//! from here, so nothing is typed twice.

use crate::flavor::Flavor;

/// Version from line 2: `rem Mangrove 0.4.5-dev.2 launcher...` -> `0.4.5-dev.2`
/// (or `rem Hotline 0.1.0 launcher...` -> `0.1.0`).
pub fn banner_version(text: &str) -> Option<&str> {
    let line = text.lines().nth(1)?.trim_start();
    let rest = line
        .strip_prefix(Flavor::Mangrove.banner_prefix())
        .or_else(|| line.strip_prefix(Flavor::Hotline.banner_prefix()))?;
    let word = rest.split_whitespace().next()?;
    Some(word.trim_end_matches([':', '.', ',']))
}

/// Value of the first unconditional `set "NAME=value"` line.
pub fn set_value<'a>(text: &'a str, name: &str) -> Option<&'a str> {
    for line in text.lines() {
        let Some(rest) = line.trim_start().strip_prefix("set \"") else {
            continue;
        };
        if let Some(v) = rest.strip_prefix(name).and_then(|r| r.strip_prefix('=')) {
            return v.rfind('"').map(|i| &v[..i]);
        }
    }
    None
}

/// Lines that start with `cond` (for example `if /i "%~2"=="rt" `): what
/// follows the condition, trimmed.
pub fn conditional_sets<'a>(text: &'a str, cond: &str) -> Vec<&'a str> {
    text.lines()
        .filter_map(|l| l.trim_start().strip_prefix(cond))
        .map(str::trim)
        .collect()
}

/// Expand `%W%`, `%~dp0` and `%LOCALAPPDATA%`; `None` if another `%` is left.
/// `play` is the play-coolfox folder, `release` the folder holding it.
pub fn expand(value: &str, play: &str, release: &str, localappdata: Option<&str>) -> Option<String> {
    let play = play.trim_end_matches('\\');
    let mut s = value.replace("%W%", release.trim_end_matches('\\'));
    s = s.replace("%~dp0", &format!("{play}\\"));
    if s.contains("%LOCALAPPDATA%") {
        s = s.replace("%LOCALAPPDATA%", localappdata?);
    }
    if s.contains('%') { None } else { Some(s) }
}

/// The value `CONSOLE` gets for the first word (`s` or `x`): an explicit
/// `if /i "%~1"=="<word>" set "CONSOLE=..."` line if present, otherwise the
/// unconditional default `set "CONSOLE=..."` line (Mangrove defaults to
/// `series-s` and checks `x`; Hotline defaults to `series-x` and checks `s`).
pub fn console_value<'a>(text: &'a str, word: &str) -> Option<&'a str> {
    let cond = format!("if /i \"%~1\"==\"{word}\"");
    if let Some(v) = conditional_sets(text, &cond).into_iter().find_map(|rest| {
        let v = rest.strip_prefix("set \"CONSOLE=")?;
        v.rfind('"').map(|i| &v[..i])
    }) {
        return Some(v);
    }
    if matches!(word, "s" | "x") {
        set_value(text, "CONSOLE")
    } else {
        None
    }
}

/// The run folder name after its 15-character time stamp, from the `RUN` line
/// (`%W%\bvh-runs\%TS%-mangrove-16gb-%CONSOLE%-play`) and the console value.
pub fn run_leaf_suffix(text: &str, console: &str) -> Option<String> {
    let run = set_value(text, "RUN")?;
    let rest = run.strip_prefix("%W%\\bvh-runs\\%TS%")?;
    let s = rest.replace("%CONSOLE%", console);
    if s.contains(['%', '\\']) { None } else { Some(s) }
}

/// The title's file name from the start line:
/// `"%EXE%" run "%VICTORY_GAME_DIR%\<name>" ...`.
pub fn title_exe(text: &str) -> Option<&str> {
    const START: &str = "\"%EXE%\" run \"%VICTORY_GAME_DIR%\\";
    text.lines().find_map(|l| {
        let rest = l.trim_start().strip_prefix(START)?;
        let name = &rest[..rest.find('"')?];
        (!name.is_empty() && !name.contains(['%', '\\'])).then_some(name)
    })
}

/// Words a launcher reads: `positional[n]` from `"%~n"=="word"` conditions
/// (n = 1..9), `anywhere` from `"%%~a"=="word"` conditions. Lower case.
#[derive(Debug, Default)]
pub struct Words {
    pub positional: [Vec<String>; 10],
    pub anywhere: Vec<String>,
}

pub fn words(text: &str) -> Words {
    let mut w = Words::default();
    for line in text.lines() {
        let l = line.trim_start();
        if l.starts_with("rem ") || l.starts_with("::") {
            continue;
        }
        let mut rest = l;
        while let Some(i) = rest.find("\"%~") {
            let after = &rest[i + 3..];
            let mut chars = after.chars();
            if let (Some(d), Some('"')) = (chars.next(), chars.next())
                && let Some(n) = d.to_digit(10)
                && let Some(word) = after[2..].strip_prefix("==\"").and_then(|r| r.split('"').next())
            {
                push_unique(&mut w.positional[n as usize], word);
            }
            rest = after;
        }
        let mut rest = l;
        while let Some(i) = rest.find("\"%%~a\"==\"") {
            let after = &rest[i + 9..];
            if let Some(word) = after.split('"').next() {
                push_unique(&mut w.anywhere, word);
            }
            rest = after;
        }
    }
    w
}

fn push_unique(v: &mut Vec<String>, word: &str) {
    let word = word.to_ascii_lowercase();
    if !v.contains(&word) {
        v.push(word);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "@echo off\r\nrem Mangrove 9.9.9-dev.3 launcher. Arguments: 1st\r\n\
set \"CONSOLE=series-s\"\r\n\
if /i \"%~1\"==\"x\" set \"CONSOLE=series-x\"\r\n\
set \"RUN=%W%\\bvh-runs\\%TS%-mangrove-16gb-%CONSOLE%-play\"\r\n\
set \"VICTORY_STREAMLINE_DIR=%LOCALAPPDATA%\\victory\\sl\"\r\n\
set \"VICTORY_SEED=%~dp0seed.bin\"\r\n\
if /i \"%~2\"==\"rt\" set \"VICTORY_A=1\"\r\n\
if \"%~3\"==\"30\" set \"VICTORY_B=\"\r\n\
for %%a in (%*) do if /i \"%%~a\"==\"fg\" set \"VICTORY_C=1\"\r\n\
rem if /i \"%~2\"==\"nope\" set x\r\n\
\"%EXE%\" run \"%VICTORY_GAME_DIR%\\title_main.exe\" --execute >> \"%RUN%\\victory.log\" 2>&1\r\n";

    #[test]
    fn banner_and_values() {
        assert_eq!(banner_version(SAMPLE), Some("9.9.9-dev.3"));
        assert_eq!(banner_version("x\r\nrem Mangrove 1.2.3: warm"), Some("1.2.3"));
        assert_eq!(banner_version("x\r\nrem Hotline 0.1.0 launcher. Arguments"), Some("0.1.0"));
        assert_eq!(banner_version("x\r\nrem Hotline: no version"), None);
        assert_eq!(banner_version("x\r\nrem other"), None);
        assert_eq!(set_value(SAMPLE, "CONSOLE"), Some("series-s"));
        assert_eq!(set_value(SAMPLE, "VICTORY_A"), None, "conditional lines are not unconditional sets");
        assert_eq!(console_value(SAMPLE, "x"), Some("series-x"));
        assert_eq!(console_value(SAMPLE, "s"), Some("series-s"));
        assert_eq!(console_value(SAMPLE, "z"), None);
        let hotline = "@echo off\r\nrem Hotline 0.1.0 launcher.\r\n\
set \"CONSOLE=series-x\"\r\n\
if /i \"%~1\"==\"s\" set \"CONSOLE=series-s\"\r\n";
        assert_eq!(console_value(hotline, "x"), Some("series-x"));
        assert_eq!(console_value(hotline, "s"), Some("series-s"));
        assert_eq!(run_leaf_suffix(SAMPLE, "series-x").as_deref(), Some("-mangrove-16gb-series-x-play"));
        assert_eq!(title_exe(SAMPLE), Some("title_main.exe"));
    }

    #[test]
    fn expand_paths() {
        let sl = set_value(SAMPLE, "VICTORY_STREAMLINE_DIR").unwrap();
        assert_eq!(
            expand(sl, r"C:\R & D (x86)\play-coolfox", r"C:\R & D (x86)", Some(r"C:\Users\Zoë\AppData\Local")).as_deref(),
            Some(r"C:\Users\Zoë\AppData\Local\victory\sl")
        );
        assert_eq!(expand(sl, r"C:\p", r"C:\", None), None);
        let seed = set_value(SAMPLE, "VICTORY_SEED").unwrap();
        assert_eq!(expand(seed, r"C:\r\play-coolfox\", r"C:\r", None).as_deref(), Some(r"C:\r\play-coolfox\seed.bin"));
        assert_eq!(expand("%W%\\bvh-runs\\cache", r"C:\p", r"C:\r", None).as_deref(), Some(r"C:\r\bvh-runs\cache"));
        assert_eq!(expand("%OTHER%\\x", r"C:\p", r"C:\r", None), None);
    }

    #[test]
    fn words_found() {
        let w = words(SAMPLE);
        assert_eq!(w.positional[1], ["x"]);
        assert_eq!(w.positional[2], ["rt"], "rem lines are skipped");
        assert_eq!(w.positional[3], ["30"]);
        assert_eq!(w.anywhere, ["fg"]);
        assert_eq!(conditional_sets(SAMPLE, "if /i \"%~2\"==\"rt\""), ["set \"VICTORY_A=1\""]);
    }
}
