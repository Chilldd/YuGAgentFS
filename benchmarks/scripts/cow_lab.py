"""仅用于本机受控 ReFS 夹具，禁止传入业务目录。python cow_lab.py rust|scale"""

import concurrent.futures as cf
import ctypes as ct
import hashlib
import json
import msvcrt
import os
import shutil
import subprocess
import sys
import threading
import time
import uuid
from pathlib import Path

clock = time.perf_counter
if (
    not __debug__
    or len(sys.argv) != 2
    or sys.argv[1]
    not in (
        "rust",
        "scale",
        "extents",
        "small",
        "git",
        "files",
        "perf",
        "edges",
        "net7",
        "net8",
        "nsh",
        "npm",
        "pnpm",
    )
):
    raise SystemExit("请按实验说明指定实验名，禁止禁用断言")
tag = sys.argv[1] + "-" + uuid.uuid4().hex[:8]
out = Path(__file__).resolve().parents[1] / "results" / "generic" / tag
out.mkdir(parents=True)
root = Path("D:/YuG-Workspaces/yugfs.volume") / ("lab-" + tag)
print(out, flush=True)
lock = threading.Lock()


def log(event, **data):
    with lock, (out / "events.jsonl").open("a", encoding="utf8") as f:
        print(
            json.dumps(
                dict(event=event, time=time.time(), **data),
                default=str,
                ensure_ascii=False,
            ),
            file=f,
        )


def run(p, *args, check=True, env=None):
    t = clock()
    r = subprocess.run(
        args,
        check=False,
        cwd=p,
        capture_output=True,
        encoding="oem" if args[0] == "fsutil" else "utf8",
        errors="replace",
        env=env,
    )
    log(
        "cmd",
        cwd=p,
        args=args,
        seconds=clock() - t,
        code=r.returncode,
        stdout=r.stdout,
        stderr=r.stderr,
    )
    if check and r.returncode:
        raise RuntimeError(args, r.stderr[-800:], r.stdout[-300:])
    return r.stdout.strip()


def space(label):
    d = json.loads(run(root if root.exists() else out, "yugfs", "doctor", "--json"))[
        "data"
    ]
    c = d["currentCapacity"]
    assert (
        d["currentVolume"]["fileSystem"] == "ReFS"
        and d["currentVolume"]["blockRefcounting"]
    )
    log(
        "space",
        label=label,
        used=c["volumeUsedBytes"],
        host=c["imageLength"],
        allocated=c["hostAllocatedBytes"],
    )
    assert min(c["volumeFreeBytes"], c["hostFreeBytes"]) > 12 * 2**30


space("initial")
root.mkdir()
space("root")
for k in list(os.environ):
    if k.startswith("GIT_"):
        del os.environ[k]
os.environ.update(
    GIT_CONFIG_GLOBAL="NUL", GIT_CONFIG_NOSYSTEM="1", GIT_TERMINAL_PROMPT="0"
)


def put(p, s):
    p.parent.mkdir(exist_ok=True, parents=True)
    p.write_text(s, encoding="utf8", newline="\n")


def git(p, *args):
    return run(p, "git", *args)


def init(p):
    p.mkdir()
    git(p, "init", "-b", "main")
    assert Path(git(p, "rev-parse", "--show-toplevel")).samefile(p)
    git(p, "config", "user.name", "Lab")
    git(p, "config", "user.email", "lab@example.invalid")


def commit(p):
    git(p, "add", ".")
    git(p, "commit", "-m", "实验样本")
    return git(p, "rev-parse", "HEAD")


def clone(a, b, negative=False):
    for flags in [("--dry-run",), ()]:
        r = json.loads(
            run(
                root,
                "yugfs",
                "clone",
                a,
                b,
                "--mode",
                "auto",
                *flags,
                "--json",
                check=False,
            )
        )
        if not r["success"] or r["data"].get("blockers"):
            log("blocked", src=a, result=r)
            assert negative and not b.exists(), r
            return
        assert not negative, r
    return r["data"]


