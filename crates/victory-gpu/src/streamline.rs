//! NVIDIA DLSS Super Resolution and DLSS Frame Generation through NVIDIA
//! Streamline, loaded at run time from a folder of the user's; both off by
//! default.
//!
//! - `VICTORY_DLSS=1`: the title's FidelityFX upscaling (its `ffxDispatch`,
//!   served by `victory_hle::modules::fidelityfx`) is done by DLSS instead,
//!   from the same colour, depth, motion vectors, exposure and reactive mask
//!   into the same output, at the same place of the title's command list.
//!   `VICTORY_DLSS_MODE` (dlaa, quality, balanced, performance,
//!   ultraperformance) is the render scale the app patches the title's
//!   renderer to; the DLSS mode follows the sizes the title then passes.
//!   `VICTORY_DLSS_PRESET` (default, auto, j, k, l, m) picks the model.
//! - `VICTORY_FRAMEGEN=1`: DLSS Frame Generation (2x) on our present from the
//!   start. With `VICTORY_DLSS=1` and `VICTORY_FRAMEGEN` unset it is made
//!   ready but off: the live switch `framegen` (F8 menu) turns it on. The
//!   device's direct queue and the swap chain are made through Streamline's
//!   proxies; every present tags the depth and motion vectors of the last
//!   upscaling submitted before it, with constants made from it, and sends
//!   the latency markers Frame Generation needs (Reflex on). Needs the line
//!   of submissions (`VICTORY_THIN=1` or `VICTORY_ASYNC_SUBMIT=1`).
//! - `VICTORY_STREAMLINE_DIR`: the folder of `sl.interposer.dll`, its plugins
//!   and NGX's DLLs (default [`DEFAULT_DIR`]).
//!
//! Anything missing (the folder, a signature, a feature on this GPU, the
//! device hand-over) leaves the title's own upscaling and our plain present
//! as they were, with a warning in the log.
//!
//! Streamline is used with manual hooking: nothing of D3D12 or DXGI is
//! hooked globally; only the objects handed to `slUpgradeInterface` are
//! proxies (the device that makes the direct queue, the factory that makes
//! the swap chain, and what they make).

#![allow(clippy::not_unsafe_ptr_arg_deref)]

pub(crate) mod abi;
pub mod plan;

pub use plan::Mode;

use std::ffi::{CStr, c_char, c_void};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::*};
use std::sync::{Arc, Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::core::Interface;

use crate::object::Object;

/// Where `sl.interposer.dll` is looked for without `VICTORY_STREAMLINE_DIR`.
pub const DEFAULT_DIR: &str = r"C:\dev\sdk\streamline-sdk-v2.14.16\bin\x64";
const INTERPOSER: &str = "sl.interposer.dll";
/// The project id NGX is given (engine "custom", no NVIDIA application id).
const PROJECT_ID: &CStr = c"6f0d7b2e-3a41-4c1e-9b57-2d8e4f1a9c30";
const ENGINE_VERSION: &CStr = c"VIctory 0.1";
/// The viewport of the upscaling; frame generation wants 0.
const VIEWPORT_DLSS: u32 = 1;
const VIEWPORT_FG: u32 = 0;

/// What the user asked for, read from the environment once.
#[derive(Clone, Debug)]
pub struct Asked {
    pub dlss: bool,
    pub framegen: bool,
    /// How `framegen` came about ([`plan::framegen_ask`]: ready but off by
    /// default with DLSS, `VICTORY_FRAMEGEN=0` not loaded, `=1` on).
    pub framegen_ask: plan::FramegenAsk,
    pub mode: Mode,
    pub preset: u32,
    pub dir: PathBuf,
    /// `VICTORY_DLSS_JITTER` and `VICTORY_DLSS_MV`: sign or scale fixes.
    pub jitter: [f32; 2],
    pub mvec: [f32; 2],
    /// `VICTORY_DLSS_REACTIVE=0`: the reactive mask is not given to DLSS.
    pub reactive: bool,
    /// `VICTORY_STREAMLINE_LOG=<folder>`: Streamline's own log there, verbose.
    pub log_dir: Option<PathBuf>,
    /// `VICTORY_FRAMEGEN_HUDLESS=0`: with frame generation, no colour
    /// without the interface is copied or tagged where the title draws its
    /// interface into the frame (Series X).
    pub hudless: bool,
    /// `VICTORY_STREAMLINE_PRESENT=1`: with DLSS and no frame generation,
    /// our swap chain is Streamline's proxy of it, so that Streamline sees
    /// the presents (its bookkeeping per frame).
    pub present_hook: bool,
}

victory_core::launch_var!("VICTORY_DLSS", "0", "DLSS Super Resolution through Streamline, where supported (1); makes frame generation ready");
victory_core::launch_var!("VICTORY_DLSS_PRESET", "default", "DLSS Super Resolution model preset (default, auto, e, f, j, k, l, m)");
victory_core::launch_var!("VICTORY_FRAMEGEN", "", "Frame generation at launch: 1 on from the start (with VICTORY_DLSS=1), 0 not loaded; unset: with DLSS made ready but off");
victory_core::launch_var!("VICTORY_FRAMEGEN_REARM", "90", "Consecutive single-frame presents before Streamline frame generation re-arms (0: never)");
victory_core::launch_var!("VICTORY_FRAMEGEN_SNAPSHOT", "0", "Snapshot depth and motion vectors for frame generation where DLSS read them (1)");
victory_core::launch_var!("VICTORY_STREAMLINE_DIR", "", "The Streamline folder (unset: the default beside the exe)");
victory_core::launch_var!("VICTORY_STREAMLINE_PRESENT", "0", "Streamline's present hook (1)");

impl Asked {
    /// The switches; an unknown mode or preset name is an error.
    pub fn from_env() -> Result<Self, String> {
        let var = |name: &str| std::env::var(name).ok();
        let on = |name: &str| var(name).is_some_and(|v| v.trim() == "1");
        let framegen_ask = plan::framegen_ask(var("VICTORY_FRAMEGEN").as_deref(), on("VICTORY_DLSS"));
        let framegen = framegen_ask.wanted();
        let mode = match var("VICTORY_DLSS_MODE") {
            Some(name) => Mode::from_name(&name).ok_or_else(|| {
                format!("VICTORY_DLSS_MODE={name}: not one of dlaa, quality, balanced, performance, ultraperformance")
            })?,
            // Frame generation alone keeps the scene at the output's size.
            None if framegen && !on("VICTORY_DLSS") => Mode::Dlaa,
            None => Mode::Quality,
        };
        let preset = match var("VICTORY_DLSS_PRESET") {
            Some(name) => plan::preset(&name)
                .ok_or_else(|| format!("VICTORY_DLSS_PRESET={name}: not one of default, auto, e, f, j, k, l, m"))?,
            // Unset stays default (0); `auto` picks the model per upscaling mode.
            None => 0,
        };
        Ok(Asked {
            dlss: on("VICTORY_DLSS"),
            framegen,
            framegen_ask,
            mode,
            preset,
            dir: var("VICTORY_STREAMLINE_DIR").map_or_else(|| PathBuf::from(DEFAULT_DIR), PathBuf::from),
            jitter: plan::pair(var("VICTORY_DLSS_JITTER").as_deref()),
            mvec: plan::pair(var("VICTORY_DLSS_MV").as_deref()),
            reactive: var("VICTORY_DLSS_REACTIVE").is_none_or(|v| v.trim() != "0"),
            log_dir: var("VICTORY_STREAMLINE_LOG").filter(|v| !v.trim().is_empty() && v.trim() != "0").map(PathBuf::from),
            hudless: var("VICTORY_FRAMEGEN_HUDLESS").is_none_or(|v| v.trim() != "0"),
            present_hook: on("VICTORY_STREAMLINE_PRESENT"),
        })
    }

    pub fn any(&self) -> bool {
        self.dlss || self.framegen
    }
}

/// What [`init`] made available: the upscaling (the title's renderer may be
/// patched to the FidelityFX path for it) and frame generation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Available {
    pub dlss: bool,
    pub framegen: bool,
}

/// One upscaling the title asked for: a FidelityFX `ffxDispatch` of an
/// upscale, in its own terms (`victory_hle::modules::fidelityfx` reads it).
#[derive(Clone, Copy, Debug)]
pub struct Upscale {
    /// The FidelityFX context.
    pub context: usize,
    /// The title's command list.
    pub list: *const Object,
    /// Colour, depth, motion vectors, exposure, reactive mask, transparency
    /// and composition mask, output: the title's resource (null if none) and
    /// the FidelityFX state it is in.
    pub resources: [(*const Object, u32); 7],
    pub camera: plan::Camera,
    pub pre_exposure: f32,
    pub frame_ms: f32,
}

// SAFETY: pointers to title objects that live until the list has run (the
// title's part, as on the console); nothing else is shared.
unsafe impl Send for Upscale {}

pub const COLOUR: usize = 0;
pub const DEPTH: usize = 1;
pub const MOTION: usize = 2;
pub const EXPOSURE: usize = 3;
pub const REACTIVE: usize = 4;
pub const OUTPUT: usize = 6;

/// What became of an upscaling.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Taken {
    /// DLSS does it: the title's own must not run.
    Dlss,
    /// Only noted for frame generation: the title's own runs.
    Noted,
    /// Neither: the title's own runs. Why, for the log.
    No(&'static str),
}

macro_rules! once {
    ($level:ident, $($arg:tt)*) => {{
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| tracing::$level!($($arg)*));
    }};
}

struct Library(windows_sys::Win32::Foundation::HMODULE);

impl Drop for Library {
    fn drop(&mut self) {
        // SAFETY: this owns the reference LoadLibraryExW took.
        unsafe { windows_sys::Win32::Foundation::FreeLibrary(self.0) };
    }
}

// SAFETY: a module handle.
unsafe impl Send for Library {}
// SAFETY: as above.
unsafe impl Sync for Library {}

/// The library's exported functions.
struct Sl {
    _library: Library,
    init: abi::SlInit,
    is_feature_supported: abi::SlIsFeatureSupported,
    evaluate_feature: abi::SlEvaluateFeature,
    free_resources: abi::SlFreeResources,
    set_tag_for_frame: abi::SlSetTagForFrame,
    get_feature_requirements: abi::SlGetFeatureRequirements,
    get_feature_version: abi::SlGetFeatureVersion,
    upgrade_interface: abi::SlUpgradeInterface,
    set_constants: abi::SlSetConstants,
    get_native_interface: abi::SlGetNativeInterface,
    get_feature_function: abi::SlGetFeatureFunction,
    get_new_frame_token: abi::SlGetNewFrameToken,
    set_d3d_device: abi::SlSetD3DDevice,
    shutdown: abi::SlShutdown,
}

static SL: OnceLock<Sl> = OnceLock::new();

/// What is on once the library is in: the switches and the features found.
struct Plan {
    asked: Asked,
    dlss: bool,
    framegen: bool,
}

static PLAN: OnceLock<Plan> = OnceLock::new();

/// The per-feature functions, once the device is set.
#[derive(Default)]
struct Functions {
    dlss_optimal: Option<abi::SlDlssGetOptimalSettings>,
    dlss_set_options: Option<abi::SlDlssSetOptions>,
    dlssg_set_options: Option<abi::SlDlssgSetOptions>,
    dlssg_get_state: Option<abi::SlDlssgGetState>,
    reflex_set_options: Option<abi::SlReflexSetOptions>,
    pcl_set_marker: Option<abi::SlPclSetMarker>,
}

static FUNCTIONS: OnceLock<Functions> = OnceLock::new();
static DLSS_READY: AtomicBool = AtomicBool::new(false);
static FG_READY: AtomicBool = AtomicBool::new(false);

/// Streamline's proxies kept for frame generation: the device that made the
/// direct queue and the queue the swap chain is made on.
struct Proxies {
    _device: ID3D12Device,
    queue: ID3D12CommandQueue,
}

// SAFETY: D3D12 objects are free-threaded.
unsafe impl Send for Proxies {}
// SAFETY: as above.
unsafe impl Sync for Proxies {}

static PROXIES: OnceLock<Proxies> = OnceLock::new();
/// Our present goes through Streamline's swap chain.
static SWAP_CHAIN_PROXIED: AtomicBool = AtomicBool::new(false);
/// Our swap chain is Streamline's proxy of it ([`present_hooked`]).
static PRESENT_HOOKED: AtomicBool = AtomicBool::new(false);

/// Library calls that are not thread safe, and what the upscaling keeps
/// between frames, one caller at a time.
#[derive(Default)]
struct Calls {
    /// What DLSS answered by output size and mode: the optimal render size and the
    /// mode's minimum and maximum (none where it answered no size). Which size a scene
    /// gets is decided from these each frame, with that frame's render size.
    optimal: Vec<([u32; 2], u32, Option<[[u32; 2]; 3]>)>,
    /// The mode, sizes and preset the last options named.
    last: Option<(u32, [u32; 2], [u32; 2])>,
    /// Frame generation: on, the frames for each rendered one last asked of it (0 off), and
    /// the frame whose simulation began.
    framegen_on: bool,
    framegen_times: u32,
    simulating: Option<u32>,
    /// The live switch `dlss_mode` as last taken up ([`DLSS_LIVE_GEN`]): each
    /// change moves DLSS to a viewport of its own ([`dlss_viewport`]), so its
    /// feature is made anew at the next upscaling, with no history.
    turn: u32,
    /// DLSS evaluated on the viewport of `turn`.
    used: bool,
    /// Viewports left by a change, and the upscaling count ([`UPSCALES`])
    /// when they were: let go of once the card is surely past them.
    retired: Vec<(u32, u64)>,
}

static CALLS: Mutex<Calls> = Mutex::new(Calls {
    optimal: Vec::new(),
    last: None,
    framegen_on: false,
    framegen_times: 0,
    simulating: None,
    turn: 0,
    used: false,
    retired: Vec::new(),
});

/// The `sl::DLSSMode` of the last upscaling DLSS recorded (`u32::MAX`: none
/// yet), for the switch's text and the per-second line.
static LAST_SL_MODE: AtomicU32 = AtomicU32::new(u32::MAX);

/// Takes up a change of `dlss_mode` (between two upscalings: `now` is
/// [`UPSCALES`]): DLSS moves to the next viewport, whose feature Streamline
/// makes at its first upscaling (the history starts anew); the viewport left
/// is let go of [`RETIRE_AFTER`] upscalings later, when no list that names
/// it can still be on the card, so nothing waits for the card. Whether it
/// changed.
fn take_up_switch(calls: &mut Calls, now: u64) -> bool {
    let turn = DLSS_LIVE_GEN.load(Acquire);
    let switched = calls.turn != turn;
    if switched {
        if calls.used {
            calls.retired.push((dlss_viewport(calls.turn), now));
        }
        calls.turn = turn;
        calls.used = false;
        calls.last = None;
        tracing::info!(
            dlss_mode = plan::LiveMode::decode(DLSS_LIVE.load(Relaxed)).text(),
            viewport = dlss_viewport(turn),
            "DLSS: dlss_mode taken up between two upscalings: a new DLSS feature at the next one (history reset); the last one is let go of {RETIRE_AFTER} upscalings later"
        );
    }
    if let Some(sl) = SL.get() {
        calls.retired.retain(|&(viewport, at)| {
            if now < at + RETIRE_AFTER {
                return true;
            }
            let handle = abi::ViewportHandle::new(viewport);
            // SAFETY: a viewport of ours that no list in flight names.
            let code = unsafe { (sl.free_resources)(abi::FEATURE_DLSS, &handle) };
            tracing::info!(viewport, code, result = abi::result_name(code), "DLSS: the feature of an earlier dlss_mode let go of");
            false
        });
    }
    switched
}

/// `dlss_mode` ([`plan::LiveMode`], encoded) and how many times it was set.
static DLSS_LIVE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);
static DLSS_LIVE_GEN: AtomicU32 = AtomicU32::new(0);
/// Upscale dispatches the title made (taken or not): the clock that lets
/// go of retired viewports.
static UPSCALES: AtomicU64 = AtomicU64::new(0);
/// Upscalings after which a retired DLSS viewport is let go of: the title's
/// lists run far less than this many frames behind.
const RETIRE_AFTER: u64 = 16;
/// A title upscaler context was made smaller than asked (its own FidelityFX
/// cannot run at the size asked): `dlss_mode=off` is refused then.
static CLAMPED: AtomicBool = AtomicBool::new(false);
/// One more than the most frames frame generation said this card and
/// driver generate for one rendered (0: not said yet).
static FG_GENERATE_MAX: AtomicU32 = AtomicU32::new(0);

/// The DLSS viewport of `dlss_mode`'s `turn`th setting (the first is
/// [`VIEWPORT_DLSS`], as before the switch).
fn dlss_viewport(turn: u32) -> u32 {
    VIEWPORT_DLSS + turn
}

fn calls() -> std::sync::MutexGuard<'static, Calls> {
    CALLS.lock().unwrap_or_else(|e| e.into_inner())
}

// Counters since the last frame-rate line: upscalings done by DLSS, failed,
// left to the title; presents with frame generation on and off, frames it
// reported shown; and in all.
static EVALUATED: AtomicU64 = AtomicU64::new(0);
static FAILED: AtomicU64 = AtomicU64::new(0);
static FORWARDED: AtomicU64 = AtomicU64::new(0);
static FG_ON: AtomicU64 = AtomicU64::new(0);
static FG_OFF: AtomicU64 = AtomicU64::new(0);
static FG_SHOWN: AtomicU64 = AtomicU64::new(0);
static EVALUATED_ALL: AtomicU64 = AtomicU64::new(0);
/// Of the upscalings done by DLSS, those the title gave no jitter for (both
/// offsets zero): since the last frame-rate line.
static NO_JITTER: AtomicU64 = AtomicU64::new(0);
/// Of the upscalings done by DLSS, those Streamline recorded with the card's
/// memory past its budget ([`evaluated`]): since the last frame-rate line,
/// and in all.
static OVER_BUDGET: AtomicU64 = AtomicU64::new(0);
static OVER_BUDGET_ALL: AtomicU64 = AtomicU64::new(0);
static FG_STATUS: AtomicU32 = AtomicU32::new(0);
/// Presents with frame generation on, and frames it showed, in all.
static FG_ON_ALL: AtomicU64 = AtomicU64::new(0);
static FG_SHOWN_ALL: AtomicU64 = AtomicU64::new(0);
/// Upscalings noted so far (their ids).
static NEXT_ID: AtomicU64 = AtomicU64::new(0);
/// [`check`] presents from its one thread, with nothing else submitting.
static CHECKING: AtomicBool = AtomicBool::new(false);

