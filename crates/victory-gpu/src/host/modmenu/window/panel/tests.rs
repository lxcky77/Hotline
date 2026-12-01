//! Each test has a thread of its own, and so a menu of its own. The switches
//! are the process's: each test that changes one takes one no other does.

use super::*;
use crate::host::modmenu::frame::look::{baked_for, layout, texts};
use crate::host::modmenu::frame::warp;

struct Menu(HWND);

impl Menu {
    fn new() -> Menu {
        let hwnd = create_window_as(Kind::Overlay { tell: false });
        assert!(!hwnd.is_null());
        STATE.with_borrow_mut(|s| {
            *s = State::new();
            s.launched = launched_now();
        });
        Menu(hwnd)
    }

    /// A key of the keyboard; false when it closes the menu.
    fn key(&self, vk: u16) -> bool {
        key(self.0, vk, false, false)
    }

    fn keys(&self, vks: &[u16]) {
        for &vk in vks {
            assert!(self.key(vk), "key {vk:#x} closed the menu");
        }
    }

    fn type_text(&self, text: &str) {
        for c in text.bytes() {
            self.keys(&[u16::from(c.to_ascii_uppercase())]);
        }
    }

    fn panel(&self) -> Panel {
        STATE.with_borrow_mut(|s| s.panel(self.0))
    }

    fn cat(&self, cat: Cat) -> &Menu {
        set_cat(self.0, cat);
        STATE.with_borrow_mut(|s| s.zone = Zone::List);
        self
    }

    /// Onto the row whose label is `label`, by the keys.
    fn onto(&self, label: &str) {
        self.keys(&[VK_HOME]);
        for _ in 0..200 {
            if current(self.0).is_some_and(|e| e.label == label) {
                return;
            }
            self.keys(&[VK_DOWN]);
        }
        panic!("{label:?} is not on this page");
    }

    fn value(&self) -> String {
        current(self.0).map(|e| e.value_text()).unwrap_or_default()
    }

    fn message(&self) -> String {
        STATE.with_borrow(|s| s.message.as_ref().map(|m| m.text.clone()).unwrap_or_default())
    }
}

impl Drop for Menu {
    fn drop(&mut self) {
        // SAFETY: the test's own window.
        unsafe { DestroyWindow(self.0) };
    }
}

const F: u16 = 0x46;
const P: u16 = 0x50;
const R: u16 = 0x52;
const SLASH: u16 = 0x6F;

fn focused(p: &Panel) -> &frame::Row {
    p.rows.iter().find(|r| r.focus != Focus::None).expect("a focused row")
}

#[test]
fn the_rail_is_the_mocks() {
    let m = Menu::new();
    let p = m.panel();
    let names: Vec<&str> = p.cats.iter().map(|c| c.name).collect();
    assert_eq!(names, ["Favourites", "Changed", "Presets", "Game", "Graphics", "Performance", "Controls", "Dev"]);
    assert!(frame::dev_build(), "Dev only in a build without a public label");
    assert_eq!((p.cats[0].count, p.cats[1].count), (Some(0), Some(0)));
    assert!(p.cats[2].line && p.cats.iter().filter(|c| c.line).count() == 1, "a line above Presets");
    // It opens on Graphics with the rail holding the keys.
    assert!(p.rail && p.cats[4].chosen && p.title == "Graphics" && p.crumb == "Graphics");
    assert_eq!(focused(&p).focus, Focus::Outline);
    assert_eq!(p.count, "2 / 11");
}

#[test]
fn the_pages_have_the_mocks_sections() {
    let m = Menu::new();
    let heads = |cat| -> Vec<String> {
        m.cat(cat);
        let list = STATE.with_borrow(|s| s.entries(m.0));
        list.into_iter().filter(|e| e.kind == RowKind::Head).map(|e| e.label).collect()
    };
    assert_eq!(heads(Cat::Graphics), ["Frame generation", "Lighting", "Shadows and water"]);
    assert_eq!(heads(Cat::Performance), ["Advanced (testing only)", "Lists and copies", "Textures and files", "Guards and memory", "Pipelines"]);
    m.cat(Cat::Performance);
    let p = m.panel();
    assert_eq!((p.rows[0].kind, p.rows[0].label.as_str()), (RowKind::Note, "Experimental switches can cause glitches or crashes."));
    // Every row of the window's page is here, and no other.
    let list = STATE.with_borrow(|s| s.entries(m.0));
    let mine: Vec<Action> = list.iter().filter_map(|e| e.action).filter(|a| *a != Action::PerfWarning).collect();
    let window: Vec<Action> = rows(Page::AdvancedPerformance).into_iter().map(|r| r.0).collect();
    assert_eq!(mine.len(), window.len());
    assert!(window.iter().all(|a| mine.contains(a)));
}

