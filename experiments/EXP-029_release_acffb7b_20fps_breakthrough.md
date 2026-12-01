# EXP-029: Production `--release` OOTB Verification (`acffb7b`: `R47 + T11 + T17 + T20b + T21 + T26 + T34 + T35 + T37`) — **`20+ FPS` Outdoor Breakthrough!**

- **Date:** 2026-11-29
- **Platform:** NVIDIA GeForce RTX 5080 (16 GiB GDDR7, ReBAR ON) + AMD Ryzen 7 5700X (8C/16T) + 32 GiB DDR4
- **Build:** Production `--release` (`acffb7b`, published as standalone non-fork repo `local-opt-build`, ZERO manual perf flags!)
- **Baseline:** `EXP-020` (`--release 73ab8ba`, before `T34` `VICTORY_WIDE_WATCH`, `T35` `VICTORY_MERGE_SYNC_EXEC`, `T37` `VICTORY_TEXTURE_TRUST_GUARD`)

## 1. Scene-Aligned Production `--release` Comparison (`0` Errors!)

| Metric (`3m 45s` `--release` OOTB) | `EXP-020` (`73ab8ba`) | **`EXP-029` (`acffb7b`)** | Delta |
| :--- | ---: | ---: | ---: |
| **Total 3D Frames Rendered** | `3,476` | **`4,873`** | **`+1,397` (`+40.2%`!)** |
| **ALL 3D Avg FPS** | `14.98 FPS` | **`20.14 FPS`** | **`+5.16 FPS` (`+34.4%`!)** |
| **STEADY Outdoor Avg FPS** | `14.11 FPS` | **`19.88 FPS`** | **`+5.77 FPS` (`+40.9%`!)** |
| **LAST 30s Steady Outdoor FPS** | `16.60 FPS` (peak `21`) | **`22.73 FPS` (peak `24`!)** | **`+6.13 FPS` (`+36.9%`!)** |
| **STEADY Outdoor Median (ms)** | `76.6 ms` | **`54.1 ms`** | **`-22.5 ms` (`-29.4%`!)** |
| **STEADY Outdoor `p95` (ms)** | `114.3 ms` | **`71.2 ms`** | **`-43.1 ms` (`-37.7%`!)** |
| **LAST 30s Median / `p95` (ms)** | `64.2 / 85.9 ms` | **`45.0 / 58.7 ms`** | **`-19.2 / -27.2 ms`!** |
| **Hitches `>= 200 ms` / `>= 500 ms`** | `13/197 (6.6%)` / `1` | **`4/207 (1.9%)` / `0`!** | **`3.5×` fewer hitches, `0` freezes!** |
| **Scene Alignment (Last 100s Indirect Execs)** | `4,750/f` | **`4,568/f`** (`-3.8%`) | Matched outdoor scene! |
| **Submitting `Prep` (Last 100s, ms)** | `60.80 ms` | **`41.75 ms`** | **`-19.05 ms` (`-31.3%`!)** |
| **`Refr` (`T37` `TEXTURE_TRUST_GUARD`, ms)** | `22.52 ms` | **`12.35 ms`** | **`-10.17 ms` (`-45.2%`!)** |
| **`CardB` (`T35` `MERGE_SYNC_EXEC`, ms)** | `8.98 ms` | **`6.58 ms`** | **`-2.40 ms` (`-26.7%`!)** |
| **`WW` (`T34` `WIDE_WATCH` + `8 MiB`, ms)** | `6.88 ms` | **`6.48 ms`** | **`-0.40 ms`** |
| **GPU Wait (`cpu_wait_card`) / GPU Busy** | `2.96 ms` / `40%` | **`0.51 ms` / `55%`** | **`+15%` GPU fed, `45%` headroom left!** |
| **Errors / Panics / TDRs** | `0` | **`0`** | **100% CLEAN** |

## 2. Engineering Verdict (`T38`)
- Stacking **`T34` (`VICTORY_WIDE_WATCH`) + `T35` (`VICTORY_MERGE_SYNC_EXEC`) + `T37` (`VICTORY_TEXTURE_TRUST_GUARD`)** on top of our `73ab8ba` base (`T11 + T17 + T20b + T21 + T26`) propelled production `--release` steady outdoor from **`14.11 -> 19.88 FPS` (`+40.9%`, `22.73 FPS` last 30s, `24 FPS` peak)** and slashed `p95` from **`114.3 -> 71.2 ms` (`-37.7%`)** with **`0` errors** and **`0` >=500 ms freezes**!
- Total cumulative progression on RTX 5080 + Ryzen 7 5700X + 32 GB RAM:
  - Start (`EXP-016` outdoor): **`5.0–7.7 FPS`** (`161 ms` GPU wait, `45%` >=500 ms freezes, `p95 473.5 ms`)
  - After `T26` (`EXP-020` `73ab8ba`): **`14.1–14.6 FPS`** (`p95 98.7–114.3 ms`)
  - Now (`EXP-029` `acffb7b`): **`19.9–22.7 FPS`** (peak **`24 FPS`**, `p95 58.7–71.2 ms`, **`3×–4×` total outdoor FPS speedup**, `0` errors, `45%` RTX 5080 headroom still available for next CPU wave!).
- **Hands-free Automation Upgrade:** Updated `C:\temp\drive_bench.ps1` (`-WindowStyle Minimized` + `AttachThreadInput` `ForceFocus` + `SetCursorPos(cx + 12, cy)` + `S` 2.5s step-back + continuous 360° camera orbit) for 100% reproducible hands-free benchmarks in `EXP-030+`.
