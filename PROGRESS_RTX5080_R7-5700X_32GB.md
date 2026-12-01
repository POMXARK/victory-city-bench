# Optimization Progress Log & Executive Summary — RTX 5080 16 GB + Ryzen 7 5700X + 32 GB DDR4

> **Test Hardware & Environment:**
> - **GPU:** NVIDIA GeForce RTX 5080 16 GB (BIOS ReBAR ON, DirectX 12 Agility SDK `1.614.1`)
> - **CPU:** AMD Ryzen 7 5700X (8C/16T, 32 MB L3)
> - **RAM:** 32 GB DDR4 (dual-channel)
> - **OS:** Windows 11
>
> This log summarizes every completed research stage (`EXP-001` through `EXP-048C`, Theorems `T1`–`T53`) in plain engineering English: what was measured, what worked, what was refuted, and what ships in production (`local-opt-build`).

---

## Executive Summary (Where We Started vs. Where We Are Today)

| Milestone (Production `--release` OOTB, `0` errors) | Opening / First 80s 3D | ALL 3D (`t3d..265s`) | `copies` / `Refr` | Key Architectural Shift |
|---|---:|---:|---:|---|
| **Early Baseline (`EXP-016`–`017`)** | `5.0–7.7 FPS` (`66–455 ms` GPU stalls) | — | — | Diagnosed GPU `BCPACK` compute contention + `BEHIND_PLACED` stalls (`146.8 ms`) |
| **First Clean `--release` (`EXP-020`, `73ab8ba`)** | `11.97 FPS` | — | — | `VICTORY_GPU_BCPACK=0` (`T26`), fixed `VICTORY_PLACED_READS=1` (`T20b/T21`), `T11`, `T17` |
| **Stacked CPU Wins (`EXP-039`, `a88e94e`)** | `16.09 FPS` (`+34.4%`) | `16.01–16.21 FPS` (`66.08 ms`) | `20.34` / `18.57 ms` | `T34` (`WIDE_WATCH`), `T35` (`MERGE_SYNC_EXEC`), `T37` (`TEXTURE_TRUST_GUARD`), `T39–T41`, `T44–T46` |
| **Default Join Parts (`EXP-044`, `7e654af`)** | `15.05 FPS` | `15.44 FPS` (`66.70 ms`) | `21.82` / `20.71 ms` | `VICTORY_JOIN_PARTS=8` built-in default (`T49`: paired A/B `Prep −10.6%`) |
| **Phase 1 Memory Foundation (`EXP-048C`, `4e591de`, CURRENT `main`)** | **`18.14 FPS` (`+51.5%` vs `EXP-020`!)** | **`17.19 FPS` (`59.76 ms`, `+11.3%` vs `EXP-044`!)** | **`16.15` / `15.80 ms` (`−26.0%` / `−23.7%`)** | **`T53`:** 32-bit `185 MiB` reservation moved from `SEC_RESERVE MEM_MAPPED` -> `MEM_PRIVATE \| MEM_WRITE_WATCH` (`VirtualProtect −86.6%`, `VEH −71.3%`, `GUARDS −43.7%`, all 6 hot 32-bit buckets eliminated!) |

---

## Stages 1–5 (`EXP-001` – `EXP-005`): Measuring Bare-Metal Silicon Laws
- Built `victory-city-bench` to measure exact Ryzen 7 5700X + RTX 5080 physical limits instead of guessing:
  1. **Never call `VirtualProtect` concurrently across threads (`T1`):** Windows kernel `MmAddressCreationLock` serializes callers (`2.8×–4.4×` slowdown).
  2. **Never protect before `memcpy` (`T2`):** 16-thread dTLB IPI shootdowns slow the subsequent copy by **`+42%`**. Always copy first, protect after.
  3. **DDR4 worker sweet spot (`EXP-002`):** `6` refresh workers beat `10` on dual-channel DDR4.
  4. **Measured RTX 5080 + PCIe 4.0 x16 bandwidth (`EXP-005`, `T6`):**
     - Local `L1` GDDR7: **`924–4,678 GB/s`**.
     - PCIe 4.0 x16 (`L0 <-> GPU`): **`12.8–24 GB/s`**.
     - CPU reads from ReBAR `D3D12_HEAP_TYPE_GPU_UPLOAD` (`WRITE_COMBINE`): **`4.2–10 MB/s`** — catastrophic for CPU-readable console pools!
  5. **Native architecture ceiling (`EXP-004`):** `OpenExistingHeapFromFileMapping` (`SEC_COMMIT` `L0` Write-Back) + `ExecuteIndirect` hits **`597 FPS`** Indoor / **`142 FPS`** Heavy City (**`4.5×–8.4×`** faster than emulated shadow copies).

