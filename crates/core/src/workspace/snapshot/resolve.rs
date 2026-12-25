use super::{
    MaterializeReport, ResolvedSnapshot, SnapshotRestoreOptions, SnapshotRestoreResult,
    SnapshotStatus,
    create::SNAPSHOT_TREE_SUBDIR,
    inspect::{inspect_snapshot, load_all_snapshots, select_snapshot},
    integrity::ensure_snapshot_integrity,
    record::{
        SNAPSHOT_RECORDS_DIR, read_snapshot_manifest, snapshot_record_file, validate_snapshot_path,
    },
};
use crate::{
    CancelToken, CloneMode, Counts, Engine, Error, HardlinkPolicy, Result, operation_id,
    storage::platform::{
        Chain, Id, capabilities, id, local, name, names, publish, remove_tree_verified,
        reopen_owned, restore_readonly_flags,
    },
    unsafe_path,
    workspace::{
        Initialization, digest, git,
        immutable::{
            ImmutableLock,
            integrity::{VerifyMode, clear_tree_readonly},
        },
        initialize, is_not_found,
        lifecycle::resolve_scope,
        mkdir, parent, same,
    },
};
use std::{collections::BTreeSet, path::Path, time::Instant};

/// 定位指定 Snapshot，获取跨进程共享读锁并执行完整性校验（默认全量 SHA-256）。
/// 返回的 `ResolvedSnapshot` 持续持有共享读锁直至调用方完成派生并释放。
pub(in crate::workspace) fn resolve_and_lock_snapshot(
    mgmt: &Initialization,
    project: Option<&str>,
    target: &str,
    verify_mode: VerifyMode,
    cancel: &CancelToken,
) -> Result<ResolvedSnapshot> {
    cancel.check()?;
    let root = &mgmt.root;
    let volume = mgmt.volume.as_str();
    let (loaded, errors) = load_all_snapshots(root, volume, project, cancel)?;

    let records_path = root.join(SNAPSHOT_RECORDS_DIR);
    let records_dir = match Chain::open(&records_path) {
        Ok(c) => {
            if capabilities(c.last())?.volume != volume {
                return Err(
                    Error::new("VOLUME_MISMATCH", "probe", "Snapshot 记录目录跨卷")
                        .at(&records_path),
                );
            }
            c
        }
        Err(e) if is_not_found(&e) => {
            return Err(
                Error::new("SNAPSHOT_NOT_FOUND", "locate", "未找到匹配的 Snapshot").at(target),
            );
        }
        Err(e) => return Err(e),
    };

    let found = select_snapshot(&loaded, &errors, target)?;
    let Some(read_lock) = ImmutableLock::try_shared(records_dir.last(), &found.raw.snapshot_id)?
    else {
        return Err(
            Error::new("SNAPSHOT_IN_USE", "plan", "指定 Snapshot 正在被创建或清理")
                .at(&found.info.path),
        );
    };

    let fname = snapshot_record_file(&found.raw.snapshot_id)?;
    let fresh_rec = match read_snapshot_manifest(records_dir.last(), &fname) {
        Ok(r) => r,
        Err(e) if is_not_found(&e) => {
            return Err(
                Error::new("SNAPSHOT_NOT_FOUND", "locate", "指定 Snapshot 已被移除").at(target),
            );
        }
        Err(e) => return Err(e),
    };

    if let Some(proj) = project
        && fresh_rec.project != proj
    {
        return Err(unsafe_path("指定 Snapshot 不属于当前项目").at(&fresh_rec.path));
    }
    validate_snapshot_path(&fresh_rec.path, root, &fresh_rec.project)?;

    let fresh_info = inspect_snapshot(&fresh_rec, volume, None);
    if fresh_info.status != SnapshotStatus::Ready {
        return Err(Error::new(
            "SNAPSHOT_NOT_READY",
            "plan",
            "指定 Snapshot 状态不可用，请检查 snapshot info 或重新创建",
        )
        .at(&fresh_info.path));
    }

    let stamp = crate::workspace::derive::tree_stamp(&fresh_rec.path, cancel)?;
    let integrity = ensure_snapshot_integrity(&fresh_rec, volume, verify_mode, cancel)?;
    let warnings = integrity.warnings.clone();
    Ok(ResolvedSnapshot {
        stamp,
        manifest: fresh_rec,
        integrity,
        warnings,
        _read_lock: read_lock,
    })
}

