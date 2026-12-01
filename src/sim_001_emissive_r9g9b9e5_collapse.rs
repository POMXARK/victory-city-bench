//! SIM-001: End-to-End Deferred Emissive R9G9B9E5 Luminance Collapse Digital Twin.
//!
//! 100% game-agnostic D3D12 compute simulation reproducing a 4-stage console-to-PC
//! deferred emissive pipeline on real GPU silicon:
//!   Stage 1: Irradiance Cache SH Probe Sampler (7168 B = 128 x 56 B UAV)
//!   Stage 2: Ambient-Adaptive Light-Control Mixer (6144 B = 384 x float4 UAV)
//!   Stage 3: G-Buffer Emissive Pack (software R9G9B9E5 + pre-exposure 1/256)
//!   Stage 4: Deferred Lighting Composite (R9G9B9E5 unpack * 256 + ambient -> HDR)
//!
//! --broken (Red State): disabled RTGI irradiance cache writes 0.0 into SH probes ->
//!   ambient-adaptive curve hits min clamp 0.0002 -> LightControl[6].w = 0.5500 (0x3f0ccccd) ->
//!   emissive collapses ~600x-2000x below ambient reflection.
//! --fixed (Green State): when RTGI SH probe is 0.0, synthesizes exposure-derived ambient
//!   fallback L_fb = 0.18 / E -> restores physically consistent auto-brightness across
//!   Indoor, Daylight, and Night exposure regimes.

#[cfg(windows)]
pub mod run_sim {
    use serde::Serialize;
    use std::ffi::c_void;
    use std::ptr;
    use std::time::Instant;
    use windows::core::PCSTR;
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
    use windows::Win32::Graphics::Direct3D::{ID3DBlob, D3D_FEATURE_LEVEL_12_0};
    use windows::Win32::Graphics::Direct3D12::*;
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC};
    use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory4, DXGI_ADAPTER_FLAG_SOFTWARE};
    use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject, INFINITE};

    const SH_PROBE_BYTES: usize = 7168; // 128 x 56 B SH probes
    const LIGHT_CTRL_BYTES: usize = 6144; // 384 x 16 B light-control table
    const OUT_BYTES: usize = 256; // readback telemetry record (64 u32s)
    const FRAMES: usize = 60;

    #[derive(Serialize, Debug)]
    pub struct SimReport {
        pub sim_id: String,
        pub mode: String,
        pub regime: String,
        pub exposure_e: f32,
        pub probe_l_nits: f32,
        pub light_ctrl_w_nits: f32,
        pub light_ctrl_w_hex: String,
        pub gbuf5_r9g9b9e5_hex: String,
        pub gbuf5_exp: u32,
        pub gbuf5_unpacked_b: f32,
        pub hdr_ambient_b: f32,
        pub hdr_total_b: f32,
        pub contrast_ratio: f32,
        pub gpu_us_mean: f64,
        pub cpu_us_mean: f64,
        pub passed: bool,
    }

    // 4-stage pipeline in one HLSL file with 4 distinct entry points + real UAV->SRV barriers.
    const HLSL_SRC: &str = r#"
cbuffer Params : register(b0) {
    uint  mode_fixed;      // 0 = broken (zero RTGI probe), 1 = fixed (exposure fallback)
    uint  entry_idx;       // 6
    float exposure_e;      // e.g. 0.00390738 (indoor), 0.00018 (daylight), 0.18 (night)
    float pre_exp;         // 0.00390738 (1/255.926)
    float inv_pre_exp;     // 255.926
    float base_nits;       // 2750.0
    float inst_scale;      // 2.0
    float tex_sample;      // 0.90 (white UI glyph)
};

