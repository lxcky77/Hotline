//! Pipeline states. Both descriptions start as on PC: the root signature,
//! then the shader stages (five for graphics, one for compute); streams
//! carry the rest of the graphics state as subobjects of the standard
//! types.
//!
//! Host pipelines are made on a pipeline's first draw, not at creation:
//! The title creates some 60,000 pipelines in its first 20
//! seconds and draws with a few dozen (decision 0007, step 3). Shader
//! containers are shared by content hash and translated once, on first
//! use (decision 0003).
//!
//! shortcut: only vertex plus pixel pipelines from streams and compute
//! pipelines get host pipelines; mesh, tessellation and geometry stages,
//! and the plain graphics description, keep their containers only. The 32-byte
//! packet after the header stays zero: titles only copy it inline, which
//! our null command-list limits keep from running. `VICTORY_PIPELINE_PACKET=1`
//! fills it as the console does where known, and answers 0x58/0x60 by the
//! the console's slot order ([`contract`]).
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::collections::HashMap;
use std::mem::offset_of;
use std::sync::{Arc, Mutex, OnceLock};

use crate::object::{self, E_INVALIDARG, HRESULT, Iid, Object, PIPELINE, Table, This, guid};
use crate::resource::PAGEABLE_IIDS;

const PIPELINE_IIDS: [Iid; 4] = [
    guid(
        0x765a30f3,
        0xf624,
        0x4c6f,
        [0xa8, 0x28, 0xac, 0xe9, 0x48, 0x62, 0x24, 0x45],
    ),
    PAGEABLE_IIDS[0],
    PAGEABLE_IIDS[1],
    PAGEABLE_IIDS[2],
];

#[repr(C)]
pub(crate) struct Bytecode {
    code: *const u8,
    size: usize,
}

#[repr(C)]
pub(crate) struct GraphicsHead {
    root: This,
    /// Vertex, pixel, domain, hull, geometry.
    stages: [Bytecode; 5],
}

#[repr(C)]
pub(crate) struct ComputeHead {
    root: This,
    stage: Bytecode,
}

/// A shader container a title passed, shared by every pipeline with the
/// same bytes.
pub(crate) struct Shader {
    pub(crate) stage: &'static str,
    /// The first 8 bytes of its BLAKE3, as logged.
    pub(crate) hash: String,
    /// Its full BLAKE3.
    pub(crate) full_hash: [u8; 32],
    /// The bytes of the container as the title gave it.
    pub(crate) container_len: usize,
    /// The container; empty once it is let go after its translation
    /// ([`mem_trim`]).
    container: Mutex<Vec<u8>>,
    /// Its part in the stand-in for the indirect light.
    #[cfg(windows)]
    pub(crate) ambient: Option<crate::ambient::Role>,
    /// A compute shader of the ray-tracing structure builder ([`of_builder`]):
    /// asked of the container on first need, as before, or when it is first
    /// seen under [`mem_trim`] (the container may be gone later).
    #[cfg(windows)]
    builder: OnceLock<bool>,
    /// A compute shader whose container names `CS_RaytracingResolve`.
    #[cfg(windows)]
    pub(crate) is_rt_resolve: bool,
    /// A compute shader whose container names `CS_ScreenProbes_ActivateRays`.
    #[cfg(windows)]
    pub(crate) is_activate_rays: bool,
    #[cfg(windows)]
    translated: OnceLock<Option<Translated>>,
    /// A pixel shader translated for draws under the console's sample mask
    /// ([`Shader::masked`]).
    #[cfg(windows)]
    masked: bool,
    #[cfg(windows)]
    masked_twin: OnceLock<Arc<Shader>>,
    /// What its console programs say about the pipeline object
    /// ([`contract::facts`]); asked when first seen with
    /// `VICTORY_PIPELINE_PACKET` on (the container may be let go later).
    console: OnceLock<Option<contract::Facts>>,
}

impl std::fmt::Debug for Shader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} {}", self.stage, self.hash)
    }
}

/// Every container seen, by full content hash.
static SHADERS: Mutex<Option<HashMap<[u8; 32], Arc<Shader>>>> = Mutex::new(None);

/// For the memory lines: containers kept and the bytes of those still in
/// memory, translations kept and the bytes of their host code.
static KEPT: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// What the shader table and the pipeline library keep in memory:
/// containers and their bytes, translations and their bytes, the bytes of
/// the library's file (kept whole while the library lives) and what its
/// last save wrote.
#[cfg(windows)]
#[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
pub(crate) fn kept() -> [u64; 7] {
    use std::sync::atomic::Ordering::Relaxed;
    [
        KEPT[0].load(Relaxed),
        KEPT[1].load(Relaxed),
        KEPT[2].load(Relaxed),
        KEPT[3].load(Relaxed),
        library::BLOB.load(Relaxed),
        library::SAVED.load(Relaxed),
        library::TRIMMED_BYTES.load(Relaxed),
    ]
}

/// `VICTORY_MEM_TRIM=1`: a shader's container is let go once it is
/// translated (unless `VICTORY_PIPELINE_BOOK=1` writes it out later, or
/// `VICTORY_PICKED_WRITES` reads its programs once more), and the other
/// host-memory trims after HumanlyDev/HUMAN PR #7 (host lists' maps, the
/// snapshot pool under pressure, idle exact view copies). Off by default:
/// everything is kept, as before. What later steps ask of the container
/// (the builder's spills, the resolve's and the ray activation's names) is
/// asked when it is first seen, in both modes.
pub(crate) fn mem_trim() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("VICTORY_MEM_TRIM").is_ok_and(|v| v.trim() == "1"))
}

#[cfg(windows)]
fn names(bytes: &[u8], name: &[u8]) -> bool {
    !name.is_empty() && bytes.windows(name.len()).any(|w| w == name)
}

/// Whether a compute container's programs spill ([`of_builder`]).
#[cfg(windows)]
fn spills(bytes: &[u8]) -> bool {
    use victory_shader::{Container, FourCC};
    let Ok(c) = Container::parse(bytes) else {
        return false;
    };
    c.part(FourCC::DXIL)
        .and_then(|part| victory_shader::native_programs(part.data).ok())
        .is_some_and(|programs| programs.iter().any(victory_shader::spill::is_spilled))
}

/// The shared container for `bytes`.
fn shader(stage: &'static str, bytes: &[u8]) -> Arc<Shader> {
    let full = blake3::hash(bytes);
    let mut shaders = SHADERS.lock().unwrap_or_else(|e| e.into_inner());
    shaders
        .get_or_insert_with(HashMap::new)
        .entry(*full.as_bytes())
        .or_insert_with(|| {
            KEPT[0].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            KEPT[1].fetch_add(bytes.len() as u64, std::sync::atomic::Ordering::Relaxed);
            #[cfg(feature = "diagnostics")]
            crate::deser::note_created(bytes);
            #[cfg(windows)]
            let compute = stage == "compute";
            let level = contract::level();
            let console = if level >= 2 || level == 1 && stage == "compute" {
                OnceLock::from(contract::facts(bytes))
            } else {
                OnceLock::new()
            };
            Arc::new(Shader {
                stage,
                hash: full.to_hex()[..16].to_owned(),
                full_hash: *full.as_bytes(),
                container_len: bytes.len(),
                container: Mutex::new(bytes.to_vec()),
                #[cfg(windows)]
                ambient: compute.then(|| crate::ambient::role(bytes)).flatten(),
                #[cfg(windows)]
                builder: if compute && !mem_trim() { OnceLock::new() } else { OnceLock::from(compute && spills(bytes)) },
                #[cfg(windows)]
                is_rt_resolve: compute && names(bytes, b"CS_RaytracingResolve"),
                #[cfg(windows)]
                is_activate_rays: compute && names(bytes, b"CS_ScreenProbes_ActivateRays"),
                #[cfg(windows)]
                translated: OnceLock::new(),
                #[cfg(windows)]
                masked: false,
                #[cfg(windows)]
                masked_twin: OnceLock::new(),
                console,
            })
        })
        .clone()
}

impl Shader {
    /// Whether this is a compute shader of the ray-tracing structure builder.
    #[cfg(windows)]
    pub(crate) fn is_builder(&self) -> bool {
        *self.builder.get_or_init(|| {
            self.stage == "compute" && spills(&self.container.lock().unwrap_or_else(|e| e.into_inner()))
        })
    }

    /// What its console programs say about the pipeline object; `None` when
    /// the container holds none, or was let go before this was asked.
    pub(crate) fn console_facts(&self) -> Option<contract::Facts> {
        *self.console.get_or_init(|| contract::facts(&self.container.lock().unwrap_or_else(|e| e.into_inner())))
    }

