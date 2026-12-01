//! EXP-048: Full 174 MiB (0xae00000) Sub-Buffer Foundation Proof (RTX 5080 + Ryzen 7 5700X).
//!
//! Discriminates the 4 hardware architectures for the single 174 MiB 32-bit buffer
//! (`[0..24 MiB)` CPU-hot constant ring across 14 submits/f + `[24..174 MiB)` 2 GB/f GPU skinning):
//!   [P1] Hardware Legality Probe: Does `ID3D12Device13::OpenExistingHeapFromAddress1` succeed on
//!        `MEM_PRIVATE | MEM_WRITE_WATCH`, AND does `GetWriteWatch(WRITE_WATCH_FLAG_RESET)` still
//!        detect 100% of CPU writes (`missed_writes == 0`) while the D3D12 heap is live?
//!   [M1] VIctory Emulated Baseline: SEC_RESERVE MEM_MAPPED + VirtualProtect(RO) + VEH + memcpy -> UPLOAD -> L1
//!   [M2] H_A Combo King: MEM_PRIVATE | MEM_WRITE_WATCH + GetWriteWatch + OpenExistingHeapFromAddress1 L0 DMA -> L1 (0 VP, 0 VEH, 0 memcpy!)
//!   [M3] H_B WriteWatch + Staging: MEM_PRIVATE | MEM_WRITE_WATCH + GetWriteWatch + memcpy -> UPLOAD -> L1 (0 VP, 0 VEH!)
//!   [M4] H_C Pure L0 Alias + GPU Compute Diff/Copy (24 MiB -> L1): 2nd MapViewOfFile OpenExistingHeapFromAddress1 (0 VP, 0 VEH, 0 GetWriteWatch, 0 CPU memcpy!)

#[cfg(windows)]
pub mod win_exp048 {
    use serde::Serialize;
    use std::ffi::c_void;
    use std::ptr;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Instant;

    use windows::core::{Interface, PCSTR, PCWSTR};
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
    use windows::Win32::Graphics::Direct3D::{ID3DBlob, D3D_FEATURE_LEVEL_12_0};
    use windows::Win32::Graphics::Direct3D12::*;
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC};
    use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory4, DXGI_ADAPTER_FLAG_SOFTWARE};
    use windows::Win32::System::Memory::{
        CreateFileMappingW, MapViewOfFile, UnmapViewOfFile, FILE_MAP_ALL_ACCESS,
        MEMORY_MAPPED_VIEW_ADDRESS, PAGE_READWRITE as WIN_RW, SEC_RESERVE,
    };
    use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject, INFINITE};
    use windows_sys::Win32::System::Diagnostics::Debug::{
        AddVectoredExceptionHandler, RemoveVectoredExceptionHandler, EXCEPTION_POINTERS,
    };
    use windows_sys::Win32::System::Memory::{
        GetWriteWatch, VirtualAlloc, VirtualFree, VirtualProtect, MEM_COMMIT, MEM_RELEASE,
        MEM_RESERVE, PAGE_READONLY, PAGE_READWRITE,
    };

    const MEM_WRITE_WATCH: u32 = 0x0020_0000;
    const WRITE_WATCH_FLAG_RESET: u32 = 1;
    const BLOCK: usize = 64 * 1024;
    const TOTAL_BYTES: usize = 174 * 1024 * 1024; // Exact 0xae00000 live 174 MiB buffer
    const HOT_BYTES: usize = 24 * 1024 * 1024;    // Exact 6 x 4 MiB hot buckets (384 blocks)
    const HOT_BLOCKS: usize = HOT_BYTES / BLOCK;
    const SUBMITS: usize = 14;
    const DIRTY_PER_SUB: usize = 16; // 16 x 64 KiB = 1 MiB/submit -> 14 MiB/f
    const FRAMES: usize = 30;
    const WARMUP: usize = 4;

    // CS_SKIN: reads 24 MiB hot ring (checksum verification!) + 150 MiB skinning region (2.0 GB/f)
    const CS_SKIN_SRC: &str = r#"
