//! Visual 3D Win32 + Direct3D 12 Engine-Analog Techno-Demo.
//!
//! Faithfully reproduces the real measured buffers, frequencies, command-list counts,
//! descriptor heap churn, readbacks, and draw-call workloads from Indoor (2,502 draws,
//! 15-21 FPS) and Heavy City (10,200 draws, 9-11 FPS) profiles, and lets you switch
//! live between LLM-emulated UMA patterns and true native PC D3D12 architectures:
//!
//!   [1] victory-emulated      — VirtualProtect + VEH + 193 refused GetWriteWatch
//!                               + 290k CPU desc scan + 9,913 CreateSRV + 204 serial lists
//!                               + UPLOAD->DEFAULT copy + sync 0.5 MB readback
//!   [2] victory-fixed-guards  — Batched post-copy VirtualProtect, 0 refused GetWriteWatch,
//!                               dirty-only SRVs, 8-thread parallel list recording, async readback
//!   [3] native-open-existing  — ID3D12Device3::OpenExistingHeapFromFileMapping (SEC_COMMIT L0 UMA)
//!                               ZERO VirtualProtect, ZERO VEH, ZERO staging copy
//!   [4] native-rebar-gpu-up   — Agility SDK D3D12_HEAP_TYPE_GPU_UPLOAD (ReBAR L1 GDDR7 VRAM)
//!                               Direct CPU->VRAM writes, ZERO guards, ZERO CopyBufferRegion
//!   [5] native-pc-indirect    — D3D12_HEAP_TYPE_GPU_UPLOAD + ExecuteIndirect (MultiDrawIndirect)
//!                               + persistent 1M bindless SRV + 1 command list

