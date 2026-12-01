#!/usr/bin/env python3
"""Strict 3D-only paired A/B log comparator for D3D12-host-runtime play logs.

Usage:
  python3 compare_ab_logs.py <base.log> <opt.log> [--label-a BASE] [--label-b OPT] [--min-draws 1000]
"""
import argparse
import re
import statistics
import sys

ANSI_RE = re.compile(r"\x1b\[[0-9;]*m")
FPS_RE = re.compile(
    r"(\d{2}:\d{2}:\d{2})\.\d+Z.*?"
    r"(\d+\.\d+)\s+fps,\s+(\d+\.\d+)\s+ms/frame\s+"
    r"\((\d+\.\d+)\s+preparing:\s+copies\s+(\d+\.\d+)\s+ms\s+(\d+\.\d+)\s+MB,\s+"
    r"textures\s+(\d+\.\d+)\s+ms\s+(\d+\.\d+)\s+MB;\s+"
    r"(\d+\.\d+)\s+on the GPU;\s+(\d+\.\d+)\s+copying back\s+(\d+\.\d+)\s+MB\),\s+"
    r"(\d+)\s+draws/frame"
)


def p75(arr):
    if not arr:
        return 0.0
    s = sorted(arr)
    return s[int(0.75 * (len(s) - 1))]


def med(arr):
    return statistics.median(arr) if arr else 0.0


def parse_log(path, min_draws=1000):
    raw_lines = open(path, errors="replace").read().splitlines()
    lines = [ANSI_RE.sub("", l) for l in raw_lines]

    blocks = []
    cur = []
    for i, l in enumerate(lines):
        cur.append(l)
        m = FPS_RE.search(l)
        if m:
            draws = int(m.group(12))
            blocks.append((i, draws, m, cur[-45:]))
            cur = []

    b3d = [b for b in blocks if b[1] >= min_draws]
    if not b3d:
        return None

    def get_metric(regex):
        r = re.compile(regex)
        out = []
        for b in b3d:
            for bl in b[3]:
                mm = r.search(bl)
                if mm:
                    out.append(float(mm.group(1)))
                    break
        return out

    first_idx = b3d[0][0]
    warns_3d = sum(1 for l in lines[first_idx:] if " WARN " in l or " ERROR " in l)
    errors_all = sum(1 for l in lines if " ERROR " in l)

    # Also capture 1-second WW_low / WW_high breakdown if present
    ww_re = re.compile(
        r"WW_low\s+([\d.]+)\s+ms\s+\((\d+)\s+calls\),\s+WW_high\s+([\d.]+)\s+ms\s+\((\d+)\s+calls\)"
    )
    ww_low_1s, ww_hi_1s = [], []
    for l in lines[first_idx:]:
        wm = ww_re.search(l)
        if wm:
            ww_low_1s.append(float(wm.group(1)))
            ww_hi_1s.append(float(wm.group(3)))

    return {
        "n": len(b3d),
        "fps": [float(b[2].group(2)) for b in b3d],
        "frame_ms": [float(b[2].group(3)) for b in b3d],
        "prep_ms": [float(b[2].group(4)) for b in b3d],
        "copies_ms": [float(b[2].group(5)) for b in b3d],
        "copies_mb": [float(b[2].group(6)) for b in b3d],
        "tex_ms": [float(b[2].group(7)) for b in b3d],
        "gpu_ms": [float(b[2].group(9)) for b in b3d],
        "rb_ms": [float(b[2].group(10)) for b in b3d],
        "draws": [b[1] for b in b3d],
        "sub_total": get_metric(r"the submitting thread:\s+([\d.]+)\s+ms in its submissions"),
        "ww_ask": get_metric(r"submissions:\s+([\d.]+)\s+asking the write watch"),
        "ww_low": get_metric(r"WW_low\s+([\d.]+)\s+ms"),
        "ww_high": get_metric(r"WW_high\s+([\d.]+)\s+ms"),
        "steps_ms": get_metric(r"flights' writes,\s+([\d.]+)\s+in the lists' steps"),
        "refr_ms": get_metric(r"lists' steps \(refreshes\s+([\d.]+)\s+in"),
        "card_ms": get_metric(r"snapshots,\s+([\d.]+)\s+for copies in the card's memory"),
        "heaps_wait": get_metric(r"the submitting thread waited\s+([\d.]+)\s+ms"),
        "tex_all": get_metric(r"texture refreshes per frame, all threads:\s+([\d.]+)\s+ms"),
        "tex_ww": get_metric(r"another thread is refreshing,\s+([\d.]+)\s+ms asking the write watch"),
        "run_def": get_metric(r"run_deferred\s+([\d.]+)\s+ms"),
        "prelude": get_metric(r"prelude_rec\s+([\d.]+)\s+ms"),
        "l0_mb": get_metric(r"L0_DMA\s+([\d.]+)\s+MB"),
        "ww_low_1s": ww_low_1s,
        "ww_hi_1s": ww_hi_1s,
        "warns_3d": warns_3d,
        "errors_all": errors_all,
        "timeline": [
            (
                b[2].group(1),
                float(b[2].group(2)),
                float(b[2].group(3)),
                float(b[2].group(4)),
                float(b[2].group(5)),
                float(b[2].group(6)),
                float(b[2].group(10)),
                b[1],
            )
            for b in b3d
        ],
    }


