//! The menu's hand-wired live switches, declared for the switch index
//! (`crate::switches::Custom`): each is set through the menu's own check and
//! apply ([`super::parse_change`], [`super::apply`], which say the change in
//! the log), and reads its value where the menu always read it.
//!
//! A new hand-wired switch does not need to come here or into
//! `super::Change`: its `Custom` declaration, in its own module, with its own
//! `value` and `set`, is all.

use std::sync::atomic::Ordering;

use super::{apply, parse_change};
use crate::switches::Custom;

/// Checked and applied as the menu does.
fn through_change(name: &'static str, value: &str) -> Result<(), String> {
    parse_change(name, value).and_then(apply)
}

fn on_off(on: bool) -> String {
    u8::from(on).to_string()
}

pub(crate) static LATE_WAIT_LISTS: Custom = Custom {
    name: "late_wait_lists",
    var: "VICTORY_LATE_WAIT_LISTS",
    choices: &["16", "32", "64", "512"],
    default: "32",
    what: "Lists in the air before the flights are settled (32: the stretch fix; 64 and 512 only with VICTORY_LATE_WAIT_LISTS_UNLOCK=1)",
    value: || crate::host::late_most_asked().to_string(),
    set: through_change,
    offered: || Some(super::lists_choices()),
    ..Custom::PLAIN
};

pub(crate) static GUARD_TELLS_TEXTURES: Custom = Custom {
    name: "guard_tells_textures",
    var: "VICTORY_GUARD_TELLS_TEXTURES",
    choices: &["0", "1"],
    default: "0",
    what: "Guards notify the texture pass",
    value: || on_off(crate::watch::tells_textures_asked()),
    set: through_change,
    ..Custom::PLAIN
};

pub(crate) static FRAME_CAP: Custom = Custom {
    name: "frame_cap",
    var: "VICTORY_FRAME_UNCAP",
    choices: &["launch", "30"],
    default: "launch",
    what: "Frame cap: the launch's, or 30",
    when: "after an uncapped launch (VICTORY_FRAME_UNCAP=1, or an interval of its own shorter than 30's)",
    value: || if super::CAP30.load(Ordering::Relaxed) { "30" } else { "launch" }.to_string(),
    set: through_change,
    live: super::cap_live,
    ..Custom::PLAIN
};

pub(crate) static PAUSE_LOG_STATS: Custom = Custom {
    name: "pause_log_stats",
    var: "(none)",
    choices: &["0", "1"],
    default: "0",
    what: "The frame line and its siblings kept out of the log (the menu's; no variable)",
    value: || on_off(super::log_paused()),
    set: through_change,
    ..Custom::PLAIN
};

pub(crate) static BVH_NO_HIT: Custom = Custom {
    name: "bvh_no_hit",
    var: "VICTORY_BVH_NO_HIT",
    choices: &["0", "1"],
    default: "0",
    what: "Ray node tests answer no hit, from the next bind (default 1 with VICTORY_BVH_BUILDER=1)",
    value: || on_off(crate::pipeline::no_hit()),
    set: through_change,
    ..Custom::PLAIN
};

pub(crate) static AMBIENT: Custom = Custom {
    name: "ambient",
    var: "VICTORY_AMBIENT",
    choices: &crate::ambient::CHOICES,
    default: "off",
    what: "The stand-in for the indirect light: estimate, constant:<level>, off, launch, or a share like 0.8",
    value: crate::ambient::live_text,
    set: through_change,
    ..Custom::PLAIN
};

pub(crate) static DUMP_NEXT_FRAME: Custom = Custom {
    name: "dump_next_frame",
    var: "VICTORY_CAPTURE",
    choices: &["1"],
    default: "",
    what: "The next frame captured as a listed one",
    when: "in a diagnostics build with a capture folder (VICTORY_CAPTURE); shown only then",
    value: || {
        #[cfg(feature = "diagnostics")]
        let asked = crate::capture::dump_asked();
        #[cfg(not(feature = "diagnostics"))]
        let asked = 0;
        format!("last asked: frame {asked}")
    },
    set: through_change,
    shown: super::capture_on,
    ..Custom::PLAIN
};

pub(crate) static FRAMEGEN: Custom = Custom {
    name: "framegen",
    var: "VICTORY_FRAMEGEN_X",
    choices: &crate::streamline::LIVE_CHOICES,
    default: "off",
    what: "DLSS Frame Generation: off, on (2x), 3x or 4x",
    when: "once the launch made it ready (VICTORY_DLSS=1 where supported)",
    value: crate::streamline::live_text,
    set: through_change,
    ..Custom::PLAIN
};

pub(crate) static FRAMEGEN_UI: Custom = Custom {
    name: "framegen_ui",
    var: "VICTORY_FRAMEGEN_UI",
    choices: &crate::streamline::UI_CHOICES,
    default: "premul",
    what: "What a two-plane present tags as the interface for frame generation",
    value: || crate::streamline::ui_text().to_string(),
    set: through_change,
    ..Custom::PLAIN
};

