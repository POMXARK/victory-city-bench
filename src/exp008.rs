//! EXP-008: Bare-Metal Silicon Proof of Gates 10-14 (Abrash/Carmack, Zen 3 64B/SPSC/LargePages,
//! shadPS4 Gap-Bridging VirtualProtect, Blackwell WDDM ExecuteCommandLists Batching & COPY Queue,
//! and Xenia CopyDescriptorsSimple vs 9,913 CreateShaderResourceView).

#[cfg(windows)]
pub mod win_exp008 {
    use serde::Serialize;
    use std::ffi::c_void;
    use std::mem::size_of;
    use std::ptr;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::time::Instant;

    use windows::core::Interface;
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0;
    use windows::Win32::Graphics::Direct3D12::*;
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC};
    use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory4, DXGI_ADAPTER_FLAG_SOFTWARE};
    use windows::Win32::System::Memory::{
        CreateFileMappingW, MapViewOfFile, UnmapViewOfFile, FILE_MAP_ALL_ACCESS,
        MEMORY_MAPPED_VIEW_ADDRESS, PAGE_READWRITE as WIN_PAGE_READWRITE, SEC_COMMIT,
    };
    use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject, INFINITE};
    use windows_sys::Win32::System::Memory::{
        GetLargePageMinimum, VirtualAlloc, VirtualFree, VirtualProtect, MEM_COMMIT,
        MEM_LARGE_PAGES, MEM_RELEASE, MEM_RESERVE, PAGE_READONLY, PAGE_READWRITE,
    };

    const BLOCK_SIZE: usize = 64 * 1024;
    const POOL_BYTES: usize = 174 * 1024 * 1024;
    const POOL_BLOCKS: usize = POOL_BYTES / BLOCK_SIZE; // 2784 blocks

    #[derive(Serialize, Debug)]
    pub struct VpBridgeRow {
        pub bridge_gap_blocks: usize,
        pub vp_calls_per_frame: f64,
        pub bytes_protected_mb: f64,
        pub vp_ms_mean: f64,
        pub vp_ms_p90: f64,
        pub speedup_vs_gap0: f64,
    }

    #[derive(Serialize, Debug)]
    pub struct CacheTlbResult {
        pub large_page_min_kb: usize,
        pub large_pages_available: bool,
        pub sparse_256b_4k_ms: f64,
        pub dense_64b_4k_ms: f64,
        pub dense_64b_2m_ms: Option<f64>,
        pub dense_vs_sparse_speedup: f64,
    }

    #[derive(Serialize, Debug)]
    pub struct WddmBatchRow {
        pub submits_per_frame: usize,
        pub lists_per_frame: usize,
        pub cpu_exec_ms: f64,
        pub total_frame_ms: f64,
        pub speedup_vs_16: f64,
    }

    #[derive(Serialize, Debug)]
    pub struct CopyQueueResult {
        pub copy_mb: usize,
        pub direct_queue_ms: f64,
        pub copy_queue_ms: f64,
    }

    #[derive(Serialize, Debug)]
    pub struct DescBenchRow {
        pub method: String,
        pub views_per_frame: usize,
        pub ms_mean: f64,
        pub speedup_vs_create: f64,
    }

    #[derive(Serialize, Debug)]
    pub struct Exp008Report {
        pub adapter: String,
        pub vp_bridge: Vec<VpBridgeRow>,
        pub cache_tlb: CacheTlbResult,
        pub wddm_batch: Vec<WddmBatchRow>,
        pub copy_queue: CopyQueueResult,
        pub desc_bench: Vec<DescBenchRow>,
    }

    /// Test 8A: shadPS4 Gap-Bridging Coalesced VirtualProtect under 8 active Zen 3 cores (IPI TLB shootdown!)
    fn bench_vp_bridge() -> Result<Vec<VpBridgeRow>, String> {
        unsafe {
            let sec = CreateFileMappingW(
                HANDLE(-1isize as *mut c_void),
                None,
                WIN_PAGE_READWRITE | SEC_COMMIT,
                0,
                POOL_BYTES as u32,
                windows::core::PCWSTR::null(),
            )
            .map_err(|e| format!("CreateFileMappingW: {e}"))?;
            let view = MapViewOfFile(sec, FILE_MAP_ALL_ACCESS, 0, 0, POOL_BYTES).Value as *mut u8;
            if view.is_null() {
                return Err("MapViewOfFile null".into());
            }
            ptr::write_bytes(view, 1, POOL_BYTES);

            // Spawn 7 background reader threads touching the pool so x86-64 TLB shootdown IPIs are 100% REAL!
            let stop = Arc::new(AtomicBool::new(false));
            let base_addr = view as usize;
            let mut workers = Vec::new();
            for tid in 0..7usize {
                let s = stop.clone();
                workers.push(std::thread::spawn(move || {
                    let p = base_addr as *const u8;
                    let mut idx = tid * 197;
                    let mut acc = 0u64;
                    while !s.load(Ordering::Relaxed) {
                        let off = (idx % POOL_BLOCKS) * BLOCK_SIZE;
                        acc = acc.wrapping_add(ptr::read_volatile(p.add(off)) as u64);
                        idx = idx.wrapping_add(13);
                    }
                    std::hint::black_box(acc);
                }));
            }

            // Realistic Heavy-City sparse pattern: 550 dirty blocks scattered with gaps of 1..5 blocks
            // (typical arena ring & instance chunks inside 174 MiB!)
            let mut dirty_blocks = Vec::with_capacity(550);
            let mut cur = 0usize;
            for k in 0..550usize {
                let step = 1 + ((k * 37) % 5); // gaps of 0..4 blocks (avg stride 3)
                cur = (cur + step) % POOL_BLOCKS;
                dirty_blocks.push(cur);
            }
            dirty_blocks.sort_unstable();
            dirty_blocks.dedup();

            let mut rows = Vec::new();
            let mut base_ms = 0.0;
            println!("\n=== TEST 8A: shadPS4 GAP-BRIDGING VirtualProtect (7 Active Cores -> Real 16T IPI TLB Shootdowns, {} Sparse Blocks) ===", dirty_blocks.len());
            println!("{:<12} | {:>10} | {:>10} | {:>9} | {:>9} | {:>8}", "BridgeGap", "VP_Calls/f", "SpanMB/f", "MeanMs", "P90Ms", "Speedup");
            println!("{}", "-".repeat(72));

            for &gap in &[0usize, 1, 2, 4, 8, 16, 64, 4096] {
                // Coalesce runs whose inter-block gap <= `gap` (re-protecting already-RO gap blocks is a safe no-op!)
                let mut runs: Vec<(usize, usize)> = Vec::new();
                for &b in &dirty_blocks {
                    match runs.last_mut() {
                        Some((_, end)) if b <= *end + gap => *end = (*end).max(b + 1),
                        _ => runs.push((b, b + 1)),
                    }
                }
                let span_bytes: usize = runs.iter().map(|&(a, b)| (b - a) * BLOCK_SIZE).sum();
                let mut times = Vec::with_capacity(40);
                // First arm entire pool RO, then simulate per-frame cycle: unprotect dirty -> re-protect coalesced runs
                let mut old = 0u32;
                VirtualProtect(view as *const c_void, POOL_BYTES, PAGE_READONLY, &mut old);

                for iter in 0..50usize {
                    // Simulate VEH opening dirty blocks to RW
                    for &b in &dirty_blocks {
                        VirtualProtect(view.add(b * BLOCK_SIZE) as *const c_void, BLOCK_SIZE, PAGE_READWRITE, &mut old);
                    }
                    // Measure ONLY the re-arm VirtualProtect(PAGE_READONLY) phase!
                    let t0 = Instant::now();
                    for &(a, b) in &runs {
                        VirtualProtect(
                            view.add(a * BLOCK_SIZE) as *const c_void,
                            (b - a) * BLOCK_SIZE,
                            PAGE_READONLY,
                            &mut old,
                        );
                    }
                    let ms = t0.elapsed().as_secs_f64() * 1000.0;
                    if iter >= 10 {
                        times.push(ms);
                    }
                }
                let mean = times.iter().sum::<f64>() / times.len() as f64;
                times.sort_by(|a, b| a.partial_cmp(b).unwrap());
                let p90 = times[(times.len() as f64 * 0.90) as usize];
                if gap == 0 {
                    base_ms = mean;
                }
                let sp = base_ms / mean.max(0.001);
                println!(
                    "{:<12} | {:>10.0} | {:>8.1}MB | {:>7.2}ms | {:>7.2}ms | {:>7.2}x",
                    if gap >= 4096 { "ALL(1 call)".to_string() } else { format!("{gap} blk") },
                    runs.len() as f64,
                    span_bytes as f64 / (1024.0 * 1024.0),
                    mean,
                    p90,
                    sp
                );
                rows.push(VpBridgeRow {
                    bridge_gap_blocks: gap,
                    vp_calls_per_frame: runs.len() as f64,
                    bytes_protected_mb: span_bytes as f64 / (1024.0 * 1024.0),
                    vp_ms_mean: mean,
                    vp_ms_p90: p90,
                    speedup_vs_gap0: sp,
                });
            }

            stop.store(true, Ordering::Release);
            for w in workers {
                let _ = w.join();
            }
            let mut old = 0u32;
            VirtualProtect(view as *const c_void, POOL_BYTES, PAGE_READWRITE, &mut old);
            let _ = UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS { Value: view as *mut c_void });
            let _ = CloseHandle(sec);
            Ok(rows)
        }
    }

    /// Test 8B: Zen 3 64B Cache-Line Density + 2 MiB Large Pages dTLB Benchmark
    fn bench_cache_and_tlb() -> CacheTlbResult {
        const ENTRIES: usize = 290_767; // exact indoor descriptor slot scan count!
        const PROBES: usize = 300_000;
        let large_min = unsafe { GetLargePageMinimum() };
        println!("\n=== TEST 8B: ZEN 3 64B CACHE-LINE DENSITY & 2 MiB LARGE PAGES dTLB (290,767 Slots, 300k Random Probes) ===");

        // 1. Sparse 256-byte AoS struct (75% wasted cold fields -> 4 cache lines per entry, ~74 MiB footprint)
        #[repr(C, align(64))]
        #[derive(Clone, Copy)]
        struct SparseMeta {
            gen_id: u64,
            gpu_va: u64,
            size: u32,
            flags: u32,
            cold_pad: [u64; 29], // 256 bytes total
        }
        // 2. Dense 64-byte single-cache-line struct (exact 1 Zen 3 cache line, ~18.6 MiB footprint)
        #[repr(C, align(64))]
        #[derive(Clone, Copy)]
        struct DenseMeta {
            gen_id: u64,
            gpu_va: u64,
            size: u32,
            flags: u32,
            hash: u64,
            slot: u32,
            aux: u32,
            pad: [u64; 3], // 64 bytes exact
        }

        let sparse = vec![
            SparseMeta { gen_id: 1, gpu_va: 0x1000, size: 4096, flags: 3, cold_pad: [0; 29] };
            ENTRIES
        ];
        let dense = vec![
            DenseMeta { gen_id: 1, gpu_va: 0x1000, size: 4096, flags: 3, hash: 7, slot: 0, aux: 0, pad: [0; 3] };
            ENTRIES
        ];
        // Deterministic pseudo-random indices across the 290k table
        let mut idxs = Vec::with_capacity(PROBES);
        let mut x = 0x1234_5678_9abc_def0u64;
        for _ in 0..PROBES {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            idxs.push((x as usize) % ENTRIES);
        }

        let t0 = Instant::now();
        let mut s_acc = 0u64;
        for _ in 0..10 {
            for &i in &idxs {
                let m = &sparse[i];
                s_acc = s_acc.wrapping_add(m.gen_id ^ m.gpu_va ^ (m.size as u64));
            }
        }
        std::hint::black_box(s_acc);
        let sparse_ms = t0.elapsed().as_secs_f64() * 1000.0 / 10.0;

        let t1 = Instant::now();
        let mut d_acc = 0u64;
        for _ in 0..10 {
            for &i in &idxs {
                let m = &dense[i];
                d_acc = d_acc.wrapping_add(m.gen_id ^ m.gpu_va ^ (m.size as u64));
            }
        }
        std::hint::black_box(d_acc);
        let dense_ms = t1.elapsed().as_secs_f64() * 1000.0 / 10.0;

        // Try 2 MiB MEM_LARGE_PAGES allocation (requires SeLockMemoryPrivilege on Windows)
        let mut lp_ok = false;
        let mut lp_ms = None;
        if large_min > 0 {
            let bytes = ((ENTRIES * size_of::<DenseMeta>()) + large_min - 1) & !(large_min - 1);
            unsafe {
                let p = VirtualAlloc(
                    ptr::null(),
                    bytes,
                    MEM_RESERVE | MEM_COMMIT | MEM_LARGE_PAGES,
                    PAGE_READWRITE,
                ) as *mut DenseMeta;
                if !p.is_null() {
                    lp_ok = true;
                    ptr::copy_nonoverlapping(dense.as_ptr(), p, ENTRIES);
                    let sl = std::slice::from_raw_parts(p, ENTRIES);
                    let t2 = Instant::now();
                    let mut l_acc = 0u64;
                    for _ in 0..10 {
                        for &i in &idxs {
                            let m = &sl[i];
                            l_acc = l_acc.wrapping_add(m.gen_id ^ m.gpu_va ^ (m.size as u64));
                        }
                    }
                    std::hint::black_box(l_acc);
                    lp_ms = Some(t2.elapsed().as_secs_f64() * 1000.0 / 10.0);
                    VirtualFree(p as *mut c_void, 0, MEM_RELEASE);
                }
            }
        }

        let sp = sparse_ms / dense_ms.max(0.001);
        println!(
            "Sparse 256B (4 KiB): {:.2} ms | Dense 64B (4 KiB): {:.2} ms ({:.2}x faster!) | LargePages (2 MiB, min={} KiB): {}",
            sparse_ms,
            dense_ms,
            sp,
            large_min / 1024,
            match lp_ms {
                Some(v) => format!("AVAILABLE -> {:.2} ms ({:.2}x vs sparse!)", v, sparse_ms / v.max(0.001)),
                None => "NO SeLockMemoryPrivilege (enable 'Lock pages in memory' in secpol.msc to unlock 512x dTLB!)".to_string(),
            }
        );

        CacheTlbResult {
            large_page_min_kb: large_min / 1024,
            large_pages_available: lp_ok,
            sparse_256b_4k_ms: sparse_ms,
            dense_64b_4k_ms: dense_ms,
            dense_64b_2m_ms: lp_ms,
            dense_vs_sparse_speedup: sp,
        }
    }

    /// Tests 8C & 8D on REAL RTX 5080 D3D12 Hardware:
    /// - WDDM ExecuteCommandLists batching (16 vs 8 vs 4 vs 2 vs 1 submits for 204 lists)
    /// - Dedicated D3D12_COMMAND_LIST_TYPE_COPY Queue vs DIRECT Queue (42 MiB upload)
    /// - Xenia CopyDescriptorsSimple vs 9,913 CreateShaderResourceView on 1M Tier-2 heap!
    fn bench_d3d12_laws() -> Result<(String, Vec<WddmBatchRow>, CopyQueueResult, Vec<DescBenchRow>), String> {
        unsafe {
            let factory: IDXGIFactory4 = CreateDXGIFactory1().map_err(|e| format!("DXGI: {e}"))?;
            let mut dev_opt = None;
            let mut adapter_name = String::from("Unknown");
            let mut idx = 0;
            while let Ok(a) = factory.EnumAdapters1(idx) {
                idx += 1;
                let d = a.GetDesc1().map_err(|e| format!("GetDesc1: {e}"))?;
                if (d.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) != 0 {
                    continue;
                }
                let mut dev: Option<ID3D12Device> = None;
                if D3D12CreateDevice(&a, D3D_FEATURE_LEVEL_12_0, &mut dev).is_ok() {
                    if let Some(dv) = dev {
                        let end = d.Description.iter().position(|&c| c == 0).unwrap_or(d.Description.len());
                        adapter_name = String::from_utf16_lossy(&d.Description[..end]);
                        dev_opt = Some(dv);
                        break;
                    }
                }
            }
            let device = dev_opt.ok_or("No D3D12 hardware GPU")?;

            let direct_q: ID3D12CommandQueue = device
                .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                    Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
                    ..Default::default()
                })
                .map_err(|e| format!("DirectQ: {e}"))?;
            let copy_q: ID3D12CommandQueue = device
                .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                    Type: D3D12_COMMAND_LIST_TYPE_COPY,
                    ..Default::default()
                })
                .map_err(|e| format!("CopyQ: {e}"))?;

            let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).map_err(|e| format!("Fence: {e}"))?;
            let ev = CreateEventW(None, false, false, None).map_err(|e| format!("Event: {e}"))?;
            let mut fv = 0u64;

            let make_buf = |ht: D3D12_HEAP_TYPE, sz: usize, st: D3D12_RESOURCE_STATES| -> Result<ID3D12Resource, String> {
                let desc = D3D12_RESOURCE_DESC {
                    Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                    Width: sz as u64,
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
                device
                    .CreateCommittedResource(
                        &D3D12_HEAP_PROPERTIES { Type: ht, ..Default::default() },
                        D3D12_HEAP_FLAG_NONE,
                        &desc,
                        st,
                        None,
                        &mut out,
                    )
                    .map_err(|e| format!("CreateBuf: {e}"))?;
                Ok(out.unwrap())
            };

            const COPY_MB: usize = 42; // exact 41.8 MB/frame measured in EXP-007!
            const COPY_BYTES: usize = COPY_MB * 1024 * 1024;
            let src_up = make_buf(D3D12_HEAP_TYPE_UPLOAD, COPY_BYTES, D3D12_RESOURCE_STATE_GENERIC_READ)?;
            let dst_def = make_buf(D3D12_HEAP_TYPE_DEFAULT, COPY_BYTES, D3D12_RESOURCE_STATE_COMMON)?;

            // ---- TEST 8C-1: WDDM ExecuteCommandLists Batching (204 lists split across 16 vs 8 vs 4 vs 2 vs 1 submits) ----
            const NUM_LISTS: usize = 204;
            let mut allocs = Vec::with_capacity(NUM_LISTS);
            let mut lists = Vec::with_capacity(NUM_LISTS);
            let mut raw_lists: Vec<Option<ID3D12CommandList>> = Vec::with_capacity(NUM_LISTS);
            for i in 0..NUM_LISTS {
                let a: ID3D12CommandAllocator = device
                    .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)
                    .map_err(|e| format!("Alloc: {e}"))?;
                let l: ID3D12GraphicsCommandList = device
                    .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &a, None)
                    .map_err(|e| format!("List: {e}"))?;
                // Small 64 KiB copy per list so every list does real work
                let off = ((i * 65536) % (COPY_BYTES - 65536)) as u64;
                l.CopyBufferRegion(&dst_def, off, &src_up, off, 65536);
                l.Close().map_err(|e| format!("Close: {e}"))?;
                raw_lists.push(Some(l.cast().unwrap()));
                allocs.push(a);
                lists.push(l);
            }

            println!("\n=== TEST 8C-1: BLACKWELL WDDM ExecuteCommandLists BATCHING (204 Lists on {adapter_name}) ===");
            println!("{:<12} | {:>10} | {:>10} | {:>10} | {:>8}", "Submits/f", "Lists/f", "CPU_ExecMs", "TotalMs", "Speedup");
            println!("{}", "-".repeat(62));
            let mut wddm_rows = Vec::new();
            let mut base_cpu = 0.0;
            for &subs in &[16usize, 8, 4, 2, 1] {
                let chunk = (NUM_LISTS + subs - 1) / subs;
                let mut cpu_sum = 0.0;
                let mut tot_sum = 0.0;
                const RUNS: usize = 60;
                for r in 0..(RUNS + 10) {
                    let t_all = Instant::now();
                    let t_cpu = Instant::now();
                    for sl in raw_lists.chunks(chunk) {
                        direct_q.ExecuteCommandLists(sl);
                    }
                    let cpu_ms = t_cpu.elapsed().as_secs_f64() * 1000.0;
                    fv += 1;
                    let _ = direct_q.Signal(&fence, fv);
                    if fence.GetCompletedValue() < fv {
                        let _ = fence.SetEventOnCompletion(fv, ev);
                        WaitForSingleObject(ev, INFINITE);
                    }
                    let tot_ms = t_all.elapsed().as_secs_f64() * 1000.0;
                    if r >= 10 {
                        cpu_sum += cpu_ms;
                        tot_sum += tot_ms;
                    }
                }
                let cpu_avg = cpu_sum / RUNS as f64;
                let tot_avg = tot_sum / RUNS as f64;
                if subs == 16 {
                    base_cpu = cpu_avg;
                }
                let sp = base_cpu / cpu_avg.max(0.001);
                println!("{:<12} | {:>10} | {:>8.3}ms | {:>8.3}ms | {:>7.2}x", subs, NUM_LISTS, cpu_avg, tot_avg, sp);
                wddm_rows.push(WddmBatchRow {
                    submits_per_frame: subs,
                    lists_per_frame: NUM_LISTS,
                    cpu_exec_ms: cpu_avg,
                    total_frame_ms: tot_avg,
                    speedup_vs_16: sp,
                });
            }

            // ---- TEST 8C-2: Dedicated COPY Queue (PCIe DMA Engine) vs DIRECT Queue (42 MiB) ----
            let d_alloc: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).map_err(|e| format!("{e}"))?;
            let d_list: ID3D12GraphicsCommandList = device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &d_alloc, None).map_err(|e| format!("{e}"))?;
            d_list.CopyBufferRegion(&dst_def, 0, &src_up, 0, COPY_BYTES as u64);
            d_list.Close().map_err(|e| format!("{e}"))?;
            let d_cl: ID3D12CommandList = d_list.cast().unwrap();

            let c_alloc: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_COPY).map_err(|e| format!("{e}"))?;
            let c_list: ID3D12GraphicsCommandList = device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_COPY, &c_alloc, None).map_err(|e| format!("{e}"))?;
            c_list.CopyBufferRegion(&dst_def, 0, &src_up, 0, COPY_BYTES as u64);
            c_list.Close().map_err(|e| format!("{e}"))?;
            let c_cl: ID3D12CommandList = c_list.cast().unwrap();

            let mut run_q = |q: &ID3D12CommandQueue, cl: &ID3D12CommandList| -> f64 {
                let mut sum = 0.0;
                for r in 0..40 {
                    let t0 = Instant::now();
                    q.ExecuteCommandLists(&[Some(cl.clone())]);
                    fv += 1;
                    let _ = q.Signal(&fence, fv);
                    if fence.GetCompletedValue() < fv {
                        let _ = fence.SetEventOnCompletion(fv, ev);
                        WaitForSingleObject(ev, INFINITE);
                    }
                    if r >= 10 {
                        sum += t0.elapsed().as_secs_f64() * 1000.0;
                    }
                }
                sum / 30.0
            };
            let direct_copy_ms = run_q(&direct_q, &d_cl);
            let copy_q_ms = run_q(&copy_q, &c_cl);
            println!(
                "\n=== TEST 8C-2: DEDICATED COPY QUEUE vs DIRECT QUEUE ({COPY_MB} MiB PCIe Upload) ===\nDIRECT Queue: {:.2} ms ({:.1} GB/s) | COPY Queue (DMA): {:.2} ms ({:.1} GB/s)",
                direct_copy_ms,
                (COPY_BYTES as f64) / (direct_copy_ms * 1e6),
                copy_q_ms,
                (COPY_BYTES as f64) / (copy_q_ms * 1e6)
            );
            let cq_res = CopyQueueResult {
                copy_mb: COPY_MB,
                direct_queue_ms: direct_copy_ms,
                copy_queue_ms: copy_q_ms,
            };

            // ---- TEST 8D: Xenia CopyDescriptorsSimple vs 9,913 CreateShaderResourceView (1M Tier-2 Heap!) ----
            const VIEWS: usize = 9_913; // exact measured indoor room mirrored views/frame!
            let gpu_heap: ID3D12DescriptorHeap = device
                .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                    NumDescriptors: 1_000_000,
                    Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                    NodeMask: 0,
                })
                .map_err(|e| format!("GPU 1M heap: {e}"))?;
            let cpu_heap: ID3D12DescriptorHeap = device
                .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                    NumDescriptors: 32_768,
                    Flags: D3D12_DESCRIPTOR_HEAP_FLAG_NONE,
                    NodeMask: 0,
                })
                .map_err(|e| format!("CPU staging heap: {e}"))?;
            let inc = device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV) as usize;
            let gpu_base = gpu_heap.GetCPUDescriptorHandleForHeapStart();
            let cpu_base = cpu_heap.GetCPUDescriptorHandleForHeapStart();
            let srv_desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
                Format: DXGI_FORMAT_UNKNOWN,
                ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
                Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                    Buffer: D3D12_BUFFER_SRV {
                        FirstElement: 0,
                        NumElements: 1024,
                        StructureByteStride: 64,
                        Flags: D3D12_BUFFER_SRV_FLAG_NONE,
                    },
                },
            };
            // Pre-populate non-shader-visible CPU cache once
            for k in 0..VIEWS {
                let mut h = cpu_base;
                h.ptr += k * inc;
                device.CreateShaderResourceView(&dst_def, Some(&srv_desc), h);
            }

            let mut desc_rows = Vec::new();
            // Method 1: 9,913 CreateShaderResourceView directly into 1M shader-visible heap (VIctory today)
            let t_m1 = Instant::now();
            for _ in 0..40 {
                for k in 0..VIEWS {
                    let mut h = gpu_base;
                    h.ptr += (50_000 + k) * inc;
                    device.CreateShaderResourceView(&dst_def, Some(&srv_desc), h);
                }
            }
            let m1_ms = t_m1.elapsed().as_secs_f64() * 1000.0 / 40.0;

            // Method 2: 9,913 individual CopyDescriptorsSimple(1, ...) from CPU cache (Xenia scattered pattern)
            let t_m2 = Instant::now();
            for _ in 0..40 {
                for k in 0..VIEWS {
                    let mut dst_h = gpu_base;
                    dst_h.ptr += (50_000 + k) * inc;
                    let mut src_h = cpu_base;
                    src_h.ptr += k * inc;
                    device.CopyDescriptorsSimple(1, dst_h, src_h, D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV);
                }
            }
            let m2_ms = t_m2.elapsed().as_secs_f64() * 1000.0 / 40.0;

            // Method 3: Batched CopyDescriptors (1 call for all 9,913 scattered descriptors!)
            let mut dst_starts = Vec::with_capacity(VIEWS);
            let mut src_starts = Vec::with_capacity(VIEWS);
            let ones = vec![1u32; VIEWS];
            for k in 0..VIEWS {
                let mut dh = gpu_base;
                dh.ptr += (50_000 + k) * inc;
                let mut sh = cpu_base;
                sh.ptr += k * inc;
                dst_starts.push(dh);
                src_starts.push(sh);
            }
            let t_m3 = Instant::now();
            for _ in 0..40 {
                device.CopyDescriptors(
                    VIEWS as u32,
                    dst_starts.as_ptr(),
                    Some(ones.as_ptr()),
                    VIEWS as u32,
                    src_starts.as_ptr(),
                    Some(ones.as_ptr()),
                    D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                );
            }
            let m3_ms = t_m3.elapsed().as_secs_f64() * 1000.0 / 40.0;

            // Method 4: Contiguous run CopyDescriptorsSimple(9913, ...) (ideal table copy!)
            let t_m4 = Instant::now();
            let mut dst_run = gpu_base;
            dst_run.ptr += 50_000 * inc;
            for _ in 0..40 {
                device.CopyDescriptorsSimple(VIEWS as u32, dst_run, cpu_base, D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV);
            }
            let m4_ms = t_m4.elapsed().as_secs_f64() * 1000.0 / 40.0;

            println!("\n=== TEST 8D: XENIA CopyDescriptors vs 9,913 CreateShaderResourceView (1M Tier-2 Heap) ===");
            for (name, ms) in [
                ("1. 9913x CreateSRV (VIctory)", m1_ms),
                ("2. 9913x CopyDescriptorsSimple(1)", m2_ms),
                ("3. 1x Batched CopyDescriptors(9913)", m3_ms),
                ("4. 1x Contiguous CopySimple(9913)", m4_ms),
            ] {
                let sp = m1_ms / ms.max(0.0001);
                println!("{:<36} | {:>7.3} ms | {:>7.2}x", name, ms, sp);
                desc_rows.push(DescBenchRow {
                    method: name.to_string(),
                    views_per_frame: VIEWS,
                    ms_mean: ms,
                    speedup_vs_create: sp,
                });
            }

            let _ = CloseHandle(ev);
            Ok((adapter_name, wddm_rows, cq_res, desc_rows))
        }
    }

    pub fn run_exp008(json_out: Option<&str>) -> Result<(), String> {
        let vp_bridge = bench_vp_bridge()?;
        let cache_tlb = bench_cache_and_tlb();
        let (adapter, wddm_batch, copy_queue, desc_bench) = bench_d3d12_laws()?;
        if let Some(path) = json_out {
            let rep = Exp008Report {
                adapter,
                vp_bridge,
                cache_tlb,
                wddm_batch,
                copy_queue,
                desc_bench,
            };
            std::fs::write(path, serde_json::to_string_pretty(&rep).unwrap()).map_err(|e| format!("write: {e}"))?;
            println!("\nWrote EXP-008 JSON report to {path}");
        }
        Ok(())
    }
}
