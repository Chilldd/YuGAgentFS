use super::{
    BaselinePruneItem, BaselinePruneOptions, BaselinePruneReport, BaselineRemoveOptions,
    BaselineRemoveResult, BaselineStatus,
    inspect::{inspect_baseline, load_all_baselines, select_baseline},
    lock::BaselineLock,
    record::{
        baseline_record_file, delete_baseline_record, read_baseline_record, save_baseline_record,
        validate_baseline_path,
    },
};
use crate::{
    Error, Result,
    storage::platform::{local, remove_tree_verified},
    unsafe_path,
    workspace::{
        Initialization,
        immutable::record_io::cleanup_empty_project_dir,
        is_not_found, leaf,
        lifecycle::{RecordState, now_ms, resolve_scope},
        overlaps, parent, same,
    },
};
use std::{collections::HashMap, path::Path};

pub(super) fn cleanup_empty_baseline_project_dir(root: &Path, project: &str, volume: &str) {
    cleanup_empty_project_dir(root, "baselines", project, volume);
}

pub fn remove_baseline(opts: &BaselineRemoveOptions) -> Result<BaselineRemoveResult> {
    if opts.dry_run {
        return remove_baseline_inner(opts);
    }
    let collector = crate::stats::OperationCollector::start("baseline.remove");
    let res = remove_baseline_inner(opts);
    collector.finish_result(&res, |c, rep| {
        c.set_project_key(&rep.baseline.project);
        c.set_sample_volume_path(&opts.repo, true);
    });
    res
}

fn remove_baseline_inner(opts: &BaselineRemoveOptions) -> Result<BaselineRemoveResult> {
    opts.cancel.check()?;
    let scope = resolve_scope(&opts.repo, opts.all)?;
    let mgmt = scope.management.ok_or_else(|| {
        Error::new(
            "BASELINE_NOT_FOUND",
            "locate",
            "当前卷尚未初始化工作空间管理根",
        )
    })?;
    remove_baseline_in_root(
        &mgmt.root,
        &scope.volume,
        scope.project_filter.as_deref(),
        opts,
    )
}

pub(super) fn remove_baseline_in_root(
    root: &Path,
    volume: &str,
    project_filter: Option<&str>,
    opts: &BaselineRemoveOptions,
) -> Result<BaselineRemoveResult> {
    opts.cancel.check()?;
    let (loaded, errors) = load_all_baselines(root, volume, project_filter, &opts.cancel)?;
    let found = select_baseline(&loaded, &errors, &opts.target)?;
    let target_id = found.raw.baseline_id.clone();

    let records_chain = same(&root.join("baseline-records"), volume)?;
    let lock = BaselineLock::try_exclusive(records_chain.last(), &target_id)?.ok_or_else(|| {
        Error::new(
            "BASELINE_IN_USE",
            "lock",
            "Baseline 正在被其他进程使用、创建或清理，暂不能删除",
        )
        .at(&found.raw.path)
    })?;

    // 持锁后从磁盘重读最新记录，防止并发删除或状态变化。
    let fname = baseline_record_file(&target_id)?;
    let mut rec = match read_baseline_record(records_chain.last(), &fname) {
        Ok(r) => r,
        Err(e) if is_not_found(&e) => {
            return Err(Error::new(
                "BASELINE_NOT_FOUND",
                "locate",
                "目标 Baseline 已被其他进程移除",
            )
            .at(&opts.target));
        }
        Err(e) => return Err(e),
    };

    let info = inspect_baseline(&rec, volume, None);
    if info.status == BaselineStatus::IdentityMismatch {
        return Err(unsafe_path("Baseline 目录身份不符或含不安全链接，拒绝删除").at(&info.path));
    }
    validate_baseline_path(&info.path, root, &info.project)?;
    if info.directory_exists
        && info.identity_matched
        && std::env::current_dir()
            .ok()
            .and_then(|cwd| local(&cwd).ok())
            .is_some_and(|cwd| overlaps(&cwd, &info.path))
    {
        return Err(Error::new(
            "FILE_IN_USE",
            "preflight",
            "当前工作目录位于目标 Baseline 内，请先切换到其他目录后再删除",
        )
        .at(&info.path));
    }

    if opts.dry_run {
        return Ok(BaselineRemoveResult {
            warnings: info.warnings.clone(),
            baseline: info,
            dry_run: true,
            directory_removed: false,
            record_removed: false,
        });
    }

    rec.state = RecordState::Removing;
    rec.updated_at_ms = Some(now_ms());
    save_baseline_record(records_chain.last(), &rec, true)?;

    let mut directory_removed = false;
    if info.directory_exists && info.identity_matched {
        let parent_chain = same(parent(&rec.path)?, volume)?;
        remove_tree_verified(parent_chain.last(), leaf(&rec.path)?, &rec.id, &opts.cancel)?;
        directory_removed = true;
    }
    let record_removed = delete_baseline_record(records_chain.last(), &rec.baseline_id)?;
    cleanup_empty_baseline_project_dir(root, &info.project, volume);
    lock.unlink();

    Ok(BaselineRemoveResult {
        warnings: info.warnings.clone(),
        baseline: info,
        dry_run: false,
        directory_removed,
        record_removed,
    })
}

