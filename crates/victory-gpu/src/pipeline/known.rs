//! Every pipeline the title has ever created, kept on disk
//! (`VICTORY_PIPELINE_BOOK=1`), and their host pipelines made ahead of a run
//! (`victory warm`), so that the driver's own cache on disk has them before
//! a draw asks for one.
//!
//! The title creates 84,000 pipelines while it loads and draws with some
//! 2,000 of them; which ones is known from earlier runs (`library`), and
//! those are made during loading. One met for the first time (a place never
//! seen, or everything after a change of the translator or of the driver) is
//! compiled when a draw wants it. Making all of them in the running title
//! (`VICTORY_EARLY_ALL=1`) ended it inside the driver's compiler; made here,
//! a compiler that crashes or hangs ends a child process, costs that pipeline
//! alone and is named in `warm-bad.txt`.
//!
//! Two files beside the library, both only ever added to (a torn end is cut
//! off): `known-shaders.bin` (stage, hash, length, container) and
//! `known-pipelines.bin` (length, then the key, the shaders' stages and
//! hashes, and the graphics state). They hold the title's own code: they stay
//! in the cache folder.

use std::collections::{HashMap, HashSet};
use std::ffi::CString;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::core::PCSTR;

use super::Shader;
use super::host::{GraphicsState, HostPipeline};

const SHADERS: &str = "known-shaders.bin";
const PIPELINES: &str = "known-pipelines.bin";
/// Stages by their number in the files.
const STAGES: [&str; 8] =
    ["vertex", "pixel", "domain", "hull", "geometry", "compute", "amplification", "mesh"];

victory_core::launch_var!("VICTORY_PIPELINE_BOOK", "0", "The pipelines the title creates are kept in the pipeline books (1)");

/// `VICTORY_PIPELINE_BOOK=1`: the pipelines the title creates are kept.
pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_PIPELINE_BOOK").is_some_and(|v| v == "1"))
}

struct Book {
    dir: PathBuf,
    keys: HashSet<[u8; 16]>,
    shaders: HashSet<[u8; 32]>,
    /// Not yet written: shaders, then pipelines.
    new: [Vec<u8>; 2],
    added: usize,
}

static BOOK: OnceLock<Option<Mutex<Book>>> = OnceLock::new();

fn book() -> Option<&'static Mutex<Book>> {
    BOOK.get_or_init(|| {
        let dir = super::library::folder().filter(|_| on())?;
        std::fs::create_dir_all(&dir).ok()?;
        let mut keys = HashSet::new();
        let mut shaders = HashSet::new();
        let ends = [
            walk_shaders(&dir, |_, hash, _, _| drop(shaders.insert(hash))),
            walk_pipelines(&dir, |_, bytes| {
                keys.extend(bytes.first_chunk::<16>().copied());
            }),
        ];
        for (file, end) in [SHADERS, PIPELINES].iter().zip(ends) {
            let path = dir.join(file);
            if std::fs::metadata(&path).is_ok_and(|m| m.len() > end)
                && let Ok(f) = std::fs::OpenOptions::new().write(true).open(&path)
            {
                let _ = f.set_len(end);
            }
        }
        tracing::info!(pipelines = keys.len(), shaders = shaders.len(), "title pipelines known from earlier runs");
        let spawned = std::thread::Builder::new().name("victory-known".into()).spawn(|| {
            loop {
                std::thread::sleep(std::time::Duration::from_secs(2));
                flush();
            }
        });
        spawned.ok()?;
        Some(Mutex::new(Book { dir, keys, shaders, new: Default::default(), added: 0 }))
    })
    .as_ref()
}

/// The title created a pipeline.
pub(super) fn note(key: &str, shaders: &[Arc<Shader>], graphics: Option<&GraphicsState>) {
    let Some(book) = book() else { return };
    let mut id = [0u8; 16];
    for (at, b) in id.iter_mut().enumerate() {
        *b = key.get(2 * at..2 * at + 2).and_then(|x| u8::from_str_radix(x, 16).ok()).unwrap_or(0);
    }
    let mut book = book.lock().unwrap_or_else(|e| e.into_inner());
    if shaders.is_empty() || !book.keys.insert(id) {
        return;
    }
    let mut entry = id.to_vec();
    entry.push(shaders.len() as u8);
    for s in shaders {
        let hash = s.full_hash;
        let stage = STAGES.iter().position(|&x| x == s.stage).unwrap_or(0) as u8;
        entry.push(stage);
        entry.extend(hash);
        if book.shaders.insert(hash) {
            let container = s.container_bytes();
            let new = &mut book.new[0];
            new.push(stage);
            new.extend(hash);
            new.extend((container.len() as u32).to_le_bytes());
            new.extend(&container);
        }
    }
    entry.push(u8::from(graphics.is_some()));
    if let Some(g) = graphics {
        g.put(&mut entry);
    }
    book.new[1].extend((entry.len() as u32).to_le_bytes());
    book.new[1].extend(entry);
    book.added += 1;
}

/// Writes what was noted.
fn flush() {
    let Some(Some(book)) = BOOK.get() else { return };
    let (dir, new, added) = {
        let mut book = book.lock().unwrap_or_else(|e| e.into_inner());
        if book.added == 0 {
            return;
        }
        (book.dir.clone(), std::mem::take(&mut book.new), std::mem::take(&mut book.added))
    };
    for (file, bytes) in [SHADERS, PIPELINES].iter().zip(&new) {
        let written = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join(file))
            .and_then(|mut f| f.write_all(bytes));
        if let Err(e) = written {
            tracing::warn!(error = %e, file, "title pipelines not written down");
            return;
        }
    }
    tracing::info!(pipelines = added, "title pipelines written down");
}

