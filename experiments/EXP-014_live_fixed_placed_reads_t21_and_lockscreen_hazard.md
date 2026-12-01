# EXP-014 — Live 4.5m RTX 5080 A/B: Fixed `placed_read_on_cpu` (`T20b`), Cached `fill_to` (`T21`), `PLAN_SPLIT` Telemetry & Lock-Screen GPU Hazard (`T22`)

- **Date:** `2026-11-29`
- **Host:** NVIDIA GeForce RTX 5080 16 GB (BIOS ReBAR ON, Agility SDK `1.614.1`) + AMD Ryzen 7 5700X (8C/16T, 32 GB DDR4)
- **Build:** `diag` (`D3D12-host-runtime` `feat/v277-diag-opt` `4a20389` — `R47 + T11 + T17 + T20b + T21`, 9/9 `card_steps` unit tests PASS)
- **Protocol:** Controlled 4.5-minute (`265s`, 28 phases `P00–P27`, `VICTORY_AB=10,VICTORY_PLACED_READS`) live A/B capture.

---

## 1. Paired Same-Scene A/B Results (`P18–P27`, `0` Errors, `0` Crashes)

| Metric (`P18–P27`, `~4,620` draws/f) | `OFF` (`VICTORY_PLACED_READS=0`) | **`ON` (Fixed `VICTORY_PLACED_READS=1`, `T20b`)** | Delta |
|---|---:|---:|---:|
| `BEHIND_PLACED` / `PLACED_READER` refusals `/f` | `0.61/f` | **`0.02/f`** (`0` `PLACED_READER`!) | **`-97%`!** |
| `FltWt` (submit thread waiting for flights) | `205.94 ms/f` | **`7.37 ms/f`** | **`-198.57 ms` (`-96.4%`!)** |
| `PrepMs` (submitting thread total) | `257.1 ms/f` | **`85.1 ms/f`** | **`-172.0 ms` (`-66.9%`!)** |
| `Refreshes` (`WIDE_SPIN=200`) | `16.8 ms` | **`12.6 ms`** | **`-4.2 ms`** |

### Exact 4-Stage `card_steps` Breakdown (`PLAN_SPLIT` Telemetry, `T21` Cached `deferred()` Lock)
Across `P13–P27` (`ON` phases, `~4,600–5,700` draws/f):
- `chosen` (`does_of` + `plan`): **`1.12 – 1.40 ms`** (`21%`)
- `holds+mapped` (`holder` + `mapped` + cached `fill_to` `T21`): **`1.00 – 1.23 ms`** (`19%`)
- `list+record` (`own.list.reset()` + `CopyBufferRegion` + `close()`): **`1.63 – 2.03 ms`** (`32%`)
- `slots` (`constant_batch` + `keep_ref`): **`1.25 – 1.70 ms`** (`25%`)

---

## 2. Crucial Environmental & Safety Discoveries

### A. Lock-Screen DWM / GPU Throttling Hazard (`T22`)
During `EXP-012` at `~16:29:59` (`P20`), and throughout `EXP-013` and `EXP-014`, Windows auto-locked the desktop (`LockApp.exe` confirmed active in `nvidia-smi`). Under a locked Windows session, DWM / WDDM throttles the swapchain/GPU, causing `on the GPU` to jump from `0.0 ms` (`21.4 FPS` unlocked in `EXP-010` and `EXP-012` `P18–P19`) to **`100 – 2,788 ms`** (`94–98%` busy, `521 ms` relay GPU wait, `430 ms` `256 lists in the air` waits).
- **Mandatory Benchmark Rule (`T22`):** NEVER trust absolute FPS / `on the GPU` numbers when `LockApp.exe` is running on Windows! Always verify `LockApp.exe` is NOT running (desktop unlocked) before running unlocked end-to-end FPS benchmarks.
- Note that inside `EXP-014`, the **paired same-scene `ON` vs `OFF` CPU/refusal delta** (`refused 0.61 -> 0.02/f`, `FltWt 205.94 -> 7.37 ms`, `0` `PLACED_READER` false positives) remains 100% valid because both phases ran under the identical environment.

### B. `VICTORY_WAIT_RESIDENT` Safety Rule (KEEP DEFAULT `1`)
Inspecting `host.rs:221-229` confirmed that `VICTORY_WAIT_RESIDENT=0` allows already-submitted GPU command lists to read newly populated descriptor slots before WDDM finishes mapping the new heap block's GPU page tables — a documented cause of `DEVICE_REMOVED` GPU page faults. **Keep default `VICTORY_WAIT_RESIDENT=1`!**

---

## 3. Verdict & Next Steps
- **COMMITTED (`4a20389`):** `T20b` (`placed_read_on_cpu` `skip(p + 1)` bugfix + unit test) + `T21` (`cached_list` `fill_to`, `490×` fewer `deferred()` mutex locks) + `PLAN_SPLIT` telemetry.
- **Release Deployed:** Rebuilt `--release` (`R47 + T11 + T17 + T20b + T21`) to `target\release\runtime.exe`.
- **Next Unlocked Run (`EXP-015`):** Once the Windows desktop is unlocked (`LockApp.exe` absent), run an unlocked 4-minute A/B verifying `VICTORY_PLACED_READS=1` + `VICTORY_WIDE_SPIN=200` (with `VICTORY_WAIT_RESIDENT=1`) on the unlocked RTX 5080!
