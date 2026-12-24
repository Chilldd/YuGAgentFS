from lab import *
import ctypes as ct
from contextlib import contextmanager

kernel=ct.WinDLL('kernel32',use_last_error=True)
kernel.CreateFileW.restype=ct.c_void_p
@contextmanager
def lock(p,shared=False):
    h=kernel.CreateFileW(str(p),0x80000000,1 if shared else 0,None,3,0,None)
    if h==ct.c_void_p(-1).value:
        raise ct.WinError(ct.get_last_error())
    try:
        yield
    finally:
        kernel.CloseHandle(ct.c_void_p(h))

def probe(p):
    try:
        with lock(p):
            return 0
    except OSError as e:
        return e.winerror

def wait(test):
    start=clock()
    while not test():
        if clock()-start>20:
            raise TimeoutError()
        time.sleep(.015)

def record(path,data):
    tmp=path.with_suffix('.tmp')
    with tmp.open('xb') as f:
        f.write(json.dumps(data).encode())
        f.flush()
        os.fsync(f.fileno())
    tmp.replace(path)

def worker(r,name,stop):
    if r.parent!=Path('R:/') or not r.name.startswith('recover-') or not name.isalnum():
        raise ValueError('fixture')
    op=r/name
    try:
        with lock(op.with_suffix('.lock')),lock(r/'version.lock',True):
            journal=op.with_suffix('.json')
            def mark(state):
                record(journal,dict(state=state,name=name,commit=commit))
                if state==stop:
                    time.sleep(40)
            if journal.exists():
                if json.loads(journal.read_bytes())!=dict(state='Retry',name=name,commit=commit) or op.exists():
                    return 3
            mark('Creating')
            run('git','worktree','add','-q','--detach',op,commit,cwd=r/'repo')
            mark('Registered')
            stage=op/'.stage'
            mark('Cloning')
            stats=json.loads(run(clone,r/'v1',stage,'--no-fallback'))
            assert stats['cloned_files']+stats['empty_files']==stats['total_files'] and not stats['skipped_reparse']
            assert manifest(stage)==json.loads((r/'manifest').read_text())
            mark('Validated')
            stage.rename(op/'target')
            mark('Published')
            assert not run('git','status','--porcelain',cwd=op)
            mark('Ready')
            print(op)
            return 0
    except OSError as e:
        if e.winerror==32:
            return 3
        raise

def manifest(p):
    return {str(x.relative_to(p)):digest(x) for x in p.rglob('*') if x.is_file()}

def recover(r,name,dry=False):
    p=r/name
    j=p.with_suffix('.json')
    try:
        with lock(p.with_suffix('.lock')):
            d=json.loads(j.read_bytes())
            if d.get('name')!=name or d.get('commit')!=commit:
                return 'Unknown'
            if d['state']=='Ready':
                return 'KeepReady'
            if p.exists():
                return 'KeepForReview'
            if d['state'] not in ('Creating','Retry'):
                return 'Unavailable'
            if not dry:
                record(j,dict(d,state='Retry'))
            return 'Retry'
    except (OSError,ValueError) as e:
        return 'Busy' if getattr(e,'winerror',None)==32 else 'Unknown'

def test(l):
    l.checkout()
    r=l.root
    a=r/'tiny'
    a.mkdir()
    (a/'Cargo.toml').write_text('[package]\nname="tiny"\nversion="0.1.0"\nedition="2021"\n')
    (a/'src').mkdir()
    (a/'src/main.rs').write_text('fn main(){}')
    (a/'build.rs').write_text('fn main(){std::fs::write("started","ok").unwrap();while !std::path::Path::new("go").exists(){std::thread::sleep(std::time::Duration::from_millis(10));}}')
    t=a/'target'
    (t/'debug').mkdir(parents=True)
    cargo=t/'debug/.cargo-lock'
    cargo.touch()
    d={'before':probe(cargo)}
    p=sp.Popen([l.bin/'cargo.exe','build','--offline'],cwd=a)
    try:
        wait(lambda:(a/'started').exists())
        d['during']={str(x.relative_to(t)):probe(x) for x in t.rglob('.cargo-lock')}
        d['external']=invoke_clone(t,r/'race')
    finally:
        (a/'go').touch()
        d['cargoExit']=p.wait(timeout=30)
    d['after']=probe(cargo)
    save(l.out/'race.json',d)
    assert not d['before'] and 32 in d['during'].values() and not d['after'] and not d['cargoExit']
    l.cow(t,r/'preparing')
    save(r/'manifest',manifest(r/'preparing'))
    (r/'preparing').rename(r/'v1')
    lease=r/'version.lock'
    lease.touch()
    def launch(n,stop='none'):
        if not (r/(n+'.lock')).exists():
            (r/(n+'.lock')).touch()
        return sp.Popen([sys.executable,'-B',__file__,r,n,stop],stdout=sp.PIPE)
    def reached(n,state):
        def read():
            try:
                return json.loads((r/(n+'.json')).read_bytes())['state']==state
            except OSError:
                return False
        wait(read)
    extwt=r/'external'
    run('git','worktree','add','-q',extwt,'master',cwd=l.repo)
    (extwt/'user').write_text('keep')
    branch=run('git','rev-parse','master',cwd=l.repo)
    cases={}
    for state in ['Creating','Registered','Cloning','Validated','Published','Ready']:
        n='kill'+state
        child=launch(n,state)
        try:
            reached(n,state)
            assert recover(r,n)=='Busy'
            if state=='Validated':
                d['same']=launch(n).wait(timeout=15)
                d['writer']=probe(lease)
                peers=[launch('peer'+str(i)) for i in range(3)]
                d['peers']=[x.wait(timeout=25) for x in peers]
                assert d['writer']==32 and d['same']==3 and d['peers']==[0]*3
                for i in range(3):
                    assert manifest(r/f'peer{i}/target')==manifest(r/'v1')
        finally:
            child.kill()
            stdout=child.communicate()[0]
        assert not stdout
        if (r/n).exists():
            (r/n/'App.tsx').write_text('user')
            (r/n/'private').write_text('untracked')
        actions=[recover(r,n,x) for x in [True,False,False]]
        assert len(set(actions))==1
        if state!='Creating':
            assert (r/n/'App.tsx').read_text()=='user' and (r/n/'private').read_text()=='untracked'
        cases[state]=dict(exit=child.returncode,actions=actions,journal=json.loads((r/(n+'.json')).read_bytes()))
    assert (extwt/'user').read_text()=='keep' and branch==run('git','rev-parse','master',cwd=l.repo)
    assert not probe(lease)
    (r/'bad.lock').touch()
    (r/'bad.json').write_text('{')
    assert recover(r,'bad')=='Unknown'
    save(l.out/'recovery.json',dict(cases=cases,external=branch,leaseAfter=probe(lease),race=d,
        worktrees=run('git','worktree','list','--porcelain',cwd=l.repo)))
    print(cases)

def invoke_clone(a,b):
    p=sp.run([clone,a,b,'--no-fallback'],capture_output=True)
    return dict(exit=p.returncode,stats=json.loads(p.stdout))

if __name__=='__main__':
    if len(sys.argv)>1:
        sys.exit(worker(Path(sys.argv[1]),*sys.argv[2:]))
    l=Lab('recover')
    try:
        test(l)
    finally:
        l.finish()
