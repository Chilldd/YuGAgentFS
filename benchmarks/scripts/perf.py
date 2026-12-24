from storage import *
from itertools import product
from random import Random

def metrics(p):
    handle=ct.c_void_p(int(p._handle))
    k=ct.windll.kernel32
    times=[ct.c_ulonglong() for _ in range(4)]
    io=(ct.c_ulonglong*6)()
    mem=(ct.c_size_t*10)()
    assert k.GetProcessTimes(handle,*(ct.byref(t) for t in times))
    assert k.GetProcessIoCounters(handle,io)
    assert ct.windll.psapi.GetProcessMemoryInfo(handle,mem,ct.sizeof(mem))
    return dict(cpuMs=(times[2].value+times[3].value)/10000,peakWS=mem[1],read=io[3],write=io[4])

def bench(l):
    exe=compile_probe(l)
    r=l.root
    small=r/'small'
    small.mkdir()
    for i in range(20000):
        (small/str(i)).write_bytes(i.to_bytes(4)*64)
    large=r/'large'
    large.mkdir()
    for i in range(6):
        x=f'artifact_{i:02}.rlib'
        l.cow(agy/'base/medium_bins'/x,large/x)
    real=agy/'phase5-official/repo-base'/ext/'target/debug/build'
    rows=[]
    rng=Random(42)
    for group,src in [('large',large),('real',real),('small',small)]:
        def inventory(path):
            return {str(x.relative_to(path)):(x.stat().st_size,digest(x)) for x in path.rglob('*') if x.is_file()}
        ref=inventory(src)
        length=sum(x[0] for x in ref.values())
        for rep in range(3):
            order=list(product(['cow','rw'],[1,4,8,16]))
            rng.shuffle(order)
            for mode,n in order:
                l.guard()
                dst=r/'dst'
                row=dict(group=group,mode=mode,n=n,rep=rep,length=length,before=space())
                start=clock()
                p=sp.Popen([exe,mode,src,dst,str(n),r/'cancel'],stdout=sp.PIPE)
                out=p.communicate()[0]
                row.update(ms=(clock()-start)*1000,after=space(),exit=p.returncode,**metrics(p))
                assert p.returncode==0
                row.update(json.loads(out))
                assert row['files']==len(ref)
                if rep==0 and n==8:
                    row['verified']=inventory(dst)==ref
                    assert row['verified']
                time.sleep(.2)
                row['settled']=space()
                shutil.rmtree(dst)
                row['deleted']=space()
                rows.append(row)
                with (l.out/'samples.jsonl').open('a') as f:
                    print(json.dumps(row),file=f)
            print(group,rep,flush=True)
    summary={}
    for row in rows:
        key='-'.join(str(row[x]) for x in ['group','mode','n'])
        summary.setdefault(key,[]).append(row)
    save(l.out/'summary.json',{k:{x:sorted(round(a[x],3) for a in v) for x in ['ms','cpuMs','peakWS','read','write','written']} for k,v in summary.items()})

l=Lab('perf')
try:
    bench(l)
finally:
    l.finish()
