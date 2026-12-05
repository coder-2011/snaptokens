"""Check local receipts; never run benchmarks or compile candidate code."""
import csv
import hashlib
import json
import math
from pathlib import Path
import random
import re
from statistics import mean, median

ROOT = Path(__file__).resolve().parent


def text(name):
    return (ROOT / name).read_text()


def require(condition, reason):
    if not condition:
        raise ValueError(reason)


def check_integrity():
    listed = set()
    for line in text('SHA256SUMS').splitlines():
        digest, path = line.split('  ', 1)
        require(hashlib.sha256((ROOT / path).read_bytes()).hexdigest() == digest, path)
        listed.add(path)
    files = {p.relative_to(ROOT).as_posix() for p in ROOT.rglob('*') if p.is_file()}
    require(files == listed | {'SHA256SUMS'}, 'unexpected or missing file')


def check_csr():
    for path, expected in [('short', [1.076, .926]), ('raw', [1.119, .952])]:
        trials = text('csr/' + path + '.txt').split('limit=0\n')[-1]
        times = {(int(i), int(v)): int(ns) for i, v, ns in re.findall(r'^time (\d+) (\d+) (\d+)$', trials, re.M)}
        require(len(times) == 36, 'CSR trial count')
        for v in (1, 2):
            ratio = median(times[i, 0] / times[i, v] for i in range(12))
            require(round(ratio, 3) == expected[v - 1], 'CSR lookup ratio')
    cases = {}
    for line in text('csr/e2e.txt').splitlines():
        model, fmt, seed, arm, *values = line.split()
        cases[model, fmt, int(seed), int(arm)] = list(map(int, values))
    require(len(cases) == 32, 'CSR integrated count')
    for line in text('csr/summary.txt').splitlines():
        m, f, _, *fields = line.split()
        for i in range(4):
            require(cases[m, f, i, 0][0] == cases[m, f, i, 1][0], 'token count')
        for j in (1, 2, 3):
            ratio = median(cases[m, f, i, 0][j] / cases[m, f, i, 1][j] for i in range(4))
            require(abs(ratio - float(fields[j-1])) <= 5.1e-5, 'CSR integrated ratio')


def check_ragged():
    data = {}
    for p in (ROOT / 'ragged').glob('*.jsonl'):
        for line in p.read_text().splitlines():
            v = json.loads(line)
            k = (v['phase'], v['pair'], v['model'], v['side'])
            require(k not in data and len(v['cells']) == 25, 'ragged process geometry')
            data[k] = v['cells']
    require(len(data) == 56, 'ragged process count')
    stats = json.loads(text('ragged/timing-aa-summary.json'))
    for phase in ('same', 'rebuild'):
        logs = []
        for i in range(6):
            a, b = [data[phase, i, 'gemma-3', side] for side in (0, 1)]
            logs.append(mean(math.log(a[k][0]/b[k][0]) for k in a if k.startswith('1/')))
        rng = random.Random(4103)
        boot = sorted(math.exp(median(logs[i] for i in rng.choices(range(6), k=6))) for _ in range(4000))
        result = (math.exp(median(logs)), boot[100], boot[3899])
        require(all(math.isclose(a, b) for a,b in zip(result, stats[phase]['primary'])), 'ragged primary interval')
        require(result[2] - result[1] > .10, 'ragged stop gate')
    for arm, expected in [('bfc61710', (67,84292)), ('677aad23', (35,83780))]:
        with (ROOT / 'ragged' / (arm+'-gemma-3.tsv')).open() as f:
            rows = list(csv.reader(f, delimiter='\t'))[1:]
        r = next(row for row in rows if row[1]=='512' and row[4]=='true')
        cols = list(zip(*(map(int, s.split(':')) for s in r[6:])))
        require(tuple(map(median, cols)) == expected, 'ragged allocation medians')


def check_startup_snapshot():
    probes = [json.loads(v) for v in text('startup/probe.jsonl').splitlines()]
    require(len(probes)==4 and len({v['ids_sha256'] for v in probes})==1 and all(v['ids']==18401 for v in probes), 'startup digest')
    rows = [v.split('\t') for v in text('startup/current.out').splitlines()]
    require(len(rows) == 50 and all(r[4]==r[5] for r in rows), 'startup loader consistency')
    require(sum(r[0].startswith('sparse') and r[4]!='Ok('+r[3]+')' for r in rows)==14, 'sparse mismatches')
    require(all(r[4]=='Ok('+r[3]+')' for r in rows if r[0].startswith('all-known')), 'complete controls')
    for model, equal in [('qwen-3',False), ('t5-base',True)]:
        require((text(f'snapshot/{model}.generated.txt')==text(f'snapshot/{model}.candidate.generated.txt'))==equal, 'generated snapshot')
    require('test result: ok. 11 passed;' in text('snapshot/unit-tests.txt'), 'snapshot tests')

    paired = [json.loads(line) for line in text('snapshot/screen-rows.jsonl').splitlines()]
    require(len(paired) == 48 and all(row['exit'] == 0 for row in paired), 'snapshot pairs')
    require(all(r['rss_kib']==55780 for r in paired if r['model']=='t5-base'), 'T5 inherited HWM floor')
    for model, rss, wall in [('qwen-3', -10976, .991), ('gemma-3', -44, 1.016), ('t5-base', 0, .995)]:
        deltas, ratios = [], []
        for pair in range(8):
            both = sorted((r for r in paired if r['model']==model and r['pair']==pair), key=lambda r:r['position'])
            order = ''.join(r['label'] for r in both)
            require(order == ('AA' if pair >= 6 else 'AB' if pair%2==0 else 'BA'), 'snapshot order')
            if pair < 6:
                a, b = sorted(both, key=lambda r:r['label'])
                deltas.append(b['rss_kib'] - a['rss_kib'])
                ratios.append(a['wall_s'] / b['wall_s'])
        require(median(deltas)==rss and round(median(ratios), 3)==wall, 'snapshot paired estimate')


if __name__ == '__main__':
    check_integrity()
    check_csr()
    check_ragged()
    check_startup_snapshot()
    print('Verified CSR replay and 32 integrated arms, 56 ragged processes, allocation medians, startup oracle rows and snapshot fixtures and 48 fresh creation processes.')