## Stage 6 (`EXP-006`): Whole-174MiB `L0` (`VICTORY_PORT_CONSTANTS=1` — Refuted, `T8`)
- Putting the entire `174 MiB` buffer in `L0` saved `-19 ms` CPU, **but** collapsed GPU to **`5.2 FPS`** (`158–160 ms` GPU wall) because `~2.0 GB/f` of GPU skinning hit the `12.8 GB/s` PCIe ceiling (`T8`). **Keep `0`:** heavy GPU skinning must stay in `L1` GDDR7.

## Stages 7–12 (`EXP-007` – `EXP-012`): Zero-Refusal `GetWriteWatch`, `CopyDescriptorsSimple` (`T11`), & Constant Slot Batching (`T17`)
- **`EXP-007`:** `touches_view` pre-filter cut refused `GetWriteWatch` syscalls **`-99.7%`** (`205.8 -> 0.65/f`, `0` errors). Refuted `VICTORY_FILL_TITLE=1` (`+1.75 ms`).
- **`EXP-008`–`010`:** Reverted unsafe lockless `shadPS4`-style `VICTORY_VP_BRIDGE` (`T15`). Shipped `Xenia`-style `CopyDescriptorsSimple` (`T11`, `-26.7%` descriptor time, `7.60 -> 5.57 ms`).
- **`EXP-011`–`012`:** Replaced `~18,800` per-slot D3D12 calls with batched `CopyDescriptors` (`VICTORY_CARD_SLOTS_BATCH=1`, `T17`, `PlanMs -4%..-11.5%`). Uncovered massive `67–233 ms` `BEHIND_PLACED` flight stalls (`T19`).

## Stages 13–20 (`EXP-013` – `EXP-020`): Fixing `VICTORY_PLACED_READS`, Eliminating GPU Stalls (`T26`), & First Clean `--release` (`73ab8ba`)
- **`EXP-013`–`016` (`T20b` / `T21`):** Found and fixed an off-by-one bug in `placed_read_on_cpu()` (`.skip(p + 1)`) plus `fill_to` lock caching (`490×` fewer mutex locks, `9/9` tests PASS). Live paired A/B cut `BEHIND_PLACED` **`-98%`**, flight waits **`-97.3%`** (`146.8 -> 3.9 ms`), and `p90` **`-98.7 ms (-21.5%)`**.
- **`EXP-017`–`018` (`T26`):** GPU timestamp + `nvidia-smi` X-ray caught `VICTORY_GPU_BCPACK=1` starving outdoor rendering (`5–7 FPS`, `66–455 ms` GPU). Setting `VICTORY_GPU_BCPACK=0` restored smooth GPU pacing.
- **`EXP-019` (`T27`):** Refuted `VICTORY_GUARD_HOT=300` (blew up `moves +208%`, `+54.4 ms`).
- **`EXP-020` (`73ab8ba`):** First clean `--release` OOTB baseline verified at **`11.97 FPS`** opening 3D (`0` errors).

## Stages 21–25 (`EXP-021` – `EXP-025`): 32 GB RAM Audit (`T29`) & Complete 14-Metric CPU Frame Anatomy (`T30`–`T33`)
- **`EXP-021`–`022` (`T29`):** Caught `30 GB` RAM regression in `v2026.11.29.02` on 32 GB hosts; pinned production base on clean `v2026.11.27.3` + selective surgical wins.
- **`EXP-023`–`025` (`T30`–`T33`):** Benchmarked refresh batching (`2.07×–2.42×` lab) and reverted `VICTORY_GUARD_BATCH` / `VICTORY_GUARD_BRIDGE` after live A/B showed `T2` `moves +20%`. Built 14-metric submitting-thread X-ray exposing exact millisecond costs of `WW`, `Refr`, `CardB`, `Plan`, `SendL`, and `Under`.