impl ResolvedSnapshot {
    pub(in crate::workspace) fn check_unchanged(&self, cancel: &CancelToken) -> Result<()> {
        if self.stamp != crate::workspace::derive::tree_stamp(&self.manifest.path, cancel)? {
            return Err(Error::new(
                "SOURCE_CHANGED",
                "verify",
                "Snapshot 在完整性校验或派生期间发生变化",
            )
            .at(&self.manifest.path));
        }
        Ok(())
    }
}
/// 将已持共享读锁且校验通过的 Snapshot 内容物化到目标目录 `dst`（不覆盖已有 `.git`）。
///
/// 采用整树同卷暂存克隆 + 句柄原子移入（`publish`）：
/// - 整棵 `tree/` 作为单个闭合树克隆，完整保留跨顶层目录及顶层与子目录间的闭合硬链接与内部 Junction；
/// - 严禁在 `allow_copy == false` 时对非 ReFS 大文件静默物理复制；
/// - 发布前在暂存区清除快照保护性只读位，并精确恢复 Snapshot 中记录的原始只读文件属性。
pub(in crate::workspace) fn materialize_to_dir(
    engine: &Engine,
    resolved: &ResolvedSnapshot,
    dst: &Path,
    dst_id: &Id,
    allow_copy: bool,
    cancel: &CancelToken,
) -> Result<MaterializeReport> {
    cancel.check()?;
    let started = Instant::now();
    let dst_chain = Chain::open(dst)?;
    if !dst_chain.last().metadata()?.is_dir() || id(dst_chain.last())? != *dst_id {
        return Err(unsafe_path("目标工作空间目录身份不符，拒绝物化 Snapshot").at(dst));
    }
    let dst_vol = capabilities(dst_chain.last())?.volume;
    let tree_src = resolved.manifest.path.join(SNAPSHOT_TREE_SUBDIR);
    let tree_chain = same(&tree_src, &dst_vol)?;
    if !tree_chain.ids.contains(&resolved.manifest.id) {
        return Err(unsafe_path("Snapshot 数据目录身份逃逸").at(&tree_src));
    }

    let src_entries = names(tree_chain.last(), cancel)?;
    let has_non_git = src_entries.iter().any(|e| !e.eq_ignore_ascii_case(".git"));
    if !has_non_git && resolved.manifest.file_count == 0 && resolved.manifest.dir_count == 0 {
        resolved.check_unchanged(cancel)?;
        return Ok(MaterializeReport {
            counts: Counts::default(),
            transfer_ms: started.elapsed().as_millis() as u64,
            warnings: vec![],
        });
    }

    let allow_junctions = !resolved
        .manifest
        .file_semantics
        .internal_junctions
        .is_empty();
    let requested_mode = if allow_copy {
        CloneMode::Auto
    } else {
        CloneMode::Clone
    };

    // 在 dst 同卷父目录下创建符合恢复命名规范的临时暂存目录，对整棵 tree/ 执行单次闭合树克隆。
    let stage_parent = parent(dst)?;
    let stage_parent_chain = same(stage_parent, &dst_vol)?;
    let stage_name = format!(".yugfs-{}", operation_id());
    let stage_path = stage_parent.join(&stage_name);

    let mut req = engine
        .clone_path(&tree_src, &stage_path)
        .mode(requested_mode)
        .cancel_token(cancel.clone())
        .hardlink_policy(HardlinkPolicy::PreserveInternal)
        .allow_small_file_copy();
    if allow_junctions {
        req = req.internal_junctions(tree_src.clone(), dst.to_path_buf());
    }
    let report = req.run()?;
    let stage_chain = same(&stage_path, &dst_vol)?;
    let stage_id = id(stage_chain.last())?;

    // 将暂存树顶层非 `.git` 条目同卷原子移入 `dst`（O(1) 元数据重命名，不破坏跨目录硬链接）。
    let move_res = (|| -> Result<()> {
        resolved.check_unchanged(cancel)?;
        let staged = crate::storage::platform::hash_tree_at_prefix(
            stage_chain.last(),
            &stage_id,
            Some(&crate::storage::platform::final_path(dst_chain.last())?),
            allow_junctions,
            true,
            cancel,
            SNAPSHOT_TREE_SUBDIR,
        )?;
        if staged.digest != resolved.manifest.integrity.tree_digest
            || staged.file_count != resolved.manifest.file_count
        {
            return Err(Error::new(
                "SOURCE_CHANGED",
                "verify",
                "暂存树内容与 Snapshot 清单不一致，拒绝发布",
            ));
        }
        // 1. 清除从只读 Snapshot 克隆/复制带来的保护性只读位。
        clear_tree_readonly(stage_chain.last(), &stage_id, cancel)?;

        // 2. 精确恢复原始只读文件的只读属性（区分原始只读与 Snapshot 保护只读）。
        let orig_ro: BTreeSet<String> = resolved
            .manifest
            .file_semantics
            .original_readonly_paths
            .iter()
            .cloned()
            .collect();
        if !orig_ro.is_empty() {
            restore_readonly_flags(stage_chain.last(), &stage_id, &orig_ro, cancel)?;
        }

        let mut staged_entries = names(stage_chain.last(), cancel)?;
        staged_entries.sort();
        for entry in staged_entries {
            cancel.check()?;
            if entry.eq_ignore_ascii_case(".git") {
                continue;
            }
            let handle = reopen_owned(stage_chain.last(), &entry)?;
            publish(&handle, dst_chain.last(), &entry)?;
        }
        Ok(())
    })();

    // 无论移入成功与否，均尽力安全清理临时暂存目录。
    drop(stage_chain);
    let cleanup_res = remove_tree_verified(
        stage_parent_chain.last(),
        &stage_name,
        &stage_id,
        &CancelToken::default(),
    );
    if let Err(mut e) = move_res {
        if let Err(ce) = cleanup_res {
            e.message
                .push_str(&format!("；临时暂存目录清理失败：{}", ce.message));
        }
        return Err(e);
    }
    cleanup_res?;

    Ok(MaterializeReport {
        counts: report.actual,
        transfer_ms: started.elapsed().as_millis() as u64,
        warnings: report.plan.warnings,
    })
}

