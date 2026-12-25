//! 基于 Windows `FSCTL_GET_RETRIEVAL_POINTERS` 的只读物理簇探针。
//!
//! 设计约束：
//! - 仅使用只读句柄探测，绝不以写模式打开目标文件，避免破坏只读快照或阻断并发构建。
//! - 按 `(volume_serial, file_id)` 去重硬链接，防止同一物理文件的多个别名被重复计数。
//! - 将 `LCN < 0`（稀疏空洞或尚未落盘的延迟分配）显式归类到 `unallocated_or_delayed_bytes`，
//!   绝不伪造物理簇编号或静默丢弃。
//! - 使用区间扫描（sweep line）统计跨文件唯一簇与共享簇，避免大文件产生海量单簇 HashSet 内存开销。

use super::DeepClusterStats;
use crate::{
    Error, Result,
    storage::{
        CancelToken,
        platform::{Chain, Id, capabilities, child, handle, id, is_link, local, names},
    },
};
use std::{
    collections::{HashMap, HashSet},
    fs::File,
    mem::size_of,
    path::Path,
    time::Instant,
};
use windows::Win32::{
    Foundation::{ERROR_HANDLE_EOF, ERROR_MORE_DATA},
    Storage::FileSystem::{FILE_STANDARD_INFO, FileStandardInfo, GetFileInformationByHandleEx},
    System::{
        IO::DeviceIoControl,
        Ioctl::{FSCTL_GET_RETRIEVAL_POINTERS, STARTING_VCN_INPUT_BUFFER},
    },
};

/// 单个文件的物理簇区间摘要。
#[derive(Debug, Clone, Default)]
pub struct FileExtentSummary {
    /// 逻辑文件长度（字节）。
    pub logical_bytes: u64,
    /// 文件系统报告的分配大小（字节）。
    pub allocated_bytes: u64,
    /// 已落盘的物理簇区间 `[lcn_start, lcn_end)`（已合并去重）。
    pub physical_ranges: Vec<(u64, u64)>,
    /// 未分配（稀疏空洞）或延迟分配（未刷盘，LCN < 0）的簇数量。
    pub unallocated_or_delayed_clusters: u64,
}

/// 深度物理簇探测选项。
#[derive(Debug, Clone, Default)]
pub struct DeepProbeOptions {
    pub measurement_scope: String,
    pub cloned_bytes_reported: Option<u64>,
    /// 对照发现阶段因权限、路径损坏等原因无法读取的同仓工作树数量（影响对照测量完整性）。
    pub unreadable_peer_count: u64,
    /// 显式记录被排除在测量范围之外的条目说明（如跨卷工作树、不可读工作树、重解析点等）。
    pub excluded_peer_notes: Vec<String>,
    pub cancel: CancelToken,
}

