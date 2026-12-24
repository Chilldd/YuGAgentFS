"""本机只读采样。只在已确认 C/D 同盘、R 为实验虚拟盘时使用。"""
import ctypes as c
import struct
import time
from lab import space

k = c.WinDLL('kernel32', use_last_error=True)
pdh = c.WinDLL('pdh')
ptr = c.c_void_p
k.CreateFileW.restype = ptr


def query(device, code, request=b''):
    h = k.CreateFileW(device, 0, 3, None, 3, 0, None)
    if h == ptr(-1).value:
        raise c.WinError(c.get_last_error())
    try:
        buf = c.create_string_buffer(4096)
        n = c.c_uint()
        if not k.DeviceIoControl(ptr(h), code, request, len(request), buf,
                                 len(buf), c.byref(n), None):
            raise c.WinError(c.get_last_error())
        return buf.raw[:n.value]
    finally:
        k.CloseHandle(ptr(h))


def disk(letter):
    data = query('\\\\.\\' + letter + ':', 0x560000)
    count, index = struct.unpack_from('<I4xI', data)
    assert count == 1
    return index


def smart():
    # StorageAdapterProtocolSpecificProperty + NVMeDataTypeLogPage，SMART / Health 02h
    request = struct.pack('<12I', 49, 0, 3, 2, 2, 0, 40, 512, 0, 0, 0, 0) + bytes(512)
    try:
        b = query(r'\\.\PhysicalDrive0', 0x2d1400, request)
    except OSError as e:
        return {'smartError': e.winerror}
    ver, size, protocol, kind, _, _, offset, length = struct.unpack_from('<8I', b)
    if not (ver == size == 48 and protocol == 3 and kind == 2 and
            offset >= 40 and length >= 512 and len(b) >= offset+520):
        return {'smartError': 'invalid descriptor'}
    return {'dataUnitsWritten': int.from_bytes(b[8+offset+48:8+offset+64], 'little')}


class Raw(c.Structure):
    _fields_ = [('status', c.c_uint), ('time', c.c_uint*2), ('first', c.c_int64),
                ('second', c.c_int64), ('multi', c.c_uint)]


class Monitor:
    def __init__(self):
        self.volumes = {x: disk(x) for x in 'CDR'}
        assert self.volumes == dict(C=0, D=0, R=1)
        self.q = ptr()
        assert pdh.PdhOpenQueryW(None, 0, c.byref(self.q)) == 0
        self.counters = {}
        for name, drive in [('host', '0 C: D:'), ('virtual', '1 R:')]:
            key = f'\\PhysicalDisk({drive})\\Disk Write Bytes/sec'
            self.counters[name] = ptr()
            assert pdh.PdhAddEnglishCounterW(self.q, key, 0, c.byref(self.counters[name])) == 0

    def read(self):
        data = dict(ns=time.time_ns(), space=space(), **smart())
        assert pdh.PdhCollectQueryData(self.q) == 0
        for name, counter in self.counters.items():
            raw = Raw()
            assert not pdh.PdhGetRawCounterValue(counter, None, c.byref(raw))
            assert raw.status in (0, 1), raw.status
            data[name] = raw.first
        return data

    def close(self):
        pdh.PdhCloseQuery(self.q)


if __name__ == '__main__':
    m = Monitor()
    print(m.volumes, m.read())
    time.sleep(1)
    print(m.read())
    m.close()
