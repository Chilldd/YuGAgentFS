use super::*;

/// 计算单文件或目录递归稳定性指纹，用于采集前后复核来源未发生并发变更。
pub(super) fn fingerprint_rel_paths(
    root: &Path,
    rel_paths: &[String],
    cancel: &CancelToken,
) -> Result<String> {
    let mut hasher = Sha256::new();
    let mut sorted: Vec<&str> = rel_paths.iter().map(String::as_str).collect();
    sorted.sort();
    for rel in sorted {
        cancel.check()?;
        let norm = normalize_rel_path(rel);
        if norm.is_empty() {
            continue;
        }
        relative(&norm)?;
        let full = root.join(&norm);
        let chain = match Chain::open(&full) {
            Ok(c) => c,
            Err(e) if is_not_found(&e) => {
                hasher.update(format!("{norm}:missing\n").as_bytes());
                continue;
            }
            Err(e) => return Err(e),
        };
        hash_entry(chain.last(), &norm, cancel, &mut hasher)?;
    }
    Ok(format!("{:x}", hasher.finalize()))
}

fn hash_entry(file: &File, rel: &str, cancel: &CancelToken, h: &mut Sha256) -> Result<()> {
    cancel.check()?;

    let info = basic(file)?;
    h.update(format!(
        "{rel:?}:{:?}:{}:{}:{}:{}\n",
        id(file)?,
        file.metadata()?.len(),
        info.LastWriteTime,
        info.ChangeTime,
        info.FileAttributes
    ));
    if !is_link(file)? && file.metadata()?.is_dir() {
        let mut children = names(file, cancel)?;
        children.sort();
        for n in children {
            if !excluded_extra(Path::new(&n)) {
                hash_entry(
                    &child(file, &n, None, false)?,
                    &format!("{rel}/{n}"),
                    cancel,
                    h,
                )?;
            }
        }
    }
    Ok(())
}
pub(in crate::workspace) fn source_lease(root: &Path, dry: bool) -> Result<Option<WorkspaceLock>> {
    if dry {
        return Ok(None);
    }
    let key = format!("source-{:?}", id(Chain::open(root)?.last())?);
    WorkspaceLock::try_acquire(&key)?
        .map(Some)
        .ok_or_else(|| Error::new("WORKSPACE_IN_USE", "lock", "来源正在被其他派生操作使用"))
}

pub(in crate::workspace) fn tree_stamp(root: &Path, cancel: &CancelToken) -> Result<String> {
    let mut h = Sha256::new();
    hash_entry(Chain::open(root)?.last(), "", cancel, &mut h)?;
    Ok(format!("{:x}", h.finalize()))
}
