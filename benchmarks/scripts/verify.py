from lab import *
import re
def read(name):
    return json.loads((results/name).read_bytes())
def lines(name):
    return [json.loads(x) for x in (results/name).read_bytes().splitlines()]
for name,sha in read('audit-161257/hashes.json').items():
    assert digest(Path(name))==sha,name
for name,sha in read('audit-161257/env.json')['configs'].items():
    assert (digest(Path(name)) if Path(name).exists() else None)==sha,name
for path in results.glob('*/before.json'):
    assert not Path(json.loads(path.read_bytes())['root']).exists(),path
for folder in results.glob('cache-*'):
    for p in folder.glob('*.jsonl'):
        d=json.loads(p.with_suffix('.json').read_bytes())
        arts=[x for x in lines(p.relative_to(results)) if x['reason']=='compiler-artifact']
        assert d['exit']==0 and len(arts)==d['units']
        assert d['rebuilt']==[x['package_id'] for x in arts if not x['fresh']]
for mode in ['standard','cow','rw']:
    stem='nsh-161736-a4b7e2/'+mode
    j=read(stem+'.json')
    assert not (j['exit'] or j['watch'] or j['status'])
    pid=j['pid']
    for exe in ['nsh.exe','cargo.exe','rustc.exe']:
        child=next(x for x in lines(stem+'.jsonl') if x['parent']==pid and x['path'] and Path(x['path']).name==exe)
        pid=child['pid']
        if exe!='nsh.exe':
            assert '1.97.0-' in child['path']
p='perf-161904-698147/'
a=lines(p+'samples.jsonl')
assert len(a)==72 and all(x['exit']==0 for x in a)
assert sum(x.get('verified',False) for x in a)==6
for key,s in read(p+'summary.json').items():
    assert s['ms']==sorted(round(x['ms'],3) for x in a if key==f"{x['group']}-{x['mode']}-{x['n']}")
c=read('files-162045-2ce163/cases.json')
assert c['source']==c['newFiles'] and c['overwritten'] and not c['adsRetained']
assert all(x['expect']==x['actual'] for x in read('contract.json'))
assert read('recover-retry-162115-fd27d8/retry.json')['exit']==130
assert len(read('recover-161528-3dece2/recovery.json')['cases'])==6
root=results.parents[1]
for f in [*root.glob('docs/**/*.md'),root/'benchmarks/README.md']:
    for ref in re.findall(r'\]\(([^)]+)\)',f.read_text(encoding='utf8')):
        if not ref.startswith(('http','#')):
            assert (f.parent/ref.split('#')[0]).exists(),(f,ref)
print('checked',len(list(results.glob('*/before.json'))),'runs',space())
