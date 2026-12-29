//! 三种候选去重方案（整文件 / 固定块 / CDC）的精确物理簇分析、执行与增量索引实验引擎。
//!
//! 严格区分：
//! 1. 逻辑重复字节（含已经物理共享的 COW 副本）
//! 2. 已物理共享字节（通过 FSCTL_GET_RETRIEVAL_POINTERS 实测 LCN 重合）
//! 3. 实际可新回收物理字节（当前映射到不同 LCN、执行块克隆后可真正释放的簇）

use crate::refs::{
    FileExtents, FileIdentity, duplicate_extents, files_equal_bytes, freeze_handle_timestamps,
    get_basic_info, get_cluster_size, get_file_id, get_volume_free_bytes, query_file_extents,
    sample_process_resources, sweep_cluster_sharing, vcn_range_already_shared, vcn_to_lcn,
};
use rusqlite::{Connection, params};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    fs::{File, OpenOptions},
    io::{self, Read, Seek, SeekFrom},
    os::windows::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    time::Instant,
};
use walkdir::WalkDir;

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct ScannedFile {
    pub path: PathBuf,
    pub identity: FileIdentity,
    pub size: u64,
    pub last_write_time: i64,
    pub change_time: i64,
    pub is_sparse: bool,
    pub extents: FileExtents,
}