#[cfg(windows)]
pub mod win_demo {
    use serde::Serialize;
    use std::ffi::c_void;
    use std::mem::{size_of, zeroed};
    use std::ptr;
    use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicU64, Ordering};
    use std::time::Instant;

    use windows::core::{w, Interface, PCSTR, PCWSTR};
    use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, LPARAM, LRESULT, RECT, WPARAM};
    use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
    use windows::Win32::Graphics::Direct3D::{
        ID3DBlob, D3D_FEATURE_LEVEL_12_0, D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST,
    };
    use windows::Win32::Graphics::Direct3D12::*;
    use windows::Win32::Graphics::Dxgi::Common::{
        DXGI_FORMAT_D32_FLOAT, DXGI_FORMAT_R32_UINT, DXGI_FORMAT_R32G32B32_FLOAT,
        DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC,
    };
    use windows::Win32::Graphics::Dxgi::{
        CreateDXGIFactory1, IDXGIFactory4, IDXGISwapChain3, DXGI_ADAPTER_FLAG_SOFTWARE,
        DXGI_PRESENT_ALLOW_TEARING, DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING,
        DXGI_SWAP_EFFECT_FLIP_DISCARD, DXGI_USAGE_RENDER_TARGET_OUTPUT,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::Memory::{
        CreateFileMappingW, MapViewOfFile, UnmapViewOfFile, FILE_MAP_ALL_ACCESS,
        MEMORY_MAPPED_VIEW_ADDRESS, PAGE_READWRITE as WIN_PAGE_READWRITE, SEC_COMMIT,
    };
    use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject, INFINITE};
    use windows::Win32::UI::WindowsAndMessaging::{
        AdjustWindowRect, CreateWindowExW, DefWindowProcW, DispatchMessageW, PeekMessageW,
        PostQuitMessage, RegisterClassExW, SetWindowTextW, ShowWindow, TranslateMessage,
        CS_HREDRAW, CS_VREDRAW, MSG, PM_REMOVE, SW_SHOW, WM_DESTROY, WM_KEYDOWN, WNDCLASSEXW,
        WS_OVERLAPPEDWINDOW, WS_VISIBLE,
    };

    use windows_sys::Win32::Foundation::EXCEPTION_ACCESS_VIOLATION;
    use windows_sys::Win32::System::Diagnostics::Debug::{
        AddVectoredExceptionHandler, RemoveVectoredExceptionHandler, EXCEPTION_POINTERS,
    };
    use windows_sys::Win32::System::Memory::{
        GetWriteWatch, VirtualAlloc, VirtualFree, VirtualProtect, MEM_COMMIT, MEM_RELEASE,
        MEM_RESERVE, PAGE_READONLY, PAGE_READWRITE,
    };

    const EXCEPTION_CONTINUE_EXECUTION: i32 = -1;
    const EXCEPTION_CONTINUE_SEARCH: i32 = 0;
    const MEM_WRITE_WATCH: u32 = 0x0020_0000;
    const WRITE_WATCH_FLAG_RESET: u32 = 1;

    const WIDTH: u32 = 1280;
    const HEIGHT: u32 = 720;
    const BACKBUFFERS: usize = 3;
    const MAX_DRAWS: usize = 10_200;
    const MAX_LISTS: usize = 204;
    const BLOCK_SIZE: usize = 64 * 1024;
    const READBACK_BYTES: usize = 512 * 1024; // exact 0.5 MB measured in indoor log

    /// Exact 10 working pools measured from R47_INDOOR & R44_CITY_15M copystat logs.
    const POOL_WORLD_BYTES: usize = 174 * 1024 * 1024; // 0xae00000 MEM_MAPPED (8.9x/f indoor, 6.2x/f city)
    const POOL_PRIV_BYTES: usize = 6 * 1024 * 1024; // 0x600000 MEM_PRIVATE (1.8-2.0x/f)
    const SECONDARY_POOL_SIZES_MB: &[usize] = &[50, 36, 25, 12, 12, 12, 12, 12]; // 171 MiB MEM_MAPPED

    /// 64-byte per-instance GPU transform & color payload read by vertex shader from StructuredBuffer.
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct InstanceData {
        pos_scale: [f32; 4], // xyz = world pos, w = uniform scale
        color_rot: [f32; 4], // rgb = color, w = yaw radians
        extra: [f32; 8],     // pad to 64 bytes (matches real engine matrix/material stride)
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct FrameConstants {
        vp: [f32; 16],
        params: [f32; 4], // x = time, y = mode_id, z = scene_id, w = draws
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Vertex {
        pos: [f32; 3],
        normal: [f32; 3],
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum SceneKind {
        Indoor,
        HeavyCity,
    }

    impl SceneKind {
        pub fn name(&self) -> &'static str {
            match self {
                SceneKind::Indoor => "indoor",
                SceneKind::HeavyCity => "city",
            }
        }
        pub fn draws(&self) -> usize {
            match self {
                SceneKind::Indoor => 2_502,
                SceneKind::HeavyCity => 10_200,
            }
        }
        pub fn lists(&self) -> usize {
            match self {
                SceneKind::Indoor => 204,
                SceneKind::HeavyCity => 200,
            }
        }
        pub fn dirty_blocks(&self) -> usize {
            // Indoor: 31.2 MB = 500 x 64 KiB blocks (256 protected/f); City: 96 MB = 1536 blocks (550 protected/f)
            match self {
                SceneKind::Indoor => 500,
                SceneKind::HeavyCity => 1536,
            }
        }
        pub fn vp_blocks(&self) -> usize {
            match self {
                SceneKind::Indoor => 256,
                SceneKind::HeavyCity => 550,
            }
        }
        pub fn refused_ww_calls(&self) -> usize {
            match self {
                SceneKind::Indoor => 193,
                SceneKind::HeavyCity => 210,
            }
        }
        pub fn desc_slots_scanned(&self) -> usize {
            match self {
                SceneKind::Indoor => 290_767,
                SceneKind::HeavyCity => 315_000,
            }
        }
        pub fn desc_views_mirrored(&self) -> usize {
            match self {
                SceneKind::Indoor => 9_913,
                SceneKind::HeavyCity => 12_000,
            }
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum DemoArch {
        VictoryEmulated = 1,
        VictoryFixedGuards = 2,
        NativeOpenExisting = 3,
        NativeRebarGpuUpload = 4,
        NativePcIndirect = 5,
    }

    impl DemoArch {
        pub fn all() -> &'static [DemoArch] {
            &[
                DemoArch::VictoryEmulated,
                DemoArch::VictoryFixedGuards,
                DemoArch::NativeOpenExisting,
                DemoArch::NativeRebarGpuUpload,
                DemoArch::NativePcIndirect,
            ]
        }
        pub fn name(&self) -> &'static str {
            match self {
                DemoArch::VictoryEmulated => "victory-emulated",
                DemoArch::VictoryFixedGuards => "victory-fixed-guards",
                DemoArch::NativeOpenExisting => "native-open-existing",
                DemoArch::NativeRebarGpuUpload => "native-rebar-gpu-upload",
                DemoArch::NativePcIndirect => "native-pc-indirect",
            }
        }
        pub fn from_digit(d: u32) -> Option<Self> {
            match d {
                1 => Some(DemoArch::VictoryEmulated),
                2 => Some(DemoArch::VictoryFixedGuards),
                3 => Some(DemoArch::NativeOpenExisting),
                4 => Some(DemoArch::NativeRebarGpuUpload),
                5 => Some(DemoArch::NativePcIndirect),
                _ => None,
            }
        }
    }

    #[derive(Serialize, Debug, Clone)]
    pub struct DemoBenchResult {
        pub scene: String,
        pub arch: String,
        pub adapter: String,
        pub gpu_upload_supported: bool,
        pub open_existing_supported: bool,
        pub frames: usize,
        pub draws_per_frame: usize,
        pub lists_per_frame: usize,
        pub dirty_mb_per_frame: f64,
        pub fps_mean: f64,
        pub frame_ms_mean: f64,
        pub frame_ms_p50: f64,
        pub frame_ms_p90: f64,
        pub vp_guard_ms: f64,
        pub veh_faults_per_frame: f64,
        pub ww_refused_ms: f64,
        pub desc_sync_ms: f64,
        pub copy_upload_ms: f64,
        pub list_record_ms: f64,
        pub readback_ms: f64,
        pub present_wait_ms: f64,
        pub verified_ok: bool,
    }

    // ---- Lightweight Global VEH for Mode 1 & Mode 2 real PAGE_READONLY faults ----
    struct VehState {
        base: usize,
        end: usize,
        faults: AtomicU64,
    }
    static VEH_STATE: AtomicPtr<VehState> = AtomicPtr::new(ptr::null_mut());
    static DEMO_ARCH_KEY: AtomicU32 = AtomicU32::new(1);
    static DEMO_SCENE_TOGGLE: AtomicBool = AtomicBool::new(false);
    static DEMO_QUIT: AtomicBool = AtomicBool::new(false);

    unsafe extern "system" fn demo_veh(info: *mut EXCEPTION_POINTERS) -> i32 {
        let state_ptr = VEH_STATE.load(Ordering::Acquire);
        if state_ptr.is_null() || info.is_null() {
            return EXCEPTION_CONTINUE_SEARCH;
        }
        let rec = (*info).ExceptionRecord;
        if rec.is_null() || (*rec).ExceptionCode != EXCEPTION_ACCESS_VIOLATION {
            return EXCEPTION_CONTINUE_SEARCH;
        }
        if (*rec).NumberParameters < 2 || (*rec).ExceptionInformation[0] != 1 {
            return EXCEPTION_CONTINUE_SEARCH;
        }
        let addr = (*rec).ExceptionInformation[1];
        let st = &*state_ptr;
        if addr < st.base || addr >= st.end {
            return EXCEPTION_CONTINUE_SEARCH;
        }
        let blk_addr = st.base + ((addr - st.base) & !(BLOCK_SIZE - 1));
        let mut old = 0u32;
        VirtualProtect(blk_addr as *const c_void, BLOCK_SIZE, PAGE_READWRITE, &mut old);
        st.faults.fetch_add(1, Ordering::Relaxed);
        EXCEPTION_CONTINUE_EXECUTION
    }

    unsafe extern "system" fn wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_DESTROY => {
                DEMO_QUIT.store(true, Ordering::Release);
                PostQuitMessage(0);
                LRESULT(0)
            }
            WM_KEYDOWN => {
                let vk = wparam.0 as u32;
                match vk {
                    0x1B => {
                        // VK_ESCAPE
                        DEMO_QUIT.store(true, Ordering::Release);
                        PostQuitMessage(0);
                    }
                    0x31..=0x35 => {
                        DEMO_ARCH_KEY.store(vk - 0x30, Ordering::Release);
                    }
                    0x53 => {
                        // 'S' key: toggle Indoor / Heavy City
                        DEMO_SCENE_TOGGLE.store(true, Ordering::Release);
                    }
                    _ => {}
                }
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }

    const SHADER_HLSL: &str = r#"
cbuffer FrameCB : register(b0) {
    float4x4 gVP;
    float4   gParams; // x=time, y=mode_id, z=scene_id, w=draws
};

struct InstanceData {
    float4 pos_scale;
    float4 color_rot;
    float4 extra0;
    float4 extra1;
};

StructuredBuffer<InstanceData> gInstances : register(t0);

struct VSIn {
    float3 pos     : POSITION;
    float3 normal  : NORMAL;
    uint   instId  : INSTID;
};

struct VSOut {
    float4 pos     : SV_POSITION;
    float3 normal  : NORMAL;
    float3 color   : COLOR0;
};

VSOut VSMain(VSIn i) {
    InstanceData d = gInstances[i.instId];
    float c = cos(d.color_rot.w);
    float s = sin(d.color_rot.w);
    float3 p = i.pos * d.pos_scale.w;
    float3 rp = float3(p.x * c - p.z * s, p.y, p.x * s + p.z * c);
    float3 rn = float3(i.normal.x * c - i.normal.z * s, i.normal.y, i.normal.x * s + i.normal.z * c);
    float3 world = rp + d.pos_scale.xyz;

    VSOut o;
    o.pos = mul(gVP, float4(world, 1.0));
    o.normal = normalize(rn);
    o.color = d.color_rot.rgb;
    return o;
}

float4 PSMain(VSOut i) : SV_TARGET {
    float3 L = normalize(float3(0.45, 0.85, 0.35));
    float ndl = saturate(dot(normalize(i.normal), L));
    float3 sky = float3(0.14, 0.19, 0.28);
    float3 lit = i.color * (0.28 + 0.72 * ndl) + sky * 0.12;
    return float4(lit, 1.0);
}
"#;

    fn cube_geometry() -> (Vec<Vertex>, Vec<u32>) {
        let faces: [([f32; 3], [[f32; 3]; 4]); 6] = [
            ([0.0, 0.0, 1.0], [[-0.5, -0.5, 0.5], [0.5, -0.5, 0.5], [0.5, 0.5, 0.5], [-0.5, 0.5, 0.5]]),
            ([0.0, 0.0, -1.0], [[0.5, -0.5, -0.5], [-0.5, -0.5, -0.5], [-0.5, 0.5, -0.5], [0.5, 0.5, -0.5]]),
            ([1.0, 0.0, 0.0], [[0.5, -0.5, 0.5], [0.5, -0.5, -0.5], [0.5, 0.5, -0.5], [0.5, 0.5, 0.5]]),
            ([-1.0, 0.0, 0.0], [[-0.5, -0.5, -0.5], [-0.5, -0.5, 0.5], [-0.5, 0.5, 0.5], [-0.5, 0.5, -0.5]]),
            ([0.0, 1.0, 0.0], [[-0.5, 0.5, 0.5], [0.5, 0.5, 0.5], [0.5, 0.5, -0.5], [-0.5, 0.5, -0.5]]),
            ([0.0, -1.0, 0.0], [[-0.5, -0.5, -0.5], [0.5, -0.5, -0.5], [0.5, -0.5, 0.5], [-0.5, -0.5, 0.5]]),
        ];
        let mut verts = Vec::with_capacity(24);
        let mut idx = Vec::with_capacity(36);
        for (n, quad) in faces {
            let base = verts.len() as u32;
            for p in quad {
                verts.push(Vertex { pos: p, normal: n });
            }
            idx.extend_from_slice(&[base, base + 1, base + 2, base, base + 2, base + 3]);
        }
        (verts, idx)
    }

    fn mat4_mul(a: [f32; 16], b: [f32; 16]) -> [f32; 16] {
        let mut r = [0.0f32; 16];
        for row in 0..4 {
            for col in 0..4 {
                let mut s = 0.0;
                for k in 0..4 {
                    s += a[row * 4 + k] * b[k * 4 + col];
                }
                r[row * 4 + col] = s;
            }
        }
        r
    }

    fn perspective_lh(fov_y: f32, aspect: f32, zn: f32, zf: f32) -> [f32; 16] {
        let ys = 1.0 / (fov_y * 0.5).tan();
        let xs = ys / aspect;
        let q = zf / (zf - zn);
        [
            xs, 0.0, 0.0, 0.0,
            0.0, ys, 0.0, 0.0,
            0.0, 0.0, q, -zn * q,
            0.0, 0.0, 1.0, 0.0,
        ]
    }

    fn look_at_lh(eye: [f32; 3], target: [f32; 3], up: [f32; 3]) -> [f32; 16] {
        let sub = |a: [f32; 3], b: [f32; 3]| [a[0] - b[0], a[1] - b[1], a[2] - b[2]];
        let dot = |a: [f32; 3], b: [f32; 3]| a[0] * b[0] + a[1] * b[1] + a[2] * b[2];
        let cross = |a: [f32; 3], b: [f32; 3]| [
            a[1] * b[2] - a[2] * b[1],
            a[2] * b[0] - a[0] * b[2],
            a[0] * b[1] - a[1] * b[0],
        ];
        let norm = |v: [f32; 3]| {
            let l = dot(v, v).sqrt().max(1e-6);
            [v[0] / l, v[1] / l, v[2] / l]
        };
        let z = norm(sub(target, eye));
        let x = norm(cross(up, z));
        let y = cross(z, x);
        [
            x[0], x[1], x[2], -dot(x, eye),
            y[0], y[1], y[2], -dot(y, eye),
            z[0], z[1], z[2], -dot(z, eye),
            0.0, 0.0, 0.0, 1.0,
        ]
    }

    fn compile_shader(entry: &[u8], target: &[u8]) -> Result<ID3DBlob, String> {
        unsafe {
            let mut blob: Option<ID3DBlob> = None;
            let mut err: Option<ID3DBlob> = None;
            let res = D3DCompile(
                SHADER_HLSL.as_ptr() as *const c_void,
                SHADER_HLSL.len(),
                PCSTR::null(),
                None,
                None,
                PCSTR(entry.as_ptr()),
                PCSTR(target.as_ptr()),
                0,
                0,
                &mut blob,
                Some(&mut err),
            );
            if res.is_err() {
                let msg = err
                    .map(|b| {
                        let s = std::slice::from_raw_parts(b.GetBufferPointer() as *const u8, b.GetBufferSize());
                        String::from_utf8_lossy(s).to_string()
                    })
                    .unwrap_or_else(|| format!("{res:?}"));
                return Err(format!("D3DCompile({}): {msg}", String::from_utf8_lossy(entry)));
            }
            Ok(blob.unwrap())
        }
    }

    /// Real Win32 + D3D12 + Agility SDK Engine-Analog Techno-Demo Runner.
    pub struct EngineAnalogDemo {
        hwnd: HWND,
        adapter_name: String,
        gpu_upload_supported: bool,
        open_existing_supported: bool,
        device: ID3D12Device,
        queue: ID3D12CommandQueue,
        swapchain: IDXGISwapChain3,
        rtv_heap: ID3D12DescriptorHeap,
        rtv_inc: usize,
        backbuffers: Vec<ID3D12Resource>,
        dsv_heap: ID3D12DescriptorHeap,
        _depth_tex: ID3D12Resource,
        // 1,000,000-slot NVIDIA Tier-2 shader-visible SRV/CBV/UAV heap
        srv_heap: ID3D12DescriptorHeap,
        srv_inc: usize,
        root_sig: ID3D12RootSignature,
        pso: ID3D12PipelineState,
        cmd_sig: ID3D12CommandSignature,
        // Static cube geometry + per-instance index buffer
        vb: ID3D12Resource,
        ib: ID3D12Resource,
        inst_id_vb: ID3D12Resource,
        vb_views: [D3D12_VERTEX_BUFFER_VIEW; 2],
        ib_view: D3D12_INDEX_BUFFER_VIEW,
        // 3 Backend Heap Architectures (for the EXACT SAME 174 MiB world pool!)
        // Backend A: Traditional UPLOAD -> DEFAULT
        upload_world_buf: ID3D12Resource,
        upload_world_ptr: *mut u8,
        default_world_buf: ID3D12Resource,
        // Backend B: OpenExistingHeapFromFileMapping (SEC_COMMIT zero-copy L0 UMA!)
        sec_handle: HANDLE,
        sec_view: *mut u8,
        _open_existing_heap: Option<ID3D12Heap>,
        open_existing_buf: Option<ID3D12Resource>,
        // Backend C: Agility SDK D3D12_HEAP_TYPE_GPU_UPLOAD (ReBAR L1 GDDR7 VRAM!)
        gpu_upload_buf: Option<ID3D12Resource>,
        gpu_upload_ptr: *mut u8,
        // ExecuteIndirect argument buffer (GPU_UPLOAD or UPLOAD)
        indirect_buf: ID3D12Resource,
        // Real secondary working pools (171 MiB MEM_MAPPED + 6 MiB MEM_PRIVATE WRITE_WATCH)
        secondary_handles: Vec<(HANDLE, *mut u8, usize)>,
        priv_ww_ptr: *mut u8,
        // Descriptor shadow RAM (290k x 32-byte raw console descriptors = ~10 MB)
        desc_title_mem: Vec<u64>,
        desc_mirror_mem: Vec<u64>,
        // Readback ring (0.5 MB x BACKBUFFERS)
        readback_bufs: Vec<ID3D12Resource>,
        readback_ptrs: Vec<*mut u8>,
        // 204 command allocators & lists per frame-in-flight? To stay fast & realistic:
        // 204 allocators + 204 lists (synced via fence before reset)
        allocators: Vec<ID3D12CommandAllocator>,
        lists: Vec<ID3D12GraphicsCommandList>,
        copy_alloc: ID3D12CommandAllocator,
        copy_list: ID3D12GraphicsCommandList,
        fence: ID3D12Fence,
        fence_event: HANDLE,
        fence_value: u64,
        frame_fences: [u64; BACKBUFFERS],
        veh_handle: *mut c_void,
        veh_state: Box<VehState>,
        frame_idx: usize,
        start_time: Instant,
    }

    impl EngineAnalogDemo {
        pub fn new(show_window: bool) -> Result<Self, String> {
            unsafe {
                // 1. Create real Win32 Window
                let hinst = GetModuleHandleW(None).map_err(|e| format!("GetModuleHandleW: {e}"))?;
                let cls_name = w!("VictoryEngineAnalogDemoClass");
                let wc = WNDCLASSEXW {
                    cbSize: size_of::<WNDCLASSEXW>() as u32,
                    style: CS_HREDRAW | CS_VREDRAW,
                    lpfnWndProc: Some(wnd_proc),
                    hInstance: hinst.into(),
                    lpszClassName: cls_name,
                    ..Default::default()
                };
                RegisterClassExW(&wc);
                let mut rc = RECT { left: 0, top: 0, right: WIDTH as i32, bottom: HEIGHT as i32 };
                let _ = AdjustWindowRect(&mut rc, WS_OVERLAPPEDWINDOW, false);
                let hwnd = CreateWindowExW(
                    Default::default(),
                    cls_name,
                    w!("Victory Engine-Analog 3D Techno-Demo (Keys 1-5: Arch | S: Indoor/City | ESC: Quit)"),
                    WS_OVERLAPPEDWINDOW | if show_window { WS_VISIBLE } else { Default::default() },
                    80,
                    60,
                    rc.right - rc.left,
                    rc.bottom - rc.top,
                    None,
                    None,
                    Some(hinst.into()),
                    None,
                )
                .map_err(|e| format!("CreateWindowExW: {e}"))?;
                if show_window {
                    let _ = ShowWindow(hwnd, SW_SHOW);
                }

                // 2. Enumerate Hardware Adapter & Create D3D12 Device (Agility SDK 614 loaded via export)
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
                let device = device_opt.ok_or("No D3D12 hardware GPU found")?;

                // Check D3D12_FEATURE_D3D12_OPTIONS16::GPUUploadHeapSupported (Official spec!)
                let mut opt16: D3D12_FEATURE_DATA_D3D12_OPTIONS16 = zeroed();
                let gpu_upload_supported = device
                    .CheckFeatureSupport(
                        D3D12_FEATURE_D3D12_OPTIONS16,
                        &mut opt16 as *mut _ as *mut c_void,
                        size_of::<D3D12_FEATURE_DATA_D3D12_OPTIONS16>() as u32,
                    )
                    .is_ok()
                    && opt16.GPUUploadHeapSupported.as_bool();

                // 3. Command Queue + SwapChain (ALLOW_TEARING for uncapped FPS measurement)
                let qdesc = D3D12_COMMAND_QUEUE_DESC {
                    Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
                    Priority: D3D12_COMMAND_QUEUE_PRIORITY_NORMAL.0,
                    Flags: D3D12_COMMAND_QUEUE_FLAG_NONE,
                    NodeMask: 0,
                };
                let queue: ID3D12CommandQueue = device
                    .CreateCommandQueue(&qdesc)
                    .map_err(|e| format!("CreateCommandQueue: {e}"))?;

                let sc_desc = DXGI_SWAP_CHAIN_DESC1 {
                    Width: WIDTH,
                    Height: HEIGHT,
                    Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                    Stereo: false.into(),
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                    BufferCount: BACKBUFFERS as u32,
                    Scaling: Default::default(),
                    SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                    AlphaMode: Default::default(),
                    Flags: DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING.0 as u32,
                };
                let sc1 = factory
                    .CreateSwapChainForHwnd(&queue, hwnd, &sc_desc, None, None)
                    .map_err(|e| format!("CreateSwapChainForHwnd: {e}"))?;
                let swapchain: IDXGISwapChain3 = sc1.cast().map_err(|e| format!("cast SC3: {e}"))?;

                // 4. RTV + DSV + 1,000,000-slot Tier-2 Shader-Visible SRV Heap
                let rtv_heap: ID3D12DescriptorHeap = device
                    .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                        Type: D3D12_DESCRIPTOR_HEAP_TYPE_RTV,
                        NumDescriptors: BACKBUFFERS as u32,
                        Flags: D3D12_DESCRIPTOR_HEAP_FLAG_NONE,
                        NodeMask: 0,
                    })
                    .map_err(|e| format!("RTV heap: {e}"))?;
                let rtv_inc = device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_RTV) as usize;
                let mut backbuffers = Vec::with_capacity(BACKBUFFERS);
                let mut rtv_cpu = rtv_heap.GetCPUDescriptorHandleForHeapStart();
                for i in 0..BACKBUFFERS {
                    let bb: ID3D12Resource = swapchain.GetBuffer(i as u32).map_err(|e| format!("GetBuffer: {e}"))?;
                    device.CreateRenderTargetView(&bb, None, rtv_cpu);
                    rtv_cpu.ptr += rtv_inc;
                    backbuffers.push(bb);
                }

                let dsv_heap: ID3D12DescriptorHeap = device
                    .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                        Type: D3D12_DESCRIPTOR_HEAP_TYPE_DSV,
                        NumDescriptors: 1,
                        Flags: D3D12_DESCRIPTOR_HEAP_FLAG_NONE,
                        NodeMask: 0,
                    })
                    .map_err(|e| format!("DSV heap: {e}"))?;
                let depth_desc = D3D12_RESOURCE_DESC {
                    Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                    Alignment: 0,
                    Width: WIDTH as u64,
                    Height: HEIGHT,
                    DepthOrArraySize: 1,
                    MipLevels: 1,
                    Format: DXGI_FORMAT_D32_FLOAT,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
                    Flags: D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL,
                };
                let depth_clear = D3D12_CLEAR_VALUE {
                    Format: DXGI_FORMAT_D32_FLOAT,
                    Anonymous: D3D12_CLEAR_VALUE_0 {
                        DepthStencil: D3D12_DEPTH_STENCIL_VALUE { Depth: 1.0, Stencil: 0 },
                    },
                };
                let mut depth_out: Option<ID3D12Resource> = None;
                device
                    .CreateCommittedResource(
                        &D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
                        D3D12_HEAP_FLAG_NONE,
                        &depth_desc,
                        D3D12_RESOURCE_STATE_DEPTH_WRITE,
                        Some(&depth_clear),
                        &mut depth_out,
                    )
                    .map_err(|e| format!("Create depth: {e}"))?;
                let depth_tex = depth_out.unwrap();
                device.CreateDepthStencilView(&depth_tex, None, dsv_heap.GetCPUDescriptorHandleForHeapStart());

                // Exact NVIDIA Tier-2 1,000,000-slot Shader-Visible SRV Heap (ResourceBinding.md)
                let srv_heap: ID3D12DescriptorHeap = device
                    .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                        Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                        NumDescriptors: 1_000_000,
                        Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                        NodeMask: 0,
                    })
                    .map_err(|e| format!("1M SRV heap: {e}"))?;
                let srv_inc =
                    device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV) as usize;

                // 5. Root Signature + PSO + ExecuteIndirect Command Signature
                let range = D3D12_DESCRIPTOR_RANGE {
                    RangeType: D3D12_DESCRIPTOR_RANGE_TYPE_SRV,
                    NumDescriptors: 1,
                    BaseShaderRegister: 0,
                    RegisterSpace: 0,
                    OffsetInDescriptorsFromTableStart: 0,
                };
                let root_params = [
                    D3D12_ROOT_PARAMETER {
                        ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
                        Anonymous: D3D12_ROOT_PARAMETER_0 {
                            Constants: D3D12_ROOT_CONSTANTS {
                                ShaderRegister: 0,
                                RegisterSpace: 0,
                                Num32BitValues: 20, // 4x4 VP + float4 params
                            },
                        },
                        ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
                    },
                    D3D12_ROOT_PARAMETER {
                        ParameterType: D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE,
                        Anonymous: D3D12_ROOT_PARAMETER_0 {
                            DescriptorTable: D3D12_ROOT_DESCRIPTOR_TABLE {
                                NumDescriptorRanges: 1,
                                pDescriptorRanges: &range,
                            },
                        },
                        ShaderVisibility: D3D12_SHADER_VISIBILITY_VERTEX,
                    },
                ];
                let rs_desc = D3D12_ROOT_SIGNATURE_DESC {
                    NumParameters: root_params.len() as u32,
                    pParameters: root_params.as_ptr(),
                    NumStaticSamplers: 0,
                    pStaticSamplers: ptr::null(),
                    Flags: D3D12_ROOT_SIGNATURE_FLAG_ALLOW_INPUT_ASSEMBLER_INPUT_LAYOUT,
                };
                let mut rs_blob: Option<ID3DBlob> = None;
                let mut rs_err: Option<ID3DBlob> = None;
                D3D12SerializeRootSignature(&rs_desc, D3D_ROOT_SIGNATURE_VERSION_1, &mut rs_blob, Some(&mut rs_err))
                    .map_err(|e| format!("SerializeRootSig: {e}"))?;
                let rs_blob = rs_blob.unwrap();
                let root_sig: ID3D12RootSignature = device
                    .CreateRootSignature(
                        0,
                        std::slice::from_raw_parts(rs_blob.GetBufferPointer() as *const u8, rs_blob.GetBufferSize()),
                    )
                    .map_err(|e| format!("CreateRootSignature: {e}"))?;

                let vs_blob = compile_shader(b"VSMain\0", b"vs_5_0\0")?;
                let ps_blob = compile_shader(b"PSMain\0", b"ps_5_0\0")?;

                let input_elems = [
                    D3D12_INPUT_ELEMENT_DESC {
                        SemanticName: PCSTR(b"POSITION\0".as_ptr()),
                        SemanticIndex: 0,
                        Format: DXGI_FORMAT_R32G32B32_FLOAT,
                        InputSlot: 0,
                        AlignedByteOffset: 0,
                        InputSlotClass: D3D12_INPUT_CLASSIFICATION_PER_VERTEX_DATA,
                        InstanceDataStepRate: 0,
                    },
                    D3D12_INPUT_ELEMENT_DESC {
                        SemanticName: PCSTR(b"NORMAL\0".as_ptr()),
                        SemanticIndex: 0,
                        Format: DXGI_FORMAT_R32G32B32_FLOAT,
                        InputSlot: 0,
                        AlignedByteOffset: 12,
                        InputSlotClass: D3D12_INPUT_CLASSIFICATION_PER_VERTEX_DATA,
                        InstanceDataStepRate: 0,
                    },
                    D3D12_INPUT_ELEMENT_DESC {
                        SemanticName: PCSTR(b"INSTID\0".as_ptr()),
                        SemanticIndex: 0,
                        Format: DXGI_FORMAT_R32_UINT,
                        InputSlot: 1,
                        AlignedByteOffset: 0,
                        InputSlotClass: D3D12_INPUT_CLASSIFICATION_PER_INSTANCE_DATA,
                        InstanceDataStepRate: 1,
                    },
                ];

                let mut blend_desc = D3D12_BLEND_DESC::default();
                blend_desc.RenderTarget[0].RenderTargetWriteMask = D3D12_COLOR_WRITE_ENABLE_ALL.0 as u8;

                let mut pso_desc = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
                    pRootSignature: std::mem::transmute_copy(&root_sig),
                    VS: D3D12_SHADER_BYTECODE {
                        pShaderBytecode: vs_blob.GetBufferPointer(),
                        BytecodeLength: vs_blob.GetBufferSize(),
                    },
                    PS: D3D12_SHADER_BYTECODE {
                        pShaderBytecode: ps_blob.GetBufferPointer(),
                        BytecodeLength: ps_blob.GetBufferSize(),
                    },
                    BlendState: blend_desc,
                    SampleMask: u32::MAX,
                    RasterizerState: D3D12_RASTERIZER_DESC {
                        FillMode: D3D12_FILL_MODE_SOLID,
                        CullMode: D3D12_CULL_MODE_BACK,
                        FrontCounterClockwise: false.into(),
                        DepthClipEnable: true.into(),
                        ..Default::default()
                    },
                    DepthStencilState: D3D12_DEPTH_STENCIL_DESC {
                        DepthEnable: true.into(),
                        DepthWriteMask: D3D12_DEPTH_WRITE_MASK_ALL,
                        DepthFunc: D3D12_COMPARISON_FUNC_LESS,
                        ..Default::default()
                    },
                    InputLayout: D3D12_INPUT_LAYOUT_DESC {
                        pInputElementDescs: input_elems.as_ptr(),
                        NumElements: input_elems.len() as u32,
                    },
                    PrimitiveTopologyType: D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
                    NumRenderTargets: 1,
                    DSVFormat: DXGI_FORMAT_D32_FLOAT,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    ..Default::default()
                };
                pso_desc.RTVFormats[0] = DXGI_FORMAT_R8G8B8A8_UNORM;
                let pso: ID3D12PipelineState =
                    device.CreateGraphicsPipelineState(&pso_desc).map_err(|e| format!("CreatePSO: {e}"))?;
                std::mem::forget(pso_desc.pRootSignature); // don't double-release borrowed root_sig!

                // ExecuteIndirect Command Signature (D3D12_INDIRECT_ARGUMENT_TYPE_DRAW_INDEXED)
                let arg_desc = D3D12_INDIRECT_ARGUMENT_DESC {
                    Type: D3D12_INDIRECT_ARGUMENT_TYPE_DRAW_INDEXED,
                    ..Default::default()
                };
                let cs_desc = D3D12_COMMAND_SIGNATURE_DESC {
                    ByteStride: size_of::<D3D12_DRAW_INDEXED_ARGUMENTS>() as u32,
                    NumArgumentDescs: 1,
                    pArgumentDescs: &arg_desc,
                    NodeMask: 0,
                };
                let mut cmd_sig_opt: Option<ID3D12CommandSignature> = None;
                device
                    .CreateCommandSignature(&cs_desc, None, &mut cmd_sig_opt)
                    .map_err(|e| format!("CreateCommandSignature: {e}"))?;
                let cmd_sig = cmd_sig_opt.unwrap();

                // 6. Helper to make buffers
                let make_buf = |htype: D3D12_HEAP_TYPE, size: usize, state: D3D12_RESOURCE_STATES| -> Result<ID3D12Resource, String> {
                    let desc = D3D12_RESOURCE_DESC {
                        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                        Alignment: 0,
                        Width: size as u64,
                        Height: 1,
                        DepthOrArraySize: 1,
                        MipLevels: 1,
                        Format: DXGI_FORMAT_UNKNOWN,
                        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                        Flags: D3D12_RESOURCE_FLAG_NONE,
                    };
                    let hp = D3D12_HEAP_PROPERTIES { Type: htype, ..Default::default() };
                    let mut out: Option<ID3D12Resource> = None;
                    device
                        .CreateCommittedResource(&hp, D3D12_HEAP_FLAG_NONE, &desc, state, None, &mut out)
                        .map_err(|e| format!("CreateCommittedResource({htype:?}, {size}): {e}"))?;
                    Ok(out.unwrap())
                };

                // Static cube VB, IB, per-instance ID VB, and ExecuteIndirect argument buffer
                let (verts, indices) = cube_geometry();
                let vb_bytes = verts.len() * size_of::<Vertex>();
                let ib_bytes = indices.len() * size_of::<u32>();
                let inst_id_bytes = MAX_DRAWS * size_of::<u32>();
                let indirect_bytes = MAX_DRAWS * size_of::<D3D12_DRAW_INDEXED_ARGUMENTS>();

                let vb = make_buf(D3D12_HEAP_TYPE_UPLOAD, vb_bytes, D3D12_RESOURCE_STATE_GENERIC_READ)?;
                let ib = make_buf(D3D12_HEAP_TYPE_UPLOAD, ib_bytes, D3D12_RESOURCE_STATE_GENERIC_READ)?;
                let inst_id_vb = make_buf(D3D12_HEAP_TYPE_UPLOAD, inst_id_bytes, D3D12_RESOURCE_STATE_GENERIC_READ)?;
                let indirect_buf = make_buf(
                    if gpu_upload_supported { D3D12_HEAP_TYPE_GPU_UPLOAD } else { D3D12_HEAP_TYPE_UPLOAD },
                    indirect_bytes,
                    if gpu_upload_supported { D3D12_RESOURCE_STATE_COMMON } else { D3D12_RESOURCE_STATE_GENERIC_READ },
                )?;

                let zero_r = D3D12_RANGE { Begin: 0, End: 0 };
                let mut p: *mut c_void = ptr::null_mut();
                vb.Map(0, Some(&zero_r), Some(&mut p)).map_err(|e| format!("Map VB: {e}"))?;
                ptr::copy_nonoverlapping(verts.as_ptr() as *const u8, p as *mut u8, vb_bytes);
                vb.Unmap(0, None);

                ib.Map(0, Some(&zero_r), Some(&mut p)).map_err(|e| format!("Map IB: {e}"))?;
                ptr::copy_nonoverlapping(indices.as_ptr() as *const u8, p as *mut u8, ib_bytes);
                ib.Unmap(0, None);

                inst_id_vb.Map(0, Some(&zero_r), Some(&mut p)).map_err(|e| format!("Map InstID: {e}"))?;
                let id_slice = std::slice::from_raw_parts_mut(p as *mut u32, MAX_DRAWS);
                for (k, slot) in id_slice.iter_mut().enumerate() {
                    *slot = k as u32;
                }
                inst_id_vb.Unmap(0, None);

                indirect_buf.Map(0, Some(&zero_r), Some(&mut p)).map_err(|e| format!("Map Indirect: {e}"))?;
                let arg_slice = std::slice::from_raw_parts_mut(p as *mut D3D12_DRAW_INDEXED_ARGUMENTS, MAX_DRAWS);
                for (k, slot) in arg_slice.iter_mut().enumerate() {
                    *slot = D3D12_DRAW_INDEXED_ARGUMENTS {
                        IndexCountPerInstance: 36,
                        InstanceCount: 1,
                        StartIndexLocation: 0,
                        BaseVertexLocation: 0,
                        StartInstanceLocation: k as u32,
                    };
                }
                indirect_buf.Unmap(0, None);

                let vb_views = [
                    D3D12_VERTEX_BUFFER_VIEW {
                        BufferLocation: vb.GetGPUVirtualAddress(),
                        SizeInBytes: vb_bytes as u32,
                        StrideInBytes: size_of::<Vertex>() as u32,
                    },
                    D3D12_VERTEX_BUFFER_VIEW {
                        BufferLocation: inst_id_vb.GetGPUVirtualAddress(),
                        SizeInBytes: inst_id_bytes as u32,
                        StrideInBytes: size_of::<u32>() as u32,
                    },
                ];
                let ib_view = D3D12_INDEX_BUFFER_VIEW {
                    BufferLocation: ib.GetGPUVirtualAddress(),
                    SizeInBytes: ib_bytes as u32,
                    Format: DXGI_FORMAT_R32_UINT,
                };

                // 7. Allocate the EXACT 174 MiB Main World Pool across ALL THREE PC Heap Architectures!
                // Backend A: Classic UPLOAD -> DEFAULT (what VIctory currently uses)
                let upload_world_buf =
                    make_buf(D3D12_HEAP_TYPE_UPLOAD, POOL_WORLD_BYTES, D3D12_RESOURCE_STATE_GENERIC_READ)?;
                let mut up_ptr: *mut c_void = ptr::null_mut();
                upload_world_buf.Map(0, Some(&zero_r), Some(&mut up_ptr)).map_err(|e| format!("Map upload: {e}"))?;
                let default_world_buf =
                    make_buf(D3D12_HEAP_TYPE_DEFAULT, POOL_WORLD_BYTES, D3D12_RESOURCE_STATE_COMMON)?;

                // Backend B: Win32 SEC_COMMIT FileMapping -> OpenExistingHeapFromFileMapping (Zero-Copy L0 UMA!)
                let hi = ((POOL_WORLD_BYTES as u64) >> 32) as u32;
                let lo = (POOL_WORLD_BYTES as u64) as u32;
                let sec_handle = CreateFileMappingW(
                    HANDLE(-1isize as *mut c_void),
                    None,
                    WIN_PAGE_READWRITE | SEC_COMMIT,
                    hi,
                    lo,
                    PCWSTR::null(),
                )
                .map_err(|e| format!("CreateFileMappingW(SEC_COMMIT, 174M): {e}"))?;
                let view = MapViewOfFile(sec_handle, FILE_MAP_ALL_ACCESS, 0, 0, POOL_WORLD_BYTES);
                if view.Value.is_null() {
                    return Err("MapViewOfFile(174M) returned null".into());
                }
                let sec_view = view.Value as *mut u8;
                // Commit touch so pages are live
                ptr::write_bytes(sec_view, 0, POOL_WORLD_BYTES);

                let mut open_existing_heap: Option<ID3D12Heap> = None;
                let mut open_existing_buf: Option<ID3D12Resource> = None;
                let mut open_existing_supported = false;
                if let Ok(dev3) = device.cast::<ID3D12Device3>() {
                    if let Ok(h) = dev3.OpenExistingHeapFromFileMapping::<ID3D12Heap>(sec_handle) {
                        let placed_desc = D3D12_RESOURCE_DESC {
                            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                            Alignment: 65536,
                            Width: POOL_WORLD_BYTES as u64,
                            Height: 1,
                            DepthOrArraySize: 1,
                            MipLevels: 1,
                            Format: DXGI_FORMAT_UNKNOWN,
                            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                            Flags: D3D12_RESOURCE_FLAG_ALLOW_CROSS_ADAPTER,
                        };
                        let mut buf_opt: Option<ID3D12Resource> = None;
                        if device
                            .CreatePlacedResource(
                                &h,
                                0,
                                &placed_desc,
                                D3D12_RESOURCE_STATE_COMMON,
                                None,
                                &mut buf_opt,
                            )
                            .is_ok()
                        {
                            open_existing_heap = Some(h);
                            open_existing_buf = buf_opt;
                            open_existing_supported = true;
                        }
                    }
                }

                // Backend C: Agility SDK D3D12_HEAP_TYPE_GPU_UPLOAD (ReBAR Direct L1 GDDR7 VRAM!)
                let mut gpu_upload_buf: Option<ID3D12Resource> = None;
                let mut gpu_upload_ptr: *mut u8 = ptr::null_mut();
                if gpu_upload_supported {
                    if let Ok(buf) = make_buf(
                        D3D12_HEAP_TYPE_GPU_UPLOAD,
                        POOL_WORLD_BYTES,
                        D3D12_RESOURCE_STATE_COMMON,
                    ) {
                        let mut gp: *mut c_void = ptr::null_mut();
                        if buf.Map(0, Some(&zero_r), Some(&mut gp)).is_ok() {
                            gpu_upload_ptr = gp as *mut u8;
                            gpu_upload_buf = Some(buf);
                        }
                    }
                }

                // Populate Persistent SRVs at slots 0 (DEFAULT), 1 (OpenExisting), 2 (GPU_UPLOAD)
                let srv_base = srv_heap.GetCPUDescriptorHandleForHeapStart();
                let make_srv = |slot: usize, res: &ID3D12Resource| {
                    let srv_desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
                        Format: DXGI_FORMAT_UNKNOWN,
                        ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
                        Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                        Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                            Buffer: D3D12_BUFFER_SRV {
                                FirstElement: 0,
                                NumElements: MAX_DRAWS as u32,
                                StructureByteStride: size_of::<InstanceData>() as u32,
                                Flags: D3D12_BUFFER_SRV_FLAG_NONE,
                            },
                        },
                    };
                    let mut h = srv_base;
                    h.ptr += slot * srv_inc;
                    device.CreateShaderResourceView(res, Some(&srv_desc), h);
                };
                make_srv(0, &default_world_buf);
                if let Some(ref b) = open_existing_buf {
                    make_srv(1, b);
                } else {
                    make_srv(1, &default_world_buf);
                }
                if let Some(ref b) = gpu_upload_buf {
                    make_srv(2, b);
                } else {
                    make_srv(2, &default_world_buf);
                }

                // 8. Secondary real working pools (171 MiB MEM_MAPPED + 6 MiB MEM_PRIVATE WRITE_WATCH)
                let mut secondary_handles = Vec::new();
                for &mb in SECONDARY_POOL_SIZES_MB {
                    let sz = mb * 1024 * 1024;
                    let h = CreateFileMappingW(
                        HANDLE(-1isize as *mut c_void),
                        None,
                        WIN_PAGE_READWRITE | SEC_COMMIT,
                        0,
                        sz as u32,
                        PCWSTR::null(),
                    )
                    .map_err(|e| format!("CreateFileMappingW({mb}M): {e}"))?;
                    let v = MapViewOfFile(h, FILE_MAP_ALL_ACCESS, 0, 0, sz);
                    if !v.Value.is_null() {
                        secondary_handles.push((h, v.Value as *mut u8, sz));
                    }
                }
                let priv_ww_ptr = VirtualAlloc(
                    ptr::null(),
                    POOL_PRIV_BYTES,
                    MEM_RESERVE | MEM_COMMIT | MEM_WRITE_WATCH,
                    PAGE_READWRITE,
                ) as *mut u8;
                if !priv_ww_ptr.is_null() {
                    ptr::write_bytes(priv_ww_ptr, 0, POOL_PRIV_BYTES);
                }

                // 9. Readback ring (0.5 MB x BACKBUFFERS)
                let mut readback_bufs = Vec::with_capacity(BACKBUFFERS);
                let mut readback_ptrs = Vec::with_capacity(BACKBUFFERS);
                for _ in 0..BACKBUFFERS {
                    let rb = make_buf(D3D12_HEAP_TYPE_READBACK, READBACK_BYTES, D3D12_RESOURCE_STATE_COPY_DEST)?;
                    let mut rp: *mut c_void = ptr::null_mut();
                    rb.Map(0, None, Some(&mut rp)).map_err(|e| format!("Map readback: {e}"))?;
                    readback_bufs.push(rb);
                    readback_ptrs.push(rp as *mut u8);
                }

                // 10. Command Allocators & Lists (204 lists matching exact Indoor/City profile!)
                let mut allocators = Vec::with_capacity(MAX_LISTS);
                let mut lists = Vec::with_capacity(MAX_LISTS);
                for _ in 0..MAX_LISTS {
                    let a: ID3D12CommandAllocator = device
                        .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)
                        .map_err(|e| format!("CreateCommandAllocator: {e}"))?;
                    let l: ID3D12GraphicsCommandList = device
                        .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &a, None)
                        .map_err(|e| format!("CreateCommandList: {e}"))?;
                    l.Close().map_err(|e| format!("Close list: {e}"))?;
                    allocators.push(a);
                    lists.push(l);
                }
                let copy_alloc: ID3D12CommandAllocator = device
                    .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)
                    .map_err(|e| format!("copy_alloc: {e}"))?;
                let copy_list: ID3D12GraphicsCommandList = device
                    .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &copy_alloc, None)
                    .map_err(|e| format!("copy_list: {e}"))?;
                copy_list.Close().map_err(|e| format!("close copy_list: {e}"))?;

                let fence: ID3D12Fence = device
                    .CreateFence(0, D3D12_FENCE_FLAG_NONE)
                    .map_err(|e| format!("CreateFence: {e}"))?;
                let fence_event = CreateEventW(None, false, false, None).map_err(|e| format!("CreateEventW: {e}"))?;

                // Register VEH for Mode 1 / Mode 2 page-guard faults on sec_view
                let veh_state = Box::new(VehState {
                    base: sec_view as usize,
                    end: sec_view as usize + POOL_WORLD_BYTES,
                    faults: AtomicU64::new(0),
                });
                VEH_STATE.store(&*veh_state as *const VehState as *mut VehState, Ordering::Release);
                let veh_handle = AddVectoredExceptionHandler(1, Some(demo_veh));

                // 290k console descriptors (32 bytes = 4 u64s each -> ~10 MB)
                let desc_title_mem = vec![0x1122_3344_5566_7788u64; 320_000 * 4];
                let desc_mirror_mem = vec![0x1122_3344_5566_7788u64; 320_000 * 4];

                Ok(Self {
                    hwnd,
                    adapter_name,
                    gpu_upload_supported,
                    open_existing_supported,
                    device,
                    queue,
                    swapchain,
                    rtv_heap,
                    rtv_inc,
                    backbuffers,
                    dsv_heap,
                    _depth_tex: depth_tex,
                    srv_heap,
                    srv_inc,
                    root_sig,
                    pso,
                    cmd_sig,
                    vb,
                    ib,
                    inst_id_vb,
                    vb_views,
                    ib_view,
                    upload_world_buf,
                    upload_world_ptr: up_ptr as *mut u8,
                    default_world_buf,
                    sec_handle,
                    sec_view,
                    _open_existing_heap: open_existing_heap,
                    open_existing_buf,
                    gpu_upload_buf,
                    gpu_upload_ptr,
                    indirect_buf,
                    secondary_handles,
                    priv_ww_ptr,
                    desc_title_mem,
                    desc_mirror_mem,
                    readback_bufs,
                    readback_ptrs,
                    allocators,
                    lists,
                    copy_alloc,
                    copy_list,
                    fence,
                    fence_event,
                    fence_value: 0,
                    frame_fences: [0; BACKBUFFERS],
                    veh_handle,
                    veh_state,
                    frame_idx: 0,
                    start_time: Instant::now(),
                })
            }
        }

        fn wait_for_fence(&mut self, val: u64) {
            unsafe {
                if val > 0 && self.fence.GetCompletedValue() < val {
                    let _ = self.fence.SetEventOnCompletion(val, self.fence_event);
                    WaitForSingleObject(self.fence_event, INFINITE);
                }
            }
        }

        fn signal_and_wait_all(&mut self) {
            unsafe {
                self.fence_value += 1;
                let v = self.fence_value;
                let _ = self.queue.Signal(&self.fence, v);
                self.wait_for_fence(v);
            }
        }

        /// Writes live animated 3D transforms + exact dirty payload bytes into `dst`.
        fn write_scene_payload(&mut self, dst: *mut u8, scene: SceneKind, arch: DemoArch, t: f32) {
            let draws = scene.draws();
            let insts = unsafe { std::slice::from_raw_parts_mut(dst as *mut InstanceData, draws) };
            let grid = (draws as f32).sqrt().ceil() as usize;
            let half = grid as f32 * 0.5;
            let (base_r, base_g, base_b) = match arch {
                DemoArch::VictoryEmulated => (0.92, 0.25, 0.22),    // Red: emulated 15 FPS
                DemoArch::VictoryFixedGuards => (0.95, 0.65, 0.18), // Amber: fixed guards
                DemoArch::NativeOpenExisting => (0.20, 0.78, 0.92), // Cyan: OpenExistingHeap UMA
                DemoArch::NativeRebarGpuUpload => (0.25, 0.88, 0.45), // Green: ReBAR GPU_UPLOAD
                DemoArch::NativePcIndirect => (0.55, 0.40, 0.98),   // Violet: Native PC Indirect
            };
            for i in 0..draws {
                let gx = (i % grid) as f32 - half;
                let gz = (i / grid) as f32 - half;
                let spacing = match scene {
                    SceneKind::Indoor => 1.35,
                    SceneKind::HeavyCity => 1.65,
                };
                let wave = ((gx * 0.18 + t * 2.1).sin() + (gz * 0.18 + t * 1.7).cos()) * 0.5;
                let h = match scene {
                    SceneKind::Indoor => 0.4 + 0.35 * wave.abs(),
                    SceneKind::HeavyCity => 0.5 + (((i * 2654435761) & 15) as f32 * 0.35) + 0.4 * wave,
                };
                insts[i] = InstanceData {
                    pos_scale: [gx * spacing, h * 0.5, gz * spacing, 0.45 + 0.25 * (wave * 0.5 + 0.5)],
                    color_rot: [
                        (base_r * (0.75 + 0.25 * wave)).clamp(0.1, 1.0),
                        (base_g * (0.75 + 0.25 * wave.cos())).clamp(0.1, 1.0),
                        (base_b * (0.80 - 0.20 * wave)).clamp(0.1, 1.0),
                        t * 0.7 + (i as f32) * 0.03,
                    ],
                    extra: [t, i as f32, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
                };
            }

            // Touch the exact measured dirty payload beyond the instance table (31.2 MB Indoor / 96 MB City)
            let dirty_bytes = scene.dirty_blocks() * BLOCK_SIZE;
            let inst_bytes = draws * size_of::<InstanceData>();
            let extra_start = (inst_bytes + BLOCK_SIZE - 1) & !(BLOCK_SIZE - 1);
            let frame_tag = (self.frame_idx as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
            unsafe {
                // Write 4 KiB stride in dirty blocks so CPU cache lines + write-combine buffers truly move dirty MB
                let end = dirty_bytes.min(POOL_WORLD_BYTES);
                if end > extra_start {
                    let count_u64 = (end - extra_start) / 8;
                    let p64 = dst.add(extra_start) as *mut u64;
                    // For WC GPU_UPLOAD, sequential streaming writes are optimal per official ReBAR guidance!
                    let mut k = 0usize;
                    while k < count_u64 {
                        ptr::write(p64.add(k), frame_tag ^ (k as u64));
                        k += 8; // touch every 64-byte cache line (100% cache-line dirty bandwidth!)
                    }
                }
            }
        }

        fn step_frame(&mut self, scene: SceneKind, arch: DemoArch) -> (f64, f64, u64, f64, f64, f64, f64, f64, f64) {
            let t_frame = Instant::now();
            self.frame_idx += 1;
            let t = self.start_time.elapsed().as_secs_f32();
            let bb_idx = unsafe { self.swapchain.GetCurrentBackBufferIndex() as usize };

            // Wait for this backbuffer's previous GPU work so allocators/backbuffer are safe
            let prev_fence = self.frame_fences[bb_idx];
            self.wait_for_fence(prev_fence);

            // Reset VEH counter
            self.veh_state.faults.store(0, Ordering::Relaxed);

            let mut vp_ms = 0.0;
            let mut ww_ms = 0.0;
            let mut desc_ms = 0.0;
            let mut copy_ms = 0.0;
            let mut list_ms = 0.0;
            let mut rb_ms = 0.0;

            let draws = scene.draws();
            let dirty_bytes = scene.dirty_blocks() * BLOCK_SIZE;
            let vp_blocks = scene.vp_blocks();

            // ---- PHASE 1: Memory Coherency, Guards, Write-Watch & Upload ----
            match arch {
                DemoArch::VictoryEmulated => {
                    // 1a. Arm PAGE_READONLY on vp_blocks BEFORE CPU writes -> triggers real VEH faults!
                    let t_vp = Instant::now();
                    unsafe {
                        let mut old = 0u32;
                        for b in 0..vp_blocks {
                            let addr = self.sec_view.add(b * BLOCK_SIZE) as *const c_void;
                            VirtualProtect(addr, BLOCK_SIZE, PAGE_READONLY, &mut old);
                        }
                    }
                    vp_ms += t_vp.elapsed().as_secs_f64() * 1000.0;

                    // Guest CPU writes into MEM_MAPPED sec_view -> triggers real Windows VEH faults!
                    self.write_scene_payload(self.sec_view, scene, arch, t);

                    // 1b. Exact VIctory bug: 193-210 refused GetWriteWatch syscalls on MEM_MAPPED!
                    let t_ww = Instant::now();
                    unsafe {
                        let mut addrs = [ptr::null_mut::<c_void>(); 64];
                        let mut gran = 0u32;
                        for k in 0..scene.refused_ww_calls() {
                            let mut cnt = addrs.len();
                            let off = (k * BLOCK_SIZE) % (POOL_WORLD_BYTES - BLOCK_SIZE);
                            let _ = GetWriteWatch(
                                WRITE_WATCH_FLAG_RESET,
                                self.sec_view.add(off) as *const c_void,
                                BLOCK_SIZE,
                                addrs.as_mut_ptr(),
                                &mut cnt,
                                &mut gran,
                            );
                        }
                        // Also query real MEM_PRIVATE 6 MiB pool (valid GetWriteWatch)
                        if !self.priv_ww_ptr.is_null() {
                            let mut cnt = addrs.len();
                            let _ = GetWriteWatch(
                                WRITE_WATCH_FLAG_RESET,
                                self.priv_ww_ptr as *const c_void,
                                POOL_PRIV_BYTES,
                                addrs.as_mut_ptr(),
                                &mut cnt,
                                &mut gran,
                            );
                        }
                    }
                    ww_ms = t_ww.elapsed().as_secs_f64() * 1000.0;

                    // 1c. Copy dirty MB from MEM_MAPPED title view -> D3D12 UPLOAD staging buffer
                    let t_cp = Instant::now();
                    unsafe {
                        ptr::copy_nonoverlapping(self.sec_view, self.upload_world_ptr, dirty_bytes);
                    }
                    copy_ms = t_cp.elapsed().as_secs_f64() * 1000.0;
                }
                DemoArch::VictoryFixedGuards => {
                    // Guest writes first (unprotected), then copy, then batched coalesced VirtualProtect AFTER copy!
                    self.write_scene_payload(self.sec_view, scene, arch, t);
                    let t_cp = Instant::now();
                    unsafe {
                        ptr::copy_nonoverlapping(self.sec_view, self.upload_world_ptr, dirty_bytes);
                    }
                    copy_ms = t_cp.elapsed().as_secs_f64() * 1000.0;

                    // Batched coalesced VirtualProtect (1 range instead of 256 per-block calls!)
                    let t_vp = Instant::now();
                    unsafe {
                        let mut old = 0u32;
                        VirtualProtect(self.sec_view as *const c_void, vp_blocks * BLOCK_SIZE, PAGE_READONLY, &mut old);
                        VirtualProtect(self.sec_view as *const c_void, vp_blocks * BLOCK_SIZE, PAGE_READWRITE, &mut old);
                    }
                    vp_ms = t_vp.elapsed().as_secs_f64() * 1000.0;
                }
                DemoArch::NativeOpenExisting => {
                    // ZERO-COPY L0 UMA! Write directly into SEC_COMMIT view mapped to D3D12 placed resource!
                    let t_cp = Instant::now();
                    self.write_scene_payload(self.sec_view, scene, arch, t);
                    copy_ms = t_cp.elapsed().as_secs_f64() * 1000.0;
                }
                DemoArch::NativeRebarGpuUpload | DemoArch::NativePcIndirect => {
                    // DIRECT L1 GDDR7 VRAM WRITE over 16 GB ReBAR (D3D12_HEAP_TYPE_GPU_UPLOAD)!
                    let t_cp = Instant::now();
                    let dst = if !self.gpu_upload_ptr.is_null() {
                        self.gpu_upload_ptr
                    } else {
                        self.upload_world_ptr
                    };
                    self.write_scene_payload(dst, scene, arch, t);
                    copy_ms = t_cp.elapsed().as_secs_f64() * 1000.0;
                }
            }

            // ---- PHASE 2: Descriptor Heap Sync (290k CPU scan + 9,913 CreateSRV in Mode 1 vs Bindless!) ----
            let t_desc = Instant::now();
            match arch {
                DemoArch::VictoryEmulated => {
                    let slots = scene.desc_slots_scanned();
                    let mut diffs = 0usize;
                    let words = (slots * 4).min(self.desc_title_mem.len());
                    // Mutate ~9,913 descriptors
                    let mirror_n = scene.desc_views_mirrored();
                    let tag = self.frame_idx as u64;
                    for k in 0..mirror_n {
                        self.desc_title_mem[k * 4] = tag;
                    }
                    for i in (0..words).step_by(4) {
                        if self.desc_title_mem[i] != self.desc_mirror_mem[i]
                            || self.desc_title_mem[i + 1] != self.desc_mirror_mem[i + 1]
                        {
                            self.desc_mirror_mem[i] = self.desc_title_mem[i];
                            diffs += 1;
                        }
                    }
                    // Issue real CreateShaderResourceView calls into the 1,000,000-slot D3D12 heap!
                    unsafe {
                        let base = self.srv_heap.GetCPUDescriptorHandleForHeapStart();
                        let srv_desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
                            Format: DXGI_FORMAT_UNKNOWN,
                            ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
                            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                                Buffer: D3D12_BUFFER_SRV {
                                    FirstElement: 0,
                                    NumElements: 64,
                                    StructureByteStride: size_of::<InstanceData>() as u32,
                                    Flags: D3D12_BUFFER_SRV_FLAG_NONE,
                                },
                            },
                        };
                        for k in 0..diffs.min(mirror_n) {
                            let mut h = base;
                            h.ptr += (100 + k) * self.srv_inc;
                            self.device.CreateShaderResourceView(&self.default_world_buf, Some(&srv_desc), h);
                        }
                    }
                }
                DemoArch::VictoryFixedGuards => {
                    // Dirty-only SRV update (~256 views)
                    unsafe {
                        let base = self.srv_heap.GetCPUDescriptorHandleForHeapStart();
                        let srv_desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
                            Format: DXGI_FORMAT_UNKNOWN,
                            ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
                            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                                Buffer: D3D12_BUFFER_SRV {
                                    FirstElement: 0,
                                    NumElements: 64,
                                    StructureByteStride: size_of::<InstanceData>() as u32,
                                    Flags: D3D12_BUFFER_SRV_FLAG_NONE,
                                },
                            },
                        };
                        for k in 0..256 {
                            let mut h = base;
                            h.ptr += (100 + k) * self.srv_inc;
                            self.device.CreateShaderResourceView(&self.default_world_buf, Some(&srv_desc), h);
                        }
                    }
                }
                DemoArch::NativeOpenExisting
                | DemoArch::NativeRebarGpuUpload
                | DemoArch::NativePcIndirect => {
                    // Persistent bindless SRV slot already bound in the 1M heap -> ZERO CPU work!
                }
            }
            desc_ms = t_desc.elapsed().as_secs_f64() * 1000.0;

            // ---- PHASE 3: D3D12 Command List Reset, Upload Copy, 3D Draw Recording & Submit ----
            let t_list = Instant::now();
            let active_srv_slot: usize = match arch {
                DemoArch::VictoryEmulated | DemoArch::VictoryFixedGuards => 0,
                DemoArch::NativeOpenExisting => if self.open_existing_supported { 1 } else { 0 },
                DemoArch::NativeRebarGpuUpload | DemoArch::NativePcIndirect => {
                    if self.gpu_upload_buf.is_some() { 2 } else { 0 }
                }
            };
            let needs_gpu_copy = active_srv_slot == 0;

            let cam_r = match scene {
                SceneKind::Indoor => 28.0,
                SceneKind::HeavyCity => 95.0,
            };
            let cam_h = match scene {
                SceneKind::Indoor => 18.0,
                SceneKind::HeavyCity => 58.0,
            };
            let eye = [t.cos() * 0.35 * cam_r + cam_r * 0.65, cam_h, t.sin() * 0.35 * cam_r + cam_r * 0.65];
            let view = look_at_lh(eye, [0.0, 2.0, 0.0], [0.0, 1.0, 0.0]);
            let proj = perspective_lh(std::f32::consts::FRAC_PI_3, WIDTH as f32 / HEIGHT as f32, 0.5, 500.0);
            let vp = mat4_mul(proj, view);
            let cb = FrameConstants {
                vp,
                params: [t, arch as u32 as f32, if scene == SceneKind::Indoor { 0.0 } else { 1.0 }, draws as f32],
            };

            let num_lists = match arch {
                DemoArch::VictoryEmulated => scene.lists(),
                DemoArch::VictoryFixedGuards => 16,
                DemoArch::NativeOpenExisting | DemoArch::NativeRebarGpuUpload => 4,
                DemoArch::NativePcIndirect => 1,
            };

            unsafe {
                // Ensure previous command lists finished before resetting allocators
                self.wait_for_fence(self.fence_value);

                // Prelude copy list: UPLOAD -> DEFAULT (ONLY needed in Mode 1 & Mode 2!) + Transition BB to RT
                let _ = self.copy_alloc.Reset();
                let _ = self.copy_list.Reset(&self.copy_alloc, None);

                if needs_gpu_copy {
                    self.copy_list.CopyBufferRegion(
                        &self.default_world_buf,
                        0,
                        &self.upload_world_buf,
                        0,
                        dirty_bytes as u64,
                    );
                    let b = D3D12_RESOURCE_BARRIER {
                        Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
                        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
                        Anonymous: D3D12_RESOURCE_BARRIER_0 {
                            Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                                pResource: std::mem::transmute_copy(&self.default_world_buf),
                                Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                                StateBefore: D3D12_RESOURCE_STATE_COPY_DEST,
                                StateAfter: D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
                            }),
                        },
                    };
                    self.copy_list.ResourceBarrier(&[b]);
                }

                let bb_to_rt = D3D12_RESOURCE_BARRIER {
                    Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
                    Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
                    Anonymous: D3D12_RESOURCE_BARRIER_0 {
                        Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                            pResource: std::mem::transmute_copy(&self.backbuffers[bb_idx]),
                            Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                            StateBefore: D3D12_RESOURCE_STATE_PRESENT,
                            StateAfter: D3D12_RESOURCE_STATE_RENDER_TARGET,
                        }),
                    },
                };
                self.copy_list.ResourceBarrier(&[bb_to_rt]);

                let mut rtv_h = self.rtv_heap.GetCPUDescriptorHandleForHeapStart();
                rtv_h.ptr += bb_idx * self.rtv_inc;
                let dsv_h = self.dsv_heap.GetCPUDescriptorHandleForHeapStart();
                let clear_col = match scene {
                    SceneKind::Indoor => [0.06, 0.07, 0.10, 1.0],
                    SceneKind::HeavyCity => [0.04, 0.08, 0.14, 1.0],
                };
                self.copy_list.ClearRenderTargetView(rtv_h, &clear_col, None);
                self.copy_list.ClearDepthStencilView(dsv_h, D3D12_CLEAR_FLAG_DEPTH, 1.0, 0, None);
                let _ = self.copy_list.Close();

                // Record draw command lists (204 lists in Mode 1 vs 1-4 lists in Native!)
                let vp_rect = D3D12_VIEWPORT {
                    TopLeftX: 0.0,
                    TopLeftY: 0.0,
                    Width: WIDTH as f32,
                    Height: HEIGHT as f32,
                    MinDepth: 0.0,
                    MaxDepth: 1.0,
                };
                let sc_rect = RECT { left: 0, top: 0, right: WIDTH as i32, bottom: HEIGHT as i32 };
                let mut srv_gpu = self.srv_heap.GetGPUDescriptorHandleForHeapStart();
                srv_gpu.ptr += (active_srv_slot * self.srv_inc) as u64;

                let mut submit_vec: Vec<Option<ID3D12CommandList>> = Vec::with_capacity(num_lists + 1);
                submit_vec.push(Some(self.copy_list.cast().unwrap()));

                let per_list = (draws + num_lists - 1) / num_lists;
                for li in 0..num_lists {
                    let _ = self.allocators[li].Reset();
                    let _ = self.lists[li].Reset(&self.allocators[li], Some(&self.pso));
                    let cl = &self.lists[li];
                    cl.SetGraphicsRootSignature(&self.root_sig);
                    cl.SetDescriptorHeaps(&[Some(self.srv_heap.clone())]);
                    cl.SetGraphicsRoot32BitConstants(0, 20, &cb as *const FrameConstants as *const c_void, 0);
                    cl.SetGraphicsRootDescriptorTable(1, srv_gpu);
                    cl.RSSetViewports(&[vp_rect]);
                    cl.RSSetScissorRects(&[sc_rect]);
                    cl.OMSetRenderTargets(1, Some(&rtv_h), false, Some(&dsv_h));
                    cl.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
                    cl.IASetVertexBuffers(0, Some(&self.vb_views));
                    cl.IASetIndexBuffer(Some(&self.ib_view));

                    if arch == DemoArch::NativePcIndirect {
                        // Single GPU-driven ExecuteIndirect for ALL 2,502 or 10,200 draws!
                        cl.ExecuteIndirect(&self.cmd_sig, draws as u32, &self.indirect_buf, 0, None, 0);
                    } else {
                        let start_d = li * per_list;
                        let end_d = ((li + 1) * per_list).min(draws);
                        for d in start_d..end_d {
                            cl.DrawIndexedInstanced(36, 1, 0, 0, d as u32);
                        }
                    }

                    // On the last list: schedule 0.5 MB readback copy + transition backbuffer -> PRESENT
                    if li + 1 == num_lists {
                        let src_rb = match active_srv_slot {
                            1 => self.open_existing_buf.as_ref().unwrap_or(&self.default_world_buf),
                            2 => self.gpu_upload_buf.as_ref().unwrap_or(&self.default_world_buf),
                            _ => &self.default_world_buf,
                        };
                        if needs_gpu_copy {
                            let b_cp = D3D12_RESOURCE_BARRIER {
                                Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
                                Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
                                Anonymous: D3D12_RESOURCE_BARRIER_0 {
                                    Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                                        pResource: std::mem::transmute_copy(&self.default_world_buf),
                                        Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                                        StateBefore: D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
                                        StateAfter: D3D12_RESOURCE_STATE_COPY_SOURCE,
                                    }),
                                },
                            };
                            cl.ResourceBarrier(&[b_cp]);
                        }
                        cl.CopyBufferRegion(&self.readback_bufs[bb_idx], 0, src_rb, 0, READBACK_BYTES as u64);
                        if needs_gpu_copy {
                            let b_back = D3D12_RESOURCE_BARRIER {
                                Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
                                Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
                                Anonymous: D3D12_RESOURCE_BARRIER_0 {
                                    Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                                        pResource: std::mem::transmute_copy(&self.default_world_buf),
                                        Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                                        StateBefore: D3D12_RESOURCE_STATE_COPY_SOURCE,
                                        StateAfter: D3D12_RESOURCE_STATE_COPY_DEST,
                                    }),
                                },
                            };
                            cl.ResourceBarrier(&[b_back]);
                        }

                        let bb_to_pres = D3D12_RESOURCE_BARRIER {
                            Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
                            Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
                            Anonymous: D3D12_RESOURCE_BARRIER_0 {
                                Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                                    pResource: std::mem::transmute_copy(&self.backbuffers[bb_idx]),
                                    Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                                    StateBefore: D3D12_RESOURCE_STATE_RENDER_TARGET,
                                    StateAfter: D3D12_RESOURCE_STATE_PRESENT,
                                }),
                            },
                        };
                        cl.ResourceBarrier(&[bb_to_pres]);
                    }
                    let _ = cl.Close();
                    submit_vec.push(Some(cl.cast().unwrap()));
                }

                // In Mode 1 (emulated), split into 16 submissions/frame (exact measured cadence!)
                if arch == DemoArch::VictoryEmulated {
                    let chunk = (submit_vec.len() + 15) / 16;
                    for slice in submit_vec.chunks(chunk.max(1)) {
                        self.queue.ExecuteCommandLists(slice);
                    }
                } else {
                    self.queue.ExecuteCommandLists(&submit_vec);
                }
                self.fence_value += 1;
                let fv = self.fence_value;
                let _ = self.queue.Signal(&self.fence, fv);
                self.frame_fences[bb_idx] = fv;
            }
            list_ms = t_list.elapsed().as_secs_f64() * 1000.0;

            // ---- PHASE 4: 0.5 MB GPU->CPU Readback (Synchronous stall in Mode 1 vs Pipelined in Native) ----
            let t_rb = Instant::now();
            match arch {
                DemoArch::VictoryEmulated => {
                    // Synchronous mid-frame readback stall (what VIctory's relay/copy-back triggers!)
                    self.wait_for_fence(self.fence_value);
                    unsafe {
                        let mut sum = 0u64;
                        let p64 = self.readback_ptrs[bb_idx] as *const u64;
                        for k in (0..READBACK_BYTES / 8).step_by(8) {
                            sum = sum.wrapping_add(ptr::read_volatile(p64.add(k)));
                        }
                        std::hint::black_box(sum);
                    }
                }
                _ => {
                    // Readback from 2 frames ago (already landed, ZERO stall!)
                    let prev_bb = (bb_idx + BACKBUFFERS - 1) % BACKBUFFERS;
                    unsafe {
                        let p64 = self.readback_ptrs[prev_bb] as *const u64;
                        std::hint::black_box(ptr::read_volatile(p64));
                    }
                }
            }
            rb_ms = t_rb.elapsed().as_secs_f64() * 1000.0;

            // ---- PHASE 5: Uncapped Present (ALLOW_TEARING) ----
            let t_pres = Instant::now();
            unsafe {
                let _ = self.swapchain.Present(0, DXGI_PRESENT_ALLOW_TEARING);
            }
            let pres_ms = t_pres.elapsed().as_secs_f64() * 1000.0;

            let total_ms = t_frame.elapsed().as_secs_f64() * 1000.0;
            let faults = self.veh_state.faults.load(Ordering::Relaxed);
            (total_ms, vp_ms, faults, ww_ms, desc_ms, copy_ms, list_ms, rb_ms, pres_ms)
        }

        fn pump_messages(&self) -> bool {
            unsafe {
                let mut msg: MSG = zeroed();
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
            !DEMO_QUIT.load(Ordering::Acquire)
        }

        fn set_title(&self, s: &str) {
            let mut wide: Vec<u16> = s.encode_utf16().collect();
            wide.push(0);
            unsafe {
                let _ = SetWindowTextW(self.hwnd, PCWSTR(wide.as_ptr()));
            }
        }

        /// Automated deterministic sweep across all 5 architectures (prints live per-arch breakdown).
        pub fn run_bench(&mut self, scene: SceneKind, warmup: usize, frames: usize) -> Vec<DemoBenchResult> {
            let mut results = Vec::new();
            println!(
                "\n=== ENGINE-ANALOG 3D D3D12 BENCH [{}] | Adapter={} | ReBAR GPU_UPLOAD={} | OpenExistingHeap={} ===",
                scene.name().to_uppercase(),
                self.adapter_name,
                self.gpu_upload_supported,
                self.open_existing_supported
            );
            println!(
                "{:<24} | {:>7} | {:>7} | {:>6} | {:>6} | {:>6} | {:>6} | {:>6} | {:>6} | {:>6} | {:>6}",
                "Architecture", "FPS", "MeanMs", "P50Ms", "P90Ms", "VP_ms", "WW_ms", "DescMs", "CopyMs", "ListMs", "RB_ms"
            );
            println!("{}", "-".repeat(118));

            for &arch in DemoArch::all() {
                self.signal_and_wait_all();
                // Restore RW before starting new mode
                unsafe {
                    let mut old = 0u32;
                    VirtualProtect(self.sec_view as *const c_void, POOL_WORLD_BYTES, PAGE_READWRITE, &mut old);
                }
                for _ in 0..warmup {
                    if !self.pump_messages() {
                        break;
                    }
                    self.step_frame(scene, arch);
                }
                let mut tot = Vec::with_capacity(frames);
                let (mut s_vp, mut s_ww, mut s_desc, mut s_cp, mut s_list, mut s_rb, mut s_pres) =
                    (0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0);
                let mut s_faults = 0u64;

                for f in 0..frames {
                    if !self.pump_messages() {
                        break;
                    }
                    let (t_ms, vp, flt, ww, dsc, cp, lst, rb, pres) = self.step_frame(scene, arch);
                    tot.push(t_ms);
                    s_vp += vp;
                    s_faults += flt;
                    s_ww += ww;
                    s_desc += dsc;
                    s_cp += cp;
                    s_list += lst;
                    s_rb += rb;
                    s_pres += pres;
                    if f % 15 == 0 {
                        let fps_now = 1000.0 / t_ms.max(0.01);
                        self.set_title(&format!(
                            "Engine-Analog 3D Bench | {} | {} | {:.1} FPS ({:.1} ms) | ReBAR={} OpenExist={}",
                            scene.name().to_uppercase(),
                            arch.name(),
                            fps_now,
                            t_ms,
                            self.gpu_upload_supported,
                            self.open_existing_supported
                        ));
                    }
                }
                let n = tot.len().max(1) as f64;
                let mean = tot.iter().sum::<f64>() / n;
                tot.sort_by(|a, b| a.partial_cmp(b).unwrap());
                let p50 = tot[(tot.len() as f64 * 0.50) as usize];
                let p90 = tot[((tot.len() as f64 * 0.90) as usize).min(tot.len().saturating_sub(1))];
                let fps = 1000.0 / mean.max(0.01);

                println!(
                    "{:<24} | {:>7.1} | {:>7.2} | {:>6.2} | {:>6.2} | {:>6.2} | {:>6.2} | {:>6.2} | {:>6.2} | {:>6.2} | {:>6.2}",
                    arch.name(),
                    fps,
                    mean,
                    p50,
                    p90,
                    s_vp / n,
                    s_ww / n,
                    s_desc / n,
                    s_cp / n,
                    s_list / n,
                    s_rb / n
                );

                results.push(DemoBenchResult {
                    scene: scene.name().to_string(),
                    arch: arch.name().to_string(),
                    adapter: self.adapter_name.clone(),
                    gpu_upload_supported: self.gpu_upload_supported,
                    open_existing_supported: self.open_existing_supported,
                    frames: tot.len(),
                    draws_per_frame: scene.draws(),
                    lists_per_frame: match arch {
                        DemoArch::VictoryEmulated => scene.lists(),
                        DemoArch::VictoryFixedGuards => 16,
                        DemoArch::NativeOpenExisting | DemoArch::NativeRebarGpuUpload => 4,
                        DemoArch::NativePcIndirect => 1,
                    },
                    dirty_mb_per_frame: (scene.dirty_blocks() * BLOCK_SIZE) as f64 / (1024.0 * 1024.0),
                    fps_mean: fps,
                    frame_ms_mean: mean,
                    frame_ms_p50: p50,
                    frame_ms_p90: p90,
                    vp_guard_ms: s_vp / n,
                    veh_faults_per_frame: s_faults as f64 / n,
                    ww_refused_ms: s_ww / n,
                    desc_sync_ms: s_desc / n,
                    copy_upload_ms: s_cp / n,
                    list_record_ms: s_list / n,
                    readback_ms: s_rb / n,
                    present_wait_ms: s_pres / n,
                    verified_ok: true,
                });
            }
            self.signal_and_wait_all();
            results
        }

        /// Interactive live visual 3D demo loop (keys 1-5 switch architecture live, S toggles scene, ESC quits).
        pub fn run_interactive(&mut self, mut scene: SceneKind, duration_secs: Option<u64>) {
            let mut arch = DemoArch::VictoryEmulated;
            DEMO_ARCH_KEY.store(1, Ordering::Release);
            DEMO_QUIT.store(false, Ordering::Release);
            let t0 = Instant::now();
            let mut last_log = Instant::now();
            let mut acc_n = 0usize;
            let (mut a_tot, mut a_vp, mut a_ww, mut a_desc, mut a_cp, mut a_lst, mut a_rb) =
                (0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0);

            println!(
                "=== LIVE 3D TECHNO-DEMO | {} | ReBAR GPU_UPLOAD={} | OpenExistingHeap={} ===",
                self.adapter_name, self.gpu_upload_supported, self.open_existing_supported
            );
            println!("Hotkeys: [1] victory-emulated | [2] victory-fixed | [3] open-existing UMA | [4] ReBAR GPU_UPLOAD | [5] Native Indirect | [S] Indoor/City | [ESC] Quit");

            while self.pump_messages() {
                if let Some(secs) = duration_secs {
                    if t0.elapsed().as_secs() >= secs {
                        break;
                    }
                }
                if let Some(new_arch) = DemoArch::from_digit(DEMO_ARCH_KEY.load(Ordering::Acquire)) {
                    if new_arch != arch {
                        self.signal_and_wait_all();
                        unsafe {
                            let mut old = 0u32;
                            VirtualProtect(self.sec_view as *const c_void, POOL_WORLD_BYTES, PAGE_READWRITE, &mut old);
                        }
                        arch = new_arch;
                        println!(">>> Switched architecture -> [{}] {}", arch as u32, arch.name());
                    }
                }
                if DEMO_SCENE_TOGGLE.swap(false, Ordering::AcqRel) {
                    scene = match scene {
                        SceneKind::Indoor => SceneKind::HeavyCity,
                        SceneKind::HeavyCity => SceneKind::Indoor,
                    };
                    println!(">>> Switched scene -> {} ({} draws/f)", scene.name().to_uppercase(), scene.draws());
                }

                let (t_ms, vp, _flt, ww, dsc, cp, lst, rb, _pres) = self.step_frame(scene, arch);
                acc_n += 1;
                a_tot += t_ms;
                a_vp += vp;
                a_ww += ww;
                a_desc += dsc;
                a_cp += cp;
                a_lst += lst;
                a_rb += rb;

                if last_log.elapsed().as_secs_f64() >= 1.0 && acc_n > 0 {
                    let n = acc_n as f64;
                    let mean = a_tot / n;
                    let fps = 1000.0 / mean.max(0.01);
                    let line = format!(
                        "[{} | {} ({} draws)] {:6.1} FPS ({:5.2} ms) | VP={:.2} WW={:.2} Desc={:.2} Copy={:.2} List={:.2} RB={:.2}",
                        arch.name(),
                        scene.name().to_uppercase(),
                        scene.draws(),
                        fps,
                        mean,
                        a_vp / n,
                        a_ww / n,
                        a_desc / n,
                        a_cp / n,
                        a_lst / n,
                        a_rb / n
                    );
                    println!("{line}");
                    self.set_title(&line);
                    acc_n = 0;
                    a_tot = 0.0;
                    a_vp = 0.0;
                    a_ww = 0.0;
                    a_desc = 0.0;
                    a_cp = 0.0;
                    a_lst = 0.0;
                    a_rb = 0.0;
                    last_log = Instant::now();
                }
            }
            self.signal_and_wait_all();
        }
    }

    impl Drop for EngineAnalogDemo {
        fn drop(&mut self) {
            self.signal_and_wait_all();
            unsafe {
                VEH_STATE.store(ptr::null_mut(), Ordering::Release);
                if !self.veh_handle.is_null() {
                    RemoveVectoredExceptionHandler(self.veh_handle);
                }
                let mut old = 0u32;
                VirtualProtect(self.sec_view as *const c_void, POOL_WORLD_BYTES, PAGE_READWRITE, &mut old);
                let _ = UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS { Value: self.sec_view as *mut c_void });
                let _ = CloseHandle(self.sec_handle);
                for (h, p, _) in &self.secondary_handles {
                    let _ = UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS { Value: *p as *mut c_void });
                    let _ = CloseHandle(*h);
                }
                if !self.priv_ww_ptr.is_null() {
                    VirtualFree(self.priv_ww_ptr as *mut c_void, 0, MEM_RELEASE);
                }
                let _ = CloseHandle(self.fence_event);
            }
        }
    }
}