    /// A copy of the container's bytes (empty once let go).
    pub(crate) fn container_bytes(&self) -> Vec<u8> {
        self.container.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Lets the container go ([`mem_trim`]); a second time: nothing.
    pub(crate) fn release_container(&self) {
        let freed = std::mem::take(&mut *self.container.lock().unwrap_or_else(|e| e.into_inner()));
        if !freed.is_empty() {
            KEPT[1].fetch_sub(freed.len() as u64, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

/// A translated shader and the console resources its code reads.
#[cfg(windows)]
pub(crate) struct Translated {
    pub(crate) host: victory_shader::emit::HostShader,
    /// A compute program's threads in a group.
    pub(crate) threads: Option<[u32; 3]>,
    pub(crate) used: Vec<victory_shader::UsedResource>,
    pub(crate) tables: crate::draw::TablePlan,
    /// Whether the shader's code can store to buffer memory ([`stores`]);
    /// true when its code is not known.
    pub(crate) stores: bool,
    /// Whether it can store through raw addresses ([`stores_by_address`]).
    pub(crate) stores_by_address: bool,
    /// Whether it stores through a view it picks from the heap by an index,
    /// once asked (`crate::picked`).
    pub(crate) picks: std::sync::atomic::AtomicU8,
}

#[cfg(windows)]
impl Shader {
    /// The translation, made on first use; a shader that does not
    /// translate is logged once.
    pub(crate) fn translated(&self) -> Option<&Translated> {
        self.translated
            .get_or_init(|| {
                let began = std::time::Instant::now();
                let done = {
                    let container = self.container.lock().unwrap_or_else(|e| e.into_inner());
                    let done = translate(&container, self.masked);
                    #[cfg(feature = "diagnostics")]
                    if done.is_ok() {
                        crate::deser::note_translated(&container);
                    }
                    make::note_stage(make::Stage::Translate, began.elapsed());
                    // `VICTORY_SHADER_SAVE=<dir>`: each shader as the title gave it (`.cdxil`) and as
                    // translated (`.dxil`), by the hash crash reports name it with.
                    // `VICTORY_SHADER_SAVE_ONLY=<hash>,...`: only those it names ([`save_named`]).
                    if let Some(dir) = std::env::var_os("VICTORY_SHADER_SAVE")
                        && save_named(std::env::var_os("VICTORY_SHADER_SAVE_ONLY").as_deref(), &self.hash)
                    {
                        let dir = std::path::PathBuf::from(dir);
                        let _ = std::fs::create_dir_all(&dir);
                        let stem = format!("{}.{}", self.hash, self.stage);
                        let _ = std::fs::write(dir.join(format!("{stem}.cdxil")), &*container);
                        if let Ok(t) = &done {
                            let _ = std::fs::write(dir.join(format!("{stem}.dxil")), &t.host.dxil);
                        }
                    }
                    done
                };
                if mem_trim() && !known::on() && !crate::picked::on() {
                    self.release_container();
                }
                if let Ok(t) = &done {
                    KEPT[2].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    KEPT[3].fetch_add(t.host.dxil.len() as u64, std::sync::atomic::Ordering::Relaxed);
                }
                match &done {
                    Ok(t) => tracing::info!(
                        stage = self.stage,
                        hash = %self.hash,
                        user_data = t.host.user_data.len(),
                        samplers = t.host.samplers.len(),
                        "shader translated"
                    ),
                    Err(e) => tracing::warn!(
                        stage = self.stage,
                        hash = %self.hash,
                        error = %e,
                        "shader does not translate; its pipelines' draws are dropped"
                    ),
                }
                done.ok()
            })
            .as_ref()
    }
}

#[cfg(windows)]
impl Shader {
    /// This pixel shader as translated for draws under the console's sample
    /// mask (`victory_shader::emit::with_pixel_mask`): another shader to
    /// pipelines and the pipeline library (its hash ends in "-mask").
    pub(crate) fn masked(&self) -> Arc<Shader> {
        self.masked_twin
            .get_or_init(|| {
                Arc::new(Shader {
                    stage: self.stage,
                    hash: format!("{}-mask", self.hash),
                    full_hash: self.full_hash,
                    container_len: self.container_len,
                    container: Mutex::new(self.container_bytes()),
                    ambient: None,
                    builder: OnceLock::from(false),
                    is_rt_resolve: false,
                    is_activate_rays: false,
                    translated: OnceLock::new(),
                    masked: true,
                    masked_twin: OnceLock::new(),
                    // (Only what was already asked: nothing is read here.)
                    console: self.console.get().copied().map_or_else(OnceLock::new, OnceLock::from),
                })
            })
            .clone()
    }

    /// The console programs of the container; `None` if they are not known.
    pub(crate) fn programs(&self) -> Option<Vec<victory_shader::NativeProgram>> {
        use victory_shader::{Container, FourCC};
        let container = self.container.lock().unwrap_or_else(|e| e.into_inner());
        let c = Container::parse(&container).ok()?;
        let part = c.part(FourCC::DXIL).or(c.part(FourCC::ACCC))?;
        victory_shader::native_programs(part.data).ok()
    }
}

#[cfg(windows)]
fn translate(container: &[u8], masked: bool) -> Result<Translated, String> {
    use victory_shader::{Container, FourCC, HwStage};
    // The translation depends on it (a view index past a capped heap).
    crate::descriptor::host::probe_view_limit();
    let c = Container::parse(container).map_err(|e| e.to_string())?;
    let programs = match c.part(FourCC::DXIL).or(c.part(FourCC::ACCC)) {
        Some(part) => victory_shader::native_programs(part.data).map_err(|e| e.to_string())?,
        None => Vec::new(),
    };
    let host = if masked {
        crate::shader_cache::host_shader_masked(container)?
    } else {
        crate::shader_cache::host_shader(container)?
    };
    let stores = programs.is_empty() || programs.iter().any(stores);
    let threads = programs.iter().find_map(|p| match &p.io {
        victory_shader::native::StageIo::Cs(cs) if cs.threads.iter().all(|&n| n > 0) => Some(cs.threads),
        _ => None,
    });
    let stores_by_address = programs.is_empty() || programs.iter().any(stores_by_address);
    let used = programs
        .into_iter()
        .find(|p| {
            matches!(
                p.stage,
                HwStage::Vs | HwStage::Ps | HwStage::Ms | HwStage::Cs
            )
        })
        .map(|p| p.used)
        .unwrap_or_default();
    let tables = crate::draw::TablePlan::new(&used, &host.root_indexed_views);
    crate::hwrt::note_program(container, &host.ray_queries);
    Ok(Translated {
        host,
        threads,
        used,
        tables,
        stores,
        stores_by_address,
        picks: Default::default(),
    })
}

/// The compute pipelines of the console's ray-tracing structure builder
/// (`XboxBvhBuilder.dll`; its programs are the ones with a spilled
/// user-data table) run **all or none**. Its stages feed each other
/// through memory: a stage that runs on what a dropped stage never wrote
/// computes its store offsets from garbage. The structures lie in plain
/// title memory, between the title's own objects, and a root view has no
/// size, so those stores land on the neighbours (run 98, with 14 of 35
/// stages translated: the title died within a second of the first builder
/// submission, on pointers that had become bounding-box bit patterns).
///
/// So a builder dispatch runs only while every builder pipeline the title
/// has created has a host pipeline; the first builder dispatch makes them
/// all on the spot instead of over the next frames (a stage "still being
/// made" would be a dropped stage). While one cannot be made the builder
/// is off; it is looked at again when the title creates another. A stage
/// that could not be bound stops the stages after it for the rest of that
/// frame and the next ([`builder_rests`]); it turned the builder off for the
/// rest of the run at first.
///
/// shortcut: and only with `VICTORY_BVH_BUILDER=1`, until a run has shown
/// the whole builder and the host side of title memory by address
/// (`memory.rs`) working on a card; nothing reads the structures before
/// the programs that walk them translate.
#[cfg(windows)]
struct Builder {
    pipelines: Vec<Arc<make::Pending>>,
    /// Every one of `pipelines` has a host pipeline.
    whole: bool,
    /// One could not be made, of so many (0: none).
    off: usize,
    /// No stage runs before this frame.
    rests: u64,
}

#[cfg(windows)]
static BUILDER: Mutex<Builder> = Mutex::new(Builder {
    pipelines: Vec::new(),
    whole: false,
    off: 0,
    rests: 0,
});

/// The builder has run whole ([`Builder`]): read at every bind of a
/// program that walks the structures ([`structures_walked`]), without the
/// builder's lock.
#[cfg(windows)]
static BUILT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// `VICTORY_BVH_NO_HIT` as the launch asks it (`no_hit`) and
/// `VICTORY_BVH_BUILDER`: on with `=1`, off with anything else; unset, on
/// only with the builder asked for.
pub(crate) fn parse_no_hit(no_hit: Option<&std::ffi::OsStr>, builder: Option<&std::ffi::OsStr>) -> bool {
    match no_hit {
        Some(v) => v == "1",
        None => builder.is_some_and(|v| v == "1"),
    }
}

/// [`structures_walked`]'s no-hit rule now: 0 not read yet, 1 off, 2 on.
/// The mod menu and the control port change it while the title runs
/// ([`set_no_hit`]); the host word is computed at every bind, so a change
/// acts at the next draw or dispatch, with no translation again.
#[cfg(windows)]
static NO_HIT: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

victory_core::launch_var!("VICTORY_BVH_BUILDER", "0", "The ray-tracing structure builder runs (1); also makes bvh_no_hit start on");

/// Whether node tests answer no hit until the builder has run whole: the
/// launch's [`parse_no_hit`] until [`set_no_hit`] changes it.
#[cfg(windows)]
pub(crate) fn no_hit() -> bool {
    use std::sync::atomic::Ordering::Relaxed;
    match NO_HIT.load(Relaxed) {
        1 => false,
        2 => true,
        _ => {
            let on = parse_no_hit(
                std::env::var_os("VICTORY_BVH_NO_HIT").as_deref(),
                std::env::var_os("VICTORY_BVH_BUILDER").as_deref(),
            );
            // A change made meanwhile stays.
            match NO_HIT.compare_exchange(0, 1 + u8::from(on), Relaxed, Relaxed) {
                Ok(_) => {
                    if on {
                        tracing::info!("ray node tests answer no hit until the structure builder has run whole (VICTORY_BVH_NO_HIT)");
                    }
                    on
                }
                Err(now) => now == 2,
            }
        }
    }
}

/// [`no_hit`] from now on (the mod menu's `bvh_no_hit`).
#[cfg(windows)]
pub(crate) fn set_no_hit(on: bool) {
    NO_HIT.store(1 + u8::from(on), std::sync::atomic::Ordering::Relaxed);
}

/// `CS_ShadowRenderTiledCascadesAlphaCBPPPC`, the alpha cascade refinement of
/// the tiled shadow mask, by the hash the log names it by. Run (fedad73b's
/// split form), it takes the 16-px stair steps off the shadow edges; mod4's
/// cold-cache run showed dark 16x16 tile blocks around characters with it.
pub(crate) const CASCADE_ALPHA: &str = "f133e35efed2a48a";

/// `VICTORY_CASCADE_ALPHA_SKIP`: `1` skips [`CASCADE_ALPHA`]'s dispatches
/// (as `VICTORY_DENY_PIPELINES` would, but changeable while the title runs);
/// anything else or unset runs them.
pub(crate) fn parse_cascade_alpha_skip(value: Option<&std::ffi::OsStr>) -> bool {
    value.is_some_and(|v| v == "1")
}

/// [`cascade_alpha_skipped`]: 0 not read yet, 1 run, 2 skip.
static CASCADE_ALPHA_SKIP: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);
/// Dispatches of [`CASCADE_ALPHA`] skipped since the start.
pub(crate) static CASCADE_ALPHA_SKIPPED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Whether [`CASCADE_ALPHA`]'s dispatches are skipped now: the launch's
/// [`parse_cascade_alpha_skip`] until [`set_cascade_alpha_skipped`] changes
/// it (the mod menu's and the control port's `cascade_alpha`). A skipped
/// dispatch records nothing at all: no bind, no argument clamp, no X doubled;
/// the mask it would refine stays as the tiled pass left it. Safe at any
/// moment: each dispatch looks once, before anything is recorded.
pub(crate) fn cascade_alpha_skipped() -> bool {
    use std::sync::atomic::Ordering::Relaxed;
    match CASCADE_ALPHA_SKIP.load(Relaxed) {
        1 => false,
        2 => true,
        _ => {
            let on = parse_cascade_alpha_skip(std::env::var_os("VICTORY_CASCADE_ALPHA_SKIP").as_deref());
            // A change made meanwhile stays.
            match CASCADE_ALPHA_SKIP.compare_exchange(0, 1 + u8::from(on), Relaxed, Relaxed) {
                Ok(_) => on,
                Err(now) => now == 2,
            }
        }
    }
}

/// [`cascade_alpha_skipped`] from now on.
pub(crate) fn set_cascade_alpha_skipped(on: bool) {
    CASCADE_ALPHA_SKIP.store(1 + u8::from(on), std::sync::atomic::Ordering::Relaxed);
}

/// Whether a dispatch of `p` is to be skipped now ([`cascade_alpha_skipped`]);
/// counted in [`CASCADE_ALPHA_SKIPPED`] when it is.
#[cfg(windows)]
pub(crate) fn skips_dispatch(p: &host::HostPipeline) -> bool {
    let skip = cascade_alpha_skipped() && is_cascade_alpha(p);
    if skip {
        CASCADE_ALPHA_SKIPPED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
    skip
}

/// Whether `p` is [`CASCADE_ALPHA`]'s compute pipeline.
#[cfg(windows)]
pub(crate) fn is_cascade_alpha(p: &host::HostPipeline) -> bool {
    p.compute && p.stages.first().is_some_and(|s| s.shader.hash == CASCADE_ALPHA)
}

/// Whether the programs that walk the title's ray-tracing structures may
/// read their nodes (`victory_shader::emit::USER_STRUCTURES`, after
/// fever308/victory-corgi be13ce88 and fxceless PR #994's idea): yes once
/// the structure builder has run whole. Before that (the frames before its
/// first dispatch, or a run where it stays off), with `VICTORY_BVH_NO_HIT`,
/// every node test answers no hit without reading memory: no box is
/// entered and no triangle hit, so the rays see an empty scene instead of
/// whatever bytes lie where the structures would be (garbage hits: shiny,
/// sweaty skin from the resolve passes, dark tiles on sunlit hair).
/// `VICTORY_BVH_NO_HIT` is on by default with `VICTORY_BVH_BUILDER=1` and off
/// without it (the walkers read those bytes, as the play line was judged);
/// `=1` / `=0` force it; the mod menu's `bvh_no_hit` changes it live
/// ([`set_no_hit`]).
#[cfg(windows)]
pub(crate) fn structures_walked() -> bool {
    !no_hit() || BUILT.load(std::sync::atomic::Ordering::Relaxed)
}

/// Whether `shaders` are a pipeline of the structure builder.
#[cfg(windows)]
fn of_builder(shaders: &[Arc<Shader>]) -> bool {
    matches!(shaders, [shader] if shader.is_builder())
}

/// `VICTORY_BVH_QUARANTINE=1`: what the structure builder's stages store
/// stays in the host's copies and is not copied back into title memory. A
/// check for a first run of the whole builder: a stage that stores where
/// it should not can then not reach the title's own objects (run 98), and
/// the programs that walk the structures read the host's copies anyway.
/// shortcut: not a way to run: the title also reads results back (sizes,
/// counters) and gets none, and a copy's pages are overwritten from title
/// memory when the title writes them.
#[cfg(windows)]
pub(crate) fn builder_quarantined(this: This) -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    is_builder(this) && *ON.get_or_init(|| std::env::var_os("VICTORY_BVH_QUARANTINE").is_some_and(|v| v == "1"))
}

/// Whether the title's pipeline `this` is one of the structure builder's.
#[cfg(windows)]
pub(crate) fn is_builder(this: This) -> bool {
    !this.is_null() && pipeline(this).builder
}

/// Whether the title's pipeline `this` is a compute pipeline.
#[cfg(windows)]
pub(crate) fn is_compute(this: This) -> bool {
    !this.is_null() && pipeline(this).shaders.iter().any(|s| s.stage == "compute")
}

/// A stage of the builder was dropped after all: none runs for the rest of
/// this frame and the next (what it fed is not there).
#[cfg(windows)]
pub(crate) fn builder_rests(why: &'static str) {
    let mut b = BUILDER.lock().unwrap_or_else(|e| e.into_inner());
    b.rests = crate::frame::current() + 2;
    static SAID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    if SAID.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 20 {
        tracing::warn!(why, "the ray-tracing structure builder rests for this frame and the next: its stages run all or none");
    }
}

/// Whether the structure builder has run whole: from then on the
/// structures the title's rays walk are built ([`crate::reflection`] stops
/// acting).
#[cfg(windows)]
pub(crate) fn builder_whole() -> bool {
    BUILDER.lock().unwrap_or_else(|e| e.into_inner()).whole
}

/// Whether the title's rays find what is there this frame: its structure
/// builder runs, or hardware ray tracing (`VICTORY_HW_RT=1`, [`crate::hwrt`])
/// builds the structures. The stand-ins for traced light (`crate::ambient`)
/// stand aside then.
#[cfg(windows)]
pub(crate) fn rays_found() -> bool {
    builder_runs() || crate::hwrt::active()
}

/// At a dispatch of a builder pipeline: whether the builder runs (see
/// [`Builder`]).
#[cfg(windows)]
pub(crate) fn builder_runs() -> bool {
    static ALLOWED: OnceLock<bool> = OnceLock::new();
    if !*ALLOWED.get_or_init(|| std::env::var_os("VICTORY_BVH_BUILDER").is_some_and(|v| v == "1")) {
        return false;
    }
    let mut b = BUILDER.lock().unwrap_or_else(|e| e.into_inner());
    if b.off == b.pipelines.len() || crate::frame::current() < b.rests {
        return false;
    }
    if b.whole {
        return true;
    }
    let missing: Vec<String> = b.pipelines.iter().filter(|p| !make::now(p)).map(|p| make::hashes(p)).collect();
    if !missing.is_empty() {
        b.off = b.pipelines.len();
        tracing::warn!(
            missing = missing.len(),
            of = b.pipelines.len(),
            which = ?missing,
            "the ray-tracing structure builder stays off: not all of its programs have a host pipeline, and its stages run all or none"
        );
        return false;
    }
    b.off = 0;
    tracing::info!(
        pipelines = b.pipelines.len(),
        "the ray-tracing structure builder runs: all of its programs have host pipelines"
    );
    b.whole = true;
    BUILT.store(true, std::sync::atomic::Ordering::Relaxed);
    true
}

/// Whether a console program can store to buffer memory: it has a buffer,
/// typed-buffer, scalar-memory, flat or global store or atomic, or code
/// that is not all known (an instruction of those kinds outside our table,
/// an indirect jump, code that does not decode). Stores to textures
/// (image instructions) and to the program's own scratch memory do not
/// count: neither reaches a buffer's host copy. After upstream #413,
/// which leaves scalar-memory stores out and counts image stores.
#[cfg(windows)]
fn stores(program: &victory_shader::NativeProgram) -> bool {
    use victory_shader::gfx10::{Encoding, decode};
    let Ok(code) = decode(&program.code) else {
        return true;
    };
    code.iter().any(|i| {
        let name = i.name();
        match i.encoding {
            Encoding::Mubuf
            | Encoding::Mtbuf
            | Encoding::Smem
            | Encoding::Flat
            | Encoding::Global => name.is_none_or(|n| {
                (n.contains("store") || n.contains("atomic")) && !n.contains("scratch")
            }),
            Encoding::Sop1 => name.is_none_or(|n| matches!(n, "s_setpc_b64" | "s_swappc_b64")),
            _ => false,
        }
    })
}

/// Whether a console program can store to memory through raw addresses
/// (`crate::memory`): a flat or global store or atomic, or code that does
/// not decode. The programs that only walk ray-tracing structures do not,
/// whatever they store through views.
#[cfg(windows)]
fn stores_by_address(program: &victory_shader::NativeProgram) -> bool {
    use victory_shader::gfx10::{Encoding, decode};
    let Ok(code) = decode(&program.code) else {
        return true;
    };
    code.iter().any(|i| {
        matches!(i.encoding, Encoding::Flat | Encoding::Global)
            && i.name()
                .is_none_or(|n| (n.contains("store") || n.contains("atomic")) && !n.contains("scratch"))
    })
}

#[repr(C)]
struct Pipeline {
    object: Object,
    packet: [u32; 8],
    /// Each used stage's container.
    shaders: Vec<Arc<Shader>>,
    /// Whether a list has bound it yet (its shaders are logged then).
    bound: std::sync::atomic::AtomicBool,
    /// What its host pipeline is made from, and the host pipeline once made
    /// (by a worker: the title may release the pipeline meanwhile).
    #[cfg(windows)]
    host: Arc<make::Pending>,
    /// The host pipeline with its pixel shader translated for the console's
    /// sample mask, made on the first draw under one ([`host_pipeline_masked`]);
    /// `None` without a pixel shader.
    #[cfg(windows)]
    masked: OnceLock<Option<Arc<make::Pending>>>,
    /// One of the ray-tracing structure builder's ([`Builder`]).
    #[cfg(windows)]
    builder: bool,
    /// What `SetOptionX` set (`VICTORY_PIPELINE_PACKET`).
    options: contract::Options,
}
const _: () = assert!(offset_of!(Pipeline, packet) == 0x10);

/// Stage names, in description order.
const GRAPHICS_STAGES: [&str; 5] = ["vertex", "pixel", "domain", "hull", "geometry"];

fn pipeline<'a>(this: This) -> &'a Pipeline {
    // SAFETY: the title passes one of our pipelines.
    unsafe { &*this.cast::<Pipeline>() }
}

/// List method: logs each pipeline's shaders the first time a list binds
/// it, so a run lists the shaders its frames need first.
pub(crate) fn bound(this: This) {
    if this.is_null() {
        return;
    }
    let p = pipeline(this);
    if p.bound.swap(true, std::sync::atomic::Ordering::Relaxed) {
        return;
    }
    let frame = crate::frame::current();
    for shader in &p.shaders {
        tracing::info!(pipeline = ?this, frame, stage = shader.stage, size = shader.container_len, hash = %shader.hash, "first bind");
    }
}

/// The host pipeline of a title pipeline; `None` if one of its shaders does
/// not translate, the host refuses it, or it is still being made (its first
/// use starts that, see [`make`]).
#[cfg(windows)]
pub(crate) fn host_pipeline<'a>(this: This) -> Option<&'a host::HostPipeline> {
    if this.is_null() {
        return None;
    }
    make::ready(&pipeline(this).host)
}

/// Why [`host_pipeline`] gave `this` none (`crate::dropwhy`): no pipeline
/// set, left out on purpose, refused, or still being made. A look that
/// starts and waits for nothing.
#[cfg(windows)]
pub(crate) fn why_none(this: This) -> crate::dropwhy::Why {
    if this.is_null() {
        return crate::dropwhy::Why::NoPipeline;
    }
    make::why_none(&pipeline(this).host)
}

/// `VICTORY_COVERAGE_FIX` (default on; `0`: `OMSetSampleMaskX` is ignored as
/// before): draws under a mask that leaves pixels out take the pipeline whose
/// pixel shader discards them. Read once at launch; the masked translations
/// are cached apart from the plain ones, so both variants share one cache.
#[cfg(windows)]
pub(crate) fn coverage_fix() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var("VICTORY_COVERAGE_FIX").map_or(true, |v| v.trim() != "0");
        tracing::info!(on, "VICTORY_COVERAGE_FIX (sample-mask discard for LOD crossfade)");
        on
    })
}

/// Pipelines that got a sample-mask twin, and draws that used a made one.
#[cfg(windows)]
static MASKED_PIPELINES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
#[cfg(windows)]
static MASKED_DRAWS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Counts a draw made with a masked pipeline; logs at each power of two.
#[cfg(windows)]
pub(crate) fn note_masked_draw() {
    let n = MASKED_DRAWS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
    if n.is_power_of_two() {
        tracing::info!(
            masked_draws = n,
            masked_pipelines = MASKED_PIPELINES.load(std::sync::atomic::Ordering::Relaxed),
            "sample-mask draws so far"
        );
    }
}

/// The host pipeline of a title pipeline for a draw under the console's
/// sample mask: its pixel shader discards the pixels the mask leaves out
/// (`victory_shader::emit::with_pixel_mask`). `None` while it is being made
/// (its first use starts that) or when there is none; the draw then takes
/// [`host_pipeline`].
#[cfg(windows)]
pub(crate) fn host_pipeline_masked<'a>(this: This) -> Option<&'a host::HostPipeline> {
    if this.is_null() {
        return None;
    }
    let p = pipeline(this);
    let masked = p
        .masked
        .get_or_init(|| {
            let ps = p.shaders.iter().position(|s| s.stage == "pixel")?;
            let mut shaders = p.shaders.clone();
            shaders[ps] = shaders[ps].masked();
            let graphics = p.host.graphics.as_deref().map(|g| Box::new(g.clone()));
            let n = MASKED_PIPELINES.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
            tracing::info!(masked_pipelines = n, pixel = %shaders[ps].hash, "sample-mask pipeline queued (VICTORY_COVERAGE_FIX)");
            let twin = make::shared(make::Pending::new(shaders, graphics));
            #[cfg(feature = "diagnostics")]
            TWINS.lock().unwrap_or_else(|e| e.into_inner()).push(Arc::downgrade(&twin));
            Some(twin)
        })
        .as_ref()?;
    make::made_or_start(masked)
}

/// The masked twins made so far (diagnostics: the flicker counters).
#[cfg(all(windows, feature = "diagnostics"))]
static TWINS: std::sync::Mutex<Vec<std::sync::Weak<make::Pending>>> = std::sync::Mutex::new(Vec::new());

/// The masked twins: queued, made, refused, still being made, left out of
/// the host. A look that starts and waits for nothing.
#[cfg(all(windows, feature = "diagnostics"))]
pub(crate) fn twin_totals() -> [u32; 5] {
    use crate::flicker::Twin;
    let twins = TWINS.lock().unwrap_or_else(|e| e.into_inner());
    let mut t = [twins.len() as u32, 0, 0, 0, 0];
    for twin in twins.iter().filter_map(std::sync::Weak::upgrade) {
        match make::peek(&twin) {
            Twin::Made => t[1] += 1,
            Twin::Refused => t[2] += 1,
            Twin::Pending => t[3] += 1,
            Twin::LeftOut => t[4] += 1,
            Twin::NoPixelShader => {}
        }
    }
    t
}

/// How far the masked twin of a pipeline is, for a draw under a mask that
/// took the plain pipeline ([`host_pipeline_masked`] has run for it): looks
/// only, starts nothing (diagnostics).
#[cfg(all(windows, feature = "diagnostics"))]
pub(crate) fn twin_peek(this: This) -> crate::flicker::Twin {
    use crate::flicker::Twin;
    if this.is_null() {
        return Twin::NoPixelShader;
    }
    match pipeline(this).masked.get() {
        Some(Some(twin)) => make::peek(twin),
        _ => Twin::NoPixelShader,
    }
}

/// The pipeline's hash for the flicker counters: its pixel shader's (else its
/// first shader's) first 8 bytes of BLAKE3, as the logs print them in hex.
/// A loop over a few shaders, no allocation; asked only when something is
/// counted against a pipeline.
#[cfg(all(windows, feature = "diagnostics"))]
pub(crate) fn flicker_hash(this: This) -> u64 {
    if this.is_null() {
        return 0;
    }
    let p = pipeline(this);
    let shader = p.shaders.iter().find(|s| s.stage == "pixel").or_else(|| p.shaders.first());
    shader.map_or(0, |s| u64::from_be_bytes([s.full_hash[0], s.full_hash[1], s.full_hash[2], s.full_hash[3], s.full_hash[4], s.full_hash[5], s.full_hash[6], s.full_hash[7]]))
}

/// Host pipelines queued and not made yet.
#[cfg(windows)]
pub(crate) fn making() -> u64 {
    make::waiting()
}

/// Gate `gate_always`: its line of the waits by class (with the frame
/// line); closes a scene's window that has passed.
#[cfg(windows)]
pub(crate) fn gate_line() {
    make::gate_tick();
}

/// Draws and dispatches dropped since the last [`take_drops`], by reason
/// (diagnostics).
#[cfg(all(windows, feature = "diagnostics"))]
static DROPS: Mutex<Option<HashMap<String, u64>>> = Mutex::new(None);

/// Shader hashes as printed in the pipeline diagnostics.
#[cfg(all(windows, feature = "diagnostics"))]
fn parse_skip_hashes(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(str::trim)
        .filter(|hash| !hash.is_empty())
        .filter_map(|hash| {
            if hash.len() == 16 && hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                Some(hash.to_ascii_lowercase())
            } else {
                tracing::warn!(
                    hash,
                    "VICTORY_SKIP_PIPELINES expects 16-digit shader hashes"
                );
                None
            }
        })
        .collect()
}