#[derive(Debug, Clone, Serialize)]
pub struct ExtentDistribution {
    pub total_files: u64,
    pub files_with_extents: u64,
    pub total_extents: u64,
    pub avg_extents_per_file: f64,
    pub p50_extents: u64,
    pub p95_extents: u64,
    pub p99_extents: u64,
    pub max_extents: u64,
    pub multi_extent_files: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct PhysicalBaseline {
    pub cluster_bytes: u64,
    pub scanned_files: u64,
    pub hardlink_deduped_files: u64,
    pub skipped_reparse_or_unreadable: u64,
    pub total_logical_bytes: u64,
    pub total_allocated_bytes: u64,
    pub unique_physical_bytes: u64,
    pub shared_physical_bytes: u64,
    pub deduped_physical_bytes: u64,
    pub unallocated_or_delayed_bytes: u64,
    pub volume_free_bytes: u64,
    pub scan_ms: u128,
    pub extent_dist: ExtentDistribution,
}

#[derive(Debug, Clone, Serialize)]
pub struct SchemeAResult {
    pub candidate_size_groups: u64,
    pub candidate_files: u64,
    pub skipped_already_shared_files: u64,
    pub fast_fp_read_bytes: u64,
    pub full_hash_files: u64,
    pub full_hash_read_bytes: u64,
    pub duplicate_groups: u64,
    pub duplicate_files_excess: u64,
    pub logical_duplicate_bytes: u64,
    pub already_physically_shared_bytes: u64,
    pub reclaimable_physical_aligned_bytes: u64,
    pub reclaimable_physical_with_tail_cluster_bytes: u64,
    pub unaligned_tail_loss_bytes: u64,
    pub small_files_under_cluster_dup_bytes: u64,
    pub prefilter_ms: u128,
    pub hash_ms: u128,
    pub clone_ms: u128,
    pub total_ms: u128,
    pub executed: bool,
    pub cloned_files: u64,
    pub cloned_bytes: u64,
    pub clone_skipped_busy_or_err: u64,
    pub user_cpu_ms: f64,
    pub kernel_cpu_ms: f64,
    pub peak_working_set_bytes: u64,
    pub top_dup_extensions: Vec<(String, u64, u64)>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SchemeBResult {
    pub block_size: u64,
    pub eligible_files: u64,
    pub total_blocks_hashed: u64,
    pub unique_block_hashes: u64,
    pub estimated_index_bytes: u64,
    pub read_bytes: u64,
    pub logical_duplicate_bytes: u64,
    pub already_physically_shared_bytes: u64,
    pub reclaimable_physical_bytes: u64,
    pub extra_over_scheme_a_reclaimable_bytes: i64,
    pub hash_ms: u128,
    pub clone_ms: u128,
    pub total_ms: u128,
    pub executed: bool,
    pub clone_ioctls: u64,
    pub cloned_bytes: u64,
    pub clone_errors: u64,
    pub user_cpu_ms: f64,
    pub kernel_cpu_ms: f64,
    pub peak_working_set_bytes: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct SchemeCResult {
    pub min_chunk: usize,
    pub target_chunk: usize,
    pub max_chunk: usize,
    pub min_file_cutoff: u64,
    pub eligible_files: u64,
    pub read_bytes: u64,
    pub total_chunks: u64,
    pub unique_chunks: u64,
    pub estimated_index_bytes: u64,
    /// 忽略 ReFS 簇对齐时的理论总去重字节（类似 LayerFS CAS 口径）
    pub theoretical_dup_bytes_ignoring_alignment: u64,
    /// 忽略对齐限制，但排除已物理共享簇后的理论新可去重字节
    pub theoretical_new_reclaimable_ignoring_alignment: u64,
    /// 受 ReFS 4 KiB 簇对齐限制：命中块中相位相同 (src_off%4096 == dst_off%4096) 的次数
    pub phase_matched_hits: u64,
    /// 命中块中相位不同的次数（无法直接块克隆）
    pub phase_mismatched_hits: u64,
    /// 受 ReFS 4 KiB 簇对齐约束后，实际可通过 FSCTL_DUPLICATE_EXTENTS_TO_FILE 复用的新物理字节
    pub refs_aligned_actually_reclaimable_bytes: u64,
    /// 变体：4 KiB 对齐切点 CDC（只在 4 KiB 边界切块）的新可回收物理字节
    pub aligned4k_cdc_total_chunks: u64,
    pub aligned4k_cdc_reclaimable_bytes: u64,
    pub aligned4k_cdc_ms: u128,
    pub standard_cdc_ms: u128,
    pub user_cpu_ms: f64,
    pub kernel_cpu_ms: f64,
    pub peak_working_set_bytes: u64,
}

#[derive(Debug, Serialize)]
pub struct AnalyzeReport {
    pub roots: Vec<String>,
    pub baseline_before: PhysicalBaseline,
    pub scheme_a: SchemeAResult,
    pub scheme_b_list: Vec<SchemeBResult>,
    pub scheme_c: Option<SchemeCResult>,
    pub baseline_after: Option<PhysicalBaseline>,
    pub post_dedup_volume_reclaimed_bytes: Option<i64>,
}

fn percentile(sorted: &[u64], pct: f64) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let idx = ((sorted.len() as f64 - 1.0) * pct / 100.0).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

pub fn scan_inventory(roots: &[PathBuf]) -> io::Result<(Vec<ScannedFile>, PhysicalBaseline)> {
    let t0 = Instant::now();
    let cluster = get_cluster_size(&roots[0])?;
    let (volume_free_bytes, _) = get_volume_free_bytes(&roots[0])?;

    let mut files = Vec::new();
    let mut seen_ids: HashSet<FileIdentity> = HashSet::new();
    let mut hardlink_deduped = 0u64;
    let mut skipped = 0u64;
    let mut total_logical = 0u64;
    let mut total_allocated = 0u64;
    let mut total_unalloc_clusters = 0u64;
    let mut per_vol_ranges: HashMap<u64, Vec<(u64, u64)>> = HashMap::new();
    let mut extent_counts: Vec<u64> = Vec::new();

    for root in roots {
        for entry in WalkDir::new(root).follow_links(false) {
            let entry = match entry {
                Ok(e) => e,
                Err(_) => {
                    skipped += 1;
                    continue;
                }
            };
            if entry.file_type().is_symlink() {
                skipped += 1;
                continue;
            }
            if !entry.file_type().is_file() {
                continue;
            }
            let path = entry.path();
            let f = match OpenOptions::new().read(true).share_mode(0x7).open(path) {
                Ok(f) => f,
                Err(_) => {
                    skipped += 1;
                    continue;
                }
            };
            let basic = match get_basic_info(&f) {
                Ok(b) => b,
                Err(_) => {
                    skipped += 1;
                    continue;
                }
            };
            // 跳过重解析点（Junction/Symlink）
            if (basic.FileAttributes & 0x400) != 0 {
                skipped += 1;
                continue;
            }
            let identity = match get_file_id(&f) {
                Ok(id) => id,
                Err(_) => {
                    skipped += 1;
                    continue;
                }
            };
            if !seen_ids.insert(identity) {
                hardlink_deduped += 1;
                continue;
            }
            let extents = match query_file_extents(&f) {
                Ok(e) => e,
                Err(_) => {
                    skipped += 1;
                    continue;
                }
            };
            total_logical += extents.logical_bytes;
            total_allocated += extents.allocated_bytes;
            total_unalloc_clusters += extents.unallocated_or_delayed_clusters;
            if !extents.physical_ranges.is_empty() {
                per_vol_ranges
                    .entry(identity.volume_serial)
                    .or_default()
                    .extend_from_slice(&extents.physical_ranges);
                extent_counts.push(extents.extent_count);
            }
            files.push(ScannedFile {
                path: path.to_path_buf(),
                identity,
                size: extents.logical_bytes,
                last_write_time: basic.LastWriteTime,
                change_time: basic.ChangeTime,
                is_sparse: (basic.FileAttributes & 0x200) != 0,
                extents,
            });
        }
    }

    let (unique_clusters, shared_clusters) = sweep_cluster_sharing(&per_vol_ranges);
    extent_counts.sort_unstable();
    let total_extents: u64 = extent_counts.iter().sum();
    let files_with_extents = extent_counts.len() as u64;
    let multi_extent_files = extent_counts.iter().filter(|&&c| c > 1).count() as u64;

    let baseline = PhysicalBaseline {
        cluster_bytes: cluster,
        scanned_files: files.len() as u64,
        hardlink_deduped_files: hardlink_deduped,
        skipped_reparse_or_unreadable: skipped,
        total_logical_bytes: total_logical,
        total_allocated_bytes: total_allocated,
        unique_physical_bytes: unique_clusters * cluster,
        shared_physical_bytes: shared_clusters * cluster,
        deduped_physical_bytes: (unique_clusters + shared_clusters) * cluster,
        unallocated_or_delayed_bytes: total_unalloc_clusters * cluster,
        volume_free_bytes,
        scan_ms: t0.elapsed().as_millis(),
        extent_dist: ExtentDistribution {
            total_files: files.len() as u64,
            files_with_extents,
            total_extents,
            avg_extents_per_file: if files_with_extents > 0 {
                total_extents as f64 / files_with_extents as f64
            } else {
                0.0
            },
            p50_extents: percentile(&extent_counts, 50.0),
            p95_extents: percentile(&extent_counts, 95.0),
            p99_extents: percentile(&extent_counts, 99.0),
            max_extents: extent_counts.last().copied().unwrap_or(0),
            multi_extent_files,
        },
    };

    Ok((files, baseline))
}

fn fast_fingerprint(path: &Path, size: u64) -> io::Result<([u8; 32], u64)> {
    let mut f = OpenOptions::new().read(true).share_mode(0x7).open(path)?;
    let mut hasher = Sha256::new();
    let mut read_bytes = 0u64;
    if size <= 8192 {
        let mut buf = vec![0u8; size as usize];
        f.read_exact(&mut buf)?;
        hasher.update(&buf);
        read_bytes += size;
    } else {
        let mut head = [0u8; 4096];
        f.read_exact(&mut head)?;
        hasher.update(&head);
        f.seek(SeekFrom::End(-4096))?;
        let mut tail = [0u8; 4096];
        f.read_exact(&mut tail)?;
        hasher.update(&tail);
        read_bytes += 8192;
    }
    Ok((hasher.finalize().into(), read_bytes))
}

fn full_sha256_path(path: &Path) -> io::Result<([u8; 32], u64)> {
    let mut f = OpenOptions::new().read(true).share_mode(0x7).open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    let mut total = 0u64;
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total += n as u64;
    }
    Ok((hasher.finalize().into(), total))
}

fn clone_whole_file_safe(
    src_path: &Path,
    dst_path: &Path,
    expected_len: u64,
    cluster: u64,
    include_tail_cluster: bool,
) -> io::Result<u64> {
    let mut fa = OpenOptions::new().read(true).share_mode(1).open(src_path)?;
    let mut fb = OpenOptions::new()
        .read(true)
        .write(true)
        .share_mode(1)
        .open(dst_path)?;
    if fa.metadata()?.len() != expected_len || fb.metadata()?.len() != expected_len {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "长度已变化"));
    }
    if !files_equal_bytes(&mut fa, &mut fb, expected_len)? {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "内容已变化"));
    }
    freeze_handle_timestamps(&fb)?;
    let clone_len = if include_tail_cluster {
        ((expected_len + cluster - 1) / cluster) * cluster
    } else {
        (expected_len / cluster) * cluster
    };
    if clone_len == 0 {
        return Ok(0);
    }
    let mut off = 0u64;
    let step_max = 1024 * 1024 * 1024u64; // 1 GiB (< 4 GiB 限制)
    while off < clone_len {
        let chunk = (clone_len - off).min(step_max);
        duplicate_extents(&fa, &fb, off, off, chunk)?;
        off += chunk;
    }
    Ok(clone_len)
}

