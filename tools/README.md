# Debugging, Monitoring & Paired A/B Testing Tools for D3D12-host-runtime

All scripts here are standalone (Python 3 stdlib / PowerShell 5.1+) and operate strictly on unwrapped `%LOCALAPPDATA%\victory\logs\D3D12-host-runtime-play-*.log` files and live Windows telemetry.

## 1. Paired A/B Log Comparator (`compare_ab_logs.py`)
Filters strictly to 3D gameplay ticks (`draws >= 1000`, never capped at `< 20 fps`), extracts `fps`, `frame_ms`, `prep_ms`, `ww_ask`, `WW_low`, `WW_high`, `steps_ms`, `refr_ms`, `copies_ms`, `copies_MB`, `card_ms`, `rb_ms`, `heaps_wait`, `tex_ww`, `L0_DMA`, 3D warnings/errors, and detects `> 5 ms` `WW_high` kernel VAD-lock spikes.
```bash
python3 tools/compare_ab_logs.py base.log opt.log --label-a BASE --label-b OPT
```

## 2. Bottleneck & Diagnostics Log Parser (`parse_diag.py`)
Works on both `--release` and `--profile diag --features diagnostics` logs. Outputs 3D summary, top-6 worst ticks, `WW_low`/`WW_high` VAD-lock spike counts, descriptor sync counts, raw twins/frame, `copystat`, `slow()`, and `mem_audit`.
```bash
python3 tools/parse_diag.py D3D12-host-runtime-play.log
```

## 3. Back-to-Back Paired A/B Runner (`run_paired_ab.ps1`)
Runs Arm A and Arm B back-to-back with the **same `runtime.exe` binary and same warm shader cache**, detects entry into 3D via `draws/frame >= 1000`, captures PNG verification screenshots, and prints the exact `compare_ab_logs.py` command.
```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File tools\run_paired_ab.ps1 `
  -VictoryExe "C:\path\to\runtime.exe" `
  -GameExe "C:\path\to\target_workload.exe" `
  -CacheDir "C:\temp\v3003_cache" `
  -ArmAFlags @("VICTORY_DESC_MIRROR_CAP=0","VICTORY_SOFT_BATCH=0") `
  -ArmBFlags @("VICTORY_DESC_MIRROR_CAP=1","VICTORY_SOFT_BATCH=1") `
  -RunSec3D 45
```

## 4. 2-Second Hardware & DXGI VRAM Monitor (`run_hw_monitor_bench.ps1`)
Logs every 2 seconds to CSV: `nvidia-smi` (`gpu_util`, `mem_ctrl`, `vram_used_mib`, `power_w`, `temp_c`, `gr_clock_mhz`), per-PID DXGI Dedicated/Shared VRAM counters, process Working Set / Commit / CPU time, free RAM, window responsiveness, and periodic screenshots.

## 5. 2-Second Win32 / D3D12 Silicon Digital Twins (`src/sim_001..sim_013_*.rs`)
Build & run on Windows (`cargo run --release -- sim008`, `sim010`, `sim011`, `sim012`, `sim013`, etc.) to verify Win32 `GetWriteWatch` / `VirtualProtect` / `VEH` / `OpenExistingHeapFromAddress1` / ReBAR `GPU_UPLOAD` ideas with `missed_writes == 0` in 2 seconds before touching emulator code.
