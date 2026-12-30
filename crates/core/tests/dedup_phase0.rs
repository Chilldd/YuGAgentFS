//! Phase 0 隔离安全回归（仅在明确授权的 4 KiB ReFS 实验父目录下运行）。
//! 需启用 `fault-injection` 特性并通过 `--ignored` 显式运行，避免默认与全特性测试在
//! 缺少专用 ReFS 环境时进入实验；本模块只写入 `YUGFS_PHASE0_SANDBOX` 下新建的唯一临时子目录。
#![cfg(feature = "fault-injection")]
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    ffi::c_void,
    fs::{self, File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    os::windows::{
        fs::{MetadataExt, OpenOptionsExt},
        io::AsRawHandle,
    },
    path::{Path, PathBuf},
    process::Command,
};
use windows::Win32::{
    Foundation::{ERROR_SHARING_VIOLATION, HANDLE, HLOCAL, LocalFree},
    Security::{
        Authorization::{GetSecurityInfo, SE_FILE_OBJECT},
        DACL_SECURITY_INFORMATION, GetSecurityDescriptorLength, PSECURITY_DESCRIPTOR,
    },
    Storage::FileSystem::{
        FILE_BASIC_INFO, FILE_ID_INFO, FILE_STANDARD_INFO, FileBasicInfo, FileIdInfo,
        FileStandardInfo, GetFileInformationByHandleEx,
    },
};
use yugfs_core::{Engine, stats};

unsafe fn win_handle(file: &File) -> HANDLE {
    HANDLE(file.as_raw_handle())
}

/// 仅在调用方确认存在的实验父目录内创建本次运行独有的临时目录。
/// 不做 remove_dir_all，不创建或清理父目录；TempDir 守卫仅删除本次创建的目录。
fn sandbox() -> tempfile::TempDir {
    let parent = std::env::var_os("YUGFS_PHASE0_SANDBOX")
        .map(PathBuf::from)
        .expect("需通过 YUGFS_PHASE0_SANDBOX 指定已确认的隔离实验父目录");
    assert!(
        parent.is_dir(),
        "YUGFS_PHASE0_SANDBOX 必须已存在；测试不会创建或清理父目录"
    );
    let caps = Engine::new().inspect_volume(&parent).unwrap();
    assert!(
        caps.can_clone() && caps.file_system == "ReFS" && caps.cluster_bytes == 4096,
        "隔离目录必须位于支持块克隆的 4 KiB ReFS 卷上"
    );
    tempfile::Builder::new()
        .prefix("phase0-dedup-")
        .tempdir_in(&parent)
        .expect("无法在实验父目录创建唯一临时目录")
}

fn hash(path: &Path) -> String {
    let mut f = File::open(path).unwrap();
    let mut h = Sha256::new();
    let mut b = [0u8; 64 * 1024];
    loop {
        let n = f.read(&mut b).unwrap();
        if n == 0 {
            break;
        }
        h.update(&b[..n]);
    }
    format!("{:x}", h.finalize())
}

fn write_pattern(path: &Path, len: usize, seed: u8) -> String {
    let mut f = File::create(path).unwrap();
    write_pattern_into(&mut f, len, seed);
    f.sync_all().unwrap();
    drop(f);
    hash(path)
}

