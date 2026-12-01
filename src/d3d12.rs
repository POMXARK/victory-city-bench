//! Optional real Windows D3D12 upload & submission backend on the host GPU
//! (supports both standard UPLOAD heap and ReBAR D3D12_HEAP_TYPE_GPU_UPLOAD).

#[cfg(windows)]
pub mod win_d3d12 {
    use std::ptr;
    use std::time::Instant;
    use windows::core::Interface;
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0;
    use windows::Win32::Graphics::Direct3D12::*;
    use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory4, DXGI_ADAPTER_FLAG_SOFTWARE};
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC};
    use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject, INFINITE};

    pub struct D3D12Host {
        pub adapter_name: String,
        pub rebar_enabled: bool,
        device: ID3D12Device,
        queue: ID3D12CommandQueue,
        allocators: Vec<ID3D12CommandAllocator>,
        lists: Vec<ID3D12GraphicsCommandList>,
        fence: ID3D12Fence,
        fence_event: HANDLE,
        fence_value: u64,
        upload_buf: ID3D12Resource,
        upload_ptr: *mut u8,
        upload_size: usize,
        default_buf: ID3D12Resource,
    }

    // SAFETY: D3D12Host is owned by the bench orchestrator thread; mapped slices
    // are partitioned across non-overlapping block offsets during parallel copies.
    unsafe impl Send for D3D12Host {}
    unsafe impl Sync for D3D12Host {}

    impl D3D12Host {
        pub fn new(upload_size: usize, prefer_rebar: bool, list_count: usize) -> Result<Self, String> {
            unsafe {
                let factory: IDXGIFactory4 = CreateDXGIFactory1().map_err(|e| format!("CreateDXGIFactory1: {e}"))?;
                let mut chosen = None;
                let mut chosen_name = String::from("Unknown");
                let mut i = 0;
                while let Ok(adapter) = factory.EnumAdapters1(i) {
                    i += 1;
                    let desc = adapter.GetDesc1().map_err(|e| format!("GetDesc1: {e}"))?;
                    if (desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) != 0 {
                        continue;
                    }
                    let mut dev: Option<ID3D12Device> = None;
                    if D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_12_0, &mut dev).is_ok() {
                        if let Some(d) = dev {
                            let end = desc.Description.iter().position(|&c| c == 0).unwrap_or(desc.Description.len());
                            chosen_name = String::from_utf16_lossy(&desc.Description[..end]);
                            chosen = Some(d);
                            break;
                        }
                    }
                }
                let device = chosen.ok_or_else(|| "No D3D12 hardware adapter found".to_string())?;

                let qdesc = D3D12_COMMAND_QUEUE_DESC {
                    Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
                    Priority: D3D12_COMMAND_QUEUE_PRIORITY_NORMAL.0,
                    Flags: D3D12_COMMAND_QUEUE_FLAG_NONE,
                    NodeMask: 0,
                };
                let queue: ID3D12CommandQueue = device
                    .CreateCommandQueue(&qdesc)
                    .map_err(|e| format!("CreateCommandQueue: {e}"))?;

                let mut allocators = Vec::with_capacity(list_count);
                let mut lists = Vec::with_capacity(list_count);
                for _ in 0..list_count {
                    let alloc: ID3D12CommandAllocator = device
                        .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)
                        .map_err(|e| format!("CreateCommandAllocator: {e}"))?;
                    let list: ID3D12GraphicsCommandList = device
                        .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None)
                        .map_err(|e| format!("CreateCommandList: {e}"))?;
                    list.Close().map_err(|e| format!("Close: {e}"))?;
                    allocators.push(alloc);
                    lists.push(list);
                }

                let fence: ID3D12Fence = device
                    .CreateFence(0, D3D12_FENCE_FLAG_NONE)
                    .map_err(|e| format!("CreateFence: {e}"))?;
                let fence_event = CreateEventW(None, false, false, None)
                    .map_err(|e| format!("CreateEventW: {e}"))?;

                let res_desc = D3D12_RESOURCE_DESC {
                    Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                    Alignment: 0,
                    Width: upload_size as u64,
                    Height: 1,
                    DepthOrArraySize: 1,
                    MipLevels: 1,
                    Format: DXGI_FORMAT_UNKNOWN,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                    Flags: D3D12_RESOURCE_FLAG_NONE,
                };

                let mut rebar_enabled = false;
                let upload_buf: ID3D12Resource = if prefer_rebar {
                    let hp = D3D12_HEAP_PROPERTIES {
                        Type: D3D12_HEAP_TYPE_GPU_UPLOAD,
                        ..Default::default()
                    };
                    let mut out: Option<ID3D12Resource> = None;
                    if device
                        .CreateCommittedResource(
                            &hp,
                            D3D12_HEAP_FLAG_NONE,
                            &res_desc,
                            D3D12_RESOURCE_STATE_COMMON,
                            None,
                            &mut out,
                        )
                        .is_ok()
                    {
                        rebar_enabled = true;
                        out.unwrap()
                    } else {
                        let hp = D3D12_HEAP_PROPERTIES {
                            Type: D3D12_HEAP_TYPE_UPLOAD,
                            ..Default::default()
                        };
                        let mut out: Option<ID3D12Resource> = None;
                        device
                            .CreateCommittedResource(
                                &hp,
                                D3D12_HEAP_FLAG_NONE,
                                &res_desc,
                                D3D12_RESOURCE_STATE_GENERIC_READ,
                                None,
                                &mut out,
                            )
                            .map_err(|e| format!("CreateCommittedResource(UPLOAD): {e}"))?;
                        out.unwrap()
                    }
                } else {
                    let hp = D3D12_HEAP_PROPERTIES {
                        Type: D3D12_HEAP_TYPE_UPLOAD,
                        ..Default::default()
                    };
                    let mut out: Option<ID3D12Resource> = None;
                    device
                        .CreateCommittedResource(
                            &hp,
                            D3D12_HEAP_FLAG_NONE,
                            &res_desc,
                            D3D12_RESOURCE_STATE_GENERIC_READ,
                            None,
                            &mut out,
                        )
                        .map_err(|e| format!("CreateCommittedResource(UPLOAD): {e}"))?;
                    out.unwrap()
                };

                let mut mapped: *mut std::ffi::c_void = ptr::null_mut();
                let zero_range = D3D12_RANGE { Begin: 0, End: 0 };
                upload_buf
                    .Map(0, Some(&zero_range), Some(&mut mapped))
                    .map_err(|e| format!("Map: {e}"))?;

                let def_hp = D3D12_HEAP_PROPERTIES {
                    Type: D3D12_HEAP_TYPE_DEFAULT,
                    ..Default::default()
                };
                let mut def_out: Option<ID3D12Resource> = None;
                device
                    .CreateCommittedResource(
                        &def_hp,
                        D3D12_HEAP_FLAG_NONE,
                        &res_desc,
                        D3D12_RESOURCE_STATE_COMMON,
                        None,
                        &mut def_out,
                    )
                    .map_err(|e| format!("CreateCommittedResource(DEFAULT): {e}"))?;
                let default_buf = def_out.unwrap();

                Ok(Self {
                    adapter_name: chosen_name,
                    rebar_enabled,
                    device,
                    queue,
                    allocators,
                    lists,
                    fence,
                    fence_event,
                    fence_value: 0,
                    upload_buf,
                    upload_ptr: mapped as *mut u8,
                    upload_size,
                    default_buf,
                })
            }
        }

        pub fn upload_ptr(&self) -> *mut u8 {
            self.upload_ptr
        }

        pub fn upload_size(&self) -> usize {
            self.upload_size
        }

        /// Records `copy_regions` across `num_lists` command lists, submits them,
        /// waits for completion, and resets allocators (returns `(submit_us, reset_us, gpu_wait_us)`).
        pub fn submit_and_wait(&mut self, copy_bytes: usize, num_lists: usize) -> (u64, u64, u64) {
            let n = num_lists.min(self.lists.len()).max(1);
            let per_list = (copy_bytes / n).min(self.upload_size);

            let t_reset = Instant::now();
            unsafe {
                for i in 0..n {
                    let _ = self.allocators[i].Reset();
                    let _ = self.lists[i].Reset(&self.allocators[i], None);
                }
            }
            let reset_us = t_reset.elapsed().as_micros() as u64;

            let t_sub = Instant::now();
            unsafe {
                let mut cmd_lists: Vec<Option<ID3D12CommandList>> = Vec::with_capacity(n);
                for i in 0..n {
                    if per_list > 0 {
                        let off = ((i * per_list) % (self.upload_size.saturating_sub(per_list).max(1))) as u64;
                        self.lists[i].CopyBufferRegion(&self.default_buf, off, &self.upload_buf, off, per_list as u64);
                    }
                    let _ = self.lists[i].Close();
                    cmd_lists.push(Some(self.lists[i].cast().unwrap()));
                }
                self.queue.ExecuteCommandLists(&cmd_lists);
                self.fence_value += 1;
                let _ = self.queue.Signal(&self.fence, self.fence_value);
            }
            let submit_us = t_sub.elapsed().as_micros() as u64;

            let t_wait = Instant::now();
            unsafe {
                if self.fence.GetCompletedValue() < self.fence_value {
                    let _ = self.fence.SetEventOnCompletion(self.fence_value, self.fence_event);
                    WaitForSingleObject(self.fence_event, INFINITE);
                }
            }
            let wait_us = t_wait.elapsed().as_micros() as u64;
            (submit_us, reset_us, wait_us)
        }
    }

    impl Drop for D3D12Host {
        fn drop(&mut self) {
            unsafe {
                self.upload_buf.Unmap(0, None);
                let _ = CloseHandle(self.fence_event);
            }
        }
    }
}
