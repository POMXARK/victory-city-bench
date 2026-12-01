#!/usr/bin/env python3
"""
Fast zero-dependency structural indexer for D3D12-host-runtime Rust crates.
Generates up-to-date Markdown anchors (replaces fragile vector RAG):
  - docs/CODEBASE_MAP.md   (hot pipelines, file map, key symbols)
  - docs/VICTORY_FLAGS.md  (all VICTORY_* switches -> file:line + doc summary)
  - docs/LOCK_ORDER.md     (lock hierarchy invariants + static Mutex/RwLock census)

Usage:
  python3 tools/build_code_index.py <path-to-victory-repo> [--out <docs-dir>]
"""

import argparse
import os
import re
import subprocess
from collections import defaultdict
from pathlib import Path

FLAG_RE = re.compile(r'"(VICTORY_[A-Z0-9_]+)"')
LOCK_RE = re.compile(
    r'^\s*(?:pub(?:\([^)]*\))?\s+)?static\s+([A-Z0-9_]+)\s*:\s*(.+)$'
)
FN_RE = re.compile(
    r'^\s*(?:pub(?:\([^)]*\))?\s+)?(?:unsafe\s+)?(?:async\s+)?fn\s+([a-zA-Z0-9_]+)\s*[<(]'
)
STRUCT_RE = re.compile(
    r'^\s*(?:pub(?:\([^)]*\))?\s+)?(?:struct|enum)\s+([A-Z][a-zA-Z0-9_]*)'
)
IMPL_RE = re.compile(
    r'^\s*(?:unsafe\s+)?impl(?:<[^>]*>)?\s+(?:[A-Za-z0-9_:<>]+\s+for\s+)?([A-Z][A-Za-z0-9_]*)'
)
CALL_RE = re.compile(r'\b([a-z][a-z0-9_]{2,})\s*\(')
TIMER_RE = re.compile(r'\b((?:STEPS_SPLIT|SEND_SPLIT|SPLIT|PREPARING|FLUSHES|SEND_STATS|L0_DMA_STATS)\[\d+\])')

HOT_GRAPH_FILES = (
    "crates/victory-gpu/src/host.rs",
    "crates/victory-gpu/src/host/send.rs",
    "crates/victory-gpu/src/host/card_steps.rs",
    "crates/victory-gpu/src/shadow.rs",
    "crates/victory-gpu/src/watch.rs",
    "crates/victory-gpu/src/descriptor.rs",
    "crates/victory-gpu/src/descriptor/host.rs",
    "crates/victory-gpu/src/texture.rs",
    "crates/victory-gpu/src/inplace.rs",
    "crates/victory-gpu/src/titlewrite.rs",
    "crates/victory-gpu/src/pool.rs",
    "crates/victory-hle/src/modules/xmem.rs",
)

NOISE_CALLS = {
    "new", "get", "set", "len", "push", "pop", "clear", "clone", "drop", "lock",
    "read", "write", "iter", "into", "from", "take", "swap", "min", "max",
    "load", "store", "fetch_add", "fetch_sub", "unwrap", "unwrap_or", "unwrap_or_else",
    "expect", "is_empty", "is_some", "is_none", "map", "filter", "collect",
    "extend", "reserve", "drain", "retain", "insert", "remove", "contains",
    "entry", "copied", "cloned", "as_ref", "as_mut", "as_ptr", "as_slice",
    "saturating_add", "saturating_sub", "wrapping_add", "checked_add",
    "elapsed", "now", "as_nanos", "as_micros", "as_millis", "format", "format_args",
    "some", "none", "ok", "err", "default", "cast", "with_capacity", "sort_unstable",
    "dedup", "enumerate", "zip", "chain", "any", "all", "find", "count", "sum",
    "into_iter", "iter_mut", "get_mut", "first", "last", "next", "peek",
    "assert", "assert_eq", "assert_ne", "debug", "info", "warn", "error", "trace",
}


