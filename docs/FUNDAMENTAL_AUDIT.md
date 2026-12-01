# Fundamental Architecture Audit: LLM-Authored UMA Emulator vs Official PC Hardware & D3D12 Specs

> **Purpose:** Audit the current Gen9 console-to-PC translator (`VIctory`) from first principles against official Microsoft DirectX 12 specs (`docs/references/directx-specs/`), NVIDIA developer documentation, Win32 Virtual Memory / Windows Internals / x86-64 TLB research, and real measured diagnostics from both **Indoor (`15–21 FPS`, `2,502` draws/frame)** and **Heavy City (`9–11 FPS`, `10,200` draws/frame)** on RTX 5080 16 GB (ReBAR ON, `BAR1 = 16 GiB`) + Ryzen 7 5700X (8C/16T) + 32 GB DDR4.

---

## 1. Exact Measured Real Buffer Profile (Indoor 15–21 FPS vs Heavy City 9–11 FPS)

From live `copystat` diagnostics captures, the engine's GPU-facing memory traffic is **not** random — it concentrates into **10 dominant working pools** plus 3 architectural subsystems:

| Real Working Pool | Size | Win32 Allocation Type | Copy Freq / Frame | Logical Volume / Frame (Indoor / City) | Architectural Role |
|---|---:|---|---:|---:|---|
| `pool_world_174m` | `174 MiB` (`0xae00000`) | `MEM_MAPPED` (`0x40000`) | **`8.9x` (Indoor) / `6.2x` (City)** | **`1,618 MB/f`** / `1,122 MB/f` | Main dynamic world/per-frame ring & uniform/instance heap |
| `pool_scene_50m` | `50 MiB` (`0x3200000`) | `MEM_MAPPED` (`0x40000`) | `1.0x/f` | `52.4 MB/f` | Secondary dynamic scene/lighting/shadow pool |
| `pool_geom_36m` | `36 MiB` (`0x2400000`) | `MEM_MAPPED` (`0x40000`) | `1.0x/f` | `37.8 MB/f` | Dynamic geometry / vertex stream pool |
| `pool_inst_25m` | `25 MiB` (`0x1900000`) | `MEM_MAPPED` (`0x40000`) | `1.0x/f` | `26.2 MB/f` | Instance transform / cull pool |
| `pool_stream_a..e` (5×) | `5 × 11.3–11.9 MiB` | `MEM_MAPPED` (`0x40000`) | `0.9–1.0x/f` each | `57.9 MB/f` total | Streaming meshlet / fragment / skinning buffers |
| `pool_priv_6m` | `6 MiB` (`0x600000`) | `MEM_PRIVATE` (`0x20000`) | `1.8–2.0x/f` | `11.1–12.4 MB/f` | Private write-watched buffer (`GetWriteWatch` supported) |
| **Shadow Windows Overhead** | **`4,032 MB` alive** (`967–990` windows) | Duplicate host buffers | Per-submit (`16–17x/f`) | `31.2 MB/f` (Indoor) / `86–127 MB/f` (City) actual dirty copies | Overlapping `4 MiB` loose windows over `3,744 MB` title RAM (`288 MB` double-copied!) |
| **Descriptor Heap Mirroring** | `1,000,000`-slot Tier-2 cap | Guarded pages (`129–262` pages/f) | `16x/f` at submit | **`290,767` slots scanned/f**, `9,914` mirrored/f (`15.28 ms`) | Console UMA raw descriptor table mirrored on CPU into D3D12 views |
| **Command Lists (`THIN`)** | **`1,532` host lists alive** | **`204` lists / `28,303` calls/f** | `16.0–16.5` submits/f | **`216.3 ms`** total worker CPU (`~27 ms`/thread × 8) | Per-call software recording & translation of console command buffers |
| **GPU -> CPU Copy-Back** | `0.5 MB/f` (Indoor) | Staging readback + relay | `16.0` flights -> `8.4` landings | **`9.7–13.3 ms/f`** (`21.6 ms` wait) for **`0.5 MB`**! | Coherent UMA GPU-to-CPU writeback emulation |

### Exact Indoor Room Frame Time Breakdown (`21.3 FPS`, `47.0 ms/frame`, `2,502 draws/frame`, `GPU Wait = 0.0 ms`!)