/// Loads Streamline from `asked.dir` and asks for what `asked` names; call
/// once, before the host device is made (`crate::host::host`) and before the
/// title's imports are bound. Fails soft: what is not there is logged and
/// left off.
pub fn init(asked: &Asked) -> Available {
    if !asked.any() {
        return Available::default();
    }
    match load_and_init(asked, true) {
        Ok(available) => available,
        Err(why) => {
            tracing::warn!(
                folder = %asked.dir.display(),
                "Streamline: {why}; DLSS and frame generation stay off, the title's own upscaling and our present run"
            );
            Available::default()
        }
    }
}

fn load_and_init(asked: &Asked, require_line: bool) -> Result<Available, String> {
    let path = std::path::absolute(asked.dir.join(INTERPOSER)).map_err(|e| e.to_string())?;
    if !path.is_file() {
        return Err(format!("no {INTERPOSER} in that folder (VICTORY_STREAMLINE_DIR)"));
    }
    verify_signature(&path)?;
    let sl = load(&path)?;
    let sl = SL.get_or_init(|| sl);
    let dir_wide: Vec<u16> = wide(&asked.dir);
    let paths = [dir_wide.as_ptr()];
    let log_wide = asked.log_dir.as_deref().map(wide);
    // Frame generation presents from the line's thread, in order with the
    // submissions: without the line it is not loaded at all.
    // Why frame generation is not ready for this launch although it was wanted
    // (asked, or made ready by default with DLSS): one line says so at the end.
    let mut framegen_why: Option<String> = None;
    if asked.framegen && require_line && !line_asked() {
        framegen_why = Some("it needs the line of submissions (VICTORY_THIN=1 or VICTORY_ASYNC_SUBMIT=1)".into());
    }
    if asked.framegen && framegen_why.is_none() {
        let missing = plan::framegen_files_missing(&asked.dir);
        if !missing.is_empty() {
            framegen_why = Some(format!(
                "the Streamline folder lacks {} (run Get-DLSS.cmd)",
                missing.join(", ")
            ));
        }
    }
    let framegen_asked = asked.framegen && framegen_why.is_none();
    let mut features = Vec::new();
    if asked.dlss {
        features.push(abi::FEATURE_DLSS);
    }
    if framegen_asked {
        features.extend([abi::FEATURE_DLSS_G, abi::FEATURE_REFLEX, abi::FEATURE_PCL]);
    }
    let preferences = abi::Preferences {
        base: abi::BaseStructure::new(abi::PREFERENCES, 1),
        show_console: false,
        log_level: if asked.log_dir.is_some() { abi::LOG_VERBOSE } else { abi::LOG_DEFAULT },
        paths_to_plugins: paths.as_ptr(),
        num_paths_to_plugins: 1,
        path_to_logs_and_data: log_wide.as_ref().map_or(std::ptr::null(), |w| w.as_ptr()),
        allocate_callback: std::ptr::null(),
        release_callback: std::ptr::null(),
        log_message_callback: Some(log_message),
        // No downloads (OTA): only what is in the folder runs.
        flags: abi::DISABLE_CL_STATE_TRACKING
            | abi::DISABLE_DEBUG_TEXT
            | abi::USE_MANUAL_HOOKING
            | abi::USE_DXGI_FACTORY_PROXY
            | abi::USE_FRAME_BASED_RESOURCE_TAGGING,
        features_to_load: features.as_ptr(),
        num_features_to_load: features.len() as u32,
        application_id: 0,
        engine: abi::ENGINE_CUSTOM,
        engine_version: ENGINE_VERSION.as_ptr(),
        project_id: PROJECT_ID.as_ptr(),
        render_api: abi::RENDER_API_D3D12,
    };
    // SAFETY: a filled preferences structure; the library copies what it keeps.
    let code = unsafe { (sl.init)(&preferences, abi::SDK_VERSION) };
    if code != 0 {
        return Err(format!("slInit failed: {} ({code})", abi::result_name(code)));
    }
    let adapter = default_adapter();
    let luid = adapter.as_ref().map(|a| a.1);
    let supported = |feature: u32| -> Result<(), String> {
        let Some(luid) = luid else { return Err("no adapter".into()) };
        let info = abi::AdapterInfo {
            base: abi::BaseStructure::new(abi::ADAPTER_INFO, 1),
            device_luid: std::ptr::from_ref(&luid).cast(),
            device_luid_size: size_of_val(&luid) as u32,
            vk_physical_device: std::ptr::null_mut(),
        };
        // SAFETY: an adapter description that lives through the call.
        let code = unsafe { (sl.is_feature_supported)(feature, &info) };
        if code == 0 { Ok(()) } else { Err(format!("{} ({code})", abi::result_name(code))) }
    };
    let dlss = asked.dlss && report("DLSS Super Resolution", abi::FEATURE_DLSS, supported(abi::FEATURE_DLSS), sl);
    let framegen = framegen_asked
        && report("DLSS Frame Generation", abi::FEATURE_DLSS_G, supported(abi::FEATURE_DLSS_G), sl)
        && report("Reflex", abi::FEATURE_REFLEX, supported(abi::FEATURE_REFLEX), sl);
    if framegen_asked && !framegen {
        framegen_why = Some("this GPU or driver does not offer DLSS Frame Generation or Reflex (see the line above)".into());
    }
    framegen_line(asked.framegen_ask, framegen_why.as_deref());
    tracing::info!(
        library = %path.display(),
        sdk = "2.14.16",
        adapter = adapter.as_ref().map_or("?", |a| a.0.as_str()),
        dlss,
        framegen,
        mode = asked.mode.name(),
        preset = plan::preset_name(asked.preset),
        "Streamline loaded (manual hooking, no downloads)"
    );
    let _ = PLAN.set(Plan { asked: asked.clone(), dlss, framegen });
    Ok(Available { dlss, framegen })
}

/// Logs whether a feature is supported, with its requirements; whether it is.
fn report(name: &str, feature: u32, supported: Result<(), String>, sl: &Sl) -> bool {
    let mut requirements: abi::FeatureRequirements = unsafe_zeroed_requirements();
    // SAFETY: a structure to fill.
    let asked = unsafe { (sl.get_feature_requirements)(feature, &mut requirements) };
    let needs = (asked == 0).then(|| {
        format!(
            "OS {} (needs {}), driver {} (needs {}){}{}",
            requirements.os_version_detected,
            requirements.os_version_required,
            requirements.driver_version_detected,
            requirements.driver_version_required,
            if requirements.flags & abi::REQUIRES_HARDWARE_SCHEDULING != 0 { ", hardware GPU scheduling" } else { "" },
            if requirements.flags & abi::REQUIRES_VSYNC_OFF != 0 { ", v-sync off" } else { "" },
        )
    });
    match supported {
        Ok(()) => {
            tracing::info!(requirements = needs.as_deref().unwrap_or("?"), "Streamline: {name} is supported on this GPU");
            true
        }
        Err(why) => {
            tracing::warn!(requirements = needs.as_deref().unwrap_or("?"), "Streamline: {name} is not supported here: {why}");
            false
        }
    }
}

/// The one line on frame generation at launch: on, off and why, or forced off.
/// (Later steps, the device hand-over and the swap chain, say so if they fail.)
fn framegen_line(ask: plan::FramegenAsk, why: Option<&str>) {
    use plan::FramegenAsk::*;
    match (ask, why) {
        (Default, None) => tracing::info!(
            "DLSS Frame Generation: ready, off by default (turn it on with the live switch framegen in the F8 menu, or launch with VICTORY_FRAMEGEN=1 / the launcher argument fg)"
        ),
        (Default, Some(why)) => tracing::warn!(
            "DLSS Frame Generation: not ready in this launch, so the F8 switch cannot turn it on: {why}"
        ),
        (Asked, Some(why)) => tracing::warn!("DLSS Frame Generation (VICTORY_FRAMEGEN=1) stays off: {why}"),
        (ForcedOff, _) => tracing::info!("DLSS Frame Generation: off (VICTORY_FRAMEGEN=0)"),
        _ => {}
    }
}

fn unsafe_zeroed_requirements() -> abi::FeatureRequirements {
    // SAFETY: plain data; pointers null, counts zero.
    let mut r: abi::FeatureRequirements = unsafe { std::mem::zeroed() };
    r.base = abi::BaseStructure::new(abi::FEATURE_REQUIREMENTS, 2);
    r
}

/// Whether the switches turn the line of submissions on (frame generation
/// presents from its thread, in order with the submissions).
fn line_asked() -> bool {
    let on = |name: &str| std::env::var_os(name).is_some_and(|v| v == "1");
    on("VICTORY_THIN") || on("VICTORY_ASYNC_SUBMIT")
}

unsafe extern "C" fn log_message(kind: u32, message: *const c_char) {
    if message.is_null() {
        return;
    }
    // SAFETY: a NUL-terminated message for the call.
    let text = unsafe { CStr::from_ptr(message) }.to_string_lossy();
    let text = text.trim_end();
    // (Every plugin in the folder that was not asked for says so.)
    let noise = text.contains("since it is was not requested by the host");
    match kind {
        abi::LOG_ERROR => tracing::error!(target: "streamline", "{text}"),
        abi::LOG_WARN if !noise => tracing::warn!(target: "streamline", "{text}"),
        _ => tracing::debug!(target: "streamline", "{text}"),
    }
}

fn wide(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    path.as_os_str().encode_wide().chain([0]).collect()
}

/// The adapter a device made with no adapter named is on (the first), its
/// name and LUID.
fn default_adapter() -> Option<(String, windows::Win32::Foundation::LUID)> {
    // SAFETY: plain DXGI queries.
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1().ok()?;
        let adapter = factory.EnumAdapters1(0).ok()?;
        let desc = adapter.GetDesc1().ok()?;
        let len = desc.Description.iter().position(|&c| c == 0).unwrap_or(desc.Description.len());
        Some((String::from_utf16_lossy(&desc.Description[..len]), desc.AdapterLuid))
    }
}

/// The Authenticode signature of `path` (NVIDIA signs its DLLs), checked
/// without going online.
fn verify_signature(path: &Path) -> Result<(), String> {
    use windows_sys::Win32::Security::WinTrust::*;
    let file = wide(path);
    let mut info = WINTRUST_FILE_INFO {
        cbStruct: size_of::<WINTRUST_FILE_INFO>() as u32,
        pcwszFilePath: file.as_ptr(),
        hFile: std::ptr::null_mut(),
        pgKnownSubject: std::ptr::null_mut(),
    };
    let mut data = WINTRUST_DATA {
        cbStruct: size_of::<WINTRUST_DATA>() as u32,
        dwUIChoice: WTD_UI_NONE,
        fdwRevocationChecks: WTD_REVOKE_NONE,
        dwUnionChoice: WTD_CHOICE_FILE,
        Anonymous: WINTRUST_DATA_0 { pFile: &mut info },
        dwStateAction: WTD_STATEACTION_VERIFY,
        dwProvFlags: WTD_CACHE_ONLY_URL_RETRIEVAL | WTD_REVOCATION_CHECK_NONE,
        ..Default::default()
    };
    let mut action = WINTRUST_ACTION_GENERIC_VERIFY_V2;
    // SAFETY: filled structures that live through both calls.
    let code = unsafe { WinVerifyTrust(std::ptr::null_mut(), &mut action, (&raw mut data).cast()) };
    data.dwStateAction = WTD_STATEACTION_CLOSE;
    // SAFETY: as above; closes the state the first call opened.
    unsafe { WinVerifyTrust(std::ptr::null_mut(), &mut action, (&raw mut data).cast()) };
    if code == 0 {
        Ok(())
    } else {
        Err(format!("{} is not validly signed ({:#x})", path.display(), code as u32))
    }
}

fn load(path: &Path) -> Result<Sl, String> {
    use windows_sys::Win32::System::LibraryLoader::{
        GetProcAddress, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
    };
    let file = wide(path);
    // Its own folder and System32 only, never the current folder.
    // SAFETY: a NUL-terminated full path.
    let module =
        unsafe { LoadLibraryExW(file.as_ptr(), std::ptr::null_mut(), LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32) };
    if module.is_null() {
        return Err(format!("{INTERPOSER} did not load ({})", std::io::Error::last_os_error()));
    }
    let library = Library(module);
    let find = |name: &CStr| {
        // SAFETY: a loaded module and a NUL-terminated name.
        unsafe { GetProcAddress(module, name.as_ptr().cast()) }
            .map(|f| f as *const c_void)
            .ok_or_else(|| format!("{INTERPOSER} has no {}", name.to_string_lossy()))
    };
    macro_rules! get {
        ($name:literal, $t:ty) => {
            // SAFETY: the export of that name has the header's signature.
            unsafe { std::mem::transmute::<*const c_void, $t>(find($name)?) }
        };
    }
    Ok(Sl {
        init: get!(c"slInit", abi::SlInit),
        is_feature_supported: get!(c"slIsFeatureSupported", abi::SlIsFeatureSupported),
        evaluate_feature: get!(c"slEvaluateFeature", abi::SlEvaluateFeature),
        free_resources: get!(c"slFreeResources", abi::SlFreeResources),
        set_tag_for_frame: get!(c"slSetTagForFrame", abi::SlSetTagForFrame),
        get_feature_requirements: get!(c"slGetFeatureRequirements", abi::SlGetFeatureRequirements),
        get_feature_version: get!(c"slGetFeatureVersion", abi::SlGetFeatureVersion),
        upgrade_interface: get!(c"slUpgradeInterface", abi::SlUpgradeInterface),
        set_constants: get!(c"slSetConstants", abi::SlSetConstants),
        get_native_interface: get!(c"slGetNativeInterface", abi::SlGetNativeInterface),
        get_feature_function: get!(c"slGetFeatureFunction", abi::SlGetFeatureFunction),
        get_new_frame_token: get!(c"slGetNewFrameToken", abi::SlGetNewFrameToken),
        set_d3d_device: get!(c"slSetD3DDevice", abi::SlSetD3DDevice),
        shutdown: get!(c"slShutdown", abi::SlShutdown),
        _library: library,
    })
}

/// Whether the title's FidelityFX calls are to be served (DLSS or frame
/// generation is on): `victory_hle` then puts its own in front of them.
pub fn serving() -> bool {
    PLAN.get().is_some_and(|p| p.dlss || p.framegen)
}

/// Whether DLSS is to take the title's upscale dispatches (`VICTORY_DLSS=1`
/// and Streamline loaded).
pub fn upscaling() -> bool {
    PLAN.get().is_some_and(|p| p.dlss)
}

/// The host device is made: Streamline is given it (`slSetD3DDevice`), the
/// feature functions are fetched, and, for frame generation, the direct
/// queue is made through Streamline's device proxy. The native queue to use
/// for everything, if it was made here.
pub(crate) fn device_made(device: &ID3D12Device) -> Option<ID3D12CommandQueue> {
    let plan = PLAN.get()?;
    let sl = SL.get()?;
    // Its plugins make objects of their own on the device from now on, never
    // through the sampler list: a static sampler new after this is not
    // stored in the pipeline library (`VICTORY_SAMPLER_SEED`).
    crate::pipeline::plugin_handed_device();
    // SAFETY: the native device.
    let code = unsafe { (sl.set_d3d_device)(device.as_raw()) };
    if code != 0 {
        tracing::warn!(
            "Streamline: slSetD3DDevice failed: {} ({code}); DLSS and frame generation stay off",
            abi::result_name(code)
        );
        return None;
    }
    let function = |feature: u32, name: &CStr| -> Option<*mut c_void> {
        let mut f = std::ptr::null_mut();
        // SAFETY: a NUL-terminated name and an out pointer.
        let code = unsafe { (sl.get_feature_function)(feature, name.as_ptr(), &mut f) };
        if code != 0 || f.is_null() {
            tracing::warn!(
                "Streamline: no {} ({}, {code})",
                name.to_string_lossy(),
                abi::result_name(code)
            );
            return None;
        }
        Some(f)
    };
    macro_rules! f {
        ($feature:expr, $name:literal, $t:ty) => {
            // SAFETY: the function of that name has the header's signature.
            function($feature, $name).map(|f| unsafe { std::mem::transmute::<*mut c_void, $t>(f) })
        };
    }
    let mut functions = Functions::default();
    if plan.dlss {
        functions.dlss_optimal = f!(abi::FEATURE_DLSS, c"slDLSSGetOptimalSettings", abi::SlDlssGetOptimalSettings);
        functions.dlss_set_options = f!(abi::FEATURE_DLSS, c"slDLSSSetOptions", abi::SlDlssSetOptions);
        let ready = functions.dlss_optimal.is_some() && functions.dlss_set_options.is_some();
        log_version(sl, abi::FEATURE_DLSS, "DLSS Super Resolution");
        DLSS_READY.store(ready, Release);
    }
    let mut queue = None;
    if plan.framegen {
        functions.dlssg_set_options = f!(abi::FEATURE_DLSS_G, c"slDLSSGSetOptions", abi::SlDlssgSetOptions);
        functions.dlssg_get_state = f!(abi::FEATURE_DLSS_G, c"slDLSSGGetState", abi::SlDlssgGetState);
        functions.reflex_set_options = f!(abi::FEATURE_REFLEX, c"slReflexSetOptions", abi::SlReflexSetOptions);
        functions.pcl_set_marker = f!(abi::FEATURE_PCL, c"slPCLSetMarker", abi::SlPclSetMarker);
        log_version(sl, abi::FEATURE_DLSS_G, "DLSS Frame Generation");
        log_version(sl, abi::FEATURE_REFLEX, "Reflex");
        let have = functions.dlssg_set_options.is_some()
            && functions.dlssg_get_state.is_some()
            && functions.reflex_set_options.is_some()
            && functions.pcl_set_marker.is_some();
        if have {
            if let Some(reflex) = functions.reflex_set_options {
                let options = abi::ReflexOptions {
                    base: abi::BaseStructure::new(abi::REFLEX_OPTIONS, 1),
                    mode: abi::REFLEX_LOW_LATENCY,
                    frame_limit_us: 0,
                    use_markers_to_optimize: false,
                    virtual_key: 0,
                    id_thread: 0,
                };
                // SAFETY: filled options.
                let code = unsafe { reflex(&options) };
                tracing::info!(code, result = abi::result_name(code), "Streamline: Reflex low latency on (needed by frame generation)");
            }
            queue = proxied_queue(sl, device);
        }
        FG_READY.store(have && queue.is_some(), Release);
        if !(have && queue.is_some()) {
            tracing::warn!("DLSS Frame Generation stays off: the device hand-over to Streamline did not complete");
        }
    }
    let _ = FUNCTIONS.set(functions);
    queue
}