pub fn prune_baselines(opts: &BaselinePruneOptions) -> Result<BaselinePruneReport> {
    if opts.dry_run {
        return prune_baselines_inner(opts);
    }
    let collector = crate::stats::OperationCollector::start("baseline.prune");
    let res = prune_baselines_inner(opts);
    collector.finish_result(&res, |c, rep| {
        if let Some(proj) = &rep.project {
            c.set_project_key(proj);
        }
        c.set_recovered_items(rep.removed as u64);
        if rep.removed > 0 {
            c.set_sample_volume_path(&opts.repo, true);
        }
    });
    res
}

fn prune_baselines_inner(opts: &BaselinePruneOptions) -> Result<BaselinePruneReport> {
    opts.cancel.check()?;
    let scope = resolve_scope(&opts.repo, opts.all)?;
    let Some(mgmt) = scope.management else {
        return Ok(BaselinePruneReport {
            management: None,
            project: scope.project_filter,
            dry_run: opts.dry_run,
            keep: opts.keep,
            scanned: 0,
            removed: 0,
            skipped: 0,
            failed: 0,
            items: vec![],
            errors: vec![],
            warnings: vec![],
        });
    };
    let root = mgmt.root.clone();
    prune_baselines_in_root(
        &root,
        &scope.volume,
        scope.project_filter.as_deref(),
        Some(mgmt),
        opts,
    )
}

