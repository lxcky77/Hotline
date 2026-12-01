//! The index against the golden tables taken before it, and the sources
//! against the index.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use super::*;

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// A golden table (`tests/golden/switches/`): its rows' tab-separated
/// fields, comment lines left out.
fn golden(name: &str) -> Vec<Vec<String>> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden/switches").join(name);
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    text.lines().filter(|l| !l.starts_with('#') && !l.is_empty()).map(|l| l.split('\t').map(str::to_string).collect()).collect()
}

/// The golden switches keep their places, in the menu's table and the
/// control port's order: the index restricted to them is the golden order,
/// any other switch comes after them; each keeps its variable and choices.
#[test]
fn every_switch_keeps_its_name_variable_choices_and_place() {
    let table = golden("menu-table.txt");
    assert_eq!(table.len(), 107, "the golden table: 107 switches before the index");
    let names: Vec<&str> = crate::host::modmenu::SWITCHES.iter().map(|s| s.name).collect();
    for (i, row) in table.iter().enumerate() {
        let s = &crate::host::modmenu::SWITCHES[i];
        assert_eq!((i.to_string().as_str(), s.name), (row[0].as_str(), row[1].as_str()), "place {i}");
        assert_eq!(s.var, row[2], "{}: variable", s.name);
        assert_eq!(s.choices.join(","), row[3], "{}: choices", s.name);
        assert_eq!(s.entry.name(), s.name);
        // Shown or not at launch: the same rule (this process has no
        // clock addresses and no capture folder, as the golden one had not).
        assert_eq!(s.entry.shown().to_string(), row[4], "{}: shown", s.name);
    }
    // A switch not in the golden table comes after all of them, by name.
    let new: Vec<&str> = names[table.len()..].to_vec();
    let mut sorted = new.clone();
    sorted.sort_unstable();
    assert_eq!(new, sorted, "switches after the frozen ones are by name");
    let unique: BTreeSet<&str> = names.iter().copied().collect();
    assert_eq!(unique.len(), names.len(), "a name once");
}

/// `crate::perf::ALL` (the menu's Advanced page, the frame line,
/// `get_stats`) keeps its order, names, variables, choices (the first: the
/// default) and text.
#[test]
fn the_perf_registry_keeps_its_order_and_its_switches() {
    let table = golden("perf-registry.txt");
    assert_eq!(table.len(), 87);
    for (i, row) in table.iter().enumerate() {
        let l = crate::perf::ALL[i];
        assert_eq!((l.name, l.var), (row[1].as_str(), row[2].as_str()), "place {i}");
        assert_eq!(l.choices.join(","), row[3], "{}", l.name);
        assert_eq!(l.what, row[4], "{}", l.name);
        // At launch (nothing set in a test process): the first choice.
        assert_eq!(l.choices[0], row[5], "{}: default", l.name);
    }
    let new: Vec<&str> = crate::perf::ALL[table.len()..].iter().map(|l| l.name).collect();
    let mut sorted = new.clone();
    sorted.sort_unstable();
    assert_eq!(new, sorted);
    // The frame line's names, in order, as before.
    let line = &std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden/switches/frame-line.txt")).unwrap();
    let before: Vec<&str> = line.lines().next().unwrap().split(' ').filter_map(|w| w.split_once('=').map(|(n, _)| n)).collect();
    let now: Vec<&str> = crate::perf::ALL.iter().map(|l| l.name).take(before.len()).collect();
    assert_eq!(now, before);
}

