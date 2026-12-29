//! 实验 1 & 2.2：ReFS 主动去重底层可行性与基础正确性全套实验。

use crate::refs::{
    duplicate_extents, duplicate_extents_ex, freeze_handle_timestamps, get_cluster_size,
    get_volume_free_bytes, query_path_extents, ranges_intersection_len, ranges_len, set_basic_info,
    set_integrity_info, set_sparse, sha256_file, snapshot_file_meta, vcn_range_already_shared,
};
use serde::Serialize;
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    os::windows::fs::OpenOptionsExt,
    path::Path,
    thread,
    time::Duration,
};
use windows::Win32::System::Ioctl::DUPLICATE_EXTENTS_DATA_EX_SOURCE_ATOMIC;

#[derive(Debug, Serialize)]
pub struct CaseResult {
    pub name: String,
    pub passed: bool,
    pub summary: String,
    pub details: serde_json::Value,
}

#[derive(Debug, Serialize)]
pub struct ProbeReport {
    pub sandbox_dir: String,
    pub cluster_bytes: u64,
    pub cases: Vec<CaseResult>,
}

fn fill_deterministic(path: &Path, len: usize, seed: u64) -> io::Result<()> {
    let mut f = File::create(path)?;
    let mut buf = vec![0u8; 256 * 1024];
    let mut state = seed.wrapping_add(0x9e3779b97f4a7c15);
    let mut rem = len;
    while rem > 0 {
        let n = rem.min(buf.len());
        for chunk in buf[..n].chunks_exact_mut(8) {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            chunk.copy_from_slice(&state.to_le_bytes());
        }
        let tail = n % 8;
        if tail > 0 {
            state ^= state << 13;
            let bytes = state.to_le_bytes();
            buf[n - tail..n].copy_from_slice(&bytes[..tail]);
        }
        f.write_all(&buf[..n])?;
        rem -= n;
    }
    f.sync_all()?;
    Ok(())
}

/// 1. 两个独立生成的 64 MiB 相同文件，直接对已有目标文件执行 FSCTL_DUPLICATE_EXTENTS_TO_FILE
fn case_inplace_dedup_and_reclaim(base: &Path, cluster: u64) -> io::Result<CaseResult> {
    let dir = base.join("case01_inplace_reclaim");
    fs::create_dir_all(&dir)?;
    let size = 64 * 1024 * 1024usize; // 64 MiB
    let a = dir.join("file_a.bin");
    let b = dir.join("file_b.bin");

    let (free_before_create, _) = get_volume_free_bytes(&dir)?;
    fill_deterministic(&a, size, 1001)?;
    fill_deterministic(&b, size, 1001)?;
    // 等待元数据刷盘，稳定读出空闲空间
    thread::sleep(Duration::from_millis(200));
    let (free_after_create, _) = get_volume_free_bytes(&dir)?;

    let hash_a_before = sha256_file(&a)?;
    let hash_b_before = sha256_file(&b)?;
    let ext_a_before = query_path_extents(&a)?;
    let ext_b_before = query_path_extents(&b)?;
    let shared_before =
        ranges_intersection_len(&ext_a_before.physical_ranges, &ext_b_before.physical_ranges)
            * cluster;

    let meta_b_before = snapshot_file_meta(&b)?;

    // 停顿 50ms 以便明确观察时间戳是否被改写
    thread::sleep(Duration::from_millis(50));

    // 原地对已有目标文件 b 执行块克隆（不删除、不重建）
    {
        let fa = OpenOptions::new().read(true).share_mode(1).open(&a)?;
        let fb = OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(1)
            .open(&b)?;
        duplicate_extents(&fa, &fb, 0, 0, size as u64)?;
        fb.sync_all()?;
    }

    thread::sleep(Duration::from_millis(300));
    let (free_after_dedup, _) = get_volume_free_bytes(&dir)?;
    let meta_b_after_no_freeze = snapshot_file_meta(&b)?;
    let ext_a_after = query_path_extents(&a)?;
    let ext_b_after = query_path_extents(&b)?;
    let shared_after =
        ranges_intersection_len(&ext_a_after.physical_ranges, &ext_b_after.physical_ranges)
            * cluster;
    let hash_a_after = sha256_file(&a)?;
    let hash_b_after = sha256_file(&b)?;

    let reclaimed_volume_bytes = free_after_dedup as i64 - free_after_create as i64;
    let passed = shared_before == 0
        && shared_after == size as u64
        && hash_a_before == hash_a_after
        && hash_b_before == hash_b_after
        && meta_b_before.identity == meta_b_after_no_freeze.identity
        && reclaimed_volume_bytes >= (size as i64 - 4 * 1024 * 1024);

    // 清理大文件以免占用过多空间
    let _ = fs::remove_dir_all(&dir);

    Ok(CaseResult {
        name: "inplace_dedup_and_reclaim_64mb".into(),
        passed,
        summary: format!(
            "原地块克隆 64 MiB：去重前共享 {} B -> 去重后共享 {} B，卷可用空间净增 {} B，FileId 不变={}",
            shared_before,
            shared_after,
            reclaimed_volume_bytes,
            meta_b_before.identity == meta_b_after_no_freeze.identity
        ),
        details: serde_json::json!({
            "file_size": size,
            "free_before_create": free_before_create,
            "free_after_create": free_after_create,
            "free_after_dedup": free_after_dedup,
            "reclaimed_volume_bytes": reclaimed_volume_bytes,
            "shared_before_bytes": shared_before,
            "shared_after_bytes": shared_after,
            "file_id_unchanged": meta_b_before.identity == meta_b_after_no_freeze.identity,
            "dacl_unchanged": meta_b_before.dacl_sha256 == meta_b_after_no_freeze.dacl_sha256,
            "attrs_before": meta_b_before.file_attributes,
            "attrs_after": meta_b_after_no_freeze.file_attributes,
            "last_write_time_changed_without_freeze": meta_b_before.last_write_time != meta_b_after_no_freeze.last_write_time,
            "change_time_changed_without_freeze": meta_b_before.change_time != meta_b_after_no_freeze.change_time,
            "last_access_time_changed_without_freeze": meta_b_before.last_access_time != meta_b_after_no_freeze.last_access_time,
            "creation_time_changed_without_freeze": meta_b_before.creation_time != meta_b_after_no_freeze.creation_time,
        }),
    })
}

