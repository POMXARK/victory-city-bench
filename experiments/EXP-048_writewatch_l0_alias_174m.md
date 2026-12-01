# EXP-048: Full 174 MiB (`0xae00000`) Sub-Buffer Foundation Proof (`MEM_PRIVATE | MEM_WRITE_WATCH` + `OpenExistingHeapFromAddress1` vs GPU Diff)

- **Date:** 2026-11-30
- **Hardware:** NVIDIA GeForce RTX 5080 16 GB (ReBAR ON, Agility SDK `1.614.1`) + AMD Ryzen 7 5700X (8C/16T, 32 MB L3) + 32 GB DDR4
- **Binary & Source:** `victory-city-bench.exe --exp048` (`src/exp048_writewatch_l0_alias.rs`)
- **Raw JSON:** `experiments/exp048_writewatch_l0_alias.json`
- **Theorem Established:** **`T53`**

## 1. [DISCOVERY TRACE]
- `EXP-047B` (`T52`) proved that all 6 hot guarded `4 MiB` buckets (`0x3d000000`, `0x3d800000`, `0x3dc00000..0x3f400000`: `494–878` blocks/f `VirtualProtect` = `45–80 ms` VP, `25–129 ms` `GUARDS` mutex wait, `~400` VEH faults/f, `19.4 ms` `moves`) live inside the single **`185 MiB` 32-bit graphics reservation** (`0x3d150000+0xb900000`):
  - **`0x3d150000..0x3dc50000` (`11 MiB`):** shader-visible descriptor heaps (`descriptor.rs:2204` -> `watch::track`).
  - **`0x3dc50000+0xae00000` (`174 MiB`):** the single 32-bit `Card` buffer (`[0..24 MiB)` CPU constant ring + `[24..174 MiB)` `2.0 GB/f` GPU skinning bound via full-tail root SRVs `draw.rs:2538-2556`).
- Because `xmem.rs` mapped this un-aliased `185 MiB` 32-bit reservation (`port.rs:17-18`: never tile-mapped by `CopyPageMappings`) via `CreateFileMappingW(SEC_RESERVE)` + `MapViewOfFile3` (`MEM_MAPPED`), Win32 `GetWriteWatch` (`MEM_PRIVATE`-only) was unavailable and `OpenExistingHeapFromFileMapping` refused `SEC_RESERVE`, forcing `VirtualProtect(PAGE_READONLY) + VEH + GUARDS`.
- **Two Unknown Hardware Questions Tested on RTX 5080 + Windows 11:**
  1. **Probe `P1`:** Does `ID3D12Device13::OpenExistingHeapFromAddress1` succeed on `MEM_PRIVATE | MEM_WRITE_WATCH`, AND does `GetWriteWatch(WRITE_WATCH_FLAG_RESET)` continue to detect `100%` of CPU writes (`missed_writes == 0`) while the `L0` heap is live?
  2. **Discriminating 4-Mode Benchmark (`174 MiB` buffer, `24 MiB` hot ring, `14` real `ExecuteCommandLists` submits/f, `14 MiB/f` CPU writes + `2.0 GB/f` GPU skinning in `L1` GDDR7, `bg=14` contention threads):**
     - **`M1` Emulated:** `SEC_RESERVE MEM_MAPPED` + `VirtualProtect(RO)` + `VEH` + `memcpy -> UPLOAD -> L1`
     - **`M2` ($H_A$ Combo King):** `MEM_PRIVATE | MEM_WRITE_WATCH` + `GetWriteWatch` + `OpenExistingHeapFromAddress1` Direct `L0` Alias DMA -> `L1` (`0` VP, `0` VEH, `0` CPU memcpy)
     - **`M3` ($H_B$ WriteWatch):** `MEM_PRIVATE | MEM_WRITE_WATCH` + `GetWriteWatch` + `memcpy -> UPLOAD -> L1` (`0` VP, `0` VEH)
     - **`M4` ($H_C$ Alias + GPU Compute Diff):** `MEM_MAPPED` 2nd `MapViewOfFile` `OpenExistingHeapFromAddress1` + GPU CS diff/copy `24 MiB -> L1` (`0` VP, `0` VEH, `0` GetWriteWatch, `0` CPU memcpy)

