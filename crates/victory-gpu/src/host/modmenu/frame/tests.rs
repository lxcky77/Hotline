use super::font::{Baked, Face};
use super::look::{ACCENT, ACCENT_HOT, DIM, INK, Item, Layout, MUTED, PANEL_ALPHA, RAIL_ALPHA, TEXT, baked_for, layout, quads, quarters, texts};
use super::*;

/// The sizes the look is checked at: 1080p, 1440p, 2160p, wide, 720p, and some small ones.
const SIZES: [(u32, u32); 8] = [(1920, 1080), (2560, 1440), (3840, 2160), (3440, 1440), (1280, 720), (1024, 768), (800, 600), (640, 360)];

fn pages() -> Vec<(&'static str, View)> {
    vec![
        ("graphics", samples::view(samples::graphics())),
        ("performance", samples::view(samples::performance())),
        ("presets", samples::view(samples::presets())),
        ("favourites", samples::view(samples::favourites())),
        ("search", samples::view(samples::search())),
        ("dev", samples::view(samples::dev())),
        ("stress", samples::view(stress())),
        ("empty", samples::view(Panel::default())),
        ("hud", samples::plate(samples::hud(false))),
        ("hud full", samples::plate(samples::hud(true))),
        ("hud stress", samples::plate(hud_stress())),
    ]
}

/// Words too long for every place there is.
fn stress() -> Panel {
    let long = "A very long text that no place of this panel has the room for, whatever the size of the screen is, and then some more of it";
    let mut p = samples::performance();
    p.crumb = long.into();
    p.title = long.into();
    p.message = Some(long.into());
    p.detail = long.into();
    p.note = long.into();
    p.note_icon = Some(Icon::Lock);
    p.hint_warning = false;
    for (i, r) in p.rows.iter_mut().enumerate() {
        r.label = format!("{i} {long}");
        if let Value::Text(t) = &mut r.value {
            *t = format!("{i} {long}");
        }
        r.favourite = true;
        r.pinned = true;
        r.warned = true;
        r.disabled = i % 2 == 0;
        r.tag = (i % 3 == 0).then_some("Performance");
    }
    p
}

fn hud_stress() -> Hud {
    let long = "A very long name of a switch that the plate has no room for";
    let mut h = samples::hud(true);
    for l in &mut h.lines {
        l.text = long.into();
    }
    h.fps = Some(long.into());
    h.pins = (0..40).map(|i| (format!("{i} {long}"), long.to_owned(), i % 2 == 0)).collect();
    h
}

struct Piece<'a> {
    text: &'a str,
    left: f32,
    right: f32,
    top: i32,
    bottom: i32,
    room: [i32; 2],
}

fn pieces<'a>(l: &'a Layout, b: &Baked) -> Vec<Piece<'a>> {
    l.items
        .iter()
        .filter_map(|i| match i {
            Item::Text { face, track, x, baseline, text, room, .. } => {
                let f = &b.faces[face];
                // (The letters' own height: ascent and descent are a line's, with air in them.)
                let w = b.measure(*face, *track, text);
                Some(Piece { text, left: *x, right: x + w, top: baseline - (f.ascent * 0.7) as i32, bottom: baseline + (f.descent * 0.5) as i32, room: *room })
            }
            _ => None,
        })
        .collect()
}

#[test]
fn the_switch_reads_0_and_1() {
    assert!(!parse(None) && !parse(Some("0")) && !parse(Some("2")) && !parse(Some("")));
    assert!(parse(Some("1")) && parse(Some(" 1 ")));
}

/// Without the switch: nothing is shown, nothing is made, no line is added, no letter is drawn.
#[test]
fn off_is_the_old_path() {
    assert!(!asked() && !active() && !shown());
    assert_eq!(drawer::Drawer::new().resources(), 0);
    assert!(line(60.0).is_none());
    assert!(!font::any_asked_for(), "the presenter's atlas was asked for");
    crate::host::modmenu::publish_dropped(3.0);
    assert_eq!(crate::host::modmenu::dropped(), None, "a store without the switch");
}

