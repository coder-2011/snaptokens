#!/usr/bin/env python3
"""Fast paired counterbalanced fresh-process A/B evaluator for snaptokens."""

import argparse
import json
import math
import os
import random
import shutil
import statistics
import subprocess
import sys
import tempfile
from collections import defaultdict
from pathlib import Path

INPUTS = Path(os.environ["SNAPTOKENS_BENCH_INPUTS"]).resolve()
TOK_DIR = INPUTS / "tokenizers"
CORPUS = INPUTS / "corpora" / "enwik8.txt"


def run_cmd(cmd):
    res = subprocess.run(cmd, capture_output=True, text=True)
    if res.returncode != 0:
        raise RuntimeError(f"command failed {cmd}:\n{res.stderr}\n{res.stdout}")
    return [json.loads(line) for line in res.stdout.splitlines() if line.strip()]


def paired_stats(ratios):
    logs = [math.log(r) for r in ratios]
    med = math.exp(statistics.median(logs))
    rng = random.Random(0)
    n = len(logs)
    boots = sorted(
        math.exp(statistics.median(logs[rng.randrange(n)] for _ in range(n)))
        for _ in range(3000)
    )
    lo, hi = boots[int(0.025 * len(boots))], boots[int(0.975 * len(boots))]
    return med, lo, hi


def aggregate_ci(cell_ratios_dict):
    cells = list(cell_ratios_dict.values())
    n_pairs = len(cells[0])
    cell_meds = [statistics.median(math.log(r) for r in rs) for rs in cells]
    agg = math.exp(statistics.mean(cell_meds))
    rng = random.Random(0)
    boots = []
    for _ in range(3000):
        idxs = [rng.randrange(n_pairs) for _ in range(n_pairs)]
        c_meds = [statistics.median(math.log(rs[i]) for i in idxs) for rs in cells]
        boots.append(math.exp(statistics.mean(c_meds)))
    boots.sort()
    return agg, boots[int(0.025 * len(boots))], boots[int(0.975 * len(boots))]


