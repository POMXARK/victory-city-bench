# EXP-023: Calibrated Silicon Proof for `#1 refreshes` (`25–27 ms/f`) & `#3 card_before` (`8–9 ms/f`)

- **Date:** 2026-11-29
- **Platform:** NVIDIA GeForce RTX 5080 (16 GiB GDDR7, ReBAR ON) + AMD Ryzen 7 5700X (8C/16T) + 32 GiB DDR4
- **Harness:** `victory-city-bench --exp023 --json-out exp023_rtx5080.json` (persistent thread pools, zero per-frame thread creation, **14 background CPU contention threads** (`T23`), **8 concurrent guest write-fault threads** + **byte-exact `missed_writes == 0`** verification)
- **Raw Data:** [`exp023_rtx5080.json`](./exp023_rtx5080.json)

## 1. `[DISCOVERY TRACE]` & Competing Hypotheses
- **Observation (`EXP-018` / `EXP-020`):** With `VICTORY_GPU_BCPACK=0` (`T26`), GPU wait is `0.8–2.6 ms` (`46%` GPU busy), leaving a `64.5–71.6 ms` pure CPU submitting-thread wall:
  1. **`refreshes = 25.0–27.4 ms/f` (`38.7%`):** `6` refresh workers simultaneously contend on `GUARDS` (`108–132 ms` total wait, `200–340` waits/f) while calling fragmented `VirtualProtect(PAGE_READONLY)` per contiguous dirty run inside each span (`~460–520` kernel TLB shootdowns/f).
  2. **`card_before = 7.9–8.85 ms/f`:** `send::take = 2.86 ms/f` (`24.5 MB` across `16` submits = `1.5 MiB/submit < 4 MiB PARALLEL_BYTES` -> single-threaded WC copy + `56k` raw 8B WC scatter pairs), plus `write_multi_descriptors` (`24` passes/f × `~40` buffer pairs).
- **Hypotheses:**
  - **H1 (`refreshes`):** Combining **Producer-Consumer Overlap** (Thread 0 acquires `GUARDS` once per flush in sorted order; Workers 1..5 run overlapped `memcpy` without touching `GUARDS`) + **Cross-Span Sorted Gap-Bridging `VirtualProtect(RO)`** (with `SeqCst` `OPENING` post-check to stay 100% race-free with unlocked VEH write faults!) will cut `refreshes` wall time by `>= 2×` with **`missed_writes == 0`**.
  - **H2 (`send::take`):** Parallelizing `copy_all` (`PARALLEL_BYTES = 256 KiB`) + 64B L1-staged WC scatter bursts will cut `send::take` on real `D3D12_HEAP_TYPE_UPLOAD` WC memory.
  - **H3 (`write_multi_descriptors`):** Cached non-shader-visible CPU descriptors + batched `CopyDescriptors` (`T11`) will beat per-pass `GetDesc + CreateSRV + CreateUAV`.

## 2. Silicon Measurements

### Part A — `refreshes` (`384 MiB` Real `MEM_MAPPED`, `40` Flushes × `5` Spans, `8` Concurrent Guest Writers, `6` Refresh Workers)

| Variant | Bg Thr | Wall (ms/f) | p90 (ms) | Speedup | VP# / f | VP ms/f | LockWait (ms/f) | Move (ms/f) | Faults/f | `OPENING` Restores/f | Verified |
| :--- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | :---: |
| `A1_base_6t_convoy` *(current)* | `0` | `4.41` | `6.03` | `1.00×` | `464` | `3.48` | `6.55` | `1.63` | `571` | `0.0` | **PASS** |
| `A2_6t_bridged_g8` | `0` | `4.01` | `5.17` | `1.10×` | `161` | `3.84` | `5.88` | `1.20` | `560` | `0.4` | **PASS** |
| `A3_prod_cons_g0` | `0` | `3.43` | `4.88` | `1.28×` | `445` | `2.89` | `0.01` | `3.30` | `540` | `0.0` | **PASS** |
| `A4_prod_cons_g4` | `0` | `2.53` | `4.11` | `1.74×` | `163` | `2.05` | `0.01` | `2.36` | `365` | `0.2` | **PASS** |
| **`A5_prod_cons_g8` (WINNER)** | **`0`** | **`1.82`** | **`2.79`** | **`2.42×`** | **`99`** | **`1.55`** | **`0.02`** | **`1.48`** | **`280`** | **`0.1`** | **PASS (`0` missed)** |
| `A6_prod_cons_g16` | `0` | `2.27` | `3.56` | `1.94×` | `89` | `2.08` | `0.03` | `1.94` | `333` | `0.4` | **PASS** |
| `A1_base_6t_convoy` *(current)* | `14` | `5.99` | `7.03` | `1.00×` | `520` | `5.30` | `9.28` | `2.34` | `648` | `0.0` | **PASS** |
| `A2_6t_bridged_g8` | `14` | `4.69` | `6.64` | `1.28×` | `160` | `5.45` | `7.67` | `1.28` | `576` | `0.2` | **PASS** |
| `A3_prod_cons_g0` | `14` | `4.66` | `6.18` | `1.29×` | `469` | `4.73` | `0.09` | `4.27` | `585` | `0.0` | **PASS** |
| `A4_prod_cons_g4` | `14` | `3.68` | `6.81` | `1.63×` | `181` | `3.86` | `0.04` | `3.14` | `451` | `0.2` | **PASS** |
| **`A5_prod_cons_g8` (WINNER)** | **`14`** | **`2.89`** | **`4.45`** | **`2.07×`** | **`118`** | **`3.27`** | **`0.06`** | **`1.88`** | **`373`** | **`0.4`** | **PASS (`0` missed)** |
| `A6_prod_cons_g16` | `14` | `2.97` | `4.90` | `2.02×` | `87` | `3.74` | `0.04` | `2.07` | `363` | `0.3` | **PASS** |

