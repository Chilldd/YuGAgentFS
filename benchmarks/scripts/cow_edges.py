"""补测稀疏、属性、并发写入及小文件复制成本。"""

import json
import os
import shutil
from threading import Event, Thread

from cow_lab import clone, digest, log, put, root, run

s = root / "sparse"
s.touch()
run(root, "fsutil", "sparse", "setflag", s)
with s.open("r+b") as f:
    f.seek(64 << 20)
    f.write(b"abc" * 2049)


def flags(x):
    log("attr", path=x, attributes=x.stat().st_file_attributes)
    run(root, "fsutil", "sparse", "queryflag", x)
    run(root, "fsutil", "file", "queryextents", x)


flags(s)
assert s.stat().st_file_attributes & 512
d = root / "dest"
clone(s, d)
flags(d)
assert digest(s) == digest(d)
x = root / "attr"
put(x, "a" * 9000)
run(root, "attrib", "+R", "+H", x)
y = root / "attr2"
clone(x, y)
log(
    "attrs", source=x.stat().st_file_attributes, destination=y.stat().st_file_attributes
)
for z in [x, y]:
    run(root, "attrib", "-R", "-H", z)
busy = root / "busy"
ready = Event()
stop = Event()


def writer():
    with busy.open("wb") as f:
        f.write(bytes(1 << 20))
        f.flush()
        ready.set()
        while not stop.wait(0.001):
            f.seek(0)
            f.write(os.urandom(4096))
            f.flush()


thread = Thread(target=writer)
thread.start()
assert ready.wait(5)
try:
    for flag in [("--dry-run",), ()]:
        r = json.loads(
            run(
                root, "yugfs", "clone", busy, root / "out", *flag, "--json", check=False
            )
        )
        log("live", success=r["success"], error=r["error"])
        if not r["success"]:
            break
finally:
    stop.set()
    thread.join()
tiny = root / "tiny"
for i in range(3000):
    put(tiny / str(i), "t" * 93)
for i in range(3):
    for mode in ["copy", "auto"]:
        dst = root / f"{mode}{i}"
        for flag in [("--dry-run",), ()]:
            r = json.loads(
                run(root, "yugfs", "clone", tiny, dst, "--mode", mode, *flag, "--json")
            )
            assert r["success"]
        log(
            "tiny",
            mode=mode,
            **{k: r["data"][k] for k in ["scanMs", "totalMs", "transferMs", "actual"]},
        )
        shutil.rmtree(dst)
log("passed")
