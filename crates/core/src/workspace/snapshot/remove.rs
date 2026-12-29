use super::{
    SnapshotPruneItem, SnapshotPruneOptions, SnapshotPruneReport, SnapshotRemoveOptions,
    SnapshotRemoveResult, SnapshotStatus,
    inspect::{inspect_snapshot, load_all_snapshots, select_snapshot},
    record::{
        SNAPSHOT_RECORDS_DIR, cleanup_empty_snapshot_project_dir, delete_snapshot_manifest,
        read_snapshot_manifest, save_snapshot_manifest, snapshot_record_file, unpin_git_commit,
        validate_snapshot_path,
    },
};
use crate::{
    Error, Result,
    storage::platform::{local, remove_tree_verified},
    unsafe_path,
    workspace::{
        Initialization,
        immutable::ImmutableLock,
        is_not_found, leaf,
        lifecycle::{RecordState, now_ms, resolve_scope},
        overlaps, parent, same,
    },
};
use std::{collections::HashMap, path::Path};

pub fn remove_snapshot(opts: &SnapshotRemoveOptions) -> Result<SnapshotRemoveResult> {
    if opts.dry_run {
        return remove_snapshot_inner(opts);
    }
    let collector = crate::stats::OperationCollector::start("snapshot.remove");
    let res = remove_snapshot_inner(opts);
    collector.finish_result(&res, |c, rep| {
        c.set_project_key(&rep.snapshot.project);
        c.set_sample_volume_path(&opts.repo, true);
    });
    res
}

fn remove_snapshot_inner(opts: &SnapshotRemoveOptions) -> Result<SnapshotRemoveResult> {
    opts.cancel.check()?;
    let scope = resolve_scope(&opts.repo, opts.all)?;
    let mgmt = scope.management.ok_or_else(|| {
        Error::new(
            "SNAPSHOT_NOT_FOUND",
            "locate",
            "当前卷尚未初始化工作空间管理根",
        )
    })?;
    remove_snapshot_in_root(
        &mgmt.root,
        &scope.volume,
        scope.project_filter.as_deref(),
        opts,
    )
}

pub(super) fn remove_snapshot_in_root(
    root: &Path,
    volume: &str,
    project_filter: Option<&str>,
    opts: &SnapshotRemoveOptions,
) -> Result<SnapshotRemoveResult> {
    opts.cancel.check()?;
    let (loaded, errors) = load_all_snapshots(root, volume, project_filter, &opts.cancel)?;
    let found = select_snapshot(&loaded, &errors, &opts.target)?;
    let target_id = found.raw.snapshot_id.clone();

    let records_chain = same(&root.join(SNAPSHOT_RECORDS_DIR), volume)?;
    let lock =
        ImmutableLock::try_exclusive(records_chain.last(), &target_id)?.ok_or_else(|| {
            Error::new(
                "SNAPSHOT_IN_USE",
                "lock",
                "Snapshot 正在被其他进程使用、创建或清理，暂不能删除",
            )
            .at(&found.raw.path)
        })?;

    let fname = snapshot_record_file(&target_id)?;
    let mut rec = match read_snapshot_manifest(records_chain.last(), &fname) {
        Ok(r) => r,
        Err(e) if is_not_found(&e) => {
            return Err(Error::new(
                "SNAPSHOT_NOT_FOUND",
                "locate",
                "目标 Snapshot 已被其他进程移除",
            )
            .at(&opts.target));
        }
        Err(e) => return Err(e),
    };

    let info = inspect_snapshot(&rec, volume, None);
    if info.status == SnapshotStatus::IdentityMismatch {
        return Err(unsafe_path("Snapshot 目录身份不符或含不安全链接，拒绝删除").at(&info.path));
    }
    validate_snapshot_path(&info.path, root, &info.project)?;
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
            "当前工作目录位于目标 Snapshot 内，请先切换到其他目录后再删除",
        )
        .at(&info.path));
    }

    if opts.dry_run {
        return Ok(SnapshotRemoveResult {
            warnings: info.warnings.clone(),
            snapshot: info,
            dry_run: true,
            directory_removed: false,
            record_removed: false,
            git_ref_removed: false,
        });
    }

    let warnings = info.warnings.clone();
    rec.state = RecordState::Removing;
    rec.updated_at_ms = now_ms();
    save_snapshot_manifest(records_chain.last(), &rec, true)?;

    let mut directory_removed = false;
    if info.directory_exists && info.identity_matched {
        let parent_chain = same(parent(&rec.path)?, volume)?;
        remove_tree_verified(parent_chain.last(), leaf(&rec.path)?, &rec.id, &opts.cancel)?;
        directory_removed = true;
    }

    let git_ref_removed = unpin_git_commit(
        rec.main_repo.as_ref(),
        rec.git_keep_ref.as_deref(),
        &rec.snapshot_id,
        rec.source_commit.as_deref(),
    )?;

    let record_removed = delete_snapshot_manifest(records_chain.last(), &rec.snapshot_id)?;
    cleanup_empty_snapshot_project_dir(root, &info.project, volume);
    lock.unlink();

    Ok(SnapshotRemoveResult {
        snapshot: info,
        dry_run: false,
        directory_removed,
        record_removed,
        git_ref_removed,
        warnings,
    })
}

