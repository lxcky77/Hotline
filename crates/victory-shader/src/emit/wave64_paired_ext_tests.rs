//! Tests for the opt-in paired Wave64 extensions:
//! - `VICTORY_WAVE_PAIRS_LDS_RTN=1` (returning LDS atomics, strided `ds_*2st64_b32`, T4 mask-as-data, T2 lane spill)
//! - `VICTORY_WAVE_PAIRS_MULTI=1` (multi-wave converged-barrier paired Wave64, 0-LDS 1-D `wave_base` for 32 KiB LDS, safe trampoline loop limits)
//! - `VICTORY_WAVE_PAIRS_MULTI_CAS=1` (multi-wave paired Wave64 with `ds_cmpst_rtn_b32` CAS loops)

use std::collections::BTreeSet;

use super::host::{Dispatch, Host, Root, View};
use super::{HostShader, lower, validator};
use crate::native::{
    ComputeIo, HwStage, NativeProgram, ResourceType, RootParam, RootType, StageIo, UsedResource,
};
use crate::{io, ir, resource, structure};

const VCC: u32 = 106;
const EXEC: u32 = 126;
const LIT: u32 = 255;

const fn v(n: u32) -> u32 {
    256 + n
}

const fn k(n: u32) -> u32 {
    128 + n
}

const K_NEG1: u32 = 193; // inline constant -1

const fn sop1(op: u32, sdst: u32, src0: u32) -> u32 {
    0xBE80_0000 | (sdst << 16) | (op << 8) | src0
}

const fn sop2(op: u32, sdst: u32, src0: u32, src1: u32) -> u32 {
    0x8000_0000 | (op << 23) | (sdst << 16) | (src1 << 8) | src0
}

const fn sopc(op: u32, src0: u32, src1: u32) -> u32 {
    0xBF00_0000 | (op << 16) | (src1 << 8) | src0
}

const fn sopp(op: u32, imm: i16) -> u32 {
    0xBF80_0000 | (op << 16) | (imm as u16 as u32)
}

const fn vop1(op: u32, vdst: u32, src0: u32) -> u32 {
    0x7E00_0000 | (vdst << 17) | (op << 9) | src0
}

const fn vop2(op: u32, vdst: u32, src0: u32, vsrc1: u32) -> u32 {
    (op << 25) | (vdst << 17) | (vsrc1 << 9) | src0
}

const fn vopc(op: u32, src0: u32, vsrc1: u32) -> u32 {
    0x7C00_0000 | (op << 17) | (vsrc1 << 9) | src0
}

const fn vop3(op: u32, dst: u32, src0: u32, src1: u32) -> [u32; 2] {
    [0xD400_0000 | (op << 16) | dst, src0 | (src1 << 9)]
}

const fn vop3_3(op: u32, dst: u32, src0: u32, src1: u32, src2: u32) -> [u32; 2] {
    [
        0xD400_0000 | (op << 16) | dst,
        src0 | (src1 << 9) | (src2 << 18),
    ]
}

/// DS instruction: `off0` and `off1` are the two 8-bit offset fields (combined as a 16-bit byte
/// offset for single-address ops, or scaled pair offsets for `ds_*2*` ops).
const fn ds(op: u32, vdst: u32, vaddr: u32, vdata0: u32, vdata1: u32, off0: u32, off1: u32) -> [u32; 2] {
    [
        0xD800_0000 | (op << 18) | ((off1 & 0xFF) << 8) | (off0 & 0xFF),
        (vdst << 24) | (vdata1 << 16) | (vdata0 << 8) | vaddr,
    ]
}

const fn ds_off(op: u32, vdst: u32, vaddr: u32, vdata0: u32, vdata1: u32, offset: u32) -> [u32; 2] {
    ds(op, vdst, vaddr, vdata0, vdata1, offset & 0xFF, (offset >> 8) & 0xFF)
}

/// `buffer_store_dword v<data>, v<addr>, s[8:11], 0 offen offset:<offset>`
const fn buf_store(data: u32, addr: u32, offset: u32) -> [u32; 2] {
    [0xE070_1000 | offset, 0x8002_0000 | (data << 8) | addr]
}

/// Minimal dword assembler with forward/backward label patching for SOPP branches.
struct Asm {
    words: Vec<u32>,
    labels: Vec<Option<usize>>,
    fixups: Vec<(usize, u32, usize)>,
}

impl Asm {
    fn new() -> Self {
        Self {
            words: Vec::new(),
            labels: Vec::new(),
            fixups: Vec::new(),
        }
    }

    fn label(&mut self) -> usize {
        let id = self.labels.len();
        self.labels.push(None);
        id
    }

    fn bind(&mut self, id: usize) {
        assert!(self.labels[id].is_none(), "label bound twice");
        self.labels[id] = Some(self.words.len());
    }

    fn push(&mut self, w: u32) {
        self.words.push(w);
    }

    fn push2(&mut self, w: [u32; 2]) {
        self.words.extend_from_slice(&w);
    }

    fn branch(&mut self, sopp_op: u32, target: usize) {
        let at = self.words.len();
        self.words.push(sopp(sopp_op, 0));
        self.fixups.push((at, sopp_op, target));
    }

    fn finish(mut self) -> Vec<u32> {
        for (at, op, target) in self.fixups {
            let dst = self.labels[target].expect("unbound label");
            let rel = (dst as isize) - (at as isize + 1);
            let imm = i16::try_from(rel).expect("branch offset fits i16");
            self.words[at] = sopp(op, imm);
        }
        self.words
    }
}

/// Builds a wave64 compute program with 4 root constants in `s0..s3`, raw UAV descriptor in
/// `s[8:11]` (loaded from descriptor table `s4`), `threads` threads in X, and `lds_bytes` of LDS
/// (rounded up to 512-byte console granules).
fn build_native(body: &[u32], threads: u32, lds_bytes: u32) -> NativeProgram {
    let mut words = vec![
        0xBE85_0380, // s_mov_b32 s5, 0
        (0x3D << 26) | (0x02 << 18) | (8 << 6) | 2,
        125 << 25, // s_load_dwordx4 s[8:11], s[4:5], 0
    ];
    words.extend_from_slice(body);
    words.push(0xBF81_0000); // s_endpgm
    let units = lds_bytes.div_ceil(512);
    assert!(units <= 64, "console 32 KiB LDS test limit");
    NativeProgram {
        stage: HwStage::Cs,
        wave64: true,
        vgprs: 32,
        layout: vec![
            RootParam {
                root: RootType::Constants,
                table_offset_dwords: 0,
                sgprs: 4,
                base_register: 0,
                user_data: 0,
                slot: 0,
            },
            RootParam {
                root: RootType::Table,
                table_offset_dwords: 0,
                sgprs: 1,
                base_register: 0,
                user_data: 4,
                slot: 1,
            },
        ],
        used: vec![UsedResource {
            kind: ResourceType::Uav,
            root: RootType::Table,
            table_offset_dwords: 0,
            lower_bound: 0,
            stride: 0,
            dwords: 4,
            user_data: 4,
            slot: 1,
        }],
        io: StageIo::Cs(ComputeIo {
            threads: [threads, 1, 1],
            rsrc2: (5 << 1) | (units << 15),
        }),
        code: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
    }
}

/// Emits 4 dwords per thread at `uav[v0 * 4 .. +4]` from `regs`.
fn emit_stores(a: &mut Asm, regs: [u32; 4]) {
    a.push(vop2(0x1A, 31, k(4), 0)); // v_lshlrev_b32 v31, 4, v0
    for (n, r) in regs.into_iter().enumerate() {
        a.push2(buf_store(r, 31, 4 * n as u32));
    }
}

/// Emits a short divergent per-lane loop (`(v0 & 3) + 1` iterations per lane) so blocks after it
/// are not `all_lanes` under two-wave exchange, matching real compute shaders that loop before
/// wave64 mask/LDS work. Uses `s[24:29]` and `v28..v29`.
fn emit_divergent_warmup(a: &mut Asm) {
    let lp = a.label();
    a.push(vop2(0x1B, 28, k(3), 0)); // v28 = v0 & 3 (remaining trips)
    a.push(sop1(0x04, 24, EXEC)); // saved exec
    a.push(sop1(0x04, 26, EXEC)); // remaining active lanes
    a.push(sop1(0x04, 28, EXEC)); // current active lanes
    a.bind(lp);
    a.push(sop2(0x0F, EXEC, 28, 26)); // exec = s[28:29] & s[26:27]
    a.push(vopc(0xD2, k(0), 28)); // v_cmpx_eq_u32 exec, 0, v28 -> lanes finishing this trip
    a.push(sop2(0x15, 26, 26, EXEC)); // remove finishing lanes; SCC = any left
    a.push(sop2(0x0F, EXEC, 28, 26)); // restore continuing lanes
    a.push(vop2(0x25, 28, K_NEG1, 28)); // v28 -= 1
    a.push(sop1(0x04, 28, EXEC));
    a.branch(0x05, lp); // s_cbranch_scc1 lp
    a.push(sop1(0x04, EXEC, 24)); // restore full exec
}

fn translate_wave32(
    native: &NativeProgram,
    lds_rtn: bool,
    multi: bool,
    multi_cas: bool,
) -> Result<HostShader, crate::ShaderError> {
    let p = crate::spill::build(native).expect("build IR");
    let st = structure::structure(&p).expect("structure");
    let res = resource::track(&p, &native.layout, native.stage, Some(&st)).expect("resources");
    let io = io::raise(&p, native).expect("io");
    let bytes = crate::dxbc::build(&[]);
    let c = crate::dxbc::Container::parse(&bytes).unwrap();
    let old = lower::TEST_HOST_WAVE.replace(Some(32));
    let out = crate::emit::with_wave_pairs_ext(Some(lds_rtn), Some(multi), Some(multi_cas), || {
        crate::emit::emit(&c, native, &p, &st, &io, &res)
    });
    lower::TEST_HOST_WAVE.set(old);
    out
}

fn psv_threads(shader: &HostShader) -> [u32; 3] {
    let c = crate::dxbc::Container::parse(&shader.dxil).unwrap();
    let psv = c.part(crate::dxbc::FourCC::PSV0).unwrap();
    [40, 44, 48].map(|at| u32::from_le_bytes(psv.data[at..at + 4].try_into().unwrap()))
}

fn open_wave32_card() -> Host {
    use windows::Win32::Graphics::Direct3D12::*;
    let host = Host::new(false).expect("physical D3D12 card required");
    let mut caps = D3D12_FEATURE_DATA_D3D12_OPTIONS1::default();
    // SAFETY: query writes options structure of supplied size.
    unsafe {
        host.device
            .CheckFeatureSupport(
                D3D12_FEATURE_D3D12_OPTIONS1,
                (&raw mut caps).cast(),
                size_of_val(&caps) as u32,
            )
            .unwrap();
    }
    assert_eq!(caps.WaveLaneCountMax, 32, "this test requires a 32-lane card");
    host
}

fn dispatch_shader(
    host: &Host,
    shader: &HostShader,
    constants: [u32; 4],
    uav_words: u32,
) -> Vec<u32> {
    let mut dxil = shader.dxil.clone();
    validator::Validator::load(validator::Validator::default_path().as_deref())
        .expect("dxil.dll required")
        .validate(&mut dxil)
        .expect("DXIL validation");
    let mut validated = shader.clone();
    validated.dxil = dxil;
    let (root, pso) = host.compute_pipeline(&validated).expect("compute pipeline");
    let mut ud = vec![0u32; validated.user_data_dwords().max(1) as usize];
    for u in &validated.user_data {
        if let (RootType::Constants, 0, d @ 0..=3) = (u.root, u.slot, u.dword) {
            ud[u.index as usize] = constants[d as usize];
        }
    }
    let out = host
        .dispatch(
            &root,
            &pso,
            &Dispatch {
                roots: vec![(0, Root::Constants(ud))],
                views: &[View::RawUav(uav_words)],
                samplers: &[],
                groups: [1, 1, 1],
            },
        )
        .expect("dispatch");
    host.check_hardware_validation();
    out[0].clone()
}

// ---------------------------------------------------------------------------
// Fast CPU unit tests (run always, no GPU needed)
// ---------------------------------------------------------------------------

/// `translation_fingerprint()` must change whenever any of the 3 opt-in switches toggles,
/// while preserving `key.last() == u8::from(wave_pairs_on())`.
#[test]
fn translation_fingerprint_tracks_paired_ext_switches() {
    const CHILD: &str = "VICTORY_TEST_FP_CHILD";
    if std::env::var_os(CHILD).is_some() {
        let key = crate::emit::translation_fingerprint();
        let hex: String = key.iter().map(|b| format!("{b:02x}")).collect();
        println!("FP={hex}");
        return;
    }
    let run = |set_var: Option<&str>| -> String {
        let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
        cmd.args([
            "--exact",
            "emit::wave64_paired_ext_tests::translation_fingerprint_tracks_paired_ext_switches",
            "--nocapture",
        ])
        .env(CHILD, "1")
        .env_remove("VICTORY_WAVE_PAIRS")
        .env_remove("VICTORY_WAVE_PAIRS_LDS_RTN")
        .env_remove("VICTORY_WAVE_PAIRS_MULTI")
        .env_remove("VICTORY_WAVE_PAIRS_MULTI_CAS")
        .env_remove("VICTORY_WAVE_PAIRS_FP32_FALLBACK")
        .env_remove("VICTORY_WAVE_PAIRS_UNIFORM_BARRIERS");
        if let Some(v) = set_var {
            cmd.env(v, "1");
        }
        let out = cmd.output().unwrap();
        assert!(out.status.success(), "{out:?}");
        let stdout = String::from_utf8_lossy(&out.stdout);
        stdout
            .lines()
            .find_map(|l| l.strip_prefix("FP="))
            .expect("child printed FP")
            .to_string()
    };
    let base = run(None);
    let f1 = run(Some("VICTORY_WAVE_PAIRS_LDS_RTN"));
    let f2 = run(Some("VICTORY_WAVE_PAIRS_MULTI"));
    let f3 = run(Some("VICTORY_WAVE_PAIRS_MULTI_CAS"));
    let f4 = run(Some("VICTORY_WAVE_PAIRS_FP32_FALLBACK"));
    let f5 = run(Some("VICTORY_WAVE_PAIRS_UNIFORM_BARRIERS"));
    let all = [base.as_str(), f1.as_str(), f2.as_str(), f3.as_str(), f4.as_str(), f5.as_str()];
    for i in 0..all.len() {
        assert!(all[i].ends_with("00"), "last byte tracks VICTORY_WAVE_PAIRS (idx {i})");
        for j in (i + 1)..all.len() {
            assert_ne!(all[i], all[j], "switch fingerprints {i} and {j} must be distinct");
        }
    }
}