/// 方案 A：整文件去重（支持仅分析或实际执行）
pub fn run_scheme_a(
    files: &[ScannedFile],
    cluster: u64,
    execute: bool,
    include_tail_cluster: bool,
) -> SchemeAResult {
    let r0 = sample_process_resources();
    let t_total = Instant::now();
    let t_pre = Instant::now();

    // 按大小分组
    let mut by_size: HashMap<u64, Vec<usize>> = HashMap::new();
    for (idx, f) in files.iter().enumerate() {
        if f.size > 0 {
            by_size.entry(f.size).or_default().push(idx);
        }
    }

    let mut candidate_size_groups = 0u64;
    let mut candidate_files = 0u64;
    let mut skipped_already_shared_files = 0u64;
    let mut small_files_under_cluster_dup_bytes = 0u64;

    let mut prefiltered_groups: Vec<(u64, Vec<usize>)> = Vec::new();
    for (size, idxs) in by_size {
        if idxs.len() < 2 {
            continue;
        }
        candidate_size_groups += 1;
        candidate_files += idxs.len() as u64;
        prefiltered_groups.push((size, idxs));
    }
    let prefilter_ms = t_pre.elapsed().as_millis();

    let t_hash = Instant::now();
    let mut fast_fp_read_bytes = 0u64;
    let mut full_hash_files = 0u64;
    let mut full_hash_read_bytes = 0u64;
    let mut duplicate_groups = 0u64;
    let mut duplicate_files_excess = 0u64;
    let mut logical_duplicate_bytes = 0u64;
    let mut already_physically_shared_bytes = 0u64;
    let mut reclaimable_physical_aligned_bytes = 0u64;
    let mut reclaimable_physical_with_tail_cluster_bytes = 0u64;
    let mut unaligned_tail_loss_bytes = 0u64;

    // 统计可回收空间按扩展名分布
    let mut ext_reclaim_map: HashMap<String, (u64, u64)> = HashMap::new();
    // 记录待执行克隆任务：(src_idx, dst_idx, size)
    let mut clone_jobs: Vec<(usize, usize, u64)> = Vec::new();

    for (size, idxs) in prefiltered_groups {
        // 先按物理簇集合分组：如果整组所有文件物理簇完全相同，直接知道已物理共享，省去全量哈希？
        // 注意：为准确统计 logical_duplicate_bytes，先按 fast_fp 分组（同 LCN 的文件只需算 1 次指纹！）
        let mut by_fast: HashMap<[u8; 32], Vec<usize>> = HashMap::new();
        // 利用物理簇缓存避免重复读已经共享同一组物理簇的文件
        let mut lcn_fp_cache: HashMap<&[(u64, u64)], [u8; 32]> = HashMap::new();
        for idx in idxs {
            let f = &files[idx];
            let fully_mapped = !f.extents.physical_ranges.is_empty()
                && f.extents.unallocated_or_delayed_clusters == 0;
            if fully_mapped {
                if let Some(&cached_fp) = lcn_fp_cache.get(f.extents.physical_ranges.as_slice()) {
                    by_fast.entry(cached_fp).or_default().push(idx);
                    skipped_already_shared_files += 1;
                    continue;
                }
            }
            if let Ok((fp, rb)) = fast_fingerprint(&f.path, size) {
                fast_fp_read_bytes += rb;
                if fully_mapped {
                    lcn_fp_cache.insert(f.extents.physical_ranges.as_slice(), fp);
                }
                by_fast.entry(fp).or_default().push(idx);
            }
        }

        for (_, fast_group) in by_fast {
            if fast_group.len() < 2 {
                continue;
            }
            let mut by_sha: HashMap<[u8; 32], Vec<usize>> = HashMap::new();
            let mut lcn_sha_cache: HashMap<&[(u64, u64)], [u8; 32]> = HashMap::new();
            for idx in fast_group {
                let f = &files[idx];
                let fully_mapped = !f.extents.physical_ranges.is_empty()
                    && f.extents.unallocated_or_delayed_clusters == 0;
                if fully_mapped {
                    if let Some(&cached_sha) =
                        lcn_sha_cache.get(f.extents.physical_ranges.as_slice())
                    {
                        by_sha.entry(cached_sha).or_default().push(idx);
                        continue;
                    }
                }
                if let Ok((sha, rb)) = full_sha256_path(&f.path) {
                    full_hash_files += 1;
                    full_hash_read_bytes += rb;
                    if fully_mapped {
                        lcn_sha_cache.insert(f.extents.physical_ranges.as_slice(), sha);
                    }
                    by_sha.entry(sha).or_default().push(idx);
                }
            }

            for (_, dup_group) in by_sha {
                if dup_group.len() < 2 {
                    continue;
                }
                duplicate_groups += 1;
                let excess = (dup_group.len() - 1) as u64;
                duplicate_files_excess += excess;
                logical_duplicate_bytes += excess * size;
                if size < cluster {
                    small_files_under_cluster_dup_bytes += excess * size;
                }

                // 选第 1 个非稀疏文件（若全稀疏则第 1 个）作为主本
                let master_pos = dup_group
                    .iter()
                    .position(|&i| !files[i].is_sparse)
                    .unwrap_or(0);
                let master_idx = dup_group[master_pos];
                let master = &files[master_idx];

                // 精确按物理簇去重统计：同一个组内可能有多个不同物理副本（每个副本自身已被多个 COW 文件共享）
                // 将主本的物理簇加入 canonical_clusters，其他文件每出现一个不在 canonical_clusters 中的物理簇，
                // 在去重后就会被释放（并且按物理簇去重，防止多个 COW 共享同一旧副本被重复计入！）
                let mut seen_distinct_cluster_sets: HashSet<Vec<(u64, u64)>> = HashSet::new();
                seen_distinct_cluster_sets.insert(master.extents.physical_ranges.clone());

                let aligned_clusters = size / cluster;
                let total_clusters = (size + cluster - 1) / cluster;
                let ext_label = master
                    .path
                    .extension()
                    .and_then(|s| s.to_str())
                    .map(|s| format!(".{}", s.to_ascii_lowercase()))
                    .unwrap_or_else(|| "<no-ext>".to_string());

                for (pos, &idx) in dup_group.iter().enumerate() {
                    if pos == master_pos {
                        continue;
                    }
                    let f = &files[idx];
                    if f.extents.physical_ranges.is_empty()
                        && f.extents.unallocated_or_delayed_clusters == 0
                    {
                        continue;
                    }
                    // 检查是否已经与 master 共享所有对齐簇（延迟分配 lcn<0 视为尚未共享）
                    let all_aligned_shared = aligned_clusters > 0
                        && vcn_range_already_shared(
                            &master.extents,
                            0,
                            &f.extents,
                            0,
                            aligned_clusters,
                        );
                    let all_with_tail_shared =
                        vcn_range_already_shared(&master.extents, 0, &f.extents, 0, total_clusters);

                    if all_with_tail_shared {
                        already_physically_shared_bytes += size;
                        continue;
                    }
                    if all_aligned_shared && !include_tail_cluster {
                        already_physically_shared_bytes += aligned_clusters * cluster;
                        continue;
                    }

                    // 延迟分配文件（physical_ranges 为空但有待落盘簇）各自拥有独立物理数据，
                    // 用专属哨兵避免多个延迟分配文件被 HashSet 误合并为同一组物理簇。
                    let cluster_key = if f.extents.physical_ranges.is_empty() {
                        vec![(u64::MAX - idx as u64, u64::MAX)]
                    } else {
                        f.extents.physical_ranges.clone()
                    };
                    if seen_distinct_cluster_sets.insert(cluster_key) {
                        // 统计该副本物理簇中与 master 不同的簇数（延迟分配 lcn<0 也计为不同独立簇）
                        let mut diff_aligned = 0u64;
                        for vcn in 0..aligned_clusters {
                            let ml = vcn_to_lcn(&master.extents, vcn);
                            let fl = vcn_to_lcn(&f.extents, vcn);
                            if ml.is_none() || fl.is_none() || ml != fl {
                                diff_aligned += 1;
                            }
                        }
                        let mut diff_tail = 0u64;
                        if total_clusters > aligned_clusters {
                            let ml = vcn_to_lcn(&master.extents, aligned_clusters);
                            let fl = vcn_to_lcn(&f.extents, aligned_clusters);
                            if ml.is_none() || fl.is_none() || ml != fl {
                                diff_tail = 1;
                            }
                        }
                        let add_aligned = diff_aligned * cluster;
                        let add_with_tail = (diff_aligned + diff_tail) * cluster;
                        reclaimable_physical_aligned_bytes += add_aligned;
                        reclaimable_physical_with_tail_cluster_bytes += add_with_tail;
                        if size >= cluster && size % cluster != 0 && diff_tail == 1 {
                            unaligned_tail_loss_bytes += cluster;
                        }
                        let entry = ext_reclaim_map.entry(ext_label.clone()).or_insert((0, 0));
                        entry.0 += 1;
                        entry.1 += if include_tail_cluster {
                            add_with_tail
                        } else {
                            add_aligned
                        };
                    } else {
                        // 多个文件共享同一个非 master 物理副本时，只有全部重定向到 master 才能释放
                    }

                    if execute && (include_tail_cluster || size >= cluster) {
                        // 仅当稀疏属性兼容（或源非稀疏）时尝试克隆
                        if !master.is_sparse || f.is_sparse {
                            clone_jobs.push((master_idx, idx, size));
                        }
                    }
                }
            }
        }
    }
    let hash_ms = t_hash.elapsed().as_millis();

    let t_clone = Instant::now();
    let mut cloned_files = 0u64;
    let mut cloned_bytes = 0u64;
    let mut clone_skipped_busy_or_err = 0u64;
    if execute {
        for (src_idx, dst_idx, size) in clone_jobs {
            match clone_whole_file_safe(
                &files[src_idx].path,
                &files[dst_idx].path,
                size,
                cluster,
                include_tail_cluster,
            ) {
                Ok(n) if n > 0 => {
                    cloned_files += 1;
                    cloned_bytes += n;
                }
                Ok(_) => {}
                Err(_) => {
                    clone_skipped_busy_or_err += 1;
                }
            }
        }
    }
    let clone_ms = t_clone.elapsed().as_millis();
    let r1 = sample_process_resources();

    let mut top_dup_extensions: Vec<(String, u64, u64)> = ext_reclaim_map
        .into_iter()
        .map(|(k, (cnt, bytes))| (k, cnt, bytes))
        .collect();
    top_dup_extensions.sort_by(|a, b| b.2.cmp(&a.2));
    top_dup_extensions.truncate(15);

    SchemeAResult {
        candidate_size_groups,
        candidate_files,
        skipped_already_shared_files,
        fast_fp_read_bytes,
        full_hash_files,
        full_hash_read_bytes,
        duplicate_groups,
        duplicate_files_excess,
        logical_duplicate_bytes,
        already_physically_shared_bytes,
        reclaimable_physical_aligned_bytes,
        reclaimable_physical_with_tail_cluster_bytes,
        unaligned_tail_loss_bytes,
        small_files_under_cluster_dup_bytes,
        prefilter_ms,
        hash_ms,
        clone_ms,
        total_ms: t_total.elapsed().as_millis(),
        executed: execute,
        cloned_files,
        cloned_bytes,
        clone_skipped_busy_or_err,
        user_cpu_ms: (r1.user_cpu_ms - r0.user_cpu_ms).max(0.0),
        kernel_cpu_ms: (r1.kernel_cpu_ms - r0.kernel_cpu_ms).max(0.0),
        peak_working_set_bytes: r1.peak_working_set_bytes,
        top_dup_extensions,
    }
}

