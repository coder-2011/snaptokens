import json, tokenizers
from tokenizers import Tokenizer, models, pre_tokenizers, processors
print('HF version', tokenizers.__version__)
t = Tokenizer(models.BPE(vocab={'a':0,'b':1,'<s>':2,'</s>':3}, merges=[]))
t.pre_tokenizer = pre_tokenizers.WhitespaceSplit()
t.post_processor = processors.TemplateProcessing(single='$A',pair='<s> $A </s> $B:1 </s>:1',special_tokens=[('<s>',2),('</s>',3)])
def dump(e): return {k:getattr(e,k) for k in ['ids','type_ids','special_tokens_mask','attention_mask']}
for special in (False,True):
 for a,b in [('a b','b a'),('','a'),('a',''),('','')]:
  print('pair',repr(a),repr(b),'special',special,json.dumps(dump(t.encode(a,b,add_special_tokens=special)),sort_keys=True))
t.enable_padding(length=4,pad_id=0,pad_type_id=7)
a=t.encode('a',add_special_tokens=False); b=t.encode('b',add_special_tokens=False)
t.no_padding()
print('padded inputs',json.dumps([dump(a),dump(b)],sort_keys=True))
print('padded postprocess',json.dumps(dump(t.post_process(a,b,add_special_tokens=True)),sort_keys=True))
t.post_processor=processors.Sequence([
 processors.TemplateProcessing(single='$A', pair='$A $B:1', special_tokens=[]),
 processors.TemplateProcessing(single='$A', pair='<s> $A $B:1', special_tokens=[('<s>',2)])])
print('two templates',json.dumps(dump(t.encode('a','b',add_special_tokens=True)),sort_keys=True))
