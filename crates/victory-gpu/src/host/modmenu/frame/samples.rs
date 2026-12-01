//! (tests) The approved mock-up's own pages as views, with its own sample
//! data, so that the painter's pictures can be laid beside the mock's.

use super::shapes::Icon;
use super::*;

pub(super) const CATS: [&str; 8] = ["Favourites", "Changed", "Presets", "Game", "Graphics", "Performance", "Controls", "Dev"];

pub(super) fn reading(parts: &[(bool, &str)]) -> Reading {
    Reading { parts: parts.iter().map(|(b, t)| (*b, (*t).to_owned())).collect() }
}

pub(super) fn readings(framegen: bool) -> Vec<Reading> {
    let rates = framegen.then_some((59.2, 118.4));
    let mut out = vec![fps_reading(Some(59.2), rates).unwrap()];
    out.extend([
        reading(&[(true, "16.9"), (false, " ms")]),
        reading(&[(false, "prep "), (true, "2.1")]),
        reading(&[(false, "GPU wait "), (true, "0.3")]),
        reading(&[(false, "VRAM "), (true, "9.2/13.7 GB")]),
    ]);
    out
}

pub(super) fn keyboard() -> Vec<Hint> {
    let key = |k: &'static str, text| Hint::new(&[Cap::Text(k)], text);
    vec![
        Hint::new(&[Cap::Icon(Icon::Up), Cap::Icon(Icon::Down)], "Move"),
        Hint::new(&[Cap::Icon(Icon::Left), Cap::Icon(Icon::Right)], "Change"),
        key("Enter", "Select"),
        key("Bksp", "Back"),
        key("/", "Search"),
        key("F", "Favourite"),
        key("R", "Reset"),
        Hint { right: true, ..key("Esc", "Close") },
    ]
}

pub(super) fn pad() -> Vec<Hint> {
    let key = |k: &'static str, text| Hint::new(&[Cap::Text(k)], text);
    vec![
        Hint::new(&[Cap::Icon(Icon::UpDown)], "Move"),
        Hint::new(&[Cap::Icon(Icon::LeftRight)], "Change"),
        key("A", "Select"),
        key("B", "Back"),
        Hint::new(&[Cap::Text("LB"), Cap::Text("RB")], "Category"),
    ]
}

pub(super) fn panel(chosen: usize) -> Panel {
    Panel {
        crumb: CATS[chosen].into(),
        title: CATS[chosen].into(),
        readings: readings(true),
        message: Some("Ready".into()),
        cats: CATS
            .iter()
            .enumerate()
            .map(|(i, name)| CatItem { name, count: [Some(2), Some(3)].get(i).copied().flatten(), chosen: i == chosen, line: i == 2 })
            .collect(),
        hints: keyboard(),
        ..Panel::default()
    }
}

fn toggle(label: &str, on: bool) -> Row {
    Row { value: Value::Toggle(on), steps: true, ..Row::new(RowKind::Plain, label) }
}

fn text(label: &str, value: &str) -> Row {
    Row { value: Value::Text(value.into()), steps: true, ..Row::new(RowKind::Plain, label) }
}

pub(super) fn graphics() -> Panel {
    let locked = |l: &str, v: &str| Row { disabled: true, steps: false, ..text(l, v) };
    Panel {
        count: "5 / 11".into(),
        rows: vec![
            Row::new(RowKind::Head, "Frame generation"),
            locked("Frame generation", "not ready (made ready with VICTORY_DLSS=1 where supported; run Get-DLSS.cmd)"),
            locked("DLSS mode", "not running (VICTORY_DLSS=1 at launch)"),
            Row::new(RowKind::Head, "Lighting"),
            Row { changed: true, focus: Focus::Full, ..toggle("Ambient stand-in", true) },
            Row { restart: true, ..text("Reflection misses", "title") },
            toggle("Ray node tests return no hit", false),
            Row::new(RowKind::Head, "Shadows and water"),
            toggle("Skip alpha cascade shadows", false),
            Row { favourite: true, ..toggle("Black water in-scatter (s1+80)", true) },
        ],
        scroll: Some((0, 11)),
        detail: "Ambient stand-in".into(),
        note: "default Off \u{b7} applies live \u{b7} changed: R resets".into(),
        ..panel(4)
    }
}

pub(super) fn performance() -> Panel {
    Panel {
        count: "4 / 98".into(),
        rows: vec![
            Row::new(RowKind::Note, "Experimental switches can cause glitches or crashes."),
            Row::new(RowKind::Head, "Advanced (testing only)"),
            Row::new(RowKind::Head, "Lists and copies"),
            Row { pinned: true, favourite: true, focus: Focus::Full, ..text("Lists in the air", "32") },
            Row { restart: true, ..text("Indirect batch", "1") },
            Row { changed: true, warned: true, ..text("Table slots left to their draws, frames", "12") },
            toggle("Table fills: one descriptor-copy call per table", true),
            toggle("Title descriptor copies mirrored per run", true),
            toggle("Card sends laid out in one pass", false),
            toggle("Card sends: copies overlap list recording", true),
        ],
        scroll: Some((0, 98)),
        detail: "Lists in the air".into(),
        note: "default 32 \u{b7} applies live \u{b7} experimental".into(),
        ..panel(5)
    }
}

