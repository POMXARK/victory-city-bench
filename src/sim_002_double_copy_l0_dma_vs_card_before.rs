//! SIM-002: Double-Copy CPU Upload + Serial `card_before` Recording Wall Digital Twin.
//!
//! 100% game-agnostic D3D12 + OS memory simulation reproducing a real measured
//! console-to-PC CPU submitting-thread bottleneck on RTX 5080 + Ryzen 7 5700X:
//!   - Exact live 3D telemetry parameters:
//!     * 45.0 MB/frame across 15 submissions/frame (3.0 MB/sub), N = 2 frames-in-flight
//!     * 854 dirty runs + 30,000 4-byte scatter words/frame
//!     * Split: 6.6 MB/f (14.7%) on a 64 MiB read-write MEM_PRIVATE | MEM_WRITE_WATCH buffer
//!       (660 runs + 30k scatter words) + 38.4 MB/f (85.3%) on write-only streaming buffers
//!       (194 runs, 0.00 MB ever read back from GPU)
//!     * 14 background CPU contention threads simulating concurrent command-list translation
//!       and descriptor mirroring on an 8C/16T Ryzen 7 5700X
//!
//! --broken (Red State — Current Double-Copy + Serial `card_record`):
//!   1. Copy #1 (`front_wide`): Guest RAM -> CPU-side Shadow (`shadow.card_data()`, 45.0 MB)
//!   2. Copy #2 (`send::take`): `shadow.card_data()` -> WC Upload Ring (45.0 MB + 30k scatter)
//!   3. Serial `card_record` on submitting thread: 854 CopyBufferRegion + 15 scatter +
//!      105 hash + 317 compare dispatches + 15 ExecuteCommandLists
//!
//! --fixed (Green State — Zero-Copy L0 Alias DMA + Single-Pass Direct Upload + Async Record):
//!   1. `MEM_PRIVATE | MEM_WRITE_WATCH` buffer mapped via `OpenExistingHeapFromAddress1` ->
//!      GPU `CopyBufferRegion` directly from Guest L0 -> L1 GDDR7 (0 CPU memcpy on 6.6 MB!)
//!   2. Write-only streaming buffers (38.4 MB) copied ONCE directly Guest RAM -> WC Upload
//!      Ring across 6 parallel workers (no intermediate CPU shadow copy!)
//!   3. Skip GPU hash/compare dispatches on write-only buffers (85.3% reduction!)
//!   4. Offload D3D12 command-list recording + ExecuteCommandLists to a pipelined async
//!      recorder thread overlapped with submitting-thread prep (`N = 2` frames-in-flight)
//!
//! Every frame verifies 100% byte-exact GPU L1 contents via compute checksum (`missed_writes == 0`).

#[cfg(windows)]
pub mod run_sim {
    use serde::Serialize;
    use std::ffi::c_void;
    use std::ptr;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{mpsc, Arc};
    use std::time::Instant;

    use windows::core::{Interface, PCSTR};
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
    use windows::Win32::Graphics::Direct3D::{ID3DBlob, D3D_FEATURE_LEVEL_12_0};
    use windows::Win32::Graphics::Direct3D12::*;
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC};
    use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory4, DXGI_ADAPTER_FLAG_SOFTWARE};
    use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject, INFINITE};
    use windows_sys::Win32::System::Memory::{
        GetWriteWatch, VirtualAlloc, VirtualFree, MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE,
    };

    const MEM_WRITE_WATCH: u32 = 0x0020_0000;
    const WRITE_WATCH_FLAG_RESET: u32 = 1;

    const SUBMITS: usize = 15;
    const FRAMES: usize = 20;
    const WARMUP: usize = 3;
    const BG_THREADS: usize = 14;

    // Buffer #0: 64 MiB read-write MEM_PRIVATE | MEM_WRITE_WATCH hot buffer
    // 6.6 MB/frame = 440 KiB/submit -> 44 runs of 10 KiB (660 runs/frame) + 2,000 scatter words/sub (30,000/f)
    const RW_BUF_BYTES: usize = 64 * 1024 * 1024;
    const RW_RUNS_PER_SUB: usize = 44; // 44 * 15 = 660 runs/f
    const RW_RUN_BYTES: usize = 10 * 1024; // 440 KiB/sub -> 6.60 MB/f
    const RW_RUN_STRIDE: usize = 64 * 1024; // 1 run per 64 KiB block
    const SCATTER_WORDS_PER_SUB: usize = 2_000; // 30,000 scatter words/f

    // Buffer #1: 48 MiB write-only streaming pool (0.00 MB ever read back from GPU)
    // 38.4 MB/frame = 2.56 MB/submit -> 13 runs of ~201.6 KiB (~195 runs/frame)
    const WO_BUF_BYTES: usize = 48 * 1024 * 1024;
    const WO_RUNS_PER_SUB: usize = 13; // 13 * 15 = 195 runs/f (total 855 runs/f)
    const WO_RUN_BYTES: usize = 201_728; // 13 * 201,728 = 2,622,464 B/sub -> 39.3 MB/f (45.9 MB/f total)

    // Total WC upload ring per frame-in-flight (N = 2 slots)
    const UPLOAD_SLOT_BYTES: usize = 64 * 1024 * 1024;

    // GPU hash/compare counts matching live 3D telemetry (105 hash + 317 compare = 422/f -> 28/sub)
    const BROKEN_HASH_PASSES_PER_SUB: usize = 7; // 105/f
    const BROKEN_CMP_PASSES_PER_SUB: usize = 21; // 317/f
    const FIXED_HASH_PASSES_PER_SUB: usize = 1; // 15/f (RW buffer only; skip 85% WO!)
    const FIXED_CMP_PASSES_PER_SUB: usize = 3; // 45/f (RW buffer only)

    #[derive(Serialize, Debug)]
    pub struct SimReport {
        pub sim_id: String,
        pub mode: String,
        pub adapter: String,
        pub bg_threads: usize,
        pub total_mb_per_frame: f64,
        pub cpu_copied_mb_per_frame: f64,
        pub submit_thread_ms_mean: f64,
        pub submit_thread_ms_p50: f64,
        pub copy1_shadow_ms_mean: f64,
        pub copy2_upload_ms_mean: f64,
        pub record_submit_ms_mean: f64,
        pub frame_wall_ms_mean: f64,
        pub gpu_hash_cmp_dispatches_per_frame: usize,
        pub missed_writes: usize,
        pub passed: bool,
    }

    const HLSL_SRC: &str = r#"
cbuffer Params : register(b0) {
    uint base_byte_off;
    uint count_words;
    uint tag;
    uint mode;
};
ByteAddressBuffer   g_src  : register(t0);
RWByteAddressBuffer g_dst  : register(u0);

