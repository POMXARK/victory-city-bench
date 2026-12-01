//! Real Windows `VirtualProtect` + `AddVectoredExceptionHandler` + `MEM_WRITE_WATCH`
//! guard engine supporting 5 selectable architectures for rapid 10-second A/B testing:
//!
//! 1. `global-mutex`    : Faithful replica of current single global `GUARDS` mutex + per-flush RO re-guard.
//! 2. `sharded`         : 64-shard `GUARDS` mutexes (by `block >> 4`) eliminating global mutex convoy.
//! 3. `coalesced-vp`    : Sharded `GUARDS` + contiguous-run `VirtualProtect(PAGE_READONLY)` coalescing.
//! 4. `frame-end-batch` : Sharded `GUARDS` + frame-end batched `VirtualProtect(RO)` + fast per-submit
//!                        SIMD/u64 dirty-page hash on open blocks (zero mid-frame VP churn, zero over-copy!).
//! 5. `beside-shadow`   : Dual-mapped `MapViewOfFile` RW alias (zero `VirtualProtect` faults ceiling probe).

use crate::profile::{BLOCK_SIZE, PAGE_SIZE};
use std::collections::HashMap;
use std::sync::atomic::{AtomicPtr, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, Once};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GuardMode {
    GlobalMutex,
    Sharded,
    PreFlushSingleVp,
    PrivateWriteWatch,
    CoalescedVp,
    FrameEndBatch,
    BesideShadow,
}

impl GuardMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            GuardMode::GlobalMutex => "global-mutex",
            GuardMode::Sharded => "sharded",
            GuardMode::PreFlushSingleVp => "pre-flush-vp",
            GuardMode::PrivateWriteWatch => "priv-write-watch",
            GuardMode::CoalescedVp => "coalesced-vp",
            GuardMode::FrameEndBatch => "frame-end-batch",
            GuardMode::BesideShadow => "beside-shadow",
        }
    }
}

/// Real OS-backed memory pool (`MEM_MAPPED` dual-view section or `MEM_PRIVATE | MEM_WRITE_WATCH`).
pub struct ManagedPool {
    pub name: &'static str,
    pub mapped_view: bool,
    pub size: usize,
    pub num_blocks: usize,
    pub guest_base: *mut u8,
    /// Optional second RW mapping of the exact same physical section (for `beside-shadow` and fast verification).
    pub beside_base: *mut u8,
    /// Host shadow copy buffer (CPU staging mirror).
    pub host_copy: Vec<u8>,
    /// Per-4KiB-page hash of the last copied bytes (used by `frame-end-batch` to avoid over-copying open blocks).
    pub page_hashes: Vec<AtomicU64>,
    #[cfg(windows)]
    mapping_handle: windows_sys::Win32::Foundation::HANDLE,
}

unsafe impl Send for ManagedPool {}
unsafe impl Sync for ManagedPool {}

impl ManagedPool {
    #[cfg(windows)]
    pub fn new(name: &'static str, size: usize, mapped_view: bool) -> Result<Self, String> {
        use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
        use windows_sys::Win32::System::Memory::*;

        let num_blocks = size / BLOCK_SIZE;
        let num_pages = size / PAGE_SIZE;
        let mut page_hashes = Vec::with_capacity(num_pages);
        for _ in 0..num_pages {
            page_hashes.push(AtomicU64::new(0));
        }

        if mapped_view {
            unsafe {
                let hi = ((size as u64) >> 32) as u32;
                let lo = (size as u64) as u32;
                let h = CreateFileMappingW(
                    INVALID_HANDLE_VALUE,
                    std::ptr::null(),
                    PAGE_READWRITE,
                    hi,
                    lo,
                    std::ptr::null(),
                );
                if h.is_null() {
                    return Err(format!("CreateFileMappingW failed for {name}"));
                }
                let guest = MapViewOfFile(h, FILE_MAP_ALL_ACCESS, 0, 0, size).Value as *mut u8;
                let beside = MapViewOfFile(h, FILE_MAP_ALL_ACCESS, 0, 0, size).Value as *mut u8;
                if guest.is_null() || beside.is_null() {
                    return Err(format!("MapViewOfFile failed for {name}"));
                }
                // Touch pages once so OS commits backing memory before benchmark timing starts.
                std::ptr::write_bytes(beside, 0, size);
                Ok(Self {
                    name,
                    mapped_view,
                    size,
                    num_blocks,
                    guest_base: guest,
                    beside_base: beside,
                    host_copy: vec![0u8; size],
                    page_hashes,
                    mapping_handle: h,
                })
            }
        } else {
            const MEM_WRITE_WATCH: u32 = 0x0020_0000;
            unsafe {
                let ptr = VirtualAlloc(
                    std::ptr::null(),
                    size,
                    MEM_RESERVE | MEM_COMMIT | MEM_WRITE_WATCH,
                    PAGE_READWRITE,
                ) as *mut u8;
                if ptr.is_null() {
                    return Err(format!("VirtualAlloc(MEM_WRITE_WATCH) failed for {name}"));
                }
                std::ptr::write_bytes(ptr, 0, size);
                ResetWriteWatch(ptr as *const _, size);
                Ok(Self {
                    name,
                    mapped_view,
                    size,
                    num_blocks,
                    guest_base: ptr,
                    beside_base: ptr,
                    host_copy: vec![0u8; size],
                    page_hashes,
                    mapping_handle: std::ptr::null_mut(),
                })
            }
        }
    }