/// Every row of every page is drawn with its name and its value: whole where
/// the cell has the room, else its start and the ellipsis.
#[test]
fn every_row_keeps_its_value() {
    let m = Menu::new();
    let size = (1920, 1080);
    let b = baked_for(size);
    let mut seen = 0;
    for cat in Cat::ALL {
        m.cat(cat);
        let list = STATE.with_borrow(|s| s.entries(m.0));
        for from in (0..list.len()).step_by(look::ROWS) {
            STATE.with_borrow_mut(|s| (s.idx, s.off) = (from, from));
            let p = m.panel();
            let off = STATE.with_borrow(|s| s.off);
            let l = layout(&View { picture: Picture::Panel(Box::new(p.clone())), build: String::new() }, &b, size);
            let drawn = texts(&l);
            for (row, e) in p.rows.iter().zip(&list[off..]) {
                assert_eq!(row.label, e.label);
                // (The value the panel was made with: another test of this process may have changed it since.)
                let value = match &row.value {
                    Value::None => String::new(),
                    Value::Toggle(on) => state(*on).to_owned(),
                    Value::Text(t) | Value::Editor(t, _) => t.clone(),
                };
                assert_eq!(value.is_empty(), e.value_text().is_empty(), "{}", e.label);
                if value.is_empty() || !e.focusable() {
                    continue;
                }
                seen += 1;
                let whole = drawn.contains(&value.as_str());
                let cut = drawn.iter().any(|t| t.ends_with('\u{2026}') && value.starts_with(t.trim_end_matches('\u{2026}')) && t.chars().count() > 5);
                assert!(whole || cut, "{:?} of {:?} lost: {drawn:?}", value, e.label);
                // Short values are never cut.
                assert!(whole || value.chars().count() > 12, "{value:?} cut");
            }
        }
    }
    assert!(seen > 100, "{seen}");
}

#[test]
fn a_row_that_has_no_data_is_not_drawn() {
    let m = Menu::new();
    // A favourite and a pin of a switch that is not there: kept, not listed, not counted.
    STATE.with_borrow_mut(|s| {
        s.kept.favourites = vec!["no_such_switch".into(), "ambient".into()];
        s.kept.pins = vec!["no_such_switch".into(), "ambient".into()];
    });
    m.cat(Cat::Favourites);
    let p = m.panel();
    assert_eq!((p.rows.len(), p.cats[0].count), (1, Some(1)));
    assert_eq!(STATE.with_borrow(|s| s.pinned(m.0).len()), 1);
    // The frame cap is locked without an uncapped launch; it says so and does nothing.
    m.cat(Cat::Game).onto("Frame cap");
    let p = m.panel();
    assert!(focused(&p).disabled && !focused(&p).steps && p.note.starts_with("Locked"));
    m.keys(&[VK_RETURN]);
    assert!(m.message().starts_with("Locked"));
    // No "Controls" backend in a test: one disabled row with its reason.
    m.cat(Cat::Controls);
    let p = m.panel();
    assert_eq!(p.rows.len(), 1);
    assert!(p.rows[0].disabled && p.note.contains("[controls]"));
    // Nothing is changed: the category says so, with no "Reset all".
    m.cat(Cat::Changed);
    let p = m.panel();
    assert!(p.rows.is_empty() || p.rows.iter().skip(1).all(|r| r.changed));
}

