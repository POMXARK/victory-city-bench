//! SIM-005: Kernel VAD Lock (`GetWriteWatch` + `VirtualProtect`) Collision,
//! Global `GUARDS` Mutex Convoy & Synchronous `texture::digest` Barrier Tail.
//!
//! 100% game-agnostic Win32 + bare-metal CPU simulation reproducing the exact
//! remaining 39.6 ms (55.2% of submitting-thread frame time) bottleneck measured
//! on Ryzen 7 5700X + RTX 5080 after SIM-001/002/003:
//!   - Live telemetry origin:
//!     * `GetWriteWatch`: 264 kernel calls/frame over 4,374 MB (13.4 ms submit /
//!       54.5-83.8 ms all-threads), yet only 3,181 4 KiB pages (12.4 MB = 0.28%) dirty
//!     * `MEM_MAPPED` view guards: 405 64 KiB blocks re-protected via `VirtualProtect(RO)`
//!       (35.3-49.1 ms all-threads) under a single global `GUARDS` mutex ->
//!       114.3-382.2 ms thread convoy wait across 6 `front_wide` workers + texture threads
//!     * `texture::digest`: ~21 MB/frame of blind `HASH_EVERY=8` re-hashing on clean
//!       guarded textures synchronously inside `front_wide` barriers (#1 Rust hotspot in ETW)
//!     * 14 background CPU threads (guest writers + engine contention) on 8C/16T Zen 3
//!
//! --broken (Red State — Current Contended Path):
//!   1. Queries all 16 `MEM_WRITE_WATCH` reservations (256 MiB) on every one of
//!      16 submissions/frame = 256 `GetWriteWatch` calls (4,096 MiB/f), overlapping
//!      with background `VirtualProtect(RO)` -> `EPROCESS.AddressCreationLock` collision.
//!   2. Single global `GUARDS: Mutex` held across `VirtualProtect(PAGE_READONLY)`
//!      for all 6 `front_wide` workers + background texture refresher -> lock convoy.
//!   3. Synchronous `HASH_EVERY=8` `texture::digest` (~21 MiB/f) on clean guarded
//!      textures inside the `front_wide` parallel barrier.
//!
//! --fixed (Green State — Three Structural Levers, Zero `GUARD_HOT`, `missed_writes == 0`):
//!   1. Cold-Reservation Hardware `PAGE_READONLY` Tiering + Phase-Separated Active
//!      `GetWriteWatch`: reservations with 0 writes for >= 3 frames are marked
//!      `PAGE_READONLY` once (0 `GetWriteWatch` calls/frame thereafter; any mid-frame
//!      guest write triggers hardware VEH wake-up -> `RW` + `MEM_WRITE_WATCH`,
//!      guaranteeing `missed_ww_writes == 0`!). Active reservations run phase-separated
//!      from `VirtualProtect` (`T34` per-reservation parallel `GetWriteWatch`).
//!   2. Lock-Free `CLEAN`/`PUBLISHED` Bitset + 16-Stripe Sharded `GUARDS` Metadata +
//!      Out-of-Lock Serialized `VirtualProtect(RO)` (`T1` compliant: never parallel `VP`)
//!      with `SeqCst` `OPENING` post-check (`T15` race-free).
//!   3. Guard-Trusted Texture Refresh (`T37`): skip blind `HASH_EVERY=8` `texture::digest`
//!      on clean guarded textures; digest only genuinely dirty textures (~3 MiB/f).
//!
//! Every frame verifies 100% bit-exact write observation across all 3 pools:
//!   `missed_ww_writes == 0`, `missed_view_writes == 0`, `missed_tex_writes == 0`.