fn log_version(sl: &Sl, feature: u32, name: &str) {
    let mut version = abi::FeatureVersion {
        base: abi::BaseStructure::new(abi::FEATURE_VERSION, 1),
        version_sl: abi::Version::default(),
        version_ngx: abi::Version::default(),
    };
    // SAFETY: a structure to fill.
    let code = unsafe { (sl.get_feature_version)(feature, &mut version) };
    if code == 0 {
        tracing::info!(streamline = %version.version_sl, ngx = %version.version_ngx, "Streamline: {name} loaded");
    } else {
        tracing::warn!("Streamline: {name} has no version: {} ({code})", abi::result_name(code));
    }
}

/// The direct queue, made through Streamline's proxy of `device` (frame
/// generation hooks queue creation); the native queue is returned for our
/// use and the proxy kept for the swap chain.
fn proxied_queue(sl: &Sl, device: &ID3D12Device) -> Option<ID3D12CommandQueue> {
    let mut raw = device.as_raw();
    // SAFETY: an owned reference of ours; on success `raw` is a new proxy
    // that holds its own reference to the device.
    let code = unsafe { (sl.upgrade_interface)(&mut raw) };
    if code != 0 || raw.is_null() || raw == device.as_raw() {
        tracing::warn!("Streamline: the device was not upgraded: {} ({code})", abi::result_name(code));
        return None;
    }
    // SAFETY: the proxy's one reference, now ours.
    let proxy_device = unsafe { ID3D12Device::from_raw(raw) };
    let desc = D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_DIRECT, ..Default::default() };
    // SAFETY: plain queue creation through the proxy.
    let proxy_queue: ID3D12CommandQueue = match unsafe { proxy_device.CreateCommandQueue(&desc) } {
        Ok(q) => q,
        Err(e) => {
            tracing::warn!(error = %e, "Streamline: no queue from the device proxy");
            return None;
        }
    };
    let mut native = std::ptr::null_mut();
    // SAFETY: a proxy queue; the native one comes back with a reference.
    let code = unsafe { (sl.get_native_interface)(proxy_queue.as_raw(), &mut native) };
    if code != 0 || native.is_null() {
        tracing::warn!("Streamline: no native queue behind the proxy: {} ({code})", abi::result_name(code));
        return None;
    }
    // SAFETY: the reference slGetNativeInterface added.
    let native = unsafe { ID3D12CommandQueue::from_raw(native) };
    tracing::info!("Streamline: the direct queue was made through the device proxy (frame generation)");
    let _ = PROXIES.set(Proxies { _device: proxy_device, queue: proxy_queue });
    Some(native)
}

/// For frame generation: Streamline's proxy of `factory` and the queue
/// proxy to make the swap chain with; `None` to make it as before.
pub(crate) fn swap_chain_factory(factory: &IDXGIFactory2) -> Option<(IDXGIFactory2, ID3D12CommandQueue)> {
    if !FG_READY.load(Acquire) {
        return None;
    }
    let sl = SL.get()?;
    let queue = PROXIES.get()?.queue.clone();
    let mut raw = factory.as_raw();
    // SAFETY: as for the device: a new proxy with its own reference.
    let code = unsafe { (sl.upgrade_interface)(&mut raw) };
    if code != 0 || raw.is_null() || raw == factory.as_raw() {
        tracing::warn!("Streamline: the DXGI factory was not upgraded: {} ({code})", abi::result_name(code));
        FG_READY.store(false, Release);
        return None;
    }
    // SAFETY: the proxy's reference, now ours.
    let proxy = unsafe { IDXGIFactory2::from_raw(raw) };
    Some((proxy, queue))
}

/// The swap chain was made through the proxy (or not, after all: then
/// frame generation stays off).
pub(crate) fn swap_chain_made(proxied: bool, error: Option<&windows::core::Error>) {
    SWAP_CHAIN_PROXIED.store(proxied, Release);
    HUDLESS_WANTED.store(proxied && FG_READY.load(Acquire) && PLAN.get().is_some_and(|p| p.asked.hudless), Release);
    if proxied {
        tracing::info!("Streamline: our swap chain is Streamline's proxy; DLSS Frame Generation can run on its presents");
    } else {
        FG_READY.store(false, Release);
        tracing::warn!(
            error = error.map(|e| e.to_string()).unwrap_or_default(),
            "Streamline: the swap chain could not be made through the proxy; made as before, frame generation off"
        );
    }
}

/// `VICTORY_STREAMLINE_PRESENT=1`, DLSS without frame generation: Streamline's
/// proxy of `swap_chain`, whose Present, ResizeBuffers and GetBuffer run
/// Streamline's hooks first (its common plugin frees what it retired and
/// keeps its video memory budget at each present; without it, it logs
/// "presentCommon() was not observed" after 60 upscalings and frees nothing
/// it retired). `swap_chain` itself if the switch is off, frame generation
/// owns the swap chain, or the upgrade fails.
pub(crate) fn present_hooked(swap_chain: IDXGISwapChain3) -> IDXGISwapChain3 {
    let (Some(plan), Some(sl)) = (PLAN.get(), SL.get()) else { return swap_chain };
    if !plan.asked.present_hook || !plan.dlss || !DLSS_READY.load(Acquire) || SWAP_CHAIN_PROXIED.load(Acquire) {
        return swap_chain;
    }
    let mut raw = swap_chain.as_raw();
    // SAFETY: an owned reference of ours; on success `raw` is a new proxy
    // that holds its own reference to the swap chain.
    let code = unsafe { (sl.upgrade_interface)(&mut raw) };
    if code != 0 || raw.is_null() || raw == swap_chain.as_raw() {
        tracing::warn!(
            "Streamline: the swap chain was not upgraded: {} ({code}); presents stay unseen by Streamline",
            abi::result_name(code)
        );
        return swap_chain;
    }
    tracing::info!("Streamline: our swap chain is Streamline's proxy of it (VICTORY_STREAMLINE_PRESENT=1): it sees every present");
    PRESENT_HOOKED.store(true, Release);
    // SAFETY: the proxy's one reference, now ours; it implements the swap
    // chain interfaces up to IDXGISwapChain4 and holds the swap chain.
    unsafe { IDXGISwapChain3::from_raw(raw) }
}

fn frame_token(sl: &Sl, index: u32) -> Option<*mut abi::FrameToken> {
    let mut token = std::ptr::null_mut();
    // SAFETY: an out pointer and an index.
    let code = unsafe { (sl.get_new_frame_token)(&mut token, &index) };
    (code == 0 && !token.is_null()).then_some(token)
}

/// The upscaling `up` asked for on the title's thread: DLSS records it at
/// this place of the title's list instead (or, with frame generation alone,
/// its inputs are noted there for the present); the title's own runs
/// otherwise.
pub fn upscale(up: &Upscale) -> Taken {
    // The run's resolution for `get_stats` (`crate::picture`).
    crate::picture::upscaled(up.camera.render, up.camera.output);
    let Some(plan) = PLAN.get() else {
        return Taken::No("Streamline is not loaded");
    };
    let seen = UPSCALES.fetch_add(1, Relaxed) + 1;
    let ready = plan.dlss && DLSS_READY.load(Acquire);
    // (`dlss_mode` is taken up once an upscaling, never inside one.)
    let dlss = ready && dlss_live() != plan::LiveMode::Off;
    let framegen = plan.framegen && FG_READY.load(Acquire);
    if ready && !dlss {
        // Switched off: what DLSS held is let go of while it is off.
        let mut calls = calls();
        take_up_switch(&mut calls, seen);
    }
    if !dlss && !framegen {
        if ready {
            return Taken::No("DLSS is switched off (dlss_mode=off)");
        }
        return Taken::No("Streamline has no device yet, or its features did not start");
    }
    if [COLOUR, DEPTH, MOTION, OUTPUT].iter().any(|&i| up.resources[i].0.is_null()) {
        return Taken::No("a required texture (colour, depth, motion vectors, output) is missing");
    }
    if up.camera.render.contains(&0) || up.camera.output.contains(&0) {
        return Taken::No("an empty render or output size");
    }
    if dlss && let Err(why) = validate(up) {
        return Taken::No(why);
    }
    let id = NEXT_ID.fetch_add(1, Relaxed) + 1;
    // (Nothing is copied while the live switch holds frame generation off.)
    let snapshot = framegen && dlss && fg_snapshots_enabled() && framegen_live();
    let up = *up;
    let asked = crate::list::external(
        up.list,
        Box::new(move |host| {
            if framegen && !snapshot {
                note(host, &up, id, false);
            }
            let evaluated = dlss && evaluate(host, &up, id);
            if snapshot && evaluated {
                note(host, &up, id, true);
            }
            evaluated
        }),
    );
    if !asked {
        return Taken::No("the title's list records nowhere (no host list)");
    }
    if dlss { Taken::Dlss } else { Taken::Noted }
}

/// The title's own upscaling ran for this reason.
pub fn forwarded() {
    FORWARDED.fetch_add(1, Relaxed);
}

/// What an upscaling's textures must be for DLSS, checked on the title's
/// thread (the title's own runs if not): host textures, in states they can
/// be in.
fn validate(up: &Upscale) -> Result<(), &'static str> {
    for (i, &(resource, state)) in up.resources.iter().enumerate() {
        if resource.is_null() || i == 5 {
            continue;
        }
        if !crate::resource::is_resource(resource) {
            return Err("a texture of the upscaling is no resource of ours");
        }
        let Some(copy) = crate::resource::host_copy(resource) else {
            return Err("a texture of the upscaling has no host copy (a buffer?)");
        };
        let wanted = if i == OUTPUT { plan::output_state(state) } else { plan::input_state(state) };
        if crate::host::legal_state(&copy.texture, wanted) != wanted {
            return Err(if i == OUTPUT {
                "the output cannot be written by a shader (no unordered access)"
            } else {
                "an input cannot be read by a shader"
            });
        }
    }
    Ok(())
}

/// Frame generation: what the present after this list's submission tags,
/// noted on the host list ([`submitted`] then makes it the latest).
fn note(host: &crate::host::HostList, up: &Upscale, id: u64, snapshot: bool) {
    let (Some(depth), Some(motion)) =
        (crate::resource::host_copy(up.resources[DEPTH].0), crate::resource::host_copy(up.resources[MOTION].0))
    else {
        return;
    };
    let (depth, motion) = if snapshot {
        let Some(copy) = snapshot_fg_inputs(host, up, [&depth.texture, &motion.texture]) else {
            return;
        };
        (Source::Snapshot(copy.clone(), 0), Source::Snapshot(copy, 1))
    } else {
        (Source::Host(depth), Source::Host(motion))
    };
    let mut pending = pending();
    if !snapshot {
        pending.retain(|n| id.saturating_sub(n.id) < 16);
    }
    pending.push(Noted { id, depth, motion, camera: up.camera });
    drop(pending);
    host.mark_upscale(id);
}

/// `VICTORY_FRAMEGEN_SNAPSHOT=1` (off by default): frame generation reads
/// copies of the depth and motion vectors taken where DLSS read them, so that
/// no later list of the title's overwrites them first. (After
/// trustno1-coder/VIctory-NVIDIA eff3eb29.)
fn fg_snapshots_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var("VICTORY_FRAMEGEN_SNAPSHOT").is_ok_and(|v| v.trim() == "1"))
}

/// Depth and motion as DLSS saw them, before another title pass can reuse the textures.
pub(crate) struct FgSnapshot {
    descriptions: [D3D12_RESOURCE_DESC; 2],
    textures: [ID3D12Resource; 2],
    retire_after: AtomicU64,
}

// SAFETY: D3D12 resources are free-threaded.
unsafe impl Send for FgSnapshot {}
unsafe impl Sync for FgSnapshot {}

static FG_SNAPSHOT_FENCE: OnceLock<ID3D12Fence> = OnceLock::new();
static FG_SNAPSHOT_NEXT_PRESENT: AtomicU64 = AtomicU64::new(0);
static FG_SNAPSHOT_SIGNALLED: AtomicU64 = AtomicU64::new(0);

fn snapshot_presented(snapshot: Option<&FgSnapshot>) {
    // The presenter serializes these calls. One successful signal covers
    // every earlier read on the same queue, including after a failed signal.
    if let Some(snapshot) = snapshot {
        let value = FG_SNAPSHOT_NEXT_PRESENT.fetch_add(1, Relaxed) + 1;
        snapshot.retire_after.store(value, Release);
    }
    let value = FG_SNAPSHOT_NEXT_PRESENT.load(Relaxed);
    if value == FG_SNAPSHOT_SIGNALLED.load(Relaxed) {
        return;
    }
    let Some(host) = crate::host::host() else { return };
    let fence = FG_SNAPSHOT_FENCE.get().or_else(|| {
        // SAFETY: the host device is live.
        let fence = unsafe { host.device.CreateFence(0, D3D12_FENCE_FLAG_NONE) }.ok()?;
        let _ = FG_SNAPSHOT_FENCE.set(fence);
        FG_SNAPSHOT_FENCE.get()
    });
    // DLSS-G blocks this queue until it finishes reading the tagged inputs.
    // SAFETY: the queue and fence are live and this is after Present.
    if fence.is_some_and(|fence| unsafe { host.queue().Signal(fence, value) }.is_ok()) {
        FG_SNAPSHOT_SIGNALLED.store(value, Relaxed);
    } else {
        once!(warn, "DLSS Frame Generation: could not signal the input snapshot fence");
    }
}

fn snapshot_fg_inputs(
    list: &crate::host::HostList,
    up: &Upscale,
    sources: [&ID3D12Resource; 2],
) -> Option<Arc<FgSnapshot>> {
    let device = &crate::host::host()?.device;
    let snapshot = fg_snapshot(device, sources)?;
    for (index, input) in [DEPTH, MOTION].into_iter().enumerate() {
        let (resource, state) = up.resources[input];
        crate::list::ensure_state(list, resource, D3D12_RESOURCE_STATE_COPY_SOURCE.0 as u32);
        // SAFETY: the source is in COPY_SOURCE and the matching snapshot is in COPY_DEST.
        unsafe { list.list.CopyResource(&snapshot.textures[index], sources[index]) };
        crate::list::ensure_state(list, resource, plan::input_state(state));
    }
    // The preceding list commands may still write the snapshots after their IDs
    // leave the pending queue. Hold them until this recording is reset.
    list.hold(Box::new(snapshot.clone()));
    Some(snapshot)
}

fn fg_snapshot(device: &ID3D12Device, sources: [&ID3D12Resource; 2]) -> Option<Arc<FgSnapshot>> {
    static POOL: Mutex<Vec<Arc<FgSnapshot>>> = Mutex::new(Vec::new());
    const MAX_SNAPSHOTS: usize = 8;
    // SAFETY: both resources are live.
    let descriptions = sources.map(|source| unsafe { source.GetDesc() });
    if descriptions.iter().any(|d| {
        d.Dimension != D3D12_RESOURCE_DIMENSION_TEXTURE2D
            || d.DepthOrArraySize != 1
            || d.MipLevels != 1
            || d.SampleDesc.Count != 1
    }) {
        once!(warn, ?descriptions, "DLSS Frame Generation: cannot snapshot these depth and motion textures");
        return None;
    }
    let mut pool = lock(&POOL);
    if let Some(free) = pool.iter().find(|s| Arc::strong_count(s) == 1 && s.descriptions == descriptions) {
        return Some(free.clone());
    }
    // The queue orders writes to reused textures behind frame generation.
    // Releasing a texture when its description changes also needs GPU completion.
    let finished = FG_SNAPSHOT_FENCE.get().map_or(0, |fence| {
        // SAFETY: the fence is live.
        unsafe { fence.GetCompletedValue() }
    });
    pool.retain(|s| Arc::strong_count(s) > 1 || s.descriptions == descriptions || s.retire_after.load(Acquire) > finished);
    if pool.len() >= MAX_SNAPSHOTS {
        once!(warn, "DLSS Frame Generation: all input snapshots are in flight");
        return None;
    }
    let make = |d: D3D12_RESOURCE_DESC| {
        texture(
            device,
            [d.Width as u32, d.Height],
            d.Format,
            d.Flags & D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL,
            COPY_DEST,
        )
    };
    let (depth, motion) = match (make(descriptions[0]), make(descriptions[1])) {
        (Ok(depth), Ok(motion)) => (depth, motion),
        (Err(error), _) | (_, Err(error)) => {
            once!(warn, %error, "DLSS Frame Generation: could not allocate an input snapshot");
            return None;
        }
    };
    let snapshot = Arc::new(FgSnapshot { descriptions, textures: [depth, motion], retire_after: AtomicU64::new(0) });
    pool.push(snapshot.clone());
    once!(info, "DLSS Frame Generation: using snapshots of depth and motion from the upscaling pass");
    Some(snapshot)
}

/// The inputs of an upscaling for frame generation.
struct Noted {
    id: u64,
    depth: Source,
    motion: Source,
    camera: plan::Camera,
}

/// A texture frame generation reads at the present, and the state it is in
/// then: a title texture's host copy (in the state the lists submitted so
/// far left it in), a copy of it taken at the upscaling ([`FgSnapshot`]), or
/// one of the check's ([`check`]) in a fixed state.
#[derive(Clone)]
enum Source {
    Host(Arc<crate::resource::HostTexture>),
    Snapshot(Arc<FgSnapshot>, usize),
    Fixed(ID3D12Resource, u32),
}

impl Source {
    fn tagged(&self) -> abi::Resource {
        match self {
            Source::Host(t) => abi::Resource::texture(t.texture.as_raw(), t.state.load(Relaxed)),
            Source::Snapshot(s, index) => abi::Resource::texture(s.textures[*index].as_raw(), COPY_DEST),
            Source::Fixed(t, state) => abi::Resource::texture(t.as_raw(), *state),
        }
    }
}

// SAFETY: D3D12 resources are free-threaded.
unsafe impl Send for Source {}

