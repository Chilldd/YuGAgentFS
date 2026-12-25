use super::{
    SnapshotRecoverItem, SnapshotRecoverOptions, SnapshotRecoverReport, SnapshotStatus,
    inspect::{LoadedSnapshot, inspect_snapshot, load_all_snapshots, select_snapshot},
    record::{
        SNAPSHOT_DATA_BUCKET, SNAPSHOT_RECORDS_DIR, cleanup_empty_snapshot_project_dir,
        delete_snapshot_manifest, read_snapshot_manifest, save_snapshot_manifest,
        snapshot_record_file, unpin_git_commit, validate_snapshot_path,
    },
};
use crate::{
    CancelToken, Error, Result,
    storage::platform::{child, id, is_link, local, names, remove_tree_verified, reopen_owned},
    unsafe_path,
    workspace::{
        Initialization,
        immutable::{ImmutableLock, recovery::remove_temp_entry_verified},
        invalid, is_not_found, leaf,
        lifecycle::{RecordState, is_operation_temp_name, now_ms, resolve_scope},
        overlaps, parent, same,
    },
};
use std::path::Path;

pub fn recover_snapshots(opts: &SnapshotRecoverOptions) -> Result<SnapshotRecoverReport> {
    if opts.dry_run {
        return recover_snapshots_inner(opts);
    }
    let collector = crate::stats::OperationCollector::start("snapshot.recover");
    let res = recover_snapshots_inner(opts);
    collector.finish_result(&res, |c, rep| {
        if let Some(proj) = &rep.project {
            c.set_project_key(proj);
        }
        c.set_recovered_items(rep.recovered as u64);
    });
    res
}

fn recover_snapshots_inner(opts: &SnapshotRecoverOptions) -> Result<SnapshotRecoverReport> {
    opts.cancel.check()?;
    let scope = resolve_scope(&opts.repo, opts.all)?;
    let Some(mgmt) = scope.management else {
        if let Some(target) = &opts.target {
            return Err(Error::new(
                "SNAPSHOT_NOT_FOUND",
                "locate",
                "当前卷尚未初始化工作空间管理根",
            )
            .at(target));
        }
        return Ok(SnapshotRecoverReport {
            management: None,
            project: scope.project_filter,
            dry_run: opts.dry_run,
            scanned: 0,
            recovered: 0,
            skipped: 0,
            failed: 0,
            items: vec![],
            errors: vec![],
            warnings: vec![],
        });
    };
    let root = mgmt.root.clone();
    recover_snapshots_in_root(
        &root,
        &scope.volume,
        scope.project_filter.as_deref(),
        Some(mgmt),
        opts,
    )
}

