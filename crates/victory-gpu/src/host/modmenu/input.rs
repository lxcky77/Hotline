//! How the mod menu takes input (`VICTORY_MENU_INPUT`).
//!
//! - `0` (the default): as before. The menu's window takes the foreground
//!   and the keyboard when it opens, so the title's input reads "not
//!   focused": the cursor is let go, keys and mouse stop, the pad goes on.
//! - `1`: the menu's window never takes the foreground or the keyboard. It
//!   is hidden or shown in one of two modes. Passive (F6): shown, the title
//!   keeps every input, the cursor stays captured, clicks go through the
//!   window to the title's. Interactive (F8): the menu takes the pointer
//!   (the cursor is let go and shown) and the keys and pad buttons, which it
//!   gets from the title's input poll (victory-hle's `gameinput`) as
//!   [`KEY_MESSAGE`]s; the title reads every device at rest and its rumble
//!   is held, as a title without input focus does. Closing it (F8, Esc,
//!   Backspace on the first page, the pad's Start) hands everything back:
//!   the cursor is captured again if it was when the menu took it.
//! - `2`: as `1`, and while interactive the title is also told it is
//!   constrained (its constrained-change routines run with true, and with
//!   false at the close), as the console tells a title that lost focus.
//!
//! What a title without focus sees is the platform documentation's (input
//! fundamentals, "Application Focus"; the game life cycle, "Constrained" and
//! the Running to Constrained transition): readings at rest on every
//! device, rumble held, constrained. A title with focus gets every device
//! unchanged. The menu produces one of those two and nothing in between.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU8, Ordering};

use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_APP};

victory_core::launch_var!("VICTORY_MENU_INPUT", "0", "How the F8 menu takes input: its window takes the foreground (0); never, shown passive (F6, the title keeps all input) or interactive (F8, the title's input at rest) (1); 2: as 1, and the title is told it is constrained while interactive");

/// What the switch asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    /// `0`: the window takes the foreground, as before.
    Window,
    /// `1` and `2` (`tell`): never; passive and interactive modes.
    Overlay { tell: bool },
}

pub(crate) fn parse_kind(value: Option<&str>) -> Kind {
    match value.map(str::trim) {
        Some("1") => Kind::Overlay { tell: false },
        Some("2") => Kind::Overlay { tell: true },
        _ => Kind::Window,
    }
}

/// The switch, read once.
pub(crate) fn kind() -> Kind {
    static KIND: OnceLock<Kind> = OnceLock::new();
    *KIND.get_or_init(|| parse_kind(std::env::var("VICTORY_MENU_INPUT").ok().as_deref()))
}

/// The menu's mode with [`Kind::Overlay`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Mode {
    Hidden,
    /// Shown; the title keeps every input.
    Passive,
    /// Shown with its row cursor; the menu takes the input. `from_passive`:
    /// closing it goes back to passive, not hidden.
    Interactive { from_passive: bool },
}

impl Mode {
    /// F8: interactive, or closed back to where it came from.
    pub(crate) fn f8(self) -> Mode {
        match self {
            Mode::Hidden => Mode::Interactive { from_passive: false },
            Mode::Passive => Mode::Interactive { from_passive: true },
            Mode::Interactive { .. } => self.close(),
        }
    }

    /// F6: passive shown or hidden; from interactive, passive (the input
    /// handed back, the menu kept on screen).
    pub(crate) fn f6(self) -> Mode {
        match self {
            Mode::Hidden | Mode::Interactive { .. } => Mode::Passive,
            Mode::Passive => Mode::Hidden,
        }
    }

    /// Esc, Backspace on the first page, the window's close: interactive
    /// ends (back to passive if it came from there); passive hides.
    pub(crate) fn close(self) -> Mode {
        match self {
            Mode::Interactive { from_passive: true } => Mode::Passive,
            _ => Mode::Hidden,
        }
    }

    pub(crate) fn shown(self) -> bool {
        self != Mode::Hidden
    }

    pub(crate) fn interactive(self) -> bool {
        matches!(self, Mode::Interactive { .. })
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Mode::Hidden => "hidden",
            Mode::Passive => "passive",
            Mode::Interactive { .. } => "interactive",
        }
    }
}

/// The menu as the title's input poll sees it (victory-hle's `gameinput`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Seen {
    /// `VICTORY_MENU_INPUT=0`, or no menu: as before.
    Window,
    Hidden,
    Passive,
    /// The menu takes the input; `tell`: the title is told it is constrained.
    Interactive { tell: bool },
}

static SEEN: AtomicU8 = AtomicU8::new(0);

fn code(seen: Seen) -> u8 {
    match seen {
        Seen::Window => 0,
        Seen::Hidden => 1,
        Seen::Passive => 2,
        Seen::Interactive { tell: false } => 3,
        Seen::Interactive { tell: true } => 4,
    }
}

