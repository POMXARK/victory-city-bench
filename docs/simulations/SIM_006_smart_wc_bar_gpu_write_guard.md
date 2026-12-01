# SIM-006: Smart ReBAR `GPU_UPLOAD` (`WC_BAR`) for `< 64 KiB` Buffers with Automatic `Step::GpuWrite` DMA Readback Guard

- **Slug:** `smart_wc_bar_gpu_write_guard`
- **Source:** [`src/sim_006_smart_wc_bar_gpu_write_guard.rs`](../../src/sim_006_smart_wc_bar_gpu_write_guard.rs)
- **CLI:** `victory-city-bench.exe --sim smart_wc_bar_gpu_write_guard [--broken | --fixed] [--json-out sim006_rtx5080.json]`
- **Hardware Verified:** NVIDIA GeForce RTX 5080 16 GB (ReBAR `GPU_UPLOAD = true`) + AMD Ryzen 7 5700X + Windows 11
- **Raw Artifact:** [`sim006_rtx5080.json`](./sim006_rtx5080.json)

---

## 1. Anonymized Telemetry Origin

Live `--release` 3D measurements on RTX 5080 + Ryzen 7 5700X exposed a sharp performance-vs-correctness cliff between `VICTORY_WC_BAR=1` and `VICTORY_WC_BAR=2`:

- **`VICTORY_WC_BAR=1` (`len >= 1 MiB`):** Placed only **`94`** large write-combined buffers (`680.4 MiB`) in 1-sided ReBAR `GPU_UPLOAD`, forcing **`3,726`** small (`< 1 MiB`, mostly `< 64 KiB`) WC buffers through 2-sided `Shadow` (`Guest -> CPU Shadow -> Upload Ring -> L1 CopyBufferRegion`), costing **`+11.7 ms/frame`** (`54.8 ms` vs `43.1 ms`).
- **`VICTORY_WC_BAR=2` (all `3,820` WC buffers):** Cut submitting-thread `preparing per frame` **`54.8 -> 43.1 ms` (`-11.7 ms`, `21 FPS`)**, `refreshes` `19.1 -> 15.0 ms`, and `copies in card's memory` `9.5 -> 5.4 ms`, **BUT** silently dropped GPU→CPU write-back (`Step::GpuWrite`) on the `~1–2%` (`~50`) small GPU-written buffers (texture mip-streaming feedback, compute hair/visibility, exposure) — leaving textures stuck on blurry low-res mips and corrupting compute-driven geometry.

---

## 2. Physics & Root Cause

1. **Why 2-Sided `WC_BAR=1` Is Slow:** Paying two CPU copies (`Guest -> Shadow -> Upload`) plus per-range `CopyBufferRegion` H2D commands on `3,676+` read-only small WC buffers wastes CPU bandwidth, command-list recording, and `card_dirty` lock work.
2. **Why Naive `WC_BAR=2` Breaks Graphics:** Direct CPU reads from `D3D12_HEAP_TYPE_GPU_UPLOAD` (`WRITE_COMBINE`) run at `0.01 GB/s` (`T51`), so the translator disabled `Step::GpuWrite` copy-back completely on `shadow.mapped` buffers — starving GPU→CPU feedback rings.
3. **Zero-Compromise Silicon Fix:** Keep read-only small WC buffers in 1-sided ReBAR `GPU_UPLOAD` (single sequential CPU store + `_mm_sfence()`, `0` H2D copies, `0` shadow double-copy), and for ONLY the `~1–2%` (`50` buffers, `~200 KiB/f`) that receive `Step::GpuWrite`, copy GPU shader results out via **GPU PCIe DMA `CopyBufferRegion(wb_readback_ring, ..., gpu_upload_buf, ...)`** (`19 µs` on RTX 5080, zero CPU reads from WC!) or keep `ALLOW_UNORDERED_ACCESS` `< cutoff` buffers 2-sided.

---

## 3. Measured Hardware Proof (RTX 5080, `sim006_rtx5080.json`)

`3,726` `< 64 KiB` buffers (`4 KiB` each), `50` bidirectional HLSL compute UAV buffers (`200 KiB/f`), `16` submits/frame, `20` measured frames, `bg=8` contention:

| Mode | CPU Submit (`mean / p90`) | GPU Total / Readback DMA | H2D Copies/f | CPU Copy MB/f | `missed_cpu_writes` | `missed_gpu_writes` | Verdict |
|---|---:|---:|---:|---:|---:|---:|---|
| **`baseline_wc1`** (all 2-sided) | `0.892 / 0.931 ms` | `0.144 / 0.019 ms` | `800` | `6.25 MB` | `0` | `0` | `PASS` (slow) |
| **`broken_wc2`** (naive `WC_BAR=2`) | `0.375 / 0.375 ms` | `0.007 / 0.004 ms` | `0` | `3.13 MB` | `50` | **`1,000` (`100%` lost!)** | **RED (reproduces bug)** |
| **`fixed_smart_wc_bar`** (**Smart `WC_BAR` + DMA `READBACK`**) | **`0.421 / 0.436 ms` (`2.12×`)** | **`0.023 / 0.019 ms` (`6.26×`)** | **`0` (`-100%`)** | **`3.13 MB` (`-50%`)** | **`0`** | **`0` (`100%` exact)** | **`PASS` (`91.1%` retention!)** |
