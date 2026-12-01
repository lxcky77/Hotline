//! Drift guards and safety invariants for the Hotline launcher family
//! (`play-hotline\`) and all shipped hardware presets (`play-hotline\presets\`
//! and `play-coolfox\presets\`).

use mangrove::cmdfile;
use mangrove::flavor::Flavor;
use mangrove::presets::{
    self, DEFAULT_ID, FLAGSHIP_ID, NV8_ID, NV12_ID, NV16_ID, NV24_ID, PRESETS_DIR,
    PSO_EXTRA_WORKERS, RAM16_ID, THIN_THREADS, WIDE_THREADS,
};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

const HOTLINE_PRESETS: [&str; 7] = [
    FLAGSHIP_ID,
    NV24_ID,
    NV16_ID,
    NV12_ID,
    NV8_ID,
    RAM16_ID,
    DEFAULT_ID,
];

/// Variables that NO preset file may ever set: presets are applied AFTER the
/// launcher's `rt` safety lines, so setting either of these in a preset would
/// defeat the ray-tracing safe-copy guard.
const FORBIDDEN_PRESET_VARS: [&str; 2] = ["VICTORY_LATE_WAIT_LISTS", "VICTORY_UNIFIED_BACK"];

const BEGIN: &str = "rem --- settings file from the launcher window";
const END: &str = "rem --- end of the settings file from the launcher window ---";
const ENV_LINE: &str = "set > \"%RUN%\\env.txt\"";

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn hotline_dir() -> PathBuf {
    root().join(Flavor::Hotline.play_dir())
}

fn coolfox_dir() -> PathBuf {
    root().join(Flavor::Mangrove.play_dir())
}

fn read(p: &Path) -> String {
    String::from_utf8_lossy(&std::fs::read(p).unwrap_or_else(|e| panic!("{}: {e}", p.display())))
        .into_owned()
}

fn block(text: &str) -> (usize, Vec<&str>) {
    let lines: Vec<&str> = text.lines().collect();
    let starts: Vec<usize> = (0..lines.len()).filter(|&i| lines[i].starts_with(BEGIN)).collect();
    assert_eq!(starts.len(), 1, "one settings block");
    let s = starts[0];
    let e = s + lines[s..].iter().position(|l| *l == END).expect("end marker");
    (s, lines[s..=e].to_vec())
}

/// CRITICAL SAFETY INVARIANT: Presets are applied AFTER the `rt` safety lines
/// in every launcher. Neither `play-hotline\presets\` nor `play-coolfox\presets\`
/// may ever set `VICTORY_LATE_WAIT_LISTS` or `VICTORY_UNIFIED_BACK`.
#[test]
fn no_preset_sets_late_wait_lists_or_unified_back() {
    for dir in [hotline_dir().join(PRESETS_DIR), coolfox_dir().join(PRESETS_DIR)] {
        let mut count = 0usize;
        for entry in std::fs::read_dir(&dir).unwrap_or_else(|e| panic!("{}: {e}", dir.display())) {
            let path = entry.unwrap().path();
            if path.extension().and_then(|e| e.to_str()) != Some("txt") {
                continue;
            }
            count += 1;
            let id = path.file_stem().unwrap().to_string_lossy();
            let raw = read(&path);
            let parsed = presets::parse(&path.display().to_string(), &id, &raw);
            for setting in &parsed.settings {
                assert!(
                    !FORBIDDEN_PRESET_VARS.contains(&setting.name.as_str()),
                    "SAFETY VIOLATION: {} sets {}={} (presets run after rt safety lines)",
                    path.display(),
                    setting.name,
                    setting.value
                );
            }
        }
        assert!(count > 0, "expected preset files in {}", dir.display());
    }
}

