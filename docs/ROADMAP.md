# Hotline Roadmap

Hotline is an NVIDIA-first, hardware-tuned Direct3D 12 and RDNA2-to-DXIL
compatibility layer designed to squeeze maximum performance and visual fidelity
out of flagship RTX + hybrid CPU hardware first, then scale every proven win
across all PC setups via automatic hardware profiles. See [CREDITS.md](../CREDITS.md)
for upstream acknowledgements.

Every optimization follows the measured A/B method in
[docs/HOW-WE-MEASURE.md](HOW-WE-MEASURE.md): fixed teleport spot, fixed time of
day, idle camera nudged, median **ms/frame** and **ms/1k draws** at matched draws,
plus a visual parity check before any switch is promoted to default.

---

## Phase 1 — Flagship Rig Optimization (`v0.1.0-dev.1` Complete; 1 Experimental Item Active)

**Target machine:** NVIDIA GeForce RTX 4090 (24 GB VRAM, Resizable BAR ON) +
Intel Core i9-13900K (8P+16E, 32 logical processors) + 64 GB DDR5-6000
(Windows 11 26300, Driver 621.14, Streamline 2.14.16)  
**Target mode:** Series X (`x`) + Ray-Traced Lighting ON (`rt`), 2560x1440, DLSS
Super Resolution Quality (Transformer Preset K) & optional Frame Generation 2x  
**Profile:** `play-hotline/presets/rtx4090-13900k.txt` (`# status: tested`) layered
over `play-hotline/presets/nvidia-24gb.txt`  
**Verified Results:** [docs/BENCHMARKS-RTX4090.md](BENCHMARKS-RTX4090.md)

### Completed Workstreams (Waves 1–5)

1. **Hybrid CPU P/E Scheduling (`VICTORY_OWN_CPUS=hybrid`) — Done & Promoted**
   - Detects Intel hybrid `EfficiencyClass` topology via
     `GetLogicalProcessorInformationEx` / `GetSystemCpuSetInformation`.
   - Keeps latency-critical submit, send, and relay threads on P-cores while
     moving background pipeline compilation, DirectStorage workers, and
     texture/upload helpers onto E-cores (with zero process-wide default affinity
     traps, preserving AMD dual-CCD support).
   - Promoted to default in `rtx4090-13900k.txt` (`nvidia-24gb.txt` retains
     `VICTORY_OWN_CPUS=auto` for non-hybrid and AMD rigs).

2. **RTX 4090 ReBAR Windows & Placed Buffer Heaps — Done & Promoted**
   - Enabled placed buffer heaps (`VICTORY_CARD_BUFFER_HEAPS=1`,
     `VICTORY_TITLE_BUFFER_HEAPS=1`, `VICTORY_BAR_BUFFER_HEAPS=1`) and
     Resizable BAR `GPU_UPLOAD` windows (`VICTORY_WINDOWS_BAR_MB=3072`) with RT
     write-hazard guards.
   - Live A/B verified **-3.0 to -3.7 GB** reduction in shared non-local RAM
     (`10.8 -> 7.4–8.0 GB`), working set reduced to `25.4–27.1 GB`, and **-72%**
     page faults vs cold control with zero crashes or visual regressions.

3. **Write-Watch Card-Skip & Hot-Path Overhead Reduction — Done & Promoted**
   - Enabled `VICTORY_SKIP_VIEW_ASK=1` and `VICTORY_WATCH_SKIP_CARD=1` to
     eliminate redundant descriptor view queries and CPU write-watch scans on
     card-resident ranges.
   - Verified zero VEH faults and clean geometry across multi-run RT and raster
     sessions.

4. **Paired-Wave64 21/21 Shader Coverage & Ada SM 8.9 Codegen — Done**
   - Completed paired 32-lane wave emulation across all 21 targeted Wave64
     instruction classes without triggering Ada's 255-VGPR spill cliff, paired
     with dynamic constant-table trimming, exact constant-trip loop limits
     (`PS_IntegrateEnvBRDF`), and canonical static-sampler seeding.

5. **Content-Addressed PSO Cache, Neon UI, Unified Switch Registry & Release Gate — Done**
   - Stabilized content-addressed PSO caching (`bvh-runs/cache-hotline-0.1`) and
     24-thread cold-start compile scaling.
   - Shipped the Hotline Neon in-frame F8 menu & F6 HUD, unified `VICTORY_*`
     switch registry with golden tests, strict `VICTORY_CONTROL=0` /
     `VICTORY_DISCORD_APP_ID=0` defaults, and `scripts/verify-release-gate.ps1`.

6. **True Series X DLSS Super Resolution (Preset K) & FG Protection — Done & Promoted**
   - Added hash-verified Series X FidelityFX renderer-7 upscaler routing
     (`apps/victory/src/renderer_upscaler.rs`) paired with Streamline 2.14.16
     (`VICTORY_DLSS=1`, `VICTORY_DLSS_MODE=quality`, `VICTORY_DLSS_PRESET=auto`,
     `VICTORY_FRAMEGEN_SNAPSHOT=1`, `VICTORY_FRAMEGEN_REARM=90`).
   - Live A/B verified **`20.0 fps` med / `21.9 fps` p90** (`50.0 ms`, GPU
     `22.6 ms`, **`31.06 ms/1k draws`** = **`-16.2%`** vs warm control /
     **`-23.5%`** vs Wave 1 TAA, `+16.3%` FPS over Wave 1 TAA, `1,404` DLSS
     upscalings @ `1.06 ms` GPU, `0` crashes across 75 s + 65 s runs).