/// Calls `f` with each container's stage, hash, place and length; where the
/// last whole one ends.
fn walk_shaders(dir: &Path, mut f: impl FnMut(u8, [u8; 32], u64, u32)) -> u64 {
    let Ok(file) = std::fs::File::open(dir.join(SHADERS)) else { return 0 };
    let len = file.metadata().map_or(0, |m| m.len());
    let mut file = std::io::BufReader::new(file);
    let mut at = 0;
    let mut head = [0u8; 37];
    while file.read_exact(&mut head).is_ok() {
        let size = u32::from_le_bytes([head[33], head[34], head[35], head[36]]);
        if at + 37 + u64::from(size) > len || file.seek_relative(i64::from(size)).is_err() {
            break;
        }
        let mut hash = [0; 32];
        hash.copy_from_slice(&head[1..33]);
        f(head[0], hash, at + 37, size);
        at += 37 + u64::from(size);
    }
    at
}

/// Calls `f` with each pipeline's number and entry; where the last whole one
/// ends.
fn walk_pipelines(dir: &Path, mut f: impl FnMut(usize, &[u8])) -> u64 {
    let mut n = 0;
    walk_pipelines_at(dir, |_, entry| {
        f(n, entry);
        n += 1;
    })
}

/// Calls `f` with the offset of each pipeline's length prefix and the entry
/// that follows; where the last whole one ends.
fn walk_pipelines_at(dir: &Path, mut f: impl FnMut(u64, &[u8])) -> u64 {
    let bytes = std::fs::read(dir.join(PIPELINES)).unwrap_or_default();
    let mut at = 0;
    while let Some(head) = bytes.get(at..at + 4) {
        let size = u32::from_le_bytes([head[0], head[1], head[2], head[3]]) as usize;
        let Some(entry) = bytes.get(at + 4..at + 4 + size) else { break };
        f(at as u64, entry);
        at += 4 + size;
    }
    at as u64
}

/// A pipeline's key, as the early list has it.
fn recipe_key(entry: &[u8]) -> String {
    entry.get(..16).unwrap_or_default().iter().map(|b| format!("{b:02x}")).collect()
}

/// The key and the offset in the book of each pipeline known in `dir`, in
/// recorded order (numbers as in [`keys`]): what a warm worker is given so
/// that it reads only its own recipes ([`make_selected`]).
pub fn keys_and_offsets(dir: &Path) -> Vec<(String, u64)> {
    let mut all = Vec::new();
    walk_pipelines_at(dir, |at, e| all.push((recipe_key(e), at)));
    all
}

/// How many pipelines are known in `dir`.
pub fn count(dir: &Path) -> usize {
    let mut n = 0;
    walk_pipelines(dir, |_, _| n += 1);
    n
}

/// The key of each pipeline known in `dir`, as the early list has it.
pub fn keys(dir: &Path) -> Vec<String> {
    let mut all = Vec::new();
    walk_pipelines(dir, |_, e| all.push(recipe_key(e)));
    all
}

/// What a driver's cached pipelines depend on besides the title's: the
/// translator with its settings, and the driver.
pub fn fingerprint() -> String {
    let mut h = blake3::Hasher::new();
    h.update(&crate::shader_cache::translation());
    if let Some(host) = crate::host::host() {
        h.update(&host.driver().to_le_bytes());
    }
    h.finalize().to_hex()[..16].to_owned()
}

/// What a driver's cached pipelines depend on besides what is in each of them
/// (its name, [`names`]): the driver and the canonical static-sampler order
/// (`samplers-v5-seed-slots` / `samplers::mark`). Not the translator: a
/// pipeline whose translated code a change of the translator or of its
/// settings left as it was keeps its name, and the driver keeps it by what is
/// in it.
pub fn made_for(dir: &Path) -> String {
    let mut h = blake3::Hasher::new();
    h.update(b"by name\n");
    if let Some(host) = crate::host::host() {
        h.update(&host.driver().to_le_bytes());
    }
    if super::samplers::on() {
        h.update(b"samplers-on\n");
        h.update(&[
            super::samplers::first(),
            u8::from(super::samplers::slot_tag_on()),
            u8::from(super::samplers::seed_on()),
        ]);
        if let Some(mark) = super::samplers::mark(dir) {
            h.update(mark.as_bytes());
        }
    }
    h.finalize().to_hex()[..16].to_owned()
}

/// The name of the host adapter this process makes pipelines on (empty if
/// unknown).
pub fn card_name() -> String {
    use windows::Win32::Graphics::Dxgi::{
        CreateDXGIFactory2, DXGI_CREATE_FACTORY_FLAGS, IDXGIAdapter1, IDXGIFactory4,
    };
    let Some(host) = crate::host::host() else { return String::new() };
    // SAFETY: plain DXGI queries on the live host device's adapter LUID.
    unsafe {
        let luid = host.device.GetAdapterLuid();
        let Ok(factory) = CreateDXGIFactory2::<IDXGIFactory4>(DXGI_CREATE_FACTORY_FLAGS(0)) else {
            return String::new();
        };
        let Ok(adapter) = factory.EnumAdapterByLuid::<IDXGIAdapter1>(luid) else {
            return String::new();
        };
        let Ok(desc) = adapter.GetDesc1() else {
            return String::new();
        };
        let len = desc.Description.iter().position(|&c| c == 0).unwrap_or(desc.Description.len());
        String::from_utf16_lossy(&desc.Description[..len])
    }
}

