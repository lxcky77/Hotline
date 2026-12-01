//! What does not need the library: the switches, which DLSS mode a title's
//! render and output sizes call for, the FidelityFX states and flags as the
//! host and Streamline read them, and the camera constants built from what an
//! upscaling names.

use super::abi;

/// `VICTORY_DLSS_MODE`: the render scale asked for (the title's renderer is
/// patched to it, see the app's `native_1440p::prepare_upscaler`), named as
/// DLSS names its modes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Dlaa,
    Quality,
    Balanced,
    Performance,
    UltraPerformance,
}

impl Mode {
    pub fn from_name(name: &str) -> Option<Self> {
        Some(match name.trim().to_ascii_lowercase().as_str() {
            "dlaa" | "native" => Mode::Dlaa,
            "quality" => Mode::Quality,
            "balanced" => Mode::Balanced,
            "performance" => Mode::Performance,
            "ultraperformance" | "ultra-performance" | "ultra_performance" => Mode::UltraPerformance,
            _ => return None,
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            Mode::Dlaa => "dlaa",
            Mode::Quality => "quality",
            Mode::Balanced => "balanced",
            Mode::Performance => "performance",
            Mode::UltraPerformance => "ultraperformance",
        }
    }

    /// The render size over the output size (DLSS's ratios).
    pub fn scale(self) -> f32 {
        match self {
            Mode::Dlaa => 1.0,
            Mode::Quality => 2.0 / 3.0,
            Mode::Balanced => 0.58,
            Mode::Performance => 0.5,
            Mode::UltraPerformance => 1.0 / 3.0,
        }
    }

    /// The FidelityFX quality mode of the same ratio (native AA, quality,
    /// balanced, performance, ultra performance), which the title notes.
    pub fn ffx_mode(self) -> u8 {
        match self {
            Mode::Dlaa => 0,
            Mode::Quality => 1,
            Mode::Balanced => 2,
            Mode::Performance => 3,
            Mode::UltraPerformance => 4,
        }
    }

    /// The `sl::DLSSMode` of the same ratio.
    pub fn sl_mode(self) -> u32 {
        match self {
            Mode::Dlaa => abi::DLSS_DLAA,
            Mode::Quality => abi::DLSS_MAX_QUALITY,
            Mode::Balanced => abi::DLSS_BALANCED,
            Mode::Performance => abi::DLSS_MAX_PERFORMANCE,
            Mode::UltraPerformance => abi::DLSS_ULTRA_PERFORMANCE,
        }
    }

    /// The render size the title makes of `output` at this scale (it
    /// truncates, as the title's own sizing code does).
    pub fn render_size(self, output: [u32; 2]) -> [u32; 2] {
        output.map(|v| (v as f32 * self.scale()) as u32)
    }

    /// The name the live switch `dlss_mode` gives it (one of [`DLSS_MODE_CHOICES`]).
    pub fn live_name(self) -> &'static str {
        match self {
            Mode::UltraPerformance => "ultra_performance",
            other => other.name(),
        }
    }
}

/// How frame generation is asked for at launch (`VICTORY_FRAMEGEN`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FramegenAsk {
    /// Not asked: no DLSS and no `VICTORY_FRAMEGEN=1` (as before).
    Off,
    /// `VICTORY_FRAMEGEN=0`: off, whatever else is on.
    ForcedOff,
    /// `VICTORY_FRAMEGEN=1`.
    Asked,
    /// DLSS is on (`VICTORY_DLSS=1`) and `VICTORY_FRAMEGEN` is unset: frame
    /// generation is made ready where Streamline, the GPU and the driver offer
    /// it (one log line says why where not), but it starts off: it generates
    /// nothing until the live switch `framegen` (F8 menu) turns it on.
    Default,
}

impl FramegenAsk {
    /// Whether frame generation is made ready at launch (loaded, our swap
    /// chain Streamline's proxy), so that the live switch can turn it on.
    pub fn wanted(self) -> bool {
        matches!(self, FramegenAsk::Asked | FramegenAsk::Default)
    }
}

/// Frames shown for each one rendered from the first present on: 0 (ready but
/// off) unless frame generation was asked for with `VICTORY_FRAMEGEN=1`; then
/// `VICTORY_FRAMEGEN_X` (`x`, 2 to 6, 2 unless set; 0 also starts it off).
pub fn framegen_start_times(ask: FramegenAsk, x: Option<&str>) -> u32 {
    if ask != FramegenAsk::Asked {
        return 0;
    }
    x.and_then(|v| v.trim().parse::<u32>().ok()).map_or(2, |n| if n == 0 { 0 } else { n.clamp(2, 6) })
}

/// The launch rule for frame generation: `VICTORY_FRAMEGEN=0` forces it off
/// (not loaded), `=1` asks for it on from the start; unset (or anything
/// else), with DLSS it is made ready but starts off (the live switch turns it
/// on), and without DLSS it is not loaded (as before).
pub fn framegen_ask(framegen: Option<&str>, dlss: bool) -> FramegenAsk {
    match framegen.map(str::trim) {
        Some("0") => FramegenAsk::ForcedOff,
        Some("1") => FramegenAsk::Asked,
        _ if dlss => FramegenAsk::Default,
        _ => FramegenAsk::Off,
    }
}

/// The files of the Streamline folder frame generation needs besides the
/// interposer: its plugin, Reflex and PC latency (its markers), and NGX's
/// frame generation model. Get-DLSS puts all of them there.
pub const FRAMEGEN_FILES: [&str; 4] = ["sl.dlss_g.dll", "sl.reflex.dll", "sl.pcl.dll", "nvngx_dlssg.dll"];

/// Which of [`FRAMEGEN_FILES`] are not in `dir`.
pub fn framegen_files_missing(dir: &std::path::Path) -> Vec<&'static str> {
    FRAMEGEN_FILES.iter().copied().filter(|f| !dir.join(f).is_file()).collect()
}