static PENDING: Mutex<Vec<Noted>> = Mutex::new(Vec::new());
/// The latest upscaling submitted, and the one the last present tagged.
static SUBMITTED: Mutex<Option<Noted>> = Mutex::new(None);
static PRESENTED_ID: AtomicU64 = AtomicU64::new(0);

fn pending() -> std::sync::MutexGuard<'static, Vec<Noted>> {
    PENDING.lock().unwrap_or_else(|e| e.into_inner())
}

fn take_pending(id: u64) -> Option<Noted> {
    let mut pending = pending();
    let at = pending.iter().position(|n| n.id == id)?;
    Some(pending.swap_remove(at))
}

/// The list discarded this upscaling before it could be submitted.
pub(crate) fn discard_pending(id: u64) {
    if id != 0 {
        drop(take_pending(id));
    }
}

/// A host list that recorded upscaling `id` is submitted (in submission
/// order, before the present that follows it).
pub(crate) fn submitted(id: u64) {
    if let Some(noted) = take_pending(id) {
        let mut latest = SUBMITTED.lock().unwrap_or_else(|e| e.into_inner());
        if latest.as_ref().is_none_or(|l| l.id < noted.id) {
            *latest = Some(noted);
        }
    }
}

/// DLSS in place of the title's upscaling, recorded into `host` (where the
/// title's list is now). Whether it recorded anything.
fn evaluate(host: &crate::host::HostList, up: &Upscale, id: u64) -> bool {
    let Some(plan) = PLAN.get() else { return false };
    let camera = up.camera;
    let fail = |why: &str| {
        FAILED.fetch_add(1, Relaxed);
        tracing::warn!(id, "DLSS: the upscaling was not recorded: {why} (the output keeps what it had)");
        false
    };
    // The inputs as a compute shader's would be (aliased views, uploads of
    // title-written textures, depth twins), then in the states DLSS is told.
    let used = |i: usize| {
        !up.resources[i].0.is_null()
            && (i != REACTIVE || plan.asked.reactive)
            && (i != EXPOSURE || camera.flags & plan::FFX_AUTO_EXPOSURE == 0)
    };
    let mut textures: Textures = Default::default();
    for i in [COLOUR, DEPTH, MOTION, EXPOSURE, REACTIVE, OUTPUT] {
        if !used(i) {
            continue;
        }
        let (resource, state) = up.resources[i];
        if i != OUTPUT && crate::external::prepare_input(host, resource).is_none() {
            return fail("an input could not be prepared");
        }
        let wanted = if i == OUTPUT { plan::output_state(state) } else { plan::input_state(state) };
        let Some((texture, legal)) = crate::external::host_texture(host, resource, wanted) else {
            return fail("a texture has no host copy");
        };
        if legal != wanted {
            return fail("a texture cannot be in the state DLSS needs");
        }
        textures[i] = Some((texture, legal));
    }
    let timed = gpu_stamp(host, id, 0);
    let recorded = match record(host.list.as_raw(), &textures, &camera, up.pre_exposure, id) {
        Ok(recorded) => recorded,
        Err(why) => return fail(&why),
    };
    if timed {
        gpu_stamp(host, id, 1);
    }
    crate::external::output_written(up.resources[OUTPUT].0);
    EVALUATED.fetch_add(1, Relaxed);
    let all = EVALUATED_ALL.fetch_add(1, Relaxed) + 1;
    if recorded.over_budget {
        OVER_BUDGET.fetch_add(1, Relaxed);
        if OVER_BUDGET_ALL.fetch_add(1, Relaxed) == 0 {
            tracing::warn!(
                id,
                "DLSS: Streamline recorded an upscaling with the card's memory past its budget (warning: out of VRAM, 39): DLSS goes on, and the frame-rate lines count them. Frame generation with fewer frames, or a smaller DLSS mode, leaves the card room"
            );
        }
    }
    let still = recorded.jitter == [0.0, 0.0];
    if still {
        NO_JITTER.fetch_add(1, Relaxed);
    }
    // The jitter the title gave each of the first dispatches (the first read
    // zero), so the frames that follow can be told from a title that never jitters.
    if all <= 16 {
        tracing::info!(
            dispatch = all,
            jitter = ?recorded.jitter,
            mvec_scale = ?recorded.mvec_scale,
            "DLSS: jitter of an early dispatch"
        );
    }
    if all == 1 || recorded.changed {
        tracing::info!(
            render = ?camera.render,
            output = ?camera.output,
            mode = plan::sl_mode_name(recorded.mode),
            asked = plan.asked.mode.name(),
            preset = plan::preset_name(plan::resolve(plan.asked.preset, recorded.mode)),
            optimal = ?recorded.optimal,
            hdr = camera.flags & plan::FFX_HIGH_DYNAMIC_RANGE != 0,
            depth_inverted = camera.depth_inverted(),
            auto_exposure = textures[EXPOSURE].is_none(),
            reactive = textures[REACTIVE].is_some(),
            display_motion_vectors = camera.display_motion_vectors(),
            jitter = ?recorded.jitter,
            mvec_scale = ?recorded.mvec_scale,
            near = camera.near,
            far = camera.far,
            fov = camera.fov_y,
            formats = ?formats(&textures),
            evaluations = all,
            "DLSS: upscaling recorded in place of the title's FidelityFX"
        );
    }
    true
}

/// DLSS's time on the card: a timestamp before and after each upscaling,
/// in the title's list, resolved into a mapped buffer; read [`STAMP_LAG`]
/// upscalings later, when that list has long run. A ring of [`STAMP_SLOTS`].
struct Stamps {
    heap: ID3D12QueryHeap,
    buffer: ID3D12Resource,
    mapped: usize,
    ticks_per_ms: f64,
}

// SAFETY: D3D12 objects are free-threaded; the mapping is only read.
unsafe impl Send for Stamps {}
// SAFETY: as above.
unsafe impl Sync for Stamps {}

const STAMP_SLOTS: u64 = 64;
const STAMP_LAG: u64 = 32;
static STAMPS: OnceLock<Option<Stamps>> = OnceLock::new();
/// Microseconds of DLSS on the card, and upscalings timed, since the last
/// frame-rate line.
static GPU_US: AtomicU64 = AtomicU64::new(0);
static GPU_TIMED: AtomicU64 = AtomicU64::new(0);

fn stamps() -> Option<&'static Stamps> {
    STAMPS
        .get_or_init(|| {
            let host = crate::host::host()?;
            let frequency = host.timestamp_frequency();
            let (buffer, mapped) = host.shared_buffer(STAMP_SLOTS * 16)?;
            let mut heap: Option<ID3D12QueryHeap> = None;
            // SAFETY: a fresh mapping of that size; plain heap creation.
            let made = unsafe {
                std::ptr::write_bytes(mapped, 0, (STAMP_SLOTS * 16) as usize);
                host.device.CreateQueryHeap(
                    &D3D12_QUERY_HEAP_DESC { Type: D3D12_QUERY_HEAP_TYPE_TIMESTAMP, Count: (STAMP_SLOTS * 2) as u32, NodeMask: 0 },
                    &mut heap,
                )
            };
            match (made, heap) {
                (Ok(()), Some(heap)) if frequency > 0 => {
                    Some(Stamps { heap, buffer, mapped: mapped as usize, ticks_per_ms: frequency as f64 / 1000.0 })
                }
                (made, _) => {
                    tracing::warn!(error = ?made.err(), frequency, "DLSS: no timestamps for its time on the card");
                    None
                }
            }
        })
        .as_ref()
}

/// Records timestamp `end` (0 before, 1 after) of upscaling `id` into
/// `host`'s list and, after it, reads the one of [`STAMP_LAG`] upscalings
/// ago. Whether it was recorded.
fn gpu_stamp(host: &crate::host::HostList, id: u64, end: u32) -> bool {
    let Some(s) = stamps() else { return false };
    let slot = id % STAMP_SLOTS;
    let at = (slot * 2) as u32 + end;
    // SAFETY: an open list of the host queue; a query of our heap, resolved
    // into our buffer at its own place (8-byte aligned).
    unsafe {
        host.list.EndQuery(&s.heap, D3D12_QUERY_TYPE_TIMESTAMP, at);
        if end == 1 {
            host.list.ResolveQueryData(&s.heap, D3D12_QUERY_TYPE_TIMESTAMP, at - 1, 2, &s.buffer, slot * 16);
        }
    }
    if end == 1 && id > STAMP_LAG {
        let old = (id - STAMP_LAG) % STAMP_SLOTS;
        // SAFETY: two tick counts of the mapping, written by the card a long while ago.
        let (from, to) = unsafe {
            let p = (s.mapped as *const u64).add((old * 2) as usize);
            (std::ptr::read_volatile(p), std::ptr::read_volatile(p.add(1)))
        };
        let ms = to.saturating_sub(from) as f64 / s.ticks_per_ms;
        if from != 0 && to > from && ms < 200.0 {
            GPU_US.fetch_add((ms * 1000.0) as u64, Relaxed);
            GPU_TIMED.fetch_add(1, Relaxed);
        }
    }
    true
}

/// Colour, depth, motion vectors, exposure, reactive mask, (transparency),
/// output: the host textures DLSS is given and the states they are in.
type Textures = [Option<(ID3D12Resource, u32)>; 7];

fn formats(textures: &Textures) -> Vec<i32> {
    textures
        .iter()
        .flatten()
        .map(|(t, _)| {
            // SAFETY: a live texture.
            unsafe { t.GetDesc() }.Format.0
        })
        .collect()
}

/// What [`record`] recorded.
struct Recorded {
    mode: u32,
    optimal: Option<[u32; 2]>,
    /// Another mode or size than the last time.
    changed: bool,
    jitter: [f32; 2],
    mvec_scale: [f32; 2],
    /// Recorded with the card's memory past its budget ([`evaluated`]).
    over_budget: bool,
}

/// Streamline's "warning: out of VRAM" (`sl::Result::eWarnOutOfVRAM`).
const OUT_OF_VRAM: i32 = 39;

/// Whether an evaluation that `slEvaluateFeature` returned `code` for is in
/// the list: `Some(false)` for ok, `Some(true)` for [`OUT_OF_VRAM`], `None`
/// for an error. 39 is a warning: Streamline asks for the card's memory
/// budget only once the evaluation went through, and turns only an ok into
/// it (`slEvaluateFeatureInternal`, in sl.common's `commonInterface.cpp`).
/// Taken as a failure, the evaluation ran all the same, but the title's state
/// was not set again after it ([`crate::list::external`] replays it only for
/// work that recorded): the rest of the title's list ran on the pipeline,
/// root signature and heaps Streamline's passes left, which manual hooking
/// leaves to us to restore. Nor was the output told as written. #788: an
/// RTX 5060 8 GB, 281 upscalings by DLSS, then 6,985 in a row with 39.
fn evaluated(code: i32) -> Option<bool> {
    match code {
        0 => Some(false),
        OUT_OF_VRAM => Some(true),
        _ => None,
    }
}

/// The DLSS evaluation of `textures` recorded into the open command list
/// `list`: the mode whose render size holds the title's, the options, the
/// frame's constants (frame `id` of the upscaling's viewport), the textures
/// as local tags. The textures are left in the states given.
fn record(list: *mut c_void, textures: &Textures, camera: &plan::Camera, pre_exposure: f32, id: u64) -> Result<Recorded, String> {
    let (Some(plan), Some(sl), Some(functions)) = (PLAN.get(), SL.get(), FUNCTIONS.get()) else {
        return Err("Streamline is not ready".into());
    };
    let (Some(optimal_of), Some(set_options)) = (functions.dlss_optimal, functions.dlss_set_options) else {
        return Err("no DLSS functions".into());
    };
    // (Timed with frame generation: its present shares this lock and
    // Streamline with the upscaling.)
    let began = plan.framegen.then(std::time::Instant::now);
    let mut calls = calls();
    if let Some(began) = began {
        spent(T_UPSCALE_LOCK, began);
    }
    let switched = take_up_switch(&mut calls, UPSCALES.load(Relaxed));
    let output = camera.output;
    let answered = |calls: &mut Calls, mode: u32| -> Option<[[u32; 2]; 3]> {
        if let Some(&(_, _, sizes)) = calls.optimal.iter().find(|(o, m, _)| *o == output && *m == mode) {
            return sizes;
        }
        let options = abi::DlssOptions::new(mode, output, plan::resolve(plan.asked.preset, mode));
        let mut settings = abi::DlssOptimalSettings::default();
        // SAFETY: filled options and a structure to fill.
        let code = unsafe { optimal_of(&options, &mut settings) };
        tracing::info!(
            mode = plan::sl_mode_name(mode),
            ?output,
            code,
            result = abi::result_name(code),
            width = settings.optimal_render_width,
            height = settings.optimal_render_height,
            min = ?[settings.render_width_min, settings.render_height_min],
            max = ?[settings.render_width_max, settings.render_height_max],
            "DLSS: slDLSSGetOptimalSettings"
        );
        let sizes = (code == 0 && settings.optimal_render_width > 0).then_some([
            [settings.optimal_render_width, settings.optimal_render_height],
            [settings.render_width_min, settings.render_height_min],
            [settings.render_width_max, settings.render_height_max],
        ]);
        calls.optimal.push((output, mode, sizes));
        sizes
    };
    // A driver-side DLSS override (NVIDIA App) answers every mode with its own optimal
    // size (960x540 for 1080p on an RTX 3060 here), so a 1280x720 scene fit none and every
    // upscaling was dropped (a black picture). DLSS takes any render between the mode's
    // minimum and maximum: where the optimal size is smaller than the scene but the range
    // holds it, the mode is offered at its maximum. `VICTORY_DLSS_RANGE=0`: as before.
    // Decided here, not cached: the same output and mode see other render sizes.
    let range = std::env::var_os("VICTORY_DLSS_RANGE").is_none_or(|v| v != "0");
    let render = camera.render;
    let optimal = |calls: &mut Calls, mode: u32| -> Option<[u32; 2]> {
        let [opt, min, max] = answered(calls, mode)?;
        let smaller = opt[0] < render[0] || opt[1] < render[1];
        let held = min[0] <= render[0] && min[1] <= render[1] && max[0] >= render[0] && max[1] >= render[1];
        if range && smaller && held {
            once!(
                info,
                ?render,
                optimal = ?opt,
                ?max,
                "DLSS: the scene is larger than the optimal size (a driver override?); offered at the mode's maximum"
            );
            return Some(max);
        }
        Some(opt)
    };
    let sizes: Vec<(u32, Option<[u32; 2]>)> = plan::MODES.iter().map(|&m| (m, optimal(&mut calls, m))).collect();
    let optimal_of_mode = |m: u32| sizes.iter().find(|s| s.0 == m).and_then(|s| s.1);
    let auto = || {
        plan::pick_mode(camera.render, output, optimal_of_mode)
            .ok_or_else(|| format!("no DLSS mode takes a {:?} render for a {output:?} output", camera.render))
    };
    // `dlss_mode` set to a mode: that one, where its render range holds the
    // title's scene (the scene's size is the title's); otherwise as launched.
    let mode = match dlss_live() {
        plan::LiveMode::Mode(m) => {
            let wanted = m.sl_mode();
            if answered(&mut calls, wanted).is_some_and(|s| plan::range_holds(render, s)) {
                wanted
            } else {
                let fallback = auto()?;
                if switched {
                    tracing::warn!(
                        asked = m.live_name(),
                        ?render,
                        ?output,
                        given = plan::sl_mode_name(fallback),
                        "DLSS: dlss_mode does not take the title's scene at this size; the mode it fits is used"
                    );
                }
                fallback
            }
        }
        _ => auto()?,
    };
    let mut options = abi::DlssOptions::new(mode, output, plan::resolve(plan.asked.preset, mode));
    options.pre_exposure = if pre_exposure > 0.0 { pre_exposure } else { 1.0 };
    options.color_buffers_hdr = abi::boolean(camera.flags & plan::FFX_HIGH_DYNAMIC_RANGE != 0);
    options.use_auto_exposure = abi::boolean(textures[EXPOSURE].is_none());
    let viewport = abi::ViewportHandle::new(dlss_viewport(calls.turn));
    // SAFETY: filled options for our viewport.
    let code = unsafe { set_options(&viewport, &options) };
    if code != 0 {
        return Err(format!("slDLSSSetOptions: {} ({code})", abi::result_name(code)));
    }
    let changed = calls.last != Some((mode, camera.render, output));
    calls.last = Some((mode, camera.render, output));
    let token = frame_token(sl, id as u32).ok_or("no frame token")?;
    let mut constants = camera.constants(plan.asked.jitter, plan.asked.mvec);
    if switched {
        // A new feature after a dlss_mode change: no history to blend.
        constants.reset = abi::TRUE;
    }
    // SAFETY: constants for this frame and viewport.
    let code = unsafe { (sl.set_constants)(&constants, token, &viewport) };
    if code != 0 {
        return Err(format!("slSetConstants: {} ({code})", abi::result_name(code)));
    }
    let kinds = [
        (COLOUR, abi::BUFFER_SCALING_INPUT_COLOR, camera.render),
        (DEPTH, abi::BUFFER_DEPTH, camera.render),
        (MOTION, abi::BUFFER_MOTION_VECTORS, camera.motion_size()),
        (EXPOSURE, abi::BUFFER_EXPOSURE, [1, 1]),
        (REACTIVE, abi::BUFFER_BIAS_CURRENT_COLOR_HINT, camera.render),
        (OUTPUT, abi::BUFFER_SCALING_OUTPUT_COLOR, output),
    ];
    let mut resources: Vec<(abi::Resource, u32, [u32; 2])> = kinds
        .iter()
        .filter_map(|&(i, kind, size)| {
            textures[i].as_ref().map(|(t, state)| (abi::Resource::texture(t.as_raw(), *state), kind, size))
        })
        .collect();
    let mut tags: Vec<abi::ResourceTag> = resources
        .iter_mut()
        .map(|(r, kind, size)| abi::ResourceTag::new(r, *kind, abi::VALID_UNTIL_EVALUATE, abi::Extent::sized(*size)))
        .collect();
    let mut inputs: Vec<*const abi::BaseStructure> = vec![std::ptr::from_ref(&viewport.base)];
    inputs.extend(tags.iter_mut().map(|t| std::ptr::from_ref(&t.base)));
    // SAFETY: an open command list; inputs that live through the call.
    let code = unsafe { (sl.evaluate_feature)(abi::FEATURE_DLSS, token, inputs.as_ptr(), inputs.len() as u32, list) };
    let Some(over_budget) = evaluated(code) else {
        return Err(format!("slEvaluateFeature: {} ({code})", abi::result_name(code)));
    };
    calls.used = true;
    LAST_SL_MODE.store(mode, Relaxed);
    *lock(&LAST_SIZES) = Some((camera.render, output));
    if let Some(began) = began {
        spent(T_UPSCALE, began);
    }
    Ok(Recorded {
        mode,
        optimal: optimal_of_mode(mode),
        changed,
        jitter: constants.jitter_offset,
        mvec_scale: constants.mvec_scale,
        over_budget,
    })
}

