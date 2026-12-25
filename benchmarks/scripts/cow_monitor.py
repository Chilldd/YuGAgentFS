"""宿主整机采样，包含其他进程活动。"""

import ctypes as c
import struct
import threading
import time

from disk_sample import disk, k, query


def sample():
    values = [c.c_ulonglong() for _ in range(3)]
    assert k.GetSystemTimes(*(c.byref(x) for x in values))
    io = struct.unpack_from("QQ", query(r"\\.\PhysicalDrive" + str(disk("D")), 0x70020))
    return [x.value for x in values] + list(io)


def measure(fn):
    end = threading.Event()
    memory = []

    def observe():
        while True:
            buf = (c.c_ulonglong * 8)(64)
            assert k.GlobalMemoryStatusEx(buf)
            memory.append(buf[1] - buf[2])
            if end.wait(0.025):
                break

    a = sample()
    th = threading.Thread(target=observe)
    th.start()
    t = time.perf_counter()
    try:
        fn()
    finally:
        dt = time.perf_counter() - t
        end.set()
        th.join()
    idle, kernel, user, r, w = [v - u for u, v in zip(a, sample())]
    return {
        "seconds": dt,
        "cpu": 100 * (1 - idle / max(1, kernel + user)),
        "read": r,
        "write": w,
        "peakUsed": max(memory),
        "peakDelta": max(memory) - memory[0],
    }