#[test]
fn default_off_switches_keep_old_paired_refusals() {
    assert!(!lower::supports_paired_lds("ds_add_rtn_u32"));
    assert!(!lower::supports_paired_lds("ds_write2st64_b32"));
    assert!(!lower::supports_paired_lds("ds_read2st64_b32"));
    assert!(!lower::supports_paired_lds("ds_cmpst_rtn_b32"));
    assert!(lower::supports_paired_lds_ext("ds_add_rtn_u32"));
    assert!(lower::supports_paired_lds_ext("ds_write2st64_b32"));
    assert!(lower::supports_paired_lds_ext("ds_read2st64_b32"));
    assert!(lower::supports_paired_lds_ext("ds_cmpst_rtn_b32"));

    // With all 3 switches off, a 64-thread shader using ds_add_rtn_u32 + a mask holding lanes
    // outside EXEC after a divergent loop is refused / stays non-paired; with LDS_RTN=1 it takes
    // paired Wave64 (32 host threads).
    let prog = t4_particle_program();
    let off = translate_wave32(&prog, false, false, false);
    if let Ok(ref s) = off {
        assert_eq!(psv_threads(s), [64, 1, 1], "off must not pair");
    }
    let on = translate_wave32(&prog, true, false, false).expect("LDS_RTN builds");
    assert_eq!(psv_threads(&on), [32, 1, 1], "LDS_RTN=1 pairs 64 -> 32");
    if let Ok(ref s) = off {
        assert_ne!(s.dxil, on.dxil);
    }
}

fn make_cfg_program(exits: Vec<ir::Exit>, barrier_blocks: &[usize]) -> (ir::Program, structure::Structured) {
    let mut blocks = Vec::new();
    let n = exits.len();
    let mut preds = vec![Vec::new(); n];
    for (b, ex) in exits.iter().enumerate() {
        match *ex {
            ir::Exit::Jump(t) => preds[t].push(b),
            ir::Exit::Branch { taken, not_taken } => {
                preds[taken].push(b);
                if not_taken != taken {
                    preds[not_taken].push(b);
                }
            }
            ir::Exit::End | ir::Exit::Indirect => {}
        }
    }
    let barrier_bytes: Vec<u8> = [sopp(0x0A, 0), 0xBF81_0000]
        .iter()
        .flat_map(|w| w.to_le_bytes())
        .collect();
    let barrier_inst = crate::gfx10::decode(&barrier_bytes).unwrap().remove(0);
    let barrier_fields = barrier_inst.fields(true);
    for b in 0..n {
        let mut insts = Vec::new();
        if barrier_blocks.contains(&b) {
            insts.push(ir::Inst {
                machine: barrier_inst.clone(),
                fields: barrier_fields.clone(),
                reads: Vec::new(),
                writes: Vec::new(),
            });
        }
        blocks.push(ir::Block {
            offset: b * 4,
            preds: preds[b].clone(),
            phis: Vec::new(),
            insts,
            exit: exits[b],
        });
    }
    let p = ir::Program {
        wave64: true,
        vgprs: 16,
        blocks,
        inputs: Vec::new(),
    };
    let mut st = structure::structure(&p).unwrap();
    let dummy = structure::Bool::TRUE;
    st.exits = exits
        .into_iter()
        .map(|e| match e {
            ir::Exit::Jump(t) => structure::LaneExit::Jump(t),
            ir::Exit::Branch { taken, not_taken } => structure::LaneExit::Branch {
                when: dummy,
                taken,
                not_taken,
            },
            ir::Exit::End => structure::LaneExit::End,
            ir::Exit::Indirect => structure::LaneExit::Indirect,
        })
        .collect();
    (p, st)
}

#[test]
fn converged_multi_wave_paired_accepts_acyclic_postdom_barriers_and_trampolines() {
    // B0 -> Branch(B1, B4); B1 -> Jump(B3); B2 -> Jump(B3) [safe trampoline];
    // B3 -> Branch(B2, B4); B4 [s_barrier] -> End
    let (p, st) = make_cfg_program(
        vec![
            ir::Exit::Branch { taken: 1, not_taken: 4 },
            ir::Exit::Jump(3),
            ir::Exit::Jump(3),
            ir::Exit::Branch { taken: 2, not_taken: 4 },
            ir::Exit::End,
        ],
        &[4],
    );
    let tramps = lower::converged_multi_wave_paired(&p, &st).expect("valid converged CFG");
    assert_eq!(tramps.get(&2), Some(&(3, 3)));
}

#[test]
fn converged_multi_wave_paired_rejects_barrier_in_loop() {
    // B0 -> Jump(B1); B1 [s_barrier] -> Branch(B1, B2); B2 -> End
    let (p, st) = make_cfg_program(
        vec![
            ir::Exit::Jump(1),
            ir::Exit::Branch { taken: 1, not_taken: 2 },
            ir::Exit::End,
        ],
        &[1],
    );
    let err = lower::converged_multi_wave_paired(&p, &st).unwrap_err();
    assert!(err.contains("loop"), "unexpected error: {err}");
}

#[test]
fn converged_multi_wave_paired_rejects_skippable_barrier() {
    // B0 -> Branch(B1, B2); B1 [s_barrier] -> End; B2 -> End
    let (p, st) = make_cfg_program(
        vec![
            ir::Exit::Branch { taken: 1, not_taken: 2 },
            ir::Exit::End,
            ir::Exit::End,
        ],
        &[1],
    );
    let err = lower::converged_multi_wave_paired(&p, &st).unwrap_err();
    assert!(err.contains("post-dominate"), "unexpected error: {err}");
}

#[test]
fn converged_multi_wave_paired_rejects_unsafe_jump_back_edge_before_barrier() {
    // B0 -> Jump(B1); B1 -> Branch(B2, B3); B2 -> Jump(B4); B3 -> Branch(B4, B5);
    // B4 (preds=[B2, B3], NOT single-pred trampoline!) -> Jump(B1); B5 [s_barrier] -> End
    let (p, st) = make_cfg_program(
        vec![
            ir::Exit::Jump(1),
            ir::Exit::Branch { taken: 2, not_taken: 3 },
            ir::Exit::Jump(4),
            ir::Exit::Branch { taken: 4, not_taken: 5 },
            ir::Exit::Jump(1),
            ir::Exit::End,
        ],
        &[5],
    );
    let err = lower::converged_multi_wave_paired(&p, &st).unwrap_err();
    assert!(err.contains("abort"), "unexpected error: {err}");
}

// ---------------------------------------------------------------------------
// Hardware lane test programs + RTX 4090 D3D12 verification
// ---------------------------------------------------------------------------

/// 64 threads (1 console wave), 4096 B LDS, 0 barriers:
/// - Lane 0 sets LDS[0]=s1 (cell capacity), LDS[4]=0 (claim slot counter), LDS[8]=0 (T4 count).
/// - Branch `v0 >= s0` (for s0=32/48/63 only upper half enters):
///   - `s_cmp_lg_u32 s2, 0; s_cselect_b64 s[14:15], exec, 0; s_and_b64 vcc, exec, s[14:15]; s_cbranch_vccz`
///   - If entered: `ds_add_u32` +1 to LDS[8], then `ds_add_rtn_u32 -1` on LDS[0]; lanes with `old > 0`
///     claim a slot via `ds_add_rtn_u32 +1` on LDS[4] and write `(v0, old)` using
///     `ds_write2st64_b32 offset1:1` (at byte `64 + 4*slot` and `64 + 4*slot + 256`).
/// - After restoring EXEC, every lane reads LDS[8], LDS[4], and reads back `(slot_lane, slot_old)`
///   for slot = `v0` via `ds_read2st64_b32 offset1:1`, plus tests `v_cndmask_b32` on saved `s[14:15]`.
fn t4_particle_program() -> NativeProgram {
    let mut a = Asm::new();
    let skip_init = a.label();
    let skip_inner = a.label();
    let skip_t4 = a.label();
    let skip_claim = a.label();

    // Divergent loop so subsequent blocks are not all_lanes under two-wave exchange.
    emit_divergent_warmup(&mut a);

    // Initialize saved mask s[14:15] = 0 and inactive count s22 = 64 so defined on all paths.
    a.push(sop1(0x04, 14, k(0))); // s_mov_b64 s[14:15], 0
    a.push(sop1(0x03, 22, k(64))); // s_mov_b32 s22, 64

    // Lane 0 initializes LDS[0] = s1, LDS[4] = 0, LDS[8] = 0.
    a.push(vopc(0xC2, k(0), 0)); // v_cmp_eq_u32 vcc, 0, v0
    a.push(sop1(0x24, 12, VCC)); // s_and_saveexec_b64 s[12:13], vcc
    a.branch(0x08, skip_init); // s_cbranch_execz skip_init
    a.push(vop1(0x01, 1, k(0))); // v_mov_b32 v1, 0
    a.push(vop1(0x01, 2, 1)); // v_mov_b32 v2, s1
    a.push(vop1(0x01, 3, k(0))); // v_mov_b32 v3, 0
    a.push2(ds_off(0x0D, 0, 1, 2, 0, 0)); // ds_write_b32 LDS[0] = s1
    a.push2(ds_off(0x0D, 0, 1, 3, 0, 4)); // ds_write_b32 LDS[4] = 0
    a.push2(ds_off(0x0D, 0, 1, 3, 0, 8)); // ds_write_b32 LDS[8] = 0
    a.bind(skip_init);
    a.push(sop1(0x04, EXEC, 12)); // s_mov_b64 exec, s[12:13]

    // Branch: v0 >= s0 (s0 <= v0).
    a.push(vopc(0xC3, 0, 0)); // v_cmp_le_u32 vcc, s0, v0
    a.push(sop1(0x24, 12, VCC)); // s_and_saveexec_b64 s[12:13], vcc
    a.branch(0x08, skip_inner); // s_cbranch_execz skip_inner

    // T4: mask holding lanes OUTSIDE current EXEC (`s[12:13] ^ exec`) read as data (`MASK_ELSEWHERE`),
    // plus `s_cselect_b64 + s_and_b64 + s_cbranch_vccz`.
    a.push(sop2(0x13, 20, 12, EXEC)); // s_xor_b64 s[20:21], s[12:13], exec (inactive lanes!)
    a.push(sop1(0x10, 22, 20)); // s_bcnt1_i32_b64 s22, s[20:21] (= s0.min(64))
    a.push(sopc(0x07, 2, k(0))); // s_cmp_lg_u32 s2, 0
    a.push(sop2(0x0B, 14, EXEC, k(0))); // s_cselect_b64 s[14:15], exec, 0
    a.push(sop2(0x0F, VCC, EXEC, 14)); // s_and_b64 vcc, exec, s[14:15]
    a.branch(0x06, skip_t4); // s_cbranch_vccz skip_t4

    // Count active lanes entering T4 arm via ds_add_u32 LDS[8] += 1.
    a.push(vop1(0x01, 1, k(0)));
    a.push(vop1(0x01, 2, k(1)));
    a.push2(ds_off(0x00, 0, 1, 2, 0, 8)); // ds_add_u32 LDS[8], 1

    // Claim loop idiom: ds_add_rtn_u32 v4, 0, -1 offset:0 (atomic decrement on capacity).
    a.push(vop1(0x01, 3, K_NEG1)); // v_mov_b32 v3, -1
    a.push2(ds_off(0x20, 4, 1, 3, 0, 0)); // ds_add_rtn_u32 v4, v1, v3 offset:0
    // Claim succeeded iff (old as i32) > 0, i.e. 0 < old (v_cmp_lt_i32 vcc, 0, v4 -> opcode 0x81).
    a.push(vopc(0x81, k(0), 4));
    a.push(sop1(0x24, 16, VCC)); // s_and_saveexec_b64 s[16:17], vcc
    a.branch(0x08, skip_claim);
    a.push(vop1(0x01, 5, k(1)));
    a.push2(ds_off(0x20, 5, 1, 5, 0, 4)); // ds_add_rtn_u32 v5, v1, v5 offset:4 (slot)
    a.push(vop2(0x1A, 6, k(2), 5)); // v_lshlrev_b32 v6, 2, v5 (4 * slot)
    a.push(vop2(0x25, 6, k(64), 6)); // v_add_nc_u32 v6, 64, v6
    // ds_write2st64_b32 v6, v0, v4 offset0:0 offset1:1 -> stores v0 at v6, v4 at v6+256.
    a.push2(ds(0x0F, 0, 6, 0, 4, 0, 1));
    a.bind(skip_claim);
    a.push(sop1(0x04, EXEC, 16)); // restore inner exec

    a.bind(skip_t4);
    a.bind(skip_inner);
    a.push(sop1(0x04, EXEC, 12)); // restore full exec

    // Every lane reads LDS[8], LDS[4], and ds_read2st64_b32 at 64 + 4*v0 (offset1:1).
    a.push(vop1(0x01, 1, k(0)));
    a.push2(ds_off(0x36, 10, 1, 0, 0, 8)); // v10 = LDS[8] (T4 count)
    a.push2(ds_off(0x36, 11, 1, 0, 0, 4)); // v11 = LDS[4] (claims)
    a.push(vop2(0x1A, 6, k(2), 0)); // v6 = 4 * v0
    a.push(vop2(0x25, 6, k(64), 6)); // v6 = 64 + 4 * v0
    a.push2(ds(0x38, 12, 6, 0, 0, 0, 1)); // ds_read2st64_b32 v[12:13], v6 offset1:1
    // Also read saved 64-bit T4 mask s[14:15] directly AS DATA (T4: s_xor_b32 on mask halves,
    // which forces WaveSize(64) on non-paired paths) AND via s_bcnt1/s_ff1/v_cndmask:
    // pack bit 16 (in_mask), bits 17..23 (bcnt), bits 24..31 (ff1 & 0xff) into v10, and
    // verify s14 ^ s15 in bit-for-bit XOR inside v11 upper 16 bits (s_xor_b32 -> low/hi fold).
    a.push(sop1(0x10, 18, 14)); // s_bcnt1_i32_b64 s18, s[14:15]
    a.push(sop1(0x14, 19, 14)); // s_ff1_i32_b64 s19, s[14:15]
    a.push(sop2(0x12, 20, 14, 15)); // s_xor_b32 s20, s14, s15 (T4: 64-bit lane mask read as data!)
    a.push(sop2(0x20, 21, 20, k(16))); // s_lshr_b32 s21, s20, 16
    a.push(sop2(0x12, 20, 20, 21)); // s_xor_b32 s20, s20, s21 (16-bit fold of s14 ^ s15)
    a.push(sop2(0x1E, 20, 20, k(16))); // s_lshl_b32 s20, s20, 16
    a.push(vop2(0x1C, 11, 20, 11)); // v11 = claims | (((s14 ^ s15) ^ ((s14 ^ s15) >> 16)) << 16)
    a.push(vop1(0x01, 14, k(0)));
    a.push(vop1(0x01, 15, LIT));
    a.push(0x0001_0000);
    a.push2(vop3_3(0x101, 14, v(14), v(15), 14)); // v_cndmask_b32 v14, v14, v15, s[14:15]
    a.push(vop2(0x1C, 10, v(14), 10)); // v_or_b32 v10, v14, v10
    a.push(vop1(0x01, 14, 18)); // v14 = bcnt
    a.push(vop2(0x1A, 14, k(17), 14)); // v14 = bcnt << 17
    a.push(vop2(0x1C, 10, v(14), 10));
    a.push(vop1(0x01, 15, 19)); // v15 = ff1
    a.push(vop2(0x1A, 15, k(24), 15)); // v15 = (ff1 & 0xff) << 24
    a.push(vop2(0x1C, 10, v(15), 10));
    // Pack inactive-lane count s22 (= s0.min(64)) into bits 8..15 of v10.
    a.push(vop1(0x01, 14, 22));
    a.push(vop2(0x1A, 14, k(8), 14));
    a.push(vop2(0x1C, 10, v(14), 10));

    emit_stores(&mut a, [10, 11, 12, 13]);
    build_native(&a.finish(), 64, 4096)
}