def strip_code_line(line: str) -> str:
    """Remove // comments and string literals for lightweight brace/call scanning."""
    s = re.sub(r'"(?:\\.|[^"\\])*"', '""', line)
    idx = s.find("//")
    return s[:idx] if idx != -1 else s


def extract_methods_graph(repo: Path, known_locks: set[str]) -> list[dict]:
    """Parse methods in HOT_GRAPH_FILES with impl owner, /// doc, locks, timers, flags, calls."""
    methods: list[dict] = []
    for rel in HOT_GRAPH_FILES:
        p = repo / rel
        if not p.exists():
            continue
        lines = p.read_text(encoding="utf-8", errors="ignore").splitlines()
        short_rel = rel.replace("crates/", "")
        depth = 0
        impl_stack: list[tuple[int, str]] = []
        cfg_test_depth: int | None = None
        pending_cfg_test = False

        i = 0
        n = len(lines)
        while i < n:
            raw = lines[i]
            stripped = raw.strip()
            clean = strip_code_line(raw)
            opens = clean.count("{")
            closes = clean.count("}")

            if stripped == "#[cfg(test)]":
                pending_cfg_test = True
                i += 1
                continue

            if cfg_test_depth is not None:
                depth += opens - closes
                if depth <= cfg_test_depth:
                    cfg_test_depth = None
                i += 1
                continue

            if pending_cfg_test and (stripped.startswith("mod ") or stripped.startswith("fn ")):
                if opens > closes:
                    cfg_test_depth = depth
                    depth += opens - closes
                pending_cfg_test = False
                i += 1
                continue
            elif pending_cfg_test and not stripped.startswith("#[") and stripped:
                pending_cfg_test = False

            im = IMPL_RE.match(raw)
            if im and not stripped.startswith("//"):
                impl_stack.append((depth, im.group(1)))

            fm = FN_RE.match(raw)
            if fm and not stripped.startswith("//") and depth <= (impl_stack[-1][0] + 1 if impl_stack else 1):
                fn_name = fm.group(1)
                owner = impl_stack[-1][1] if impl_stack and depth > impl_stack[-1][0] else ""
                doc = extract_doc_above(lines, i, max_back=14)
                start_line = i + 1
                fn_depth = depth
                body_lines = [raw]
                cur_depth = depth + opens - closes
                j = i + 1
                # Capture signature + body until closing brace returns to fn_depth
                saw_open = opens > 0
                while j < n and (not saw_open or cur_depth > fn_depth):
                    bl = lines[j]
                    bc = strip_code_line(bl)
                    o2, c2 = bc.count("{"), bc.count("}")
                    if o2 > 0:
                        saw_open = True
                    cur_depth += o2 - c2
                    body_lines.append(bl)
                    if not saw_open and ";" in bc:
                        break
                    j += 1
                body_text = "\n".join(body_lines)
                body_len = len(body_lines)

                locks_used = sorted({tok for tok in re.findall(r'\b[A-Z][A-Z0-9_]{2,}\b', body_text) if tok in known_locks})
                flags_used = sorted(set(FLAG_RE.findall(body_text)))
                timers_used = sorted(set(TIMER_RE.findall(body_text)))
                raw_calls = {
                    m.group(1)
                    for m in CALL_RE.finditer(body_text)
                    if m.group(1) != fn_name and m.group(1) not in NOISE_CALLS
                }

                methods.append(
                    {
                        "file": short_rel,
                        "line": start_line,
                        "span": body_len,
                        "owner": owner,
                        "name": fn_name,
                        "qual": f"{owner}::{fn_name}" if owner else fn_name,
                        "doc": doc,
                        "locks": locks_used,
                        "flags": flags_used,
                        "timers": timers_used,
                        "raw_calls": raw_calls,
                    }
                )
                depth = cur_depth
                while impl_stack and depth <= impl_stack[-1][0]:
                    impl_stack.pop()
                i = j
                continue

            depth += opens - closes
            while impl_stack and depth <= impl_stack[-1][0]:
                impl_stack.pop()
            i += 1

    # Resolve internal call graph among indexed methods (unique or hot-file match)
    by_name: dict[str, list[dict]] = defaultdict(list)
    for m in methods:
        by_name[m["name"]].append(m)

    callers: dict[tuple[str, int], set[str]] = defaultdict(set)
    for m in methods:
        resolved_calls = []
        for cname in sorted(m["raw_calls"]):
            targets = by_name.get(cname)
            if not targets or len(targets) > 4:
                continue
            # Prefer same-file target, else include distinct qualified names
            same = [t for t in targets if t["file"] == m["file"]]
            chosen = same if same else targets
            for t in chosen:
                if (t["file"], t["line"]) == (m["file"], m["line"]):
                    continue
                resolved_calls.append(t["qual"])
                callers[(t["file"], t["line"])].add(m["qual"])
        m["calls"] = sorted(set(resolved_calls))[:8]
    for m in methods:
        m["called_by"] = sorted(callers[(m["file"], m["line"])])[:8]
    return methods