/// All Hotline presets exist, are ASCII, parse with zero skipped lines, and
/// every active `VICTORY_*` variable name exists in `crates/`.
#[test]
fn hotline_presets_parse_cleanly_and_names_exist_in_exe() {
    let mut active_names: Vec<(String, String)> = Vec::new();
    for id in HOTLINE_PRESETS {
        let path = hotline_dir().join(PRESETS_DIR).join(format!("{id}.txt"));
        let bytes = std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        assert!(bytes.is_ascii(), "{id}.txt must be plain ASCII");
        let parsed = presets::parse(&format!("presets\\{id}.txt"), id, &presets::decode(&bytes));
        assert!(parsed.skipped.is_empty(), "{id}.txt has skipped lines: {:?}", parsed.skipped);
        for s in &parsed.settings {
            active_names.push((id.to_string(), s.name.clone()));
        }
    }

    // Verify flagship baseline slots are present.
    let flagship_path = hotline_dir().join(PRESETS_DIR).join(format!("{FLAGSHIP_ID}.txt"));
    let flagship = presets::parse("presets\\rtx4090-13900k.txt", FLAGSHIP_ID, &read(&flagship_path));
    let kv: BTreeMap<&str, &str> =
        flagship.settings.iter().map(|s| (s.name.as_str(), s.value.as_str())).collect();
    for (k, v) in [
        ("VICTORY_DISPLAY_MODE", "2560x1440"),
        ("VICTORY_DLSS_MODE", "quality"),
        ("VICTORY_OWN_CPUS", "hybrid"),
        ("VICTORY_PSO_EXTRA_WORKERS", "8"),
        ("VICTORY_TITLE_PREWARM_COUNT", "3584"),
        ("VICTORY_SKIP_VIEW_ASK", "1"),
        ("VICTORY_CARD_BUFFER_HEAPS", "1"),
        ("VICTORY_TITLE_BUFFER_HEAPS", "1"),
    ] {
        assert_eq!(kv.get(k).copied(), Some(v), "rtx4090-13900k.txt missing {k}={v}");
    }

    // Every active variable name must appear in `crates/`.
    let mut found = vec![false; active_names.len()];
    let mut stack = vec![root().join("crates")];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap().filter_map(|e| e.ok()) {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.extension().is_some_and(|x| x == "rs") {
                let t = read(&p);
                for (i, (_, n)) in active_names.iter().enumerate() {
                    found[i] |= t.contains(&format!("\"{n}\""));
                }
            }
        }
    }
    let missing: Vec<_> = active_names
        .iter()
        .zip(&found)
        .filter(|(_, f)| !**f)
        .map(|(pair, _)| pair)
        .collect();
    assert!(missing.is_empty(), "preset variable not read by the exe: {missing:?}");
}