/// `VICTORY_SKIP_FRAMES=<from>-<to>,...`: `VICTORY_SKIP_PIPELINES` holds only while the frame
/// being built is in one of these ranges (both ends included), so one run shows a pass with and
/// without the skip. Unset: every frame.
#[cfg(all(windows, feature = "diagnostics"))]
fn skip_frame(n: u64) -> bool {
    static RANGES: OnceLock<Vec<(u64, u64)>> = OnceLock::new();
    let ranges = RANGES.get_or_init(|| parse_frame_ranges(&std::env::var("VICTORY_SKIP_FRAMES").unwrap_or_default()));
    ranges.is_empty() || ranges.iter().any(|&(a, b)| (a..=b).contains(&n))
}

/// `<from>-<to>` (or one frame) per comma.
#[cfg(any(test, all(windows, feature = "diagnostics")))]
fn parse_frame_ranges(value: &str) -> Vec<(u64, u64)> {
    value
        .split(',')
        .filter_map(|r| {
            let r = r.trim();
            let (a, b) = r.split_once('-').unwrap_or((r, r));
            Some((a.trim().parse().ok()?, b.trim().parse().ok()?))
        })
        .collect()
}

#[cfg(all(windows, feature = "diagnostics"))]
fn skipped_shader(p: &Pipeline) -> Option<&str> {
    static HASHES: OnceLock<Vec<String>> = OnceLock::new();
    let hashes = HASHES.get_or_init(|| {
        let value = std::env::var("VICTORY_SKIP_PIPELINES").unwrap_or_default();
        parse_skip_hashes(&value)
    });
    if hashes.is_empty() || !skip_frame(crate::queue::presented() + 1) {
        return None;
    }
    p.shaders
        .iter()
        .find(|shader| hashes.contains(&shader.hash))
        .map(|shader| shader.hash.as_str())
}

