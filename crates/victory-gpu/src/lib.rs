//! D3D12.X on host D3D12.
//!
//! D3D12.X records commands from code inlined into the title, which writes
//! packets into the command list while its put pointer is below a limit and
//! calls the list's method otherwise. Our lists keep the limits at zero, so
//! every command arrives here as a call, to be run on host D3D12. The
//! title's GPU addresses are CPU addresses (console memory is unified).
//!
//! [`device`] is the device object titles create, [`dxgi`] its adapter side,
//! [`resource`] heaps and resources, [`fence`] fences, [`queue`] command
//! queues, [`list`] command allocators and lists, [`descriptor`]
//! descriptor heaps, [`root`] root signatures, [`query`] query heaps,
//! [`signature`] command signatures, [`pipeline`] pipeline states,
//! [`frame`] frame pacing, [`object`] what all console graphics objects
//! share, [`console`] which console model the title sees. Planned:
//! `present` (swap chain).

pub mod allocclass;
#[cfg(windows)]
mod background;
mod bufpool;
#[cfg(windows)]
mod probe;
mod ambient;
#[cfg(all(windows, feature = "diagnostics"))]
mod capture;
#[cfg(windows)]
mod compose;
#[cfg(windows)]
#[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
mod grab;
#[cfg(feature = "diagnostics")]
mod flicker;
pub mod console;
#[cfg(windows)]
mod copykeep;
#[cfg(all(windows, feature = "diagnostics"))]
mod copystat;
#[cfg(all(windows, feature = "diagnostics"))]
mod faultbook;
#[cfg(windows)]
mod cores;
/// `VICTORY_OWN_CPUS` (launch only; unset: nothing): our threads' processors
/// apart from the title's, given before any title thread runs.
#[cfg(windows)]
pub use cores::own_cpus_at_launch;
/// A background thread of ours, on itself: the slow cores under a hybrid
/// `VICTORY_OWN_CPUS`, else nothing.
#[cfg(windows)]
pub use cores::keep_background_thread;
#[cfg(windows)]
mod oomrec;
#[cfg(windows)]
mod othercount;
pub mod descriptor;
pub mod device;
mod deser;
#[cfg(windows)]
mod draw;
mod dropwhy;
pub mod dxgi;
#[cfg(windows)]
mod external;
pub mod fence;
pub mod frame;
pub mod holders;
#[cfg(all(windows, feature = "diagnostics"))]
mod book;
#[cfg(windows)]
mod host;
/// Hardware ray tracing (`VICTORY_HW_RT=1`): DXR 1.1 structures for the
/// title's `XboxBvhBuilder` calls (`victory-hle`'s `xboxbvh` module).
#[cfg(windows)]
pub mod hwrt;
#[cfg(windows)]
mod indirect;
#[cfg(windows)]
mod inplace;
#[cfg(windows)]
mod land;
#[cfg(windows)]
mod lazy;
pub mod list;
pub mod object;
pub mod pipeline;
#[cfg(windows)]
mod picked;
#[cfg(windows)]
mod passframe;
#[cfg(windows)]
mod pool;
#[cfg(all(windows, feature = "diagnostics"))]
mod popwatch;
#[cfg(windows)]
mod primitive;
pub mod query;
pub mod queue;
#[cfg(windows)]
mod perf;
#[cfg(windows)]
mod prepsplit;
#[cfg(windows)]
mod reflection;
#[cfg(all(windows, feature = "diagnostics"))]
pub mod replay;
#[cfg(windows)]
mod autotrim;
#[cfg(windows)]
mod residency;
#[cfg(windows)]
mod fetchmem;
pub mod resource;
pub mod root;
#[cfg(windows)]
mod safecopy;
#[cfg(windows)]
mod sampler;
#[cfg(windows)]
pub mod shader_cache;
#[cfg(windows)]
mod memory;
#[cfg(windows)]
mod shadow;
#[cfg(windows)]
mod shared;
#[cfg(windows)]
mod tiles;
#[cfg(windows)]
mod tile_lists;
pub mod signature;
#[cfg(windows)]
pub mod streamline;
#[cfg(windows)]
mod picture;
/// `VICTORY_STREAM_TRACE=1`: request -> refresh -> present times (log-only).
pub mod stream_trace;
#[cfg(windows)]
pub mod upscale_fallback;
mod switch;
#[cfg(windows)]
pub(crate) mod switches;
#[cfg(all(windows, feature = "diagnostics"))]
mod ab;
#[cfg(windows)]
mod tdr;
#[cfg(windows)]
mod d3d12core;
#[cfg(windows)]
mod texture;
pub mod timeline;
#[cfg(windows)]
pub mod titlewrite;
#[cfg(windows)]
mod upload;
#[cfg(windows)]
mod epochs;
#[cfg(windows)]
mod watch;
#[cfg(windows)]
mod wcnoback;
#[cfg(windows)]
mod memclass;
#[cfg(windows)]
mod texback;
#[cfg(windows)]
mod title_raise;
#[cfg(windows)]
mod bufferheaps;
#[cfg(windows)]
mod neutral;
#[cfg(windows)]
mod winaudit;
#[cfg(windows)]
mod wtaudit;
#[cfg(windows)]
mod throttle;
#[cfg(windows)]
mod stretchroute;
#[cfg(all(windows, test))]
mod release_defaults;

