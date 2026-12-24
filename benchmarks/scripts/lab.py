import hashlib, json, os, shutil, subprocess as sp, sys, time, uuid
from pathlib import Path

agy = Path(r'R:\refs-poc')
base = agy/'suppl/full-base'
clone = agy/'tools/refs-clone/target/release/refs-clone.exe'
commit = 'af51d362a49303d2afeee24e391f9751043af26d'
vhd = Path(r'D:\Temp\refs-poc-devdrive.vhdx')
results = Path(__file__).resolve().parents[1]/'results'
clock = time.perf_counter
ext = Path('ext/yug-git-native')
def digest(p):
    with p.open('rb') as f:
        return hashlib.file_digest(f,'sha256').hexdigest()

def space():
    return {**{d:shutil.disk_usage(d+':\\').free for d in 'CDR'},'hostSize':vhd.stat().st_size}

def run(*args,cwd=None):
    return sp.check_output(args,cwd=cwd,encoding='utf8',errors='replace').strip()

def save(p,data):
    p.write_text(json.dumps(data,ensure_ascii=False,indent=2),encoding='utf8')

class Lab:
    def __init__(self,name):
        tag = name+'-'+time.strftime('%H%M%S')+'-'+uuid.uuid4().hex[:6]
        self.out = results/tag
        self.out.mkdir(parents=True)
        self.root = Path('R:/')/tag
        self.initial = space()
        self.guard()
        self.root.mkdir()
        self.repo = self.root/'repo'
        self.home = self.root/'home'
        self.home.mkdir()
        self.bin = Path(run('rustup','which','cargo',cwd=base)).parent
        self.fork = Path(shutil.which('cargo'))
        print(self.out,flush=True)
        for k in list(os.environ):
            if k.startswith(('GIT_','CARGO','SCCACHE','RUSTC','RUSTFLAGS')):
                del os.environ[k]
        os.environ.update(GIT_CONFIG_NOSYSTEM='1',GIT_CONFIG_GLOBAL='NUL',GIT_TERMINAL_PROMPT='0',
            CARGO_HOME=str(self.home),CARGO_NET_OFFLINE='true',CARGO_FORK_AUTO_UPDATE='0',
            RUSTC=str(self.bin/'rustc.exe'),RUSTC_WRAPPER='',RUSTC_WORKSPACE_WRAPPER='',
            PATH=str(self.bin)+';'+os.environ['PATH'],CI='1',TEMP=str(self.root),TMP=str(self.root))
        for p in (Path('R:/'),self.root,base):
            for filename in ('config','config.toml'):
                c = p/'.cargo'/filename
                if c.exists() and (p!=base or c.read_text().strip().splitlines()[-2:]!=['[profile.dev.package."*"]','opt-level = 0']):
                    raise RuntimeError(c)
        save(self.out/'before.json',dict(space=self.initial,root=str(self.root),commit=commit,
             python=sys.version,git=run('git','--version'),cargo=run(self.bin/'cargo.exe','-V'),
             rustc=run(self.bin/'rustc.exe','-vV'),bin=str(self.bin),clone=digest(clone)))
    def guard(self):
        s=space()
        if s['D']<50<<30 or s['R']<12<<30 or s['hostSize']-self.initial['hostSize']>2<<30:
            raise RuntimeError(s)
    def checkout(self):
        run('git','clone','--no-local','-qn',base,self.repo)
        if Path(run('git','rev-parse','--show-toplevel',cwd=self.repo)).resolve()!=self.repo.resolve():
            raise RuntimeError('repo')
        run('git','checkout','-q','--detach',commit,cwd=self.repo)
        if (self.repo/'.cargo/config.toml').read_text()!=(base/'.cargo/config.toml').read_text():
            raise RuntimeError('config')
    def wt(self,p):
        run('git','worktree','add','-q','--detach',p,commit,cwd=self.repo)
        assert run('git','rev-parse','HEAD',cwd=p)==commit
    def cow(self,a,b,n=8):
        if b.exists() or not b.resolve().is_relative_to(self.root):
            raise RuntimeError(b)
        j=json.loads(run(clone,a,b,'--no-fallback','--threads',str(n),'--exclude','.cargo-lock'))
        assert not (j['skipped_reparse'] or j['failed_files'] or j['fallback_files'])
        assert j['total_files']==j['cloned_files']+j['empty_files']
        return j
    def finish(self):
        save(self.out/'end.json',space())
        if self.root.parent==Path('R:/') and self.root.name==self.out.name and self.root.resolve()==self.root:
            def retry(fn,path,error):
                if not isinstance(error,PermissionError):
                    raise error
                os.chmod(path,0o600)
                fn(path)
            shutil.rmtree('\\\\?\\'+str(self.root),onexc=retry)
        save(self.out/'after.json',space())