#[cfg(all(windows, feature = "diagnostics"))]
pub(crate) fn is_skipped(this: This) -> bool {
    !this.is_null() && skipped_shader(pipeline(this)).is_some()
}

/// Counts a draw or dispatch of `this` intentionally skipped or dropped
/// for want of a host pipeline (diagnostics).
#[cfg(all(windows, feature = "diagnostics"))]
pub(crate) fn note_drop(this: This) {
    let why = if this.is_null() {
        Some("no pipeline set".to_owned())
    } else {
        let p = pipeline(this);
        skipped_shader(p)
            .map(|hash| format!("skipped shader {hash}"))
            .or_else(|| make::missing(&p.host))
    };
    if let Some(why) = why {
        note_why(why);
    }
}

/// Counts a draw or dispatch dropped for `why` (diagnostics).
#[cfg(all(windows, feature = "diagnostics"))]
pub(crate) fn note_why(why: String) {
    crate::capture::op(0, || format!("DROPPED {why}"));
    let mut drops = DROPS.lock().unwrap_or_else(|e| e.into_inner());
    *drops.get_or_insert_with(HashMap::new).entry(why).or_default() += 1;
}

/// The drops counted since the last call, most first (diagnostics).
#[cfg(all(windows, feature = "diagnostics"))]
pub(crate) fn take_drops() -> Vec<(String, u64)> {
    let drops = DROPS.lock().unwrap_or_else(|e| e.into_inner()).take();
    let mut drops: Vec<(String, u64)> = drops.into_iter().flatten().collect();
    // Frame reports only show the first 40 reasons. Keep ties ordered so
    // a HashMap iteration order change cannot change which reasons appear.
    drops.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    drops
}