pub(super) fn recover_snapshots_in_root(
    root: &Path,
    volume: &str,
    project_filter: Option<&str>,
    management: Option<Initialization>,
    opts: &SnapshotRecoverOptions,
) -> Result<SnapshotRecoverReport> {
    opts.cancel.check()?;
    let (loaded, mut errors) = load_all_snapshots(root, volume, project_filter, &opts.cancel)?;

    let targets: Vec<&LoadedSnapshot> = if let Some(target) = &opts.target {
        let found = select_snapshot(&loaded, &errors, target)?;
        match found.info.status {
            SnapshotStatus::InProgress => {
                return Err(Error::new(
                    "SNAPSHOT_IN_USE",
                    "recover",
                    "Snapshot 正在被其他进程创建或清理，不能恢复",
                )
                .at(&found.info.path));
            }
            SnapshotStatus::IdentityMismatch => {
                return Err(
                    unsafe_path("Snapshot 目录身份不符或含不安全链接，拒绝自动恢复清理")
                        .at(&found.info.path),
                );
            }
            SnapshotStatus::Ready => {
                return Err(
                    invalid("Snapshot 状态正常，无需恢复；如需移除请使用 snapshot remove")
                        .at(&found.info.path),
                );
            }
            SnapshotStatus::Tampered => {
                return Err(Error::new(
                    "SNAPSHOT_TAMPERED",
                    "recover",
                    "Snapshot 内容完整性校验失败，请核实后执行 snapshot remove",
                )
                .at(&found.info.path));
            }
            SnapshotStatus::Incomplete | SnapshotStatus::Missing => vec![found],
        }
    } else {
        loaded.iter().collect()
    };

    let mut report = SnapshotRecoverReport {
        management,
        project: project_filter.map(str::to_owned),
        dry_run: opts.dry_run,
        scanned: targets.len(),
        recovered: 0,
        skipped: 0,
        failed: 0,
        items: vec![],
        errors: vec![],
        warnings: vec![],
    };

    let records_chain = if !targets.is_empty() {
        Some(same(&root.join(SNAPSHOT_RECORDS_DIR), volume)?)
    } else {
        None
    };

    for item in targets {
        opts.cancel.check()?;
        let reason = match item.info.status {
            SnapshotStatus::Ready => continue,
            SnapshotStatus::InProgress => {
                report.skipped += 1;
                report.items.push(SnapshotRecoverItem {
                    snapshot_id: item.info.snapshot_id.clone(),
                    name: item.info.name.clone(),
                    path: item.info.path.clone(),
                    status: item.info.status,
                    action: "skipped",
                    reason: Some("其他进程正在创建或清理该 Snapshot，已跳过".into()),
                    directory_removed: false,
                    record_removed: false,
                    git_ref_removed: false,
                    warnings: item.info.warnings.clone(),
                    error: None,
                });
                continue;
            }
            SnapshotStatus::IdentityMismatch => {
                report.skipped += 1;
                report.items.push(SnapshotRecoverItem {
                    snapshot_id: item.info.snapshot_id.clone(),
                    name: item.info.name.clone(),
                    path: item.info.path.clone(),
                    status: item.info.status,
                    action: "skipped",
                    reason: Some("Snapshot 目录身份与登记不符，已保守跳过并需人工核实".into()),
                    directory_removed: false,
                    record_removed: false,
                    git_ref_removed: false,
                    warnings: item.info.warnings.clone(),
                    error: None,
                });
                continue;
            }
            SnapshotStatus::Tampered => {
                report.skipped += 1;
                report.items.push(SnapshotRecoverItem {
                    snapshot_id: item.info.snapshot_id.clone(),
                    name: item.info.name.clone(),
                    path: item.info.path.clone(),
                    status: item.info.status,
                    action: "skipped",
                    reason: Some(
                        "Snapshot 内容完整性校验失败，已保守跳过，请核实后执行 snapshot remove"
                            .into(),
                    ),
                    directory_removed: false,
                    record_removed: false,
                    git_ref_removed: false,
                    warnings: item.info.warnings.clone(),
                    error: None,
                });
                continue;
            }
            SnapshotStatus::Incomplete => "清理中断、失败或残缺的 Snapshot 残留",
            SnapshotStatus::Missing => "清理目录已丢失的悬空 Snapshot 记录",
        };

        let rec_dir = records_chain
            .as_ref()
            .ok_or_else(|| Error::new("INTERNAL_ERROR", "recover", "缺少 Snapshot 记录目录句柄"))?
            .last();
        let Some(lock) = ImmutableLock::try_exclusive(rec_dir, &item.raw.snapshot_id)? else {
            if opts.target.is_some() {
                return Err(Error::new(
                    "SNAPSHOT_IN_USE",
                    "recover",
                    "Snapshot 正在被其他进程读取、创建或清理，暂不能恢复",
                )
                .at(&item.info.path));
            }
            report.skipped += 1;
            report.items.push(SnapshotRecoverItem {
                snapshot_id: item.info.snapshot_id.clone(),
                name: item.info.name.clone(),
                path: item.info.path.clone(),
                status: SnapshotStatus::InProgress,
                action: "skipped",
                reason: Some("Snapshot 正被其他进程读取或操作，已跳过".into()),
                directory_removed: false,
                record_removed: false,
                git_ref_removed: false,
                warnings: item.info.warnings.clone(),
                error: None,
            });
            continue;
        };

        let fname = snapshot_record_file(&item.raw.snapshot_id)?;
        let fresh_rec = match read_snapshot_manifest(rec_dir, &fname) {
            Ok(r) => r,
            Err(e) if is_not_found(&e) => {
                report.skipped += 1;
                report.items.push(SnapshotRecoverItem {
                    snapshot_id: item.info.snapshot_id.clone(),
                    name: item.info.name.clone(),
                    path: item.info.path.clone(),
                    status: item.info.status,
                    action: "skipped",
                    reason: Some("Snapshot 记录已被其他进程移除，已跳过".into()),
                    directory_removed: false,
                    record_removed: false,
                    git_ref_removed: false,
                    warnings: item.info.warnings.clone(),
                    error: None,
                });
                continue;
            }
            Err(e) => {
                if opts.target.is_some() {
                    return Err(e);
                }
                report.failed += 1;
                errors.push(e.clone());
                report.items.push(SnapshotRecoverItem {
                    snapshot_id: item.info.snapshot_id.clone(),
                    name: item.info.name.clone(),
                    path: item.info.path.clone(),
                    status: item.info.status,
                    action: "failed",
                    reason: Some(e.message.clone()),
                    directory_removed: false,
                    record_removed: false,
                    git_ref_removed: false,
                    warnings: item.info.warnings.clone(),
                    error: Some(e),
                });
                continue;
            }
        };

        let fresh = inspect_snapshot(&fresh_rec, volume, None);
        if fresh.status == SnapshotStatus::Ready {
            report.skipped += 1;
            report.items.push(SnapshotRecoverItem {
                snapshot_id: fresh.snapshot_id,
                name: fresh.name,
                path: fresh.path,
                status: fresh.status,
                action: "skipped",
                reason: Some("复检发现 Snapshot 已就绪，已跳过".into()),
                directory_removed: false,
                record_removed: false,
                git_ref_removed: false,
                warnings: fresh.warnings,
                error: None,
            });
            continue;
        }
        if fresh.status == SnapshotStatus::IdentityMismatch {
            if opts.target.is_some() {
                return Err(
                    unsafe_path("Snapshot 目录身份不符或含不安全链接，拒绝自动恢复清理")
                        .at(&fresh.path),
                );
            }
            report.skipped += 1;
            report.items.push(SnapshotRecoverItem {
                snapshot_id: fresh.snapshot_id,
                name: fresh.name,
                path: fresh.path,
                status: fresh.status,
                action: "skipped",
                reason: Some("复检发现目录身份不符，已保守跳过并需人工核实".into()),
                directory_removed: false,
                record_removed: false,
                git_ref_removed: false,
                warnings: fresh.warnings,
                error: None,
            });
            continue;
        }
        if let Err(e) = validate_snapshot_path(&fresh.path, root, &fresh.project) {
            if opts.target.is_some() {
                return Err(e);
            }
            report.skipped += 1;
            report.items.push(SnapshotRecoverItem {
                snapshot_id: fresh.snapshot_id,
                name: fresh.name,
                path: fresh.path,
                status: fresh.status,
                action: "skipped",
                reason: Some(e.message),
                directory_removed: false,
                record_removed: false,
                git_ref_removed: false,
                warnings: fresh.warnings,
                error: None,
            });
            continue;
        }
        if fresh.directory_exists
            && fresh.identity_matched
            && std::env::current_dir()
                .ok()
                .and_then(|cwd| local(&cwd).ok())
                .is_some_and(|cwd| overlaps(&cwd, &fresh.path))
        {
            let err = Error::new(
                "FILE_IN_USE",
                "preflight",
                "当前工作目录位于目标 Snapshot 内，请先切换到其他目录后再恢复清理",
            )
            .at(&fresh.path);
            if opts.target.is_some() {
                return Err(err);
            }
            report.skipped += 1;
            report.items.push(SnapshotRecoverItem {
                snapshot_id: fresh.snapshot_id,
                name: fresh.name,
                path: fresh.path,
                status: fresh.status,
                action: "skipped",
                reason: Some(err.message),
                directory_removed: false,
                record_removed: false,
                git_ref_removed: false,
                warnings: fresh.warnings,
                error: None,
            });
            continue;
        }

        if opts.dry_run {
            report.recovered += 1;
            report.items.push(SnapshotRecoverItem {
                snapshot_id: fresh.snapshot_id,
                name: fresh.name,
                path: fresh.path,
                status: fresh.status,
                action: "plan",
                reason: Some(reason.into()),
                directory_removed: fresh.directory_exists && fresh.identity_matched,
                record_removed: true,
                git_ref_removed: fresh.git_keep_ref.is_some(),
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
                report.recovered += 1;
                report.items.push(SnapshotRecoverItem {
                    snapshot_id: fresh.snapshot_id,
                    name: fresh.name,
                    path: fresh.path,
                    status: fresh.status,
                    action: "recovered",
                    reason: Some(reason.into()),
                    directory_removed,
                    record_removed,
                    git_ref_removed,
                    warnings: item_warnings,
                    error: None,
                });
            }
            Err(e) => {
                report.failed += 1;
                errors.push(e.clone());
                report.items.push(SnapshotRecoverItem {
                    snapshot_id: fresh.snapshot_id,
                    name: fresh.name,
                    path: fresh.path,
                    status: fresh.status,
                    action: "failed",
                    reason: Some(e.message.clone()),
                    directory_removed: false,
                    record_removed: false,
                    git_ref_removed: false,
                    warnings: item_warnings,
                    error: Some(e),
                });
            }
        }
    }

    if opts.target.is_none() {
        if !errors.is_empty() {
            report
                .warnings
                .push("存在损坏或无法读取的 Snapshot 记录，已暂停孤立临时残留清理以防误删".into());
        } else {
            recover_orphan_snapshot_temps(
                root,
                volume,
                project_filter,
                opts.dry_run,
                &opts.cancel,
                &mut report,
                &mut errors,
            )?;
        }
    }

    report.errors = errors;
    if report.failed > 0 {
        let mut e = Error::new(
            "RECOVER_PARTIAL_FAILURE",
            "recover",
            format!("{} 项 Snapshot 恢复清理失败", report.failed),
        );
        e.data = Some(Box::new(serde_json::json!(report)));
        return Err(e);
    }
    Ok(report)
}

fn recover_orphan_snapshot_temps(
    root: &Path,
    volume: &str,
    project_filter: Option<&str>,
    dry_run: bool,
    cancel: &CancelToken,
    report: &mut SnapshotRecoverReport,
    errors: &mut Vec<Error>,
) -> Result<()> {
    let snap_root = root.join(SNAPSHOT_DATA_BUCKET);
    let snap_root_chain = match same(&snap_root, volume) {
        Ok(c) => c,
        Err(e) if is_not_found(&e) => return Ok(()),
        Err(e) => return Err(e),
    };

    let project_dirs: Vec<String> = if let Some(proj) = project_filter {
        vec![proj.to_owned()]
    } else {
        let mut dirs = vec![];
        let mut children = names(snap_root_chain.last(), cancel)?;
        children.sort();
        for entry in children {
            cancel.check()?;
            if let Ok(h) = child(snap_root_chain.last(), &entry, None, false)
                && !is_link(&h).unwrap_or(true)
                && h.metadata().map(|m| m.is_dir()).unwrap_or(false)
            {
                dirs.push(entry);
            }
        }
        dirs
    };

    let (all_snapshots, _) = load_all_snapshots(root, volume, None, cancel)?;
    for proj in project_dirs {
        cancel.check()?;
        let proj_path = snap_root.join(&proj);
        let proj_chain = match same(&proj_path, volume) {
            Ok(c) => c,
            Err(e) if is_not_found(&e) => continue,
            Err(e) => return Err(e),
        };
        if !proj_chain.last().metadata()?.is_dir() {
            continue;
        }
        let mut entries = names(proj_chain.last(), cancel)?;
        entries.sort();
        let orphans: Vec<String> = entries
            .into_iter()
            .filter(|e| is_operation_temp_name(e))
            .collect();
        if orphans.is_empty() {
            continue;
        }

        let has_active = all_snapshots
            .iter()
            .any(|s| s.raw.project == proj && s.info.active);
        if has_active {
            report.warnings.push(format!(
                "项目 {proj} 存在活跃 Snapshot 操作，已跳过 {} 项孤立临时残留清理",
                orphans.len()
            ));
            continue;
        }

        let mut cleaned_any = false;
        for entry in orphans {
            cancel.check()?;
            let item_path = proj_path.join(&entry);
            if all_snapshots
                .iter()
                .any(|s| overlaps(&s.raw.path, &item_path))
            {
                report.warnings.push(format!(
                    "临时条目与已登记 Snapshot 路径重叠，已跳过：{}",
                    item_path.display()
                ));
                continue;
            }
            let handle = match reopen_owned(proj_chain.last(), &entry) {
                Ok(h) => h,
                Err(e) if is_not_found(&e) => continue,
                Err(e) => {
                    report.warnings.push(format!(
                        "无法打开临时残留 {}：{}",
                        item_path.display(),
                        e.message
                    ));
                    continue;
                }
            };
            if is_link(&handle).unwrap_or(true) {
                report.warnings.push(format!(
                    "临时残留为重解析点，已保守跳过：{}",
                    item_path.display()
                ));
                continue;
            }
            let item_id = match id(&handle) {
                Ok(v) => v,
                Err(e) => {
                    report.warnings.push(format!(
                        "无法读取临时残留身份 {}：{}",
                        item_path.display(),
                        e.message
                    ));
                    continue;
                }
            };
            let is_dir = handle.metadata().map(|m| m.is_dir()).unwrap_or(false);
            drop(handle);

            report.scanned += 1;
            if dry_run {
                report.recovered += 1;
                report.items.push(SnapshotRecoverItem {
                    snapshot_id: entry.clone(),
                    name: entry,
                    path: item_path,
                    status: SnapshotStatus::Incomplete,
                    action: "plan",
                    reason: Some("清理孤立临时残留（.yugfs-*）".into()),
                    directory_removed: true,
                    record_removed: false,
                    git_ref_removed: false,
                    warnings: vec![],
                    error: None,
                });
                continue;
            }

            let exec = remove_temp_entry_verified(
                proj_chain.last(),
                &entry,
                &item_id,
                is_dir,
                &item_path,
                cancel,
            );
            match exec {
                Ok(()) => {
                    cleaned_any = true;
                    report.recovered += 1;
                    report.items.push(SnapshotRecoverItem {
                        snapshot_id: entry.clone(),
                        name: entry,
                        path: item_path,
                        status: SnapshotStatus::Incomplete,
                        action: "recovered",
                        reason: Some("已清理孤立临时残留（.yugfs-*）".into()),
                        directory_removed: true,
                        record_removed: false,
                        git_ref_removed: false,
                        warnings: vec![],
                        error: None,
                    });
                }
                Err(e) => {
                    report.failed += 1;
                    errors.push(e.clone());
                    report.items.push(SnapshotRecoverItem {
                        snapshot_id: entry.clone(),
                        name: entry,
                        path: item_path,
                        status: SnapshotStatus::Incomplete,
                        action: "failed",
                        reason: Some(e.message.clone()),
                        directory_removed: false,
                        record_removed: false,
                        git_ref_removed: false,
                        warnings: vec![],
                        error: Some(e),
                    });
                }
            }
        }
        if cleaned_any {
            cleanup_empty_snapshot_project_dir(root, &proj, volume);
        }
    }
    Ok(())
}
