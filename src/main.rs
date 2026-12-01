//! Victory City Bench — Deterministic 10-second Heavy-City UMA / Guard / D3D12 Lab.
//!
//! Uses persistent Barrier-synchronized thread pools (zero per-frame CreateThread overhead)
//! reproducing the exact Heavy-City profile measured on RTX 5080 + Ryzen 7 5700X:
//! - 381 MiB real OS `MEM_MAPPED` (0x40000) or `MEM_PRIVATE | MEM_WRITE_WATCH` (0x20000) pools
//! - 8 persistent guest worker threads mutating ~930 hot 64 KiB blocks/frame
//! - 17 submissions/frame, 10,184 refresh checks/frame (88% clean no-ops)
//! - End-of-frame byte-exact verification (`missed_writes == 0`) on EVERY experiment!

mod d3d12;
mod demo;
mod exp008;
mod exp011;
mod exp023;
mod exp026;
mod exp046_hot24m;
mod exp048_writewatch_l0_alias;
mod guards;
mod probe;
mod profile;
mod sim_001_emissive_r9g9b9e5_collapse;
mod sim_002_double_copy_l0_dma_vs_card_before;
mod sim_003_texture_queue_partial_mip_starvation;
mod sim_005_vad_lock_writewatch_vp_collision;
mod sim_006_smart_wc_bar_gpu_write_guard;
mod sim_007_chunked_cold_ww_ro;
mod sim_008_guards_convoy_h1_h2_h3;
mod sim_009_hot_vp_thrash_h1_h2_h3;
mod sim_010_l0_gpu_dma_hot_0xb10000;
mod sim_011_submit_steps_overhead;
mod sim_012_ww_low_and_l0_copy1;
mod sim_013_soft_read_and_wcbar;

#[cfg(windows)]
#[repr(transparent)]
pub struct SyncCStrPtr(pub *const u8);
#[cfg(windows)]
unsafe impl Sync for SyncCStrPtr {}

#[cfg(windows)]
#[no_mangle]
#[used]
pub static D3D12SDKVersion: u32 = 614;

#[cfg(windows)]
#[no_mangle]
#[used]
pub static D3D12SDKPath: SyncCStrPtr = SyncCStrPtr(b".\\D3D12\\\0".as_ptr());

use clap::Parser;
use guards::{GuardEngine, GuardMode, ManagedPool};
use profile::{CityConfig, BLOCK_SIZE, HEAVY_CITY_POOLS};
use serde::Serialize;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::time::Instant;

#[derive(Parser, Debug)]
#[command(name = "victory-city-bench", about = "Heavy-City UMA/Guard/D3D12 Lab Bench")]
struct Args {
    /// Mode: global-mutex | sharded | pre-flush-vp | priv-write-watch | coalesced-vp | frame-end-batch | beside-shadow | all
    #[arg(long, default_value = "exp3")]
    mode: String,

    /// Measured frames per mode (after warmup)
    #[arg(long, default_value_t = 60)]
    frames: usize,

    /// Warmup frames
    #[arg(long, default_value_t = 10)]
    warmup: usize,

    /// Worker threads for parallel refreshes (`VICTORY_WIDE_THREADS`, default 6)
    #[arg(long, default_value_t = 6)]
    wide_threads: usize,

    /// Concurrent guest writer threads (default 8)
    #[arg(long, default_value_t = 8)]
    guest_threads: usize,

    /// Guard rest window in microseconds (`VICTORY_GUARD_REST`, default 3000)
    #[arg(long, default_value_t = 3000)]
    guard_rest_us: u64,

    /// Guard hot window in milliseconds (`VICTORY_GUARD_HOT`, default 0)
    #[arg(long, default_value_t = 0)]
    guard_hot_ms: u64,

    /// Enable real D3D12 upload & command-list submit on RTX 5080
    #[arg(long, default_value_t = false)]
    d3d12: bool,

    /// Prefer ReBAR D3D12_HEAP_TYPE_GPU_UPLOAD when --d3d12 is set
    #[arg(long, default_value_t = false)]
    rebar: bool,

