import os
from pathlib import Path
BENCH_INPUTS = Path(os.environ["BENCH_INPUTS"])
import time, statistics
import snaptokens
import tokenizers as hf1
import tiktoken
import kitoken
import rs_bpe

tok_dir = str(BENCH_INPUTS / "tokenizers")
corpus = open(BENCH_INPUTS / "corpora/enwik8.txt").read(20_000_000)

def bench_us(fn, warmup=3, reps=15):
    for _ in range(warmup):
        fn()
    ts = []
    for _ in range(reps):
        t0 = time.perf_counter()
        fn()
        ts.append((time.perf_counter() - t0) * 1e6)
    return statistics.median(ts)

s140 = [corpus[100_000 + i*200 : 100_000 + i*200 + 140] for i in range(64)]
s4k  = [corpus[500_000 + i*5000 : 500_000 + i*5000 + 4096] for i in range(32)]
s64k = [corpus[1_000_000 + i*70000 : 1_000_000 + i*70000 + 65536] for i in range(8)]
s1m  = [corpus[3_000_000 + i*1_100_000 : 3_000_000 + i*1_100_000 + 1_048_576] for i in range(4)]
b32_140  = [corpus[200_000 + i*250 : 200_000 + i*250 + 140] for i in range(32)]
b32_512  = [corpus[400_000 + i*2600 : 400_000 + i*2600 + 2200] for i in range(32)]
b512_140 = [corpus[600_000 + i*250 : 600_000 + i*250 + 140] for i in range(512)]

print("========================================================================================")
print("  SHOWDOWN A1: ALL 5 COMPETITORS ON o200k_base / gpt-oss (exact parity checked!)")
print("========================================================================================")
st = snaptokens.Tokenizer.from_file(f"{tok_dir}/gpt-oss.json", st_cache=True)
hf = hf1.Tokenizer.from_file(f"{tok_dir}/gpt-oss.json").compile()
tt = tiktoken.get_encoding("o200k_base")
kt = kitoken.Kitoken.from_tokenizers_file(f"{tok_dir}/gpt-oss.json")
rb = rs_bpe.bpe.openai.o200k_base()

ref = st.encode(s4k[0], add_special_tokens=False).ids
assert list(hf.encode(s4k[0], add_special_tokens=False).ids) == ref
assert tt.encode(s4k[0]) == ref
assert kt.encode(s4k[0], False) == ref
assert rb.encode(s4k[0]) == ref
print("Parity verified: snaptokens == HF 1.0rc5 == tiktoken == kitoken == rs-bpe (exact!)\n")

ids_8 = ref[:8]
ids_64x8 = [st.encode(s, False).ids[:8] for s in s140]
ids_32x1k = [st.encode(corpus[8_000_000 + i*5000 : 8_000_000 + i*5000 + 4500], False).ids[:1024] for i in range(32)]
ids_1m = st.encode(s1m[0], False).ids