#[test]
fn hotline_launchers_banner_cache_discord_and_hook() {
    let play = read(&hotline_dir().join(Flavor::Hotline.play_cmd()));
    let warm = read(&hotline_dir().join(Flavor::Hotline.warm_cmd()));
    let mangrove_play = read(&coolfox_dir().join(Flavor::Mangrove.play_cmd()));
    let (_, want_hook) = block(&mangrove_play);

    for (name, text) in [(Flavor::Hotline.play_cmd(), &play), (Flavor::Hotline.warm_cmd(), &warm)] {
        assert_eq!(cmdfile::banner_version(text), Some(Flavor::Hotline.release()), "{name}");
        assert_eq!(
            cmdfile::set_value(text, "VICTORY_CACHE_DIR"),
            Some(r"%W%\bvh-runs\cache-hotline-0.1"),
            "{name}"
        );
        assert_eq!(cmdfile::set_value(text, "VICTORY_GAME_DIR"), Some(r"%W%\game"), "{name}");
        assert_eq!(cmdfile::set_value(text, "EXE"), Some("%~dp0victory.exe"), "{name}");
        assert_eq!(cmdfile::set_value(text, "VICTORY_DLSS"), Some("1"), "{name}");
        // Discord Rich Presence must be OFF by default.
        assert!(
            text.contains("if not defined DISCORD_APP_ID set \"DISCORD_APP_ID=0\""),
            "{name}: Discord must default to 0 (OFF)"
        );
        assert!(
            !text.contains("1576370539780645025"),
            "{name}: must not carry third-party Discord app ID"
        );
        // Settings hook matches Mangrove verbatim (except the comment naming Hotline.exe) and sits right before env.txt with no VICTORY_* after.
        let (at, got_hook) = block(text);
        assert_eq!(
            got_hook[0],
            want_hook[0].replace("(Mangrove.exe)", "(Hotline.exe)"),
            "{name}: settings hook header differs from Play-mangrove.cmd"
        );
        assert_eq!(
            &got_hook[1..],
            &want_hook[1..],
            "{name}: settings hook body differs from Play-mangrove.cmd"
        );
        let lines: Vec<&str> = text.lines().collect();
        let after = at + got_hook.len();
        assert_eq!(lines[after], ENV_LINE, "{name}: hook must sit directly before env.txt");
        assert!(
            lines[after..].iter().all(|l| !l.contains("set \"VICTORY_")),
            "{name}: no VICTORY_* variable may be set after the settings hook"
        );
        // VICTORY_GAME_DIR preserved before wipe and restored after.
        let trimmed: Vec<&str> = text.lines().map(str::trim).collect();
        let keep = trimmed.iter().position(|l| *l == "set \"GAME_IN=%VICTORY_GAME_DIR%\"");
        let wipe = trimmed.iter().position(|l| l.starts_with("for /f \"delims==\" %%v in ('set VICTORY_"));
        let used = trimmed.iter().position(|l| *l == "if defined GAME_IN set \"VICTORY_GAME_DIR=%GAME_IN%\"");
        assert!(keep.is_some() && wipe.is_some() && used.is_some(), "{name}");
        assert!(keep < wipe && wipe < used, "{name}: GAME_IN must be saved before VICTORY_ wipe");
    }

    // Play-hotline console mapping and run folder suffixes.
    assert_eq!(cmdfile::console_value(&play, "x"), Some("series-x"));
    assert_eq!(cmdfile::console_value(&play, "s"), Some("series-s"));
    assert_eq!(cmdfile::run_leaf_suffix(&play, "series-x").as_deref(), Some("-hotline-series-x-play"));
    assert_eq!(cmdfile::run_leaf_suffix(&play, "series-s").as_deref(), Some("-hotline-series-s-play"));
    assert_eq!(cmdfile::title_exe(&play), Some("game_scarlett_master.exe"));

    // Warm-hotline run folder suffix and exit.txt order.
    assert_eq!(cmdfile::run_leaf_suffix(&warm, "").as_deref(), Some("-hotline-warm"));
    let wlines: Vec<&str> = warm.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    let warm_at = wlines.iter().position(|l| l.starts_with("\"%EXE%\" warm --used")).expect("warm line");
    let exit_at = wlines.iter().position(|l| *l == "echo exit %ERRORLEVEL% > \"%RUN%\\exit.txt\"").expect("exit line");
    assert!(warm_at < exit_at);
    assert!(wlines[warm_at + 1..exit_at].iter().all(|l| l.starts_with("echo ")));

    // Wrapper & helper files exist.
    for file in [
        "Play-hotline-sx-rt.cmd",
        "Play-hotline-sx.cmd",
        "Play-hotline-ss.cmd",
        "Get-DLSS.cmd",
        "Get-DLSS.ps1",
        "Report-Log.cmd",
        "Report-Log.ps1",
    ] {
        let p = hotline_dir().join(file);
        assert!(p.is_file(), "missing {}", p.display());
    }
}

