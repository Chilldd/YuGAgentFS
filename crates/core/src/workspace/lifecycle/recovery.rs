#[cfg(test)]
use super::remove::RemoveTestHooks;
use super::{
    super::{git, *},
    inspect::{
        HeadPreservation, LoadedRecord, WorkspaceInfo, WorkspaceStatus, format_sample,
        inspect_record, load_all_records, select_target,
    },
    lease::{LeaseInfo, cleanup_stale_leases, format_leases_summary, inspect_leases},
    lock::{WorkspaceLock, check_activity_locks, is_operation_temp_name},
    record::{
        RecordState, WorkspaceRecord, check_nested_workspaces, delete_record_file,
        load_all_raw_records, now_ms, path_eq, resolve_scope, save_record,
    },
    remove::{
        cleanup_empty_project_dir, dir_only_empty_or_engine_temps, purge_workspace_artifacts,
        unsaved_commit_error, validate_removable_path, verify_managed_caches_safe,
    },
};
use std::collections::HashMap;

#[derive(Clone, Debug)]
pub struct RecoverOptions {
    pub repo: PathBuf,
    pub target: Option<String>,
    pub all: bool,
    pub force: bool,
    pub dry_run: bool,
    pub cancel: CancelToken,
}

impl Default for RecoverOptions {
    fn default() -> Self {
        Self {
            repo: ".".into(),
            target: None,
            all: false,
            force: false,
            dry_run: false,
            cancel: CancelToken::default(),
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RecoverItem {
    pub workspace_id: String,
    pub name: String,
    pub path: PathBuf,
    pub status: WorkspaceStatus,
    pub action: &'static str,
    pub directory_removed: bool,
    pub git_unregistered: bool,
    pub branch_deleted: Option<String>,
    pub record_removed: bool,
    pub reason: Option<String>,
    pub warnings: Vec<String>,
    pub error: Option<Error>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RecoverReport {
    pub management: Option<Initialization>,
    pub project: Option<String>,
    pub dry_run: bool,
    pub scanned: usize,
    pub recovered: usize,
    pub skipped: usize,
    pub failed: usize,
    pub items: Vec<RecoverItem>,
    pub errors: Vec<Error>,
    pub warnings: Vec<String>,
}

pub fn recover(opts: &RecoverOptions) -> Result<RecoverReport> {
    if opts.dry_run {
        return recover_inner(opts);
    }
    let collector = crate::stats::OperationCollector::start("workspace.recover");
    let res = recover_inner(opts);
    collector.finish_result(&res, |c, rep| {
        if let Some(proj) = &rep.project {
            c.set_project_key(proj);
        }
        c.set_recovered_items(rep.recovered as u64);
    });
    res
}

fn recover_inner(opts: &RecoverOptions) -> Result<RecoverReport> {
    opts.cancel.check()?;
    let scope = resolve_scope(&opts.repo, opts.all)?;
    let Some(mgmt) = scope.management else {
        if let Some(target) = &opts.target {
            return Err(Error::new(
                "WORKSPACE_NOT_FOUND",
                "locate",
                "当前卷尚未初始化工作空间管理根",
            )
            .at(target));
        }
        return Ok(RecoverReport {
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
    recover_in_root(
        &root,
        &scope.volume,
        scope.project_filter.as_deref(),
        Some(mgmt),
        opts,
    )
}

pub(in crate::workspace) fn recover_in_root(
    root: &Path,
    volume: &str,
    project_filter: Option<&str>,
    management: Option<Initialization>,
    opts: &RecoverOptions,
) -> Result<RecoverReport> {
    opts.cancel.check()?;
    let (loaded, mut errors) = load_all_records(root, volume, project_filter, &opts.cancel)?;

    let targets: Vec<&LoadedRecord> = if let Some(target) = &opts.target {
        let found = select_target(&loaded, &errors, target)?;
        match found.info.status {
            WorkspaceStatus::InProgress => {
                return Err(Error::new(
                    "WORKSPACE_IN_USE",
                    "recover",
                    "工作空间正在被其他进程操作，不能恢复清理",
                )
                .at(&found.info.path));
            }
            WorkspaceStatus::IdentityMismatch => {
                return Err(
                    unsafe_path("工作空间路径已被替换或含不安全链接，拒绝自动恢复清理")
                        .at(&found.info.path),
                );
            }
            WorkspaceStatus::Ready => {
                return Err(
                    invalid("工作空间状态正常，无需恢复；如需移除请使用 workspace remove")
                        .at(&found.info.path),
                );
            }
            WorkspaceStatus::Unregistered => {
                return Err(invalid(
                    "工作空间目录仍存在但未登记到 Git，可能包含未提交内容；请核实后使用 workspace remove",
                )
                .at(&found.info.path));
            }
            WorkspaceStatus::Incomplete | WorkspaceStatus::Missing => vec![found],
        }
    } else {
        loaded.iter().collect()
    };

    let mut report = RecoverReport {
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

    let records_chain = if !opts.dry_run && !targets.is_empty() {
        Some(same(&root.join("records"), volume)?)
    } else {
        None
    };

    for item in targets {
        opts.cancel.check()?;
        if !item.info.recoverable {
            if matches!(
                item.info.status,
                WorkspaceStatus::InProgress
                    | WorkspaceStatus::IdentityMismatch
                    | WorkspaceStatus::Unregistered
            ) {
                let reason = match item.info.status {
                    WorkspaceStatus::InProgress => "其他进程正在操作该工作空间，已跳过",
                    WorkspaceStatus::IdentityMismatch => {
                        "目标路径身份与登记不符，已跳过并需人工核实"
                    }
                    WorkspaceStatus::Unregistered => {
                        "目录仍存在但未在 Git 登记，请人工核实或使用 workspace remove"
                    }
                    _ => "",
                };
                report.skipped += 1;
                report.items.push(RecoverItem {
                    workspace_id: item.info.workspace_id.clone(),
                    name: item.info.name.clone(),
                    path: item.info.path.clone(),
                    status: item.info.status,
                    action: "skipped",
                    directory_removed: false,
                    git_unregistered: false,
                    branch_deleted: None,
                    record_removed: false,
                    reason: Some(reason.into()),
                    warnings: item.info.warnings.clone(),
                    error: None,
                });
            }
            continue;
        }

        let Some(_lock) = WorkspaceLock::try_acquire(&item.raw.workspace_id)? else {
            report.skipped += 1;
            report.items.push(RecoverItem {
                workspace_id: item.info.workspace_id.clone(),
                name: item.info.name.clone(),
                path: item.info.path.clone(),
                status: WorkspaceStatus::InProgress,
                action: "skipped",
                directory_removed: false,
                git_unregistered: false,
                branch_deleted: None,
                record_removed: false,
                reason: Some("工作空间刚被其他进程占用，已跳过".into()),
                warnings: item.info.warnings.clone(),
                error: None,
            });
            continue;
        };

        let mut cache = HashMap::new();
        let fresh = inspect_record(&item.raw, volume, true, &mut cache);
        if !fresh.recoverable {
            report.skipped += 1;
            report.items.push(RecoverItem {
                workspace_id: fresh.workspace_id,
                name: fresh.name,
                path: fresh.path,
                status: fresh.status,
                action: "skipped",
                directory_removed: false,
                git_unregistered: false,
                branch_deleted: None,
                record_removed: false,
                reason: Some("复检后状态已变化，已跳过".into()),
                warnings: fresh.warnings,
                error: None,
            });
            continue;
        }
        if let Err(e) = validate_removable_path(
            &fresh.path,
            root,
            fresh.main_repo.as_deref(),
            fresh.project.as_deref(),
        ) {
            if opts.target.is_some() {
                return Err(e);
            }
            report.skipped += 1;
            report.items.push(RecoverItem {
                workspace_id: fresh.workspace_id,
                name: fresh.name,
                path: fresh.path,
                status: fresh.status,
                action: "skipped",
                directory_removed: false,
                git_unregistered: false,
                branch_deleted: None,
                record_removed: false,
                reason: Some(e.message),
                warnings: fresh.warnings,
                error: None,
            });
            continue;
        }
        let all_raw = load_all_raw_records(root, volume, &opts.cancel)?;
        let target_dir_id =
            (fresh.directory_exists && fresh.identity_matched).then_some(&item.raw.id);
        if let Err(e) =
            check_nested_workspaces(&all_raw, &fresh.workspace_id, &fresh.path, target_dir_id)
        {
            if opts.target.is_some() {
                return Err(e);
            }
            report.skipped += 1;
            report.items.push(RecoverItem {
                workspace_id: fresh.workspace_id,
                name: fresh.name,
                path: fresh.path,
                status: fresh.status,
                action: "skipped",
                directory_removed: false,
                git_unregistered: false,
                branch_deleted: None,
                record_removed: false,
                reason: Some(e.message),
                warnings: fresh.warnings,
                error: None,
            });
            continue;
        }
        let mut item_warnings = fresh.warnings.clone();
        let mut allow_empty_unregistered = false;

        if fresh.directory_exists && fresh.identity_matched {
            if std::env::current_dir()
                .ok()
                .and_then(|cwd| local(&cwd).ok())
                .is_some_and(|cwd| crate::workspace::inside_directory(&cwd, &fresh.path))
            {
                let err = Error::new(
                    "FILE_IN_USE",
                    "recover",
                    "当前工作目录位于目标工作空间内，请先切换到其他目录后再恢复清理",
                )
                .at(&fresh.path);
                if opts.target.is_some() {
                    return Err(err);
                }
                report.skipped += 1;
                report.items.push(RecoverItem {
                    workspace_id: fresh.workspace_id,
                    name: fresh.name,
                    path: fresh.path,
                    status: fresh.status,
                    action: "skipped",
                    directory_removed: false,
                    git_unregistered: false,
                    branch_deleted: None,
                    record_removed: false,
                    reason: Some(err.message),
                    warnings: item_warnings,
                    error: None,
                });
                continue;
            }

            let active_leases: Vec<LeaseInfo> = inspect_leases(&fresh.workspace_id)?
                .into_iter()
                .filter(|l| l.active)
                .collect();
            if !active_leases.is_empty() {
                let summary = format_leases_summary(&active_leases);
                if !opts.force {
                    let err = Error::new(
                        "WORKSPACE_IN_USE",
                        "recover",
                        format!(
                            "工作空间当前持有 {} 个活跃租约（{}），已拒绝自动恢复清理（如需强制清理请加 --force）",
                            active_leases.len(),
                            summary
                        ),
                    )
                    .at(&fresh.path);
                    if opts.target.is_some() {
                        return Err(err);
                    }
                    report.skipped += 1;
                    report.items.push(RecoverItem {
                        workspace_id: fresh.workspace_id,
                        name: fresh.name,
                        path: fresh.path,
                        status: fresh.status,
                        action: "skipped",
                        directory_removed: false,
                        git_unregistered: false,
                        branch_deleted: None,
                        record_removed: false,
                        reason: Some(err.message),
                        warnings: item_warnings,
                        error: None,
                    });
                    continue;
                }
                item_warnings.push(format!(
                    "检测到 {} 个活跃租约（{}），已按 --force 授权继续恢复清理",
                    active_leases.len(),
                    summary
                ));
            }

            match check_activity_locks(
                &fresh.path,
                &item.raw.managed_cache_paths,
                &["cargo_profile_lock".into()],
                &opts.cancel,
            ) {
                Ok(()) => {}
                Err(e) if e.code == "CANCELLED" => return Err(e),
                Err(e) if !opts.force => {
                    if opts.target.is_some() {
                        return Err(e.stage("recover"));
                    }
                    report.skipped += 1;
                    report.items.push(RecoverItem {
                        workspace_id: fresh.workspace_id,
                        name: fresh.name,
                        path: fresh.path,
                        status: fresh.status,
                        action: "skipped",
                        directory_removed: false,
                        git_unregistered: false,
                        branch_deleted: None,
                        record_removed: false,
                        reason: Some(e.message),
                        warnings: item_warnings,
                        error: None,
                    });
                    continue;
                }
                Err(e) => item_warnings.push(format!(
                    "检测到活跃构建锁（{}），已按 --force 授权继续恢复清理",
                    e.message
                )),
            }

            if !opts.force {
                let mut block_err: Option<Error> = None;
                if fresh.git_locked {
                    block_err = Some(
                        Error::new(
                            "WORKSPACE_LOCKED",
                            "recover",
                            "中断工作空间已锁定，请解锁或使用 --force",
                        )
                        .at(&fresh.path),
                    );
                } else if !fresh.git_registered || fresh.git_prunable {
                    let is_pre_checkout_empty = !item.raw.workspace_created
                        && same(&fresh.path, volume)
                            .ok()
                            .and_then(|c| {
                                dir_only_empty_or_engine_temps(c.last(), &opts.cancel).ok()
                            })
                            .unwrap_or(false);
                    if is_pre_checkout_empty {
                        allow_empty_unregistered = true;
                    } else {
                        block_err = Some(
                            Error::new(
                                "WORKSPACE_UNREGISTERED",
                                "recover",
                                "中断工作空间未在 Git 正常登记且目录可能包含用户文件，已拒绝自动清理（如需强制清理请加 --force）",
                            )
                            .at(&fresh.path),
                        );
                    }
                } else if fresh.dirty == Some(true) {
                    block_err = Some(
                        Error::new(
                            "DIRTY_WORKSPACE",
                            "recover",
                            "中断工作空间中存在未提交修改或未跟踪文件，请先核实或使用 --force",
                        )
                        .at(&fresh.path),
                    );
                } else if fresh.dirty.is_none() {
                    block_err = Some(
                        Error::new(
                            "DIRTY_WORKSPACE",
                            "recover",
                            "无法确认中断工作空间是否干净，已拒绝自动清理（如需强制清理请加 --force）",
                        )
                        .at(&fresh.path),
                    );
                } else if fresh.unknown_ignored_count > 0 {
                    block_err = Some(
                        Error::new(
                            "UNKNOWN_IGNORED_FILES",
                            "recover",
                            format!(
                                "中断工作空间包含未知忽略文件（{}），已拒绝自动清理；请移走文件或使用 --force",
                                format_sample(&fresh.unknown_ignored_sample, 5)
                            ),
                        )
                        .at(&fresh.path),
                    );
                } else if matches!(
                    fresh.head_preservation,
                    HeadPreservation::UnsavedDetached | HeadPreservation::Unknown
                ) {
                    block_err = Some(unsaved_commit_error("recover", &fresh));
                } else if let Ok(dir_chain) = same(&fresh.path, volume)
                    && let Err(e) =
                        verify_managed_caches_safe(dir_chain.last(), &item.raw, &opts.cancel)
                {
                    block_err = Some(e.stage("recover"));
                }

                if let Some(err) = block_err {
                    if opts.target.is_some() {
                        return Err(err);
                    }
                    report.skipped += 1;
                    report.items.push(RecoverItem {
                        workspace_id: fresh.workspace_id,
                        name: fresh.name,
                        path: fresh.path,
                        status: fresh.status,
                        action: "skipped",
                        directory_removed: false,
                        git_unregistered: false,
                        branch_deleted: None,
                        record_removed: false,
                        reason: Some(err.message),
                        warnings: item_warnings,
                        error: None,
                    });
                    continue;
                }
            }
        }

        let candidate_branch = plan_recover_branch(&item.raw, &fresh, &mut item_warnings);

        if opts.dry_run {
            report.recovered += 1;
            let planned_git_unreg = fresh.directory_exists
                && fresh.identity_matched
                && fresh.git_registered
                && !fresh.git_prunable;
            report.items.push(RecoverItem {
                workspace_id: fresh.workspace_id,
                name: fresh.name,
                path: fresh.path,
                status: fresh.status,
                action: "plan",
                directory_removed: fresh.directory_exists && fresh.identity_matched,
                git_unregistered: planned_git_unreg,
                branch_deleted: candidate_branch,
                record_removed: true,
                reason: Some(if fresh.status == WorkspaceStatus::Missing {
                    "清理悬空 YuG 记录（不自动执行全局 git worktree prune）".into()
                } else {
                    "清理中断或失败的工作空间残留".into()
                }),
                warnings: item_warnings,
                error: None,
            });
            continue;
        }

        let rec_dir = records_chain
            .as_ref()
            .ok_or_else(|| Error::new("INTERNAL_ERROR", "recover", "缺少记录目录句柄"))?
            .last();
        let mut updating = item.raw.clone();
        updating.state = Some(RecordState::Removing);
        updating.updated_at_ms = Some(now_ms());
        let exec = (|| -> Result<(bool, bool, Option<String>, bool)> {
            save_record(rec_dir, &updating, true)?;
            let (dir_removed, git_unreg) = purge_workspace_artifacts(
                &updating,
                &fresh,
                volume,
                opts.force,
                allow_empty_unregistered,
                &opts.cancel,
                &mut item_warnings,
                #[cfg(test)]
                &RemoveTestHooks::default(),
            )?;
            let mut deleted_branch = None;
            if let Some(branch) = &candidate_branch
                && let Some(main) = fresh.main_repo.as_deref()
            {
                match git::delete_branch(main, branch, true) {
                    Ok(()) => deleted_branch = Some(branch.clone()),
                    Err(e) => {
                        item_warnings.push(format!("未能删除空壳新建分支 {branch}：{}", e.message))
                    }
                }
            }
            let rec_removed = delete_record_file(rec_dir, &updating.workspace_id)?;
            cleanup_stale_leases(&updating.workspace_id);
            cleanup_empty_project_dir(root, fresh.project.as_deref(), volume);
            Ok((dir_removed, git_unreg, deleted_branch, rec_removed))
        })();

        match exec {
            Ok((directory_removed, git_unregistered, branch_deleted, record_removed)) => {
                report.recovered += 1;
                report.items.push(RecoverItem {
                    workspace_id: fresh.workspace_id,
                    name: fresh.name,
                    path: fresh.path,
                    status: fresh.status,
                    action: "recovered",
                    directory_removed,
                    git_unregistered,
                    branch_deleted,
                    record_removed,
                    reason: None,
                    warnings: item_warnings,
                    error: None,
                });
            }
            Err(e) => {
                report.failed += 1;
                errors.push(e.clone());
                report.items.push(RecoverItem {
                    workspace_id: fresh.workspace_id,
                    name: fresh.name,
                    path: fresh.path,
                    status: fresh.status,
                    action: "failed",
                    directory_removed: false,
                    git_unregistered: false,
                    branch_deleted: None,
                    record_removed: false,
                    reason: Some(e.message.clone()),
                    warnings: item_warnings,
                    error: Some(e),
                });
            }
        }
    }

    if opts.target.is_none() {
        crate::workspace::derive::recover_apply_intents(
            root,
            volume,
            project_filter,
            opts.dry_run,
            &opts.cancel,
            &mut report,
            &mut errors,
        )?;
        if !errors.is_empty() {
            report
                .warnings
                .push("存在损坏或无法读取的工作空间记录，已暂停孤立临时残留清理以防误删".into());
        } else {
            recover_orphan_temps(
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
            format!("{} 项工作空间恢复清理失败", report.failed),
        );
        e.data = Some(Box::new(serde_json::json!(report)));
        return Err(e);
    }
    Ok(report)
}

fn has_active_workspace_in_project(all_records: &[WorkspaceRecord], project: &str) -> bool {
    for rec in all_records {
        let belongs = rec.project.as_deref().is_none_or(|p| p == project);
        if !belongs {
            continue;
        }
        match WorkspaceLock::try_acquire(&rec.workspace_id) {
            Ok(Some(_guard)) => {}
            Ok(None) | Err(_) => return true,
        }
    }
    false
}

fn remove_file_verified(parent: &File, entry: &str, expected: &Id, path: &Path) -> Result<()> {
    let f = reopen_owned(parent, entry)?;
    reject_link(&f)?;
    if id(&f)? != *expected {
        return Err(unsafe_path("临时残留文件身份已改变，停止清理").at(path));
    }
    if f.metadata()?.is_dir() {
        return Err(unsafe_path("临时残留文件类型已改变，停止清理").at(path));
    }
    crate::storage::platform::remove(&f)
}

fn recover_orphan_temps(
    root: &Path,
    volume: &str,
    project_filter: Option<&str>,
    dry_run: bool,
    cancel: &CancelToken,
    report: &mut RecoverReport,
    errors: &mut Vec<Error>,
) -> Result<()> {
    let ws_root = root.join("workspaces");
    let ws_root_chain = match same(&ws_root, volume) {
        Ok(c) => c,
        Err(e) if is_not_found(&e) => return Ok(()),
        Err(e) => return Err(e),
    };

    let project_dirs: Vec<String> = if let Some(proj) = project_filter {
        vec![proj.to_owned()]
    } else {
        let mut dirs = vec![];
        let mut children = names(ws_root_chain.last(), cancel)?;
        children.sort();
        for entry in children {
            cancel.check()?;
            if let Ok(h) = child(ws_root_chain.last(), &entry, None, false)
                && !is_link(&h).unwrap_or(true)
                && h.metadata().map(|m| m.is_dir()).unwrap_or(false)
            {
                dirs.push(entry);
            }
        }
        dirs
    };

    let all_records = load_all_raw_records(root, volume, cancel)?;
    for proj in project_dirs {
        cancel.check()?;
        let proj_path = ws_root.join(&proj);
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
        if has_active_workspace_in_project(&all_records, &proj) {
            report.warnings.push(format!(
                "项目 {proj} 存在活跃工作空间操作，已跳过 {} 项孤立临时残留清理",
                orphans.len()
            ));
            continue;
        }

        let mut cleaned_any = false;
        for entry in orphans {
            cancel.check()?;
            let item_path = proj_path.join(&entry);
            if all_records.iter().any(|r| overlaps(&r.path, &item_path)) {
                report.warnings.push(format!(
                    "临时条目与已登记工作空间路径重叠，已跳过：{}",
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
                report.items.push(RecoverItem {
                    workspace_id: entry.clone(),
                    name: entry,
                    path: item_path,
                    status: WorkspaceStatus::Incomplete,
                    action: "plan",
                    directory_removed: true,
                    git_unregistered: false,
                    branch_deleted: None,
                    record_removed: false,
                    reason: Some("清理孤立临时残留（.yugfs-*）".into()),
                    warnings: vec![],
                    error: None,
                });
                continue;
            }

            let exec = if is_dir {
                remove_tree_verified(proj_chain.last(), &entry, &item_id, cancel)
            } else {
                remove_file_verified(proj_chain.last(), &entry, &item_id, &item_path)
            };
            match exec {
                Ok(()) => {
                    cleaned_any = true;
                    report.recovered += 1;
                    report.items.push(RecoverItem {
                        workspace_id: entry.clone(),
                        name: entry,
                        path: item_path,
                        status: WorkspaceStatus::Incomplete,
                        action: "recovered",
                        directory_removed: true,
                        git_unregistered: false,
                        branch_deleted: None,
                        record_removed: false,
                        reason: Some("已清理孤立临时残留（.yugfs-*）".into()),
                        warnings: vec![],
                        error: None,
                    });
                }
                Err(e) => {
                    report.failed += 1;
                    errors.push(e.clone());
                    report.items.push(RecoverItem {
                        workspace_id: entry.clone(),
                        name: entry,
                        path: item_path,
                        status: WorkspaceStatus::Incomplete,
                        action: "failed",
                        directory_removed: false,
                        git_unregistered: false,
                        branch_deleted: None,
                        record_removed: false,
                        reason: Some(e.message.clone()),
                        warnings: vec![],
                        error: Some(e),
                    });
                }
            }
        }
        if cleaned_any {
            cleanup_empty_project_dir(root, Some(&proj), volume);
        }
    }
    Ok(())
}

fn plan_recover_branch(
    rec: &WorkspaceRecord,
    info: &WorkspaceInfo,
    warnings: &mut Vec<String>,
) -> Option<String> {
    if !rec.branch_created || info.status != WorkspaceStatus::Incomplete {
        return None;
    }
    // 只有创建期中断（未进入 ready/removing）且分支仍停在原提交、未被其他 worktree 占用时才清理新建分支。
    if !matches!(
        rec.state,
        Some(RecordState::Creating | RecordState::Failed | RecordState::Cancelled)
    ) {
        return None;
    }
    let branch = rec.branch.as_deref()?;
    let main = info.main_repo.as_deref()?;
    let Ok(Some(oid)) = git::branch_head(main, branch) else {
        return None;
    };
    if oid != rec.commit {
        warnings.push(format!("新建分支 {branch} 已产生新提交，恢复时保留"));
        return None;
    }
    let used_elsewhere = git::list_worktrees(main).ok().is_some_and(|entries| {
        entries.iter().any(|e| {
            !path_eq(&e.path, &info.path)
                && e.branch
                    .as_deref()
                    .is_some_and(|n| n.eq_ignore_ascii_case(branch))
        })
    });
    if used_elsewhere {
        warnings.push(format!("新建分支 {branch} 已被其他工作树占用，恢复时保留"));
        return None;
    }
    Some(branch.to_owned())
}
