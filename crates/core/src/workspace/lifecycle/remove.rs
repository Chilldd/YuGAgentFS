use super::{
    super::{
        git::{self, WorktreeRemoveMode},
        profiles, *,
    },
    inspect::{
        HeadPreservation, WorkspaceInfo, WorkspaceStatus, classify_worktree_status, format_sample,
        inspect_record_detailed, load_raw_records_with_errors, match_worktree, select_raw_target,
    },
    lease::{LeaseInfo, cleanup_stale_leases, format_leases_summary, inspect_leases},
    lock::{
        WorkspaceLock, check_activity_locks, check_cargo_locks_in_target_dir,
        is_operation_temp_name,
    },
    record::{
        RecordError, RecordState, WorkspaceRecord, check_nested_workspaces, delete_record_file,
        normalize_rel_path, now_ms, path_eq, resolve_scope, save_record,
    },
};
use std::collections::{HashMap, HashSet};

#[derive(Clone, Debug)]
pub struct RemoveOptions {
    pub repo: PathBuf,
    pub target: String,
    pub all: bool,
    pub force: bool,
    pub delete_branch: bool,
    pub dry_run: bool,
    pub cancel: CancelToken,
}

impl RemoveOptions {
    pub fn new(target: impl Into<String>) -> Self {
        Self {
            repo: ".".into(),
            target: target.into(),
            all: false,
            force: false,
            delete_branch: false,
            dry_run: false,
            cancel: CancelToken::default(),
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoveResult {
    pub workspace: WorkspaceInfo,
    pub dry_run: bool,
    pub directory_removed: bool,
    pub git_unregistered: bool,
    pub branch_deleted: Option<String>,
    pub record_removed: bool,
    pub warnings: Vec<String>,
}

#[cfg(test)]
#[derive(Default)]
pub(super) struct RemoveTestHooks<'a> {
    pub(super) after_removing_persisted: Option<&'a dyn Fn(&Path)>,
    pub(super) before_git_worktree_remove: Option<&'a dyn Fn(&Path)>,
}

fn scan_managed_cache_for_sensitive(
    dir: &File,
    rel_prefix: &str,
    cancel: &CancelToken,
) -> Result<()> {
    for entry in names(dir, cancel)? {
        cancel.check()?;
        let sub_rel = format!("{rel_prefix}/{entry}");
        profiles::check_sensitive(Path::new(&sub_rel)).map_err(|_| {
            Error::new(
                "UNKNOWN_IGNORED_FILES",
                "preflight",
                format!(
                    "已登记受管缓存目录内检测到敏感或疑似用户文件（{sub_rel}），拒绝自动清理；请移走文件或确认后使用 --force"
                ),
            )
            .at(&sub_rel)
        })?;
        let item = match child(dir, &entry, None, false) {
            Ok(f) => f,
            Err(e) if is_not_found(&e) => continue,
            Err(e) => return Err(e),
        };
        if is_link(&item)? {
            continue;
        }
        if item.metadata()?.is_dir() {
            scan_managed_cache_for_sensitive(&item, &sub_rel, cancel)?;
        }
    }
    Ok(())
}

fn open_relative_child(root: &File, rel: &str, for_delete: bool) -> Result<Option<File>> {
    let norm = normalize_rel_path(rel);
    relative(&norm)?;
    let parts: Vec<&str> = norm.split('/').collect();
    let mut cur: Option<File> = None;
    for (idx, part) in parts.iter().enumerate() {
        let parent_ref = cur.as_ref().unwrap_or(root);
        let is_last = idx + 1 == parts.len();
        let next = if is_last && for_delete {
            reopen_owned(parent_ref, part)
        } else {
            child(parent_ref, part, None, false)
        };
        let next = match next {
            Ok(f) => f,
            Err(e) if is_not_found(&e) => return Ok(None),
            Err(e) => return Err(e),
        };
        reject_link(&next)?;
        cur = Some(next);
    }
    Ok(cur)
}

pub(super) fn verify_managed_caches_safe(
    ws_root: &File,
    rec: &WorkspaceRecord,
    cancel: &CancelToken,
) -> Result<()> {
    for raw_rel in &rec.managed_cache_paths {
        cancel.check()?;
        let norm = normalize_rel_path(raw_rel);
        if norm.is_empty() {
            continue;
        }
        relative(&norm)?;
        let Some(handle) = open_relative_child(ws_root, &norm, false)? else {
            continue;
        };
        let key = norm.to_ascii_lowercase();
        if let Some(expected_id) = rec.managed_cache_ids.get(&key)
            && id(&handle)? != *expected_id
        {
            return Err(unsafe_path(&format!(
                "已登记受管缓存路径 {norm} 的对象身份与创建记录不符，拒绝在非 --force 模式下自动清理；请人工核实或使用 --force"
            ))
            .at(rec.path.join(&norm)));
        }
        if handle.metadata()?.is_dir() {
            scan_managed_cache_for_sensitive(&handle, &norm, cancel)?;
        }
    }
    Ok(())
}

pub(super) fn dir_only_empty_or_engine_temps(dir: &File, cancel: &CancelToken) -> Result<bool> {
    reject_link(dir)?;
    for entry in names(dir, cancel)? {
        cancel.check()?;
        if is_operation_temp_name(&entry) {
            continue;
        }
        return Ok(false);
    }
    Ok(true)
}

fn clean_engine_temps_in_dir(dir: &File, cancel: &CancelToken) -> Result<()> {
    for entry in names(dir, cancel)? {
        cancel.check()?;
        if !is_operation_temp_name(&entry) {
            continue;
        }
        let item = match reopen_owned(dir, &entry) {
            Ok(f) => f,
            Err(e) if is_not_found(&e) => continue,
            Err(e) => return Err(e),
        };
        reject_link(&item)?;
        let item_id = id(&item)?;
        if item.metadata()?.is_dir() {
            clear_dir_verified(&item, &item_id, None, cancel)?;
        }
        crate::storage::platform::remove(&item)?;
    }
    Ok(())
}

fn clean_managed_caches_and_temps(
    ws_root: &File,
    rec: &WorkspaceRecord,
    cancel: &CancelToken,
) -> Result<bool> {
    let mut cleaned_any = false;
    verify_managed_caches_safe(ws_root, rec, cancel)?;
    let mut temp_parents: HashSet<String> = HashSet::new();

    for raw_rel in &rec.managed_cache_paths {
        cancel.check()?;
        let norm = normalize_rel_path(raw_rel);
        if norm.is_empty() {
            continue;
        }
        relative(&norm)?;
        if let Some((parent_rel, _)) = norm.rsplit_once('/') {
            temp_parents.insert(parent_rel.to_owned());
        }
        // 使用独立只读句柄检测构建锁，避免与后续 clear_dir_verified 共享同一目录句柄导致枚举游标停在 EOF。
        if let Some(probe_handle) = open_relative_child(ws_root, &norm, false)?
            && probe_handle.metadata()?.is_dir()
        {
            check_cargo_locks_in_target_dir(&probe_handle, &rec.path.join(&norm), 0, cancel)?;
        }
        let Some(handle) = open_relative_child(ws_root, &norm, true)? else {
            continue;
        };
        let key = norm.to_ascii_lowercase();
        let actual_id = id(&handle)?;
        if let Some(expected_id) = rec.managed_cache_ids.get(&key)
            && actual_id != *expected_id
        {
            return Err(unsafe_path(&format!(
                "已登记受管缓存路径 {norm} 的对象身份在清理前发生变化，已停止自动清理"
            ))
            .at(rec.path.join(&norm)));
        }
        if handle.metadata()?.is_dir() {
            clear_dir_verified(&handle, &actual_id, None, cancel)?;
        }
        crate::storage::platform::remove(&handle)?;
        cleaned_any = true;
    }

    // 清理工作空间根目录和缓存父目录下由引擎生成的 .yugfs-* 临时残留
    clean_engine_temps_in_dir(ws_root, cancel)?;
    for parent_rel in temp_parents {
        cancel.check()?;
        if let Some(parent_handle) = open_relative_child(ws_root, &parent_rel, false)?
            && parent_handle.metadata()?.is_dir()
        {
            clean_engine_temps_in_dir(&parent_handle, cancel)?;
        }
    }
    Ok(cleaned_any)
}

fn verify_worktree_unregistered(
    main: &Path,
    path: &Path,
    expected_id: Option<&Id>,
) -> Result<bool> {
    let entries = git::list_worktrees(main)?;
    Ok(match_worktree(&entries, path, expected_id).is_none())
}

pub(super) fn unsaved_commit_error(stage: &'static str, info: &WorkspaceInfo) -> Error {
    let path_str = info.path.display();
    let msg = match (info.head_preservation, info.actual_head.as_deref()) {
        (HeadPreservation::UnsavedDetached, Some(oid)) => {
            let short = &oid[..oid.len().min(12)];
            format!(
                "工作空间处于 detached HEAD 且当前提交 {short} 未被任何分支、标签或远程引用保存，直接删除可能导致提交丢失。请先创建分支保存：git -C \"{path_str}\" switch -c <新分支名>（或 git branch <新分支名> {oid}），或确认放弃后使用 --force"
            )
        }
        (HeadPreservation::UnsavedDetached, None) => {
            format!(
                "工作空间处于 detached HEAD 且提交未被任何持久引用保存，直接删除可能导致提交丢失。请先执行 git -C \"{path_str}\" switch -c <新分支名> 保存提交，或确认放弃后使用 --force"
            )
        }
        _ => {
            format!(
                "无法确认工作空间当前 HEAD 提交是否已被持久 Git 引用保存，拒绝在非 --force 模式下删除。请先运行 git -C \"{path_str}\" status 与 git -C \"{path_str}\" log -1 核实，或确认后使用 --force"
            )
        }
    };
    Error::new("UNSAVED_COMMITS", stage, msg).at(&info.path)
}

pub(super) fn validate_removable_path(
    path: &Path,
    root: &Path,
    main: Option<&Path>,
    project: Option<&str>,
) -> Result<()> {
    if leaf(path)?.eq_ignore_ascii_case(crate::MOUNT_NAME)
        || leaf(path)?.eq_ignore_ascii_case(".git")
    {
        return Err(unsafe_path("受管入口或元数据路径拒绝删除").at(path));
    }
    if let Some(main) = main
        && overlaps(path, main)
    {
        return Err(unsafe_path("工作空间路径与主仓重叠，拒绝删除").at(path));
    }
    if overlaps(path, root) {
        let allowed_parent = project.map(|key| root.join("workspaces").join(key));
        let ok = allowed_parent
            .as_deref()
            .is_some_and(|managed| parent(path).ok().is_some_and(|p| path_eq(p, managed)));
        if !ok {
            return Err(unsafe_path("工作空间路径与管理根非法重叠，拒绝删除").at(path));
        }
    }
    Ok(())
}

pub(super) fn cleanup_empty_project_dir(root: &Path, project: Option<&str>, volume: &str) {
    let Some(key) = project else {
        return;
    };
    let Ok(parent_chain) = same(&root.join("workspaces"), volume) else {
        return;
    };
    let Ok(dir) = reopen_owned(parent_chain.last(), key) else {
        return;
    };
    if is_link(&dir).unwrap_or(true) {
        return;
    }
    if names(&dir, &CancelToken::default())
        .map(|v| v.is_empty())
        .unwrap_or(false)
    {
        let _ = crate::storage::platform::remove(&dir);
    }
}

pub fn remove(opts: &RemoveOptions) -> Result<RemoveResult> {
    if opts.dry_run {
        return remove_inner(opts);
    }
    let collector = crate::stats::OperationCollector::start("workspace.remove");
    let res = remove_inner(opts);
    collector.finish_result(&res, |c, rep| {
        if let Some(proj) = &rep.workspace.project {
            c.set_project_key(proj);
        }
        c.set_workspace_id(&rep.workspace.workspace_id);
        c.set_sample_volume_path(&opts.repo, true);
        c.set_modes(
            rep.workspace.requested_mode.map(Mode::as_str),
            rep.workspace.actual_mode.map(Mode::as_str),
        );
    });
    res
}

fn remove_inner(opts: &RemoveOptions) -> Result<RemoveResult> {
    opts.cancel.check()?;
    let scope = resolve_scope(&opts.repo, opts.all)?;
    let mgmt = scope.management.ok_or_else(|| {
        Error::new(
            "WORKSPACE_NOT_FOUND",
            "locate",
            "当前卷尚未初始化工作空间管理根",
        )
    })?;
    remove_in_root(
        &mgmt.root,
        &scope.volume,
        scope.project_filter.as_deref(),
        opts,
    )
}

pub(super) fn remove_in_root(
    root: &Path,
    volume: &str,
    project_filter: Option<&str>,
    opts: &RemoveOptions,
) -> Result<RemoveResult> {
    remove_in_root_inner(
        root,
        volume,
        project_filter,
        opts,
        #[cfg(test)]
        &RemoveTestHooks::default(),
    )
}

pub(super) fn remove_in_root_inner(
    root: &Path,
    volume: &str,
    project_filter: Option<&str>,
    opts: &RemoveOptions,
    #[cfg(test)] hooks: &RemoveTestHooks<'_>,
) -> Result<RemoveResult> {
    opts.cancel.check()?;
    // 仅读取轻量 JSON 记录定位唯一目标，避免为无关兄弟工作空间触发 O(N) 次 git status 与目录锁扫描。
    let (all_raw, errors) = load_raw_records_with_errors(root, volume, &opts.cancel)?;
    let mut rec = select_raw_target(&all_raw, &errors, project_filter, &opts.target)?.clone();

    let _lock = WorkspaceLock::try_acquire(&rec.workspace_id)?.ok_or_else(|| {
        Error::new(
            "WORKSPACE_IN_USE",
            "lock",
            "工作空间正在被其他进程创建或清理，暂不能删除",
        )
        .at(&rec.path)
    })?;

    // 持锁后对目标工作空间执行一次权威现场核查（--force 模式跳过耗时的全量 ignored git status，
    // 保留全部身份、嵌套、租约、构建锁与 Git 登记安全检查）。
    let mut cache = HashMap::new();
    let (info, preflight_classified) =
        inspect_record_detailed(&rec, volume, true, opts.force, &mut cache);
    if info.status == WorkspaceStatus::IdentityMismatch {
        return Err(unsafe_path("目标路径身份不符或含不安全链接，拒绝自动删除").at(&info.path));
    }
    validate_removable_path(
        &info.path,
        root,
        info.main_repo.as_deref(),
        info.project.as_deref(),
    )?;
    let target_dir_id = (info.directory_exists && info.identity_matched).then_some(&rec.id);
    check_nested_workspaces(&all_raw, &rec.workspace_id, &info.path, target_dir_id)?;

    let mut warnings = info.warnings.clone();

    // 活跃租约检查：非 --force 默认拒绝；--force 显式记录警告并继续。
    let active_leases: Vec<LeaseInfo> = inspect_leases(&rec.workspace_id)?
        .into_iter()
        .filter(|l| l.active)
        .collect();
    if !active_leases.is_empty() {
        let summary = format_leases_summary(&active_leases);
        if !opts.force {
            return Err(Error::new(
                "WORKSPACE_IN_USE",
                "preflight",
                format!(
                    "工作空间当前持有 {} 个活跃租约（{}），请等待持锁方释放后重试，或确认后使用 --force",
                    active_leases.len(),
                    summary
                ),
            )
            .at(&info.path));
        }
        warnings.push(format!(
            "检测到 {} 个活跃工作空间租约（{}），已按 --force 授权继续删除",
            active_leases.len(),
            summary
        ));
    }

    if info.directory_exists && info.identity_matched {
        if std::env::current_dir()
            .ok()
            .and_then(|cwd| local(&cwd).ok())
            .is_some_and(|cwd| crate::workspace::inside_directory(&cwd, &info.path))
        {
            return Err(Error::new(
                "FILE_IN_USE",
                "preflight",
                "当前工作目录位于目标工作空间内，请先切换到其他目录后再删除",
            )
            .at(&info.path));
        }

        // 活跃构建锁检查（target 及所有已登记受管缓存目录）
        match check_activity_locks(
            &info.path,
            &rec.managed_cache_paths,
            &["cargo_profile_lock".into()],
            &opts.cancel,
        ) {
            Ok(()) => {}
            Err(e) if e.code == "CANCELLED" => return Err(e),
            Err(e) if !opts.force => return Err(e),
            Err(e) => warnings.push(format!(
                "检测到活跃构建锁或构建目录占用（{}），已按 --force 授权继续删除",
                e.message
            )),
        }

        if !opts.force && rec.is_git_repo {
            if info.git_locked {
                return Err(Error::new(
                    "WORKSPACE_LOCKED",
                    "preflight",
                    "工作树已锁定，请解锁或使用 --force",
                )
                .at(&info.path));
            }
            if !info.git_registered || info.git_prunable {
                return Err(Error::new(
                    "WORKSPACE_UNREGISTERED",
                    "preflight",
                    "工作空间未在 Git 正常登记或元数据已失效，无法安全核实未提交修改与提交保存状态；请人工检查目录内容后使用 --force",
                )
                .at(&info.path));
            }
            let dir_chain = same(&info.path, volume)?;
            if id(dir_chain.last())? != rec.id {
                return Err(unsafe_path("目标路径身份已变化，拒绝自动删除").at(&info.path));
            }
            let has_regular_git_file = match child(dir_chain.last(), ".git", None, false) {
                Ok(f) => !is_link(&f)? && f.metadata()?.is_file(),
                Err(e) if is_not_found(&e) => false,
                Err(e) => return Err(e),
            };
            if !has_regular_git_file {
                return Err(Error::new(
                    "WORKSPACE_UNREGISTERED",
                    "preflight",
                    "工作空间 .git 元数据文件缺失或损坏，无法安全核实状态；请人工检查目录内容后使用 --force",
                )
                .at(&info.path));
            }
            let classified = match preflight_classified {
                Some(c) => c,
                None => {
                    let raw_status = git::preflight_status(&info.path).map_err(|e| {
                        Error::new(
                            "DIRTY_WORKSPACE",
                            "preflight",
                            format!(
                                "无法确认工作空间是否干净（{}），请核实后使用 --force",
                                e.message
                            ),
                        )
                        .at(&info.path)
                    })?;
                    classify_worktree_status(raw_status, &rec.managed_cache_paths)
                }
            };
            if !classified.tracked_modified.is_empty() {
                return Err(Error::new(
                    "DIRTY_WORKSPACE",
                    "preflight",
                    format!(
                        "工作空间存在未提交修改（{}），请先提交/清理或使用 --force",
                        format_sample(&classified.tracked_modified, 5)
                    ),
                )
                .at(&info.path));
            }
            if !classified.untracked.is_empty() {
                return Err(Error::new(
                    "DIRTY_WORKSPACE",
                    "preflight",
                    format!(
                        "工作空间存在未跟踪文件（{}），请先移走/提交或使用 --force",
                        format_sample(&classified.untracked, 5)
                    ),
                )
                .at(&info.path));
            }
            if !classified.unknown_ignored.is_empty() {
                return Err(Error::new(
                    "UNKNOWN_IGNORED_FILES",
                    "preflight",
                    format!(
                        "工作空间存在未登记为受管缓存的忽略文件（{}），可能包含 .env、私有配置或手工数据；请移走文件或确认后使用 --force",
                        format_sample(&classified.unknown_ignored, 5)
                    ),
                )
                .at(&info.path));
            }
            verify_managed_caches_safe(dir_chain.last(), &rec, &opts.cancel)?;
            if matches!(
                info.head_preservation,
                HeadPreservation::UnsavedDetached | HeadPreservation::Unknown
            ) {
                return Err(unsaved_commit_error("preflight", &info));
            }
        }
    }

    let branch_to_delete = if opts.delete_branch {
        let b = info
            .actual_branch
            .clone()
            .or_else(|| info.branch.clone())
            .ok_or_else(|| invalid("该工作空间未关联分支，无法执行 --delete-branch"))?;
        let main = info
            .main_repo
            .as_deref()
            .ok_or_else(|| Error::new("GIT_ERROR", "preflight", "找不到主仓，无法删除分支"))?;
        let entries = match cache.get(main) {
            Some(Ok(cached)) => cached.clone(),
            _ => git::list_worktrees(main)?,
        };
        let used_elsewhere = entries.iter().any(|e| {
            !path_eq(&e.path, &info.path)
                && e.branch
                    .as_deref()
                    .is_some_and(|n| n.eq_ignore_ascii_case(&b))
        });
        if used_elsewhere {
            return Err(Error::new(
                "BRANCH_IN_USE",
                "preflight",
                "分支正被其他工作树占用",
            ));
        }
        if git::branch_head(main, &b)?.is_none() {
            return Err(Error::new("GIT_ERROR", "preflight", "目标分支不存在"));
        }
        Some((b, main.to_path_buf()))
    } else {
        None
    };

    if opts.dry_run {
        return Ok(RemoveResult {
            warnings,
            workspace: info,
            dry_run: true,
            directory_removed: false,
            git_unregistered: false,
            branch_deleted: branch_to_delete.map(|(b, _)| b),
            record_removed: false,
        });
    }

    let records_chain = same(&root.join("records"), volume)?;
    rec.state = Some(RecordState::Removing);
    rec.updated_at_ms = Some(now_ms());
    save_record(records_chain.last(), &rec, true)?;

    #[cfg(test)]
    if let Some(hook) = hooks.after_removing_persisted {
        hook(&rec.path);
    }

    let purge_result = purge_workspace_artifacts(
        &rec,
        &info,
        volume,
        opts.force,
        false,
        &opts.cancel,
        &mut warnings,
        #[cfg(test)]
        hooks,
    );
    let (directory_removed, git_unregistered) = match purge_result {
        Ok(pair) => pair,
        Err(e) => {
            rec.last_error = Some(RecordError::from(&e));
            rec.updated_at_ms = Some(now_ms());
            let _ = save_record(records_chain.last(), &rec, true);
            return Err(e);
        }
    };

    let record_removed = delete_record_file(records_chain.last(), &rec.workspace_id)?;
    cleanup_stale_leases(&rec.workspace_id);
    cleanup_empty_project_dir(root, info.project.as_deref(), volume);

    let mut branch_deleted = None;
    if let Some((branch, main)) = branch_to_delete {
        match git::delete_branch(&main, &branch, opts.force) {
            Ok(()) => branch_deleted = Some(branch),
            Err(mut e) => {
                let partial = RemoveResult {
                    workspace: info,
                    dry_run: false,
                    directory_removed,
                    git_unregistered,
                    branch_deleted: None,
                    record_removed,
                    warnings,
                };
                e.message = format!(
                    "工作空间已移除，但删除分支 {branch} 失败（未合并时可加 --force）：{}",
                    e.message
                );
                e.data = Some(Box::new(serde_json::json!(partial)));
                return Err(e);
            }
        }
    }

    Ok(RemoveResult {
        workspace: info,
        dry_run: false,
        directory_removed,
        git_unregistered,
        branch_deleted,
        record_removed,
        warnings,
    })
}

#[allow(clippy::too_many_arguments)]
pub(super) fn purge_workspace_artifacts(
    rec: &WorkspaceRecord,
    info: &WorkspaceInfo,
    volume: &str,
    force: bool,
    allow_empty_unregistered_cleanup: bool,
    cancel: &CancelToken,
    warnings: &mut Vec<String>,
    #[cfg(test)] hooks: &RemoveTestHooks<'_>,
) -> Result<(bool, bool)> {
    cancel.check()?;
    let mut directory_removed = false;
    let mut git_unregistered = false;

    if info.directory_exists && info.identity_matched {
        let parent_chain = same(parent(&rec.path)?, volume)?;
        let leaf_name = leaf(&rec.path)?;
        if info.git_registered
            && !info.git_prunable
            && let Some(main) = info.main_repo.as_deref()
        {
            let dir_handle = reopen_owned(parent_chain.last(), leaf_name)?;
            reject_link(&dir_handle)?;
            if id(&dir_handle)? != rec.id {
                return Err(unsafe_path("工作空间目录身份已改变，停止删除").at(&rec.path));
            }
            let has_regular_git_file = match child(&dir_handle, ".git", None, false) {
                Ok(f) => !is_link(&f)? && f.metadata()?.is_file(),
                Err(e) if is_not_found(&e) => false,
                Err(e) => return Err(e),
            };

            if !force {
                if !has_regular_git_file {
                    return Err(Error::new(
                        "WORKSPACE_UNREGISTERED",
                        "remove",
                        "工作空间 .git 元数据文件缺失或已损坏，拒绝在非 --force 模式下删除目录",
                    )
                    .at(&rec.path));
                }
                // 非 --force 安全删除：严禁清空整个目录，仅清理明确登记归属的受管缓存与引擎临时对象。
                clean_managed_caches_and_temps(&dir_handle, rec, cancel)?;
                drop(dir_handle);
                cancel.check()?;

                // 清理完缓存后、调用 Git 删除前再核查一次状态，收紧忽略文件与未跟踪文件的 TOCTOU 窗口。
                let post_status = git::preflight_status(&rec.path)?;
                let classified = classify_worktree_status(post_status, &rec.managed_cache_paths);
                if !classified.tracked_modified.is_empty() {
                    return Err(Error::new(
                        "DIRTY_WORKSPACE",
                        "remove",
                        format!(
                            "预检后检测到工作空间产生未提交修改（{}），已中止安全删除并保留数据",
                            format_sample(&classified.tracked_modified, 5)
                        ),
                    )
                    .at(&rec.path));
                }
                if !classified.untracked.is_empty() {
                    return Err(Error::new(
                        "DIRTY_WORKSPACE",
                        "remove",
                        format!(
                            "预检后检测到工作空间新增未跟踪文件（{}），已中止安全删除并保留数据",
                            format_sample(&classified.untracked, 5)
                        ),
                    )
                    .at(&rec.path));
                }
                if !classified.unknown_ignored.is_empty() {
                    return Err(Error::new(
                        "UNKNOWN_IGNORED_FILES",
                        "remove",
                        format!(
                            "预检后检测到未知忽略文件（{}），已中止安全删除并保留数据",
                            format_sample(&classified.unknown_ignored, 5)
                        ),
                    )
                    .at(&rec.path));
                }

                #[cfg(test)]
                if let Some(hook) = hooks.before_git_worktree_remove {
                    hook(&rec.path);
                }

                cancel.check()?;
                // 保留 Git 原生非 --force 保护，严禁失败后自动降级为暴力删除目录。
                git::worktree_remove(main, &rec.path, WorktreeRemoveMode::Safe).map_err(|e| {
                    Error::new(
                        "GIT_ERROR",
                        "remove",
                        format!(
                            "Git 安全移除工作树被拒绝（已保留目录与全部数据，未降级强制删除）：{}",
                            e.message
                        ),
                    )
                    .at(&rec.path)
                })?;

                if !verify_worktree_unregistered(main, &rec.path, Some(&rec.id))? {
                    return Err(Error::new(
                        "GIT_ERROR",
                        "remove",
                        "git worktree remove 返回成功，但复查 git worktree list 仍存在该工作树登记；未自动执行全局 prune，请手工核实",
                    )
                    .at(&rec.path));
                }
                git_unregistered = true;

                match Chain::open(&rec.path) {
                    Err(e) if is_not_found(&e) => directory_removed = true,
                    Ok(rem) => {
                        if id(rem.last())? == rec.id && names(rem.last(), cancel)?.is_empty() {
                            drop(rem);
                            let h = reopen_owned(parent_chain.last(), leaf_name)?;
                            reject_link(&h)?;
                            if id(&h)? == rec.id {
                                crate::storage::platform::remove(&h)?;
                                directory_removed = true;
                            }
                        } else {
                            return Err(Error::new(
                                "IO_ERROR",
                                "remove",
                                "Git 已注销工作树，但目录仍非空且存在残留文件，已保守停止删除",
                            )
                            .at(&rec.path));
                        }
                    }
                    Err(e) => return Err(e),
                }
            } else if has_regular_git_file {
                // 用户显式授权 --force：先按父句柄安全清空内容（避免外部 Junction 逃逸并处理只读文件），再调用 Git 精确注销。
                clear_dir_verified(&dir_handle, &rec.id, Some(".git"), cancel)?;
                drop(dir_handle);

                let mode = if info.git_locked {
                    WorktreeRemoveMode::ForceLocked
                } else {
                    WorktreeRemoveMode::Force
                };
                match git::worktree_remove(main, &rec.path, mode) {
                    Ok(()) => {
                        match verify_worktree_unregistered(main, &rec.path, Some(&rec.id)) {
                            Ok(true) => git_unregistered = true,
                            Ok(false) => {
                                warnings.push(
                                    "git worktree remove 返回成功，但复查 git worktree list 仍存在该工作树登记；为保护同仓其他工作树未自动执行全局 prune，请先运行 yugfs workspace prune-git --dry-run 检查"
                                        .into(),
                                );
                            }
                            Err(e) => {
                                warnings.push(format!(
                                    "无法复查 Git worktree 注销状态（{}），未确认注销成功",
                                    e.message
                                ));
                            }
                        }
                        match Chain::open(&rec.path) {
                            Err(e) if is_not_found(&e) => directory_removed = true,
                            Ok(_) => {
                                match remove_tree_verified(
                                    parent_chain.last(),
                                    leaf_name,
                                    &rec.id,
                                    cancel,
                                ) {
                                    Ok(()) => directory_removed = true,
                                    Err(rm_err) if is_not_found(&rm_err) => {
                                        directory_removed = true;
                                    }
                                    Err(rm_err) => return Err(rm_err),
                                }
                            }
                            Err(e) => return Err(e),
                        }
                    }
                    Err(e) => {
                        warnings.push(format!(
                            "Git 精确注销工作树失败，已改用安全句柄清理目录；为保护同仓其他工作树，未自动执行 git worktree prune --expire now，请先运行 yugfs workspace prune-git --dry-run 核对受影响项后再显式清理：{}",
                            e.message
                        ));
                        match remove_tree_verified(parent_chain.last(), leaf_name, &rec.id, cancel)
                        {
                            Ok(()) => directory_removed = true,
                            Err(rm_err) if is_not_found(&rm_err) => directory_removed = true,
                            Err(rm_err) => return Err(rm_err),
                        }
                    }
                }
            } else {
                drop(dir_handle);
                remove_tree_verified(parent_chain.last(), leaf_name, &rec.id, cancel)?;
                directory_removed = true;
                warnings.push(
                    "工作空间 .git 文件缺失或损坏，已清理目录但未自动执行仓库级 git worktree prune；请先运行 yugfs workspace prune-git --dry-run 核对后再显式清理"
                        .into(),
                );
            }
        } else if !rec.is_git_repo {
            // 非 Git 普通目录工作空间：按父句柄与对象身份安全删除，绝不跟随外部 Junction。
            remove_tree_verified(parent_chain.last(), leaf_name, &rec.id, cancel)?;
            directory_removed = true;
        } else {
            if !force {
                if !allow_empty_unregistered_cleanup {
                    return Err(Error::new(
                        "WORKSPACE_UNREGISTERED",
                        "remove",
                        "工作空间未在 Git 正常登记，拒绝在非 --force 模式下直接删除目录",
                    )
                    .at(&rec.path));
                }
                let dir_handle = reopen_owned(parent_chain.last(), leaf_name)?;
                reject_link(&dir_handle)?;
                if id(&dir_handle)? != rec.id {
                    return Err(unsafe_path("工作空间目录身份已改变，停止删除").at(&rec.path));
                }
                if !dir_only_empty_or_engine_temps(&dir_handle, cancel)? {
                    return Err(Error::new(
                        "WORKSPACE_UNREGISTERED",
                        "recover",
                        "未完成检出的目录中包含非引擎临时文件，拒绝在非 --force 模式下清理",
                    )
                    .at(&rec.path));
                }
                drop(dir_handle);
            }
            remove_tree_verified(parent_chain.last(), leaf_name, &rec.id, cancel)?;
            directory_removed = true;
            if info.git_registered {
                warnings.push(
                    "工作空间目录已清理，但无法通过 Git 单工作树接口注销；为保护同仓其他工作树未自动执行全局 git worktree prune，请先运行 yugfs workspace prune-git --dry-run 检查"
                        .into(),
                );
            }
        }
    } else if info.git_registered {
        warnings.push(
            "工作空间目录已不存在，无法通过 Git 单工作树接口注销；为保护同仓其他工作树（含外部工具或离线路径工作树），已禁止自动执行 git worktree prune --expire now。请先运行 yugfs workspace prune-git --dry-run 核对受影响工作树后再按需执行 yugfs workspace prune-git --yes"
                .into(),
        );
    }

    Ok((directory_removed, git_unregistered))
}