#[test]
#[ignore = "requires a physical SM 6.6 32-lane GPU and dxil.dll"]
fn t4_mask_as_data_and_particle_lds_match_wave64_on_rtx() {
    let host = open_wave32_card();
    let prog = t4_particle_program();
    let shader = translate_wave32(&prog, true, false, false).expect("paired LDS_RTN translation");
    assert_eq!(psv_threads(&shader), [32, 1, 1]);

    let cases = [
        (0u32, 64u32, 1u32),
        (32, 20, 1), // upper-half only!
        (48, 5, 1),  // upper-half partial, capacity < demand
        (63, 1, 1),  // single lane 63 only!
        (32, 10, 0), // upper-half active, s_cselect_b64 -> 0 (T4 branch skipped)
        (64, 10, 1), // zero lanes active
        (17, 40, 1), // crosses half boundary
    ];
    for &(s0, s1, s2) in &cases {
        for rep in 0..8 {
            let got = dispatch_shader(&host, &shader, [s0, s1, s2, 0], 64 * 4);
            let demand = 64u32.saturating_sub(s0);
            let t4_on = demand > 0 && s2 != 0;
            let want_t4_count = if t4_on { demand } else { 0 };
            let want_claims = if t4_on { demand.min(s1) } else { 0 };
            let want_ff1 = if t4_on { s0 } else { 0xFF };
            let mask64: u64 = if t4_on {
                if s0 == 0 { u64::MAX } else { u64::MAX << s0 }
            } else {
                0
            };
            let mask_xor = (mask64 as u32) ^ ((mask64 >> 32) as u32);
            let mask_fold16 = (mask_xor ^ (mask_xor >> 16)) & 0xFFFF;
            let want_w1 = want_claims | (mask_fold16 << 16);
            let want_w0_base = want_t4_count
                | (s0.min(64) << 8)
                | (want_t4_count << 17)
                | (want_ff1 << 24);
            for lane in 0..64u32 {
                let base = (lane * 4) as usize;
                let in_mask = t4_on && lane >= s0;
                let want_w0 = want_w0_base | if in_mask { 0x0001_0000 } else { 0 };
                assert_eq!(
                    got[base], want_w0,
                    "case ({s0},{s1},{s2}) rep {rep} lane {lane}: T4 count+mask+bcnt+ff1 mismatch"
                );
                assert_eq!(
                    got[base + 1], want_w1,
                    "case ({s0},{s1},{s2}) rep {rep} lane {lane}: claims+mask_data mismatch"
                );
            }
            let mut claimed_lanes = BTreeSet::new();
            let mut claimed_olds = BTreeSet::new();
            for slot in 0..want_claims {
                let base = (slot * 4) as usize;
                let who = got[base + 2];
                let old = got[base + 3];
                assert!(
                    who >= s0 && who < 64,
                    "case ({s0},{s1},{s2}) rep {rep} slot {slot}: invalid lane {who}"
                );
                assert!(
                    claimed_lanes.insert(who),
                    "case ({s0},{s1},{s2}) rep {rep}: duplicate claim by lane {who}"
                );
                assert!(
                    claimed_olds.insert(old),
                    "case ({s0},{s1},{s2}) rep {rep}: duplicate old value {old}"
                );
            }
            let expected_olds: BTreeSet<u32> = ((s1 + 1 - want_claims)..=s1).collect();
            assert_eq!(claimed_olds, expected_olds, "case ({s0},{s1},{s2}) rep {rep}: old set");
        }
    }
}

/// T2: scalar spilled into BOTH lower-half lane 5 and upper-half lane 37 (`v_writelane_b32`)
/// inside a divergent branch (`v0 >= s0`), read back by ALL 64 lanes after restoring EXEC
/// (`v_readlane_b32` at lanes 5 and 37). Reading lane 37 + `ds_add_rtn_u32` keeps the default
/// path at WaveSize(64) while `LDS_RTN=1` lowers to paired Wave64 (`[32, 1, 1]`).
fn t2_spill_program() -> NativeProgram {
    let mut a = Asm::new();
    let skip = a.label();
    emit_divergent_warmup(&mut a);
    // Initialize spilled lanes 5 and 37 of v7 = 0x1111, plus LDS[0] = 0.
    a.push(sop1(0x03, 16, LIT));
    a.push(0x1111);
    a.push2(vop3(0x361, 7, 16, k(5))); // v_writelane_b32 v7, s16, 5
    a.push2(vop3(0x361, 7, 16, k(37))); // v_writelane_b32 v7, s16, 37
    a.push(vop1(0x01, 1, k(0)));
    a.push2(ds_off(0x0D, 0, 1, 1, 0, 0)); // ds_write_b32 LDS[0] = 0

    // Branch v0 >= s0 (for s0 = 32, 40, 63: ONLY upper half enters; lane 5 is inactive!
    // For s0 = 40, 63: BOTH lane 5 and lane 37 are inactive!).
    a.push(sop1(0x03, 19, k(64))); // s19 = inactive count (64 if skipped)
    a.push(vopc(0xC3, 0, 0)); // v_cmp_le_u32 vcc, s0, v0
    a.push(sop1(0x24, 12, VCC)); // s_and_saveexec_b64 s[12:13], vcc
    a.branch(0x08, skip); // s_cbranch_execz skip
    a.push(sop2(0x13, 20, 12, EXEC)); // s_xor_b64 s[20:21], s[12:13], exec (MASK_ELSEWHERE)
    a.push(sop1(0x10, 19, 20)); // s_bcnt1_i32_b64 s19, s[20:21]
    a.push2(vop3(0x361, 7, 1, k(5))); // v_writelane_b32 v7, s1, 5
    a.push2(vop3(0x361, 7, 2, k(37))); // v_writelane_b32 v7, s2, 37
    a.push(vop1(0x01, 2, k(1)));
    a.push2(ds_off(0x20, 3, 1, 2, 0, 0)); // ds_add_rtn_u32 v3, v1, v2 offset:0
    a.bind(skip);
    a.push(sop1(0x04, EXEC, 12));

    // Read back lanes 5 and 37 in ALL 64 lanes (including lanes OUTSIDE the branch!).
    a.push2(vop3(0x360, 17, v(7), k(5))); // v_readlane_b32 s17, v7, 5
    a.push2(vop3(0x360, 18, v(7), k(37))); // v_readlane_b32 s18, v7, 37
    a.push(vop1(0x01, 10, 17));
    a.push(vop1(0x01, 12, 18));
    a.push(vop1(0x01, 13, 19));
    a.push2(ds_off(0x36, 11, 1, 0, 0, 0)); // LDS[0] count
    emit_stores(&mut a, [10, 11, 12, 13]);
    build_native(&a.finish(), 64, 512)
}

#[test]
#[ignore = "requires a physical SM 6.6 32-lane GPU and dxil.dll"]
fn t2_spilled_scalar_reaches_outside_lanes_on_rtx() {
    let host = open_wave32_card();
    let prog = t2_spill_program();
    let off = translate_wave32(&prog, false, false, false);
    if let Ok(ref s) = off {
        assert_eq!(psv_threads(s), [64, 1, 1]);
    }
    let shader = translate_wave32(&prog, true, false, false).expect("paired T2 translation");
    assert_eq!(psv_threads(&shader), [32, 1, 1]);

    for &s0 in &[0u32, 5, 31, 32, 40, 63, 64] {
        let got = dispatch_shader(&host, &shader, [s0, 0xCAFE_BABE, 0xDEAD_BEEF, 0], 64 * 4);
        let want_lo = if s0 < 64 { 0xCAFE_BABE } else { 0x1111 };
        let want_hi = if s0 < 64 { 0xDEAD_BEEF } else { 0x1111 };
        let want_cnt = 64u32.saturating_sub(s0);
        for lane in 0..64u32 {
            let base = (lane * 4) as usize;
            assert_eq!(
                got[base], want_lo,
                "s0={s0} lane={lane}: spilled lane 5 outside-branch visibility mismatch"
            );
            assert_eq!(got[base + 1], want_cnt, "s0={s0} lane={lane}: count mismatch");
            assert_eq!(
                got[base + 2], want_hi,
                "s0={s0} lane={lane}: spilled lane 37 outside-branch visibility mismatch"
            );
            assert_eq!(got[base + 3], s0.min(64), "s0={s0} lane={lane}: inactive count mismatch");
        }
    }
}