#[test]
fn experimental_values_wait_for_enter() {
    let m = Menu::new();
    m.cat(Cat::Performance).onto("Card sends laid out in one pass");
    assert_eq!((m.value(), switch_value(&current(m.0).unwrap().id.unwrap()).unwrap()), ("Off".into(), "0".into()));
    let name = current(m.0).unwrap().id.unwrap();
    // Right arms it: nothing is set yet, and the hints and the detail say what is next.
    m.keys(&[VK_RIGHT]);
    assert_eq!(switch_value(&name).unwrap(), "0");
    let p = m.panel();
    assert!(p.hint_warning && p.note_icon == Some(Icon::Warn) && p.note.contains("Enter confirms On"));
    assert_eq!(p.hints.iter().map(|h| h.text).collect::<Vec<_>>(), ["Confirm", "Cancel"]);
    // Esc cancels, and the menu stays.
    m.keys(&[VK_ESCAPE]);
    assert!(!m.panel().hint_warning && switch_value(&name).unwrap() == "0");
    // Enter twice: set; the row is changed, warned, and listed under Changed.
    m.keys(&[VK_RETURN, VK_RETURN]);
    assert_eq!(switch_value(&name).unwrap(), "1");
    assert!(m.message().contains("= On (live)"), "{}", m.message());
    let p = m.panel();
    assert!(focused(&p).changed && focused(&p).warned && p.cats[1].count >= Some(1));
    // R resets it.
    m.keys(&[R]);
    assert_eq!(switch_value(&name).unwrap(), "0");
    assert!(!focused(&m.panel()).changed);
}

#[test]
fn changed_lists_what_changed_and_resets_it() {
    let m = Menu::new();
    m.cat(Cat::Performance).onto("Batch card hash and compare passes");
    m.keys(&[VK_RETURN, VK_RETURN]);
    assert_eq!(switch_value("card_pass_batch").unwrap(), "1");
    m.cat(Cat::Changed);
    m.keys(&[VK_HOME]);
    let p = m.panel();
    assert!(p.rows[0].label.starts_with("Reset all ") && p.note.contains("Batch card hash and compare passes"), "{}", p.note);
    let row = p.rows.iter().find(|r| r.label == "Batch card hash and compare passes").expect("listed");
    assert!(row.changed && row.tag == Some("Performance"));
    // (Only this one is set back: another test may hold another.)
    m.onto("Batch card hash and compare passes");
    m.keys(&[R]);
    assert_eq!(switch_value("card_pass_batch").unwrap(), "0");
}

#[test]
fn favourites_and_pins_are_kept() {
    let m = Menu::new();
    m.cat(Cat::Graphics).onto("Black water in-scatter (s1+80)");
    m.keys(&[F]);
    assert_eq!(m.message(), "Added to Favourites");
    let p = m.panel();
    assert!(focused(&p).favourite && p.cats[0].count == Some(1));
    m.keys(&[P]);
    assert!(focused(&m.panel()).pinned);
    m.cat(Cat::Favourites);
    let p = m.panel();
    assert_eq!((p.rows.len(), p.rows[0].tag), (1, Some("Graphics")));
    // The plate shows the pin.
    let hud = |m: &Menu| match view(m.0, Mode::Passive).picture {
        Picture::Hud(h) => *h,
        Picture::Panel(_) => panic!("a panel while passive"),
    };
    assert_eq!(hud(&m).pins[0].0, "Black water in-scatter (s1+80)");
    // What is kept survives the file; a strange line does no harm.
    let kept = STATE.with_borrow(|s| s.kept.clone());
    assert_eq!(Kept::parse(&kept.text()), kept);
    assert_eq!(Kept::parse(&format!("what\nfavourite=\n{}pin\n", kept.text())), kept);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mod-menu-panel.txt");
    assert_eq!(Kept::load(&path), Kept::default(), "no file yet");
    kept.store(&path).unwrap();
    assert_eq!(Kept::load(&path), kept);
    m.onto("Black water in-scatter (s1+80)");
    m.keys(&[F]);
    assert!(m.panel().rows.is_empty() && m.panel().empty.starts_with("No favourites yet"));
    // A row that is not of a category's own page cannot be one.
    m.cat(Cat::Game);
    m.onto("Teleport");
    m.keys(&[VK_RETURN, F]);
    assert_eq!(m.message(), "This row cannot be a favourite");
}