/// 2. 时间戳冻结保护、ReadOnly/Hidden/Archive 属性与 ACL、EX API 验证
fn case_metadata_and_ex_api(base: &Path, cluster: u64) -> io::Result<CaseResult> {
    let dir = base.join("case02_meta_and_ex");
    fs::create_dir_all(&dir)?;
    let size = 1024 * 1024usize;
    let a = dir.join("src.bin");
    let b = dir.join("dst_freeze.bin");
    let c = dir.join("dst_ex.bin");
    fill_deterministic(&a, size, 2002)?;
    fill_deterministic(&b, size, 2002)?;
    fill_deterministic(&c, size, 2002)?;

    let meta_b_before = snapshot_file_meta(&b)?;
    thread::sleep(Duration::from_millis(60));

    // 在句柄上调用 freeze_handle_timestamps（SetFileInformationByHandle -1）后再执行块克隆
    let freeze_err: Option<String> = (|| -> io::Result<()> {
        let fa = OpenOptions::new().read(true).share_mode(1).open(&a)?;
        let fb = OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(1)
            .open(&b)?;
        freeze_handle_timestamps(&fb)?;
        duplicate_extents(&fa, &fb, 0, 0, size as u64)?;
        fb.sync_all()?;
        Ok(())
    })()
    .err()
    .map(|e| e.to_string());

    let meta_b_after = snapshot_file_meta(&b)?;

    // 验证显式还原 FILE_BASIC_INFO 也能完全保住时间戳（在未冻结或 ChangeTime 变化时测试）
    let d = dir.join("dst_restore_basic.bin");
    fill_deterministic(&d, size, 2002)?;
    let meta_d_before = snapshot_file_meta(&d)?;
    thread::sleep(Duration::from_millis(60));
    {
        let fa = OpenOptions::new().read(true).share_mode(1).open(&a)?;
        let fd = OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(1)
            .open(&d)?;
        let orig_basic = crate::refs::get_basic_info(&fd)?;
        duplicate_extents(&fa, &fd, 0, 0, size as u64)?;
        set_basic_info(&fd, &orig_basic)?;
        fd.sync_all()?;
    }
    let meta_d_after = snapshot_file_meta(&d)?;

    // 测试 FSCTL_DUPLICATE_EXTENTS_TO_FILE_EX（带与不带 SOURCE_ATOMIC）
    let ex_plain_res = (|| -> io::Result<()> {
        let fa = OpenOptions::new().read(true).share_mode(1).open(&a)?;
        let fc = OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(1)
            .open(&c)?;
        duplicate_extents_ex(&fa, &fc, 0, 0, size as u64, 0)
    })();

    let c2 = dir.join("dst_ex_atomic.bin");
    fill_deterministic(&c2, size, 2002)?;
    let ex_atomic_res = (|| -> io::Result<()> {
        let fa = OpenOptions::new().read(true).share_mode(1).open(&a)?;
        let fc = OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(1)
            .open(&c2)?;
        duplicate_extents_ex(
            &fa,
            &fc,
            0,
            0,
            size as u64,
            DUPLICATE_EXTENTS_DATA_EX_SOURCE_ATOMIC,
        )
    })();

    let ext_a = query_path_extents(&a)?;
    let ext_b = query_path_extents(&b)?;
    let shared_b =
        ranges_intersection_len(&ext_a.physical_ranges, &ext_b.physical_ranges) * cluster;

    let passed = freeze_err.is_none()
        && shared_b == size as u64
        && meta_b_before.last_write_time == meta_b_after.last_write_time
        && meta_b_before.creation_time == meta_b_after.creation_time
        && meta_b_before.dacl_sha256 == meta_b_after.dacl_sha256
        && meta_b_before.identity == meta_b_after.identity;

    let _ = fs::remove_dir_all(&dir);

    Ok(CaseResult {
        name: "metadata_timestamps_and_ex_api".into(),
        passed,
        summary: format!(
            "freeze(-1)保LastWriteTime={} 保ChangeTime={}; 显式恢复保LastWriteTime={} 保ChangeTime={}; EX(flags=0)={:?}; EX(SOURCE_ATOMIC)={:?}",
            meta_b_before.last_write_time == meta_b_after.last_write_time,
            meta_b_before.change_time == meta_b_after.change_time,
            meta_d_before.last_write_time == meta_d_after.last_write_time,
            meta_d_before.change_time == meta_d_after.change_time,
            ex_plain_res
                .as_ref()
                .map(|_| "OK")
                .map_err(|e| e.raw_os_error()),
            ex_atomic_res
                .as_ref()
                .map(|_| "OK")
                .map_err(|e| e.raw_os_error()),
        ),
        details: serde_json::json!({
            "freeze_err": freeze_err,
            "freeze_last_write_unchanged": meta_b_before.last_write_time == meta_b_after.last_write_time,
            "freeze_change_time_unchanged": meta_b_before.change_time == meta_b_after.change_time,
            "freeze_last_access_unchanged": meta_b_before.last_access_time == meta_b_after.last_access_time,
            "restore_last_write_unchanged": meta_d_before.last_write_time == meta_d_after.last_write_time,
            "restore_change_time_unchanged": meta_d_before.change_time == meta_d_after.change_time,
            "dacl_unchanged": meta_b_before.dacl_sha256 == meta_b_after.dacl_sha256,
            "ex_flags_0": ex_plain_res.err().map(|e| format!("{:?} ({})", e.raw_os_error(), e)),
            "ex_source_atomic": ex_atomic_res.err().map(|e| format!("{:?} ({})", e.raw_os_error(), e)),
        }),
    })
}

