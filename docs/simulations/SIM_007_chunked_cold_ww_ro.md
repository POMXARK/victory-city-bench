# SIM-007: Floating `ask_ahead` Boundaries vs 1 MiB Chunked `COLD_WW_RO`

- **Slug:** `chunked_cold_ww_ro`
- **Status:** `VERIFIED (Ryzen 7 5700X + RTX 5080, Digital Twin + Live v2026.11.30.03)`
- **Source:** [`src/sim_007_chunked_cold_ww_ro.rs`](../../src/sim_007_chunked_cold_ww_ro.rs)
- **JSON Artifact:** [`sim007_rtx5080.json`](../../sim007_rtx5080.json)

## Problem Root Cause
On `v2026.11.30.03` in dense scenes (3,300+ draws/frame), `asking the write watch` consumed **30.4–39.7 ms/frame** despite `SIM-005`'s whole-range `COLD_WW_RO` being enabled. Because `ask_ahead` coalesces active buffer ranges with `AHEAD_GAP = 8 MiB`, the queried `(first, last)` endpoints drift by several 64 KiB pages every submission, resetting exact-tuple `(start, end)` quiet counters to zero (`promotes = 0`, `skipped = 0 MB`).

## Architectural Fix
1. **Boundary-Invariant 1 MiB Chunk Tracking (`addr >> 20`):** Track quiet call counts per aligned `1 MiB` chunk strictly inside each queried `[sa, sb)` range.
2. **T34-Safe Subtraction (`cold_ww_subtract`):** Always trim leading and trailing `PAGE_READONLY` chunks (zero extra `GetWriteWatch` syscalls), and carve interior contiguous cold runs only when `run_len >= 4 MiB` so a wide kernel query is never fractured into dozens of 40–70 µs calls.
3. **Zero-Race Post-VP Verification (`GetWriteWatch(0)` Peek):** Immediately after `VirtualProtect(chunk, 1 MiB, PAGE_READONLY)` (while `chunk` is already registered in `active` for the VEH handler), issue a non-resetting `GetWriteWatch(0)` peek; if any guest write landed in the `[GetWriteWatch(RESET) .. VirtualProtect(RO)]` window, immediately revert to `PAGE_READWRITE` and drop from `active` so the next `GetWriteWatch(RESET)` observes it (`missed_writes == 0`).

## Silicon Verification (Ryzen 7 5700X, Windows 11 23H2)

| Mode (256 MiB, 16 subs/f, floating bounds) | `WW_MS/f` | `CALLS/f` | `SCAN_MB/f` | `SKIP_MB/f` | Promotes | VEH Wakes | Missed | Pass |
|---|---:|---:|---:|---:|---:|---:|---:|:---:|
| `baseline_no_cold_ww` | `3.464 ms` | `64.0` | `4,071.0 MB` | `0.0 MB` | `0` | `0` | `0` | PASS |
| `broken_whole_range` | `3.828 ms` | `64.0` | `4,071.0 MB` | `0.0 MB` | `0` | `0` | `0` | PASS |
| `chunked_1m_hole1m` | `0.831 ms` | `88.3` | `456.9 MB` | `3,614.1 MB` | `234` | `6` | `0` | PASS |
| `chunked_1m_hole4m` | `1.132 ms` | `88.3` | `456.9 MB` | `3,614.1 MB` | `234` | `6` | `0` | PASS |

## Live 3D Verification (`v2026.11.30.03 + 6 PRs + Full Opt Stack`, RTX 5080)
- `active_mib`: **`328 MiB`** (`479` promotes, `72` clean VEH wakes, **`3` live race aborts** caught and safely reverted by post-VP peek)
- Skipped `GetWriteWatch` scans: **`547.0 GB`** across `48,000` trims in 49s (vs `5.8 GB` whole-range)
- `asking the write watch`: median **`13.5 ms`** (min **`0.3 ms`**); heavy cafe (`3,415 draws`) dropped from `36.0–39.7 ms` -> **`17.2–20.8 ms`** (`-50%`)
- Peak 3D: **`20.0 FPS` (`50.9 ms/frame`)**, `preparing min = 40.8 ms` / `med = 73.0 ms`; heavy cafe (`3,972 draws`): **`12–16 FPS` (`63.5–82.8 ms`)**, zero stutters, zero visual artifacts.