## Stages 26–29 (`EXP-026` – `EXP-029`): Parallel `GetWriteWatch` (`T34`), Merged `card_before` (`T35`), & Texture Guard Trust (`T37`) -> `20+ FPS` Peaks
- **`EXP-026`–`027` (`T34` / `T35` / `T36`):** Lab proved **`4.80×`** parallel `GetWriteWatch` (`VICTORY_WIDE_WATCH=1`) and **`1.61×`** merged WDDM `card_before` submit (`VICTORY_MERGE_SYNC_EXEC=1`). Live paired A/B won **`-5.39 ms (+8.2% FPS, 20.2 FPS peak in diag)`**, `0` errors.
- **`EXP-028` (`T37`):** `VICTORY_TEXTURE_TRUST_GUARD=1` cut texture CPU work **`-38.7%`** (streaming spikes **`-73%..-92%`**) and frame time **`-2.43 ms`**, `0` errors.
- **`EXP-029` (`T38`):** Detached clean standalone repository **`local-opt-build`** (`--release acffb7b` crossing `20+ FPS` outdoor peaks).

## Stages 30–39 (`EXP-030` – `EXP-039`): Deterministic Pad Replay (`padtape`) + 6 Consecutive Stacked CPU Wins (`T39`–`T46`) -> `16.21 FPS` ALL 3D
- **`EXP-030`:** Built deterministic gamepad replay (`bench_orbit.tape`) for reproducible full-stick outdoor camera stress.
- **`EXP-031` (`T39`, `VICTORY_CARD_WIDE_REC`):** Parallel `sync || check` D3D12 recording (`card_before rec -19.5%`, median `-2.02 ms`).
- **`EXP-032` (`T40`, `VICTORY_RANGE_TITLE_WRITE`):** Range-scoped `Batch::title_written_ranges` (`flushes -45%..-59%`, `Step::Placed -81.4%`, `Prep -3.27 ms`).
- **`EXP-033` (`T41`, `VICTORY_DEFERRED_REUSE`):** Bounded in-place `Deferred::reset()` (`mean -2.61 ms / -4.0%`, `median -3.14 ms / -5.0%`, `Prep -3.07 ms`).
- **`EXP-034` (`T42`):** Honestly reverted `VICTORY_GUARD_DEDICATED` (`GUARDS -49.3%`, but 2nd thread-pool barrier cost `Prep +1.68 ms`).
- **`EXP-035` (`T43`):** `--release c543d04` verified `+9.9% FPS` (`-6.6..-8.4 ms`) on matched 80s 3D.
- **`EXP-036` (`T44`, `VICTORY_WATCH_UNIFIED`):** Single-pass `ask_once_unified` (`WW -14.9%..-26.1%`, `Prep -3.22 ms`, median `58.81 ms` in `diag`).
- **`EXP-037` (`T45`, `VICTORY_CARD_STEPS_WIDE`):** Parallel `list+record || constant_slots_batch` (`Prep -3.30 ms`, `mean -3.01 ms`).
- **`EXP-038` (`T46`, `VICTORY_CARD_PLAN_FAST`):** Fixed re-entrant `Deferred` mutex deadlock (`cached_list = None`) and skipped `22k+/f` `Step::Refresh` pushes in `does_of()` (`chosen -29.1%`, `plan_card -9.4%`, median `-1.78 ms`).
- **`EXP-039` (`a88e94e`):** Production `--release` OOTB verified **`16.21 FPS` ALL 3D**, **`16.09 FPS` first 80s 3D (`+34.4%` vs `EXP-020`)**, `0` errors.

