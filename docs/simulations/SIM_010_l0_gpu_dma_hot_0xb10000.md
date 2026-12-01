# SIM-010: `0xb10000+0xae00000` (174 MiB `MEM_MAPPED`) Hot Cluster — `OpenExistingHeapFromAddress1` L0 DMA / `CS_PREV_DIFF` vs `MEM_WRITE_WATCH` 4 KiB vs `VirtualProtect + VEH`

## 1. Problem Statement & Empirical Motivation
In the post-`SIM-008` diagnostics capture (`v3003_shard1_diag_clean.log`, RTX 5080 + Ryzen 7 5700X 8C/16T), after eliminating the `GUARDS` lock convoy (`VICTORY_GUARD_SHARDED=1`, `refreshes 33.2 -> 19.4 ms`), **one single 174 MiB `MEM_MAPPED` (`0x40000`) buffer (`0xb10000+0xae00000`)** accounts for the dominant share of all remaining CPU memory-tracking overhead:
- `copied from 0xb10000+0xae00000 (memory 0x40000): 10.3x/frame, 1877.74 MB/frame, 9.34 ms/frame`
- `564–591 blocks made read-only`, `25.8–33.4 ms changing protections` (`VirtualProtect(RO)`), and `501–594 write faults/frame (20.25 ms)` (`VEH`), plus `15.0–30.6 ms` guard lock contention across threads.
- Meanwhile, `SIM-009` proved that keeping hot blocks open (`PAGE_READWRITE`) and scanning on CPU via `copy_mapped` causes an `8.6×` read explosion (`41 -> 354 MB/f`, `refr 19.2 -> 63.1 ms`), and upstream `xmem.rs:1936` confirmed that placing all 174 MiB in-place in L0 (`VICTORY_PORT_CONSTANTS=1`) forces GPU skinning reads over PCIe (`300 ms/f`, `2.6–3.3 FPS`).

## 2. Competing Hypotheses Tested on RTX 5080 Silicon
Workload geometry (`src/sim_010_l0_gpu_dma_hot_0xb10000.rs`):
- `174 MiB` (`0xae00000`) backing (`SEC_RESERVE MEM_MAPPED` for `M0..M3`; `MEM_PRIVATE | MEM_WRITE_WATCH` for `M4..M5`), `550` hot `64 KiB` blocks (`34.375 MiB`), `10` submits/frame, `55` dirty blocks/submit (`4` sparse `4 KiB` pages mutated per block).
- Concurrent GPU UAV writes (`CS_UAV_WRITE` at byte offset `8192` inside every hot block on submit 0, verified preserved at submit 9) + `1.5 GB/f` GDDR7 skinning read (`CS_VERIFY_SRC`) + concurrent `128 MiB` `GetWriteWatch` VAD-lock probe + `8` background CPU worker threads.
- Strict hardware-readback invariants: `missed_writes == 0` AND `uav_clobbers == 0`.

| Mode | Architecture | Hypothesis |
|---|---|---|
| `M0` | `MEM_MAPPED` + 64-stripe `VirtualProtect(RO)` + VEH + 64 KiB `memcpy` -> `UPLOAD` -> `L1` | Current `v3003` baseline |
| `M1` | `OpenExistingHeapFromAddress1` on `alias_map` -> blind `CopyBufferRegion` `34.4 MiB/sub` (`344 MiB/f`) on `DIRECT` | Raw PCIe DMA ceiling + UAV clobber control |
| `M2` | `OpenExistingHeapFromAddress1` -> `CS_PREV_DIFF` (`gL0` vs `gPrevL1` -> update `gL1` + `gPrevL1` only on changed `uint4`s) | Zero VP/VEH/memcpy + zero UAV clobber on `MEM_MAPPED` |
| `M3` | Dedicated `COPY` queue DMA (`gL0 -> gStageL1`) + GDDR7-only `CS_PREV_DIFF` (`gStageL1` vs `gPrevL1` -> `gL1`) | Hardware Copy Engine offload |
| `M4` | `MEM_PRIVATE \| MEM_WRITE_WATCH` + `GetWriteWatch` `4 KiB` dirty pages + `OpenExistingHeapFromAddress1` `L0 -> L1` DMA | Hardware dirty-page tracking + zero-copy GPU DMA |
| `M5` | `MEM_PRIVATE \| MEM_WRITE_WATCH` + `GetWriteWatch` `4 KiB` dirty pages + CPU `memcpy` -> `UPLOAD` -> `L1` | Hardware dirty-page tracking on existing `victory-gpu` path (`0` D3D12 changes!) |