/// 1024 threads (16 console waves), full 32,768 B LDS (0 extra LDS bytes via 1-D `wave_base`),
/// 3 converged `s_barrier`s, safe trampoline init loop, and the `6b82bc7d` wave compaction idiom:
/// `s_ff1_i32_b64`, `v_mbcnt_lo/hi`, `s_bcnt1_i32_b64`, first-active-lane `ds_add_rtn_u32`,
/// and `v_readfirstlane_b32`.
fn multi_wave_1024_program() -> NativeProgram {
    let mut a = Asm::new();
    let skip_zero = a.label();
    let init_tramp = a.label();
    let init_hdr = a.label();
    let skip_compact = a.label();

    // Lane 0 zeros LDS[0] (global compacted count).
    a.push(vopc(0xC2, k(0), 0)); // v_cmp_eq_u32 vcc, 0, v0
    a.push(sop1(0x24, 12, VCC)); // s_and_saveexec_b64 s[12:13], vcc
    a.branch(0x08, skip_zero);
    a.push(vop1(0x01, 1, k(0)));
    a.push2(ds_off(0x0D, 0, 1, 1, 0, 0)); // LDS[0] = 0
    a.bind(skip_zero);
    a.push(sop1(0x04, EXEC, 12));

    // Divergent trampoline loop writing LDS[16 + 4*idx]: lower-half lanes ((v0 & 32) == 0) run
    // 2 passes (v0, v0 + 1024), upper-half lanes ((v0 & 32) != 0) run 1 pass (v0).
    // Uses the GFX10 single-pred Jump trampoline pattern (B_tramp: s_and_b64 exec; Jump(B_hdr)).
    a.push(vop2(0x1B, 10, k(32), 0)); // v10 = v0 & 32 (0 for low half, 32 for high half)
    a.push(vop2(0x1A, 10, k(5), 10)); // v10 = 0 or 1024
    a.push(vop2(0x26, 10, LIT, 10)); // v_sub_nc_u32 v10, 2048, v10 -> 2048 (low) or 1024 (high)
    a.push(2048);
    a.push(vop1(0x01, 2, v(0))); // v2 = idx = v0 (0..1023)
    a.push(sop1(0x04, 12, EXEC)); // saved exec
    a.push(sop1(0x04, 14, EXEC)); // remaining lanes
    a.branch(0x02, init_hdr); // s_branch init_hdr

    a.bind(init_tramp);
    a.push(sop2(0x0F, EXEC, 16, 14)); // s_and_b64 exec, s[16:17], s[14:15]
    a.bind(init_hdr);
    a.push(vop2(0x1A, 3, k(2), 2)); // v3 = 4 * v2
    a.push(vop1(0x01, 4, LIT));
    a.push(0xA5A5);
    a.push(vop2(0x1D, 4, v(2), 4)); // v4 = v2 ^ 0xA5A5
    a.push(sop1(0x04, 16, EXEC));
    a.push2(ds_off(0x0D, 0, 3, 4, 0, 16)); // LDS[16 + 4*idx] = idx ^ 0xA5A5
    a.push(vop2(0x25, 2, LIT, 2)); // v2 += 1024
    a.push(1024);
    a.push(vopc(0xD3, v(10), 2)); // v_cmpx_le_u32 exec, v10, v2 <=> v2 >= v10
    a.push(sop2(0x15, 14, 14, EXEC)); // s_andn2_b64 s[14:15], s[14:15], exec
    a.branch(0x05, init_tramp); // s_cbranch_scc1 init_tramp

    a.push(sop1(0x04, EXEC, 12));
    // Barrier #1 (converged, post-dominates entry, acyclic).
    a.push(sopp(0x0A, 0));

    // Cross-wave LDS read: read LDS[16 + 4*(v0 ^ 64)] written by a different console wave,
    // plus read LDS[16 + 4*((v0 & !32) + 1024)] written on pass 2 by lower-half lanes.
    a.push(vop2(0x1D, 5, LIT, 0));
    a.push(64);
    a.push(vop2(0x1A, 5, k(2), 5));
    a.push2(ds_off(0x36, 20, 5, 0, 0, 16)); // v20 = LDS[16 + 4*(v0 ^ 64)]
    a.push(vop2(0x1B, 5, LIT, 0));
    a.push(!32u32);
    a.push(vop2(0x25, 5, LIT, 5));
    a.push(1024);
    a.push(vop2(0x1A, 5, k(2), 5));
    a.push2(ds_off(0x36, 21, 5, 0, 0, 16)); // v21 = LDS[16 + 4*((v0 & !32) + 1024)]

    // Barrier #2.
    a.push(sopp(0x0A, 0));

    // Divergent per-lane loop (as in 6b82bc7d's meshlet scan) before compaction so
    // `without_skips` cannot collapse the subsequent compaction into `all_lanes`.
    emit_divergent_warmup(&mut a);

    // Exact 6b82bc7d compaction idiom: survive iff (v0 & s0) == s1.
    // Also read inactive-lane mask `s[12:13] ^ exec` (`MASK_ELSEWHERE`) so wave32 local-waves
    // cannot split a 64-lane wave into two 32-lane halves (requires paired 64-lane wave!).
    a.push(vop1(0x01, 24, k(64))); // v24 = 64 (for non-surviving lanes)
    a.push(vop2(0x1B, 6, 0, 0)); // v6 = v0 & s0
    a.push(vopc(0xC2, 1, 6)); // v_cmp_eq_u32 vcc, s1, v6
    a.push(sop1(0x24, 12, VCC)); // s_and_saveexec_b64 s[12:13], vcc
    a.branch(0x08, skip_compact); // s_cbranch_execz skip_compact

    a.push(sop2(0x13, 24, 12, EXEC)); // s_xor_b64 s[24:25], s[12:13], exec (inactive lanes!)
    a.push(sop1(0x10, 26, 24)); // s_bcnt1_i32_b64 s26, s[24:25] (inactive count in 64-lane wave)
    a.push(sop1(0x14, 16, EXEC)); // s_ff1_i32_b64 s16, exec
    a.push(sop1(0x04, 22, EXEC)); // s_mov_b64 s[22:23], exec (preserve s[8:11] UAV descriptor!)
    a.push2(vop3(0x365, 2, K_NEG1, k(0))); // v_mbcnt_lo_u32_b32 v2, -1, 0
    a.push2(vop3(0x366, 4, K_NEG1, v(2))); // v_mbcnt_hi_u32_b32 v4, -1, v2 (lane 0..63)
    a.push2(vop3(0x365, 3, EXEC, k(0))); // v_mbcnt_lo_u32_b32 v3, exec_lo, 0
    a.push2(vop3(0x366, 2, EXEC + 1, v(3))); // v_mbcnt_hi_u32_b32 v2, exec_hi, v3 (rank)
    a.push(sop1(0x10, 18, EXEC)); // s_bcnt1_i32_b64 s18, exec (wave count)
    a.push(vop1(0x01, 24, 18)); // v24 = active count
    a.push(vop2(0x25, 24, 26, 24)); // v24 = active + inactive (MUST equal 64!)
    a.push(vopc(0x92, 16, 4)); // v_cmpx_eq_i32 exec, s16, v4 (first active lane only!)
    a.push(vop1(0x01, 3, k(0)));
    a.push(vop1(0x01, 5, 18));
    a.push2(ds_off(0x20, 3, 3, 5, 0, 0)); // ds_add_rtn_u32 v3, 0, s18 offset:0
    a.push(sop1(0x04, EXEC, 22)); // restore surviving exec
    a.push(vop1(0x02, 20, v(3))); // v_readfirstlane_b32 s20, v3
    a.push(vop2(0x25, 6, 20, 2)); // v6 = wave_base + rank (global compacted index)
    a.push(vop2(0x1A, 7, k(2), 6)); // v7 = 4 * v6
    // Store surviving thread ID v0 into LDS[28672 + 4*idx] (reaches exact top dword 32764 of 32 KiB!).
    a.push2(ds_off(0x0D, 0, 7, 0, 0, 28672));

    a.bind(skip_compact);
    a.push(sop1(0x04, EXEC, 12));

    // Barrier #3.
    a.push(sopp(0x0A, 0));

    // Read global total LDS[0] and compacted entry LDS[28672 + 4*v0].
    a.push(vop1(0x01, 1, k(0)));
    a.push2(ds_off(0x36, 22, 1, 0, 0, 0)); // v22 = total compacted count
    a.push(vop2(0x1A, 24, k(16), 24)); // v24 <<= 16
    a.push(vop2(0x1C, 22, v(24), 22)); // v22 = (wave_64_sum << 16) | total
    a.push(vop2(0x1A, 7, k(2), 0));
    a.push2(ds_off(0x36, 23, 7, 0, 0, 28672)); // v23 = LDS[28672 + 4*v0]

    // Pack v20 (cross-wave ^64) and v21 (trampoline pass 2) check into word 1: v20 ^ v21.
    a.push(vop2(0x1D, 20, v(21), 20));
    emit_stores(&mut a, [0, 20, 22, 23]);
    build_native(&a.finish(), 1024, 32 * 1024)
}

#[test]
#[ignore = "requires a physical SM 6.6 32-lane GPU and dxil.dll"]
fn multi_wave_1024_32kib_lds_compaction_matches_wave64_on_rtx() {
    let host = open_wave32_card();
    let prog = multi_wave_1024_program();

    // Off must NOT pair; MULTI=1 must pair 1024 -> 512 host threads with 0 extra LDS bytes.
    if let Ok(off) = translate_wave32(&prog, false, false, false) {
        assert_eq!(psv_threads(&off), [1024, 1, 1]);
    }
    let shader = translate_wave32(&prog, false, true, false).expect("MULTI=1 translation");
    assert_eq!(psv_threads(&shader), [512, 1, 1]);

    let cases = [
        (0u32, 0u32), // all 1024 survive
        (32, 32),     // upper-half lanes only (512 survive)
        (32, 0),      // lower-half lanes only (512 survive)
        (63, 63),     // lane 63 only in every wave (16 survive)
        (64, 64),     // odd console waves only (512 survive)
        (7, 5),       // sparse across every half (128 survive)
        (63, 99),     // zero survivors
    ];
    for &(s0, s1) in &cases {
        let got = dispatch_shader(&host, &shader, [s0, s1, 0, 0], 1024 * 4);
        let expected_survivors: Vec<u32> = (0..1024u32).filter(|t| (t & s0) == s1).collect();
        let total = expected_survivors.len() as u32;
        for t in 0..1024u32 {
            let base = (t * 4) as usize;
            assert_eq!(got[base], t, "0-LDS 1-D wave_base bijection failed at t={t}");
            let want_xor = ((t ^ 64) ^ 0xA5A5) ^ (((t & !32) + 1024) ^ 0xA5A5);
            assert_eq!(
                got[base + 1], want_xor,
                "case ({s0},{s1}) t={t}: cross-wave / trampoline LDS mismatch"
            );
            assert_eq!(
                got[base + 2], (64 << 16) | total,
                "case ({s0},{s1}) t={t}: wave-64 count + total compacted count mismatch"
            );
        }
        // Check compacted array holds exact survivor set AND preserves ascending intra-wave order!
        let compacted: Vec<u32> = (0..total).map(|i| got[(i * 4 + 3) as usize]).collect();
        let mut sorted = compacted.clone();
        sorted.sort_unstable();
        assert_eq!(sorted, expected_survivors, "case ({s0},{s1}): survivor set mismatch");
        let mut last_in_wave = [None::<u32>; 16];
        for &tid in &compacted {
            let w = (tid / 64) as usize;
            if let Some(prev) = last_in_wave[w] {
                assert!(
                    tid > prev,
                    "case ({s0},{s1}): wave {w} compaction order violated ({prev} then {tid})"
                );
            }
            last_in_wave[w] = Some(tid);
        }
    }
}

