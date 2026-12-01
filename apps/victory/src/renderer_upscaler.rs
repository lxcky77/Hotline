//! The title's FidelityFX upscaler path (renderer 7) patched in, so that DLSS
//! can take its upscale dispatches over
//! (`victory_hle::modules::fidelityfx`). On Series X the stock title picks
//! its own temporal pass (renderer 6) instead and never loads its upscaler,
//! so neither DLSS Super Resolution nor Frame Generation sees an upscaling.
//! The retail image is patched before it is mapped; every place is checked
//! against the stock bytes first, another build is refused, not patched.
//!
//! Ported from DexNom's fork (DexNom/VIctory,
//! `apps/victory/src/native_1440p.rs`, GPL-3.0-or-later): its upscaler path
//! part only, not its 1440p output.

use anyhow::{Context, Result, ensure};
use victory_hle::streamline::Mode;
use victory_loader::PreparedImage;

const RETAIL_BUILD: &str = "b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93";
/// The title's renderer selection: `mov eax, 6; cmovne eax, ecx` (its own
/// temporal pass, or on Series S the FidelityFX path, 7).
const RENDERER_SELECTION: u32 = 0x007e_9421;
const STOCK_RENDERER_SELECTION: &str = "f0633abf37df17124108b1e37be64645bd4b2412b0524c2f89334f22bd948464";
/// The FidelityFX path's render size: the console check's result (Series S)
/// is noted as the FidelityFX quality mode and picks the scaled branch
/// (`movzx eax, al; mov [r14+0x90], eax; test al, al; jne`), whose scale
/// multiplies the output size.
const UPSCALER_SIZING: u32 = 0x028e_f69a;
const STOCK_UPSCALER_SIZING: &str = "2ae2ac102d12ca003cb218413ef018e4dba68fc2003654a30c1743e13a820ffd";
/// The native branch's load of 1.0, and the scaled branch's of the scale.
const NATIVE_LOAD: u32 = 0x028e_f6a8;
const STOCK_NATIVE_LOAD: &str = "2579c24601d173b086a8136edf54ffd82720e6bf186f9139274bb09a45ddadf5";
const SCALED_LOAD: u32 = 0x028e_f6b2;
const STOCK_SCALED_LOAD: &str = "e218882c95d2e16163a409d55b3451519414eb87c4d6220785dc09852d4e14f4";
/// The scale the scaled branch loads (shared with other code: not written).
const UPSCALER_SCALE: u32 = 0x0615_d95c;
/// The scene scale of the title's own temporal pass.
const TEMPORAL_SCALE: u32 = 0x028f_1e7e;
const STOCK_SCALE: f32 = 2.0 / 3.0;
/// `mov eax, 7; nop; nop; nop`: renderer 7 every time it is asked.
const RENDERER_7: [u8; 8] = [0xb8, 7, 0, 0, 0, 0x90, 0x90, 0x90];

/// Whether `bytes` are the stock ones whose BLAKE3 hash (hex) is `hash`.
/// The stock bytes of each place patched are kept as their hash only.
fn same(bytes: &[u8], hash: &str) -> bool {
    blake3::hash(bytes).to_hex().as_str() == hash
}

/// `mov eax, mode; mov [r14+0x90], eax; jmp scaled`.
fn sizing_patch(mode: Mode) -> [u8; 14] {
    [0xb8, mode.ffx_mode(), 0, 0, 0, 0x41, 0x89, 0x86, 0x90, 0, 0, 0, 0xeb, 0x0a]
}

/// Our scale's place, the operand of the native branch's load (the sizing
/// patch's jump leaves that branch unreached), and the scaled load's
/// displacement to it. None where the stock scale is `mode`'s already.
fn scale_literal(mode: Mode) -> Option<(u32, i32)> {
    let literal = NATIVE_LOAD + 4;
    (mode != Mode::Quality).then_some((literal, literal as i32 - (SCALED_LOAD as i32 + 8)))
}

/// Makes the title render through its FidelityFX upscaler path (renderer 7,
/// as Series S does) with the scene at `mode`'s scale of the output. The
/// temporal scene scale is set to the same scale, as the stock Series X image
/// pairs them (2/3 each). Nothing is written if any place differs.
pub(super) fn prepare_upscaler(image: &mut PreparedImage, mode: Mode) -> Result<()> {
    ensure!(
        image.original_hash.to_hex().as_str() == RETAIL_BUILD,
        "the upscaler path is only known for the retail build {RETAIL_BUILD}"
    );
    ensure!(same(field::<8>(image, RENDERER_SELECTION)?, STOCK_RENDERER_SELECTION), "unexpected renderer selection");
    ensure!(same(field::<14>(image, UPSCALER_SIZING)?, STOCK_UPSCALER_SIZING), "unexpected upscaler render size selection");
    ensure!(same(field::<10>(image, NATIVE_LOAD)?, STOCK_NATIVE_LOAD), "unexpected upscaler native scale load");
    ensure!(same(field::<8>(image, SCALED_LOAD)?, STOCK_SCALED_LOAD), "unexpected upscaler scaled load");
    ensure!(*field::<4>(image, UPSCALER_SCALE)? == STOCK_SCALE.to_le_bytes(), "unexpected upscaler scale");
    ensure!(*field::<4>(image, TEMPORAL_SCALE)? == STOCK_SCALE.to_le_bytes(), "unexpected temporal scene scale");

    *field::<8>(image, RENDERER_SELECTION)? = RENDERER_7;
    *field::<14>(image, UPSCALER_SIZING)? = sizing_patch(mode);
    if let Some((literal, displacement)) = scale_literal(mode) {
        *field::<4>(image, literal)? = mode.scale().to_le_bytes();
        *field::<4>(image, SCALED_LOAD + 4)? = displacement.to_le_bytes();
    }
    *field::<4>(image, TEMPORAL_SCALE)? = mode.scale().to_le_bytes();
    Ok(())
}

