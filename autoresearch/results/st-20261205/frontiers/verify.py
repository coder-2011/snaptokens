"""Validate archived observations; no network, tokenizer imports or builds."""
import ast
import csv
import hashlib
import json
from pathlib import Path
import re
import subprocess
import sys

here = Path(__file__).resolve().parent
text = lambda name: (here / name).read_text()
rows = lambda name: [json.loads(line) for line in text(name).splitlines()]
for row in text('SHA256SUMS').splitlines():
    digest, name = row.split('  ', 1)
    assert hashlib.sha256((here / name).read_bytes()).hexdigest() == digest, name
m = json.loads(text('manifest.json'))
assert m['local_git_objects_at_audit']['stream'][1]['reachable_from_392ce3bc'] is False
archived = dict(row.split('  ./', 1)[::-1] for row in text('SHA256SUMS').splitlines())
assert len(m['path_redacted_files']) == 13
for name in m['path_redacted_files']:
    # The original digest is retained; the archived bytes must differ from it.
    assert archived[name] != m['source_sha256'][name], name
redacted = ''.join(text(name) for name in m['path_redacted_files'])
assert all(placeholder in redacted for placeholder in m['path_placeholders'])
for lane in ['stream', 'competitor']:
    script = {'stream': 'summarize.py', 'competitor': 'summarize-timing.py'}[lane]
    actual = subprocess.check_output([sys.executable, '-B', str(here / lane / script)], text=True)
    assert actual == text(f'{lane}/timing-summary.txt')
assert text('competitor/timing-summary.txt').endswith('memory gate False\nREJECT\n')
seams = rows('competitor/check-seams.jsonl')
assert len(seams) == 34 and seams[-1]['hf_halves_equal'] is False
assert all(x['fast_whole_equal_hf'] and x['snap_whole_equal_hf'] for x in seams[1:-1])
assert len(re.findall('^two-part parity ', text('competitor/rust-parity.log'), re.M)) == 20
cache = rows('competitor/replay-vacancy.jsonl')
assert [(r['size'],r['novel']['pieces'],r['novel']['true_short_miss'],r['novel']['redundant_probe_loads']) for r in cache] == [(4096,58443,3549,15538),(65536,58397,3535,15434)]
mem = re.findall(r'^(?:ascii|unicode|withheld|burst),.+$',text('stream/checks.log'), re.M)
assert len(mem) == 16 and mem[:8] == mem[8:]
stream = list(csv.DictReader(text('stream/timing.csv').splitlines()))
assert len(stream) == 112 and len({(r['case'],r['round'],r['variant']) for r in stream}) == 112
norm = text('normalize/exact86.txt'); assert norm == text('normalize/exact71.txt')
assert norm.count('equal False') == norm.count('equal True') == 2
char = [json.loads(l) for l in text('normalize/charsmap.txt').splitlines() if l.startswith('{')]
assert len(char)==14 and [x['label'] for x in char if x['whole_bypass']] == ['zh']
wiki = [x for x in char if x['label'].startswith('enwik8')]; assert len(wiki)==4 and all(x['reference_changes_input'] for x in wiki)
paired={}
for l in text('pairs/differential.out').splitlines()[2:]:
    kind,which,payload=l.split(' ',2); paired[kind,which] = json.loads(payload)
a,b=paired['padded','HF'],paired['padded','Snap']; assert a['ids']==b['ids'] and a['type_ids']==b['type_ids']
assert a['attention_mask']!=b['attention_mask'] and a['special_tokens_mask']!=b['special_tokens_mask']
assert paired['chain','HF']['ids']==[2,0,1] and paired['chain','Snap']['ids']==[0,1]
lines=text('wildcard/screen.txt').splitlines(); blocks=[]
for line in lines:
    if 'pieces_sha256' in line: blocks.append([])
    if re.match(r'^\d+ \(',line):
        match=re.fullmatch(r'(\d+) (\(.+?\)) (\(.+\))',line); index,old,new=match.groups()
        assert int(index)==len(blocks[-1]); blocks[-1].append((ast.literal_eval(old),ast.literal_eval(new)))
assert list(map(len,blocks))==[16,16,16]
assert [(sum(a[0] for a,b in g),sum(b[0] for a,b in g)) for g in blocks]==[(26,17),(19,17),(20,16)]
assert '13458' in lines[-2] and '158480' in lines[-2]
for f, candidate, ordinary in [('perf-probe.out','d0d29ebf',20), ('perf-fastpath.out','be703d2b',5)]:
    data = rows('pairs/'+f); assert len(data)==20
    assert [data[i]['sha256'][:8] for i in (0,5,10,15)]==['9bec8f47',candidate,candidate,'9bec8f47']
    for i in (0,5,10,15):
        a,b,c,d=data[i+1:i+5]; base=i in (0,15)
        assert [x['n'] for x in (a,b,c,d)] == [8,128,128,4096]
        assert all(len(x['all_samples'])==7 for x in (a,b,c,d))
        assert a['alloc_calls']==b['alloc_calls']==(5 if base else ordinary)
        assert (c['alloc_bytes'],d['alloc_bytes'])==((8240,262192) if base else (30840,983160))
print('Verified 24 rival-inspired encode cells, 56 stream pairs, 8 memory pairs, 48 output-sizing rows and focused parity counterexamples.')