#[test]
fn the_panel_is_760_wide_at_1080p_and_the_same_share_of_larger_screens() {
    let view = samples::view(samples::graphics());
    let at = |size| layout(&view, &baked_for(size), size);
    assert_eq!(at((1920, 1080)).panel, [48, 48, 48 + 760, 48 + 676]);
    assert_eq!(at((3840, 2160)).panel, [96, 96, 96 + 1520, 96 + 1352]);
    assert_eq!(at((2560, 1440)).panel, [60, 60, 60 + 950, 60 + 845]);
    // A wide screen does not make it wider; 720p keeps the 1080p size and moves it to fit.
    assert_eq!(at((3440, 1440)).panel, at((2560, 1440)).panel);
    let small = at((1280, 720)).panel;
    assert_eq!((small[2] - small[0], small[3] - small[1]), (760, 676));
    assert_eq!([(1920, 1080), (2560, 1440), (3840, 2160), (3440, 1440), (1280, 720)].map(quarters), [4, 5, 8, 5, 4]);
    // The passive plate.
    let plate = layout(&samples::plate(samples::hud(false)), &baked_for((1920, 1080)), (1920, 1080));
    assert_eq!((plate.panel[0], plate.panel[1], plate.panel[2] - plate.panel[0]), (48, 48, 360));
}

#[test]
fn everything_is_inside_the_panel_and_the_panel_inside_the_screen() {
    for size in SIZES {
        let b = baked_for(size);
        for (name, view) in pages() {
            let l = layout(&view, &b, size);
            let [x0, y0, x1, y1] = l.panel;
            assert!(x0 >= 0 && y0 >= 0 && x1 as u32 <= size.0 && y1 as u32 <= size.1, "{name} {size:?}: {:?}", l.panel);
            let q = quads(&l, &b);
            assert!(q.len() <= paint::MAX_QUADS);
            for q in q {
                assert!(q.rect.iter().all(|v| v.fract() == 0.0), "whole pixels");
                let [x, y, w, h] = q.rect;
                assert!(x >= x0 as f32 && y >= y0 as f32 && x + w <= x1 as f32 && y + h <= y1 as f32, "{name} {size:?}: {:?} outside {:?}", q.rect, l.panel);
                assert!(q.uv.iter().all(|u| (0.0..=1.0).contains(u)));
            }
        }
    }
}

#[test]
fn no_text_leaves_its_box_or_lies_over_another() {
    for size in SIZES {
        let b = baked_for(size);
        for (name, view) in pages() {
            let l = layout(&view, &b, size);
            let all = pieces(&l, &b);
            for p in &all {
                assert!(p.left >= p.room[0] as f32 - 1.0 && p.right <= p.room[1] as f32 + 1.5, "{name} {size:?}: {:?} past its box", p.text);
            }
            for (i, a) in all.iter().enumerate() {
                for c in &all[i + 1..] {
                    let apart = a.right <= c.left + 1.5 || c.right <= a.left + 1.5 || a.bottom <= c.top || c.bottom <= a.top;
                    assert!(apart, "{name} {size:?}: {:?} over {:?}", a.text, c.text);
                }
            }
        }
    }
    // A label uses what its value leaves: with a short value this one is whole, beside a long one it is cut.
    let b = baked_for((1920, 1080));
    let whole = |value: &str| {
        let row = Row { value: Value::Text(value.into()), ..Row::new(RowKind::Plain, "Title descriptor copies mirrored per run") };
        texts(&layout(&samples::view(Panel { rows: vec![row], ..Panel::default() }), &b, (1920, 1080))).contains(&"Title descriptor copies mirrored per run")
    };
    assert!(whole("12") && !whole("not ready (made ready with a switch)"));
    // The control that must fail: the longest label, not cut, is past its box.
    let b = baked_for((1920, 1080));
    let p = stress();
    assert!(b.measure(Face::Label, 0.0, &p.rows[3].label) > 276.0);
}

