//! The console pipeline contract past the creation description: the
//! 32-byte packet
//! inside the object that the title's inline code reads (`IsWave32`,
//! `GetDescriptorX`, the copy `SetPipelineState` makes), the methods at 0x58
//! `GetInformationX` and 0x60 `SetOptionX`, and the launch parameters a list
//! sets for the dispatches after it (`SetComputeShaderLaunchParametersX`).
//!
//! All of it is behind `VICTORY_PIPELINE_PACKET` (unset or `0`: everything
//! as before, packet zero, `set_option` at 0x58):
//! - `1`: compute packets carry the program's wave-32 bit (dword 4, the bit
//!   `IsWave32` tests), the group size and `COMPUTE_PGM_RSRC2` where the
//!   console's serialized packet keeps them (an `FSPX` container's own
//!   packet is copied whole), and the padding NOPs; 0x58 answers
//!   `GetInformationX`, 0x60 records `SetOptionX`; launch parameters are
//!   recorded and checked at each dispatch.
//! - `2`: also the graphics flags in dword 1 (`UsesHardwareGSorHS`: the
//!   program set has a hardware hull or geometry stage). Kept apart: the
//!   title's state flush tests that dword of its copy.
//!
//! Nothing here changes a translation or a host pipeline: the host runs the
//! translated program at its own wave size whatever the bit says.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use crate::object::{self, E_INVALIDARG, E_NOTIMPL, E_POINTER, HRESULT, Iid, Object, PIPELINE, S_OK, Table, This, guid};

/// Dword 4 of a compute packet: the program runs as waves of 32.
pub(crate) const WAVE32: u32 = 0x10_0000;
/// Dword 1 (the context hash) of a graphics packet: a hardware hull stage.
pub(crate) const TESSELLATION: u32 = 0x1;
/// Dword 1 of a graphics packet: a hardware geometry stage.
pub(crate) const GEOMETRY: u32 = 0x2;
/// The one-dword command-processor NOP the padding dwords hold.
pub(crate) const NOP: u32 = 0x8000_0000;
/// `D3D12XBOX_DISPATCH_FLAG_W32` of `DispatchX`.
pub(crate) const DISPATCH_W32: u32 = 0x8000;
/// `D3D12XBOX_INDIRECT_ARGUMENT_TYPE_COMPUTE_SHADER_LAUNCH_PARAMETERSX`.
pub(crate) const INDIRECT_LAUNCH_PARAMETERS: u32 = 109;

#[cfg(test)]
thread_local! {
    static TEST_LEVEL: std::cell::Cell<Option<u8>> = const { std::cell::Cell::new(None) };
}

/// Runs `f` with [`level`] answering `level` on this thread (tests).
#[cfg(test)]
pub(crate) fn with_test_level<R>(level: u8, f: impl FnOnce() -> R) -> R {
    let was = TEST_LEVEL.with(|c| c.replace(Some(level)));
    let r = f();
    TEST_LEVEL.with(|c| c.set(was));
    r
}

victory_core::launch_var!("VICTORY_PIPELINE_PACKET", "0", "The console pipeline packet: 0 as before, 1 or 2");

/// `VICTORY_PIPELINE_PACKET`: 0 (default, as before), 1 or 2 (see the module).
pub(crate) fn level() -> u8 {
    #[cfg(test)]
    if let Some(level) = TEST_LEVEL.with(|c| c.get()) {
        return level;
    }
    static LEVEL: OnceLock<u8> = OnceLock::new();
    *LEVEL.get_or_init(|| {
        let level = parse_level(std::env::var("VICTORY_PIPELINE_PACKET").ok().as_deref());
        if level > 0 {
            tracing::info!(level, "VICTORY_PIPELINE_PACKET (console pipeline packet, GetInformationX/SetOptionX, launch parameters)");
        }
        level
    })
}

fn parse_level(v: Option<&str>) -> u8 {
    match v.map(str::trim) {
        Some("1") => 1,
        Some("2") => 2,
        _ => 0,
    }
}

/// What a container's console programs say about the pipeline object.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct Facts {
    /// It holds a compute program.
    pub(crate) compute: bool,
    /// The compute program runs as waves of 32 (the console's compile, not the host's).
    pub(crate) wave32: bool,
    /// A hardware local or hull stage (tessellation).
    pub(crate) hardware_hs: bool,
    /// A hardware export or geometry stage (geometry shaders, NGG, mesh).
    pub(crate) hardware_gs: bool,
    /// The compute program's `COMPUTE_PGM_RSRC2`.
    pub(crate) rsrc2: u32,
    /// The compute program's group size.
    pub(crate) threads: [u32; 3],
    /// The 7 dwords of an `FSPX` container's own pipeline packet.
    pub(crate) packet: Option<[u32; 7]>,
}

