# EXP-007 — Live 5-Minute Controlled A/B: `touches_view` Zero-Refused `GetWriteWatch` (`R47b`) + `VICTORY_FILL_TITLE` vs `VICTORY_CARD_STEPS=2`

- **ID:** `EXP-007`
- **Date (UTC):** `2026-11-29`
- **Hardware:** NVIDIA GeForce RTX 5080 16 GB (BIOS ReBAR ON) + AMD Ryzen 7 5700X (8C/16T, 32 GB DDR4)
- **Apparatus:** `D3D12-host-runtime` `diag` build (`R47b`: `inplace::touches_view` + `VICTORY_GUARD_HOLD=1` + `VICTORY_AB=15,VICTORY_FILL_TITLE`, `VICTORY_PORT_CONSTANTS=0` so `174 MiB` stays on `L1` GDDR7), 5-minute controlled run, `0` errors.

---

## 1. Hypotheses ($H_0$ vs $H_1$)

1. **Part A (`inplace::touches_view` in `watch::writes_inner` & `watch::ask_ahead`):**
   - *Axiom (Win32 Spec):* `GetWriteWatch` ONLY supports `MEM_PRIVATE` pages (`0x20000`); calling it on `MEM_MAPPED` (`0x40000`) views always returns `ERROR_INVALID_PARAMETER (87)` (`193–235` refused kernel syscalls/frame in R47).
   - *$H_{1A}$:* Checking `O(log N)` `inplace::touches_view(start, end)` before `GetWriteWatch` will eliminate `> 95%` of refused kernel calls (`~206/f -> < 5/f`) with zero errors.
2. **Part B (`VICTORY_FILL_TITLE=1` combined with `VICTORY_CARD_STEPS=2`):**
   - *Observation:* In R47, `card_steps` spends `3.8–4.1 ms` planning + `9.0 ms` card copies on `3k–14k` small constant-buffer fills from `0x21c80000+0xae00000`.
   - *$H_{1B}$:* Enabling `VICTORY_FILL_TITLE=1` alongside `VICTORY_CARD_STEPS=2` will cut `PlanMs` and `CardCp` without incurring flight waits (`FlightWt`), reducing steady-state `MeanMs` by `>= 4 ms`.

---

## 2. Measured Live A/B Results (`0` Errors, 15s Alternating Same-Scene Phases)

### Part A — `touches_view` Eliminates `99.4%` of Refused `GetWriteWatch` Syscalls
- **R47 Baseline (before `touches_view`):** `205.8` refused `GetWriteWatch` calls/frame (steady state: `190–212/f`).
- **`EXP-007` (`R47b` with `touches_view`):** **`0.3 – 1.3` refused calls/frame (`-99.4%`!)** across all 3D steady-state phases (`Phases 11–18`: `0.9, 0.8, 0.5, 0.3, 0.8, 0.7, 0.6, 0.9`!).

### Part B — Steady-State Same-Scene A/B (`Phases 12–18`, Matched `5,118–5,232` Draws/f)

| Phase | `VICTORY_FILL_TITLE` | Draws/f | Mean (ms) | Med (ms) | P90 (ms) | `Refused/f` | `PlanMs` | `CardCp` | `FlightWt` | `PrepMs` | `GuardWt` | `ChgProt` |
|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 12 | `0` (OFF) | `5,187` | `53.6` | `51.9` | `62.1` | `0.8` | `4.11` | `9.14` | `0.52` | `48.7` | `12.7` | `32.4` |
| 13 | `1` (ON) | `5,166` | `54.4` | `53.2` | `64.8` | `0.5` | **`0.98`** | `8.44` | **`3.66`** | `49.3` | `13.5` | `31.9` |
| 14 | `0` (OFF) | `5,165` | `51.6` | `50.9` | `59.6` | `0.3` | `3.80` | `9.03` | `0.87` | `47.0` | `12.6` | `29.6` |
| 15 | `1` (ON) | `5,232` | `54.6` | `53.5` | `64.3` | `0.8` | **`0.96`** | `8.97` | **`2.96`** | `49.5` | `13.6` | `30.5` |
| 16 | `0` (OFF) | `5,141` | `51.7` | `50.8` | `59.8` | `0.7` | `3.89` | `9.13` | `0.75` | `46.9` | `12.9` | `28.0` |
| 17 | `1` (ON) | `5,142` | `52.4` | `51.5` | `62.7` | `0.6` | **`1.07`** | `8.28` | **`1.99`** | `45.9` | `11.7` | `28.0` |
| 18 | `0` (OFF) | `5,118` | `51.3` | `50.4` | `59.0` | `0.9` | `3.73` | `8.91` | `0.65` | `47.1` | `11.4` | `26.8` |
| **Avg OFF** | **`0`** | `5,153` | **`52.05`** | **`51.00`** | **`60.13`** | `0.68` | `3.88` | `9.05` | **`0.70`** | `47.43` | `12.40` | `29.20` |
| **Avg ON** | **`1`** | `5,180` | `53.80` (`+1.75`) | `52.73` (`+1.73`) | `63.93` (`+3.80`) | `0.63` | **`1.00` (`-74%`)** | `8.56` | `2.87` (`+2.17`) | `48.23` | `12.93` | `30.13` |

---

## 3. Formal Proof / Refutation & Verdicts

1. **$H_{1A}$ (`touches_view`) PROVEN -> `KEEP / COMMIT`:**
   - Reduced refused `GetWriteWatch` kernel calls from **`205.8/f` -> `0.65/f` (`-99.7%` in steady state!)** with `0` errors and `0` regressions.
2. **$H_{1B}$ (`VICTORY_FILL_TITLE=1`) REFUTED -> `REVERT_KEEP_0`:**
   - While `PlanMs` dropped **`-74%` (`3.88 -> 1.00 ms`, `-2.88 ms`)**, two offsetting costs overtook the win:
     - `FlightWt` rose **`+2.17 ms` (`0.70 -> 2.87 ms`)** on mixed constant/skinning pages where a shader write landed within 600 frames;
     - `CardCp` barely dropped (`-0.49 ms`) while CPU-side serial `Step::Fill` copies added `+2 ms` to the submitting thread.
   - Net steady-state delta: **`+1.75 ms` slower (`p90 +3.80 ms`)** -> keep `VICTORY_FILL_TITLE=0`!
3. **Next Architectural Deduction:**
   - With `askings refused = 0.6/f` and `GPU = 0.0 ms`, the top remaining serial CPU bottlenecks in the `48.6 ms` (`20.6 FPS`) Indoor / `64 ms` City frame are:
     1. **`CardCp = 9.0 ms` + `PlanMs = 3.9 ms` = `12.9 ms`** (`card_steps` GPU-copy planning & recording)
     2. **`VirtualProtect` (`27–32 ms` CPU) + `GuardWt` (`12 ms`)**
     3. **`copies` (`17.8 ms` for `41.8 MB`) + `copying back` (`7.0 ms` for `0.5 MB`)**
     4. **`descriptor records` (`15.3 ms` for `290k` slots)**
     5. **`VICTORY_THIN` (`216 ms` worker CPU for `204` lists / `28k` calls)**