    #[cfg(not(windows))]
    pub fn new(name: &'static str, size: usize, mapped_view: bool) -> Result<Self, String> {
        let num_blocks = size / BLOCK_SIZE;
        let num_pages = size / PAGE_SIZE;
        let mut page_hashes = Vec::with_capacity(num_pages);
        for _ in 0..num_pages {
            page_hashes.push(AtomicU64::new(0));
        }
        let mut backing = vec![0u8; size].into_boxed_slice();
        let ptr = backing.as_mut_ptr();
        std::mem::forget(backing);
        Ok(Self {
            name,
            mapped_view,
            size,
            num_blocks,
            guest_base: ptr,
            beside_base: ptr,
            host_copy: vec![0u8; size],
            page_hashes,
        })
    }

    #[inline]
    pub fn contains_guest(&self, addr: usize) -> Option<usize> {
        let base = self.guest_base as usize;
        if addr >= base && addr < base + self.size {
            Some((addr - base) / BLOCK_SIZE)
        } else {
            None
        }
    }
}

#[cfg(windows)]
impl Drop for ManagedPool {
    fn drop(&mut self) {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Memory::{UnmapViewOfFile, VirtualFree, MEM_RELEASE, MEMORY_MAPPED_VIEW_ADDRESS};
        unsafe {
            if self.mapped_view {
                if !self.guest_base.is_null() {
                    UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS { Value: self.guest_base as *mut _ });
                }
                if !self.beside_base.is_null() {
                    UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS { Value: self.beside_base as *mut _ });
                }
                if !self.mapping_handle.is_null() {
                    CloseHandle(self.mapping_handle);
                }
            } else if !self.guest_base.is_null() {
                VirtualFree(self.guest_base as *mut _, 0, MEM_RELEASE);
            }
        }
    }
}

#[derive(Default)]
pub struct GuardCounters {
    pub guard_vp_ns: AtomicU64,
    pub guard_vp_calls: AtomicU64,
    pub guard_lock_wait_ns: AtomicU64,
    pub fault_count: AtomicU64,
    pub fault_ns: AtomicU64,
    pub watch_ns: AtomicU64,
    pub move_ns: AtomicU64,
    pub copied_bytes: AtomicU64,
    pub hash_ns: AtomicU64,
    pub noop_skips: AtomicU64,
    pub dirty_blocks_copied: AtomicU64,
}

impl GuardCounters {
    pub fn reset(&self) {
        self.guard_vp_ns.store(0, Ordering::Relaxed);
        self.guard_vp_calls.store(0, Ordering::Relaxed);
        self.guard_lock_wait_ns.store(0, Ordering::Relaxed);
        self.fault_count.store(0, Ordering::Relaxed);
        self.fault_ns.store(0, Ordering::Relaxed);
        self.watch_ns.store(0, Ordering::Relaxed);
        self.move_ns.store(0, Ordering::Relaxed);
        self.copied_bytes.store(0, Ordering::Relaxed);
        self.hash_ns.store(0, Ordering::Relaxed);
        self.noop_skips.store(0, Ordering::Relaxed);
        self.dirty_blocks_copied.store(0, Ordering::Relaxed);
    }
}

const NUM_SHARDS: usize = 64;

struct ShardState {
    opened_at: HashMap<usize, Instant>,
    pending_unguard: Vec<usize>,
}

