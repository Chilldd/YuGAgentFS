from lab import *
import tomllib, socket

def seed(l):
    source=Path.home()/'.cargo/registry'
    mirror='mirrors.ustc.edu.cn-38d0e5eb5da2abae'
    (l.home/'config.toml').write_text('[registries]\nustc={index="sparse+https://mirrors.ustc.edu.cn/crates.io-index/"}\n[source.crates-io]\nreplace-with="ustc"\n')
    def copy(rel):
        dst=l.home/'registry'/rel
        dst.parent.mkdir(exist_ok=True,parents=True)
        if (source/rel).exists():
            shutil.copyfile(source/rel,dst)
    idx=Path('index')/mirror
    copy(idx/'config.json')
    for lock in (l.repo/ext/'Cargo.lock',base/'.nsh/rust/Cargo.lock',l.repo/'native/core/Cargo.lock'):
        for p in tomllib.loads(lock.read_text())['package']:
            n=p['name'].lower()
            sub=str(len(n)) if len(n)<3 else '3/'+n[0] if len(n)==3 else n[:2]+'/'+n[2:4]
            copy(idx/'.cache'/sub/n)
            copy(Path('cache')/mirror/(p['name']+'-'+p['version']+'.crate'))
    os.environ.update(RUSTUP_HOME=str(Path.home()/'.rustup'),HOME=str(l.home),USERPROFILE=str(l.home),
        LOCALAPPDATA=str(l.home),APPDATA=str(l.home))
    run(l.bin/'cargo.exe','fetch','--locked','--offline','--target','x86_64-pc-windows-msvc','--manifest-path',ext/'Cargo.toml',cwd=l.repo)

def size(p):
    return sum(x.stat().st_size for x in p.rglob('*') if x.is_file())

def build(l,label,cargo,inherit=None,cache=False):
    l.guard()
    w=l.root/label
    t=w/ext/'target'
    row=dict(before=space(),cargo=str(cargo),wrapper=os.environ['RUSTC_WRAPPER'])
    start=clock()
    l.wt(w)
    row['git']=clock()-start
    if inherit:
        a=l.root/inherit/ext/'target'
        if not a.exists():
            row['clone']='no local target'
        elif label=='Copy':
            shutil.copytree(a,t,ignore=shutil.ignore_patterns('.cargo-lock'))
        else:
            row['clone']=l.cow(a,t)
    row.update(create=clock()-start,created=space())
    args=[str(cargo),'build','--locked','--offline','--manifest-path',str(ext/'Cargo.toml'),'--message-format=json','-v']
    row['args']=args
    def stats():
        return json.loads(run('sccache','--show-stats','--stats-format=json'))
    if cache:
        row['scBefore']=stats()
    start=clock()
    with (l.out/(label+'.log')).open('wb') as log:
        p=sp.run(args,cwd=w,stdout=sp.PIPE,stderr=log)
    row.update(seconds=clock()-start,exit=p.returncode,after=space())
    (l.out/(label+'.jsonl')).write_bytes(p.stdout)
    if cache:
        row['scAfter']=stats()
    arts=[json.loads(s) for s in p.stdout.splitlines()]
    arts=[a for a in arts if a['reason']=='compiler-artifact']
    row.update(units=len(arts),rebuilt=[a['package_id'] for a in arts if not a['fresh']],
        target=size(t),shared=size(l.home/'targets'),fingerprints={str(x.relative_to(t)):digest(x) for x in t.rglob('.fingerprint/*/*.json')})
    save(l.out/(label+'.json'),row)
    print(label,p.returncode,row['seconds'],len(arts),len(row['rebuilt']),row['target'],row['shared'],flush=True)
    p.check_returncode()
    assert arts
    if label not in ('Seed','Cold','Hot'):
        shutil.rmtree(t,ignore_errors=False) if t.exists() else None

if __name__=='__main__':
    profile={k:os.environ[k] for k in ('USERPROFILE','APPDATA','LOCALAPPDATA')}
    if 'core' in sys.argv:
        ext=Path('native/core')
    l=Lab('cache')
    try:
        l.checkout()
        seed(l)
        official=l.bin/'cargo.exe'
        if 'ab' in sys.argv:
            build(l,'Seed',official)
            build(l,'A',official)
            build(l,'B',official,'Seed')
            build(l,'Copy',official,'Seed')
        if 'cd' in sys.argv:
            save(l.out/'fork.json',run(l.fork,'-V',cwd=l.repo))
            build(l,'Cold',l.fork)
            build(l,'C',l.fork)
            build(l,'D',l.fork,'Cold')
        if 'ef' in sys.argv:
            os.environ.update(profile,SCCACHE_CONF=str(l.home/'sccache.toml'))
            (l.home/'sccache.toml').touch()
            with socket.socket() as s:
                s.bind(('127.0.0.1',0))
                port=s.getsockname()[1]
            os.environ.update(SCCACHE_SERVER_PORT=str(port),SCCACHE_DIR=str(l.root/'sc'),
                RUSTC_WRAPPER=shutil.which('sccache'))
            run('sccache','--start-server')
            try:
                build(l,'Hot',official,cache=True)
                build(l,'E',official,cache=True)
                build(l,'F',official,'Hot',True)
            finally:
                run('sccache','--stop-server')
                time.sleep(1)
    finally:
        l.finish()
