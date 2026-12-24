"""只为固定夹具执行，不接受用户仓库路径。"""
from lab import Lab, run, save, space, digest, clock, commit
from storage import compile_probe
from disk_sample import Monitor
from pathlib import Path
from concurrent.futures import ThreadPoolExecutor
import os, sys, json, shutil, subprocess as sp, time, ctypes as ct

fixture = Path(__file__).resolve().parents[1]/'profiles/fixture'
nuget = Path.home()/'.nuget/packages/newtonsoft.json'
npm = Path(shutil.which('node')).parent/'node_modules/npm/bin/npm-cli.js'
pnpm = Path(os.environ['LOCALAPPDATA'])/'node/corepack/v1/pnpm/10.27.0/bin/pnpm.cjs'
front = Path('frontend/node_modules')
back = [Path('backend')/proj/f for proj in ['Domain','Api'] for f in ['bin','obj']]


def inventory(root):
    return {str(x.relative_to(root)): digest(x) for x in root.rglob('*') if x.is_file()}


def metrics(p):
    handle = ct.c_void_p(int(p._handle))
    k = ct.windll.kernel32
    times = [ct.c_ulonglong() for _ in range(4)]
    io = (ct.c_ulonglong*6)()
    mem = (ct.c_size_t*10)()
    assert k.GetProcessTimes(handle, *(ct.byref(t) for t in times))
    assert k.GetProcessIoCounters(handle, io)
    assert ct.windll.psapi.GetProcessMemoryInfo(handle, mem, ct.sizeof(mem))
    return dict(cpuMs=(times[2].value+times[3].value)/10000, peakWS=mem[1],
                read=io[3], write=io[4])


