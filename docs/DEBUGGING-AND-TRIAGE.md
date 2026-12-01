# Debugging and Triage Playbook

Use this playbook to isolate visual glitches, frame-time spikes, VRAM/RAM
exhaustion, ray-tracing defects, DLSS issues, and GPU device-removed crashes
before opening an issue or writing a fix.

> **Clean-room rule:** Never attach game files, raw shader dumps, memory dumps,
> screenshots containing proprietary assets where not needed, or personal file
> paths to public GitHub issues. Always sanitize reports first.

---

## Step 1: Collect a Sanitized Report

After reproducing a bug, run:

```cmd
play-hotline\Report-Log.cmd
```

This scans your newest folder under `bvh-runs\`, extracts hardware details,
frame-time percentiles, VRAM/RAM counters, active `VICTORY_*` overrides, and
warnings/errors, and writes a sanitized **`victory-report.txt`** to your Desktop.
Always attach `victory-report.txt` to bug reports.

---

## Step 2: Isolate by Symptom (Zero-Rebuild Diagnostic Switches)

Set any diagnostic switch temporarily in `play-hotline\my-settings.txt` (one
`VICTORY_NAME=VALUE` per line) or via the environment before running
`play-hotline\Play-hotline.cmd`. Remove temporary lines once triage is complete.

### 1. Missing Geometry, Dropped Draws & Cold-Start Stalls

| Switch / Tool | Purpose |
|---|---|
| `VICTORY_DROP_REASONS=1` | Logs why individual draws or dispatches were skipped (unbuilt PSO, missing resource, unsupported pattern). |
| `play-hotline\Warm-hotline.cmd` | Pre-compiles pipelines from the recorded pipeline book offline so cold-start stalls do not mask steady-state issues. |
| `play-hotline\Warm-hotline.cmd all` | Translates every shader in the title offline before warming pipelines. |

If geometry disappears only on the first run and reappears after warming, you
are seeing cold pipeline compilation (`VICTORY_GATE_HOLES=1` /
`VICTORY_FIRST_FRAMES_WAIT`) rather than a rendering bug.

---

### 2. VRAM, Shared RAM & Resizable BAR Issues

| Switch | Values | What it isolates |
|---|---|---|
| `VICTORY_OTHER_COUNT=1` | `0` / `1` | Logs exact breakdown of non-texture VRAM/shared-memory allocations per frame. |
| `VICTORY_WINDOW_AUDIT=1` | `0` / `1` | Audits mapped upload/readback window sizes, churn, and idle retention. |
| `VICTORY_WINDOWS_BAR_MB` | `0` / `3072` / `6144` | Tests Resizable BAR `GPU_UPLOAD` window budget. Drop to `0` to verify whether a stutter, black texture, or T-pose comes from BAR placement. |
| `VICTORY_BAR_BUFFER_HEAPS` | `0` / `1` | Toggles placed `GPU_UPLOAD` BAR buffer heaps independently of window sizing. |

**Quick check:** If `VICTORY_WINDOWS_BAR_MB=0` and `VICTORY_BAR_BUFFER_HEAPS=0`
eliminate corruption or OOM, file the report with `VICTORY_WINDOW_AUDIT=1` and
your exact Windows build number (24H2 vs older + Agility SDK version).

---

### 3. Ray Tracing & DXR 1.1 HWRT Issues

| Switch Combination | What it isolates |
|---|---|
| `VICTORY_HW_RT=1` + `VICTORY_HW_RT_LIFT=0` | **Critical split test:** runs native DXR 1.1 BLAS/TLAS acceleration-structure builds while keeping traversal on the fallback path. Separates AS build/geometry bugs from inline `RayQuery` shader-lift bugs. |
| `VICTORY_BVH_BUILDER=1` vs `VICTORY_HW_RT=1` | Compares the emulated software BVH builder against native DXR 1.1 HWRT on the same scene. |
| `VICTORY_UNIFIED_BACK=0` | Mandatory safe copy-back mode for all RT runs (enforced automatically by `Play-hotline.cmd` whenever `rt` is active). Never judge RT lighting with `fastcopy` enabled. |
| Launch with `raster` (`Play-hotline-sx.cmd`) | Confirms whether an artifact is specific to ray-traced passes or present in raster mode too. |

---

### 4. Shader & Visual Glitches (Water, Hair, Shadows, Glass, Stretched Faces)

| Symptom | Diagnostic Switch / Action |
|---|---|
| **Stretched faces / characters / vehicles** | Launch with `Play-hotline.cmd x rt - - safe` (forces `VICTORY_UNIFIED_BACK=0` and `VICTORY_LATE_WAIT_LISTS=32`). If `safe` fixes it, a copy-back or write-tracking optimization dropped a live write. |
| **Paired-Wave64 compute artifacts (water, clouds, glass, RT resolve)** | Test toggling each opt-in paired-Wave64 switch individually (`=0` vs `=1`): `VICTORY_WAVE_PAIRS_LDS_RTN`, `VICTORY_WAVE_PAIRS_MULTI`, `VICTORY_WAVE_PAIRS_MULTI_CAS`, `VICTORY_WAVE_PAIRS_FP32_FALLBACK`, `VICTORY_WAVE_PAIRS_UNIFORM_BARRIERS`. |
| **Shadow ray darkness / speckles in raster mode** | Toggle `VICTORY_SHADOW_RAYS_LIT=1` (forces shadow rays to miss cleanly when BVH structures are unbuilt). |
| **Capturing exact frames for A/B comparison** | Add `VICTORY_CONTROL=1` in `play-hotline\my-settings.txt`, then invoke `capture_frames` over the local control port (`127.0.0.1:47800`) or launch with the `cap` argument on a diagnostics build. |

---

### 5. DLSS Super Resolution & Frame Generation Glitches

| Switch / Command | Purpose |
|---|---|
| `VICTORY_DLSS_PRESET=auto\|k\|default` | Switches between Hotline's automatic Transformer Preset K selection (`k`) and driver default (`default`) to isolate ghosting or shimmer. |
| `VICTORY_FRAMEGEN_SNAPSHOT=1` | Captures Frame Generation input snapshots (depth, motion vectors, HUD-less color) for diagnosing FG tearing or UI smearing. |
| `VICTORY_FRAMEGEN_REARM=90` | Adjusts Frame Generation automatic re-arm cadence (frames) after resolution or swapchain transitions. |
| `play-hotline\victory.exe upscaler-check device present` | Offline/startup check confirming Streamline DLL discovery (`%LOCALAPPDATA%\victory\nvidia-sdk\Streamline\bin\x64`), D3D12 device support, and present hook readiness without running the title. |

---

### 6. CPU Stutter & Hybrid Scheduling

| Switch | Values | What it isolates |
|---|---|---|
| `VICTORY_OWN_CPUS` | `hybrid` / `pcores` / `ecores` / `auto` | Isolates Intel P-core / E-core placement regressions. Compare `hybrid` vs `auto` and `pcores` at matched draws. |
| `VICTORY_GUARD_LOCK_PROFILE=1` | `0` / `1` | Logs lock-wait contention hotspots across submit, send, and relay threads (also toggled via 5th launcher arg `prof`). |
| `VICTORY_WATCH_CENSUS=1` | `0` / `1` | Logs per-category write-watch scan frequency and range counts to diagnose CPU `preparing_ms` spikes. |

---

### 7. GPU TDR / `0x887A0005` (`DXGI_ERROR_DEVICE_REMOVED`)

When Windows resets the display driver (`0x887A0005` / `DXGI_ERROR_DEVICE_HUNG`):

1. **Build the diagnostics binary** (debug layer & DRED hooks are compiled out
   of lean release builds):
   ```powershell
   cargo build --locked --profile diag -p victory --features diagnostics
   ```
2. **Enable D3D12 Debug Layer and DRED** in `play-hotline\my-settings.txt`:
   ```ini
   VICTORY_D3D12_DEBUG=1
   VICTORY_D3D12_DRED=1
   ```
   *(If validation errors do not point to the fault, also test
   `VICTORY_D3D12_GBV=1` for GPU-Based Validation — expect very low FPS.)*
3. **Inspect `bvh-runs\<timestamp>-...\victory.log`** for:
   - The last DRED breadcrumb (`AutoBreadcrumbs`) and page-fault GPU VA.
   - Any `D3D12 ERROR` messages right before the hang (barrier state mismatch,
     freed descriptor heap, out-of-bounds root signature binding).
4. **Binary-search active switches** using the bisection table below before
   assuming a driver bug.

---

## Step 3: Binary-Search Switch Bisection

When a regression appears with multiple tuning switches active, bisect in
halves using `play-hotline\my-settings.txt`:

| Step | Action | If bug disappears | If bug persists |
|---|---|---|---|
| **1. Baseline check** | Run with empty `my-settings.txt` and `safe` argument. | Bug is in your personal overrides or `fastcopy`. | Bug is in launcher defaults or code. |
| **2. Split major subsystems** | Disable BAR/heaps (`VICTORY_WINDOWS_BAR_MB=0`, `VICTORY_BAR_BUFFER_HEAPS=0`, `VICTORY_CARD_BUFFER_HEAPS=0`, `VICTORY_TITLE_BUFFER_HEAPS=0`). | Bisect those 4 memory switches one by one. | Keep them off; continue to Step 3. |
| **3. Split RT & Upscaling** | Test `raster` + `VICTORY_DLSS=0` + `VICTORY_FRAMEGEN=0`. | Re-enable RT (`x rt`) first, then DLSS, then FG to isolate. | Continue to Step 4. |
| **4. Split CPU & Wave64** | Test `VICTORY_OWN_CPUS=auto` + all `VICTORY_WAVE_PAIRS_*=0`. | Re-enable one at a time. | Proceed to `git bisect`. |

---

## Step 4: `git bisect` Recipe

When a regression is in code rather than a switch:

```powershell
# Start bisect between a known-bad commit (HEAD) and a known-good commit/tag
git bisect start
git bisect bad HEAD
git bisect good v0.1.0-dev.1

# At each step:
# 1. Build lean or diag binary:
cargo build --locked --release -p victory
# 2. Copy target\release\victory.exe -> play-hotline\victory.exe and test the exact repro.
# 3. Mark the result:
git bisect good   # or: git bisect bad

# Always restore your branch when finished:
git bisect reset
```

> **Cache caution during bisect:** If a bisect step crosses a commit that
> changed `crates/victory-shader/` or `shader_cache.rs`, point
> `VICTORY_CACHE_DIR` to a scratch folder outside the repo so stale cache
> artifacts do not confuse the repro.

---

## Clean-Room Reporting Checklist

Before posting any bug report or log:

- Use `play-hotline\Report-Log.cmd` (`victory-report.txt`) instead of uploading
  raw logs containing local usernames or directory trees.
- **Never** attach game executables, archives, textures, audio, shader dumps,
  or raw memory dumps.
- State your exact Hotline version/commit, GPU + driver version, CPU, RAM,
  Windows build, active preset, and whether `my-settings.txt` had overrides.
