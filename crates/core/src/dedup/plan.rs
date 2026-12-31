//! 只读物理映射分析与内容组主本选择（与文件系统无关的纯函数）。

use crate::stats::{ExtentKind, ExtentRun, normalize_mappings};
use serde::Serialize;

/// 一个文件的只读物理映射快照：按卷与 VCN 排序的区间及卷能力。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhysicalSnapshot {
    pub volume: String,
    pub cluster_bytes: u64,
    pub file_id: String,
    pub logical_bytes: u64,
    pub nlinks: u32,
    pub is_sparse: bool,
    pub mappings: Vec<ExtentRun>,
    /// 映射完整性：从 VCN 0 覆盖到逻辑文件末尾。
    pub mapping_complete: bool,
}

/// 已映射物理簇区间并集（不重复计数）。区间为半开 `[start, end)`。
pub fn union_bytes(ranges: &[(u64, u64)]) -> u64 {
    let mut sorted: Vec<(u64, u64)> = ranges.iter().copied().filter(|(s, e)| e > s).collect();
    if sorted.is_empty() {
        return 0;
    }
    sorted.sort_unstable();
    let mut total = 0u64;
    let (mut cur_s, mut cur_e) = sorted[0];
    for &(s, e) in &sorted[1..] {
        if s <= cur_e {
            cur_e = cur_e.max(e);
        } else {
            total = total.saturating_add(cur_e - cur_s);
            cur_s = s;
            cur_e = e;
        }
    }
    total.saturating_add(cur_e - cur_s)
}

/// 合并重叠或相邻区间，返回有序不相交集合。
pub fn merge_ranges(ranges: &[(u64, u64)]) -> Vec<(u64, u64)> {
    let mut sorted: Vec<(u64, u64)> = ranges.iter().copied().filter(|(s, e)| e > s).collect();
    sorted.sort_unstable();
    let mut out: Vec<(u64, u64)> = Vec::new();
    for (s, e) in sorted {
        if let Some(last) = out.last_mut()
            && s <= last.1
        {
            last.1 = last.1.max(e);
        } else {
            out.push((s, e));
        }
    }
    out
}

/// 两个有序不相交区间集合的交集总长度。
pub fn intersect_bytes(a: &[(u64, u64)], b: &[(u64, u64)]) -> u64 {
    let mut total = 0u64;
    let (mut i, mut j) = (0usize, 0usize);
    while i < a.len() && j < b.len() {
        let s = a[i].0.max(b[j].0);
        let e = a[i].1.min(b[j].1);
        if e > s {
            total = total.saturating_add(e - s);
        }
        if a[i].1 <= b[j].1 {
            i += 1;
        } else {
            j += 1;
        }
    }
    total
}

/// 文件在 `[0, aligned_clusters)` 内的有序映射分类区间（另以 `is_tail` 标出非对齐尾部）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PositionalSegment {
    pub start_cluster: u64,
    pub end_cluster: u64,
    pub kind: ExtentKind,
    pub lcn: i64,
    pub is_tail: bool,
}

impl PositionalSegment {
    pub fn clusters(&self) -> u64 {
        self.end_cluster.saturating_sub(self.start_cluster)
    }
}

/// 展开一个文件的 VCN 分段：映射缺失/重叠/截断的位置归入 Unknown，不当作已映射或空洞。
/// 稀疏洞、延迟分配或未知位置都不会被当作共享物理簇。
pub fn positional_segments(
    snapshot: &PhysicalSnapshot,
    aligned_clusters: u64,
) -> Vec<PositionalSegment> {
    let mut segs: Vec<_> = normalize_mappings(aligned_clusters, &snapshot.mappings)
        .into_iter()
        .map(|(s, e, kind, lcn)| PositionalSegment {
            start_cluster: s,
            end_cluster: e,
            kind,
            lcn,
            is_tail: false,
        })
        .collect();
    segs.sort_unstable_by_key(|v| (v.start_cluster, v.end_cluster));
    let total_clusters = if snapshot.cluster_bytes == 0 {
        aligned_clusters
    } else {
        snapshot.logical_bytes.div_ceil(snapshot.cluster_bytes)
    };
    if total_clusters > aligned_clusters {
        segs.push(PositionalSegment {
            start_cluster: aligned_clusters,
            end_cluster: total_clusters,
            kind: ExtentKind::Mapped,
            lcn: -1,
            is_tail: true,
        });
    }
    segs
}