## 2. Measured Hardware Results (RTX 5080, `30` frames after `4` warmup, `bg=14`)

### Probe `P1`
- `ID3D12Device13::OpenExistingHeapFromAddress1` on `MEM_PRIVATE | MEM_WRITE_WATCH` (`24 MiB` inside `174 MiB`): **`OK` (`true`)**
- `GetWriteWatch(WRITE_WATCH_FLAG_RESET)` while `L0` heap is live and placed buffer is active: **`rc_reset=0`, `rc_check=0`, `64/64` pages detected (`100%`, `missed_writes == 0`)**

### 4-Mode Comparison Table

| Mode | CPU Total | CPU Write | Track | CPU `memcpy` | Submit+Sync | GPU TS | `VP/f` | `VEH/f` | `missed` | Status |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---|
| **`M1` Emulated (`MEM_MAPPED`+VP+VEH+memcpy->L1)** | `16.12 ms` | `3.39 ms` | `0.74 ms` | `1.30 ms` | `10.68 ms` | `0.29 ms` | `224` | `224` | `0` | PASS |
| **`M2` $H_A$ Combo (`MEM_WRITE_WATCH` + `L0` Alias DMA->L1)** | **`5.96 ms`** (**`2.70×`**) | `2.21 ms` | `0.63 ms` | **`0.00 ms`** | `3.12 ms` | `1.31 ms` | **`0`** | **`0`** | `0` | **PASS (#1)** |
| **`M3` $H_B$ WriteWatch (`MEM_WRITE_WATCH` + memcpy->L1)** | **`6.59 ms`** (**`2.45×`**) | `2.32 ms` | `0.60 ms` | `1.30 ms` | `2.37 ms` | `0.29 ms` | **`0`** | **`0`** | `0` | **PASS (#2)** |
| **`M4` $H_C$ Alias + GPU Diff (`MEM_MAPPED` `L0` CS->L1)** | `32.51 ms` (`0.50×`) | `0.07 ms` | `0.00 ms` | `0.00 ms` | `32.42 ms` | `27.56 ms` | `0` | `0` | `0` | **REFUTED** |

## 3. Verdict & Promotion Plan
1. **`M4` ($H_C$ GPU Compute Diff on `24 MiB` across `14` submits/f) is REFUTED (`27.56 ms` GPU wall = `336 MiB/f` PCIe reads + L1 diff):** never implement unguarded GPU-side polling diff over PCIe!
2. **`P1` + `M2`/`M3` (`T53`) prove the winning native PC foundation:**
   - **Phase 1 (`M3` foundation in `xmem.rs`):** Back the un-aliased `185 MiB` 32-bit graphics reservation with `MEM_PRIVATE | MEM_WRITE_WATCH`, immediately killing `100%` of `VirtualProtect`, `VEH`, and `GUARDS` mutex contention across both the `11 MiB` descriptor heaps and the `174 MiB` buffer while keeping `2.0 GB/f` skinning in `L1` GDDR7 and enabling `4 KiB` sub-page granularity (`VICTORY_PAGE_PARTS`).
   - **Phase 2 (`M2` zero-copy `Card::staging` in `shadow.rs`):** Open `OpenExistingHeapFromAddress1` directly over the `MEM_PRIVATE | MEM_WRITE_WATCH` `174 MiB` buffer as `Card::staging`, eliminating `CPU memcpy` (`1.30 ms -> 0.00 ms`) and `174 MiB` duplicate staging RAM while `GetWriteWatch` continues reporting `100%` of dirty `4 KiB` pages (`P1`).