impl Facts {
    /// LDS bytes a group of the compute program has (`COMPUTE_PGM_RSRC2` `LDS_SIZE`, 512-byte granules).
    pub(crate) fn lds_bytes(&self) -> u32 {
        (self.rsrc2 >> 15 & 0x1FF) * 512
    }

    /// `COMPUTE_PGM_RSRC2` `SCRATCH_EN`.
    pub(crate) fn scratch(&self) -> bool {
        self.rsrc2 & 1 != 0
    }
}

/// The facts of a shader container; `None` when it holds no console program.
pub(crate) fn facts(container: &[u8]) -> Option<Facts> {
    use victory_shader::native::StageIo;
    use victory_shader::{Container, FourCC, HwStage};
    let c = Container::parse(container).ok()?;
    let part = c.part(FourCC::DXIL).or(c.part(FourCC::ACCC))?;
    let programs = victory_shader::native_programs(part.data).ok()?;
    if programs.is_empty() {
        return None;
    }
    let mut f = Facts::default();
    for p in &programs {
        match p.stage {
            HwStage::Ls | HwStage::Hs => f.hardware_hs = true,
            HwStage::Es | HwStage::Gs | HwStage::Ms => f.hardware_gs = true,
            HwStage::Cs => {
                f.compute = true;
                f.wave32 = !p.wave64;
                if let StageIo::Cs(cs) = &p.io {
                    f.rsrc2 = cs.rsrc2;
                    f.threads = cs.threads;
                }
            }
            HwStage::Vs | HwStage::Ps => {}
        }
    }
    if part.data.starts_with(b"FSPX") {
        f.packet = fspx_packet(part.data);
    }
    Some(f)
}

/// Entry kind 0 of an `FSPX` part (`victory_shader::native::fspx_program`): the
/// console's 28-byte pipeline packet, as the offline serializer wrote it.
fn fspx_packet(part: &[u8]) -> Option<[u32; 7]> {
    let u32_at = |at: usize| part.get(at..at + 4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]));
    let count = u32_at(8)? as usize;
    for i in 0..count.min(64) {
        let at = 0x10 + 16 * i;
        if u32_at(at)? != 0 {
            continue;
        }
        let (offset, size) = (u32_at(at + 4)? as usize, u32_at(at + 8)? as usize);
        if size < 28 {
            return None;
        }
        let mut out = [0u32; 7];
        for (k, d) in out.iter_mut().enumerate() {
            *d = u32_at(offset + 4 * k)?;
        }
        return Some(out);
    }
    None
}

/// The packet of a pipeline of `shaders` (stage name, facts if its container
/// holds console programs) at `level`; all zero at level 0, as before.
pub(crate) fn packet(level: u8, shaders: &[(&str, Option<Facts>)]) -> [u32; 8] {
    let mut p = [0u32; 8];
    if level == 0 {
        return p;
    }
    if shaders.iter().any(|(stage, _)| *stage == "compute") {
        if let Some(f) = shaders.iter().filter_map(|(_, f)| *f).find(|f| f.compute) {
            if let Some(real) = f.packet {
                p[..7].copy_from_slice(&real);
            } else {
                // Where the serialized packet keeps them (an observed layout:
                // the console API names only the wave-32 bit).
                p[3] = (f.threads[0] & 0xFFFF) | (f.threads[1] & 0xFFFF) << 16;
                p[4] = f.threads[2] & 0xFFFF;
                p[6] = f.rsrc2;
            }
            if f.wave32 {
                p[4] |= WAVE32;
            } else {
                p[4] &= !WAVE32;
            }
        }
        p[7] = NOP;
        return p;
    }
    if level >= 2 {
        let any = |want: fn(&Facts) -> bool, stages: &[&str]| {
            shaders.iter().any(|(s, f)| stages.contains(s) || f.as_ref().is_some_and(want))
        };
        if any(|f| f.hardware_hs, &["hull", "domain"]) {
            p[1] |= TESSELLATION;
        }
        if any(|f| f.hardware_gs, &["geometry", "mesh", "amplification"]) {
            p[1] |= GEOMETRY;
        }
    }
    // A graphics packet is 6 dwords; Data6 is compute-only.
    p[6] = NOP;
    p[7] = NOP;
    p
}