/// The stage's container, if it has one.
fn copy(stage: &'static str, code: &Bytecode) -> Option<Arc<Shader>> {
    if code.code.is_null() || code.size == 0 {
        return None;
    }
    // SAFETY: the title passes `size` bytes of shader code.
    Some(shader(stage, unsafe {
        std::slice::from_raw_parts(code.code, code.size)
    }))
}

fn hand_out(
    shaders: Vec<Arc<Shader>>,
    #[cfg(windows)] graphics: Option<Box<host::GraphicsState>>,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    tracing::trace!(?shaders, "pipeline state");
    #[cfg(windows)]
    let host = make::shared(make::Pending::new(shaders.clone(), graphics));
    #[cfg(windows)]
    known::note(host.key(), &shaders, host.graphics.as_deref());
    #[cfg(windows)]
    make::early(&host);
    #[cfg(windows)]
    let builder = of_builder(&shaders);
    #[cfg(windows)]
    if builder {
        // Another stage: the group is looked at again at its next dispatch.
        let mut b = BUILDER.lock().unwrap_or_else(|e| e.into_inner());
        b.pipelines.push(host.clone());
        b.whole = false;
    }
    let level = contract::level();
    let packet = if level == 0 {
        [0; 8]
    } else {
        // (Graphics programs are only read for level 2's flags.)
        let facts: Vec<_> = shaders
            .iter()
            .map(|s| (s.stage, (level >= 2 || s.stage == "compute").then(|| s.console_facts()).flatten()))
            .collect();
        contract::packet(level, &facts)
    };
    let pipeline = Box::new(Pipeline {
        object: if level == 0 { Object::new(&FUNCTIONS) } else { Object::new(&CONTRACT_FUNCTIONS) },
        packet,
        options: contract::Options::default(),
        #[cfg(windows)]
        host,
        #[cfg(windows)]
        masked: OnceLock::new(),
        #[cfg(windows)]
        builder,
        shaders,
        bound: std::sync::atomic::AtomicBool::new(false),
    });
    object::hand_out(PIPELINE, pipeline, iid, &PIPELINE_IIDS, out)
}

/// Device method.
pub(crate) extern "system" fn create_graphics(
    _: This,
    desc: *const GraphicsHead,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    // SAFETY: the title passes a description (null is tolerated).
    let Some(desc) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    let stages = GRAPHICS_STAGES.iter().zip(&desc.stages);
    let shaders = stages.filter_map(|(s, c)| copy(s, c)).collect();
    hand_out(
        shaders,
        #[cfg(windows)]
        None,
        iid,
        out,
    )
}

/// Device method.
pub(crate) extern "system" fn create_compute(
    _: This,
    desc: *const ComputeHead,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    // SAFETY: the title passes a description (null is tolerated).
    let Some(desc) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    hand_out(
        copy("compute", &desc.stage).into_iter().collect(),
        #[cfg(windows)]
        None,
        iid,
        out,
    )
}

