"""Minimal byte-preserving pipeline: no Split or scanner grammar involved."""
import json
import tokenizers
import snaptokens
from tokenizers import Tokenizer, models, pre_tokenizers, normalizers
assert tokenizers.__version__ == '0.22.2'
bs = list(range(33,127)) + list(range(161,173)) + list(range(174,256)); letters = {b:chr(b) for b in bs}
for i,b in enumerate(x for x in range(256) if x not in bs): letters[b]=chr(256+i)
hf = Tokenizer(models.BPE({v:k for k,v in letters.items()}, [])); hf.normalizer=normalizers.NFC(); hf.pre_tokenizer=pre_tokenizers.ByteLevel(add_prefix_space=False, use_regex=False)
st = snaptokens.Tokenizer.from_json_str(hf.to_str()); print('HF',tokenizers.__version__)
for s in ['e\u0301','\U000105d2\u0307','\U000105c9','a\U0001e4ec\u0300']:
 a=hf.encode(s,add_special_tokens=False).ids; b=st.encode(s,add_special_tokens=False).ids; print(ascii(s),ascii(hf.normalizer.normalize_str(s)),a,b,'equal',a==b)
