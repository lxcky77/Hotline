//! The settings file hook: the block each launcher carries, the shipped
//! presets, and the block itself run by cmd.exe from a scratch batch file
//! (only the block: no launcher runs, nothing is started).

use mangrove::choices::{Console, Memory};
use mangrove::presets::{
    self, CARD8_ID, DEFAULT_ID, ENV_FILE, MY_SETTINGS_TEMPLATE, PRESETS_DIR, PSO_EXTRA_WORKERS, RAM16_ID, Setting,
    Source, THIN_THREADS, WIDE_THREADS, check, findstr_patterns,
};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

const LAUNCHERS: [&str; 4] = ["Play-mangrove.cmd", "Play-mangrove-16gb.cmd", "Play-mangrove-sweep.cmd", "Warm-mangrove.cmd"];
const BEGIN: &str = "rem --- settings file from the launcher window";
const END: &str = "rem --- end of the settings file from the launcher window ---";
const ENV_LINE: &str = "set > \"%RUN%\\env.txt\"";

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn play_dir() -> PathBuf {
    root().join("play-coolfox")
}

fn read(p: &Path) -> String {
    String::from_utf8_lossy(&std::fs::read(p).unwrap_or_else(|e| panic!("{}: {e}", p.display()))).into_owned()
}

/// The block's lines (first to last, both markers), and where it starts.
fn block(text: &str) -> (usize, Vec<&str>) {
    let lines: Vec<&str> = text.lines().collect();
    let starts: Vec<usize> = (0..lines.len()).filter(|&i| lines[i].starts_with(BEGIN)).collect();
    assert_eq!(starts.len(), 1, "one settings block");
    let s = starts[0];
    let e = s + lines[s..].iter().position(|l| *l == END).expect("end marker");
    (s, lines[s..=e].to_vec())
}

/// The `/c:"..."` strings of a findstr line.
fn patterns(line: &str) -> Vec<&str> {
    line.split("/c:\"").skip(1).map(|r| &r[..r.find('"').unwrap()]).collect()
}

#[test]
fn hook_block_is_the_same_everywhere_and_comes_after_the_defaults() {
    let first = read(&play_dir().join(LAUNCHERS[0]));
    let (_, want) = block(&first);
    let [p1, p2] = findstr_patterns();
    for f in LAUNCHERS {
        let text = read(&play_dir().join(f));
        let lines: Vec<&str> = text.lines().collect();
        let (at, got) = block(&text);
        assert_eq!(got, want, "{f}: the block differs from {}", LAUNCHERS[0]);
        let after = at + got.len();
        assert_eq!(lines[after], ENV_LINE, "{f}: the block sits just before env.txt is written");
        assert!(
            lines[after..].iter().all(|l| !l.contains("set \"VICTORY_")),
            "{f}: a launch variable is set after the block (it must come after every default)"
        );
        let exe = lines.iter().position(|l| l.trim_start().starts_with("\"%EXE%\" ")).expect("exe line");
        assert!(at < exe, "{f}: the block comes before the exe starts");
    }
    // Unset variable = nothing runs: every command line is behind `if defined`.
    for l in &want[1..want.len() - 1] {
        assert!(l.starts_with(&format!("if defined {ENV_FILE} ")), "{l}");
        assert!(!l.contains("set \"VICTORY_"), "the block names no launch variable itself: {l}");
    }
    // The .cmd's filter is the launcher's rule.
    let apply = want.iter().find(|l| l.contains("tokens=1,* delims==")).expect("apply line");
    assert_eq!(patterns(apply), [p1.as_str(), p2.as_str()]);
    assert!(apply.contains(&format!("^< \"%%{ENV_FILE}%%\"")), "the file goes by redirection, its path by name");
    assert!(apply.ends_with("do set \"%%a=%%b\""));
    let count = want.iter().find(|l| l.contains("findstr /r /v /x")).expect("count line");
    assert_eq!(patterns(count), [p1.as_str(), p2.as_str(), "#.*"]);
    assert!(count.contains("\"usebackq eol=# delims=\""), "a line starting with ; is counted too");
}

