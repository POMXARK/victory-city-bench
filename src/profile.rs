//! Exact Heavy-City UMA workload profile calibrated from a 15-minute
//! diagnostics capture on RTX 5080 16 GB (ReBAR) + Ryzen 7 5700X (16 threads).

pub const BLOCK_SIZE: usize = 64 * 1024; // 64 KiB view-guard granule
pub const PAGE_SIZE: usize = 4 * 1024; // 4 KiB OS page

/// Buffer pool specification matching real top copied `MEM_MAPPED` (0x40000)
/// and `MEM_PRIVATE` (0x20000) pools observed in Heavy-City `copystat`.
#[derive(Clone, Copy, Debug)]
pub struct PoolSpec {
    pub name: &'static str,
    pub size_bytes: usize,
    pub mapped_view: bool, // true => CreateFileMapping + MapViewOfFile (0x40000), false => VirtualAlloc + MEM_WRITE_WATCH (0x20000)
    pub hot_blocks_per_frame: usize,
    pub refresh_freq_per_frame: usize,
}

/// Real Heavy-City buffer topology (381 MiB total working pools):
/// - 174 MiB main dynamic world heap (refreshed ~8x/frame)
/// - 50, 36, 25, 24 MiB secondary mapped pools
/// - 4 x 12 MiB streaming vertex/index/instance pools
/// - 24 MiB private write-watched buffer
pub const HEAVY_CITY_POOLS: &[PoolSpec] = &[
    PoolSpec {
        name: "world_heap_174m",
        size_bytes: 174 * 1024 * 1024,
        mapped_view: true,
        hot_blocks_per_frame: 420,
        refresh_freq_per_frame: 8,
    },
    PoolSpec {
        name: "scene_pool_50m",
        size_bytes: 50 * 1024 * 1024,
        mapped_view: true,
        hot_blocks_per_frame: 140,
        refresh_freq_per_frame: 2,
    },
    PoolSpec {
        name: "geom_pool_36m",
        size_bytes: 36 * 1024 * 1024,
        mapped_view: true,
        hot_blocks_per_frame: 100,
        refresh_freq_per_frame: 2,
    },
    PoolSpec {
        name: "inst_pool_25m",
        size_bytes: 25 * 1024 * 1024,
        mapped_view: true,
        hot_blocks_per_frame: 75,
        refresh_freq_per_frame: 2,
    },
    PoolSpec {
        name: "skin_pool_24m",
        size_bytes: 24 * 1024 * 1024,
        mapped_view: true,
        hot_blocks_per_frame: 65,
        refresh_freq_per_frame: 2,
    },
    PoolSpec {
        name: "stream_a_12m",
        size_bytes: 12 * 1024 * 1024,
        mapped_view: true,
        hot_blocks_per_frame: 35,
        refresh_freq_per_frame: 1,
    },
    PoolSpec {
        name: "stream_b_12m",
        size_bytes: 12 * 1024 * 1024,
        mapped_view: true,
        hot_blocks_per_frame: 35,
        refresh_freq_per_frame: 1,
    },
    PoolSpec {
        name: "stream_c_12m",
        size_bytes: 12 * 1024 * 1024,
        mapped_view: true,
        hot_blocks_per_frame: 35,
        refresh_freq_per_frame: 1,
    },
    PoolSpec {
        name: "stream_d_12m",
        size_bytes: 12 * 1024 * 1024,
        mapped_view: true,
        hot_blocks_per_frame: 35,
        refresh_freq_per_frame: 1,
    },
    PoolSpec {
        name: "priv_ww_24m",
        size_bytes: 24 * 1024 * 1024,
        mapped_view: false,
        hot_blocks_per_frame: 90,
        refresh_freq_per_frame: 2,
    },
];

#[derive(Clone, Debug)]
pub struct CityConfig {
    pub frames: usize,
    pub warmup_frames: usize,
    pub guest_writer_threads: usize,
    pub wide_refresh_threads: usize,
    pub submits_per_frame: usize,
    pub flushes_per_frame: usize,
    pub total_refreshes_per_frame: usize,
    pub dirty_ratio_pct: usize,
    pub guard_rest_us: u64,
    pub guard_hot_ms: u64,
    pub use_d3d12: bool,
    pub use_rebar_gpu_upload: bool,
}

impl Default for CityConfig {
    fn default() -> Self {
        Self {
            frames: 80,
            warmup_frames: 10,
            guest_writer_threads: 8,
            wide_refresh_threads: 6, // matches 16 * 3 / 8 on Ryzen 7 5700X
            submits_per_frame: 17,
            flushes_per_frame: 43,
            total_refreshes_per_frame: 10_184,
            dirty_ratio_pct: 12, // 88% clean no-op spans
            guard_rest_us: 3_000,
            guard_hot_ms: 0,
            use_d3d12: false,
            use_rebar_gpu_upload: false,
        }
    }
}