impl ShardState {
    fn new() -> Self {
        Self {
            opened_at: HashMap::with_capacity(256),
            pending_unguard: Vec::with_capacity(256),
        }
    }
}

/// Active guard engine registered with Windows VEH.
pub struct GuardEngine {
    pub mode: GuardMode,
    pub rest: Duration,
    pub hot: Duration,
    /// Flat block table across all mapped pools: `(pool_idx, local_block_idx, guest_addr)`.
    pub total_blocks: usize,
    pub block_addrs: Vec<usize>,
    pub pool_ranges: Vec<(usize, usize, usize)>, // (guest_start, guest_end, global_block_offset)
    /// Per-block atomic flags:
    /// bit 0: PROTECTED (currently PAGE_READONLY)
    /// bit 1: DIRTY (opened by write fault since last copy)
    /// bit 2: OPEN_THIS_FRAME (currently RW in frame-end-batch mode)
    pub flags: Vec<AtomicUsize>,
    /// Global mutex (used in `GlobalMutex` mode)
    global_lock: Mutex<ShardState>,
    /// 64 sharded mutexes (used in `Sharded`, `CoalescedVp`, `FrameEndBatch`)
    shards: Vec<Mutex<ShardState>>,
    pub counters: GuardCounters,
}

const FLAG_PROTECTED: usize = 1;
const FLAG_DIRTY: usize = 2;
const FLAG_OPEN_FRAME: usize = 4;

static ACTIVE_ENGINE: AtomicPtr<GuardEngine> = AtomicPtr::new(std::ptr::null_mut());
static VEH_INSTALLED: Once = Once::new();

#[cfg(windows)]
unsafe extern "system" fn veh_handler(
    info: *mut windows_sys::Win32::System::Diagnostics::Debug::EXCEPTION_POINTERS,
) -> i32 {
    use windows_sys::Win32::Foundation::EXCEPTION_ACCESS_VIOLATION;
    use windows_sys::Win32::System::Memory::{VirtualProtect, PAGE_READWRITE};

    const EXCEPTION_CONTINUE_EXECUTION: i32 = -1;
    const EXCEPTION_CONTINUE_SEARCH: i32 = 0;

    let engine_ptr = ACTIVE_ENGINE.load(Ordering::Acquire);
    if engine_ptr.is_null() || info.is_null() {
        return EXCEPTION_CONTINUE_SEARCH;
    }
    let rec = (*info).ExceptionRecord;
    if rec.is_null()
        || (*rec).ExceptionCode != EXCEPTION_ACCESS_VIOLATION
        || (*rec).NumberParameters < 2
        || (*rec).ExceptionInformation[0] != 1
    {
        return EXCEPTION_CONTINUE_SEARCH;
    }
    let fault_addr = (*rec).ExceptionInformation[1];
    let engine = &*engine_ptr;
    let Some(gblock) = engine.find_block(fault_addr) else {
        return EXCEPTION_CONTINUE_SEARCH;
    };

    let t0 = Instant::now();
    let block_base = engine.block_addrs[gblock];
    // Fast unlocked VirtualProtect(PAGE_READWRITE), matching VICTORY_FAULT_UNLOCKED=1
    let mut old = 0u32;
    let ok = VirtualProtect(block_base as *const _, BLOCK_SIZE, PAGE_READWRITE, &mut old) != 0;
    if !ok {
        return EXCEPTION_CONTINUE_SEARCH;
    }
    let prev = engine.flags[gblock].fetch_and(!FLAG_PROTECTED, Ordering::SeqCst);
    engine.flags[gblock].fetch_or(FLAG_DIRTY | FLAG_OPEN_FRAME, Ordering::SeqCst);

    if prev & FLAG_PROTECTED != 0 {
        let now = Instant::now();
        match engine.mode {
            GuardMode::GlobalMutex => {
                let tw = Instant::now();
                let mut g = engine.global_lock.lock().unwrap();
                engine.counters.guard_lock_wait_ns.fetch_add(tw.elapsed().as_nanos() as u64, Ordering::Relaxed);
                g.opened_at.insert(gblock, now);
            }
            GuardMode::Sharded | GuardMode::PreFlushSingleVp | GuardMode::CoalescedVp | GuardMode::FrameEndBatch => {
                let shard = engine.shard_for(gblock);
                let tw = Instant::now();
                let mut g = engine.shards[shard].lock().unwrap();
                engine.counters.guard_lock_wait_ns.fetch_add(tw.elapsed().as_nanos() as u64, Ordering::Relaxed);
                g.opened_at.insert(gblock, now);
                g.pending_unguard.push(gblock);
            }
            GuardMode::BesideShadow | GuardMode::PrivateWriteWatch => {}
        }
        engine.counters.fault_count.fetch_add(1, Ordering::Relaxed);
        engine.counters.fault_ns.fetch_add(t0.elapsed().as_nanos() as u64, Ordering::Relaxed);
    }
    EXCEPTION_CONTINUE_EXECUTION
}

