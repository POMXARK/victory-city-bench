# EXP-025: Live 14-Metric CPU X-Ray + Paired A/B of Pure `VICTORY_GUARD_BRIDGE` (`gap <= 8`)

- **Date:** 2026-11-29
- **Platform:** NVIDIA GeForce RTX 5080 (16 GiB GDDR7) + AMD Ryzen 7 5700X (8C/16T) + 32 GiB DDR4
- **Build:** `diag` (`feat/v277-diag-opt` + 14 zero-overhead `CPU_XRAY` nanosecond counters + `VICTORY_AB=10,VICTORY_GUARD_BRIDGE`, `0` errors, `31,418` lines, `27` phases)

## 1. Paired A/B Verdict: Pure `VICTORY_GUARD_BRIDGE` (`gap <= 8` inside `guard()`) — **REVERT (`T33`)**

| Metric (`steady >= 3.5k draws`, `8` OFF vs `6` ON) | OFF | ON | Delta | % |
| :--- | ---: | ---: | ---: | ---: |
| **Frame Mean (ms)** | `71.46` | `73.17` | **`+1.70 ms`** | `+2.4%` |
| **Frame Median (ms)** | `69.53` | `70.68` | `+1.16 ms` | `+1.7%` |
| **Frame p90 (ms)** | `90.04` | `93.20` | `+3.16 ms` | `+3.5%` |
| **Submitting `Prep` (ms)** | `64.95` | `66.55` | `+1.60 ms` | `+2.5%` |
| **All-Thr `VP` (ms)** | `46.80` | `51.56` | **`+4.75 ms`** | `+10.2%` |
| **Guest Unlocked Faults (`flt_ms`)** | `34.97` | `40.17` | **`+5.20 ms`** | `+14.9%` |
| **`RO` Blocks Touched** | `646` | `810` | `+164` | `+25.4%` |

- **Root Cause (re-confirms `T13` from `EXP-008` live!):** Bridging `gap <= 8` clean blocks inside per-span `guard()` touches `+25.4%` more 4 KiB PTEs inside Windows `MiProtectVirtualMemory`, lengthening `MmWorkingSetLock` contention with concurrent guest `open_unlocked` faults (`flt_ms +14.9%`). **REVERT `protect_bridged` (`0` complexity kept)!**

## 2. Exact 14-Metric `CPU X-Ray` of the `65.64 ms` Submitting Thread (`T33`)

| Rank | Exact Sub-Stage | Steady Outdoor Avg (ms/f) | Heavy `P20` (`13 FPS`) | Fast `P26` (`20 FPS`) | Share of `65.6 ms` | Key Engineering Insight |
|---:|---|---:|---:|---:|---:|---|
| **1** | **`refresh_front -> front_wide`** | **`18.97 ms`** | `21.92 ms` | `11.26 ms` | **`28.9%`** | **ONE `wide_each_scoped` call (textures `due` + buffer spans)!** `P20` vs `P26` (`+10.7 ms`) tracks `81 -> 2` `VirtualQuery` hole checks, `120 -> 5` self-opened blocks, `111 -> 11 ms` `GUARDS` wait, and `20.5 -> 8.5 ms` texture refreshes! |
| **2** | **`list.run_deferred`** *(incl. `flush_all 3.81`, `tex_alone 1.66` -> **`~7.7 ms` pure loop + `Step::Copy` + `225` single `update`s**)* | **`13.19 ms`** | `12.63 ms` | `11.04 ms` | **`20.1%`** | `flush_all` is ONLY `3.81 ms`! Pure `run_deferred` + `Step::Copy` (`send_copied`, `watch::wrote`) is **`~7.7 ms/f`**! |
| **3** | **`GetWriteWatch` (`ask_once`)** | **`9.51 ms`** (`ask_ahead 6.11` + `ask_rest 2.59` + `find 0.81`) | `8.1 ms` | `5.0 ms` | **`14.5%`** | `332` sequential `GetWriteWatch` syscalls over `1,287 MB` on `1` thread (with `VICTORY_AHEAD_GAP_KB=512`!). |
| **4** | **`card_before` (`9.57 ms`)** | `send_take 3.27` + **`sync_rec 2.23`** + **`check_rec 1.80`** + **`sync_exec 0.92`** + `card_dirty 0.64` + `card_lock 0.16` | `8.7 ms` | `9.3 ms` | **`14.6%`** | **`sync_rec (2.23) + check_rec (1.80) + sync_exec (0.92) = 4.95 ms`** of D3D12 recording + **`16` extra WDDM `ExecuteCommandLists` calls** (`sync_exec = 0.92 ms`)! |
| **5** | **`card_steps` (`Plan`)** | `~3.1 ms` | `3.1–6.3 ms` | `3.1 ms` | `4.7%` | Constant-buffer card steps |
| **6** | **`sending lists`** | `~2.2 ms` | `1.9 ms` | `2.2 ms` | `3.4%` | Main `ExecuteCommandLists` |
| **7** | **`fill` (`batch.fill`)** | **`1.29 ms`** | `1.00 ms` | `1.57 ms` | `2.0%` | `copy_mapped` fills |
| **8** | **`front_setup`** | **`1.22 ms`** | `1.59 ms` | `1.06 ms` | `1.9%` | `copy_spans` + `front_spans` |

## 3. High-ROI Targets Unlocked by `EXP-025` CPU X-Ray
1. **`GetWriteWatch` (`9.51 ms` -> `ask_ahead 6.11` + `ask_rest 2.59`):** Test on silicon (`EXP-026`) whether (a) `GetWriteWatch` scales across 4–6 threads on Ryzen 7 5700X (unlike `VirtualProtect` `T1`), and (b) `VICTORY_AHEAD_GAP_KB` (`512` vs `8192` vs `32768`) cuts `332` syscalls to `~20–40`!
2. **`card_before` (`4.95 ms` = `sync_rec 2.23` + `check_rec 1.80` + `sync_exec 0.92`):**
   - Eliminate `16` separate `self.queue.ExecuteCommandLists(&[sync])` WDDM submits (`sync_exec = 0.92 ms` -> `0.00 ms` by prepending `sync` to `lists` in the single `ExecuteCommandLists`!).
   - Run `check` list recording (`check_rec = 1.80 ms`) in parallel or eliminate per-submit overhead!
3. **`front_wide` (`18.97 ms`):** Dissect why `P20` spent `81` `VirtualQuery` hole checks + `111 ms` `GUARDS` wait + `20.5 ms` textures vs `P26`'s `2` hole checks + `11 ms` `GUARDS` wait + `8.5 ms` textures (and whether `refresh_front`'s `due` textures + `descriptor::heap_sync` can overlap cleanly without `GUARDS` convoy!).
