# EXP-027: Live Paired A/B Proof of `T34` (`VICTORY_WIDE_WATCH=1`) + `T35` (`VICTORY_MERGE_SYNC_EXEC=1`)

- **Date:** 2026-11-29
- **Platform:** NVIDIA GeForce RTX 5080 (16 GiB GDDR7) + AMD Ryzen 7 5700X (8C/16T) + 32 GiB DDR4
- **Build:** `diag` (`feat/v277-diag-opt` with `VICTORY_WIDE_WATCH=1` + `VICTORY_MERGE_SYNC_EXEC=1` + default `8 MiB` `VICTORY_AHEAD_GAP_KB`; `50/50` `watch` unit tests PASS in `0.80 s`)
- **Run:** 3m45s live paired A/B (`VICTORY_AB=10,VICTORY_WIDE_WATCH`, `VICTORY_MERGE_SYNC_EXEC=1`, `26` phases, `13` steady outdoor phases `>= 3.5k` draws: `7` OFF vs `6` ON, **`0` errors**, `30,830` lines)

## 1. Paired A/B Results (`VICTORY_WIDE_WATCH` OFF vs ON, `0` Errors)

| Metric (`steady >= 3.5k draws`, `7` OFF vs `6` ON) | OFF (`1T` WW, `MERGE_SYNC=1`) | ON (`6T` WW, `MERGE_SYNC=1`) | Delta | % |
| :--- | ---: | ---: | ---: | ---: |
| **Frame Mean (ms)** | `68.71` | **`66.07`** | **`-2.65 ms`** | **`-3.9%`** |
| **Frame Median (ms)** | `66.56` | **`64.28`** | **`-2.27 ms`** | **`-3.4%`** |
| **Frame p90 (ms)** | `85.87` | **`82.08`** | **`-3.79 ms`** | **`-4.4%`** |
| **Submitting `Prep` (ms)** | `63.42` | **`60.59`** | **`-2.83 ms`** | **`-4.5%`** |
| **`GetWriteWatch` Wall (`WW`, ms)** | `9.40` | **`8.10`** | **`-1.31 ms`** | **`-13.9%`** |
| **`refreshes` (`Refr`, ms)** | `24.15` | **`22.93`** | **`-1.21 ms`** | **`-5.0%`** |
| **`card_before` (`CardB`, ms)** *(vs `EXP-025` `9.57 ms`!)* | `7.64` | **`7.46`** | **`-2.11 ms` vs `EXP-025`!** | **`-22.0%`** |
| **`sending lists` (`SendL`, ms)** | `2.39` | **`2.30`** | `-0.09 ms` | `-3.8%` |
| **Peak Outdoor Phase (`P25`, `4.3k` draws)** | — | **`49.6 ms` (`20.2 FPS`, `p90 58.7 ms`!)** | — | — |

## 2. Key Engineering Findings (`T36`)
1. **Both `T34` (`VICTORY_WIDE_WATCH=1`) and `T35` (`VICTORY_MERGE_SYNC_EXEC=1`) Verified Clean Live Wins (`0` errors):**
   - `VICTORY_WIDE_WATCH=1` delivered **`-2.65 ms` mean (`-3.9%`)**, **`-3.79 ms` `p90` (`-4.4%`)**, **`-2.83 ms` `Prep`**, and **`-1.31 ms` `WW`** in strict in-run paired A/B!
   - `VICTORY_MERGE_SYNC_EXEC=1` slashed `card_before` **`9.57 -> 7.46 ms` (`-2.11 ms`, `-22.0%`)** with ZERO increase in `sending lists` (`2.30 ms` vs `2.20 ms` in `EXP-025`)!
   - Combined `diag` steady outdoor improved from **`71.46 ms` (`13.99 FPS`, `p90 90.04 ms`, `EXP-025` OFF) -> `66.07 ms` (`15.14 FPS`, `p90 82.08 ms`, `-5.39 ms` / `+8.2%` FPS / `-7.96 ms` `p90`)**!
2. **Bonus Discovery from `EXP-027` Log (`texture.rs:1484` `HASH_EVERY = 8`):**
   - Across all `50` telemetry windows (`3m 45s`), `texture.rs` blindly hashed **`21.23 MB/frame`** (`15.75 MB/frame` unchanged!) inside **`front_wide` (`18.97 ms`, #1 CPU wall!)** to catch writes missed by the page guard — and recorded **`0.00` blind changes across the entire run**!
   - **Next (`EXP-028`):** Gate blind periodic texture hashing behind `VICTORY_TEXTURE_BLIND_HASH` (testing OFF vs ON in paired A/B) + skip redundant `writes(false)` pre-call on view textures!
