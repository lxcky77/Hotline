<p align="center">
  <img src="docs/art/hotline-banner.svg" alt="Hotline — NVIDIA-First Hardware-Tuned Compatibility Layer" width="100%">
</p>

<p align="center">
  <img src="https://img.shields.io/badge/Platform-Windows%2010%2F11%20x64-0b132b?style=for-the-badge&logo=windows&logoColor=1EE6FF" alt="Windows 10/11 x64">
  <img src="https://img.shields.io/badge/Backend-Direct3D%2012%20%7C%20SM%206.6-140D29?style=for-the-badge&color=FF2A85" alt="Direct3D 12 SM 6.6">
  <img src="https://img.shields.io/badge/Target-NVIDIA%20RTX%20%2B%20Hybrid%20CPU-0b132b?style=for-the-badge&logo=nvidia&logoColor=76B900" alt="NVIDIA RTX + Hybrid CPU">
  <img src="https://img.shields.io/badge/Language-Rust-140D29?style=for-the-badge&logo=rust&logoColor=FF8C42" alt="Rust">
  <img src="https://img.shields.io/badge/License-GPL--3.0-0b132b?style=for-the-badge&color=1EE6FF" alt="GPL-3.0">
</p>

# Hotline

**Hotline** is an NVIDIA-first, hardware-tuned Windows compatibility layer built in Rust with a Direct3D 12 backend, an RDNA2-to-DXIL shader compiler, and a topology-aware multi-threaded runtime.

> **Strict clean-room policy:** Hotline **ships no game files, proprietary assets, or vendor DLLs**. You must supply your own legally obtained copy of any title you run. Hotline is an independent open-source project licensed under **GPL-3.0**; its name and vector artwork use no third-party trademarks or logos. See [CREDITS.md](CREDITS.md) for full upstream acknowledgements.

---

## Engineering Philosophy: Flagship First, Then Every PC

Rather than optimizing blindly for the lowest common denominator, Hotline follows a disciplined two-phase strategy:

| Phase | Target Hardware & Workload | Goal |
|---|---|---|
| **Phase 1 — Flagship Rig** *(Active)* | **NVIDIA GeForce RTX 4090** (24 GB GDDR6X, 32 GB Resizable BAR, Ada Lovelace SM 8.9) + **Intel Core i9-13900K** (8 P-cores + 16 E-cores, 32 threads) + **64 GB DDR5-6000** | Maximize real-world frame pacing, ray-traced lighting throughput, and visual fidelity at **2560×1440, Series X + Ray Tracing ON** (`x rt`) with DLSS Super Resolution & optional Frame Generation 2x. |
| **Phase 2 — All PC Setups** *(Built into Profile Architecture)* | **Every hardware tier:** NVIDIA 24 GB / 16 GB / 12 GB / 8 GB GPUs, 16 GB RAM systems, Intel hybrid & AMD multi-CCD CPUs, plus general Direct3D 12 GPUs | Generalize every proven Phase 1 engine win into offline auto-detected hardware profiles (`play-hotline/presets/`) so every user gets tuned, stable settings out of the box. |

Read the full engineering plan in **[docs/ROADMAP.md](docs/ROADMAP.md)**, the live flagship results in **[docs/BENCHMARKS-RTX4090.md](docs/BENCHMARKS-RTX4090.md)**, and the profile matrix in **[docs/HARDWARE-PROFILES.md](docs/HARDWARE-PROFILES.md)**.

---

## Measured RTX 4090 + i9-13900K Benchmarks (`v0.1.0-dev.1`)

> Measured on **NVIDIA GeForce RTX 4090 (24 GB, ReBAR ON) + Intel Core i9-13900K + 64 GB DDR5-6000**, Windows 11 build 26300, NVIDIA Driver 621.14, Streamline 2.14.16. Full per-arm data, memory telemetry, and visual parity details live in **[docs/BENCHMARKS-RTX4090.md](docs/BENCHMARKS-RTX4090.md)**.