def git_head(repo: Path) -> str:
    try:
        r = subprocess.run(
            ["git", "-C", str(repo), "rev-parse", "--short", "HEAD"],
            capture_output=True,
            text=True,
            check=True,
        )
        return r.stdout.strip()
    except Exception:
        return "unknown"


def extract_doc_above(lines: list[str], idx: int, max_back: int = 18) -> str:
    docs = []
    i = idx - 1
    steps = 0
    while i >= 0 and steps < max_back:
        s = lines[i].strip()
        if s.startswith("///"):
            docs.append(s[3:].strip())
        elif docs:
            break
        elif s.startswith("}"):
            break
        i -= 1
        steps += 1
    if not docs:
        return ""
    text = " ".join(reversed(docs))
    text = re.sub(r"\s+", " ", text)
    return text[:130] + ("..." if len(text) > 130 else "")


def infer_default(line: str, context: str) -> str:
    c = line + " " + context
    if 'toggled!(' in line or 'is_none_or(|v| v != "0")' in c or 'map_or(true' in c:
        return "ON (`=0` off)"
    if 'asked_for!(' in line or 'switch::on(' in line or 'is_some_and(|v| v == "1")' in c:
        return "OFF (`=1` on)"
    m = re.search(r"unwrap_or\(([^)]+)\)", c)
    if m:
        return f"default `{m.group(1).strip()}`"
    return "see code"


