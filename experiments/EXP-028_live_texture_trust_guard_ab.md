# EXP-028: Live Paired A/B Proof of `T37` (`VICTORY_TEXTURE_TRUST_GUARD=1`)

- **Date:** 2026-11-29
- **Platform:** NVIDIA GeForce RTX 5080 (16 GiB GDDR7) + AMD Ryzen 7 5700X (8C/16T) + 32 GiB DDR4
- **Build:** `diag` (`feat/v277-diag-opt` + `T34` + `T35` + `VICTORY_TEXTURE_TRUST_GUARD=1`; `30/30` `texture` unit tests PASS in `0.44 s`)
- **Run:** 3m45s live paired A/B (`VICTORY_AB=10,VICTORY_TEXTURE_TRUST_GUARD`, `27` phases, `15` steady outdoor phases `>= 3.5k` draws: `8` OFF vs `7` ON, **`0` errors**, `31,450` lines)

## 1. Paired A/B Results (`VICTORY_TEXTURE_TRUST_GUARD` OFF vs ON, `0` Errors)

| Metric (`steady >= 3.5k draws`, `8` OFF vs `7` ON) | OFF (`HASH_EVERY=8` + `hot`) | ON (`TRUST_GUARD=1`) | Delta | % |
| :--- | ---: | ---: | ---: | ---: |
| **Texture Refresh Time (all threads, ms)** | `19.85` | **`12.18`** | **`-7.67 ms`** | **`-38.7%`** |
| **Texture Bytes Hashed (MB/f)** | `19.02` | **`8.89`** | **`-10.13 MB/f`** | **`-53.3%`** |
| **Actual Changed Textures (MB/f)** | `6.65` | **`6.63`** | `-0.03 MB/f` | `-0.4%` *(identical!)* |
| **Blind Changes Missed by Guard** | `0.00` | **`0.00`** | `0.00` | `0.0%` |
| **Submitting `Refr` (ms)** | `25.40` | **`23.96`** | **`-1.43 ms`** | **`-5.6%`** |
| **Frame Mean (ms)** *(even with ON having `+296` more avg draws!)* | `71.38` | **`68.94`** | **`-2.43 ms`** | **`-3.4%`** |
| **Frame Median (ms)** | `69.33` | **`67.34`** | **`-1.98 ms`** | **`-2.9%`** |
| **Frame p90 (ms)** | `87.78` | **`86.69`** | **`-1.09 ms`** | `-1.2%` |
| **Streaming Spike Examples (`P06->P07`, `P12->P13`)** | `51.4 / 38.6 ms` tex | **`4.2 / 10.5 ms` tex** | **`-47.2 / -28.1 ms` tex!** | **`-73% to -92%`!** |

## 2. Verdict (`T37`)
- **COMMITTED (`feat/v277-diag-opt`):** With `VICTORY_VIEW_GUARD=1` guarding all physical page aliases, periodic/hot blind re-hashing of unwritten view textures was pure waste (`0.00` missed changes across `3m 45s`, `6.65 vs 6.63 MB/f` identical real updates). Trusting the guard cuts texture CPU work **`-38.7%`** (and **`-73% to -92%`** during streaming transitions!), cuts `Refr` **`-5.6%`**, and improves frame mean **`-2.43 ms`** with **`0` errors**.
- **Next (`EXP-029`):** Build production `--release` with ALL stacked wins (`R47`, `T11`, `T17`, `T20b`, `T21`, `T26`, `T34`, `T35`, `T37`) and verify OOTB `--release` FPS vs `EXP-020` (`14.57 FPS`)!
