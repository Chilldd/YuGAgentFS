use super::*;
use crate::storage::{
    BatchExecutionContext, OnBeforePublishCallback, OnPublishedCallback, OnStagingCreatedCallback,
};
use std::collections::HashMap;

/// 在目标工作空间内安全删除单个相对路径（用于同步 `--current` 下的工作树未提交删除）。
pub(super) fn safe_remove_rel_file(dst_root: &Path, rel: &str, expected: &Id) -> Result<()> {
    let norm = normalize_rel_path(rel);
    relative(&norm)?;
    let parts: Vec<&str> = norm.split('/').collect();
    if parts.is_empty() {
        return Ok(());
    }
    let root_chain = Chain::open(dst_root)?;
    let mut cur: Option<File> = None;
    for (idx, part) in parts.iter().enumerate() {
        let parent_ref = cur.as_ref().unwrap_or(root_chain.last());
        let is_last = idx + 1 == parts.len();
        let next = if is_last {
            reopen_owned(parent_ref, part)
        } else {
            child(parent_ref, part, None, false)
        };
        match next {
            Ok(f) => {
                reject_link(&f)?;
                if is_last {
                    if id(&f)? != *expected || !f.metadata()?.is_file() {
                        return Err(unsafe_path("检出文件身份已变化").at(rel));
                    }
                    crate::storage::platform::remove(&f)?;
                    return Ok(());
                }
                cur = Some(f);
            }
            Err(e) if is_not_found(&e) => return Ok(()),
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

pub(super) fn clone_mode_for_derive(allow_copy: bool) -> CloneMode {
    if allow_copy {
        CloneMode::Auto
    } else {
        CloneMode::Clone
    }
}

pub(super) enum Conflict<'a> {
    Reject,
    SkipExisting(Option<&'a BTreeSet<String>>),
    ReplaceOwned(&'a BTreeMap<String, Id>),
}

/// 目标工作树中某相对路径的实时安全检查槽位。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum TargetSlot {
    Missing,
    ExistingDir(Id),
    ExistingFile,
    ExistingReparse,
    BlockedByNonDirAncestor,
}

/// 通过已打开的根目录句柄逐段检查目标相对路径，严禁跟随任何重解析点。
pub(super) fn inspect_target_slot(dst_root: &File, rel: &str) -> Result<TargetSlot> {
    let mut dir = None;
    let mut parts = rel.split('/').peekable();
    while let Some(n) = parts.next() {
        match child(dir.as_ref().unwrap_or(dst_root), n, None, false) {
            Ok(f) => {
                let reparse = is_link(&f)?;
                if parts.peek().is_none() {
                    if reparse {
                        return Ok(TargetSlot::ExistingReparse);
                    }
                    if f.metadata()?.is_dir() {
                        return Ok(TargetSlot::ExistingDir(id(&f)?));
                    }
                    return Ok(TargetSlot::ExistingFile);
                }
                if reparse {
                    return Err(unsafe_path("目标祖先路径包含重解析点，拒绝路径重定向").at(rel));
                }
                if !f.metadata()?.is_dir() {
                    return Ok(TargetSlot::BlockedByNonDirAncestor);
                }
                dir = Some(f);
            }
            Err(e) if is_not_found(&e) => return Ok(TargetSlot::Missing),
            Err(e) => return Err(e.at(rel)),
        }
    }
    Ok(TargetSlot::BlockedByNonDirAncestor)
}

#[cfg(test)]
pub(super) fn target_conflict(root: &Path, rel: &str) -> Result<bool> {
    let pin = Chain::open(root)?;
    Ok(!matches!(
        inspect_target_slot(pin.last(), rel)?,
        TargetSlot::Missing
    ))
}

/// 目标 Git 保护快照：覆盖 HEAD 树、Index 全部条目与暂存区增删改状态。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct TargetGitProtection {
    pub head_oid: String,
    pub index_stage_fingerprint: String,
    pub protected: HashSet<String>,
}

pub(super) fn capture_target_git_protection(root: &Path) -> Result<TargetGitProtection> {
    let status = git::preflight_detailed_status(root)?;
    if status.has_conflicts() {
        return Err(Error::new(
            "CONFLICTED_INDEX",
            "preflight",
            format!(
                "目标工作树存在未解决的合并冲突（{}），拒绝执行外部状态应用",
                status.conflicted.join(", ")
            ),
        )
        .at(root));
    }
    let head_oid = git::resolve(root, "HEAD")?;
    let mut protected: HashSet<String> = git::list_tree_entries(root, &head_oid)?
        .into_iter()
        .map(|e| normalize_rel_path(&e.path).to_lowercase())
        .collect();
    let ls_stage = git::git(root, &["ls-files", "--stage", "-z"])?;
    for entry in ls_stage.split('\0').filter(|s| !s.is_empty()) {
        if let Some((_, p)) = entry.split_once('\t') {
            protected.insert(normalize_rel_path(p).to_lowercase());
        }
    }
    for p in status
        .staged
        .iter()
        .chain(status.staged_deleted.iter())
        .chain(status.conflicted.iter())
    {
        protected.insert(normalize_rel_path(p).to_lowercase());
    }
    let index_stage_fingerprint = format!("{:x}", Sha256::digest(ls_stage.as_bytes()));
    Ok(TargetGitProtection {
        head_oid,
        index_stage_fingerprint,
        protected,
    })
}

#[cfg(test)]
pub(super) fn protected_paths(root: &Path) -> Result<HashSet<String>> {
    Ok(capture_target_git_protection(root)?.protected)
}

/// 目录是否与受保护文件路径直接冲突（即该目录名本身是受保护文件，或其某个祖先是受保护文件）。
/// 若受保护文件位于该目录之下（如 `src/main.rs`），目录本身不冲突，应安全深入过滤其子项。
fn dir_blocked_by_protected(rel: &str, protected: &HashSet<String>) -> bool {
    let norm = normalize_rel_path(rel).to_lowercase();
    if norm.is_empty() || protected.contains(&norm) {
        return true;
    }
    for (idx, _) in norm.match_indices('/') {
        if protected.contains(&norm[..idx]) {
            return true;
        }
    }
    false
}

pub(super) type OnDirsPreparedCallback<'a> =
    &'a mut dyn FnMut(&[(String, Id)], &[(String, Id)], &[String]) -> Result<()>;
/// `(is_created, rel_path, id)`：目录逐个确认或创建后立即持久化到日志。
pub(super) type OnDirTrackedCallback<'a> = &'a mut dyn FnMut(bool, &str, &Id) -> Result<()>;

/// 供 External Apply 精确记录归属信息与实时持久化回调的跟踪结构。
pub(super) struct TransferOwnershipTracker<'a> {
    pub protected: Option<&'a HashSet<String>>,
    pub staging_prefix: String,
    pub existing_dirs: Vec<(String, Id)>,
    pub created_dirs: Vec<(String, Id)>,
    pub planned_files: Vec<String>,
    pub on_dir_tracked: Option<OnDirTrackedCallback<'a>>,
    pub on_dirs_prepared: Option<OnDirsPreparedCallback<'a>>,
    pub on_staging_created: Option<OnStagingCreatedCallback<'a>>,
    pub on_before_publish: Option<OnBeforePublishCallback<'a>>,
    pub on_published: Option<OnPublishedCallback<'a>>,
}

impl<'a> TransferOwnershipTracker<'a> {
    pub(super) fn new(protected: Option<&'a HashSet<String>>, staging_prefix: String) -> Self {
        Self {
            protected,
            staging_prefix,
            existing_dirs: Vec::new(),
            created_dirs: Vec::new(),
            planned_files: Vec::new(),
            on_dir_tracked: None,
            on_dirs_prepared: None,
            on_staging_created: None,
            on_before_publish: None,
            on_published: None,
        }
    }
}

/// 沿已打开的目标根目录句柄逐段确保目录存在：
/// - 原本已存在的目录记录到 `existing_dirs` 并锁定其 `Id` 到 `pinned_dirs`（恢复时绝不删除）
/// - 本次独占新建的目录记录到 `created_dirs` 并锁定其 `Id` 到 `pinned_dirs`，并立即回调持久化
/// - 任何重解析点、普通文件占用或已锁定目录身份变化均立即报错，防止目录替换与路径重定向。
#[allow(clippy::too_many_arguments)]
fn ensure_tracked_dir_path(
    dst_root: &File,
    rel_dir: &str,
    pinned_dirs: &mut HashMap<String, Id>,
    existing_dirs: &mut Vec<(String, Id)>,
    created_dirs: &mut Vec<(String, Id)>,
    seen_existing: &mut HashSet<String>,
    seen_created: &mut HashSet<String>,
    on_dir_tracked: &mut Option<OnDirTrackedCallback<'_>>,
) -> Result<()> {
    let mut cur: Option<File> = None;
    let mut acc = String::new();
    for seg in rel_dir.split('/') {
        if seg.is_empty() {
            continue;
        }
        if !acc.is_empty() {
            acc.push('/');
        }
        acc.push_str(seg);
        let key = acc.to_ascii_lowercase();
        let parent_ref = cur.as_ref().unwrap_or(dst_root);
        let dir_handle = match child(parent_ref, seg, Some(true), false) {
            Ok(d) => {
                let dir_id = id(&d)?;
                if let Some(expected) = pinned_dirs.get(&key) {
                    if *expected != dir_id {
                        return Err(unsafe_path("目标目录在创建前被删除或替换").at(&acc));
                    }
                } else {
                    pinned_dirs.insert(key.clone(), dir_id.clone());
                    if seen_created.insert(key) {
                        if let Some(cb) = on_dir_tracked.as_mut() {
                            cb(true, &acc, &dir_id)?;
                        }
                        created_dirs.push((acc.clone(), dir_id));
                    }
                }
                d
            }
            Err(e) if e.code == "TARGET_EXISTS" => {
                let existing = child(parent_ref, seg, None, false).map_err(|e| e.at(&acc))?;
                reject_link(&existing).map_err(|e| e.at(&acc))?;
                if !existing.metadata()?.is_dir() {
                    return Err(unsafe_path("目标路径被普通文件占用，无法创建目录").at(&acc));
                }
                let dir_id = id(&existing)?;
                if let Some(expected) = pinned_dirs.get(&key) {
                    if *expected != dir_id {
                        return Err(unsafe_path("目标目录身份在应用前被替换，拒绝继续").at(&acc));
                    }
                } else {
                    pinned_dirs.insert(key.clone(), dir_id.clone());
                    if seen_existing.insert(key) {
                        if let Some(cb) = on_dir_tracked.as_mut() {
                            cb(false, &acc, &dir_id)?;
                        }
                        existing_dirs.push((acc.clone(), dir_id));
                    }
                }
                existing
            }
            Err(e) => return Err(e.at(&acc)),
        };
        cur = Some(dir_handle);
    }
    Ok(())
}

/// 执行批量相对路径从 `src_root` 到 `dst_root` 的安全派生（进程内单次 probe + 线程池批量 COW/小文件复制）。
#[allow(clippy::too_many_arguments)]
pub(super) fn transfer_rel_entries(
    engine: &Engine,
    src_root: &Path,
    dst_root: &Path,
    rel_paths: &[String],
    conflict: Conflict,
    hardlink_policy: HardlinkPolicy,
    allow_copy: bool,
    dry_run: bool,
    cancel: &CancelToken,
    counts: &mut Counts,
    skip_reasons: &mut Vec<ReasonCount>,
    warnings: &mut Vec<String>,
) -> Result<Vec<String>> {
    transfer_rel_entries_with_tracking(
        engine,
        src_root,
        dst_root,
        rel_paths,
        conflict,
        hardlink_policy,
        allow_copy,
        dry_run,
        cancel,
        counts,
        skip_reasons,
        warnings,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn transfer_rel_entries_with_tracking(
    engine: &Engine,
    src_root: &Path,
    dst_root: &Path,
    rel_paths: &[String],
    conflict: Conflict,
    hardlink_policy: HardlinkPolicy,
    allow_copy: bool,
    dry_run: bool,
    cancel: &CancelToken,
    counts: &mut Counts,
    skip_reasons: &mut Vec<ReasonCount>,
    warnings: &mut Vec<String>,
    tracker: Option<&mut TransferOwnershipTracker<'_>>,
) -> Result<Vec<String>> {
    if rel_paths.is_empty() {
        return Ok(vec![]);
    }
    let skip_existing = matches!(conflict, Conflict::SkipExisting(_));
    let protected_ref = tracker.as_ref().and_then(|t| t.protected);
    let dst_chain_opt = if skip_existing {
        match Chain::open(dst_root) {
            Ok(c) => Some(c),
            Err(e) if dry_run && is_not_found(&e) => None,
            Err(e) => return Err(e),
        }
    } else {
        None
    };

    let mut batch_entries = Vec::with_capacity(rel_paths.len());
    let mut transferred = Vec::with_capacity(rel_paths.len());
    let mut pending: Vec<_> = rel_paths
        .iter()
        .rev()
        .map(|rel| (rel.clone(), None::<bool>))
        .collect();
    let mut seen = HashSet::new();
    let mut dirs_to_create = Vec::new();
    let mut pinned_dirs: HashMap<String, Id> = HashMap::new();
    let mut existing_dirs: Vec<(String, Id)> = Vec::new();
    let mut seen_existing: HashSet<String> = HashSet::new();
    let mut enum_buf = vec![0u64; 8192];

    while let Some((rel, known_dir)) = pending.pop() {
        cancel.check()?;
        let norm = normalize_rel_path(&rel);
        if norm.is_empty() || !seen.insert(norm.to_lowercase()) {
            return Err(unsafe_path("空路径或大小写冲突").at(rel));
        }
        if excluded_extra(Path::new(&norm)) {
            record_skip_reason(skip_reasons, "sensitive-file", &norm);
            continue;
        }
        relative(&norm)?;

        let mut opened_src_dir: Option<Chain> = None;
        let is_dir = if let Some(flag) = known_dir {
            flag
        } else {
            let chain = Chain::open(&src_root.join(&norm))?;
            reject_link(chain.last())?;
            let dir_flag = chain.last().metadata()?.is_dir();
            if dir_flag {
                opened_src_dir = Some(chain);
            }
            dir_flag
        };

        if is_dir {
            if let Some(prot) = protected_ref
                && dir_blocked_by_protected(&norm, prot)
            {
                record_skip_reason(skip_reasons, "tracked-path-conflict", &norm);
                continue;
            }

            if skip_existing && let Some(dst_chain) = dst_chain_opt.as_ref() {
                match inspect_target_slot(dst_chain.last(), &norm)? {
                    TargetSlot::Missing => {
                        dirs_to_create.push(norm.clone());
                    }
                    TargetSlot::ExistingDir(dir_id) => {
                        // 目标目录已存在且为安全普通目录：记录并锁定其 Id，不跳过整个目录，继续递归继承缺失文件！
                        let key = norm.to_ascii_lowercase();
                        pinned_dirs.insert(key.clone(), dir_id.clone());
                        if seen_existing.insert(key) {
                            existing_dirs.push((norm.clone(), dir_id));
                        }
                    }
                    TargetSlot::ExistingReparse => {
                        return Err(unsafe_path("目标目录为重解析点，拒绝路径重定向").at(&norm));
                    }
                    TargetSlot::ExistingFile | TargetSlot::BlockedByNonDirAncestor => {
                        record_skip_reason(skip_reasons, "target-already-exists", &norm);
                        continue;
                    }
                }
            } else {
                dirs_to_create.push(norm.clone());
            }

            let chain = match opened_src_dir {
                Some(c) => c,
                None => {
                    let c = Chain::open(&src_root.join(&norm))?;
                    reject_link(c.last())?;
                    c
                }
            };
            let mut children = dir_entries_with_attrs(chain.last(), &mut enum_buf, cancel)?;
            children.sort_by(|a, b| a.0.cmp(&b.0));
            for (n, attrs) in children.into_iter().rev() {
                cancel.check()?;
                let path = format!("{norm}/{n}");
                if excluded_extra(Path::new(&n)) {
                    record_skip_reason(skip_reasons, "excluded-path", &path);
                    continue;
                }
                if attrs & windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT.0 != 0
                {
                    return Err(unsafe_path("拒绝重解析点").at(&path));
                }
                let child_is_dir =
                    attrs & windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_DIRECTORY.0 != 0;
                pending.push((path, Some(child_is_dir)));
            }
            continue;
        }

        // 文件条目
        if let Some(prot) = protected_ref
            && conflicts_with_tracked(&norm, prot)
        {
            record_skip_reason(skip_reasons, "tracked-path-conflict", &norm);
            continue;
        }
        if skip_existing && let Some(dst_chain) = dst_chain_opt.as_ref() {
            match inspect_target_slot(dst_chain.last(), &norm)? {
                TargetSlot::Missing => {}
                TargetSlot::ExistingReparse => {
                    return Err(unsafe_path("目标路径为重解析点，拒绝覆盖或路径重定向").at(&norm));
                }
                TargetSlot::ExistingFile
                | TargetSlot::ExistingDir(_)
                | TargetSlot::BlockedByNonDirAncestor => {
                    record_skip_reason(skip_reasons, "target-already-exists", &norm);
                    continue;
                }
            }
        }

        let rel_buf = PathBuf::from(&norm);
        batch_entries.push(BatchEntry {
            src_rel: rel_buf.clone(),
            dst_rel: rel_buf,
            kind: BatchEntryKind::File,
        });
        transferred.push(norm);
    }

    let opts = BatchOptions {
        mode: clone_mode_for_derive(allow_copy),
        hardlink_policy,
        allow_internal_junctions: false,
        min_clone_bytes: None,
        collect_readonly_paths: false,
        cancel: cancel.clone(),
    };

    if dry_run {
        if !batch_entries.is_empty() {
            let plan = engine.plan_batch(src_root, dst_root, &batch_entries, &opts)?;
            merge_counts(counts, &plan.planned);
            for sk in plan.skipped {
                record_skip_reason(skip_reasons, &sk.reason, &sk.path.to_string_lossy());
            }
            warnings.extend(plan.warnings);
        }
        return Ok(transferred);
    }

    if let Some(tr) = tracker {
        let dst_chain = Chain::open(dst_root)?;
        let mut created_dirs = Vec::new();
        let mut seen_created = HashSet::new();

        // 先持久化扫描阶段确认已存在的目录，再逐段确保需要新建的目录并实时写入所有权日志
        for (rel_dir, dir_id) in &existing_dirs {
            if let Some(cb) = tr.on_dir_tracked.as_mut() {
                cb(false, rel_dir, dir_id)?;
            }
        }
        // 先收集所有需要创建的目录（显式缺失目录 + 待传输文件的缺失祖先目录）
        let mut all_needed_dirs: BTreeSet<String> = BTreeSet::new();
        for d in &dirs_to_create {
            all_needed_dirs.insert(d.clone());
        }
        for rel in &transferred {
            if let Some((parent_rel, _)) = rel.rsplit_once('/') {
                all_needed_dirs.insert(parent_rel.to_owned());
            }
        }
        for d in all_needed_dirs {
            cancel.check()?;
            ensure_tracked_dir_path(
                dst_chain.last(),
                &d,
                &mut pinned_dirs,
                &mut existing_dirs,
                &mut created_dirs,
                &mut seen_existing,
                &mut seen_created,
                &mut tr.on_dir_tracked,
            )?;
        }

        tr.existing_dirs = existing_dirs;
        tr.created_dirs = created_dirs;
        tr.planned_files = transferred.clone();
        if let Some(cb) = tr.on_dirs_prepared.as_mut() {
            cb(&tr.existing_dirs, &tr.created_dirs, &tr.planned_files)?;
        }
        crate::maybe_fail("apply.after_dirs_prepared", Some(dst_root))?;

        if batch_entries.is_empty() {
            return Ok(transferred);
        }

        let original = if let Conflict::SkipExisting(set) = conflict {
            set
        } else {
            None
        };
        let ctx = BatchExecutionContext {
            original_readonly: original,
            staging_prefix: Some(&tr.staging_prefix),
            pinned_dirs: Some(&pinned_dirs),
            on_staging_created: tr.on_staging_created,
            on_before_publish: tr.on_before_publish,
            on_published: tr.on_published,
        };
        let report =
            engine.execute_batch_with_context(src_root, dst_root, &batch_entries, &opts, &ctx)?;
        merge_counts(counts, &report.actual);
        for sk in report.skipped {
            record_skip_reason(skip_reasons, &sk.reason, &sk.path.to_string_lossy());
        }
        warnings.extend(report.warnings);
        return Ok(transferred);
    }

    // 非 External Apply（常规工作空间派生）：沿用独占目录创建与批量传输
    for dir in dirs_to_create {
        cancel.check()?;
        mkdir(&dst_root.join(dir), !skip_existing)?;
    }
    if let Conflict::ReplaceOwned(owned) = conflict {
        for rel in &transferred {
            if let Some(expected) = owned.get(rel) {
                safe_remove_rel_file(dst_root, rel, expected)?;
            }
        }
    }
    if batch_entries.is_empty() {
        return Ok(transferred);
    }
    let original = if let Conflict::SkipExisting(set) = conflict {
        set
    } else {
        None
    };
    let report =
        engine.execute_batch_restoring(src_root, dst_root, &batch_entries, &opts, original)?;
    merge_counts(counts, &report.actual);
    for sk in report.skipped {
        record_skip_reason(skip_reasons, &sk.reason, &sk.path.to_string_lossy());
    }
    warnings.extend(report.warnings);
    Ok(transferred)
}

pub(super) fn merge_counts(acc: &mut Counts, delta: &Counts) {
    acc.merge(delta);
}