#[test]
fn ten_rows_of_forty_show_and_the_focused_one_is_filled() {
    let size = (1920, 1080);
    let l = layout(&samples::view(samples::performance()), &baked_for(size), size);
    let fills: Vec<[i32; 4]> = l.items.iter().filter_map(|i| if let Item::Rect { r, color } = i { (*color == ACCENT && r[2] - r[0] > 300).then_some(*r) } else { None }).collect();
    assert_eq!(fills.len(), 1);
    // The fourth of the rows: 48 + 2 + 52 + 32 + 40 + 3 * 40.
    assert_eq!((fills[0][1], fills[0][3] - fills[0][1]), (48 + 2 + 52 + 32 + 40 + 120, 40));
    let count = l.items.iter().filter(|i| matches!(i, Item::Text { text, .. } if ["On", "Off", "32", "1", "12"].contains(&text.as_str()))).count();
    assert_eq!(count, 7, "each of the seven rows that has a value shows it");
}

/// The words that must not be drawn anywhere (the old title, badge and names).
fn banned_words(l: &Layout) -> Vec<&'static str> {
    let joined = texts(l).join("\n");
    ["Mod menu", "MENU", "MOD8", "VICTORY", "Victory", "Mod8", "Mangrove"].into_iter().filter(|b| joined.contains(b)).collect()
}

#[test]
fn the_only_name_is_hotline_and_the_page_is_beside_it_smaller() {
    let size = (1920, 1080);
    let b = baked_for(size);
    for (name, view) in pages().into_iter().filter(|p| !p.0.starts_with("hud")) {
        let mut l = layout(&view, &b, size);
        assert_eq!(texts(&l).iter().filter(|t| t.contains("HOTLINE")).count(), 1, "{name}");
        assert_eq!(banned_words(&l), Vec::<&str>::new(), "{name}");
        // The control that must fail: the old titles and badge are found when drawn.
        let old = |text: &str| Item::Text { face: Face::Title, track: 0.0, x: 0.0, baseline: 0, color: TEXT, text: text.into(), room: [0, 900] };
        l.items.extend([old("Mod menu"), old("MENU"), old("MOD8  /  GAME"), old("Mangrove")]);
        assert_eq!(banned_words(&l), vec!["Mod menu", "MENU", "MOD8", "Mangrove"], "{name}");
    }
    let l = layout(&samples::view(samples::graphics()), &b, size);
    let find = |face: Face| {
        l.items
            .iter()
            .find_map(|i| match i {
                Item::Text { face: f, x, baseline, text, .. } if *f == face => Some((*x, *baseline, text.clone())),
                _ => None,
            })
            .unwrap()
    };
    let (title, crumb) = (find(Face::Title), find(Face::Crumb));
    assert_eq!((title.2.as_str(), crumb.2.as_str()), ("HOTLINE", "Graphics"));
    assert!(crumb.0 > title.0 + b.measure(Face::Title, 0.2, "HOTLINE"));
    assert!(title.1.abs_diff(crumb.1) <= 2, "on one line");
    assert!(Face::Crumb.spec().0 < Face::Title.spec().0);
}

#[test]
fn the_build_number_is_on_the_bottom_hint_line_and_a_long_label_is_cut() {
    for size in SIZES {
        let b = baked_for(size);
        for label in ["abc123def", "a label of a build that is much longer than any line of hints has ever had the room for, and more"] {
            let mut view = samples::view(samples::graphics());
            view.build = label.into();
            let l = layout(&view, &b, size);
            let all = pieces(&l, &b);
            let hits: Vec<&Piece> = all.iter().filter(|p| p.text.starts_with("build ")).collect();
            assert_eq!(hits.len(), 1, "{size:?}");
            let lowest = all.iter().map(|p| p.bottom).max().unwrap();
            assert!(lowest - hits[0].bottom <= 3, "on the lowest line");
            assert!(hits[0].right <= l.panel[2] as f32);
        }
        let mut view = samples::view(samples::graphics());
        view.build.clear();
        assert!(!texts(&layout(&view, &b, size)).iter().any(|t| t.starts_with("build")));
    }
}

