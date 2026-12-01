# EXP-021 — First-Run `--release` Test of `v2026.11.29.02` + `feat/v2902-opt`: Caught Upstream `30.6 GB` RAM Commit Pressure + `10 s` `VICTORY_SCREEN_WAIT_MS` Freeze Hazard (`T28`)

- **Date:** 2026-11-29
- **Host Silicon:** NVIDIA GeForce RTX 5080 16 GB (BIOS ReBAR ON, Agility SDK `1.614.1`) + AMD Ryzen 7 5700X (8C/16T, 32 GB DDR4), Windows 11.
- **Build:** `feat/v2902-opt` (`a8a1be9`, based on upstream `v2026.11.29.02` + `T11` + `T17` + `T20b`/`PLACED_READS=1` + `T21` + `R47` + upstream `diag` fix), `--release` (`15.7 MB`, `21/21` `card_steps` unit tests PASS).
- **Published Repo:** `local runtime repository` (branch `feat/v2902-opt`).

---

## 1. `[DISCOVERY TRACE]` — Root-Cause Forensics of the `18.8 s` Freeze & `7.42 FPS` Collapse

### Observed Anomaly
Compared to `EXP-020` (`feat/v277-diag-opt` `--release`, `14.57 FPS` outdoor, `p95=98.7 ms`, `0.0%` >=200 ms hitches), the first run of `v2026.11.29.02` (`EXP-021`, `0` errors) dropped to **`7.42 FPS` outdoor** with an **`18,820.1 ms` (`18.8 s`) freeze** and `400–2,382 ms` frames despite **`GPU_wait = 1.6 ms` (`GPU busy = 2–13%`)**!

### Smoking-Gun Evidence From `EXP-021` Log
1. **32 GB RAM Exhaustion / Windows Pagefile Thrashing (`6.1 GB` Swapped Out!):**
   - `memory now`: **`committed = 30,616 MB`**, card `12,660 MB`, **PC shared with card `7,723–9,244 MB`**!
   - `compile memory`: `process 30,624 MB private`, only `24,477 MB` resident -> **`6.1 GB` paged to disk**, only **`866–1,356 MB` free physical RAM** (`pressured=true`)!
   - Consequence: `send::take` blew up `28×` (`2.8 -> 79.17 ms`) under paging pressure.
2. **Double-Whammy Shader Compile Stall (`VICTORY_COMPILE_MEMORY=1` + `VICTORY_SCREEN_WAIT_MS`):**
   - First run on `v2026.11.29.02` (`5c262d7` wave64 folding change) triggered **`675` driver pipeline compilations** (`343547cd...` alone took `1,240 MB`!).
   - Because free RAM fell below the soft floor (`pressured=true`), new upstream `VICTORY_COMPILE_MEMORY=1` throttled compiles to **1 at a time** (`499` pipelines waited **`1,114,778 ms` = `1,115 s` total**, `92` put off!).
   - Simultaneously, new upstream `VICTORY_SCREEN_WAIT_MS` **synchronously froze the render thread for `10,000 ms` (`10 s`)** waiting on those throttled screen-pass compiles — firing **8 times** (`9,927 ms`, `9,997 ms`, `9,765 ms`, `8,835 ms`, `18,820 ms`)!
3. **True Underlying `v2026.11.29.02` Speed Between Stalls (`T=191–198s`):**
   - **`13–16 FPS` (`med 59.7–61.9 ms`, `p95 72.8–75.6 ms`, `Prep 58.4 ms`, `GPU_wait = 0.0 ms`, `cardmeter = 17.8 ms`!)** — proving the underlying engine is fast once shader compilation and paging stop!

---

## 2. Next Discriminating Test (`EXP-022`, Running Now!)
Run #2 of the **exact same `feat/v2902-opt` `--release` binary** with the freshly warmed `v2026.11.29.02` pipeline cache + **`VICTORY_SCREEN_WAIT_MS=0`** to cleanly separate:
- **$H_1$ (Cold Cache + `SCREEN_WAIT_MS`):** Warm cache + `SCREEN_WAIT_MS=0` eliminates the `10–18.8 s` stalls and pushes `v2026.11.29.02` to `>= 15–17 FPS` (`p95 ~75 ms`).
- **$H_2$ (Persistent `30.6 GB` RAM Commit Regression in `v2026.11.29.02`):** Even with warm cache, `30.6 GB` private commit on a 32 GB PC continues paging and keeps FPS below `EXP-020` (`14.57 FPS`) -> requiring us to pinpoint and cap the `9.2 GB` shared-RAM growth!