/// The library name of each pipeline of `which` (numbers in the file), in
/// that order, as this process makes it (`HostPipeline::name_of`): the hash
/// of its translated code, root signature and graphics state. `None` where
/// it has no host pipeline here (a translation that fails, a stage the host
/// lacks). Named on `threads` threads; nothing is compiled.
pub fn names(dir: &Path, which: &[usize], threads: usize) -> Vec<Option<String>> {
    if which.is_empty() {
        return Vec::new();
    }
    let mut places = HashMap::new();
    walk_shaders(dir, |_, hash, at, len| {
        places.insert(hash, (at, len));
    });
    let wanted: HashMap<usize, usize> = which.iter().enumerate().map(|(i, &n)| (n, i)).collect();
    let mut entries = vec![Vec::new(); which.len()];
    walk_pipelines(dir, |n, bytes| {
        if let Some(&i) = wanted.get(&n) {
            entries[i] = bytes.to_vec();
        }
    });
    let threads = threads.clamp(1, which.len().max(1));
    let (places, entries) = (&places, &entries);
    let mut named = vec![None; which.len()];
    std::thread::scope(|s| {
        let workers: Vec<_> = (0..threads)
            .map(|t| {
                s.spawn(move || {
                    let Ok(mut file) = std::fs::File::open(dir.join(SHADERS)) else { return Vec::new() };
                    let mut read = |hash: &[u8; 32]| {
                        let &(at, len) = places.get(hash)?;
                        let mut bytes = vec![0; len as usize];
                        file.seek(SeekFrom::Start(at)).ok()?;
                        file.read_exact(&mut bytes).ok()?;
                        Some(bytes)
                    };
                    (t..entries.len())
                        .step_by(threads)
                        .map(|i| {
                            let name = parse(&entries[i], &mut read).and_then(|(shaders, g)| {
                                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                    HostPipeline::name_of(&shaders, g.as_deref())
                                }))
                                .ok()
                                .flatten()
                            });
                            (i, name)
                        })
                        .collect()
                })
            })
            .collect();
        for worker in workers {
            for (i, name) in worker.join().unwrap_or_default() {
                named[i] = name;
            }
        }
    });
    named
}

/// The translations of earlier runs are in `dir` (the pipeline library is
/// not used: what is made here is the driver's to keep).
pub fn use_translations(dir: PathBuf) {
    crate::shader_cache::use_shader_cache(dir);
}

/// Lets the host pipeline library in `dir` (a cache's `pipelines` folder)
/// go once if it does not fit the list of static samplers beside it (no
/// mark, or another order): `victory warm` asks before making anything, so
/// that the drop happens there and not in a play launch. True if let go.
pub fn let_go_unfit_library(dir: &Path) -> bool {
    super::library::let_go_if_unfit(dir)
}

/// Makes the host pipelines of those of `which` (numbers in the file) and
/// lets each go again: the driver's cache on disk keeps them. `each` is told
/// the number before, and what came of it after: milliseconds and whether
/// there is one.
pub fn make(dir: &Path, which: &[usize], mut each: impl FnMut(usize, Option<(f64, bool)>)) {
    let mut places = HashMap::new();
    walk_shaders(dir, |stage, hash, at, len| drop(places.insert(hash, (stage, at, len))));
    let Ok(mut file) = std::fs::File::open(dir.join(SHADERS)) else { return };
    let wanted: HashSet<usize> = which.iter().copied().collect();
    let mut entries = HashMap::new();
    walk_pipelines(dir, |n, bytes| {
        if wanted.contains(&n) {
            entries.insert(n, bytes.to_vec());
        }
    });
    let mut read = |hash: &[u8; 32]| {
        let &(_, at, len) = places.get(hash)?;
        let mut bytes = vec![0; len as usize];
        file.seek(SeekFrom::Start(at)).ok()?;
        file.read_exact(&mut bytes).ok()?;
        Some(bytes)
    };
    for n in which {
        let Some(entry) = entries.get(n) else { continue };
        each(*n, None);
        let began = std::time::Instant::now();
        let made = parse(entry, &mut read)
            .and_then(|(shaders, g)| HostPipeline::new(&shaders, g.as_deref()))
            .is_some();
        each(*n, Some((began.elapsed().as_secs_f64() * 1e3, made)));
    }
}

/// A recipe the warm command selected, in the book it scanned.
pub struct WarmRecipe<'a> {
    pub index: usize,
    pub offset: u64,
    pub key: &'a str,
}

/// Loads only this worker's recipes, in request order. The keys are checked
/// before any work is reported, so a changed book is a setup error, not a
/// bad shader (Vice-Tay #215).
fn requested_pipelines(dir: &Path, which: &[WarmRecipe<'_>]) -> io::Result<Vec<Vec<u8>>> {
    let mut book = std::fs::File::open(dir.join(PIPELINES))?;
    let len = book.metadata()?.len();
    which
        .iter()
        .map(|recipe| {
            let Some(body) = recipe.offset.checked_add(4).filter(|&at| at <= len) else {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "pipeline recipe offset past end of book"));
            };
            book.seek(SeekFrom::Start(recipe.offset))?;
            let mut head = [0; 4];
            book.read_exact(&mut head)?;
            let size = u32::from_le_bytes(head);
            if u64::from(size) > len - body {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "incomplete pipeline recipe"));
            }
            let mut entry = vec![0; size as usize];
            book.read_exact(&mut entry)?;
            if recipe_key(&entry) != recipe.key {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "pipeline book changed before the worker read it"));
            }
            Ok(entry)
        })
        .collect()
}

