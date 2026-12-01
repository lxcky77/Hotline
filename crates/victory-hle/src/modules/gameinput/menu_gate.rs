//! The title's input while the mod menu is shown (`VICTORY_MENU_INPUT`,
//! victory-gpu's `host::modmenu::input`): one poll's decision on focus, the
//! cursor, the pad, the keys and rumble. Plain logic; the host poll
//! (`super::host`) reads the devices and applies it.
//!
//! What a title is owed, from the platform documentation (input fundamentals,
//! "Application Focus"; keyboard and mouse input; the XInput porting page,
//! "Application Focus"; the game life cycle, "Constrained" and the Running
//! to Constrained transition): a title gets input only while it has focus,
//! every device as it is. Without focus every reading is at rest, as if
//! nobody touched the device: no keys, no buttons, sticks centred, the
//! mouse's running sum stops growing. Rumble is not sent; the latest asked
//! for is sent again when focus returns. Losing focus also constrains the
//! title, and its constrained-change routines are told (true, then false
//! when it is the foreground again). There is no state in between.
//!
//! The menu keeps to those two. Hidden or passive, the title has focus and
//! gets everything; the menu takes only its own keys (F6, F8). Interactive,
//! the title reads as without focus, every device at once, and the menu
//! takes the pointer, the keys and the pad's buttons. The close hands it all
//! back at once: the cursor is captured again if it was when the menu took
//! it, and a key or button still held from the menu is not the title's
//! until it has been let go (Esc that closed the menu is no pause).
//!
//! With `Menu::Window` (the switch off: the menu's window takes the
//! foreground, as before) this is today's rule and nothing else.

use super::{A, B, DOWN, LEFT, LEFT_SHOULDER, MENU, PADS, PadState, RIGHT, RIGHT_SHOULDER, UP};

/// The menu as the poll sees it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Menu {
    /// No overlay (the switch off, or no menu): as before.
    Window,
    Hidden,
    Passive,
    /// The menu takes the input; `tell`: the title is told it is constrained.
    Interactive { tell: bool },
}

/// The cursor, as the gate moves it: the real one (`super::cursor`) or a
/// test's.
pub(crate) trait Pointer {
    fn captured(&self) -> bool;
    fn capture(&mut self);
    fn release(&mut self);
    /// `F9` freed the cursor for good.
    fn user_off(&self) -> bool;
}

/// The menu's own keys: with the overlay the title never sees them.
pub(crate) const F6: u8 = 0x75;
pub(crate) const F8: u8 = 0x77;

/// The pad's buttons as keys for the interactive menu: the D-pad moves, A
/// chooses, B goes back, the shoulders page, Start closes.
const PAD_KEYS: [(u32, u8); 9] = [
    (UP, 0x26),
    (DOWN, 0x28),
    (LEFT, 0x25),
    (RIGHT, 0x27),
    (A, 0x0D),
    (B, 0x08),
    (LEFT_SHOULDER, 0x21),
    (RIGHT_SHOULDER, 0x22),
    (MENU, 0x1B),
];

/// Keys that repeat while held: up, down, page up, page down.
const REPEATS: [u8; 4] = [0x26, 0x28, 0x21, 0x22];
const REPEAT_AFTER_MS: u64 = 400;
const REPEAT_EVERY_MS: u64 = 80;

/// One poll's answer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Step {
    /// The title has focus: its keys, mouse and pad are its own.
    pub(crate) title_focus: bool,
    /// The menu reads the keys and the pad (interactive, our window in front).
    pub(crate) menu_input: bool,
    /// Every reading at rest and rumble held (interactive).
    pub(crate) neutral: bool,
    /// Interactive began or ended at this poll.
    pub(crate) began: bool,
    pub(crate) ended: bool,
    /// Tell the title: `Some(true)` constrained, `Some(false)` not any more.
    pub(crate) tell: Option<bool>,
}

/// What to do with the cursor's clip.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Clip {
    /// Hold it inside the title's window (again: the window may have moved).
    Hold,
    /// Let go of our clip.
    Free,
    Keep,
}

/// The title's motors while the menu holds them.
#[derive(Debug, Default)]
pub(crate) struct Rumble {
    held: bool,
    /// The latest each host slot was asked for.
    wanted: [(u16, u16); PADS],
}