#[test]
fn search_filters_as_it_is_typed() {
    let m = Menu::new();
    m.keys(&[SLASH]);
    let p = m.panel();
    assert_eq!(p.crumb, "Search");
    assert!(p.search.is_some() && p.cats.iter().all(|c| !c.chosen));
    m.type_text("wait");
    let p = m.panel();
    assert_eq!(p.search.as_ref().unwrap().text, "wait");
    assert!(p.rows.len() >= 5 && p.rows.iter().all(|r| r.tag.is_some()));
    let hit = p.rows.iter().find(|r| r.found.is_some()).unwrap();
    let (a, b) = hit.found.unwrap();
    assert_eq!(hit.label.chars().skip(a).take(b - a).collect::<String>().to_lowercase(), "wait");
    // "8 of 109": the hits, and the rows there are to search.
    let (hits, all) = p.count.split_once(" of ").unwrap();
    assert!(hits.parse::<usize>().unwrap() >= p.rows.len() && all.parse::<usize>().unwrap() > 90);
    // F, R and P are letters now.
    m.type_text("fr");
    let p = m.panel();
    assert!(p.rows.is_empty() && p.empty.contains("waitfr") && p.detail == "No row selected");
    m.keys(&[VK_BACK, VK_BACK]);
    assert_eq!(m.panel().search.unwrap().text, "wait");
    // Enter keeps the results; Esc clears them; the menu stays open.
    m.keys(&[VK_RETURN]);
    assert!(!m.panel().search.as_ref().unwrap().caret && !m.panel().rows.is_empty());
    m.keys(&[VK_ESCAPE]);
    assert!(m.panel().search.is_none() && m.panel().title == "Graphics");
}

#[test]
fn pages_open_and_go_back_and_the_last_back_closes() {
    let m = Menu::new();
    m.cat(Cat::Game).onto("Teleport");
    m.keys(&[VK_RIGHT]);
    assert_eq!(Page::current(m.0), Page::Teleport);
    let p = m.panel();
    assert_eq!((p.title.as_str(), p.crumb.as_str()), ("Teleport", "Game"));
    m.onto("Saved spots");
    m.keys(&[VK_RETURN]);
    assert_eq!(m.panel().title, "Teleport \u{203a} Saved spots");
    m.keys(&[VK_BACK]);
    assert_eq!((Page::current(m.0), current(m.0).unwrap().label.as_str()), (Page::Teleport, "Saved spots"));
    m.keys(&[VK_ESCAPE]);
    assert_eq!((Page::current(m.0), current(m.0).unwrap().label.as_str()), (Page::Game, "Teleport"));
    // Backspace: the list, the rail, closed.
    m.keys(&[VK_BACK]);
    assert!(m.panel().rail);
    assert!(!m.key(VK_BACK), "closes");
    // Esc closes at once.
    m.cat(Cat::Graphics);
    assert!(!m.key(VK_ESCAPE));
}

#[test]
fn a_preset_lists_before_it_applies() {
    let m = Menu::new();
    m.cat(Cat::Presets).onto("Quality");
    assert_eq!(m.panel().note, "Changes frame generation. Enter lists it, Enter again applies.");
    m.keys(&[VK_RETURN]);
    assert!(m.panel().note.contains("\u{2192} off. Enter applies, Esc cancels."), "{}", m.panel().note);
    m.keys(&[VK_ESCAPE]);
    assert!(m.panel().note.starts_with("Changes frame generation"));
    m.keys(&[VK_RETURN, VK_RETURN]);
    // (Not ready in a test: the window's own answer.)
    assert_eq!(m.message(), "Frame generation is off for this launch.");
    let p = m.panel();
    assert!(p.rows.iter().find(|r| r.label == "RT").unwrap().restart, "the one row that needs a relaunch");
}

