"""独立验证显式文件刷写和目标依赖移除，不改原仓库。"""
from stacks import Study, npm, front, run, inventory, save
import json, os, time, sys


def flush(root):
    count = 0
    for f in root.rglob('*'):
        if f.is_file():
            with f.open('r+b') as stream:
                os.fsync(stream.fileno())
            count += 1
    return count


def test(s):
    a = s.r/'A/fixture'
    s.stage('A.create',lambda:s.create('A',[]))
    s.stage('A.install',lambda:s.install(a,False))
    device = '--flush' in sys.argv
    if device:
        s.stage('A.flush',lambda:flush(a/front))
    ref = inventory(a/front)
    if device:
        s.stage('quiet',lambda:time.sleep(2))
    for key in ('BCD' if device else 'D'):
        def make():
            x = s.create(key,[front])
            if device and key!='B':
                assert flush(s.r/key/'fixture'/front)==x[str(front)]['files']
            return x
        s.stage(key+('.createFlush' if device else '.create'),make)
        if key!='B':
            s.verify_copy(key,[front])
        if device:
            s.stage(key+'.wait',lambda:time.sleep(1))
    # 使用实际 master 和另一已有提交。测试项目放在独立 Git 树，未创建提交。
    w = s.r/'D/fixture'
    p = w/'frontend'
    cfg = p/'package.json'
    pkg = json.loads(cfg.read_bytes())
    del pkg['dependencies']['react-dom']
    save(cfg,pkg)
    s.stage('D.relock',lambda:s.call(p,'node',npm,'install','--package-lock-only',
                                     '--ignore-scripts','--offline','--no-fund','--no-audit'))
    lock = p/'package-lock.json'
    assert 'node_modules/react-dom' not in json.loads(lock.read_bytes())['packages']
    run('git','add','--','package.json','package-lock.json',cwd=p)
    newtree = run('git','write-tree','--prefix=fixture/',cwd=p)
    assert newtree!=s.tree
    # 故意保留失效依赖，验证仅检查 build 成功是否足够。
    stale = s.stage('D.stale',lambda:s.web(w,'front-seed'))
    clean = s.r/'older'
    s.git('worktree','add','-q','--detach',clean,'HEAD~1')
    run('git','read-tree','--prefix=fixture/','-u',newtree,cwd=clean)
    clean_fixture = clean/'fixture'
    s.stage('clean.ci',lambda:s.install(clean_fixture,True))
    assert not (clean_fixture/front/'react-dom').exists()
    def expect_failure():
        try:
            s.web(clean_fixture,'front-seed')
        except RuntimeError:
            assert 'react-dom/server' in s.current['commands'][-1]['output']
            return 'missing react-dom'
        raise AssertionError('clean build should fail')
    s.stage('clean.build',expect_failure)
    main = s.r/'branch'
    s.git('worktree','add','-q',main,'master')
    run('git','read-tree','--prefix=fixture/','-u',newtree,cwd=main)
    assert run('git','write-tree','--prefix=fixture/',cwd=main)==newtree
    assert inventory(a/front)==ref
    for key in ('CD' if device else 'D'):
        f = s.r/key/'fixture'/front/'react/index.js'
        other = f.with_suffix('.moved')
        f.rename(other)
        other.unlink()
        assert inventory(a/front)==ref
    save(s.out/'negative.json',dict(stale=stale,old=s.tree,new=newtree,
        master=run('git','rev-parse','HEAD',cwd=main),
        other=run('git','rev-parse','HEAD',cwd=clean),sourceIntact=True))


if __name__=='__main__':
    s = Study('relocate')
    try:
        test(s)
    finally:
        s.finish()