#[test]
fn every_hint_of_the_mock_is_drawn_whole() {
    let size = (1920, 1080);
    let b = baked_for(size);
    let l = layout(&samples::view(samples::graphics()), &b, size);
    let drawn = texts(&l);
    for want in ["Move", "Change", "Select", "Back", "Search", "Favourite", "Reset", "Close", "Enter", "Bksp", "/", "F", "R", "Esc"] {
        assert!(drawn.contains(&want), "{want}");
    }
    let l = layout(&samples::view(samples::dev()), &b, size);
    for want in ["Move", "Change", "Select", "Back", "Category", "A", "B", "LB", "RB"] {
        assert!(texts(&l).contains(&want), "{want}");
    }
}

#[test]
fn a_message_takes_the_place_of_the_last_readings_and_ready_never_does() {
    let size = (1920, 1080);
    let b = baked_for(size);
    let drawn = |message: Option<&str>| {
        let mut p = samples::graphics();
        p.message = message.map(str::to_owned);
        texts(&layout(&samples::view(p), &b, size)).join("|")
    };
    let all = drawn(None);
    assert!(all.contains("118|") && all.contains(" rendered") && all.contains("9.2/13.7 GB"));
    // Shown first, then rendered.
    assert!(all.find("118").unwrap() < all.find("59").unwrap());
    // All the readings stay beside "Ready" (it is left out when they need the room).
    assert!(drawn(Some(look::READY)).contains("9.2/13.7 GB"));
    let said = drawn(Some("Set Ambient stand-in = estimate (live)"));
    assert!(said.contains("Set Ambient stand-in = estimate (live)"), "{said}");
    assert!(said.contains("118|") && !said.contains("9.2/13.7 GB"), "{said}");
    // Without frame generation there is room for both.
    let mut p = samples::graphics();
    p.readings = samples::readings(false);
    let off = texts(&layout(&samples::view(p), &b, size)).join("|");
    assert!(off.contains("Ready") && off.contains("59.2") && off.contains("9.2/13.7 GB") && !off.contains("rendered"), "{off}");
}

#[test]
fn a_toggle_says_its_state_by_shape_word_and_place() {
    let size = (1920, 1080);
    let b = baked_for(size);
    let look = |on: bool, focus: Focus, disabled: bool| {
        let row = Row { value: Value::Toggle(on), focus, disabled, ..Row::new(RowKind::Plain, "A row") };
        let p = Panel { rows: vec![row], ..Panel::default() };
        let l = layout(&samples::view(p), &b, size);
        // The knob: a 12 x 12 square of the value's cell.
        let knob = l.items.iter().rev().find_map(|i| if let Item::Rect { r, color } = i { (r[2] - r[0] == 12 && r[3] - r[1] == 12).then_some((r[0], *color)) } else { None }).unwrap();
        // The track: filled (one 40 x 22 rectangle), or a frame of four.
        let filled = l.items.iter().find_map(|i| if let Item::Rect { r, color } = i { (r[2] - r[0] == 40 && r[3] - r[1] == 22).then_some(*color) } else { None });
        let word = texts(&l).into_iter().find(|t| *t == "On" || *t == "Off").unwrap().to_owned();
        (knob, filled, word)
    };
    let (off, on) = (look(false, Focus::None, false), look(true, Focus::None, false));
    assert_eq!((off.1, off.2.as_str(), off.0.1), (None, "Off", MUTED));
    assert_eq!((on.1, on.2.as_str(), on.0.1), (Some(ACCENT), "On", INK));
    assert_eq!(on.0.0 - off.0.0, 18, "the knob moves");
    let (f_off, f_on) = (look(false, Focus::Full, false), look(true, Focus::Full, false));
    assert_eq!((f_off.1, f_off.0.1), (None, INK));
    assert_eq!((f_on.1, f_on.0.1), (Some(INK), ACCENT));
    // The outline of a row the rail has taken from keeps the plain toggle.
    assert_eq!(look(true, Focus::Outline, false), on);
    assert_ne!(look(false, Focus::None, true).0.1, f_off.0.1);
}