/// 合并重叠或相邻的半开区间 `[start, end)`。
fn merge_ranges(ranges: &mut Vec<(u64, u64)>) {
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

/// 通过 `FSCTL_GET_RETRIEVAL_POINTERS` 分页查询单个只读文件句柄的物理簇映射。
pub fn query_file_extents(f: &File) -> Result<FileExtentSummary> {
    let mut st = FILE_STANDARD_INFO::default();
    unsafe {
        GetFileInformationByHandleEx(
            handle(f),
            FileStandardInfo,
            (&mut st as *mut FILE_STANDARD_INFO).cast(),
            size_of::<FILE_STANDARD_INFO>() as u32,
        )?;
    }
    let logical_bytes = u64::try_from(st.EndOfFile).unwrap_or(0);
    let allocated_bytes = u64::try_from(st.AllocationSize).unwrap_or(0);
    if logical_bytes == 0 || st.Directory {
        return Ok(FileExtentSummary {
            logical_bytes,
            allocated_bytes,
            physical_ranges: Vec::new(),
            unallocated_or_delayed_clusters: 0,
        });
    }

    // 64 KiB 缓冲区足够容纳 ~4095 个 extent，避免频繁系统调用，且支持 ERROR_MORE_DATA 分页。
    let mut buf = vec![0u64; 8192];
    let buf_bytes = (buf.len() * size_of::<u64>()) as u32;
    let mut start_vcn: i64 = 0;
    let mut physical_ranges: Vec<(u64, u64)> = Vec::new();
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
            // 0 字节、纯空洞或 NTFS 常驻小文件无外部簇映射，返回 EOF 属于正常情况。
            Err(e) if e.code() == ERROR_HANDLE_EOF.to_hresult() => break,
            Err(e) => return Err(e.into()),
        };

        let ret_len = returned as usize;
        // RETRIEVAL_POINTERS_BUFFER 头部：u32 ExtentCount + u32 padding + i64 StartingVcn = 16 字节。
        if ret_len < 16 {
            break;
        }
        let raw = unsafe { std::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), ret_len) };
        let extent_count = u32::from_le_bytes(raw[0..4].try_into().unwrap()) as usize;
        let mut cur_vcn = i64::from_le_bytes(raw[8..16].try_into().unwrap());
        let max_extents = (ret_len - 16) / 16;
        let count = extent_count.min(max_extents);
        if count == 0 {
            if more {
                return Err(Error::new(
                    "IO_ERROR",
                    "stats",
                    "FSCTL_GET_RETRIEVAL_POINTERS 分页未前进",
                ));
            }
            break;
        }

        for i in 0..count {
            let off = 16 + i * 16;
            let next_vcn = i64::from_le_bytes(raw[off..off + 8].try_into().unwrap());
            let lcn = i64::from_le_bytes(raw[off + 8..off + 16].try_into().unwrap());
            if next_vcn > cur_vcn {
                let clusters = (next_vcn - cur_vcn) as u64;
                if lcn < 0 {
                    unallocated_or_delayed_clusters =
                        unallocated_or_delayed_clusters.saturating_add(clusters);
                } else {
                    let lcn_u = lcn as u64;
                    let end = lcn_u.saturating_add(clusters);
                    if end > lcn_u {
                        physical_ranges.push((lcn_u, end));
                    }
                }
            }
            cur_vcn = next_vcn;
        }

        if !more {
            break;
        }
        if cur_vcn <= start_vcn {
            return Err(Error::new(
                "IO_ERROR",
                "stats",
                "FSCTL_GET_RETRIEVAL_POINTERS VCN 未前进",
            ));
        }
        start_vcn = cur_vcn;
    }

    merge_ranges(&mut physical_ranges);
    Ok(FileExtentSummary {
        logical_bytes,
        allocated_bytes,
        physical_ranges,
        unallocated_or_delayed_clusters,
    })
}