/// [`make`] for recipes given with their offsets and keys: reads only those
/// from the book (the whole book, some 50 MB, was read by every worker), in
/// request order; `each` is told each recipe's number as [`make`] does.
pub fn make_selected(
    dir: &Path,
    which: &[WarmRecipe<'_>],
    mut each: impl FnMut(usize, Option<(f64, bool)>),
) -> io::Result<()> {
    let entries = requested_pipelines(dir, which)?;
    let mut places = HashMap::new();
    walk_shaders(dir, |stage, hash, at, len| {
        places.insert(hash, (stage, at, len));
    });
    let mut file = std::fs::File::open(dir.join(SHADERS))?;
    let mut read = |hash: &[u8; 32]| {
        let &(_, at, len) = places.get(hash)?;
        let mut bytes = vec![0; len as usize];
        file.seek(SeekFrom::Start(at)).ok()?;
        file.read_exact(&mut bytes).ok()?;
        Some(bytes)
    };
    for (recipe, entry) in which.iter().zip(&entries) {
        each(recipe.index, None);
        let began = std::time::Instant::now();
        let made = parse(entry, &mut read)
            .and_then(|(shaders, g)| HostPipeline::new(&shaders, g.as_deref()))
            .is_some();
        each(recipe.index, Some((began.elapsed().as_secs_f64() * 1e3, made)));
    }
    Ok(())
}

#[allow(clippy::type_complexity)]
fn parse(
    entry: &[u8],
    read: &mut impl FnMut(&[u8; 32]) -> Option<Vec<u8>>,
) -> Option<(Vec<Arc<Shader>>, Option<Box<GraphicsState>>)> {
    let mut rest = entry.get(16..)?;
    let (&count, after) = rest.split_first()?;
    rest = after;
    let mut shaders = Vec::new();
    for _ in 0..count {
        let (head, after) = rest.split_first_chunk::<33>()?;
        rest = after;
        let mut hash = [0; 32];
        hash.copy_from_slice(&head[1..]);
        shaders.push(super::shader(STAGES.get(usize::from(head[0]))?, &read(&hash)?));
    }
    let (&graphics, rest) = rest.split_first()?;
    let g = match graphics {
        0 => None,
        _ => Some(Box::new(GraphicsState::get(rest)?)),
    };
    Some((shaders, g))
}

/// Calls `$f` with each number of a graphics state but its input elements',
/// as a place of 32 bits, in one order.
macro_rules! numbers {
    ($g:expr, $f:ident) => {{
        $f!($g.blend.AlphaToCoverageEnable.0);
        $f!($g.blend.IndependentBlendEnable.0);
        for t in &mut $g.blend.RenderTarget {
            $f!(t.BlendEnable.0);
            $f!(t.LogicOpEnable.0);
            $f!(t.SrcBlend.0);
            $f!(t.DestBlend.0);
            $f!(t.BlendOp.0);
            $f!(t.SrcBlendAlpha.0);
            $f!(t.DestBlendAlpha.0);
            $f!(t.BlendOpAlpha.0);
            $f!(t.LogicOp.0);
            $f!(t.RenderTargetWriteMask);
        }
        $f!($g.sample_mask);
        $f!($g.rasterizer.FillMode.0);
        $f!($g.rasterizer.CullMode.0);
        $f!($g.rasterizer.FrontCounterClockwise.0);
        $f!($g.rasterizer.DepthBias);
        $f!($g.rasterizer.DepthClipEnable.0);
        $f!($g.rasterizer.MultisampleEnable.0);
        $f!($g.rasterizer.AntialiasedLineEnable.0);
        $f!($g.rasterizer.ForcedSampleCount);
        $f!($g.rasterizer.ConservativeRaster.0);
        $f!($g.depth.DepthEnable.0);
        $f!($g.depth.DepthWriteMask.0);
        $f!($g.depth.DepthFunc.0);
        $f!($g.depth.StencilEnable.0);
        $f!($g.depth.StencilReadMask);
        $f!($g.depth.StencilWriteMask);
        for face in [&mut $g.depth.FrontFace, &mut $g.depth.BackFace] {
            $f!(face.StencilFailOp.0);
            $f!(face.StencilDepthFailOp.0);
            $f!(face.StencilPassOp.0);
            $f!(face.StencilFunc.0);
        }
        $f!($g.strip_cut.0);
        $f!($g.topology.0);
        $f!($g.targets.NumRenderTargets);
        for format in &mut $g.targets.RTFormats {
            $f!(format.0);
        }
        $f!($g.depth_format.0);
        $f!($g.samples.Count);
        $f!($g.samples.Quality);
    }};
}

impl GraphicsState {
    /// The state as bytes.
    fn put(&self, out: &mut Vec<u8>) {
        out.push(u8::from(self.depth_bounds));
        for f in [self.rasterizer.DepthBiasClamp, self.rasterizer.SlopeScaledDepthBias] {
            out.extend(f.to_le_bytes());
        }
        let mut plain = GraphicsState {
            blend: self.blend,
            sample_mask: self.sample_mask,
            rasterizer: self.rasterizer,
            depth: self.depth,
            strip_cut: self.strip_cut,
            topology: self.topology,
            targets: self.targets,
            depth_format: self.depth_format,
            samples: self.samples,
            ..Default::default()
        };
        macro_rules! write {
            ($x:expr) => {
                out.extend(($x as u32).to_le_bytes())
            };
        }
        numbers!(plain, write);
        out.push(self.inputs.len() as u8);
        for (e, name) in self.inputs.iter().zip(&self.names) {
            let name = name.as_bytes();
            out.push(name.len() as u8);
            out.extend(name);
            for v in [
                e.SemanticIndex,
                e.Format.0 as u32,
                e.InputSlot,
                e.AlignedByteOffset,
                e.InputSlotClass.0 as u32,
                e.InstanceDataStepRate,
            ] {
                out.extend(v.to_le_bytes());
            }
        }
    }

    fn get(bytes: &[u8]) -> Option<GraphicsState> {
        let mut g = GraphicsState::default();
        let (&bounds, mut rest) = bytes.split_first()?;
        g.depth_bounds = bounds != 0;
        let mut next = || {
            let (head, after) = rest.split_first_chunk::<4>()?;
            rest = after;
            Some(u32::from_le_bytes(*head))
        };
        g.rasterizer.DepthBiasClamp = f32::from_bits(next()?);
        g.rasterizer.SlopeScaledDepthBias = f32::from_bits(next()?);
        macro_rules! read {
            ($x:expr) => {
                $x = next()? as _
            };
        }
        numbers!(g, read);
        let (&count, mut rest) = rest.split_first()?;
        let mut elements = Vec::new();
        for _ in 0..count {
            let (&len, after) = rest.split_first()?;
            let (name, after) = after.split_at_checked(usize::from(len))?;
            let (numbers, after) = after.split_first_chunk::<24>()?;
            rest = after;
            let mut v = [0u32; 6];
            for (v, b) in v.iter_mut().zip(numbers.chunks_exact(4)) {
                *v = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
            }
            elements.push((CString::new(name).ok()?, v));
        }
        g.names = elements.iter().map(|e| e.0.clone()).collect();
        g.inputs = g
            .names
            .iter()
            .zip(&elements)
            .map(|(name, (_, v))| D3D12_INPUT_ELEMENT_DESC {
                SemanticName: PCSTR(name.as_ptr().cast()),
                SemanticIndex: v[0],
                Format: DXGI_FORMAT(v[1] as i32),
                InputSlot: v[2],
                AlignedByteOffset: v[3],
                InputSlotClass: D3D12_INPUT_CLASSIFICATION(v[4] as i32),
                InstanceDataStepRate: v[5],
            })
            .collect();
        Some(g)
    }
}

/// PIPE-SPEED-1 (`VICTORY_EARLY_SEED=<file>`): the early list as hashes
/// only, so that a cache with no early list of its own (a new user, or a
/// cache made fresh) starts these pipelines at the title's creation as one
/// that has run before does. Each entry: the pipeline's key (as the early
/// list has it), how long it took to make if it took long (the slow list),
/// whether it has graphics state, and its shaders' stages and hashes. No
/// shader code, no graphics state: the containers come from the user's own
/// game files when the title creates the pipeline.
///
/// File: `VSEED` 1 0 0, a little-endian u32 count, then per entry the key
/// (16 bytes), the ms (u32), the graphics flag (u8), the shader count (u8)
/// and per shader its stage number (u8, as in `known-pipelines.bin`) and
/// hash (32 bytes). A torn end is not read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SeedEntry {
    pub key: [u8; 16],
    pub slow_ms: u32,
    pub graphics: bool,
    pub shaders: Vec<(u8, [u8; 32])>,
}

