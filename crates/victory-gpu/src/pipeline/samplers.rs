//! The order in which the host first sees the different static samplers,
//! kept the same in every launch.
//!
//! What was measured (issue #1459; RTX 3090 Ti, driver 616.92, the Series S
//! profile, the prologue's cell): the title's picture depended on which
//! launches had filled the pipeline library. One more static sampler unlike
//! the title's own, in a root signature made before the title's and never
//! bound, was enough to give the main character bright yellow hair and a
//! wall lit in blocks for the whole run, 20 runs of 20, where a launch
//! without it showed dark hair and an evenly dark wall, 12 of 12. A sampler
//! equal to one of the title's in all a filter makes use of did nothing.
//! The same build with the same switches showed the wrong picture on a
//! library that launches of another configuration had filled, and the right
//! one from an empty library and from the library that launch left.
//!
//! The reading that fits all of it: the host numbers the different static
//! samplers of a device in the order they are first made, a compiled
//! pipeline names them by number, and a pipeline kept in the library keeps
//! the numbers of the launch that compiled it. A launch that makes its
//! static samplers in another order then loads pipelines that sample with
//! the wrong ones (the title's shadow lookups without their comparison,
//! for one). The library's own check passes: the descriptions are equal.
//!
//! So the order is made the same in every launch. The samplers this cache
//! has ever seen are listed in a file beside the library, in the order they
//! were first made, and before the first root signature of a launch each of
//! them is made again in that order, alone in a root signature that lives
//! for the whole run. A sampler not in the list yet goes to its end, and
//! its own root signature is made under the same lock before the one that
//! asked for it, so the file's order is the host's.
//!
//! A library filled before there was a list is not used: its pipelines may
//! carry any order (`crate::pipeline::library`).
//!
//! That order is of the static samplers among themselves only. Measured on
//! 30 Nov 2026 (RTX 5080, the Series S profile, the same build and the same
//! shader cache): a launch that loaded about 4,100 pipelines from a library
//! filled by the launch before drew wrong (flat mirror water with triangle
//! lines, smooth clouds, triangle reflections on glasses, darker people),
//! and the next launch with no library at all (`VICTORY_LIBRARY=0`) drew
//! right. Both made the list's 26 samplers in the same order before any
//! other sampler. The launch that filled the library had started from an
//! empty list and made those 26 one by one over minutes, with the title's
//! heap samplers (and our null ones) made in between. The reading that fits:
//! heap and static samplers take their numbers from one table, so a static
//! sampler's number depends on every sampler made before it.
//!
//! `VICTORY_SAMPLER_FIRST` (default 1): every sampler the layer makes, static
//! or in a descriptor heap ([`create_sampler`]), goes through one list
//! (`host-samplers.txt`) in the order it was first made. Right after the
//! device is made ([`device_made`]), before anything else, every listed one
//! is made again in that order: static ones alone in a root signature, heap
//! ones in a sampler heap of ours; both live for the run. A sampler not
//! listed yet is made at the list's end, under the lock, before the one that
//! asked for it. So the n-th different sampler the device sees is the same
//! one in every launch, whatever the title makes in between. The library's
//! mark is then of `samplers-v3`: a library filled before is let go once.
//! - `=2` (strict): besides, a pipeline whose root signature holds a static
//!   sampler that this launch added to the list is not stored in the library
//!   (the next launch makes that sampler first, then the pipeline, and
//!   stores it). For a host that numbers samplers some other way; it takes
//!   one launch more to fill the library.
//! - `=0`: as before (static samplers alone, `static-samplers.txt`, made at
//!   the first root signature, mark `samplers-v2`).
//!
//! `VICTORY_SAMPLER_ORDER=0`: nothing of this (as before).
//!
//! `VICTORY_SAMPLER_SEED` (default on; with `VICTORY_SAMPLER_FIRST` on): the
//! list was not enough in 0.4.5-dev.1. A first launch on an empty cache with
//! the frame generation plugin loaded made the title's samplers after the
//! plugin had the device (it makes objects of its own on it that never go
//! through the list); a warm launch makes the listed ones before the plugin.
//! The library stored by the first launch then held pipelines compiled under
//! other numbers than the warm launch gives, and the list's mark could not
//! tell (MEASURED: launches 193320 -> 193750). So:
//! - A fixed seed of 26 static samplers ([`SEED`], sorted; the measured set,
//!   and lxcky77's canonical seed, 2253923cd) is made first in every launch
//!   with a cache folder, then the cache's list without them, in its order.
//!   The file is rewritten in that order.
//! - Streamline gets the device later ([`plugin_handed_device`]): a static
//!   sampler new after that is late (as strict), so pipelines with it are not
//!   stored; the next launch lists it before the plugin.
//! - The marks are of `samplers-v5-seed` (`-slots`, `-strict`): a library of
//!   0.4.5-dev.1 is let go once, as nothing in it says whether the plugin was
//!   there when it was stored.
//! - `=0`: as 0.4.5-dev.1 (marks `samplers-v3`/`-v4-slots`; with
//!   `VICTORY_SAMPLER_SLOT_TAG=0` too, exactly 0.4.5-dev.1). Never in a
//!   launcher: as the first launch of this build it keeps a bad library.
//!
//! With no cache folder when the device is made the order still waits for
//! the first sampler (an order started without the folder could never take
//! it). Samplers made on the device by anything else than the layer and
//! Streamline (overlays, capture tools) are not seen.
//!
//! `VICTORY_SAMPLER_SLOT_TAG` (default on since 0.4.5-dev.2, `=0` off; only
//! with `VICTORY_SAMPLER_FIRST` on): the kept order holds within one cache folder,
//! but the driver keeps compiled pipelines of its own, by executable, and
//! finds one by the shader and the serialized root signature alone. Another
//! cache folder (a judge run's own `VICTORY_CACHE_DIR`), or a list made
//! anew, numbers the samplers otherwise with the same root signature, and
//! the driver may then hand back a pipeline compiled under the other
//! numbers (the poisoning of #1459 as measured on another PC). With the tag,
//! every root signature of a title pipeline with static samplers gets one
//! more root parameter that nothing binds or reads: one 32-bit constant in a
//! register space of its own (`0x0100_0000` and up), whose register and
//! space carry a hash of its samplers, their places in the list, and the
//! list up to the last of them. Two launches give the same root signature
//! only with the same list up to there, so the same numbers. The library's
//! mark is then of `samplers-v4-slots` (`-strict` with `=2`): a library of
//! untagged root signatures is let go once, and one of tagged ones is let go
//! when the tag is off again. No mark is shared between the two forms.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D::ID3DBlob;
use windows::Win32::Graphics::Direct3D12::*;

/// The list's file of static samplers alone (`VICTORY_SAMPLER_FIRST=0`),
/// beside the library's.
const LIST_FILE: &str = "static-samplers.txt";

/// The list's file of every sampler, static and heap ones
/// (`VICTORY_SAMPLER_FIRST` on), beside the library's.
const FIRST_FILE: &str = "host-samplers.txt";

/// A static sampler's state, without where a shader finds it (its register,
/// space and visibility): filter, three address modes, the bias's bits,
/// maximum anisotropy, comparison function, border colour, the bits of the
/// first and the last level.
type Key = [u32; 10];

/// A heap sampler's state: filter, three address modes, the bias's bits,
/// maximum anisotropy, comparison function, the bits of the four border
/// colour values, the bits of the first and the last level.
type HeapKey = [u32; 13];

/// One sampler of the list.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum Entry {
    Static(Key),
    Heap(HeapKey),
}

/// At most this many samplers are listed: the host takes 2,048 different
/// ones in all (2,032 static). A heap sampler past it is made unlisted.
const MOST: usize = 1_900;

/// Slots of each sampler heap of ours for the listed heap samplers.
const HEAP_CHUNK: u32 = 128;

/// The static samplers made first in every launch (`VICTORY_SAMPLER_SEED`),
/// sorted: the 26 of the title and the layer on the Series S profile, as
/// measured in the 30 Nov lists (`host-samplers.txt` of the good and the bad
/// cache: the same 26), and as lxcky77's canonical seed (2253923cd).
const SEED: [Key; 26] = [
    [0x00, 0x1, 0x1, 0x1, 0x0000_0000, 0x01, 0x1, 0x0, 0x0, 0x4140_0000],
    [0x00, 0x3, 0x3, 0x3, 0x0000_0000, 0x01, 0x1, 0x0, 0x0, 0x4140_0000],
    [0x00, 0x4, 0x4, 0x1, 0x0000_0000, 0x01, 0x1, 0x0, 0x0, 0x4140_0000],
    [0x00, 0x4, 0x4, 0x4, 0x0000_0000, 0x01, 0x1, 0x0, 0x0, 0x4140_0000],
    [0x14, 0x1, 0x1, 0x1, 0x0000_0000, 0x01, 0x1, 0x0, 0x0, 0x4140_0000],
    [0x14, 0x1, 0x1, 0x4, 0x0000_0000, 0x01, 0x1, 0x0, 0x0, 0x4140_0000],
    [0x14, 0x3, 0x3, 0x3, 0x0000_0000, 0x01, 0x1, 0x0, 0x0, 0x4140_0000],
    [0x14, 0x4, 0x4, 0x4, 0x0000_0000, 0x01, 0x1, 0x0, 0x0, 0x4140_0000],
    [0x15, 0x1, 0x1, 0x1, 0x0000_0000, 0x01, 0x1, 0x0, 0x0, 0x4140_0000],
    [0x15, 0x1, 0x1, 0x1, 0xbf00_0000, 0x01, 0x1, 0x0, 0x0, 0x4140_0000],
    [0x15, 0x3, 0x1, 0x1, 0x0000_0000, 0x01, 0x1, 0x0, 0x0, 0x4140_0000],
    [0x15, 0x3, 0x3, 0x1, 0x0000_0000, 0x01, 0x1, 0x0, 0x0, 0x4140_0000],
    [0x15, 0x3, 0x3, 0x1, 0x0000_0000, 0x10, 0x4, 0x2, 0x0, 0x7f7f_ffff],
    [0x15, 0x3, 0x3, 0x3, 0x0000_0000, 0x01, 0x1, 0x0, 0x0, 0x4140_0000],
    [0x15, 0x3, 0x4, 0x1, 0x0000_0000, 0x01, 0x1, 0x0, 0x0, 0x4140_0000],
    [0x15, 0x4, 0x4, 0x1, 0x0000_0000, 0x01, 0x1, 0x0, 0x0, 0x4140_0000],
    [0x15, 0x4, 0x4, 0x3, 0x0000_0000, 0x01, 0x1, 0x2, 0x0, 0x4140_0000],
    [0x15, 0x4, 0x4, 0x4, 0x0000_0000, 0x01, 0x1, 0x0, 0x0, 0x4140_0000],
    [0x15, 0x4, 0x4, 0x4, 0x0000_0000, 0x01, 0x1, 0x2, 0x0, 0x4140_0000],
    [0x55, 0x1, 0x1, 0x1, 0x0000_0000, 0x04, 0x1, 0x0, 0x0, 0x4140_0000],
    [0x55, 0x1, 0x1, 0x1, 0xbfc0_0000, 0x02, 0x1, 0x0, 0x0, 0x4140_0000],
    [0x55, 0x3, 0x3, 0x3, 0x0000_0000, 0x04, 0x1, 0x0, 0x0, 0x4140_0000],
    [0x55, 0x3, 0x3, 0x3, 0x0000_0000, 0x08, 0x1, 0x0, 0x0, 0x4140_0000],
    [0x55, 0x4, 0x4, 0x4, 0x0000_0000, 0x04, 0x1, 0x0, 0x0, 0x4140_0000],
    [0x95, 0x3, 0x3, 0x3, 0x0000_0000, 0x01, 0x4, 0x0, 0x0, 0x4140_0000],
    [0x95, 0x4, 0x4, 0x3, 0x0000_0000, 0x01, 0x4, 0x2, 0x0, 0x4140_0000],
];

/// The seed's samplers first, then `entries` without them, in their order
/// (`VICTORY_SAMPLER_SEED`): a list of 0.4.5-dev.1 becomes seed-first.
fn seed_first(entries: Vec<Entry>) -> Vec<Entry> {
    let seed: Vec<Entry> = SEED.iter().copied().map(Entry::Static).collect();
    let rest = entries.into_iter().filter(|e| !seed.contains(e));
    let mut all = seed.clone();
    all.extend(rest);
    all
}

/// Set when Streamline is about to get the host's device
/// ([`plugin_handed_device`]). Outside [`Order`]: the order may start after
/// it (`VICTORY_SAMPLER_FIRST=0`, or no cache folder at the device).
static FOREIGN: AtomicBool = AtomicBool::new(false);

/// Whether the order is kept (`VICTORY_SAMPLER_ORDER=0`: not).
pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_SAMPLER_ORDER").is_none_or(|v| v != "0"))
}

victory_core::launch_var!("VICTORY_SAMPLER_FIRST", "1", "Samplers made first: 0 static only, 1 every sampler, 2 also not storing pipelines with a new static sampler");

/// `VICTORY_SAMPLER_FIRST`: 0 (static samplers alone, as before), 1 (the
/// default: every sampler, made first) or 2 (1, and pipelines with a static
/// sampler new in this launch are not stored).
pub(crate) fn first() -> u8 {
    static FIRST: OnceLock<u8> = OnceLock::new();
    *FIRST.get_or_init(|| first_of(std::env::var("VICTORY_SAMPLER_FIRST").ok().as_deref()))
}

fn first_of(value: Option<&str>) -> u8 {
    match value.map(str::trim) {
        Some("0") => 0,
        Some("2") => 2,
        _ => 1,
    }
}

/// `VICTORY_SAMPLER_SEED` (on unless 0): the fixed seed is made first
/// ([`SEED`]), and a static sampler new after Streamline got the device is
/// late ([`plugin_handed_device`]). See the module's notes.
pub(crate) fn seed_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| seed_of(std::env::var("VICTORY_SAMPLER_SEED").ok().as_deref()))
}

fn seed_of(value: Option<&str>) -> bool {
    value.map(str::trim) != Some("0")
}