| Configuration | Status | Median FPS (p90) | Frame / GPU Time | `ms / 1k draws` | Key Measured Impact |
|---|---|---:|---:|---:|---|
| **Series X + RT ON** — Warm SW-RT Control *(opts OFF, Arm A2)* | Baseline | `18.15` (`19.8`) | `55.15 ms` / `27.35 ms` | `37.07 ms` | `10.8 GB` shared non-local RAM, `29.4 GB` working set *(cold-cache Arm A: `10.9 fps` / `92.0 ms`, `52.5M` page faults)* |
| **Series X + RT ON** — Wave 1 Engine *(Arm B)* | Foundation | `17.2` (`18.3`) | `58.2 ms` / `27.2 ms` | `40.60 ms` | Shared non-local RAM `10.8 -> 7.4–8.0 GB` (`-3.0 to -3.7 GB`), working set `25.4–27.1 GB`, `-72%` page faults vs cold control, `0` crashes |
| **Series X + RT ON** — Wave 1 + DLSS Quality Preset K *(Arm D2)* | **Promoted Default** | **`20.0`** (**`21.9`**) | **`50.0 ms`** / **`22.6 ms`** | **`31.06 ms`** | **`-16.2%`** `ms/1k draws` vs warm control (**`-23.5%`** vs Wave 1 TAA), **`+16.3%` FPS** over Wave 1 TAA, `1,404` DLSS upscalings @ `1.06 ms` GPU, `0` crashes |
| **Series X + RT ON** — Native DXR 1.1 HWRT *(Arms C & V3, `VICTORY_HW_RT=1`)* | Experimental Opt-In | **`23.5–23.8`** (**`25.6`**) | **`42.05–42.6 ms`** / **`17.7–19.0 ms`** | **`27.84–28.13 ms`** | **`-35%` GPU time**, `483 MB` BLAS VRAM, lossless 4K visual parity; kept opt-in due to intermittent `0x887A0005` during rapid cutscene TLAS transitions in lifted `RayQuery` tracing |
| **Series X Raster** — Wave 1 Control -> `VICTORY_WC_NO_BACK=2` *(Arms E1 -> E2)* | Opt-In (Raster Only) | `28.7` -> **`34.0`** (`36.7`) | `34.8` -> **`29.4 ms`** (`13.0` -> **`8.9 ms`**) | `22.67` -> **`19.61 ms`** | Copy-back `13.3 -> 3.8 ms` (**`-71.4%`**), **`+18.5%` FPS**, `0` crashes |

---

## Core Technical Pillars

- **Ada Lovelace & RTX GPU Pipeline**
  - Exploits **24 GB VRAM + Resizable BAR (`GPU_UPLOAD`)** with placed buffer heaps, free-list reuse, and RT write-hazard guards to move multi-gigabyte read-mostly buffers off PCIe shared memory (~13.7 GB/s) into local GDDR6X (~964 GB/s).
  - **Paired-Wave64 32-lane compute lowering** across all 21 targeted Wave64 instruction classes — engineered specifically for NVIDIA's 32-lane warp width without triggering Ada's 255-VGPR local-memory spill cliff.
  - **DXIL codegen & cache architecture:** content-addressed PSO caching, canonical static-sampler seeding (eliminating repeat-launch shadow/face corruption), dynamic constant-table trimming, and exact constant-trip loop bounds.
  - **Hardware Ray Tracing track:** native DXR 1.1 BLAS/TLAS builds and SM 6.5 `RayQuery` traversal on NVIDIA RT Cores available as experimental opt-in (`VICTORY_HW_RT=1`).

- **Hybrid CPU Topology Scheduling**
  - Native Windows `EfficiencyClass` detection (`VICTORY_OWN_CPUS=hybrid`) built for Intel 12th/13th/14th-gen and Core Ultra hybrid CPUs — keeping latency-critical submit, send, and relay threads strictly on **P-cores** while moving pipeline compilation, background DirectStorage, and upload helpers onto **E-cores** (with zero process-wide default affinity traps, and full AMD dual-CCD support preserved).

- **DLSS 3 Super Resolution & Frame Generation**
  - Integrated NVIDIA Streamline pipeline supporting **DLSS Super Resolution** (Quality / Balanced / DLAA at 1440p, Transformer Preset K) and opt-in **DLSS Frame Generation 2x** with automatic re-arm protection.
  - Zero vendor binaries in git: run `play-hotline\Get-DLSS.cmd` once to download official NVIDIA Streamline binaries directly from NVIDIA's repository.

- **Offline Hardware Profiles & Hard Safety Invariants**
  - Automatically inspects GPU vendor/VRAM (DXGI), installed RAM, Windows build, and CPU P-core/E-core topology locally with zero network telemetry.
  - Enforces non-negotiable ray-tracing copy-back safety (`VICTORY_UNIFIED_BACK=0`, `VICTORY_LATE_WAIT_LISTS=32` under `rt`) verified by automated integration tests.
  - Discord Rich Presence is **OFF by default** (`VICTORY_DISCORD_APP_ID=0`; opt-in via `play-hotline\discord-app-id.local.txt`).

- **Measured A/B Discipline**
  - Every performance change is evaluated using matched-scene telemetry (**ms/frame**, **ms per 1k draws**, **prep/GPU/copy-back split**, VRAM/shared RAM budgets, and visual parity captures) — see **[docs/HOW-WE-MEASURE.md](docs/HOW-WE-MEASURE.md)**. Only proven wins become defaults.

---

## Requirements

- **OS:** Windows 10/11 x64 (**Windows 11 24H2+** recommended for native D3D12 `GPU_UPLOAD` heaps; older builds can place Microsoft Agility SDK `D3D12\D3D12Core.dll` beside `victory.exe`)
- **CPU:** AVX2-capable x64 processor (hybrid Intel P+E and multi-CCD AMD topologies supported)
- **GPU:** Direct3D 12 GPU with **Shader Model 6.6** and **Mesh Shaders** (NVIDIA RTX 20/30/40/50 series recommended; Resizable BAR enabled in BIOS for 24 GB+ GPU upload heap optimizations)
- **Build toolchain:** Pinned Rust toolchain ([rust-toolchain.toml](rust-toolchain.toml)) + MSVC Build Tools with Windows SDK

