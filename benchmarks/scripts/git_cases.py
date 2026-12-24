from lab import *
l=Lab('git')
try:
    l.checkout()
    r=l.root
    repo=l.repo
    info=repo/'.git/info/attributes'
    info.write_text('App.tsx filter=marker\n')
    def git(*args):
        return run('git',*args,cwd=repo)
    git('config','filter.marker.smudge','sed "1i// CHECKOUT"')
    git('config','filter.marker.clean','sed "1d"')
    git('config','filter.marker.required','true')
    (repo/'App.tsx').write_text('dirty')
    (repo/'unknown').touch()
    w=r/'branch'
    git('worktree','add','-q',w,'master')
    old=r/'earlier'
    git('worktree','add','-q','--detach',old,'HEAD~1')
    d={}
    for p in [w,old]:
        status=run('git','status','--porcelain',cwd=p)
        assert not status and not (p/'unknown').exists() and (p/'App.tsx').read_bytes().startswith(b'// CHECKOUT')
        d[p.name]=dict(head=run('git','rev-parse','HEAD',cwd=p),status=status,filter=True)
    assert d['branch']['head']!=d['earlier']['head']
    assert (repo/'App.tsx').read_text()=='dirty'
    # 仅在独立索引放置 gitlink 和忽略路径冲突，无需创建提交。
    git('update-index','--add','--cacheinfo',f'160000,{commit},modules/sample')
    blob=git('rev-parse','HEAD:App.tsx')
    git('update-index','--add','--cacheinfo',f'100644,{blob},target/conflict')
    d['conflicts']=git('ls-files','--stage','--','target','modules')
    assert '160000' in d['conflicts'] and 'target/conflict' in d['conflicts']
    payload=b'worktree-local-lfs\n'
    pointer=sp.check_output(['git','lfs','clean','demo.bin'],cwd=repo,input=payload)
    assert pointer.startswith(b'version ') and sp.check_output(['git','lfs','smudge','demo.bin'],cwd=w,input=pointer)==payload
    d['localPointer']=pointer.decode()
    save(l.out/'git.json',d)
    print(d)
finally:
    l.finish()