/// The control port lists the same switches, in the same order, with the
/// same variables, choices on offer and live flags (values change with
/// other tests of this process: the defaults are held below).
#[test]
fn the_port_lists_what_it_listed() {
    let table = golden("port-list.txt");
    let reply = crate::host::modmenu::control::handle(r#"{"id":1,"cmd":"list_switches"}"#);
    let parsed = crate::host::modmenu::json::parse(&reply).unwrap();
    let Some(crate::host::modmenu::json::Value::Arr(list)) = parsed.get("result") else { panic!("{reply}") };
    use crate::host::modmenu::json::Value;
    for (i, row) in table.iter().enumerate() {
        let item = &list[i];
        let text = |k: &str| item.get(k).and_then(Value::as_str).unwrap_or("?").to_string();
        let choices = match item.get("choices") {
            Some(Value::Arr(c)) => c.iter().map(|v| v.as_str().unwrap_or("?")).collect::<Vec<_>>().join(","),
            _ => "?".into(),
        };
        let live = matches!(item.get("live"), Some(Value::Bool(true)));
        assert_eq!([text("name"), text("var"), choices, live.to_string()], [&row[1], &row[2], &row[4], &row[5]].map(String::clone), "place {i}");
    }
}

/// The declared default is what the switch shows at launch with nothing
/// set (the golden table's value at launch, taken alone in a fresh
/// process): the same choice, or for a switch whose value at launch is
/// none of its choices (not ready, not running, the title's own), a
/// default that is a choice or none.
#[test]
fn defaults_are_the_values_at_launch() {
    for row in golden("menu-table.txt") {
        let e = find(&row[1]).unwrap();
        let at_launch = &row[5];
        let choices = e.choices();
        match crate::host::modmenu::choice_index(at_launch, choices) {
            Some(i) => assert_eq!(e.default(), choices[i], "{}: launched as {at_launch:?}", e.name()),
            None => assert!(e.default().is_empty() || choices.contains(&e.default()), "{}: {:?}", e.name(), e.default()),
        }
    }
    // The menu's own reading of an empty launch, where it has one.
    let unset = crate::host::modmenu::Settings::from_vars(|_| None);
    let by = |name: &str| find(name).unwrap().default().to_string();
    assert_eq!(by("late_wait_lists"), unset.lists.to_string());
    assert_eq!(by("guard_tells_textures"), u8::from(unset.tells).to_string());
    assert_eq!(by("bvh_no_hit"), u8::from(unset.no_hit).to_string());
    assert_eq!(by("refresh_waits_writers"), u8::from(unset.waits_writers).to_string());
    assert_eq!(by("cascade_alpha"), if unset.cascade_skip { "skip" } else { "run" });
    assert_eq!(by("water_inscatter"), if unset.water_null { "null" } else { "title" });
    assert_eq!(by("water_scatter"), if unset.scatter_null { "null" } else { "title" });
}

/// `list_registry`: every switch of the index with its default and what it
/// does, and this crate's launch variables.
#[test]
fn the_port_lists_the_registry() {
    use crate::host::modmenu::json::Value;
    let reply = crate::host::modmenu::control::handle(r#"{"id":1,"cmd":"list_registry"}"#);
    let parsed = crate::host::modmenu::json::parse(&reply).unwrap();
    let result = parsed.get("result").unwrap_or_else(|| panic!("{reply}"));
    let Some(Value::Arr(switches)) = result.get("switches") else { panic!("{reply}") };
    assert_eq!(switches.len(), PORT.len());
    let text = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).unwrap_or("?").to_string();
    for (item, e) in switches.iter().zip(PORT.iter()) {
        assert_eq!([text(item, "name"), text(item, "default"), text(item, "what")], [e.name(), e.default(), e.what()].map(str::to_string));
    }
    let frame_cap = switches.iter().find(|s| text(s, "name") == "frame_cap").unwrap();
    assert!(!text(frame_cap, "when").is_empty());
    let Some(Value::Arr(launch)) = result.get("launch") else { panic!("{reply}") };
    assert_eq!(launch.len(), LAUNCH.len());
    let menu = launch.iter().find(|l| text(l, "var") == "VICTORY_MOD_MENU").expect("VICTORY_MOD_MENU declared");
    assert_eq!(text(menu, "file"), "host/modmenu.rs");
    assert_eq!(menu.get("value"), Some(&Value::Null), "not set in tests");
}

/// What a name that is not a switch is told names every switch.
#[test]
fn an_unknown_switch_is_told_every_name() {
    let told = crate::host::modmenu::parse_change("nothing_such", "1").unwrap_err();
    for e in PORT.iter() {
        assert!(told.contains(e.name()), "{}", e.name());
    }
    assert_eq!(crate::host::modmenu::set_switch("nothing_such", "1"), Err(told));
}

/// Without `VICTORY_LATE_WAIT_LISTS_UNLOCK=1` the port offers no lists value
/// above the lock (64 and 512: stale data, a title crash).
#[test]
fn the_lists_row_offers_no_locked_value() {
    let lists = find("late_wait_lists").unwrap();
    if !crate::host::modmenu::lists_unlocked() {
        assert!(lists.offered().iter().all(|v| v.parse::<usize>().unwrap() <= crate::host::modmenu::LISTS_LOCKED_MAX));
        assert!(lists.set("512").is_err() && lists.set("64").is_err());
    }
}

/// This crate's sources, read as the build script reads them.
fn this_crate() -> Vec<(String, scan::Scanned)> {
    scan::scan_crate(&Path::new(env!("CARGO_MANIFEST_DIR")).join("src"))
}

/// How many switches the shipped code of `text` makes, counted without the
/// scanner's reading of a declaration: every `Live::new(`, and every
/// `Custom { .. }` made with `=` outside a `const` (the plain value). A
/// switch made in a form the scanner does not take shows as a difference.
fn made_switches(text: &str) -> (usize, usize) {
    let code = scan::shipped_code(text);
    let lives = code.matches("Live::new(").count();
    let customs = code
        .lines()
        .filter(|l| !l.split_whitespace().any(|w| w == "const"))
        .map(|l| l.split_whitespace().collect::<Vec<_>>().join(" ").matches("= Custom {").count())
        .sum();
    (lives, customs)
}

/// Every declaration in the sources is in the index, and nothing else: the
/// `Live` and `Custom` statics, counted by the scanner and by a plain count
/// of the switches the code makes ([`made_switches`]).
#[test]
fn every_declaration_is_in_the_index() {
    let mut lives = BTreeSet::new();
    let mut customs = BTreeSet::new();
    let (mut made_lives, mut made_customs) = (0, 0);
    let mut launch = BTreeSet::new();
    for (rel, s) in this_crate() {
        assert!(s.errors.is_empty(), "src/{rel}: {:?}", s.errors);
        for d in &s.decls {
            match d.kind {
                scan::Kind::Live => assert!(lives.insert(d.name.clone()), "{}", d.name),
                scan::Kind::Custom => assert!(customs.insert(d.name.clone()), "{}", d.name),
                scan::Kind::Launch => assert!(launch.insert(d.var.clone()), "{}", d.var),
            }
        }
        let text = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("src").join(&rel)).unwrap();
        let (l, c) = made_switches(&text);
        made_lives += l;
        made_customs += c;
    }
    let all: BTreeSet<String> = crate::perf::ALL.iter().map(|l| l.name.to_string()).collect();
    assert_eq!(all, lives, "crate::perf::ALL is every Live static");
    assert_eq!(made_lives, crate::perf::ALL.len(), "every `Live::new(` is in the index");
    assert_eq!(made_customs, customs.len(), "every `Custom {{ .. }}` is in the index");
    let port: BTreeSet<String> = PORT.iter().map(|e| e.name().to_string()).collect();
    assert_eq!(port, lives.union(&customs).cloned().collect(), "PORT is every Live and Custom static");
    assert_eq!(PORT.len(), lives.len() + customs.len());
    let declared: BTreeSet<String> = LAUNCH.iter().map(|l| l.var.to_string()).collect();
    assert_eq!(declared, launch);
    for pair in LAUNCH.windows(2) {
        assert!(pair[0].var < pair[1].var, "LAUNCH by name");
    }
}