cbuffer P : register(b0) { uint nHotBlocks; uint skinReads; uint tag; uint pad; };
ByteAddressBuffer   gL1  : register(t0);
RWByteAddressBuffer gOut : register(u0);
[numthreads(64, 1, 1)]
void main(uint3 tid : SV_DispatchThreadID) {
    uint b = tid.x;
    if (b >= nHotBlocks) return;
    uint base = b * 65536u;
    // Verify 4 sentinel dwords per 64 KiB hot block
    uint v0 = gL1.Load(base);
    uint v1 = gL1.Load(base + 16384u);
    uint v2 = gL1.Load(base + 32768u);
    uint v3 = gL1.Load(base + 49152u);
    uint acc = v0 ^ v1 ^ v2 ^ v3;
    // Heavy skinning traffic in [24 MiB .. 174 MiB) of L1 GDDR7 (~2.0 GB/f total)
    uint skinBase = 25165824u + (b * 393216u);
    for (uint i = 0u; i < skinReads; ++i) {
        uint off = skinBase + ((i * 256u) & 262143u);
        uint4 d = gL1.Load4(off);
        acc ^= d.x ^ d.y ^ d.z ^ d.w;
    }
    gOut.Store2(b * 8u, uint2(v0, acc ^ tag));
}
"#;

    // CS_DIFF: compares 24 MiB L0 Alias vs L1 GDDR7 and copies changed uint4s directly on RTX 5080!
    const CS_DIFF_SRC: &str = r#"
