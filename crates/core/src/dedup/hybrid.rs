//! 实验性固定块阶段。整文件阶段之后只替换扫描范围内独占的完整块。
use super::{
    execute::{changed, check_meta, maps_to, protect},
    index::Cache,
    model::*,
    resources::Budget,
    scan::ScanRoot,
};
use crate::{
    CancelToken, Error, Result,
    stats::{FileExtentSummary, query_file_extents_with_cluster},
    storage::platform::duplicate_range,
};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs::File,
    io::{Read, Seek, SeekFrom},
    path::Path,
    time::Instant,
};
use windows::Win32::Foundation::ERROR_BLOCK_TOO_MANY_REFERENCES;

const BLOCK: u64 = 64 << 10;
const LIMIT: usize = 64;
const MAX_RANGE: u64 = 1 << 30;

#[derive(Default, Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HybridReport {
    pub whole_file_bytes: u64,
    pub additional_bytes: u64,
    pub total_bytes: u64,
    pub hash_read_bytes: u64,
    pub matched_blocks: u64,
    pub planned_calls: usize,
    pub calls_per_gib: f64,
    pub actual_calls: usize,
    pub confirmed_bytes: u64,
    pub remaining_calls: usize,
    pub merge_ratio: f64,
    pub extent_limit_skips: u64,
    pub fragmented_blocks: u64,
    pub ranges: Vec<BlockRange>,
    pub elapsed_ms: u64,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BlockRange {
    // 下标对应同一份报告的 files，避免每个块重复保存路径。
    pub source: usize,
    pub target: usize,
    pub source_offset: u64,
    pub target_offset: u64,
    pub length: u64,
    pub extents_before: usize,
    pub predicted_extents: usize,
    pub actual_extents: Option<usize>,
    pub continuous_extents: Option<usize>,
    pub attempts: usize,
    #[serde(skip)]
    source_map: Map,
    #[serde(skip)]
    target_map: Map,
    #[serde(skip)]
    alternate_map: Map,
    #[serde(skip)]
    alternate: Option<Location>,
}

type Map = Vec<DedupExtent>;

fn snapshot(ext: &FileExtentSummary) -> Result<Map> {
    if !ext.mapping_complete || ext.mappings.iter().any(|r| r.lcn < 0) {
        return Err(changed("无法复测完整物理映射"));
    }
    Ok(ext
        .mappings
        .iter()
        .map(|r| DedupExtent {
            vcn_start: r.vcn_start,
            lcn: r.lcn,
            clusters: r.clusters,
        })
        .collect())
}

fn append(map: &mut Map, run: DedupExtent) {
    if let Some(last) = map.last_mut()
        && last.vcn_start + last.clusters == run.vcn_start
        && last.lcn + last.clusters as i64 == run.lcn
    {
        last.clusters += run.clusters;
    } else {
        map.push(run);
    }
}

// 用源连续簇替换目标区间，保留两端可能被切开的片段。
fn replace(map: &Map, start: u64, n: u64, lcn: u64) -> Map {
    let mut out = Vec::with_capacity(map.len() + 2);
    let end = start + n;
    for &r in map {
        let right = r.vcn_start + r.clusters;
        if right <= start || r.vcn_start >= end {
            append(&mut out, r);
            continue;
        }
        if r.vcn_start < start {
            append(
                &mut out,
                DedupExtent {
                    clusters: start - r.vcn_start,
                    ..r
                },
            );
        }
        if r.vcn_start <= start {
            append(
                &mut out,
                DedupExtent {
                    vcn_start: start,
                    clusters: n,
                    lcn: lcn as i64,
                },
            );
        }
        if right > end {
            append(
                &mut out,
                DedupExtent {
                    vcn_start: end,
                    clusters: right - end,
                    lcn: r.lcn + (end - r.vcn_start) as i64,
                },
            );
        }
    }
    out
}

// 返回相对于区间起点的映射，允许块内跨越物理断点。
fn slice(map: &Map, start: u64, n: u64) -> Map {
    let mut out = Map::new();
    for r in map {
        let a = start.max(r.vcn_start);
        let b = (start + n).min(r.vcn_start + r.clusters);
        if a < b && r.lcn >= 0 {
            append(
                &mut out,
                DedupExtent {
                    vcn_start: a - start,
                    lcn: r.lcn + (a - r.vcn_start) as i64,
                    clusters: b - a,
                },
            );
        }
    }
    out
}

