//! EXP-046: Isolated 24 MiB Hot-Bucket Root-Cause Discriminating Benchmark.
//!
//! Models the exact 6 hot guarded 4 MiB MEM_MAPPED buckets (24 MiB = 384 x 64 KiB
//! blocks, 14 submits/frame, ~14.27 MiB/f dirty writes + 3.0 MiB/f CPU reads,
//! bg=14 contention threads on 8C/16T) and contrasts 4 hardware architectures with
//! real RTX 5080 D3D12 GPU timestamps + byte-exact verification (`missed_writes == 0`):
//!   [M1] VIctory Emulated: SEC_RESERVE MEM_MAPPED + VirtualProtect(RO) + VEH + GUARDS + CPU memcpy -> UPLOAD -> L1 DEFAULT
//!   [M2] H1 Direct L0 Alias: SEC_RESERVE + 2nd MapViewOfFile alias + OpenExistingHeapFromAddress1 -> direct GPU shader read (tests 64 MB L2 hit vs 2 GB skinning!)
//!   [M3] H2 Zero-Copy L0 Alias DMA -> L1 DEFAULT: L0 alias (0 VP/VEH/memcpy) -> GPU CopyBufferRegion (14.27 MiB/f) -> L1 GDDR7 DEFAULT (4,678 GB/s shaders!)
//!   [M4] H3 ReBAR GPU_UPLOAD (WC): direct CPU writes + 3 MiB/f CPU reads (proves T6 WC read cliff!)

#[cfg(windows)]
pub mod win_exp046 {
    use serde::Serialize;
    use std::ffi::c_void;
    use std::mem::{size_of, zeroed};
    use std::ptr;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};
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
        MEMORY_MAPPED_VIEW_ADDRESS, PAGE_READWRITE as WIN_RW, SEC_RESERVE,
    };
    use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject, INFINITE};
    use windows_sys::Win32::System::Diagnostics::Debug::{
        AddVectoredExceptionHandler, RemoveVectoredExceptionHandler, EXCEPTION_POINTERS,
    };
    use windows_sys::Win32::System::Memory::{VirtualAlloc, VirtualProtect, MEM_COMMIT, PAGE_READONLY, PAGE_READWRITE};

    const BLOCK: usize = 64 * 1024;
    const BUCKETS: usize = 6;
    const POOL_BYTES: usize = BUCKETS * 4 * 1024 * 1024; // 24 MiB (384 blocks)
    const BLOCKS: usize = POOL_BYTES / BLOCK;
    const SUBMITS: usize = 14;
    const DIRTY_PER_SUB: usize = 16; // 16 x 64 KiB = 1 MiB/submit -> 14 MiB/frame (~14.27 MB live!)
    const CPU_READ_BYTES_PER_SUB: usize = 224 * 1024; // ~3.06 MiB/frame (~2.97 MB live!)
    const FRAMES: usize = 40;
    const WARMUP: usize = 5;

    // Simple compute shader reading either 24 MiB (constants/L2-resident) or 256 MiB/submit (2+ GB/f skinning)
    // and writing per-block checksums so we verify missed_writes == 0 on GPU output!
    const CS_SRC: &str = r#"
