from lab import *
import ctypes as ct, stat, statistics

def compile_probe(l):
    assert run('pwsh','-NoProfile','-Command','(Get-Volume -DriveLetter R).AllocationUnitSize')=='4096'
    for name in ['probe','cli']:
        flags=['--crate-type=lib'] if name=='probe' else ['--extern','probe=libprobe.rlib']
        run(l.bin/'rustc.exe','-O','--edition=2021',Path(__file__).with_name(name+'.rs').resolve(),*flags,cwd=l.root)
    return l.root/'cli.exe'

def invoke(args):
    p=sp.run(args,capture_output=True)
    return dict(exit=p.returncode,raw=json.loads(p.stdout) if p.stdout else None,error=p.stderr.decode(errors='replace'))

def report(p):
    m=p.stat()
    return dict(length=m.st_size,attrs=m.st_file_attributes,mtime=m.st_mtime_ns,sha=digest(p),links=m.st_nlink)

def correctness(l,exe):
    r=Path('\\\\?\\'+str(l.root))
    a=r/'输入'
    a.mkdir()
    for n in [0,1,4095,4096,4097,8*1024**2+377]:
        (a/str(n)).write_bytes(os.urandom(n))
    long=a/('长'*130)/('Ω'*125)
    long.mkdir(parents=True)
    (long/'尾').write_bytes(b'abc')
    for n in [0,(1<<30)+8189]:
        f=a/f'hole{n}'
        f.touch()
        run('fsutil','sparse','setflag',f)
        if n:
            with f.open('wb') as h:
                for i in [0,(1<<30)-4,n-4]:
                    h.seek(i)
                    h.write(b'abcd')
    def tree(p):
        return {str(x.relative_to(p)):report(x) for x in p.rglob('*') if x.is_file()}
    data={'source':tree(a)}
    data['old']=invoke([clone,a,r/'old','--no-fallback'])
    data['oldFiles']=tree(r/'old')
    data['new']=invoke([exe,'cow',a,r/'new','4',r/'cancel'])
    data['newFiles']=tree(r/'new')
    save(l.out/'cases.json',data)
    assert data['new']['exit']==0 and data['source']==data['newFiles']==tree(a)
    src=r/'src'
    src.mkdir()
    f=src/'file'
    f.write_bytes(os.urandom(4097))
    dst=r/'victim'
    dst.write_text('existing')
    data['overwrite']=invoke([clone,f,dst,'--no-fallback'])
    data['overwritten']=digest(dst)==digest(f)
    data['existing']=invoke([exe,'cow',src,r/'new','1',r/'stop'])
    data['sameOld']=invoke([clone,f,f,'--no-fallback'])
    data['nestedOld']=invoke([clone,src,src/'nested','--no-fallback'])
    data['nestedCreated']=(src/'nested/file').exists()
    data['cross']=invoke([clone,f,l.out/'cross','--no-fallback'])
    assert not (l.out/'cross').exists()
    (r/'cancel').touch()
    data['cancel']=invoke([exe,'cow',src,r/'staged','1',r/'cancel'])
    assert data['cancel']['exit']==130 and not (r/'staged').exists()
    assert data['existing']['exit']!=0 and data['newFiles']==tree(r/'new')
    def check(a,b):
        if a.drive!=b.drive or any(x.is_junction() or x.is_symlink() for p in [a,b] for x in [p,*p.parents]):
            return 'unsupported'
        a,b=a.resolve(),b.resolve()
        if b.exists() or a.is_relative_to(b) or b.is_relative_to(a):
            return 'conflict'
        return 'ok'
    r=l.root
    src=r/'src'
    dst=r/'victim'
    f=src/'file'
    run('pwsh','-NoProfile','-Command',f'New-Item -ItemType Junction -Path {r}/redirect -Target {src} | Out-Null')
    assert (r/'redirect').is_junction()
    data['guard']=[check(x,y) for x,y in [(src,src),(src,src/'inside'),(src,r/'redirect/out'),(src,l.out),(src,dst)]]
    assert 'ok' not in data['guard']
    special=r/'special'
    special.mkdir()
    for kind in ['ads','hardlink','symlink','readonly','integrity','acl']:
        x=special/kind
        try:
            if kind=='symlink':
                x.symlink_to(f)
            elif kind=='hardlink':
                x.hardlink_to(f)
            else:
                shutil.copyfile(f,x)
                if kind=='ads':
                    Path(str(x)+':note').write_text('data')
                elif kind=='readonly':
                    x.chmod(stat.S_IREAD)
                elif kind=='integrity':
                    run('pwsh','-NoProfile','-Command',f'$ErrorActionPreference="Stop"; Set-FileIntegrity -FileName {x} -Enable $true; (Get-FileIntegrity {x}).Enabled')
                elif kind=='acl':
                    run('icacls',x,'/inheritance:d')
        except (OSError,sp.CalledProcessError) as e:
            data[kind+'SetupError']=str(e)
    data['specialOld']=invoke([clone,special,r/'loss','--no-fallback'])
    data['specialSource']=tree(special)
    data['specialResult']=tree(r/'loss')
    data['adsRetained']=Path(str(r/'loss/ads')+':note').exists()
    for p in (special/'acl',r/'loss/acl'):
        data[str(p)]=run('pwsh','-NoProfile','-Command',f'(Get-Acl {p}).AreAccessRulesProtected')
    lines=run('pwsh','-NoProfile','-File',Path(__file__).with_name('policy.ps1'),special)
    data['specialPolicy']=[json.loads(line) for line in lines.splitlines()]
    data['strictPaths']=[invoke([exe,'cow',src,p,'1',r/'stop']) for p in [src,src/'nested2',r/'redirect/out',dst]]
    save(l.out/'cases.json',data)
    assert all(x['exit']!=0 for x in data['strictPaths'])
    assert all(x['reason']!='regular' for x in data['specialPolicy'])
    print(data['new'],data['specialOld'])

if __name__=='__main__':
    l=Lab('files')
    try:
        correctness(l,compile_probe(l))
    finally:
        l.finish()