impl GuardEngine {
    pub fn new(mode: GuardMode, pools: &[ManagedPool], rest_us: u64, hot_ms: u64) -> Box<Self> {
        let mut block_addrs = Vec::new();
        let mut pool_ranges = Vec::new();
        for p in pools {
            if !p.mapped_view && mode != GuardMode::PrivateWriteWatch {
                continue;
            }
            let base = p.guest_base as usize;
            let offset = block_addrs.len();
            for b in 0..p.num_blocks {
                block_addrs.push(base + b * BLOCK_SIZE);
            }
            pool_ranges.push((base, base + p.size, offset));
        }
        let total_blocks = block_addrs.len();
        let mut flags = Vec::with_capacity(total_blocks);
        for _ in 0..total_blocks {
            flags.push(AtomicUsize::new(0));
        }
        let mut shards = Vec::with_capacity(NUM_SHARDS);
        for _ in 0..NUM_SHARDS {
            shards.push(Mutex::new(ShardState::new()));
        }

        #[cfg(windows)]
        VEH_INSTALLED.call_once(|| unsafe {
            windows_sys::Win32::System::Diagnostics::Debug::AddVectoredExceptionHandler(1, Some(veh_handler));
        });

        Box::new(Self {
            mode,
            rest: Duration::from_micros(rest_us),
            hot: Duration::from_millis(hot_ms),
            total_blocks,
            block_addrs,
            pool_ranges,
            flags,
            global_lock: Mutex::new(ShardState::new()),
            shards,
            counters: GuardCounters::default(),
        })
    }

    pub fn activate(&self) {
        ACTIVE_ENGINE.store(self as *const Self as *mut Self, Ordering::Release);
    }

    pub fn deactivate(&self) {
        ACTIVE_ENGINE.store(std::ptr::null_mut(), Ordering::Release);
    }

    #[inline]
    pub fn shard_for(&self, gblock: usize) -> usize {
        (gblock >> 4) & (NUM_SHARDS - 1)
    }

    #[inline]
    pub fn find_block(&self, addr: usize) -> Option<usize> {
        for &(start, end, offset) in &self.pool_ranges {
            if addr >= start && addr < end {
                return Some(offset + (addr - start) / BLOCK_SIZE);
            }
        }
        None
    }

    /// Initial bulk `PAGE_READONLY` protection of all mapped blocks (except `BesideShadow`).
    pub fn protect_all_initial(&self) {
        if matches!(self.mode, GuardMode::BesideShadow | GuardMode::PrivateWriteWatch) {
            return;
        }
        #[cfg(windows)]
        unsafe {
            use windows_sys::Win32::System::Memory::{VirtualProtect, PAGE_READONLY};
            for &(start, end, offset) in &self.pool_ranges {
                let mut old = 0u32;
                let ok = VirtualProtect(start as *const _, end - start, PAGE_READONLY, &mut old) != 0;
                assert!(ok, "Initial VirtualProtect(RO) failed");
                let count = (end - start) / BLOCK_SIZE;
                for b in offset..offset + count {
                    self.flags[b].store(FLAG_PROTECTED, Ordering::SeqCst);
                }
            }
        }
    }

    /// Restores all mapped blocks to `PAGE_READWRITE` on teardown.
    pub fn unprotect_all(&self) {
        #[cfg(windows)]
        unsafe {
            use windows_sys::Win32::System::Memory::{VirtualProtect, PAGE_READWRITE};
            for &(start, end, offset) in &self.pool_ranges {
                let mut old = 0u32;
                let _ = VirtualProtect(start as *const _, end - start, PAGE_READWRITE, &mut old);
                let count = (end - start) / BLOCK_SIZE;
                for b in offset..offset + count {
                    self.flags[b].store(0, Ordering::SeqCst);
                }
            }
        }
    }

