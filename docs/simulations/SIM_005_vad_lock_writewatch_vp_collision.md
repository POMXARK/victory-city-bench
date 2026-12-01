# SIM-005: Kernel VAD Lock (`GetWriteWatch` + `VirtualProtect`) Collision, Global `GUARDS` Mutex Convoy & Synchronous `texture::digest` Tail

- **Slug:** `vad_lock_writewatch_vp_collision`
- **Source:** [`src/sim_005_vad_lock_writewatch_vp_collision.rs`](../../src/sim_005_vad_lock_writewatch_vp_collision.rs)
- **CLI:** `victory-city-bench.exe --sim vad_lock_writewatch_vp_collision [--broken | --fixed] [--json-out sim005_rtx5080.json]`
- **Hardware Verified:** AMD Ryzen 7 5700X (8C/16T) + NVIDIA RTX 5080 16 GB + Windows 11
- **Raw Artifact:** [`sim005_rtx5080.json`](./sim005_rtx5080.json)

---

## 1. Anonymized Telemetry Origin

After resolving `SIM-001` (RT-OFF emissive collapse), `SIM-003` (bindless `TextureQueue` starvation), and `SIM-002` Phase 1 (`VICTORY_SUBMIT_SPLIT=1` + Agility 614 ReBAR `VICTORY_WC_BAR=1`), live 3D `--release` telemetry on Ryzen 7 5700X + RTX 5080 showed GPU frame time at **`12.8 ms`** (`76%` idle) while the submitting CPU thread sat at **`71.8 ms`**, dominated by a **`39.6 ms` (`55.2%`)** wall:

- **`GetWriteWatch` (`asking the write watch`):** `13.4 ms` submit (`54.5–83.8 ms` all-threads) across **`264` kernel calls scanning `4,374 MB` (`1,119,744` 4 KiB pages)** per frame, while only **`3,181` pages (`12.4 MB` = `0.28%`)** were actually written.
- **`MEM_MAPPED` View Guards (`refreshes = 26.2 ms`):** `405` 64 KiB blocks re-protected via `VirtualProtect(PAGE_READONLY)` (`35.3–49.1 ms` kernel time when colliding on `EPROCESS.AddressCreationLock`) while holding a single global `GUARDS: Mutex` across `6` `front_wide` workers + background texture threads -> **`114.3–382.2 ms`** cumulative lock wait.
- **Synchronous `texture::digest` (`21.5 ms` all-threads):** `#1` Rust hotspot in ETW (`1.14%` total CPU samples; `ntoskrnl.exe + ntdll.dll = 21.85%`), caused by `HASH_EVERY = 8` blind re-hashing of clean guarded textures (`~18–21 MB/f`) inside `front_wide` barriers.

---

## 2. Physics & Root Cause

1. **Cold `MEM_WRITE_WATCH` Over-Scanning (`16` reservations × `16` submissions = `256` calls / `4,096 MiB`):** Static/cold `MEM_WRITE_WATCH` reservations read by shaders in every submission are walked by `GetWriteWatch(WRITE_WATCH_FLAG_RESET)` `16×/frame` despite having `0` dirty pages, colliding with concurrent `VirtualProtect(PAGE_READONLY)` on Windows' `EPROCESS.AddressCreationLock`.
2. **Global `GUARDS` Mutex Convoy:** Holding a single `Mutex<Guards>` across `VirtualProtect(PAGE_READONLY)` serializes both clean checks (`~4,800` spans/f) and disjoint dirty ranges across `6` `front_wide` workers behind every cross-core x86-64 IPI dTLB shootdown.
3. **Blind `HASH_EVERY = 8` Texture Digests:** Re-hashing clean `MEM_MAPPED` textures whose guard bits never faulted burns `~6×` excess memory bandwidth inside the synchronous `front_wide` barrier.

---

## 3. Simulation Topology (`--broken` vs `--fixed`)

