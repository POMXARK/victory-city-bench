# AGENTS.md — Victory City Bench Lab Rules

This standalone project (`victory-city-bench`) is a fast, deterministic benchmarking, root-cause auditing, and native-PC prototyping lab reproducing the **exact real buffers, call frequencies, sizes, memory types, command-list complexity, and GPU submission patterns** of a Gen9 console-to-PC translator on Windows (RTX 5080 16 GB ReBAR + Ryzen 7 5700X).

---

## Mandatory Cognitive Loop: Autonomous Scientific Discovery (AI-Newton / AlphaDev Style)

**HARD ENFORCEMENT RULE:** Any response proposing a code edit, architectural change, or parameter switch **WITHOUT** a completed **`[DISCOVERY TRACE]`** block is **INVALID**. Before starting any new task, you MUST first read [`docs/THEOREMS_AND_LAWS.md`](./docs/THEOREMS_AND_LAWS.md) (**Bootstrapping**) so you never re-test already-proven laws or closed dead ends.

Before writing a single line of production code or suggesting any configuration change, you MUST execute these 5 cognitive steps in strict order inside a **`[DISCOVERY TRACE]`** block:

### Step 1: Blind Observation (Strip All Labels & Cargo-Cult Assumptions)
- Pretend no existing framework, flag name, or "best practice" exists.
- Describe the phenomenon purely in raw physical quantities: **bytes moved, cache lines (`64 B`), TLB pages (`4 KiB` / `2 MiB`), syscalls/frame, queue transitions, and measured nanoseconds/milliseconds**.
- State the **Observed Anomaly** and physical inefficiency ratio $\rho$ (e.g., *"Moving `0.5 MB` takes `9.7 ms` instead of the `0.039 ms` PCIe physical floor -> `249×` inefficiency ratio"*).

### Step 2: Competing Causal Hypotheses ($H_1$ vs $H_2$ vs $H_3$)
- Never anchor on the first guess. Generate **at least 2–3 mutually exclusive physical mechanisms** that could explain the anomaly (e.g., *$H_1$: OS kernel VAD lock serialization; $H_2$: x86-64 IPI dTLB shootdown; $H_3$: Write-Combining buffer eviction*).
- For each hypothesis, state its **falsifiable signature** (which exact hardware counter MUST change if this hypothesis is true).

### Step 3: Minimal Discriminating Experiment (`< 100` Lines in `victory-city-bench`)
- Design the smallest possible isolated micro-benchmark using only atomic OS/GPU primitives (`VirtualAlloc`, `MapViewOfFile`, `OpenExistingHeapFromFileMapping`, `ExecuteCommandLists`, `D3D12_QUERY_TYPE_TIMESTAMP`) that cleanly separates $H_1$ from $H_2$ and $H_3$.
- Predict exact numerical bounds **before** running the test.

### Mandatory End-to-End Broken-Pipeline Simulation Rule (Digital Twin Before Live Game)
Whenever a bottleneck or rendering defect spans multiple stages (e.g. `CPU write -> page watch -> DMA -> descriptor bind -> multi-stage shader pass -> readback`, or `exposure -> R9G9B9E5 G-buffer -> tone map`), DO NOT test isolated pieces in isolation or iterate on 4-minute live game runs:
1. **Build a Full-Chain Digital Twin Simulation in `victory-city-bench` (`< 250` lines):**
   - Reproduce the **entire broken pipeline end-to-end** in a deterministic 2-second D3D12 + Win32 simulation using the **exact captured inputs, buffer sizes, resource formats (`R9G9B9E5`, `R16G16B16A16_FLOAT`, `BC7`), descriptor layouts, barrier transitions, and `N = 2..3` frames-in-flight overlap** from `frame-<n>-ops.txt` / telemetry.
2. **Prove Bug/Bottleneck Reproduction First (Red State):**
   - The simulation MUST first reproduce the **exact failure signature** observed in the live translator (e.g. the exact `0.0001` luminance collapse, frame `N` vs `N+1` overwrite race, or `45 ms` PCIe stall) on real RTX 5080 silicon.
3. **Solve & Verify Inside the 2-Second Simulation (Green State):**
   - Redesign the multi-stage pipeline inside the simulation until `missed_writes == 0`, visual/numeric output matches expected physical bounds (`tolerance < 1e-4`), and GPU/CPU frame time hits the hardware lower bound.
4. **Promote Verified Pipeline Only:**
   - Port the proven pipeline into `local-opt-runtime` / `D3D12-host-runtime` only after the full-chain simulation passes with zero errors.

### Priority Rule: High-Fidelity Problem Simulations (1 Problem = 1 Isolated Repro + 1 Doc)

**TOP PRIORITY:** Whenever a real-world bottleneck, synchronization race, or rendering defect is observed in live telemetry, **building a high-fidelity simulation of that exact broken pipeline in `victory-city-bench` takes strict priority over editing the emulator**.

1. **Maximum Fidelity to Real Telemetry (No Toy Benchmarks):**
   - Every simulation MUST mirror the exact measured parameters from live captures (`frame-<n>-ops.txt`, `VICTORY_RESOURCE_AUDIT`, `VICTORY_PIXEL_PROBE`): exact byte sizes, memory flags (`MEM_MAPPED` vs `MEM_PRIVATE | MEM_WRITE_WATCH`), resource formats (`R9G9B9E5`, `R16G16B16A16_FLOAT`, `BC7`), descriptor layouts, barrier sequences, background thread contention (`14–20` threads), and `N = 2..3` overlapping frames-in-flight.
