# EXP-013 — Live 4.5m RTX 5080 Test: `VICTORY_PLACED_READS=1` + `VICTORY_WAIT_RESIDENT=0` + `VICTORY_WIDE_SPIN=200`

- **Date:** `2026-11-29`
- **Host:** NVIDIA GeForce RTX 5080 16 GB (BIOS ReBAR ON, Agility SDK `1.614.1`) + AMD Ryzen 7 5700X (8C/16T, 32 GB DDR4)
- **Build:** `diag` (`D3D12-host-runtime` `feat/v277-diag-opt` `0cb1a10` — `R47 + T11 + T17`)
- **Switches Tested:** `VICTORY_PLACED_READS=1`, `VICTORY_WAIT_RESIDENT=0`, `VICTORY_WIDE_SPIN=200`, `VICTORY_AB=10,VICTORY_PLACED_ORDER` (`265s`, 27 phases `P00–P26`).

---

## 1. Measured Results (`0` Errors, `0` Crashes — MASSIVE `PLACED_READS=1` Regression!)

| Phase Range | `EXP-012` (`PLACED_READS=0`, `WAIT_RESIDENT=1`) | `EXP-013` (`PLACED_READS=1`, `WAIT_RESIDENT=0`, `WIDE_SPIN=200`) | Root Cause |
|---|---|---|---|
| `P15–P19` (`~5k` draws) | **`49.8–50.2 ms`**, `FltWt = 0.1–0.6 ms`, `refused = 0.00/f` | **`97.0–204.8 ms`**, **`FltWt = 91.5–177.5 ms`**, `refused = 0.36–0.62/f` | **`PLACED_READER` false-positive refusal!** |
| `P20–P26` (`2.4k–5.5k` draws) | `59.3–134.7 ms`, `FltWt = 2.5–135.2 ms` | **`154.0–361.8 ms`**, **`FltWt = 136.7–283.5 ms`**, `refused = 0.52–0.73/f` | `PLACED_READER` + `PLACED_ORDER=1` worse (`207.7` vs `165.6 ms`!) |
| `WAIT_RESIDENT` Stalls | `25,000` stalls (`5,087.2 ms`, max `16.0 ms`) in `EXP-010` | **`0` stalls (`0.0 ms`!)** | **`VICTORY_WAIT_RESIDENT=0` = CLEAN WIN** |
| `Refreshes` (`WIDE_SPIN=200`) | `15.9–26.2 ms` | **`13.0–18.4 ms`** | Clean (`T18` confirmed safe) |

---

## 2. Forensic Code Dissection (`card_steps.rs:193-209` & `799-802`)
In `EXP-013`, 100% of the `168` refusal log lines were:
> `submissions refused for the card's steps, per frame: 0.40–0.50 "a step other than a fill done on the card reads what a copy at its place writes"` (`PLACED_READER`).

Inspecting `card_steps.rs:193-209` (`placed_read_on_cpu`) reveals the exact bug:
```rust
fn placed_read_on_cpu(does: &[Does], written: &[(usize, usize)]) -> bool {
    does.iter().enumerate().any(|(p, d)| {
        let Does::Placed { dst, src, len } = *d else { return false; };
        ...
        does.iter().enumerate().any(|(i, r)| match *r {
            Does::Read { from, to: end, .. } => meet((from, end), to),
            Does::Copy { src, len: n, .. } | Does::Fill { src, len: n, .. } => meet((src, src + n), to),
            Does::Placed { src, len: n, .. } => i != p && meet((src, src + n), to),
            _ => false,
        })
    })
}
```
1. `placed_read_on_cpu` scans **all** `i` — including `i < p` (steps *ahead* of `Placed`!) AND card-handled `Does::Fill { asked: true, .. }`!
2. Consequently, whenever `VICTORY_PLACED_READS=1` triggers `read_behind_placed() > 0` (`by_source = true`), `placed_read_on_cpu()` false-positives `0.30–0.88` times/frame across ALL 3D scenes (`P06–P26`), aborting `card_steps` and forcing `47–283 ms/frame` GPU flight waits (`2–5×` slower!).
3. Furthermore, within `EXP-013` A/B phases `P14–P26`, `VICTORY_PLACED_ORDER=1` (`207.7 ms`, `FltWt 180.6 ms`) regressed vs `0` (`165.6 ms`, `FltWt 148.5 ms`).

---

## 3. Silicon Verdict & Occam Distillation (`T20`)
- **`VICTORY_PLACED_READS=1` = DEAD END (`KEEP 0`):** Triggers false-positive `PLACED_READER` refusals in `placed_read_on_cpu()` on `0.3–0.8/f` submissions, exploding `FltWt` from `0.1 ms` to `91–283 ms/f`.
- **`VICTORY_PLACED_ORDER=1` = DEAD END (`KEEP 0`):** Regressed `+42 ms` paired A/B inside `EXP-013`.
- **`VICTORY_WAIT_RESIDENT=0` = VERIFIED KEEP:** Eliminates `25,000` residency stalls (`5,087 ms`, max `16 ms`) with `0` errors on RTX 5080 16 GB.
- **`VICTORY_WIDE_SPIN=200` = VERIFIED SAFE:** Keeps `refreshes` at `13.0–18.4 ms` with `0` errors (`T18`).