## Stages 40–45 (`EXP-040` – `EXP-045`): Config Audit (`T47`–`T50`), `VICTORY_JOIN_PARTS=8` Default (`T49`), & Hard Moratorium on Flag Sweeping
- **`EXP-040` (`T47`):** Refuted `VICTORY_TEXTURE_ROOM_PERCENT=85` (`TPASS` slot-scan bloat dropped ALL 3D `-3.9%`; keep `70%`).
- **`EXP-042` (`T48`):** Honestly reverted `SEND_OWN_WIDE` (`-0.02 ms` neutral) and `DUE_SELECT` (`Prep +1.93 ms` regression).
- **`EXP-041` / `043` / `044` (`T49`, `7e654af`):** Strict 4/4 paired A/B proved `VICTORY_JOIN_PARTS=8` (`Prep 44.63 -> 39.88 ms`, `-10.6%`, `Refr -15.0%`, frame `-2.05 ms`). Promoted to built-in binary default (`9/9` tests PASS).
- **`EXP-045` (`T50`):** Refuted `VICTORY_GUARD_HOT=150` (`+23.63 ms / +35.8%`). Enacted a **hard moratorium on tuning existing `VICTORY_*` flags** — all further work targets root-cause architectural replacement of `VirtualProtect + VEH + memcpy`.

## Stages 46–47 (`EXP-046` – `EXP-047B`, `T51`–`T52`): First-Principles Lab Proof of `OpenExistingHeapFromAddress1` & Hot-Ring Topology
- **`EXP-046` (`T51`, `victory-city-bench --exp046`, `24 MiB`, `14` subs/f, `bg=14`, `missed_writes == 0`):**
  - **Direct `L0` Alias** (`2nd MapViewOfFile` + `ID3D12Device13::OpenExistingHeapFromAddress1`): Light `24 MB` CPU **`8.71 -> 1.41 ms` (`6.18×`)**, GPU **`0.14 ms`** (resident in 64 MiB RTX 5080 L2!), `0` VP/VEH/memcpy.
  - **Zero-Copy `L0` Alias DMA -> `L1` GDDR7:** Heavy `2 GB/f` skinning CPU **`14.43 -> 1.54 ms` (`9.37×`)**, GPU **`1.29 ms`** (`4.56×` faster GPU than direct `L0`).
  - **ReBAR `GPU_UPLOAD` (`WC`):** **Refuted** at **`733.8–774.9 ms`** (`4.2 MB/s` CPU read cliff).
- **`EXP-047B` (`T52`):** Whole-buffer filter (`len <= 32 MiB`, `< 4 GiB`) matched `0 MB`, proving all 6 hot `4 MiB` guarded buckets (`701` `VP/f`, `56.8 ms` VP, `77.9 ms` `GUARDS`, `436` VEH/f) live inside the single **`185 MiB` 32-bit reservation** (`10+1 MiB` descriptor heaps + first `27 MiB` of the single `174 MiB` buffer). Installed Principle IV (`LAB_STATE.md` + `docs/COMMUNITY_UPDATES.md`).

## Stage 48 (`EXP-048` / `EXP-048B` / `EXP-048C`, `T53` — PROMOTED TO `local-opt-build:main` @ `4e591de`): Breaking the `VirtualProtect + VEH` Foundation Wall
- **Isolated `174 MiB` Lab Proof (`EXP-048`, `victory-city-bench --exp048`, `24 MiB` hot + `2.0 GB/f` L1 skinning, `14` subs/f, `bg=14`, `missed_writes == 0`):**
  - **Hardware Probe `P1`:** Proved **`ID3D12Device13::OpenExistingHeapFromAddress1` succeeds directly on `MEM_PRIVATE | MEM_WRITE_WATCH`**, AND **`GetWriteWatch(WRITE_WATCH_FLAG_RESET)` retains `64/64` (`100%`) write detection** while the `L0` heap is live!
  - **`M2` Combo (`MEM_WRITE_WATCH` + `L0` Alias DMA `-> L1`):** **`16.12 -> 5.96 ms` (`2.70×` faster)**, `0` VP, `0` VEH, **`0.00 ms` `memcpy`**, `1.31 ms` GPU.
  - **`M3` WriteWatch (`MEM_WRITE_WATCH` + staging `-> L1`):** **`16.12 -> 6.59 ms` (`2.45×` faster)**, `0` VP, `0` VEH, `0.29 ms` GPU.
  - **`M4` Unguarded GPU Compute Diff (`24 MiB` `L0` CS `-> L1`):** **Refuted** at **`32.51 ms`** (`27.56 ms` GPU PCIe wall over `336 MiB/f` reads).
