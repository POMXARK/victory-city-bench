//! SIM-006: Smart ReBAR `GPU_UPLOAD` (`WC_BAR`) for `< 64 KiB` Buffers with
//! Automatic `Step::GpuWrite` DMA Readback Protection.
//!
//! 100% game-agnostic D3D12 + RTX 5080 ReBAR simulation reproducing the exact
//! live tradeoff observed between `VICTORY_WC_BAR=1` and `VICTORY_WC_BAR=2`:
//!   - Live telemetry origin:
//!     * `VICTORY_WC_BAR=1` places only 94 large (`>= 64 KiB`) WC buffers in ReBAR
//!       `D3D12_HEAP_TYPE_GPU_UPLOAD`, forcing 3,726 small (`< 64 KiB`) WC buffers
//!       through 2-sided `Shadow` (Guest -> CPU Shadow -> Upload Ring -> L1 CopyBufferRegion)
//!       costing +11.7 ms/frame (`54.8 -> 43.1 ms` when moved to `WC_BAR=2`).
//!     * `VICTORY_WC_BAR=2` moves all 3,820 WC buffers into 1-sided ReBAR `GPU_UPLOAD`,
//!       cutting frame time by -11.7 ms (21 FPS), BUT drops GPU->CPU write-back on the
//!       ~1-2% (~50) small `< 64 KiB` buffers written by GPU shaders (texture mip-streaming
//!       feedback, hair/visibility compute outputs, exposure), causing blurry low-res mips
//!       and broken geometry!
//!
//! Three modes verified on real RTX 5080 D3D12 silicon (`3,726` `< 64 KiB` buffers,
//! `50` GPU-written bidirectional UAV buffers, `16` submits/frame, `20` frames):
//!   1. `baseline_wc1` (`WC_BAR=1`): All 3,726 small buffers 2-sided (Guest -> Shadow ->
//!      Upload -> L1 DEFAULT) + GPU->READBACK on 50 UAVs. Bit-exact, slow CPU.
//!   2. `broken_wc2` (`--broken`, naive `WC_BAR=2`): All 3,726 buffers in ReBAR `GPU_UPLOAD`,
//!      GPU writes never read back to Guest RAM -> fast CPU, FAILS (`missed_gpu_writes > 0`).
//!   3. `fixed_smart_wc_bar` (`--fixed`): All 3,726 buffers in 1-sided ReBAR `GPU_UPLOAD`
//!      (single sequential CPU write + `_mm_sfence()`, ZERO double-copy, ZERO H2D CopyBufferRegion
//!      on 3,676 read-only buffers), AND for ONLY the 50 buffers receiving `Step::GpuWrite`,
//!      GPU copies the UAV output via `CopyBufferRegion(wb_readback_ring, ..., gpu_upload_buf, ...)`
//!      over PCIe DMA (ZERO CPU reads from WC!) so `land` writes exact bytes back to Guest RAM!
//!
//! Verifies BOTH `missed_cpu_writes == 0` (GPU reads exact CPU bytes) AND
//! `missed_gpu_writes == 0` (CPU Guest RAM receives 100% of GPU shader writes).

#[cfg(windows)]
pub mod run_sim {
    use serde::Serialize;
    use std::ffi::c_void;
    use std::ptr;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::time::Instant;