/// 两个同卷文件在对应 VCN 位置的共享情况（单位：簇）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PositionalRelation {
    /// 对应位置指向相同物理 LCN 的完整簇数。
    pub shared_clusters: u64,
    /// 双方已映射但对应位置物理簇不同的完整簇数（可规划克隆）。
    pub distinct_clusters: u64,
    /// 任一方未映射（稀疏/延迟/未知）的完整簇数。
    pub unmapped_clusters: u64,
    /// 计划可克隆的完整簇数（仅映射完整且双方可规划时非零）。
    pub cloneable_clusters: u64,
}

/// 按双方边界切分两个文件对应位置的有序映射，仅同卷且对应 LCN 相等判为已共享。
/// 不比较区间集合是否相等，也不跨卷比较 LCN。
pub fn compare_positional(
    src: &PhysicalSnapshot,
    dst: &PhysicalSnapshot,
    src_segs: &[PositionalSegment],
    dst_segs: &[PositionalSegment],
    aligned_clusters: u64,
) -> PositionalRelation {
    let mut out = PositionalRelation::default();
    if src.volume != dst.volume {
        return out;
    }
    if src.cluster_bytes != dst.cluster_bytes || src.cluster_bytes == 0 {
        return out;
    }
    let (mut i, mut j) = (0usize, 0usize);
    while i < src_segs.len() && j < dst_segs.len() {
        let a = src_segs[i];
        let b = dst_segs[j];
        if a.is_tail || b.is_tail {
            break;
        }
        let start = a.start_cluster.max(b.start_cluster);
        let end = a.end_cluster.min(b.end_cluster).min(aligned_clusters);
        if end > start {
            let len = end - start;
            match (a.kind, b.kind) {
                (ExtentKind::Mapped, ExtentKind::Mapped) if a.lcn >= 0 && b.lcn >= 0 => {
                    let a_lcn = a.lcn as u64 + (start - a.start_cluster);
                    let b_lcn = b.lcn as u64 + (start - b.start_cluster);
                    if a_lcn == b_lcn {
                        out.shared_clusters = out.shared_clusters.saturating_add(len);
                    } else {
                        out.distinct_clusters = out.distinct_clusters.saturating_add(len);
                    }
                }
                _ => out.unmapped_clusters = out.unmapped_clusters.saturating_add(len),
            }
        }
        if a.end_cluster <= b.end_cluster {
            i += 1;
        } else {
            j += 1;
        }
    }
    if src.mapping_complete && dst.mapping_complete && src.logical_bytes == dst.logical_bytes {
        out.cloneable_clusters = out.distinct_clusters;
    }
    out
}

/// 已映射物理区间（单位与 `ExtentRun` 的 LCN 簇号一致）。
pub fn physical_ranges(snapshot: &PhysicalSnapshot) -> Vec<(u64, u64)> {
    snapshot
        .mappings
        .iter()
        .filter(|r| r.lcn >= 0 && r.clusters > 0)
        .map(|r| {
            let l = r.lcn as u64;
            (l, l.saturating_add(r.clusters))
        })
        .collect()
}