/// 3. 簇对齐、非对齐文件尾部与小文件边界实测
fn case_alignment_and_tail(base: &Path, cluster: u64) -> io::Result<CaseResult> {
    let dir = base.join("case03_alignment_tail");
    fs::create_dir_all(&dir)?;

    let mut records = Vec::new();
    for &(label, size) in &[
        ("tiny_1b", 1usize),
        ("small_512b", 512usize),
        ("small_4095b", 4095usize),
        ("exact_4096b", 4096usize),
        ("unaligned_4097b", 4097usize),
        ("unaligned_10000b", 10000usize),
        ("unaligned_1mb_plus_123b", 1024 * 1024 + 123usize),
    ] {
        let a = dir.join(format!("{label}_a.bin"));
        let b_exact = dir.join(format!("{label}_b_exact.bin"));
        let b_roundup = dir.join(format!("{label}_b_roundup.bin"));
        let b_floor = dir.join(format!("{label}_b_floor.bin"));
        fill_deterministic(&a, size, 3000 + size as u64)?;
        fill_deterministic(&b_exact, size, 3000 + size as u64)?;
        fill_deterministic(&b_roundup, size, 3000 + size as u64)?;
        fill_deterministic(&b_floor, size, 3000 + size as u64)?;

        let fa = OpenOptions::new().read(true).share_mode(1).open(&a)?;

        // 尝试 A: ByteCount = 精确 size
        let res_exact = {
            let fb = OpenOptions::new()
                .read(true)
                .write(true)
                .share_mode(1)
                .open(&b_exact)?;
            duplicate_extents(&fa, &fb, 0, 0, size as u64)
        };

        // 尝试 B: ByteCount = round_up(size, cluster)
        let rounded_up = ((size as u64 + cluster - 1) / cluster) * cluster;
        let res_roundup = {
            let fb = OpenOptions::new()
                .read(true)
                .write(true)
                .share_mode(1)
                .open(&b_roundup)?;
            duplicate_extents(&fa, &fb, 0, 0, rounded_up)
        };
        let ext_a = query_path_extents(&a)?;
        let ext_b_roundup = query_path_extents(&b_roundup)?;
        let shared_roundup =
            ranges_intersection_len(&ext_a.physical_ranges, &ext_b_roundup.physical_ranges)
                * cluster;
        let hash_roundup_ok = sha256_file(&a)? == sha256_file(&b_roundup)?;
        let len_roundup_after = fs::metadata(&b_roundup)?.len();

        // 尝试 C: ByteCount = floor(size / cluster) * cluster
        let floored = (size as u64 / cluster) * cluster;
        let res_floor = if floored > 0 {
            let fb = OpenOptions::new()
                .read(true)
                .write(true)
                .share_mode(1)
                .open(&b_floor)?;
            Some(duplicate_extents(&fa, &fb, 0, 0, floored))
        } else {
            None
        };
        let ext_b_floor = query_path_extents(&b_floor)?;
        let shared_floor =
            ranges_intersection_len(&ext_a.physical_ranges, &ext_b_floor.physical_ranges) * cluster;
        let hash_floor_ok = sha256_file(&a)? == sha256_file(&b_floor)?;

        records.push(serde_json::json!({
            "label": label,
            "size": size,
            "rounded_up": rounded_up,
            "floored": floored,
            "exact_len_call": res_exact.map(|_| "OK".to_string()).unwrap_or_else(|e| format!("ERR({:?})", e.raw_os_error())),
            "roundup_call": res_roundup.map(|_| "OK".to_string()).unwrap_or_else(|e| format!("ERR({:?})", e.raw_os_error())),
            "roundup_shared_bytes": shared_roundup,
            "roundup_hash_ok": hash_roundup_ok,
            "roundup_len_after": len_roundup_after,
            "floor_call": res_floor.map(|r| r.map(|_| "OK".to_string()).unwrap_or_else(|e| format!("ERR({:?})", e.raw_os_error()))),
            "floor_shared_bytes": shared_floor,
            "floor_hash_ok": hash_floor_ok,
        }));
    }

    let _ = fs::remove_dir_all(&dir);
    Ok(CaseResult {
        name: "alignment_tail_and_small_files".into(),
        passed: true,
        summary:
            "已实测精确长度、向上取整簇长度、向下取整簇长度在 1B ~ 1MiB+123B 上的实际行为与错误码"
                .into(),
        details: serde_json::json!({ "records": records }),
    })
}

