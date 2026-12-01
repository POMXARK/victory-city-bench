# EXP-011 — Submitting-Thread Critical Path Silicon Proof: Batched `CopyDescriptors` for `card_steps` (`30.8×`) & `wide_spin` Wakeup Law

- **Date:** `2026-11-29`
- **Host:** NVIDIA GeForce RTX 5080 16 GB (BIOS ReBAR ON, Agility SDK `1.614.1`) + AMD Ryzen 7 5700X (8C/16T, 32 GB DDR4)
- **Binary:** `victory-city-bench --exp011 --json-out exp011_results.json` ([`src/exp011.rs`](../src/exp011.rs), raw JSON: [`exp011_results.json`](./exp011_results.json))

---

## 1. Motivation & Hypotheses (from `EXP-010` / `T16`)
In `EXP-010`, the submitting-thread serial critical path took **`43.8 ms/frame`** while the RTX 5080 was `20.3 ms` idle (`GPU = 0.0 ms` submit wait). Two direct serial critical-path bottlenecks were isolated:
1. **`card_steps` (`4.4 ms/frame` for `3,752` fills, `0` buffer copies, `1,324 KB` across `16` submissions):**
   - **$H_1$:** Per-slot `SHADER_HEAPS.read()` across 6–8 cores (Gate 15 MOESI ping-pong), redundant `buffer.GetGPUVirtualAddress()` COM calls, per-fill `Box<dyn Iterator>` heap allocations, and `3,752 × (CreateCBV + CopyDescriptorsSimple + CreateSRV + CopyDescriptorsSimple)` (`18,800` D3D12 calls/frame!) dominate `card_steps`.
   - **$H_2$:** Because `~3,760` fills reference only `~384` unique `(offset, size)` places in the submission's `between` buffer, building each unique `(CBV, raw SRV)` pair ONCE into a non-shader-visible CPU descriptor heap and scattering them to all `3,760` destination slots via **ONE single `ID3D12Device::CopyDescriptors` call per submission** (`784` D3D12 calls/f total = `24×` fewer calls) will collapse slot updates by **`>20×`** on the single submitting thread (zero multithreaded races!).
2. **`wide_each_scoped` (`41` flushes/frame × `6` workers):**
   - **$H_3$:** Spinning workers briefly (`VICTORY_WIDE_SPIN`) eliminates Windows condvar wakeup jitter (`~50+ µs` per flush), whereas spinning for less than the inter-flush gap (`50 µs < 150 µs`) wastes cycles and still pays the condvar sleep/wake penalty.

---

## 2. Measured Bare-Metal Silicon Results (RTX 5080 + Ryzen 7 5700X)

### Part A — `card_steps` `3,760` Fills/Frame (`16` Submits, `384` Unique Places, `1M` Tier-2 Heap)

| Variant | Time (`ms/frame`) | Speedup vs Baseline | D3D12 Calls / Frame |
|---|---:|---:|---:|
| `A_baseline_6T_RwLock_GetGPUVA_staged_kept_Box` | `5.374` | `1.00×` | `18,800` |
| `B_1T_hoist_RwLock_baseGpu_noBox_still_CreateEach` | `1.614` | **`3.33×`** | `15,040` |
| `C_unique_cache_CopyDescriptorsSimple_with_kept` | `0.889` | **`6.04×`** | `8,288` |
| **`D_unique_cache_1x_CopyDescriptors_per_submit_with_kept`** | **`0.175`** | **`30.79×`!** | **`784`** |
| `E_unique_cache_1x_CopyDescriptors_no_kept_mutex` | **`0.144`** | **`37.36×`!** | **`784`** |

### Part B — `wide_each_scoped` `41` Flushes/Frame × `6` Workers (`150 µs` Inter-Flush Gap)

| `spin_us` | Total (`ms/f`) | Wakeup + Sync Overhead (`ms/f`) | Verdict |
|---:|---:|---:|---|
| `0 µs` | `6.76` | `0.608` | Baseline |
| `50 µs` | `8.09` | **`1.944`** (`+1.34 ms` REGRESSION!) | **DEAD ZONE:** `spin < gap` spins then STILL parks on condvar! |
| **`200 µs`** | **`6.22`** | **`0.071`** (**`8.6×` lower!**) | **OPTIMUM:** `spin > gap` avoids OS sleep completely |
| `500 µs` | `6.23` | `0.075` | Diminishing return |

---

## 3. Silicon Verdict & Occam Distillation (`T17`, `T18`)
- **Theorem `T17` (Batched `ID3D12Device::CopyDescriptors` Scatter Law — `30.8×`):** Replacing per-slot `6T` `RwLock::read()` + `GetGPUVirtualAddress()` + `CreateCBV`/`CreateSRV` (`18,800` D3D calls/f, `5.374 ms`) with unique-place CPU prebuild + **1 single batched `ID3D12Device::CopyDescriptors` call per submission** (`784` D3D calls/f) collapses `3,760` CBV+twin updates to **`0.175 ms/f` (`30.79×`)** with full `kept` lifetime safety and zero multi-thread lock contention.
- **Theorem `T18` (Worker-Spin Dead-Zone Law):** Worker spin duration MUST satisfy $T_{\text{spin}} > T_{\text{gap}}$ (`200 µs` -> `0.071 ms` wakeup, `8.6×` faster than `0 µs`). Setting $0 < T_{\text{spin}} < T_{\text{gap}}$ (`50 µs < 150 µs`) **regresses `+1.34 ms`** because every worker burns spin cycles and still falls into the OS condvar sleep/wake path.
- **Promotion Action:** Promote **`T17`** (`VICTORY_CARD_SLOTS_BATCH`, default `1`, live A/B toggleable) into `D3D12-host-runtime` (`card_steps.rs` + `descriptor.rs` + `descriptor/host.rs`) and verify in live `EXP-012`!