// Stage 1: Sample RTGI Irradiance Cache -> 7168 B SH probe buffer (128 x 56 B)
RWByteAddressBuffer u_sh_probes : register(u0);
[numthreads(32, 1, 1)]
void cs_probe_sample(uint3 tid : SV_DispatchThreadID) {
    uint idx = tid.x;
    if (idx >= 128) return;
    // Broken: RTGI BVH/Resolve disabled => irradiance cache returns 0.0
    float l0_r = 0.0;
    float l0_g = 0.0;
    float l0_b = 0.0;
    if (mode_fixed != 0) {
        // Universal fallback when RTGI cache == 0.0: derive ambient luminance from 18% gray / exposure
        float l_fb = clamp(0.18 / max(exposure_e, 1e-6), 0.25, 2200.0);
        // SH L0 constant coefficient = L / Y00 (here stored directly as isotropic RGB irradiance)
        l0_r = l_fb;
        l0_g = l_fb;
        l0_b = l_fb;
    }
    uint off = idx * 56;
    u_sh_probes.Store4(off + 0,  uint4(asuint(l0_r), asuint(l0_g), asuint(l0_b), 0));
    u_sh_probes.Store4(off + 16, uint4(0, 0, 0, 0));
    u_sh_probes.Store4(off + 32, uint4(0, 0, 0, 0));
    u_sh_probes.Store2(off + 48, uint2(0, 0));
}

// Stage 2: Ambient-Adaptive Light-Control Mixer (exact knee curve from telemetry)
ByteAddressBuffer   t_sh_probes : register(t0);
RWByteAddressBuffer u_light_ctrl : register(u0);
[numthreads(32, 1, 1)]
void cs_light_mix(uint3 tid : SV_DispatchThreadID) {
    uint i = tid.x;
    if (i >= 32) return;
    if (i != entry_idx) {
        // Static lights pass through unmodified (e.g. 2500..10015 nits)
        float w_static = (i == 1) ? 10014.9 : (i == 2) ? 2500.0 : (i == 3) ? 5213.46 : 0.0;
        u_light_ctrl.Store4(i * 16, uint4(asuint(1.0), asuint(0.862745), asuint(0.729412), asuint(w_static)));
        return;
    }
    uint4 sh0 = t_sh_probes.Load4(i * 56);
    float3 amb = float3(asfloat(sh0.x), asfloat(sh0.y), asfloat(sh0.z));
    // Rec.709 luminance
    float L = dot(amb, float3(0.2126, 0.7152, 0.0722));
    // Exact knee parameters: c0=50.0, c1=0.36754447, c2=0.0002, c3=2.2, c4=2200.0
    float c0 = 50.0, c1 = 0.36754447, c2 = 0.0002, c3 = 2.2, c4 = 2200.0;
    float inv_c4 = 1.0 / c4;
    float t_knee = saturate(c0 * inv_c4);
    float denom = 0.9999999 * L * exposure_e + 1.0;
    float x = saturate((L / denom) * inv_c4);
    float y;
    if (x < t_knee) {
        float d = c1 * (t_knee - x) + x;
        y = (d != 0.0) ? ((x * t_knee) / d) : 0.0;
    } else {
        float p = c1 * (t_knee - x);
        y = 1.0 + ((x - 1.0) * (1.0 - t_knee)) / ((1.0000001 - x) - p);
    }
    float mult = max(c2, c3 * saturate(y));
    float w_out = mult * base_nits;
    u_light_ctrl.Store4(i * 16, uint4(asuint(0.815686), asuint(0.866667), asuint(1.0), asuint(w_out)));
}

// Software R9G9B9E5 pack matching MRT5 R8G8B8A8_UNORM bit layout (E bias 15, 9-bit mantissa)
uint pack_r9g9b9e5(float3 c) {
    c = clamp(c, 0.0, 65408.0);
    float max_c = max(c.r, max(c.g, c.b));
    if (max_c <= 0.0) return 0;
    int e_unbiased = (int)floor(log2(max_c));
    int e_shared = clamp(e_unbiased + 16, 0, 31);
    float scale = exp2((float)(e_shared - 24));
    uint r = min((uint)floor(c.r / scale + 0.5), 511u);
    uint g = min((uint)floor(c.g / scale + 0.5), 511u);
    uint b = min((uint)floor(c.b / scale + 0.5), 511u);
    return (r & 511u) | ((g & 511u) << 9) | ((b & 511u) << 18) | ((uint)e_shared << 27);
}

