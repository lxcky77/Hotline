//! Which launcher family the window drives: the Mangrove `play-coolfox\`
//! launchers or the Hotline `play-hotline\` ones. Pure, apart from one
//! process-wide choice the window makes once at start ([`set`]); anything that
//! never calls it (every unit and integration test) sees the Mangrove names,
//! exactly as before Hotline existed.
//!
//! Both families speak the same words (`<s|x> <rt|-> <30|-> - [fg] [fastcopy]`)
//! and follow the same launcher conventions that [`crate::cmdfile`] reads
//! (line 2 banner, `CONSOLE` / `RUN` / `VICTORY_CACHE_DIR` lines, the start
//! line), so the rest of the crate is the same for both.

use crate::choices::Memory;
use std::sync::OnceLock;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Flavor {
    Mangrove,
    Hotline,
}

/// Release of the Hotline launchers (line 2 of every `play-hotline\*.cmd`
/// that the window starts carries it).
pub const HOTLINE_RELEASE: &str = "0.1.0";

impl Flavor {
    /// The name shown in the window's title bar and banner.
    pub fn product(self) -> &'static str {
        match self {
            Flavor::Mangrove => "Mangrove",
            Flavor::Hotline => "Hotline",
        }
    }

    /// The launcher folder beside the window's exe.
    pub fn play_dir(self) -> &'static str {
        match self {
            Flavor::Mangrove => "play-coolfox",
            Flavor::Hotline => "play-hotline",
        }
    }

    /// The version every launcher of this family must carry on line 2.
    pub fn release(self) -> &'static str {
        match self {
            Flavor::Mangrove => crate::RELEASE,
            Flavor::Hotline => HOTLINE_RELEASE,
        }
    }

    /// The default Play launcher; it is also what marks a folder as this family's.
    pub fn play_cmd(self) -> &'static str {
        match self {
            Flavor::Mangrove => "Play-mangrove.cmd",
            Flavor::Hotline => "Play-hotline.cmd",
        }
    }

    /// The warm-up launcher.
    pub fn warm_cmd(self) -> &'static str {
        match self {
            Flavor::Mangrove => crate::WARM_CMD,
            Flavor::Hotline => "Warm-hotline.cmd",
        }
    }

    /// The DLSS download script.
    pub fn dlss_cmd(self) -> &'static str {
        "Get-DLSS.cmd"
    }

    /// The `.cmd` a Memory choice runs. Mangrove has one launcher per memory
    /// class; Hotline has one launcher and puts the memory classes in presets
    /// (`presets\16gb-ram.txt`, `presets\nvidia-8gb.txt`), so all three map to it.
    pub fn cmd_file(self, m: Memory) -> &'static str {
        match self {
            Flavor::Mangrove => m.mangrove_cmd_file(),
            Flavor::Hotline => self.play_cmd(),
        }
    }

    /// Whether a `rem <Product> <version> ...` banner line (line 2) is this family's.
    pub fn banner_prefix(self) -> &'static str {
        match self {
            Flavor::Mangrove => "rem Mangrove ",
            Flavor::Hotline => "rem Hotline ",
        }
    }
}

static CURRENT: OnceLock<Flavor> = OnceLock::new();

/// The window's choice, made once (a second call is ignored).
pub fn set(f: Flavor) {
    let _ = CURRENT.set(f);
}

/// The window's flavor; Mangrove until [`set`] is called.
pub fn current() -> Flavor {
    CURRENT.get().copied().unwrap_or(Flavor::Mangrove)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_two_families_do_not_share_names() {
        let (m, h) = (Flavor::Mangrove, Flavor::Hotline);
        assert_ne!(m.product(), h.product());
        assert_ne!(m.play_dir(), h.play_dir());
        assert_ne!(m.play_cmd(), h.play_cmd());
        assert_ne!(m.warm_cmd(), h.warm_cmd());
        assert_ne!(m.release(), h.release());
        assert_ne!(m.banner_prefix(), h.banner_prefix());
        assert_eq!(h.release(), HOTLINE_RELEASE);
    }

    #[test]
    fn mangrove_names_are_unchanged() {
        let m = Flavor::Mangrove;
        assert_eq!(m.cmd_file(Memory::Normal), "Play-mangrove.cmd");
        assert_eq!(m.cmd_file(Memory::Ram16), "Play-mangrove-16gb.cmd");
        assert_eq!(m.cmd_file(Memory::Card8), "Play-mangrove-sweep.cmd");
        assert_eq!(m.warm_cmd(), "Warm-mangrove.cmd");
        assert_eq!(m.play_dir(), "play-coolfox");
    }

    #[test]
    fn hotline_has_one_play_launcher() {
        let h = Flavor::Hotline;
        for m in Memory::ALL {
            assert_eq!(h.cmd_file(m), "Play-hotline.cmd");
        }
        assert_eq!(h.warm_cmd(), "Warm-hotline.cmd");
        assert_eq!(h.play_dir(), "play-hotline");
    }

    #[test]
    fn default_is_mangrove() {
        // Unit tests never call `set`, so the choice is the default here.
        assert_eq!(current(), Flavor::Mangrove);
    }
}