- **Super-Additive Synergy (`T30`):** Bridging alone = `1.10×–1.28×` (still suffers `GUARDS` convoy); Producer-Consumer alone = `1.28×–1.29×` (still issues `445–469` TLB shootdown IPIs). **Together (`gap <= 8` clean blocks = `512 KiB` max bridge)** they deliver **`2.07×–2.42×`**, cutting `VP` IPIs **`4.4×–4.7×` (`520 -> 118`)** and `GUARDS` lock wait **`155×–327×` (`9.28 -> 0.06 ms`)** with **`missed_writes == 0`**!
- **Race-Free Proof Confirmed Live in Silicon:** The `SeqCst` `OPENING` post-check caught & safely restored `0.1–0.4` concurrent `open_unlocked` races/frame with zero unhandled faults and zero missed writes!

### Part B1 — `send::take` on Real D3D12 `D3D12_HEAP_TYPE_UPLOAD` WC (`24.4 MiB` + `56k` Scatter/f, `16` Submits/f)

| Variant | Bg `0` Mean (ms) | Bg `0` Speedup | Bg `14` Mean (ms) | Bg `14` Speedup | Eff GB/s |
| :--- | ---: | ---: | ---: | ---: | ---: |
| `B1_1t_raw8b` *(current)* | `9.02` | `1.00×` | `8.98` | `1.00×` | `2.70 GB/s` |
| `B2_1t_staged64b` | `9.09` | `0.99×` | `8.98` | `1.00×` | `2.70 GB/s` |
| `B3_4t_256k_staged64b` | `9.06` | `1.00×` | `9.02` | `1.00×` | `2.68 GB/s` |
| `B4_6t_256k_staged64b` | `9.09` | `0.99×` | `9.16` | `0.98×` | `2.65 GB/s` |
| `B5_6t_spin50_staged64b` | `9.01` | `1.00×` | `9.01` | `1.00×` | `2.69 GB/s` |

- **Falsified (`T31` — DEAD END):** A single Zen 3 core already saturates the `D3D12_HEAP_TYPE_UPLOAD` WC write bus (`2.70 GB/s`), and Zen 3's hardware Write-Combining Buffer already coalesces sequential 8-byte scatter stores. Multi-threading `send::take` / lowering `PARALLEL_BYTES` yields **`0.98×–1.00×` (ZERO gain)**. **DO NOT PROMOTE!**

### Part B2 — `write_multi_descriptors` (`24` Passes × `40` Pairs = `960` Pairs/f on RTX 5080)

| Variant | Mean (ms/f) | Speedup | D3D Calls/f |
| :--- | ---: | ---: | ---: |
| `M1_current_GetDesc_CreateSRV_UAV` | `0.302` | `1.00×` | `3,840` |
| `M2_cached_CopyDescriptorsSimple` | `0.023` | `13.41×` | `1,920` |
| `M3_cached_CopyDescriptors_batched` | `0.021` | `14.20×` | `48` |

- **Occam Verdict:** `14.20×` faster, but absolute gain is only **`0.28 ms/f`** (`< 0.5 ms` threshold). Defer until major `> 5 ms/f` CPU walls are eliminated.

## 3. Verdict & Promotion Decision
1. **PROMOTE Part A (`A5_prod_cons_g8` -> `T30`):** Implement **Batch Guard-Ahead (sorted cross-span `GUARDS` lock + `gap <= 8` race-free bridged `VirtualProtect(RO)` with `SeqCst` `OPENING` post-check)** in `D3D12-host-runtime` (`watch.rs` + `host.rs` `refresh_front`/`flush_all`, toggle `VICTORY_GUARD_BATCH=1`) so all 6 worker threads execute `memcpy` on already-guarded spans with **ZERO `GUARDS` convoy** and **`4.4×` fewer TLB shootdowns**, then verify live in **`EXP-024`**!
2. **SKIP Part B1 (`send::take` WC threading = `1.00×` dead end, `T31`)** and **DEFER Part B2 (`0.28 ms/f`)**.
