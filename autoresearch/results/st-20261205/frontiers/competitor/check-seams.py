"""Untimed oracle checks: independently encode exact pieces at a proposed 64-KiB seam.

This does not invoke or certify Rust's partition planner/added-token guard. The
unmodified wheels are baseline and competitor controls; the seam experiment
invokes HF 0.22.2 twice and compares all IDs to a full original HF encode.
"""
import hashlib
import json
import os
from importlib import metadata
from pathlib import Path

from fastokens._native import Tokenizer as Fast
from snaptokens import Tokenizer as Snap
from tokenizers import AddedToken, Tokenizer as HF

ROOT = Path(os.environ['SNAPTOKENS_BENCH_INPUTS'])
HALF = 32 * 1024
SIZE = 2 * HALF
ALPHA = b'abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ'


def forced_candidate(text):
    raw = text.encode()
    return next((i for i in range(HALF, min(HALF + 4096, len(raw)))
                 if raw[i - 1] in ALPHA and raw[i] in b' \t\r\n'), None)


def shape(prefix, tail):
    raw_prefix, raw_tail = prefix.encode(), tail.encode()
    assert len(raw_prefix) <= HALF and len(raw_tail) <= HALF
    return ('a ' * HALF)[:HALF - len(raw_prefix)] + prefix + tail + \
           ('b ' * HALF)[:HALF - len(raw_tail)]


def digest(raw):
    return hashlib.sha256(raw).hexdigest()


def ids(tok, text):
    return tok.encode(text, add_special_tokens=False).ids


print(json.dumps({'versions': {name: metadata.version(name) for name in
                               ('tokenizers', 'fastokens', 'snaptokens')},
                  'modules': {cls.__name__ + str(i): cls.__module__
                              for i, cls in enumerate((HF, Fast, Snap))}}))
assert metadata.version('tokenizers') == '0.22.2'
fixtures = {
    'newline_and_spaced_slash': shape('nameL', '\n   /a'),
    'CRLF_and_unicode': shape('nameL', '\r\n\u3000中文'),
    'multilingual_before_cut': shape('ภาษา中文🙂éL', ' \u3000Łódź'),
    'NFD_before_cut': shape('cafe\u0301L', ' e\u0301'),
    'no_ascii_anchor': 'x' * SIZE,
}
with (ROOT / 'corpora' / 'enwik8.txt').open('rb') as handle:
    for offset in (123456, 654321, 1234567):
        handle.seek(offset)
        data = handle.read(SIZE)
        # Align within this fixed window to a valid UTF-8 substring.
        text = data.decode('utf-8', errors='ignore')
        fixtures[f'enwik8_{offset}'] = text + ' ' * (SIZE - len(text.encode()))

for name in ('gpt-2', 'qwen-3', 'gpt-oss', 'deepseek-v3-2'):
    path = str(ROOT / 'tokenizers' / f'{name}.json')
    engines = {'hf': HF.from_file(path), 'fast': Fast.from_file(path),
               'snap': Snap.from_file(path)}
    for fixture, text in fixtures.items():
        raw = text.encode()
        assert len(raw) == SIZE
        cut = forced_candidate(text)
        ref = ids(engines['hf'], text)
        row = {'model': name, 'fixture': fixture, 'sha256': digest(raw),
               'cut_byte': cut, 'whole_hf_ids': len(ref)}
        if cut is not None:
            left = ids(engines['hf'], raw[:cut].decode())
            right = ids(engines['hf'], raw[cut:].decode())
            row.update(hf_halves_equal=ref == left + right,
                       left_ids=len(left), right_ids=len(right))
        for engine in ('fast', 'snap'):
            try:
                row[f'{engine}_whole_equal_hf'] = ids(engines[engine], text) == ref
            except ValueError as exc:
                row[f'{engine}_error'] = str(exc)
        print(json.dumps(row))

# Shows why a forced grammar seam alone is insufficient on the full pipeline.
path = str(ROOT / 'tokenizers' / 'gpt-2.json')
hf = HF.from_file(path)
hf.add_tokens([AddedToken('nameL \u2603', normalized=False)])
text = shape('nameL', ' \u2603')
raw = text.encode()
cut = forced_candidate(text)
assert cut == HALF
whole = ids(hf, text)
parts = ids(hf, raw[:cut].decode()) + ids(hf, raw[cut:].decode())
assert whole != parts
print(json.dumps({'added_crossing_negative_control': True, 'cut_byte': cut,
                  'hf_halves_equal': False, 'whole_hf_ids': len(whole),
                  'halved_hf_ids': len(parts), 'sha256': digest(raw)}))