/// Run the argument-parsing section of `Play-hotline.cmd` in a scratch batch
/// script (stops before `mkdir`/`robocopy`/`victory.exe`, NEVER launches the
/// game) and return the resulting `CONSOLE`, `RT_ON`, and `VICTORY_*` vars.
fn eval_hotline_args(name: &str, args: &[&str]) -> BTreeMap<String, String> {
    let text = read(&hotline_dir().join(Flavor::Hotline.play_cmd()));
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("hotline-args").join(name);
    std::fs::create_dir_all(&dir).unwrap();
    let mut bat = String::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed == ENV_LINE {
            break;
        }
        // Skip side-effect lines (timestamp PowerShell, mkdir, robocopy, allow-list echo).
        if trimmed.starts_with("for /f %%t in ('powershell")
            || trimmed.starts_with("mkdir ")
            || trimmed.starts_with("robocopy ")
            || trimmed.starts_with("echo # write_memory")
        {
            continue;
        }
        bat.push_str(line);
        bat.push_str("\r\n");
    }
    bat.push_str("echo ---ENV---\r\nset CONSOLE\r\nset RT_ON\r\nset VICTORY_ 2>nul\r\n");
    let path = dir.join("eval.cmd");
    std::fs::write(&path, bat).unwrap();
    let out = Command::new("cmd")
        .arg("/d")
        .arg("/c")
        .arg(&path)
        .args(args)
        .env_remove("MANGROVE_SETTINGS_FILE")
        .env_remove("VICTORY_DISCORD_APP_ID")
        .env_remove("VICTORY_GAME_DIR")
        .current_dir(&dir)
        .output()
        .expect("cmd");
    let stdout = String::from_utf8_lossy(&out.stdout).replace("\r\n", "\n");
    let (_, rest) = stdout.split_once("---ENV---\n").unwrap_or_else(|| panic!("{name}: {stdout}"));
    let mut vars = BTreeMap::new();
    for l in rest.lines() {
        if let Some((k, v)) = l.split_once('=') {
            vars.insert(k.to_string(), v.to_string());
        }
    }
    vars
}

#[test]
fn hotline_argument_matrix_and_rt_safety() {
    // Default (no args): Series X + RT ON + safe copy + Discord OFF.
    let def = eval_hotline_args("default", &[]);
    assert_eq!(def.get("CONSOLE").map(String::as_str), Some("series-x"));
    assert_eq!(def.get("VICTORY_BVH_BUILDER").map(String::as_str), Some("1"));
    assert_eq!(def.get("VICTORY_REFLECTION"), None);
    assert_eq!(def.get("VICTORY_UNIFIED_BACK").map(String::as_str), Some("0"));
    assert_eq!(def.get("VICTORY_LATE_WAIT_LISTS").map(String::as_str), Some("32"));
    assert_eq!(def.get("VICTORY_DISCORD_APP_ID").map(String::as_str), Some("0"));
    assert_eq!(def.get("VICTORY_FRAME_UNCAP").map(String::as_str), Some("max"));
    assert_eq!(def.get("VICTORY_FRAMEGEN"), None);

    // RT beats fastcopy.
    let rt_fast = eval_hotline_args("rt-fastcopy", &["x", "rt", "-", "-", "fastcopy"]);
    assert_eq!(rt_fast.get("VICTORY_BVH_BUILDER").map(String::as_str), Some("1"));
    assert_eq!(rt_fast.get("VICTORY_UNIFIED_BACK").map(String::as_str), Some("0"));
    assert_eq!(rt_fast.get("VICTORY_LATE_WAIT_LISTS").map(String::as_str), Some("32"));

    // Raster turns RT off.
    let raster = eval_hotline_args("x-raster", &["x", "raster"]);
    assert_eq!(raster.get("CONSOLE").map(String::as_str), Some("series-x"));
    assert_eq!(raster.get("VICTORY_BVH_BUILDER"), None);
    assert_eq!(raster.get("VICTORY_REFLECTION").map(String::as_str), Some("miss"));
    assert_eq!(raster.get("VICTORY_UNIFIED_BACK").map(String::as_str), Some("0"));
    assert_eq!(raster.get("VICTORY_LATE_WAIT_LISTS").map(String::as_str), Some("32"));

    // GUI window call with Series S + RT off (`s - - -`).
    let gui_s = eval_hotline_args("gui-s", &["s", "-", "-", "-"]);
    assert_eq!(gui_s.get("CONSOLE").map(String::as_str), Some("series-s"));
    assert_eq!(gui_s.get("VICTORY_BVH_BUILDER"), None);
    assert_eq!(gui_s.get("VICTORY_REFLECTION").map(String::as_str), Some("miss"));
    assert_eq!(gui_s.get("VICTORY_CARD_ROOM_FOR_TARGETS_MB").map(String::as_str), Some("1536"));

    // Fastcopy works in raster mode, and `safe` overrides it back to safe pair.
    let fast = eval_hotline_args("raster-fastcopy", &["x", "raster", "-", "-", "fastcopy"]);
    assert_eq!(fast.get("VICTORY_UNIFIED_BACK").map(String::as_str), Some("1"));
    assert_eq!(fast.get("VICTORY_LATE_WAIT_LISTS").map(String::as_str), Some("256"));

    let safe = eval_hotline_args("raster-fastcopy-safe", &["x", "raster", "-", "-", "fastcopy", "safe"]);
    assert_eq!(safe.get("VICTORY_UNIFIED_BACK").map(String::as_str), Some("0"));
    assert_eq!(safe.get("VICTORY_LATE_WAIT_LISTS").map(String::as_str), Some("32"));

    // 30 fps cap + auto + fg.
    let cap_fg = eval_hotline_args("s-rt-30-auto-fg", &["s", "rt", "30", "auto", "fg"]);
    assert_eq!(cap_fg.get("CONSOLE").map(String::as_str), Some("series-s"));
    assert_eq!(cap_fg.get("VICTORY_BVH_BUILDER").map(String::as_str), Some("1"));
    assert_eq!(cap_fg.get("VICTORY_FRAME_UNCAP"), None);
    assert!(cap_fg.contains_key("VICTORY_KEYS"));
    assert_eq!(cap_fg.get("VICTORY_FRAMEGEN").map(String::as_str), Some("1"));
}

