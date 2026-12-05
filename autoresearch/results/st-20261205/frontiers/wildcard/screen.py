"""Small, deterministic storage simulation. NOT tokenizer timings or parity."""
from pathlib import Path
import struct, hashlib, statistics, sys
root = Path(sys.argv[1])  # directory holding <model>.ids and <model>.pieces traces

def sim(row, spread):
    cap = used = calls = allocated = reads = 0
    for i,L in enumerate(row):
        if cap-used < L+16:
            n=len(row)-i; m=min(256,n)
            if spread and n>=256:
                sampled=sum(sum(row[i+(k*n//16):i+(k*n//16)+16]) for k in range(16))
            else:
                sampled=sum(row[i:i+m]);
            reads+=m
            extra=min((sampled*(n-m)//m)*9//8,1<<26)
            cap=used+max(sampled+extra,L,used//4)+16
            allocated+=cap; calls+=1
        used+=L
    if used and cap>2*used+64:
        cap=used; allocated+=cap; calls+=1
    return calls,allocated,reads,cap,used

def digest(path): return hashlib.sha256(path.read_bytes()).hexdigest()
for name in ('gpt-2','qwen-3','gpt-oss'):
    ids=root/(name+'.ids'); pcs=root/(name+'.pieces'); raw=pcs.read_bytes(); off=4; lens=[]
    while off<len(raw):
        L,=struct.unpack_from('<I',raw,off); lens.append(L); off+=4+L
    assert len(lens)==int.from_bytes(raw[:4],'little') and off==len(raw)
    with ids.open('rb') as f: sample=f.read(4*4096*16)
    rows=[lens[i] for i, in struct.iter_unpack('<I',sample)];print(name,'pieces_sha256',digest(pcs),'ids_first_65536_sha256',hashlib.sha256(sample).hexdigest());print('row / base(calls, cumul requested bytes, sampled IDs, final cap, outlen) / spread(same)')
    bs=[];ss=[]
    for j in range(16):
        row=rows[j*4096:(j+1)*4096];b=sim(row,False);s=sim(row,True);bs.append(b);ss.append(s);print(j,b,s)
    for k in (0,1,2,3):print('sum',k,sum(x[k] for x in bs),sum(x[k] for x in ss))
print('adversarial (h=32 byte piece) strata sample biased to long or short')
for long in (True,False):
    row=[(32 if (i%256<16)==long else 1) for i in range(4096)];print(sim(row,False),sim(row,True))