def scan_repo(repo: Path):
    crates_dir = repo / "crates"
    file_stats = []
    flags: dict[str, list[tuple[str, int, str, str]]] = defaultdict(list)
    locks: dict[str, list[tuple[str, int, str, str]]] = defaultdict(list)
    hot_fns: dict[str, list[tuple[int, str]]] = defaultdict(list)

    for root, _, files in os.walk(crates_dir):
        for fn in sorted(files):
            if not fn.endswith(".rs"):
                continue
            p = Path(root) / fn
            rel = p.relative_to(repo).as_posix()
            try:
                text = p.read_text(encoding="utf-8", errors="ignore")
            except OSError:
                continue
            lines = text.splitlines()
            file_stats.append((len(lines), rel))

            in_cfg_test = False
            for idx, line in enumerate(lines):
                if line.strip() == "#[cfg(test)]":
                    in_cfg_test = True
                if in_cfg_test and rel.count("tests") == 0 and idx > len(lines) * 0.65:
                    # Keep scanning flags/locks outside bottom unit-test module
                    pass

                # Flags (skip pure comments/docs unless actual lookup)
                stripped = line.strip()
                if not stripped.startswith("//") and "VICTORY_" in line:
                    for m in FLAG_RE.finditer(line):
                        flag = m.group(1)
                        # Prefer definition sites (env::var, toggled!, asked_for!, switch::on)
                        is_def = any(
                            k in line
                            for k in (
                                "env::var",
                                "toggled!",
                                "asked_for!",
                                "switch::on",
                                "ab::pick",
                                "ab::bit",
                                "num(",
                            )
                        )
                        ctx = " ".join(lines[idx : min(idx + 3, len(lines))])
                        doc = extract_doc_above(lines, idx) if is_def else ""
                        dflt = infer_default(line, ctx) if is_def else ""
                        flags[flag].append((rel, idx + 1, dflt if is_def else "ref", doc))

                # Static synchronization primitives
                lm = LOCK_RE.match(line)
                if lm:
                    name, ty = lm.group(1), lm.group(2)
                    if any(k in ty for k in ("Mutex", "RwLock", "Condvar")):
                        ty_short = ty.split("=")[0].strip()
                        doc = extract_doc_above(lines, idx, max_back=5)
                        locks[rel].append((name, idx + 1, ty_short[:70], doc))

                # Key functions in major hot files
                if rel in (
                    "crates/victory-gpu/src/host.rs",
                    "crates/victory-gpu/src/watch.rs",
                    "crates/victory-gpu/src/shadow.rs",
                    "crates/victory-gpu/src/descriptor.rs",
                    "crates/victory-gpu/src/pool.rs",
                    "crates/victory-gpu/src/titlewrite.rs",
                    "crates/victory-hle/src/modules/xmem.rs",
                ):
                    fm = FN_RE.match(line)
                    if fm and stripped.startswith("pub"):
                        hot_fns[rel].append((idx + 1, fm.group(1)))

    file_stats.sort(reverse=True)
    return file_stats, flags, locks, hot_fns