class Study:
    def __init__(self, name):
        l = self.l = Lab(name)
        self.out, self.r, self.repo = l.out, l.root, l.repo
        self.events = []
        self.m = Monitor()
        self.exe = compile_probe(l)
        l.checkout()
        for k in list(os.environ):
            if k.startswith(('NPM_', 'NUGET_', 'DOTNET_', 'MSBUILD', 'PNPM_')):
                del os.environ[k]
        os.environ.update(DOTNET_CLI_HOME=str(l.home), DOTNET_NOLOGO='1',
            DOTNET_CLI_TELEMETRY_OPTOUT='1', DOTNET_GENERATE_ASPNET_CERTIFICATE='false',
            DOTNET_SKIP_FIRST_TIME_EXPERIENCE='1', DOTNET_CLI_WORKLOAD_UPDATE_NOTIFY_DISABLE='1',
            NUGET_PACKAGES=str(l.home/'packages'), NUGET_HTTP_CACHE_PATH=str(l.home/'http'),
            NUGET_PLUGINS_CACHE_PATH=str(l.home/'plugins'), MSBUILDDISABLENODEREUSE='1',
            npm_config_cache=str(l.home/'npm'), npm_config_userconfig=str(l.home/'user.npmrc'),
            npm_config_globalconfig=str(l.home/'global.npmrc'), npm_config_update_notifier='false',
            npm_config_registry='https://registry.npmjs.org', npm_config_fetch_retries='1',
            npm_config_fetch_timeout='20000', PNPM_HOME=str(l.home/'pnpm'),
            HOME=str(l.home), USERPROFILE=str(l.home), APPDATA=str(l.home), LOCALAPPDATA=str(l.home))
        self.feed = self.r/'feed'
        self.feed.mkdir()
        for version in ['13.0.3','13.0.4']:
            shutil.copyfile(nuget/version/f'newtonsoft.json.{version}.nupkg',
                            self.feed/f'newtonsoft.json.{version}.nupkg')
        self.tf = 'net7.0' if name=='net7' else 'net8.0'
        src = self.repo/'fixture'
        assert not src.exists() and not any(fixture.rglob('node_modules'))
        shutil.copytree(fixture, src)
        if self.tf=='net7.0':
            for f in src.rglob('*.csproj'):
                f.write_text(f.read_text().replace('net8.0', self.tf))
        self.git('add','-f','--','fixture')
        self.tree = self.git('write-tree','--prefix=fixture/')
        save(self.out/'environment.json',dict(tree=self.tree, files=inventory(src),
            disk=self.m.volumes, sdk=run('dotnet','--version',cwd=src/'backend'),
            runtimes=run('dotnet','--list-runtimes'), node=run('node','-v'),
            npm=run('node',npm,'-v'), nuget=inventory(self.feed), tf=self.tf))
        self.stage('idle',lambda:time.sleep(1))

    def git(self,*args):
        return run('git',*args,cwd=self.repo)

    def stage(self, name, fn):
        self.l.guard()
        row = dict(stage=name, start=self.m.read(), commands=[])
        self.current = row
        start = clock()
        try:
            row['result'] = fn()
        finally:
            row.update(seconds=clock()-start, end=self.m.read())
            time.sleep(.35)
            row['settled'] = self.m.read()
            self.events.append(row)
            save(self.out/'events.json',self.events)
            print(name,round(row['seconds'],3),flush=True)
        return row['result']

    def call(self, cwd, *args):
        argv = list(map(str,args))
        start = clock()
        p = sp.Popen(argv,cwd=cwd,stdout=sp.PIPE,stderr=sp.STDOUT)
        data = p.communicate(timeout=120)[0].decode('utf8','replace')
        self.current['commands'].append(dict(argv=argv,cwd=str(cwd),seconds=clock()-start,
            exit=p.returncode,output=data,**metrics(p)))
        if p.returncode:
            raise RuntimeError(data[-1200:])
        return data.strip()

    def create(self, key, caches):
        w = self.r/key
        self.l.wt(w)
        run('git','read-tree','--prefix=fixture/','-u',self.tree,cwd=w)
        assert run('git','write-tree','--prefix=fixture/',cwd=w)==self.tree
        target = w/'fixture'
        records = {}
        if key in ('C','D'):
            for rel in caches:
                a, b = self.r/'A/fixture'/rel,target/rel
                assert not b.exists() and b.resolve().is_relative_to(target)
                result = json.loads(self.call(w,self.exe,'rw' if key=='C' else 'cow',a,b,8,self.r/'cancel'))
                records[str(rel)] = result
        return records

    def verify_copy(self, key, caches):
        records = {}
        for rel in caches:
            src = self.r/'A/fixture'/rel
            dst = self.r/key/'fixture'/rel
            files = [x.stat().st_size for x in src.rglob('*') if x.is_file()]
            j = self.events[-1]['result'][str(rel)]
            assert inventory(src)==inventory(dst) and j['files']==len(files)
            assert j['written']==sum(x%4096 if key=='D' else x for x in files)
            records[str(rel)] = dict(files=len(files), logical=sum(files),
                withExtents=sum(x>=4096 for x in files) if key=='D' else 0,
                cloned=sum(files)-j['written'], written=j['written'])
        save(self.out/(key+'-checked.json'),records)

    def install(self,w,offline):
        self.call(w/'frontend','node',npm,'ci','--ignore-scripts','--no-fund','--no-audit',
                  *(['--offline'] if offline else []))

    def web(self,w,marker):
        p = w/'frontend'
        vite = p/'node_modules/vite/bin/vite.js'
        self.call(p,'node',vite,'build','--outDir','custom-web')
        assets = list((p/'custom-web/assets').glob('*.js'))
        assert any(marker.encode() in f.read_bytes() for f in assets)
        self.call(p,'node',vite,'build','--ssr','app.jsx','--outDir','server')
        html = self.call(p,'node','--input-type=module','-e',
                         "import html from './server/app.js'; console.log(html)")
        assert html==f'<strong>{marker}</strong>', html
        return html

    def restore(self,w):
        self.call(w/'backend','dotnet','restore','Projects.sln','--nologo','-v','q',
                  '-m:1','--source',self.feed,'-p:NuGetAudit=false')
        return self.assets(w)

    def assets(self,w):
        return {p: json.loads((w/'backend'/p/'obj/project.assets.json').read_bytes())
                ['project']['restore']['projectPath'] for p in ('Domain','Api')}

    def api(self,w,marker):
        p = w/'backend'
        self.call(p,'dotnet','build','Projects.sln','--nologo','-v','q','--no-restore',
                  '-m:1','-p:UseSharedCompilation=false','-p:EmitCompilerGeneratedFiles=true')
        out = p/'Api/bin/Debug'/self.tf
        result = json.loads(self.call(p,'dotnet',out/'Api.dll'))
        assert result=={'marker':marker}, result
        paths = {}
        for f in p.rglob('*'):
            if f.is_file() and ('obj' in f.parts or 'bin' in f.parts):
                content = f.read_bytes().lower()
                prefix = str(self.r/'A/fixture').lower()
                if any(x.encode() in content for x in [prefix,prefix.replace('\\','\\\\'),prefix.replace('\\','/')]):
                    paths[str(f.relative_to(p))]=True
        return dict(http=result,assets=self.assets(w),seedPaths=list(paths),
                    deps=[k for k in json.loads((out/'Api.deps.json').read_bytes())['libraries']
                          if k.startswith('Newtonsoft.Json/')])

    def execute(self):
        web = self.tf=='net8.0'
        caches = back+([front] if web else [])
        if web:
            warm = self.r/'warm'
            shutil.copytree(fixture/'frontend',warm/'frontend')
            self.stage('download',lambda:self.install(warm,False))
        for key in 'ABCD':
            w = self.r/key/'fixture'
            self.stage(key+'.create',lambda:self.create(key,caches))
            if key in 'CD':
                self.verify_copy(key,caches)
                save(self.out/(key+'-assets-before.json'),self.assets(w))
            if web and key in 'AB':
                self.stage(key+'.ci',lambda:self.install(w,True))
            self.stage(key+'.restore',lambda:self.restore(w))
            self.stage(key+'.api',lambda:self.api(w,'api-seed'))
            if web:
                self.stage(key+'.web',lambda:self.web(w,'front-seed'))
            if key=='A':
                self.stage('A.repeatRestore',lambda:self.restore(w))
                self.stage('A.repeatApi',lambda:self.api(w,'api-seed'))
                if web:
                    self.stage('A.repeatWeb',lambda:self.web(w,'front-seed'))
                stable = inventory(w)
                continue
            msg = w/'backend/Domain/Message.cs'
            msg.write_text(msg.read_text().replace('api-seed','api-'+key))
            self.stage(key+'.incrementApi',lambda:self.api(w,'api-'+key))
            if web:
                app = w/'frontend/app.jsx'
                app.write_text(app.read_text().replace('front-seed','front-'+key))
                self.stage(key+'.incrementWeb',lambda:self.web(w,'front-'+key))
            assert inventory(self.r/'A/fixture')==stable
        w = self.r/'D/fixture'
        project = w/'backend/Domain/Domain.csproj'
        project.write_text(project.read_text().replace('13.0.3','13.0.4'))
        self.stage('D.changeRestore',lambda:self.restore(w))
        changed = self.stage('D.changeBuild',lambda:self.api(w,'api-D'))
        assert changed['deps']==['Newtonsoft.Json/13.0.4']
        if web:
            def parallel():
                with ThreadPoolExecutor(2) as pool:
                    tasks = [pool.submit(self.web,self.r/k/'fixture','front-'+k) for k in 'CD']
                    return [task.result() for task in tasks]
            self.stage('parallelWeb',parallel)
        assert inventory(self.r/'A/fixture')==stable
        save(self.out/'isolation.json',dict(stable=True,files=len(stable)))
        for key in 'BCDA':
            self.stage(key+'.delete',lambda:self.git('worktree','remove','--force',self.r/key))

    def finish(self):
        self.m.close()
        self.l.finish()


if __name__=='__main__':
    s = Study('net7' if 'net7' in sys.argv else 'mixed')
    try:
        s.execute()
    finally:
        s.finish()