fn write_pattern_into(f: &mut File, len: usize, seed: u8) {
    let mut left = len;
    let mut x = seed as u64;
    let mut b = vec![0u8; 64 * 1024];
    while left > 0 {
        let n = left.min(b.len());
        for v in &mut b[..n] {
            x = x.wrapping_mul(6364136223846793005).wrapping_add(1);
            *v = (x >> 33) as u8;
        }
        f.write_all(&b[..n]).unwrap();
        left -= n;
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct MetaSnapshot {
    volume_serial: u64,
    file_id: [u8; 16],
    logical_bytes: u64,
    allocated_bytes: u64,
    creation_time: i64,
    last_access_time: i64,
    last_write_time: i64,
    change_time: i64,
    file_attributes: u32,
    nlinks: u32,
    dacl_sha256: String,
}

fn snapshot(path: &Path) -> MetaSnapshot {
    let f = OpenOptions::new()
        .read(true)
        .access_mode(0x0012_0000)
        .share_mode(7)
        .custom_flags(0x0200_0000 | 0x0000_0002)
        .open(path)
        .unwrap();
    snapshot_handle(&f)
}

fn snapshot_handle(f: &File) -> MetaSnapshot {
    let h = unsafe { win_handle(f) };
    let mut id = FILE_ID_INFO::default();
    let mut basic = FILE_BASIC_INFO::default();
    let mut std = FILE_STANDARD_INFO::default();
    unsafe {
        GetFileInformationByHandleEx(
            h,
            FileIdInfo,
            (&mut id as *mut FILE_ID_INFO).cast(),
            std::mem::size_of::<FILE_ID_INFO>() as u32,
        )
        .unwrap();
        GetFileInformationByHandleEx(
            h,
            FileBasicInfo,
            (&mut basic as *mut FILE_BASIC_INFO).cast(),
            std::mem::size_of::<FILE_BASIC_INFO>() as u32,
        )
        .unwrap();
        GetFileInformationByHandleEx(
            h,
            FileStandardInfo,
            (&mut std as *mut FILE_STANDARD_INFO).cast(),
            std::mem::size_of::<FILE_STANDARD_INFO>() as u32,
        )
        .unwrap();
    }
    let dacl = dacl_sha256(f);
    MetaSnapshot {
        volume_serial: id.VolumeSerialNumber,
        file_id: id.FileId.Identifier,
        logical_bytes: u64::try_from(std.EndOfFile).unwrap_or(0),
        allocated_bytes: u64::try_from(std.AllocationSize).unwrap_or(0),
        creation_time: basic.CreationTime,
        last_access_time: basic.LastAccessTime,
        last_write_time: basic.LastWriteTime,
        change_time: basic.ChangeTime,
        file_attributes: basic.FileAttributes,
        nlinks: std.NumberOfLinks,
        dacl_sha256: dacl,
    }
}

fn dacl_sha256(f: &File) -> String {
    unsafe {
        let mut sd = PSECURITY_DESCRIPTOR::default();
        let _ = GetSecurityInfo(
            win_handle(f),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            None,
            None,
            None,
            None,
            Some(&mut sd),
        );
        if sd.0.is_null() {
            panic!(
                "GetSecurityInfo 未返回安全描述符: {}",
                std::io::Error::last_os_error()
            );
        }
        let len = GetSecurityDescriptorLength(sd) as usize;
        let bytes = std::slice::from_raw_parts(sd.0.cast::<u8>(), len);
        let digest = Sha256::digest(bytes);
        let _ = LocalFree(Some(HLOCAL(sd.0)));
        format!("{:x}", digest)
    }
}

fn share_open(path: &Path, write: bool) -> std::io::Result<File> {
    let mut o = OpenOptions::new();
    o.access_mode(if write {
        0x4000_0000 | 0x8000_0000
    } else {
        0x8000_0000
    })
    .share_mode(1)
    .custom_flags(0x0200_0000 | 0x0000_0002);
    o.open(path)
}

fn query_mapping(path: &Path) -> stats::FileExtentSummary {
    let f = OpenOptions::new()
        .read(true)
        .share_mode(7)
        .custom_flags(0x0200_0000 | 0x0000_0002)
        .open(path)
        .unwrap();
    stats::query_file_extents(&f).unwrap()
}

fn mapping_contains_same(
    src: &stats::FileExtentSummary,
    dst: &stats::FileExtentSummary,
    vcn: u64,
) -> Option<bool> {
    let lcn_at = |summary: &stats::FileExtentSummary, pos: u64| -> Option<i64> {
        summary.mappings.iter().find_map(|r| {
            if pos >= r.vcn_start && pos < r.vcn_start.saturating_add(r.clusters) {
                if r.lcn < 0 {
                    None
                } else {
                    Some(r.lcn + (pos - r.vcn_start) as i64)
                }
            } else {
                None
            }
        })
    };
    match (lcn_at(src, vcn), lcn_at(dst, vcn)) {
        (Some(a), Some(b)) => Some(a == b),
        _ => None,
    }
}

#[repr(C)]
#[allow(non_snake_case, clippy::upper_case_acronyms)]
struct FILETIME {
    dwLowDateTime: u32,
    dwHighDateTime: u32,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreateFileMappingW(
        hFile: HANDLE,
        lpAttributes: *mut c_void,
        flProtect: u32,
        dwMaximumSizeHigh: u32,
        dwMaximumSizeLow: u32,
        lpName: *const u16,
    ) -> HANDLE;
    fn MapViewOfFile(
        hFileMappingObject: HANDLE,
        dwDesiredAccess: u32,
        dwFileOffsetHigh: u32,
        dwFileOffsetLow: u32,
        dwNumberOfBytesToMap: usize,
    ) -> *mut c_void;
    fn UnmapViewOfFile(lpBaseAddress: *const c_void) -> i32;
    fn CloseHandle(hObject: HANDLE) -> i32;
    fn SetFileTime(
        hFile: HANDLE,
        creation: *const FILETIME,
        access: *const FILETIME,
        write: *const FILETIME,
    ) -> i32;
}

struct MappedView {
    base: *mut c_void,
    section: HANDLE,
}
impl Drop for MappedView {
    fn drop(&mut self) {
        unsafe {
            UnmapViewOfFile(self.base);
            CloseHandle(self.section);
        }
    }
}

fn map_writable(path: &Path) -> MappedView {
    let f = OpenOptions::new()
        .read(true)
        .write(true)
        .share_mode(7)
        .open(path)
        .unwrap();
    let h = unsafe { win_handle(&f) };
    let section =
        unsafe { CreateFileMappingW(h, std::ptr::null_mut(), 0x04, 0, 0, std::ptr::null()) };
    assert!(
        !section.0.is_null(),
        "CreateFileMappingW failed: {}",
        std::io::Error::last_os_error()
    );
    let base = unsafe { MapViewOfFile(section, 0x02 | 0x04, 0, 0, 0) };
    assert!(
        !base.is_null(),
        "MapViewOfFile failed: {}",
        std::io::Error::last_os_error()
    );
    drop(f);
    MappedView { base, section }
}

#[test]
#[ignore = "需要专用 4 KiB ReFS 父目录（YUGFS_PHASE0_SANDBOX 且 fault-injection 特性），仅显式 --ignored 运行"]
fn phase0_sandbox_preserves_sentinel_and_uses_unique_child() {
    let parent = std::env::var_os("YUGFS_PHASE0_SANDBOX")
        .map(PathBuf::from)
        .expect("需通过 YUGFS_PHASE0_SANDBOX 指定已确认的隔离实验父目录");
    let sentinel_name = format!(".phase0-sentinel-{}", std::process::id());
    let sentinel = parent.join(&sentinel_name);
    let marker = format!("sentinel-{}", std::process::id());
    let existed = sentinel.exists();
    if !existed {
        fs::write(&sentinel, marker.as_bytes()).unwrap();
    }
    let child_a = sandbox();
    let child_b = sandbox();
    assert_ne!(child_a.path(), child_b.path());
    write_pattern(&child_a.path().join("a.bin"), 16 * 1024, 3);
    assert!(sentinel.exists(), "创建临时子目录不得影响父目录哨兵");
    if !existed {
        assert_eq!(fs::read(&sentinel).unwrap(), marker.as_bytes());
    }
    drop(child_a);
    drop(child_b);
    assert!(sentinel.exists(), "清理自身临时子目录不得删除父目录哨兵");
    if !existed {
        assert_eq!(fs::read(&sentinel).unwrap(), marker.as_bytes());
        let _ = fs::remove_file(&sentinel);
    }
    assert!(parent.is_dir(), "实验父目录必须保持存在");
}

#[test]
#[ignore = "需要专用 4 KiB ReFS 父目录（YUGFS_PHASE0_SANDBOX 且 fault-injection 特性），仅显式 --ignored 运行"]
fn phase0_query_extents_is_complete_ordered_and_real_partial_share() {
    let sandbox = sandbox();
    let dir = sandbox.path();
    let src = dir.join("src.bin");
    let dst = dir.join("dst.bin");
    let full = 32 * 1024usize;
    let dst_h = write_pattern(&dst, full, 11);
    let dst_bytes = fs::read(&dst).unwrap();
    // 构造不同的完整文件，使 src[4 KiB..12 KiB) == dst[8 KiB..16 KiB)。
    let mut src_bytes = vec![0u8; full];
    let mut x = 11u64;
    for v in &mut src_bytes[..4096] {
        x = x.wrapping_mul(6364136223846793005).wrapping_add(1);
        *v = (x >> 33) as u8;
    }
    src_bytes[4096..12288].copy_from_slice(&dst_bytes[8192..16384]);
    for v in &mut src_bytes[12288..] {
        x = x.wrapping_mul(6364136223846793005).wrapping_add(1);
        *v = (x >> 33) as u8;
    }
    {
        let mut f = File::create(&src).unwrap();
        f.write_all(&src_bytes).unwrap();
        f.sync_all().unwrap();
    }
    let src_h = hash(&src);
    let empty = dir.join("empty.bin");
    File::create(&empty).unwrap();
    let empty_ext = query_mapping(&empty);
    assert!(empty_ext.mapping_complete);
    assert!(empty_ext.mappings.is_empty());
    let src_before = query_mapping(&src);
    let dst_before = query_mapping(&dst);
    assert!(src_before.mapping_complete);
    assert!(dst_before.mapping_complete);
    assert!(!src_before.mappings.is_empty());
    for r in src_before.mappings.windows(2) {
        assert!(r[0].vcn_start + r[0].clusters <= r[1].vcn_start);
    }
    let meta_src = snapshot(&src);
    let meta_dst = snapshot(&dst);
    assert_ne!(meta_src.file_id, meta_dst.file_id);
    let before_stats =
        stats::probe_deep_clusters(dir, &stats::DeepProbeOptions::default()).unwrap();
    let lcn_at = |summary: &stats::FileExtentSummary, vcn: u64| -> Option<i64> {
        summary.mappings.iter().find_map(|r| {
            if vcn >= r.vcn_start && vcn < r.vcn_start.saturating_add(r.clusters) && r.lcn >= 0 {
                Some(r.lcn + (vcn - r.vcn_start) as i64)
            } else {
                None
            }
        })
    };
    let a = share_open(&src, false).unwrap();
    let b = share_open(&dst, true).unwrap();
    // 源偏移 4 KiB 对应目标偏移 8 KiB，克隆 8 KiB；只共享目标 VCN 2..4。
    yugfs_core::duplicate_range(&a, &b, 4096, 8192, 8192).unwrap();
    drop(a);
    drop(b);
    let src_after = query_mapping(&src);
    let dst_after = query_mapping(&dst);
    assert_eq!(hash(&src), src_h);
    assert_eq!(hash(&dst), dst_h);
    assert_eq!(lcn_at(&dst_after, 2), lcn_at(&src_after, 1));
    assert_eq!(lcn_at(&dst_after, 3), lcn_at(&src_after, 2));
    assert_ne!(lcn_at(&dst_after, 0), lcn_at(&src_after, 0));
    assert_ne!(lcn_at(&dst_after, 1), lcn_at(&src_after, 1));
    assert_ne!(lcn_at(&dst_after, 4), lcn_at(&src_after, 4));
    assert!(src_after.mapping_complete && dst_after.mapping_complete);
    let after_stats = stats::probe_deep_clusters(dir, &stats::DeepProbeOptions::default()).unwrap();
    assert_eq!(
        before_stats.deduped_total_physical_bytes,
        full as u64 * 2,
        "before={before_stats:?} src={src_before:?} dst={dst_before:?} after={after_stats:?}"
    );
    assert_eq!(
        after_stats.shared_physical_cluster_bytes, 8192,
        "after={after_stats:?}"
    );
    assert_eq!(
        after_stats.deduped_total_physical_bytes,
        before_stats.deduped_total_physical_bytes - 8192
    );
    assert_eq!(snapshot(&src), meta_src);
    assert_eq!(snapshot(&dst), meta_dst);
}

#[test]
#[ignore = "需要专用 4 KiB ReFS 父目录（YUGFS_PHASE0_SANDBOX 且 fault-injection 特性），仅显式 --ignored 运行"]
fn phase0_writable_mapping_survives_closed_file_handle_and_blocks_share_open() {
    let sandbox = sandbox();
    let p = sandbox.path().join("mapped.bin");
    let h = write_pattern(&p, 16 * 1024, 21);
    let view = map_writable(&p);
    // 原始 File 已在 map_writable 内关闭，视图仍保留文件对象。
    let err = share_open(&p, true).unwrap_err();
    assert_eq!(
        err.raw_os_error(),
        Some(ERROR_SHARING_VIOLATION.0 as i32),
        "保留可写内存映射视图时受保护 share_mode(1) 打开应被拒绝: {err}"
    );
    unsafe {
        let bytes = std::slice::from_raw_parts_mut(view.base.cast::<u8>(), 16 * 1024);
        bytes[0] ^= 0x5a;
    }
    drop(view);
    assert_ne!(hash(&p), h, "经映射写入应生效");
    let opened = share_open(&p, true).expect("释放映射后应可按受保护模式打开");
    drop(opened);
}

#[test]
#[ignore = "需要专用 4 KiB ReFS 父目录（YUGFS_PHASE0_SANDBOX 且 fault-injection 特性），仅显式 --ignored 运行"]
fn phase0_external_writer_and_share_mode_protection() {
    let sandbox = sandbox();
    let src = sandbox.path().join("src.bin");
    let dst = sandbox.path().join("dst.bin");
    let h = write_pattern(&src, 16 * 1024, 31);
    write_pattern(&dst, 16 * 1024, 31);
    let writer = OpenOptions::new()
        .read(true)
        .write(true)
        .share_mode(7)
        .open(&dst)
        .unwrap();
    let err = share_open(&dst, true).unwrap_err();
    assert_eq!(err.raw_os_error(), Some(ERROR_SHARING_VIOLATION.0 as i32));
    drop(writer);
    let a = share_open(&src, false).unwrap();
    let b = share_open(&dst, true).unwrap();
    // 受保护句柄只共享读，外部写入/删除/改名必须被拒绝。
    let e = OpenOptions::new().write(true).open(&dst).unwrap_err();
    assert_eq!(e.raw_os_error(), Some(ERROR_SHARING_VIOLATION.0 as i32));
    let rename_err = fs::rename(&dst, sandbox.path().join("renamed.bin")).unwrap_err();
    assert_eq!(
        rename_err.raw_os_error(),
        Some(ERROR_SHARING_VIOLATION.0 as i32)
    );
    drop(a);
    drop(b);
    assert_eq!(hash(&src), h);
}

/// 仅模拟执行器控制流：拒绝多硬链接、扫描后身份变化及受信任根下的重解析路径。
fn guarded_candidate_check(
    path: &Path,
    trusted_root: &Path,
    scanned: &MetaSnapshot,
) -> Result<(), &'static str> {
    let rel = path
        .strip_prefix(trusted_root)
        .map_err(|_| "outside_root")?;
    let mut cur = trusted_root.to_path_buf();
    for comp in rel.components() {
        cur.push(comp.as_os_str());
        if fs::symlink_metadata(&cur)
            .map_err(|_| "metadata_unreadable")?
            .file_attributes()
            & 0x400
            != 0
        {
            return Err("reparse_component");
        }
    }
    let now = snapshot(path);
    if now.nlinks != 1 {
        return Err("multi_hardlink");
    }
    if now != *scanned {
        return Err("identity_or_metadata_changed");
    }
    Ok(())
}

#[test]
#[ignore = "需要专用 4 KiB ReFS 父目录（YUGFS_PHASE0_SANDBOX 且 fault-injection 特性），仅显式 --ignored 运行"]
fn phase0_external_hardlink_and_reparse_parent_are_refused_without_outside_change() {
    let sandbox = sandbox();
    let scope = sandbox.path().join("scope");
    let outside = sandbox.path().join("outside");
    fs::create_dir_all(&scope).unwrap();
    fs::create_dir_all(&outside).unwrap();
    let src = scope.join("src.bin");
    let dst = scope.join("dst.bin");
    let outside_file = outside.join("dst.bin");
    let h = write_pattern(&src, 16 * 1024, 41);
    write_pattern(&dst, 16 * 1024, 41);
    let scanned_dst = snapshot(&dst);
    // 外部硬链接：扫描后 nlinks 变为 2，受保护克隆前检查必须拒绝。
    fs::hard_link(&dst, &outside_file).unwrap();
    assert_eq!(snapshot(&dst).nlinks, 2);
    assert_eq!(
        guarded_candidate_check(&dst, sandbox.path(), &scanned_dst),
        Err("multi_hardlink")
    );
    assert_eq!(hash(&outside_file), h);
    // 重解析父目录：将已扫描目录替换为 junction，执行前必须拒绝跟随。
    let moved = sandbox.path().join("scope_original");
    let scanned_moved = snapshot(&dst);
    fs::rename(&scope, &moved).unwrap();
    let moved_dst = moved.join("dst.bin");
    assert_eq!(snapshot(&moved_dst), scanned_moved);
    let status = Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(&scope)
        .arg(&outside)
        .status()
        .unwrap();
    assert!(status.success(), "在本机沙盒创建 junction 失败");
    let is_reparse = fs::symlink_metadata(&scope).unwrap().file_attributes() & 0x400 != 0;
    assert!(is_reparse, "父目录应被识别为重解析点/junction");
    assert_eq!(snapshot(&scope.join("dst.bin")), snapshot(&outside_file));
    assert_eq!(
        guarded_candidate_check(&scope.join("dst.bin"), sandbox.path(), &scanned_moved),
        Err("reparse_component")
    );
    // 当前路径经 junction 解析到 outside；未授权对象绝不能作为克隆目标被修改。
    assert_eq!(hash(&outside_file), h);
    let _ = fs::remove_dir(&scope);
    assert!(outside.is_dir() && outside_file.exists());
    assert_eq!(hash(&outside_file), h);
}

fn set_mtime(path: &Path, ft: i64) {
    let f = OpenOptions::new().write(true).open(path).unwrap();
    let ft = FILETIME {
        dwLowDateTime: ft as u32,
        dwHighDateTime: (ft >> 32) as u32,
    };
    let ok = unsafe { SetFileTime(win_handle(&f), std::ptr::null(), std::ptr::null(), &ft) };
    assert_ne!(
        ok,
        0,
        "SetFileTime 失败: {}",
        std::io::Error::last_os_error()
    );
}

#[test]
#[ignore = "需要专用 4 KiB ReFS 父目录（YUGFS_PHASE0_SANDBOX 且 fault-injection 特性），仅显式 --ignored 运行"]
fn phase0_same_length_same_time_replacement_has_new_identity_and_old_handle_isolated() {
    let sandbox = sandbox();
    let src = sandbox.path().join("src.bin");
    let replacement = sandbox.path().join("replacement.bin");
    write_pattern(&src, 16 * 1024, 51);
    write_pattern(&replacement, 16 * 1024, 52);
    let before = snapshot(&src);
    set_mtime(&replacement, before.last_write_time);
    // 保留旧对象句柄以核对对象隔离，同时允许替换路径；常规受保护句柄仅共享读会阻断替换。
    let old_handle = OpenOptions::new()
        .read(true)
        .share_mode(1 | 2 | 4)
        .custom_flags(0x0200_0000 | 0x0000_0002)
        .open(&src)
        .unwrap();
    let replacement_meta = snapshot(&replacement);
    assert_eq!(replacement_meta.logical_bytes, before.logical_bytes);
    assert_eq!(replacement_meta.last_write_time, before.last_write_time);
    assert_ne!(replacement_meta.file_id, before.file_id);
    // 原子替换路径；执行器持有旧句柄或按路径复核身份时均不得误当原文件。
    fs::rename(&replacement, &src).expect("替换路径失败");
    let replaced = snapshot(&src);
    assert_eq!(replaced.logical_bytes, before.logical_bytes);
    assert_eq!(replaced.last_write_time, before.last_write_time);
    assert_ne!(replaced.file_id, before.file_id);
    assert_eq!(
        guarded_candidate_check(&src, sandbox.path(), &before),
        Err("identity_or_metadata_changed")
    );
    assert_ne!(hash(&src), hash_handle(&old_handle));
    assert_eq!(replaced.logical_bytes, before.logical_bytes);
    assert_eq!(replaced.last_write_time, before.last_write_time);
    drop(old_handle);
    assert_eq!(fs::metadata(&src).unwrap().len(), 16 * 1024);
}

#[test]
#[ignore = "需要专用 4 KiB ReFS 父目录（YUGFS_PHASE0_SANDBOX 且 fault-injection 特性），仅显式 --ignored 运行"]
fn phase0_alternate_data_stream_and_metadata_survive_clone() {
    let sandbox = sandbox();
    let src = sandbox.path().join("src.bin");
    let dst = sandbox.path().join("dst.bin");
    let h = write_pattern(&src, 16 * 1024, 71);
    assert_eq!(write_pattern(&dst, 16 * 1024, 71), h);
    let dst_ads = sandbox.path().join("dst.bin:phase0_ads");
    fs::write(&dst_ads, b"ads-marker-phase0").unwrap();
    let before = snapshot(&dst);
    let a = share_open(&src, false).unwrap();
    let b = share_open(&dst, true).unwrap();
    yugfs_core::duplicate_range(&a, &b, 0, 0, 8192).unwrap();
    drop(a);
    drop(b);
    assert_eq!(hash(&src), h);
    assert_eq!(hash(&dst), h);
    assert_eq!(fs::read(&dst_ads).unwrap(), b"ads-marker-phase0");
    assert_eq!(snapshot(&dst), before);
}

fn hash_handle(f: &File) -> String {
    let mut f2 = f.try_clone().unwrap();
    f2.seek(SeekFrom::Start(0)).unwrap();
    let mut h = Sha256::new();
    let mut b = [0u8; 64 * 1024];
    loop {
        let n = f2.read(&mut b).unwrap();
        if n == 0 {
            break;
        }
        h.update(&b[..n]);
    }
    format!("{:x}", h.finalize())
}

#[cfg(feature = "fault-injection")]
mod fault_cases {
    use super::*;
    use yugfs_core::fault::{self, FaultKind};

    #[test]
    #[ignore = "需要专用 4 KiB ReFS 父目录（YUGFS_PHASE0_SANDBOX 且 fault-injection 特性），仅显式 --ignored 运行"]
    fn phase0_segment_fault_after_success_and_rescan_and_cancel() {
        let sandbox = sandbox();
        let src = sandbox.path().join("src.bin");
        let dst = sandbox.path().join("dst.bin");
        let h = write_pattern(&src, 16 * 1024, 61);
        write_pattern(&dst, 16 * 1024, 61);
        let meta_src = snapshot(&src);
        let meta_dst = snapshot(&dst);
        let a = share_open(&src, false).unwrap();
        let b = share_open(&dst, true).unwrap();
        let guard = fault::after("storage.duplicate_range", 1, FaultKind::DiskFull);
        let mut completed = 0usize;
        let mut failed_at = None;
        for i in 0..4u64 {
            match yugfs_core::duplicate_range(&a, &b, i * 4096, i * 4096, 4096) {
                Ok(()) => completed += 1,
                Err(e) => {
                    assert_eq!(e.code, "DISK_FULL");
                    failed_at = Some(i);
                    break;
                }
            }
        }
        drop(guard);
        drop(a);
        drop(b);
        assert_eq!(completed, 1);
        assert_eq!(failed_at, Some(1));
        assert_eq!(hash(&src), h);
        assert_eq!(hash(&dst), h);
        assert_eq!(snapshot(&src), meta_src);
        assert_eq!(snapshot(&dst), meta_dst);
        let src_m = query_mapping(&src);
        let dst_m = query_mapping(&dst);
        assert_eq!(mapping_contains_same(&src_m, &dst_m, 0), Some(true));
        assert_eq!(mapping_contains_same(&src_m, &dst_m, 1), Some(false));
        // 重扫剩余区间后继续：只提交尚未对应的分段。
        let a = share_open(&src, false).unwrap();
        let b = share_open(&dst, true).unwrap();
        for i in 1..4u64 {
            yugfs_core::duplicate_range(&a, &b, i * 4096, i * 4096, 4096).unwrap();
        }
        drop(a);
        drop(b);
        let src_m = query_mapping(&src);
        let dst_m = query_mapping(&dst);
        for i in 0..4u64 {
            assert_eq!(mapping_contains_same(&src_m, &dst_m, i), Some(true));
        }
        assert_eq!(hash(&src), h);
        assert_eq!(hash(&dst), h);
        assert_eq!(snapshot(&src), meta_src);
        assert_eq!(snapshot(&dst), meta_dst);
        // 取消在安全边界生效：第一段后取消，后续不执行。
        let dst2 = sandbox.path().join("dst2.bin");
        write_pattern(&dst2, 16 * 1024, 61);
        let meta_dst2 = snapshot(&dst2);
        let cancel = yugfs_core::CancelToken::default();
        let a = share_open(&src, false).unwrap();
        let b = share_open(&dst2, true).unwrap();
        let mut cancelled_done = 0usize;
        for i in 0..4u64 {
            if cancel.is_cancelled() {
                break;
            }
            yugfs_core::duplicate_range(&a, &b, i * 4096, i * 4096, 4096).unwrap();
            cancelled_done += 1;
            cancel.cancel();
        }
        drop(a);
        drop(b);
        assert_eq!(cancelled_done, 1);
        assert_eq!(hash(&dst2), h);
        assert_eq!(snapshot(&dst2), meta_dst2);
    }
}

#[allow(dead_code)]
fn _json_shape() -> serde_json::Value {
    json!({ "phase": 0 })
}
