"""独立测试旧项目路径、生成文件失效，以及 clean 是否影响来源。"""
from stacks import Study, back, inventory, save, run

SOURCE = '''using System.Text.Json;
using System.Text.Json.Serialization;

public record Value(string marker);

[JsonSerializable(typeof(Value))]
internal partial class Context : JsonSerializerContext { }

public static class Message
{
    public static string Render() =>
        JsonSerializer.Serialize(new Value("api-seed"), Context.Default.Value);
}
'''


def test(s):
    a = s.r/'A/fixture'
    d = s.r/'D/fixture'
    src = s.repo/'fixture/backend/Domain/Message.cs'
    src.write_text(SOURCE)
    s.git('add','-f','--','fixture')
    s.tree = s.git('write-tree','--prefix=fixture/')
    s.stage('A.create',lambda:s.create('A',[]))
    s.stage('A.restore',lambda:s.restore(a))
    s.stage('A.build',lambda:s.api(a,'api-seed'))
    stable = inventory(a)
    s.stage('D.create',lambda:s.create('D',back))
    s.verify_copy('D',back)
    before = s.assets(d)
    def generated(w):
        root = w/'backend/Domain/obj/Debug/net8.0/generated'
        return inventory(root)
    files = generated(a)
    assert files and files==generated(d)
    msg = d/'backend/Domain/Message.cs'
    msg.write_text(SOURCE.replace('Value','CurrentValue').replace('api-seed','api-new'))
    s.stage('D.restore',lambda:s.restore(d))
    result = s.stage('D.build',lambda:s.api(d,'api-new'))
    after = generated(d)
    assert any('CurrentValue' in p for p in after)
    s.stage('D.clean',lambda:s.call(d/'backend','dotnet','clean','Projects.sln',
                                  '--nologo','-v','q','-m:1'))
    inventory_after = inventory(a)
    changed = sorted(k for k,v in stable.items() if inventory_after.get(k)!=v)
    save(s.out/'generator.json',dict(tree=s.tree,source=files,before=before,
        target=after,remaining=generated(d),result=result,changedInA=changed))
    assert not changed


if __name__=='__main__':
    s = Study('generator')
    try:
        test(s)
    finally:
        s.finish()
