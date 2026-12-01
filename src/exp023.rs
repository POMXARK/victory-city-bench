//! EXP-023: Calibrated Silicon Proof for #1 (`refreshes`) & #3 (`card_before`) CPU Walls
//! (RTX 5080 + Ryzen 7 5700X, Persistent Thread Pools + 14-Thread Background Contention + Byte-Exact Verification):
//!
//! - Part A (`refreshes` — 25.0-27.4 ms/f, 108-132 ms GUARDS convoy, ~37 ms VP(RO) IPIs):
//!   Real 384 MiB `MEM_MAPPED` dual-view section + Win32 VEH `open_unlocked` + `settle` protocol
//!   + 8 concurrent guest writer threads + 14 background contention threads + `missed_writes == 0` check!
//!   Compares:
//!     A1) Current 6T convoy (`GUARDS.lock` per span, contiguous-only `VP(RO)`, no gap bridging)
//!     A2) 6T + race-free gap-bridging `VP(RO)` (`gap <= 8` clean blocks + SeqCst `OPENING` post-check)
//!     A3) Producer-Consumer Overlap (`gap = 0`, Thread 0 guards sorted spans once/flush, Workers 1..5 memcpy lock-free)
//!     A4) Producer-Consumer Overlap + cross-span sorted gap-bridging (`gap <= 4`, `8`, `16`) + `OPENING` post-check!
//!
//! - Part B1 (`send::take` — 2.86 ms/f on real D3D12 `D3D12_HEAP_TYPE_UPLOAD` WC memory):
//!   16 submits/f x (1.5 MiB in 26 runs + 3,500 scatter words = 24 MiB + 56k words/f).
//!   Compares 1T raw 8B vs 1T 64B-staged vs 4T/6T persistent pool (`256/512 KiB` threshold) under 0 & 14 bg threads.
//!
//! - Part B2 (`write_multi_descriptors` — 24 passes/f x 40 buffer pairs = 960 pairs/f on RTX 5080):
//!   Compares per-pass `GetDesc + CreateSRV + CreateUAV` vs cached CPU heap `CopyDescriptorsSimple` vs batched `CopyDescriptors`.

