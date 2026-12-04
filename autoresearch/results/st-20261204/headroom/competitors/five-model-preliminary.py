import os
from pathlib import Path
BENCH_INPUTS = Path(os.environ["BENCH_INPUTS"])
import time, statistics, inspect
import snaptokens
import gigatoken
import fastokens
import tokenizers as hf1

tok_dir = str(BENCH_INPUTS / "tokenizers")
corpus = open(BENCH_INPUTS / "corpora/enwik8.txt").read(40_000_000)

def bench_us(fn, warmup=3, reps=15):
    for _ in range(warmup):
        fn()
    ts = []
    for _ in range(reps):
        t0 = time.perf_counter()
        fn()
        ts.append((time.perf_counter() - t0) * 1e6)
    return statistics.median(ts)

# Use ROTATING novel windows from enwik8 so no engine cheats via full-string memoization!
s140 = [corpus[1_000_000 + i*500 : 1_000_000 + i*500 + 140] for i in range(128)]
s4k  = [corpus[2_000_000 + i*5000 : 2_000_000 + i*5000 + 4096] for i in range(64)]
s64k = [corpus[4_000_000 + i*70000 : 4_000_000 + i*70000 + 65536] for i in range(16)]
s1m  = [corpus[8_000_000 + i*1_100_000 : 8_000_000 + i*1_100_000 + 1_048_576] for i in range(8)]
b32_140  = [corpus[200_000 + i*300 : 200_000 + i*300 + 140] for i in range(32)]
b32_512  = [corpus[400_000 + i*2600 : 400_000 + i*2600 + 2200] for i in range(32)]
b512_140 = [corpus[600_000 + i*300 : 600_000 + i*300 + 140] for i in range(512)]

