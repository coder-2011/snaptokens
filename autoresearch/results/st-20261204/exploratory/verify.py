"""Validate the archived replay rows; no benchmark execution."""
import csv
import hashlib
import json
import re
from pathlib import Path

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