#[test]
fn a_rows_marks_have_their_colours() {
    let size = (1920, 1080);
    let b = baked_for(size);
    let colors = |r: Row| {
        let l = layout(&samples::view(Panel { rows: vec![r], ..Panel::default() }), &b, size);
        let find = |t: &str| l.items.iter().find_map(|i| if let Item::Text { text, color, .. } = i { (text == t).then_some(*color) } else { None });
        let icons: Vec<Icon> = l.items.iter().filter_map(|i| if let Item::Icon { icon, .. } = i { Some(*icon) } else { None }).collect();
        (find("A row"), find("5"), icons)
    };
    let row = || Row { value: Value::Text("5".into()), steps: true, ..Row::new(RowKind::Plain, "A row") };
    // (The legend has its own triangle.)
    let legend = vec![Icon::Warn, Icon::WarnMark];
    assert_eq!(colors(row()), (Some(TEXT), Some(TEXT), legend.clone()));
    assert_eq!(colors(Row { changed: true, ..row() }).1, Some(ACCENT_HOT));
    let dis = colors(Row { disabled: true, ..row() });
    assert_eq!((dis.0, dis.1), (Some(DIM), Some(DIM)));
    assert!(dis.2.contains(&Icon::Lock));
    let focused = colors(Row { focus: Focus::Full, ..row() });
    assert_eq!((focused.0, focused.1), (Some(INK), Some(INK)));
    assert!(focused.2.contains(&Icon::ChevLeft) && focused.2.contains(&Icon::ChevRight));
    assert!(!colors(Row { focus: Focus::Full, steps: false, ..row() }).2.contains(&Icon::ChevLeft), "no chevrons on a row that does not step");
    assert!(colors(Row { favourite: true, ..row() }).2.contains(&Icon::Star));
    assert!(colors(Row { kind: RowKind::Nav, ..row() }).2.contains(&Icon::ChevRight));
    assert_eq!(colors(Row { warned: true, ..row() }).2.iter().filter(|i| **i == Icon::Warn).count(), 2);
}

#[test]
fn missing_data_is_never_drawn() {
    let size = (1920, 1080);
    let b = baked_for(size);
    let l = layout(&samples::view(Panel::default()), &b, size);
    let drawn = texts(&l);
    // The fixed words only: the name, the legend, the build.
    assert_eq!(drawn, ["HOTLINE", "changed since launch", "experimental value", "RESTART", "needs a relaunch", format!("build {}", build_label()).as_str()]);
    let bare = layout(&samples::plate(Hud::default()), &b, size);
    assert_eq!(texts(&bare), ["PINNED", "P pins a row"]);
    for (name, view) in pages() {
        for t in texts(&layout(&view, &b, size)) {
            assert!(!t.contains("NaN") && !t.contains("inf ") && !t.trim().is_empty(), "{name}: {t:?}");
        }
    }
}

#[test]
fn the_plate_cuts_long_names_fits_720p_and_keeps_its_columns() {
    for size in SIZES {
        let b = baked_for(size);
        let l = layout(&samples::plate(hud_stress()), &b, size);
        let drawn = texts(&l);
        // One line each, cut with the ellipsis: as many value texts as lines.
        assert_eq!(drawn.iter().filter(|t| t.starts_with("A very")).count(), drawn.iter().filter(|t| t.ends_with('\u{2026}') && t.starts_with("A very")).count());
        assert!(l.panel[3] as u32 <= size.1, "{size:?}");
    }
    let size = (1280, 720);
    let b = baked_for(size);
    let full = layout(&samples::plate(samples::hud(true)), &b, size);
    assert_eq!(full.quarters, 4, "at full size");
    // Every line and both pinned rows are there.
    for l in samples::hud(true).lines {
        assert!(texts(&full).contains(&l.name) && texts(&full).contains(&l.text.as_str()), "{}", l.name);
    }
    assert!(texts(&full).contains(&"Lists in the air") && texts(&full).contains(&"Frame-time overlay"));
    // The values begin at one column, whatever they are.
    let places = |h: Hud| -> Vec<i32> {
        let values: Vec<String> = h.lines.iter().map(|l| l.text.clone()).collect();
        let l = layout(&samples::plate(h), &b, size);
        l.items.iter().filter_map(|i| if let Item::Text { text, x, .. } = i { values.contains(text).then_some((*x * 4.0) as i32) } else { None }).collect()
    };
    let a = places(samples::hud(true));
    assert!(a.len() >= 16 && a.iter().all(|x| *x == a[0]), "{a:?}");
    let mut other = samples::hud(true);
    for l in &mut other.lines {
        l.text = "     0".into();
    }
    assert_eq!(places(other)[0], a[0]);
}

