fn main() {
    #[cfg(target_os = "windows")]
    {
        // Export Microsoft DirectX 12 Agility SDK symbols so d3d12.dll loads
        // .\D3D12\D3D12Core.dll (SDK 614) and enables D3D12_HEAP_TYPE_GPU_UPLOAD (ReBAR).
        println!("cargo:rustc-link-arg=/EXPORT:D3D12SDKVersion,DATA");
        println!("cargo:rustc-link-arg=/EXPORT:D3D12SDKPath,DATA");
    }
}
