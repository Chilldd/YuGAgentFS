"""仅运行固定的离线 pnpm 夹具。需要 M0 的 R: ReFS 实验卷和本地工具链。"""
from lab import Lab, run, save, digest, clock
from storage import compile_probe
from stacks import pnpm
from pathlib import Path
import io, json, os, shutil, statistics, tarfile

RELINK = """
const fs = require('fs'), path = require('path')
for(const [name,target] of JSON.parse(fs.readFileSync(process.argv[1]))) {
  fs.symlinkSync(path.resolve(target),name,'junction')
}
"""
CHECK = """
const fs = require('fs'), path = require('path')
const names = Object.keys(require('./package.json').dependencies)
console.log(JSON.stringify(names.map(n=>[require(n),fs.realpathSync(require.resolve(n))])))
"""


def fixture(root, count, files, size):
    app = root/'apps/site'
    ui = root/'libs/ui'
    for p in (app, ui):
        p.mkdir(parents=True)
    (root/'pnpm-workspace.yaml').write_text("packages:\n  - 'apps/*'\n  - 'libs/*'\n")
    save(root/'package.json', dict(name='root', private=True))
    save(ui/'package.json', dict(name='local-ui', version='1.0.0'))
    (ui/'index.js').write_text("module.exports='seed'")
    deps = {'local-ui': 'workspace:*'}
    for i in range(count):
        name = f'local-data-{i}'
        deps[name] = f'file:./{name}.tgz'
        with tarfile.open(app/(name+'.tgz'), 'w:gz') as t:
            def add(key, data):
                entry = tarfile.TarInfo('package/'+key)
                entry.size = len(data)
                t.addfile(entry, io.BytesIO(data))
            add('package.json', json.dumps(dict(name=name, version='1.0.0')).encode())
            add('index.js', f"module.exports='{name}'".encode())
            for j in range(files):
                add(f'f{j}.bin', f'{i}:{j}:'.encode().ljust(size, b'x'))
    save(app/'package.json', dict(name='site', version='1.0.0', dependencies=deps))


def scan(root):
    files, links = {}, {}
    def visit(p):
        for x in p.iterdir():
            rel = str(x.relative_to(root))
            if x.is_junction():
                links[rel] = str(x.resolve(strict=True).relative_to(root))
            elif x.lstat().st_file_attributes & 1024:
                raise ValueError(x)
            elif x.is_dir():
                visit(x)
            else:
                files[rel] = digest(x)
    for key in ['node_modules', 'apps/site/node_modules']:
        visit(root/key)
    return files, links


def rebase(seed, dest):
    # 只处理固定 pnpm 10.27.0 夹具实际观察到的两个字段。
    modules = dest/'node_modules/.modules.yaml'
    old = ('virtualStoreDir: '+str(seed/'node_modules/.pnpm')).encode()
    new = ('virtualStoreDir: '+str(dest/'node_modules/.pnpm')).encode()
    raw = modules.read_bytes()
    assert raw.count(old)==1
    modules.write_bytes(raw.replace(old,new))
    state = dest/'node_modules/.pnpm-workspace-state-v1.json'
    obj = json.loads(state.read_bytes())
    obj['projects'] = {str(dest/Path(k).relative_to(seed)):v for k,v in obj['projects'].items()}
    save(state,obj)
    assert str(seed).encode() not in modules.read_bytes()
    assert str(seed) not in str(json.loads(state.read_bytes()))