const SEED_MAGIC: &[u8; 8] = b"VSEED\x01\0\0";

impl SeedEntry {
    /// The key as the early list has it.
    pub fn key_hex(&self) -> String {
        self.key.iter().map(|b| format!("{b:02x}")).collect()
    }
}

/// A key of the early list as its 16 bytes.
fn key_bytes(key: &str) -> Option<[u8; 16]> {
    let key = key.trim();
    if key.len() != 32 {
        return None;
    }
    let mut id = [0u8; 16];
    for (at, b) in id.iter_mut().enumerate() {
        *b = u8::from_str_radix(key.get(2 * at..2 * at + 2)?, 16).ok()?;
    }
    Some(id)
}

/// The seed file's bytes.
pub fn encode_seed(entries: &[SeedEntry]) -> Vec<u8> {
    let mut out = SEED_MAGIC.to_vec();
    out.extend((entries.len() as u32).to_le_bytes());
    for e in entries {
        out.extend(e.key);
        out.extend(e.slow_ms.to_le_bytes());
        out.push(u8::from(e.graphics));
        let n = e.shaders.len().min(255);
        out.push(n as u8);
        for (stage, hash) in &e.shaders[..n] {
            out.push(*stage);
            out.extend(hash);
        }
    }
    out
}

/// The entries of a seed file (`None`: not one); a torn end is left out.
pub fn decode_seed(bytes: &[u8]) -> Option<Vec<SeedEntry>> {
    if bytes.get(..8)? != SEED_MAGIC {
        return None;
    }
    let count = u32::from_le_bytes(bytes.get(8..12)?.try_into().ok()?) as usize;
    let mut at = 12;
    let mut out = Vec::with_capacity(count.min(1 << 20));
    for _ in 0..count {
        let Some(head) = bytes.get(at..at + 22) else { break };
        let n = usize::from(head[21]);
        let Some(shaders) = bytes.get(at + 22..at + 22 + 33 * n) else { break };
        out.push(SeedEntry {
            key: head[..16].try_into().ok()?,
            slow_ms: u32::from_le_bytes(head[16..20].try_into().ok()?),
            graphics: head[20] != 0,
            shaders: shaders
                .chunks_exact(33)
                .map(|c| (c[0], c[1..].try_into().unwrap_or([0; 32])))
                .collect(),
        });
        at += 22 + 33 * n;
    }
    Some(out)
}