/// The lines of a launcher that compute its three thread counts from
/// `NUMBER_OF_PROCESSORS` (the helper variables `WT` and `TT` included).
fn thread_lines(text: &str) -> Vec<&str> {
    const MARKS: [&str; 7] = [WIDE_THREADS, PSO_EXTRA_WORKERS, THIN_THREADS, "\"WT=", "%WT%", "\"TT=", "%TT%"];
    text.lines().map(str::trim).filter(|l| !l.starts_with("rem ") && MARKS.iter().any(|m| l.contains(m))).collect()
}

/// Each launcher's own thread lines, run by cmd.exe for many logical
/// processor counts, give exactly the counts the window lists and writes.
/// cmd.exe expands `%NUMBER_OF_PROCESSORS%` to the real count even after a
/// `set` of it (measured on Windows build 26200), so the lines run with it
/// renamed to `%NP%`.
#[test]
fn launchers_compute_the_thread_counts_the_window_shows() {
    let counts: Vec<u32> = vec![1, 2, 3, 4, 5, 6, 7, 8, 11, 12, 13, 15, 16, 20, 23, 24, 25, 28, 31, 32, 33, 48, 64, 128];
    let mut first: Option<Vec<String>> = None;
    for f in LAUNCHERS {
        let text = read(&play_dir().join(f));
        let lines = thread_lines(&text);
        assert_eq!(lines.len(), 11, "{f}: the thread lines changed: {lines:?}");
        let mut bat = String::from("@echo off\r\nsetlocal\r\n");
        bat.push_str(&format!(
            "for %%n in ({}) do call :one %%n\r\nexit /b 0\r\n:one\r\nsetlocal\r\nset \"NP=%1\"\r\n",
            counts.iter().map(u32::to_string).collect::<Vec<_>>().join(" ")
        ));
        for n in [WIDE_THREADS, PSO_EXTRA_WORKERS, THIN_THREADS, "WT", "TT"] {
            bat.push_str(&format!("set \"{n}=\"\r\n"));
        }
        let np = lines.iter().filter(|l| l.contains("%NUMBER_OF_PROCESSORS%")).count();
        assert_eq!(np, 4, "{f}: the lines that read the processor count");
        for l in &lines {
            bat.push_str(&l.replace("%NUMBER_OF_PROCESSORS%", "%NP%"));
            bat.push_str("\r\n");
        }
        bat.push_str(&format!("echo %1 %{WIDE_THREADS}% %{PSO_EXTRA_WORKERS}% %{THIN_THREADS}%\r\nendlocal\r\nexit /b 0\r\n"));
        let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("settings-hook").join("threads").join(f);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("run.cmd");
        std::fs::write(&path, bat).unwrap();
        let out = Command::new("cmd").arg("/d").arg("/c").arg(&path).current_dir(&dir).output().expect("cmd");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let got: Vec<&str> = stdout.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
        assert_eq!(got.len(), counts.len(), "{f}: {stdout}");
        for (line, &n) in got.iter().zip(&counts) {
            let want: Vec<String> =
                std::iter::once(n.to_string()).chain(presets::thread_settings(n).into_iter().map(|(_, v)| v.to_string())).collect();
            assert_eq!(line.split(' ').collect::<Vec<_>>(), want, "{f}: {n} logical processors");
        }
        let owned: Vec<String> = lines.iter().map(|l| l.to_string()).collect();
        match &first {
            None => first = Some(owned),
            Some(want) => assert_eq!(&owned, want, "{f}: the thread lines differ from {}", LAUNCHERS[0]),
        }
    }
    // The wide rule is also the exe's own when the variable is unset.
    let shadow = read(&root().join("crates/victory-gpu/src/shadow.rs"));
    assert!(shadow.contains("(available / 4).clamp(2, 8)"));
}

fn shipped(id: &str) -> presets::SettingsFile {
    let p = play_dir().join(PRESETS_DIR).join(format!("{id}.txt"));
    let bytes = std::fs::read(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()));
    assert!(bytes.is_ascii(), "{id}");
    presets::parse(&format!("presets\\{id}.txt"), id, &presets::decode(&bytes))
}

