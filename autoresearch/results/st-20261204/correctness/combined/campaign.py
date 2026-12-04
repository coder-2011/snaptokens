import os
import argparse, array, collections, hashlib, itertools, json, pathlib, random, resource, sys, tempfile, time
import tokenizers as hf
from tokenizers import models, normalizers, pre_tokenizers, processors, decoders
from snaptokens import Tokenizer as Live
from snaptokens._native import DecodeStream

P=argparse.ArgumentParser(); P.add_argument('--seed',type=int,default=72074022); P.add_argument('--generated',type=int,default=16); P.add_argument('--rounds',type=int,default=6); P.add_argument('--models',nargs='*'); A=P.parse_args(); assert hf.__version__=='0.22.2'; start=time.monotonic(); count=collections.Counter(); fail=collections.Counter(); samples={}; manifest={}; root=pathlib.Path(os.environ['TOKENIZER_JSON_DIR']); stroot=pathlib.Path(os.environ['TOKENIZER_ST_DIR']); D=tempfile.TemporaryDirectory(); tmp=pathlib.Path(D.name)
atoms=['', ' ', '\x00', '\r\n', "'ſ", "'S", "꟎'S[", 'Ɤ', '𲳭', '\U00011de0', '\U0001e6e3', '中文', '👩🏾‍🚀', 'e\u0301','é','한글','العربية','\xa0','\u200b','\ufeff','\ufe0f','𐀀','ß','234','１２','foo','ab','<S>','<E>','<tag>','--','\t','\n']
def text(r):
    def unit():
        k=r.randrange(6)
        if k==0:
            c=r.randrange(0x110000-2048); return chr(c if c<0xd800 else c+2048)
        if k==1:return chr(r.randrange(128))
        return r.choice(atoms)
    return (r.choice([' ','a','9'])*r.choice([0,1,15,16,31,32,63,64,65,128]) if r.randrange(3)==0 else '')+''.join(unit() for _ in range(r.randrange(25)))
def gen(i,r):
    chars=list('abc123éſ中▁ '+''.join(['<','>','S','E'])); r.shuffle(chars)
    base=['<unk>','<S>','<E>']+chars
    if i%2==0:
        merges=[]
        for _ in range(16):
            a,b=r.choices(chars,k=2)
            if a+b not in base:base.append(a+b);merges.append((a,b))
        base += [f'<0x{k:02X}>' for k in range(256)]; t=hf.Tokenizer(models.BPE(dict(zip(base,range(len(base)))),merges,unk_token='<unk>',byte_fallback=True))
    else:t=hf.Tokenizer(models.Unigram([(s,-1-r.random()*4) for s in base+['ab','abc','12','▁a']],0))
    t.normalizer=r.choice([normalizers.NFC(),normalizers.Replace('ab','z'),normalizers.Sequence([normalizers.NFC(),normalizers.Replace('é','e')])]); t.pre_tokenizer=r.choice([pre_tokenizers.WhitespaceSplit(),pre_tokenizers.Metaspace()]); t.decoder=decoders.Metaspace(); t.add_special_tokens(['<S>','<E>']); t.add_tokens(['<tag>']); t.post_processor=processors.TemplateProcessing(single='<S> $A <E>',pair='<S> $A <E> $B:1 <E>:1',special_tokens=[('<S>',1),('<E>',2)]); return t

def eq(name,a,b):
    count[name]+=1
    if a!=b:
        key=model+' / '+name;fail[key]+=1
        if key not in samples:samples[key]={'round':it,'row':idx,'loader':loader,'input':repr(ctx)[:400],'expected':repr(b)[:350],'actual':repr(a)[:350]}
