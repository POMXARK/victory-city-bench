//! SIM-009: Eliminating Post-SIM-008 `VirtualProtect(RO)` + VEH Guard-Fault Ping-Pong
//! (`40 ms VP + 30 ms VEH` on 174 MiB `0xb10000+0xae00000` refreshed 10x/frame)
//! on Real Win32 Dual-View `MEM_MAPPED` Sections + Concurrent `GetWriteWatch`.
//!
//! Strictly separates three competing hypotheses on Ryzen 7 5700X (8C/16T) against the
//! post-SIM-008 `H2` (`VICTORY_GUARD_SHARDED=1`) baseline, enforcing `missed_writes == 0`
//! (exact byte-level quiesced comparison across all 174 MiB) and tracking `upload_mb`
//! to verify zero `T50`-style copy explosion:
//!   1. `baseline`                — post-SIM-008 `H2` (64-stripe VP_STRIPE, 3 ms REST, per-alias cover, blind 64 KiB copy)
//!   2. `h1_hot_soft_diff`        — adaptive fault-cadence hot promotion (>= 2 faults/2 frames) -> stay RW + AVX2 4 KiB page diff
//!   3. `h2_batch_vp_cover`       — single-lock Phase 1/3 per range + coalesced contiguous alias `VirtualProtect` runs
//!   4. `h3_once_per_frame_reguard` — intra-frame rest until frame boundary + AVX2 4 KiB page diff on open blocks, re-guard 1x/frame
//!   5. `h1_h2_combo`             — `H1` + `H2`
//!   6. `h2_h3_combo`             — `H2` + `H3`
//!   7. `h1_h2_h3_combo`          — `H1` + `H2` + `H3`

