# Contributing to Hotline

Thanks for helping make **Hotline** faster, more accurate, and easier to run
across every PC tier. Please read the project rules below before opening an
issue or pull request.

---

## Key Project Documents

| Guide | Read this when you want to... |
|---|---|
| [docs/BUILDING-AND-TESTING.md](docs/BUILDING-AND-TESTING.md) | Set up the pinned Rust toolchain, build `victory.exe` / launcher, and run the offline test matrix |
| [docs/RELEASING.md](docs/RELEASING.md) | Understand `dev` -> `main` promotion, SemVer tags, and production invariants |
| [docs/HOW-WE-MEASURE.md](docs/HOW-WE-MEASURE.md) | Run reproducible draw-normalized A/B benchmarks and visual parity checks |
| [docs/DEBUGGING-AND-TRIAGE.md](docs/DEBUGGING-AND-TRIAGE.md) | Diagnose crashes, TDRs, VRAM pressure, RT defects, or visual glitches |
| [docs/HARDWARE-PROFILES.md](docs/HARDWARE-PROFILES.md) | Understand auto-detected hardware tiers and verify `untested` Phase 2 presets |
| [docs/UPSTREAM-RADAR.md](docs/UPSTREAM-RADAR.md) | Evaluate and credit fixes ported from the broader PC-port ecosystem |
| [docs/asset-policy.md](docs/asset-policy.md) | Review **Rule #1** (clean-room asset policy, enforced by `cargo xtask policy`) |

---

## Non-Negotiable Rules

1. **Rule #1 — Strict Clean-Room Policy (`docs/asset-policy.md`)**
   - **Zero** game files, proprietary assets, vendor DLLs (`sl.*.dll`,
     `nvngx_*.dll`, `D3D12Core.dll`), shader dumps, or third-party title names
     and trademarks may ever enter git, commit messages, docs, or issues.
   - Every committed file must be under **640 KiB** and use an allowlisted text
     extension (verified automatically by `cargo xtask policy`).
   - Run `cargo xtask install-hooks` immediately after cloning so the
     pre-commit hook checks every commit locally.

2. **Target `dev`, Not `main`**
   - Open all feature, optimization, preset, and bugfix PRs against **`dev`**.
   - `main` only receives verified release promotions from `dev`.

3. **New Optimizations Start Default-OFF Behind a Registered Switch**
   - Every new optimization or experimental behavior must start **default-OFF**
     and be declared through the switch registry (`victory_core::launch_var!` or
     `Live` / `Custom` in `crates/victory-gpu/src/`).
   - Never add new names to `docs/switches-unregistered.txt`.
   - Do not flip a switch to default until it passes the offline gate, code
     review, >= 3 interleaved live A/B launches with draw-normalized wins
     (`ms/1k draws` and `prep/1k draws`), and a human visual parity check.

4. **Preserve Non-Negotiable Safety & Privacy Invariants**
   - Never override `VICTORY_UNIFIED_BACK` or `VICTORY_LATE_WAIT_LISTS` inside
     any shipped preset under `play-hotline/presets/`.
   - Keep `VICTORY_CONTROL=0` and `VICTORY_DISCORD_APP_ID=0` as defaults, and
     keep the runtime strictly offline with zero telemetry.
   - Never run `cargo fmt` blindly across the entire repository; format only
     the code you write so diffs stay small and readable.

5. **Respect Shader-Cache Stability**
   - Changes under `crates/victory-shader/` or `shader_cache.rs` rekey users'
     compiled shader caches (`VICTORY_TRANSLATOR`). Keep unrelated refactors
     out of those paths and note any cache impact clearly in your PR.

---

## Pull Request Workflow

1. Fork or branch off `dev` (`git checkout -b feat/short-name dev`).
2. Keep changes focused and well-tested. Add unit tests for new logic, and
   pass `-- --test-threads=1` for `victory-gpu` suites that touch process-global
   environment switches.
3. Run the local verification gate before pushing:
   ```powershell
   powershell -NoProfile -ExecutionPolicy Bypass -File scripts\verify-release-gate.ps1
   ```
4. If your PR changes a default setting or performance path, include your
   measured A/B table (`ms/frame`, `ms/1k draws`, `prep/1k draws`, rig specs)
   and visual parity notes in the PR description.
5. If your change ports an idea or fix from an external repository, cite the
   author, repository, and PR/commit in both the commit message and
   [`CREDITS.md`](CREDITS.md).

---

## Helping Verify Phase 2 Hardware Tiers

Have an RTX 30/40/50 8 GB, 12 GB, 16 GB, or 24 GB card, a 16 GB RAM system, or
an AMD/Intel GPU? Use the **Hardware Tier Verification Report** issue template
to submit matched-scene telemetry and visual checks so we can promote
`untested` presets in `play-hotline/presets/` to `tested`.
