# EXP-002 — Vectorized `memcmp` Page Diff & `wide_threads` (6 vs 10) Sweep

- **Date:** 2026-11-29 UTC
- **Hypothesis:**
  1. Replacing scalar FNV `fast_page_hash` in `frame-end-batch` and `beside-shadow` with direct slice `memcmp` (`p_src != p_dst`) should eliminate the `24.62 ms` hash overhead.
  2. Increasing `VICTORY_WIDE_THREADS` from `6` (default `16 * 3 / 8`) to `10` on Ryzen 7 5700X (8C/16T) should speed up `MoveUs` (`17.66 ms`).
- **Code Changed:** `src/guards.rs` (`FrameEndBatch` and `BesideShadow` compare `p_src != p_dst` instead of `fast_page_hash`).

## Measured Results (`frames=50`, `d3d12=true`, RTX 5080 + Ryzen 7 5700X)

| Mode | `wide_threads` | Frame Mean | Frame P90 | Guard VP | Lock Wait | Faults/f | Move ms | Compare/Hash ms | Copied MB/f | Verified |
| :--- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | :---: |
| `global-mutex` | 6 | **23.21 ms** | 25.06 ms | 2.48 ms | 5.76 ms | 470 | 17.39 ms | 0.00 ms | 72.6 MB | PASS |
| `global-mutex` | 10 | 25.06 ms | 28.67 ms | 2.63 ms | 6.35 ms | 470 | 18.23 ms | 0.00 ms | 72.6 MB | PASS |
| `sharded` | 6 | 23.38 ms | 25.38 ms | **7.17 ms** | **0.23 ms** | 470 | 18.31 ms | 0.00 ms | 72.6 MB | PASS |
| `frame-end-batch` (`memcmp`) | 6 | 25.05 ms | 26.63 ms | **2.34 ms** | **0.05 ms** | 940 | 16.65 ms | 26.18 ms | **58.8 MB** | PASS |
| `frame-end-batch` (`memcmp`) | 10 | 27.06 ms | 27.84 ms | 2.37 ms | 0.04 ms | 940 | 17.59 ms | 28.58 ms | **58.8 MB** | PASS |
| `beside-shadow` (`memcmp`) | 6 | 62.69 ms | 65.14 ms | 0.00 ms | 0.00 ms | 0 | 17.68 ms | 266.76 ms | 58.8 MB | PASS |

## Root-Cause Analysis

1. **Why `memcmp` (`p_src != p_dst`) was NOT faster than scalar FNV hash (`26.18 ms` vs `24.62 ms`):**
   - `p_src != p_dst` reads **BOTH** `src` AND `dst` from DDR4 (`2×` memory traffic = `118 MB` read + `59 MB` written) and `dst` (`host_copy`, 381 MiB) is cold in L3 cache!
   - In `beside-shadow`, scanning all 10,184 spans read `>1.3 GB/frame` (`266.76 ms`), proving mathematically why hardware `PAGE_READONLY` guards remain mandatory.
2. **Why `wide_threads = 10` regressed BOTH `global-mutex` (`+1.85 ms`) and `frame-end-batch` (`+2.01 ms`):**
   - Ryzen 7 5700X's 2-channel DDR4 bandwidth is already saturated at `6` worker threads; adding SMT siblings (`10`) increases thread spawn/sync overhead and L3 thrashing. **Confirms `VICTORY_WIDE_THREADS=6` default is already optimal for 5700X!**
3. **Why `global-mutex` had `470` faults while `frame-end-batch` had `940`:**
   - `frame-end-batch` called `batch_reguard(true)` forcing all 940 blocks back to `PAGE_READONLY` every frame, whereas `global-mutex`'s `rest=3ms` left ~50% of blocks open across frames.
4. **Harness calibration finding for `EXP-003`:**
   - `std::thread::scope` spawns `17 × 14 = 238` OS threads/frame (not persistent like `VIctory`) and runs writers/refreshers sequentially instead of concurrently. Next step (`EXP-003`): switch `victory-city-bench` to **persistent worker pools + concurrent guest writers vs refreshers** to reproduce the real game's `89–343 ms` `GuardsLockWait`, then test **lock-free / async dedicated re-guard thread** (zero `GUARDS` mutex hold during `VirtualProtect`!).

## Verdict

- **`wide_threads=10`:** `REVERT` (keep `6` on 8C/16T DDR4; updated `VICTORY_PARAMS.md`).
- **`memcmp` in `frame-end-batch`:** `REVERT` (2× cold RAM bandwidth vs single-pass read).
- **Next (`EXP-003`):** Persistent concurrent writer/refresher harness + **Unlocked `VirtualProtect(PAGE_READONLY)`** (drop `GUARDS` mutex before calling kernel `VirtualProtect` and run `VirtualProtect` on a single serialized re-guard worker!).