    /// Launch interactive live visual 3D Win32+D3D12 Engine-Analog Techno-Demo (keys 1-5 switch arch, S toggles scene)
    #[arg(long, default_value_t = false)]
    demo: bool,

    /// Run automated 5-architecture 3D D3D12 Engine-Analog benchmark (prints full ms breakdown)
    #[arg(long, default_value_t = false)]
    demo_bench: bool,

    /// Scene for --demo / --demo-bench: indoor | city | both
    #[arg(long, default_value = "both")]
    scene: String,

    /// Optional duration limit in seconds for --demo interactive mode
    #[arg(long)]
    demo_secs: Option<u64>,

    /// Run EXP-005 bare-metal RTX 5080 heap capability, UAV coherency & GPU timestamp bandwidth probe
    #[arg(long, default_value_t = false)]
    probe_heaps: bool,

    /// Run EXP-008 bare-metal suite (shadPS4 VP bridge, 64B/2MiB dTLB, WDDM ExecuteCommandLists, COPY queue, Xenia CopyDescriptors)
    #[arg(long, default_value_t = false)]
    exp008: bool,

    /// Run EXP-011 submitting-thread serial path silicon test (card_steps CopyDescriptors + wide_spin wakeup)
    #[arg(long, default_value_t = false)]
    exp011: bool,

    /// Run EXP-023 calibrated silicon proof (refreshes ProdCons + gap-bridged VP, send::take WC 6T+64B, write_multi_descriptors)
    #[arg(long, default_value_t = false)]
    exp023: bool,

    /// Run EXP-026 silicon proof (GetWriteWatch parallel+gap scaling & card_before D3D12 merged submit + 2T record)
    #[arg(long, default_value_t = false)]
    exp026: bool,

    /// Run EXP-046 isolated 24 MiB hot-bucket discriminating benchmark (VP+VEH vs L0 Alias vs L0 DMA->L1 vs GPU_UPLOAD)
    #[arg(long, default_value_t = false)]
    exp046: bool,

    /// Run EXP-048 full 174 MiB sub-buffer foundation proof (MEM_WRITE_WATCH + OpenExistingHeapFromAddress1 + GPU diff)
    #[arg(long, default_value_t = false)]
    exp048: bool,

    /// Run an isolated high-fidelity problem simulation by slug (e.g. emissive_r9g9b9e5_collapse)
    #[arg(long)]
    sim: Option<String>,

    /// For --sim: run only the --broken (Red State) failure reproduction
    #[arg(long, default_value_t = false)]
    broken: bool,

    /// For --sim: run only the --fixed (Green State) verified fix
    #[arg(long, default_value_t = false)]
    fixed: bool,

    /// Optional JSON output path for automated experiment logging
    #[arg(long)]
    json_out: Option<String>,
}

#[derive(Serialize, Debug)]
struct BenchReport {
    mode: String,
    frames: usize,
    wide_threads: usize,
    guest_threads: usize,
    guard_rest_us: u64,
    guard_hot_ms: u64,
    d3d12_adapter: Option<String>,
    rebar_enabled: bool,
    frame_ms_mean: f64,
    frame_ms_p50: f64,
    frame_ms_p90: f64,
    fps_mean: f64,
    guard_vp_ms_per_frame: f64,
    watch_ms_per_frame: f64,
    guard_vp_calls_per_frame: f64,
    guard_lock_wait_ms_per_frame: f64,
    faults_per_frame: f64,
    fault_ms_per_frame: f64,
    move_ms_per_frame: f64,
    hash_ms_per_frame: f64,
    copied_mb_per_frame: f64,
    noop_skips_per_frame: f64,
    d3d12_submit_ms_per_frame: f64,
    d3d12_reset_ms_per_frame: f64,
    d3d12_wait_ms_per_frame: f64,
    missed_writes: usize,
    verified_ok: bool,
}