/// The plate is never more to draw than the panel.
#[test]
fn the_plate_draws_less_than_the_panel() {
    let size = (1920, 1080);
    let b = baked_for(size);
    let n = |v: &View| {
        let l = layout(v, &b, size);
        let area = (l.panel[2] - l.panel[0]) * (l.panel[3] - l.panel[1]);
        (quads(&l, &b).len(), area)
    };
    let panel = n(&samples::view(samples::performance()));
    let full = n(&samples::plate(samples::hud(true)));
    let minimal = n(&samples::plate(samples::hud(false)));
    assert!(full.0 < panel.0 && full.1 < panel.1 / 2, "{full:?} {panel:?}");
    assert!(minimal.0 < full.0 && minimal.1 < full.1);
}

#[test]
fn the_alphas_are_the_approved_ones() {
    assert_eq!((PANEL_ALPHA, RAIL_ALPHA), (0.90, 0.94));
    assert_eq!((look::BACKGROUND.3, look::RAIL.3), (230, 240));
    let l = layout(&samples::view(samples::graphics()), &baked_for((1920, 1080)), (1920, 1080));
    for i in &l.items {
        if let Item::Text { color, .. } | Item::Icon { color, .. } = i {
            assert_eq!(color.3, 255, "letters and icons are opaque");
        }
    }
}

#[test]
fn the_frame_rate_is_the_one_the_player_sees() {
    let text = |frame, rates| fps_reading(frame, rates).map(|r| r.parts.into_iter().map(|p| p.1).collect::<String>());
    assert_eq!(text(Some(59.4), Some((59.2, 118.4))).as_deref(), Some("118 fps shown / 59 rendered"));
    assert_eq!(text(Some(59.6), None).as_deref(), Some("59.6 fps"));
    assert_eq!(text(Some(30.0), Some((0.0, 0.0))).as_deref(), Some("30.0 fps"));
    assert_eq!(text(None, None), None);
    assert_eq!(text(None, Some((40.0, 80.0))).as_deref(), Some("80 fps shown / 40 rendered"));
}

#[test]
fn a_same_view_is_not_a_new_generation() {
    set_mode(Mode::Hidden);
    let view = samples::view(samples::graphics());
    publish(view.clone());
    let (a, _) = current().unwrap();
    publish(view.clone());
    assert_eq!(current().unwrap().0, a);
    publish(samples::view(samples::performance()));
    assert!(current().unwrap().0 > a);
}

#[test]
fn a_new_size_makes_a_new_layout_and_a_new_format_a_new_pipeline() {
    assert_eq!(change::<u32>(None, (1, (1920, 1080))), Change::First);
    assert_eq!(change(Some((1u32, (1920, 1080))), (1, (1920, 1080))), Change::Same);
    assert_eq!(change(Some((1u32, (1920, 1080))), (1, (1280, 720))), Change::Size);
    assert_eq!(change(Some((1u32, (1920, 1080))), (2, (1920, 1080))), Change::Format);
}

#[test]
fn a_resize_or_scale_change_makes_a_new_slot_generation() {
    let view = samples::view(samples::graphics());
    let mut cache = drawer::MadeCache::new();
    let mut at = |generation, size: (u32, u32)| cache.slot_generation(generation, &view, &baked_for(size), size);
    let a = at(5, (1280, 720));
    assert_eq!(at(5, (1280, 720)), a, "the same view and size: the slots keep their quads");
    let b = at(5, (1920, 1080));
    let c = at(5, (3840, 2160));
    let d = at(6, (3840, 2160));
    let e = at(6, (1280, 720));
    assert!(a >= 1 && a < b && b < c && c < d && d < e, "never a number used before");
    assert_eq!(cache.rebuilds(), 5);
}

