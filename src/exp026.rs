//! EXP-026: Calibrated Silicon Proof for #3 `GetWriteWatch` (`9.51 ms/f`) & #4 `card_before` (`4.95 ms/f`)
//! (RTX 5080 + Ryzen 7 5700X, Persistent Pools + 14-Thread Background Contention + `missed_pages == 0`):
//!
//! - Part A (`GetWriteWatch` Parallel Scaling & Gap-Coalescing Law):
//!   16 x 80 MiB = 1,280 MiB real `MEM_PRIVATE | MEM_COMMIT | MEM_WRITE_WATCH` reservations
//!   matching EXP-025 live telemetry (332 sparse ranges/f over 1,287 MB, ~1,500 dirty 4 KiB pages/f).
//!   Measures BOTH `GetWriteWatch(WRITE_WATCH_FLAG_RESET)` wall time AND next-frame guest write time
//!   across 1T / 2T / 4T / 6T and gap = 512 KiB / 2 MiB / 8 MiB / 32 MiB under bg=0 and bg=14!
//!
//! - Part B (`card_before` D3D12 `sync_rec + sync_exec + check_rec` = 4.95 ms/f):
//!   16 submits/f on real RTX 5080 D3D12 Direct Queue:
//!     C1) Current: serial sync_rec -> ExecuteCommandLists([sync]) -> check_rec -> ExecuteCommandLists([check])
//!     C2) Merged WDDM submit: serial sync_rec -> check_rec -> ONE ExecuteCommandLists([sync, check])
//!     C3) Parallel 2T record + merged submit: sync_rec (T0) || check_rec (T1) -> ONE ExecuteCommandLists([sync, check])

#[cfg(windows)]
pub mod win_exp026 {
    use serde::Serialize;
    use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
    use std::sync::{Arc, Condvar, Mutex};
    use std::time::Instant;

