# Changes

All notable changes to **Hotline** are documented here. See [CREDITS.md](CREDITS.md)
for full upstream project heritage and contributor acknowledgements.

## v0.1.0-dev.1 — Phase 1 Flagship Tuning, Series X DLSS & Experimental DXR 1.1 HWRT (2026-12-01)

### Headline Summary
First measured Phase 1 development pre-release for **Hotline**, promoting 100% crash-free, multi-run proven **RTX 4090 + i9-13900K** engine and DLSS wins into the flagship and 24 GB NVIDIA presets. Delivers true Series X **DLSS Super Resolution (Transformer Preset K)** via the renderer-7 upscaler path, cuts shared non-local memory usage by **3.0–3.7 GB** with placed ReBAR `GPU_UPLOAD` heaps and write-watch card-skip, adds the **Hotline Neon** in-frame F8 menu / F6 HUD and unified switch registry, and ships experimental opt-in **Native DXR 1.1 Hardware Ray Tracing** (`VICTORY_HW_RT=1`) alongside key boot and stability fixes.

### Measured Performance
> Measured on **NVIDIA GeForce RTX 4090 (24 GB, ReBAR ON) + Intel Core i9-13900K (8P+16E) + 64 GB DDR5-6000**, Windows 11 build 26300, NVIDIA Driver 621.14, Streamline 2.14.16. Full per-arm data and methodology: [docs/BENCHMARKS-RTX4090.md](docs/BENCHMARKS-RTX4090.md) and [docs/HOW-WE-MEASURE.md](docs/HOW-WE-MEASURE.md). Non-flagship hardware tiers remain marked `# status: untested` in `play-hotline/presets/` pending community verification.

| Scene / Mode | Baseline (`ms/frame`) | Measured (`ms/frame`) | `ms / 1k draws` | Highlights & Visual Check |
|---|---:|---:|---:|---|
| Series X + RT ON — Warm Control vs Wave 1 (`Arm A2 -> B`) | `55.15 ms` (`18.15 fps`) | `58.2 ms` (`17.2 fps` / `18.3 p90`) | `37.07 -> 40.60 ms` | Shared non-local RAM `10.8 -> 7.4–8.0 GB` (`-3.0 to -3.7 GB`), working set `29.4 -> 25.4–27.1 GB`, page faults `-72%` vs cold control (`10.9 fps` / `92.0 ms`, `52.5M` faults); `0` crashes, Pass |
| Series X + RT ON — Promoted Default: Wave 1 + DLSS Quality Preset K (`Arm D2`) | `55.15 ms` (`18.15 fps`) | **`50.0 ms`** (**`20.0 fps`** / **`21.9 p90`**) | **`31.06 ms`** (`-16.2%` vs warm control, `-23.5%` vs Wave 1 TAA) | GPU `27.35 -> 22.6 ms`, `+16.3%` FPS over Wave 1 TAA, `1,404` DLSS upscalings @ `1.06 ms` GPU, `0` crashes across 75 s + 65 s runs, Pass |
| Series X + RT ON — Native DXR 1.1 HWRT *(Experimental Opt-In `VICTORY_HW_RT=1`, Arms C & V3)* | `55.15 ms` (`18.15 fps`) | **`42.05–42.6 ms`** (**`23.5–23.8 fps`** / **`25.6 p90`**) | **`27.84–28.13 ms`** | GPU **`17.7–19.0 ms`** (`-35%` GPU time), `483 MB` BLAS VRAM, lossless 4K visual parity; kept **opt-in OFF** (see Known Issues) |
| Series X Raster — Wave 1 Control vs `VICTORY_WC_NO_BACK=2` *(Opt-In, Arms E1 -> E2)* | `34.8 ms` (`28.7 fps`) | **`29.4 ms`** (**`34.0 fps`** / **`36.7 p90`**) | `22.67 -> 19.61 ms` | GPU `13.0 -> 8.9 ms`, copy-back `13.3 -> 3.8 ms` (`-71.4%`), **`+18.5%` FPS**, `0` crashes, Pass |