fn names(f: &presets::SettingsFile) -> Vec<(&str, &str, Option<Console>)> {
    f.settings.iter().map(|s| (s.name.as_str(), s.value.as_str(), s.console)).collect()
}

#[test]
fn shipped_presets() {
    let d = shipped(DEFAULT_ID);
    assert_eq!((d.title.as_str(), d.tested, d.launcher), ("16 GB card (default)", true, Some(Memory::Normal)));
    assert!(d.settings.is_empty() && d.skipped.is_empty(), "the default sets nothing: {d:?}");

    let c = shipped(CARD8_ID);
    assert_eq!((c.title.as_str(), c.tested, c.launcher), ("8 GB card", false, Some(Memory::Card8)));
    assert_eq!(
        names(&c),
        [("VICTORY_CARD_BUFFERS_MB", "1024", None), ("VICTORY_CARD_ROOM_FOR_TARGETS_MB", "1536", Some(Console::S))]
    );
    assert!(c.skipped.is_empty(), "{:?}", c.skipped);

    let r = shipped(RAM16_ID);
    assert_eq!((r.title.as_str(), r.tested, r.launcher), ("16 GB RAM", false, Some(Memory::Ram16)));
    assert_eq!(names(&r), [("VICTORY_OTHER_COUNT", "1", None)]);
    assert!(r.skipped.is_empty(), "{:?}", r.skipped);
    let raw = read(&play_dir().join(PRESETS_DIR).join("16gb-ram.txt"));
    assert!(raw.lines().any(|l| l == "# VICTORY_WINDOWS_BAR_MB=3072"), "the windows-bar line ships commented out");
}

/// Every name the shipped presets, the thread counts and the my-settings
/// examples set is one the exe reads (it appears in its source).
#[test]
fn shipped_names_exist_in_the_exe() {
    let mut want: Vec<String> = Vec::new();
    for id in [DEFAULT_ID, CARD8_ID, RAM16_ID] {
        want.extend(shipped(id).settings.into_iter().map(|s| s.name));
    }
    want.extend(presets::thread_settings(32).into_iter().map(|(n, _)| n.to_string()));
    want.extend(
        MY_SETTINGS_TEMPLATE
            .lines()
            .chain(read(&play_dir().join(PRESETS_DIR).join("16gb-ram.txt")).lines())
            .filter_map(|l| l.strip_prefix("# VICTORY_"))
            .map(|l| format!("VICTORY_{}", l.split('=').next().unwrap())),
    );
    let mut found = vec![false; want.len()];
    let mut stack = vec![root().join("crates")];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap().filter_map(|e| e.ok()) {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.extension().is_some_and(|x| x == "rs") {
                let t = read(&p);
                for (i, n) in want.iter().enumerate() {
                    found[i] |= t.contains(&format!("\"{n}\""));
                }
            }
        }
    }
    let missing: Vec<&String> = want.iter().zip(&found).filter(|(_, f)| !**f).map(|(n, _)| n).collect();
    assert!(missing.is_empty(), "not read by the exe: {missing:?}");
}

// ---- the block run by cmd.exe ----

struct Out {
    vars: BTreeMap<String, String>,
    skipped: Option<u32>,
    said: String,
}

