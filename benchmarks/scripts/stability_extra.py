"""Windows 本机补充稳定性与性能实验：
1. huacnlee/cargo 单独运行（native worktree）vs 叠加 YuGFS（default lightweight）交错对照（n=1, 3，各 3 轮）。
2. 官方 Cargo 大规模并发对照（n=5, 10，各 3 轮交错），带 Win32 Job Object CPU/内存/磁盘 IO 采样。
参数依次为：已挂载受管工作卷目录、源 YuG-Git 仓库路径、新建结果输出目录。
"""
from pathlib import Path
import concurrent.futures as cf
import ctypes
import ctypes.wintypes as w
import json
import shutil
import subprocess
import sys
import tempfile
import time

k32 = ctypes.windll.kernel32
k32.CreateJobObjectW.restype = w.HANDLE


class IO_COUNTERS(ctypes.Structure):
    _fields_ = [
        (n, ctypes.c_ulonglong)
        for n in (
            "ReadOperationCount",
            "WriteOperationCount",
            "OtherOperationCount",
            "ReadTransferCount",
            "WriteTransferCount",
            "OtherTransferCount",
        )
    ]


class BASIC_ACCOUNTING(ctypes.Structure):
    _fields_ = [
        ("TotalUserTime", ctypes.c_longlong),
        ("TotalKernelTime", ctypes.c_longlong),
        ("ThisPeriodTotalUserTime", ctypes.c_longlong),
        ("ThisPeriodTotalKernelTime", ctypes.c_longlong),
        ("TotalPageFaultCount", w.DWORD),
        ("TotalProcesses", w.DWORD),
        ("ActiveProcesses", w.DWORD),
        ("TotalTerminatedProcesses", w.DWORD),
    ]


class BASIC_AND_IO(ctypes.Structure):
    _fields_ = [("BasicInfo", BASIC_ACCOUNTING), ("IoInfo", IO_COUNTERS)]


class BASIC_LIMIT(ctypes.Structure):
    _fields_ = [
        ("PerProcessUserTimeLimit", ctypes.c_longlong),
        ("PerJobUserTimeLimit", ctypes.c_longlong),
        ("LimitFlags", w.DWORD),
        ("MinimumWorkingSetSize", ctypes.c_size_t),
        ("MaximumWorkingSetSize", ctypes.c_size_t),
        ("ActiveProcessLimit", w.DWORD),
        ("Affinity", ctypes.c_size_t),
        ("PriorityClass", w.DWORD),
        ("SchedulingClass", w.DWORD),
    ]


class EXT_LIMIT(ctypes.Structure):
    _fields_ = [
        ("BasicLimitInformation", BASIC_LIMIT),
        ("IoInfo", IO_COUNTERS),
        ("ProcessMemoryLimit", ctypes.c_size_t),
        ("JobMemoryLimit", ctypes.c_size_t),
        ("PeakProcessMemoryUsed", ctypes.c_size_t),
        ("PeakJobMemoryUsed", ctypes.c_size_t),
    ]


mount, original, out = map(lambda p: Path(p).absolute(), sys.argv[1:])
out.mkdir(exist_ok=False)
exe = Path(__file__).resolve().parents[2] / "target/release/yugfs.exe"
clock = time.perf_counter


def run(p, *args, timeout=360):
    r = subprocess.run(args, cwd=p, capture_output=True, timeout=timeout)
    with (out / "commands.jsonl").open("a", encoding="utf8") as f:
        print(json.dumps([str(p), list(map(str, args)), r.returncode]), file=f)
    if r.returncode:
        raise RuntimeError((r.stdout + r.stderr).decode("utf8", "replace")[-1500:])
    return r.stdout


def run_batch_measured(work_items, cmd_args, timeout=360):
    """在同一个 Win32 Job Object 内并发执行构建命令，采集总 CPU、峰值内存与磁盘读写字节。"""
    job = k32.CreateJobObjectW(None, None)
    assert job, "CreateJobObjectW failed"
    t0 = clock()
    try:
        def launch(cwd):
            p = subprocess.Popen(
                cmd_args,
                cwd=cwd,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
            )
            k32.AssignProcessToJobObject(job, int(p._handle))
            so, se = p.communicate(timeout=timeout)
            with (out / "commands.jsonl").open("a", encoding="utf8") as f:
                print(json.dumps([str(cwd), list(map(str, cmd_args)), p.returncode]), file=f)
            if p.returncode:
                raise RuntimeError((so + se).decode("utf8", "replace")[-1500:])

        with cf.ThreadPoolExecutor(max_workers=len(work_items)) as pool:
            list(pool.map(launch, work_items))
        elapsed = clock() - t0
        bio = BASIC_AND_IO()
        ext = EXT_LIMIT()
        ok1 = k32.QueryInformationJobObject(job, 8, ctypes.byref(bio), ctypes.sizeof(bio), None)
        ok2 = k32.QueryInformationJobObject(job, 9, ctypes.byref(ext), ctypes.sizeof(ext), None)
        metrics = {
            "wall_s": elapsed,
            "cpu_user_s": (bio.BasicInfo.TotalUserTime / 1e7) if ok1 else None,
            "cpu_kernel_s": (bio.BasicInfo.TotalKernelTime / 1e7) if ok1 else None,
            "peak_mem_mb": (ext.PeakJobMemoryUsed / 1048576.0) if ok2 else None,
            "io_read_mb": (bio.IoInfo.ReadTransferCount / 1048576.0) if ok1 else None,
            "io_write_mb": (bio.IoInfo.WriteTransferCount / 1048576.0) if ok1 else None,
        }
        return metrics
    finally:
        k32.CloseHandle(job)