#[test]
fn the_focus_stays_in_sight_and_headings_are_passed() {
    let m = Menu::new();
    m.cat(Cat::Performance);
    for vk in [VK_END, VK_HOME, VK_NEXT, VK_NEXT, VK_PRIOR, VK_TAB, VK_TAB, VK_UP, VK_DOWN, VK_DOWN] {
        m.keys(&[vk]);
        let p = m.panel();
        let row = focused(&p);
        assert!(matches!(row.kind, RowKind::Plain | RowKind::Nav), "{vk:#x}: {:?}", row.label);
    }
    // Home shows the headings above the first row; a long list does not wrap.
    m.keys(&[VK_HOME]);
    assert_eq!(m.panel().rows[0].kind, RowKind::Note);
    let first = current(m.0).unwrap().label;
    m.keys(&[VK_UP]);
    assert_eq!(current(m.0).unwrap().label, first);
    // A short one does.
    m.cat(Cat::Graphics);
    m.keys(&[VK_HOME, VK_UP]);
    assert_eq!(current(m.0).unwrap().label, "Black transmission in-scatter (s1+40)");
    let p = m.panel();
    assert_eq!((p.count.as_str(), p.scroll), ("11 / 11", Some((1, 11))));
}

#[test]
fn choices_step_without_wrapping_and_never_onto_alt() {
    let m = Menu::new();
    m.cat(Cat::Graphics).onto("Reflection misses");
    let e = current(m.0).unwrap();
    let switch = e.switch.unwrap();
    assert!(!choices_of(switch).is_empty());
    assert!(next_values(switch, false).is_empty(), "the first has none before it");
    assert_eq!(next_values(switch, true)[0], "black");
    for live in crate::perf::ALL {
        let i = crate::perf::ALL.iter().position(|l| l.name == live.name).unwrap();
        assert!(!choices_of(switch_of(Action::Perf(i)).unwrap()).contains(&ALT), "{}", live.name);
    }
}

#[test]
fn a_message_goes_after_a_while_and_a_prompts_does_not() {
    let m = Menu::new();
    say("Set something = On (live)");
    let at = |later: u64, prompt: bool| STATE.with_borrow(|s| s.message(Instant::now() + Duration::from_millis(later), prompt));
    assert!(at(3000, false).is_some() && at(3600, false).is_none());
    assert!(at(60_000, true).is_some(), "a prompt's stays");
    say(&"a long text ".repeat(20));
    assert!(at(6000, false).is_some(), "a long one stays longer");
    say("");
    assert!(at(0, false).is_none());
    drop(m);
}