def run_model(m):
    print(f"\n==================== {m.upper()} (snaptokens 86dcfea1 vs gigatoken 0.11 vs fastokens 0.3.7 vs HF 1.0rc5) ====================")
    st = snaptokens.Tokenizer.from_file(f"{tok_dir}/{m}.json", st_cache=True)
    hf = hf1.Tokenizer.from_file(f"{tok_dir}/{m}.json").compile()
    try:
        gt = gigatoken.Tokenizer.from_json(f"{tok_dir}/{m}.json")
    except Exception as e:
        print(f"  [gigatoken unsupported on {m}: {e}]")
        gt = None
    try:
        ft = fastokens.Tokenizer.from_file(f"{tok_dir}/{m}.json")
    except Exception as e:
        print(f"  [fastokens unsupported on {m}: {e}]")
        ft = None

    # Exact parity check on 4KiB
    ref = st.encode(s4k[0], False).ids
    hf_ids = list(hf.encode(s4k[0], add_special_tokens=False).ids)
    assert hf_ids == ref, f"HF1 mismatch on {m}"
    if gt is not None:
        gt_ids = list(gt.encode(s4k[0]))
        if gt_ids != ref:
            print(f"  [WARNING: gigatoken parity MISMATCH on {m}: len {len(gt_ids)} vs {len(ref)}]")
    if ft is not None:
        ft_ids = list(ft.encode(s4k[0], False).ids)
        if ft_ids != ref:
            print(f"  [WARNING: fastokens parity MISMATCH on {m}: len {len(ft_ids)} vs {len(ref)}]")

    ids_64x8 = [st.encode(s, False).ids[:8] for s in s140[:64]]
    ids_32x1k = [st.encode(corpus[18_000_000 + i*5000 : 18_000_000 + i*5000 + 4500], False).ids[:1024] for i in range(32)]
    ids_1m = st.encode(s1m[0], False).ids

    # Rotating helpers
    idx = [0]
    def rot(pool):
        def get():
            i = idx[0] % len(pool)
            idx[0] += 1
            return pool[i]
        return get
    g140, g4k, g64k, g1m = rot(s140), rot(s4k), rot(s64k), rot(s1m)

    def safe_bench(fn, reps):
        if fn is None: return None
        try:
            return bench_us(fn, 2, reps)
        except Exception as e:
            return None

    workloads = [
        ("encode 1x140B (novel)", lambda: st.encode(g140(), False), (lambda: gt.encode(g140())) if gt else None, (lambda: ft.encode(g140(), False)) if ft else None, lambda: hf.encode(g140(), add_special_tokens=False), 120),
        ("encode 1x4KiB (novel)", lambda: st.encode(g4k(), False),  (lambda: gt.encode(g4k()))  if gt else None, (lambda: ft.encode(g4k(), False))  if ft else None, lambda: hf.encode(g4k(), add_special_tokens=False), 60),
        ("encode 1x64KiB (novel)",lambda: st.encode(g64k(), False), (lambda: gt.encode(g64k())) if gt else None, (lambda: ft.encode(g64k(), False)) if ft else None, lambda: hf.encode(g64k(), add_special_tokens=False), 16),
        ("encode 1x1MiB (novel)", lambda: st.encode(g1m(), False),  (lambda: gt.encode(g1m()))  if gt else None, (lambda: ft.encode(g1m(), False))  if ft else None, lambda: hf.encode(g1m(), add_special_tokens=False), 6),
        ("batch 32x140B",         lambda: st.encode_batch(b32_140, False),  (lambda: gt.encode_batch(b32_140))  if gt else None, (lambda: ft.encode_batch(b32_140, False))  if ft else None, lambda: hf.encode_batch(b32_140, add_special_tokens=False), 40),
        ("batch 32x512tok",       lambda: st.encode_batch(b32_512, False),  (lambda: gt.encode_batch(b32_512))  if gt else None, (lambda: ft.encode_batch(b32_512, False))  if ft else None, lambda: hf.encode_batch(b32_512, add_special_tokens=False), 25),
        ("flat  32x512tok",       lambda: st.encode_batch_flat(b32_512, False), (lambda: gt.encode_batch(b32_512)) if gt else None, (lambda: ft.encode_batch_flat(b32_512, False)) if ft else None, lambda: hf.encode_batch(b32_512, add_special_tokens=False), 25),
        ("flat  512x140B",        lambda: st.encode_batch_flat(b512_140, False),(lambda: gt.encode_batch(b512_140)) if gt else None, (lambda: ft.encode_batch_flat(b512_140, False)) if ft else None, lambda: hf.encode_batch(b512_140, add_special_tokens=False), 25),
        ("decode 64x8",           lambda: st.decode_batch(ids_64x8, True),  (lambda: [gt.decode(r) for r in ids_64x8]) if gt else None, (lambda: ft.decode_batch(ids_64x8, True)) if ft else None, lambda: [hf.decode(r, skip_special_tokens=True) for r in ids_64x8], 80),
        ("decode 32x1k",          lambda: st.decode_batch(ids_32x1k, True), (lambda: [gt.decode(r) for r in ids_32x1k]) if gt else None, (lambda: ft.decode_batch(ids_32x1k, True)) if ft else None, lambda: [hf.decode(r, skip_special_tokens=True) for r in ids_32x1k], 25),
        ("decode 1x250k (1MiB)",  lambda: st.decode(ids_1m, True),          (lambda: gt.decode(ids_1m)) if gt else None, (lambda: ft.decode(ids_1m, True)) if ft else None, lambda: hf.decode(ids_1m, skip_special_tokens=True), 12),
    ]
    print(f"  {'Workload':23s} | {'snaptok':>9s} | {'gigatok':>9s} | {'fastok':>9s} | {'HF 1.0':>9s} | {'vs best rival':>13s}")
    print("  " + "-"*86)
    for wname, fst, fgt, fft, fhf, reps in workloads:
        ts = safe_bench(fst, reps)
        tg = safe_bench(fgt, reps)
        tf = safe_bench(fft, reps)
        th = safe_bench(fhf, reps)
        rivals = [x for x in (tg, tf, th) if x is not None]
        best = min(rivals)
        ratio = best / ts
        tag = "WIN" if ratio > 1.05 else ("LOSE" if ratio < 0.95 else "TIE")
        fmt = lambda v: f"{v:7.1f}us" if v is not None else "      n/a"
        print(f"  {wname:23s} | {fmt(ts)} | {fmt(tg)} | {fmt(tf)} | {fmt(th)} | {ratio:7.2f}x {tag}")

for m in ["gpt-oss", "qwen-3", "deepseek-v3-2", "gemma-3", "t5-base"]:
    run_model(m)
