# Victory City Bench — First-Principles Silicon Lab for Gen9 Console-to-PC D3D12 Translators

> **Headline Result (`EXP-046` / `EXP-048` / `EXP-048B–C`, Theorems `T51` & `T53`):**
> **How we stopped guessing emulator flags and broke the `VirtualProtect` + VEH wall:**
> - **Isolated RTX 5080 Lab (`--exp048`):** **`2.70×` memory sync speedup** (`16.12 -> 5.96 ms`, `0` `VP/f`, `0` `VEH/f`, `0.00 ms` CPU `memcpy`, `missed_writes == 0`) by combining **`MEM_PRIVATE | MEM_WRITE_WATCH`** with **`ID3D12Device13::OpenExistingHeapFromAddress1`** (Zero-Copy `L0` Alias DMA -> `L1` GDDR7).
> - **Live Production `--release` OOTB (`local-opt-build`):** **`VirtualProtect −86.6%`** (`56.77 -> 7.62 ms/f`), **`VEH` faults `−71.3%`** (`436 -> 125/f`), **`GUARDS` mutex wait `−43.7%`**, `copies −26.0%`, pushing full 3D from `15.44 -> 17.19 FPS` (`+11.3%`, **`59.76 ms`** mean) and opening 3D to **`18.14 FPS`** (**`+51.5%`** vs baseline `11.97 FPS`, `0` errors).

---

## Why First-Principles Silicon Lab Works (4-Rule Methodology & Reusable Artifacts)

Instead of tuning emulator env flags by trial-and-error, every architectural change in this lab follows a strict **Experimental Silicon Physics** protocol (`[DISCOVERY TRACE]` -> isolated `<100`-line repro -> silicon law `T#` -> minimal adapter):

1. **Rule 1 — Hardware Frame Budget Before Code:** Count exact bytes, `64B` cache lines, `4 KiB`/`64 KiB` dTLB entries, and kernel transitions before editing a line (`> 500` `VirtualProtect/frame` = guaranteed contention on Windows `MmAddressCreationLock` + 16-core IPI dTLB shootdowns).
2. **Rule 2 — 100-Line Isolated Silicon Repro Before 4-Minute Game Runs:** Prove every mechanism first on bare-metal Win32 + D3D12 (`victory-city-bench`) with **`missed_writes == 0`** byte-exact verification and real hardware **`D3D12_QUERY_TYPE_TIMESTAMP`** GPU timers.
3. **Rule 3 — Publish Dead Ends Alongside Wins:** Record every refuted hypothesis so no maintainer repeats weeks of wasted work:
   - `D3D12_HEAP_TYPE_GPU_UPLOAD` (`WRITE_COMBINE` ReBAR) for CPU-readable pools: collapses CPU reads to **`4.2–10 MB/s`** (`733–775 ms/f` cliff, `T6` / `T51`).
   - Unguarded GPU Compute Diff over `24 MiB` `L0` Alias across `14` submits/f: **`27.56 ms` GPU PCIe wall** (`336 MiB/f` reads, `T53` `M4`).
   - Guard cooldown tuning (`VICTORY_GUARD_HOT=150..300`): explodes `moves +54%..+208%` (`+23.6..+54.4 ms`, `T27` / `T50`).
   - Whole `174 MiB` skinning pool in `L0`: `2.0 GB/f` over `12.8 GB/s` PCIe hits **`158 ms` GPU wall** (`T8`).
4. **Rule 4 — Strict 3D-Plateau Measurement (Zero 2D Menu Pollution):** Measure production FPS and `Prep ms` strictly on steady 3D gameplay frames (`186–240s` / matched draw counts), never diluted by 2D menus or loading screens.

