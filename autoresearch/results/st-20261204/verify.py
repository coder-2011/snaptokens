"""Verify this historical archive; do not execute tokenizer or benchmark code."""
from hashlib import sha256
import json
from pathlib import Path
import re
import subprocess
import sys
from urllib.parse import unquote


root = Path(__file__).resolve().parent
for entry in (root / 'files.sha256').read_text().splitlines():
    digest, name = entry.split('  ', 1)
    assert sha256((root / name).read_bytes()).hexdigest() == digest, name
for path in root.rglob('*.json'):
    json.loads(path.read_bytes())
for path in root.rglob('*.jsonl'):
    for line in path.read_text().splitlines():
        if line.strip():
            json.loads(line)
for path in root.rglob('*.md'):
    for ref in re.findall(r'\[[^\]]*\]\(([^)\s]+)\)', path.read_text()):
        if '://' not in ref and not ref.startswith('#'):
            assert (path.parent / unquote(ref.partition('#')[0])).exists(), (path, ref)
prs = json.loads((root / 'pr-inventory.json').read_text())['pull_requests']
assert len([pr for pr in prs if pr['status'] == 'merged']) == 18
assert all(re.fullmatch('[a-f0-9]{40}', pr[k]) for pr in prs for k in ('base', 'head'))
for run in json.loads((root / 'apple/manifest.json').read_text())['runs']:
    data = (root / 'apple' / run['file']).read_bytes()
    assert sha256(data).hexdigest() == run['sha256']
    assert len(data.splitlines()) == run['passed'] and all(b' ... ok' in r for r in data.splitlines())
ci = json.loads((root / 'ci/manifest.json').read_text())['results']
assert len(ci) == 4 and sum(r['allocator_typecheck'] == 'pass' for r in ci) == 3
assert len({r['bindings_sha256'] for r in ci if r['bindgen'] == '0.72.1'}) == 1
for family in ('merged', 'headroom', 'candidates', 'correctness', 'exploratory'):
    subprocess.run([sys.executable, 'verify.py'], cwd=root / family, check=True)
print('Verified archive checksum list, structured data, relative links, PR inventory and native/CI receipts.')
