"""本机独立动态镜像实验。python -B trim_lab.py normal|sparse|passive"""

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

if not __debug__ or sys.argv[1:] not in (["normal"], ["sparse"], ["passive"]):
    raise SystemExit("指定 normal、sparse 或 passive，必须启用断言")
mode = sys.argv[1]
tag = "reclaim-" + mode + "-" + uuid.uuid4().hex[:8]
out = Path(__file__).resolve().parents[1] / "results" / tag
out.mkdir()
print(out, flush=True)
base = Path("D:/") / tag
assert shutil.disk_usage("D:/").free > 20 * 2**30
base.mkdir()
os.environ["YUGFS_HOME"] = str(base / "registry")
host = base / "host"
host.mkdir()
image = host / "storage.vhdx"
mount = host / "yugfs.volume"
clock = time.perf_counter


def log(event, **fields):
    with (out / "events.jsonl").open("a", encoding="utf8") as f:
        print(
            json.dumps(
                dict(event=event, time=time.time(), **fields),
                ensure_ascii=False,
                default=str,
            ),
            file=f,
        )


def run(*args, cwd=base, check=True):
    start = clock()
    result = subprocess.run(args, cwd=cwd, capture_output=True, check=False)
    s = result.stdout.decode(
        "oem" if args[0] in ("fsutil", "diskpart", "pwsh.exe") else "utf8",
        errors="replace",
    )
    log(
        "cmd",
        args=args,
        code=result.returncode,
        output=s,
        stderr=result.stderr.decode(errors="replace"),
        seconds=clock() - start,
    )
    if check and result.returncode:
        raise RuntimeError(s[-800:], result.stderr.decode(errors="replace")[-500:])
    return s


def ps(command):
    return run(
        "pwsh.exe", "-NoProfile", "-Command", "$ErrorActionPreference='Stop';" + command
    )


def cli(*args, cwd=base):
    r = json.loads(run("yugfs", *args, "--json", cwd=cwd))
    assert r["success"], r
    return r["data"]


handle = ct.c_void_p()


def attach_sparse():
    # SDK virtdisk.h 的 OPEN_VIRTUAL_DISK_FLAG_SUPPORT_SPARSE_FILES_ANY_FS
    typ = ct.create_string_buffer(
        (3).to_bytes(4, "little")
        + uuid.UUID("ec984aec-a0f9-47e9-901f-71415a66345b").bytes_le
    )
    params = (ct.c_uint * 2)(1, 0)
    rc = ct.windll.virtdisk.OpenVirtualDisk(
        typ, str(image), 0x3F0000, 0x400, params, ct.byref(handle)
    )
    log("openSparse", code=rc)
    if rc:
        raise ct.WinError(rc)
    rc = ct.windll.virtdisk.AttachVirtualDisk(handle, None, 2, 0, None, None)
    log("attachSparse", code=rc)
    if rc:
        raise ct.WinError(rc)
    time.sleep(2)
    assert os.path.samefile(mount, vol)


def detach():
    if handle.value:
        ct.windll.kernel32.CloseHandle(handle)
        handle.value = None
        time.sleep(2)
        return
    assert image.parent == host and image.is_file() and not image.is_symlink()
    ps(
        f"$i=Get-DiskImage -ImagePath '{image}'; if($i.Attached){{Dismount-DiskImage -ImagePath '{image}'}}; if((Get-DiskImage -ImagePath '{image}').Attached){{throw 'attached'}}"
    )


def allocated():
    hi = ct.c_ulong()
    n = ct.windll.kernel32.GetCompressedFileSizeW(str(image), ct.byref(hi))
    if n == -1:
        raise ct.WinError()
    return hi.value * 2**32 + (n & 0xFFFFFFFF)