fn independent(a: &[DedupExtent], b: &[DedupExtent]) -> bool {
    a.iter().all(|x| {
        b.iter()
            .all(|y| x.lcn + x.clusters as i64 <= y.lcn || y.lcn + y.clusters as i64 <= x.lcn)
    })
}

fn shared_intervals<'a>(maps: impl Iterator<Item = &'a Map>) -> Vec<(u64, u64)> {
    let mut events = Vec::new();
    for r in maps.flatten().filter(|r| r.lcn >= 0) {
        events.push((r.lcn as u64, 1i64));
        events.push((r.lcn as u64 + r.clusters, -1));
    }
    events.sort_unstable();
    let (mut refs, mut prev) = (0, 0);
    let mut result = Vec::new();
    for (at, delta) in events {
        if refs > 1 && prev < at {
            result.push((prev, at));
        }
        refs += delta;
        prev = at;
    }
    result
}

#[derive(Debug, Clone, Copy)]
struct Location {
    file: usize,
    offset: u64,
}

fn root<'a>(roots: &'a [ScanRoot], f: &DedupFileInfo) -> Result<&'a ScanRoot> {
    roots
        .iter()
        .find(|r| r.workspace_id == f.workspace_id)
        .ok_or_else(|| crate::unsafe_path("工作空间未授权"))
}

fn read_at(mut file: &File, offset: u64, buf: &mut [u8]) -> Result<()> {
    file.seek(SeekFrom::Start(offset))?;
    file.read_exact(buf)?;
    Ok(())
}

struct Session<'a> {
    files: &'a [DedupFileInfo],
    roots: &'a [ScanRoot],
    cancel: &'a CancelToken,
    budget: &'a mut Budget,
}

