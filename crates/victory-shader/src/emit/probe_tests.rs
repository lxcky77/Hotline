//! Not a test of the translator: what the host's compiler makes of DXIL.
//! `VICTORY_PROBE=<folder>` and `--ignored probe`: each `.dxil` there (a
//! compute program with a constant buffer `b0` of four dwords and a raw
//! buffer, slot 0 of the view heap) is run on the card. `sem*` programs are
//! given the bits of 0.0, infinity, -0.0 and a NaN and what they store is
//! printed; of the others the time is (several runs of 4096 groups).

use super::HostShader;
use super::host::{Dispatch, Host, Root, View};
use crate::native::{HwStage, RootType};

#[test]
#[ignore = "a tool: VICTORY_PROBE=<folder>"]
fn probe() {
    let Some(folder) = std::env::var_os("VICTORY_PROBE") else { return };
    let host = Host::new(false).expect("a card");
    let mut files: Vec<_> = std::fs::read_dir(folder)
        .expect("the folder")
        .filter_map(|e| Some(e.ok()?.path()))
        .filter(|p| p.extension().is_some_and(|e| e == "dxil"))
        .collect();
    files.sort();
    for file in files {
        let name = file.file_stem().unwrap_or_default().to_string_lossy().into_owned();
        let shader = HostShader {
            ray_queries: Default::default(),
            stage: HwStage::Cs,
            dxil: std::fs::read(&file).expect("the file"),
            user_data: (0..4)
                .map(|n| super::UserData { index: n, slot: 0, root: RootType::Constants, dword: n })
                .collect(),
            samplers: Vec::new(),
            static_samplers: Vec::new(),
            root_cbvs: Vec::new(),
            root_srvs: Vec::new(),
            root_uavs: Vec::new(),
            root_indexed_views: Vec::new(),
            split_console_group: false,
        };
        let (root, pso) = match host.compute_pipeline(&shader) {
            Ok(made) => made,
            Err(e) => {
                println!("{name}: {e}");
                continue;
            }
        };
        let run = |constants: [u32; 4], groups: u32| {
            let began = std::time::Instant::now();
            let out = host
                .dispatch(
                    &root,
                    &pso,
                    &Dispatch {
                        roots: vec![(0, Root::Constants(constants.to_vec()))],
                        views: &[View::RawUav(64)],
                        samplers: &[],
                        groups: [groups, 1, 1],
                    },
                )
                .expect("a dispatch");
            (out[0].clone(), began.elapsed().as_secs_f64() * 1e3)
        };
        if name.starts_with("sem") {
            let (out, _) = run([0, 0x7F80_0000, 0x8000_0000, 0x7FC0_0000], 1);
            for (n, x) in out.iter().enumerate().take(40) {
                println!("{name} {n:>2}: {x:08x} {}", f32::from_bits(*x));
            }
            continue;
        }
        let constants = [0.37f32.to_bits(), 0.11f32.to_bits(), 16384, 0];
        run(constants, 64);
        let mut times: Vec<f64> = (0..9).map(|_| run(constants, 4096).1).collect();
        times.sort_by(f64::total_cmp);
        println!("{name}: {:.2} ms (least {:.2})", times[times.len() / 2], times[0]);
    }
}