    /// Checks whether block `gblock` needs refreshing on this flush, copies changed bytes into
    /// `pool.host_copy`, and re-guards according to the active `GuardMode`.
    pub fn refresh_block(&self, pool: &ManagedPool, local_b: usize, gblock: usize, dst_ptr: *mut u8) -> usize {
        let f = self.flags[gblock].load(Ordering::Acquire);
        let src = unsafe { pool.beside_base.add(local_b * BLOCK_SIZE) };
        let dst = unsafe { dst_ptr.add(local_b * BLOCK_SIZE) };

        match self.mode {
            GuardMode::GlobalMutex => {
                if (f & FLAG_PROTECTED) != 0 && (f & FLAG_DIRTY) == 0 {
                    self.counters.noop_skips.fetch_add(1, Ordering::Relaxed);
                    return 0;
                }
                let t_move = Instant::now();
                unsafe { std::ptr::copy_nonoverlapping(src, dst, BLOCK_SIZE) };
                self.counters.move_ns.fetch_add(t_move.elapsed().as_nanos() as u64, Ordering::Relaxed);
                self.counters.copied_bytes.fetch_add(BLOCK_SIZE as u64, Ordering::Relaxed);
                self.counters.dirty_blocks_copied.fetch_add(1, Ordering::Relaxed);

                // Re-guard under single global GUARDS mutex (exact replica of current watch.rs!)
                let tw = Instant::now();
                let mut g = self.global_lock.lock().unwrap();
                self.counters.guard_lock_wait_ns.fetch_add(tw.elapsed().as_nanos() as u64, Ordering::Relaxed);
                let rests = g.opened_at.get(&gblock).is_some_and(|at| at.elapsed() < self.rest.max(self.hot));
                if !rests {
                    self.protect_one(gblock);
                    self.flags[gblock].store(FLAG_PROTECTED, Ordering::SeqCst);
                    g.opened_at.remove(&gblock);
                } else {
                    self.flags[gblock].fetch_or(FLAG_DIRTY, Ordering::Relaxed);
                }
                BLOCK_SIZE
            }
            GuardMode::Sharded => {
                if (f & FLAG_PROTECTED) != 0 && (f & FLAG_DIRTY) == 0 {
                    self.counters.noop_skips.fetch_add(1, Ordering::Relaxed);
                    return 0;
                }
                let t_move = Instant::now();
                unsafe { std::ptr::copy_nonoverlapping(src, dst, BLOCK_SIZE) };
                self.counters.move_ns.fetch_add(t_move.elapsed().as_nanos() as u64, Ordering::Relaxed);
                self.counters.copied_bytes.fetch_add(BLOCK_SIZE as u64, Ordering::Relaxed);
                self.counters.dirty_blocks_copied.fetch_add(1, Ordering::Relaxed);

                let shard = self.shard_for(gblock);
                let tw = Instant::now();
                let mut g = self.shards[shard].lock().unwrap();
                self.counters.guard_lock_wait_ns.fetch_add(tw.elapsed().as_nanos() as u64, Ordering::Relaxed);
                let rests = g.opened_at.get(&gblock).is_some_and(|at| at.elapsed() < self.rest.max(self.hot));
                if !rests {
                    self.protect_one(gblock);
                    self.flags[gblock].store(FLAG_PROTECTED, Ordering::SeqCst);
                    g.opened_at.remove(&gblock);
                }
                BLOCK_SIZE
            }
            GuardMode::PreFlushSingleVp => {
                // `pre_flush_protect()` already serialized VirtualProtect(PAGE_READONLY)
                // on the submitting thread BEFORE waking the 6 refresh workers, and set
                // FLAG_OPEN_FRAME on blocks needing copy. Workers do pure lock-free memcpy!
                if (f & FLAG_OPEN_FRAME) == 0 {
                    self.counters.noop_skips.fetch_add(1, Ordering::Relaxed);
                    return 0;
                }
                let t_move = Instant::now();
                unsafe { std::ptr::copy_nonoverlapping(src, dst, BLOCK_SIZE) };
                self.counters.move_ns.fetch_add(t_move.elapsed().as_nanos() as u64, Ordering::Relaxed);
                self.counters.copied_bytes.fetch_add(BLOCK_SIZE as u64, Ordering::Relaxed);
                self.counters.dirty_blocks_copied.fetch_add(1, Ordering::Relaxed);
                self.flags[gblock].fetch_and(!FLAG_OPEN_FRAME, Ordering::Release);
                BLOCK_SIZE
            }
            GuardMode::PrivateWriteWatch => {
                // Handled in bulk via `query_write_watch_and_mark()` per submit!
                if (f & FLAG_OPEN_FRAME) == 0 {
                    self.counters.noop_skips.fetch_add(1, Ordering::Relaxed);
                    return 0;
                }
                let t_move = Instant::now();
                unsafe { std::ptr::copy_nonoverlapping(src, dst, BLOCK_SIZE) };
                self.counters.move_ns.fetch_add(t_move.elapsed().as_nanos() as u64, Ordering::Relaxed);
                self.counters.copied_bytes.fetch_add(BLOCK_SIZE as u64, Ordering::Relaxed);
                self.counters.dirty_blocks_copied.fetch_add(1, Ordering::Relaxed);
                self.flags[gblock].fetch_and(!FLAG_OPEN_FRAME, Ordering::Release);
                BLOCK_SIZE
            }
            GuardMode::CoalescedVp => {
                if (f & FLAG_PROTECTED) != 0 && (f & FLAG_DIRTY) == 0 {
                    self.counters.noop_skips.fetch_add(1, Ordering::Relaxed);
                    return 0;
                }
                let t_move = Instant::now();
                unsafe { std::ptr::copy_nonoverlapping(src, dst, BLOCK_SIZE) };
                self.counters.move_ns.fetch_add(t_move.elapsed().as_nanos() as u64, Ordering::Relaxed);
                self.counters.copied_bytes.fetch_add(BLOCK_SIZE as u64, Ordering::Relaxed);
                self.counters.dirty_blocks_copied.fetch_add(1, Ordering::Relaxed);
                self.flags[gblock].fetch_and(!FLAG_DIRTY, Ordering::Release);
                // Re-guarding is deferred to end-of-flush coalesced contiguous VirtualProtect runs!
                BLOCK_SIZE
            }
            GuardMode::FrameEndBatch => {
                if (f & FLAG_PROTECTED) != 0 && (f & FLAG_OPEN_FRAME) == 0 {
                    self.counters.noop_skips.fetch_add(1, Ordering::Relaxed);
                    return 0;
                }
                // Block was faulted open earlier this frame: stay RW until Frame End,
                // and use vectorized memcmp (`p_src != p_dst`) per 4 KiB page to copy
                // ONLY pages that actually changed since the previous submit (zero hash
                // collisions, ~25+ GB/s AVX2 compare!).
                let t_h = Instant::now();
                let mut copied = 0usize;
                for p in 0..(BLOCK_SIZE / PAGE_SIZE) {
                    let off = p * PAGE_SIZE;
                    let p_src = unsafe { std::slice::from_raw_parts(src.add(off), PAGE_SIZE) };
                    let p_dst = unsafe { std::slice::from_raw_parts_mut(dst.add(off), PAGE_SIZE) };
                    if p_src != p_dst {
                        let t_m = Instant::now();
                        p_dst.copy_from_slice(p_src);
                        self.counters.move_ns.fetch_add(t_m.elapsed().as_nanos() as u64, Ordering::Relaxed);
                        copied += PAGE_SIZE;
                    }
                }
                self.counters.hash_ns.fetch_add(t_h.elapsed().as_nanos() as u64, Ordering::Relaxed);
                if copied > 0 {
                    self.counters.copied_bytes.fetch_add(copied as u64, Ordering::Relaxed);
                    self.counters.dirty_blocks_copied.fetch_add(1, Ordering::Relaxed);
                } else {
                    self.counters.noop_skips.fetch_add(1, Ordering::Relaxed);
                }
                copied
            }
            GuardMode::BesideShadow => {
                // Zero-fault ceiling probe: vectorized memcmp (`p_src != p_dst`) per 4 KiB page!
                let t_h = Instant::now();
                let mut copied = 0usize;
                for p in 0..(BLOCK_SIZE / PAGE_SIZE) {
                    let off = p * PAGE_SIZE;
                    let p_src = unsafe { std::slice::from_raw_parts(src.add(off), PAGE_SIZE) };
                    let p_dst = unsafe { std::slice::from_raw_parts_mut(dst.add(off), PAGE_SIZE) };
                    if p_src != p_dst {
                        let t_m = Instant::now();
                        p_dst.copy_from_slice(p_src);
                        self.counters.move_ns.fetch_add(t_m.elapsed().as_nanos() as u64, Ordering::Relaxed);
                        copied += PAGE_SIZE;
                    }
                }
                self.counters.hash_ns.fetch_add(t_h.elapsed().as_nanos() as u64, Ordering::Relaxed);
                if copied > 0 {
                    self.counters.copied_bytes.fetch_add(copied as u64, Ordering::Relaxed);
                    self.counters.dirty_blocks_copied.fetch_add(1, Ordering::Relaxed);
                } else {
                    self.counters.noop_skips.fetch_add(1, Ordering::Relaxed);
                }
                copied
            }
        }
    }

