//! SIM-012: `WW_low` (6.63 ms / 174 MiB `0xb10000`) & `L0_DMA` Copy #1 Elimination on RTX 5080.
//!
//! Empirically tests 4 competing hypotheses on real Windows 11 23H2 + RTX 5080 + Ryzen 7 5700X:
//!   - `T0_FULL_174MB_SERIAL_WW`:  18 submits/f x single-thread GetWriteWatch(RESET) over 174 MiB.
//!   - `T1_SUBSPANS_32MB_WW` (H1): 18 submits/f x GetWriteWatch(RESET) over 4 disjoint hot sub-spans (32 MiB total).
//!   - `T2_PARALLEL_4T_WW`   (H2): 18 submits/f x 4-thread parallel GetWriteWatch(RESET) on 4 x 43.5 MiB slices.
//!   - `T3_POST_OPEN_COLD_RO`(H3): OpenExistingHeapFromAddress1 on 174 MiB, THEN VirtualProtect(PAGE_READONLY)
//!                                 on 112 MiB cold chunks -> verify VP return code, GPU CopyBufferRegion(L0->L1)
//!                                 from both RW and RO chunks, VEH wake + GetWriteWatch(RESET) 0 missed writes,
//!                                 and 18 submits/f GetWriteWatch on remaining 62 MiB hot chunks.
//!   - `T4_COPY1_AND_SMALL`  (H4): CPU Copy #1 cost (8.2 MiB/f in 261 runs into 174 MiB mirror) + byte-exact
//!                                 GPU CopyBufferRegion(L0->L1) for sub-512B runs (4B, 16B, 64B, 256B, 4096B).

#[cfg(windows)]
pub mod run_sim {
    use serde::Serialize;
    use std::ffi::c_void;
    use std::ptr;
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
    use std::sync::{Arc, Barrier};
    use std::time::Instant;