/// Every key the hints show does what its word says.
#[test]
fn the_keycaps_do_what_they_say() {
    // Keyboard, the list: the plain hints.
    let m = Menu::new();
    m.cat(Cat::Graphics);
    let p = m.panel();
    let vk_of = |cap: &Cap| -> u16 {
        match cap {
            Cap::Icon(Icon::Up) => VK_UP,
            Cap::Icon(Icon::Down) => VK_DOWN,
            Cap::Icon(Icon::Left) => VK_LEFT,
            Cap::Icon(Icon::Right) => VK_RIGHT,
            Cap::Text("Enter") => VK_RETURN,
            Cap::Text("Bksp") => VK_BACK,
            Cap::Text("Esc") => VK_ESCAPE,
            Cap::Text("/") => SLASH,
            Cap::Text("F") => F,
            Cap::Text("R") => R,
            other => panic!("a keycap with no key: {other:?}"),
        }
    };
    let texts: Vec<&str> = p.hints.iter().map(|h| h.text).collect();
    assert_eq!(texts, ["Move", "Change", "Select", "Back", "Search", "Favourite", "Reset", "Close"]);
    for h in &p.hints {
        for cap in &h.keys {
            let m = Menu::new();
            // A row that steps, can be a favourite and is changed: one experimental switch, set.
            m.cat(Cat::Performance).onto("Skip the ~1.5 s full-heap texture pass before bakes");
            set_switch("bake_pass_skip", "1").unwrap();
            let before = (current(m.0).unwrap().label, switch_value("bake_pass_skip"));
            let open = m.key(vk_of(cap));
            let p = m.panel();
            match h.text {
                "Move" => assert_ne!(current(m.0).unwrap().label, before.0, "{cap:?}"),
                // (Back to the launch value: no confirmation is asked for that.)
                "Change" | "Select" => assert_ne!(switch_value("bake_pass_skip"), before.1, "{cap:?}"),
                "Back" => assert!(open && p.rail),
                "Search" => assert!(p.search.is_some()),
                "Favourite" => assert!(focused(&p).favourite),
                "Reset" => assert_eq!(switch_value("bake_pass_skip").as_deref(), Some("0")),
                "Close" => assert!(!open),
                other => panic!("an unknown hint {other}"),
            }
            set_switch("bake_pass_skip", "0").unwrap();
        }
    }
    // The pad's: the buttons the title's poll sends to the menu, and no other.
    let m = Menu::new();
    m.cat(Cat::Graphics);
    assert!(key(m.0, VK_DOWN, true, false));
    let p = m.panel();
    assert!(p.pad);
    let caps: Vec<&Cap> = p.hints.iter().flat_map(|h| &h.keys).collect();
    assert_eq!(
        caps,
        [&Cap::Icon(Icon::UpDown), &Cap::Icon(Icon::LeftRight), &Cap::Text("A"), &Cap::Text("B"), &Cap::Text("LB"), &Cap::Text("RB"), &Cap::Text("Start")]
    );
    // LB and RB come as Page Up and Page Down and change the category; from the keyboard they page.
    assert!(key(m.0, VK_NEXT, true, false));
    assert_eq!(m.panel().title, "Performance");
    assert!(key(m.0, VK_PRIOR, true, false));
    assert_eq!(m.panel().title, "Graphics");
    m.keys(&[VK_NEXT]);
    assert_eq!(m.panel().title, "Graphics");
    assert!(!m.panel().pad, "a key of the keyboard brings its hints back");
    // B goes back, Start closes.
    assert!(key(m.0, VK_BACK, true, false) && m.panel().rail);
    assert!(!key(m.0, VK_ESCAPE, true, false));
    // While typing: Enter keeps, Esc clears.
    let m = Menu::new();
    m.keys(&[SLASH]);
    m.type_text("wait");
    assert_eq!(m.panel().hints.iter().map(|h| h.text).collect::<Vec<_>>(), ["filter", "Keep results", "Clear"]);
    m.keys(&[VK_ESCAPE]);
    assert!(m.panel().search.is_none());
    // Where Esc does not close, its hint does not say so.
    m.cat(Cat::Game).onto("Teleport");
    m.keys(&[VK_RETURN]);
    assert_eq!(m.panel().hints.last().map(|h| h.text), Some("Back"));
    assert!(m.key(VK_ESCAPE), "back, not closed");
}

#[test]
fn f6_shows_the_kept_plate_and_every_mode_has_its_view() {
    let m = Menu::new();
    for mode in [HudMode::Full, HudMode::Minimal] {
        STATE.with_borrow_mut(|s| {
            s.kept.hud = mode;
            s.numbers = Numbers { fps: Some(59.4), ms: Some(16.8), draws: Some(10.0), ..Numbers::default() };
        });
        let Picture::Hud(h) = view(m.0, Mode::Passive).picture else { panic!() };
        assert_eq!(h.lines.len(), if mode == HudMode::Full { 1 } else { 0 });
        assert_eq!(h.fps.as_deref(), Some("59.4 fps"));
    }
    assert!(matches!(view(m.0, Mode::Interactive { from_passive: true }).picture, Picture::Panel(_)));
}

