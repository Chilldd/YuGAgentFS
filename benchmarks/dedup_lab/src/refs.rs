//! Windows ReFS 底层系统调用、物理簇探测与进程资源采样封装。
//!
//! 仅供独立可行性验证实验使用，不接入 YuGFS 正式运行路径。

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs::{File, OpenOptions},
    io::{self, Read, Seek, SeekFrom},
    mem::size_of,
    os::windows::{ffi::OsStrExt, fs::OpenOptionsExt, io::AsRawHandle},
    path::Path,
};
use windows::{
    Win32::{
        Foundation::{ERROR_HANDLE_EOF, ERROR_MORE_DATA, FILETIME, HANDLE, HLOCAL, LocalFree},
        Security::{
            Authorization::{GetSecurityInfo, SE_FILE_OBJECT},
            DACL_SECURITY_INFORMATION, GetSecurityDescriptorLength, PSECURITY_DESCRIPTOR,
        },
        Storage::FileSystem::{
            FILE_BASIC_INFO, FILE_ID_INFO, FILE_STANDARD_INFO, FileBasicInfo, FileIdInfo,
            FileStandardInfo, GetDiskFreeSpaceExW, GetDiskFreeSpaceW, GetFileInformationByHandleEx,
            SetFileInformationByHandle,
        },
        System::{
            IO::DeviceIoControl,
            Ioctl::{
                DUPLICATE_EXTENTS_DATA, DUPLICATE_EXTENTS_DATA_EX, FILE_SET_SPARSE_BUFFER,
                FSCTL_DUPLICATE_EXTENTS_TO_FILE, FSCTL_DUPLICATE_EXTENTS_TO_FILE_EX,
                FSCTL_GET_INTEGRITY_INFORMATION, FSCTL_GET_INTEGRITY_INFORMATION_BUFFER,
                FSCTL_GET_RETRIEVAL_POINTERS, FSCTL_SET_INTEGRITY_INFORMATION,
                FSCTL_SET_INTEGRITY_INFORMATION_BUFFER, FSCTL_SET_SPARSE,
                STARTING_VCN_INPUT_BUFFER,
            },
            ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS},
            Threading::{GetCurrentProcess, GetProcessTimes},
        },
    },
    core::PCWSTR,
};

pub fn handle(f: &File) -> HANDLE {
    HANDLE(f.as_raw_handle())
}

