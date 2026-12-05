#!/usr/bin/env python3
"""Report all paired local smoke cases; no calibration or promotion claim."""
import csv
import itertools
import statistics
from pathlib import Path

path = Path(__file__).with_name('timing.csv')
rows = list(csv.DictReader(path.open()))
for case, group in itertools.groupby(rows, key=lambda row: int(row['case'])):
    rounds = list(group)
    r0 = rounds[0]
    assert len(rounds) == 16
    ratios = []
    parent, candidate = [], []
    for rnd, pair in itertools.groupby(rounds, key=lambda row: int(row['round'])):
        entries = {row['variant']: row for row in pair}
        p, c = entries['parent'], entries['candidate']
        assert all(p[k] == c[k] for k in ('kind', 'steps', 'streams', 'digest'))
        parent.append(int(p['wall_ns']))
        candidate.append(int(c['wall_ns']))
        ratios.append(parent[-1] / candidate[-1])
    assert len(ratios) == 8
    # n=8; second/penultimate order statistics have 92.97% nominal
    # coverage for an IID continuous median; report full observations instead
    # of treating shared-host paired runs as calibrated IID samples.
    print(f"{r0['kind']} {r0['steps']:>5s} x {r0['streams']:>4s} "
          f"median {statistics.median(parent) / 1e6:7.3f} / "
          f"{statistics.median(candidate) / 1e6:7.3f} ms; "
          f"median paired {statistics.median(ratios):.3f}x; "
          f"range {min(ratios):.3f}–{max(ratios):.3f}x")
    print('  ratios:', ', '.join(f'{x:.4f}' for x in ratios))
assert len(rows) == 112