/// Run the block in a scratch batch file with `VICTORY_BEFORE=before` set
/// first; `file` = the settings file (None = the variable unset).
fn run_block(name: &str, file: Option<&Path>) -> Out {
    let text = read(&play_dir().join(LAUNCHERS[0]));
    let (_, lines) = block(&text);
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("settings-hook").join(name);
    std::fs::create_dir_all(&dir).unwrap();
    let mut bat = String::from(
        "@echo off\r\nsetlocal\r\nfor /f \"delims==\" %%v in ('set VICTORY_ 2^>nul') do set \"%%v=\"\r\n\
set \"MANGROVE_SETTINGS_SKIPPED=\"\r\nset \"VICTORY_BEFORE=before\"\r\n",
    );
    for l in lines {
        bat.push_str(l);
        bat.push_str("\r\n");
    }
    bat.push_str("echo ---\r\nset VICTORY_ 2>nul\r\nset MANGROVE_SETTINGS_SKIPPED 2>nul\r\n");
    let path = dir.join("run.cmd");
    std::fs::write(&path, bat).unwrap();
    let mut cmd = Command::new("cmd");
    cmd.arg("/d").arg("/c").arg(&path).current_dir(&dir);
    match file {
        Some(f) => cmd.env(ENV_FILE, f),
        None => cmd.env_remove(ENV_FILE),
    };
    let out = cmd.output().expect("cmd");
    let stdout = String::from_utf8_lossy(&out.stdout).replace("\r\n", "\n");
    let (said, rest) = stdout.split_once("---\n").expect("marker");
    let mut vars = BTreeMap::new();
    let mut skipped = None;
    for l in rest.lines() {
        if let Some((k, v)) = l.split_once('=') {
            if k == "MANGROVE_SETTINGS_SKIPPED" {
                skipped = v.parse().ok();
            } else if k.starts_with("VICTORY_") {
                vars.insert(k.to_string(), v.to_string());
            }
        }
    }
    Out { vars, skipped, said: said.to_string() }
}

/// What the launcher's rule expects from these lines on top of VICTORY_BEFORE.
fn expected(lines: &[&str]) -> (BTreeMap<String, String>, u32) {
    let mut vars = BTreeMap::from([("VICTORY_BEFORE".to_string(), "before".to_string())]);
    let mut skipped = 0;
    for l in lines {
        match check(l) {
            Ok((n, "")) => {
                vars.remove(n);
            }
            Ok((n, v)) => {
                vars.insert(n.to_string(), v.to_string());
            }
            Err(_) if l.is_empty() || l.starts_with('#') => {}
            Err(_) => skipped += 1,
        }
    }
    (vars, skipped)
}

/// A folder name with what breaks careless quoting: space, &, (x86), %, ^, !, non-ASCII.
fn hostile_dir(name: &str) -> PathBuf {
    let d = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("settings-hook")
        .join(name)
        .join("R & D (x86) 100% Zo\u{eb} \u{30b2}\u{30fc}\u{30e0} ^!");
    std::fs::create_dir_all(&d).unwrap();
    d
}

#[test]
fn cmd_applies_exactly_the_lines_the_rule_accepts() {
    let lines = [
        "# a comment",
        "VICTORY_A=1",
        "VICTORY_A=2",
        "VICTORY_B=1.5",
        "VICTORY_C=warn,victory_gpu::shadow=info",
        "VICTORY_E=a-b+c:d,e_f",
        "VICTORY_AA=a=b",
        "VICTORY_BEFORE=",
        "VICTORY_F==x",
        "VICTORY_G=1 5",
        "VICTORY_H=1&echo PWNED>pwned.txt",
        "VICTORY_H2=1|echo PWNED>pwned.txt",
        "VICTORY_I=(x)",
        "VICTORY_J=%PATH%",
        "VICTORY_J2=!PATH!",
        "VICTORY_K=\"q\"",
        "victory_l=1",
        "VICTORY_M =1",
        " VICTORY_N=1",
        "VICTORY_O=1 ",
        "VICTORY_P=a^b",
        "VICTORY_S=a<b",
        "VICTORY_T=Zo\u{eb}",
        "VICTORY_=1",
        "VICTORY_a=1",
        "OTHER_X=1",
        "PATH=x",
        "VICTORY_V=a\\b",
        "VICTORY_W=a;b",
        "VICTORY_X=a*b",
        "VICTORY_Y=a\tb",
        "VICTORY_AB=a$b",
        "VICTORY_AC=a#b",
        "VICTORY_AE=a'b",
        "VICTORY_AF=a/b",
        ";VICTORY_SEMI=1",
        " ",
        "set \"VICTORY_AH=1\"",
        "",
        "#VICTORY_COMMENT=1",
    ];
    let dir = hostile_dir("hostile");
    let file = dir.join("settings.txt");
    std::fs::write(&file, lines.iter().map(|l| format!("{l}\r\n")).collect::<String>()).unwrap();
    let out = run_block("hostile", Some(&file));
    let (vars, skipped) = expected(&lines);
    assert_eq!(out.vars, vars, "said: {}", out.said);
    assert_eq!(out.skipped, Some(skipped));
    assert!(out.said.contains(&format!("{skipped} lines of the launcher's settings file were skipped")), "{}", out.said);
    for d in [&dir, &dir.parent().unwrap().to_path_buf(), &PathBuf::from(env!("CARGO_TARGET_TMPDIR"))] {
        assert!(!d.join("pwned.txt").exists(), "a hostile line ran a command in {}", d.display());
    }
}

