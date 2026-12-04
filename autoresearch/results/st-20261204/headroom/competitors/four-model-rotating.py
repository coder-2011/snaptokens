import os
from pathlib import Path
BENCH_INPUTS = Path(os.environ["BENCH_INPUTS"])
import time, statistics
import snaptokens, gigatoken, fastokens, tokenizers as hf1

tok_dir = str(BENCH_INPUTS / "tokenizers")
corpus = open(BENCH_INPUTS / "corpora/enwik8.txt").read(40_000_000)

def bench_us(fn, warmup=3, reps=15):
    for _ in range(warmup): fn()
    ts = []
    for _ in range(reps):
        t0 = time.perf_counter(); fn(); ts.append((time.perf_counter() - t0) * 1e6)
    return statistics.median(ts)

s140 = [corpus[1_000_000 + i*500 : 1_000_000 + i*500 + 140] for i in range(128)]
s4k  = [corpus[2_000_000 + i*5000 : 2_000_000 + i*5000 + 4096] for i in range(64)]
s64k = [corpus[4_000_000 + i*70000 : 4_000_000 + i*70000 + 65536] for i in range(16)]
s1m  = [corpus[8_000_000 + i*1_100_000 : 8_000_000 + i*1_100_000 + 1_048_576] for i in range(8)]
b32_140  = [corpus[200_000 + i*300 : 200_000 + i*300 + 140] for i in range(32)]
b32_512  = [corpus[400_000 + i*2600 : 400_000 + i*2600 + 2200] for i in range(32)]
b512_140 = [corpus[600_000 + i*300 : 600_000 + i*300 + 140] for i in range(512)]

for m in ["gpt-oss", "qwen-3", "deepseek-v3-2", "gemma-3"]:
    raw = open(f"{tok_dir}/{m}.json").read()
    st = snaptokens.Tokenizer.from_file(f"{tok_dir}/{m}.json", st_cache=True)
    hf = hf1.Tokenizer.from_file(f"{tok_dir}/{m}.json").compile()
    ft = fastokens.Tokenizer.from_file(f"{tok_dir}/{m}.json")
    try:
        gt = gigatoken.Tokenizer.from_json(raw)
        # verify parity
        ref = st.encode(s4k[0], False).ids
        gids = list(gt.encode(s4k[0]))
        ok = "PARITY OK" if gids == ref else f"MISMATCH ({len(gids)} vs {len(ref)})"
    except Exception as e:
        gt = None
        ok = f"ERR: {e}"
    print(f"\n=== {m.upper()} | gigatoken: {ok} ===")
    # Check fastokens segment cache default!
    print(f"  fastokens segment_cache_stats before: {ft.segment_cache_stats()}")
    # Warm up ALL caches on separate corpus slice first (true steady-state novel-doc test!)
    warm = corpus[25_000_000:26_000_000]
    st.encode(warm, False); hf.encode(warm, add_special_tokens=False); ft.encode(warm, False)
    if gt: gt.encode(warm)

    idx = [0]
    def rot(pool):
        def get():
            i = idx[0] % len(pool); idx[0] += 1; return pool[i]
        return get
    g4k, g64k, g1m = rot(s4k), rot(s64k), rot(s1m)

    # Also test BOTH warm single-doc and novel single-doc!
    ids_64x8 = [st.encode(s, False).ids[:8] for s in s140[:64]]
    ids_32x1k = [st.encode(corpus[18_000_000 + i*5000 : 18_000_000 + i*5000 + 4500], False).ids[:1024] for i in range(32)]
    for wname, fst, fgt, fft, fhf, reps in [
        ("1x4KiB (warm cache, novel)", lambda: st.encode(g4k(), False), (lambda: gt.encode(g4k())) if gt else None, lambda: ft.encode(g4k(), False), lambda: hf.encode(g4k(), add_special_tokens=False), 40),
        ("1x64KiB (warm cache, novel)",lambda: st.encode(g64k(), False),(lambda: gt.encode(g64k())) if gt else None, lambda: ft.encode(g64k(), False), lambda: hf.encode(g64k(), add_special_tokens=False), 12),
        ("1x1MiB (warm cache, novel)", lambda: st.encode(g1m(), False), (lambda: gt.encode(g1m())) if gt else None, lambda: ft.encode(g1m(), False), lambda: hf.encode(g1m(), add_special_tokens=False), 6),
        ("batch 32x140B",              lambda: st.encode_batch(b32_140, False), (lambda: gt.encode_batch(b32_140)) if gt else None, lambda: ft.encode_batch(b32_140, False), lambda: hf.encode_batch(b32_140, add_special_tokens=False), 40),
        ("flat  32x512tok",            lambda: st.encode_batch_flat(b32_512, False), (lambda: gt.encode_batch(b32_512)) if gt else None, lambda: ft.encode_batch_flat(b32_512, False), lambda: hf.encode_batch(b32_512, add_special_tokens=False), 25),
        ("flat  512x140B",             lambda: st.encode_batch_flat(b512_140, False),(lambda: gt.encode_batch(b512_140)) if gt else None, lambda: ft.encode_batch_flat(b512_140, False), lambda: hf.encode_batch(b512_140, add_special_tokens=False), 25),
        ("decode 64x8",                lambda: st.decode_batch(ids_64x8, True), (lambda: [gt.decode(r) for r in ids_64x8]) if gt else None, lambda: ft.decode_batch(ids_64x8, True), lambda: [hf.decode(r, skip_special_tokens=True) for r in ids_64x8], 80),
        ("decode 32x1k",               lambda: st.decode_batch(ids_32x1k, True), (lambda: [gt.decode(r) for r in ids_32x1k]) if gt else None, lambda: ft.decode_batch(ids_32x1k, True), lambda: [hf.decode(r, skip_special_tokens=True) for r in ids_32x1k], 25),
    ]:
        ts = bench_us(fst, 2, reps)
        tg = bench_us(fgt, 2, reps) if fgt else None
        tf = bench_us(fft, 2, reps)
        th = bench_us(fhf, 2, reps)
        fmt = lambda v: f"{v:7.1f}us" if v is not None else "      n/a"
        best = min(x for x in (tg, tf, th) if x is not None)
        print(f"  {wname:28s} | st:{fmt(ts)} | gt:{fmt(tg)} | ft:{fmt(tf)} | hf1:{fmt(th)} | vs best: {best/ts:5.2f}x")
    print(f"  fastokens segment_cache_stats after: {ft.segment_cache_stats()}")