/// The hashes of a book entry (`known-pipelines.bin`): its shaders' stages
/// and hashes and whether it has graphics state; the state itself is not
/// read.
fn entry_hashes(entry: &[u8]) -> Option<(Vec<(u8, [u8; 32])>, bool)> {
    let n = usize::from(*entry.get(16)?);
    let mut shaders = Vec::with_capacity(n);
    for i in 0..n {
        let at = 17 + 33 * i;
        let s = entry.get(at..at + 33)?;
        shaders.push((s[0], s[1..].try_into().ok()?));
    }
    Some((shaders, *entry.get(17 + 33 * n)? != 0))
}

/// The seed of the early list `early` (a key a line) and the slow list
/// `slow` (`key ms` a line), with the shaders the book in `dir` has for
/// each key (none for a key it does not have); and how many keys the book
/// did not have. In the early list's order.
pub fn seed_from(dir: &Path, early: &str, slow: &str) -> (Vec<SeedEntry>, usize) {
    let mut slow_ms: HashMap<[u8; 16], u32> = HashMap::new();
    for (key, ms) in slow.lines().filter_map(|l| l.split_once(' ')) {
        if let (Some(key), Ok(ms)) = (key_bytes(key), ms.trim().parse::<u64>()) {
            let ms = ms.min(u64::from(u32::MAX)) as u32;
            let known = slow_ms.entry(key).or_insert(0);
            *known = (*known).max(ms);
        }
    }
    let mut book: HashMap<[u8; 16], (Vec<(u8, [u8; 32])>, bool)> = HashMap::new();
    walk_pipelines(dir, |_, e| {
        if let (Some(key), Some(h)) = (e.first_chunk::<16>(), entry_hashes(e)) {
            book.entry(*key).or_insert(h);
        }
    });
    let mut seen = HashSet::new();
    let mut missing = 0;
    let entries = early
        .lines()
        .filter_map(key_bytes)
        .filter(|k| seen.insert(*k))
        .map(|key| {
            let (shaders, graphics) = book.get(&key).cloned().unwrap_or_else(|| {
                missing += 1;
                (Vec::new(), true)
            });
            SeedEntry { key, slow_ms: slow_ms.get(&key).copied().unwrap_or(0), graphics, shaders }
        })
        .collect();
    (entries, missing)
}

victory_core::launch_var!("VICTORY_EARLY_SEED", "", "The early-seed file of pipelines to start early (unset: none)");

/// The entries of `VICTORY_EARLY_SEED`'s file, read once (none unset or
/// unreadable, said once).
pub(crate) fn seed() -> &'static [SeedEntry] {
    static SEED: OnceLock<Vec<SeedEntry>> = OnceLock::new();
    SEED.get_or_init(|| {
        let Some(path) = std::env::var_os("VICTORY_EARLY_SEED").filter(|p| !p.is_empty()) else {
            return Vec::new();
        };
        let path = PathBuf::from(path);
        match std::fs::read(&path).ok().as_deref().and_then(decode_seed) {
            Some(entries) => {
                tracing::info!(
                    file = %path.display(),
                    pipelines = entries.len(),
                    slow = entries.iter().filter(|e| e.slow_ms > 0).count(),
                    compute = entries.iter().filter(|e| !e.graphics).count(),
                    "early list seed read (VICTORY_EARLY_SEED)"
                );
                entries
            }
            None => {
                tracing::warn!(file = %path.display(), "early list seed not read: no such file, or not a seed (VICTORY_EARLY_SEED)");
                Vec::new()
            }
        }
    })
}

/// One pipeline of the books for the prefetch (PIPE-SPEED-2): the key the
/// book has for it, and what it is made from.
pub(super) struct Recipe {
    pub(super) key: String,
    pub(super) shaders: Vec<Arc<Shader>>,
    pub(super) graphics: Option<Box<GraphicsState>>,
}

/// What [`recipes`] found: the books read, the wanted keys they had, those
/// whose shaders no book had, and those that did not parse.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct RecipeCount {
    pub(super) books: usize,
    pub(super) found: usize,
    pub(super) no_shader: usize,
    pub(super) bad: usize,
}