impl Session<'_> {
    fn candidates(
        &mut self,
        indices: &[usize],
        maps: &[Map],
        skipped: &HashSet<&std::path::PathBuf>,
        report: &mut HybridReport,
    ) -> Result<()> {
        let shared = shared_intervals(indices.iter().map(|&i| &maps[i]));
        let mut order: Vec<_> = indices
            .iter()
            .copied()
            .filter(|&i| {
                let f = &self.files[i];
                f.copy_eligible
                    && !skipped.contains(&f.path)
                    && f.mapping_complete
                    && f.logical_bytes >= 4 * BLOCK
                    && f.cluster_bytes != 0
                    && BLOCK.is_multiple_of(f.cluster_bytes)
                    && !maps[i].is_empty()
                    && maps[i].len() <= LIMIT
            })
            .collect();
        // 优先复用已有共享区间，避免把独立副本选为主本后没有可释放的目标。
        let overlaps = |l: u64, n: u64| {
            shared
                .get(shared.partition_point(|&(_, end)| end <= l))
                .is_some_and(|&(start, _)| start < l + n)
        };
        order.sort_by_key(|&i| &self.files[i].path);
        let count: u64 = order
            .iter()
            .map(|&i| self.files[i].logical_bytes / BLOCK)
            .sum();
        if order.len() < 2 {
            return Ok(());
        }
        // 摘要分桶，同一内容只落入一批。每轮重读计入预算，桶偏斜超过容量时明确失败。
        let capacity = (self.budget.remaining_memory() / 2 / 256).max(1).min(count);
        self.budget.memory(capacity * 256, Path::new("."))?;
        let batches = if count <= capacity {
            1
        } else {
            count.saturating_mul(2).div_ceil(capacity)
        };
        let mut buf = vec![0; BLOCK as usize];
        for batch in 0..batches {
            let mut index = HashMap::<[u8; 32], (Location, Option<Location>)>::new();
            // 按块选择主本，避免某文件的其他区间新增共享后改变主本排序。
            for shared_first in [true, false] {
                for &i in &order {
                    if shared_first && !maps[i].iter().any(|r| overlaps(r.lcn as u64, r.clusters)) {
                        continue;
                    }
                    self.cancel.check()?;
                    let f = &self.files[i];
                    let handle = protect(f, root(self.roots, f)?, false)?;
                    let n = BLOCK / f.cluster_bytes;
                    for b in 0..f.logical_bytes / BLOCK {
                        self.cancel.check()?;
                        let parts = slice(&maps[i], b * n, n);
                        if parts.iter().map(|r| r.clusters).sum::<u64>() != n {
                            continue;
                        }
                        if parts.iter().any(|r| overlaps(r.lcn as u64, r.clusters)) != shared_first
                        {
                            continue;
                        }
                        if batch == 0 && parts.len() > 1 {
                            report.fragmented_blocks += 1;
                        }
                        let offset = b * BLOCK;
                        self.budget.read(BLOCK, &f.path)?;
                        read_at(&handle.file, offset, &mut buf)?;
                        report.hash_read_bytes += BLOCK;
                        let key: [u8; 32] = Sha256::digest(&buf).into();
                        if u64::from_le_bytes(key[..8].try_into().unwrap()) % batches != batch {
                            continue;
                        }
                        let loc = Location { file: i, offset };
                        let Some((src, alt)) = index.get_mut(&key) else {
                            if index.len() as u64 >= capacity {
                                return Err(Error::new(
                                    "MEMORY_BUDGET_EXCEEDED",
                                    "dedup",
                                    "块摘要分桶超过内存预算",
                                )
                                .at(&f.path));
                            }
                            index.insert(key, (loc, None));
                            continue;
                        };
                        if shared_first || f.attrs & 1 != 0 || src.file == i {
                            if alt.is_none()
                                && independent(
                                    &parts,
                                    &slice(&maps[src.file], src.offset / f.cluster_bytes, n),
                                )
                            {
                                *alt = Some(loc);
                            }
                            continue;
                        }
                        self.budget.memory(512, &f.path)?;
                        report.ranges.push(BlockRange {
                            source: src.file,
                            target: i,
                            source_offset: src.offset,
                            target_offset: offset,
                            length: BLOCK,
                            source_map: Map::new(),
                            target_map: Map::new(),
                            alternate_map: Map::new(),
                            alternate: alt.filter(|a| a.file != i),
                            extents_before: 0,
                            predicted_extents: 0,
                            actual_extents: None,
                            continuous_extents: None,
                            attempts: 0,
                        });
                    }
                    check_meta(&handle.file, f)?;
                }
            }
        }
        self.budget.release_memory(capacity * 256);
        Ok(())
    }
}

impl BlockRange {
    fn predict(&self, map: &Map, unit: u64) -> Map {
        let mut out = map.clone();
        for run in &self.source_map {
            out = replace(
                &out,
                self.target_offset / unit + run.vcn_start,
                run.clusters,
                run.lcn as u64,
            );
        }
        out
    }
}
fn matches(map: &FileExtentSummary, start: u64, expected: &Map) -> bool {
    map.mapping_complete
        && expected
            .iter()
            .all(|r| maps_to(map, start + r.vcn_start, r.clusters, r.lcn as u64))
}

fn merge(ranges: &mut Vec<BlockRange>) {
    ranges.sort_unstable_by_key(|r| (r.target, r.target_offset));
    ranges.dedup_by(|next, prev| {
        if prev.source != next.source
            || prev.target != next.target
            || prev.length >= MAX_RANGE
            || prev.source_offset + prev.length != next.source_offset
            || prev.target_offset + prev.length != next.target_offset
        {
            return false;
        }
        prev.alternate = prev.alternate.filter(|a| {
            next.alternate
                .is_some_and(|b| a.file == b.file && a.offset + prev.length == b.offset)
        });
        prev.length += next.length;
        true
    });
}

fn compare(
    a: &File,
    b: &File,
    r: &BlockRange,
    cancel: &CancelToken,
    e: &mut DedupExecution,
) -> Result<()> {
    let mut left = vec![0; BLOCK as usize];
    let mut right = left.clone();
    for off in (0..r.length).step_by(BLOCK as usize) {
        cancel.check()?;
        read_at(a, r.source_offset + off, &mut left)?;
        read_at(b, r.target_offset + off, &mut right)?;
        e.verification_read_bytes += 2 * BLOCK;
        if left != right {
            return Err(changed("固定块内容不同"));
        }
    }
    Ok(())
}

