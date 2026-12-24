"""仅供本机受控实验使用。无参数只编译，run 会创建并格式化全新的测试 VHDX。"""
import os
import shutil
import subprocess
import sys
import tempfile
import time
import tomllib
import uuid
from pathlib import Path

here = Path(__file__).resolve().parent
results = here.parents[1] / "results"
if not __debug__ or sys.argv[1:] not in ([], ["run"]):
    raise SystemExit("python -X utf8 -B run.py [run]")

with tempfile.TemporaryDirectory(dir=results) as tmp:
    build = Path(tmp)
    old = Path.home() / ".cargo"
    home = build / "cargo"
    home.mkdir()
    (home / "config.toml").write_text(
        '[source.crates-io]\nreplace-with="ustc"\n[source.ustc]\n'
        'registry="sparse+https://mirrors.ustc.edu.cn/crates.io-index/"\n')
    packages = tomllib.loads((here / "Cargo.lock").read_text())["package"]
    for kind in ["index", "cache"]:
        src = next((old / "registry" / kind).glob("mirrors.ustc*"))
        for pkg in packages:
            if "source" not in pkg:
                continue
            pattern = pkg["name"] if kind == "index" else f"{pkg['name']}-{pkg['version']}.crate"
            p = next(p for p in src.rglob(pattern) if p.is_file())
            t = home / p.relative_to(old)
            t.parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(p, t)
        if kind == "index":
            shutil.copyfile(src / "config.json", home / src.relative_to(old) / "config.json")
    cargo = Path(subprocess.check_output(["rustup", "which", "cargo"], text=True).strip())
    os.environ.update(CARGO_HOME=str(home), CARGO_TARGET_DIR=str(build / "target"),
                      RUSTC=str(cargo.with_name("rustc.exe")), RUSTC_WRAPPER="", RUSTC_WORKSPACE_WRAPPER="")
    subprocess.run([cargo, "build", "--frozen"], cwd=here, check=True)
    if sys.argv[1:] == ["run"]:
        assert shutil.disk_usage(results).free > 64 << 30
        out = results / ("volume-" + time.strftime("%H%M%S") + "-" + uuid.uuid4().hex[:6])
        out.mkdir()
        print(out, flush=True)
        exe = build / "target/debug/volume-lab.exe"
        shutil.copyfile(here / "main.rs", out / "source.rs")
        with (out / "native.log").open("wb") as f:
            for args in ([], ["resume"]):
                code = subprocess.call([exe, *args], cwd=out, stdout=f, stderr=subprocess.STDOUT)
                if code:
                    raise SystemExit(f"exit={code}, check {out} for attached image and log")
        log = (out / "native.log").read_bytes()
        print(log.decode("utf8"))
        assert log.count(b"flush lock dismount unmount detach OK") == 4
        assert log.count(b"reattached content OK") == 3
        (out / "mount").rmdir()
        (out / "test.vhdx").unlink()