/// Device method 0x1f0: the plain compute description plus console
/// extensions `(desc, extension count, extensions, iid, out)`.
/// shortcut: the extensions (console shader settings) are ignored, as is
/// the rest of the description.
pub(crate) extern "system" fn create_compute_x(
    this: This,
    desc: *const ComputeHead,
    _extensions: u32,
    _extended: *const u8,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    create_compute(this, desc, iid, out)
}

/// Device method 0x218, `DeserializeComputePipelineStateX`, with
/// `VICTORY_DESERIALIZE_COMPUTE=1`: the title's own cache of a compute
/// pipeline (root signature, packet, metadata, then the code and its
/// metadata, each a pointer and a size) is wrapped as the container the
/// translator takes from `CreateComputePipelineStateX` ([`victory_shader::native::fspx_compute_container`]).
/// `None` when the switch is off or the description cannot be read; the
/// caller then answers as it did.
#[cfg(windows)]
pub(crate) fn deserialize_compute(desc: *const u8, iid: *const Iid, out: *mut This) -> Option<HRESULT> {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if !*ON.get_or_init(|| std::env::var("VICTORY_DESERIALIZE_COMPUTE").is_ok_and(|v| v.trim() == "1")) {
        return None;
    }
    let mut raw = [0u8; 8 * 9];
    if desc.is_null() || !crate::host::read_into(desc, &mut raw) {
        return None;
    }
    let word = |i: usize| u64::from_le_bytes(raw[8 * i..8 * i + 8].try_into().unwrap_or_default()) as usize;
    let blob = |ptr: usize, size: usize| -> Option<Vec<u8>> {
        if ptr == 0 || size == 0 || size > 1 << 24 {
            return None;
        }
        let mut b = vec![0u8; size];
        crate::host::read_into(ptr as *const u8, &mut b).then_some(b)
    };
    let packet = blob(word(1), word(2))?;
    let meta = blob(word(3), word(4))?;
    let code = blob(word(5), word(6))?;
    let shader_meta = blob(word(7), word(8))?;
    let container = victory_shader::native::fspx_compute_container(&packet, &meta, &code, &shader_meta);
    // The translator rejects what does not parse, once, when the pipeline is made.
    Some(hand_out(vec![shader("compute", &container)], None, iid, out))
}

/// A pipeline described as a stream: its size and the subobjects, each a
/// type then its data, padded to 8 bytes.
#[repr(C)]
pub(crate) struct StreamDesc {
    size: usize,
    stream: *const u8,
}

/// A subobject type's size (type included), and the stage it is if it is a
/// shader. The console numbers amplification and mesh shaders 23 and 24
/// (PC: 24 and 25); its own types from 25 on are not sized yet.
fn subobject(kind: u32) -> Option<(usize, Option<&'static str>)> {
    let stage = |name| Some((24, Some(name)));
    match kind {
        1 => stage("vertex"),
        2 => stage("pixel"),
        3 => stage("domain"),
        4 => stage("hull"),
        5 => stage("geometry"),
        6 => stage("compute"),
        23 => stage("amplification"),
        24 => stage("mesh"),
        0 => Some((16, None)),
        12 | 19 => Some((24, None)),
        7 | 15 => Some((40, None)),
        8 => Some((336, None)),
        10 => Some((48, None)),
        11 => Some((56, None)),
        17 => Some((16, None)),
        21 => Some((64, None)),
        22 => Some((32, None)),
        9 | 13 | 14 | 16 | 18 | 20 => Some((8, None)),
        _ => None,
    }
}

/// Device method: a pipeline from a stream; the shaders are kept, and the
/// graphics state for the host pipeline.
pub(crate) extern "system" fn create_stream(
    _: This,
    desc: *const StreamDesc,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    // SAFETY: the title passes a description (null is tolerated).
    let Some(desc) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    if desc.stream.is_null() {
        return E_INVALIDARG;
    }
    let mut shaders = Vec::new();
    #[cfg(windows)]
    let mut graphics = host::GraphicsState::default();
    #[cfg(windows)]
    let mut has_depth_stencil = false;
    let mut at = 0;
    while at + 8 <= desc.size {
        // SAFETY: inside the stream the title passes.
        let kind = unsafe { desc.stream.add(at).cast::<u32>().read_unaligned() };
        let Some((size, stage)) = subobject(kind) else {
            tracing::warn!(
                kind,
                at,
                "pipeline subobject of unknown size; the rest is ignored"
            );
            break;
        };
        if size > desc.size - at {
            tracing::warn!(
                kind,
                at,
                size,
                total = desc.size,
                "truncated pipeline subobject; the rest is ignored"
            );
            break;
        }
        if let Some(stage) = stage {
            // SAFETY: `at + size <= desc.size` and shader subobjects have
            // `size == 24` with their `Bytecode` at +8.
            let code = unsafe { desc.stream.add(at + 8).cast::<Bytecode>().read_unaligned() };
            shaders.extend(copy(stage, &code));
        }
        #[cfg(windows)]
        {
            // SAFETY: a whole subobject of this kind lies at `at`.
            unsafe { graphics.read(kind, desc.stream.add(at)) };
            has_depth_stencil |= matches!(kind, 11 | 21);
        }
        at += size;
    }
    #[cfg(windows)]
    graphics.apply_stream_defaults(has_depth_stencil);
    hand_out(
        shaders,
        #[cfg(windows)]
        Some(Box::new(graphics)),
        iid,
        out,
    )
}

extern "system" fn query(this: This, iid: *const Iid, out: *mut This) -> HRESULT {
    let found = object::is(iid, &PIPELINE_IIDS).then_some(this);
    object::answer(PIPELINE, iid, found, out)
}
extern "system" fn release(this: This) -> u32 {
    object::release_boxed::<Pipeline>(this)
}

/// Slot 0x58 `SetOptionX(type, extra flags, size, data)`: tuning of the
/// console shader's registers (private scratch, VGPR count, LDS size,
/// exception enables) that does nothing for the host's own pipeline. Accepted;
/// the first type is noted.
extern "system" fn set_option(_this: This, kind: u32, _flags: u64, size: u32, _data: *const u8) -> HRESULT {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| tracing::info!(kind, size, "a pipeline state's console option is accepted and left out"));
    crate::object::S_OK
}

/// Slot 0x58 by the console's order, `GetInformationX(info, extra options, out
/// blob)` (`VICTORY_PIPELINE_PACKET`): the scratch size answered as a blob,
/// the symbol table refused ([`contract::information`]). The title's one
/// caller seen, the AMD upscaler (`amd_fidelityfx_upscaler_xbox.dll` call at
/// +0x586d), passes info 0 and a zeroed out pointer, and skips a null blob.
extern "system" fn get_information(this: This, info: u32, _extra: u64, out: *mut This) -> HRESULT {
    if out.is_null() {
        return crate::object::E_POINTER;
    }
    let facts = pipeline(this).shaders.iter().find_map(|s| s.console_facts().filter(|f| f.compute));
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| tracing::info!(info, "GetInformationX on a pipeline state"));
    match contract::information(info, facts.as_ref()) {
        Ok(bytes) => contract::hand_out_blob(bytes, out),
        Err(hr) => {
            // SAFETY: checked non-null; the title passes room for a pointer.
            unsafe { out.write(std::ptr::null()) };
            hr
        }
    }
}

/// Slot 0x60 by the console's order, `SetOptionX(type, extra flags, size, data)`
/// (`VICTORY_PIPELINE_PACKET`): recorded ([`contract::set_option`]); the LDS
/// size is checked against the program at each dispatch.
extern "system" fn set_option_x(this: This, kind: u32, _flags: u64, size: u32, data: *const u8) -> HRESULT {
    let p = pipeline(this);
    let compute = p.shaders.iter().any(|s| s.stage == "compute");
    contract::set_option(&p.options, compute, kind, size, data)
}

/// IUnknown 3, object 4, device child 1, pipeline 3.
static FUNCTIONS: Table<24> = {
    let mut f = object::d3d12_object(object::missing_table::<PIPELINE, 24>());
    f[0] = query as *const ();
    f[2] = release as *const ();
    f[7] = object::parent_device as *const (); // 0x38
    f[11] = set_option as *const (); // 0x58
    Table(f)
};

/// With `VICTORY_PIPELINE_PACKET`: the console's order (its pipeline
/// state's function table): GetCachedBlob 0x40, GetGraphicsDesc
/// 0x48, GetComputeDesc 0x50, GetInformationX 0x58, SetOptionX 0x60,
/// PatchShadersX 0x68 (the getters and the patcher stay unwritten and log).
static CONTRACT_FUNCTIONS: Table<24> = {
    let mut f = object::d3d12_object(object::missing_table::<PIPELINE, 24>());
    f[0] = query as *const ();
    f[2] = release as *const ();
    f[7] = object::parent_device as *const (); // 0x38
    f[11] = get_information as *const (); // 0x58
    f[12] = set_option_x as *const (); // 0x60
    Table(f)
};

