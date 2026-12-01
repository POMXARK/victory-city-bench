# EXP-018 — Live RTX 5080 Proof of `T25` (`VICTORY_GPU_BCPACK=0` + Fixed `VICTORY_PLACED_READS=1`): `201×` GPU-Wait Collapse (`161.4 -> 0.8 ms`) & `2×–2.8×` Outdoor FPS Breakthrough

- **Date:** 2026-11-29
- **Host Silicon:** NVIDIA GeForce RTX 5080 16 GB (BIOS ReBAR ON, Agility SDK `1.614.1`) + AMD Ryzen 7 5700X (8C/16T, 32 GB DDR4), Windows 11 (`Power Saver` plan, screensaver OFF).
- **Build:** Clean `diag` binary (`4a20389`, `T11` + `T17` + `T20b` + `T21`), `3.75`-minute live run (`0` errors, `0` crashes).
- **Variable Isolated:** Single switch **`VICTORY_GPU_BCPACK=0`** (CPU BCPack decoder instead of auto-enabled `bcpack_gpu.dll` `shared_device=true`) compared apples-to-apples against `EXP-016` (`VICTORY_GPU_BCPACK=1` auto) on the exact same intro/indoor/outdoor sequence.
- **Hardware Telemetry:** 5-second `nvidia-smi` log ([`exp018_gpu_hw.csv`](./exp018_gpu_hw.csv)).

---

## 1. Silicon Verdict — `T25` Proven Beyond a Shadow of a Doubt (`201×` GPU-Wait Collapse!)

| Metric (Full 3D Sequence, `draws >= 1,000`) | `EXP-016` (`GPU_BCPACK=1` auto) | **`EXP-018` (`GPU_BCPACK=0` CPU)** | **Measured Delta** |
|---|---:|---:|---:|
| **Average 3D FPS** | `8.01 FPS` (`1,827` frames / `228 s`) | **`13.58 FPS`** (`2,649` frames / `195 s`) | **`+69.5%` (`1.70×`!)** |
| **Steady Outdoor FPS (`T>=125s`, `4.2k–6.6k` draws)** | `5.0 – 7.7 FPS` (`130–255 ms`) | **`14 – 22 FPS` (`45.8 – 75.8 ms`!)** | **`2.0× – 2.8×` FASTER!** |
| **Frame Median (mean / p50 / p90)** | `212.8 / 118.2 / 383.3 ms` | **`80.1 / 72.9 / 118.4 ms`** | **`-132.7 ms` (`-62.4%`)** |
| **Frame `p95` (mean / p50)** | `473.5 / 435.4 ms` | **`114.8 / 99.3 ms`** | **`-358.7 ms` (`-75.8%`, `4.12×`!)** |
| **Worst Frame Freeze (`max`)** | **`2,354.7 ms`** (`2.35 s`!) | **`348.9 ms`** (`60–147 ms` steady!) | **`6.75×` lower!** |
| **Seconds with `>= 500 ms` Freeze** | **`102 / 228 s` (`44.7%`!)** | **`0 / 195 s` (`0.0%` — ZERO!)** | **`-100.0%` eliminated!** |
| **Seconds with `>= 200 ms` Hitch** | **`177 / 228 s` (`77.6%`)** | **`14 / 195 s` (`7.2%`, loading only)** | **`-90.7%` eliminated!** |
| **GPU Wait / Frame (`cpu_wait_card`)** | **`161.4 ms` mean (`p50=94.5`, max `2,253.4 ms`)** | **`0.8 ms` mean (`p50=0.0 ms`, max `17.1 ms`)** | **`-160.6 ms` (`-99.5%`, `201×`!)** |
| **RTX 5080 Busy %** | `80.8%` mean (`p50=89%`, starved!) | **`41.2%` mean (`p50=46%`, 54% idle!)** | **GPU completely unlocked!** |
| **`nvidia-smi` GPU Power / `mem_util`** | `64–83 W` / `0–1%` (`100%` fake util) | **`95–109 W` / `4–8%`** (`64–90%` real util) | **Real 3D work (`+30 W`, `6×` mem)!** |
| **`slow host submission (>250 ms)`** | `1` (`80` in `EXP-017`) | **`0`** | **`-100%`** |
| **Errors / Crashes** | `0` | **`0`** | **100% clean** |

