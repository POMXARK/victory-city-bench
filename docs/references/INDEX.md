# Reference Documentation Index (PC Native Adaptation, D3D12, DirectStorage, Hooking)

All downloaded official public specifications for PC architecture adaptation, D3D12 UMA->dGPU translation, shader lowering, and Win32 API hooking/injection.

## 1. DirectX 12 & Shader Specs (`docs/references/directx-specs/`)
- `D3D12GPUUploadHeaps.md` — Official Microsoft spec for ReBAR / `D3D12_HEAP_TYPE_GPU_UPLOAD` (CPU-visible VRAM uploads).
- `ResourceBinding.md` — D3D12 descriptor heaps, hardware binding tiers (NVIDIA Tier 2 `1,000,000` shader-visible cap vs Tier 3), root signatures.
- `D3D12EnhancedBarriers.md` — Enhanced Barriers synchronization & layout transitions.
- `MeshShader.md` — Amplification & Mesh shader pipeline specification.
- `IndirectDrawing.md` — `ExecuteIndirect` command signatures and GPU-driven draw validation.
- `Raytracing.md` — DXR 1.0/1.1 BLAS/TLAS acceleration structures & raytracing pipeline spec.
- `HLSL_ShaderModel6_6.md` — SM 6.6 dynamic resources (`ResourceDescriptorHeap`), wave ops, 64-bit atomics.
- `DXIL.rst` — Official DXIL LLVM IR bitcode specification (target format for RDNA2->DXIL shader translator).
- `d3d12_agility.h` — Official Microsoft DirectX-Headers Agility SDK `d3d12.h`.

## 2. Streaming & Storage (`docs/references/directstorage/`)
- `README.md` & `DeveloperGuidance.md` — Official Microsoft DirectStorage PC architecture, GPU decompression, queue batching, and staging buffer sizing.

## 3. Win32 Virtual Memory & Exception Handling (`docs/references/win32-vm/`)
- `virtual-memory-functions.md` — `VirtualAlloc2`, `MapViewOfFile3`, placeholders, `VirtualProtect`, `GetWriteWatch` / `MEM_WRITE_WATCH`.
- `vectored-exception-handling.md` — `AddVectoredExceptionHandler` (VEH) for page-guard write tracking & fault recovery.

## 4. Native PC Call Hooking & Injection (`docs/references/detours/`)
- `README.md` & `detours.h` — Official Microsoft Detours API for binary function detouring, trampoline generation, and IAT/export interception on x64 Windows.

## 5. Open-Source Console Emulators, Translators & Allocators (`docs/references/emulators/`)
- **Synthesis:** [`EMULATOR_SOLUTIONS.md`](./EMULATOR_SOLUTIONS.md) — Direct problem-to-solution mapping of `VIctory`'s 7 fundamental flaws against battle-tested emulators!
- `shadps4/` — `buffer_cache.h`, `page_manager.h`, `page_manager.cpp`, `range_set.h` (4 GiB sparse arenas, `<16 KiB` `StreamBuffer`, per-region fine-grained page locks, coalesced `VirtualProtect`, `RangeSet` async readback).
- `xenia/` — `shared_memory.h`, `d3d12_shared_memory.h`, `d3d12_command_processor.h` (single sparse tiled `ID3D12Resource`, `CopyDescriptorsSimple` from non-shader-visible heap, coarse fault invalidation).
- `vkd3d-proton/` — `descriptor_heap.c`, `README.md` (D3D12 heap/descriptor management).
- `rpcs3/`, `dxvk/`, `windurango/` — `VKGSRender.h`, `d3d11_context.h`, `README.md`.
- `amd-d3d12ma/` — `D3D12MemAlloc.h`, `README.md` (industry-standard D3D12 VRAM/ReBAR allocator).
- `ms-dx12-samples/` — `ExecuteIndirect_README.md`, `Multithreading_README.md`.

## 6. Fundamental Architecture Audit & Local Console Hardware Specs
- [`../FUNDAMENTAL_AUDIT.md`](../FUNDAMENTAL_AUDIT.md) — Formal mathematical & hardware audit of all 7 fundamental flaws in LLM-authored `VIctory` vs official docs & real Indoor/Heavy City profiles.
- Local Windows local D3D12/OS SDK headers (queried clean-room via `local-api-spec` skill, strictly local).
- Local static PE/IAT entry-point map (`engine_static_analysis_entrypoints.md` in conversation artifacts, strictly local).