/// A tool: `VICTORY_DISASM=<container>` prints the console program's code in SP3 text.
#[test]
#[ignore = "a tool: VICTORY_DISASM=<container>"]
fn disasm() {
    let Some(file) = std::env::var_os("VICTORY_DISASM") else { return };
    let bytes = std::fs::read(file).expect("the file");
    let c = crate::dxbc::Container::parse(&bytes).expect("a container");
    let dxil = c
        .part(crate::dxbc::FourCC::DXIL)
        .or(c.part(crate::dxbc::FourCC::ACCC))
        .expect("a DXIL part");
    for p in crate::native_programs(dxil.data).expect("programs") {
        let fnv = p.code.iter().fold(0xcbf2_9ce4_8422_2325_u64, |h, &b| (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3));
        println!("; digest {:02x?} code {} bytes fnv1a {fnv:#018x}", c.digest, p.code.len());
        println!("; stage {:?} wave64 {} vgprs {} io {:?}", p.stage, p.wave64, p.vgprs, p.io);
        for i in crate::gfx10::decode(&p.code).expect("code") {
            println!("{:5x}: {}", i.offset, i.text(p.wave64));
        }
    }
    if let Some(out) = std::env::var_os("VICTORY_DISASM_OUT") {
        let paired = std::env::var("VICTORY_DISASM_PAIRED").is_ok_and(|v| v == "1");
        super::set_host_max_wave(32);
        let shader = super::with_wave_pairs_of((paired, paired), || super::translate(&bytes))
            .expect("a translation");
        std::fs::write(out, &shader.dxil).expect("written");
    }
}

/// A tool: `VICTORY_REFUSED=<folder>` translates each `.cdxil` there as the
/// game does (host waves of 32), writes the `.dxil` beside it, runs the
/// DXIL validator and makes the compute pipeline (with `VICTORY_D3D12_DEBUG`
/// the debug layer's reason comes with a refusal).
#[test]
#[ignore = "a tool: VICTORY_REFUSED=<folder>"]
fn refused() {
    let Some(folder) = std::env::var_os("VICTORY_REFUSED") else { return };
    super::set_host_max_wave(32);
    let host = Host::new(false).expect("a card");
    let mut files: Vec<_> = std::fs::read_dir(folder)
        .expect("the folder")
        .filter_map(|e| Some(e.ok()?.path()))
        .filter(|p| p.extension().is_some_and(|e| e == "cdxil"))
        .collect();
    files.sort();
    // `*.hlsl.dxil` (compiled with an embedded root signature): made as they are
    let folder = files.first().and_then(|f| f.parent()).map(std::path::Path::to_path_buf);
    let mut compiled: Vec<_> = folder
        .and_then(|f| std::fs::read_dir(f).ok())
        .into_iter()
        .flatten()
        .filter_map(|e| Some(e.ok()?.path()))
        .filter(|p| p.to_string_lossy().ends_with(".hlsl.dxil"))
        .collect();
    compiled.sort();
    for file in compiled {
        let bytes = std::fs::read(&file).expect("the file");
        // SAFETY: the blob is a DXIL container with a root signature part.
        let root: Result<windows::Win32::Graphics::Direct3D12::ID3D12RootSignature, _> =
            unsafe { host.device.CreateRootSignature(0, &bytes) };
        let made = root
            .map_err(|e| e.to_string())
            .and_then(|root| host.compute_pipeline_with(&root, &bytes).map(|_| ()));
        println!("{}: {made:?}", file.file_name().unwrap_or_default().to_string_lossy());
    }
    for file in files {
        let name = file.file_stem().unwrap_or_default().to_string_lossy().into_owned();
        let bytes = std::fs::read(&file).expect("the file");
        let pairs = super::wave_pairs_only(&name);
        let shader = match super::with_wave_pairs_of(pairs, || super::with_wave_wide(super::wave_wide_only(&name), || super::translate(&bytes))) {
            Ok(s) => s,
            Err(e) => {
                println!("{name}: no translation: {e}");
                continue;
            }
        };
        std::fs::write(file.with_extension("dxil"), &shader.dxil).expect("written");
        let valid = super::validator::Validator::load(super::validator::Validator::default_path().as_deref())
            .and_then(|mut v| v.validate(&mut shader.dxil.clone()));
        println!("{name}: {} bytes, validator: {valid:?}", shader.dxil.len());
        match host.compute_pipeline(&shader) {
            Ok(_) => println!("{name}: pipeline made"),
            Err(e) => println!("{name}: pipeline refused: {e}"),
        }
    }
}