/// 将 Snapshot 恢复到全新目录/工作空间（默认不覆盖现有目录）。
pub fn restore_snapshot(
    engine: &Engine,
    opts: &SnapshotRestoreOptions,
) -> Result<SnapshotRestoreResult> {
    if opts.dry_run {
        return restore_snapshot_inner(engine, opts);
    }
    let collector = crate::stats::OperationCollector::start("snapshot.restore");
    let res = restore_snapshot_inner(engine, opts);
    collector.finish_result(&res, |c, rep| {
        if let Ok(key) = super::super::resolve_project_key(&opts.repo) {
            c.set_project_key(key);
        }
        if let Some(ws_id) = &rep.workspace_id {
            c.set_workspace_id(ws_id);
        }
        c.set_sample_volume_path(&rep.target_path, false);
        c.set_counts(&rep.counts, None);
    });
    res
}

fn restore_snapshot_inner(
    engine: &Engine,
    opts: &SnapshotRestoreOptions,
) -> Result<SnapshotRestoreResult> {
    opts.cancel.check()?;
    let scope = resolve_scope(&opts.repo, opts.all)?;
    let mgmt = scope.management.ok_or_else(|| {
        Error::new(
            "SNAPSHOT_NOT_FOUND",
            "locate",
            "当前卷尚未初始化工作空间管理根",
        )
    })?;
    restore_snapshot_with_layout(engine, opts, mgmt, scope.project_filter.as_deref(), true)
}