    use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0;
    use windows::Win32::Graphics::Direct3D12::*;
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC};
    use windows::Win32::Graphics::Dxgi::{
        CreateDXGIFactory1, IDXGIFactory4, DXGI_ADAPTER_FLAG_SOFTWARE,
    };
    use windows_sys::Win32::System::Memory::{
        GetWriteWatch, VirtualAlloc, VirtualFree, MEM_COMMIT, MEM_RELEASE, MEM_RESERVE,
        PAGE_READWRITE,
    };

    const MEM_WRITE_WATCH: u32 = 0x0020_0000;
    const WRITE_WATCH_FLAG_RESET: u32 = 1;
    const NUM_RES: usize = 16;
    const RES_BYTES: usize = 80 << 20; // 16 * 80 MiB = 1,280 MiB (matches EXP-025 1,287 MB!)
    const KPAGE: usize = 4096;
    const SUB_RANGES_PER_RES: usize = 21; // 16 * 21 = 336 sparse ranges/f (matches EXP-025 332!)
    const DIRTY_PAGES_PER_FRAME: usize = 1536; // matches EXP-025 1,500-1,565 dirty 4 KiB pages/f!

    #[derive(Serialize, Debug, Clone)]
    pub struct WriteWatchRow {
        pub variant: String,
        pub bg_threads: usize,
        pub threads: usize,
        pub gap_kb: usize,
        pub calls_per_frame: usize,
        pub ww_ms_per_frame: f64,
        pub p90_ms: f64,
        pub guest_write_ms: f64,
        pub total_ms: f64,
        pub speedup_ww: f64,
        pub speedup_total: f64,
        pub dirty_found_per_frame: f64,
        pub verified_ok: bool,
    }

    #[derive(Serialize, Debug, Clone)]
    pub struct CardBeforeRow {
        pub variant: String,
        pub bg_threads: usize,
        pub ms_per_frame: f64,
        pub p90_ms: f64,
        pub speedup_vs_base: f64,
        pub exec_calls_per_frame: usize,
    }

    #[derive(Serialize, Debug)]
    pub struct Exp026Report {
        pub adapter: String,
        pub part_a_write_watch: Vec<WriteWatchRow>,
        pub part_b_card_before: Vec<CardBeforeRow>,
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
                    let mut buf = vec![(t as u64).wrapping_add(1); 8192];
                    let mut idx = t * 13;
                    let mut acc = 0u64;
                    while !s.load(Ordering::Relaxed) {
                        for _ in 0..512 {
                            idx = (idx + 7) & 8191;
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

    fn run_part_a(bg_threads: usize) -> Vec<WriteWatchRow> {
        let _bg = if bg_threads > 0 {
            Some(BgContention::start(bg_threads))
        } else {
            None
        };

        // Allocate 16 x 80 MiB = 1,280 MiB MEM_WRITE_WATCH reservations & commit/touch all pages
        let mut bases: Vec<usize> = Vec::with_capacity(NUM_RES);
        for r in 0..NUM_RES {
            let p = unsafe {
                VirtualAlloc(
                    std::ptr::null(),
                    RES_BYTES,
                    MEM_RESERVE | MEM_COMMIT | MEM_WRITE_WATCH,
                    PAGE_READWRITE,
                )
            };
            assert!(!p.is_null(), "VirtualAlloc MEM_WRITE_WATCH failed for res {r}");
            // Touch 1 byte per 64 KiB to commit cleanly, then reset watch bits
            unsafe {
                std::ptr::write_bytes(p as *mut u8, 0, RES_BYTES);
            }
            bases.push(p as usize);
        }

        // Build 336 sparse sub-ranges across the 16 reservations:
        // Within each 80 MiB reservation, 21 ranges of ~1.5 MiB separated by ~2.3 MiB gaps
        // -> gap=512 KiB keeps all 336 separate; gap=2 MiB merges ~half; gap=8 MiB merges to 16!
        let mut raw_ranges: Vec<(usize, usize, usize)> = Vec::new(); // (res_idx, offset, len)
        for r in 0..NUM_RES {
            let mut off = 0usize;
            for s in 0..SUB_RANGES_PER_RES {
                let len = (1024 + ((r * 3 + s * 7) % 1024)) << 10; // 1.0..2.0 MiB
                let gap = (1536 + ((r * 5 + s * 11) % 1536)) << 10; // 1.5..3.0 MiB
                if off + len <= RES_BYTES {
                    raw_ranges.push((r, off, len));
                }
                off += len + gap;
            }
        }

        // Coalesce helper per reservation for a given gap_bytes
        let build_calls = |gap_bytes: usize| -> Vec<(usize, usize)> {
            let mut out: Vec<(usize, usize)> = Vec::new();
            for r in 0..NUM_RES {
                let base = bases[r];
                let mut cur: Option<(usize, usize)> = None;
                for &(rr, off, len) in &raw_ranges {
                    if rr != r {
                        continue;
                    }
                    let a = base + off;
                    let b = a + len;
                    match cur {
                        Some((ca, cb)) if a <= cb + gap_bytes => {
                            cur = Some((ca, cb.max(b)));
                        }
                        Some((ca, cb)) => {
                            out.push((ca, cb - ca));
                            cur = Some((a, b));
                        }
                        None => cur = Some((a, b)),
                    }
                }
                if let Some((ca, cb)) = cur {
                    out.push((ca, cb - ca));
                }
            }
            out
        };

        // Precompute exact 1,536 dirty page addresses per frame (inside the raw_ranges!)
        let mut dirty_addrs: Vec<usize> = Vec::with_capacity(DIRTY_PAGES_PER_FRAME);
        for i in 0..DIRTY_PAGES_PER_FRAME {
            let (r, off, len) = raw_ranges[i % raw_ranges.len()];
            let pages_in_range = len / KPAGE;
            let p_idx = ((i / raw_ranges.len()) * 17) % pages_in_range;
            dirty_addrs.push(bases[r] + off + p_idx * KPAGE);
        }
        dirty_addrs.sort_unstable();
        dirty_addrs.dedup();
        let expected_dirty = dirty_addrs.len();

        #[derive(Clone, Copy)]
        struct WwCfg {
            name: &'static str,
            threads: usize,
            gap_kb: usize,
        }
        let cfgs = [
            WwCfg { name: "W1_1t_gap512k", threads: 1, gap_kb: 512 },
            WwCfg { name: "W2_1t_gap2m", threads: 1, gap_kb: 2048 },
            WwCfg { name: "W3_1t_gap8m", threads: 1, gap_kb: 8192 },
            WwCfg { name: "W4_1t_gap32m", threads: 1, gap_kb: 32768 },
            WwCfg { name: "W5_2t_gap512k", threads: 2, gap_kb: 512 },
            WwCfg { name: "W6_4t_gap512k", threads: 4, gap_kb: 512 },
            WwCfg { name: "W7_6t_gap512k", threads: 6, gap_kb: 512 },
            WwCfg { name: "W8_4t_gap8m", threads: 4, gap_kb: 8192 },
            WwCfg { name: "W9_6t_gap8m", threads: 6, gap_kb: 8192 },
        ];

        let frames = 40usize;
        let warmup = 6usize;
        let mut rows = Vec::new();
        let mut base_ww = 0.0f64;
        let mut base_tot = 0.0f64;

        for cfg in cfgs {
            // Reset all watch bits cleanly before each config
            let mut tmp = vec![0usize; RES_BYTES / KPAGE];
            for &base in &bases {
                let mut cnt = tmp.len();
                let mut gran = 0u32;
                unsafe {
                    GetWriteWatch(
                        WRITE_WATCH_FLAG_RESET,
                        base as *const _,
                        RES_BYTES,
                        tmp.as_mut_ptr().cast(),
                        &mut cnt,
                        &mut gran,
                    );
                }
            }

            let calls = Arc::new(build_calls(cfg.gap_kb * 1024));
            let next_idx = Arc::new(AtomicUsize::new(0));
            let found_total = Arc::new(AtomicUsize::new(0));
            let stop = Arc::new(AtomicBool::new(false));
            let gen = Arc::new(AtomicU32::new(0));
            let done = Arc::new(AtomicU32::new(0));
            let cvp = Arc::new((Mutex::new(0u32), Condvar::new()));

            let mut handles = Vec::new();
            for _ in 1..cfg.threads {
                let calls_c = calls.clone();
                let nidx = next_idx.clone();
                let ftot = found_total.clone();
                let stop_c = stop.clone();
                let gen_c = gen.clone();
                let done_c = done.clone();
                let cvp_c = cvp.clone();
                handles.push(std::thread::spawn(move || {
                    let mut buf = vec![0usize; RES_BYTES / KPAGE];
                    let mut my_gen = 0u32;
                    loop {
                        let target = my_gen.wrapping_add(1);
                        {
                            let (lk, cv) = &*cvp_c;
                            let mut g = lk.lock().unwrap();
                            while *g != target && !stop_c.load(Ordering::Relaxed) {
                                g = cv.wait(g).unwrap();
                            }
                        }
                        if stop_c.load(Ordering::Relaxed) {
                            break;
                        }
                        my_gen = target;
                        let _ = gen_c.load(Ordering::Acquire);
                        let mut local = 0usize;
                        loop {
                            let i = nidx.fetch_add(1, Ordering::Relaxed);
                            if i >= calls_c.len() {
                                break;
                            }
                            let (addr, len) = calls_c[i];
                            let mut cnt = buf.len();
                            let mut gran = 0u32;
                            let rc = unsafe {
                                GetWriteWatch(
                                    WRITE_WATCH_FLAG_RESET,
                                    addr as *const _,
                                    len,
                                    buf.as_mut_ptr().cast(),
                                    &mut cnt,
                                    &mut gran,
                                )
                            };
                            assert_eq!(rc, 0, "GetWriteWatch failed");
                            local += cnt;
                        }
                        ftot.fetch_add(local, Ordering::Relaxed);
                        done_c.fetch_add(1, Ordering::Release);
                    }
                }));
            }

            let mut main_buf = vec![0usize; RES_BYTES / KPAGE];
            let mut ww_ms_vec = Vec::with_capacity(frames);
            let mut gw_ms_sum = 0.0f64;
            let mut found_sum = 0usize;
            let mut ok_all = true;

            for f in 0..(warmup + frames) {
                // 1) Guest writes dirty_addrs (simulating title frame writes + write-watch re-traps)
                let tw0 = Instant::now();
                let stamp = (f as u64).wrapping_add(1);
                for &addr in &dirty_addrs {
                    unsafe {
                        (addr as *mut u64).write_volatile(stamp);
                    }
                }
                let gw_ms = tw0.elapsed().as_secs_f64() * 1000.0;

                // 2) Execute GetWriteWatch pass across 1..6 threads
                let t0 = Instant::now();
                found_total.store(0, Ordering::Relaxed);
                next_idx.store(0, Ordering::Relaxed);
                if cfg.threads > 1 {
                    done.store(0, Ordering::Relaxed);
                    let ng = gen.load(Ordering::Relaxed).wrapping_add(1);
                    gen.store(ng, Ordering::Release);
                    {
                        let (lk, cv) = &*cvp;
                        let mut g = lk.lock().unwrap();
                        *g = ng;
                        cv.notify_all();
                    }
                }
                let mut local = 0usize;
                loop {
                    let i = next_idx.fetch_add(1, Ordering::Relaxed);
                    if i >= calls.len() {
                        break;
                    }
                    let (addr, len) = calls[i];
                    let mut cnt = main_buf.len();
                    let mut gran = 0u32;
                    let rc = unsafe {
                        GetWriteWatch(
                            WRITE_WATCH_FLAG_RESET,
                            addr as *const _,
                            len,
                            main_buf.as_mut_ptr().cast(),
                            &mut cnt,
                            &mut gran,
                        )
                    };
                    assert_eq!(rc, 0, "GetWriteWatch failed");
                    local += cnt;
                }
                if cfg.threads > 1 {
                    let wait_for = (cfg.threads - 1) as u32;
                    while done.load(Ordering::Acquire) < wait_for {
                        std::hint::spin_loop();
                    }
                }
                let dt_ms = t0.elapsed().as_secs_f64() * 1000.0;
                let got = local + found_total.load(Ordering::Relaxed);
                if f >= warmup {
                    ww_ms_vec.push(dt_ms);
                    gw_ms_sum += gw_ms;
                    found_sum += got;
                    if got != expected_dirty {
                        ok_all = false;
                    }
                }
            }

            stop.store(true, Ordering::Relaxed);
            {
                let (lk, cv) = &*cvp;
                let mut g = lk.lock().unwrap();
                *g = g.wrapping_add(1);
                cv.notify_all();
            }
            for h in handles {
                let _ = h.join();
            }

            ww_ms_vec.sort_by(|a, b| a.partial_cmp(b).unwrap());
            let ww_mean = ww_ms_vec.iter().sum::<f64>() / ww_ms_vec.len() as f64;
            let p90 = ww_ms_vec[(ww_ms_vec.len() * 9 / 10).min(ww_ms_vec.len() - 1)];
            let gw_mean = gw_ms_sum / frames as f64;
            let tot = ww_mean + gw_mean;
            if base_ww == 0.0 {
                base_ww = ww_mean;
                base_tot = tot;
            }
            rows.push(WriteWatchRow {
                variant: cfg.name.to_string(),
                bg_threads,
                threads: cfg.threads,
                gap_kb: cfg.gap_kb,
                calls_per_frame: calls.len(),
                ww_ms_per_frame: ww_mean,
                p90_ms: p90,
                guest_write_ms: gw_mean,
                total_ms: tot,
                speedup_ww: base_ww / ww_mean,
                speedup_total: base_tot / tot,
                dirty_found_per_frame: found_sum as f64 / frames as f64,
                verified_ok: ok_all,
            });
        }

        for base in bases {
            unsafe {
                VirtualFree(base as *mut _, 0, MEM_RELEASE);
            }
        }
        rows
    }

    fn create_device() -> windows::core::Result<(String, ID3D12Device)> {
        unsafe {
            let factory: IDXGIFactory4 = CreateDXGIFactory1()?;
            let mut idx = 0u32;
            loop {
                let adapter = factory.EnumAdapters1(idx)?;
                let desc = adapter.GetDesc1()?;
                idx += 1;
                if (desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) != 0 {
                    continue;
                }
                let name = String::from_utf16_lossy(
                    &desc
                        .Description
                        .iter()
                        .copied()
                        .take_while(|&c| c != 0)
                        .collect::<Vec<_>>(),
                );
                let mut dev: Option<ID3D12Device> = None;
                D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_12_0, &mut dev)?;
                return Ok((name, dev.unwrap()));
            }
        }
    }

    fn run_part_b(device: &ID3D12Device, bg_threads: usize) -> windows::core::Result<Vec<CardBeforeRow>> {
        let _bg = if bg_threads > 0 {
            Some(BgContention::start(bg_threads))
        } else {
            None
        };

        const SUBMITS: usize = 16;
        const COPIES_PER_SUB: usize = 28; // 448 CopyBufferRegion/f (matches EXP-025!)
        const BUF_COUNT: usize = 16;

        let queue: ID3D12CommandQueue = unsafe {
            device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
                ..Default::default()
            })?
        };
        let fence: ID3D12Fence = unsafe { device.CreateFence(0, D3D12_FENCE_FLAG_NONE)? };
        let event = unsafe {
            windows::Win32::System::Threading::CreateEventW(None, false, false, None)?
        };

        let make_buf = |htype: D3D12_HEAP_TYPE, size: u64, state: D3D12_RESOURCE_STATES| -> windows::core::Result<ID3D12Resource> {
            let mut r: Option<ID3D12Resource> = None;
            unsafe {
                device.CreateCommittedResource(
                    &D3D12_HEAP_PROPERTIES { Type: htype, ..Default::default() },
                    D3D12_HEAP_FLAG_NONE,
                    &D3D12_RESOURCE_DESC {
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
                    },
                    state,
                    None,
                    &mut r,
                )?;
            }
            Ok(r.unwrap())
        };

        let src_upload = make_buf(D3D12_HEAP_TYPE_UPLOAD, 4 << 20, D3D12_RESOURCE_STATE_GENERIC_READ)?;
        let mut dst_bufs = Vec::with_capacity(BUF_COUNT);
        for _ in 0..BUF_COUNT {
            dst_bufs.push(make_buf(D3D12_HEAP_TYPE_DEFAULT, 256 << 10, D3D12_RESOURCE_STATE_COMMON)?);
        }

        // Create 16 sync + 16 check command allocators & lists
        let mut sync_allocs = Vec::with_capacity(SUBMITS);
        let mut sync_lists = Vec::with_capacity(SUBMITS);
        let mut check_allocs = Vec::with_capacity(SUBMITS);
        let mut check_lists = Vec::with_capacity(SUBMITS);
        for _ in 0..SUBMITS {
            unsafe {
                let sa: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)?;
                let sl: ID3D12GraphicsCommandList = device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &sa, None)?;
                sl.Close()?;
                let ca: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)?;
                let cl: ID3D12GraphicsCommandList = device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &ca, None)?;
                cl.Close()?;
                sync_allocs.push(sa);
                sync_lists.push(sl);
                check_allocs.push(ca);
                check_lists.push(cl);
            }
        }

        let record_sync = |s: usize| {
            unsafe {
                sync_allocs[s].Reset().unwrap();
                sync_lists[s].Reset(&sync_allocs[s], None).unwrap();
                for c in 0..COPIES_PER_SUB {
                    let b = &dst_bufs[c % BUF_COUNT];
                    sync_lists[s].CopyBufferRegion(b, ((c * 4096) % (200 << 10)) as u64, &src_upload, (c * 4096) as u64, 4096);
                }
                let mut bars = Vec::with_capacity(BUF_COUNT);
                for b in &dst_bufs {
                    bars.push(D3D12_RESOURCE_BARRIER {
                        Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
                        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
                        Anonymous: D3D12_RESOURCE_BARRIER_0 {
                            Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                                pResource: std::mem::ManuallyDrop::new(Some(b.clone())),
                                Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                                StateBefore: D3D12_RESOURCE_STATE_COPY_DEST,
                                StateAfter: D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
                            }),
                        },
                    });
                }
                sync_lists[s].ResourceBarrier(&bars);
                // Drop ManuallyDrop refs cleanly
                for mut bar in bars {
                    std::mem::ManuallyDrop::drop(&mut (*bar.Anonymous.Transition).pResource);
                    std::mem::ManuallyDrop::drop(&mut bar.Anonymous.Transition);
                }
                sync_lists[s].Close().unwrap();
            }
        };

        let record_check = |s: usize| {
            unsafe {
                check_allocs[s].Reset().unwrap();
                check_lists[s].Reset(&check_allocs[s], None).unwrap();
                let mut bars = Vec::with_capacity(BUF_COUNT);
                for b in &dst_bufs {
                    bars.push(D3D12_RESOURCE_BARRIER {
                        Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
                        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
                        Anonymous: D3D12_RESOURCE_BARRIER_0 {
                            Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                                pResource: std::mem::ManuallyDrop::new(Some(b.clone())),
                                Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                                StateBefore: D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
                                StateAfter: D3D12_RESOURCE_STATE_COMMON,
                            }),
                        },
                    });
                }
                check_lists[s].ResourceBarrier(&bars);
                for mut bar in bars {
                    std::mem::ManuallyDrop::drop(&mut (*bar.Anonymous.Transition).pResource);
                    std::mem::ManuallyDrop::drop(&mut bar.Anonymous.Transition);
                }
                check_lists[s].Close().unwrap();
            }
        };

        let frames = 40usize;
        let warmup = 6usize;
        let mut fval = 0u64;
        let mut wait_gpu = || {
            fval += 1;
            unsafe {
                queue.Signal(&fence, fval).unwrap();
                if fence.GetCompletedValue() < fval {
                    fence.SetEventOnCompletion(fval, event).unwrap();
                    windows::Win32::System::Threading::WaitForSingleObject(event, u32::MAX);
                }
            }
        };

        let mut rows = Vec::new();
        let mut base_ms = 0.0f64;

        // C1: Serial + 2 ExecuteCommandLists per submit (32 WDDM submits/f — current!)
        {
            let mut v = Vec::with_capacity(frames);
            for f in 0..(warmup + frames) {
                let t0 = Instant::now();
                for s in 0..SUBMITS {
                    record_sync(s);
                    let sl: ID3D12CommandList = windows::core::Interface::cast(&sync_lists[s])?;
                    unsafe { queue.ExecuteCommandLists(&[Some(sl)]); }
                    record_check(s);
                    let cl: ID3D12CommandList = windows::core::Interface::cast(&check_lists[s])?;
                    unsafe { queue.ExecuteCommandLists(&[Some(cl)]); }
                }
                let dt = t0.elapsed().as_secs_f64() * 1000.0;
                wait_gpu();
                if f >= warmup {
                    v.push(dt);
                }
            }
            v.sort_by(|a, b| a.partial_cmp(b).unwrap());
            let mean = v.iter().sum::<f64>() / v.len() as f64;
            let p90 = v[(v.len() * 9 / 10).min(v.len() - 1)];
            base_ms = mean;
            rows.push(CardBeforeRow {
                variant: "C1_serial_2exec_per_sub".to_string(),
                bg_threads,
                ms_per_frame: mean,
                p90_ms: p90,
                speedup_vs_base: 1.0,
                exec_calls_per_frame: SUBMITS * 2,
            });
        }

        // C2: Serial + ONE merged ExecuteCommandLists([sync, check]) per submit (16 WDDM submits/f!)
        {
            let mut v = Vec::with_capacity(frames);
            for f in 0..(warmup + frames) {
                let t0 = Instant::now();
                for s in 0..SUBMITS {
                    record_sync(s);
                    record_check(s);
                    let sl: ID3D12CommandList = windows::core::Interface::cast(&sync_lists[s])?;
                    let cl: ID3D12CommandList = windows::core::Interface::cast(&check_lists[s])?;
                    unsafe { queue.ExecuteCommandLists(&[Some(sl), Some(cl)]); }
                }
                let dt = t0.elapsed().as_secs_f64() * 1000.0;
                wait_gpu();
                if f >= warmup {
                    v.push(dt);
                }
            }
            v.sort_by(|a, b| a.partial_cmp(b).unwrap());
            let mean = v.iter().sum::<f64>() / v.len() as f64;
            let p90 = v[(v.len() * 9 / 10).min(v.len() - 1)];
            rows.push(CardBeforeRow {
                variant: "C2_serial_1merged_exec".to_string(),
                bg_threads,
                ms_per_frame: mean,
                p90_ms: p90,
                speedup_vs_base: base_ms / mean,
                exec_calls_per_frame: SUBMITS,
            });
        }

        // C3: Persistent helper thread records check_list IN PARALLEL with sync_list -> ONE merged ExecuteCommandLists!
        {
            let stop = Arc::new(AtomicBool::new(false));
            let job_sub = Arc::new(AtomicUsize::new(usize::MAX));
            let gen = Arc::new(AtomicU32::new(0));
            let done = Arc::new(AtomicU32::new(0));
            let cvp = Arc::new((Mutex::new(0u32), Condvar::new()));

            // Clone COM pointers for helper thread (Send-safe in D3D12 free-threaded command recording)
            struct HelperCtx {
                check_allocs: Vec<ID3D12CommandAllocator>,
                check_lists: Vec<ID3D12GraphicsCommandList>,
                dst_bufs: Vec<ID3D12Resource>,
            }
            unsafe impl Send for HelperCtx {}
            let ctx = HelperCtx {
                check_allocs: check_allocs.clone(),
                check_lists: check_lists.clone(),
                dst_bufs: dst_bufs.clone(),
            };
            let stop_c = stop.clone();
            let job_c = job_sub.clone();
            let done_c = done.clone();
            let cvp_c = cvp.clone();
            let h = std::thread::spawn(move || {
                let mut my_gen = 0u32;
                loop {
                    let target = my_gen.wrapping_add(1);
                    {
                        let (lk, cv) = &*cvp_c;
                        let mut g = lk.lock().unwrap();
                        while *g != target && !stop_c.load(Ordering::Relaxed) {
                            g = cv.wait(g).unwrap();
                        }
                    }
                    if stop_c.load(Ordering::Relaxed) {
                        break;
                    }
                    my_gen = target;
                    let s = job_c.load(Ordering::Acquire);
                    unsafe {
                        ctx.check_allocs[s].Reset().unwrap();
                        ctx.check_lists[s].Reset(&ctx.check_allocs[s], None).unwrap();
                        let mut bars = Vec::with_capacity(BUF_COUNT);
                        for b in &ctx.dst_bufs {
                            bars.push(D3D12_RESOURCE_BARRIER {
                                Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
                                Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
                                Anonymous: D3D12_RESOURCE_BARRIER_0 {
                                    Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                                        pResource: std::mem::ManuallyDrop::new(Some(b.clone())),
                                        Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                                        StateBefore: D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
                                        StateAfter: D3D12_RESOURCE_STATE_COMMON,
                                    }),
                                },
                            });
                        }
                        ctx.check_lists[s].ResourceBarrier(&bars);
                        for mut bar in bars {
                            std::mem::ManuallyDrop::drop(&mut (*bar.Anonymous.Transition).pResource);
                            std::mem::ManuallyDrop::drop(&mut bar.Anonymous.Transition);
                        }
                        ctx.check_lists[s].Close().unwrap();
                    }
                    done_c.store(1, Ordering::Release);
                }
            });

            let mut v = Vec::with_capacity(frames);
            for f in 0..(warmup + frames) {
                let t0 = Instant::now();
                for s in 0..SUBMITS {
                    done.store(0, Ordering::Relaxed);
                    job_sub.store(s, Ordering::Release);
                    let ng = gen.load(Ordering::Relaxed).wrapping_add(1);
                    gen.store(ng, Ordering::Release);
                    {
                        let (lk, cv) = &*cvp;
                        let mut g = lk.lock().unwrap();
                        *g = ng;
                        cv.notify_one();
                    }
                    record_sync(s);
                    while done.load(Ordering::Acquire) == 0 {
                        std::hint::spin_loop();
                    }
                    let sl: ID3D12CommandList = windows::core::Interface::cast(&sync_lists[s])?;
                    let cl: ID3D12CommandList = windows::core::Interface::cast(&check_lists[s])?;
                    unsafe { queue.ExecuteCommandLists(&[Some(sl), Some(cl)]); }
                }
                let dt = t0.elapsed().as_secs_f64() * 1000.0;
                wait_gpu();
                if f >= warmup {
                    v.push(dt);
                }
            }

            stop.store(true, Ordering::Relaxed);
            {
                let (lk, cv) = &*cvp;
                let mut g = lk.lock().unwrap();
                *g = g.wrapping_add(1);
                cv.notify_one();
            }
            let _ = h.join();

            v.sort_by(|a, b| a.partial_cmp(b).unwrap());
            let mean = v.iter().sum::<f64>() / v.len() as f64;
            let p90 = v[(v.len() * 9 / 10).min(v.len() - 1)];
            rows.push(CardBeforeRow {
                variant: "C3_parallel_2t_1merged_exec".to_string(),
                bg_threads,
                ms_per_frame: mean,
                p90_ms: p90,
                speedup_vs_base: base_ms / mean,
                exec_calls_per_frame: SUBMITS,
            });
        }

        unsafe {
            let _ = windows::Win32::Foundation::CloseHandle(event);
        }
        Ok(rows)
    }

    pub fn run(json_out: Option<&str>) {
        let (adapter, device) = create_device().expect("D3D12 device");
        println!("=== EXP-026 SILICON PROOF: GetWriteWatch Scaling + card_before D3D12 ({adapter}) ===");

        let mut part_a = Vec::new();
        for &bg in &[0usize, 14usize] {
            println!("\n--- PART A: GetWriteWatch (1,280 MiB, 16 res, 1,536 dirty 4KiB pages/f, bg={bg}) ---");
            println!(
                "{:<18} | {:>4} | {:>5} | {:>7} | {:>7} | {:>7} | {:>7} | {:>6} | {:>6} | {:>4}",
                "VARIANT", "CALL", "GAPKB", "WW_MS", "P90", "GWR_MS", "TOTAL", "WW_SP", "TOT_SP", "OK"
            );
            println!("{}", "-".repeat(95));
            let rows = run_part_a(bg);
            for r in &rows {
                println!(
                    "{:<18} | {:>4} | {:>5} | {:>5.2}ms | {:>5.2}ms | {:>5.2}ms | {:>5.2}ms | {:>5.2}x | {:>5.2}x | {:>4}",
                    r.variant,
                    r.calls_per_frame,
                    r.gap_kb,
                    r.ww_ms_per_frame,
                    r.p90_ms,
                    r.guest_write_ms,
                    r.total_ms,
                    r.speedup_ww,
                    r.speedup_total,
                    if r.verified_ok { "PASS" } else { "FAIL" }
                );
            }
            part_a.extend(rows);
        }

        let mut part_b = Vec::new();
        for &bg in &[0usize, 14usize] {
            println!("\n--- PART B: card_before D3D12 sync+check record & WDDM submit (16 sub/f, bg={bg}) ---");
            println!(
                "{:<30} | {:>7} | {:>7} | {:>6} | {:>6}",
                "VARIANT", "MEAN", "P90", "SPDUP", "EXEC#"
            );
            println!("{}", "-".repeat(68));
            let rows = run_part_b(&device, bg).expect("part B failed");
            for r in &rows {
                println!(
                    "{:<30} | {:>5.2}ms | {:>5.2}ms | {:>5.2}x | {:>6}",
                    r.variant, r.ms_per_frame, r.p90_ms, r.speedup_vs_base, r.exec_calls_per_frame
                );
            }
            part_b.extend(rows);
        }

        if let Some(path) = json_out {
            let rep = Exp026Report {
                adapter,
                part_a_write_watch: part_a,
                part_b_card_before: part_b,
            };
            std::fs::write(path, serde_json::to_string_pretty(&rep).unwrap()).unwrap();
            println!("\nWrote EXP-026 JSON to {path}");
        }
    }
}

#[cfg(not(windows))]
pub mod win_exp026 {
    pub fn run(_json_out: Option<&str>) {
        eprintln!("--exp026 is only supported on Windows");
    }
}