    use windows::core::Interface;
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0;
    use windows::Win32::Graphics::Direct3D12::*;
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC};
    use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory4, DXGI_ADAPTER_FLAG_SOFTWARE};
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
    const K4: usize = 4096;
    const M1: usize = 1024 * 1024;
    const TOTAL_BYTES: usize = 174 * M1;
    const SUBMITS: usize = 18;
    const FRAMES: usize = 20;
    const WARMUP: usize = 4;

    static VEH_BASE: AtomicUsize = AtomicUsize::new(0);
    static VEH_END: AtomicUsize = AtomicUsize::new(0);
    static VEH_WAKES: AtomicU64 = AtomicU64::new(0);

    unsafe extern "system" fn veh_handler(info: *mut EXCEPTION_POINTERS) -> i32 {
        const EXCEPTION_ACCESS_VIOLATION: u32 = 0xC000_0005;
        const EXCEPTION_CONTINUE_EXECUTION: i32 = -1;
        const EXCEPTION_CONTINUE_SEARCH: i32 = 0;
        let rec = unsafe { &*(*info).ExceptionRecord };
        if rec.ExceptionCode as u32 == EXCEPTION_ACCESS_VIOLATION
            && rec.NumberParameters >= 2
            && rec.ExceptionInformation[0] == 1
        {
            let addr = rec.ExceptionInformation[1];
            let base = VEH_BASE.load(Ordering::Acquire);
            let end = VEH_END.load(Ordering::Acquire);
            if addr >= base && addr < end {
                let chunk = addr & !(M1 - 1);
                let mut old = 0u32;
                let ok = unsafe { VirtualProtect(chunk as *const c_void, M1, PAGE_READWRITE, &mut old) } != 0;
                if ok {
                    VEH_WAKES.fetch_add(1, Ordering::Relaxed);
                    return EXCEPTION_CONTINUE_EXECUTION;
                }
            }
        }
        EXCEPTION_CONTINUE_SEARCH
    }

    #[derive(Serialize, Debug)]
    pub struct Sim012Report {
        pub adapter: String,
        pub t0_full_174mb_ww_ms: f64,
        pub t1_subspans_32mb_ww_ms: f64,
        pub t2_parallel_4t_ww_ms: f64,
        pub t2_scaling_factor: f64,
        pub t3_l0_open_ok: bool,
        pub t3_vp_ro_after_open_ok: usize,
        pub t3_vp_ro_after_open_total: usize,
        pub t3_gpu_dma_rw_ok: bool,
        pub t3_gpu_dma_ro_ok: bool,
        pub t3_veh_wake_and_ww_ok: bool,
        pub t3_hot_62mb_ww_ms: f64,
        pub t4_copy1_8mb_ms: f64,
        pub t4_small_l0_dma_all_ok: bool,
        pub missed_writes: usize,
    }

    struct D3D {
        device: ID3D12Device,
        dev13: ID3D12Device13,
        queue: ID3D12CommandQueue,
        alloc: ID3D12CommandAllocator,
        list: ID3D12GraphicsCommandList,
        fence: ID3D12Fence,
        fence_val: u64,
        event: HANDLE,
        adapter_name: String,
    }

    impl D3D {
        fn new() -> windows::core::Result<Self> {
            unsafe {
                let factory: IDXGIFactory4 = CreateDXGIFactory1()?;
                let mut chosen = None;
                let mut name = String::new();
                for idx in 0..16 {
                    let Ok(ad) = factory.EnumAdapters1(idx) else { break };
                    let desc = ad.GetDesc1()?;
                    if (desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) != 0 {
                        continue;
                    }
                    let n = String::from_utf16_lossy(
                        &desc.Description[..desc.Description.iter().position(|&c| c == 0).unwrap_or(desc.Description.len())],
                    );
                    chosen = Some(ad);
                    name = n;
                    break;
                }
                let ad = chosen.expect("no hardware DXGI adapter");
                let mut dev_opt: Option<ID3D12Device> = None;
                D3D12CreateDevice(&ad, D3D_FEATURE_LEVEL_12_0, &mut dev_opt)?;
                let device = dev_opt.unwrap();
                let dev13: ID3D12Device13 = device.cast()?;
                let queue: ID3D12CommandQueue = device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                    Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
                    ..Default::default()
                })?;
                let alloc: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)?;
                let list: ID3D12GraphicsCommandList =
                    device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None)?;
                list.Close()?;
                let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE)?;
                let event = CreateEventW(None, false, false, None)?;
                Ok(Self { device, dev13, queue, alloc, list, fence, fence_val: 0, event, adapter_name: name })
            }
        }

        fn make_buf(&self, heap_type: D3D12_HEAP_TYPE, size: u64, state: D3D12_RESOURCE_STATES) -> windows::core::Result<ID3D12Resource> {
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
                Flags: D3D12_RESOURCE_FLAG_NONE,
                ..Default::default()
            };
            let mut out: Option<ID3D12Resource> = None;
            unsafe {
                self.device.CreateCommittedResource(&hp, D3D12_HEAP_FLAG_NONE, &desc, state, None, &mut out)?;
            }
            Ok(out.unwrap())
        }

        fn flush(&mut self) -> windows::core::Result<()> {
            unsafe {
                self.list.Close()?;
                let cmd: ID3D12CommandList = self.list.cast()?;
                self.queue.ExecuteCommandLists(&[Some(cmd)]);
                self.fence_val += 1;
                self.queue.Signal(&self.fence, self.fence_val)?;
                if self.fence.GetCompletedValue() < self.fence_val {
                    self.fence.SetEventOnCompletion(self.fence_val, self.event)?;
                    WaitForSingleObject(self.event, INFINITE);
                }
            }
            Ok(())
        }
    }

    impl Drop for D3D {
        fn drop(&mut self) {
            unsafe { let _ = CloseHandle(self.event); }
        }
    }

    fn touch_hot_pages(base: usize, sub: usize, frame: usize) -> usize {
        // Touch 120 sparse 4 KiB pages across 4 hot bands totaling 32 MiB (bands at 0, 16, 48, 96 MiB, 8 MiB each)
        let bands = [0usize, 16 * M1, 48 * M1, 96 * M1];
        let mut count = 0usize;
        for (bi, &boff) in bands.iter().enumerate() {
            for k in 0..30usize {
                let page_off = ((sub * 30 + k) * 3 * K4) % (8 * M1);
                let ptr = (base + boff + page_off) as *mut u32;
                let tag = ((frame as u32) << 16) ^ ((sub as u32) << 8) ^ ((bi as u32) << 5) ^ (k as u32);
                unsafe { ptr::write_volatile(ptr, tag) };
                count += 1;
            }
        }
        count
    }

    pub fn run(_broken: bool, _fixed: bool, json_out: Option<&str>) -> Result<(), Box<dyn std::error::Error>> {
        let mut d3d = D3D::new()?;
        println!("=== SIM-012: WW_low (174 MiB) & L0_DMA Copy #1 Audit on {} ===", d3d.adapter_name);

        // Allocate 174 MiB MEM_PRIVATE | MEM_WRITE_WATCH | PAGE_READWRITE
        let raw = unsafe {
            VirtualAlloc(ptr::null(), TOTAL_BYTES, MEM_RESERVE | MEM_COMMIT | MEM_WRITE_WATCH, PAGE_READWRITE)
        };
        assert!(!raw.is_null(), "VirtualAlloc 174 MiB failed");
        let base = raw as usize;
        // Fault in all pages and clear initial write-watch bits
        unsafe { ptr::write_bytes(raw as *mut u8, 0x11, TOTAL_BYTES) };
        let mut scratch = vec![0usize; TOTAL_BYTES / K4];
        let mut cnt = scratch.len();
        let mut gran = 0u32;
        assert_eq!(unsafe { GetWriteWatch(WRITE_WATCH_FLAG_RESET, raw, TOTAL_BYTES, scratch.as_mut_ptr().cast(), &mut cnt, &mut gran) }, 0);

        let mut missed_writes = 0usize;

        // T0: Full 174 MiB single-thread GetWriteWatch(RESET) x 18 submits/frame
        let mut t0_ms = Vec::new();
        for f in 0..(WARMUP + FRAMES) {
            let mut acc_ns = 0u128;
            for s in 0..SUBMITS {
                let expected = touch_hot_pages(base, s, f);
                let t = Instant::now();
                let mut c = scratch.len();
                let rc = unsafe { GetWriteWatch(WRITE_WATCH_FLAG_RESET, raw, TOTAL_BYTES, scratch.as_mut_ptr().cast(), &mut c, &mut gran) };
                acc_ns += t.elapsed().as_nanos();
                assert_eq!(rc, 0);
                if c < expected { missed_writes += expected - c; }
            }
            if f >= WARMUP { t0_ms.push(acc_ns as f64 / 1e6); }
        }
        let t0_med = median(&mut t0_ms);

        // T1 (H1): 4 disjoint 8 MiB hot sub-spans (32 MiB total) x 18 submits/frame
        let bands = [0usize, 16 * M1, 48 * M1, 96 * M1];
        let mut t1_ms = Vec::new();
        for f in 0..(WARMUP + FRAMES) {
            let mut acc_ns = 0u128;
            for s in 0..SUBMITS {
                let expected = touch_hot_pages(base, s, f);
                let t = Instant::now();
                let mut found_total = 0usize;
                for &boff in &bands {
                    let mut c = (8 * M1) / K4;
                    let rc = unsafe {
                        GetWriteWatch(WRITE_WATCH_FLAG_RESET, (base + boff) as *const c_void, 8 * M1, scratch.as_mut_ptr().cast(), &mut c, &mut gran)
                    };
                    assert_eq!(rc, 0);
                    found_total += c;
                }
                acc_ns += t.elapsed().as_nanos();
                if found_total < expected { missed_writes += expected - found_total; }
            }
            if f >= WARMUP { t1_ms.push(acc_ns as f64 / 1e6); }
        }
        let t1_med = median(&mut t1_ms);

        // T2 (H2): 4-thread parallel GetWriteWatch(RESET) splitting 174 MiB into 4 slices
        let n_threads = 4usize;
        let stop = Arc::new(AtomicBool::new(false));
        let start_bar = Arc::new(Barrier::new(n_threads + 1));
        let done_bar = Arc::new(Barrier::new(n_threads + 1));
        let par_found = Arc::new(AtomicUsize::new(0));
        let mut handles = Vec::new();
        let slice_pages = (TOTAL_BYTES / K4).div_ceil(n_threads);
        for tid in 0..n_threads {
            let sa = base + tid * slice_pages * K4;
            let sb = (base + (tid + 1) * slice_pages * K4).min(base + TOTAL_BYTES);
            let slen = sb - sa;
            let stop_c = stop.clone();
            let sb_c = start_bar.clone();
            let db_c = done_bar.clone();
            let pf_c = par_found.clone();
            handles.push(std::thread::spawn(move || {
                let mut buf = vec![0usize; slen / K4];
                let mut g = 0u32;
                loop {
                    sb_c.wait();
                    if stop_c.load(Ordering::Acquire) { break; }
                    let mut c = buf.len();
                    let rc = unsafe { GetWriteWatch(WRITE_WATCH_FLAG_RESET, sa as *const c_void, slen, buf.as_mut_ptr().cast(), &mut c, &mut g) };
                    assert_eq!(rc, 0);
                    pf_c.fetch_add(c, Ordering::Relaxed);
                    db_c.wait();
                }
            }));
        }
        let mut t2_ms = Vec::new();
        for f in 0..(WARMUP + FRAMES) {
            let mut acc_ns = 0u128;
            for s in 0..SUBMITS {
                let expected = touch_hot_pages(base, s, f);
                par_found.store(0, Ordering::Relaxed);
                let t = Instant::now();
                start_bar.wait();
                done_bar.wait();
                acc_ns += t.elapsed().as_nanos();
                let got = par_found.load(Ordering::Relaxed);
                if got < expected { missed_writes += expected - got; }
            }
            if f >= WARMUP { t2_ms.push(acc_ns as f64 / 1e6); }
        }
        stop.store(true, Ordering::Release);
        start_bar.wait();
        for h in handles { let _ = h.join(); }
        let t2_med = median(&mut t2_ms);

        // T3 (H3): OpenExistingHeapFromAddress1 FIRST, THEN VirtualProtect(PAGE_READONLY) on 112 MiB cold tail [62..174 MiB)!
        let open_res: windows::core::Result<ID3D12Heap> = unsafe {
            d3d.dev13.OpenExistingHeapFromAddress1(raw, TOTAL_BYTES)
        };
        let t3_l0_open_ok = open_res.is_ok();
        let l0_heap = open_res.expect("OpenExistingHeapFromAddress1 failed on 174 MiB MEM_WRITE_WATCH");
        let l0_desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: TOTAL_BYTES as u64,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: DXGI_FORMAT_UNKNOWN,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            Flags: D3D12_RESOURCE_FLAG_ALLOW_CROSS_ADAPTER | D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            ..Default::default()
        };
        let mut l0_buf_opt: Option<ID3D12Resource> = None;
        unsafe {
            d3d.device.CreatePlacedResource(&l0_heap, 0, &l0_desc, D3D12_RESOURCE_STATE_COMMON, None, &mut l0_buf_opt)?;
        }
        let l0_buf = l0_buf_opt.unwrap();
        let l1_buf = d3d.make_buf(D3D12_HEAP_TYPE_DEFAULT, 4 * M1 as u64, D3D12_RESOURCE_STATE_COPY_DEST)?;
        let rb_buf = d3d.make_buf(D3D12_HEAP_TYPE_READBACK, 4 * M1 as u64, D3D12_RESOURCE_STATE_COPY_DEST)?;

        // Write unique sentinel patterns into hot chunk 0 (RW) and cold chunk 100 MiB (to be made RO)
        let hot_sentinel = 0xCAFE_1234u32;
        let cold_sentinel = 0xBEEF_5678u32;
        unsafe {
            ptr::write_volatile(base as *mut u32, hot_sentinel);
            ptr::write_volatile((base + 100 * M1) as *mut u32, cold_sentinel);
        }
        // Reset write-watch before VP(RO)
        let mut c0 = scratch.len();
        unsafe { GetWriteWatch(WRITE_WATCH_FLAG_RESET, raw, TOTAL_BYTES, scratch.as_mut_ptr().cast(), &mut c0, &mut gran) };

        // Attempt VirtualProtect(PAGE_READONLY) on 112 cold 1 MiB chunks [62..174 MiB) AFTER OpenExistingHeapFromAddress1!
        let mut vp_ok = 0usize;
        let vp_total = 112usize;
        for mb in 62..174usize {
            let mut old = 0u32;
            let ok = unsafe { VirtualProtect((base + mb * M1) as *const c_void, M1, PAGE_READONLY, &mut old) } != 0;
            if ok { vp_ok += 1; }
        }

        // Verify GPU CopyBufferRegion(L0 -> L1 -> Readback) from BOTH RW chunk (0) and RO chunk (100 MiB)!
        unsafe {
            d3d.alloc.Reset()?;
            d3d.list.Reset(&d3d.alloc, None)?;
            d3d.list.CopyBufferRegion(&l1_buf, 0, &l0_buf, 0, 4096);
            d3d.list.CopyBufferRegion(&l1_buf, 4096, &l0_buf, (100 * M1) as u64, 4096);
            let bar = D3D12_RESOURCE_BARRIER {
                Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
                Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
                Anonymous: D3D12_RESOURCE_BARRIER_0 {
                    Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                        pResource: std::mem::ManuallyDrop::new(Some(l1_buf.clone())),
                        Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                        StateBefore: D3D12_RESOURCE_STATE_COPY_DEST,
                        StateAfter: D3D12_RESOURCE_STATE_COPY_SOURCE,
                    }),
                },
            };
            d3d.list.ResourceBarrier(&[bar]);
            d3d.list.CopyBufferRegion(&rb_buf, 0, &l1_buf, 0, 8192);
        }
        d3d.flush()?;
        let mut rb_ptr: *mut c_void = ptr::null_mut();
        unsafe { rb_buf.Map(0, None, Some(&mut rb_ptr))? };
        let got_rw = unsafe { ptr::read_volatile(rb_ptr as *const u32) };
        let got_ro = unsafe { ptr::read_volatile((rb_ptr as *const u8).add(4096) as *const u32) };
        unsafe { rb_buf.Unmap(0, None) };
        let t3_gpu_dma_rw_ok = got_rw == hot_sentinel;
        let t3_gpu_dma_ro_ok = got_ro == cold_sentinel;

        // Verify VEH wake + GetWriteWatch(RESET) on a cold RO chunk (100 MiB)
        let mut t3_veh_wake_and_ww_ok = false;
        if vp_ok == vp_total {
            VEH_BASE.store(base + 62 * M1, Ordering::Release);
            VEH_END.store(base + TOTAL_BYTES, Ordering::Release);
            VEH_WAKES.store(0, Ordering::Release);
            let veh = unsafe { AddVectoredExceptionHandler(1, Some(veh_handler)) };
            unsafe { ptr::write_volatile((base + 100 * M1 + 64) as *mut u32, 0x1234_ABCD) };
            let woke = VEH_WAKES.load(Ordering::Acquire);
            let mut cw = 256usize;
            let rc = unsafe {
                GetWriteWatch(WRITE_WATCH_FLAG_RESET, (base + 100 * M1) as *const c_void, M1, scratch.as_mut_ptr().cast(), &mut cw, &mut gran)
            };
            unsafe { RemoveVectoredExceptionHandler(veh) };
            t3_veh_wake_and_ww_ok = woke == 1 && rc == 0 && cw == 1 && scratch[0] == base + 100 * M1;
            // Re-protect 100 MiB back to RO for hot-62MiB timing
            let mut old = 0u32;
            unsafe { VirtualProtect((base + 100 * M1) as *const c_void, M1, PAGE_READONLY, &mut old) };
        }

        // Measure 18 submits/f GetWriteWatch on ONLY the 62 MiB hot prefix [0..62 MiB)
        let mut t3_ms = Vec::new();
        for f in 0..(WARMUP + FRAMES) {
            let mut acc_ns = 0u128;
            for s in 0..SUBMITS {
                // Touch 120 sparse pages inside [0..62 MiB)
                for k in 0..120usize {
                    let off = ((s * 120 + k) * 7 * K4) % (62 * M1);
                    unsafe { ptr::write_volatile((base + off) as *mut u32, (f as u32) ^ (k as u32)) };
                }
                let t = Instant::now();
                let mut c = (62 * M1) / K4;
                let rc = unsafe { GetWriteWatch(WRITE_WATCH_FLAG_RESET, raw, 62 * M1, scratch.as_mut_ptr().cast(), &mut c, &mut gran) };
                acc_ns += t.elapsed().as_nanos();
                assert_eq!(rc, 0);
            }
            if f >= WARMUP { t3_ms.push(acc_ns as f64 / 1e6); }
        }
        let t3_med = median(&mut t3_ms);

        // Restore all chunks to PAGE_READWRITE before T4 & free
        for mb in 62..174usize {
            let mut old = 0u32;
            unsafe { VirtualProtect((base + mb * M1) as *const c_void, M1, PAGE_READWRITE, &mut old) };
        }

        // T4 (H4): Measure CPU Copy #1 cost (8.2 MiB/f in 261 scattered runs into 174 MiB mirror)
        //          AND verify sub-512B CopyBufferRegion(L0 -> L1) byte-exactness!
        let mut mirror = vec![0u8; TOTAL_BYTES];
        let mut t4_copy_ms = Vec::new();
        for f in 0..(WARMUP + FRAMES) {
            let t = Instant::now();
            for r in 0..261usize {
                let off = ((r * 655_360 + f * 4096) % (TOTAL_BYTES - 32 * 1024)) & !(K4 - 1);
                let len = 32 * 1024; // 261 * 32 KiB = 8.15 MiB/f
                unsafe { ptr::copy_nonoverlapping((base + off) as *const u8, mirror.as_mut_ptr().add(off), len) };
            }
            if f >= WARMUP { t4_copy_ms.push(t.elapsed().as_nanos() as f64 / 1e6); }
        }
        let t4_copy_med = median(&mut t4_copy_ms);

        // Test sub-512B CopyBufferRegion(L0 -> L1): 4B, 16B, 64B, 256B, 4096B at non-64B offsets
        let small_tests: [(usize, usize, u8); 5] = [
            (12, 4, 0xA1),
            (40, 16, 0xB2),
            (132, 64, 0xC3),
            (516, 256, 0xD4),
            (4096, 4096, 0xE5),
        ];
        for &(off, len, pat) in &small_tests {
            unsafe { ptr::write_bytes((base + off) as *mut u8, pat, len) };
        }
        let l1_small = d3d.make_buf(D3D12_HEAP_TYPE_DEFAULT, 16384, D3D12_RESOURCE_STATE_COPY_DEST)?;
        let rb_small = d3d.make_buf(D3D12_HEAP_TYPE_READBACK, 16384, D3D12_RESOURCE_STATE_COPY_DEST)?;
        unsafe {
            d3d.alloc.Reset()?;
            d3d.list.Reset(&d3d.alloc, None)?;
            for &(off, len, _) in &small_tests {
                d3d.list.CopyBufferRegion(&l1_small, off as u64, &l0_buf, off as u64, len as u64);
            }
            let bar = D3D12_RESOURCE_BARRIER {
                Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
                Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
                Anonymous: D3D12_RESOURCE_BARRIER_0 {
                    Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                        pResource: std::mem::ManuallyDrop::new(Some(l1_small.clone())),
                        Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                        StateBefore: D3D12_RESOURCE_STATE_COPY_DEST,
                        StateAfter: D3D12_RESOURCE_STATE_COPY_SOURCE,
                    }),
                },
            };
            d3d.list.ResourceBarrier(&[bar]);
            d3d.list.CopyBufferRegion(&rb_small, 0, &l1_small, 0, 16384);
        }
        d3d.flush()?;
        let mut rbs: *mut c_void = ptr::null_mut();
        unsafe { rb_small.Map(0, None, Some(&mut rbs))? };
        let mut small_all_ok = true;
        for &(off, len, pat) in &small_tests {
            let sl = unsafe { std::slice::from_raw_parts((rbs as *const u8).add(off), len) };
            if !sl.iter().all(|&b| b == pat) {
                small_all_ok = false;
            }
        }
        unsafe { rb_small.Unmap(0, None) };

        drop(l0_buf);
        drop(l0_heap);
        unsafe { VirtualFree(raw, 0, MEM_RELEASE) };

        let report = Sim012Report {
            adapter: d3d.adapter_name.clone(),
            t0_full_174mb_ww_ms: t0_med,
            t1_subspans_32mb_ww_ms: t1_med,
            t2_parallel_4t_ww_ms: t2_med,
            t2_scaling_factor: t0_med / t2_med.max(1e-6),
            t3_l0_open_ok,
            t3_vp_ro_after_open_ok: vp_ok,
            t3_vp_ro_after_open_total: vp_total,
            t3_gpu_dma_rw_ok,
            t3_gpu_dma_ro_ok,
            t3_veh_wake_and_ww_ok,
            t3_hot_62mb_ww_ms: t3_med,
            t4_copy1_8mb_ms: t4_copy_med,
            t4_small_l0_dma_all_ok: small_all_ok,
            missed_writes,
        };

        println!("T0 full 174 MiB serial WW (18 subs/f):  {:.3} ms", report.t0_full_174mb_ww_ms);
        println!("T1 4x8 MiB sub-spans WW   (18 subs/f):  {:.3} ms ({:.2}x)", report.t1_subspans_32mb_ww_ms, report.t0_full_174mb_ww_ms / report.t1_subspans_32mb_ww_ms.max(1e-6));
        println!("T2 4-thread parallel WW   (18 subs/f):  {:.3} ms ({:.2}x scaling)", report.t2_parallel_4t_ww_ms, report.t2_scaling_factor);
        println!("T3 post-open VP(RO) on L0 DMA heap:     {}/{} OK | GPU DMA RW={} RO={} | VEH+WW={} | hot 62 MiB WW={:.3} ms ({:.2}x)",
            report.t3_vp_ro_after_open_ok, report.t3_vp_ro_after_open_total,
            report.t3_gpu_dma_rw_ok, report.t3_gpu_dma_ro_ok, report.t3_veh_wake_and_ww_ok,
            report.t3_hot_62mb_ww_ms, report.t0_full_174mb_ww_ms / report.t3_hot_62mb_ww_ms.max(1e-6));
        println!("T4 Copy #1 (8.2 MiB/f -> 174MiB mirror): {:.3} ms | sub-512B L0 CopyBufferRegion={}",
            report.t4_copy1_8mb_ms, report.t4_small_l0_dma_all_ok);
        println!("missed_writes = {}", report.missed_writes);

        if let Some(path) = json_out {
            std::fs::write(path, serde_json::to_string_pretty(&report)?)?;
        }
        Ok(())
    }

    fn median(v: &mut [f64]) -> f64 {
        v.sort_by(|a, b| a.total_cmp(b));
        v[v.len() / 2]
    }
}

#[cfg(not(windows))]
pub mod run_sim {
    pub fn run(_broken: bool, _fixed: bool, _json_out: Option<&str>) -> Result<(), Box<dyn std::error::Error>> {
        Err("SIM-012 requires Windows D3D12 + MEM_WRITE_WATCH".into())
    }
}
