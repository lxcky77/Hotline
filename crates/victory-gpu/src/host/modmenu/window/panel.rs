//! The menu drawn in the presented frame (`VICTORY_MENU_FRAME=1`): its
//! categories, rows, search, favourites and keys, on the same rows
//! (`window::rows`) and the same actions (`window::run_action`) the window
//! has. Runs on the menu's thread; with the switch off nothing here runs.
//!
//! A page of the window is a page here; the rail's categories are the pages
//! under the window's first one, and Favourites, Changed and Presets.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::io::Write as _;
use std::time::{Duration, Instant};

use super::*;
use crate::host::modmenu::frame::shapes::Icon;
use crate::host::modmenu::frame::{self, Cap, CatItem, Focus, Hint, Panel, Picture, RowKind, Search, Value, View, look};
use crate::host::modmenu::{choice_index, set_switch, switch_value};

use super::hud::{self, HudMode, Numbers};

/// What parts a row's label from its value.
const VALUE_AT: &str = "  \u{b7}  ";
/// How long a message shows, at least; a long one a little longer.
const MESSAGE_FOR: Duration = Duration::from_millis(3500);
const READING_FOR: Duration = Duration::from_millis(40);
/// The list wraps from end to end only when it has at most this many rows.
const WRAPS: usize = 12;
/// Characters of a search at most.
const QUERY_MOST: usize = 40;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Cat {
    Favourites,
    Changed,
    Presets,
    Game,
    Graphics,
    Performance,
    Controls,
    Dev,
}

impl Cat {
    const ALL: [Cat; 8] =
        [Cat::Favourites, Cat::Changed, Cat::Presets, Cat::Game, Cat::Graphics, Cat::Performance, Cat::Controls, Cat::Dev];

    /// The categories of this build: `labelled` (a public build) has no Dev.
    fn shown(labelled: bool) -> Vec<Cat> {
        Cat::ALL.into_iter().filter(|c| *c != Cat::Dev || !labelled).collect()
    }

    pub(super) fn name(self) -> &'static str {
        match self {
            Cat::Favourites => "Favourites",
            Cat::Changed => "Changed",
            Cat::Presets => "Presets",
            Cat::Game => "Game",
            Cat::Graphics => "Graphics",
            Cat::Performance => "Performance",
            Cat::Controls => "Controls",
            Cat::Dev => "Dev",
        }
    }

    /// The window's page it lists (its first page: none of them).
    fn page(self) -> Page {
        match self {
            Cat::Favourites | Cat::Changed => Page::Main,
            Cat::Presets => Page::Presets,
            Cat::Game => Page::Game,
            Cat::Graphics => Page::Graphics,
            Cat::Performance => Page::AdvancedPerformance,
            Cat::Controls => Page::Controls,
            Cat::Dev => Page::Dev,
        }
    }

    /// The category a page belongs to.
    fn of(page: Page) -> Option<Cat> {
        Some(match page {
            Page::Main => return None,
            Page::Graphics => Cat::Graphics,
            Page::Presets => Cat::Presets,
            Page::Performance | Page::AdvancedPerformance => Cat::Performance,
            Page::Dev => Cat::Dev,
            Page::Controls | Page::OnFoot | Page::Vehicle | Page::Binding => Cat::Controls,
            _ => Cat::Game,
        })
    }
}

/// The page a page goes back to (`None`: a category's own).
fn parent(page: Page) -> Option<Page> {
    Some(match page {
        Page::Teleport | Page::World | Page::Garage | Page::DriveTimer | Page::Player => Page::Game,
        Page::SavedSpots | Page::SurpriseDestination => Page::Teleport,
        Page::StockSpawn => Page::Garage,
        Page::Weather => Page::World,
        Page::PlayerOptions | Page::Weapons => Page::Player,
        Page::OnFoot | Page::Vehicle => Page::Controls,
        Page::Binding => controls::layout_page(),
        _ => return None,
    })
}

/// The page's name (`TELEPORT  /  SAVED SPOTS` is Saved spots).
fn page_name(page: Page) -> String {
    let last = page.title().rsplit('/').next().unwrap_or_default().trim();
    let mut chars = last.chars();
    let first: String = chars.next().into_iter().flat_map(char::to_uppercase).collect();
    first + &chars.as_str().to_lowercase()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Zone {
    Rail,
    List,
}

/// A live switch behind a row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Switch {
    name: &'static str,
    /// Its values for off and on, when it has just the two.
    two: Option<(&'static str, &'static str)>,
}

/// A row of the model.
#[derive(Clone, Debug)]
struct Entry {
    kind: RowKind,
    action: Option<Action>,
    /// "Reset all" of the Changed category.
    reset_all: bool,
    label: String,
    value: Value,
    /// Its name in the favourites and pins (none: it can be neither).
    id: Option<String>,
    switch: Option<Switch>,
    /// Why it cannot be used now.
    disabled: Option<String>,
    experimental: bool,
    changed: bool,
    restart: bool,
    tag: Option<&'static str>,
    group: &'static str,
}

impl Entry {
    fn new(kind: RowKind, label: &str) -> Entry {
        Entry {
            kind,
            action: None,
            reset_all: false,
            label: label.to_owned(),
            value: Value::None,
            id: None,
            switch: None,
            disabled: None,
            experimental: false,
            changed: false,
            restart: false,
            tag: None,
            group: "",
        }
    }

    fn focusable(&self) -> bool {
        !matches!(self.kind, RowKind::Head | RowKind::Note)
    }

    /// Left and Right change it.
    fn steps(&self) -> bool {
        self.disabled.is_none() && (self.switch.is_some() || self.flips())
    }

    /// An on/off row whose action flips it.
    fn flips(&self) -> bool {
        matches!(self.action, Some(Action::FrameOverlay | Action::ShowPosition | Action::Mouse(controls::MouseField::Invert | controls::MouseField::Capture)))
    }

    fn value_text(&self) -> String {
        match &self.value {
            Value::None => String::new(),
            Value::Toggle(on) => state(*on).to_owned(),
            Value::Text(t) | Value::Editor(t, _) => t.clone(),
        }
    }
}

/// A value held back until Enter.
#[derive(Clone, Debug)]
struct Armed {
    id: String,
    value: &'static str,
}

struct Message {
    text: String,
    since: Instant,
}