---

## Quick Start

### 1. Build from Source

```powershell
# Lean release runtime (recommended for play and A/B benchmarking)
cargo build --locked --release -p victory

# Optional diagnostics build (frame capture + extended timing counters, ~2 ms/frame overhead)
cargo build --locked --release -p victory --features diagnostics
```

Copy `target\release\victory.exe` into `play-hotline\`, and place your own legally obtained title files in `game\` beside `play-hotline\` (or set `VICTORY_GAME_DIR` before launching).

### 2. Optional: Fetch NVIDIA DLSS / Streamline

No NVIDIA binaries ship in this repository. Run once to fetch official Streamline/DLSS binaries into `%LOCALAPPDATA%\victory\nvidia-sdk`:

```cmd
play-hotline\Get-DLSS.cmd
```

Without those files, Hotline falls back cleanly to the title's built-in temporal upscaler.

### 3. Launch

| Launcher | Mode | Description |
|---|---|---|
| `play-hotline\Play-hotline.cmd` | **Series X + RT ON** *(default)* | Primary launcher (`x`/`s`, `rt`/`raster`/`-`, `30`, `auto`, plus `fg`, `fastcopy`, `safe` anywhere) |
| `play-hotline\Play-hotline-sx-rt.cmd` | Series X + RT ON | Direct shortcut for Hotline's flagship RT mode |
| `play-hotline\Play-hotline-sx.cmd` | Series X Raster | High-fidelity raster mode (RT off) |
| `play-hotline\Play-hotline-ss.cmd` | Series S Raster | Lowest VRAM / highest raw FPS mode |
| `play-hotline\Warm-hotline.cmd` | Offline Warm-Up | Pre-builds shader & PSO caches in `bvh-runs\cache-hotline-0.1` (`all` translates every shader) |
| `play-hotline\Report-Log.cmd` | Log Summarizer | Writes a sanitized `victory-report.txt` (hardware, frame times, memory, warnings) for bug reports |

```cmd
:: Default: Series X + RT ON, uncapped, safe copy-back
play-hotline\Play-hotline.cmd

:: Series X + RT ON with DLSS Frame Generation 2x
play-hotline\Play-hotline-sx-rt.cmd fg

:: Series X raster capped at 30 fps
play-hotline\Play-hotline-sx.cmd 30

:: Launch with a custom title folder
set "VICTORY_GAME_DIR=D:\Games\MyDump"
play-hotline\Play-hotline.cmd
```

---

## Documentation & Governance

| Document | Purpose |
|---|---|
| [docs/ROADMAP.md](docs/ROADMAP.md) | Phase 1 (RTX 4090 + i9-13900K) milestones and Phase 2 (all PC setups) scaling plan |
| [docs/BENCHMARKS-RTX4090.md](docs/BENCHMARKS-RTX4090.md) | Verified RTX 4090 + i9-13900K live A/B benchmark suite (`v0.1.0-dev.1`), memory telemetry, and HWRT soak findings |
| [docs/HARDWARE-PROFILES.md](docs/HARDWARE-PROFILES.md) | Offline DXGI/CPU detection, preset tiers (`play-hotline/presets/`), and safety invariants |
| [docs/HOW-WE-MEASURE.md](docs/HOW-WE-MEASURE.md) | Reproducible A/B benchmarking methodology |
| [docs/BUILDING-AND-TESTING.md](docs/BUILDING-AND-TESTING.md) | Prerequisites, Cargo build commands, offline test matrix, and switch/golden maintenance |
| [docs/DEBUGGING-AND-TRIAGE.md](docs/DEBUGGING-AND-TRIAGE.md) | Zero-rebuild diagnostic switches, TDR/DRED triage, and switch/`git bisect` playbook |
| [docs/RELEASING.md](docs/RELEASING.md) | SemVer tags, `dev` -> `main` branching, production invariants, and release packaging checklist |
| [docs/UPSTREAM-RADAR.md](docs/UPSTREAM-RADAR.md) | Tracked PC-port ecosystem watchlist, `scripts/upstream-radar.ps1`, and 6-question adoption rubric |
| [docs/architecture.md](docs/architecture.md) | Core runtime, Direct3D 12 backend, and shader recompiler architecture |
| [docs/asset-policy.md](docs/asset-policy.md) | Rule #1 clean-room asset policy (enforced via `cargo xtask policy`) |
| [CONTRIBUTING.md](CONTRIBUTING.md) | Contributor workflow, clean-room rules, PR checklist, and Phase 2 tier verification |
| [CHANGES.md](CHANGES.md) | Hotline release changelog |
| [CREDITS.md](CREDITS.md) | Full upstream foundations and contributor attributions |
| [LICENSE](LICENSE) | GNU General Public License v3.0 |