### Highlights
- **Promoted Phase 1 Presets (`play-hotline/presets/`):**
  - `rtx4090-13900k.txt` promoted to `# status: tested` with ONLY 100% crash-free, multi-run proven wins (`VICTORY_OWN_CPUS=hybrid`, `VICTORY_SKIP_VIEW_ASK=1`, `VICTORY_CARD_BUFFER_HEAPS=1`, `VICTORY_TITLE_BUFFER_HEAPS=1`, `VICTORY_WINDOWS_BAR_MB=3072`, `VICTORY_BAR_BUFFER_HEAPS=1`, `VICTORY_WATCH_SKIP_CARD=1`, `VICTORY_DLSS=1`, `VICTORY_DLSS_MODE=quality`, `VICTORY_DLSS_PRESET=auto`, `VICTORY_FRAMEGEN_SNAPSHOT=1`, `VICTORY_FRAMEGEN_REARM=90`).
  - `nvidia-24gb.txt` updated with the GPU-generic 24 GB NVIDIA proven wins while preserving `VICTORY_OWN_CPUS=auto` for non-hybrid Intel and AMD multi-CCD systems (kept `# status: untested` until verified on non-flagship 24 GB rigs).
  - Hard RT safety invariant preserved: no preset sets `VICTORY_LATE_WAIT_LISTS` or `VICTORY_UNIFIED_BACK`.