/// The live switch `dlss_mode`: what DLSS is asked for from the next
/// upscaling on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LiveMode {
    /// As launched: the mode whose optimal size holds the title's render
    /// size ([`pick_mode`]); quality for the Series S scene of 1280x720 in
    /// 1920x1080.
    Auto,
    /// No DLSS: the title's own FidelityFX upscaling runs.
    Off,
    /// This mode, where its render range holds the title's render size.
    Mode(Mode),
}

/// The choices of `dlss_mode`, in the menu's order (`dlaa` is parsed, and
/// refused on Series S).
pub const DLSS_MODE_CHOICES: [&str; 6] = ["auto", "off", "quality", "balanced", "performance", "ultra_performance"];

impl LiveMode {
    /// As its choice reads.
    pub fn text(self) -> &'static str {
        match self {
            LiveMode::Auto => "auto",
            LiveMode::Off => "off",
            LiveMode::Mode(m) => m.live_name(),
        }
    }

    pub fn encode(self) -> u8 {
        match self {
            LiveMode::Auto => 0,
            LiveMode::Off => 1,
            LiveMode::Mode(m) => 2 + m.ffx_mode(),
        }
    }

    pub fn decode(v: u8) -> Self {
        match v {
            1 => LiveMode::Off,
            2 => LiveMode::Mode(Mode::Dlaa),
            3 => LiveMode::Mode(Mode::Quality),
            4 => LiveMode::Mode(Mode::Balanced),
            5 => LiveMode::Mode(Mode::Performance),
            6 => LiveMode::Mode(Mode::UltraPerformance),
            _ => LiveMode::Auto,
        }
    }
}

/// `dlss_mode`'s value: auto (also `launch`), off (also `0`), or a mode name.
pub fn parse_dlss_mode(value: &str) -> Result<LiveMode, String> {
    match value.trim().to_ascii_lowercase().as_str() {
        "auto" | "launch" => Ok(LiveMode::Auto),
        "off" | "0" => Ok(LiveMode::Off),
        other => Mode::from_name(other).map(LiveMode::Mode).ok_or_else(|| {
            format!("dlss_mode: {value:?} is not one of auto, off, quality, balanced, performance, ultra_performance")
        }),
    }
}

/// Why `dlss_mode` refuses `mode` now, if it does. `ready`: DLSS runs in
/// this launch; `series_s`: the console is Series S; `clamped`: a title
/// upscaler context was made smaller than asked (its own FidelityFX cannot
/// run at the size asked); `seen`: the last render and output sizes and, if
/// DLSS answered them, the mode's optimal, minimum and maximum render sizes
/// for that output.
pub fn refuse_dlss_mode(
    mode: LiveMode,
    ready: bool,
    series_s: bool,
    clamped: bool,
    seen: Option<([u32; 2], [u32; 2], Option<[[u32; 2]; 3]>)>,
) -> Option<String> {
    match mode {
        LiveMode::Auto => None,
        _ if !ready => Some(
            "dlss_mode: DLSS does not run in this launch (VICTORY_DLSS=1 and the NVIDIA files from Get-DLSS.cmd)".into(),
        ),
        LiveMode::Off if clamped => Some(
            "dlss_mode: off refused: the title's own FidelityFX cannot run on its upscaler at this output size (a bilinear picture would stand in)".into(),
        ),
        LiveMode::Off => None,
        LiveMode::Mode(Mode::Dlaa) if series_s => Some(
            "dlss_mode: DLAA is refused in Series S mode (it needs the scene at the output's size; the Series S scene is 1280x720 for 1920x1080, and a 1080p scene stops the title at its start)".into(),
        ),
        LiveMode::Mode(m) => match seen {
            Some((render, output, _)) if m == Mode::Dlaa && render != output => {
                Some(format!("dlss_mode: DLAA needs the scene at the output's size ({render:?} for {output:?})"))
            }
            Some((render, output, Some(sizes))) if !range_holds(render, sizes) => Some(format!(
                "dlss_mode: {} does not take the title's {render:?} scene for {output:?} (its render range is {:?} to {:?}); the scene's size is the title's",
                m.live_name(),
                sizes[1],
                sizes[2]
            )),
            _ => None,
        },
    }
}

/// Whether a mode whose optimal, minimum and maximum render sizes are
/// `sizes` takes a `render` scene: inside the range (dynamic resolution),
/// or, where DLSS answered no range (zeros), no larger than the optimal.
pub fn range_holds(render: [u32; 2], [optimal, min, max]: [[u32; 2]; 3]) -> bool {
    if max[0] == 0 || max[1] == 0 {
        return render[0] <= optimal[0] && render[1] <= optimal[1];
    }
    (0..2).all(|i| min[i] <= render[i] && render[i] <= max[i])
}

/// Why the live switch `framegen` refuses `times` frames shown for each one
/// rendered (0 off, 2..6), if it does: `live` frame generation was made
/// ready at launch; `generate_max` the most frames this card and driver
/// generate for one rendered, if frame generation said so yet.
pub fn refuse_framegen(times: u32, live: bool, generate_max: Option<u32>) -> Option<String> {
    if !live {
        return Some(
            "framegen: not ready in this launch (it is made ready, off, with VICTORY_DLSS=1 where supported, or on with VICTORY_FRAMEGEN=1; needs VICTORY_THIN=1 and the NVIDIA files from Get-DLSS.cmd)".into(),
        );
    }
    match generate_max {
        Some(most) if times > 2 && times - 1 > most => Some(format!(
            "framegen: {times}x refused: this card and driver generate at most {} frame(s) for each one rendered ({}x)",
            most,
            most + 1
        )),
        _ => None,
    }
}

