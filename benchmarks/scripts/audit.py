from lab import *
import statistics
out=results/('audit-'+time.strftime('%H%M%S'))
out.mkdir()
paths=[*agy.glob('scripts/*.ps1'),*agy.glob('results/*.json'),agy/'tools/refs-clone/src/main.rs',clone]
save(out/'hashes.json',{str(p):digest(p) for p in paths})
for p in paths:
    if p.suffix=='.json':
        json.loads(p.read_bytes())
        shutil.copyfile(p,out/p.name)
def read(pattern):
    return json.loads(next(out.glob(pattern)).read_bytes())
p=read('phase2.json')
d={k:statistics.median(r['elapsed_ms'] for r in v[-1]['runs']) for k,v in p['benchmarks'].items()}
d['samples']=len(p['integrity_samples'])
d['matches']=sum(r['match'] for r in p['integrity_samples'])
d['full']=statistics.median(r['clone_elapsed_ms'] for r in read('suppl5*')['runs_t8'])
d['whitelist']={k:sum(x[k] for x in read('suppl1*')['steps']['lw_create']['whitelist_stats'].values()) for k in ('files','cloned','fallback')}
for name in ('phase5','phase5-official-cargo'):
    d[name]={k:[r.get(f) for f in ('exit_code','elapsed_s','compiling_crates','target_logical_mb')] for k,r in read(name+'.json')['steps'].items() if 'exit_code' in r}
save(out/'check.json',d)
print(d)
cfg={}
for p in [base,base/ext,Path('D:/WorkSpace/YuG/nsh/yug-git'),Path.cwd(),Path.home()]:
    for parent in [p,*p.parents]:
        for name in ['config','config.toml']:
            c=parent/'.cargo'/name
            cfg[str(c)]=digest(c) if c.exists() else None
save(out/'env.json',dict(space=space(),configs=cfg,platform=sys.getwindowsversion()[:3],
    env={k:v for k,v in os.environ.items() if k in ['RUSTC_WRAPPER','RUSTC_WORKSPACE_WRAPPER','CARGO_TARGET_DIR','CARGO_HOME','RUSTC'] or k.startswith('CARGO_BUILD_') and k.endswith(('_DIR','WRAPPER','JOBS'))},
    names=[k for k in os.environ if k.startswith(('CARGO','SCCACHE','RUST'))],
    cargo=run('pwsh','-NoProfile','-Command','(Get-Command cargo -All).Source'),
    rustup=run('rustup','which','cargo',cwd=base),node=run('node','-v'),sccache=run('sccache','-V'),
    volume=run('pwsh','-NoProfile','-Command','Get-Volume -DriveLetter R | Select-Object FileSystem,AllocationUnitSize | ConvertTo-Json')))