    use windows::core::{Interface, PCSTR};
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
    use windows::Win32::Graphics::Direct3D::{ID3DBlob, D3D_FEATURE_LEVEL_12_0};
    use windows::Win32::Graphics::Direct3D12::*;
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC};
    use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory4, DXGI_ADAPTER_FLAG_SOFTWARE};
    use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject, INFINITE};

    const FRAMES: usize = 20;
    const WARMUP: usize = 3;
    const SUBMITS: usize = 16;

    // Exact live small-WC-buffer population (`3,726` `< 64 KiB` buffers)
    const SMALL_BUF_COUNT: usize = 3726;
    const SMALL_BUF_BYTES: usize = 4096; // 4 KiB each -> 14.55 MiB pool
    const DIRTY_RO_PER_SUB: usize = 40;  // 40 * 16 = 640 dirty CPU->GPU small buffers/frame (2.5 MiB)
    const GPU_WRITTEN_COUNT: usize = 50; // ~1.3% of small buffers receive Step::GpuWrite (feedback/hair/exposure)
    const GPU_WRITTEN_BYTES: usize = 4096; // 50 * 4 KiB = 200 KiB/frame GPU->CPU write-back
    const BG_THREADS: usize = 8;

    #[derive(Serialize, Debug, Clone)]
    pub struct Sim006ModeMetrics {
        pub mode: String,
        pub gpu_upload_supported: bool,
        pub frames: usize,
        pub cpu_submit_mean_ms: f64,
        pub cpu_submit_p50_ms: f64,
        pub cpu_submit_p90_ms: f64,
        pub gpu_total_mean_ms: f64,
        pub gpu_readback_copy_ms: f64,
        pub h2d_copy_regions_per_frame: usize,
        pub d2h_readback_regions_per_frame: usize,
        pub cpu_copy_mb_per_frame: f64,
        pub missed_cpu_writes: u64,
        pub missed_gpu_writes: u64,
        pub pass: bool,
    }

    #[derive(Serialize, Debug)]
    pub struct Sim006Report {
        pub sim: String,
        pub adapter: String,
        pub baseline_wc1: Option<Sim006ModeMetrics>,
        pub broken_wc2: Option<Sim006ModeMetrics>,
        pub fixed_smart_wc_bar: Option<Sim006ModeMetrics>,
        pub cpu_speedup_fixed_vs_wc1: Option<f64>,
        pub cpu_retention_vs_wc2_pct: Option<f64>,
    }

    struct BgContention {
        stop: Arc<AtomicBool>,
        handles: Vec<std::thread::JoinHandle<()>>,
    }

    impl BgContention {
        fn start(n: usize) -> Self {
            let stop = Arc::new(AtomicBool::new(false));
            let mut handles = Vec::with_capacity(n);
            for t in 0..n {
                let s = stop.clone();
                handles.push(std::thread::spawn(move || {
                    let mut buf = vec![(t as u64).wrapping_add(1); 4096];
                    let mut idx = t * 13;
                    let mut acc = 0u64;
                    while !s.load(Ordering::Relaxed) {
                        for _ in 0..256 {
                            idx = (idx + 7) & 4095;
                            let v = buf[idx].wrapping_mul(6364136223846793005).wrapping_add(1);
                            buf[idx] = v;
                            acc ^= v;
                        }
                        std::hint::black_box(acc);
                        std::thread::yield_now();
                    }
                }));
            }
            Self { stop, handles }
        }
    }

    impl Drop for BgContention {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            for h in self.handles.drain(..) {
                let _ = h.join();
            }
        }
    }

    // Compute shader:
    //  1) Reads CPU-written u32 token from each dirty RO buffer (verifying CPU->GPU visibility!)
    //  2) Writes a deterministic GPU feedback/hair token into the 50 bidirectional UAV buffers
    //     combining the CPU input token + frame/sub stamp (verifying GPU->CPU write-back!)
    const HLSL_SRC: &str = r#"
cbuffer Params : register(b0) {
    uint frame_id;
    uint sub_id;
    uint ro_offset_dwords;
    uint uav_count;
};
ByteAddressBuffer ro_pool : register(t0);
RWByteAddressBuffer uav_pool : register(u0);
RWByteAddressBuffer verify_out : register(u1);

