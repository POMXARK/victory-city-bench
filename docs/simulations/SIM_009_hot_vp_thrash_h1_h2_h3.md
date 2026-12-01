# SIM-009 — Hot `VirtualProtect(RO)` + VEH Ping-Pong (`H1` / `H2` / `H3`) & Live RTX 5080 Falsification

## Problem Statement (Measured in Post-SIM-008 `--profile diag`)
After `SIM-008 H2` (`VICTORY_GUARD_SHARDED=1`) cut `GUARDS` lock wait ~15–20x (`~209 -> 9.8 ms` med) and dropped live `refreshes` from `33.2 -> 19.2 ms` (`prep = 41.8 ms`, `frame_med = 57.0 ms` on fully warm `v3003_cache_v2`), a fresh `--profile diag` on `cb27d05` revealed:
- `changing protections` (`VirtualProtect(PAGE_READONLY)`) = `40.0 ms/frame` med (`729 blocks/frame`)
- Title-thread VEH guard faults = `501–594 faults/frame` (`23–38 ms/frame`, `VirtualProtect(PAGE_READWRITE)` + IPI TLB shootdowns)
- Main hotspot: `0xb10000+0xae00000` (`174 MiB` `MEM_MAPPED`), refreshed `8.8–10.3x/frame` (`7.22–10.20 ms/frame`)

## Digital Twin Results on Ryzen 7 5700X (`docs/simulations/sim009_rtx5080.json`)
Config: `174 MiB` dual-view `MEM_MAPPED` (`2,784` blocks, `550` hot), `10` submits/frame, `6` workers + `2` VEH writers + `128 MiB` `GetWriteWatch`, strict byte-exact quiesced verification (`missed_writes == 0`):

| Mode | `p50` (ms) | `p95` (ms) | `refr` (ms) | `WW(312)` (ms) | `waitG` (ms) | `VP` (ms / calls) | `VEH` (cnt / ms) | `diff` (ms) | `up` (MB) | `missed` | Status |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---|
| `baseline` | 4.52 | 17.39 | 4.84 | 6.26 | 0.61 | 5.38 / 380 | 380 / 3.30 | 9.75 | 121.5 | 0 | PASS |
| `h1_hot_soft_diff` | **1.83** | **3.76** | **1.98** | 5.10 | 0.41 | **0.00 / 0** | **0 / 0.00** | 7.95 | **14.4** | 0 | PASS |
| `h2_batch_vp_cover` | 3.02 | 7.73 | 2.83 | 4.17 | 0.78 | 2.64 / 255 | 260 / 1.42 | 7.51 | 122.0 | 0 | PASS |
| `h3_once_per_frame_reguard` | 4.25 | 6.40 | 3.77 | 3.72 | 0.57 | 4.13 / 319 | 304 / 1.80 | 8.61 | 64.8 | 0 | PASS |
| `h1_h2_combo` | 2.06 | **3.29** | **1.96** | 5.29 | 0.37 | 0.00 / 0 | 0 / 0.00 | 8.01 | 14.4 | 0 | PASS |
| `h2_h3_combo` | 4.48 | 5.53 | 3.61 | 4.35 | 0.57 | 3.67 / 321 | 323 / 2.12 | 8.08 | 69.1 | 0 | PASS |
| `h1_h2_h3_combo` | 1.78 | 4.24 | 1.91 | 5.39 | 0.31 | 0.00 / 0 | 0 / 0.00 | 7.50 | 14.4 | 0 | PASS |

## Live RTX 5080 Paired A/B Falsification (CRITICAL SCIENTIFIC FINDING)
When `H1` (`VICTORY_HOT_SOFT_DIFF=1`, `500 ms` hot rest + AVX2 `4 KiB` diff via `Shadow::take_hot_diff`) + `H2` (`BATCH_VP_AND_COVER`) were tested in live 3D on RTX 5080 (`v3003_cache_v2`, `--release`):

| Metric | Clean `SIM-008 H2` (`DUE0`) | `SIM-009 H1+H2` (`HOT1=1`) | Delta |
|---|---:|---:|---:|
| `frame_ms` (med / p75) | **`57.0 / 63.6 ms`** | `99.2 / 110.4 ms` | **`+42.2 ms` REGRESSION** |
| `prep_ms` (med / max) | **`41.8 / 47.1 ms`** | `88.7 / 99.8 ms` | **`+46.9 ms` REGRESSION** |
| `refreshes` (med) | **`19.2 ms`** | `63.1 ms` | **`+43.9 ms` REGRESSION** |
| `copies_MB` (med / max) | **`41.0 MB`** | **`354.1 / 435.9 MB`** | **`8.6x` CPU READ EXPLOSION** |
| `card_ms` (med) | `3.0 ms` | **`2.2 ms`** | `-0.8 ms` (GPU upload DID drop!) |

### Root Cause of Twin-vs-Live Divergence (New Proven Law)
1. **Why `H1` regressed live despite cutting `card_ms` (`3.0 -> 2.2 ms`):** Leaving blocks `PAGE_READWRITE` for `500 ms` across all regions caused `copies_MB` scanned on CPU to explode **`8.6x` (`41.0 -> 354.1 MB/frame`)** — every promoted 64 KiB block is re-scanned up to `10x/frame` via `90,000+` SEH-wrapped `copy_mapped` 4 KiB reads into a temp buffer + AVX2 compare against `held` (`~1.4 GB/frame` CPU memory traffic!). Hardware `PAGE_READONLY` guards win **`8.6x` in CPU bytes touched**, which outweighs `VirtualProtect` + VEH cost whenever hundreds of blocks are left open across submissions!
2. **Why `H2` coalescing in `cover_striped` was unsafe:** Arbitrary alias blocks in `to_protect` can span adjacent VM regions with distinct protections (`VirtualProtect` only reports `old` for the first page); `HOT0` suffered a Breakpad crash at `T+6s`.
3. **Action Taken:** Reverted both `H1` and `H2` cleanly back to the verified, zero-crash `SIM-008 H2` (`cb27d05` / `8c2cdcae`, `57.0 ms` med / `41.8 ms` prep) and closed both `VICTORY_HOT_SOFT_DIFF` (`500 ms`) and `VICTORY_DUE_INDEX=1` (`57.0 -> 64.5 ms` live paired A/B regression) as Dead Ends.