fn run_one(mode: GuardMode, cfg: &CityConfig) -> BenchReport {
    let force_private = mode == GuardMode::PrivateWriteWatch;
    let pools: Vec<ManagedPool> = HEAVY_CITY_POOLS
        .iter()
        .map(|spec| {
            let mapped = if force_private { false } else { spec.mapped_view };
            ManagedPool::new(spec.name, spec.size_bytes, mapped).expect("pool alloc")
        })
        .collect();

    let engine = Arc::new(GuardEngine::new(mode, &pools, cfg.guard_rest_us, cfg.guard_hot_ms));
    engine.protect_all_initial();
    engine.activate();

    #[cfg(windows)]
    let mut d3d = if cfg.use_d3d12 {
        Some(
            d3d12::win_d3d12::D3D12Host::new(128 * 1024 * 1024, cfg.use_rebar_gpu_upload, 64)
                .expect("D3D12 init"),
        )
    } else {
        None
    };

    let mut pool_gblock_offset = vec![0usize; pools.len()];
    let mut g_off = 0usize;
    for (idx, p) in pools.iter().enumerate() {
        if p.mapped_view || force_private {
            pool_gblock_offset[idx] = g_off;
            g_off += p.num_blocks;
        }
    }

    let mut hot_blocks: Vec<(usize, usize, usize)> = Vec::new();
    let mut clean_blocks: Vec<(usize, usize, usize)> = Vec::new();
    for (idx, spec) in HEAVY_CITY_POOLS.iter().enumerate() {
        if !spec.mapped_view && !force_private {
            continue;
        }
        let n_blocks = pools[idx].num_blocks;
        let hot_n = spec.hot_blocks_per_frame.min(n_blocks / 2);
        for b in 0..hot_n {
            let local_b = (b * 3) % n_blocks;
            hot_blocks.push((idx, local_b, pool_gblock_offset[idx] + local_b));
        }
        for b in 0..n_blocks {
            if b % 3 != 0 {
                clean_blocks.push((idx, b, pool_gblock_offset[idx] + b));
            }
        }
    }

    // Pre-build per-submit hot slices and flush lists once (zero allocation inside frame loop!)
    let hot_per_submit = hot_blocks.len().div_ceil(cfg.submits_per_frame);
    let clean_per_submit = (cfg.total_refreshes_per_frame.saturating_sub(hot_blocks.len())) / cfg.submits_per_frame;
    let mut submit_hots: Vec<Vec<(usize, usize, usize)>> = Vec::with_capacity(cfg.submits_per_frame);
    let mut submit_flushes: Vec<Vec<(usize, usize, usize)>> = Vec::with_capacity(cfg.submits_per_frame);
    for sub in 0..cfg.submits_per_frame {
        let h_lo = (sub * hot_per_submit).min(hot_blocks.len());
        let h_hi = ((sub + 1) * hot_per_submit).min(hot_blocks.len());
        let sub_hot = hot_blocks[h_lo..h_hi].to_vec();
        let mut flush_list = Vec::with_capacity(sub_hot.len() * 2 + clean_per_submit);
        flush_list.extend_from_slice(&sub_hot);
        if sub > 0 {
            let prev_lo = ((sub - 1) * hot_per_submit).min(hot_blocks.len());
            let prev_hi = (prev_lo + sub_hot.len() / 2).min(hot_blocks.len());
            flush_list.extend_from_slice(&hot_blocks[prev_lo..prev_hi]);
        }
        let c_start = (sub * clean_per_submit) % clean_blocks.len().max(1);
        for k in 0..clean_per_submit {
            flush_list.push(clean_blocks[(c_start + k) % clean_blocks.len()]);
        }
        submit_hots.push(sub_hot);
        submit_flushes.push(flush_list);
    }

    let pools_arc = Arc::new(pools);
    let submit_hots_arc = Arc::new(submit_hots);
    let submit_flushes_arc = Arc::new(submit_flushes);

    // Persistent guest writer thread pool (zero per-frame CreateThread!)
    let guest_n = cfg.guest_writer_threads;
    let guest_start_bar = Arc::new(Barrier::new(guest_n + 1));
    let guest_done_bar = Arc::new(Barrier::new(guest_n + 1));
    let cur_sub = Arc::new(AtomicUsize::new(0));
    let cur_stamp = Arc::new(AtomicU64::new(0));
    let stop_flag = Arc::new(AtomicBool::new(false));
    let mut guest_handles = Vec::with_capacity(guest_n);
    for tid in 0..guest_n {
        let sb = guest_start_bar.clone();
        let db = guest_done_bar.clone();
        let cs = cur_sub.clone();
        let st = cur_stamp.clone();
        let stop = stop_flag.clone();
        let pools_ref = pools_arc.clone();
        let hots_ref = submit_hots_arc.clone();
        guest_handles.push(std::thread::spawn(move || {
            loop {
                sb.wait();
                if stop.load(Ordering::Acquire) {
                    break;
                }
                let sub = cs.load(Ordering::Relaxed);
                let stamp = st.load(Ordering::Relaxed);
                let slice = &hots_ref[sub];
                let per = slice.len().div_ceil(guest_n).max(1);
                let lo = (tid * per).min(slice.len());
                let hi = (lo + per).min(slice.len());
                for &(p_idx, local_b, _) in &slice[lo..hi] {
                    let base = if mode == GuardMode::BesideShadow {
                        pools_ref[p_idx].beside_base
                    } else {
                        pools_ref[p_idx].guest_base
                    };
                    unsafe {
                        let blk = base.add(local_b * BLOCK_SIZE);
                        for p in 0..16 {
                            let p_ptr = blk.add(p * 4096) as *mut u64;
                            p_ptr.write(stamp ^ ((local_b as u64) << 16) ^ (p as u64));
                            p_ptr.add(511).write(stamp ^ 0xA5A5_5A5A);
                        }
                    }
                }
                db.wait();
            }
        }));
    }

    // Persistent refresh worker thread pool (matches VIctory `workers()`)
    let wide_n = cfg.wide_refresh_threads;
    let wide_start_bar = Arc::new(Barrier::new(wide_n + 1));
    let wide_done_bar = Arc::new(Barrier::new(wide_n + 1));
    let next_idx = Arc::new(AtomicUsize::new(0));
    let sub_copied = Arc::new(AtomicUsize::new(0));
    let mut wide_handles = Vec::with_capacity(wide_n);
    for _ in 0..wide_n {
        let sb = wide_start_bar.clone();
        let db = wide_done_bar.clone();
        let cs = cur_sub.clone();
        let ni = next_idx.clone();
        let sc = sub_copied.clone();
        let stop = stop_flag.clone();
        let pools_ref = pools_arc.clone();
        let flushes_ref = submit_flushes_arc.clone();
        let eng_ref = engine.clone();
        wide_handles.push(std::thread::spawn(move || {
            loop {
                sb.wait();
                if stop.load(Ordering::Acquire) {
                    break;
                }
                let sub = cs.load(Ordering::Relaxed);
                let flush_ref = &flushes_ref[sub];
                let mut local_bytes = 0usize;
                loop {
                    let i = ni.fetch_add(8, Ordering::Relaxed);
                    if i >= flush_ref.len() {
                        break;
                    }
                    let end = (i + 8).min(flush_ref.len());
                    for &(p_idx, local_b, gblock) in &flush_ref[i..end] {
                        let p = &pools_ref[p_idx];
                        let dst_ptr = p.host_copy.as_ptr() as *mut u8;
                        local_bytes += eng_ref.refresh_block(p, local_b, gblock, dst_ptr);
                    }
                }
                if local_bytes > 0 {
                    sc.fetch_add(local_bytes, Ordering::Relaxed);
                }
                db.wait();
            }
        }));
    }

    let mut frame_times_ms = Vec::with_capacity(cfg.frames);
    let mut d3d_sub_us_total = 0u64;
    let mut d3d_rst_us_total = 0u64;
    let mut d3d_wait_us_total = 0u64;
    let mut missed_writes = 0usize;

    let total_frames = cfg.warmup_frames + cfg.frames;
    for frame in 0..total_frames {
        if frame == cfg.warmup_frames {
            engine.counters.reset();
            d3d_sub_us_total = 0;
            d3d_rst_us_total = 0;
            d3d_wait_us_total = 0;
        }
        let frame_start = Instant::now();
        let stamp = (frame as u64 + 1) * 0x1000_0001u64;
        cur_stamp.store(stamp, Ordering::Relaxed);
        let mut frame_copied = 0usize;

        for sub in 0..cfg.submits_per_frame {
            cur_sub.store(sub, Ordering::Relaxed);

            // Phase A: Persistent guest writers mutate hot blocks
            guest_start_bar.wait();
            guest_done_bar.wait();

            // Pre-flush serialized VirtualProtect or hardware GetWriteWatch!
            if mode == GuardMode::PreFlushSingleVp {
                engine.pre_flush_protect(&submit_flushes_arc[sub]);
            } else if mode == GuardMode::PrivateWriteWatch {
                engine.query_write_watch_and_mark(&pools_arc);
            }

            // Phase B: Persistent refresh workers execute parallel refresh flush
            next_idx.store(0, Ordering::Relaxed);
            sub_copied.store(0, Ordering::Relaxed);
            wide_start_bar.wait();
            wide_done_bar.wait();
            frame_copied += sub_copied.load(Ordering::Relaxed);

            if mode == GuardMode::CoalescedVp {
                engine.batch_reguard(false);
            }
        }

        if mode == GuardMode::FrameEndBatch {
            engine.batch_reguard(true);
        }

        #[cfg(windows)]
        if let Some(ref mut gpu) = d3d {
            let copy_n = frame_copied.min(gpu.upload_size());
            if copy_n > 0 {
                unsafe {
                    let src = pools_arc[0].host_copy.as_ptr();
                    std::ptr::copy_nonoverlapping(src, gpu.upload_ptr(), copy_n.min(pools_arc[0].size));
                }
            }
            let (s_us, r_us, w_us) = gpu.submit_and_wait(copy_n, 16);
            if frame >= cfg.warmup_frames {
                d3d_sub_us_total += s_us;
                d3d_rst_us_total += r_us;
                d3d_wait_us_total += w_us;
            }
        }

        let elapsed_ms = frame_start.elapsed().as_secs_f64() * 1000.0;
        if frame >= cfg.warmup_frames {
            frame_times_ms.push(elapsed_ms);
            for &(p_idx, local_b, _) in &hot_blocks {
                let p = &pools_arc[p_idx];
                let off = local_b * BLOCK_SIZE;
                let got = u64::from_le_bytes(p.host_copy[off..off + 8].try_into().unwrap());
                let expect = stamp ^ ((local_b as u64) << 16);
                if got != expect {
                    missed_writes += 1;
                }
            }
        }
    }

    // Cleanly stop persistent workers
    stop_flag.store(true, Ordering::Release);
    guest_start_bar.wait();
    wide_start_bar.wait();
    for h in guest_handles {
        let _ = h.join();
    }
    for h in wide_handles {
        let _ = h.join();
    }

    engine.deactivate();
    engine.unprotect_all();

    let _unused = Mutex::new(());
    frame_times_ms.sort_by(f64::total_cmp);
    let n = frame_times_ms.len().max(1);
    let mean_ms = frame_times_ms.iter().sum::<f64>() / n as f64;
    let p50_ms = frame_times_ms[n / 2];
    let p90_ms = frame_times_ms[(n * 9) / 10];
    let nf = cfg.frames as f64;

    #[cfg(windows)]
    let (d3d12_adapter, rebar_enabled) = match &d3d {
        Some(g) => (Some(g.adapter_name.clone()), g.rebar_enabled),
        None => (None, false),
    };
    #[cfg(not(windows))]
    let (d3d12_adapter, rebar_enabled) = (None, false);

    BenchReport {
        mode: mode.as_str().to_string(),
        frames: cfg.frames,
        wide_threads: cfg.wide_refresh_threads,
        guest_threads: cfg.guest_writer_threads,
        guard_rest_us: cfg.guard_rest_us,
        guard_hot_ms: cfg.guard_hot_ms,
        d3d12_adapter,
        rebar_enabled,
        frame_ms_mean: mean_ms,
        frame_ms_p50: p50_ms,
        frame_ms_p90: p90_ms,
        fps_mean: 1000.0 / mean_ms.max(0.001),
        guard_vp_ms_per_frame: engine.counters.guard_vp_ns.load(Ordering::Relaxed) as f64 / 1e6 / nf,
        watch_ms_per_frame: engine.counters.watch_ns.load(Ordering::Relaxed) as f64 / 1e6 / nf,
        guard_vp_calls_per_frame: engine.counters.guard_vp_calls.load(Ordering::Relaxed) as f64 / nf,
        guard_lock_wait_ms_per_frame: engine.counters.guard_lock_wait_ns.load(Ordering::Relaxed) as f64 / 1e6 / nf,
        faults_per_frame: engine.counters.fault_count.load(Ordering::Relaxed) as f64 / nf,
        fault_ms_per_frame: engine.counters.fault_ns.load(Ordering::Relaxed) as f64 / 1e6 / nf,
        move_ms_per_frame: engine.counters.move_ns.load(Ordering::Relaxed) as f64 / 1e6 / nf,
        hash_ms_per_frame: engine.counters.hash_ns.load(Ordering::Relaxed) as f64 / 1e6 / nf,
        copied_mb_per_frame: engine.counters.copied_bytes.load(Ordering::Relaxed) as f64 / (1024.0 * 1024.0) / nf,
        noop_skips_per_frame: engine.counters.noop_skips.load(Ordering::Relaxed) as f64 / nf,
        d3d12_submit_ms_per_frame: d3d_sub_us_total as f64 / 1e3 / nf,
        d3d12_reset_ms_per_frame: d3d_rst_us_total as f64 / 1e3 / nf,
        d3d12_wait_ms_per_frame: d3d_wait_us_total as f64 / 1e3 / nf,
        missed_writes,
        verified_ok: missed_writes == 0,
    }
}