fn allowed(before: usize, after: usize, len: u64) -> bool {
    // 每 GiB 至多 16384 次调用。连续长区间允许多一次切分，已有碎片较多时限制相对增长。
    before < LIMIT
        && after <= LIMIT
        && after <= before * 2 + 1 + usize::from(len >= 2 * BLOCK)
        && len >= BLOCK
}

fn within_prediction(before: usize, predicted: usize, actual: &Map, length: u64) -> bool {
    // ReFS 可把连续物理区间拆成多条检索记录。预测偏差按连续区间比较，
    // 64 段上限和增长预算仍按未经合并的实际记录数判断。
    continuous_count(actual) <= predicted && allowed(before, actual.len(), length)
}

fn continuous_count(map: &Map) -> usize {
    map.chunk_by(|a, b| {
        a.vcn_start + a.clusters == b.vcn_start && a.lcn + a.clusters as i64 == b.lcn
    })
    .count()
}

impl Session<'_> {
    fn submit(&mut self, r: &mut BlockRange, e: &mut DedupExecution) -> Result<()> {
        let (src, dst) = (&self.files[r.source], &self.files[r.target]);
        let unit = dst.cluster_bytes;
        if src.volume != dst.volume
            || src.file_id == dst.file_id
            || unit != src.cluster_bytes
            || dst.attrs & 1 != 0
            || r.source_offset + r.length > src.logical_bytes
            || r.target_offset + r.length > dst.logical_bytes
        {
            return Err(changed("固定块文件或区间不兼容"));
        }
        let source = protect(src, root(self.roots, src)?, false)?;
        let target = protect(dst, root(self.roots, dst)?, true)?;
        let (a, b) = (&source.file, &target.file);
        self.budget.read(4 * r.length, &dst.path)?;
        compare(a, b, r, self.cancel, e)?;
        let vcn = r.target_offset / unit;
        let mut ext_buf = vec![0u64; 8192];
        let sm = query_file_extents_with_cluster(a, unit, &mut ext_buf)?;
        let tm = query_file_extents_with_cluster(b, unit, &mut ext_buf)?;
        if !matches(&sm, r.source_offset / unit, &r.source_map) || !matches(&tm, vcn, &r.target_map)
        {
            return Err(changed("固定块物理映射已变化"));
        }
        let predicted = r.predict(&snapshot(&tm)?, unit).len();
        if sm.mappings.len() > LIMIT || !allowed(tm.mappings.len(), predicted, r.length) {
            return Err(Error::new(
                "EXTENT_LIMIT",
                "dedup",
                "提交前碎片预测超过限制",
            ));
        }
        check_meta(a, src)?;
        check_meta(b, dst)?;
        self.cancel.check()?;
        r.attempts += 1;
        duplicate_range(a, b, r.source_offset, r.target_offset, r.length)?;
        e.cloned_bytes += r.length;
        e.ranges.push(ExecutedRange {
            target: dst.path.clone(),
            offset: r.target_offset,
            length: r.length,
            verified: false,
            extents_before: tm.mappings.len(),
            extents_after: None,
        });
        let after = query_file_extents_with_cluster(b, unit, &mut ext_buf)?;
        r.actual_extents = Some(after.mappings.len());
        e.ranges.last_mut().unwrap().extents_after = r.actual_extents;
        if !matches(&after, vcn, &r.source_map) {
            return Err(Error::new("CLONE_FAILED", "dedup", "无法复核固定块共享"));
        }
        compare(a, b, r, self.cancel, e)?;
        check_meta(a, src)?;
        check_meta(b, dst)?;
        e.ranges.last_mut().unwrap().verified = true;
        e.newly_shared_bytes += r.length;
        let actual = snapshot(&after)?;
        r.continuous_extents = Some(continuous_count(&actual));
        if !within_prediction(tm.mappings.len(), predicted, &actual, r.length) {
            return Err(Error::new(
                "EXTENT_LIMIT",
                "dedup",
                "实测碎片超过预测，停止该文件",
            ));
        }
        Ok(())
    }

    fn execute(
        &mut self,
        report: &mut HybridReport,
        e: &mut DedupExecution,
        cache: &Cache,
        warnings: &mut Vec<String>,
    ) -> Result<()> {
        // 引用饱和属于物理簇。保存失败目标作为后续同内容区间的独立主本，
        // 重新打开句柄后仍须复核它的身份、内容和映射。
        let mut saturated: HashMap<&str, Map> = HashMap::new();
        let mut replacements = HashMap::<(usize, u64, u64), (Location, Map)>::new();
        for group in report.ranges.chunk_by_mut(|a, b| a.target == b.target) {
            let dst = &self.files[group[0].target];
            cache.mark(dst, false, warnings);
            let mut complete = true;
            for r in group {
                let before = e.cloned_bytes;
                let key = (r.source, r.source_offset, r.length);
                let blocked = saturated.entry(&dst.volume).or_default();
                let result = loop {
                    if independent(&r.source_map, blocked) {
                        let attempt = self.submit(r, e);
                        if e.cloned_bytes != before
                            || !attempt.as_ref().is_err_and(|err| {
                                err.os_code == Some(ERROR_BLOCK_TOO_MANY_REFERENCES.0 as i32)
                            })
                        {
                            break attempt;
                        }
                        blocked.extend_from_slice(&r.source_map);
                    }
                    if let Some(alt) = r.alternate.take() {
                        r.source = alt.file;
                        r.source_offset = alt.offset;
                        r.source_map = std::mem::take(&mut r.alternate_map);
                        continue;
                    }
                    if let Some((alt, map)) = replacements.get(&key)
                        && alt.file != r.target
                        && independent(map, blocked)
                    {
                        r.source = alt.file;
                        r.source_offset = alt.offset;
                        r.source_map = map.clone();
                        continue;
                    }
                    replacements.insert(
                        key,
                        (
                            Location {
                                file: r.target,
                                offset: r.target_offset,
                            },
                            r.target_map.clone(),
                        ),
                    );
                    break Err(Error::new(
                        "REFERENCE_LIMIT",
                        "dedup",
                        "相同内容来源的物理簇已达到引用上限",
                    ));
                };
                if let Err(err) = result {
                    let saturated = err.code == "REFERENCE_LIMIT";
                    if err.code != "EXTENT_LIMIT"
                        && (before != e.cloned_bytes
                            || !(saturated
                                || matches!(
                                    err.code,
                                    "FILE_IN_USE"
                                        | "ACCESS_DENIED"
                                        | "SCANNED_FILE_CHANGED"
                                        | "SOURCE_NOT_FOUND"
                                        | "UNSUPPORTED_FILE"
                                )))
                    {
                        return Err(err.at(&dst.path));
                    }
                    e.skipped.push(DedupSkip {
                        path: Some(dst.path.clone()),
                        reason: if saturated {
                            "reference-limit"
                        } else {
                            err.code
                        }
                        .into(),
                        detail: Some(format!("偏移 {}：{}", r.target_offset, err.message)),
                    });
                    complete = false;
                    break;
                }
            }
            if complete {
                cache.mark(dst, true, warnings);
                e.verified_files += 1;
            }
        }

        Ok(())
    }
}

