//! EXP-005: Bare-Metal RTX 5080 Memory Architecture, Coherency & GPU Timestamp Bandwidth Probe.
//!
//! Empirically measures the exact physical hardware laws governing console-to-PC UMA heaps:
//!   1. `DEFAULT` (GDDR7 L1 VRAM)
//!   2. `GPU_UPLOAD` (Agility SDK ReBAR L1 VRAM, WRITE_COMBINE)
//!   3. `OpenExistingHeapFromFileMapping` (SEC_COMMIT Win32 section, L0 Write-Back UMA)
//!   4. `OpenExistingHeapFromAddress1` on `SEC_RESERVE` + `VirtualAlloc(MEM_COMMIT)` + 2nd `MapViewOfFile` alias (exact `port.rs` path!)
//!   5. `OpenExistingHeapFromAddress1` on `MEM_PRIVATE` `VirtualAlloc` (exact `inplace.rs` path!)
//!
//! Verifies byte-exact CPU->GPU SRV and GPU UAV->CPU coherency, `VirtualProtect` freedom on guest view,
//! and measures BOTH CPU (seq write / strided write / read) AND GPU Compute Shader (SRV read / UAV write)
//! bandwidth in GB/s using real D3D12 hardware GPU timestamp queries (`D3D12_QUERY_TYPE_TIMESTAMP`).

#[cfg(windows)]
pub mod win_probe {
    use serde::Serialize;
    use std::ffi::c_void;
    use std::mem::{size_of, zeroed};
    use std::ptr;
    use std::time::Instant;

    use windows::core::{Interface, PCSTR, PCWSTR};
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
    use windows::Win32::Graphics::Direct3D::{ID3DBlob, D3D_FEATURE_LEVEL_12_0};
    use windows::Win32::Graphics::Direct3D12::*;
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_R32_TYPELESS, DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC};
    use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory4, DXGI_ADAPTER_FLAG_SOFTWARE};
    use windows::Win32::System::Memory::{
        CreateFileMappingW, MapViewOfFile, UnmapViewOfFile, FILE_MAP_ALL_ACCESS,
        MEMORY_MAPPED_VIEW_ADDRESS, PAGE_READWRITE as WIN_PAGE_READWRITE, SEC_COMMIT, SEC_RESERVE,
    };
    use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject, INFINITE};
    use windows_sys::Win32::System::Memory::{
        VirtualAlloc, VirtualFree, VirtualProtect, MEM_COMMIT, MEM_RELEASE, MEM_RESERVE,
        PAGE_READONLY, PAGE_READWRITE,
    };

    const POOL_MB: usize = 174; // exact main 32-bit world/constants pool (0xae00000)
    const POOL_BYTES: usize = POOL_MB * 1024 * 1024;
    const TEST_MB: usize = 64; // 64 MiB GPU compute read/write sweep
    const TEST_BYTES: usize = TEST_MB * 1024 * 1024;
    const ITERS: usize = 16;

    const CS_HLSL: &str = r#"
cbuffer Params : register(b0) {
    uint gNumVec4;
    uint gMode;    // 0 = SRV read-sum, 1 = UAV write pattern
    uint gMarker;
    uint gPad;
};
ByteAddressBuffer   gSrc : register(t0);
RWByteAddressBuffer gDst : register(u0);

