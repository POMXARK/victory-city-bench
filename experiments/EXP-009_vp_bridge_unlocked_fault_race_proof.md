# EXP-009 — Live 4-Minute Test of `VICTORY_VP_BRIDGE` (`G=2`) + `prebuilt_null_view` (`T11`) -> Formal Proof of Unlocked-Fault Bridge Race (`T15`)

- **ID:** `EXP-009`
- **Date (UTC):** `2026-11-29`
- **Hardware:** NVIDIA GeForce RTX 5080 16 GB + AMD Ryzen 7 5700X (8C/16T)
- **Apparatus:** `D3D12-host-runtime` `diag` (`R47` + `watch.rs` `VICTORY_VP_BRIDGE` `G=2` + `descriptor/host.rs` `prebuilt_null_view()` `CopyDescriptorsSimple`), `VICTORY_AB=10,VICTORY_VP_BRIDGE`.

---

## 1. Observed Failure & Forensic Dissection (`Rule 0A: Dead-End Dissection`)

- During Phase 15 (`VICTORY_VP_BRIDGE=1`, `1,839` draws/f) and immediately entering Phase 16 (`15:54:58Z`), the title triggered a **`BacktraceBreakpad` guest crash** (`41.8 MB` minidump, `0` Rust panics, `0` D3D12 errors).
- **Root-Cause Concurrency Proof (`T15` — Why `shadPS4` Gap-Bridging Fails Under `VICTORY_FAULT_UNLOCKED=1`):**
  1. In `VIctory`, `VICTORY_FAULT_UNLOCKED=1` allows guest threads faulting on a `PAGE_READONLY` block `b` to call `open_unlocked(b)` (`VirtualProtect(b, PAGE_READWRITE)`) **without acquiring the `GUARDS` mutex**.
  2. When `VICTORY_VP_BRIDGE=1` bridged across an intermediate block `b` that appeared `g.protected && g.clean && !unsettled(b)` under `GUARDS`:
     - Between the check and `VirtualProtect(from..to, PAGE_READONLY)`, a concurrent guest thread can fault on `b` and execute `open_unlocked(b)` (`PAGE_READWRITE`).
     - `protect_here(from, to)` then immediately re-arms `b` back to `PAGE_READONLY` **and** re-inserts `b` into `g.clean` (`note(g, from, to)`), racing with the in-flight guest write / `OPENING` state -> torn fault / corrupted guest memory -> `BacktraceBreakpad` crash!
  3. **Cross-Check Against `shadPS4` (`docs/references/emulators/shadps4/page_manager.cpp:157, 222`):**
     - Why does `shadPS4`'s `potential_pages` gap-bridging NEVER crash? **Because `shadPS4` locks `locks[page]` for EVERY page (including bridged intermediate pages!) during BOTH `UpdatePageWatchers` AND fault handling!**
     - Without mutual exclusion on the bridged intermediate page against fault handlers, gap-bridging `VirtualProtect` across already-protected pages is **mathematically unsound**.

---

## 2. Secondary Observation (`T11` `prebuilt_null_view`)

- `descriptor/host.rs` `prebuilt_null_view()` (`CopyDescriptorsSimple(1)` from a 1-slot non-shader-visible CPU heap) ran cleanly with `0` D3D12 errors and lowered warmup `descriptor records: making` from `7.92 ms` (`EXP-007`) to `4.72 ms` (`EXP-009`), but requires its own clean isolated 4-minute steady-plateau verification with `VICTORY_VP_BRIDGE` removed.

---

## 3. Verdicts

1. **`VICTORY_VP_BRIDGE` (`G=2` under `VICTORY_FAULT_UNLOCKED=1`): `DEAD_END_CONCURRENCY_RACE (REVERTED)`** — Registered permanently as **Theorem `T15`** in [`docs/THEOREMS_AND_LAWS.md`](../docs/THEOREMS_AND_LAWS.md). Never bridge `VirtualProtect` across already-`RO` blocks while fault handlers run unlocked!
2. **`prebuilt_null_view` (`T11`): `ISOLATE_AND_VERIFY`** — Keep only `descriptor/host.rs` on top of clean `R47` (`watch.rs` reverted!).
