use super::{
    SNAPSHOT_FORMAT_VERSION, SNAPSHOT_IMMUTABILITY_MODE, SNAPSHOT_SOURCE_STABILITY_NOTE, Snapshot,
    SnapshotCaptureScope, SnapshotCreateOptions, SnapshotFileSemantics, SnapshotIntegrity,
    SnapshotManifest, SnapshotStatus,
    integrity::compute_snapshot_manifest_digest,
    record::{
        SNAPSHOT_DATA_BUCKET, SNAPSHOT_RECORDS_DIR, pin_git_commit, save_snapshot_manifest,
        unpin_git_commit,
    },
};
use crate::{
    CloneMode, Counts, Engine, Error, HardlinkPolicy, Result, operation_id,
    storage::platform::{
        Chain, absent, basic, child, collect_readonly_paths, final_path,
        hash_tree_contents_with_hardlinks, id, is_link, local, name, names,
    },
    unsafe_path,
    workspace::{
        digest,
        git::{self, RepoRef},
        immutable::{ImmutableLock, integrity::protect_tree_readonly},
        initialize, invalid, layout, leaf,
        lifecycle::{RecordError, RecordState, now_ms},
        mkdir, parent, same,
    },
};
use std::{
    collections::BTreeSet,
    path::{Component, Path},
};

pub(super) const SNAPSHOT_TREE_SUBDIR: &str = "tree";

/// 内置敏感文件/目录过滤规则：禁止将 `.git`、私钥、凭证文件及内部临时文件静默带入 Snapshot。
pub(super) fn is_excluded_snapshot_path(rel: &Path) -> bool {
    super::super::derive::excluded_extra(rel)
}

fn normalize_rel_slash(path: &Path) -> String {
    path.components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/")
}

fn dir_project_key(path: &Path) -> Result<String> {
    let norm = local(path)?;
    let chain = Chain::open(&norm)?;
    let key = format!(
        "{}-{}",
        leaf(&norm)?,
        &digest(&format!("{:?}", id(chain.last())?))[..12]
    );
    name(&key)?;
    Ok(key)
}

type PathFilter = Box<dyn Fn(&Path) -> Result<bool>>;

fn build_scope_filter(
    src: &Path,
    is_git_repo: bool,
    scope: &SnapshotCaptureScope,
) -> Result<PathFilter> {
    match scope {
        SnapshotCaptureScope::SafeDefault | SnapshotCaptureScope::FullWithIgnored => {
            Ok(Box::new(|rel: &Path| Ok(!is_excluded_snapshot_path(rel))))
        }
        SnapshotCaptureScope::TrackedOnly => {
            if !is_git_repo {
                return Err(invalid("非 Git 目录不支持 tracked-only 捕获范围"));
            }
            let raw = git::git(src, &["ls-files", "-z"])?;
            let mut tracked_files = BTreeSet::new();
            let mut tracked_dirs = BTreeSet::new();
            for item in raw.split('\0').filter(|s| !s.is_empty()) {
                let norm = item.replace('\\', "/").to_ascii_lowercase();
                tracked_files.insert(norm.clone());
                let mut cur = Path::new(&norm);
                while let Some(p) = cur.parent() {
                    if p.as_os_str().is_empty() {
                        break;
                    }
                    tracked_dirs.insert(p.to_string_lossy().replace('\\', "/"));
                    cur = p;
                }
            }
            Ok(Box::new(move |rel: &Path| {
                if is_excluded_snapshot_path(rel) {
                    return Ok(false);
                }
                let norm = normalize_rel_slash(rel).to_ascii_lowercase();
                if norm.is_empty() {
                    return Ok(true);
                }
                Ok(tracked_files.contains(&norm) || tracked_dirs.contains(&norm))
            }))
        }
        SnapshotCaptureScope::CustomPaths {
            include_untracked,
            paths,
        } => {
            let mut allowed_prefixes = Vec::with_capacity(paths.len());
            for p in paths {
                let cleaned = p.trim().trim_matches(['/', '\\']).replace('\\', "/");
                if !cleaned.is_empty() {
                    allowed_prefixes.push(cleaned.to_ascii_lowercase());
                }
            }
            let mut tracked_files = BTreeSet::new();
            let mut tracked_dirs = BTreeSet::new();
            if is_git_repo && !*include_untracked {
                let raw = git::git(src, &["ls-files", "-z"])?;
                for item in raw.split('\0').filter(|s| !s.is_empty()) {
                    let norm = item.replace('\\', "/").to_ascii_lowercase();
                    tracked_files.insert(norm.clone());
                    let mut cur = Path::new(&norm);
                    while let Some(p) = cur.parent() {
                        if p.as_os_str().is_empty() {
                            break;
                        }
                        tracked_dirs.insert(p.to_string_lossy().replace('\\', "/"));
                        cur = p;
                    }
                }
            }
            let check_tracked = is_git_repo && !*include_untracked;
            Ok(Box::new(move |rel: &Path| {
                if is_excluded_snapshot_path(rel) {
                    return Ok(false);
                }
                let norm = normalize_rel_slash(rel).to_ascii_lowercase();
                if norm.is_empty() {
                    return Ok(true);
                }
                let prefix_match = allowed_prefixes.is_empty()
                    || allowed_prefixes.iter().any(|pref| {
                        norm == *pref
                            || norm.starts_with(&format!("{pref}/"))
                            || pref.starts_with(&format!("{norm}/"))
                    });
                if !prefix_match {
                    return Ok(false);
                }
                if check_tracked {
                    return Ok(tracked_files.contains(&norm) || tracked_dirs.contains(&norm));
                }
                Ok(true)
            }))
        }
    }
}