/// The title's FidelityFX upscaler `context` is destroyed: what DLSS made
/// for it goes once submitted work has run.
pub fn upscaler_destroyed(context: usize) {
    let (Some(sl), true) = (SL.get(), DLSS_READY.load(Acquire)) else { return };
    let _ = context;
    crate::external::finish_submitted();
    let mut calls = calls();
    let viewport = abi::ViewportHandle::new(dlss_viewport(calls.turn));
    // SAFETY: our viewport; nothing that names it is in flight.
    let code = unsafe { (sl.free_resources)(abi::FEATURE_DLSS, &viewport) };
    // (Those of earlier dlss_mode settings too: all submitted work has run.)
    for (old, _) in std::mem::take(&mut calls.retired) {
        // SAFETY: as above.
        unsafe { (sl.free_resources)(abi::FEATURE_DLSS, &abi::ViewportHandle::new(old)) };
    }
    calls.last = None;
    calls.used = false;
    tracing::info!(code, result = abi::result_name(code), "DLSS: the title's upscaler was destroyed; DLSS let go of its resources");
}

/// The title's interface composite where the interface is no plane of the
/// present (Series X): one triangle that blends the interface target
/// (3840x2160, premultiplied) over the frame's colour, with these vertex and
/// pixel shaders, the frame's last draw into the texture it presents. Seen
/// in every frame listing of 2026-11-26 (stock 3840x2160 output: once a
/// frame, after the scene's composite into the same texture) and bound from
/// frame 3 on in the 1440p runs with DLSS; `draw::State::native_frontend_viewport`
/// (DexNom's) names the same draw.
const INTERFACE_COMPOSITE: [&str; 2] = ["0602c2384acbb3b2", "a78d088fa55aa495"];

/// Whether draws are looked at for the colour without the interface: frame
/// generation runs on our swap chain and `VICTORY_FRAMEGEN_HUDLESS` is not 0.
#[inline]
pub(crate) fn hudless_wanted() -> bool {
    HUDLESS_WANTED.load(Relaxed)
}

static HUDLESS_WANTED: AtomicBool = AtomicBool::new(false);

/// The host textures of the last presents (their addresses): the textures
/// the title presents (it has two, in turn).
static SHOWN: [std::sync::atomic::AtomicUsize; 4] = [const { std::sync::atomic::AtomicUsize::new(0) }; 4];
static SHOWN_NEXT: AtomicU32 = AtomicU32::new(0);

/// A copy of a presented texture taken in front of the interface composite.
struct Copied {
    id: u64,
    /// The host texture copied (its address).
    target: usize,
    texture: ID3D12Resource,
}

// SAFETY: D3D12 resources are free-threaded.
unsafe impl Send for Copied {}

/// The copies recorded in lists not submitted yet, and those submitted and
/// not presented yet, in submission order.
static HUD_PENDING: Mutex<Vec<Copied>> = Mutex::new(Vec::new());
static HUD_SUBMITTED: Mutex<Vec<Copied>> = Mutex::new(Vec::new());
static HUD_NEXT_ID: AtomicU64 = AtomicU64::new(0);

/// The two textures the copies go to in turn (a present reads one while the
/// next frame's lists may already be recorded), with their size and format.
struct HudlessTextures {
    size: [u32; 2],
    format: i32,
    textures: [ID3D12Resource; 2],
}

// SAFETY: as above.
unsafe impl Send for HudlessTextures {}

static HUD_TEXTURES: Mutex<Option<HudlessTextures>> = Mutex::new(None);

// Since the last line about it (every ten seconds): copies recorded, presents
// tagged with one, presents with frame generation on that had none, composite
// draws, those after a copy in their list, draws of other pipelines into a
// presented texture.
static HUD_COUNTS: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];
const HUD_COPIES: usize = 0;
const HUD_TAGGED: usize = 1;
const HUD_MISSING: usize = 2;
const HUD_COMPOSITES: usize = 3;
const HUD_AGAIN: usize = 4;
const HUD_OTHERS: usize = 5;

/// Two-plane presents since the last line: UI tagged, none tagged by choice
/// (`off`), none tagged by mistake, tag errors, a converted plane made, the
/// base plane not the back buffer's size, the raw overlay not its size.
static UI_COUNTS: [AtomicU64; 7] = [const { AtomicU64::new(0) }; 7];
const UI_TAGGED: usize = 0;
const UI_OFF: usize = 1;
const UI_MISSING: usize = 2;
const UI_ERRORS: usize = 3;
const UI_CONVERTED: usize = 4;
const UI_BASE_SIZE: usize = 5;
const UI_OVER_SIZE: usize = 6;

/// `VICTORY_FRAMEGEN_UI` (live switch `framegen_ui`): what the interface plane
/// of a two-plane present is tagged as UI colour and alpha.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum UiMode {
    /// The plane as the title made it (premultiplied alpha, its own size).
    Premul,
    /// A back-buffer-sized copy with straight alpha (colour divided by alpha).
    Straight,
    /// A back-buffer-sized copy, still premultiplied (only scaled).
    Scaled,
    /// No UI tag: only the scene as the colour without the interface.
    Off,
}

pub(crate) const UI_CHOICES: [&str; 4] = ["premul", "straight", "scaled", "off"];

pub(crate) fn parse_ui(v: &str) -> Result<UiMode, String> {
    match v.trim() {
        "premul" | "" => Ok(UiMode::Premul),
        "straight" => Ok(UiMode::Straight),
        "scaled" => Ok(UiMode::Scaled),
        "off" | "0" => Ok(UiMode::Off),
        other => Err(format!("framegen_ui: {other:?} is not premul, straight, scaled or off")),
    }
}

static UI_MODE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(255);

pub(crate) fn ui_mode() -> UiMode {
    let at = UI_MODE.load(Relaxed);
    if at < 4 {
        return [UiMode::Premul, UiMode::Straight, UiMode::Scaled, UiMode::Off][at as usize];
    }
    // Frame generation made ready by default (with DLSS, switched on live): the
    // interface plane scaled to the back buffer, which the user judged the
    // better HUD (mod14fg2, live framegen_ui=scaled). Asked with
    // VICTORY_FRAMEGEN=1: as before.
    let default = if PLAN.get().is_some_and(|p| p.asked.framegen_ask == plan::FramegenAsk::Default) {
        UiMode::Scaled
    } else {
        UiMode::Premul
    };
    let m = std::env::var("VICTORY_FRAMEGEN_UI").ok().and_then(|v| parse_ui(&v).ok()).unwrap_or(default);
    set_ui_mode(m);
    m
}

pub(crate) fn set_ui_mode(m: UiMode) {
    UI_MODE.store(m as u8, Relaxed);
}

pub(crate) fn ui_text() -> &'static str {
    UI_CHOICES[ui_mode() as usize]
}

/// For a two-plane present with frame generation on: `Some(straight)` when the
/// interface plane is to be converted to a back-buffer-sized texture.
pub(crate) fn ui_convert() -> Option<bool> {
    if !FG_READY.load(Acquire) || !SWAP_CHAIN_PROXIED.load(Acquire) {
        return None;
    }
    match ui_mode() {
        UiMode::Straight => Some(true),
        UiMode::Scaled => Some(false),
        _ => None,
    }
}

static UI_PLANES: Mutex<Option<([u32; 2], Vec<ID3D12Resource>)>> = Mutex::new(None);

/// The converted interface plane for present `frame` (a ring of four,
/// resting in the pixel-shader-resource state).
pub(crate) fn ui_plane(size: [u32; 2], frame: u64) -> Option<ID3D12Resource> {
    let mut planes = lock(&UI_PLANES);
    if planes.as_ref().is_none_or(|p| p.0 != size) {
        let device = &crate::host::host()?.device;
        let made: Result<Vec<_>, _> = (0..4)
            .map(|_| {
                texture(
                    device,
                    size,
                    windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R8G8B8A8_UNORM,
                    D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
                    0x80,
                )
            })
            .collect();
        match made {
            Ok(v) => *planes = Some((size, v)),
            Err(e) => {
                once!(warn, error = %e, "DLSS Frame Generation: no texture for the converted interface plane");
                return None;
            }
        }
    }
    UI_COUNTS[UI_CONVERTED].fetch_add(1, Relaxed);
    planes.as_ref().map(|p| p.1[(frame % 4) as usize].clone())
}

/// Presents with depth and motion vectors tagged, and presents with frame
/// generation on that had no upscaling since the last (tags cleared).
static FG_TAGS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// `VICTORY_FRAMEGEN_MV=<list>` (comma separated, launch): constants overrides for the
/// vehicles-vanish check: `jit=0|1` (motion vectors jittered), `cam=0|1` (camera motion
/// included), `dil=0|1` (dilated), `3d=0|1`, `inv=0|1` (depth inverted).
pub(crate) fn mv_flags(spec: &str) -> Vec<(String, bool)> {
    spec.split(',')
        .filter_map(|kv| {
            let (k, v) = kv.trim().split_once('=')?;
            let on = match v.trim() {
                "1" => true,
                "0" => false,
                _ => return None,
            };
            matches!(k.trim(), "jit" | "cam" | "dil" | "3d" | "inv").then(|| (k.trim().to_string(), on))
        })
        .collect()
}