def inventory(p):
    files = []
    junctions = 0
    for parent, dirs, names in os.walk(p):
        for name in dirs[:] + names:
            x = Path(parent) / name
            if x.lstat().st_file_attributes & 1024:
                if name in dirs:
                    dirs.remove(name)
                junctions += 1
            elif name in names:
                files.append(x)
    return {
        "files": len(files),
        "logical": sum(x.stat().st_size for x in files),
        "links": sum(x.stat().st_nlink > 1 for x in files),
        "junctions": junctions,
    }


def digest(p):
    with p.open("rb") as f:
        return hashlib.file_digest(f, "sha256").hexdigest()


def split(a, b):
    # 仅限停写的自建普通文件夹具。先核实集合闭合，再按独立文件克隆。
    from collections import Counter

    files = []
    for parent, dirs, names in os.walk(a):
        for name in dirs + names:
            x = Path(parent) / name
            assert not x.lstat().st_file_attributes & (1024 | 512)
            if name in names:
                files.append(x)
    counts = Counter(x.stat().st_ino for x in files)
    assert all(counts[x.stat().st_ino] == x.stat().st_nlink for x in files)
    if max(counts.values(), default=1) == 1:
        return clone(a, b)
    t = clock()
    cloned = written = 0
    for x in files:
        y = b / x.relative_to(a)
        y.parent.mkdir(parents=True, exist_ok=True)
        n = x.stat().st_size
        aligned = n // 4096 * 4096
        with x.open("rb") as f, y.open("xb") as g:
            g.truncate(n)
            if aligned:
                req = (ct.c_longlong * 4)(
                    msvcrt.get_osfhandle(f.fileno()), 0, 0, aligned
                )
                if not ct.windll.kernel32.DeviceIoControl(
                    ct.c_void_p(msvcrt.get_osfhandle(g.fileno())),
                    0x98344,
                    req,
                    32,
                    None,
                    0,
                    ct.byref(ct.c_ulong()),
                    None,
                ):
                    raise ct.WinError()
            f.seek(aligned)
            g.seek(aligned)
            g.write(f.read())
        shutil.copystat(x, y)
        cloned += aligned
        written += n - aligned
    log(
        "split",
        src=a,
        dst=b,
        files=len(files),
        cloned=cloned,
        written=written,
        seconds=clock() - t,
    )


def parallel(fn, items):
    with cf.ThreadPoolExecutor(len(items)) as pool:
        return list(pool.map(fn, items))


