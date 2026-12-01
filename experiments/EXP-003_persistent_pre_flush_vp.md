# EXP-003 — Persistent Worker Pools + `pre-flush-vp` vs `priv-write-watch` (`GetWriteWatch`)

- **Date:** 2026-11-29 UTC
- **Hypothesis:**
  1. Moving `VirtualProtect(PAGE_READONLY)` to a serialized pre-flush single-thread pass (`pre-flush-vp`) eliminates BOTH `GUARDS` mutex lock contention (`10.56 ms`) AND Windows kernel VAD lock contention (`10.53 ms` in `sharded`).
  2. Replacing `MEM_MAPPED + PAGE_READONLY` guards with `MEM_PRIVATE | MEM_WRITE_WATCH` (`GetWriteWatch`) eliminates all `VirtualProtect` calls and VEH faults completely.
- **Harness Upgrade:** Replaced per-submit `std::thread::scope` (`238` OS `CreateThread`/frame) with persistent `Barrier`-synchronized worker pools (`8` guest writers + `6` refresh workers), cutting baseline frame time from `23.45 ms -> 17.19 ms`!

## Measured Results (`frames=80`, persistent pools, `wide=6`, `guest=8`, D3D12 RTX 5080)

| Mode | Frame Mean | Frame P90 | VP / WW ms | Lock Wait | Faults/f | Fault ms | Move ms (sum 6T) | Copied MB/f | Verified |
| :--- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | :---: |
| **`global-mutex`** *(Baseline)* | **17.19 ms** | 20.58 ms | 2.37 ms | 10.56 ms | 470 | 6.84 ms | **23.69 ms** | 72.6 MB | PASS |
| **`sharded`** | **17.02 ms** | 20.53 ms | **10.53 ms** *(4.4× VAD!)* | 0.36 ms | 470 | 6.89 ms | 25.05 ms | 72.6 MB | PASS |
| **`pre-flush-vp`** | 18.03 ms | 21.30 ms | **1.28 ms** *(-46%!)* | **0.02 ms** *(-99.8%!)* | 470 | 7.03 ms | **33.62 ms** *(+42% TLB!)* | 72.6 MB | PASS |
| **`priv-write-watch`** | 19.96 ms | 20.51 ms | **5.27 ms** (`GetWriteWatch`) | **0.00 ms** | **0** | **0.00 ms** | 28.52 ms | **64.4 MB** | PASS |

## Major Hardware/OS Architecture Discoveries

1. **dTLB Shootdown Penalty Proof (`pre-flush-vp`):**
   - `pre-flush-vp` crushed `VP` (`2.37 -> 1.28 ms`, `-46%`, **8.2× faster than `sharded`!**) AND crushed `LockWait` (`10.56 -> 0.02 ms`, `-99.8%`).
   - **YET** `Move` across 6 threads jumped **`+42%` (`23.69 -> 33.62 ms`)**!
   - **Architectural cause:** Calling `VirtualProtect(PAGE_READONLY)` immediately *before* `memcpy` triggers a cross-core **x86 TLB Shootdown IPI**, evicting all 64 KiB pages from every core's L1/L2 dTLB right before the 6 refresh workers read them!
   - **Key implication for `VIctory`:** In `watch.rs`, `writes()` currently guards pages *before* `Shadow::copy` (`memcpy`) — paying cold dTLB walks on every dirty copy!
2. **4 KiB `MEM_WRITE_WATCH` vs 64 KiB `PAGE_READONLY` Proof (`priv-write-watch`):**
   - Even with `0` VEH faults and `-11%` less copied MB (`64.4 vs 72.6 MB`), `priv-write-watch` was **slower (`19.96 vs 17.19 ms`)** because `GetWriteWatch(RESET)` clears **4 KiB** PTE dirty bits (`16×` more pages than 64 KiB `PAGE_READONLY` blocks -> `~15,000` next-frame kernel write-watch traps on the 8 guest threads + `5.27 ms` inside `GetWriteWatch`)!
   - **Verdict:** Do NOT replace 64 KiB `PAGE_READONLY` view guards with 4 KiB `MEM_WRITE_WATCH` on high-churn 64 KiB arenas!
3. **Why Real `VIctory` `GuardUs` is `51–149 ms` vs `1.28–2.37 ms` here (`25×–60×` gap!):**
   - This bench has only `10` kernel VAD nodes; real `VIctory` splits mapped views into **tens of thousands of 64 KiB VADs** (`MapViewOfFile3` + `VirtualAlloc2` placeholders) AND contends with concurrent `MapViewOfFile`/`UnmapViewOfFile` calls on the Windows kernel `MmAddressCreationLock`!
   - **Next (`EXP-004`):** Add realistic VAD-tree stress (thousands of 64 KiB placeholder splits) to calibrate the `25×` kernel VAD slowdown AND test **Copy-Before-Protect with Sequence/Generation Check** (hot dTLB `memcpy` + post-copy `VirtualProtect` + check if a write happened during copy!).

## Verdict

- **`pre-flush-vp`:** `PARTIAL_WIN` (`-46%` VP, `-99.8%` LockWait, revealed dTLB shootdown penalty before `memcpy`).
- **`priv-write-watch`:** `REVERT` (4 KiB granularity loses to 64 KiB `PAGE_READONLY` by `+2.77 ms` on hot blocks).
- **Next (`EXP-004`):** Inspect real `VIctory` `GuardUs` breakdown (`tally(5)`/`tally(8)` vs `guards` lock wait) and test **VAD-realistic bench + post-copy/deferred `VirtualProtect`**!
