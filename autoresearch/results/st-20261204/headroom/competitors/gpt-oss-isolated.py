import os, subprocess, sys, json

script = r'''
import os
from pathlib import Path
BENCH_INPUTS = Path(os.environ["BENCH_INPUTS"])
import time, statistics, os, json
eng = os.environ["ENG"]
tok_dir = str(BENCH_INPUTS / "tokenizers")
corpus = open(BENCH_INPUTS / "corpora/enwik8.txt").read(40_000_000)

def rss_mb():
    with open("/proc/self/status") as f:
        rss = hwm = 0
        for line in f:
            if line.startswith("VmRSS:"): rss = int(line.split()[1]) / 1024
            if line.startswith("VmHWM:"): hwm = int(line.split()[1]) / 1024
        return rss, hwm

rss0, _ = rss_mb()
t0 = time.perf_counter()
if eng == "snaptokens_json":
    import snaptokens
    tok = snaptokens.Tokenizer.from_file(f"{tok_dir}/gpt-oss.json", st_cache=False)
    enc = lambda s: tok.encode(s, False)
    enc_b = lambda b: tok.encode_batch(b, False)
    enc_f = lambda b: tok.encode_batch_flat(b, False)
    dec = lambda ids: tok.decode(ids, True)
    dec_b = lambda b: tok.decode_batch(b, True)
elif eng == "snaptokens_st":
    import snaptokens
    tok = snaptokens.Tokenizer.from_file(f"{tok_dir}/gpt-oss.json", st_cache=True)
    enc = lambda s: tok.encode(s, False)
    enc_b = lambda b: tok.encode_batch(b, False)
    enc_f = lambda b: tok.encode_batch_flat(b, False)
    dec = lambda ids: tok.decode(ids, True)
    dec_b = lambda b: tok.decode_batch(b, True)
elif eng == "gigatoken":
    import gigatoken
    tok = gigatoken.Tokenizer.from_json(open(f"{tok_dir}/gpt-oss.json").read())
    enc = lambda s: tok.encode(s)
    enc_b = lambda b: tok.encode_batch(b)
    enc_f = enc_b
    dec = lambda ids: tok.decode(ids)
    dec_b = lambda b: [tok.decode(r) for r in b]
elif eng == "fastokens":
    import fastokens
    tok = fastokens.Tokenizer.from_file(f"{tok_dir}/gpt-oss.json")
    enc = lambda s: tok.encode(s, False)
    enc_b = lambda b: tok.encode_batch(b, False)
    enc_f = lambda b: tok.encode_batch_flat(b, False)
    dec = lambda ids: tok.decode(ids, True)
    dec_b = lambda b: tok.decode_batch(b, True)
elif eng == "hf1":
    import tokenizers as hf1
    tok = hf1.Tokenizer.from_file(f"{tok_dir}/gpt-oss.json").compile()
    enc = lambda s: tok.encode(s, add_special_tokens=False)
    enc_b = lambda b: tok.encode_batch(b, add_special_tokens=False)
    enc_f = enc_b
    dec = lambda ids: tok.decode(ids, skip_special_tokens=True)
    dec_b = lambda b: [tok.decode(r, skip_special_tokens=True) for r in b]
elif eng == "hf023":
    import tokenizers as hf0
    tok = hf0.Tokenizer.from_file(f"{tok_dir}/gpt-oss.json")
    enc = lambda s: tok.encode(s, add_special_tokens=False)
    enc_b = lambda b: tok.encode_batch(b, add_special_tokens=False)
    enc_f = enc_b
    dec = lambda ids: tok.decode(ids, skip_special_tokens=True)
    dec_b = lambda b: tok.decode_batch(b, skip_special_tokens=True)
elif eng == "tiktoken":
    import tiktoken
    tok = tiktoken.get_encoding("o200k_base")
    enc = lambda s: tok.encode(s)
    enc_b = lambda b: tok.encode_batch(b, num_threads=4)
    enc_f = enc_b
    dec = lambda ids: tok.decode(ids)
    dec_b = lambda b: tok.decode_batch(b, num_threads=4)
elif eng == "kitoken":
    import kitoken
    tok = kitoken.Kitoken.from_tokenizers_file(f"{tok_dir}/gpt-oss.json")
    enc = lambda s: tok.encode(s, False)
    enc_b = lambda b: tok.encode_all(b, False)
    enc_f = enc_b
    dec = lambda ids: tok.decode(ids, True)
    dec_b = lambda b: tok.decode_all(b, True)
elif eng == "rs_bpe":
    import rs_bpe
    tok = rs_bpe.bpe.openai.o200k_base()
    enc = lambda s: tok.encode(s)
    enc_b = lambda b: tok.encode_batch(b)
    enc_f = enc_b
    dec = lambda ids: tok.decode(ids)
    dec_b = lambda b: [tok.decode(r) for r in b]
load_ms = (time.perf_counter() - t0) * 1e3
rss_load, _ = rss_mb()

# 1. Truly cold 1x64KiB (first call ever!)
t0 = time.perf_counter()
enc(corpus[500_000:565_536])
cold_64k_us = (time.perf_counter() - t0) * 1e6

# 2. Warm BOTH single-thread AND parallel caches fairly on separate corpus region!
for i in range(16):
    enc(corpus[25_000_000 + i*65536 : 25_000_000 + (i+1)*65536])
enc(corpus[27_000_000 : 28_048_576])
enc_b([corpus[29_000_000 + i*2000 : 29_000_000 + i*2000 + 1800] for i in range(32)])

def med_us(fn, reps):
    ts = []
    for _ in range(reps):
        t0 = time.perf_counter(); fn(); ts.append((time.perf_counter() - t0) * 1e6)
    return statistics.median(ts)

# Novel slices never seen before!
s4k = [corpus[10_000_000 + i*5000 : 10_000_000 + i*5000 + 4096] for i in range(40)]
s64k = [corpus[12_000_000 + i*70000 : 12_000_000 + i*70000 + 65536] for i in range(12)]
s1m = [corpus[15_000_000 + i*1_100_000 : 15_000_000 + i*1_100_000 + 1_048_576] for i in range(6)]
b32_140 = [corpus[2_000_000 + i*300 : 2_000_000 + i*300 + 140] for i in range(32)]
b32_512 = [corpus[2_500_000 + i*2600 : 2_500_000 + i*2600 + 2200] for i in range(32)]
b512_140 = [corpus[3_000_000 + i*300 : 3_000_000 + i*300 + 140] for i in range(512)]

ts = []
for s in s4k:
    t0 = time.perf_counter(); enc(s); ts.append((time.perf_counter()-t0)*1e6)
u_4k = statistics.median(ts)

ts = []
for s in s64k:
    t0 = time.perf_counter(); enc(s); ts.append((time.perf_counter()-t0)*1e6)
u_64k = statistics.median(ts)

ts = []
for s in s1m:
    t0 = time.perf_counter(); enc(s); ts.append((time.perf_counter()-t0)*1e6)
u_1m = statistics.median(ts)

u_b32_140 = med_us(lambda: enc_b(b32_140), 30)
u_f32_512 = med_us(lambda: enc_f(b32_512), 20)
u_f512_140 = med_us(lambda: enc_f(b512_140), 20)

# Decode inputs from snaptokens-compatible IDs (all identical on o200k_base!)
import snaptokens as _st_ref
_ref = _st_ref.Tokenizer.from_file(f"{tok_dir}/gpt-oss.json", st_cache=True)
ids_64x8 = [_ref.encode(corpus[1_000_000+i*200:1_000_000+i*200+140], False).ids[:8] for i in range(64)]
ids_32x1k = [_ref.encode(corpus[4_000_000+i*5000:4_000_000+i*5000+4500], False).ids[:1024] for i in range(32)]
ids_1m = _ref.encode(s1m[0], False).ids

u_d64x8 = med_us(lambda: dec_b(ids_64x8), 50)
u_d32x1k = med_us(lambda: dec_b(ids_32x1k), 20)
u_d1m = med_us(lambda: dec(ids_1m), 10)
rss_end, hwm_end = rss_mb()

print(json.dumps({
    "eng": eng, "load_ms": round(load_ms, 1),
    "rss_load_mb": round(rss_load - rss0, 1), "hwm_mb": round(hwm_end - rss0, 1),
    "cold_64k": round(cold_64k_us, 1), "novel_4k": round(u_4k, 1), "novel_64k": round(u_64k, 1),
    "novel_1m": round(u_1m, 1), "b32_140": round(u_b32_140, 1),
    "f32_512": round(u_f32_512, 1), "f512_140": round(u_f512_140, 1),
    "d64x8": round(u_d64x8, 1), "d32x1k": round(u_d32x1k, 1), "d1m": round(u_d1m, 1)
}))
'''

