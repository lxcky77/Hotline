//! Launcher window for the play-coolfox `.cmd` launchers: the parts that hold
//! no window code (choices to words, reading the `.cmd` text, run results,
//! saved settings, the snapshot's BMP file, the artwork in `art.rs` and the
//! PNG writer build.rs uses for the icon). The window itself is `main.rs`, its
//! drawing `look.rs`.
//!
//! The `.cmd` files hold the launch defaults. On top of them a launch from
//! the window applies one settings file (presets, thread counts from this
//! CPU, the user's own lines; `presets.rs`), which each launcher reads after
//! its own defaults. Besides that file's lines this crate names only
//! `VICTORY_GAME_DIR` (input the `.cmd` already keeps), `VICTORY_STREAMLINE_DIR`
//! (read from the `.cmd` for display) and the three thread-count names.

pub mod art;
pub mod bmp;
pub mod choices;
pub mod cmdfile;
pub mod flavor;
pub mod png;
pub mod prepared;
pub mod presets;
pub mod runinfo;
pub mod store;

/// The warm-up launcher: makes the pipelines earlier runs asked for, no game
/// window (its run folders are `<time>-mangrove-warm`).
pub const WARM_CMD: &str = "Warm-mangrove.cmd";

/// The release this launcher belongs to. Line 2 of every Play launcher must
/// carry the same version (checked by `tests/cmd_words.rs` and at run time).
pub const RELEASE: &str = "0.4.5-dev.2";
