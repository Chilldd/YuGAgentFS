"""复核默认实验批次，或传入新的结果目录。"""
from pathlib import Path
import json, statistics, sys

root = Path(sys.argv[1]) if len(sys.argv)>1 else Path(__file__).resolve().parents[1]/'results/linkbench-182222-101f03'
def read(name):
    return json.loads((root/name).read_bytes())

rows = [json.loads(line) for line in (root/'samples.jsonl').read_bytes().splitlines()]
assert len(rows)==54 and not Path(read('before.json')['root']).exists()
for group, results in read('summary.json').items():
    meta = read(group+'-fixture.json')
    assert len(meta['seedPaths'])==2
    print(group,meta['files'],len(meta['junctions']),meta['logical'],round(meta['prepMs'],2))
    for mode in ('cow','hardlink','copy'):
        batch = [x for x in rows if x['group']==group and x['mode']==mode]
        assert [x['round'] for x in batch]==list(range(6))
        times = [round(x['ms'],2) for x in batch]
        assert times==results[mode]['ms'] and statistics.median(times)==results[mode]['median']
        print(mode, min(times),statistics.median(times),max(times))
        for x in batch:
            assert x['verifiedModules']==meta['packages']+1
            assert x['sameStoreFile']==(mode=='hardlink')
            if mode!='hardlink':
                assert x['privateWrite'] and (group!='mixed' or x['largeWrite'])
            if mode=='cow':
                assert x['cloned']==meta['logical']-sum(p['written'] for p in x['probe'])
                assert x['cloned']%4096==0 and len(x['metadataDiff'])==2
        if mode=='cow':
            print('cloned',set(x['cloned'] for x in batch),'repeat',round(batch[-1]['repeatMs'],2))
print('54 samples verified')