fn apply_mv_flags(c: &mut abi::Constants) {
    static FLAGS: OnceLock<Vec<(String, bool)>> = OnceLock::new();
    let flags = FLAGS.get_or_init(|| mv_flags(&std::env::var("VICTORY_FRAMEGEN_MV").unwrap_or_default()));
    for (k, on) in flags {
        let v = abi::boolean(*on);
        match k.as_str() {
            "jit" => c.motion_vectors_jittered = v,
            "cam" => c.camera_motion_included = v,
            "dil" => c.motion_vectors_dilated = v,
            "3d" => c.motion_vectors_3d = v,
            _ => c.depth_inverted = v,
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// Before a draw of `pipeline` into `target` alone (no depth), with frame
/// generation: if `target` is a texture the title presents and the draw is
/// the title's interface composite ([`INTERFACE_COMPOSITE`]; `triangle`: one
/// triangle, one instance), the target as it is now, the frame without the
/// interface, is copied into a texture of ours, recorded into `list` in
/// front of the draw; the present after the list's submission tags it as
/// the colour without the interface. One copy a list. Other pipelines that
/// draw into a presented texture are named in the log once each: the
/// interface is in the copy if one of them draws it before the composite.
pub(crate) fn before_target_draw(
    list: &crate::host::HostList,
    target: crate::object::This,
    pipeline: &crate::pipeline::host::HostPipeline,
    triangle: bool,
) {
    let Some(texture) = crate::resource::host_resource(target) else { return };
    let shown = texture.as_raw() as usize;
    if !SHOWN.iter().any(|s| s.load(Relaxed) == shown) {
        return;
    }
    let composite = triangle && INTERFACE_COMPOSITE.iter().all(|hash| pipeline.stages.iter().any(|s| s.shader.hash == *hash));
    if !composite {
        HUD_COUNTS[HUD_OTHERS].fetch_add(1, Relaxed);
        static SEEN: Mutex<Vec<usize>> = Mutex::new(Vec::new());
        let key = std::ptr::from_ref(pipeline) as usize;
        let mut seen = lock(&SEEN);
        if !seen.contains(&key) && seen.len() < 24 {
            seen.push(key);
            tracing::info!(
                pipeline = %pipeline.name,
                state = %pipeline.state,
                triangle,
                after_the_copy_in_its_list = list.hudless() != 0,
                "DLSS Frame Generation: this pipeline draws into the texture the title presents (the scene's composite does; an interface drawn here before the interface composite would be in the colour without the interface)"
            );
        }
        return;
    }
    HUD_COUNTS[HUD_COMPOSITES].fetch_add(1, Relaxed);
    if list.hudless() != 0 {
        HUD_COUNTS[HUD_AGAIN].fetch_add(1, Relaxed);
        return;
    }
    let began = std::time::Instant::now();
    let id = HUD_NEXT_ID.fetch_add(1, Relaxed) + 1;
    let Some(copy) = hudless_texture(texture, id) else { return };
    // The target as a copy's source: the composite's own preparation makes
    // it a render target again.
    const COPY_SOURCE: u32 = 0x800;
    crate::list::ensure_state(list, target, COPY_SOURCE);
    // SAFETY: an open list; the source is in the copy source state in it,
    // ours stays a copy's destination; same size, one level, formats of one
    // family.
    unsafe { list.list.CopyResource(&copy, texture) };
    list.keep(&copy);
    list.keep(texture);
    let mut pending = lock(&HUD_PENDING);
    pending.retain(|c| id.saturating_sub(c.id) < 16);
    pending.push(Copied { id, target: shown, texture: copy });
    drop(pending);
    list.mark_hudless(id);
    HUD_COUNTS[HUD_COPIES].fetch_add(1, Relaxed);
    spent(T_COPY, began);
    // SAFETY: a live texture.
    let desc = unsafe { texture.GetDesc() };
    once!(
        info,
        width = desc.Width,
        height = desc.Height,
        format = desc.Format.0,
        pipeline = %pipeline.name,
        state = %pipeline.state,
        "DLSS Frame Generation: the colour without the interface is copied in front of the title's interface composite (first time)"
    );
}

/// One of the two textures the colour without the interface is copied to
/// (copy `id`'s), made like `target` in the swap chain's format; `None` if
/// `target` is no plain 2D texture of a format that is shown.
fn hudless_texture(target: &ID3D12Resource, id: u64) -> Option<ID3D12Resource> {
    // SAFETY: a live texture.
    let desc = unsafe { target.GetDesc() };
    let plain = desc.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE2D
        && desc.DepthOrArraySize == 1
        && desc.MipLevels == 1
        && desc.SampleDesc.Count == 1;
    let format = crate::host::swap_format(desc.Format).filter(|_| plain);
    let Some(format) = format else {
        once!(
            warn,
            format = desc.Format.0,
            levels = desc.MipLevels,
            samples = desc.SampleDesc.Count,
            "DLSS Frame Generation: the presented texture cannot be copied for the colour without the interface; none is tagged"
        );
        return None;
    };
    let size = [desc.Width as u32, desc.Height];
    let mut textures = lock(&HUD_TEXTURES);
    if textures.as_ref().is_none_or(|t| t.size != size || t.format != format.0) {
        let device = &crate::host::host()?.device;
        let make = || texture(device, size, format, D3D12_RESOURCE_FLAG_NONE, COPY_DEST);
        match (make(), make()) {
            (Ok(a), Ok(b)) => *textures = Some(HudlessTextures { size, format: format.0, textures: [a, b] }),
            (Err(e), _) | (_, Err(e)) => {
                once!(warn, error = %e, "DLSS Frame Generation: no texture for the colour without the interface; none is tagged");
                return None;
            }
        }
    }
    textures.as_ref().map(|t| t.textures[(id % 2) as usize].clone())
}

/// A host list that recorded copy `id` of the colour without the interface
/// is submitted (in submission order, before the present that follows it).
pub(crate) fn hudless_submitted(id: u64) {
    let copied = {
        let mut pending = lock(&HUD_PENDING);
        let at = pending.iter().position(|c| c.id == id);
        at.map(|i| pending.swap_remove(i))
    };
    if let Some(copied) = copied {
        let mut submitted = lock(&HUD_SUBMITTED);
        if submitted.len() >= 8 {
            submitted.remove(0);
        }
        submitted.push(copied);
    }
}

/// At a present of host texture `shown`: it is one the title presents
/// ([`SHOWN`]), and the first copy of it submitted since its last present,
/// if any, is the frame's colour without the interface.
fn hudless_for(shown: &ID3D12Resource) -> Option<ID3D12Resource> {
    let shown = shown.as_raw() as usize;
    if !SHOWN.iter().any(|s| s.load(Relaxed) == shown) {
        SHOWN[SHOWN_NEXT.fetch_add(1, Relaxed) as usize % SHOWN.len()].store(shown, Relaxed);
    }
    let mut submitted = lock(&HUD_SUBMITTED);
    let first = submitted.iter().position(|c| c.target == shown).map(|i| submitted.remove(i));
    submitted.retain(|c| c.target != shown);
    first.map(|c| c.texture)
}

/// The planes a present shows (Series S: the scene and the interface over
/// it), the host states they are in, and the back buffer's size.
pub(crate) struct Planes<'a> {
    pub base: (&'a ID3D12Resource, u32),
    pub overlay: Option<(&'a ID3D12Resource, u32)>,
    pub size: [u32; 2],
}

/// What [`present_begins`] began, for [`present_ends`].
pub(crate) struct Presenting {
    token: *mut abi::FrameToken,
    frame: u32,
    snapshot: Option<Arc<FgSnapshot>>,
}

/// Before our swap chain's Present of title frame `frame`: with frame
/// generation, the frame's latency markers, constants and tags, and whether
/// frame generation runs on it (it does when an upscaling was submitted
/// since the last present).
pub(crate) fn present_begins(frame: u64, planes: Planes<'_>) -> Option<Presenting> {
    if !FG_READY.load(Acquire) || !SWAP_CHAIN_PROXIED.load(Acquire) {
        return None;
    }
    // The tagged textures' states are those the submissions before this
    // present left: only the line of submissions orders the two.
    if !crate::queue::line_on() && !CHECKING.load(Relaxed) {
        HUDLESS_WANTED.store(false, Relaxed);
        once!(warn, "DLSS Frame Generation: the line of submissions did not start; frame generation stays off");
        return None;
    }
    // Where the interface is no plane of its own (Series X): the copy of
    // this texture taken in front of the title's interface composite.
    let hudless = if planes.overlay.is_none() && hudless_wanted() { hudless_for(planes.base.0) } else { None };
    let (Some(sl), Some(functions)) = (SL.get(), FUNCTIONS.get()) else {
        once!(warn, "DLSS Frame Generation: present_begins: Streamline or its functions not set");
        return None;
    };
    let (Some(set_options), Some(marker)) = (functions.dlssg_set_options, functions.pcl_set_marker) else {
        once!(
            warn,
            "DLSS Frame Generation: present_begins: slDLSSGSetOptions {} / slPCLSetMarker {}",
            functions.dlssg_set_options.is_some(),
            functions.pcl_set_marker.is_some()
        );
        return None;
    };
    let began = std::time::Instant::now();
    let frame = frame as u32;
    let Some(token) = frame_token(sl, frame) else {
        once!(warn, frame, "DLSS Frame Generation: present_begins: no frame token");
        return None;
    };
    let mark = |m: u32| {
        let began = std::time::Instant::now();
        // SAFETY: a marker for a token of ours.
        unsafe { marker(m, token) };
        spent(T_MARKERS, began);
    };
    let mut calls = calls();
    if calls.simulating != Some(frame) {
        mark(abi::SIMULATION_START);
    }
    calls.simulating = None;
    mark(abi::SIMULATION_END);
    mark(abi::RENDER_SUBMIT_START);
    mark(abi::RENDER_SUBMIT_END);
    let fresh = {
        let latest = SUBMITTED.lock().unwrap_or_else(|e| e.into_inner());
        latest
            .as_ref()
            .filter(|n| n.id > PRESENTED_ID.load(Relaxed))
            .map(|n| (n.id, n.depth.clone(), n.motion.clone(), n.camera))
    };
    let viewport = abi::ViewportHandle::new(VIEWPORT_FG);
    let mut snapshot = None;
    let on = if let Some((id, depth, motion, camera)) = fresh {
        PRESENTED_ID.store(id, Relaxed);
        if let Source::Snapshot(copy, _) = &depth {
            snapshot = Some(copy.clone());
        }
        let plan = PLAN.get()?;
        // (Frame generation reads the camera's planes and matrices: the
        // nearer plane is the near one, whichever way the title names them.)
        let camera = camera.planes_in_order();
        let mut constants = camera.constants(plan.asked.jitter, plan.asked.mvec);
        apply_mv_flags(&mut constants);
        FG_TAGS[0].fetch_add(1, Relaxed);
        // SAFETY: constants for this frame and viewport.
        let code = unsafe { (sl.set_constants)(&constants, token, &viewport) };
        if code != 0 {
            once!(warn, "frame generation: slSetConstants: {} ({code})", abi::result_name(code));
        }
        let mut resources = vec![
            (depth.tagged(), abi::BUFFER_DEPTH, camera.render),
            (motion.tagged(), abi::BUFFER_MOTION_VECTORS, camera.motion_size()),
        ];
        // Two planes: the scene is the colour without the interface, the
        // interface plane its colour and alpha (premultiplied, as `compose`
        // blends it).
        let mut ui_tagged = false;
        if let Some((over, over_state)) = planes.overlay {
            let mode = ui_mode();
            let dims = |r: &ID3D12Resource| {
                // SAFETY: a live texture.
                let d = unsafe { r.GetDesc() };
                [d.Width as u32, d.Height]
            };
            let (base_size, over_size) = (dims(planes.base.0), dims(over));
            if base_size != planes.size {
                UI_COUNTS[UI_BASE_SIZE].fetch_add(1, Relaxed);
            }
            if over_size != planes.size && matches!(mode, UiMode::Premul) {
                UI_COUNTS[UI_OVER_SIZE].fetch_add(1, Relaxed);
            }
            once!(
                info,
                mode = ui_text(),
                base = ?base_size,
                overlay = ?over_size,
                back_buffer = ?planes.size,
                base_state = format_args!("{:#x}", planes.base.1),
                overlay_state = format_args!("{:#x}", over_state),
                "DLSS Frame Generation: two planes, tagging the scene as the colour without the interface and the interface plane as UI colour and alpha"
            );
            resources.push((abi::Resource::texture(planes.base.0.as_raw(), planes.base.1), abi::BUFFER_HUDLESS_COLOR, planes.size));
            if matches!(mode, UiMode::Off) {
                UI_COUNTS[UI_OFF].fetch_add(1, Relaxed);
            } else {
                // The raw plane (Premul) is tagged at its own extent; a converted one is back-buffer sized.
                ui_tagged = true;
                let size = if matches!(mode, UiMode::Premul) { over_size } else { planes.size };
                resources.push((abi::Resource::texture(over.as_raw(), over_state), abi::BUFFER_UI_COLOR_AND_ALPHA, size));
                UI_COUNTS[UI_TAGGED].fetch_add(1, Relaxed);
            }
        } else if let Some(copy) = &hudless {
            // One plane with the interface drawn into it: the copy taken in
            // front of the interface composite (ours, always a copy's
            // destination; Streamline holds it until the tags of the frame
            // go).
            resources.push((abi::Resource::texture(copy.as_raw(), COPY_DEST), abi::BUFFER_HUDLESS_COLOR, planes.size));
            HUD_COUNTS[HUD_TAGGED].fetch_add(1, Relaxed);
        } else if hudless_wanted() {
            HUD_COUNTS[HUD_MISSING].fetch_add(1, Relaxed);
        }
        let tags: Vec<abi::ResourceTag> = resources
            .iter_mut()
            .map(|(r, kind, size)| abi::ResourceTag::new(r, *kind, abi::VALID_UNTIL_PRESENT, abi::Extent::sized(*size)))
            .collect();
        // SAFETY: tags of live textures in the states they are in at the
        // present (the line of submissions sends the present after them).
        let code = unsafe { (sl.set_tag_for_frame)(token, &viewport, tags.as_ptr(), tags.len() as u32, std::ptr::null_mut()) };
        if code != 0 {
            if planes.overlay.is_some() {
                UI_COUNTS[UI_ERRORS].fetch_add(1, Relaxed);
            }
            once!(warn, "frame generation: slSetTagForFrame: {} ({code})", abi::result_name(code));
        }
        if planes.overlay.is_some() && !ui_tagged && !matches!(ui_mode(), UiMode::Off) {
            UI_COUNTS[UI_MISSING].fetch_add(1, Relaxed);
        }
        once!(
            info,
            render = ?camera.render,
            output = ?camera.output,
            back_buffer = ?planes.size,
            interface_plane = planes.overlay.is_some(),
            interface_free_copy = hudless.is_some(),
            depth_state = format_args!("{:#x}", resources[0].0.state),
            motion_state = format_args!("{:#x}", resources[1].0.state),
            near = constants.camera_near,
            far = constants.camera_far,
            fov = constants.camera_fov,
            depth_inverted = camera.depth_inverted(),
            jitter = ?constants.jitter_offset,
            mvec_scale = ?constants.mvec_scale,
            mvec_size = ?camera.motion_size(),
            camera_motion_included = constants.camera_motion_included,
            mvec_jittered = constants.motion_vectors_jittered,
            mvec_dilated = constants.motion_vectors_dilated,
            mvec_3d = constants.motion_vectors_3d,
            mvec_flags = std::env::var("VICTORY_FRAMEGEN_MV").unwrap_or_default(),
            "DLSS Frame Generation: first frame with depth and motion vectors tagged"
        );
        code == 0
    } else {
        if calls.framegen_on {
            FG_TAGS[1].fetch_add(1, Relaxed);
            // No upscaling this frame (a menu, a load): what was tagged may
            // no longer hold what it did.
            let tags = [abi::BUFFER_DEPTH, abi::BUFFER_MOTION_VECTORS, abi::BUFFER_HUDLESS_COLOR, abi::BUFFER_UI_COLOR_AND_ALPHA]
                .map(|kind| abi::ResourceTag::new(std::ptr::null_mut(), kind, abi::VALID_UNTIL_PRESENT, abi::Extent::default()));
            // SAFETY: null tags.
            unsafe { (sl.set_tag_for_frame)(token, &viewport, tags.as_ptr(), tags.len() as u32, std::ptr::null_mut()) };
        }
        false
    };
    // What is asked right now (the F1 menu changes it while the title runs): off, or the frames
    // shown for each one rendered. The swap chain stays Streamline's proxy either way.
    // `VICTORY_FRAMEGEN_CYCLE=<presents>` (a check with nobody at the keys): the amount is asked
    // anew every that many presents, in turn 2, 4, off and 6, as the settings menu would.
    static CYCLE: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    let every = *CYCLE.get_or_init(|| std::env::var("VICTORY_FRAMEGEN_CYCLE").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(0));
    if every > 0 {
        static PRESENTS: AtomicU32 = AtomicU32::new(0);
        let n = PRESENTS.fetch_add(1, Relaxed);
        if n % every == 0 {
            set_framegen([2, 4, 0, 6][(n / every % 4) as usize]);
        }
    }
    let wanted = framegen_wanted();
    let on = on && wanted != 0;
    let times = if on { wanted } else { 0 };
    if on != calls.framegen_on || times != calls.framegen_times {
        let mut options = abi::DlssgOptions::new(if on { abi::DLSSG_ON } else { abi::DLSSG_OFF });
        // `VICTORY_FRAMEGEN_X=2..6`: frames shown for each one rendered (2 unless set), no more
        // than this card and driver generate (the state says how many: 5 on an RTX 50).
        let mut generated = wanted.max(2) - 1;
        if on
            && generated > 1
            && let Some(get_state) = functions.dlssg_get_state
        {
            let mut state = abi::DlssgState::default();
            // SAFETY: a structure to fill, no options.
            let code = unsafe { get_state(&viewport, &mut state, std::ptr::null()) };
            let most = if code == 0 { state.num_frames_to_generate_max.max(1) } else { 1 };
            if code == 0 {
                FG_GENERATE_MAX.store(most + 1, Relaxed);
            }
            if generated > most {
                tracing::warn!(asked = generated + 1, given = most + 1, "DLSS Frame Generation: more frames asked than this card generates");
                generated = most;
            }
        }
        options.num_frames_to_generate = generated;
        FG_TIMES.store(generated + 1, Relaxed);
        options.flags = abi::DLSSG_RETAIN_RESOURCES_WHEN_OFF;
        options.num_back_buffers = crate::host::swap_buffers();
        options.color_width = planes.size[0];
        options.color_height = planes.size[1];
        options.on_error_callback = Some(present_error);
        // SAFETY: filled options for viewport 0, on the presenting thread.
        let code = unsafe { set_options(&viewport, &options) };
        tracing::info!(frame, on, times = generated + 1, code, result = abi::result_name(code), "DLSS Frame Generation switched");
        // 39, "warning: out of VRAM": the options are set all the same, with the card's memory
        // past its budget. Taken as set: asked again at every present (1,828 times in one
        // run, after the menu's 3X on a full 12 GB card) it showed no generated frame at all.
        if code == 39 {
            tracing::warn!(times = generated + 1, "DLSS Frame Generation is on with the card's memory past its budget: frames may come unevenly (the launcher leaves it room when it is on from the start)");
        }
        if code == 0 || code == 39 {
            calls.framegen_on = on;
            // What was asked (the driver may give fewer): not set again until that changes.
            calls.framegen_times = times;
            if !on {
                FG_PER.store(1, Relaxed);
                FG_STUCK.store(0, Relaxed);
                FG_TRIES.store(0, Relaxed);
            }
        }
    }
    if calls.framegen_on {
        FG_ON.fetch_add(1, Relaxed);
        // What it takes of the card's memory: before its first present and
        // some seconds of presents later.
        let presents = FG_ON_ALL.fetch_add(1, Relaxed) + 1;
        if (presents == 1 || presents == 240)
            && !CHECKING.load(Relaxed)
            && let Some(host) = crate::host::host()
        {
            host.log_video_memory(if presents == 1 {
                "right before the first present with frame generation on"
            } else {
                "240 presents with frame generation on later"
            });
        }
    } else {
        FG_OFF.fetch_add(1, Relaxed);
    }
    drop(calls);
    mark(abi::PRESENT_START);
    spent(T_BEFORE, began);
    Some(Presenting { token, frame, snapshot })
}

// Since the last frame-rate line, microseconds: on the presenting thread
// before the present (of them in the latency markers), in the present call
// (and the longest), after it (of them asking frame generation's state); on
// the threads that record upscalings, recording one (of them waiting for our
// lock); recording the copy of the colour without the interface.
static TIMES: [AtomicU64; 9] = [const { AtomicU64::new(0) }; 9];
const T_BEFORE: usize = 0;
const T_MARKERS: usize = 1;
const T_PRESENT: usize = 2;
const T_PRESENT_LONGEST: usize = 3;
const T_AFTER: usize = 4;
const T_STATE: usize = 5;
const T_UPSCALE: usize = 6;
const T_UPSCALE_LOCK: usize = 7;
const T_COPY: usize = 8;

fn spent(slot: usize, since: std::time::Instant) {
    TIMES[slot].fetch_add(since.elapsed().as_micros() as u64, Relaxed);
}

/// When the present call of a frame [`present_begins`] began begins: `None`
/// without frame generation (nothing is timed then).
pub(crate) fn present_called(presenting: &Option<Presenting>) -> Option<std::time::Instant> {
    presenting.is_some().then(std::time::Instant::now)
}

/// The present call that began at `called` returned.
pub(crate) fn present_returned(called: Option<std::time::Instant>) {
    if let Some(called) = called {
        let took = called.elapsed().as_micros() as u64;
        TIMES[T_PRESENT].fetch_add(took, Relaxed);
        TIMES[T_PRESENT_LONGEST].fetch_max(took, Relaxed);
    }
}

unsafe extern "C" fn present_error(error: *const i32) {
    // SAFETY: the error for the call.
    let code = unsafe { error.as_ref() }.copied().unwrap_or(0);
    once!(warn, hresult = format_args!("{:#x}", code as u32), "DLSS Frame Generation: a present failed");
}

/// Frames shown for each one rendered with frame generation on, as asked at the start:
/// The start's frames shown for each one rendered ([`plan::framegen_start_times`]): 0, ready
/// but off until the settings menu asks, unless `VICTORY_FRAMEGEN=1`; then
/// `VICTORY_FRAMEGEN_X=2..6` (2 unless set; 0 also starts it off).
fn framegen_times() -> u32 {
    static TIMES: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    // Before the plan is made nothing is ready (0, not kept).
    let Some(p) = PLAN.get() else { return 0 };
    *TIMES.get_or_init(|| plan::framegen_start_times(p.asked.framegen_ask, std::env::var("VICTORY_FRAMEGEN_X").ok().as_deref()))
}

/// Frames shown for each one rendered, as last given to frame generation.
static FG_TIMES: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(2);

/// What is asked of frame generation now: 0 off, 2..6 frames shown for each one rendered;
/// `u32::MAX`: not asked yet (then [`framegen_times`], the start's).
static FG_WANTED: AtomicU32 = AtomicU32::new(u32::MAX);
/// Frames frame generation showed for the last frame presented (1 while it is off).
static FG_PER: AtomicU32 = AtomicU32::new(1);

pub(crate) fn framegen_wanted() -> u32 {
    match FG_WANTED.load(Relaxed) {
        u32::MAX => framegen_times(),
        n => n,
    }
}

/// Whether frame generation can be switched and changed while the title runs: it was planned
/// at the start, so our swap chain is Streamline's proxy (the F1 menu asks).
pub(crate) fn framegen_live() -> bool {
    FG_READY.load(Acquire) && SWAP_CHAIN_PROXIED.load(Acquire)
}

/// Asks frame generation off (0) or for `times` frames shown for each one rendered (2..6),
/// from the next present on.
pub(crate) fn set_framegen(times: u32) {
    FG_WANTED.store(if times == 0 { 0 } else { times.clamp(2, 6) }, Relaxed);
    tracing::info!(times, "DLSS Frame Generation: asked from the settings menu");
}

/// The F8 menu's choices for frame generation (`modmenu`, switch `framegen`): off, on (2x),
/// and 3x / 4x where this card and driver generate that many.
pub(crate) const LIVE_CHOICES: [&str; 4] = ["off", "on", "3", "4"];

/// What the F8 menu shows: off, or the frames shown for each one rendered; says so when the
/// launch did not make frame generation ready.
pub(crate) fn live_text() -> String {
    if !framegen_live() {
        return "not ready (made ready with VICTORY_DLSS=1 where supported; run Get-DLSS.cmd)".into();
    }
    match framegen_wanted() {
        0 => "off".into(),
        2 => "on (2x frames)".into(),
        n => format!("{n} ({n}x frames)"),
    }
}

/// `off`, `on` (2x), `2`..`6` (also `2x`): 0 for off, else the frames shown for each one
/// rendered.
pub(crate) fn parse_live(value: &str) -> Result<u32, String> {
    match value.trim().trim_end_matches(['x', 'X']) {
        "off" | "0" => Ok(0),
        "on" => Ok(2),
        v => match v.parse::<u32>() {
            Ok(n @ 2..=6) => Ok(n),
            _ => Err(format!("framegen: {value:?} is not off, on (2x) or 2 to 6 (menu: off, on, 3, 4)")),
        },
    }
}

/// The live switch `framegen` set to `times` (0 off, 2..6), or why not: frame generation was
/// not made ready at launch, or this card and driver generate fewer frames (3x and 4x only
/// where they do; not known before frame generation first ran, then the present gives the
/// most there is).
pub(crate) fn switch_framegen(times: u32) -> Result<(), String> {
    let most = FG_GENERATE_MAX.load(Relaxed).checked_sub(1);
    if let Some(why) = plan::refuse_framegen(times, framegen_live(), most) {
        tracing::warn!("{why}");
        return Err(why);
    }
    set_framegen(times);
    Ok(())
}

/// `dlss_mode` now.
pub(crate) fn dlss_live() -> plan::LiveMode {
    plan::LiveMode::decode(DLSS_LIVE.load(Relaxed))
}

/// DLSS takes the title's upscalings in this launch (whatever `dlss_mode` says).
pub(crate) fn dlss_ready() -> bool {
    PLAN.get().is_some_and(|p| p.dlss) && DLSS_READY.load(Acquire)
}

/// The render and output sizes of the last upscaling DLSS recorded.
static LAST_SIZES: Mutex<Option<([u32; 2], [u32; 2])>> = Mutex::new(None);

/// The live switch `dlss_mode` set to `mode` from the next upscaling on, or why not
/// ([`plan::refuse_dlss_mode`]: DLSS not running; DLAA in Series S mode or with a scene
/// smaller than the output; off where the title's own upscaler cannot run; a mode whose render
/// range does not hold the title's scene). Said in the log either way.
pub(crate) fn set_dlss_mode(mode: plan::LiveMode) -> Result<(), String> {
    let seen = *lock(&LAST_SIZES);
    let seen = seen.map(|(render, output)| {
        let sizes = match mode {
            plan::LiveMode::Mode(m) => calls()
                .optimal
                .iter()
                .find(|(o, s, _)| *o == output && *s == m.sl_mode())
                .and_then(|&(_, _, sizes)| sizes),
            _ => None,
        };
        (render, output, sizes)
    });
    let series_s = crate::console::current() == crate::console::Console::SeriesS;
    if let Some(why) = plan::refuse_dlss_mode(mode, dlss_ready(), series_s, CLAMPED.load(Relaxed), seen) {
        tracing::warn!("{why}");
        return Err(why);
    }
    let before = DLSS_LIVE.swap(mode.encode(), Relaxed);
    if before != mode.encode() {
        DLSS_LIVE_GEN.fetch_add(1, Release);
    }
    tracing::info!(
        dlss_mode = mode.text(),
        was = plan::LiveMode::decode(before).text(),
        "DLSS: dlss_mode set (taken up at the next upscaling)"
    );
    Ok(())
}

/// What the switch `dlss_mode` shows: the choice, with the mode DLSS last used for `auto`.
pub(crate) fn dlss_mode_text() -> String {
    if !dlss_ready() {
        return "not running (VICTORY_DLSS=1 at launch)".into();
    }
    match dlss_live() {
        plan::LiveMode::Auto => match LAST_SL_MODE.load(Relaxed) {
            u32::MAX => "auto".into(),
            m => format!("auto (now {})", plan::sl_mode_name(m)),
        },
        other => other.text().into(),
    }
}

/// The title made an upscaler context (`victory_hle::modules::fidelityfx`), smaller than it
/// asked for (`clamped`, its own FidelityFX cannot run at the size asked) or not.
pub fn context_made(clamped: bool) {
    if clamped {
        CLAMPED.store(true, Relaxed);
    }
}

/// For the frame-rate texts: frames shown for each one rendered (1 without frame generation).
pub(crate) fn shown_per_frame() -> u32 {
    FG_PER.load(Relaxed).max(1)
}

/// After our swap chain's Present: the frame's last marker, the next
/// frame's first, and what frame generation reports.
pub(crate) fn present_ends(presenting: Option<Presenting>) {
    let Some(Presenting { token, frame, snapshot }) = presenting else { return };
    snapshot_presented(snapshot.as_deref());
    let (Some(sl), Some(functions)) = (SL.get(), FUNCTIONS.get()) else { return };
    let (Some(marker), Some(get_state)) = (functions.pcl_set_marker, functions.dlssg_get_state) else { return };
    let began = std::time::Instant::now();
    // SAFETY: a marker for this frame's token.
    unsafe { marker(abi::PRESENT_END, token) };
    let mut calls = calls();
    if let Some(next) = frame_token(sl, frame.wrapping_add(1)) {
        // SAFETY: as above, for the next frame.
        unsafe { marker(abi::SIMULATION_START, next) };
        calls.simulating = Some(frame.wrapping_add(1));
    }
    spent(T_MARKERS, began);
    if calls.framegen_on {
        let mut state = abi::DlssgState::default();
        let viewport = abi::ViewportHandle::new(VIEWPORT_FG);
        let asked = std::time::Instant::now();
        // SAFETY: a structure to fill, no options (no estimate asked).
        let code = unsafe { get_state(&viewport, &mut state, std::ptr::null()) };
        spent(T_STATE, asked);
        {
            static ASKED: AtomicU32 = AtomicU32::new(0);
            let n = ASKED.fetch_add(1, Relaxed);
            if n < 4 || n % 120 == 0 {
                tracing::info!(
                    n,
                    code,
                    status = format_args!("{:#x}", state.status),
                    presented = state.num_frames_actually_presented,
                    generate_max = state.num_frames_to_generate_max,
                    min_size = state.min_width_or_height,
                    vram_mb = state.estimated_vram_usage_in_bytes >> 20,
                    "DLSS Frame Generation: slDLSSGGetState after the present"
                );
            }
        }
        if code == 0 {
            if state.num_frames_to_generate_max > 0 {
                FG_GENERATE_MAX.store(state.num_frames_to_generate_max + 1, Relaxed);
            }
            FG_PER.store(state.num_frames_actually_presented.max(1), Relaxed);
            FG_SHOWN.fetch_add(u64::from(state.num_frames_actually_presented), Relaxed);
            FG_SHOWN_ALL.fetch_add(u64::from(state.num_frames_actually_presented), Relaxed);
            let before = FG_STATUS.swap(state.status, Relaxed);
            if state.status != before {
                tracing::warn!(
                    status = format_args!("{:#x}", state.status),
                    "DLSS Frame Generation status changed (0 ok, 1 output too small, 2 Reflex not seen, 4 HDR format, 8 constants invalid, 16 back buffer index not asked)"
                );
            }
            if state.status == 0 {
                let before = Stuck { count: FG_STUCK.load(Relaxed), tries: FG_TRIES.load(Relaxed) };
                let (after, rearm) = stuck_step(before, calls.framegen_times, state.num_frames_actually_presented, rearm_after());
                FG_STUCK.store(after.count, Relaxed);
                FG_TRIES.store(after.tries, Relaxed);
                if after.tries == REARM_TRIES && before.tries < REARM_TRIES {
                    tracing::warn!(
                        tries = REARM_TRIES,
                        "DLSS Frame Generation still showed one frame a present after being switched again that many times in a row (the title's window without focus does so too): left as it is until it shows more again"
                    );
                }
                if rearm && let Some(set_options) = functions.dlssg_set_options {
                    // Off now; the next present with an upscaling asks it on again, as after a resize.
                    let options = abi::DlssgOptions::new(abi::DLSSG_OFF);
                    // SAFETY: filled options for viewport 0, on the presenting thread.
                    let code = unsafe { set_options(&viewport, &options) };
                    calls.framegen_on = false;
                    calls.framegen_times = 0;
                    FG_PER.store(1, Relaxed);
                    let rearms = FG_REARMS.fetch_add(1, Relaxed) + 1;
                    tracing::warn!(
                        frame,
                        presents = rearm_after(),
                        rearms,
                        code,
                        "DLSS Frame Generation showed one frame a present that long with more asked (status 0): switched off to be asked on again"
                    );
                }
            } else {
                FG_STUCK.store(0, Relaxed);
            }
        }
    }
    spent(T_AFTER, began);
}

/// Presents in a row in which DLSS Frame Generation, on and asked for 2 or more frames,
/// showed only the rendered one; at [`rearm_after`] of them it is switched off and on again.
/// Seen 2026-11-27 on an RTX 4070: after Streamline's "Couldn't lock the mutex on sync
/// present - will skip the present" it stayed on with status 0 and showed one frame a
/// present for minutes, until the next switch.
static FG_STUCK: AtomicU32 = AtomicU32::new(0);
/// Times frame generation was switched off and on again for that.
static FG_REARMS: AtomicU32 = AtomicU32::new(0);
/// Of them, in a row since frame generation last showed more than one frame a present.
static FG_TRIES: AtomicU32 = AtomicU32::new(0);
/// Switches in a row that do not bring the generated frames back before it is left as it is:
/// with the title's window not in front it shows one frame a present until it is again, and a
/// switch does not change that (45 switches in one run of 2026-11-28, all without focus).
const REARM_TRIES: u32 = 3;

/// The watch on frame generation showing one frame a present: presents in a row so far, and
/// switches in a row that did not bring the generated frames back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Stuck {
    count: u32,
    tries: u32,
}

/// `VICTORY_FRAMEGEN_REARM=<presents>`: how many presents in a row with one frame shown while
/// more are asked switch frame generation off and on again (90 unless set, about five seconds
/// at the frame rates it is used at; 0: never).
fn rearm_after() -> u32 {
    static AFTER: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *AFTER.get_or_init(|| std::env::var("VICTORY_FRAMEGEN_REARM").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(90))
}

/// One present for the watch: what it was, the frames asked for each rendered one (0 off),
/// the frames shown and the limit; what it is now, and whether to switch off and on. A present
/// with more than one frame shown starts both counts again; after [`REARM_TRIES`] switches in
/// a row that did not, it waits for one.
fn stuck_step(was: Stuck, asked: u32, shown: u32, limit: u32) -> (Stuck, bool) {
    if shown >= 2 {
        return (Stuck { count: 0, tries: 0 }, false);
    }
    if limit == 0 || asked < 2 || was.tries >= REARM_TRIES {
        return (Stuck { count: 0, ..was }, false);
    }
    let count = was.count + 1;
    if count >= limit {
        (Stuck { count: 0, tries: was.tries + 1 }, true)
    } else {
        (Stuck { count, ..was }, false)
    }
}

/// Our swap chain's buffers are about to be made again: frame generation is
/// off until the next present with an upscaling (Streamline asks so).
pub(crate) fn resizing() {
    if !FG_READY.load(Acquire) || !SWAP_CHAIN_PROXIED.load(Acquire) {
        return;
    }
    let Some(set_options) = FUNCTIONS.get().and_then(|f| f.dlssg_set_options) else { return };
    let mut calls = calls();
    if calls.framegen_on {
        let options = abi::DlssgOptions::new(abi::DLSSG_OFF);
        let viewport = abi::ViewportHandle::new(VIEWPORT_FG);
        // SAFETY: filled options.
        unsafe { set_options(&viewport, &options) };
        calls.framegen_on = false;
        calls.framegen_times = 0;
        FG_PER.store(1, Relaxed);
        FG_STUCK.store(0, Relaxed);
        FG_TRIES.store(0, Relaxed);
    }
}

/// `victory upscaler-check`: Streamline, DLSS and DLSS Frame Generation on
/// this PC, without the title. Always: the library loads (signature,
/// `slInit`) and says what this GPU supports. With `device`: the host device
/// is made and handed over (versions, the queue through the device proxy
/// for frame generation), DLSS's render sizes for `output` are listed, and
/// DLSS runs three times on stand-in textures of the sizes `mode` gives.
/// With `present` too: three seconds of presents in a window of ours, with
/// stand-in depth and motion vectors tagged, frame generation on. The lines
/// say what happened.
pub fn check(output: [u32; 2], device: bool, present: bool) -> Vec<String> {
    let mut lines = check_run(output, device, present);
    lines.extend(shut_down());
    lines
}

/// The host device was made for [`check`].
static CHECK_DEVICE: AtomicBool = AtomicBool::new(false);

/// The end of [`check`] with a device: frame generation off, our swap chain
/// let go, Streamline shut down (`slShutdown`), before the process ends.
/// Streamline's guide asks for the shutdown before the devices go. Without
/// it the process failed fast at its exit after `--present` (exit code
/// 0xC0000409, which some shells show as 9), with frame generation on and
/// its swap chain still up; with it the exit code is 0 (2026-11-27, SDK
/// 2.14.16). Nothing of Streamline is called afterwards.
/// `VICTORY_CHECK_TEARDOWN=0`: left out.
fn shut_down() -> Option<String> {
    if !CHECK_DEVICE.load(Relaxed) || std::env::var("VICTORY_CHECK_TEARDOWN").is_ok_and(|v| v.trim() == "0") {
        return None;
    }
    let (sl, host) = (SL.get()?, crate::host::host()?);
    resizing();
    host.drop_presenter();
    for ready in [&FG_READY, &DLSS_READY, &SWAP_CHAIN_PROXIED, &HUDLESS_WANTED] {
        ready.store(false, Release);
    }
    *lock(&SUBMITTED) = None;
    lock(&HUD_SUBMITTED).clear();
    // SAFETY: initialised; nothing of it is in use or called from here on.
    let code = unsafe { (sl.shutdown)() };
    Some(format!("Streamline shut down: {} ({code})", abi::result_name(code)))
}

fn check_run(output: [u32; 2], device: bool, present: bool) -> Vec<String> {
    let mut lines = Vec::new();
    let mut asked = match Asked::from_env() {
        Ok(asked) => asked,
        Err(why) => return vec![why],
    };
    asked.dlss = true;
    // (`VICTORY_STREAMLINE_PRESENT=1` is for DLSS without frame generation.)
    asked.framegen = !asked.present_hook;
    let available = match load_and_init(&asked, false) {
        Ok(available) => available,
        Err(why) => return vec![format!("Streamline did not load from {}: {why}", asked.dir.display())],
    };
    lines.push(format!(
        "Streamline loaded from {}: DLSS {}, frame generation {} on this GPU",
        asked.dir.display(),
        if available.dlss { "supported" } else { "NOT supported" },
        if available.framegen {
            "supported"
        } else if asked.framegen {
            "NOT supported"
        } else {
            "not asked for (VICTORY_STREAMLINE_PRESENT=1)"
        }
    ));
    if !device {
        return lines;
    }
    let Some(host) = crate::host::host() else {
        lines.push("no host D3D12 device".into());
        return lines;
    };
    CHECK_DEVICE.store(true, Relaxed);
    let (dlss, framegen) = (DLSS_READY.load(Acquire), FG_READY.load(Acquire));
    lines.push(format!("device handed over: DLSS ready {dlss}, frame generation ready {framegen} (queue through Streamline's device proxy)"));
    let render = asked.mode.render_size(output);
    let camera = plan::Camera {
        jitter: [0.0, 0.0],
        motion_scale: [render[0] as f32, render[1] as f32],
        render,
        output,
        // (The far plane first, as the title names them.)
        near: 10_000.0,
        far: 0.15,
        fov_y: 1.0,
        reset: true,
        flags: plan::FFX_HIGH_DYNAMIC_RANGE | plan::FFX_DEPTH_INVERTED | plan::FFX_AUTO_EXPOSURE,
    };
    let device = &host.device;
    let made = (|| -> windows::core::Result<_> {
        use windows::Win32::Graphics::Dxgi::Common::*;
        let depth = texture(device, render, DXGI_FORMAT_D32_FLOAT, D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL, SHADER_READ)?;
        let motion = texture(device, render, DXGI_FORMAT_R16G16_FLOAT, D3D12_RESOURCE_FLAG_NONE, SHADER_READ)?;
        let colour = texture(device, render, DXGI_FORMAT_R16G16B16A16_FLOAT, D3D12_RESOURCE_FLAG_NONE, SHADER_READ)?;
        let out = texture(device, output, DXGI_FORMAT_R16G16B16A16_FLOAT, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, UNORDERED)?;
        let base = texture(device, output, DXGI_FORMAT_R8G8B8A8_UNORM, D3D12_RESOURCE_FLAG_NONE, 0)?;
        Ok((depth, motion, colour, out, base))
    })();
    let (depth, motion, colour, out, base) = match made {
        Ok(made) => made,
        Err(e) => {
            lines.push(format!("stand-in textures not made: {e}"));
            return lines;
        }
    };
    if dlss {
        // (Known once the first evaluation asked for them.)
        let sizes = || -> String {
            let calls = calls();
            let sizes: Vec<String> = calls
                .optimal
                .iter()
                .filter(|(o, _, _)| *o == output)
                .map(|&(_, m, s)| format!("{} {:?}", plan::sl_mode_name(m), s))
                .collect();
            if sizes.is_empty() { "?".into() } else { sizes.join(", ") }
        };
        let mut textures: Textures = Default::default();
        textures[COLOUR] = Some((colour, SHADER_READ));
        textures[DEPTH] = Some((depth.clone(), SHADER_READ));
        textures[MOTION] = Some((motion.clone(), SHADER_READ));
        textures[OUTPUT] = Some((out, UNORDERED));
        // (`VICTORY_STREAMLINE_PRESENT=1`: DLSS alone, with a present through
        // Streamline's proxy of our swap chain after each upscaling, more of
        // them than Streamline waits for a present.)
        let hooked = present && asked.present_hook && !framegen;
        for round in 0..if hooked { 120 } else { 3 } {
            if hooked && round > 0 {
                host.present_planes(&base, 0, None, round);
            }
            let id = NEXT_ID.fetch_add(1, Relaxed) + 1;
            let list = match host.new_list() {
                Ok(list) => list,
                Err(e) => {
                    lines.push(format!("no command list: {e}"));
                    return lines;
                }
            };
            let recorded = record(list.list.as_raw(), &textures, &camera, 1.0, id);
            list.close();
            host.execute_sync_internal(&list);
            // SAFETY: a plain query.
            let removed = unsafe { device.GetDeviceRemovedReason() };
            match (recorded, removed) {
                (Ok(r), Ok(())) if round == 0 => lines.push(format!(
                    "DLSS ran on the GPU: {render:?} -> {output:?} as {} (optimal {:?}); render sizes for {output:?}: {}",
                    plan::sl_mode_name(r.mode),
                    r.optimal,
                    sizes()
                )),
                (Ok(_), Ok(())) => {}
                (Err(why), _) => {
                    lines.push(format!("DLSS did not run: {why}"));
                    return lines;
                }
                (_, Err(e)) => {
                    lines.push(format!("the device was removed after DLSS ran: {e}"));
                    return lines;
                }
            }
        }
        lines.push(if hooked {
            format!(
                "DLSS ran 120 times on stand-in textures with a present after each; our swap chain is {}Streamline's proxy of it (VICTORY_STREAMLINE_PRESENT=1); the device is fine",
                if PRESENT_HOOKED.load(Relaxed) { "" } else { "NOT " }
            )
        } else {
            "DLSS ran three times on stand-in textures; the device is fine".into()
        });
    }
    if present && framegen {
        CHECKING.store(true, Relaxed);
        let (on, shown) = (FG_ON_ALL.load(Relaxed), FG_SHOWN_ALL.load(Relaxed));
        // A stand-in for the colour without the interface, tagged as the
        // copies in front of the title's interface composite are: ours, a
        // copy's destination, of the back buffer's size and format.
        let copy = {
            use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R8G8B8A8_UNORM;
            texture(device, output, DXGI_FORMAT_R8G8B8A8_UNORM, D3D12_RESOURCE_FLAG_NONE, COPY_DEST).ok()
        };
        let tagged = HUD_COUNTS[HUD_TAGGED].load(Relaxed);
        for frame in 1..=180u64 {
            let id = NEXT_ID.fetch_add(1, Relaxed) + 1;
            *SUBMITTED.lock().unwrap_or_else(|e| e.into_inner()) = Some(Noted {
                id,
                depth: Source::Fixed(depth.clone(), SHADER_READ),
                motion: Source::Fixed(motion.clone(), SHADER_READ),
                camera,
            });
            if let Some(copy) = &copy {
                lock(&HUD_SUBMITTED).push(Copied { id: frame, target: base.as_raw() as usize, texture: copy.clone() });
            }
            host.present_planes(&base, 0, None, frame);
            std::thread::sleep(std::time::Duration::from_millis(16));
        }
        crate::host::settle_for_fence();
        lines.push(format!(
            "frame generation: 180 presents, {} with it on, {} frames shown by it, {} presents tagged with a colour without the interface, status {:#x} (0 is fine){}",
            FG_ON_ALL.load(Relaxed) - on,
            FG_SHOWN_ALL.load(Relaxed) - shown,
            HUD_COUNTS[HUD_TAGGED].load(Relaxed) - tagged,
            FG_STATUS.load(Relaxed),
            if SWAP_CHAIN_PROXIED.load(Relaxed) { "" } else { "; the swap chain is NOT Streamline's proxy" }
        ));
        // SAFETY: a plain query.
        if let Err(e) = unsafe { device.GetDeviceRemovedReason() } {
            lines.push(format!("the device was removed while presenting: {e}"));
        }
    } else if present {
        lines.push("frame generation is not ready: no presents tried".into());
    }
    lines
}

const SHADER_READ: u32 = 0xc0;
const UNORDERED: u32 = 0x8;
const COPY_DEST: u32 = 0x400;

/// A stand-in texture for [`check`] (its contents are whatever the memory held).
fn texture(
    device: &ID3D12Device,
    size: [u32; 2],
    format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT,
    flags: D3D12_RESOURCE_FLAGS,
    state: u32,
) -> windows::core::Result<ID3D12Resource> {
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
        Alignment: 0,
        Width: u64::from(size[0]),
        Height: size[1],
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: format,
        SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
        Flags: flags,
    };
    let heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() };
    let mut made: Option<ID3D12Resource> = None;
    // SAFETY: plain texture creation.
    unsafe {
        device.CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, D3D12_RESOURCE_STATES(state as i32), None, &mut made)?
    };
    made.ok_or_else(windows::core::Error::empty)
}

