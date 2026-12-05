import hashlib,json,tempfile,os
import tokenizers, snaptokens, snaptokens._native
from tokenizers import Tokenizer, models, pre_tokenizers, processors
print('HF',tokenizers.__version__,tokenizers.__file__)
p=snaptokens._native.__file__; print('Snap extension',p,hashlib.sha256(open(p,'rb').read()).hexdigest())
t=Tokenizer(models.BPE(vocab={'a':0,'b':1,'<s>':2,'</s>':3},merges=[])); t.pre_tokenizer=pre_tokenizers.WhitespaceSplit()
t.post_processor=processors.TemplateProcessing(single='$A',pair='<s> $A </s> $B:1 </s>:1',special_tokens=[('<s>',2),('</s>',3)])
def load():
 f=tempfile.NamedTemporaryFile(mode='w',suffix='.json',delete=False); f.write(t.to_str()); f.close()
 try: return snaptokens.Tokenizer.from_file(f.name)
 finally: os.unlink(f.name)
def dump(e): return {k:getattr(e,k) for k in ['ids','type_ids','special_tokens_mask','attention_mask']}
s=load()
for x in [t,s]: x.enable_padding(length=4,pad_id=0,pad_type_id=7)
inputs=[(x.encode('a',add_special_tokens=False),x.encode('b',add_special_tokens=False)) for x in [t,s]]
for x in [t,s]: x.no_padding()
for name,x,(a,b) in zip(['HF','Snap'],[t,s],inputs): print('padded',name,json.dumps(dump(x.post_process(a,b,add_special_tokens=True)),sort_keys=True))
t.post_processor=processors.Sequence([processors.TemplateProcessing(single='$A',pair='$A $B:1',special_tokens=[]),processors.TemplateProcessing(single='$A',pair='<s> $A $B:1',special_tokens=[('<s>',2)])])
s=load()
for name,x in [('HF',t),('Snap',s)]: print('chain',name,json.dumps(dump(x.encode('a',pair='b',add_special_tokens=True)),sort_keys=True))
