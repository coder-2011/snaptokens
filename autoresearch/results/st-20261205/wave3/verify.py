"""Recheck frozen rows; read-only, no network or tokenizer required."""

from collections import Counter, defaultdict
from pathlib import Path
import hashlib
import json
import math
import statistics
import subprocess
import sys

ROOT = Path(__file__).resolve().parent


def rows(name):
    return [json.loads(line) for line in (ROOT / name).read_text().splitlines()]


def main():
    for line in (ROOT / 'SHA256SUMS').read_text().splitlines():
        expected, name = line.split('  ', 1)
        assert hashlib.sha256((ROOT / name).read_bytes()).hexdigest() == expected, name
    panel = subprocess.check_output([sys.executable, 'final-analyze.py'], cwd=ROOT / 'pr76', text=True)
    assert panel == (ROOT / 'pr76/final-summary.txt').read_text()
    accepted = [r for r in rows('pr68/partial.jsonl') if r['valid']]
    assert Counter(x['model'] for x in accepted) == {'gemma-3': 5, 't5-base': 4}
    ratios = []
    for x in accepted:
        assert max(x['extra']) <= .35 and len(bytes.fromhex(x['exact'])) == 32
        if x['model'] == 'gemma-3':
            arms = defaultdict(list)
            for arm, cells in zip(x['order'], x['rows'], strict=True):
                arms[arm].append(next(c['ns'] for c in cells if c['mode'] == 'warm64k'))
            ratios.append(statistics.geometric_mean(arms['A']) / statistics.geometric_mean(arms['B']))
    assert max(ratios) < 1 and round(statistics.median(ratios), 3) == .889
    (r,) = rows('pr70/smoke-contended.jsonl')
    assert not r['valid'] and max(r['extra']) > .35
    rejected = rows('pr72/resumed-quartets.jsonl')
    assert len(rejected) == 12 and all(r['reject'] for r in rejected)
    solo = [r for r in rows('pr74/solo-guard.jsonl') if r['ok']]
    cells = defaultdict(list)
    for row in solo:
        a, b = (row['arms'][k] for k in ('soloBase', 'soloCand'))
        for k in a:
            if k != 'load':
                cells[row['m'], k].append(a[k][0] / b[k][0])
    assert len(cells) == 18 and all(len(v) == 4 for v in cells.values())
    assert round(statistics.geometric_mean(statistics.median(v) for v in cells.values()), 4) == .9799
    prod = defaultdict(list)
    for row in rows('pr74/solo-production.jsonl'):
        if row['ok']:
            for k, a in row['arms']['baseSoloProd'].items():
                if k != 'load':
                    prod[row['m'], k].append(a[0] / row['arms']['candSoloProd'][k][0])
    assert len(prod) == 12 and all(len(v) == 6 for v in prod.values())
    assert round(statistics.geometric_mean(statistics.median(v) for v in prod.values()), 4) == .9985
    merged = (ROOT / 'pr74/merged-main-parity.txt').read_text().splitlines()
    sources = json.loads((ROOT / 'sources.json').read_text())
    assert merged[0] == 'commit ' + sources['git']['pr74-merge']
    assert sum(' pass cumulative=' in line for line in merged) == 14 and merged[-1] == 'checks=9776'
    assert [line.split(', Unicode17')[0] for line in merged[4:6]] == [
        'phi-4-mini: [3413, 70067]', 'gpt-oss: [3413, 70067]']
    runs = defaultdict(list)
    for r in rows('w3-14/gpt2-cold-hash.jsonl'):
        assert min(r['idle'], r['idle_all']) >= .70
        runs[r['r']].append(statistics.median(x['ns'] / x['bytes'] for x in r['rows']))
    diffs = []
    for i, (first, mid, last) in sorted(runs.items()):
        ratio = math.sqrt(first * last) / mid
        diffs.append(100 * ((1 / ratio if i % 2 else ratio) - 1))
    assert len(diffs) == 6 and max(diffs) < 0 and round(statistics.median(diffs), 2) == -2.47
    print('Verified archive: 144 decoder processes, 9 accepted #68 quartets, #70/#72 gates, 12 #74 pairs, the merged #74 receipt, 6 hash triples.')


if __name__ == '__main__':
    main()
