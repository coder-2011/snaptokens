"""Untimed, GPT-OSS-only short-cache model; estimates probes, not CPU or throughput.

The fixture's ignore_merges permits deriving all serial ByteLevel seeds exactly
from its vocabulary. HF resolves results on simulated new short misses and
supplies pretokens. Do not generalize to non-ignore_merges seeding.
"""
import hashlib
import json
import os
from collections import Counter
from importlib.metadata import version
from pathlib import Path

from tokenizers import Tokenizer

BASE = Path(os.environ['SNAPTOKENS_BENCH_INPUTS'])
FILE = BASE / 'tokenizers/gpt-oss.json'
N1, N2 = 1 << 17, 1 << 18
U64 = (1 << 64) - 1


def pack(raw):
    return (len(raw) << 120) | int.from_bytes(raw, 'little')


def hash_key(k):
    high = k >> 64
    rotated = ((high >> 25) | (high << 39)) & U64
    h = (((k & U64) ^ rotated) * 0x9E3779B97F4A7C15) & U64
    return h ^ (h >> 32)


class Replay:
    def __init__(self):
        self.direct = [0] * N1
        self.probed = [0] * N2
        self.lengths = {}
        self.count = 0
        self.stats = Counter()

    def probe(self, k, h):
        home = idx = h & (N2 - 1)
        while self.probed[idx] and self.probed[idx] != k:
            idx = (idx + 1) & (N2 - 1)
        return idx, ((idx - home) & (N2 - 1)) + 1

    def insert(self, k, h, n):
        cleared = self.count >= N2 * 3 // 4
        if cleared:
            self.probed = [0] * N2
            self.lengths.clear()
            self.count = 0
        idx, probes = self.probe(k, h)
        if self.probed[idx] == 0:
            self.probed[idx] = k
            self.lengths[k] = n
            self.count += 1
        if 1 <= n <= 4:
            self.direct[h & (N1 - 1)] = k
        return cleared, probes

    def visit(self, p, k):
        self.stats['pieces'] += 1
        if not k:
            self.stats['long_bypassed'] += 1
            return
        h = hash_key(k)
        slot = h & (N1 - 1)
        if self.direct[slot] == k:
            self.stats['direct_hit'] += 1
            return
        idx, probes = self.probe(k, h)
        self.stats['read_probed_loads'] += probes
        if self.probed[idx] == k:
            self.stats['probed_hit'] += 1
            if 1 <= self.lengths[k] <= 4:
                self.direct[slot] = k
            return
        self.stats['true_short_miss'] += 1
        n = len(tok.model.tokenize(p))
        cleared, insertion_probes = self.insert(k, h, n)
        self.stats['clear_at_insert'] += cleared
        self.stats['insertion_loads'] += insertion_probes
        if not cleared:
            assert self.probed[idx] == k and probes == insertion_probes
            self.stats['redundant_probe_loads'] += insertion_probes

assert version('tokenizers') == '0.22.2'
assert json.loads(FILE.read_text())['model']['ignore_merges']
tok = Tokenizer.from_file(str(FILE))
base = list(range(33, 127)) + list(range(161, 173)) + list(range(174, 256))
missing = sorted(set(range(256)) - set(base))
inverse = {chr(b): b for b in base}
inverse.update({chr(256 + i): b for i, b in enumerate(missing)})
seeds = []
for piece, i in tok.get_vocab(with_added_tokens=False).items():
    if not 1 <= len(piece) <= 15:
        continue
    try:
        raw = bytes(inverse[c] for c in piece)
        raw.decode()
    except (KeyError, UnicodeError):
        continue
    seeds.append((i, pack(raw)))
seeds.sort(reverse=True)


def initialize():
    r = Replay()
    for i, k in seeds:
        assert i < (1 << 24)
        r.direct[hash_key(k) & (N1 - 1)] = k
    for i, k in seeds:
        if i >= 160 * 1024:
            continue
        idx, _ = r.probe(k, hash_key(k))
        assert not r.probed[idx]
        r.probed[idx] = k
        r.lengths[k] = 1
        r.count += 1
    return r


def read_region(offset, length):
    with (BASE / 'corpora/enwik8.txt').open('rb') as fp:
        fp.seek(offset)
        return fp.read(length)


def run(r, blob, size):
    for start in range(0, len(blob), size):
        window = blob[start:start + size]
        text = window.decode(errors='ignore')
        assert '<|' not in text  # do not model added-token segmentation
        for p, _ in tok.pre_tokenizer.pre_tokenize_str(text):
            r.visit(p, pack(bytes(inverse[c] for c in p)) if 1 <= len(p) <= 15 else 0)


warm = read_region(50_000_000, 256 * 1024)
novel = read_region(1_000_000, 256 * 1024)
for size in (4096, 65536):
    r = initialize()
    seeded = r.count
    run(r, warm, size)
    warm_stats = dict(r.stats)
    r.stats.clear()
    run(r, novel, size)
    assert r.count < N2 * 3 // 4 and r.stats['clear_at_insert'] == 0
    print(json.dumps(dict(oracle=version('tokenizers'), model='gpt-oss', size=size,
                          warm_sha=hashlib.sha256(warm).hexdigest(),
                          novel_sha=hashlib.sha256(novel).hexdigest(),
                          seed_direct=len(seeds), seed_probed=seeded,
                          warm=warm_stats, novel=dict(r.stats))))
