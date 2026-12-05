import json, tempfile, os
from snaptokens import Tokenizer
c={'version':'1.0','added_tokens':[],'normalizer':None,'pre_tokenizer':{'type':'WhitespaceSplit'},'model':{'type':'BPE','vocab':{'a':0,'b':1},'merges':[]},'post_processor':None,'decoder':None}
f=tempfile.NamedTemporaryFile(mode='w',delete=False);json.dump(c,f);f.close();t=Tokenizer.from_file(f.name);os.unlink(f.name)
a=t.encode('a');b=t.encode('b');a.type_ids=[];b.type_ids=[4,5];e=t.post_process(a,b)
print({k:getattr(e,k) for k in ['ids','type_ids','attention_mask','special_tokens_mask']})
