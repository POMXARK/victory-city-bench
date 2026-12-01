# EXP-016 — Clean 4.5m Live A/B (`WIDE_SPIN=0` + Fixed `PLACED_READS`, `4a20389`) & Digital-Twin Bench Calibration (`src/exp011.rs`)

- **Date:** `2026-11-29`
- **Host:** NVIDIA GeForce RTX 5080 16 GB (BIOS ReBAR ON, Agility SDK `1.614.1`) + AMD Ryzen 7 5700X (8C/16T, 32 GB DDR4)
- **Build:** `diag` (`D3D12-host-runtime` `feat/v277-diag-opt` `4a20389` — `R47 + T11 + T17 + T20b + T21`)
- **Switches:** Screensaver OFF, `VICTORY_WAIT_RESIDENT=1`, `VICTORY_WIDE_SPIN=0` (default), `VICTORY_AB=10,VICTORY_PLACED_READS` (`265s`, 32 phases `P00–P31`).

---

## 1. Live `EXP-016` Results (`0` Errors, `0` Crashes Across All 32 Phases)

### A. Scene Structure Revealed Clearly (`P13–P14` Indoor vs `P15–P31` Heavy Outdoor/Water)
- **`P13–P14` (Indoor Steady Scene, `~5,014` draws/f):** **`18.9 FPS` (`52.8 ms`), `GPU = 0.0 ms`, `refused = 0.00/f`!** Confirms indoor CPU-bound baseline is intact.
- **`P15–P31` (Heavy Outdoor/Water Scene, `3,064–6,023` draws/f, `17` Paired A/B Phases):**
  - **Crucial Scientific Self-Correction:** Even with `VICTORY_WIDE_SPIN=0` and screensaver OFF, the outdoor scene (`P15–P31`) STILL ran at **`GPU = 66 – 455 ms`** (`5.0 – 7.7 FPS`)! This proves the `200–455 ms` bottleneck in `P15–P31` is on the **RTX 5080 GPU / shader side** (or `Power Saver` PCIe `ASPM=2`), NOT solely `WIDE_SPIN=200`! (Next experiment `EXP-017` runs `VICTORY_GPU_TIMING=1` + `nvidia-smi` clock telemetry to pinpoint the exact GPU pass!)

### B. Paired Same-Scene A/B Verdict on Fixed `VICTORY_PLACED_READS=1` (`T20b`, `P15–P31`, 17 Phases)

| Metric (`P15–P31`, `~4,720` draws/f) | `OFF` (`PLACED_READS=0`, `8` ph) | **`ON` (Fixed `PLACED_READS=1`, `9` ph)** | Delta |
|---|---:|---:|---:|
| Frame Mean (`ms`) | `174.65` (`5.7 FPS`) | **`164.27` (`6.1 FPS`)** | **`-10.38 ms` (`+5.9%` faster!)** |
| **`p90` Frame Spikes (`ms`)** | `459.93` | **`361.21`** | **`-98.71 ms` (`-21.5%` smoother!)** |
| `FltWt` (submit thread waiting for GPU) | `146.79 ms` | **`3.93 ms`** | **`-142.85 ms` (`-97.3%`!)** |
| `BEHIND_PLACED` refusals `/f` | `0.57/f` | **`0.01/f`** (`0` `PLACED_READER`!) | **`-98%`!** |
| `Refreshes` (`ms`) | `17.00` | **`16.12`** | `-0.88 ms` |

---

## 2. Digital-Twin Bench Calibration (`src/exp011.rs` — Matching Real 30-Thread Live Execution!)

To ensure `victory-city-bench` predictions match live game runs 1:1 (eliminating lab-vs-live drift discovered in `EXP-012` and `EXP-015`), `src/exp011.rs` was upgraded and re-verified on RTX 5080 + Ryzen 7 5700X:
1. **Persistent 6-Thread Pool (`Part A`, matching `land::each_under` instead of `thread::scope`):**
   - `A_baseline_persistent6T`: **`0.841 ms/f`** (`1.00×`)
   - `D_unique_cache_1x_CopyDescriptors_with_kept`: **`0.249 ms/f` (`3.37×`, `-0.59 ms`!)** — matches live `EXP-012` (`-0.15..-0.80 ms`) accurately!
   - `E_unique_cache_1x_CopyDescriptors_no_kept_mutex`: **`0.146 ms/f` (`5.76×`, `-0.70 ms`)**
2. **14 Real-Game Background Contention Threads (`Part B2`, simulating `game + THIN + descriptor` on 8C/16T):**
   - **Isolated (`0` bg threads):** `spin=0`: `0.750 ms` | `spin=50`: `1.699 ms` | `spin=200`: `0.078 ms` | `spin=500`: **`0.073 ms`**
   - **Calibrated Live Load (`14` bg threads):** `spin=0`: `1.469 ms` | **`spin=50`: `0.486 ms` (best!)** | `spin=200`: `0.883 ms` | **`spin=500`: `3.064 ms` (`6.3×` starvation collapse!!)**

---

## 3. Next Experiment (`EXP-017`)
Run `VICTORY_GPU_TIMING=1` + `VICTORY_D3D12_DRED=1` + `VICTORY_PLACED_READS=1` + 5-second `nvidia-smi` hardware clock/power/temp logger to identify **which exact GPU shader/pass** (or GPU clock/PCIe state) consumes **`200 – 455 ms`** on the RTX 5080 in the outdoor scene!