pub(super) fn prune_baselines_in_root(
    root: &Path,
    volume: &str,
    project_filter: Option<&str>,
    management: Option<Initialization>,
    opts: &BaselinePruneOptions,
) -> Result<BaselinePruneReport> {
    opts.cancel.check()?;
    let (loaded, mut errors) = load_all_baselines(root, volume, project_filter, &opts.cancel)?;

    let mut report = BaselinePruneReport {
        management,
        project: project_filter.map(str::to_owned),
        dry_run: opts.dry_run,
        keep: opts.keep,
        scanned: loaded.len(),
        removed: 0,
        skipped: 0,
        failed: 0,
        items: vec![],
        errors: vec![],
        warnings: vec![],
    };

    // 按项目计算 ready 基线的保留配额（loaded 已按 created_at_ms 降序排列）。
    let mut ready_seen: HashMap<String, usize> = HashMap::new();
    let records_chain = if !loaded.is_empty() {
        Some(same(&root.join("baseline-records"), volume)?)
    } else {
        None
    };

    for item in loaded {
        opts.cancel.check()?;
        let (is_keep_eviction, reason) = match item.info.status {
            BaselineStatus::Incomplete => (false, Some("清理中断或损坏的 Baseline 残留")),
            BaselineStatus::Missing => (false, Some("清理目录已丢失的悬空 Baseline 记录")),
            BaselineStatus::Ready => {
                let count = ready_seen.entry(item.info.project.clone()).or_insert(0);
                *count += 1;
                if opts.keep.is_some_and(|k| *count > k) {
                    (true, Some("超出 --keep 保留数量，淘汰旧 Baseline"))
                } else {
                    (false, None)
                }
            }
            BaselineStatus::InProgress => {
                report.skipped += 1;
                report.items.push(BaselinePruneItem {
                    baseline_id: item.info.baseline_id,
                    name: item.info.name,
                    path: item.info.path,
                    status: item.info.status,
                    action: "skipped",
                    directory_removed: false,
                    record_removed: false,
                    reason: Some("其他进程正在操作该 Baseline，已跳过".into()),
                    warnings: item.info.warnings,
                    error: None,
                });
                continue;
            }
            BaselineStatus::IdentityMismatch => {
                report.skipped += 1;
                report.items.push(BaselinePruneItem {
                    baseline_id: item.info.baseline_id,
                    name: item.info.name,
                    path: item.info.path,
                    status: item.info.status,
                    action: "skipped",
                    directory_removed: false,
                    record_removed: false,
                    reason: Some("Baseline 目录身份与登记不符，已跳过并需人工核实".into()),
                    warnings: item.info.warnings,
                    error: None,
                });
                continue;
            }
            BaselineStatus::Tampered => {
                report.skipped += 1;
                report.items.push(BaselinePruneItem {
                    baseline_id: item.info.baseline_id,
                    name: item.info.name,
                    path: item.info.path,
                    status: item.info.status,
                    action: "skipped",
                    directory_removed: false,
                    record_removed: false,
                    reason: Some(
                        "Baseline 内容完整性校验失败，请核实后执行 baseline remove".into(),
                    ),
                    warnings: item.info.warnings,
                    error: None,
                });
                continue;
            }
        };

        let Some(reason) = reason else {
            continue;
        };

        let rec_dir = records_chain
            .as_ref()
            .ok_or_else(|| Error::new("INTERNAL_ERROR", "prune", "缺少 Baseline 记录目录句柄"))?
            .last();
        let Some(lock) = BaselineLock::try_exclusive(rec_dir, &item.raw.baseline_id)? else {
            report.skipped += 1;
            report.items.push(BaselinePruneItem {
                baseline_id: item.info.baseline_id,
                name: item.info.name,
                path: item.info.path,
                status: BaselineStatus::InProgress,
                action: "skipped",
                directory_removed: false,
                record_removed: false,
                reason: Some("Baseline 正被其他进程使用或操作，已跳过".into()),
                warnings: item.info.warnings,
                error: None,
            });
            continue;
        };

        // 持排他锁后从磁盘重读记录，避免误删并发刚完成创建的 Ready Baseline。
        let fname = baseline_record_file(&item.raw.baseline_id)?;
        let fresh_rec = match read_baseline_record(rec_dir, &fname) {
            Ok(r) => r,
            Err(e) if is_not_found(&e) => {
                report.skipped += 1;
                report.items.push(BaselinePruneItem {
                    baseline_id: item.info.baseline_id,
                    name: item.info.name,
                    path: item.info.path,
                    status: item.info.status,
                    action: "skipped",
                    directory_removed: false,
                    record_removed: false,
                    reason: Some("Baseline 记录已被其他进程移除，已跳过".into()),
                    warnings: item.info.warnings,
                    error: None,
                });
                continue;
            }
            Err(e) => {
                report.failed += 1;
                errors.push(e.clone());
                report.items.push(BaselinePruneItem {
                    baseline_id: item.info.baseline_id,
                    name: item.info.name,
                    path: item.info.path,
                    status: item.info.status,
                    action: "failed",
                    directory_removed: false,
                    record_removed: false,
                    reason: Some(e.message.clone()),
                    warnings: item.info.warnings,
                    error: Some(e),
                });
                continue;
            }
        };

        let fresh = inspect_baseline(&fresh_rec, volume, None);
        if !is_keep_eviction && fresh.status == BaselineStatus::Ready {
            report.skipped += 1;
            report.items.push(BaselinePruneItem {
                baseline_id: fresh.baseline_id,
                name: fresh.name,
                path: fresh.path,
                status: fresh.status,
                action: "skipped",
                directory_removed: false,
                record_removed: false,
                reason: Some("复检发现 Baseline 已就绪，已跳过".into()),
                warnings: fresh.warnings,
                error: None,
            });
            continue;
        }
        if fresh.status == BaselineStatus::IdentityMismatch {
            report.skipped += 1;
            report.items.push(BaselinePruneItem {
                baseline_id: fresh.baseline_id,
                name: fresh.name,
                path: fresh.path,
                status: fresh.status,
                action: "skipped",
                directory_removed: false,
                record_removed: false,
                reason: Some("复检发现目录身份不符，已跳过".into()),
                warnings: fresh.warnings,
                error: None,
            });
            continue;
        }
        if let Err(e) = validate_baseline_path(&fresh.path, root, &fresh.project) {
            report.skipped += 1;
            report.items.push(BaselinePruneItem {
                baseline_id: fresh.baseline_id,
                name: fresh.name,
                path: fresh.path,
                status: fresh.status,
                action: "skipped",
                directory_removed: false,
                record_removed: false,
                reason: Some(e.message),
                warnings: fresh.warnings,
                error: None,
            });
            continue;
        }

        if opts.dry_run {
            report.removed += 1;
            report.items.push(BaselinePruneItem {
                baseline_id: fresh.baseline_id,
                name: fresh.name,
                path: fresh.path,
                status: fresh.status,
                action: "plan",
                directory_removed: fresh.directory_exists && fresh.identity_matched,
                record_removed: true,
                reason: Some(reason.into()),
                warnings: fresh.warnings,
                error: None,
            });
            continue;
        }

        let mut updating = fresh_rec;
        updating.state = RecordState::Removing;
        updating.updated_at_ms = Some(now_ms());
        let exec = (|| -> Result<(bool, bool)> {
            save_baseline_record(rec_dir, &updating, true)?;
            let mut dir_removed = false;
            if fresh.directory_exists && fresh.identity_matched {
                let parent_chain = same(parent(&updating.path)?, volume)?;
                remove_tree_verified(
                    parent_chain.last(),
                    leaf(&updating.path)?,
                    &updating.id,
                    &opts.cancel,
                )?;
                dir_removed = true;
            }
            let rec_removed = delete_baseline_record(rec_dir, &updating.baseline_id)?;
            cleanup_empty_baseline_project_dir(root, &fresh.project, volume);
            Ok((dir_removed, rec_removed))
        })();

        match exec {
            Ok((directory_removed, record_removed)) => {
                lock.unlink();
                report.removed += 1;
                report.items.push(BaselinePruneItem {
                    baseline_id: fresh.baseline_id,
                    name: fresh.name,
                    path: fresh.path,
                    status: fresh.status,
                    action: "removed",
                    directory_removed,
                    record_removed,
                    reason: Some(reason.into()),
                    warnings: fresh.warnings,
                    error: None,
                });
            }
            Err(e) => {
                report.failed += 1;
                errors.push(e.clone());
                report.items.push(BaselinePruneItem {
                    baseline_id: fresh.baseline_id,
                    name: fresh.name,
                    path: fresh.path,
                    status: fresh.status,
                    action: "failed",
                    directory_removed: false,
                    record_removed: false,
                    reason: Some(e.message.clone()),
                    warnings: fresh.warnings,
                    error: Some(e),
                });
            }
        }
    }

    report.errors = errors;
    if report.failed > 0 {
        let mut e = Error::new(
            "PRUNE_PARTIAL_FAILURE",
            "prune",
            format!("{} 项 Baseline 清理失败", report.failed),
        );
        e.data = Some(Box::new(serde_json::json!(report)));
        return Err(e);
    }
    Ok(report)
}
