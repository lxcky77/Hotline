# Building and Testing Hotline

This guide covers everything needed to build Hotline from source on Windows, run
the offline verification matrix, and update golden test fixtures or the switch
registry safely.

---

## 1. Prerequisites

| Requirement | Details |
|---|---|
| **OS** | Windows 10/11 x64 (**Windows 11 24H2+** recommended for native Direct3D 12 `GPU_UPLOAD` heaps). |
| **Rust toolchain** | Pinned in [`rust-toolchain.toml`](../rust-toolchain.toml) (`1.98.1`, target `x86_64-pc-windows-msvc`, components `rustfmt` and `clippy`). `rustup` installs it automatically when entering the repo. |
| **C/C++ Build Tools** | Visual Studio Build Tools (MSVC v143+ x64) and Windows 10/11 SDK. |
| **Python 3** | Required to run the local MCP helper tests (`tools/victory-mcp/test_server.py`). |
| **Direct3D 12 Agility SDK** *(optional)* | On Windows builds older than 24H2, place Microsoft's unmodified Agility SDK `D3D12\D3D12Core.dll` beside `play-hotline\victory.exe` to unlock `GPU_UPLOAD` heaps. Never commit DLLs to git. |
| **NVIDIA Streamline / DLSS** *(optional)* | Run `play-hotline\Get-DLSS.cmd` once to download official NVIDIA Streamline binaries into `%LOCALAPPDATA%\victory\nvidia-sdk`. Without them, Hotline uses the title's built-in temporal upscaler. |

Install the repository's clean-room pre-commit hook right after cloning:

```powershell
cargo xtask install-hooks
```

---

## 2. Building from Source

Always pass `--locked` so builds use the exact dependency versions recorded in
`Cargo.lock`.

### Lean Release Runtime (Play & A/B Benchmarking)

```powershell
cargo build --locked --release -p victory
```

Output: `target\release\victory.exe`. Copy it into `play-hotline\victory.exe` to
run with `play-hotline\Play-hotline.cmd`.

### Diagnostics Release Runtime (Captures & Extended Counters)

```powershell
# Standard release target directory with diagnostics feature enabled (~2 ms/frame overhead):
cargo build --locked --release -p victory --features diagnostics

# Or separate diag profile directory (keeps target\release\ untouched):
cargo build --locked --profile diag -p victory --features diagnostics
```

Do not use diagnostics builds for performance A/B verdicts; reserve them for
frame captures, D3D12 debug/DRED triage, and counter instrumentation.

### Labelled Release Build (`VICTORY_BUILD_LABEL`)

Release builds embed `VICTORY_BUILD_LABEL` into the in-game F6 HUD and suppress
developer-only HUD panels in lean release binaries:

```powershell
$env:VICTORY_BUILD_LABEL = "0.1.0"
cargo build --locked --release -p victory
Remove-Item Env:VICTORY_BUILD_LABEL
```

### GUI Launcher Window

The Win32 launcher binary is built from Cargo package `mangrove`
(`apps/mangrove`) and automatically enters **Hotline** mode when placed beside
`play-hotline\`:

```powershell
cargo build --locked --release -p mangrove
```

Copy `target\release\mangrove.exe` to `Hotline.exe` next to `play-hotline\` (or
use `scripts\pack-release.ps1` to stage everything automatically).

### Offline Shader & PSO Warm-Up

To pre-populate `bvh-runs\cache-hotline-0.1` without opening a game window:

```cmd
:: Warm pipelines previously recorded in the pipeline book (fast)
play-hotline\Warm-hotline.cmd

:: Translate every shader in the title first (~0.7 GB extra cache), then warm pipelines
play-hotline\Warm-hotline.cmd all
```

---

## 3. Offline Verification Test Matrix

Run the entire pre-release gate in one command:

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\verify-release-gate.ps1
```

### Why Some `victory-gpu` Suites Need `-- --test-threads=1`

Several `victory-gpu` tests mutate process-global environment variables
(`VICTORY_*`) or inspect shared static switch state. Running them in parallel
causes cross-test interference. Always pass `-- --test-threads=1` for the suites
marked **single-threaded** below.