2. **One Problem = One Dedicated Simulation Module (`src/sim_<problem_slug>.rs`):**
   - **NEVER** bury multiple bugs inside one giant monolithic test. Save EVERY distinct problem as its own standalone, CLI-callable simulation (`victory-city-bench.exe --sim <problem_slug>`, e.g., `--sim emissive_r9g9b9e5_collapse`, `--sim loose_window_frame_race`, `--sim heap_prune_virtualquery`).
   - **Strict Anonymization (Clean-Room Emulation Framing):** Every slug, module name, doc title, and description MUST be 100% game-agnostic and describe a universal console-to-PC D3D12/OS emulation problem (only generic graphics/systems terms, buffer sizes, formats, and numeric telemetry — ZERO game/scene/prop/character names or title-specific shader hashes).
   - Each simulation must support two modes: `--broken` (reproduces the exact live failure/stall on RTX 5080) and `--fixed` (proves the silicon-level fix with `missed_writes == 0` and exact numeric/visual parity).
3. **Mandatory Dedicated Documentation per Simulation (`docs/simulations/SIM_<NNN>_<problem_slug>.md`):**
   - Every saved simulation MUST have its own dedicated technical document containing:
     1. **Anonymized Telemetry Origin:** Exact numeric frame metrics, resource formats, buffer sizes, and failure signature from the real translator run (zero game/asset identifiers).
     2. **Physics & Root Cause:** Why the broken pipeline fails on silicon (cache lines, TLB, PCIe bandwidth, WDDM queue overlap, or `R9G9B9E5`/DXIL math).
     3. **Simulation Topology (`--broken` vs `--fixed`):** How the synthetic D3D12 + Win32 pipeline reproduces the bug in `< 2` seconds without proprietary game assets.
     4. **Measured Hardware Proof:** Raw JSON/CSV numbers (`mean`, `p50`, `p90`, GPU timestamps, byte-exact check) and link to the minimal production adapter commit.
   - Register every new simulation in `docs/simulations/README.md` (the master index of reproducible problems) and `LAB_STATE.md`.