/// `VICTORY_DLSS_PRESET=auto`: not a `sl::DLSSPreset` but a promise to name
/// one per the mode actually taken ([`resolve`]).
pub const AUTO: u32 = u32::MAX;

/// `VICTORY_DLSS_PRESET`: the DLSS model for every mode (`sl::DLSSPreset`),
/// or [`AUTO`] to pick it by the mode.
pub fn preset(name: &str) -> Option<u32> {
    Some(match name.trim().to_ascii_lowercase().as_str() {
        "" | "default" => 0,
        "auto" | "recommended" => AUTO,
        "e" => 5,
        "f" => 6,
        "j" => 10,
        "k" => 11,
        "l" => 12,
        "m" => 13,
        _ => return None,
    })
}

/// The model to hand to Streamline for `mode` (`sl::DLSSMode`): `asked`
/// itself, or, for [`AUTO`], what NVIDIA's own recommendation names per
/// mode — `M` for performance, `L` for ultra performance, `K` for the rest.
/// `M` and `L` are the DLSS 4.5 models, whose extra tensor work is free on
/// cards with native FP8 (RTX 40 and later) and is not on the ones before,
/// which is why `default` (what the game ships) is left alone.
pub fn resolve(asked: u32, mode: u32) -> u32 {
    if asked != AUTO {
        return asked;
    }
    match mode {
        abi::DLSS_MAX_PERFORMANCE => 13,
        abi::DLSS_ULTRA_PERFORMANCE => 12,
        _ => 11,
    }
}

/// What the log calls a preset number: the letter the variable takes.
pub fn preset_name(asked: u32) -> &'static str {
    match asked {
        0 => "default",
        5 => "e",
        6 => "f",
        10 => "j",
        11 => "k",
        12 => "l",
        13 => "m",
        AUTO => "auto",
        _ => "?",
    }
}

/// The name of a `sl::DLSSMode`.
pub fn sl_mode_name(mode: u32) -> &'static str {
    match mode {
        abi::DLSS_OFF => "off",
        abi::DLSS_MAX_PERFORMANCE => "performance",
        abi::DLSS_BALANCED => "balanced",
        abi::DLSS_MAX_QUALITY => "quality",
        abi::DLSS_ULTRA_PERFORMANCE => "ultra performance",
        abi::DLSS_ULTRA_QUALITY => "ultra quality",
        abi::DLSS_DLAA => "DLAA",
        _ => "?",
    }
}

/// The DLSS modes tried for a render size, largest render size first.
pub const MODES: [u32; 6] = [
    abi::DLSS_DLAA,
    abi::DLSS_ULTRA_QUALITY,
    abi::DLSS_MAX_QUALITY,
    abi::DLSS_BALANCED,
    abi::DLSS_MAX_PERFORMANCE,
    abi::DLSS_ULTRA_PERFORMANCE,
];

/// The DLSS mode for a title that renders `render` for an output of
/// `output`: of the modes whose optimal render size (`optimal`, from the
/// library) holds `render` (DLSS makes its feature for that size and takes
/// smaller ones as a sub-rectangle), the one with the smallest.
pub fn pick_mode(render: [u32; 2], output: [u32; 2], optimal: impl Fn(u32) -> Option<[u32; 2]>) -> Option<u32> {
    if render[0] == 0 || render[1] == 0 || render[0] > output[0] || render[1] > output[1] {
        return None;
    }
    MODES
        .iter()
        .filter_map(|&mode| optimal(mode).map(|size| (mode, size)))
        .filter(|&(_, size)| size[0] >= render[0] && size[1] >= render[1] && size[0] <= output[0] && size[1] <= output[1])
        .min_by_key(|&(_, size)| u64::from(size[0]) * u64::from(size[1]))
        .map(|(mode, _)| mode)
}

// FidelityFX API upscale flags (`FFX_UPSCALE_ENABLE_*`).
pub const FFX_HIGH_DYNAMIC_RANGE: u32 = 1 << 0;
pub const FFX_DISPLAY_RESOLUTION_MOTION_VECTORS: u32 = 1 << 1;
pub const FFX_MOTION_VECTORS_JITTER_CANCELLATION: u32 = 1 << 2;
pub const FFX_DEPTH_INVERTED: u32 = 1 << 3;
pub const FFX_DEPTH_INFINITE: u32 = 1 << 4;
pub const FFX_AUTO_EXPOSURE: u32 = 1 << 5;

/// A FidelityFX resource state as the host resource state it means (as the
/// PC backend reads it); `None` for generic read and indirect arguments,
/// which a texture DLSS reads cannot be in. (From DexNom's `fidelityfx.rs`.)
pub fn host_state(state: u32) -> Option<u32> {
    Some(match state {
        0x1 | 0x80 => 0,  // common, present
        0x2 => 0x8,       // unordered access
        0x4 => 0x40,      // compute read
        0x8 => 0x80,      // pixel read
        0xc => 0xc0,      // both
        0x10 => 0x800,    // copy source
        0x20 => 0x400,    // copy destination
        0x100 => 0x4,     // render target
        0x200 => 0x10,    // depth write
        _ => return None, // generic read, indirect arguments
    })
}

/// The host state DLSS is told an input is in: the one the title gave, or,
/// where that cannot be a texture's, shader resource.
pub fn input_state(ffx_state: u32) -> u32 {
    host_state(ffx_state).filter(|&s| s != 0x800 && s != 0x400 && s != 0).unwrap_or(0xc0)
}

/// The host state DLSS is told the output is in: the one the title gave if
/// that is unordered access, else unordered access.
pub fn output_state(ffx_state: u32) -> u32 {
    host_state(ffx_state).filter(|&s| s == 0x8).unwrap_or(0x8)
}