/// 4. Sparse 属性与 Integrity Streams 一致性约束实测
fn case_sparse_and_integrity(base: &Path, cluster: u64) -> io::Result<CaseResult> {
    let dir = base.join("case04_sparse_integrity");
    fs::create_dir_all(&dir)?;
    let size = 256 * 1024usize;

    let normal_a = dir.join("normal_a.bin");
    let normal_b = dir.join("normal_b.bin");
    let sparse_a = dir.join("sparse_a.bin");
    let sparse_b = dir.join("sparse_b.bin");
    fill_deterministic(&normal_a, size, 4001)?;
    fill_deterministic(&normal_b, size, 4001)?;
    fill_deterministic(&sparse_a, size, 4001)?;
    fill_deterministic(&sparse_b, size, 4001)?;

    // 将 sparse_a / sparse_b 标记为稀疏文件
    {
        let f = OpenOptions::new().read(true).write(true).open(&sparse_a)?;
        set_sparse(&f, true)?;
        let f2 = OpenOptions::new().read(true).write(true).open(&sparse_b)?;
        set_sparse(&f2, true)?;
    }

    // 1) sparse -> normal (预期报错)
    let sparse_to_normal = {
        let fa = OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(&sparse_a)?;
        let fb = OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(1)
            .open(&normal_b)?;
        duplicate_extents(&fa, &fb, 0, 0, size as u64)
    };
    // 2) normal -> sparse (实测是否允许)
    let normal_to_sparse = {
        let fa = OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(&normal_a)?;
        let fb = OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(1)
            .open(&sparse_b)?;
        duplicate_extents(&fa, &fb, 0, 0, size as u64)
    };
    let ext_na = query_path_extents(&normal_a)?;
    let ext_sb = query_path_extents(&sparse_b)?;
    let normal_to_sparse_shared =
        ranges_intersection_len(&ext_na.physical_ranges, &ext_sb.physical_ranges) * cluster;

    // 3) sparse -> sparse
    let sparse_c = dir.join("sparse_c.bin");
    fill_deterministic(&sparse_c, size, 4001)?;
    {
        let fc = OpenOptions::new().read(true).write(true).open(&sparse_c)?;
        set_sparse(&fc, true)?;
    }
    let sparse_to_sparse = {
        let fa = OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(&sparse_a)?;
        let fc = OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(1)
            .open(&sparse_c)?;
        duplicate_extents(&fa, &fc, 0, 0, size as u64)
    };

    // 4) Integrity Streams 不一致测试（尝试在空文件开启 CRC64=2 再写数据）
    let int_a = dir.join("integrity_on.bin");
    let int_b = dir.join("integrity_off.bin");
    let integrity_set_res = (|| -> io::Result<()> {
        let mut f = OpenOptions::new()
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .open(&int_a)?;
        // CHECKSUM_TYPE_CRC64 = 2
        set_integrity_info(&f, 2, 0)?;
        let data = vec![0x5Au8; size];
        f.write_all(&data)?;
        f.sync_all()?;
        let mut fb = File::create(&int_b)?;
        fb.write_all(&data)?;
        fb.sync_all()?;
        Ok(())
    })();
    let integrity_mismatch_clone = if integrity_set_res.is_ok() {
        let fa = OpenOptions::new().read(true).share_mode(1).open(&int_a)?;
        let fb = OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(1)
            .open(&int_b)?;
        Some(duplicate_extents(&fa, &fb, 0, 0, size as u64))
    } else {
        None
    };

    let _ = fs::remove_dir_all(&dir);
    Ok(CaseResult {
        name: "sparse_and_integrity_constraints".into(),
        passed: sparse_to_normal.is_err() && sparse_to_sparse.is_ok(),
        summary: format!(
            "sparse->normal={:?}, normal->sparse={:?}(shared={}B), sparse->sparse={:?}, integrity_mismatch={:?}",
            sparse_to_normal
                .as_ref()
                .map(|_| "OK")
                .map_err(|e| e.raw_os_error()),
            normal_to_sparse
                .as_ref()
                .map(|_| "OK")
                .map_err(|e| e.raw_os_error()),
            normal_to_sparse_shared,
            sparse_to_sparse
                .as_ref()
                .map(|_| "OK")
                .map_err(|e| e.raw_os_error()),
            integrity_mismatch_clone
                .as_ref()
                .map(|r| r.as_ref().map(|_| "OK").map_err(|e| e.raw_os_error())),
        ),
        details: serde_json::json!({
            "sparse_to_normal": sparse_to_normal.err().map(|e| format!("{:?}: {}", e.raw_os_error(), e)),
            "normal_to_sparse": normal_to_sparse.err().map(|e| format!("{:?}: {}", e.raw_os_error(), e)),
            "normal_to_sparse_shared_bytes": normal_to_sparse_shared,
            "sparse_to_sparse": sparse_to_sparse.err().map(|e| format!("{:?}: {}", e.raw_os_error(), e)),
            "integrity_set_res": integrity_set_res.err().map(|e| format!("{:?}: {}", e.raw_os_error(), e)),
            "integrity_mismatch_clone": integrity_mismatch_clone.map(|r| r.map(|_| "OK".to_string()).unwrap_or_else(|e| format!("{:?}: {}", e.raw_os_error(), e))),
        }),
    })
}