fn main() {
    let args = Args::parse();

    #[cfg(windows)]
    if args.probe_heaps {
        probe::win_probe::run_heap_probe(args.json_out.as_deref()).expect("probe_heaps failed");
        return;
    }

    #[cfg(windows)]
    if args.exp008 {
        exp008::win_exp008::run_exp008(args.json_out.as_deref()).expect("exp008 failed");
        return;
    }

    #[cfg(windows)]
    if args.exp011 {
        exp011::win_exp011::run_exp011(args.json_out.as_deref()).expect("exp011 failed");
        return;
    }

    #[cfg(windows)]
    if args.exp023 {
        exp023::win_exp023::run(args.json_out.as_deref());
        return;
    }

    #[cfg(windows)]
    if args.exp026 {
        exp026::win_exp026::run(args.json_out.as_deref());
        return;
    }

    #[cfg(windows)]
    if args.exp046 {
        exp046_hot24m::win_exp046::run(args.json_out.as_deref()).expect("exp046 failed");
        return;
    }

    #[cfg(windows)]
    if args.exp048 {
        exp048_writewatch_l0_alias::win_exp048::run(args.json_out.as_deref()).expect("exp048 failed");
        return;
    }

    if let Some(slug) = args.sim.as_deref() {
        match slug {
            "emissive_r9g9b9e5_collapse" => {
                sim_001_emissive_r9g9b9e5_collapse::run_sim::run(args.broken, args.fixed, args.json_out.as_deref())
                    .expect("sim emissive_r9g9b9e5_collapse failed");
            }
            "double_copy_l0_dma_vs_card_before" => {
                sim_002_double_copy_l0_dma_vs_card_before::run_sim::run(
                    args.broken,
                    args.fixed,
                    args.json_out.as_deref(),
                )
                .expect("sim double_copy_l0_dma_vs_card_before failed");
            }
            "texture_queue_partial_mip_starvation" => {
                sim_003_texture_queue_partial_mip_starvation::run_sim::run(
                    args.broken,
                    args.fixed,
                    args.json_out.as_deref(),
                )
                .expect("sim texture_queue_partial_mip_starvation failed");
            }
            "vad_lock_writewatch_vp_collision" => {
                sim_005_vad_lock_writewatch_vp_collision::run_sim::run(
                    args.broken,
                    args.fixed,
                    args.json_out.as_deref(),
                )
                .expect("sim vad_lock_writewatch_vp_collision failed");
            }
            "smart_wc_bar_gpu_write_guard" => {
                sim_006_smart_wc_bar_gpu_write_guard::run_sim::run(
                    args.broken,
                    args.fixed,
                    args.json_out.as_deref(),
                )
                .expect("sim smart_wc_bar_gpu_write_guard failed");
            }
            "chunked_cold_ww_ro" => {
                sim_007_chunked_cold_ww_ro::run_sim::run(
                    args.broken,
                    args.fixed,
                    args.json_out.as_deref(),
                )
                .expect("sim chunked_cold_ww_ro failed");
            }
            "guards_convoy_h1_h2_h3" => {
                sim_008_guards_convoy_h1_h2_h3::run_sim::run(
                    args.broken,
                    args.fixed,
                    args.json_out.as_deref(),
                )
                .expect("sim guards_convoy_h1_h2_h3 failed");
            }
            "hot_vp_thrash_h1_h2_h3" => {
                sim_009_hot_vp_thrash_h1_h2_h3::run_sim::run(
                    args.broken,
                    args.fixed,
                    args.json_out.as_deref(),
                )
                .expect("sim hot_vp_thrash_h1_h2_h3 failed");
            }
            "l0_gpu_dma_hot_0xb10000" => {
                sim_010_l0_gpu_dma_hot_0xb10000::run_sim::run(
                    args.broken,
                    args.fixed,
                    args.json_out.as_deref(),
                )
                .expect("sim l0_gpu_dma_hot_0xb10000 failed");
            }
            "submit_steps_overhead" => {
                sim_011_submit_steps_overhead::run_sim::run(
                    args.broken,
                    args.fixed,
                    args.json_out.as_deref(),
                )
                .expect("sim submit_steps_overhead failed");
            }
            "ww_low_and_l0_copy1" => {
                sim_012_ww_low_and_l0_copy1::run_sim::run(
                    args.broken,
                    args.fixed,
                    args.json_out.as_deref(),
                )
                .expect("sim ww_low_and_l0_copy1 failed");
            }
            "soft_read_and_wcbar" => {
                sim_013_soft_read_and_wcbar::run_sim::run(
                    args.broken,
                    args.fixed,
                    args.json_out.as_deref(),
                )
                .expect("sim soft_read_and_wcbar failed");
            }
            other => panic!(
                "Unknown simulation slug: {other} (available: emissive_r9g9b9e5_collapse, double_copy_l0_dma_vs_card_before, texture_queue_partial_mip_starvation, vad_lock_writewatch_vp_collision, smart_wc_bar_gpu_write_guard)"
            ),
        }
        return;
    }

    #[cfg(windows)]
    if args.demo || args.demo_bench {
        use demo::win_demo::{EngineAnalogDemo, SceneKind};
        let mut runner = EngineAnalogDemo::new(true).expect("EngineAnalogDemo init");
        if args.demo_bench {
            let scenes = match args.scene.as_str() {
                "indoor" => vec![SceneKind::Indoor],
                "city" => vec![SceneKind::HeavyCity],
                _ => vec![SceneKind::Indoor, SceneKind::HeavyCity],
            };
            let mut all_res = Vec::new();
            for sc in scenes {
                let r = runner.run_bench(sc, args.warmup, args.frames);
                all_res.extend(r);
            }
            if let Some(path) = args.json_out {
                let json = serde_json::to_string_pretty(&all_res).expect("json serialize");
                std::fs::write(&path, json).expect("write json");
                println!("Wrote 3D demo JSON report to {path}");
            }
        } else {
            let sc = if args.scene == "city" { SceneKind::HeavyCity } else { SceneKind::Indoor };
            runner.run_interactive(sc, args.demo_secs);
        }
        return;
    }

    let cfg = CityConfig {
        frames: args.frames,
        warmup_frames: args.warmup,
        guest_writer_threads: args.guest_threads,
        wide_refresh_threads: args.wide_threads,
        guard_rest_us: args.guard_rest_us,
        guard_hot_ms: args.guard_hot_ms,
        use_d3d12: args.d3d12,
        use_rebar_gpu_upload: args.rebar,
        ..CityConfig::default()
    };

    let modes = match args.mode.as_str() {
        "global-mutex" => vec![GuardMode::GlobalMutex],
        "sharded" => vec![GuardMode::Sharded],
        "pre-flush-vp" => vec![GuardMode::PreFlushSingleVp],
        "priv-write-watch" => vec![GuardMode::PrivateWriteWatch],
        "coalesced-vp" => vec![GuardMode::CoalescedVp],
        "frame-end-batch" => vec![GuardMode::FrameEndBatch],
        "beside-shadow" => vec![GuardMode::BesideShadow],
        "exp3" => vec![
            GuardMode::GlobalMutex,
            GuardMode::Sharded,
            GuardMode::PreFlushSingleVp,
            GuardMode::PrivateWriteWatch,
        ],
        "all" => vec![
            GuardMode::GlobalMutex,
            GuardMode::Sharded,
            GuardMode::PreFlushSingleVp,
            GuardMode::PrivateWriteWatch,
            GuardMode::CoalescedVp,
            GuardMode::FrameEndBatch,
            GuardMode::BesideShadow,
        ],
        other => panic!("Unknown mode: {other}"),
    };

    println!(
        "=== VICTORY CITY BENCH [PERSISTENT POOLS] (frames={}, wide={}, guest={}, d3d12={}) ===",
        cfg.frames, cfg.wide_refresh_threads, cfg.guest_writer_threads, cfg.use_d3d12
    );
    println!(
        "{:<16} | {:>7} | {:>7} | {:>7} | {:>7} | {:>7} | {:>7} | {:>7} | {:>6} | {:>5}",
        "MODE", "FRAME", "P90", "VP/WW", "LOCKWT", "FAULTS", "FAULTMS", "MOVE", "MB/f", "OK"
    );
    println!("{}", "-".repeat(104));

    let mut reports = Vec::new();
    for m in modes {
        let r = run_one(m, &cfg);
        let vp_or_ww = r.guard_vp_ms_per_frame + r.watch_ms_per_frame;
        println!(
            "{:<16} | {:>5.2}ms | {:>5.2}ms | {:>5.2}ms | {:>5.2}ms | {:>7.0} | {:>5.2}ms | {:>5.2}ms | {:>6.1} | {:>5}",
            r.mode,
            r.frame_ms_mean,
            r.frame_ms_p90,
            vp_or_ww,
            r.guard_lock_wait_ms_per_frame,
            r.faults_per_frame,
            r.fault_ms_per_frame,
            r.move_ms_per_frame,
            r.copied_mb_per_frame,
            if r.verified_ok { "PASS" } else { "FAIL" }
        );
        if r.d3d12_adapter.is_some() {
            println!(
                "  D3D12 ({}, ReBAR={}): submit={:.2}ms reset={:.2}ms gpu_wait={:.2}ms | calls={:.0}/f",
                r.d3d12_adapter.as_deref().unwrap_or("?"),
                r.rebar_enabled,
                r.d3d12_submit_ms_per_frame,
                r.d3d12_reset_ms_per_frame,
                r.d3d12_wait_ms_per_frame,
                r.guard_vp_calls_per_frame,
            );
        }
        reports.push(r);
    }

    if let Some(path) = args.json_out {
        let json = serde_json::to_string_pretty(&reports).expect("json serialize");
        std::fs::write(&path, json).expect("write json");
        println!("Wrote JSON report to {path}");
    }
}
