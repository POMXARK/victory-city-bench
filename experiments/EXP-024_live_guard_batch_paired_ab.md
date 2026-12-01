# EXP-024 & EXP-024b: Live Paired A/B of `VICTORY_GUARD_BATCH` (`guard_ahead` + `gap <= 8` Bridged `VP`)

- **Date:** 2026-11-29
- **Platform:** NVIDIA GeForce RTX 5080 (16 GiB GDDR7) + AMD Ryzen 7 5700X (8C/16T) + 32 GiB DDR4
- **Build:** `diag` (`feat/v277-diag-opt` + `VICTORY_GUARD_BATCH`: `watch::guard_ahead` + `protect_bridged(gap <= 8)` + `SeqCst` `OPENING` post-check; `50/50` `watch` unit tests PASS in `0.82 s`)
- **Runs:**
  - `EXP-024`: 3m45s full `ON` run (`199` 3D s, `0` errors)
  - `EXP-024b`: 3m45s **true paired A/B** (`VICTORY_AB=10,VICTORY_GUARD_BATCH`, `26` phases `P00–P25`, `14` steady outdoor phases `P12–P25`, `10` ultra-flat `5.1k–5.3k`-draw phases `P14–P23`, **`0` errors**)

## 1. Paired A/B Silicon Results (`EXP-024b`, `0` Errors)

| Metric | Steady `P12–P25` (`14` ph) OFF -> ON | Ultra-Flat `P14–P23` (`5.1k–5.3k` draws, `10` ph) OFF -> ON | Delta (`P14–P23`) |
| :--- | :--- | :--- | ---: |
| **Frame Mean (ms)** | `69.60 -> 65.79` (`-3.81 ms`, `-5.5%`) | `68.70 -> 67.74` | **`-0.96 ms` (`-1.4%`)** |
| **Frame Median (ms)** | `67.93 -> 63.74` (`-4.19 ms`, `-6.2%`) | `67.28 -> 65.32` | **`-1.96 ms` (`-2.9%`)** |
| **Frame p90 (ms)** | `88.51 -> 83.77` (`-4.74 ms`, `-5.4%`) | `86.56 -> 86.58` | `+0.02 ms` (`+0.0%`) |
| **Submitting `Prep` (ms)** | `64.40 -> 61.23` (`-3.17 ms`) | `62.73 -> 62.92` | `+0.19 ms` (`+0.3%`) |
| **Submitting `Refr` (ms)** | `23.36 -> 23.08` (`-0.28 ms`) | `22.76 -> 24.01` | **`+1.25 ms` (`+5.5%`)** |
| **All-Thr `watches` (ms)** | `53.43 -> 27.03` (`-49.4%`) | `47.81 -> 26.28` | **`-21.53 ms` (`-45.0%`!)** |
| **`GUARDS` Lock Waits (#)** | `280 -> 112` (`-60.1%`) | `271.5 -> 105.6` | **`-165.9` (`-61.1%`!)** |
| **`GUARDS` Lock Wait (ms)** | `129.08 -> 79.75` (`-38.2%`) | `120.18 -> 94.91` | **`-25.27 ms` (`-21.0%`!)** |
| **All-Thr `VP` (ms)** | `41.76 -> 36.60` (`-12.4%`) | `39.83 -> 36.51` | **`-3.32 ms` (`-8.3%`)** |
| **Guest Unlocked Faults (`flt_ms`)** | `32.83 -> 28.96` (`-11.8%`) | `30.00 -> 29.04` | `-0.96 ms` (`-3.2%`) |
| **Refresh `VP(RO)` (`VP - flt_ms`)** | `8.93 -> 7.64` (`-14.4%`) | `9.83 -> 7.47` | **`-2.36 ms` (`-24.0%`!)** |
| **All-Thr `moves` (`memcpy`, ms)** | `26.41 -> 30.50` (`+15.5%`) | `26.59 -> 31.95` | **`+5.37 ms` (`+20.2%`!)** |
| **Lock-Free `PUBLISHED` Hits** | `366 -> 503` (`+37.5%`) | `359 -> 523` | **`+165` (`+45.9%`!)** |

## 2. Exact Root-Cause Discovery (`T32`)
1. **The `guard_ahead` + `protect_bridged` mechanism worked EXACTLY as designed on the guard layer:** `GUARDS` lock waits dropped **`-61.1%`**, all-thread `watches` dropped **`-45.0%` (`-21.53 ms`)**, lock-free `PUBLISHED` hits jumped **`+45.9%`**, and refresh `VP(RO)` dropped **`-24.0%` (`9.83 -> 7.47 ms`)**, with **`0` errors**!
2. **HOWEVER, synchronous `guard_ahead` BEFORE `wide_each_scoped` hit TWO real-engine critical-path traps (`T32`):**
   - **Trap A — Re-triggered `T2` (`EXP-003` dTLB Shootdown Penalty):** Calling `VirtualProtect(RO)` on all spans of a flush *before* workers start `memcpy` flushed the 16-core dTLB right ahead of `memcpy`, inflating `moves` by **`+20.2%` (`26.59 -> 31.95 ms`, `+5.37 ms`)**!
   - **Trap B — Delayed Texture Tail (`due[job].refresh()`):** In `refresh_front`, `due` (texture refreshes: `16–23 ms` CPU!) runs inside the same `wide_each_scoped` loop as buffer spans (`SPLIT[6]`). Running `spans.retain` + synchronous `guard_ahead` BEFORE `wide_each_scoped` kept all 5 worker threads idle and delayed launching the longest texture jobs, eating the entire `watches` gain (`Refr 22.76 -> 24.01 ms`, `+1.25 ms`)!
3. **Shocking Real-Budget Revelation:** Subtracting guest `open_unlocked` (`flt_ms = 30.00 ms`) from total `VP` (`39.83 ms`) proved that **ALL refresh `VirtualProtect(RO)` in steady outdoor is only `9.83 ms/f`** (and `moves` across 6 threads is `~4.4 ms` wall), meaning **`~8–10 ms` of `Refr` (`22.76 ms`) + `~6.5 ms` of `card_before` (`9.0 ms`) + `10.0 ms` of `GetWriteWatch` + `6.5 ms` of `copies_fills`** are still unattributed!

## 3. Verdict & Next Step (`EXP-025`)
- **REVERT synchronous `guard_ahead` before `wide_each_scoped` (`T32`)** — NEVER delay `refresh_front`'s texture tail or flush dTLB ahead of `memcpy`.
- **KEEP `protect_bridged` (`gap <= 8` inside `guard()`)** and test it ALONE (zero texture delay, zero pre-flush `T2`) in **`EXP-025`** paired A/B (`VICTORY_AB=10,VICTORY_GUARD_BRIDGE`), **simultaneously adding a zero-overhead `#[cfg(feature = "diagnostics")]` sub-stage X-Ray** (`refreshes`, `card_before`, `GetWriteWatch`, `copies_fills`) so the next patch targets the exact measured #1 wall-clock milliseconds!
