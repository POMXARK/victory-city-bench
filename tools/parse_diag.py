#!/usr/bin/env python3
"""Parse D3D12-host-runtime --release or --features diagnostics logs into a ranked bottleneck report.

Usage:
  python3 parse_diag.py <D3D12-host-runtime-play.log> [--min-draws 1000]
"""
import argparse
import re
import statistics
from datetime import datetime

RE_ANSI = re.compile(r"\x1b\[[0-9;]*m")
RE_TS = re.compile(r"(\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}\.\d+Z)")
RE_FRAME = re.compile(
    r"([0-9.]+) fps, ([0-9.]+) ms/frame "
    r"\(([0-9.]+) preparing: copies ([0-9.]+) ms ([0-9.]+) MB, textures ([0-9.]+) ms ([0-9.]+) MB; "
    r"([0-9.]+) on the GPU; ([0-9.]+) copying back ([0-9.]+) MB\), (\d+) draws/frame"
)
RE_HEAP = re.compile(r"heap buffers ([0-9.]+) passes ([0-9.]+) ms")
RE_TEX_REF = re.compile(r"texture refreshes per frame, all threads: ([0-9.]+) ms.*?([0-9.]+) ms asking the write watch")
RE_BAKE = re.compile(r"(\d+) before bakes \((\d+) ms\)")
RE_DESC = re.compile(r"(\d+) slots looked at, ([0-9.]+) whose record was new")
RE_TWINS = re.compile(r"raw twins of buffer views made per frame.*?: (\d+)")
RE_SEND = re.compile(r"bytes of submissions' own sent up per frame.*?: ([0-9.]+) MB in (\d+) runs, (\d+) words.*?([0-9.]+) ms")
RE_WW = re.compile(r"WW_low ([0-9.]+) ms \((\d+) calls\), WW_high ([0-9.]+) ms \((\d+) calls\)")


def parse_ts(line):
    m = RE_TS.search(line)
    return datetime.fromisoformat(m.group(1).replace("Z", "+00:00")).timestamp() if m else None