/// Every crate's sources: (crate, file under src, what was read).
fn workspace() -> Vec<(String, String, scan::Scanned)> {
    let mut out = Vec::new();
    for group in ["crates", "apps"] {
        let mut dirs: Vec<PathBuf> = std::fs::read_dir(root().join(group)).unwrap().flatten().map(|e| e.path()).collect();
        dirs.sort();
        for dir in dirs {
            let name = dir.file_name().unwrap().to_string_lossy().into_owned();
            for (rel, s) in scan::scan_crate(&dir.join("src")) {
                out.push((name.clone(), rel, s));
            }
        }
    }
    out
}

/// The `VICTORY_*` names read without a declaration that are let be, for
/// now, and the most there may be. The list may only shrink: declare a
/// variable (`victory_core::launch_var!` beside its read) and take it off.
const UNREGISTERED: &str = "docs/switches-unregistered.txt";
const MOST_UNREGISTERED: usize = 463;

fn unregistered() -> BTreeSet<String> {
    let text = std::fs::read_to_string(root().join(UNREGISTERED)).unwrap_or_else(|e| panic!("{UNREGISTERED}: {e}"));
    text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')).map(str::to_string).collect()
}

/// Every `VICTORY_*` name a crate reads (a whole string literal outside
/// tests and comments) is declared, as a live switch's variable or with
/// `victory_core::launch_var!`, or is on the list of those let be. No crate
/// keeps a hand-made switch table, and the menu's own parsing names no
/// switch the index does not have.
#[test]
fn every_victory_variable_read_is_declared() {
    let files = workspace();
    let mut declared: BTreeMap<String, String> = BTreeMap::new();
    let mut reads: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut problems = Vec::new();
    for (krate, rel, s) in &files {
        for e in &s.errors {
            problems.push(format!("{krate}/src/{rel}: {e}"));
        }
        for line in &s.old_tables {
            problems.push(format!("{krate}/src/{rel}:{line}: a hand-kept switch table; the index (crate::switches) is written from the declarations"));
        }
        for d in &s.decls {
            if let Some(other) = declared.insert(d.var.clone(), format!("{krate}/src/{rel}:{}", d.line))
                && d.var.starts_with("VICTORY_")
            {
                problems.push(format!("{} is declared twice: {other} and {krate}/src/{rel}:{}", d.var, d.line));
            }
        }
        for (v, line) in &s.reads {
            reads.entry(v.clone()).or_default().push(format!("{krate}/src/{rel}:{line}"));
        }
    }
    let let_be = unregistered();
    let undeclared: BTreeSet<&String> = reads.keys().filter(|v| !declared.contains_key(*v)).collect();
    for v in &undeclared {
        if !let_be.contains(*v) {
            problems.push(format!(
                "{v} is read ({}) with no declaration: declare it beside its read with \
                 victory_core::launch_var!(\"{v}\", \"<default>\", \"<what it does>\"), or make it a live switch \
                 (a `Live` or `Custom` static, src/switches.rs). If it is a switch's variable already, its static \
                 is in a form the index does not take (every_declaration_is_in_the_index says which)",
                reads[*v].join(", ")
            ));
        }
    }
    let still: Vec<&String> = let_be.iter().filter(|v| undeclared.contains(v)).collect();
    assert!(
        still.len() <= MOST_UNREGISTERED,
        "{} names read with no declaration, at most {MOST_UNREGISTERED}: the list only shrinks",
        still.len()
    );
    for v in &let_be {
        if declared.contains_key(v) {
            problems.push(format!("{v} is declared now: take it off {UNREGISTERED}"));
        }
    }
    // The menu's parsing knows no switch the index lacks.
    let menu = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("src/host/modmenu.rs")).unwrap();
    for name in parse_change_arms(&menu) {
        if find(&name).is_none() {
            problems.push(format!(
                "parse_change takes {name:?}, which the index does not have: declare it (a `Custom` static, \
                 src/host/modmenu/wired.rs), else neither the port nor the menu's table will show it"
            ));
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

/// The switch names of `parse_change`'s `match name` (its arms at the first
/// arm's indentation).
fn parse_change_arms(text: &str) -> Vec<String> {
    let (code, lits) = scan::lex(text);
    let code_text = String::from_utf8_lossy(&code).into_owned();
    let start = code_text.find("fn parse_change(").expect("parse_change");
    let end = scan::item_end(&code, start);
    let body_from = code_text[start..end].find("match name {").map(|p| start + p).expect("match name");
    let line_start = |at: usize| code_text[..at].rfind('\n').map_or(0, |n| n + 1);
    let arms: Vec<&scan::Lit> = lits
        .iter()
        .filter(|l| l.at > body_from && l.at < end)
        .filter(|l| code_text[l.at..].split_once('\n').is_some_and(|(rest, _)| rest.contains("=>")))
        .collect();
    let indent = |l: &scan::Lit| l.at - line_start(l.at);
    let Some(first) = arms.first() else { return Vec::new() };
    let want = indent(first);
    arms.iter().filter(|l| indent(l) == want && code_text[line_start(l.at)..l.at].trim().is_empty()).map(|l| l.text.clone()).collect()
}

#[test]
fn the_parse_arms_are_found() {
    let arms = parse_change_arms(&std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("src/host/modmenu.rs")).unwrap());
    assert_eq!(arms.len(), 20, "{arms:?}");
    assert_eq!(arms[0], "late_wait_lists");
    assert!(arms.contains(&"mesh_yz_old_only".to_string()) && !arms.contains(&"launch".to_string()), "{arms:?}");
}

/// The `VICTORY_*` names a launch file sets, by the file's kind: a `.cmd`
/// launcher's `set "VICTORY_..."`, a preset's `VICTORY_NAME=VALUE` lines
/// (`presets\*.txt` beside the launchers, applied through the launcher's
/// settings file), a preset's commented-out line included: the preset tells the user
/// to take its `# ` away.
fn launcher_sets(path: &Path, text: &str) -> Vec<String> {
    let name_of = |s: &str| -> String { s.chars().take_while(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || *c == '_').collect() };
    let mut out = Vec::new();
    if path.extension().is_some_and(|e| e == "cmd") {
        for line in text.lines() {
            let mut rest = line;
            while let Some(p) = rest.find("set \"VICTORY_") {
                out.push(name_of(&rest[p + 5..]));
                rest = &rest[p + 5..];
            }
        }
    } else {
        for line in text.lines() {
            let line = line.trim().trim_start_matches('#').trim_start();
            if line.starts_with("VICTORY_") && line[name_of(line).len()..].starts_with('=') {
                out.push(name_of(line));
            }
        }
    }
    out
}

#[test]
fn launch_files_are_read_by_kind() {
    let cmd = launcher_sets(Path::new("a.cmd"), "if not defined VICTORY_RELAY set \"VICTORY_RELAY=2\"\nset \"X=1\"\n");
    assert_eq!(cmd, ["VICTORY_RELAY"]);
    let preset = launcher_sets(Path::new("p.txt"), "# 8 GB card\nVICTORY_CARD_BUFFERS_MB=1024\n# console: s\n# VICTORY_WINDOWS_BAR_MB=3072\n# VICTORY_ alone\n");
    assert_eq!(preset, ["VICTORY_CARD_BUFFERS_MB", "VICTORY_WINDOWS_BAR_MB"]);
}

/// Every variable a launch file sets is declared: the launchers in
/// `play-coolfox` and `play-hotline` (`*.cmd`), their presets
/// (`presets\*.txt`) and the root launcher (`Play-VIctory.cmd`). But three, read only where a declaration
/// cannot go: the shader translator's crate and `shader_cache.rs` key every
/// cached translation (their sources are hashed), so a line there would
/// start every user's cache again.
#[test]
fn the_launchers_set_only_declared_variables() {
    const LET_BE: [&str; 3] = ["VICTORY_LDS_BOUNDS", "VICTORY_LDS_LOOP_ATOMICS", "VICTORY_WAVE_WIDE_ONLY"];
    let mut declared = BTreeSet::new();
    for (_, _, s) in workspace() {
        declared.extend(s.decls.iter().map(|d| d.var.clone()));
    }
    let mut files: Vec<PathBuf> = vec![root().join("Play-VIctory.cmd")];
    for (dir, ext) in [
        ("play-coolfox", "cmd"),
        ("play-coolfox/presets", "txt"),
        ("play-hotline", "cmd"),
        ("play-hotline/presets", "txt"),
    ] {
        for entry in std::fs::read_dir(root().join(dir)).unwrap().flatten() {
            if entry.path().extension().is_some_and(|e| e == ext) {
                files.push(entry.path());
            }
        }
    }
    let mut set: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut kinds = BTreeSet::new();
    for path in &files {
        let text = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        let rel = path.strip_prefix(root()).unwrap_or(path).to_string_lossy().replace('\\', "/");
        for name in launcher_sets(path, &text) {
            kinds.insert(rel.rsplit_once('/').map_or("root", |(d, _)| d).to_string());
            set.entry(name).or_default().insert(rel.clone());
        }
    }
    assert_eq!(kinds.len(), 5, "the root launcher, both launcher folders and their presets all read: {kinds:?}");
    let missing: Vec<String> = set
        .iter()
        .filter(|(v, _)| !declared.contains(*v) && !LET_BE.contains(&v.as_str()))
        .map(|(v, at)| format!("{v} ({})", at.iter().cloned().collect::<Vec<_>>().join(", ")))
        .collect();
    assert!(missing.is_empty(), "set by a launcher with no declaration:\n{}", missing.join("\n"));
    assert!(set.len() > 100, "{} variables read from the launchers", set.len());
    let let_be = unregistered();
    for v in LET_BE {
        assert!(set.contains_key(v) && !declared.contains(v) && let_be.contains(v), "{v}");
    }
}

/// The registry as a page (`docs/switches.md` or wherever asked):
/// `VICTORY_SWITCH_DOCS=<file>`; without it nothing is written.
#[test]
fn write_the_switch_docs() {
    let mut launch: Vec<(String, String, String, String)> = Vec::new();
    for (krate, rel, s) in workspace() {
        for d in s.decls.iter().filter(|d| d.kind == scan::Kind::Launch) {
            launch.push((d.var.clone(), d.default.clone(), d.what.clone(), format!("{krate}/src/{rel}")));
        }
    }
    launch.sort();
    let page = docs(&launch);
    assert!(page.contains("`late_wait_lists`") && page.lines().count() > PORT.len());
    if let Some(path) = std::env::var_os("VICTORY_SWITCH_DOCS") {
        std::fs::write(path, page).unwrap();
    }
}

#[test]
fn the_scanner_reads_declarations_and_reads() {
    let text = r##"
// "VICTORY_IN_A_COMMENT"
/* "VICTORY_IN_A_BLOCK" /* nested */ "VICTORY_STILL_IN_IT" */
pub(crate) static ONE: Live = Live::new(
    "one",
    "VICTORY_ONE",
    &["0", "1"],
    "what",
);
pub(crate) static TWO: Custom = Custom {
    name: "two",
    var: "VICTORY_TWO",
    ..Custom::PLAIN
};
victory_core::launch_var!("VICTORY_THREE", "3", "a \"quoted\" what");
fn f() -> char { let _ = r#"VICTORY_RAW"#; let _ = "x \"VICTORY_ESCAPED\""; '{' }
fn g() { std::env::var("VICTORY_READ").ok(); }
#[cfg(test)]
mod tests {
    static S: Live = Live::new("s", "VICTORY_IN_A_TEST", &["0"], "");
    fn t() { let _ = "VICTORY_IN_A_TEST_TOO"; }
}
#[cfg(test)]
mod golden;
fn h() { let _ = "VICTORY_AFTER_THE_TESTS"; }
"##;
    let s = scan::scan(text);
    assert!(s.errors.is_empty(), "{:?}", s.errors);
    let decls: Vec<(scan::Kind, &str, &str, &str)> =
        s.decls.iter().map(|d| (d.kind, d.ident.as_str(), d.name.as_str(), d.var.as_str())).collect();
    assert_eq!(
        decls,
        [
            (scan::Kind::Live, "ONE", "one", "VICTORY_ONE"),
            (scan::Kind::Custom, "TWO", "two", "VICTORY_TWO"),
            (scan::Kind::Launch, "", "VICTORY_THREE", "VICTORY_THREE"),
        ]
    );
    assert_eq!(s.decls[2].what, r#"a \"quoted\" what"#);
    let reads: Vec<&str> = s.reads.iter().map(|(v, _)| v.as_str()).collect();
    assert_eq!(reads, ["VICTORY_ONE", "VICTORY_TWO", "VICTORY_THREE", "VICTORY_RAW", "VICTORY_READ", "VICTORY_AFTER_THE_TESTS"]);
    assert_eq!(s.test_children, ["golden"]);
    assert_eq!(scan::module_path("host/modmenu/wired.rs"), "crate::host::modmenu::wired");
    assert_eq!(scan::module_path("pipeline/mod.rs"), "crate::pipeline");
    assert_eq!(scan::module_path("lib.rs"), "crate");
    // Not at column 0, or not made directly: said, not guessed.
    let bad = scan::scan("mod inner {\n    pub(crate) static X: Live = Live::new(\"x\", \"VICTORY_X\", &[\"0\"], \"\");\n}\npub(crate) static Y: Live = make();\n");
    assert_eq!(bad.errors.len(), 2, "{:?}", bad.errors);
    let old = scan::scan("pub(crate) static ALL: [&Live; 2] = [&A, &B];\npub(crate) const SWITCHES: [Switch; 1] = [];\n");
    assert_eq!(old.old_tables, [1, 2]);
}

/// A cfg is test code only when it holds only in test builds: an item under
/// `cfg(any(windows, test))` ships in a Windows build, and a module declared
/// under `cfg(all(windows, any(test, feature = "host")))` ships with the
/// feature, so their reads count.
#[test]
fn the_scanner_takes_a_cfg_as_test_only_when_it_needs_test() {
    let text = r##"
#[cfg(any(windows, test))]
const A: &str = "VICTORY_ANY_WINDOWS_TEST";
#[cfg(all(windows, any(test, feature = "host")))]
pub mod host;
#[cfg(all(test, windows))]
const B: &str = "VICTORY_ALL_TEST_WINDOWS";
#[cfg(not(test))]
const C: &str = "VICTORY_NOT_TEST";
#[cfg(any(test, all(test, unix)))]
const D: &str = "VICTORY_ANY_OF_TESTS";
#[cfg(all(feature = "x", not(test)))]
const E: &str = "VICTORY_FEATURE_NOT_TEST";
#[cfg(test)]
mod tests;
#[cfg(all(test, feature = "diagnostics"))]
mod golden;
"##;
    let s = scan::scan(text);
    let reads: Vec<&str> = s.reads.iter().map(|(v, _)| v.as_str()).collect();
    assert_eq!(reads, ["VICTORY_ANY_WINDOWS_TEST", "VICTORY_NOT_TEST", "VICTORY_FEATURE_NOT_TEST"]);
    assert_eq!(s.test_children, ["tests", "golden"]);
}

/// A switch whose type is written with its path is a declaration like any
/// other, and the plain count of what the code makes sees it too.
#[test]
fn the_scanner_takes_a_switch_type_with_its_path() {
    let text = "pub(crate) static ONE: crate::perf::Live = Live::new(\"one\", \"VICTORY_ONE\", &[\"0\"], \"\");\n\
                pub(crate) static TWO: perf::Live = Live::new(\"two\", \"VICTORY_TWO\", &[\"0\"], \"\");\n\
                pub(crate) static THREE: crate::switches::Custom = Custom { name: \"three\", var: \"(none)\", ..Custom::PLAIN };\n\
                pub(crate) const PLAIN: Custom = Custom { name: \"\", var: \"\" };\n\
                static NOT: Option<Live> = None;\n";
    let s = scan::scan(text);
    assert!(s.errors.is_empty(), "{:?}", s.errors);
    let decls: Vec<(scan::Kind, &str, &str)> = s.decls.iter().map(|d| (d.kind, d.ident.as_str(), d.var.as_str())).collect();
    assert_eq!(
        decls,
        [(scan::Kind::Live, "ONE", "VICTORY_ONE"), (scan::Kind::Live, "TWO", "VICTORY_TWO"), (scan::Kind::Custom, "THREE", "(none)")]
    );
    assert_eq!(made_switches(text), (2, 1));
    let bad = scan::scan("pub(crate) static X: crate::perf::Live = make();\n");
    assert_eq!(bad.errors.len(), 1, "{:?}", bad.errors);
}

/// Only the old tables stop the build: a `static` or `const` named `ALL` or
/// `SWITCHES` of their types, not any array of switches.
#[test]
fn the_scanner_takes_only_the_old_tables_for_old_tables() {
    let text = "fn f() { let pair: [&Live; 2] = [&A, &B]; }\n\
                static PAIR: [&Live; 2] = [&A, &B];\n\
                fn g(x: [Switch; 2]) {}\n\
                pub(crate) static ALL: [&crate::perf::Live; 2] = [&A, &B];\n\
                const SWITCHES: [Switch; 1] = [];\n";
    assert_eq!(scan::scan(text).old_tables, [4, 5]);
}

/// The frozen order: a missing file or an empty section stops the build
/// (`build.rs`), and the real file has both sections.
#[test]
fn the_frozen_order_must_be_there() {
    let here = Path::new(env!("CARGO_MANIFEST_DIR"));
    assert!(scan::read_order(&here.join("no-such-switch-order.txt")).is_err());
    let (port, perf) = scan::read_order(&here.join("switch-order.txt")).unwrap();
    assert_eq!((port.len(), perf.len()), (107, 87));
    let dir = std::env::temp_dir().join(format!("victory-switch-order-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let half = dir.join("switch-order.txt");
    std::fs::write(&half, "[port]\nlate_wait_lists\n[perf]\n").unwrap();
    assert!(scan::read_order(&half).is_err());
    let _ = std::fs::remove_dir_all(&dir);
}

/// What the build says of an old table sends a hand-wired switch's change
/// to where it now lives.
#[test]
fn the_old_table_advice_names_the_hand_wired_switches_home() {
    assert!(scan::OLD_TABLE_ADVICE.contains("src/host/modmenu/wired.rs"));
    assert!(scan::OLD_TABLE_ADVICE.contains("`Live`"));
}
