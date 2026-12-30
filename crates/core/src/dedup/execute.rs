//! 离线整文件执行。只消费本次在工作空间锁内生成的计划。
use super::{crypto::hex_bytes, model::*, scan::ScanRoot};
use crate::{
    CancelToken, Error, Result,
    stats::{FileExtentSummary, query_file_extents},
    storage::platform::*,
};
use std::{collections::HashMap, fs::File, path::Path, time::Instant};

const MAX_RANGE: u64 = 1024 * 1024 * 1024;

pub(super) fn changed(message: &str) -> Error {
    Error::new("SCANNED_FILE_CHANGED", "dedup", message)
}

/// 持有完整父目录链，防止在比较与克隆之间重命名祖先或替换挂载入口。
pub(super) struct Protected {
    pub(super) file: File,
    _parents: Chain,
}

pub(super) fn protect(info: &DedupFileInfo, root: &ScanRoot, writable: bool) -> Result<Protected> {
    let path = &info.path;
    if !path.starts_with(&root.path) || info.workspace_id != root.workspace_id {
        return Err(crate::unsafe_path("文件不在所选工作空间"));
    }
    let parents = Chain::open(
        path.parent()
            .ok_or_else(|| crate::unsafe_path("缺少父目录"))?,
    )?;
    if !parents.ids.contains(&root.expected_id) {
        return Err(crate::unsafe_path("工作空间根目录身份变化"));
    }
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| crate::unsafe_path("文件名无效"))?;
    let file = if writable {
        open_dedup_target(parents.last(), name)?
    } else {
        child(parents.last(), name, None, true)?
    };
    let parent_path = final_path(parents.last())?;
    if !final_path(&file)?.eq_ignore_ascii_case(&format!(
        "{}\\{}",
        parent_path.trim_end_matches('\\'),
        name
    )) || volume_guid_of(&file)? != root.expected_volume
    {
        return Err(crate::unsafe_path("最终路径或卷身份变化"));
    }
    check_meta(&file, info)?;
    verify_inherited_acl(&file)?;
    verify_no_extra_streams(&file, false)?;
    Ok(Protected {
        file,
        _parents: parents,
    })
}

pub(super) fn check_meta(file: &File, expected: &DedupFileInfo) -> Result<()> {
    let m = inspect_meta_fast(file, false)?;
    if m.dir
        || m.nlinks != 1
        || m.len != expected.logical_bytes
        || m.attrs != expected.attrs
        || m.mtime != expected.last_write_time
        || m.change != expected.change_time
        || format!("{:016x}:{}", m.id.0, hex_bytes(&m.id.1)) != expected.file_id
    {
        return Err(changed("文件身份、长度、时间或属性变化"));
    }
    Ok(())
}

// 按 VCN 逐段核对，同一连续区间可能由多个检索记录表示。
pub(super) fn maps_to(map: &FileExtentSummary, start: u64, count: u64, lcn: u64) -> bool {
    let mut pos = start;
    for run in &map.mappings {
        let end = run.vcn_start + run.clusters;
        if end <= pos {
            continue;
        }
        if run.vcn_start > pos
            || run.lcn < 0
            || run.lcn as u64 + (pos - run.vcn_start) != lcn + (pos - start)
        {
            return false;
        }
        pos = end;
        if pos >= start + count {
            return true;
        }
    }
    false
}