/// 使用区间扫描算法统计所有文件的唯一物理簇与共享物理簇（按卷序列号隔离 LCN 命名空间）。
fn sweep_cluster_sharing(per_volume_ranges: &HashMap<u64, Vec<(u64, u64)>>) -> (u64, u64) {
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
        let mut prev_pos: u64 = 0;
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

/// 合并后的不相交区间总长度。
fn ranges_len(merged: &[(u64, u64)]) -> u64 {
    merged
        .iter()
        .fold(0u64, |acc, &(s, e)| acc.saturating_add(e.saturating_sub(s)))
}

/// 两个有序不相交区间集合的交集总长度（双指针 O(|a| + |b|)）。
fn ranges_intersection_len(a: &[(u64, u64)], b: &[(u64, u64)]) -> u64 {
    let mut i = 0usize;
    let mut j = 0usize;
    let mut total = 0u64;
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

/// 扫描一组路径的物理簇字节区间与汇总计数（纯只读，跳过重解析点）。
struct ScanAccum {
    per_volume_ranges: HashMap<u64, Vec<(u64, u64)>>,
    logical_bytes: u64,
    allocated_bytes: u64,
    unallocated_or_delayed_bytes: u64,
    hardlink_deduped_files: u64,
    cluster_bytes: u64,
    mixed_cluster_sizes: bool,
    file_count: u64,
    skipped_links: u64,
    unreadable_files: u64,
    unreadable_roots: u64,
    non_refs_detected: bool,
}

fn scan_roots_extents(
    roots: &[&Path],
    allow_root_failures: bool,
    cancel: &CancelToken,
) -> Result<ScanAccum> {
    let mut seen_ids: HashSet<Id> = HashSet::new();
    let mut acc = ScanAccum {
        per_volume_ranges: HashMap::new(),
        logical_bytes: 0,
        allocated_bytes: 0,
        unallocated_or_delayed_bytes: 0,
        hardlink_deduped_files: 0,
        cluster_bytes: 0,
        mixed_cluster_sizes: false,
        file_count: 0,
        skipped_links: 0,
        unreadable_files: 0,
        unreadable_roots: 0,
        non_refs_detected: false,
    };

    for &root_path in roots {
        cancel.check()?;
        let normalized = match local(root_path) {
            Ok(p) => p,
            Err(_) if allow_root_failures => {
                acc.unreadable_roots += 1;
                acc.unreadable_files += 1;
                continue;
            }
            Err(e) => return Err(e),
        };
        let chain = match Chain::open(&normalized) {
            Ok(c) => c,
            Err(_) if allow_root_failures => {
                acc.unreadable_roots += 1;
                acc.unreadable_files += 1;
                continue;
            }
            Err(e) => return Err(e),
        };
        let caps = match capabilities(chain.last()) {
            Ok(c) => c,
            Err(_) if allow_root_failures => {
                acc.unreadable_roots += 1;
                acc.unreadable_files += 1;
                continue;
            }
            Err(e) => return Err(e),
        };
        if acc.cluster_bytes == 0 {
            acc.cluster_bytes = caps.cluster_bytes;
        } else if acc.cluster_bytes != caps.cluster_bytes {
            acc.mixed_cluster_sizes = true;
        }
        if caps.file_system != "ReFS" {
            acc.non_refs_detected = true;
        }

        let root_file = chain.last();
        if !root_file.metadata()?.is_dir() {
            let file_id = id(root_file)?;
            if !seen_ids.insert(file_id.clone()) {
                acc.hardlink_deduped_files += 1;
                continue;
            }
            let Some(parent) = chain
                .nodes
                .len()
                .checked_sub(2)
                .and_then(|idx| chain.nodes.get(idx))
            else {
                acc.unreadable_files += 1;
                continue;
            };
            let leaf_name = normalized
                .file_name()
                .and_then(|n| n.to_str())
                .ok_or_else(|| crate::unsafe_path("必须指定非根路径"))?;
            match child(parent, leaf_name, None, true).and_then(|f| query_file_extents(&f)) {
                Ok(ext) => {
                    acc.file_count += 1;
                    acc.logical_bytes = acc.logical_bytes.saturating_add(ext.logical_bytes);
                    acc.allocated_bytes = acc.allocated_bytes.saturating_add(ext.allocated_bytes);
                    acc.unallocated_or_delayed_bytes =
                        acc.unallocated_or_delayed_bytes.saturating_add(
                            ext.unallocated_or_delayed_clusters
                                .saturating_mul(caps.cluster_bytes),
                        );
                    if !ext.physical_ranges.is_empty() {
                        acc.per_volume_ranges.entry(file_id.0).or_default().extend(
                            ext.physical_ranges
                                .into_iter()
                                .map(|range| byte_range(range, caps.cluster_bytes)),
                        );
                    }
                }
                Err(_) => acc.unreadable_files += 1,
            }
            continue;
        }

        let mut stack: Vec<Option<File>> = vec![None];
        while let Some(owned_dir) = stack.pop() {
            cancel.check()?;
            let cur_dir = owned_dir.as_ref().unwrap_or(root_file);
            let entries = match names(cur_dir, cancel) {
                Ok(v) => v,
                Err(_) => {
                    acc.unreadable_files += 1;
                    continue;
                }
            };
            for entry in entries {
                cancel.check()?;
                let item = match child(cur_dir, &entry, None, true) {
                    Ok(f) => f,
                    Err(_) => {
                        acc.unreadable_files += 1;
                        continue;
                    }
                };
                if is_link(&item).unwrap_or(true) {
                    acc.skipped_links += 1;
                    continue;
                }
                if item.metadata().is_ok_and(|m| m.is_dir()) {
                    stack.push(Some(item));
                    continue;
                }
                let file_id = match id(&item) {
                    Ok(fid) => fid,
                    Err(_) => {
                        acc.unreadable_files += 1;
                        continue;
                    }
                };
                if !seen_ids.insert(file_id.clone()) {
                    acc.hardlink_deduped_files += 1;
                    continue;
                }
                match query_file_extents(&item) {
                    Ok(ext) => {
                        acc.file_count += 1;
                        acc.logical_bytes = acc.logical_bytes.saturating_add(ext.logical_bytes);
                        acc.allocated_bytes =
                            acc.allocated_bytes.saturating_add(ext.allocated_bytes);
                        acc.unallocated_or_delayed_bytes =
                            acc.unallocated_or_delayed_bytes.saturating_add(
                                ext.unallocated_or_delayed_clusters
                                    .saturating_mul(caps.cluster_bytes),
                            );
                        if !ext.physical_ranges.is_empty() {
                            acc.per_volume_ranges.entry(file_id.0).or_default().extend(
                                ext.physical_ranges
                                    .into_iter()
                                    .map(|range| byte_range(range, caps.cluster_bytes)),
                            );
                        }
                    }
                    Err(_) => acc.unreadable_files += 1,
                }
            }
        }
    }

    Ok(acc)
}

/// 探测单个目录或文件的深度物理簇占用。
pub fn probe_deep_clusters(root: &Path, opts: &DeepProbeOptions) -> Result<DeepClusterStats> {
    probe_deep_clusters_multi(&[root], opts)
}

/// 探测单个目标目录相对于指定同卷对照工作树集合的物理簇分布：
/// - `sharedWithPeersBytes`：目标与已测对照工作树集合共同引用的物理数据簇字节；
/// - `exclusivePhysicalClusterBytes`：在指定测量范围内、仅被目标而不被已测对照集合引用的物理数据簇字节；
///   不得将其直接等同于删除目标后必然释放的磁盘空间（范围外 Snapshot/Baseline/其他目录与未读条目仍可能引用相关物理簇）。
/// - 完整统计目标与对照工作树双侧的读取失败数量与排除项：任一侧存在读取失败或不可读对照工作树时，`measurementComplete = false`。
pub fn probe_deep_clusters_vs_peers(
    target: &Path,
    peers: &[&Path],
    opts: &DeepProbeOptions,
) -> Result<DeepClusterStats> {
    let start = Instant::now();
    let target_acc = scan_roots_extents(&[target], false, &opts.cancel)?;
    let (unique_physical_cluster_bytes, shared_physical_cluster_bytes) =
        sweep_cluster_sharing(&target_acc.per_volume_ranges);
    let deduped_total_physical_bytes =
        unique_physical_cluster_bytes.saturating_add(shared_physical_cluster_bytes);

    let mut caveats = build_deep_caveats(&target_acc);
    let mut excluded_items = vec![
        "filesystem-metadata-and-global-caches".to_owned(),
        "same-volume-baselines-snapshots-and-other-repos".to_owned(),
    ];
    excluded_items.extend(opts.excluded_peer_notes.iter().cloned());

    let (
        exclusive_bytes,
        shared_with_peers_bytes,
        peer_file_count,
        peer_scan_failed,
        peer_unreadable_roots,
        peer_skipped_links,
    ) = if peers.is_empty() {
        (deduped_total_physical_bytes, 0u64, 0u64, 0u64, 0u64, 0u64)
    } else {
        let peer_acc = scan_roots_extents(peers, true, &opts.cancel)?;
        let mut excl = 0u64;
        let mut shared = 0u64;
        for (vol, mut t_ranges) in target_acc.per_volume_ranges {
            merge_ranges(&mut t_ranges);
            let t_len = ranges_len(&t_ranges);
            if let Some(mut p_ranges) = peer_acc.per_volume_ranges.get(&vol).cloned() {
                merge_ranges(&mut p_ranges);
                let inter = ranges_intersection_len(&t_ranges, &p_ranges);
                shared = shared.saturating_add(inter);
                excl = excl.saturating_add(t_len.saturating_sub(inter));
            } else {
                excl = excl.saturating_add(t_len);
            }
        }
        (
            excl,
            shared,
            peer_acc.file_count,
            peer_acc.unreadable_files,
            peer_acc.unreadable_roots,
            peer_acc.skipped_links,
        )
    };

    let target_failed = target_acc.unreadable_files;
    let total_unreadable_peers = opts
        .unreadable_peer_count
        .saturating_add(peer_unreadable_roots);
    let peer_failed = peer_scan_failed.saturating_add(opts.unreadable_peer_count);
    let total_failed = target_failed.saturating_add(peer_failed);
    let target_complete = target_failed == 0;
    let peer_complete = peer_failed == 0;
    let measurement_complete = target_complete && peer_complete;

    if target_acc.skipped_links > 0 || peer_skipped_links > 0 {
        excluded_items.push(format!(
            "reparse-points-skipped(target={},peers={})",
            target_acc.skipped_links, peer_skipped_links
        ));
    }
    if peer_unreadable_roots > 0 {
        excluded_items.push(format!("unreadable-peer-roots({peer_unreadable_roots})"));
    }

    if peers.is_empty() {
        caveats.push(
            "当前测量范围内未纳入其他同卷对照工作树；exclusivePhysicalClusterBytes 仅表示相对当前空对照集的去重数据簇，不得直接视为删除后必然释放的磁盘空间（同卷 Baseline/Snapshot、其他目录或仓库及文件系统元数据仍可能引用物理簇，且稀疏 VHDX 宿主空间异步回收）".into(),
        );
    } else {
        caveats.push(format!(
            "已与同卷 {} 个对照工作树对比（测量范围：仅目标与已测同卷对照工作树内可读普通文件）：exclusivePhysicalClusterBytes 仅表示该范围内不与已测对照集共享的数据簇，不得直接视为删除后必然释放的磁盘空间（范围外 Baseline/Snapshot、同卷其他目录/仓库、未读条目及文件系统元数据仍可能引用相关物理簇，且稀疏 VHDX 宿主空间异步回收）",
            peers.len()
        ));
    }
    if !peer_complete {
        caveats.push(format!(
            "对照工作树存在读取失败或未能纳入的条目（peerFailedCount={peer_failed}，不可读对照根={total_unreadable_peers}），sharedWithPeersBytes 可能被低估、exclusivePhysicalClusterBytes 可能被高估，本次对比测量不完整"
        ));
    }
    if peer_skipped_links > 0 {
        caveats.push(format!(
            "对照工作树共跳过 {peer_skipped_links} 个重解析点/符号链接/Junction"
        ));
    }

    let scope = if opts.measurement_scope.is_empty() {
        format!("target-vs-{}-peers", peers.len())
    } else {
        opts.measurement_scope.clone()
    };

    Ok(DeepClusterStats {
        logical_bytes: target_acc.logical_bytes,
        allocated_bytes: target_acc.allocated_bytes,
        cloned_bytes_reported: opts.cloned_bytes_reported,
        unique_physical_cluster_bytes,
        shared_physical_cluster_bytes,
        deduped_total_physical_bytes,
        unallocated_or_delayed_bytes: target_acc.unallocated_or_delayed_bytes,
        hardlink_deduped_files: target_acc.hardlink_deduped_files,
        cluster_bytes: if target_acc.mixed_cluster_sizes {
            0
        } else {
            target_acc.cluster_bytes
        },
        measurement_scope: scope,
        probe_ms: start.elapsed().as_millis(),
        file_count: target_acc.file_count,
        failed_count: total_failed,
        skipped_links: target_acc.skipped_links,
        measurement_complete,
        target_failed_count: Some(target_failed),
        target_measurement_complete: Some(target_complete),
        exclusive_physical_cluster_bytes: Some(exclusive_bytes),
        shared_with_peers_bytes: Some(shared_with_peers_bytes),
        peer_count: Some(peers.len() as u64),
        peer_file_count: Some(peer_file_count),
        peer_failed_count: Some(peer_failed),
        peer_skipped_links: Some(peer_skipped_links),
        peer_measurement_complete: Some(peer_complete),
        excluded_peer_count: Some(total_unreadable_peers),
        excluded_items,
        caveats,
    })
}

fn build_deep_caveats(acc: &ScanAccum) -> Vec<String> {
    let mut caveats = vec![
        "仅统计指定范围内普通文件已落盘的数据簇（LCN >= 0），不含文件系统元数据、目录索引、MFT 与外部全局缓存".into(),
        "clonedBytesReported 为操作期块克隆逻辑字节，不等同于实际物理磁盘节省（savedBytes）".into(),
    ];
    if acc.unallocated_or_delayed_bytes > 0 {
        caveats.push(format!(
            "检测到 {} 字节未分配/稀疏空洞或尚未落盘的延迟分配簇（LCN < 0），未计入物理簇共享",
            acc.unallocated_or_delayed_bytes
        ));
    }
    if acc.skipped_links > 0 {
        caveats.push(format!(
            "已跳过 {} 个重解析点/符号链接/Junction",
            acc.skipped_links
        ));
    }
    if acc.unreadable_files > 0 {
        caveats.push(format!(
            "有 {} 个条目因权限或占用未能读取物理簇映射",
            acc.unreadable_files
        ));
    }
    if acc.mixed_cluster_sizes {
        caveats.push("探测目标跨越不同簇大小的卷，按各卷簇大小换算，clusterBytes 为 0".into());
    }
    if acc.non_refs_detected {
        caveats.push("部分或全部目标不在 ReFS 卷上，不具备块级引用计数共享能力".into());
    }
    caveats
}

/// 探测多个目录或文件（如多个工作空间或工作空间+基线）的联合深度物理簇共享与占用情况。
pub fn probe_deep_clusters_multi(
    roots: &[&Path],
    opts: &DeepProbeOptions,
) -> Result<DeepClusterStats> {
    let start = Instant::now();
    let acc = scan_roots_extents(roots, false, &opts.cancel)?;
    let (unique_physical_cluster_bytes, shared_physical_cluster_bytes) =
        sweep_cluster_sharing(&acc.per_volume_ranges);
    let eff_cluster = if acc.mixed_cluster_sizes {
        0
    } else {
        acc.cluster_bytes
    };
    let deduped_total_physical_bytes =
        unique_physical_cluster_bytes.saturating_add(shared_physical_cluster_bytes);
    let caveats = build_deep_caveats(&acc);
    let mut excluded_items = vec!["filesystem-metadata-and-global-caches".to_owned()];
    if acc.skipped_links > 0 {
        excluded_items.push(format!("reparse-points-skipped({})", acc.skipped_links));
    }

    let scope = if opts.measurement_scope.is_empty() {
        format!("{} path(s)", roots.len())
    } else {
        opts.measurement_scope.clone()
    };

    Ok(DeepClusterStats {
        logical_bytes: acc.logical_bytes,
        allocated_bytes: acc.allocated_bytes,
        cloned_bytes_reported: opts.cloned_bytes_reported,
        unique_physical_cluster_bytes,
        shared_physical_cluster_bytes,
        deduped_total_physical_bytes,
        unallocated_or_delayed_bytes: acc.unallocated_or_delayed_bytes,
        hardlink_deduped_files: acc.hardlink_deduped_files,
        cluster_bytes: eff_cluster,
        measurement_scope: scope,
        probe_ms: start.elapsed().as_millis(),
        file_count: acc.file_count,
        failed_count: acc.unreadable_files,
        skipped_links: acc.skipped_links,
        measurement_complete: acc.unreadable_files == 0,
        target_failed_count: Some(acc.unreadable_files),
        target_measurement_complete: Some(acc.unreadable_files == 0),
        exclusive_physical_cluster_bytes: None,
        shared_with_peers_bytes: None,
        peer_count: None,
        peer_file_count: None,
        peer_failed_count: None,
        peer_skipped_links: None,
        peer_measurement_complete: None,
        excluded_peer_count: None,
        excluded_items,
        caveats,
    })
}

fn byte_range((start, end): (u64, u64), size: u64) -> (u64, u64) {
    (start.saturating_mul(size), end.saturating_mul(size))
}
#[test]
fn ranges_intersection_computes_exact_shared_and_exclusive_bytes() {
    let mut t = vec![(0, 100), (120, 200), (300, 400)];
    let mut p = vec![(50, 150), (180, 250), (500, 600)];
    merge_ranges(&mut t);
    merge_ranges(&mut p);
    let total_t = ranges_len(&t); // 100 + 80 + 100 = 280
    let shared = ranges_intersection_len(&t, &p); // [50,100)=50 + [120,150)=30 + [180,200)=20 => 100
    assert_eq!(total_t, 280);
    assert_eq!(shared, 100);
    assert_eq!(total_t - shared, 180);
}

#[test]
fn mixed_volume_bytes() {
    let ranges = std::collections::HashMap::from([
        (1, vec![byte_range((0, 2), 4096), byte_range((1, 2), 4096)]),
        (2, vec![byte_range((0, 1), 65536)]),
    ]);
    assert_eq!(sweep_cluster_sharing(&ranges), (69632, 4096));
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn sweep_cluster_sharing_handles_overlap_and_disjoint_ranges() {
        let mut map = HashMap::new();
        // 两个文件共享 [10, 20)，文件1独享 [0, 10)，文件2独享 [20, 25)，三个文件共享 [12, 15)
        map.insert(1u64, vec![(0, 20), (10, 25), (12, 15)]);
        let (unique, shared) = sweep_cluster_sharing(&map);
        // unique: [0,10)=10 + [20,25)=5 => 15
        // shared: [10,20)=10 (其中 [12,15) active=3 仍属于 shared)
        assert_eq!(unique, 15);
        assert_eq!(shared, 10);
    }

    #[test]
    fn probe_deep_clusters_dedupes_hardlinks_and_reports_extents() {
        let tmp = tempfile::tempdir().unwrap();
        let a = tmp.path().join("a.bin");
        let b = tmp.path().join("b.bin");
        let mut f = File::create_new(&a).unwrap();
        f.write_all(&vec![0x5Au8; 16 * 1024]).unwrap();
        f.sync_all().unwrap();
        drop(f);
        std::fs::hard_link(&a, &b).unwrap();

        let stats = probe_deep_clusters(
            tmp.path(),
            &DeepProbeOptions {
                measurement_scope: "unit-test".into(),
                cloned_bytes_reported: Some(12345),
                cancel: CancelToken::default(),
                ..Default::default()
            },
        )
        .unwrap();

        assert_eq!(stats.hardlink_deduped_files, 1);
        assert_eq!(stats.logical_bytes, 16 * 1024);
        assert_eq!(stats.cloned_bytes_reported, Some(12345));
        assert!(stats.cluster_bytes >= 512);
        assert!(stats.deduped_total_physical_bytes > 0 || stats.unallocated_or_delayed_bytes > 0);
    }

    #[test]
    fn peer_read_failure_marks_measurement_incomplete_and_warns_about_underestimation() {
        use std::os::windows::fs::OpenOptionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("target");
        let peer_ok = tmp.path().join("peer-ok");
        let peer_missing = tmp.path().join("peer-missing");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::create_dir_all(&peer_ok).unwrap();

        let mut tf = File::create_new(target.join("a.bin")).unwrap();
        tf.write_all(&vec![0x11u8; 8192]).unwrap();
        tf.sync_all().unwrap();
        drop(tf);

        let locked_path = peer_ok.join("locked.bin");
        let mut pf = File::create_new(&locked_path).unwrap();
        pf.write_all(&vec![0x22u8; 8192]).unwrap();
        pf.sync_all().unwrap();
        drop(pf);

        // 以独占无共享模式打开对照文件，模拟对照工作树文件被占用/不可读
        let _exclusive_hold = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(0)
            .open(&locked_path)
            .unwrap();

        let stats = probe_deep_clusters_vs_peers(
            &target,
            &[peer_ok.as_path(), peer_missing.as_path()],
            &DeepProbeOptions {
                measurement_scope: "unit-peer-failure".into(),
                unreadable_peer_count: 1,
                excluded_peer_notes: vec!["unreadable-peer-worktree(1)".into()],
                cancel: CancelToken::default(),
                ..Default::default()
            },
        )
        .unwrap();

        // 目标自身完整，但对照工作树存在不可读文件 + 不可读根 + 外部发现阶段不可读对照 -> 整体必须标记为不完整
        assert_eq!(stats.target_measurement_complete, Some(true));
        assert_eq!(stats.target_failed_count, Some(0));
        assert_eq!(stats.peer_measurement_complete, Some(false));
        assert!(stats.peer_failed_count.unwrap() >= 3);
        assert!(stats.failed_count >= 3);
        assert!(!stats.measurement_complete);
        assert_eq!(stats.excluded_peer_count, Some(2));
        assert!(
            stats
                .caveats
                .iter()
                .any(|c| c.contains("可能被低估") && c.contains("可能被高估")),
            "caveats must warn about shared underestimation / exclusive overestimation: {:?}",
            stats.caveats
        );
        assert!(
            stats
                .caveats
                .iter()
                .any(|c| c.contains("不得直接视为删除后必然释放的磁盘空间")),
            "caveats must disclaim exclusive != guaranteed reclaimable space: {:?}",
            stats.caveats
        );
    }
}
