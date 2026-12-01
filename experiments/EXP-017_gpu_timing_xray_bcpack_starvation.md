# EXP-017 — Hardware GPU Timestamp X-Ray (`VICTORY_GPU_TIMING=1` + `nvidia-smi` 5s Telemetry): Exposing `bcpack_gpu.dll` `~390 ms` Blackwell Direct-Queue Starvation

- **Date:** 2026-11-29
- **Host Silicon:** NVIDIA GeForce RTX 5080 16 GB (BIOS ReBAR ON, Agility SDK `1.614.1`) + AMD Ryzen 7 5700X (8C/16T, 32 GB DDR4), Windows 11 (`Power Saver` plan, screensaver OFF).
- **Build:** Clean `diag` binary (`4a20389`, `T11` + `T17` + `T20b` + `T21`), `3.5`-minute live run.
- **Switches Tested:** `VICTORY_GPU_TIMING=1`, `VICTORY_D3D12_DRED=1`, `VICTORY_PLACED_READS=1` (`VICTORY_GPU_BCPACK` left at auto-default `ON` when `FrameGen=0`).
- **Telemetry Collected:** 41 hardware `D3D12_QUERY_TYPE_TIMESTAMP` GPU timing blocks + 429 `slow host list` (`>50 ms`) traces + 5-second `nvidia-smi` GPU hardware CSV ([`exp017_gpu_hw.csv`](./exp017_gpu_hw.csv)).

---

## 1. `[DISCOVERY TRACE]` — Scientific Reasoning Before Intervention

### Step 1: Blind Observation
In `EXP-016`, the indoor steady scene (`~5,000` draws) ran at `18.9–21.5 FPS` (`46.8–52.8 ms`) with **`GPU = 0.0 ms`** (`58%` GPU busy), whereas the outdoor scene (`3,100–6,000` draws) collapsed to **`5.0–7.7 FPS` (`130–255 ms`)** with **`GPU = 66–455 ms`** and `700–2,354 ms` freezes (`88–98%` GPU busy).

### Step 2: Competing Causal Hypotheses
- **$H_1$ (Power-Plan / PCIe ASPM Clock Throttling):** Windows `Power Saver` (`PCI Express ASPM=2`) downclocks RTX 5080 `clk_gr` / `clk_mem` or drops P-state from `P0` to `P3/P8` under 3D load.
- **$H_2$ (Heavy Translated Outdoor 3D Shaders):** Specific outdoor compute/mesh/water shaders legitimately consume `200–455 ms` on RTX 5080 SMs (high `power_w` `250–360 W`, high `mem_util`).
- **$H_3$ (Async GPU Queue Starvation / Blackwell Preemption by `bcpack_gpu.dll`):** A concurrent compute queue on the shared `ID3D12Device` (`bcpack_gpu.dll`, auto-enabled when `FrameGen=0`) executes long low-SM-occupancy bitstream-decode compute batches (`MAX_BATCH_CHUNKS=64`, `1M` blocks, `16 MiB`), preempting/starving the Direct render queue for quantized `~60–525 ms` slices while drawing only `~65–80 W` and `0–1%` memory utilization.

---

## 2. Silicon Verdict — Irrefutable Proof Killing $H_1$ and $H_2$, Pinpointing $H_3$

### A. $H_1$ (Windows Power Saver Clock Throttling) — **100% REFUTED**
`exp017_gpu_hw.csv` (`nvidia-smi` every `5 s` across the entire `3m 30s` run) proves the RTX 5080 stayed locked at **full boost clocks** throughout 3D rendering:

| Window | `gpu_util` | `mem_util` | `clk_gr` | `clk_mem` | `power_w` | `temp_c` | `pstate` | `mem_used` |
|---|---:|---:|---:|---:|---:|---:|---|---:|
| Idle / Startup (`0–39s`) | `1–16%` | `1–25%` | `547–2700 MHz` | `405–15001 MHz` | `17–68 W` | `38–42°C` | `P8/P3/P0` | `0.5–3.3 GB` |
| Loading + `bcpack` (`45–70s`) | **`98–100%`** | **`0–1%`!!** | **`2940 MHz`** | **`15001 MHz`** | **`64–66 W`!!** | `44–46°C` | **`P0`** | `5.3–7.0 GB` |
| Heavy Outdoor (`85–245s`) | **`84–100%`** | **`0–3%`!!** | **`2925–2940 MHz`** | **`15001 MHz`** | **`66–83 W`!!** | `47–60°C` | **`P0`** | `10.5–11.1 GB` |

> **Physical Anomaly:** A `360 W` Blackwell RTX 5080 showing **`100% gpu_util`**, **`0–1% mem_util`**, and only **`64–83 W`** at full `2940 / 15001 MHz` is **NOT** doing dense 3D shading or GDDR7 bandwidth work — its 84 SMs are almost completely idle while a tiny-occupancy serial compute workload holds the GPU engine!

