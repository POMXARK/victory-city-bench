# EXP-015 — Clean Screensaver-Free 4.5m A/B: Proof of `VICTORY_WIDE_SPIN=200` Starvation Collapse (`T23`) & Fixed `PLACED_READS=1` (`T20b`)

- **Date:** `2026-11-29`
- **Host:** NVIDIA GeForce RTX 5080 16 GB (BIOS ReBAR ON, Agility SDK `1.614.1`) + AMD Ryzen 7 5700X (8C/16T, 32 GB DDR4)
- **Build:** `diag` (`D3D12-host-runtime` `feat/v277-diag-opt` `4a20389` — `R47 + T11 + T17 + T20b + T21`)
- **Switches:** Screensaver OFF, `VICTORY_WAIT_RESIDENT=1` (default), `VICTORY_WIDE_SPIN=200`, `VICTORY_AB=10,VICTORY_PLACED_READS` (`265s`, 28 phases `P00–P27`).

---

## 1. Controlled 2×2 Isolation: What Actually Caused the `20.8 -> 5.5 FPS` Collapse (`T23`)

Comparing identical `~5,000`-draw phases (`P15–P19`) across `EXP-010`, `EXP-012`, `EXP-013`, `EXP-014`, and `EXP-015` (with Windows Event Log confirming the power plan did NOT change between `EXP-010` and `EXP-015`, and screensaver OFF in `EXP-015`):

| Experiment | Commit | `VICTORY_WIDE_SPIN` | `P15–P19` (`~5k` draws) Frame Time | FPS | GPU Wait (`on the GPU`) |
|---|---|---:|---:|---:|---:|
| `EXP-010` | `a6dd530` | **`0`** | **`48.1 – 51.0 ms`** | **`19.6 – 21.5`** | **`0.0 ms`** |
| `EXP-012` | `0cb1a10` | **`0`** | **`49.8 – 50.2 ms`** | **`19.9 – 20.1`** | **`0.0 ms`** |
| `EXP-013` | `0cb1a10` | **`200`** | `97.0 – 204.8 ms` | `4.9 – 10.3` | `100 – 250 ms` |
| `EXP-014` | `4a20389` | **`200`** | `197.6 – 238.7 ms` | `4.2 – 5.1` | `130 – 294 ms` |
| `EXP-015` | `4a20389` | **`200`** (no screensaver!) | **`133.7 – 221.7 ms`** | **`4.5 – 7.5`** | **`110 – 294 ms`** |

### Physical Root Cause (Ryzen 7 5700X 8C/16T Oversubscription Physics)
- In the isolated 7-thread lab microbench (`EXP-011`), `VICTORY_WIDE_SPIN=200` saved `-0.54 ms` because no other threads competed for the 8 physical cores.
- In the **live 30-thread emulator** (`8` game threads + `8` `VICTORY_THIN` + `6` `descriptor` + `4` `relay` + `6` `wide` workers + WDDM/NVIDIA driver threads), `6` `wide` workers spinning in tight `PAUSE` loops for `200 µs` × `~95` wakeups/frame burn `~114 ms` of CPU time on `6` of the `8` physical cores — **starving the Windows scheduler, game threads, and GPU driver submission/present threads**, collapsing live FPS **`4×`** (`20.8 -> 5.5 FPS`)!

---

## 2. Paired `VICTORY_PLACED_READS` A/B Inside `EXP-015` (`P16–P27`, `0` Errors, `0` Crashes)
Even under `WIDE_SPIN=200` starvation, our fixed `T20b` `placed_read_on_cpu()` (`4a20389`) again confirmed a clean paired A/B win:
- **`OFF` (`PLACED_READS=0`):** `mean = 182.92 ms` (`p90 = 483.12 ms`), `refused = 0.59/f`, `FltWt = 156.21 ms`
- **`ON` (`FIXED PLACED_READS=1`):** `mean = 175.48 ms` (**`-7.43 ms`**, **`p90 -35.17 ms`**), **`refused = 0.01/f` (`-98%`!)**, **`FltWt = 2.53 ms` (`-153.69 ms`!)**, `0` `PLACED_READER` false positives!

---

## 3. Verdict & Next Verification (`EXP-016`)
- **Theorem `T23` (Oversubscribed Spin-Wait Starvation Collapse Law):** On an 8-core CPU running `>20` concurrent emulator + game + driver threads, `VICTORY_WIDE_SPIN=200` starves sibling threads and collapses live FPS **`4×`** (`20.8 -> 5.5 FPS`). **REVERT `VICTORY_WIDE_SPIN` -> `KEEP 0`!**
- **Immediate Confirmation (`EXP-016`):** Running 4.5m live A/B with `VICTORY_WIDE_SPIN=0` (removed!) + `AB: VICTORY_PLACED_READS` + screensaver OFF to confirm full recovery to `21+ FPS` (`~46–48 ms`) and measure clean unlocked `T20b` FPS gain!
