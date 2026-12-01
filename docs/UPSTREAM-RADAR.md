# Upstream Radar — Ecosystem Tracking & Adoption Rubric

Hotline is an independent, clean-room project, and the broader Direct3D 12
console-compatibility ecosystem moves quickly. This document defines which
external peer repositories Hotline monitors, how to generate a read-only triage
digest with [`scripts/upstream-radar.ps1`](../scripts/upstream-radar.ps1), and
the strict rubric used before porting any external idea.

---

## 1. Tracked Ecosystem Repositories & Leaderboard

| Repository / Tracker | Focus Area | Why Hotline Watches It |
|---|---|---|
| [`Marvisak/VIctory`](https://github.com/Marvisak/VIctory) | Upstream core | Core loader, runtime services, Direct3D 12 backend, and RDNA2-to-DXIL translator foundations. |
| [`trustno1-coder/VIctory-NVIDIA`](https://github.com/trustno1-coder/VIctory-NVIDIA) | NVIDIA & DXR / HWRT | NVIDIA warp/VGPR optimizations, Streamline/DLSS updates, Agility SDK integration, and hardware ray-tracing progress. |
| [`Marsietiss/Mangrove`](https://github.com/Marsietiss/Mangrove) | Measured A/B, launchers & UI/menu | Disciplined A/B measurement passes, Win32 launcher UX, in-frame F8 menu, and pipeline cold-start work. |
| [`TaynanGT/Vice-Tay`](https://github.com/TaynanGT/Vice-Tay) | Runtime & memory/window fixes | Copy-back, write-combined memory tracking, and host memory-window reliability fixes. |
| [`Linox-IDK/LNX-victory`](https://github.com/Linox-IDK/LNX-victory) | NVIDIA 8 GB & RT experiments | Tight VRAM budgets (Phase 2 8 GB tier) and native DXR BVH/query experiments. |
| [`pablogonz12/Scarlight`](https://github.com/pablogonz12/Scarlight) | Cross-platform / sync / profiling | Synchronization primitives, submission profiling, and architectural refactors. |
| [PortWatch Leaderboard](https://portwatch-vi.xyz/#race) | Community benchmark tracker | Public cross-build FPS and milestone visibility across GPU vendors and hardware tiers. |

---

## 2. Cadence & Running `scripts/upstream-radar.ps1`

**Recommended cadence:** Run a radar sweep **weekly** on `dev` and **before
every milestone / `MINOR` release** to avoid duplicating solved root causes.

`scripts/upstream-radar.ps1` is strictly **read-only**: it never modifies
`main`, `dev`, git configuration, or your working tree.

```powershell
# Default: inspect the last 7 days (up to 10 commits per tracked repo) via gh API / git ls-remote
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\upstream-radar.ps1

# Wider lookback saved to a git-ignored report path
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\upstream-radar.ps1 `
    -Days 14 -MaxCommits 15 -OutFile out\radar-digest.md

# Strictly offline dry-run (inspects only already-configured local remotes, zero network calls)
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\upstream-radar.ps1 -NoFetch
```

---

## 3. The 6-Question Adoption Rubric

Every candidate PR, commit, or breakthrough from the radar digest is scored
against six questions and assigned one of four verdicts:

- **`Adopt`** — Clean root-cause fix or measured win; port onto `dev` behind a
  default-OFF `VICTORY_*` switch and schedule A/B verification.
- **`Port with changes`** — Good core idea, but requires cleanup (e.g., adding a
  switch, fixing thread safety, adapting for NVIDIA 32-lane warps or Intel hybrid
  CPUs, or trimming scope).
- **`Watch`** — Promising direction, not yet proven stable or awaiting a
  prerequisite (e.g., DXR 1.1 HWRT traversal or a batched shader-cache drop).
- **`Reject`** — Symptom hack, visual regression, unverified claim, excessive
  maintenance risk, or violates Hotline's clean-room asset policy.

### Rubric Questions

1. **Root cause or symptom workaround?**
   Does the change fix the underlying D3D12, memory-tracking, scheduling, or
   DXIL issue, or does it mask symptoms with magic constants or per-hash hacks?
2. **Survives title & NVIDIA driver updates?**
   Will it keep working across future NVIDIA Game Ready drivers, Windows 11
   builds, and title revisions without brittle byte offsets or driver quirks?
3. **Helps Phase 1 (RTX 4090 + i9-13900K) AND scales cleanly to Phase 2 tiers?**
   Does it improve or stay neutral on our flagship `x rt` 1440p rig while
   scaling safely to 16 GB / 12 GB / 8 GB NVIDIA GPUs, 16 GB RAM PCs, and
   non-hybrid CPUs?
4. **Shader-cache invalidation cost (`VICTORY_TRANSLATOR`)?**
   Does it touch `crates/victory-shader/` or `shader_cache.rs`? If yes, batch
   it into a planned `MINOR` / pre-release drop rather than shipping a surprise
   cache rekey in a patch release.
5. **Maintenance, complexity & conflict cost?**
   How large is the diff, does it respect the 640 KiB file limit and clean
   module boundaries, and can it be unit-tested offline?
6. **Measured on comparable hardware with visual verification?**
   Are there reproducible draw-normalized numbers (`ms/1k draws`,
   `prep/1k draws`) and visual checks (faces, shadows, RT, water, hair, glass),
   or do we need our own 3x interleaved A/B run before trusting the claim?

---

## 4. Attribution & Clean-Room Protocol (GPL-3.0)

Hotline is licensed under **GPL-3.0-or-later** and enforces clean-room
engineering ([asset-policy.md](asset-policy.md)):

1. **Verify clean-room compliance first:** Never import proprietary title data,
   shader dumps, vendor DLLs, or third-party trademarks from any external repo.
2. **Always gate behind a switch first:** Ported performance changes land
   default-OFF behind a registered `VICTORY_*` switch until verified on Hotline
   via our own live A/B and visual check.
3. **Credit in commit messages:** Cite the original repository, author handle,
   and PR/commit hash in the commit message (e.g.,
   `Ported from owner/repo#1234 (commit abcdef12 by @handle)`).
4. **Credit in `CREDITS.md`:** Add a concise entry to [`CREDITS.md`](../CREDITS.md)
   in the same PR or release batch, preserving any existing third-party license
   headers in touched source files.
