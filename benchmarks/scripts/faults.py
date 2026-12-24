from storage import *
from recovery import record, recover, lock, kernel
from unittest.mock import patch

def test(l):
    exe=compile_probe(l)
    r=l.root
    src=r/'src'
    src.mkdir()
    f=src/'data'
    f.write_bytes(os.urandom(8193))
    initial=digest(f)
    data={}
    with lock(f,True):
        h=kernel.CreateFileW(str(f),0x40000000,7,None,3,0,None)
        data['rewrite']=ct.get_last_error()
        assert h==ct.c_void_p(-1).value and data['rewrite']==32
        assert not kernel.DeleteFileW(str(f))
        data['delete']=ct.get_last_error()
        assert data['delete'] in (5,32)
    assert digest(f)==initial
    with f.open('r+b') as writer:
        data['activeWriter']=invoke([exe,'cow',src,r/'failed','1',r/'cancel'])
        assert data['activeWriter']['exit']==1 and not (r/'failed/data').exists()
    for code in [5,112,21]:
        name='fault'+str(code)
        (r/(name+'.lock')).touch()
        journal=r/(name+'.json')
        last=dict(name=name,commit=commit,state='Cloning')
        record(journal,last)
        with patch.object(Path,'replace',side_effect=ct.WinError(code)):
            try:
                record(journal,dict(last,state='Ready'))
            except OSError as e:
                assert e.winerror==code
        assert json.loads(journal.read_text())==last
        data[name]=recover(r,name)
        assert data[name]=='Unavailable'
    # 真正触发不同完整性设置，检查返回码与失败文件清理。
    run('pwsh','-NoProfile','-Command',f'$ErrorActionPreference="Stop"; Set-FileIntegrity -FileName {f} -Enable $true')
    data['integrity']=invoke([exe,'cow',src,r/'mismatch','1',r/'cancel'])
    assert data['integrity']['exit']==1 and not (r/'mismatch/data').exists() and digest(f)==initial
    run('pwsh','-NoProfile','-Command',f'$ErrorActionPreference="Stop"; Set-FileIntegrity -FileName {f} -Enable $false')
    assert invoke([exe,'cow',src,r/'retry','1',r/'cancel'])['exit']==0
    assert digest(r/'retry/data')==initial
    data['retry']=True
    save(l.out/'faults.json',data)
    print(data)
l=Lab('fault')
try:
    test(l)
finally:
    l.finish()