fn to_wide(p: &Path) -> Vec<u16> {
    p.as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct FileIdentity {
    pub volume_serial: u64,
    pub file_id: [u8; 16],
}

impl FileIdentity {
    #[allow(dead_code)]
    pub fn hex(&self) -> String {
        let mut s = format!("{:016x}:", self.volume_serial);
        for b in self.file_id {
            s.push_str(&format!("{:02x}", b));
        }
        s
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileMetaSnapshot {
    pub identity: FileIdentity,
    pub logical_bytes: u64,
    pub allocated_bytes: u64,
    pub creation_time: i64,
    pub last_access_time: i64,
    pub last_write_time: i64,
    pub change_time: i64,
    pub file_attributes: u32,
    pub is_sparse: bool,
    pub dacl_sha256: Option<String>,
    pub integrity_checksum_algo: Option<u16>,
    pub integrity_flags: Option<u32>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FileExtents {
    pub logical_bytes: u64,
    pub allocated_bytes: u64,
    /// 原始有序 extent 列表：(vcn_start, lcn, cluster_len)，lcn < 0 表示空洞或延迟分配
    pub raw_extents: Vec<(u64, i64, u64)>,
    /// 合并去重后的物理簇半开区间 [lcn_start, lcn_end)
    pub physical_ranges: Vec<(u64, u64)>,
    pub extent_count: u64,
    pub unallocated_or_delayed_clusters: u64,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct ProcessResourceSnapshot {
    pub user_cpu_ms: f64,
    pub kernel_cpu_ms: f64,
    pub working_set_bytes: u64,
    pub peak_working_set_bytes: u64,
}

pub fn sample_process_resources() -> ProcessResourceSnapshot {
    unsafe {
        let proc = GetCurrentProcess();
        let mut creation = FILETIME::default();
        let mut exit = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        let _ = GetProcessTimes(proc, &mut creation, &mut exit, &mut kernel, &mut user);
        let ft_to_ms = |ft: FILETIME| -> f64 {
            let ticks = ((ft.dwHighDateTime as u64) << 32) | (ft.dwLowDateTime as u64);
            (ticks as f64) / 10_000.0
        };
        let mut pmc = PROCESS_MEMORY_COUNTERS::default();
        pmc.cb = size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
        let _ = GetProcessMemoryInfo(proc, &mut pmc, pmc.cb);
        ProcessResourceSnapshot {
            user_cpu_ms: ft_to_ms(user),
            kernel_cpu_ms: ft_to_ms(kernel),
            working_set_bytes: pmc.WorkingSetSize as u64,
            peak_working_set_bytes: pmc.PeakWorkingSetSize as u64,
        }
    }
}

pub fn get_volume_free_bytes(dir: &Path) -> io::Result<(u64, u64)> {
    let w = to_wide(dir);
    let mut free_avail = 0u64;
    let mut total = 0u64;
    let mut total_free = 0u64;
    unsafe {
        GetDiskFreeSpaceExW(
            PCWSTR(w.as_ptr()),
            Some(&mut free_avail),
            Some(&mut total),
            Some(&mut total_free),
        )
        .map_err(|e| io::Error::from_raw_os_error(e.code().0 & 0xFFFF))?;
    }
    Ok((total_free, total))
}

pub fn get_cluster_size(dir: &Path) -> io::Result<u64> {
    // GetDiskFreeSpaceW 支持挂载点目录（需以反斜杠结尾）
    let mut s = dir.to_string_lossy().replace('/', "\\");
    if !s.ends_with('\\') {
        s.push('\\');
    }
    let w: Vec<u16> = s.encode_utf16().chain(std::iter::once(0)).collect();
    let mut sectors_per_cluster = 0u32;
    let mut bytes_per_sector = 0u32;
    let mut free_clusters = 0u32;
    let mut total_clusters = 0u32;
    unsafe {
        GetDiskFreeSpaceW(
            PCWSTR(w.as_ptr()),
            Some(&mut sectors_per_cluster),
            Some(&mut bytes_per_sector),
            Some(&mut free_clusters),
            Some(&mut total_clusters),
        )
        .map_err(|e| io::Error::from_raw_os_error(e.code().0 & 0xFFFF))?;
    }
    Ok(u64::from(sectors_per_cluster) * u64::from(bytes_per_sector))
}

pub fn get_file_id(f: &File) -> io::Result<FileIdentity> {
    let mut v = FILE_ID_INFO::default();
    unsafe {
        GetFileInformationByHandleEx(
            handle(f),
            FileIdInfo,
            (&mut v as *mut FILE_ID_INFO).cast(),
            size_of::<FILE_ID_INFO>() as u32,
        )
        .map_err(|e| io::Error::from_raw_os_error(e.code().0 & 0xFFFF))?;
    }
    Ok(FileIdentity {
        volume_serial: v.VolumeSerialNumber,
        file_id: v.FileId.Identifier,
    })
}

pub fn get_basic_info(f: &File) -> io::Result<FILE_BASIC_INFO> {
    let mut v = FILE_BASIC_INFO::default();
    unsafe {
        GetFileInformationByHandleEx(
            handle(f),
            FileBasicInfo,
            (&mut v as *mut FILE_BASIC_INFO).cast(),
            size_of::<FILE_BASIC_INFO>() as u32,
        )
        .map_err(|e| io::Error::from_raw_os_error(e.code().0 & 0xFFFF))?;
    }
    Ok(v)
}

pub fn set_basic_info(f: &File, info: &FILE_BASIC_INFO) -> io::Result<()> {
    unsafe {
        SetFileInformationByHandle(
            handle(f),
            FileBasicInfo,
            (info as *const FILE_BASIC_INFO).cast(),
            size_of::<FILE_BASIC_INFO>() as u32,
        )
        .map_err(|e| io::Error::from_raw_os_error(e.code().0 & 0xFFFF))?;
    }
    Ok(())
}

/// 在当前句柄上屏蔽后续操作对 LastAccessTime/LastWriteTime/ChangeTime 的自动修改（传入 -1）。
pub fn freeze_handle_timestamps(f: &File) -> io::Result<()> {
    let info = FILE_BASIC_INFO {
        CreationTime: -1,
        LastAccessTime: -1,
        LastWriteTime: -1,
        ChangeTime: -1,
        FileAttributes: 0,
    };
    set_basic_info(f, &info)
}

pub fn get_standard_info(f: &File) -> io::Result<FILE_STANDARD_INFO> {
    let mut v = FILE_STANDARD_INFO::default();
    unsafe {
        GetFileInformationByHandleEx(
            handle(f),
            FileStandardInfo,
            (&mut v as *mut FILE_STANDARD_INFO).cast(),
            size_of::<FILE_STANDARD_INFO>() as u32,
        )
        .map_err(|e| io::Error::from_raw_os_error(e.code().0 & 0xFFFF))?;
    }
    Ok(v)
}

pub fn get_dacl_sha256(f: &File) -> Option<String> {
    unsafe {
        let mut sd = PSECURITY_DESCRIPTOR::default();
        let err = GetSecurityInfo(
            handle(f),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            None,
            None,
            None,
            None,
            Some(&mut sd),
        );
        if err.is_err() || sd.0.is_null() {
            return None;
        }
        let len = GetSecurityDescriptorLength(sd) as usize;
        let bytes = std::slice::from_raw_parts(sd.0.cast::<u8>(), len);
        let digest = Sha256::digest(bytes);
        let _ = LocalFree(Some(HLOCAL(sd.0)));
        Some(format!("{:x}", digest))
    }
}

pub fn get_integrity_info(f: &File) -> io::Result<FSCTL_GET_INTEGRITY_INFORMATION_BUFFER> {
    let mut out = FSCTL_GET_INTEGRITY_INFORMATION_BUFFER::default();
    let mut returned = 0u32;
    unsafe {
        DeviceIoControl(
            handle(f),
            FSCTL_GET_INTEGRITY_INFORMATION,
            None,
            0,
            Some((&mut out as *mut FSCTL_GET_INTEGRITY_INFORMATION_BUFFER).cast()),
            size_of::<FSCTL_GET_INTEGRITY_INFORMATION_BUFFER>() as u32,
            Some(&mut returned),
            None,
        )
        .map_err(|e| io::Error::from_raw_os_error(e.code().0 & 0xFFFF))?;
    }
    Ok(out)
}

pub fn set_integrity_info(f: &File, algo: u16, flags: u32) -> io::Result<()> {
    let input = FSCTL_SET_INTEGRITY_INFORMATION_BUFFER {
        ChecksumAlgorithm: algo,
        Reserved: 0,
        Flags: flags,
    };
    let mut returned = 0u32;
    unsafe {
        DeviceIoControl(
            handle(f),
            FSCTL_SET_INTEGRITY_INFORMATION,
            Some((&input as *const FSCTL_SET_INTEGRITY_INFORMATION_BUFFER).cast()),
            size_of::<FSCTL_SET_INTEGRITY_INFORMATION_BUFFER>() as u32,
            None,
            0,
            Some(&mut returned),
            None,
        )
        .map_err(|e| io::Error::from_raw_os_error(e.code().0 & 0xFFFF))?;
    }
    Ok(())
}

pub fn set_sparse(f: &File, enable: bool) -> io::Result<()> {
    let input = FILE_SET_SPARSE_BUFFER { SetSparse: enable };
    let mut returned = 0u32;
    unsafe {
        DeviceIoControl(
            handle(f),
            FSCTL_SET_SPARSE,
            Some((&input as *const FILE_SET_SPARSE_BUFFER).cast()),
            size_of::<FILE_SET_SPARSE_BUFFER>() as u32,
            None,
            0,
            Some(&mut returned),
            None,
        )
        .map_err(|e| io::Error::from_raw_os_error(e.code().0 & 0xFFFF))?;
    }
    Ok(())
}

pub fn snapshot_file_meta(path: &Path) -> io::Result<FileMetaSnapshot> {
    let f = OpenOptions::new().read(true).share_mode(0x7).open(path)?;
    let identity = get_file_id(&f)?;
    let basic = get_basic_info(&f)?;
    let std_info = get_standard_info(&f)?;
    let dacl_sha256 = get_dacl_sha256(&f);
    let integrity = get_integrity_info(&f).ok();
    Ok(FileMetaSnapshot {
        identity,
        logical_bytes: u64::try_from(std_info.EndOfFile).unwrap_or(0),
        allocated_bytes: u64::try_from(std_info.AllocationSize).unwrap_or(0),
        creation_time: basic.CreationTime,
        last_access_time: basic.LastAccessTime,
        last_write_time: basic.LastWriteTime,
        change_time: basic.ChangeTime,
        file_attributes: basic.FileAttributes,
        is_sparse: (basic.FileAttributes & 0x200) != 0,
        dacl_sha256,
        integrity_checksum_algo: integrity.map(|i| i.ChecksumAlgorithm),
        integrity_flags: integrity.map(|i| i.Flags),
    })
}

pub fn duplicate_extents(
    src: &File,
    dst: &File,
    src_off: u64,
    dst_off: u64,
    byte_count: u64,
) -> io::Result<()> {
    let data = DUPLICATE_EXTENTS_DATA {
        FileHandle: handle(src),
        SourceFileOffset: src_off as i64,
        TargetFileOffset: dst_off as i64,
        ByteCount: byte_count as i64,
    };
    let mut returned = 0u32;
    unsafe {
        DeviceIoControl(
            handle(dst),
            FSCTL_DUPLICATE_EXTENTS_TO_FILE,
            Some((&data as *const DUPLICATE_EXTENTS_DATA).cast()),
            size_of::<DUPLICATE_EXTENTS_DATA>() as u32,
            None,
            0,
            Some(&mut returned),
            None,
        )
        .map_err(|e| io::Error::from_raw_os_error(e.code().0 & 0xFFFF))?;
    }
    Ok(())
}

pub fn duplicate_extents_ex(
    src: &File,
    dst: &File,
    src_off: u64,
    dst_off: u64,
    byte_count: u64,
    flags: u32,
) -> io::Result<()> {
    let data = DUPLICATE_EXTENTS_DATA_EX {
        Size: size_of::<DUPLICATE_EXTENTS_DATA_EX>(),
        FileHandle: handle(src),
        SourceFileOffset: src_off as i64,
        TargetFileOffset: dst_off as i64,
        ByteCount: byte_count as i64,
        Flags: flags,
    };
    let mut returned = 0u32;
    unsafe {
        DeviceIoControl(
            handle(dst),
            FSCTL_DUPLICATE_EXTENTS_TO_FILE_EX,
            Some((&data as *const DUPLICATE_EXTENTS_DATA_EX).cast()),
            size_of::<DUPLICATE_EXTENTS_DATA_EX>() as u32,
            None,
            0,
            Some(&mut returned),
            None,
        )
        .map_err(|e| io::Error::from_raw_os_error(e.code().0 & 0xFFFF))?;
    }
    Ok(())
}

pub fn merge_ranges(ranges: &mut Vec<(u64, u64)>) {
    if ranges.len() <= 1 {
        return;
    }
    ranges.sort_unstable_by_key(|&(s, e)| (s, e));
    let mut write = 0usize;
    for i in 1..ranges.len() {
        let (s, e) = ranges[i];
        if s <= ranges[write].1 {
            ranges[write].1 = ranges[write].1.max(e);
        } else {
            write += 1;
            ranges[write] = (s, e);
        }
    }
    ranges.truncate(write + 1);
}

pub fn ranges_len(merged: &[(u64, u64)]) -> u64 {
    merged
        .iter()
        .fold(0u64, |acc, &(s, e)| acc.saturating_add(e.saturating_sub(s)))
}

pub fn ranges_intersection_len(a: &[(u64, u64)], b: &[(u64, u64)]) -> u64 {
    let (mut i, mut j, mut total) = (0usize, 0usize, 0u64);
    while i < a.len() && j < b.len() {
        let start = a[i].0.max(b[j].0);
        let end = a[i].1.min(b[j].1);
        if end > start {
            total = total.saturating_add(end - start);
        }
        if a[i].1 <= b[j].1 {
            i += 1;
        } else {
            j += 1;
        }
    }
    total
}

/// 扫描线统计一组物理簇区间集合中的唯一物理簇与共享物理簇（支持按卷隔离）。
pub fn sweep_cluster_sharing(per_volume_ranges: &HashMap<u64, Vec<(u64, u64)>>) -> (u64, u64) {
    let mut unique_clusters = 0u64;
    let mut shared_clusters = 0u64;
    for ranges in per_volume_ranges.values() {
        if ranges.is_empty() {
            continue;
        }
        let mut events: Vec<(u64, i32)> = Vec::with_capacity(ranges.len() * 2);
        for &(s, e) in ranges {
            if e > s {
                events.push((s, 1));
                events.push((e, -1));
            }
        }
        events.sort_unstable_by_key(|&(pos, delta)| (pos, delta));
        let mut active: i64 = 0;
        let mut prev_pos = 0u64;
        let mut idx = 0usize;
        while idx < events.len() {
            let pos = events[idx].0;
            if pos > prev_pos && active > 0 {
                let len = pos - prev_pos;
                if active == 1 {
                    unique_clusters = unique_clusters.saturating_add(len);
                } else {
                    shared_clusters = shared_clusters.saturating_add(len);
                }
            }
            while idx < events.len() && events[idx].0 == pos {
                active += i64::from(events[idx].1);
                idx += 1;
            }
            prev_pos = pos;
        }
    }
    (unique_clusters, shared_clusters)
}

pub fn query_file_extents(f: &File) -> io::Result<FileExtents> {
    let st = get_standard_info(f)?;
    let logical_bytes = u64::try_from(st.EndOfFile).unwrap_or(0);
    let allocated_bytes = u64::try_from(st.AllocationSize).unwrap_or(0);
    if logical_bytes == 0 || st.Directory {
        return Ok(FileExtents {
            logical_bytes,
            allocated_bytes,
            ..Default::default()
        });
    }

    let mut buf = vec![0u64; 8192];
    let buf_bytes = (buf.len() * size_of::<u64>()) as u32;
    let mut start_vcn: i64 = 0;
    let mut raw_extents = Vec::new();
    let mut physical_ranges = Vec::new();
    let mut unallocated_or_delayed_clusters = 0u64;

    loop {
        let input = STARTING_VCN_INPUT_BUFFER {
            StartingVcn: start_vcn,
        };
        let mut returned = 0u32;
        let res = unsafe {
            DeviceIoControl(
                handle(f),
                FSCTL_GET_RETRIEVAL_POINTERS,
                Some((&input as *const STARTING_VCN_INPUT_BUFFER).cast()),
                size_of::<STARTING_VCN_INPUT_BUFFER>() as u32,
                Some(buf.as_mut_ptr().cast()),
                buf_bytes,
                Some(&mut returned),
                None,
            )
        };
        let more = match res {
            Ok(()) => false,
            Err(e) if e.code() == ERROR_MORE_DATA.to_hresult() => true,
            Err(e) if e.code() == ERROR_HANDLE_EOF.to_hresult() => break,
            Err(e) => return Err(io::Error::from_raw_os_error(e.code().0 & 0xFFFF)),
        };

        let ret_len = returned as usize;
        if ret_len < 16 {
            break;
        }
        let raw = unsafe { std::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), ret_len) };
        let extent_count = u32::from_le_bytes(raw[0..4].try_into().unwrap()) as usize;
        let mut cur_vcn = i64::from_le_bytes(raw[8..16].try_into().unwrap());
        let count = extent_count.min((ret_len - 16) / 16);
        if count == 0 {
            break;
        }
        for i in 0..count {
            let off = 16 + i * 16;
            let next_vcn = i64::from_le_bytes(raw[off..off + 8].try_into().unwrap());
            let lcn = i64::from_le_bytes(raw[off + 8..off + 16].try_into().unwrap());
            if next_vcn > cur_vcn {
                let clusters = (next_vcn - cur_vcn) as u64;
                raw_extents.push((cur_vcn as u64, lcn, clusters));
                if lcn < 0 {
                    unallocated_or_delayed_clusters =
                        unallocated_or_delayed_clusters.saturating_add(clusters);
                } else {
                    let lcn_u = lcn as u64;
                    physical_ranges.push((lcn_u, lcn_u.saturating_add(clusters)));
                }
            }
            cur_vcn = next_vcn;
        }
        if !more || cur_vcn <= start_vcn {
            break;
        }
        start_vcn = cur_vcn;
    }

    let extent_count = raw_extents.len() as u64;
    merge_ranges(&mut physical_ranges);
    Ok(FileExtents {
        logical_bytes,
        allocated_bytes,
        raw_extents,
        physical_ranges,
        extent_count,
        unallocated_or_delayed_clusters,
    })
}

pub fn query_path_extents(path: &Path) -> io::Result<FileExtents> {
    let f = OpenOptions::new().read(true).share_mode(0x7).open(path)?;
    query_file_extents(&f)
}

/// 根据原始 extent 映射查询给定 VCN（簇号）对应的物理 LCN（若未分配返回 None）。
pub fn vcn_to_lcn(extents: &FileExtents, vcn: u64) -> Option<u64> {
    // raw_extents 按 vcn_start 升序排列
    let idx = extents
        .raw_extents
        .partition_point(|&(start, _, len)| start + len <= vcn);
    if let Some(&(start, lcn, len)) = extents.raw_extents.get(idx) {
        if vcn >= start && vcn < start + len && lcn >= 0 {
            return Some((lcn as u64) + (vcn - start));
        }
    }
    None
}

/// 检查一段连续 VCN 区间在两个文件上是否已经完全映射到相同的物理 LCN。
pub fn vcn_range_already_shared(
    src_ext: &FileExtents,
    src_vcn_start: u64,
    dst_ext: &FileExtents,
    dst_vcn_start: u64,
    clusters: u64,
) -> bool {
    if clusters == 0 {
        return true;
    }
    // 按步进遍历两个文件的 raw_extents，避免按单个簇逐一查找导致大文件慢
    let mut rem = clusters;
    let mut sv = src_vcn_start;
    let mut dv = dst_vcn_start;
    let mut si = src_ext
        .raw_extents
        .partition_point(|&(start, _, len)| start + len <= sv);
    let mut di = dst_ext
        .raw_extents
        .partition_point(|&(start, _, len)| start + len <= dv);
    while rem > 0 {
        let Some(&(ss, slcn, slen)) = src_ext.raw_extents.get(si) else {
            return false;
        };
        let Some(&(ds, dlcn, dlen)) = dst_ext.raw_extents.get(di) else {
            return false;
        };
        if sv < ss || sv >= ss + slen || dv < ds || dv >= ds + dlen {
            return false;
        }
        if slcn < 0 || dlcn < 0 {
            return false;
        }
        let s_cur_lcn = (slcn as u64) + (sv - ss);
        let d_cur_lcn = (dlcn as u64) + (dv - ds);
        if s_cur_lcn != d_cur_lcn {
            return false;
        }
        let s_avail = (ss + slen) - sv;
        let d_avail = (ds + dlen) - dv;
        let step = rem.min(s_avail).min(d_avail);
        sv += step;
        dv += step;
        rem -= step;
        if sv == ss + slen {
            si += 1;
        }
        if dv == ds + dlen {
            di += 1;
        }
    }
    true
}

pub fn sha256_file(path: &Path) -> io::Result<String> {
    let mut f = OpenOptions::new().read(true).share_mode(0x7).open(path)?;
    sha256_handle(&mut f)
}

pub fn sha256_handle(f: &mut File) -> io::Result<String> {
    f.seek(SeekFrom::Start(0))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

pub fn files_equal_bytes(a: &mut File, b: &mut File, len: u64) -> io::Result<bool> {
    a.seek(SeekFrom::Start(0))?;
    b.seek(SeekFrom::Start(0))?;
    let mut ba = vec![0u8; 256 * 1024];
    let mut bb = vec![0u8; 256 * 1024];
    let mut rem = len;
    while rem > 0 {
        let n = rem.min(ba.len() as u64) as usize;
        a.read_exact(&mut ba[..n])?;
        b.read_exact(&mut bb[..n])?;
        if ba[..n] != bb[..n] {
            return Ok(false);
        }
        rem -= n as u64;
    }
    Ok(true)
}
