//! SIM-007: Floating `ask_ahead` Boundaries vs Fixed 1 MiB Chunked `COLD_WW_RO`.
//!
//! Reproduces the exact `v2026.11.30.03` heavy-cafe bottleneck where `asking the write watch`
//! costs 30.4-39.7 ms/frame because dynamic `ask_ahead` coalescing shifts `(first, last)`
//! boundaries every submission, resetting exact-tuple `(start, end)` quiet counters to 0.
//!
//! Compares 4 real Win32 `MEM_PRIVATE | MEM_WRITE_WATCH` + `VirtualProtect(PAGE_READONLY)` +
//! hardware VEH regimes over 256 MiB (16 subs/frame x 20 frames) with floating `ask_ahead`
//! boundaries, mid-frame cold wakes, and post-VP zero-race `GetWriteWatch(0)` verification:
//!   1. `baseline_no_cold_ww`  — raw `GetWriteWatch(RESET)` on every floating range
//!   2. `broken_whole_range`   — exact `(start, end)` key (starved by floating boundaries)
//!   3. `chunked_1m_hole1m`    — 1 MiB chunks, trim ends + split interior holes >= 1 MiB
//!   4. `chunked_1m_hole4m`    — 1 MiB chunks, trim ends + split interior holes >= 4 MiB (T34-safe)