def encoding(e):return (e.ids,e.attention_mask,e.type_ids,e.special_tokens_mask,e.n_sequences)
names=(A.models if A.models is not None else sorted(p.stem for p in root.glob('*.json')))+['gen-'+str(i) for i in range(A.generated)]
for model in names:
    genmode=model.startswith('gen-'); r=random.Random(f'{A.seed}:{model}'); t0=time.monotonic(); idx=it=0;loader='load';ctx=model
    if genmode:
        p=tmp/(model+'.json'); generated=gen(int(model[4:]),r); generated.save(str(p)); h=hf.Tokenizer.from_file(str(p)); cached=Live.from_file(str(p),True); sp=p.with_suffix('.st'); assert sp.is_file(); n=Live.from_json_str(p.read_text()); count['generated JSON->.st']+=1
    else:p=root/(model+'.json');sp=stroot/(model+'.st');h=hf.Tokenizer.from_file(str(p));n=Live.from_file(str(p))
    st=Live.from_file(str(sp)); manifest[model]=[hashlib.sha256(q.read_bytes()).hexdigest() for q in [p,sp]]; vocab=sorted(h.get_vocab().values());
    for it in range(A.rounds):
        xs=['',"꟎'ſ[" if it%2==0 else "꟎'S[",'\0'+r.choice(atoms)]+[text(r) for _ in range(r.randint(3,14))]; ys=[text(r) for _ in xs]; pairs=list(zip(xs,ys)); special=it%2==0; expect=[encoding(e) for e in h.encode_batch(xs,add_special_tokens=special)]; expair=[encoding(e) for e in h.encode_batch(pairs,add_special_tokens=special)]; ids=[e[0] for e in expect]; randrows=[r.choices(vocab,k=r.randrange(0,24)) for _ in xs]; skip=it%2==1; dec=h.decode_batch(randrows,skip_special_tokens=skip); chunks=[]; sids=r.choice([x for x in ids if x] or [[vocab[0]]]); prefix=r.randrange(min(4,len(sids))); hp=decoders.DecodeStream(sids[:prefix],skip); pos=prefix
        while pos<len(sids):
            size=r.choice([1,1,2,3]); piece=sids[pos] if size==1 else sids[pos:pos+size]; pos+=size; chunks.append((piece,hp.step(h,piece)))
        for loader,t in [('json',n),('st',st)]:
            actualbatch=t.encode_batch(xs,special); actualpairs=t.encode_pair_batch(pairs,special); flat,offs=t.encode_batch_flat(xs,special); ctx=xs;idx=-1; eq('ffi flat ids',list(array.array('I',flat)),list(itertools.chain.from_iterable(ids)));eq('ffi flat offsets',list(array.array('Q',offs)),list(itertools.accumulate(map(len,ids),initial=0))); ds=t.decode_batch(randrows,skip)
            for idx,x in enumerate(xs):
                ctx=x;eq('scalar encode',encoding(t.encode(x,special)),expect[idx]);eq('batch encode row',encoding(actualbatch[idx]),expect[idx]);ctx=pairs[idx];eq('pair scalar',encoding(t.encode(x,special,pair=ys[idx])),expair[idx]);eq('pair batch row',encoding(actualpairs[idx]),expair[idx]);ctx=randrows[idx];eq('scalar decode sampled IDs',t.decode(ctx,skip),dec[idx]);eq('batch decode sampled IDs row',ds[idx],dec[idx]); tok=r.choice(vocab);ctx=tok;eq('ffi ID->token',t.id_to_token(tok),h.id_to_token(tok));eq('ffi token->ID',t.token_to_id(h.id_to_token(tok)),h.token_to_id(h.id_to_token(tok)))
            ns=DecodeStream(sids[:prefix],skip);ctx=sids
            for idx,(piece,expected) in enumerate(chunks):eq('stream '+('one' if isinstance(piece,int) else 'list'),ns.step(t,piece),expected)
    print(json.dumps({'model':model,'seconds':round(time.monotonic()-t0,3),'cumulative_mismatches':sum(fail.values())}),flush=True)
print(json.dumps(dict(hf=hf.__version__,seed=A.seed,rounds=A.rounds,sha256_json_st=manifest,seconds=round(time.monotonic()-start,3),peak_kib=resource.getrusage(resource.RUSAGE_SELF).ru_maxrss,counts=count,failures=fail,samples=samples),ensure_ascii=True),flush=True);sys.exit(bool(fail))