## 3. Measured Results (`NVIDIA GeForce RTX 5080`, `Ryzen 7 5700X`, `24` frames)
Command:
```powershell
victory-city-bench.exe --sim l0_gpu_dma_hot_0xb10000 --json-out C:\temp\sim010_rtx5080.json
```
Raw JSON: [`sim010_rtx5080.json`](./sim010_rtx5080.json)

| Mode | CPU Frame | VP/WW Track | CPU memcpy | Concurrent WW | GPU DMA/Diff | GPU Total | VP/f | VEH/f | Missed | UAV Clobbers | Result |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---|
| `M0_BASELINE_VP_VEH_COPY` | **23.65 ms** | 1.62 ms | 3.31 ms | 0.57 ms | 0.07 ms | 0.22 ms | 550 | 550 | 0 | 13,860 | Baseline |
| `M1_L0_BLIND_DMA_DIRECT` | 29.17 ms | 0.00 ms | 0.00 ms | 0.66 ms | 26.45 ms | 26.61 ms | 0 | 0 | 0 | 15,400 | **FALSIFIED** (PCIe wall + clobber) |
| `M2_L0_GPU_PREV_DIFF_DIRECT` | 31.37 ms | 0.00 ms | 0.00 ms | 0.63 ms | 28.58 ms | 28.82 ms | 0 | 0 | 0 | **0** | **FALSIFIED** (PCIe wall) |
| `M3_L0_COPY_Q_STAGE_DIFF` | 29.72 ms | 0.00 ms | 0.00 ms | 0.62 ms | 26.56 ms | 26.80 ms | 0 | 0 | 0 | **0** | **FALSIFIED** (PCIe wall) |
| **`M4_WW_4K_L0_DMA`** | **5.23 ms** | **0.41 ms** | **0.00 ms** | **0.51 ms** | **0.63 ms** | **0.78 ms** | **0** | **0** | **0** | **0** | **WINNER (`4.52×` / `-18.42 ms`)** |
| **`M5_WW_4K_CPU_MEMCPY`** | **6.32 ms** | **0.49 ms** | **0.85 ms** | **0.61 ms** | **0.28 ms** | **0.43 ms** | **0** | **0** | **0** | **0** | **WINNER (`3.74×` / `-17.33 ms`, native `victory-gpu`!)** |

## 4. Key Architectural Findings
1. **PCIe 4.0 x16 DMA Wall (`13.0 GB/s` on AM4 Ryzen 7 5700X) Falsifies Un-tracked L0 Scans (`M1`/`M2`/`M3`):**
   Because the title binds `0xb10000+0xae00000` as a single `174 MiB` buffer (`1877.74 MB/f / 10.3x = 182.3 MB` asked per refresh), scanning even just a `34.4 MiB` hot subset `10×/frame` (`344 MiB/f`) over PCIe 4.0 costs **`26.45–28.58 ms/f` GPU** — slower than `M0` (`23.65 ms`). `SIM-010` prevented a wasted emulator detour.
2. **Double-Snapshot `CS_PREV_DIFF` (`gL0` vs `gPrevL1` -> `gL1` + `gPrevL1`) Solves UAV Clobber (`0` clobbers vs `15,400`):**
   Whenever GPU-side diffing is used on bounded dirty ranges, comparing against a `gPrevL1` CPU-only snapshot in GDDR7 preserves all concurrent GPU UAV writes (`uav_clobbers == 0`, `missed_writes == 0`).
3. **`M4`/`M5` (`MEM_PRIVATE | MEM_WRITE_WATCH` on the Never-Aliased 32-bit Reservation `0x10000+0xb900000`) Is the True `3.74×–4.52×` Breakthrough:**
   - `port.rs:15-18` already documents that `0xb10000+0xae00000` is **never tile-mapped (`CopyPageMappings` never touches it)** and is only ever mapped once into the single `185 MiB` `32-bit` reservation (`0x10000+0xb900000`).
   - Backing that single never-aliased reservation with `MEM_PRIVATE | MEM_WRITE_WATCH` (`M5`) eliminates **100% of `VirtualProtect(RO)` (`550 -> 0`) and `VEH` faults (`550 -> 0`)**, drops transfer granularity from `64 KiB` to `4 KiB` (`4×` less bandwidth, `0` UAV clobbers in non-CPU pages), cuts frame time **`23.65 -> 6.32 ms` (`3.74×`)**, and works immediately with `victory-gpu`'s existing `GetWriteWatch` (`0x20000`) pipeline (`0` D3D12 rewrite required). Adding `OpenExistingHeapFromAddress1` dirty-page DMA (`M4`) pushes it further to **`5.23 ms` (`4.52×`)**.