def main():
    ap = argparse.ArgumentParser(description="Compare two D3D12-host-runtime play logs (3D-only).")
    ap.add_argument("log_a", help="Baseline log path")
    ap.add_argument("log_b", help="Candidate log path")
    ap.add_argument("--label-a", default="BASE")
    ap.add_argument("--label-b", default="OPT")
    ap.add_argument("--min-draws", type=int, default=1000)
    args = ap.parse_args()

    a = parse_log(args.log_a, args.min_draws)
    b = parse_log(args.log_b, args.min_draws)
    if not a or not b:
        print("ERROR: no 3D ticks found above --min-draws threshold", file=sys.stderr)
        sys.exit(1)

    print(
        f"{'Metric':14s} | {args.label_a + ' med (p75)':20s} | {args.label_b + ' med (p75)':20s} | "
        f"{'Delta med':15s} | {'Delta p75':9s}"
    )
    print("-" * 90)
    keys = [
        "fps", "frame_ms", "prep_ms", "sub_total", "ww_ask", "ww_low", "ww_high",
        "steps_ms", "refr_ms", "copies_ms", "copies_mb", "card_ms", "rb_ms",
        "heaps_wait", "tex_all", "tex_ww", "run_def", "prelude", "l0_mb", "draws",
    ]
    for k in keys:
        if not a[k] and not b[k]:
            continue
        ma, pa = med(a[k]), p75(a[k])
        mb, pb = med(b[k]), p75(b[k])
        d = mb - ma
        dp = pb - pa
        pct = (d / ma * 100.0) if ma else 0.0
        print(f"{k:14s} | {ma:8.2f} ({pa:8.2f}) | {mb:8.2f} ({pb:8.2f}) | {d:+7.2f} ({pct:+5.1f}%) | {dp:+8.2f}")

    for lbl, x in [(args.label_a, a), (args.label_b, b)]:
        hi_spikes = sum(1 for v in x["ww_hi_1s"] if v > 5.0)
        print(
            f"\n{lbl:8s}: n={x['n']} ticks | frame min/max={min(x['frame_ms']):.1f}/{max(x['frame_ms']):.1f} ms "
            f"| 3D warns={x['warns_3d']} | errors={x['errors_all']}"
            + (f" | 1s WW_hi>5ms spikes={hi_spikes}/{len(x['ww_hi_1s'])}" if x["ww_hi_1s"] else "")
        )
        for ts, fps, fms, prep, cop, mb, rb, drw in x["timeline"]:
            print(
                f"  {ts} | {fps:4.1f} fps | {fms:5.1f} ms | prep {prep:5.1f} | "
                f"cop {cop:4.1f} ({mb:4.1f} MB) | rb {rb:4.1f} | draws {drw:4d}"
            )


if __name__ == "__main__":
    main()
