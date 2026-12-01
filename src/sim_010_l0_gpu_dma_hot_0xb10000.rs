//! SIM-010: `0xb10000+0xae00000` (174 MiB `MEM_MAPPED`) Hot Cluster — `OpenExistingHeapFromAddress1`
//! L0 -> L1 GPU DMA & GPU-Side `CS_PREV_DIFF` vs `VirtualProtect + VEH + copy_mapped` on RTX 5080.
//!
//! Models the exact remaining #1 CPU bottleneck measured in `v3003_shard1_diag_clean.log`:
//!   - 174 MiB (`0xae00000`) `SEC_RESERVE MEM_MAPPED` title memory region (cannot use `MEM_WRITE_WATCH`).
//!   - 550 hot 64 KiB blocks (`34.375 MiB`) touched across 10 submits/frame (`55` dirty blocks/submit,
//!     sparse 4 KiB mutations + concurrent GPU UAV writes into non-CPU-dirty offsets of the SAME hot region).
//!   - Concurrent `GetWriteWatch` on a separate 128 MiB `MEM_WRITE_WATCH` buffer every submit to measure
//!     real Windows VAD-lock interference from `VirtualProtect` (`M0`) vs zero-VP GPU DMA (`M1`/`M2`/`M3`).
//!   - Background CPU load (`bg=8` threads) matching 8C/16T Ryzen 7 5700X title workers.
//!
//! Modes:
//!   - `M0_BASELINE_VP_VEH_COPY`:   64-stripe `VirtualProtect(RO)` + VEH + `memcpy` -> `UPLOAD` -> `CopyBufferRegion`
//!   - `M1_L0_BLIND_DMA_DIRECT`:    `OpenExistingHeapFromAddress1` -> blind `CopyBufferRegion` 34.4 MiB (control: proves GPU UAV clobber!)
//!   - `M2_L0_GPU_PREV_DIFF_DIRECT`:`OpenExistingHeapFromAddress1` -> `CS_PREV_DIFF` (`gL0` vs `gPrevL1` -> update `gL1`+`gPrevL1` only where CPU changed; 0 VP, 0 VEH, 0 CPU copy, 0 UAV clobbers!)
//!   - `M3_L0_COPY_QUEUE_STAGE_DIFF`: Dedicated D3D12 `COPY` queue DMA (`gL0 -> gStageL1`) + GDDR7-only `CS_PREV_DIFF` (`gStageL1` vs `gPrevL1` -> `gL1`).

#[cfg(windows)]
pub mod run_sim {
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
    const TOTAL_BYTES: usize = 174 * 1024 * 1024; // 0xae00000
    const HOT_BLOCKS: usize = 550; // 34.375 MiB hot cluster inside 174 MiB
    const HOT_BYTES: usize = HOT_BLOCKS * BLOCK;
    const SUBMITS: usize = 10;
    const DIRTY_PER_SUB: usize = 55; // 55 * 64 KiB = 3.44 MiB dirty/submit -> 34.4 MiB/f
    const WW_BYTES: usize = 128 * 1024 * 1024;
    const FRAMES: usize = 24;
    const WARMUP: usize = 4;

    // Offset inside each 64 KiB block reserved for GPU UAV writes (never written by CPU after init).
    // Byte offset 8192 = dword 2048.
    const UAV_SLOT_OFF: u32 = 8192;

    // CS_PREV_DIFF: compares CPU RAM (gSrc: either L0 alias or GDDR7 stage) against previous CPU snapshot (gPrev).
    // Writes to BOTH gL1 and gPrev ONLY when CPU actually changed a 16-byte word -> preserves GPU UAV writes in gL1!
    const CS_PREV_DIFF_SRC: &str = r#"
cbuffer P : register(b0) { uint nVec4s; uint p1; uint p2; uint p3; };
ByteAddressBuffer   gSrc  : register(t0);
RWByteAddressBuffer gPrev : register(u0);
RWByteAddressBuffer gL1   : register(u1);
[numthreads(256, 1, 1)]
void main(uint3 tid : SV_DispatchThreadID) {
    uint idx = tid.x;
    if (idx >= nVec4s) return;
    uint off = idx * 16u;
    uint4 a = gSrc.Load4(off);
    uint4 p = gPrev.Load4(off);
    if (any(a != p)) {
        gL1.Store4(off, a);
        gPrev.Store4(off, a);
    }
}
"#;

    // CS_UAV_WRITE: simulates GPU shader writing to UAV_SLOT_OFF inside clean hot blocks in gL1.
    const CS_UAV_WRITE_SRC: &str = r#"
cbuffer P : register(b0) { uint nHotBlocks; uint frameTag; uint subTag; uint uavOff; };
RWByteAddressBuffer gL1 : register(u0);
[numthreads(64, 1, 1)]
void main(uint3 tid : SV_DispatchThreadID) {
    uint b = tid.x;
    if (b >= nHotBlocks) return;
    // Write a deterministic GPU UAV sentinel on submit 0 of each frame (kept across submits 1..9!)
    if (subTag == 0u) {
        uint val = 0x5A000000u ^ (frameTag << 12u) ^ b;
        gL1.Store(b * 65536u + uavOff, val);
    }
}
"#;

    // CS_VERIFY_SKIN: reads CPU sentinels + GPU UAV sentinel from gL1, plus realistic 1.5 GB/f skinning load in [34.4..174 MiB).
    const CS_VERIFY_SRC: &str = r#"
cbuffer P : register(b0) { uint nHotBlocks; uint skinReads; uint uavOff; uint hotBytes; };
ByteAddressBuffer   gL1  : register(t0);
RWByteAddressBuffer gOut : register(u0);
[numthreads(64, 1, 1)]
void main(uint3 tid : SV_DispatchThreadID) {
    uint b = tid.x;
    if (b >= nHotBlocks) return;
    uint base = b * 65536u;
    uint cpu0 = gL1.Load(base);
    uint cpu1 = gL1.Load(base + 16384u);
    uint cpu2 = gL1.Load(base + 32768u);
    uint cpu3 = gL1.Load(base + 49152u);
    uint uav  = gL1.Load(base + uavOff);
    uint acc = cpu0 ^ cpu1 ^ cpu2 ^ cpu3 ^ uav;
    uint skinBase = hotBytes + (b * 262144u);
    for (uint i = 0u; i < skinReads; ++i) {
        uint off = skinBase + ((i * 256u) & 262143u);
        uint4 d = gL1.Load4(off);
        acc ^= d.x ^ d.y ^ d.z ^ d.w;
    }
    gOut.Store4(b * 16u, uint4(cpu0, cpu3, uav, acc));
}
"#;