def run_suite(parent_bin: Path, cand_bin: Path, suite: str, pairs: int, rounds: int, allow_bug_cells=()):
    p_tok_dir = Path(tempfile.mkdtemp(prefix="tok-parent-"))
    c_tok_dir = Path(tempfile.mkdtemp(prefix="tok-cand-"))
    try:
        for f in TOK_DIR.glob("*.json"):
            os.symlink(f, p_tok_dir / f.name)
            os.symlink(f, c_tok_dir / f.name)

        cell_ratios = {}
        cell_times = {}
        cell_rss = {}

        if suite in ("encode", "encode_fast"):
            if suite == "encode":
                models = ["gpt-2", "qwen-3", "deepseek-v3-2", "gpt-oss", "minimax-m2-1", "glm-4-7", "gemma-3", "t5-base"]
                base_modes = [
                    "scalar_140",
                    "scalar_4k",
                    "scalar_64k",
                    "scalar_1m",
                    "batch32_140",
                    "ragged512_140",
                    "ragged1_64k",
                    "ragged1_1m",
                    "ragged1_1m_markup",
                    "ragged1_1m_added",
                ]
            else:
                models = ["gpt-2", "qwen-3", "gpt-oss", "minimax-m2-1", "glm-4-7", "gemma-3", "t5-base"]
                base_modes = [
                    "scalar_140",
                    "scalar_64k",
                    "batch32_140",
                    "ragged512_140",
                    "ragged1_64k",
                    "ragged1_1m",
                    "ragged1_1m_markup",
                    "ragged1_1m_added",
                ]

            for m in models:
                modes = list(base_modes)
                if m in ("t5-base", "gemma-3", "gpt-2"):
                    modes = [x for x in modes if x not in ("ragged1_1m_markup", "ragged1_1m_added")]
                if m in ("gpt-2", "qwen-3", "gpt-oss", "gemma-3"):
                    modes.append("cold_novel")
                mode_str = ",".join(modes)

                per_mode_ratios = defaultdict(list)
                per_mode_pns = defaultdict(list)
                per_mode_cns = defaultdict(list)
                per_mode_phwm = defaultdict(list)
                per_mode_chwm = defaultdict(list)

                for pair in range(pairs):
                    order = [("p", parent_bin, p_tok_dir), ("c", cand_bin, c_tok_dir)]
                    if pair % 2 == 1:
                        order.reverse()
                    arm_data = {}
                    for lbl, bpath, tdir in order:
                        rows = run_cmd([str(bpath), "encode_multi", str(tdir / f"{m}.json"), str(CORPUS), mode_str, str(rounds)])
                        by_mode = defaultdict(list)
                        for r in rows:
                            by_mode[r["mode"]].append(r)
                        arm_data[lbl] = by_mode
                    for mode in modes:
                        pr = arm_data["p"][mode]
                        cr = arm_data["c"][mode]
                        if [r["hash"] for r in pr] != [r["hash"] for r in cr]:
                            if f"{m}:{mode}" not in allow_bug_cells:
                                raise RuntimeError(f"HASH MISMATCH on {m}:{mode} pair {pair}")
                        p_ns = statistics.median(r["ns"] for r in pr)
                        c_ns = statistics.median(r["ns"] for r in cr)
                        per_mode_ratios[mode].append(p_ns / c_ns)
                        per_mode_pns[mode].append(p_ns)
                        per_mode_cns[mode].append(c_ns)
                        per_mode_phwm[mode].append(max(r["hwm_kib"] for r in pr))
                        per_mode_chwm[mode].append(max(r["hwm_kib"] for r in cr))

                for mode in modes:
                    key = f"{m}:{mode}"
                    med, lo, hi = paired_stats(per_mode_ratios[mode])
                    cell_ratios[key] = per_mode_ratios[mode]
                    p_ms = statistics.median(per_mode_pns[mode]) / 1e6
                    c_ms = statistics.median(per_mode_cns[mode]) / 1e6
                    p_hwm = statistics.median(per_mode_phwm[mode]) / 1024
                    c_hwm = statistics.median(per_mode_chwm[mode]) / 1024
                    flag = "  <-- REGRESSION!" if hi < 0.985 else ("  <-- WIN" if lo > 1.015 else "")
                    print(
                        f"  {key:34s}  {med:7.4f}x [{lo:6.4f}, {hi:6.4f}]  "
                        f"({p_ms:7.2f}ms -> {c_ms:7.2f}ms) HWM:{p_hwm:5.1f}->{c_hwm:5.1f}MiB{flag}",
                        flush=True,
                    )

        elif suite == "decode":
            models = ["gpt-2", "qwen-3", "gpt-oss", "gemma-3", "t5-base"]
            modes = [
                "dec_128_skip",
                "dec_4k_skip",
                "dec_4k_noskip",
                "dec_64k_skip",
                "dec_batch8_128",
                "dec_batch32_1k",
                "dec_stream1",
                "dec_stream8",
                "dec_added_heavy",
                "dec_giant",
            ]
            mode_str = ",".join(modes)
            for m in models:
                per_mode_ratios = defaultdict(list)
                per_mode_pns = defaultdict(list)
                per_mode_cns = defaultdict(list)
                per_mode_phwm = defaultdict(list)
                per_mode_chwm = defaultdict(list)
                for pair in range(pairs):
                    order = [("p", parent_bin, p_tok_dir), ("c", cand_bin, c_tok_dir)]
                    if pair % 2 == 1:
                        order.reverse()
                    arm_data = {}
                    for lbl, bpath, tdir in order:
                        rows = run_cmd([str(bpath), "decode_multi", str(tdir / f"{m}.json"), str(CORPUS), mode_str, str(rounds)])
                        by_mode = defaultdict(list)
                        for r in rows:
                            by_mode[r["mode"]].append(r)
                        arm_data[lbl] = by_mode
                    for mode in modes:
                        pr = arm_data["p"][mode]
                        cr = arm_data["c"][mode]
                        if [r["hash"] for r in pr] != [r["hash"] for r in cr]:
                            if f"{m}:{mode}" not in allow_bug_cells:
                                raise RuntimeError(f"HASH MISMATCH on {m}:{mode} pair {pair}")
                        p_ns = statistics.median(r["ns"] for r in pr)
                        c_ns = statistics.median(r["ns"] for r in cr)
                        per_mode_ratios[mode].append(p_ns / c_ns)
                        per_mode_pns[mode].append(p_ns)
                        per_mode_cns[mode].append(c_ns)
                        per_mode_phwm[mode].append(max(r["hwm_kib"] for r in pr))
                        per_mode_chwm[mode].append(max(r["hwm_kib"] for r in cr))

                for mode in modes:
                    key = f"{m}:{mode}"
                    med, lo, hi = paired_stats(per_mode_ratios[mode])
                    cell_ratios[key] = per_mode_ratios[mode]
                    p_ms = statistics.median(per_mode_pns[mode]) / 1e6
                    c_ms = statistics.median(per_mode_cns[mode]) / 1e6
                    p_hwm = statistics.median(per_mode_phwm[mode]) / 1024
                    c_hwm = statistics.median(per_mode_chwm[mode]) / 1024
                    flag = "  <-- REGRESSION!" if hi < 0.985 else ("  <-- WIN" if lo > 1.015 else "")
                    rss_flag = f" RSS:{c_hwm/p_hwm:.2f}x" if p_hwm > 0 and abs(c_hwm/p_hwm - 1.0) > 0.05 else ""
                    print(
                        f"  {key:34s}  {med:7.4f}x [{lo:6.4f}, {hi:6.4f}]  "
                        f"({p_ms:7.2f}ms -> {c_ms:7.2f}ms) HWM:{p_hwm:5.1f}->{c_hwm:5.1f}MiB{rss_flag}{flag}",
                        flush=True,
                    )

        elif suite == "load":
            models = ["gpt-2", "qwen-3", "gpt-oss", "gemma-3", "t5-base"]
            modes = ["json", "value", "st", "st_create"]
            for m in models:
                for mode in modes:
                    key = f"{m}:{mode}"
                    ratios, p_meds, c_meds, p_hwms, c_hwms = [], [], [], [], []
                    for pair in range(pairs):
                        order = [("p", parent_bin, p_tok_dir), ("c", cand_bin, c_tok_dir)]
                        if pair % 2 == 1:
                            order.reverse()
                        arm_res = {}
                        for lbl, bpath, tdir in order:
                            tmp_ld = tdir / f"ld-{m}-{mode}-{pair}"
                            n_r = 1 if mode == "st_create" else (rounds + 1)
                            rows = run_cmd([str(bpath), "load", str(tdir / f"{m}.json"), mode, str(n_r), str(tmp_ld)])
                            shutil.rmtree(tmp_ld, ignore_errors=True)
                            if mode != "st_create" and len(rows) > 1:
                                rows = rows[1:]
                            arm_res[lbl] = (statistics.median(r["ns"] for r in rows), max(r["hwm_kib"] for r in rows))
                        ratios.append(arm_res["p"][0] / arm_res["c"][0])
                        p_meds.append(arm_res["p"][0])
                        c_meds.append(arm_res["c"][0])
                        p_hwms.append(arm_res["p"][1])
                        c_hwms.append(arm_res["c"][1])
                    med, lo, hi = paired_stats(ratios)
                    cell_ratios[key] = ratios
                    p_hwm = statistics.median(p_hwms) / 1024
                    c_hwm = statistics.median(c_hwms) / 1024
                    flag = "  <-- REGRESSION!" if hi < 0.985 else ("  <-- WIN" if lo > 1.015 else "")
                    print(
                        f"  {key:34s}  {med:7.4f}x [{lo:6.4f}, {hi:6.4f}]  "
                        f"({statistics.median(p_meds)/1e6:7.2f}ms -> {statistics.median(c_meds)/1e6:7.2f}ms) "
                        f"HWM:{p_hwm:5.1f}->{c_hwm:5.1f}MiB{flag}",
                        flush=True,
                    )

        agg, alo, ahi = aggregate_ci(cell_ratios)
        print(f"=== {suite.upper()} AGGREGATE: {agg:.4f}x [95% CI: {alo:.4f}, {ahi:.4f}] ===", flush=True)

        if suite == "load":
            print("  Steady-state model RSS (delta_rss_kib / hwm_kib):")
            for m in ["gpt-2", "qwen-3", "gpt-oss", "gemma-3", "t5-base"]:
                pr = run_cmd([str(parent_bin), "load", str(TOK_DIR / f"{m}.json"), "rss", "1", str(p_tok_dir / "rss")])[0]
                cr = run_cmd([str(cand_bin), "load", str(TOK_DIR / f"{m}.json"), "rss", "1", str(c_tok_dir / "rss")])[0]
                print(
                    f"    {m:12s} delta: {pr['delta_rss_kib']/1024:6.1f} -> {cr['delta_rss_kib']/1024:6.1f} MiB "
                    f"({(cr['delta_rss_kib']-pr['delta_rss_kib'])/1024:+5.2f} MiB) | "
                    f"HWM: {pr['hwm_kib']/1024:6.1f} -> {cr['hwm_kib']/1024:6.1f} MiB"
                )
            ps = parent_bin.stat().st_size
            cs = cand_bin.stat().st_size
            print(f"  Binary size: {ps/1024/1024:.3f} MiB -> {cs/1024/1024:.3f} MiB ({(cs-ps)/1024:+.1f} KiB)")

        return agg, alo, ahi, cell_ratios
    finally:
        shutil.rmtree(p_tok_dir, ignore_errors=True)
        shutil.rmtree(c_tok_dir, ignore_errors=True)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--parent-bin", type=Path, required=True)
    ap.add_argument("--cand-bin", type=Path, required=True)
    ap.add_argument("--suites", default="encode_fast,decode,load")
    ap.add_argument("--pairs", type=int, default=6)
    ap.add_argument("--rounds", type=int, default=3)
    ap.add_argument("--verify", action="store_true")
    ap.add_argument("--verify-models", default="")
    ap.add_argument("--allow-bug-cells", default="")
    args = ap.parse_args()
    allow_bug = set(x.strip() for x in args.allow_bug_cells.split(",") if x.strip())

    p_bin = args.parent_bin.resolve()
    c_bin = args.cand_bin.resolve()

    if args.verify:
        print(f"Running exact HF parity verification on {c_bin} ...", flush=True)
        cmd = [str(c_bin), "verify", str(TOK_DIR), str(CORPUS)]
        if args.verify_models:
            cmd.append(args.verify_models)
        res = subprocess.run(cmd)
        if res.returncode != 0:
            sys.exit(res.returncode)

    for suite in args.suites.split(","):
        suite = suite.strip()
        if not suite:
            continue
        print(f"\n>>> Suite: {suite} (pairs={args.pairs}, rounds={args.rounds})", flush=True)
        run_suite(p_bin, c_bin, suite, args.pairs, args.rounds, allow_bug)


if __name__ == "__main__":
    main()
