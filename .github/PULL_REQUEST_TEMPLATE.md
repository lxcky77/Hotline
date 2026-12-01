## Summary

<!-- Describe what this PR changes, the root cause addressed, and why it belongs in Hotline. -->

## Type of Change

- [ ] Bug fix (non-breaking)
- [ ] Performance optimization (staged default-OFF behind a registered `VICTORY_*` switch)
- [ ] Default switch promotion (includes 3x interleaved live A/B + visual parity proof below)
- [ ] Hardware profile / launcher / documentation / CI update
- [ ] Ecosystem port (original author/PR/commit cited below and in `CREDITS.md`)

## Checklist

- [ ] **Targets `dev`** (not `main`, unless this is a verified release promotion PR).
- [ ] **New behavior is default-OFF** and declared via `victory_core::launch_var!` or `Live` / `Custom` (no new entries in `docs/switches-unregistered.txt`).
- [ ] **Rule #1 clean-room policy passed:** `cargo xtask policy` green; zero game files, proprietary assets, vendor DLLs, or third-party trademarks; all files < 640 KiB.
- [ ] **Offline tests green:** ran `scripts\verify-release-gate.ps1` (including `-- --test-threads=1` on env-sensitive `victory-gpu` suites).
- [ ] **RT & privacy invariants preserved:** no preset sets `VICTORY_UNIFIED_BACK` or `VICTORY_LATE_WAIT_LISTS`; `VICTORY_CONTROL=0`, `VICTORY_DISCORD_APP_ID=0`, zero runtime network calls.
- [ ] **Shader cache impact noted:** does this touch `crates/victory-shader/` or `shader_cache.rs` (`VICTORY_TRANSLATOR` rekey)? *(Yes / No)*
- [ ] **Attribution complete:** `CREDITS.md` updated if ported from an external repository.

## Measured A/B & Visual Parity (Required if Changing Defaults or Hot Paths)

> Rig: `<GPU + VRAM + ReBAR, CPU, RAM, Windows build>` | Mode: `<x rt 1440p / etc.>` | Launches: `>= 3 interleaved OFF/ON pairs`

| Variant | Median `ms/frame` | `ms / 1k draws` | `prep / 1k draws` | Peak VRAM / Shared | Visual Check |
|---|---:|---:|---:|---:|---|
| Baseline (OFF) | — | — | — | — | Pass |
| Candidate (ON) | — | — | — | — | Pass (faces/shadows/RT/water/hair/glass) |
