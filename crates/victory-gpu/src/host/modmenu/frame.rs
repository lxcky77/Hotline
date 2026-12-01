//! The mod menu drawn inside the presented frame (`VICTORY_MENU_FRAME`).
//!
//! - `0` (the default): as before, the menu is its own window and nothing
//!   here runs: no resource is made, the presenter loads one flag.
//! - `1` (with `VICTORY_MENU_INPUT=1` or `2`): the menu's window is never
//!   shown. The menu thread publishes what is to be seen (a [`View`], made by
//!   `window::panel` from the same rows the window lists) and the presenter
//!   draws it into the swap chain's back buffer, after the title's picture is
//!   in it and before `Present`, on a command list of its own with its own
//!   pipeline, views and buffers ([`paint`], [`drawer`]). Nothing the title
//!   owns is touched.
//!
//! This file is the part without a card: the switch and what the menu thread
//! publishes. [`look`] is the layout (the approved mock-up's,
//! `docs/menu-look/mock.html`), [`font`] and [`shapes`] the letters and icons.

use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use super::input::{self, Kind, Mode};

pub(crate) mod drawer;
pub(crate) mod font;
pub(crate) mod look;
pub(crate) mod paint;
pub(crate) mod shapes;

use shapes::Icon;

victory_core::launch_var!("VICTORY_MENU_FRAME", "0", "The mod menu drawn inside the presented frame, before Present, on our own command list (1, needs VICTORY_MENU_INPUT=1 or 2: the window is then never shown); 0: the window, as before");

/// The switch's value.
pub(crate) fn parse(value: Option<&str>) -> bool {
    matches!(value.map(str::trim), Some("1"))
}

/// The switch, read once.
pub(crate) fn asked() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| parse(std::env::var("VICTORY_MENU_FRAME").ok().as_deref()))
}

/// Whether the menu is drawn in the frame: asked for, and with an input
/// mode that never takes the foreground (the window is then no input
/// surface; its keys come from the title's input poll).
pub(crate) fn active() -> bool {
    asked() && matches!(input::kind(), Kind::Overlay { .. })
}

// ---------------------------------------------------------------------
// What is to be seen.

/// A key or a pad's button in the hints.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Cap {
    Text(&'static str),
    Icon(Icon),
}

/// One hint: its keys and what they do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Hint {
    pub keys: Vec<Cap>,
    pub text: &'static str,
    /// At the line's right end.
    pub right: bool,
}

impl Hint {
    pub(crate) fn new(keys: &[Cap], text: &'static str) -> Hint {
        Hint { keys: keys.to_vec(), text, right: false }
    }
}

/// An item of the rail.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CatItem {
    pub name: &'static str,
    pub count: Option<usize>,
    pub chosen: bool,
    /// A line above it.
    pub line: bool,
}

/// What a row shows at its right.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Value {
    None,
    Text(String),
    Toggle(bool),
    /// A number being typed, and whether its caret shows now.
    Editor(String, bool),
}

/// How a row is marked.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Focus {
    #[default]
    None,
    /// The list has the keys: filled.
    Full,
    /// The rail has them: an outline.
    Outline,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RowKind {
    /// A section's heading.
    Head,
    /// The experimental banner.
    Note,
    Plain,
    /// Opens a page.
    Nav,
    /// Its value is a sentence: it may use the label's free room.
    Preset,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Row {
    pub kind: RowKind,
    pub label: String,
    /// The part of the label the search found (characters, from and to).
    pub found: Option<(usize, usize)>,
    pub value: Value,
    /// Left and Right change it.
    pub steps: bool,
    pub changed: bool,
    pub disabled: bool,
    /// Experimental and not at its default.
    pub warned: bool,
    /// Needs a relaunch.
    pub restart: bool,
    pub pinned: bool,
    pub favourite: bool,
    /// The category it is from (search, Favourites, Changed).
    pub tag: Option<&'static str>,
    pub focus: Focus,
}

impl Row {
    #[cfg(test)]
    pub(crate) fn new(kind: RowKind, label: impl Into<String>) -> Row {
        Row {
            kind,
            label: label.into(),
            found: None,
            value: Value::None,
            steps: false,
            changed: false,
            disabled: false,
            warned: false,
            restart: false,
            pinned: false,
            favourite: false,
            tag: None,
            focus: Focus::None,
        }
    }
}

/// The search field in place of the pane's title.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Search {
    pub text: String,
    pub caret: bool,
}