def bench(lab, exe, label, count, files, size):
    r = lab.root/label
    src, seed, store, base = [r/k for k in ['src','seed','store','base']]
    fixture(src, count, files, size)
    shutil.copytree(src,seed)
    def install(d, method, frozen=True):
        return run('node',pnpm,'install','--offline','--ignore-scripts','--store-dir',store,
                   '--package-import-method='+method,'--frozen-lockfile' if frozen else '--no-frozen-lockfile',cwd=d)
    install(seed,'hardlink',False)
    shutil.copyfile(seed/'pnpm-lock.yaml',src/'pnpm-lock.yaml')
    shutil.copyfile(src/'pnpm-lock.yaml',lab.out/(label+'-lock.yaml'))
    start = clock()
    data, links = scan(seed)
    for name in links:
        (base/name).parent.mkdir(parents=True,exist_ok=True)
    for name in data:
        p = base/name
        p.parent.mkdir(parents=True,exist_ok=True)
        shutil.copyfile(seed/name,p)
    manifest = r/'links.json'
    save(manifest, list(links.items()))
    prep = (clock()-start)*1000
    assert links and all((seed/t).is_dir() for t in links.values())
    total = sum((base/p).stat().st_size for p in data)
    idx = Path('apps/site/node_modules/local-data-0/index.js')
    ref = seed/idx
    storefile = next(p for p in (store/'v10/files').rglob('*') if p.is_file() and p.samefile(ref))
    original = digest(ref)
    save(lab.out/(label+'-fixture.json'),dict(packages=count,extraFiles=files,bytesPerExtra=size,
        files=len(data),logical=total,junctions=links,prepMs=prep,storeFile=str(storefile.relative_to(store)),
        lockHash=digest(src/'pnpm-lock.yaml'), seedPaths=[n for n in data if n.endswith(('.yaml','.json')) and
        (str(seed).encode() in (base/n).read_bytes() or json.dumps(str(seed))[1:-1].encode() in (base/n).read_bytes())]))
    rows = []
    modes = ['cow','hardlink','copy']
    for i in range(6):
        for mode in modes[i%3:]+modes[:i%3]:
            lab.guard()
            key = mode+str(i)
            d = r/key
            shutil.copytree(src,d)
            start = clock()
            row = dict(group=label,mode=mode,round=i)
            if mode=='cow':
                stats = [json.loads(run(exe,'cow',base/k,d/k,'8',r/'cancel'))
                         for k in ['node_modules','apps/site/node_modules']]
                mid = clock()
                run('node','-e',RELINK,manifest,cwd=d)
                rebase(seed,d)
                end = clock()
                assert sum(x['files'] for x in stats)==len(data)
                row.update(transferMs=(mid-start)*1000,linkMs=(end-mid)*1000,
                           cloned=total-sum(x['written'] for x in stats),probe=stats)
            else:
                log = install(d,mode)
                end = clock()
                row['log'] = log
            row['ms'] = (end-start)*1000
            actual, mapped = scan(d)
            assert mapped==links
            diffs = [p for p in set(data)|set(actual) if data.get(p)!=actual.get(p)]
            assert all(Path(p).name in ['.modules.yaml','.pnpm-workspace-state-v1.json'] for p in diffs),diffs[:5]
            if mode=='cow':
                assert len(diffs)==2
            assert digest(src/'pnpm-lock.yaml')==digest(d/'pnpm-lock.yaml')
            (d/'libs/ui/index.js').write_text(f"module.exports='{key}'")
            output = json.loads(run('node','-e',CHECK,cwd=d/'apps/site'))
            assert [x[0] for x in output]==[key]+[f'local-data-{j}' for j in range(count)]
            assert all(Path(p).is_relative_to(d) for _,p in output)
            shared = (d/idx).samefile(storefile)
            assert shared==(mode=='hardlink'),(mode,shared)
            row.update(metadataDiff=diffs,verifiedModules=len(output),resolved=output[:2],sameStoreFile=shared)
            if mode=='cow' and i==5:
                t = clock()
                row['repeatLog'] = install(d,'hardlink')
                row['repeatMs'] = (clock()-t)*1000
                assert json.loads(run('node','-e',CHECK,cwd=d/'apps/site'))==output
                assert not (d/idx).samefile(storefile)
                assert scan(d)[1]==links
            if not shared:
                if size>=4096:
                    p = ref.resolve().with_name('f0.bin').relative_to(seed)
                    with (d/p).open('r+b') as f:
                        f.write(b'EDIT')
                    assert digest(d/p)!=digest(base/p)==digest(seed/p)
                    row['largeWrite']=True
                with (d/idx).open('r+b') as f:
                    f.write(b"module.exports='edit' ")
                assert digest(d/idx)!=original and digest(storefile)==digest(ref)==original
                assert digest(base/ref.resolve().relative_to(seed))==original
                row['privateWrite']=True
            assert (seed/'libs/ui/index.js').read_text()=="module.exports='seed'"
            rows.append(row)
            with (lab.out/'samples.jsonl').open('a',encoding='utf8') as f:
                print(json.dumps(row,ensure_ascii=False),file=f)
            shutil.rmtree(d)
    assert scan(seed)==(data,links)
    result = {}
    for m in modes:
        times = [round(x['ms'],2) for x in rows if x['mode']==m]
        result[m] = dict(ms=times,median=statistics.median(times))
    print(label,result,flush=True)
    return result


if __name__=='__main__':
    if not __debug__:
        raise RuntimeError('requires assertions')
    lab = Lab('linkbench')
    try:
        exe = compile_probe(lab)
        for k in list(os.environ):
            if k.upper().startswith(('NPM_', 'PNPM_', 'NODE_')):
                del os.environ[k]
        for k in ['HOME','USERPROFILE','LOCALAPPDATA','APPDATA','PNPM_HOME','npm_config_cache']:
            os.environ[k]=str(lab.home/k)
            Path(os.environ[k]).mkdir()
        os.environ.update(npm_config_userconfig=str(lab.home/'user.npmrc'),
                          npm_config_globalconfig=str(lab.home/'global.npmrc'),npm_config_update_notifier='false')
        save(lab.out/'env.json',dict(node=run('node','-v'),pnpm=run('node',pnpm,'-v',cwd=lab.root),
            script=digest(Path(__file__)),probe=digest(exe),cluster=4096))
        summary = {}
        for args in [('tiny',1,0,0),('smallfiles',48,48,256),('mixed',48,48,8193)]:
            summary[args[0]] = bench(lab,exe,*args)
            save(lab.out/'summary.json',summary)
    finally:
        lab.finish()