/// PIPE-SPEED-2 (trustno1 #1268's prefetch, on several books): the pipelines
/// of the books in `dirs` (each a folder with `known-pipelines.bin` and
/// `known-shaders.bin`; read only) whose keys `wanted` holds, once each (the
/// first book that has a key gives it), in the books' order. A shader may
/// come from any of the books. Shaders are the shared containers
/// ([`super::shader`]), so a container met in several pipelines is one.
pub(super) fn recipes(dirs: &[PathBuf], wanted: &HashSet<String>) -> (Vec<Recipe>, RecipeCount) {
    let mut count = RecipeCount::default();
    let mut places: HashMap<[u8; 32], (usize, u64, u32)> = HashMap::new();
    for (n, dir) in dirs.iter().enumerate() {
        walk_shaders(dir, |_, hash, at, len| {
            places.entry(hash).or_insert((n, at, len));
        });
    }
    let mut files: Vec<Option<std::fs::File>> = dirs.iter().map(|d| std::fs::File::open(d.join(SHADERS)).ok()).collect();
    let mut read = |hash: &[u8; 32]| {
        let &(n, at, len) = places.get(hash)?;
        let file = files.get_mut(n)?.as_mut()?;
        let mut bytes = vec![0; len as usize];
        file.seek(SeekFrom::Start(at)).ok()?;
        file.read_exact(&mut bytes).ok()?;
        Some(bytes)
    };
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for dir in dirs {
        let mut entries = Vec::new();
        let end = walk_pipelines(dir, |_, bytes| {
            let key = recipe_key(bytes);
            if wanted.contains(&key) && !seen.contains(&key) {
                seen.insert(key.clone());
                entries.push((key, bytes.to_vec()));
            }
        });
        count.books += usize::from(end > 0);
        for (key, entry) in entries {
            count.found += 1;
            if entry_hashes(&entry).is_some_and(|(shaders, _)| shaders.iter().any(|(_, h)| !places.contains_key(h))) {
                count.no_shader += 1;
                continue;
            }
            match parse(&entry, &mut read) {
                Some((shaders, graphics)) => out.push(Recipe { key, shaders, graphics }),
                None => count.bad += 1,
            }
        }
    }
    (out, count)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// PIPE-SPEED-2: the prefetch reads the wanted pipelines of two books
    /// once each (the first book's), shaders from either book; a pipeline
    /// whose shader no book has is counted and left out.
    #[test]
    fn recipes_come_from_several_books_once_each() {
        let (one, two) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let shader_file = |items: &[(u8, u8, &[u8])]| {
            let mut out = Vec::new();
            for &(stage, h, code) in items {
                out.push(stage);
                out.extend([h; 32]);
                out.extend((code.len() as u32).to_le_bytes());
                out.extend(code);
            }
            out
        };
        let entry = |key: u8, shaders: &[(u8, u8)]| {
            let mut e = vec![key; 16];
            e.push(shaders.len() as u8);
            for &(stage, h) in shaders {
                e.push(stage);
                e.extend([h; 32]);
            }
            e.push(1);
            GraphicsState { sample_mask: u32::from(key), ..Default::default() }.put(&mut e);
            let mut out = (e.len() as u32).to_le_bytes().to_vec();
            out.extend(e);
            out
        };
        std::fs::write(one.path().join(SHADERS), shader_file(&[(1, 1, b"pipespeed2-ps-one")])).unwrap();
        std::fs::write(two.path().join(SHADERS), shader_file(&[(0, 2, b"pipespeed2-vs-two")])).unwrap();
        let mut book = entry(0xa1, &[(0, 2), (1, 1)]);
        book.extend(entry(0xa2, &[(1, 7)]));
        book.extend(entry(0xa3, &[(1, 1)]));
        std::fs::write(one.path().join(PIPELINES), &book).unwrap();
        let mut other = entry(0xa1, &[(1, 1)]);
        other.extend(entry(0xa4, &[(0, 2)]));
        std::fs::write(two.path().join(PIPELINES), &other).unwrap();
        let wanted: HashSet<String> = [0xa1u8, 0xa2, 0xa4, 0xa5].iter().map(|b| format!("{b:02x}").repeat(16)).collect();
        let dirs = [one.path().to_path_buf(), two.path().to_path_buf()];
        let (got, count) = recipes(&dirs, &wanted);
        assert_eq!(count, RecipeCount { books: 2, found: 3, no_shader: 1, bad: 0 });
        let keys: Vec<&str> = got.iter().map(|r| r.key.as_str()).collect();
        assert_eq!(keys, ["a1".repeat(16), "a4".repeat(16)]);
        assert_eq!(got[0].shaders.len(), 2, "the first book's recipe, shaders from both books");
        assert_eq!(got[0].shaders[0].stage, "vertex");
        assert_eq!(got[0].graphics.as_ref().unwrap().sample_mask, 0xa1);
        assert!(Arc::ptr_eq(&got[0].shaders[0], &got[1].shaders[0]), "one shared container");
        assert_eq!(recipes(&[], &wanted).1, RecipeCount::default());
    }

    /// PIPE-SPEED-1: a seed made from the early and slow lists and the book
    /// holds the keys in the list's order, once each, with the book's
    /// hashes and the slowest time, and comes back from its bytes as it
    /// was; a torn end or another file is not read.
    #[test]
    fn a_seed_is_made_from_the_lists_and_the_book_and_read_back() {
        let dir = tempfile::tempdir().unwrap();
        let entry = |key: u8, shaders: &[(u8, u8)], graphics: bool| {
            let mut e = vec![key; 16];
            e.push(shaders.len() as u8);
            for &(stage, h) in shaders {
                e.push(stage);
                e.extend([h; 32]);
            }
            e.push(u8::from(graphics));
            if graphics {
                e.extend([0xee; 40]); // the state: not read
            }
            let mut out = (e.len() as u32).to_le_bytes().to_vec();
            out.extend(e);
            out
        };
        let mut book = entry(0xaa, &[(0, 1), (1, 2)], true);
        book.extend(entry(0xbb, &[(5, 3)], false));
        std::fs::write(dir.path().join(PIPELINES), &book).unwrap();
        let (a, b, c) = ("aa".repeat(16), "bb".repeat(16), "cc".repeat(16));
        let early = format!("{b}\n{a}\n\nnot a key\n{c}\n{b}\n");
        let slow = format!("{b} 1200\n{b} 6100\n{a} x\n");
        let (entries, missing) = seed_from(dir.path(), &early, &slow);
        assert_eq!(missing, 1);
        assert_eq!(entries.iter().map(SeedEntry::key_hex).collect::<Vec<_>>(), [b.clone(), a.clone(), c.clone()]);
        assert_eq!(entries[0], SeedEntry { key: [0xbb; 16], slow_ms: 6100, graphics: false, shaders: vec![(5, [3; 32])] });
        assert_eq!(entries[1].shaders, vec![(0, [1; 32]), (1, [2; 32])]);
        assert!(entries[1].graphics && entries[1].slow_ms == 0);
        assert!(entries[2].shaders.is_empty());
        let bytes = encode_seed(&entries);
        assert_eq!(decode_seed(&bytes).unwrap(), entries);
        assert_eq!(decode_seed(&bytes[..bytes.len() - 1]).unwrap(), entries[..2]);
        assert!(decode_seed(b"VSEED\x02\0\0\0\0\0\0").is_none());
        assert!(decode_seed(&[]).is_none());
        assert_eq!(key_bytes(&a), Some([0xaa; 16]));
        assert!(key_bytes("aa").is_none() && key_bytes(&"zz".repeat(16)).is_none());
    }

    #[test]
    fn a_state_comes_back_as_it_was() {
        let mut g = GraphicsState { sample_mask: 7, depth_bounds: true, ..Default::default() };
        g.rasterizer.DepthBias = -3;
        g.rasterizer.SlopeScaledDepthBias = 1.25;
        g.blend.RenderTarget[3].RenderTargetWriteMask = 5;
        g.depth.StencilReadMask = 9;
        g.targets.NumRenderTargets = 2;
        g.targets.RTFormats[1] = DXGI_FORMAT_R8_UNORM;
        g.depth_format = DXGI_FORMAT_D32_FLOAT;
        g.names = vec![CString::new("POSITION").unwrap(), CString::new("T").unwrap()];
        g.inputs = g
            .names
            .iter()
            .enumerate()
            .map(|(n, name)| D3D12_INPUT_ELEMENT_DESC {
                SemanticName: PCSTR(name.as_ptr().cast()),
                SemanticIndex: n as u32,
                Format: DXGI_FORMAT_R32G32_FLOAT,
                InputSlot: 2,
                AlignedByteOffset: D3D12_APPEND_ALIGNED_ELEMENT,
                InputSlotClass: D3D12_INPUT_CLASSIFICATION_PER_INSTANCE_DATA,
                InstanceDataStepRate: 4,
            })
            .collect();
        let mut bytes = Vec::new();
        g.put(&mut bytes);
        let back = GraphicsState::get(&bytes).expect("whole");
        assert_eq!(back.describe(), g.describe());
        assert!(GraphicsState::get(&bytes[..bytes.len() - 1]).is_none());
        assert!(GraphicsState::get(&bytes[..9]).is_none());
    }

    /// Vice-Tay #215: a worker reads its recipes by offset, in request
    /// order, and a recipe whose key is not the one at its offset, or an
    /// offset past the book's last whole recipe, is an error.
    #[test]
    fn a_warm_worker_reads_selected_recipes_in_request_order() {
        let dir = tempfile::tempdir().unwrap();
        let mut bytes = Vec::new();
        for (byte, size) in [(1, 18u32), (2, 240), (3, 51)] {
            bytes.extend(size.to_le_bytes());
            bytes.extend(vec![byte; size as usize]);
        }
        bytes.extend(100u32.to_le_bytes()); // interrupted append
        std::fs::write(dir.path().join(PIPELINES), &bytes).unwrap();
        let entries = keys_and_offsets(dir.path());
        assert_eq!(entries.len(), 3);
        assert_eq!(entries.iter().map(|e| e.0.clone()).collect::<Vec<_>>(), keys(dir.path()));
        let request = |index: usize| WarmRecipe { index, offset: entries[index].1, key: &entries[index].0 };
        let which = [request(2), request(0), request(2)];
        assert_eq!(requested_pipelines(dir.path(), &which).unwrap(), [vec![3; 51], vec![1; 18], vec![3; 51]]);

        let mut stale = [request(0)];
        stale[0].offset = entries[1].1;
        assert_eq!(requested_pipelines(dir.path(), &stale).unwrap_err().kind(), io::ErrorKind::InvalidData);
        stale[0].offset = (bytes.len() - 4) as u64;
        assert_eq!(requested_pipelines(dir.path(), &stale).unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn a_torn_end_is_not_read() {
        let dir = std::env::temp_dir().join(format!("victory-known-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut bytes = Vec::new();
        for n in 0..3u8 {
            bytes.extend(20u32.to_le_bytes());
            bytes.extend([n; 20]);
        }
        std::fs::write(dir.join(PIPELINES), &bytes[..bytes.len() - 5]).unwrap();
        assert_eq!(count(&dir), 2);
        assert_eq!(keys(&dir)[1], "01".repeat(16));
        assert_eq!(walk_pipelines(&dir, |_, _| ()), 48);
        let mut shader = vec![5u8];
        shader.extend([9; 32]);
        shader.extend(4u32.to_le_bytes());
        shader.extend([1, 2, 3, 4]);
        let one = shader.len() as u64;
        shader.extend_from_slice(&shader.clone()[..20]);
        std::fs::write(dir.join(SHADERS), &shader).unwrap();
        let mut seen = Vec::new();
        assert_eq!(walk_shaders(&dir, |stage, hash, at, len| seen.push((stage, hash[0], at, len))), one);
        assert_eq!(seen, [(5, 9, 37, 4)]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