- **Live Phase 1 Foundation (`EXP-048B` `diag` + `EXP-048C` `--release` OOTB, `xmem.rs` @ `4e591de`, `24/24` `xmem` unit tests PASS, `0` errors):**
  - Backed the un-aliased `185 MiB` 32-bit graphics reservation (`10+1+27+47+100 MiB`) with **`MEM_PRIVATE | MEM_WRITE_WATCH`** instead of `SEC_RESERVE MEM_MAPPED`:
    - **`VirtualProtect` (`changing protections`):** **`56.77 -> 7.62 ms/f` (`−86.6%`)**; all 6 hot 32-bit guarded buckets **`6 -> 0` (`0.00 ms`)**!
    - **`VEH` guard faults:** **`436 -> 125/f` (`−71.3%`)**; **`GUARDS` mutex wait:** **`77.86 -> 43.81 ms/f` (`−43.7%`)**!
    - **Production `--release` OOTB ALL 3D (`n=41`):** **`17.19 FPS`** (**`+11.3%`** vs `EXP-044` `15.44`, **`+7.4%`** vs `EXP-039` `16.01`), **`59.76 ms`** mean (`-6.94 ms`, first time `< 60 ms`!), `copies 16.15 ms` (`-26.0%`), `Refr 15.80 ms` (`-23.7%`).
    - **First 80s 3D (`n=16`):** **`18.14 FPS`** (`57.33 ms`, median `17.85 FPS` — **`+51.5%`** vs `EXP-020` `11.97 FPS`!).
    - **3D Plateau `186–245s` (`5,204` draws/f):** `Refr 13.97 ms` (`-28.2%`), `Prep 50.77 ms`, peak `18.8 FPS`.
- **Next (`EXP-049`, Phase 2):** Direct `L0` Alias (`OpenExistingHeapFromAddress1`) for `<= 32 MiB` `MEM_PRIVATE` read-only windows + safe `settle_for_fence()` on `title_memory_freeing`, and zero-copy `Card::staging` to cut the remaining `16.15 ms` `copies` & `7.71 ms` `WW` while the RTX 5080 is still `45–55%` idle.

## Stage 49 (`EXP-049`, `T54` — HONESTLY REFUTED & REVERTED): Direct `L0` Alias on `LOOSE` `MEM_PRIVATE` Windows
- Tested `VICTORY_INPLACE_WINDOWS=1` (`<= 32 MiB` `MEM_PRIVATE` loose windows via `OpenExistingHeapFromAddress1` + `settle_for_fence()` in `title_memory_freeing`, `8/8` `inplace` tests PASS, `0` crashes):
  - Placed **`76` windows (`356 MiB`)** directly in `L0`.
  - **CPU won big:** `Prep 56.50 -> 47.87 ms` (`-8.63 ms`), `WW -36%`, `Refr -38%`, `copies -41%`, `CardB -46%`, `GUARDS -44%`.
  - **GPU & visual integrity failed (`T54`):** GPU time exploded **`1.32 -> 45.02 ms`** (`49% -> 95%` busy, `wait_card 43.43 ms`, **`16.92 -> 9.01 FPS`**) AND caused periodic image flicker & disappearing meshes!
  - **Root Cause (`T54`):** Those `76` `LOOSE` windows (`356 MiB` = `5.6×` RTX 5080's `64 MiB` L2!) hold heavy vertex/index geometry that overflowed L2 over PCIe (`T8` recurrence), while direct `L0` reads under 2-frame `VICTORY_RELAY` lacked per-submission snapshot isolation (CPU overwrote frame `N+1` while GPU was still reading frame `N`!).
  - **Action:** Cleanly reverted all 3 files (`inplace.rs`, `shadow.rs`, `watch.rs`) back to verified Phase 1 (`4e591de` / `1c5bf41`: `17.19–18.14 FPS`, `0` flicker, `0` errors).
  - **Next (`EXP-050`):** Keep 100% of shader geometry reads in **`L1` GDDR7 (`1.3 ms` GPU)** and target pure CPU-side / `L0 -> L1` DMA wins (`heap_pass` `18–20.5 ms` slot scan + `20–23 ms` textures, OR zero-copy `L0` Alias DMA `-> L1` GDDR7 preserving per-submission snapshots).