| Stage | Measured Cost (Indoor `2,502` draws) | Measured Cost (Heavy City `10,200` draws) | Hardware Reality (RTX 5080 + Ryzen 7 5700X) |
|---|---:|---:|---|
| **GPU Rendering Wait** | **`0.0 ms`** (GPU 62–68% idle behind CPU!) | **`0.0 ms`** (GPU starved!) | RTX 5080 draws 2,500–10,000 meshes in `< 2–4 ms` |
| **Submitting Thread (`preparing`)** | **`38.8–40.1 ms`** (serial!) | **`72–91 ms`** (serial!) | Single-threaded bottleneck capping frame rate to 10–21 FPS |
| ├─ `lists' steps` (6,115 spans, **5,291 copy nothing!**) | **`15.3 ms`** (`8.6 ms` refreshes) | **`26–38 ms`** | 86.5% wasted per-span CPU checks |
| ├─ `card copies` + `planning` | **`11.3 ms`** (`7.2 + 4.1 ms`) | **`14–20 ms`** | Staging `UPLOAD -> DEFAULT` indirection |
| ├─ `asking write watch` (**193–235 REFUSED!**) | **`5.6 ms`** (`326` syscalls) | **`8–12 ms`** | Doomed syscalls on `MEM_MAPPED` pages |
| └─ `putting title bytes under flights` | **`5.0 ms`** | **`10–15 ms`** | Per-flight hazard tracking |
| **Page Protection (`VirtualProtect`)** | **`21–30 ms`** (`256–289` blocks) | **`51–149 ms`** (`450–917` blocks) | Kernel VAD lock + 16-core x86 IPI TLB shootdowns |
| **Guards Mutex Contention** | **`5.5–17 ms`** (R47) | **`89–343 ms`** (R44) | Global lock around `VirtualProtect` + VEH fault handlers |
| **Descriptor Heap CPU Scan/Mirror** | **`15.28 ms`** (`290,767` slots) | **`18–25 ms`** + `table_no_room` | CPU diffing raw bytes + NVIDIA Tier-2 1M heap cap |
| **Worker Recording (`VICTORY_THIN`)** | **`216.3 ms`** across 8 threads (`27 ms`/t) | **`190–240 ms`** across 8 threads | Software re-encoding of 204 command lists / 28,303 calls |
| **Relay Readback (`copying back`)** | **`9.7–13.3 ms`** for **`0.5 MB`**! | **`10–18 ms`** | `0.5 MB` over PCIe 4.0 x16 takes `0.02 ms` (`500×` overhead!) |

---

## 2. Seven Fundamental Flaws Proven Against Official Documentation

### Flaw #1 — `VirtualProtect(PAGE_READONLY)` + VEH Page-Fault Write Tracking on `MEM_MAPPED` Pools
- **What `VIctory` does:** Marks `64 KiB` blocks of `MEM_MAPPED` (`0x40000`) pools as `PAGE_READONLY` via `VirtualProtect` (`256–917` calls/frame), catches guest CPU writes in an `AddVectoredExceptionHandler` (`430–1,189` hardware exceptions/frame), switches the page back to `PAGE_READWRITE`, copies dirty bytes to a shadow buffer, and re-arms `PAGE_READONLY`.
- **What Official Docs & Hardware Architecture Say:**
  - **Windows NT VMM / VAD Lock (`NtProtectVirtualMemory`):** Every `VirtualProtect` acquires the process-wide Virtual Address Descriptor (VAD) synchronization lock, walks the process VAD tree, modifies PTEs, and broadcasts **x86-64 Inter-Processor Interrupts (IPIs) to all 16 logical cores** to execute `INVLPG` (TLB shootdown).
  - **Empirical Proof (`EXP-001` & `EXP-003` in this lab):**
    - Parallelizing `VirtualProtect` across 6 threads causes **`2.8×–4.4×` slowdown** (`2.37 -> 10.53 ms`) on the Windows kernel VAD lock.
    - Calling `VirtualProtect(PAGE_READONLY)` *before* `memcpy` flushes the dTLB right before copying, slowing `Move` by **`+42%`** (`23.69 -> 33.62 ms`).
    - In the live Indoor room, just `256` `VirtualProtect` calls consume **`30.0 ms`** of CPU (`~117 µs` per call!).
- **Native PC Solution (Proven by Official Docs):**
  1. **`D3D12_HEAP_TYPE_GPU_UPLOAD` (Microsoft DirectX-Specs `D3D12GPUUploadHeaps.md` + NVIDIA ReBAR Guide):** With Resizable BAR enabled (`D3D12_FEATURE_DATA_D3D12_OPTIONS16::GPUUploadHeapSupported == TRUE`, `BAR1 = 16 GiB` on RTX 5080), maps `L1` GDDR7 VRAM directly into CPU address space (`WRITE_COMBINE`). CPU writes go directly over PCIe into VRAM — **ZERO `VirtualProtect`, ZERO VEH faults, ZERO `memcpy` shadow staging, ZERO `CopyBufferRegion`!**
  2. **`ID3D12Device3::OpenExistingHeapFromFileMapping` (Official MSDN + verified in `inplace.rs`):** Opens a `SEC_COMMIT` Win32 file-mapping section directly as a zero-copy D3D12 `L0` Write-Back heap in `0.2 ms` (zero working-set lock, views remain independently mappable). GPU reads title RAM directly over PCIe with **ZERO `VirtualProtect`, ZERO VEH faults, ZERO shadow buffer duplication!**

