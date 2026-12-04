"""Validate the archived replay rows; no benchmark execution."""
from collections import defaultdict
import csv
import hashlib
import json
import re
from pathlib import Path
from statistics import median

root = Path(__file__).resolve().parent
manifest = json.loads((root / 'manifest.json').read_text())
for name, checksum in manifest['sha256'].items():
    assert hashlib.sha256((root / name).read_bytes()).hexdigest() == checksum, name


def corpus_rows(arm):
    name = {'base': 'hash_base.tsv', 'candidate': 'hash_new.tsv'}[arm]
    with (root.parent / 'candidates/w3-15' / name).open() as f:
        rows = list(csv.reader(f, delimiter='\t'))
    assert len(rows) == 180
    assert all(op == 'hash' and re.fullmatch('[a-f0-9]{16}', h) and int(n) >= 0
               for _, op, model, corpus, h, n in rows)
    assert len({r[2] for r in rows}) == 12 and len({r[3] for r in rows}) == 15
    pairs = {(r[2], r[3]): r[4:] for r in rows}
    assert len(pairs) == 180
    return pairs


assert corpus_rows('base') == corpus_rows('candidate')
lines = (root / 'cache-simulation.txt').read_text().splitlines()
assert len(lines) == 18
for i in range(0, 18, 6):
    hot = [float(re.search(r'hot ([\d.]+)%', row)[1]) for row in lines[i+1:i+6]]
    improvement = (hot[2] - hot[0]) / (100 - hot[0])
    assert 0.11 <= improvement < 0.14
    print(lines[i].split()[0], f'{improvement:.2%} fewer simulated warm misses')
print('180 matching model/corpus fingerprints and token counts')

cells = defaultdict(lambda: defaultdict(list))
sums = defaultdict(set)
lines = (root / 'gemma-results.txt').read_text().splitlines()
assert len(lines) == 96
for row, memory in zip(lines[::2], lines[1::2]):
    arm, mode, size, repeats, seconds, digest = row.split()
    assert int(size) * int(repeats) == 4 * 1024**2 and re.fullmatch(r'rss_kb=\d+', memory)
    cells[mode, int(size)][arm].append(float(seconds))
    sums[mode, int(size)].add(digest)
for mode, expected in [('warm', [0.869, 0.999, 0.977]), ('novel', [0.929, 0.909, 0.935])]:
    for size, result in zip([512, 4096, 65536], expected):
        arms = cells[mode, size]
        assert len(arms['base']) == len(arms['cand']) == 4 and len(sums[mode, size]) == 1
        assert round(median(arms['base']) / median(arms['cand']), 3) == result