/// With `VICTORY_FRAME_PNG_DIR` set: the menu's own pages (this process's
/// switches, sample numbers) as the painter draws them.
#[test]
fn the_pages_as_pictures() {
    let Some(dir) = std::env::var_os("VICTORY_FRAME_PNG_DIR").map(std::path::PathBuf::from) else { return };
    let m = Menu::new();
    STATE.with_borrow_mut(|s| {
        s.numbers = Numbers {
            fps: Some(59.2),
            ms: Some(16.9),
            preparing: Some(2.1),
            gpu_wait: Some(0.3),
            rates: Some((59.2, 118.4)),
            vram: Some((9421, 14029)),
            ..Numbers::default()
        };
        s.kept.favourites = vec!["water_inscatter".into(), "late_wait_lists".into()];
        s.kept.pins = vec!["late_wait_lists".into(), "FrameOverlay".into()];
        // Two rows changed, as in the mock: what they were launched with is not what they are.
        s.launched.insert("changed_runs", "1".into());
        s.launched.insert("bvh_no_hit", "1".into());
    });
    let shot = |name: &str, size: (u32, u32), scene| {
        let v = view(m.0, Mode::Interactive { from_passive: false });
        warp::save(&dir, &format!("4-real-{name}"), &v, size, scene);
    };
    let hd = (1920, 1080);
    m.cat(Cat::Graphics);
    m.onto("Ray node tests return no hit");
    shot("graphics", hd, warp::Scene::Dark);
    STATE.with_borrow_mut(|s| s.zone = Zone::Rail);
    shot("graphics-rail", hd, warp::Scene::Dark);
    m.cat(Cat::Performance);
    m.onto("Lists in the air");
    shot("performance", hd, warp::Scene::WHITE);
    m.onto("Title descriptor copies mirrored per run");
    m.keys(&[VK_LEFT]);
    shot("performance-armed", hd, warp::Scene::WHITE);
    m.keys(&[VK_ESCAPE]);
    m.onto("Find changed byte runs with SSE2");
    shot("performance-changed", hd, warp::Scene::BLACK);
    m.cat(Cat::Presets);
    m.keys(&[VK_HOME]);
    shot("presets", hd, warp::Scene::Dark);
    m.cat(Cat::Favourites);
    m.keys(&[VK_HOME]);
    shot("favourites", hd, warp::Scene::Dark);
    m.cat(Cat::Changed);
    m.keys(&[VK_HOME]);
    shot("changed", hd, warp::Scene::Dark);
    m.cat(Cat::Game);
    m.keys(&[VK_HOME]);
    shot("game", hd, warp::Scene::Dark);
    m.cat(Cat::Dev);
    m.keys(&[VK_HOME]);
    key(m.0, VK_DOWN, true, false);
    shot("dev-pad", hd, warp::Scene::Flat([0.49, 0.51, 0.54, 1.0]));
    m.cat(Cat::Graphics);
    m.keys(&[SLASH]);
    m.type_text("wait");
    shot("search-typing", hd, warp::Scene::Busy);
}

// ---------------------------------------------------------------------
// Review 5: the source of a key, and the public build's categories.

/// A quick keyboard tap is the keyboard's: the input poll names the source
/// when the key goes down, and nothing asks the keyboard's state at handling
/// time (the key is already up then, as it is here).
#[test]
fn a_quick_keyboard_tap_keeps_the_keyboard_hints_and_backspace_deletes_one_character() {
    let m = Menu::new();
    // The old rule: pad when the keyboard's key is not down at handling time.
    let old_rule_pad = |state_of_the_key: i16| state_of_the_key == 0;
    assert!(old_rule_pad(0), "control: the old rule calls a key already released a pad's");
    m.keys(&[SLASH]);
    m.type_text("ab");
    assert_eq!(STATE.with_borrow(|s| s.query.clone()), Some("ab".to_owned()));
    on_key_in_frame(m.0, VK_BACK, false);
    assert_eq!(STATE.with_borrow(|s| (s.query.clone(), s.pad)), (Some("a".to_owned()), false), "one character, keyboard hints");
    // A pad's B (named so by the poll) clears the search.
    on_key_in_frame(m.0, VK_BACK, true);
    assert_eq!(STATE.with_borrow(|s| (s.query.clone(), s.pad)), (None, true));
    // And a tap of a navigation key keeps the keyboard's hints.
    on_key_in_frame(m.0, VK_DOWN, false);
    assert!(!STATE.with_borrow(|s| s.pad));
}