fn process(
    plan: &mut DedupPlan,
    roots: &[ScanRoot],
    cancel: &CancelToken,
    budget: &mut Budget,
    cache: &Cache,
    report: &mut HybridReport,
) -> Result<()> {
    let files = &plan.files;
    let mut volumes = BTreeMap::<&str, Vec<usize>>::new();
    let mut maps = Vec::new();
    let mut targets = HashMap::new();
    for (i, f) in files.iter().enumerate() {
        budget.memory(256 + 128 * f.mappings.len() as u64, &f.path)?;
        volumes.entry(&f.volume).or_default().push(i);
        maps.push(f.mappings.clone());
        targets.insert(&f.path, i);
    }
    if plan.execute {
        let e = plan.execution.as_ref().unwrap();
        let mut ext_buf = vec![0u64; 8192];
        for path in e.ranges.iter().map(|r| &r.target).collect::<HashSet<_>>() {
            cancel.check()?;
            let i = targets[path];
            let f = &files[i];
            let handle = protect(f, root(roots, f)?, false)?;
            maps[i] = snapshot(&query_file_extents_with_cluster(
                &handle.file,
                f.cluster_bytes,
                &mut ext_buf,
            )?)?;
        }
    } else {
        for span in &plan.planned_clones {
            let i = targets[&span.target];
            let unit = files[i].cluster_bytes;
            maps[i] = replace(
                &maps[i],
                span.target_offset / unit,
                span.length / unit,
                span.source_lcn,
            );
        }
    }
    // 若整文件阶段遇忙或引用饱和，只按实际刷新后的并集计算，不能把跳过的收益再相加。
    if let Some(e) = &plan.execution
        && !e.skipped.is_empty()
    {
        let mut after = 0u64;
        for indices in volumes.values() {
            let ranges: Vec<_> = indices
                .iter()
                .flat_map(|&i| maps[i].iter())
                .filter(|r| r.lcn >= 0)
                .map(|r| (r.lcn as u64, r.lcn as u64 + r.clusters))
                .collect();
            after += super::union_bytes(&ranges) * files[indices[0]].cluster_bytes;
        }
        report.whole_file_bytes = plan
            .summary
            .mapped_physical_union_bytes
            .saturating_sub(after);
    }
    let skipped: HashSet<_> = plan
        .execution
        .iter()
        .flat_map(|e| &e.skipped)
        .filter_map(|s| s.path.as_ref())
        .collect();
    let mut session = Session {
        files,
        roots,
        cancel,
        budget,
    };
    for indices in volumes.values() {
        session.candidates(indices, &maps, &skipped, report)?;
    }
    report.matched_blocks = report.ranges.len() as u64;
    merge(&mut report.ranges);
    for r in &mut report.ranges {
        session.cancel.check()?;
        let unit = files[r.target].cluster_bytes;
        let n = r.length / unit;
        r.source_map = slice(&maps[r.source], r.source_offset / unit, n);
        r.target_map = slice(&maps[r.target], r.target_offset / unit, n);
        if let Some(a) = r.alternate {
            r.alternate_map = slice(&maps[a.file], a.offset / unit, n);
            if !independent(&r.source_map, &r.alternate_map) {
                r.alternate = None;
            }
        }
        session.budget.memory(
            48 * (r.source_map.len() + r.target_map.len() + r.alternate_map.len()) as u64,
            &files[r.target].path,
        )?;
    }
    let merged = report.ranges.len();
    if report.matched_blocks > 0 {
        report.merge_ratio = 1. - merged as f64 / report.matched_blocks as f64;
    }
    // 后续替换可能改变先前因增长比例被排除的区间。按文件复算到没有新增候选，
    // 保留模拟通过的实际顺序，确保执行看到的前置映射与规划一致。
    for group in report.ranges.chunk_by_mut(|a, b| a.target == b.target) {
        let i = group[0].target;
        let map = &mut maps[i];
        let mut accepted = 0;
        loop {
            let previous = accepted;
            for j in accepted..group.len() {
                session.cancel.check()?;
                let r = &mut group[j];
                let predicted = r.predict(map, files[i].cluster_bytes);
                if !allowed(map.len(), predicted.len(), r.length) {
                    continue;
                }
                r.extents_before = map.len();
                r.predicted_extents = predicted.len();
                *map = predicted;
                report.additional_bytes += r.length;
                group.swap(accepted, j);
                accepted += 1;
            }
            if previous == accepted || accepted == group.len() {
                break;
            }
        }
        report.extent_limit_skips += (group.len() - accepted) as u64;
    }
    report.ranges.retain(|r| r.predicted_extents != 0);
    report.planned_calls = report.ranges.len();
    if report.additional_bytes > 0 {
        report.calls_per_gib =
            report.planned_calls as f64 * MAX_RANGE as f64 / report.additional_bytes as f64;
    }
    report.total_bytes = report.whole_file_bytes + report.additional_bytes;
    if let Some(e) = &mut plan.execution {
        let before = e.newly_shared_bytes;
        let start = Instant::now();
        let result = session.execute(report, e, cache, &mut plan.warnings);
        e.elapsed_ms += start.elapsed().as_millis() as u64;
        report.confirmed_bytes = e.newly_shared_bytes - before;
        report.remaining_calls = report
            .ranges
            .iter()
            .filter(|r| r.actual_extents.is_none())
            .count();
        result?;
        plan.operation_stats.counts.cloned = e.verified_files;
        plan.operation_stats.counts.cloned_bytes = e.cloned_bytes;
        plan.operation_stats.counts.skipped = plan.summary.skipped_files + e.skipped.len() as u64;
    }
    Ok(())
}