impl Rumble {
    /// The title asks for motor speeds: what to send now, if anything.
    pub(crate) fn ask(&mut self, slot: usize, low: u16, high: u16) -> Option<(u16, u16)> {
        if let Some(w) = self.wanted.get_mut(slot) {
            *w = (low, high);
        }
        (!self.held).then_some((low, high))
    }

    /// The menu takes the input: the motors that run stop.
    pub(crate) fn hold(&mut self) -> Vec<(usize, u16, u16)> {
        self.held = true;
        (0..PADS).filter(|&s| self.wanted[s] != (0, 0)).map(|s| (s, 0, 0)).collect()
    }

    /// The input handed back: the latest asked for, sent again.
    pub(crate) fn resume(&mut self) -> Vec<(usize, u16, u16)> {
        self.held = false;
        (0..PADS).filter(|&s| self.wanted[s] != (0, 0)).map(|s| (s, self.wanted[s].0, self.wanted[s].1)).collect()
    }
}

#[derive(Debug, Default)]
pub(crate) struct Gate {
    /// The title had focus at the last poll.
    was_focus: bool,
    interactive: bool,
    /// The title was told it is constrained.
    told: bool,
    /// The cursor was captured when the menu took it.
    capture_after: bool,
    clipped: bool,
    /// The menu's keys down at the last poll, each with its next repeat.
    menu_down: Vec<(u8, u64)>,
    /// The first look after the menu took the input: keys already down are
    /// no presses.
    menu_fresh: bool,
    /// Down at the last interactive look (keys, pad buttons).
    last_keys: Vec<u8>,
    last_buttons: u32,
    /// Down when the menu handed the input back: not the title's until let go.
    held_keys: Vec<u8>,
    held_buttons: u32,
    pub(crate) rumble: Rumble,
}

impl Gate {
    /// The start of a poll: `window_focus`, the foreground window is the
    /// title's (ours, not the menu's).
    pub(crate) fn step(&mut self, window_focus: bool, menu: Menu, pointer: &mut impl Pointer) -> Step {
        let interactive = matches!(menu, Menu::Interactive { .. });
        let began = interactive && !self.interactive;
        let ended = !interactive && self.interactive;
        self.interactive = interactive;
        let title_focus = window_focus && !interactive;
        if began {
            // The menu takes the pointer.
            self.capture_after = pointer.captured();
            self.menu_down.clear();
            self.menu_fresh = true;
            pointer.release();
        } else if !title_focus {
            pointer.release();
        } else if ended {
            // Handed back as it was taken.
            if self.capture_after && !pointer.user_off() {
                pointer.capture();
            }
        } else if !self.was_focus && !pointer.user_off() {
            // Today's rule: focus came back.
            pointer.capture();
        }
        if ended {
            self.held_keys = std::mem::take(&mut self.last_keys);
            self.held_buttons = std::mem::take(&mut self.last_buttons);
            self.menu_down.clear();
        }
        self.was_focus = title_focus;
        let tell = match menu {
            Menu::Interactive { tell: true } if !self.told => {
                self.told = true;
                Some(true)
            }
            Menu::Interactive { .. } => None,
            _ if self.told => {
                self.told = false;
                Some(false)
            }
            _ => None,
        };
        Step { title_focus, menu_input: window_focus && interactive, neutral: interactive, began, ended, tell }
    }

    /// The cursor's clip after the cursor moved this poll (`captured` now).
    pub(crate) fn clip(&mut self, step: &Step, captured: bool) -> Clip {
        if step.title_focus && captured {
            Clip::Hold
        } else if std::mem::take(&mut self.clipped) {
            Clip::Free
        } else {
            Clip::Keep
        }
    }

    /// The clip was set (`Clip::Hold` with a window to hold it in).
    pub(crate) fn clipped(&mut self) {
        self.clipped = true;
    }

    /// A host pad as the title reads it (`raw`, the host's reading): at rest
    /// and still connected while the menu has the input; a button held from
    /// the menu left out until let go.
    pub(crate) fn title_pad(&self, step: &Step, raw: PadState) -> PadState {
        if step.neutral {
            return PadState::default();
        }
        PadState { buttons: raw.buttons & !self.held_buttons, ..raw }
    }

