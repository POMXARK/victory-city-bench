# EXP-046: Isolated 24 MiB Hot-Bucket Root-Cause Proof (`VP+VEH+memcpy` vs `L0` Alias `OpenExistingHeapFromAddress1` vs `L0 DMA -> L1 GDDR7` vs ReBAR `GPU_UPLOAD`)

## 1. Metadata & Apparatus
- **Date:** 2026-11-29 (UTC)
- **Host:** NVIDIA GeForce RTX 5080 16 GB (BIOS ReBAR ON, Agility SDK `1.614.1`) + AMD Ryzen 7 5700X (8C/16T, 32 MB L3) + 32 GB 2-channel DDR4
- **Binary:** `victory-city-bench --exp046 --json-out experiments/exp046_hot24m.json` (`src/exp046_hot24m.rs`)
- **Raw Artifact:** [`exp046_hot24m.json`](./exp046_hot24m.json)

## 2. Formal Mathematical Model & Competing Hypotheses
- **Observed Anomaly (from live `EXP-038`/`EXP-043` X-Ray):** Six `4 MiB` `MEM_MAPPED` (`SEC_RESERVE`) buckets (`24 MiB = 384 × 64 KiB` blocks inside the 32-bit graphics reservation) generate `14×/f` `VirtualProtect(PAGE_READONLY)` calls (`224–692` blocks/f -> `22.8–40.9 ms` VP + `9.7–60.6 ms` `GUARDS` lock wait + `325–394` VEH faults + `12–35 ms` `memcpy`), even though total written payload is only `~14.27 MiB/f` (`~1 MiB/submit`) plus `~3.0 MiB/f` guest CPU reads.
- **Physical Lower Bound:**
  - CPU Write-Back `14 MiB` + `3 MiB` read on dual-channel DDR4 (`~20 GB/s`): $T_{\text{CPU,min}} \approx 0.85\text{ ms}$.
  - PCIe DMA `14 MiB` over `12.8 GB/s` (`T4`/`EXP-005`): $T_{\text{PCIe,min}} = 14 / 12\,800 = 1.09\text{ ms}$.
  - Emulated `VP + VEH + memcpy` (`8.71–14.43 ms` isolated; `> 32 ms` multi-threaded in live) has inefficiency ratio $\rho \approx 10\times\text{–}38\times$.
- **Competing Hypotheses Tested:**
  - **$H_1$ (`M2` Direct `L0` Alias via 2nd `MapViewOfFile` + `ID3D12Device13::OpenExistingHeapFromAddress1`):** Eliminates `100%` of `VP/VEH/memcpy`. Because `24 MiB < 64 MiB` RTX 5080 L2 cache, `Light 24 MB` constant/instance reads stay L2-resident (`GPU < 0.3 ms`), while `Heavy 2 GB` streaming/skinning spills over PCIe (`GPU ~ 5–8 ms`).
  - **$H_2$ (`M3` Zero-Copy `L0` Alias DMA -> `L1` GDDR7 `DEFAULT`):** Eliminates `100%` of `VP/VEH/CPU memcpy`; GPU `CopyBufferRegion` transfers `14 MiB/f` directly from `L0` title RAM to `L1` GDDR7 (`~1.1 ms` GPU), keeping `2 GB/f` shader reads in GDDR7 (`4,678 GB/s` -> total GPU `~1.3 ms`).
  - **$H_3$ (`M4` Direct ReBAR `D3D12_HEAP_TYPE_GPU_UPLOAD` `WC`):** Per `D3D12GPUUploadHeaps.md:41` and `T6`, `3 MiB/f` CPU reads from `WRITE_COMBINE` memory collapse to `~4–10 MB/s` (`> 300 ms` CPU -> DEAD END for read-write pools).

## 3. Controlled Workload (`bg = 14` Contention Threads)
- `24 MiB` (`384 × 64 KiB` blocks), `14` submits/frame, `16` dirty blocks (`1 MiB`) strided-written per submit (`14 MiB/f`), `224 KiB` CPU reads/submit (`3.06 MiB/f`), `40` measured frames + `5` warmup frames.
- Verified byte-exact GPU output (`missed_writes == 0` on every block of every frame) with hardware `D3D12_QUERY_TYPE_TIMESTAMP`.

## 4. Measured Results on RTX 5080 + Ryzen 7 5700X