/// 128 threads (2 console waves), 16,896 B LDS, 3 converged `s_barrier`s:
/// - Wave 0 (`v0 < 64`) runs `s0` iterations updating `LDS[4]` in lane 63, writing packed pairs
///   with `ds_write2st64_b32 offset1:16` (`+4096` B) at `0x2024 + 4*idx`, broadcasting iter count
///   via `v_readlane_b32(..., 63)`.
/// - Wave 1 (`v0 >= 64`) runs `s1` iterations (unequal trip count!) updating `LDS[0]` in lane 127
///   (`v_readlane_b32(..., 63)`), writing packed pairs at `36 + 4*idx` (`offset1:16`).
/// - After `s_barrier` #2, ALL 128 threads simultaneously contend in a `ds_cmpst_rtn_b32` CAS
///   retry loop (with a single-predecessor trampoline latch) claiming 1 unit each from `LDS[8]`
///   (initialized to `s2`) and logging wins via `ds_add_rtn_u32` on `LDS[12]`.
/// - After `s_barrier` #3, reads back via `ds_read2st64_b32 offset1:16` and stores 4 words/thread.
fn multi_wave_128_defrag_program() -> NativeProgram {
    let mut a = Asm::new();
    let skip_init = a.label();
    let wave1_entry = a.label();
    let w0_loop = a.label();
    let w0_skip_pack = a.label();
    let w0_skip_l63 = a.label();
    let w0_done = a.label();
    let w1_loop = a.label();
    let w1_skip_pack = a.label();
    let w1_skip_l63 = a.label();
    let after_waves = a.label();
    let cas_tramp = a.label();
    let cas_hdr = a.label();
    let cas_done = a.label();
    let cas_no_win = a.label();

    // Lane 0 initializes LDS[0]=0, LDS[4]=0, LDS[8]=s2 (CAS pool), LDS[12]=0 (CAS wins).
    a.push(vopc(0xC2, k(0), 0)); // v_cmp_eq_u32 vcc, 0, v0
    a.push(sop1(0x24, 12, VCC));
    a.branch(0x08, skip_init);
    a.push(vop1(0x01, 1, k(0)));
    a.push(vop1(0x01, 2, 2)); // s2
    a.push2(ds_off(0x0D, 0, 1, 1, 0, 0)); // LDS[0] = 0
    a.push2(ds_off(0x0D, 0, 1, 1, 0, 4)); // LDS[4] = 0
    a.push2(ds_off(0x0D, 0, 1, 2, 0, 8)); // LDS[8] = s2
    a.push2(ds_off(0x0D, 0, 1, 1, 0, 12)); // LDS[12] = 0
    a.bind(skip_init);
    a.push(sop1(0x04, EXEC, 12));

    // Barrier #1.
    a.push(sopp(0x0A, 0));

    // Split Wave 0 (v0 < 64) vs Wave 1 (v0 >= 64) — exact 02384a60 B2/B20 pattern!
    a.push(sop1(0x04, 20, EXEC)); // s[20:21] = full exec
    a.push(vopc(0xD4, k(64), 0)); // v_cmpx_gt_u32 exec, 64, v0 -> active iff v0 < 64
    a.branch(0x08, wave1_entry); // Wave 1 skips directly to wave1_entry!

    // --- Wave 0 loop (s0 trips) ---
    a.push(sopc(0x06, 0, k(0))); // s_cmp_eq_u32 s0, 0
    a.branch(0x05, w0_done); // if s0 == 0, done
    a.push(sop1(0x03, 14, k(0))); // s14 = iter = 0
    a.bind(w0_loop);
    // Active subset: ((v0 + s14) & 3) == 0 -> 16 lanes per iter across both halves!
    a.push(vop2(0x25, 3, 14, 0));
    a.push(vop2(0x1B, 3, k(3), 3));
    a.push(vopc(0xC2, k(0), 3)); // vcc = ((v0 + iter) & 3 == 0)
    a.push(sop2(0x0F, 16, VCC, EXEC)); // s[16:17] = vcc & exec
    a.push(sop1(0x10, 18, 16)); // s18 = s_bcnt1_i32_b64(s[16:17]) (= 16)
    a.push(sop1(0x24, 12, VCC)); // s_and_saveexec_b64 s[12:13], vcc
    a.branch(0x08, w0_skip_pack);
    a.push(vop1(0x01, 4, k(0)));
    a.push2(ds_off(0x36, 4, 4, 0, 0, 4)); // v4 = LDS[4] (read before lane 63 writes!)
    a.push2(vop3(0x365, 5, 16, k(0))); // v_mbcnt_lo
    a.push2(vop3(0x366, 5, 17, v(5))); // v_mbcnt_hi (rank 0..15)
    a.push(vop2(0x25, 5, v(4), 5)); // idx = old + rank
    a.push(vop2(0x1A, 6, k(2), 5)); // 4 * idx
    a.push(vop2(0x25, 6, LIT, 6));
    a.push(0x2024); // byte addr = 0x2024 + 4*idx
    a.push(vop1(0x01, 7, 14)); // v7 = iter
    // ds_write2st64_b32: writes v7 (iter) at 0x2024+4*idx and v0 (lane) at 0x2024+4*idx+4096
    a.push2(ds(0x0F, 0, 6, 7, 0, 0, 16));
    a.bind(w0_skip_pack);
    a.push(sop1(0x04, EXEC, 12));

    // Lane 63 alone updates LDS[4] += s18 and computes v8 = iter + 1!
    a.push(sop1(0x04, 12, EXEC));
    a.push(vopc(0xD2, k(63), 0)); // v_cmpx_eq_u32 exec, 63, v0
    a.branch(0x08, w0_skip_l63);
    a.push(vop1(0x01, 4, k(0)));
    a.push2(ds_off(0x36, 5, 4, 0, 0, 4)); // read LDS[4]
    a.push(vop2(0x25, 5, 18, 5)); // + s18
    a.push2(ds_off(0x0D, 0, 4, 5, 0, 4)); // write LDS[4]
    a.push(vop1(0x01, 8, 14));
    a.push(vop2(0x25, 8, k(1), 8)); // v8 = iter + 1
    a.bind(w0_skip_l63);
    a.push(sop1(0x04, EXEC, 12));
    a.push2(vop3(0x360, 14, v(8), k(63))); // v_readlane_b32 s14, v8, 63!
    a.push(sopc(0x0A, 14, 0)); // s_cmp_lt_u32 s14, s0
    a.branch(0x05, w0_loop); // s_cbranch_scc1 w0_loop
    a.bind(w0_done);

    // --- Wave 1 branch (v0 >= 64, s1 trips) ---
    a.bind(wave1_entry);
    a.push(sop2(0x15, EXEC, 20, EXEC)); // s_andn2_b64 exec, s[20:21], exec
    a.branch(0x08, after_waves); // Wave 0 skips directly to after_waves!

    a.push(sopc(0x06, 1, k(0))); // s_cmp_eq_u32 s1, 0
    a.branch(0x05, after_waves);
    a.push(sop1(0x03, 15, k(0))); // s15 = iter = 0
    a.push(vop2(0x27, 9, k(64), 0)); // v9 = v0 - 64 (0..63 in Wave 1!)
    a.bind(w1_loop);
    a.push(vop2(0x25, 3, 15, 9));
    a.push(vop2(0x1B, 3, k(3), 3));
    a.push(vopc(0xC2, k(0), 3));
    a.push(sop2(0x0F, 16, VCC, EXEC));
    a.push(sop1(0x10, 18, 16)); // s18 = 16
    a.push(sop1(0x24, 12, VCC));
    a.branch(0x08, w1_skip_pack);
    a.push(vop1(0x01, 4, k(0)));
    a.push2(ds_off(0x36, 4, 4, 0, 0, 0)); // v4 = LDS[0]
    a.push2(vop3(0x365, 5, 16, k(0)));
    a.push2(vop3(0x366, 5, 17, v(5)));
    a.push(vop2(0x25, 5, v(4), 5));
    a.push(vop2(0x1A, 6, k(2), 5));
    a.push(vop2(0x25, 6, k(36), 6)); // byte addr = 36 + 4*idx
    a.push(vop1(0x01, 7, 15));
    a.push2(ds(0x0F, 0, 6, 7, 0, 0, 16)); // ds_write2st64_b32 offset1:16 (+4096 B)
    a.bind(w1_skip_pack);
    a.push(sop1(0x04, EXEC, 12));

    // Lane 127 (v9 == 63) updates LDS[0] += s18 and computes v8 = iter + 1!
    a.push(sop1(0x04, 12, EXEC));
    a.push(vopc(0xD2, k(63), 9)); // v_cmpx_eq_u32 exec, 63, v9
    a.branch(0x08, w1_skip_l63);
    a.push(vop1(0x01, 4, k(0)));
    a.push2(ds_off(0x36, 5, 4, 0, 0, 0)); // read LDS[0]
    a.push(vop2(0x25, 5, 18, 5));
    a.push2(ds_off(0x0D, 0, 4, 5, 0, 0)); // write LDS[0]
    a.push(vop1(0x01, 8, 15));
    a.push(vop2(0x25, 8, k(1), 8));
    a.bind(w1_skip_l63);
    a.push(sop1(0x04, EXEC, 12));
    a.push2(vop3(0x360, 15, v(8), k(63))); // v_readlane_b32 s15, v8, 63!
    a.push(sopc(0x0A, 15, 1)); // s_cmp_lt_u32 s15, s1
    a.branch(0x05, w1_loop);

    // Reconverge both waves at Barrier #2!
    a.bind(after_waves);
    a.push(sop1(0x04, EXEC, 20));
    a.push(sopp(0x0A, 0)); // s_barrier #2

    // --- Both waves simultaneously contend in ds_cmpst_rtn_b32 CAS loop on LDS[8] ---
    // Each thread tries to decrement LDS[8] by 1 while LDS[8] > 0; winner sets v19 = 1.
    a.push(vop1(0x01, 19, k(0))); // v19 = won = 0
    a.push(sop1(0x04, 22, EXEC)); // saved exec
    a.push(sop1(0x04, 24, EXEC)); // remaining active lanes in CAS loop
    a.branch(0x02, cas_hdr);

    a.bind(cas_tramp); // safe single-pred trampoline latch!
    a.push(sop2(0x0F, EXEC, 26, 24));
    a.bind(cas_hdr);
    a.push(vop1(0x01, 4, k(0)));
    a.push(sop1(0x04, 26, EXEC));
    a.push2(ds_off(0x36, 15, 4, 0, 0, 8)); // v15 = cur = LDS[8]
    a.push(vopc(0xD2, k(0), 15)); // v_cmpx_eq_u32 exec, 0, v15 -> lanes seeing 0 exit!
    a.push(sop2(0x15, 24, 24, EXEC)); // remove lanes that saw 0
    a.branch(0x04, cas_done); // s_cbranch_scc0 cas_done
    a.push(sop2(0x0F, EXEC, 26, 24));
    a.push(sop1(0x04, 26, EXEC));
    a.push(vop2(0x25, 16, K_NEG1, 15)); // v16 = v15 - 1
    // ds_cmpst_rtn_b32 v17, v4 (addr=0), v15 (cmp), v16 (new) offset:8
    a.push2(ds_off(0x30, 17, 4, 15, 16, 8));
    a.push(vopc(0xD2, v(15), 17)); // v_cmpx_eq_u32 exec, v15, v17 -> lanes whose CAS succeeded!
    a.push(vop1(0x01, 19, k(1))); // v19 = 1 (won!)
    a.push(sop2(0x15, 24, 24, EXEC)); // remove winners
    a.branch(0x05, cas_tramp); // s_cbranch_scc1 cas_tramp (retry losers!)

    a.bind(cas_done);
    a.push(sop1(0x04, EXEC, 22));

    // Winners log via ds_add_rtn_u32 on LDS[12].
    a.push(vopc(0xC5, k(0), 19)); // v_cmp_ne_u32 vcc, 0, v19
    a.push(sop1(0x24, 12, VCC));
    a.branch(0x08, cas_no_win);
    a.push(vop1(0x01, 4, k(0)));
    a.push(vop1(0x01, 5, k(1)));
    a.push2(ds_off(0x20, 5, 4, 5, 0, 12)); // LDS[12] += 1
    a.bind(cas_no_win);
    a.push(sop1(0x04, EXEC, 12));

    // Barrier #3.
    a.push(sopp(0x0A, 0));

    // Read back counters and strided entries:
    // word 0 = (LDS[4] << 16) | LDS[0]  (Wave 0 count | Wave 1 count)
    // word 1 = (LDS[12] << 16) | LDS[8] (CAS wins | CAS remainder)
    // word 2, 3 = ds_read2st64_b32 from Wave 0 table (0x2024 + 4*v0, offset1:16) for v0 < 64,
    //             or Wave 1 table (36 + 4*(v0-64), offset1:16) for v0 >= 64!
    a.push(vop1(0x01, 4, k(0)));
    a.push2(ds_off(0x36, 20, 4, 0, 0, 4)); // LDS[4]
    a.push2(ds_off(0x36, 21, 4, 0, 0, 0)); // LDS[0]
    a.push(vop2(0x1A, 20, k(16), 20));
    a.push(vop2(0x1C, 20, v(21), 20)); // v20 = (LDS[4] << 16) | LDS[0]

    a.push2(ds_off(0x36, 21, 4, 0, 0, 12)); // LDS[12]
    a.push2(ds_off(0x36, 22, 4, 0, 0, 8)); // LDS[8]
    a.push(vop2(0x1A, 21, k(16), 21));
    a.push(vop2(0x1C, 21, v(22), 21)); // v21 = (LDS[12] << 16) | LDS[8]

    // Read Wave 0 entry for v0 < 64, Wave 1 entry for v0 >= 64 using ds_read2st64_b32!
    a.push(vop2(0x1B, 6, k(63), 0)); // v6 = v0 & 63
    a.push(vop2(0x1A, 6, k(2), 6)); // 4 * (v0 & 63)
    a.push(vopc(0xC3, k(64), 0)); // vcc = (v0 >= 64)
    a.push(vop1(0x01, 7, LIT));
    a.push(0x2024);
    a.push(vop1(0x01, 8, k(36)));
    a.push(vop2(0x01, 7, v(7), 8)); // v_cndmask_b32 v7, v7(0x2024), v8(36), vcc
    a.push(vop2(0x25, 6, v(7), 6));
    a.push2(ds(0x38, 22, 6, 0, 0, 0, 16)); // ds_read2st64_b32 v[22:23], v6 offset1:16!

    emit_stores(&mut a, [20, 21, 22, 23]);
    build_native(&a.finish(), 128, 16_896)
}

#[test]
#[ignore = "requires a physical SM 6.6 32-lane GPU and dxil.dll"]
fn multi_wave_128_divergent_loops_and_lds_cas_match_wave64_on_rtx() {
    let host = open_wave32_card();
    let prog = multi_wave_128_defrag_program();

    // Off AND MULTI-only must NOT pair a shader with ds_cmpst_rtn_b32; MULTI_CAS=1 pairs 128 -> 64!
    if let Ok(off) = translate_wave32(&prog, false, false, false) {
        assert_eq!(psv_threads(&off), [128, 1, 1]);
    }
    if let Ok(multi_only) = translate_wave32(&prog, false, true, false) {
        assert_eq!(psv_threads(&multi_only), [128, 1, 1]);
    }
    let shader = translate_wave32(&prog, false, false, true).expect("MULTI_CAS=1 translation");
    assert_eq!(psv_threads(&shader), [64, 1, 1]);

    let cases = [
        (20u32, 3u32, 75u32), // Wave 0 >> Wave 1 trips, partial CAS pool
        (2, 25, 128),         // Wave 1 >> Wave 0 trips, exact CAS pool
        (12, 0, 40),          // Wave 1 skips loop completely
        (0, 15, 10),          // Wave 0 skips loop completely
        (8, 8, 0),            // empty CAS pool (zero winners)
        (10, 10, 200),        // excess CAS pool (128 winners, 72 left)
    ];
    let started = std::time::Instant::now();
    let mut dispatches = 0u32;
    for &(s0, s1, s2) in &cases {
        for rep in 0..4 {
            let got = dispatch_shader(&host, &shader, [s0, s1, s2, 0], 128 * 4);
            dispatches += 1;
            let want_w0_cnt = 16 * s0;
            let want_w1_cnt = 16 * s1;
            let want_word0 = (want_w0_cnt << 16) | want_w1_cnt;
            let want_wins = s2.min(128);
            let want_rem = s2.saturating_sub(128);
            let want_word1 = (want_wins << 16) | want_rem;
            for t in 0..128u32 {
                let base = (t * 4) as usize;
                assert_eq!(
                    got[base], want_word0,
                    "case ({s0},{s1},{s2}) rep {rep} t={t}: Wave0/Wave1 LDS counter mismatch"
                );
                assert_eq!(
                    got[base + 1], want_word1,
                    "case ({s0},{s1},{s2}) rep {rep} t={t}: CAS wins/remainder mismatch"
                );
                // Check first 64 packed entries of Wave 0 (for t < 64) and Wave 1 (for t >= 64).
                let idx = t & 63;
                let iters = if t < 64 { s0 } else { s1 };
                if idx < 16 * iters {
                    let iter = idx / 16;
                    let rank = idx % 16;
                    let wave_base_tid = if t < 64 { 0 } else { 64 };
                    // Active local lanes in `iter`: local l in 0..63 with (l + iter) & 3 == 0.
                    let local_lane = (0..64u32)
                        .filter(|l| (l + iter) & 3 == 0)
                        .nth(rank as usize)
                        .unwrap();
                    let want_tid = wave_base_tid + local_lane;
                    assert_eq!(
                        got[base + 2], iter,
                        "case ({s0},{s1},{s2}) rep {rep} t={t}: packed iter mismatch"
                    );
                    assert_eq!(
                        got[base + 3], want_tid,
                        "case ({s0},{s1},{s2}) rep {rep} t={t}: packed tid mismatch"
                    );
                }
            }
        }
    }
    let elapsed_ms = started.elapsed().as_secs_f64() * 1e3;
    eprintln!(
        "multi_wave_128_defrag: {dispatches} dispatches validated bit-for-bit in {elapsed_ms:.1} ms ({:.2} ms/dispatch incl. PSO/readback)",
        elapsed_ms / f64::from(dispatches)
    );
}

// ---------------------------------------------------------------------------
// Wave 3 tests: VICTORY_WAVE_PAIRS_FP32_FALLBACK & VICTORY_WAVE_PAIRS_UNIFORM_BARRIERS
// ---------------------------------------------------------------------------

fn translate_wave32_wave3(
    native: &NativeProgram,
    fp32_fallback: bool,
    uniform_barriers: bool,
) -> Result<HostShader, crate::ShaderError> {
    let p = crate::spill::build(native).expect("build IR");
    let st = structure::structure(&p).expect("structure");
    let res = resource::track(&p, &native.layout, native.stage, Some(&st)).expect("resources");
    let io = io::raise(&p, native).expect("io");
    let bytes = crate::dxbc::build(&[]);
    let c = crate::dxbc::Container::parse(&bytes).unwrap();
    let old = lower::TEST_HOST_WAVE.replace(Some(32));
    let out = crate::emit::with_wave_pairs_ext(Some(false), Some(false), Some(false), || {
        crate::emit::with_wave_pairs_wave3(Some(fp32_fallback), Some(uniform_barriers), || {
            crate::emit::emit(&c, native, &p, &st, &io, &res)
        })
    });
    lower::TEST_HOST_WAVE.set(old);
    out
}

