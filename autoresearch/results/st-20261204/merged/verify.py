"""Check archived files and recompute point estimates, not bootstrap intervals."""
import hashlib
import json
import math
from pathlib import Path
import re
from statistics import geometric_mean

ROOT = Path(__file__).resolve().parent
manifest = json.loads((ROOT / 'manifest.json').read_text())
for line in (ROOT / 'SHA256SUMS').read_text().splitlines():
    digest, name = line.split('  ', 1)
    if hashlib.sha256((ROOT / name).read_bytes()).hexdigest() != digest:
        raise ValueError(f'checksum mismatch: {name}')
for run in manifest['runs']:
    cells = {}
    aggregates = 0
    for line in (ROOT / run['file']).read_text().splitlines():
        if line.startswith('>>> Suite:'):
            cells = {}
        match = re.match(r'^  ([\w:-]+) +([\d.]+)x ', line)
        if match:
            if match[1] in cells:
                raise ValueError(f'duplicate cell: {line}')
            cells[match[1]] = float(match[2])
        if line.startswith('==='):
            aggregates += 1
            if run['file'] == 'cumulative.txt':
                suite, reported = re.findall(r'^=== (\w+) AGGREGATE: ([\d.]+)x', line)[0]
                expected = {'ENCODE_FAST': 54, 'DECODE': 50, 'LOAD': 20}[suite]
                if len(cells) != expected or abs(geometric_mean(cells.values()) - float(reported)) > 0.00011:
                    raise ValueError(f'{suite}: inconsistent aggregate')
                print(f'{suite}: {len(cells)} cells, {reported}x')
                if suite == 'ENCODE_FAST':
                    strict = [v for k, v in cells.items() if k not in run['allowlisted_cells']]
                    estimate = manifest['cumulative']['encode_sensitivity_geomean_from_52_rounded_cells']
                    if len(strict) != 52 or not math.isclose(geometric_mean(strict), estimate, abs_tol=5e-7):
                        raise ValueError('inconsistent sensitivity estimate')
    text = (ROOT / run['file']).read_text()
    if aggregates != run['aggregates_printed'] or text.count('ms ->') != run['timed_cells']:
        raise ValueError(f'incomplete archive: {run["file"]}')
final = (ROOT / 'cumulative.txt').read_text()
verified = set(re.findall(r'^verify (\S+) \.\.\. OK$', final, re.M))
if verified != {Path(i['name']).stem for i in manifest['inputs'] if i['name'].endswith('.json')}:
    raise ValueError('unexpected parity verdict set')
if final.count('delta:') != 5:
    raise ValueError('unexpected model RSS count')
print(f"Verified {len(manifest['runs'])} matrices, {len(verified)} candidate HF verdicts and five RSS observations.")
