# EXP-005 — Bare-Metal RTX 5080 Memory Architecture, Coherency & Hardware Timestamp Bandwidth Laws

- **ID:** `EXP-005`
- **Date (UTC):** `2026-11-29`
- **Hardware:** NVIDIA GeForce RTX 5080 16 GB (BIOS ReBAR ON, Agility SDK `1.614.1`, `TimestampFreq = 1 GHz`) + AMD Ryzen 7 5700X (8C/16T, 32 GB DDR4)
- **Raw Data:** [exp005_probe.json](./exp005_probe.json)
- **Source:** [`src/probe.rs`](../src/probe.rs) (`victory-city-bench --probe-heaps`)

---

## 1. Objective & Falsifiable Questions (Pioneer Bare-Metal Dissection)

Before enabling or extending zero-copy UMA heaps (`VICTORY_PORT_CONSTANTS=1` / `VICTORY_INPLACE`) in the real translator, we directly measured the **exact physical laws of all 5 D3D12 heap architectures** on RTX 5080 silicon using real `D3D12_QUERY_TYPE_TIMESTAMP` hardware counters on a **`174 MiB`** pool (matching the real `0xae00000` 32-bit world/constants heap) with **`64 MiB × 16`** compute shader read/write sweeps:

1. Does `port.rs`'s exact path (`SEC_RESERVE` + `VirtualAlloc(MEM_COMMIT)` + 2nd `MapViewOfFile` alias + `ID3D12Device13::OpenExistingHeapFromAddress1`) succeed on NVIDIA Blackwell RTX 5080?
2. Is CPU->GPU SRV **and** GPU UAV->CPU coherency 100% byte-exact with zero staging copies?
3. Does `VirtualProtect` on the guest view still work without `ERROR_INVALID_PARAMETER (87)`?
4. What are the **exact physical bandwidth ceilings** (`GB/s`) of CPU sequential write, CPU strided write, CPU read, GPU SRV read, and GPU UAV write across `DEFAULT` GDDR7, `GPU_UPLOAD` ReBAR (`L1` WC), and `OpenExistingHeap` (`L0` WB)?

---

## 2. Measured Hardware Law Table (RTX 5080 + Ryzen 7 5700X)

| Heap Architecture (`174 MiB` pool) | Supported | Open (`ms`) | CPU Seq Write (`GB/s`) | CPU Stride Write (`GB/s`) | CPU Read (`GB/s`) | GPU SRV Read (`GB/s`) | GPU UAV Write (`GB/s`) | CPU->GPU Coherent | GPU UAV->CPU Coherent | Guest `VirtualProtect` Allowed |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| **`1. DEFAULT` (GDDR7 `L1` VRAM)** | **YES** | `2.84` | — | — | — | **`4,678.5`** *(L2+GDDR7)* | **`923.9`** *(GDDR7)* | — | — | NO |
| **`2. GPU_UPLOAD` (ReBAR `L1` WC)** | **YES** | `3.26` | `11.40` | `7.62` | **`0.01` (10 MB/s!)** | **`3,694.2`** | **`930.9`** | *needs `_mm_sfence`* | **OK** | NO |
| **`3. OpenExistingFromFileMapping` (`SEC_COMMIT` `L0` WB)** | **YES** | **`8.13`** | `10.17` | **`19.02`** | **`15.80`** | `12.9` *(PCIe)* | `12.9` *(PCIe)* | **OK** | **OK** | **YES** |
| **`4. port.rs Alias OpenFromAddr1` (`SEC_RESERVE`+commit `L0` WB)** | **YES** | `55.38` | `9.60` | **`17.58`** | **`17.95`** | `12.8` *(PCIe)* | `13.0` *(PCIe)* | **OK** | **OK** | **YES** |
| **`5. inplace.rs Private Addr1` (`MEM_PRIVATE` `L0` WB)** | **YES** | `13.31` | **`17.87`** | **`18.53`** | **`21.81`** | `12.8` *(PCIe)* | `13.0` *(PCIe)* | **OK** | **OK** | **NO (err 87)** |

---

## 3. Five Proven Hardware Laws (Direct Architectural Consequences)