fn count_tree_dirs_and_sparse(
    dir: &std::fs::File,
    cancel: &crate::CancelToken,
) -> Result<(u64, u64)> {
    use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_SPARSE_FILE;

    let mut dirs = 0u64;
    let mut sparse_files = 0u64;
    for entry in names(dir, cancel)? {
        cancel.check()?;
        let item = child(dir, &entry, None, false)?;
        if is_link(&item)? {
            continue;
        }
        if item.metadata()?.is_dir() {
            dirs = dirs.saturating_add(1);
            let (sub_dirs, sub_sparse) = count_tree_dirs_and_sparse(&item, cancel)?;
            dirs = dirs.saturating_add(sub_dirs);
            sparse_files = sparse_files.saturating_add(sub_sparse);
        } else if basic(&item)?.FileAttributes & FILE_ATTRIBUTE_SPARSE_FILE.0 != 0 {
            sparse_files = sparse_files.saturating_add(1);
        }
    }
    Ok((dirs, sparse_files))
}

fn check_git_unmerged(src: &Path) -> Result<()> {
    let unmerged = git::git(src, &["ls-files", "--unmerged"])?;
    if !unmerged.trim().is_empty() {
        return Err(Error::new(
            "CONFLICTED_INDEX",
            "preflight",
            "来源 Git 工作树存在未解决的合并冲突（unmerged index），拒绝创建 Snapshot",
        )
        .at(src));
    }
    Ok(())
}

pub fn create_snapshot(engine: &Engine, opts: &SnapshotCreateOptions) -> Result<Snapshot> {
    if opts.dry_run {
        return create_snapshot_inner(engine, opts);
    }
    let collector = crate::stats::OperationCollector::start("snapshot.create");
    let res = create_snapshot_inner(engine, opts);
    collector.finish_result(&res, |c, snap| {
        c.set_project_key(&snap.manifest.project);
        c.set_sample_volume_path(&snap.manifest.path, false);
        if let Some(ws_id) = &snap.manifest.source_workspace_id {
            c.set_workspace_id(ws_id);
        }
        c.set_counts(&snap.manifest.storage_stats, Some(snap.manifest.file_count));
    });
    res
}

fn create_snapshot_inner(engine: &Engine, opts: &SnapshotCreateOptions) -> Result<Snapshot> {
    opts.cancel.check()?;
    if !opts.source_stable {
        return Err(invalid(
            "创建 Snapshot 必须通过 --source-stable 确认来源工作空间已停写，避免捕获多时间点不一致状态",
        ));
    }

    let src = local(&opts.source)?;
    let src_chain = Chain::open(&src)?;
    let src_id = id(src_chain.last())?;
    let info = match RepoRef::load(&src) {
        Ok(repo_ref)
            if Chain::open(&repo_ref.path)
                .and_then(|c| id(c.last()))
                .is_ok_and(|rid| rid == src_id) =>
        {
            layout(&repo_ref.main, None)?
        }
        _ => layout(&src, None)?,
    };
    create_snapshot_with_layout(engine, opts, info, true)
}