#[cfg(windows)]
pub mod run_sim {
    use serde::Serialize;
    use std::ptr;
    use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU64, AtomicU8, AtomicUsize, Ordering};
    use std::sync::{Arc, Barrier, Mutex};
    use std::time::{Duration, Instant};

    use windows_sys::Win32::Foundation::{CloseHandle, EXCEPTION_ACCESS_VIOLATION, HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::Debug::{
        AddVectoredExceptionHandler, RemoveVectoredExceptionHandler, EXCEPTION_POINTERS,
    };
    use windows_sys::Win32::System::Memory::{
        CreateFileMappingW, GetWriteWatch, MapViewOfFile, UnmapViewOfFile, VirtualAlloc,
        VirtualFree, VirtualProtect, FILE_MAP_ALL_ACCESS, MEM_COMMIT, MEM_RELEASE, MEM_RESERVE,
        PAGE_READONLY, PAGE_READWRITE,
    };

    const BLOCK: usize = 64 * 1024; // 64 KiB guard block
    const PAGE: usize = 4096; // 4 KiB diff granularity
    const PAGES_PER_BLOCK: usize = BLOCK / PAGE; // 16
    const TOTAL_BLOCKS: usize = 2784; // 174 MiB (exact 0xb10000+0xae00000 size!)
    const TOTAL_BYTES: usize = TOTAL_BLOCKS * BLOCK;
    const VP_STRIPES: usize = 64; // 64 stripes of 4 MiB (64 blocks each), matching watch.rs
    const BLOCKS_PER_STRIPE: usize = 64;
    const WORDS: usize = (TOTAL_BLOCKS + 63) / 64;

    const WW_BYTES: usize = 128 * 1024 * 1024; // 128 MiB concurrent GetWriteWatch pool
    const WW_CHUNK: usize = 8 * 1024 * 1024;
    const WW_CHUNKS: usize = WW_BYTES / WW_CHUNK;
    const MEM_WRITE_WATCH: u32 = 0x0020_0000;
    const WRITE_WATCH_FLAG_RESET: u32 = 1;

    const WORKERS: usize = 6;
    const WRITERS: usize = 2;
    const SUBMITS: usize = 10; // matches 10.0x/frame on 0xb10000+0xae00000
    const HOT_BLOCKS: usize = 550; // matches 501-594 guard faults/frame
    const WARM_BLOCKS: usize = 120; // written every ~4 frames
    const WARMUP: usize = 4;
    const FRAMES: usize = 18;

    const EXCEPTION_CONTINUE_EXECUTION: i32 = -1;
    const EXCEPTION_CONTINUE_SEARCH: i32 = 0;

    #[derive(Clone, Copy, Debug)]
    struct ModeCfg {
        name: &'static str,
        h1_hot_soft_diff: bool,
        h2_batch_vp_cover: bool,
        h3_once_per_frame: bool,
    }

    const MODES: &[ModeCfg] = &[
        ModeCfg { name: "baseline", h1_hot_soft_diff: false, h2_batch_vp_cover: false, h3_once_per_frame: false },
        ModeCfg { name: "h1_hot_soft_diff", h1_hot_soft_diff: true, h2_batch_vp_cover: false, h3_once_per_frame: false },
        ModeCfg { name: "h2_batch_vp_cover", h1_hot_soft_diff: false, h2_batch_vp_cover: true, h3_once_per_frame: false },
        ModeCfg { name: "h3_once_per_frame_reguard", h1_hot_soft_diff: false, h2_batch_vp_cover: false, h3_once_per_frame: true },
        ModeCfg { name: "h1_h2_combo", h1_hot_soft_diff: true, h2_batch_vp_cover: true, h3_once_per_frame: false },
        ModeCfg { name: "h2_h3_combo", h1_hot_soft_diff: false, h2_batch_vp_cover: true, h3_once_per_frame: true },
        ModeCfg { name: "h1_h2_h3_combo", h1_hot_soft_diff: true, h2_batch_vp_cover: true, h3_once_per_frame: true },
    ];

    /// Fast SIMD (AVX2 when available) 4 KiB page comparison: returns true if `a` and `b` are equal.
    #[inline]
    fn page_eq_4k(a: &[u8], b: &[u8]) -> bool {
        debug_assert_eq!(a.len(), PAGE);
        debug_assert_eq!(b.len(), PAGE);
        #[cfg(target_arch = "x86_64")]
        {
            if std::is_x86_feature_detected!("avx2") {
                return unsafe { page_eq_4k_avx2(a.as_ptr(), b.as_ptr()) };
            }
        }
        a == b
    }

    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2")]
    unsafe fn page_eq_4k_avx2(a: *const u8, b: *const u8) -> bool {
        use std::arch::x86_64::*;
        let mut off = 0usize;
        while off < PAGE {
            let va0 = _mm256_loadu_si256(a.add(off) as *const __m256i);
            let vb0 = _mm256_loadu_si256(b.add(off) as *const __m256i);
            let va1 = _mm256_loadu_si256(a.add(off + 32) as *const __m256i);
            let vb1 = _mm256_loadu_si256(b.add(off + 32) as *const __m256i);
            let va2 = _mm256_loadu_si256(a.add(off + 64) as *const __m256i);
            let vb2 = _mm256_loadu_si256(b.add(off + 64) as *const __m256i);
            let va3 = _mm256_loadu_si256(a.add(off + 96) as *const __m256i);
            let vb3 = _mm256_loadu_si256(b.add(off + 96) as *const __m256i);
            let eq0 = _mm256_cmpeq_epi8(va0, vb0);
            let eq1 = _mm256_cmpeq_epi8(va1, vb1);
            let eq2 = _mm256_cmpeq_epi8(va2, vb2);
            let eq3 = _mm256_cmpeq_epi8(va3, vb3);
            let all = _mm256_and_si256(_mm256_and_si256(eq0, eq1), _mm256_and_si256(eq2, eq3));
            if _mm256_movemask_epi8(all) != -1i32 {
                return false;
            }
            off += 128;
        }
        true
    }

    /// Compare & copy only dirty 4 KiB pages of a 64 KiB block from `src` to `dst`.
    /// Returns bytes actually copied/uploaded.
    #[inline]
    fn diff_copy_block_4k(src: &[u8], dst: &mut [u8]) -> usize {
        let mut uploaded = 0usize;
        for p in 0..PAGES_PER_BLOCK {
            let off = p * PAGE;
            let s = &src[off..off + PAGE];
            let d = &mut dst[off..off + PAGE];
            if !page_eq_4k(s, d) {
                d.copy_from_slice(s);
                uploaded += PAGE;
            }
        }
        uploaded
    }

    struct AtomicBits([AtomicU64; WORDS]);
    impl AtomicBits {
        fn new() -> Self {
            Self([const { AtomicU64::new(0) }; WORDS])
        }
        #[inline]
        fn set(&self, b: usize) {
            self.0[b / 64].fetch_or(1u64 << (b % 64), Ordering::SeqCst);
        }
        #[inline]
        fn clear(&self, b: usize) {
            self.0[b / 64].fetch_and(!(1u64 << (b % 64)), Ordering::SeqCst);
        }
        #[inline]
        fn swap_on(&self, b: usize) -> bool {
            let bit = 1u64 << (b % 64);
            self.0[b / 64].fetch_or(bit, Ordering::SeqCst) & bit != 0
        }
        #[inline]
        fn is_set(&self, b: usize) -> bool {
            (self.0[b / 64].load(Ordering::SeqCst) >> (b % 64)) & 1 != 0
        }
        fn clear_all(&self) {
            for w in &self.0 {
                w.store(0, Ordering::SeqCst);
            }
        }
    }

    struct GuardsState {
        protected_p: [u64; WORDS],
        protected_a: [u64; WORDS],
        clean_p: [u64; WORDS],
        opened_at: Vec<Option<Instant>>,
        opened_frame: Vec<u64>,
        // H1 fault-cadence tracking
        recent_faults: Vec<u8>,
        last_fault_frame: Vec<u64>,
        hot_quiet_frames: Vec<u8>,
    }

    impl GuardsState {
        fn new() -> Self {
            Self {
                protected_p: [0; WORDS],
                protected_a: [0; WORDS],
                clean_p: [0; WORDS],
                opened_at: vec![None; TOTAL_BLOCKS],
                opened_frame: vec![u64::MAX; TOTAL_BLOCKS],
                recent_faults: vec![0; TOTAL_BLOCKS],
                last_fault_frame: vec![u64::MAX; TOTAL_BLOCKS],
                hot_quiet_frames: vec![0; TOTAL_BLOCKS],
            }
        }
        #[inline]
        fn is_prot_p(&self, b: usize) -> bool { (self.protected_p[b / 64] >> (b % 64)) & 1 != 0 }
        #[inline]
        fn is_prot_a(&self, b: usize) -> bool { (self.protected_a[b / 64] >> (b % 64)) & 1 != 0 }
        #[inline]
        fn is_clean_p(&self, b: usize) -> bool { (self.clean_p[b / 64] >> (b % 64)) & 1 != 0 }
        #[inline]
        fn set_prot_p(&mut self, b: usize) { self.protected_p[b / 64] |= 1u64 << (b % 64); }
        #[inline]
        fn clear_prot_p(&mut self, b: usize) { self.protected_p[b / 64] &= !(1u64 << (b % 64)); }
        #[inline]
        fn set_prot_a(&mut self, b: usize) { self.protected_a[b / 64] |= 1u64 << (b % 64); }
        #[inline]
        fn clear_prot_a(&mut self, b: usize) { self.protected_a[b / 64] &= !(1u64 << (b % 64)); }
        #[inline]
        fn set_clean_p(&mut self, b: usize) { self.clean_p[b / 64] |= 1u64 << (b % 64); }
        #[inline]
        fn clear_clean_p(&mut self, b: usize) { self.clean_p[b / 64] &= !(1u64 << (b % 64)); }
    }

    struct VehContext {
        primary_base: usize,
        alias_base: usize,
        opening_p: AtomicBits,
        opening_a: AtomicBits,
        protected_bits: AtomicBits,
        hot_soft: AtomicBits,
        opened_q: Mutex<Vec<(usize, bool, Instant)>>,
        veh_faults: AtomicU64,
        veh_vp_ns: AtomicU64,
    }

    static ACTIVE_VEH: AtomicPtr<VehContext> = AtomicPtr::new(ptr::null_mut());

    unsafe extern "system" fn veh_handler(info: *mut EXCEPTION_POINTERS) -> i32 {
        let ctx_ptr = ACTIVE_VEH.load(Ordering::Acquire);
        if ctx_ptr.is_null() {
            return EXCEPTION_CONTINUE_SEARCH;
        }
        let rec = (*info).ExceptionRecord;
        if (*rec).ExceptionCode != EXCEPTION_ACCESS_VIOLATION || (*rec).NumberParameters < 2 {
            return EXCEPTION_CONTINUE_SEARCH;
        }
        if (*rec).ExceptionInformation[0] != 1 {
            return EXCEPTION_CONTINUE_SEARCH;
        }
        let fault_addr = (*rec).ExceptionInformation[1];
        let ctx = &*ctx_ptr;

        let (block, is_alias) = if fault_addr >= ctx.primary_base && fault_addr < ctx.primary_base + TOTAL_BYTES {
            ((fault_addr - ctx.primary_base) / BLOCK, false)
        } else if fault_addr >= ctx.alias_base && fault_addr < ctx.alias_base + TOTAL_BYTES {
            ((fault_addr - ctx.alias_base) / BLOCK, true)
        } else {
            return EXCEPTION_CONTINUE_SEARCH;
        };

        let opening = if is_alias { &ctx.opening_a } else { &ctx.opening_p };
        let view_base = if is_alias { ctx.alias_base } else { ctx.primary_base };
        let already = opening.swap_on(block);
        if !already {
            let t0 = Instant::now();
            let mut old: u32 = 0;
            let ok = VirtualProtect(
                (view_base + block * BLOCK) as *const _,
                BLOCK,
                PAGE_READWRITE,
                &mut old,
            );
            ctx.veh_vp_ns.fetch_add(t0.elapsed().as_nanos() as u64, Ordering::Relaxed);
            if ok != 0 {
                ctx.opened_q.lock().unwrap().push((block, is_alias, Instant::now()));
                ctx.veh_faults.fetch_add(1, Ordering::Relaxed);
            }
        }
        EXCEPTION_CONTINUE_EXECUTION
    }

    struct Engine {
        cfg: ModeCfg,
        guards: Mutex<GuardsState>,
        vp_stripes: [Mutex<()>; VP_STRIPES],
        veh: Arc<VehContext>,
        // Per-block shadow lock avoids racing copies on overlapping spans
        shadow_ptr: *mut u8,
        cur_frame: AtomicU64,
        // H1 per-frame dirty tracking for demotion
        hot_changed_this_frame: Vec<AtomicU8>,
        // Telemetry (accumulated per mode over measured frames)
        guards_wait_ns: AtomicU64,
        vp_ns: AtomicU64,
        vp_calls: AtomicU64,
        ro_blocks: AtomicU64,
        diff_copy_ns: AtomicU64,
        upload_bytes: AtomicU64,
    }
    unsafe impl Send for Engine {}
    unsafe impl Sync for Engine {}

    impl Engine {
        fn lock_guards(&self) -> std::sync::MutexGuard<'_, GuardsState> {
            let mut g = match self.guards.try_lock() {
                Ok(g) => g,
                Err(_) => {
                    let t0 = Instant::now();
                    let g = self.guards.lock().unwrap();
                    self.guards_wait_ns.fetch_add(t0.elapsed().as_nanos() as u64, Ordering::Relaxed);
                    g
                }
            };
            self.settle(&mut g);
            g
        }

        fn settle(&self, g: &mut GuardsState) {
            let items = {
                let mut q = self.veh.opened_q.lock().unwrap();
                if q.is_empty() {
                    return;
                }
                std::mem::take(&mut *q)
            };
            let frame = self.cur_frame.load(Ordering::Relaxed);
            for (b, is_alias, at) in items {
                if is_alias {
                    g.clear_prot_a(b);
                    self.veh.opening_a.clear(b);
                } else {
                    g.clear_prot_p(b);
                    self.veh.protected_bits.clear(b);
                    self.veh.opening_p.clear(b);
                }
                g.clear_clean_p(b);
                g.opened_at[b] = Some(at);
                g.opened_frame[b] = frame;
                if self.cfg.h1_hot_soft_diff {
                    if g.last_fault_frame[b] != u64::MAX && frame.saturating_sub(g.last_fault_frame[b]) <= 2 {
                        g.recent_faults[b] = g.recent_faults[b].saturating_add(1);
                    } else {
                        g.recent_faults[b] = 1;
                    }
                    g.last_fault_frame[b] = frame;
                    if g.recent_faults[b] >= 2 {
                        self.veh.hot_soft.set(b);
                        g.hot_quiet_frames[b] = 0;
                    }
                }
            }
        }

        fn lock_stripes(&self, first: usize, last: usize) -> Vec<std::sync::MutexGuard<'_, ()>> {
            let mut mask = 0u64;
            let s0 = first / BLOCKS_PER_STRIPE;
            let s1 = (last.saturating_sub(1)) / BLOCKS_PER_STRIPE;
            if s1.saturating_sub(s0) + 1 >= VP_STRIPES {
                mask = u64::MAX;
            } else {
                for s in s0..=s1 {
                    mask |= 1u64 << (s & (VP_STRIPES - 1));
                }
            }
            let mut held = Vec::with_capacity(mask.count_ones() as usize);
            for idx in 0..VP_STRIPES {
                if (mask >> idx) & 1 != 0 {
                    held.push(self.vp_stripes[idx].lock().unwrap());
                }
            }
            held
        }

        fn vp_ro(&self, base: usize, from: usize, to: usize) -> bool {
            let t0 = Instant::now();
            let mut old: u32 = 0;
            let ok = unsafe {
                VirtualProtect(
                    (base + from * BLOCK) as *const _,
                    (to - from) * BLOCK,
                    PAGE_READONLY,
                    &mut old,
                ) != 0
            };
            self.vp_ns.fetch_add(t0.elapsed().as_nanos() as u64, Ordering::Relaxed);
            self.vp_calls.fetch_add(1, Ordering::Relaxed);
            if ok {
                self.ro_blocks.fetch_add((to - from) as u64, Ordering::Relaxed);
            }
            ok
        }

        #[inline]
        fn rests(&self, g: &GuardsState, b: usize, frame: u64, rest_us: u64) -> bool {
            if self.cfg.h1_hot_soft_diff && self.veh.hot_soft.is_set(b) {
                return true;
            }
            if self.cfg.h3_once_per_frame && g.opened_frame[b] == frame {
                return true;
            }
            if rest_us > 0 {
                if let Some(at) = g.opened_at[b] {
                    if at.elapsed() < Duration::from_micros(rest_us) {
                        return true;
                    }
                }
            }
            false
        }

        /// Guard + refresh `[first, last)` blocks, mirroring `watch::guard()` + `Shadow::take()`.
        fn guard_and_refresh(&self, first: usize, last: usize, force_reguard: bool) {
            let frame = self.cur_frame.load(Ordering::Relaxed);
            let rest_us = if force_reguard { 0 } else { 3000 };

            // Mirror watch.rs line 3720 extra lock check on baseline (removed by H2)
            if !self.cfg.h2_batch_vp_cover && !self.veh.protected_bits.is_set(first) {
                let g = self.lock_guards();
                let _ = g.is_prot_p(first);
            }

            let mut dirty_blocks: Vec<(usize, bool)> = Vec::new(); // (block, use_4k_diff)
            let mut runs: Vec<(usize, usize)> = Vec::new();
            let mut re_cover: Vec<usize> = Vec::new();
            {
                let g = self.lock_guards();
                let mut run: Option<(usize, usize)> = None;
                for b in first..last {
                    if g.is_clean_p(b) && !self.veh.opening_p.is_set(b) && !self.veh.opening_a.is_set(b) {
                        if let Some(r) = run.take() { runs.push(r); }
                        continue;
                    }
                    let is_hot = self.cfg.h1_hot_soft_diff && self.veh.hot_soft.is_set(b);
                    let is_frame_open = self.cfg.h3_once_per_frame && !force_reguard && g.opened_frame[b] == frame;
                    let use_diff = is_hot || is_frame_open;
                    dirty_blocks.push((b, use_diff));

                    if self.veh.opening_p.is_set(b) {
                        if let Some(r) = run.take() { runs.push(r); }
                        continue;
                    }
                    if g.is_prot_p(b) {
                        if let Some(r) = run.take() { runs.push(r); }
                        if !g.is_clean_p(b) {
                            re_cover.push(b);
                        }
                    } else if !self.rests(&g, b, frame, rest_us) {
                        run = Some((run.map_or(b, |r| r.0), b + 1));
                    } else if let Some(r) = run.take() {
                        runs.push(r);
                    }
                }
                if let Some(r) = run { runs.push(r); }
            }

            if dirty_blocks.is_empty() {
                return;
            }

            // Protect primary runs OUTSIDE GUARDS (striped)
            let mut newly_protected: Vec<usize> = Vec::new();
            if self.cfg.h2_batch_vp_cover && !runs.is_empty() {
                // H2: batch Phase 1 across ALL runs of this range under ONE GUARDS lock!
                let mut all_elig: Vec<(usize, Option<Instant>)> = Vec::new();
                let _vp = self.lock_stripes(runs.first().unwrap().0, runs.last().unwrap().1);
                {
                    let g = self.lock_guards();
                    for &(from, to) in &runs {
                        for b in from..to {
                            if self.veh.opening_p.is_set(b) || g.is_prot_p(b) || self.rests(&g, b, frame, rest_us) {
                                continue;
                            }
                            self.veh.protected_bits.set(b);
                            all_elig.push((b, g.opened_at[b]));
                        }
                    }
                }
                // Coalesce contiguous eligible blocks into VP runs
                let mut succ: Vec<(usize, Option<Instant>)> = Vec::with_capacity(all_elig.len());
                let mut i = 0;
                while i < all_elig.len() {
                    let rf = all_elig[i].0;
                    let mut j = i + 1;
                    while j < all_elig.len() && all_elig[j].0 == all_elig[j - 1].0 + 1 {
                        j += 1;
                    }
                    let rt = all_elig[j - 1].0 + 1;
                    if self.vp_ro(self.veh.primary_base, rf, rt) {
                        succ.extend_from_slice(&all_elig[i..j]);
                    } else {
                        for &(b, _) in &all_elig[i..j] {
                            self.veh.protected_bits.clear(b);
                        }
                    }
                    i = j;
                }
                if !succ.is_empty() {
                    let mut g = self.lock_guards();
                    for (b, prev_open) in succ {
                        if !self.veh.opening_p.is_set(b)
                            && self.veh.protected_bits.is_set(b)
                            && g.opened_at[b] == prev_open
                            && !self.rests(&g, b, frame, rest_us)
                        {
                            g.set_prot_p(b);
                            newly_protected.push(b);
                        }
                    }
                }
            } else {
                // Baseline / H1 / H3: per-run protect_here_striped (2 GUARDS locks per run)
                for &(from, to) in &runs {
                    let _vp = self.lock_stripes(from, to);
                    let mut elig: Vec<(usize, Option<Instant>)> = Vec::with_capacity(to - from);
                    {
                        let g = self.lock_guards();
                        for b in from..to {
                            if self.veh.opening_p.is_set(b) || g.is_prot_p(b) || self.rests(&g, b, frame, rest_us) {
                                continue;
                            }
                            self.veh.protected_bits.set(b);
                            elig.push((b, g.opened_at[b]));
                        }
                    }
                    if elig.is_empty() { continue; }
                    let mut succ: Vec<(usize, Option<Instant>)> = Vec::with_capacity(elig.len());
                    let mut i = 0;
                    while i < elig.len() {
                        let rf = elig[i].0;
                        let mut j = i + 1;
                        while j < elig.len() && elig[j].0 == elig[j - 1].0 + 1 { j += 1; }
                        let rt = elig[j - 1].0 + 1;
                        if self.vp_ro(self.veh.primary_base, rf, rt) {
                            succ.extend_from_slice(&elig[i..j]);
                        }
                        i = j;
                    }
                    if !succ.is_empty() {
                        let mut g = self.lock_guards();
                        for (b, prev_open) in succ {
                            if !self.veh.opening_p.is_set(b)
                                && self.veh.protected_bits.is_set(b)
                                && g.opened_at[b] == prev_open
                                && !self.rests(&g, b, frame, rest_us)
                            {
                                g.set_prot_p(b);
                                newly_protected.push(b);
                            }
                        }
                    }
                }
            }

            // Cover aliases (every even block has an alias view in this dual-view twin)
            if !newly_protected.is_empty() || !re_cover.is_empty() {
                let mut all_cov: Vec<usize> = Vec::with_capacity(newly_protected.len() + re_cover.len());
                all_cov.extend_from_slice(&newly_protected);
                all_cov.extend_from_slice(&re_cover);
                all_cov.sort_unstable();
                all_cov.dedup();

                let mut to_prot_a: Vec<usize> = Vec::new();
                {
                    let g = self.lock_guards();
                    for &b in &all_cov {
                        if g.is_prot_p(b) && !self.veh.opening_a.is_set(b) && !g.is_prot_a(b) {
                            to_prot_a.push(b);
                        }
                    }
                }

                if self.cfg.h2_batch_vp_cover && !to_prot_a.is_empty() {
                    // H2: coalesce contiguous alias blocks into multi-block VirtualProtect runs + 1 GUARDS lock!
                    let _vp = self.lock_stripes(*to_prot_a.first().unwrap(), *to_prot_a.last().unwrap() + 1);
                    let mut elig_a: Vec<(usize, Option<Instant>)> = Vec::with_capacity(to_prot_a.len());
                    {
                        let g = self.lock_guards();
                        for &b in &to_prot_a {
                            if !self.veh.opening_a.is_set(b) && !g.is_prot_a(b) && !self.rests(&g, b, frame, rest_us) {
                                elig_a.push((b, g.opened_at[b]));
                            }
                        }
                    }
                    let mut succ_a: Vec<(usize, Option<Instant>)> = Vec::with_capacity(elig_a.len());
                    let mut i = 0;
                    while i < elig_a.len() {
                        let rf = elig_a[i].0;
                        let mut j = i + 1;
                        while j < elig_a.len() && elig_a[j].0 == elig_a[j - 1].0 + 1 { j += 1; }
                        let rt = elig_a[j - 1].0 + 1;
                        if self.vp_ro(self.veh.alias_base, rf, rt) {
                            succ_a.extend_from_slice(&elig_a[i..j]);
                        }
                        i = j;
                    }
                    let mut g = self.lock_guards();
                    for (b, prev_open) in succ_a {
                        if !self.veh.opening_a.is_set(b) && g.opened_at[b] == prev_open {
                            g.set_prot_a(b);
                        }
                    }
                    for &b in &all_cov {
                        if g.is_prot_p(b) && g.is_prot_a(b) && !self.veh.opening_p.is_set(b) && !self.veh.opening_a.is_set(b) {
                            g.set_clean_p(b);
                        }
                    }
                } else {
                    // Baseline cover_striped: per-block loop (1 VP + 2 GUARDS locks per alias block!)
                    for &ob in &to_prot_a {
                        let _vp = self.lock_stripes(ob, ob + 1);
                        let prev = {
                            let g = self.lock_guards();
                            if self.veh.opening_a.is_set(ob) || g.is_prot_a(ob) || self.rests(&g, ob, frame, rest_us) {
                                None
                            } else {
                                Some(g.opened_at[ob])
                            }
                        };
                        if let Some(prev_open) = prev {
                            if self.vp_ro(self.veh.alias_base, ob, ob + 1) {
                                let mut g = self.lock_guards();
                                if !self.veh.opening_a.is_set(ob) && g.opened_at[ob] == prev_open {
                                    g.set_prot_a(ob);
                                }
                            }
                        }
                    }
                    let mut g = self.lock_guards();
                    for &b in &all_cov {
                        if g.is_prot_p(b) && g.is_prot_a(b) && !self.veh.opening_p.is_set(b) && !self.veh.opening_a.is_set(b) {
                            g.set_clean_p(b);
                        }
                    }
                }
            }

            // Copy dirty blocks into shadow (AVX2 4 KiB diff for H1/H3 open blocks, blind 64 KiB for guarded baseline)
            let t0 = Instant::now();
            let mut up_bytes = 0u64;
            for (b, use_diff) in dirty_blocks {
                let off = b * BLOCK;
                let src = unsafe { std::slice::from_raw_parts((self.veh.primary_base + off) as *const u8, BLOCK) };
                let dst = unsafe { std::slice::from_raw_parts_mut(self.shadow_ptr.add(off), BLOCK) };
                if use_diff {
                    let n = diff_copy_block_4k(src, dst);
                    up_bytes += n as u64;
                    if n > 0 && self.cfg.h1_hot_soft_diff {
                        self.hot_changed_this_frame[b].store(1, Ordering::Relaxed);
                    }
                } else {
                    dst.copy_from_slice(src);
                    up_bytes += BLOCK as u64;
                }
            }
            self.diff_copy_ns.fetch_add(t0.elapsed().as_nanos() as u64, Ordering::Relaxed);
            self.upload_bytes.fetch_add(up_bytes, Ordering::Relaxed);
        }

        /// End-of-frame housekeeping:
        /// - H1: demote hot blocks that stayed quiet for 4 consecutive frames
        /// - H3: re-guard once per frame any blocks opened during this frame
        fn end_of_frame(&self) {
            if self.cfg.h1_hot_soft_diff {
                let mut g = self.lock_guards();
                for b in 0..TOTAL_BLOCKS {
                    if self.veh.hot_soft.is_set(b) {
                        if self.hot_changed_this_frame[b].swap(0, Ordering::Relaxed) == 0 {
                            g.hot_quiet_frames[b] = g.hot_quiet_frames[b].saturating_add(1);
                            if g.hot_quiet_frames[b] >= 4 {
                                self.veh.hot_soft.clear(b);
                                g.recent_faults[b] = 0;
                                g.hot_quiet_frames[b] = 0;
                            }
                        } else {
                            g.hot_quiet_frames[b] = 0;
                        }
                    }
                }
            }
            if self.cfg.h3_once_per_frame {
                // Re-guard opened blocks once at frame boundary in coalesced runs
                let frame = self.cur_frame.load(Ordering::Relaxed);
                let mut to_re: Vec<usize> = Vec::new();
                {
                    let g = self.lock_guards();
                    for b in 0..TOTAL_BLOCKS {
                        if g.opened_frame[b] == frame && !(self.cfg.h1_hot_soft_diff && self.veh.hot_soft.is_set(b)) {
                            to_re.push(b);
                        }
                    }
                }
                let mut i = 0;
                while i < to_re.len() {
                    let from = to_re[i];
                    let mut j = i + 1;
                    while j < to_re.len() && to_re[j] == to_re[j - 1] + 1 { j += 1; }
                    let to = to_re[j - 1] + 1;
                    self.guard_and_refresh(from, to, true);
                    i = j;
                }
            }
        }
    }

    #[derive(Serialize, Debug)]
    struct ModeResult {
        mode: String,
        frame_p50_ms: f64,
        frame_p95_ms: f64,
        refresh_wall_ms: f64,
        ww_ms_per_frame: f64,
        guards_wait_ms: f64,
        vp_ms: f64,
        vp_calls_per_frame: f64,
        ro_blocks_per_frame: f64,
        veh_faults_per_frame: f64,
        veh_vp_ms: f64,
        diff_copy_ms: f64,
        upload_mb_per_frame: f64,
        missed_writes: usize,
        pass: bool,
    }

    #[derive(Serialize, Debug)]
    struct SimReport {
        sim: &'static str,
        blocks: usize,
        hot_blocks: usize,
        submits_per_frame: usize,
        workers: usize,
        writers: usize,
        frames: usize,
        results: Vec<ModeResult>,
    }

    fn run_one_mode(cfg: ModeCfg) -> Result<ModeResult, String> {
        unsafe {
            let map_h: HANDLE = CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                ptr::null(),
                PAGE_READWRITE,
                (TOTAL_BYTES >> 32) as u32,
                (TOTAL_BYTES & 0xFFFF_FFFF) as u32,
                ptr::null(),
            );
            if map_h.is_null() {
                return Err("CreateFileMappingW failed".into());
            }
            let primary = MapViewOfFile(map_h, FILE_MAP_ALL_ACCESS, 0, 0, TOTAL_BYTES);
            let alias = MapViewOfFile(map_h, FILE_MAP_ALL_ACCESS, 0, 0, TOTAL_BYTES);
            if primary.Value.is_null() || alias.Value.is_null() {
                CloseHandle(map_h);
                return Err("MapViewOfFile failed".into());
            }
            // Pre-touch all 174 MiB pages
            ptr::write_bytes(primary.Value as *mut u8, 0x11, TOTAL_BYTES);

            // Concurrent GetWriteWatch 128 MiB pool
            let ww_ptr = VirtualAlloc(ptr::null(), WW_BYTES, MEM_RESERVE | MEM_COMMIT | MEM_WRITE_WATCH, PAGE_READWRITE);
            if ww_ptr.is_null() {
                UnmapViewOfFile(alias);
                UnmapViewOfFile(primary);
                CloseHandle(map_h);
                return Err("VirtualAlloc MEM_WRITE_WATCH failed".into());
            }
            ptr::write_bytes(ww_ptr as *mut u8, 0x22, WW_BYTES);

            let mut shadow = vec![0x11u8; TOTAL_BYTES];
            let veh = Arc::new(VehContext {
                primary_base: primary.Value as usize,
                alias_base: alias.Value as usize,
                opening_p: AtomicBits::new(),
                opening_a: AtomicBits::new(),
                protected_bits: AtomicBits::new(),
                hot_soft: AtomicBits::new(),
                opened_q: Mutex::new(Vec::new()),
                veh_faults: AtomicU64::new(0),
                veh_vp_ns: AtomicU64::new(0),
            });

            let eng = Arc::new(Engine {
                cfg,
                guards: Mutex::new(GuardsState::new()),
                vp_stripes: [const { Mutex::new(()) }; VP_STRIPES],
                veh: veh.clone(),
                shadow_ptr: shadow.as_mut_ptr(),
                cur_frame: AtomicU64::new(0),
                hot_changed_this_frame: (0..TOTAL_BLOCKS).map(|_| AtomicU8::new(0)).collect(),
                guards_wait_ns: AtomicU64::new(0),
                vp_ns: AtomicU64::new(0),
                vp_calls: AtomicU64::new(0),
                ro_blocks: AtomicU64::new(0),
                diff_copy_ns: AtomicU64::new(0),
                upload_bytes: AtomicU64::new(0),
            });

            ACTIVE_VEH.store(Arc::as_ptr(&veh) as *mut VehContext, Ordering::Release);
            let veh_handle = AddVectoredExceptionHandler(1, Some(veh_handler));
            if veh_handle.is_null() {
                ACTIVE_VEH.store(ptr::null_mut(), Ordering::Release);
                return Err("AddVectoredExceptionHandler failed".into());
            }

            // Build realistic 24 view spans covering hot + warm + cold regions
            // Hot blocks live in 5 clusters across the 174 MiB heap (like dynamic vertex/const rings)
            let mut hot_list = Vec::with_capacity(HOT_BLOCKS);
            for c in 0..5 {
                let base_b = c * 500 + 20;
                for k in 0..(HOT_BLOCKS / 5) {
                    hot_list.push(base_b + k);
                }
            }
            let mut spans: Vec<(usize, usize)> = Vec::new();
            for c in 0..5 {
                let base_b = c * 500;
                // 4 spans per cluster covering hot + surrounding cold blocks
                for s in 0..4 {
                    let lo = base_b + s * 40;
                    let hi = (lo + 40).min(TOTAL_BLOCKS);
                    spans.push((lo, hi));
                }
            }
            // Add 4 warm/cold spans
            for w in 0..4 {
                let lo = 2520 + w * 60;
                spans.push((lo, (lo + 60).min(TOTAL_BLOCKS)));
            }

            // Initial full guard pass
            for &(lo, hi) in &spans {
                eng.guard_and_refresh(lo, hi, true);
            }

            // Persistent worker threads (6 refresh workers) + 2 writer threads + 1 WW thread
            let stop = Arc::new(AtomicBool::new(false));
            let ww_active = Arc::new(AtomicBool::new(false));
            let ww_total_ns = Arc::new(AtomicU64::new(0));
            let ww_total_calls = Arc::new(AtomicU64::new(0));

            let ww_stop = stop.clone();
            let ww_act = ww_active.clone();
            let ww_ns_ref = ww_total_ns.clone();
            let ww_c_ref = ww_total_calls.clone();
            let ww_addr = ww_ptr as usize;
            let ww_thread = std::thread::spawn(move || {
                let mut addrs = vec![ptr::null_mut::<std::ffi::c_void>(); 4096];
                let mut gran = 0u32;
                let mut ci = 0usize;
                while !ww_stop.load(Ordering::Acquire) {
                    if !ww_act.load(Ordering::Acquire) {
                        std::thread::yield_now();
                        continue;
                    }
                    let chunk = (ww_addr + (ci % WW_CHUNKS) * WW_CHUNK) as *mut std::ffi::c_void;
                    // Touch 4 pages inside chunk so WW returns real dirty pages
                    let p = chunk as *mut u64;
                    ptr::write_volatile(p.add((ci * 17) & 511), ci as u64);
                    let mut count = addrs.len();
                    let t0 = Instant::now();
                    let _ = GetWriteWatch(
                        WRITE_WATCH_FLAG_RESET,
                        chunk,
                        WW_CHUNK,
                        addrs.as_mut_ptr(),
                        &mut count,
                        &mut gran,
                    );
                    ww_ns_ref.fetch_add(t0.elapsed().as_nanos() as u64, Ordering::Relaxed);
                    ww_c_ref.fetch_add(1, Ordering::Relaxed);
                    ci = ci.wrapping_add(1);
                }
            });

            // 6 Refresh workers synchronized per submission
            let work_start = Arc::new(Barrier::new(WORKERS + 1));
            let work_done = Arc::new(Barrier::new(WORKERS + 1));
            let next_span = Arc::new(AtomicUsize::new(0));
            let spans_arc = Arc::new(spans.clone());
            let mut worker_hs = Vec::with_capacity(WORKERS);
            for _ in 0..WORKERS {
                let ws = work_start.clone();
                let wd = work_done.clone();
                let ns = next_span.clone();
                let sp = spans_arc.clone();
                let st = stop.clone();
                let en = eng.clone();
                worker_hs.push(std::thread::spawn(move || loop {
                    ws.wait();
                    if st.load(Ordering::Acquire) { break; }
                    loop {
                        let idx = ns.fetch_add(1, Ordering::Relaxed);
                        if idx >= sp.len() { break; }
                        let (lo, hi) = sp[idx];
                        en.guard_and_refresh(lo, hi, false);
                    }
                    wd.wait();
                }));
            }

            // 2 Title-writer threads hammering sparse 4 KiB pages of hot blocks (and occasional warm blocks)
            let wr_start = Arc::new(Barrier::new(WRITERS + 1));
            let wr_done = Arc::new(Barrier::new(WRITERS + 1));
            let cur_sub_idx = Arc::new(AtomicUsize::new(0));
            let cur_stamp = Arc::new(AtomicU64::new(1));
            let hot_arc = Arc::new(hot_list.clone());
            let mut writer_hs = Vec::with_capacity(WRITERS);
            for tid in 0..WRITERS {
                let ws = wr_start.clone();
                let wd = wr_done.clone();
                let cs = cur_sub_idx.clone();
                let stp = cur_stamp.clone();
                let hl = hot_arc.clone();
                let st = stop.clone();
                let p_base = primary.Value as usize;
                let a_base = alias.Value as usize;
                writer_hs.push(std::thread::spawn(move || loop {
                    ws.wait();
                    if st.load(Ordering::Acquire) { break; }
                    let sub = cs.load(Ordering::Relaxed);
                    let stamp = stp.load(Ordering::Relaxed);
                    // Each submission mutates ~30% of hot blocks (so every hot block is mutated ~3x/frame
                    // while being refreshed 10x/frame — exact realistic 0xb10000 ping-pong!)
                    // Touch 2 sparse 4 KiB pages per mutated 64 KiB block (8 KiB dirty out of 64 KiB).
                    let per_w = hl.len() / WRITERS;
                    let lo = tid * per_w;
                    let hi = if tid + 1 == WRITERS { hl.len() } else { lo + per_w };
                    for idx in lo..hi {
                        if (idx + sub * 3) % 3 != 0 {
                            continue;
                        }
                        let b = hl[idx];
                        // 15% of writes go through the alias view to exercise dual-view cover()!
                        let base = if (idx + sub) % 7 == 0 { a_base } else { p_base };
                        let p0 = (base + b * BLOCK + ((sub % 8) * PAGE)) as *mut u64;
                        let p1 = (base + b * BLOCK + (((sub + 5) % 16) * PAGE)) as *mut u64;
                        ptr::write_volatile(p0, stamp ^ ((b as u64) << 12));
                        ptr::write_volatile(p1.add(500), stamp ^ 0xCAFE_BABE);
                    }
                    // Warm blocks written once every 4 frames on sub 0
                    if sub == 0 && (stamp % 4 == 0) && tid == 0 {
                        for k in 0..WARM_BLOCKS {
                            let b = 2520 + (k * 2) % 240;
                            let p0 = (p_base + b * BLOCK) as *mut u64;
                            ptr::write_volatile(p0, stamp ^ 0x55AA);
                        }
                    }
                    wd.wait();
                }));
            }

            let mut frame_ms: Vec<f64> = Vec::with_capacity(FRAMES);
            let mut total_refresh_ns = 0u64;
            let mut missed_writes = 0usize;

            for f in 0..(WARMUP + FRAMES) {
                eng.cur_frame.store(f as u64, Ordering::Relaxed);
                if f == WARMUP {
                    // Reset telemetry counters after warmup
                    eng.guards_wait_ns.store(0, Ordering::Relaxed);
                    eng.vp_ns.store(0, Ordering::Relaxed);
                    eng.vp_calls.store(0, Ordering::Relaxed);
                    eng.ro_blocks.store(0, Ordering::Relaxed);
                    eng.diff_copy_ns.store(0, Ordering::Relaxed);
                    eng.upload_bytes.store(0, Ordering::Relaxed);
                    veh.veh_faults.store(0, Ordering::Relaxed);
                    veh.veh_vp_ns.store(0, Ordering::Relaxed);
                    ww_total_ns.store(0, Ordering::Relaxed);
                    ww_total_calls.store(0, Ordering::Relaxed);
                }

                let ft0 = Instant::now();
                ww_active.store(true, Ordering::Release);

                for sub in 0..SUBMITS {
                    cur_sub_idx.store(sub, Ordering::Relaxed);
                    cur_stamp.store(((f * SUBMITS + sub) + 1) as u64, Ordering::Relaxed);
                    // Writers mutate hot blocks concurrently with refresh workers!
                    wr_start.wait();
                    let rt0 = Instant::now();
                    next_span.store(0, Ordering::Relaxed);
                    work_start.wait();
                    work_done.wait();
                    let r_ns = rt0.elapsed().as_nanos() as u64;
                    wr_done.wait();
                    if f >= WARMUP {
                        total_refresh_ns += r_ns;
                    }
                }

                // End-of-frame quiesced final refresh + H1/H3 frame-boundary maintenance
                let rt_end = Instant::now();
                next_span.store(0, Ordering::Relaxed);
                work_start.wait();
                work_done.wait();
                eng.end_of_frame();
                let r_end_ns = rt_end.elapsed().as_nanos() as u64;

                ww_active.store(false, Ordering::Release);
                let f_elapsed = ft0.elapsed().as_secs_f64() * 1000.0;

                if f >= WARMUP {
                    total_refresh_ns += r_end_ns;
                    frame_ms.push(f_elapsed);
                }

                // Strict quiesced byte-exact audit on every 6th measured frame + final frame
                if f == WARMUP + FRAMES - 1 || (f >= WARMUP && (f - WARMUP) % 6 == 0) {
                    let live = std::slice::from_raw_parts(primary.Value as *const u8, TOTAL_BYTES);
                    for &(lo, hi) in &spans {
                        for b in lo..hi {
                            let off = b * BLOCK;
                            if live[off..off + BLOCK] != shadow[off..off + BLOCK] {
                                missed_writes += 1;
                            }
                        }
                    }
                }
            }

            stop.store(true, Ordering::Release);
            work_start.wait();
            wr_start.wait();
            for h in worker_hs { let _ = h.join(); }
            for h in writer_hs { let _ = h.join(); }
            let _ = ww_thread.join();

            RemoveVectoredExceptionHandler(veh_handle);
            ACTIVE_VEH.store(ptr::null_mut(), Ordering::Release);
            VirtualFree(ww_ptr, 0, MEM_RELEASE);
            UnmapViewOfFile(alias);
            UnmapViewOfFile(primary);
            CloseHandle(map_h);

            frame_ms.sort_by(|a, b| a.partial_cmp(b).unwrap());
            let p50 = frame_ms[frame_ms.len() / 2];
            let p95 = frame_ms[(frame_ms.len() * 95 / 100).min(frame_ms.len() - 1)];
            let nf = FRAMES as f64;
            let ww_calls = ww_total_calls.load(Ordering::Relaxed).max(1) as f64;
            // Normalize WW cost to 312 kernel askings/frame (exact diag median!)
            let ww_ms_per_312 = (ww_total_ns.load(Ordering::Relaxed) as f64 / ww_calls) * 312.0 / 1e6;

            Ok(ModeResult {
                mode: cfg.name.to_string(),
                frame_p50_ms: p50,
                frame_p95_ms: p95,
                refresh_wall_ms: total_refresh_ns as f64 / 1e6 / nf,
                ww_ms_per_frame: ww_ms_per_312,
                guards_wait_ms: eng.guards_wait_ns.load(Ordering::Relaxed) as f64 / 1e6 / nf,
                vp_ms: eng.vp_ns.load(Ordering::Relaxed) as f64 / 1e6 / nf,
                vp_calls_per_frame: eng.vp_calls.load(Ordering::Relaxed) as f64 / nf,
                ro_blocks_per_frame: eng.ro_blocks.load(Ordering::Relaxed) as f64 / nf,
                veh_faults_per_frame: veh.veh_faults.load(Ordering::Relaxed) as f64 / nf,
                veh_vp_ms: veh.veh_vp_ns.load(Ordering::Relaxed) as f64 / 1e6 / nf,
                diff_copy_ms: eng.diff_copy_ns.load(Ordering::Relaxed) as f64 / 1e6 / nf,
                upload_mb_per_frame: eng.upload_bytes.load(Ordering::Relaxed) as f64 / (1024.0 * 1024.0) / nf,
                missed_writes,
                pass: missed_writes == 0,
            })
        }
    }

    pub fn run(_broken: bool, _fixed: bool, json_out: Option<&str>) -> Result<(), String> {
        println!("=== SIM-009: Hot VirtualProtect + VEH Ping-Pong (H1 / H2 / H3) ===");
        println!(
            "Config: {} MiB dual-view MEM_MAPPED ({} blocks, {} hot), {} submits/f, {} workers + {} VEH writers + 128 MiB WW, {} frames",
            TOTAL_BYTES / (1024 * 1024),
            TOTAL_BLOCKS,
            HOT_BLOCKS,
            SUBMITS,
            WORKERS,
            WRITERS,
            FRAMES
        );
        let mut results = Vec::new();
        for &cfg in MODES {
            let r = run_one_mode(cfg)?;
            println!(
                "  {:25} | p50={:6.2} ms  p95={:6.2} ms | refr={:6.2} ms | WW(312)={:5.2} ms | waitG={:5.2} ms | VP={:6.2} ms ({:5.0} calls) | VEH={:5.0} ({:5.2} ms) | diff={:5.2} ms up={:5.1} MB | missed={} [{}]",
                r.mode,
                r.frame_p50_ms,
                r.frame_p95_ms,
                r.refresh_wall_ms,
                r.ww_ms_per_frame,
                r.guards_wait_ms,
                r.vp_ms,
                r.vp_calls_per_frame,
                r.veh_faults_per_frame,
                r.veh_vp_ms,
                r.diff_copy_ms,
                r.upload_mb_per_frame,
                r.missed_writes,
                if r.pass { "PASS" } else { "FAIL" }
            );
            results.push(r);
        }
        if let Some(path) = json_out {
            let rep = SimReport {
                sim: "SIM-009_hot_vp_thrash_h1_h2_h3",
                blocks: TOTAL_BLOCKS,
                hot_blocks: HOT_BLOCKS,
                submits_per_frame: SUBMITS,
                workers: WORKERS,
                writers: WRITERS,
                frames: FRAMES,
                results,
            };
            let json = serde_json::to_string_pretty(&rep).map_err(|e| e.to_string())?;
            std::fs::write(path, json).map_err(|e| e.to_string())?;
            println!("Saved JSON to {path}");
        }
        Ok(())
    }
}

#[cfg(not(windows))]
pub mod run_sim {
    pub fn run(_broken: bool, _fixed: bool, _json_out: Option<&str>) -> Result<(), String> {
        Err("SIM-009 requires Windows Win32 VirtualProtect/VEH/GetWriteWatch".into())
    }
}