/// `IsWave32()` as the title's inline code reads it.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn is_wave32(packet: &[u32; 8]) -> bool {
    packet[4] & WAVE32 != 0
}

/// What `SetOptionX` set on one pipeline.
#[derive(Debug, Default)]
pub(crate) struct Options {
    /// `ENABLE_USE_OF_PRIVATE_SCRATCH`.
    pub(crate) private_scratch: AtomicBool,
    /// `SET_NUM_VGPRS` (0: not set).
    pub(crate) vgprs: AtomicU32,
    /// `SET_LDS_SIZE_IN_DWORDS_PER_THREADGROUP` plus one (0: not set).
    lds_dwords: AtomicU32,
    /// `SET_EXCP_EN` plus one (0: not set).
    excp: AtomicU32,
}

impl Options {
    /// The LDS size `SetOptionX` set, in dwords a group.
    pub(crate) fn lds_dwords(&self) -> Option<u32> {
        self.lds_dwords.load(Ordering::Relaxed).checked_sub(1)
    }

    /// The exception enables `SetOptionX` set.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn excp(&self) -> Option<u32> {
        self.excp.load(Ordering::Relaxed).checked_sub(1)
    }
}

/// `SetOptionX(type, extra flags, size, data)` on a pipeline (`compute`: its
/// stage). The console's four types; the three with a value take one dword.
/// Error codes for bad calls are ours (the console API names none).
pub(crate) fn set_option(options: &Options, compute: bool, kind: u32, size: u32, data: *const u8) -> HRESULT {
    static FIRST: [std::sync::Once; 4] = [const { std::sync::Once::new() }; 4];
    let value = || -> Option<u32> {
        if size < 4 || data.is_null() {
            return None;
        }
        // SAFETY: the title passes `size` >= 4 bytes.
        Some(unsafe { data.cast::<u32>().read_unaligned() })
    };
    let hr = match kind {
        0 if compute => {
            options.private_scratch.store(true, Ordering::Relaxed);
            S_OK
        }
        1..=3 => match value() {
            Some(v) => {
                let slot = match kind {
                    1 => &options.vgprs,
                    2 => &options.lds_dwords,
                    _ => &options.excp,
                };
                slot.store(if kind == 1 { v } else { v.saturating_add(1) }, Ordering::Relaxed);
                S_OK
            }
            None => E_INVALIDARG,
        },
        _ => E_INVALIDARG,
    };
    if let Some(once) = FIRST.get(kind as usize) {
        once.call_once(|| tracing::info!(kind, size, compute, hr, "SetOptionX on a pipeline state (recorded; the host pipeline is unchanged)"));
    }
    hr
}

/// What `GetInformationX(info, extra options)` answers, as the blob's bytes.
/// Type 0, the scratch a wave needs in units of 256 dwords: 0 ("disabled"),
/// because the host's translation keeps its own and never reads title
/// scratch memory. (The upscaler asks this right after making each of its
/// pipelines, then sizes one scratch buffer for the largest answer: 0 is
/// what it saw before, when no blob came back.) Type 1, the symbol table:
/// names and offsets in the console code, which the host has none of.
pub(crate) fn information(info: u32, facts: Option<&Facts>) -> Result<Vec<u8>, HRESULT> {
    match info {
        0 => {
            if facts.is_some_and(Facts::scratch) {
                static ONCE: std::sync::Once = std::sync::Once::new();
                ONCE.call_once(|| tracing::info!("GetInformationX scratch size asked of a program with scratch on: 0 (the host keeps its own)"));
            }
            Ok(0u32.to_le_bytes().to_vec())
        }
        1 => Err(E_NOTIMPL),
        _ => Err(E_INVALIDARG),
    }
}

/// `ID3DBlob` (`ID3D10Blob`).
const BLOB_IIDS: [Iid; 1] = [guid(0x8ba5fb08, 0x5195, 0x40e2, [0xac, 0x58, 0x0d, 0x98, 0x9c, 0x3a, 0x01, 0x02])];

#[repr(C)]
struct Blob {
    object: Object,
    bytes: Vec<u8>,
}

/// Hands the title a blob of `bytes` with one reference.
pub(crate) fn hand_out_blob(bytes: Vec<u8>, out: *mut This) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    let blob = Box::new(Blob {
        object: Object::new(&BLOB_FUNCTIONS),
        bytes,
    });
    object::hand_out(PIPELINE, blob, &BLOB_IIDS[0], &BLOB_IIDS, out)
}