### Ready-to-Use Artifacts for Maintainers & AI Coding Agents
- **[`AGENTS.md`](./AGENTS.md)** — Drop-in AI agent engineering protocol (`Principles I–IV`: `[DISCOVERY TRACE]`, isolated lab verification gate, 3D-plateau discipline, anti-drift `LAB_STATE.md`).
- **[`docs/THEOREMS_AND_LAWS.md`](./docs/THEOREMS_AND_LAWS.md)** — Master catalog of **53 proven silicon laws & refuted dead ends (`T1`–`T53`)** measured on RTX 5080 + Ryzen 7 5700X.
- **[`LAB_STATE.md`](./LAB_STATE.md)** — `<60`-line North Star state anchor (active baseline, Top-3 laws, Top-3 dead ends, next step).
- **[`POMXARK/bcpack-gpu-sdk`](https://github.com/POMXARK/bcpack-gpu-sdk)** — Standalone C-ABI GPU BCPack decompression library (`v0.16.0`).

---

## Key Proven Results on NVIDIA RTX 5080 (ReBAR ON, Agility SDK 1.614.1) + Ryzen 7 5700X

### 1. Full `174 MiB` Sub-Buffer Foundation Proof (`--exp048`, `24 MiB` Hot Ring + `2.0 GB/f` L1 Skinning, `14` Submits/f, `bg=14`)
Hardware Probe `P1`: **`ID3D12Device13::OpenExistingHeapFromAddress1` succeeds on `MEM_PRIVATE | MEM_WRITE_WATCH`**, and **`GetWriteWatch(WRITE_WATCH_FLAG_RESET)` retains `64/64` (`100%`) write detection** while the `L0` heap is live!

| Mode (`EXP-048`, `missed_writes == 0` verified) | CPU Total | CPU `memcpy` | GPU Timestamp | `VP/f` | `VEH/f` | Verdict |
|---|---:|---:|---:|---:|---:|---|
| `M1` Emulated (`SEC_RESERVE MEM_MAPPED` + `VP` + `VEH` + `memcpy -> L1`) | `16.12 ms` | `1.30 ms` | `0.29 ms` | `224` | `224` | Baseline |
| **`M2` Combo (`MEM_PRIVATE\|MEM_WRITE_WATCH` + `L0` Alias DMA `-> L1`)** | **`5.96 ms` (`2.70×`)** | **`0.00 ms`** | `1.31 ms` | **`0`** | **`0`** | **#1 Winner (`T53`)** |
| **`M3` WriteWatch (`MEM_PRIVATE\|MEM_WRITE_WATCH` + staging `-> L1`)** | **`6.59 ms` (`2.45×`)** | `1.30 ms` | `0.29 ms` | **`0`** | **`0`** | **#2 Shipped (`4e591de`)** |
| `M4` Unguarded GPU Compute Diff (`24 MiB` `L0` CS `-> L1`) | `32.51 ms` (`0.50×`) | `0.00 ms` | `27.56 ms` | `0` | `0` | **Refuted (PCIe wall)** |

### 2. Visual 3D Engine-Analog Benchmark (`--demo-bench`)
Full proofs & raw data: [`experiments/EXP-004_visual_3d_engine_analog_demo.md`](./experiments/EXP-004_visual_3d_engine_analog_demo.md) | [`docs/FUNDAMENTAL_AUDIT.md`](./docs/FUNDAMENTAL_AUDIT.md) | [`docs/references/EMULATOR_SOLUTIONS.md`](./docs/references/EMULATOR_SOLUTIONS.md)

| Architecture (`--demo-bench`) | Indoor (`2,502` draws, `31.25 MB` dirty) | Heavy City (`10,200` draws, `96 MB` dirty) | Architectural Insight |
|---|---:|---:|---|
| **`[1] victory-emulated`** | `71.1 FPS` (`14.07 ms`) | `31.3 FPS` (`31.96 ms`) | `VirtualProtect(RO)` + `256–550` VEH faults + `193` refused `GetWriteWatch` + `9,913` `CreateSRV` + `204` lists + sync `0.5 MB` readback |
| **`[2] victory-fixed-guards`** | `155.7 FPS` (`6.42 ms`) | `51.3 FPS` (`19.48 ms`) | Batched post-copy `VirtualProtect`, 0 refused `GetWriteWatch`, dirty-only SRVs, 16 lists, async readback (`1.6×–2.2×`) |
| **`[3] native-open-existing`** | **`597.2 FPS` (`1.67 ms`)** | **`141.8 FPS` (`7.05 ms`)** | **`ID3D12Device3::OpenExistingHeapFromFileMapping` (`SEC_COMMIT` `L0` Write-Back UMA)** — **`4.5×–8.4×` faster** than emulated AND **`2.0×–2.8×` faster** than ReBAR `GPU_UPLOAD` on strided CPU writes! |
| **`[4] native-rebar-gpu-upload`** | `213.7 FPS` (`4.68 ms`) | `72.6 FPS` (`13.78 ms`) | Agility SDK `D3D12_HEAP_TYPE_GPU_UPLOAD` (`L1` VRAM `WRITE_COMBINE`): strided CPU writes cap at `7.16 GB/s` PCIe WC |
| **`[5] native-pc-indirect`** | `216.3 FPS` (`4.62 ms`) | `73.0 FPS` (`13.70 ms`) | `ExecuteIndirect` collapses `204` command lists (`2.82 ms`) -> `1` list (**`0.08 ms`**, **`35×` faster**!) |

## Documentation & Ledgers

- [`LAB_STATE.md`](./LAB_STATE.md) — Single-file North Star (< 60 lines: baseline, Top-3 laws, Top-3 dead ends, live PR radar, next experiment)
- [`PROGRESS_RTX5080_R7-5700X_32GB.md`](./PROGRESS_RTX5080_R7-5700X_32GB.md) — Complete English Executive Summary & stage-by-stage progress log (`EXP-001`..`EXP-048C` on RTX 5080 16 GB + Ryzen 7 5700X + 32 GB DDR4)
- [`AGENTS.md`](./AGENTS.md) — Formal mathematical, `[DISCOVERY TRACE]`, & scientific methodology rules
- [`docs/THEOREMS_AND_LAWS.md`](./docs/THEOREMS_AND_LAWS.md) — Master sheet of proven silicon laws (`T1`–`T53`), formulas & dead-end refutations
- [`docs/FUNDAMENTAL_AUDIT.md`](./docs/FUNDAMENTAL_AUDIT.md) — Audit of 7 fundamental emulator flaws vs official D3D12 / Win32 / hardware specs
- [`docs/references/EMULATOR_SOLUTIONS.md`](./docs/references/EMULATOR_SOLUTIONS.md) — Battle-tested solutions from `shadPS4`, `Xenia`, `vkd3d-proton`, `RPCS3`, `DXVK`, `AMD D3D12MA`, and Microsoft DX12 Samples
- [`EXPERIMENTS.md`](./EXPERIMENTS.md) & [`experiments_ledger.csv`](./experiments_ledger.csv) — Chronological experiment ledger (`EXP-001`..`EXP-048C`)
- [`VICTORY_PARAMS.md`](./VICTORY_PARAMS.md) & [`victory_params.csv`](./victory_params.csv) — Architectural hardware catalog of every `VICTORY_*` parameter

## Build & Run (Windows x64)

```powershell
cargo build --release
# Copy Microsoft DirectX 12 Agility SDK 1.614.1 D3D12Core.dll into target\release\D3D12\

# EXP-048: Full 174 MiB foundation proof (Probe P1 + MEM_WRITE_WATCH + OpenExistingHeapFromAddress1 vs VP+VEH)
target\release\victory-city-bench.exe --exp048

# EXP-046: Isolated 24 MiB hot-bucket discriminating bench (VP+VEH vs L0 Alias vs L0 DMA->L1 vs ReBAR GPU_UPLOAD)
target\release\victory-city-bench.exe --exp046

# Automated 5-architecture 3D D3D12 benchmark (Indoor + Heavy City)
target\release\victory-city-bench.exe --demo-bench --scene both --frames 60

# Headless multi-threaded guard/VAD/TLB/WriteWatch sweep
target\release\victory-city-bench.exe --mode all --frames 80 --d3d12
```