/// What an upscaling says of the camera, and of how to read its inputs.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Camera {
    pub jitter: [f32; 2],
    /// Multiplies the motion vectors into render pixels (FidelityFX).
    pub motion_scale: [f32; 2],
    pub render: [u32; 2],
    pub output: [u32; 2],
    pub near: f32,
    pub far: f32,
    pub fov_y: f32,
    pub reset: bool,
    /// The context's creation flags (`FFX_*` above).
    pub flags: u32,
}

impl Camera {
    pub fn depth_inverted(&self) -> bool {
        self.flags & FFX_DEPTH_INVERTED != 0
    }

    pub fn display_motion_vectors(&self) -> bool {
        self.flags & FFX_DISPLAY_RESOLUTION_MOTION_VECTORS != 0
    }

    /// The camera with its nearer plane as the near one. FidelityFX takes
    /// the two distances in either order (its upscaler reads the smaller as
    /// the near plane and lets the inverted-depth flag say which end of the
    /// depth range it is), and the title, whose depth is inverted, names the
    /// far plane first (near 10000, far 0.15 in the first dispatch of
    /// 2026-11-26). Streamline's constants name them as they are.
    pub fn planes_in_order(&self) -> Camera {
        let mut camera = *self;
        if self.near > self.far && self.far > 0.0 {
            (camera.near, camera.far) = (self.far, self.near);
        }
        camera
    }

    /// The size the motion vectors cover.
    pub fn motion_size(&self) -> [u32; 2] {
        if self.display_motion_vectors() { self.output } else { self.render }
    }

    /// Streamline's motion vector scale: it multiplies by the render size
    /// itself before handing the scale to DLSS, which then gets FidelityFX's
    /// scale back.
    pub fn mvec_scale(&self, multiplier: [f32; 2]) -> [f32; 2] {
        let size = self.motion_size();
        [0, 1].map(|i| self.motion_scale[i] * multiplier[i] / size[i].max(1) as f32)
    }

    /// The common constants of a frame. The title names no camera matrices:
    /// the projection is made of the field of view, the aspect and the depth
    /// range it gives; camera motion is in the motion vectors, so the
    /// clip-to-previous-clip matrices stay the identity and the camera stands
    /// at the origin looking down +z.
    pub fn constants(&self, jitter_multiplier: [f32; 2], mvec_multiplier: [f32; 2]) -> abi::Constants {
        let aspect = self.render[0].max(1) as f32 / self.render[1].max(1) as f32;
        let view_to_clip = projection(self.near, self.far, self.fov_y, aspect, self.depth_inverted());
        let clip_to_view = invert(&view_to_clip).unwrap_or(IDENTITY);
        abi::Constants {
            base: abi::BaseStructure::new(abi::CONSTANTS, 2),
            camera_view_to_clip: view_to_clip,
            clip_to_camera_view: clip_to_view,
            clip_to_lens_clip: IDENTITY,
            clip_to_prev_clip: IDENTITY,
            prev_clip_to_clip: IDENTITY,
            jitter_offset: [self.jitter[0] * jitter_multiplier[0], self.jitter[1] * jitter_multiplier[1]],
            mvec_scale: self.mvec_scale(mvec_multiplier),
            camera_pinhole_offset: [0.0, 0.0],
            camera_pos: [0.0, 0.0, 0.0],
            camera_up: [0.0, 1.0, 0.0],
            camera_right: [1.0, 0.0, 0.0],
            camera_fwd: [0.0, 0.0, 1.0],
            camera_near: self.near,
            camera_far: self.far,
            camera_fov: self.fov_y,
            camera_aspect_ratio: aspect,
            motion_vectors_invalid_value: 0.0,
            depth_inverted: abi::boolean(self.depth_inverted()),
            camera_motion_included: abi::TRUE,
            motion_vectors_3d: abi::FALSE,
            reset: abi::boolean(self.reset),
            orthographic_projection: abi::FALSE,
            motion_vectors_dilated: abi::FALSE,
            motion_vectors_jittered: abi::boolean(self.flags & FFX_MOTION_VECTORS_JITTER_CANCELLATION != 0),
            min_relative_linear_depth_object_separation: 40.0,
        }
    }
}

pub const IDENTITY: abi::Float4x4 = [[1.0, 0.0, 0.0, 0.0], [0.0, 1.0, 0.0, 0.0], [0.0, 0.0, 1.0, 0.0], [0.0, 0.0, 0.0, 1.0]];

/// A left-handed perspective projection in Streamline's layout (row vectors,
/// rows as stored): depth 0 at `near` and 1 at `far`, or reversed; a far
/// plane past 1e30 (or not finite) is at infinity. Degenerate inputs give
/// the identity.
pub fn projection(near: f32, far: f32, fov_y: f32, aspect: f32, inverted: bool) -> abi::Float4x4 {
    if !(near > 0.0 && fov_y > 0.0 && fov_y < std::f32::consts::PI && aspect > 0.0) || near.is_nan() {
        return IDENTITY;
    }
    let y = 1.0 / (fov_y * 0.5).tan();
    let x = y / aspect;
    let infinite = !far.is_finite() || far > 1e30 || far <= near;
    let (a, b) = match (infinite, inverted) {
        (false, false) => (far / (far - near), -near * far / (far - near)),
        (false, true) => (near / (near - far), far * near / (far - near)),
        (true, false) => (1.0, -near),
        (true, true) => (0.0, near),
    };
    [[x, 0.0, 0.0, 0.0], [0.0, y, 0.0, 0.0], [0.0, 0.0, a, 1.0], [0.0, 0.0, b, 0.0]]
}