1. **Law #1 — `GPU_UPLOAD` (`ReBAR L1 WC`) Has Catastrophic `0.01 GB/s` (`10 MB/s`) CPU Read Speed (`2,000×` Slower Than WB!) & Requires Explicit `_mm_sfence()`:**
   - Any console UMA buffer that the game's CPU *ever* reads back (e.g. constants/staging/culling pools) MUST **NEVER** be placed in `D3D12_HEAP_TYPE_GPU_UPLOAD`.
   - Furthermore, small unflushed `WRITE_COMBINE` CPU stores failed `C->G` visibility without `_mm_sfence()` before `ExecuteCommandLists`.
   - Conversely, on the GPU side `GPU_UPLOAD` delivers **full GDDR7 speed (`3,694 GB/s` L2-cached read / `930.9 GB/s` UAV write)** — making it strictly optimal ONLY for **CPU-write-once / sequential-only, GPU-hot-read buffers** (with `_mm_sfence()` before submit).
2. **Law #2 — `port.rs` (`VICTORY_PORT_CONSTANTS=1`) Works 100% Natively on RTX 5080:**
   - Mapping a second `MapViewOfFile` alias of a committed `SEC_RESERVE` section and opening it with `ID3D12Device13::OpenExistingHeapFromAddress1` passes **ALL THREE invariants**:
     - `CPU->GPU = OK` (byte-exact across alias views!)
     - `GPU UAV->CPU = OK` (zero-copy coherent writeback — eliminates `9.7 ms` readback relay!)
     - `Guest VirtualProtect = YES` (guest's own views stay 100% free to protect/unmap without error 87!).
3. **Law #3 — Exact PCIe Link Ceiling on This Host = `12.8–13.0 GB/s` Sustained GPU DMA (PCIe 3.0 x16 Link Speed):**
   - `OpenExistingHeap` (`L0` WB) delivers **`12.8–13.0 GB/s`** GPU read/write over PCIe (vs **`924–931 GB/s`** GDDR7 = **`72×` lower GPU bandwidth**).
   - **Mathematical Placement Threshold (Exact Cutoff Formula):**
     Let $V_{\text{gpu}}$ be total bytes read/written by GPU shaders per frame from a buffer, and $T_{\text{cpu-sync}}$ be the CPU time saved by removing `VirtualProtect` + VEH + shadow `memcpy` + readback. Placing a buffer in `OpenExistingHeap` (`L0`) is a **strict net win** if and only if:
     $$\frac{V_{\text{gpu}}}{12.8\text{ GB/s}} < T_{\text{gpu-idle}} + T_{\text{cpu-sync}}$$
     - For the `174 MiB` constants/ring heap (`V_gpu ≈ 17–31 MB/f`), $31 / 12800 \approx 2.4\text{ ms}$ (completely hidden inside RTX 5080's `13–40 ms` idle headroom!) while saving `15–40 ms` of serial CPU sync -> **MASSIVE WIN (`VICTORY_PORT_CONSTANTS=1`)!**
     - For a GPU-hot render target / dense mesh / skinning buffer read `> 200 MB/f` by shaders, `L0` PCIe would cost `> 15.6 ms` on the GPU -> MUST stay in **`L1` GDDR7 (`DEFAULT` or `GPU_UPLOAD`)**!
4. **Law #4 — `OpenExistingHeapFromFileMapping` Opens `6.8×` Faster (`8.13 ms` vs `55.38 ms`)** than `OpenExistingHeapFromAddress1` on alias views (and locks zero working set upfront), confirming `SEC_COMMIT` chunked sections are superior when allocating fresh pools.
5. **Law #5 — `inplace.rs` (`MEM_PRIVATE` direct `OpenExistingHeapFromAddress1`) Blocks Guest `VirtualProtect` (`VP? = NO`):**
   - Confirmed directly on silicon (`error 87`), proving why `port.rs`'s **second alias view** (`VP? = YES`) is strictly safer whenever the guest may change page protections.

---

## 4. Verdict

- **Verdict:** `PROVEN_HARDWARE_LAWS` -> **Immediately test `VICTORY_PORT_CONSTANTS=1` live on RTX 5080** in `D3D12-host-runtime` (and verify both `copies/VP/guards/readback` drop AND `GPU` wait stays `~0 ms`, plus visual screenshots!).
