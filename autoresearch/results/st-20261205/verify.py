"""Check retained observations. Does not build or execute tokenizer code."""
from datetime import datetime
import hashlib
import json
from pathlib import Path
import re
import subprocess
import sys
from urllib.parse import unquote


root = Path(__file__).resolve().parent
files = {p.relative_to(root).as_posix() for p in root.rglob('*')
         if p.is_file() and '__pycache__' not in p.parts and p != root / 'files.sha256'}
checks = dict(line.split('  ', 1)[::-1] for line in (root / 'files.sha256').read_text().splitlines())
assert files == set(checks), files.symmetric_difference(checks)
for name, digest in checks.items():
    assert hashlib.sha256((root / name).read_bytes()).hexdigest() == digest, name
for p in root.rglob('*.json'):
    json.loads(p.read_bytes())
for p in root.rglob('*.jsonl'):
    for line in p.read_text().splitlines():
        if line.strip():
            json.loads(line)
for p in root.rglob('*.md'):
    for ref in re.findall(r'\[[^\]]*\]\(([^)\s]+)\)', p.read_text()):
        if '://' not in ref and not ref.startswith('#'):
            assert (p.parent / unquote(ref.partition('#')[0])).exists(), (p, ref)
local_path = re.compile(r'/(?:tmp|home|Users|root|var/folders)/|[$]HOME|[~]/|Path[.]home|expand[u]ser')
for name in sorted(files):
    hit = local_path.search((root / name).read_text())
    assert hit is None, (name, hit.group())
refs = json.loads((root / 'refs.json').read_text())
assert refs['as_of_utc'] in (root / 'README.md').read_text()
assert datetime.fromisoformat(refs['as_of_utc']).utcoffset().total_seconds() == 0
records = {item['number']: item for item in refs['records']}
assert records[74]['merge'] == refs['main'] and records[74]['status'] == 'merged'
assert records[76]['status'] == records[82]['status'] == 'merged'
assert records[73]['status'] == 'closed' and records[72]['status'] == 'open draft'
assert all(records[n]['status'] == 'closed unmerged' for n in (68, 69, 70))
assert all('merge' not in records[n] for n in (77, 78, 79, 80))
for family in ('wave3', 'mechanisms', 'frontiers'):
    # Each family independently reconciles the original rows it owns.
    subprocess.run([sys.executable, '-B', 'verify.py'], cwd=root / family, check=True)
print(f'OK: {len(files)} checksummed files; no machine-local paths; refs, cutoff and local links verified.')