#[cfg(windows)]
pub use host::on_failure;
/// Drops spare D3D12 upload scratch buffers to reclaim Windows committed
/// memory; the bytes freed. Call before retrying a refused `MEM_COMMIT`.
#[cfg(windows)]
pub use host::trim_spare_all;

/// The mod menu and the control port (`VICTORY_MOD_MENU=1`, `VICTORY_CONTROL=1`),
/// for the input side: keys the control port presses, and whether a window is
/// the menu's (the title's input does not count the menu as the title's focus);
/// with `VICTORY_MENU_INPUT=1`, the menu's mode and the keys it is sent.
#[cfg(windows)]
pub mod modmenu {
    pub use crate::host::modmenu::controls::{BindingRow, ControlsMenu, MouseSettings, register_controls};
    pub use crate::host::modmenu::input::{Seen as MenuSeen, keys as menu_keys, keys_from as menu_keys_from, seen as menu_seen};
    pub use crate::host::modmenu::memory::set_title_image;
    pub use crate::host::modmenu::{injected_keys, is_menu_window};
}

/// Whether `switch` is on now, if it is one of those `VICTORY_AB` turns on and
/// off while the title runs (`ab`).
#[cfg(all(windows, feature = "diagnostics"))]
pub fn switched(switch: &str) -> Option<bool> {
    ab::pick(switch)
}

/// What the frame is at (`copystat::phase`), for the sampling profiler.
#[cfg(all(windows, feature = "diagnostics"))]
pub fn frame_phase() -> u32 {
    copystat::phase()
}

/// Frames the title has begun (its frame waits that ended), for logs.
pub fn frames_begun() -> u64 {
    frame::current()
}
#[cfg(windows)]
pub use inplace::{title_memory_freeing, title_memory_section, title_memory_section_gone, title_memory_view};
#[cfg(windows)]
pub use lazy::title_memory_private;
#[cfg(windows)]
pub use wcnoback::{title_memory_write_combined, title_memory_write_combined_released};
#[cfg(windows)]
pub use memclass::{title_memory_protection, title_memory_protection_freed, title_memory_protection_unknown};
#[cfg(windows)]
pub use watch::{
    MappingRanges, kernel_writing, mapping_stripes, title_memory_remapping_in, title_memory_allocated, title_memory_freed, title_memory_reading, title_memory_remapped,
    title_memory_remapping, title_memory_splitting, title_memory_unmapping, title_memory_written,
    writing as kernel_will_write,};
#[cfg(windows)]
pub use watch::{
    UrgentGuards, map_decouple, map_decouple_batch, map_decouple_here, map_decouple_noted, map_decouple_say, map_first,
    map_first_here, urgent_guards,
};
#[cfg(windows)]
pub use title_raise::{
    RAISED_TO, TitleRaise, title_priority_forget, title_priority_given, title_priority_set, title_raise, title_raise_here,
};

/// Stream fix 2 (live switch `stream_first`, default off: nothing done):
/// a DirectStorage request's bytes are in title memory `[at, at + len)`, an
/// address where the title sees them. The placed textures there go first at
/// the next pass over textures picked by index.
#[cfg(windows)]
pub fn stream_written(at: usize, len: usize) {
    descriptor::host::streamed(at, len);
}

/// `VICTORY_WATCH_LARGE_XMEM` (live switch `watch_large_xmem`, default off):
/// whether `XMemAllocDefault` reserves blocks of 1 MiB or more with write
/// watch (trustno1 #1038).
#[cfg(windows)]
pub fn watch_large_xmem() -> bool {
    perf::WATCH_LARGE_XMEM.on()
}

/// `VICTORY_DSTORAGE_OVERWRITE` (live switch `dstorage_overwrite`, default
/// off): DirectStorage's source and zlib buffers are reused without zeroing
/// (trustno1 #3607).
#[cfg(windows)]
pub fn dstorage_overwrite() -> bool {
    perf::DSTORAGE_OVERWRITE.on()
}

/// `VICTORY_DSTORAGE_FILE_HOLD` (live switch `dstorage_file_hold`, default
/// off): a DirectStorage read holds its file object until done (trustno1
/// #3586).
#[cfg(windows)]
pub fn dstorage_file_hold() -> bool {
    perf::DSTORAGE_FILE_HOLD.on()
}