/// At each dispatch with `VICTORY_PIPELINE_PACKET` on: what of the list's
/// launch parameters and the pipeline's `SetOptionX` LDS size the host does
/// not follow, and (for `DispatchX`, `flags` given) whether its W32 flag
/// agrees with the program's wave size. Logged once per reason and counted;
/// the dispatch runs as translated either way.
pub(crate) fn check_dispatch(this: This, launch: Option<&contract::Launch>, flags: Option<u32>) {
    if this.is_null() {
        return;
    }
    let p = pipeline(this);
    let Some(facts) = p.shaders.iter().find_map(|s| s.console_facts().filter(|f| f.compute)) else {
        return;
    };
    let option_lds = p.options.lds_dwords().map(|d| d.saturating_mul(4));
    let unfollowed = contract::unfollowed(launch, option_lds, &facts);
    if !unfollowed.is_empty() {
        contract::UNFOLLOWED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        static SEEN: Mutex<Vec<&'static str>> = Mutex::new(Vec::new());
        let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
        for why in unfollowed {
            if !seen.contains(&why) {
                seen.push(why);
                let hash = p.shaders.first().map(|s| s.hash.clone()).unwrap_or_default();
                tracing::warn!(
                    why,
                    %hash,
                    ?launch,
                    ?option_lds,
                    compiled_lds = facts.lds_bytes(),
                    threads = ?facts.threads,
                    "a dispatch's console launch setting is not followed by the host (first time)"
                );
            }
        }
    }
    if let Some(flags) = flags
        && !contract::w32_agrees(flags, facts.wave32)
    {
        contract::W32_DISAGREED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            tracing::warn!(
                flags = format_args!("{flags:#x}"),
                wave32 = facts.wave32,
                "a DispatchX W32 flag disagrees with its program's wave size (the host runs it as translated)"
            )
        });
    }
}

pub(crate) mod contract;
#[cfg(windows)]
pub(crate) mod host;
#[cfg(windows)]
pub mod known;
#[cfg(windows)]
mod samplers;

/// A layer pass's root signature from `bytes` (one serialized in its HLSL
/// or by the host): its static samplers take their place in the order
/// kept across launches first (`samplers::create_root`).
///
/// # Safety
/// `bytes` must be a serialized root signature; a plain object creation.
#[cfg(windows)]
pub(crate) unsafe fn create_root_signature(
    device: &windows::Win32::Graphics::Direct3D12::ID3D12Device,
    bytes: &[u8],
    what: &str,
) -> windows::core::Result<windows::Win32::Graphics::Direct3D12::ID3D12RootSignature> {
    // SAFETY: as the caller promises.
    unsafe { samplers::create_root(device, bytes, what) }
}

/// A heap sampler of the layer's (the title's, a null one): it takes its
/// place in the list of samplers kept across launches first
/// (`samplers::create_sampler`, `VICTORY_SAMPLER_FIRST`).
///
/// # Safety
/// `at` must be a slot of a live sampler heap.
#[cfg(windows)]
pub(crate) unsafe fn create_sampler(
    device: &windows::Win32::Graphics::Direct3D12::ID3D12Device,
    desc: &windows::Win32::Graphics::Direct3D12::D3D12_SAMPLER_DESC,
    at: windows::Win32::Graphics::Direct3D12::D3D12_CPU_DESCRIPTOR_HANDLE,
) {
    // SAFETY: as the caller promises.
    unsafe { samplers::create_sampler(device, desc, at) }
}

/// The host's device was made: the listed samplers are made before
/// anything else (`samplers::device_made`).
#[cfg(windows)]
pub(crate) fn device_made(device: &windows::Win32::Graphics::Direct3D12::ID3D12Device) {
    samplers::device_made(device);
}

/// Streamline is about to get the host's device: a static sampler new from
/// now on is not stored in the library (`samplers::plugin_handed_device`).
#[cfg(windows)]
pub(crate) fn plugin_handed_device() {
    samplers::plugin_handed_device();
}
#[cfg(windows)]
mod library;
#[cfg(windows)]
mod make;

/// Whether draws are held for pipelines now (`VICTORY_GATE_ALWAYS=3`'s load
/// hold), the world was not entered yet, or a loading screen shows: a wait of
/// the title's held on the card then counts apart (`crate::throttle`).
#[cfg(windows)]
pub(crate) fn held_or_loading() -> bool {
    make::held_or_loading()
}

/// Lets the pipeline library's mapped file go from memory when no pipeline
/// has loaded for a while (`library::trim`), and saves the library when a
/// save is due (`library::save_if_due`); called by the host's sweep.
#[cfg(windows)]
pub(crate) fn trim_library() {
    library::trim();
    library::save_if_due();
}

/// (pipelines being made right now, pipelines queued), lock-free.
#[cfg(windows)]
pub(crate) fn counts() -> (u64, u64) {
    make::counts()
}

