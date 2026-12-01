//! Shared plumbing for every VIctory crate and tool.
//!
//! * [`config`]: where the user's files live (never inside the repository).
//! * [`policy`]: the runtime half of rule #1, refusing to write
//!   game-derived data into the source tree.
//! * [`logging`]: one tracing setup for all binaries.
//! * [`start`]: the launch-time start state and the cutscene watch.
//! * [`window`]: `VICTORY_WINDOW=background`, a run the user does not see.

pub mod camera;
pub mod config;
pub mod logging;
pub mod policy;
pub mod start;
pub mod switches;
pub mod teleport;
pub mod window;

pub use config::Config;
pub use policy::{PolicyError, ensure_outside_repo};

/// Set once the title is through its loading (no bake of character skin
/// for a while: `victory-gpu`'s frame gate); the loader then gives the
/// title its playing frame rate (`VICTORY_LOAD_FPS`).
pub static LOADING_OVER: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
