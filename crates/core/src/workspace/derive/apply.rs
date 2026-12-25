use super::*;
use crate::workspace::lifecycle::{RecoverItem, RecoverReport, WorkspaceStatus};

pub(crate) const APPLY_INTENT_VERSION: u32 = 1;
pub(crate) const APPLY_INTENTS_DIR: &str = "apply-intents";

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum ApplyIntentState {
    Applying,
    Failed,
    Cancelled,
    RollingBack,
    Completed,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ApplyIntentEntry {
    pub rel_path: String,
    pub id: Id,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ApplyIntentRecord {
    pub version: u32,
    pub operation_id: String,
    pub project: String,
    pub target: PathBuf,
    pub target_id: Id,
    pub source_kind: String,
    pub source: Option<PathBuf>,
    pub snapshot: Option<String>,
    pub staging_prefix: String,
    pub state: ApplyIntentState,
    pub target_head: String,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
    #[serde(default)]
    pub existing_dirs: Vec<ApplyIntentEntry>,
    #[serde(default)]
    pub created_dirs: Vec<ApplyIntentEntry>,
    #[serde(default)]
    pub created_files: Vec<ApplyIntentEntry>,
    #[serde(default)]
    pub planned_files: Vec<String>,
    pub last_error: Option<RecordError>,
}

#[derive(Debug, Default)]
pub(crate) struct ApplyIntentCleanupSummary {
    pub staging_removed: usize,
    pub files_removed: usize,
    pub dirs_removed: usize,
    pub skipped_items: usize,
    pub warnings: Vec<String>,
}

fn intent_lock_key(op_id: &str) -> String {
    format!("apply-intent-{op_id}")
}

fn intent_file_name(op_id: &str) -> Result<String> {
    let fname = format!("{op_id}.json");
    name(&fname)?;
    Ok(fname)
}

fn save_apply_intent(intents_dir: &File, rec: &ApplyIntentRecord, overwrite: bool) -> Result<()> {
    let target = intent_file_name(&rec.operation_id)?;
    let tmp = format!(".intent-{}.tmp", operation_id());
    let mut temp = child(intents_dir, &tmp, Some(false), false)?;
    let res = crate::workspace::write(&mut temp, rec).and_then(|_| {
        if overwrite {
            replace(&temp, intents_dir, &target)
        } else {
            publish(&temp, intents_dir, &target)
        }
    });
    if let Err(mut e) = res {
        if let Err(cleanup) = crate::storage::platform::remove(&temp) {
            e.message
                .push_str(&format!("，临时 apply-intent 清理失败 {cleanup}"));
        }
        return Err(e);
    }
    Ok(())
}

fn delete_apply_intent(intents_dir: &File, op_id: &str) -> Result<bool> {
    let fname = intent_file_name(op_id)?;
    match reopen_owned(intents_dir, &fname) {
        Ok(f) => {
            reject_link(&f)?;
            crate::storage::platform::remove(&f)?;
            Ok(true)
        }
        Err(e) if is_not_found(&e) => Ok(false),
        Err(e) => Err(e),
    }
}

fn read_apply_intent(intents_dir: &File, filename: &str) -> Result<ApplyIntentRecord> {
    let f = child(intents_dir, filename, None, true)?;
    reject_link(&f)?;
    let rec: ApplyIntentRecord =
        serde_json::from_reader(f).map_err(|_| unsafe_path("apply-intent 记录损坏"))?;
    if rec.version != APPLY_INTENT_VERSION {
        return Err(unsafe_path("不支持的 apply-intent 记录版本"));
    }
    let expected = intent_file_name(&rec.operation_id)?;
    if !expected.eq_ignore_ascii_case(filename) {
        return Err(unsafe_path("apply-intent 记录文件名与操作 ID 不匹配"));
    }
    if local(&rec.target)? != rec.target {
        return Err(unsafe_path("apply-intent 目标路径无效"));
    }
    Ok(rec)
}

fn open_rel_handle(root: &File, rel: &str, for_delete: bool) -> Result<Option<File>> {
    let norm = normalize_rel_path(rel);
    if norm.is_empty() {
        return Ok(None);
    }
    relative(&norm)?;
    let parts: Vec<&str> = norm.split('/').collect();
    let mut cur: Option<File> = None;
    for (idx, seg) in parts.iter().enumerate() {
        let parent_ref = cur.as_ref().unwrap_or(root);
        let is_last = idx + 1 == parts.len();
        let next = if is_last && for_delete {
            reopen_owned(parent_ref, seg)
        } else {
            child(parent_ref, seg, None, false)
        };
        match next {
            Ok(f) => {
                reject_link(&f)?;
                cur = Some(f);
            }
            Err(e) if is_not_found(&e) => return Ok(None),
            Err(e) => return Err(e.at(rel)),
        }
    }
    Ok(cur)
}

fn clean_staging_in_dir(
    dir: &File,
    staging_prefix: &str,
    dry_run: bool,
    cancel: &CancelToken,
    summary: &mut ApplyIntentCleanupSummary,
) -> Result<()> {
    if staging_prefix.is_empty() || !staging_prefix.starts_with(".yugfs-b-") {
        return Ok(());
    }
    for entry in names(dir, cancel)? {
        cancel.check()?;
        if !entry.starts_with(staging_prefix) {
            continue;
        }
        let f = match reopen_owned(dir, &entry) {
            Ok(f) => f,
            Err(e) if is_not_found(&e) => continue,
            Err(e) => return Err(e.at(&entry)),
        };
        if is_link(&f)? || !f.metadata()?.is_file() {
            summary.skipped_items += 1;
            summary
                .warnings
                .push(format!("staging 条目 {entry} 类型或链接异常，已保守跳过"));
            continue;
        }
        if !dry_run {
            crate::storage::platform::remove(&f)?;
        }
        summary.staging_removed += 1;
    }
    Ok(())
}

/// 严格按所有权回滚一次 External Apply 操作：
/// 1. 仅在目标工作树句柄身份与 `target_id` 一致时操作；
/// 2. 清理归属本次 `staging_prefix` 的残留临时文件（位于目标根、`existing_dirs` 与 `created_dirs`）；
/// 3. 仅删除 `created_files` 中 `Id` 严格匹配且未进入当前目标受保护路径（HEAD/Index/staged）的文件；
/// 4. 按从深到浅顺序仅删除 `created_dirs` 中 `Id` 严格匹配且已为空的目录；
/// 5. 绝不删除 `existing_dirs` 或任何无法证明属于本次操作的数据。
pub(crate) fn rollback_apply_intent(
    rec: &ApplyIntentRecord,
    dry_run: bool,
    cancel: &CancelToken,
) -> Result<ApplyIntentCleanupSummary> {
    cancel.check()?;
    let mut summary = ApplyIntentCleanupSummary::default();

    let target_chain = match Chain::open(&rec.target) {
        Ok(c) => c,
        Err(e) if is_not_found(&e) => {
            summary
                .warnings
                .push("目标外部工作树目录已不存在，仅清理失效的 apply-intent 记录".into());
            return Ok(summary);
        }
        Err(e) => return Err(e.at(&rec.target)),
    };
    if id(target_chain.last())? != rec.target_id {
        return Err(unsafe_path(
            "目标外部工作树目录身份与 apply-intent 记录不符，拒绝执行恢复清理",
        )
        .at(&rec.target));
    }

    // 读取当前目标受保护路径（HEAD + Index + staged），哪怕属于 created_files 若用户已将其纳入 Git 跟踪/暂存也绝不删除。
    let current_protected = capture_target_git_protection(&rec.target)
        .map(|p| p.protected)
        .unwrap_or_default();

    // 1) 清理本次操作的 staging 残留（按唯一 staging_prefix 精确归属）
    clean_staging_in_dir(
        target_chain.last(),
        &rec.staging_prefix,
        dry_run,
        cancel,
        &mut summary,
    )?;

    let mut scan_dirs: Vec<(&str, &Id)> = Vec::new();
    for entry in rec.existing_dirs.iter().chain(rec.created_dirs.iter()) {
        scan_dirs.push((entry.rel_path.as_str(), &entry.id));
    }
    for (rel_dir, expected_id) in scan_dirs {
        cancel.check()?;
        match open_rel_handle(target_chain.last(), rel_dir, false) {
            Ok(Some(dir_h)) => {
                if !dir_h.metadata()?.is_dir() {
                    summary.skipped_items += 1;
                    summary.warnings.push(format!(
                        "目录 {rel_dir} 已被非目录对象占用，跳过 staging 清理"
                    ));
                    continue;
                }
                if id(&dir_h)? != *expected_id {
                    summary.skipped_items += 1;
                    summary
                        .warnings
                        .push(format!("目录 {rel_dir} 身份已变化，跳过其内 staging 清理"));
                    continue;
                }
                clean_staging_in_dir(&dir_h, &rec.staging_prefix, dry_run, cancel, &mut summary)?;
            }
            Ok(None) => {}
            Err(e) => {
                summary.skipped_items += 1;
                summary.warnings.push(format!(
                    "无法安全打开目录 {rel_dir} 清理 staging：{}",
                    e.message
                ));
            }
        }
    }

    // 2) 仅清理通过精确文件 Id 确认属于本次操作且未受 Git 保护的文件
    for entry in &rec.created_files {
        cancel.check()?;
        let norm = normalize_rel_path(&entry.rel_path);
        if norm.is_empty() {
            continue;
        }
        if conflicts_with_tracked(&norm, &current_protected) {
            summary.skipped_items += 1;
            summary.warnings.push(format!(
                "文件 {norm} 现已处于目标 HEAD/Index 保护集合中，恢复时保留"
            ));
            continue;
        }
        match open_rel_handle(target_chain.last(), &norm, !dry_run) {
            Ok(Some(f)) => {
                if !f.metadata()?.is_file() {
                    summary.skipped_items += 1;
                    summary
                        .warnings
                        .push(format!("路径 {norm} 已不再是普通文件，恢复时保留"));
                    continue;
                }
                if id(&f)? != entry.id {
                    summary.skipped_items += 1;
                    summary.warnings.push(format!(
                        "文件 {norm} 的对象身份与本次写入记录不一致（可能已被用户替换），恢复时保留"
                    ));
                    continue;
                }
                if !dry_run {
                    crate::storage::platform::remove(&f)?;
                }
                summary.files_removed += 1;
            }
            Ok(None) => {}
            Err(e) => {
                summary.skipped_items += 1;
                summary
                    .warnings
                    .push(format!("无法安全校验文件 {norm}，已保留：{}", e.message));
            }
        }
    }

    // 3) 按深度从深到浅清理本次新建且当前为空、身份匹配的目录（绝不删除 existing_dirs）
    let mut dirs_by_depth: Vec<&ApplyIntentEntry> = rec.created_dirs.iter().collect();
    dirs_by_depth.sort_by(|a, b| {
        let da = a.rel_path.matches('/').count();
        let db = b.rel_path.matches('/').count();
        db.cmp(&da).then_with(|| b.rel_path.cmp(&a.rel_path))
    });
    for entry in dirs_by_depth {
        cancel.check()?;
        let norm = normalize_rel_path(&entry.rel_path);
        if norm.is_empty() {
            continue;
        }
        match open_rel_handle(target_chain.last(), &norm, !dry_run) {
            Ok(Some(d)) => {
                if !d.metadata()?.is_dir() {
                    summary.skipped_items += 1;
                    continue;
                }
                if id(&d)? != entry.id {
                    summary.skipped_items += 1;
                    summary
                        .warnings
                        .push(format!("新建目录 {norm} 身份已变化，恢复时保留"));
                    continue;
                }
                let children = names(&d, cancel)?;
                if !dry_run {
                    if !children.is_empty() {
                        summary.skipped_items += 1;
                        summary.warnings.push(format!(
                            "新建目录 {norm} 仍包含其他文件或子目录，恢复时保留"
                        ));
                        continue;
                    }
                    crate::storage::platform::remove(&d)?;
                }
                summary.dirs_removed += 1;
            }
            Ok(None) => {}
            Err(e) => {
                summary.skipped_items += 1;
                summary.warnings.push(format!(
                    "无法安全校验新建目录 {norm}，已保留：{}",
                    e.message
                ));
            }
        }
    }

    Ok(summary)
}

/// 由 `workspace recover` 调用：扫描并恢复 `<mgmt.root>/apply-intents/*.json` 中残留的中断外部应用记录。
pub(in crate::workspace) fn recover_apply_intents(
    root: &Path,
    volume: &str,
    project_filter: Option<&str>,
    dry_run: bool,
    cancel: &CancelToken,
    report: &mut RecoverReport,
    errors: &mut Vec<Error>,
) -> Result<()> {
    let intents_path = root.join(APPLY_INTENTS_DIR);
    let intents_chain = match same(&intents_path, volume) {
        Ok(c) => c,
        Err(e) if is_not_found(&e) => return Ok(()),
        Err(e) => return Err(e),
    };
    let mut files = names(intents_chain.last(), cancel)?;
    files.sort();
    for filename in files {
        cancel.check()?;
        if !filename.ends_with(".json") {
            continue;
        }
        let rec_path = intents_path.join(&filename);
        let rec = match read_apply_intent(intents_chain.last(), &filename) {
            Ok(r) => r,
            Err(e) => {
                errors.push(e.stage("recover").at(&rec_path));
                continue;
            }
        };
        if let Some(filter) = project_filter
            && rec.project != filter
        {
            continue;
        }
        report.scanned += 1;

        let lock_key = intent_lock_key(&rec.operation_id);
        let Some(_lock) = WorkspaceLock::try_acquire(&lock_key)? else {
            report.skipped += 1;
            report.items.push(RecoverItem {
                workspace_id: rec.operation_id.clone(),
                name: format!("apply-intent:{}", rec.operation_id),
                path: rec.target.clone(),
                status: WorkspaceStatus::InProgress,
                action: "skipped",
                directory_removed: false,
                git_unregistered: false,
                branch_deleted: None,
                record_removed: false,
                reason: Some("外部状态应用操作正在进行中，已跳过".into()),
                warnings: vec![],
                error: None,
            });
            continue;
        };

        // 持锁后复查一次记录，避免并发刚完成删除
        let fresh = match read_apply_intent(intents_chain.last(), &filename) {
            Ok(r) => r,
            Err(e) if is_not_found(&e) => continue,
            Err(e) => {
                errors.push(e.stage("recover").at(&rec_path));
                continue;
            }
        };

        if dry_run {
            match rollback_apply_intent(&fresh, true, cancel) {
                Ok(summary) => {
                    report.recovered += 1;
                    report.items.push(RecoverItem {
                        workspace_id: fresh.operation_id.clone(),
                        name: format!("apply-intent:{}", fresh.operation_id),
                        path: fresh.target.clone(),
                        status: WorkspaceStatus::Incomplete,
                        action: "plan",
                        directory_removed: false,
                        git_unregistered: false,
                        branch_deleted: None,
                        record_removed: true,
                        reason: Some(format!(
                            "计划恢复中断的外部应用（待清理 staging {} 个、文件 {} 个、新建空目录 {} 个）",
                            summary.staging_removed, summary.files_removed, summary.dirs_removed
                        )),
                        warnings: summary.warnings,
                        error: None,
                    });
                }
                Err(e) => {
                    report.skipped += 1;
                    report.items.push(RecoverItem {
                        workspace_id: fresh.operation_id.clone(),
                        name: format!("apply-intent:{}", fresh.operation_id),
                        path: fresh.target.clone(),
                        status: WorkspaceStatus::IdentityMismatch,
                        action: "skipped",
                        directory_removed: false,
                        git_unregistered: false,
                        branch_deleted: None,
                        record_removed: false,
                        reason: Some(e.message),
                        warnings: vec![],
                        error: None,
                    });
                }
            }
            continue;
        }

        let mut updating = fresh.clone();
        updating.state = ApplyIntentState::RollingBack;
        updating.updated_at_ms = now_ms();
        let _ = save_apply_intent(intents_chain.last(), &updating, true);

        match rollback_apply_intent(&updating, false, cancel) {
            Ok(summary) => {
                let rec_removed =
                    delete_apply_intent(intents_chain.last(), &updating.operation_id)?;
                report.recovered += 1;
                report.items.push(RecoverItem {
                    workspace_id: updating.operation_id.clone(),
                    name: format!("apply-intent:{}", updating.operation_id),
                    path: updating.target.clone(),
                    status: WorkspaceStatus::Incomplete,
                    action: "recovered",
                    directory_removed: false,
                    git_unregistered: false,
                    branch_deleted: None,
                    record_removed: rec_removed,
                    reason: Some(format!(
                        "已恢复中断的外部应用（清理 staging {} 个、文件 {} 个、新建空目录 {} 个，跳过保留 {} 项）",
                        summary.staging_removed,
                        summary.files_removed,
                        summary.dirs_removed,
                        summary.skipped_items
                    )),
                    warnings: summary.warnings,
                    error: None,
                });
            }
            Err(e) if e.code == "PATH_UNSAFE" => {
                report.skipped += 1;
                report.items.push(RecoverItem {
                    workspace_id: updating.operation_id.clone(),
                    name: format!("apply-intent:{}", updating.operation_id),
                    path: updating.target.clone(),
                    status: WorkspaceStatus::IdentityMismatch,
                    action: "skipped",
                    directory_removed: false,
                    git_unregistered: false,
                    branch_deleted: None,
                    record_removed: false,
                    reason: Some(e.message),
                    warnings: vec![],
                    error: None,
                });
            }
            Err(e) => {
                report.failed += 1;
                errors.push(e.clone());
                report.items.push(RecoverItem {
                    workspace_id: updating.operation_id.clone(),
                    name: format!("apply-intent:{}", updating.operation_id),
                    path: updating.target.clone(),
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
    Ok(())
}

/// 向外部工具（如 T3 Code）已创建的同卷 Git Worktree 安全应用状态（支持来源目录或 Snapshot）。
pub fn apply_state_to_worktree(
    engine: &Engine,
    opts: &ExternalApplyOptions,
) -> Result<ExternalApplyReport> {
    if opts.dry_run {
        return apply_state_to_worktree_inner(engine, opts);
    }
    let collector = crate::stats::OperationCollector::start("workspace.apply");
    let res = apply_state_to_worktree_inner(engine, opts);
    collector.finish_result(&res, |c, rep| {
        c.set_operation_id(rep.operation_id.clone());
        if let Ok(key) = super::super::resolve_project_key(&rep.worktree) {
            c.set_project_key(key);
        }
        if let Ok(ws_id) = super::super::external_worktree_id(&rep.worktree) {
            c.set_workspace_id(ws_id);
        }
        c.set_sample_volume_path(&rep.worktree, false);
        c.set_clone_flags(Some(rep.clone_supported), rep.clone_verified);
        c.set_operation_stats(&rep.stats);
    });
    res
}

fn apply_state_to_worktree_inner(
    engine: &Engine,
    opts: &ExternalApplyOptions,
) -> Result<ExternalApplyReport> {
    let layout_fn = |main: &Path| -> Result<Initialization> {
        let mut mgmt = layout(main, None)?;
        if !opts.dry_run {
            let _root = initialize(&mut mgmt)?;
        }
        Ok(mgmt)
    };
    apply_state_to_worktree_with_layout(engine, opts, layout_fn)
}

pub(super) fn apply_state_to_worktree_with_layout(
    engine: &Engine,
    opts: &ExternalApplyOptions,
    resolve_mgmt: impl FnOnce(&Path) -> Result<Initialization>,
) -> Result<ExternalApplyReport> {
    opts.cancel.check()?;
    let total_start = Instant::now();
    let op_id = operation_id();
    let (wt_path, wt_chain) = resolve_external_worktree_path(&opts.worktree)?;
    let _target_lease = source_lease(&wt_path, opts.dry_run)?;
    let _intent_lock = if !opts.dry_run {
        Some(
            WorkspaceLock::try_acquire(&intent_lock_key(&op_id))?
                .ok_or_else(|| Error::new("WORKSPACE_IN_USE", "lock", "外部应用操作锁冲突"))?,
        )
    } else {
        None
    };
    let wt_id = id(wt_chain.last())?;
    let wt_caps = capabilities(wt_chain.last())?;
    let clone_supported = wt_caps.can_clone();
    let wt_vol = wt_caps.volume;
    if !opts.allow_copy {
        // 严格模式仍须确认卷支持块克隆；若 allow_copy=true，允许在非 ReFS 卷上显式回退复制（例如 NTFS 测试与显式降级）。
        let _ = volume_of(&wt_path)?;
    }
    let repo_ref = RepoRef::load(&wt_path)?;
    same(&repo_ref.main, &wt_vol)?;
    if id(Chain::open(&repo_ref.path)?.last())? != wt_id {
        return Err(unsafe_path("目标必须指向 Git 工作树根目录"));
    }

    if opts.source.is_some() == opts.snapshot.is_some() {
        return Err(invalid("必须且只能指定 --source 或 --snapshot 其中之一"));
    }

    let target_protection_before = capture_target_git_protection(&wt_path)?;
    let staging_prefix = format!(".yugfs-b-{op_id}-");

    let mut timings = StageTimings::default();
    let mut counts = Counts::default();
    let mut skip_reasons = vec![];
    let mut warnings = vec![];

    if let Some(snap_target) = &opts.snapshot {
        let mgmt = resolve_mgmt(&repo_ref.main)?;
        let verify_start = Instant::now();
        let resolved = snapshot::resolve_and_lock_snapshot(
            &mgmt,
            Some(&repo_ref.key),
            snap_target,
            opts.verify_mode,
            &opts.cancel,
        )?;
        timings.verify_ms = verify_start.elapsed().as_millis();
        warnings.extend(resolved.warnings.clone());
        let snap_id = resolved.manifest.snapshot_id.clone();

        // 外部已有 Worktree 已包含 Git 跟踪源码：顶层仅排除敏感与与受保护文件直接冲突的条目；
        // 对目录（含已存在目录及包含跟踪文件的目录如 src/）交由 transfer_rel_entries_with_tracking 逐项安全深入，
        // 严格保护 HEAD/Index/暂存/用户已有文件，同时允许继承其中尚不存在的非跟踪/忽略文件。
        let scan_start = Instant::now();
        let snap_tree = resolved.manifest.path.join("tree");
        let tree_chain = Chain::open(&snap_tree)?;
        let mut candidates = vec![];
        for entry in names(tree_chain.last(), &opts.cancel)? {
            opts.cancel.check()?;
            let norm = normalize_rel_path(&entry);
            if norm.is_empty() {
                continue;
            }
            if excluded_extra(Path::new(&norm)) {
                record_skip_reason(&mut skip_reasons, "sensitive-file", &norm);
                continue;
            }
            candidates.push(norm);
        }
        candidates.sort();
        timings.scan_ms = scan_start.elapsed().as_millis();

        let storage_start = Instant::now();
        let original: BTreeSet<String> = resolved
            .manifest
            .file_semantics
            .original_readonly_paths
            .iter()
            .map(|p| normalize_rel_path(p).to_ascii_lowercase())
            .collect();

        let applied = execute_tracked_external_apply(
            engine,
            &mgmt,
            &repo_ref.key,
            &op_id,
            &wt_path,
            &wt_id,
            "snapshot",
            None,
            Some(snap_id.clone()),
            &staging_prefix,
            &target_protection_before,
            &snap_tree,
            &candidates,
            Conflict::SkipExisting(Some(&original)),
            opts,
            &mut counts,
            &mut skip_reasons,
            &mut warnings,
            |cancel| {
                resolved.check_unchanged(cancel)?;
                verify_target_protection_unchanged(&wt_path, &target_protection_before)
            },
        )?;

        timings.storage_ms = storage_start.elapsed().as_millis();
        timings.total_ms = total_start.elapsed().as_millis();
        let cloned_bytes = counts.cloned_bytes;
        let copied_bytes = counts.written_bytes;
        return Ok(ExternalApplyReport {
            operation_id: op_id,
            worktree: wt_path.clone(),
            requested_worktree: opts.worktree.clone(),
            source_kind: "snapshot",
            snapshot_id: Some(snap_id),
            dry_run: opts.dry_run,
            clone_supported,
            clone_verified: (!opts.dry_run).then_some(cloned_bytes > 0),
            cloned_bytes,
            copied_bytes,
            applied_entries: applied,
            stats: OperationStats {
                source_path: Some(resolved.manifest.path.clone()),
                target_path: Some(wt_path),
                workspace_id: None,
                requested_strategy: "external-worktree-snapshot".into(),
                actual_strategy: "external-worktree-snapshot".into(),
                scanned_files: candidates.len() as u64,
                counts,
                timings,
                skip_reasons,
                fallback_reasons: vec![],
            },
            warnings,
        });
    }

    let src_root = local(opts.source.as_ref().unwrap())?;
    same(&src_root, &wt_vol)?;
    if overlaps(&src_root, &wt_path) {
        return Err(unsafe_path("来源路径与目标外部工作树重叠"));
    }

    let scan_start = Instant::now();
    let _source_lease = source_lease(&src_root, opts.dry_run)?;
    let source_repo = RepoRef::load(&src_root)?;
    if id(Chain::open(&source_repo.path)?.last())? != id(Chain::open(&src_root)?.last())? {
        return Err(unsafe_path("来源必须指向工作树根目录"));
    }
    let src_status = git::preflight_detailed_status(&src_root)?;
    let mut candidates = vec![];
    if opts.include_untracked {
        for f in &src_status.untracked {
            let norm = normalize_rel_path(f);
            if excluded_extra(Path::new(&norm)) {
                record_skip_reason(&mut skip_reasons, "sensitive-file", &norm);
            } else if conflicts_with_tracked(&norm, &target_protection_before.protected) {
                record_skip_reason(&mut skip_reasons, "tracked-path-conflict", &norm);
            } else {
                candidates.push(norm);
            }
        }
    }
    collect_ignored_candidates(
        &opts.inherit_ignored,
        &src_status.ignored,
        &target_protection_before.protected,
        &mut candidates,
        &mut skip_reasons,
    )?;
    timings.scan_ms = scan_start.elapsed().as_millis();

    let storage_start = Instant::now();
    let signature = fingerprint_rel_paths(&src_root, &candidates, &opts.cancel)?;
    let mgmt = if !opts.dry_run && !candidates.is_empty() {
        Some(resolve_mgmt(&repo_ref.main)?)
    } else {
        None
    };

    let applied = if let Some(mgmt) = mgmt.as_ref() {
        execute_tracked_external_apply(
            engine,
            mgmt,
            &repo_ref.key,
            &op_id,
            &wt_path,
            &wt_id,
            "source",
            Some(src_root.clone()),
            None,
            &staging_prefix,
            &target_protection_before,
            &src_root,
            &candidates,
            Conflict::SkipExisting(None),
            opts,
            &mut counts,
            &mut skip_reasons,
            &mut warnings,
            |cancel| {
                let post_sig = fingerprint_rel_paths(&src_root, &candidates, cancel)?;
                if signature != post_sig {
                    return Err(Error::new(
                        "SOURCE_CHANGED",
                        "verify",
                        "应用期间来源文件元数据发生变化",
                    ));
                }
                if git::preflight_detailed_status(&src_root)? != src_status {
                    return Err(Error::new(
                        "SOURCE_CHANGED",
                        "verify",
                        "应用期间来源工作树 Git 状态发生变化",
                    ));
                }
                verify_target_protection_unchanged(&wt_path, &target_protection_before)
            },
        )?
    } else {
        let mut tracker = TransferOwnershipTracker::new(
            Some(&target_protection_before.protected),
            staging_prefix.clone(),
        );
        transfer_rel_entries_with_tracking(
            engine,
            &src_root,
            &wt_path,
            &candidates,
            Conflict::SkipExisting(None),
            opts.hardlink_policy,
            opts.allow_copy,
            opts.dry_run,
            &opts.cancel,
            &mut counts,
            &mut skip_reasons,
            &mut warnings,
            Some(&mut tracker),
        )?
    };

    timings.storage_ms = storage_start.elapsed().as_millis();
    timings.total_ms = total_start.elapsed().as_millis();

    let cloned_bytes = counts.cloned_bytes;
    let copied_bytes = counts.written_bytes;
    Ok(ExternalApplyReport {
        operation_id: op_id,
        worktree: wt_path.clone(),
        requested_worktree: opts.worktree.clone(),
        source_kind: "source",
        snapshot_id: None,
        dry_run: opts.dry_run,
        clone_supported,
        clone_verified: (!opts.dry_run).then_some(cloned_bytes > 0),
        cloned_bytes,
        copied_bytes,
        applied_entries: applied,
        stats: OperationStats {
            source_path: Some(src_root),
            target_path: Some(wt_path),
            workspace_id: None,
            requested_strategy: "external-worktree-inherit".into(),
            actual_strategy: "external-worktree-inherit".into(),
            scanned_files: candidates.len() as u64,
            counts,
            timings,
            skip_reasons,
            fallback_reasons: vec![],
        },
        warnings,
    })
}

fn verify_target_protection_unchanged(wt_path: &Path, before: &TargetGitProtection) -> Result<()> {
    let after = capture_target_git_protection(wt_path)?;
    if after.head_oid != before.head_oid
        || after.index_stage_fingerprint != before.index_stage_fingerprint
        || after.protected != before.protected
    {
        return Err(Error::new(
            "SOURCE_CHANGED",
            "verify",
            "目标工作树 HEAD、Index 或暂存区在应用期间发生变化",
        )
        .at(wt_path));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn execute_tracked_external_apply(
    engine: &Engine,
    mgmt: &Initialization,
    project_key: &str,
    op_id: &str,
    wt_path: &Path,
    wt_id: &Id,
    source_kind: &str,
    source_path: Option<PathBuf>,
    snapshot_id: Option<String>,
    staging_prefix: &str,
    target_protection: &TargetGitProtection,
    src_tree: &Path,
    candidates: &[String],
    conflict: Conflict<'_>,
    opts: &ExternalApplyOptions,
    counts: &mut Counts,
    skip_reasons: &mut Vec<ReasonCount>,
    warnings: &mut Vec<String>,
    verify_after: impl FnOnce(&CancelToken) -> Result<()>,
) -> Result<Vec<String>> {
    if opts.dry_run || candidates.is_empty() {
        let mut tracker = TransferOwnershipTracker::new(
            Some(&target_protection.protected),
            staging_prefix.to_owned(),
        );
        return transfer_rel_entries_with_tracking(
            engine,
            src_tree,
            wt_path,
            candidates,
            conflict,
            opts.hardlink_policy,
            opts.allow_copy,
            opts.dry_run,
            &opts.cancel,
            counts,
            skip_reasons,
            warnings,
            Some(&mut tracker),
        );
    }

    let intents_chain = mkdir(&mgmt.root.join(APPLY_INTENTS_DIR), false)?;
    let now = now_ms();
    let mut intent_rec = ApplyIntentRecord {
        version: APPLY_INTENT_VERSION,
        operation_id: op_id.to_owned(),
        project: project_key.to_owned(),
        target: wt_path.to_path_buf(),
        target_id: wt_id.clone(),
        source_kind: source_kind.to_owned(),
        source: source_path,
        snapshot: snapshot_id,
        staging_prefix: staging_prefix.to_owned(),
        state: ApplyIntentState::Applying,
        target_head: target_protection.head_oid.clone(),
        created_at_ms: now,
        updated_at_ms: now,
        existing_dirs: Vec::new(),
        created_dirs: Vec::new(),
        created_files: Vec::new(),
        planned_files: Vec::new(),
        last_error: None,
    };
    save_apply_intent(intents_chain.last(), &intent_rec, false)?;
    crate::maybe_fail("apply.after_intent", Some(wt_path))?;

    let intents_dir_ref = intents_chain.last();
    let mut on_dirs_prepared =
        |existing: &[(String, Id)], created: &[(String, Id)], planned: &[String]| -> Result<()> {
            intent_rec.existing_dirs = existing
                .iter()
                .map(|(p, i)| ApplyIntentEntry {
                    rel_path: p.clone(),
                    id: i.clone(),
                })
                .collect();
            intent_rec.created_dirs = created
                .iter()
                .map(|(p, i)| ApplyIntentEntry {
                    rel_path: p.clone(),
                    id: i.clone(),
                })
                .collect();
            intent_rec.planned_files = planned.to_vec();
            intent_rec.updated_at_ms = now_ms();
            save_apply_intent(intents_dir_ref, &intent_rec, true)
        };

    let mut tracker = TransferOwnershipTracker::new(
        Some(&target_protection.protected),
        staging_prefix.to_owned(),
    );
    tracker.on_dirs_prepared = Some(&mut on_dirs_prepared);

    let transfer_res = transfer_rel_entries_with_tracking(
        engine,
        src_tree,
        wt_path,
        candidates,
        conflict,
        opts.hardlink_policy,
        opts.allow_copy,
        false,
        &opts.cancel,
        counts,
        skip_reasons,
        warnings,
        Some(&mut tracker),
    );

    let created_files = tracker.take_created_files();
    drop(tracker);
    intent_rec.created_files = created_files
        .into_iter()
        .map(|(p, i)| ApplyIntentEntry { rel_path: p, id: i })
        .collect();

    let final_res = match transfer_res {
        Ok(applied) => match verify_after(&opts.cancel) {
            Ok(()) => {
                crate::maybe_fail("apply.before_cleanup_intent", Some(wt_path))?;
                Ok(applied)
            }
            Err(e) => Err(e),
        },
        Err(e) => Err(e),
    };

    match final_res {
        Ok(applied) => {
            delete_apply_intent(intents_chain.last(), op_id)?;
            Ok(applied)
        }
        Err(mut e) => {
            // 模拟进程硬崩溃：持久化截至崩溃时刻的所有权记录并直接返回，由 `workspace recover` 接管恢复。
            if e.code == "INJECTED_CRASH" {
                intent_rec.updated_at_ms = now_ms();
                let _ = save_apply_intent(intents_chain.last(), &intent_rec, true);
                return Err(e);
            }

            intent_rec.state = if e.code == "CANCELLED" {
                ApplyIntentState::Cancelled
            } else {
                ApplyIntentState::Failed
            };
            intent_rec.last_error = Some(RecordError::from(&e));
            intent_rec.updated_at_ms = now_ms();
            let _ = save_apply_intent(intents_chain.last(), &intent_rec, true);

            // 使用独立未取消的令牌执行原地安全回滚（清理仅确认属于本次操作的内容）。
            let rollback_cancel = CancelToken::default();
            match rollback_apply_intent(&intent_rec, false, &rollback_cancel) {
                Ok(summary) => {
                    let _ = delete_apply_intent(intents_chain.last(), op_id);
                    if summary.files_removed > 0
                        || summary.dirs_removed > 0
                        || summary.staging_removed > 0
                    {
                        e.message.push_str(&format!(
                            "（已安全回滚本次写入：文件 {} 个、目录 {} 个、staging {} 个）",
                            summary.files_removed, summary.dirs_removed, summary.staging_removed
                        ));
                    }
                }
                Err(rb_err) => {
                    e.message.push_str(&format!(
                        "（自动回滚未完成：{}；已保留 apply-intent 记录供 workspace recover 恢复）",
                        rb_err.message
                    ));
                }
            }
            Err(e)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::lifecycle::{RecoverOptions, recover_in_root};
    use std::fs;
    use std::process::Command;

    fn test_git(p: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .current_dir(p)
            .env_clear()
            .envs(
                std::env::vars_os()
                    .filter(|(k, _)| !k.to_string_lossy().to_ascii_uppercase().starts_with("GIT_")),
            )
            .env("GIT_CONFIG_GLOBAL", "NUL")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args([
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@localhost",
                "-c",
                "core.hooksPath=NUL",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    fn create_junction(link: &Path, target: &Path) {
        let out = Command::new("cmd")
            .args([
                "/C",
                "mklink",
                "/J",
                link.to_str().unwrap(),
                target.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert!(out.status.success());
    }

    struct ApplyFixture {
        _tmp: tempfile::TempDir,
        main: PathBuf,
        ext_wt: PathBuf,
        mgmt: Initialization,
    }

    impl ApplyFixture {
        fn new() -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let base = local(tmp.path()).unwrap();
            let main = base.join("main");
            let ext_wt = base.join("ext-wt");
            let mgmt_root = base.join(".yug-root");
            fs::create_dir_all(&main).unwrap();
            fs::create_dir_all(&mgmt_root).unwrap();

            test_git(&main, &["init", "-b", "main"]);
            fs::create_dir_all(main.join("src")).unwrap();
            fs::write(main.join(".gitignore"), "out/\ncache/\n").unwrap();
            fs::write(main.join("src/main.rs"), "fn main() {}\n").unwrap();
            test_git(&main, &["add", "."]);
            test_git(&main, &["commit", "-m", "init"]);
            test_git(
                &main,
                &[
                    "worktree",
                    "add",
                    "-b",
                    "ext/work",
                    "--",
                    ext_wt.to_str().unwrap(),
                    "HEAD",
                ],
            );

            let volume = capabilities(Chain::open(&mgmt_root).unwrap().last())
                .unwrap()
                .volume;
            let mgmt = Initialization {
                volume,
                root: mgmt_root,
                needs_init: false,
                initialized: true,
            };
            Self {
                _tmp: tmp,
                main,
                ext_wt,
                mgmt,
            }
        }

        fn apply(&self, opts: &ExternalApplyOptions) -> Result<ExternalApplyReport> {
            let mgmt = self.mgmt.clone();
            apply_state_to_worktree_with_layout(&Engine::new(), opts, move |_| Ok(mgmt))
        }
    }

    #[test]
    fn existing_directory_merges_missing_files_while_protecting_head_index_staged_and_user_files() {
        let fx = ApplyFixture::new();

        // 来源工作树：已有目录 out/ 下包含已有同名文件、缺失文件、深层子目录缺失文件、以及敏感文件；
        // 且 src/ 下包含跟踪文件与未跟踪新文件。
        fs::create_dir_all(fx.main.join("out/sub")).unwrap();
        fs::write(fx.main.join("out/existing.bin"), b"from-source").unwrap();
        fs::write(fx.main.join("out/missing.bin"), b"inherited-missing").unwrap();
        fs::write(fx.main.join("out/sub/deep.bin"), b"inherited-deep").unwrap();
        fs::write(fx.main.join("out/.env.local"), b"SECRET").unwrap();
        fs::write(fx.main.join("src/extra_untracked.rs"), b"// extra").unwrap();
        fs::write(fx.main.join("staged_target.txt"), b"from-source-staged").unwrap();

        // 目标工作树：out/ 已存在且含用户数据；staged_target.txt 已在目标暂存；src/main.rs 已在 HEAD 跟踪。
        fs::create_dir_all(fx.ext_wt.join("out")).unwrap();
        fs::write(fx.ext_wt.join("out/existing.bin"), b"user-kept-bytes").unwrap();
        fs::write(fx.ext_wt.join("out/user_only.txt"), b"user-only").unwrap();
        fs::write(fx.ext_wt.join("staged_target.txt"), b"user-staged").unwrap();
        test_git(&fx.ext_wt, &["add", "staged_target.txt"]);
        // 删除磁盘上的暂存文件，确保目标 Index 中的暂存路径仍受保护而不被覆盖。
        fs::remove_file(fx.ext_wt.join("staged_target.txt")).unwrap();

        let rep = fx
            .apply(&ExternalApplyOptions {
                worktree: fx.ext_wt.clone(),
                source: Some(fx.main.clone()),
                include_untracked: true,
                inherit_ignored: InheritIgnoredPolicy::SafeDefault,
                allow_copy: true,
                ..Default::default()
            })
            .unwrap();

        // 目标已有目录 out/ 未被整个跳过：缺失文件均安全继承
        assert_eq!(
            fs::read(fx.ext_wt.join("out/missing.bin")).unwrap(),
            b"inherited-missing"
        );
        assert_eq!(
            fs::read(fx.ext_wt.join("out/sub/deep.bin")).unwrap(),
            b"inherited-deep"
        );
        assert_eq!(
            fs::read(fx.ext_wt.join("src/extra_untracked.rs")).unwrap(),
            b"// extra"
        );

        // 用户已有数据、敏感文件过滤、HEAD 与已暂存路径均受到严格保护
        assert_eq!(
            fs::read(fx.ext_wt.join("out/existing.bin")).unwrap(),
            b"user-kept-bytes"
        );
        assert_eq!(
            fs::read(fx.ext_wt.join("out/user_only.txt")).unwrap(),
            b"user-only"
        );
        assert!(!fx.ext_wt.join("out/.env.local").exists());
        assert!(!fx.ext_wt.join("staged_target.txt").exists());
        assert_eq!(
            fs::read_to_string(fx.ext_wt.join("src/main.rs")).unwrap(),
            "fn main() {}\n"
        );
        assert!(rep.applied_entries.iter().any(|p| p == "out/missing.bin"));
        assert!(rep.applied_entries.iter().any(|p| p == "out/sub/deep.bin"));

        // 成功后 apply-intents 目录应无残留记录
        let intents_dir = fx.mgmt.root.join(APPLY_INTENTS_DIR);
        if intents_dir.exists() {
            assert_eq!(fs::read_dir(&intents_dir).unwrap().count(), 0);
        }
    }

    #[test]
    fn external_apply_rejects_reparse_redirection_and_directory_replacement() {
        let fx = ApplyFixture::new();
        let outside = fx._tmp.path().join("outside-secret");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("keep.txt"), b"do-not-touch").unwrap();

        // 场景 1：目标已有目录实际是指向外部的 Junction -> 拒绝路径重定向
        fs::create_dir_all(fx.main.join("out")).unwrap();
        fs::write(fx.main.join("out/a.bin"), b"payload").unwrap();
        create_junction(&fx.ext_wt.join("out"), &outside);

        let err = fx
            .apply(&ExternalApplyOptions {
                worktree: fx.ext_wt.clone(),
                source: Some(fx.main.clone()),
                inherit_ignored: InheritIgnoredPolicy::SafeDefault,
                allow_copy: true,
                ..Default::default()
            })
            .unwrap_err();
        assert_eq!(err.code, "PATH_UNSAFE");
        assert!(!outside.join("a.bin").exists());
        fs::remove_dir(fx.ext_wt.join("out")).unwrap();

        // 场景 2：目录替换 TOCTOU —— 扫描锁定目录 Id 后、传输前目录被删除并替换为新目录
        fs::create_dir_all(fx.ext_wt.join("out")).unwrap();
        let ext_out = fx.ext_wt.join("out");
        let _hook = fault::with_hook("batch.before_transfer", move |_| {
            fs::remove_dir_all(&ext_out).unwrap();
            fs::create_dir_all(&ext_out).unwrap();
            fs::write(ext_out.join("replaced_sentinel.txt"), b"new-owner").unwrap();
            None
        });
        let err2 = fx
            .apply(&ExternalApplyOptions {
                worktree: fx.ext_wt.clone(),
                source: Some(fx.main.clone()),
                inherit_ignored: InheritIgnoredPolicy::SafeDefault,
                allow_copy: true,
                ..Default::default()
            })
            .unwrap_err();
        assert_eq!(err2.code, "PATH_UNSAFE");
        assert!(!fx.ext_wt.join("out/a.bin").exists());
        assert_eq!(
            fs::read(fx.ext_wt.join("out/replaced_sentinel.txt")).unwrap(),
            b"new-owner"
        );
    }

    #[test]
    fn partial_failure_and_concurrent_file_creation_rollback_only_owned_artifacts() {
        let fx = ApplyFixture::new();
        fs::create_dir_all(fx.main.join("out/newdir")).unwrap();
        fs::write(fx.main.join("out/a_first.bin"), b"first").unwrap();
        fs::write(fx.main.join("out/newdir/b_second.bin"), b"second").unwrap();

        // 目标已有 out/ 与用户文件
        fs::create_dir_all(fx.ext_wt.join("out")).unwrap();
        fs::write(fx.ext_wt.join("out/user.txt"), b"keep-user").unwrap();

        // 第 2 个文件在 publish 前被外部并发创建 -> 拒绝覆盖并发文件，同时回滚第 1 个已发布文件与新建的 newdir，但保留已有 out/ 与 user.txt！
        let race_target = fx.ext_wt.join("out/newdir/b_second.bin");
        let _hook = fault::with_hook("batch.before_file_publish", move |ctx| {
            if ctx.visit_index == 2 {
                fs::write(&race_target, b"concurrent-user-file").unwrap();
            }
            None
        });

        let err = fx
            .apply(&ExternalApplyOptions {
                worktree: fx.ext_wt.clone(),
                source: Some(fx.main.clone()),
                inherit_ignored: InheritIgnoredPolicy::SafeDefault,
                allow_copy: true,
                ..Default::default()
            })
            .unwrap_err();
        assert_eq!(err.code, "TARGET_EXISTS");

        // 并发创建的文件完好无损
        assert_eq!(
            fs::read(fx.ext_wt.join("out/newdir/b_second.bin")).unwrap(),
            b"concurrent-user-file"
        );
        // 本次已发布的第 1 个文件已被精确回滚删除
        assert!(!fx.ext_wt.join("out/a_first.bin").exists());
        // 原本已存在的目录 out/ 与 user.txt 毫发无损，且非空新建目录 newdir 因含并发文件未被误删
        assert_eq!(
            fs::read(fx.ext_wt.join("out/user.txt")).unwrap(),
            b"keep-user"
        );
        assert!(fx.ext_wt.join("out/newdir").exists());
    }

    #[test]
    fn crash_leaves_intent_and_staging_which_workspace_recover_cleans_selectively() {
        let fx = ApplyFixture::new();
        fs::create_dir_all(fx.main.join("out/created_sub")).unwrap();
        fs::write(fx.main.join("out/a_ok.bin"), b"a-owned").unwrap();
        fs::write(fx.main.join("out/created_sub/b_ok.bin"), b"b-owned").unwrap();
        fs::write(fx.main.join("out/created_sub/c_crash.bin"), b"c-crash").unwrap();

        // 目标已有 out/ 与用户文件
        fs::create_dir_all(fx.ext_wt.join("out")).unwrap();
        fs::write(fx.ext_wt.join("out/user_preexisting.txt"), b"preexisting").unwrap();

        // 第 3 个文件写入 staging 后、publish 前模拟进程硬崩溃 -> 留下 2 个已发布文件 + 1 个 staging 残留 + apply-intent 记录
        let _crash = fault::after(
            "batch.before_file_publish",
            2,
            fault::FaultKind::SimulatedCrash,
        );
        let err = fx
            .apply(&ExternalApplyOptions {
                worktree: fx.ext_wt.clone(),
                source: Some(fx.main.clone()),
                inherit_ignored: InheritIgnoredPolicy::SafeDefault,
                allow_copy: true,
                ..Default::default()
            })
            .unwrap_err();
        assert_eq!(err.code, "INJECTED_CRASH");
        drop(_crash);

        // 验证崩溃后现场：apply-intents 留存，前 2 个文件已落盘，第 3 个留下 staging 临时文件
        let intents_dir = fx.mgmt.root.join(APPLY_INTENTS_DIR);
        assert_eq!(fs::read_dir(&intents_dir).unwrap().count(), 1);
        assert!(fx.ext_wt.join("out/a_ok.bin").exists());
        assert!(fx.ext_wt.join("out/created_sub/b_ok.bin").exists());
        assert!(!fx.ext_wt.join("out/created_sub/c_crash.bin").exists());
        let has_staging = fs::read_dir(fx.ext_wt.join("out/created_sub"))
            .unwrap()
            .filter_map(|e| e.ok())
            .any(|e| e.file_name().to_string_lossy().starts_with(".yugfs-b-"));
        assert!(has_staging, "expected leftover staging file after crash");

        // 模拟用户在崩溃后把 a_ok.bin 删除并重新写入了新文件（新文件身份 Id 已变化！），验证 recover 绝不误删！
        fs::remove_file(fx.ext_wt.join("out/a_ok.bin")).unwrap();
        fs::write(fx.ext_wt.join("out/a_ok.bin"), b"user-replaced-content").unwrap();

        // 先 dry-run 预览不修改磁盘
        let dry = recover_in_root(
            &fx.mgmt.root,
            &fx.mgmt.volume,
            None,
            Some(fx.mgmt.clone()),
            &RecoverOptions {
                dry_run: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(dry.recovered, 1);
        assert!(fx.ext_wt.join("out/created_sub/b_ok.bin").exists());

        // 正式 recover：清理 staging、清理身份匹配的 b_ok.bin 与空新建目录 created_sub，保留用户替换的 a_ok.bin 和已有 out/user_preexisting.txt！
        let run = recover_in_root(
            &fx.mgmt.root,
            &fx.mgmt.volume,
            None,
            Some(fx.mgmt.clone()),
            &RecoverOptions::default(),
        )
        .unwrap();
        assert_eq!(run.recovered, 1);
        assert_eq!(run.failed, 0);
        assert_eq!(fs::read_dir(&intents_dir).unwrap().count(), 0);

        assert!(!fx.ext_wt.join("out/created_sub/b_ok.bin").exists());
        assert!(!fx.ext_wt.join("out/created_sub").exists());
        assert_eq!(
            fs::read(fx.ext_wt.join("out/a_ok.bin")).unwrap(),
            b"user-replaced-content"
        );
        assert_eq!(
            fs::read(fx.ext_wt.join("out/user_preexisting.txt")).unwrap(),
            b"preexisting"
        );
    }

    #[test]
    fn cancel_during_apply_rolls_back_published_files_and_cleans_intent() {
        let fx = ApplyFixture::new();
        fs::create_dir_all(fx.main.join("out/sub")).unwrap();
        fs::write(fx.main.join("out/sub/f1.bin"), b"1").unwrap();
        fs::write(fx.main.join("out/sub/f2.bin"), b"2").unwrap();

        let token = CancelToken::default();
        let cancel_handle = token.clone();
        let _hook = fault::with_hook("batch.after_file_publish", move |ctx| {
            if ctx.visit_index == 1 {
                cancel_handle.cancel();
            }
            None
        });

        let err = fx
            .apply(&ExternalApplyOptions {
                worktree: fx.ext_wt.clone(),
                source: Some(fx.main.clone()),
                inherit_ignored: InheritIgnoredPolicy::SafeDefault,
                allow_copy: true,
                cancel: token,
                ..Default::default()
            })
            .unwrap_err();
        assert_eq!(err.code, "CANCELLED");
        assert!(!fx.ext_wt.join("out/sub/f1.bin").exists());
        assert!(!fx.ext_wt.join("out/sub/f2.bin").exists());
        assert!(!fx.ext_wt.join("out").exists());
        let intents_dir = fx.mgmt.root.join(APPLY_INTENTS_DIR);
        if intents_dir.exists() {
            assert_eq!(fs::read_dir(&intents_dir).unwrap().count(), 0);
        }
    }

    #[test]
    fn snapshot_external_apply_merges_existing_dirs_and_rejects_conflicted_target() {
        use crate::workspace::snapshot::{
            SnapshotCaptureScope, SnapshotCreateOptions, create_snapshot_with_layout,
        };

        let fx = ApplyFixture::new();
        // 在来源仓库创建已有目录与跟踪目录内的新增非跟踪文件，并捕获 Snapshot
        fs::create_dir_all(fx.main.join("out/nested")).unwrap();
        fs::write(fx.main.join("out/existing.bin"), b"snap-existing").unwrap();
        fs::write(fx.main.join("out/nested/from_snap.bin"), b"snap-nested").unwrap();
        fs::write(fx.main.join("src/snap_extra.rs"), b"// from snap").unwrap();

        let snap = create_snapshot_with_layout(
            &Engine::new(),
            &SnapshotCreateOptions {
                source: fx.main.clone(),
                name: Some("ext-apply-snap".into()),
                scope: SnapshotCaptureScope::SafeDefault,
                source_stable: true,
                allow_copy: true,
                ..Default::default()
            },
            fx.mgmt.clone(),
            false,
        )
        .unwrap();

        // 目标工作树已存在 out/ 与 out/existing.bin，同时 src/main.rs 被 Git 跟踪
        fs::create_dir_all(fx.ext_wt.join("out")).unwrap();
        fs::write(fx.ext_wt.join("out/existing.bin"), b"target-user-data").unwrap();

        let rep = fx
            .apply(&ExternalApplyOptions {
                worktree: fx.ext_wt.clone(),
                snapshot: Some(snap.manifest.snapshot_id.clone()),
                allow_copy: true,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(rep.source_kind, "snapshot");
        assert_eq!(
            fs::read(fx.ext_wt.join("out/existing.bin")).unwrap(),
            b"target-user-data"
        );
        assert_eq!(
            fs::read(fx.ext_wt.join("out/nested/from_snap.bin")).unwrap(),
            b"snap-nested"
        );
        assert_eq!(
            fs::read(fx.ext_wt.join("src/snap_extra.rs")).unwrap(),
            b"// from snap"
        );
        assert_eq!(
            fs::read_to_string(fx.ext_wt.join("src/main.rs")).unwrap(),
            "fn main() {}\n"
        );

        // 构造目标工作树合并冲突 -> 必须明确拒绝（CONFLICTED_INDEX）
        test_git(&fx.main, &["checkout", "-b", "side-conflict"]);
        fs::write(fx.main.join("src/main.rs"), "fn main() { /* side */ }\n").unwrap();
        test_git(&fx.main, &["commit", "-am", "side"]);
        fs::write(fx.ext_wt.join("src/main.rs"), "fn main() { /* ext */ }\n").unwrap();
        test_git(&fx.ext_wt, &["commit", "-am", "ext"]);
        let merge_out = Command::new("git")
            .current_dir(&fx.ext_wt)
            .env_clear()
            .envs(
                std::env::vars_os()
                    .filter(|(k, _)| !k.to_string_lossy().to_ascii_uppercase().starts_with("GIT_")),
            )
            .env("GIT_CONFIG_GLOBAL", "NUL")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args([
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@localhost",
                "-c",
                "core.hooksPath=NUL",
                "merge",
                "side-conflict",
            ])
            .output()
            .unwrap();
        assert!(!merge_out.status.success());

        let err = fx
            .apply(&ExternalApplyOptions {
                worktree: fx.ext_wt.clone(),
                snapshot: Some(snap.manifest.snapshot_id),
                allow_copy: true,
                ..Default::default()
            })
            .unwrap_err();
        assert_eq!(err.code, "CONFLICTED_INDEX");
    }
}