/// `VICTORY_SAMPLER_SLOT_TAG` (on unless 0, since 0.4.5-dev.2): root
/// signatures of title pipelines with static samplers carry a tag of their
/// samplers' places in the list (see the module's notes). Only with the
/// order kept and `VICTORY_SAMPLER_FIRST` on.
pub(crate) fn slot_tag_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let asked = std::env::var("VICTORY_SAMPLER_SLOT_TAG").ok();
        let tagged = slot_tag_of(on(), first(), asked.as_deref());
        if asked.as_deref().map(str::trim) == Some("1") && !tagged {
            tracing::warn!("VICTORY_SAMPLER_SLOT_TAG=1 needs the sampler order kept and VICTORY_SAMPLER_FIRST on: not tagging");
        }
        tagged
    })
}

fn slot_tag_of(order_on: bool, first: u8, value: Option<&str>) -> bool {
    order_on && first > 0 && value.map(str::trim) != Some("0")
}

/// The name of this launch's list file.
pub(crate) fn list_file() -> &'static str {
    if first() == 0 { LIST_FILE } else { FIRST_FILE }
}

/// The version of the marks of a list kept as `first` says, with root
/// signatures tagged ([`slot_tag_on`]) or not, and the seed made first
/// ([`seed_on`]) or not; a mark of another version does not fit. Each form
/// has a version of its own. `samplers-v5-seed*` is new in 0.4.5-dev.2: every
/// library of 0.4.5-dev.1 (`v3`, `v4`) is let go once.
fn version_of(first: u8, slots: bool, seed: bool) -> &'static str {
    match (first, slots, seed) {
        (0, _, _) => "samplers-v2",
        (2, false, true) => "samplers-v5-seed-strict",
        (_, false, true) => "samplers-v5-seed",
        (2, true, true) => "samplers-v5-seed-slots-strict",
        (_, true, true) => "samplers-v5-seed-slots",
        (2, false, false) => "samplers-v3-strict",
        (_, false, false) => "samplers-v3",
        (2, true, false) => "samplers-v4-slots-strict",
        (_, true, false) => "samplers-v4-slots",
    }
}

/// Whether `dir` held a list when this launch first asked: a library there
/// was then filled with it. Asked once, before the list is written
/// ([`before`] and [`device_made`] ask first), so that the answer is the
/// same whichever of the library and the first sampler comes first.
pub(crate) fn listed_at_start(dir: &Path) -> bool {
    static LISTED: OnceLock<bool> = OnceLock::new();
    *LISTED.get_or_init(|| dir.join(list_file()).exists())
}

fn key(s: &D3D12_STATIC_SAMPLER_DESC) -> Key {
    [
        s.Filter.0 as u32,
        s.AddressU.0 as u32,
        s.AddressV.0 as u32,
        s.AddressW.0 as u32,
        s.MipLODBias.to_bits(),
        s.MaxAnisotropy,
        s.ComparisonFunc.0 as u32,
        s.BorderColor.0 as u32,
        s.MinLOD.to_bits(),
        s.MaxLOD.to_bits(),
    ]
}

fn sampler(k: &Key) -> D3D12_STATIC_SAMPLER_DESC {
    D3D12_STATIC_SAMPLER_DESC {
        Filter: D3D12_FILTER(k[0] as i32),
        AddressU: D3D12_TEXTURE_ADDRESS_MODE(k[1] as i32),
        AddressV: D3D12_TEXTURE_ADDRESS_MODE(k[2] as i32),
        AddressW: D3D12_TEXTURE_ADDRESS_MODE(k[3] as i32),
        MipLODBias: f32::from_bits(k[4]),
        MaxAnisotropy: k[5],
        ComparisonFunc: D3D12_COMPARISON_FUNC(k[6] as i32),
        BorderColor: D3D12_STATIC_BORDER_COLOR(k[7] as i32),
        MinLOD: f32::from_bits(k[8]),
        MaxLOD: f32::from_bits(k[9]),
        ShaderRegister: 0,
        RegisterSpace: 0,
        ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
    }
}

fn heap_key(s: &D3D12_SAMPLER_DESC) -> HeapKey {
    [
        s.Filter.0 as u32,
        s.AddressU.0 as u32,
        s.AddressV.0 as u32,
        s.AddressW.0 as u32,
        s.MipLODBias.to_bits(),
        s.MaxAnisotropy,
        s.ComparisonFunc.0 as u32,
        s.BorderColor[0].to_bits(),
        s.BorderColor[1].to_bits(),
        s.BorderColor[2].to_bits(),
        s.BorderColor[3].to_bits(),
        s.MinLOD.to_bits(),
        s.MaxLOD.to_bits(),
    ]
}

fn heap_sampler(k: &HeapKey) -> D3D12_SAMPLER_DESC {
    D3D12_SAMPLER_DESC {
        Filter: D3D12_FILTER(k[0] as i32),
        AddressU: D3D12_TEXTURE_ADDRESS_MODE(k[1] as i32),
        AddressV: D3D12_TEXTURE_ADDRESS_MODE(k[2] as i32),
        AddressW: D3D12_TEXTURE_ADDRESS_MODE(k[3] as i32),
        MipLODBias: f32::from_bits(k[4]),
        MaxAnisotropy: k[5],
        ComparisonFunc: D3D12_COMPARISON_FUNC(k[6] as i32),
        BorderColor: [f32::from_bits(k[7]), f32::from_bits(k[8]), f32::from_bits(k[9]), f32::from_bits(k[10])],
        MinLOD: f32::from_bits(k[11]),
        MaxLOD: f32::from_bits(k[12]),
    }
}

fn words(e: &Entry) -> &[u32] {
    match e {
        Entry::Static(k) => k,
        Entry::Heap(k) => k,
    }
}

/// The list's line for a static sampler of a list of them alone: its ten
/// words in hexadecimal.
fn line(k: &Key) -> String {
    entry_line(&Entry::Static(*k), false)
}

/// The list's line for `e`: its words in hexadecimal, after `s` (static)
/// or `h` (heap) in a list of both (`tagged`).
fn entry_line(e: &Entry, tagged: bool) -> String {
    let hex = words(e).iter().map(|w| format!("{w:08x}")).collect::<Vec<_>>().join(" ");
    match e {
        Entry::Static(_) if !tagged => hex,
        Entry::Static(_) => format!("s {hex}"),
        Entry::Heap(_) => format!("h {hex}"),
    }
}

/// The samplers a list's text names, in its order, each once. A line that
/// is not ten hexadecimal words (after `s`, or none) nor `h` and thirteen
/// is left out (a file cut short).
fn parse_entries(text: &str) -> Vec<Entry> {
    let mut seen = HashSet::new();
    text.lines()
        .filter_map(|l| {
            let mut tokens = l.split_whitespace().peekable();
            let heap = match tokens.peek() {
                Some(&"h") => {
                    tokens.next();
                    true
                }
                Some(&"s") => {
                    tokens.next();
                    false
                }
                _ => false,
            };
            let words: Vec<u32> = tokens.map(|w| u32::from_str_radix(w, 16)).collect::<Result<_, _>>().ok()?;
            if heap {
                HeapKey::try_from(words).ok().map(Entry::Heap)
            } else {
                Key::try_from(words).ok().map(Entry::Static)
            }
        })
        .filter(|e| seen.insert(*e))
        .collect()
}

/// The static samplers of a list's text, in its order.
#[cfg(test)]
fn parse(text: &str) -> Vec<Key> {
    parse_entries(text)
        .into_iter()
        .filter_map(|e| match e {
            Entry::Static(k) => Some(k),
            Entry::Heap(_) => None,
        })
        .collect()
}

/// A root signature of nothing but the sampler.
fn alone(device: &ID3D12Device, k: &Key) -> windows::core::Result<ID3D12RootSignature> {
    let samplers = [sampler(k)];
    let desc = D3D12_ROOT_SIGNATURE_DESC {
        NumParameters: 0,
        pParameters: std::ptr::null(),
        NumStaticSamplers: 1,
        pStaticSamplers: samplers.as_ptr(),
        Flags: D3D12_ROOT_SIGNATURE_FLAG_NONE,
    };
    let mut blob: Option<ID3DBlob> = None;
    // SAFETY: the description points at the live array above; the blob
    // owns its bytes.
    unsafe {
        D3D12SerializeRootSignature(&desc, D3D_ROOT_SIGNATURE_VERSION_1, &mut blob, None)?;
        let blob = blob.ok_or_else(windows::core::Error::empty)?;
        let bytes = std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize());
        device.CreateRootSignature(0, bytes)
    }
}

/// The samplers made so far, in the list's order, and what keeps them made.
struct Order {
    seen: HashSet<Entry>,
    /// Samplers listed (made through the list).
    listed: usize,
    /// At most this many listed ([`MOST`]).
    most: usize,
    kept: Vec<ID3D12RootSignature>,
    /// The heaps the listed heap samplers are made in, and the next free
    /// slot of the last.
    heaps: Vec<ID3D12DescriptorHeap>,
    slot: u32,
    /// The list's file, if there is a cache folder.
    file: Option<PathBuf>,
    /// A list of static and heap samplers (`VICTORY_SAMPLER_FIRST` on).
    tagged: bool,
    /// `VICTORY_SAMPLER_FIRST=2`.
    strict: bool,
    /// Static samplers added in this launch whose number may be another one
    /// in the next: every one added when strict, those added after a
    /// sampler was made unlisted, and those added after Streamline got the
    /// device ([`Order::foreign`]).
    late: HashSet<Key>,
    /// Set when Streamline got the device ([`FOREIGN`]; `None`: not counted,
    /// `VICTORY_SAMPLER_SEED=0`).
    plugin: Option<&'static AtomicBool>,
    /// A heap sampler was made unlisted (the list is full).
    unlisted: bool,
    /// Each listed sampler's place in the list.
    at: HashMap<Entry, u32>,
    /// The hash of the list up to each place, as [`hash`] takes it.
    prefix: Vec<u64>,
}

// SAFETY: D3D12 objects are free-threaded.
unsafe impl Send for Order {}

impl Order {
    /// Makes the samplers the list in `dir` names, in its order; `first`
    /// as [`first`] says (0: the list of static samplers alone); `seed` as
    /// [`seed_on`] says (with `first` on: the seed first, then the list
    /// without it).
    fn start(device: &ID3D12Device, dir: Option<&Path>, first: u8, seed: bool) -> Order {
        let tagged = first > 0;
        let file = dir.map(|d| d.join(if tagged { FIRST_FILE } else { LIST_FILE }));
        let entries = file.as_ref().and_then(|f| std::fs::read_to_string(f).ok()).map(|t| parse_entries(&t)).unwrap_or_default();
        // (A list of static samplers alone has no heap ones.)
        let entries: Vec<Entry> = if tagged { entries } else { entries.into_iter().filter(|e| matches!(e, Entry::Static(_))).collect() };
        let seeded = seed && tagged;
        let entries = if seeded { seed_first(entries) } else { entries };
        let mut order = Order {
            seen: HashSet::new(),
            listed: 0,
            most: MOST,
            kept: Vec::new(),
            heaps: Vec::new(),
            slot: 0,
            file,
            tagged,
            strict: first == 2,
            late: HashSet::new(),
            plugin: seed.then_some(&FOREIGN),
            unlisted: false,
            at: HashMap::new(),
            prefix: Vec::new(),
        };
        if order.foreign() {
            tracing::warn!("the sampler order starts after Streamline got the device: listed samplers may take other numbers than in a launch that made them first (VICTORY_SAMPLER_SEED)");
        }
        for e in &entries {
            order.make(device, e);
        }
        order.listed = order.seen.len();
        // The file as it is read from now on: whole lines, each sampler
        // once, the seed first (and a file where there was none: the
        // library beside it is filled with this order).
        order.save(&entries);
        let heap = entries.iter().filter(|e| matches!(e, Entry::Heap(_))).count();
        if seeded {
            tracing::info!(
                seed = SEED.len(),
                samplers = entries.len() - heap,
                heap_samplers = heap,
                strict = order.strict,
                "host samplers made first: the fixed seed, then this cache's list (VICTORY_SAMPLER_SEED)"
            );
        } else if tagged {
            tracing::info!(
                samplers = entries.len() - heap,
                heap_samplers = heap,
                strict = order.strict,
                "host samplers, static and heap ones, are made in the order of this cache's list before any other sampler (VICTORY_SAMPLER_FIRST=0: static ones alone, at the first root signature)"
            );
        } else {
            tracing::info!(
                samplers = entries.len(),
                "static samplers are made in the order of this cache's list before anything else (VICTORY_SAMPLER_ORDER=0: not)"
            );
        }
        order
    }

    fn make(&mut self, device: &ID3D12Device, e: &Entry) {
        if !self.seen.insert(*e) {
            return;
        }
        self.place(e);
        match e {
            Entry::Static(k) => match alone(device, k) {
                Ok(root) => self.kept.push(root),
                // (Its number is then taken when the root signature that asked
                // for it is made, which comes right after, under the lock.)
                Err(e) => tracing::warn!(error = %e, sampler = line(k), "a static sampler could not be made alone"),
            },
            Entry::Heap(k) => self.make_heap(device, k),
        }
    }

    /// `e` takes the list's next place (its number, made or not).
    fn place(&mut self, e: &Entry) {
        let mut h = self.prefix.last().copied().unwrap_or(FNV_START);
        hash_add(&mut h, e, self.tagged);
        self.at.insert(*e, self.prefix.len() as u32);
        self.prefix.push(h);
    }

    /// The tag of a root signature with `samplers`, all listed already
    /// ([`slot_tag_on`]): its register and register space. `None`: no
    /// static samplers, or one not in the list.
    fn tag(&self, samplers: &[D3D12_STATIC_SAMPLER_DESC]) -> Option<(u32, u32)> {
        if samplers.is_empty() {
            return None;
        }
        let mut h = blake3::Hasher::new();
        h.update(b"victory-sampler-slots-v1");
        h.update(&(samplers.len() as u32).to_le_bytes());
        let mut last = 0;
        for s in samplers {
            let k = key(s);
            let at = *self.at.get(&Entry::Static(k))?;
            last = last.max(at as usize);
            for w in k {
                h.update(&w.to_le_bytes());
            }
            h.update(&at.to_le_bytes());
        }
        h.update(&self.prefix.get(last)?.to_le_bytes());
        // After heap samplers made unlisted (a full list), or after
        // Streamline got the device, a new static sampler's number depends
        // on this launch alone: a tag of this launch's own, so that no other
        // launch's pipeline matches.
        if (self.unlisted || self.foreign()) && samplers.iter().any(|s| self.late.contains(&key(s))) {
            h.update(&launch_salt().to_le_bytes());
        }
        let digest = u64::from_le_bytes(h.finalize().as_bytes()[..8].try_into().ok()?);
        Some(((digest & 0x00FF_FFFF) as u32, TAG_SPACE | ((digest >> 24) & 0x00FF_FFFF) as u32))
    }

