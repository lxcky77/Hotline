# Changes

All notable changes to **Hotline** are documented here. See [CREDITS.md](CREDITS.md)
for full upstream project heritage and contributor acknowledgements.

## 0.1.0 — Initial Hotline Foundation

### Launcher Suite & Identity (`play-hotline\`)

- **Dedicated `play-hotline\` launcher suite** defaulting to **Series X +
  Ray-Traced Lighting ON** (`Play-hotline.cmd`), with explicit mode shortcuts
  (`Play-hotline-sx-rt.cmd`, `Play-hotline-sx.cmd`, `Play-hotline-ss.cmd`),
  offline cache warm-up (`Warm-hotline.cmd`), official NVIDIA Streamline/DLSS
  fetcher (`Get-DLSS.cmd` / `Get-DLSS.ps1`), and sanitized report builder
  (`Report-Log.cmd` / `Report-Log.ps1`).
- **Discord Rich Presence OFF by default** (`VICTORY_DISCORD_APP_ID=0`; opt-in
  via `play-hotline\discord-app-id.local.txt` or environment variable).
- **Isolated cache root**: `bvh-runs\cache-hotline-0.1`, keeping Hotline
  shader and pipeline caches cleanly separated.
- **Original retro-neon vector artwork** in `docs/art/hotline-banner.svg` and
  `docs/art/hotline-mark.svg` (strictly clean-room SVG, zero embedded rasters
  or third-party trademarks).

### Hardware Auto-Detection & Multi-Tier Presets

- **Hybrid CPU topology detection:** inspects Windows `EfficiencyClass` via
  `GetLogicalProcessorInformationEx` to separate performance (`p_cores`) and
  efficiency (`e_cores`) cores on Intel hybrid CPUs, paired with DXGI NVIDIA
  24 GB+ VRAM class detection.
- **Two-phase hardware preset architecture (`play-hotline\presets\`):**
  - **Phase 1 flagship:** `rtx4090-13900k.txt` layered over `nvidia-24gb.txt`
    (1440p Series X + RT ON baseline with safe ready switches enabled and Wave 1
    A/B tracks clearly staged).
  - **Phase 2 scaling tiers:** `nvidia-24gb.txt`, `nvidia-16gb.txt`,
    `nvidia-12gb.txt`, `nvidia-8gb.txt`, `16gb-ram.txt`, and `16gb-card.txt`
    (general PC default).
- **Automated RT safety invariant:** integration tests verify that no preset
  file ever overrides `VICTORY_LATE_WAIT_LISTS` or `VICTORY_UNIFIED_BACK`, and
  that ray-traced launches always enforce safe copy-back.

### Wave 1 Performance & Correctness (In Integration)

- **Intel Hybrid P-Core / E-Core Scheduler (`VICTORY_OWN_CPUS=hybrid`):**
  tiered per-thread CPU-set placement (`Critical` submit/send/relay on P-cores,
  `Background` pipeline compile/DirectStorage/upload helpers on E-cores, zero
  `SetProcessDefaultCpuSets` side effects, AMD dual-CCD preserved).
- **Ada Lovelace SM 8.9 Shader & Policy Pack:** 21/21 paired-Wave64 refused
  compute closure (5 opt-in switches, avoiding Wave64 folding's 255-VGPR spill),
  dynamic constant-table start trimming (`code_table_start`), DXIL CFG/select
  VGPR reductions, faster bitcode emission, exact constant-trip loop limits
  (`PS_IntegrateEnvBRDF`), raster shade-dots fix, and `.py` tooling allowlist in
  `xtask`.
- **In-flight Wave 1 tracks:** RTX 4090 ReBAR `windows` lock fix + RT hazard
  guard + placed `GPU_UPLOAD` BAR heaps; write-watch card-skip + `host.rs`
  640 KiB policy split; content-addressed PSO caching + 24-thread compile
  scaling + DLSS Transformer Preset K + FG auto-rearm.