#[test]
fn cmd_without_the_variable_changes_nothing() {
    let out = run_block("unset", None);
    assert_eq!(out.vars, BTreeMap::from([("VICTORY_BEFORE".to_string(), "before".to_string())]));
    assert_eq!(out.skipped, None, "not even the counter is set");
    assert!(out.said.trim().is_empty(), "{}", out.said);
}

/// What the block's comment says: a line that ends in LF alone is skipped
/// and counted (findstr's /x needs CR LF), so an LF-only file is skipped
/// whole, but for a last line with no line end, which still applies.
#[test]
fn cmd_skips_lines_that_end_in_lf_alone() {
    let lines = ["# a comment", "VICTORY_A=1", "VICTORY_BEFORE=", "VICTORY_B=2"];
    let dir = hostile_dir("lf-only");
    let before = BTreeMap::from([("VICTORY_BEFORE".to_string(), "before".to_string())]);

    let file = dir.join("lf.txt");
    std::fs::write(&file, lines.iter().map(|l| format!("{l}\n")).collect::<String>()).unwrap();
    let out = run_block("lf-only", Some(&file));
    assert_eq!(out.vars, before, "said: {}", out.said);
    assert_eq!(out.skipped, Some(3), "every setting line counted, the comment not");
    assert!(out.said.contains("3 lines of the launcher's settings file were skipped"), "{}", out.said);

    let file = dir.join("lf-open-end.txt");
    std::fs::write(&file, lines.join("\n")).unwrap();
    let out = run_block("lf-only", Some(&file));
    let mut want = before.clone();
    want.insert("VICTORY_B".into(), "2".into());
    assert_eq!(out.vars, want, "only the last line, which has no line end, applies");
    assert_eq!(out.skipped, Some(2));

    // The same lines with CR LF, as the window writes them: all applied.
    let file = dir.join("crlf.txt");
    std::fs::write(&file, lines.iter().map(|l| format!("{l}\r\n")).collect::<String>()).unwrap();
    let out = run_block("lf-only", Some(&file));
    assert_eq!(out.vars, BTreeMap::from([("VICTORY_A".into(), "1".into()), ("VICTORY_B".into(), "2".into())]));
    assert_eq!(out.skipped, Some(0));
}

#[test]
fn cmd_with_a_missing_file_says_so_and_sets_nothing() {
    let dir = hostile_dir("missing");
    let out = run_block("missing", Some(&dir.join("nope.txt")));
    assert_eq!(out.vars, BTreeMap::from([("VICTORY_BEFORE".to_string(), "before".to_string())]));
    assert_eq!(out.skipped, Some(0));
    assert!(out.said.contains("settings file was not found"), "{}", out.said);
}