    /// A heap sampler in a heap of ours, kept for the run.
    fn make_heap(&mut self, device: &ID3D12Device, k: &HeapKey) {
        if self.heaps.is_empty() || self.slot >= HEAP_CHUNK {
            // SAFETY: plain heap creation.
            let made: windows::core::Result<ID3D12DescriptorHeap> = unsafe {
                device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER,
                    NumDescriptors: HEAP_CHUNK,
                    Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                    NodeMask: 0,
                })
            };
            match made {
                Ok(heap) => {
                    self.heaps.push(heap);
                    self.slot = 0;
                }
                Err(e) => {
                    // (Its number is then taken when the heap slot that asked
                    // for it is made, which comes right after, under the lock.)
                    tracing::warn!(error = %e, "no sampler heap for the listed heap samplers");
                    return;
                }
            }
        }
        let Some(heap) = self.heaps.last() else { return };
        // SAFETY: a slot inside a live sampler heap of ours.
        unsafe {
            let step = device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER);
            let at = D3D12_CPU_DESCRIPTOR_HANDLE {
                ptr: heap.GetCPUDescriptorHandleForHeapStart().ptr + (self.slot * step) as usize,
            };
            device.CreateSampler(&heap_sampler(k), at);
        }
        self.slot += 1;
    }

    fn save(&self, entries: &[Entry]) {
        let Some(file) = &self.file else { return };
        let text: String = entries.iter().map(|e| entry_line(e, self.tagged) + "\n").collect();
        if let Err(e) = folder_for(file).and_then(|()| std::fs::write(file, text)) {
            tracing::warn!(error = %e, "the list of samplers was not written: the next launch may make them in another order");
        }
    }

    /// Whether Streamline got the device already ([`plugin_handed_device`]).
    fn foreign(&self) -> bool {
        self.plugin.is_some_and(|f| f.load(Ordering::SeqCst))
    }

    /// Whether `e` is to be listed now: not seen yet, and room for it (a
    /// heap sampler past a full list is made unlisted). A static one that may
    /// have another number in the next launch is noted late.
    fn admit(&mut self, e: &Entry) -> bool {
        if self.seen.contains(e) {
            return false;
        }
        if matches!(e, Entry::Heap(_)) && self.listed >= self.most {
            if !self.unlisted {
                tracing::warn!(
                    most = self.most,
                    "the sampler list is full: heap samplers past it are made unlisted, and pipelines with a static sampler new from now on are not kept in the library"
                );
            }
            self.unlisted = true;
            return false;
        }
        if let Entry::Static(k) = e
            && (self.strict || self.unlisted || self.foreign())
        {
            self.late.insert(*k);
        }
        true
    }

    /// One more sampler at the list's end, made now (nothing if it is
    /// listed already).
    fn add(&mut self, device: &ID3D12Device, e: Entry) {
        if !self.admit(&e) {
            return;
        }
        self.make(device, &e);
        self.listed += 1;
        let Some(file) = &self.file else { return };
        use std::io::Write;
        let written = folder_for(file)
            .and_then(|()| std::fs::OpenOptions::new().append(true).create(true).open(file))
            .and_then(|mut f| f.write_all((entry_line(&e, self.tagged) + "\n").as_bytes()));
        if let Err(e) = written {
            tracing::warn!(error = %e, "the list of samplers was not added to: the next launch may make them in another order");
        }
    }
}

/// Makes the folder `file` goes in. On a new cache the list is the first
/// file written there: the samplers are made before anything else, when the
/// folder does not exist yet.
fn folder_for(file: &Path) -> std::io::Result<()> {
    match file.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => std::fs::create_dir_all(dir),
        _ => Ok(()),
    }
}

static ORDER: Mutex<Option<Order>> = Mutex::new(None);

/// The first register space of the tags ([`slot_tag_on`]): `0x0100_0000`
/// to `0x01FF_FFFF`, far from the translator's spaces (0 and 1) and below
/// the spaces the host keeps for itself.
pub(crate) const TAG_SPACE: u32 = 0x0100_0000;

/// A number of this launch's own ([`Order::tag`]).
fn launch_salt() -> u64 {
    static SALT: OnceLock<u64> = OnceLock::new();
    *SALT.get_or_init(|| {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        now ^ (u64::from(std::process::id()) << 32)
    })
}

/// `f` with this launch's order, started (the list's samplers made) at the
/// first call.
fn with_order<R>(device: &ID3D12Device, dir: Option<&Path>, f: impl FnOnce(&mut Order) -> R) -> R {
    if let Some(dir) = dir {
        listed_at_start(dir);
    }
    let mut order = ORDER.lock().unwrap_or_else(|e| e.into_inner());
    let started = order.is_none();
    let order = order.get_or_insert_with(|| Order::start(device, dir, first(), seed_on()));
    #[cfg(feature = "diagnostics")]
    if started {
        extra(device, Some(order));
    }
    #[cfg(not(feature = "diagnostics"))]
    let _ = started;
    f(order)
}

/// Called right after the host's device is made, before anything is made
/// with it: with `VICTORY_SAMPLER_FIRST` on, the seed's samplers and then
/// the list's are its first (static and heap ones, in the list's order).
/// With no cache folder yet the order waits for the first sampler: an order
/// started without the folder would never take it (its list is not read or
/// written, while the library opened later from the folder still fits the
/// old list).
pub(crate) fn device_made(device: &ID3D12Device) {
    if !on() || first() == 0 {
        return;
    }
    match super::library::dir() {
        Some(dir) => with_order(device, Some(dir), |_| ()),
        None => tracing::info!("no cache folder when the device was made: the sampler list is made at the first sampler"),
    }
}

/// Called right before Streamline is given the host's device
/// (`crate::streamline::device_made`): its plugins make objects of their own
/// on it that never go through the list, now or later. A static sampler
/// new from now on is late ([`Order::admit`]): pipelines with it are not
/// stored, and the next launch lists it before Streamline. Said once.
pub(crate) fn plugin_handed_device() {
    if !on() || !seed_on() || FOREIGN.swap(true, Ordering::SeqCst) {
        return;
    }
    let listed = ORDER.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map_or(0, |o| o.listed);
    tracing::info!(
        "Streamline gets the host device after {listed} listed samplers: a static sampler new from now on is not stored in the library (VICTORY_SAMPLER_SEED)"
    );
}

/// Called before a root signature with `samplers` is made on `device`
/// (also with none: the first call of a launch makes the list's). `dir`:
/// the folder of the pipeline library, if there is one. True: one of
/// `samplers` may have another number in the next launch, so pipelines
/// with this root signature are not to be kept ([`late_root`]).
pub(crate) fn before(device: &ID3D12Device, samplers: &[D3D12_STATIC_SAMPLER_DESC], dir: Option<&Path>) -> bool {
    if !on() {
        #[cfg(feature = "diagnostics")]
        extra(device, None);
        return false;
    }
    with_order(device, dir, |order| {
        for s in samplers {
            order.add(device, Entry::Static(key(s)));
        }
        !order.late.is_empty() && samplers.iter().any(|s| order.late.contains(&key(s)))
    })
}

/// [`before`], with [`slot_tag_on`]: also the tag of a root signature with
/// `samplers` ([`Order::tag`]), taken under the same lock right after they
/// are listed.
pub(crate) fn before_tagged(
    device: &ID3D12Device,
    samplers: &[D3D12_STATIC_SAMPLER_DESC],
    dir: Option<&Path>,
) -> (bool, Option<(u32, u32)>) {
    if !on() {
        return (before(device, samplers, dir), None);
    }
    with_order(device, dir, |order| {
        for s in samplers {
            order.add(device, Entry::Static(key(s)));
        }
        let late = !order.late.is_empty() && samplers.iter().any(|s| order.late.contains(&key(s)));
        (late, order.tag(samplers))
    })
}

/// Makes the heap sampler `desc` at `at`, after it took its place in the
/// list (`VICTORY_SAMPLER_FIRST` on): every heap sampler of the layer is
/// made here (the `every_sampler_goes_through_the_list` test).
///
/// # Safety
/// `at` must be a slot of a live sampler heap.
pub(crate) unsafe fn create_sampler(device: &ID3D12Device, desc: &D3D12_SAMPLER_DESC, at: D3D12_CPU_DESCRIPTOR_HANDLE) {
    if on() && first() > 0 {
        let e = Entry::Heap(heap_key(desc));
        with_order(device, super::library::dir(), |order| order.add(device, e));
    }
    // SAFETY: as the caller promises.
    unsafe { device.CreateSampler(desc, at) }
}

/// Root signatures (by the hash of their bytes) with a static sampler that
/// may have another number in the next launch ([`before`]).
static LATE_ROOTS: Mutex<Option<HashSet<u64>>> = Mutex::new(None);
static ANY_LATE: AtomicBool = AtomicBool::new(false);

/// The root signature serialized in `bytes` holds a static sampler that may
/// have another number in the next launch: pipelines with it are not kept.
pub(crate) fn late_root(bytes: &[u8]) {
    LATE_ROOTS.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(HashSet::new).insert(fnv(bytes));
    if !ANY_LATE.swap(true, Ordering::Relaxed) {
        tracing::info!("a static sampler new in this launch may have another number in the next: pipelines with it are not stored in the library (VICTORY_SAMPLER_FIRST)");
    }
}

/// Whether [`late_root`] was said of `bytes`.
pub(crate) fn is_late_root(bytes: &[u8]) -> bool {
    ANY_LATE.load(Ordering::Relaxed)
        && LATE_ROOTS.lock().unwrap_or_else(|e| e.into_inner()).as_ref().is_some_and(|s| s.contains(&fnv(bytes)))
}

/// The mark of the list in `dir` that a library filled with it keeps
/// beside it: how many samplers the list held and the hash of them in
/// order (`None`: no list there). Samplers are only ever added at the
/// list's end, so a library filled with the first `n` keeps fitting the
/// list as long as its first `n` are the same ([`fits`]).
pub(crate) fn mark(dir: &Path) -> Option<String> {
    let entries = parse_entries(&std::fs::read_to_string(dir.join(list_file())).ok()?);
    Some(mark_of(version_of(first(), slot_tag_on(), seed_on()), first() > 0, &entries))
}

/// The library's mark for `entries` ([`mark`]).
fn mark_of(version: &str, tagged: bool, entries: &[Entry]) -> String {
    format!("{version} {} {:016x}", entries.len(), hash(entries, tagged))
}

const FNV_START: u64 = 0xcbf2_9ce4_8422_2325;

fn fnv_add(h: &mut u64, bytes: &[u8]) {
    for &b in bytes {
        *h ^= u64::from(b);
        *h = h.wrapping_mul(0x0100_0000_01b3);
    }
}

/// FNV-1a over `bytes`.
fn fnv(bytes: &[u8]) -> u64 {
    let mut h = FNV_START;
    fnv_add(&mut h, bytes);
    h
}

/// FNV-1a over the entries' words, in order (each after its kind, 0 static
/// or 1 heap, in a list of both): the same in every build. A list of static
/// samplers alone hashes as it did before heap samplers were listed.
fn hash(entries: &[Entry], tagged: bool) -> u64 {
    let mut h = FNV_START;
    for e in entries {
        hash_add(&mut h, e, tagged);
    }
    h
}

/// [`hash`] of one more entry.
fn hash_add(h: &mut u64, e: &Entry, tagged: bool) {
    if tagged {
        let kind: u32 = match e {
            Entry::Static(_) => 0,
            Entry::Heap(_) => 1,
        };
        fnv_add(h, &kind.to_le_bytes());
    }
    for w in words(e) {
        fnv_add(h, &w.to_le_bytes());
    }
}

/// Whether a library's mark `text` fits the list in `dir`: its samplers are
/// the list's first ones in the same order. `Err`: why not.
pub(crate) fn fits(dir: &Path, text: &str) -> Result<(), String> {
    let entries = std::fs::read_to_string(dir.join(list_file())).map(|t| parse_entries(&t)).unwrap_or_default();
    fits_keys(version_of(first(), slot_tag_on(), seed_on()), first() > 0, &entries, text)
}

fn fits_keys(version: &str, tagged: bool, entries: &[Entry], text: &str) -> Result<(), String> {
    let mut words = text.split_whitespace();
    if words.next() != Some(version) {
        return Err(format!("its mark is not of {version}"));
    }
    let n: usize = words.next().and_then(|w| w.parse().ok()).ok_or("its mark names no count")?;
    let h = words.next().and_then(|w| u64::from_str_radix(w, 16).ok()).ok_or("its mark names no hash")?;
    if n > entries.len() {
        return Err(format!("it was filled with {n} samplers, the list holds {}", entries.len()));
    }
    if hash(&entries[..n], tagged) != h {
        return Err(format!("its {n} samplers are not the list's first {n}"));
    }
    Ok(())
}

/// Whether the static samplers of the serialized root signature `bytes`
/// are all in this launch's kept list (true when the order is not kept,
/// or before the list was made). A WARN names one that is not: it took a
/// number of its own at a time that may differ between launches.
pub(crate) fn check_listed(bytes: &[u8], what: &str) -> bool {
    if !on() {
        return true;
    }
    let samplers = in_blob(bytes);
    if samplers.is_empty() {
        return true;
    }
    let order = ORDER.lock().unwrap_or_else(|e| e.into_inner());
    let Some(order) = order.as_ref() else { return true };
    let missing: Vec<String> =
        samplers.iter().map(key).filter(|k| !order.seen.contains(&Entry::Static(*k))).map(|k| line(&k)).collect();
    if missing.is_empty() {
        return true;
    }
    tracing::warn!(what, samplers = ?missing, "static sampler made outside the kept list: its number may differ between launches");
    false
}

/// A root signature from `bytes` for a pass of the layer (one serialized in
/// its HLSL, or by the host): its static samplers first go through the
/// kept order ([`before_blob`]), then it is checked that they did
/// ([`check_listed`]). Every root signature of the layer is made here or
/// through [`before`] (the `every_root_signature_goes_through_the_list`
/// test).
///
/// # Safety
/// `bytes` must be a serialized root signature (or what the device then
/// rejects); a plain object creation.
pub(crate) unsafe fn create_root(device: &ID3D12Device, bytes: &[u8], what: &str) -> windows::core::Result<ID3D12RootSignature> {
    before_blob(device, bytes);
    check_listed(bytes, what);
    // SAFETY: as the caller promises.
    unsafe { device.CreateRootSignature(0, bytes) }
}