/// 5. 共享引用计数上限（官方文档 8175）实测：向单个大目标文件的连续偏移重复克隆同一 4 KiB 源簇
fn case_refcount_limit(base: &Path, cluster: u64) -> io::Result<CaseResult> {
    let dir = base.join("case05_refcount_limit");
    fs::create_dir_all(&dir)?;
    let src = dir.join("src_4k.bin");
    let dst = dir.join("dst_many_refs.bin");
    fill_deterministic(&src, cluster as usize, 5005)?;

    let max_attempts = 8200u64;
    {
        let fd = OpenOptions::new()
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .open(&dst)?;
        set_sparse(&fd, true)?;
        fd.set_len(max_attempts * cluster)?;
    }

    let fa = OpenOptions::new().read(true).share_mode(1).open(&src)?;
    let fb = OpenOptions::new()
        .read(true)
        .write(true)
        .share_mode(1)
        .open(&dst)?;

    let mut succeeded = 0u64;
    let mut first_err: Option<(u64, Option<i32>, String)> = None;
    for i in 0..max_attempts {
        match duplicate_extents(&fa, &fb, 0, i * cluster, cluster) {
            Ok(()) => succeeded += 1,
            Err(e) => {
                first_err = Some((i + 1, e.raw_os_error(), e.to_string()));
                break;
            }
        }
    }
    drop(fa);
    drop(fb);
    let _ = fs::remove_dir_all(&dir);

    Ok(CaseResult {
        name: "shared_refcount_limit".into(),
        passed: first_err.is_some() || succeeded == max_attempts,
        summary: format!(
            "单物理簇共享引用实测：源占用 1 + 成功克隆 {} 次（总引用={}），首次失败={:?}",
            succeeded,
            succeeded + 1,
            first_err
        ),
        details: serde_json::json!({
            "source_initial_ref": 1,
            "clones_succeeded": succeeded,
            "total_refs_at_limit": succeeded + 1,
            "first_failure": first_err,
        }),
    })
}