pub(super) struct State {
    cat: Cat,
    zone: Zone,
    idx: usize,
    off: usize,
    query: Option<String>,
    typing: bool,
    armed: Option<Armed>,
    /// The preset whose changes are listed: Enter again applies it.
    preset: Option<Action>,
    /// The last key came from a pad.
    pad: bool,
    caret: bool,
    message: Option<Message>,
    /// Where each page opened from was left: its row and first row.
    back: Vec<(usize, usize)>,
    pub(super) kept: Kept,
    /// The switches' values when the menu began: what "changed" is against.
    /// (The launchers set many switches away from their built-in defaults, and
    /// the menu cannot set some of those values again, 256 lists for one: a
    /// reset goes to what the launch had, never past it.)
    launched: BTreeMap<&'static str, String>,
    pub(super) numbers: Numbers,
    /// A public (labelled) build: no Dev category, and so none of its rows
    /// in the search, Favourites or Changed.
    labelled: bool,
}

impl State {
    /// Whether the plate shows the seat and position: the user's choice, else
    /// not in a public build.
    pub(super) fn show_position(&self) -> bool {
        self.kept.position.unwrap_or(!self.labelled)
    }

    fn new() -> State {
        State {
            cat: Cat::Graphics,
            zone: Zone::Rail,
            idx: 0,
            off: 0,
            query: None,
            typing: false,
            armed: None,
            preset: None,
            pad: false,
            caret: true,
            message: None,
            back: Vec::new(),
            kept: Kept::default(),
            launched: BTreeMap::new(),
            numbers: Numbers::default(),
            labelled: !frame::dev_build(),
        }
    }
}

thread_local! {
    pub(super) static STATE: RefCell<State> = RefCell::new(State::new());
}

// ---------------------------------------------------------------------
// What is kept: favourites, pins, the plate's mode.

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Kept {
    pub(super) favourites: Vec<String>,
    pub(super) pins: Vec<String>,
    pub(super) hud: HudMode,
    /// The user's choice to show the player's seat and position on the plate
    /// (none: the build's own: off in a labelled build).
    pub(super) position: Option<bool>,
}

/// The most of the menu's file that is read.
const KEPT_MOST: u64 = 64 * 1024;

/// Beside the menu's other files.
fn kept_path() -> std::path::PathBuf {
    crate::host::modmenu::settings_path().with_file_name("mod-menu-panel.txt")
}

impl Kept {
    pub(super) fn parse(text: &str) -> Kept {
        let mut kept = Kept::default();
        for line in text.lines() {
            let Some((key, value)) = line.trim().split_once('=') else { continue };
            let value = value.trim().to_owned();
            match key.trim() {
                "favourite" if !value.is_empty() && !kept.favourites.contains(&value) => kept.favourites.push(value),
                "pin" if !value.is_empty() && !kept.pins.contains(&value) => kept.pins.push(value),
                "hud" => kept.hud = HudMode::parse(&value),
                "position" => kept.position = Some(value == "on"),
                _ => {}
            }
        }
        kept
    }

    pub(super) fn text(&self) -> String {
        let mut out = String::new();
        for id in &self.favourites {
            out.push_str(&format!("favourite={id}\n"));
        }
        for id in &self.pins {
            out.push_str(&format!("pin={id}\n"));
        }
        out.push_str(&format!("hud={}\n", self.hud.name()));
        if let Some(on) = self.position {
            out.push_str(if on { "position=on\n" } else { "position=off\n" });
        }
        out
    }

    /// What was kept, from the file's first 64 KiB: the rest is not read.
    fn load(path: &std::path::Path) -> Kept {
        use std::io::Read;
        let Ok(file) = std::fs::File::open(path) else { return Kept::default() };
        let mut bytes = Vec::new();
        if file.take(KEPT_MOST).read_to_end(&mut bytes).is_err() {
            return Kept::default();
        }
        // (A line cut by the cap is a line that does not parse, or a shorter id.)
        let text = String::from_utf8_lossy(&bytes);
        let whole = text.rfind(char::from(10)).map_or(0, |i| i + 1);
        Kept::parse(if bytes.len() as u64 == KEPT_MOST { &text[..whole] } else { &text })
    }

    fn store(&self, path: &std::path::Path) -> Result<(), String> {
        let dir = path.parent().ok_or("no folder for the menu's file")?;
        let mut temp = tempfile::NamedTempFile::new_in(dir).map_err(|e| e.to_string())?;
        temp.write_all(self.text().as_bytes()).map_err(|e| e.to_string())?;
        temp.persist(path).map_err(|e| e.error.to_string())?;
        Ok(())
    }
}

pub(super) fn show_position() -> bool {
    STATE.with_borrow(|s| s.show_position())
}

/// The user's switch "show position": flips what the plate shows, and keeps it.
pub(super) fn toggle_position() {
    STATE.with_borrow_mut(|s| s.kept.position = Some(!s.show_position()));
    store();
}

/// Writes what is kept; a failure is said, the menu goes on.
pub(super) fn store() {
    let kept = STATE.with_borrow(|s| s.kept.clone());
    // (A test's menu keeps nothing on disk.)
    if cfg!(test) {
        return;
    }
    if let Err(e) = kept.store(&kept_path()) {
        tracing::warn!(error = %e, "mod menu: favourites not saved");
        say(&format!("Not saved: {e}"));
    }
}

/// The menu's beginning: what was kept, and the switches as launched.
pub(super) fn begin() {
    STATE.with_borrow_mut(|s| {
        s.kept = Kept::load(&kept_path());
        s.launched = launched_now();
    });
}

fn launched_now() -> BTreeMap<&'static str, String> {
    crate::host::modmenu::SWITCHES.iter().map(|s| (s.name, switch_value(s.name).unwrap_or_default())).collect()
}

// ---------------------------------------------------------------------
// Messages.

/// A message for the status line (`window::status`).
pub(super) fn say(text: &str) {
    STATE.with_borrow_mut(|s| {
        s.message = (!text.trim().is_empty()).then(|| Message { text: text.trim().to_owned(), since: Instant::now() });
    });
}

impl State {
    fn message(&self, now: Instant, prompt: bool) -> Option<String> {
        let m = self.message.as_ref()?;
        let most = MESSAGE_FOR + READING_FOR * m.text.chars().count().saturating_sub(40) as u32;
        (prompt || now.duration_since(m.since) < most).then(|| m.text.clone())
    }
}

