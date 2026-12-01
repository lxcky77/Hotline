//! SKY-LDS (`lower.rs`: `VICTORY_LDS_LOOP_ATOMICS=1`, `VICTORY_LDS_BOUNDS=1`, ported from
//! gurvancampion/VIctory-NVIDIA 2d58acc5a = readmet3xt-lab/foxhound 9f8838b1): the loop of
//! atomics of `CS_SortRayTiles` (a1bf269d) in small, a console wave64 of 64 threads on two
//! host waves of 32 whose halves leave the loop at different rounds; and LDS accesses past a
//! program's shared memory. Lowered, validated by `dxil.dll` when present, and run on the
//! hardware device (and WARP) when it takes the program. The loop program is
//! trustno1-coder/VIctory-NVIDIA #894's `cs_sort_ray_tiles_divergent_loop_atomics_*` test
//! program (GPL-3.0), its one-block loop; the checks are ours.

use super::host::{Dispatch, Host, Root, View};
use super::wave64_tests::native_of;
use super::{HostShader, lower, validator};
use crate::native::{HwStage, NativeProgram, RootType, StageIo};
use crate::{io, ir, resource, structure};

/// `native` lowered for a host of 32-lane waves with the SKY-LDS switches `(bounds, looped)`,
/// in the form the translation takes for `CS_SortRayTiles` (WAVE64-RETRY "without skips": no
/// branch that only skips code no lane is left for, `ir::without_skips`): its wave size, the
/// program, and how many LDS meetings became fences.
fn lowered(native: &NativeProgram, switches: (bool, bool)) -> (Option<u32>, HostShader, u32) {
    lowered_for(native, switches, lower::LdsOnly::All, "")
}

/// [`lowered`] with `VICTORY_LDS_ONLY` as `only` and `program` as the hash of the program being
/// translated ([`super::with_program`]).
fn lowered_for(
    native: &NativeProgram,
    switches: (bool, bool),
    only: lower::LdsOnly,
    program: &str,
) -> (Option<u32>, HostShader, u32) {
    let was_only = lower::TEST_LDS_ONLY.replace(Some(only));
    let out = super::with_program(program, || lowered_now(native, switches));
    lower::TEST_LDS_ONLY.set(was_only);
    out
}

fn lowered_now(native: &NativeProgram, switches: (bool, bool)) -> (Option<u32>, HostShader, u32) {
    let p = ir::build(&native.code, native.wave64, native.vgprs).expect("ir::build");
    let p = ir::without_skips(&p, false).unwrap_or(p);
    let st = structure::structure(&p).expect("structure");
    let res = resource::track(&p, &native.layout, native.stage, Some(&st)).expect("resource::track");
    let io = io::raise(&p, native).expect("io::raise");
    lower::take_needs();
    let wave = lower::TEST_HOST_WAVE.replace(Some(32));
    let was = lower::TEST_LDS_SWITCHES.replace(Some(switches));
    lower::TEST_LOOPED_FENCES.set(0);
    let lowered = lower::lower(&lower::Parts {
        native,
        p: &p,
        st: &st,
        io: &io,
        res: &res,
        inputs: Vec::new(),
        outputs: Vec::new(),
        prims: Vec::new(),
        mesh_stride: 0,
    });
    let fences = lower::TEST_LOOPED_FENCES.get();
    lower::TEST_LDS_SWITCHES.set(was);
    lower::TEST_HOST_WAVE.set(wave);
    let lowered = lowered.expect("lower");
    let shader = HostShader {
        ray_queries: Default::default(),
        stage: HwStage::Cs,
        dxil: lowered.dxil,
        user_data: lowered.user_data,
        samplers: lowered.samplers,
        static_samplers: Vec::new(),
        root_cbvs: lowered.root_cbvs,
        root_srvs: lowered.root_srvs,
        root_uavs: lowered.root_uavs,
        root_indexed_views: res.root_indexed_views,
        split_console_group: false,
    };
    if let Ok(mut v) = validator::Validator::load(validator::Validator::default_path().as_deref()) {
        let mut copy = shader.dxil.clone();
        v.validate(&mut copy).expect("DXIL validation failed");
    }
    (lowered.wave_size, shader, fences)
}

