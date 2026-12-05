"""Tiny structural bound: whole-input starts that cannot match any trie key.
No new normalizer or timing. Inputs include printed literal witnesses and four
small, fixed enwik8 slices from the existing development corpus (no network).
"""
import base64,hashlib,json,os,struct
from pathlib import Path
from tokenizers import Tokenizer,__version__
assert __version__=='0.22.2'
h=Path(os.environ['SNAPTOKENS_BENCH_INPUTS']);p=h/'tokenizers/t5-base.json'; data=p.read_bytes(); m=base64.b64decode(json.loads(data)['normalizer']['precompiled_charsmap']); num=struct.unpack_from('<I',m)[0]; t=struct.unpack_from('<%dI'%(num//4),m,4)
def offset(n): return (n>>10)<<((n&512)>>6)
r=offset(t[0]);hit=lambda b:b!=0 and t[r^b]&0x800000ff==b
norm=Tokenizer.from_str(data.decode()).normalizer
print('hf',__version__,'tokenizer_sha256',hashlib.sha256(data).hexdigest(),'charsmap_sha256',hashlib.sha256(m).hexdigest());print('missing lead bytes',','.join('%02x'%b for b in range(194,245) if not hit(b)))
ss=[('zh','今天我们去图书馆读书然后一起回家'),('ja','今日は駅で友達と待ち合わせをしました。'),('ru','Сегодня мы встретились у библиотеки.'),('ar','أقرأ اليوم كتابًا في المكتبة.'),('hi','आज हम पुस्तकालय में मिले।'),('ko','오늘 우리는 도서관에서 책을 읽었습니다.'),('xml','<article lang="zh">今天我们去图书馆读书。</article>'),('decomposed','Cafe\u0301'),('ordinary','A cup of tea.'),('forms','ＡＢＣ ① ﬁ')]; corpus=h/'corpora/enwik8.txt'
with corpus.open('rb') as f:
 for off in (200_000,500_000,1_000_000,3_000_000):
  f.seek(off);s=f.read(4096);start=0;end=len(s)
  while s[start]&192==128:start+=1
  while True:
   try:row=s[start:end].decode();break
   except UnicodeDecodeError as err:
    assert err.end==end-start;end-=1
  ss.append((f'enwik8@{off}+{start}',row))
for label,s in ss:
 candidates=[ch for ch in s if hit(ch.encode()[0])]; eligible=not candidates;actual=norm.normalize_str(s);assert not eligible or actual==s
 print(json.dumps(dict(label=label,nbytes=len(s.encode()),scalars=len(s),non_ascii=sum(ord(c)>=128 for c in s),root_possible=len(candidates),whole_bypass=eligible,reference_changes_input=actual!=s,input_sha256=hashlib.sha256(s.encode()).hexdigest()),sort_keys=True))