#[test]
fn a_retired_atlas_goes_on_its_fence_not_after_a_count_of_records() {
    let mut retired = vec![(40u64, "old atlas")];
    for _ in 0..1000 {
        paint::prune_retired(&mut retired, 39);
    }
    assert_eq!(retired.len(), 1, "the old rule dropped it after 256 records");
    paint::prune_retired(&mut retired, 40);
    assert!(retired.is_empty());
}

/// `VICTORY_BUILD_LABEL` at build time replaces both the commit and the
/// branch a build names itself with, in both build scripts.
#[test]
fn a_labelled_build_names_neither_commit_nor_branch() {
    mod script {
        include!("../../../../build_label.rs");
    }
    use script::pick_label;
    assert_eq!(pick_label(None, "work/branch"), "work/branch", "unset: as today");
    assert_eq!(pick_label(Some("  "), "165daaf70"), "165daaf70", "blank counts as unset");
    assert_eq!(pick_label(Some("0.4.5"), "work/branch"), "0.4.5");
    // Every value the scripts take from git for the exe's text goes through it.
    let scripts = [
        std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/build.rs")).unwrap(),
        std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../apps/victory/build.rs")).unwrap(),
    ];
    let bare = |text: &str| {
        text.lines().filter(|l| l.contains("git(&[\"rev-parse\"") && !l.contains("--git-dir") && !l.contains("pick_label(")).count()
    };
    for s in &scripts {
        assert_eq!(bare(s), 0, "a name from git that a label does not replace");
    }
    // The control that must fail: the line the review found.
    assert_eq!(bare("    let commit = git(&[\"rev-parse\", \"--short=9\", \"HEAD\"]).unwrap_or_default();"), 1);
}

/// What a change of the picture costs on the menu's side of the presenter
/// (layout and quads; a frame without a change does neither).
#[test]
fn the_cost_of_a_changed_picture() {
    let size = (1920, 1080);
    let b = baked_for(size);
    for (name, view) in pages().into_iter().filter(|p| ["performance", "search", "hud full", "hud"].contains(&p.0)) {
        let began = std::time::Instant::now();
        let mut n = 0;
        for _ in 0..50 {
            n = quads(&layout(&view, &b, size), &b).len();
        }
        eprintln!("{name}: {n} quads, {:.0} us a rebuild", began.elapsed().as_secs_f64() * 1e6 / 50.0);
        assert!(n <= paint::MAX_QUADS);
    }
}

// ---------------------------------------------------------------------
// Review 5: golden draw lists, and the drawer's wiring.

/// The draw list as text, one item to a line.
fn describe(l: &Layout, size: (u32, u32)) -> String {
    let mut out = format!("size {}x{} quarters {} panel {:?}\n", size.0, size.1, l.quarters, l.panel);
    for item in &l.items {
        out.push_str(&format!("{item:?}\n"));
    }
    out
}

fn golden_path(name: &str) -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden/modmenu-frame").join(name)
}

/// Whether `text` is the golden file `name` (`VICTORY_FRAME_GOLDEN_BLESS=1` writes it).
fn golden_is(name: &str, text: &str) -> bool {
    let path = golden_path(name);
    if std::env::var_os("VICTORY_FRAME_GOLDEN_BLESS").is_some() {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, text).unwrap();
    }
    let want = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e} (VICTORY_FRAME_GOLDEN_BLESS=1 writes it)", path.display()));
    text.replace("\r\n", "\n") == want.replace("\r\n", "\n")
}