fn execute_file(
    src: &DedupFileInfo,
    dst: &DedupFileInfo,
    roots: &[ScanRoot],
    spans: &[PlannedClone],
    cancel: &CancelToken,
    report: &mut DedupExecution,
) -> Result<()> {
    let root = |info: &DedupFileInfo| {
        roots
            .iter()
            .find(|r| r.workspace_id == info.workspace_id)
            .ok_or_else(|| crate::unsafe_path("目标工作空间未授权"))
    };
    if src.volume != dst.volume
        || src.file_id == dst.file_id
        || src.logical_bytes != dst.logical_bytes
        || src.cluster_bytes != dst.cluster_bytes
        || dst.attrs & 1 != 0
    {
        return Err(Error::new(
            "UNSUPPORTED_FILE",
            "dedup",
            "文件不兼容或目标只读",
        ));
    }
    let source = protect(src, root(src)?, false)?;
    let target = protect(dst, root(dst)?, true)?;
    let (a, b) = (&source.file, &target.file);
    if !compare_file_contents(
        a,
        b,
        src.logical_bytes,
        cancel,
        &mut report.verification_read_bytes,
    )? {
        return Err(changed("完整内容不同"));
    }
    let unit = src.cluster_bytes;
    let source_map = query_file_extents(a)?;
    let mut target_map = query_file_extents(b)?;
    for s in spans {
        let mut done = 0;
        while done < s.length {
            cancel.check()?;
            let len = (s.length - done).min(MAX_RANGE);
            let offset = s.target_offset + done;
            let vcn = offset / unit;
            let expected = s.source_lcn + done / unit;
            if !maps_to(&source_map, vcn, len / unit, expected)
                || !maps_to(&target_map, vcn, len / unit, s.target_lcn + done / unit)
            {
                return Err(changed("物理映射已变化，需重新规划"));
            }
            check_meta(a, src)?;
            check_meta(b, dst)?;
            duplicate(a, b, offset, len)?;
            report.cloned_bytes += len;
            report.ranges.push(ExecutedRange {
                target: dst.path.clone(),
                offset,
                length: len,
                verified: false,
                extents_before: target_map.mappings.len(),
                extents_after: None,
            });
            target_map = query_file_extents(b)?;
            let range = report.ranges.last_mut().unwrap();
            range.extents_after = Some(target_map.mappings.len());
            if !maps_to(&target_map, vcn, len / unit, expected) {
                return Err(Error::new(
                    "CLONE_FAILED",
                    "dedup",
                    "克隆后未能确认对应区间共享",
                ));
            }
            range.verified = true;
            report.newly_shared_bytes += len;
            done += len;
        }
    }
    check_meta(a, src)?;
    check_meta(b, dst)?;
    if !compare_file_contents(
        a,
        b,
        src.logical_bytes,
        cancel,
        &mut report.verification_read_bytes,
    )? {
        return Err(Error::new(
            "CLONE_FAILED",
            "dedup",
            "克隆后完整内容校验失败",
        ));
    }
    report.verified_files += 1;
    Ok(())
}

pub(super) fn apply(
    plan: &mut DedupPlan,
    roots: &[ScanRoot],
    cancel: &CancelToken,
    budget: &mut super::resources::Budget,
    cache: &super::index::Cache,
) -> Result<()> {
    let start = Instant::now();
    let mut report = DedupExecution::default();
    let files: HashMap<&Path, _> = plan.files.iter().map(|f| (f.path.as_path(), f)).collect();
    let mut remaining = plan.planned_clones.chunk_by(|a, b| a.target == b.target);
    while let Some(spans) = remaining.next() {
        let first = &spans[0];
        let previous = report.cloned_bytes;
        let result = cancel.check().and_then(|_| {
            let dst = files[&first.target.as_path()];
            // 写前和写后分别完整读取两侧，整组预算不足时不能开始克隆。
            budget.read(dst.logical_bytes.saturating_mul(4), &dst.path)?;
            cache.mark(dst, false, &mut plan.warnings);
            execute_file(
                files[&first.source.as_path()],
                files[&first.target.as_path()],
                roots,
                spans,
                cancel,
                &mut report,
            )?;
            // execute_file 在保护句柄上复核了身份、时间、映射与内容，只有全部一致才恢复摘要。
            cache.mark(dst, true, &mut plan.warnings);
            Ok(())
        });
        if let Err(mut e) = result {
            let busy = matches!(
                e.code,
                "FILE_IN_USE"
                    | "ACCESS_DENIED"
                    | "SCANNED_FILE_CHANGED"
                    | "SOURCE_NOT_FOUND"
                    | "UNSUPPORTED_FILE"
            );
            if report.cloned_bytes == previous && (busy || e.os_code == Some(347)) {
                report.skipped.push(DedupSkip {
                    path: Some(first.target.clone()),
                    reason: if e.os_code == Some(347) {
                        "reference-limit"
                    } else {
                        e.code
                    }
                    .into(),
                    detail: Some(e.message),
                });
                continue;
            }
            report.elapsed_ms = start.elapsed().as_millis() as u64;
            let targets: Vec<_> = std::iter::once(&first.target)
                .chain(remaining.map(|group| &group[0].target))
                .collect();
            e.data = Some(Box::new(serde_json::json!({
                "operationId":plan.operation_id,"dryRun":false,"partial":true,
                "execution":report,"warnings":plan.warnings,"error":e,
                "remainingScope":{"targets":targets}
            })));
            return Err(e.at(&first.target));
        }
    }
    report.elapsed_ms = start.elapsed().as_millis() as u64;
    plan.operation_stats.counts.cloned = report.verified_files;
    plan.operation_stats.counts.cloned_bytes = report.cloned_bytes;
    plan.operation_stats.counts.skipped += report.skipped.len() as u64;
    plan.execution = Some(report);
    Ok(())
}