// ---------------------------------------------------------------------
// Rows.

/// The switch a row stands for.
fn switch_of(action: Action) -> Option<Switch> {
    use Action::*;
    let two = |name, off, on| Some(Switch { name, two: Some((off, on)) });
    let one = |name| Some(Switch { name, two: None });
    match action {
        Cap => one("frame_cap"),
        Ambient => one("ambient"),
        Framegen => one("framegen"),
        DlssMode => one("dlss_mode"),
        Reflection => one("reflection_miss"),
        Lists => one("late_wait_lists"),
        Batch => one("indirect_batch"),
        Window => one("indirect_window"),
        NoHit => two("bvh_no_hit", "0", "1"),
        Cascade => two("cascade_alpha", "run", "skip"),
        Water => two("water_inscatter", "title", "null"),
        Scatter => two("water_scatter", "title", "null"),
        Tells => two("guard_tells_textures", "0", "1"),
        Waits => two("refresh_waits_writers", "0", "1"),
        Pause => two("pause_log_stats", "0", "1"),
        Perf(i) => {
            let live = crate::perf::ALL.get(i)?;
            let plain: Vec<&str> = live.choices.iter().copied().filter(|c| *c != ALT).collect();
            let flag = plain.len() == 2 && plain.contains(&"0") && plain.contains(&"1");
            Some(Switch { name: live.name, two: flag.then_some(("0", "1")) })
        }
        _ => None,
    }
}

/// The A/B alternation: shown when it is on, never stepped to (the port sets it).
const ALT: &str = "alt";

fn choices_of(switch: Switch) -> Vec<&'static str> {
    if let Some((off, on)) = switch.two {
        return vec![off, on];
    }
    let offered = crate::switches::find(switch.name).map_or(&[] as &[&str], |e| e.offered());
    offered.iter().copied().filter(|c| *c != ALT).collect()
}

/// A value as one of the switch's choices, or its first word.
fn plain_value(name: &str, value: &str) -> String {
    let choices = crate::switches::find(name).map_or(&[] as &[&str], |e| e.choices());
    choice_index(value, choices).map_or_else(|| value.to_owned(), |i| choices[i].to_owned())
}

fn default_of(name: &str) -> &'static str {
    crate::switches::find(name).map_or("", |e| e.default())
}

/// Why a row of `action` labelled `label` cannot be used now.
fn reason(action: Action, label: &str, value: &str) -> Option<String> {
    use Action::*;
    let no = |t: &str| Some(t.to_owned());
    match action {
        Cap if !crate::host::modmenu::cap_live() => no("Locked: the frame cap follows the launcher (an uncapped launch makes it live)."),
        Framegen if !crate::streamline::framegen_live() => no("Not ready. Made ready with VICTORY_DLSS=1 where supported; run Get-DLSS.cmd."),
        DlssMode if value.starts_with("not running") => no("Not running. Start with VICTORY_DLSS=1 to change the mode."),
        Unavailable => no("Capture is off. Turn capture on at launch (a diagnostics build) to dump a frame."),
        GameplayUnavailable(why) => no(why),
        WalletUnavailable => no("Wallet needs the supported build and VICTORY_CONTROL_WRITE=1."),
        ControlsDisabled => no("Enable [controls] in victory.toml to use this page."),
        Rt => None,
        CopyPosition if victory_core::teleport::live_pos().is_none() => no(value),
        _ if label == "Unavailable" => no("Not available for this launch."),
        _ => None,
    }
}

/// Where an Advanced row is listed, from the words of its name (the
/// registry has no groups).
fn bucket(label: &str) -> &'static str {
    let l = label.to_lowercase();
    let any = |words: &[&str]| words.iter().any(|w| l.contains(w));
    if any(&["pipeline", "prewarm", "shader", "dev.21"]) {
        "Pipelines"
    } else if any(&["texture", "refresh", "read-back", "directstorage", "file released"]) {
        "Textures and files"
    } else if any(&["guard", "lock", "fault", "mapping", "protection", "window", "write", "journal", "memory", "heap", "allocation", "page"]) {
        "Guards and memory"
    } else {
        "Lists and copies"
    }
}

fn graphics_group(action: Action) -> (usize, &'static str) {
    match action {
        Action::Framegen => (0, "Frame generation"),
        Action::DlssMode => (1, "Frame generation"),
        Action::Ambient => (2, "Lighting"),
        Action::Reflection => (3, "Lighting"),
        Action::NoHit => (4, "Lighting"),
        Action::Cascade => (5, "Shadows and water"),
        Action::Water => (6, "Shadows and water"),
        Action::Scatter => (7, "Shadows and water"),
        _ => (8, "Other"),
    }
}

/// A row that is no switch, by its page and its label: the same across
/// builds as long as the user reads the same words (an action's `Debug`
/// name is the code's, and drifts).
fn row_id(page: Page, label: &str) -> String {
    let words: String = label.chars().map(|c| if c.is_alphanumeric() { c.to_ascii_lowercase() } else { '_' }).collect();
    format!("row:{}:{}", Cat::of(page).map_or("", Cat::name).to_lowercase(), words.trim_matches('_'))
}