extern "system" fn blob_query(this: This, iid: *const Iid, out: *mut This) -> HRESULT {
    let found = object::is(iid, &BLOB_IIDS).then_some(this);
    object::answer(PIPELINE, iid, found, out)
}
extern "system" fn blob_release(this: This) -> u32 {
    object::release_boxed::<Blob>(this)
}
extern "system" fn blob_pointer(this: This) -> *const u8 {
    // SAFETY: one of our blobs.
    unsafe { &*this.cast::<Blob>() }.bytes.as_ptr()
}
extern "system" fn blob_size(this: This) -> usize {
    // SAFETY: one of our blobs.
    unsafe { &*this.cast::<Blob>() }.bytes.len()
}

/// IUnknown 3, `GetBufferPointer` 0x18, `GetBufferSize` 0x20.
static BLOB_FUNCTIONS: Table<8> = {
    let mut f = object::missing_table::<PIPELINE, 8>();
    f[0] = blob_query as *const ();
    f[2] = blob_release as *const ();
    f[3] = blob_pointer as *const ();
    f[4] = blob_size as *const ();
    Table(f)
};

/// `D3D12XBOX_COMPUTE_SHADER_LAUNCH_PARAMETERS`: flags 7 bits, LDS size 9
/// bits (units of 128 dwords), group size Z 16 bits; then X and Y.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct Launch {
    pub(crate) flags: u32,
    /// Units of 128 dwords (512 bytes).
    pub(crate) lds: u32,
    pub(crate) threads: [u32; 3],
}

/// Launch flags: override bulky mode, bulky on, LDS size, group size, WGP mode, WGP on.
pub(crate) const LAUNCH_BULKY: u32 = 0x1;
pub(crate) const LAUNCH_LDS: u32 = 0x4;
pub(crate) const LAUNCH_THREADS: u32 = 0x8;
pub(crate) const LAUNCH_WGP: u32 = 0x20;

impl Launch {
    pub(crate) fn from_dwords(d0: u32, d1: u32) -> Self {
        Launch {
            flags: d0 & 0x7F,
            lds: d0 >> 7 & 0x1FF,
            threads: [d1 & 0xFFFF, d1 >> 16, d0 >> 16],
        }
    }

    /// The LDS bytes a group gets, if overridden.
    pub(crate) fn lds_bytes(&self) -> Option<u32> {
        (self.flags & LAUNCH_LDS != 0).then_some(self.lds * 512)
    }
}

/// What the host does not follow of an override for a program of `facts`
/// (LDS bytes `option_lds` set by `SetOptionX`): each a short reason.
/// - LDS: the host's groupshared is the size the program was compiled
///   with; a smaller override is a subset of it (nothing to do), a larger
///   one is not given.
/// - Group size: the host group is the compiled `numthreads`; a different
///   one is not run (the console API warns the system values follow the compiled
///   size anyway).
/// - Bulky and WGP modes: scheduling only, no host form.
pub(crate) fn unfollowed(launch: Option<&Launch>, option_lds: Option<u32>, facts: &Facts) -> Vec<&'static str> {
    let mut out = Vec::new();
    let compiled = facts.lds_bytes();
    let larger = |bytes: u32| bytes > compiled;
    if let Some(l) = launch {
        if l.lds_bytes().is_some_and(larger) {
            out.push("launch LDS size above the compiled one");
        }
        if l.flags & LAUNCH_THREADS != 0 && l.threads != facts.threads {
            out.push("launch group size other than the compiled one");
        }
        if l.flags & (LAUNCH_BULKY | LAUNCH_WGP) != 0 {
            out.push("bulky or WGP mode (scheduling only)");
        }
    }
    if option_lds.is_some_and(larger) {
        out.push("SetOptionX LDS size above the compiled one");
    }
    out
}

/// Whether a `DispatchX`'s W32 flag agrees with the program's wave size
/// (the console API: set it exactly for programs compiled as wave 32).
pub(crate) fn w32_agrees(flags: u32, wave32: bool) -> bool {
    (flags & DISPATCH_W32 != 0) == wave32
}

/// Dispatches whose launch override the host did not follow, and
/// `DispatchX` calls whose W32 flag disagreed with their program.
pub(crate) static UNFOLLOWED: AtomicU32 = AtomicU32::new(0);
pub(crate) static W32_DISAGREED: AtomicU32 = AtomicU32::new(0);