    static VEH_BASE: AtomicU64 = AtomicU64::new(0);
    static VEH_END: AtomicU64 = AtomicU64::new(0);
    static VEH_FAULTS: AtomicU64 = AtomicU64::new(0);
    static VEH_DIRTY: Mutex<Vec<u8>> = Mutex::new(Vec::new());

    unsafe extern "system" fn veh_handler(info: *mut EXCEPTION_POINTERS) -> i32 {
        let rec = &*(*info).ExceptionRecord;
        if rec.ExceptionCode == 0xC000_0005u32 as i32
            && rec.NumberParameters >= 2
            && rec.ExceptionInformation[0] == 1
        {
            let addr = rec.ExceptionInformation[1] as u64;
            let base = VEH_BASE.load(Ordering::Relaxed);
            let end = VEH_END.load(Ordering::Relaxed);
            if addr >= base && addr < end {
                let blk = ((addr - base) as usize) / BLOCK;
                let mut old = 0u32;
                VirtualProtect(
                    (base as usize + blk * BLOCK) as *const c_void,
                    BLOCK,
                    PAGE_READWRITE,
                    &mut old,
                );
                if let Ok(mut d) = VEH_DIRTY.lock() {
                    if blk < d.len() {
                        d[blk] = 1;
                    }
                }
                VEH_FAULTS.fetch_add(1, Ordering::Relaxed);
                return -1;
            }
        }
        0
    }

    #[derive(Serialize, Debug)]
    pub struct Sim010Row {
        pub mode: String,
        pub cpu_frame_ms: f64,
        pub cpu_write_ms: f64,
        pub track_vp_ms: f64,
        pub memcpy_ms: f64,
        pub ww_probe_ms: f64,
        pub gpu_submit_wait_ms: f64,
        pub gpu_dma_diff_ts_ms: f64,
        pub gpu_total_ts_ms: f64,
        pub vp_calls_per_f: f64,
        pub veh_faults_per_f: f64,
        pub missed_writes: u64,
        pub uav_clobbers: u64,
        pub verified_ok: bool,
    }

    #[derive(Serialize, Debug)]
    pub struct Sim010Report {
        pub sim: String,
        pub adapter: String,
        pub total_mb: usize,
        pub hot_blocks: usize,
        pub hot_mb: f64,
        pub submits_per_frame: usize,
        pub dirty_blocks_per_submit: usize,
        pub frames: usize,
        pub alias_open_heap_ok: bool,
        pub rows: Vec<Sim010Row>,
    }

    pub fn run(_broken: bool, _fixed: bool, json_out: Option<&str>) -> Result<(), String> {
        unsafe { run_inner(json_out) }
    }

