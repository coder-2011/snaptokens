"""Summarize the predeclared two-round timing screen; reject incomplete arms."""
from collections import defaultdict
from math import exp, log
from pathlib import Path
from statistics import median

raw = Path(__file__).with_name('timing.log').read_text().splitlines()
phases = ['first', 'warm', 'novel', 'noanchor']
rows = defaultdict(dict)
parity = set()
for line in raw:
    if line.startswith('CELL '):
        _, rnd, model, workers, arm = line.split()
        cell = (int(rnd), model, int(workers), arm)
    if 'DIAG ' in line:
        _, model, arm, workers, phase, calls, elapsed, rss, peak = line[line.index('DIAG '):].split()
        assert (model, int(workers), arm) == cell[1:]
        assert phase not in rows[cell]
        rows[cell][phase] = (int(elapsed) / max(int(calls), 1), int(rss), int(peak))
    if line.startswith('PARITY '):
        assert int(line.split()[4]) == 35
        parity.add(cell)

assert rows.keys() == parity and len(parity) == 24, f'incomplete: {len(parity)}/24 complete cells'
assert all(set(row) == set(['before'] + phases) for row in rows.values())
worst_first = 0
worst_control = 1
novel = []
max_rss = max_peak = 0
mem_ok = True
for workers in [1, 2]:
    for model in ['gpt-2', 'gpt-oss', 'qwen-3']:
        arms = {a: [rows[r,model,workers,a] for r in [1,2]] for a in ['serial','forced']}
        ratios = {p: [base[p][0] / cand[p][0] for base,cand in zip(*arms.values())] for p in phases}
        rss = [median(r['noanchor'][1] for r in a) for a in arms.values()]
        peak = [median(r['noanchor'][2] for r in a) for a in arms.values()]
        print(f'{workers} {model}: time serial/forced ' + ' '.join(f'{p}={median(rs):.3f}x({rs[0]:.3f}/{rs[1]:.3f})' for p,rs in ratios.items()))
        print(f'  median RSS {rss[0]:.0f}->{rss[1]:.0f} KiB, peak {peak[0]:.0f}->{peak[1]:.0f} KiB')
        if workers != 2:
            continue
        novel.append(median(ratios['novel']))
        worst_first=max(worst_first, 1/median(ratios['first']))
        worst_control=min(worst_control, median(ratios['warm']), median(ratios['noanchor']))
        for old,new in (rss,peak):
            mem_ok &= new <= old * 1.05 and new <= old + 4096
geomean = exp(sum(map(log, novel))/len(novel))
print(f'two-worker novel geometric mean {geomean:.3f}x, worst novel {min(novel):.3f}x, worst first cand/base {worst_first:.3f}x, worst control {worst_control:.3f}x, memory gate {mem_ok}')
print('ADMIT' if geomean >= 1.10 and min(novel) >= 1.03 and worst_first <= 1.10 and worst_control >= 0.95 and mem_ok else 'REJECT')