impl State {
    /// A row of the window's as a row here.
    fn entry(&self, hwnd: HWND, page: Page, action: Action, text: &str) -> Entry {
        use Action::*;
        let mut e = Entry::new(RowKind::Plain, text);
        e.action = Some(action);
        if action == PerfWarning {
            e.kind = RowKind::Note;
            return e;
        }
        let (label, value) = match text.rsplit_once(VALUE_AT) {
            Some((label, value)) => (label.trim(), value.trim()),
            None => (text.trim(), ""),
        };
        let nav = text.trim_end().ends_with('\u{203a}') || matches!(action, Layout(_) | SelectBinding(_));
        e.label = label.trim_end_matches('\u{203a}').trim().to_owned();
        e.disabled = reason(action, label, value);
        if label == "Unavailable" {
            // `Unavailable  ·  Weather`: the name comes second.
            e.label = value.to_owned();
            e.value = Value::Text("Unavailable".into());
        } else if nav {
            e.kind = RowKind::Nav;
            if !value.is_empty() {
                e.value = Value::Text(value.to_owned());
            }
        } else if matches!(action, Quality | Smooth | Rt) {
            e.kind = RowKind::Preset;
            e.value = Value::Text(value.to_owned());
            e.restart = action == Rt;
        } else if let Some(switch) = switch_of(action) {
            e.switch = Some(switch);
            let now = plain_value(switch.name, &switch_value(switch.name).unwrap_or_default());
            e.value = match switch.two {
                Some((off, _)) if now == off => Value::Toggle(false),
                Some((_, on)) if now == on => Value::Toggle(true),
                _ => Value::Text(value.to_owned()),
            };
            e.changed = e.disabled.is_none() && self.launched.get(switch.name).is_some_and(|l| plain_value(switch.name, l) != now);
            e.experimental = page == Page::AdvancedPerformance;
        } else if e.flips() {
            e.value = Value::Toggle(value == "On");
        } else if let (Mouse(_), Some(text)) = (action, controls::editing(hwnd, action)) {
            e.value = Value::Editor(text, self.caret);
        } else if action == DriveSummary || e.disabled.is_some() {
            if !value.is_empty() {
                e.value = Value::Text(value.to_owned());
            }
        } else {
            e.value = Value::Text(if value.is_empty() { "Run".into() } else { value.to_owned() });
        }
        // Favourites and pins: a switch by its name, any other row of a
        // category's own page by its action.
        if Cat::of(page).is_some_and(|c| c.page() == page) && !matches!(action, PerfWarning) {
            e.id = Some(e.switch.map_or_else(|| row_id(page, text), |s| s.name.to_owned()));
        }
        e
    }

    /// The rows of a page of the window's.
    fn page_rows(&self, hwnd: HWND, page: Page) -> Vec<Entry> {
        let mut list: Vec<(Action, String)> = rows(page);
        match page {
            // (On the rail.)
            Page::Graphics => list.retain(|(a, _)| *a != Action::Presets),
            Page::Game if cash::supported() || gameplay_menu::player_available() => list.insert(1.min(list.len()), (Action::Player, "Player  \u{203a}".into())),
            _ => {}
        }
        if page == Page::Game {
            list.push((Action::ShowPosition, format!("Show position on the plate  \u{b7}  {}", state(self.show_position()))));
        }
        list.into_iter().map(|(a, text)| self.entry(hwnd, page, a, &text)).collect()
    }

    /// A category's own rows, with its headings.
    fn cat_rows(&self, hwnd: HWND, cat: Cat) -> Vec<Entry> {
        let mut out = Vec::new();
        match cat {
            Cat::Favourites | Cat::Changed => {
                let all = self.all(hwnd);
                if cat == Cat::Favourites {
                    let find = |id: &String| all.iter().find(|e| e.id.as_ref() == Some(id)).cloned();
                    out.extend(self.kept.favourites.iter().filter_map(find));
                } else {
                    out.extend(all.into_iter().filter(|e| e.changed));
                    if !out.is_empty() {
                        let mut reset = Entry::new(RowKind::Plain, &format!("Reset all {} as launched", out.len()));
                        reset.reset_all = true;
                        reset.value = Value::Text("Run".into());
                        out.insert(0, reset);
                    }
                }
            }
            Cat::Graphics => {
                let mut list = self.page_rows(hwnd, Page::Graphics);
                let of = |e: &Entry| e.action.map_or((9, ""), graphics_group);
                list.sort_by_key(|e| of(e).0);
                for mut e in list {
                    e.group = of(&e).1;
                    if out.last().is_none_or(|last: &Entry| last.group != e.group) {
                        out.push(Entry { group: e.group, ..Entry::new(RowKind::Head, e.group) });
                    }
                    out.push(e);
                }
            }
            Cat::Performance => {
                out.extend(self.page_rows(hwnd, Page::Performance).into_iter().filter(|e| e.kind == RowKind::Note));
                out.push(Entry::new(RowKind::Head, Page::AdvancedPerformance.title()));
                let list = self.page_rows(hwnd, Page::AdvancedPerformance);
                let mut buckets: Vec<&'static str> = Vec::new();
                for e in &list {
                    let b = bucket(&e.label);
                    if !buckets.contains(&b) {
                        buckets.push(b);
                    }
                }
                for b in buckets {
                    out.push(Entry::new(RowKind::Head, b));
                    out.extend(list.iter().filter(|e| bucket(&e.label) == b).cloned().map(|e| Entry { group: b, ..e }));
                }
            }
            _ => out = self.page_rows(hwnd, cat.page()),
        }
        out
    }

    /// Every row of every category that has a page, tagged with it.
    fn all(&self, hwnd: HWND) -> Vec<Entry> {
        let cats = Cat::shown(self.labelled).into_iter().filter(|c| c.page() != Page::Main);
        cats.flat_map(|c| {
            self.cat_rows(hwnd, c).into_iter().filter(Entry::focusable).map(move |e| Entry { tag: Some(c.name()), ..e })
        })
        .collect()
    }

    /// What the search looks through: rows that hold or do something.
    fn searched(&self, hwnd: HWND) -> Vec<Entry> {
        self.all(hwnd).into_iter().filter(|e| e.kind != RowKind::Nav).collect()
    }

    fn found(&self, hwnd: HWND, query: &str) -> Vec<Entry> {
        let q = query.to_lowercase();
        let names = |e: &Entry| format!("{} {} {} {}", e.label, e.group, e.value_text(), e.id.as_deref().unwrap_or_default()).to_lowercase();
        self.searched(hwnd).into_iter().filter(|e| names(e).contains(&q)).collect()
    }

    /// The page shown when it is not a category's own.
    fn sub_page(&self, hwnd: HWND) -> Option<Page> {
        let page = Page::current(hwnd);
        (page != self.cat.page() && Cat::of(page) == Some(self.cat)).then_some(page)
    }

    /// What is listed now.
    fn entries(&self, hwnd: HWND) -> Vec<Entry> {
        if let Some(q) = self.query.as_ref().filter(|q| !q.is_empty()) {
            return self.found(hwnd, q);
        }
        match self.sub_page(hwnd) {
            Some(page) => self.page_rows(hwnd, page),
            None => self.cat_rows(hwnd, self.cat),
        }
    }

