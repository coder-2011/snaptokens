"""Paired by *input*, not between builds. Fresh process per CLI invocation."""
import hashlib,json,os,resource,sys,time
from pathlib import Path
from snaptokens import Tokenizer
base=Path(os.environ['SNAPTOKENS_BENCH_INPUTS']); model,fmt,prior=sys.argv[1:]; path=base/'tokenizers'/f'{model}.{fmt}'
with (base/'corpora/enwik8.txt').open('rb') as f: text=f.read(65536).decode('utf8','ignore')
def rss(): return int(Path('/proc/self/status').read_text().split('VmRSS:')[1].split()[0])
def sample(f):
    r=rss(); n=resource.getrusage(0).ru_minflt; t=time.process_time_ns(); v=f(); ns=time.process_time_ns()-t
    return v, dict(cpu_ns=ns,minor_faults=resource.getrusage(0).ru_minflt-n,rss_delta_kib=rss()-r)
t,l=sample(lambda:Tokenizer.from_file(str(path))); p=None
if prior=='a': _,p=sample(lambda:t.encode('a',False))
o,c=sample(lambda:t.encode(text,False)); row=o.ids
import array
print(json.dumps(dict(model=model,fmt=fmt,prime=prior,load=l,one_byte=p,encode64k=c,ids=len(row),ids_sha256=hashlib.sha256(array.array('I',row)).hexdigest())),flush=True)
