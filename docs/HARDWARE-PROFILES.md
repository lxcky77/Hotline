# Hotline Hardware Profiles

Hotline automatically inspects the local PC at launcher startup (offline, zero
network calls) and selects the right preset stack from `play-hotline/presets/`.
You can override Automatic at any time in the launcher window or layer your own
overrides in `play-hotline/my-settings.txt`.

---

## How Hardware Detection Works

At startup, the Hotline launcher queries four local Windows APIs:

1. **GPU Adapter & Dedicated VRAM (DXGI)**
   - Calls `IDXGIFactory6::EnumAdapterByGpuPreference` with
     `DXGI_GPU_PREFERENCE_HIGH_PERFORMANCE` (falling back to
     `IDXGIFactory1::EnumAdapters1`, picking the non-software adapter with the
     largest `DedicatedVideoMemory`).
   - Reads the adapter name, PCI vendor ID (`0x10DE` = NVIDIA, `0x1002`/`0x1022`
     = AMD, `0x8086` = Intel), and dedicated VRAM in MB (`card_mb`).
2. **Installed System RAM**
   - Calls `GetPhysicallyInstalledSystemMemory` (falling back to
     `GlobalMemoryStatusEx`).
3. **CPU Cores, Threads, and Hybrid P/E Topology**
   - Calls `GetLogicalProcessorInformationEx(RelationProcessorCore)` across all
     processor groups.
   - Reads each physical core's `EfficiencyClass` and computes
     `hybrid_split(&classes)`: the highest efficiency class counts as
     performance cores (`p_cores`), and every lower class counts as efficiency
     cores (`e_cores`). Non-hybrid CPUs report `(0, 0)`.
4. **Windows Build Number**
   - Calls `RtlGetVersion` (ignores compatibility manifests) to report the real
     Windows build number.

Nothing is sent over the network. If any query fails, the field stays `0` /
empty and selection safely falls back to the default profile.

---

## Auto-Selection Rules

### 1. GPU Tier Selection

For **NVIDIA GPUs (`vendor == 0x10DE`)** with known VRAM:

| Condition | Selected Preset(s) |
|---|---|
| `card_mb >= 20,000`, card name contains `4090` or ` ada`, and CPU has `p_cores >= 8 && e_cores >= 16` | `nvidia-24gb` -> `rtx4090-13900k` |
| `card_mb >= 20,000` (any other 24 GB+ NVIDIA GPU or non-flagship CPU, e.g., RTX 3090 / 5090 / 4090 on non-hybrid CPU) | `nvidia-24gb` |
| Rounded VRAM `>= 14 GB` and `< 20,000 MB` (e.g., RTX 4080 / 5080 / 4070 Ti SUPER) | `nvidia-16gb` |
| Rounded VRAM `10..=13 GB` (e.g., RTX 4070 / 3060 12 GB / 3080 10 GB) | `nvidia-12gb` |
| Rounded VRAM `<= 9 GB` (e.g., RTX 4060 / 3070 / 3060 Laptop) | `nvidia-8gb` |

For **AMD / Intel GPUs** or unknown VRAM:

| Condition | Selected Preset |
|---|---|
| Known VRAM `<= 8 GB` | `8gb-card` (when present) or `16gb-card` fallback |
| Otherwise | `16gb-card` (General PC default) |

### 2. Low-RAM Overlay

If installed RAM is `<= 16 GB` (`ram_mb > 0 && gb(ram_mb) <= 16`), `16gb-ram`
is appended **after** the GPU preset so its memory caps win.

### 3. Merge Order (Later Wins)

When you click **PLAY**, the launcher merges settings in strict order and writes
`bvh-runs/launcher-applied-settings.txt`:

1. Selected hardware preset(s) in order (e.g., `nvidia-24gb.txt`, then
   `rtx4090-13900k.txt`, then `16gb-ram.txt` if applicable)
2. CPU-derived helper thread counts (`VICTORY_WIDE_THREADS`,
   `VICTORY_PSO_EXTRA_WORKERS`, `VICTORY_THIN_THREADS`)
3. `play-hotline/my-settings.txt` (your personal overrides; always wins)

The `.cmd` launcher applies the generated settings file after its built-in
defaults, filtering every line with a strict `VICTORY_[A-Z0-9_]+=` allowlist.

---

## Critical Safety Invariant

Because the launcher settings file is applied **after** the launcher's `rt`
safety lines:

- **NO shipped preset file may ever set `VICTORY_LATE_WAIT_LISTS` or
  `VICTORY_UNIFIED_BACK`.**
- Ray-traced lighting (`rt`, Hotline's default) always requires
  `VICTORY_UNIFIED_BACK=0` and `VICTORY_LATE_WAIT_LISTS=32` to avoid lighting
  flicker and character stretching.
- This invariant is enforced automatically by the launcher integration test
  suite (`no_preset_sets_late_wait_lists_or_unified_back`).

---

## Shipped Tiers in `play-hotline/presets/`

| File | Title | Active Settings | Commented / A/B-Pending Slots |
|---|---|---|---|
| `rtx4090-13900k.txt` | NVIDIA flagship: RTX 4090 + i9-13900K (Phase 1) | `VICTORY_DISPLAY_MODE=2560x1440`, `VICTORY_DLSS_MODE=quality`, `VICTORY_OWN_CPUS=auto`, `VICTORY_PSO_EXTRA_WORKERS=8`, `VICTORY_TITLE_PREWARM_COUNT=3584`, `VICTORY_SKIP_VIEW_ASK=1`, `VICTORY_CARD_BUFFER_HEAPS=1`, `VICTORY_TITLE_BUFFER_HEAPS=1` | `VICTORY_OWN_CPUS=hybrid`, `VICTORY_CARD_BUFFERS_MB=2048`, `VICTORY_WINDOWS_BAR_MB=3072`, `VICTORY_TEXTURE_HELD_CAP=256`, `(pending) VICTORY_WATCH_SKIP_CARD=1`, `(pending) VICTORY_HW_RT=1` |
| `nvidia-24gb.txt` | NVIDIA 24 GB+ (RTX 3090 / 4090 / 5090) | `VICTORY_DLSS_MODE=quality` | `VICTORY_CARD_BUFFERS_MB=2048`, `VICTORY_WINDOWS_BAR_MB=3072` |
| `nvidia-16gb.txt` | NVIDIA 16 GB (RTX 4080 / 5080 / 4070 Ti SUPER) | *(none — uses launcher defaults judged on RTX 5080 16 GB)* | *(none)* |
| `nvidia-12gb.txt` | NVIDIA 12 GB (RTX 4070 / 3060 12 GB) | `VICTORY_CARD_BUFFERS_MB=768` | `VICTORY_CARD_ROOM_FOR_TARGETS_MB=2048` |
| `nvidia-8gb.txt` | NVIDIA 8 GB (RTX 4060 / 3070 class) | `VICTORY_SWEEP_UNMAPPED=1`, `VICTORY_CARD_BUFFERS_MB=1024`, `VICTORY_CARD_ROOM_FOR_TARGETS_MB=1536` *(Series S only)* | *(none)* |
| `16gb-ram.txt` | 16 GB RAM | `VICTORY_LOW_RAM=1`, `VICTORY_OTHER_COUNT=1`, compact pools (`LIST_POOL_BIG=0`, `MAPPED_CACHE=0`, `UPLOAD_POOL=0`, `TEXTURE_KEEP=0`, `UPLOAD_AHEAD=0`, `LAZY_COMPARE_MB=0`, `SNAPSHOT_POOL=64`, `SCRATCH_SPARE_MB=128`, `TEXTURE_HELD_CAP=128`), `PIPELINE_PRESSURE=1`, `PRESSURE_PHYSICAL=1`, `SWEEP_UNMAPPED=1`, `SWAP_BUFFERS=2`, `PIPELINE_WORKERS=8` | `VICTORY_WINDOWS_BAR_MB=3072` |
| `16gb-card.txt` | General PC (default) | *(none — launcher defaults + CPU thread counts)* | *(none)* |

---

## Testing Profiles Offline & Customizing

- **Custom overrides:** Click **Edit settings** in the launcher window (or
  create `play-hotline/my-settings.txt`) with one `VICTORY_NAME=VALUE` per line.
  Use `# console: s` or `# console: x` directly before a line to scope it to one
  console mode. An empty value (`VICTORY_NAME=`) unsets that variable.
- **Simulated hardware snapshots:** Pass
  `--snapshot-hw <card GB>,<RAM GB>,<cores>,<threads>[,<P cores>,<E cores>[,nvidia|amd|intel]]`
  to the launcher window to inspect what Automatic picks for any target machine
  (for example, `24,64,24,32,8,16,nvidia` for the Phase 1 flagship rig).