7. **Series X Raster Copy-Back Optimization (`VICTORY_WC_NO_BACK=2`) — Done & Verified Opt-In**
   - Verified in Series X raster mode (`--mode raster`): **`34.0 fps` med /
     `36.7 fps` p90** (`29.4 ms`, GPU `8.9 ms`, copy-back `13.3 -> 3.8 ms` =
     **`-71.4%`**, **`+18.5%` FPS**, `0` crashes). Kept opt-in (commented out)
     and strictly disabled whenever RT is active.

8. **Boot & Stability Hardening — Done**
   - Ported XMem 8 GiB title-spare & first-fit window walk (`xmem.rs`) and
     30-second title watchdog quieting during cold shader/PSO stalls (`run.rs`).

---

### Active Next Milestones

1. **Resolve Native DXR 1.1 HWRT (`VICTORY_HW_RT=1`) Cutscene `RayQuery` Stability *(Active — Phase 1 Finalizer)***
   - Native DXR 1.1 BLAS/TLAS builds and SM 6.5 `RayQuery` traversal are
     implemented and measured at **`23.5–23.8 fps` med / `25.6 fps` p90**
     (`42.05–42.6 ms`, GPU **`17.7–19.0 ms`** = **`-35%` GPU time**,
     `27.84–28.13 ms/1k draws`, `483 MB` BLAS VRAM, lossless 4K visual parity).
   - **Why still opt-in:** Live soak testing isolated an intermittent
     `0x887A0005` (`DXGI_ERROR_DEVICE_REMOVED`) during rapid cutscene TLAS
     transitions in lifted `RayQuery` tracing. Diagnostic run `V5` with
     `VICTORY_HW_RT_LIFT=0` passed the exact same transition cleanly at
     `29.8 fps` med (`1,774` DLSS upscalings).
   - **Next step:** Fix TLAS descriptor/barrier synchronization across rapid
     cutscene rebuilds in lifted `RayQuery` traversal, pass multi-hour soak +
     cutscene transition sweeps with zero device removals, then evaluate
     promotion of `VICTORY_HW_RT=1` to flagship default.

2. **Phase 2 — Auto-Detected Multi-Tier Hardware Scaling *(Active Next Phase)***
   - Expand live A/B verification from the measured flagship rig across all
     shipped hardware tiers (`play-hotline/presets/`).

---

### Safety Invariants (Non-Negotiable)

- **Ray tracing always uses safe copy-back:** `VICTORY_UNIFIED_BACK=0` and
  `VICTORY_LATE_WAIT_LISTS=32` whenever RT is active, even if `fastcopy` was
  passed.
- **No preset may override copy-back safety:** Because the launcher applies
  presets *after* the `rt` safety lines, no shipped preset file may ever set
  `VICTORY_LATE_WAIT_LISTS` or `VICTORY_UNIFIED_BACK` (enforced by automated
  launcher integration tests).
- **Asset policy & GPL-3.0:** Zero game files, zero third-party trademarks,
  every repository file under 640 KiB on the allowlist (`cargo xtask policy`).

---

## Phase 2 — Auto-Detected Multi-Tier Hardware Scaling (Next Active Phase)

With Phase 1 Wave 1–5 wins proven on the flagship rig, Hotline scales measured
tuning across every PC tier using the offline DXGI and CPU topology
auto-detection built into the Hotline launcher:

| Tier | Preset File | Status | Target Hardware | Phase 2 Focus |
|---|---|---|---|---|
| Flagship | `rtx4090-13900k.txt` | **`tested`** | RTX 4090 / Ada 24 GB+ & >= 8P+16E hybrid CPU | Promoted Wave 1 + DLSS Quality defaults; next: promote `VICTORY_HW_RT=1` after cutscene `RayQuery` fix |
| NVIDIA 24 GB+ | `nvidia-24gb.txt` | `untested` | RTX 3090 / 4090 / 5090 (non-flagship CPU) | GPU-generic 24 GB wins promoted (`VICTORY_OWN_CPUS=auto`); verify across Ampere/Blackwell & AMD CPUs to reach `tested` |
| NVIDIA 16 GB | `nvidia-16gb.txt` | `untested` | RTX 4080 / 5080 / 4070 Ti SUPER (14–19 GB) | Validate Series X + RT budgets, placed heaps, ReBAR sizing & hybrid/dual-CCD CPU scheduling |
| NVIDIA 12 GB | `nvidia-12gb.txt` | `untested` | RTX 4070 / 3060 12 GB / 3080 10 GB (10–13 GB) | Sweep `VICTORY_CARD_BUFFERS_MB` (768 MB baseline), placed heaps & target-room reservation |
| NVIDIA 8 GB | `nvidia-8gb.txt` | `untested` | RTX 4060 / 3070 / 3060 Laptop (<= 9 GB) | Validate unmapped sweep (`VICTORY_SWEEP_UNMAPPED=1`), DLSS Quality/Balanced & Series S target room |
| 16 GB System RAM | `16gb-ram.txt` | `untested` | Any PC with <= 16 GB RAM (layered last) | Validate `VICTORY_LOW_RAM=1` shedding floor & 8-worker pipeline cap without OOM |
| General PC | `16gb-card.txt` | `untested` | AMD / Intel GPUs or unknown VRAM | Add dedicated AMD RDNA3/RDNA4 (native Wave64) & Intel Arc tiers once measured |

### Promotion Criteria

A preset stays marked `# status: untested` until:
1. It completes at least two full relaunch A/B pairs on real hardware matching
   the tier.
2. Median ms/frame and ms/1k draws show no regression against baseline.
3. Visual verification confirms clean faces, shadows, water, clouds, and RT
   lighting with zero OOM or device-removed errors.