    unsafe fn compile_cs(
        dev: &ID3D12Device,
        src: &str,
        num_srvs: u32,
        num_uavs: u32,
    ) -> Result<(ID3D12RootSignature, ID3D12PipelineState), String> {
        let mut blob: Option<ID3DBlob> = None;
        let mut err: Option<ID3DBlob> = None;
        let hr = D3DCompile(
            src.as_ptr() as *const _,
            src.len(),
            PCSTR::null(),
            None,
            None,
            PCSTR(b"main\0".as_ptr()),
            PCSTR(b"cs_5_1\0".as_ptr()),
            0,
            0,
            &mut blob,
            Some(&mut err),
        );
        if let Err(e) = hr {
            let msg = err
                .map(|b| {
                    String::from_utf8_lossy(std::slice::from_raw_parts(
                        b.GetBufferPointer() as *const u8,
                        b.GetBufferSize(),
                    ))
                    .to_string()
                })
                .unwrap_or_default();
            return Err(format!("D3DCompile: {e} {msg}"));
        }
        let cs = blob.unwrap();
        let mut params = Vec::new();
        params.push(D3D12_ROOT_PARAMETER {
            ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
            Anonymous: D3D12_ROOT_PARAMETER_0 {
                Constants: D3D12_ROOT_CONSTANTS {
                    ShaderRegister: 0,
                    RegisterSpace: 0,
                    Num32BitValues: 4,
                },
            },
            ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
        });
        for s in 0..num_srvs {
            params.push(D3D12_ROOT_PARAMETER {
                ParameterType: D3D12_ROOT_PARAMETER_TYPE_SRV,
                Anonymous: D3D12_ROOT_PARAMETER_0 {
                    Descriptor: D3D12_ROOT_DESCRIPTOR {
                        ShaderRegister: s,
                        RegisterSpace: 0,
                    },
                },
                ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
            });
        }
        for u in 0..num_uavs {
            params.push(D3D12_ROOT_PARAMETER {
                ParameterType: D3D12_ROOT_PARAMETER_TYPE_UAV,
                Anonymous: D3D12_ROOT_PARAMETER_0 {
                    Descriptor: D3D12_ROOT_DESCRIPTOR {
                        ShaderRegister: u,
                        RegisterSpace: 0,
                    },
                },
                ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
            });
        }
        let mut rs_blob: Option<ID3DBlob> = None;
        D3D12SerializeRootSignature(
            &D3D12_ROOT_SIGNATURE_DESC {
                NumParameters: params.len() as u32,
                pParameters: params.as_ptr(),
                ..Default::default()
            },
            D3D_ROOT_SIGNATURE_VERSION_1,
            &mut rs_blob,
            None,
        )
        .map_err(|e| e.to_string())?;
        let rs_b = rs_blob.unwrap();
        let rs: ID3D12RootSignature = dev
            .CreateRootSignature(
                0,
                std::slice::from_raw_parts(rs_b.GetBufferPointer() as *const u8, rs_b.GetBufferSize()),
            )
            .map_err(|e| e.to_string())?;
        let pso: ID3D12PipelineState = dev
            .CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(&rs),
                CS: D3D12_SHADER_BYTECODE {
                    pShaderBytecode: cs.GetBufferPointer(),
                    BytecodeLength: cs.GetBufferSize(),
                },
                ..Default::default()
            })
            .map_err(|e| e.to_string())?;
        Ok((rs, pso))
    }

    unsafe fn run_inner(json_out: Option<&str>) -> Result<(), String> {
        let factory: IDXGIFactory4 = CreateDXGIFactory1().map_err(|e| e.to_string())?;
        let mut adapter_name = String::new();
        let mut dev_opt: Option<ID3D12Device> = None;
        for i in 0..8u32 {
            let Ok(ad) = factory.EnumAdapters1(i) else { break };
            let desc = ad.GetDesc1().map_err(|e| e.to_string())?;
            if (desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) != 0 {
                continue;
            }
            let mut d: Option<ID3D12Device> = None;
            if D3D12CreateDevice(&ad, D3D_FEATURE_LEVEL_12_0, &mut d).is_ok() {
                adapter_name = String::from_utf16_lossy(&desc.Description)
                    .trim_end_matches('\0')
                    .to_string();
                dev_opt = d;
                break;
            }
        }
        let dev = dev_opt.ok_or("No hardware D3D12 GPU")?;
        let dev13: ID3D12Device13 = dev.cast().map_err(|e| format!("ID3D12Device13: {e}"))?;

        let direct_q: ID3D12CommandQueue = dev
            .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
                ..Default::default()
            })
            .map_err(|e| e.to_string())?;
        let copy_q: ID3D12CommandQueue = dev
            .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                Type: D3D12_COMMAND_LIST_TYPE_COPY,
                ..Default::default()
            })
            .map_err(|e| e.to_string())?;
        let direct_freq = direct_q.GetTimestampFrequency().map_err(|e| e.to_string())? as f64;
        let copy_freq = copy_q.GetTimestampFrequency().map_err(|e| e.to_string())? as f64;

        let d_alloc: ID3D12CommandAllocator = dev
            .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)
            .map_err(|e| e.to_string())?;
        let d_list: ID3D12GraphicsCommandList = dev
            .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &d_alloc, None)
            .map_err(|e| e.to_string())?;
        d_list.Close().map_err(|e| e.to_string())?;

        let c_alloc: ID3D12CommandAllocator = dev
            .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_COPY)
            .map_err(|e| e.to_string())?;
        let c_list: ID3D12GraphicsCommandList = dev
            .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_COPY, &c_alloc, None)
            .map_err(|e| e.to_string())?;
        c_list.Close().map_err(|e| e.to_string())?;

        let d_fence: ID3D12Fence = dev.CreateFence(0, D3D12_FENCE_FLAG_NONE).map_err(|e| e.to_string())?;
        let c_fence: ID3D12Fence = dev.CreateFence(0, D3D12_FENCE_FLAG_NONE).map_err(|e| e.to_string())?;
        let ev = CreateEventW(None, false, false, None).map_err(|e| e.to_string())?;
        let mut d_fval = 0u64;
        let mut c_fval = 0u64;

        let (rs_diff, pso_diff) = compile_cs(&dev, CS_PREV_DIFF_SRC, 1, 2)?;
        let (rs_uav, pso_uav) = compile_cs(&dev, CS_UAV_WRITE_SRC, 0, 1)?;
        let (rs_ver, pso_ver) = compile_cs(&dev, CS_VERIFY_SRC, 1, 1)?;

        let mk_buf = |ht: D3D12_HEAP_TYPE, sz: usize, flags: D3D12_RESOURCE_FLAGS, st: D3D12_RESOURCE_STATES| -> Result<ID3D12Resource, String> {
            let mut r: Option<ID3D12Resource> = None;
            dev.CreateCommittedResource(
                &D3D12_HEAP_PROPERTIES { Type: ht, ..Default::default() },
                D3D12_HEAP_FLAG_NONE,
                &D3D12_RESOURCE_DESC {
                    Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                    Width: sz as u64,
                    Height: 1,
                    DepthOrArraySize: 1,
                    MipLevels: 1,
                    Format: DXGI_FORMAT_UNKNOWN,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                    Flags: flags,
                    ..Default::default()
                },
                st,
                None,
                &mut r,
            )
            .map_err(|e| format!("CreateCommitted({ht:?}): {e}"))?;
            Ok(r.unwrap())
        };

        let l1_174m = mk_buf(
            D3D12_HEAP_TYPE_DEFAULT,
            TOTAL_BYTES,
            D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            D3D12_RESOURCE_STATE_COMMON,
        )?;
        let l1_prev = mk_buf(
            D3D12_HEAP_TYPE_DEFAULT,
            HOT_BYTES,
            D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            D3D12_RESOURCE_STATE_COMMON,
        )?;
        let l1_stage = mk_buf(
            D3D12_HEAP_TYPE_DEFAULT,
            HOT_BYTES,
            D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            D3D12_RESOURCE_STATE_COMMON,
        )?;
        let upload_hot = mk_buf(
            D3D12_HEAP_TYPE_UPLOAD,
            HOT_BYTES,
            D3D12_RESOURCE_FLAG_NONE,
            D3D12_RESOURCE_STATE_GENERIC_READ,
        )?;
        let mut up_ptr: *mut c_void = ptr::null_mut();
        upload_hot.Map(0, None, Some(&mut up_ptr)).map_err(|e| e.to_string())?;

        let out_uav = mk_buf(
            D3D12_HEAP_TYPE_DEFAULT,
            HOT_BLOCKS * 16,
            D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
        )?;
        let out_rb = mk_buf(
            D3D12_HEAP_TYPE_READBACK,
            HOT_BLOCKS * 16,
            D3D12_RESOURCE_FLAG_NONE,
            D3D12_RESOURCE_STATE_COPY_DEST,
        )?;
        let mut rb_ptr: *mut c_void = ptr::null_mut();
        out_rb.Map(0, None, Some(&mut rb_ptr)).map_err(|e| e.to_string())?;

        // Direct queue timestamps: 3 per submit (0=start, 1=after DMA/diff, 2=end of submit)
        let mut qh_opt: Option<ID3D12QueryHeap> = None;
        dev.CreateQueryHeap(
            &D3D12_QUERY_HEAP_DESC {
                Type: D3D12_QUERY_HEAP_TYPE_TIMESTAMP,
                Count: (SUBMITS * 3) as u32,
                NodeMask: 0,
            },
            &mut qh_opt,
        )
        .map_err(|e| e.to_string())?;
        let qh = qh_opt.unwrap();
        let ts_rb = mk_buf(
            D3D12_HEAP_TYPE_READBACK,
            SUBMITS * 3 * 8,
            D3D12_RESOURCE_FLAG_NONE,
            D3D12_RESOURCE_STATE_COPY_DEST,
        )?;
        let mut ts_ptr: *mut c_void = ptr::null_mut();
        ts_rb.Map(0, None, Some(&mut ts_ptr)).map_err(|e| e.to_string())?;

        // Copy queue timestamps (2 per submit)
        let mut cqh_opt: Option<ID3D12QueryHeap> = None;
        dev.CreateQueryHeap(
            &D3D12_QUERY_HEAP_DESC {
                Type: D3D12_QUERY_HEAP_TYPE_COPY_QUEUE_TIMESTAMP,
                Count: (SUBMITS * 2) as u32,
                NodeMask: 0,
            },
            &mut cqh_opt,
        )
        .map_err(|e| e.to_string())?;
        let cqh = cqh_opt.unwrap();
        let cts_rb = mk_buf(
            D3D12_HEAP_TYPE_READBACK,
            SUBMITS * 2 * 8,
            D3D12_RESOURCE_FLAG_NONE,
            D3D12_RESOURCE_STATE_COPY_DEST,
        )?;
        let mut cts_ptr: *mut c_void = ptr::null_mut();
        cts_rb.Map(0, None, Some(&mut cts_ptr)).map_err(|e| e.to_string())?;

        // Exact 174 MiB SEC_RESERVE MEM_MAPPED section + 2nd alias view on 34.4 MiB hot cluster
        let sec = CreateFileMappingW(
            HANDLE(-1isize as *mut c_void),
            None,
            WIN_RW | SEC_RESERVE,
            0,
            TOTAL_BYTES as u32,
            PCWSTR::null(),
        )
        .map_err(|e| e.to_string())?;
        let guest_map = MapViewOfFile(sec, FILE_MAP_ALL_ACCESS, 0, 0, TOTAL_BYTES).Value as *mut u8;
        if guest_map.is_null() {
            return Err("MapViewOfFile(guest_map) failed".into());
        }
        if VirtualAlloc(guest_map as *const c_void, HOT_BYTES, MEM_COMMIT, PAGE_READWRITE).is_null() {
            return Err("VirtualAlloc(MEM_COMMIT) on guest_map failed".into());
        }
        let alias_map = MapViewOfFile(sec, FILE_MAP_ALL_ACCESS, 0, 0, HOT_BYTES).Value as *mut u8;
        if alias_map.is_null() {
            return Err("MapViewOfFile(alias_map) failed".into());
        }
        let map_heap: ID3D12Heap = dev13
            .OpenExistingHeapFromAddress1(alias_map as *const c_void, HOT_BYTES)
            .map_err(|e| format!("OpenExistingHeapFromAddress1(alias_map 34.4MiB): {e}"))?;
        let mut map_l0_opt: Option<ID3D12Resource> = None;
        dev.CreatePlacedResource(
            &map_heap,
            0,
            &D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                Width: HOT_BYTES as u64,
                Height: 1,
                DepthOrArraySize: 1,
                MipLevels: 1,
                Format: DXGI_FORMAT_UNKNOWN,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                Flags: D3D12_RESOURCE_FLAG_ALLOW_CROSS_ADAPTER
                    | D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
                ..Default::default()
            },
            D3D12_RESOURCE_STATE_COMMON,
            None,
            &mut map_l0_opt,
        )
        .map_err(|e| format!("CreatePlacedResource(alias_map): {e}"))?;
        let map_l0_buf = map_l0_opt.unwrap();

        // MEM_PRIVATE | MEM_WRITE_WATCH 34.4 MiB backing + L0 heap (for M4 & M5: proves what happens if xmem backs 0xb10000 with MEM_WRITE_WATCH!)
        let hot_ww_ptr = VirtualAlloc(
            ptr::null(),
            HOT_BYTES,
            MEM_RESERVE | MEM_COMMIT | MEM_WRITE_WATCH,
            PAGE_READWRITE,
        ) as *mut u8;
        if hot_ww_ptr.is_null() {
            return Err("VirtualAlloc(hot_ww_ptr 34.4 MiB) failed".into());
        }
        let hot_ww_heap: ID3D12Heap = dev13
            .OpenExistingHeapFromAddress1(hot_ww_ptr as *const c_void, HOT_BYTES)
            .map_err(|e| format!("OpenExistingHeapFromAddress1(hot_ww_ptr): {e}"))?;
        let mut hot_ww_l0_opt: Option<ID3D12Resource> = None;
        dev.CreatePlacedResource(
            &hot_ww_heap,
            0,
            &D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                Width: HOT_BYTES as u64,
                Height: 1,
                DepthOrArraySize: 1,
                MipLevels: 1,
                Format: DXGI_FORMAT_UNKNOWN,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                Flags: D3D12_RESOURCE_FLAG_ALLOW_CROSS_ADAPTER
                    | D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
                ..Default::default()
            },
            D3D12_RESOURCE_STATE_COMMON,
            None,
            &mut hot_ww_l0_opt,
        )
        .map_err(|e| format!("CreatePlacedResource(hot_ww_ptr): {e}"))?;
        let hot_ww_l0_buf = hot_ww_l0_opt.unwrap();
        let mut hot_ww_addrs: Vec<*mut c_void> = vec![ptr::null_mut(); HOT_BYTES / 4096 + 16];

        // Separate 128 MiB MEM_WRITE_WATCH buffer for concurrent VAD-lock / WW interference measurement
        let ww_ptr = VirtualAlloc(
            ptr::null(),
            WW_BYTES,
            MEM_RESERVE | MEM_COMMIT | MEM_WRITE_WATCH,
            PAGE_READWRITE,
        ) as *mut u8;
        if ww_ptr.is_null() {
            return Err("VirtualAlloc(WW 128 MiB) failed".into());
        }
        let mut ww_addrs: Vec<*mut c_void> = vec![ptr::null_mut(); WW_BYTES / 4096 + 16];
        let mut gran = 0u32;

        let trans = |res: &ID3D12Resource,
                     before: D3D12_RESOURCE_STATES,
                     after: D3D12_RESOURCE_STATES|
         -> D3D12_RESOURCE_BARRIER {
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

        let mut wait_direct = || -> Result<(), String> {
            d_fval += 1;
            direct_q.Signal(&d_fence, d_fval).map_err(|e| e.to_string())?;
            if d_fence.GetCompletedValue() < d_fval {
                d_fence.SetEventOnCompletion(d_fval, ev).map_err(|e| e.to_string())?;
                WaitForSingleObject(ev, INFINITE);
            }
            Ok(())
        };

        // 8 background CPU worker threads simulating 8C/16T game load
        let stop_bg = Arc::new(AtomicBool::new(false));
        let mut bg_threads = Vec::new();
        for tid in 0..8usize {
            let s = stop_bg.clone();
            bg_threads.push(std::thread::spawn(move || {
                let mut x = (tid as u64 + 1).wrapping_mul(0x9e3779b97f4a7c15);
                while !s.load(Ordering::Relaxed) {
                    for _ in 0..1024 {
                        x = x.wrapping_mul(6364136223846793005).wrapping_add(1);
                    }
                    std::hint::black_box(x);
                }
            }));
        }

        let modes = [
            (0usize, "M0_BASELINE_VP_VEH_COPY (64-stripe VP+VEH+memcpy->L1)"),
            (1usize, "M1_L0_BLIND_DMA_DIRECT (L0->L1 CopyBuf, UAV clobber ctrl)"),
            (2usize, "M2_L0_GPU_PREV_DIFF_DIRECT (L0 vs PrevL1 CS -> L1, 0 VP)"),
            (3usize, "M3_L0_COPY_Q_STAGE_DIFF (COPY Q L0->Stage + GDDR7 CS)"),
            (4usize, "M4_WW_4K_L0_DMA (MEM_WRITE_WATCH 4K + L0 DMA->L1, 0 VP)"),
            (5usize, "M5_WW_4K_CPU_MEMCPY (MEM_WRITE_WATCH 4K + memcpy->L1)"),
        ];

        let mut rows = Vec::new();

        for (mode_id, mode_name) in modes {
            let base_ptr = if mode_id == 4 || mode_id == 5 { hot_ww_ptr } else { guest_map };
            let veh_h = if mode_id == 0 {
                VEH_BASE.store(guest_map as u64, Ordering::Relaxed);
                VEH_END.store(guest_map as u64 + HOT_BYTES as u64, Ordering::Relaxed);
                *VEH_DIRTY.lock().unwrap() = vec![0u8; HOT_BLOCKS];
                AddVectoredExceptionHandler(1, Some(veh_handler))
            } else {
                ptr::null_mut()
            };

            if mode_id == 0 {
                let mut old = 0u32;
                VirtualProtect(guest_map as *const c_void, HOT_BYTES, PAGE_READWRITE, &mut old);
            }

            // Initialize all 550 hot blocks in base_ptr and sync initial snapshot to L1 & l1_prev
            let mut expected_cpu = vec![0u32; HOT_BLOCKS];
            for b in 0..HOT_BLOCKS {
                let v = 0x1000_0000u32 + b as u32;
                expected_cpu[b] = v;
                let p = base_ptr.add(b * BLOCK);
                ptr::write_volatile(p as *mut u32, v);
                ptr::write_volatile(p.add(16384) as *mut u32, v ^ 0x1111);
                ptr::write_volatile(p.add(32768) as *mut u32, v ^ 0x2222);
                ptr::write_volatile(p.add(49152) as *mut u32, v ^ 0x3333);
                ptr::write_volatile(p.add(UAV_SLOT_OFF as usize) as *mut u32, 0xDEAD_0000);
            }
            ptr::copy_nonoverlapping(base_ptr, up_ptr as *mut u8, HOT_BYTES);
            d_alloc.Reset().map_err(|e| e.to_string())?;
            d_list.Reset(&d_alloc, None).map_err(|e| e.to_string())?;
            d_list.CopyBufferRegion(&l1_174m, 0, &upload_hot, 0, HOT_BYTES as u64);
            d_list.CopyBufferRegion(&l1_prev, 0, &upload_hot, 0, HOT_BYTES as u64);
            d_list.Close().map_err(|e| e.to_string())?;
            direct_q.ExecuteCommandLists(&[Some(d_list.cast().unwrap())]);
            wait_direct()?;

            if mode_id == 0 {
                let mut old = 0u32;
                VirtualProtect(guest_map as *const c_void, HOT_BYTES, PAGE_READONLY, &mut old);
                VEH_DIRTY.lock().unwrap().fill(0);
            } else if mode_id == 4 || mode_id == 5 {
                let mut c0 = hot_ww_addrs.len();
                GetWriteWatch(
                    WRITE_WATCH_FLAG_RESET,
                    hot_ww_ptr as *const c_void,
                    HOT_BYTES,
                    hot_ww_addrs.as_mut_ptr(),
                    &mut c0,
                    &mut gran,
                );
            }
            let mut c_init = ww_addrs.len();
            GetWriteWatch(
                WRITE_WATCH_FLAG_RESET,
                ww_ptr as *const c_void,
                WW_BYTES,
                ww_addrs.as_mut_ptr(),
                &mut c_init,
                &mut gran,
            );

            let (mut s_frame, mut s_wr, mut s_tr, mut s_mc, mut s_ww, mut s_sub) = (0.0, 0.0, 0.0, 0.0, 0.0, 0.0);
            let (mut s_gpu_dma, mut s_gpu_tot) = (0.0, 0.0);
            let (mut s_vp, mut s_veh, mut missed_writes, mut uav_clobbers) = (0u64, 0u64, 0u64, 0u64);
            let mut dirty_blks = vec![0u8; HOT_BLOCKS];
            let mut dirty_pages: Vec<usize> = Vec::with_capacity(4096);

            for f in 0..(WARMUP + FRAMES) {
                let meas = f >= WARMUP;
                let t_frame = Instant::now();
                let veh0 = VEH_FAULTS.load(Ordering::Relaxed);
                let mut vp_calls = 0u64;
                let (mut f_wr, mut f_tr, mut f_mc, mut f_ww, mut f_sub) = (0.0, 0.0, 0.0, 0.0, 0.0);

                for sub in 0..SUBMITS {
                    // 1) CPU mutates 55 hot blocks (sparse 4 KiB pages, NEVER touches UAV_SLOT_OFF!)
                    let t_w = Instant::now();
                    for k in 0..DIRTY_PER_SUB {
                        let b = (sub * DIRTY_PER_SUB + k) % HOT_BLOCKS;
                        let val = ((f as u32 + 1) << 16) ^ ((sub as u32) << 8) ^ (b as u32);
                        expected_cpu[b] = val;
                        let p = base_ptr.add(b * BLOCK);
                        ptr::write_volatile(p as *mut u32, val);
                        ptr::write_volatile(p.add(16384) as *mut u32, val ^ 0x1111);
                        ptr::write_volatile(p.add(32768) as *mut u32, val ^ 0x2222);
                        ptr::write_volatile(p.add(49152) as *mut u32, val ^ 0x3333);
                    }
                    // Also dirty 64 pages in the separate 128 MiB WW region
                    for p_i in 0..64usize {
                        let off = ((f * 131 + sub * 64 + p_i) * 4096) % WW_BYTES;
                        ptr::write_volatile(ww_ptr.add(off) as *mut u32, (f as u32) ^ (p_i as u32));
                    }
                    f_wr += t_w.elapsed().as_secs_f64() * 1000.0;

                    // 2) Track dirty blocks/pages
                    let t_t = Instant::now();
                    dirty_blks.fill(0);
                    dirty_pages.clear();
                    if mode_id == 0 {
                        let mut d = VEH_DIRTY.lock().unwrap();
                        for b in 0..HOT_BLOCKS {
                            if d[b] != 0 {
                                dirty_blks[b] = 1;
                                d[b] = 0;
                                let mut old = 0u32;
                                VirtualProtect(
                                    guest_map.add(b * BLOCK) as *const c_void,
                                    BLOCK,
                                    PAGE_READONLY,
                                    &mut old,
                                );
                                vp_calls += 1;
                            }
                        }
                    } else if mode_id == 4 || mode_id == 5 {
                        let mut hc = hot_ww_addrs.len();
                        let rc = GetWriteWatch(
                            WRITE_WATCH_FLAG_RESET,
                            hot_ww_ptr as *const c_void,
                            HOT_BYTES,
                            hot_ww_addrs.as_mut_ptr(),
                            &mut hc,
                            &mut gran,
                        );
                        if rc == 0 {
                            for &a in &hot_ww_addrs[..hc] {
                                let off = (a as usize).wrapping_sub(hot_ww_ptr as usize);
                                if off < HOT_BYTES {
                                    dirty_pages.push(off);
                                }
                            }
                        }
                    }
                    f_tr += t_t.elapsed().as_secs_f64() * 1000.0;

                    // 3) Measure concurrent GetWriteWatch on separate 128 MiB region
                    let t_ww = Instant::now();
                    let mut cnt = ww_addrs.len();
                    GetWriteWatch(
                        WRITE_WATCH_FLAG_RESET,
                        ww_ptr as *const c_void,
                        WW_BYTES,
                        ww_addrs.as_mut_ptr(),
                        &mut cnt,
                        &mut gran,
                    );
                    f_ww += t_ww.elapsed().as_secs_f64() * 1000.0;

                    // 4) CPU memcpy (M0: 64 KiB blocks, M5: 4 KiB dirty pages)
                    let t_m = Instant::now();
                    if mode_id == 0 {
                        for b in 0..HOT_BLOCKS {
                            if dirty_blks[b] != 0 {
                                let off = b * BLOCK;
                                ptr::copy_nonoverlapping(
                                    guest_map.add(off),
                                    (up_ptr as *mut u8).add(off),
                                    BLOCK,
                                );
                            }
                        }
                    } else if mode_id == 5 {
                        for &off in &dirty_pages {
                            ptr::copy_nonoverlapping(
                                hot_ww_ptr.add(off),
                                (up_ptr as *mut u8).add(off),
                                4096,
                            );
                        }
                    }
                    f_mc += t_m.elapsed().as_secs_f64() * 1000.0;

                    // 5) GPU submission (sync + UAV write on sub 0 + verify skinning)
                    let t_s = Instant::now();
                    if mode_id == 3 {
                        // Dedicated COPY queue DMA: L0 alias -> L1_STAGE
                        c_alloc.Reset().map_err(|e| e.to_string())?;
                        c_list.Reset(&c_alloc, None).map_err(|e| e.to_string())?;
                        c_list.EndQuery(&cqh, D3D12_QUERY_TYPE_TIMESTAMP, (sub * 2) as u32);
                        c_list.CopyBufferRegion(&l1_stage, 0, &map_l0_buf, 0, HOT_BYTES as u64);
                        c_list.EndQuery(&cqh, D3D12_QUERY_TYPE_TIMESTAMP, (sub * 2 + 1) as u32);
                        if sub + 1 == SUBMITS {
                            c_list.ResolveQueryData(&cqh, D3D12_QUERY_TYPE_TIMESTAMP, 0, (SUBMITS * 2) as u32, &cts_rb, 0);
                        }
                        c_list.Close().map_err(|e| e.to_string())?;
                        copy_q.ExecuteCommandLists(&[Some(c_list.cast().unwrap())]);
                        c_fval += 1;
                        copy_q.Signal(&c_fence, c_fval).map_err(|e| e.to_string())?;
                        direct_q.Wait(&c_fence, c_fval).map_err(|e| e.to_string())?;
                    }

                    d_alloc.Reset().map_err(|e| e.to_string())?;
                    d_list.Reset(&d_alloc, None).map_err(|e| e.to_string())?;
                    d_list.EndQuery(&qh, D3D12_QUERY_TYPE_TIMESTAMP, (sub * 3) as u32);

                    match mode_id {
                        0 => {
                            // Copy dirty 64 KiB blocks from UPLOAD -> L1 (note: in M0, clean blocks aren't copied,
                            // but a dirty block copy DOES overwrite UAV_SLOT_OFF if GPU wrote inside the same 64 KiB block!)
                            for b in 0..HOT_BLOCKS {
                                if dirty_blks[b] != 0 {
                                    let off = (b * BLOCK) as u64;
                                    d_list.CopyBufferRegion(&l1_174m, off, &upload_hot, off, BLOCK as u64);
                                }
                            }
                            d_list.ResourceBarrier(&[trans(
                                &l1_174m,
                                D3D12_RESOURCE_STATE_COPY_DEST,
                                D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                            )]);
                        }
                        1 => {
                            // Blind DMA 34.4 MiB L0 -> L1 on DIRECT queue
                            d_list.CopyBufferRegion(&l1_174m, 0, &map_l0_buf, 0, HOT_BYTES as u64);
                            d_list.ResourceBarrier(&[trans(
                                &l1_174m,
                                D3D12_RESOURCE_STATE_COPY_DEST,
                                D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                            )]);
                        }
                        2 => {
                            // CS_PREV_DIFF directly from L0 alias -> L1 + l1_prev
                            d_list.ResourceBarrier(&[
                                trans(&l1_174m, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_UNORDERED_ACCESS),
                                trans(&l1_prev, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_UNORDERED_ACCESS),
                            ]);
                            d_list.SetPipelineState(&pso_diff);
                            d_list.SetComputeRootSignature(&rs_diff);
                            let c_diff = [(HOT_BYTES / 16) as u32, 0, 0, 0];
                            d_list.SetComputeRoot32BitConstants(0, 4, c_diff.as_ptr() as *const _, 0);
                            d_list.SetComputeRootShaderResourceView(1, map_l0_buf.GetGPUVirtualAddress());
                            d_list.SetComputeRootUnorderedAccessView(2, l1_prev.GetGPUVirtualAddress());
                            d_list.SetComputeRootUnorderedAccessView(3, l1_174m.GetGPUVirtualAddress());
                            d_list.Dispatch(((HOT_BYTES / 16) as u32).div_ceil(256), 1, 1);
                            d_list.ResourceBarrier(&[
                                D3D12_RESOURCE_BARRIER {
                                    Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
                                    Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
                                    Anonymous: D3D12_RESOURCE_BARRIER_0 {
                                        UAV: std::mem::ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER {
                                            pResource: std::mem::transmute_copy(&l1_174m),
                                        }),
                                    },
                                },
                                trans(&l1_prev, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COMMON),
                            ]);
                        }
                        3 => {
                            // M3: GDDR7-only CS_PREV_DIFF (l1_stage vs l1_prev -> l1_174m)
                            d_list.ResourceBarrier(&[
                                trans(&l1_stage, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE),
                                trans(&l1_174m, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_UNORDERED_ACCESS),
                                trans(&l1_prev, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_UNORDERED_ACCESS),
                            ]);
                            d_list.SetPipelineState(&pso_diff);
                            d_list.SetComputeRootSignature(&rs_diff);
                            let c_diff = [(HOT_BYTES / 16) as u32, 0, 0, 0];
                            d_list.SetComputeRoot32BitConstants(0, 4, c_diff.as_ptr() as *const _, 0);
                            d_list.SetComputeRootShaderResourceView(1, l1_stage.GetGPUVirtualAddress());
                            d_list.SetComputeRootUnorderedAccessView(2, l1_prev.GetGPUVirtualAddress());
                            d_list.SetComputeRootUnorderedAccessView(3, l1_174m.GetGPUVirtualAddress());
                            d_list.Dispatch(((HOT_BYTES / 16) as u32).div_ceil(256), 1, 1);
                            d_list.ResourceBarrier(&[
                                D3D12_RESOURCE_BARRIER {
                                    Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
                                    Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
                                    Anonymous: D3D12_RESOURCE_BARRIER_0 {
                                        UAV: std::mem::ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER {
                                            pResource: std::mem::transmute_copy(&l1_174m),
                                        }),
                                    },
                                },
                                trans(&l1_stage, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE, D3D12_RESOURCE_STATE_COMMON),
                                trans(&l1_prev, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COMMON),
                            ]);
                        }
                        4 => {
                            // M4: MEM_WRITE_WATCH 4 KiB dirty pages -> direct L0 DMA into L1 (0 VP, 0 VEH, 0 CPU memcpy, 0 UAV clobber!)
                            for &off in &dirty_pages {
                                d_list.CopyBufferRegion(&l1_174m, off as u64, &hot_ww_l0_buf, off as u64, 4096);
                            }
                            d_list.ResourceBarrier(&[trans(
                                &l1_174m,
                                D3D12_RESOURCE_STATE_COPY_DEST,
                                D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                            )]);
                        }
                        _ => {
                            // M5: MEM_WRITE_WATCH 4 KiB dirty pages -> CPU memcpy to UPLOAD -> L1 (existing victory-gpu native path!)
                            for &off in &dirty_pages {
                                d_list.CopyBufferRegion(&l1_174m, off as u64, &upload_hot, off as u64, 4096);
                            }
                            d_list.ResourceBarrier(&[trans(
                                &l1_174m,
                                D3D12_RESOURCE_STATE_COPY_DEST,
                                D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                            )]);
                        }
                    }

                    d_list.EndQuery(&qh, D3D12_QUERY_TYPE_TIMESTAMP, (sub * 3 + 1) as u32);

                    // GPU UAV write on sub == 0 (persists across submits 1..9!)
                    if sub == 0 {
                        d_list.SetPipelineState(&pso_uav);
                        d_list.SetComputeRootSignature(&rs_uav);
                        let c_uav = [HOT_BLOCKS as u32, f as u32, sub as u32, UAV_SLOT_OFF];
                        d_list.SetComputeRoot32BitConstants(0, 4, c_uav.as_ptr() as *const _, 0);
                        d_list.SetComputeRootUnorderedAccessView(1, l1_174m.GetGPUVirtualAddress());
                        d_list.Dispatch((HOT_BLOCKS as u32).div_ceil(64), 1, 1);
                    }

                    // Transition L1 -> SRV, run verify + skinning workload
                    d_list.ResourceBarrier(&[trans(
                        &l1_174m,
                        D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                        D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
                    )]);
                    d_list.SetPipelineState(&pso_ver);
                    d_list.SetComputeRootSignature(&rs_ver);
                    let c_ver = [HOT_BLOCKS as u32, 128u32, UAV_SLOT_OFF, HOT_BYTES as u32];
                    d_list.SetComputeRoot32BitConstants(0, 4, c_ver.as_ptr() as *const _, 0);
                    d_list.SetComputeRootShaderResourceView(1, l1_174m.GetGPUVirtualAddress());
                    d_list.SetComputeRootUnorderedAccessView(2, out_uav.GetGPUVirtualAddress());
                    d_list.Dispatch((HOT_BLOCKS as u32).div_ceil(64), 1, 1);
                    d_list.ResourceBarrier(&[trans(
                        &l1_174m,
                        D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
                        D3D12_RESOURCE_STATE_COMMON,
                    )]);
                    d_list.EndQuery(&qh, D3D12_QUERY_TYPE_TIMESTAMP, (sub * 3 + 2) as u32);

                    if sub + 1 == SUBMITS {
                        d_list.ResourceBarrier(&[trans(
                            &out_uav,
                            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                            D3D12_RESOURCE_STATE_COPY_SOURCE,
                        )]);
                        d_list.CopyBufferRegion(&out_rb, 0, &out_uav, 0, (HOT_BLOCKS * 16) as u64);
                        d_list.ResourceBarrier(&[trans(
                            &out_uav,
                            D3D12_RESOURCE_STATE_COPY_SOURCE,
                            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                        )]);
                        d_list.ResolveQueryData(
                            &qh,
                            D3D12_QUERY_TYPE_TIMESTAMP,
                            0,
                            (SUBMITS * 3) as u32,
                            &ts_rb,
                            0,
                        );
                    }
                    d_list.Close().map_err(|e| e.to_string())?;
                    direct_q.ExecuteCommandLists(&[Some(d_list.cast().unwrap())]);
                    wait_direct()?;
                    f_sub += t_s.elapsed().as_secs_f64() * 1000.0;
                }

                // Strict end-of-frame GPU readback verification
                let got = std::slice::from_raw_parts(rb_ptr as *const [u32; 4], HOT_BLOCKS);
                for b in 0..HOT_BLOCKS {
                    let exp_cpu = expected_cpu[b];
                    let exp_uav = 0x5A00_0000u32 ^ ((f as u32) << 12) ^ (b as u32);
                    if got[b][0] != exp_cpu || got[b][1] != (exp_cpu ^ 0x3333) {
                        missed_writes += 1;
                    }
                    // For M0, blocks 55..550 are written by CPU in submits 1..9 so a whole-block 64 KiB upload clobbers UAV_SLOT_OFF!
                    if got[b][2] != exp_uav {
                        uav_clobbers += 1;
                    }
                }

                let ts = std::slice::from_raw_parts(ts_ptr as *const u64, SUBMITS * 3);
                let cts = std::slice::from_raw_parts(cts_ptr as *const u64, SUBMITS * 2);
                let mut g_dma = 0.0;
                let mut g_tot = 0.0;
                for sub in 0..SUBMITS {
                    g_dma += (ts[sub * 3 + 1].saturating_sub(ts[sub * 3]) as f64) * 1000.0 / direct_freq;
                    g_tot += (ts[sub * 3 + 2].saturating_sub(ts[sub * 3]) as f64) * 1000.0 / direct_freq;
                    if mode_id == 3 {
                        let c_ms = (cts[sub * 2 + 1].saturating_sub(cts[sub * 2]) as f64) * 1000.0 / copy_freq;
                        g_dma += c_ms;
                        g_tot += c_ms;
                    }
                }

                if meas {
                    s_frame += t_frame.elapsed().as_secs_f64() * 1000.0;
                    s_wr += f_wr;
                    s_tr += f_tr;
                    s_mc += f_mc;
                    s_ww += f_ww;
                    s_sub += f_sub;
                    s_gpu_dma += g_dma;
                    s_gpu_tot += g_tot;
                    s_vp += vp_calls;
                    s_veh += VEH_FAULTS.load(Ordering::Relaxed) - veh0;
                }
            }

            if !veh_h.is_null() {
                let mut old = 0u32;
                VirtualProtect(guest_map as *const c_void, HOT_BYTES, PAGE_READWRITE, &mut old);
                RemoveVectoredExceptionHandler(veh_h);
            }

            let nf = FRAMES as f64;
            rows.push(Sim010Row {
                mode: mode_name.to_string(),
                cpu_frame_ms: s_frame / nf,
                cpu_write_ms: s_wr / nf,
                track_vp_ms: s_tr / nf,
                memcpy_ms: s_mc / nf,
                ww_probe_ms: s_ww / nf,
                gpu_submit_wait_ms: s_sub / nf,
                gpu_dma_diff_ts_ms: s_gpu_dma / nf,
                gpu_total_ts_ms: s_gpu_tot / nf,
                vp_calls_per_f: s_vp as f64 / nf,
                veh_faults_per_f: s_veh as f64 / nf,
                missed_writes,
                uav_clobbers,
                verified_ok: missed_writes == 0 && uav_clobbers == 0,
            });
        }

        stop_bg.store(true, Ordering::Relaxed);
        for t in bg_threads {
            let _ = t.join();
        }

        drop(hot_ww_l0_buf);
        drop(hot_ww_heap);
        VirtualFree(hot_ww_ptr as *mut c_void, 0, MEM_RELEASE);
        drop(map_l0_buf);
        drop(map_heap);
        let _ = UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS { Value: alias_map as *mut c_void });
        let _ = UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS { Value: guest_map as *mut c_void });
        let _ = CloseHandle(sec);
        VirtualFree(ww_ptr as *mut c_void, 0, MEM_RELEASE);
        let _ = CloseHandle(ev);

        println!("\n=== SIM-010 RESULTS: 0xb10000+0xae00000 (174 MiB MEM_MAPPED, 550 hot blks = 34.4 MiB, 10 subs/f, {adapter_name}) ===");
        println!(
            "{:<58} | {:>6} | {:>6} | {:>6} | {:>5} | {:>6} | {:>6} | {:>5} | {:>5} | {:>4} | {:>4}",
            "MODE", "CPU_F", "VP_TR", "MEMCP", "WW_MS", "GPUDMA", "GPUTOT", "VP/f", "VEH/f", "MISS", "CLOB"
        );
        println!("{}", "-".repeat(138));
        for r in &rows {
            println!(
                "{:<58} | {:>4.2}ms | {:>4.2}ms | {:>4.2}ms | {:>3.2}ms | {:>4.2}ms | {:>4.2}ms | {:>5.0} | {:>5.0} | {:>4} | {:>4}",
                r.mode,
                r.cpu_frame_ms,
                r.track_vp_ms,
                r.memcpy_ms,
                r.ww_probe_ms,
                r.gpu_dma_diff_ts_ms,
                r.gpu_total_ts_ms,
                r.vp_calls_per_f,
                r.veh_faults_per_f,
                r.missed_writes,
                r.uav_clobbers
            );
        }

        let report = Sim010Report {
            sim: "SIM-010: l0_gpu_dma_hot_0xb10000".to_string(),
            adapter: adapter_name,
            total_mb: TOTAL_BYTES / (1024 * 1024),
            hot_blocks: HOT_BLOCKS,
            hot_mb: HOT_BYTES as f64 / (1024.0 * 1024.0),
            submits_per_frame: SUBMITS,
            dirty_blocks_per_submit: DIRTY_PER_SUB,
            frames: FRAMES,
            alias_open_heap_ok: true,
            rows,
        };
        if let Some(p) = json_out {
            std::fs::write(p, serde_json::to_string_pretty(&report).unwrap())
                .map_err(|e| e.to_string())?;
            println!("Wrote SIM-010 JSON to {p}");
        }
        Ok(())
    }
}

#[cfg(not(windows))]
pub mod run_sim {
    pub fn run(_broken: bool, _fixed: bool, _json_out: Option<&str>) -> Result<(), String> {
        Err("SIM-010 requires Windows + D3D12 (RTX 5080)".to_string())
    }
}