fn paired_structure(p: &ir::Program) -> structure::Structured {
    let mut wide = std::collections::HashSet::new();
    loop {
        let st = structure::structure_wide(p, &wide).expect("structure_wide");
        let lanes: Vec<usize> = (0..st.exits.len())
            .filter(|b| !wide.contains(b))
            .filter(|&b| {
                matches!(st.exits[b], structure::LaneExit::Branch { when, .. }
                    if !st.bools.support(when).iter().all(|a| matches!(a, structure::Atom::Uniform(_))))
            })
            .collect();
        if lanes.is_empty() {
            return st;
        }
        wide.extend(lanes);
    }
}

/// CPU CFG verifier tests for `converged_multi_wave_uniform_barriers`.
#[test]
fn uniform_barriers_accepts_lds_driven_sort_and_rejects_divergent_or_aliased_barriers() {
    // 1) Positive: 512-thread LDS-driven uniform bitonic sort loop (disjoint write in since_bar).
    let good = multi_wave_512_bitonic_sort_program();
    let p = crate::spill::build(&good).unwrap();
    let st = paired_structure(&p);
    assert!(
        lower::converged_multi_wave_paired(&p, &st).is_err(),
        "strict MULTI verifier must keep rejecting barriers inside loops"
    );
    let tramps = lower::converged_multi_wave_uniform_barriers(&p, &st, 20_992)
        .expect("uniform-barrier verifier must accept LDS-driven bitonic sort");
    assert!(!tramps.is_empty(), "must identify safe pre-barrier trampolines");

    // 2) Negative: barrier controlled by ThreadID `v0` (non-uniform across waves!).
    let mut a = Asm::new();
    let skip = a.label();
    a.push(vopc(0xC2, k(32), 0)); // vcc = (v0 < 32) -> Wave 0 true, Wave 1 false!
    a.branch(0x07, skip); // s_cbranch_vccnz skip
    a.push(sopp(0x0A, 0)); // s_barrier
    a.bind(skip);
    let bad_tid = build_native(&a.finish(), 512, 512);
    let p_tid = crate::spill::build(&bad_tid).unwrap();
    let st_tid = paired_structure(&p_tid);
    assert!(
        lower::converged_multi_wave_uniform_barriers(&p_tid, &st_tid, 512).is_err(),
        "ThreadID-controlled barrier must be rejected"
    );

    // 3) Negative: LDS write to the SAME constant offset (4104) after barrier before reading 4104.
    let mut a = Asm::new();
    let skip = a.label();
    a.push(sopp(0x0A, 0)); // dominating s_barrier
    a.push(vop1(0x01, 3, k(0))); // v3 = 0
    a.push2(ds_off(0x0D, 0, 3, 0, 0, 4104)); // ds_write_b32 LDS[4104] = v0 (ALIASES 4104!)
    a.push2(ds_off(0x36, 4, 3, 0, 0, 4104)); // ds_read_b32 v4, LDS[4104]
    a.push(vopc(0xC2, k(2), 4)); // vcc = (2 < v4)
    a.branch(0x07, skip); // s_cbranch_vccnz skip
    a.push(sopp(0x0A, 0)); // s_barrier
    a.bind(skip);
    let bad_alias = build_native(&a.finish(), 512, 8192);
    let p_alias = crate::spill::build(&bad_alias).unwrap();
    let st_alias = paired_structure(&p_alias);
    assert!(
        lower::converged_multi_wave_uniform_barriers(&p_alias, &st_alias, 8192).is_err(),
        "aliased LDS write in since_bar must prevent constant LDS read from being marked uniform"
    );
}

/// Single-wave 64-lane compute matching `2889c213`/`888af37a`: divergent LDS read/write (keeping
/// non-paired at WaveSize(64)) plus two textbook 64-lane `v_add_f32` DPP8/row_mirror/permlanex16/
/// readlane reductions (mean + sum-of-squares) under `s_or_saveexec_b64 -1`, with zero `HW_REG_MODE` writes.
/// Inputs via root constants:
/// - `s0` = low 32 lanes active mask
/// - `s1` = high 32 lanes active mask
/// - `s2` = mode selector (0 = normal mix, 1 = FTZ subnormals, 2 = -0.0/+0.0 signs, 3 = NaN priority)
fn single_wave_fp32_reduction_program() -> NativeProgram {
    let mut a = Asm::new();
    // Divergent loop containing BOTH ds_write_b32 and ds_read_b32 plus mask-as-data (`s_xor_b32`
    // on MASK_ELSEWHERE) so all non-paired wave32 forms stay at WaveSize(64) (matching 2889c213).
    let lp = a.label();
    a.push(vop2(0x1B, 28, k(1), 0)); // v28 = v0 & 1 (1 or 2 trips)
    a.push(sop1(0x04, 16, EXEC)); // saved exec
    a.push(sop1(0x04, 18, EXEC)); // remaining
    a.push(sop1(0x04, 20, EXEC)); // current
    a.push(vop2(0x1A, 4, k(2), 0)); // v4 = v0 * 4
    a.push(vop2(0x1D, 5, k(63), 0)); // v5 = v0 ^ 63
    a.push(vop2(0x1A, 5, k(2), 5)); // v5 = (v0 ^ 63) * 4
    a.push(vop1(0x01, 6, k(0)));
    a.bind(lp);
    a.push(sop2(0x0F, EXEC, 20, 18)); // exec = s[20:21] & s[18:19]
    a.push(vopc(0xD2, k(0), 28)); // v_cmpx_eq_u32 exec, 0, v28 -> finishing lanes only!
    let skip_fin = a.label();
    a.branch(0x08, skip_fin); // s_cbranch_execz skip_fin (real lane-branch region inside loop!)
    a.push2(ds_off(0x0D, 0, 4, 0, 0, 0)); // ds_write_b32 [v0*4], v0 (inside divergent lane-branch!)
    a.push2(ds_off(0x36, 6, 5, 0, 0, 0)); // ds_read_b32 v6, [(v0^63)*4] (inside divergent lane-branch!)
    a.bind(skip_fin);
    a.push(sop2(0x15, 18, 18, EXEC)); // remove finishing lanes
    a.push(sop2(0x0F, EXEC, 20, 18)); // continuing lanes
    a.push(vop2(0x25, 28, K_NEG1, 28)); // v28 -= 1
    a.push(sop1(0x04, 20, EXEC));
    a.branch(0x05, lp); // s_cbranch_scc1 lp
    a.push(sop1(0x04, EXEC, 16)); // restore full exec
    // Final cross-half readback after all lanes wrote LDS[v0*4] = v0.
    a.push2(ds_off(0x36, 6, 5, 0, 0, 0)); // v6 = LDS[(v0^63)*4] = v0 ^ 63

    // Build per-lane float `v24` from mode `s2` and lane `v0` (uses only constants/shifts/ors):
    // mode 0: lane value = (v0 + 1) * 0.125f with alternating sign on odd lanes (non-exact FP32 sums!)
    // mode 1: subnormals 0x0000_0001..0x0000_0040 (flushed to +0.0 under FTZ!) + lane 37 = -0.0
    // mode 2: all -0.0 (0x8000_0000) except lane 63 = +0.0 (tests exact signed-zero rule)
    // mode 3: lane 11 = quiet NaN 0x7fc0_1234, lane 44 = quiet NaN 0x7fc0_5678, others = 1.0f
    // Default (mode 0): v24 = f32(v0 + 1) * 0.13f (via v_cvt_f32_u32 + v_mul_f32), sign-flipped if v0&1
    a.push(vop2(0x25, 24, k(1), 0)); // v24 = v0 + 1
    a.push(vop1(0x06, 24, v(24))); // v_cvt_f32_u32 v24, v24
    a.push(vop2(0x08, 24, LIT, 24)); // v_mul_f32 v24, 0.13f, v24
    a.push(0.13f32.to_bits());
    a.push(vop2(0x1B, 7, k(1), 0)); // v7 = v0 & 1
    a.push(vop2(0x1A, 7, k(31), 7)); // v7 = (v0 & 1) << 31
    a.push(vop2(0x1D, 24, v(7), 24)); // v24 ^= sign bit

    // if s2 == 1: subnormals (v0 + 1) | ((v0 == 37) << 31)
    let not_m1 = a.label();
    a.push(sopc(0x00, 2, k(1))); // s_cmp_eq_u32 s2, 1
    a.branch(0x04, not_m1); // s_cbranch_scc0 not_m1
    a.push(vop2(0x25, 24, k(1), 0)); // raw bits 1..=64 (subnormals!)
    a.push(vopc(0xC2, k(37), 0)); // vcc = (v0 == 37)? no: 0xC2 is eq!
    a.push(vop1(0x01, 7, LIT));
    a.push(0x8000_0000);
    a.push(vop2(0x01, 24, v(24), 7)); // v_cndmask_b32 v24, v24, -0.0, vcc
    a.bind(not_m1);

    // if s2 == 2: -0.0 everywhere, +0.0 on lane 63
    let not_m2 = a.label();
    a.push(sopc(0x00, 2, k(2)));
    a.branch(0x04, not_m2);
    a.push(vop1(0x01, 24, LIT));
    a.push(0x8000_0000);
    a.push(vopc(0xC2, k(63), 0));
    a.push(vop1(0x01, 7, k(0)));
    a.push(vop2(0x01, 24, v(24), 7));
    a.bind(not_m2);

    // if s2 == 3: 1.0f everywhere, lane 11 = 0x7fc0_1234, lane 44 = 0x7fc0_5678
    let not_m3 = a.label();
    a.push(sopc(0x00, 2, k(3)));
    a.branch(0x04, not_m3);
    a.push(vop1(0x01, 24, LIT));
    a.push(1.0f32.to_bits());
    a.push(vopc(0xC2, k(11), 0));
    a.push(vop1(0x01, 7, LIT));
    a.push(0x7fc0_1234);
    a.push(vop2(0x01, 24, v(24), 7));
    a.push(vopc(0xC2, k(44), 0));
    a.push(vop1(0x01, 7, LIT));
    a.push(0x7fc0_5678);
    a.push(vop2(0x01, 24, v(24), 7));
    a.bind(not_m3);

    // Build 64-bit active mask in s[88:89] from (s0, s1) using lane tests (so structure tracks it!).
    // Lane l is active iff ((l < 32 ? s0 : s1) >> (l & 31)) & 1 != 0.
    a.push(vopc(0xC1, k(31), 0)); // v_cmp_lt_u32 vcc, 31, v0 -> true iff v0 >= 32
    a.push(vop1(0x01, 8, 0)); // v8 = s0
    a.push(vop1(0x01, 9, 1)); // v9 = s1
    a.push(vop2(0x01, 8, v(8), 9)); // v8 = (v0 >= 32) ? s1 : s0
    a.push(vop2(0x1B, 9, k(31), 0)); // v9 = v0 & 31
    a.push(vop2(0x18, 8, v(9), 8)); // v_lshrrev_b32 v8, v9, v8
    a.push(vop2(0x1B, 8, k(1), 8)); // v8 &= 1
    a.push(vopc(0xC5, k(0), 8)); // v_cmp_ne_u32 vcc, 0, v8
    a.push(sop1(0x04, 88, VCC)); // s[88:89] = vcc

    // Exact 64-lane FP32 wave sum #1 (from 2889c213 @ 0x4ba8..0x4bf8) -> s27!
    a.push(0xbe8c25c1); // s_or_saveexec_b64 s[12:13], -1
    a.push(0x878e0c58); // s_and_b64 s[14:15], s[88:89], s[12:13]
    a.push2([0xd5010002, 0x003a3080]); // v_cndmask_b32 v2, 0, v24, s[14:15]
    a.push2([0x060404e9, 0xde54c102]); // v_add_f32 v2, v2, v2 dpp8:[1,0,3,2,5,4,7,6]
    a.push2([0x060404e9, 0x93601202]); // v_add_f32 v2, v2, v2 dpp8:[2,2,0,0,6,6,4,4]
    a.push2([0x060404e9, 0x00092402]); // v_add_f32 v2, v2, v2 dpp8:[4,4,4,4,0,0,0,0]
    a.push2([0x060404fa, 0xff094002]); // v_add_f32 v2, v2, v2 row_mirror bound_ctrl:1
    a.push2([0xd7780003, 0x02010102]); // v_permlanex16_b32 v3, v2, 0, 0
    a.push(0x06040503); // v_add_f32 v2, v3, v2
    a.push2([0xd760000e, 0x00014102]); // v_readlane_b32 s14, v2, 32
    a.push(0x0604040e); // v_add_f32 v2, s14, v2
    a.push2([0xd760001b, 0x00010102]); // v_readlane_b32 s27, v2, 0
    a.push(0xbefe040c); // s_mov_b64 exec, s[12:13]

    // v24 = v24 * v24 (v_mul_legacy_f32), then FP32 wave sum #2 -> s28!
    a.push(0x0e303118); // v_mul_legacy_f32 v24, v24, v24
    a.push(0xbe8c25c1); // s_or_saveexec_b64 s[12:13], -1
    a.push(0x878e0c58); // s_and_b64 s[14:15], s[88:89], s[12:13]
    a.push2([0xd5010002, 0x003a3080]); // v_cndmask_b32 v2, 0, v24, s[14:15]
    a.push2([0x060404e9, 0xde54c102]);
    a.push2([0x060404e9, 0x93601202]);
    a.push2([0x060404e9, 0x00092402]);
    a.push2([0x060404fa, 0xff094002]);
    a.push2([0xd7780003, 0x02010102]);
    a.push(0x06040503);
    a.push2([0xd760000e, 0x00014102]);
    a.push(0x0604040e);
    a.push2([0xd760001c, 0x00010102]); // v_readlane_b32 s28, v2, 0
    a.push(0xbefe040c); // s_mov_b64 exec, s[12:13]

    a.push(vop1(0x01, 20, 27)); // v20 = s27 (sum)
    a.push(vop1(0x01, 21, 28)); // v21 = s28 (sum of squares)
    a.push(vop1(0x01, 22, v(6))); // v22 = v6 (LDS readback = v0 ^ 63)
    a.push(vop1(0x01, 23, v(24))); // v23 = v24 (v^2)
    emit_stores(&mut a, [20, 21, 22, 23]);
    build_native(&a.finish(), 64, 512)
}

