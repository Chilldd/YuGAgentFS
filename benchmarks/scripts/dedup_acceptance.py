"""Windows ReFS 整文件验收。仅操作临时管理根，卷描述文件只读复制。"""

import ctypes as ct
import hashlib
import json
import os
import random
import shutil
import socket
import sqlite3
import subprocess as sp
import tempfile
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
CLI = ROOT / "target/release/yugfs.exe"
DESC = Path(os.environ["YUGFS_PHASE1A_VOLUME_DESC"])
HOST = Path(json.loads(DESC.read_text())["root"])
VOL = HOST / "yugfs.volume"
OUT = Path(os.getenv("YUGFS_ACCEPTANCE_OUT", ROOT / "target/whole-file"))
OUT.mkdir(exist_ok=True, parents=True)
G = 1 << 30
clock = time.perf_counter


def capacity():
    high = ct.c_ulong()
    low = ct.windll.kernel32.GetCompressedFileSizeW(
        str(HOST / "storage.vhdx"), ct.byref(high)
    )
    if low == -1:
        raise ct.WinError()
    return [shutil.disk_usage(p).free for p in (VOL, HOST)] + [
        (high.value << 32) + (low & 0xFFFFFFFF)
    ]


def guard():
    v, h, image = capacity()
    if min(v, h) < 30 * G or max(start[0] - v, start[1] - h, image - start[2]) > 8 * G:
        raise RuntimeError("达到实验容量限制")
    return [v, h, image]


def call(args, cwd, env):
    guard()
    t = clock()
    if args[0] == CLI:
        with sp.Popen(args, cwd=cwd, env=env, stdout=sp.PIPE, stderr=sp.PIPE) as child:
            try:
                stdout, stderr = child.communicate(timeout=240)
            except sp.TimeoutExpired:
                child.kill()
                child.wait()
                raise
            counters = (ct.c_size_t * 10)()
            if not ct.windll.psapi.GetProcessMemoryInfo(
                ct.c_void_p(int(child._handle)), ct.byref(counters), ct.sizeof(counters)
            ):
                raise ct.WinError()
            call.peak = counters[1]
            p = sp.CompletedProcess(args, child.returncode, stdout, stderr)
    else:
        p = sp.run(
            args, check=False, cwd=cwd, env=env, capture_output=True, timeout=240
        )
    if p.returncode:
        raise RuntimeError(
            str(args[:3]), (p.stdout + p.stderr).decode(errors="replace")[-1400:]
        )
    return p.stdout, round((clock() - t) * 1000, 3)


def run(*args, preview=False):
    if preview:
        run(*args, "--dry-run")
    raw, ms = call([CLI, *args, "--json"], src, env)
    obj = json.loads(raw)
    assert obj["success"]
    return obj["data"], ms


def create(mode, name):
    if mode == "A":
        t = clock()
        path = base / name
        shutil.copytree(src, path, copy_function=shutil.copyfile)
        return path, round((clock() - t) * 1000, 3)
    args = ["workspace", "create", "--current", "--name", name]
    run(*args, "--dry-run")
    d, ms = run(*args)
    assert d["clonedBytes"] > 0, d.keys()
    path = Path(d["path"])
    assert path.is_relative_to(base)
    return path, ms


def manifest(paths):
    files = {}
    for i, p in enumerate(paths):
        for f in p.rglob("*"):
            if f.is_file():
                with f.open("rb") as h:
                    files[i, str(f.relative_to(p))] = (
                        f.stat().st_ino,
                        hashlib.file_digest(h, "sha256").hexdigest(),
                    )
    return files