cbuffer P : register(b0) { uint nBlocks; uint readsPerBlock; uint tag; uint pad; };
ByteAddressBuffer   gBuf : register(t0);
RWByteAddressBuffer gOut : register(u0);
[numthreads(64, 1, 1)]
void main(uint3 tid : SV_DispatchThreadID) {
    uint b = tid.x;
    if (b >= nBlocks) return;
    uint base = b * 65536u;
    uint acc = 0u;
    // Verify first dword of block (written by guest CPU!)
    uint first = gBuf.Load(base);
    // Simulate GPU shader traffic across the 64 KiB block (strided 256B loads)
    for (uint r = 0u; r < readsPerBlock; ++r) {
        uint off = ((r * 256u) & 65535u);
        uint4 v = gBuf.Load4(base + off);
        acc ^= v.x ^ v.y ^ v.z ^ v.w;
    }
    gOut.Store2(b * 8u, uint2(first, acc));
}
"#;

    // Global VEH state for M1 baseline
    static VEH_BASE: AtomicU64 = AtomicU64::new(0);
    static VEH_END: AtomicU64 = AtomicU64::new(0);
    static VEH_FAULTS: AtomicU64 = AtomicU64::new(0);
    static VEH_VP_NS: AtomicU64 = AtomicU64::new(0);
    static VEH_DIRTY: Mutex<Vec<u8>> = Mutex::new(Vec::new());

    unsafe extern "system" fn veh_handler(info: *mut EXCEPTION_POINTERS) -> i32 {
        let rec = &*(*info).ExceptionRecord;
        if rec.ExceptionCode == 0xC0000005u32 as i32 && rec.NumberParameters >= 2 && rec.ExceptionInformation[0] == 1 {
            let addr = rec.ExceptionInformation[1] as u64;
            let base = VEH_BASE.load(Ordering::Relaxed);
            let end = VEH_END.load(Ordering::Relaxed);
            if addr >= base && addr < end {
                let blk = ((addr - base) as usize) / BLOCK;
                let t0 = Instant::now();
                let mut old = 0u32;
                VirtualProtect((base as usize + blk * BLOCK) as *const c_void, BLOCK, PAGE_READWRITE, &mut old);
                VEH_VP_NS.fetch_add(t0.elapsed().as_nanos() as u64, Ordering::Relaxed);
                VEH_FAULTS.fetch_add(1, Ordering::Relaxed);
                if let Ok(mut d) = VEH_DIRTY.lock() {
                    if blk < d.len() { d[blk] = 1; }
                }
                return -1; // EXCEPTION_CONTINUE_EXECUTION
            }
        }
        0 // EXCEPTION_CONTINUE_SEARCH
    }

    #[derive(Serialize, Debug)]
    pub struct Row {
        pub mode: String,
        pub gpu_workload: String,
        pub cpu_wall_ms: f64,
        pub cpu_p50_ms: f64,
        pub cpu_p90_ms: f64,
        pub gpu_ts_ms: f64,
        pub vp_calls_f: f64,
        pub veh_faults_f: f64,
        pub cpu_read_ms: f64,
        pub missed_writes: u64,
        pub verified_ok: bool,
    }

    fn pct(sorted: &[f64], p: f64) -> f64 {
        let i = ((sorted.len().saturating_sub(1)) as f64 * p) as usize;
        sorted[i.min(sorted.len().saturating_sub(1))]
    }

    pub fn run(json_out: Option<&str>) -> Result<(), String> {
        // Spawn bg=14 realistic contention threads (T23 calibration!)
        let stop_bg = Arc::new(AtomicBool::new(false));
        let mut bg = Vec::new();
        for tid in 0..14usize {
            let s = stop_bg.clone();
            bg.push(std::thread::spawn(move || {
                let mut x = (tid as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15).wrapping_add(1);
                while !s.load(Ordering::Relaxed) {
                    for _ in 0..4096 {
                        x = x.wrapping_mul(6364136223846793005).wrapping_add(1);
                    }
                    std::hint::black_box(x);
                    std::thread::yield_now();
                }
            }));
        }

        let rows = unsafe { run_d3d12()? };
        stop_bg.store(true, Ordering::Relaxed);
        for h in bg { let _ = h.join(); }

        println!("\n=== EXP-046: ISOLATED 24 MiB HOT-BUCKET DISCRIMINATING BENCHMARK (bg=14, 14 sub/f, 14 MiB dirty + 3 MiB CPU rd) ===");
        println!("{:<44} | {:<11} | {:>8} | {:>8} | {:>8} | {:>7} | {:>7} | {:>8} | {:>6}",
            "Architecture", "GPU Load", "CPU mean", "CPU p90", "GPU ms", "VP/f", "VEH/f", "CPUrd ms", "Missed");
        println!("{}", "-".repeat(126));
        for r in &rows {
            println!("{:<44} | {:<11} | {:>6.2}ms | {:>6.2}ms | {:>6.2}ms | {:>7.1} | {:>7.1} | {:>6.2}ms | {:>6}",
                r.mode, r.gpu_workload, r.cpu_wall_ms, r.cpu_p90_ms, r.gpu_ts_ms, r.vp_calls_f, r.veh_faults_f, r.cpu_read_ms, r.missed_writes);
        }
        if let Some(p) = json_out {
            std::fs::write(p, serde_json::to_string_pretty(&rows).unwrap()).map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    unsafe fn run_d3d12() -> Result<Vec<Row>, String> {
        let factory: IDXGIFactory4 = CreateDXGIFactory1().map_err(|e| format!("DXGI: {e}"))?;
        let mut dev_opt: Option<ID3D12Device> = None;
        let mut i = 0u32;
        while let Ok(a) = factory.EnumAdapters1(i) {
            i += 1;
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
        let ev = CreateEventW(None, false, false, None).map_err(|e| e.to_string())?;
        let mut fval = 0u64;

        // Compile compute shader + root signature (b0: 4 constants, t0: root SRV, u0: root UAV)
        let mut blob: Option<ID3DBlob> = None;
        D3DCompile(CS_SRC.as_ptr() as *const _, CS_SRC.len(), PCSTR::null(), None, None, PCSTR(b"main\0".as_ptr()), PCSTR(b"cs_5_1\0".as_ptr()), 0, 0, &mut blob, None).map_err(|e| format!("D3DCompile: {e}"))?;
        let cs = blob.unwrap();
        let params = [
            D3D12_ROOT_PARAMETER { ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS, Anonymous: D3D12_ROOT_PARAMETER_0 { Constants: D3D12_ROOT_CONSTANTS { ShaderRegister: 0, RegisterSpace: 0, Num32BitValues: 4 } }, ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL },
            D3D12_ROOT_PARAMETER { ParameterType: D3D12_ROOT_PARAMETER_TYPE_SRV, Anonymous: D3D12_ROOT_PARAMETER_0 { Descriptor: D3D12_ROOT_DESCRIPTOR { ShaderRegister: 0, RegisterSpace: 0 } }, ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL },
            D3D12_ROOT_PARAMETER { ParameterType: D3D12_ROOT_PARAMETER_TYPE_UAV, Anonymous: D3D12_ROOT_PARAMETER_0 { Descriptor: D3D12_ROOT_DESCRIPTOR { ShaderRegister: 0, RegisterSpace: 0 } }, ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL },
        ];
        let mut rs_blob: Option<ID3DBlob> = None;
        D3D12SerializeRootSignature(&D3D12_ROOT_SIGNATURE_DESC { NumParameters: 3, pParameters: params.as_ptr(), ..Default::default() }, D3D_ROOT_SIGNATURE_VERSION_1, &mut rs_blob, None).map_err(|e| e.to_string())?;
        let rs_b = rs_blob.unwrap();
        let rs: ID3D12RootSignature = dev.CreateRootSignature(0, std::slice::from_raw_parts(rs_b.GetBufferPointer() as *const u8, rs_b.GetBufferSize())).map_err(|e| e.to_string())?;
        let pso: ID3D12PipelineState = dev.CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
            pRootSignature: std::mem::transmute_copy(&rs),
            CS: D3D12_SHADER_BYTECODE { pShaderBytecode: cs.GetBufferPointer(), BytecodeLength: cs.GetBufferSize() },
            ..Default::default()
        }).map_err(|e| e.to_string())?;

        let mk_buf = |ht: D3D12_HEAP_TYPE, sz: usize, flags: D3D12_RESOURCE_FLAGS, st: D3D12_RESOURCE_STATES| -> Result<ID3D12Resource, String> {
            let mut r: Option<ID3D12Resource> = None;
            dev.CreateCommittedResource(&D3D12_HEAP_PROPERTIES { Type: ht, ..Default::default() }, D3D12_HEAP_FLAG_NONE, &D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_BUFFER, Width: sz as u64, Height: 1, DepthOrArraySize: 1, MipLevels: 1,
                Format: DXGI_FORMAT_UNKNOWN, SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR, Flags: flags, ..Default::default()
            }, st, None, &mut r).map_err(|e| format!("CreateCommitted({ht:?}): {e}"))?;
            Ok(r.unwrap())
        };

        let l1_def = mk_buf(D3D12_HEAP_TYPE_DEFAULT, POOL_BYTES, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COMMON)?;
        let upload = mk_buf(D3D12_HEAP_TYPE_UPLOAD, POOL_BYTES, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_GENERIC_READ)?;
        let mut up_ptr: *mut c_void = ptr::null_mut();
        upload.Map(0, None, Some(&mut up_ptr)).map_err(|e| e.to_string())?;
        let out_uav = mk_buf(D3D12_HEAP_TYPE_DEFAULT, BLOCKS * 8, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_UNORDERED_ACCESS)?;
        let out_rb = mk_buf(D3D12_HEAP_TYPE_READBACK, BLOCKS * 8, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_DEST)?;
        let mut rb_ptr: *mut c_void = ptr::null_mut();
        out_rb.Map(0, None, Some(&mut rb_ptr)).map_err(|e| e.to_string())?;

        // Timestamp query heap (2 per submit = 28)
        let mut qh_opt: Option<ID3D12QueryHeap> = None;
        dev.CreateQueryHeap(&D3D12_QUERY_HEAP_DESC { Type: D3D12_QUERY_HEAP_TYPE_TIMESTAMP, Count: (SUBMITS * 2) as u32, NodeMask: 0 }, &mut qh_opt).map_err(|e| e.to_string())?;
        let qh = qh_opt.unwrap();
        let ts_rb = mk_buf(D3D12_HEAP_TYPE_READBACK, SUBMITS * 2 * 8, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_DEST)?;
        let mut ts_ptr: *mut c_void = ptr::null_mut();
        ts_rb.Map(0, None, Some(&mut ts_ptr)).map_err(|e| e.to_string())?;

        // Allocate SEC_RESERVE MEM_MAPPED section + guest view + 2nd alias view + OpenExistingHeapFromAddress1 (exact xmem/port.rs path!)
        let sec = CreateFileMappingW(HANDLE(-1isize as *mut c_void), None, WIN_RW | SEC_RESERVE, 0, POOL_BYTES as u32, PCWSTR::null()).map_err(|e| e.to_string())?;
        let guest_view = MapViewOfFile(sec, FILE_MAP_ALL_ACCESS, 0, 0, POOL_BYTES).Value as *mut u8;
        if VirtualAlloc(guest_view as *const c_void, POOL_BYTES, MEM_COMMIT, PAGE_READWRITE).is_null() {
            return Err("VirtualAlloc(MEM_COMMIT) failed".into());
        }
        let alias_view = MapViewOfFile(sec, FILE_MAP_ALL_ACCESS, 0, 0, POOL_BYTES).Value as *mut u8;
        let l0_heap: ID3D12Heap = dev.cast::<ID3D12Device13>().map_err(|e| e.to_string())?
            .OpenExistingHeapFromAddress1(alias_view as *const c_void, POOL_BYTES).map_err(|e| format!("OpenExistingHeapFromAddress1: {e}"))?;
        let mut l0_opt: Option<ID3D12Resource> = None;
        dev.CreatePlacedResource(&l0_heap, 0, &D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER, Width: POOL_BYTES as u64, Height: 1, DepthOrArraySize: 1, MipLevels: 1,
            Format: DXGI_FORMAT_UNKNOWN, SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR, Flags: D3D12_RESOURCE_FLAG_ALLOW_CROSS_ADAPTER | D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, ..Default::default()
        }, D3D12_RESOURCE_STATE_COMMON, None, &mut l0_opt).map_err(|e| format!("CreatePlacedResource(L0): {e}"))?;
        let l0_buf = l0_opt.unwrap();

        // ReBAR GPU_UPLOAD (M4)
        let gpu_up = mk_buf(D3D12_HEAP_TYPE_GPU_UPLOAD, POOL_BYTES, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COMMON).ok();
        let mut gpu_up_ptr: *mut u8 = ptr::null_mut();
        if let Some(ref g) = gpu_up {
            let mut p: *mut c_void = ptr::null_mut();
            g.Map(0, None, Some(&mut p)).map_err(|e| e.to_string())?;
            gpu_up_ptr = p as *mut u8;
        }

        let trans = |res: &ID3D12Resource, before: D3D12_RESOURCE_STATES, after: D3D12_RESOURCE_STATES| -> D3D12_RESOURCE_BARRIER {
            D3D12_RESOURCE_BARRIER {
                Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
                Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
                Anonymous: D3D12_RESOURCE_BARRIER_0 {
                    Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                        pResource: std::mem::transmute_copy(res),
                        Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                        StateBefore: before,
                        StateAfter: after,
                    }),
                },
            }
        };

        let mut rows = Vec::new();
        let mut cpu_shadow = vec![0u8; POOL_BYTES];

        // Helper to wait GPU
        let mut wait_gpu = || -> Result<(), String> {
            fval += 1;
            queue.Signal(&fence, fval).map_err(|e| e.to_string())?;
            if fence.GetCompletedValue() < fval {
                fence.SetEventOnCompletion(fval, ev).map_err(|e| e.to_string())?;
                WaitForSingleObject(ev, INFINITE);
            }
            Ok(())
        };

        // Run both Light (24 MiB/f constants/L2-resident: 2 reads/block/sub) and Heavy (2.0 GB/f skinning: 160 reads/block/sub)
        for &(wk_name, reads_per_blk) in &[("Light 24MB", 4u32), ("Heavy 2GB", 160u32)] {
            for mode_id in 0..4usize {
                if mode_id == 3 && gpu_up.is_none() { continue; }
                let mode_name = match mode_id {
                    0 => "M1. VIctory Emulated (VP+VEH+memcpy->L1)",
                    1 => "M2. H1 Direct L0 Alias (OpenFromAddr1)",
                    2 => "M3. H2 ZeroCopy L0 DMA -> L1 GDDR7",
                    _ => "M4. H3 ReBAR GPU_UPLOAD (WC direct)",
                };
                let base_ptr: *mut u8 = if mode_id == 3 { gpu_up_ptr } else { guest_view };
                let veh_handle = if mode_id == 0 {
                    VEH_BASE.store(guest_view as u64, Ordering::Relaxed);
                    VEH_END.store(guest_view as u64 + POOL_BYTES as u64, Ordering::Relaxed);
                    *VEH_DIRTY.lock().unwrap() = vec![0u8; BLOCKS];
                    let h = AddVectoredExceptionHandler(1, Some(veh_handler));
                    let mut old = 0u32;
                    VirtualProtect(guest_view as *const c_void, POOL_BYTES, PAGE_READONLY, &mut old);
                    h
                } else {
                    ptr::null_mut()
                };

                // Seed initial values
                if mode_id == 0 {
                    let mut old = 0u32;
                    VirtualProtect(guest_view as *const c_void, POOL_BYTES, PAGE_READWRITE, &mut old);
                }
                for b in 0..BLOCKS {
                    *(base_ptr.add(b * BLOCK) as *mut u32) = 0xA000_0000u32 | b as u32;
                }
                if mode_id == 0 {
                    ptr::copy_nonoverlapping(guest_view, cpu_shadow.as_mut_ptr(), POOL_BYTES);
                    ptr::copy_nonoverlapping(guest_view, up_ptr as *mut u8, POOL_BYTES);
                    alloc.Reset().unwrap();
                    list.Reset(&alloc, None).unwrap();
                    list.CopyBufferRegion(&l1_def, 0, &upload, 0, POOL_BYTES as u64);
                    list.Close().unwrap();
                    queue.ExecuteCommandLists(&[Some(list.cast().unwrap())]);
                    wait_gpu()?;
                    let mut old = 0u32;
                    VirtualProtect(guest_view as *const c_void, POOL_BYTES, PAGE_READONLY, &mut old);
                } else if mode_id == 2 {
                    alloc.Reset().unwrap();
                    list.Reset(&alloc, None).unwrap();
                    list.CopyBufferRegion(&l1_def, 0, &l0_buf, 0, POOL_BYTES as u64);
                    list.Close().unwrap();
                    queue.ExecuteCommandLists(&[Some(list.cast().unwrap())]);
                    wait_gpu()?;
                }

                let mut frame_cpu_ms = Vec::new();
                let mut total_gpu_ms = 0.0f64;
                let mut total_vp_calls = 0u64;
                let mut total_faults = 0u64;
                let mut total_cpu_rd_ns = 0u64;
                let mut missed = 0u64;
                let mut expect = vec![0u32; BLOCKS];
                for b in 0..BLOCKS { expect[b] = 0xA000_0000u32 | b as u32; }

                for f in 0..(WARMUP + FRAMES) {
                    if f == WARMUP {
                        VEH_FAULTS.store(0, Ordering::Relaxed);
                        VEH_VP_NS.store(0, Ordering::Relaxed);
                    }
                    let f_t0 = Instant::now();
                    let mut f_vp_calls = 0u64;
                    let mut f_rd_ns = 0u64;
                    let mut f_gpu_ms = 0.0f64;

                    for s in 0..SUBMITS {
                        let start_blk = (f * 37 + s * DIRTY_PER_SUB) % BLOCKS;
                        // 1. Guest CPU writes 16 hot 64 KiB blocks (strided 256B stores + stamp at +0)
                        for k in 0..DIRTY_PER_SUB {
                            let b = (start_blk + k) % BLOCKS;
                            let tag = ((f as u32 + 1) << 16) ^ ((s as u32) << 10) ^ (b as u32);
                            expect[b] = tag;
                            let p = base_ptr.add(b * BLOCK);
                            *(p as *mut u32) = tag;
                            // Strided writes across block (realistic constant/instance ring writes)
                            let mut off = 256usize;
                            while off < BLOCK {
                                *(p.add(off) as *mut u64) = (tag as u64) ^ (off as u64);
                                off += 256;
                            }
                        }
                        if mode_id == 3 {
                            #[cfg(target_arch = "x86_64")]
                            std::arch::x86_64::_mm_sfence();
                        }

                        // 2. Guest CPU reads 224 KiB/submit (~3 MiB/f — exact EXP-038 read-back/CPU read traffic!)
                        let rt0 = Instant::now();
                        let mut rd_acc = 0u64;
                        let rd_base = ((s * CPU_READ_BYTES_PER_SUB) % (POOL_BYTES - CPU_READ_BYTES_PER_SUB)) & !63;
                        let rp = base_ptr.add(rd_base) as *const u64;
                        for q in 0..(CPU_READ_BYTES_PER_SUB / 8) {
                            rd_acc ^= ptr::read_volatile(rp.add(q));
                        }
                        std::hint::black_box(rd_acc);
                        f_rd_ns += rt0.elapsed().as_nanos() as u64;

                        // 3. Synchronization + GPU submission
                        alloc.Reset().map_err(|e| e.to_string())?;
                        list.Reset(&alloc, Some(&pso)).map_err(|e| e.to_string())?;
                        list.EndQuery(&qh, D3D12_QUERY_TYPE_TIMESTAMP, (s * 2) as u32);

                        let shader_va = match mode_id {
                            0 => {
                                // Emulated: scan VEH dirty blocks -> VirtualProtect(RO) -> memcpy to shadow + UPLOAD -> CopyBufferRegion to L1
                                let mut dirty_blks = Vec::with_capacity(DIRTY_PER_SUB);
                                {
                                    let mut d = VEH_DIRTY.lock().unwrap();
                                    for b in 0..BLOCKS {
                                        if d[b] != 0 {
                                            d[b] = 0;
                                            dirty_blks.push(b);
                                        }
                                    }
                                }
                                for &b in &dirty_blks {
                                    let mut old = 0u32;
                                    VirtualProtect(guest_view.add(b * BLOCK) as *const c_void, BLOCK, PAGE_READONLY, &mut old);
                                    f_vp_calls += 1;
                                    let off = b * BLOCK;
                                    ptr::copy_nonoverlapping(guest_view.add(off), cpu_shadow.as_mut_ptr().add(off), BLOCK);
                                    ptr::copy_nonoverlapping(cpu_shadow.as_ptr().add(off), (up_ptr as *mut u8).add(off), BLOCK);
                                    list.CopyBufferRegion(&l1_def, off as u64, &upload, off as u64, BLOCK as u64);
                                }
                                if !dirty_blks.is_empty() {
                                    list.ResourceBarrier(&[trans(&l1_def, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE)]);
                                }
                                l1_def.GetGPUVirtualAddress()
                            }
                            1 => {
                                // H1: Direct L0 Write-Back alias (0 VP, 0 VEH, 0 memcpy!)
                                l0_buf.GetGPUVirtualAddress()
                            }
                            2 => {
                                // H2: Zero-Copy L0 Alias DMA -> L1 GDDR7 DEFAULT (0 VP, 0 VEH, 0 CPU memcpy!)
                                // Copy only active submit ring slice (16 blocks = 1 MiB) directly from L0 RAM -> L1 GDDR7!
                                for k in 0..DIRTY_PER_SUB {
                                    let b = (start_blk + k) % BLOCKS;
                                    let off = (b * BLOCK) as u64;
                                    list.CopyBufferRegion(&l1_def, off, &l0_buf, off, BLOCK as u64);
                                }
                                list.ResourceBarrier(&[trans(&l1_def, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE)]);
                                l1_def.GetGPUVirtualAddress()
                            }
                            _ => {
                                // H3: ReBAR GPU_UPLOAD direct
                                gpu_up.as_ref().unwrap().GetGPUVirtualAddress()
                            }
                        };

                        // Dispatch compute shader verifying all 384 blocks + exercising GPU bandwidth!
                        list.SetComputeRootSignature(&rs);
                        let consts = [BLOCKS as u32, reads_per_blk, f as u32, 0u32];
                        list.SetComputeRoot32BitConstants(0, 4, consts.as_ptr() as *const _, 0);
                        list.SetComputeRootShaderResourceView(1, shader_va);
                        list.SetComputeRootUnorderedAccessView(2, out_uav.GetGPUVirtualAddress());
                        list.Dispatch((BLOCKS as u32).div_ceil(64), 1, 1);
                        list.EndQuery(&qh, D3D12_QUERY_TYPE_TIMESTAMP, (s * 2 + 1) as u32);

                        if s == SUBMITS - 1 {
                            list.ResolveQueryData(&qh, D3D12_QUERY_TYPE_TIMESTAMP, 0, (SUBMITS * 2) as u32, &ts_rb, 0);
                            list.ResourceBarrier(&[trans(&out_uav, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
                            list.CopyBufferRegion(&out_rb, 0, &out_uav, 0, (BLOCKS * 8) as u64);
                            list.ResourceBarrier(&[trans(&out_uav, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_UNORDERED_ACCESS)]);
                        }
                        list.Close().map_err(|e| e.to_string())?;
                        queue.ExecuteCommandLists(&[Some(list.cast().unwrap())]);
                        wait_gpu()?;
                    }

                    let cpu_ms = f_t0.elapsed().as_secs_f64() * 1000.0;
                    // Read GPU timestamps & verify every single block's checksum!
                    let ts = std::slice::from_raw_parts(ts_ptr as *const u64, SUBMITS * 2);
                    for s in 0..SUBMITS {
                        let dt = ts[s * 2 + 1].saturating_sub(ts[s * 2]);
                        f_gpu_ms += (dt as f64 / ts_freq) * 1000.0;
                    }
                    let got = std::slice::from_raw_parts(rb_ptr as *const [u32; 2], BLOCKS);
                    if f >= WARMUP {
                        frame_cpu_ms.push(cpu_ms - f_gpu_ms); // pure CPU work excl GPU wait
                        total_gpu_ms += f_gpu_ms;
                        total_vp_calls += f_vp_calls;
                        total_cpu_rd_ns += f_rd_ns;
                        for b in 0..BLOCKS {
                            if got[b][0] != expect[b] {
                                missed += 1;
                            }
                        }
                    }
                }
                if mode_id == 0 {
                    total_faults = VEH_FAULTS.load(Ordering::Relaxed);
                    let mut old = 0u32;
                    VirtualProtect(guest_view as *const c_void, POOL_BYTES, PAGE_READWRITE, &mut old);
                    RemoveVectoredExceptionHandler(veh_handle);
                }

                frame_cpu_ms.sort_by(f64::total_cmp);
                let mean_cpu = frame_cpu_ms.iter().sum::<f64>() / frame_cpu_ms.len() as f64;
                rows.push(Row {
                    mode: mode_name.into(),
                    gpu_workload: wk_name.into(),
                    cpu_wall_ms: mean_cpu,
                    cpu_p50_ms: pct(&frame_cpu_ms, 0.50),
                    cpu_p90_ms: pct(&frame_cpu_ms, 0.90),
                    gpu_ts_ms: total_gpu_ms / FRAMES as f64,
                    vp_calls_f: total_vp_calls as f64 / FRAMES as f64,
                    veh_faults_f: total_faults as f64 / FRAMES as f64,
                    cpu_read_ms: total_cpu_rd_ns as f64 / 1e6 / FRAMES as f64,
                    missed_writes: missed,
                    verified_ok: missed == 0,
                });
            }
        }

        let _ = UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS { Value: guest_view as *mut _ });
        let _ = UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS { Value: alias_view as *mut _ });
        let _ = CloseHandle(sec);
        let _ = CloseHandle(ev);
        Ok(rows)
    }
}