def rust(scale):
    official = run(root, "rustup", "which", "cargo")
    fork = shutil.which("cargo")
    for exe in [official, fork, "rustc"]:
        run(root, exe, "-Vv")
    run(root, "rustup", "which", "rustc")
    cache = Path.home() / ".cargo/targets"
    name = "trial" + tag.split("-")[-1]
    p = root / "repo"
    init(p)
    put(p / ".gitignore", "/target\n")
    put(
        p / "Cargo.toml",
        f'[package]\nname="{name}"\nversion="0.1.0"\nedition="2021"\n[dependencies]\npart={{path="part"}}\n',
    )
    put(
        p / "part/Cargo.toml",
        '[package]\nname="part"\nversion="0.1.0"\nedition="2021"\n',
    )
    put(p / "part/src/lib.rs", "pub fn v()->i32{1}")

    def edit(w, i):
        put(
            w / "src/main.rs",
            f'fn main(){{println!("{{}}",part::v()+{i})}}\n#[test]fn valid(){{assert_eq!(part::v(),1)}}',
        )

    edit(p, 0)
    run(p, official, "generate-lockfile")
    media = sys.argv[1] in ("scale", "extents")
    if media:
        (p / "media.bin").write_bytes(os.urandom(32 << 20))
    head = commit(p)
    log("source", head=head, **inventory(p))

    def global_size(label):
        log(
            "cache",
            label=label,
            entries={x.name: inventory(x) for x in cache.glob(name + "*")},
        )

    for group, exe in [("AB", official), ("CD", fork)]:
        if scale and group == "AB":
            continue
        seed = root / ("seed" + group)
        git(p, "worktree", "add", "--detach", seed, head)
        global_size("before" + group)
        run(seed, exe, "build", "-vv")
        log("target", group=group, **inventory(seed / "target"))
        global_size("warm" + group)

        def create(w, cow, seed=seed):
            if media and cow:
                git(p, "worktree", "add", "--detach", "--no-checkout", w, head)
                git(w, "read-tree", "HEAD")
                clone(seed / "media.bin", w / "media.bin")
                git(
                    w,
                    "checkout-index",
                    *git(w, "ls-files", "--", ":!media.bin").splitlines(),
                )
                assert not git(w, "status", "--porcelain")
            else:
                git(p, "worktree", "add", "--detach", w, head)
            if cow:
                split(seed / "target", w / "target")

        for n in [10] if sys.argv[1] == "extents" else [1, 3, 5, 10] if scale else [1]:
            for rep in range(3):
                for g in group[:: 1 if rep % 2 == 0 else -1]:
                    key = f"{g}{n}_{rep}"
                    ws = [root / f"{key}_{i}" for i in range(n)]

                    def phase(label, fn, key=key, ws=ws):
                        from cow_monitor import measure

                        log(
                            "phase",
                            key=key,
                            stage=label,
                            **measure(lambda: parallel(fn, ws)),
                        )
                        space(key + label)
                        if scale:
                            global_size(key + label)

                    space(key + "start")
                    if scale:
                        global_size(key + "start")

                    def blocks(stage, ws=ws, key=key, seed=seed):
                        if sys.argv[1] == "extents":
                            from cow_extents import inspect

                            inspect(ws, seed, key, stage, log)

                    phase("create", lambda w, cow=g == group[1]: create(w, cow))
                    blocks("create")
                    for w in ws:
                        log("created", key=key, path=w, **inventory(w))
                    phase("build", lambda w, exe=exe: run(w, exe, "build"))
                    blocks("build")
                    phase("repeat", lambda w, exe=exe: run(w, exe, "build"))
                    if not scale:
                        run(ws[0], exe, "test")
                        assert run(ws[0], exe, "run") == "1"
                    for j in range(2):
                        for i, w in enumerate(ws):
                            edit(w, 10 * j + i + 2)
                        phase("edit" + str(j), lambda w, exe=exe: run(w, exe, "build"))
                        blocks("edit" + str(j))
                        for i, w in enumerate(ws):
                            assert run(w, w / "target/debug" / f"{name}.exe") == str(
                                10 * j + i + 3
                            )
                            log("workspace", key=key, path=w, **inventory(w))
                    if not scale:
                        w = ws[0]
                        edit(w, 30)
                        put(w / "part/src/lib.rs", "pub fn v()->i32{3}")
                        assert run(w, exe, "run") == "33"
                        put(
                            w / "part/Cargo.toml",
                            (w / "part/Cargo.toml")
                            .read_text()
                            .replace("0.1.0", "0.2.0"),
                        )
                        assert run(w, exe, "run") == "33"
                    t = clock()
                    for w in ws:
                        git(p, "worktree", "remove", "--force", w)
                    log("phase", key=key, stage="remove", seconds=clock() - t)
                    time.sleep(0.35)
                    space(key + "remove")
                    assert run(seed, exe, "run") == "1"
                    global_size(key)
        if not scale:
            env = dict(os.environ, CARGO_HOME=str(root / ("controlled" + group)))
            w = root / ("clean" + group)
            git(p, "worktree", "add", "--detach", w, head)
            for op in ["build", "clean", "run"]:
                result = run(w, exe, op, env=env)
            assert result == "1" and run(seed, exe, "run") == "1"
    log("passed")


if __name__ == "__main__":
    rust(sys.argv[1] in ("scale", "small", "extents"))
