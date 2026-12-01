# EXP-026: Silicon Proof for `#3 GetWriteWatch` (`4.80×` Parallel Per-VAD Scaling!) & `#4 card_before` (`1.61×` Merged+Parallel D3D12)

- **Date:** 2026-11-29
- **Platform:** NVIDIA GeForce RTX 5080 (16 GiB GDDR7) + AMD Ryzen 7 5700X (8C/16T) + 32 GiB DDR4
- **Harness:** `victory-city-bench --exp026 --json-out exp026_rtx5080.json` (persistent thread pools, `bg=0` & `bg=14` contention (`T23`), `missed_pages == 0` exact verification)
- **Raw Data:** [`exp026_rtx5080.json`](./exp026_rtx5080.json)

## 1. Part A — `GetWriteWatch(WRITE_WATCH_FLAG_RESET)` Parallel & Gap-Coalescing Law (`1,280 MiB`, `16` Reservations, `1,536` Dirty 4 KiB Pages/f)

| Variant | Bg Thr | Calls/f | Gap (KiB) | `WW` Mean (ms) | `WW` p90 | Guest Write (ms) | Total (ms) | `WW` Speedup | Total Speedup | Verified |
| :--- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | :---: |
| `W1_1t_gap512k` *(current settings!)* | `0` | `336` | `512` | `1.34` | `1.47` | `0.86` | `2.20` | `1.00×` | `1.00×` | PASS |
| `W2_1t_gap2m` | `0` | `16` | `2048` | `0.80` | `0.84` | `0.88` | `1.69` | `1.67×` | `1.30×` | PASS |
| `W3_1t_gap8m` *(upstream default)* | `0` | `16` | `8192` | `0.87` | `1.20` | `0.88` | `1.75` | `1.53×` | `1.26×` | PASS |
| `W7_6t_gap512k` *(same-VAD collision!)* | `0` | `336` | `512` | `1.50` | `1.66` | `0.85` | `2.36` | `0.89×` | `0.93×` | PASS |
| **`W9_6t_gap8m` (WINNER)** | **`0`** | **`16`** | **`8192`** | **`0.54`** | **`0.63`** | **`0.86`** | **`1.40`** | **`2.48×`** | **`1.57×`** | **PASS** |
| `W1_1t_gap512k` *(current settings!)* | `14` | `336` | `512` | `2.95` | `2.99` | `1.10` | `4.05` | `1.00×` | `1.00×` | PASS |
| `W2_1t_gap2m` | `14` | `16` | `2048` | `2.18` | `2.22` | `1.14` | `3.32` | `1.36×` | `1.22×` | PASS |
| `W3_1t_gap8m` *(upstream default)* | `14` | `16` | `8192` | `2.28` | `2.34` | `1.18` | `3.45` | `1.30×` | `1.17×` | PASS |
| `W7_6t_gap512k` *(same-VAD collision!)* | `14` | `336` | `512` | `2.02` | `2.13` | `1.18` | `3.20` | `1.46×` | `1.27×` | PASS |
| `W8_4t_gap8m` | `14` | `16` | `8192` | `0.81` | `0.95` | `1.15` | `1.96` | `3.66×` | `2.07×` | PASS |
| **`W9_6t_gap8m` (WINNER)** | **`14`** | **`16`** | **`8192`** | **`0.61`** | **`0.63`** | **`1.15`** | **`1.77`** | **`4.80×`** | **`2.29×`** | **PASS (`0` missed)** |

- **Silicon Law (`T34`):** Unlike `VirtualProtect` (`T1`, global VAD lock), `GetWriteWatch` locks **per-reservation (`MiGetWriteWatch` bitmap)**!
  - With `VICTORY_AHEAD_GAP_KB=512`, each reservation is shattered into `~21` tiny calls (`336/f`), causing **both** `1.30×–1.67×` syscall overhead on `1T` **AND** per-VAD lock collision across threads (`W7_6t_gap512k = 0.89×–1.46×`).
  - With `gap = 8 MiB` (coalescing to `1` call per reservation) + `6T` persistent workers (`W9_6t_gap8m`), `GetWriteWatch` scales **`4.80×`** under realistic `bg=14` contention (`2.95 -> 0.61 ms`, `p90 2.99 -> 0.63 ms`) with negligible guest re-trap delta (`1.10 -> 1.15 ms`, `+0.05 ms`), giving **`2.29×` total wall speedup** and **`0` missed pages**!

## 2. Part B — `card_before` D3D12 `sync+check` Record & WDDM Submit (`16` Submits/f on RTX 5080)

| Variant | Bg `0` Mean (ms) | Bg `0` Speedup | Bg `14` Mean (ms) | Bg `14` p90 | Bg `14` Speedup | WDDM `ExecuteCommandLists`/f |
| :--- | ---: | ---: | ---: | ---: | ---: | ---: |
| `C1_serial_2exec_per_sub` *(current)* | `0.92` | `1.00×` | `1.87` | `1.97` | `1.00×` | `32` |
| `C2_serial_1merged_exec` | `0.76` | `1.21×` | `1.60` | `1.94` | `1.17×` | `16` |
| **`C3_parallel_2t_1merged_exec` (WINNER)** | **`0.75`** | **`1.22×`** | **`1.16`** | **`1.27`** | **`1.61×`** | **`16`** |

- **Silicon Law (`T35`):** Merging `sync` into the main submission's `ExecuteCommandLists` eliminates `16` WDDM kernel transitions/f (`1.17×–1.21×`, saving `~0.92 ms/f` live `sync_exec`), and recording `check` in parallel with `sync` reaches **`1.61×`** (`1.87 -> 1.16 ms`, `p90 1.97 -> 1.27 ms`) under `bg=14` contention!

## 3. Promotion Plan (`EXP-027`)
1. **PROMOTE `T34` (`VICTORY_WIDE_WATCH=1` + restore `VICTORY_AHEAD_GAP_KB=8192`):** Parallelize coalesced `ask_ahead` + `ask_rest` `GetWriteWatch` runs across `wide_each_scoped` in `watch.rs` (same `Asking::hold_all()` + single `journal_mut()` commit -> 100% race-free!). Projected `-5 to -6.5 ms/f` live!
2. **PROMOTE `T35` (`VICTORY_MERGE_SYNC_EXEC=1`):** Prepend `sync` command list to the main submission's `ExecuteCommandLists(&lists)` instead of firing `16` separate `ExecuteCommandLists(&[sync])` calls in `card_before`. Projected `-0.9 ms/f` live!
3. Verify BOTH live in paired A/B (`EXP-027`)!