/// A 4x4 inverse by cofactors; `None` if singular.
pub fn invert(m: &abi::Float4x4) -> Option<abi::Float4x4> {
    let a: [f64; 16] = std::array::from_fn(|i| f64::from(m[i / 4][i % 4]));
    let mut inv = [0f64; 16];
    inv[0] = a[5] * a[10] * a[15] - a[5] * a[11] * a[14] - a[9] * a[6] * a[15] + a[9] * a[7] * a[14] + a[13] * a[6] * a[11]
        - a[13] * a[7] * a[10];
    inv[4] = -a[4] * a[10] * a[15] + a[4] * a[11] * a[14] + a[8] * a[6] * a[15] - a[8] * a[7] * a[14] - a[12] * a[6] * a[11]
        + a[12] * a[7] * a[10];
    inv[8] = a[4] * a[9] * a[15] - a[4] * a[11] * a[13] - a[8] * a[5] * a[15] + a[8] * a[7] * a[13] + a[12] * a[5] * a[11]
        - a[12] * a[7] * a[9];
    inv[12] = -a[4] * a[9] * a[14] + a[4] * a[10] * a[13] + a[8] * a[5] * a[14] - a[8] * a[6] * a[13] - a[12] * a[5] * a[10]
        + a[12] * a[6] * a[9];
    inv[1] = -a[1] * a[10] * a[15] + a[1] * a[11] * a[14] + a[9] * a[2] * a[15] - a[9] * a[3] * a[14] - a[13] * a[2] * a[11]
        + a[13] * a[3] * a[10];
    inv[5] = a[0] * a[10] * a[15] - a[0] * a[11] * a[14] - a[8] * a[2] * a[15] + a[8] * a[3] * a[14] + a[12] * a[2] * a[11]
        - a[12] * a[3] * a[10];
    inv[9] = -a[0] * a[9] * a[15] + a[0] * a[11] * a[13] + a[8] * a[1] * a[15] - a[8] * a[3] * a[13] - a[12] * a[1] * a[11]
        + a[12] * a[3] * a[9];
    inv[13] = a[0] * a[9] * a[14] - a[0] * a[10] * a[13] - a[8] * a[1] * a[14] + a[8] * a[2] * a[13] + a[12] * a[1] * a[10]
        - a[12] * a[2] * a[9];
    inv[2] = a[1] * a[6] * a[15] - a[1] * a[7] * a[14] - a[5] * a[2] * a[15] + a[5] * a[3] * a[14] + a[13] * a[2] * a[7]
        - a[13] * a[3] * a[6];
    inv[6] = -a[0] * a[6] * a[15] + a[0] * a[7] * a[14] + a[4] * a[2] * a[15] - a[4] * a[3] * a[14] - a[12] * a[2] * a[7]
        + a[12] * a[3] * a[6];
    inv[10] = a[0] * a[5] * a[15] - a[0] * a[7] * a[13] - a[4] * a[1] * a[15] + a[4] * a[3] * a[13] + a[12] * a[1] * a[7]
        - a[12] * a[3] * a[5];
    inv[14] = -a[0] * a[5] * a[14] + a[0] * a[6] * a[13] + a[4] * a[1] * a[14] - a[4] * a[2] * a[13] - a[12] * a[1] * a[6]
        + a[12] * a[2] * a[5];
    inv[3] = -a[1] * a[6] * a[11] + a[1] * a[7] * a[10] + a[5] * a[2] * a[11] - a[5] * a[3] * a[10] - a[9] * a[2] * a[7]
        + a[9] * a[3] * a[6];
    inv[7] = a[0] * a[6] * a[11] - a[0] * a[7] * a[10] - a[4] * a[2] * a[11] + a[4] * a[3] * a[10] + a[8] * a[2] * a[7]
        - a[8] * a[3] * a[6];
    inv[11] = -a[0] * a[5] * a[11] + a[0] * a[7] * a[9] + a[4] * a[1] * a[11] - a[4] * a[3] * a[9] - a[8] * a[1] * a[7]
        + a[8] * a[3] * a[5];
    inv[15] = a[0] * a[5] * a[10] - a[0] * a[6] * a[9] - a[4] * a[1] * a[10] + a[4] * a[2] * a[9] + a[8] * a[1] * a[6]
        - a[8] * a[2] * a[5];
    let det = a[0] * inv[0] + a[1] * inv[4] + a[2] * inv[8] + a[3] * inv[12];
    if det.abs() < 1e-30 || !det.is_finite() {
        return None;
    }
    Some(std::array::from_fn(|r| std::array::from_fn(|c| (inv[r * 4 + c] / det) as f32)))
}