#[cfg(windows)]
pub mod win_exp023 {
    use serde::Serialize;
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicU64, AtomicUsize, Ordering};
    use std::sync::{Arc, Barrier, Condvar, Mutex};
    use std::time::{Duration, Instant};

    use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0;
    use windows::Win32::Graphics::Direct3D12::*;
    use windows::Win32::Graphics::Dxgi::Common::{
        DXGI_FORMAT_R32_TYPELESS, DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC,
    };
    use windows::Win32::Graphics::Dxgi::{
        CreateDXGIFactory1, IDXGIFactory4, DXGI_ADAPTER_FLAG_SOFTWARE,
    };
    use windows_sys::Win32::Foundation::{EXCEPTION_ACCESS_VIOLATION, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::Debug::{
        AddVectoredExceptionHandler, RemoveVectoredExceptionHandler, EXCEPTION_POINTERS,
    };
    use windows_sys::Win32::System::Memory::{
        CreateFileMappingW, MapViewOfFile, UnmapViewOfFile, VirtualProtect, FILE_MAP_ALL_ACCESS,
        MEMORY_MAPPED_VIEW_ADDRESS, PAGE_READONLY, PAGE_READWRITE,
    };
    use windows_sys::Win32::Foundation::CloseHandle;

    const BLOCK: usize = 64 << 10; // 64 KiB
    const NUM_BLOCKS: usize = 6144; // 384 MiB
    const POOL_BYTES: usize = NUM_BLOCKS * BLOCK;
    const WORDS: usize = NUM_BLOCKS / 64; // 96 u64 words

    const FLUSHES_PER_FRAME: usize = 40;
    const SPANS_PER_FLUSH: usize = 5; // 200 view spans/frame (matches EXP-018 190 block-by-block)
    const GUEST_THREADS: usize = 8;
    const REFRESH_WORKERS: usize = 6;

    const EXCEPTION_CONTINUE_EXECUTION: i32 = -1;
    const EXCEPTION_CONTINUE_SEARCH: i32 = 0;

    #[derive(Serialize, Debug, Clone)]
    pub struct RefreshRow {
        pub variant: String,
        pub bg_threads: usize,
        pub wall_ms_per_frame: f64,
        pub p90_ms: f64,
        pub speedup_vs_base: f64,
        pub vp_calls_per_frame: f64,
        pub vp_blocks_per_frame: f64,
        pub vp_ms_per_frame: f64,
        pub lock_wait_ms_per_frame: f64,
        pub move_ms_per_frame: f64,
        pub faults_per_frame: f64,
        pub fault_vp_ms_per_frame: f64,
        pub opening_restores_per_frame: f64,
        pub copied_mb_per_frame: f64,
        pub missed_writes: usize,
        pub verified_ok: bool,
    }

    #[derive(Serialize, Debug, Clone)]
    pub struct SendTakeRow {
        pub variant: String,
        pub bg_threads: usize,
        pub ms_per_frame: f64,
        pub p90_ms: f64,
        pub speedup_vs_base: f64,
        pub eff_gbps: f64,
    }

    #[derive(Serialize, Debug, Clone)]
    pub struct MultiDescRow {
        pub variant: String,
        pub ms_per_frame: f64,
        pub speedup_vs_base: f64,
        pub d3d_calls_per_frame: usize,
    }

    #[derive(Serialize, Debug)]
    pub struct Exp023Report {
        pub adapter: String,
        pub part_a_refreshes: Vec<RefreshRow>,
        pub part_b1_send_take: Vec<SendTakeRow>,
        pub part_b2_multi_desc: Vec<MultiDescRow>,
    }

    // -------------------------------------------------------------------------
    // Background CPU contention helper (T23 calibration: 14 threads on 8C/16T)
    // -------------------------------------------------------------------------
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
                    // Simulate realistic title/engine background threads (~30-45% duty cycle, L2 touches)
                    let mut buf = vec![(t as u64).wrapping_add(1); 8192]; // 64 KiB L1/L2 footprint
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

    // -------------------------------------------------------------------------
    // Atomic bitset (96 x u64 = 6,144 blocks)
    // -------------------------------------------------------------------------
    struct AtomicBits {
        words: [AtomicU64; WORDS],
    }

    impl AtomicBits {
        const fn new() -> Self {
            Self {
                words: [const { AtomicU64::new(0) }; WORDS],
            }
        }
        fn clear_all(&self) {
            for w in &self.words {
                w.store(0, Ordering::SeqCst);
            }
        }
        #[inline]
        fn set(&self, b: usize) {
            self.words[b >> 6].fetch_or(1u64 << (b & 63), Ordering::SeqCst);
        }
        #[inline]
        fn clear(&self, b: usize) {
            self.words[b >> 6].fetch_and(!(1u64 << (b & 63)), Ordering::SeqCst);
        }
        #[inline]
        fn test(&self, b: usize) -> bool {
            (self.words[b >> 6].load(Ordering::SeqCst) & (1u64 << (b & 63))) != 0
        }
        #[inline]
        fn swap_on(&self, b: usize) -> bool {
            let mask = 1u64 << (b & 63);
            (self.words[b >> 6].fetch_or(mask, Ordering::SeqCst) & mask) != 0
        }
    }

    struct PlainBits {
        words: [u64; WORDS],
    }

    impl PlainBits {
        fn new() -> Self {
            Self { words: [0; WORDS] }
        }
        fn clear_all(&mut self) {
            self.words.fill(0);
        }
        #[inline]
        fn set(&mut self, b: usize) {
            self.words[b >> 6] |= 1u64 << (b & 63);
        }
        #[inline]
        fn clear(&mut self, b: usize) {
            self.words[b >> 6] &= !(1u64 << (b & 63));
        }
        #[inline]
        fn test(&self, b: usize) -> bool {
            (self.words[b >> 6] & (1u64 << (b & 63))) != 0
        }
    }

    struct GuardState {
        clean: PlainBits,
        protected: PlainBits,
    }

    struct GuardEngine {
        guest_base: usize,
        guards: Mutex<GuardState>,
        protected_bits: AtomicBits,
        opening_bits: AtomicBits,
        opened_q: Mutex<Vec<usize>>,
        to_settle: AtomicUsize,
        // Stats
        vp_calls: AtomicU64,
        vp_blocks: AtomicU64,
        vp_ns: AtomicU64,
        lock_wait_ns: AtomicU64,
        faults: AtomicU64,
        fault_vp_ns: AtomicU64,
        opening_restores: AtomicU64,
    }

    static ACTIVE_ENGINE: AtomicPtr<GuardEngine> = AtomicPtr::new(std::ptr::null_mut());

    impl GuardEngine {
        fn new(guest_base: usize) -> Self {
            Self {
                guest_base,
                guards: Mutex::new(GuardState {
                    clean: PlainBits::new(),
                    protected: PlainBits::new(),
                }),
                protected_bits: AtomicBits::new(),
                opening_bits: AtomicBits::new(),
                opened_q: Mutex::new(Vec::with_capacity(1024)),
                to_settle: AtomicUsize::new(0),
                vp_calls: AtomicU64::new(0),
                vp_blocks: AtomicU64::new(0),
                vp_ns: AtomicU64::new(0),
                lock_wait_ns: AtomicU64::new(0),
                faults: AtomicU64::new(0),
                fault_vp_ns: AtomicU64::new(0),
                opening_restores: AtomicU64::new(0),
            }
        }

        fn reset_stats(&self) {
            self.vp_calls.store(0, Ordering::Relaxed);
            self.vp_blocks.store(0, Ordering::Relaxed);
            self.vp_ns.store(0, Ordering::Relaxed);
            self.lock_wait_ns.store(0, Ordering::Relaxed);
            self.faults.store(0, Ordering::Relaxed);
            self.fault_vp_ns.store(0, Ordering::Relaxed);
            self.opening_restores.store(0, Ordering::Relaxed);
        }

        fn reset_all_rw(&self) {
            let mut g = self.guards.lock().unwrap();
            self.settle_locked(&mut g);
            let mut old = 0u32;
            unsafe {
                VirtualProtect(self.guest_base as *const _, POOL_BYTES, PAGE_READWRITE, &mut old);
            }
            g.clean.clear_all();
            g.protected.clear_all();
            self.protected_bits.clear_all();
            self.opening_bits.clear_all();
            self.opened_q.lock().unwrap().clear();
            self.to_settle.store(0, Ordering::SeqCst);
        }

        fn lock_guards(&self) -> std::sync::MutexGuard<'_, GuardState> {
            let t0 = Instant::now();
            let mut g = self.guards.lock().unwrap();
            let dt = t0.elapsed().as_nanos() as u64;
            if dt > 200 {
                self.lock_wait_ns.fetch_add(dt, Ordering::Relaxed);
            }
            self.settle_locked(&mut g);
            g
        }

        #[inline]
        fn settle_locked(&self, g: &mut GuardState) {
            if self.to_settle.load(Ordering::SeqCst) == 0 {
                return;
            }
            let opened = {
                let mut q = self.opened_q.lock().unwrap();
                self.to_settle.store(0, Ordering::SeqCst);
                std::mem::take(&mut *q)
            };
            for b in opened {
                g.clean.clear(b);
                g.protected.clear(b);
                self.protected_bits.clear(b);
                self.opening_bits.clear(b);
            }
        }

        /// Protects `[from, to)` with `PAGE_READONLY` while `GUARDS` is held.
        /// If `bridged` is true, `[from, to)` may include clean already-RO gap blocks;
        /// after `VirtualProtect(RO)`, any bridged clean block that raced with `open_unlocked`
        /// (`opening_bits.test(b) == true`) is immediately restored to `PAGE_READWRITE`
        /// before `GUARDS` is released so `settle()`'s invariant (`protected=0 <=> RW`) is 100% preserved!
        fn protect_run(&self, g: &mut GuardState, from: usize, to: usize, dirty_mask: Option<&[bool]>, base: usize) {
            // Set PROTECTED ahead of VirtualProtect (matches watch.rs:2615)
            for b in from..to {
                self.protected_bits.set(b);
            }
            let t0 = Instant::now();
            let mut old = 0u32;
            let ok = unsafe {
                VirtualProtect(
                    (self.guest_base + from * BLOCK) as *const _,
                    (to - from) * BLOCK,
                    PAGE_READONLY,
                    &mut old,
                ) != 0
            };
            let dt = t0.elapsed().as_nanos() as u64;
            self.vp_calls.fetch_add(1, Ordering::Relaxed);
            self.vp_blocks.fetch_add((to - from) as u64, Ordering::Relaxed);
            self.vp_ns.fetch_add(dt, Ordering::Relaxed);
            assert!(ok, "VirtualProtect(RO) failed for {from}..{to}");

            // SeqCst fence: any concurrent open_unlocked(b) either set opening_bits BEFORE
            // this check (so we see it and restore RW now), or sets it AFTER our VP(RO)
            // completed (so open_unlocked's own VP(RW) runs strictly after ours).
            std::sync::atomic::fence(Ordering::SeqCst);
            for b in from..to {
                let is_dirty = dirty_mask.map_or(true, |m| m[b - base]);
                if is_dirty {
                    g.protected.set(b);
                    g.clean.set(b);
                } else {
                    // Clean bridged block: check if open_unlocked raced while we called VP(RO)
                    if self.opening_bits.test(b) {
                        let mut old2 = 0u32;
                        unsafe {
                            VirtualProtect(
                                (self.guest_base + b * BLOCK) as *const _,
                                BLOCK,
                                PAGE_READWRITE,
                                &mut old2,
                            );
                        }
                        self.opening_restores.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
        }

        /// Guard dirty blocks in `[first, last)` under `GUARDS` lock, returning dirty blocks to copy.
        /// `max_bridge`: max clean already-RO blocks to bridge across in one `VirtualProtect(RO)`.
        fn guard_range_locked(&self, g: &mut GuardState, first: usize, last: usize, max_bridge: usize, out_dirty: &mut Vec<usize>) {
            out_dirty.clear();
            let len = last - first;
            let mut dirty_flags = vec![false; len];
            let mut any_dirty = false;
            for b in first..last {
                if !g.clean.test(b) || self.opening_bits.test(b) {
                    out_dirty.push(b);
                    dirty_flags[b - first] = true;
                    any_dirty = true;
                }
            }
            if !any_dirty {
                return;
            }
            // Build protection runs for blocks that need VP(RO) (not protected and not currently opening)
            let mut b = first;
            while b < last {
                if !dirty_flags[b - first] || g.protected.test(b) || self.opening_bits.test(b) {
                    b += 1;
                    continue;
                }
                let run_start = b;
                let mut run_end = b + 1;
                let mut cur = run_end;
                while cur < last {
                    if dirty_flags[cur - first] && !g.protected.test(cur) && !self.opening_bits.test(cur) {
                        run_end = cur + 1;
                        cur += 1;
                    } else if max_bridge > 0 {
                        // Look ahead up to `max_bridge` clean already-RO blocks for another dirty block
                        let mut gap_end = cur;
                        let limit = (cur + max_bridge).min(last);
                        let mut found_next = None;
                        while gap_end < limit {
                            if dirty_flags[gap_end - first] {
                                if !g.protected.test(gap_end) && !self.opening_bits.test(gap_end) {
                                    found_next = Some(gap_end);
                                }
                                break;
                            }
                            // Only safe to bridge over blocks that are ALREADY clean & protected & not opening
                            if !g.protected.test(gap_end) || !g.clean.test(gap_end) || self.opening_bits.test(gap_end) {
                                break;
                            }
                            gap_end += 1;
                        }
                        if let Some(next_dirty) = found_next {
                            run_end = next_dirty + 1;
                            cur = run_end;
                        } else {
                            break;
                        }
                    } else {
                        break;
                    }
                }
                self.protect_run(
                    g,
                    run_start,
                    run_end,
                    if max_bridge > 0 { Some(&dirty_flags) } else { None },
                    first,
                );
                b = run_end;
            }
        }

        /// Cross-span sorted guard for Producer-Consumer: merges all spans of a flush under ONE `GUARDS` lock!
        fn guard_spans_batch(
            &self,
            spans: &[(usize, usize)],
            max_bridge: usize,
            dirty_per_span: &mut [Vec<usize>],
        ) {
            let mut g = self.lock_guards();
            if max_bridge == 0 {
                // Still holds GUARDS once per flush, zero self-contention, no gap bridging
                for (i, &(first, last)) in spans.iter().enumerate() {
                    self.guard_range_locked(&mut g, first, last, 0, &mut dirty_per_span[i]);
                }
                return;
            }
            // Cross-span sorted coalescing: find all dirty blocks across all spans in sorted order
            let mut min_b = usize::MAX;
            let mut max_b = 0usize;
            for (i, &(first, last)) in spans.iter().enumerate() {
                dirty_per_span[i].clear();
                for b in first..last {
                    if !g.clean.test(b) || self.opening_bits.test(b) {
                        dirty_per_span[i].push(b);
                        min_b = min_b.min(b);
                        max_b = max_b.max(b + 1);
                    }
                }
            }
            if min_b >= max_b {
                return;
            }
            // Mark which blocks across [min_b, max_b) actually need VP(RO)
            let span_len = max_b - min_b;
            let mut need_ro = vec![false; span_len];
            for dlist in dirty_per_span.iter() {
                for &b in dlist {
                    if !g.protected.test(b) && !self.opening_bits.test(b) {
                        need_ro[b - min_b] = true;
                    }
                }
            }
            let mut b = min_b;
            while b < max_b {
                if !need_ro[b - min_b] {
                    b += 1;
                    continue;
                }
                let run_start = b;
                let mut run_end = b + 1;
                let mut cur = run_end;
                while cur < max_b {
                    if need_ro[cur - min_b] {
                        run_end = cur + 1;
                        cur += 1;
                    } else {
                        let mut gap = cur;
                        let limit = (cur + max_bridge).min(max_b);
                        let mut found_next = None;
                        while gap < limit {
                            if need_ro[gap - min_b] {
                                found_next = Some(gap);
                                break;
                            }
                            // Only bridge clean already-protected blocks
                            if !g.protected.test(gap) || !g.clean.test(gap) || self.opening_bits.test(gap) {
                                break;
                            }
                            gap += 1;
                        }
                        if let Some(nxt) = found_next {
                            run_end = nxt + 1;
                            cur = run_end;
                        } else {
                            break;
                        }
                    }
                }
                self.protect_run(&mut g, run_start, run_end, Some(&need_ro), min_b);
                b = run_end;
            }
        }
    }

    unsafe extern "system" fn veh_handler(info: *mut EXCEPTION_POINTERS) -> i32 {
        let rec = &*(*info).ExceptionRecord;
        if rec.ExceptionCode != EXCEPTION_ACCESS_VIOLATION || rec.NumberParameters < 2 {
            return EXCEPTION_CONTINUE_SEARCH;
        }
        // ExceptionInformation[0] == 1 means write AV
        if rec.ExceptionInformation[0] != 1 {
            return EXCEPTION_CONTINUE_SEARCH;
        }
        let eng_ptr = ACTIVE_ENGINE.load(Ordering::Acquire);
        if eng_ptr.is_null() {
            return EXCEPTION_CONTINUE_SEARCH;
        }
        let eng = &*eng_ptr;
        let addr = rec.ExceptionInformation[1];
        if addr < eng.guest_base || addr >= eng.guest_base + POOL_BYTES {
            return EXCEPTION_CONTINUE_SEARCH;
        }
        let block = (addr - eng.guest_base) / BLOCK;
        if !eng.protected_bits.test(block) {
            // Might be racing with open_unlocked/settle; check under lock
            let mut g = eng.guards.lock().unwrap();
            eng.settle_locked(&mut g);
            let mut old = 0u32;
            VirtualProtect(
                (eng.guest_base + block * BLOCK) as *const _,
                BLOCK,
                PAGE_READWRITE,
                &mut old,
            );
            g.clean.clear(block);
            g.protected.clear(block);
            eng.protected_bits.clear(block);
            eng.faults.fetch_add(1, Ordering::Relaxed);
            return EXCEPTION_CONTINUE_EXECUTION;
        }
        // Unlocked fault path (matches watch.rs::open_unlocked)
        if !eng.opening_bits.swap_on(block) {
            let t0 = Instant::now();
            let mut old = 0u32;
            VirtualProtect(
                (eng.guest_base + block * BLOCK) as *const _,
                BLOCK,
                PAGE_READWRITE,
                &mut old,
            );
            eng.fault_vp_ns
                .fetch_add(t0.elapsed().as_nanos() as u64, Ordering::Relaxed);
            {
                let mut q = eng.opened_q.lock().unwrap();
                q.push(block);
                eng.to_settle.store(q.len(), Ordering::SeqCst);
            }
            eng.faults.fetch_add(1, Ordering::Relaxed);
            return EXCEPTION_CONTINUE_EXECUTION;
        }
        // Another thread is already opening this block -> locked fallback
        let mut g = eng.guards.lock().unwrap();
        eng.settle_locked(&mut g);
        let mut old = 0u32;
        VirtualProtect(
            (eng.guest_base + block * BLOCK) as *const _,
            BLOCK,
            PAGE_READWRITE,
            &mut old,
        );
        g.clean.clear(block);
        g.protected.clear(block);
        eng.protected_bits.clear(block);
        eng.faults.fetch_add(1, Ordering::Relaxed);
        EXCEPTION_CONTINUE_EXECUTION
    }

    #[derive(Clone, Copy)]
    enum PartAMode {
        Convoy6T { max_bridge: usize },
        ProdCons { max_bridge: usize },
    }

    fn run_part_a_variant(
        name: &str,
        mode: PartAMode,
        bg_threads: usize,
        frames: usize,
        warmup: usize,
        guest_base: usize,
        verify_base: usize,
        host_copy: &mut [u8],
        eng: &Arc<GuardEngine>,
    ) -> RefreshRow {
        let _bg = if bg_threads > 0 {
            Some(BgContention::start(bg_threads))
        } else {
            None
        };

        // Reset pool to clean RW and zeroed memory
        eng.reset_all_rw();
        unsafe {
            std::ptr::write_bytes(verify_base as *mut u8, 0, POOL_BYTES);
        }
        host_copy.fill(0);

        // Deterministic span schedule: 40 flushes x 5 spans/flush = 200 spans/frame
        // Spans cover overlapping/adjacent clusters of the 384 MiB heap (like real title heaps).
        let mut flush_spans: Vec<Vec<(usize, usize)>> = Vec::with_capacity(FLUSHES_PER_FRAME);
        for f in 0..FLUSHES_PER_FRAME {
            let mut spans = Vec::with_capacity(SPANS_PER_FLUSH);
            let cluster_base = ((f * 137) % (NUM_BLOCKS - 256)) & !15;
            for s in 0..SPANS_PER_FLUSH {
                let first = (cluster_base + s * 14).min(NUM_BLOCKS - 16);
                let len = 8 + ((f + s) % 9); // 8..16 blocks = 512 KiB..1 MiB
                let last = (first + len).min(NUM_BLOCKS);
                spans.push((first, last));
            }
            flush_spans.push(spans);
        }

        // Pre-guard the entire pool once so frame 0 starts in steady state (like live outdoor)
        {
            let mut g = eng.lock_guards();
            eng.protect_run(&mut g, 0, NUM_BLOCKS, None, 0);
        }

        // Persistent guest writer threads: mutate ~685 scattered blocks per frame concurrently
        // with the 40 flushes, pausing cleanly at the end of each frame for byte-exact check!
        let guest_active = Arc::new(AtomicBool::new(false));
        let guest_stop = Arc::new(AtomicBool::new(false));
        let guest_epoch = Arc::new(AtomicU64::new(0));
        let guest_start_bar = Arc::new(Barrier::new(GUEST_THREADS + 1));
        let guest_end_bar = Arc::new(Barrier::new(GUEST_THREADS + 1));
        let mut guest_handles = Vec::with_capacity(GUEST_THREADS);
        for tid in 0..GUEST_THREADS {
            let active = guest_active.clone();
            let stop = guest_stop.clone();
            let epoch = guest_epoch.clone();
            let sbar = guest_start_bar.clone();
            let ebar = guest_end_bar.clone();
            let gbase = guest_base;
            guest_handles.push(std::thread::spawn(move || {
                let mut rng: u64 = 0x9E37_79B9_7F4A_7C15u64 ^ ((tid as u64 + 1) * 0xBF58_476D_1CE4_E5B9);
                loop {
                    sbar.wait();
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    let ep = epoch.load(Ordering::Relaxed);
                    // Each of 8 guest threads mutates ~85 blocks/frame (~680 total, matching EXP-018's 685 blocks!)
                    // Clustered with 1..5-block clean gaps between dirty blocks (real title allocator pattern).
                    let mut written_blocks = 0usize;
                    while active.load(Ordering::Relaxed) && written_blocks < 92 {
                        rng ^= rng << 13;
                        rng ^= rng >> 7;
                        rng ^= rng << 17;
                        // Pick one of the 40 clusters and write 2-3 blocks separated by 1..4 clean blocks
                        let fl = (rng as usize) % FLUSHES_PER_FRAME;
                        let cbase = ((fl * 137) % (NUM_BLOCKS - 256)) & !15;
                        let off = ((rng >> 16) as usize) % 64;
                        let mut b = (cbase + off).min(NUM_BLOCKS - 1);
                        for k in 0..2 {
                            let stamp = (ep << 32) ^ ((tid as u64) << 24) ^ (b as u64) ^ (written_blocks as u64);
                            unsafe {
                                let p = (gbase + b * BLOCK) as *mut u64;
                                p.write_volatile(stamp);
                                p.add(511).write_volatile(stamp ^ 0xA5A5_5A5A);
                                p.add(8191).write_volatile(stamp.wrapping_add(1));
                            }
                            written_blocks += 1;
                            // 1..4 block clean gap
                            let gap = 1 + (((rng >> (24 + k * 4)) as usize) % 4);
                            b = (b + gap + 1).min(NUM_BLOCKS - 1);
                        }
                        // Spread mutations across the duration of the frame
                        if (written_blocks & 3) == 0 {
                            std::thread::yield_now();
                        }
                    }
                    ebar.wait();
                }
            }));
        }

        // Persistent 6-worker refresh pool (zero per-frame thread creation!)
        let host_base = host_copy.as_mut_ptr() as usize;
        let move_ns = Arc::new(AtomicU64::new(0));
        let copied_bytes = Arc::new(AtomicU64::new(0));

        // Shared dispatch state for persistent worker pool
        struct PoolShared {
            spans: Vec<(usize, usize)>,
            next_span: AtomicUsize,
            // For ProdCons: producer pushes ready (block_idx) batches into lock-free/mutex ring
            prod_done: AtomicBool,
            ready_q: Mutex<VecDeque<Vec<usize>>>,
            ready_cv: Condvar,
        }
        let shared = Arc::new(PoolShared {
            spans: Vec::new(),
            next_span: AtomicUsize::new(0),
            prod_done: AtomicBool::new(false),
            ready_q: Mutex::new(VecDeque::with_capacity(64)),
            ready_cv: Condvar::new(),
        });
        let worker_stop = Arc::new(AtomicBool::new(false));
        let flush_start_bar = Arc::new(Barrier::new(REFRESH_WORKERS));
        let flush_end_bar = Arc::new(Barrier::new(REFRESH_WORKERS));
        // Current flush spans pointer shared across workers during a flush
        let cur_spans_ptr = Arc::new(AtomicPtr::new(std::ptr::null_mut::<Vec<(usize, usize)>>()));

        let mut worker_handles = Vec::with_capacity(REFRESH_WORKERS - 1);
        for wid in 1..REFRESH_WORKERS {
            let stop = worker_stop.clone();
            let sbar = flush_start_bar.clone();
            let ebar = flush_end_bar.clone();
            let sh = shared.clone();
            let cptr = cur_spans_ptr.clone();
            let eng_c = eng.clone();
            let mns = move_ns.clone();
            let cbytes = copied_bytes.clone();
            let gbase = guest_base;
            let hbase = host_base;
            let _ = wid;
            worker_handles.push(std::thread::spawn(move || {
                let mut local_dirty = Vec::with_capacity(64);
                loop {
                    sbar.wait();
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    let spans = unsafe { &*cptr.load(Ordering::Acquire) };
                    match mode {
                        PartAMode::Convoy6T { max_bridge } => {
                            loop {
                                let i = sh.next_span.fetch_add(1, Ordering::Relaxed);
                                if i >= spans.len() {
                                    break;
                                }
                                let (first, last) = spans[i];
                                {
                                    let mut g = eng_c.lock_guards();
                                    eng_c.guard_range_locked(&mut g, first, last, max_bridge, &mut local_dirty);
                                }
                                if !local_dirty.is_empty() {
                                    let t0 = Instant::now();
                                    for &b in &local_dirty {
                                        unsafe {
                                            std::ptr::copy_nonoverlapping(
                                                (gbase + b * BLOCK) as *const u8,
                                                (hbase + b * BLOCK) as *mut u8,
                                                BLOCK,
                                            );
                                        }
                                    }
                                    mns.fetch_add(t0.elapsed().as_nanos() as u64, Ordering::Relaxed);
                                    cbytes.fetch_add((local_dirty.len() * BLOCK) as u64, Ordering::Relaxed);
                                }
                            }
                        }
                        PartAMode::ProdCons { .. } => {
                            // Consumers NEVER touch GUARDS! Pop guarded dirty blocks and memcpy overlapped!
                            loop {
                                let batch = {
                                    let mut q = sh.ready_q.lock().unwrap();
                                    loop {
                                        if let Some(item) = q.pop_front() {
                                            break Some(item);
                                        }
                                        if sh.prod_done.load(Ordering::Acquire) {
                                            break None;
                                        }
                                        q = sh.ready_cv.wait(q).unwrap();
                                    }
                                };
                                let Some(blocks) = batch else {
                                    break;
                                };
                                let t0 = Instant::now();
                                for b in &blocks {
                                    unsafe {
                                        std::ptr::copy_nonoverlapping(
                                            (gbase + b * BLOCK) as *const u8,
                                            (hbase + b * BLOCK) as *mut u8,
                                            BLOCK,
                                        );
                                    }
                                }
                                mns.fetch_add(t0.elapsed().as_nanos() as u64, Ordering::Relaxed);
                                cbytes.fetch_add((blocks.len() * BLOCK) as u64, Ordering::Relaxed);
                            }
                        }
                    }
                    ebar.wait();
                }
            }));
        }

        let mut frame_ms = Vec::with_capacity(frames);
        let mut total_missed = 0usize;
        let mut prod_dirty: Vec<Vec<usize>> = (0..SPANS_PER_FLUSH).map(|_| Vec::with_capacity(32)).collect();
        let mut main_local_dirty = Vec::with_capacity(64);
        let full_pool_span = vec![(0usize, NUM_BLOCKS)];

        for f in 0..(warmup + frames) {
            if f == warmup {
                eng.reset_stats();
                move_ns.store(0, Ordering::Relaxed);
                copied_bytes.store(0, Ordering::Relaxed);
            }

            guest_epoch.store((f + 1) as u64, Ordering::Relaxed);
            guest_active.store(true, Ordering::Release);
            guest_start_bar.wait();

            let f0 = Instant::now();
            for fl in 0..FLUSHES_PER_FRAME {
                let spans_ref = &flush_spans[fl];
                cur_spans_ptr.store(spans_ref as *const _ as *mut _, Ordering::Release);
                shared.next_span.store(0, Ordering::Relaxed);
                shared.prod_done.store(false, Ordering::Release);

                flush_start_bar.wait();

                // Main thread = Worker 0 (or Producer in ProdCons mode!)
                match mode {
                    PartAMode::Convoy6T { max_bridge } => {
                        loop {
                            let i = shared.next_span.fetch_add(1, Ordering::Relaxed);
                            if i >= spans_ref.len() {
                                break;
                            }
                            let (first, last) = spans_ref[i];
                            {
                                let mut g = eng.lock_guards();
                                eng.guard_range_locked(&mut g, first, last, max_bridge, &mut main_local_dirty);
                            }
                            if !main_local_dirty.is_empty() {
                                let t0 = Instant::now();
                                for &b in &main_local_dirty {
                                    unsafe {
                                        std::ptr::copy_nonoverlapping(
                                            (guest_base + b * BLOCK) as *const u8,
                                            (host_base + b * BLOCK) as *mut u8,
                                            BLOCK,
                                        );
                                    }
                                }
                                move_ns.fetch_add(t0.elapsed().as_nanos() as u64, Ordering::Relaxed);
                                copied_bytes.fetch_add((main_local_dirty.len() * BLOCK) as u64, Ordering::Relaxed);
                            }
                        }
                    }
                    PartAMode::ProdCons { max_bridge } => {
                        // Producer: guard ALL spans of this flush under ONE GUARDS lock (sorted + bridged)
                        // and push chunks of 4 blocks to Consumers so all 5 consumers overlap memcpy!
                        eng.guard_spans_batch(spans_ref, max_bridge, &mut prod_dirty);
                        let mut all_dirty = Vec::new();
                        for v in &mut prod_dirty {
                            all_dirty.append(v);
                        }
                        all_dirty.sort_unstable();
                        all_dirty.dedup();
                        if !all_dirty.is_empty() {
                            let chunk = (all_dirty.len() / REFRESH_WORKERS).max(1);
                            let mut q = shared.ready_q.lock().unwrap();
                            // Keep first chunk for main thread, push rest to workers 1..5
                            let mut iter = all_dirty.chunks(chunk);
                            let mine = iter.next().map(|s| s.to_vec());
                            for c in iter {
                                q.push_back(c.to_vec());
                            }
                            shared.prod_done.store(true, Ordering::Release);
                            shared.ready_cv.notify_all();
                            drop(q);
                            if let Some(blocks) = mine {
                                let t0 = Instant::now();
                                for b in &blocks {
                                    unsafe {
                                        std::ptr::copy_nonoverlapping(
                                            (guest_base + b * BLOCK) as *const u8,
                                            (host_base + b * BLOCK) as *mut u8,
                                            BLOCK,
                                        );
                                    }
                                }
                                move_ns.fetch_add(t0.elapsed().as_nanos() as u64, Ordering::Relaxed);
                                copied_bytes.fetch_add((blocks.len() * BLOCK) as u64, Ordering::Relaxed);
                            }
                        } else {
                            let _q = shared.ready_q.lock().unwrap();
                            shared.prod_done.store(true, Ordering::Release);
                            shared.ready_cv.notify_all();
                        }
                    }
                }

                flush_end_bar.wait();
            }
            let elapsed_ms = f0.elapsed().as_secs_f64() * 1000.0;

            // Stop guest writers for this frame, then run a final catch-all sync & byte-exact check!
            guest_active.store(false, Ordering::Release);
            guest_end_bar.wait();

            // Final catch-all guard+copy over full pool (only checks blocks modified after last flush)
            // Not timed as part of the 40-flush frame, purely to verify ZERO writes were missed by guards!
            {
                let mut catch_dirty = vec![Vec::new()];
                let mb = match mode {
                    PartAMode::Convoy6T { max_bridge } | PartAMode::ProdCons { max_bridge } => max_bridge,
                };
                eng.guard_spans_batch(&full_pool_span, mb, &mut catch_dirty);
                for &b in &catch_dirty[0] {
                    unsafe {
                        std::ptr::copy_nonoverlapping(
                            (guest_base + b * BLOCK) as *const u8,
                            (host_base + b * BLOCK) as *mut u8,
                            BLOCK,
                        );
                    }
                }
            }

            // Byte-exact verification on every 5th measured frame (and last frame) to keep runtime snappy
            if f >= warmup && ((f - warmup) % 5 == 0 || f == warmup + frames - 1) {
                let mut missed = 0usize;
                for b in 0..NUM_BLOCKS {
                    let vp = (verify_base + b * BLOCK) as *const u64;
                    let hp = (host_base + b * BLOCK) as *const u64;
                    unsafe {
                        if vp.read() != hp.read()
                            || vp.add(511).read() != hp.add(511).read()
                            || vp.add(8191).read() != hp.add(8191).read()
                        {
                            missed += 1;
                        }
                    }
                }
                total_missed += missed;
            }

            if f >= warmup {
                frame_ms.push(elapsed_ms);
            }
        }

        // Clean shutdown of persistent pools
        guest_stop.store(true, Ordering::Relaxed);
        guest_start_bar.wait();
        for h in guest_handles {
            let _ = h.join();
        }
        worker_stop.store(true, Ordering::Relaxed);
        flush_start_bar.wait();
        for h in worker_handles {
            let _ = h.join();
        }

        frame_ms.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let mean = frame_ms.iter().sum::<f64>() / frame_ms.len() as f64;
        let p90 = frame_ms[(frame_ms.len() * 9 / 10).min(frame_ms.len() - 1)];
        let nf = frames as f64;

        RefreshRow {
            variant: name.to_string(),
            bg_threads,
            wall_ms_per_frame: mean,
            p90_ms: p90,
            speedup_vs_base: 1.0,
            vp_calls_per_frame: eng.vp_calls.load(Ordering::Relaxed) as f64 / nf,
            vp_blocks_per_frame: eng.vp_blocks.load(Ordering::Relaxed) as f64 / nf,
            vp_ms_per_frame: eng.vp_ns.load(Ordering::Relaxed) as f64 / 1e6 / nf,
            lock_wait_ms_per_frame: eng.lock_wait_ns.load(Ordering::Relaxed) as f64 / 1e6 / nf,
            move_ms_per_frame: move_ns.load(Ordering::Relaxed) as f64 / 1e6 / nf,
            faults_per_frame: eng.faults.load(Ordering::Relaxed) as f64 / nf,
            fault_vp_ms_per_frame: eng.fault_vp_ns.load(Ordering::Relaxed) as f64 / 1e6 / nf,
            opening_restores_per_frame: eng.opening_restores.load(Ordering::Relaxed) as f64 / nf,
            copied_mb_per_frame: copied_bytes.load(Ordering::Relaxed) as f64 / (1024.0 * 1024.0) / nf,
            missed_writes: total_missed,
            verified_ok: total_missed == 0,
        }
    }

    // -------------------------------------------------------------------------
    // D3D12 Device Creation
    // -------------------------------------------------------------------------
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

    // -------------------------------------------------------------------------
    // Part B1: `send::take` on Real D3D12 UPLOAD WC Buffer
    // -------------------------------------------------------------------------
    fn run_part_b1(device: &ID3D12Device, bg_threads: usize) -> windows::core::Result<Vec<SendTakeRow>> {
        let _bg = if bg_threads > 0 {
            Some(BgContention::start(bg_threads))
        } else {
            None
        };

        const SUBMITS: usize = 16;
        const RUNS_PER_SUB: usize = 26; // 416 runs/f (matches EXP-018 410-464 runs/f)
        const RUN_BYTES: usize = 60 * 1024; // 26 * 60 KiB = 1.52 MiB/submit = 24.4 MiB/f!
        const SCATTER_WORDS_PER_SUB: usize = 3500; // 56,000 scatter words/f (matches EXP-018 57,176!)
        const BUF_SIZE: usize = 32 << 20;

        let heap_props = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_UPLOAD,
            ..Default::default()
        };
        let buf_desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: BUF_SIZE as u64,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: DXGI_FORMAT_UNKNOWN,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            Flags: D3D12_RESOURCE_FLAG_NONE,
            ..Default::default()
        };
        let mut upload_buf: Option<ID3D12Resource> = None;
        unsafe {
            device.CreateCommittedResource(
                &heap_props,
                D3D12_HEAP_FLAG_NONE,
                &buf_desc,
                D3D12_RESOURCE_STATE_GENERIC_READ,
                None,
                &mut upload_buf,
            )?;
        }
        let upload_buf = upload_buf.unwrap();
        let mut wc_ptr: *mut std::ffi::c_void = std::ptr::null_mut();
        unsafe {
            upload_buf.Map(0, None, Some(&mut wc_ptr))?;
        }
        let wc_base = wc_ptr as usize;

        // Cached system RAM source (simulating shadow.card_data())
        let mut src_mem = vec![0x5Au8; BUF_SIZE];
        for (i, b) in src_mem.iter_mut().enumerate().step_by(4096) {
            *b = (i >> 12) as u8;
        }
        let src_base = src_mem.as_ptr() as usize;

        // Precompute submit copy descriptors & scatter offsets
        let mut runs: Vec<(usize, usize, usize)> = Vec::with_capacity(RUNS_PER_SUB);
        let mut dst_off = 0usize;
        for r in 0..RUNS_PER_SUB {
            let s_off = (r * 131072) % (BUF_SIZE - RUN_BYTES);
            runs.push((src_base + s_off, wc_base + dst_off, RUN_BYTES));
            dst_off += RUN_BYTES;
        }
        let scatter_dst = wc_base + dst_off;
        let scatter_offsets: Vec<usize> = (0..SCATTER_WORDS_PER_SUB)
            .map(|i| ((i * 68) % (BUF_SIZE - 16)) & !3)
            .collect();

        // Persistent pool supporting 1T, 4T, 6T + optional spin wakeup
        #[derive(Clone, Copy)]
        struct SendCfg {
            name: &'static str,
            threads: usize,
            staged64: bool,
            spin_us: u64,
        }
        let configs = [
            SendCfg { name: "B1_1t_raw8b", threads: 1, staged64: false, spin_us: 0 },
            SendCfg { name: "B2_1t_staged64b", threads: 1, staged64: true, spin_us: 0 },
            SendCfg { name: "B3_4t_256k_staged64b", threads: 4, staged64: true, spin_us: 0 },
            SendCfg { name: "B4_6t_256k_staged64b", threads: 6, staged64: true, spin_us: 0 },
            SendCfg { name: "B5_6t_spin50_staged64b", threads: 6, staged64: true, spin_us: 50 },
        ];

        let frames = 60usize;
        let warmup = 10usize;
        let total_bytes_per_frame =
            (SUBMITS * (RUNS_PER_SUB * RUN_BYTES + SCATTER_WORDS_PER_SUB * 8)) as f64;
        let mut rows = Vec::new();
        let mut base_ms = 0.0f64;

        for cfg in configs {
            // Build persistent worker pool for cfg.threads
            let active_threads = cfg.threads;
            let stop = Arc::new(AtomicBool::new(false));
            let gen = Arc::new(AtomicU32::new(0));
            let done_cnt = Arc::new(AtomicU32::new(0));
            let cv_pair = Arc::new((Mutex::new(0u32), Condvar::new()));
            let runs_arc = Arc::new(runs.clone());
            let scat_arc = Arc::new(scatter_offsets.clone());

            let mut handles = Vec::new();
            for wid in 1..active_threads {
                let stop_c = stop.clone();
                let gen_c = gen.clone();
                let done_c = done_cnt.clone();
                let cvp = cv_pair.clone();
                let runs_c = runs_arc.clone();
                let scat_c = scat_arc.clone();
                let spin_us = cfg.spin_us;
                let staged = cfg.staged64;
                handles.push(std::thread::spawn(move || {
                    let mut my_gen = 0u32;
                    loop {
                        let target = my_gen.wrapping_add(1);
                        if spin_us > 0 {
                            let s0 = Instant::now();
                            while gen_c.load(Ordering::Acquire) != target {
                                if s0.elapsed() >= Duration::from_micros(spin_us) {
                                    break;
                                }
                                std::hint::spin_loop();
                            }
                        }
                        if gen_c.load(Ordering::Acquire) != target {
                            let (lock, cv) = &*cvp;
                            let mut g = lock.lock().unwrap();
                            while *g != target && !stop_c.load(Ordering::Relaxed) {
                                g = cv.wait(g).unwrap();
                            }
                        }
                        if stop_c.load(Ordering::Relaxed) {
                            break;
                        }
                        my_gen = target;

                        // Partition runs evenly across active_threads
                        let per = runs_c.len().div_ceil(active_threads);
                        let lo = (wid * per).min(runs_c.len());
                        let hi = ((wid + 1) * per).min(runs_c.len());
                        for &(s, d, n) in &runs_c[lo..hi] {
                            unsafe {
                                std::ptr::copy_nonoverlapping(s as *const u8, d as *mut u8, n);
                            }
                        }
                        // Partition scatter words too
                        let sper = scat_c.len().div_ceil(active_threads);
                        let slo = (wid * sper).min(scat_c.len());
                        let shi = ((wid + 1) * sper).min(scat_c.len());
                        do_scatter(src_base, scatter_dst + slo * 8, &scat_c[slo..shi], staged);

                        done_c.fetch_add(1, Ordering::Release);
                    }
                }));
            }

            let mut fms = Vec::with_capacity(frames);
            for f in 0..(warmup + frames) {
                let t0 = Instant::now();
                for _sub in 0..SUBMITS {
                    if active_threads == 1 {
                        for &(s, d, n) in runs_arc.iter() {
                            unsafe {
                                std::ptr::copy_nonoverlapping(s as *const u8, d as *mut u8, n);
                            }
                        }
                        do_scatter(src_base, scatter_dst, &scat_arc, cfg.staged64);
                    } else {
                        done_cnt.store(0, Ordering::Relaxed);
                        let next_g = gen.load(Ordering::Relaxed).wrapping_add(1);
                        gen.store(next_g, Ordering::Release);
                        {
                            let (lock, cv) = &*cv_pair;
                            let mut g = lock.lock().unwrap();
                            *g = next_g;
                            cv.notify_all();
                        }
                        // Main thread executes slice 0
                        let per = runs_arc.len().div_ceil(active_threads);
                        let hi = per.min(runs_arc.len());
                        for &(s, d, n) in &runs_arc[0..hi] {
                            unsafe {
                                std::ptr::copy_nonoverlapping(s as *const u8, d as *mut u8, n);
                            }
                        }
                        let sper = scat_arc.len().div_ceil(active_threads);
                        let shi = sper.min(scat_arc.len());
                        do_scatter(src_base, scatter_dst, &scat_arc[0..shi], cfg.staged64);

                        let wait_for = (active_threads - 1) as u32;
                        while done_cnt.load(Ordering::Acquire) < wait_for {
                            std::hint::spin_loop();
                        }
                    }
                }
                let dt = t0.elapsed().as_secs_f64() * 1000.0;
                if f >= warmup {
                    fms.push(dt);
                }
            }

            stop.store(true, Ordering::Relaxed);
            {
                let (lock, cv) = &*cv_pair;
                let mut g = lock.lock().unwrap();
                *g = g.wrapping_add(1);
                cv.notify_all();
            }
            for h in handles {
                let _ = h.join();
            }

            fms.sort_by(|a, b| a.partial_cmp(b).unwrap());
            let mean = fms.iter().sum::<f64>() / fms.len() as f64;
            let p90 = fms[(fms.len() * 9 / 10).min(fms.len() - 1)];
            if base_ms == 0.0 {
                base_ms = mean;
            }
            let gbps = (total_bytes_per_frame / (mean / 1000.0)) / (1024.0 * 1024.0 * 1024.0);
            rows.push(SendTakeRow {
                variant: cfg.name.to_string(),
                bg_threads,
                ms_per_frame: mean,
                p90_ms: p90,
                speedup_vs_base: base_ms / mean,
                eff_gbps: gbps,
            });
        }

        unsafe {
            upload_buf.Unmap(0, None);
        }
        Ok(rows)
    }

    #[inline(always)]
    fn do_scatter(src_base: usize, dst_ptr: usize, offsets: &[usize], staged64: bool) {
        if !staged64 {
            let mut to = dst_ptr as *mut [u32; 2];
            for &off in offsets {
                unsafe {
                    let word = ((src_base + off) as *const u32).read_unaligned();
                    to.write([off as u32, word]);
                    to = to.add(1);
                }
            }
        } else {
            // 64-byte L1-staged burst (8 x [u32; 2] pairs = 1 full cache line per WC burst)
            let mut to = dst_ptr as *mut [u32; 2];
            let mut buf = [[0u32; 2]; 8];
            let mut chunks = offsets.chunks_exact(8);
            for chunk in &mut chunks {
                for (k, &off) in chunk.iter().enumerate() {
                    let word = unsafe { ((src_base + off) as *const u32).read_unaligned() };
                    buf[k] = [off as u32, word];
                }
                unsafe {
                    std::ptr::copy_nonoverlapping(buf.as_ptr(), to, 8);
                    to = to.add(8);
                }
            }
            for &off in chunks.remainder() {
                unsafe {
                    let word = ((src_base + off) as *const u32).read_unaligned();
                    to.write([off as u32, word]);
                    to = to.add(1);
                }
            }
        }
    }

    // -------------------------------------------------------------------------
    // Part B2: `write_multi_descriptors` on Real RTX 5080 D3D12 Device
    // -------------------------------------------------------------------------
    fn run_part_b2(device: &ID3D12Device) -> windows::core::Result<Vec<MultiDescRow>> {
        const PASSES: usize = 24; // 10 rehash + 14 compare passes/f (EXP-018)
        const PAIRS_PER_PASS: usize = 40; // 960 pairs/f = 1,920 descriptors/f
        const NUM_BUFS: usize = 64;
        const MULTI_MAX_BUFS: usize = 1024;
        const MULTI_SLOTS: usize = 16;

        let inc = unsafe {
            device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV) as usize
        };

        let sv_heap: ID3D12DescriptorHeap = unsafe {
            device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                NumDescriptors: (MULTI_SLOTS * MULTI_MAX_BUFS * 2) as u32,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                NodeMask: 0,
            })?
        };
        let cpu_heap: ID3D12DescriptorHeap = unsafe {
            device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                NumDescriptors: (NUM_BUFS * 2) as u32,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_NONE,
                NodeMask: 0,
            })?
        };

        let sv_cpu0 = unsafe { sv_heap.GetCPUDescriptorHandleForHeapStart().ptr };
        let cache_cpu0 = unsafe { cpu_heap.GetCPUDescriptorHandleForHeapStart().ptr };

        let heap_props = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_DEFAULT,
            ..Default::default()
        };
        let mut bufs: Vec<(ID3D12Resource, ID3D12Resource)> = Vec::with_capacity(NUM_BUFS);
        for i in 0..NUM_BUFS {
            let bdesc = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                Width: 65536,
                Height: 1,
                DepthOrArraySize: 1,
                MipLevels: 1,
                Format: DXGI_FORMAT_UNKNOWN,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
                ..Default::default()
            };
            let hdesc = D3D12_RESOURCE_DESC {
                Width: 1024,
                ..bdesc
            };
            let mut b: Option<ID3D12Resource> = None;
            let mut h: Option<ID3D12Resource> = None;
            unsafe {
                device.CreateCommittedResource(
                    &heap_props,
                    D3D12_HEAP_FLAG_NONE,
                    &bdesc,
                    D3D12_RESOURCE_STATE_COMMON,
                    None,
                    &mut b,
                )?;
                device.CreateCommittedResource(
                    &heap_props,
                    D3D12_HEAP_FLAG_NONE,
                    &hdesc,
                    D3D12_RESOURCE_STATE_COMMON,
                    None,
                    &mut h,
                )?;
            }
            let (b, h) = (b.unwrap(), h.unwrap());
            // Pre-populate CPU descriptor cache (for M2 & M3)
            let srv = D3D12_SHADER_RESOURCE_VIEW_DESC {
                Format: DXGI_FORMAT_R32_TYPELESS,
                ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
                Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                    Buffer: D3D12_BUFFER_SRV {
                        FirstElement: 0,
                        NumElements: 65536 / 4,
                        StructureByteStride: 0,
                        Flags: D3D12_BUFFER_SRV_FLAG_RAW,
                    },
                },
            };
            let uav = D3D12_UNORDERED_ACCESS_VIEW_DESC {
                Format: DXGI_FORMAT_R32_TYPELESS,
                ViewDimension: D3D12_UAV_DIMENSION_BUFFER,
                Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
                    Buffer: D3D12_BUFFER_UAV {
                        FirstElement: 0,
                        NumElements: 1024 / 4,
                        StructureByteStride: 0,
                        CounterOffsetInBytes: 0,
                        Flags: D3D12_BUFFER_UAV_FLAG_RAW,
                    },
                },
            };
            unsafe {
                device.CreateShaderResourceView(
                    &b,
                    Some(&srv),
                    D3D12_CPU_DESCRIPTOR_HANDLE { ptr: cache_cpu0 + (i * 2) * inc },
                );
                device.CreateUnorderedAccessView(
                    &h,
                    None,
                    Some(&uav),
                    D3D12_CPU_DESCRIPTOR_HANDLE { ptr: cache_cpu0 + (i * 2 + 1) * inc },
                );
            }
            bufs.push((b, h));
        }

        let frames = 200usize;
        let warmup = 20usize;

        // M1: Current (GetDesc + CreateSRV + CreateUAV per pair)
        let mut t1 = 0.0f64;
        for f in 0..(warmup + frames) {
            let s = Instant::now();
            for p in 0..PASSES {
                let slot = p % MULTI_SLOTS;
                let base_idx = slot * (MULTI_MAX_BUFS * 2);
                let srv_base = base_idx;
                let uav_base = base_idx + MULTI_MAX_BUFS;
                for b in 0..PAIRS_PER_PASS {
                    let idx = (p * 7 + b) % NUM_BUFS;
                    let (buf, hash) = &bufs[idx];
                    unsafe {
                        let bw = (buf.GetDesc().Width / 4) as u32;
                        let hw = (hash.GetDesc().Width / 4) as u32;
                        let srv = D3D12_SHADER_RESOURCE_VIEW_DESC {
                            Format: DXGI_FORMAT_R32_TYPELESS,
                            ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
                            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                                Buffer: D3D12_BUFFER_SRV {
                                    FirstElement: 0,
                                    NumElements: bw,
                                    StructureByteStride: 0,
                                    Flags: D3D12_BUFFER_SRV_FLAG_RAW,
                                },
                            },
                        };
                        let uav = D3D12_UNORDERED_ACCESS_VIEW_DESC {
                            Format: DXGI_FORMAT_R32_TYPELESS,
                            ViewDimension: D3D12_UAV_DIMENSION_BUFFER,
                            Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
                                Buffer: D3D12_BUFFER_UAV {
                                    FirstElement: 0,
                                    NumElements: hw,
                                    StructureByteStride: 0,
                                    CounterOffsetInBytes: 0,
                                    Flags: D3D12_BUFFER_UAV_FLAG_RAW,
                                },
                            },
                        };
                        device.CreateShaderResourceView(
                            buf,
                            Some(&srv),
                            D3D12_CPU_DESCRIPTOR_HANDLE { ptr: sv_cpu0 + (srv_base + b) * inc },
                        );
                        device.CreateUnorderedAccessView(
                            hash,
                            None,
                            Some(&uav),
                            D3D12_CPU_DESCRIPTOR_HANDLE { ptr: sv_cpu0 + (uav_base + b) * inc },
                        );
                    }
                }
            }
            if f >= warmup {
                t1 += s.elapsed().as_secs_f64() * 1000.0;
            }
        }
        let m1_ms = t1 / frames as f64;

        // M2: Cached CPU heap + CopyDescriptorsSimple(1)
        let mut t2 = 0.0f64;
        for f in 0..(warmup + frames) {
            let s = Instant::now();
            for p in 0..PASSES {
                let slot = p % MULTI_SLOTS;
                let base_idx = slot * (MULTI_MAX_BUFS * 2);
                let srv_base = base_idx;
                let uav_base = base_idx + MULTI_MAX_BUFS;
                for b in 0..PAIRS_PER_PASS {
                    let idx = (p * 7 + b) % NUM_BUFS;
                    unsafe {
                        device.CopyDescriptorsSimple(
                            1,
                            D3D12_CPU_DESCRIPTOR_HANDLE { ptr: sv_cpu0 + (srv_base + b) * inc },
                            D3D12_CPU_DESCRIPTOR_HANDLE { ptr: cache_cpu0 + (idx * 2) * inc },
                            D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                        );
                        device.CopyDescriptorsSimple(
                            1,
                            D3D12_CPU_DESCRIPTOR_HANDLE { ptr: sv_cpu0 + (uav_base + b) * inc },
                            D3D12_CPU_DESCRIPTOR_HANDLE { ptr: cache_cpu0 + (idx * 2 + 1) * inc },
                            D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                        );
                    }
                }
            }
            if f >= warmup {
                t2 += s.elapsed().as_secs_f64() * 1000.0;
            }
        }
        let m2_ms = t2 / frames as f64;

        // M3: Cached CPU heap + 2 batched CopyDescriptors per pass (1 SRV table, 1 UAV table)
        let mut src_srvs = [D3D12_CPU_DESCRIPTOR_HANDLE { ptr: 0 }; PAIRS_PER_PASS];
        let mut src_uavs = [D3D12_CPU_DESCRIPTOR_HANDLE { ptr: 0 }; PAIRS_PER_PASS];
        let ones = [1u32; PAIRS_PER_PASS];
        let mut t3 = 0.0f64;
        for f in 0..(warmup + frames) {
            let s = Instant::now();
            for p in 0..PASSES {
                let slot = p % MULTI_SLOTS;
                let base_idx = slot * (MULTI_MAX_BUFS * 2);
                let srv_base = base_idx;
                let uav_base = base_idx + MULTI_MAX_BUFS;
                for b in 0..PAIRS_PER_PASS {
                    let idx = (p * 7 + b) % NUM_BUFS;
                    src_srvs[b] = D3D12_CPU_DESCRIPTOR_HANDLE { ptr: cache_cpu0 + (idx * 2) * inc };
                    src_uavs[b] = D3D12_CPU_DESCRIPTOR_HANDLE { ptr: cache_cpu0 + (idx * 2 + 1) * inc };
                }
                let dst_srv = [D3D12_CPU_DESCRIPTOR_HANDLE { ptr: sv_cpu0 + srv_base * inc }];
                let dst_uav = [D3D12_CPU_DESCRIPTOR_HANDLE { ptr: sv_cpu0 + uav_base * inc }];
                let dst_n = [PAIRS_PER_PASS as u32];
                unsafe {
                    device.CopyDescriptors(
                        1,
                        dst_srv.as_ptr(),
                        Some(dst_n.as_ptr()),
                        PAIRS_PER_PASS as u32,
                        src_srvs.as_ptr(),
                        Some(ones.as_ptr()),
                        D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                    );
                    device.CopyDescriptors(
                        1,
                        dst_uav.as_ptr(),
                        Some(dst_n.as_ptr()),
                        PAIRS_PER_PASS as u32,
                        src_uavs.as_ptr(),
                        Some(ones.as_ptr()),
                        D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                    );
                }
            }
            if f >= warmup {
                t3 += s.elapsed().as_secs_f64() * 1000.0;
            }
        }
        let m3_ms = t3 / frames as f64;

        Ok(vec![
            MultiDescRow {
                variant: "M1_current_GetDesc_CreateSRV_UAV".to_string(),
                ms_per_frame: m1_ms,
                speedup_vs_base: 1.0,
                d3d_calls_per_frame: PASSES * PAIRS_PER_PASS * 4,
            },
            MultiDescRow {
                variant: "M2_cached_CopyDescriptorsSimple".to_string(),
                ms_per_frame: m2_ms,
                speedup_vs_base: m1_ms / m2_ms,
                d3d_calls_per_frame: PASSES * PAIRS_PER_PASS * 2,
            },
            MultiDescRow {
                variant: "M3_cached_CopyDescriptors_batched".to_string(),
                ms_per_frame: m3_ms,
                speedup_vs_base: m1_ms / m3_ms,
                d3d_calls_per_frame: PASSES * 2,
            },
        ])
    }

    pub fn run(json_out: Option<&str>) {
        let (adapter, device) = create_device().expect("D3D12 device");
        println!("=== EXP-023 CALIBRATED SILICON BENCH ({adapter}) ===");
        println!("Pool: 384 MiB MEM_MAPPED (6,144 x 64 KiB) | 40 flushes x 5 spans | 8 guest writers | 6 refresh workers");

        // Allocate real 384 MiB MEM_MAPPED dual-view section
        let (hmap, guest_ptr, verify_ptr) = unsafe {
            let hi = ((POOL_BYTES as u64) >> 32) as u32;
            let lo = (POOL_BYTES as u64) as u32;
            let h = CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                std::ptr::null(),
                PAGE_READWRITE,
                hi,
                lo,
                std::ptr::null(),
            );
            assert!(!h.is_null(), "CreateFileMappingW failed");
            let g = MapViewOfFile(h, FILE_MAP_ALL_ACCESS, 0, 0, POOL_BYTES).Value as *mut u8;
            let v = MapViewOfFile(h, FILE_MAP_ALL_ACCESS, 0, 0, POOL_BYTES).Value as *mut u8;
            assert!(!g.is_null() && !v.is_null(), "MapViewOfFile failed");
            std::ptr::write_bytes(v, 0, POOL_BYTES);
            (h, g, v)
        };
        let mut host_copy = vec![0u8; POOL_BYTES];
        let eng = Arc::new(GuardEngine::new(guest_ptr as usize));
        ACTIVE_ENGINE.store(Arc::as_ptr(&eng) as *mut GuardEngine, Ordering::Release);
        let veh = unsafe { AddVectoredExceptionHandler(1, Some(veh_handler)) };
        assert!(!veh.is_null(), "AddVectoredExceptionHandler failed");

        let mut part_a = Vec::new();
        for &bg in &[0usize, 14usize] {
            println!("\n--- PART A: refreshes (bg_contention={bg} threads) ---");
            println!(
                "{:<22} | {:>7} | {:>7} | {:>6} | {:>6} | {:>7} | {:>7} | {:>6} | {:>6} | {:>5} | {:>4}",
                "VARIANT", "WALL", "P90", "SPDUP", "VP#", "VP_MS", "LOCKWT", "MOVE", "FAULTS", "RST", "OK"
            );
            println!("{}", "-".repeat(108));
            let specs = [
                ("A1_base_6t_convoy", PartAMode::Convoy6T { max_bridge: 0 }),
                ("A2_6t_bridged_g8", PartAMode::Convoy6T { max_bridge: 8 }),
                ("A3_prod_cons_g0", PartAMode::ProdCons { max_bridge: 0 }),
                ("A4_prod_cons_g4", PartAMode::ProdCons { max_bridge: 4 }),
                ("A5_prod_cons_g8", PartAMode::ProdCons { max_bridge: 8 }),
                ("A6_prod_cons_g16", PartAMode::ProdCons { max_bridge: 16 }),
            ];
            let mut base_wall = 0.0f64;
            for (vname, mode) in specs {
                let mut row = run_part_a_variant(
                    vname,
                    mode,
                    bg,
                    25,
                    5,
                    guest_ptr as usize,
                    verify_ptr as usize,
                    &mut host_copy,
                    &eng,
                );
                if base_wall == 0.0 {
                    base_wall = row.wall_ms_per_frame;
                }
                row.speedup_vs_base = base_wall / row.wall_ms_per_frame;
                println!(
                    "{:<22} | {:>5.2}ms | {:>5.2}ms | {:>5.2}x | {:>6.0} | {:>5.2}ms | {:>5.2}ms | {:>4.2}ms | {:>6.0} | {:>5.1} | {:>4}",
                    row.variant,
                    row.wall_ms_per_frame,
                    row.p90_ms,
                    row.speedup_vs_base,
                    row.vp_calls_per_frame,
                    row.vp_ms_per_frame,
                    row.lock_wait_ms_per_frame,
                    row.move_ms_per_frame,
                    row.faults_per_frame,
                    row.opening_restores_per_frame,
                    if row.verified_ok { "PASS" } else { "FAIL" }
                );
                part_a.push(row);
            }
        }

        // Cleanup VEH & views
        eng.reset_all_rw();
        unsafe {
            RemoveVectoredExceptionHandler(veh);
            ACTIVE_ENGINE.store(std::ptr::null_mut(), Ordering::Release);
            UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS { Value: guest_ptr as *mut _ });
            UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS { Value: verify_ptr as *mut _ });
            CloseHandle(hmap);
        }

        // Part B1: send::take on real D3D12 UPLOAD WC
        let mut part_b1 = Vec::new();
        for &bg in &[0usize, 14usize] {
            println!("\n--- PART B1: send::take on Real D3D12 UPLOAD WC (24.4 MiB + 56k scatter/f, bg={bg}) ---");
            println!(
                "{:<26} | {:>7} | {:>7} | {:>6} | {:>8}",
                "VARIANT", "MEAN", "P90", "SPDUP", "EFF_GB/s"
            );
            println!("{}", "-".repeat(66));
            let rows = run_part_b1(&device, bg).expect("part B1 failed");
            for r in &rows {
                println!(
                    "{:<26} | {:>5.2}ms | {:>5.2}ms | {:>5.2}x | {:>6.2} GB/s",
                    r.variant, r.ms_per_frame, r.p90_ms, r.speedup_vs_base, r.eff_gbps
                );
            }
            part_b1.extend(rows);
        }

        // Part B2: write_multi_descriptors on RTX 5080
        println!("\n--- PART B2: write_multi_descriptors (24 passes x 40 pairs = 960 pairs/f) ---");
        println!(
            "{:<36} | {:>7} | {:>6} | {:>8}",
            "VARIANT", "MEAN", "SPDUP", "D3D_CALLS"
        );
        println!("{}", "-".repeat(68));
        let part_b2 = run_part_b2(&device).expect("part B2 failed");
        for r in &part_b2 {
            println!(
                "{:<36} | {:>5.3}ms | {:>5.2}x | {:>8}",
                r.variant, r.ms_per_frame, r.speedup_vs_base, r.d3d_calls_per_frame
            );
        }

        if let Some(path) = json_out {
            let report = Exp023Report {
                adapter,
                part_a_refreshes: part_a,
                part_b1_send_take: part_b1,
                part_b2_multi_desc: part_b2,
            };
            let json = serde_json::to_string_pretty(&report).expect("serialize");
            std::fs::write(path, json).expect("write json");
            println!("\nWrote EXP-023 JSON to {path}");
        }
    }
}

#[cfg(not(windows))]
pub mod win_exp023 {
    pub fn run(_json_out: Option<&str>) {
        eprintln!("--exp023 is only supported on Windows with D3D12 + Win32 VirtualProtect/VEH");
    }
}
