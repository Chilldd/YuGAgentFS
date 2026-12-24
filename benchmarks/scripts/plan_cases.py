"""按路径分量测试决策表，不读取用户配置、不执行复制。"""
from pathlib import PurePosixPath as P
from lab import save, results, time, uuid


def select(path, tasks, rules, tracked, excluded):
    path = P(path.casefold())
    parents = [path,*path.parents]
    if any(x in ('.git','.env','.npmrc') or x.startswith('.env.') for x in path.parts):
        return 'deny'
    if any(P(x) in parents or path in P(x).parents for x in tracked):
        return 'tracked'
    if any(P(x) in parents for x in excluded):
        return 'exclude'
    matches = [r for r in rules if r[0] in tasks and P(r[1]) in parents]
    outcomes = {r[2] for r in matches}
    if len(outcomes)>1:
        return 'conflict'
    return next(iter(outcomes),'unknown')


rules = [('web','frontend/node_modules','cow'),
         ('web','frontend/node_modules/react','cow'),
         ('web','frontend/node_modules','cow'),
         ('api','backend/api/obj','restore'),
         ('rust','tools/custom-target','cow'),
         ('docs','tools/custom-target','copy')]
cases = [
    ('frontend/node_modules/react/x','cow'), ('frontend/node_modules/.vite/a','exclude'),
    ('frontend/node_modules/.env.dev','deny'), ('frontend/node_modules/.npmrc','deny'),
    ('FRONTEND/NODE_MODULES/Tracked','tracked'), ('frontend/node_modules','tracked'),
    ('frontend/node_modules/a/.git/config','deny'), ('frontend/node_modules2/a','unknown'),
    ('backend/Api/obj/project.assets.json','restore'), ('tools/custom-target/a','cow'),
    ('tools/target/a','unknown')]
tasks = ['web','api','rust']
rows = []
for path,expected in cases:
    actual = select(path,tasks,rules,['frontend/node_modules/tracked'],['frontend/node_modules/.vite'])
    assert actual==expected
    rows.append(dict(path=path,expected=expected,actual=actual))
for active,expected in [(['web'],'unknown'),(['rust','docs'],'conflict')]:
    actual = select('tools/custom-target/a',active,rules,[],[])
    assert actual==expected
    rows.append(dict(tasks=active,path='tools/custom-target/a',expected=expected,actual=actual))
p = results/('plan-'+time.strftime('%H%M%S')+'-'+uuid.uuid4().hex[:6]+'.json')
save(p,rows)
print(p,len(rows))