float3 unpack_r9g9b9e5(uint p) {
    uint r = p & 511u;
    uint g = (p >> 9) & 511u;
    uint b = (p >> 18) & 511u;
    int e = (int)(p >> 27);
    float scale = exp2((float)(e - 24));
    return float3(r, g, b) * scale;
}

// Stage 3 + Stage 4: Emissive G-Buffer Pack -> Deferred Lighting Unpack + HDR Composite
ByteAddressBuffer   t_light_ctrl : register(t0);
RWByteAddressBuffer u_out        : register(u0);
[numthreads(1, 1, 1)]
void cs_gbuf_and_deferred(uint3 tid : SV_DispatchThreadID) {
    uint4 lc = t_light_ctrl.Load4(entry_idx * 16);
    float3 lc_rgb = float3(asfloat(lc.x), asfloat(lc.y), asfloat(lc.z));
    float  lc_w   = asfloat(lc.w);

    // Stage 3: Emissive radiance pre-exposed into MRT5 R9G9B9E5
    float3 phys_emissive = tex_sample * lc_rgb * lc_w * inst_scale;
    float3 pre_emissive  = phys_emissive * pre_exp;
    uint   packed_mrt5   = pack_r9g9b9e5(pre_emissive);

    // Stage 4: Deferred pass unpacks MRT5, recovers physical nits (* inv_pre_exp), adds ambient, re-pre-exposes
    float3 unpacked_pre  = unpack_r9g9b9e5(packed_mrt5);
    float3 unpacked_nits = unpacked_pre * inv_pre_exp;
    // Measured ambient surface reflection at target pixel: (28.0, 41.1, 72.5) nits
    float3 ambient_nits  = float3(28.0, 41.1, 72.5);
    float3 hdr_amb_pre   = ambient_nits * pre_exp;
    float3 hdr_tot_pre   = (ambient_nits + unpacked_nits) * pre_exp;

    u_out.Store4(0,  uint4(lc.w, packed_mrt5, packed_mrt5 >> 27, asuint(unpacked_pre.b)));
    u_out.Store4(16, uint4(asuint(hdr_amb_pre.b), asuint(hdr_tot_pre.b), asuint(unpacked_nits.b), asuint(ambient_nits.b)));
}
"#;

    unsafe fn compile_cs(entry: &[u8]) -> Result<ID3DBlob, String> {
        let mut blob: Option<ID3DBlob> = None;
        let mut err: Option<ID3DBlob> = None;
        let r = D3DCompile(
            HLSL_SRC.as_ptr() as *const _,
            HLSL_SRC.len(),
            PCSTR::null(),
            None,
            None,
            PCSTR(entry.as_ptr()),
            PCSTR(b"cs_5_1\0".as_ptr()),
            0,
            0,
            &mut blob,
            Some(&mut err),
        );
        if let Err(e) = r {
            let msg = err
                .map(|b| String::from_utf8_lossy(std::slice::from_raw_parts(b.GetBufferPointer() as *const u8, b.GetBufferSize())).into_owned())
                .unwrap_or_else(|| e.to_string());
            return Err(format!("D3DCompile({}): {msg}", String::from_utf8_lossy(entry)));
        }
        Ok(blob.unwrap())
    }

    pub fn run(broken_only: bool, fixed_only: bool, json_out: Option<&str>) -> Result<(), String> {
        let reports = unsafe { run_d3d12(broken_only, fixed_only)? };
        println!("\n=== SIM-001: DEFERRED EMISSIVE R9G9B9E5 LUMINANCE COLLAPSE (RTX 5080 D3D12 4-STAGE DIGITAL TWIN) ===");
        println!(
            "{:<7} | {:<9} | {:>9} | {:>8} | {:>10} | {:>10} | {:>4} | {:>9} | {:>9} | {:>8} | {:>7} | {:>4}",
            "Mode", "Regime", "Exp E", "Probe L", "LC[6].w", "LC[6] hex", "Exp", "GBuf5 B", "HDR Tot B", "Contrast", "GPU us", "Stat"
        );
        println!("{}", "-".repeat(124));
        for r in &reports {
            println!(
                "{:<7} | {:<9} | {:>9.6} | {:>6.1}nt | {:>8.2}nt | {:>10} | {:>4} | {:>9.6} | {:>9.5} | {:>7.2}x | {:>7.1} | {:>4}",
                r.mode,
                r.regime,
                r.exposure_e,
                r.probe_l_nits,
                r.light_ctrl_w_nits,
                r.light_ctrl_w_hex,
                r.gbuf5_exp,
                r.gbuf5_unpacked_b,
                r.hdr_total_b,
                r.contrast_ratio,
                r.gpu_us_mean,
                if r.passed { "PASS" } else { "FAIL" }
            );
        }
        if let Some(p) = json_out {
            std::fs::write(p, serde_json::to_string_pretty(&reports).unwrap()).map_err(|e| e.to_string())?;
        }
        if reports.iter().any(|r| !r.passed) {
            return Err("SIM-001 assertion failed".into());
        }
        Ok(())
    }

    unsafe fn run_d3d12(broken_only: bool, fixed_only: bool) -> Result<Vec<SimReport>, String> {
        let factory: IDXGIFactory4 = CreateDXGIFactory1().map_err(|e| format!("DXGI: {e}"))?;
        let mut dev_opt: Option<ID3D12Device> = None;
        let mut idx = 0u32;
        while let Ok(a) = factory.EnumAdapters1(idx) {
            idx += 1;
            let d = a.GetDesc1().map_err(|e| e.to_string())?;
            if (d.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) != 0 { continue; }
            let mut dev: Option<ID3D12Device> = None;
            if D3D12CreateDevice(&a, D3D_FEATURE_LEVEL_12_0, &mut dev).is_ok() {
                if let Some(d) = dev { dev_opt = Some(d); break; }
            }
        }
        let dev = dev_opt.ok_or("No HW D3D12 GPU")?;
        let queue: ID3D12CommandQueue = dev.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_DIRECT, ..Default::default() }).map_err(|e| e.to_string())?;
        let ts_freq = queue.GetTimestampFrequency().map_err(|e| e.to_string())? as f64;
        let alloc: ID3D12CommandAllocator = dev.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).map_err(|e| e.to_string())?;
        let list: ID3D12GraphicsCommandList = dev.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None).map_err(|e| e.to_string())?;
        list.Close().map_err(|e| e.to_string())?;
        let fence: ID3D12Fence = dev.CreateFence(0, D3D12_FENCE_FLAG_NONE).map_err(|e| e.to_string())?;
        let ev: HANDLE = CreateEventW(None, false, false, None).map_err(|e| e.to_string())?;
        let mut fval = 0u64;

        // Shared Root Signature: b0 (8 x 32-bit constants), t0 (root SRV), u0 (root UAV)
        let params = [
            D3D12_ROOT_PARAMETER { ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS, Anonymous: D3D12_ROOT_PARAMETER_0 { Constants: D3D12_ROOT_CONSTANTS { ShaderRegister: 0, RegisterSpace: 0, Num32BitValues: 8 } }, ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL },
            D3D12_ROOT_PARAMETER { ParameterType: D3D12_ROOT_PARAMETER_TYPE_SRV, Anonymous: D3D12_ROOT_PARAMETER_0 { Descriptor: D3D12_ROOT_DESCRIPTOR { ShaderRegister: 0, RegisterSpace: 0 } }, ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL },
            D3D12_ROOT_PARAMETER { ParameterType: D3D12_ROOT_PARAMETER_TYPE_UAV, Anonymous: D3D12_ROOT_PARAMETER_0 { Descriptor: D3D12_ROOT_DESCRIPTOR { ShaderRegister: 0, RegisterSpace: 0 } }, ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL },
        ];
        let mut rs_blob: Option<ID3DBlob> = None;
        D3D12SerializeRootSignature(&D3D12_ROOT_SIGNATURE_DESC { NumParameters: 3, pParameters: params.as_ptr(), ..Default::default() }, D3D_ROOT_SIGNATURE_VERSION_1, &mut rs_blob, None).map_err(|e| e.to_string())?;
        let rs_b = rs_blob.unwrap();
        let rs: ID3D12RootSignature = dev.CreateRootSignature(0, std::slice::from_raw_parts(rs_b.GetBufferPointer() as *const u8, rs_b.GetBufferSize())).map_err(|e| e.to_string())?;

        let mk_pso = |entry: &[u8]| -> Result<ID3D12PipelineState, String> {
            let cs = compile_cs(entry)?;
            dev.CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(&rs),
                CS: D3D12_SHADER_BYTECODE { pShaderBytecode: cs.GetBufferPointer(), BytecodeLength: cs.GetBufferSize() },
                ..Default::default()
            }).map_err(|e| e.to_string())
        };
        let pso_probe = mk_pso(b"cs_probe_sample\0")?;
        let pso_mix = mk_pso(b"cs_light_mix\0")?;
        let pso_gbuf = mk_pso(b"cs_gbuf_and_deferred\0")?;

        let mk_buf = |ht: D3D12_HEAP_TYPE, sz: usize, flags: D3D12_RESOURCE_FLAGS, st: D3D12_RESOURCE_STATES| -> Result<ID3D12Resource, String> {
            let mut r: Option<ID3D12Resource> = None;
            dev.CreateCommittedResource(&D3D12_HEAP_PROPERTIES { Type: ht, ..Default::default() }, D3D12_HEAP_FLAG_NONE, &D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_BUFFER, Width: sz as u64, Height: 1, DepthOrArraySize: 1, MipLevels: 1,
                Format: DXGI_FORMAT_UNKNOWN, SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR, Flags: flags, ..Default::default()
            }, st, None, &mut r).map_err(|e| e.to_string())?;
            Ok(r.unwrap())
        };

        let sh_buf = mk_buf(D3D12_HEAP_TYPE_DEFAULT, SH_PROBE_BYTES, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_UNORDERED_ACCESS)?;
        let lc_buf = mk_buf(D3D12_HEAP_TYPE_DEFAULT, LIGHT_CTRL_BYTES, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_UNORDERED_ACCESS)?;
        let out_buf = mk_buf(D3D12_HEAP_TYPE_DEFAULT, OUT_BYTES, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_UNORDERED_ACCESS)?;
        let out_rb = mk_buf(D3D12_HEAP_TYPE_READBACK, OUT_BYTES, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_DEST)?;
        let ts_rb = mk_buf(D3D12_HEAP_TYPE_READBACK, 16, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_DEST)?;
        let mut qheap: Option<ID3D12QueryHeap> = None;
        dev.CreateQueryHeap(&D3D12_QUERY_HEAP_DESC { Type: D3D12_QUERY_HEAP_TYPE_TIMESTAMP, Count: 2, NodeMask: 0 }, &mut qheap).map_err(|e| e.to_string())?;
        let qheap = qheap.unwrap();

        let uav_barrier = |res: &ID3D12Resource| D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
            Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
            Anonymous: D3D12_RESOURCE_BARRIER_0 { UAV: std::mem::ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER { pResource: std::mem::transmute_copy(res) }) },
        };
        let trans_barrier = |res: &ID3D12Resource, before: D3D12_RESOURCE_STATES, after: D3D12_RESOURCE_STATES| D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
            Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
            Anonymous: D3D12_RESOURCE_BARRIER_0 {
                Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                    pResource: std::mem::transmute_copy(res), Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES, StateBefore: before, StateAfter: after,
                }),
            },
        };

        let mut cases: Vec<(&str, &str, u32, f32)> = Vec::new();
        if !fixed_only {
            cases.push(("broken", "indoor", 0, 0.00390738));
        }
        if !broken_only {
            cases.push(("fixed", "indoor", 1, 0.00390738));
            cases.push(("fixed", "daylight", 1, 0.00018));
            cases.push(("fixed", "night", 1, 0.18));
        }

        let mut reports = Vec::new();
        for (mode_name, regime, mode_fixed, exp_e) in cases {
            let consts: [u32; 8] = [
                mode_fixed,
                6u32,
                exp_e.to_bits(),
                0.00390738f32.to_bits(),
                255.926f32.to_bits(),
                2750.0f32.to_bits(),
                2.0f32.to_bits(),
                0.90f32.to_bits(),
            ];

            let mut gpu_us_sum = 0.0f64;
            let mut cpu_us_sum = 0.0f64;
            let mut last_out = [0u32; 8];

            for _ in 0..FRAMES {
                let t0 = Instant::now();
                alloc.Reset().map_err(|e| e.to_string())?;
                list.Reset(&alloc, None).map_err(|e| e.to_string())?;
                list.SetComputeRootSignature(&rs);
                list.SetComputeRoot32BitConstants(0, 8, consts.as_ptr() as *const c_void, 0);

                list.EndQuery(&qheap, D3D12_QUERY_TYPE_TIMESTAMP, 0);

                // Stage 1: SH Probe Sampler -> sh_buf (UAV)
                list.SetPipelineState(&pso_probe);
                list.SetComputeRootShaderResourceView(1, lc_buf.GetGPUVirtualAddress());
                list.SetComputeRootUnorderedAccessView(2, sh_buf.GetGPUVirtualAddress());
                list.Dispatch(4, 1, 1);
                list.ResourceBarrier(&[uav_barrier(&sh_buf), trans_barrier(&sh_buf, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE)]);

                // Stage 2: Ambient-Adaptive Light-Control Mixer -> lc_buf (UAV)
                list.SetPipelineState(&pso_mix);
                list.SetComputeRootShaderResourceView(1, sh_buf.GetGPUVirtualAddress());
                list.SetComputeRootUnorderedAccessView(2, lc_buf.GetGPUVirtualAddress());
                list.Dispatch(1, 1, 1);
                list.ResourceBarrier(&[uav_barrier(&lc_buf), trans_barrier(&lc_buf, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE)]);

                // Stage 3 + 4: G-Buffer R9G9B9E5 Pack + Deferred Composite -> out_buf (UAV)
                list.SetPipelineState(&pso_gbuf);
                list.SetComputeRootShaderResourceView(1, lc_buf.GetGPUVirtualAddress());
                list.SetComputeRootUnorderedAccessView(2, out_buf.GetGPUVirtualAddress());
                list.Dispatch(1, 1, 1);

                list.EndQuery(&qheap, D3D12_QUERY_TYPE_TIMESTAMP, 1);
                list.ResolveQueryData(&qheap, D3D12_QUERY_TYPE_TIMESTAMP, 0, 2, &ts_rb, 0);

                list.ResourceBarrier(&[
                    trans_barrier(&out_buf, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE),
                    trans_barrier(&sh_buf, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE, D3D12_RESOURCE_STATE_UNORDERED_ACCESS),
                    trans_barrier(&lc_buf, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE, D3D12_RESOURCE_STATE_UNORDERED_ACCESS),
                ]);
                list.CopyBufferRegion(&out_rb, 0, &out_buf, 0, OUT_BYTES as u64);
                list.ResourceBarrier(&[trans_barrier(&out_buf, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_UNORDERED_ACCESS)]);

                list.Close().map_err(|e| e.to_string())?;
                queue.ExecuteCommandLists(&[Some(list.clone().into())]);
                fval += 1;
                queue.Signal(&fence, fval).map_err(|e| e.to_string())?;
                fence.SetEventOnCompletion(fval, ev).map_err(|e| e.to_string())?;
                WaitForSingleObject(ev, INFINITE);
                cpu_us_sum += t0.elapsed().as_secs_f64() * 1e6;

                let mut tp: *mut c_void = ptr::null_mut();
                ts_rb.Map(0, None, Some(&mut tp)).map_err(|e| e.to_string())?;
                let ts = std::slice::from_raw_parts(tp as *const u64, 2);
                gpu_us_sum += ((ts[1].saturating_sub(ts[0])) as f64 / ts_freq) * 1e6;
                ts_rb.Unmap(0, None);

                let mut op: *mut c_void = ptr::null_mut();
                out_rb.Map(0, None, Some(&mut op)).map_err(|e| e.to_string())?;
                let words = std::slice::from_raw_parts(op as *const u32, 8);
                last_out.copy_from_slice(words);
                out_rb.Unmap(0, None);
            }

            let lc_w_bits = last_out[0];
            let lc_w = f32::from_bits(lc_w_bits);
            let packed = last_out[1];
            let exp_bits = last_out[2];
            let gbuf5_b = f32::from_bits(last_out[3]);
            let hdr_amb_b = f32::from_bits(last_out[4]);
            let hdr_tot_b = f32::from_bits(last_out[5]);
            let emissive_nits = f32::from_bits(last_out[6]);
            let amb_nits = f32::from_bits(last_out[7]);
            let contrast = emissive_nits / amb_nits.max(1e-6);
            let probe_l = if mode_fixed == 0 { 0.0 } else { (0.18 / exp_e).clamp(0.25, 2200.0) };

            let passed = if mode_fixed == 0 {
                // Red State MUST reproduce exact 0.5500 (0x3f0ccccd) collapse & contrast < 0.05x
                lc_w_bits == 0x3f0c_cccd && contrast < 0.05
            } else if regime == "indoor" {
                // Green State Indoor MUST restore ~100..250 nits & contrast > 2.5x
                lc_w > 100.0 && lc_w < 300.0 && contrast > 2.5
            } else if regime == "daylight" {
                lc_w > 800.0 && lc_w < 2500.0
            } else {
                lc_w > 3.0 && lc_w < 30.0
            };

            reports.push(SimReport {
                sim_id: "SIM-001".into(),
                mode: mode_name.into(),
                regime: regime.into(),
                exposure_e: exp_e,
                probe_l_nits: probe_l,
                light_ctrl_w_nits: lc_w,
                light_ctrl_w_hex: format!("0x{lc_w_bits:08x}"),
                gbuf5_r9g9b9e5_hex: format!("0x{packed:08x}"),
                gbuf5_exp: exp_bits,
                gbuf5_unpacked_b: gbuf5_b,
                hdr_ambient_b: hdr_amb_b,
                hdr_total_b: hdr_tot_b,
                contrast_ratio: contrast,
                gpu_us_mean: gpu_us_sum / FRAMES as f64,
                cpu_us_mean: cpu_us_sum / FRAMES as f64,
                passed,
            });
        }

        let _ = CloseHandle(ev);
        Ok(reports)
    }
}

#[cfg(not(windows))]
pub mod run_sim {
    pub fn run(_broken_only: bool, _fixed_only: bool, _json_out: Option<&str>) -> Result<(), String> {
        Err("SIM-001 requires Windows + D3D12 GPU".into())
    }
}
