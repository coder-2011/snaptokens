import json,math,statistics,itertools
from collections import defaultdict
f=list(map(json.loads,open('final-raw.jsonl')));assert len(f)==144
keys=['tiny','short','4k','64k','giant','batch','stream','encode','rss','aggregate']; models=['gpt-2','t5-base','llama-3'];values=defaultdict(list)
for (aa,m,q),g in itertools.groupby(f,key=lambda x:(x['aa'],x['model'],x['quartet'])):
 g=list(g);assert len(g)==4 and sum(x['assignment']=='cand' for x in g)==2
 for k in keys[:-1]:
  v=sum((1 if x['assignment']=='cand' else -1)*math.log(x['maxrss']if k=='rss' else x['times'][k]) for x in g)/2;values[aa,m,k].append(v)
 values[aa,m,'aggregate'].append(statistics.mean(values[aa,m,k][-1] for k in keys[:6]))
for aa in [False,True]:
 for k in keys:values[aa,'panel',k]=list(map(statistics.mean,zip(*(values[aa,m,k]for m in models))))
 for m in [*models,'panel']:
  print(('AA'if aa else 'AB'),m)
  for k in keys:
   v=values[aa,m,k]; assert len(v)==(4 if aa else 8);t=3.182446 if aa else 2.364624;mu=statistics.mean(v);err=t*statistics.stdev(v)/math.sqrt(len(v));print(k,*[round(100*math.expm1(p),2)for p in [mu,mu-err,mu+err]])