/// `shader` in one group with root constant s0 and a raw UAV of `dwords` dwords, on the
/// hardware device and on WARP (each where it takes the program): (device, the UAV).
fn ran(shader: &HostShader, s0: u32, dwords: u32) -> Vec<(&'static str, Vec<u32>)> {
    let _one = super::valu_tests::ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let mut out = Vec::new();
    for (label, warp) in [("hardware", false), ("warp", true)] {
        let Ok(host) = Host::new(warp) else {
            eprintln!("no SM 6.6 {label} device; not run there");
            continue;
        };
        let (root, pso) = match host.compute_pipeline(shader) {
            Ok(x) => x,
            Err(e) => {
                eprintln!("the {label} device does not take this program: {e}; not run there");
                continue;
            }
        };
        let mut ud = vec![0u32; shader.user_data_dwords().max(1) as usize];
        for u in &shader.user_data {
            if (u.root, u.slot, u.dword) == (RootType::Constants, 0, 0) {
                ud[u.index as usize] = s0;
            }
        }
        let got = host
            .dispatch(
                &root,
                &pso,
                &Dispatch {
                    roots: vec![(0, Root::Constants(ud))],
                    views: &[View::RawUav(dwords)],
                    samplers: &[],
                    groups: [1, 1, 1],
                },
            )
            .unwrap_or_else(|e| panic!("{label}: dispatch failed: {e}"));
        out.push((label, got[0][..dwords as usize].to_vec()));
    }
    out
}

/// The loop: lanes below s0 take a ticket from bin 0 (`ds_add_rtn_u32`) and add 1 to bin 1
/// (`ds_add_u32`) each round, 2 rounds in lanes 0..31 and 5 in lanes 32..63 (the halves are
/// the two host waves), one IR block from the loop's head to its per-lane exit (as
/// `CS_SortRayTiles`' counting loop is: its back edge's block holds no LDS access). After a
/// barrier every lane reads both bins. Out: dword t the lane's last ticket (-1 for lanes that
/// skip the loop), dword 64 + t both bins packed (bin 0 | bin 1 << 16).
fn ticket_loop() -> NativeProgram {
    let mut words = vec![
        0x3402_0082, // v_lshlrev_b32 v1, 2, v0
        0x7E04_0280, // v_mov_b32 v2, 0: bin 0's byte offset
        0x7E14_0284, // v_mov_b32 v10, 4: bin 1's byte offset
        0x7E12_02C1, // v_mov_b32 v9, -1: for the lanes that skip the loop
        0xD834_0000,
        0x0000_0201, // ds_write_b32 v1, v2: LDS cleared before the barrier
        0xBF8C_C07F, // s_waitcnt lgkmcnt(0)
        0xBF8A_0000, // s_barrier
        0x2C0C_0085, // v_lshrrev_b32 v6, 5, v0: 0 (lanes 0..31) or 1 (lanes 32..63)
        0x340E_0C81, // v_lshlrev_b32 v7, 1, v6
        0x4A0C_0F06, // v_add_nc_u32 v6, v6, v7: 0 or 3
        0x4A0C_0C82, // v_add_nc_u32 v6, 2, v6: 2 rounds or 5
        0xBE8E_047E, // s_mov_b64 s[14:15], exec
        0x7DA8_0000, // v_cmpx_gt_u32 exec, s0, v0: lanes below s0
    ];
    let skip = words.len();
    words.push(0); // s_cbranch_execz past the loop (below)
    words.extend_from_slice(&[
        0x7E0A_0280, // v_mov_b32 v5, 0
        0x7E10_0281, // v_mov_b32 v8, 1
    ]);
    let head = words.len();
    words.extend_from_slice(&[
        0xD880_0000,
        0x0900_0802, // ds_add_rtn_u32 v9, v2, v8
        0xBF8C_C07F, // s_waitcnt lgkmcnt(0)
        0xD800_0000,
        0x0000_080A, // ds_add_u32 v10, v8
        0x4A0A_0A81, // v_add_nc_u32 v5, 1, v5
        0x7DA8_0B06, // v_cmpx_gt_u32 exec, v6, v5
    ]);
    let back = -((words.len() + 1 - head) as i16) as u16 as u32;
    words.push(0xBF89_0000 | back); // s_cbranch_execnz head
    let after = words.len();
    words[skip] = 0xBF88_0000 | ((after - (skip + 1)) as u16 as u32);
    words.extend_from_slice(&[
        0xBEFE_040E, // s_mov_b64 exec, s[14:15]
        0xBF8A_0000, // s_barrier
        0xD8D8_0000,
        0x0300_0002, // ds_read_b32 v3, v2
        0xD8D8_0000,
        0x0400_000A, // ds_read_b32 v4, v10
        0xBF8C_C07F, // s_waitcnt lgkmcnt(0)
        0x3408_0890, // v_lshlrev_b32 v4, 16, v4
        0x3806_0903, // v_or_b32 v3, v3, v4
        0xE070_1000,
        0x8002_0901, // buffer_store_dword v9, v1, s[8:11], 0 offen
        0xE070_1100,
        0x8002_0301, // buffer_store_dword v3, v1, s[8:11], 0 offen offset:256
    ]);
    let mut native = native_of(&words, true, 64);
    if let StageIo::Cs(cs) = &mut native.io {
        cs.rsrc2 |= 1 << 15; // 512 bytes of LDS
    }
    native
}

