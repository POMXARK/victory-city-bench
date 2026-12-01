# SIM-003: Bindless Texture-Queue Partial-Mip Starvation

- **Status:** `VERIFIED (RTX 5080)`
- **Simulation Module:** [`src/sim_003_texture_queue_partial_mip_starvation.rs`](../../src/sim_003_texture_queue_partial_mip_starvation.rs)
- **CLI Command:** `victory-city-bench.exe --sim texture_queue_partial_mip_starvation [--broken | --fixed] [--json-out <path>]`
- **Hardware Telemetry JSON:** [`sim003_rtx5080.json`](./sim003_rtx5080.json)

## 1. Live Telemetry Origin (Anonymized)

Observed in live console-to-PC D3D12 3D captures on NVIDIA GeForce RTX 5080 16 GB + Ryzen 7 5700X:

- **Bindless Descriptor Queue State (5-second steady-state 3D window, 56 frames):**
  - `22,614` total bindless texture slots in queue; `11,725` slots due simultaneously (`8,953` already-uploaded speculative rechecks + `2,772` never-uploaded `resource=none` fresh slots).
  - `106 / 106` texture passes (`56` frame passes at `9.57 ms/pass` + `50` early passes at `12.16 ms/pass`) terminated at their time budget (`at_time = 100%`, `0` stopped at byte cap).
  - `8,836 / 22,834` inspected slots (`38.7%`) were speculative rechecks (`again`) — `99.9%+` unchanged — costing `5.8 µs/slot` (`48 KiB` fingerprint) while only `5,410` fresh uploads completed (`~180 µs/upload`), pushing mean first-upload latency to **`61.3` frames (`145` frames max)**.
- **Exact Starved Probe Resource Signature:**
  - `1024x1024`, `DXGI_FORMAT_BC1_UNORM` (format `71`), `9` mip levels, `view_levels = 1+8` (`first_mip = 1`).
  - Guest residency: `mapped = 176,128 / 700,416 B` (exact byte count of resident mip tail `1..8`: `512x512..4x4`; mip `0` = `524,288 B` unmapped).
  - Queue state `28` frames after descriptor write: `resource = none`, `due = now`, `looks = 0`, `part_mapped = 0`, `recheck = false`.
  - Visual effect: shader binds a neutral `0.50` gray placeholder over surfaces whose resident mip tail (`1..8`) is already 100% mapped and uploadable in guest RAM.

## 2. Root Cause Analysis

1. **Strict Priority Inversion (`again` ahead of `fresh`):**
   - The due-slot scheduler places 100% of already-uploaded speculative recheck slots (`again`, up to `4,096`) strictly ahead of never-uploaded `fresh` (`resource=none`) slots.
   - Under time-capped passes (`9.57 ms` + `12.16 ms`), speculative rechecks consume the pass budget before `fresh` entries are reached.
2. **Dead-Middle Backlog Trap & Unprioritized Mip Tails:**
   - The `fresh` lane interleaves newest and oldest entries `50/50` without distinguishing fast, small streaming mip-tail views (`first_mip > 0`, `176 KiB`) from heavy full-mip background textures (`1–16 MiB`).
   - Mid-burst streaming mip-tail descriptors remain stranded at `looks = 0` for `28–145` frames while displaying neutral `0.50` gray placeholders.

## 3. Verified Fix Architecture (`--fixed`)

1. **Fresh-First Scheduling:** Prioritize never-uploaded `fresh` (`resource=none`) slots ahead of speculative `again` rechecks.
2. **Mip-Tail Fast Lane (`3:1`):** Within `fresh`, prioritize streaming mip-tail views (`first_mip > 0`, newest-first for instant pop-in) merged `3:1` with full-mip `fresh` entries (oldest-first for bounded worst-case latency).
3. **Bounded Anti-Starvation Recheck Interleave (`7:1`):** Interleave `1` speculative `again` recheck after every `7` `fresh` slots starting immediately at slot `7` (and `100%` of remaining budget when `fresh` is empty), guaranteeing forward progress for dynamically painted textures on every time-capped pass.

## 4. RTX 5080 Hardware Verification Results

Measured on **NVIDIA GeForce RTX 5080** (`sim003_rtx5080.json`, 60-frame streaming simulation + live D3D12 `DXGI_FORMAT_BC1_UNORM` `512x512` upload & HLSL compute shader sample):

| Mode | Probe `looks` @ `T+28` | Resource @ `T+28` | Probe Latency | Fresh Uploaded (60f) | `again` Rechecks (60f) | Max Fresh Latency | Sampled GPU RGB @ `T+28` | Neutral Gray? | GPU Upload+Sample | Verdict |
|---|---:|---|---:|---:|---:|---:|---|---|---:|---|
| `--broken` | `0` | `NONE` | `STARVED` (>28f) | `616` | `199,037` | `60f` (cap) | `(0.502, 0.502, 0.502)` | **YES** | `1668 µs` | `PASS` (Red State reproduced) |
| `--fixed` | `1` | `LIVE` | **`0f`** | **`7,260` (`11.8×`)** | **`960` (`16/f`)** | **`25f` (`-58%`)** | **`(0.129, 0.890, 0.776)`** | **NO** | `658 µs` | `PASS` (Green State verified) |

## 5. Production Integration Contract

- Minimal adapter in the bindless descriptor queue scheduler (`Due::ordered` / `TextureQueue`):
  - Track 1-bit `is_mip_tail` (`first_mip > 0`) on queued placed-texture entries.
  - Order `hot` (`sampled_lately`) -> `fresh` (`3:1` mip-tail newest-first : full-mip oldest-first) interleaved `7:1` with speculative `again` rechecks.
  - Runtime opt-out env switch: `VICTORY_FRESH_FIRST=0` (default ON).