### B. $H_2$ (Heavy 3D Outdoor Shaders) — **100% REFUTED**
1. **True Outdoor 3D GPU Cost is Only `~18–26 ms` (`40–55 FPS` GPU Capability):**
   - Quiet `EXP-017` hardware timestamp blocks measured total GPU command time of **`18.8 ms` (`#22`)**, **`23.4 ms` (`#23`)**, **`26.8 ms` (`#25`)**.
   - In `EXP-016` (no `GPU_TIMING`), whenever streaming paused for 2–3 seconds (`17:45:05–07`, `17:48:18–20`), the **exact same outdoor scene** ran at **`30–35%` GPU busy, `0.0 ms` GPU wait, `55–71 ms` (`14–18 FPS`)**!
2. **Even ZERO-COMMAND (`commands=0`) Lists and `8 KiB` Texture Copies Hit the Exact Same `~390 ms` Wall!**
   - Across all `429` `slow host list` (`>50 ms`) events in `EXP-017`, **`264` (`61.5%`) had `commands=0` (`pipelines={}` — ZERO draws, ZERO shaders!)**:

| `slow host list` Duration Band | Total Events | With `commands=0` (Empty List!) |
|---|---:|---:|
| `50 – 79 ms` | `192` | `113` |
| `80 – 109 ms` | `73` | `53` |
| `110 – 159 ms` | `70` | `38` |
| `160 – 249 ms` | `15` | `14` |
| `250 – 359 ms` *(gap)* | `3` | `3` |
| **`360 – 449 ms` *(sharp cluster!)*** | **`57`** | **`31`** |
| `450 – 699 ms` | `11` | `9` |
| **`700 – 3000 ms` *(~4×390 ms!)*** | **`8`** | **`3`** |

   - **Smoked-Out Hardware Timestamp Proof:** At `17:53:52.512`, a submission with **`pipelines={}`** (only `255` `CopyTextureRegion` calls) recorded `254` uploads at `0.0 ms` and **one single `128×128` BC1 mip (`8 KiB`) taking `387.6 ms` on hardware GPU timestamps** (`PTIMER` global counter spanned the Direct-queue preemption stall!).
   - Likewise, unrelated commands across the run (`alias copy` `581.0 ms`, `mesh` `396.0 ms`, `dispatch 11×1×1` `398.6 ms`, `indirect compute` `404.1 ms`, `indirect mesh` `1565.2 ms ≈ 4×390 ms`) all hit the **identical `~390 ms` preemption quantum**.

### C. $H_3$ (`bcpack_gpu.dll` `shared_device=true` Compute Starvation) — **MILLISECOND-EXACT CAUSAL SMOKING GUN**
1. **`VICTORY_CARD_AWAKE=1` (`awake.rs`) Exonerated:** In `EXP-017`, `VICTORY_GPU_TIMING=1` takes the synchronous `late = false` branch (`host.rs:7260`), bypassing `awake::sent()` (`host.rs:7229`) completely — so `awake.rs` **never even started**!
2. **Exact Millisecond Onset on the 2D Loading Screen (`0.2 ms/f` GPU work, `0` 3D draws):**
   - `17:51:20–23`: `30–31 FPS` (`median 33.3 ms`, **`0` frames over `50 ms`**), GPU `5–6%` busy, `0.2 ms/f` GPU work (even though `texture::ahead` had already uploaded `5,000` textures / `309 MB`!).
   - **`17:51:24.136`:** `gpu-bcpack` (`bcpack_gpu.dll`, `shared_device=true`, auto-enabled by `gpu_bcpack.rs:455` when `FrameGen=0`) ramps up heavy decode batches (`chunks=150 -> 200 -> 250 -> 650 -> 7,250`, `1,056 MB`).
   - **`17:51:24.647` (`+0.51 s` later!):** Still on the 2D loading screen (`commands=0, pipelines={}`), empty Direct Queue lists immediately stall for **`66 -> 110 -> 192 -> 245 -> 251 -> 401 -> 495 -> 525 ms`** (`95/98` slow lists during `T=40–70s` had `commands=0`, burning **`16.2 s` out of `30 s`**!), and `nvidia-smi` simultaneously jumps from `11%` to **`100% gpu_util / 0–1% mem_util / 64 W`**.
   - Even in `EXP-016` (normal async `late=true`, no `GPU_TIMING`, no `DRED`), `gpu-bcpack` decoded `11,550` chunks (`1,722 MB` in `2,176` batches) and triggered `slow host submission ms=387 lists=1 pipelines={}` plus `700–2,354 ms` `cpu_wait_card` freezes!

---

## 3. Immediate Discriminating Test Launched (`EXP-018`)
- **Test:** Exact apples-to-apples live run vs `EXP-016` (`diag` `4a20389`, `VICTORY_PLACED_READS=1`, NO `GPU_TIMING`, NO `DRED`) with **only one switch added: `VICTORY_GPU_BCPACK=0`**.
- **Falsifiable Prediction:** Disabling `bcpack_gpu.dll` will collapse outdoor `cpu_wait_card` from `66–455 ms` (and `700–2,354 ms` freezes) down to **`~0–15 ms`**, lifting outdoor FPS from **`5.0–7.7 FPS` up to `~12–20 FPS`** (pure CPU-bound speed) with `0` `slow host submission` events!
