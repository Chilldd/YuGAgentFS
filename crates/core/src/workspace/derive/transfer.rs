use super::*;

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

pub(super) fn target_conflict(root: &Path, rel: &str) -> Result<bool> {
    let pin = Chain::open(root)?;
    let mut dir = None;
    let mut parts = rel.split('/').peekable();
    while let Some(n) = parts.next() {
        match child(dir.as_ref().unwrap_or(pin.last()), n, None, false) {
            Ok(f) => {
                if parts.peek().is_none() || is_link(&f)? || !f.metadata()?.is_dir() {
                    return Ok(true);
                }
                dir = Some(f);
            }
            Err(e) if is_not_found(&e) => return Ok(false),
            Err(e) => return Err(e),
        }
    }
    Ok(true)
}
pub(super) fn protected_paths(root: &Path) -> Result<HashSet<String>> {
    let head = git::resolve(root, "HEAD")?;
    let mut paths: HashSet<_> = git::list_tree_entries(root, &head)?
        .into_iter()
        .map(|e| e.path.to_lowercase())
        .collect();
    paths.extend(
        git::git(root, &["ls-files", "-z"])?
            .split('\0')
            .filter(|s| !s.is_empty())
            .map(str::to_lowercase),
    );
    Ok(paths)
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
    if rel_paths.is_empty() {
        return Ok(vec![]);
    }
    let mut batch_entries = Vec::with_capacity(rel_paths.len());
    let mut transferred = Vec::with_capacity(rel_paths.len());
    let mut pending: Vec<_> = rel_paths
        .iter()
        .rev()
        .map(|rel| (rel.clone(), None::<bool>))
        .collect();
    let mut seen = HashSet::new();
    let mut dirs = vec![];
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
        if matches!(conflict, Conflict::SkipExisting(_)) && target_conflict(dst_root, &norm)? {
            record_skip_reason(skip_reasons, "target-already-exists", &norm);
            continue;
        }
        if known_dir != Some(false) {
            let chain = Chain::open(&src_root.join(&norm))?;
            reject_link(chain.last())?;
            if chain.last().metadata()?.is_dir() {
                dirs.push(norm.clone());
                let mut children = names(chain.last(), cancel)?;
                children.sort();
                for n in children.into_iter().rev() {
                    cancel.check()?;
                    let path = format!("{norm}/{n}");
                    if excluded_extra(Path::new(&n)) {
                        record_skip_reason(skip_reasons, "excluded-path", &path);
                        continue;
                    }
                    let item = child(chain.last(), &n, None, false)?;
                    reject_link(&item)?;
                    pending.push((path, Some(item.metadata()?.is_dir())));
                }
                continue;
            }
        }
        let kind = BatchEntryKind::File;
        let rel_buf = PathBuf::from(&norm);
        batch_entries.push(BatchEntry {
            src_rel: rel_buf.clone(),
            dst_rel: rel_buf,
            kind,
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
        let plan = engine.plan_batch(src_root, dst_root, &batch_entries, &opts)?;
        merge_counts(counts, &plan.planned);
        for sk in plan.skipped {
            record_skip_reason(skip_reasons, &sk.reason, &sk.path.to_string_lossy());
        }
        warnings.extend(plan.warnings);
        return Ok(transferred);
    }
    for dir in dirs {
        cancel.check()?;
        mkdir(&dst_root.join(dir), true)?;
    }
    if let Conflict::ReplaceOwned(owned) = conflict {
        for rel in &transferred {
            if let Some(expected) = owned.get(rel) {
                safe_remove_rel_file(dst_root, rel, expected)?;
            }
        }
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