/// A reading of the status line: its parts in turn, bright (a number) or
/// muted (a unit, a name).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Reading {
    pub parts: Vec<(bool, String)>,
}

/// The interactive panel.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Panel {
    /// The page's name beside the one name.
    pub crumb: String,
    /// The status line's readings, the first the most wanted.
    pub readings: Vec<Reading>,
    /// The last message, while it is shown.
    pub message: Option<String>,
    pub cats: Vec<CatItem>,
    /// The rail has the keys.
    pub rail: bool,
    pub title: String,
    pub search: Option<Search>,
    /// `5 / 11`.
    pub count: String,
    /// The rows that show, ten at most.
    pub rows: Vec<Row>,
    /// Said where there are no rows.
    pub empty: String,
    /// The first row that shows and how many there are, when not all show.
    pub scroll: Option<(usize, usize)>,
    pub detail: String,
    pub note: String,
    pub note_icon: Option<Icon>,
    pub hints: Vec<Hint>,
    /// "Experimental value" at the end of the hints (an armed value).
    pub hint_warning: bool,
    /// Hints as a pad's buttons.
    pub pad: bool,
}

/// A line of numbers of the passive plate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct HudLine {
    pub name: &'static str,
    pub text: String,
}

/// The passive plate.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Hud {
    /// The first line: the frame rate, and a frame's time.
    pub fps: Option<String>,
    pub ms: Option<String>,
    /// The numbers (the full plate; none on the minimal one).
    pub lines: Vec<HudLine>,
    /// Pinned rows: label, value, changed.
    pub pins: Vec<(String, String, bool)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Picture {
    Panel(Box<Panel>),
    Hud(Box<Hud>),
}

/// What the menu shows: published by the menu thread.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct View {
    pub picture: Picture,
    /// The build number for the hints line (empty: none shown).
    pub build: String,
}

/// The build the menu names in its hints line: the commit this crate was
/// built from (empty without git), or the public build's label.
pub(crate) fn build_label() -> String {
    env!("GPU_BUILD_COMMIT").to_owned()
}

/// Whether the Dev category shows: in any build but a public one (one made
/// with `VICTORY_BUILD_LABEL`), and in every diagnostics build.
pub(crate) fn dev_build() -> bool {
    cfg!(feature = "diagnostics") || env!("GPU_BUILD_LABELLED") != "1"
}

/// The frame rate as the player sees it. With frame generation running
/// (`rates`: frames rendered and frames shown a second, as the "DLSS per
/// second" line has them) the frames shown come first, then the frames
/// rendered; without it, or with no number from it, the one number the frame
/// line has (`frame_fps`). `None` when there is neither.
pub(crate) fn fps_reading(frame_fps: Option<f64>, rates: Option<(f64, f64)>) -> Option<Reading> {
    let bright = |v: String| (true, v);
    let muted = |v: &str| (false, v.to_owned());
    let parts = match (rates, frame_fps) {
        (Some((rendered, shown)), _) if rendered > 0.0 && shown > 0.0 => {
            vec![bright(format!("{shown:.0}")), muted(" fps shown / "), bright(format!("{rendered:.0}")), muted(" rendered")]
        }
        (_, Some(fps)) => vec![bright(format!("{fps:.1}")), muted(" fps")],
        _ => return None,
    };
    Some(Reading { parts })
}