rows = [
    ("encode 1x140B",        lambda: st.encode(s140[0], False), lambda: hf.encode(s140[0], add_special_tokens=False), lambda: tt.encode(s140[0]), lambda: kt.encode(s140[0], False), lambda: rb.encode(s140[0]), 200),
    ("encode 1x4KiB",        lambda: st.encode(s4k[1], False),  lambda: hf.encode(s4k[1], add_special_tokens=False),  lambda: tt.encode(s4k[1]),  lambda: kt.encode(s4k[1], False),  lambda: rb.encode(s4k[1]),  100),
    ("encode 1x64KiB",       lambda: st.encode(s64k[0], False), lambda: hf.encode(s64k[0], add_special_tokens=False), lambda: tt.encode(s64k[0]), lambda: kt.encode(s64k[0], False), lambda: rb.encode(s64k[0]), 30),
    ("encode 1x1MiB",        lambda: st.encode(s1m[0], False),  lambda: hf.encode(s1m[0], add_special_tokens=False),  lambda: tt.encode(s1m[0]),  lambda: kt.encode(s1m[0], False),  lambda: rb.encode(s1m[0]),  8),
    ("batch 32x140B",        lambda: st.encode_batch(b32_140, False), lambda: hf.encode_batch(b32_140, add_special_tokens=False), lambda: tt.encode_batch(b32_140, num_threads=4), lambda: kt.encode_all(b32_140, False), lambda: rb.encode_batch(b32_140), 50),
    ("batch 32x512tok",      lambda: st.encode_batch(b32_512, False), lambda: hf.encode_batch(b32_512, add_special_tokens=False), lambda: tt.encode_batch(b32_512, num_threads=4), lambda: kt.encode_all(b32_512, False), lambda: rb.encode_batch(b32_512), 25),
    ("flat  32x512tok",      lambda: st.encode_batch_flat(b32_512, False), lambda: hf.encode_batch(b32_512, add_special_tokens=False), lambda: tt.encode_batch(b32_512, num_threads=4), lambda: kt.encode_all(b32_512, False), lambda: rb.encode_batch(b32_512), 25),
    ("batch 512x140B",       lambda: st.encode_batch(b512_140, False), lambda: hf.encode_batch(b512_140, add_special_tokens=False), lambda: tt.encode_batch(b512_140, num_threads=4), lambda: kt.encode_all(b512_140, False), lambda: rb.encode_batch(b512_140), 25),
    ("flat  512x140B",       lambda: st.encode_batch_flat(b512_140, False), lambda: hf.encode_batch(b512_140, add_special_tokens=False), lambda: tt.encode_batch(b512_140, num_threads=4), lambda: kt.encode_all(b512_140, False), lambda: rb.encode_batch(b512_140), 25),
    ("decode 1x8",           lambda: st.decode(ids_8, True), lambda: hf.decode(ids_8, skip_special_tokens=True), lambda: tt.decode(ids_8), lambda: kt.decode(ids_8, True), lambda: rb.decode(ids_8), 200),
    ("decode 64x8",          lambda: st.decode_batch(ids_64x8, True), lambda: [hf.decode(r, skip_special_tokens=True) for r in ids_64x8], lambda: tt.decode_batch(ids_64x8, num_threads=4), lambda: kt.decode_all(ids_64x8, True), lambda: [rb.decode(r) for r in ids_64x8], 100),
    ("decode 32x1k",         lambda: st.decode_batch(ids_32x1k, True), lambda: [hf.decode(r, skip_special_tokens=True) for r in ids_32x1k], lambda: tt.decode_batch(ids_32x1k, num_threads=4), lambda: kt.decode_all(ids_32x1k, True), lambda: [rb.decode(r) for r in ids_32x1k], 30),
    ("decode 1x250k (1MiB)", lambda: st.decode(ids_1m, True), lambda: hf.decode(ids_1m, skip_special_tokens=True), lambda: tt.decode(ids_1m), lambda: kt.decode(ids_1m, True), lambda: rb.decode(ids_1m), 15),
]
print(f"{'Workload':22s} | {'snaptok':>9s} | {'HF 1.0':>9s} | {'tiktoken':>9s} | {'kitoken':>9s} | {'rs-bpe':>9s} | {'vs best rival':>13s}")
print("-"*100)
for name, f_st, f_hf, f_tt, f_kt, f_rb, reps in rows:
    t_st = bench_us(f_st, 3, reps)
    t_hf = bench_us(f_hf, 3, reps)
    t_tt = bench_us(f_tt, 3, reps)
    t_kt = bench_us(f_kt, 3, reps)
    t_rb = bench_us(f_rb, 3, reps)
    best_rival = min(t_hf, t_tt, t_kt, t_rb)
    ratio = best_rival / t_st
    tag = "WIN" if ratio > 1.05 else ("LOSE" if ratio < 0.95 else "TIE")
    print(f"{name:22s} | {t_st:7.1f}us | {t_hf:7.1f}us | {t_tt:7.1f}us | {t_kt:7.1f}us | {t_rb:7.1f}us | {ratio:7.2f}x {tag}")

print("\n========================================================================================")
print("  SHOWDOWN A2: MULTI-MODEL VS HF 1.0.0-rc.5 (Qwen-3, DeepSeek-V3.2, Gemma-3, T5-base)")
print("========================================================================================")
print(f"{'Model : Workload':30s} | {'snaptok':>9s} | {'HF 1.0':>9s} | {'snaptok/HF1':>11s}")
print("-"*70)
for m in ["qwen-3", "deepseek-v3-2", "gemma-3", "t5-base"]:
    st = snaptokens.Tokenizer.from_file(f"{tok_dir}/{m}.json", st_cache=True)
    hf = hf1.Tokenizer.from_file(f"{tok_dir}/{m}.json").compile()
    ids_64x8 = [st.encode(s, False).ids[:8] for s in s140]
    ids_32x1k = [st.encode(corpus[8_000_000 + i*5000 : 8_000_000 + i*5000 + 4500], False).ids[:1024] for i in range(32)]
    for wname, f_st, f_hf, reps in [
        ("encode 1x4KiB",   lambda: st.encode(s4k[1], False), lambda: hf.encode(s4k[1], add_special_tokens=False), 80),
        ("encode 1x1MiB",   lambda: st.encode(s1m[0], False), lambda: hf.encode(s1m[0], add_special_tokens=False), 8),
        ("batch 32x512tok", lambda: st.encode_batch(b32_512, False), lambda: hf.encode_batch(b32_512, add_special_tokens=False), 25),
        ("flat  32x512tok", lambda: st.encode_batch_flat(b32_512, False), lambda: hf.encode_batch(b32_512, add_special_tokens=False), 25),
        ("decode 64x8",     lambda: st.decode_batch(ids_64x8, True), lambda: [hf.decode(r, skip_special_tokens=True) for r in ids_64x8], 100),
        ("decode 32x1k",    lambda: st.decode_batch(ids_32x1k, True), lambda: [hf.decode(r, skip_special_tokens=True) for r in ids_32x1k], 30),
    ]:
        t_st = bench_us(f_st, 2, reps)
        t_hf = bench_us(f_hf, 2, reps)
        ratio = t_hf / t_st
        tag = "WIN" if ratio > 1.05 else ("LOSE" if ratio < 0.95 else "TIE")
        print(f"{m+': '+wname:30s} | {t_st:7.1f}us | {t_hf:7.1f}us | {ratio:7.2f}x {tag}")