/// The three layouts of the first page, interactive at two sizes and the
/// plate, as draw lists that do not change by accident. (They depend on the
/// fonts the system gives; bless again on a machine with others.) Each has a
/// must-fail: the same view with one row's words changed is not the file.
#[test]
fn the_panel_and_the_plate_as_draw_lists() {
    // (A fixed build text: the real one is the commit's.)
    let fixed = |mut v: View| {
        v.build = "golden".into();
        v
    };
    let panel = fixed(samples::view(samples::graphics()));
    let mut moved = samples::graphics();
    moved.rows[1].label.push('!');
    let moved = fixed(samples::view(moved));
    let plate = fixed(samples::plate(samples::hud(true)));
    let mut other = samples::hud(true);
    other.lines.pop();
    let other = fixed(samples::plate(other));
    for (name, view, changed, size) in [
        ("main-1280x720-interactive.txt", &panel, &moved, (1280, 720)),
        ("main-3840x2160-interactive.txt", &panel, &moved, (3840, 2160)),
        ("main-1280x720-passive.txt", &plate, &other, (1280, 720)),
    ] {
        let b = baked_for(size);
        assert!(golden_is(name, &describe(&layout(view, &b, size), size)), "{name}");
        assert!(!golden_is_without_writing(name, &describe(&layout(changed, &b, size), size)), "{name}: a changed picture must not match");
    }
}

fn golden_is_without_writing(name: &str, text: &str) -> bool {
    let want = std::fs::read_to_string(golden_path(name)).unwrap_or_default();
    text.replace("\r\n", "\n") == want.replace("\r\n", "\n")
}

/// The drawer hands the painter the layout's number (`made.layout_generation`),
/// by the one call that is there: not the view's generation, which a resize
/// leaves as it was.
#[test]
fn the_drawer_keys_the_painters_slots_by_the_layout() {
    let source = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/src/host/modmenu/frame/drawer.rs")).unwrap();
    let wired = |text: &str| {
        let calls: Vec<&str> = text.lines().filter(|l| l.contains("painter.record(")).collect();
        calls.len() == 1 && calls[0].contains("made.layout_generation") && !calls[0].contains(", generation")
    };
    assert!(wired(&source), "painter.record must take made.layout_generation, once");
    // The control that must fail: the line as it was before.
    let old = source.replace("made.layout_generation", "generation");
    assert!(!wired(&old));
    // And the drawer has no other way to the painter's record.
    assert_eq!(source.matches("self.made.record(").count(), 1);
}

/// In the search the chip with the row's category gives way when it would
/// take more than a third of a long label; a short label keeps it.
#[test]
fn the_search_chip_is_dropped_where_it_would_cut_the_label() {
    let size = (1920, 1080);
    let b = baked_for(size);
    let drawn = |label: &str, tag: Option<&'static str>| {
        let mut p = samples::search();
        p.rows.truncate(1);
        p.rows[0].label = label.into();
        p.rows[0].found = None;
        p.rows[0].tag = tag;
        texts(&layout(&samples::view(p), &b, size)).iter().any(|t| *t == "Zebra")
    };
    let long = "Lists in front of the first one that waits are sent before the wait and more";
    assert!(drawn("Refresh waits", Some("Zebra")), "control: a short label keeps its chip");
    assert!(!drawn(long, Some("Zebra")), "a long label loses the chip, not its words");
    let mut p = samples::search();
    p.rows.truncate(1);
    p.rows[0].label = long.into();
    p.rows[0].found = None;
    p.rows[0].tag = None;
    let plain = texts(&layout(&samples::view(p), &b, size)).join("|");
    assert!(plain.contains("Lists in front of the first one"), "{plain}");
}

/// Regression test: `Drawer::record` must never retain COM references to
/// swap-chain back buffers via `list.keep(back)`, and `Drawer::resizing()`
/// must stay wired before `ResizeBuffers`.
#[test]
fn the_drawer_never_retains_back_buffers_across_resize() {
    let drawer = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/src/host/modmenu/frame/drawer.rs")).unwrap();
    let code_lines: Vec<&str> = drawer.lines().filter(|l| !l.trim_start().starts_with("//")).collect();
    assert!(
        !code_lines.iter().any(|l| l.contains("keep(back)") || l.contains("keep(&back)")),
        "Drawer::record must not keep swap-chain back buffers (breaks ResizeBuffers)"
    );
    assert!(drawer.contains("pub(crate) fn resizing(&mut self)"), "Drawer::resizing must exist");
    let mut d = drawer::Drawer::new();
    d.resizing();
    assert_eq!(d.resources(), 0);
}