static MODE: AtomicU8 = AtomicU8::new(0);
static GENERATION: AtomicU64 = AtomicU64::new(0);
static VIEW: Mutex<Option<Arc<View>>> = Mutex::new(None);

/// The menu's mode, from its thread.
pub(crate) fn set_mode(mode: Mode) {
    let code = match mode {
        Mode::Hidden => 0,
        Mode::Passive => 1,
        Mode::Interactive { .. } => 2,
    };
    if MODE.swap(code, Ordering::Relaxed) != code {
        GENERATION.fetch_add(1, Ordering::Release);
    }
}

/// Whether the presenter has anything to draw now: one or two loads.
pub(crate) fn shown() -> bool {
    asked() && MODE.load(Ordering::Relaxed) != 0 && active()
}

/// The menu thread's picture.
pub(crate) fn publish(view: View) {
    let mut held = VIEW.lock().unwrap_or_else(|e| e.into_inner());
    if held.as_deref() == Some(&view) {
        return;
    }
    *held = Some(Arc::new(view));
    GENERATION.fetch_add(1, Ordering::Release);
}

/// The view and its generation (any change of view or mode makes a new one).
pub(crate) fn current() -> Option<(u64, Arc<View>)> {
    let held = VIEW.lock().unwrap_or_else(|e| e.into_inner());
    Some((GENERATION.load(Ordering::Acquire), held.clone()?))
}

/// One rectangle of the picture as the card takes it: where (pixels), which
/// part of an atlas, what colour (a red below 0: the colour atlas's own
/// colours).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Quad {
    pub rect: [f32; 4],
    pub uv: [f32; 4],
    pub color: [f32; 4],
}

/// What changed from the last draw: nothing, only the size, or the swap
/// chain's format (a new pipeline).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Change {
    First,
    Same,
    Size,
    Format,
}

pub(crate) fn change<F: PartialEq + Copy>(before: Option<(F, (u32, u32))>, now: (F, (u32, u32))) -> Change {
    match before {
        None => Change::First,
        Some((f, _)) if f != now.0 => Change::Format,
        Some((_, s)) if s != now.1 => Change::Size,
        _ => Change::Same,
    }
}

// ---------------------------------------------------------------------
// The cost, for the frame line.

pub(crate) static COST: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
/// Indices: CPU nanoseconds, frames drawn, GPU nanoseconds, GPU timings.
pub(crate) const CPU_NS: usize = 0;
pub(crate) const DRAWN: usize = 1;
pub(crate) const GPU_NS: usize = 2;
pub(crate) const GPU_N: usize = 3;
pub(crate) static REBUILDS: AtomicU64 = AtomicU64::new(0);

/// The frame line's part for this menu: only with the switch on and frames
/// drawn since the last line. GPU time is the card's own timestamps of our
/// list (read when a list is used again, so a few frames old).
pub(crate) fn line(frames: f64) -> Option<String> {
    if !asked() {
        return None;
    }
    let [cpu, drawn, gpu, gpu_n] = [CPU_NS, DRAWN, GPU_NS, GPU_N].map(|i| COST[i].swap(0, Ordering::Relaxed));
    if drawn == 0 {
        return None;
    }
    let per = |ns: u64, n: u64| if n == 0 { 0.0 } else { ns as f64 / n as f64 / 1e6 };
    Some(format!(
        "mod menu in the frame (VICTORY_MENU_FRAME=1): drawn in {drawn} of {frames:.0} frames, {:.3} ms CPU and {:.3} ms GPU a drawn frame (target: under 0.3 ms at 1080p), {} pipeline or atlas rebuilds so far",
        per(cpu, drawn),
        per(gpu, gpu_n),
        REBUILDS.load(Ordering::Relaxed),
    ))
}

#[cfg(test)]
mod samples;
#[cfg(test)]
mod tests;
#[cfg(test)]
pub(crate) mod warp;
#[cfg(test)]
mod pngout;