/// The end of the DLSS line for the upscalings recorded with the card's
/// memory past its budget, per frame: nothing while there were none.
fn no_jitter(count: u64, frames: f64) -> String {
    format!("; {:.2} of them with zero jitter", count as f64 / frames)
}

fn past_budget(count: u64, frames: f64) -> String {
    if count == 0 {
        return String::new();
    }
    format!("; {:.2} of them with the card's memory past its budget", count as f64 / frames)
}

/// The last "DLSS per second" numbers, for the menu in the frame: when they were
/// taken, frames rendered by the title and frames shown, each a second. `None`
/// while frame generation is not running.
static RATES: Mutex<Option<(std::time::Instant, f64, f64)>> = Mutex::new(None);

/// How old the numbers may be and still be shown.
const RATES_FRESH: std::time::Duration = std::time::Duration::from_secs(10);

fn note_rates(rates: Option<(f64, f64)>) {
    *lock(&RATES) = rates.map(|(rendered, shown)| (std::time::Instant::now(), rendered, shown));
}

/// Frames rendered and frames shown a second with frame generation running, as
/// the "DLSS per second" line has them; `None` when it is not running, there is
/// no number yet, or the last one is older than ten seconds.
pub(crate) fn rates() -> Option<(f64, f64)> {
    let (at, rendered, shown) = (*lock(&RATES))?;
    (at.elapsed() <= RATES_FRESH).then_some((rendered, shown))
}