/// 方案 B：固定大小簇对齐块去重（支持分析与实际执行）
pub fn run_scheme_b(
    files: &[ScannedFile],
    cluster: u64,
    block_size: u64,
    scheme_a_reclaimable: u64,
    execute: bool,
) -> SchemeBResult {
    assert!(block_size >= cluster && block_size % cluster == 0);
    let r0 = sample_process_resources();
    let t_total = Instant::now();
    let t_hash = Instant::now();

    let clusters_per_block = block_size / cluster;
    // hash -> (master_file_idx, master_byte_offset, master_first_lcn)
    let mut index: HashMap<[u8; 32], (usize, u64)> = HashMap::new();
    // 已计入“待回收”的物理 LCN 起点集合，防止多个 COW 共享同一非 master 物理块被重复计入
    let mut counted_reclaim_lcns: HashSet<u64> = HashSet::new();

    let mut eligible_files = 0u64;
    let mut total_blocks_hashed = 0u64;
    let mut read_bytes = 0u64;
    let mut logical_duplicate_bytes = 0u64;
    let mut already_physically_shared_bytes = 0u64;
    let mut reclaimable_physical_bytes = 0u64;

    // 待执行块克隆列表：(dst_idx -> Vec<(src_idx, src_off, dst_off, len)>)
    let mut pending_clones: HashMap<usize, Vec<(usize, u64, u64, u64)>> = HashMap::new();
    let mut buf = vec![0u8; block_size as usize];

    for (fidx, f) in files.iter().enumerate() {
        if f.size < block_size {
            continue;
        }
        eligible_files += 1;
        let Ok(mut fh) = OpenOptions::new().read(true).share_mode(0x7).open(&f.path) else {
            continue;
        };
        let num_blocks = f.size / block_size;
        for b in 0..num_blocks {
            if fh.read_exact(&mut buf).is_err() {
                break;
            }
            read_bytes += block_size;
            total_blocks_hashed += 1;
            let digest: [u8; 32] = Sha256::digest(&buf).into();
            let dst_off = b * block_size;
            let dst_vcn = dst_off / cluster;

            if let Some(&(src_idx, src_off)) = index.get(&digest) {
                // 跳过同文件同偏移（不可能）及非兼容稀疏组合
                let src_f = &files[src_idx];
                if src_idx == fidx && src_off == dst_off {
                    continue;
                }
                logical_duplicate_bytes += block_size;
                let src_vcn = src_off / cluster;
                if vcn_range_already_shared(
                    &src_f.extents,
                    src_vcn,
                    &f.extents,
                    dst_vcn,
                    clusters_per_block,
                ) {
                    already_physically_shared_bytes += block_size;
                } else {
                    // 精确按簇检查尚未被主本占用且未被重复计入的物理簇（含延迟分配独立簇）
                    for c in 0..clusters_per_block {
                        let sl = vcn_to_lcn(&src_f.extents, src_vcn + c);
                        let dl = vcn_to_lcn(&f.extents, dst_vcn + c);
                        match (sl, dl) {
                            (Some(sl_v), Some(dl_v)) => {
                                if sl_v != dl_v && counted_reclaim_lcns.insert(dl_v) {
                                    reclaimable_physical_bytes += cluster;
                                }
                            }
                            (_, None) if !f.is_sparse => {
                                // 非稀疏文件的延迟分配簇视为独立待落盘簇，用虚拟唯一键防重复计入
                                let synthetic_key =
                                    (1u64 << 63) | ((fidx as u64) << 32) | (dst_vcn + c);
                                if counted_reclaim_lcns.insert(synthetic_key) {
                                    reclaimable_physical_bytes += cluster;
                                }
                            }
                            _ => {}
                        }
                    }
                    if execute && (!src_f.is_sparse || f.is_sparse) {
                        let list = pending_clones.entry(fidx).or_default();
                        // 合并连续的同源区间以减少 extent 碎片和系统调用
                        if let Some(last) = list.last_mut() {
                            if last.0 == src_idx
                                && last.1 + last.3 == src_off
                                && last.2 + last.3 == dst_off
                                && last.3 + block_size <= 1024 * 1024 * 1024
                            {
                                last.3 += block_size;
                                continue;
                            }
                        }
                        list.push((src_idx, src_off, dst_off, block_size));
                    }
                }
            } else {
                index.insert(digest, (fidx, dst_off));
            }
        }
    }
    let hash_ms = t_hash.elapsed().as_millis();

    let t_clone = Instant::now();
    let mut clone_ioctls = 0u64;
    let mut cloned_bytes = 0u64;
    let mut clone_errors = 0u64;
    if execute {
        let mut verify_a = vec![0u8; 256 * 1024];
        let mut verify_b = vec![0u8; 256 * 1024];
        for (dst_idx, ops) in pending_clones {
            let Ok(mut fb) = OpenOptions::new()
                .read(true)
                .write(true)
                .share_mode(1)
                .open(&files[dst_idx].path)
            else {
                clone_errors += ops.len() as u64;
                continue;
            };
            let _ = freeze_handle_timestamps(&fb);
            let mut src_cache: HashMap<usize, File> = HashMap::new();
            for (src_idx, src_off, dst_off, len) in ops {
                if src_idx == dst_idx {
                    continue;
                }
                let fa = match src_cache.entry(src_idx) {
                    std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
                    std::collections::hash_map::Entry::Vacant(v) => {
                        match OpenOptions::new()
                            .read(true)
                            .share_mode(1)
                            .open(&files[src_idx].path)
                        {
                            Ok(f) => v.insert(f),
                            Err(_) => {
                                clone_errors += 1;
                                continue;
                            }
                        }
                    }
                };
                // 逐段校验内容一致性后再克隆
                let mut ok_eq = true;
                let mut rem = len;
                let mut cur_s = src_off;
                let mut cur_d = dst_off;
                while rem > 0 {
                    let n = rem.min(verify_a.len() as u64) as usize;
                    if fa.seek(SeekFrom::Start(cur_s)).is_err()
                        || fb.seek(SeekFrom::Start(cur_d)).is_err()
                        || fa.read_exact(&mut verify_a[..n]).is_err()
                        || fb.read_exact(&mut verify_b[..n]).is_err()
                        || verify_a[..n] != verify_b[..n]
                    {
                        ok_eq = false;
                        break;
                    }
                    cur_s += n as u64;
                    cur_d += n as u64;
                    rem -= n as u64;
                }
                if !ok_eq {
                    clone_errors += 1;
                    continue;
                }
                match duplicate_extents(fa, &fb, src_off, dst_off, len) {
                    Ok(()) => {
                        clone_ioctls += 1;
                        cloned_bytes += len;
                    }
                    Err(_) => {
                        clone_errors += 1;
                    }
                }
            }
        }
    }
    let clone_ms = t_clone.elapsed().as_millis();
    let r1 = sample_process_resources();

    let unique_block_hashes = index.len() as u64;
    // HashMap<[u8;32], (usize, u64)> 约 32 + 16 + bucket 开销 ≈ 64B/entry
    let estimated_index_bytes = unique_block_hashes * 64;

    SchemeBResult {
        block_size,
        eligible_files,
        total_blocks_hashed,
        unique_block_hashes,
        estimated_index_bytes,
        read_bytes,
        logical_duplicate_bytes,
        already_physically_shared_bytes,
        reclaimable_physical_bytes,
        extra_over_scheme_a_reclaimable_bytes: reclaimable_physical_bytes as i64
            - scheme_a_reclaimable as i64,
        hash_ms,
        clone_ms,
        total_ms: t_total.elapsed().as_millis(),
        executed: execute,
        clone_ioctls,
        cloned_bytes,
        clone_errors,
        user_cpu_ms: (r1.user_cpu_ms - r0.user_cpu_ms).max(0.0),
        kernel_cpu_ms: (r1.kernel_cpu_ms - r0.kernel_cpu_ms).max(0.0),
        peak_working_set_bytes: r1.peak_working_set_bytes,
    }
}

