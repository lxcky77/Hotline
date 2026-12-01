# Hotline Roadmap

Hotline is an NVIDIA-first, hardware-tuned Direct3D 12 and RDNA2-to-DXIL
compatibility layer designed to squeeze maximum performance and visual fidelity
out of flagship RTX + hybrid CPU hardware first, then scale every proven win
across all PC setups via automatic hardware profiles. See [CREDITS.md](../CREDITS.md)
for upstream acknowledgements.

Every optimization follows the measured A/B method in
[docs/HOW-WE-MEASURE.md](HOW-WE-MEASURE.md): fixed teleport spot, fixed time of
day, idle camera nudged, median **ms/frame** and **us/draw** at matched draws,
plus a human visual check before any switch is promoted to default.

---

## Phase 1 — Flagship Rig Optimization (Current)

**Target machine:** NVIDIA GeForce RTX 4090 (24 GB VRAM, Resizable BAR ON) +
Intel Core i9-13900K (8P+16E, 32 logical processors) + 64 GB DDR5  
**Target mode:** Series X (`x`) + Ray-Traced Lighting ON (`rt`), 2560x1440, DLSS
Super Resolution Quality (and optional Frame Generation 2x)  
**Profile:** `play-hotline/presets/rtx4090-13900k.txt` layered over
`play-hotline/presets/nvidia-24gb.txt`

### Workstreams

1. **Hybrid CPU P/E Scheduling (`VICTORY_OWN_CPUS=hybrid`)**
   - Detect Intel hybrid `EfficiencyClass` topology via
     `GetLogicalProcessorInformationEx` / `GetSystemCpuSetInformation`.
   - Keep the title's main and latency-critical threads on P-cores while pinning
     background pipeline compilation, DirectStorage workers, and texture/upload
     helpers to E-cores.
   - Gate behind `VICTORY_OWN_CPUS=hybrid` (with `pcores` / `ecores` overrides
     for A/B testing) until live A/B confirms a per-draw win over `auto`.

2. **RTX 4090 ReBAR Windows & Placed Buffer Heaps**
   - Enable placed buffer heaps (`VICTORY_CARD_BUFFER_HEAPS=1`,
     `VICTORY_TITLE_BUFFER_HEAPS=1`) and raise card buffer budget
     (`VICTORY_CARD_BUFFERS_MB=2048` A/B track) to exploit 24 GB VRAM headroom.
   - Evaluate Resizable BAR GPU upload heaps (`VICTORY_WINDOWS_BAR_MB=3072`) on
     Windows 11 24H2+ / Agility SDK 1.614.1 with strict visual regression checks
     (verifying zero T-poses or black textures).

3. **Write-Watch Skip & Hot-Path Overhead Reduction**
   - Enable `VICTORY_SKIP_VIEW_ASK=1` to skip redundant descriptor view queries.
   - Implement and A/B test `VICTORY_WATCH_SKIP_CARD` to eliminate unnecessary
     CPU write-watch scans on card-resident ranges without reintroducing stale
     geometry or stretched characters.

4. **Paired-Wave64 21/21 Shader Coverage**
   - Extend paired 32-lane wave emulation in `crates/victory-shader` across all
     21 targeted Wave64 instruction classes so NVIDIA 32-lane warps execute
     console Wave64 shaders with minimal scalarization and LDS overhead while
     keeping full bit-level correctness on water, clouds, and RT resolves.

5. **Content-Addressed PSO Cache & 24-Thread Compile Scaling**
   - Stabilize content-addressed shader/pipeline caching across repeat runs
     (`bvh-runs/cache-hotline-0.1`) with canonical static-sampler ordering.
   - Scale cold-start pipeline compilation across up to 24 worker threads on
     high-core CPUs (`VICTORY_PIPELINE_WORKERS`, `VICTORY_PSO_EXTRA_WORKERS`)
     with demand-first prioritization and world-entry hole gating.

6. **Native DXR 1.1 HWRT + DLSS Preset K + FG 2x**
   - Evaluate native DXR 1.1 hardware ray-tracing (`VICTORY_HW_RT` A/B track) to
     accelerate BVH builds and inline ray queries on Ada RT Cores compared to
     the software/emulated path.
   - Pair with NVIDIA Streamline DLSS Super Resolution (Preset K, Quality at
     1440p) and opt-in DLSS Frame Generation 2x (`fg` argument or F8 menu).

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

## Phase 2 — Auto-Detected Multi-Tier Hardware Scaling

Once Phase 1 switches pass live A/B on the flagship rig, Hotline expands
measured tuning across all hardware tiers using the offline DXGI and CPU
topology auto-detection built into the Hotline launcher:

| Tier | Preset File | Target Hardware | Phase 2 Focus |
|---|---|---|---|
| Flagship | `rtx4090-13900k.txt` | RTX 4090 / Ada 24 GB+ & >= 8P+16E hybrid CPU | Promote passing Wave 1 wins to `tested` |
| NVIDIA 24 GB+ | `nvidia-24gb.txt` | RTX 3090 / 4090 / 5090 (non-flagship CPU) | Validate `VICTORY_CARD_BUFFERS_MB` & ReBAR windows across Ampere/Ada/Blackwell |
| NVIDIA 16 GB | `nvidia-16gb.txt` | RTX 4080 / 5080 / 4070 Ti SUPER (14-19 GB) | Re-verify Series X + RT budgets & hybrid/dual-CCD CPU scheduling |
| NVIDIA 12 GB | `nvidia-12gb.txt` | RTX 4070 / 3060 12 GB / 3080 10 GB (10-13 GB) | Sweep `VICTORY_CARD_BUFFERS_MB` (768 MB baseline) & target-room reservation |
| NVIDIA 8 GB | `nvidia-8gb.txt` | RTX 4060 / 3070 / 3060 Laptop (<= 9 GB) | Validate unmapped sweep (`VICTORY_SWEEP_UNMAPPED=1`) & Series S target room |
| 16 GB System RAM | `16gb-ram.txt` | Any PC with <= 16 GB RAM (layered last) | Validate `VICTORY_LOW_RAM=1` shedding floor & 8-worker pipeline cap without OOM |
| General PC | `16gb-card.txt` | AMD / Intel GPUs or unknown VRAM | Add dedicated AMD RDNA3/RDNA4 (native Wave64) & Intel Arc tiers once measured |

### Promotion Criteria

A preset stays marked `# status: untested` until:
1. It completes at least two full relaunch A/B pairs on real hardware matching
   the tier.
2. Median ms/frame and us/draw show no regression against baseline.
3. Visual verification confirms clean faces, shadows, water, clouds, and RT
   lighting with zero OOM or device-removed errors.