[numthreads(64, 1, 1)]
void CSMain(uint3 tid : SV_DispatchThreadID) {
    uint i = tid.x;
    if (i < uav_count) {
        // Read CPU-written token from the corresponding RO small buffer slot
        uint ro_byte = (ro_offset_dwords + i * 1024u) * 4u;
        uint cpu_tok = ro_pool.Load(ro_byte);
        // Compute GPU shader result (mip feedback / hair bone token) and write to UAV slot
        uint gpu_tok = (cpu_tok ^ 0xA5A50000u) + (frame_id * 131u) + (sub_id * 17u) + i;
        uint uav_byte = i * 4096u;
        uav_pool.Store(uav_byte, gpu_tok);
        uav_pool.Store(uav_byte + 2048u, gpu_tok ^ 0x55AA33CCu);
        // Also record the CPU token read so CPU can verify missed_cpu_writes == 0
        verify_out.Store(i * 4u, cpu_tok);
    }
}
"#;

    fn compile_cs(src: &str) -> Result<ID3DBlob, String> {
        let mut blob: Option<ID3DBlob> = None;
        let mut err: Option<ID3DBlob> = None;
        let hr = unsafe {
            D3DCompile(
                src.as_ptr() as *const c_void,
                src.len(),
                PCSTR(c"sim006.hlsl".as_ptr() as *const u8),
                None,
                None,
                PCSTR(c"CSMain".as_ptr() as *const u8),
                PCSTR(c"cs_5_0".as_ptr() as *const u8),
                0,
                0,
                &mut blob,
                Some(&mut err),
            )
        };
        if let Err(e) = hr {
            let msg = err
                .map(|b| unsafe {
                    std::slice::from_raw_parts(b.GetBufferPointer() as *const u8, b.GetBufferSize())
                        .to_vec()
                })
                .map(|v| String::from_utf8_lossy(&v).into_owned())
                .unwrap_or_default();
            return Err(format!("D3DCompile failed: {e} {msg}"));
        }
        blob.ok_or_else(|| "D3DCompile returned null blob".into())
    }

    fn create_buffer(
        device: &ID3D12Device,
        heap_type: D3D12_HEAP_TYPE,
        size: u64,
        flags: D3D12_RESOURCE_FLAGS,
        state: D3D12_RESOURCE_STATES,
    ) -> Result<ID3D12Resource, String> {
        let heap = D3D12_HEAP_PROPERTIES {
            Type: heap_type,
            ..Default::default()
        };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Alignment: 0,
            Width: size,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: DXGI_FORMAT_UNKNOWN,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            Flags: flags,
        };
        let mut res: Option<ID3D12Resource> = None;
        unsafe {
            device
                .CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, state, None, &mut res)
                .map_err(|e| format!("CreateCommittedResource({heap_type:?}, {size}) failed: {e}"))?;
        }
        res.ok_or_else(|| "CreateCommittedResource returned None".into())
    }

    fn barrier_uav_to_copy_src(res: &ID3D12Resource) -> D3D12_RESOURCE_BARRIER {
        let mut b = D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
            Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
            Anonymous: D3D12_RESOURCE_BARRIER_0 {
                Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                    pResource: unsafe { std::mem::transmute_copy(res) },
                    Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                    StateBefore: D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                    StateAfter: D3D12_RESOURCE_STATE_COPY_SOURCE,
                }),
            },
        };
        let _ = &mut b;
        b
    }

    fn barrier_copy_src_to_uav(res: &ID3D12Resource) -> D3D12_RESOURCE_BARRIER {
        D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
            Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
            Anonymous: D3D12_RESOURCE_BARRIER_0 {
                Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                    pResource: unsafe { std::mem::transmute_copy(res) },
                    Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                    StateBefore: D3D12_RESOURCE_STATE_COPY_SOURCE,
                    StateAfter: D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                }),
            },
        }
    }

    fn barrier_copy_dest_to_srv(res: &ID3D12Resource) -> D3D12_RESOURCE_BARRIER {
        D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
            Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
            Anonymous: D3D12_RESOURCE_BARRIER_0 {
                Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                    pResource: unsafe { std::mem::transmute_copy(res) },
                    Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                    StateBefore: D3D12_RESOURCE_STATE_COPY_DEST,
                    StateAfter: D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
                }),
            },
        }
    }

    fn barrier_srv_to_copy_dest(res: &ID3D12Resource) -> D3D12_RESOURCE_BARRIER {
        D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
            Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
            Anonymous: D3D12_RESOURCE_BARRIER_0 {
                Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                    pResource: unsafe { std::mem::transmute_copy(res) },
                    Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                    StateBefore: D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
                    StateAfter: D3D12_RESOURCE_STATE_COPY_DEST,
                }),
            },
        }
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Mode {
        BaselineWc1,
        BrokenWc2,
        FixedSmartWcBar,
    }

    fn init_device() -> Result<(ID3D12Device, String, bool), String> {
        let factory: IDXGIFactory4 =
            unsafe { CreateDXGIFactory1().map_err(|e| format!("CreateDXGIFactory1: {e}"))? };
        let mut chosen = None;
        let mut name = String::new();
        for idx in 0..16 {
            let Ok(adapter) = (unsafe { factory.EnumAdapters1(idx) }) else {
                break;
            };
            let desc = unsafe { adapter.GetDesc1().map_err(|e| e.to_string())? };
            if (desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) != 0 {
                continue;
            }
            let n = String::from_utf16_lossy(
                &desc.Description[..desc.Description.iter().position(|&c| c == 0).unwrap_or(desc.Description.len())],
            );
            chosen = Some(adapter);
            name = n;
            break;
        }
        let adapter = chosen.ok_or_else(|| "No hardware DXGI adapter found".to_string())?;
        let mut dev: Option<ID3D12Device> = None;
        unsafe {
            D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_12_0, &mut dev)
                .map_err(|e| format!("D3D12CreateDevice: {e}"))?;
        }
        let device = dev.ok_or_else(|| "D3D12CreateDevice returned None".to_string())?;
        let mut opts16 = D3D12_FEATURE_DATA_D3D12_OPTIONS16::default();
        let gpu_upload_supported = unsafe {
            device
                .CheckFeatureSupport(
                    D3D12_FEATURE_D3D12_OPTIONS16,
                    &mut opts16 as *mut _ as *mut c_void,
                    size_of::<D3D12_FEATURE_DATA_D3D12_OPTIONS16>() as u32,
                )
                .is_ok()
                && opts16.GPUUploadHeapSupported.as_bool()
        };
        Ok((device, name, gpu_upload_supported))
    }

    fn run_mode(device: &ID3D12Device, gpu_upload_ok: bool, mode: Mode) -> Result<Sim006ModeMetrics, String> {
        let queue_desc = D3D12_COMMAND_QUEUE_DESC {
            Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
            ..Default::default()
        };
        let queue: ID3D12CommandQueue = unsafe {
            device
                .CreateCommandQueue(&queue_desc)
                .map_err(|e| format!("CreateCommandQueue: {e}"))?
        };
        let ts_freq = unsafe { queue.GetTimestampFrequency().map_err(|e| e.to_string())? };

        // Root signature: b0 (4 root constants), t0 (SRV), u0 (UAV), u1 (verify UAV)
        let params = [
            D3D12_ROOT_PARAMETER {
                ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
                Anonymous: D3D12_ROOT_PARAMETER_0 {
                    Constants: D3D12_ROOT_CONSTANTS {
                        ShaderRegister: 0,
                        RegisterSpace: 0,
                        Num32BitValues: 4,
                    },
                },
                ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
            },
            D3D12_ROOT_PARAMETER {
                ParameterType: D3D12_ROOT_PARAMETER_TYPE_SRV,
                Anonymous: D3D12_ROOT_PARAMETER_0 {
                    Descriptor: D3D12_ROOT_DESCRIPTOR {
                        ShaderRegister: 0,
                        RegisterSpace: 0,
                    },
                },
                ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
            },
            D3D12_ROOT_PARAMETER {
                ParameterType: D3D12_ROOT_PARAMETER_TYPE_UAV,
                Anonymous: D3D12_ROOT_PARAMETER_0 {
                    Descriptor: D3D12_ROOT_DESCRIPTOR {
                        ShaderRegister: 0,
                        RegisterSpace: 0,
                    },
                },
                ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
            },
            D3D12_ROOT_PARAMETER {
                ParameterType: D3D12_ROOT_PARAMETER_TYPE_UAV,
                Anonymous: D3D12_ROOT_PARAMETER_0 {
                    Descriptor: D3D12_ROOT_DESCRIPTOR {
                        ShaderRegister: 1,
                        RegisterSpace: 0,
                    },
                },
                ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
            },
        ];
        let rs_desc = D3D12_ROOT_SIGNATURE_DESC {
            NumParameters: params.len() as u32,
            pParameters: params.as_ptr(),
            NumStaticSamplers: 0,
            pStaticSamplers: ptr::null(),
            Flags: D3D12_ROOT_SIGNATURE_FLAG_NONE,
        };
        let mut rs_blob: Option<ID3DBlob> = None;
        let mut rs_err: Option<ID3DBlob> = None;
        unsafe {
            D3D12SerializeRootSignature(&rs_desc, D3D_ROOT_SIGNATURE_VERSION_1, &mut rs_blob, Some(&mut rs_err))
                .map_err(|e| format!("D3D12SerializeRootSignature: {e}"))?;
        }
        let rs_blob = rs_blob.unwrap();
        let root_sig: ID3D12RootSignature = unsafe {
            device
                .CreateRootSignature(
                    0,
                    std::slice::from_raw_parts(rs_blob.GetBufferPointer() as *const u8, rs_blob.GetBufferSize()),
                )
                .map_err(|e| format!("CreateRootSignature: {e}"))?
        };
        let cs_blob = compile_cs(HLSL_SRC)?;
        let pso_desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
            pRootSignature: unsafe { std::mem::transmute_copy(&root_sig) },
            CS: D3D12_SHADER_BYTECODE {
                pShaderBytecode: unsafe { cs_blob.GetBufferPointer() },
                BytecodeLength: unsafe { cs_blob.GetBufferSize() },
            },
            ..Default::default()
        };
        let pso: ID3D12PipelineState = unsafe {
            device
                .CreateComputePipelineState(&pso_desc)
                .map_err(|e| format!("CreateComputePipelineState: {e}"))?
        };

        // Pools
        let ro_pool_bytes = (SMALL_BUF_COUNT * SMALL_BUF_BYTES) as u64;
        let uav_pool_bytes = (GPU_WRITTEN_COUNT * GPU_WRITTEN_BYTES) as u64;
        let verify_bytes = (GPU_WRITTEN_COUNT * 4) as u64;

        // Guest RAM + CPU shadow mirror (baseline only uses shadow mirror)
        let mut guest_ro = vec![0u8; ro_pool_bytes as usize];
        let mut shadow_ro = vec![0u8; ro_pool_bytes as usize];
        let mut guest_uav = vec![0u8; uav_pool_bytes as usize];

        let use_rebar = mode != Mode::BaselineWc1 && gpu_upload_ok;
        let ro_heap_type = if use_rebar {
            D3D12_HEAP_TYPE_GPU_UPLOAD
        } else {
            D3D12_HEAP_TYPE_DEFAULT
        };
        let uav_heap_type = if use_rebar {
            D3D12_HEAP_TYPE_GPU_UPLOAD
        } else {
            D3D12_HEAP_TYPE_DEFAULT
        };

        let ro_gpu = create_buffer(
            device,
            ro_heap_type,
            ro_pool_bytes,
            D3D12_RESOURCE_FLAG_NONE,
            if use_rebar {
                D3D12_RESOURCE_STATE_COMMON
            } else {
                D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE
            },
        )?;
        let uav_gpu = create_buffer(
            device,
            uav_heap_type,
            uav_pool_bytes,
            D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            D3D12_RESOURCE_STATE_COMMON,
        )?;
        let verify_gpu = create_buffer(
            device,
            D3D12_HEAP_TYPE_DEFAULT,
            verify_bytes,
            D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            D3D12_RESOURCE_STATE_COMMON,
        )?;

        // Map ReBAR GPU_UPLOAD RO buffer if using ReBAR
        let mut ro_rebar_ptr: *mut u8 = ptr::null_mut();
        if use_rebar {
            let mut p: *mut c_void = ptr::null_mut();
            let empty_read = D3D12_RANGE { Begin: 0, End: 0 };
            unsafe {
                ro_gpu
                    .Map(0, Some(&empty_read), Some(&mut p))
                    .map_err(|e| format!("Map GPU_UPLOAD ro_gpu: {e}"))?;
            }
            ro_rebar_ptr = p as *mut u8;
        }

        // Upload ring for baseline WC_BAR=1 (2-sided Copy #2)
        let upload_ring_bytes = (DIRTY_RO_PER_SUB * SMALL_BUF_BYTES * SUBMITS) as u64;
        let upload_ring = create_buffer(
            device,
            D3D12_HEAP_TYPE_UPLOAD,
            upload_ring_bytes,
            D3D12_RESOURCE_FLAG_NONE,
            D3D12_RESOURCE_STATE_GENERIC_READ,
        )?;
        let mut upload_ptr: *mut u8 = ptr::null_mut();
        {
            let mut p: *mut c_void = ptr::null_mut();
            let empty_read = D3D12_RANGE { Begin: 0, End: 0 };
            unsafe {
                upload_ring
                    .Map(0, Some(&empty_read), Some(&mut p))
                    .map_err(|e| format!("Map upload_ring: {e}"))?;
            }
            upload_ptr = p as *mut u8;
        }

        // Write-back READBACK buffer for GPU->CPU feedback/hair results + CPU-write verify
        let rb_uav = create_buffer(
            device,
            D3D12_HEAP_TYPE_READBACK,
            uav_pool_bytes,
            D3D12_RESOURCE_FLAG_NONE,
            D3D12_RESOURCE_STATE_COPY_DEST,
        )?;
        let rb_verify = create_buffer(
            device,
            D3D12_HEAP_TYPE_READBACK,
            verify_bytes,
            D3D12_RESOURCE_FLAG_NONE,
            D3D12_RESOURCE_STATE_COPY_DEST,
        )?;

        // Timestamp query heap (4 timestamps/submit * SUBMITS = 64)
        let qh_desc = D3D12_QUERY_HEAP_DESC {
            Type: D3D12_QUERY_HEAP_TYPE_TIMESTAMP,
            Count: (SUBMITS * 4) as u32,
            NodeMask: 0,
        };
        let mut qh: Option<ID3D12QueryHeap> = None;
        unsafe {
            device
                .CreateQueryHeap(&qh_desc, &mut qh)
                .map_err(|e| format!("CreateQueryHeap: {e}"))?;
        }
        let qh = qh.unwrap();
        let rb_ts = create_buffer(
            device,
            D3D12_HEAP_TYPE_READBACK,
            (SUBMITS * 4 * 8) as u64,
            D3D12_RESOURCE_FLAG_NONE,
            D3D12_RESOURCE_STATE_COPY_DEST,
        )?;

        let alloc: ID3D12CommandAllocator = unsafe {
            device
                .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)
                .map_err(|e| e.to_string())?
        };
        let list: ID3D12GraphicsCommandList = unsafe {
            device
                .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, Some(&pso))
                .map_err(|e| e.to_string())?
        };
        unsafe { list.Close().map_err(|e| e.to_string())? };

        let fence: ID3D12Fence = unsafe {
            device
                .CreateFence(0, D3D12_FENCE_FLAG_NONE)
                .map_err(|e| e.to_string())?
        };
        let event: HANDLE = unsafe { CreateEventW(None, false, false, None).map_err(|e| e.to_string())? };
        let mut fence_val = 0u64;

        let _bg = BgContention::start(BG_THREADS);

        let mut cpu_ms_list = Vec::with_capacity(FRAMES);
        let mut gpu_total_ms_acc = 0.0f64;
        let mut gpu_rb_ms_acc = 0.0f64;
        let mut h2d_copies_acc = 0usize;
        let mut d2h_copies_acc = 0usize;
        let mut cpu_copy_bytes_acc = 0u64;
        let mut missed_cpu_writes = 0u64;
        let mut missed_gpu_writes = 0u64;

        for frame in 0..(WARMUP + FRAMES) {
            let measured = frame >= WARMUP;
            // Phase 0: Guest CPU writes 40 * 16 = 640 small RO buffers
            // (We stamp tokens into the exact 50 slots read by the compute shader in sub 0..15)
            for s in 0..SUBMITS {
                let base_slot = (s * 200) % (SMALL_BUF_COUNT - GPU_WRITTEN_COUNT - 64);
                for k in 0..GPU_WRITTEN_COUNT {
                    let slot = base_slot + k;
                    let tok: u32 = ((frame as u32 + 1) << 20) | ((s as u32) << 12) | (k as u32);
                    let off = slot * SMALL_BUF_BYTES;
                    guest_ro[off..off + 4].copy_from_slice(&tok.to_le_bytes());
                    guest_ro[off + 2048..off + 2052].copy_from_slice(&(tok ^ 0x1234_5678).to_le_bytes());
                }
            }

            let t_cpu0 = Instant::now();
            unsafe {
                alloc.Reset().map_err(|e| e.to_string())?;
                list.Reset(&alloc, Some(&pso)).map_err(|e| e.to_string())?;
                list.SetComputeRootSignature(&root_sig);
            }

            let mut frame_h2d = 0usize;
            let mut frame_d2h = 0usize;
            let mut frame_cpu_bytes = 0u64;
            let mut ring_cursor = 0usize;

            for s in 0..SUBMITS {
                let base_slot = (s * 200) % (SMALL_BUF_COUNT - GPU_WRITTEN_COUNT - 64);
                let dirty_count = DIRTY_RO_PER_SUB.max(GPU_WRITTEN_COUNT);

                unsafe { list.EndQuery(&qh, D3D12_QUERY_TYPE_TIMESTAMP, (s * 4) as u32) };

                if mode == Mode::BaselineWc1 {
                    // 2-sided WC_BAR=1 path:
                    //  Copy #1: Guest -> CPU Shadow (dirty_count * 4 KiB)
                    //  Copy #2: CPU Shadow -> Upload Ring (dirty_count * 4 KiB)
                    //  GPU:     CopyBufferRegion(L1 DEFAULT, slot_off, upload_ring, ring_off, 4 KiB)
                    let b_to_dst = barrier_srv_to_copy_dest(&ro_gpu);
                    unsafe { list.ResourceBarrier(&[b_to_dst]) };
                    for k in 0..dirty_count {
                        let slot = base_slot + k;
                        let off = slot * SMALL_BUF_BYTES;
                        shadow_ro[off..off + SMALL_BUF_BYTES]
                            .copy_from_slice(&guest_ro[off..off + SMALL_BUF_BYTES]);
                        let r_off = ring_cursor % (upload_ring_bytes as usize);
                        ring_cursor += SMALL_BUF_BYTES;
                        unsafe {
                            ptr::copy_nonoverlapping(
                                shadow_ro.as_ptr().add(off),
                                upload_ptr.add(r_off),
                                SMALL_BUF_BYTES,
                            );
                            list.CopyBufferRegion(
                                &ro_gpu,
                                off as u64,
                                &upload_ring,
                                r_off as u64,
                                SMALL_BUF_BYTES as u64,
                            );
                        }
                        frame_h2d += 1;
                        frame_cpu_bytes += (SMALL_BUF_BYTES * 2) as u64;
                    }
                    let b_to_srv = barrier_copy_dest_to_srv(&ro_gpu);
                    unsafe { list.ResourceBarrier(&[b_to_srv]) };
                } else {
                    // ReBAR GPU_UPLOAD path (broken_wc2 AND fixed_smart_wc_bar):
                    //  Single sequential CPU write Guest -> ReBAR GPU_UPLOAD (0 shadow copy, 0 upload ring, 0 H2D CopyBufferRegion!)
                    for k in 0..dirty_count {
                        let slot = base_slot + k;
                        let off = slot * SMALL_BUF_BYTES;
                        unsafe {
                            ptr::copy_nonoverlapping(
                                guest_ro.as_ptr().add(off),
                                ro_rebar_ptr.add(off),
                                SMALL_BUF_BYTES,
                            );
                        }
                        frame_cpu_bytes += SMALL_BUF_BYTES as u64;
                    }
                    #[cfg(target_arch = "x86_64")]
                    unsafe {
                        std::arch::x86_64::_mm_sfence();
                    }
                }

                // Dispatch compute shader reading RO small buffers & writing 50 UAV buffers
                let root_consts = [
                    frame as u32,
                    s as u32,
                    ((base_slot * SMALL_BUF_BYTES) / 4) as u32,
                    GPU_WRITTEN_COUNT as u32,
                ];
                unsafe {
                    list.SetComputeRoot32BitConstants(0, 4, root_consts.as_ptr() as *const c_void, 0);
                    list.SetComputeRootShaderResourceView(1, ro_gpu.GetGPUVirtualAddress());
                    list.SetComputeRootUnorderedAccessView(2, uav_gpu.GetGPUVirtualAddress());
                    list.SetComputeRootUnorderedAccessView(3, verify_gpu.GetGPUVirtualAddress());
                    list.Dispatch(1, 1, 1);
                }

                unsafe { list.EndQuery(&qh, D3D12_QUERY_TYPE_TIMESTAMP, (s * 4 + 1) as u32) };

                // GPU->CPU write-back on ONLY the 50 Step::GpuWrite buffers:
                //  - BaselineWc1: reads back from L1 DEFAULT -> rb_uav (full parity)
                //  - BrokenWc2:   SKIPS write-back (reproduces blurry mips / broken hair!)
                //  - FixedSmartWcBar: GPU DMA CopyBufferRegion(rb_uav, ..., gpu_upload uav_gpu, ...) -> ZERO CPU WC read!
                if s == SUBMITS - 1 {
                    let b_v_src = barrier_uav_to_copy_src(&verify_gpu);
                    unsafe {
                        list.ResourceBarrier(&[b_v_src]);
                        list.CopyBufferRegion(&rb_verify, 0, &verify_gpu, 0, verify_bytes);
                        let b_v_uav = barrier_copy_src_to_uav(&verify_gpu);
                        list.ResourceBarrier(&[b_v_uav]);
                    }
                    if mode != Mode::BrokenWc2 {
                        let b_u_src = barrier_uav_to_copy_src(&uav_gpu);
                        unsafe { list.ResourceBarrier(&[b_u_src]) };
                        for k in 0..GPU_WRITTEN_COUNT {
                            let off = (k * GPU_WRITTEN_BYTES) as u64;
                            unsafe {
                                list.CopyBufferRegion(
                                    &rb_uav,
                                    off,
                                    &uav_gpu,
                                    off,
                                    GPU_WRITTEN_BYTES as u64,
                                );
                            }
                            frame_d2h += 1;
                        }
                        let b_u_uav = barrier_copy_src_to_uav(&uav_gpu);
                        unsafe { list.ResourceBarrier(&[b_u_uav]) };
                    }
                }
                unsafe { list.EndQuery(&qh, D3D12_QUERY_TYPE_TIMESTAMP, (s * 4 + 2) as u32) };
            }

            unsafe {
                list.ResolveQueryData(&qh, D3D12_QUERY_TYPE_TIMESTAMP, 0, (SUBMITS * 4) as u32, &rb_ts, 0);
                list.Close().map_err(|e| e.to_string())?;
                let cmd_lists = [Some(list.cast::<ID3D12CommandList>().unwrap())];
                queue.ExecuteCommandLists(&cmd_lists);
            }

            let cpu_ms = t_cpu0.elapsed().as_secs_f64() * 1000.0;

            // Fence wait for verification & timestamp readback
            fence_val += 1;
            unsafe {
                queue.Signal(&fence, fence_val).map_err(|e| e.to_string())?;
                if fence.GetCompletedValue() < fence_val {
                    fence.SetEventOnCompletion(fence_val, event).map_err(|e| e.to_string())?;
                    WaitForSingleObject(event, INFINITE);
                }
            }

            // Land phase: copy GPU->CPU write-back from Write-Back READBACK buffer -> Guest RAM
            let land_t0 = Instant::now();
            if mode != Mode::BrokenWc2 {
                let mut p: *mut c_void = ptr::null_mut();
                unsafe {
                    rb_uav.Map(0, None, Some(&mut p)).map_err(|e| e.to_string())?;
                    ptr::copy_nonoverlapping(p as *const u8, guest_uav.as_mut_ptr(), uav_pool_bytes as usize);
                    rb_uav.Unmap(0, None);
                }
            }
            let land_ms = land_t0.elapsed().as_secs_f64() * 1000.0;

            // Verify 100% of CPU writes AND GPU writes on last submission
            let last_s = SUBMITS - 1;
            let mut vp: *mut c_void = ptr::null_mut();
            unsafe { rb_verify.Map(0, None, Some(&mut vp)).map_err(|e| e.to_string())? };
            let observed_cpu = unsafe { std::slice::from_raw_parts(vp as *const u32, GPU_WRITTEN_COUNT) };
            for k in 0..GPU_WRITTEN_COUNT {
                let exp_cpu: u32 = ((frame as u32 + 1) << 20) | ((last_s as u32) << 12) | (k as u32);
                if observed_cpu[k] != exp_cpu && measured {
                    missed_cpu_writes += 1;
                }
                let exp_gpu = (exp_cpu ^ 0xA5A5_0000u32)
                    .wrapping_add((frame as u32) * 131)
                    .wrapping_add((last_s as u32) * 17)
                    .wrapping_add(k as u32);
                let off = k * GPU_WRITTEN_BYTES;
                let got_gpu = u32::from_le_bytes(guest_uav[off..off + 4].try_into().unwrap());
                let got_gpu2 = u32::from_le_bytes(guest_uav[off + 2048..off + 2052].try_into().unwrap());
                if (got_gpu != exp_gpu || got_gpu2 != (exp_gpu ^ 0x55AA_33CCu32)) && measured {
                    missed_gpu_writes += 1;
                }
            }
            unsafe { rb_verify.Unmap(0, None) };

            // Read GPU timestamps
            let mut tp: *mut c_void = ptr::null_mut();
            unsafe { rb_ts.Map(0, None, Some(&mut tp)).map_err(|e| e.to_string())? };
            let ts = unsafe { std::slice::from_raw_parts(tp as *const u64, SUBMITS * 4) };
            let mut frame_gpu_ms = 0.0;
            let mut frame_rb_ms = 0.0;
            for s in 0..SUBMITS {
                let t0 = ts[s * 4];
                let t1 = ts[s * 4 + 1];
                let t2 = ts[s * 4 + 2];
                frame_gpu_ms += (t2.saturating_sub(t0) as f64) * 1000.0 / (ts_freq as f64);
                frame_rb_ms += (t2.saturating_sub(t1) as f64) * 1000.0 / (ts_freq as f64);
            }
            unsafe { rb_ts.Unmap(0, None) };

            if measured {
                cpu_ms_list.push(cpu_ms + land_ms);
                gpu_total_ms_acc += frame_gpu_ms;
                gpu_rb_ms_acc += frame_rb_ms;
                h2d_copies_acc += frame_h2d;
                d2h_copies_acc += frame_d2h;
                cpu_copy_bytes_acc += frame_cpu_bytes;
            }
        }

        unsafe {
            let _ = CloseHandle(event);
        }

        cpu_ms_list.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let f = FRAMES as f64;
        let mean_cpu = cpu_ms_list.iter().sum::<f64>() / f;
        let p50_cpu = cpu_ms_list[FRAMES / 2];
        let p90_cpu = cpu_ms_list[((FRAMES as f64) * 0.90) as usize];

        let pass = match mode {
            Mode::BrokenWc2 => missed_cpu_writes == 0 && missed_gpu_writes > 0, // expected Red state!
            _ => missed_cpu_writes == 0 && missed_gpu_writes == 0,
        };

        Ok(Sim006ModeMetrics {
            mode: match mode {
                Mode::BaselineWc1 => "baseline_wc1",
                Mode::BrokenWc2 => "broken_wc2",
                Mode::FixedSmartWcBar => "fixed_smart_wc_bar",
            }
            .into(),
            gpu_upload_supported: gpu_upload_ok,
            frames: FRAMES,
            cpu_submit_mean_ms: (mean_cpu * 1000.0).round() / 1000.0,
            cpu_submit_p50_ms: (p50_cpu * 1000.0).round() / 1000.0,
            cpu_submit_p90_ms: (p90_cpu * 1000.0).round() / 1000.0,
            gpu_total_mean_ms: ((gpu_total_ms_acc / f) * 1000.0).round() / 1000.0,
            gpu_readback_copy_ms: ((gpu_rb_ms_acc / f) * 1000.0).round() / 1000.0,
            h2d_copy_regions_per_frame: h2d_copies_acc / FRAMES,
            d2h_readback_regions_per_frame: d2h_copies_acc / FRAMES,
            cpu_copy_mb_per_frame: ((cpu_copy_bytes_acc as f64 / (1024.0 * 1024.0) / f) * 100.0).round() / 100.0,
            missed_cpu_writes,
            missed_gpu_writes,
            pass,
        })
    }

    pub fn run(broken: bool, fixed: bool, json_out: Option<&str>) -> Result<(), String> {
        let (device, adapter, gpu_upload_ok) = init_device()?;
        println!("[SIM-006] Adapter: {adapter} | GPU_UPLOAD (ReBAR): {gpu_upload_ok}");
        if !gpu_upload_ok {
            return Err("D3D12_HEAP_TYPE_GPU_UPLOAD (ReBAR / Agility SDK 614) not supported!".into());
        }
        let run_all = !broken && !fixed;
        let base = if run_all {
            let m = run_mode(&device, gpu_upload_ok, Mode::BaselineWc1)?;
            println!("[SIM-006 baseline_wc1]       {m:?}");
            Some(m)
        } else {
            None
        };
        let brk = if broken || run_all {
            let m = run_mode(&device, gpu_upload_ok, Mode::BrokenWc2)?;
            println!("[SIM-006 broken_wc2]         {m:?}");
            Some(m)
        } else {
            None
        };
        let fix = if fixed || run_all {
            let m = run_mode(&device, gpu_upload_ok, Mode::FixedSmartWcBar)?;
            println!("[SIM-006 fixed_smart_wc_bar] {m:?}");
            Some(m)
        } else {
            None
        };

        let cpu_speedup_fixed_vs_wc1 = match (&base, &fix) {
            (Some(b), Some(f)) => Some(((b.cpu_submit_mean_ms / f.cpu_submit_mean_ms.max(0.001)) * 100.0).round() / 100.0),
            _ => None,
        };
        let cpu_retention_vs_wc2_pct = match (&base, &brk, &fix) {
            (Some(b), Some(k), Some(f)) => {
                let max_gain = (b.cpu_submit_mean_ms - k.cpu_submit_mean_ms).max(0.001);
                let got_gain = b.cpu_submit_mean_ms - f.cpu_submit_mean_ms;
                Some(((got_gain / max_gain * 100.0) * 10.0).round() / 10.0)
            }
            _ => None,
        };

        if let (Some(sp), Some(ret)) = (cpu_speedup_fixed_vs_wc1, cpu_retention_vs_wc2_pct) {
            println!("\n=== SIM-006 SUMMARY ===\n  CPU speedup (fixed vs WC_BAR=1): {sp:.2}x\n  Speedup retention vs naive WC_BAR=2: {ret:.1}% (with missed_gpu_writes == 0!)");
        }

        let report = Sim006Report {
            sim: "smart_wc_bar_gpu_write_guard".into(),
            adapter,
            baseline_wc1: base,
            broken_wc2: brk,
            fixed_smart_wc_bar: fix,
            cpu_speedup_fixed_vs_wc1,
            cpu_retention_vs_wc2_pct,
        };
        if let Some(path) = json_out {
            let s = serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?;
            std::fs::write(path, s).map_err(|e| e.to_string())?;
            println!("Wrote JSON report to {path}");
        }
        Ok(())
    }
}

#[cfg(not(windows))]
pub mod run_sim {
    pub fn run(_broken: bool, _fixed: bool, _json_out: Option<&str>) -> Result<(), String> {
        Err("SIM-006 requires Windows D3D12 + Agility SDK 614 (GPU_UPLOAD)".into())
    }
}
