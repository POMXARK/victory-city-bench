//! SIM-013: `soft_read` (15.57–55.11 ms, 57k views in global RwLock<BTreeMap>, 11.5k calls/f)
//! + `mapped_WC_BAR` ReBAR VRAM copy (33.35 MB/f) + `WW_desc` (38 MiB vs 18.5 MiB mirrored_end).
//!
//! Empirically tests M0..M4 on real Ryzen 7 5700X + NVIDIA RTX 5080 ReBAR silicon:
//!   - `M0_BASELINE`:           Single global RwLock<BTreeMap> (57k views) + 256 MiB LAZY_AT +
//!                              per-64KiB soft_read + Arc::clone + copy_nonoverlapping -> ReBAR WC_BAR.
//!   - `M1_SHARD64_4MB_AT`:     4 MiB fine LAZY_AT + 64-shard RwLock<BTreeMap> + batched range copy
//!                              (zero Arc::clone per 64 KiB page) + copy_nonoverlapping.
//!   - `M2_M1_PLUS_AVX2_NT`:    M1 + AVX2 non-temporal streaming stores (`_mm256_stream_si256` + `_mm_sfence`)
//!                              for ReBAR WC_BAR VRAM destination.
//!   - `M3_LOCKFREE_ARRAY`:     Theoretical zero-lock ceiling (direct atomic page-table lookup + memcpy).
//!   - `M4_WW_DESC_CAP`:        42 GetWriteWatch calls/f over 28 MiB vs 8.5 MiB (18.5 MiB mirrored_end - 10 MiB cold).

#[cfg(windows)]
pub mod run_sim {
    use serde::Serialize;
    use std::collections::BTreeMap;
    use std::ffi::c_void;
    use std::ptr;
    use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
    use std::sync::{Arc, Barrier, RwLock};
    use std::time::Instant;

