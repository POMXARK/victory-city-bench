# EXP-022 — Warm-Cache Retry of `v2026.11.29.02` + `feat/v2902-opt` (`VICTORY_SCREEN_WAIT_MS=0`): Caught `E_INVALIDARG (0x80070057)` Pipeline Library Mismatch + `30 GB` Commit `DEVICE_REMOVED` (`T29`)

- **Date:** 2026-11-29
- **Host Silicon:** NVIDIA GeForce RTX 5080 16 GB (BIOS ReBAR ON, Agility SDK `1.614.1`) + AMD Ryzen 7 5700X (8C/16T, 32 GB DDR4), Windows 11.
- **Build:** `feat/v2902-opt` (`a8a1be9`, `--release`, `15.7 MB`) with `VICTORY_SCREEN_WAIT_MS=0`.

---

## 1. Silicon Verdict — `v2026.11.29.02` Fails on 32 GB PC With Stale `v277` Pipeline Library (`DXGI_ERROR_DEVICE_HUNG` at `T=76 s`)

| Metric | `EXP-020` (`feat/v277-diag-opt` `73ab8ba`, `--release`) | `EXP-021` (`v2902` Run #1) | **`EXP-022` (`v2902` Run #2 + `SCREEN_WAIT_MS=0`)** |
|---|---:|---:|---:|
| **Result** | **PASS (`0` errors, `212 s` 3D)** | PASS (`0` errors, `18.8 s` freezes) | **FAIL (`DXGI_ERROR_DEVICE_HUNG` at `T=76 s`!)** |
| **3D Avg FPS** | **`13.80 FPS`** (`14.57` outdoor, peak `22`) | `6.33 FPS` (`7.42` outdoor) | `6.48 FPS` (before crash at `T=76 s`) |
| **Process Private Commit** | Fits cleanly in 32 GB | `30,624 MB` (`866 MB` free!) | **`30,011 MB` (`757 MB` free!)** |
| **PC Shared With Card** | — | `9,244 MB` | **`8,509 MB`** |
| **Pipeline Compiles** | `3,557` (from warm cache) | `2,492` (`675` driver compiles) | **`3,227` (ALL failed `LoadPipeline` with `0x80070057`!)** |
| **`SCREEN_WAIT` Stalls** | `0` | `8×` (`10–18.8 s`) | **`0`** (`VICTORY_SCREEN_WAIT_MS=0` worked!) |

### Root-Cause Forensics (Two Interlocking Causes)
1. **Stale Pipeline Library Cache (`0x80070057` `E_INVALIDARG`):** Every `LoadPipeline` against the previous `v2026.11.27` pipeline library failed with `0x80070057`, AND because `EXP-021` was killed via `Stop-Process -Force`, `v2026.11.29.02` never saved its updated pipeline library on clean exit — forcing `3,227` fresh driver compiles all over again!
2. **`30.0–30.6 GB` Commit on 32 GB RAM (`757 MB` Free) -> WDDM TDR (`DEVICE_REMOVED`):** With `11,822 MB` VRAM + **`8,509 MB` PC-shared-with-GPU** + `3,007 MB` buffer mirror span + concurrent `1,240 MB` DXIL compiles, free physical RAM dropped to **`757 MB`**, starving WDDM/driver threads for `4,587 ms` between submissions (`0` lists running!) until Windows triggered `DXGI_ERROR_DEVICE_HUNG`!

---

## 2. Production Action
- **Restore & keep our rock-solid `feat/v277-diag-opt` (`73ab8ba`, `EXP-020`: `14.57 FPS` outdoor, peak `22 FPS`, `0.0%` >=200 ms hitches, `0` errors)** as the verified playable `--release` binary until `v2026.11.29.02`'s `30 GB` RAM commit / `8.5 GB` shared-VRAM regression is resolved!
- Keep **`local-runtime`** (`feat/v2902-opt`) live on GitHub (and also push **`feat/v277-diag-opt`** as our verified stable playable branch so both are available on GitHub!).
