//! Window choices -> (.cmd file, argument words). Pure.
//!
//! Word order: `<s|x> <rt|-> <30|-> - [fg] [fastcopy]`. The 4th position is
//! always `-`, so the rig-only `auto` (and `cap`, `prof`, `alt`) is never sent.
//! `copyall` is never sent either: the launchers accept it and it changes
//! nothing (copying everything back is their default).

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Console {
    S,
    X,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Memory {
    Normal,
    Ram16,
    Card8,
}

impl Memory {
    pub const ALL: [Memory; 3] = [Memory::Normal, Memory::Ram16, Memory::Card8];

    /// The `.cmd` this choice runs in the launcher family the window drives
    /// ([`crate::flavor::current`]: the Mangrove names unless the window found
    /// `play-hotline\`).
    pub fn cmd_file(self) -> &'static str {
        crate::flavor::current().cmd_file(self)
    }

    /// The Mangrove family's launcher: one per memory class.
    pub fn mangrove_cmd_file(self) -> &'static str {
        match self {
            Memory::Normal => "Play-mangrove.cmd",
            Memory::Ram16 => "Play-mangrove-16gb.cmd",
            Memory::Card8 => "Play-mangrove-sweep.cmd",
        }
    }

    /// The text in the Memory list. Both non-default launchers are untested.
    pub fn label(self) -> &'static str {
        use crate::flavor::Flavor;
        match (crate::flavor::current(), self) {
            (_, Memory::Normal) => "Normal",
            (Flavor::Mangrove, Memory::Ram16) => "16 GB RAM (untested; includes the 8 GB card sweep)",
            (Flavor::Mangrove, Memory::Card8) => "8 GB graphics card (untested)",
            // Hotline has one launcher; these two only ask for the matching presets' settings.
            (Flavor::Hotline, Memory::Ram16) => "16 GB RAM (untested; same launcher, low-RAM settings in the preset)",
            (Flavor::Hotline, Memory::Card8) => "8 GB graphics card (untested; same launcher, sweep in the preset)",
        }
    }


    pub fn key(self) -> &'static str {
        match self {
            Memory::Normal => "normal",
            Memory::Ram16 => "16gb",
            Memory::Card8 => "8gb",
        }
    }

    pub fn from_key(key: &str) -> Option<Memory> {
        Memory::ALL.into_iter().find(|m| m.key() == key)
    }

    pub fn index(self) -> usize {
        match self {
            Memory::Normal => 0,
            Memory::Ram16 => 1,
            Memory::Card8 => 2,
        }
    }

    pub fn from_index(i: usize) -> Memory {
        Memory::ALL.get(i).copied().unwrap_or(Memory::Normal)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Choices {
    pub console: Console,
    pub memory: Memory,
    /// Ray-traced lighting (2nd word `rt`); the .cmd then keeps the safe copy
    /// (fast copy off), even with `fastcopy`.
    pub rt: bool,
    /// Frame rate capped at 30 (3rd word `30`); otherwise uncapped.
    pub fps30: bool,
    /// Fast copy (word `fastcopy`): copy-back by memory class and more lists
    /// in the air. Experimental: faster, known to stretch faces. Off by default.
    pub fastcopy: bool,
    /// Frame generation from the start (word `fg`).
    pub fg: bool,
}

impl Default for Choices {
    fn default() -> Self {
        Choices {
            console: Console::S,
            memory: Memory::Normal,
            rt: false,
            fps30: false,
            fastcopy: false,
            fg: false,
        }
    }
}

/// Words the rig uses that the window never sends.
pub const RIG_ONLY: [&str; 5] = ["cap", "auto", "prof", "alt", "fast"];

/// A word the launchers accept that does nothing (the default copies
/// everything back); the window never sends it.
pub const NO_OP: &str = "copyall";

impl Choices {
    /// Fast copy as the game gets it: `rt` turns it off in the .cmd.
    pub fn fastcopy_effective(&self) -> bool {
        self.fastcopy && !self.rt
    }

    pub fn words(&self) -> Vec<&'static str> {
        let mut w = vec![
            match self.console {
                Console::S => "s",
                Console::X => "x",
            },
            if self.rt { "rt" } else { "-" },
            if self.fps30 { "30" } else { "-" },
            "-",
        ];
        if self.fg {
            w.push("fg");
        }
        // rt undoes all that fastcopy does (checked against the .cmd in tests),
        // so it is not sent with rt.
        if self.fastcopy_effective() {
            w.push("fastcopy");
        }
        w
    }

    /// The line shown as "Runs:" and written to `<run>\launcher.txt`.
    pub fn command_line(&self) -> String {
        format!("{} {}", self.memory.cmd_file(), self.words().join(" "))
    }

    /// Every combination the window can produce (96).
    pub fn all() -> Vec<Choices> {
        let mut v = Vec::new();
        for console in [Console::S, Console::X] {
            for memory in Memory::ALL {
                for bits in 0u8..16 {
                    v.push(Choices {
                        console,
                        memory,
                        rt: bits & 1 != 0,
                        fps30: bits & 2 != 0,
                        fastcopy: bits & 4 != 0,
                        fg: bits & 8 != 0,
                    });
                }
            }
        }
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_combinations_map_to_words() {
        let all = Choices::all();
        assert_eq!(all.len(), 96);
        for c in &all {
            let w = c.words();
            assert!(w.len() >= 4 && w.len() <= 6, "{w:?}");
            assert!(matches!(w[0], "s" | "x"));
            assert!(matches!(w[1], "rt" | "-"));
            assert!(matches!(w[2], "30" | "-"));
            assert_eq!(w[3], "-", "4th word is always '-' so auto is never sent");
            for word in &w {
                assert!(!RIG_ONLY.contains(word), "rig-only word {word} sent");
            }
            assert_eq!(w.contains(&"fg"), c.fg);
            assert_eq!(w.contains(&"fastcopy"), c.fastcopy && !c.rt);
            assert!(!w.contains(&NO_OP), "{NO_OP} is never sent");
            assert_eq!(w[1] == "rt", c.rt);
            assert_eq!(w[2] == "30", c.fps30);
            assert_eq!(w[0] == "x", c.console == Console::X);
        }
    }

    #[test]
    fn memory_picks_the_file() {
        let mut c = Choices::default();
        assert_eq!(c.command_line(), "Play-mangrove.cmd s - - -");
        assert!(!c.fastcopy, "fast copy is off by default");
        c.fastcopy = true;
        assert_eq!(c.command_line(), "Play-mangrove.cmd s - - - fastcopy");
        assert!(c.fastcopy_effective());
        c.fastcopy = false;
        c.memory = Memory::Ram16;
        assert!(c.command_line().starts_with("Play-mangrove-16gb.cmd "));
        c.memory = Memory::Card8;
        c.console = Console::X;
        c.rt = true;
        c.fastcopy = true;
        c.fg = true;
        assert_eq!(c.command_line(), "Play-mangrove-sweep.cmd x rt - - fg", "rt: fastcopy not sent");
        assert!(!c.fastcopy_effective(), "ray-traced lighting turns fast copy off");
    }

    #[test]
    fn memory_keys_round_trip() {
        for m in Memory::ALL {
            assert_eq!(Memory::from_key(m.key()), Some(m));
            assert_eq!(Memory::from_index(m.index()), m);
        }
        assert_eq!(Memory::from_key("x"), None);
        assert!(Memory::Ram16.label().contains("untested"));
        assert!(Memory::Card8.label().contains("untested"));
    }
}