/// A container with one `FSPX` compute program of 64 x 1 x 1 threads (tests).
#[cfg(test)]
pub(crate) fn test_fspx(wave32: bool, rsrc2: u32) -> Vec<u8> {
    let mut packet = [0u8; 0x1c];
    packet[0..4].copy_from_slice(&0xC005_1234u32.to_le_bytes());
    packet[0x0c..0x0e].copy_from_slice(&64u16.to_le_bytes());
    packet[0x0e..0x10].copy_from_slice(&1u16.to_le_bytes());
    packet[0x10..0x12].copy_from_slice(&1u16.to_le_bytes());
    packet[0x12..0x14].copy_from_slice(&(if wave32 { 1u16 << 4 } else { 0 }).to_le_bytes());
    packet[0x18..0x1c].copy_from_slice(&rsrc2.to_le_bytes());
    let code = [0u8; 12];
    let mut meta = vec![0u8; 0x18 + 32];
    meta[8..12].copy_from_slice(&3u32.to_le_bytes());
    meta[0x18..0x1c].copy_from_slice(&0x43u32.to_le_bytes());
    victory_shader::native::fspx_compute_container(&packet, &[7; 0x14], &code, &meta)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::object::slot;

    fn fspx(wave32: bool, rsrc2: u32) -> Vec<u8> {
        test_fspx(wave32, rsrc2)
    }

    #[test]
    fn the_level_is_off_unless_one_or_two() {
        assert_eq!(parse_level(None), 0);
        assert_eq!(parse_level(Some("0")), 0);
        assert_eq!(parse_level(Some("yes")), 0);
        assert_eq!(parse_level(Some(" 1 ")), 1);
        assert_eq!(parse_level(Some("2")), 2);
    }

    #[test]
    fn an_fspx_container_gives_its_own_packet_and_wave_size() {
        let lds = 4 << 15; // 4 granules = 2 KiB
        for wave32 in [false, true] {
            let f = facts(&fspx(wave32, lds | 1)).expect("a console program");
            assert!(f.compute && f.wave32 == wave32 && !f.hardware_gs && !f.hardware_hs);
            assert_eq!((f.threads, f.lds_bytes(), f.scratch()), ([64, 1, 1], 2048, true));
            let real = f.packet.expect("the FSPX packet");
            assert_eq!(real[0], 0xC005_1234);
            // The console's IsWave32 bit is where the serialized packet keeps its flag.
            assert_eq!(real[4] & WAVE32 != 0, wave32);
            let p = packet(1, &[("compute", Some(f))]);
            assert_eq!(&p[..7], &real);
            assert_eq!((is_wave32(&p), p[7]), (wave32, NOP));
            assert_eq!(packet(0, &[("compute", Some(f))]), [0; 8]);
        }
        assert_eq!(facts(b"not a container"), None);
    }

    #[test]
    fn packets_without_a_serialized_one_are_filled_from_the_program() {
        let f = Facts { compute: true, wave32: true, rsrc2: 0x1234, threads: [8, 4, 2], ..Facts::default() };
        let p = packet(1, &[("compute", Some(f))]);
        assert_eq!(p, [0, 0, 0, 8 | 4 << 16, 2 | WAVE32, 0, 0x1234, NOP]);
        let wave64 = packet(1, &[("compute", Some(Facts { wave32: false, ..f }))]);
        assert!(!is_wave32(&wave64));
        // A container that does not parse: no wave-32 bit, padding only.
        assert_eq!(packet(1, &[("compute", None)]), [0, 0, 0, 0, 0, 0, 0, NOP]);
    }

    #[test]
    fn graphics_flags_only_at_level_two() {
        let ngg = Facts { hardware_gs: true, ..Facts::default() };
        let plain = [("vertex", Some(ngg)), ("pixel", None)];
        assert_eq!(packet(1, &plain), [0, 0, 0, 0, 0, 0, NOP, NOP]);
        assert_eq!(packet(2, &plain)[1], GEOMETRY);
        let tess = [("vertex", None), ("hull", None), ("domain", None), ("pixel", None)];
        assert_eq!(packet(2, &tess)[1], TESSELLATION);
        assert_eq!(packet(2, &[("vertex", None), ("pixel", None)])[1], 0);
        assert!(!is_wave32(&packet(2, &plain)));
    }

    #[test]
    fn set_option_records_the_four_types() {
        let o = Options::default();
        let v = 4096u32.to_le_bytes();
        assert_eq!(set_option(&o, true, 2, 4, v.as_ptr()), S_OK);
        assert_eq!(o.lds_dwords(), Some(4096));
        assert_eq!(set_option(&o, true, 1, 4, 96u32.to_le_bytes().as_ptr()), S_OK);
        assert_eq!(o.vgprs.load(Ordering::Relaxed), 96);
        assert_eq!(set_option(&o, true, 3, 4, 0u32.to_le_bytes().as_ptr()), S_OK);
        assert_eq!(o.excp(), Some(0));
        assert_eq!(set_option(&o, false, 0, 0, std::ptr::null()), E_INVALIDARG, "private scratch is compute only");
        assert!(!o.private_scratch.load(Ordering::Relaxed));
        assert_eq!(set_option(&o, true, 0, 0, std::ptr::null()), S_OK);
        assert!(o.private_scratch.load(Ordering::Relaxed));
        assert_eq!(set_option(&o, true, 2, 2, v.as_ptr()), E_INVALIDARG, "a value takes 4 bytes");
        assert_eq!(set_option(&o, true, 2, 4, std::ptr::null()), E_INVALIDARG);
        assert_eq!(set_option(&o, true, 9, 4, v.as_ptr()), E_INVALIDARG);
        assert_eq!(o.lds_dwords(), Some(4096), "a refused call changes nothing");
    }

    #[test]
    fn get_information_answers_a_scratch_size_blob() {
        let bytes = information(0, None).unwrap();
        let mut blob = std::ptr::null();
        assert_eq!(hand_out_blob(bytes, &mut blob), S_OK);
        assert!(!blob.is_null());
        // What the upscaler does with it: GetBufferPointer, read a dword, Release.
        let pointer = slot::<extern "system" fn(This) -> *const u8>(blob, 0x18)(blob);
        // SAFETY: the blob holds 4 bytes.
        assert_eq!(unsafe { pointer.cast::<u32>().read_unaligned() }, 0);
        assert_eq!(slot::<extern "system" fn(This) -> usize>(blob, 0x20)(blob), 4);
        let mut same = std::ptr::null();
        assert_eq!(slot::<extern "system" fn(This, *const Iid, *mut This) -> HRESULT>(blob, 0)(blob, &BLOB_IIDS[0], &mut same), S_OK);
        assert_eq!(same, blob);
        let release = slot::<extern "system" fn(This) -> u32>(blob, 0x10);
        assert_eq!(release(blob), 1);
        assert_eq!(release(blob), 0);
        assert_eq!(information(1, None), Err(E_NOTIMPL));
        assert_eq!(information(7, None), Err(E_INVALIDARG));
        assert_eq!(hand_out_blob(vec![0; 4], std::ptr::null_mut()), E_POINTER);
    }

    #[test]
    fn launch_parameters_unpack_and_are_checked_against_the_program() {
        // Flags LDS | threads, LDS 16 units (8 KiB), group 256 x 1 x 1.
        let l = Launch::from_dwords(LAUNCH_LDS | LAUNCH_THREADS | 16 << 7 | 1 << 16, 256 | 1 << 16);
        assert_eq!(l, Launch { flags: LAUNCH_LDS | LAUNCH_THREADS, lds: 16, threads: [256, 1, 1] });
        assert_eq!(l.lds_bytes(), Some(8192));
        let f = Facts { compute: true, rsrc2: 16 << 15, threads: [256, 1, 1], ..Facts::default() };
        assert!(unfollowed(Some(&l), None, &f).is_empty(), "the compiled sizes: nothing to do");
        let small = Facts { rsrc2: 4 << 15, threads: [64, 1, 1], ..f };
        assert_eq!(
            unfollowed(Some(&l), None, &small),
            ["launch LDS size above the compiled one", "launch group size other than the compiled one"]
        );
        // Without the LDS flag the size field is not an override.
        let threads_only = Launch { flags: LAUNCH_THREADS, ..l };
        assert_eq!(threads_only.lds_bytes(), None);
        assert_eq!(unfollowed(Some(&Launch { flags: LAUNCH_WGP | 0x40, ..l }), None, &f), ["bulky or WGP mode (scheduling only)"]);
        assert_eq!(unfollowed(None, Some(64 << 10), &f), ["SetOptionX LDS size above the compiled one"]);
        assert!(unfollowed(None, Some(8192), &f).is_empty());
    }

    #[test]
    fn the_w32_flag_must_match_the_wave_size() {
        assert!(w32_agrees(DISPATCH_W32 | 0x20, true));
        assert!(w32_agrees(0x20, false));
        assert!(!w32_agrees(DISPATCH_W32, false));
        assert!(!w32_agrees(0, true));
    }
}