/// With `VICTORY_LDS_LOOP_ATOMICS=1` the loop's two atomics get a fence where the halves met
/// (and only they), the program stays in waves of 32 and validates, and on the card every
/// round of both halves is counted before any lane reads the bins: the console's sums, and
/// the tickets one each (the console gives no order among the lanes of an atomic,
/// so only the set is checked). Without the switch the meetings stay as they were;
/// what the card gives then is reported, not checked (the halves' barriers do not pair up:
/// the bug this fixes).
#[test]
fn a_loop_of_lds_atomics_counts_every_round_of_both_halves_with_fences() {
    let native = ticket_loop();
    let (wave_off, off, fences_off) = lowered(&native, (false, false));
    let (wave_on, on, fences_on) = lowered(&native, (false, true));
    assert_eq!(wave_off, Some(32), "the loop of atomics takes waves of 32 as before");
    assert_eq!(wave_on, Some(32));
    assert_eq!(fences_off, 0, "switch off: no fence in place of a meeting");
    assert_eq!(fences_on, 2, "switch on: the loop's ds_add_rtn and ds_add get fences");
    assert_ne!(off.dxil, on.dxil);
    // (the bounds switch alone leaves the meetings alone)
    let (_, _, fences_bounds) = lowered(&native, (true, false));
    assert_eq!(fences_bounds, 0);
    for s0 in [64u32, 48, 33, 32, 31, 1, 0] {
        let total: u32 = (0..s0).map(|t| if t < 32 { 2 } else { 5 }).sum();
        let packed = total | total << 16;
        for run in 0..4 {
            for (label, got) in ran(&on, s0, 128) {
                for t in 0..64usize {
                    assert_eq!(got[64 + t], packed, "{label}, s0={s0}, run {run}, lane {t}: bins");
                    if t as u32 >= s0 {
                        assert_eq!(got[t], u32::MAX, "{label}, s0={s0}: lane {t} skipped the loop");
                    } else {
                        assert!(got[t] < total, "{label}, s0={s0}: lane {t}'s ticket {} of {total}", got[t]);
                    }
                }
                let mut tickets = got[..s0 as usize].to_vec();
                tickets.sort_unstable();
                tickets.dedup();
                assert_eq!(tickets.len(), s0 as usize, "{label}, s0={s0}, run {run}: a ticket twice");
            }
        }
        for (label, got) in ran(&off, s0, 128) {
            let wrong = (0..64).filter(|&t| got[64 + t] != packed).count();
            eprintln!("switch off, {label}, s0={s0}: {wrong} of 64 lanes read other bins than {packed:#x}");
        }
    }
}

/// 32 threads of a wave32 console program with 512 bytes of LDS (128 dwords): thread t writes
/// t + 1 at dword 8t, and after a barrier reads it and adds 1 with `ds_add_rtn_u32`. Out: dword
/// t what it read, dword 32 + t what the atomic gave back.
fn past_the_end() -> NativeProgram {
    let words = [
        0x3402_0085, // v_lshlrev_b32 v1, 5, v0: byte 32t = dword 8t
        0x4A04_0081, // v_add_nc_u32 v2, 1, v0
        0xD834_0000,
        0x0000_0201, // ds_write_b32 v1, v2
        0xBF8C_C07F, // s_waitcnt lgkmcnt(0)
        0xBF8A_0000, // s_barrier
        0xD8D8_0000,
        0x0300_0001, // ds_read_b32 v3, v1
        0xBF8C_C07F, // s_waitcnt lgkmcnt(0)
        0x7E08_0281, // v_mov_b32 v4, 1
        0xD880_0000,
        0x0500_0401, // ds_add_rtn_u32 v5, v1, v4
        0xBF8C_C07F, // s_waitcnt lgkmcnt(0)
        0x340C_0082, // v_lshlrev_b32 v6, 2, v0
        0xE070_1000,
        0x8002_0306, // buffer_store_dword v3, v6, s[8:11], 0 offen
        0xE070_1080,
        0x8002_0506, // buffer_store_dword v5, v6, s[8:11], 0 offen offset:128
    ];
    let mut native = native_of(&words, false, 32);
    if let StageIo::Cs(cs) = &mut native.io {
        cs.rsrc2 |= 1 << 15; // 512 bytes of LDS
    }
    native
}

