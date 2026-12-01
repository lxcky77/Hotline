# Releasing Hotline

This document defines Hotline's versioning scheme, branching model, production
invariants, release-note format, and end-to-end release checklist for
[`lxcky77/Hotline`](https://github.com/lxcky77/Hotline).

---

## 1. Versioning (`vMAJOR.MINOR.PATCH[-dev.N|-rc.N]`)

Hotline uses Semantic Versioning with explicit pre-release tags:

```text
v0.1.0-dev.1  ->  v0.1.0-rc.1  ->  v0.1.0  ->  v0.2.0-dev.1  ->  v0.2.0
```

| Bump | When to use | Shader-cache expectation |
|---|---|---|
| **`MAJOR`** (`v1.0.0`) | Reserved for full Phase 1 + Phase 2 stability and long-term ABI/profile compatibility. | Planned cache bump allowed. |
| **`MINOR`** (`v0.2.0`, `v0.3.0`) | Major feature milestones, new hardware-tier milestones, launcher/profile format shifts, or any batched shader-compiler change that bumps `VICTORY_TRANSLATOR`. | Batched cache rekey allowed and documented in release notes. |
| **`PATCH`** (`v0.1.1`, `v0.1.2`) | Targeted bugfixes, preset/launcher fixes, crash or visual regressions, and runtime tuning that keep `VICTORY_TRANSLATOR` unchanged. | **Zero** shader-cache rekey (`VICTORY_TRANSLATOR` untouched). |
| **`-dev.N`** (`v0.1.0-dev.1`) | Development pre-releases cut from `dev` for structured testing and early feedback. | May evolve between dev tags; clearly labeled pre-release. |
| **`-rc.N`** (`v0.1.0-rc.1`) | Feature-frozen release candidates promoted for final regression and visual parity verification before tagging `vX.Y.Z`. | Frozen; only blocker fixes between `-rc.N` and final tag. |

Every release tag is annotated (`git tag -a vX.Y.Z -m "Hotline vX.Y.Z"`),
corresponds to a green CI commit on `main` (or `dev` for `-dev.N` builds), and
is built with `VICTORY_BUILD_LABEL=<version>` (without the leading `v`, e.g.
`0.1.0` or `0.1.0-dev.1`). Setting `VICTORY_BUILD_LABEL` stamps the clean
release version onto the in-game F6 HUD and hides developer-only panels in lean
release builds.

---

## 2. Branching Model (`dev` -> `main`)

Hotline maintains two long-lived branches:

- **`main` (protected):** Stable, verified releases only. No direct daily commits
  or experimental switches land here. Promotions arrive cleanly from `dev` on
  tagged releases after all offline and live A/B gates pass.
- **`dev` (integration branch):** All daily engineering, feature work, upstream
  ports, and bugfix pull requests target `dev`. Every PR must pass GitHub
  Actions CI (`cargo xtask policy`, workspace checks, correctness clippy, and
  hardware-independent tests) before merge.

```text
feature/* or fix/*  --->  PR to dev (CI green + review)
                              |
                              v
                  dev (offline gate + live A/B + visual check)
                              |
                              v
                 Release promotion PR to main + tag vX.Y.Z
```

---

## 3. Hard Production Invariants

These rules are non-negotiable for every Hotline release:

1. **Default-OFF Staging for New Optimizations**
   - Every new optimization or behavioral experiment starts **default-OFF**
     behind a registered `VICTORY_*` switch (`victory_core::launch_var!` for
     launch-only switches, or `Live` / `Custom` in `crates/victory-gpu/src/` for
     live switches).
   - Never add undocumented environment reads to `docs/switches-unregistered.txt`;
     that list only shrinks.

2. **Four-Part Promotion Gate (Before Flipping Any Switch to Default)**
   - **(a) Offline Gate Green:** `scripts/verify-release-gate.ps1` passes with
     zero failures, including `cargo xtask policy`.
   - **(b) Independent Code Review:** Separate reviewer verifies memory safety,
     race/hazard handling, fallback behavior, and clean-room compliance.
   - **(c) Live A/B Proof:** At least **3 interleaved live A/B launches**
     (`OFF / ON / OFF / ON / OFF / ON`, >= 60 s steady samples each) at a fixed
     spot and clock per [HOW-WE-MEASURE.md](HOW-WE-MEASURE.md), showing a
     draw-normalized win in **`ms/1k draws`** and **`prep/1k draws`** clearly
     above control noise.
   - **(d) Human Visual Parity Check:** Side-by-side frame captures
     (`capture_frames`) verifying clean faces, shadows, RT interiors, water,
     hair, clouds, and glass with zero stretching, flicker, or blackouts.

3. **Batched Shader-Compiler Drops**
   - Any edit under `crates/victory-shader/` or `crates/victory-gpu/src/shader_cache.rs`
     changes `VICTORY_TRANSLATOR` and invalidates users' translated shader
     caches.
   - Batch shader-compiler changes into planned `MINOR` or pre-release drops
     rather than scattering them across patch releases.
   - Content-addressed PSO naming (commit `dc31a059`) preserves unchanged
     pipelines whenever individual shaders stay identical.
   - When adding launch variables read only by `victory-shader` or
     `shader_cache.rs`, declare `victory_core::launch_var!` in
     `crates/victory-gpu/src/switches.rs` so unrelated registry edits never
     rekey the translator.

4. **Data Safety, RT Copy-Back & Privacy Defaults**
   - **Automatic save backups:** Every launch backs up saves to
     `bvh-runs\data-9376-backup\%TS%` before starting the title.
   - **Hard RT safe-copy guarantee:** Under ray-traced lighting (`rt`), Hotline
     always enforces `VICTORY_UNIFIED_BACK=0` and `VICTORY_LATE_WAIT_LISTS=32`,
     even if `fastcopy` is passed. No shipped preset in `play-hotline/presets/`
     may override either variable (enforced by automated tests in
     `release_defaults` and launcher integration tests).
   - **Strict zero-telemetry / offline runtime:**
     - `VICTORY_CONTROL=0` by default (local control port is opt-in via
       `play-hotline\my-settings.txt`).
     - `VICTORY_DISCORD_APP_ID=0` by default (Discord Rich Presence is opt-in
       via `play-hotline\discord-app-id.local.txt`).
     - Runtime performs **zero** outbound network requests. The only tool that
       touches the internet is the explicitly user-invoked
       `play-hotline\Get-DLSS.cmd`, which downloads official NVIDIA Streamline
       binaries directly from NVIDIA.

5. **Transparent Hardware Labeling**
   - Release notes and presets always distinguish between the **measured
     flagship rig** (`RTX 4090 + i9-13900K + 64 GB DDR5`, Series X + RT ON at
     2560x1440) and hardware-tier presets marked `# status: untested` awaiting
     community A/B verification (see [HARDWARE-PROFILES.md](HARDWARE-PROFILES.md)).
   - Never claim a tier is verified without matched-scene measurements and
     visual checks on real hardware of that tier.

6. **Strict Clean-Room Packaging (`docs/asset-policy.md`)**
   - Release archives contain **zero** game files, **zero** proprietary assets,
     **zero** vendor DLLs (`sl.*.dll`, `nvngx_*.dll`), and **zero** local logs
     or personal config files (`my-settings.txt`, `discord-app-id.local.txt`).

---

## 4. Standardized Release Notes & `CHANGES.md` Template

Copy and fill out this template for every GitHub Release and corresponding
`CHANGES.md` entry:

```markdown
## vX.Y.Z — <Short Milestone Title> (YYYY-MM-DD)

### Headline Summary
<2–4 sentences summarizing the user-visible impact, target hardware focus, and whether this is a dev pre-release, RC, or stable release.>

### Measured Performance
> Measured on **NVIDIA GeForce RTX 4090 (24 GB, ReBAR ON) + Intel Core i9-13900K (8P+16E) + 64 GB DDR5**, Windows 11 24H2, **Series X + RT ON (`x rt`), 2560x1440**, DLSS Quality. Methodology: [docs/HOW-WE-MEASURE.md](docs/HOW-WE-MEASURE.md). Other hardware tiers marked `untested` in `play-hotline/presets/` await community verification.

| Scene / Mode | Baseline (`ms/frame`) | This Release (`ms/frame`) | `ms / 1k draws` Delta | `prep / 1k draws` Delta | Visual Check |
|---|---:|---:|---:|---:|---|
| Fixed spot `x rt` (1440p) | — | — | — | — | Pass (faces/shadows/RT/water/hair/glass) |
| Fixed spot `x raster` (1440p) | — | — | — | — | Pass |

### New Features & Switches
- **`VICTORY_EXAMPLE_SWITCH`** *(default: `0`)* — concise description of what it does and how to test it.

### Fixes
- Concise description of each fix and the symptom it resolves.

### Known Issues
- List active limitations or hardware tiers still marked `untested`.

### Cache & Upgrade Notes
- **Shader cache (`VICTORY_TRANSLATOR`):** Unchanged (drop-in upgrade) / **Changed** (first launch rebuilds shaders; run `play-hotline\Warm-hotline.cmd` to pre-warm).
- **Save files:** Automatically backed up to `bvh-runs\data-9376-backup\<timestamp>` on every launch.
- **DLSS / Streamline:** Not bundled; run `play-hotline\Get-DLSS.cmd` once if not already installed.

### Verification Checksums (SHA-256)
```text
<sha256>  Hotline-vX.Y.Z-win64.zip
```

### Credits
Full upstream and community attributions live in [CREDITS.md](CREDITS.md).
```

---

## 5. Step-by-Step Release Checklist

Run every command from the repository root (`Hotline\`):

1. **Confirm clean branch & version state**
   - Ensure `dev` is green in GitHub Actions CI and all intended commits are
     merged.
   - Update `CHANGES.md` using the template above and verify `CREDITS.md`
     credits any newly ported community work.
   - For a stable `vX.Y.Z` release, open a promotion PR from `dev` to `main` and
     wait for CI to pass on `main`.

2. **Run the full local pre-release verification gate**
   ```powershell
   powershell -NoProfile -ExecutionPolicy Bypass -File scripts\verify-release-gate.ps1
   ```
   Every check (asset policy, UI branding hygiene, core/shader/GPU/HLE/launcher
   tests, MCP server tests) must report `PASS`.

3. **Build and package the labelled release archive**
   ```powershell
   powershell -NoProfile -ExecutionPolicy Bypass -File scripts\pack-release.ps1 -Version "0.1.0" -RunGate
   ```
   This sets `VICTORY_BUILD_LABEL=0.1.0`, compiles lean `victory.exe` and the
   GUI launcher (`Hotline.exe`), verifies zero game files or vendor DLLs entered
   staging, and writes:
   - `out\releases\Hotline-v0.1.0-win64.zip`
   - `out\releases\Hotline-v0.1.0-win64.sha256`

   Because `/out/` is git-ignored, packaged artifacts never pollute `git status`
   or trigger `cargo xtask policy`.

4. **Smoke-test the unpacked release zip**
   - Extract `Hotline-v0.1.0-win64.zip` to a clean temporary folder outside the
     repository.
   - Confirm `Hotline.exe` detects `play-hotline\`, shows the expected hardware
     tier preset, and starts cleanly.
   - Confirm the F6 HUD displays `0.1.0` (with dev-only panels hidden) and
     verify save backup creation in `bvh-runs\data-9376-backup\`.

5. **Tag and publish**
   - Create and push the annotated git tag (`v0.1.0` on `main`, or
     `v0.1.0-dev.1` on `dev`).
   - Publish the GitHub Release attaching `Hotline-v0.1.0-win64.zip` and
     `Hotline-v0.1.0-win64.sha256` along with the completed release notes.
   - Mark `-dev.N` and `-rc.N` releases as **Pre-release** on GitHub.