def cli(*args):
    return json.loads(run(exe.parent, exe, *args, "--json"))["data"]


def space():
    (v,) = [
        v
        for v in cli("volume", "list")["volumes"]
        if v["mounted"] and v["managed"] and Path(v["mounts"][0]).samefile(mount)
    ]
    free = v["capabilities"]["freeBytes"]
    if min(free, v["hostFreeBytes"]) < 25 * 2**30 or v["capabilities"]["fileSystem"] != "ReFS":
        raise RuntimeError("卷或宿主空间不足")
    return [free, v["hostAllocatedBytes"]]


initial = space()
with tempfile.TemporaryDirectory(dir=mount, prefix="verify-extra-") as td:
    root = Path(td)
    repo = root / "repo"
    run(root, "git", "clone", "--no-local", "--no-tags", original, repo)

    def git(p, *args):
        return run(p, "git", "-c", "core.hooksPath=NUL", *args)

    head = git(repo, "rev-parse", "HEAD")
    official_cargo = ["rustup", "run", "1.97.0-x86_64-pc-windows-msvc", "cargo"]
    huacnlee_cargo = [shutil.which("cargo")]
    build_args = ["build", "-j", "2", "--locked", "--offline", "--manifest-path", "native/core/Cargo.toml"]
    cache = Path("native/core/target")

    # 预热源仓官方 Cargo 构建产物（供 inherit/copy 复用）
    run(repo, *official_cargo, *build_args)
    assert (repo / cache).is_dir()

    (out / "env.json").write_text(
        json.dumps(
            {
                "head": head.decode().strip(),
                "official_version": run(repo, *official_cargo, "-V").decode().strip(),
                "huacnlee_path": huacnlee_cargo[0],
                "huacnlee_version": run(repo, *huacnlee_cargo, "-V").decode().strip(),
                "initial_space": initial,
            },
            indent=2,
        ),
        encoding="utf8",
    )

    def run_suite(suite_name, cargo_cmd, ns, modes, trials):
        for n in ns:
            for trial in range(trials):
                order = modes[trial % len(modes) :] + modes[: trial % len(modes)]
                for mode in order:
                    start = space()
                    if initial[0] - start[0] > 12 * 2**30:
                        raise RuntimeError("超过实验容量预算 12 GiB")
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
                            flags = (
                                ["--inherit", cache.as_posix(), "--hardlink", "preserve"]
                                if mode == "inherit"
                                else []
                            )
                            report = cli("workspace", "create", "--repo", repo, "--path", w, *flags)
                            rows.append((w, report))
                    creation = clock() - t

                    for w, _ in rows:
                        assert git(w, "rev-parse", "HEAD") == head and not git(w, "status", "--porcelain")

                    phases = []
                    for phase in range(3):
                        if phase == 2:
                            for w, _ in rows:
                                with (w / "native/core/src/lib.rs").open("ab") as f:
                                    f.write(b"\n// incremental\n")
                        m = run_batch_measured([w for w, _ in rows], cargo_cmd + build_args)
                        phases.append(m)

                    end = space()
                    t = clock()
                    for w, rep in rows:
                        assert w.parent == root and not w.is_junction()
                        if rep:
                            cli("workspace", "remove", rep["workspaceId"], "--repo", repo, "--force")
                        else:
                            git(repo, "worktree", "remove", "--force", w)
                        assert not w.exists()
                    remove_s = clock() - t
                    after = space()

                    rec = dict(
                        suite=suite_name,
                        n=n,
                        mode=mode,
                        trial=trial,
                        create=creation,
                        phases=phases,
                        remove=remove_s,
                        start=start,
                        end=end,
                        after=after,
                        counts=[r["stats"]["counts"] for _, r in rows if r],
                    )
                    with (out / "rows.jsonl").open("a", encoding="utf8") as f:
                        print(json.dumps(rec), file=f)
                    print(
                        suite_name,
                        n,
                        trial,
                        mode,
                        round(creation, 2),
                        [round(p["wall_s"], 2) for p in phases],
                        round(phases[0]["peak_mem_mb"] or 0, 1),
                        flush=True,
                    )

    # 1. huacnlee/cargo 透明共存交错对照（不触碰全局缓存）
    run_suite("huacnlee", huacnlee_cargo, [1, 3], ["native", "default"], 3)
    # 2. 官方 Cargo 规模扩展对照（n=5, 10，每档 3 轮交错）
    run_suite("scale", official_cargo, [5, 10], ["native", "default", "inherit", "copy"], 3)
