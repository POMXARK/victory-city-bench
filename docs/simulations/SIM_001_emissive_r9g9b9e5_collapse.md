# SIM-001: Deferred Emissive `R9G9B9E5` Luminance Collapse (`emissive_r9g9b9e5_collapse`)

- **ID:** `SIM-001`
- **Slug:** `emissive_r9g9b9e5_collapse`
- **Status:** `VERIFIED ON RTX 5080 + LIVE TRANSLATOR PASS (RT-OFF)`
- **CLI:** `victory-city-bench.exe --sim emissive_r9g9b9e5_collapse [--broken | --fixed]`
- **Module:** [`src/sim_001_emissive_r9g9b9e5_collapse.rs`](../../src/sim_001_emissive_r9g9b9e5_collapse.rs)
- **Raw Artifact:** [`sim001_rtx5080.json`](./sim001_rtx5080.json)
- **Hardware:** NVIDIA GeForce RTX 5080 16 GB + AMD Ryzen 7 5700X + Windows 11

## 1. Anonymized Telemetry Origin

Observed in a Gen9-to-D3D12 deferred rendering translator (`1706x960` G-Buffer -> `1706x960` `R16G16B16A16_FLOAT` HDR -> `2560x1440` upscaled HDR) when hardware ray-traced global illumination (RTGI / BVH build + ray hit resolve) is disabled by default for performance:

| Pipeline Stage | Resource Format | Measured Value (RTGI OFF) | Expected Physical Bound |
|---|---|---|---|
| Stage 1: SH Irradiance Probe Sampler (`1x1x1`) | `UAV` raw buffer `7168 B` (`128 x 56 B`) | All `0x00000000` (`L = 0.0` nits) | `~30..100` nits indoors |
| Stage 2: Ambient-Adaptive Light-Control Mixer (`1x1x1`) | `UAV` raw buffer `6144 B` (`384 x float4`) | `entry[6].w = 0.55` nits (`0x3f0ccccd`); static `entry[1..5,7] = 1356..10015` nits | `~100..250` nits indoors |
| Stage 3: G-Buffer Emissive Draw (MRT5) | `1706x960 R8G8B8A8_UNORM` (bit-packed `R9G9B9E5`) | Peak `E = 7` -> `0.0037` pre-exposed (`0.95` nits); text `E = 3` -> `0.00018` | `E = 15` -> `~0.88` pre-exposed (`~225` nits) |
| Stage 4: Deferred Lighting Pass (Pre-Upscale) | `1706x960 R16G16B16A16_FLOAT` | `0.28320` blue (`72.5` nits ambient reflection; emissive contrast `~0.01x` -> pitch-black) | `~1.16` blue (`~3.1x` contrast above ambient) |

### Exact Captured Buffer Constants (Anonymized)
- `pre_exposure` buffer (`16 B`): `[255.926, 0.00390738, 8.0, 0.125]` (`1/pre_exp`, `pre_exp`, `log2`, `1/log2`)
- Auto-exposure texture (`1x1 R32G32B32A32_FLOAT`): `channel[0] = E = 2^EV ~= 0.00390738`
- Ambient-adaptive curve CBV (`32 B`): `[50.0, 0.36754447, 0.0002, 2.2, 2200.0, 1.0, 1.0, 4.0]`
  - `c0 = 50.0` (knee luminance, nits), `c1 = 0.36754447` (shoulder shape), `c2 = 0.0002` (minimum multiplier floor), `c3 = 2.2` (max multiplier), `c4 = 2200.0` (peak reference nits)
- Target light-table entry (`entry[6]`, byte offset `96..111`): base `2750.0` nits, RGB `(0.815686, 0.866667, 1.0)`, instance scale `2.0`.

## 2. Physics & Root Cause (`[DISCOVERY TRACE]`)

Static DXIL SSA backward dependency tracing across all 4 passes proves the exact causal chain:

1. **RTGI Disabled (`BVH = OFF`, `RaytracingResolve = DROPPED`):** The irradiance cache (`1,835,008 B`) receives zero ray-traced bounce radiance.
2. **Zero SH Probes:** The `1x1x1` irradiance-cache SH sampler writes `0.0` into all `128 x 56 B` (`7168 B`) SH ambient probes.
3. **Auto-Brightness Curve Collapse (`5,000x` Dimming):** The ambient-adaptive light-control mixer evaluates the smooth knee curve at `L = 0.0`:
   $$\text{mult}(L) = \max\Big(0.0002,\; 2.2 \cdot f\big(\text{sat}\big(\tfrac{L}{(0.9999999 \cdot L \cdot E + 1.0) \cdot 2200.0}\big)\big)\Big)$$
   At `L = 0.0`, $f(0) = 0 \implies \text{mult} = 0.0002$, so `entry[6].w = 2750.0 * 0.0002 = 0.550000` (`0x3f0ccccd` — bit-exact match to live capture!).