/// With `VICTORY_LDS_BOUNDS=1` an LDS access past the program's own dwords is the console's:
/// a read gives 0, a write and an atomic do nothing and the atomic gives 0 back. Threads 0..15
/// stay inside (dword 8t < 128) and see their own value; 16..31 are outside. The loop switch
/// alone leaves every access as it was (no bounds: the same module as with both off).
#[test]
fn lds_accesses_past_the_programs_own_memory_read_0_and_write_nothing() {
    let native = past_the_end();
    let (_, off, _) = lowered(&native, (false, false));
    let (_, looped, _) = lowered(&native, (false, true));
    let (_, on, _) = lowered(&native, (true, false));
    assert_eq!(off.dxil, looped.dxil, "no meeting in a single host wave: the loop switch changes nothing");
    assert_ne!(off.dxil, on.dxil);
    for run in 0..4 {
        for (label, got) in ran(&on, 0, 64) {
            for t in 0..32usize {
                let want = if t < 16 { t as u32 + 1 } else { 0 };
                assert_eq!(got[t], want, "{label}, run {run}: thread {t}'s read");
                assert_eq!(got[32 + t], want, "{label}, run {run}: thread {t}'s atomic");
            }
        }
    }
}

/// The scope the shader cache keys on the switches ([`lower::lds_switch_scope`]): compute or
/// mesh programs with shared memory of their own, and for the loop switch alone only console
/// wave64 groups over 32 threads on a 32-lane host. Nothing while both are off.
#[test]
fn only_programs_with_shared_memory_are_keyed_on_the_switches() {
    let scope = |native: &NativeProgram, switches: (bool, bool)| scope_with(native, switches, lower::LdsOnly::All);
    let looped = ticket_loop();
    let small = past_the_end();
    let none = native_of(&[], true, 64);
    for n in [&looped, &small, &none] {
        assert!(!scope(n, (false, false)));
    }
    assert!(scope(&looped, (true, false)) && scope(&looped, (false, true)) && scope(&looped, (true, true)));
    assert!(scope(&small, (true, false)));
    assert!(!scope(&small, (false, true)), "a wave32 group of 32: no meetings to change");
    assert!(!scope(&none, (true, true)), "no shared memory");
    // The exempt face programs, by the name `with_program` gives the translation.
    assert!(!super::with_program("38a65783327c30b6", || scope(&small, (true, false))));
    assert!(super::with_program("38a65783327c30b6", || scope(&looped, (true, true))));
}

/// [`lower::lds_switch_scope`] on a 32-lane host with the switches `(bounds, looped)` and
/// `VICTORY_LDS_ONLY` as `only`, for the program on this thread ([`super::with_program`]).
fn scope_with(native: &NativeProgram, switches: (bool, bool), only: lower::LdsOnly) -> bool {
    let wave = lower::TEST_HOST_WAVE.replace(Some(32));
    let was = lower::TEST_LDS_SWITCHES.replace(Some(switches));
    let was_only = lower::TEST_LDS_ONLY.replace(Some(only));
    let r = lower::lds_switch_scope(native);
    lower::TEST_LDS_ONLY.set(was_only);
    lower::TEST_LDS_SWITCHES.set(was);
    lower::TEST_HOST_WAVE.set(wave);
    r
}

// `VICTORY_LDS_ONLY`, the programs the two switches apply to.

/// The cloud pass's ray-tile sort, the default list's one program.
const SORT: &str = "a1bf269d5b19f025";
/// The alpha cascade shadow pass (`CS_ShadowRenderTiledCascadesAlpha...`), a program the bounds
/// change when they apply to every program.
const CASCADE: &str = "f133e35efed2a48a";