engines = [
    ("snaptokens_st",   sys.executable, os.environ["SNAP_WHEEL_DIR"]),
    ("snaptokens_json", sys.executable, os.environ["SNAP_WHEEL_DIR"]),
    ("gigatoken",       sys.executable, os.environ["SNAP_WHEEL_DIR"]),
    ("fastokens",       sys.executable, os.environ["SNAP_WHEEL_DIR"]),
    ("hf1",             sys.executable, os.environ["SNAP_WHEEL_DIR"]),
    ("hf023",           os.environ["HF023_PYTHON"], os.environ["SNAP_WHEEL_DIR"]),
    ("tiktoken",        sys.executable, os.environ["SNAP_WHEEL_DIR"]),
    ("kitoken",         sys.executable, os.environ["SNAP_WHEEL_DIR"]),
    ("rs_bpe",          sys.executable, os.environ["SNAP_WHEEL_DIR"]),
]

print(f"{'Engine':16s} | {'Load':>7s} | {'RSS':>6s} | {'HWM':>6s} | {'cold64K':>8s} | {'nov4K':>7s} | {'nov64K':>8s} | {'nov1M':>8s} | {'32x140':>7s} | {'f32x512':>7s} | {'f512x140':>8s} | {'d64x8':>7s} | {'d32x1k':>7s} | {'d1M':>8s}")
print("-"*148)
for eng, py, pp in engines:
    env = {**os.environ, "ENG": eng, "PYTHONPATH": pp}
    out = subprocess.check_output([py, "-c", script], env=env, text=True).strip().splitlines()[-1]
    r = json.loads(out)
    print(f"{r['eng']:16s} | {r['load_ms']:5.1f}ms | {r['rss_load_mb']:4.0f}MB | {r['hwm_mb']:4.0f}MB | {r['cold_64k']:6.0f}us | {r['novel_4k']:5.1f}us | {r['novel_64k']:6.0f}us | {r['novel_1m']:6.0f}us | {r['b32_140']:5.1f}us | {r['f32_512']:5.1f}us | {r['f512_140']:6.1f}us | {r['d64x8']:5.1f}us | {r['d32x1k']:5.0f}us | {r['d1m']:6.0f}us")