### Flaw #2 — `SEC_RESERVE` Page Pool Blocking Zero-Copy `OpenExistingHeapFromFileMapping`
- **What `VIctory` does:** Its `xmem` physical-page pool creates the backing Win32 section with `SEC_RESERVE` (`CreateFileMappingW(..., SEC_RESERVE, ...)`). Because D3D12's `OpenExistingHeapFromFileMapping` rejects `SEC_RESERVE` sections (accepts `SEC_COMMIT`), `VIctory` falls back to allocating **`4,822` separate shadow buffers (`5,016 MB`)** and **`967` overlapping `4 MiB` loose windows (`4,032 MB`)** over `3,744 MB` of title RAM!
- **What Static Engine Analysis Proves:** The console engine does NOT allocate randomly — ALL physical memory flows through **only 3 static-init pools**:
  - GPU-Optimal (`0x380`) — pure VRAM streaming/render pool
  - GPU-Standard (`0x280`) — shared GPU/CPU pool
  - CPU-Standard (`0x180`) — pure CPU logic RAM (GPU never touches it!)
- **Native PC Solution:** Back the GPU-visible pools (`0x380` / `0x280`) with **either `D3D12_HEAP_TYPE_GPU_UPLOAD` (for CPU-write-only GPU-read pools) or `SEC_COMMIT` `OpenExistingHeapFromFileMapping` (for true bidirectional CPU/GPU coherent pools)**, eliminating `4–5 GB` of duplicated shadow RAM and `1,618 MB/f` of repeated coherence checks!

### Flaw #3 — Calling `GetWriteWatch` ~200×/Frame on `MEM_MAPPED` Views (100% Guaranteed Kernel Refusal!)
- **What `VIctory` does:** Calls `GetWriteWatch()` **326 times/frame**, of which **178–235 calls/frame are REFUSED** (`5.3–6.8 ms/frame` wasted!).
- **What Official Win32 Docs Say (`docs/references/win32-vm/virtual-memory-functions.md`):** `MEM_WRITE_WATCH` is ONLY valid for `MEM_PRIVATE` pages allocated with `VirtualAlloc(..., MEM_RESERVE | MEM_WRITE_WATCH, ...)`. Calling `GetWriteWatch` on `MEM_MAPPED` (`0x40000`, `MapViewOfFile`) is **guaranteed by Windows kernel specification to fail with `ERROR_INVALID_PARAMETER` (87)**.
- **Root Cause in `VIctory`:** Multiple call sites (`shadow.rs:5052`, `texture.rs:1452,1482`, `descriptor.rs`) still issue `watch::writes()` without checking whether the region is `MEM_MAPPED` (`GUARDED`).

### Flaw #4 — Single-Threaded Submission Serializing 204 Lists & 6,115 No-Op Refresh Spans (`38.8–91 ms/f`)
- **What `VIctory` does:** Even in a tiny indoor room with `2,502` draws, the game emits `204` command lists across `16.0` submits/frame. `VIctory` runs `216.3 ms` of worker CPU translating `28,303` calls (`VICTORY_THIN`), then funnels EVERYTHING through **1 submitting thread** that walks `6,115` refresh spans (**`5,291 = 86.5%` copy NOTHING!**), records `11.3 ms` of card copies, and resets lists — burning `38.8–40.1 ms` serially while the RTX 5080 sits idle (`GPU wait = 0.0 ms`).
- **What Official D3D12 Docs Say (`IndirectDrawing.md`, `D3D12EnhancedBarriers.md`):**
  - Native D3D12 multi-threaded command recording uses **`4–8` worker command lists** (1 per core, NOT 204 tiny lists with 16 serial queue flushes!), **`ExecuteIndirect`** (MultiDrawIndirect) to collapse thousands of CPU draw calls into 1–4 GPU-driven indirect executions, and **double/triple-buffered ring allocators** reset asynchronously on worker threads.

### Flaw #5 — Per-Frame CPU Descriptor Heap Mirroring (`290,767` Slots Scanned = `15.28 ms`) vs NVIDIA Tier-2 `1M` Cap
- **What `VIctory` does:** Guards `129–262` descriptor heap pages/frame, scans `290,767` slots on CPU, calls `GetWriteWatch` (`6.80 ms`), memcmps bytes (`2.70 ms`), and creates `9,914` D3D12 views/frame (`4.96 ms`) = **`15.28 ms/frame`**. Meanwhile, NVIDIA GPUs enforce **Resource Binding Tier 2 (`1,000,000` max shader-visible CBV/SRV/UAV descriptors)** per `docs/references/directx-specs/ResourceBinding.md` (`table_no_room` overflows when dynamic tables exceed remaining `~262k` slots!).
- **Native PC Solution (`HLSL_ShaderModel6_6.md` + `ResourceBinding.md`):** Persistent SM 6.6 `ResourceDescriptorHeap` bindless slots allocated once at resource creation/streaming load (zero per-frame 290k slot scanning!) + cross-list deduplicated dynamic ring or root-descriptor/bindless-index indirection.