/// The rows of the Dev category leave a public build everywhere.
#[test]
fn dev_is_hidden_in_a_labelled_build_and_shown_in_an_unlabelled_one() {
    let m = Menu::new();
    let dev = |labelled: bool| {
        STATE.with_borrow_mut(|s| s.labelled = labelled);
        STATE.with_borrow(|s| s.cat_rows(m.0, Cat::Dev)).into_iter().filter(Entry::focusable).collect::<Vec<_>>()
    };
    let rows = dev(false);
    assert!(!rows.is_empty(), "control: Dev has rows");
    let names = |list: &[Entry]| list.iter().map(|e| e.label.clone()).collect::<Vec<_>>();
    let dev_names = names(&rows);
    assert!(dev_names.iter().any(|n| n.contains("Export")), "{dev_names:?}");
    let ids: Vec<String> = rows.iter().filter_map(|e| e.id.clone()).collect();
    STATE.with_borrow_mut(|s| s.kept.favourites = ids.clone());

    // Unlabelled: the category, the search, Favourites show them.
    STATE.with_borrow_mut(|s| s.labelled = false);
    let (cats, all, found, favs) = STATE.with_borrow(|s| {
        (Cat::shown(s.labelled), names(&s.all(m.0)), names(&s.found(m.0, "export")), names(&s.cat_rows(m.0, Cat::Favourites)))
    });
    assert!(cats.contains(&Cat::Dev));
    assert!(dev_names.iter().all(|n| all.contains(n)));
    assert!(found.iter().any(|n| n.contains("Export")));
    assert!(favs.iter().any(|n| dev_names.contains(n)), "control: favourites list a Dev row");

    // Labelled: none of it.
    STATE.with_borrow_mut(|s| s.labelled = true);
    let (cats, all, found, favs, changed) = STATE.with_borrow(|s| {
        (
            Cat::shown(s.labelled),
            names(&s.all(m.0)),
            names(&s.found(m.0, "export")),
            names(&s.cat_rows(m.0, Cat::Favourites)),
            names(&s.cat_rows(m.0, Cat::Changed)),
        )
    });
    assert!(!cats.contains(&Cat::Dev));
    for n in &dev_names {
        assert!(!all.contains(n) && !found.contains(n) && !favs.contains(n) && !changed.contains(n), "{n:?} in a labelled build");
    }
    let p = m.panel();
    assert!(p.cats.iter().all(|c| c.name != "Dev"));
}

#[test]
fn the_file_is_read_to_64_kib_and_a_row_has_a_stable_id() {
    // The cap: a file of a hundred thousand favourites keeps those in its first 64 KiB.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mod-menu-panel.txt");
    let big: String = (0..100_000).map(|i| format!("favourite=id{i}\n")).collect();
    std::fs::write(&path, &big).unwrap();
    let kept = Kept::load(&path);
    assert!(!kept.favourites.is_empty() && kept.favourites.len() < 100_000 && big.len() > 64 * 1024);
    assert!(kept.favourites.len() * 10 <= 64 * 1024, "{}", kept.favourites.len());
    assert!(kept.favourites.last().is_some_and(|l| l.starts_with("id") && l[2..].parse::<u32>().is_ok()), "no cut line");
    // Control: a small file is read whole.
    std::fs::write(&path, "favourite=a\nhud=full\n").unwrap();
    assert_eq!(Kept::load(&path).favourites, ["a"]);
    // A row with no switch is named by its page and label, not by `Debug`.
    let m = Menu::new();
    let ids: Vec<String> = STATE
        .with_borrow(|s| s.all(m.0))
        .into_iter()
        .filter(|e| e.switch.is_none())
        .filter_map(|e| e.id)
        .collect();
    assert!(!ids.is_empty());
    assert!(ids.iter().all(|id| id.starts_with("row:") && !id.contains('(')), "{ids:?}");
    assert_eq!(row_id(Page::Game, "Player  \u{203a}"), "row:game:player");
}

/// A public build does not show where the player is until the user says so.
#[test]
fn position_is_off_by_default_in_a_labelled_build_and_the_user_can_turn_it_on() {
    let m = Menu::new();
    STATE.with_borrow_mut(|s| s.labelled = true);
    assert!(!show_position(), "labelled: off");
    STATE.with_borrow_mut(|s| s.labelled = false);
    assert!(show_position(), "control: an unlabelled build shows it as before");
    STATE.with_borrow_mut(|s| s.labelled = true);
    m.cat(Cat::Game);
    m.onto("Show position on the plate");
    assert_eq!(m.value(), "Off");
    m.keys(&[VK_RETURN]);
    assert!(show_position() && m.value() == "On");
    assert!(STATE.with_borrow(|s| s.kept.text()).contains("position=on"));
    m.keys(&[VK_RETURN]);
    assert!(!show_position());
    // Kept: the file says it, and an unlabelled user can turn it off.
    assert_eq!(Kept::parse("position=on\n").position, Some(true));
    assert_eq!(Kept::parse("hud=full\n").position, None);
}