pub(crate) static DLSS_MODE: Custom = Custom {
    name: "dlss_mode",
    var: "VICTORY_DLSS_MODE",
    choices: &crate::streamline::plan::DLSS_MODE_CHOICES,
    default: "auto",
    what: "DLSS from the next upscaling on: auto, off or a mode",
    when: "with DLSS running (VICTORY_DLSS=1 at launch); auto always",
    value: crate::streamline::dlss_mode_text,
    set: through_change,
    ..Custom::PLAIN
};

pub(crate) static TIME_OF_DAY: Custom = Custom {
    name: "time_of_day",
    var: "(title clock)",
    choices: &["0", "6", "12", "18", "22"],
    default: "",
    what: "The title's clock: an hour 0-23 or hh:mm",
    when: "with VICTORY_CONTROL_WRITE=1 and the clock's offsets in the local address file; shown only then",
    value: || super::clock::time().map_or("not readable".into(), |(h, m, s)| format!("{h:02}:{m:02}:{s:02}")),
    set: through_change,
    shown: || super::clock::hour_at().is_some(),
    ..Custom::PLAIN
};

pub(crate) static TIME_SCALE: Custom = Custom {
    name: "time_scale",
    var: "(title time scale)",
    choices: &["0.1", "0.25", "0.5", "1", "1.5", "2"],
    default: "",
    what: "The title's time scale, 0.1 to 2 (1 normal)",
    when: "with VICTORY_CONTROL_WRITE=1 and the clock's offsets in the local address file; shown only then",
    value: || super::clock::scale().map_or("not readable".into(), |v| format!("{v}")),
    set: through_change,
    shown: || super::clock::scale_at().is_some(),
    ..Custom::PLAIN
};

pub(crate) static REFLECTION_MISS: Custom = Custom {
    name: "reflection_miss",
    var: "VICTORY_REFLECTION",
    choices: &crate::reflection::LIVE_CHOICES,
    default: "launch",
    what: "What CS_RayMiss leaves: launch, black, title (the sky/probe light the title wrote) or grey:<level>",
    value: crate::reflection::live_text,
    set: through_change,
    ..Custom::PLAIN
};

pub(crate) static INDIRECT_BATCH: Custom = Custom {
    name: "indirect_batch",
    var: "VICTORY_INDIRECT_BATCH",
    choices: &["launch", "0", "1", "2"],
    default: "launch",
    what: "The indirect argument clamps' batches (a change ends any open batch)",
    value: crate::draw::live_batches_text,
    set: through_change,
    ..Custom::PLAIN
};

pub(crate) static INDIRECT_WINDOW: Custom = Custom {
    name: "indirect_window",
    var: "VICTORY_INDIRECT_WINDOW",
    choices: &["launch", "0", "1"],
    default: "launch",
    what: "The indirect argument clamps' windows (a change ends any open window)",
    value: crate::draw::live_windows_text,
    set: through_change,
    ..Custom::PLAIN
};

pub(crate) static REFRESH_WAITS_WRITERS: Custom = Custom {
    name: "refresh_waits_writers",
    var: "VICTORY_REFRESH_WAITS_WRITERS",
    choices: &["0", "1"],
    default: "0",
    what: "A refresh under another copy's writes in the air waits for them",
    value: || on_off(crate::host::refresh_waits_writers()),
    set: through_change,
    ..Custom::PLAIN
};

pub(crate) static CASCADE_ALPHA: Custom = Custom {
    name: "cascade_alpha",
    var: "VICTORY_CASCADE_ALPHA_SKIP",
    choices: &["run", "skip"],
    default: "run",
    what: "The alpha cascade shadow pass f133e35e: run, or skip (stair steps back, its tile blocks gone)",
    value: || if crate::pipeline::cascade_alpha_skipped() { "skip" } else { "run" }.to_string(),
    set: through_change,
    ..Custom::PLAIN
};

pub(crate) static WATER_INSCATTER: Custom = Custom {
    name: "water_inscatter",
    var: "VICTORY_WATER_INSCATTER",
    choices: &["null", "title"],
    default: "null",
    what: "The water's tiled transmission passes read their in-scatter s1+80 as black (null) or the title's (title)",
    value: || if crate::draw::water_inscatter_null() { "null" } else { "title" }.to_string(),
    set: through_change,
    ..Custom::PLAIN
};

pub(crate) static WATER_SCATTER: Custom = Custom {
    name: "water_scatter",
    var: "VICTORY_WATER_SCATTER",
    choices: &["null", "title"],
    default: "null",
    what: "CS_Transmission reads its in-scatter s1+40 as black (null) or the title's (title)",
    value: || if crate::draw::water_scatter_null() { "null" } else { "title" }.to_string(),
    set: through_change,
    ..Custom::PLAIN
};

pub(crate) static MESH_YZ_OLD_ONLY: Custom = Custom {
    name: "mesh_yz_old_only",
    var: "VICTORY_MESH_YZ_OLD_ONLY",
    choices: &["none"],
    default: "none",
    what: "A0-RIGHT: dev.21's mesh indirect rule for these 16-digit shader hashes only, comma-separated (the menu offers none)",
    value: crate::indirect::mesh_yz_old_only_text,
    set: through_change,
    ..Custom::PLAIN
};