    /// Pre-flush single-threaded VirtualProtect(PAGE_READONLY) pass (`PreFlushSingleVp`):
    /// 1) Collects every dirty block in `flush_list` (zero lock contention across workers!),
    /// 2) Calls `VirtualProtect(PAGE_READONLY)` serially (zero Windows kernel VAD lock contention!),
    /// 3) Marks `FLAG_PROTECTED | FLAG_OPEN_FRAME` BEFORE workers run pure lock-free `memcpy`.
    /// Soundness: any guest write after step (2) faults immediately and re-sets `FLAG_DIRTY` for next flush!
    pub fn pre_flush_protect(&self, flush_list: &[(usize, usize, usize)]) {
        if self.mode != GuardMode::PreFlushSingleVp {
            return;
        }
        let mut dirty: Vec<usize> = Vec::with_capacity(128);
        for &(_, _, gblock) in flush_list {
            let f = self.flags[gblock].load(Ordering::Acquire);
            if (f & FLAG_DIRTY) != 0 || (f & FLAG_PROTECTED) == 0 {
                dirty.push(gblock);
            }
        }
        if dirty.is_empty() {
            return;
        }
        dirty.sort_unstable();
        dirty.dedup();
        let mut to_protect: Vec<usize> = Vec::with_capacity(dirty.len());
        for &b in &dirty {
            // Check per-shard rest timer (zero global lock!)
            let shard = self.shard_for(b);
            let mut g = self.shards[shard].lock().unwrap();
            let rests = g.opened_at.get(&b).is_some_and(|at| at.elapsed() < self.rest.max(self.hot));
            if rests {
                // Keep RW while resting, still copy this flush!
                self.flags[b].fetch_or(FLAG_OPEN_FRAME, Ordering::Release);
            } else {
                g.opened_at.remove(&b);
                to_protect.push(b);
            }
        }
        // Coalesce contiguous runs and call VirtualProtect(RO) on ONE thread -> 0 VAD lock contention!
        let mut i = 0;
        while i < to_protect.len() {
            let start_b = to_protect[i];
            let start_addr = self.block_addrs[start_b];
            let mut end_i = i + 1;
            while end_i < to_protect.len()
                && self.block_addrs[to_protect[end_i]] == start_addr + (end_i - i) * BLOCK_SIZE
            {
                end_i += 1;
            }
            self.protect_run(start_addr, end_i - i);
            for &b in &to_protect[i..end_i] {
                // Protected BEFORE copy, dirty cleared, copy scheduled via FLAG_OPEN_FRAME!
                self.flags[b].store(FLAG_PROTECTED | FLAG_OPEN_FRAME, Ordering::SeqCst);
            }
            i = end_i;
        }
    }

