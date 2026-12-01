//! SIM-008: Isolating `GUARDS` Mutex Convoy & Coalesced `VirtualProtect` (`H1` / `H2` / `H3`)
//! on Real Win32 Dual-View `MEM_MAPPED` Sections + Concurrent `GetWriteWatch` (`ask_first`).
//!
//! Reproduces the remaining `refreshes = 21.9-30.4 ms` CPU ceiling on Ryzen 7 5700X (8C/16T)
//! with 6 `front_wide` workers, 1 concurrent `ask_first` (`GetWriteWatch`) thread, and 2
//! concurrent title-writer/VEH threads hammering a 128 MiB dual-view `MEM_MAPPED` section
//! (primary + aliased view of the same physical pages), strictly verifying `missed_writes == 0`.
//!
//! Modes tested strictly separately (4 warmup + 20 measured frames):
//!   1. `baseline`                    — global `Mutex<Guards>`, locked `publish_range`, `drop(g)` per run, per-block `cover()`
//!   2. `h1_lockfree_pub`             — ONLY lock-free `SeqCst` `publish_range` (keeps `drop(g)` & per-block `cover()`)
//!   3. `h2_sharded_guards`           — 16-stripe sharded `GUARDS` mutexes (8 MiB/stripe) + `drop(g)`
//!   4. `h3_coalesce_cover_keep_drop` — coalesced `cover()` alias `VirtualProtect` runs, KEEPING `drop(g)`
//!   5. `h1_h3_combo`                 — `H1` + `H3` (lock-free `publish_range` + coalesced `cover`, keeping `drop(g)`)
//!   6. `h1_h2_h3_combo`              — `H1` + `H2` + `H3` (lock-free `publish_range` + sharded `GUARDS` + coalesced `cover`)