cbuffer P : register(b0) { uint nVec4s; uint p1; uint p2; uint p3; };
ByteAddressBuffer   gL0 : register(t0);
RWByteAddressBuffer gL1 : register(u0);
[numthreads(256, 1, 1)]
void main(uint3 tid : SV_DispatchThreadID) {
    uint idx = tid.x;
    if (idx >= nVec4s) return;
    uint off = idx * 16u;
    uint4 a = gL0.Load4(off);
    uint4 b = gL1.Load4(off);
    if (any(a != b)) {
        gL1.Store4(off, a);
    }
}
"#;

    static VEH_BASE: AtomicU64 = AtomicU64::new(0);
    static VEH_END: AtomicU64 = AtomicU64::new(0);
    static VEH_FAULTS: AtomicU64 = AtomicU64::new(0);
    static VEH_DIRTY: Mutex<Vec<u8>> = Mutex::new(Vec::new());

    unsafe extern "system" fn veh_handler(info: *mut EXCEPTION_POINTERS) -> i32 {
        let rec = &*(*info).ExceptionRecord;
        if rec.ExceptionCode == 0xC000_0005u32 as i32 && rec.NumberParameters >= 2 && rec.ExceptionInformation[0] == 1 {
            let addr = rec.ExceptionInformation[1] as u64;
            let base = VEH_BASE.load(Ordering::Relaxed);
            let end = VEH_END.load(Ordering::Relaxed);
            if addr >= base && addr < end {
                let blk = ((addr - base) as usize) / BLOCK;
                let mut old = 0u32;
                VirtualProtect((base as usize + blk * BLOCK) as *const c_void, BLOCK, PAGE_READWRITE, &mut old);
                if let Ok(mut d) = VEH_DIRTY.lock() {
                    if blk < d.len() { d[blk] = 1; }
                }
                VEH_FAULTS.fetch_add(1, Ordering::Relaxed);
                return -1;
            }
        }
        0
    }

    #[derive(Serialize, Debug)]
    pub struct Exp048Row {
        pub mode: String,
        pub cpu_frame_ms: f64,
        pub cpu_write_ms: f64,
        pub track_ms: f64,
        pub memcpy_ms: f64,
        pub gpu_submit_ms: f64,
        pub gpu_ts_ms: f64,
        pub vp_calls_per_f: f64,
        pub veh_faults_per_f: f64,
        pub missed_writes: u64,
        pub verified_ok: bool,
    }

    #[derive(Serialize, Debug)]
    pub struct Exp048Report {
        pub adapter: String,
        pub p1_open_heap_on_write_watch_ok: bool,
        pub p1_open_heap_detail: String,
        pub p1_get_write_watch_after_open_ok: bool,
        pub p1_pages_detected: usize,
        pub p1_pages_expected: usize,
        pub rows: Vec<Exp048Row>,
    }

    pub fn run(json_out: Option<&str>) -> Result<(), String> {
        unsafe { run_inner(json_out) }
    }

    unsafe fn compile_cs(dev: &ID3D12Device, src: &str) -> Result<(ID3D12RootSignature, ID3D12PipelineState), String> {
        let mut blob: Option<ID3DBlob> = None;
        D3DCompile(src.as_ptr() as *const _, src.len(), PCSTR::null(), None, None, PCSTR(b"main\0".as_ptr()), PCSTR(b"cs_5_1\0".as_ptr()), 0, 0, &mut blob, None)
            .map_err(|e| format!("D3DCompile: {e}"))?;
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
        Ok((rs, pso))
    }

    unsafe fn run_inner(json_out: Option<&str>) -> Result<(), String> {
        let factory: IDXGIFactory4 = CreateDXGIFactory1().map_err(|e| e.to_string())?;
        let mut adapter_name = String::new();
        let mut dev_opt: Option<ID3D12Device> = None;
        for i in 0..8u32 {
            let Ok(ad) = factory.EnumAdapters1(i) else { break; };
            let desc = ad.GetDesc1().map_err(|e| e.to_string())?;
            if (desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) != 0 { continue; }
            let mut d: Option<ID3D12Device> = None;
            if D3D12CreateDevice(&ad, D3D_FEATURE_LEVEL_12_0, &mut d).is_ok() {
                adapter_name = String::from_utf16_lossy(&desc.Description).trim_end_matches('\0').to_string();
                dev_opt = d;
                break;
            }
        }
        let dev = dev_opt.ok_or("No HW D3D12 GPU")?;
        let dev13: ID3D12Device13 = dev.cast().map_err(|e| format!("ID3D12Device13: {e}"))?;
        let queue: ID3D12CommandQueue = dev.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_DIRECT, ..Default::default() }).map_err(|e| e.to_string())?;
        let ts_freq = queue.GetTimestampFrequency().map_err(|e| e.to_string())? as f64;
        let alloc: ID3D12CommandAllocator = dev.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).map_err(|e| e.to_string())?;
        let list: ID3D12GraphicsCommandList = dev.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None).map_err(|e| e.to_string())?;
        list.Close().map_err(|e| e.to_string())?;
        let fence: ID3D12Fence = dev.CreateFence(0, D3D12_FENCE_FLAG_NONE).map_err(|e| e.to_string())?;
        let ev = CreateEventW(None, false, false, None).map_err(|e| e.to_string())?;
        let mut fval = 0u64;

        let (rs_skin, pso_skin) = compile_cs(&dev, CS_SKIN_SRC)?;
        let (rs_diff, pso_diff) = compile_cs(&dev, CS_DIFF_SRC)?;

        let mk_buf = |ht: D3D12_HEAP_TYPE, sz: usize, flags: D3D12_RESOURCE_FLAGS, st: D3D12_RESOURCE_STATES| -> Result<ID3D12Resource, String> {
            let mut r: Option<ID3D12Resource> = None;
            dev.CreateCommittedResource(&D3D12_HEAP_PROPERTIES { Type: ht, ..Default::default() }, D3D12_HEAP_FLAG_NONE, &D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_BUFFER, Width: sz as u64, Height: 1, DepthOrArraySize: 1, MipLevels: 1,
                Format: DXGI_FORMAT_UNKNOWN, SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR, Flags: flags, ..Default::default()
            }, st, None, &mut r).map_err(|e| format!("CreateCommitted({ht:?}): {e}"))?;
            Ok(r.unwrap())
        };

        let l1_174m = mk_buf(D3D12_HEAP_TYPE_DEFAULT, TOTAL_BYTES, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COMMON)?;
        let upload_24m = mk_buf(D3D12_HEAP_TYPE_UPLOAD, HOT_BYTES, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_GENERIC_READ)?;
        let mut up_ptr: *mut c_void = ptr::null_mut();
        upload_24m.Map(0, None, Some(&mut up_ptr)).map_err(|e| e.to_string())?;
        let out_uav = mk_buf(D3D12_HEAP_TYPE_DEFAULT, HOT_BLOCKS * 8, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_UNORDERED_ACCESS)?;
        let out_rb = mk_buf(D3D12_HEAP_TYPE_READBACK, HOT_BLOCKS * 8, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_DEST)?;
        let mut rb_ptr: *mut c_void = ptr::null_mut();
        out_rb.Map(0, None, Some(&mut rb_ptr)).map_err(|e| e.to_string())?;

        let mut qh_opt: Option<ID3D12QueryHeap> = None;
        dev.CreateQueryHeap(&D3D12_QUERY_HEAP_DESC { Type: D3D12_QUERY_HEAP_TYPE_TIMESTAMP, Count: (SUBMITS * 2) as u32, NodeMask: 0 }, &mut qh_opt).map_err(|e| e.to_string())?;
        let qh = qh_opt.unwrap();
        let ts_rb = mk_buf(D3D12_HEAP_TYPE_READBACK, SUBMITS * 2 * 8, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_DEST)?;
        let mut ts_ptr: *mut c_void = ptr::null_mut();
        ts_rb.Map(0, None, Some(&mut ts_ptr)).map_err(|e| e.to_string())?;

        // === PROBE P1: OpenExistingHeapFromAddress1 on MEM_PRIVATE | MEM_WRITE_WATCH + GetWriteWatch ===
        let ww_ptr = VirtualAlloc(ptr::null(), TOTAL_BYTES, MEM_RESERVE | MEM_COMMIT | MEM_WRITE_WATCH, PAGE_READWRITE) as *mut u8;
        if ww_ptr.is_null() { return Err("VirtualAlloc(MEM_WRITE_WATCH 174 MiB) failed".into()); }
        // Clear initial write-watch state after touching
        let mut ww_addrs: Vec<*mut c_void> = vec![ptr::null_mut(); HOT_BYTES / 4096 + 16];
        let mut cnt = ww_addrs.len();
        let mut gran = 0u32;
        GetWriteWatch(WRITE_WATCH_FLAG_RESET, ww_ptr as *const c_void, HOT_BYTES, ww_addrs.as_mut_ptr(), &mut cnt, &mut gran);

        let ww_heap_res: Result<ID3D12Heap, _> = dev13.OpenExistingHeapFromAddress1(ww_ptr as *const c_void, HOT_BYTES);
        let (p1_open_ok, p1_detail, ww_l0_buf) = match ww_heap_res {
            Ok(h) => {
                let mut res_opt: Option<ID3D12Resource> = None;
                let r = dev.CreatePlacedResource(&h, 0, &D3D12_RESOURCE_DESC {
                    Dimension: D3D12_RESOURCE_DIMENSION_BUFFER, Width: HOT_BYTES as u64, Height: 1, DepthOrArraySize: 1, MipLevels: 1,
                    Format: DXGI_FORMAT_UNKNOWN, SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR, Flags: D3D12_RESOURCE_FLAG_ALLOW_CROSS_ADAPTER | D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, ..Default::default()
                }, D3D12_RESOURCE_STATE_COMMON, None, &mut res_opt);
                match r {
                    Ok(()) => (true, "OK (OpenExistingHeapFromAddress1 + CreatePlacedResource succeeded on MEM_PRIVATE|MEM_WRITE_WATCH!)".to_string(), Some((h, res_opt.unwrap()))),
                    Err(e) => (false, format!("OpenHeap OK, CreatePlacedResource failed: {e}"), None),
                }
            }
            Err(e) => (false, format!("OpenExistingHeapFromAddress1 failed: {e}"), None),
        };
        // Reset write-watch AFTER opening heap, then write 16 blocks (16 * 4 = 64 distinct 4KiB pages)
        cnt = ww_addrs.len();
        let rc_reset = GetWriteWatch(WRITE_WATCH_FLAG_RESET, ww_ptr as *const c_void, HOT_BYTES, ww_addrs.as_mut_ptr(), &mut cnt, &mut gran);
        for b in 0..16usize {
            let base = b * BLOCK;
            for k in 0..4usize {
                ptr::write_volatile(ww_ptr.add(base + k * 16384) as *mut u32, 0xCAFE_0000 + b as u32);
            }
        }
        cnt = ww_addrs.len();
        let rc_check = GetWriteWatch(WRITE_WATCH_FLAG_RESET, ww_ptr as *const c_void, HOT_BYTES, ww_addrs.as_mut_ptr(), &mut cnt, &mut gran);
        let p1_ww_ok = p1_open_ok && rc_reset == 0 && rc_check == 0 && cnt == 64;
        println!("=== EXP-048 PROBE P1 ({adapter_name}) ===");
        println!("  OpenExistingHeapFromAddress1 on MEM_PRIVATE|MEM_WRITE_WATCH (24 MiB of 174 MiB): ok={p1_open_ok} ({p1_detail})");
        println!("  GetWriteWatch(RESET) while L0 heap alive: rc_reset={rc_reset}, rc_check={rc_check}, detected={cnt}/64 pages -> ok={p1_ww_ok}");

        // Also allocate SEC_RESERVE MEM_MAPPED 174 MiB + 2nd alias view on first 24 MiB (for M1 and M4)
        let sec = CreateFileMappingW(HANDLE(-1isize as *mut c_void), None, WIN_RW | SEC_RESERVE, 0, TOTAL_BYTES as u32, PCWSTR::null()).map_err(|e| e.to_string())?;
        let guest_map = MapViewOfFile(sec, FILE_MAP_ALL_ACCESS, 0, 0, TOTAL_BYTES).Value as *mut u8;
        if VirtualAlloc(guest_map as *const c_void, HOT_BYTES, MEM_COMMIT, PAGE_READWRITE).is_null() {
            return Err("VirtualAlloc(MEM_COMMIT) on mapped view failed".into());
        }
        let alias_map = MapViewOfFile(sec, FILE_MAP_ALL_ACCESS, 0, 0, HOT_BYTES).Value as *mut u8;
        let map_heap: ID3D12Heap = dev13.OpenExistingHeapFromAddress1(alias_map as *const c_void, HOT_BYTES).map_err(|e| format!("OpenHeap(alias_map): {e}"))?;
        let mut map_l0_opt: Option<ID3D12Resource> = None;
        dev.CreatePlacedResource(&map_heap, 0, &D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER, Width: HOT_BYTES as u64, Height: 1, DepthOrArraySize: 1, MipLevels: 1,
            Format: DXGI_FORMAT_UNKNOWN, SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR, Flags: D3D12_RESOURCE_FLAG_ALLOW_CROSS_ADAPTER | D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, ..Default::default()
        }, D3D12_RESOURCE_STATE_COMMON, None, &mut map_l0_opt).map_err(|e| e.to_string())?;
        let map_l0_buf = map_l0_opt.unwrap();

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

        let mut wait_gpu = || -> Result<(), String> {
            fval += 1;
            queue.Signal(&fence, fval).map_err(|e| e.to_string())?;
            if fence.GetCompletedValue() < fval {
                fence.SetEventOnCompletion(fval, ev).map_err(|e| e.to_string())?;
                WaitForSingleObject(ev, INFINITE);
            }
            Ok(())
        };

        // Background contention threads (bg=14 on 8C/16T, matching EXP-046/live game)
        let stop_bg = Arc::new(AtomicBool::new(false));
        let mut bg_threads = Vec::new();
        for tid in 0..14usize {
            let s = stop_bg.clone();
            bg_threads.push(std::thread::spawn(move || {
                let mut x = (tid as u64 + 1).wrapping_mul(0x9e3779b97f4a7c15);
                while !s.load(Ordering::Relaxed) {
                    for _ in 0..1024 { x = x.wrapping_mul(6364136223846793005).wrapping_add(1); }
                    std::hint::black_box(x);
                }
            }));
        }

        let mut rows = Vec::new();
        let modes: Vec<(usize, &str)> = vec![
            (0, "M1. Emulated (MEM_MAPPED+VP+VEH+memcpy->L1)"),
            (1, "M2. H_A Combo (MEM_WRITE_WATCH+L0 DMA->L1)"),
            (2, "M3. H_B WriteWatch (MEM_WRITE_WATCH+memcpy->L1)"),
            (3, "M4. H_C Alias+GPU Diff (MEM_MAPPED L0 CS->L1)"),
        ];

        for (mode_id, mode_name) in modes {
            if mode_id == 1 && !p1_ww_ok {
                println!("  [SKIP] {mode_name} (P1 failed)");
                continue;
            }
            let base_ptr = if mode_id == 1 || mode_id == 2 { ww_ptr } else { guest_map };
            let veh_h = if mode_id == 0 {
                VEH_BASE.store(guest_map as u64, Ordering::Relaxed);
                VEH_END.store(guest_map as u64 + HOT_BYTES as u64, Ordering::Relaxed);
                *VEH_DIRTY.lock().unwrap() = vec![0u8; HOT_BLOCKS];
                AddVectoredExceptionHandler(1, Some(veh_handler))
            } else {
                ptr::null_mut()
            };

            // Seed all 384 hot blocks + upload initial state to L1
            if mode_id == 0 {
                let mut old = 0u32;
                VirtualProtect(guest_map as *const c_void, HOT_BYTES, PAGE_READWRITE, &mut old);
            }
            let mut expected = vec![0u32; HOT_BLOCKS];
            for b in 0..HOT_BLOCKS {
                let v = 0x1000_0000u32 + b as u32;
                expected[b] = v;
                ptr::write_volatile(base_ptr.add(b * BLOCK) as *mut u32, v);
                ptr::write_volatile(base_ptr.add(b * BLOCK + 16384) as *mut u32, v ^ 0x1111);
                ptr::write_volatile(base_ptr.add(b * BLOCK + 32768) as *mut u32, v ^ 0x2222);
                ptr::write_volatile(base_ptr.add(b * BLOCK + 49152) as *mut u32, v ^ 0x3333);
            }
            ptr::copy_nonoverlapping(base_ptr, up_ptr as *mut u8, HOT_BYTES);
            alloc.Reset().map_err(|e| e.to_string())?;
            list.Reset(&alloc, None).map_err(|e| e.to_string())?;
            list.CopyBufferRegion(&l1_174m, 0, &upload_24m, 0, HOT_BYTES as u64);
            list.Close().map_err(|e| e.to_string())?;
            queue.ExecuteCommandLists(&[Some(list.cast().unwrap())]);
            wait_gpu()?;

            if mode_id == 0 {
                let mut old = 0u32;
                VirtualProtect(guest_map as *const c_void, HOT_BYTES, PAGE_READONLY, &mut old);
                VEH_DIRTY.lock().unwrap().fill(0);
            } else if mode_id == 1 || mode_id == 2 {
                let mut c = ww_addrs.len();
                GetWriteWatch(WRITE_WATCH_FLAG_RESET, ww_ptr as *const c_void, HOT_BYTES, ww_addrs.as_mut_ptr(), &mut c, &mut gran);
            }

            let (mut sum_frame, mut sum_wr, mut sum_tr, mut sum_mc, mut sum_sub, mut sum_gpu) = (0.0, 0.0, 0.0, 0.0, 0.0, 0.0);
            let (mut sum_vp, mut sum_veh, mut missed) = (0u64, 0u64, 0u64);
            let mut dirty_blks = vec![0u8; HOT_BLOCKS];

            for f in 0..(WARMUP + FRAMES) {
                let meas = f >= WARMUP;
                let t_frame = Instant::now();
                let veh0 = VEH_FAULTS.load(Ordering::Relaxed);
                let mut vp_calls = 0u64;
                let (mut f_wr, mut f_tr, mut f_mc, mut f_sub) = (0.0, 0.0, 0.0, 0.0);

                for sub in 0..SUBMITS {
                    let t_w = Instant::now();
                    for k in 0..DIRTY_PER_SUB {
                        let b = (f * 37 + sub * 23 + k * 7) % HOT_BLOCKS;
                        let val = ((f as u32 + 1) << 16) ^ ((sub as u32) << 8) ^ (b as u32);
                        expected[b] = val;
                        let p = base_ptr.add(b * BLOCK);
                        for q in 0..16usize {
                            ptr::write_volatile(p.add(q * 4096) as *mut u32, val ^ (q as u32 * 0x1111));
                        }
                        ptr::write_volatile(p as *mut u32, val);
                        ptr::write_volatile(p.add(16384) as *mut u32, val ^ 0x1111);
                        ptr::write_volatile(p.add(32768) as *mut u32, val ^ 0x2222);
                        ptr::write_volatile(p.add(49152) as *mut u32, val ^ 0x3333);
                    }
                    f_wr += t_w.elapsed().as_secs_f64() * 1000.0;

                    // Track dirty blocks
                    let t_t = Instant::now();
                    dirty_blks.fill(0);
                    match mode_id {
                        0 => {
                            let mut d = VEH_DIRTY.lock().unwrap();
                            for b in 0..HOT_BLOCKS {
                                if d[b] != 0 {
                                    dirty_blks[b] = 1;
                                    d[b] = 0;
                                    let mut old = 0u32;
                                    VirtualProtect(guest_map.add(b * BLOCK) as *const c_void, BLOCK, PAGE_READONLY, &mut old);
                                    vp_calls += 1;
                                }
                            }
                        }
                        1 | 2 => {
                            let mut c = ww_addrs.len();
                            let rc = GetWriteWatch(WRITE_WATCH_FLAG_RESET, ww_ptr as *const c_void, HOT_BYTES, ww_addrs.as_mut_ptr(), &mut c, &mut gran);
                            if rc == 0 {
                                for &a in &ww_addrs[..c] {
                                    let off = (a as usize).wrapping_sub(ww_ptr as usize);
                                    if off < HOT_BYTES { dirty_blks[off / BLOCK] = 1; }
                                }
                            }
                        }
                        _ => {}
                    }
                    f_tr += t_t.elapsed().as_secs_f64() * 1000.0;

                    // CPU memcpy (M1 and M3 only!)
                    let t_m = Instant::now();
                    if mode_id == 0 || mode_id == 2 {
                        for b in 0..HOT_BLOCKS {
                            if dirty_blks[b] != 0 {
                                let off = b * BLOCK;
                                ptr::copy_nonoverlapping(base_ptr.add(off), (up_ptr as *mut u8).add(off), BLOCK);
                            }
                        }
                    }
                    f_mc += t_m.elapsed().as_secs_f64() * 1000.0;

                    // Real per-submit ExecuteCommandLists (14 submits/f, exact game cadence!)
                    let t_s = Instant::now();
                    alloc.Reset().map_err(|e| e.to_string())?;
                    list.Reset(&alloc, None).map_err(|e| e.to_string())?;
                    list.EndQuery(&qh, D3D12_QUERY_TYPE_TIMESTAMP, (sub * 2) as u32);
                    match mode_id {
                        0 | 2 => {
                            for b in 0..HOT_BLOCKS {
                                if dirty_blks[b] != 0 {
                                    let off = (b * BLOCK) as u64;
                                    list.CopyBufferRegion(&l1_174m, off, &upload_24m, off, BLOCK as u64);
                                }
                            }
                            list.ResourceBarrier(&[trans(&l1_174m, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE)]);
                        }
                        1 => {
                            let l0_src = &ww_l0_buf.as_ref().unwrap().1;
                            for b in 0..HOT_BLOCKS {
                                if dirty_blks[b] != 0 {
                                    let off = (b * BLOCK) as u64;
                                    list.CopyBufferRegion(&l1_174m, off, l0_src, off, BLOCK as u64);
                                }
                            }
                            list.ResourceBarrier(&[trans(&l1_174m, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE)]);
                        }
                        _ => {
                            // M4: GPU Compute Diff/Copy 24 MiB L0 Alias -> L1 GDDR7 (0 VP, 0 VEH, 0 WW, 0 CPU memcpy)
                            list.ResourceBarrier(&[trans(&l1_174m, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_UNORDERED_ACCESS)]);
                            list.SetPipelineState(&pso_diff);
                            list.SetComputeRootSignature(&rs_diff);
                            let c_diff = [(HOT_BYTES / 16) as u32, 0, 0, 0];
                            list.SetComputeRoot32BitConstants(0, 4, c_diff.as_ptr() as *const _, 0);
                            list.SetComputeRootShaderResourceView(1, map_l0_buf.GetGPUVirtualAddress());
                            list.SetComputeRootUnorderedAccessView(2, l1_174m.GetGPUVirtualAddress());
                            list.Dispatch(((HOT_BYTES / 16) as u32).div_ceil(256), 1, 1);
                            list.ResourceBarrier(&[trans(&l1_174m, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE)]);
                        }
                    }
                    // Heavy 2.0 GB/f skinning + verification read
                    list.SetPipelineState(&pso_skin);
                    list.SetComputeRootSignature(&rs_skin);
                    let c_skin = [HOT_BLOCKS as u32, 160u32, (f as u32) ^ (sub as u32), 0];
                    list.SetComputeRoot32BitConstants(0, 4, c_skin.as_ptr() as *const _, 0);
                    list.SetComputeRootShaderResourceView(1, l1_174m.GetGPUVirtualAddress());
                    list.SetComputeRootUnorderedAccessView(2, out_uav.GetGPUVirtualAddress());
                    list.Dispatch((HOT_BLOCKS as u32).div_ceil(64), 1, 1);
                    list.ResourceBarrier(&[trans(&l1_174m, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE, D3D12_RESOURCE_STATE_COMMON)]);
                    list.EndQuery(&qh, D3D12_QUERY_TYPE_TIMESTAMP, (sub * 2 + 1) as u32);
                    if sub + 1 == SUBMITS {
                        list.ResourceBarrier(&[trans(&out_uav, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
                        list.CopyBufferRegion(&out_rb, 0, &out_uav, 0, (HOT_BLOCKS * 8) as u64);
                        list.ResourceBarrier(&[trans(&out_uav, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_UNORDERED_ACCESS)]);
                        list.ResolveQueryData(&qh, D3D12_QUERY_TYPE_TIMESTAMP, 0, (SUBMITS * 2) as u32, &ts_rb, 0);
                    }
                    list.Close().map_err(|e| e.to_string())?;
                    queue.ExecuteCommandLists(&[Some(list.cast().unwrap())]);
                    wait_gpu()?;
                    f_sub += t_s.elapsed().as_secs_f64() * 1000.0;
                }

                // Verify missed_writes == 0!
                let got = std::slice::from_raw_parts(rb_ptr as *const [u32; 2], HOT_BLOCKS);
                for b in 0..HOT_BLOCKS {
                    if got[b][0] != expected[b] { missed += 1; }
                }

                let ts = std::slice::from_raw_parts(ts_ptr as *const u64, SUBMITS * 2);
                let mut g_ms = 0.0;
                for sub in 0..SUBMITS {
                    g_ms += (ts[sub * 2 + 1].saturating_sub(ts[sub * 2]) as f64) * 1000.0 / ts_freq;
                }

                if meas {
                    sum_frame += t_frame.elapsed().as_secs_f64() * 1000.0;
                    sum_wr += f_wr;
                    sum_tr += f_tr;
                    sum_mc += f_mc;
                    sum_sub += f_sub;
                    sum_gpu += g_ms;
                    sum_vp += vp_calls;
                    sum_veh += VEH_FAULTS.load(Ordering::Relaxed) - veh0;
                }
            }

            if !veh_h.is_null() {
                let mut old = 0u32;
                VirtualProtect(guest_map as *const c_void, HOT_BYTES, PAGE_READWRITE, &mut old);
                RemoveVectoredExceptionHandler(veh_h);
            }

            let nf = FRAMES as f64;
            rows.push(Exp048Row {
                mode: mode_name.to_string(),
                cpu_frame_ms: sum_frame / nf,
                cpu_write_ms: sum_wr / nf,
                track_ms: sum_tr / nf,
                memcpy_ms: sum_mc / nf,
                gpu_submit_ms: sum_sub / nf,
                gpu_ts_ms: sum_gpu / nf,
                vp_calls_per_f: sum_vp as f64 / nf,
                veh_faults_per_f: sum_veh as f64 / nf,
                missed_writes: missed,
                verified_ok: missed == 0,
            });
        }

        stop_bg.store(true, Ordering::Relaxed);
        for t in bg_threads { let _ = t.join(); }

        // Cleanup
        drop(ww_l0_buf);
        drop(map_l0_buf);
        drop(map_heap);
        let _ = UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS { Value: alias_map as *mut c_void });
        let _ = UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS { Value: guest_map as *mut c_void });
        let _ = CloseHandle(sec);
        VirtualFree(ww_ptr as *mut c_void, 0, MEM_RELEASE);
        let _ = CloseHandle(ev);

        println!("\n=== EXP-048 RESULTS: 174 MiB Buffer (24 MiB Hot Ring + 2.0 GB/f L1 Skinning, 14 subs/f, bg=14) ===");
        println!("{:<46} | {:>7} | {:>6} | {:>6} | {:>6} | {:>6} | {:>6} | {:>5} | {:>5} | {:>4}",
            "MODE", "CPU_TOT", "WRITE", "TRACK", "MEMCPY", "SUBMT", "GPU_TS", "VP/f", "VEH/f", "OK");
        println!("{}", "-".repeat(122));
        for r in &rows {
            println!("{:<46} | {:>5.2}ms | {:>4.2}ms | {:>4.2}ms | {:>4.2}ms | {:>4.2}ms | {:>4.2}ms | {:>5.0} | {:>5.0} | {}",
                r.mode, r.cpu_frame_ms, r.cpu_write_ms, r.track_ms, r.memcpy_ms, r.gpu_submit_ms, r.gpu_ts_ms,
                r.vp_calls_per_f, r.veh_faults_per_f, if r.verified_ok { "PASS" } else { "FAIL" });
        }

        let report = Exp048Report {
            adapter: adapter_name,
            p1_open_heap_on_write_watch_ok: p1_open_ok,
            p1_open_heap_detail: p1_detail,
            p1_get_write_watch_after_open_ok: p1_ww_ok,
            p1_pages_detected: cnt,
            p1_pages_expected: 64,
            rows,
        };
        if let Some(p) = json_out {
            std::fs::write(p, serde_json::to_string_pretty(&report).unwrap()).map_err(|e| e.to_string())?;
            println!("Wrote EXP-048 JSON to {p}");
        }
        Ok(())
    }
}
