from build import *
l=Lab('nsh')
try:
    l.checkout()
    seed(l)
    tool=Path('.nsh/toolchain')
    l.cow(base/tool,l.repo/tool)
    def physical(a,b):
        with open(a,'rb') as src,open(b,'xb') as dst:
            shutil.copyfileobj(src,dst,1024*1024)
        shutil.copystat(a,b)
    for name in ['standard','cow','rw']:
        l.guard()
        w=l.root/name
        d=dict(before=space())
        start=clock()
        l.wt(w)
        if name!='standard':
            for rel in [Path('.nsh'),Path('target'),ext/'target',Path('native/core/target')]:
                a=l.root/'standard'/rel
                if not a.exists():
                    continue
                if name=='cow':
                    d[str(rel)]=l.cow(a,w/rel)
                else:
                    shutil.copytree(a,w/rel,copy_function=physical,ignore=shutil.ignore_patterns('.cargo-lock'))
        d.update(created=space(),create=clock()-start)
        with (l.out/(name+'.log')).open('wb') as log,(l.out/(name+'.jsonl')).open('wb') as trace:
            start=clock()
            p=sp.Popen(['node','scripts/nsh.mjs','build'],cwd=w,stdout=log,stderr=sp.STDOUT)
            watcher=sp.Popen(['pwsh','-NoProfile','-File',Path(__file__).with_name('trace.ps1').resolve(),str(p.pid)],stdout=trace,env={**os.environ,'USERPROFILE':str(Path(os.environ['RUSTUP_HOME']).parent)})
            d.update(exit=p.wait(),seconds=clock()-start,pid=p.pid,after=space())
            d['watch']=watcher.wait(timeout=15)
        d['sizes']={x:size(w/x) for x in ['.nsh','target',str(ext/'target'),'native/core/target']}
        d['status']=run('git','status','--porcelain',cwd=w)
        save(l.out/(name+'.json'),d)
        print(name,d,flush=True)
        if p.returncode:
            raise sp.CalledProcessError(p.returncode,p.args)
finally:
    l.finish()