    /// Onto a row that can have the focus, and into sight.
    fn settle(&mut self, list: &[Entry]) {
        if list.is_empty() {
            (self.idx, self.off) = (0, 0);
            return;
        }
        self.idx = self.idx.min(list.len() - 1);
        if !list[self.idx].focusable() {
            let down = (self.idx..list.len()).find(|&i| list[i].focusable());
            let up = (0..self.idx).rev().find(|&i| list[i].focusable());
            self.idx = down.or(up).unwrap_or(self.idx);
        }
        let shown = look::ROWS;
        if self.idx < self.off {
            self.off = self.idx;
        }
        if self.idx >= self.off + shown {
            self.off = self.idx + 1 - shown;
        }
        // The headings above the first row stay in sight where they can.
        if self.idx == self.off {
            while self.off > 0 && !list[self.off - 1].focusable() && self.idx < self.off - 1 + shown {
                self.off -= 1;
            }
        }
        self.off = self.off.min(list.len().saturating_sub(shown));
    }

    fn step_focus(&mut self, list: &[Entry], down: bool) {
        (self.armed, self.preset) = (None, None);
        let n = list.len();
        let wraps = n <= WRAPS;
        let mut i = self.idx;
        for _ in 0..n {
            i = match (down, i) {
                (true, i) if i + 1 < n => i + 1,
                (false, i) if i > 0 => i - 1,
                _ if !wraps => return,
                (true, _) => 0,
                (false, _) => n - 1,
            };
            if list[i].focusable() {
                self.idx = i;
                return;
            }
        }
    }

    fn close_search(&mut self) {
        (self.query, self.typing, self.idx, self.off) = (None, false, 0, 0);
    }
}

// ---------------------------------------------------------------------
// Keys.

fn set_page(hwnd: HWND, page: Page) {
    // SAFETY: the menu owns this window and reserves its user data for the page.
    unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, page as isize) };
    set_text(hwnd, ID_TITLE, page.title());
}

fn set_cat(hwnd: HWND, cat: Cat) {
    STATE.with_borrow_mut(|s| {
        s.cat = cat;
        s.close_search();
        (s.armed, s.preset) = (None, None);
        s.back.clear();
    });
    controls::cancel(hwnd);
    set_page(hwnd, cat.page());
}

fn next_cat(hwnd: HWND, down: bool) {
    let cats = Cat::shown(STATE.with_borrow(|s| s.labelled));
    let at = STATE.with_borrow(|s| cats.iter().position(|c| *c == s.cat)).unwrap_or(0);
    let n = cats.len();
    set_cat(hwnd, cats[(at + if down { 1 } else { n - 1 }) % n]);
}

fn current(hwnd: HWND) -> Option<Entry> {
    STATE.with_borrow_mut(|s| {
        let list = s.entries(hwnd);
        s.settle(&list);
        list.get(s.idx).filter(|e| e.focusable()).cloned()
    })
}

/// Sets a switch and says so.
fn set(e: &Entry, switch: Switch, value: &str) -> Result<(), String> {
    set_switch(switch.name, value)?;
    let shown = match switch.two {
        Some((_, on)) => state(value == on).to_owned(),
        None => value.to_owned(),
    };
    say(&format!("Set {} = {shown} (live)", e.label));
    Ok(())
}

/// The value after the one now, `forward` or back (none at the end).
fn next_values(switch: Switch, forward: bool) -> Vec<&'static str> {
    let choices = choices_of(switch);
    let now = plain_value(switch.name, &switch_value(switch.name).unwrap_or_default());
    let at = choices.iter().position(|c| *c == now);
    match (switch.two, at, forward) {
        (Some(_), Some(i), _) => vec![choices[1 - i]],
        (_, Some(i), true) => choices[i + 1..].to_vec(),
        (_, Some(i), false) => choices[..i].iter().rev().copied().collect(),
        // A value that is none of the choices (set at launch or by the port).
        (_, None, true) => choices.first().copied().into_iter().collect(),
        (_, None, false) => choices.last().copied().into_iter().collect(),
    }
}

fn step(hwnd: HWND, e: &Entry, forward: bool) {
    if !e.steps() {
        return;
    }
    let Some(switch) = e.switch else {
        if let Some(action) = e.action {
            run_action(hwnd, action);
        }
        return;
    };
    let values = next_values(switch, forward);
    // A first change of an experimental switch is held until Enter.
    if let (true, Some(&value), Some(id)) = (e.experimental, values.first(), &e.id) {
        let launched = STATE.with_borrow(|s| s.launched.get(switch.name).map(|l| plain_value(switch.name, l)));
        let armed = STATE.with_borrow(|s| s.armed.as_ref().is_some_and(|a| a.id == *id && a.value == value));
        if launched.as_deref() != Some(value) && !armed {
            STATE.with_borrow_mut(|s| s.armed = Some(Armed { id: id.clone(), value }));
            return;
        }
    }
    STATE.with_borrow_mut(|s| s.armed = None);
    // A value this launch refuses (3x on a card without it) is stepped over.
    let mut first = None;
    for value in values {
        match set(e, switch, value) {
            Ok(()) => return,
            Err(why) => {
                first.get_or_insert(why);
            }
        }
    }
    if let Some(why) = first {
        say(&why);
    }
}

fn reset(e: &Entry) {
    if !e.changed {
        return;
    }
    let Some(switch) = e.switch else { return };
    let launched = STATE.with_borrow(|s| s.launched.get(switch.name).map(|l| plain_value(switch.name, l)));
    let Some(value) = launched else { return };
    match set_switch(switch.name, &value) {
        Ok(()) => say(&format!("Reset {}", e.label)),
        Err(why) => say(&why),
    }
}

