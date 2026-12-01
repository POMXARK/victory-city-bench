# SIM-008 — `GUARDS` Mutex Convoy & Out-of-`GUARDS` 64-Stripe `VP_STRIPE` (`H1` / `H2` / `H3`)

## Problem Statement
On an 8-core / 16-thread CPU (AMD Ryzen 7 5700X) with 6 `front_wide` refresh workers + concurrent title writers / VEH faults + `GetWriteWatch` scans, `crates/victory-gpu/src/watch.rs` previously held the single global `GUARDS` mutex across kernel syscalls (`VirtualProtect(PAGE_READONLY)`, `VirtualQuery`, and `elsewhere_in` alias scans) inside `guard()` and `cover()`.

Live `diag` profiling showed that even though actual shadow `memcpy` (~51 MB/frame) costs only ~2.5–3 ms, `refreshes` consumed **21.9–33.2 ms** while worker threads accumulated ~209 ms/frame waiting on the global `GUARDS` mutex and serialized `EPROCESS.AddressCreationLock` transitions.

## Competing Hypotheses Tested in Digital Twin (`src/sim_008_guards_convoy_h1_h2_h3.rs`)
Real Win32 primitives: dual-view `128 MiB` `CreateFileMappingW` + `MapViewOfFile` (primary + alias) + `128 MiB` concurrent `GetWriteWatch` + 6 refresh workers + 2 VEH writers, with strict quiesced byte verification (`missed_writes == 0` required to pass):

- **`H1` (`h1_lockfree_pub`):** Lock-free dirty-publication ring buffer decoupling `GUARDS` from `PUB`.
- **`H2` (`h2_sharded_guards`):** Move `VirtualProtect(PAGE_READONLY)`, `VirtualQuery`, `soft_runs`, and alias `elsewhere_in` **outside `GUARDS`** under 64 address-striped 4 MiB locks (`VP_STRIPE[64]`, acquired in ascending index order strictly outside `GUARDS` -> 2-level deadlock-free lock hierarchy).
- **`H3` (`h3_coalesce_cover_keep_drop`):** Coalesce adjacent `cover()` alias spans while preserving `drop(g)` yields.

## Digital Twin Results on Ryzen 7 5700X (`docs/simulations/sim008_rtx5080.json`)

| Mode | `frame_p50` (ms) | `frame_p95` (ms) | `refresh_wall` (ms) | `WW` (ms/f) | `guards_wait` (ms) | `vp_calls/f` | `missed_writes` | Status |
|---|---:|---:|---:|---:|---:|---:|---:|---|
| `baseline` | 13.38 | 21.43 | 11.31 | 2.81 | 32.04 | 655.1 | 0 | PASS |
| `h1_lockfree_pub` | 13.45 | 16.00 | 11.69 | 2.04 | 26.13 | 733.9 | 0 | PASS |
| **`h2_sharded_guards` (WINNER)** | **10.92 (-18.4%)** | **13.40 (-37.5%)** | **8.92 (-21.1%)** | **1.90 (-32.4%)** | **0.02 (1,602x)** | 593.7 | **0** | **PASS** |
| `h3_coalesce_cover_keep_drop` | 12.69 | 23.45 | 11.33 | 2.29 | 28.31 | 389.7 | 0 | PASS |
| `h1_h2_combo` | 11.34 | 16.19 | 9.46 | 2.11 | 0.01 | 601.5 | 0 | PASS |
| `h1_h3_combo` | 11.95 | 22.36 | 10.50 | 2.08 | 22.28 | 387.9 | 0 | PASS |
| `h1_h2_h3_combo` | 11.22 | 13.47 | 9.13 | 2.06 | 0.01 | 361.7 | 0 | PASS |

**Decision:** Pure **`H2`** (`h2_sharded_guards`) delivered the lowest `p50`, `p95`, `refresh_wall`, and `WW` with a **1,602x** drop in `GUARDS` wait (`32.04 -> 0.02 ms`) and `missed_writes == 0`. Adding `H1` or `H3` on top of `H2` added overhead with zero benefit.

## Production Implementation (`crates/victory-gpu/src/watch.rs`, `VICTORY_GUARD_SHARDED=1`)
- **2-level deadlock-free lock order:** `VP_STRIPE[64]` (`4 MiB` per stripe, ascending index order) is ALWAYS acquired outside `GUARDS` (`GuardsWithVp` drops `g` first, `_vp` second).
- **`protect_here_striped` & `cover_striped`:** Execute `soft_runs`, `VirtualProtect(PAGE_READONLY)`, `VirtualQuery`, and `elsewhere_in` outside `GUARDS` while holding only the target stripe(s).
- **Concurrency invariants verified by 71/71 `watch::` unit tests (`0 failed`):**
  1. `settle()` unconditionally clears `PROTECTED` for opened blocks, and `protect_here_striped` snapshots `prev_open = g.opened.get(&block)` before releasing `GUARDS` and verifies `cur_open == prev_open` before committing `g.protected` (closes unlocked-VEH race).
  2. `g.clean` is set ONLY in `cover_striped`'s final `GUARDS` pass after verifying all resting aliases are covered (closes inter-asker resting-alias race).

## Live Paired A/B on RTX 5080 + Ryzen 7 5700X (Same `--release` Binary, Same Warm `v3003_cache_v2`, 45s 3D Each)

| Metric | `VICTORY_GUARD_SHARDED=0` | `VICTORY_GUARD_SHARDED=1` | Delta |
|---|---:|---:|---:|
| `frame_med` (median) | `76.3 ms` | **`58.7 ms`** | **`-17.6 ms (-23.1%)`** |
| `frame_med` (`p75`) | `95.8 ms` | **`64.0 ms`** | **`-31.8 ms (-33.2%)`** |
| `frame_med` (`min / p25`) | `43.9 / 63.3 ms` | **`41.7 / 52.3 ms`** | `-2.2 / -11.0 ms` |
| `prep` (median) | `69.3 ms` | **`49.6 ms`** | **`-19.7 ms (-28.4%)`** |
| `prep` (`min / max`) | `39.9 / 163.4 ms` | **`31.1 / 94.4 ms`** | **`-8.8 / -69.0 ms`** |
| `refreshes` (median, min–max) | `33.2 ms` (`12.0–52.2`) | **`19.4 ms`** (`max 34.7`) | **`-13.8 ms (-41.6%)`** |
| `WW` (median) | `14.3 ms` | **`7.8 ms`** | **`-6.5 ms (-45.5%)`** |
| `card` (median) | `2.3 ms` | `3.0 ms` | `+0.7 ms` |
| Heavy Cafe (`3,331–4,035 draws`) | — | **`18–19 FPS` (`53.7–56.7 ms`)** | Clean visuals |
| Light / Mid (`1,109–1,477 draws`) | — | **`22–23 FPS` (`44.3–45.7 ms`)** | Clean visuals |