/// 纯函数：用源文件替换目标文件物理簇后的映射区间模拟（只用于并集估算，不代表写入授权）。
/// `plans` 每个元素为 `(目标偏移字节, 长度字节, 源起始 LCN)`；返回模拟后目标仍持有的物理簇区间。
pub fn simulated_physical_after_plans(
    target: &PhysicalSnapshot,
    plans: &[(u64, u64, u64)],
    cluster_bytes: u64,
) -> Vec<(u64, u64)> {
    if cluster_bytes == 0 || plans.is_empty() {
        return physical_ranges(target);
    }
    // 尾簇与预分配区仍属于目标文件，只有计划覆盖的字节区间改变映射。
    let segs = &target.mappings;
    let mut out: Vec<(u64, u64)> = Vec::new();
    for seg in segs {
        if seg.lcn < 0 {
            continue;
        }
        let seg_start = seg.vcn_start * cluster_bytes;
        let seg_end = (seg.vcn_start + seg.clusters) * cluster_bytes;
        let mut cursor = seg_start;
        for &(dst_off, len, src_lcn) in plans {
            let pe = dst_off.saturating_add(len);
            if pe <= cursor || dst_off >= seg_end {
                continue;
            }
            let keep_end = dst_off.min(seg_end).max(cursor);
            if keep_end > cursor {
                let l = seg.lcn as u64 + (cursor - seg_start) / cluster_bytes;
                let clusters = (keep_end - cursor) / cluster_bytes;
                out.push((l, l.saturating_add(clusters)));
                cursor = keep_end;
            }
            let replaced_end = pe.min(seg_end).max(cursor);
            if replaced_end > cursor {
                let clusters = (replaced_end - cursor) / cluster_bytes;
                let src = src_lcn + (cursor - dst_off) / cluster_bytes;
                out.push((src, src.saturating_add(clusters)));
                cursor = replaced_end;
            }
        }
        if cursor < seg_end {
            let l = seg.lcn as u64 + (cursor - seg_start) / cluster_bytes;
            let clusters = (seg_end - cursor) / cluster_bytes;
            out.push((l, l.saturating_add(clusters)));
        }
    }
    out
}

/// 可克隆区间描述（纯函数用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CloneSpan {
    pub target_offset: u64,
    pub length: u64,
    pub source_lcn: u64,
    pub target_lcn: u64,
    pub clusters: u64,
}

/// 计算源→目标（目标为被替换物理簇的克隆目标）需要克隆的完整簇区间。
/// 仅同卷、不同文件身份、映射完整、长度一致时进行；对应 LCN 相同的区间跳过；尾部不克隆。
/// 返回区间按目标偏移有序并合并连续段。
pub fn clone_spans(
    src: &PhysicalSnapshot,
    dst: &PhysicalSnapshot,
    src_segs: &[PositionalSegment],
    dst_segs: &[PositionalSegment],
    aligned_clusters: u64,
) -> Vec<CloneSpan> {
    let mut out: Vec<CloneSpan> = Vec::new();
    if src.volume != dst.volume
        || src.file_id == dst.file_id
        || src.cluster_bytes != dst.cluster_bytes
        || src.cluster_bytes == 0
        || src.logical_bytes != dst.logical_bytes
        || !src.mapping_complete
        || !dst.mapping_complete
    {
        return out;
    }
    let cluster_bytes = src.cluster_bytes;
    let (mut i, mut j) = (0usize, 0usize);
    while i < src_segs.len() && j < dst_segs.len() {
        let a = src_segs[i];
        let b = dst_segs[j];
        if a.is_tail || b.is_tail {
            break;
        }
        let start = a.start_cluster.max(b.start_cluster);
        let end = a.end_cluster.min(b.end_cluster).min(aligned_clusters);
        if end > start
            && a.kind == ExtentKind::Mapped
            && b.kind == ExtentKind::Mapped
            && a.lcn >= 0
            && b.lcn >= 0
        {
            let a_lcn = a.lcn as u64 + (start - a.start_cluster);
            let b_lcn = b.lcn as u64 + (start - b.start_cluster);
            if a_lcn != b_lcn {
                if let Some(last) = out.last_mut()
                    && last.target_offset + last.length == start * cluster_bytes
                    && last.source_lcn + last.clusters == a_lcn
                    && last.target_lcn + last.clusters == b_lcn
                {
                    last.length = last.length.saturating_add((end - start) * cluster_bytes);
                    last.clusters = last.clusters.saturating_add(end - start);
                } else {
                    out.push(CloneSpan {
                        target_offset: start * cluster_bytes,
                        length: (end - start) * cluster_bytes,
                        source_lcn: a_lcn,
                        target_lcn: b_lcn,
                        clusters: end - start,
                    });
                }
            }
        }
        if a.end_cluster <= b.end_cluster {
            i += 1;
        } else {
            j += 1;
        }
    }
    out
}