fn field<const N: usize>(image: &mut PreparedImage, rva: u32) -> Result<&mut [u8; N]> {
    let offset = image.info.rva_to_file_offset(rva).context("upscaler field missing")? as usize;
    image
        .bytes
        .get_mut(offset..offset + N)
        .context("incomplete upscaler field")?
        .try_into()
        .context("invalid upscaler field length")
}

#[cfg(test)]
mod tests {
    use super::*;

    const MODES: [Mode; 5] = [Mode::Dlaa, Mode::Quality, Mode::Balanced, Mode::Performance, Mode::UltraPerformance];

    #[test]
    fn stock_bytes_are_known_by_their_hash() {
        // Bytes of the test's own: no stock ones are kept, here either.
        let bytes = [1, 2, 3, 4, 5, 6, 7, 8];
        let hash = blake3::hash(&bytes).to_hex();
        assert!(same(&bytes, hash.as_str()));
        assert!(!same(&[1, 2, 3, 4, 5, 6, 7, 9], hash.as_str()));
        assert!(!same(&bytes[..7], hash.as_str()));
        // A hash `same` could never match would refuse the retail build too.
        for hash in [STOCK_RENDERER_SELECTION, STOCK_UPSCALER_SIZING, STOCK_NATIVE_LOAD, STOCK_SCALED_LOAD] {
            assert_eq!(blake3::Hash::from_hex(hash).unwrap().to_hex().as_str(), hash);
        }
        // What is written is not taken for stock.
        assert!(!same(&RENDERER_7, STOCK_RENDERER_SELECTION));
        for mode in MODES {
            assert!(!same(&sizing_patch(mode), STOCK_UPSCALER_SIZING));
        }
    }

    #[test]
    fn the_sizing_patch_notes_the_mode_and_jumps_to_the_scaled_load() {
        for mode in MODES {
            let patch = sizing_patch(mode);
            assert_eq!(patch[..5], [0xb8, mode.ffx_mode(), 0, 0, 0]);
            assert_eq!(patch[5..12], [0x41, 0x89, 0x86, 0x90, 0, 0, 0]);
            assert_eq!(patch[12], 0xeb);
            assert_eq!(UPSCALER_SIZING + patch.len() as u32 + u32::from(patch[13]), SCALED_LOAD);
        }
    }

    #[test]
    fn the_scale_literal_is_in_the_unreached_native_load() {
        for mode in MODES {
            let Some((literal, displacement)) = scale_literal(mode) else {
                assert_eq!(mode, Mode::Quality);
                assert_eq!(mode.scale(), STOCK_SCALE);
                continue;
            };
            assert!(literal >= NATIVE_LOAD && literal + 4 <= NATIVE_LOAD + 10);
            assert_eq!((SCALED_LOAD + 8).wrapping_add_signed(displacement), literal);
        }
    }

    /// Any image that is not the retail build (this test's own executable)
    /// is refused and left as it was, also when it claims to be that build.
    #[test]
    fn another_build_is_refused_unchanged() {
        let bytes = std::fs::read(std::env::current_exe().unwrap()).unwrap();
        let mut image = victory_loader::prepare(&bytes).unwrap();
        let stock = image.bytes.clone();
        for mode in MODES {
            let error = prepare_upscaler(&mut image, mode).unwrap_err();
            assert!(error.to_string().contains("retail build"), "{error:#}");
        }
        image.original_hash = blake3::Hash::from_hex(RETAIL_BUILD).unwrap();
        for mode in MODES {
            assert!(prepare_upscaler(&mut image, mode).is_err());
        }
        assert!(image.bytes == stock);
    }

    /// With the retail executable named by `VICTORY_DISPLAY_PROFILE_TEST_IMAGE`
    /// (not part of the repository): renderer 7 at each scale, a second patch
    /// refused; without it, nothing is checked.
    #[test]
    fn patches_the_upscaler_path() {
        let Some(path) = std::env::var_os("VICTORY_DISPLAY_PROFILE_TEST_IMAGE") else {
            return;
        };
        let bytes = std::fs::read(path).unwrap();
        for mode in MODES {
            let mut image = victory_loader::prepare(&bytes).unwrap();
            prepare_upscaler(&mut image, mode).unwrap();
            assert_eq!(*field::<8>(&mut image, RENDERER_SELECTION).unwrap(), RENDERER_7);
            assert_eq!(*field::<14>(&mut image, UPSCALER_SIZING).unwrap(), sizing_patch(mode));
            let displacement = i32::from_le_bytes(*field::<4>(&mut image, SCALED_LOAD + 4).unwrap());
            let loaded = (SCALED_LOAD + 8).wrapping_add_signed(displacement);
            assert_eq!(f32::from_le_bytes(*field::<4>(&mut image, loaded).unwrap()), mode.scale());
            assert_eq!(f32::from_le_bytes(*field::<4>(&mut image, TEMPORAL_SCALE).unwrap()), mode.scale());
            // The shared constant stays as it was.
            assert_eq!(*field::<4>(&mut image, UPSCALER_SCALE).unwrap(), STOCK_SCALE.to_le_bytes());
            assert!(prepare_upscaler(&mut image, mode).is_err());
        }
    }
}