/// Thread lines in `Play-hotline.cmd` and `Warm-hotline.cmd` match the window's
/// `presets::thread_settings` rule.
#[test]
fn hotline_thread_counts_match_window() {
    const MARKS: [&str; 7] = [WIDE_THREADS, PSO_EXTRA_WORKERS, THIN_THREADS, "\"WT=", "%WT%", "\"TT=", "%TT%"];
    let counts: Vec<u32> = vec![1, 4, 8, 12, 16, 24, 32, 64];
    for f in [Flavor::Hotline.play_cmd(), Flavor::Hotline.warm_cmd()] {
        let text = read(&hotline_dir().join(f));
        let lines: Vec<&str> = text
            .lines()
            .map(str::trim)
            .filter(|l| !l.starts_with("rem ") && MARKS.iter().any(|m| l.contains(m)))
            .collect();
        assert_eq!(lines.len(), 11, "{f}: {lines:?}");
        let mut bat = String::from("@echo off\r\nsetlocal\r\n");
        bat.push_str(&format!(
            "for %%n in ({}) do call :one %%n\r\nexit /b 0\r\n:one\r\nsetlocal\r\nset \"NP=%1\"\r\n",
            counts.iter().map(u32::to_string).collect::<Vec<_>>().join(" ")
        ));
        for n in [WIDE_THREADS, PSO_EXTRA_WORKERS, THIN_THREADS, "WT", "TT"] {
            bat.push_str(&format!("set \"{n}=\"\r\n"));
        }
        for l in &lines {
            bat.push_str(&l.replace("%NUMBER_OF_PROCESSORS%", "%NP%"));
            bat.push_str("\r\n");
        }
        bat.push_str(&format!(
            "echo %1 %{WIDE_THREADS}% %{PSO_EXTRA_WORKERS}% %{THIN_THREADS}%\r\nendlocal\r\nexit /b 0\r\n"
        ));
        let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("hotline-threads").join(f);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("run.cmd");
        std::fs::write(&path, bat).unwrap();
        let out = Command::new("cmd").arg("/d").arg("/c").arg(&path).current_dir(&dir).output().expect("cmd");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let got: Vec<&str> = stdout.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
        assert_eq!(got.len(), counts.len(), "{f}: {stdout}");
        for (line, &n) in got.iter().zip(&counts) {
            let want: Vec<String> = std::iter::once(n.to_string())
                .chain(presets::thread_settings(n).into_iter().map(|(_, v)| v.to_string()))
                .collect();
            assert_eq!(line.split(' ').collect::<Vec<_>>(), want, "{f}: {n} threads");
        }
    }
}