fn decode(code: u8) -> Seen {
    match code {
        1 => Seen::Hidden,
        2 => Seen::Passive,
        3 => Seen::Interactive { tell: false },
        4 => Seen::Interactive { tell: true },
        _ => Seen::Window,
    }
}

/// What the title's input reads of `mode` under `kind`.
pub(crate) fn seen_as(kind: Kind, mode: Mode) -> Seen {
    match (kind, mode) {
        (Kind::Window, _) => Seen::Window,
        (Kind::Overlay { .. }, Mode::Hidden) => Seen::Hidden,
        (Kind::Overlay { .. }, Mode::Passive) => Seen::Passive,
        (Kind::Overlay { tell }, Mode::Interactive { .. }) => Seen::Interactive { tell },
    }
}

/// The menu's thread says its mode.
pub(crate) fn publish(kind: Kind, mode: Mode) {
    SEEN.store(code(seen_as(kind, mode)), Ordering::Relaxed);
}

/// The menu as the title's input poll sees it now: one load.
pub fn seen() -> Seen {
    decode(SEEN.load(Ordering::Relaxed))
}

/// The message a key for the menu comes in: the virtual key in `wParam`.
pub(crate) const KEY_MESSAGE: u32 = WM_APP + 0x38;

/// Keys pressed for the interactive menu (virtual keys, in order: press
/// edges and repeats), from the title's input poll. Each is posted to the
/// menu's thread; nothing happens without a menu window.
pub fn keys(vks: &[u8]) {
    let hwnd = super::MENU_WINDOW.load(Ordering::Relaxed);
    if hwnd == 0 {
        return;
    }
    for &vk in vks {
        // SAFETY: a post to our menu window; a gone window fails the call.
        unsafe { PostMessageW(hwnd as HWND, KEY_MESSAGE, usize::from(vk), 0) };
    }
}

/// The same with each key's source (`true`: a pad's button): the source
/// goes in `lParam`, so the menu does not guess it from the keyboard's state
/// at handling time (a quick tap is up by then).
pub fn keys_from(presses: &[(u8, bool)]) {
    let hwnd = super::MENU_WINDOW.load(Ordering::Relaxed);
    if hwnd == 0 {
        return;
    }
    for &(vk, pad) in presses {
        // SAFETY: a post to our menu window; a gone window fails the call.
        unsafe { PostMessageW(hwnd as HWND, KEY_MESSAGE, usize::from(vk), isize::from(pad)) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_switch_reads_0_1_2() {
        assert_eq!(parse_kind(None), Kind::Window);
        assert_eq!(parse_kind(Some("0")), Kind::Window);
        assert_eq!(parse_kind(Some("x")), Kind::Window);
        assert_eq!(parse_kind(Some("1")), Kind::Overlay { tell: false });
        assert_eq!(parse_kind(Some(" 2 ")), Kind::Overlay { tell: true });
    }

    #[test]
    fn f8_f6_and_close_move_between_the_modes() {
        use Mode::*;
        let i = |from_passive| Interactive { from_passive };
        // F8 opens interactive and closes back to where it came from.
        assert_eq!(Hidden.f8(), i(false));
        assert_eq!(i(false).f8(), Hidden);
        assert_eq!(Passive.f8(), i(true));
        assert_eq!(i(true).f8(), Passive);
        // F6 shows and hides passive; from interactive it keeps the menu shown.
        assert_eq!(Hidden.f6(), Passive);
        assert_eq!(Passive.f6(), Hidden);
        assert_eq!(i(false).f6(), Passive);
        assert_eq!(i(true).f6(), Passive);
        // Esc and the like.
        assert_eq!(i(false).close(), Hidden);
        assert_eq!(i(true).close(), Passive);
        assert_eq!(Passive.close(), Hidden);
        assert_eq!(Hidden.close(), Hidden);
        assert!(!Hidden.shown() && Passive.shown() && i(false).shown());
        assert!(!Passive.interactive() && i(true).interactive());
    }

    #[test]
    fn the_title_reads_the_mode_only_with_the_overlay() {
        let all = [Mode::Hidden, Mode::Passive, Mode::Interactive { from_passive: false }];
        for m in all {
            assert_eq!(seen_as(Kind::Window, m), Seen::Window);
        }
        let overlay = Kind::Overlay { tell: true };
        assert_eq!(seen_as(overlay, Mode::Passive), Seen::Passive);
        assert_eq!(seen_as(overlay, Mode::Interactive { from_passive: true }), Seen::Interactive { tell: true });
        for s in [Seen::Window, Seen::Hidden, Seen::Passive, Seen::Interactive { tell: false }, Seen::Interactive { tell: true }] {
            assert_eq!(decode(code(s)), s);
        }
    }
}