#[cfg(windows)]
pub mod run_sim {
    use serde::Serialize;
    use std::ptr;
    use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU64, AtomicUsize, Ordering};
    use std::sync::{Arc, Barrier, Mutex};
    use std::time::Instant;

    use windows_sys::Win32::Foundation::{CloseHandle, EXCEPTION_ACCESS_VIOLATION, HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::Debug::{
        AddVectoredExceptionHandler, RemoveVectoredExceptionHandler, EXCEPTION_POINTERS,
    };
    use windows_sys::Win32::System::Memory::{
        CreateFileMappingW, GetWriteWatch, MapViewOfFile, UnmapViewOfFile, VirtualAlloc,
        VirtualFree, VirtualProtect, FILE_MAP_ALL_ACCESS, MEM_COMMIT, MEM_RELEASE, MEM_RESERVE,
        MEMORY_MAPPED_VIEW_ADDRESS, PAGE_READONLY, PAGE_READWRITE,
    };

    const BLOCK: usize = 64 * 1024; // 64 KiB guard block
    const TOTAL_BLOCKS: usize = 2048; // 128 MiB primary view + 128 MiB alias view
    const TOTAL_BYTES: usize = TOTAL_BLOCKS * BLOCK;
    const STRIPES: usize = 16; // 128 blocks (8 MiB) per stripe
    const BLOCKS_PER_STRIPE: usize = TOTAL_BLOCKS / STRIPES;
    const WORDS: usize = TOTAL_BLOCKS / 64;

    const WW_BYTES: usize = 128 * 1024 * 1024; // 128 MiB concurrent GetWriteWatch pool
    const WW_CHUNK: usize = 8 * 1024 * 1024; // 16 chunks of 8 MiB
    const WW_CHUNKS: usize = WW_BYTES / WW_CHUNK;
    const MEM_WRITE_WATCH: u32 = 0x0020_0000;
    const WRITE_WATCH_FLAG_RESET: u32 = 1;

    const WORKERS: usize = 6;
    const WRITERS: usize = 2;
    const SUBMITS: usize = 16;
    const SPANS_PER_SUB: usize = 15; // 240 view ranges/frame
    const WARMUP: usize = 4;
    const FRAMES: usize = 20;

    const EXCEPTION_CONTINUE_EXECUTION: i32 = -1;
    const EXCEPTION_CONTINUE_SEARCH: i32 = 0;

    #[derive(Clone, Copy, Debug)]
    struct ModeCfg {
        name: &'static str,
        lockfree_pub: bool,
        sharded: bool,
        coalesce_cover: bool,
    }

    const MODES: &[ModeCfg] = &[
        ModeCfg { name: "baseline", lockfree_pub: false, sharded: false, coalesce_cover: false },
        ModeCfg { name: "h1_lockfree_pub", lockfree_pub: true, sharded: false, coalesce_cover: false },
        ModeCfg { name: "h2_sharded_guards", lockfree_pub: false, sharded: true, coalesce_cover: false },
        ModeCfg { name: "h3_coalesce_cover_keep_drop", lockfree_pub: false, sharded: false, coalesce_cover: true },
        ModeCfg { name: "h1_h2_combo", lockfree_pub: true, sharded: true, coalesce_cover: false },
        ModeCfg { name: "h1_h3_combo", lockfree_pub: true, sharded: false, coalesce_cover: true },
        ModeCfg { name: "h1_h2_h3_combo", lockfree_pub: true, sharded: true, coalesce_cover: true },
    ];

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
        #[inline]
        fn any_in(&self, first: usize, last: usize) -> bool {
            for b in first..last {
                if self.is_set(b) {
                    return true;
                }
            }
            false
        }
        #[inline]
        fn all_in(&self, first: usize, last: usize) -> bool {
            for b in first..last {
                if !self.is_set(b) {
                    return false;
                }
            }
            first < last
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
    }

    impl GuardsState {
        fn new() -> Self {
            Self {
                protected_p: [0; WORDS],
                protected_a: [0; WORDS],
                clean_p: [0; WORDS],
            }
        }
        #[inline]
        fn is_prot_p(&self, b: usize) -> bool {
            (self.protected_p[b / 64] >> (b % 64)) & 1 != 0
        }
        #[inline]
        fn is_prot_a(&self, b: usize) -> bool {
            (self.protected_a[b / 64] >> (b % 64)) & 1 != 0
        }
        #[inline]
        fn is_clean_p(&self, b: usize) -> bool {
            (self.clean_p[b / 64] >> (b % 64)) & 1 != 0
        }
        #[inline]
        fn set_prot_p(&mut self, b: usize) {
            self.protected_p[b / 64] |= 1u64 << (b % 64);
        }
        #[inline]
        fn clear_prot_p(&mut self, b: usize) {
            self.protected_p[b / 64] &= !(1u64 << (b % 64));
        }
        #[inline]
        fn set_prot_a(&mut self, b: usize) {
            self.protected_a[b / 64] |= 1u64 << (b % 64);
        }
        #[inline]
        fn clear_prot_a(&mut self, b: usize) {
            self.protected_a[b / 64] &= !(1u64 << (b % 64));
        }
        #[inline]
        fn set_clean_p(&mut self, b: usize) {
            self.clean_p[b / 64] |= 1u64 << (b % 64);
        }
        #[inline]
        fn clear_clean_p(&mut self, b: usize) {
            self.clean_p[b / 64] &= !(1u64 << (b % 64));
        }
    }

    struct VehContext {
        primary_base: usize,
        alias_base: usize,
        opening_p: AtomicBits,
        opening_a: AtomicBits,
        beside_p: AtomicBits,
        published_p: AtomicBits,
        clean_bits_p: AtomicBits,
        opened_q: [Mutex<Vec<(usize, bool)>>; STRIPES],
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
        let is_write = (*rec).ExceptionInformation[0] == 1;
        if !is_write {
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

        // Lock-free unlocked VEH fault handling (mirrors watch.rs open_unlocked)
        let already = opening.swap_on(block);
        ctx.beside_p.set(block);
        ctx.published_p.clear(block);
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
                let stripe = block / BLOCKS_PER_STRIPE;
                ctx.opened_q[stripe].lock().unwrap().push((block, is_alias));
                ctx.veh_faults.fetch_add(1, Ordering::Relaxed);
            }
        }
        EXCEPTION_CONTINUE_EXECUTION
    }

    struct GuardEngine {
        cfg: ModeCfg,
        global: Mutex<GuardsState>,
        stripes: [Mutex<GuardsState>; STRIPES],
        veh: Arc<VehContext>,
        shadow: Vec<u8>,
        // Per-block latest stamp written by title writers (for missed_writes audit)
        written_stamps: Vec<AtomicU64>,
        // Per-block stamp copied into shadow
        copied_stamps: Vec<AtomicU64>,
        // Telemetry
        guards_wait_ns: AtomicU64,
        vp_ns: AtomicU64,
        vp_calls: AtomicU64,
        ro_blocks: AtomicU64,
        copy_ns: AtomicU64,
        copied_blocks: AtomicU64,
    }

    impl GuardEngine {
        fn new(cfg: ModeCfg, veh: Arc<VehContext>) -> Self {
            Self {
                cfg,
                global: Mutex::new(GuardsState::new()),
                stripes: std::array::from_fn(|_| Mutex::new(GuardsState::new())),
                veh,
                shadow: vec![0u8; TOTAL_BYTES],
                written_stamps: (0..TOTAL_BLOCKS).map(|_| AtomicU64::new(0)).collect(),
                copied_stamps: (0..TOTAL_BLOCKS).map(|_| AtomicU64::new(0)).collect(),
                guards_wait_ns: AtomicU64::new(0),
                vp_ns: AtomicU64::new(0),
                vp_calls: AtomicU64::new(0),
                ro_blocks: AtomicU64::new(0),
                copy_ns: AtomicU64::new(0),
                copied_blocks: AtomicU64::new(0),
            }
        }

        fn reset_counters(&self) {
            self.guards_wait_ns.store(0, Ordering::Relaxed);
            self.vp_ns.store(0, Ordering::Relaxed);
            self.vp_calls.store(0, Ordering::Relaxed);
            self.ro_blocks.store(0, Ordering::Relaxed);
            self.copy_ns.store(0, Ordering::Relaxed);
            self.copied_blocks.store(0, Ordering::Relaxed);
            self.veh.veh_faults.store(0, Ordering::Relaxed);
            self.veh.veh_vp_ns.store(0, Ordering::Relaxed);
        }

        fn settle_stripe(&self, g: &mut GuardsState, stripe: usize) {
            let drained: Vec<(usize, bool)> = {
                let mut q = self.veh.opened_q[stripe].lock().unwrap();
                if q.is_empty() {
                    return;
                }
                std::mem::take(&mut *q)
            };
            for (b, is_alias) in drained {
                self.veh.clean_bits_p.clear(b);
                self.veh.published_p.clear(b);
                g.clear_clean_p(b);
                if is_alias {
                    g.clear_prot_a(b);
                    self.veh.opening_a.clear(b);
                } else {
                    g.clear_prot_p(b);
                    self.veh.opening_p.clear(b);
                }
            }
        }

        fn settle_all(&self, g: &mut GuardsState) {
            for s in 0..STRIPES {
                self.settle_stripe(g, s);
            }
        }

        fn lock_stripe<'a>(&'a self, stripe: usize) -> std::sync::MutexGuard<'a, GuardsState> {
            let t0 = Instant::now();
            let mut g = if self.cfg.sharded {
                self.stripes[stripe].lock().unwrap()
            } else {
                self.global.lock().unwrap()
            };
            self.guards_wait_ns.fetch_add(t0.elapsed().as_nanos() as u64, Ordering::Relaxed);
            if self.cfg.sharded {
                self.settle_stripe(&mut g, stripe);
            } else {
                self.settle_all(&mut g);
            }
            g
        }

        fn vp_ro(&self, base: usize, from: usize, to: usize) {
            let t0 = Instant::now();
            let mut old: u32 = 0;
            unsafe {
                VirtualProtect(
                    (base + from * BLOCK) as *const _,
                    (to - from) * BLOCK,
                    PAGE_READONLY,
                    &mut old,
                );
            }
            self.vp_ns.fetch_add(t0.elapsed().as_nanos() as u64, Ordering::Relaxed);
            self.vp_calls.fetch_add(1, Ordering::Relaxed);
            self.ro_blocks.fetch_add((to - from) as u64, Ordering::Relaxed);
        }

        fn protect_run(&self, g: &mut GuardsState, from: usize, to: usize) {
            // Primary view coalesced (same as v3003 protect_here)
            self.vp_ro(self.veh.primary_base, from, to);
            for b in from..to {
                g.set_prot_p(b);
                g.set_clean_p(b);
                self.veh.clean_bits_p.set(b);
            }
            // Alias view (`cover` / `protect_alias`)
            if self.cfg.coalesce_cover {
                // Coalesce contiguous unprotected non-opening alias blocks (100% T15-safe)
                let mut a_run: Option<(usize, usize)> = None;
                for b in from..to {
                    if !self.veh.opening_a.is_set(b) && !g.is_prot_a(b) {
                        a_run = Some((a_run.map_or(b, |r| r.0), b + 1));
                    } else if let Some((af, at)) = a_run.take() {
                        self.vp_ro(self.veh.alias_base, af, at);
                        for x in af..at {
                            g.set_prot_a(x);
                        }
                    }
                }
                if let Some((af, at)) = a_run {
                    self.vp_ro(self.veh.alias_base, af, at);
                    for x in af..at {
                        g.set_prot_a(x);
                    }
                }
            } else {
                // Baseline v3003: one 64 KiB VirtualProtect per alias block!
                for b in from..to {
                    if !self.veh.opening_a.is_set(b) && !g.is_prot_a(b) {
                        self.vp_ro(self.veh.alias_base, b, b + 1);
                        g.set_prot_a(b);
                    }
                }
            }
            for b in from..to {
                if self.veh.opening_a.is_set(b) || !g.is_prot_a(b) {
                    self.veh.clean_bits_p.clear(b);
                    g.clear_clean_p(b);
                }
            }
        }

        /// Executes one view-span refresh (guaranteed within a single 8 MiB stripe).
        fn refresh_span(&self, first: usize, last: usize) {
            // Fast path: PUBLISHED bitset (lock-free, identical in all modes)
            if self.veh.published_p.all_in(first, last) && !self.veh.beside_p.any_in(first, last) {
                return;
            }
            let stripe = first / BLOCKS_PER_STRIPE;
            let mut g = self.lock_stripe(stripe);
            let mut written: Vec<usize> = Vec::new();
            for b in first..last {
                let clean = g.is_clean_p(b)
                    && !self.veh.beside_p.is_set(b)
                    && !self.veh.opening_p.is_set(b)
                    && !self.veh.opening_a.is_set(b);
                if !clean {
                    written.push(b);
                }
            }
            let mut run: Option<(usize, usize)> = None;
            for &b in &written {
                if let Some((from, to)) = run {
                    if to != b {
                        self.protect_run(&mut g, from, to);
                        run = None;
                        // KEEP `drop(g); g = lock_stripe()` in ALL H1/H2/H3 modes!
                        drop(g);
                        g = self.lock_stripe(stripe);
                    }
                }
                if self.veh.opening_p.is_set(b) || self.veh.opening_a.is_set(b) {
                    if let Some((from, to)) = run.take() {
                        self.protect_run(&mut g, from, to);
                    }
                    continue;
                }
                self.veh.beside_p.clear(b);
                if g.is_prot_p(b) {
                    if let Some((from, to)) = run.take() {
                        self.protect_run(&mut g, from, to);
                    }
                    if !g.is_clean_p(b) {
                        if !self.veh.opening_a.is_set(b) {
                            if !g.is_prot_a(b) {
                                self.vp_ro(self.veh.alias_base, b, b + 1);
                                g.set_prot_a(b);
                            }
                            g.set_clean_p(b);
                            self.veh.clean_bits_p.set(b);
                        }
                    }
                } else {
                    run = Some((run.map_or(b, |r| r.0), b + 1));
                }
            }
            if let Some((from, to)) = run {
                self.protect_run(&mut g, from, to);
            }
            drop(g);

            // Real memcpy of dirty blocks into shadow buffer + record copied stamp
            if !written.is_empty() {
                let t0 = Instant::now();
                let shadow_ptr = self.shadow.as_ptr() as *mut u8;
                for &b in &written {
                    unsafe {
                        let src = (self.veh.primary_base + b * BLOCK) as *const u8;
                        let dst = shadow_ptr.add(b * BLOCK);
                        ptr::copy_nonoverlapping(src, dst, BLOCK);
                        let stamp = *(dst as *const u64);
                        self.copied_stamps[b].fetch_max(stamp, Ordering::Release);
                    }
                }
                self.copy_ns.fetch_add(t0.elapsed().as_nanos() as u64, Ordering::Relaxed);
                self.copied_blocks.fetch_add(written.len() as u64, Ordering::Relaxed);
            }

            // publish_range: locked in baseline/H2/H3 vs lock-free SeqCst Dekker in H1!
            if self.cfg.lockfree_pub {
                for b in first..last {
                    if self.veh.clean_bits_p.is_set(b)
                        && !self.veh.beside_p.is_set(b)
                        && !self.veh.opening_p.is_set(b)
                        && !self.veh.opening_a.is_set(b)
                    {
                        self.veh.published_p.set(b);
                        if !self.veh.clean_bits_p.is_set(b)
                            || self.veh.beside_p.is_set(b)
                            || self.veh.opening_p.is_set(b)
                            || self.veh.opening_a.is_set(b)
                        {
                            self.veh.published_p.clear(b);
                        }
                    }
                }
            } else {
                let g = self.lock_stripe(stripe);
                for b in first..last {
                    if g.is_clean_p(b)
                        && !self.veh.opening_p.is_set(b)
                        && !self.veh.opening_a.is_set(b)
                    {
                        self.veh.published_p.set(b);
                        if self.veh.beside_p.is_set(b)
                            || self.veh.opening_p.is_set(b)
                            || self.veh.opening_a.is_set(b)
                        {
                            self.veh.published_p.clear(b);
                        }
                    }
                }
            }
        }
    }

    #[derive(Serialize)]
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
        copy_ms: f64,
        veh_faults_per_frame: f64,
        missed_writes: u64,
        pass: bool,
    }

    #[derive(Serialize)]
    struct Report {
        sim: &'static str,
        workers: usize,
        writers: usize,
        frames: usize,
        results: Vec<ModeResult>,
    }

    fn run_one(cfg: ModeCfg) -> Result<ModeResult, String> {
        // Allocate 128 MiB dual-view MEM_MAPPED section + 128 MiB MEM_WRITE_WATCH pool
        let hmap: HANDLE = unsafe {
            CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                ptr::null(),
                PAGE_READWRITE,
                0,
                TOTAL_BYTES as u32,
                ptr::null(),
            )
        };
        if hmap.is_null() {
            return Err("CreateFileMappingW failed".into());
        }
        let view_p: MEMORY_MAPPED_VIEW_ADDRESS =
            unsafe { MapViewOfFile(hmap, FILE_MAP_ALL_ACCESS, 0, 0, TOTAL_BYTES) };
        let view_a: MEMORY_MAPPED_VIEW_ADDRESS =
            unsafe { MapViewOfFile(hmap, FILE_MAP_ALL_ACCESS, 0, 0, TOTAL_BYTES) };
        if view_p.Value.is_null() || view_a.Value.is_null() {
            unsafe { CloseHandle(hmap) };
            return Err("MapViewOfFile failed".into());
        }
        let ww_ptr = unsafe {
            VirtualAlloc(
                ptr::null_mut(),
                WW_BYTES,
                MEM_RESERVE | MEM_COMMIT | MEM_WRITE_WATCH,
                PAGE_READWRITE,
            )
        };
        if ww_ptr.is_null() {
            unsafe {
                UnmapViewOfFile(view_p);
                UnmapViewOfFile(view_a);
                CloseHandle(hmap);
            }
            return Err("VirtualAlloc(MEM_WRITE_WATCH) failed".into());
        }
        // Touch all pages so committed
        unsafe {
            ptr::write_bytes(view_p.Value as *mut u8, 0, TOTAL_BYTES);
            ptr::write_bytes(ww_ptr as *mut u8, 0, WW_BYTES);
        }

        let veh = Arc::new(VehContext {
            primary_base: view_p.Value as usize,
            alias_base: view_a.Value as usize,
            opening_p: AtomicBits::new(),
            opening_a: AtomicBits::new(),
            beside_p: AtomicBits::new(),
            published_p: AtomicBits::new(),
            clean_bits_p: AtomicBits::new(),
            opened_q: std::array::from_fn(|_| Mutex::new(Vec::new())),
            veh_faults: AtomicU64::new(0),
            veh_vp_ns: AtomicU64::new(0),
        });
        ACTIVE_VEH.store(Arc::as_ptr(&veh) as *mut VehContext, Ordering::Release);
        let veh_handle = unsafe { AddVectoredExceptionHandler(1, Some(veh_handler)) };
        if veh_handle.is_null() {
            ACTIVE_VEH.store(ptr::null_mut(), Ordering::Release);
            return Err("AddVectoredExceptionHandler failed".into());
        }

        let engine = Arc::new(GuardEngine::new(cfg, veh.clone()));

        // Pre-build deterministic per-submission spans (16 subs x 15 spans = 240 spans/frame,
        // each 8..16 blocks inside one stripe so sharding is exact).
        let mut sub_spans: Vec<Vec<(usize, usize)>> = Vec::with_capacity(SUBMITS);
        for s in 0..SUBMITS {
            let mut v = Vec::with_capacity(SPANS_PER_SUB);
            for k in 0..SPANS_PER_SUB {
                let stripe = (s * 3 + k) % STRIPES;
                let off = ((s * 7 + k * 13) % (BLOCKS_PER_STRIPE - 16)) & !7;
                let len = if (k + s) % 3 == 0 { 12 } else { 8 };
                let first = stripe * BLOCKS_PER_STRIPE + off;
                v.push((first, first + len));
            }
            sub_spans.push(v);
        }
        let sub_spans = Arc::new(sub_spans);

        // Concurrent ask_first (GetWriteWatch) thread
        let stop_flag = Arc::new(AtomicBool::new(false));
        let ww_active = Arc::new(AtomicBool::new(false));
        let ww_ns_total = Arc::new(AtomicU64::new(0));
        let ww_calls_total = Arc::new(AtomicU64::new(0));
        let ww_base = ww_ptr as usize;
        let ww_thread = {
            let stop = stop_flag.clone();
            let active = ww_active.clone();
            let ww_ns = ww_ns_total.clone();
            let ww_calls = ww_calls_total.clone();
            std::thread::spawn(move || {
                let mut addrs = vec![ptr::null_mut::<std::ffi::c_void>(); 4096];
                let mut gran: u32 = 0;
                let mut chunk = 0usize;
                while !stop.load(Ordering::Relaxed) {
                    if !active.load(Ordering::Acquire) {
                        std::thread::yield_now();
                        continue;
                    }
                    let base = ww_base + (chunk % WW_CHUNKS) * WW_CHUNK;
                    let mut count = addrs.len();
                    let t0 = Instant::now();
                    unsafe {
                        GetWriteWatch(
                            WRITE_WATCH_FLAG_RESET,
                            base as *const _,
                            WW_CHUNK,
                            addrs.as_mut_ptr(),
                            &mut count,
                            &mut gran,
                        );
                    }
                    ww_ns.fetch_add(t0.elapsed().as_nanos() as u64, Ordering::Relaxed);
                    ww_calls.fetch_add(1, Ordering::Relaxed);
                    chunk = chunk.wrapping_add(1);
                }
            })
        };

        // 2 concurrent title-writer/VEH threads (writing primary & alias blocks + dirtying WW pool)
        let writer_round = Arc::new(AtomicUsize::new(0));
        let mut writer_threads = Vec::new();
        for wid in 0..WRITERS {
            let eng = engine.clone();
            let stop = stop_flag.clone();
            let active = ww_active.clone();
            let round = writer_round.clone();
            let p_base = view_p.Value as usize;
            let a_base = view_a.Value as usize;
            let w_base = ww_ptr as usize;
            writer_threads.push(std::thread::spawn(move || {
                let mut step = 1u64;
                while !stop.load(Ordering::Relaxed) {
                    if !active.load(Ordering::Acquire) {
                        std::thread::yield_now();
                        continue;
                    }
                    let r = round.load(Ordering::Relaxed);
                    // Write a deterministic burst of contiguous + scattered blocks (triggers real VEH!)
                    let base_blk = ((r * 37 + wid * 113 + (step as usize) * 19) % (TOTAL_BLOCKS - 8)) & !3;
                    let stamp = ((r as u64) << 32) | ((wid as u64) << 28) | (step & 0x0fff_ffff);
                    let use_alias = (step % 5) == 0;
                    let target = if use_alias { a_base } else { p_base };
                    for db in 0..4 {
                        let b = base_blk + db;
                        unsafe {
                            let ptr64 = (target + b * BLOCK) as *mut u64;
                            ptr::write_volatile(ptr64, stamp);
                        }
                        eng.written_stamps[b].fetch_max(stamp, Ordering::Release);
                    }
                    // Also dirty 8 pages in WW pool so GetWriteWatch has real dirty work
                    let ww_off = ((step as usize * 131 + wid * 64) % (WW_BYTES / 4096)) * 4096;
                    unsafe {
                        ptr::write_volatile((w_base + ww_off) as *mut u64, stamp);
                    }
                    step = step.wrapping_add(1);
                }
            }));
        }

        // 6 persistent front_wide workers synchronized by Barriers
        let start_bar = Arc::new(Barrier::new(WORKERS + 1));
        let end_bar = Arc::new(Barrier::new(WORKERS + 1));
        let cur_sub = Arc::new(AtomicUsize::new(0));
        let next_span = Arc::new(AtomicUsize::new(0));
        let mut workers = Vec::new();
        for _ in 0..WORKERS {
            let eng = engine.clone();
            let spans = sub_spans.clone();
            let sb = start_bar.clone();
            let eb = end_bar.clone();
            let cs = cur_sub.clone();
            let ns = next_span.clone();
            let stop = stop_flag.clone();
            workers.push(std::thread::spawn(move || loop {
                sb.wait();
                if stop.load(Ordering::Acquire) {
                    break;
                }
                let s = cs.load(Ordering::Relaxed);
                let list = &spans[s];
                loop {
                    let idx = ns.fetch_add(1, Ordering::Relaxed);
                    if idx >= list.len() {
                        break;
                    }
                    let (first, last) = list[idx];
                    eng.refresh_span(first, last);
                }
                eb.wait();
            }));
        }

        let mut frame_ms = Vec::with_capacity(FRAMES);
        let mut refresh_wall_ns = 0u64;

        for f in 0..(WARMUP + FRAMES) {
            if f == WARMUP {
                engine.reset_counters();
                ww_ns_total.store(0, Ordering::Relaxed);
                ww_calls_total.store(0, Ordering::Relaxed);
                refresh_wall_ns = 0;
            }
            writer_round.store(f + 1, Ordering::Release);
            let f_t0 = Instant::now();
            ww_active.store(true, Ordering::Release);

            for s in 0..SUBMITS {
                // Pre-dirty ~35 blocks per submission (simulating title writes between subs:
                // mix of 4-block contiguous runs and scattered blocks -> ~560 RO blocks/frame!)
                let stamp = (((f + 1) as u64) << 32) | ((s as u64) << 16) | 1;
                let list = &sub_spans[s];
                for &(first, last) in list.iter().step_by(2) {
                    // Dirty 4 contiguous blocks in every other span
                    for b in first..(first + 4).min(last) {
                        unsafe {
                            let ptr64 = (view_p.Value as usize + b * BLOCK) as *mut u64;
                            ptr::write_volatile(ptr64, stamp);
                        }
                        engine.written_stamps[b].fetch_max(stamp, Ordering::Release);
                    }
                }
                let r_t0 = Instant::now();
                cur_sub.store(s, Ordering::Relaxed);
                next_span.store(0, Ordering::Relaxed);
                start_bar.wait();
                end_bar.wait();
                if f >= WARMUP {
                    refresh_wall_ns += r_t0.elapsed().as_nanos() as u64;
                }
            }
            ww_active.store(false, Ordering::Release);
            if f >= WARMUP {
                frame_ms.push(f_t0.elapsed().as_secs_f64() * 1000.0);
            }
        }

        // Stop concurrent writers BEFORE final quiesced correctness sweep
        stop_flag.store(true, Ordering::Release);
        start_bar.wait();
        for w in workers {
            w.join().unwrap();
        }
        ww_thread.join().unwrap();
        for wt in writer_threads {
            wt.join().unwrap();
        }

        // Quiesced bit-exact correctness sweep across ALL 2,048 blocks: after writers stop,
        // one full `refresh_span` pass MUST leave every block's shadow bytes bit-identical
        // to the live primary view (`missed_writes == 0`)!
        for stripe in 0..STRIPES {
            let first = stripe * BLOCKS_PER_STRIPE;
            engine.refresh_span(first, first + BLOCKS_PER_STRIPE);
        }
        let mut missed_writes = 0u64;
        for b in 0..TOTAL_BLOCKS {
            let live_val = unsafe { ptr::read_volatile((view_p.Value as usize + b * BLOCK) as *const u64) };
            let shad_val = unsafe { *(engine.shadow.as_ptr().add(b * BLOCK) as *const u64) };
            if live_val != shad_val {
                missed_writes += 1;
            }
        }

        unsafe {
            RemoveVectoredExceptionHandler(veh_handle);
            ACTIVE_VEH.store(ptr::null_mut(), Ordering::Release);
            // Restore RW before unmap
            let mut old = 0u32;
            VirtualProtect(view_p.Value, TOTAL_BYTES, PAGE_READWRITE, &mut old);
            VirtualProtect(view_a.Value, TOTAL_BYTES, PAGE_READWRITE, &mut old);
            UnmapViewOfFile(view_p);
            UnmapViewOfFile(view_a);
            CloseHandle(hmap);
            VirtualFree(ww_ptr, 0, MEM_RELEASE);
        }

        frame_ms.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let p50 = frame_ms[frame_ms.len() / 2];
        let p95 = frame_ms[(frame_ms.len() * 95 / 100).min(frame_ms.len() - 1)];
        let nf = FRAMES as f64;
        // Normalize WW cost to 220 calls/frame (matching v3003 heavy cafe)
        let ww_calls = ww_calls_total.load(Ordering::Relaxed).max(1) as f64;
        let ww_us_per_call = (ww_ns_total.load(Ordering::Relaxed) as f64 / 1000.0) / ww_calls;
        let ww_ms_per_frame = (ww_us_per_call * 220.0) / 1000.0;

        Ok(ModeResult {
            mode: cfg.name.to_string(),
            frame_p50_ms: p50,
            frame_p95_ms: p95,
            refresh_wall_ms: (refresh_wall_ns as f64 / 1e6) / nf,
            ww_ms_per_frame,
            guards_wait_ms: (engine.guards_wait_ns.load(Ordering::Relaxed) as f64 / 1e6) / nf,
            vp_ms: (engine.vp_ns.load(Ordering::Relaxed) as f64 / 1e6) / nf,
            vp_calls_per_frame: engine.vp_calls.load(Ordering::Relaxed) as f64 / nf,
            ro_blocks_per_frame: engine.ro_blocks.load(Ordering::Relaxed) as f64 / nf,
            copy_ms: (engine.copy_ns.load(Ordering::Relaxed) as f64 / 1e6) / nf,
            veh_faults_per_frame: veh.veh_faults.load(Ordering::Relaxed) as f64 / nf,
            missed_writes,
            pass: missed_writes == 0,
        })
    }

    pub fn run(_broken: bool, _fixed: bool, json_out: Option<&str>) -> Result<(), String> {
        println!(
            "=== SIM-008: guards_convoy_h1_h2_h3 (6 workers + 1 WW + 2 VEH writers, 128 MiB dual-view) ==="
        );
        let mut results = Vec::new();
        for &cfg in MODES {
            let r = run_one(cfg)?;
            println!(
                "  {:<28} | p50={:5.2}ms p95={:5.2}ms | refr={:5.2}ms | WW(220)={:5.2}ms | waitG={:6.2}ms | VP={:5.2}ms ({:5.0} calls, {:5.0} blks) | copy={:4.2}ms | VEH={:4.0} | missed={} [{}]",
                r.mode,
                r.frame_p50_ms,
                r.frame_p95_ms,
                r.refresh_wall_ms,
                r.ww_ms_per_frame,
                r.guards_wait_ms,
                r.vp_ms,
                r.vp_calls_per_frame,
                r.ro_blocks_per_frame,
                r.copy_ms,
                r.veh_faults_per_frame,
                r.missed_writes,
                if r.pass { "PASS" } else { "FAIL" }
            );
            results.push(r);
        }
        if let Some(path) = json_out {
            let rep = Report {
                sim: "SIM-008_guards_convoy_h1_h2_h3",
                workers: WORKERS,
                writers: WRITERS,
                frames: FRAMES,
                results,
            };
            let s = serde_json::to_string_pretty(&rep).map_err(|e| e.to_string())?;
            std::fs::write(path, s).map_err(|e| e.to_string())?;
            println!("Wrote JSON report to {path}");
        }
        Ok(())
    }
}

#[cfg(not(windows))]
pub mod run_sim {
    pub fn run(_broken: bool, _fixed: bool, _json_out: Option<&str>) -> Result<(), String> {
        Err("SIM-008 requires Windows (Win32 CreateFileMappingW / MapViewOfFile / VirtualProtect / GetWriteWatch / VEH)".into())
    }
}