def sample(stage):
    assert os.path.samefile(mount, vol)
    c = {"volumeUsedBytes": 52 * 2**30 - shutil.disk_usage(mount).free}
    row = {
        "stage": stage,
        "allocated": allocated(),
        "length": image.stat().st_size,
        "used": c["volumeUsedBytes"],
        "free": shutil.disk_usage("D:/").free,
        "attr": image.stat().st_file_attributes,
    }
    log("sample", **row)
    print(stage, row["allocated"] // 2**20, row["used"] // 2**20, flush=True)
    assert row["allocated"] < 5 * 2**30 and row["free"] > 12 * 2**30


def digest(p):
    with p.open("rb") as f:
        return hashlib.file_digest(f, "sha256").hexdigest()


def write(path, count):
    with path.open("xb") as f:
        data = os.urandom(1 << 20)
        for _ in range(count):
            f.write(data)
        f.flush()
        os.fsync(f.fileno())


def trim(label):
    # 并发小文件写、落盘和读回，记录进程观察到的整个维护窗口。
    stop = threading.Event()
    io = []

    def probe():
        with (mount / "probe").open("w+b", buffering=0) as f:
            while not stop.is_set():
                t = clock()
                data = os.urandom(4096)
                f.seek(0)
                f.write(data)
                os.fsync(f.fileno())
                f.seek(0)
                io.append(
                    [
                        t,
                        (clock() - t) * 1000,
                        f.read(4096) == data,
                        shutil.disk_usage(mount).free,
                    ]
                )
                stop.wait(0.01)

    th = threading.Thread(target=probe)
    th.start()
    time.sleep(1)
    start = clock()
    try:
        ps(
            f"$v=Get-Volume -Path '{vol}'; if($v.FileSystem -ne 'ReFS' -or $v.Size -gt 52GB){{throw 'identity'}}; Optimize-Volume -InputObject $v -ReTrim -Verbose"
        )
    finally:
        end = clock()
        stop.set()
        th.join()
        log("io", label=label, start=start, end=end, rows=io)
    assert io and all(x[2] for x in io) and end - io[-1][0] < 0.5


def experiment():
    global vol
    cli("volume", "create", host, "--size", "52GiB")
    c = cli("doctor", cwd=mount)["currentCapacity"]
    vol = c["volumeGuid"]
    assert (
        vol
        and vol.lower()
        != r"\\?\volume{5d918bd8-d422-42d3-b6d4-0c6f42a68161}".lower() + "\\"
        and c["virtualBytes"] == 52 * 2**30
    )
    sample("new")
    if mode != "normal":
        detach()
        run("fsutil", "sparse", "setflag", image)
        run("fsutil", "sparse", "queryflag", image)
        attach_sparse()
        sample("remounted")
        assert image.stat().st_file_attributes & 512
    run("fsutil", "fsinfo", "sectorinfo", vol)
    seed = mount / "seed"
    copy = mount / "clone"
    write(seed, 64)
    if mode == "normal":
        for flags in [("--dry-run",), ()]:
            cli("clone", seed, copy, *flags, cwd=mount)
    else:
        with seed.open("rb") as src, copy.open("xb") as dst:
            dst.truncate(64 << 20)
            request = (ct.c_longlong * 4)(
                msvcrt.get_osfhandle(src.fileno()), 0, 0, 64 << 20
            )
            if not ct.windll.kernel32.DeviceIoControl(
                ct.c_void_p(msvcrt.get_osfhandle(dst.fileno())),
                0x98344,
                request,
                32,
                None,
                0,
                ct.byref(ct.c_ulong()),
                None,
            ):
                raise ct.WinError()
            log("duplicateExtents", size=64 << 20)
    expected = digest(seed)
    assert digest(copy) == expected
    with copy.open("r+b") as f:
        f.write(b"test")
    other = digest(copy)
    assert other != expected
    log("hashes", source=expected, derived=other)
    for i in range(3):
        sample(f"{i}-before")
        tmp = mount / "discard"
        write(tmp, 768)
        sample(f"{i}-written")
        tmp.unlink()
        time.sleep(6)
        sample(f"{i}-deleted")
        if mode == "passive":
            for elapsed, delay in [(10, 4), (20, 10), (30, 10)]:
                time.sleep(delay)
                sample(f"{i}-passive{elapsed}")
            if i == 2:
                trim(i)
        else:
            trim(i)
        if mode != "passive" or i == 2:
            sample(f"{i}-trim")
        time.sleep(10)
        sample(f"{i}-settled")
        assert digest(seed) == expected and digest(copy) == other
    detach()
    if mode != "normal":
        attach_sparse()
        assert digest(seed) == expected and digest(copy) == other
        sample("verified")
        log("passed")
        return
    script = out / "compact.txt"
    script.write_text(
        f'select vdisk file="{image}"\ncompact vdisk\nexit\n', encoding="ascii"
    )
    log("offline", stage="before", allocated=allocated())
    run("diskpart", "/s", script)
    log("offline", stage="after", allocated=allocated())
    ps(f"Mount-DiskImage -ImagePath '{image}' -NoDriveLetter")
    sample("compact")
    assert digest(seed) == expected and digest(copy) == other
    log("passed")


try:
    experiment()
finally:
    if image.exists():
        detach()
    log("detached", base=base)