/// 内容组主本选择：优先复用已有共享组（与其它成员共享簇最多），其次物理连续性（映射分段少），
/// 最后以稳定文件身份字符串排序。返回主本在 `members` 中的下标。
pub fn choose_master(members: &[PhysicalSnapshot]) -> usize {
    if members.is_empty() {
        return 0;
    }
    let aligned: Vec<u64> = members
        .iter()
        .map(|m| m.logical_bytes.checked_div(m.cluster_bytes).unwrap_or(0))
        .collect();
    let segs: Vec<Vec<PositionalSegment>> = members
        .iter()
        .zip(&aligned)
        .map(|(m, a)| positional_segments(m, *a))
        .collect();
    let mut shared = vec![0u64; members.len()];
    for i in 0..members.len() {
        for j in (i + 1)..members.len() {
            let rel = compare_positional(
                &members[i],
                &members[j],
                &segs[i],
                &segs[j],
                aligned[i].min(aligned[j]),
            );
            shared[i] = shared[i].saturating_add(rel.shared_clusters);
            shared[j] = shared[j].saturating_add(rel.shared_clusters);
        }
    }
    let mut continuity: Vec<Option<usize>> = vec![None; members.len()];
    let mut best = 0usize;
    for i in 1..members.len() {
        let better = match shared[i].cmp(&shared[best]) {
            std::cmp::Ordering::Greater => true,
            std::cmp::Ordering::Less => false,
            std::cmp::Ordering::Equal => {
                let ci = *continuity[i].get_or_insert_with(|| continuity_score(&members[i]));
                let cb = *continuity[best].get_or_insert_with(|| continuity_score(&members[best]));
                match ci.cmp(&cb) {
                    std::cmp::Ordering::Less => true,
                    std::cmp::Ordering::Greater => false,
                    std::cmp::Ordering::Equal => members[i].file_id < members[best].file_id,
                }
            }
        };
        if better {
            best = i;
        }
    }
    best
}

/// 物理连续性评分：已映射物理区间合并后的段数；段数越少越连续。
pub fn continuity_score(s: &PhysicalSnapshot) -> usize {
    merge_ranges(&physical_ranges(s)).len()
}

/// 单个卷的物理并集摘要（独立于内容分组）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PhysicalVolumeSummary {
    pub volume: String,
    pub cluster_bytes: u64,
    pub mapped_union_bytes: u64,
    pub unallocated_or_delayed_bytes: u64,
    pub unknown_bytes: u64,
    pub tail_bytes: u64,
    pub file_count: u64,
}