fn activate(hwnd: HWND, e: &Entry) {
    let armed = STATE.with_borrow_mut(|s| s.armed.take());
    if let (Some(a), Some(switch)) = (armed, e.switch) {
        if e.id.as_ref() == Some(&a.id) {
            if let Err(why) = set(e, switch, a.value) {
                say(&why);
            }
            return;
        }
    }
    if let Some(why) = &e.disabled {
        return say(why);
    }
    if e.reset_all {
        let changed = STATE.with_borrow(|s| s.cat_rows(hwnd, Cat::Changed));
        let mut failed = 0;
        for c in changed.iter().filter(|c| c.changed) {
            reset(c);
            failed += usize::from(STATE.with_borrow(|s| s.all(hwnd).into_iter().any(|n| n.id == c.id && n.changed)));
        }
        return say(&if failed == 0 { "All settings as launched".to_owned() } else { format!("{failed} settings could not be set back") });
    }
    if e.switch.is_some() {
        return step(hwnd, e, true);
    }
    let Some(action) = e.action else { return };
    if e.kind == RowKind::Preset && action != Action::Rt {
        let listed = STATE.with_borrow(|s| s.preset == Some(action));
        if !listed {
            STATE.with_borrow_mut(|s| s.preset = Some(action));
            return;
        }
        STATE.with_borrow_mut(|s| s.preset = None);
    }
    let before = Page::current(hwnd);
    run_action(hwnd, action);
    let now = Page::current(hwnd);
    if now != before {
        STATE.with_borrow_mut(|s| {
            s.back.push((s.idx, s.off));
            let at = Cat::of(now).unwrap_or(s.cat);
            if at != s.cat {
                s.back.clear();
                s.cat = at;
            }
            s.close_search();
            s.zone = Zone::List;
        });
    }
}

/// Back from a page that is not a category's own; true when there was one.
fn leave_page(hwnd: HWND) -> bool {
    let Some(page) = STATE.with_borrow(|s| s.sub_page(hwnd)) else { return false };
    controls::cancel(hwnd);
    set_page(hwnd, parent(page).unwrap_or_else(|| STATE.with_borrow(|s| s.cat.page())));
    STATE.with_borrow_mut(|s| (s.idx, s.off) = s.back.pop().unwrap_or((0, 0)));
    true
}

fn keep(e: &Entry, pins: bool) {
    let Some(id) = e.id.clone() else {
        return say(if pins { "This row cannot be pinned" } else { "This row cannot be a favourite" });
    };
    if pins && matches!(e.value, Value::None) {
        return say("This row has no value to pin");
    }
    let now = STATE.with_borrow_mut(|s| {
        let list = if pins { &mut s.kept.pins } else { &mut s.kept.favourites };
        match list.iter().position(|i| *i == id) {
            Some(i) => {
                list.remove(i);
                false
            }
            None => {
                list.push(id);
                true
            }
        }
    });
    say(match (pins, now) {
        (true, true) => "Pinned to the HUD (F6)",
        (true, false) => "Unpinned",
        (false, true) => "Added to Favourites",
        (false, false) => "Removed from Favourites",
    });
    store();
}

/// The character a key types in the keyboard's own layout (lower case).
fn character(vk: u16, shift: bool) -> Option<char> {
    match vk {
        0x41..=0x5A => return Some((vk as u8).to_ascii_lowercase() as char),
        0x60..=0x69 => return Some((vk as u8 - 0x60 + b'0') as char),
        0x6F => return Some('/'),
        0x20 => return Some(' '),
        0x30..=0x39 if !shift => return Some(vk as u8 as char),
        0x30..=0x39 | 0xBA..=0xE2 => {}
        _ => return None,
    }
    let mut keys = [0u8; 256];
    keys[0x10] = if shift { 0x80 } else { 0 };
    let mut out = [0u16; 4];
    // SAFETY: arrays of the sizes given; bit 2 leaves the keyboard's own state alone.
    let n = unsafe { ToUnicode(u32::from(vk), 0, keys.as_ptr(), out.as_mut_ptr(), out.len() as i32, 4) };
    let typed = (n == 1).then(|| char::from_u32(u32::from(out[0]))).flatten().filter(|c| !c.is_control());
    typed.or((vk == VK_OEM_2 && !shift).then_some('/'))
}

/// A key of the interactive panel (`input::KEY_MESSAGE`); `pad`: from a pad.
/// Returns false when the menu is to be closed.
pub(super) fn key(hwnd: HWND, vk: u16, pad: bool, shift: bool) -> bool {
    STATE.with_borrow_mut(|s| (s.pad, s.caret) = (pad, true));
    if controls::key(hwnd, vk) {
        return true;
    }
    let (typing, zone, searching) = STATE.with_borrow(|s| (s.typing, s.zone, s.query.is_some()));
    let typed = if pad { None } else { character(vk, shift) };
    if typing {
        match vk {
            VK_ESCAPE => STATE.with_borrow_mut(State::close_search),
            VK_RETURN => STATE.with_borrow_mut(|s| (s.typing, s.zone) = (false, Zone::List)),
            // (A pad cannot type: its B clears.)
            VK_BACK if pad => STATE.with_borrow_mut(State::close_search),
            VK_BACK => STATE.with_borrow_mut(|s| {
                let gone = s.query.as_mut().is_none_or(|q| q.pop().is_none());
                if gone {
                    s.close_search();
                }
                (s.idx, s.off) = (0, 0);
            }),
            VK_UP | VK_DOWN => move_focus(hwnd, vk == VK_DOWN),
            _ => {
                if let Some(c) = typed {
                    STATE.with_borrow_mut(|s| {
                        if let Some(q) = s.query.as_mut().filter(|q| q.chars().count() < QUERY_MOST) {
                            q.push(c);
                        }
                        (s.idx, s.off) = (0, 0);
                    });
                }
            }
        }
        return true;
    }
    if pad && (vk == VK_PRIOR || vk == VK_NEXT) {
        // The shoulders: the category before or after.
        next_cat(hwnd, vk == VK_NEXT);
        return true;
    }
    if typed == Some('/') {
        STATE.with_borrow_mut(|s| {
            s.close_search();
            (s.query, s.typing, s.zone) = (Some(String::new()), true, Zone::List);
            (s.armed, s.preset) = (None, None);
        });
        return true;
    }
    match vk {
        VK_UP | VK_DOWN if zone == Zone::Rail && !searching => next_cat(hwnd, vk == VK_DOWN),
        VK_UP | VK_DOWN => move_focus(hwnd, vk == VK_DOWN),
        VK_RIGHT | VK_RETURN if zone == Zone::Rail => STATE.with_borrow_mut(|s| s.zone = Zone::List),
        VK_RIGHT => match current(hwnd) {
            Some(e) if e.steps() => step(hwnd, &e, true),
            Some(e) if e.kind == RowKind::Nav && e.disabled.is_none() => activate(hwnd, &e),
            _ => {}
        },
        VK_LEFT if zone == Zone::List => match current(hwnd) {
            Some(e) if e.steps() => step(hwnd, &e, false),
            _ => STATE.with_borrow_mut(|s| s.zone = Zone::Rail),
        },
        VK_RETURN => {
            if let Some(e) = current(hwnd) {
                activate(hwnd, &e);
            }
        }
        VK_BACK | VK_ESCAPE => {
            let held = STATE.with_borrow_mut(|s| s.armed.take().is_some() | s.preset.take().is_some());
            if held {
                return true;
            }
            if searching {
                STATE.with_borrow_mut(State::close_search);
            } else if !leave_page(hwnd) {
                if vk == VK_ESCAPE || zone == Zone::Rail {
                    return false;
                }
                STATE.with_borrow_mut(|s| s.zone = Zone::Rail);
            }
        }
        VK_PRIOR | VK_NEXT | VK_HOME | VK_END => STATE.with_borrow_mut(|s| {
            let n = s.entries(hwnd).len();
            s.zone = Zone::List;
            (s.armed, s.preset) = (None, None);
            s.idx = match vk {
                VK_PRIOR => s.idx.saturating_sub(look::ROWS),
                VK_NEXT => (s.idx + look::ROWS).min(n.saturating_sub(1)),
                VK_HOME => 0,
                _ => n.saturating_sub(1),
            };
        }),
        VK_TAB => STATE.with_borrow_mut(|s| {
            let list = s.entries(hwnd);
            s.settle(&list);
            let heads: Vec<usize> = (0..list.len()).filter(|&i| list[i].kind == RowKind::Head && list.get(i + 1).is_some_and(Entry::focusable)).map(|i| i + 1).collect();
            let next = if shift { heads.iter().rev().find(|&&i| i < s.idx) } else { heads.iter().find(|&&i| i > s.idx) };
            if let Some(&i) = next {
                s.idx = i;
                (s.armed, s.preset) = (None, None);
            }
            s.zone = Zone::List;
        }),
        _ => match typed {
            Some('f') => {
                if let Some(e) = current(hwnd) {
                    keep(&e, false);
                }
            }
            Some('p') => {
                if let Some(e) = current(hwnd) {
                    keep(&e, true);
                }
            }
            Some('r') => {
                STATE.with_borrow_mut(|s| s.armed = None);
                if let Some(e) = current(hwnd) {
                    reset(&e);
                }
            }
            _ => {}
        },
    }
    true
}