/// 生成确定性 256 项 64-bit Gear 查找表（采用 SplitMix64 确定性初始化，避免外部依赖）
fn build_gear_table() -> [u64; 256] {
    let mut table = [0u64; 256];
    let mut x = 0x243f_6a88_85a3_08d3u64;
    for slot in &mut table {
        x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = x;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        *slot = z ^ (z >> 31);
    }
    table
}

/// 与 LayerFS 同架构的参数：min=8 KiB, target=16 KiB, max=32 KiB, 两级掩码
const CDC_MIN: usize = 8_192;
const CDC_TARGET: usize = 16_384;
const CDC_MAX: usize = 32_768;
// LayerFS 使用 14-bit / 13-bit 风格两级掩码（对应期望切点约 16 KiB）
const CDC_MASK_S: u64 = 0x0000_d903_0353_7000;
const CDC_MASK_L: u64 = 0x0000_d901_0353_0000;

fn fastcdc_cut_offsets(data: &[u8], gear: &[u64; 256], align_4k_only: bool) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    let len = data.len();
    while pos < len {
        let rem = len - pos;
        if rem <= CDC_MIN {
            out.push((pos, len));
            break;
        }
        let max_end = pos + rem.min(CDC_MAX);
        let target_end = pos + rem.min(CDC_TARGET);
        let mut h = 0u64;
        let mut i = pos + CDC_MIN;
        let mut cut = max_end;

        while i < max_end {
            let b = data[i] as usize;
            h = (h << 1).wrapping_add(gear[b]);
            let at_boundary = !align_4k_only || ((i + 1) % 4096 == 0);
            if at_boundary {
                let mask = if i < target_end {
                    CDC_MASK_S
                } else {
                    CDC_MASK_L
                };
                if (h & mask) == 0 {
                    cut = i + 1;
                    break;
                }
            }
            i += 1;
        }
        out.push((pos, cut));
        pos = cut;
    }
    out
}