- **Real Win32 Primitives:** `16` × `16 MiB` `MEM_PRIVATE | MEM_WRITE_WATCH` reservations (`4` hot = `3,200` dirty 4 KiB pages/f + `12` cold/static = `192 MiB`), `256 MiB` `MEM_MAPPED` view (`4,096` × `64 KiB` blocks + `1,024` guarded `128 KiB` textures), real `AddVectoredExceptionHandler` (`STATUS_ACCESS_VIOLATION` -> `VirtualProtect(PAGE_READWRITE)`), `6` persistent workers + `8` background contention threads, `16` submissions/frame × `20` measured frames (+ `4` warmup).
- **Mid-Frame Correctness Stress Test:** Every 6th frame on submission `7`, the guest injects a mid-frame write into a cold-promoted `PAGE_READONLY` reservation to verify hardware VEH wake-up (`missed_ww_writes == 0`, `missed_view_writes == 0`, `missed_tex_writes == 0`).
- **`--broken`:** Queries all `16` reservations every submission (`256` calls, `4,096 MiB/f`) concurrently with a background `VirtualProtect(RO)` thread; all `6` workers contend on one global `GUARDS` mutex across `VirtualProtect(RO)`; runs `HASH_EVERY = 8` blind `texture_digest` (`18.3 MB/f`).
- **`--fixed` (Zero `GUARD_HOT`, 100% `T1`/`T2`/`T15`/`T34`/`T37` Compliant):**
  1. **Cold-Reservation Hardware `PAGE_READONLY` Tiering + Parallel Active `GetWriteWatch` (`T34`):** Quiet `MEM_WRITE_WATCH` reservations (`0` writes for `>= 2` frames) are protected `PAGE_READONLY` once (`0` `GetWriteWatch` calls/f thereafter; instant VEH wake-up on any mid-frame write), while active hot reservations keep parallel `GetWriteWatch`.
  2. **Zero-Convoy Single-Thread Sorted `VirtualProtect(RO)` + Lock-Free Clean Bitset + Zero-Barrier Inline Copy (`T1`, `T2`, `T15`):** Lock-free `AtomicBits` filters `4,800` clean spans/f (`0` mutexes); the submitting thread runs sorted contiguous `VirtualProtect(RO)` with `SeqCst` `OPENING` post-check (`0.00 ms` `GUARDS` lock wait) and copies small submissions (`<= 48` blocks) inline on the already-warm core to avoid `Barrier(7)` wakeup preemption and cross-core `T2` dTLB misses.
  3. **Guard-Trusted Texture Refresh (`T37`):** Clean guarded textures skip `HASH_EVERY = 8` blind hashing; only dirty textures (`3.0 MB/f`) are digested.

---

## 4. Measured Hardware Proof (Ryzen 7 5700X, `sim005_rtx5080.json`)

| Metric (per frame, 20 measured frames) | `--broken` | `--fixed` | Delta / Speedup |
|---|---:|---:|---:|
| **`GUARDS` lock wait (all threads)** | `14.01 ms` | **`0.00 ms`** | **`∞×` (`1,401×` floor)** |
| **`GetWriteWatch` calls / scanned MB** | `256.0` / `4,096.0 MB` | **`70.2` / `1,122.4 MB`** | **`-72.6%` calls & MB** |
| **`GetWriteWatch` submit wall-clock** | `1.88 ms` | **`1.17 ms`** | **`1.61×` faster** |
| **`texture::digest` time / MB (all threads)** | `1.99 ms` / `18.3 MB` | **`0.32 ms` / `3.0 MB`** | **`6.22×` faster (`-83.6%` MB)** |
| **`memcpy` time (all threads)** | `1.35 ms` | **`1.23 ms`** | **`1.10×` faster** |
| **`front_wide` submit wall-clock** | `4.31 ms` | **`3.15 ms`** | **`1.37×` faster (`-26.9%`)** |
| **Emulator work (`WW + front_wide`)** | `6.19 ms` | **`4.32 ms`** | **`1.43×` faster (`-30.2%`)** |
| **Total frame `p90` (incl. `~4.6 ms` fixed guest writes)** | `11.33 ms` | **`9.65 ms`** | **`-14.8%`** |
| **Mid-frame cold-res VEH wakeups** | `0` | **`3 / 3` caught** | **Hardware MMU safe** |
| **Bit-exactness (`missed_ww / view / tex`)** | `0 / 0 / 0` | **`0 / 0 / 0`** | **`PASS`** |

### Three Silicon Traps Caught & Refuted Inside `SIM-005` (Before Production Port)
1. **Per-Block `vp_serial_lock` Convoy Relocation:** Moving `VirtualProtect(RO)` out of `GUARDS` into a dedicated `Mutex<()>` while `6` workers still call it per block merely moves the convoy (`14.09 -> 12.08 ms` wait). Only single-producer `VP(RO)` collapses wait to `0.00 ms`.
2. **Oversubscribed Consumer `spin_loop()` Starvation:** Spinning `5` consumer threads on `std::hint::spin_loop()` under `8` background contention threads preempted the `VP(RO)` producer and regressed `p90` (`11.03 -> 18.92 ms`).
3. **Serializing `4` Hot `GetWriteWatch` Reservations (`T34`) & Cold-Worker `T2` dTLB Penalty:** Serializing `4` hot `GetWriteWatch` calls regressed `1.17 -> 2.32 ms` (`1.98×` slower), and waking `6` cold workers for `1.6 MiB` `memcpy` right after Thread 0's `VP(RO)` burst regressed `copy` `1.35 -> 4.41 ms` (`3.27×`, `T2`). Parallel `GetWriteWatch` on hot reservations + zero-barrier inline copy on the warm submitting core resolved both cleanly.