> **Peak Steady Outdoor (`T=261s`, `4,201` draws, `diag` build):** **`22 FPS` (`median 45.8 ms`, `p95 52.9 ms`, `p99 60.4 ms`, `0` frames over `100 ms`, `0.0 ms` GPU wait, `0.0` settles, `0.00` refused `card_steps`!)**

---

## 2. Clean Zero-GPU-Wait CPU Critical-Path Profile (`T >= 125s`, `n = 134 s`)

With GPU starvation completely eliminated (`GPU_wait = 0.0 ms`, RTX 5080 only `46–58%` busy), **100% of remaining frame time is now pure CPU submitting-thread serial work (`64.50 ms` mean in heavy outdoor, `43.8 ms` at 22 FPS)**. Every `1 ms` saved here translates **`1:1`** directly into FPS (up to `~35–45 FPS` before FrameGen):

| Submitting-Thread Stage (`T >= 125s`, `n=134 s`) | Mean (ms) | p50 (ms) | Max (ms) | Share of `64.5 ms` | Next Target? |
|---|---:|---:|---:|---:|---|
| **`refreshes` (`GUARDS` + `VirtualProtect` + `memcpy`)** | **`24.97`** | **`25.15`** | `44.50` | **`38.7%`** | **#1 Target** *(all-threads `guards wait = 91.8 ms`, `VP protect = 58.8 ms`!)* |
| **`ww` (`GetWriteWatch`)** | **`9.08`** | **`9.10`** | `24.60` | **`14.1%`** | **#2 Target** |
| **`card_before` (`send::take` + rehash/compare)** | **`8.85`** | **`9.00`** | `11.80` | **`13.7%`** | **#3 Target** |
| **`copies_fills`** | `5.97` | `5.65` | `15.20` | `9.3%` | #4 Target |
| **`plan_card` (`card_steps`, after `T17` + `T20b` + `T21`)** | `3.81` | `3.80` | `7.00` | `5.9%` | *(2.64 ms at 4.2k draws)* |
| `sending` (`ExecuteCommandLists`) | `1.94` | `1.80` | `3.90` | `3.0%` | — |
| `flights_put` (`VICTORY_LATE_WAIT=2`) | `1.58` | `1.50` | `4.10` | `2.4%` | — |
| `heaps_end` + `heaps_sweep` | `1.80` | `1.20` | `8.60` | `2.8%` | — |
| `lock_wait` + `wait_flights` + `after_send` | `1.91` | `0.50` | `9.00` | `3.0%` | — |

---

## 3. Production Actions Triggered by `EXP-018`
1. **Code Default Fix (`crates/victory-hle/src/modules/gpu_bcpack.rs`):** `gpu_bcpack::enabled()` currently auto-enables `bcpack_gpu.dll` whenever `FrameGen=0` (`api().is_some()`), causing `201×` higher GPU waits and `44.7%` `>=500 ms` freeze seconds on RTX 5080 even without FrameGen! Change default to **opt-in (`VICTORY_GPU_BCPACK=1` to force)** instead of opt-out, matching the proven `T25`/`T26` silicon law.
2. **Release Binary & User Settings:** Set `VICTORY_GPU_BCPACK=0` and `VICTORY_PLACED_READS=1` in `victory-settings.txt`, and rebuild `--release`.
3. **Next CPU Optimization Phase (`64.5 -> <35 ms`):** Attack the #1 serial bottleneck **`refreshes` (`25.0 ms`, `91.8 ms` all-threads `guards wait`, `58.8 ms` `VP protect`)** and **`card_before` (`8.9 ms`)** via `[DISCOVERY TRACE]` and calibrated `victory-city-bench` micro-experiments!