/// 方案 C：内容定义分块 CDC 分析（同时测量标准 FastCDC、受 ReFS 4 KiB 约束后实际可复用空间、以及 4 KiB 对齐切点 CDC 变体）
pub fn run_scheme_c(files: &[ScannedFile], cluster: u64, min_file_cutoff: u64) -> SchemeCResult {
    let r0 = sample_process_resources();
    let gear = build_gear_table();

    let t_std = Instant::now();
    // digest -> (src_file_idx, src_start_off, chunk_len)
    let mut std_index: HashMap<[u8; 32], (usize, u64, u64)> = HashMap::new();
    let mut counted_aligned_lcns: HashSet<u64> = HashSet::new();

    let mut eligible_files = 0u64;
    let mut read_bytes = 0u64;
    let mut total_chunks = 0u64;
    let mut theoretical_dup_bytes = 0u64;
    let mut theoretical_new_reclaimable = 0u64;
    let mut phase_matched_hits = 0u64;
    let mut phase_mismatched_hits = 0u64;
    let mut refs_aligned_reclaimable = 0u64;

    // 4 KiB 对齐切点 CDC 变体状态
    let mut a4k_index: HashMap<[u8; 32], (usize, u64)> = HashMap::new();
    let mut a4k_counted_lcns: HashSet<u64> = HashSet::new();
    let mut a4k_total_chunks = 0u64;
    let mut a4k_reclaimable = 0u64;
    let mut a4k_ms_total = 0u128;

    let mut file_buf = Vec::new();
    for (fidx, f) in files.iter().enumerate() {
        if f.size < min_file_cutoff {
            continue;
        }
        // 为防止单文件过大吃光 16 GB 内存，超过 128 MiB 的文件分 32 MiB 窗口扫描
        let Ok(mut fh) = OpenOptions::new().read(true).share_mode(0x7).open(&f.path) else {
            continue;
        };
        eligible_files += 1;
        let window_cap = 32 * 1024 * 1024usize;
        let mut file_off = 0u64;

        while file_off < f.size {
            let to_read = (f.size - file_off).min(window_cap as u64) as usize;
            file_buf.resize(to_read, 0);
            if fh.read_exact(&mut file_buf).is_err() {
                break;
            }
            read_bytes += to_read as u64;

            // 1) 标准 FastCDC
            let cuts = fastcdc_cut_offsets(&file_buf, &gear, false);
            for (s, e) in cuts {
                let abs_s = file_off + s as u64;
                let abs_e = file_off + e as u64;
                let clen = abs_e - abs_s;
                total_chunks += 1;
                let digest: [u8; 32] = Sha256::digest(&file_buf[s..e]).into();

                if let Some(&(src_idx, src_s, _)) = std_index.get(&digest) {
                    theoretical_dup_bytes += clen;
                    let src_f = &files[src_idx];
                    // 判断该切片覆盖的整簇是否原本已与 src_f 共享
                    let first_vcn_s = src_s / cluster;
                    let first_vcn_d = abs_s / cluster;
                    let spans_clusters = ((abs_e + cluster - 1) / cluster) - first_vcn_d;
                    let already_shared_approx = (src_s % cluster == abs_s % cluster)
                        && vcn_range_already_shared(
                            &src_f.extents,
                            first_vcn_s,
                            &f.extents,
                            first_vcn_d,
                            spans_clusters,
                        );
                    if !already_shared_approx {
                        theoretical_new_reclaimable += clen;
                    }

                    // 核心验证：检查 ReFS 4 KiB 簇边界兼容性！
                    if (src_s % cluster) == (abs_s % cluster) {
                        phase_matched_hits += 1;
                        let align_shift = (cluster - (abs_s % cluster)) % cluster;
                        let aligned_src_s = src_s + align_shift;
                        let aligned_dst_s = abs_s + align_shift;
                        let aligned_dst_e = (abs_e / cluster) * cluster;
                        if aligned_dst_e > aligned_dst_s {
                            let c_count = (aligned_dst_e - aligned_dst_s) / cluster;
                            let sv = aligned_src_s / cluster;
                            let dv = aligned_dst_s / cluster;
                            for c in 0..c_count {
                                let sl = vcn_to_lcn(&src_f.extents, sv + c);
                                let dl = vcn_to_lcn(&f.extents, dv + c);
                                match (sl, dl) {
                                    (Some(sl_v), Some(dl_v)) => {
                                        if sl_v != dl_v && counted_aligned_lcns.insert(dl_v) {
                                            refs_aligned_reclaimable += cluster;
                                        }
                                    }
                                    (_, None) if !f.is_sparse => {
                                        let sk = (1u64 << 63) | ((fidx as u64) << 32) | (dv + c);
                                        if counted_aligned_lcns.insert(sk) {
                                            refs_aligned_reclaimable += cluster;
                                        }
                                    }
                                    _ => {}
                                }
                            }
                        }
                    } else {
                        phase_mismatched_hits += 1;
                    }
                } else {
                    std_index.insert(digest, (fidx, abs_s, clen));
                }
            }

            // 2) 4 KiB 对齐切点 CDC 变体
            let t_a4k = Instant::now();
            let cuts4k = fastcdc_cut_offsets(&file_buf, &gear, true);
            for (s, e) in cuts4k {
                let abs_s = file_off + s as u64;
                let abs_e = file_off + e as u64;
                // 仅处理起止均 4 KiB 对齐的块（末尾非对齐残留不计）
                let aligned_e = (abs_e / cluster) * cluster;
                if abs_s % cluster != 0 || aligned_e <= abs_s {
                    continue;
                }
                let local_e = (aligned_e - file_off) as usize;
                a4k_total_chunks += 1;
                let digest: [u8; 32] = Sha256::digest(&file_buf[s..local_e]).into();
                if let Some(&(src_idx, src_s)) = a4k_index.get(&digest) {
                    let src_f = &files[src_idx];
                    let c_count = (aligned_e - abs_s) / cluster;
                    let sv = src_s / cluster;
                    let dv = abs_s / cluster;
                    for c in 0..c_count {
                        let sl = vcn_to_lcn(&src_f.extents, sv + c);
                        let dl = vcn_to_lcn(&f.extents, dv + c);
                        match (sl, dl) {
                            (Some(sl_v), Some(dl_v)) => {
                                if sl_v != dl_v && a4k_counted_lcns.insert(dl_v) {
                                    a4k_reclaimable += cluster;
                                }
                            }
                            (_, None) if !f.is_sparse => {
                                let sk = (1u64 << 63) | ((fidx as u64) << 32) | (dv + c);
                                if a4k_counted_lcns.insert(sk) {
                                    a4k_reclaimable += cluster;
                                }
                            }
                            _ => {}
                        }
                    }
                } else {
                    a4k_index.insert(digest, (fidx, abs_s));
                }
            }
            a4k_ms_total += t_a4k.elapsed().as_millis();

            file_off += to_read as u64;
        }
    }

    let std_ms = t_std.elapsed().as_millis().saturating_sub(a4k_ms_total);
    let r1 = sample_process_resources();
    let unique_chunks = std_index.len() as u64;

    SchemeCResult {
        min_chunk: CDC_MIN,
        target_chunk: CDC_TARGET,
        max_chunk: CDC_MAX,
        min_file_cutoff,
        eligible_files,
        read_bytes,
        total_chunks,
        unique_chunks,
        estimated_index_bytes: unique_chunks * 72,
        theoretical_dup_bytes_ignoring_alignment: theoretical_dup_bytes,
        theoretical_new_reclaimable_ignoring_alignment: theoretical_new_reclaimable,
        phase_matched_hits,
        phase_mismatched_hits,
        refs_aligned_actually_reclaimable_bytes: refs_aligned_reclaimable,
        aligned4k_cdc_total_chunks: a4k_total_chunks,
        aligned4k_cdc_reclaimable_bytes: a4k_reclaimable,
        aligned4k_cdc_ms: a4k_ms_total,
        standard_cdc_ms: std_ms,
        user_cpu_ms: (r1.user_cpu_ms - r0.user_cpu_ms).max(0.0),
        kernel_cpu_ms: (r1.kernel_cpu_ms - r0.kernel_cpu_ms).max(0.0),
        peak_working_set_bytes: r1.peak_working_set_bytes,
    }
}

