//! EXP-011: Bare-Metal Silicon Proof for Submitting-Thread Serial Critical Path:
//! - Part A: `card_steps` 3,752 constant-buffer fills / frame across 16 submissions
//!   (350 unique places, 1M Tier-2 shader-visible heap on RTX 5080):
//!   1) Current baseline: 6 threads, per-slot RwLock::read() ping-pong + GetGPUVirtualAddress()
//!      + staged CreateCBV + CopyDescriptorsSimple + CreateSRV(raw twin) + CopyDescriptorsSimple
//!      + per-slot Mutex<Option<ID3D12Resource>> AddRef/Release + Box<dyn Iterator>
//!   2) Hoist RwLock::read() once + cached base_gpu + zero Box + flat slice partition (6T)
//!   3) Unique-place CBV/SRV cache (350 CreateCBV/SRV) + CopyDescriptorsSimple (1T, with & without kept mutex)
//!   4) Unique-place CBV/SRV cache + ONE batched ID3D12Device::CopyDescriptors per submit (16 calls/f!)
//! - Part B: `wide_each_scoped` 41 flushes/frame condvar wakeup latency on 6 worker threads
//!   (`VICTORY_WIDE_SPIN` = 0 vs 50 vs 200 vs 500 us) on Ryzen 7 5700X.