/// [`before`] for a root signature serialized in `bytes` (one a layer pass
/// writes in its HLSL, such as the presentation's): its static samplers go
/// through the list too, so a pass made before or after the title's first
/// root signature takes no number of its own at a time that differs
/// between launches.
pub(crate) fn before_blob(device: &ID3D12Device, bytes: &[u8]) {
    if !on() {
        return;
    }
    before(device, &in_blob(bytes), super::library::dir());
}

/// The static samplers of the root signature serialized in `bytes` (none
/// if the host cannot read it).
fn in_blob(bytes: &[u8]) -> Vec<D3D12_STATIC_SAMPLER_DESC> {
    // SAFETY: `bytes` is a live serialized root signature; the description
    // the deserializer returns lives as long as it does, and is copied out
    // before it is released.
    unsafe {
        use windows::core::Interface;
        let mut raw = std::ptr::null_mut();
        if D3D12CreateVersionedRootSignatureDeserializer(
            bytes.as_ptr().cast(),
            bytes.len(),
            &ID3D12VersionedRootSignatureDeserializer::IID,
            &mut raw,
        )
        .is_err()
            || raw.is_null()
        {
            return Vec::new();
        }
        let d = ID3D12VersionedRootSignatureDeserializer::from_raw(raw);
        let Ok(desc) = d.GetRootSignatureDescAtVersion(D3D_ROOT_SIGNATURE_VERSION_1_1) else { return Vec::new() };
        let one = &(*desc).Anonymous.Desc_1_1;
        if one.NumStaticSamplers == 0 || one.pStaticSamplers.is_null() {
            Vec::new()
        } else {
            std::slice::from_raw_parts(one.pStaticSamplers, one.NumStaticSamplers as usize).to_vec()
        }
    }
}

