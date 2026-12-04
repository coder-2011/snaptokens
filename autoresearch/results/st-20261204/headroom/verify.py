"""Check archived stdout/row counts and re-aggregate the prior Git-tracked matrix."""
import collections
import hashlib
import json
import re
import statistics
from pathlib import Path

here = Path(__file__).resolve().parent
manifest = json.loads((here / 'manifest.json').read_text())
for name, count in [('gpt-oss-isolated', 9), ('four-model-rotating', 32),
                    ('five-model-preliminary', 55), ('repeated-input', 37)]:
    data = (here / 'competitors' / (name + '.txt')).read_bytes()
    assert hashlib.sha256(data).hexdigest() == manifest[name].get('archived_stdout_sha256', manifest[name]['original_stdout_sha256'])
    assert sum(b'|' in line and bool(re.search(rb'\dus\b', line)) for line in data.splitlines()) == count
    compile((here / 'competitors' / (name + '.py')).read_bytes(), name, 'exec')
profiles = sorted((here / 'profiles').glob('*.txt'))
assert len(profiles) == 2
for path in profiles:
    blocks = re.findall(r'^=== PROFILE: (.+?) \((\d+) iters, [^\n]+?, (\d+) samples\) ===\n((?: +[^\n]+\n)+)', path.read_text(), re.M)
    assert len(blocks) == len({b[0] for b in blocks}) == 38
    for _, iters, samples, rows in blocks:
        hits = re.findall(r'^\s*([.\d]+)%\s+\(\s*(\d+)\)\s+.+$', rows, re.M)
        assert 0 < len(hits) <= 10 and int(iters) > 0
        assert sum(int(n) for _, n in hits) <= int(samples)
        assert all(abs(float(p) - 100 * int(n) / int(samples)) <= 0.051 for p, n in hits)

root = here.parents[3] / 'benchmarks/data/2026-09-09/gcp-regeneration'
ratios = collections.defaultdict(list)
for path in sorted(root.glob('*/generic/*.jsonl')):
    cells = collections.defaultdict(list)
    for line in path.read_text().splitlines():
        r = json.loads(line)
        if r['kind'] == 'measurement':
            cells[r['implementation']].append(r['mib_per_s'])
            shape = (r['corpus'], r['batch'])
    if cells['snaptokens'] and cells['gigatoken']:
        ratios[shape].append(statistics.median(cells['snaptokens']) / statistics.median(cells['gigatoken']))
assert sum(map(len, ratios.values())) == 210
for shape, expected in [(('enwik8-140', 32), 0.789), (('enwik8-140', 512), 2.275),
                        (('enwik8-65536', 1), 0.967)]:
    assert round(statistics.geometric_mean(ratios[shape]), 3) == expected
print('Verified 133 competitor output rows, 76 profiles, and 210 earlier paired throughput cells.')
