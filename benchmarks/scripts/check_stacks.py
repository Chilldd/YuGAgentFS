"""离线复查 2026-12-24 固定原始批次，标准输出为 CSV。"""
import csv
import json
import sys
from pathlib import Path

root = Path(__file__).resolve().parents[1]/'results'


def load(folder, name):
    return json.loads((root/folder/(name+'.json')).read_bytes())


mixed = 'mixed-163308-5e8997'
net7 = 'net7-163508-812988'
gen = 'generator-163448-119367'
pnpm = 'pnpm-163430-79ed52'
device = 'relocate-163556-514e21'
change = 'relocate-163634-4f969a'
data = {}
for folder in [mixed, net7, gen, pnpm, device, change]:
    assert load(folder,'after')['hostSize']>=load(folder,'before')['space']['hostSize']
    data[folder] = {e['stage']: e for e in load(folder,'events')}
    for stage, event in data[folder].items():
        for cmd in event['commands']:
            if stage=='clean.build':
                assert cmd['exit'] and 'react-dom/server' in cmd['output']
            else:
                assert cmd['exit']==0
for name in (mixed, net7):
    events = data[name]
    assert load(name,'isolation')['stable']
    for k in 'BCD':
        assert events[k+'.incrementApi']['result']['http']['marker']=='api-'+k
        if name==mixed:
            assert events[k+'.incrementWeb']['result']==f'<strong>front-{k}</strong>'
    for k in 'CD':
        assert all('\\A\\fixture\\' in x for x in load(name,k+'-assets-before').values())
        result = events[k+'.api']['result']
        assert all(f'\\{k}\\fixture\\' in x for x in result['assets'].values())
        assert any(x.endswith('FileListAbsolute.txt') for x in result['seedPaths'])
        for path, item in load(name,k+'-checked').items():
            assert item['logical']==item['written']+item['cloned']
            assert item['files']==events[k+'.create']['result'][path]['files']
    assert events['D.changeBuild']['result']['deps']==['Newtonsoft.Json/13.0.4']
assert data[mixed]['parallelWeb']['result']==['<strong>front-C</strong>','<strong>front-D</strong>']
g = load(gen,'generator')
assert not g['changedInA'] and g['result']['http']['marker']=='api-new'
for typ in ('Value','CurrentValue'):
    assert any(x.endswith('Context.'+typ+'.g.cs') for x in g['remaining'])
links = load(pnpm,'links')
assert links['local-ui']['junction'] and links['local-data']['links']>1
assert any('\\files\\' in p for p in links['local-data']['storeMatches'])
for k in 'CD':
    assert data[pnpm][k+'.reject']['result']['published'] is False
    assert data[pnpm][k+'.run']['result']==k+'-data'
assert load(change,'negative')['sourceIntact']
assert data[change]['clean.build']['result']=='missing react-dom'
assert data[change]['D.stale']['result']=='<strong>front-seed</strong>'
assert all(x['expected']==x['actual'] for x in load('', 'plan-163619-ddcc52'))
writer = csv.writer(sys.stdout,lineterminator='\n')
writer.writerow(['run','stage','seconds','disk0','disk0Delayed','nvmeDelayed','disk1Delayed',
                 'RUsedDelayed','hostGrowth','cpuMs','peakWSMax','processRead','processWrite'])
for name, events in data.items():
    for stage,e in events.items():
        a,b,c = (e[x] for x in ['start','end','settled'])
        assert a['host']<=b['host']<=c['host'] and a['virtual']<=b['virtual']<=c['virtual']
        assert a['dataUnitsWritten']<=b['dataUnitsWritten']<=c['dataUnitsWritten']
        commands = e['commands']
        writer.writerow([name,stage,round(e['seconds'],4),b['host']-a['host'],c['host']-a['host'],
            (c['dataUnitsWritten']-a['dataUnitsWritten'])*512000,c['virtual']-a['virtual'],
            a['space']['R']-c['space']['R'],c['space']['hostSize']-a['space']['hostSize'],
            *[(max if key=='peakWS' else sum)(cmd[key] for cmd in commands) if commands else ''
              for key in ['cpuMs','peakWS','read','write']]])