/// For reproducing issue #1459 (diagnostics builds,
/// `VICTORY_EXTRA_STATIC_SAMPLER=1`): one more static sampler, unlike the
/// title's own, is made before the title's first root signature. With the
/// order kept it goes through the list like any other (`order`); without,
/// it is made alone and kept, as a pass of the layer's with a sampler of
/// its own would be.
#[cfg(feature = "diagnostics")]
fn extra(device: &ID3D12Device, order: Option<&mut Order>) {
    static ASKED: OnceLock<bool> = OnceLock::new();
    static MADE: std::sync::Once = std::sync::Once::new();
    if !*ASKED.get_or_init(|| std::env::var_os("VICTORY_EXTRA_STATIC_SAMPLER").is_some_and(|v| v == "1")) {
        return;
    }
    // Linear, clamped, and the root signature language's values for the rest.
    let k = key(&D3D12_STATIC_SAMPLER_DESC {
        Filter: D3D12_FILTER_MIN_MAG_MIP_LINEAR,
        AddressU: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
        AddressV: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
        AddressW: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
        MaxAnisotropy: 16,
        ComparisonFunc: D3D12_COMPARISON_FUNC_LESS_EQUAL,
        BorderColor: D3D12_STATIC_BORDER_COLOR_OPAQUE_WHITE,
        MaxLOD: f32::MAX,
        ..Default::default()
    });
    match order {
        Some(order) => {
            if !order.seen.contains(&Entry::Static(k)) {
                order.add(device, Entry::Static(k));
                tracing::info!("one more static sampler was added to the list before the title's first root signature (VICTORY_EXTRA_STATIC_SAMPLER=1)");
            }
        }
        None => MADE.call_once(|| match alone(device, &k) {
            Ok(root) => {
                tracing::info!("one more static sampler was made before the title's first root signature, outside any list (VICTORY_EXTRA_STATIC_SAMPLER=1, VICTORY_SAMPLER_ORDER=0)");
                std::mem::forget(root);
            }
            Err(e) => tracing::warn!(error = %e, "the extra static sampler could not be made"),
        }),
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    fn some(filter: i32, last: f32) -> D3D12_STATIC_SAMPLER_DESC {
        D3D12_STATIC_SAMPLER_DESC {
            Filter: D3D12_FILTER(filter),
            AddressU: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
            AddressV: D3D12_TEXTURE_ADDRESS_MODE_BORDER,
            AddressW: D3D12_TEXTURE_ADDRESS_MODE_WRAP,
            MipLODBias: -0.5,
            MaxAnisotropy: 4,
            ComparisonFunc: D3D12_COMPARISON_FUNC_LESS_EQUAL,
            BorderColor: D3D12_STATIC_BORDER_COLOR_OPAQUE_WHITE,
            MinLOD: 0.0,
            MaxLOD: last,
            ShaderRegister: 7,
            RegisterSpace: 3,
            ShaderVisibility: D3D12_SHADER_VISIBILITY_PIXEL,
        }
    }

    fn some_heap(filter: i32, bias: f32) -> D3D12_SAMPLER_DESC {
        D3D12_SAMPLER_DESC {
            Filter: D3D12_FILTER(filter),
            AddressU: D3D12_TEXTURE_ADDRESS_MODE_WRAP,
            AddressV: D3D12_TEXTURE_ADDRESS_MODE_WRAP,
            AddressW: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
            MipLODBias: bias,
            MaxAnisotropy: 1,
            ComparisonFunc: D3D12_COMPARISON_FUNC_NEVER,
            BorderColor: [0.0, 0.25, 0.5, 1.0],
            MinLOD: 0.0,
            MaxLOD: f32::MAX,
        }
    }

    /// A sampler comes back from its line as it went in, in all a key
    /// holds; where a shader finds it is not part of the key.
    #[test]
    fn a_sampler_comes_back_from_its_line() {
        let s = some(0x95, 12.0);
        let k = key(&s);
        assert_eq!(parse(&line(&k)), vec![k]);
        let back = sampler(&k);
        assert_eq!(key(&back), k);
        assert_eq!((back.Filter, back.AddressV, back.MaxAnisotropy), (s.Filter, s.AddressV, s.MaxAnisotropy));
        assert_eq!((back.MipLODBias.to_bits(), back.MaxLOD.to_bits()), (s.MipLODBias.to_bits(), s.MaxLOD.to_bits()));
        assert_eq!((back.ShaderRegister, back.RegisterSpace, back.ShaderVisibility), (0, 0, D3D12_SHADER_VISIBILITY_ALL));
        let mut elsewhere = s;
        (elsewhere.ShaderRegister, elsewhere.RegisterSpace, elsewhere.ShaderVisibility) = (1, 0, D3D12_SHADER_VISIBILITY_VERTEX);
        assert_eq!(key(&elsewhere), k);
    }

    /// A list keeps its order, names each sampler once and leaves out a
    /// line cut short.
    #[test]
    fn a_list_keeps_its_order() {
        let (a, b, c) = (key(&some(0x15, 12.0)), key(&some(0x14, 12.0)), key(&some(0x15, f32::MAX)));
        let text = format!("{}\n{}\n{}\n{}\n{}", line(&a), line(&b), line(&a), line(&c), &line(&b)[..40]);
        assert_eq!(parse(&text), vec![a, b, c]);
        assert_eq!(parse(""), Vec::<Key>::new());
        assert_eq!(parse("not a sampler\n"), Vec::<Key>::new());
    }

    /// `VICTORY_SAMPLER_FIRST`: on unless 0; 2 is strict.
    #[test]
    fn the_switch_reads_its_values() {
        assert_eq!([first_of(None), first_of(Some("1")), first_of(Some("")), first_of(Some("yes"))], [1; 4]);
        assert_eq!((first_of(Some("0")), first_of(Some(" 0 ")), first_of(Some("2"))), (0, 0, 2));
        assert_eq!(
            (version_of(0, false, false), version_of(1, false, false), version_of(2, false, false)),
            ("samplers-v2", "samplers-v3", "samplers-v3-strict")
        );
        assert_eq!(
            (version_of(0, false, true), version_of(1, false, true), version_of(2, false, true)),
            ("samplers-v2", "samplers-v5-seed", "samplers-v5-seed-strict")
        );
    }

    /// `VICTORY_SAMPLER_SEED`: on unless 0.
    #[test]
    fn the_seed_switch_reads_its_values() {
        assert!(seed_of(None) && seed_of(Some("1")) && seed_of(Some("")) && seed_of(Some("yes")));
        assert!(!seed_of(Some("0")) && !seed_of(Some(" 0 ")));
    }

    /// `VICTORY_SAMPLER_SLOT_TAG`: on unless 0 (since 0.4.5-dev.2), with the
    /// order kept and `VICTORY_SAMPLER_FIRST` on; each form's marks have a
    /// version of their own, so no library is shared between tagged and
    /// untagged root signatures, nor with another order's, nor with one made
    /// without the seed.
    #[test]
    fn the_slot_tag_has_marks_of_its_own() {
        assert!(slot_tag_of(true, 1, Some("1")) && slot_tag_of(true, 2, Some(" 1 ")));
        assert!(slot_tag_of(true, 1, None) && slot_tag_of(true, 1, Some("yes")), "on by default");
        assert!(!slot_tag_of(true, 1, Some("0")) && !slot_tag_of(true, 2, Some(" 0 ")));
        assert!(!slot_tag_of(true, 0, Some("1")) && !slot_tag_of(false, 1, Some("1")) && !slot_tag_of(true, 0, None));
        assert_eq!((version_of(1, true, false), version_of(2, true, false)), ("samplers-v4-slots", "samplers-v4-slots-strict"));
        assert_eq!((version_of(1, true, true), version_of(2, true, true)), ("samplers-v5-seed-slots", "samplers-v5-seed-slots-strict"));
        // With VICTORY_SAMPLER_FIRST=0 the tag is never on: its version stays.
        assert_eq!((version_of(0, true, false), version_of(0, true, true)), ("samplers-v2", "samplers-v2"));
        let mut all = vec![version_of(0, false, false)];
        for seed in [false, true] {
            for slots in [false, true] {
                all.extend([version_of(1, slots, seed), version_of(2, slots, seed)]);
            }
        }
        let distinct: HashSet<&str> = all.iter().copied().collect();
        assert_eq!(distinct.len(), 9, "every form has its own mark version");
        assert_eq!(all.len(), 9);
        let (a, b) = (Entry::Static(key(&some(0x15, 12.0))), Entry::Static(key(&some(0x14, 12.0))));
        for (i, x) in all.iter().enumerate() {
            for (j, y) in all.iter().enumerate() {
                let tagged = !x.ends_with("v2");
                let mark = mark_of(x, tagged, &[a, b]);
                assert_eq!(fits_keys(y, tagged, &[a, b], &mark).is_ok(), i == j, "{x} fits {y}");
            }
        }
    }

    /// The 26 static samplers of the 30 Nov lists (`cache-batch3-fresh`), in
    /// the order those launches made them.
    const LIST_30NOV: &str = "\
00000014 00000003 00000003 00000003 00000000 00000001 00000001 00000000 00000000 41400000
00000015 00000003 00000003 00000001 00000000 00000010 00000004 00000002 00000000 7f7fffff
00000000 00000003 00000003 00000003 00000000 00000001 00000001 00000000 00000000 41400000
00000015 00000003 00000003 00000003 00000000 00000001 00000001 00000000 00000000 41400000
00000000 00000004 00000004 00000001 00000000 00000001 00000001 00000000 00000000 41400000
00000015 00000004 00000004 00000004 00000000 00000001 00000001 00000000 00000000 41400000
00000014 00000001 00000001 00000001 00000000 00000001 00000001 00000000 00000000 41400000
00000015 00000001 00000001 00000001 00000000 00000001 00000001 00000000 00000000 41400000
00000000 00000004 00000004 00000004 00000000 00000001 00000001 00000000 00000000 41400000
00000095 00000003 00000003 00000003 00000000 00000001 00000004 00000000 00000000 41400000
00000000 00000001 00000001 00000001 00000000 00000001 00000001 00000000 00000000 41400000
00000014 00000001 00000001 00000004 00000000 00000001 00000001 00000000 00000000 41400000
00000015 00000003 00000001 00000001 00000000 00000001 00000001 00000000 00000000 41400000
00000095 00000004 00000004 00000003 00000000 00000001 00000004 00000002 00000000 41400000
00000015 00000004 00000004 00000003 00000000 00000001 00000001 00000002 00000000 41400000
00000014 00000004 00000004 00000004 00000000 00000001 00000001 00000000 00000000 41400000
00000055 00000004 00000004 00000004 00000000 00000004 00000001 00000000 00000000 41400000
00000055 00000001 00000001 00000001 00000000 00000004 00000001 00000000 00000000 41400000
00000015 00000001 00000001 00000001 bf000000 00000001 00000001 00000000 00000000 41400000
00000055 00000003 00000003 00000003 00000000 00000004 00000001 00000000 00000000 41400000
00000055 00000003 00000003 00000003 00000000 00000008 00000001 00000000 00000000 41400000
00000015 00000003 00000004 00000001 00000000 00000001 00000001 00000000 00000000 41400000
00000015 00000003 00000003 00000001 00000000 00000001 00000001 00000000 00000000 41400000
00000015 00000004 00000004 00000001 00000000 00000001 00000001 00000000 00000000 41400000
00000015 00000004 00000004 00000004 00000000 00000001 00000001 00000002 00000000 41400000
00000055 00000001 00000001 00000001 bfc00000 00000002 00000001 00000000 00000000 41400000
";

    /// The seed is the measured set of 26, sorted, each once.
    #[test]
    fn the_seed_is_the_measured_26_sorted() {
        assert!(SEED.windows(2).all(|w| w[0] < w[1]), "sorted, each once");
        let measured: HashSet<Key> = parse(LIST_30NOV).into_iter().collect();
        assert_eq!(measured.len(), 26);
        assert_eq!(SEED.iter().copied().collect::<HashSet<Key>>(), measured);
    }

    /// The seed comes first, for an empty list and for a list of 0.4.5-dev.1
    /// (heap samplers and the seed's own mixed); the rest keeps its order;
    /// doing it again changes nothing.
    #[test]
    fn the_seed_comes_first() {
        let seed: Vec<Entry> = SEED.iter().copied().map(Entry::Static).collect();
        assert_eq!(seed_first(Vec::new()), seed);
        let (h1, h2) = (Entry::Heap(heap_key(&some_heap(0, 0.0))), Entry::Heap(heap_key(&some_heap(0x15, -1.0))));
        let new = Entry::Static(key(&some(0x15, 12.0)));
        assert!(!seed.contains(&new));
        let dev1 = vec![h1, seed[5], new, seed[0], h2, seed[25]];
        let first = seed_first(dev1);
        assert_eq!(&first[..26], &seed[..]);
        assert_eq!(&first[26..], &[h1, new, h2]);
        assert_eq!(seed_first(first.clone()), first);
        // The 30 Nov list: all its static samplers are the seed's.
        assert_eq!(seed_first(parse_entries(LIST_30NOV)), seed);
    }

    /// A mark of 0.4.5-dev.1 (`samplers-v3`, `-v4-slots`) does not fit a
    /// seeded list: its version is not the seed's, and the seed-first list
    /// is not its order either.
    #[test]
    fn a_mark_of_before_the_seed_does_not_fit() {
        let h = Entry::Heap(heap_key(&some_heap(0, 0.0)));
        let dev1: Vec<Entry> = [h].into_iter().chain(parse_entries(LIST_30NOV)).collect();
        let now = seed_first(dev1.clone());
        for slots in [false, true] {
            let old = mark_of(version_of(1, slots, false), true, &dev1);
            assert_eq!(fits_keys(version_of(1, slots, false), true, &dev1, &old), Ok(()));
            let why = fits_keys(version_of(1, slots, true), true, &now, &old).expect_err("not of the seed's version");
            assert!(why.contains("samplers-v5-seed"), "{why}");
            assert!(fits_keys(version_of(1, slots, false), true, &now, &old).is_err(), "nor of its order");
            let new = mark_of(version_of(1, slots, true), true, &now);
            assert_eq!(fits_keys(version_of(1, slots, true), true, &now, &new), Ok(()));
        }
    }

    /// An order of `entries` as the list made them, without a device.
    fn listed(entries: &[Entry], strict: bool) -> Order {
        let mut order = Order {
            seen: HashSet::new(),
            listed: 0,
            most: MOST,
            kept: Vec::new(),
            heaps: Vec::new(),
            slot: 0,
            file: None,
            tagged: true,
            strict,
            late: HashSet::new(),
            plugin: None,
            unlisted: false,
            at: HashMap::new(),
            prefix: Vec::new(),
        };
        for e in entries {
            assert!(order.seen.insert(*e));
            order.place(e);
        }
        order.listed = order.seen.len();
        order
    }

    /// A flag of the test's own for [`Order::plugin`] (never [`FOREIGN`]:
    /// tests share the process).
    fn plugin_flag(set: bool) -> &'static AtomicBool {
        Box::leak(Box::new(AtomicBool::new(set)))
    }

    /// After Streamline got the device, a static sampler new in this launch
    /// is late and its tag is this launch's own; the seed's samplers and the
    /// listed ones are not; a heap sampler is never late. Before it, and
    /// with the seed off (no flag), nothing is late.
    #[test]
    fn a_static_sampler_new_after_the_plugin_is_late() {
        let seed: Vec<Entry> = SEED.iter().copied().map(Entry::Static).collect();
        let h1 = Entry::Heap(heap_key(&some_heap(0, 0.0)));
        let entries: Vec<Entry> = seed.iter().copied().chain([h1]).collect();
        let (sa, sb) = (some(0x15, 12.0), some(0x14, 12.0));
        let (a, b) = (Entry::Static(key(&sa)), Entry::Static(key(&sb)));
        let flag = plugin_flag(false);
        let mut order = listed(&entries, false);
        order.plugin = Some(flag);
        // Before the plugin: listed, not late.
        assert!(order.admit(&a));
        assert!(order.late.is_empty());
        order.seen.insert(a);
        order.place(&a);
        let plain = order.tag(&[sa]);
        flag.store(true, Ordering::SeqCst);
        // After it: the seed's and a listed one are not admitted again.
        assert!(!order.admit(&seed[0]) && !order.admit(&seed[25]) && !order.admit(&a));
        assert!(order.late.is_empty(), "the seed's samplers are never late");
        // A new heap sampler is listed, not late.
        assert!(order.admit(&Entry::Heap(heap_key(&some_heap(0x15, -1.0)))));
        assert!(order.late.is_empty());
        // A new static one is late.
        assert!(order.admit(&b));
        assert_eq!(order.late, HashSet::from([key(&sb)]));
        order.seen.insert(b);
        order.place(&b);
        // Its tag is salted; one of samplers listed before is not.
        assert_eq!(order.tag(&[sa]), plain, "not for samplers listed before");
        let mut unsalted = listed(&order_entries(&order), false);
        unsalted.late = order.late.clone();
        assert_ne!(order.tag(&[sa, sb]), unsalted.tag(&[sa, sb]), "salted after the plugin");
        // Seed off (no flag): never late from the plugin.
        let mut off = listed(&entries, false);
        assert!(off.admit(&b) && off.late.is_empty());
    }

    /// The entries of `order` in its list's order.
    fn order_entries(order: &Order) -> Vec<Entry> {
        let mut all: Vec<(u32, Entry)> = order.at.iter().map(|(e, at)| (*at, *e)).collect();
        all.sort_by_key(|(at, _)| *at);
        all.into_iter().map(|(_, e)| e).collect()
    }

    /// The tag of a root signature names its samplers, their places in the
    /// list and the list up to the last of them: the same list gives the
    /// same tag in any launch; another place, another sampler before them
    /// (heap ones too) or other samplers give another; samplers listed
    /// after them change nothing. The register space is the tags' own.
    #[test]
    fn the_tag_follows_the_samplers_places() {
        let (sa, sb) = (some(0x15, 12.0), some(0x14, 12.0));
        let (a, b) = (Entry::Static(key(&sa)), Entry::Static(key(&sb)));
        let (h1, h2) = (Entry::Heap(heap_key(&some_heap(0, 0.0))), Entry::Heap(heap_key(&some_heap(0x15, -1.0))));
        let c = Entry::Static(key(&some(0x15, f32::MAX)));
        let tag = |entries: &[Entry], samplers: &[D3D12_STATIC_SAMPLER_DESC]| listed(entries, false).tag(samplers);
        let one = tag(&[a, h1, b], &[sa, sb]).expect("a tag");
        assert_eq!(tag(&[a, h1, b], &[sa, sb]), Some(one));
        assert!(one.1 & 0xFF00_0000 == TAG_SPACE, "the tags' register space");
        // Listed after them: the same tag.
        assert_eq!(tag(&[a, h1, b, c, h2], &[sa, sb]), Some(one));
        // Another heap sampler between them, or the two in another order.
        assert_ne!(tag(&[a, h2, b], &[sa, sb]), Some(one));
        assert_ne!(tag(&[b, h1, a], &[sa, sb]), Some(one));
        // Another heap sampler before them, with their places the same.
        assert_ne!(tag(&[h2, a, b], &[sa, sb]), tag(&[h1, a, b], &[sa, sb]));
        // The root signature's own samplers count, and their order in it.
        assert_ne!(tag(&[a, h1, b], &[sa]), Some(one));
        assert_ne!(tag(&[a, h1, b], &[sb, sa]), Some(one));
        // None without static samplers or with one not listed.
        assert_eq!(tag(&[a, h1, b], &[]), None);
        assert_eq!(tag(&[a, h1], &[sa, sb]), None);
        // The running hash is the list's mark hash up to each place.
        let order = listed(&[a, h1, b, c], false);
        for n in 1..=4 {
            assert_eq!(order.prefix[n - 1], hash(&[a, h1, b, c][..n], true));
        }
        // After heap samplers made unlisted, a static sampler added late gets
        // a tag of this launch's own.
        let mut full = listed(&[a, h1, b], false);
        let plain = full.tag(&[sa, sb]);
        full.unlisted = true;
        full.late.insert(key(&sb));
        let salted = full.tag(&[sa, sb]);
        assert!(salted.is_some() && salted != plain);
        assert_eq!(full.tag(&[sa]), tag(&[a, h1, b], &[sa]), "not for samplers listed before");
    }

    /// A list of static and heap samplers keeps its order and each kind;
    /// a heap sampler comes back whole (its border colour too); a line of
    /// the wrong length for its kind is left out, and an untagged line is a
    /// static sampler.
    #[test]
    fn a_list_of_both_kinds_keeps_its_order() {
        let h = some_heap(0x15, -0.25);
        let hk = heap_key(&h);
        let back = heap_sampler(&hk);
        assert_eq!(heap_key(&back), hk);
        assert_eq!(back.BorderColor.map(f32::to_bits), h.BorderColor.map(f32::to_bits));
        let (a, b) = (Entry::Static(key(&some(0x95, 12.0))), Entry::Static(key(&some(0x14, 12.0))));
        let (x, y) = (Entry::Heap(hk), Entry::Heap(heap_key(&some_heap(0, 0.0))));
        let all = [a, x, b, y];
        let text: String = all.iter().chain([a, x].iter()).map(|e| entry_line(e, true) + "\n").collect();
        assert_eq!(parse_entries(&text), all.to_vec());
        assert!(entry_line(&x, true).starts_with("h ") && entry_line(&a, true).starts_with("s "));
        assert_eq!(parse_entries(&line(&key(&some(0x95, 12.0)))), vec![a]);
        // A static sampler's ten words after `h`, a heap one's thirteen after `s`: neither.
        let wrong = format!("h {}\ns {}\n", &entry_line(&a, false), &entry_line(&x, true)[2..]);
        assert_eq!(parse_entries(&wrong), Vec::<Entry>::new());
    }

    /// With the switch off the mark is the one of before: the list of 26
    /// static samplers the 30 Nov launches used (`cache-batch3-fresh`)
    /// still has the mark those launches wrote beside their library.
    #[test]
    fn a_list_of_static_samplers_alone_keeps_its_old_mark() {
        let entries = parse_entries(LIST_30NOV);
        assert_eq!(entries.len(), 26);
        assert_eq!(mark_of(version_of(0, false, false), false, &entries), "samplers-v2 26 30efa43b5391af40");
        // That mark does not fit a list of both kinds, even of the same samplers.
        assert!(fits_keys(version_of(1, false, false), true, &entries, "samplers-v2 26 30efa43b5391af40").is_err());
    }

    /// A library's mark fits its own list and the list grown at its end;
    /// not another order, a shorter list, another version or nonsense. In a
    /// list of both kinds, where a heap sampler stands among the static
    /// ones counts too.
    #[test]
    fn a_mark_fits_only_the_same_first_samplers() {
        let (a, b, c) = (key(&some(0x15, 12.0)), key(&some(0x14, 12.0)), key(&some(0x15, f32::MAX)));
        let (a, b, c) = (Entry::Static(a), Entry::Static(b), Entry::Static(c));
        let v2 = version_of(0, false, false);
        let mark = mark_of(v2, false, &[a, b]);
        assert_eq!(fits_keys(v2, false, &[a, b], &mark), Ok(()));
        assert_eq!(fits_keys(v2, false, &[a, b, c], &mark), Ok(()));
        assert!(fits_keys(v2, false, &[b, a], &mark).is_err());
        assert!(fits_keys(v2, false, &[a], &mark).is_err());
        assert!(fits_keys(v2, false, &[a, b], &mark.replace(v2, "samplers-v1")).is_err());
        assert!(fits_keys(v2, false, &[a, b], "").is_err());
        assert_eq!(fits_keys(v2, false, &[], &mark_of(v2, false, &[])), Ok(()));
        let (v3, h) = (version_of(1, false, false), Entry::Heap(heap_key(&some_heap(0, 0.0))));
        let mark = mark_of(v3, true, &[a, h, b]);
        assert_eq!(fits_keys(v3, true, &[a, h, b, c], &mark), Ok(()));
        assert!(fits_keys(v3, true, &[h, a, b], &mark).is_err());
        assert!(fits_keys(v3, true, &[a, b, h], &mark).is_err());
        assert!(fits_keys(version_of(2, false, false), true, &[a, h, b], &mark).is_err());
        assert!(fits_keys(v2, false, &[a, h, b], &mark).is_err());
    }

    /// On a device: the list's samplers are made at the first call, a new
    /// one is added to the file's end, and a second start reads the same
    /// order back (a list of static samplers alone, as before).
    #[test]
    fn a_new_sampler_goes_to_the_end_of_the_file() {
        let Some(host) = crate::host::host() else {
            return; // no host device
        };
        let dir = std::env::temp_dir().join(format!("victory-samplers-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("a folder for the test");
        let (a, b, c) = (some(0x15, 12.0), some(0x14, 12.0), some(0x15, f32::MAX));
        std::fs::write(dir.join(LIST_FILE), format!("{}\n{}\n", line(&key(&a)), line(&key(&b)))).expect("a list");
        let mut order = Order::start(&host.device, Some(&dir), 0, false);
        assert_eq!(order.kept.len(), 2);
        let has = |o: &Order, s: &D3D12_STATIC_SAMPLER_DESC| o.seen.contains(&Entry::Static(key(s)));
        assert!(has(&order, &a) && has(&order, &b) && !has(&order, &c));
        order.add(&host.device, Entry::Static(key(&c)));
        // (A second asking adds nothing.)
        order.add(&host.device, Entry::Static(key(&c)));
        assert_eq!(order.kept.len(), 3);
        let text = std::fs::read_to_string(dir.join(LIST_FILE)).expect("the list");
        assert_eq!(parse(&text), vec![key(&a), key(&b), key(&c)]);
        let again = Order::start(&host.device, Some(&dir), 0, false);
        assert_eq!(again.kept.len(), 3);
        assert!(again.late.is_empty() && again.heaps.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A new cache: its folder does not exist yet when the first samplers
    /// are made. The list is written there all the same (the folder made
    /// first), and the next launch makes them in the same order.
    #[test]
    fn the_list_is_written_into_a_folder_not_made_yet() {
        let root = tempfile::tempdir().expect("a folder");
        let (s1, s2) = (Entry::Static(key(&some(0x95, 12.0))), Entry::Static(key(&some(0x14, 12.0))));
        let h1 = Entry::Heap(heap_key(&some_heap(0, 0.0)));
        // Without a device: the whole list saved into a folder two levels
        // down that is not there.
        let dir = root.path().join("cache").join("pipelines");
        let saved = Order {
            seen: HashSet::new(),
            listed: 0,
            most: MOST,
            kept: Vec::new(),
            heaps: Vec::new(),
            slot: 0,
            file: Some(dir.join(FIRST_FILE)),
            tagged: true,
            strict: false,
            late: HashSet::new(),
            plugin: None,
            unlisted: false,
            at: HashMap::new(),
            prefix: Vec::new(),
        };
        saved.save(&[s1, h1, s2]);
        let text = std::fs::read_to_string(dir.join(FIRST_FILE)).expect("the list, in the folder made for it");
        assert_eq!(parse_entries(&text), vec![s1, h1, s2]);
        let Some(host) = crate::host::host() else {
            return; // no host device
        };
        let device = &host.device;
        // On a device, as a new install starts: no folder, no list.
        let dir = root.path().join("new").join("pipelines");
        let mut first = Order::start(device, Some(&dir), 1, false);
        assert!(dir.join(FIRST_FILE).exists(), "the empty list is written at the start");
        for e in [h1, s1, s2] {
            first.add(device, e);
        }
        let text = std::fs::read_to_string(dir.join(FIRST_FILE)).expect("the list");
        assert_eq!(parse_entries(&text), vec![h1, s1, s2]);
        // The next launch makes the same samplers in the same order.
        let again = Order::start(device, Some(&dir), 1, false);
        assert_eq!((again.listed, again.kept.len(), again.heaps.len(), again.slot), (3, 2, 1, 1));
        assert!(again.late.is_empty());
        let text = std::fs::read_to_string(dir.join(FIRST_FILE)).expect("the list");
        assert_eq!(parse_entries(&text), vec![h1, s1, s2]);
        // Without the tag (VICTORY_SAMPLER_FIRST=0) the same holds.
        let dir = root.path().join("old").join("pipelines");
        let mut first = Order::start(device, Some(&dir), 0, false);
        first.add(device, s2);
        first.add(device, s1);
        let again = Order::start(device, Some(&dir), 0, false);
        assert_eq!(again.kept.len(), 2);
        let text = std::fs::read_to_string(dir.join(LIST_FILE)).expect("the list");
        assert_eq!(parse(&text), vec![key(&some(0x14, 12.0)), key(&some(0x95, 12.0))]);
    }

    /// On a device, `VICTORY_SAMPLER_FIRST` on: static and heap samplers
    /// go to the list in the order they come; the next start makes them in
    /// that order (heap ones in a heap of ours). Strict, every static one
    /// added is late; else only those after a heap sampler past the list's
    /// end, and a static sampler past it is still listed.
    #[test]
    fn heap_and_static_samplers_share_one_list() {
        let Some(host) = crate::host::host() else {
            return; // no host device
        };
        let device = &host.device;
        let dir = tempfile::tempdir().expect("a folder");
        let (s1, s2) = (Entry::Static(key(&some(0x95, 12.0))), Entry::Static(key(&some(0x14, 12.0))));
        let (h1, h2) = (Entry::Heap(heap_key(&some_heap(0, 0.0))), Entry::Heap(heap_key(&some_heap(0, 1.0))));
        let mut order = Order::start(device, Some(dir.path()), 1, false);
        assert_eq!(order.listed, 0);
        for e in [h1, s1, h1, h2, s2, s1] {
            order.add(device, e);
        }
        assert_eq!((order.listed, order.kept.len(), order.heaps.len(), order.slot), (4, 2, 1, 2));
        assert!(order.late.is_empty(), "nothing late when not strict and nothing unlisted");
        let text = std::fs::read_to_string(dir.path().join(FIRST_FILE)).expect("the list");
        assert_eq!(parse_entries(&text), vec![h1, s1, h2, s2]);
        assert!(!dir.path().join(LIST_FILE).exists());
        let again = Order::start(device, Some(dir.path()), 1, false);
        assert_eq!((again.listed, again.kept.len(), again.heaps.len(), again.slot), (4, 2, 1, 2));
        // A list of static samplers alone (the switch at 0) takes none of the heap ones.
        let old = Order::start(device, Some(dir.path()), 0, false);
        assert_eq!((old.listed, old.heaps.len()), (0, 0));
        // Strict: a static sampler new in this launch is late.
        let strict_dir = tempfile::tempdir().expect("a folder");
        let mut strict = Order::start(device, Some(strict_dir.path()), 2, false);
        strict.add(device, h1);
        strict.add(device, s1);
        assert_eq!(strict.late, HashSet::from([key(&some(0x95, 12.0))]));
        // Full: the heap sampler past the end is not listed, and the static
        // one after it is listed but late.
        let full_dir = tempfile::tempdir().expect("a folder");
        let mut full = Order::start(device, Some(full_dir.path()), 1, false);
        full.most = 2;
        for e in [s1, h1, h2, s2] {
            full.add(device, e);
        }
        assert!(full.unlisted);
        assert!(!full.seen.contains(&h2) && full.seen.contains(&s2));
        assert_eq!(full.late, HashSet::from([key(&some(0x14, 12.0))]));
        let text = std::fs::read_to_string(full_dir.path().join(FIRST_FILE)).expect("the list");
        assert_eq!(parse_entries(&text), vec![s1, h1, s2]);
    }

    /// On a device, with the seed: a new cache's list starts with the seed's
    /// 26; a list of 0.4.5-dev.1 is rewritten seed-first, the rest in its
    /// order; the next start reads the same list back.
    #[test]
    fn a_seeded_start_makes_the_seed_first() {
        let Some(host) = crate::host::host() else {
            return; // no host device
        };
        let device = &host.device;
        let seed: Vec<Entry> = SEED.iter().copied().map(Entry::Static).collect();
        let new_dir = tempfile::tempdir().expect("a folder");
        let fresh = Order::start(device, Some(new_dir.path()), 1, true);
        assert_eq!((fresh.listed, fresh.kept.len(), fresh.heaps.len()), (26, 26, 0));
        assert!(fresh.late.is_empty());
        let text = std::fs::read_to_string(new_dir.path().join(FIRST_FILE)).expect("the list");
        assert_eq!(parse_entries(&text), seed);
        assert!(text.lines().take(26).all(|l| l.starts_with("s ")));
        let (h1, h2) = (Entry::Heap(heap_key(&some_heap(0, 0.0))), Entry::Heap(heap_key(&some_heap(0x15, -1.0))));
        let new = Entry::Static(key(&some(0x15, 12.0)));
        let dev1 = [h1, seed[3], new, seed[0], h2];
        let old_dir = tempfile::tempdir().expect("a folder");
        let text: String = dev1.iter().map(|e| entry_line(e, true) + "\n").collect();
        std::fs::write(old_dir.path().join(FIRST_FILE), text).expect("a list of 0.4.5-dev.1");
        let healed = Order::start(device, Some(old_dir.path()), 1, true);
        assert_eq!((healed.listed, healed.kept.len(), healed.heaps.len(), healed.slot), (29, 27, 1, 2));
        let text = std::fs::read_to_string(old_dir.path().join(FIRST_FILE)).expect("the list");
        let want: Vec<Entry> = seed.iter().copied().chain([h1, new, h2]).collect();
        assert_eq!(parse_entries(&text), want);
        assert_eq!(healed.at.get(&seed[0]), Some(&0));
        assert_eq!(healed.at.get(&h1), Some(&26));
        let again = Order::start(device, Some(old_dir.path()), 1, true);
        assert_eq!(again.listed, 29);
        let text = std::fs::read_to_string(old_dir.path().join(FIRST_FILE)).expect("the list");
        assert_eq!(parse_entries(&text), want);
        // Seed off: the list as it is, no seed.
        let plain_dir = tempfile::tempdir().expect("a folder");
        let plain = Order::start(device, Some(plain_dir.path()), 1, false);
        assert_eq!(plain.listed, 0);
        assert!(plain.plugin.is_none());
    }

    /// A late root signature is known by its bytes.
    #[test]
    fn a_late_root_is_known_by_its_bytes() {
        assert!(!is_late_root(b"a root signature never said late"));
        late_root(b"a root signature of this test");
        assert!(is_late_root(b"a root signature of this test"));
        assert!(!is_late_root(b"another root signature of this test"));
    }

    /// A layer pass's root signature, as serialized, gives back its static
    /// samplers for the kept order.
    #[test]
    fn a_blob_gives_back_its_samplers() {
        let a = some(0x15, 12.0);
        let samplers = [a];
        let desc = D3D12_ROOT_SIGNATURE_DESC {
            NumParameters: 0,
            pParameters: std::ptr::null(),
            NumStaticSamplers: 1,
            pStaticSamplers: samplers.as_ptr(),
            Flags: D3D12_ROOT_SIGNATURE_FLAG_NONE,
        };
        let mut blob: Option<ID3DBlob> = None;
        // SAFETY: the description points at the live array above.
        let bytes = unsafe {
            if D3D12SerializeRootSignature(&desc, D3D_ROOT_SIGNATURE_VERSION_1, &mut blob, None).is_err() {
                return; // no D3D12 here
            }
            let blob = blob.expect("a blob");
            std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize()).to_vec()
        };
        let back = in_blob(&bytes);
        assert_eq!(back.iter().map(key).collect::<Vec<_>>(), vec![key(&a)]);
        assert!(in_blob(b"not a root signature").is_empty());
    }

    /// The source files of the crate with `call` on a line that is not a
    /// comment, and how many such lines each has.
    fn calls(call: &str) -> Vec<(String, usize)> {
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut found = Vec::new();
        let mut stack = vec![src.clone()];
        while let Some(d) = stack.pop() {
            for e in std::fs::read_dir(&d).expect("the source folder") {
                let p = e.expect("an entry").path();
                if p.is_dir() {
                    stack.push(p);
                } else if p.extension().is_some_and(|x| x == "rs") {
                    let text = std::fs::read_to_string(&p).expect("a source file");
                    let n = text.lines().filter(|l| !l.trim_start().starts_with("//") && l.contains(call)).count();
                    if n > 0 {
                        let rel = p.strip_prefix(&src).expect("under src").to_string_lossy().replace('\\', "/");
                        found.push((rel, n));
                    }
                }
            }
        }
        found
    }

    /// Every root signature the layer makes outside tests and the replay
    /// tool goes through the kept order: made by [`create_root`], or by
    /// the title's path that calls [`before`] first. A new
    /// `CreateRootSignature` call must be routed (or listed here if it is
    /// test code).
    #[test]
    fn every_root_signature_goes_through_the_list() {
        // (file, direct calls allowed): this module (and the probe in its
        // tests), the title's path, the replay tool, and test-only code.
        let allowed: &[(&str, usize)] = &[
            ("pipeline/samplers.rs", 3),
            ("pipeline/host.rs", 1),
            ("replay/play.rs", 1),
            ("replay/play/merge.rs", 1),
            ("indirect.rs", 3),
            ("indirect/bench.rs", 1),
            ("tiles.rs", 1),
            ("resource.rs", 1),
        ];
        // (Put together, so that this line is not one.)
        for (file, n) in &calls(&[".CreateRoot", "Signature(0"].concat()) {
            let allowed_n = allowed.iter().find(|(f, _)| f == file).map_or(0, |(_, n)| *n);
            assert!(*n <= allowed_n, "{file} makes {n} root signatures directly (allowed {allowed_n}): route them through crate::pipeline::create_root_signature");
        }
    }

    /// Every heap sampler the layer makes outside tests and the replay tool
    /// goes through the list: made by [`create_sampler`]. A new
    /// `CreateSampler` call must be routed through
    /// `crate::pipeline::create_sampler`.
    #[test]
    fn every_sampler_goes_through_the_list() {
        // (file, direct calls allowed): this module (its heap of listed
        // samplers, `create_sampler`, and the probe in its tests), and the
        // replay tool.
        let allowed: &[(&str, usize)] = &[("pipeline/samplers.rs", 3), ("replay/play.rs", 2)];
        // (Put together, so that this line is not one.)
        for (file, n) in &calls(&[".Create", "Sampler("].concat()) {
            let allowed_n = allowed.iter().find(|(f, _)| f == file).map_or(0, |(_, n)| *n);
            assert!(*n <= allowed_n, "{file} makes {n} samplers directly (allowed {allowed_n}): route them through crate::pipeline::create_sampler");
        }
    }

    /// The two-process probe of the BAD state: a compute
    /// pipeline with a comparison static sampler (`SampleCmpLevelZero` on a
    /// depth ramp) is made and stored in a pipeline library by one process,
    /// then loaded by another that made its samplers in another order, and
    /// its result is compared with the same pipeline made in that process.
    ///
    /// - `raw-static`: the storing process makes another static sampler
    ///   (point, no comparison) before the pipeline's (issue #1459).
    /// - `raw-heap`: the storing process makes 24 heap samplers before the
    ///   static one, the loading one makes the static one first (the two
    ///   30 Nov launches, without a list of heap samplers).
    /// - `raw-heaponly`: the storing process makes an empty sampler heap
    ///   before the static sampler.
    /// - `kept`: both go through a list of both kinds as `VICTORY_SAMPLER_FIRST`
    ///   does, with the storing process's samplers in the `raw-heap` order.
    ///
    /// Each with a root signature as a test pass's (`plain`, FXC code) and
    /// as the title's (`direct`: version 1.1, both heaps directly indexed,
    /// shader model 6.6 code from the PC `dxc.exe`, the sampler heap bound).
    /// The raw schemes are said, not asserted (they tell how this host
    /// numbers samplers); `kept` is asserted.
    #[test]
    fn a_loaded_pipeline_samples_as_a_made_one_in_another_process() {
        if let Ok(phase) = std::env::var(probe::PHASE) {
            probe::child(&phase);
            return;
        }
        if probe::device().is_none() {
            return; // no D3D12 device here
        }
        let dir = tempfile::tempdir().expect("a folder");
        let exe = std::env::current_exe().expect("the test binary");
        let mut codes = vec![("plain", vec![probe::fxc()]), ("graphics", probe::fxc_graphics())];
        match probe::dxc(dir.path()) {
            Some(code) => codes.push(("direct", vec![code])),
            None => eprintln!("sampler probe: no PC dxc.exe, the direct root signature is not probed"),
        }
        let mut kept = Vec::new();
        for (form, code) in &codes {
            let code_file = dir.path().join(form);
            for (i, code) in code.iter().enumerate() {
                std::fs::write(probe::code_file(&code_file, i), code).expect("the probe code");
            }
            for scheme in ["raw-static", "raw-many", "raw-heap", "raw-heaponly", "kept"] {
                let sub = dir.path().join(format!("{form}-{scheme}"));
                std::fs::create_dir_all(&sub).expect("a folder");
                for phase in ["store", "load"] {
                    let status = std::process::Command::new(&exe)
                        .args([probe::NAME, "--exact", "--nocapture", "--test-threads=1"])
                        .env(probe::PHASE, phase)
                        .env(probe::SCHEME, scheme)
                        .env(probe::FORM, form)
                        .env(probe::CODE, &code_file)
                        .env(probe::DIR, &sub)
                        .status()
                        .expect("the test binary runs");
                    assert!(status.success(), "the {phase} process of {form} {scheme} failed");
                }
                let read = |name: &str| -> Vec<f32> {
                    std::fs::read(sub.join(name)).expect("a result").chunks_exact(4).map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])).collect()
                };
                let (stored, made, loaded) = (read("stored.bin"), read("made.bin"), read("loaded.bin"));
                assert_eq!(stored, made, "{form} {scheme}: the pipeline made in each process samples the same");
                let same = made == loaded;
                eprintln!("sampler probe {form} {scheme}: loaded samples as made: {same}
  made   {made:?}
  loaded {loaded:?}");
                if scheme == "kept" {
                    kept.push((*form, same, made, loaded));
                }
            }
        }
        for (form, same, made, loaded) in kept {
            assert!(same, "{form}: with the list, a loaded pipeline samples as a made one: made {made:?}, loaded {loaded:?}");
        }
    }

    mod probe {
        use super::*;
        use windows::Win32::Foundation::CloseHandle;
        use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0;
        use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_R32_FLOAT, DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC};
        use windows::Win32::System::Threading::{CreateEventW, INFINITE, WaitForSingleObject};
        use windows::core::Interface;

        pub(super) const PHASE: &str = "VICTORY_SAMPLER_PROBE_PHASE";
        pub(super) const SCHEME: &str = "VICTORY_SAMPLER_PROBE_SCHEME";
        pub(super) const DIR: &str = "VICTORY_SAMPLER_PROBE_DIR";
        pub(super) const FORM: &str = "VICTORY_SAMPLER_PROBE_FORM";
        pub(super) const CODE: &str = "VICTORY_SAMPLER_PROBE_CODE";
        pub(super) const NAME: &str =
            "pipeline::samplers::tests::a_loaded_pipeline_samples_as_a_made_one_in_another_process";

        /// Results per dispatch.
        const N: usize = 32;
        /// The depth ramp: eight texels.
        const RAMP: [f32; 8] = [0.0, 0.1, 0.3, 0.45, 0.55, 0.7, 0.9, 1.0];
        /// Heap samplers the storing process of `raw-heap` makes first.
        const HEAP_SAMPLERS: usize = 24;

        const CS: &str = r#"
Texture2D<float> depth : register(t0);
SamplerComparisonState shadow : register(s0);
RWStructuredBuffer<float> result : register(u0);
[numthreads(32, 1, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    float u = (id.x + 0.5) / 32.0;
    result[id.x] = depth.SampleCmpLevelZero(shadow, float2(u, 0.5), 0.5);
}
"#;

        /// The `i`-th code file of a form whose files start with `base`.
        pub(super) fn code_file(base: &Path, i: usize) -> PathBuf {
            base.with_extension(format!("{i}.bin"))
        }

        /// The compute code of the direct form: also a heap sampler read
        /// through the directly indexed heap (slot 0, point), as the
        /// title's translated shaders read theirs.
        const DIRECT: &str = r#"
Texture2D<float> depth : register(t0);
SamplerComparisonState shadow : register(s0);
RWStructuredBuffer<float> result : register(u0);
[numthreads(32, 1, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    float u = (id.x + 0.5) / 32.0;
    SamplerState heap = SamplerDescriptorHeap[0];
    result[id.x] = depth.SampleCmpLevelZero(shadow, float2(u, 0.5), 0.5) + 10.0 * depth.SampleLevel(heap, float2(u, 0.5), 0);
}
"#;

        const GRAPHICS: &str = r#"
Texture2D<float> depth : register(t0);
SamplerComparisonState shadow : register(s0);
float4 vs(uint id : SV_VertexID) : SV_Position {
    float2 p = float2((id << 1) & 2, id & 2);
    return float4(p * float2(2, -2) + float2(-1, 1), 0, 1);
}
float ps(float4 at : SV_Position) : SV_Target {
    return depth.SampleCmpLevelZero(shadow, float2(at.x / 32.0, 0.5), 0.5);
}
"#;

        /// The probe's vertex and pixel code (FXC, 5.1).
        pub(super) fn fxc_graphics() -> Vec<Vec<u8>> {
            let vs = crate::host::compile(GRAPHICS, windows::core::s!("vs"), windows::core::s!("vs_5_1")).expect("the probe's vertex shader");
            let ps = crate::host::compile(GRAPHICS, windows::core::s!("ps"), windows::core::s!("ps_5_1")).expect("the probe's pixel shader");
            vec![vs, ps]
        }

        /// The probe's code for the plain root signature (FXC, 5.1).
        pub(super) fn fxc() -> Vec<u8> {
            crate::host::compile(CS, windows::core::s!("main"), windows::core::s!("cs_5_1")).expect("the probe shader compiles")
        }

        /// The probe's code for the title's root signature (the PC `dxc.exe`,
        /// 6.6; `VICTORY_PC_DXC`, else the newest Windows SDK's).
        pub(super) fn dxc(dir: &Path) -> Option<Vec<u8>> {
            let dxc = match std::env::var_os("VICTORY_PC_DXC") {
                Some(p) => PathBuf::from(p),
                None => victory_shader::emit::validator::Validator::default_path()?.with_file_name("dxc.exe"),
            };
            if !dxc.exists() {
                return None;
            }
            let (hlsl, out) = (dir.join("probe.hlsl"), dir.join("probe.dxil"));
            std::fs::write(&hlsl, DIRECT).ok()?;
            let status = std::process::Command::new(dxc)
                .args(["-nologo", "-T", "cs_6_6", "-E", "main", "-Fo"])
                .arg(&out)
                .arg(&hlsl)
                .status()
                .ok()?;
            assert!(status.success(), "dxc failed for the probe");
            std::fs::read(out).ok()
        }

        pub(super) fn device() -> Option<ID3D12Device> {
            let mut device: Option<ID3D12Device> = None;
            // SAFETY: a plain device creation.
            unsafe { D3D12CreateDevice(None, D3D_FEATURE_LEVEL_12_0, &mut device) }.ok()?;
            device
        }

        /// The comparison sampler of the pipeline (`0x95`, less or equal).
        fn shadow() -> D3D12_STATIC_SAMPLER_DESC {
            D3D12_STATIC_SAMPLER_DESC {
                Filter: D3D12_FILTER_COMPARISON_MIN_MAG_LINEAR_MIP_POINT,
                AddressU: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
                AddressV: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
                AddressW: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
                MaxAnisotropy: 1,
                ComparisonFunc: D3D12_COMPARISON_FUNC_LESS_EQUAL,
                BorderColor: D3D12_STATIC_BORDER_COLOR_OPAQUE_WHITE,
                MaxLOD: f32::MAX,
                ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
                ..Default::default()
            }
        }

        /// Another static sampler, unlike the pipeline's: point, no comparison.
        fn other() -> D3D12_STATIC_SAMPLER_DESC {
            D3D12_STATIC_SAMPLER_DESC {
                Filter: D3D12_FILTER_MIN_MAG_MIP_POINT,
                ComparisonFunc: D3D12_COMPARISON_FUNC_NEVER,
                MipLODBias: 0.5,
                ..shadow()
            }
        }

        /// Heap samplers unlike the static one: point, no comparison.
        fn heap_samplers() -> Vec<D3D12_SAMPLER_DESC> {
            (0..HEAP_SAMPLERS)
                .map(|i| D3D12_SAMPLER_DESC {
                    Filter: D3D12_FILTER_MIN_MAG_MIP_POINT,
                    AddressU: D3D12_TEXTURE_ADDRESS_MODE_WRAP,
                    AddressV: D3D12_TEXTURE_ADDRESS_MODE_WRAP,
                    AddressW: D3D12_TEXTURE_ADDRESS_MODE_WRAP,
                    MipLODBias: i as f32 * 0.25,
                    MaxAnisotropy: 1,
                    ComparisonFunc: D3D12_COMPARISON_FUNC_NEVER,
                    MaxLOD: f32::MAX,
                    ..Default::default()
                })
                .collect()
        }

        fn sampler_heap(device: &ID3D12Device, n: u32) -> ID3D12DescriptorHeap {
            // SAFETY: plain heap creation.
            unsafe {
                device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER,
                    NumDescriptors: n,
                    Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                    NodeMask: 0,
                })
            }
            .expect("a sampler heap")
        }

        /// The title's heap samplers into `heap`, through the list if there is one.
        fn title_samplers(device: &ID3D12Device, heap: &ID3D12DescriptorHeap, order: Option<&mut Order>) {
            let mut order = order;
            // SAFETY: slots inside the live heap.
            unsafe {
                let step = device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER) as usize;
                let start = heap.GetCPUDescriptorHandleForHeapStart().ptr;
                for (i, d) in heap_samplers().iter().enumerate() {
                    if let Some(order) = order.as_deref_mut() {
                        order.add(device, Entry::Heap(heap_key(d)));
                    }
                    device.CreateSampler(d, D3D12_CPU_DESCRIPTOR_HANDLE { ptr: start + i * step });
                }
            }
        }

        /// The pipeline's root signature: a table of one view and a root
        /// view to write; `direct`: version 1.1 with both heaps directly
        /// indexed, as the title's.
        fn root(device: &ID3D12Device, direct: bool) -> ID3D12RootSignature {
            let range = D3D12_DESCRIPTOR_RANGE1 {
                RangeType: D3D12_DESCRIPTOR_RANGE_TYPE_SRV,
                NumDescriptors: 1,
                BaseShaderRegister: 0,
                RegisterSpace: 0,
                Flags: D3D12_DESCRIPTOR_RANGE_FLAG_NONE,
                OffsetInDescriptorsFromTableStart: 0,
            };
            let params = [
                D3D12_ROOT_PARAMETER1 {
                    ParameterType: D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE,
                    Anonymous: D3D12_ROOT_PARAMETER1_0 {
                        DescriptorTable: D3D12_ROOT_DESCRIPTOR_TABLE1 { NumDescriptorRanges: 1, pDescriptorRanges: &range },
                    },
                    ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
                },
                D3D12_ROOT_PARAMETER1 {
                    ParameterType: D3D12_ROOT_PARAMETER_TYPE_UAV,
                    Anonymous: D3D12_ROOT_PARAMETER1_0 {
                        Descriptor: D3D12_ROOT_DESCRIPTOR1 { ShaderRegister: 0, RegisterSpace: 0, Flags: D3D12_ROOT_DESCRIPTOR_FLAG_NONE },
                    },
                    ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
                },
            ];
            let samplers = [shadow()];
            let flags = if direct {
                D3D12_ROOT_SIGNATURE_FLAG_CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED | D3D12_ROOT_SIGNATURE_FLAG_SAMPLER_HEAP_DIRECTLY_INDEXED
            } else {
                D3D12_ROOT_SIGNATURE_FLAG_NONE
            };
            let desc = D3D12_VERSIONED_ROOT_SIGNATURE_DESC {
                Version: D3D_ROOT_SIGNATURE_VERSION_1_1,
                Anonymous: D3D12_VERSIONED_ROOT_SIGNATURE_DESC_0 {
                    Desc_1_1: D3D12_ROOT_SIGNATURE_DESC1 {
                        NumParameters: params.len() as u32,
                        pParameters: params.as_ptr(),
                        NumStaticSamplers: 1,
                        pStaticSamplers: samplers.as_ptr(),
                        Flags: flags,
                    },
                },
            };
            let mut blob: Option<ID3DBlob> = None;
            // SAFETY: the description points at live arrays; the blob owns its bytes.
            unsafe {
                D3D12SerializeVersionedRootSignature(&desc, &mut blob, None).expect("a root signature");
                let blob = blob.expect("a blob");
                let bytes = std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize());
                device.CreateRootSignature(0, bytes).expect("a root signature")
            }
        }

        fn buffer(device: &ID3D12Device, bytes: u64, heap: D3D12_HEAP_TYPE, flags: D3D12_RESOURCE_FLAGS) -> ID3D12Resource {
            let props = D3D12_HEAP_PROPERTIES { Type: heap, ..Default::default() };
            let desc = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                Width: bytes,
                Height: 1,
                DepthOrArraySize: 1,
                MipLevels: 1,
                Format: DXGI_FORMAT_UNKNOWN,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                Flags: flags,
                ..Default::default()
            };
            let state = if heap == D3D12_HEAP_TYPE_UPLOAD { D3D12_RESOURCE_STATE_GENERIC_READ } else { D3D12_RESOURCE_STATE_COMMON };
            let mut made: Option<ID3D12Resource> = None;
            // SAFETY: plain resource creation.
            unsafe { device.CreateCommittedResource(&props, D3D12_HEAP_FLAG_NONE, &desc, state, None, &mut made) }.expect("a buffer");
            made.expect("a buffer")
        }

        /// What `pso` writes: `N` comparison results across the ramp.
        fn run(device: &ID3D12Device, root: &ID3D12RootSignature, pso: &ID3D12PipelineState, samplers: Option<&ID3D12DescriptorHeap>) -> Vec<f32> {
            const PITCH: u32 = 256;
            // SAFETY: objects of our own, waited for before they go; the
            // mappings are of the sizes made.
            unsafe {
                let queue: ID3D12CommandQueue = device
                    .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_DIRECT, ..Default::default() })
                    .expect("a queue");
                let allocator: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).expect("an allocator");
                let list: ID3D12GraphicsCommandList =
                    device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None).expect("a list");
                let texture = {
                    let props = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() };
                    let desc = D3D12_RESOURCE_DESC {
                        Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                        Width: RAMP.len() as u64,
                        Height: 1,
                        DepthOrArraySize: 1,
                        MipLevels: 1,
                        Format: DXGI_FORMAT_R32_FLOAT,
                        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                        ..Default::default()
                    };
                    let mut made: Option<ID3D12Resource> = None;
                    device
                        .CreateCommittedResource(&props, D3D12_HEAP_FLAG_NONE, &desc, D3D12_RESOURCE_STATE_COPY_DEST, None, &mut made)
                        .expect("a texture");
                    made.expect("a texture")
                };
                let upload = buffer(device, u64::from(PITCH), D3D12_HEAP_TYPE_UPLOAD, D3D12_RESOURCE_FLAG_NONE);
                let mut data = std::ptr::null_mut();
                upload.Map(0, None, Some(&mut data)).expect("a mapping");
                std::ptr::copy_nonoverlapping(RAMP.as_ptr(), data.cast::<f32>(), RAMP.len());
                let out_bytes = (N * 4) as u64;
                let out = buffer(device, out_bytes, D3D12_HEAP_TYPE_DEFAULT, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS);
                let back = buffer(device, out_bytes, D3D12_HEAP_TYPE_READBACK, D3D12_RESOURCE_FLAG_NONE);
                let views: ID3D12DescriptorHeap = device
                    .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                        Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                        NumDescriptors: 1,
                        Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                        NodeMask: 0,
                    })
                    .expect("a view heap");
                device.CreateShaderResourceView(
                    &texture,
                    Some(&D3D12_SHADER_RESOURCE_VIEW_DESC {
                        Format: DXGI_FORMAT_R32_FLOAT,
                        ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
                        Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                        Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 { Texture2D: D3D12_TEX2D_SRV { MipLevels: 1, ..Default::default() } },
                    }),
                    views.GetCPUDescriptorHandleForHeapStart(),
                );
                let src = D3D12_TEXTURE_COPY_LOCATION {
                    pResource: std::mem::transmute_copy(&upload),
                    Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                        PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                            Offset: 0,
                            Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                                Format: DXGI_FORMAT_R32_FLOAT,
                                Width: RAMP.len() as u32,
                                Height: 1,
                                Depth: 1,
                                RowPitch: PITCH,
                            },
                        },
                    },
                };
                let dst = D3D12_TEXTURE_COPY_LOCATION {
                    pResource: std::mem::transmute_copy(&texture),
                    Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
                };
                list.CopyTextureRegion(&dst, 0, 0, 0, &src, None);
                list.ResourceBarrier(&[
                    crate::host::transition(&texture, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE),
                    crate::host::transition(&out, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_UNORDERED_ACCESS),
                ]);
                list.SetComputeRootSignature(root);
                match samplers {
                    Some(samplers) => list.SetDescriptorHeaps(&[Some(views.clone()), Some(samplers.clone())]),
                    None => list.SetDescriptorHeaps(&[Some(views.clone())]),
                }
                list.SetComputeRootDescriptorTable(0, views.GetGPUDescriptorHandleForHeapStart());
                list.SetComputeRootUnorderedAccessView(1, out.GetGPUVirtualAddress());
                list.SetPipelineState(pso);
                list.Dispatch(1, 1, 1);
                list.ResourceBarrier(&[crate::host::transition(&out, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
                list.CopyBufferRegion(&back, 0, &out, 0, out_bytes);
                list.Close().expect("a closed list");
                queue.ExecuteCommandLists(&[Some(list.cast().expect("a list"))]);
                let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).expect("a fence");
                let event = CreateEventW(None, false, false, None).expect("an event");
                queue.Signal(&fence, 1).expect("a signal");
                fence.SetEventOnCompletion(1, event).expect("an event on completion");
                WaitForSingleObject(event, INFINITE);
                let _ = CloseHandle(event);
                let mut read = std::ptr::null_mut();
                back.Map(0, None, Some(&mut read)).expect("a mapping");
                std::slice::from_raw_parts(read.cast::<f32>(), N).to_vec()
            }
        }

        /// What the graphics `pso` draws: `N` comparison results across the
        /// ramp, one a pixel of a 32 by 1 target.
        fn draw(device: &ID3D12Device, root: &ID3D12RootSignature, pso: &ID3D12PipelineState, samplers: Option<&ID3D12DescriptorHeap>) -> Vec<f32> {
            const PITCH: u32 = 256;
            // SAFETY: objects of our own, waited for before they go; the
            // mappings are of the sizes made.
            unsafe {
                let queue: ID3D12CommandQueue = device
                    .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_DIRECT, ..Default::default() })
                    .expect("a queue");
                let allocator: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).expect("an allocator");
                let list: ID3D12GraphicsCommandList =
                    device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None).expect("a list");
                let texture2d = |width: u64, state: D3D12_RESOURCE_STATES, flags: D3D12_RESOURCE_FLAGS| {
                    let props = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() };
                    let desc = D3D12_RESOURCE_DESC {
                        Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                        Width: width,
                        Height: 1,
                        DepthOrArraySize: 1,
                        MipLevels: 1,
                        Format: DXGI_FORMAT_R32_FLOAT,
                        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                        Flags: flags,
                        ..Default::default()
                    };
                    let mut made: Option<ID3D12Resource> = None;
                    device.CreateCommittedResource(&props, D3D12_HEAP_FLAG_NONE, &desc, state, None, &mut made).expect("a texture");
                    made.expect("a texture")
                };
                let texture = texture2d(RAMP.len() as u64, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_FLAG_NONE);
                let target = texture2d(N as u64, D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET);
                let upload = buffer(device, u64::from(PITCH), D3D12_HEAP_TYPE_UPLOAD, D3D12_RESOURCE_FLAG_NONE);
                let mut data = std::ptr::null_mut();
                upload.Map(0, None, Some(&mut data)).expect("a mapping");
                std::ptr::copy_nonoverlapping(RAMP.as_ptr(), data.cast::<f32>(), RAMP.len());
                let back = buffer(device, u64::from(PITCH), D3D12_HEAP_TYPE_READBACK, D3D12_RESOURCE_FLAG_NONE);
                let views: ID3D12DescriptorHeap = device
                    .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                        Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                        NumDescriptors: 1,
                        Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                        NodeMask: 0,
                    })
                    .expect("a view heap");
                let rtvs: ID3D12DescriptorHeap = device
                    .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC { Type: D3D12_DESCRIPTOR_HEAP_TYPE_RTV, NumDescriptors: 1, ..Default::default() })
                    .expect("a target heap");
                device.CreateShaderResourceView(
                    &texture,
                    Some(&D3D12_SHADER_RESOURCE_VIEW_DESC {
                        Format: DXGI_FORMAT_R32_FLOAT,
                        ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
                        Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                        Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 { Texture2D: D3D12_TEX2D_SRV { MipLevels: 1, ..Default::default() } },
                    }),
                    views.GetCPUDescriptorHandleForHeapStart(),
                );
                let rtv = rtvs.GetCPUDescriptorHandleForHeapStart();
                device.CreateRenderTargetView(&target, None, rtv);
                let footprint = |resource: &ID3D12Resource, width: u32| D3D12_TEXTURE_COPY_LOCATION {
                    pResource: std::mem::transmute_copy(resource),
                    Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                        PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                            Offset: 0,
                            Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                                Format: DXGI_FORMAT_R32_FLOAT,
                                Width: width,
                                Height: 1,
                                Depth: 1,
                                RowPitch: PITCH,
                            },
                        },
                    },
                };
                let whole = |resource: &ID3D12Resource| D3D12_TEXTURE_COPY_LOCATION {
                    pResource: std::mem::transmute_copy(resource),
                    Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
                };
                list.CopyTextureRegion(&whole(&texture), 0, 0, 0, &footprint(&upload, RAMP.len() as u32), None);
                list.ResourceBarrier(&[crate::host::transition(&texture, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE)]);
                list.SetGraphicsRootSignature(root);
                match samplers {
                    Some(samplers) => list.SetDescriptorHeaps(&[Some(views.clone()), Some(samplers.clone())]),
                    None => list.SetDescriptorHeaps(&[Some(views.clone())]),
                }
                list.SetGraphicsRootDescriptorTable(0, views.GetGPUDescriptorHandleForHeapStart());
                list.SetPipelineState(pso);
                list.OMSetRenderTargets(1, Some(&rtv), false, None);
                list.RSSetViewports(&[D3D12_VIEWPORT { TopLeftX: 0.0, TopLeftY: 0.0, Width: N as f32, Height: 1.0, MinDepth: 0.0, MaxDepth: 1.0 }]);
                list.RSSetScissorRects(&[windows::Win32::Foundation::RECT { left: 0, top: 0, right: N as i32, bottom: 1 }]);
                list.IASetPrimitiveTopology(windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
                list.DrawInstanced(3, 1, 0, 0);
                list.ResourceBarrier(&[crate::host::transition(&target, D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
                list.CopyTextureRegion(&footprint(&back, N as u32), 0, 0, 0, &whole(&target), None);
                list.Close().expect("a closed list");
                queue.ExecuteCommandLists(&[Some(list.cast().expect("a list"))]);
                let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).expect("a fence");
                let event = CreateEventW(None, false, false, None).expect("an event");
                queue.Signal(&fence, 1).expect("a signal");
                fence.SetEventOnCompletion(1, event).expect("an event on completion");
                WaitForSingleObject(event, INFINITE);
                let _ = CloseHandle(event);
                let mut read = std::ptr::null_mut();
                back.Map(0, None, Some(&mut read)).expect("a mapping");
                std::slice::from_raw_parts(read.cast::<f32>(), N).to_vec()
            }
        }

        fn write(dir: &Path, name: &str, values: &[f32]) {
            let bytes: Vec<u8> = values.iter().flat_map(|v| v.to_le_bytes()).collect();
            std::fs::write(dir.join(name), bytes).expect("a result");
        }

        /// Other static samplers `raw-many` makes before the pipeline's.
        const MANY: usize = 40;

        /// The other static samplers of `raw-many`, each alone in a root
        /// signature kept by the caller.
        fn many(device: &ID3D12Device) -> Vec<ID3D12RootSignature> {
            (0..MANY)
                .map(|i| {
                    let s = D3D12_STATIC_SAMPLER_DESC { MipLODBias: 0.125 * (i + 1) as f32, ..other() };
                    alone(device, &key(&s)).expect("another static sampler")
                })
                .collect()
        }

        /// One process of the probe: `store` or `load`.
        pub(super) fn child(phase: &str) {
            let scheme = std::env::var(SCHEME).expect("a scheme");
            let form = std::env::var(FORM).expect("a form");
            let (direct, graphics) = (form == "direct", form == "graphics");
            let dir = PathBuf::from(std::env::var_os(DIR).expect("a folder"));
            let base = PathBuf::from(std::env::var_os(CODE).expect("the probe code"));
            let code: Vec<Vec<u8>> =
                (0..if graphics { 2 } else { 1 }).map(|i| std::fs::read(code_file(&base, i)).expect("the probe code")).collect();
            let device = device().expect("a device");
            let kept = scheme == "kept";
            // (Lives to the end: what keeps the list's samplers made.)
            let mut order = kept.then(|| Order::start(&device, Some(&dir), 1, false));
            let title_heap = sampler_heap(&device, 64);
            let mut held: (Option<ID3D12DescriptorHeap>, Vec<ID3D12RootSignature>) = (None, Vec::new());
            if phase == "store" {
                match scheme.as_str() {
                    "raw-heaponly" => held.0 = Some(sampler_heap(&device, 64)),
                    "raw-static" => held.1.push(alone(&device, &key(&other())).expect("another static sampler")),
                    "raw-many" => {
                        held.1 = many(&device);
                        title_samplers(&device, &title_heap, None);
                    }
                    _ => title_samplers(&device, &title_heap, order.as_mut()),
                }
            }
            if let Some(order) = order.as_mut() {
                order.add(&device, Entry::Static(key(&shadow())));
            }
            let root = root(&device, direct || graphics);
            if phase == "load" {
                // What the storing process made first comes after, as in
                // the launch that loaded.
                match scheme.as_str() {
                    "raw-heap" | "kept" => title_samplers(&device, &title_heap, order.as_mut()),
                    "raw-static" => held.1.push(alone(&device, &key(&other())).expect("another static sampler")),
                    "raw-many" => {
                        held.1 = many(&device);
                        title_samplers(&device, &title_heap, None);
                    }
                    _ => {}
                }
            }
            let bound = (direct || graphics).then_some(&title_heap);
            let bytecode = |c: &Vec<u8>| D3D12_SHADER_BYTECODE { pShaderBytecode: c.as_ptr().cast(), BytecodeLength: c.len() };
            let compute = D3D12_COMPUTE_PIPELINE_STATE_DESC {
                // SAFETY: a borrowed pointer that the description never releases.
                pRootSignature: unsafe { std::mem::transmute_copy(&root) },
                CS: bytecode(&code[0]),
                ..Default::default()
            };
            let mut drawn = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
                // SAFETY: as above.
                pRootSignature: unsafe { std::mem::transmute_copy(&root) },
                VS: bytecode(&code[0]),
                PS: code.get(1).map(bytecode).unwrap_or_default(),
                SampleMask: u32::MAX,
                RasterizerState: D3D12_RASTERIZER_DESC {
                    FillMode: D3D12_FILL_MODE_SOLID,
                    CullMode: D3D12_CULL_MODE_NONE,
                    DepthClipEnable: true.into(),
                    ..Default::default()
                },
                PrimitiveTopologyType: D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
                NumRenderTargets: 1,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                ..Default::default()
            };
            drawn.BlendState.RenderTarget[0].RenderTargetWriteMask = D3D12_COLOR_WRITE_ENABLE_ALL.0 as u8;
            drawn.RTVFormats[0] = DXGI_FORMAT_R32_FLOAT;
            let name = windows::core::w!("sampler probe");
            let device1: ID3D12Device1 = device.cast().expect("a device with pipeline libraries");
            let go = |pso: &ID3D12PipelineState| if graphics { draw(&device, &root, pso, bound) } else { run(&device, &root, pso, bound) };
            // SAFETY: plain creations; the library's bytes outlive it.
            unsafe {
                let made: ID3D12PipelineState = if graphics {
                    device.CreateGraphicsPipelineState(&drawn).expect("a pipeline")
                } else {
                    device.CreateComputePipelineState(&compute).expect("a pipeline")
                };
                let file = dir.join("library.bin");
                if phase == "store" {
                    let library: ID3D12PipelineLibrary = device1.CreatePipelineLibrary(&[]).expect("an empty library");
                    library.StorePipeline(name, &made).expect("stored");
                    let mut bytes = vec![0u8; library.GetSerializedSize()];
                    library.Serialize(&mut bytes).expect("serialized");
                    std::fs::write(&file, &bytes).expect("the library written");
                    write(&dir, "stored.bin", &go(&made));
                } else {
                    let bytes = std::fs::read(&file).expect("the library");
                    let library: ID3D12PipelineLibrary = device1.CreatePipelineLibrary(&bytes).expect("the library loads");
                    let loaded: ID3D12PipelineState = if graphics {
                        library.LoadGraphicsPipeline(name, &drawn).expect("the pipeline loads")
                    } else {
                        library.LoadComputePipeline(name, &compute).expect("the pipeline loads")
                    };
                    write(&dir, "loaded.bin", &go(&loaded));
                    write(&dir, "made.bin", &go(&made));
                    drop(library);
                    drop(bytes);
                }
            }
            drop(held);
            drop(order);
        }
    }
}