/// Unset: the default list (the sort alone); `all`/`*` every program; otherwise hashes or
/// prefixes, comma separated, spaces and case ignored, `0`/`none`/empty for no program.
#[test]
fn the_lds_only_list_parses_to_hashes_all_or_none() {
    use lower::LdsOnly;
    assert_eq!(LdsOnly::parse(None), LdsOnly::List(vec![SORT.to_owned()]));
    assert_eq!(lower::LDS_ONLY_DEFAULT, [SORT]);
    for all in ["all", "ALL", " all ", "*"] {
        assert_eq!(LdsOnly::parse(Some(all)), LdsOnly::All, "{all:?}");
    }
    assert_eq!(
        LdsOnly::parse(Some(" A1BF269D5B19F025 , f133e35e,, ")),
        LdsOnly::List(vec![SORT.to_owned(), "f133e35e".to_owned()])
    );
    for none in ["", "0", "none", " , "] {
        assert_eq!(LdsOnly::parse(Some(none)), LdsOnly::List(Vec::new()), "{none:?}");
    }
    let list = LdsOnly::parse(Some("a1bf269d,f133e35efed2a48a"));
    assert!(list.takes(SORT), "a prefix names the program");
    assert!(list.takes(CASCADE));
    assert!(!list.takes("38a65783327c30b6"));
    assert!(!list.takes(""), "a translation with no program name is on no list");
    assert!(LdsOnly::All.takes("") && LdsOnly::All.takes(CASCADE));
    assert!(!LdsOnly::parse(Some("none")).takes(SORT));
    // the cache key spells the list out
    assert_eq!(LdsOnly::parse(None).key(), SORT);
    assert_eq!(LdsOnly::All.key(), "*");
    assert_eq!(list.key(), "a1bf269d,f133e35efed2a48a");
    assert_ne!(LdsOnly::parse(Some("f133e35e")).key(), LdsOnly::parse(None).key());
}

/// The default list keeps the switches to the sort: another program with the same loop of
/// atomics and the same accesses past its memory is emitted byte for byte as with both
/// switches off, and is not in the shader cache's scope (so it keeps its key); the sort itself
/// gets the fences and the bounds as with `all`.
#[test]
fn a_program_not_on_the_list_is_emitted_as_with_the_switches_off() {
    use lower::LdsOnly;
    let default = || LdsOnly::parse(None);
    for (native, name) in [(ticket_loop(), "loop"), (past_the_end(), "past the end")] {
        let (_, off, _) = lowered_for(&native, (false, false), LdsOnly::All, CASCADE);
        for switches in [(true, false), (false, true), (true, true)] {
            let (_, other, fences) = lowered_for(&native, switches, default(), CASCADE);
            assert_eq!(other.dxil, off.dxil, "{name}, {switches:?}: a program off the list is the switch-off module");
            assert_eq!(fences, 0, "{name}, {switches:?}");
            let (_, unnamed, _) = lowered_for(&native, switches, default(), "");
            assert_eq!(unnamed.dxil, off.dxil, "{name}, {switches:?}: no program name, on no list");
            let (_, none, _) = lowered_for(&native, switches, LdsOnly::parse(Some("0")), SORT);
            assert_eq!(none.dxil, off.dxil, "{name}, {switches:?}: an empty list");
            let (_, sort, sort_fences) = lowered_for(&native, switches, default(), SORT);
            let (_, all, all_fences) = lowered_for(&native, switches, LdsOnly::All, CASCADE);
            assert_eq!(sort.dxil, all.dxil, "{name}, {switches:?}: the listed program as with `all`");
            assert_eq!(sort_fences, all_fences);
            assert!(!super::with_program(CASCADE, || scope_with(&native, switches, default())), "{name}: not keyed");
            assert!(super::with_program(CASCADE, || scope_with(&native, switches, LdsOnly::All)) || switches == (false, true));
        }
        // the switches do change both programs when they apply (else the checks above prove nothing)
        let (_, bounds_all, _) = lowered_for(&native, (true, true), LdsOnly::All, CASCADE);
        assert_ne!(bounds_all.dxil, off.dxil, "{name}: the switches change it under `all`");
        assert!(super::with_program(SORT, || scope_with(&native, (true, false), default())));
    }
    // the loop alone under the loop switch: fences for the sort, none for the cascade pass
    let looped = ticket_loop();
    assert_eq!(lowered_for(&looped, (false, true), default(), SORT).2, 2);
    assert_eq!(lowered_for(&looped, (false, true), default(), CASCADE).2, 0);
    assert!(super::with_program(SORT, || scope_with(&looped, (false, true), default())));
    // the face exemption still holds for a listed face program
    let face = "38a65783327c30b6";
    let small = past_the_end();
    let (_, off, _) = lowered_for(&small, (false, false), LdsOnly::All, face);
    let (_, listed_face, _) = lowered_for(&small, (true, false), LdsOnly::parse(Some(face)), face);
    assert_eq!(listed_face.dxil, off.dxil, "a face program keeps its exemption from the bounds");
    assert!(!super::with_program(face, || scope_with(&small, (true, false), LdsOnly::All)));
}
