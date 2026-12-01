# SIM-011: Submitting-Thread `lists' steps` Unaccounted Overhead (`7.5–8.2 ms/frame`) Micro-Twin

## 1. Empirical Motivation
Across `ARM2_REL` (`n=36`), `LAP2_OFF` (`n=39`), and `DIAG_SH1` (`n=37`), subtracting `refreshes` (`SPLIT[6]`) and `copies_fills` (`SPLIT[7]`) from `lists' steps` (`SPLIT[2]`) reveals a constant **`6.7–8.2 ms/frame`** gap on the submitting thread every single frame (whereas `HEAPS_SWEEP` `SPLIT[14]` median is only `0.9–1.3 ms`, with occasional `12.5–18.1 ms` sweep spikes).

## 2. Competing Hypotheses Tested on Ryzen 7 5700X + RTX 5080
Workload geometry (`src/sim_011_submit_steps_overhead.rs`, `40` frames, `17` submits/f, `677` lists/f, `139` real D3D12 preludes/f, `15,714` refresh steps/f, `2,400` non-coalesced `Step::Copy`/f against `600` `batch.ahead` entries):
- **$H_1$ (`T40` `title_written_ranges` $O(\text{Copies} \times \text{Ahead})$ `HashMap::retain` + `written_aliases` `Vec` alloc):** Replaced by $O(1)$ `[ahead_min, ahead_max)` envelope check + lazily sorted binary-search interval lookup + stack-allocated `with_written_aliases`.
- **$H_2$ (`prepare_prelude` `677 × 4` mutex locks + `record_preludes` `139` real D3D12 `allocator.Reset + list.Reset + ResourceBarrier + Close`):** Serial vs atomic fast-skip + 4-worker parallel prelude recording.
- **$H_3$ (`refresh_front` intermediate `touches` `Vec` + `15,714` `batch.add` `HashMap` lookups in `self.ahead`):** Direct `front_spans` accumulation + `ahead_intact` single-branch skip in `run_deferred` prior to any write/copy/run.

## 3. Measured Results (`NVIDIA GeForce RTX 5080` + `Ryzen 7 5700X`, `40` frames)
Command:
```powershell
victory-city-bench.exe --sim submit_steps_overhead --json-out C:\temp\sim011_rtx5080.json
```
Raw JSON: [`sim011_rtx5080.json`](./sim011_rtx5080.json)

| Hypothesis / Component | Baseline | Optimized | Delta | Speedup | Verified |
|---|---:|---:|---:|---:|---|
| **`H1`: `title_written_ranges` (`2,400` copies × `600` ahead)** | **1.54 ms** | **0.32 ms** | **-1.22 ms** | **4.80×** | `PASS` |
| `H2`: `prepare_prelude` (`677`) + `record_preludes` (`139` D3D12) | 0.43 ms | 0.27 ms | -0.16 ms | 1.60× | `PASS` |
| **`H3`: `refresh_front` + `15,714` `batch.add` ahead lookups** | **1.40 ms** | **0.54 ms** | **-0.86 ms** | **2.59×** | `PASS` |
| **TOTAL MEASURED** | **3.37 ms** | **1.13 ms** | **-2.24 ms** | **2.98×** | `PASS` |

## 4. Next Action
Ship `H1 + H3` (`VICTORY_STEPS_FAST=1`, 0 new threads) + `VICTORY_LISTED_TWINS=0` (`5,025 -> 0 raw twins/f`) alongside lightweight `STEPS_SPLIT[0..7]` sub-timers (`front_pre`, `forwards`, `run_deferred`, `prelude_prep`, `prelude_rec`, `list_collect`, `tex_and_end`) to account for the remaining ~4–5 ms of real-game `lists' steps` overhead with 0.01 ms precision.