#[cfg(windows)]
pub mod run_sim {
    use serde::Serialize;
    use std::ptr;
    use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU64, Ordering};
    use std::sync::{Arc, Barrier, Mutex};
    use std::time::Instant;

    use windows_sys::Win32::Foundation::{CloseHandle, EXCEPTION_ACCESS_VIOLATION, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::Debug::{
        AddVectoredExceptionHandler, RemoveVectoredExceptionHandler, EXCEPTION_POINTERS,
    };
    use windows_sys::Win32::System::Memory::{
        CreateFileMappingW, GetWriteWatch, MapViewOfFile, UnmapViewOfFile, VirtualAlloc,
        VirtualFree, VirtualProtect, FILE_MAP_ALL_ACCESS, MEM_COMMIT, MEM_RELEASE, MEM_RESERVE,
        MEMORY_MAPPED_VIEW_ADDRESS, PAGE_READONLY, PAGE_READWRITE,
    };

    const PAGE: usize = 4096;
    const BLOCK: usize = 64 * 1024; // 64 KiB view guard block
    const MEM_WRITE_WATCH: u32 = 0x0020_0000;
    const WRITE_WATCH_FLAG_RESET: u32 = 1;
    const EXCEPTION_CONTINUE_EXECUTION: i32 = -1;
    const EXCEPTION_CONTINUE_SEARCH: i32 = 0;

    // Exact live-calibrated topology (16 subs/frame, 16 WW reservations = 256 MiB -> 4,096 MiB/f)
    const SUBMITS: usize = 16;
    const WARMUP: usize = 4;
    const FRAMES: usize = 20;

    const WW_RESERVATIONS: usize = 16;
    const WW_HOT_COUNT: usize = 4; // 4 hot (64 MiB), 12 cold/static (192 MiB)
    const WW_RES_BYTES: usize = 16 * 1024 * 1024; // 16 MiB each -> 256 MiB total
    const WW_RES_PAGES: usize = WW_RES_BYTES / PAGE; // 4,096 pages
    const WW_DIRTY_PAGES_PER_HOT_SUB: usize = 50; // 4 * 50 * 16 = 3,200 dirty 4K pages/f (live: 3,181)

    // MEM_MAPPED view pool: 256 MiB = 4,096 blocks of 64 KiB
    const VIEW_BLOCKS: usize = 4096;
    const VIEW_BYTES: usize = VIEW_BLOCKS * BLOCK;
    const VIEW_WORDS: usize = VIEW_BLOCKS / 64;
    const VIEW_DIRTY_PER_SUB: usize = 26; // 26 * 16 = 416 dirty blocks/f (live: 405 VP blocks)
    const VIEW_CLEAN_SPANS_PER_SUB: usize = 300; // 300 * 16 = 4,800 clean spans/f (live: 4,756)

    // Guarded textures inside the MEM_MAPPED view pool (blocks 2048..4096 = 128 MiB = 1,024 textures of 128 KiB)
    const TEX_BASE_BLOCK: usize = 2048;
    const TEX_COUNT: usize = 1024;
    const TEX_BLOCKS_EACH: usize = 2; // 128 KiB each
    const TEX_BYTES_EACH: usize = TEX_BLOCKS_EACH * BLOCK;
    const TEX_HASH_EVERY: usize = 8; // 1,024 / 8 = 128 textures * 128 KiB = 16.0 MiB/f blind hash + dirty
    const TEX_DIRTY_PER_SUB: usize = 2; // 2 * 12 = 24 * 128 KiB = 3.0 MiB/f genuinely mutated textures

    const WORKERS: usize = 6; // matches 6 front_wide workers on Ryzen 7 5700X
    const BG_CONTENTION_THREADS: usize = 8; // + 6 workers + 1 bg tex thread = 15 active threads on 8C/16T
    const SHARDS: usize = 16; // 16 stripes of 256 blocks (16 MiB each)

    #[derive(Serialize, Debug, Clone)]
    pub struct Sim005Metrics {
        pub mode: String,
        pub frames: usize,
        pub total_frame_mean_ms: f64,
        pub total_frame_p50_ms: f64,
        pub total_frame_p90_ms: f64,
        pub emu_work_submit_ms: f64,
        pub ww_submit_ms: f64,
        pub ww_calls_per_frame: f64,
        pub ww_mb_per_frame: f64,
        pub front_wide_submit_ms: f64,
        pub vp_calls_per_frame: f64,
        pub vp_all_threads_ms: f64,
        pub guards_wait_all_threads_ms: f64,
        pub digest_all_threads_ms: f64,
        pub digest_mb_per_frame: f64,
        pub copy_all_threads_ms: f64,
        pub veh_faults_per_frame: f64,
        pub cold_veh_wakeups_total: u64,
        pub opening_restores_total: u64,
        pub missed_ww_writes: u64,
        pub missed_view_writes: u64,
        pub missed_tex_writes: u64,
        pub pass: bool,
    }

    #[derive(Serialize, Debug)]
    pub struct Sim005Report {
        pub sim: String,
        pub broken: Option<Sim005Metrics>,
        pub fixed: Option<Sim005Metrics>,
        pub speedup_total: Option<f64>,
        pub speedup_emu_work: Option<f64>,
        pub speedup_ww: Option<f64>,
        pub speedup_front_wide: Option<f64>,
        pub guards_wait_reduction_x: Option<f64>,
    }

    // -------------------------------------------------------------------------
    // Cache-line-padded atomic bitset for 4,096 blocks (64 x u64)
    // -------------------------------------------------------------------------
    struct AtomicBits {
        words: [AtomicU64; VIEW_WORDS],
    }

    impl AtomicBits {
        const fn new() -> Self {
            Self {
                words: [const { AtomicU64::new(0) }; VIEW_WORDS],
            }
        }
        #[inline]
        fn set(&self, idx: usize) {
            self.words[idx >> 6].fetch_or(1u64 << (idx & 63), Ordering::SeqCst);
        }
        #[inline]
        fn clear(&self, idx: usize) {
            self.words[idx >> 6].fetch_and(!(1u64 << (idx & 63)), Ordering::SeqCst);
        }
        #[inline]
        fn get(&self, idx: usize) -> bool {
            (self.words[idx >> 6].load(Ordering::Acquire) & (1u64 << (idx & 63))) != 0
        }
    }

    // -------------------------------------------------------------------------
    // 128-bit fast texture digest matching victory-gpu/src/texture.rs::digest
    // -------------------------------------------------------------------------
    #[inline]
    fn texture_digest(bytes: &[u8]) -> u128 {
        const P1: u64 = 0x9E37_79B1_85EB_CA87;
        const P2: u64 = 0xC2B2_AE3D_27D4_EB4F;
        let mut h1 = 0x243F_6A88_85A3_08D3u64 ^ (bytes.len() as u64);
        let mut h2 = 0x1319_8A2E_0370_7344u64;
        let chunks = bytes.chunks_exact(16);
        let rem = chunks.remainder();
        for c in chunks {
            let a = u64::from_le_bytes(c[0..8].try_into().unwrap());
            let b = u64::from_le_bytes(c[8..16].try_into().unwrap());
            h1 = (h1 ^ a.wrapping_mul(P1)).rotate_left(27).wrapping_mul(P2);
            h2 = (h2 ^ b.wrapping_mul(P2)).rotate_left(31).wrapping_mul(P1);
        }
        for &b in rem {
            h1 = (h1 ^ u64::from(b)).wrapping_mul(P1);
        }
        h1 ^= h2 >> 17;
        h2 ^= h1 >> 23;
        (u128::from(h1) << 64) | u128::from(h2)
    }

    // -------------------------------------------------------------------------
    // Global VEH context for both MEM_MAPPED views AND cold WW reservations
    // -------------------------------------------------------------------------
    struct VehCtx {
        view_base: usize,
        view_end: usize,
        ww_bases: [usize; WW_RESERVATIONS],
        ww_cold_ro: [AtomicBool; WW_RESERVATIONS],
        ww_cold_woke: [AtomicBool; WW_RESERVATIONS],
        protected_bits: AtomicBits,
        clean_bits: AtomicBits,
        opening_bits: AtomicBits,
        veh_faults: AtomicU64,
        cold_veh_wakeups: AtomicU64,
    }

    static ACTIVE_VEH: AtomicPtr<VehCtx> = AtomicPtr::new(ptr::null_mut());

    unsafe extern "system" fn veh_handler(info: *mut EXCEPTION_POINTERS) -> i32 {
        let ctx_ptr = ACTIVE_VEH.load(Ordering::Acquire);
        if ctx_ptr.is_null() || info.is_null() {
            return EXCEPTION_CONTINUE_SEARCH;
        }
        let rec = (*info).ExceptionRecord;
        if rec.is_null() || (*rec).ExceptionCode != EXCEPTION_ACCESS_VIOLATION {
            return EXCEPTION_CONTINUE_SEARCH;
        }
        // ExceptionInformation[0] == 1 means write access violation
        if (*rec).NumberParameters < 2 || (*rec).ExceptionInformation[0] != 1 {
            return EXCEPTION_CONTINUE_SEARCH;
        }
        let addr = (*rec).ExceptionInformation[1];
        let ctx = &*ctx_ptr;

        // 1. Check MEM_MAPPED view range
        if addr >= ctx.view_base && addr < ctx.view_end {
            let block = (addr - ctx.view_base) / BLOCK;
            ctx.opening_bits.set(block);
            ctx.clean_bits.clear(block);
            ctx.protected_bits.clear(block);
            let mut old = 0u32;
            let blk_ptr = (ctx.view_base + block * BLOCK) as *const std::ffi::c_void;
            let ok = VirtualProtect(blk_ptr, BLOCK, PAGE_READWRITE, &mut old) != 0;
            ctx.opening_bits.clear(block);
            if ok {
                ctx.veh_faults.fetch_add(1, Ordering::Relaxed);
                return EXCEPTION_CONTINUE_EXECUTION;
            }
            return EXCEPTION_CONTINUE_SEARCH;
        }

        // 2. Check cold-promoted MEM_WRITE_WATCH reservations (hardware MMU wake-up!)
        for r in 0..WW_RESERVATIONS {
            let base = ctx.ww_bases[r];
            if addr >= base && addr < base + WW_RES_BYTES {
                if ctx.ww_cold_ro[r].load(Ordering::Acquire) {
                    let mut old = 0u32;
                    let ok = VirtualProtect(base as *const std::ffi::c_void, WW_RES_BYTES, PAGE_READWRITE, &mut old) != 0;
                    if ok {
                        ctx.ww_cold_ro[r].store(false, Ordering::Release);
                        ctx.ww_cold_woke[r].store(true, Ordering::Release);
                        ctx.cold_veh_wakeups.fetch_add(1, Ordering::Relaxed);
                        ctx.veh_faults.fetch_add(1, Ordering::Relaxed);
                        return EXCEPTION_CONTINUE_EXECUTION;
                    }
                }
            }
        }
        EXCEPTION_CONTINUE_SEARCH
    }

    // -------------------------------------------------------------------------
    // Sharded metadata (cache-line padded to prevent Zen 3 false sharing)
    // -------------------------------------------------------------------------
    #[repr(align(64))]
    struct GuardShard {
        lock: Mutex<Vec<u8>>, // 0 = RW, 1 = RO+clean
    }

    struct GlobalGuardMeta {
        state: Vec<u8>,
    }

    // -------------------------------------------------------------------------
    // Background CPU contention (8 threads -> realistic 8C/16T Zen 3 pressure)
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
                    let mut buf = vec![(t as u64).wrapping_add(1); 4096];
                    let mut idx = t * 17;
                    let mut acc = 0u64;
                    while !s.load(Ordering::Relaxed) {
                        for _ in 0..256 {
                            idx = (idx + 7) & 4095;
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
    // Persistent 6-worker front_wide pool (zero per-submission OS thread spawn!)
    // -------------------------------------------------------------------------
    struct WorkerPool {
        stop: Arc<AtomicBool>,
        start_bar: Arc<Barrier>,
        done_bar: Arc<Barrier>,
        task_fn: Arc<Mutex<Option<Box<dyn Fn(usize) + Send + Sync>>>>,
        handles: Vec<std::thread::JoinHandle<()>>,
    }

    impl WorkerPool {
        fn new(n: usize) -> Self {
            let stop = Arc::new(AtomicBool::new(false));
            let start_bar = Arc::new(Barrier::new(n + 1));
            let done_bar = Arc::new(Barrier::new(n + 1));
            let task_fn: Arc<Mutex<Option<Box<dyn Fn(usize) + Send + Sync>>>> =
                Arc::new(Mutex::new(None));
            let mut handles = Vec::with_capacity(n);
            for tid in 0..n {
                let s = stop.clone();
                let sb = start_bar.clone();
                let db = done_bar.clone();
                let tf = task_fn.clone();
                handles.push(std::thread::spawn(move || loop {
                    sb.wait();
                    if s.load(Ordering::Acquire) {
                        db.wait();
                        break;
                    }
                    // Safety: main thread holds immutable task while workers execute between barriers
                    let f_ptr: *const (dyn Fn(usize) + Send + Sync) = {
                        let g = tf.lock().unwrap();
                        g.as_deref().unwrap() as *const _
                    };
                    unsafe { (*f_ptr)(tid) };
                    db.wait();
                }));
            }
            Self {
                stop,
                start_bar,
                done_bar,
                task_fn,
                handles,
            }
        }

        fn run<F: Fn(usize) + Send + Sync>(&self, f: F) {
            // Erase lifetime safely: we wait on `done_bar` before `f` drops.
            let boxed: Box<dyn Fn(usize) + Send + Sync> = unsafe {
                let b: Box<dyn Fn(usize) + Send + Sync + '_> = Box::new(f);
                std::mem::transmute(b)
            };
            *self.task_fn.lock().unwrap() = Some(boxed);
            self.start_bar.wait();
            self.done_bar.wait();
            *self.task_fn.lock().unwrap() = None;
        }
    }

    impl Drop for WorkerPool {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            self.start_bar.wait();
            self.done_bar.wait();
            for h in self.handles.drain(..) {
                let _ = h.join();
            }
        }
    }

    fn run_mode(fixed: bool) -> Result<Sim005Metrics, String> {
        // 1. Allocate 16 MEM_PRIVATE | MEM_WRITE_WATCH reservations (256 MiB)
        let mut ww_bases = [0usize; WW_RESERVATIONS];
        for r in 0..WW_RESERVATIONS {
            let p = unsafe {
                VirtualAlloc(
                    ptr::null(),
                    WW_RES_BYTES,
                    MEM_RESERVE | MEM_COMMIT | MEM_WRITE_WATCH,
                    PAGE_READWRITE,
                )
            };
            if p.is_null() {
                return Err(format!("VirtualAlloc MEM_WRITE_WATCH failed for res {r}"));
            }
            // Touch all pages once and reset write watch so pages are committed
            unsafe {
                ptr::write_bytes(p as *mut u8, 0, WW_RES_BYTES);
                let mut addrs = vec![ptr::null_mut(); WW_RES_PAGES];
                let mut cnt = WW_RES_PAGES;
                let mut gran = 0u32;
                let rc = GetWriteWatch(
                    WRITE_WATCH_FLAG_RESET,
                    p,
                    WW_RES_BYTES,
                    addrs.as_mut_ptr(),
                    &mut cnt,
                    &mut gran,
                );
                if rc != 0 {
                    return Err(format!("Initial GetWriteWatch failed rc={rc}"));
                }
            }
            ww_bases[r] = p as usize;
        }

        // 2. Allocate 256 MiB MEM_MAPPED view (4,096 blocks of 64 KiB)
        let hmap = unsafe {
            CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                ptr::null(),
                PAGE_READWRITE,
                (VIEW_BYTES >> 32) as u32,
                (VIEW_BYTES & 0xFFFF_FFFF) as u32,
                ptr::null(),
            )
        };
        if hmap.is_null() {
            return Err("CreateFileMappingW failed".into());
        }
        let view_addr: MEMORY_MAPPED_VIEW_ADDRESS =
            unsafe { MapViewOfFile(hmap, FILE_MAP_ALL_ACCESS, 0, 0, VIEW_BYTES) };
        if view_addr.Value.is_null() {
            unsafe { CloseHandle(hmap) };
            return Err("MapViewOfFile failed".into());
        }
        let view_base = view_addr.Value as usize;
        unsafe { ptr::write_bytes(view_base as *mut u8, 0x33, VIEW_BYTES) };

        // 3. Shadow mirrors for bit-exact verification (missed_writes == 0)
        let mut ww_shadow: Vec<Vec<u64>> = (0..WW_RESERVATIONS)
            .map(|_| vec![0u64; WW_RES_PAGES])
            .collect();
        let view_shadow: Vec<AtomicU64> = (0..VIEW_BLOCKS).map(|_| AtomicU64::new(0)).collect();
        let tex_hashes: Vec<AtomicU64> = (0..TEX_COUNT).map(|_| AtomicU64::new(0)).collect();
        let tex_expected_tag: Vec<AtomicU64> = (0..TEX_COUNT).map(|_| AtomicU64::new(0)).collect();
        let tex_observed_tag: Vec<AtomicU64> = (0..TEX_COUNT).map(|_| AtomicU64::new(0)).collect();

        // Initialize baseline texture hashes
        for t in 0..TEX_COUNT {
            let blk = TEX_BASE_BLOCK + t * TEX_BLOCKS_EACH;
            let slice = unsafe {
                std::slice::from_raw_parts((view_base + blk * BLOCK) as *const u8, TEX_BYTES_EACH)
            };
            let h = texture_digest(slice) as u64;
            tex_hashes[t].store(h, Ordering::Relaxed);
        }

        // 4. Install VEH handler
        let veh_ctx = Box::new(VehCtx {
            view_base,
            view_end: view_base + VIEW_BYTES,
            ww_bases,
            ww_cold_ro: [const { AtomicBool::new(false) }; WW_RESERVATIONS],
            ww_cold_woke: [const { AtomicBool::new(false) }; WW_RESERVATIONS],
            protected_bits: AtomicBits::new(),
            clean_bits: AtomicBits::new(),
            opening_bits: AtomicBits::new(),
            veh_faults: AtomicU64::new(0),
            cold_veh_wakeups: AtomicU64::new(0),
        });
        let veh_ctx_ptr: *const VehCtx = &*veh_ctx;
        ACTIVE_VEH.store(veh_ctx_ptr as *mut VehCtx, Ordering::Release);
        let veh_handle = unsafe { AddVectoredExceptionHandler(1, Some(veh_handler)) };
        if veh_handle.is_null() {
            ACTIVE_VEH.store(ptr::null_mut(), Ordering::Release);
            return Err("AddVectoredExceptionHandler failed".into());
        }

        // Guard metadata (broken = single global GUARDS mutex; fixed = 16-stripe shards + serialized VP lock)
        let global_guards = Arc::new(Mutex::new(GlobalGuardMeta {
            state: vec![0u8; VIEW_BLOCKS],
        }));
        let shards: Vec<GuardShard> = (0..SHARDS)
            .map(|_| GuardShard {
                lock: Mutex::new(vec![0u8; VIEW_BLOCKS / SHARDS]),
            })
            .collect();
        let vp_serial_lock = Mutex::new(());

        // Start realistic background contention (8 threads)
        let _bg = BgContention::start(BG_CONTENTION_THREADS);

        // In --broken mode, a background texture-queue thread also contends on GUARDS + VirtualProtect
        // concurrently with GetWriteWatch (exactly like TextureQueue worker vs submitting thread in live!)
        let bg_tex_stop = Arc::new(AtomicBool::new(false));
        let bg_tex_vp_ns = Arc::new(AtomicU64::new(0));
        let bg_tex_wait_ns = Arc::new(AtomicU64::new(0));
        let bg_tex_handle = if !fixed {
            let stop = bg_tex_stop.clone();
            let gg = global_guards.clone();
            let vp_ns = bg_tex_vp_ns.clone();
            let wait_ns = bg_tex_wait_ns.clone();
            let vb = view_base;
            let ctx_addr = veh_ctx_ptr as usize;
            Some(std::thread::spawn(move || {
                let ctx = unsafe { &*(ctx_addr as *const VehCtx) };
                let mut cursor = TEX_BASE_BLOCK;
                while !stop.load(Ordering::Relaxed) {
                    let b = cursor;
                    cursor += 1;
                    if cursor >= VIEW_BLOCKS {
                        cursor = TEX_BASE_BLOCK;
                    }
                    let tw0 = Instant::now();
                    let mut g = gg.lock().unwrap();
                    let wdt = tw0.elapsed().as_nanos() as u64;
                    if wdt > 200 {
                        wait_ns.fetch_add(wdt, Ordering::Relaxed);
                    }
                    if g.state[b] == 0 {
                        let tv0 = Instant::now();
                        let mut old = 0u32;
                        unsafe {
                            VirtualProtect((vb + b * BLOCK) as *const _, BLOCK, PAGE_READONLY, &mut old);
                        }
                        vp_ns.fetch_add(tv0.elapsed().as_nanos() as u64, Ordering::Relaxed);
                        g.state[b] = 1;
                        ctx.protected_bits.set(b);
                        ctx.clean_bits.set(b);
                    }
                    drop(g);
                    std::thread::yield_now();
                }
            }))
        } else {
            None
        };

        let pool = WorkerPool::new(WORKERS);

        // Cold reservation quiet-frame counter (for --fixed hardware RO tiering)
        let mut ww_quiet_frames = [0u32; WW_RESERVATIONS];

        // Counters (accumulated over measured frames WARMUP..WARMUP+FRAMES)
        let mut frame_times_ms = Vec::with_capacity(FRAMES);
        let mut total_ww_submit_ns = 0u64;
        let mut total_ww_calls = 0u64;
        let mut total_ww_bytes = 0u64;
        let mut total_fw_submit_ns = 0u64;
        let vp_calls = AtomicU64::new(0);
        let vp_all_ns = AtomicU64::new(0);
        let guards_wait_ns = AtomicU64::new(0);
        let digest_all_ns = AtomicU64::new(0);
        let digest_bytes = AtomicU64::new(0);
        let copy_all_ns = AtomicU64::new(0);
        let opening_restores = AtomicU64::new(0);

        let mut missed_ww_writes = 0u64;
        let mut missed_view_writes = 0u64;
        let mut missed_tex_writes = 0u64;

        // Per-worker scratch buffers for memcpy & GetWriteWatch (zero per-sub heap alloc!)
        let worker_scratch: Vec<Mutex<Vec<u8>>> = (0..WORKERS)
            .map(|_| Mutex::new(vec![0u8; TEX_BYTES_EACH]))
            .collect();
        let worker_ww_addrs: Vec<Mutex<Vec<usize>>> = (0..WORKERS)
            .map(|_| Mutex::new(vec![0usize; WW_RES_PAGES]))
            .collect();
        let _ = &vp_serial_lock;

        // Pre-protect all view blocks once before warmup
        {
            let mut old = 0u32;
            unsafe {
                VirtualProtect(view_base as *const _, VIEW_BYTES, PAGE_READONLY, &mut old);
            }
            let mut g = global_guards.lock().unwrap();
            for b in 0..VIEW_BLOCKS {
                g.state[b] = 1;
                veh_ctx.protected_bits.set(b);
                veh_ctx.clean_bits.set(b);
            }
            for s in 0..SHARDS {
                let mut sg = shards[s].lock.lock().unwrap();
                sg.fill(1);
            }
        }

        let mut expected_ww_tokens: Vec<(usize, usize, u64)> = Vec::with_capacity(4096);
        let mut expected_view_tokens: Vec<(usize, u64)> = Vec::with_capacity(1024);

        for frame in 0..(WARMUP + FRAMES) {
            let measured = frame >= WARMUP;
            if frame == WARMUP {
                veh_ctx.veh_faults.store(0, Ordering::Relaxed);
                bg_tex_vp_ns.store(0, Ordering::Relaxed);
                bg_tex_wait_ns.store(0, Ordering::Relaxed);
                vp_calls.store(0, Ordering::Relaxed);
                vp_all_ns.store(0, Ordering::Relaxed);
                guards_wait_ns.store(0, Ordering::Relaxed);
                digest_all_ns.store(0, Ordering::Relaxed);
                digest_bytes.store(0, Ordering::Relaxed);
                copy_all_ns.store(0, Ordering::Relaxed);
            }

            let mut frame_ww_dirty_mask = [false; WW_RESERVATIONS];
            let frame_t0 = Instant::now();

            for sub in 0..SUBMITS {
                expected_ww_tokens.clear();
                expected_view_tokens.clear();

                // -------------------------------------------------------------
                // PHASE 0: Guest CPU writes (real writes to WW pages + real VEH
                //          faults on PAGE_READONLY MEM_MAPPED blocks + textures)
                // -------------------------------------------------------------
                // 0a. Hot MEM_WRITE_WATCH pages (4 hot res * 50 pages = 200 pages/sub -> 3,200/f)
                for r in 0..WW_HOT_COUNT {
                    let base = ww_bases[r];
                    for k in 0..WW_DIRTY_PAGES_PER_HOT_SUB {
                        let page = ((frame * 131 + sub * 53 + k * 79 + r * 17) % WW_RES_PAGES) as usize;
                        let tok = ((frame as u64 + 1) << 40) | ((sub as u64) << 24) | ((r as u64) << 16) | (page as u64);
                        unsafe {
                            let p = (base + page * PAGE) as *mut u64;
                            ptr::write_volatile(p, tok);
                        }
                        expected_ww_tokens.push((r, page, tok));
                    }
                }

                // 0b. Deliberate mid-frame write to a COLD reservation every 6th frame on sub 7!
                //     Proves --fixed hardware PAGE_READONLY VEH wake-up has missed_ww_writes == 0!
                if sub == 7 && frame > 0 && frame % 6 == 0 {
                    let cold_r = WW_HOT_COUNT + ((frame / 6) % (WW_RESERVATIONS - WW_HOT_COUNT));
                    let page = (frame * 37 + 11) % WW_RES_PAGES;
                    let tok = 0xCAFE_0000_0000_0000u64 | ((frame as u64) << 16) | (page as u64);
                    unsafe {
                        let p = (ww_bases[cold_r] + page * PAGE) as *mut u64;
                        ptr::write_volatile(p, tok);
                    }
                    expected_ww_tokens.push((cold_r, page, tok));
                }

                // 0c. Dirty MEM_MAPPED view blocks (26/sub = 416/frame, triggering real VEH!)
                let mut dirty_blocks = Vec::with_capacity(VIEW_DIRTY_PER_SUB + 4);
                for k in 0..VIEW_DIRTY_PER_SUB {
                    let blk = (frame * 97 + sub * 31 + k * 73) % TEX_BASE_BLOCK;
                    let tok = ((frame as u64 + 1) << 32) | ((sub as u64) << 16) | (blk as u64);
                    unsafe {
                        let p = (view_base + blk * BLOCK) as *mut u64;
                        ptr::write_volatile(p, tok);
                    }
                    dirty_blocks.push(blk);
                    expected_view_tokens.push((blk, tok));
                }

                // 0d. Mutate 2 guarded textures per submission inside this sub's tex window (24/frame = 3 MiB/f)
                let tex_start = sub * (TEX_COUNT / SUBMITS);
                let tex_end = tex_start + (TEX_COUNT / SUBMITS);
                if sub < 12 {
                    for j in 0..TEX_DIRTY_PER_SUB {
                        let t = tex_start + ((frame * 11 + j * 17) % (TEX_COUNT / SUBMITS));
                        let blk = TEX_BASE_BLOCK + t * TEX_BLOCKS_EACH;
                        let tok = 0x7E00_0000_0000_0000u64 | ((frame as u64 + 1) << 20) | (t as u64);
                        unsafe {
                            let p = (view_base + blk * BLOCK) as *mut u64;
                            ptr::write_volatile(p, tok);
                        }
                        tex_expected_tag[t].store(tok, Ordering::Relaxed);
                    }
                }

                // -------------------------------------------------------------
                // PHASE 1: GetWriteWatch (broken: 16/sub = 256/f = 4,096 MiB/f;
                //          fixed: skip cold RO reservations -> ~4/sub = 64/f!)
                // -------------------------------------------------------------
                let t_ww = Instant::now();
                let mut sub_ww_calls = 0u64;
                let mut sub_ww_bytes = 0u64;

                // Determine which reservations need GetWriteWatch in this submission
                let mut to_query = Vec::with_capacity(WW_RESERVATIONS);
                for r in 0..WW_RESERVATIONS {
                    if fixed && veh_ctx.ww_cold_ro[r].load(Ordering::Acquire) {
                        // Hardware PAGE_READONLY guard is active -> guaranteed 0 writes!
                        continue;
                    }
                    if fixed && veh_ctx.ww_cold_woke[r].swap(false, Ordering::AcqRel) {
                        // Woke from cold RO via VEH -> reset quiet counter & query now!
                        ww_quiet_frames[r] = 0;
                    }
                    to_query.push(r);
                }
                sub_ww_calls += to_query.len() as u64;
                sub_ww_bytes += (to_query.len() * WW_RES_BYTES) as u64;

                // Query reservations:
                // - broken: wakes 6-thread pool for all 16 reservations every sub
                // - fixed: when <= 4 active reservations, run directly on submitting thread
                //   (zero Barrier(7) OS wakeup/preemption overhead; T34 only wins when > 4 active res!)
                let ww_dirty_lists: Vec<Mutex<Vec<usize>>> =
                    (0..WW_RESERVATIONS).map(|_| Mutex::new(Vec::new())).collect();
                let nq = to_query.len();
                if nq > 0 {
                    if fixed && nq == 1 {
                        let mut addrs = worker_ww_addrs[0].lock().unwrap();
                        for &r in &to_query {
                            let mut cnt = WW_RES_PAGES;
                            let mut gran = 0u32;
                            let rc = unsafe {
                                GetWriteWatch(
                                    WRITE_WATCH_FLAG_RESET,
                                    ww_bases[r] as *const _,
                                    WW_RES_BYTES,
                                    addrs.as_mut_ptr() as *mut *mut std::ffi::c_void,
                                    &mut cnt,
                                    &mut gran,
                                )
                            };
                            if rc == 0 && cnt > 0 {
                                let base = ww_bases[r];
                                let mut out = ww_dirty_lists[r].lock().unwrap();
                                out.reserve(cnt);
                                for &a in &addrs[..cnt] {
                                    out.push((a - base) / PAGE);
                                }
                            }
                        }
                    } else {
                        pool.run(|tid| {
                            let mut addrs = worker_ww_addrs[tid].lock().unwrap();
                            let mut i = tid;
                            while i < nq {
                                let r = to_query[i];
                                let mut cnt = WW_RES_PAGES;
                                let mut gran = 0u32;
                                let rc = unsafe {
                                    GetWriteWatch(
                                        WRITE_WATCH_FLAG_RESET,
                                        ww_bases[r] as *const _,
                                        WW_RES_BYTES,
                                        addrs.as_mut_ptr() as *mut *mut std::ffi::c_void,
                                        &mut cnt,
                                        &mut gran,
                                    )
                                };
                                if rc == 0 && cnt > 0 {
                                    let base = ww_bases[r];
                                    let mut out = ww_dirty_lists[r].lock().unwrap();
                                    out.reserve(cnt);
                                    for &a in &addrs[..cnt] {
                                        out.push((a - base) / PAGE);
                                    }
                                }
                                i += WORKERS;
                            }
                        });
                    }
                }

                // Update WW shadow from detected dirty pages
                for r in &to_query {
                    let dirty = ww_dirty_lists[*r].lock().unwrap();
                    if !dirty.is_empty() {
                        frame_ww_dirty_mask[*r] = true;
                        let base = ww_bases[*r];
                        for &page in dirty.iter() {
                            let val = unsafe { ptr::read_volatile((base + page * PAGE) as *const u64) };
                            ww_shadow[*r][page] = val;
                        }
                    }
                }
                let ww_dt = t_ww.elapsed().as_nanos() as u64;
                if measured {
                    total_ww_submit_ns += ww_dt;
                    total_ww_calls += sub_ww_calls;
                    total_ww_bytes += sub_ww_bytes;
                }

                // Verify 100% of WW writes in this submission were observed!
                for &(r, page, tok) in &expected_ww_tokens {
                    if ww_shadow[r][page] != tok {
                        missed_ww_writes += 1;
                    }
                }

                // -------------------------------------------------------------
                // PHASE 2: `front_wide` refreshes (clean checks + dirty view
                //          guard/VP(RO)/memcpy + texture refresh/digest)
                // -------------------------------------------------------------
                let t_fw = Instant::now();

                if !fixed {
                    // --BROKEN: all 6 workers take global GUARDS mutex for clean check + VP(RO)
                    //           AND run blind HASH_EVERY=8 texture::digest inside front_wide!
                    pool.run(|tid| {
                        let mut scratch = worker_scratch[tid].lock().unwrap();
                        let ctx: &VehCtx = &veh_ctx;

                        // 2a. Clean spans: contend on global GUARDS mutex (simulating non-fast-path checks)
                        let mut ci = tid;
                        while ci < VIEW_CLEAN_SPANS_PER_SUB {
                            let blk = (sub * 113 + ci * 7) % TEX_BASE_BLOCK;
                            let tw0 = Instant::now();
                            let g = global_guards.lock().unwrap();
                            let wdt = tw0.elapsed().as_nanos() as u64;
                            if wdt > 200 {
                                guards_wait_ns.fetch_add(wdt, Ordering::Relaxed);
                            }
                            let _clean = g.state[blk] == 1 && ctx.clean_bits.get(blk);
                            drop(g);
                            ci += WORKERS;
                        }

                        // 2b. Dirty view blocks: hold global GUARDS across VirtualProtect(RO), then memcpy
                        let mut di = tid;
                        while di < dirty_blocks.len() {
                            let blk = dirty_blocks[di];
                            let tw0 = Instant::now();
                            let mut g = global_guards.lock().unwrap();
                            let wdt = tw0.elapsed().as_nanos() as u64;
                            if wdt > 200 {
                                guards_wait_ns.fetch_add(wdt, Ordering::Relaxed);
                            }
                            if !ctx.clean_bits.get(blk) {
                                let tv0 = Instant::now();
                                let mut old = 0u32;
                                unsafe {
                                    VirtualProtect(
                                        (view_base + blk * BLOCK) as *const _,
                                        BLOCK,
                                        PAGE_READONLY,
                                        &mut old,
                                    );
                                }
                                vp_all_ns.fetch_add(tv0.elapsed().as_nanos() as u64, Ordering::Relaxed);
                                vp_calls.fetch_add(1, Ordering::Relaxed);
                                g.state[blk] = 1;
                                ctx.protected_bits.set(blk);
                                ctx.clean_bits.set(blk);
                            }
                            drop(g);

                            // Copy 64 KiB block to shadow
                            let tc0 = Instant::now();
                            let src = unsafe {
                                std::slice::from_raw_parts((view_base + blk * BLOCK) as *const u8, BLOCK)
                            };
                            scratch[..BLOCK].copy_from_slice(src);
                            let tok = u64::from_le_bytes(scratch[0..8].try_into().unwrap());
                            view_shadow[blk].store(tok, Ordering::Relaxed);
                            copy_all_ns.fetch_add(tc0.elapsed().as_nanos() as u64, Ordering::Relaxed);
                            di += WORKERS;
                        }

                        // 2c. Textures: HASH_EVERY=8 blind re-hashing inside front_wide!
                        let mut ti = tex_start + tid;
                        while ti < tex_end {
                            let blk0 = TEX_BASE_BLOCK + ti * TEX_BLOCKS_EACH;
                            let dirty = !ctx.clean_bits.get(blk0) || !ctx.clean_bits.get(blk0 + 1);
                            let blind_hash = (frame + ti) % TEX_HASH_EVERY == 0;
                            if dirty {
                                let tw0 = Instant::now();
                                let mut g = global_guards.lock().unwrap();
                                let wdt = tw0.elapsed().as_nanos() as u64;
                                if wdt > 200 {
                                    guards_wait_ns.fetch_add(wdt, Ordering::Relaxed);
                                }
                                let tv0 = Instant::now();
                                let mut old = 0u32;
                                unsafe {
                                    VirtualProtect(
                                        (view_base + blk0 * BLOCK) as *const _,
                                        TEX_BYTES_EACH,
                                        PAGE_READONLY,
                                        &mut old,
                                    );
                                }
                                vp_all_ns.fetch_add(tv0.elapsed().as_nanos() as u64, Ordering::Relaxed);
                                vp_calls.fetch_add(1, Ordering::Relaxed);
                                g.state[blk0] = 1;
                                g.state[blk0 + 1] = 1;
                                ctx.protected_bits.set(blk0);
                                ctx.protected_bits.set(blk0 + 1);
                                ctx.clean_bits.set(blk0);
                                ctx.clean_bits.set(blk0 + 1);
                                drop(g);
                            }
                            if dirty || blind_hash {
                                let td0 = Instant::now();
                                let slice = unsafe {
                                    std::slice::from_raw_parts(
                                        (view_base + blk0 * BLOCK) as *const u8,
                                        TEX_BYTES_EACH,
                                    )
                                };
                                let h = texture_digest(slice) as u64;
                                digest_all_ns.fetch_add(td0.elapsed().as_nanos() as u64, Ordering::Relaxed);
                                digest_bytes.fetch_add(TEX_BYTES_EACH as u64, Ordering::Relaxed);
                                let prev = tex_hashes[ti].swap(h, Ordering::Relaxed);
                                if h != prev || dirty {
                                    let tok = u64::from_le_bytes(slice[0..8].try_into().unwrap());
                                    tex_observed_tag[ti].store(tok, Ordering::Relaxed);
                                }
                            }
                            ti += WORKERS;
                        }
                    });
                } else {
                    // --FIXED (Zero-Convoy, Zero-Spin-Starvation, Zero-T2-Overlap):
                    //   1) Lock-free CLEAN bitset filters 100% of clean spans & clean textures (0 mutexes!)
                    //   2) Submitting thread runs sorted contiguous VirtualProtect(RO) directly
                    //      (0.00 ms GUARDS lock wait, T1 single-thread VP, gap=0 T13/T33 compliant,
                    //       SeqCst OPENING post-check T15 compliant, ZERO consumer spin-loop starvation,
                    //       and ZERO T2 dTLB overlap with parallel memcpy!)
                    //   3) Single parallel pool.run() copies dirty view blocks + digests ONLY dirty
                    //      textures (T37: 0 blind HASH_EVERY digests on clean views)!
                    #[derive(Clone, Copy)]
                    struct WorkItem {
                        start_blk: usize,
                        len_blks: usize,
                        tex_idx: Option<usize>, // None = view block, Some(t) = dirty texture
                    }
                    let mut work_items: Vec<WorkItem> = Vec::with_capacity(dirty_blocks.len() + 8);
                    for &blk in &dirty_blocks {
                        if !veh_ctx.clean_bits.get(blk) {
                            work_items.push(WorkItem {
                                start_blk: blk,
                                len_blks: 1,
                                tex_idx: None,
                            });
                        }
                    }
                    for ti in tex_start..tex_end {
                        let blk0 = TEX_BASE_BLOCK + ti * TEX_BLOCKS_EACH;
                        if !veh_ctx.clean_bits.get(blk0) || !veh_ctx.clean_bits.get(blk0 + 1) {
                            work_items.push(WorkItem {
                                start_blk: blk0,
                                len_blks: TEX_BLOCKS_EACH,
                                tex_idx: Some(ti),
                            });
                        }
                    }
                    work_items.sort_unstable_by_key(|w| w.start_blk);
                    work_items.dedup_by_key(|w| w.start_blk);
                    let total_items = work_items.len();

                    // Step 2a: Lock-free clean-span check (~0.5 us on main thread, 0 mutexes)
                    for ci in 0..VIEW_CLEAN_SPANS_PER_SUB {
                        let blk = (sub * 113 + ci * 7) % TEX_BASE_BLOCK;
                        std::hint::black_box(veh_ctx.clean_bits.get(blk));
                    }

                    // Step 2b: Sole single-thread sorted contiguous VP(RO) (0 lock wait, 0 spin starvation!)
                    {
                        let ctx: &VehCtx = &veh_ctx;
                        let mut i = 0;
                        while i < total_items {
                            let run_start = work_items[i].start_blk;
                            let mut run_end = run_start + work_items[i].len_blks;
                            let mut k = i + 1;
                            while k < total_items && work_items[k].start_blk == run_end {
                                run_end = work_items[k].start_blk + work_items[k].len_blks;
                                k += 1;
                            }
                            for b in run_start..run_end {
                                ctx.protected_bits.set(b);
                            }
                            let tv0 = Instant::now();
                            let mut old = 0u32;
                            unsafe {
                                VirtualProtect(
                                    (view_base + run_start * BLOCK) as *const _,
                                    (run_end - run_start) * BLOCK,
                                    PAGE_READONLY,
                                    &mut old,
                                );
                            }
                            vp_all_ns.fetch_add(tv0.elapsed().as_nanos() as u64, Ordering::Relaxed);
                            vp_calls.fetch_add(1, Ordering::Relaxed);
                            for b in run_start..run_end {
                                if ctx.opening_bits.get(b) {
                                    unsafe {
                                        VirtualProtect(
                                            (view_base + b * BLOCK) as *const _,
                                            BLOCK,
                                            PAGE_READWRITE,
                                            &mut old,
                                        );
                                    }
                                    ctx.protected_bits.clear(b);
                                    opening_restores.fetch_add(1, Ordering::Relaxed);
                                } else {
                                    ctx.clean_bits.set(b);
                                    let shard = b / (VIEW_BLOCKS / SHARDS);
                                    let off = b % (VIEW_BLOCKS / SHARDS);
                                    let mut sg = shards[shard].lock.lock().unwrap();
                                    sg[off] = 1;
                                }
                            }
                            i = k;
                        }
                    }

                    // Step 2c: Lock-free parallel memcpy + dirty texture digest (zero mutexes, zero spin!)
                    if total_items > 0 {
                        let mut scratch = worker_scratch[0].lock().unwrap();
                        if total_items <= 48 {
                            // Zero-barrier inline copy on already-warm submitting core (avoids Barrier(7) preemption!)
                            for item in &work_items {
                                if let Some(ti) = item.tex_idx {
                                    let td0 = Instant::now();
                                    let slice = unsafe {
                                        std::slice::from_raw_parts(
                                            (view_base + item.start_blk * BLOCK) as *const u8,
                                            TEX_BYTES_EACH,
                                        )
                                    };
                                    let h = texture_digest(slice) as u64;
                                    digest_all_ns.fetch_add(td0.elapsed().as_nanos() as u64, Ordering::Relaxed);
                                    digest_bytes.fetch_add(TEX_BYTES_EACH as u64, Ordering::Relaxed);
                                    tex_hashes[ti].store(h, Ordering::Relaxed);
                                    let tok = u64::from_le_bytes(slice[0..8].try_into().unwrap());
                                    tex_observed_tag[ti].store(tok, Ordering::Relaxed);
                                } else {
                                    let blk = item.start_blk;
                                    let tc0 = Instant::now();
                                    let src = unsafe {
                                        std::slice::from_raw_parts((view_base + blk * BLOCK) as *const u8, BLOCK)
                                    };
                                    scratch[..BLOCK].copy_from_slice(src);
                                    let tok = u64::from_le_bytes(scratch[0..8].try_into().unwrap());
                                    view_shadow[blk].store(tok, Ordering::Relaxed);
                                    copy_all_ns.fetch_add(tc0.elapsed().as_nanos() as u64, Ordering::Relaxed);
                                }
                            }
                        } else {
                            drop(scratch);
                            pool.run(|tid| {
                                let mut scratch = worker_scratch[tid].lock().unwrap();
                                let mut idx = tid;
                                while idx < total_items {
                                    let item = work_items[idx];
                                    if let Some(ti) = item.tex_idx {
                                        let td0 = Instant::now();
                                        let slice = unsafe {
                                            std::slice::from_raw_parts(
                                                (view_base + item.start_blk * BLOCK) as *const u8,
                                                TEX_BYTES_EACH,
                                            )
                                        };
                                        let h = texture_digest(slice) as u64;
                                        digest_all_ns.fetch_add(td0.elapsed().as_nanos() as u64, Ordering::Relaxed);
                                        digest_bytes.fetch_add(TEX_BYTES_EACH as u64, Ordering::Relaxed);
                                        tex_hashes[ti].store(h, Ordering::Relaxed);
                                        let tok = u64::from_le_bytes(slice[0..8].try_into().unwrap());
                                        tex_observed_tag[ti].store(tok, Ordering::Relaxed);
                                    } else {
                                        let blk = item.start_blk;
                                        let tc0 = Instant::now();
                                        let src = unsafe {
                                            std::slice::from_raw_parts((view_base + blk * BLOCK) as *const u8, BLOCK)
                                        };
                                        scratch[..BLOCK].copy_from_slice(src);
                                        let tok = u64::from_le_bytes(scratch[0..8].try_into().unwrap());
                                        view_shadow[blk].store(tok, Ordering::Relaxed);
                                        copy_all_ns.fetch_add(tc0.elapsed().as_nanos() as u64, Ordering::Relaxed);
                                    }
                                    idx += WORKERS;
                                }
                            });
                        }
                    }
                }

                let fw_dt = t_fw.elapsed().as_nanos() as u64;
                if measured {
                    total_fw_submit_ns += fw_dt;
                }

                // Verify 100% of view writes in this submission were observed!
                for &(blk, tok) in &expected_view_tokens {
                    if view_shadow[blk].load(Ordering::Relaxed) != tok {
                        missed_view_writes += 1;
                    }
                }
            }

            // End-of-frame: promote cold WW reservations (>= 2 quiet frames) to hardware PAGE_READONLY!
            if fixed {
                for r in 0..WW_RESERVATIONS {
                    if frame_ww_dirty_mask[r] {
                        ww_quiet_frames[r] = 0;
                    } else if !veh_ctx.ww_cold_ro[r].load(Ordering::Acquire) {
                        ww_quiet_frames[r] += 1;
                        if ww_quiet_frames[r] >= 2 {
                            let mut old = 0u32;
                            let ok = unsafe {
                                VirtualProtect(
                                    ww_bases[r] as *const _,
                                    WW_RES_BYTES,
                                    PAGE_READONLY,
                                    &mut old,
                                )
                            } != 0;
                            if ok {
                                veh_ctx.ww_cold_ro[r].store(true, Ordering::Release);
                            }
                        }
                    }
                }
            }

            // End-of-frame: verify 100% of mutated textures were observed!
            for t in 0..TEX_COUNT {
                let exp = tex_expected_tag[t].load(Ordering::Relaxed);
                if exp != 0 && tex_observed_tag[t].load(Ordering::Relaxed) != exp {
                    missed_tex_writes += 1;
                }
            }

            let frame_ms = frame_t0.elapsed().as_secs_f64() * 1000.0;
            if measured {
                frame_times_ms.push(frame_ms);
            }
        }

        // Clean shutdown
        bg_tex_stop.store(true, Ordering::Release);
        if let Some(h) = bg_tex_handle {
            let _ = h.join();
        }
        drop(pool);

        // Restore RW on all reservations & views before removing VEH
        for r in 0..WW_RESERVATIONS {
            let mut old = 0u32;
            unsafe {
                VirtualProtect(ww_bases[r] as *const _, WW_RES_BYTES, PAGE_READWRITE, &mut old);
            }
        }
        {
            let mut old = 0u32;
            unsafe {
                VirtualProtect(view_base as *const _, VIEW_BYTES, PAGE_READWRITE, &mut old);
            }
        }
        ACTIVE_VEH.store(ptr::null_mut(), Ordering::Release);
        unsafe {
            RemoveVectoredExceptionHandler(veh_handle);
            UnmapViewOfFile(view_addr);
            CloseHandle(hmap);
            for r in 0..WW_RESERVATIONS {
                VirtualFree(ww_bases[r] as *mut _, 0, MEM_RELEASE);
            }
        }

        frame_times_ms.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let f = FRAMES as f64;
        let mean_ms = frame_times_ms.iter().sum::<f64>() / f;
        let p50_ms = frame_times_ms[FRAMES / 2];
        let p90_ms = frame_times_ms[((FRAMES as f64) * 0.90) as usize];

        let total_vp_ns = vp_all_ns.load(Ordering::Relaxed) + bg_tex_vp_ns.load(Ordering::Relaxed);
        let total_wait_ns =
            guards_wait_ns.load(Ordering::Relaxed) + bg_tex_wait_ns.load(Ordering::Relaxed);

        let pass = missed_ww_writes == 0 && missed_view_writes == 0 && missed_tex_writes == 0;

        let ww_ms = ((total_ww_submit_ns as f64 / 1e6 / f) * 100.0).round() / 100.0;
        let fw_ms = ((total_fw_submit_ns as f64 / 1e6 / f) * 100.0).round() / 100.0;
        Ok(Sim005Metrics {
            mode: if fixed { "fixed" } else { "broken" }.into(),
            frames: FRAMES,
            total_frame_mean_ms: (mean_ms * 100.0).round() / 100.0,
            total_frame_p50_ms: (p50_ms * 100.0).round() / 100.0,
            total_frame_p90_ms: (p90_ms * 100.0).round() / 100.0,
            emu_work_submit_ms: ((ww_ms + fw_ms) * 100.0).round() / 100.0,
            ww_submit_ms: ww_ms,
            ww_calls_per_frame: ((total_ww_calls as f64 / f) * 10.0).round() / 10.0,
            ww_mb_per_frame: ((total_ww_bytes as f64 / (1024.0 * 1024.0) / f) * 10.0).round() / 10.0,
            front_wide_submit_ms: fw_ms,
            vp_calls_per_frame: ((vp_calls.load(Ordering::Relaxed) as f64 / f) * 10.0).round() / 10.0,
            vp_all_threads_ms: ((total_vp_ns as f64 / 1e6 / f) * 100.0).round() / 100.0,
            guards_wait_all_threads_ms: ((total_wait_ns as f64 / 1e6 / f) * 100.0).round() / 100.0,
            digest_all_threads_ms: ((digest_all_ns.load(Ordering::Relaxed) as f64 / 1e6 / f) * 100.0).round() / 100.0,
            digest_mb_per_frame: ((digest_bytes.load(Ordering::Relaxed) as f64 / (1024.0 * 1024.0) / f) * 10.0).round() / 10.0,
            copy_all_threads_ms: ((copy_all_ns.load(Ordering::Relaxed) as f64 / 1e6 / f) * 100.0).round() / 100.0,
            veh_faults_per_frame: ((veh_ctx.veh_faults.load(Ordering::Relaxed) as f64 / f) * 10.0).round() / 10.0,
            cold_veh_wakeups_total: veh_ctx.cold_veh_wakeups.load(Ordering::Relaxed),
            opening_restores_total: opening_restores.load(Ordering::Relaxed),
            missed_ww_writes,
            missed_view_writes,
            missed_tex_writes,
            pass,
        })
    }

    pub fn run(broken: bool, fixed: bool, json_out: Option<&str>) -> Result<(), String> {
        let run_both = !broken && !fixed;
        let b = if broken || run_both {
            let m = run_mode(false)?;
            println!("[SIM-005 --broken] {m:?}");
            Some(m)
        } else {
            None
        };
        let f = if fixed || run_both {
            let m = run_mode(true)?;
            println!("[SIM-005 --fixed ] {m:?}");
            Some(m)
        } else {
            None
        };

        let (speedup_total, speedup_emu_work, speedup_ww, speedup_front_wide, guards_wait_reduction_x) =
            match (&b, &f) {
                (Some(bm), Some(fm)) => (
                    Some(((bm.total_frame_mean_ms / fm.total_frame_mean_ms.max(0.01)) * 100.0).round() / 100.0),
                    Some(((bm.emu_work_submit_ms / fm.emu_work_submit_ms.max(0.01)) * 100.0).round() / 100.0),
                    Some(((bm.ww_submit_ms / fm.ww_submit_ms.max(0.01)) * 100.0).round() / 100.0),
                    Some(((bm.front_wide_submit_ms / fm.front_wide_submit_ms.max(0.01)) * 100.0).round() / 100.0),
                    Some(((bm.guards_wait_all_threads_ms / fm.guards_wait_all_threads_ms.max(0.01)) * 100.0).round() / 100.0),
                ),
                _ => (None, None, None, None, None),
            };

        if let (Some(st), Some(se), Some(sw), Some(sf), Some(gw)) =
            (speedup_total, speedup_emu_work, speedup_ww, speedup_front_wide, guards_wait_reduction_x)
        {
            println!(
                "\n=== SIM-005 SUMMARY ===\n  Total frame speedup:  {st:.2}x\n  Emulator work speedup:{se:.2}x\n  GetWriteWatch speedup:{sw:.2}x\n  front_wide speedup:   {sf:.2}x\n  GUARDS wait reduction:{gw:.2}x"
            );
        }

        let report = Sim005Report {
            sim: "vad_lock_writewatch_vp_collision".into(),
            broken: b,
            fixed: f,
            speedup_total,
            speedup_emu_work,
            speedup_ww,
            speedup_front_wide,
            guards_wait_reduction_x,
        };

        if let Some(path) = json_out {
            let s = serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?;
            std::fs::write(path, s).map_err(|e| e.to_string())?;
            println!("Wrote JSON report to {path}");
        }
        Ok(())
    }
}

#[cfg(not(windows))]
pub mod run_sim {
    pub fn run(_broken: bool, _fixed: bool, _json_out: Option<&str>) -> Result<(), String> {
        Err("SIM-005 requires Windows (GetWriteWatch + VirtualProtect + VEH)".into())
    }
}