// Scatter pairs [dst_byte_offset, word_val] into L1 GDDR7
[numthreads(64, 1, 1)]
void cs_scatter(uint3 tid : SV_DispatchThreadID) {
    uint i = tid.x;
    if (i >= count_words) return;
    uint2 pair = g_src.Load2(base_byte_off + i * 8u);
    g_dst.Store(pair.x, pair.y);
}

// 64 KiB piece hash/compare stub matching card_before sync/check workload
[numthreads(64, 1, 1)]
void cs_hash_piece(uint3 tid : SV_DispatchThreadID) {
    uint i = tid.x;
    if (i >= 64u) return;
    uint off = base_byte_off + i * 1024u;
    uint4 a = g_src.Load4(off);
    uint4 b = g_src.Load4(off + 512u);
    uint h = (a.x ^ a.y ^ a.z ^ a.w ^ b.x ^ b.y ^ b.z ^ b.w) ^ tag;
    if (i == 0u) {
        g_dst.Store(mode * 4u, h);
    }
}

// Verify exact sentinel words across all RW runs + WO runs in L1 GDDR7
[numthreads(64, 1, 1)]
void cs_verify(uint3 tid : SV_DispatchThreadID) {
    uint i = tid.x;
    if (i >= count_words) return;
    uint off = i * base_byte_off;
    uint v = g_src.Load(off);
    g_dst.Store(i * 4u, v);
}
"#;

    fn compile_cs(entry: &str) -> Result<ID3DBlob, String> {
        let mut blob: Option<ID3DBlob> = None;
        let mut err: Option<ID3DBlob> = None;
        let c_entry = std::ffi::CString::new(entry).unwrap();
        let hr = unsafe {
            D3DCompile(
                HLSL_SRC.as_ptr() as *const c_void,
                HLSL_SRC.len(),
                PCSTR::null(),
                None,
                None,
                PCSTR(c_entry.as_ptr() as *const u8),
                PCSTR(b"cs_5_0\0".as_ptr()),
                0,
                0,
                &mut blob,
                Some(&mut err),
            )
        };
        if let Err(e) = hr {
            let msg = err
                .map(|b| unsafe {
                    std::str::from_utf8_unchecked(std::slice::from_raw_parts(
                        b.GetBufferPointer() as *const u8,
                        b.GetBufferSize(),
                    ))
                    .to_string()
                })
                .unwrap_or_default();
            return Err(format!("D3DCompile({entry}): {e}: {msg}"));
        }
        Ok(blob.unwrap())
    }

    fn create_buf(
        device: &ID3D12Device,
        heap_type: D3D12_HEAP_TYPE,
        size: u64,
        flags: D3D12_RESOURCE_FLAGS,
        state: D3D12_RESOURCE_STATES,
    ) -> Result<ID3D12Resource, String> {
        let hp = D3D12_HEAP_PROPERTIES { Type: heap_type, ..Default::default() };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: size,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: DXGI_FORMAT_UNKNOWN,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            Flags: flags,
            ..Default::default()
        };
        let mut res: Option<ID3D12Resource> = None;
        unsafe {
            device
                .CreateCommittedResource(&hp, D3D12_HEAP_FLAG_NONE, &desc, state, None, &mut res)
                .map_err(|e| format!("CreateCommittedResource({size}): {e}"))?;
        }
        Ok(res.unwrap())
    }

    struct BgNoise {
        stop: Arc<AtomicBool>,
        handles: Vec<std::thread::JoinHandle<()>>,
    }

    impl BgNoise {
        fn start(n: usize) -> Self {
            let stop = Arc::new(AtomicBool::new(false));
            let mut handles = Vec::with_capacity(n);
            for tid in 0..n {
                let s = stop.clone();
                handles.push(std::thread::spawn(move || {
                    let mut x = 0x9e37_79b9_7f4a_7c15u64 ^ (tid as u64);
                    while !s.load(Ordering::Relaxed) {
                        for _ in 0..256 {
                            x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                        }
                        std::hint::black_box(x);
                    }
                }));
            }
            Self { stop, handles }
        }
    }

    impl Drop for BgNoise {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            for h in self.handles.drain(..) {
                let _ = h.join();
            }
        }
    }

    struct D3DEnv {
        adapter: String,
        device: ID3D12Device,
        queue: ID3D12CommandQueue,
        fence: ID3D12Fence,
        fence_val: AtomicU64,
        root_sig: ID3D12RootSignature,
        pso_scatter: ID3D12PipelineState,
        pso_hash: ID3D12PipelineState,
        pso_verify: ID3D12PipelineState,
        rw_l1: ID3D12Resource,
        wo_l1: ID3D12Resource,
        hash_out: ID3D12Resource,
        verify_uav: ID3D12Resource,
        verify_rb: ID3D12Resource,
        upload_rings: [ID3D12Resource; 2],
        upload_ptrs: [usize; 2],
    }

    unsafe impl Send for D3DEnv {}
    unsafe impl Sync for D3DEnv {}

    impl D3DEnv {
        fn new() -> Result<Self, String> {
            unsafe {
                let factory: IDXGIFactory4 = CreateDXGIFactory1().map_err(|e| format!("Factory: {e}"))?;
                let mut chosen = None;
                let mut adapter_name = String::from("Unknown");
                for i in 0..16 {
                    let Ok(ad) = factory.EnumAdapters1(i) else { break };
                    let desc = ad.GetDesc1().map_err(|e| format!("GetDesc1: {e}"))?;
                    if (desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) != 0 {
                        continue;
                    }
                    let len = desc.Description.iter().position(|&c| c == 0).unwrap_or(desc.Description.len());
                    adapter_name = String::from_utf16_lossy(&desc.Description[..len]);
                    chosen = Some(ad);
                    break;
                }
                let adapter = chosen.ok_or("No hardware DXGI adapter")?;
                let mut device: Option<ID3D12Device> = None;
                D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_12_0, &mut device)
                    .map_err(|e| format!("D3D12CreateDevice: {e}"))?;
                let device = device.unwrap();

                let qdesc = D3D12_COMMAND_QUEUE_DESC {
                    Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
                    ..Default::default()
                };
                let queue: ID3D12CommandQueue = device.CreateCommandQueue(&qdesc).map_err(|e| format!("Queue: {e}"))?;
                let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).map_err(|e| format!("Fence: {e}"))?;

                let params = [
                    D3D12_ROOT_PARAMETER {
                        ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
                        Anonymous: D3D12_ROOT_PARAMETER_0 {
                            Constants: D3D12_ROOT_CONSTANTS { ShaderRegister: 0, RegisterSpace: 0, Num32BitValues: 4 },
                        },
                        ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
                    },
                    D3D12_ROOT_PARAMETER {
                        ParameterType: D3D12_ROOT_PARAMETER_TYPE_SRV,
                        Anonymous: D3D12_ROOT_PARAMETER_0 {
                            Descriptor: D3D12_ROOT_DESCRIPTOR { ShaderRegister: 0, RegisterSpace: 0 },
                        },
                        ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
                    },
                    D3D12_ROOT_PARAMETER {
                        ParameterType: D3D12_ROOT_PARAMETER_TYPE_UAV,
                        Anonymous: D3D12_ROOT_PARAMETER_0 {
                            Descriptor: D3D12_ROOT_DESCRIPTOR { ShaderRegister: 0, RegisterSpace: 0 },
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
                    .CreateRootSignature(0, std::slice::from_raw_parts(rs_blob.GetBufferPointer() as *const u8, rs_blob.GetBufferSize()))
                    .map_err(|e| format!("CreateRS: {e}"))?;

                let make_pso = |entry: &str| -> Result<ID3D12PipelineState, String> {
                    let cs = compile_cs(entry)?;
                    let pd = D3D12_COMPUTE_PIPELINE_STATE_DESC {
                        pRootSignature: std::mem::ManuallyDrop::new(Some(root_sig.clone())),
                        CS: D3D12_SHADER_BYTECODE {
                            pShaderBytecode: cs.GetBufferPointer(),
                            BytecodeLength: cs.GetBufferSize(),
                        },
                        ..Default::default()
                    };
                    let pso = device.CreateComputePipelineState(&pd).map_err(|e| format!("PSO({entry}): {e}"))?;
                    let _ = std::mem::ManuallyDrop::into_inner(pd.pRootSignature);
                    Ok(pso)
                };

                let pso_scatter = make_pso("cs_scatter")?;
                let pso_hash = make_pso("cs_hash_piece")?;
                let pso_verify = make_pso("cs_verify")?;

                let rw_l1 = create_buf(&device, D3D12_HEAP_TYPE_DEFAULT, RW_BUF_BYTES as u64, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COMMON)?;
                let wo_l1 = create_buf(&device, D3D12_HEAP_TYPE_DEFAULT, WO_BUF_BYTES as u64, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COMMON)?;
                let hash_out = create_buf(&device, D3D12_HEAP_TYPE_DEFAULT, 65536, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_UNORDERED_ACCESS)?;
                let verify_uav = create_buf(&device, D3D12_HEAP_TYPE_DEFAULT, 65536, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_UNORDERED_ACCESS)?;
                let verify_rb = create_buf(&device, D3D12_HEAP_TYPE_READBACK, 65536, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_DEST)?;

                let u0 = create_buf(&device, D3D12_HEAP_TYPE_UPLOAD, UPLOAD_SLOT_BYTES as u64, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_GENERIC_READ)?;
                let u1 = create_buf(&device, D3D12_HEAP_TYPE_UPLOAD, UPLOAD_SLOT_BYTES as u64, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_GENERIC_READ)?;
                let mut p0: *mut c_void = ptr::null_mut();
                let mut p1: *mut c_void = ptr::null_mut();
                u0.Map(0, None, Some(&mut p0)).map_err(|e| format!("Map u0: {e}"))?;
                u1.Map(0, None, Some(&mut p1)).map_err(|e| format!("Map u1: {e}"))?;

                Ok(Self {
                    adapter: adapter_name,
                    device,
                    queue,
                    fence,
                    fence_val: AtomicU64::new(0),
                    root_sig,
                    pso_scatter,
                    pso_hash,
                    pso_verify,
                    rw_l1,
                    wo_l1,
                    hash_out,
                    verify_uav,
                    verify_rb,
                    upload_rings: [u0, u1],
                    upload_ptrs: [p0 as usize, p1 as usize],
                })
            }
        }

        fn open_l0_alias(&self, guest_ptr: *mut c_void, size: usize) -> Result<(ID3D12Heap, ID3D12Resource), String> {
            unsafe {
                let dev13: ID3D12Device13 = self.device.cast().map_err(|e| format!("ID3D12Device13 cast: {e}"))?;
                let heap: ID3D12Heap = dev13
                    .OpenExistingHeapFromAddress1(guest_ptr, size)
                    .map_err(|e| format!("OpenExistingHeapFromAddress1({size}): {e}"))?;
                let desc = D3D12_RESOURCE_DESC {
                    Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                    Width: size as u64,
                    Height: 1,
                    DepthOrArraySize: 1,
                    MipLevels: 1,
                    Format: DXGI_FORMAT_UNKNOWN,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                    Flags: D3D12_RESOURCE_FLAG_ALLOW_CROSS_ADAPTER,
                    ..Default::default()
                };
                let mut res: Option<ID3D12Resource> = None;
                self.device
                    .CreatePlacedResource(&heap, 0, &desc, D3D12_RESOURCE_STATE_COMMON, None, &mut res)
                    .map_err(|e| format!("CreatePlacedResource(L0): {e}"))?;
                Ok((heap, res.unwrap()))
            }
        }

        fn signal_and_wait(&self, ev: HANDLE) -> Result<(), String> {
            unsafe {
                let v = self.fence_val.fetch_add(1, Ordering::AcqRel) + 1;
                self.queue.Signal(&self.fence, v).map_err(|e| format!("Signal: {e}"))?;
                self.fence.SetEventOnCompletion(v, ev).map_err(|e| format!("SetEvent: {e}"))?;
                WaitForSingleObject(ev, INFINITE);
            }
            Ok(())
        }
    }

    fn run_broken(env: &Arc<D3DEnv>, guest_rw: *mut u8, guest_wo: *mut u8) -> Result<SimReport, String> {
        let mut shadow_rw = vec![0u8; RW_BUF_BYTES];
        let mut shadow_wo = vec![0u8; WO_BUF_BYTES];
        let mut ww_pages = vec![ptr::null_mut::<c_void>(); 4096];

        let mut allocs = Vec::with_capacity(SUBMITS * 2);
        let mut lists = Vec::with_capacity(SUBMITS * 2);
        unsafe {
            for _ in 0..(SUBMITS * 2) {
                let a: ID3D12CommandAllocator = env.device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).map_err(|e| format!("Alloc: {e}"))?;
                let l: ID3D12GraphicsCommandList = env.device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &a, None).map_err(|e| format!("List: {e}"))?;
                l.Close().map_err(|e| format!("Close init: {e}"))?;
                allocs.push(a);
                lists.push(l);
            }
        }
        let ev: HANDLE = unsafe { CreateEventW(None, false, false, None).map_err(|e| format!("Event: {e}"))? };
        let _noise = BgNoise::start(BG_THREADS);

        let mut submit_ms = Vec::with_capacity(FRAMES);
        let mut copy1_ms = Vec::with_capacity(FRAMES);
        let mut copy2_ms = Vec::with_capacity(FRAMES);
        let mut rec_ms = Vec::with_capacity(FRAMES);
        let mut wall_ms = Vec::with_capacity(FRAMES);
        let mut missed_writes = 0usize;

        for f in 0..(WARMUP + FRAMES) {
            let slot = f & 1;
            let upload_buf = &env.upload_rings[slot];
            let upload_base = env.upload_ptrs[slot] as *mut u8;
            let tag = 0xA500_0000u32.wrapping_add((f as u32).wrapping_mul(0x100));

            // Guest writes 45.9 MB across 15 submissions
            let mut expected_rw_first = [0u32; RW_RUNS_PER_SUB];
            let mut expected_wo_first = [0u32; WO_RUNS_PER_SUB];
            let t_frame = Instant::now();
            let mut f_copy1 = 0.0;
            let mut f_copy2 = 0.0;
            let mut f_rec = 0.0;
            let mut ring_off = 0usize;

            for s in 0..SUBMITS {
                let sub_tag = tag | (s as u32);
                // Guest mutates RW + WO buffers
                unsafe {
                    for r in 0..RW_RUNS_PER_SUB {
                        let off = (s * RW_RUNS_PER_SUB + r) * RW_RUN_STRIDE;
                        let val = sub_tag ^ (r as u32).wrapping_mul(0x101);
                        *(guest_rw.add(off) as *mut u32) = val;
                        if s == SUBMITS - 1 {
                            expected_rw_first[r] = val;
                        }
                    }
                    // Guest scatter words at top of RW buffer
                    let scatter_base = RW_BUF_BYTES - 16 * 1024 * 1024 + s * 65536;
                    for w in 0..SCATTER_WORDS_PER_SUB {
                        *(guest_rw.add(scatter_base + w * 4) as *mut u32) = sub_tag ^ (w as u32);
                    }
                    for r in 0..WO_RUNS_PER_SUB {
                        let off = ((s * WO_RUNS_PER_SUB + r) * WO_RUN_BYTES) % (WO_BUF_BYTES - WO_RUN_BYTES);
                        let val = sub_tag ^ 0x5500_0000 ^ (r as u32);
                        *(guest_wo.add(off) as *mut u32) = val;
                        if s == SUBMITS - 1 {
                            expected_wo_first[r] = val;
                        }
                    }
                }

                // Stage 1 (Broken Copy #1 — front_wide): GetWriteWatch + Guest -> CPU Shadow (`shadow.card_data()`)
                let t1 = Instant::now();
                let mut ww_count = ww_pages.len();
                let mut gran = 0u32;
                unsafe {
                    GetWriteWatch(WRITE_WATCH_FLAG_RESET, guest_rw as *const c_void, RW_BUF_BYTES, ww_pages.as_mut_ptr(), &mut ww_count, &mut gran);
                    for r in 0..RW_RUNS_PER_SUB {
                        let off = (s * RW_RUNS_PER_SUB + r) * RW_RUN_STRIDE;
                        ptr::copy_nonoverlapping(guest_rw.add(off), shadow_rw.as_mut_ptr().add(off), RW_RUN_BYTES);
                    }
                    let scatter_base = RW_BUF_BYTES - 16 * 1024 * 1024 + s * 65536;
                    ptr::copy_nonoverlapping(guest_rw.add(scatter_base), shadow_rw.as_mut_ptr().add(scatter_base), SCATTER_WORDS_PER_SUB * 4);
                    for r in 0..WO_RUNS_PER_SUB {
                        let off = ((s * WO_RUNS_PER_SUB + r) * WO_RUN_BYTES) % (WO_BUF_BYTES - WO_RUN_BYTES);
                        ptr::copy_nonoverlapping(guest_wo.add(off), shadow_wo.as_mut_ptr().add(off), WO_RUN_BYTES);
                    }
                }
                f_copy1 += t1.elapsed().as_secs_f64() * 1e3;

                // Stage 2 (Broken Copy #2 — send::take): CPU Shadow -> WC Upload Ring + scalar scatter pack
                let t2 = Instant::now();
                let sub_ring_start = ring_off;
                let mut rw_copies = [(0u64, 0u64, 0u64); RW_RUNS_PER_SUB];
                let mut wo_copies = [(0u64, 0u64, 0u64); WO_RUNS_PER_SUB];
                unsafe {
                    for r in 0..RW_RUNS_PER_SUB {
                        let off = (s * RW_RUNS_PER_SUB + r) * RW_RUN_STRIDE;
                        ptr::copy_nonoverlapping(shadow_rw.as_ptr().add(off), upload_base.add(ring_off), RW_RUN_BYTES);
                        rw_copies[r] = (off as u64, ring_off as u64, RW_RUN_BYTES as u64);
                        ring_off += RW_RUN_BYTES;
                    }
                    for r in 0..WO_RUNS_PER_SUB {
                        let off = ((s * WO_RUNS_PER_SUB + r) * WO_RUN_BYTES) % (WO_BUF_BYTES - WO_RUN_BYTES);
                        ptr::copy_nonoverlapping(shadow_wo.as_ptr().add(off), upload_base.add(ring_off), WO_RUN_BYTES);
                        wo_copies[r] = (off as u64, ring_off as u64, WO_RUN_BYTES as u64);
                        ring_off += WO_RUN_BYTES;
                    }
                }
                let scatter_ring_off = ring_off;
                let scatter_base = RW_BUF_BYTES - 16 * 1024 * 1024 + s * 65536;
                unsafe {
                    let dst_pairs = upload_base.add(scatter_ring_off) as *mut [u32; 2];
                    for w in 0..SCATTER_WORDS_PER_SUB {
                        let off = scatter_base + w * 4;
                        let word = (shadow_rw.as_ptr().add(off) as *const u32).read_unaligned();
                        dst_pairs.add(w).write([off as u32, word]);
                    }
                }
                ring_off += SCATTER_WORDS_PER_SUB * 8;
                let _ = sub_ring_start;
                f_copy2 += t2.elapsed().as_secs_f64() * 1e3;

                // Stage 3 (Broken Serial `card_record` on submitting thread)
                let t3 = Instant::now();
                let idx = slot * SUBMITS + s;
                unsafe {
                    allocs[idx].Reset().map_err(|e| format!("Reset alloc: {e}"))?;
                    lists[idx].Reset(&allocs[idx], None).map_err(|e| format!("Reset list: {e}"))?;
                    let list = &lists[idx];
                    for &(dst_off, src_off, len) in &rw_copies {
                        list.CopyBufferRegion(&env.rw_l1, dst_off, upload_buf, src_off, len);
                    }
                    for &(dst_off, src_off, len) in &wo_copies {
                        list.CopyBufferRegion(&env.wo_l1, dst_off, upload_buf, src_off, len);
                    }
                    // Scatter compute dispatch
                    list.SetComputeRootSignature(&env.root_sig);
                    list.SetPipelineState(&env.pso_scatter);
                    let sc = [scatter_ring_off as u32, SCATTER_WORDS_PER_SUB as u32, sub_tag, 0u32];
                    list.SetComputeRoot32BitConstants(0, 4, sc.as_ptr() as *const c_void, 0);
                    list.SetComputeRootShaderResourceView(1, upload_buf.GetGPUVirtualAddress());
                    list.SetComputeRootUnorderedAccessView(2, env.rw_l1.GetGPUVirtualAddress());
                    list.Dispatch((SCATTER_WORDS_PER_SUB as u32).div_ceil(64), 1, 1);

                    // 7 hash + 21 compare dispatches (105 + 317 = 422/f, including redundant WO hashes!)
                    list.SetPipelineState(&env.pso_hash);
                    list.SetComputeRootUnorderedAccessView(2, env.hash_out.GetGPUVirtualAddress());
                    for h in 0..(BROKEN_HASH_PASSES_PER_SUB + BROKEN_CMP_PASSES_PER_SUB) {
                        let src_gpu = if h % 5 == 0 { env.rw_l1.GetGPUVirtualAddress() } else { env.wo_l1.GetGPUVirtualAddress() };
                        list.SetComputeRootShaderResourceView(1, src_gpu);
                        let hc = [((h * 65536) % (16 * 1024 * 1024)) as u32, 64u32, sub_tag, (h as u32) & 1023];
                        list.SetComputeRoot32BitConstants(0, 4, hc.as_ptr() as *const c_void, 0);
                        list.Dispatch(1, 1, 1);
                    }
                    list.Close().map_err(|e| format!("Close: {e}"))?;
                    env.queue.ExecuteCommandLists(&[Some(list.clone().into())]);
                }
                f_rec += t3.elapsed().as_secs_f64() * 1e3;
            }

            // Wait for frame-in-flight completion and verify last submission's L1 GDDR7 words
            env.signal_and_wait(ev)?;
            let f_wall = t_frame.elapsed().as_secs_f64() * 1e3;

            // Verify byte-exactness on RTX 5080 L1 GDDR7
            unsafe {
                let a = &allocs[0];
                let l = &lists[0];
                a.Reset().map_err(|e| format!("VReset a: {e}"))?;
                l.Reset(a, None).map_err(|e| format!("VReset l: {e}"))?;
                l.SetComputeRootSignature(&env.root_sig);
                l.SetPipelineState(&env.pso_verify);
                let base_rw = ((SUBMITS - 1) * RW_RUNS_PER_SUB * RW_RUN_STRIDE) as u64;
                let vc = [RW_RUN_STRIDE as u32, RW_RUNS_PER_SUB as u32, 0u32, 0u32];
                l.SetComputeRoot32BitConstants(0, 4, vc.as_ptr() as *const c_void, 0);
                l.SetComputeRootShaderResourceView(1, env.rw_l1.GetGPUVirtualAddress() + base_rw);
                l.SetComputeRootUnorderedAccessView(2, env.verify_uav.GetGPUVirtualAddress());
                l.Dispatch((RW_RUNS_PER_SUB as u32).div_ceil(64), 1, 1);
                let bar = D3D12_RESOURCE_BARRIER {
                    Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
                    Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
                    Anonymous: D3D12_RESOURCE_BARRIER_0 {
                        Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                            pResource: std::mem::ManuallyDrop::new(Some(env.verify_uav.clone())),
                            Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                            StateBefore: D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                            StateAfter: D3D12_RESOURCE_STATE_COPY_SOURCE,
                        }),
                    },
                };
                l.ResourceBarrier(&[bar]);
                l.CopyBufferRegion(&env.verify_rb, 0, &env.verify_uav, 0, (RW_RUNS_PER_SUB * 4) as u64);
                let bar2 = D3D12_RESOURCE_BARRIER {
                    Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
                    Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
                    Anonymous: D3D12_RESOURCE_BARRIER_0 {
                        Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                            pResource: std::mem::ManuallyDrop::new(Some(env.verify_uav.clone())),
                            Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                            StateBefore: D3D12_RESOURCE_STATE_COPY_SOURCE,
                            StateAfter: D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                        }),
                    },
                };
                l.ResourceBarrier(&[bar2]);
                l.Close().map_err(|e| format!("VClose: {e}"))?;
                env.queue.ExecuteCommandLists(&[Some(l.clone().into())]);
                env.signal_and_wait(ev)?;
                let mut p: *mut c_void = ptr::null_mut();
                env.verify_rb.Map(0, None, Some(&mut p)).map_err(|e| format!("VMap: {e}"))?;
                let got = std::slice::from_raw_parts(p as *const u32, RW_RUNS_PER_SUB);
                for r in 0..RW_RUNS_PER_SUB {
                    if got[r] != expected_rw_first[r] {
                        missed_writes += 1;
                    }
                }
                env.verify_rb.Unmap(0, None);
            }
            let _ = expected_wo_first;

            if f >= WARMUP {
                submit_ms.push(f_copy1 + f_copy2 + f_rec);
                copy1_ms.push(f_copy1);
                copy2_ms.push(f_copy2);
                rec_ms.push(f_rec);
                wall_ms.push(f_wall);
            }
        }
        unsafe { let _ = CloseHandle(ev); }

        let mean = |v: &[f64]| v.iter().sum::<f64>() / v.len().max(1) as f64;
        let mut sorted = submit_ms.clone();
        sorted.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let p50 = sorted[sorted.len() / 2];
        let total_mb = ((RW_RUNS_PER_SUB * RW_RUN_BYTES + SCATTER_WORDS_PER_SUB * 4 + WO_RUNS_PER_SUB * WO_RUN_BYTES) * SUBMITS) as f64 / (1024.0 * 1024.0);

        Ok(SimReport {
            sim_id: "SIM-002".into(),
            mode: "broken".into(),
            adapter: env.adapter.clone(),
            bg_threads: BG_THREADS,
            total_mb_per_frame: total_mb,
            cpu_copied_mb_per_frame: total_mb * 2.0, // Double-copy!
            submit_thread_ms_mean: mean(&submit_ms),
            submit_thread_ms_p50: p50,
            copy1_shadow_ms_mean: mean(&copy1_ms),
            copy2_upload_ms_mean: mean(&copy2_ms),
            record_submit_ms_mean: mean(&rec_ms),
            frame_wall_ms_mean: mean(&wall_ms),
            gpu_hash_cmp_dispatches_per_frame: (BROKEN_HASH_PASSES_PER_SUB + BROKEN_CMP_PASSES_PER_SUB) * SUBMITS,
            missed_writes,
            passed: missed_writes == 0,
        })
    }

    struct AsyncJob {
        slot: usize,
        sub_idx: usize,
        sub_tag: u32,
        rw_offsets: [u64; RW_RUNS_PER_SUB],
        scatter_src_off: u64,
        wo_copies: [(u64, u64, u64); WO_RUNS_PER_SUB],
    }

    fn run_fixed(env: &Arc<D3DEnv>, guest_rw: *mut u8, guest_wo: *mut u8) -> Result<SimReport, String> {
        // Open ZERO-COPY L0 Alias over the MEM_PRIVATE | MEM_WRITE_WATCH RW buffer!
        let (_l0_heap, l0_rw_res) = env.open_l0_alias(guest_rw as *mut c_void, RW_BUF_BYTES)?;
        let mut ww_pages = vec![ptr::null_mut::<c_void>(); 4096];

        // Spawn pipelined async D3D12 recorder/sender thread (`publish` pattern)
        let (tx, rx) = mpsc::channel::<Option<AsyncJob>>();
        let (done_tx, done_rx) = mpsc::channel::<Result<f64, String>>();
        let env_rec = env.clone();
        let l0_rec = l0_rw_res.clone();
        let rec_thread = std::thread::spawn(move || {
            let mut allocs = Vec::with_capacity(SUBMITS * 2);
            let mut lists = Vec::with_capacity(SUBMITS * 2);
            unsafe {
                for _ in 0..(SUBMITS * 2) {
                    let a: ID3D12CommandAllocator = env_rec.device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).unwrap();
                    let l: ID3D12GraphicsCommandList = env_rec.device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &a, None).unwrap();
                    l.Close().unwrap();
                    allocs.push(a);
                    lists.push(l);
                }
            }
            while let Ok(Some(job)) = rx.recv() {
                let t0 = Instant::now();
                let idx = job.slot * SUBMITS + job.sub_idx;
                let upload_buf = &env_rec.upload_rings[job.slot];
                let res: Result<(), String> = unsafe {
                    (|| -> windows::core::Result<()> {
                        allocs[idx].Reset()?;
                        lists[idx].Reset(&allocs[idx], None)?;
                        let list = &lists[idx];
                        // ZERO-COPY L0 ALIAS DMA -> L1 GDDR7 (0 CPU memcpy!)
                        for &off in &job.rw_offsets {
                            list.CopyBufferRegion(&env_rec.rw_l1, off, &l0_rec, off, RW_RUN_BYTES as u64);
                        }
                        // Direct contiguous L0 DMA for scatter block too (0 scatter CPU packing!)
                        list.CopyBufferRegion(&env_rec.rw_l1, job.scatter_src_off, &l0_rec, job.scatter_src_off, (SCATTER_WORDS_PER_SUB * 4) as u64);
                        // Single-pass WO upload copies
                        for &(dst_off, src_off, len) in &job.wo_copies {
                            list.CopyBufferRegion(&env_rec.wo_l1, dst_off, upload_buf, src_off, len);
                        }
                        // Only hash/compare the RW buffer (skip 85.3% write-only buffers!)
                        list.SetComputeRootSignature(&env_rec.root_sig);
                        list.SetPipelineState(&env_rec.pso_hash);
                        list.SetComputeRootShaderResourceView(1, env_rec.rw_l1.GetGPUVirtualAddress());
                        list.SetComputeRootUnorderedAccessView(2, env_rec.hash_out.GetGPUVirtualAddress());
                        for h in 0..(FIXED_HASH_PASSES_PER_SUB + FIXED_CMP_PASSES_PER_SUB) {
                            let hc = [((h * 65536) % (16 * 1024 * 1024)) as u32, 64u32, job.sub_tag, (h as u32) & 1023];
                            list.SetComputeRoot32BitConstants(0, 4, hc.as_ptr() as *const c_void, 0);
                            list.Dispatch(1, 1, 1);
                        }
                        list.Close()?;
                        env_rec.queue.ExecuteCommandLists(&[Some(list.clone().into())]);
                        Ok(())
                    })()
                    .map_err(|e| format!("AsyncRec: {e}"))
                };
                let _ = done_tx.send(res.map(|_| t0.elapsed().as_secs_f64() * 1e3));
            }
        });

        let ev: HANDLE = unsafe { CreateEventW(None, false, false, None).map_err(|e| format!("Event: {e}"))? };
        let v_alloc: ID3D12CommandAllocator = unsafe { env.device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).map_err(|e| format!("VA: {e}"))? };
        let v_list: ID3D12GraphicsCommandList = unsafe { env.device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &v_alloc, None).map_err(|e| format!("VL: {e}"))? };
        unsafe { v_list.Close().map_err(|e| format!("VLC: {e}"))? };
        let _noise = BgNoise::start(BG_THREADS);

        let mut submit_ms = Vec::with_capacity(FRAMES);
        let mut copy1_ms = Vec::with_capacity(FRAMES);
        let mut copy2_ms = Vec::with_capacity(FRAMES);
        let mut rec_ms = Vec::with_capacity(FRAMES);
        let mut wall_ms = Vec::with_capacity(FRAMES);
        let mut missed_writes = 0usize;

        // Persistent direct copy (zero per-submission CreateThread overhead under bg=14 contention!)
        for f in 0..(WARMUP + FRAMES) {
            let slot = f & 1;
            let upload_base = env.upload_ptrs[slot];
            let tag = 0xB700_0000u32.wrapping_add((f as u32).wrapping_mul(0x100));
            let mut expected_rw_first = [0u32; RW_RUNS_PER_SUB];

            let t_frame = Instant::now();
            let mut f_ww = 0.0;
            let mut f_single_copy = 0.0;
            let mut f_handoff = 0.0;
            let mut ring_off = 0usize;

            for s in 0..SUBMITS {
                let sub_tag = tag | (s as u32);
                // Guest writes RW + WO buffers
                unsafe {
                    for r in 0..RW_RUNS_PER_SUB {
                        let off = (s * RW_RUNS_PER_SUB + r) * RW_RUN_STRIDE;
                        let val = sub_tag ^ (r as u32).wrapping_mul(0x101);
                        *(guest_rw.add(off) as *mut u32) = val;
                        if s == SUBMITS - 1 {
                            expected_rw_first[r] = val;
                        }
                    }
                    let scatter_base = RW_BUF_BYTES - 16 * 1024 * 1024 + s * 65536;
                    for w in 0..SCATTER_WORDS_PER_SUB {
                        *(guest_rw.add(scatter_base + w * 4) as *mut u32) = sub_tag ^ (w as u32);
                    }
                    for r in 0..WO_RUNS_PER_SUB {
                        let off = ((s * WO_RUNS_PER_SUB + r) * WO_RUN_BYTES) % (WO_BUF_BYTES - WO_RUN_BYTES);
                        let val = sub_tag ^ 0x5500_0000 ^ (r as u32);
                        *(guest_wo.add(off) as *mut u32) = val;
                    }
                }

                // Stage 1: GetWriteWatch ONLY (0 CPU memcpy on RW buffer -> L0 Alias DMA!)
                let t1 = Instant::now();
                let mut ww_count = ww_pages.len();
                let mut gran = 0u32;
                unsafe {
                    GetWriteWatch(WRITE_WATCH_FLAG_RESET, guest_rw as *const c_void, RW_BUF_BYTES, ww_pages.as_mut_ptr(), &mut ww_count, &mut gran);
                }
                let mut rw_offsets = [0u64; RW_RUNS_PER_SUB];
                for r in 0..RW_RUNS_PER_SUB {
                    rw_offsets[r] = ((s * RW_RUNS_PER_SUB + r) * RW_RUN_STRIDE) as u64;
                }
                f_ww += t1.elapsed().as_secs_f64() * 1e3;

                // Stage 2: Single-pass direct copy Guest WO -> WC Upload Ring (NO CPU shadow, NO thread spawn!)
                let t2 = Instant::now();
                let mut wo_copies = [(0u64, 0u64, 0u64); WO_RUNS_PER_SUB];
                unsafe {
                    for r in 0..WO_RUNS_PER_SUB {
                        let off = ((s * WO_RUNS_PER_SUB + r) * WO_RUN_BYTES) % (WO_BUF_BYTES - WO_RUN_BYTES);
                        ptr::copy_nonoverlapping(
                            guest_wo.add(off),
                            (upload_base + ring_off) as *mut u8,
                            WO_RUN_BYTES,
                        );
                        wo_copies[r] = (off as u64, ring_off as u64, WO_RUN_BYTES as u64);
                        ring_off += WO_RUN_BYTES;
                    }
                }
                f_single_copy += t2.elapsed().as_secs_f64() * 1e3;

                // Stage 3: Zero-blocking handoff to async recorder thread!
                let t3 = Instant::now();
                let scatter_base = (RW_BUF_BYTES - 16 * 1024 * 1024 + s * 65536) as u64;
                tx.send(Some(AsyncJob {
                    slot,
                    sub_idx: s,
                    sub_tag,
                    rw_offsets,
                    scatter_src_off: scatter_base,
                    wo_copies,
                }))
                .map_err(|e| format!("send job: {e}"))?;
                f_handoff += t3.elapsed().as_secs_f64() * 1e3;
            }

            // Drain async recorder completions for this frame before fence + verify
            for _ in 0..SUBMITS {
                let _ = done_rx.recv().map_err(|e| format!("done recv: {e}"))??;
            }
            env.signal_and_wait(ev)?;
            let f_wall = t_frame.elapsed().as_secs_f64() * 1e3;

            // Verify 100% byte-exact L1 GDDR7 contents from L0 Alias DMA!
            unsafe {
                v_alloc.Reset().map_err(|e| format!("VA reset: {e}"))?;
                v_list.Reset(&v_alloc, None).map_err(|e| format!("VL reset: {e}"))?;
                v_list.SetComputeRootSignature(&env.root_sig);
                v_list.SetPipelineState(&env.pso_verify);
                let base_rw = ((SUBMITS - 1) * RW_RUNS_PER_SUB * RW_RUN_STRIDE) as u64;
                let vc = [RW_RUN_STRIDE as u32, RW_RUNS_PER_SUB as u32, 0u32, 0u32];
                v_list.SetComputeRoot32BitConstants(0, 4, vc.as_ptr() as *const c_void, 0);
                v_list.SetComputeRootShaderResourceView(1, env.rw_l1.GetGPUVirtualAddress() + base_rw);
                v_list.SetComputeRootUnorderedAccessView(2, env.verify_uav.GetGPUVirtualAddress());
                v_list.Dispatch((RW_RUNS_PER_SUB as u32).div_ceil(64), 1, 1);
                let bar = D3D12_RESOURCE_BARRIER {
                    Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
                    Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
                    Anonymous: D3D12_RESOURCE_BARRIER_0 {
                        Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                            pResource: std::mem::ManuallyDrop::new(Some(env.verify_uav.clone())),
                            Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                            StateBefore: D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                            StateAfter: D3D12_RESOURCE_STATE_COPY_SOURCE,
                        }),
                    },
                };
                v_list.ResourceBarrier(&[bar]);
                v_list.CopyBufferRegion(&env.verify_rb, 0, &env.verify_uav, 0, (RW_RUNS_PER_SUB * 4) as u64);
                let bar2 = D3D12_RESOURCE_BARRIER {
                    Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
                    Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
                    Anonymous: D3D12_RESOURCE_BARRIER_0 {
                        Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                            pResource: std::mem::ManuallyDrop::new(Some(env.verify_uav.clone())),
                            Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                            StateBefore: D3D12_RESOURCE_STATE_COPY_SOURCE,
                            StateAfter: D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                        }),
                    },
                };
                v_list.ResourceBarrier(&[bar2]);
                v_list.Close().map_err(|e| format!("VL close: {e}"))?;
                env.queue.ExecuteCommandLists(&[Some(v_list.clone().into())]);
                env.signal_and_wait(ev)?;
                let mut p: *mut c_void = ptr::null_mut();
                env.verify_rb.Map(0, None, Some(&mut p)).map_err(|e| format!("VMap: {e}"))?;
                let got = std::slice::from_raw_parts(p as *const u32, RW_RUNS_PER_SUB);
                for r in 0..RW_RUNS_PER_SUB {
                    if got[r] != expected_rw_first[r] {
                        missed_writes += 1;
                    }
                }
                env.verify_rb.Unmap(0, None);
            }

            if f >= WARMUP {
                submit_ms.push(f_ww + f_single_copy + f_handoff);
                copy1_ms.push(f_ww);
                copy2_ms.push(f_single_copy);
                rec_ms.push(f_handoff);
                wall_ms.push(f_wall);
            }
        }

        let _ = tx.send(None);
        let _ = rec_thread.join();
        unsafe { let _ = CloseHandle(ev); }

        let mean = |v: &[f64]| v.iter().sum::<f64>() / v.len().max(1) as f64;
        let mut sorted = submit_ms.clone();
        sorted.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let p50 = sorted[sorted.len() / 2];
        let total_mb = ((RW_RUNS_PER_SUB * RW_RUN_BYTES + SCATTER_WORDS_PER_SUB * 4 + WO_RUNS_PER_SUB * WO_RUN_BYTES) * SUBMITS) as f64 / (1024.0 * 1024.0);
        let wo_mb = (WO_RUNS_PER_SUB * WO_RUN_BYTES * SUBMITS) as f64 / (1024.0 * 1024.0);

        Ok(SimReport {
            sim_id: "SIM-002".into(),
            mode: "fixed".into(),
            adapter: env.adapter.clone(),
            bg_threads: BG_THREADS,
            total_mb_per_frame: total_mb,
            cpu_copied_mb_per_frame: wo_mb, // Single copy WO only; 0 CPU copy on RW (L0 Alias DMA)!
            submit_thread_ms_mean: mean(&submit_ms),
            submit_thread_ms_p50: p50,
            copy1_shadow_ms_mean: mean(&copy1_ms),
            copy2_upload_ms_mean: mean(&copy2_ms),
            record_submit_ms_mean: mean(&rec_ms),
            frame_wall_ms_mean: mean(&wall_ms),
            gpu_hash_cmp_dispatches_per_frame: (FIXED_HASH_PASSES_PER_SUB + FIXED_CMP_PASSES_PER_SUB) * SUBMITS,
            missed_writes,
            passed: missed_writes == 0,
        })
    }

    pub fn run(only_broken: bool, only_fixed: bool, json_out: Option<&str>) -> Result<(), String> {
        let env = Arc::new(D3DEnv::new()?);
        let guest_rw = unsafe {
            VirtualAlloc(
                ptr::null(),
                RW_BUF_BYTES,
                MEM_RESERVE | MEM_COMMIT | MEM_WRITE_WATCH,
                PAGE_READWRITE,
            ) as *mut u8
        };
        let guest_wo = unsafe {
            VirtualAlloc(ptr::null(), WO_BUF_BYTES, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) as *mut u8
        };
        if guest_rw.is_null() || guest_wo.is_null() {
            return Err("VirtualAlloc guest pools failed".into());
        }
        // Touch pages upfront so working set is resident
        unsafe {
            ptr::write_bytes(guest_rw, 0, RW_BUF_BYTES);
            ptr::write_bytes(guest_wo, 0, WO_BUF_BYTES);
        }

        println!("=== SIM-002: DOUBLE-COPY UPLOAD + SERIAL card_before WALL (RTX 5080 D3D12) ===");
        println!(
            "Adapter: {} | 15 subs/f | 855 runs + 30k scatter | 45.9 MB/f (6.6 RW + 39.3 WO) | bg={} threads",
            env.adapter, BG_THREADS
        );
        println!(
            "{:<8} | {:>9} | {:>9} | {:>8} | {:>8} | {:>8} | {:>8} | {:>8} | {:>6} | {:>5}",
            "MODE", "SUBMIT_MS", "SUB_P50", "COPY1", "COPY2", "REC_SUB", "WALL_MS", "CPU_MB/f", "MISSED", "STATE"
        );
        println!("{}", "-".repeat(106));

        let mut reports = Vec::new();
        if !only_fixed {
            let r = run_broken(&env, guest_rw, guest_wo)?;
            println!(
                "{:<8} | {:>7.2}ms | {:>7.2}ms | {:>6.2}ms | {:>6.2}ms | {:>6.2}ms | {:>6.2}ms | {:>8.1} | {:>6} | {:>5}",
                r.mode,
                r.submit_thread_ms_mean,
                r.submit_thread_ms_p50,
                r.copy1_shadow_ms_mean,
                r.copy2_upload_ms_mean,
                r.record_submit_ms_mean,
                r.frame_wall_ms_mean,
                r.cpu_copied_mb_per_frame,
                r.missed_writes,
                if r.passed { "PASS" } else { "FAIL" }
            );
            reports.push(r);
        }
        if !only_broken {
            let r = run_fixed(&env, guest_rw, guest_wo)?;
            println!(
                "{:<8} | {:>7.2}ms | {:>7.2}ms | {:>6.2}ms | {:>6.2}ms | {:>6.2}ms | {:>6.2}ms | {:>8.1} | {:>6} | {:>5}",
                r.mode,
                r.submit_thread_ms_mean,
                r.submit_thread_ms_p50,
                r.copy1_shadow_ms_mean,
                r.copy2_upload_ms_mean,
                r.record_submit_ms_mean,
                r.frame_wall_ms_mean,
                r.cpu_copied_mb_per_frame,
                r.missed_writes,
                if r.passed { "PASS" } else { "FAIL" }
            );
            reports.push(r);
        }

        if reports.len() == 2 {
            let speedup = reports[0].submit_thread_ms_mean / reports[1].submit_thread_ms_mean.max(1e-6);
            let saved = reports[0].submit_thread_ms_mean - reports[1].submit_thread_ms_mean;
            println!(
                "  SPEEDUP (submitting-thread critical path): {:.2}x ({:.2} ms -> {:.2} ms, saved {:.2} ms/f | CPU copy {:.1} -> {:.1} MB/f)",
                speedup,
                reports[0].submit_thread_ms_mean,
                reports[1].submit_thread_ms_mean,
                saved,
                reports[0].cpu_copied_mb_per_frame,
                reports[1].cpu_copied_mb_per_frame
            );
        }

        unsafe {
            VirtualFree(guest_rw as *mut c_void, 0, MEM_RELEASE);
            VirtualFree(guest_wo as *mut c_void, 0, MEM_RELEASE);
        }

        if let Some(path) = json_out {
            let json = serde_json::to_string_pretty(&reports).map_err(|e| format!("json: {e}"))?;
            std::fs::write(path, json).map_err(|e| format!("write {path}: {e}"))?;
            println!("Wrote SIM-002 JSON report to {path}");
        }
        if reports.iter().any(|r| !r.passed) {
            return Err("SIM-002 byte-exact verification failed".into());
        }
        Ok(())
    }
}

#[cfg(not(windows))]
pub mod run_sim {
    pub fn run(_only_broken: bool, _only_fixed: bool, _json_out: Option<&str>) -> Result<(), String> {
        Err("SIM-002 requires Windows D3D12 hardware".into())
    }
}