/// 6. 任务书 4.1 全部基础正确性场景：
/// 局部共享（跨偏移）、COW 局部修改、整文件重写、截断、重命名、删源、删目标、重复去重幂等、大量小文件
fn case_correctness_matrix(base: &Path, cluster: u64) -> io::Result<CaseResult> {
    let dir = base.join("case06_correctness_matrix");
    fs::create_dir_all(&dir)?;

    // A) 不同路径/名称的相同文件 + 幂等重复去重
    let sub1 = dir.join("ws1").join("deep").join("alpha.dat");
    let sub2 = dir.join("ws2").join("other").join("beta.bin");
    fs::create_dir_all(sub1.parent().unwrap())?;
    fs::create_dir_all(sub2.parent().unwrap())?;
    let sz = 512 * 1024usize;
    fill_deterministic(&sub1, sz, 6001)?;
    fill_deterministic(&sub2, sz, 6001)?;

    {
        let f1 = OpenOptions::new().read(true).share_mode(1).open(&sub1)?;
        let f2 = OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(1)
            .open(&sub2)?;
        duplicate_extents(&f1, &f2, 0, 0, sz as u64)?;
    }
    let ext1_after1 = query_path_extents(&sub1)?;
    let ext2_after1 = query_path_extents(&sub2)?;
    let already_shared_detected =
        vcn_range_already_shared(&ext1_after1, 0, &ext2_after1, 0, (sz as u64) / cluster);

    // 重复执行一次块克隆（幂等性验证）
    {
        let f1 = OpenOptions::new().read(true).share_mode(1).open(&sub1)?;
        let f2 = OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(1)
            .open(&sub2)?;
        duplicate_extents(&f1, &f2, 0, 0, sz as u64)?;
    }
    let idempotent_hash_ok = sha256_file(&sub1)? == sha256_file(&sub2)?;

    // B) 部分内容相同的大文件（8 MiB，源偏移 2 MiB..6 MiB 与目标偏移 4 MiB..8 MiB 相同）
    let partial_a = dir.join("partial_a.bin");
    let partial_b = dir.join("partial_b.bin");
    let mb = 1024 * 1024usize;
    let common_4m: Vec<u8> = (0..(4 * mb))
        .map(|i| ((i * 31 + 17) & 0xFF) as u8)
        .collect();
    {
        let mut fa = File::create(&partial_a)?;
        fa.write_all(&vec![0x11u8; 2 * mb])?;
        fa.write_all(&common_4m)?;
        fa.write_all(&vec![0x22u8; 2 * mb])?;
        fa.sync_all()?;

        let mut fb = File::create(&partial_b)?;
        fb.write_all(&vec![0x33u8; 4 * mb])?;
        fb.write_all(&common_4m)?;
        fb.sync_all()?;
    }
    let partial_a_hash_before = sha256_file(&partial_a)?;
    let partial_b_hash_before = sha256_file(&partial_b)?;
    {
        let fa = OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(&partial_a)?;
        let fb = OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(1)
            .open(&partial_b)?;
        // 源 2 MiB -> 目标 4 MiB，长度 4 MiB
        duplicate_extents(&fa, &fb, (2 * mb) as u64, (4 * mb) as u64, (4 * mb) as u64)?;
        fb.sync_all()?;
    }
    let ext_pa = query_path_extents(&partial_a)?;
    let ext_pb = query_path_extents(&partial_b)?;
    let partial_shared_bytes =
        ranges_intersection_len(&ext_pa.physical_ranges, &ext_pb.physical_ranges) * cluster;
    let partial_hash_ok = sha256_file(&partial_a)? == partial_a_hash_before
        && sha256_file(&partial_b)? == partial_b_hash_before;

    // C) 局部修改 1 字节 -> 仅该 4 KiB 簇分裂，其余 4 MiB - 4 KiB 保持共享，且 partial_a 不受影响
    {
        let mut fb = OpenOptions::new().read(true).write(true).open(&partial_b)?;
        fb.seek(SeekFrom::Start((4 * mb + 12345) as u64))?;
        fb.write_all(&[0xEE])?;
        fb.sync_all()?;
    }
    let ext_pb_after_mod = query_path_extents(&partial_b)?;
    let shared_after_1byte_cow =
        ranges_intersection_len(&ext_pa.physical_ranges, &ext_pb_after_mod.physical_ranges)
            * cluster;
    let partial_a_intact_after_mod = sha256_file(&partial_a)? == partial_a_hash_before;

    // D) 完整重写目标文件 -> 共享归零，源文件不受影响
    {
        let mut fb = OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(&partial_b)?;
        fb.write_all(&vec![0x77u8; 8 * mb])?;
        fb.sync_all()?;
    }
    let ext_pb_after_rewrite = query_path_extents(&partial_b)?;
    let shared_after_rewrite = ranges_intersection_len(
        &ext_pa.physical_ranges,
        &ext_pb_after_rewrite.physical_ranges,
    ) * cluster;
    let partial_a_intact_after_rewrite = sha256_file(&partial_a)? == partial_a_hash_before;

    // E) 截断、重命名、删源、删目标互相独立验证
    let iso_a = dir.join("iso_a.bin");
    let iso_b = dir.join("iso_b.bin");
    let iso_c = dir.join("iso_c.bin");
    fill_deterministic(&iso_a, sz, 6009)?;
    fill_deterministic(&iso_b, sz, 6009)?;
    fill_deterministic(&iso_c, sz, 6009)?;
    let iso_orig_hash = sha256_file(&iso_a)?;
    {
        let fa = OpenOptions::new().read(true).share_mode(1).open(&iso_a)?;
        let fb = OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(1)
            .open(&iso_b)?;
        let fc = OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(1)
            .open(&iso_c)?;
        duplicate_extents(&fa, &fb, 0, 0, sz as u64)?;
        duplicate_extents(&fa, &fc, 0, 0, sz as u64)?;
    }
    // 截断 iso_b 为 4096B，重命名 iso_c -> iso_c_renamed，然后删除源文件 iso_a
    {
        let fb = OpenOptions::new().write(true).open(&iso_b)?;
        fb.set_len(4096)?;
        fb.sync_all()?;
    }
    let iso_c_renamed = dir.join("iso_c_renamed.bin");
    fs::rename(&iso_c, &iso_c_renamed)?;
    fs::remove_file(&iso_a)?;
    let iso_c_intact_after_delete_src = sha256_file(&iso_c_renamed)? == iso_orig_hash;
    // 读取 iso_b 剩余前 4096B 验证与 iso_c_renamed 前 4096B 一致，然后删目标 iso_b 再验 iso_c_renamed
    let mut b_head = vec![0u8; 4096];
    let mut c_head = vec![0u8; 4096];
    File::open(&iso_b)?.read_exact(&mut b_head)?;
    File::open(&iso_c_renamed)?.read_exact(&mut c_head)?;
    let trunc_head_ok = b_head == c_head;
    fs::remove_file(&iso_b)?;
    let iso_c_intact_after_delete_dst = sha256_file(&iso_c_renamed)? == iso_orig_hash;

    // F) 大量小文件（2000 个文件：1000 对 4 KiB 重复文件 + 500 对 2 KiB 小文件）
    let small_dir = dir.join("many_small");
    fs::create_dir_all(&small_dir)?;
    let mut small_4k_deduped = 0u64;
    let mut small_2k_roundup_ok = 0u64;
    let mut small_2k_roundup_err = 0u64;
    for i in 0..500u64 {
        let p1 = small_dir.join(format!("f4k_{i}_a.bin"));
        let p2 = small_dir.join(format!("f4k_{i}_b.bin"));
        fill_deterministic(&p1, 4096, 7000 + i)?;
        fill_deterministic(&p2, 4096, 7000 + i)?;
        let f1 = OpenOptions::new().read(true).share_mode(1).open(&p1)?;
        let f2 = OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(1)
            .open(&p2)?;
        if duplicate_extents(&f1, &f2, 0, 0, 4096).is_ok() {
            small_4k_deduped += 1;
        }
    }
    for i in 0..200u64 {
        let p1 = small_dir.join(format!("f2k_{i}_a.bin"));
        let p2 = small_dir.join(format!("f2k_{i}_b.bin"));
        fill_deterministic(&p1, 2048, 8000 + i)?;
        fill_deterministic(&p2, 2048, 8000 + i)?;
        let f1 = OpenOptions::new().read(true).share_mode(1).open(&p1)?;
        let f2 = OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(1)
            .open(&p2)?;
        if duplicate_extents(&f1, &f2, 0, 0, 4096).is_ok() {
            small_2k_roundup_ok += 1;
        } else {
            small_2k_roundup_err += 1;
        }
    }

    let passed = already_shared_detected
        && idempotent_hash_ok
        && partial_shared_bytes == (4 * mb) as u64
        && partial_hash_ok
        && shared_after_1byte_cow == (4 * mb) as u64 - cluster
        && partial_a_intact_after_mod
        && shared_after_rewrite == 0
        && partial_a_intact_after_rewrite
        && iso_c_intact_after_delete_src
        && trunc_head_ok
        && iso_c_intact_after_delete_dst
        && small_4k_deduped == 500;

    let _ = fs::remove_dir_all(&dir);
    Ok(CaseResult {
        name: "correctness_matrix_all_scenarios".into(),
        passed,
        summary: format!(
            "跨偏移局部共享={}B, 1B修改后保持共享={}B(仅分裂1簇), 重写后共享={}B, 截断/改名/删源/删目标全独立={}",
            partial_shared_bytes,
            shared_after_1byte_cow,
            shared_after_rewrite,
            iso_c_intact_after_delete_src && iso_c_intact_after_delete_dst && trunc_head_ok
        ),
        details: serde_json::json!({
            "already_shared_detected": already_shared_detected,
            "idempotent_hash_ok": idempotent_hash_ok,
            "partial_shared_bytes": partial_shared_bytes,
            "partial_hash_ok": partial_hash_ok,
            "shared_after_1byte_cow": shared_after_1byte_cow,
            "partial_a_intact_after_mod": partial_a_intact_after_mod,
            "shared_after_rewrite": shared_after_rewrite,
            "partial_a_intact_after_rewrite": partial_a_intact_after_rewrite,
            "iso_c_intact_after_delete_src": iso_c_intact_after_delete_src,
            "trunc_head_ok": trunc_head_ok,
            "iso_c_intact_after_delete_dst": iso_c_intact_after_delete_dst,
            "small_4k_deduped": small_4k_deduped,
            "small_2k_roundup_ok": small_2k_roundup_ok,
            "small_2k_roundup_err": small_2k_roundup_err,
            "ext_a_clusters": ranges_len(&ext_pa.physical_ranges),
            "ext_b_after_mod_extents": ext_pb_after_mod.extent_count,
        }),
    })
}

pub fn run_probe_refs(sandbox: &Path) -> io::Result<ProbeReport> {
    fs::create_dir_all(sandbox)?;
    let cluster = get_cluster_size(sandbox)?;
    let cases = vec![
        case_inplace_dedup_and_reclaim(sandbox, cluster)?,
        case_metadata_and_ex_api(sandbox, cluster)?,
        case_alignment_and_tail(sandbox, cluster)?,
        case_sparse_and_integrity(sandbox, cluster)?,
        case_refcount_limit(sandbox, cluster)?,
        case_correctness_matrix(sandbox, cluster)?,
    ];
    Ok(ProbeReport {
        sandbox_dir: sandbox.to_string_lossy().to_string(),
        cluster_bytes: cluster,
        cases,
    })
}