| Architecture | GPU Load | CPU mean | CPU p50 | CPU p90 | GPU ts | VP/f | VEH/f | CPU rd | Missed |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|
| **`M1` VIctory Emulated (`VP+VEH+memcpy->L1`)** | Light `24 MB` | `8.71 ms` | `8.72 ms` | `9.05 ms` | `0.07 ms` | `224.0` | `224.0` | `0.14 ms` | **`0`** |
| **`M2` `H1` Direct `L0` Alias (`OpenFromAddr1`)** | Light `24 MB` | **`1.41 ms`** (`6.18×`) | `1.38 ms` | `1.47 ms` | **`0.14 ms`** | **`0.0`** | **`0.0`** | `0.10 ms` | **`0`** |
| **`M3` `H2` ZeroCopy `L0` DMA -> `L1` GDDR7** | Light `24 MB` | **`1.73 ms`** (`5.04×`) | `1.72 ms` | `1.88 ms` | `1.09 ms` | **`0.0`** | **`0.0`** | `0.12 ms` | **`0`** |
| **`M4` `H3` ReBAR `GPU_UPLOAD` (`WC` direct)** | Light `24 MB` | `733.78 ms` | `818.41 ms` | `823.60 ms` | `0.01 ms` | `0.0` | `0.0` | `727.42 ms` | **`0`** |
| **`M1` VIctory Emulated (`VP+VEH+memcpy->L1`)** | Heavy `2 GB` | `14.43 ms` | `14.02 ms` | `16.20 ms` | `0.29 ms` | `224.0` | `224.0` | `0.14 ms` | **`0`** |
| **`M2` `H1` Direct `L0` Alias (`OpenFromAddr1`)** | Heavy `2 GB` | **`1.51 ms`** (`9.56×`) | `1.43 ms` | `1.78 ms` | `5.88 ms` | **`0.0`** | **`0.0`** | `0.11 ms` | **`0`** |
| **`M3` `H2` ZeroCopy `L0` DMA -> `L1` GDDR7** | Heavy `2 GB` | **`1.54 ms`** (`9.37×`) | `1.51 ms` | `1.70 ms` | **`1.29 ms`** | **`0.0`** | **`0.0`** | `0.11 ms` | **`0`** |
| **`M4` `H3` ReBAR `GPU_UPLOAD` (`WC` direct)** | Heavy `2 GB` | `774.91 ms` | `835.12 ms` | `841.41 ms` | `0.22 ms` | `0.0` | `0.0` | `768.09 ms` | **`0`** |

## 5. Silicon Verdict & Promotion Deduction (`T51`)
- **$H_3$ (`GPU_UPLOAD` `WC` direct) REFUTED (`733–775 ms`):** Even `3.06 MiB/f` of CPU reads destroys frame time (`727–768 ms`, `4.2 MB/s`).
- **$H_1$ (`M2` Direct `L0` Alias via `OpenExistingHeapFromAddress1`) PROVEN FOR `<= 24 MiB` L2-RESIDENT / NON-SKINNING POOLS:** Cuts CPU **`6.18×`** (`8.71 -> 1.41 ms`, `0` VP, `0` VEH, `0` memcpy, `missed_writes == 0`) with only **`0.14 ms` GPU** because `24 MiB` fits inside RTX 5080's `64 MiB` L2 cache!
- **$H_2$ (`M3` ZeroCopy `L0` Alias DMA -> `L1` GDDR7) PROVEN FOR HEAVY `2 GB/f` SKINNING POOLS:** Cuts CPU **`9.37×`** (`14.43 -> 1.54 ms`, `0` VP/VEH/CPU memcpy, `missed_writes == 0`) AND cuts GPU **`4.56×` vs `M2`** (`5.88 -> 1.29 ms`)!
- **Minimal Adapter for `local-opt-runtime`:** Promote targeted `L0` Alias (`OpenExistingHeapFromAddress1` on 2nd `MapViewOfFile` view) **exclusively** for the non-skinning hot `<= 24 MiB` sub-regions inside the 32-bit reservation (e.g., the `11 MiB` pre-buffer `0x4310000..0x4e10000` where `0x4400000` alone burns `19–23×/f` `VP` / `59` blocks/f and has zero `2 GB/f` UAV skinning!) — avoiding `T8`'s `158 ms` skinning wall while eliminating `VP + VEH + memcpy` completely!
