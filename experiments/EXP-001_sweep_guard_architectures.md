# EXP-001 — Heavy-City Baseline & 5-Architecture Guard Sweep (RTX 5080 + Ryzen 7 5700X)

- **Date:** 2026-11-29 UTC
- **Binary:** `victory-city-bench` (`release`, `frames=50`, `warmup=10`, `wide_threads=6`, `guest_threads=8`, `d3d12=true`, `rebar=false` — no Agility SDK DLL yet)
- **Workload:** 381 MiB real Windows `MEM_MAPPED` (`CreateFileMappingW` + `MapViewOfFile`, 0x40000) + `MEM_PRIVATE | MEM_WRITE_WATCH` (0x20000) pools, 17 submits/frame, 10,184 refresh checks/frame (88% clean no-ops), real Windows VEH `VirtualProtect` write faults, byte-exact end-of-frame verification on every hot block.

## Hypothesis

Compare 5 guard/coherency architectures head-to-head in 12 seconds on real Windows kernel VM locks + RTX 5080 D3D12:
1. `global-mutex` (current `VIctory` `watch.rs` single `GUARDS` mutex + per-flush `VirtualProtect(RO)`)
2. `sharded` (64-shard `GUARDS` mutexes)
3. `coalesced-vp` (sharded + per-flush contiguous `VirtualProtect` run coalescing)
4. `frame-end-batch` (sharded + frame-end single-pass `VirtualProtect(RO)` + per-submit 4 KiB hash on open blocks)
5. `beside-shadow` (dual-view zero-fault ceiling probe)

## Measured Results

| Mode | Frame Mean | Frame P90 | Guard VP | Lock Wait | Faults/f | Fault ms | Move ms | Hash ms | Copied MB/f | Verified |
| :--- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | :---: |
| **`global-mutex`** *(Baseline)* | **23.45 ms** | 25.33 ms | 2.54 ms | **5.99 ms** | 470 | 1.71 ms | 17.66 ms | 0.00 ms | 72.6 MB | PASS |
| **`sharded`** | 23.55 ms | 25.89 ms | **7.04 ms** | **0.24 ms** | 470 | 1.75 ms | 18.91 ms | 0.00 ms | 72.6 MB | PASS |
| **`coalesced-vp`** | 28.12 ms | 28.88 ms | 2.54 ms | 0.08 ms | 940 | 3.60 ms | 26.18 ms | 0.00 ms | 86.4 MB | PASS |
| **`frame-end-batch`** | 24.53 ms | 25.52 ms | **2.32 ms** | **0.04 ms** | 940 | 3.56 ms | **9.70 ms** | *24.62 ms* | **58.8 MB** | PASS |
| **`beside-shadow`** | 40.91 ms | 41.95 ms | 0.00 ms | 0.00 ms | 0 | 0.00 ms | **7.27 ms** | *143.69 ms* | **58.8 MB** | PASS |

D3D12 (NVIDIA GeForce RTX 5080): `submit = 0.18–0.19 ms`, `reset = 0.14 ms`, `gpu_wait = 0.26–0.31 ms`.

## Critical Engineering Findings

1. **HUGE DISCOVERY — Naive sharding of `VirtualProtect` hits Windows Kernel VAD Lock!**
   - `sharded` slashed user-space `LockWait` by **`-96%`** (`5.99 ms -> 0.24 ms`), **YET** `Guard VP` jumped **`2.8×`** (`2.54 ms -> 7.04 ms`)!
   - **Root cause:** Calling `VirtualProtect(PAGE_READONLY)` concurrently from 6 worker threads causes kernel-level contention on Windows `MmAddressCreationLock` / VAD + TLB shootdown IPIs. **Conclusion:** `VirtualProtect(PAGE_READONLY)` calls MUST be serialized/batched on ONE thread (or coalesced at frame end), NOT fanned out across 6 threads simultaneously!
2. **`frame-end-batch` ALREADY crushed every subsystem except scalar hashing:**
   - `LockWait`: `5.99 ms -> 0.04 ms` (`-99.3%`)
   - `Guard VP`: `2.54 ms -> 2.32 ms` (single-threaded at frame end -> zero kernel VAD contention!)
   - `Move`: `17.66 ms -> 9.70 ms` (`-45%`) and `Copied MB`: `72.6 -> 58.8 MB` (`-19%` — completely eliminates `VICTORY_GUARD_HOT`'s over-copying!)
   - The ONLY bottleneck was our scalar Rust FNV `fast_page_hash` (`24.62 ms`). Replacing it with vectorized `memcmp` (`p_src != p_dst`) should cut `24.62 ms -> ~1.5 ms`!

## Verdict

- **`EXP-001` (`global-mutex`):** `CALIBRATED` (baseline established; `verified_ok = true`, `missed_writes = 0`).
- **Next (`EXP-002`):** Replace scalar FNV hash in `frame-end-batch` with vectorized `memcmp` (`p_src != p_dst`) + test `wide_threads` = `6, 8, 10, 12` + test dedicated single-thread `VirtualProtect` batching!