4. **Static Lights Unaffected:** Non-adaptive scene lights bypass the SH probe branch and retain their raw `1356..10015` nit intensities.
5. **Physically Grounded RT-OFF Fix:** When the RTGI irradiance cache is disabled/empty (`L == 0.0`), the auto-exposure texture `E = 2^EV` already encodes scene ambient luminance via the 18% middle-gray law:
   $$L_{\text{fallback}} = \text{clamp}\left(\frac{0.18}{\max(E, 10^{-6})},\; 0.25,\; 2200.0\right)$$
   At indoor `E = 0.00390738`, $L_{\text{fallback}} = 46.1\text{ nits}$ (matching the `50.0 nit` indoor knee), restoring `entry[6].w = 124.64 nits` (`226.6x` recovery) while preserving automatic boost in daylight (`1190.6 nits`) and automatic dimming at night (`6.16 nits`).

### Closed Dead Ends (Eliminated)
- Auto-exposure stuck at floor (`-10 EV`): disproved (`pre_exposure` round-trips cleanly `x (1/256)` then `x 256`).
- Emissive source texture missing: disproved (sharp texture verified in MRT5 dump).
- Material bin classifier failure: disproved (`49,579` texels classified into Bin 24).
- `R9G9B9E5` pack/unpack mismatch: disproved (bit-exact parity verified).
- Post-process / upscaler darkening: disproved (pre-upscale `f10` HDR is already collapsed).
- UAV->SRV coherency hazard on `6144 B` table: disproved (static entries `1, 2, 3, 5, 7` hold live `1356..10015` nits while `entry[6]` holds exact `0x3f0ccccd`).

## 3. Simulation Topology (`--broken` vs `--fixed`)

`src/sim_001_emissive_r9g9b9e5_collapse.rs` runs a deterministic 4-stage D3D12 compute pipeline (`60` frames/regime, `UAV -> SRV` resource transitions + GPU timestamp queries) directly on RTX 5080:
- `cs_probe_sample` (`4x1x1`, `7168 B` UAV): `--broken` outputs `0.0` (RTGI OFF); `--fixed` synthesizes `L_fallback = 0.18 / E` when RTGI is absent.
- `cs_light_mix` (`1x1x1`, `6144 B` UAV): executes the exact ambient-adaptive knee curve on `entry[6]` and pass-through on static entries.
- `cs_gbuf_and_deferred` (`1x1x1`): packs pre-exposed emissive into software `R9G9B9E5`, unpacks back to physical nits (`x 255.926`), composites over measured `72.5 nit` ambient reflection, and reads back exact GPU output bits.

## 4. Measured Hardware Proof (RTX 5080, 60 Frames/Regime)

| Mode | Regime | Exposure `E` | Probe `L` | `LC[6].w` (nits) | `LC[6].w` (hex) | `R9G9B9E5` `Exp` | `GBuf5 B` (pre-exp) | `HDR Tot B` | Contrast | GPU Time | Verdict |
|---|---|---:|---:|---:|---|---:|---:|---:|---:|---:|---|
| `broken` | `indoor` | `0.003907` | `0.0 nt` | **`0.55 nt`** | **`0x3f0ccccd`** | **`7`** | **`0.003868`** | **`0.28715`** | **`0.01x`** | `2.9 us` | **`PASS` (Exact Red State)** |
| `fixed` | `indoor` | `0.003907` | `46.1 nt` | **`124.64 nt`** | `0x42f94700` | `15` | `0.876953` | `1.16024` | **`3.10x`** | `2.8 us` | **`PASS` (Green State)** |
| `fixed` | `daylight` | `0.000180` | `1000.0 nt` | **`1190.56 nt`** | `0x4494d1ed` | `19` | `8.375000` | `8.65829` | `29.56x` | `2.8 us` | **`PASS`** |
| `fixed` | `night` | `0.180000` | `1.0 nt` | **`6.16 nt`** | `0x40c5276c` | `11` | `0.043335` | `0.32662` | `0.15x` | `2.8 us` | **`PASS`** |

## 5. Production Adapter Promotion (`feat/sim001-adaptive-emissive-fallback`)
- **Implementation:** Clean 11-instruction SSA bitcode rewrite (`Module::apply_rtgi_off_ambient_fallback` in `victory-shader/src/emit/bitcode/opt.rs`, gated by `VICTORY_EMISSIVE_FALLBACK` default ON, keyed in `victory-gpu/src/shader_cache.rs`).
- **Validation:** Passed official `dxil.dll` validation (`VALIDATED_OK`), `shader_cache` BVH key invariance tests (`PASS`), and live visual verification on RTX 5080 with `RAY TRACING OFF` (self-illuminated surface restored cleanly with zero extra dispatches and zero RT FPS cost).