### Step 4: Silicon Verdict & Occam Distillation
- Run the experiment on real hardware and compare predicted vs. measured distributions (`mean`, `p50`, `p90`, `missed_writes == 0`).
- **If refuted:** Explicitly declare the hypothesis **DEAD END**, explain the exact silicon/OS law that killed it, register it in `docs/THEOREMS_AND_LAWS.md`, and loop back to Step 2.
- **If proven:** Compress the result into the simplest possible **Silicon Law / Equation** (Occam's razor — fewest moving parts, zero magic flags) and register it in [`docs/THEOREMS_AND_LAWS.md`](./docs/THEOREMS_AND_LAWS.md).

### Step 5: Minimal Adapter Promotion
- Only after a Silicon Law is proven in the lab with `>= 2×` gain (or `>= 5 ms/frame` in its target bottleneck) and `0` errors, write the thinnest possible adapter to bridge the emulator's raw memory/command stream to that native hardware primitive.

### Anti-Shortcut Safeguards (3 Mandatory Mechanisms)
1. **No Code Without `[DISCOVERY TRACE]`:** Every proposed patch or tuning change MUST be preceded by the 5-step `[DISCOVERY TRACE]` above.
2. **Devil's Advocate / Falsifier Dual-Agent Rule:** On complex multi-subsystem anomalies (e.g., 2D-menu vs 3D-scene skew, WDDM queue contention under Frame Generation, 32 GB RAM commit pressure, visual regressions), spawn or run two opposing roles in parallel:
   - **Experimentalist:** Formulates $H_1$ and builds the minimal discriminating repro.
   - **Falsifier (Devil's Advocate):** Actively tries to break $H_1$ using raw log counters, worst-case 3D buckets, memory pressure, WDDM stalls, and TLB/cache traps.
3. **Mandatory Bootstrapping (`docs/THEOREMS_AND_LAWS.md`):** Always read `docs/THEOREMS_AND_LAWS.md` at the start of every new investigation to build cumulatively on proven silicon laws (`T1`..`T14+`).

---

## Bare-Metal First-Principles Thinking Protocol (Mandatory for All Agents)

Think like a 1990s console bare-metal engineer (NES/PS1/PS2/first assemblers/first compilers) writing directly for silicon without middleware. Before proposing any fix, wrapper, or flag, you MUST pass all **9 hardware gates**:

1. **Frame Budget Math First (No Blind Guessing):**
   - Calculate exact numbers before writing code: bytes touched per frame, cache lines (`64 B`), TLB pages (`4 KiB` / `64 KiB`), syscall/driver transitions, and PCIe/DDR4/GDDR7 bandwidth (`GB/s`).
   - Example: `60 FPS = 16.6 ms` total budget; `10,000` API/OS calls at `1.5 µs` = `15 ms` -> the architecture is dead before a single line of code is written.
   - Any design requiring **`> 500` OS/driver calls per frame** (`VirtualProtect`, `GetWriteWatch`, `Create*View`, individual `CopyBufferRegion`) is **rejected on sight**.

2. **Hardware Reality Over API Illusions:**
   - Treat Windows/D3D12 as a thin bootloader over physical silicon (CPU L1/L2/L3 Write-Back cache, 2-channel DDR4, PCIe bus, GPU L2/GDDR7).
   - Never emulate memory coherency via OS page faults (`VirtualProtect` + VEH) or refused `GetWriteWatch` syscalls if physical page sharing (`OpenExistingHeapFromFileMapping` / `OpenExistingHeapFromAddress1` via alias view) or explicit dirty-bitmaps can expose the exact physical bytes directly.

3. **Data Layout & DMA Batching (Zero Per-Item Overhead):**
   - Data is primary, code is secondary (Data-Oriented Design): lay out linear, 64B-cache-line-contiguous arrays so hot loops never thrash L1/dTLB.
   - Batch work like a console Display List / DMA ring (`ExecuteIndirect`, `GpuScatterPatcher`, batched compute dispatches, `CopyDescriptorsSimple`) instead of `for item in 10_000 { os_call(item) }` or per-resource locks.

4. **Measure Silicon on a 100-Line Repro First:**
   - Never debug architectural hypotheses inside a multi-million-line emulator first. Isolate the exact hardware bottleneck in a clean-room micro-benchmark (`victory-city-bench`), prove a `>= 2×–10×` speedup with hardware counters (`D3D12_QUERY_TYPE_TIMESTAMP`, `missed_writes == 0`), and only then port the minimal adapter.

5. **Strict Root-Cause Honesty & Dead-End Dissection:**
   - Always separate 2D menu frames from 3D scene frames.
   - Whenever an optimization hits a wall ("тупик") or causes WDDM/PCIe contention on GPU despite improving a CPU sub-metric, **STOP blind patching**, dissect the exact code/OS return codes/hardware counters, prove the mechanism in an isolated repro, and record it permanently as a Dead End in `docs/FUNDAMENTAL_AUDIT.md` and `experiments/EXP-NNN_*.md`.

6. **Exact Memory-Type Placement Law (WB vs WC vs GDDR7 — Proven in `EXP-004` & `EXP-005`):**
   - **NEVER** place a buffer that the CPU *ever* reads or writes non-sequentially into `WRITE_COMBINE` (`D3D12_HEAP_TYPE_GPU_UPLOAD`): silicon proves `CPU_Rd = 0.01 GB/s` (`2,000×` slower!) and strided writes cap at `7.16–7.62 GB/s`, plus WC stores require `_mm_sfence()` before `ExecuteCommandLists`.
   - Place **bidirectional / random-write CPU+GPU UMA pools** in `L0` Write-Back (`OpenExistingHeapFromFileMapping` / alias `OpenExistingHeapFromAddress1`) **if and only if** the GPU PCIe transfer fits inside GPU idle + CPU sync savings: $V_{\text{gpu}} / B_{\text{PCIe}} < T_{\text{gpu-idle}} + T_{\text{cpu-sync}}$ (on this host $B_{\text{PCIe}} = 12.8\text{ GB/s}$).
   - Place **GPU-hot read-heavy buffers (`> 100–200 MB/f` GPU reads)** in `L1` GDDR7 (`DEFAULT`, `924–4,678 GB/s`, or sequential-only `GPU_UPLOAD` with `_mm_sfence()`).

7. **OS Kernel Serialization & Microarchitecture Laws (Proven in `EXP-001`..`EXP-003`):**
   - **NEVER** parallelize `VirtualProtect` across threads (Windows `MmAddressCreationLock`/VAD lock causes `2.8×–4.4×` slowdown).
   - **NEVER** call `VirtualProtect(PAGE_READONLY)` *before* `memcpy` (triggers cross-core x86 IPI dTLB shootdowns -> `+42%` `memcpy` slowdown).
   - **NEVER** oversubscribe worker threads past DRAM channel saturation (`6` physical cores already saturate 2-channel DDR4 on Ryzen 7 5700X; `10` SMT threads regress).

8. **Zero-Copy Descriptor & Command-Stream Discipline:**
   - Never scan `290k` descriptor slots or call `Create*View` thousands of times per frame when persistent bindless slots (`1M` Tier-2 heap) or `CopyDescriptorsSimple` from a prebuilt non-shader-visible heap exist.
   - Never emit `200+` serial command lists / `16` queue submissions when `1–8` worker lists + `ExecuteIndirect` cut recording/submit overhead by `35×` (`2.82 -> 0.08 ms`).

9. **Asynchronous Pipelining (Zero Mid-Frame Sync Stalls — PS1/PS2 Double/Triple Ring Idiom):**
   - Never block the CPU on a mid-frame GPU fence (`WaitForSingleObject`) for readbacks (`0.5 MB` taking `9.7 ms` vs `0.02 ms` PCIe minimum = `485×` inefficiency). Use N-frame Frame-Linear Ring Allocators reclaimed monotonically via `ID3D12Fence::GetCompletedValue()`, `RangeSet` demand tracking (`shadPS4`), or coherent `L0` `OpenExistingHeap` UAV writeback (`EXP-005`: `G->C = OK`, `0 ms` copy-back!).

10. **Abrash's Law (Dead-Store & Redundant-State Elimination Before Execution):**
    - *"There is nothing faster than code that doesn't execute at all"* (Michael Abrash, *Graphics Programming Black Book*). Before optimizing a 58 MB/f copy loop or 8,150 buffer refreshes, eliminate dead stores (range-level overwrites) and redundant state/descriptor bindings at recording time.

11. **Carmack's Bandwidth Wall, Zen 3 64B Cache-Line & Share-Nothing SPSC Law:**
    - Always classify every bottleneck as **Compute-bound (ALU)** vs **Memory-bound (Bandwidth/Latency)**. One L3 cache miss to DRAM (`~70–100 ns` on Ryzen 7 5700X) costs `~350–450` CPU cycles.
    - Pack hot metadata (flags, sizes, pointers) into dense **64-byte cache-line structures** instead of sparse pointer-chasing tables.
    - On AMD Zen 3 (single 8C/32 MB L3 CCD), cross-core atomics (`LOCK CMPXCHG` / `Mutex` / `RwLock`) bounce cache lines across L1/L2 via MOESI coherence. Worker threads MUST use **Share-Nothing SPSC (Single-Producer, Single-Consumer)** per-thread arenas merged once at frame submit.

12. **2 MiB Large Pages (`MEM_LARGE_PAGES`) & dTLB Coverage Law:**
    - Standard x86-64 L1 dTLB holds ~64 entries × 4 KiB = only `256 KiB` covered without a 4-level Page Table Walk. On `64–256 MiB` pools, test `MEM_LARGE_PAGES` (`2 MiB` pages -> `512×` wider dTLB coverage) and measure actual dTLB/throughput delta on silicon.

13. **Blackwell / WDDM 3.x Minimal `ExecuteCommandLists` & Optical Flow Coexistence Law:**
    - Every `ExecuteCommandLists` crosses UMD → `dxgkrnl.sys` (`~15–40 µs` WDDM/HAGS scheduling overhead). Submitting `16–20` tiny batches/frame wastes milliseconds and serializes against RTX 5080 Optical Flow / Tensor engines under DLSS Frame Generation.
    - Batch command lists into **`1–2` `ExecuteCommandLists` calls per frame** (passing an array of lists in one driver call) and prefer `SetGraphicsRoot32BitConstants` (inline 16–32 DWORDs in command stream) over per-draw tiny CBV descriptor churn.

14. **Dedicated Unidirectional `COPY` Queue & L2 Tiled Locality Law:**
    - Use `D3D12_COMMAND_LIST_TYPE_COPY` strictly for **unidirectional CPU → GPU uploads** via the independent hardware PCIe DMA engine with monotonic fences (never mid-frame sync readbacks). Respect RTX 5080's `64 MB` L2 cache and `4×4`/`8×8` tiled texture locality (unswizzled random reads drop GPU bandwidth `4×–8×`).

15. **False-Sharing Elimination Law (`#[repr(align(64))]` / 128B Zen 3 Stride):**
    - Minimum x86-64 coherence unit is a `64 B` cache line (and `128 B` paired prefetcher line on Zen 3). Two workers writing adjacent fields in the same cache line trigger MOESI Cache-Line Ping-Pong (`10×–50×` slowdown with zero mutexes!).
    - ALL per-thread counters, ring-buffer `head`/`tail` indices, and worker states MUST be padded/aligned to `64` or `128` bytes (`#[repr(align(64))]` / `#[repr(align(128))]`).

16. **Hardware Prefetcher & Zero Pointer-Chasing Law (Flat SoA Only in Hot Loops):**
    - Zen 3's L1/L2 Streamer prefetcher only prefetches linear constant-stride reads within a 4 KiB page. Following pointer chains (`Box`, `Arc`, `HashMap`, `BTreeMap`, linked lists) blinds the prefetcher (`~75–90 ns` stall per hop).
    - Hot per-frame loops (`Prep`, `HeapRanges`, command recording) MUST avoid `HashMap`/`BTreeMap`/`Arc<Mutex<T>>` chains — use flat contiguous index arrays (Structure of Arrays, cold fields separated).

17. **Write-Combining 64-Byte Burst & WCB Slot Law (`<= 4` WC Streams/Core):**
    - Zen 3 has only `~8–10` hardware 64-byte Write-Combining Buffers (WCBs) per core. Writing scattered 4–16 B chunks or interleaving `> 4` WC targets simultaneously evicts partial PCIe TLP micro-packets (proven in `EXP-004`/`EXP-005`: strided WC drops to `7.16 GB/s`!).
    - Writes to any `UPLOAD` / `GPU_UPLOAD` (`WC`) mapping MUST be sequential 64-byte bursts (staged via L1 stack buffer when building records), to at most `<= 4` concurrent WC streams per core, followed by `_mm_sfence()` before `ExecuteCommandLists`.

18. **Zen 3 19-Stage Branch Misprediction Law (Branchless SWAR / SIMD / CMOV):**
    - A random 50/50 branch on Zen 3's ~19-stage pipeline flushes the front-end (`~15–20` wasted cycles per mispredict).
    - Replace unpredictable branches in hot scan/filter/pack loops with branchless bit-twiddling (SWAR / SIMD / `CMOV`) or pre-sort/group items by pipeline/state family before looping.

19. **Blackwell 32-Lane Warp Memory Coalescing & SM Occupancy Law:**
    - RTX 5080 executes 32-thread warps reading 32B/128B GDDR7 sectors. Adjacent lanes (`lane 0..31`) MUST access adjacent 4-byte words (`base + lane`) so 32 reads coalesce into 1 sector transaction instead of 32.
    - Keep compute shader register pressure & `groupshared` memory small enough to sustain `>= 2–4` resident threadgroups per SM to hide GDDR7 latency.

20. **PCIe Full-Duplex & WDDM Multi-Queue Contention Law:**
    - PCIe x16 is physically full-duplex (simultaneous H2D + D2H), **only** if streams do not serialize on the same GPU command processor or WDDM lock.
    - Never mix heavy Async Compute streaming + synchronous CPU readbacks with active Optical Flow / DLSS Frame Generation on the same device; separate by frame phase or keep data strictly inside `DEFAULT` GDDR7 with zero CPU readback.

---

## Principle II: Forensic Reverse-Engineering Protocol (From Finished Systems to Silicon Laws)

When analyzing any existing emulator, driver, game binary, or open-source project (`vkd3d-proton`, `shadPS4`, `RPCS3`, `Xenia`, `DXVK`, `D3D12-host-runtime`), work backwards from observed behavior to fundamental hardware laws using the **Three-Question X-Ray**: *(1) Where do the bytes physically live? (2) Who moves them? (3) Who is waiting on whom?*

1. **Strip All Abstractions to Leaf Hardware Calls:**
   - Ignore wrapper names, config flags, and OOP hierarchies. Trace every path down to its leaf OS/GPU primitives (`VirtualAlloc`, `MapViewOfFile`, `OpenExistingHeapFromFileMapping`, `OpenExistingHeapFromAddress1`, `ExecuteCommandLists`, `CopyBufferRegion`, `Dispatch`, `Fence::Signal/Wait`).
   - Ask: *"Out of 10,000 lines of code, which 3 hardware instructions actually move the bytes?"*

2. **Contrast Working vs. Stalling Slices (Differential Forensics):**
   - Never guess why a finished build is fast or slow. Diff the exact hardware counters (`GPU queue %`, `PCIe throughput`, `syscall count`, `barrier count`, `L0 vs L1 residency`, `lock wait ms`) between a fast slice and a stalling slice.

3. **Distill a Universal Hardware-Level Invariant (Not a Title-Specific Hack):**
   - Convert every finding into a universal systems law independent of any specific game:
     - *Memory Law:* Write-Combined `L1` PCIe BAR1 caps strided CPU writes at `~7.2–7.6 GB/s` and collapses CPU reads to `0.01 GB/s` (`10 MB/s`); Write-Back `L0` (`OpenExistingHeapFromFileMapping` / alias `OpenExistingHeapFromAddress1`) preserves full CPU L1/L2/L3 bandwidth (`15–22 GB/s`) with direct PCIe GPU access (`12.8 GB/s`) and zero-copy GPU UAV->CPU coherency.
     - *WDDM Scheduler Law:* When GPU/Tensor/Optical-Flow units are >90% utilized (e.g., Frame Generation), any extra compute queue performing synchronous PCIe readbacks on the same device induces command-processor serialization stalls (`wait_card`).

4. **Verify Against Official Specs & Battle-Tested Runtimes:**
   - Validate every extracted invariant against official WDDM, D3D12 (`DirectX-Specs`), Vulkan, x86-64/PCIe/GDDR7 specifications and proven production runtimes (`vkd3d-proton`, `shadPS4`, `Xenia`, `AMD D3D12MA`).

5. **Isolate & Prove in the Clean-Room Lab (`< 150`-Line Repro):**
   - Port the extracted mechanism into `victory-city-bench` as a standalone experiment to verify its exact mathematical speedup and hardware invariants before integrating it into production.

---

## Principle III: Closed-Loop Iteration & Verification Discipline

1. **Fast 3.5-Minute Live Verification Cap:** Keep live emulator A/B runs capped at **~3.5–4 minutes** (`0–66s` 2D boot, `66–142s` 3D warmup, `186–240s` steady `5.1k`-draw 3D plateau with `VICTORY_AB=10,FLAG` giving 6–8 clean alternating phases with zero user clicks required!) unless a heavy-city or long soak run is explicitly requested.
2. **Paired Forward + Reverse Workflow:** Always combine **Principle II** (dissect existing code/emulators to find the exact physical friction wall) with **Principle I** (prove the native bare-metal replacement in `victory-city-bench` first) before porting the minimal patch back.
3. **Zero-Regression Invariants:** Every accepted change must pass **both** mathematical correctness (`missed_writes == 0`, `0` errors, `0` `DEVICE_REMOVED`) **and** visual correctness (no missing geometry, mosaic, or stale textures).

---

## Core Scientific, Pioneer-Systems & Mathematical Method (NO EXCEPTIONS)

0A. **Think Like the Founding Pioneers of Computing (First Assemblers, First Compilers, Bare-Metal Systems Research):**
   - Approach every problem at the **fundamental hardware, OS kernel, ISA, and compiler level** — exactly as the first systems programmers who designed the earliest assemblers, compilers, and operating systems from bare metal without cargo-culting abstractions.
   - **Never accept black boxes.** Trace behavior all the way down to CPU cache lines, Write-Combining buffers, x86-64 PTE/TLB/IPI mechanics, PCIe BAR transactions, Windows kernel VAD locks, WDDM memory residency, GPU command processors, and ISA instructions.
   - **Research deeply before inventing:** Actively read primary internet articles, peer-reviewed papers, hardware architecture manuals, compiler/OS design notes, and battle-tested open-source emulator/driver codebases (`docs/references/emulators/`).
   - **Dead-End & Unknown-Mechanism Protocol (MANDATORY):** Whenever you do NOT understand *why* a metric behaves unexpectedly, why an API refuses a call, or why an optimization hits a wall ("тупик"):
     1. **STOP guessing and STOP applying blind patches.**
     2. **Dissect the dead-end code directly** (read the exact implementation, callers, OS/driver return codes, disassembly/decompilation, or hardware counters) AND search primary documentation/research papers until the exact causal mechanism is proven.
     3. **Build a minimal isolated micro-repro** in `victory-city-bench` that isolates ONLY that unknown phenomenon and proves the exact hardware/OS law governing it.
     4. **Document the dead end explicitly** (what failed, the exact code/API/hardware reason why it is a dead end, and what alternative path it opens) in `docs/FUNDAMENTAL_AUDIT.md` and `experiments/EXP-NNN_*.md`.

0B. **Act as a Research Mathematician & Systems Scientist — Follow the Formal Proof Algorithm:**
   Every investigation, optimization, or architectural design MUST execute this exact 6-step formal algorithm:
   - **Step 1 — Formal Cost Model:** Write the explicit frame-time equation before touching code:
     $$T_{\text{frame}} = \max\Big(T_{\text{GPU}},\; \sum_{i} T_{\text{serial}, i} + \max_{k \in [1..W]} T_{\text{worker}, k} + T_{\text{sync}}\Big)$$
   - **Step 2 — Hardware Lower Bound (First Principles):** Compute the physical minimum time from hardware axioms (RTX 5080 PCIe 4.0 x16 $\approx 24\text{ GB/s}$, DDR4 dual-channel $\approx 35\text{–}40\text{ GB/s}$, GDDR7 $\approx 960\text{ GB/s}$, x86-64 IPI TLB shootdown $\approx 3\text{–}10\,\mu\text{s}$ per `VirtualProtect`, Windows VAD lock serialization). Measure the **inefficiency ratio** $\rho = T_{\text{measured}} / T_{\text{hw-min}}$ (e.g., `0.5 MB` readback taking `9.7 ms` vs `0.02 ms` PCIe minimum $\Rightarrow \rho \approx 485\times$!).
   - **Step 3 — Amdahl's Law Gate:** Compute the theoretical maximum speedup of eliminating term $T_j$ BEFORE implementing it. Never spend time on a term whose theoretical gain is $< 5\%$ when a $30\text{–}80\%$ serial term remains unaddressed.
   - **Step 4 — Falsifiable Hypothesis ($H_0$ vs $H_1$):** State exact predicted deltas ($\Delta T$, $\Delta\text{p50}$, $\Delta\text{p90}$) and failure criteria before running the experiment.
   - **Step 5 — Controlled Single-Variable Experiment + Invariant Proof:** Hold workload deterministic (`frames`, `draws`, `dirty_MB`, `buffers` identical), assert mathematical correctness invariant (`missed_writes == 0`, `verify_ok == true`), and measure full distributions (`mean`, `p50`, `p90`) — never single noisy samples.
   - **Step 6 — Formal Recording (Theorem / Refutation):** Record every proven result AND every refutation in `docs/FUNDAMENTAL_AUDIT.md`, `experiments/EXP-NNN_*.md`, `EXPERIMENTS.md`, `experiments_ledger.csv`, and `victory_params.csv`. A falsified hypothesis is equally valuable because it prunes the search space permanently.

1. **Treat `VIctory` as an Untrusted LLM-Written Baseline:**
   - `VIctory` was heavily authored with LLMs and may contain **fundamental architectural errors, OS/D3D12 API misuses, and hardware misconceptions**.
   - NEVER assume a `VIctory` mechanism (e.g. `VirtualProtect` page guards on `MEM_MAPPED`, `GetWriteWatch` on `MEM_MAPPED`, `SEC_RESERVE` page pools, `4 MiB` loose shadow windows, `200`-list serial submit, `290k`-slot CPU descriptor mirroring) is optimal or even correct.
   - Always question the architecture from first principles and compare against **native PC hardware & API capabilities**.

2. **Ground Every Analysis in Official Documentation, Hardware Specs, and Research:**
   - Every architectural hypothesis, optimization, and parameter explanation MUST cite official specifications and engineering research:
     - Local downloaded specs in `docs/references/`:
       - `docs/references/directx-specs/` (Microsoft DirectX-Specs: `D3D12GPUUploadHeaps.md`, `ResourceBinding.md`, `D3D12EnhancedBarriers.md`, `MeshShader.md`, `IndirectDrawing.md`, `Raytracing.md`, `HLSL_ShaderModel6_6.md`, `DXIL.rst`, `d3d12_agility.h`)
       - `docs/references/directstorage/` (Microsoft DirectStorage `DeveloperGuidance.md`)
       - `docs/references/win32-vm/` (Win32 Virtual Memory, `VirtualProtect`, `GetWriteWatch`, `MapViewOfFile`, VEH)
       - `docs/references/detours/` (Microsoft Detours x64 hooking/trampoline API)
     - Official MSDN / NVIDIA / AMD / Windows Internals articles and peer-reviewed systems research (WDDM, PCIe ReBAR / BAR1, x86-64 TLB shootdown IPIs, Windows VAD `MmAddressCreationLock`, `OpenExistingHeapFromFileMapping` vs `D3D12_HEAP_TYPE_GPU_UPLOAD`).
   - **Write EVERY architectural conclusion, root-cause proof, and API contradiction to a file** (`docs/FUNDAMENTAL_AUDIT.md`, `experiments/EXP-NNN_*.md`, `VICTORY_PARAMS.md`, and the CSV ledgers). Nothing stays only in chat!

3. **Build & Evolve the Techno-Demo Directly from Real Measured Engine Buffers:**
   - The techno-demo (`victory-city-bench --demo` / `--demo-bench`) MUST faithfully model the **real measured buffers, sizes, memory types (`MEM_MAPPED` `0x40000` vs `MEM_PRIVATE` `0x20000`), copy frequencies, dirty ratios, draw counts, command-list counts (`~200`), descriptor-heap churn (`~290k` slots), and GPU->CPU readback cadence** captured from real Indoor (`15–21 FPS`, `2,502` draws) and Heavy City (`9–11 FPS`, `10,200` draws) diagnostics logs.
   - Use the techno-demo to **visually and quantitatively compare**:
     - Current `VIctory` emulation bottlenecks (`VirtualProtect` + VEH + refused `GetWriteWatch` + staging `UPLOAD->DEFAULT` copies + serial 200-list resets + CPU descriptor mirroring + readback stalls)
     - Incremental `VIctory` fixes (serialized guards, zero refused `GetWriteWatch`, copy-before-protect)
     - **True Native PC Architectures:** `OpenExistingHeapFromFileMapping` (zero-copy `L0` write-back UMA), Agility SDK `D3D12_HEAP_TYPE_GPU_UPLOAD` (ReBAR direct `L1` GDDR7 VRAM writes), and Native PC `ExecuteIndirect` + SM 6.6 Bindless (`4–8` lists, zero CPU descriptor scan).

---

## Mandatory Experiment & Parameter Logging Rules

4. **Scientific Laboratory Notebook & Systematic Experimentalist Standard (NO EXCEPTIONS):**
   Document EVERY discovery, hardware measurement, formula, and dead-end refutation with the systematic rigor of a peer-reviewed physics/systems research laboratory:
   - **Lab Notebook Entry per Experiment (`experiments/EXP-NNN_<short_slug>.md`):** Every single experiment MUST have its own numbered report containing:
     1. **Metadata & Apparatus:** `EXP-NNN`, UTC timestamp, exact hardware/OS/driver/SDK versions, exact git commit/command to reproduce 1-to-1.
     2. **Formal Mathematical Model & Hypotheses:** Explicit equations (LaTeX), physical hardware constants/lower bounds, inefficiency ratio $\rho$, and falsifiable $H_0$ vs $H_1$ predictions stated *before* measurement.
     3. **Controlled Variables:** Exact workload topology (scene, buffer sizes, memory types, threads, draws/f, lists/f, dirty MB/f, single changed independent variable).
     4. **Raw Data & Distribution Statistics:** Persist raw machine-readable measurements (`experiments/expNNN_*.json` / CSV), report full distributions (`mean`, `p50`, `p90`, per-stage `ms`, `GB/s`, `Faults/f`, `Errors`), and assert invariants (`verify_ok = true`, `missed_writes = 0`).
     5. **Formal Proof / Refutation & Next Deduction:** State plainly whether $H_0$ was proven or refuted, derive the universal silicon law or dead-end cause, and state the next experiment dictated by the result.
   - **Mandatory Five-File Synchronization After EVERY Experiment:**
     1. `experiments/EXP-NNN_*.md` (+ raw JSON/CSV artifact when generated)
     2. `docs/THEOREMS_AND_LAWS.md` — register every newly measured silicon constant, equation, proven theorem (`T#`), or refuted dead end in the master mathematical reference sheet!
     3. `EXPERIMENTS.md` + `experiments_ledger.csv` — append the chronological summary row with the hardware/architectural explanation (`arch_reason_ru`).
     4. `VICTORY_PARAMS.md` + `victory_params.csv` — whenever any `VICTORY_*` parameter is tested, discovered, or refuted, record its hardware layer, architectural mechanism, visual risk, and verdict.
     5. **`PROGRESS_<GPU>_<CPU>_<RAM>.md`** (for this host: [`PROGRESS_RTX5080_R7-5700X_32GB.md`](./PROGRESS_RTX5080_R7-5700X_32GB.md)) — **Plain-Russian Stage Summary Named After the PC Configuration:** after EVERY completed stage/experiment, **append** (never overwrite!) a concise, human-friendly Russian summary explaining in plain words: (a) what we tested, (b) the exact result in simple numbers (FPS, ms, freezes, errors), (c) whether we keep or discard it, and (d) what we test next. If running on a different PC, create/append to the file named after that PC's exact `GPU + CPU + RAM` configuration.
   - **Nothing Exists Unless It Is Written to Disk & Committed:** Insights kept only in chat are treated as lost. Every theorem, dead end, parameter discovery, and plain-Russian stage summary must be committed cleanly to git.

5. **Never guess — calibrate first, verify byte-exact correctness, test one variable at a time:**
   - Always verify correctness checksums (`verify_ok = true`, `missed_writes = 0`) on every run — an optimization that misses even 1 dirty byte is `INVALID / REVERT`.
   - Do not promote an optimization to `D3D12-host-runtime` until it proves a clean, repeatable win in `victory-city-bench` first.
6. **Digital-Twin Bench Fidelity Rules (Calibrated from `EXP-009`, `EXP-012`, `EXP-015`, `EXP-016`):**
   - **Always use persistent thread pools** (never `std::thread::scope` per frame) when modeling `wide_each_scoped` / `land::each_under`, so baseline times match real persistent-pool costs (`EXP-016`: `0.841 ms` vs fake `5.374 ms`).
   - **Always test synchronization/spin/threading under realistic 14–20-thread background CPU contention** (`game + THIN + descriptor + relay`) on 8C/16T — never trust idle-CPU spin-wait benchmarks (`EXP-016`: `spin=500 µs` flipped from `0.073 ms` idle to `3.064 ms` collapse under load!).
   - **Always stress guard/`VirtualProtect` prototypes with concurrent lock-free write faults** before promotion (`T15`).
9. **Clean-Room & Privacy Hygiene:**
   - Zero game titles, character/location names, proprietary SDK excerpts, local IPs, usernames, or private paths in committed files.
   - All workloads use synthetic deterministic geometry/data with buffer topologies and call frequencies calibrated from anonymized runtime diagnostics.

---

## Build & Run Workflow (Windows Host)

- Repository root: `victory-city-bench/`
- Windows build/run dir: `C:\temp\victory-city-bench` (place Microsoft DirectX 12 Agility SDK `D3D12\D3D12Core.dll` version `1.614.1` beside the exe to unlock `D3D12_HEAP_TYPE_GPU_UPLOAD` / ReBAR)
- Build (fast, ~4–15 s): `cargo build --release`
- Run headless memory/guard sweep: `target\release\victory-city-bench.exe --mode all --frames 80`
- Run automated 3D D3D12 engine-analog benchmark (Indoor + Heavy City, all 5 architectures):
  `target\release\victory-city-bench.exe --demo-bench --scene both --frames 120`
- Launch live interactive 3D Win32 + D3D12 Techno-Demo window (hotkeys `1`–`5` switch architecture live, `S` toggles Indoor / Heavy City, `ESC` exits):
  `target\release\victory-city-bench.exe --demo --scene indoor`

---

## Principle IV: Anti-Drift Anchor & Community Outreach Protocol

To prevent context drift across long sessions and ensure every proven discovery benefits the wider ecosystem (`D3D12-host-runtime`, `reference-fork`, `community-repo`, `xcl`, `Openuma-target`):

1. **Single-File North Star (`LAB_STATE.md`), Structural Code Anchors & Local API Spec Search:**
   - At the **start** of every session/task, read `LAB_STATE.md` + `docs/THEOREMS_AND_LAWS.md` before taking any action.
   - Before searching `D3D12-host-runtime` or starting any `[DISCOVERY TRACE]`, consult `docs/CODEBASE_MAP.md`, `docs/VICTORY_FLAGS.md`, `docs/LOCK_ORDER.md`, `docs/METHODS_GRAPH.md`, `docs/PIPELINE_MAP.md`, and `docs/ARCH_CONTRACTS.md` (auto-refreshed via git hooks or `python3 tools/build_code_index.py <victory-repo> --out docs`).
   - Prefer fast structured CLI search tools over raw `grep`/`find` or web queries:
     - Code text search: `rg -n "<pattern>" <repo>/crates/` (and `fd <name> <repo>`)
     - Rust AST structural search: `ast-grep --pattern 'struct Flight { $$$ }' <repo>/crates/` *(note: use `ast-grep`, not `sg`, since `/usr/bin/sg` is Linux `newgrp`)*
     - Local D3D12 / Win32 Memory / Streamline specs: `rg -n "<symbol>" "$W/ref/api-docs/"` (`DirectX-Specs/d3d`, `win32-docs/desktop-src/{direct3d12,Memory}`, `Streamline/{docs,include}`)
   - At the **end** of every cycle, update `LAB_STATE.md` (< 60 lines) with:
     - Active production baseline commit (`local-opt-runtime` / `D3D12-host-runtime`) and verified 3D-plateau metrics (`186–240s`).
     - Top 3 proven laws & top 3 closed dead ends (so no agent ever repeats them).
     - Exact status of all upstream PRs (`POMXARK` across `xcl`, `reference-fork`, `HUMAN`, `community-repo`) and public SDK releases.
     - The single next queued experiment (`EXP-NNN`).

2. **Step 6 of Discovery Loop — Mandatory Repo & Community Sync:**
   - Whenever an adapter promotion (`Step 5`) proves a clean win on 3D-plateau frames (`verified_ok = true`, `0` visual/WDDM regressions):
     1. **Sync Public Docs:** Update `README.md` and `PROGRESS_RTX5080_R7-5700X_32GB.md` in `victory-city-bench` and `local-opt-runtime` with the exact A/B numbers and theorem ID (`T#`).
     2. **Prepare Clean Upstream PR / Patch:** Isolate the minimal, clean-room or GPL-compliant diff on a dedicated branch (`feat/tNN-<slug>`) ready for upstream submission, with reproduction steps and raw telemetry attached.
     3. **Draft Community Digest (`docs/COMMUNITY_UPDATES.md`):** Append a concise, ready-to-post technical summary (Problem -> Silicon Law -> Measured Delta -> Repro Command) for GitHub Discussions / Issues so other fork maintainers can adopt the fix immediately.

3. **Weekly Upstream & PR Radar Check:**
   - Before starting a new architectural wave, check upstream HEAD commits and open `POMXARK` PR review threads (`xcl`, `reference-fork`, `D3D12-host-runtime`, `community-repo`) so local branches stay rebased and reviewer feedback is answered promptly.

4. **Mandatory Upstream PR Test Reports:**
   - Whenever any upstream PR on `upstream-runtime` is applied and tested (unit tests and/or live paired A/B), ALWAYS post a concise comment directly on that PR containing:
     1. Explicit first-line verdict (`VERDICT: KEPT`, `VERDICT: KEPT (opt-in =0)`, or `VERDICT: REVERTED`) so the author immediately knows whether it succeeded or was rolled back;
     2. Hardware/profile summary, unit test pass/fail note, paired A/B numbers (med/p75 + RAM/VRAM if relevant), and visual verification outcome;
     3. A `<details>` block listing the full chain of applied upstream PRs, custom patches, and active runtime flags on top of the base release.
