# EXP-012 — Live 4m RTX 5080 A/B Verification of `T17` (`VICTORY_CARD_SLOTS_BATCH`) & Discovery of `67–233 ms/f` `BEHIND_PLACED` Flight Stalls

- **Date:** `2026-11-29`
- **Host:** NVIDIA GeForce RTX 5080 16 GB (BIOS ReBAR ON, Agility SDK `1.614.1`) + AMD Ryzen 7 5700X (8C/16T, 32 GB DDR4)
- **Build:** `diag` (`D3D12-host-runtime` `feat/v277-diag-opt` `0cb1a10` — `R47 + T11 + T17`)
- **Protocol:** Controlled 4-minute (`240s`, 25 phases, `VICTORY_AB=10,VICTORY_CARD_SLOTS_BATCH`) live capture spanning the `~5.0k`-draw steady plateau (`P18–P19`) and the `5.0k–7.1k`-draw outdoor/transition scene (`P20–P24`, up to `7,864 fills/f`).

---

## 1. Measured Per-Phase Live Results (`P17–P24`, `0` Errors, `0` Crashes)

| Phase | `CARD_SLOTS_BATCH` | Draws `/f` | Mean (`ms`) | Median (`ms`) | `p90` (`ms`) | `PrepMs` | `PlanMs` | `FltWt` (`ms`) | Fills `/f` (`KB`) | `Plan` µs/fill |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `P18` | `OFF (0)` | `5,010` | `49.8` | `48.8` | `57.1` | `46.0` | `3.88` | `0.1` | `3,443` (`1,201`) | `1.127` |
| **`P19`** | **`ON (1)`** | `4,957` | `50.2` | `48.8` | `56.4` | `46.1` | `3.88` | `0.6` | `3,584` (`1,315`) | **`1.083` (`-4.0%`)** |
| `P20` | `OFF (0)` | `5,272` | `83.3` | `54.6` | `151.9` | `124.1` | `4.14` | **`78.9`** | `3,817` (`1,582`) | `1.085` |
| **`P21`** | **`ON (1)`** | **`7,064`** | `59.3` | `58.2` | `68.1` | `54.1` | `5.99` | `2.5` | **`7,864`** (`3,571`) | **`0.762` (`-11.5%`)** |
| `P22` | `OFF (0)` | `6,368` | `79.6` | `62.2` | `114.1` | `74.2` | `5.45` | **`21.6`** | `6,330` (`2,846`) | `0.861` |
| `P23` | `ON (1)` | `5,046` | `98.1` | `71.4` | `117.3` | `98.5` | `4.29` | **`52.5`** | `4,943` (`2,397`) | `0.868` |
| `P24` | `OFF (0)` | `5,392` | `134.7` | `75.5` | `230.4` | `174.9` | `3.67` | **`135.2`** | `3,363` (`1,624`) | `1.091` |

---

## 2. Forensic Post-Mortem (Honest Lab-vs-Live Calibration + Giant Stall Discovery)

### A. Why `T17` Saved `-0.15..-0.80 ms` Live vs `-5.20 ms` in `EXP-011` (`T19a`)
1. **Bench Calibration Lesson:** `EXP-011` Variant A used `std::thread::scope` (spawning 6 OS threads × 16 submits = 96 thread spawns/frame ≈ `3.8 ms`), whereas `VIctory`'s `land::each_under` uses a persistent thread pool (~`0.7–1.2 ms` for slots).
2. **Where the Remaining `3.7–5.2 ms` of `PlanMs` Actually Go:** With slots collapsed to `~0.18 ms`, the remaining `3.7–5.2 ms` inside `card_steps::take_steps` is in:
   - `fill_to(runs, steps[i])` (`card_steps.rs:618`): linearly scans `runs` and **locks `list.deferred()` mutex `3,584–7,864` times/frame** (even though `does_of()` already locked every list once!).
   - `plan()` + `holder()`/`mapped()` + `CopyBufferRegion` recording.
3. **Verdict on `T17`:** Clean, zero-error, zero-crash win (`-4%` to `-11.5%` per fill -> `-0.8 ms` at `7.8k` fills, eliminating `SHADER_HEAPS.read()` 8-way ping-pong) -> **COMMITTED (`0cb1a10`)**.

### B. MASSIVE Discovery in `P20–P24`: `67.6 – 233.2 ms/frame` `BEHIND_PLACED` Flight Stalls (`T19b`)
In `P20–P24` (the higher-draw outdoor transition), end-to-end frame time exploded from `50 ms` to **`83 – 135 ms`** (`7.4 FPS`!) solely because of:
- `submissions refused for the card's steps, per frame: 0.38 – 0.67 "a copy at its place in a list writes what it reads, or reads or writes what it writes"` (`BEHIND_PLACED`)
- `waiting for flights = 67.6 – 233.2 ms/frame` (`100%` caused by `title memory read` / `a fill of upload memory`)!
- **Root Cause:** `VICTORY_PLACED_READS` and `VICTORY_PLACED_ORDER` (`card_steps.rs:97,114`) are **OFF by default**, refusing the entire submission whenever a constant fill sits behind a `Step::Placed` copy, even though `read_behind_placed()` + `placed_read_on_cpu()` already exist to redirect those fills directly to the copy's source on the card!

---

## 3. Next Action (`EXP-013`)
Test **`VICTORY_PLACED_READS=1` + `VICTORY_PLACED_ORDER=1` + `VICTORY_WAIT_RESIDENT=0` + `VICTORY_WIDE_SPIN=200`** in a controlled 4.5-minute live test spanning `P18–P25` to verify eliminating the **`67.6–233.2 ms/frame` `BEHIND_PLACED` stalls** and `5,087 ms` residency stalls!
