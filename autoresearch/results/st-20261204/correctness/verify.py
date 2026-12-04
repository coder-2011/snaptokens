"""Check archived counters and identities, without executing the campaign."""
import csv
import statistics
import json
import re
from pathlib import Path

ROOT = Path(__file__).resolve().parent


def lines(name):
    return (ROOT / name).read_text().splitlines()


def records(name):
    return json.loads((ROOT / name).read_text())


def campaign(name, real_count, generated_count, comparisons):
    *rows, result = [json.loads(row) for row in lines(f'combined/{name}.jsonl')]
    models = {row['model'] for row in rows}
    assert len(models) == len(rows) == real_count + generated_count
    assert models == set(result['sha256_json_st'])
    assert all(not row['cumulative_mismatches'] for row in rows)
    assert result['hf'] == '0.22.2' and result['seed'] == 72074022
    assert not result['failures'] and not result['samples']
    assert result['counts']['generated JSON->.st'] == generated_count
    assert sum(result['counts'].values()) - generated_count == comparisons
    return result


if __name__ == '__main__':
    full = campaign('full', 14, 24, 98600)
    campaign('smoke', 2, 2, 1892)
    pins = records('combined/pinned-models.json')
    real = {m['name'] for m in pins}
    assert len(pins) == len(real) == 14
    assert real == {row.split()[1] for row in lines('earlier/baseline-gate.txt')}
    for pin in pins:
        digests = [pin['json_sha256'], pin['st_sha256']]
        assert digests == full['sha256_json_st'][pin['name']]
        assert all(re.fullmatch('[0-9a-f]{64}', digest) for digest in digests)
    assert lines('earlier/baseline-valid.txt')[-1].endswith('cases=2240 encode_mismatches=18')
    rust = [dict(item.split('=') for item in row.split()[1:])
            for row in lines('earlier/rust-differential.txt')]
    assert len(rust) == 13
    assert sum(int(r['cases']) for r in rust) == 1799584
    assert sum(int(r['mismatches']) for r in rust) == 44
    assert lines('earlier/python-differential.txt')[-1] == 'PYRESULT models=14 cases=174666 mismatches=870'
    assert lines('scanner/pr72-models.txt')[-1] == 'checks=10128'
    manifest = records('manifest.json')
    for key in ('baseline', 'pr72_head', 'pr74_head'):
        sha = manifest[key]
        ci = records(f'scanner/ci-{sha[:8]}.json')
        assert ci['commit'] == sha
        statuses = {c['name']: c['conclusion'] for c in ci['checks']}
        assert statuses['rust'] == 'success' and statuses['benchmark-harness'] == 'failure'
    retry = [json.loads(line) for line in lines('scanner/qwen-final/prior-guard-retry.jsonl')]
    ratios = [row['arms']['candidate']['warm_ns'] / row['arms']['parent']['warm_ns']
              for row in retry if (row['model'], row['shape']) == ('qwen-3', 'unicode')]
    assert len(retry) == 16 and len(ratios) == 4 and round(statistics.median(ratios), 7) == 1.0547066
    rows = list(csv.DictReader(lines('native/completions.csv')))
    assert len([r for r in rows if r['build_group'] == 'original']) == 6
    follow = records('native/hashed-follow-up.json')['runs']
    assert len(follow) == 6 and sum(r['executions'] for r in follow) == 30300
    assert {(r['target'], r['executions'], r['binary_sha256']) for r in follow} == {
        (r['target'], int(r['executions']), r['binary_sha256'])
        for r in rows if r['build_group'] == 'hashed-follow-up'}
    for row in rows:
        assert row['completion_line'] == f"Done {row['executions']} runs in {row['seconds']} second(s)"
        if row['build_group'] == 'hashed-follow-up':
            assert re.fullmatch('[0-9a-f]{64}', row['binary_sha256'])
    print('OK: 98,600 HF comparisons + 24 constructions; 14 real pins; earlier gates, CI and native receipts reconcile.')
