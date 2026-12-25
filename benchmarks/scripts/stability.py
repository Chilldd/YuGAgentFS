"""Windows 本机隔离实验。参数依次为已挂载的工作卷、YuG-Git 仓库和新结果目录。"""
from pathlib import Path
import concurrent.futures as cf
import hashlib
import json
import shutil
import subprocess
import sys
import tempfile
import time

mount, original, out = map(lambda p: Path(p).absolute(), sys.argv[1:])
out.mkdir(exist_ok=False)
exe = Path(__file__).resolve().parents[2] / "target/release/yugfs.exe"


def run(p, *args):
    r = subprocess.run(args, cwd=p, capture_output=True, timeout=240)
    with (out / "commands.jsonl").open("a", encoding="utf8") as f:
        print(json.dumps([str(p), list(map(str, args)), r.returncode]), file=f)
    if r.returncode:
        raise RuntimeError((r.stdout + r.stderr).decode("utf8", "replace")[-1500:])
    return r.stdout


def cli(*args):
    return json.loads(run(exe.parent, exe, *args, "--json"))["data"]


def space():
    v, = [v for v in cli("volume", "list")["volumes"]
          if v["mounted"] and v["managed"] and Path(v["mounts"][0]).samefile(mount)]
    free = v["capabilities"]["freeBytes"]
    if min(free, v["hostFreeBytes"]) < 25 * 2**30 or v["capabilities"]["fileSystem"] != "ReFS":
        raise RuntimeError("卷或宿主空间不足")
    return [free, v["hostAllocatedBytes"]]


initial = space()
clock = time.perf_counter
with tempfile.TemporaryDirectory(dir=mount, prefix="verify-") as td:
    root = Path(td)
    repo = root / "repo"
    run(root, "git", "clone", "--no-local", "--no-tags", original, repo)

    def git(p, *args):
        return run(p, "git", "-c", "core.hooksPath=NUL", *args)

    assert Path(git(repo, "rev-parse", "--show-toplevel").decode().strip()).samefile(repo)
    head = git(repo, "rev-parse", "HEAD")
    assert head.strip() == b"af51d362a49303d2afeee24e391f9751043af26d"
    wt = root / "outside"
    git(repo, "worktree", "add", "--detach", wt, "HEAD")
    for rel in ["existing", "staged", "fresh", "cache/a/b/.env.local", "cache/a/b/plain"]:
        f = repo / rel
        f.parent.mkdir(parents=True, exist_ok=True)
        f.write_bytes(b"source")
    user = wt / "existing"
    user.write_bytes(b"user")
    (wt / "staged").write_bytes(b"index")
    git(wt, "add", "staged")
    (wt / "staged").unlink()
    sha = lambda p: hashlib.sha256(p.read_bytes()).hexdigest()
    before = sha(user)
    args = ["workspace", "apply", "--source", repo, "--worktree", wt, "--include-untracked"]
    preview = cli(*args, "--dry-run")
    assert not (wt / "fresh").exists()
    result = cli(*args)
    assert before == sha(user) and not (wt / "staged").exists()
    assert not (wt / "cache/a/b/.env.local").exists() and (wt / "fresh").read_bytes() == b"source"
    (out / "apply.json").write_text(json.dumps([before, sha(user), preview, result], indent=2))
    git(repo, "worktree", "remove", "--force", wt)
    official = run(repo, "rustup", "which", "cargo").decode().strip()
    build = ["build", "-j", "2", "--locked", "--offline", "--manifest-path", "native/core/Cargo.toml"]
    cache = Path("native/core/target")
    cargo = ["rustup", "run", "1.97.0-x86_64-pc-windows-msvc", "cargo"]
    run(repo, *cargo, *build)
    assert (repo / cache).is_dir()
    (out / "env.json").write_text(json.dumps([head.decode(), official, run(repo, official, "-V").decode(),
        shutil.which("cargo"), run(repo, "cargo", "-V").decode(), initial]))
    modes = ["native", "default", "inherit", "copy"]
    for n in [1, 3, 5, 10]:
        for trial in range(3):
            for mode in modes[trial:] + modes[:trial]:
                start = space()
                if initial[0] - start[0] > 12 * 2**30:
                    raise RuntimeError("超过实验预算")
                rows = []
                t = clock()
                for i in range(n):
                    w = root / f"w{i}"
                    if mode in ("native", "copy"):
                        git(repo, "worktree", "add", "--detach", w, "HEAD")
                        if mode == "copy":
                            shutil.copytree(repo / cache, w / cache)
                        rows.append((w, None))
                    else:
                        flags = ["--inherit", cache.as_posix(), "--hardlink", "preserve"] if mode == "inherit" else []
                        report = cli("workspace", "create", "--repo", repo, "--path", w, *flags)
                        rows.append((w, report))
                creation = clock() - t
                for w, _ in rows:
                    assert git(w, "rev-parse", "HEAD") == head and not git(w, "status", "--porcelain")
                    assert git(w, "ls-files", "--stage", "-z") == git(repo, "ls-files", "--stage", "-z")
                times = []
                for phase in range(3):
                    if phase == 2:
                        for w, _ in rows:
                            with (w / "native/core/src/lib.rs").open("ab") as f:
                                f.write(b"\n// incremental\n")
                    t = clock()
                    with cf.ThreadPoolExecutor(max_workers=n) as pool:
                        list(pool.map(lambda row: run(row[0], *cargo, *build), rows))
                    times.append(clock() - t)
                end = space()
                t = clock()
                for w, rep in rows:
                    assert w.parent == root and not w.is_junction()
                    if rep:
                        cli("workspace", "remove", rep["workspaceId"], "--repo", repo, "--force")
                    else:
                        git(repo, "worktree", "remove", "--force", w)
                    assert not w.exists()
                elapsed = clock() - t
                with (out / "rows.jsonl").open("a") as f:
                    print(json.dumps(dict(n=n, mode=mode, trial=trial, create=creation, builds=times,
                        remove=elapsed, start=start, end=end, after=space(),
                        counts=[r["stats"]["counts"] for _, r in rows if r])), file=f)
                print(n, trial, mode, creation, times, flush=True)