    /// Queries Windows hardware `GetWriteWatch(WRITE_WATCH_FLAG_RESET)` across all pools
    /// in `PrivateWriteWatch` mode (ZERO VirtualProtect, ZERO VEH faults, ZERO GUARDS lock!).
    pub fn query_write_watch_and_mark(&self, pools: &[ManagedPool]) {
        if self.mode != GuardMode::PrivateWriteWatch {
            return;
        }
        #[cfg(windows)]
        {
            use windows_sys::Win32::System::Memory::GetWriteWatch;
            const WRITE_WATCH_FLAG_RESET: u32 = 1;
            let t0 = Instant::now();
            let mut addrs: Vec<*mut std::ffi::c_void> = vec![std::ptr::null_mut(); 16384];
            let mut g_off = 0usize;
            for p in pools {
                let mut count = addrs.len();
                let mut gran = 0u32;
                let rc = unsafe {
                    GetWriteWatch(
                        WRITE_WATCH_FLAG_RESET,
                        p.guest_base as *const _,
                        p.size,
                        addrs.as_mut_ptr(),
                        &mut count,
                        &mut gran,
                    )
                };
                if rc == 0 {
                    let base = p.guest_base as usize;
                    for &ptr in &addrs[..count] {
                        let local_b = (ptr as usize - base) / BLOCK_SIZE;
                        if local_b < p.num_blocks {
                            self.flags[g_off + local_b].fetch_or(FLAG_OPEN_FRAME, Ordering::Release);
                        }
                    }
                }
                g_off += p.num_blocks;
            }
            self.counters.watch_ns.fetch_add(t0.elapsed().as_nanos() as u64, Ordering::Relaxed);
            self.counters.guard_vp_calls.fetch_add(pools.len() as u64, Ordering::Relaxed);
        }
        #[cfg(not(windows))]
        let _ = pools;
    }

