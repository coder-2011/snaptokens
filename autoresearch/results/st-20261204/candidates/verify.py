"""Verify archived bytes and reconstruct point estimates; no models or builds needed."""

from collections import defaultdict
from pathlib import Path
import hashlib
import json
import math
import statistics as s

ROOT = Path(__file__).resolve().parent


def rows(path):
    return [json.loads(line) for line in (ROOT / path).read_text().splitlines()]


def logmedian(values):
    return math.exp(s.median(map(math.log, values)))


def matrix(number, rev, n):
    data = rows(f'pr{number}/matrix.jsonl')
    cells = defaultdict(list)
    for pair in data:
        assert pair['gate'] <= 0.30 and len(bytes.fromhex(pair['exact'])) == 32
        if max(pair['extra'].values()) > 0.35:
            continue
        arms = pair['rows']
        for a, b in zip(arms['86dcfea1'], arms[rev], strict=True):
            assert a['mode'] == b['mode'] and a['hwm'] >= a['rss'] > 0
            cells[pair['model'] + '/' + a['mode']].append(a['ns'] / b['ns'])
    assert len(cells) == n and all(len(v) == 8 for v in cells.values())
    summary = json.loads((ROOT / f'pr{number}/matrix.summary.json').read_text())
    for key, ratios in cells.items():
        assert math.isclose(logmedian(ratios), summary['cells'][key]['median_ci'][0])
    aggregate = s.geometric_mean(logmedian(v) for v in cells.values())
    assert math.isclose(aggregate, summary['aggregate'][0])
    print(f'#{number}: {n} cells, {len(data)} attempts, aggregate {aggregate:.5f}x')


def main():
    for line in (ROOT / 'rows.sha256').read_text().splitlines():
        digest, name = line.split('  ')
        assert hashlib.sha256((ROOT / name).read_bytes()).hexdigest() == digest, name
    matrix(68, '5468e485', 36)
    matrix(69, '4c18c226', 84)
    smoke = rows('pr68/confirmation/smoke.jsonl')
    measured = rows('pr68/confirmation/measured-incomplete.jsonl')
    assert sum(x['valid'] for x in smoke) == 4 and sum(x['valid'] for x in measured) == 1
    for x in smoke + measured:
        assert x['valid'] == (max(x['extra']) <= 0.35)
    for model, mode in [('gemma-3', 'warm64k'), ('deepseek-v3-2', 'novel4k')]:
        ab_aa = []
        for arm in ('4c18c226', 'aaaa'):
            sample = []
            for seed in range(8):
                records = rows(f'pr69/confirmation/{arm}-{seed}.jsonl')
                (x,) = [r for r in records if r['model'] == model and max(r['extra'].values()) <= 0.35]
                times = {v: next(item['ns'] for item in x['rows'][v] if item['mode'] == mode) for v in x['rows']}
                sample.append(times['86dcfea1'] / times[arm])
            ab_aa.append(sample)
        print(f'#69 {model}/{mode}: descriptive matched A/B divided by A/A {logmedian(a/b for a,b in zip(*ab_aa)):.5f}x')
    for phase in ('timing', 'aa', 'pinned'):
        if not (ROOT / f'pr71/{phase}.jsonl').exists():
            continue
        groups = defaultdict(list)
        for x in rows(f'pr71/{phase}.jsonl'):
            for k, a in x['A'].items():
                b = x['B'][k]
                assert len(a) == len(b) == 3
                groups[x['model'], k].append(a[0] / b[0])
        if groups:
            for control in (False, True):
                ratios = [s.median(v) for (_, k), v in groups.items() if k.endswith('control') == control]
                print(f'#71 {phase} {"control" if control else "affected"}: {s.geometric_mean(ratios):.5f}x')
    for x in rows('pr71/rss.jsonl'):
        assert x['A']['sha'] == x['B']['sha']
    cells = defaultdict(list)
    for x in rows('w3-10/smoke.jsonl'):
        if not x['valid']:
            continue
        for cell in zip(*x['rows'], strict=True):
            a, b = ([v['ns'] for arm, v in zip(x['order'], cell) if arm == name] for name in 'AB')
            cells[x['model'], cell[0]['mode']].append(s.geometric_mean(a) / s.geometric_mean(b))
    assert len(cells) == 24
    print(f'W3-10: {s.geometric_mean(logmedian(v) for v in cells.values()):.5f}x')
    def fingerprints(arm):
        return [line.split('\t')[1:] for line in (ROOT / f'w3-15/hash_{arm}.tsv').read_text().splitlines()]
    assert len(fingerprints('base')) == 180 and fingerprints('base') == fingerprints('new')
    assert len(rows('w3-16/confirm-json.jsonl')) == 72 and len(rows('w3-16/value-st.jsonl')) == 64


if __name__ == '__main__':
    main()