/// `"x,y"` as two multipliers (`VICTORY_DLSS_JITTER`, `VICTORY_DLSS_MV`):
/// what a run may have to flip; unset or malformed is `[1, 1]`.
pub fn pair(value: Option<&str>) -> [f32; 2] {
    let Some(value) = value else { return [1.0, 1.0] };
    let mut parts = value.split(',').map(|p| p.trim().parse::<f32>());
    match (parts.next(), parts.next(), parts.next()) {
        (Some(Ok(x)), Some(Ok(y)), None) if x.is_finite() && y.is_finite() => [x, y],
        _ => [1.0, 1.0],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// DLSS's optimal render sizes for a 2560x1440 output, as the 310 SDK
    /// reports them (ultra quality has none).
    fn optimal_1440p(mode: u32) -> Option<[u32; 2]> {
        Some(match mode {
            abi::DLSS_DLAA => [2560, 1440],
            abi::DLSS_MAX_QUALITY => [1707, 960],
            abi::DLSS_BALANCED => [1485, 835],
            abi::DLSS_MAX_PERFORMANCE => [1280, 720],
            abi::DLSS_ULTRA_PERFORMANCE => [853, 480],
            _ => return None,
        })
    }

    #[test]
    fn the_title_render_sizes_pick_their_mode() {
        let out = [2560, 1440];
        for (mode, sl) in [
            (Mode::Dlaa, abi::DLSS_DLAA),
            (Mode::Quality, abi::DLSS_MAX_QUALITY),
            (Mode::Balanced, abi::DLSS_BALANCED),
            (Mode::Performance, abi::DLSS_MAX_PERFORMANCE),
            (Mode::UltraPerformance, abi::DLSS_ULTRA_PERFORMANCE),
        ] {
            let render = mode.render_size(out);
            assert_eq!(pick_mode(render, out, optimal_1440p), Some(sl), "{mode:?} {render:?}");
            assert_eq!(mode.sl_mode(), sl);
            assert_eq!(Mode::from_name(mode.name()), Some(mode));
        }
        assert_eq!(Mode::Quality.render_size(out), [1706, 960]);
        assert_eq!(Mode::Balanced.render_size(out), [1484, 835]);
        // Series S: a 1280x720 scene for a 1920x1080 output is quality.
        let s = |mode: u32| optimal_1440p(mode).map(|[w, h]| [w * 3 / 4, h * 3 / 4]);
        assert_eq!(pick_mode([1280, 720], [1920, 1080], s), Some(abi::DLSS_MAX_QUALITY));
        // A size between modes takes the next larger one.
        assert_eq!(pick_mode([1600, 900], out, optimal_1440p), Some(abi::DLSS_MAX_QUALITY));
        // Nothing for a render larger than the output, or empty.
        assert_eq!(pick_mode([2561, 1440], out, optimal_1440p), None);
        assert_eq!(pick_mode([0, 1440], out, optimal_1440p), None);
        assert_eq!(pick_mode([1280, 720], out, |_| None), None);
    }

    #[test]
    fn names_and_presets() {
        assert_eq!(Mode::from_name(" Quality "), Some(Mode::Quality));
        assert_eq!(Mode::from_name("ultra-performance"), Some(Mode::UltraPerformance));
        assert_eq!(Mode::from_name("fast"), None);
        assert_eq!(Mode::Balanced.ffx_mode(), 2);
        assert_eq!(preset("K"), Some(11));
        assert_eq!(preset("default"), Some(0));
        assert_eq!(preset("a"), None);
        // `auto` is not a model: it names one per the mode taken.
        assert_eq!(preset("auto"), Some(AUTO));
        assert_eq!(preset("recommended"), Some(AUTO));
        assert_eq!(resolve(AUTO, abi::DLSS_MAX_PERFORMANCE), 13);
        assert_eq!(resolve(AUTO, abi::DLSS_ULTRA_PERFORMANCE), 12);
        assert_eq!(resolve(AUTO, abi::DLSS_MAX_QUALITY), 11);
        assert_eq!(resolve(AUTO, abi::DLSS_BALANCED), 11);
        assert_eq!(resolve(AUTO, abi::DLSS_DLAA), 11);
        // A named model is handed over as it was, whatever the mode.
        assert_eq!(resolve(12, abi::DLSS_MAX_PERFORMANCE), 12);
        assert_eq!(preset_name(AUTO), "auto");
        assert_eq!(preset_name(11), "k");
        assert_eq!(preset_name(12), "l");
        assert_eq!(preset_name(13), "m");
        assert_eq!(preset_name(0), "default");
        assert_eq!(sl_mode_name(abi::DLSS_DLAA), "DLAA");
    }

    #[test]
    fn states_read_as_the_pc_backend_reads_them() {
        assert_eq!(host_state(0xc), Some(0xc0));
        assert_eq!(host_state(0x2), Some(0x8));
        assert_eq!(host_state(0x200), Some(0x10));
        assert_eq!(host_state(0x14), None);
        // Inputs a texture cannot be read in are read as shader resources.
        assert_eq!(input_state(0x14), 0xc0);
        assert_eq!(input_state(0x10), 0xc0);
        assert_eq!(input_state(0x4), 0x40);
        assert_eq!(input_state(0x200), 0x10);
        assert_eq!(output_state(0x2), 0x8);
        assert_eq!(output_state(0x100), 0x8);
    }

    fn camera(flags: u32) -> Camera {
        Camera {
            jitter: [0.25, -0.5],
            motion_scale: [1706.0, 960.0],
            render: [1706, 960],
            output: [2560, 1440],
            near: 0.1,
            far: 10_000.0,
            fov_y: 1.0,
            reset: true,
            flags,
        }
    }

    #[test]
    fn constants_follow_the_upscaling() {
        let c = camera(FFX_HIGH_DYNAMIC_RANGE | FFX_DEPTH_INVERTED | FFX_AUTO_EXPOSURE).constants([1.0, 1.0], [1.0, 1.0]);
        // Motion vectors in UV space scaled to pixels: Streamline gets them
        // back to [-1, 1].
        assert_eq!(c.mvec_scale, [1.0, 1.0]);
        assert_eq!(c.jitter_offset, [0.25, -0.5]);
        assert_eq!((c.depth_inverted, c.reset, c.camera_motion_included), (abi::TRUE, abi::TRUE, abi::TRUE));
        assert_eq!(c.motion_vectors_jittered, abi::FALSE);
        assert!((c.camera_aspect_ratio - 1706.0 / 960.0).abs() < 1e-6);
        let flipped = camera(0).constants([-1.0, 1.0], [1.0, -2.0]);
        assert_eq!(flipped.jitter_offset, [-0.25, -0.5]);
        assert_eq!(flipped.mvec_scale, [1.0, -2.0]);
        assert_eq!(flipped.depth_inverted, abi::FALSE);
        // Display-resolution motion vectors are scaled by the output size.
        let display = camera(FFX_DISPLAY_RESOLUTION_MOTION_VECTORS);
        assert_eq!(display.motion_size(), [2560, 1440]);
        assert_eq!(display.mvec_scale([1.0, 1.0]), [1706.0 / 2560.0, 960.0 / 1440.0]);
    }

    /// Points at the near and far planes land at the depth the convention
    /// says; the inverse maps clip space back.
    #[test]
    fn projections_place_near_and_far() {
        let depth = |m: &abi::Float4x4, z: f32| {
            let (zc, wc) = (z * m[2][2] + m[3][2], z * m[2][3] + m[3][3]);
            zc / wc
        };
        let standard = projection(0.5, 100.0, 1.2, 16.0 / 9.0, false);
        assert!((depth(&standard, 0.5) - 0.0).abs() < 1e-5);
        assert!((depth(&standard, 100.0) - 1.0).abs() < 1e-5);
        let reversed = projection(0.5, 100.0, 1.2, 16.0 / 9.0, true);
        assert!((depth(&reversed, 0.5) - 1.0).abs() < 1e-5);
        assert!((depth(&reversed, 100.0) - 0.0).abs() < 1e-5);
        let infinite = projection(0.5, f32::MAX, 1.2, 1.0, true);
        assert!((depth(&infinite, 0.5) - 1.0).abs() < 1e-5);
        assert!(depth(&infinite, 1e7) < 1e-6);
        assert_eq!(projection(0.0, 100.0, 1.2, 1.0, false), IDENTITY);
        let inverse = invert(&standard).unwrap();
        let product: abi::Float4x4 =
            std::array::from_fn(|r| std::array::from_fn(|c| (0..4).map(|k| standard[r][k] * inverse[k][c]).sum()));
        for r in 0..4 {
            for c in 0..4 {
                let want = if r == c { 1.0 } else { 0.0 };
                assert!((product[r][c] - want).abs() < 1e-4, "{r} {c} {}", product[r][c]);
            }
        }
        assert_eq!(invert(&[[0.0; 4]; 4]), None);
    }

    /// The title names the far plane first (inverted depth): in order, the
    /// projection puts the nearer plane at depth 1 and the farther at 0; as
    /// named, it took the farther for the near plane of an endless range.
    #[test]
    fn planes_named_far_first_are_put_in_order() {
        let mut named = camera(FFX_DEPTH_INVERTED);
        (named.near, named.far) = (10_000.0, 0.15);
        let ordered = named.planes_in_order();
        assert_eq!((ordered.near, ordered.far), (0.15, 10_000.0));
        assert_eq!(ordered.planes_in_order(), ordered);
        let c = ordered.constants([1.0, 1.0], [1.0, 1.0]);
        assert_eq!((c.camera_near, c.camera_far), (0.15, 10_000.0));
        let depth = |z: f32| {
            let m = &c.camera_view_to_clip;
            (z * m[2][2] + m[3][2]) / (z * m[2][3] + m[3][3])
        };
        assert!((depth(0.15) - 1.0).abs() < 1e-5 && depth(10_000.0).abs() < 1e-5);
        // As named: an endless range from 10000 on.
        let wrong = named.constants([1.0, 1.0], [1.0, 1.0]);
        assert_eq!(wrong.camera_view_to_clip[3][2], 10_000.0);
        // An endless far plane, or a plane at 0, is left alone.
        let mut endless = camera(FFX_DEPTH_INVERTED);
        (endless.near, endless.far) = (0.15, f32::MAX);
        assert_eq!(endless.planes_in_order(), endless);
        (endless.near, endless.far) = (0.15, 0.0);
        assert_eq!(endless.planes_in_order(), endless);
    }

    /// Frame generation at launch: off by default (with DLSS it is made
    /// ready but generates nothing until the live switch turns it on),
    /// `VICTORY_FRAMEGEN=1` starts it on (2x unless `VICTORY_FRAMEGEN_X`),
    /// `0` does not load it.
    #[test]
    fn frame_generation_is_off_by_default_and_on_with_1() {
        // Unset, with DLSS: ready (the F8 switch can turn it on) but off.
        let default = framegen_ask(None, true);
        assert_eq!(default, FramegenAsk::Default);
        assert!(default.wanted(), "ready at launch, so the live switch works");
        assert_eq!(framegen_start_times(default, None), 0, "off by default");
        assert_eq!(framegen_start_times(default, Some("2")), 0, "FRAMEGEN_X alone does not turn it on");
        // Unset, without DLSS: not loaded, nothing generated.
        assert_eq!(framegen_start_times(framegen_ask(None, false), None), 0);
        // =1: on from the first present, 2x unless FRAMEGEN_X says otherwise.
        for dlss in [true, false] {
            let asked = framegen_ask(Some("1"), dlss);
            assert_eq!(asked, FramegenAsk::Asked);
            assert_eq!(framegen_start_times(asked, None), 2, "=1 turns it on (2x)");
            assert_eq!(framegen_start_times(asked, Some(" 3 ")), 3);
            assert_eq!(framegen_start_times(asked, Some("9")), 6);
            assert_eq!(framegen_start_times(asked, Some("1")), 2);
            assert_eq!(framegen_start_times(asked, Some("0")), 0, "=1 with FRAMEGEN_X=0: ready, off");
            assert_eq!(framegen_start_times(asked, Some("x")), 2);
        }
        // =0: forced off, not loaded.
        assert_eq!(framegen_start_times(framegen_ask(Some("0"), true), None), 0);
        assert!(!framegen_ask(Some("0"), true).wanted());
    }

    /// The launch rule: `0` forces it off, `1` asks for it, unset with DLSS
    /// makes it ready, and a launch without DLSS is as before.
    #[test]
    fn frame_generation_is_ready_with_dlss_only() {
        assert_eq!(framegen_ask(None, true), FramegenAsk::Default);
        assert_eq!(framegen_ask(Some("0"), true), FramegenAsk::ForcedOff);
        assert_eq!(framegen_ask(Some(" 0 "), true), FramegenAsk::ForcedOff);
        assert_eq!(framegen_ask(Some("1"), true), FramegenAsk::Asked);
        assert_eq!(framegen_ask(None, false), FramegenAsk::Off);
        assert_eq!(framegen_ask(Some("1"), false), FramegenAsk::Asked);
        assert_eq!(framegen_ask(Some("0"), false), FramegenAsk::ForcedOff);
        // Anything else is as unset.
        assert_eq!(framegen_ask(Some("yes"), false), FramegenAsk::Off);
        assert_eq!(framegen_ask(Some(""), true), FramegenAsk::Default);
        assert!(FramegenAsk::Default.wanted() && FramegenAsk::Asked.wanted());
        assert!(!FramegenAsk::Off.wanted() && !FramegenAsk::ForcedOff.wanted());
        // A folder without the files: all of them named.
        let none = std::path::Path::new(r"Z:\no such folder\for victory tests");
        assert_eq!(framegen_files_missing(none), FRAMEGEN_FILES.to_vec());
    }

    #[test]
    fn dlss_mode_choices_parse_and_round_trip() {
        assert_eq!(parse_dlss_mode("auto"), Ok(LiveMode::Auto));
        assert_eq!(parse_dlss_mode("launch"), Ok(LiveMode::Auto));
        assert_eq!(parse_dlss_mode(" OFF "), Ok(LiveMode::Off));
        assert_eq!(parse_dlss_mode("ultra_performance"), Ok(LiveMode::Mode(Mode::UltraPerformance)));
        assert_eq!(parse_dlss_mode("dlaa"), Ok(LiveMode::Mode(Mode::Dlaa)));
        assert!(parse_dlss_mode("fast").is_err() && parse_dlss_mode("").is_err());
        for c in DLSS_MODE_CHOICES {
            let m = parse_dlss_mode(c).unwrap();
            assert_eq!(LiveMode::decode(m.encode()), m, "{c}");
            assert_eq!(m.text(), c);
            if let LiveMode::Mode(mode) = m {
                assert_eq!(mode.live_name(), c);
            }
        }
        assert_eq!(LiveMode::decode(LiveMode::Mode(Mode::Dlaa).encode()), LiveMode::Mode(Mode::Dlaa));
        assert_eq!(LiveMode::decode(200), LiveMode::Auto);
    }

    #[test]
    fn dlss_mode_refusals() {
        let q = LiveMode::Mode(Mode::Quality);
        let dlaa = LiveMode::Mode(Mode::Dlaa);
        // Auto is always taken; nothing else without DLSS running.
        assert_eq!(refuse_dlss_mode(LiveMode::Auto, false, true, true, None), None);
        assert!(refuse_dlss_mode(q, false, true, false, None).unwrap().contains("does not run"));
        assert!(refuse_dlss_mode(LiveMode::Off, false, true, false, None).is_some());
        // DLAA: never on Series S; elsewhere only with the scene at the output's size.
        assert!(refuse_dlss_mode(dlaa, true, true, false, None).unwrap().contains("Series S"));
        assert!(refuse_dlss_mode(dlaa, true, false, false, Some(([1280, 720], [1920, 1080], None))).is_some());
        assert_eq!(refuse_dlss_mode(dlaa, true, false, false, Some(([2560, 1440], [2560, 1440], None))), None);
        // Off: not where the title's context was made smaller than asked.
        assert_eq!(refuse_dlss_mode(LiveMode::Off, true, true, false, None), None);
        assert!(refuse_dlss_mode(LiveMode::Off, true, true, true, None).is_some());
        // A mode whose range does not hold the scene is refused; unknown range: taken.
        let perf = LiveMode::Mode(Mode::Performance);
        let narrow = [[960, 540], [640, 360], [960, 540]];
        let wide = [[960, 540], [640, 360], [1920, 1080]];
        let seen = |sizes| Some(([1280, 720], [1920, 1080], Some(sizes)));
        assert!(refuse_dlss_mode(perf, true, true, false, seen(narrow)).unwrap().contains("performance"));
        assert_eq!(refuse_dlss_mode(perf, true, true, false, seen(wide)), None);
        assert_eq!(refuse_dlss_mode(perf, true, true, false, Some(([1280, 720], [1920, 1080], None))), None);
        assert_eq!(refuse_dlss_mode(q, true, true, false, None), None);
    }

    #[test]
    fn render_ranges() {
        assert!(range_holds([1280, 720], [[1280, 720], [640, 360], [1920, 1080]]));
        assert!(!range_holds([1280, 720], [[960, 540], [640, 360], [960, 540]]));
        assert!(!range_holds([600, 720], [[1280, 720], [640, 360], [1920, 1080]]));
        // No range answered: the optimal size is the most.
        assert!(range_holds([1280, 720], [[1280, 720], [0, 0], [0, 0]]));
        assert!(!range_holds([1280, 720], [[960, 540], [0, 0], [0, 0]]));
    }

    #[test]
    fn framegen_refusals() {
        assert!(refuse_framegen(2, false, None).unwrap().contains("not ready"));
        assert!(refuse_framegen(0, false, Some(3)).is_some());
        assert_eq!(refuse_framegen(0, true, None), None);
        assert_eq!(refuse_framegen(2, true, Some(1)), None);
        // 3x and 4x only where the card and driver generate that many.
        assert!(refuse_framegen(3, true, Some(1)).unwrap().contains("at most 1"));
        assert!(refuse_framegen(4, true, Some(2)).is_some());
        assert_eq!(refuse_framegen(4, true, Some(3)), None);
        assert_eq!(refuse_framegen(3, true, Some(5)), None);
        // Not known yet (frame generation not asked its state): taken, the present caps it.
        assert_eq!(refuse_framegen(4, true, None), None);
    }

    #[test]
    fn multiplier_pairs() {
        assert_eq!(pair(None), [1.0, 1.0]);
        assert_eq!(pair(Some("-1, 1")), [-1.0, 1.0]);
        assert_eq!(pair(Some("1")), [1.0, 1.0]);
        assert_eq!(pair(Some("1,2,3")), [1.0, 1.0]);
        assert_eq!(pair(Some("x,1")), [1.0, 1.0]);
    }
}