pub(in crate::workspace) fn create_snapshot_with_layout(
    engine: &Engine,
    opts: &SnapshotCreateOptions,
    mut mgmt: crate::workspace::Initialization,
    require_managed_init: bool,
) -> Result<Snapshot> {
    opts.cancel.check()?;
    if !opts.source_stable {
        return Err(invalid(
            "创建 Snapshot 必须通过 --source-stable 确认来源工作空间已停写，避免捕获多时间点不一致状态",
        ));
    }

    let src = local(&opts.source)?;
    let src_chain = Chain::open(&src)?;
    if !src_chain.last().metadata()?.is_dir() {
        return Err(unsafe_path("Snapshot 来源必须是目录").at(&src));
    }
    let _lease = super::super::derive::source_lease(&src, opts.dry_run)?;
    let src_id = id(src_chain.last())?;
    same(&src, &mgmt.volume)?;

    let (is_git_repo, project, main_repo, source_commit) = match RepoRef::load(&src) {
        Ok(repo_ref)
            if Chain::open(&repo_ref.path)
                .and_then(|c| id(c.last()))
                .is_ok_and(|rid| rid == src_id) =>
        {
            check_git_unmerged(&src)?;
            let commit = git::resolve(&src, "HEAD")?;
            same(&repo_ref.main, &mgmt.volume)?;
            (true, repo_ref.key, Some(repo_ref.main), Some(commit))
        }
        _ => {
            let key = dir_project_key(&src)?;
            (false, key, None, None)
        }
    };

    let read_index = || git::git(&src, &["ls-files", "--stage", "-v", "-z"]);
    let index_before = is_git_repo.then(read_index).transpose()?;
    let uid = operation_id();
    let short = &digest(&uid)[..12];
    let label = opts.name.as_deref().unwrap_or("snap");
    name(label)?;
    let dir_name = format!("{label}-{short}");
    name(&dir_name)?;
    let project_dir = mgmt.root.join(SNAPSHOT_DATA_BUCKET).join(&project);
    let snap_path = project_dir.join(&dir_name);
    let snap_tree_path = snap_path.join(SNAPSHOT_TREE_SUBDIR);

    let mut warnings = vec![];

    // 预扫描来源目录，获取采集前树签名与计划统计（预览目标置于来源父目录/管理根外侧，避免嵌套在源内）。
    // 安全约束：未显式授权 `--allow-copy` 时必须使用 `CloneMode::Clone`（配合 `allow_small_file_copy`
    // 允许同卷 ReFS 小文件高效复制，但严禁在不支持 COW 的卷上静默进行大规模普通物理复制）。
    let requested_clone_mode = if opts.allow_copy {
        CloneMode::Auto
    } else {
        CloneMode::Clone
    };
    let preview_parent = parent(&src)?;
    let preview_dst = preview_parent.join(format!(".yugfs-snap-preview-{uid}"));
    let pre_filter = build_scope_filter(&src, is_git_repo, &opts.scope)?;
    let pre_req = engine
        .clone_path(&src, &preview_dst)
        .mode(requested_clone_mode)
        .cancel_token(opts.cancel.clone())
        .internal_junctions(src.clone(), snap_tree_path.clone())
        .defer_external_junctions()
        .hardlink_policy(HardlinkPolicy::PreserveInternal)
        .allow_small_file_copy();
    let pre_plan = pre_req.filtered_detailed(pre_filter, None)?;
    let pre_signature = pre_plan.signature.clone();

    let effective_mode =
        if pre_plan.plan.planned.cloned_bytes > 0 || pre_plan.plan.planned.logical_bytes == 0 {
            requested_clone_mode
        } else if opts.allow_copy {
            warnings.push(
            "来源目录无可共享整簇（例如全为小文件或非 ReFS 卷），按显式授权改用复制捕获 Snapshot"
                .into(),
        );
            CloneMode::Copy
        } else {
            CloneMode::Clone
        };

    let ts = now_ms();
    let placeholder_manifest = SnapshotManifest {
        format_version: SNAPSHOT_FORMAT_VERSION,
        snapshot_id: uid.clone(),
        name: opts.name.clone().unwrap_or_else(|| dir_name.clone()),
        project: project.clone(),
        path: snap_path.clone(),
        id: id(src_chain.last())?,
        source_workspace: src.clone(),
        source_workspace_id: None,
        is_git_repo,
        main_repo: main_repo.clone(),
        source_commit: source_commit.clone(),
        git_keep_ref: None,
        created_at_ms: ts,
        updated_at_ms: ts,
        capture_scope: opts.scope.clone(),
        file_semantics: SnapshotFileSemantics {
            hardlink_policy: "preserve-internal".into(),
            original_readonly_paths: vec![],
            internal_junctions: vec![],
            sparse_file_count: 0,
        },
        file_count: pre_plan.plan.planned.cloned
            + pre_plan.plan.planned.copied
            + pre_plan.plan.planned.mixed
            + pre_plan.plan.planned.empty,
        dir_count: 0,
        logical_bytes: pre_plan.plan.planned.logical_bytes,
        integrity: SnapshotIntegrity {
            algorithm: "sha256-tree-v1".into(),
            tree_digest: String::new(),
            manifest_digest: None,
            immutability_mode: SNAPSHOT_IMMUTABILITY_MODE.to_owned(),
            source_stability_note: SNAPSHOT_SOURCE_STABILITY_NOTE.to_owned(),
        },
        storage_stats: pre_plan.plan.planned.clone(),
        state: RecordState::Creating,
        last_error: None,
    };

    if opts.dry_run {
        return Ok(Snapshot {
            manifest: placeholder_manifest,
            status: SnapshotStatus::Incomplete,
            management: mgmt,
            directory_created: false,
            ready: false,
            warnings,
        });
    }

    let mut records_pin: Option<Chain> = None;
    let mut saved_manifest: Option<SnapshotManifest> = None;
    let mut _lock: Option<ImmutableLock> = None;
    let mut directory_created = false;
    let mut created_keep_ref: Option<String> = None;

    let result = (|| -> Result<SnapshotManifest> {
        if require_managed_init {
            let _root = initialize(&mut mgmt)?;
        }
        opts.cancel.check()?;
        let records = mkdir(&mgmt.root.join(SNAPSHOT_RECORDS_DIR), false)?;
        let lock = ImmutableLock::try_exclusive(records.last(), &uid)?.ok_or_else(|| {
            Error::new("SNAPSHOT_IN_USE", "lock", "Snapshot 标识正被其他操作占用")
        })?;
        _lock = Some(lock);

        let _dirs = (
            mkdir(parent(&project_dir)?, false)?,
            mkdir(&project_dir, false)?,
        );
        let mut manifest = placeholder_manifest;
        manifest.id = crate::storage::platform::Id(0, [0; 16]);
        save_snapshot_manifest(records.last(), &manifest, false)?;
        let snap_dir_chain = mkdir(&snap_path, true)?;
        let snap_root_id = id(snap_dir_chain.last())?;
        let snap_root_final = final_path(snap_dir_chain.last())?;
        directory_created = true;

        manifest.id = snap_root_id.clone();
        manifest.updated_at_ms = now_ms();
        save_snapshot_manifest(records.last(), &manifest, true)?;
        records_pin = Some(records);
        saved_manifest = Some(manifest.clone());

        // 1. 克隆/复制源目录树到 `<snap_path>/tree`（并复核采集期间来源树签名未变）。
        absent(snap_dir_chain.last(), SNAPSHOT_TREE_SUBDIR)?;
        let exec_filter = build_scope_filter(&src, is_git_repo, &opts.scope)?;
        let exec_req = engine
            .clone_path(&src, &snap_tree_path)
            .mode(effective_mode)
            .cancel_token(opts.cancel.clone())
            .internal_junctions(src.clone(), snap_tree_path.clone())
            .defer_external_junctions()
            .hardlink_policy(HardlinkPolicy::PreserveInternal)
            .allow_small_file_copy();
        let executed = exec_req.filtered_detailed(exec_filter, Some(&pre_signature))?;
        let counts: Counts = executed.actual.unwrap_or_default();
        let internal_junctions: Vec<(String, String)> = executed
            .junctions
            .into_iter()
            .filter(|j| !j.external_to_src)
            .map(|j| (j.path, j.target_rel))
            .collect();

        let tree_pin = same(&snap_tree_path, &mgmt.volume)?;
        if !tree_pin.ids.contains(&snap_root_id) {
            return Err(unsafe_path("Snapshot 数据目录逃逸"));
        }
        let tree_id = id(tree_pin.last())?;

        // 2. 在设置保护只读属性前，先采集原始只读文件相对路径列表（相对工作空间根）。
        let original_readonly_paths =
            collect_readonly_paths(tree_pin.last(), &tree_id, &opts.cancel)?;

        // 3. 为整个 Snapshot 目录施加 OS 只读保护（防普通误写，不替代 OS 隔离）。
        protect_tree_readonly(snap_dir_chain.last(), &snap_root_id, &opts.cancel)?;

        // 4. 计算全量流式 SHA-256 树内容完整性摘要。
        let stamp = super::super::derive::tree_stamp(&snap_path, &opts.cancel)?;
        let tree_digest = hash_tree_contents_with_hardlinks(
            snap_dir_chain.last(),
            &snap_root_id,
            Some(&snap_root_final),
            !internal_junctions.is_empty(),
            true,
            &opts.cancel,
        )?;

        // 5. 若为 Git 仓，在主仓创建隐藏引用 `refs/yugfs/snapshots/<snapshot_id>` 保活 Git 提交对象。
        if let (Some(main), Some(commit)) = (main_repo.as_ref(), source_commit.as_deref()) {
            let cur_head = git::resolve(&src, "HEAD")?;
            if cur_head != commit {
                return Err(Error::new(
                    "SOURCE_CHANGED",
                    "verify",
                    "来源工作空间 HEAD 在 Snapshot 创建期间发生变化，已拒绝发布",
                )
                .at(&src));
            }
            let keep_ref = pin_git_commit(main, &uid, commit)?;
            created_keep_ref = Some(keep_ref.clone());
            manifest.git_keep_ref = Some(keep_ref);
            saved_manifest = Some(manifest.clone());
            save_snapshot_manifest(records_pin.as_ref().unwrap().last(), &manifest, true)?;
        }

        // 6. 发布前再次复核来源目录树签名，确保来源在采集期间未发生外部并发写入。
        let post_filter = build_scope_filter(&src, is_git_repo, &opts.scope)?;
        let post_preview = preview_parent.join(format!(".yugfs-snap-postcheck-{uid}"));
        let post_req = engine
            .clone_path(&src, &post_preview)
            .mode(requested_clone_mode)
            .cancel_token(opts.cancel.clone())
            .internal_junctions(src.clone(), snap_tree_path.clone())
            .defer_external_junctions()
            .hardlink_policy(HardlinkPolicy::PreserveInternal)
            .allow_small_file_copy();
        let post_plan = post_req.filtered_detailed(post_filter, None)?;
        if stamp != super::super::derive::tree_stamp(&snap_path, &opts.cancel)?
            || post_plan.signature != pre_signature
            || index_before != is_git_repo.then(read_index).transpose()?
            || (is_git_repo && Some(git::resolve(&src, "HEAD")?) != source_commit)
        {
            return Err(Error::new(
                "SOURCE_CHANGED",
                "verify",
                "来源目录在 Snapshot 采集期间发生变化，拒绝发布多时间点混合快照",
            )
            .at(&src));
        }

        // 7. 填充最终清单统计与摘要，原子发布为 Ready。
        let (dir_count, sparse_file_count) =
            count_tree_dirs_and_sparse(tree_pin.last(), &opts.cancel)?;
        manifest.file_semantics = SnapshotFileSemantics {
            hardlink_policy: "preserve-internal".into(),
            original_readonly_paths,
            internal_junctions,
            sparse_file_count,
        };
        manifest.file_count = tree_digest.file_count;
        manifest.dir_count = dir_count;
        manifest.logical_bytes = tree_digest.logical_bytes;
        manifest.storage_stats = counts;
        manifest.integrity.tree_digest = tree_digest.digest;
        manifest.integrity.manifest_digest = Some(compute_snapshot_manifest_digest(&manifest)?);
        manifest.state = RecordState::Ready;
        manifest.updated_at_ms = now_ms();

        let rec_dir = records_pin
            .as_ref()
            .ok_or_else(|| Error::new("INTERNAL_ERROR", "publish", "缺少 Snapshot 记录目录句柄"))?
            .last();
        save_snapshot_manifest(rec_dir, &manifest, true)?;
        saved_manifest = Some(manifest.clone());
        Ok(manifest)
    })();

    match result {
        Ok(manifest) => Ok(Snapshot {
            manifest,
            status: SnapshotStatus::Ready,
            management: mgmt,
            directory_created,
            ready: true,
            warnings,
        }),
        Err(mut e) => {
            if let Some(keep_ref) = created_keep_ref.as_deref()
                && let Err(unpin_err) = unpin_git_commit(
                    main_repo.as_ref(),
                    Some(keep_ref),
                    &uid,
                    source_commit.as_deref(),
                )
            {
                warnings.push(format!(
                    "Snapshot 失败回滚时清理 Git 保活引用失败：{}",
                    unpin_err.message
                ));
            }
            if let (Some(records), Some(mut rec)) = (records_pin.as_ref(), saved_manifest) {
                rec.git_keep_ref = created_keep_ref;
                rec.state = if e.code == "CANCELLED" {
                    RecordState::Cancelled
                } else {
                    RecordState::Failed
                };
                rec.updated_at_ms = now_ms();
                rec.last_error = Some(RecordError::from(&e));
                if let Err(update_err) = save_snapshot_manifest(records.last(), &rec, true) {
                    warnings.push(format!(
                        "未能回写失败状态到 Snapshot 记录：{}",
                        update_err.message
                    ));
                }
            }
            if !warnings.is_empty() && e.data.is_none() {
                e.data = Some(Box::new(serde_json::json!({"warnings": warnings})));
            }
            Err(e)
        }
    }
}
