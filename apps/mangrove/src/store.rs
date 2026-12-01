//! Saved window settings: `key=value` lines, written as UTF-8 by the window
//! (never through the ANSI profile functions). Pure.

use crate::choices::{Choices, Console};

/// The preset choice saved for "Automatic".
pub const AUTO: &str = "auto";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Saved {
    pub disable_motion_blur: bool,
    /// "Experimental: skip large copy-back" (off by default; refused while rt or fast copy is on).
    pub exp_copy_back: bool,
    /// Empty = `game\` beside play-coolfox\ (the .cmd default).
    pub game_dir: String,
    /// The launcher (`choices.memory`) follows the preset and is not saved.
    pub choices: Choices,
    /// [`AUTO`] or a preset id (its file name without `.txt`).
    pub preset: String,
}

impl Default for Saved {
    fn default() -> Self {
        Saved { disable_motion_blur: false, exp_copy_back: false, game_dir: String::new(), choices: Choices::default(), preset: AUTO.to_string() }
    }
}

pub fn to_text(s: &Saved) -> String {
    let c = &s.choices;
    let b = |v: bool| if v { "1" } else { "0" };
    format!(
        "# Mangrove launcher settings (written by the launcher window)\r\n\
game_dir={}\r\nconsole={}\r\npreset={}\r\nrt={}\r\nfps30={}\r\nfastcopy={}\r\nfg={}\r\ndisable_motion_blur={}\r\nexp_copy_back={}\r\n",
        s.game_dir,
        match c.console {
            Console::S => "s",
            Console::X => "x",
        },
        s.preset,
        b(c.rt),
        b(c.fps30),
        b(c.fastcopy),
        b(c.fg),
        b(s.disable_motion_blur),
        b(s.exp_copy_back),
    )
}

/// Unknown keys and bad values fall back to the defaults (an older file's
/// `memory=` line is ignored: the preset picks the launcher now; so is its
/// `copyall=` line: copying everything back is the launchers' default now,
/// and fast copy is on only when chosen).
pub fn from_text(text: &str) -> Saved {
    let mut s = Saved::default();
    for line in text.lines() {
        let Some((k, v)) = line.split_once('=') else { continue };
        let on = v.trim() == "1";
        match k.trim() {
            "game_dir" => {
                if check_game_dir(v).is_ok() {
                    s.game_dir = v.to_string();
                }
            }
            "console" => s.choices.console = if v.trim() == "x" { Console::X } else { Console::S },
            "preset" => {
                let v = v.trim();
                if !v.is_empty() && v.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c)) {
                    s.preset = v.to_string();
                }
            }
            "rt" => s.choices.rt = on,
            "fps30" => s.choices.fps30 = on,
            "fastcopy" => s.choices.fastcopy = on,
            "fg" => s.choices.fg = on,
            "disable_motion_blur" => s.disable_motion_blur = on,
            "exp_copy_back" => s.exp_copy_back = on,
            _ => {}
        }
    }
    s
}

/// The .cmd cannot carry `%` or `"` in a folder; control characters would
/// break the settings file.
pub fn check_game_dir(dir: &str) -> Result<(), &'static str> {
    if dir.contains(['%', '"']) {
        return Err("the game folder cannot hold % or \"");
    }
    if dir.chars().any(char::is_control) {
        return Err("the game folder holds a control character");
    }
    if dir.starts_with(r"\\") {
        return Err(r"a network (\\) game folder is not supported; copy the title to a local drive");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::choices::Memory;

    #[test]
    fn round_trip() {
        for dir in [
            "",
            r"D:\Games\dump",
            r"C:\Program Files (x86)\R & D\title",
            r"C:\Users\Zoë\Spiele\ゲーム",
            r"E:\a b\c",
        ] {
            for preset in [AUTO, "8gb-card", "my_own.2"] {
                let s = Saved {
                    disable_motion_blur: true,
                    exp_copy_back: true,
                    game_dir: dir.to_string(),
                    choices: Choices {
                        console: Console::X,
                        memory: Memory::Normal,
                        rt: true,
                        fps30: false,
                        fastcopy: true,
                        fg: true,
                    },
                    preset: preset.to_string(),
                };
                assert_eq!(from_text(&to_text(&s)), s, "{dir} {preset}");
            }
        }
        assert_eq!(from_text("junk\nmemory=16gb\npreset=a b\n"), Saved::default());
        assert_eq!(from_text("copyall=1\n"), Saved::default(), "an old Safe picture line does not turn fast copy on");
        assert!(from_text("fastcopy=1\n").choices.fastcopy);
        assert!(!Saved::default().exp_copy_back, "the experimental option is off by default");
        assert!(!from_text("fastcopy=1\nrt=1\n").exp_copy_back, "an older file has it off");
        assert!(from_text("exp_copy_back=1\n").exp_copy_back);
        assert!(!from_text("exp_copy_back=0\n").exp_copy_back);
        assert_eq!(from_text("preset=..\\x\n").preset, AUTO, "a preset id is a plain name");
    }

    #[test]
    fn refused_folders() {
        assert!(check_game_dir(r"C:\100% games").is_err());
        assert!(check_game_dir("C:\\\"q\"").is_err());
        assert!(check_game_dir("C:\\a\nb").is_err());
        assert!(check_game_dir(r"\\server\share\title").is_err());
        assert!(check_game_dir(r"C:\Program Files (x86)\R & D").is_ok());
        assert_eq!(from_text("game_dir=C:\\100% bad\n").game_dir, "");
    }
}