| Suite | Command | Threading | Notes |
|---|---|---|---|
| **Asset policy (Rule #1)** | `cargo xtask policy` | n/a | Allowlist, 640 KiB cap, magic bytes, NUL/hex/base64 checks |
| **xtask tests** | `cargo test --locked -p xtask` | default | Includes `repository_passes_policy` |
| **Core** | `cargo test --locked -p victory-core` | default | Switch macros, path guards, core helpers |
| **Formats** | `cargo test --locked -p victory-formats` | default | Texture/BCPack/container codecs |
| **PE loader** | `cargo test --locked -p victory-pe` | default | Executable parsing and relocation logic |
| **Shader translator** | `cargo test --locked -p victory-shader` | default | RDNA2 decode, paired-Wave64 lowering, DXIL emission |
| **HLE runtime** | `cargo test --locked -p victory-hle` | default | Services, DirectStorage, input (`menu_gate`), BVH hooks |
| **GUI launcher** | `cargo test --locked -p mangrove` | default | Hardware detection, preset merge, RT safety invariant |
| **GPU: switches** | `cargo test --locked -p victory-gpu --lib switches -- --test-threads=1` | **single-threaded** | Registry completeness, `switch-order.txt`, golden tables |
| **GPU: release defaults** | `cargo test --locked -p victory-gpu --lib release_defaults -- --test-threads=1` | **single-threaded** | Launcher defaults & RT safe-copy guarantees |
| **GPU: modmenu** | `cargo test --locked -p victory-gpu --lib modmenu -- --test-threads=1` | **single-threaded** | Draw-list goldens & clean-room UI brand checks |
| **GPU: watch** | `cargo test --locked -p victory-gpu --lib watch:: -- --test-threads=1` | **single-threaded** | Write-watch and dirty-range tracking |
| **GPU: host** | `cargo test --locked -p victory-gpu --lib host:: -- --test-threads=1` | **single-threaded** | Host submission, landing, and memory paths |
| **GPU: shadow** | `cargo test --locked -p victory-gpu --lib shadow -- --test-threads=1` | **single-threaded** | Shadow-memory and tracking invariants |
| **GPU: wc_no_back** | `cargo test --locked -p victory-gpu --lib wcnoback -- --test-threads=1` | **single-threaded** | Write-combined no-copy-back rules |
| **GPU: hwrt** | `cargo test --locked -p victory-gpu --lib hwrt -- --test-threads=1` | **single-threaded** | DXR 1.1 HWRT acceleration structures & switches |
| **GPU: bar_windows** | `cargo test --locked -p victory-gpu --lib bar_windows -- --test-threads=1` | **single-threaded** | Resizable BAR window accounting (when present) |
| **GPU: bufferheaps** | `cargo test --locked -p victory-gpu --lib bufferheaps -- --test-threads=1` | **single-threaded** | Placed card/title/BAR buffer heaps & free-lists |
| **GPU: cores** | `cargo test --locked -p victory-gpu --lib cores -- --test-threads=1` | **single-threaded** | Hybrid P/E CPU topology & affinity sets |
| **GPU: pipeline** | `cargo test --locked -p victory-gpu --lib pipeline:: -- --test-threads=1` | **single-threaded** | PSO cache keys, workers, prefetch ordering |
| **GPU: streamline** | `cargo test --locked -p victory-gpu --lib streamline -- --test-threads=1` | **single-threaded** | DLSS / Frame Gen state machine & re-arm |
| **MCP tooling** | `python -m unittest tools/victory-mcp/test_server.py` | default | Local control-port client unit tests |

> **CI Note:** GitHub Actions `windows-latest` runners have no discrete GPU
> (software WARP only). CI runs the hardware-independent subset (`xtask`,
> `victory-core`, `victory-formats`, `victory-pe`, `mangrove`, `victory-gpu`
> `switches` & `release_defaults`, `victory-hle` `menu_gate`, and
> `test_server.py`), plus full workspace compile and `clippy::correctness`
> checks. Run the full local gate on your workstation before tagging releases.

---

## 4. Updating Golden Draw-List Files

The in-frame F8 menu layout is guarded by deterministic draw-list goldens in
`crates/victory-gpu/tests/golden/modmenu-frame/`.

If you intentionally change menu layout, copy, or row ordering:

1. Re-bless the golden files locally:
   ```powershell
   $env:VICTORY_FRAME_GOLDEN_BLESS = "1"
   cargo test --locked -p victory-gpu --lib modmenu -- --test-threads=1
   Remove-Item Env:VICTORY_FRAME_GOLDEN_BLESS
   ```
2. Inspect `git diff crates/victory-gpu/tests/golden/modmenu-frame/` line by line
   to confirm every diff matches your intended UI change and contains zero
   banned strings or layout regressions.
3. Re-run the suite **without** `VICTORY_FRAME_GOLDEN_BLESS` to verify clean
   comparison passes.

---

## 5. Updating the Switch Registry Without Breaking `VICTORY_TRANSLATOR`

Hotline enforces a strict switch registry (`crates/victory-gpu/src/switches.rs`
and `switches/tests.rs`): every `VICTORY_*` environment variable read in the
workspace must be declared unless it is a grandfathered legacy entry in
`docs/switches-unregistered.txt`.

### Adding a New Switch

- **Launch-only switch (read once at startup):**
  ```rust
  victory_core::launch_var!(
      "VICTORY_MY_FEATURE",
      "0",
      "Short description of what this switch controls (1 = on)"
  );
  ```
- **Live toggleable switch (F8 menu / control port):** declare a `Live` static
  at column 0 of its module in `crates/victory-gpu/src/` (or `Custom` in
  `host/modmenu/wired.rs` for hand-wired actions).

### Preserving `switch-order.txt` and `docs/switches-unregistered.txt`

- **`crates/victory-gpu/switch-order.txt`** freezes the original indices of
  legacy switches in the F8 menu and control port. **Do not reorder or delete
  existing entries**; any newly declared switch is automatically appended in
  alphabetical order after the frozen block.
- **`docs/switches-unregistered.txt`** only shrinks. Whenever you add a proper
  `launch_var!` declaration for a legacy variable, remove its line from
  `docs/switches-unregistered.txt`. Never append new variable names there.

### Protecting `VICTORY_TRANSLATOR` (Avoiding Unnecessary Shader-Cache Rekeys)

`crates/victory-gpu/src/shader_cache.rs` hashes the translator sources into
`VICTORY_TRANSLATOR` to key every cached shader on disk.

- **If your new switch is read inside `crates/victory-shader/` or
  `shader_cache.rs`:** place its `victory_core::launch_var!(...)` declaration in
  `crates/victory-gpu/src/switches.rs` (see the top block of `switches.rs`)
  rather than editing translator sources just to register metadata.
- Verify switch-registry tests immediately after editing:
  ```powershell
  cargo test --locked -p victory-gpu --lib switches -- --test-threads=1
  ```
