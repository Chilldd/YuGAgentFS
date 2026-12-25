"""仅统计测试文件映射到的 ReFS 簇，排除目录、元数据和外部缓存。"""

import ctypes as ct
import msvcrt
import os
import struct


def clusters(x):
    if not x.stat().st_size:
        return set()
    buf = ct.create_string_buffer(1 << 20)
    with x.open("r+b") as f:
        os.fsync(f.fileno())
        ok = ct.windll.kernel32.DeviceIoControl(
            ct.c_void_p(msvcrt.get_osfhandle(f.fileno())),
            0x90073,
            ct.byref(ct.c_longlong()),
            8,
            buf,
            len(buf),
            ct.byref(ct.c_ulong()),
            None,
        )
        if not ok:
            raise ct.WinError()
    n, start = struct.unpack_from("<I4xq", buf)
    result = set()
    for i in range(n):
        end, lcn = struct.unpack_from("<qq", buf, 16 + i * 16)
        assert lcn >= 0
        result.update(range(lcn, lcn + end - start))
        start = end
    assert len(result) == (x.stat().st_size + 4095) // 4096
    return result


def inspect(ws, seed, key, stage, log):
    for label in ["media", "target"]:

        def blocks(w, label=label):
            if label == "media":
                return clusters(w / "media.bin")
            data = set()
            for x in (w / "target").rglob("*"):
                if x.is_file() and x.stat().st_size >= 4096:
                    data.update(clusters(x))
            return data

        src = blocks(seed)
        occupied = set()
        for n, w in enumerate(ws, 1):
            occupied.update(blocks(w))
            if n in (1, 3, 5, 10):
                log(
                    "extent",
                    key=key,
                    stage=stage,
                    n=n,
                    kind=label,
                    extraBytes=len(occupied - src) * 4096,
                    sharedBytes=len(occupied & src) * 4096,
                )