def main():
    ap = argparse.ArgumentParser(description="Parse D3D12-host-runtime play/diag logs.")
    ap.add_argument("log", help="Path to D3D12-host-runtime-play-*.log")
    ap.add_argument("--min-draws", type=int, default=1000)
    args = ap.parse_args()

    t0 = None
    frames, tex_ref, tex_ww, bakes, desc_slots, raw_twins, send_ms = [], [], [], [], [], [], []
    ww_low, ww_high = [], []
    mem_audits, errors, slow_lines, copystat_lines = [], [], [], []
    first_binds = 0

    with open(args.log, errors="ignore") as f:
        for raw in f:
            line = RE_ANSI.sub("", raw).strip()
            ts = parse_ts(line)
            if ts is not None and t0 is None:
                t0 = ts
            el = (ts - t0) if (ts is not None and t0 is not None) else 0.0

            if "unhandled exception" in line or "device removed" in line.lower() or " ERROR " in line:
                errors.append((el, line[:220]))
            if "first bind pipeline" in line:
                first_binds += 1
            if "mem_audit " in line:
                mem_audits.append((el, line.split("mem_audit ", 1)[1]))
            if "copystat" in line.lower() or ("asking the write watch" in line and "ms" in line and ("record:" in line.lower() or "dynamic" in line.lower())):
                copystat_lines.append((el, line))
            if "slow" in line.lower() and "ms" in line and "victory_gpu::" in line:
                slow_lines.append((el, line[:220]))

            if m := RE_WW.search(line):
                ww_low.append((el, float(m.group(1)), int(m.group(2))))
                ww_high.append((el, float(m.group(3)), int(m.group(4))))

            if m := RE_FRAME.search(line):
                draws = int(m.group(11))
                if draws >= args.min_draws:
                    hm = RE_HEAP.search(line)
                    frames.append({
                        "el": el, "fps": float(m.group(1)), "frame": float(m.group(2)),
                        "prep": float(m.group(3)), "copies": float(m.group(4)), "copies_mb": float(m.group(5)),
                        "tex": float(m.group(6)), "gpu": float(m.group(8)), "back": float(m.group(9)),
                        "draws": draws, "heap": float(hm.group(2)) if hm else 0.0,
                    })
                continue

            if m := RE_TEX_REF.search(line):
                tex_ref.append(float(m.group(1)))
                tex_ww.append(float(m.group(2)))
            if m := RE_BAKE.search(line):
                if int(m.group(1)) > 0:
                    bakes.append((el, int(m.group(1)), int(m.group(2))))
            if m := RE_DESC.search(line):
                desc_slots.append((int(m.group(1)), float(m.group(2))))
            if m := RE_TWINS.search(line):
                raw_twins.append(int(m.group(1)))
            if m := RE_SEND.search(line):
                send_ms.append((float(m.group(1)), float(m.group(4))))

    print(f"=== DIAG/PERF REPORT: {args.log} ===")
    print(f"3D samples (draws>={args.min_draws})={len(frames)} | Errors={len(errors)} | PSO first_bind={first_binds} | Bake stalls={len(bakes)}")
    if errors:
        for el, msg in errors[:8]:
            print(f"  ERR t={el:5.0f}s {msg}")

    if frames:
        med = lambda k: statistics.median([r[k] for r in frames])
        print(
            f"\nALL 3D (n={len(frames)}): FPS p50={med('fps'):4.1f} | Frame p50={med('frame'):5.1f} ms "
            f"(min {min(r['frame'] for r in frames):4.1f} / max {max(r['frame'] for r in frames):5.1f}) | "
            f"Prep={med('prep'):5.1f} [copies={med('copies'):4.1f} ({med('copies_mb'):4.1f}MB) tex={med('tex'):3.1f} heap={med('heap'):4.1f}] | "
            f"GPU={med('gpu'):4.1f} | back={med('back'):4.1f} | draws={med('draws'):5.0f}"
        )
        print("\n--- TOP 6 WORST 3D TICKS ---")
        for r in sorted(frames, key=lambda x: -x["frame"])[:6]:
            print(
                f"  t={r['el']:5.0f}s {r['fps']:4.1f} fps | {r['frame']:5.1f} ms | prep={r['prep']:5.1f} "
                f"(cop={r['copies']:4.1f}/{r['copies_mb']:4.1f}MB, tex={r['tex']:3.1f}) | "
                f"gpu={r['gpu']:4.1f} | back={r['back']:4.1f} | draws={r['draws']}"
            )

    print("\n--- SUBSYSTEMS ---")
    if ww_low:
        wl = [x[1] for x in ww_low]
        wh = [x[1] for x in ww_high]
        spikes = sum(1 for v in wh if v > 5.0)
        print(f"  WW_low  (n={len(wl)}): p50={statistics.median(wl):.2f} ms (min={min(wl):.2f}, max={max(wl):.2f})")
        print(f"  WW_high (n={len(wh)}): p50={statistics.median(wh):.2f} ms (min={min(wh):.2f}, max={max(wh):.2f}) | >5ms VAD-lock spikes={spikes}/{len(wh)}")
    if tex_ref:
        print(f"  tex refreshes: p50={statistics.median(tex_ref):.1f} ms | write-watch p50={statistics.median(tex_ww):.1f} ms")
    if desc_slots:
        print(f"  descriptor sync: p50 looked={statistics.median(x[0] for x in desc_slots):.0f} slots/f, new={statistics.median(x[1] for x in desc_slots):.0f}")
    if raw_twins:
        print(f"  raw twins/frame: p50={statistics.median(raw_twins):.0f} max={max(raw_twins)}")
    if send_ms:
        print(f"  send_own take: p50={statistics.median(x[0] for x in send_ms):.1f} MB in {statistics.median(x[1] for x in send_ms):.2f} ms")
    if slow_lines:
        print(f"\n--- SLOW / STUTTER LOGS (last 8 of {len(slow_lines)}) ---")
        for el, msg in slow_lines[-8:]:
            print(f"  t={el:5.0f}s {msg}")
    if copystat_lines:
        print(f"\n--- COPYSTAT (last 6 of {len(copystat_lines)}) ---")
        for el, msg in copystat_lines[-6:]:
            print(f"  t={el:5.0f}s {msg[:240]}")
    if mem_audits:
        print(f"\n--- MEM_AUDIT (last 4 of {len(mem_audits)}) ---")
        for el, msg in mem_audits[-4:]:
            print(f"  t={el:5.0f}s {msg}")


if __name__ == "__main__":
    main()
