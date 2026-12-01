# SIM-002: Double-Copy CPU Upload & Serial `card_before` Wall

- **Status:** `VERIFIED (RTX 5080)`
- **Simulation Module:** [`src/sim_002_double_copy_l0_dma_vs_card_before.rs`](../../src/sim_002_double_copy_l0_dma_vs_card_before.rs)
- **CLI Command:** `victory-city-bench.exe --sim double_copy_l0_dma_vs_card_before [--broken | --fixed] [--json-out <path>]`
- **Hardware Telemetry JSON:** [`sim002_rtx5080.json`](./sim002_rtx5080.json)

## 1. Live Telemetry Origin (Anonymized)

Observed in live console-to-PC D3D12 3D captures on NVIDIA GeForce RTX 5080 16 GB + Ryzen 7 5700X (8C/16T):

- **Per-Frame Host-Copy Upload Profile (18 steady-state 3D buckets):**
  - `15` submissions/frame, `N = 2` frames-in-flight overlap, `14` background CPU threads competing for 8 physical cores.
  - `41.1–49.9 MB/frame` uploaded across `749–922` dirty runs + `17,050–49,503` 4-byte scatter words (`85.3%` on write-only buffers with `0.00 MB` ever fetched back from GPU; `14.7%` on a `MEM_PRIVATE | MEM_WRITE_WATCH` read-write hot buffer).
  - Current submitting-thread cost: `front_copy = 32.7 ms` (Copy #1: Guest RAM -> CPU-side shadow buffer) + `card_before = 20.5 ms` (`send::take` Copy #2: CPU shadow -> WC Upload Ring `5.8–10.7 ms` + synchronous `854` `CopyBufferRegion`, `105` GPU hash dispatches, `317` GPU compare dispatches, and `15` `ExecuteCommandLists`).

## 2. Root Cause Analysis

1. **Double CPU Copy Tax (`88.1 MB/f` copied for `45.9 MB/f` of payload):**
   - Every dirty byte is copied twice on the CPU (Guest -> CPU Shadow -> WC Upload Ring), saturating DDR4 memory bandwidth and L3 cache under 14-thread contention.
2. **Unused Zero-Copy `L0` Alias DMA on `MEM_PRIVATE | MEM_WRITE_WATCH`:**
   - Even after backing the hot read-write pool with `MEM_PRIVATE | MEM_WRITE_WATCH` (`T53` Phase 1), bytes still travel through two CPU copies and scalar scatter packing instead of GPU `CopyBufferRegion` directly from an `OpenExistingHeapFromAddress1` `L0` alias into `L1` GDDR7.
3. **Redundant Write-Only Hash/Compare Dispatches & Synchronous Recording:**
   - Running `105` hash + `317` compare dispatches across buffers that are never read back from GPU (`85.3%` of upload traffic) and recording all `15` command lists synchronously stalls the submitting thread.
4. **Silicon Discovery Caught During Simulation (`CreateThread` Contention Penalty):**
   - Spawning per-submission worker threads (`std::thread::scope`, `60` spawns/frame under `bg = 14`) regressed single-pass WC copy from `4.52 ms` to `9.27 ms` (`2.05×` slower) due to OS thread-creation/scheduling stalls. Direct zero-spawn sequential WC copy (or persistent lock-free pools) immediately dropped copy time to `3.84 ms`.

## 3. Verified Fix Architecture (`--fixed`)

1. **Zero-Copy `L0` Alias DMA -> `L1` GDDR7:** Open `ID3D12Device13::OpenExistingHeapFromAddress1` over the `MEM_PRIVATE | MEM_WRITE_WATCH` read-write buffer and DMA dirty runs + scatter ranges directly from Guest `L0` -> `L1` GDDR7 (`0.0 MB` CPU copy, `100%` `GetWriteWatch` detection).
2. **Single-Pass Direct Upload for Write-Only Buffers:** Copy write-only streaming buffers (`37.5 MB/f`) once directly from Guest RAM -> WC Upload Ring (eliminating intermediate CPU shadow allocation and Copy #1).
3. **Write-Only Hash/Compare Elision:** Skip GPU hash/compare dispatches on buffers with zero declared GPU-to-CPU readbacks (`420 -> 60` dispatches/frame, `-85.7%`).
4. **Pipelined Async Command-List Recorder (`publish`):** Offload `CopyBufferRegion` recording and `ExecuteCommandLists` to a dedicated recorder thread overlapped with submitting-thread preparation (`1.47 -> 0.07 ms` handoff).

## 4. RTX 5080 Hardware Verification Results

Measured on **NVIDIA GeForce RTX 5080 + Ryzen 7 5700X** (`sim002_rtx5080.json`, `bg = 14` contention threads, `15` submissions/frame, `855` runs + `30,000` scatter words, `45.9 MB/f` payload, GPU compute checksum verified every frame):

| Mode | Submitting Thread (Mean) | Submitting Thread (p50) | Stage 1 (Copy #1 / WW) | Stage 2 (Copy #2 / Single WC) | Stage 3 (Record / Handoff) | Full Frame Wall | CPU Copied | GPU Hash+Cmp | `missed_writes` | Verdict |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---|
| `--broken` | `12.79 ms` | `12.15 ms` | `6.81 ms` | `4.52 ms` | `1.47 ms` | `17.92 ms` | `88.1 MB/f` | `420/f` | `0` | `PASS` (Red State) |
| `--fixed` | **`5.53 ms` (`2.31×`)** | **`5.32 ms` (`2.28×`)** | **`1.62 ms` (`-76%`)** | **`3.84 ms`** | **`0.07 ms` (`21×`)** | **`6.39 ms` (`2.80×`)** | **`37.5 MB/f` (`-57%`)** | **`60/f` (`-86%`)** | **`0`** | **`PASS` (Green State)** |

## 5. Production Integration Contract

- Phase 1 (lowest risk): Enable pipelined async `card_record` handoff (`publish` path in `host.rs:9083`) and skip hash/compare passes on buffers without declared GPU writes.
- Phase 2 (zero CPU copy on 32-bit hot buffer): Promote `T53` Phase 2 (`M2` `OpenExistingHeapFromAddress1` `L0` alias DMA -> `L1` GDDR7) for `MEM_PRIVATE | MEM_WRITE_WATCH` buffers, eliminating both `shadow.card_data()` and `send::take` CPU copies.
- Phase 3 (write-only streaming buffers): Eliminate intermediate CPU shadow copy (`shadow.card_data()`) for write-only streaming buffers and copy directly Guest RAM -> WC Upload Ring without per-submission thread spawns.
