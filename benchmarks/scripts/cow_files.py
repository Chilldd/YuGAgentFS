import os
import random
import shutil
import sys

from cow_lab import clock, clone, digest, log, parallel, put, root, run, space, split


def files():
    a = root / "seed"
    for rel in [
        "src/a.rs",
        "config.json",
        "img.png",
        "font.ttf",
        "target/a",
        "bin/b",
        "obj/x",
        "node_modules/q/index.js",
    ]:
        put(a / rel, rel * 1301)
    for i in range(3000):
        put(a / "tiny" / str(i), "x" * 93)
    large = a / "large"
    large.write_bytes(os.urandom((128 << 20) + 13))
    sparse = a / "sparse"
    sparse.touch()
    run(root, "fsutil", "sparse", "setflag", sparse)
    with sparse.open("r+b") as f:
        f.seek(64 << 20)
        f.write(b"abc" * 2049)

    def manifest(d):
        return {str(x.relative_to(d)): digest(x) for x in d.rglob("*") if x.is_file()}

    expected = manifest(a)
    space("before")
    ws = [root / str(i) for i in range(3)]
    parallel(lambda w: clone(a, w), ws)
    space("derived")
    for w in ws:
        assert manifest(w) == expected
        run(root, "fsutil", "sparse", "queryflag", w / "sparse")
    for x in [large, ws[0] / "large"]:
        run(root, "fsutil", "file", "queryextents", x, check=False)

    def mutate(w):
        with (w / "large").open("r+b") as f:
            f.write(w.name.encode())
        put(w / "config.json", w.name)
        (w / "font.ttf").rename(w / "file")
        (w / "img.png").unlink()
        with (w / "obj/x").open("r+b") as f:
            f.truncate(2)

    parallel(mutate, ws[:2])
    assert manifest(a) == manifest(ws[2]) == expected
    shutil.rmtree(a)
    for w in ws[:2]:
        with (w / "large").open("rb") as f:
            assert f.read(1) == w.name.encode()
    snap = root / "snapshot"
    clone(ws[2], snap)
    for x in snap.rglob("*"):
        if x.is_file():
            x.chmod(0o444)

    def restore(i):
        dst = root / f"restore{i}"
        clone(snap, dst)
        for x in dst.rglob("*"):
            if x.is_file():
                x.chmod(0o666)
        return dst

    copies = parallel(restore, range(3))
    for x in snap.rglob("*"):
        if x.is_file():
            x.chmod(0o666)
    shutil.rmtree(snap)
    for w in copies:
        assert manifest(w) == expected
        mutate(w)
    space("released")
    h = root / "links"
    put(h / "a", "hello" * 10000)
    os.link(h / "a", h / "b")
    clone(h, root / "bad", True)
    split(h, root / "ok")
    assert digest(h / "a") == digest(root / "ok/a") == digest(root / "ok/b")
    put(root / "ok/a", "changed")
    assert digest(h / "a") == digest(root / "ok/b")
    (h / "b").unlink()
    sentinel = root / "outside"
    put(sentinel / "value", "private")
    for kind in ["junction", "symlink", "external"]:
        x = h / "link"
        if kind == "junction":
            run(root, "cmd.exe", "/c", "mklink", "/J", x, sentinel)
        elif kind == "symlink":
            x.symlink_to(sentinel, target_is_directory=True)
        else:
            os.link(sentinel / "value", x)
        clone(h, root / kind, True)
        if kind == "junction":
            x.rmdir()
        else:
            x.unlink()
        assert (sentinel / "value").read_text() == "private"
    # 分文件复制期间发生一轮完整发布，制造从未存在过的组合。
    put(h / "a", "0")
    put(h / "b", "0")
    clone(h / "a", root / "old")
    put(h / "a", "1")
    put(h / "b", "1")
    clone(h / "b", root / "new")
    log("mixed", pair=[(root / x).read_text() for x in ["old", "new"]])


def perf():
    a = root / "source"
    a.mkdir()
    seed = a / "0"
    seed.write_bytes(os.urandom(256 << 20))
    for i in range(1, 96):
        clone(seed, a / str(i))
    space("prepared")
    for i in range(3):
        b = root / str(i)
        t = clock()
        clone(a, b)
        dt = clock() - t
        t = clock()
        hashes = {digest(x) for x in a.iterdir()}
        assert len(hashes) == 1
        log("hash", bytes=96 * (256 << 20), seconds=clock() - t, derive=dt)
        shutil.rmtree(b)
    for rep in range(3):
        for mode in ["copy", "cow"]:
            paths = [root / f"{mode}{rep}_{j}" for j in range(4)]
            for x in paths:
                if mode == "copy":
                    with seed.open("rb") as f, x.open("xb") as g:
                        shutil.copyfileobj(f, g, 1 << 20)
                else:
                    clone(seed, x)

            def bench(op, fn, mode=mode, rep=rep):
                t = clock()
                fn()
                log("io", op=op, mode=mode, rep=rep, seconds=clock() - t)

            rng = random.Random(7)
            offsets = [rng.randrange(65536) * 4096 for _ in range(4096)]

            def write(x, full=False, offsets=offsets):
                with x.open("r+b", buffering=0) as f:
                    if full:
                        buf = b"y" * (1 << 20)
                        for _ in range(256):
                            f.write(buf)
                    else:
                        for off in offsets:
                            f.seek(off)
                            f.write(b"x" * 4096)
                    os.fsync(f.fileno())

            with paths[0].open("rb", buffering=0) as f:
                bench(
                    "sequential",
                    lambda: sum(map(len, iter(lambda: f.read(1 << 20), b""))),
                )
                bench(
                    "random",
                    lambda offsets=offsets: sum(
                        len(f.read(4096)) for off in offsets if f.seek(off) >= 0
                    ),
                )
            for op in ["first", "again"]:
                bench(op, lambda paths=paths: write(paths[0]))
            bench("full", lambda paths=paths: write(paths[0], True))
            bench("parallel", lambda paths=paths: parallel(write, paths))
            for x in paths:
                x.unlink()
    shutil.rmtree(a)
    space("final")


{"files": files, "perf": perf}[sys.argv[1]]()
log("passed")