fn move_focus(hwnd: HWND, down: bool) {
    STATE.with_borrow_mut(|s| {
        let list = s.entries(hwnd);
        s.settle(&list);
        s.step_focus(&list, down);
        s.settle(&list);
    });
}

/// The menu's timer, twice a second: the caret.
pub(super) fn tick() {
    STATE.with_borrow_mut(|s| s.caret = !s.caret);
}

// ---------------------------------------------------------------------
// The view.

impl State {
    /// The detail's second line and its icon.
    fn note(&self, e: &Entry, hwnd: HWND) -> (String, Option<Icon>) {
        let dot = " \u{b7} ";
        if let Some(a) = self.armed.as_ref().filter(|a| e.id.as_ref() == Some(&a.id)) {
            let value = match e.switch.and_then(|s| s.two) {
                Some((_, on)) => state(a.value == on),
                None => a.value,
            };
            return (format!("Experimental: may cause glitches or crashes. Enter confirms {value}, Esc cancels."), Some(Icon::Warn));
        }
        if let Some(why) = &e.disabled {
            return (why.clone(), Some(Icon::Lock));
        }
        if e.reset_all {
            let names: Vec<String> = self.cat_rows(hwnd, Cat::Changed).into_iter().filter(|c| c.changed).map(|c| c.label).collect();
            return (names.join(", "), None);
        }
        let text = match (e.kind, e.action) {
            (_, Some(Action::Rt)) => "Needs a relaunch with the rt argument.".to_owned(),
            (RowKind::Preset, Some(action)) if self.preset == Some(action) => {
                let to = if action == Action::Quality { "off" } else { "2x" };
                format!("Frame generation: {} \u{2192} {to}. Enter applies, Esc cancels.", crate::streamline::live_text())
            }
            (RowKind::Preset, _) => "Changes frame generation. Enter lists it, Enter again applies.".to_owned(),
            (RowKind::Nav, _) => "Enter opens this page".to_owned(),
            _ if e.switch.is_some() => {
                let switch = e.switch.unwrap_or(Switch { name: "", two: None });
                let word = |v: &str| match switch.two {
                    Some((off, on)) if v == off || v == on => state(v == on).to_owned(),
                    _ => v.to_owned(),
                };
                let default = default_of(switch.name);
                let launched = self.launched.get(switch.name).map(|l| plain_value(switch.name, l)).unwrap_or_default();
                let mut bits = Vec::new();
                if !default.is_empty() {
                    bits.push(format!("default {}", word(default)));
                }
                if !launched.is_empty() && launched != default {
                    bits.push(format!("launched with {}", word(&launched)));
                }
                bits.push("applies live".into());
                if e.experimental {
                    bits.push("experimental".into());
                }
                if e.changed {
                    bits.push("changed: R resets".into());
                }
                bits.join(dot)
            }
            (_, Some(Action::Mouse(controls::MouseField::Sensitivity | controls::MouseField::YScale))) => "0.01 to 100. Enter edits it.".to_owned(),
            _ if e.flips() => "applies live".to_owned(),
            (_, Some(Action::DriveSummary)) => String::new(),
            _ => "Enter runs it".to_owned(),
        };
        (text, None)
    }

    fn title(&self, hwnd: HWND) -> String {
        let Some(mut page) = self.sub_page(hwnd) else { return self.cat.name().to_owned() };
        let mut names = vec![page_name(page)];
        while let Some(up) = parent(page).filter(|up| *up != self.cat.page()) {
            names.push(page_name(up));
            page = up;
        }
        names.reverse();
        names.join(" \u{203a} ")
    }

