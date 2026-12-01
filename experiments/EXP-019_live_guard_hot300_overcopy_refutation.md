# EXP-019 — Live Paired A/B: `VICTORY_GUARD_HOT=300` vs `0` (Under Zero-GPU-Wait `VICTORY_GPU_BCPACK=0` + `VICTORY_PLACED_READS=1`): Proving the `40×` Over-Copy Amplification Law (`T27`)

- **Date:** 2026-11-29
- **Host Silicon:** NVIDIA GeForce RTX 5080 16 GB (BIOS ReBAR ON, Agility SDK `1.614.1`) + AMD Ryzen 7 5700X (8C/16T, 32 GB DDR4), Windows 11.
- **Build:** Clean `diag` binary (`4a20389`), `3.75`-minute live run (`17` paired 15-second phases, `0` errors, `0` crashes).
- **Variable Isolated:** `VICTORY_GUARD_HOT=300` + `VICTORY_AB=15,VICTORY_GUARD_HOT` (with `VICTORY_GPU_BCPACK=0` and `VICTORY_PLACED_READS=1`).

---

## 1. `[DISCOVERY TRACE]` — Competing Hypotheses Tested
- **Observed Anomaly (`EXP-018`):** With GPU wait eliminated (`0.0 ms`), `refreshes` consumed `25.0 ms` of the `64.5 ms` submitting-thread serial path, with `713–777` `VirtualProtect(RO)` calls/f (`58.8–71.5 ms` all-threads = `~88 µs/call` vs `2.3–5 µs` idle floor) and `485` write faults/f (`58.4 ms`).
- **$H_1$ (Hot-Block `VirtualProtect` Relief):** Leaving hot blocks open for `300 ms` (`~4–6` frames) slashes `RO` re-protects and faults, saving `-10..-15 ms` on `refreshes`.
- **$H_2$ (`40×` Flush Over-Copy Amplification):** Because `refreshes` execute across `~40` flushes/frame, any unguarded block is reported written on *every* flush and re-copied repeatedly (`moves` explodes), outweighing `VirtualProtect` savings.

---

## 2. Silicon Verdict — $H_2$ Confirmed (`+54.38 ms` Regression -> `DEAD END`, `KEEP 0`)

### Steady Outdoor Paired A/B (`P08..P16`, `5,104–5,608` draws/f, `GPU_wait = 0.1–1.2 ms`)

| Phase | State | Frames | Draws | Mean (ms) | Median (ms) | p90 (ms) | Prep (ms) | Refreshes (ms) | RO Blocks | VP (ms) | Moves (ms) | GPU Wait |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `P08` | OFF (`0`) | 203 | 5,608 | `68.7` | `64.4` | `92.7` | `69.2` | `27.5` | `775` | `51.1` | `49.8` | `0.1` |
| `P09` | **ON (`300`)** | 110 | 5,386 | **`127.6`** | `126.8` | `148.9` | `121.0` | `54.7` | `438` | `54.7` | **`144.6`** | `0.5` |
| `P10` | OFF (`0`) | 187 | 5,104 | `74.8` | `72.5` | `93.1` | `72.8` | `28.3` | `724` | `63.8` | `40.0` | `0.3` |
| `P11` | **ON (`300`)** | 111 | 5,380 | **`126.2`** | `125.4` | `144.8` | `118.4` | `56.5` | `528` | `43.2` | **`153.5`** | `0.1` |
| `P12` | OFF (`0`) | 186 | 5,267 | `75.6` | `73.3` | `94.5` | `72.0` | `27.6` | `719` | `60.4` | `32.1` | `0.5` |
| `P13` | **ON (`300`)** | 111 | 5,195 | **`127.3`** | `124.9` | `146.6` | `124.5` | `58.2` | `532` | `53.4` | **`163.5`** | `1.2` |
| `P14` | OFF (`0`) | 208 | 5,293 | `67.9` | `66.1` | `84.4` | `59.1` | `23.8` | `686` | `37.2` | `65.2` | `0.5` |
| `P15` | **ON (`300`)** | 113 | 5,324 | **`124.6`** | `124.4` | `144.8` | `119.0` | `54.5` | `531` | `53.1` | **`121.3`** | `1.0` |
| `P16` | OFF (`0`) | 192 | 5,399 | `73.2` | `71.9` | `91.8` | `68.8` | `26.6` | `751` | `57.7` | `49.5` | `0.7` |

### Summary Delta (`P08..P16`: `4` ON phases vs `5` OFF phases)
- **Mean Frame Time:** `72.04 -> 126.42 ms` (**`+54.38 ms` / `+75.5%` REGRESSION!**)
- **Refreshes (submitting thread):** `26.75 -> 55.96 ms` (**`+29.21 ms` / `2.09×` slower!**)
- **Copy `Moves` (all threads):** `47.3 -> 145.7 ms` (**`+98.4 ms` / `3.08×` over-copy explosion!**)
- **Blocks made RO:** `731 -> 507` (`-30.6%`), while **VP time barely moved** (`54.1 -> 51.1 ms`, `-5.5%`), and `guards` lock waits climbed to `630` waits (`155.0 ms`) because unguarded hot blocks bypassed the lock-free `PUBLISHED` fast path on every flush!
- **Confirmation of `T26`:** Across all 17 phases with `VICTORY_GPU_BCPACK=0`, `GPU_wait` stayed **`0.1–1.2 ms`** (zero GPU stalls!).

---

## 3. Occam Silicon Law (`T27`)
> **Over-Copy Amplification Law:** With `~40` refresh flushes/frame, leaving a 64 KiB block unguarded (`VICTORY_GUARD_HOT=300`) removes it from the lock-free `PUBLISHED` fast path and forces repeated `memcpy` across flushes (`moves 47.3 -> 145.7 ms`, `3.08×`), causing a `+54.38 ms` frame regression. **`KEEP VICTORY_GUARD_HOT=0`**; to cut `VirtualProtect` (`54–71 ms`) + `GUARDS` convoy (`92–166 ms`) without over-copying, `VirtualProtect` must be moved off the `GUARDS` lock / deferred after `memcpy` (or eliminated via native `L1`/`L0` zero-copy heaps).