pub(super) fn restore_snapshot_with_layout(
    engine: &Engine,
    opts: &SnapshotRestoreOptions,
    mut mgmt: Initialization,
    project_filter: Option<&str>,
    require_managed_init: bool,
) -> Result<SnapshotRestoreResult> {
    opts.cancel.check()?;
    let resolved = resolve_and_lock_snapshot(
        &mgmt,
        project_filter,
        &opts.target,
        opts.verify_mode,
        &opts.cancel,
    )?;

    let uid = operation_id();
    let short = &digest(&uid)[..8];
    let restore_name = opts
        .name
        .clone()
        .unwrap_or_else(|| format!("{}-restored-{short}", resolved.manifest.name));
    name(&restore_name)?;

    let target_path = if let Some(custom) = &opts.path {
        local(custom)?
    } else {
        mgmt.root
            .join("restored")
            .join(&resolved.manifest.project)
            .join(&restore_name)
    };

    if target_path.exists() {
        return Err(Error::new(
            "ALREADY_EXISTS",
            "preflight",
            "恢复目标目录已存在，Snapshot restore 默认不覆盖现有用户文件",
        )
        .at(&target_path));
    }

    if !opts.allow_copy && !capabilities(Chain::open(&resolved.manifest.path)?.last())?.can_clone()
    {
        return Err(Error::new(
            "CLONE_UNSUPPORTED",
            "plan",
            "恢复需要支持块克隆的卷或显式允许复制",
        ));
    }
    if opts.dry_run {
        return Ok(SnapshotRestoreResult {
            snapshot_id: resolved.manifest.snapshot_id.clone(),
            snapshot_name: resolved.manifest.name.clone(),
            target_path,
            workspace_id: None,
            is_git_repo: resolved.manifest.is_git_repo,
            counts: resolved.manifest.storage_stats.clone(),
            verify_ms: resolved.integrity.verify_ms,
            dry_run: true,
            warnings: resolved.warnings.clone(),
        });
    }

    if require_managed_init {
        let _root = initialize(&mut mgmt)?;
    }
    let mut warnings = resolved.warnings.clone();

    // 确保父目录存在。
    if let Ok(p) = parent(&target_path) {
        if let Ok(pp) = parent(p) {
            let _ = mkdir(pp, false);
        }
        let _ = mkdir(p, false)?;
    }

    // 若来源为 Git 仓且主仓与保活提交存在，通过 `git worktree add --no-checkout --detach`
    // 创建合法的独立 Git Worktree，再物化快照文件与原始只读属性；物化失败时保留现场，避免误删并发新增数据。
    let mut created_git_worktree_main: Option<&Path> = None;
    let dst_chain = if resolved.manifest.is_git_repo {
        if let (Some(main_repo), Some(commit)) = (
            resolved.manifest.main_repo.as_ref(),
            resolved.manifest.source_commit.as_deref(),
        ) {
            let target_str = target_path
                .to_str()
                .ok_or_else(|| unsafe_path("恢复目标路径编码无效").at(&target_path))?;
            git::git(
                main_repo,
                &[
                    "worktree",
                    "add",
                    "--no-checkout",
                    "--detach",
                    target_str,
                    commit,
                ],
            )?;
            created_git_worktree_main = Some(main_repo.as_path());
            // `git worktree add --no-checkout` 不会填充 worktree 的 Index，必须显式 `read-tree HEAD`
            // 否则恢复后 `git status` 会将全部已物化的跟踪文件误报为删除/未跟踪。
            git::git(&target_path, &["read-tree", "HEAD"])?;
            same(&target_path, &mgmt.volume)?
        } else {
            warnings.push("Snapshot 缺少主仓库或提交信息，已按普通目录恢复".into());
            mkdir(&target_path, true)?
        }
    } else {
        mkdir(&target_path, true)?
    };
    let dst_id = id(dst_chain.last())?;
    drop(dst_chain);

    let mat = match materialize_to_dir(
        engine,
        &resolved,
        &target_path,
        &dst_id,
        opts.allow_copy,
        &opts.cancel,
    ) {
        Ok(m) => m,
        Err(mut e) => {
            e.message.push_str(&format!(
                "，已保留恢复现场 {}，请检查后再清理",
                target_path.display()
            ));
            return Err(e);
        }
    };
    if created_git_worktree_main.is_some() {
        // 刷新 Git Index stat 缓存，使未改动的跟踪文件在 `git status` 中正确显示为 clean
        // （若快照包含未提交修改，`update-index --refresh` 返回非零退出码属于正常状态）。
        git::refresh_index(&target_path)?;
    }
    warnings.extend(mat.warnings);

    Ok(SnapshotRestoreResult {
        snapshot_id: resolved.manifest.snapshot_id.clone(),
        snapshot_name: resolved.manifest.name.clone(),
        target_path,
        workspace_id: None,
        is_git_repo: resolved.manifest.is_git_repo,
        counts: mat.counts,
        verify_ms: resolved.integrity.verify_ms,
        dry_run: false,
        warnings,
    })
}