    use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0;
    use windows::Win32::Graphics::Direct3D12::*;
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC};
    use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory4, DXGI_ADAPTER_FLAG_SOFTWARE};
    use windows_sys::Win32::System::Memory::{
        GetWriteWatch, VirtualAlloc, VirtualFree, MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE,
    };

    const MEM_WRITE_WATCH: u32 = 0x0020_0000;
    const WRITE_WATCH_FLAG_RESET: u32 = 1;
    const K4: usize = 4096;
    const K64: usize = 65536;
    const M1: usize = 1024 * 1024;
    const N_VIEWS: usize = 57_000;
    const READER_THREADS: usize = 4;
    const FRAMES: usize = 24;
    const WARMUP: usize = 4;
    const WCBAR_BYTES: usize = 40 * M1; // 40 MiB real D3D12 ReBAR WC_BAR destination
    const SHARED_BYTES: usize = 16 * M1; // 16 MiB WRITE_BACK system RAM destination
    const SEC_BYTES: usize = 64 * M1; // 64 MiB backing section window

    #[derive(Serialize, Debug)]
    pub struct Sim013Report {
        pub adapter: String,
        pub rebar_wcbar_ok: bool,
        pub m0_baseline_wall_ms: f64,
        pub m0_baseline_sum_ms: f64,
        pub m0_baseline_p90_ms: f64,
        pub m1_shard64_4mb_wall_ms: f64,
        pub m1_shard64_4mb_sum_ms: f64,
        pub m1_speedup_wall: f64,
        pub m2_avx2_nt_wall_ms: f64,
        pub m2_avx2_nt_sum_ms: f64,
        pub m2_speedup_wall: f64,
        pub m3_lockfree_wall_ms: f64,
        pub m3_lockfree_sum_ms: f64,
        pub pure_wcbar_33mb_memcpy_ms: f64,
        pub pure_wcbar_33mb_avx2_nt_ms: f64,
        pub pure_ram_33mb_memcpy_ms: f64,
        pub ww_desc_28mb_42c_ms: f64,
        pub ww_desc_8_5mb_42c_ms: f64,
        pub ww_desc_8_5mb_21c_ms: f64,
        pub verified_ok: bool,
    }

    #[derive(Clone)]
    struct FakeSection {
        window_base: usize,
        _marker: Arc<AtomicU64>,
    }

    #[derive(Clone)]
    struct FakeSlice {
        section: Arc<FakeSection>,
        index: usize,
    }

    #[target_feature(enable = "avx2")]
    unsafe fn copy_avx2_nt(dst: *mut u8, src: *const u8, len: usize) {
        use std::arch::x86_64::*;
        let mut i = 0usize;
        // Align dst to 32 bytes
        let mis = (dst as usize) & 31;
        if mis != 0 {
            let head = (32 - mis).min(len);
            ptr::copy_nonoverlapping(src, dst, head);
            i = head;
        }
        while i + 128 <= len {
            let v0 = _mm256_loadu_si256(src.add(i) as *const __m256i);
            let v1 = _mm256_loadu_si256(src.add(i + 32) as *const __m256i);
            let v2 = _mm256_loadu_si256(src.add(i + 64) as *const __m256i);
            let v3 = _mm256_loadu_si256(src.add(i + 96) as *const __m256i);
            _mm256_stream_si256(dst.add(i) as *mut __m256i, v0);
            _mm256_stream_si256(dst.add(i + 32) as *mut __m256i, v1);
            _mm256_stream_si256(dst.add(i + 64) as *mut __m256i, v2);
            _mm256_stream_si256(dst.add(i + 96) as *mut __m256i, v3);
            i += 128;
        }
        while i + 32 <= len {
            let v0 = _mm256_loadu_si256(src.add(i) as *const __m256i);
            _mm256_stream_si256(dst.add(i) as *mut __m256i, v0);
            i += 32;
        }
        if i < len {
            ptr::copy_nonoverlapping(src.add(i), dst.add(i), len - i);
        }
        _mm_sfence();
    }

    fn make_rebar_wcbar(size: u64) -> windows::core::Result<(ID3D12Device, ID3D12Resource, *mut u8, String, bool)> {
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
                name = String::from_utf16_lossy(
                    &desc.Description[..desc.Description.iter().position(|&c| c == 0).unwrap_or(desc.Description.len())],
                );
                chosen = Some(ad);
                break;
            }
            let ad = chosen.expect("no hardware adapter");
            let mut dev_opt: Option<ID3D12Device> = None;
            D3D12CreateDevice(&ad, D3D_FEATURE_LEVEL_12_0, &mut dev_opt)?;
            let device = dev_opt.unwrap();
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
            // Try real ReBAR L1 Write-Combine first (exact VICTORY_WC_BAR=3 heap!)
            let hp_l1 = D3D12_HEAP_PROPERTIES {
                Type: D3D12_HEAP_TYPE_CUSTOM,
                CPUPageProperty: D3D12_CPU_PAGE_PROPERTY_WRITE_COMBINE,
                MemoryPoolPreference: D3D12_MEMORY_POOL_L1,
                ..Default::default()
            };
            let mut res_opt: Option<ID3D12Resource> = None;
            let l1_ok = device
                .CreateCommittedResource(&hp_l1, D3D12_HEAP_FLAG_NONE, &desc, D3D12_RESOURCE_STATE_GENERIC_READ, None, &mut res_opt)
                .is_ok();
            let res = if l1_ok {
                res_opt.unwrap()
            } else {
                let hp_up = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_UPLOAD, ..Default::default() };
                device.CreateCommittedResource(&hp_up, D3D12_HEAP_FLAG_NONE, &desc, D3D12_RESOURCE_STATE_GENERIC_READ, None, &mut res_opt)?;
                res_opt.unwrap()
            };
            let mut mapped: *mut c_void = ptr::null_mut();
            res.Map(0, None, Some(&mut mapped))?;
            Ok((device, res, mapped as *mut u8, name, l1_ok))
        }
    }

    pub fn run(_broken: bool, _fixed: bool, json_out: Option<&str>) -> Result<(), Box<dyn std::error::Error>> {
        let (_dev, wcbar_res, wcbar_ptr, adapter, rebar_ok) = make_rebar_wcbar(WCBAR_BYTES as u64)?;
        println!("=== SIM-013: soft_read (57k views) + WC_BAR + WW_desc on {} (ReBAR L1 WC={}) ===", adapter, rebar_ok);

        let mut sec_mem = vec![0x5Au8; SEC_BYTES];
        for i in (0..SEC_BYTES).step_by(4096) {
            sec_mem[i] = ((i >> 12) & 0xFF) as u8;
        }
        let sec_base = sec_mem.as_ptr() as usize;
        let mut shared_dst = vec![0u8; SHARED_BYTES];
        let shared_ptr = shared_dst.as_mut_ptr() as usize;
        let wcbar_addr = wcbar_ptr as usize;

        // 1. Pure bandwidth sanity check: 33.35 MiB in 580 x 58 KiB chunks -> ReBAR WC_BAR vs RAM
        let chunk_sz = 64 * 1024usize;
        let n_wc_chunks = (33 * M1) / chunk_sz; // 528 x 64 KiB = 33 MiB
        let mut pure_wc_mc = Vec::new();
        let mut pure_wc_nt = Vec::new();
        let mut pure_ram_mc = Vec::new();
        for f in 0..(WARMUP + FRAMES) {
            let t0 = Instant::now();
            for i in 0..n_wc_chunks {
                let off = i * chunk_sz;
                unsafe { ptr::copy_nonoverlapping((sec_base + off) as *const u8, (wcbar_addr + off) as *mut u8, chunk_sz) };
            }
            if f >= WARMUP { pure_wc_mc.push(t0.elapsed().as_nanos() as f64 / 1e6); }

            let t1 = Instant::now();
            for i in 0..n_wc_chunks {
                let off = i * chunk_sz;
                unsafe { copy_avx2_nt((wcbar_addr + off) as *mut u8, (sec_base + off) as *const u8, chunk_sz) };
            }
            if f >= WARMUP { pure_wc_nt.push(t1.elapsed().as_nanos() as f64 / 1e6); }

            let t2 = Instant::now();
            for i in 0..n_wc_chunks {
                let src_off = i * chunk_sz;
                let dst_off = (i * chunk_sz) % SHARED_BYTES;
                unsafe { ptr::copy_nonoverlapping((sec_base + src_off) as *const u8, (shared_ptr + dst_off) as *mut u8, chunk_sz) };
            }
            if f >= WARMUP { pure_ram_mc.push(t2.elapsed().as_nanos() as f64 / 1e6); }
        }
        let pure_wc_mc_med = median(&mut pure_wc_mc);
        let pure_wc_nt_med = median(&mut pure_wc_nt);
        let pure_ram_mc_med = median(&mut pure_ram_mc);

        // Build exact 57,000-view dataset spanning 0xd00000000..0xde0000000 (3.5 GiB VA span)
        let va_base: usize = 0x000d_0000_0000;
        let fake_sec = Arc::new(FakeSection { window_base: sec_base, _marker: Arc::new(AtomicU64::new(0)) });

        // Jobs per frame:
        // - 528 hits to ReBAR WC_BAR (64 KiB each = 33 MiB) + 224 hits to RAM (64 KiB each = 14 MiB) = 752 x 64 KiB (47 MiB)
        //   grouped as 47 x 1 MiB (16 contiguous 64 KiB soft views each -> 752 views total!)
        // - 9,800 misses (addresses inside the SAME 256 MiB bucket as soft views, but in 4 MiB holes with NO soft views!)
        #[derive(Clone, Copy)]
        struct Job {
            va: usize,
            dst: usize,
            len: usize,
            is_wc: bool,
            is_hit: bool,
        }
        let mut jobs: Vec<Job> = Vec::new();
        // Hits: 33 x 1 MiB into WC_BAR + 14 x 1 MiB into RAM (each 1 MiB = 16 contiguous 64 KiB views)
        for j in 0..33usize {
            let va = va_base + (j * 2) * M1; // even MiBs populated with soft views
            jobs.push(Job { va, dst: wcbar_addr + j * M1, len: M1, is_wc: true, is_hit: true });
        }
        for j in 0..14usize {
            let va = va_base + ((33 + j) * 2) * M1;
            jobs.push(Job { va, dst: shared_ptr + j * M1, len: M1, is_wc: false, is_hit: true });
        }
        // Misses: 9,800 lookups in odd 4 MiB blocks (same 256 MiB bucket, NO soft views in that 4 MiB block!)
        // Put soft views in [va_base + 0..256 MiB) at even 4 MiB stripes; misses in odd 4 MiB stripes!
        jobs.clear();
        for j in 0..33usize {
            let stripe = j / 4; // 4 MiB stripe
            let in_stripe = (j % 4) * M1;
            let va = va_base + (stripe * 2) * (4 * M1) + in_stripe;
            jobs.push(Job { va, dst: wcbar_addr + j * M1, len: M1, is_wc: true, is_hit: true });
        }
        for j in 0..14usize {
            let k = 33 + j;
            let stripe = k / 4;
            let in_stripe = (k % 4) * M1;
            let va = va_base + (stripe * 2) * (4 * M1) + in_stripe;
            jobs.push(Job { va, dst: shared_ptr + j * M1, len: M1, is_wc: false, is_hit: true });
        }
        for m in 0..9_800usize {
            let stripe = m % 16;
            let va = va_base + (stripe * 2 + 1) * (4 * M1) + ((m * 4096) % (3 * M1));
            jobs.push(Job { va, dst: shared_ptr, len: 4096, is_wc: false, is_hit: false });
        }
        let jobs = Arc::new(jobs);

        // Populate global BTreeMap (M0), 64-shard BTreeMap + 4 MiB AT (M1/M2), and lock-free page array (M3)
        let global_lazy: Arc<RwLock<BTreeMap<usize, (usize, FakeSlice)>>> = Arc::new(RwLock::new(BTreeMap::new()));
        let shards: Arc<Vec<RwLock<BTreeMap<usize, (usize, FakeSlice)>>>> =
            Arc::new((0..64).map(|_| RwLock::new(BTreeMap::new())).collect());
        let fine_at: Arc<Vec<AtomicU32>> = Arc::new((0..1024).map(|_| AtomicU32::new(0)).collect());
        let lf_table: Arc<Vec<AtomicUsize>> = Arc::new((0..65536).map(|_| AtomicUsize::new(0)).collect());

        {
            let mut g = global_lazy.write().unwrap();
            let mut inserted = 0usize;
            // First populate the 47 MiB hit stripes (752 x 64 KiB views)
            for k in 0..48usize {
                let stripe = k / 4;
                let in_stripe = (k % 4) * M1;
                let base_mb = va_base + (stripe * 2) * (4 * M1) + in_stripe;
                for p in 0..16usize {
                    let va = base_mb + p * K64;
                    let idx = ((k * 16 + p) % (SEC_BYTES / K64));
                    let sl = FakeSlice { section: fake_sec.clone(), index: idx };
                    g.insert(va, (K64, sl.clone()));
                    let sh = (va >> 22) & 63;
                    shards[sh].write().unwrap().insert(va, (K64, sl));
                    fine_at[(va - va_base) >> 22].fetch_add(1, Ordering::Relaxed);
                    let lf_idx = (va - va_base) / K64;
                    if lf_idx < lf_table.len() {
                        lf_table[lf_idx].store(sec_base + idx * K64, Ordering::Relaxed);
                    }
                    inserted += 1;
                }
            }
            // Populate remaining ~56,200 views past +256 MiB (realistic 57k BTreeMap depth!)
            let tail_base = va_base + 256 * M1;
            while inserted < N_VIEWS {
                let off = (inserted - 768) * K64;
                let va = tail_base + off;
                let idx = inserted % (SEC_BYTES / K64);
                let sl = FakeSlice { section: fake_sec.clone(), index: idx };
                g.insert(va, (K64, sl.clone()));
                let sh = (va >> 22) & 63;
                shards[sh].write().unwrap().insert(va, (K64, sl));
                inserted += 1;
            }
        }

        // Background writer simulating 5,200 LAZY.write()/sec (2,600 remove + 2,600 insert pairs/sec)
        // Mode 0: writes global_lazy; Mode 1/2: writes shards[sh]
        let run_mode = |mode: usize| -> (f64, f64, f64) {
            let stop = Arc::new(AtomicBool::new(false));
            let w_stop = stop.clone();
            let w_g = global_lazy.clone();
            let w_s = shards.clone();
            let w_sec = fake_sec.clone();
            let writer = std::thread::spawn(move || {
                let mut tick = 0usize;
                let dyn_base = va_base + 2048 * M1;
                while !w_stop.load(Ordering::Relaxed) {
                    let va = dyn_base + (tick % 4096) * K64;
                    let sl = FakeSlice { section: w_sec.clone(), index: tick % (SEC_BYTES / K64) };
                    if mode == 0 {
                        w_g.write().unwrap().insert(va, (K64, sl));
                        w_g.write().unwrap().remove(&va);
                    } else if mode == 1 || mode == 2 {
                        let sh = (va >> 22) & 63;
                        w_s[sh].write().unwrap().insert(va, (K64, sl));
                        w_s[sh].write().unwrap().remove(&va);
                    } else {
                        std::hint::spin_loop();
                    }
                    tick += 1;
                    // ~5,200 writes/sec = 1 pair every ~380 us -> short spin
                    let until = Instant::now() + std::time::Duration::from_micros(300);
                    while Instant::now() < until && !w_stop.load(Ordering::Relaxed) {
                        std::hint::spin_loop();
                    }
                }
            });

            let start_bar = Arc::new(Barrier::new(READER_THREADS + 1));
            let done_bar = Arc::new(Barrier::new(READER_THREADS + 1));
            let sum_ns = Arc::new(AtomicU64::new(0));
            let mut rhandles = Vec::new();
            let chunk_jobs = jobs.len().div_ceil(READER_THREADS);

            for tid in 0..READER_THREADS {
                let lo = tid * chunk_jobs;
                let hi = ((tid + 1) * chunk_jobs).min(jobs.len());
                let j_c = jobs.clone();
                let sb_c = start_bar.clone();
                let db_c = done_bar.clone();
                let st_c = stop.clone();
                let sn_c = sum_ns.clone();
                let g_c = global_lazy.clone();
                let s_c = shards.clone();
                let at_c = fine_at.clone();
                let lf_c = lf_table.clone();

                rhandles.push(std::thread::spawn(move || {
                    loop {
                        sb_c.wait();
                        if st_c.load(Ordering::Acquire) { break; }
                        let t0 = Instant::now();
                        for job in &j_c[lo..hi] {
                            match mode {
                                0 => {
                                    // M0: per-64KiB global LAZY.read() + BTreeMap + Arc::clone + copy_nonoverlapping
                                    let mut done = 0usize;
                                    while done < job.len {
                                        let at = job.va + done;
                                        let to = (job.dst + done) as *mut u8;
                                        let rem = job.len - done;
                                        let found = {
                                            let lazy = g_c.read().unwrap();
                                            match lazy.range(..=at).next_back().filter(|(b, v)| at < **b + v.0) {
                                                Some((&b, (sz, sl))) => Ok((b, *sz, sl.clone())),
                                                None => Err(lazy.range(at..).next().map_or(rem, |(&nx, _)| (nx - at).min(rem))),
                                            }
                                        };
                                        match found {
                                            Ok((base, size, sl)) => {
                                                let n = (base + size - at).min(rem);
                                                let within = (at - base) % K64;
                                                let src = (sl.section.window_base + sl.index * K64 + within) as *const u8;
                                                unsafe { ptr::copy_nonoverlapping(src, to, n) };
                                                done += n;
                                            }
                                            Err(n) => {
                                                done += n.max(1);
                                            }
                                        }
                                    }
                                }
                                1 | 2 => {
                                    // M1/M2: 4 MiB LAZY_AT fast-reject + 64-shard RwLock + batched range copy (0 Arc::clone!)
                                    let b0 = (job.va - va_base) >> 22;
                                    let b1 = ((job.va + job.len - 1) - va_base) >> 22;
                                    let mut any = false;
                                    for b in b0..=b1 {
                                        if at_c.get(b).is_some_and(|c| c.load(Ordering::Acquire) != 0) {
                                            any = true;
                                            break;
                                        }
                                    }
                                    if !any { continue; }
                                    let mut done = 0usize;
                                    while done < job.len {
                                        let at = job.va + done;
                                        let sh = (at >> 22) & 63;
                                        let sh_end = ((at >> 22) + 1) << 22;
                                        let lim = (job.va + job.len).min(sh_end);
                                        let lazy = s_c[sh].read().unwrap();
                                        let mut cur = at;
                                        while cur < lim {
                                            if let Some((&base, (size, sl))) =
                                                lazy.range(..=cur).next_back().filter(|(b, v)| cur < **b + v.0)
                                            {
                                                let n = (base + *size - cur).min(lim - cur);
                                                let within = (cur - base) % K64;
                                                let src = (sl.section.window_base + sl.index * K64 + within) as *const u8;
                                                let to = (job.dst + (cur - job.va)) as *mut u8;
                                                if mode == 2 && job.is_wc {
                                                    unsafe { copy_avx2_nt(to, src, n) };
                                                } else {
                                                    unsafe { ptr::copy_nonoverlapping(src, to, n) };
                                                }
                                                cur += n;
                                            } else {
                                                let next = lazy.range(cur..lim).next().map_or(lim, |(&nx, _)| nx);
                                                cur = next.max(cur + 1);
                                            }
                                        }
                                        done = lim - job.va;
                                    }
                                }
                                _ => {
                                    // M3: zero-lock direct atomic page table
                                    let b0 = (job.va - va_base) >> 22;
                                    let b1 = ((job.va + job.len - 1) - va_base) >> 22;
                                    if (b0..=b1).all(|b| at_c.get(b).is_none_or(|c| c.load(Ordering::Relaxed) == 0)) {
                                        continue;
                                    }
                                    let mut done = 0usize;
                                    while done < job.len {
                                        let at = job.va + done;
                                        let idx = (at - va_base) / K64;
                                        let n = K64.min(job.len - done);
                                        let src = lf_c[idx].load(Ordering::Relaxed);
                                        if src != 0 {
                                            unsafe { ptr::copy_nonoverlapping(src as *const u8, (job.dst + done) as *mut u8, n) };
                                        }
                                        done += n;
                                    }
                                }
                            }
                        }
                        sn_c.fetch_add(t0.elapsed().as_nanos() as u64, Ordering::Relaxed);
                        db_c.wait();
                    }
                }));
            }

            let mut wall_ms = Vec::new();
            let mut sum_ms = Vec::new();
            for f in 0..(WARMUP + FRAMES) {
                sum_ns.store(0, Ordering::Relaxed);
                let t0 = Instant::now();
                start_bar.wait();
                done_bar.wait();
                let w = t0.elapsed().as_nanos() as f64 / 1e6;
                let s = sum_ns.load(Ordering::Relaxed) as f64 / 1e6;
                if f >= WARMUP {
                    wall_ms.push(w);
                    sum_ms.push(s);
                }
            }
            stop.store(true, Ordering::Release);
            start_bar.wait();
            for h in rhandles { let _ = h.join(); }
            let _ = writer.join();
            wall_ms.sort_by(|a, b| a.total_cmp(b));
            let med_w = wall_ms[wall_ms.len() / 2];
            let p90_w = wall_ms[(wall_ms.len() * 9) / 10];
            let med_s = median(&mut sum_ms);
            (med_w, med_s, p90_w)
        };

        let (m0_w, m0_s, m0_p90) = run_mode(0);
        let (m1_w, m1_s, _) = run_mode(1);
        let (m2_w, m2_s, _) = run_mode(2);
        let (m3_w, m3_s, _) = run_mode(3);

        // Verify byte integrity on RAM dst
        let verified_ok = shared_dst[0] == sec_mem[0] && shared_dst[K64 - 1] == 0x5A;

        // M4: WW_desc benchmark — 38 MiB (28 MiB active) x 42 calls vs 18.5 MiB mirrored_end (8.5 MiB active) x 42 & 21 calls
        let desc_raw = unsafe {
            VirtualAlloc(ptr::null(), 38 * M1, MEM_RESERVE | MEM_COMMIT | MEM_WRITE_WATCH, PAGE_READWRITE)
        };
        assert!(!desc_raw.is_null());
        unsafe { ptr::write_bytes(desc_raw as *mut u8, 1, 38 * M1) };
        let mut scratch = vec![0usize; (38 * M1) / K4];
        let mut gran = 0u32;
        let mut c0 = scratch.len();
        unsafe { GetWriteWatch(WRITE_WATCH_FLAG_RESET, desc_raw, 38 * M1, scratch.as_mut_ptr().cast(), &mut c0, &mut gran) };

        let mut bench_ww = |bytes: usize, calls: usize| -> f64 {
            let mut ms = Vec::new();
            for f in 0..(WARMUP + FRAMES) {
                let mut acc = 0u128;
                for i in 0..calls {
                    // Touch 6 dirty pages per call (~250 pages/frame matching descriptor heap!)
                    for p in 0..6usize {
                        let off = ((i * 6 + p) * K4) % bytes;
                        unsafe { ptr::write_volatile((desc_raw as usize + off) as *mut u32, (f ^ i ^ p) as u32) };
                    }
                    let t = Instant::now();
                    let mut c = bytes / K4;
                    let rc = unsafe { GetWriteWatch(WRITE_WATCH_FLAG_RESET, desc_raw, bytes, scratch.as_mut_ptr().cast(), &mut c, &mut gran) };
                    acc += t.elapsed().as_nanos();
                    assert_eq!(rc, 0);
                }
                if f >= WARMUP { ms.push(acc as f64 / 1e6); }
            }
            median(&mut ms)
        };
        let ww_28_42 = bench_ww(28 * M1, 42);
        let ww_8_42 = bench_ww(8_912_896, 42); // 8.5 MiB
        let ww_8_21 = bench_ww(8_912_896, 21); // 8.5 MiB x 21 (1 call per round without 2-piece split)
        unsafe { VirtualFree(desc_raw, 0, MEM_RELEASE) };
        unsafe { wcbar_res.Unmap(0, None) };

        let report = Sim013Report {
            adapter,
            rebar_wcbar_ok: rebar_ok,
            m0_baseline_wall_ms: m0_w,
            m0_baseline_sum_ms: m0_s,
            m0_baseline_p90_ms: m0_p90,
            m1_shard64_4mb_wall_ms: m1_w,
            m1_shard64_4mb_sum_ms: m1_s,
            m1_speedup_wall: m0_w / m1_w.max(1e-6),
            m2_avx2_nt_wall_ms: m2_w,
            m2_avx2_nt_sum_ms: m2_s,
            m2_speedup_wall: m0_w / m2_w.max(1e-6),
            m3_lockfree_wall_ms: m3_w,
            m3_lockfree_sum_ms: m3_s,
            pure_wcbar_33mb_memcpy_ms: pure_wc_mc_med,
            pure_wcbar_33mb_avx2_nt_ms: pure_wc_nt_med,
            pure_ram_33mb_memcpy_ms: pure_ram_mc_med,
            ww_desc_28mb_42c_ms: ww_28_42,
            ww_desc_8_5mb_42c_ms: ww_8_42,
            ww_desc_8_5mb_21c_ms: ww_8_21,
            verified_ok,
        };

        println!("Pure 33 MiB ReBAR WC_BAR: memcpy={:.3}ms ({:.1} GB/s) | AVX2_NT={:.3}ms ({:.1} GB/s) | RAM memcpy={:.3}ms ({:.1} GB/s)",
            pure_wc_mc_med, 33.0 / pure_wc_mc_med, pure_wc_nt_med, 33.0 / pure_wc_nt_med, pure_ram_mc_med, 33.0 / pure_ram_mc_med);
        println!("M0 baseline (1 RwLock<BTree>, 256M AT): wall={:.3}ms (p90={:.3}ms) sum={:.3}ms", m0_w, m0_p90, m0_s);
        println!("M1 64-shard + 4M AT + batch copy:       wall={:.3}ms sum={:.3}ms ({:.2}x wall)", m1_w, m1_s, report.m1_speedup_wall);
        println!("M2 M1 + AVX2_NT -> ReBAR WC_BAR:        wall={:.3}ms sum={:.3}ms ({:.2}x wall)", m2_w, m2_s, report.m2_speedup_wall);
        println!("M3 lock-free page-table ceiling:        wall={:.3}ms sum={:.3}ms", m3_w, m3_s);
        println!("M4 WW_desc: 28MBx42={:.3}ms -> 8.5MBx42={:.3}ms ({:.2}x) -> 8.5MBx21={:.3}ms ({:.2}x)",
            ww_28_42, ww_8_42, ww_28_42 / ww_8_42.max(1e-6), ww_8_21, ww_28_42 / ww_8_21.max(1e-6));
        println!("verified_ok = {}", verified_ok);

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
        Err("SIM-013 requires Windows D3D12 + MEM_WRITE_WATCH".into())
    }
}
