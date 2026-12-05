"""Tiny valid ByteLevel vocab; known bytes and unavailable single-byte spelling."""
import json, tempfile
from pathlib import Path
from snaptokens import Tokenizer as Snap
from tokenizers import Tokenizer as HF, __version__
assert __version__ == '0.22.2'
for ignore in (False, True):
    program={'model':{'type':'BPE','vocab':{'a':0,'ab':1},'merges':[],'ignore_merges':ignore},'pre_tokenizer':{'type':'ByteLevel','add_prefix_space':False,'trim_offsets':True,'use_regex':True}}
    with tempfile.TemporaryDirectory() as tmp:
        jf=Path(tmp)/'tiny.json'; sf=jf.with_suffix('.st'); jf.write_text(json.dumps(program)); hf=HF.from_file(str(jf)); j=Snap.from_file(str(jf)); Snap.from_file(str(jf),st_cache=True); assert sf.exists(); s=Snap.from_file(str(sf)); print('ignore',ignore,'st_bytes',sf.stat().st_size)
        for text in ['a','ab','b']:
            row=[]
            for tok in (hf,j,s):
                try: row.append(tok.encode(text,add_special_tokens=False).ids)
                except Exception as e: row.append(f'{type(e).__name__}: {e}')
            print(repr(text),'HF0.22.2 / json / st:',row)