pub fn prune_snapshots(opts: &SnapshotPruneOptions) -> Result<SnapshotPruneReport> {
    if opts.dry_run {
        return prune_snapshots_inner(opts);
    }
    let collector = crate::stats::OperationCollector::start("snapshot.prune");
    let res = prune_snapshots_inner(opts);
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

fn prune_snapshots_inner(opts: &SnapshotPruneOptions) -> Result<SnapshotPruneReport> {
    opts.cancel.check()?;
    let scope = resolve_scope(&opts.repo, opts.all)?;
    let Some(mgmt) = scope.management else {
        return Ok(SnapshotPruneReport {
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
    prune_snapshots_in_root(
        &root,
        &scope.volume,
        scope.project_filter.as_deref(),
        Some(mgmt),
        opts,
    )
}

pub(super) fn prune_snapshots_in_root(
    root: &Path,
    volume: &str,
    project_filter: Option<&str>,
    management: Option<Initialization>,
    opts: &SnapshotPruneOptions,
) -> Result<SnapshotPruneReport> {
    opts.cancel.check()?;
    let (loaded, mut errors) = load_all_snapshots(root, volume, project_filter, &opts.cancel)?;

    let mut report = SnapshotPruneReport {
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

    let mut ready_seen: HashMap<String, usize> = HashMap::new();
    let records_chain = if !loaded.is_empty() {
        Some(same(&root.join(SNAPSHOT_RECORDS_DIR), volume)?)
    } else {
        None
    };

    for item in loaded {
        opts.cancel.check()?;
        let (is_keep_eviction, reason) = match item.info.status {
            SnapshotStatus::Incomplete => (false, Some("清理中断或损坏的 Snapshot 残留")),
            SnapshotStatus::Missing => (false, Some("清理目录已丢失的悬空 Snapshot 记录")),
            SnapshotStatus::Ready => {
                let count = ready_seen.entry(item.info.project.clone()).or_insert(0);
                *count += 1;
                if opts.keep.is_some_and(|k| *count > k) {
                    (true, Some("超出 --keep 保留数量，淘汰旧 Snapshot"))
                } else {
                    (false, None)
                }
            }
            SnapshotStatus::InProgress => {
                report.skipped += 1;
                report.items.push(SnapshotPruneItem {
                    snapshot_id: item.info.snapshot_id,
                    name: item.info.name,
                    path: item.info.path,
                    status: item.info.status,
                    action: "skipped",
                    directory_removed: false,
                    record_removed: false,
                    git_ref_removed: false,
                    reason: Some("其他进程正在操作该 Snapshot，已跳过".into()),
                    warnings: item.info.warnings,
                    error: None,
                });
                continue;
            }
            SnapshotStatus::IdentityMismatch => {
                report.skipped += 1;
                report.items.push(SnapshotPruneItem {
                    snapshot_id: item.info.snapshot_id,
                    name: item.info.name,
                    path: item.info.path,
                    status: item.info.status,
                    action: "skipped",
                    directory_removed: false,
                    record_removed: false,
                    git_ref_removed: false,
                    reason: Some("Snapshot 目录身份与登记不符，已跳过并需人工核实".into()),
                    warnings: item.info.warnings,
                    error: None,
                });
                continue;
            }
            SnapshotStatus::Tampered => {
                report.skipped += 1;
                report.items.push(SnapshotPruneItem {
                    snapshot_id: item.info.snapshot_id,
                    name: item.info.name,
                    path: item.info.path,
                    status: item.info.status,
                    action: "skipped",
                    directory_removed: false,
                    record_removed: false,
                    git_ref_removed: false,
                    reason: Some(
                        "Snapshot 内容完整性校验失败，请核实后执行 snapshot remove".into(),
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
            .ok_or_else(|| Error::new("INTERNAL_ERROR", "prune", "缺少 Snapshot 记录目录句柄"))?
            .last();
        let Some(lock) = ImmutableLock::try_exclusive(rec_dir, &item.raw.snapshot_id)? else {
            report.skipped += 1;
            report.items.push(SnapshotPruneItem {
                snapshot_id: item.info.snapshot_id,
                name: item.info.name,
                path: item.info.path,
                status: SnapshotStatus::InProgress,
                action: "skipped",
                directory_removed: false,
                record_removed: false,
                git_ref_removed: false,
                reason: Some("Snapshot 正被其他进程使用或操作，已跳过".into()),
                warnings: item.info.warnings,
                error: None,
            });
            continue;
        };

        let fname = snapshot_record_file(&item.raw.snapshot_id)?;
        let fresh_rec = match read_snapshot_manifest(rec_dir, &fname) {
            Ok(r) => r,
            Err(e) if is_not_found(&e) => {
                report.skipped += 1;
                report.items.push(SnapshotPruneItem {
                    snapshot_id: item.info.snapshot_id,
                    name: item.info.name,
                    path: item.info.path,
                    status: item.info.status,
                    action: "skipped",
                    directory_removed: false,
                    record_removed: false,
                    git_ref_removed: false,
                    reason: Some("Snapshot 记录已被其他进程移除，已跳过".into()),
                    warnings: item.info.warnings,
                    error: None,
                });
                continue;
            }
            Err(e) => {
                report.failed += 1;
                errors.push(e.clone());
                report.items.push(SnapshotPruneItem {
                    snapshot_id: item.info.snapshot_id,
                    name: item.info.name,
                    path: item.info.path,
                    status: item.info.status,
                    action: "failed",
                    directory_removed: false,
                    record_removed: false,
                    git_ref_removed: false,
                    reason: Some(e.message.clone()),
                    warnings: item.info.warnings,
                    error: Some(e),
                });
                continue;
            }
        };

        let fresh = inspect_snapshot(&fresh_rec, volume, None);
        if !is_keep_eviction && fresh.status == SnapshotStatus::Ready {
            report.skipped += 1;
            report.items.push(SnapshotPruneItem {
                snapshot_id: fresh.snapshot_id,
                name: fresh.name,
                path: fresh.path,
                status: fresh.status,
                action: "skipped",
                directory_removed: false,
                record_removed: false,
                git_ref_removed: false,
                reason: Some("复检发现 Snapshot 已就绪，已跳过".into()),
                warnings: fresh.warnings,
                error: None,
            });
            continue;
        }
        if fresh.status == SnapshotStatus::IdentityMismatch {
            report.skipped += 1;
            report.items.push(SnapshotPruneItem {
                snapshot_id: fresh.snapshot_id,
                name: fresh.name,
                path: fresh.path,
                status: fresh.status,
                action: "skipped",
                directory_removed: false,
                record_removed: false,
                git_ref_removed: false,
                reason: Some("复检发现目录身份不符，已跳过".into()),
                warnings: fresh.warnings,
                error: None,
            });
            continue;
        }
        if let Err(e) = validate_snapshot_path(&fresh.path, root, &fresh.project) {
            report.skipped += 1;
            report.items.push(SnapshotPruneItem {
                snapshot_id: fresh.snapshot_id,
                name: fresh.name,
                path: fresh.path,
                status: fresh.status,
                action: "skipped",
                directory_removed: false,
                record_removed: false,
                git_ref_removed: false,
                reason: Some(e.message),
                warnings: fresh.warnings,
                error: None,
            });
            continue;
        }

        if opts.dry_run {
            report.removed += 1;
            report.items.push(SnapshotPruneItem {
                snapshot_id: fresh.snapshot_id,
                name: fresh.name,
                path: fresh.path,
                status: fresh.status,
                action: "plan",
                directory_removed: fresh.directory_exists && fresh.identity_matched,
                record_removed: true,
                git_ref_removed: fresh.git_keep_ref.is_some(),
                reason: Some(reason.into()),
                warnings: fresh.warnings,
                error: None,
            });
            continue;
        }

        let mut updating = fresh_rec;
        updating.state = RecordState::Removing;
        updating.updated_at_ms = now_ms();
        let item_warnings = fresh.warnings.clone();
        let exec = (|| -> Result<(bool, bool, bool)> {
            save_snapshot_manifest(rec_dir, &updating, true)?;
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
            let git_ref_removed = unpin_git_commit(
                updating.main_repo.as_ref(),
                updating.git_keep_ref.as_deref(),
                &updating.snapshot_id,
                updating.source_commit.as_deref(),
            )?;
            let rec_removed = delete_snapshot_manifest(rec_dir, &updating.snapshot_id)?;
            cleanup_empty_snapshot_project_dir(root, &fresh.project, volume);
            Ok((dir_removed, rec_removed, git_ref_removed))
        })();

        match exec {
            Ok((directory_removed, record_removed, git_ref_removed)) => {
                lock.unlink();
                report.removed += 1;
                report.items.push(SnapshotPruneItem {
                    snapshot_id: fresh.snapshot_id,
                    name: fresh.name,
                    path: fresh.path,
                    status: fresh.status,
                    action: "removed",
                    directory_removed,
                    record_removed,
                    git_ref_removed,
                    reason: Some(reason.into()),
                    warnings: item_warnings,
                    error: None,
                });
            }
            Err(e) => {
                report.failed += 1;
                errors.push(e.clone());
                report.items.push(SnapshotPruneItem {
                    snapshot_id: fresh.snapshot_id,
                    name: fresh.name,
                    path: fresh.path,
                    status: fresh.status,
                    action: "failed",
                    directory_removed: false,
                    record_removed: false,
                    git_ref_removed: false,
                    reason: Some(e.message.clone()),
                    warnings: item_warnings,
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
            format!("{} 项 Snapshot 清理失败", report.failed),
        );
        e.data = Some(Box::new(serde_json::json!(report)));
        return Err(e);
    }
    Ok(report)
}