    /// The hints: what the keys do now.
    fn hints(&self, hwnd: HWND) -> Vec<Hint> {
        let pad = self.pad;
        let key = |k: &'static str, b: &'static str, text| Hint::new(&[Cap::Text(if pad { b } else { k })], text);
        let only = |k: &'static str, text| Hint::new(&[Cap::Text(k)], text);
        let pair = |a, b, both, text| if pad { Hint::new(&[Cap::Icon(both)], text) } else { Hint::new(&[Cap::Icon(a), Cap::Icon(b)], text) };
        match controls::prompt() {
            Some(controls::PromptKind::Key) => return vec![only("any key", "Bind it"), only("F8", "Cancel and close")],
            Some(controls::PromptKind::Number) => return vec![only("0-9", "Type"), key("Enter", "A", "Apply"), key("Esc", "Start", "Cancel")],
            None => {}
        }
        if self.typing {
            return vec![only("type", "filter"), key("Enter", "A", "Keep results"), key("Esc", "B", "Clear")];
        }
        if self.armed.is_some() {
            return vec![key("Enter", "A", "Confirm"), key("Esc", "B", "Cancel")];
        }
        let mut out = vec![
            pair(Icon::Up, Icon::Down, Icon::UpDown, "Move"),
            pair(Icon::Left, Icon::Right, Icon::LeftRight, "Change"),
            key("Enter", "A", "Select"),
            key("Bksp", "B", "Back"),
        ];
        // (X and Y are the title's alone: a pad has no favourite and reset.)
        if pad {
            out.push(Hint::new(&[Cap::Text("LB"), Cap::Text("RB")], "Category"));
        } else {
            out.extend([only("/", "Search"), only("F", "Favourite"), only("R", "Reset")]);
        }
        let text = match (&self.query, self.sub_page(hwnd), self.preset) {
            (_, _, Some(_)) => "Cancel",
            (Some(_), ..) => "Clear",
            (_, Some(_), _) => "Back",
            _ => "Close",
        };
        out.push(Hint { right: true, ..key("Esc", "Start", text) });
        out
    }

    pub(super) fn panel(&mut self, hwnd: HWND) -> Panel {
        let list = self.entries(hwnd);
        self.settle(&list);
        let all = self.all(hwnd);
        let changed = all.iter().filter(|e| e.changed).count();
        let favourites = self.kept.favourites.iter().filter(|id| all.iter().any(|e| e.id.as_ref() == Some(id))).count();
        let query = self.query.clone();
        let cats = Cat::shown(self.labelled)
            .into_iter()
            .map(|c| CatItem {
                name: c.name(),
                count: match c {
                    Cat::Favourites => Some(favourites),
                    Cat::Changed => Some(changed),
                    _ => None,
                },
                chosen: c == self.cat && query.is_none(),
                line: c == Cat::Presets,
            })
            .collect();
        let rail = self.zone == Zone::Rail;
        let rows = list
            .iter()
            .enumerate()
            .skip(self.off)
            .take(look::ROWS)
            .map(|(i, e)| {
                let found = query.as_ref().filter(|q| !q.is_empty()).and_then(|q| {
                    let (label, q) = (e.label.to_lowercase(), q.to_lowercase());
                    let at = label.find(&q)?;
                    let from = label[..at].chars().count();
                    Some((from, from + q.chars().count()))
                });
                let focus = match (i == self.idx, rail) {
                    (true, false) => Focus::Full,
                    (true, true) => Focus::Outline,
                    _ => Focus::None,
                };
                let kept = |list: &Vec<String>| e.id.as_ref().is_some_and(|id| list.contains(id));
                frame::Row {
                    kind: e.kind,
                    label: e.label.clone(),
                    found,
                    value: e.value.clone(),
                    steps: e.steps(),
                    changed: e.changed,
                    disabled: e.disabled.is_some(),
                    warned: e.experimental && e.changed,
                    restart: e.restart,
                    pinned: kept(&self.kept.pins),
                    favourite: kept(&self.kept.favourites),
                    tag: if query.as_ref().is_some_and(|q| !q.is_empty()) || matches!(self.cat, Cat::Favourites | Cat::Changed) { e.tag } else { None },
                    focus: if e.focusable() { focus } else { Focus::None },
                }
            })
            .collect();
        let focused = list.get(self.idx).filter(|e| e.focusable());
        let (note, note_icon) = focused.map_or((String::new(), None), |e| self.note(e, hwnd));
        let searching = query.as_ref().is_some_and(|q| !q.is_empty());
        Panel {
            crumb: if query.is_some() { "Search".into() } else { self.cat.name().into() },
            readings: self.numbers.readings(),
            message: self.message(Instant::now(), controls::prompt().is_some()).or_else(|| Some(look::READY.to_owned())),
            cats,
            rail,
            title: self.title(hwnd),
            count: match (searching, list.is_empty()) {
                (true, _) => format!("{} of {}", list.len(), self.searched(hwnd).len()),
                (_, true) => "0".into(),
                _ => format!("{} / {}", self.idx + 1, list.len()),
            },
            search: query.clone().map(|text| Search { text, caret: self.typing && self.caret }),
            rows,
            empty: match (&query, self.cat) {
                (Some(q), _) if searching => format!("No settings match \"{q}\". Esc clears the search."),
                (_, Cat::Favourites) => "No favourites yet. Press F on a row.".into(),
                _ => "Nothing changed since launch.".into(),
            },
            scroll: (list.len() > look::ROWS).then_some((self.off, list.len())),
            detail: focused.map_or_else(|| "No row selected".to_owned(), |e| e.label.clone()),
            note,
            note_icon,
            hints: self.hints(hwnd),
            hint_warning: self.armed.is_some(),
            pad: self.pad,
        }
    }

    /// Pinned rows that there are now: label, value, changed.
    fn pinned(&self, hwnd: HWND) -> Vec<(String, String, bool)> {
        let all = self.all(hwnd);
        let find = |id: &String| all.iter().find(|e| e.id.as_ref() == Some(id));
        self.kept.pins.iter().filter_map(find).map(|e| (e.label.clone(), e.value_text(), e.changed)).collect()
    }

    pub(super) fn changed_count(&self, hwnd: HWND) -> usize {
        self.all(hwnd).iter().filter(|e| e.changed).count()
    }
}

/// What the presenter is to draw in `mode`.
pub(super) fn view(hwnd: HWND, mode: Mode) -> View {
    STATE.with_borrow_mut(|s| {
        let picture = if mode.interactive() {
            Picture::Panel(Box::new(s.panel(hwnd)))
        } else {
            let pins = s.pinned(hwnd);
            Picture::Hud(Box::new(hud::plate(&s.numbers, s.kept.hud, pins)))
        };
        View { picture, build: frame::build_label() }
    })
}

#[cfg(test)]
mod tests;