### Flaw #6 — `0.5 MB` GPU->CPU Readback Consuming `9.7–13.3 ms/frame` (`500×` PCIe Overhead)
- **What `VIctory` does:** In the indoor room, the relay thread spends `9.7–13.3 ms` copying back just `0.5 MB` (plus `21.6 ms` waiting on card fences across `16.0` flights -> `8.4` landings).
- **Hardware Reality:** PCIe 4.0 x16 provides `~24,000 MB/s` (`0.5 MB` transfers in **`0.02 ms`**). Spending `9.7 ms` for `0.5 MB` is pure CPU/GPU fence-stalling and fine-grained per-flight synchronization overhead. With `OpenExistingHeapFromFileMapping` (for genuine GPU->CPU writeback targets like occlusion/visibility/culling readbacks) or frame-pipelined `D3D12_HEAP_TYPE_READBACK` ring buffers (1–2 frames latency, zero mid-frame sync), readback cost drops to **`< 0.1 ms`**.

### Flaw #7 — Console Middleware Translation Overhead That Already Has Clean 1-to-1 Native PC Seams
From static PE/IAT analysis (`72` total console hardware imports across the entire binary):
- **`BvhBuilder.dll` (24 call sites, all `pXdxrStreamDesc = NULL`, `Copy` uses `COMPACT=1`):** Direct 1-to-1 native PC **DXR 1.1 (`ID3D12Device5` / `ID3D12GraphicsCommandList4`)** shim (`docs/references/directx-specs/Raytracing.md`).
- **`XCRDAPI.dll` (1 single entry point `DStorageGetFactory`):** Direct native **Windows 11 DirectStorage** (`docs/references/directstorage/DeveloperGuidance.md`).

---

## 3. How the Engine-Analog 3D Techno-Demo Proves & Solves These Bottlenecks

In `victory-city-bench` (`--demo` live interactive 3D window / `--demo-bench` automated sweep), we build a **real Win32 + Direct3D 12 + Agility SDK (`D3D12Core.dll`) 3D renderer** backed by the **exact 10 real buffer pools above** (`174 MiB @ 8.9x/f`, `50/36/25/5×11.5 MiB`, `6 MiB MEM_PRIVATE`, `204` lists, `290k` descriptor scan, `0.5 MB` readback, `2,502` Indoor / `10,200` Heavy City live 3D draw calls) and switch live between 5 architectures:

| Mode | Key | Architecture Tested | Purpose |
|---|---:|---|---|
| **1. `victory-emulated`** | `1` | `MEM_MAPPED` `VirtualProtect(PAGE_READONLY)` + VEH + `193` refused `GetWriteWatch` + `UPLOAD->DEFAULT` copy + `204` serial lists + `290k` descriptor scan + `0.5 MB` sync readback | Reproduces exact Indoor `~15–21 FPS` & Heavy City `~9–11 FPS` bottlenecks live on RTX 5080 |
| **2. `victory-fixed-guards`** | `2` | Serialized batched `VirtualProtect` + `0` refused `GetWriteWatch` + copy-before-protect + parallel worker list recording | Measures ceiling of patching `VIctory`'s software guard architecture |
| **3. `native-open-existing`** | `3` | **`ID3D12Device3::OpenExistingHeapFromFileMapping`** (`SEC_COMMIT` zero-copy `L0` Write-Back UMA!) — GPU reads title RAM directly with ZERO `VirtualProtect`, ZERO VEH, ZERO shadow copy | Tests Microsoft's true zero-copy UMA heap on RTX 5080 |
| **4. `native-rebar-gpu-upload`** | `4` | **`D3D12_HEAP_TYPE_GPU_UPLOAD`** (Agility SDK + 16 GB ReBAR `L1` GDDR7 VRAM `WRITE_COMBINE`) — CPU writes directly into VRAM, ZERO staging copy, ZERO guards | Tests NVIDIA/Microsoft ReBAR direct VRAM upload |
| **5. `native-pc-indirect`** | `5` | **`D3D12_HEAP_TYPE_GPU_UPLOAD`** + **`ExecuteIndirect` (MultiDrawIndirect)** + persistent SM 6.6 bindless descriptors + `4` command lists + async pipelined readback | Shows true native PC hardware ceiling on RTX 5080 for the EXACT SAME 3D scene & buffer updates |