#[cfg(windows)]
pub mod win_exp011 {
    use serde::Serialize;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Condvar, Mutex, RwLock};
    use std::time::Instant;

    use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0;
    use windows::Win32::Graphics::Direct3D12::*;
    use windows::Win32::Graphics::Dxgi::Common::{
        DXGI_FORMAT_R32_TYPELESS, DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC,
    };
    use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory4, DXGI_ADAPTER_FLAG_SOFTWARE};

    const SUBMISSIONS: usize = 16;
    const FILLS_PER_SUBMIT: usize = 235; // 16 * 235 = 3,760 fills/frame (EXP-010: 3,752)
    const UNIQUE_PER_SUBMIT: usize = 24; // 16 * 24 = 384 unique places/frame
    const HEAP_SLOTS: u32 = 1_000_000;
    const DYNAMIC_BASE: u32 = 737_856;
    const RAW_OFFSET: u32 = 100_000;

    #[derive(Serialize, Debug)]
    pub struct CardStepsRow {
        pub variant: String,
        pub ms_per_frame: f64,
        pub speedup_vs_base: f64,
        pub d3d_calls_per_frame: usize,
    }

    #[derive(Serialize, Debug)]
    pub struct WideSpinRow {
        pub spin_us: u64,
        pub flushes_per_frame: usize,
        pub workers: usize,
        pub total_ms_per_frame: f64,
        pub wakeup_overhead_ms: f64,
    }

    #[derive(Serialize, Debug)]
    pub struct Exp011Report {
        pub adapter: String,
        pub fills_per_frame: usize,
        pub unique_places_per_frame: usize,
        pub card_steps: Vec<CardStepsRow>,
        pub wide_spin: Vec<WideSpinRow>,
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
                    &desc.Description.iter().copied().take_while(|&c| c != 0).collect::<Vec<_>>(),
                );
                let mut dev: Option<ID3D12Device> = None;
                D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_12_0, &mut dev)?;
                return Ok((name, dev.unwrap()));
            }
        }
    }

    struct SimOp {
        slot: u32,
        unique_idx: usize,
        offset: u64,
        size: u32,
    }

    fn run_part_a(device: &ID3D12Device) -> windows::core::Result<Vec<CardStepsRow>> {
        let heap_inc = unsafe {
            device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV) as usize
        };

        // 1M Tier-2 shader-visible descriptor heap (exact RTX 5080 Victory geometry)
        let sv_heap: ID3D12DescriptorHeap = unsafe {
            device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                NumDescriptors: HEAP_SLOTS,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                NodeMask: 0,
            })?
        };
        let sv_base = unsafe { sv_heap.GetCPUDescriptorHandleForHeapStart().ptr };

        // Non-shader-visible CPU staging heap (6 threads * 2 slots + 4096 unique cache slots * 2)
        let cpu_heap: ID3D12DescriptorHeap = unsafe {
            device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                NumDescriptors: 16_384,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_NONE,
                NodeMask: 0,
            })?
        };
        let cpu_base = unsafe { cpu_heap.GetCPUDescriptorHandleForHeapStart().ptr };

        // 4 MiB "between" DEFAULT UAV buffer (exact card_steps.rs BETWEEN = 4 MiB)
        let heap_props = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_DEFAULT,
            ..Default::default()
        };
        let buf_desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Alignment: 0,
            Width: 4 << 20,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: DXGI_FORMAT_UNKNOWN,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
        };
        let mut between_opt: Option<ID3D12Resource> = None;
        unsafe {
            device.CreateCommittedResource(
                &heap_props,
                D3D12_HEAP_FLAG_NONE,
                &buf_desc,
                D3D12_RESOURCE_STATE_COMMON,
                None,
                &mut between_opt,
            )?;
        }
        let between = between_opt.unwrap();
        let base_gpu = unsafe { between.GetGPUVirtualAddress() };

        // Build deterministic per-submission ops (3,760 fills/frame, 24 unique places/submit)
        let mut subs: Vec<Vec<SimOp>> = Vec::with_capacity(SUBMISSIONS);
        for s in 0..SUBMISSIONS {
            let mut ops = Vec::with_capacity(FILLS_PER_SUBMIT);
            for i in 0..FILLS_PER_SUBMIT {
                let u = i % UNIQUE_PER_SUBMIT;
                let slot = DYNAMIC_BASE + ((s * 512 + i * 3) as u32 % 160_000);
                ops.push(SimOp {
                    slot,
                    unique_idx: u,
                    offset: (u as u64) * 512,
                    size: 512,
                });
            }
            subs.push(ops);
        }

        // Global SHADER_HEAPS RwLock & per-slot kept Mutex<Option<ID3D12Resource>>
        let shader_heaps: RwLock<Vec<(usize, usize, usize)>> =
            RwLock::new(vec![(1, 1, 0x1000), (2, 2, 0x2000), (3, 3, 0x3000)]);
        let kept: Vec<Mutex<Option<ID3D12Resource>>> =
            (0..262_144).map(|_| Mutex::new(None)).collect();

        let frames = 40usize;
        let warmup = 5usize;

        // Helper to measure a closure over frames
        let mut results = Vec::new();

        // --- Variant 1: Current VIctory baseline (Persistent 6T pool matching land::each_under,
        // RwLock/slot, GetGPUVA/slot, staged CBV+SRV, kept Mutex, Box<dyn Iter>) ---
        let mut base_ms = 0.0;
        {
            struct SlotPool {
                mu: Mutex<(usize, usize)>, // (gen, cur_sub_idx)
                cv: Condvar,
                done: AtomicUsize,
                stop: AtomicBool,
                idle_cv: Condvar,
            }
            let parts = 6usize;
            let pool = Arc::new(SlotPool {
                mu: Mutex::new((0, 0)),
                cv: Condvar::new(),
                done: AtomicUsize::new(0),
                stop: AtomicBool::new(false),
                idle_cv: Condvar::new(),
            });
            let subs_ref = &subs;
            let sh_ref = &shader_heaps;
            let kp_ref = &kept;
            let btw_ref = &between;
            let dev_ref = device;
            std::thread::scope(|sc| {
                for part in 0..parts {
                    let p = pool.clone();
                    sc.spawn(move || {
                        let st0 = D3D12_CPU_DESCRIPTOR_HANDLE { ptr: cpu_base + (part * 2) * heap_inc };
                        let st1 = D3D12_CPU_DESCRIPTOR_HANDLE { ptr: cpu_base + (part * 2 + 1) * heap_inc };
                        let mut my_gen = 0usize;
                        loop {
                            let sub_idx = {
                                let mut g = p.mu.lock().unwrap();
                                while g.0 == my_gen && !p.stop.load(Ordering::Relaxed) {
                                    g = p.cv.wait(g).unwrap();
                                }
                                if p.stop.load(Ordering::Relaxed) {
                                    break;
                                }
                                my_gen = g.0;
                                g.1
                            };
                            let ops = &subs_ref[sub_idx];
                            for op in ops {
                                if (op.slot as usize / 4) % parts != part {
                                    continue;
                                }
                                let heaps = sh_ref.read().unwrap();
                                let _found = heaps.iter().any(|&(_, _, h)| h == 0x3000);
                                drop(heaps);

                                let gpu_addr = base_gpu + op.offset;
                                let desc = D3D12_CONSTANT_BUFFER_VIEW_DESC {
                                    BufferLocation: gpu_addr,
                                    SizeInBytes: op.size,
                                };
                                let dst = D3D12_CPU_DESCRIPTOR_HANDLE {
                                    ptr: sv_base + op.slot as usize * heap_inc,
                                };
                                unsafe {
                                    dev_ref.CreateConstantBufferView(Some(&desc), st0);
                                    dev_ref.CopyDescriptorsSimple(1, dst, st0, D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV);
                                    let first = (gpu_addr - btw_ref.GetGPUVirtualAddress()) / 4;
                                    let raw = D3D12_SHADER_RESOURCE_VIEW_DESC {
                                        Format: DXGI_FORMAT_R32_TYPELESS,
                                        ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
                                        Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                                        Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                                            Buffer: D3D12_BUFFER_SRV {
                                                FirstElement: first,
                                                NumElements: op.size / 4,
                                                StructureByteStride: 0,
                                                Flags: D3D12_BUFFER_SRV_FLAG_RAW,
                                            },
                                        },
                                    };
                                    dev_ref.CreateShaderResourceView(btw_ref, Some(&raw), st1);
                                    let twin_dst = D3D12_CPU_DESCRIPTOR_HANDLE {
                                        ptr: sv_base + (op.slot - RAW_OFFSET) as usize * heap_inc,
                                    };
                                    dev_ref.CopyDescriptorsSimple(1, twin_dst, st1, D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV);
                                }
                                let ki = (op.slot - DYNAMIC_BASE) as usize;
                                let mut g = kp_ref[ki].lock().unwrap();
                                *g = Some(btw_ref.clone());
                            }
                            if p.done.fetch_add(1, Ordering::AcqRel) + 1 == parts {
                                let _g = p.mu.lock().unwrap();
                                p.idle_cv.notify_all();
                            }
                        }
                    });
                }

                let run_frame = || {
                    let mut sink = 0usize;
                    for (sub_idx, ops) in subs_ref.iter().enumerate() {
                        let empty_copies: [usize; 0] = [];
                        for _ in ops {
                            let it: Box<dyn Iterator<Item = usize>> = Box::new(empty_copies.iter().copied());
                            sink += it.count();
                        }
                        pool.done.store(0, Ordering::Release);
                        {
                            let mut g = pool.mu.lock().unwrap();
                            g.0 += 1;
                            g.1 = sub_idx;
                            pool.cv.notify_all();
                        }
                        let mut g = pool.mu.lock().unwrap();
                        while pool.done.load(Ordering::Acquire) < parts {
                            g = pool.idle_cv.wait(g).unwrap();
                        }
                    }
                    std::hint::black_box(sink);
                };
                for _ in 0..warmup { run_frame(); }
                let t0 = Instant::now();
                for _ in 0..frames { run_frame(); }
                base_ms = t0.elapsed().as_secs_f64() * 1000.0 / frames as f64;
                pool.stop.store(true, Ordering::Release);
                {
                    let _g = pool.mu.lock().unwrap();
                    pool.cv.notify_all();
                }
            });
            results.push(CardStepsRow {
                variant: "A_baseline_persistent6T_RwLock_GetGPUVA_staged_kept_Box".into(),
                ms_per_frame: base_ms,
                speedup_vs_base: 1.0,
                d3d_calls_per_frame: SUBMISSIONS * FILLS_PER_SUBMIT * 5,
            });
        }

        // --- Variant 2: Hoist RwLock once + cached base_gpu + zero Box + 1T (no thread spawn overhead) ---
        {
            let run_frame = || {
                let st0 = D3D12_CPU_DESCRIPTOR_HANDLE { ptr: cpu_base };
                let st1 = D3D12_CPU_DESCRIPTOR_HANDLE { ptr: cpu_base + heap_inc };
                for ops in &subs {
                    let heaps = shader_heaps.read().unwrap();
                    let _found = heaps.iter().any(|&(_, _, h)| h == 0x3000);
                    drop(heaps);
                    for op in ops {
                        let desc = D3D12_CONSTANT_BUFFER_VIEW_DESC {
                            BufferLocation: base_gpu + op.offset,
                            SizeInBytes: op.size,
                        };
                        let dst = D3D12_CPU_DESCRIPTOR_HANDLE {
                            ptr: sv_base + op.slot as usize * heap_inc,
                        };
                        let raw = D3D12_SHADER_RESOURCE_VIEW_DESC {
                            Format: DXGI_FORMAT_R32_TYPELESS,
                            ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
                            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                                Buffer: D3D12_BUFFER_SRV {
                                    FirstElement: op.offset / 4,
                                    NumElements: op.size / 4,
                                    StructureByteStride: 0,
                                    Flags: D3D12_BUFFER_SRV_FLAG_RAW,
                                },
                            },
                        };
                        let twin_dst = D3D12_CPU_DESCRIPTOR_HANDLE {
                            ptr: sv_base + (op.slot - RAW_OFFSET) as usize * heap_inc,
                        };
                        unsafe {
                            device.CreateConstantBufferView(Some(&desc), st0);
                            device.CopyDescriptorsSimple(1, dst, st0, D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV);
                            device.CreateShaderResourceView(&between, Some(&raw), st1);
                            device.CopyDescriptorsSimple(1, twin_dst, st1, D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV);
                        }
                        let ki = (op.slot - DYNAMIC_BASE) as usize;
                        let mut g = kept[ki].lock().unwrap();
                        *g = Some(between.clone());
                    }
                }
            };
            for _ in 0..warmup { run_frame(); }
            let t0 = Instant::now();
            for _ in 0..frames { run_frame(); }
            let ms = t0.elapsed().as_secs_f64() * 1000.0 / frames as f64;
            results.push(CardStepsRow {
                variant: "B_1T_hoist_RwLock_baseGpu_noBox_still_CreateEach".into(),
                ms_per_frame: ms,
                speedup_vs_base: base_ms / ms,
                d3d_calls_per_frame: SUBMISSIONS * FILLS_PER_SUBMIT * 4,
            });
        }

        // --- Variant 3: Unique-place CBV/SRV cache (24/submit) + CopyDescriptorsSimple per op (1T, with kept) ---
        {
            let run_frame = || {
                let cache_base = cpu_base + 128 * heap_inc;
                for ops in &subs {
                    let heaps = shader_heaps.read().unwrap();
                    let _found = heaps.iter().any(|&(_, _, h)| h == 0x3000);
                    drop(heaps);
                    // Build 24 unique CBV + raw SRV pairs once
                    for u in 0..UNIQUE_PER_SUBMIT {
                        let off = (u as u64) * 512;
                        let cbv_h = D3D12_CPU_DESCRIPTOR_HANDLE { ptr: cache_base + (u * 2) * heap_inc };
                        let srv_h = D3D12_CPU_DESCRIPTOR_HANDLE { ptr: cache_base + (u * 2 + 1) * heap_inc };
                        let desc = D3D12_CONSTANT_BUFFER_VIEW_DESC {
                            BufferLocation: base_gpu + off,
                            SizeInBytes: 512,
                        };
                        let raw = D3D12_SHADER_RESOURCE_VIEW_DESC {
                            Format: DXGI_FORMAT_R32_TYPELESS,
                            ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
                            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                                Buffer: D3D12_BUFFER_SRV {
                                    FirstElement: off / 4,
                                    NumElements: 128,
                                    StructureByteStride: 0,
                                    Flags: D3D12_BUFFER_SRV_FLAG_RAW,
                                },
                            },
                        };
                        unsafe {
                            device.CreateConstantBufferView(Some(&desc), cbv_h);
                            device.CreateShaderResourceView(&between, Some(&raw), srv_h);
                        }
                    }
                    for op in ops {
                        let cbv_h = D3D12_CPU_DESCRIPTOR_HANDLE { ptr: cache_base + (op.unique_idx * 2) * heap_inc };
                        let srv_h = D3D12_CPU_DESCRIPTOR_HANDLE { ptr: cache_base + (op.unique_idx * 2 + 1) * heap_inc };
                        let dst = D3D12_CPU_DESCRIPTOR_HANDLE { ptr: sv_base + op.slot as usize * heap_inc };
                        let twin_dst = D3D12_CPU_DESCRIPTOR_HANDLE { ptr: sv_base + (op.slot - RAW_OFFSET) as usize * heap_inc };
                        unsafe {
                            device.CopyDescriptorsSimple(1, dst, cbv_h, D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV);
                            device.CopyDescriptorsSimple(1, twin_dst, srv_h, D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV);
                        }
                        let ki = (op.slot - DYNAMIC_BASE) as usize;
                        let mut g = kept[ki].lock().unwrap();
                        *g = Some(between.clone());
                    }
                }
            };
            for _ in 0..warmup { run_frame(); }
            let t0 = Instant::now();
            for _ in 0..frames { run_frame(); }
            let ms = t0.elapsed().as_secs_f64() * 1000.0 / frames as f64;
            results.push(CardStepsRow {
                variant: "C_unique_cache_CopyDescriptorsSimple_with_kept".into(),
                ms_per_frame: ms,
                speedup_vs_base: base_ms / ms,
                d3d_calls_per_frame: SUBMISSIONS * (UNIQUE_PER_SUBMIT * 2 + FILLS_PER_SUBMIT * 2),
            });
        }

        // --- Variant 4: Unique-place cache + SINGLE batched CopyDescriptors per submit (with kept) ---
        {
            let mut dsts: Vec<D3D12_CPU_DESCRIPTOR_HANDLE> = Vec::with_capacity(FILLS_PER_SUBMIT * 2);
            let mut srcs: Vec<D3D12_CPU_DESCRIPTOR_HANDLE> = Vec::with_capacity(FILLS_PER_SUBMIT * 2);
            let mut run_frame = || {
                let cache_base = cpu_base + 128 * heap_inc;
                for ops in &subs {
                    let heaps = shader_heaps.read().unwrap();
                    let _found = heaps.iter().any(|&(_, _, h)| h == 0x3000);
                    drop(heaps);
                    for u in 0..UNIQUE_PER_SUBMIT {
                        let off = (u as u64) * 512;
                        let cbv_h = D3D12_CPU_DESCRIPTOR_HANDLE { ptr: cache_base + (u * 2) * heap_inc };
                        let srv_h = D3D12_CPU_DESCRIPTOR_HANDLE { ptr: cache_base + (u * 2 + 1) * heap_inc };
                        let desc = D3D12_CONSTANT_BUFFER_VIEW_DESC {
                            BufferLocation: base_gpu + off,
                            SizeInBytes: 512,
                        };
                        let raw = D3D12_SHADER_RESOURCE_VIEW_DESC {
                            Format: DXGI_FORMAT_R32_TYPELESS,
                            ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
                            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                                Buffer: D3D12_BUFFER_SRV {
                                    FirstElement: off / 4,
                                    NumElements: 128,
                                    StructureByteStride: 0,
                                    Flags: D3D12_BUFFER_SRV_FLAG_RAW,
                                },
                            },
                        };
                        unsafe {
                            device.CreateConstantBufferView(Some(&desc), cbv_h);
                            device.CreateShaderResourceView(&between, Some(&raw), srv_h);
                        }
                    }
                    dsts.clear();
                    srcs.clear();
                    for op in ops {
                        let cbv_h = D3D12_CPU_DESCRIPTOR_HANDLE { ptr: cache_base + (op.unique_idx * 2) * heap_inc };
                        let srv_h = D3D12_CPU_DESCRIPTOR_HANDLE { ptr: cache_base + (op.unique_idx * 2 + 1) * heap_inc };
                        dsts.push(D3D12_CPU_DESCRIPTOR_HANDLE { ptr: sv_base + op.slot as usize * heap_inc });
                        srcs.push(cbv_h);
                        dsts.push(D3D12_CPU_DESCRIPTOR_HANDLE { ptr: sv_base + (op.slot - RAW_OFFSET) as usize * heap_inc });
                        srcs.push(srv_h);
                    }
                    unsafe {
                        device.CopyDescriptors(
                            dsts.len() as u32,
                            dsts.as_ptr(),
                            None,
                            srcs.len() as u32,
                            srcs.as_ptr(),
                            None,
                            D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                        );
                    }
                    for op in ops {
                        let ki = (op.slot - DYNAMIC_BASE) as usize;
                        let mut g = kept[ki].lock().unwrap();
                        *g = Some(between.clone());
                    }
                }
            };
            for _ in 0..warmup { run_frame(); }
            let t0 = Instant::now();
            for _ in 0..frames { run_frame(); }
            let ms = t0.elapsed().as_secs_f64() * 1000.0 / frames as f64;
            results.push(CardStepsRow {
                variant: "D_unique_cache_1x_CopyDescriptors_per_submit_with_kept".into(),
                ms_per_frame: ms,
                speedup_vs_base: base_ms / ms,
                d3d_calls_per_frame: SUBMISSIONS * (UNIQUE_PER_SUBMIT * 2 + 1),
            });
        }

        // --- Variant 5: Variant D WITHOUT per-slot kept Mutex/AddRef (list already pins `between`!) ---
        {
            let mut dsts: Vec<D3D12_CPU_DESCRIPTOR_HANDLE> = Vec::with_capacity(FILLS_PER_SUBMIT * 2);
            let mut srcs: Vec<D3D12_CPU_DESCRIPTOR_HANDLE> = Vec::with_capacity(FILLS_PER_SUBMIT * 2);
            let mut run_frame = || {
                let cache_base = cpu_base + 128 * heap_inc;
                for ops in &subs {
                    let heaps = shader_heaps.read().unwrap();
                    let _found = heaps.iter().any(|&(_, _, h)| h == 0x3000);
                    drop(heaps);
                    for u in 0..UNIQUE_PER_SUBMIT {
                        let off = (u as u64) * 512;
                        let cbv_h = D3D12_CPU_DESCRIPTOR_HANDLE { ptr: cache_base + (u * 2) * heap_inc };
                        let srv_h = D3D12_CPU_DESCRIPTOR_HANDLE { ptr: cache_base + (u * 2 + 1) * heap_inc };
                        let desc = D3D12_CONSTANT_BUFFER_VIEW_DESC {
                            BufferLocation: base_gpu + off,
                            SizeInBytes: 512,
                        };
                        let raw = D3D12_SHADER_RESOURCE_VIEW_DESC {
                            Format: DXGI_FORMAT_R32_TYPELESS,
                            ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
                            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                                Buffer: D3D12_BUFFER_SRV {
                                    FirstElement: off / 4,
                                    NumElements: 128,
                                    StructureByteStride: 0,
                                    Flags: D3D12_BUFFER_SRV_FLAG_RAW,
                                },
                            },
                        };
                        unsafe {
                            device.CreateConstantBufferView(Some(&desc), cbv_h);
                            device.CreateShaderResourceView(&between, Some(&raw), srv_h);
                        }
                    }
                    dsts.clear();
                    srcs.clear();
                    for op in ops {
                        let cbv_h = D3D12_CPU_DESCRIPTOR_HANDLE { ptr: cache_base + (op.unique_idx * 2) * heap_inc };
                        let srv_h = D3D12_CPU_DESCRIPTOR_HANDLE { ptr: cache_base + (op.unique_idx * 2 + 1) * heap_inc };
                        dsts.push(D3D12_CPU_DESCRIPTOR_HANDLE { ptr: sv_base + op.slot as usize * heap_inc });
                        srcs.push(cbv_h);
                        dsts.push(D3D12_CPU_DESCRIPTOR_HANDLE { ptr: sv_base + (op.slot - RAW_OFFSET) as usize * heap_inc });
                        srcs.push(srv_h);
                    }
                    unsafe {
                        device.CopyDescriptors(
                            dsts.len() as u32,
                            dsts.as_ptr(),
                            None,
                            srcs.len() as u32,
                            srcs.as_ptr(),
                            None,
                            D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                        );
                    }
                }
            };
            for _ in 0..warmup { run_frame(); }
            let t0 = Instant::now();
            for _ in 0..frames { run_frame(); }
            let ms = t0.elapsed().as_secs_f64() * 1000.0 / frames as f64;
            results.push(CardStepsRow {
                variant: "E_unique_cache_1x_CopyDescriptors_no_kept_mutex".into(),
                ms_per_frame: ms,
                speedup_vs_base: base_ms / ms,
                d3d_calls_per_frame: SUBMISSIONS * (UNIQUE_PER_SUBMIT * 2 + 1),
            });
        }

        Ok(results)
    }

    fn run_part_b(bg_threads: usize) -> Vec<WideSpinRow> {
        let flushes = 41usize;
        let workers = 6usize;
        let frames = 40usize;
        let mut rows = Vec::new();

        // Calibrated real-game background CPU contention (game + THIN + descriptor + relay threads)
        // so oversubscribed spin-wait starvation (T23) is reproduced accurately on 8C/16T!
        let bg_stop = Arc::new(AtomicBool::new(false));
        let bg_work_iters = Arc::new(AtomicUsize::new(0));
        let mut bg_handles = Vec::new();
        for tid in 0..bg_threads {
            let stop = bg_stop.clone();
            let iters = bg_work_iters.clone();
            bg_handles.push(std::thread::spawn(move || {
                let mut x = 0x9e37_79b9_7f4a_7c15u64 ^ (tid as u64);
                while !stop.load(Ordering::Relaxed) {
                    for _ in 0..4096 {
                        x = x.wrapping_mul(6364136223846793005).wrapping_add(1);
                    }
                    iters.fetch_add(1, Ordering::Relaxed);
                }
                std::hint::black_box(x);
            }));
        }

        for &spin_us in &[0u64, 50, 200, 500] {
            struct Shared {
                gen: AtomicUsize,
                rem: AtomicUsize,
                done: AtomicUsize,
                stop: AtomicBool,
                mu: Mutex<usize>,
                cv: Condvar,
                idle_cv: Condvar,
            }
            let sh = Arc::new(Shared {
                gen: AtomicUsize::new(0),
                rem: AtomicUsize::new(0),
                done: AtomicUsize::new(0),
                stop: AtomicBool::new(false),
                mu: Mutex::new(0),
                cv: Condvar::new(),
                idle_cv: Condvar::new(),
            });

            let mut handles = Vec::new();
            for _ in 0..workers {
                let s = sh.clone();
                handles.push(std::thread::spawn(move || {
                    let mut my_gen = 0usize;
                    loop {
                        if spin_us > 0 {
                            let t0 = Instant::now();
                            while s.gen.load(Ordering::Acquire) == my_gen && !s.stop.load(Ordering::Relaxed) {
                                if (t0.elapsed().as_micros() as u64) >= spin_us {
                                    break;
                                }
                                for _ in 0..16 { std::hint::spin_loop(); }
                            }
                        }
                        if s.gen.load(Ordering::Acquire) == my_gen {
                            let mut g = s.mu.lock().unwrap();
                            while *g == my_gen && !s.stop.load(Ordering::Relaxed) {
                                g = s.cv.wait(g).unwrap();
                            }
                        }
                        if s.stop.load(Ordering::Relaxed) {
                            break;
                        }
                        my_gen = s.gen.load(Ordering::Acquire);
                        // Tiny work (~2 us per worker)
                        let mut acc = 0u64;
                        while s.rem.fetch_sub(1, Ordering::Relaxed) as isize > 0 {
                            for k in 0..64u64 {
                                acc = acc.wrapping_add(k);
                            }
                        }
                        std::hint::black_box(acc);
                        if s.done.fetch_add(1, Ordering::AcqRel) + 1 == workers {
                            let _g = s.mu.lock().unwrap();
                            s.idle_cv.notify_all();
                        }
                    }
                }));
            }

            // Warmup + measure
            let mut run_one = || {
                for f in 0..flushes {
                    // Simulate ~150 us gap between flushes (submit thread work)
                    let gap = Instant::now();
                    while gap.elapsed().as_micros() < 150 {
                        std::hint::spin_loop();
                    }
                    let _ = f;
                    sh.done.store(0, Ordering::Release);
                    sh.rem.store(12, Ordering::Release);
                    let next_gen = sh.gen.fetch_add(1, Ordering::AcqRel) + 1;
                    {
                        let mut g = sh.mu.lock().unwrap();
                        *g = next_gen;
                        sh.cv.notify_all();
                    }
                    if spin_us > 0 {
                        let t0 = Instant::now();
                        while sh.done.load(Ordering::Acquire) < workers && (t0.elapsed().as_micros() as u64) < spin_us {
                            std::hint::spin_loop();
                        }
                    }
                    if sh.done.load(Ordering::Acquire) < workers {
                        let mut g = sh.mu.lock().unwrap();
                        while sh.done.load(Ordering::Acquire) < workers {
                            g = sh.idle_cv.wait(g).unwrap();
                        }
                    }
                }
            };
            for _ in 0..5 { run_one(); }
            let t0 = Instant::now();
            for _ in 0..frames { run_one(); }
            let total_ms = t0.elapsed().as_secs_f64() * 1000.0 / frames as f64;
            let gap_ms = (flushes as f64 * 150.0) / 1000.0;
            sh.stop.store(true, Ordering::Release);
            {
                let _g = sh.mu.lock().unwrap();
                sh.cv.notify_all();
            }
            for h in handles { let _ = h.join(); }

            rows.push(WideSpinRow {
                spin_us,
                flushes_per_frame: flushes,
                workers,
                total_ms_per_frame: total_ms,
                wakeup_overhead_ms: (total_ms - gap_ms).max(0.0),
            });
        }
        bg_stop.store(true, Ordering::Release);
        for h in bg_handles { let _ = h.join(); }
        rows
    }

    pub fn run_exp011(json_out: Option<&str>) -> windows::core::Result<()> {
        let (adapter, device) = create_device()?;
        println!("=== EXP-011 SILICON TEST (CALIBRATED REAL-GAME MODEL, RTX 5080 + Ryzen 7 5700X) ===");
        println!("Adapter: {adapter}");

        let card_steps = run_part_a(&device)?;
        println!("\n--- Part A: card_steps 3,760 fills/frame (persistent 6T pool, 16 submits, 384 unique places, 1M Tier-2 heap) ---");
        for r in &card_steps {
            println!(
                "  {:<58} {:6.3} ms/f  ({:5.2}x)  [{} D3D calls/f]",
                r.variant, r.ms_per_frame, r.speedup_vs_base, r.d3d_calls_per_frame
            );
        }

        let wide_spin_idle = run_part_b(0);
        println!("\n--- Part B1: wide_each_scoped 41 flushes/f x 6W (ISOLATED 0 bg threads) ---");
        for r in &wide_spin_idle {
            println!(
                "  spin={:3} us -> total={:5.2} ms/f, wakeup+sync overhead={:5.3} ms/f",
                r.spin_us, r.total_ms_per_frame, r.wakeup_overhead_ms
            );
        }
        let wide_spin = run_part_b(14);
        println!("\n--- Part B2: wide_each_scoped 41 flushes/f x 6W (REAL-GAME 14 bg threads: game+THIN+desc!) ---");
        for r in &wide_spin {
            println!(
                "  spin={:3} us -> total={:5.2} ms/f, wakeup+sync overhead={:5.3} ms/f",
                r.spin_us, r.total_ms_per_frame, r.wakeup_overhead_ms
            );
        }

        let rep = Exp011Report {
            adapter,
            fills_per_frame: SUBMISSIONS * FILLS_PER_SUBMIT,
            unique_places_per_frame: SUBMISSIONS * UNIQUE_PER_SUBMIT,
            card_steps,
            wide_spin,
        };
        if let Some(p) = json_out {
            std::fs::write(p, serde_json::to_string_pretty(&rep).unwrap()).unwrap();
            println!("\nWrote JSON to {p}");
        }
        Ok(())
    }
}
