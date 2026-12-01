# EXP-020 — Out-of-the-Box `--release` Verification (`73ab8ba`: Default `VICTORY_GPU_BCPACK=0` + `VICTORY_PLACED_READS=1` + `T11`/`T17`/`T20b`/`T21`)

- **Date:** 2026-11-29
- **Host Silicon:** NVIDIA GeForce RTX 5080 16 GB (BIOS ReBAR ON, Agility SDK `1.614.1`) + AMD Ryzen 7 5700X (8C/16T, 32 GB DDR4), Windows 11.
- **Build:** Production `--release` binary (`73ab8ba`, `11.7 MB`, built cleanly in `135.5 s`, `9/9` `card_steps` unit tests PASS).
- **Settings:** Out-of-the-box launcher defaults (ZERO manual `VICTORY_GPU_BCPACK` or `VICTORY_PLACED_READS` overrides in `victory-settings.txt`).

---

## 1. Silicon Verdict — Production `--release` Confirmed (`0` Errors, `0.0%` >=200 ms Hitches in Outdoor!)

| Metric | Baseline `EXP-016` (`diag`, old defaults) | `EXP-018` (`diag`, manual flags) | **`EXP-020` (`--release 73ab8ba`, OOTB defaults)** |
|---|---:|---:|---:|
| **All 3D Avg FPS (`draws>=1k`)** | `8.01 FPS` | `13.58 FPS` | **`13.80 FPS`** *(peak **`22 FPS`**, `45.3 ms`)* |
| **Steady Outdoor FPS (`T>=120s`, `3k–6.6k` draws)** | `5.0 – 7.7 FPS` | `14 – 22 FPS` | **`14.57 FPS` avg** *(145 s, peak **`20–21 FPS`**)* |
| **Steady Outdoor Median / `p95`** | `130–255 / 473.5 ms` | `72.9 / 114.8 ms` | **`72.6 / 98.7 ms`** *(max `194.7 ms`!)* |
| **Outdoor Seconds with `>= 200 ms` Hitch** | `77.6%` (`177/228 s`) | `7.2%` | **`0.0%` (`0 / 145 s` — ZERO!!)** |
| **Outdoor Seconds with `>= 500 ms` Freeze** | `44.7%` (`102/228 s`) | `0.0%` | **`0.0%` (`0 / 145 s` — ZERO!!)** |
| **Outdoor GPU Wait (`cpu_wait_card`)** | `161.4 ms` (`p50=94.5`) | `0.8 ms` (`p50=0.0`) | **`2.9 ms` mean (`p50=2.6 ms`, max `9.2 ms`)** |
| **RTX 5080 Busy %** | `89%` (starved) | `46%` | **`46%`** (`54%` idle headroom) |
| **`slow host submission (>250 ms)` / Errors** | `1` / `0` | `0` / `0` | **`0` / `0`** |

- Startup log confirmed default opt-out active automatically:
  `gpu-bcpack: disabled by default to prevent GPU Direct-Queue starvation (set VICTORY_GPU_BCPACK=1 to force)`
- Ready for gameplay and ready to rebase/cherry-pick onto newly released upstream **`v2026.11.29.02`** (where upstream `placed_read_on_cpu()` is still unfixed!).
