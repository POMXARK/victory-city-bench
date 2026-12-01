# EXP-010 — Live 4m RTX 5080 Verification: `T11` Prebuilt Null SRV (`CopyDescriptorsSimple`) + A/B `VICTORY_SPANS_QUICK`

- **Date:** `2026-11-29`
- **Host:** NVIDIA GeForce RTX 5080 16 GB (BIOS ReBAR ON, Agility SDK `1.614.1`) + AMD Ryzen 7 5700X (8C/16T, 32 GB DDR4)
- **Build:** `diag` (`D3D12-host-runtime` `feat/v277-diag-opt` `a6dd530` — clean `R47` + isolated `T11` `prebuilt_null_view`, `VICTORY_VP_BRIDGE` completely reverted)
- **Protocol:** Controlled 4-minute (`240s`, 19 phases, `VICTORY_AB=10,VICTORY_SPANS_QUICK`) automated steady-state 3D plateau capture (`4,825–5,087 draws/frame`, `>=280,000` heap slots scanned/frame, `GPU = 0.0 ms`).

---

## 1. Hypotheses Tested
- **$H_1$ (`T11` `prebuilt_null_view`):** Replacing ~`15,000` per-frame `CreateShaderResourceView(None, ...)` calls in `descriptor/host.rs` (`null_view` + `make_null`) with `CopyDescriptorsSimple(1, dst, prebuilt_null_cpu_handle, ...)` will measurably reduce `descriptor records: making` time with zero crashes and zero errors.
- **$H_2$ (`VICTORY_SPANS_QUICK=1`):** Checking the lock-free `HostHeap::spanned` bitmap before acquiring the `placed` mutex on ~`17,000–18,000` non-placed view slot writes/frame will measurably reduce `descriptor records: making` contention.
- **$H_3$ (Critical-Path Prediction, Eq. 1):** Because `descriptor records` runs asynchronously (`0.67 ms` waited for on the submitting thread), gains inside `descriptor records` free background CPU threads and reduce contention, while end-to-end frame time remains dominated by the **submitting thread serial critical path (`43.8 ms`)**.

---

## 2. Measured Steady-Plateau Results (`>=280,000` Slots Scanned/Frame, `~4,900` Draws/Frame)

### A. Stability Check
- **Errors:** `0` (`ERROR`, `DEVICE_REMOVED`, `panic` = `0`)
- **Crashes:** `0` (`BacktraceBreakpad` = `0` across all 19 phases, confirming `T15` race was solely caused by `VICTORY_VP_BRIDGE`)

### B. `descriptor records` Breakdown (Steady 3D Plateau, Last ~60s)

| Configuration | Samples (`n`) | Total Desc (`ms`) | Submit Wait (`ms`) | Asking (`ms`) | Read+Cmp (`ms`) | **`MAKING` (`ms`)** | Null/No-Views `/f` | Object Views `/f` |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `EXP-007` (`R47`, NO `T11`, `SPANS_QUICK=1`) | `40` | `19.55` | `0.52` | `6.90` | `3.89` | **`7.60`** | `16,999` | `4,394` |
| **`EXP-010` (`R47 + T11`, `SPANS_QUICK=1`)** | `31` | **`17.02`** | `0.67` | `7.12` | `3.06` | **`5.57`** | `14,911` | `4,385` |
| `EXP-010` (`R47 + T11`, `SPANS_QUICK=0`) | `29` | `19.61` | `1.01` | `6.63` | `2.99` | **`8.22`** | `15,491` | `4,546` |

- **`T11` (`prebuilt_null_view` via `CopyDescriptorsSimple`) Isolated Win (`SPANS_QUICK=1`):**
  - `MAKING`: **`7.60 ms -> 5.57 ms` (`-2.03 ms`, `-26.7%`!)**
  - Total `descriptor records`: **`19.55 ms -> 17.02 ms` (`-2.53 ms`, `-12.9%`!)**
- **`VICTORY_SPANS_QUICK=1` Paired A/B Win (`18,180` lock-free vs `16,915` under lock):**
  - `MAKING`: **`8.22 ms -> 5.57 ms` (`-2.65 ms`, `-32.2%`!)**
  - Submit wait: **`1.01 ms -> 0.67 ms` (`-34%`)**
  - Total `descriptor records`: **`19.61 ms -> 17.02 ms` (`-2.59 ms`, `-13.2%`!)**

### C. Submitting Thread Serial Critical Path X-Ray (`EXP-010` Steady Plateau: `48.1–49.4 ms`, `4,825–4,850` draws/f)

| Serial Critical-Path Stage (Submitting Thread) | Measured (`ms/f`) | Notes / Measured Volume |
|---|---:|---|
| `refreshes` (`40–41` flushes of `9,434–10,206` spans) | **`13.6 – 15.2`** | **`8,434–9,193` (`89–90%`!) known to copy nothing** |
| `copies in the card's memory` (`card_before` + `send::take`) | **`7.7 – 8.4`** | `send::take` = `3.03 ms` (`24.2 MB`, `606` runs, `80,106` scatter words); `~5.0 ms` D3D12 recording/rehash/compare |
| `asking the write watch` (`GetWriteWatch`) | **`4.7 – 4.9`** | `324` syscalls over `1,248 MB` (`0.7 ms` finding) |
| `planning steps done on the card` (`card_steps::take_steps`) | **`3.9 – 4.4`** | `3,752` fills, `1,324 KB`, `0` refused; 8 threads hammering `SHADER_HEAPS.read()` + `mapped()` 1-byte kernel reads |
| `copies and fills` (CPU fills + refreshes before copies) | **`3.5 – 3.8`** | `fill()` + copy-before refreshes |
| Other inside `lists' steps` (`21.3 - 13.6 - 3.8`) | **`~3.9`** | Per-step dispatch / `Step::Texture` / `Step::Plane` |
| `putting title's bytes under flights' writes` + `sending lists` + post-send | **`~4.1`** | `1.7` + `1.5–1.9` + `0.5` |
| **Total Submitting Thread Serial Critical Path** | **`43.5 – 43.8 ms`** | **`GPU = 0.0 ms`** — every `-1 ms` here yields `-1 ms` frame time (`1:1`)! |

---

## 3. Silicon Verdict & Occam Distillation (`T16`)
- **`T11` (`prebuilt_null_view`) = VERIFIED & COMMITTED (`a6dd530`):** Cuts `descriptor records: making` by **`-26.7%` (`-2.03 ms`)** with zero crashes and zero errors.
- **`VICTORY_SPANS_QUICK=1` = VERIFIED KEEP:** Cuts `making` by **`-32.2%` (`-2.65 ms`)** by keeping `~18,000` non-placed view slot writes/frame off the `placed` mutex.
- **Theorem `T16` (Async vs Serial Critical-Path Law):** Optimizing background async passes (`descriptor records`, waited `0.67 ms`) frees CPU headroom but does NOT drop end-to-end frame time 1:1 while the **submitting thread serial critical path (`43.8 ms`, `91%` of frame)** dominates. Next engineering effort MUST directly attack the submitting thread serial top-4: `refreshes` (`14.4 ms`), `card_before`/`send::take` (`8.4 ms`), `card_steps` (`4.4 ms`), and `lists' steps` residual (`3.9 ms`).
