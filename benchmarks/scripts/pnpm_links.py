"""本地 tarball 与 workspace: 依赖，不连接外部 registry。"""
from stacks import Study, pnpm, save, inventory
from pathlib import Path
import json, tarfile, os


def exercise(s):
    store = s.r/'external-store'
    root = s.r/'A/fixture'
    s.stage('A.create',lambda:s.create('A', []))
    ws = root/'packages'
    ws.mkdir()
    (ws/'pnpm-workspace.yaml').write_text('packages:\n  - "apps/*"\n  - "libs/*"\n')
    save(ws/'package.json',dict(name='local-root',private=True))
    app = ws/'apps/site'
    lib = ws/'libs/ui'
    app.mkdir(parents=True)
    lib.mkdir(parents=True)
    save(lib/'package.json',dict(name='local-ui',version='1.0.0'))
    (lib/'index.js').write_text("module.exports='seed'")
    pkg = s.r/'pkg'
    pkg.mkdir()
    save(pkg/'package.json',dict(name='local-data',version='1.0.0'))
    (pkg/'index.js').write_text("module.exports='data'")
    with tarfile.open(app/'data.tgz','w:gz') as tf:
        tf.add(pkg,arcname='package')
    save(app/'package.json',dict(name='site',version='1.0.0',
        dependencies={'local-ui':'workspace:*','local-data':'file:./data.tgz'}))

    def install(directory, frozen):
        return s.call(directory,'node',pnpm,'install','--store-dir',store,'--offline',
                      '--ignore-scripts','--package-import-method=hardlink',
                      '--frozen-lockfile' if frozen else '--no-frozen-lockfile')

    def inspect(directory):
        result = {}
        for name in ['local-ui','local-data']:
            dep = directory/'apps/site/node_modules'/name
            file = dep/'index.js'
            result[name] = dict(path=str(dep.resolve()),symlink=dep.is_symlink(),
                junction=dep.is_junction(), tag=dep.lstat().st_reparse_tag,
                links=file.stat().st_nlink, storeMatches=[
                    str(x.relative_to(store)) for x in store.rglob('*')
                    if x.is_file() and x.samefile(file)])
        return result

    def check(directory,marker):
        text = s.call(directory/'apps/site','node','-p',
                      "require('local-ui')+'-'+require('local-data')")
        assert text==marker+'-data',text
        return text

    s.stage('A.install',lambda:install(ws,False))
    s.stage('A.repeat',lambda:install(ws,True))
    info = inspect(ws)
    save(s.out/'links.json',info)
    assert info['local-ui']['path']==str(lib)
    assert any('\\files\\' in p for p in info['local-data']['storeMatches'])
    s.stage('A.run',lambda:check(ws,'seed'))
    snapshot = inventory(store)
    src = ws/'apps/site/node_modules'
    for key in 'BCD':
        s.stage(key+'.create',lambda:s.create(key,[]))
        dest = s.r/key/'fixture/packages'
        for f in ws.rglob('*'):
            if 'node_modules' in f.parts or not f.is_file():
                continue
            target = dest/f.relative_to(ws)
            target.parent.mkdir(exist_ok=True,parents=True)
            target.write_bytes(f.read_bytes())
        if key!='B':
            # 只尝试链接所在目录，不跟随重解析点。
            def reject():
                import subprocess as sp
                p = sp.run([s.exe,'rw' if key=='C' else 'cow',src,s.r/('stage'+key),
                            '1',s.r/'cancel'],capture_output=True)
                assert p.returncode==1 and b'unsupported' in p.stderr
                return dict(exit=p.returncode,error=p.stderr.decode(),published=False)
            s.stage(key+'.reject',reject)
        s.stage(key+'.install',lambda:install(dest,True))
        (dest/'libs/ui/index.js').write_text("module.exports='"+key+"'")
        s.stage(key+'.run',lambda:check(dest,key))
        assert (dest/'apps/site/node_modules/local-ui').resolve()==dest/'libs/ui'
    s.stage('A.verify',lambda:check(ws,'seed'))
    after = inventory(store)
    save(s.out/'store.json',dict(before=len(snapshot),after=len(after),
          originalFilesUnchanged=all(after.get(k)==v for k,v in snapshot.items())))


if __name__=='__main__':
    s = Study('pnpm')
    try:
        exercise(s)
    finally:
        s.finish()
