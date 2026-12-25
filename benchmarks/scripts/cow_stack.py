import json
import os
import shutil
import subprocess
import sys
from pathlib import Path

from cow_lab import (
    clock,
    clone,
    commit,
    digest,
    git,
    init,
    inventory,
    log,
    parallel,
    put,
    root,
    run,
    split,
)

p = root / "repo"
init(p)


def tree(name):
    w = root / name
    git(p, "worktree", "add", "--detach", w, "HEAD")
    return w


def dotnet():
    version = sys.argv[1][-1]
    put(p / ".gitignore", "bin/\nobj/\n")
    for project in ["Lib", "Tests"]:
        extras = (
            ""
            if project == "Lib"
            else """<ItemGroup>
<ProjectReference Include="../Lib/Lib.csproj"/>
<PackageReference Include="Microsoft.NET.Test.Sdk" Version="17.11.1"/>
<PackageReference Include="xunit" Version="2.9.2"/>
<PackageReference Include="xunit.runner.visualstudio" Version="2.8.2"/>
</ItemGroup>"""
        )
        put(
            p / project / (project + ".csproj"),
            f'<Project Sdk="Microsoft.NET.Sdk"><PropertyGroup><TargetFramework>net{version}.0</TargetFramework></PropertyGroup>{extras}</Project>',
        )

    def edit(w, n):
        put(
            w / "Lib/Value.cs",
            f"public class Value {{ public static int Get() => {n}; }}",
        )
        put(
            w / "Tests/Verify.cs",
            f"public class Verify {{ [Xunit.Fact] public void Output() => Xunit.Assert.Equal({n}, Value.Get()); }}",
        )

    edit(p, 1)
    run(p, "dotnet", "new", "sln", "-n", "Sample")
    run(p, "dotnet", "sln", "add", "Lib", "Tests")
    run(p, "dotnet", "nuget", "locals", "global-packages", "--list")
    commit(p)

    def test(w):
        for cmd in ["restore", "build", "test"]:
            s = run(
                w,
                "dotnet",
                cmd,
                "--nologo",
                "-v",
                "m",
                *(
                    {"restore": [], "build": ["--no-restore"], "test": ["--no-build"]}[
                        cmd
                    ]
                ),
            )
            if cmd == "test":
                assert "Passed" in s or "通过" in s, s
        assets = json.loads((w / "Tests/obj/project.assets.json").read_text())
        assert Path(assets["project"]["restore"]["projectPath"]).samefile(
            w / "Tests/Tests.csproj"
        )

    test(p)
    ws = [tree("a"), tree("b")]
    for i, w in enumerate(ws):
        for project in ["Lib", "Tests"]:
            for d in ["bin", "obj"]:
                split(p / project / d, w / project / d)
        log(
            "absolute",
            source=str(p)
            in json.dumps(
                json.loads((w / "Tests/obj/project.assets.json").read_text()),
                ensure_ascii=False,
            ).replace("\\\\", "\\"),
        )
        edit(w, i + 2)
    parallel(test, ws)
    git(p, "worktree", "remove", "--force", ws[0])
    test(ws[1])
    test(p)


def node():
    tool = sys.argv[1] + ".cmd"
    put(p / ".gitignore", "node_modules/\n")
    put(
        p / "package.json",
        json.dumps(
            {
                "name": "example",
                "version": "1.0.0",
                "scripts": {"build": "node build.js"},
                "dependencies": {"is-number": "7.0.0"},
            }
        ),
    )
    put(
        p / "build.js",
        'if(!require("is-number")(42))process.exit(1);console.log("result=42")',
    )
    if tool == "pnpm.cmd":
        run(p, tool, "store", "path")
    run(p, tool, "install", "--ignore-scripts")
    commit(p)

    def build(w):
        assert "result=42" in run(w, tool, "run", "build")

    build(p)
    w = tree("other")
    d = p / "node_modules"
    log("modules", **inventory(d))
    if (d / "is-number").is_junction() or (d / "is-number").is_symlink():
        log("link", path=os.readlink(d / "is-number"))
        clone(d, w / "node_modules", True)
        run(w, tool, "install", "--ignore-scripts")
    else:
        split(d, w / "node_modules")
    build(w)
    shared = (w / "node_modules/is-number/index.js").samefile(d / "is-number/index.js")
    log("nativeShared", sameFile=shared)
    if shared:
        assert tool == "pnpm.cmd"
        run(p, "fsutil", "hardlink", "list", d / "is-number/index.js")
    git(p, "worktree", "remove", "--force", w)
    build(p)
    run(tree("fresh"), tool, "install", "--offline", "--ignore-scripts")
    build(root / "fresh")


def nsh():
    src = Path("D:/WorkSpace/YuG/nsh/yug-git")
    git(p, "fetch", "--no-tags", src, "HEAD")
    git(p, "checkout", "--detach", "FETCH_HEAD")
    assert git(p, "rev-parse", "HEAD") == "af51d362a49303d2afeee24e391f9751043af26d"
    tool = Path(".nsh/toolchain")
    assert not (src / tool).lstat().st_file_attributes & 1024
    for parent, dirs, names in os.walk(src / tool):
        for name in dirs + names:
            assert not (Path(parent) / name).lstat().st_file_attributes & 1024
    shutil.copytree(src / tool, p / tool)
    run(p, "rustup", "which", "cargo")

    def build(w):
        t = clock()
        proc = subprocess.Popen(
            ["node", "scripts/nsh.mjs", "build"],
            cwd=w,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
        )
        trace = subprocess.Popen(
            [
                "pwsh",
                "-NoProfile",
                "-File",
                Path(__file__).with_name("trace.ps1").resolve(),
                str(proc.pid),
            ],
            stdout=subprocess.PIPE,
        )
        output = proc.communicate()[0].decode(errors="replace")
        log(
            "nsh",
            path=w,
            seconds=clock() - t,
            code=proc.returncode,
            output=output,
            trace=trace.communicate()[0].decode(errors="replace"),
        )
        assert proc.returncode == 0, output[-500:]
        assert not git(w, "status", "--porcelain")
        return {
            str(x.relative_to(w)): digest(x)
            for x in (w / ".nsh/out").rglob("*")
            if x.is_file()
        }

    a = tree("a")
    first = build(a)
    b = tree("b")
    for d in [".nsh", "target"]:
        log("tree", directory=d, **inventory(a / d))
        split(a / d, b / d)
    second = build(b)
    log("compare", a=first, b=second)
    assert first and first == second


{"net7": dotnet, "net8": dotnet, "npm": node, "pnpm": node, "nsh": nsh}[sys.argv[1]]()
log("passed")