fn ref_ftz_f32(bits: u32) -> u32 {
    if (bits & 0x7f80_0000) == 0 {
        bits & 0x8000_0000
    } else {
        bits
    }
}

fn ref_add_f32_non_ieee_ftz(a: u32, b: u32) -> u32 {
    let (a, b) = (ref_ftz_f32(a), ref_ftz_f32(b));
    let (am, bm) = (a & 0x7fff_ffff, b & 0x7fff_ffff);
    if am > 0x7f80_0000 {
        return a;
    }
    if bm > 0x7f80_0000 {
        return b;
    }
    if am == 0x7f80_0000 && bm == 0x7f80_0000 && a != b {
        return 0xffc0_0000;
    }
    let sum = ref_ftz_f32((f32::from_bits(a) + f32::from_bits(b)).to_bits());
    if (sum & 0x7fff_ffff) == 0 {
        let winner = if am > bm {
            a
        } else if bm > am {
            b
        } else {
            a & b
        };
        winner & 0x8000_0000
    } else {
        sum
    }
}

fn ref_wave64_fp32_sum(lanes: &[u32; 64]) -> u32 {
    let mut v = *lanes;
    // dpp8:[1,0,3,2,5,4,7,6] -> src0 = partner, src1 = self (`v_add_f32 v2, v2, v2 dpp8:...`)
    for step_perm in [
        [1usize, 0, 3, 2, 5, 4, 7, 6],
        [2, 2, 0, 0, 6, 6, 4, 4],
        [4, 4, 4, 4, 0, 0, 0, 0],
    ] {
        let prev = v;
        for l in 0..64 {
            let src0 = prev[(l & !7) + step_perm[l & 7]];
            let src1 = prev[l];
            v[l] = ref_add_f32_non_ieee_ftz(src0, src1);
        }
    }
    // row_mirror (within 16-lane row: lane -> (l & !15) + (15 - (l & 15)))
    {
        let prev = v;
        for l in 0..64 {
            let src0 = prev[(l & !15) + (15 - (l & 15))];
            v[l] = ref_add_f32_non_ieee_ftz(src0, prev[l]);
        }
    }
    // v_permlanex16_b32 v3, v2, 0, 0 (reads lane 0 of opposite 16-lane half in 32-lane chunk!)
    let mut v3 = [0u32; 64];
    for l in 0..64 {
        let other_half = ((l & 31) ^ 16) & !15;
        v3[l] = v[(l & !31) + other_half];
    }
    for l in 0..64 {
        v[l] = ref_add_f32_non_ieee_ftz(v3[l], v[l]);
    }
    let s14 = v[32];
    ref_add_f32_non_ieee_ftz(s14, v[0])
}

#[test]
#[ignore = "requires a physical SM 6.6 32-lane GPU and dxil.dll"]
fn fp32_fallback_variance_reduction_matches_wave64_on_rtx() {
    let host = open_wave32_card();
    let prog = single_wave_fp32_reduction_program();

    // Default off AND LDS_RTN alone must NOT pair this shader (leaves WaveSize(64)).
    if let Ok(off) = translate_wave32(&prog, false, false, false) {
        assert_eq!(psv_threads(&off), [64, 1, 1]);
    }
    if let Ok(lds_only) = translate_wave32(&prog, true, false, false) {
        assert_eq!(psv_threads(&lds_only), [64, 1, 1]);
    }
    // FP32_FALLBACK=1 alone pairs 64 -> [32, 1, 1]!
    let shader = translate_wave32_wave3(&prog, true, false).expect("FP32_FALLBACK=1 translation");
    assert_eq!(psv_threads(&shader), [32, 1, 1]);

    let cases: &[(u32, u32, u32)] = &[
        (0xFFFF_FFFF, 0xFFFF_FFFF, 0), // all 64 lanes, normal alternating signs
        (0x5555_5555, 0xAAAA_AAAA, 0), // split even/odd halves
        (0x0000_0000, 0x0000_0000, 0), // empty mask -> +0.0
        (0xFFFF_FFFF, 0xFFFF_FFFF, 1), // FTZ subnormals + -0.0 on lane 37
        (0x0000_0000, 0x0000_0020, 1), // ONLY lane 37 (-0.0) active
        (0xFFFF_FFFF, 0x7FFF_FFFF, 2), // all -0.0 (lane 63 masked out) -> -0.0!
        (0xFFFF_FFFF, 0xFFFF_FFFF, 2), // -0.0 + +0.0 on lane 63 -> +0.0!
        (0xFFFF_FFFF, 0xFFFF_FFFF, 3), // NaN priority across both halves!
        (0x0000_0000, 0xFFFF_FFFF, 3), // NaN only in upper half (lane 44)!
    ];
    for &(m_lo, m_hi, mode) in cases {
        let got = dispatch_shader(&host, &shader, [m_lo, m_hi, mode, 0], 64 * 4);
        let mut vals = [0u32; 64];
        let mut sqs = [0u32; 64];
        for l in 0..64usize {
            let active = if l < 32 { (m_lo >> l) & 1 != 0 } else { (m_hi >> (l - 32)) & 1 != 0 };
            let raw = match mode {
                1 => if l == 37 { 0x8000_0000 } else { (l as u32) + 1 },
                2 => if l == 63 { 0x0000_0000 } else { 0x8000_0000 },
                3 => if l == 11 { 0x7fc0_1234 } else if l == 44 { 0x7fc0_5678 } else { 1.0f32.to_bits() },
                _ => {
                    let f = ((l + 1) as f32) * 0.13f32;
                    f.to_bits() ^ (((l as u32) & 1) << 31)
                }
            };
            let raw_sq = {
                let fl = ref_ftz_f32(raw);
                let a = f32::from_bits(fl);
                if (fl & 0x7fff_ffff) == 0 {
                    0
                } else {
                    ref_ftz_f32((a * a).to_bits())
                }
            };
            vals[l] = if active { raw } else { 0 };
            sqs[l] = if active { raw_sq } else { 0 };
        }
        let want_sum = ref_wave64_fp32_sum(&vals);
        let want_sq = ref_wave64_fp32_sum(&sqs);
        for l in 0..64usize {
            assert_eq!(
                got[l * 4],
                want_sum,
                "mode={mode} mask=({m_lo:#x},{m_hi:#x}) lane={l}: FP32 sum mismatch ({:#010x} != {:#010x})",
                got[l * 4],
                want_sum
            );
            if mode != 3 {
                assert_eq!(
                    got[l * 4 + 1],
                    want_sq,
                    "mode={mode} mask=({m_lo:#x},{m_hi:#x}) lane={l}: FP32 sq-sum mismatch ({:#010x} != {:#010x})",
                    got[l * 4 + 1],
                    want_sq
                );
            }
            assert_eq!(got[l * 4 + 2], (l as u32) ^ 63, "LDS readback mismatch");
        }
    }
}