pub(super) fn presets() -> Panel {
    let preset = |l: &str, v: &str| Row { value: Value::Text(v.into()), ..Row::new(RowKind::Preset, l) };
    Panel {
        count: "1 / 3".into(),
        rows: vec![
            Row { focus: Focus::Full, ..preset("Quality", "Frame generation off") },
            preset("Smooth", "Frame generation 2\u{d7}"),
            Row { restart: true, ..preset("RT", "Relaunch with the rt argument") },
        ],
        detail: "Quality".into(),
        note: "Changes frame generation. Enter lists it, Enter again applies.".into(),
        ..panel(2)
    }
}

pub(super) fn favourites() -> Panel {
    Panel {
        count: "1 / 2".into(),
        rows: vec![
            Row { favourite: true, tag: Some("Graphics"), focus: Focus::Full, ..toggle("Black water in-scatter (s1+80)", true) },
            Row { favourite: true, pinned: true, tag: Some("Performance"), ..text("Lists in the air", "32") },
        ],
        detail: "Black water in-scatter (s1+80)".into(),
        note: "default On \u{b7} applies live".into(),
        ..panel(0)
    }
}

pub(super) fn search() -> Panel {
    let all = [
        "Refresh waits for other writers",
        "Settles wait for landings without the submission lock",
        "Lists in front of the first one that waits are sent before the wait",
        "Pipelines that draws keep waiting for are made first",
        "Draws that would leave a hole wait for their pipeline at every scene",
        "Blocking fence waits wait for their value alone, no settle",
        "The title's flip (flip) or origin (gate; writer, writer_n: its title-memory writers) wait held until its frame landed",
        "Askings neither wait for another's arming nor for the guards' lock when theirs is done",
    ];
    // As many rows as the picture has room for: "n of 109" is then what is drawn.
    let labels = &all[..all.len().min(super::look::ROWS)];
    let key = |k: &'static str, text| Hint::new(&[Cap::Text(k)], text);
    let mut p = Panel {
        crumb: "Search".into(),
        search: Some(Search { text: "wait".into(), caret: true }),
        count: format!("{} of 109", labels.len()),
        rows: labels
            .iter()
            .enumerate()
            .map(|(i, l)| Row {
                found: l.find("wait").map(|a| (a, a + 4)),
                tag: Some("Performance"),
                focus: if i == 0 { Focus::Full } else { Focus::None },
                ..toggle(l, false)
            })
            .collect(),
        detail: labels[0].into(),
        note: "default Off \u{b7} applies live \u{b7} experimental".into(),
        hints: vec![key("type", "filter"), key("Enter", "Keep results"), key("Esc", "Clear")],
        ..panel(4)
    };
    for c in &mut p.cats {
        c.chosen = false;
    }
    p
}

pub(super) fn dev() -> Panel {
    let run = |l: &str| Row { value: Value::Text("Run".into()), ..Row::new(RowKind::Plain, l) };
    Panel {
        count: "2 / 5".into(),
        rows: vec![
            toggle("Pause frame stats in the log", false),
            Row { value: Value::Text("Capture is off".into()), disabled: true, focus: Focus::Full, ..Row::new(RowKind::Plain, "Dump next frame") },
            run("Copy live stats to clipboard"),
            Row { pinned: true, ..toggle("Frame-time overlay", false) },
            run("Export launcher settings"),
        ],
        detail: "Dump next frame".into(),
        note: "Capture is off. Turn capture on at launch to dump a frame.".into(),
        note_icon: Some(Icon::Lock),
        hints: pad(),
        pad: true,
        ..panel(7)
    }
}

/// The plate: minimal (the mock's), or full (every line there can be).
pub(super) fn hud(full: bool) -> Hud {
    let line = |name, text: &str| HudLine { name, text: text.into() };
    Hud {
        fps: Some(if full { "118 shown / 59 rendered".into() } else { "118.4 fps".into() }),
        ms: Some("8.4 ms".into()),
        lines: if full {
            vec![
                line("frame", "mean  16.9 worst  24.1"),
                line("prepare", "  12.1 ms"),
                line("copies up", "   4.2 ms    2.10 MB"),
                line("copy-back", "   7.1 ms    9.40 MB"),
                line("GPU wait", "   0.3 ms"),
                line("draws", "  5932"),
                line("not drawn", "    12 (3 being made)"),
                line("lists", "    12 / 256"),
                line("VRAM", "   9.2 / 13.7 GB"),
                line("RAM", "   9.1 GB    6.2 free"),
                line("textures", "   124 waiting"),
                line("frame gen", "on (2x frames)"),
                line("DLSS", "auto (now quality)"),
                line("changed", "     3 switches"),
                line("seat", "driver"),
                line("position", "-1234, 2346, 12"),
            ]
        } else {
            Vec::new()
        },
        pins: vec![("Lists in the air".into(), "32".into(), false), ("Frame-time overlay".into(), "Off".into(), false)],
    }
}

pub(super) fn view(p: Panel) -> View {
    View { picture: Picture::Panel(Box::new(p)), build: build_label() }
}

pub(super) fn plate(h: Hud) -> View {
    View { picture: Picture::Hud(Box::new(h)), build: build_label() }
}