    /// Coalesced re-guard called at end-of-flush (`CoalescedVp`) or end-of-frame (`FrameEndBatch`).
    pub fn batch_reguard(&self, force_all: bool) {
        if !matches!(self.mode, GuardMode::CoalescedVp | GuardMode::FrameEndBatch) {
            return;
        }
        let mut to_guard: Vec<usize> = Vec::with_capacity(1024);
        for shard in &self.shards {
            let tw = Instant::now();
            let mut g = shard.lock().unwrap();
            self.counters.guard_lock_wait_ns.fetch_add(tw.elapsed().as_nanos() as u64, Ordering::Relaxed);
            let ShardState { opened_at, pending_unguard } = &mut *g;
            if pending_unguard.is_empty() {
                continue;
            }
            let mut keep = Vec::new();
            for b in pending_unguard.drain(..) {
                let rests = !force_all && opened_at.get(&b).is_some_and(|at| at.elapsed() < self.rest);
                if rests {
                    keep.push(b);
                } else {
                    opened_at.remove(&b);
                    to_guard.push(b);
                }
            }
            *pending_unguard = keep;
        }
        if to_guard.is_empty() {
            return;
        }
        to_guard.sort_unstable();
        to_guard.dedup();
        // Coalesce contiguous virtual address runs into a single VirtualProtect call!
        let mut i = 0;
        while i < to_guard.len() {
            let start_b = to_guard[i];
            let start_addr = self.block_addrs[start_b];
            let mut end_i = i + 1;
            while end_i < to_guard.len()
                && self.block_addrs[to_guard[end_i]] == start_addr + (end_i - i) * BLOCK_SIZE
            {
                end_i += 1;
            }
            let run_blocks = end_i - i;
            self.protect_run(start_addr, run_blocks);
            for &b in &to_guard[i..end_i] {
                self.flags[b].store(FLAG_PROTECTED, Ordering::SeqCst);
            }
            i = end_i;
        }
    }

    #[inline]
    fn protect_one(&self, gblock: usize) {
        self.protect_run(self.block_addrs[gblock], 1);
    }

    #[inline]
    fn protect_run(&self, addr: usize, blocks: usize) {
        let t0 = Instant::now();
        #[cfg(windows)]
        unsafe {
            use windows_sys::Win32::System::Memory::{VirtualProtect, PAGE_READONLY};
            let mut old = 0u32;
            let _ = VirtualProtect(addr as *const _, blocks * BLOCK_SIZE, PAGE_READONLY, &mut old);
        }
        #[cfg(not(windows))]
        let _ = (addr, blocks);
        self.counters.guard_vp_ns.fetch_add(t0.elapsed().as_nanos() as u64, Ordering::Relaxed);
        self.counters.guard_vp_calls.fetch_add(1, Ordering::Relaxed);
    }
}

/// Ultra-fast 64-bit FNV/WY-style stride hash over 4 KiB page (~0.15 us per 4 KiB page!).
#[inline]
pub fn fast_page_hash(page: &[u8]) -> u64 {
    let mut h1 = 0x9e37_79b9_7f4a_7c15u64;
    let mut h2 = 0xbf58_476d_1ce4_e5b9u64;
    let chunks = page.chunks_exact(16);
    for c in chunks {
        let a = u64::from_le_bytes(c[0..8].try_into().unwrap());
        let b = u64::from_le_bytes(c[8..16].try_into().unwrap());
        h1 = (h1 ^ a).wrapping_mul(0x94d0_49bb_1331_11ebu64);
        h2 = (h2 ^ b).wrapping_mul(0x2545_f491_4f6c_dd1du64);
    }
    h1 ^ h2.rotate_left(27)
}