/// 计算单个卷在给定文件集合内的物理并集与未映射分类（相同物理簇不重复计数）。
pub fn analyze_physical_snapshot(
    files: &[PhysicalSnapshot],
    volume: &str,
    cluster_bytes: u64,
) -> PhysicalVolumeSummary {
    let mut ranges: Vec<(u64, u64)> = Vec::new();
    let mut unalloc = 0u64;
    let mut unknown = 0u64;
    let mut tail = 0u64;
    let mut count = 0u64;
    for f in files.iter().filter(|f| f.volume == volume) {
        count += 1;
        ranges.extend(physical_ranges(f));
        let aligned = f.logical_bytes.checked_div(cluster_bytes).unwrap_or(0);
        for seg in positional_segments(f, aligned) {
            if seg.is_tail {
                continue;
            }
            let bytes = seg.clusters().saturating_mul(cluster_bytes);
            match seg.kind {
                ExtentKind::Mapped => {}
                _ if f.is_sparse => unalloc = unalloc.saturating_add(bytes),
                _ => unknown = unknown.saturating_add(bytes),
            }
        }
        tail = tail.saturating_add(if cluster_bytes == 0 {
            0
        } else {
            f.logical_bytes % cluster_bytes
        });
    }
    PhysicalVolumeSummary {
        volume: volume.to_owned(),
        cluster_bytes,
        mapped_union_bytes: union_bytes(&ranges).saturating_mul(cluster_bytes),
        unallocated_or_delayed_bytes: unalloc,
        unknown_bytes: unknown,
        tail_bytes: tail,
        file_count: count,
    }
}

/// 单份文件的计划结果（按内容组内成员顺序）：主本与可克隆区间。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MemberPlan {
    pub master_index: usize,
    pub spans: Vec<CloneSpan>,
    pub already_shared_clusters: u64,
    pub unmapped_clusters: u64,
    pub distinct_clusters: u64,
}

/// 纯函数：计算一个同卷同长度文件组的计划与物理并集变化。
/// `members` 中所有成员必须内容相同、同卷同长度；`other_ranges` 为范围内其他文件持有的物理区间
///（单位：簇），用于扣除仍被其它文件引用的旧物理簇，避免重复估算。返回组内各成员的计划和
/// 组前后的物理并集字节数。
pub fn plan_content_group(
    members: &[PhysicalSnapshot],
    other_ranges: &[(u64, u64)],
    cluster_bytes: u64,
) -> (usize, Vec<MemberPlan>, u64, u64, u64, u64) {
    if members.is_empty() || cluster_bytes == 0 {
        return (0, Vec::new(), 0, 0, 0, 0);
    }
    let master_idx = choose_master(members);
    let master = &members[master_idx];
    let aligned = master.logical_bytes / cluster_bytes;
    let master_segs = positional_segments(master, aligned);
    let mut plans = vec![MemberPlan::default(); members.len()];
    let mut group_old: Vec<(u64, u64)> = Vec::new();
    let mut group_new: Vec<(u64, u64)> = Vec::new();
    let mut already_shared_clusters = 0u64;
    for (idx, member) in members.iter().enumerate() {
        group_old.extend(physical_ranges(member));
        if idx == master_idx {
            group_new.extend(physical_ranges(member));
            plans[idx] = MemberPlan {
                master_index: master_idx,
                ..Default::default()
            };
            continue;
        }
        let member_segs = positional_segments(member, aligned);
        let rel = compare_positional(master, member, &master_segs, &member_segs, aligned);
        let spans = clone_spans(master, member, &master_segs, &member_segs, aligned);
        already_shared_clusters = already_shared_clusters.saturating_add(rel.shared_clusters);
        let plan_input: Vec<(u64, u64, u64)> = spans
            .iter()
            .map(|s| (s.target_offset, s.length, s.source_lcn))
            .collect();
        group_new.extend(simulated_physical_after_plans(
            member,
            &plan_input,
            cluster_bytes,
        ));
        plans[idx] = MemberPlan {
            master_index: master_idx,
            spans,
            already_shared_clusters: rel.shared_clusters,
            unmapped_clusters: rel.unmapped_clusters,
            distinct_clusters: rel.distinct_clusters,
        };
    }
    let _ = already_shared_clusters;
    let mut before = group_old;
    before.extend_from_slice(other_ranges);
    let mut after = group_new;
    after.extend_from_slice(other_ranges);
    let before_bytes = union_bytes(&before).saturating_mul(cluster_bytes);
    let after_bytes = union_bytes(&after).saturating_mul(cluster_bytes);
    (
        master_idx,
        plans,
        before_bytes,
        after_bytes,
        before_bytes,
        after_bytes,
    )
}