#[derive(Debug, Serialize)]
pub struct IncrementalPassStats {
    pub pass_name: String,
    pub scanned_files: u64,
    pub cache_hits: u64,
    pub hashed_files: u64,
    pub hashed_bytes: u64,
    pub elapsed_ms: u128,
    pub db_size_bytes: u64,
}

/// 实验 4.4：基于 SQLite 持久化索引（FileId + Size + LastWriteTime + ChangeTime）的增量扫描实测
pub fn run_incremental_index_bench(
    roots: &[PathBuf],
    db_path: &Path,
    pass_name: &str,
) -> io::Result<IncrementalPassStats> {
    let t0 = Instant::now();
    let conn = Connection::open(db_path).map_err(|e| io::Error::other(e.to_string()))?;
    conn.execute_batch(
        "PRAGMA journal_mode=WAL;
         PRAGMA synchronous=NORMAL;
         CREATE TABLE IF NOT EXISTS file_hashes (
             vol_serial INTEGER NOT NULL,
             file_id BLOB NOT NULL,
             size INTEGER NOT NULL,
             last_write_time INTEGER NOT NULL,
             change_time INTEGER NOT NULL,
             sha256 BLOB NOT NULL,
             last_path TEXT NOT NULL,
             PRIMARY KEY (vol_serial, file_id)
         );
         CREATE INDEX IF NOT EXISTS idx_size ON file_hashes(size);",
    )
    .map_err(|e| io::Error::other(e.to_string()))?;

    // 预加载内存映射表加速查询
    let mut cache: HashMap<(u64, [u8; 16]), (u64, i64, i64, [u8; 32])> = HashMap::new();
    {
        let mut stmt = conn
            .prepare("SELECT vol_serial, file_id, size, last_write_time, change_time, sha256 FROM file_hashes")
            .map_err(|e| io::Error::other(e.to_string()))?;
        let rows = stmt
            .query_map([], |row| {
                let vol: i64 = row.get(0)?;
                let fid: Vec<u8> = row.get(1)?;
                let sz: i64 = row.get(2)?;
                let lwt: i64 = row.get(3)?;
                let ct: i64 = row.get(4)?;
                let sha: Vec<u8> = row.get(5)?;
                Ok((vol as u64, fid, sz as u64, lwt, ct, sha))
            })
            .map_err(|e| io::Error::other(e.to_string()))?;
        for r in rows.flatten() {
            if r.1.len() == 16 && r.5.len() == 32 {
                let mut fid_a = [0u8; 16];
                fid_a.copy_from_slice(&r.1);
                let mut sha_a = [0u8; 32];
                sha_a.copy_from_slice(&r.5);
                cache.insert((r.0, fid_a), (r.2, r.3, r.4, sha_a));
            }
        }
    }

    let mut scanned_files = 0u64;
    let mut cache_hits = 0u64;
    let mut hashed_files = 0u64;
    let mut hashed_bytes = 0u64;

    // 仅对 size >= 4096 且同大小数 >= 2 的文件建/查哈希（大小预筛 + 持久化索引组合！）
    let mut meta_entries: Vec<(PathBuf, FileIdentity, u64, i64, i64)> = Vec::new();
    let mut size_counts: HashMap<u64, u64> = HashMap::new();

    for root in roots {
        for entry in WalkDir::new(root).follow_links(false).into_iter().flatten() {
            if !entry.file_type().is_file() || entry.file_type().is_symlink() {
                continue;
            }
            let Ok(f) = OpenOptions::new()
                .read(true)
                .share_mode(0x7)
                .open(entry.path())
            else {
                continue;
            };
            let Ok(basic) = get_basic_info(&f) else {
                continue;
            };
            if (basic.FileAttributes & 0x400) != 0 {
                continue;
            }
            let Ok(st) = crate::refs::get_standard_info(&f) else {
                continue;
            };
            let sz = u64::try_from(st.EndOfFile).unwrap_or(0);
            let Ok(id) = get_file_id(&f) else {
                continue;
            };
            scanned_files += 1;
            if sz >= 4096 {
                *size_counts.entry(sz).or_insert(0) += 1;
                meta_entries.push((
                    entry.path().to_path_buf(),
                    id,
                    sz,
                    basic.LastWriteTime,
                    basic.ChangeTime,
                ));
            }
        }
    }

    let mut updates: Vec<(FileIdentity, u64, i64, i64, [u8; 32], String)> = Vec::new();
    for (path, id, sz, lwt, ct) in meta_entries {
        if size_counts.get(&sz).copied().unwrap_or(0) < 2 {
            continue;
        }
        if let Some(&(csz, clwt, cct, _)) = cache.get(&(id.volume_serial, id.file_id)) {
            if csz == sz && clwt == lwt && cct == ct {
                cache_hits += 1;
                continue;
            }
        }
        if let Ok((sha, rb)) = full_sha256_path(&path) {
            hashed_files += 1;
            hashed_bytes += rb;
            updates.push((id, sz, lwt, ct, sha, path.to_string_lossy().to_string()));
        }
    }

    let tx = conn
        .unchecked_transaction()
        .map_err(|e| io::Error::other(e.to_string()))?;
    {
        let mut stmt = tx
            .prepare(
                "INSERT OR REPLACE INTO file_hashes
                 (vol_serial, file_id, size, last_write_time, change_time, sha256, last_path)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            )
            .map_err(|e| io::Error::other(e.to_string()))?;
        for (id, sz, lwt, ct, sha, path) in updates {
            stmt.execute(params![
                id.volume_serial as i64,
                id.file_id.as_slice(),
                sz as i64,
                lwt,
                ct,
                sha.as_slice(),
                path
            ])
            .map_err(|e| io::Error::other(e.to_string()))?;
        }
    }
    tx.commit().map_err(|e| io::Error::other(e.to_string()))?;
    drop(conn);

    let db_size_bytes = std::fs::metadata(db_path).map(|m| m.len()).unwrap_or(0);
    Ok(IncrementalPassStats {
        pass_name: pass_name.to_string(),
        scanned_files,
        cache_hits,
        hashed_files,
        hashed_bytes,
        elapsed_ms: t0.elapsed().as_millis(),
        db_size_bytes,
    })
}