def dedup(paths, write=False, hybrid=False):
    args = ["dedup"]
    if hybrid:
        args.extend(["--mode", "hybrid-64k"])
    for path in paths:
        args.extend(["--workspace", path])
    d, ms = run(*args, *(["--execute", "--offline"] if write else ["--dry-run"]))
    s = d["summary"]
    e = d.get("execution", {})
    sizes = sorted(len(f["mappings"]) for f in d["files"])
    assert not any("索引不可用" in w for w in d["warnings"]), d["warnings"]
    row = {
        "ms": ms,
        "peakWorkingSet": call.peak,
        "complete": s["complete"],
        "read": s["hashReadBytes"],
        "union": s["mappedPhysicalUnionBytes"],
        "files": s["scannedFiles"],
        "hardlinks": s["hardlinkAliasGroups"],
        "planned": s["plannedCloneBytes"],
        "shared": e.get("newlySharedBytes", 0),
        "verified": e.get("verificationReadBytes", 0),
        "skipped": len(e.get("skipped", [])),
        "extents": sum(len(f["mappings"]) for f in d["files"]),
        "extentP50P95Max": [
            sizes[(len(sizes) - 1) * p // 100] for p in (50, 95, 100)
        ] if sizes else [],
        "index": sum(p.stat().st_size for p in (home / "dedup").glob("*.sqlite")),
    }
    if hybrid:
        h = d["hybrid"]
        row.update(
            blockRead=h["hashReadBytes"],
            blocks=h["matchedBlocks"],
            calls=h["plannedCalls"],
            additional=h["additionalBytes"],
            extentLimitSkips=h["extentLimitSkips"],
            continuous=[r.get("continuousExtents") for r in h["ranges"]],
            predictions=[
                [r["predictedExtents"], r["actualExtents"]] for r in h["ranges"]
            ],
        )
    return row


def execute(paths, hybrid=False):
    before = manifest(paths)
    cold = dedup(paths, hybrid=hybrid)
    warm = dedup(paths, hybrid=hybrid)
    assert warm["read"] == 0 and warm["planned"] == cold["planned"]
    applied = dedup(paths, True, hybrid)
    again = dedup(paths, True, hybrid)
    report = {"cold": cold, "warm": warm, "applied": applied, "again": again}
    if task == "nsh":
        # 大项目失败时保留阶段数据，避免把未通过断言的轮次并入验收结果。
        (OUT / f"nsh-{group}-scan.json").write_text(json.dumps(report))
    assert before == manifest(paths)
    assert all(row["complete"] for row in report.values())
    if hybrid:
        assert cold["additional"] == warm["additional"] == applied["additional"]
        assert applied["shared"] == cold["planned"] + cold["additional"]
        assert not again["additional"] and not applied["skipped"]
    assert not again["shared"] and not again["planned"], again
    return report


def io(path):
    result = {}
    with path.open("r+b", buffering=0) as f:
        for key in ["seqRead", "randomRead", "firstWrite", "seqWrite", "randomWrite"]:
            order = list(range(256))
            if key.startswith("random"):
                random.Random(17).shuffle(order)
            if key == "firstWrite":
                order = [0]
            t = clock()
            for n in order:
                f.seek(n * 4096)
                if key.endswith("Read"):
                    assert len(f.read(4096)) == 4096
                else:
                    f.write(bytes([n]) * 4096)
            result[key] = round((clock() - t) * 1000, 4)
    return result


def plain(mode, n, peer=None):
    a, ms = create(mode, "w" + str(n))
    b = peer or create(mode, "peer" + str(n))[0]
    data = random.Random(109).randbytes(1 << 20)

    def build(p):
        (p / "artifact.bin").write_bytes(data)
        if task in ("abcd", "hybrid-long"):
            variant = bytearray(data)
            variant[7 * 65536] ^= 1 if p == a else 2
            (p / "variant.bin").write_bytes(variant)
        for i in range(8):
            (p / f"part{i}").write_bytes(data[i : i + 32768])

    t = clock()
    with ThreadPoolExecutor(2) as pool:
        list(pool.map(build, [a, b]))
    row = {
        "mode": mode,
        "round": n,
        "create": ms,
        "build": round((clock() - t) * 1000, 3),
    }
    for p in (a, b):
        for f in p.iterdir():
            with f.open("r+b") as h:
                os.fsync(h.fileno())
    if task == "stats":
        assert not (home / "dedup").exists()
    if mode in ("C", "D"):
        row.update(execute([a, b], mode == "D"))
        assert row["applied"]["shared"] >= len(data), row
        if mode == "D":
            assert row["applied"]["additional"] == 30 * 65536, row
    name = "variant.bin" if task in ("abcd", "hybrid-long") else "artifact.bin"
    peer_before = (b / name).read_bytes()
    row.update(io(a / name))
    assert (b / name).read_bytes() == peer_before
    assert (b / "artifact.bin").read_bytes() == data
    if mode in ("C", "D"):
        with (a / name).open("r+b") as f:
            os.fsync(f.fileno())
        row["incremental"] = dedup([a, b], hybrid=mode == "D")
    row["capacity"] = guard()
    return row


def record(row):
    with (OUT / (task + ".jsonl")).open("a", encoding="utf8") as f:
        print(json.dumps(row, separators=(",", ":")), file=f)
    print(task, row.get("round"), row.get("mode"), row.get("create"), flush=True)


def interrupt(paths):
    """观察到首个已提交的映射变化后终止隔离的执行进程，重新规划剩余范围。"""
    before = manifest(paths)
    initial = dedup(paths)
    args = [
        CLI,
        "dedup",
        "--workspace",
        paths[0],
        "--workspace",
        paths[1],
        "--execute",
        "--offline",
        "--json",
    ]
    with sp.Popen(
        args, cwd=src, env=env, stdout=sp.DEVNULL, stderr=sp.DEVNULL
    ) as child:
        try:
            deadline = clock() + 60
            while child.poll() is None and clock() < deadline:
                time.sleep(0.1)
                # 执行前会将目标索引状态置为 pending，成功校验后恢复 valid。
                from contextlib import closing

                for db in (home / "dedup").glob("*.sqlite"):
                    try:
                        with closing(
                            sqlite3.connect(
                                db.as_uri() + "?mode=ro", uri=True, timeout=0
                            )
                        ) as conn:
                            pending = conn.execute(
                                "SELECT count(*) FROM files WHERE status='pending'"
                            ).fetchone()[0]
                    except sqlite3.OperationalError:
                        continue
                    if pending:
                        time.sleep(0.35)
                        child.kill()
                        break
        finally:
            if child.poll() is None:
                child.kill()
            child.wait()
    assert before == manifest(paths)
    remaining = dedup(paths)
    assert 0 < remaining["planned"] < initial["planned"], remaining
    resumed = dedup(paths, True)
    again = dedup(paths, True)
    assert (
        resumed["shared"] == remaining["planned"]
        and again["planned"] == again["shared"] == 0
    )
    assert before == manifest(paths)
    record(
        {
            "mode": "interrupt",
            "initial": initial,
            "remaining": remaining,
            "resumed": resumed,
            "again": again,
        }
    )


def main():
    global home, base, src, env, start
    start = capacity()
    guard()
    with (
        tempfile.TemporaryDirectory(dir=HOST) as h,
        tempfile.TemporaryDirectory(dir=VOL) as v,
    ):
        home, base = Path(h), Path(v)
        shutil.copy(DESC, home)
        src = base / "src"
        src.mkdir()
        (src / "seed.bin").write_bytes(random.Random(42).randbytes(1 << 20))
        env = dict(os.environ, YUGFS_HOME=h, YUGFS_STATS="off")
        call(
            ["git", "clone", "-q", "--no-hardlinks", "--no-checkout", ROOT, "repo"],
            base,
            env,
        )
        run("init", "--repo", base / "repo", "--root", base / "mgmt", preview=True)
        if task == "stats":
            from contextlib import closing

            env["YUGFS_STATS"] = "on"
            assert not (home / "dedup").exists()
            row = plain("C", 0)
            with closing(
                sqlite3.connect(
                    (home / "stats/observability.sqlite3").as_uri() + "?mode=ro",
                    uri=True,
                )
            ) as db:
                events = db.execute(
                    "SELECT kind,scanned_files,cloned_bytes,data_complete FROM operation_events WHERE kind LIKE 'dedup.%' ORDER BY started_at_utc_ms"
                ).fetchall()
            record(
                dict(
                    mode="stats",
                    events=events,
                    **{k: v for k, v in row.items() if k != "mode"},
                )
            )
            assert (
                len(events) == 5
                and events[2][2] == row["applied"]["shared"]
                and events[3][2] == 0
            )
        elif task in ("scale", "interrupt"):
            paths = [create("C", name)[0] for name in ["left", "right"]]
            for i in range(512):
                data = random.Random(i).randbytes(16384)
                for p in paths:
                    with (p / str(i)).open("wb") as f:
                        f.write(data)
                        f.flush()
                        os.fsync(f.fileno())
            if task == "interrupt":
                return interrupt(paths)
            report = execute(paths)
            assert report["applied"]["shared"] == 512 * 16384
            record(dict(mode="scale", capacity=guard(), **report))
        elif task == "abcd":
            for n, order in enumerate(["ABCD", "BCDA", "CDAB", "DABC", "DCBA"]):
                for mode in order:
                    record(plain(mode, mode + str(n)))
        elif task == "hybrid-long":
            peer = create("D", "peer")[0]
            for n in range(100):
                record(plain("D", n, peer))
        elif task == "long":
            peer = create("C", "peer")[0]
            for n in range(100):
                record(plain("C", n, peer))
        elif task in ["base", "abc"]:
            for n in range(5):
                for mode in (
                    "B" if task == "base" else ["ABC", "BCA", "CAB", "CBA", "BAC"][n]
                ):
                    record(plain(mode, mode + str(n)))
        else:
            stacks(task)


def stacks(kind):
    rust = kind in ("cargo", "fork", "nsh", "sccache", "cacheable")
    official = sp.check_output(["rustup", "which", "cargo"], text=True).strip()
    cfg = dict(env)
    if rust:
        cargo = "cargo" if kind == "fork" else official
        cfg.update(CARGO_PROFILE_DEV_DEBUG="0", CARGO_BUILD_JOBS="4")
        if kind in ("sccache", "cacheable"):
            if kind == "cacheable":
                cfg["CARGO_INCREMENTAL"] = "0"
            with socket.socket() as sock:
                sock.bind(("127.0.0.1", 0))
                port = str(sock.getsockname()[1])
            cfg.update(
                RUSTC_WRAPPER="sccache",
                SCCACHE_DIR=str(home / "cache"),
                SCCACHE_SERVER_PORT=port,
            )
        if kind == "nsh":
            cargo = sp.check_output(
                [
                    "rustup",
                    "which",
                    "--toolchain",
                    "1.97.0-x86_64-pc-windows-msvc",
                    "cargo",
                ],
                text=True,
            ).strip()
            cfg["RUSTC"] = str(Path(cargo).with_name("rustc.exe"))
            for rel in ["native/core", "ext/yug-git-native"]:
                shutil.copytree(
                    ROOT.parent / "yug-git" / rel,
                    src / rel,
                    ignore=shutil.ignore_patterns("target"),
                )
            dep = 'yug-git-native={path="ext/yug-git-native"}'
        else:
            dep = 'helper={path="helper"}'
            (src / "helper").mkdir()
            (src / "helper/Cargo.toml").write_text(
                '[package]\nname="helper"\nversion="0.1.0"\nedition="2021"\n[lib]\npath="lib.rs"'
            )
            (src / "helper/lib.rs").write_text("pub fn value()->usize{11}")
        (src / "Cargo.toml").write_text(
            '[package]\nname="probe"\nversion="0.1.0"\nedition="2024"\n[dependencies]\n'
            + dep
        )
        (src / "src").mkdir()
        code = "src/main.rs"
        template = 'fn main(){println!("VALUE");}'
        cmd = [cargo, "build", "--offline", "--message-format=json"]
        launch = ["target/debug/probe.exe"]
    elif kind == "dotnet":
        (src / "probe.csproj").write_text(
            '<Project Sdk="Microsoft.NET.Sdk"><PropertyGroup><OutputType>Exe</OutputType><TargetFramework>net11.0</TargetFramework></PropertyGroup></Project>'
        )
        code = "Program.cs"
        template = 'System.Console.WriteLine("VALUE");'
        cmd = [
            "dotnet",
            "build",
            "--nologo",
            "-v",
            "q",
            "--disable-build-servers",
            "-p:NuGetAudit=false",
        ]
        launch = ["dotnet", "bin/Debug/net11.0/probe.dll"]
    else:
        (src / "package.json").write_text(
            json.dumps(
                {
                    "name": "probe",
                    "version": "1.0.0",
                    "scripts": {"build": "node build.js"},
                    "dependencies": {"helper": "file:helper"},
                }
            )
        )
        (src / "helper").mkdir()
        (src / "helper/package.json").write_text('{"name":"helper","version":"1.0.0"}')
        (src / "helper/index.js").write_text("module.exports=1;\n" + " " * 12000)
        (src / "build.js").write_text(
            'require("fs").copyFileSync("input.js","output.js")'
        )
        code = "input.js"
        template = 'console.log("VALUE"+require("helper"));'
        cmd = [kind + ".cmd", "run", "build"]
        launch = ["node", "output.js"]
    (src / code).write_text(template.replace("VALUE", "one"))
    created = [create(group, name) for name in ("left", "right")]
    paths = [p for p, _ in created]
    if not rust and kind != "dotnet":
        for p in paths:
            call(
                [
                    kind + ".cmd",
                    "install",
                    "--offline",
                    "--ignore-scripts",
                    *(["--no-audit", "--no-fund"] if kind == "npm" else []),
                ],
                p,
                cfg,
            )

    def build(p):
        out, ms = call(cmd, p, cfg)
        rows = (
            [json.loads(l) for l in out.splitlines() if l.startswith(b"{")]
            if rust
            else []
        )
        units = [r["fresh"] for r in rows if r.get("reason") == "compiler-artifact"]
        result = call([p / launch[0]] if rust else launch, p, cfg)[0].strip().decode()
        return {
            "ms": ms,
            "fresh": sum(units),
            "compiled": len(units) - sum(units),
            "result": result,
        }

    def pair():
        guard()
        with ThreadPoolExecutor(2) as pool:
            return list(pool.map(build, paths))

    first = [build(p) for p in paths] if kind == "cacheable" else pair()
    pair_bytes = sum(
        f.stat().st_size for p in paths for f in p.rglob("*") if f.is_file()
    )
    warm = pair()
    for p in paths:
        for f in p.rglob("*"):
            if f.is_file() and not f.stat().st_file_attributes & 1:
                with f.open("r+b") as h:
                    os.fsync(h.fileno())
    report = execute(paths, group == "D") if group in ("C", "D") else {}
    after = pair()
    assert [v["result"] for v in first] == [v["result"] for v in after]
    (paths[0] / code).write_text(template.replace("VALUE", "two"))
    edited = pair()
    assert edited[0]["result"].startswith("two") and edited[1]["result"].startswith(
        "one"
    )
    if kind in ("sccache", "cacheable"):
        if kind == "cacheable":
            call([cargo, "clean", "-p", "helper", "--offline"], paths[0], cfg)
            report["rebuild"] = build(paths[0])
            assert report["rebuild"]["result"] == edited[0]["result"]
        stats = json.loads(
            call(["sccache", "--show-stats", "--stats-format", "json"], src, cfg)[0]
        )["stats"]
        report["cache"] = {
            k: stats.get(k) for k in ("cache_hits", "cache_misses", "compile_requests")
        }
        call(["sccache", "--stop-server"], src, cfg)
    record(
        dict(
            mode=kind,
            group=group,
            create=[ms for _, ms in created],
            pairBytes=pair_bytes,
            first=first,
            warmBuild=warm,
            after=after,
            edited=edited,
            capacity=guard(),
            **report,
        )
    )


if __name__ == "__main__":
    import argparse

    parser = argparse.ArgumentParser()
    parser.add_argument(
        "task",
        choices=[
            "abcd",
            "hybrid-long",
            "stats",
            "abc",
            "base",
            "long",
            "scale",
            "interrupt",
            "cargo",
            "fork",
            "sccache",
            "dotnet",
            "nsh",
            "npm",
            "pnpm",
            "cacheable",
        ],
    )
    parser.add_argument("--group", choices=list("ABCD"), default="C")
    args = parser.parse_args()
    task, group = args.task, args.group
    if not __debug__:
        parser.error("验证脚本必须启用断言")
    main()