/// Draws dropped for a pipeline still pending, and request / demand -> claim
/// waits (`get_stats`, BLACKOUT-1).
#[cfg(windows)]
pub(crate) fn pso_stats() -> [(&'static str, f64); 11] {
    make::stats()
}

/// Pipeline job throughput and stage times (`get_stats`, PSO-THROUGHPUT-1).
#[cfg(windows)]
pub(crate) fn pso_throughput_stats() -> Vec<(&'static str, f64)> {
    make::throughput_stats()
}

/// Saves of the whole pipeline library since the start: their number,
/// milliseconds, the longest, bytes.
#[cfg(windows)]
#[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
pub(crate) fn library_saves() -> [u64; 4] {
    library::SAVES.each_ref().map(|v| v.load(std::sync::atomic::Ordering::Relaxed))
}

/// The pipeline library's part of the report when the host device is
/// removed (`library::removal_note`).
#[cfg(windows)]
pub(crate) fn library_removal_note() -> String {
    library::removal_note()
}

/// Keeps compiled host pipelines, and the list of title pipelines to start
/// early, in `dir` (a folder of the cache) across runs.
#[cfg(windows)]
pub fn use_pipeline_cache(dir: std::path::PathBuf) {
    library::use_pipeline_cache(dir);
}

/// Saves the pipeline cache now if anything was added (at the end of a run).
#[cfg(windows)]
pub fn save_pipeline_cache() {
    library::save(true);
}

/// Wakes sleeping pipeline workers when host memory pressure clears.
#[cfg(windows)]
pub(crate) fn wake_workers() {
    make::wake_workers();
}

/// Whether `VICTORY_SHADER_SAVE` saves the shader logged as `hash`: every shader when `only`
/// (`VICTORY_SHADER_SAVE_ONLY`) is unset, else those whose whole logged hash it lists.
fn save_named(only: Option<&std::ffi::OsStr>, hash: &str) -> bool {
    only.is_none_or(|list| list.to_string_lossy().split(',').any(|h| h.trim().eq_ignore_ascii_case(hash)))
}

#[cfg(test)]
mod tests {
    #[test]
    fn shader_save_is_limited_to_the_hashes_listed() {
        let named = |list: Option<&str>, hash| super::save_named(list.map(std::ffi::OsStr::new), hash);
        assert!(named(None, "0123456789abcdef"));
        assert!(named(Some("0011223344556677, 0123456789ABCDEF"), "0123456789abcdef"));
        assert!(!named(Some("0123456789abcde"), "0123456789abcdef"));
        assert!(!named(Some(""), "0123456789abcdef"));
    }

    #[cfg(all(windows, feature = "diagnostics"))]
    #[test]
    fn skip_hashes_accepts_full_hashes_only() {
        assert!(super::parse_skip_hashes(" , ").is_empty());
        assert_eq!(
            super::parse_skip_hashes(" 0123456789ABCDEF, 0123456789abcde, xyz, 0011223344556677,"),
            ["0123456789abcdef", "0011223344556677"]
        );
    }

    #[test]
    fn skip_frames_are_ranges_or_single_frames() {
        assert!(super::parse_frame_ranges("").is_empty());
        assert_eq!(super::parse_frame_ranges(" 5000-5150, 5300 ,x-2"), [(5000, 5150), (5300, 5300)]);
    }

    use super::*;
    use crate::object::{S_OK, slot};

    fn shaders(p: This) -> Vec<(&'static str, Vec<u8>)> {
        pipeline(p)
            .shaders
            .iter()
            .map(|s| (s.stage, s.container_bytes()))
            .collect()
    }

    #[test]
    fn a_container_let_go_keeps_what_was_asked_of_it() {
        let payload = b"a container let go after its translation, CS_RaytracingResolve";
        let s = shader("compute", payload);
        assert_eq!((s.container_len, s.full_hash), (payload.len(), *blake3::hash(payload).as_bytes()));
        assert_eq!(s.container_bytes(), payload);
        #[cfg(windows)]
        assert!(s.is_rt_resolve && !s.is_activate_rays && !s.is_builder());
        let before = KEPT[1].load(std::sync::atomic::Ordering::Relaxed);
        s.release_container();
        assert_eq!(KEPT[1].load(std::sync::atomic::Ordering::Relaxed), before - payload.len() as u64);
        assert!(s.container_bytes().is_empty());
        // What was asked of it when first seen stays; a second release is nothing.
        #[cfg(windows)]
        assert!(s.is_rt_resolve);
        s.release_container();
        assert_eq!(KEPT[1].load(std::sync::atomic::Ordering::Relaxed), before - payload.len() as u64);
    }

    #[test]
    fn pipelines_keep_their_shaders() {
        let (vs, ps) = ([1u8, 2, 3], [4u8; 5]);
        let none = || Bytecode {
            code: std::ptr::null(),
            size: 0,
        };
        let desc = GraphicsHead {
            root: std::ptr::null(),
            stages: [
                Bytecode {
                    code: vs.as_ptr(),
                    size: vs.len(),
                },
                Bytecode {
                    code: ps.as_ptr(),
                    size: ps.len(),
                },
                none(),
                none(),
                none(),
            ],
        };
        let mut p = std::ptr::null();
        assert_eq!(
            create_graphics(std::ptr::null(), &desc, &PIPELINE_IIDS[0], &mut p),
            S_OK
        );
        assert_eq!(
            shaders(p),
            [("vertex", vs.to_vec()), ("pixel", ps.to_vec())]
        );
        // A second pipeline with the same pixel shader shares its container.
        let mut q = std::ptr::null();
        create_graphics(std::ptr::null(), &desc, &PIPELINE_IIDS[0], &mut q);
        assert!(Arc::ptr_eq(
            &pipeline(p).shaders[1],
            &pipeline(q).shaders[1]
        ));
        let option: extern "system" fn(This, u32, u64, u32, *const u8) -> HRESULT = slot(p, 0x58);
        assert_eq!(option(p, 1, 0, 4, std::ptr::null()), S_OK);
        assert_eq!(slot::<extern "system" fn(This) -> u32>(p, 0x10)(p), 0);
    }

    /// `VICTORY_PIPELINE_PACKET`: the packet's wave-32 bit
    /// where the title's inline `IsWave32` reads it (object +0x10, dword 4),
    /// `GetInformationX` at 0x58 and `SetOptionX` at 0x60 in the console's order
    /// them; off, the packet is zero and 0x58 is the old option stub.
    #[test]
    fn the_packet_switch_fills_is_wave32_and_takes_the_kit_slots() {
        use crate::object::E_NOTIMPL;
        let null = std::ptr::null();
        let dword4 = |p: This| {
            // SAFETY: a pipeline object: the packet is 8 dwords at +0x10.
            unsafe { p.cast::<u8>().add(0x10 + 16).cast::<u32>().read() }
        };
        let release = |o: This| slot::<extern "system" fn(This) -> u32>(o, 0x10)(o);
        for wave32 in [true, false] {
            let container = contract::test_fspx(wave32, 4 << 15);
            let desc = ComputeHead { root: null, stage: Bytecode { code: container.as_ptr(), size: container.len() } };
            contract::with_test_level(1, || {
                let mut p = null;
                assert_eq!(create_compute(null, &desc, &PIPELINE_IIDS[0], &mut p), S_OK);
                assert_eq!(dword4(p) & contract::WAVE32 != 0, wave32);
                assert_eq!(pipeline(p).packet[7], contract::NOP);
                let info: extern "system" fn(This, u32, u64, *mut This) -> HRESULT = slot(p, 0x58);
                let mut blob = null;
                assert_eq!(info(p, 0, 0, &mut blob), S_OK);
                let pointer = slot::<extern "system" fn(This) -> *const u8>(blob, 0x18)(blob);
                // SAFETY: the blob holds one dword.
                assert_eq!(unsafe { pointer.cast::<u32>().read_unaligned() }, 0);
                assert_eq!(release(blob), 0);
                let mut table = p;
                assert_eq!(info(p, 1, 0, &mut table), E_NOTIMPL);
                assert!(table.is_null());
                let option: extern "system" fn(This, u32, u64, u32, *const u8) -> HRESULT = slot(p, 0x60);
                let lds = 8192u32.to_le_bytes();
                assert_eq!(option(p, 2, 0, 4, lds.as_ptr()), S_OK);
                assert_eq!(pipeline(p).options.lds_dwords(), Some(8192));
                // 8192 dwords are 32 KiB, above the 2 KiB compiled: logged, not followed.
                check_dispatch(p, None, Some(if wave32 { contract::DISPATCH_W32 } else { 0 }));
                assert_eq!(release(p), 0);
            });
            contract::with_test_level(0, || {
                let mut p = null;
                assert_eq!(create_compute(null, &desc, &PIPELINE_IIDS[0], &mut p), S_OK);
                assert_eq!(pipeline(p).packet, [0; 8]);
                let option: extern "system" fn(This, u32, u64, u32, *const u8) -> HRESULT = slot(p, 0x58);
                assert_eq!(option(p, 1, 0, 4, null.cast()), S_OK);
                assert_eq!(release(p), 0);
            });
        }
    }

    /// The stream layout the title builds (title+0x86f090): root
    /// signature, five shader slots (the first a mesh shader), blend, sample
    /// mask, rasterizer, depth-stencil 1, sample description, input layout,
    /// topology, render target and depth formats: 0x2b0 bytes.
    #[test]
    fn streams_yield_their_shaders() {
        let (ms, ps) = ([9u8; 7], [4u8; 5]);
        let mut stream = vec![0u8; 0x2b0];
        let mut put = |at: usize, v: u64| stream[at..at + 8].copy_from_slice(&v.to_le_bytes());
        for (at, kind) in [
            (0x10, 24),
            (0x28, 2),
            (0x40, 3),
            (0x58, 4),
            (0x70, 5),
            (0x88, 8),
            (0x1d8, 9),
            (0x1e0, 10),
            (0x210, 21),
            (0x250, 17),
            (0x260, 12),
            (0x278, 14),
            (0x280, 15),
            (0x2a8, 16),
        ] {
            put(at, kind);
        }
        put(0x18, ms.as_ptr() as u64);
        put(0x20, ms.len() as u64);
        put(0x30, ps.as_ptr() as u64);
        put(0x38, ps.len() as u64);
        // Topology type 3 (triangles), one render target of format 28.
        put(0x278, 14 | 3 << 32);
        put(0x280, 15 | 28 << 32);
        put(0x2a0, 1 << 32);
        let desc = StreamDesc {
            size: stream.len(),
            stream: stream.as_ptr(),
        };
        let mut p = std::ptr::null();
        let hr = create_stream(std::ptr::null(), &desc, &PIPELINE_IIDS[0], &mut p);
        assert_eq!(hr, S_OK);
        assert_eq!(shaders(p), [("mesh", ms.to_vec()), ("pixel", ps.to_vec())]);
        #[cfg(windows)]
        {
            let g = pipeline(p).host.graphics.as_deref().unwrap();
            assert_eq!(g.topology.0, 3);
            assert_eq!(
                (g.targets.NumRenderTargets, g.targets.RTFormats[0].0),
                (1, 28)
            );
        }
    }

    #[test]
    fn truncated_pipeline_stream_is_not_read_past_size() {
        let vs = [1u8, 2, 3, 4];
        let mut buf = [0u8; 40];
        let put = |buf: &mut [u8], at: usize, v: u64| buf[at..at + 8].copy_from_slice(&v.to_le_bytes());

        // Vertex shader subobject (kind 1, size 24), truncated to 8 bytes.
        put(&mut buf, 0, 1);
        put(&mut buf, 8, vs.as_ptr() as u64);
        put(&mut buf, 16, vs.len() as u64);
        let desc = StreamDesc {
            size: 8,
            stream: buf.as_ptr(),
        };
        let mut p = std::ptr::null();
        assert_eq!(create_stream(std::ptr::null(), &desc, &PIPELINE_IIDS[0], &mut p), S_OK);
        assert!(shaders(p).is_empty());
        release(p);

        // Render-target formats subobject (kind 15, size 40), truncated to 8 bytes.
        buf.fill(0);
        put(&mut buf, 0, 15 | (28u64 << 32));
        put(&mut buf, 32, 1u64 << 32);
        let desc = StreamDesc {
            size: 8,
            stream: buf.as_ptr(),
        };
        let mut p = std::ptr::null();
        assert_eq!(create_stream(std::ptr::null(), &desc, &PIPELINE_IIDS[0], &mut p), S_OK);
        #[cfg(windows)]
        {
            let g = pipeline(p).host.graphics.as_deref().unwrap();
            assert_eq!(g.targets.NumRenderTargets, 0);
        }
        release(p);
    }
}