- **True Series X DLSS Super Resolution (`apps/victory/src/renderer_upscaler.rs`):** Enables the title's FidelityFX upscaler path (renderer 7) on Series X so NVIDIA Streamline DLSS Super Resolution (Transformer Preset K) and opt-in Frame Generation receive every upscale dispatch instead of bypassing to the stock Series X temporal pass. Every patch offset is verified against stock BLAKE3 hashes before mapping; unrecognized builds are refused untouched.
- **Hotline Neon In-Frame UI & Unified Switch Registry:** Complete Hotline Neon F8 overlay menu and F6 HUD with Drawer back-buffer retention across `ResizeBuffers`, unified `VICTORY_*` switch registry with golden drift guards, and zero legacy branding in UI or standalone docs.
- **Ada Lovelace SM 8.9 Shader & Pipeline Pack:** 21/21 paired-Wave64 refused compute closure (avoiding Ada's 255-VGPR spill cliff), content-addressed PSO naming, canonical static-sampler ordering, dynamic constant-table trimming, exact constant-trip loop limits (`PS_IntegrateEnvBRDF`), and 24-thread compile scaling.
- **Release Gate & Clean-Room Tooling:** Automated `scripts/verify-release-gate.ps1`, `scripts/pack-release.ps1`, `scripts/upstream-radar.ps1`, and CI enforcement of `cargo xtask policy` and clean-room branding checks.

### New Features & Switches
- **`VICTORY_OWN_CPUS=hybrid`** *(default: `auto`; promoted in `rtx4090-13900k.txt`)* — native Windows `EfficiencyClass` placement keeping critical submit/send/relay threads on Intel P-cores and background pipeline compile/DirectStorage/upload helpers on E-cores with zero process-wide default affinity traps.
- **`VICTORY_WINDOWS_BAR_MB=3072` & `VICTORY_BAR_BUFFER_HEAPS=1`** *(default: `0`; promoted in `rtx4090-13900k.txt` & `nvidia-24gb.txt`)* — placed D3D12 Resizable BAR `GPU_UPLOAD` heaps with RT write-hazard guards, cutting shared non-local RAM by 3.0–3.7 GB.
- **`VICTORY_CARD_BUFFER_HEAPS=1`, `VICTORY_TITLE_BUFFER_HEAPS=1`, `VICTORY_SKIP_VIEW_ASK=1`, `VICTORY_WATCH_SKIP_CARD=1`** *(promoted in 24 GB / flagship presets)* — placed buffer heaps, redundant descriptor view-ask elimination, and CPU write-watch card-skip for card-resident ranges.
- **`VICTORY_DLSS=1`, `VICTORY_DLSS_MODE=quality`, `VICTORY_DLSS_PRESET=auto`, `VICTORY_FRAMEGEN_SNAPSHOT=1`, `VICTORY_FRAMEGEN_REARM=90`** *(promoted in 24 GB / flagship presets)* — Series X DLSS Super Resolution (Transformer Preset K) with Frame Generation color snapshot and 90-frame auto-rearm protection.
- **`VICTORY_HW_RT=1`** *(default: `0`, **experimental opt-in**)* — Native DXR 1.1 BLAS/TLAS acceleration structures and SM 6.5 `RayQuery` traversal on NVIDIA RT Cores (`-35%` GPU time, `23.5–23.8 fps` med). Commented out in shipped presets until cutscene `RayQuery` stability is resolved.
- **`VICTORY_WC_NO_BACK=2`** *(default: `0`, **opt-in raster mode only**)* — skips large write-combined copy-backs in raster mode (`-71.4%` copy-back time, `+18.5%` FPS in Series X raster). Never enabled when ray tracing is active.
- **`VICTORY_CONTROL=0` & `VICTORY_DISCORD_APP_ID=0`** *(default: `0`)* — offline, zero-telemetry runtime defaults with strict JSON validation when the local control port is opted in.

### Boot & Stability Fixes
- **XMem 8 GiB title-spare & first-fit window walk:** Expanded virtual allocation headroom with an 8 GiB title-spare region and first-fit window walk in `crates/victory-hle/src/modules/xmem.rs`, preventing address-space fragmentation and allocation exhaustion during heavy world streaming.
- **30-second title watchdog quieting:** Suppressed spurious 30 s title watchdog terminations during cold shader translation and pipeline compilation stalls (`apps/victory/src/run.rs`).
- **Series X DLSS renderer-7 upscaler integration:** Verified hash-checked retail image patching in `apps/victory/src/renderer_upscaler.rs` so Series X routes upscale passes through DLSS cleanly without fallback to stock temporal scaling.
- **Native DXR 1.1 soak hardening:** Added TLAS slot isolation, pre-sanitize UAV barriers, marks pool bounds, and acceleration-structure lifetime guards (`crates/victory-gpu/src/hwrt.rs`, `descriptor/host.rs`, `xboxbvh.rs`).
- **UI swapchain safety:** Fixed `Drawer` back-buffer retention across `ResizeBuffers` in the in-frame Neon overlay and ensured `VICTORY_WC_NO_BACK=2` telemetry reports cleanly.

### Known Issues & Experimental Status
- **`VICTORY_HW_RT=1` (Native DXR 1.1 HWRT) remains experimental opt-in (OFF by default):** While steady-state gameplay achieves `23.5–23.8 fps` med (`-35%` GPU time) with lossless 4K visual parity, live soak testing isolated an intermittent `0x887A0005` (`DXGI_ERROR_DEVICE_REMOVED`) during rapid cutscene TLAS transitions in lifted `RayQuery` tracing. Diagnostic run `V5` with `VICTORY_HW_RT_LIFT=0` passed the exact same transition cleanly (`29.8 fps` med, `1,774` DLSS upscalings), narrowing the remaining bug to lifted `RayQuery` traversal across TLAS rebuilds.
- **Phase 2 hardware tiers untested:** `nvidia-24gb.txt` (non-flagship CPUs / RTX 3090 / RTX 5090), `nvidia-16gb.txt`, `nvidia-12gb.txt`, `nvidia-8gb.txt`, `16gb-ram.txt`, and `16gb-card.txt` remain marked `# status: untested` until verified with community live A/B runs.

### Cache & Upgrade Notes
- **Shader cache (`VICTORY_TRANSLATOR`):** Stored in the isolated `bvh-runs\cache-hotline-0.1` directory; shader-compiler changes in this pre-release require a first-launch rebuild (run `play-hotline\Warm-hotline.cmd` to pre-warm).
- **Save files:** Automatically backed up to `bvh-runs\data-9376-backup\<timestamp>` before every launch.
- **DLSS / Streamline:** No NVIDIA binaries ship in this repository; run `play-hotline\Get-DLSS.cmd` once to fetch official Streamline binaries into `%LOCALAPPDATA%\victory\nvidia-sdk`.

### Foundation Included in v0.1.0-dev.1
- Dedicated `play-hotline\` launcher suite defaulting to **Series X + Ray-Traced Lighting ON** (`Play-hotline.cmd`, `Play-hotline-sx-rt.cmd`, `Play-hotline-sx.cmd`, `Play-hotline-ss.cmd`, `Warm-hotline.cmd`, `Get-DLSS.cmd`, `Report-Log.cmd`).
- Offline DXGI VRAM + Windows `EfficiencyClass` hybrid CPU topology auto-detection across the two-phase hardware preset architecture.
- Original clean-room retro-neon SVG artwork (`docs/art/hotline-banner.svg`, `docs/art/hotline-mark.svg`) with zero embedded rasters or third-party trademarks.

### Credits
Full upstream foundations and community attributions live in [CREDITS.md](CREDITS.md).