[numthreads(256, 1, 1)]
void CSMain(uint3 tid : SV_DispatchThreadID) {
    uint idx = tid.x;
    uint stride = 256 * 1024; // 262,144 threads
    if (gMode == 0) {
        uint4 acc = uint4(0, 0, 0, 0);
        for (uint i = idx; i < gNumVec4; i += stride) {
            acc ^= gSrc.Load4(i * 16);
        }
        if (idx < 256) {
            gDst.Store4(idx * 16, acc);
        }
    } else {
        for (uint i = idx; i < gNumVec4; i += stride) {
            uint v = gMarker ^ i;
            gDst.Store4(i * 16, uint4(v, v + 1, v + 2, v + 3));
        }
    }
}
"#;

    #[derive(Serialize, Debug, Clone)]
    pub struct HeapProbeRow {
        pub name: String,
        pub supported: bool,
        pub error: Option<String>,
        pub open_ms: f64,
        pub cpu_seq_write_gbs: f64,
        pub cpu_stride_write_gbs: f64,
        pub cpu_read_gbs: f64,
        pub gpu_srv_read_gbs: f64,
        pub gpu_uav_write_gbs: f64,
        pub cpu_to_gpu_coherent: bool,
        pub gpu_uav_to_cpu_coherent: bool,
        pub guest_vp_allowed: bool,
    }

    #[derive(Serialize, Debug)]
    pub struct ProbeReport {
        pub adapter: String,
        pub gpu_upload_supported: bool,
        pub timestamp_freq_hz: u64,
        pub pool_mb: usize,
        pub test_mb: usize,
        pub rows: Vec<HeapProbeRow>,
    }

    fn compile_cs() -> Result<ID3DBlob, String> {
        unsafe {
            let mut blob: Option<ID3DBlob> = None;
            let mut err: Option<ID3DBlob> = None;
            let r = D3DCompile(
                CS_HLSL.as_ptr() as *const c_void,
                CS_HLSL.len(),
                PCSTR::null(),
                None,
                None,
                PCSTR(b"CSMain\0".as_ptr()),
                PCSTR(b"cs_5_1\0".as_ptr()),
                0,
                0,
                &mut blob,
                Some(&mut err),
            );
            if r.is_err() {
                let msg = err
                    .map(|b| {
                        String::from_utf8_lossy(std::slice::from_raw_parts(
                            b.GetBufferPointer() as *const u8,
                            b.GetBufferSize(),
                        ))
                        .to_string()
                    })
                    .unwrap_or_else(|| format!("{r:?}"));
                return Err(format!("D3DCompile CS: {msg}"));
            }
            Ok(blob.unwrap())
        }
    }

    fn measure_cpu_bw(ptr: *mut u8, bytes: usize) -> (f64, f64, f64) {
        if ptr.is_null() {
            return (0.0, 0.0, 0.0);
        }
        unsafe {
            // 1. Sequential 64-bit write (optimal for WC & WB)
            let count = bytes / 8;
            let p64 = ptr as *mut u64;
            let t0 = Instant::now();
            for rep in 0..4u64 {
                let base = rep.wrapping_mul(0x9e37_79b9_7f4a_7c15);
                for i in 0..count {
                    ptr::write(p64.add(i), base ^ (i as u64));
                }
            }
            let seq_s = t0.elapsed().as_secs_f64();
            let seq_gbs = (bytes as f64 * 4.0) / (seq_s * 1e9);

            // 2. Strided write (1 u64 per 64-byte cache line — simulates console engine random struct updates)
            let t1 = Instant::now();
            for rep in 0..4u64 {
                let base = rep.wrapping_mul(0x517c_c1b7_2722_0a95);
                let mut i = 0usize;
                while i < count {
                    ptr::write(p64.add(i), base ^ (i as u64));
                    i += 8;
                }
            }
            let str_s = t1.elapsed().as_secs_f64();
            // Logical cache-line footprint touched = bytes * 4
            let str_gbs = (bytes as f64 * 4.0) / (str_s * 1e9);

            // 3. CPU sequential read (tests catastrophic WC read penalty vs WB L1/L2/L3 read!)
            let read_bytes = (4 * 1024 * 1024).min(bytes); // 4 MiB so WC read doesn't hang for 10 seconds!
            let rcount = read_bytes / 8;
            let t2 = Instant::now();
            let mut sum = 0u64;
            for i in 0..rcount {
                sum = sum.wrapping_add(ptr::read_volatile(p64.add(i)));
            }
            std::hint::black_box(sum);
            let rd_s = t2.elapsed().as_secs_f64();
            let rd_gbs = (read_bytes as f64) / (rd_s * 1e9);
            (seq_gbs, str_gbs, rd_gbs)
        }
    }

    pub fn run_heap_probe(json_out: Option<&str>) -> Result<(), String> {
        unsafe {
            let factory: IDXGIFactory4 =
                CreateDXGIFactory1().map_err(|e| format!("CreateDXGIFactory1: {e}"))?;
            let mut device_opt = None;
            let mut adapter_name = String::from("Unknown");
            let mut i = 0;
            while let Ok(adapter) = factory.EnumAdapters1(i) {
                i += 1;
                let desc = adapter.GetDesc1().map_err(|e| format!("GetDesc1: {e}"))?;
                if (desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) != 0 {
                    continue;
                }
                let mut dev: Option<ID3D12Device> = None;
                if D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_12_0, &mut dev).is_ok() {
                    if let Some(d) = dev {
                        let end = desc.Description.iter().position(|&c| c == 0).unwrap_or(desc.Description.len());
                        adapter_name = String::from_utf16_lossy(&desc.Description[..end]);
                        device_opt = Some(d);
                        break;
                    }
                }
            }
            let device = device_opt.ok_or("No hardware D3D12 GPU found")?;

            let mut opt16: D3D12_FEATURE_DATA_D3D12_OPTIONS16 = zeroed();
            let gpu_upload_supported = device
                .CheckFeatureSupport(
                    D3D12_FEATURE_D3D12_OPTIONS16,
                    &mut opt16 as *mut _ as *mut c_void,
                    size_of::<D3D12_FEATURE_DATA_D3D12_OPTIONS16>() as u32,
                )
                .is_ok()
                && opt16.GPUUploadHeapSupported.as_bool();

            let queue: ID3D12CommandQueue = device
                .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                    Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
                    ..Default::default()
                })
                .map_err(|e| format!("CreateCommandQueue: {e}"))?;
            let ts_freq = queue.GetTimestampFrequency().map_err(|e| format!("GetTimestampFrequency: {e}"))?;

            let alloc: ID3D12CommandAllocator = device
                .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)
                .map_err(|e| format!("CreateCommandAllocator: {e}"))?;
            let list: ID3D12GraphicsCommandList = device
                .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None)
                .map_err(|e| format!("CreateCommandList: {e}"))?;
            list.Close().map_err(|e| format!("Close: {e}"))?;

            let fence: ID3D12Fence = device
                .CreateFence(0, D3D12_FENCE_FLAG_NONE)
                .map_err(|e| format!("CreateFence: {e}"))?;
            let fence_ev = CreateEventW(None, false, false, None).map_err(|e| format!("CreateEventW: {e}"))?;
            let mut fence_val = 0u64;

            // Compute Root Signature: b0 (4 root constants), t0 (SRV table), u0 (UAV table)
            let ranges = [
                D3D12_DESCRIPTOR_RANGE {
                    RangeType: D3D12_DESCRIPTOR_RANGE_TYPE_SRV,
                    NumDescriptors: 1,
                    BaseShaderRegister: 0,
                    RegisterSpace: 0,
                    OffsetInDescriptorsFromTableStart: 0,
                },
                D3D12_DESCRIPTOR_RANGE {
                    RangeType: D3D12_DESCRIPTOR_RANGE_TYPE_UAV,
                    NumDescriptors: 1,
                    BaseShaderRegister: 0,
                    RegisterSpace: 0,
                    OffsetInDescriptorsFromTableStart: 0,
                },
            ];
            let params = [
                D3D12_ROOT_PARAMETER {
                    ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
                    Anonymous: D3D12_ROOT_PARAMETER_0 {
                        Constants: D3D12_ROOT_CONSTANTS { ShaderRegister: 0, RegisterSpace: 0, Num32BitValues: 4 },
                    },
                    ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
                },
                D3D12_ROOT_PARAMETER {
                    ParameterType: D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE,
                    Anonymous: D3D12_ROOT_PARAMETER_0 {
                        DescriptorTable: D3D12_ROOT_DESCRIPTOR_TABLE {
                            NumDescriptorRanges: 1,
                            pDescriptorRanges: &ranges[0],
                        },
                    },
                    ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
                },
                D3D12_ROOT_PARAMETER {
                    ParameterType: D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE,
                    Anonymous: D3D12_ROOT_PARAMETER_0 {
                        DescriptorTable: D3D12_ROOT_DESCRIPTOR_TABLE {
                            NumDescriptorRanges: 1,
                            pDescriptorRanges: &ranges[1],
                        },
                    },
                    ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
                },
            ];
            let rs_desc = D3D12_ROOT_SIGNATURE_DESC {
                NumParameters: params.len() as u32,
                pParameters: params.as_ptr(),
                ..Default::default()
            };
            let mut rs_blob: Option<ID3DBlob> = None;
            D3D12SerializeRootSignature(&rs_desc, D3D_ROOT_SIGNATURE_VERSION_1, &mut rs_blob, None)
                .map_err(|e| format!("SerializeRS: {e}"))?;
            let rs_blob = rs_blob.unwrap();
            let root_sig: ID3D12RootSignature = device
                .CreateRootSignature(
                    0,
                    std::slice::from_raw_parts(rs_blob.GetBufferPointer() as *const u8, rs_blob.GetBufferSize()),
                )
                .map_err(|e| format!("CreateRS: {e}"))?;

            let cs_blob = compile_cs()?;
            let mut pso_desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(&root_sig),
                CS: D3D12_SHADER_BYTECODE {
                    pShaderBytecode: cs_blob.GetBufferPointer(),
                    BytecodeLength: cs_blob.GetBufferSize(),
                },
                ..Default::default()
            };
            let pso: ID3D12PipelineState =
                device.CreateComputePipelineState(&pso_desc).map_err(|e| format!("CreateComputePSO: {e}"))?;
            std::mem::forget(pso_desc.pRootSignature);

            // Descriptor heap (16 slots) + GPU Timestamp Query Heap (2 timestamps) + Readback buffer
            let desc_heap: ID3D12DescriptorHeap = device
                .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                    NumDescriptors: 16,
                    Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                    NodeMask: 0,
                })
                .map_err(|e| format!("CreateDescriptorHeap: {e}"))?;
            let inc = device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV) as usize;

            let mut qheap_opt: Option<ID3D12QueryHeap> = None;
            device
                .CreateQueryHeap(
                    &D3D12_QUERY_HEAP_DESC { Type: D3D12_QUERY_HEAP_TYPE_TIMESTAMP, Count: 4, NodeMask: 0 },
                    &mut qheap_opt,
                )
                .map_err(|e| format!("CreateQueryHeap: {e}"))?;
            let qheap = qheap_opt.unwrap();

            let make_buf = |htype: D3D12_HEAP_TYPE, bytes: usize, flags: D3D12_RESOURCE_FLAGS, state: D3D12_RESOURCE_STATES| -> Result<ID3D12Resource, String> {
                let desc = D3D12_RESOURCE_DESC {
                    Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                    Width: bytes as u64,
                    Height: 1,
                    DepthOrArraySize: 1,
                    MipLevels: 1,
                    Format: DXGI_FORMAT_UNKNOWN,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                    Flags: flags,
                    ..Default::default()
                };
                let mut out: Option<ID3D12Resource> = None;
                device
                    .CreateCommittedResource(
                        &D3D12_HEAP_PROPERTIES { Type: htype, ..Default::default() },
                        D3D12_HEAP_FLAG_NONE,
                        &desc,
                        state,
                        None,
                        &mut out,
                    )
                    .map_err(|e| format!("CreateCommittedResource({htype:?}): {e}"))?;
                Ok(out.unwrap())
            };

            let ts_rb = make_buf(D3D12_HEAP_TYPE_READBACK, 4096, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_DEST)?;
            let mut ts_ptr: *mut c_void = ptr::null_mut();
            ts_rb.Map(0, None, Some(&mut ts_ptr)).map_err(|e| format!("Map ts: {e}"))?;

            // Scratch UAV sink (for mode=0 SRV read-sum verification)
            let sink_buf = make_buf(
                D3D12_HEAP_TYPE_DEFAULT,
                65536,
                D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
                D3D12_RESOURCE_STATE_COMMON,
            )?;
            let sink_rb = make_buf(D3D12_HEAP_TYPE_READBACK, 65536, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_DEST)?;
            let mut sink_rb_ptr: *mut c_void = ptr::null_mut();
            sink_rb.Map(0, None, Some(&mut sink_rb_ptr)).map_err(|e| format!("Map sink_rb: {e}"))?;

            // Helper: run compute shader on `(src_res, dst_res)` and measure exact GPU ms via hardware timestamps
            let mut run_gpu_pass = |src: &ID3D12Resource, dst: &ID3D12Resource, mode: u32, tag: u32, iters: usize| -> Result<(f64, u32), String> {
                let cpu0 = desc_heap.GetCPUDescriptorHandleForHeapStart();
                let mut cpu1 = cpu0;
                cpu1.ptr += inc;

                let srv_d = D3D12_SHADER_RESOURCE_VIEW_DESC {
                    Format: DXGI_FORMAT_R32_TYPELESS,
                    ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
                    Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                    Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                        Buffer: D3D12_BUFFER_SRV {
                            FirstElement: 0,
                            NumElements: (TEST_BYTES / 4) as u32,
                            StructureByteStride: 0,
                            Flags: D3D12_BUFFER_SRV_FLAG_RAW,
                        },
                    },
                };
                device.CreateShaderResourceView(src, Some(&srv_d), cpu0);

                let uav_elems = if mode == 0 { 4096 / 4 } else { (TEST_BYTES / 4) as u32 };
                let uav_d = D3D12_UNORDERED_ACCESS_VIEW_DESC {
                    Format: DXGI_FORMAT_R32_TYPELESS,
                    ViewDimension: D3D12_UAV_DIMENSION_BUFFER,
                    Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
                        Buffer: D3D12_BUFFER_UAV {
                            FirstElement: 0,
                            NumElements: uav_elems,
                            StructureByteStride: 0,
                            CounterOffsetInBytes: 0,
                            Flags: D3D12_BUFFER_UAV_FLAG_RAW,
                        },
                    },
                };
                device.CreateUnorderedAccessView(dst, None, Some(&uav_d), cpu1);

                let gpu0 = desc_heap.GetGPUDescriptorHandleForHeapStart();
                let mut gpu1 = gpu0;
                gpu1.ptr += inc as u64;

                let _ = alloc.Reset();
                let _ = list.Reset(&alloc, Some(&pso));
                list.SetComputeRootSignature(&root_sig);
                list.SetDescriptorHeaps(&[Some(desc_heap.clone())]);
                let c: [u32; 4] = [(TEST_BYTES / 16) as u32, mode, tag, 0];
                list.SetComputeRoot32BitConstants(0, 4, c.as_ptr() as *const c_void, 0);
                list.SetComputeRootDescriptorTable(1, gpu0);
                list.SetComputeRootDescriptorTable(2, gpu1);

                // Warmup 1 dispatch before timestamp
                list.Dispatch(1024, 1, 1);
                let uav_b = D3D12_RESOURCE_BARRIER {
                    Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
                    Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
                    Anonymous: D3D12_RESOURCE_BARRIER_0 {
                        UAV: std::mem::ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER {
                            pResource: std::mem::transmute_copy(dst),
                        }),
                    },
                };
                list.ResourceBarrier(&[uav_b]);

                list.EndQuery(&qheap, D3D12_QUERY_TYPE_TIMESTAMP, 0);
                for _ in 0..iters {
                    list.Dispatch(1024, 1, 1);
                }
                list.EndQuery(&qheap, D3D12_QUERY_TYPE_TIMESTAMP, 1);
                list.ResolveQueryData(&qheap, D3D12_QUERY_TYPE_TIMESTAMP, 0, 2, &ts_rb, 0);
                if mode == 0 {
                    list.CopyBufferRegion(&sink_rb, 0, dst, 0, 4096);
                }
                list.Close().map_err(|e| format!("Close: {e}"))?;

                let cl: ID3D12CommandList = list.cast().unwrap();
                queue.ExecuteCommandLists(&[Some(cl)]);
                fence_val += 1;
                queue.Signal(&fence, fence_val).map_err(|e| format!("Signal: {e}"))?;
                if fence.GetCompletedValue() < fence_val {
                    fence.SetEventOnCompletion(fence_val, fence_ev).map_err(|e| format!("SetEvent: {e}"))?;
                    WaitForSingleObject(fence_ev, INFINITE);
                }
                let ts = std::slice::from_raw_parts(ts_ptr as *const u64, 2);
                let ticks = ts[1].saturating_sub(ts[0]);
                let secs = ticks as f64 / ts_freq as f64;
                let gbs = (TEST_BYTES as f64 * iters as f64) / (secs * 1e9);
                let first_u32 = ptr::read_volatile(sink_rb_ptr as *const u32);
                Ok((gbs, first_u32))
            };

            let mut rows = Vec::new();
            println!(
                "\n=== EXP-005: BARE-METAL RTX 5080 HEAP CAPABILITY & BANDWIDTH PROBE (Pool={} MiB, Sweep={} MiB x {}) ===",
                POOL_MB, TEST_MB, ITERS
            );
            println!(
                "Adapter={} | GPU_UPLOAD={} | TimestampFreq={} Hz",
                adapter_name, gpu_upload_supported, ts_freq
            );
            println!(
                "{:<34} | {:>5} | {:>7} | {:>8} | {:>8} | {:>8} | {:>8} | {:>8} | {:>4} | {:>4} | {:>4}",
                "Heap Architecture", "OK?", "OpenMs", "CPU_SeqW", "CPU_StrW", "CPU_Rd", "GPU_Read", "GPU_UAVW", "C->G", "G->C", "VP?"
            );
            println!("{}", "-".repeat(126));

            // ---- 1. DEFAULT GDDR7 VRAM (theoretical GPU ceiling reference) ----
            {
                let t0 = Instant::now();
                let res = make_buf(
                    D3D12_HEAP_TYPE_DEFAULT,
                    POOL_BYTES,
                    D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
                    D3D12_RESOURCE_STATE_COMMON,
                );
                let open_ms = t0.elapsed().as_secs_f64() * 1000.0;
                match res {
                    Ok(buf) => {
                        let (gpu_rd, _) = run_gpu_pass(&buf, &sink_buf, 0, 0, ITERS)?;
                        let (gpu_wr, _) = run_gpu_pass(&buf, &buf, 1, 0xA5A5_1234, ITERS)?;
                        rows.push(HeapProbeRow {
                            name: "1. DEFAULT (GDDR7 L1 VRAM)".into(),
                            supported: true,
                            error: None,
                            open_ms,
                            cpu_seq_write_gbs: 0.0,
                            cpu_stride_write_gbs: 0.0,
                            cpu_read_gbs: 0.0,
                            gpu_srv_read_gbs: gpu_rd,
                            gpu_uav_write_gbs: gpu_wr,
                            cpu_to_gpu_coherent: false,
                            gpu_uav_to_cpu_coherent: false,
                            guest_vp_allowed: false,
                        });
                    }
                    Err(e) => rows.push(HeapProbeRow {
                        name: "1. DEFAULT (GDDR7 L1 VRAM)".into(),
                        supported: false,
                        error: Some(e),
                        open_ms,
                        cpu_seq_write_gbs: 0.0,
                        cpu_stride_write_gbs: 0.0,
                        cpu_read_gbs: 0.0,
                        gpu_srv_read_gbs: 0.0,
                        gpu_uav_write_gbs: 0.0,
                        cpu_to_gpu_coherent: false,
                        gpu_uav_to_cpu_coherent: false,
                        guest_vp_allowed: false,
                    }),
                }
            }

            // ---- 2. GPU_UPLOAD (Agility SDK ReBAR L1 VRAM, WRITE_COMBINE) ----
            {
                let t0 = Instant::now();
                let res = if gpu_upload_supported {
                    make_buf(
                        D3D12_HEAP_TYPE_GPU_UPLOAD,
                        POOL_BYTES,
                        D3D12_RESOURCE_FLAG_NONE,
                        D3D12_RESOURCE_STATE_COMMON,
                    )
                } else {
                    Err("GPUUploadHeapSupported == false".into())
                };
                let open_ms = t0.elapsed().as_secs_f64() * 1000.0;
                match res {
                    Ok(buf) => {
                        let mut p: *mut c_void = ptr::null_mut();
                        let zr = D3D12_RANGE { Begin: 0, End: 0 };
                        buf.Map(0, Some(&zr), Some(&mut p)).map_err(|e| format!("Map GPU_UPLOAD: {e}"))?;
                        let ptr_u8 = p as *mut u8;
                        let (c_sw, c_str, c_rd) = measure_cpu_bw(ptr_u8, TEST_BYTES);
                        // Verify CPU->GPU coherency: write known tag
                        ptr::write_bytes(ptr_u8, 0, TEST_BYTES);
                        ptr::write(ptr_u8 as *mut u32, 0xDEAD_BEEF);
                        let (gpu_rd, got) = run_gpu_pass(&buf, &sink_buf, 0, 0, ITERS)?;
                        let c2g = got == 0xDEAD_BEEF;
                        // Test whether GPU_UPLOAD allows UAV
                        let uav_ok = make_buf(
                            D3D12_HEAP_TYPE_GPU_UPLOAD,
                            TEST_BYTES,
                            D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
                            D3D12_RESOURCE_STATE_COMMON,
                        );
                        let (gpu_wr, g2c) = if let Ok(ubuf) = uav_ok {
                            let mut up: *mut c_void = ptr::null_mut();
                            let _ = ubuf.Map(0, None, Some(&mut up));
                            let (bw, _) = run_gpu_pass(&ubuf, &ubuf, 1, 0xCAFE_BABE, ITERS).unwrap_or((0.0, 0));
                            let seen = if !up.is_null() { ptr::read_volatile(up as *const u32) == 0xCAFE_BABE } else { false };
                            ubuf.Unmap(0, None);
                            (bw, seen)
                        } else {
                            (0.0, false)
                        };
                        buf.Unmap(0, None);
                        rows.push(HeapProbeRow {
                            name: "2. GPU_UPLOAD (ReBAR L1 WC)".into(),
                            supported: true,
                            error: None,
                            open_ms,
                            cpu_seq_write_gbs: c_sw,
                            cpu_stride_write_gbs: c_str,
                            cpu_read_gbs: c_rd,
                            gpu_srv_read_gbs: gpu_rd,
                            gpu_uav_write_gbs: gpu_wr,
                            cpu_to_gpu_coherent: c2g,
                            gpu_uav_to_cpu_coherent: g2c,
                            guest_vp_allowed: false,
                        });
                    }
                    Err(e) => rows.push(HeapProbeRow {
                        name: "2. GPU_UPLOAD (ReBAR L1 WC)".into(),
                        supported: false,
                        error: Some(e),
                        open_ms,
                        cpu_seq_write_gbs: 0.0,
                        cpu_stride_write_gbs: 0.0,
                        cpu_read_gbs: 0.0,
                        gpu_srv_read_gbs: 0.0,
                        gpu_uav_write_gbs: 0.0,
                        cpu_to_gpu_coherent: false,
                        gpu_uav_to_cpu_coherent: false,
                        guest_vp_allowed: false,
                    }),
                }
            }

            // Helper to place buffer with ALLOW_CROSS_ADAPTER | ALLOW_UNORDERED_ACCESS
            let place_in_heap = |heap: &ID3D12Heap, bytes: usize| -> Result<ID3D12Resource, String> {
                let desc = D3D12_RESOURCE_DESC {
                    Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                    Alignment: 65536,
                    Width: bytes as u64,
                    Height: 1,
                    DepthOrArraySize: 1,
                    MipLevels: 1,
                    Format: DXGI_FORMAT_UNKNOWN,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                    Flags: D3D12_RESOURCE_FLAG_ALLOW_CROSS_ADAPTER | D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
                };
                let mut out: Option<ID3D12Resource> = None;
                device
                    .CreatePlacedResource(heap, 0, &desc, D3D12_RESOURCE_STATE_COMMON, None, &mut out)
                    .map_err(|e| format!("CreatePlacedResource: {e}"))?;
                Ok(out.unwrap())
            };

            // ---- 3. OpenExistingHeapFromFileMapping (SEC_COMMIT L0 Write-Back UMA!) ----
            {
                let sec = CreateFileMappingW(
                    HANDLE(-1isize as *mut c_void),
                    None,
                    WIN_PAGE_READWRITE | SEC_COMMIT,
                    0,
                    POOL_BYTES as u32,
                    PCWSTR::null(),
                )
                .map_err(|e| format!("CreateFileMappingW(SEC_COMMIT): {e}"))?;
                let view = MapViewOfFile(sec, FILE_MAP_ALL_ACCESS, 0, 0, POOL_BYTES).Value as *mut u8;
                let t0 = Instant::now();
                let res = device
                    .cast::<ID3D12Device3>()
                    .map_err(|e| format!("cast Dev3: {e}"))
                    .and_then(|d3| d3.OpenExistingHeapFromFileMapping::<ID3D12Heap>(sec).map_err(|e| format!("OpenFromFileMapping: {e}")))
                    .and_then(|h| place_in_heap(&h, POOL_BYTES).map(|b| (h, b)));
                let open_ms = t0.elapsed().as_secs_f64() * 1000.0;
                match res {
                    Ok((_h, buf)) => {
                        let (c_sw, c_str, c_rd) = measure_cpu_bw(view, TEST_BYTES);
                        ptr::write_bytes(view, 0, TEST_BYTES);
                        ptr::write(view as *mut u32, 0x1337_C0DE);
                        let (gpu_rd, got) = run_gpu_pass(&buf, &sink_buf, 0, 0, ITERS)?;
                        let c2g = got == 0x1337_C0DE;
                        let (gpu_wr, _) = run_gpu_pass(&buf, &buf, 1, 0x55AA_7788, ITERS)?;
                        let g2c = ptr::read_volatile(view as *const u32) == 0x55AA_7788;
                        let mut old = 0u32;
                        let vp_ok = VirtualProtect(view as *const c_void, 65536, PAGE_READONLY, &mut old) != 0;
                        if vp_ok {
                            VirtualProtect(view as *const c_void, 65536, PAGE_READWRITE, &mut old);
                        }
                        rows.push(HeapProbeRow {
                            name: "3. OpenExistingFromFileMapping (WB)".into(),
                            supported: true,
                            error: None,
                            open_ms,
                            cpu_seq_write_gbs: c_sw,
                            cpu_stride_write_gbs: c_str,
                            cpu_read_gbs: c_rd,
                            gpu_srv_read_gbs: gpu_rd,
                            gpu_uav_write_gbs: gpu_wr,
                            cpu_to_gpu_coherent: c2g,
                            gpu_uav_to_cpu_coherent: g2c,
                            guest_vp_allowed: vp_ok,
                        });
                    }
                    Err(e) => rows.push(HeapProbeRow {
                        name: "3. OpenExistingFromFileMapping (WB)".into(),
                        supported: false,
                        error: Some(e),
                        open_ms,
                        cpu_seq_write_gbs: 0.0,
                        cpu_stride_write_gbs: 0.0,
                        cpu_read_gbs: 0.0,
                        gpu_srv_read_gbs: 0.0,
                        gpu_uav_write_gbs: 0.0,
                        cpu_to_gpu_coherent: false,
                        gpu_uav_to_cpu_coherent: false,
                        guest_vp_allowed: false,
                    }),
                }
                let _ = UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS { Value: view as *mut c_void });
                let _ = CloseHandle(sec);
            }

            // ---- 4. EXACT port.rs PATH: SEC_RESERVE -> guest view + VirtualAlloc(MEM_COMMIT) -> 2nd alias view -> OpenExistingHeapFromAddress1! ----
            {
                let sec = CreateFileMappingW(
                    HANDLE(-1isize as *mut c_void),
                    None,
                    WIN_PAGE_READWRITE | SEC_RESERVE,
                    0,
                    POOL_BYTES as u32,
                    PCWSTR::null(),
                )
                .map_err(|e| format!("CreateFileMappingW(SEC_RESERVE): {e}"))?;
                let guest_view = MapViewOfFile(sec, FILE_MAP_ALL_ACCESS, 0, 0, POOL_BYTES).Value as *mut u8;
                // Commit all pages through guest view (just like xmem does when title maps pages!)
                let committed_ptr = VirtualAlloc(guest_view as *const c_void, POOL_BYTES, MEM_COMMIT, PAGE_READWRITE);
                let alias_view = MapViewOfFile(sec, FILE_MAP_ALL_ACCESS, 0, 0, POOL_BYTES).Value as *mut u8;

                let t0 = Instant::now();
                let res = if committed_ptr.is_null() || alias_view.is_null() {
                    Err("commit or alias MapViewOfFile failed".into())
                } else {
                    device
                        .cast::<ID3D12Device13>()
                        .map_err(|e| format!("cast Dev13: {e}"))
                        .and_then(|d13| {
                            d13.OpenExistingHeapFromAddress1::<ID3D12Heap>(alias_view as *const c_void, POOL_BYTES)
                                .map_err(|e| format!("OpenFromAddress1(port.rs alias): {e}"))
                        })
                        .and_then(|h| place_in_heap(&h, POOL_BYTES).map(|b| (h, b)))
                };
                let open_ms = t0.elapsed().as_secs_f64() * 1000.0;
                match res {
                    Ok((_h, buf)) => {
                        let (c_sw, c_str, c_rd) = measure_cpu_bw(guest_view, TEST_BYTES);
                        // Write through GUEST view, read through GPU on ALIAS view!
                        ptr::write_bytes(guest_view, 0, TEST_BYTES);
                        ptr::write(guest_view as *mut u32, 0xFACE_B00C);
                        let (gpu_rd, got) = run_gpu_pass(&buf, &sink_buf, 0, 0, ITERS)?;
                        let c2g = got == 0xFACE_B00C;
                        // GPU UAV writes to ALIAS view, CPU reads from GUEST view!
                        let (gpu_wr, _) = run_gpu_pass(&buf, &buf, 1, 0x9988_7766, ITERS)?;
                        let g2c = ptr::read_volatile(guest_view as *const u32) == 0x9988_7766;
                        // Can guest still VirtualProtect its OWN view without error 87?!
                        let mut old = 0u32;
                        let vp_ok = VirtualProtect(guest_view as *const c_void, 65536, PAGE_READONLY, &mut old) != 0;
                        if vp_ok {
                            VirtualProtect(guest_view as *const c_void, 65536, PAGE_READWRITE, &mut old);
                        }
                        rows.push(HeapProbeRow {
                            name: "4. port.rs Alias OpenFromAddr1 (WB)".into(),
                            supported: true,
                            error: None,
                            open_ms,
                            cpu_seq_write_gbs: c_sw,
                            cpu_stride_write_gbs: c_str,
                            cpu_read_gbs: c_rd,
                            gpu_srv_read_gbs: gpu_rd,
                            gpu_uav_write_gbs: gpu_wr,
                            cpu_to_gpu_coherent: c2g,
                            gpu_uav_to_cpu_coherent: g2c,
                            guest_vp_allowed: vp_ok,
                        });
                    }
                    Err(e) => rows.push(HeapProbeRow {
                        name: "4. port.rs Alias OpenFromAddr1 (WB)".into(),
                        supported: false,
                        error: Some(e),
                        open_ms,
                        cpu_seq_write_gbs: 0.0,
                        cpu_stride_write_gbs: 0.0,
                        cpu_read_gbs: 0.0,
                        gpu_srv_read_gbs: 0.0,
                        gpu_uav_write_gbs: 0.0,
                        cpu_to_gpu_coherent: false,
                        gpu_uav_to_cpu_coherent: false,
                        guest_vp_allowed: false,
                    }),
                }
                let _ = UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS { Value: alias_view as *mut c_void });
                let _ = UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS { Value: guest_view as *mut c_void });
                let _ = CloseHandle(sec);
            }

            // ---- 5. EXACT inplace.rs PATH: MEM_PRIVATE VirtualAlloc -> OpenExistingHeapFromAddress1 ----
            {
                let priv_ptr = VirtualAlloc(ptr::null(), POOL_BYTES, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) as *mut u8;
                let t0 = Instant::now();
                let res = if priv_ptr.is_null() {
                    Err("VirtualAlloc failed".into())
                } else {
                    device
                        .cast::<ID3D12Device13>()
                        .map_err(|e| format!("cast Dev13: {e}"))
                        .and_then(|d13| {
                            d13.OpenExistingHeapFromAddress1::<ID3D12Heap>(priv_ptr as *const c_void, POOL_BYTES)
                                .map_err(|e| format!("OpenFromAddress1(MEM_PRIVATE): {e}"))
                        })
                        .and_then(|h| place_in_heap(&h, POOL_BYTES).map(|b| (h, b)))
                };
                let open_ms = t0.elapsed().as_secs_f64() * 1000.0;
                match res {
                    Ok((_h, buf)) => {
                        let (c_sw, c_str, c_rd) = measure_cpu_bw(priv_ptr, TEST_BYTES);
                        ptr::write_bytes(priv_ptr, 0, TEST_BYTES);
                        ptr::write(priv_ptr as *mut u32, 0x1234_5678);
                        let (gpu_rd, got) = run_gpu_pass(&buf, &sink_buf, 0, 0, ITERS)?;
                        let c2g = got == 0x1234_5678;
                        let (gpu_wr, _) = run_gpu_pass(&buf, &buf, 1, 0xABCD_EF01, ITERS)?;
                        let g2c = ptr::read_volatile(priv_ptr as *const u32) == 0xABCD_EF01;
                        let mut old = 0u32;
                        let vp_ok = VirtualProtect(priv_ptr as *const c_void, 65536, PAGE_READONLY, &mut old) != 0;
                        if vp_ok {
                            VirtualProtect(priv_ptr as *const c_void, 65536, PAGE_READWRITE, &mut old);
                        }
                        rows.push(HeapProbeRow {
                            name: "5. inplace.rs Private Addr1 (WB)".into(),
                            supported: true,
                            error: None,
                            open_ms,
                            cpu_seq_write_gbs: c_sw,
                            cpu_stride_write_gbs: c_str,
                            cpu_read_gbs: c_rd,
                            gpu_srv_read_gbs: gpu_rd,
                            gpu_uav_write_gbs: gpu_wr,
                            cpu_to_gpu_coherent: c2g,
                            gpu_uav_to_cpu_coherent: g2c,
                            guest_vp_allowed: vp_ok,
                        });
                    }
                    Err(e) => rows.push(HeapProbeRow {
                        name: "5. inplace.rs Private Addr1 (WB)".into(),
                        supported: false,
                        error: Some(e),
                        open_ms,
                        cpu_seq_write_gbs: 0.0,
                        cpu_stride_write_gbs: 0.0,
                        cpu_read_gbs: 0.0,
                        gpu_srv_read_gbs: 0.0,
                        gpu_uav_write_gbs: 0.0,
                        cpu_to_gpu_coherent: false,
                        gpu_uav_to_cpu_coherent: false,
                        guest_vp_allowed: false,
                    }),
                }
                if !priv_ptr.is_null() {
                    VirtualFree(priv_ptr as *mut c_void, 0, MEM_RELEASE);
                }
            }

            for r in &rows {
                println!(
                    "{:<34} | {:>5} | {:>7.2} | {:>6.2}GB | {:>6.2}GB | {:>6.2}GB | {:>6.1}GB | {:>6.1}GB | {:>4} | {:>4} | {:>4}",
                    r.name,
                    if r.supported { "YES" } else { "NO" },
                    r.open_ms,
                    r.cpu_seq_write_gbs,
                    r.cpu_stride_write_gbs,
                    r.cpu_read_gbs,
                    r.gpu_srv_read_gbs,
                    r.gpu_uav_write_gbs,
                    if r.cpu_to_gpu_coherent { "OK" } else { "-" },
                    if r.gpu_uav_to_cpu_coherent { "OK" } else { "-" },
                    if r.guest_vp_allowed { "YES" } else { "NO" },
                );
                if let Some(ref e) = r.error {
                    println!("   ERR: {e}");
                }
            }

            if let Some(path) = json_out {
                let rep = ProbeReport {
                    adapter: adapter_name,
                    gpu_upload_supported,
                    timestamp_freq_hz: ts_freq,
                    pool_mb: POOL_MB,
                    test_mb: TEST_MB,
                    rows,
                };
                std::fs::write(path, serde_json::to_string_pretty(&rep).unwrap()).map_err(|e| format!("write json: {e}"))?;
                println!("Wrote EXP-005 probe JSON to {path}");
            }

            let _ = CloseHandle(fence_ev);
            Ok(())
        }
    }
}