/// 512-thread (8 console waves -> `[256, 1, 1]` host) multi-wave LDS bitonic sort matching
/// `1d434307` and `3b02415f`:
/// - Clear `LDS[0..4096]` (1024 keys) to `0xFFFF_FFFF` via 2-trip trampoline loop; lane 0 zeroes
///   `LDS[4096]` and `LDS[4104]`; `s_barrier`.
/// - 2-trip compaction loop (`idx = v0`, `v0 + 512`): lanes with `idx < s0` allocate via wave
///   `s_ff1`/`v_mbcnt`/`s_bcnt1`/`ds_add_rtn_u32` into `LDS[4104]`, write pseudo-random key to
///   `LDS[pos * 4]` and paired payload `(idx, idx ^ 0xA5A5)` via `ds_write2st64_b32` at
///   `0x100c + pos * 4` (`offset1: 16` -> `+4096 B`); `s_barrier`.
/// - Lane 0 writes disjoint `LDS[4096] = s1`; all 512 threads read `count = LDS[4104]`, compute
///   `n2 = next_pow2(count)`, skip if `count < 2`, else run the nested uniform-barrier bitonic
///   sort (`k = 2, 4, ..., n2`, inner `j = k >> 1, ..., 1`) with `s_barrier` inside BOTH loops
///   and `ds_read2st64_b32`/`ds_write2st64_b32` payload swaps; final `s_barrier`.
/// - Store `[count, sorted_key[v0], payload_a[v0], payload_b[v0]]` for each thread `v0 in 0..512`.
fn multi_wave_512_bitonic_sort_program() -> NativeProgram {
    let mut a = Asm::new();
    // Phase 1: 2-trip trampoline clear of LDS[0..4096] (1024 dwords) to 0xFFFF_FFFF.
    let clear_tramp = a.label();
    let clear_body = a.label();
    a.push(vop1(0x01, 3, v(0))); // v3 = v0
    a.push(sop1(0x04, 16, EXEC)); // s[16:17] = saved exec
    a.push(sop1(0x04, 18, EXEC)); // s[18:19] = remaining
    a.branch(0x02, clear_body); // s_branch clear_body
    a.bind(clear_tramp);
    a.push(sop2(0x0F, EXEC, 20, 18)); // exec = s[20:21] & s[18:19]
    a.bind(clear_body);
    a.push(vop2(0x1A, 4, k(2), 3)); // v4 = v3 * 4
    a.push(vop1(0x01, 5, K_NEG1)); // v5 = 0xFFFF_FFFF
    a.push(vop2(0x25, 3, LIT, 3)); // v3 += 512
    a.push(512);
    a.push(sop1(0x04, 20, EXEC));
    a.push2(ds_off(0x0D, 0, 4, 5, 0, 0)); // ds_write_b32 [v4], -1
    a.push(vopc(0xD1, LIT, 3)); // v_cmpx_lt_u32 exec, 1023, v3 (finished lanes: v3 >= 1024)
    a.push(1023);
    a.push(sop2(0x15, 18, 18, EXEC)); // s[18:19] &= !exec; scc = any left
    a.branch(0x05, clear_tramp); // s_cbranch_scc1 clear_tramp
    a.push(sop1(0x04, EXEC, 16)); // restore full exec

    // Lane 0 zeroes LDS[4096] and LDS[4104].
    a.push(vopc(0xC2, k(0), 0)); // vcc = (v0 == 0)
    a.push(sop1(0x24, 16, VCC)); // s_and_saveexec_b64 s[16:17], vcc
    a.push(vop1(0x01, 3, k(0)));
    a.push2(ds_off(0x0D, 0, 3, 3, 0, 4096));
    a.push2(ds_off(0x0D, 0, 3, 3, 0, 4104));
    a.push(sop1(0x04, EXEC, 16));
    a.push(sopp(0x0A, 0)); // s_barrier #1

    // Phase 2: 2-trip compaction loop writing `s0` items (0..1024) via ds_add_rtn_u32 @ 4104.
    let fill_tramp = a.label();
    let fill_body = a.label();
    a.push(vop1(0x01, 4, v(0))); // v4 = v0
    a.push(sop1(0x04, 16, EXEC)); // saved exec
    a.push(sop1(0x04, 18, EXEC)); // remaining
    a.branch(0x02, fill_body);
    a.bind(fill_tramp);
    a.push(sop2(0x0F, EXEC, 20, 18));
    a.bind(fill_body);
    a.push(vopc(0xC4, 0, 4)); // v_cmp_gt_u32 vcc, s0, v4 -> active if v4 < s0
    a.push(sop2(0x0F, 22, VCC, EXEC)); // s[22:23] = vcc & exec
    a.push2(vop3(0x365, 9, 22, k(0))); // v_mbcnt_lo_u32_b32 v9, s22, 0
    a.push2(vop3(0x366, 9, 23, v(9))); // v_mbcnt_hi_u32_b32 v9, s23, v9 (rank)
    a.push2(vop3(0x365, 11, K_NEG1, k(0)));
    a.push2(vop3(0x366, 11, K_NEG1, v(11))); // v11 = lane_id
    a.push(sop1(0x14, 28, EXEC)); // s28 = s_ff1_i32_b64 exec (distinct from s[26:27]!)
    a.push(sop1(0x04, 26, EXEC));
    a.push(vop1(0x01, 10, k(0)));
    a.push(vopc(0xD2, 28, 11)); // v_cmpx_eq_u32 exec, s28, v11
    a.push(sop1(0x10, 28, 22)); // s28 = s_bcnt1_i32_b64 s[22:23]
    a.push(vop1(0x01, 12, 28)); // v12 = s28
    a.push2(ds_off(0x20, 10, 10, 12, 0, 4104)); // ds_add_rtn_u32 v10, [4104], v12
    a.push(sop1(0x04, EXEC, 26));
    a.push(vop1(0x02, 28, v(10))); // v_readfirstlane_b32 s28, v10
    a.push(sop1(0x24, 24, VCC)); // s_and_saveexec_b64 s[24:25], vcc
    a.push(vop2(0x25, 9, 28, 9)); // v9 = base + rank
    a.push(vop2(0x1A, 9, k(2), 9)); // v9 = (base + rank) * 4
    // Reversible key = v4 ^ 0x03A5, payload B = v4 ^ 0xA5A5
    a.push(vop2(0x1D, 6, LIT, 4));
    a.push(0x0000_03A5); // v6 = v4 ^ 0x3A5
    a.push(vop2(0x1D, 7, LIT, 4));
    a.push(0x0000_A5A5); // v7 = v4 ^ 0xA5A5 (payload B)
    a.push2(ds_off(0x0D, 0, 9, 6, 0, 0)); // LDS[pos*4] = key
    a.push(vop2(0x25, 10, LIT, 9));
    a.push(0x0000_100C); // v10 = 0x100C + pos*4
    a.push2(ds(0x0F, 0, 10, 4, 7, 0, 16)); // ds_write2st64_b32 [0x100C + pos*4], v4, v7 offset1:16 (+4096 B)
    a.push(sop1(0x04, EXEC, 24));
    a.push(vop2(0x25, 4, LIT, 4));
    a.push(512);
    a.push(sop1(0x04, 20, EXEC));
    a.push(vopc(0xD1, LIT, 4)); // finished if v4 >= 1024 (1023 < v4)
    a.push(1023);
    a.push(sop2(0x15, 18, 18, EXEC));
    a.branch(0x05, fill_tramp);
    a.push(sop1(0x04, EXEC, 16));
    a.push(sopp(0x0A, 0)); // s_barrier #2

    // Lane 0 writes disjoint LDS[4096] = s1 (exact pattern of 1d434307 @ 0x2bc..0x360!).
    let after_l0 = a.label();
    a.push(vopc(0xC2, k(0), 0));
    a.push(sop1(0x24, 16, VCC));
    a.branch(0x08, after_l0); // s_cbranch_execz after_l0
    a.push(vop1(0x01, 3, k(0)));
    a.push(vop1(0x01, 5, 1));
    a.push2(ds_off(0x0D, 0, 3, 5, 0, 4096)); // disjoint offset 4096!
    a.bind(after_l0);
    a.push(sop1(0x04, EXEC, 16));

    // Phase 3: ALL 512 threads read count = LDS[4104], compute next_pow2(count) in s21,
    // and run nested uniform-barrier bitonic sort!
    let after_sort = a.label();
    let is_pow2 = a.label();
    let outer_hdr = a.label();
    let skip_step1 = a.label();
    let inner_tramp = a.label();
    let inner_hdr = a.label();
    let skip_step2 = a.label();
    let outer_next = a.label();

    a.push(vop1(0x01, 3, k(0)));
    a.push2(ds_off(0x36, 3, 3, 0, 0, 4104)); // v3 = LDS[4104] (count)
    a.push(vop1(0x02, 29, v(3))); // s29 = count (for output)
    a.push(vopc(0xC4, k(2), 3)); // vcc = (2 > v3)
    a.push(vop1(0x02, 21, v(3))); // s21 = v3
    a.branch(0x07, after_sort); // s_cbranch_vccnz after_sort
    // Round up to next_pow2 if (v3 & (v3 - 1)) != 0
    a.push(vop2(0x25, 4, K_NEG1, 3));
    a.push(vop2(0x1B, 4, v(4), 3));
    a.push(vopc(0xC2, k(0), 4)); // vcc = (0 == (v3 & (v3-1)))
    a.branch(0x07, is_pow2); // s_cbranch_vccnz is_pow2
    a.push(vop1(0x39, 4, v(3))); // v_ffbh_u32 v4, v3
    a.push(vop2(0x26, 3, k(32), 4)); // v_sub_nc_u32 v3, 32, v4
    a.push(vop1(0x01, 5, k(1)));
    a.push(vop2(0x1A, 3, v(3), 5)); // v3 = 1 << (32 - clz(count))
    a.push(vop1(0x02, 21, v(3))); // s21 = next_pow2
    a.bind(is_pow2);
    a.push(sopc(0x0A, 21, k(2))); // s_cmp_lt_u32 s21, 2
    a.branch(0x05, after_sort); // s_cbranch_scc1 after_sort

    // Outer bitonic loop: s22 = 2; while s22 <= s21:
    a.push(sop2(0x20, 25, 21, k(1))); // s_lshr_b32 s25, s21, 1 (max active pairs)
    a.push(vopc(0xC4, 25, 0)); // vcc = (s25 > v0) -> thread participates in sort pairs
    a.push(sop1(0x04, 30, VCC)); // s[30:31] = (v0 < s21/2)
    a.push(sop1(0x03, 22, k(2))); // s22 = 2 (k)

    a.bind(outer_hdr);
    // Bitonic flip stage for size `k = s22`:
    a.push(sop1(0x24, 16, 30)); // s_and_saveexec_b64 s[16:17], s[30:31]
    a.branch(0x08, skip_step1);
    a.push(sop1(0x13, 2, 22)); // s_ff1_i32_b32 s2, s22 (= log2(k))
    a.push(sop2(0x20, 3, 22, k(1))); // s_lshr_b32 s3, s22, 1 (= k/2)
    a.push(sop2(0x02, 4, 3, K_NEG1)); // s_add_i32 s4, s3, -1 (= k/2 - 1)
    a.push(sop2(0x02, 5, 22, K_NEG1)); // s_add_i32 s5, s22, -1 (= k - 1)
    a.push(vop2(0x1B, 5, 4, 0)); // v5 = off = v0 & (k/2 - 1)
    a.push(vop2(0x1A, 4, k(1), 0)); // v4 = 2 * v0
    a.push(vop2(0x18, 4, 2, 4)); // v4 = (2 * v0) >> log2(k)
    a.push(vop2(0x1A, 4, 2, 4)); // v4 = block = ((2 * v0) >> log2(k)) << log2(k)
    a.push(vop2(0x26, 6, 5, 5)); // v6 = (k - 1) - off
    a.push(vop2(0x25, 8, v(4), 5)); // v8 = i = block + off
    a.push(vop2(0x25, 9, v(4), 6)); // v9 = j = block + (k - 1 - off)
    a.push(vop2(0x1A, 4, k(2), 8)); // v4 = i * 4
    a.push(vop2(0x1A, 5, k(2), 9)); // v5 = j * 4
    a.push2(ds_off(0x36, 6, 4, 0, 0, 0)); // v6 = key[i]
    a.push2(ds_off(0x36, 7, 5, 0, 0, 0)); // v7 = key[j]
    a.push(vopc(0xD4, v(6), 7)); // v_cmpx_gt_u32 exec, v6, v7 (swap iff key[i] > key[j])
    a.branch(0x08, skip_step1);
    a.push(vop2(0x25, 10, LIT, 4));
    a.push(0x0000_100C); // &payload[i]
    a.push(vop2(0x25, 11, LIT, 5));
    a.push(0x0000_100C); // &payload[j]
    a.push2(ds(0x38, 12, 10, 0, 0, 0, 16)); // v[12:13] = payload[i]
    a.push2(ds(0x38, 14, 11, 0, 0, 0, 16)); // v[14:15] = payload[j]
    a.push2(ds_off(0x0D, 0, 4, 7, 0, 0)); // key[i] = v7
    a.push2(ds_off(0x0D, 0, 5, 6, 0, 0)); // key[j] = v6
    a.push2(ds(0x0F, 0, 11, 12, 13, 0, 16)); // payload[j] = v[12:13]
    a.push2(ds(0x0F, 0, 10, 14, 15, 0, 16)); // payload[i] = v[14:15]
    a.bind(skip_step1);
    a.push(sop1(0x04, EXEC, 16));
    a.push(sopp(0x0A, 0)); // s_barrier #3 (inside outer loop!)

    // Inner bitonic merge loop: if k >= 4, s23 = k; while s23 >= 4: s27 = s23 >> 1; ...; s23 = s27
    a.push(sopc(0x0A, 22, k(3))); // s_cmp_lt_u32 s22, 3
    a.branch(0x05, outer_next); // s_cbranch_scc1 outer_next
    a.push(sop1(0x03, 23, 22)); // s23 = s22
    a.branch(0x02, inner_hdr);
    a.bind(inner_tramp);
    a.push(sop1(0x03, 23, 27)); // s23 = s27
    a.bind(inner_hdr);
    a.push(sop2(0x20, 27, 23, k(1))); // s_lshr_b32 s27, s23, 1 (sub-block size >= 2)
    a.push(sop1(0x24, 16, 30));
    a.branch(0x08, skip_step2);
    a.push(sop1(0x13, 2, 27)); // s_ff1_i32_b32 s2, s27 (= log2(s27))
    a.push(sop2(0x20, 3, 23, k(2))); // s_lshr_b32 s3, s23, 2 (= half = s11 / 2)
    a.push(sop2(0x02, 4, 3, K_NEG1)); // s_add_i32 s4, s3, -1 (= half - 1)
    a.push(vop2(0x1B, 5, 4, 0)); // v5 = off = v0 & (half - 1)
    a.push(vop2(0x1A, 4, k(1), 0)); // v4 = 2 * v0
    a.push(vop2(0x18, 4, 2, 4)); // v4 = (2 * v0) >> log2(s11)
    a.push(vop2(0x1A, 4, 2, 4)); // v4 = block
    a.push(vop2(0x25, 8, v(4), 5)); // v8 = i = block + off
    a.push(vop2(0x25, 9, 3, 8)); // v9 = j = i + half
    a.push(vop2(0x1A, 4, k(2), 8));
    a.push(vop2(0x1A, 5, k(2), 9));
    a.push2(ds_off(0x36, 6, 4, 0, 0, 0));
    a.push2(ds_off(0x36, 7, 5, 0, 0, 0));
    a.push(vopc(0xD4, v(6), 7)); // swap iff key[i] > key[j]
    a.branch(0x08, skip_step2);
    a.push(vop2(0x25, 10, LIT, 4));
    a.push(0x0000_100C);
    a.push(vop2(0x25, 11, LIT, 5));
    a.push(0x0000_100C);
    a.push2(ds(0x38, 12, 10, 0, 0, 0, 16));
    a.push2(ds(0x38, 14, 11, 0, 0, 0, 16));
    a.push2(ds_off(0x0D, 0, 4, 7, 0, 0));
    a.push2(ds_off(0x0D, 0, 5, 6, 0, 0));
    a.push2(ds(0x0F, 0, 11, 12, 13, 0, 16));
    a.push2(ds(0x0F, 0, 10, 14, 15, 0, 16));
    a.bind(skip_step2);
    a.push(sop1(0x04, EXEC, 16));
    a.push(sopp(0x0A, 0)); // s_barrier #4 (inside inner loop!)
    a.push(sopc(0x0A, 23, k(8))); // s_cmp_lt_u32 s23, 8 -> continue while s23 >= 8
    a.branch(0x04, inner_tramp); // s_cbranch_scc0 inner_tramp

    a.bind(outer_next);
    a.push(sop2(0x1E, 22, 22, k(1))); // s_lshl_b32 s22, s22, 1
    a.push(sopc(0x08, 22, 21)); // s_cmp_gt_u32 s22, s21 -> continue while s22 <= s21
    a.branch(0x04, outer_hdr); // s_cbranch_scc0 outer_hdr

    a.bind(after_sort);
    a.push(sopp(0x0A, 0)); // s_barrier #5

    // Readback for threads 0..512: [count, sorted_key[v0], payload_a[v0], payload_b[v0]]
    a.push(vop1(0x01, 20, 29)); // v20 = count
    a.push(vop2(0x1A, 4, k(2), 0)); // v4 = v0 * 4
    a.push2(ds_off(0x36, 21, 4, 0, 0, 0)); // v21 = key[v0]
    a.push(vop2(0x25, 5, LIT, 4));
    a.push(0x0000_100C);
    a.push2(ds(0x38, 22, 5, 0, 0, 0, 16)); // v[22:23] = payload[v0]
    emit_stores(&mut a, [20, 21, 22, 23]);
    build_native(&a.finish(), 512, 20_992)
}

#[test]
#[ignore = "requires a physical SM 6.6 32-lane GPU and dxil.dll"]
fn multi_wave_512_uniform_barrier_bitonic_sort_matches_wave64_on_rtx() {
    let host = open_wave32_card();
    let prog = multi_wave_512_bitonic_sort_program();

    // Default off AND strict MULTI=1 must NOT pair this shader (leaves [512, 1, 1]).
    if let Ok(off) = translate_wave32(&prog, false, false, false) {
        assert_eq!(psv_threads(&off), [512, 1, 1]);
    }
    if let Ok(strict_multi) = translate_wave32(&prog, false, true, false) {
        assert_eq!(psv_threads(&strict_multi), [512, 1, 1]);
    }
    // UNIFORM_BARRIERS=1 pairs 512 -> [256, 1, 1] (8 host warps)!
    let shader = translate_wave32_wave3(&prog, false, true).expect("UNIFORM_BARRIERS=1 translation");
    assert_eq!(psv_threads(&shader), [256, 1, 1]);

    // Cover skip-sort (0, 1), small power-of-two (2), non-pow2 (7, 65), and multi-wave (256, 512, 1000).
    let counts = [0u32, 1, 2, 7, 65, 256, 512, 1000];
    let started = std::time::Instant::now();
    for &n in &counts {
        let got = dispatch_shader(&host, &shader, [n, 0x1234_5678, 0, 0], 512 * 4);
        let mut expected: Vec<(u32, u32, u32)> = (0..n)
            .map(|idx| (idx ^ 0x03A5, idx, idx ^ 0xA5A5))
            .collect();
        expected.sort_by_key(|&(key, _, _)| key);
        for t in 0..512usize {
            let base = t * 4;
            assert_eq!(got[base], n, "n={n} t={t}: count mismatch; got[0..8]={:?}", &got[..8]);
            if t < expected.len() {
                let (want_key, want_idx, want_b) = expected[t];
                assert_eq!(got[base + 1], want_key, "n={n} t={t}: sorted key mismatch");
                assert_eq!(got[base + 2], want_idx, "n={n} t={t}: payload A (idx) mismatch");
                assert_eq!(got[base + 3], want_b, "n={n} t={t}: payload B mismatch");
            } else {
                assert_eq!(got[base + 1], u32::MAX, "n={n} t={t}: sentinel key mismatch");
            }
        }
    }
    let elapsed_ms = started.elapsed().as_secs_f64() * 1e3;
    eprintln!(
        "multi_wave_512_bitonic_sort: {} cases (0..1000 items, 8 warps) validated bit-for-bit in {elapsed_ms:.1} ms",
        counts.len()
    );
}