def write_outputs(repo: Path, out_dir: Path):
    out_dir.mkdir(parents=True, exist_ok=True)
    head = git_head(repo)
    file_stats, flags, locks, hot_fns = scan_repo(repo)

    # 1. CODEBASE_MAP.md
    map_lines = [
        "# D3D12-host-runtime Codebase Map (Auto-Generated Anchor)",
        "",
        f"- **Indexed HEAD:** `{head}` | **Total `.rs` files:** `{len(file_stats)}` | **Unique `VICTORY_*` flags:** `{len(flags)}`",
        "- **Regenerate after `git pull`:** `python3 tools/build_code_index.py <repo-path>`",
        "- **Companion files:** [`VICTORY_FLAGS.md`](./VICTORY_FLAGS.md) (full switch registry), [`LOCK_ORDER.md`](./LOCK_ORDER.md) (lock hierarchy & invariants).",
        "",
        "## 1. Hot Frame-Submission Pipelines (Read This Before Grepping)",
        "",
        "1. **Submission Critical Path (`crates/victory-gpu/src/host.rs`):**",
        "   - `Host::submit` -> (`VICTORY_ASK_FIRST=0` recommended on 8C) -> `watch::ask_once` -> `Batch::refresh_front` (`refresh_front_spans` -> `Shadow::nothing_new_with` -> `wide_each_scoped` -> `Shadow::update`) -> `HostList::run_deferred` (`Step::Copy`/`Fill`/`Placed`) -> `HostList::prepare_prelude` -> `record_preludes` -> `Batch::flush` -> `watch::ask_once_end` -> `shadow::take_snapshots` -> `Handoff` to `VICTORY_SUBMIT_SPLIT` sending thread (`send::send` -> `ExecuteCommandLists`).",
        "2. **Write-Watch & Page-Guard Coherency (`crates/victory-gpu/src/watch.rs`, `titlewrite.rs`):**",
        "   - `MEM_WRITE_WATCH` (`GetWriteWatch(RESET)`): `ask_once` -> `ask_run_all` -> `kernel_written` -> `cold_ww_subtract` (`1 MiB` RO chunks) -> `cold_ww_record_chunks` -> `Journal::note`.",
        "   - `MEM_MAPPED` Guards (`PAGE_READONLY` + VEH): `protect_here_striped` (`VP_STRIPE` 64 stripes -> `ARMING` -> `VirtualProtect(RO)` -> `GUARDS` commit / `reopen_striped_block` on reject) <-> VEH `on_write` (checks `ARMING` / `titlewrite::store` -> `put_beside` alias view).",
        "   - Title Alias Writes (`titlewrite.rs`): `VICTORY_COPY_BESIDE=1` (`memcpy`/`memmove`/`memset` import hooks) + `VICTORY_STORE_BESIDE=1` (VEH single-store decoder) write through alias view without calling `VirtualProtect`.",
        "3. **Host Buffer Mirrors & GPU DMA (`crates/victory-gpu/src/shadow.rs`, `host/send.rs`, `pool.rs`):**",
        "   - `Shadow::update` -> `Shadow::copy` -> `copy_mapped` -> `xmem::soft_read` (`LAZY_AT` 4 MiB bitmap + batched `LAZY.read()`).",
        "   - `Card` GPU side (`VICTORY_WC_BAR=3` smart ReBAR, `VICTORY_LOW_L0_DMA=1` GPU-RO `0xb10000` L0->L1 `CopyBufferRegion`, guarded by `card_l0_dma_allows`).",
        "   - `pool.rs`: `Pool::take_from_with_limit` (64 MiB blocks on 32 GB + 12-16 GB VRAM; 16 MiB on tight RAM/VRAM).",
        "4. **Descriptors & Bindless Textures (`crates/victory-gpu/src/descriptor.rs`, `descriptor/host.rs`, `draw.rs`):**",
        "   - `descriptor::sync_heaps` (`VICTORY_DESC_MIRROR_CAP=1` caps WW poll to `mirrored_count * step`), `VICTORY_KEEP_SHOWN` (`checked` vs `2`), `draw::State::zero_miss_output` (`VICTORY_RAYMISS_ZERO=1`, PR #2764).",
        "5. **Memory Mapping (`crates/victory-hle/src/modules/xmem.rs`):**",
        "   - `VICTORY_SOFT_VIEWS=copies` (soft page-mapping copies without OS `MapViewOfFile`), `LAZY` `BTreeMap` + `LAZY_AT` 4 MiB atomic bitmap (`VICTORY_SOFT_BATCH=1`), `PRIVATE_LOW_RES` (`0xb10000` `MEM_WRITE_WATCH`).",
        "",
        "## 2. Largest Source Files (Top 20)",
        "",
        "| Lines | File |",
        "|---:|---|",
    ]
    for ln, rel in file_stats[:20]:
        map_lines.append(f"| {ln:,} | `{rel}` |")

    map_lines.extend(["", "## 3. Public Entry-Point Functions in Core Hot Files", ""])
    for rel, fns in sorted(hot_fns.items()):
        sample = ", ".join(f"`{name}` (L{ln})" for ln, name in fns[:30])
        more = f" (+{len(fns) - 30} more)" if len(fns) > 30 else ""
        map_lines.append(f"- **`{rel}`:** {sample}{more}")

    (out_dir / "CODEBASE_MAP.md").write_text("\n".join(map_lines) + "\n", encoding="utf-8")

    # 2. VICTORY_FLAGS.md
    flag_lines = [
        "# D3D12-host-runtime `VICTORY_*` Flag Registry (Auto-Generated)",
        "",
        f"- **Indexed HEAD:** `{head}` | **Total unique flags:** `{len(flags)}`",
        "- Always check this table BEFORE inventing a new switch or writing custom code (Rule #0).",
        "",
        "| Flag | Default | Primary Location | Summary |",
        "|---|---|---|---|",
    ]
    for flag in sorted(flags.keys()):
        hits = flags[flag]
        # Prefer definition hit over reference hit
        defs = [h for h in hits if h[2] != "ref"]
        primary = defs[0] if defs else hits[0]
        rel, ln, dflt, doc = primary
        short_rel = rel.replace("crates/", "")
        doc_clean = doc.replace("|", "\\|")
        flag_lines.append(f"| `{flag}` | {dflt} | `{short_rel}:{ln}` | {doc_clean} |")

    (out_dir / "VICTORY_FLAGS.md").write_text("\n".join(flag_lines) + "\n", encoding="utf-8")

    # 3. LOCK_ORDER.md
    total_locks = sum(len(v) for v in locks.values())
    lock_lines = [
        "# D3D12-host-runtime Lock Order & Safety Invariants",
        "",
        f"- **Indexed HEAD:** `{head}` | **Static `Mutex`/`RwLock`/`Condvar` found:** `{total_locks}`",
        "",
        "## 1. Critical Lock Hierarchy & Concurrency Invariants (NEVER VIOLATE)",
        "",
        "1. **Windows Kernel `MmAddressCreationLock` (VAD Lock) — Implicit Global Lock:**",
        "   - Acquired internally by `VirtualProtect`, `GetWriteWatch`, `VirtualQuery`, `MapViewOfFile`, `UnmapViewOfFile`, `VirtualAlloc`.",
        "   - **NEVER** call `VirtualProtect` inside `GUARDS.lock()` (causes 200+ ms lock convoy -> use `VP_STRIPE` outside `GUARDS`).",
        "   - **NEVER** run `procmem` (`VICTORY_PROCESS_MEMORY=0`) or high-frequency parallel `VirtualProtect` alongside `GetWriteWatch`.",
        "   - Use `VICTORY_COPY_BESIDE=1` + `VICTORY_STORE_BESIDE=1` to bypass `VirtualProtect` on guarded guest writes.",
        "2. **`watch.rs` Striped Guarding (`VP_STRIPE` -> `ARMING` -> `GUARDS`):**",
        "   - **Order:** Acquire `VP_STRIPE[block & 63]` FIRST (in ascending stripe order if multiple), set `ARMING` bit, call `VirtualProtect(PAGE_READONLY)` OUTSIDE `GUARDS`, then acquire `GUARDS` to commit.",
        "   - **On Phase-3 Reject** (`opened` / `beside` raced while unlocked): MUST call `reopen_striped_block` (`VirtualProtect(PAGE_READWRITE)`) BEFORE releasing `VP_STRIPE`, and clear `ARMING` bit.",
        "   - **VEH `on_write`:** Must NEVER block on `GUARDS` without checking `ARMING` retry loop; must NEVER allocate or hold Rust mutexes across faulting guest memory reads.",
        "3. **`watch.rs` Journal & Askings (`ASKING` -> `COLD_WW` -> `JOURNAL`):**",
        "   - `ask_once` holds `ASKING` ranges while querying `GetWriteWatch`, reads `COLD_WW.read()`, then acquires `JOURNAL.write()` (`journal_mut()`) briefly to record epochs.",
        "   - Never acquire `ASKING` while holding `JOURNAL`.",
        "4. **`xmem.rs` Soft Views (`LAZY`):**",
        "   - `LAZY_AT` (`4 MiB` atomic bitmap) filters lock-free before acquiring `LAZY.read()`. Never call `MapViewOfFile` while holding `LAZY.read()`.",
        "5. **`shadow.rs` & `host/send.rs` (`L0_DMA` & `Card::dirty`):**",
        "   - `card_l0_dma_allows` MUST require `(!allow_uav || range_is_gpu_readonly) && !send_changed() && !changes_only` to prevent GPU-write landing divergence and `X->Y->X` ABA.",
        "6. **`pool.rs` Growth (`Pool::take_from_with_limit`):**",
        "   - Always release the pool mutex before `CreateHeap` / D3D12 residency calls, and re-check `Pool::cut` after reacquiring the lock to avoid duplicate sparse-block pinning.",
        "",
        "## 2. Static Synchronization Primitives by Hot Module",
        "",
    ]
    for rel in sorted(locks.keys()):
        if not rel.startswith(("crates/victory-gpu/src/", "crates/victory-hle/src/modules/xmem")):
            continue
        items = locks[rel]
        if len(items) < 2 and "watch.rs" not in rel and "xmem.rs" not in rel and "pool.rs" not in rel:
            continue
        lock_lines.append(f"### `{rel}` ({len(items)} locks)")
        for name, ln, ty, doc in items[:25]:
            d = f" — {doc}" if doc else ""
            lock_lines.append(f"- `{name}` (L{ln}): `{ty}`{d}")
        if len(items) > 25:
            lock_lines.append(f"- *(+{len(items) - 25} more)*")
        lock_lines.append("")

    (out_dir / "LOCK_ORDER.md").write_text("\n".join(lock_lines) + "\n", encoding="utf-8")

    # 4. METHODS_GRAPH.md
    known_locks = {name for items in locks.values() for (name, _, _, _) in items}
    methods = extract_methods_graph(repo, known_locks)
    mg_lines = [
        "# D3D12-host-runtime Hot Methods, Descriptions, Locks & Call Graph (Auto-Generated)",
        "",
        f"- **Indexed HEAD:** `{head}` | **Hot files:** `{len(HOT_GRAPH_FILES)}` | **Indexed methods:** `{len(methods)}`",
        "- **Query via `rg`:** `rg -n \"Host::submit|record_preludes|soft_read|Batch::add\" docs/METHODS_GRAPH.md`",
        "- Includes: `///` doc summary, `locks`, `timers`, `flags`, `calls ->`, and `called_by <-`.",
        "",
    ]
    by_file: dict[str, list[dict]] = defaultdict(list)
    for m in methods:
        by_file[m["file"]].append(m)
    for short_rel in [f.replace("crates/", "") for f in HOT_GRAPH_FILES]:
        flist = by_file.get(short_rel, [])
        if not flist:
            continue
        mg_lines.append(f"## `{short_rel}` ({len(flist)} methods)")
        mg_lines.append("")
        for m in flist:
            meta = []
            if m["locks"]:
                meta.append("locks: `" + "`, `".join(m["locks"][:6]) + "`")
            if m["timers"]:
                meta.append("timers: `" + "`, `".join(m["timers"][:4]) + "`")
            if m["flags"]:
                meta.append("flags: `" + "`, `".join(m["flags"][:4]) + "`")
            if m["calls"]:
                meta.append("calls -> `" + "`, `".join(m["calls"][:6]) + "`")
            if m["called_by"]:
                meta.append("called_by <- `" + "`, `".join(m["called_by"][:6]) + "`")
            doc_s = f" — {m['doc']}" if m["doc"] else ""
            meta_s = f" | {'; '.join(meta)}" if meta else ""
            mg_lines.append(f"- **`{m['qual']}`** (`{short_rel}:{m['line']}`, {m['span']}L){doc_s}{meta_s}")
        mg_lines.append("")

    (out_dir / "METHODS_GRAPH.md").write_text("\n".join(mg_lines) + "\n", encoding="utf-8")

    print(f"Generated docs in {out_dir}:")
    print(f"  CODEBASE_MAP.md  : {len(map_lines)} lines")
    print(f"  VICTORY_FLAGS.md : {len(flag_lines)} lines ({len(flags)} unique flags)")
    print(f"  LOCK_ORDER.md    : {len(lock_lines)} lines ({total_locks} static locks)")
    print(f"  METHODS_GRAPH.md : {len(mg_lines)} lines ({len(methods)} methods)")


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("repo", type=Path, help="Path to D3D12-host-runtime repository")
    ap.add_argument(
        "--out",
        type=Path,
        default=Path(__file__).resolve().parent.parent / "docs",
        help="Output docs directory",
    )
    args = ap.parse_args()
    write_outputs(args.repo, args.out)


if __name__ == "__main__":
    main()