#[cfg(windows)]
pub mod run_sim {
    use serde::Serialize;
    use std::collections::BTreeMap;
    use std::ptr;
    use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU64, Ordering};
    use std::sync::RwLock;
    use std::time::Instant;

    use windows_sys::Win32::Foundation::EXCEPTION_ACCESS_VIOLATION;
    use windows_sys::Win32::System::Diagnostics::Debug::{
        AddVectoredExceptionHandler, RemoveVectoredExceptionHandler, EXCEPTION_POINTERS,
    };
    use windows_sys::Win32::System::Memory::{
        GetWriteWatch, VirtualAlloc, VirtualFree, VirtualProtect, MEM_COMMIT, MEM_RELEASE,
        MEM_RESERVE, PAGE_READONLY, PAGE_READWRITE,
    };

    const KERNEL_PAGE: usize = 4096;
    const PAGE64: usize = 64 * 1024;
    const CHUNK: usize = 1024 * 1024; // 1 MiB fixed chunk
    const MEM_WRITE_WATCH: u32 = 0x0020_0000;
    const WRITE_WATCH_FLAG_RESET: u32 = 1;
    const EXCEPTION_CONTINUE_EXECUTION: i32 = -1;
    const EXCEPTION_CONTINUE_SEARCH: i32 = 0;

    const TOTAL_CHUNKS: usize = 256; // 256 MiB
    const TOTAL_BYTES: usize = TOTAL_CHUNKS * CHUNK;
    const SUBMITS: usize = 16;
    const WARMUP: usize = 4;
    const FRAMES: usize = 20;
    const QUIET_THRESHOLD: u32 = 16; // ~1 frame of 16 submissions

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Mode {
        Baseline,
        WholeRange,
        ChunkedHole1M,
        ChunkedHole4M,
    }

    impl Mode {
        fn name(self) -> &'static str {
            match self {
                Mode::Baseline => "baseline_no_cold_ww",
                Mode::WholeRange => "broken_whole_range",
                Mode::ChunkedHole1M => "chunked_1m_hole1m",
                Mode::ChunkedHole4M => "chunked_1m_hole4m",
            }
        }
    }

    #[derive(Serialize, Debug, Clone)]
    pub struct Sim007Metrics {
        pub mode: String,
        pub ww_ms_per_frame: f64,
        pub ww_calls_per_frame: f64,
        pub ww_mb_per_frame: f64,
        pub skipped_mb_per_frame: f64,
        pub promotes_total: u64,
        pub veh_wakes_total: u64,
        pub race_aborts_total: u64,
        pub missed_writes: u64,
        pub pass: bool,
    }

    #[derive(Serialize, Debug)]
    pub struct Sim007Report {
        pub sim: String,
        pub results: Vec<Sim007Metrics>,
        pub speedup_hole4m_vs_baseline: f64,
        pub speedup_hole4m_vs_whole_range: f64,
    }

    // -------------------------------------------------------------------------
    // Chunked 1 MiB ColdWw state (exact mirror of production watch.rs design)
    // -------------------------------------------------------------------------
    struct ChunkState {
        /// Active hardware-PAGE_READONLY 1 MiB chunk indices (`addr >> 20`).
        active: std::collections::BTreeSet<usize>,
        /// Recent VEH-woken chunk indices so concurrent faults retry cleanly.
        recent: [usize; 32],
        recent_pos: usize,
        /// Quiet call count per 1 MiB chunk index.
        quiet: BTreeMap<usize, u32>,
        /// Wake count per 1 MiB chunk index (backoff + cap at 4).
        wakes: BTreeMap<usize, u32>,
    }

    impl ChunkState {
        fn new() -> Self {
            Self {
                active: std::collections::BTreeSet::new(),
                recent: [0; 32],
                recent_pos: 0,
                quiet: BTreeMap::new(),
                wakes: BTreeMap::new(),
            }
        }
        fn note_recent(&mut self, c: usize) {
            self.recent[self.recent_pos] = c;
            self.recent_pos = (self.recent_pos + 1) % self.recent.len();
        }
        fn in_recent(&self, c: usize) -> bool {
            self.recent.iter().any(|&x| x == c && x != 0)
        }
    }

    struct WholeState {
        active: Vec<(usize, usize)>,
        quiet: BTreeMap<(usize, usize), u32>,
        wakes: BTreeMap<(usize, usize), u32>,
    }

    impl WholeState {
        fn new() -> Self {
            Self {
                active: Vec::new(),
                quiet: BTreeMap::new(),
                wakes: BTreeMap::new(),
            }
        }
    }

    struct VehCtx {
        base: usize,
        end: usize,
        use_chunks: bool,
        chunk_active_flag: AtomicBool,
        chunks: RwLock<ChunkState>,
        whole: RwLock<WholeState>,
        veh_wakes: AtomicU64,
    }

    static ACTIVE_VEH: AtomicPtr<VehCtx> = AtomicPtr::new(ptr::null_mut());

    unsafe extern "system" fn veh_handler(info: *mut EXCEPTION_POINTERS) -> i32 {
        let ctx_ptr = ACTIVE_VEH.load(Ordering::Acquire);
        if ctx_ptr.is_null() {
            return EXCEPTION_CONTINUE_SEARCH;
        }
        let rec = &*(*info).ExceptionRecord;
        if rec.ExceptionCode != EXCEPTION_ACCESS_VIOLATION || rec.NumberParameters < 2 || rec.ExceptionInformation[0] != 1 {
            return EXCEPTION_CONTINUE_SEARCH;
        }
        let at = rec.ExceptionInformation[1];
        let ctx = &*ctx_ptr;
        if at < ctx.base || at >= ctx.end {
            return EXCEPTION_CONTINUE_SEARCH;
        }
        if ctx.use_chunks {
            let cid = at >> 20;
            let mut st = ctx.chunks.write().unwrap();
            if st.active.remove(&cid) {
                let mut old = 0u32;
                VirtualProtect((cid << 20) as *const _, CHUNK, PAGE_READWRITE, &mut old);
                st.note_recent(cid);
                st.quiet.remove(&cid);
                *st.wakes.entry(cid).or_insert(0) += 1;
                ctx.chunk_active_flag.store(!st.active.is_empty(), Ordering::Release);
                ctx.veh_wakes.fetch_add(1, Ordering::Relaxed);
                return EXCEPTION_CONTINUE_EXECUTION;
            }
            if st.in_recent(cid) {
                return EXCEPTION_CONTINUE_EXECUTION;
            }
        } else {
            let mut st = ctx.whole.write().unwrap();
            if let Some(pos) = st.active.iter().position(|&(a, b)| a <= at && at < b) {
                let (a, b) = st.active.remove(pos);
                let mut old = 0u32;
                VirtualProtect(a as *const _, b - a, PAGE_READWRITE, &mut old);
                st.quiet.remove(&(a, b));
                *st.wakes.entry((a, b)).or_insert(0) += 1;
                ctx.veh_wakes.fetch_add(1, Ordering::Relaxed);
                return EXCEPTION_CONTINUE_EXECUTION;
            }
        }
        EXCEPTION_CONTINUE_SEARCH
    }

    /// Subtract active 1 MiB `PAGE_READONLY` chunks from byte range `[start, end)`:
    /// - Always trims leading & trailing cold chunks (zero extra GetWriteWatch syscalls!)
    /// - Splits interior cold holes ONLY if contiguous cold run >= `min_hole_chunks` (T34 safe)
    fn subtract_cold_chunks(
        active: &std::collections::BTreeSet<usize>,
        start: usize,
        end: usize,
        min_hole_chunks: usize,
    ) -> (Vec<(usize, usize)>, usize) {
        if active.is_empty() || start >= end {
            return (vec![(start, end)], 0);
        }
        // Full 1 MiB chunks strictly inside [start, end)
        let c_first = start.div_ceil(CHUNK);
        let c_last = end / CHUNK;
        if c_first >= c_last {
            // Check if single enclosing chunk is active
            let c = start >> 20;
            if ((end - 1) >> 20) == c && active.contains(&c) {
                return (Vec::new(), end - start);
            }
            return (vec![(start, end)], 0);
        }

        // 1. Trim leading partial/full active chunks
        let mut cur_start = start;
        if active.contains(&(cur_start >> 20)) {
            let next_boundary = ((cur_start >> 20) + 1) << 20;
            cur_start = next_boundary.min(end);
        }
        while cur_start + CHUNK <= end && active.contains(&(cur_start >> 20)) {
            cur_start += CHUNK;
        }
        if cur_start >= end {
            return (Vec::new(), end - start);
        }

        // 2. Trim trailing partial/full active chunks
        let mut cur_end = end;
        if cur_end > cur_start && active.contains(&((cur_end - 1) >> 20)) {
            let prev_boundary = ((cur_end - 1) >> 20) << 20;
            cur_end = prev_boundary.max(cur_start);
        }
        while cur_end >= cur_start + CHUNK && active.contains(&((cur_end - CHUNK) >> 20)) {
            cur_end -= CHUNK;
        }
        if cur_start >= cur_end {
            return (Vec::new(), end - start);
        }

        let mut trimmed = (cur_start - start) + (end - cur_end);

        // 3. Find interior contiguous active runs >= min_hole_chunks
        let in_first = cur_start.div_ceil(CHUNK);
        let in_last = cur_end / CHUNK;
        let mut out = Vec::with_capacity(4);
        let mut seg_start = cur_start;
        let mut run_start: Option<usize> = None;
        let mut run_len = 0usize;

        for c in in_first..=in_last {
            let is_cold = c < in_last && active.contains(&c);
            if is_cold {
                if run_start.is_none() {
                    run_start = Some(c);
                    run_len = 1;
                } else {
                    run_len += 1;
                }
            } else {
                if let Some(rs) = run_start {
                    if run_len >= min_hole_chunks {
                        let hole_a = rs << 20;
                        let hole_b = (rs + run_len) << 20;
                        if seg_start < hole_a {
                            out.push((seg_start, hole_a));
                        }
                        seg_start = hole_b;
                        trimmed += hole_b - hole_a;
                    }
                    run_start = None;
                    run_len = 0;
                }
            }
        }
        if seg_start < cur_end {
            out.push((seg_start, cur_end));
        }
        (out, trimmed)
    }

    fn run_mode(mode: Mode) -> Result<Sim007Metrics, String> {
        let ptr_raw = unsafe {
            VirtualAlloc(
                ptr::null(),
                TOTAL_BYTES,
                MEM_RESERVE | MEM_COMMIT | MEM_WRITE_WATCH,
                PAGE_READWRITE,
            )
        };
        if ptr_raw.is_null() {
            return Err("VirtualAlloc 256 MiB MEM_WRITE_WATCH failed".into());
        }
        let base = ptr_raw as usize;
        // Touch every 64 KiB page once so physical pages are committed, then reset write watch
        for off in (0..TOTAL_BYTES).step_by(KERNEL_PAGE) {
            unsafe { ptr::write_volatile((base + off) as *mut u8, 0) };
        }
        let mut scratch = vec![0usize; TOTAL_BYTES / KERNEL_PAGE];
        let mut cnt = scratch.len();
        let mut gran = 0u32;
        unsafe {
            GetWriteWatch(
                WRITE_WATCH_FLAG_RESET,
                base as *const _,
                TOTAL_BYTES,
                scratch.as_mut_ptr().cast(),
                &mut cnt,
                &mut gran,
            );
        }

        let ctx = Box::new(VehCtx {
            base,
            end: base + TOTAL_BYTES,
            use_chunks: matches!(mode, Mode::ChunkedHole1M | Mode::ChunkedHole4M),
            chunk_active_flag: AtomicBool::new(false),
            chunks: RwLock::new(ChunkState::new()),
            whole: RwLock::new(WholeState::new()),
            veh_wakes: AtomicU64::new(0),
        });
        let ctx_ptr: *const VehCtx = &*ctx;
        ACTIVE_VEH.store(ctx_ptr as *mut VehCtx, Ordering::Release);
        let veh = unsafe { AddVectoredExceptionHandler(1, Some(veh_handler)) };
        if veh.is_null() {
            ACTIVE_VEH.store(ptr::null_mut(), Ordering::Release);
            unsafe { VirtualFree(ptr_raw, 0, MEM_RELEASE) };
            return Err("AddVectoredExceptionHandler failed".into());
        }

        // Hot clusters: 4 clusters of 6 MiB each = 24 MiB hot (9.4%), 232 MiB cold (90.6%)
        let hot_clusters = [0usize, 64, 128, 192];
        let mut total_ww_ns = 0u64;
        let mut total_ww_calls = 0u64;
        let mut total_ww_bytes = 0u64;
        let mut total_skipped_bytes = 0u64;
        let mut promotes_total = 0u64;
        let mut race_aborts_total = 0u64;
        let mut missed_writes = 0u64;

        let mut dirty_chunk_seen = vec![false; TOTAL_CHUNKS];
        let mut expected_pages = Vec::with_capacity(512);
        let mut observed_pages = std::collections::HashSet::with_capacity(512);
        let mut peek_buf = vec![0usize; CHUNK / KERNEL_PAGE];

        for frame in 0..(WARMUP + FRAMES) {
            let measured = frame >= WARMUP;
            if frame == WARMUP {
                ctx.veh_wakes.store(0, Ordering::Relaxed);
            }

            for sub in 0..SUBMITS {
                expected_pages.clear();
                observed_pages.clear();

                // 1. Guest writes into hot clusters (50 x 4 KiB pages across 4 clusters = 200 pages/sub)
                for (ci, &c_base) in hot_clusters.iter().enumerate() {
                    for k in 0..50usize {
                        let chunk_off = (k + sub + frame) % 6;
                        let page_in_chunk = (k * 5 + sub * 13 + ci * 7) % (CHUNK / KERNEL_PAGE);
                        let addr = base + (c_base + chunk_off) * CHUNK + page_in_chunk * KERNEL_PAGE;
                        unsafe { ptr::write_volatile(addr as *mut u64, (frame as u64) << 32 | (sub as u64)) };
                        expected_pages.push(addr);
                    }
                }

                // Mid-frame cold wakeups on frames 8, 12, 16 (sub == 7): guest writes into 3 cold chunks!
                if (frame == WARMUP + 4 || frame == WARMUP + 8 || frame == WARMUP + 12) && sub == 7 {
                    for &cold_c in &[20usize, 100, 210] {
                        let addr = base + cold_c * CHUNK + 8192;
                        unsafe { ptr::write_volatile(addr as *mut u64, 0xCAFE_BABE_0000 + frame as u64) };
                        expected_pages.push(addr);
                    }
                }

                // 2. Build 4 FLOATING ask_ahead ranges (jittered by +/- 1..15 64 KiB pages every sub!)
                let mut ranges = [(0usize, 0usize); 4];
                for i in 0..4usize {
                    let nominal_start = base + i * 64 * CHUNK;
                    let nominal_end = base + (i + 1) * 64 * CHUNK;
                    let jitter_lo = if i == 0 { 0 } else { ((frame * 17 + sub * 7 + i * 3) % 16) * PAGE64 };
                    let jitter_hi = if i == 3 { 0 } else { ((frame * 13 + sub * 11 + i * 5) % 16) * PAGE64 };
                    // Ensure all hot clusters and cold wake addresses remain inside ranges
                    let a = nominal_start + jitter_lo.min(2 * CHUNK);
                    let b = nominal_end - jitter_hi.min(2 * CHUNK);
                    ranges[i] = (a, b);
                }
                // Make sure hot clusters are inside: cluster i starts at i*64 MiB; shift range 0..3 slightly
                // Keep range i covering [i*64M, (i+1)*64M - jitter_hi] so hot [i*64M..i*64M+6M] is always covered
                for i in 0..4usize {
                    let nominal_start = base + i * 64 * CHUNK;
                    let nominal_end = base + (i + 1) * 64 * CHUNK;
                    let jitter_hi = ((frame * 13 + sub * 11 + i * 5) % 15) * PAGE64;
                    let jitter_lo = if i > 0 { ((frame * 7 + sub * 5 + i) % 3) * PAGE64 } else { 0 };
                    // Hot cluster starts at nominal_start, so float ONLY the start backward by jitter_lo
                    // (except i=0) and end backward by jitter_hi -> boundaries float every single sub!
                    let a = nominal_start.saturating_sub(jitter_lo);
                    let b = nominal_end - jitter_hi;
                    ranges[i] = (a, b);
                }

                // 3. Execute GetWriteWatch per mode
                let t0 = Instant::now();
                let mut sub_calls = 0u64;
                let mut sub_bytes = 0u64;
                let mut sub_skipped = 0u64;

                for &(r_start, r_end) in &ranges {
                    match mode {
                        Mode::Baseline => {
                            let mut count = (r_end - r_start) / KERNEL_PAGE;
                            let mut gran = 0u32;
                            unsafe {
                                GetWriteWatch(
                                    WRITE_WATCH_FLAG_RESET,
                                    r_start as *const _,
                                    r_end - r_start,
                                    scratch.as_mut_ptr().cast(),
                                    &mut count,
                                    &mut gran,
                                );
                            }
                            sub_calls += 1;
                            sub_bytes += (r_end - r_start) as u64;
                            for &p in &scratch[..count] {
                                observed_pages.insert(p);
                            }
                        }
                        Mode::WholeRange => {
                            let is_clean = {
                                let st = ctx.whole.read().unwrap();
                                st.active.iter().any(|&(a, b)| a <= r_start && r_end <= b)
                            };
                            if is_clean {
                                sub_skipped += (r_end - r_start) as u64;
                                continue;
                            }
                            let mut count = (r_end - r_start) / KERNEL_PAGE;
                            let mut gran = 0u32;
                            unsafe {
                                GetWriteWatch(
                                    WRITE_WATCH_FLAG_RESET,
                                    r_start as *const _,
                                    r_end - r_start,
                                    scratch.as_mut_ptr().cast(),
                                    &mut count,
                                    &mut gran,
                                );
                            }
                            sub_calls += 1;
                            sub_bytes += (r_end - r_start) as u64;
                            for &p in &scratch[..count] {
                                observed_pages.insert(p);
                            }
                            // Exact-tuple whole-range record (reproduces v3003 bug!)
                            let key = (r_start, r_end);
                            let mut st = ctx.whole.write().unwrap();
                            if count > 0 {
                                st.quiet.remove(&key);
                            } else {
                                let wakes = st.wakes.get(&key).copied().unwrap_or(0);
                                if wakes < 4 {
                                    let n = st.quiet.entry(key).or_insert(0);
                                    *n += 1;
                                    if *n >= (QUIET_THRESHOLD << wakes) {
                                        *n = 0;
                                        st.active.push(key);
                                        let mut old = 0u32;
                                        unsafe { VirtualProtect(r_start as *const _, r_end - r_start, PAGE_READONLY, &mut old) };
                                        promotes_total += 1;
                                    }
                                }
                            }
                        }
                        Mode::ChunkedHole1M | Mode::ChunkedHole4M => {
                            let min_hole = if mode == Mode::ChunkedHole1M { 1 } else { 4 };
                            let (sub_ranges, skipped) = if ctx.chunk_active_flag.load(Ordering::Acquire) {
                                let st = ctx.chunks.read().unwrap();
                                subtract_cold_chunks(&st.active, r_start, r_end, min_hole)
                            } else {
                                (vec![(r_start, r_end)], 0)
                            };
                            sub_skipped += skipped as u64;

                            for (sa, sb) in sub_ranges {
                                let mut count = (sb - sa) / KERNEL_PAGE;
                                let mut gran = 0u32;
                                unsafe {
                                    GetWriteWatch(
                                        WRITE_WATCH_FLAG_RESET,
                                        sa as *const _,
                                        sb - sa,
                                        scratch.as_mut_ptr().cast(),
                                        &mut count,
                                        &mut gran,
                                    );
                                }
                                sub_calls += 1;
                                sub_bytes += (sb - sa) as u64;

                                // Track which full 1 MiB chunks strictly inside [sa, sb) were dirty
                                let c0 = sa.div_ceil(CHUNK);
                                let c1 = sb / CHUNK;
                                if c0 < c1 {
                                    for c in c0..c1 {
                                        let idx = c - (base >> 20);
                                        if idx < TOTAL_CHUNKS {
                                            dirty_chunk_seen[idx] = false;
                                        }
                                    }
                                }
                                for &p in &scratch[..count] {
                                    observed_pages.insert(p);
                                    let c = p >> 20;
                                    if c >= c0 && c < c1 {
                                        let idx = c - (base >> 20);
                                        if idx < TOTAL_CHUNKS {
                                            dirty_chunk_seen[idx] = true;
                                        }
                                    }
                                }

                                // Update per-1MiB quiet counts & collect promotion candidates
                                if c0 < c1 {
                                    let mut to_promote = Vec::new();
                                    {
                                        let mut st = ctx.chunks.write().unwrap();
                                        for c in c0..c1 {
                                            let idx = c - (base >> 20);
                                            if idx >= TOTAL_CHUNKS || st.active.contains(&c) {
                                                continue;
                                            }
                                            if dirty_chunk_seen[idx] {
                                                st.quiet.remove(&c);
                                            } else {
                                                let wakes = st.wakes.get(&c).copied().unwrap_or(0);
                                                if wakes < 4 {
                                                    let n = st.quiet.entry(c).or_insert(0);
                                                    *n += 1;
                                                    if *n >= (QUIET_THRESHOLD << wakes) {
                                                        *n = 0;
                                                        to_promote.push(c);
                                                    }
                                                }
                                            }
                                        }
                                    }
                                    // Promote cold 1 MiB chunks with ZERO-RACE post-VP GetWriteWatch(0) peek!
                                    for c in to_promote {
                                        let c_addr = c << 20;
                                        {
                                            let mut st = ctx.chunks.write().unwrap();
                                            st.active.insert(c);
                                            ctx.chunk_active_flag.store(true, Ordering::Release);
                                        }
                                        let mut old = 0u32;
                                        let ok = unsafe {
                                            VirtualProtect(c_addr as *const _, CHUNK, PAGE_READONLY, &mut old)
                                        } != 0;
                                        if !ok || old != PAGE_READWRITE {
                                            if ok {
                                                unsafe { VirtualProtect(c_addr as *const _, CHUNK, old, &mut old) };
                                            }
                                            let mut st = ctx.chunks.write().unwrap();
                                            st.active.remove(&c);
                                            ctx.chunk_active_flag.store(!st.active.is_empty(), Ordering::Release);
                                            continue;
                                        }
                                        // ZERO-RACE PEEK (flag=0, NO RESET): if a guest wrote between
                                        // GetWriteWatch(RESET) and VirtualProtect(RO), revert to RW so
                                        // the next GetWriteWatch(RESET) observes that write!
                                        let mut pcnt = peek_buf.len();
                                        let mut pgran = 0u32;
                                        let pfail = unsafe {
                                            GetWriteWatch(
                                                0,
                                                c_addr as *const _,
                                                CHUNK,
                                                peek_buf.as_mut_ptr().cast(),
                                                &mut pcnt,
                                                &mut pgran,
                                            )
                                        } != 0;
                                        if pfail || pcnt > 0 {
                                            unsafe { VirtualProtect(c_addr as *const _, CHUNK, PAGE_READWRITE, &mut old) };
                                            let mut st = ctx.chunks.write().unwrap();
                                            st.active.remove(&c);
                                            ctx.chunk_active_flag.store(!st.active.is_empty(), Ordering::Release);
                                            race_aborts_total += 1;
                                        } else {
                                            promotes_total += 1;
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                let dt = t0.elapsed().as_nanos() as u64;
                if measured {
                    total_ww_ns += dt;
                    total_ww_calls += sub_calls;
                    total_ww_bytes += sub_bytes;
                    total_skipped_bytes += sub_skipped;
                }

                // 4. Verify 100% of expected writes were observed (missed_writes == 0!)
                for &ep in &expected_pages {
                    if !observed_pages.contains(&ep) {
                        missed_writes += 1;
                    }
                }
            }
        }

        // Cleanup: restore RW before removing VEH and freeing
        {
            let mut old = 0u32;
            unsafe { VirtualProtect(base as *const _, TOTAL_BYTES, PAGE_READWRITE, &mut old) };
        }
        unsafe { RemoveVectoredExceptionHandler(veh) };
        ACTIVE_VEH.store(ptr::null_mut(), Ordering::Release);
        unsafe { VirtualFree(ptr_raw, 0, MEM_RELEASE) };

        let f = FRAMES as f64;
        Ok(Sim007Metrics {
            mode: mode.name().to_string(),
            ww_ms_per_frame: (total_ww_ns as f64 / 1e6) / f,
            ww_calls_per_frame: total_ww_calls as f64 / f,
            ww_mb_per_frame: (total_ww_bytes as f64 / (1024.0 * 1024.0)) / f,
            skipped_mb_per_frame: (total_skipped_bytes as f64 / (1024.0 * 1024.0)) / f,
            promotes_total,
            veh_wakes_total: ctx.veh_wakes.load(Ordering::Relaxed),
            race_aborts_total,
            missed_writes,
            pass: missed_writes == 0,
        })
    }

    pub fn run(_broken_only: bool, _fixed_only: bool, json_out: Option<&str>) -> Result<(), String> {
        println!("=== SIM-007: Floating ask_ahead Boundaries vs 1 MiB Chunked COLD_WW_RO (256 MiB, 16 subs/f) ===");
        let modes = [
            Mode::Baseline,
            Mode::WholeRange,
            Mode::ChunkedHole1M,
            Mode::ChunkedHole4M,
        ];
        let mut results = Vec::new();
        println!(
            "{:<22} | {:>8} | {:>7} | {:>8} | {:>8} | {:>8} | {:>5} | {:>6} | {:>4}",
            "MODE", "WW_MS/f", "CALLS/f", "SCAN_MB", "SKIP_MB", "PROMOTES", "WAKES", "MISSED", "PASS"
        );
        println!("{}", "-".repeat(98));
        for m in modes {
            let r = run_mode(m)?;
            println!(
                "{:<22} | {:>6.3}ms | {:>7.1} | {:>7.1}M | {:>7.1}M | {:>8} | {:>5} | {:>6} | {:>4}",
                r.mode,
                r.ww_ms_per_frame,
                r.ww_calls_per_frame,
                r.ww_mb_per_frame,
                r.skipped_mb_per_frame,
                r.promotes_total,
                r.veh_wakes_total,
                r.missed_writes,
                if r.pass { "PASS" } else { "FAIL" }
            );
            results.push(r);
        }
        let sp_base = results[0].ww_ms_per_frame / results[3].ww_ms_per_frame.max(1e-6);
        let sp_whole = results[1].ww_ms_per_frame / results[3].ww_ms_per_frame.max(1e-6);
        println!(
            "\nSIM-007 VERDICT: chunked_1m_hole4m speedup = {:.2}x vs baseline, {:.2}x vs broken_whole_range | missed_writes={}",
            sp_base, sp_whole, results[3].missed_writes
        );
        let report = Sim007Report {
            sim: "SIM-007: chunked_cold_ww_ro".to_string(),
            results,
            speedup_hole4m_vs_baseline: sp_base,
            speedup_hole4m_vs_whole_range: sp_whole,
        };
        if let Some(p) = json_out {
            let json = serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?;
            std::fs::write(p, json).map_err(|e| e.to_string())?;
            println!("Wrote JSON report to {p}");
        }
        Ok(())
    }
}

#[cfg(not(windows))]
pub mod run_sim {
    pub fn run(_broken_only: bool, _fixed_only: bool, _json_out: Option<&str>) -> Result<(), String> {
        Err("SIM-007 requires Windows (MEM_WRITE_WATCH + VEH)".into())
    }
}
