import ctypes,hashlib,json,os,resource,statistics,sys,time
import snaptokens, snaptokens._native
path=snaptokens._native.__file__
config={'version':'1.0','added_tokens':[],'normalizer':None,'pre_tokenizer':{'type':'WhitespaceSplit'},'model':{'type':'BPE','vocab':{'a':0,'b':1,'<s>':2,'</s>':3},'merges':[]},'post_processor':{'type':'TemplateProcessing','single':[{'Sequence':{'id':'A','type_id':0}}],'pair':[{'SpecialToken':{'id':'<s>','type_id':0}},{'Sequence':{'id':'A','type_id':0}},{'SpecialToken':{'id':'</s>','type_id':0}},{'Sequence':{'id':'B','type_id':1}},{'SpecialToken':{'id':'</s>','type_id':1}}],'special_tokens':{'<s>':{'id':'<s>','ids':[2],'tokens':['<s>']},'</s>':{'id':'</s>','ids':[3],'tokens':['</s>']}}},'decoder':None}
t=snaptokens.Tokenizer.from_json_str(json.dumps(config))
lib=ctypes.CDLL(os.environ['ALLOC_COUNT_LIB']); lib.alloc_snapshot.argtypes=[ctypes.POINTER(ctypes.c_uint64),ctypes.POINTER(ctypes.c_uint64)]
def snap():
 a=ctypes.c_uint64();b=ctypes.c_uint64();lib.alloc_snapshot(ctypes.byref(a),ctypes.byref(b));return a.value,b.value
print(json.dumps({'ext':path,'sha256':hashlib.sha256(open(path,'rb').read()).hexdigest()}))
for n,pad in [(8,False),(128,False),(128,True),(4096,True)]:
 t.no_padding()
 if pad:t.enable_padding(length=n*2,pad_id=0,pad_type_id=7)
 a=t.encode('a '*n,add_special_tokens=False); b=t.encode('b '*n,add_special_tokens=False); t.no_padding()
 def work():return t.post_process(a,b)
 for _ in range(20):work()
 before=snap(); reps=100
 for _ in range(reps):work()
 after=snap();samples=[]
 for _ in range(7):
  start=time.perf_counter_ns()
  for _ in range(reps):work()
  samples.append((time.perf_counter_ns()-start)/reps)
 print(json.dumps({'n':n,'padded':pad,'alloc_calls':(after[0]-before[0])/reps,'alloc_bytes':(after[1]-before[1])/reps,'ns_per_call_median':statistics.median(samples),'all_samples':samples,'maxrss_kib_process_highwater':resource.getrusage(resource.RUSAGE_SELF).ru_maxrss}))