pub(super) fn run(
    plan: &mut DedupPlan,
    roots: &[ScanRoot],
    cancel: &CancelToken,
    budget: &mut Budget,
    cache: &Cache,
) -> Result<()> {
    let start = Instant::now();
    plan.mode = "hybrid-64k".into();
    plan.strategy.mode = plan.mode.clone();
    plan.strategy.whole_file_only = false;
    plan.strategy.block_size = BLOCK;
    plan.operation_stats.requested_strategy = plan.mode.clone();
    plan.operation_stats.actual_strategy = plan.mode.clone();
    let mut report = HybridReport {
        whole_file_bytes: plan.summary.estimated_reclaimable_bytes,
        ..Default::default()
    };
    let result = process(plan, roots, cancel, budget, cache, &mut report);
    report.actual_calls = report.ranges.iter().map(|r| r.attempts).sum();
    report.elapsed_ms = start.elapsed().as_millis() as u64;
    if let Err(mut err) = result {
        let workspaces: Vec<_> = plan.scope.roots.iter().map(|r| &r.workspace_id).collect();
        let mut data = serde_json::json!({
            "operationId": plan.operation_id, "dryRun": plan.dry_run,
            "partial": true, "warnings": plan.warnings, "error": err,
            "hybrid": report, "remainingScope": {"workspaces": workspaces}
        });
        if let Some(e) = &plan.execution {
            data["execution"] = serde_json::json!(e);
        }
        err.data = Some(Box::new(data));
        return Err(err);
    }
    plan.hybrid = Some(report);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(vcn_start: u64, lcn: i64, clusters: u64) -> DedupExtent {
        DedupExtent {
            vcn_start,
            lcn,
            clusters,
        }
    }

    #[test]
    fn replacement_splits_both_ends_and_rejoins_adjacent_physical_runs() {
        let base = vec![run(0, 100, 16)];
        let split = replace(&base, 4, 8, 40);
        assert_eq!(split, [run(0, 100, 4), run(4, 40, 8), run(12, 112, 4)]);
        assert_eq!(
            slice(&split, 3, 10),
            [run(0, 103, 1), run(1, 40, 8), run(9, 112, 1)]
        );
        assert_eq!(replace(&split, 4, 8, 104), base);
        assert!(!independent(&split, &[run(0, 47, 8)]));
        assert!(independent(&split, &[run(0, 48, 8)]));
    }

    #[test]
    fn physical_overlap_only_protects_referenced_clusters() {
        let maps = [vec![run(0, 10, 16)], vec![run(0, 12, 4), run(4, 24, 8)]];
        assert_eq!(shared_intervals(maps.iter()), [(12, 16), (24, 26)]);
    }

    #[test]
    fn existing_predicted_and_measured_fragmentation_are_checked_separately() {
        assert!(allowed(63, 64, BLOCK));
        assert!(!allowed(65, 64, BLOCK));
        assert!(!allowed(63, 65, BLOCK));
        assert!(!allowed(1, 4, BLOCK));
        assert!(allowed(1, 4, 2 * BLOCK));
        let adjacent = (0..65).map(|v| run(v, v as i64 + 10, 1)).collect();
        assert!(!within_prediction(63, 64, &adjacent, BLOCK));
        let split = vec![run(0, 1, 1), run(1, 2, 1), run(2, 20, 2)];
        assert!(!within_prediction(2, 1, &split, BLOCK));
        assert!(within_prediction(2, 2, &split, BLOCK));
    }
}