/// For the frame-rate line.
pub(crate) fn line(frames: f64) {
    let Some(plan) = PLAN.get() else { return };
    let [done, failed, forwarded, on, off, shown, over_budget, still] =
        [&EVALUATED, &FAILED, &FORWARDED, &FG_ON, &FG_OFF, &FG_SHOWN, &OVER_BUDGET, &NO_JITTER].map(|c| c.swap(0, Relaxed));
    if plan.dlss || forwarded > 0 {
        tracing::info!(
            "DLSS per frame: {:.2} upscalings by DLSS, {:.2} failed, {:.2} left to the title's FidelityFX ({} by DLSS so far){}{}",
            done as f64 / frames,
            failed as f64 / frames,
            forwarded as f64 / frames,
            EVALUATED_ALL.load(Relaxed),
            past_budget(over_budget, frames),
            no_jitter(still, frames)
        );
    }
    // Per second: frames the title rendered and frames frame generation made,
    // the DLSS mode, and DLSS's time on the card.
    static LAST: Mutex<Option<std::time::Instant>> = Mutex::new(None);
    let seconds = {
        let mut last = lock(&LAST);
        let now = std::time::Instant::now();
        let seconds = last.map_or(0.0, |l| now.duration_since(l).as_secs_f64());
        *last = Some(now);
        seconds
    };
    let [gpu_us, timed] = [&GPU_US, &GPU_TIMED].map(|c| c.swap(0, Relaxed));
    if seconds > 0.0 && (plan.dlss || plan.framegen) {
        let fg = FG_READY.load(Relaxed) && SWAP_CHAIN_PROXIED.load(Relaxed);
        let real = if fg { (on + off) as f64 } else { frames };
        let generated = shown.saturating_sub(on) as f64;
        let mode = match (dlss_ready(), dlss_live(), LAST_SL_MODE.load(Relaxed)) {
            (false, _, _) => "not running".to_string(),
            (true, plan::LiveMode::Off, _) => "off (the title's FidelityFX)".to_string(),
            (true, live, u32::MAX) => format!("{} (none recorded yet)", live.text()),
            (true, live, m) => format!("{} (DLSS {})", live.text(), plan::sl_mode_name(m)),
        };
        let gpu = if timed > 0 {
            format!("{:.2} ms on the card per upscaling ({timed} timed)", gpu_us as f64 / 1000.0 / timed as f64)
        } else {
            "no upscaling timed on the card".to_string()
        };
        // For the menu in the frame (`VICTORY_MENU_FRAME=1`): the same two numbers the line below logs,
        // only while that switch is on; nothing is kept without it.
        if crate::host::modmenu::frame::asked() {
            note_rates(fg.then(|| (real / seconds, (real + generated) / seconds)));
        }
        tracing::info!(
            "DLSS per second: {:.1} frames rendered by the title, {:.1} generated by frame generation ({}), {:.1} shown; dlss_mode {mode}; DLSS {gpu}; frame generation's own card time is not reported by Streamline",
            real / seconds,
            generated / seconds,
            if fg { live_text() } else { "not running".to_string() },
            (real + generated) / seconds,
        );
    }
    if plan.framegen {
        tracing::info!(
            "DLSS Frame Generation: {on} presents with it on, {off} off, {shown} frames shown by it (status {:#x}){}",
            FG_STATUS.load(Relaxed),
            if FG_READY.load(Relaxed) && SWAP_CHAIN_PROXIED.load(Relaxed) { "" } else { "; not running (see above)" }
        );
        // Where the time of a frame goes in Streamline's calls.
        let t: Vec<u64> = TIMES.iter().map(|t| t.swap(0, Relaxed)).collect();
        if on + off > 0 {
            let ms = |slot: usize| t[slot] as f64 / 1000.0 / frames;
            tracing::info!(
                "DLSS Frame Generation, time per frame: the presenting thread {:.2} ms before the present call, {:.2} ms in it (the longest {:.1} ms), {:.2} ms after it; of those {:.2} ms in the latency markers and {:.2} ms asking frame generation's state; an upscaling recorded in {:.2} ms ({:.2} ms of it waiting for the lock it shares with the present); the copy of the colour without the interface recorded in {:.3} ms",
                ms(T_BEFORE),
                ms(T_PRESENT),
                t[T_PRESENT_LONGEST] as f64 / 1000.0,
                ms(T_AFTER),
                ms(T_MARKERS),
                ms(T_STATE),
                ms(T_UPSCALE),
                ms(T_UPSCALE_LOCK),
                ms(T_COPY)
            );
        }
        // Every tenth line (about ten seconds): the colour without the
        // interface, where the title draws the interface into the frame.
        static TAG_LINES: AtomicU32 = AtomicU32::new(0);
        if FG_TAGS.iter().any(|c| c.load(Relaxed) != 0) && TAG_LINES.fetch_add(1, Relaxed) % 10 == 9 {
            let [with, without] = [0, 1].map(|i| FG_TAGS[i].swap(0, Relaxed));
            tracing::info!(
                "DLSS Frame Generation, depth and motion vectors, last ten lines: {with} presents tagged with them (constants set), {without} presents with frame generation on and no upscaling (tags cleared)"
            );
        }
        static UI_LINES: AtomicU32 = AtomicU32::new(0);
        if UI_COUNTS.iter().any(|c| c.load(Relaxed) != 0) && UI_LINES.fetch_add(1, Relaxed) % 10 == 9 {
            let [tagged, off, missing, errors, converted, base_size, over_size] = [0, 1, 2, 3, 4, 5, 6].map(|i| UI_COUNTS[i].swap(0, Relaxed));
            tracing::info!(
                "DLSS Frame Generation, two planes ({}), last ten lines: {tagged} presents tagged with base + UI, {off} with UI untagged by choice, {missing} missing the UI tag, {errors} tag errors, {converted} converted planes made; base plane not back-buffer size {base_size}, raw overlay not back-buffer size {over_size}",
                ui_text()
            );
        }
        static LINES: AtomicU32 = AtomicU32::new(0);
        if hudless_wanted() && LINES.fetch_add(1, Relaxed) % 10 == 9 {
            let [copies, tagged, missing, composites, again, others] = [0, 1, 2, 3, 4, 5].map(|i| HUD_COUNTS[i].swap(0, Relaxed));
            tracing::info!(
                "DLSS Frame Generation, colour without the interface, last ten lines: {copies} copies in front of the title's interface composite, {tagged} presents tagged with one, {missing} presents with frame generation on had none; {composites} interface composite draws into a presented texture ({again} after a copy in their list), {others} draws of other pipelines into one"
            );
        }
    }
}

#[cfg(test)]
mod menu_tests {
    use super::*;
    use super::{OUT_OF_VRAM, abi, evaluated, past_budget};

    #[test]
    fn an_upscaling_with_the_card_past_its_budget_is_recorded() {
        // #788: 39 for each of 6,985 upscalings in a row.
        assert_eq!(abi::result_name(OUT_OF_VRAM), "warning: out of VRAM");
        assert_eq!(evaluated(0), Some(false));
        assert_eq!(evaluated(OUT_OF_VRAM), Some(true));
        // Errors: NGX failed, missing input parameter, invalid parameter.
        for code in [15, 20, 25] {
            assert_eq!(evaluated(code), None, "{}", abi::result_name(code));
        }
        assert_eq!(past_budget(0, 15.0), "");
        assert_eq!(past_budget(15, 15.0), "; 1.00 of them with the card's memory past its budget");
    }

    /// The F8 menu's choices parse (off, 2..6, with an x), and the steps of the menu's button
    /// find their place again from what the switch shows.
    #[test]
    fn live_choices_parse_and_step() {
        assert_eq!(parse_live("off"), Ok(0));
        assert_eq!(parse_live("2"), Ok(2));
        assert_eq!(parse_live("4x"), Ok(4));
        assert!(parse_live("1").is_err() && parse_live("7").is_err() && parse_live("fast").is_err());
        for choice in LIVE_CHOICES {
            assert!(parse_live(choice).is_ok(), "{choice}");
        }
        // Not ready (no Streamline in a test): the menu says so and refuses.
        if !framegen_live() {
            assert!(live_text().starts_with("not ready"));
        }
    }
}

#[cfg(test)]
mod ui_tests {
    use super::*;

    #[test]
    fn mv_flags_parse() {
        assert_eq!(mv_flags("jit=1, cam=0,bogus=1,dil=x"), vec![("jit".to_string(), true), ("cam".to_string(), false)]);
        assert!(mv_flags("").is_empty());
    }

    #[test]
    fn ui_modes_parse() {
        assert_eq!(parse_ui("premul"), Ok(UiMode::Premul));
        assert_eq!(parse_ui("straight"), Ok(UiMode::Straight));
        assert_eq!(parse_ui("scaled"), Ok(UiMode::Scaled));
        assert_eq!(parse_ui("off"), Ok(UiMode::Off));
        assert!(parse_ui("alpha").is_err());
        for c in UI_CHOICES {
            assert!(parse_ui(c).is_ok(), "{c}");
        }
        assert_eq!(UI_CHOICES[UiMode::Off as usize], "off");
        assert_eq!(UI_CHOICES[UiMode::Straight as usize], "straight");
    }
}

#[cfg(test)]
mod snapshot_tests {
    use super::*;

    #[test]
    fn submitted_inputs_keep_their_snapshot_until_released() {
        use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_11_0;
        use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_R16G16_FLOAT, DXGI_FORMAT_R32G8X24_TYPELESS};

        let mut device = None;
        // SAFETY: WARP and the out pointer are for this test.
        unsafe {
            let factory: IDXGIFactory4 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0)).unwrap();
            let adapter: IDXGIAdapter = factory.EnumWarpAdapter().unwrap();
            D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_11_0, &mut device).unwrap();
        }
        let device: ID3D12Device = device.unwrap();
        let depth = texture(&device, [64, 64], DXGI_FORMAT_R32G8X24_TYPELESS, D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL, SHADER_READ).unwrap();
        let motion = texture(&device, [64, 64], DXGI_FORMAT_R16G16_FLOAT, D3D12_RESOURCE_FLAG_NONE, SHADER_READ).unwrap();
        let first = fg_snapshot(&device, [&depth, &motion]).unwrap();
        let submitted = Source::Snapshot(first.clone(), 0);
        let original_copy = first.textures[0].as_raw();
        assert_ne!(original_copy, depth.as_raw());
        drop(first);

        let next = fg_snapshot(&device, [&depth, &motion]).unwrap();
        assert_ne!(next.textures[0].as_raw(), original_copy);
        let Source::Snapshot(held, 0) = &submitted else { panic!("the depth's snapshot") };
        assert_eq!(held.textures[0].as_raw(), original_copy);
        drop(submitted);

        let reused = fg_snapshot(&device, [&depth, &motion]).unwrap();
        assert_eq!(reused.textures[0].as_raw(), original_copy);

        // A dropped recording releases its pending snapshot immediately.
        let id = u64::MAX;
        pending().push(Noted {
            id,
            depth: Source::Snapshot(reused.clone(), 0),
            motion: Source::Snapshot(reused, 1),
            camera: plan::Camera {
                jitter: [0.0; 2],
                motion_scale: [1.0; 2],
                render: [64; 2],
                output: [64; 2],
                near: 0.15,
                far: 1000.0,
                fov_y: 1.0,
                reset: false,
                flags: 0,
            },
        });
        let under_recording = fg_snapshot(&device, [&depth, &motion]).unwrap();
        assert_ne!(under_recording.textures[0].as_raw(), original_copy);
        discard_pending(id);
        let reused = fg_snapshot(&device, [&depth, &motion]).unwrap();
        assert_eq!(reused.textures[0].as_raw(), original_copy);

        // A size change cannot release a texture that an earlier Present can
        // still read, even after the CPU drops its last reference to that frame.
        reused.retire_after.store(1, Release);
        let earlier = Arc::downgrade(&reused);
        drop(reused);
        let larger_depth = texture(&device, [128, 64], DXGI_FORMAT_R32G8X24_TYPELESS, D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL, SHADER_READ).unwrap();
        let different = fg_snapshot(&device, [&larger_depth, &motion]).unwrap();
        assert_ne!(different.textures[0].as_raw(), original_copy);
        assert!(earlier.upgrade().is_some());
    }
}

#[cfg(test)]
mod rearm_tests {
    use super::{REARM_TRIES, Stuck, stuck_step};

    const FRESH: Stuck = Stuck { count: 0, tries: 0 };

    /// Frame generation asked for 2 that shows one frame a present for `limit` presents in a
    /// row is switched off and on again once; a present with 2 shown starts the count again.
    #[test]
    fn frame_generation_showing_one_frame_too_long_is_switched_again() {
        let mut was = FRESH;
        for _ in 0..89 {
            let (next, rearm) = stuck_step(was, 2, 1, 90);
            assert!(!rearm);
            was = next;
        }
        assert_eq!(stuck_step(was, 2, 1, 90), (Stuck { count: 0, tries: 1 }, true));
        // A present that shows two frames starts the counts again.
        assert_eq!(stuck_step(Stuck { count: 89, tries: 2 }, 2, 2, 90), (FRESH, false));
        assert_eq!(stuck_step(Stuck { count: 89, tries: 0 }, 4, 3, 90), (FRESH, false));
    }

    /// Off, or the switch off by its setting: never counted.
    #[test]
    fn frame_generation_off_or_unwatched_is_not_counted() {
        assert_eq!(stuck_step(Stuck { count: 89, tries: 0 }, 0, 1, 90), (FRESH, false));
        assert_eq!(stuck_step(Stuck { count: 89, tries: 0 }, 2, 1, 0), (FRESH, false));
        // The first presents after a switch on show one frame: counted, not switched yet.
        assert_eq!(stuck_step(FRESH, 2, 1, 90), (Stuck { count: 1, tries: 0 }, false));
    }

    /// Switches that do not bring the generated frames back (the window without focus) stop
    /// after REARM_TRIES in a row, until a present shows more than one frame again.
    #[test]
    fn switching_that_does_not_help_stops_until_frames_come_back() {
        let mut was = FRESH;
        let mut switches = 0;
        for _ in 0..90 * 10 {
            let (next, rearm) = stuck_step(was, 2, 1, 90);
            switches += u32::from(rearm);
            was = next;
        }
        assert_eq!(switches, REARM_TRIES);
        assert_eq!(was.tries, REARM_TRIES);
        // Generated frames again: the watch starts over and may switch again later.
        let (was, _) = stuck_step(was, 2, 2, 90);
        assert_eq!(was, FRESH);
        let switched = (0..90).any(|_| stuck_step(Stuck { count: 89, ..was }, 2, 1, 90).1);
        assert!(switched);
    }
}
