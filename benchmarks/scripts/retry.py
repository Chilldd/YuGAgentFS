from recovery import *
from storage import compile_probe

l=Lab('recover-retry')
try:
    r=l.root
    l.checkout()
    v=r/'v1'
    v.mkdir()
    (v/'file').write_bytes(os.urandom(4096))
    save(r/'manifest',manifest(v))
    lease=r/'version.lock'
    lease.touch()
    (r/'task.lock').touch()
    record(r/'task.json',dict(name='task',state='Creating',commit=commit))
    data={'first':recover(r,'task')}
    assert data['first']=='Retry'
    data['path']=run(sys.executable,'-B',Path(__file__).with_name('recovery.py'),r,'task','none')
    data['second']=recover(r,'task')
    assert data['second']=='KeepReady' and Path(data['path'])==r/'task'
    for action in ['update','delete']:
        with lock(lease,True):
            try:
                with lock(lease):
                    v.rename(r/'retired')
            except OSError as e:
                data[action]=e.winerror
            assert data[action]==32
    with lock(lease):
        v.rename(r/'retired')
    assert manifest(r/'task/target')==manifest(r/'retired')
    exe=compile_probe(l)
    src=r/'many'
    src.mkdir()
    for i in range(2048):
        (src/str(i)).write_bytes(b'x'*4096)
    stage=r/'staging'
    cancel=r/'cancel'
    p=sp.Popen([exe,'cow',src,stage,'1',cancel],stdout=sp.PIPE,stderr=sp.PIPE)
    wait(lambda:stage.exists() and next(stage.iterdir(),None)!=None)
    cancel.touch()
    out,err=p.communicate(timeout=15)
    data.update(cancel=json.loads(out),exit=p.returncode,partial=len(list(stage.iterdir())))
    save(l.out/'retry.json',data)
    assert 0<data['partial']<2048 and data['exit']==130
    print(data)
finally:
    l.finish()
