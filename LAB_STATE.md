# LAB_STATE.md — Standalone D3D12 & Win32 VM Benchmark Lab

- **Updated (UTC):** 2026-12-01
- **Hardware:** NVIDIA RTX 5080 16 GB (ReBAR ON, DirectX 12 Agility SDK `1.614.1`) + AMD Ryzen 7 5700X (8C/16T, 32 MB L3) + 32 GB DDR4 + Windows 11

## Top Proven Silicon & OS Laws (`docs/THEOREMS_AND_LAWS.md`)
1. **`T53` (`EXP-048`):** `ID3D12Device3::OpenExistingHeapFromAddress1` succeeds on `MEM_PRIVATE | MEM_WRITE_WATCH` with `100%` `GetWriteWatch(WRITE_WATCH_FLAG_RESET)` retention; `L0` alias GPU DMA `-> L1` GDDR7 outperforms CPU ReBAR staging by `2.70x`.
2. **`SIM-006`:** Gating ReBAR `WRITE_COMBINE` placement by `!allow_uav` retains `91.1%` of placement speedup with zero GPU-write readback hazards.
3. **`SIM-007`:** Aligned `1 MiB` chunked cold `PAGE_READONLY` guards (`addr >> 20`) + `>= 4 MiB` hole floor + post-`VirtualProtect` `GetWriteWatch(0)` peek is invariant to floating query boundaries (`3.06x–3.38x`, zero missed writes).
4. **`SIM-008 H2`:** Out-of-global-mutex 64-stripe `VirtualProtect` (`4 MiB` stripes) eliminates global guard lock convoy (`~15–20x` lower mutex wait, `-41.6%` refresh latency, `-45.5%` write-watch latency).
5. **8-Core Ryzen 7 5700X Background-Thread Law:** Spawning or overloading extra high-priority worker threads for fine-grained CPU work starves the main submission thread on 8C/16T CPUs (`GetWriteWatch` / `VirtualProtect` preemption). Inline work elimination consistently beats thread offloading.
6. **Hardware `PAGE_READONLY` Bandwidth Law (`T50` + `SIM-009`):** Leaving hundreds of 64 KiB blocks unguarded (`PAGE_READWRITE`) amplifies CPU read/copy traffic by `8.6x`. Routing known host writes through an unguarded alias view eliminates `MmAddressCreationLock` contention (`VirtualProtect` `-25x`, zero write-watch spikes).
7. **AM4 ReBAR `WC` Write Wall (`SIM-013`):** On Ryzen 7 5700X + RTX 5080, CPU writes to ReBAR `L1 WRITE_COMBINE` saturate at `2.7 GB/s` across `memcpy`, AVX2 non-temporal stores, and 4 threads alike vs `11.3 GB/s` to DDR4 `WRITE_BACK` RAM.
8. **Shared Command Allocator + Batched Inline Copies:** Sharing one `ID3D12CommandAllocator` across sequential prelude command lists cuts allocator resets `~5x` and lowers tail spikes `-30..-40%`; batching small fills under a single QPC + stack fast-path cuts per-frame copy/step overhead `-31..-33%`.

## Closed Dead Ends (Do Not Re-Test)
- Direct `L0` alias on unaligned/high-readback buffers; direct CPU reads from ReBAR `WC` VRAM (`T6`); global `VirtualProtect` lock coalescing (`+19.4 ms`); 4-thread parallel `GetWriteWatch` (`0.76x` kernel VAD serialization); post-open `VirtualProtect(RO)` on pinned `OpenExistingHeapFromAddress1` L0 memory (`0/112` OK); AVX2 NT or multi-threaded writes to AM4 ReBAR `WC` (`2.7 GB/s` ceiling); overloading background threads on 8C/16T CPUs.

## Verified Digital Twins (`docs/simulations/`)
- `SIM-001`..`SIM-003`, `SIM-005`..`SIM-013`: bare-metal D3D12 + Win32 virtual memory microbenchmarks and silicon laws.