/// The file the window writes at PLAY, read by the block: the .cmd ends with
/// exactly the merged list, and nothing is skipped.
#[test]
fn cmd_applies_the_file_the_window_writes() {
    let my = presets::parse(
        "my-settings.txt",
        "my",
        "# mine\r\nVICTORY_THIN_THREADS=4\r\nVICTORY_CARD_BUFFERS_MB=\r\nVICTORY_BAD=1 & calc\r\n# console: x\r\nVICTORY_X_ONLY=1\r\n",
    );
    assert_eq!(my.skipped.len(), 1, "the hostile line never reaches the file");
    let card = shipped(CARD8_ID);
    let ram = shipped(RAM16_ID);
    let threads: Vec<Setting> = presets::thread_settings(12)
        .into_iter()
        .map(|(n, v)| Setting { name: n.into(), value: v.to_string(), console: None })
        .collect();
    let sources = [
        Source { label: format!("preset: {}", card.label()), settings: card.settings.clone() },
        Source { label: format!("preset: {}", ram.label()), settings: ram.settings.clone() },
        Source { label: "this CPU: 12 threads".into(), settings: threads },
        Source { label: "my-settings.txt".into(), settings: my.settings.clone() },
    ];
    for (console, name) in [(Console::S, "file-s"), (Console::X, "file-x")] {
        let m = presets::merge(&sources, console);
        let header = ["Mangrove launcher window: test".to_string(), "This PC: Card\u{2122} & (x86) 100%".to_string()];
        let dir = hostile_dir(name);
        let file = dir.join(presets::APPLIED_FILE);
        // The skipped line's where-and-why goes in as comments, as the window writes it.
        std::fs::write(&file, m.file_text(&header, &presets::skip_comments(&my.skipped))).unwrap();
        let out = run_block(name, Some(&file));
        let mut want = BTreeMap::from([("VICTORY_BEFORE".to_string(), "before".to_string())]);
        for (n, v) in m.lines() {
            if v.is_empty() {
                want.remove(n);
            } else {
                want.insert(n.to_string(), v.to_string());
            }
        }
        assert_eq!(out.vars, want, "{console:?}");
        assert_eq!(out.skipped, Some(0));
        assert_eq!(out.vars.get("VICTORY_THIN_THREADS").map(String::as_str), Some("4"), "my-settings wins");
        assert!(!out.vars.contains_key("VICTORY_CARD_BUFFERS_MB"), "an empty value unsets");
        assert_eq!(out.vars.contains_key("VICTORY_CARD_ROOM_FOR_TARGETS_MB"), console == Console::S);
        assert_eq!(out.vars.contains_key("VICTORY_X_ONLY"), console == Console::X);
        assert_eq!(out.vars.get("VICTORY_OTHER_COUNT").map(String::as_str), Some("1"));
        assert_eq!(out.vars.get("VICTORY_WIDE_THREADS").map(String::as_str), Some("3"));
    }
}

/// "Experimental: skip large copy-back" through the real block: on adds exactly
/// its four variables to what the same file would give without it; off adds none.
#[test]
fn exp_copy_back_sets_exactly_four_variables_and_off_none() {
    let card = shipped(CARD8_ID);
    let sources = [Source { label: format!("preset: {}", card.label()), settings: card.settings.clone() }];
    for (console, name) in [(Console::S, "exp-s"), (Console::X, "exp-x")] {
        let header = ["Mangrove launcher window: test".to_string()];
        let run = |on: bool, rt: bool, fast: bool, tag: &str| {
            let mut m = presets::merge(&sources, console);
            m.skip_copy_back(on, rt, fast, false);
            let dir = hostile_dir(&format!("{name}{tag}"));
            let file = dir.join(presets::APPLIED_FILE);
            std::fs::write(&file, m.file_text(&header, &[])).unwrap();
            let out = run_block(&format!("{name}{tag}"), Some(&file));
            assert_eq!(out.skipped, Some(0));
            out.vars
        };
        let off = run(false, false, false, "-off");
        for (n, _) in presets::EXP_COPY_BACK {
            assert!(!off.contains_key(n), "off sets nothing of it: {n}");
        }
        let on = run(true, false, false, "-on");
        let mut want = off.clone();
        for (n, v) in presets::EXP_COPY_BACK {
            want.insert(n.to_string(), v.to_string());
        }
        assert_eq!(on, want, "{console:?}: on = off plus exactly the four");
        // refused with rt or fast copy: the same environment as off.
        assert_eq!(run(true, true, false, "-rt"), off);
        assert_eq!(run(true, false, true, "-fast"), off);
    }
}
