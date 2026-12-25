use super::*;

/// 向外部工具（如 T3 Code）已创建的同卷 Git Worktree 安全应用状态（支持来源目录或 Snapshot）。
pub fn apply_state_to_worktree(
    engine: &Engine,
    opts: &ExternalApplyOptions,
) -> Result<ExternalApplyReport> {
    opts.cancel.check()?;
    let total_start = Instant::now();
    let op_id = operation_id();
    let (wt_path, wt_chain) = resolve_external_worktree_path(&opts.worktree)?;
    let _target_lease = source_lease(&wt_path, opts.dry_run)?;
    let wt_id = id(wt_chain.last())?;
    let wt_vol = volume_of(&wt_path)?;
    let repo_ref = RepoRef::load(&wt_path)?;
    same(&repo_ref.main, &wt_vol)?;
    if id(Chain::open(&repo_ref.path)?.last())? != wt_id {
        return Err(unsafe_path("目标必须指向 Git 工作树根目录"));
    }

    if opts.source.is_some() == opts.snapshot.is_some() {
        return Err(invalid("必须且只能指定 --source 或 --snapshot 其中之一"));
    }

    let mut timings = StageTimings::default();
    let mut counts = Counts::default();
    let mut skip_reasons = vec![];
    let mut warnings = vec![];
    let intent = |candidates: &[String]| -> Result<Option<File>> {
        if opts.dry_run || candidates.is_empty() {
            return Ok(None);
        }
        let mut mgmt = layout(&repo_ref.main, None)?;
        let _root = initialize(&mut mgmt)?;
        let dir = mkdir(&mgmt.root.join("apply-intents"), false)?;
        let mut file = child(dir.last(), &format!("{op_id}.json"), Some(false), false)?;
        crate::workspace::write(
            &mut file,
            &serde_json::json!({"operationId":op_id,"target":wt_path,"targetId":wt_id,"source":opts.source,"snapshot":opts.snapshot,"candidates":candidates}),
        )?;
        Ok(Some(file))
    };

    if let Some(snap_target) = &opts.snapshot {
        let mgmt = layout(&repo_ref.main, None)?;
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

        // 外部已有 Worktree 已包含 Git 跟踪源码：只筛选非跟踪、非敏感且目标不存在的条目应用，严禁覆盖跟踪源码。
        let scan_start = Instant::now();
        let tracked_lower = protected_paths(&wt_path)?;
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
            if conflicts_with_tracked(&norm, &tracked_lower) {
                record_skip_reason(&mut skip_reasons, "tracked-path-conflict", &norm);
                continue;
            }
            if target_conflict(&wt_path, &norm)? {
                record_skip_reason(&mut skip_reasons, "target-already-exists", &norm);
                continue;
            }
            candidates.push(norm);
        }
        candidates.sort();
        timings.scan_ms = scan_start.elapsed().as_millis();

        let storage_start = Instant::now();
        let original = resolved
            .manifest
            .file_semantics
            .original_readonly_paths
            .iter()
            .map(|p| normalize_rel_path(p).to_ascii_lowercase())
            .collect();
        let journal = intent(&candidates)?;
        let applied = transfer_rel_entries(
            engine,
            &snap_tree,
            &wt_path,
            &candidates,
            Conflict::SkipExisting(Some(&original)),
            opts.hardlink_policy,
            opts.allow_copy,
            opts.dry_run,
            &opts.cancel,
            &mut counts,
            &mut skip_reasons,
            &mut warnings,
        )?;
        resolved.check_unchanged(&opts.cancel)?;
        if tracked_lower != protected_paths(&wt_path)? {
            return Err(Error::new(
                "SOURCE_CHANGED",
                "verify",
                "目标跟踪路径在应用期间发生变化",
            ));
        }
        if let Some(file) = journal {
            crate::storage::platform::remove(&file)?;
        }
        timings.storage_ms = storage_start.elapsed().as_millis();
        timings.total_ms = total_start.elapsed().as_millis();
        return Ok(ExternalApplyReport {
            operation_id: op_id,
            worktree: wt_path.clone(),
            requested_worktree: opts.worktree.clone(),
            source_kind: "snapshot",
            snapshot_id: Some(snap_id),
            dry_run: opts.dry_run,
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
    let tracked_lower = protected_paths(&wt_path)?;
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
            } else if conflicts_with_tracked(&norm, &tracked_lower) {
                record_skip_reason(&mut skip_reasons, "tracked-path-conflict", &norm);
            } else {
                candidates.push(norm);
            }
        }
    }
    collect_ignored_candidates(
        &opts.inherit_ignored,
        &src_status.ignored,
        &tracked_lower,
        &mut candidates,
        &mut skip_reasons,
    )?;
    timings.scan_ms = scan_start.elapsed().as_millis();

    let storage_start = Instant::now();
    let signature = fingerprint_rel_paths(&src_root, &candidates, &opts.cancel)?;
    let journal = intent(&candidates)?;
    let applied = transfer_rel_entries(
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
    )?;
    if !opts.dry_run
        && (signature != fingerprint_rel_paths(&src_root, &candidates, &opts.cancel)?
            || git::preflight_detailed_status(&src_root)? != src_status
            || tracked_lower != protected_paths(&wt_path)?)
    {
        return Err(Error::new(
            "SOURCE_CHANGED",
            "verify",
            "应用期间来源或目标 Git 状态变化，已保留写入现场",
        ));
    }
    if let Some(file) = journal {
        crate::storage::platform::remove(&file)?;
    }
    timings.storage_ms = storage_start.elapsed().as_millis();
    timings.total_ms = total_start.elapsed().as_millis();

    Ok(ExternalApplyReport {
        operation_id: op_id,
        worktree: wt_path.clone(),
        requested_worktree: opts.worktree.clone(),
        source_kind: "source",
        snapshot_id: None,
        dry_run: opts.dry_run,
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