    /// The keys the title reads (`down`: held now, from the host). `overlay`:
    /// F6 and F8 are the menu's.
    pub(crate) fn title_keys(&mut self, mut down: Vec<u8>, overlay: bool) -> Vec<u8> {
        self.held_keys.retain(|k| down.contains(k));
        down.retain(|k| !self.held_keys.contains(k) && !(overlay && (*k == F6 || *k == F8)));
        down
    }

    /// After a poll's pads (the buttons of every host pad together): those
    /// let go are the title's again.
    pub(crate) fn pads_read(&mut self, step: &Step, buttons: u32) {
        if !step.neutral {
            self.held_buttons &= buttons;
        }
    }

    /// The interactive menu's key presses from what is down now (`keys`
    /// from the keyboard, `buttons` of the pads), in order: a press when a
    /// key goes down, and repeats of up, down and the page keys while held.
    pub(crate) fn menu_keys(&mut self, now_ms: u64, keys: &[u8], buttons: u32) -> Vec<u8> {
        self.menu_keys_from(now_ms, keys, buttons).into_iter().map(|(vk, _)| vk).collect()
    }

    /// The same, each press with its source: `true` when it came from a
    /// pad's button (the keyboard's key was not down).
    pub(crate) fn menu_keys_from(&mut self, now_ms: u64, keys: &[u8], buttons: u32) -> Vec<(u8, bool)> {
        self.last_keys = keys.to_vec();
        self.last_buttons = buttons;
        let mut down: Vec<u8> = keys.iter().copied().filter(|&k| k != F6 && k != F8).collect();
        for (bit, vk) in PAD_KEYS {
            if buttons & bit != 0 && !down.contains(&vk) {
                down.push(vk);
            }
        }
        let fresh = std::mem::take(&mut self.menu_fresh);
        let mut out = Vec::new();
        let mut next = Vec::with_capacity(down.len());
        for vk in down {
            match self.menu_down.iter().find(|(k, _)| *k == vk) {
                None => {
                    if !fresh {
                        out.push((vk, !keys.contains(&vk)));
                    }
                    next.push((vk, now_ms + REPEAT_AFTER_MS));
                }
                Some(&(_, at)) if REPEATS.contains(&vk) && now_ms >= at => {
                    out.push((vk, !keys.contains(&vk)));
                    next.push((vk, now_ms + REPEAT_EVERY_MS));
                }
                Some(&(_, at)) => next.push((vk, at)),
            }
        }
        self.menu_down = next;
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The cursor as `super::cursor` keeps it: capture only when wanted at
    /// all (`enabled`), counted.
    #[derive(Debug, Default)]
    struct Fake {
        enabled: bool,
        captured: bool,
        user_off: bool,
        captures: u32,
        releases: u32,
        /// The clip as the host applies the gate's answers.
        clipped: bool,
        frees: u32,
    }

    impl Pointer for Fake {
        fn captured(&self) -> bool {
            self.captured
        }
        fn capture(&mut self) {
            if self.enabled && !self.captured {
                self.captured = true;
                self.captures += 1;
            }
        }
        fn release(&mut self) {
            if self.captured {
                self.captured = false;
                self.releases += 1;
            }
        }
        fn user_off(&self) -> bool {
            self.user_off
        }
    }

    /// One poll as the host runs it: the step, then the clip.
    fn poll(gate: &mut Gate, fake: &mut Fake, window_focus: bool, menu: Menu) -> Step {
        let step = gate.step(window_focus, menu, fake);
        match gate.clip(&step, fake.captured) {
            Clip::Hold => {
                gate.clipped();
                fake.clipped = true;
            }
            Clip::Free => {
                fake.clipped = false;
                fake.frees += 1;
            }
            Clip::Keep => {}
        }
        step
    }

    fn playing() -> (Gate, Fake) {
        let mut gate = Gate::default();
        let mut fake = Fake { enabled: true, ..Fake::default() };
        let step = poll(&mut gate, &mut fake, true, Menu::Hidden);
        assert!(step.title_focus && fake.captured && fake.clipped, "{step:?} {fake:?}");
        (gate, fake)
    }

    const I: Menu = Menu::Interactive { tell: false };

    fn pad(buttons: u32, left_x: f32) -> PadState {
        PadState { buttons, left_x, right_trigger: 0.5, ..PadState::default() }
    }

    #[test]
    fn passive_open_and_close_three_times_changes_nothing() {
        let (mut gate, mut fake) = playing();
        for menu in [Menu::Passive, Menu::Hidden, Menu::Passive, Menu::Hidden, Menu::Passive, Menu::Hidden] {
            let step = poll(&mut gate, &mut fake, true, menu);
            assert_eq!(step, Step { title_focus: true, ..Step::default() }, "{menu:?}");
            let raw = pad(UP | A, 0.7);
            assert_eq!(gate.title_pad(&step, raw), raw);
            assert_eq!(gate.title_keys(vec![b'W', 0x20], true), [b'W', 0x20]);
        }
        assert_eq!((fake.releases, fake.frees, fake.captures), (0, 0, 1), "no release, no ClipCursor(null)");
        assert!(fake.captured && fake.clipped);
    }

    #[test]
    fn interactive_takes_the_title_input_and_hands_it_back() {
        let (mut gate, mut fake) = playing();
        gate.rumble.ask(0, 900, 300);
        // F8: the menu takes it all.
        let open = poll(&mut gate, &mut fake, true, I);
        assert!(open.began && open.neutral && open.menu_input && !open.title_focus);
        assert_eq!((fake.captured, fake.clipped, fake.releases, fake.frees), (false, false, 1, 1));
        assert_eq!(gate.rumble.hold(), [(0, 0, 0)]);
        assert_eq!(gate.rumble.ask(0, 1000, 0), None, "rumble held");
        assert_eq!(gate.title_pad(&open, pad(A | RIGHT, -1.0)), PadState::default(), "at rest, still there");
        // Keys down when it opened are no presses (F8 itself, W from driving).
        assert_eq!(gate.menu_keys(0, &[F8, b'W'], 0), Vec::<u8>::new());
        // Down, then Enter: presses; a click on the title's window would
        // not capture (`cursor::click`, the gate's `neutral`).
        let step = poll(&mut gate, &mut fake, true, I);
        assert!(!step.began && step.neutral && !fake.captured);
        assert_eq!(gate.menu_keys(10, &[b'W', 0x28], 0), [0x28]);
        assert_eq!(gate.menu_keys(20, b"W", 0), Vec::<u8>::new());
        assert_eq!(gate.menu_keys(30, &[b'W', 0x0D], 0), [0x0D]);
        // Esc closes it and is still held at the first poll after.
        assert_eq!(gate.menu_keys(40, &[b'W', 0x1B], 0), [0x1B]);
        let close = poll(&mut gate, &mut fake, true, Menu::Hidden);
        assert!(close.ended && close.title_focus && !close.neutral);
        assert_eq!((fake.captured, fake.clipped, fake.captures), (true, true, 2), "captured again");
        assert_eq!(gate.rumble.resume(), [(0, 1000, 0)], "the latest asked for");
        // Esc and W are not the title's until let go; a new key is.
        assert_eq!(gate.title_keys(vec![b'W', 0x1B, b'A'], true), [b'A']);
        assert_eq!(gate.title_keys(vec![b'W'], true), Vec::<u8>::new());
        assert_eq!(gate.title_keys(vec![], true), Vec::<u8>::new());
        assert_eq!(gate.title_keys(vec![b'W', 0x1B], true), [b'W', 0x1B], "pressed again: the title's");
    }

    #[test]
    fn the_close_hands_the_cursor_back_as_it_was_taken() {
        // Not captured when the menu opened (F9, or never clicked): not after.
        let (mut gate, mut fake) = playing();
        fake.release();
        poll(&mut gate, &mut fake, true, I);
        poll(&mut gate, &mut fake, true, Menu::Hidden);
        assert!(!fake.captured);
        // Captured when it opened, but F9 since: the user's word holds.
        let (mut gate, mut fake) = playing();
        poll(&mut gate, &mut fake, true, I);
        fake.user_off = true;
        poll(&mut gate, &mut fake, true, Menu::Hidden);
        assert!(!fake.captured);
    }

    #[test]
    fn alt_tab_while_interactive_keeps_the_menu_and_captures_only_at_the_close() {
        let (mut gate, mut fake) = playing();
        poll(&mut gate, &mut fake, true, I);
        gate.menu_keys(0, &[], 0);
        // Another program in front: no keys read for anyone, still at rest.
        let away = poll(&mut gate, &mut fake, false, I);
        assert!(!away.menu_input && !away.title_focus && away.neutral);
        // Back: still the menu's; the focus coming back captures nothing.
        let back = poll(&mut gate, &mut fake, true, I);
        assert!(back.menu_input && back.neutral && !back.began);
        assert!(!fake.captured && fake.captures == 1);
        let close = poll(&mut gate, &mut fake, true, Menu::Hidden);
        assert!(close.ended && fake.captured && fake.captures == 2);
    }

    #[test]
    fn focus_lost_for_the_titles_own_reasons_while_passive_is_todays() {
        let (mut gate, mut fake) = playing();
        poll(&mut gate, &mut fake, true, Menu::Passive);
        // Another program in front: as without a menu.
        let away = poll(&mut gate, &mut fake, false, Menu::Passive);
        assert_eq!(away, Step::default());
        assert!(!fake.captured && !fake.clipped);
        // Back: captured again by today's rule, the menu still passive.
        let back = poll(&mut gate, &mut fake, true, Menu::Passive);
        assert_eq!(back, Step { title_focus: true, ..Step::default() });
        assert!(fake.captured && fake.clipped);
        // The title's own pause frees the cursor (native aiming): the menu
        // leaves it so.
        fake.release();
        let step = poll(&mut gate, &mut fake, true, Menu::Passive);
        assert!(step.title_focus && !fake.captured);
        assert_eq!(gate.title_keys(vec![0x1B], true), [0x1B]);
    }

    #[test]
    fn pad_only_play_the_pad_runs_the_menu_and_comes_back_clean() {
        // No mouse capture at all (keyboard and mouse off): pad only.
        let mut gate = Gate::default();
        let mut fake = Fake::default();
        let step = poll(&mut gate, &mut fake, true, Menu::Hidden);
        let raw = pad(A, 0.4);
        assert_eq!(gate.title_pad(&step, raw), raw);
        let open = poll(&mut gate, &mut fake, true, I);
        assert_eq!(gate.title_pad(&open, raw), PadState::default());
        assert_eq!(gate.menu_keys(0, &[], A), Vec::<u8>::new(), "held when it opened");
        assert_eq!(gate.menu_keys(10, &[], 0), Vec::<u8>::new());
        // D-pad down: a press, then repeats while held.
        assert_eq!(gate.menu_keys(20, &[], DOWN), [0x28]);
        assert_eq!(gate.menu_keys(300, &[], DOWN), Vec::<u8>::new());
        assert_eq!(gate.menu_keys(420, &[], DOWN), [0x28]);
        assert_eq!(gate.menu_keys(450, &[], DOWN), Vec::<u8>::new());
        assert_eq!(gate.menu_keys(500, &[], DOWN), [0x28]);
        // A chooses (no repeat), B goes back, Start closes.
        assert_eq!(gate.menu_keys(510, &[], A), [0x0D]);
        assert_eq!(gate.menu_keys(1500, &[], A), Vec::<u8>::new(), "A does not repeat");
        assert_eq!(gate.menu_keys(1510, &[], B), [0x08]);
        assert_eq!(gate.menu_keys(1520, &[], MENU), [0x1B]);
        // Closed with Start still held: not the title's until let go.
        let close = poll(&mut gate, &mut fake, true, Menu::Hidden);
        assert!(close.ended);
        let held = pad(MENU | A, 0.4);
        assert_eq!(gate.title_pad(&close, held).buttons, A);
        assert_eq!(gate.title_pad(&close, held).left_x, 0.4);
        gate.pads_read(&close, MENU | A);
        gate.pads_read(&close, A);
        assert_eq!(gate.title_pad(&close, held).buttons, MENU | A, "let go once, then the title's");
        assert_eq!((fake.captures, fake.releases), (0, 0), "no capture without mouse capture");
    }

    #[test]
    fn the_title_is_told_only_with_tell() {
        let (mut gate, mut fake) = playing();
        let told = Menu::Interactive { tell: true };
        assert_eq!(poll(&mut gate, &mut fake, true, told).tell, Some(true));
        assert_eq!(poll(&mut gate, &mut fake, false, told).tell, None);
        assert_eq!(poll(&mut gate, &mut fake, true, told).tell, None);
        assert_eq!(poll(&mut gate, &mut fake, true, Menu::Passive).tell, Some(false));
        assert_eq!(poll(&mut gate, &mut fake, true, Menu::Passive).tell, None);
        assert_eq!(poll(&mut gate, &mut fake, true, I).tell, None);
        assert_eq!(poll(&mut gate, &mut fake, true, Menu::Hidden).tell, None);
    }

    #[test]
    fn without_the_overlay_it_is_todays_rule() {
        let mut gate = Gate::default();
        let mut fake = Fake { enabled: true, ..Fake::default() };
        let w = Menu::Window;
        assert!(poll(&mut gate, &mut fake, true, w).title_focus && fake.captured);
        // Focus lost (the old window in front, or another program): released.
        let away = poll(&mut gate, &mut fake, false, w);
        assert_eq!(away, Step::default());
        assert!(!fake.captured && !fake.clipped && fake.frees == 1);
        assert!(poll(&mut gate, &mut fake, true, w).title_focus && fake.captured && fake.captures == 2);
        // Every key, F8 too, and every button: as before.
        assert_eq!(gate.title_keys(vec![F8, F6, b'W'], false), [F8, F6, b'W']);
        let raw = pad(MENU, 1.0);
        let step = poll(&mut gate, &mut fake, true, w);
        assert_eq!(gate.title_pad(&step, raw), raw);
        assert_eq!(gate.rumble.ask(1, 5, 6), Some((5, 6)));
    }

    /// For a long made-up session of menu changes, keys and pad states with
    /// the title's window in front: the title reads either everything as it
    /// is or everything at rest, never a part. Only F6, F8 and what was held
    /// at the menu's close are kept from it, and those only until let go.
    #[test]
    fn the_title_reads_one_of_the_two_states_at_every_poll() {
        let (mut gate, mut fake) = playing();
        let mut seed = 0x2545_f491_4f6c_dd1d_u64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let keys = [b'W', b'A', 0x1B, 0x0D, 0x28, F6, F8, 0x20];
        let menus = [Menu::Hidden, Menu::Passive, I];
        let mut menu = Menu::Hidden;
        let mut down_at_close: Vec<u8> = Vec::new();
        let mut let_go: Vec<u8> = Vec::new();
        for t in 0..5000u64 {
            if next() % 40 == 0 {
                menu = menus[(next() % 3) as usize];
            }
            let down: Vec<u8> = keys.iter().copied().filter(|_| next() % 3 == 0).collect();
            let buttons = (next() as u32) & 0x3FFF;
            let raw = pad(buttons, (next() % 200) as f32 / 100.0 - 1.0);
            let step = poll(&mut gate, &mut fake, true, menu);
            assert_eq!(step.neutral, menu == I);
            let read = gate.title_pad(&step, raw);
            if step.neutral {
                assert_eq!(read, PadState::default());
                gate.menu_keys(t * 8, &down, buttons);
                down_at_close.clone_from(&down);
                let_go.clear();
                assert!(!fake.captured);
            } else {
                assert_eq!((read.left_x, read.right_trigger), (raw.left_x, raw.right_trigger));
                assert_eq!(read.buttons & !raw.buttons, 0);
                let title = gate.title_keys(down.clone(), true);
                for k in &down {
                    let kept = !title.contains(k);
                    let menu_key = *k == F6 || *k == F8;
                    let still_held = down_at_close.contains(k) && !let_go.contains(k);
                    assert_eq!(kept, menu_key || still_held, "key {k:#x} at {t}");
                }
                for k in &down_at_close {
                    if !down.contains(k) && !let_go.contains(k) {
                        let_go.push(*k);
                    }
                }
                gate.pads_read(&step, buttons);
            }
        }
    }

    #[test]
    fn a_menu_press_names_its_source_even_when_the_key_is_already_up() {
        let mut gate = Gate::default();
        gate.menu_keys_from(0, &[], 0);
        // A keyboard tap seen for one poll: keyboard, not pad.
        assert_eq!(gate.menu_keys_from(10, &[0x08], 0), [(0x08, false)]);
        gate.menu_keys_from(20, &[], 0);
        // The same key from a pad's button (B) with the keyboard key up.
        assert_eq!(gate.menu_keys_from(30, &[], B), [(0x08, true)]);
    }
}
