use super::*;
use windows::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT};

/// 计算单文件或目录递归稳定性指纹，用于采集前后复核来源未发生并发变更。
///
/// 目录枚举只取名称，所有元数据从相对打开的句柄获取。硬链接的目录项可能仍保留
/// 其他链接写入前的时间戳，传输打开文件后才刷新，不能用作前后两次校验的依据。
/// 不跟随重解析点，不读取文件内容。
pub(super) fn fingerprint_rel_paths(
    root: &Path,
    rel_paths: &[String],
    cancel: &CancelToken,
) -> Result<String> {
    if rel_paths.is_empty() {
        return Ok(format!("{:x}", Sha256::new().finalize()));
    }
    let mut hasher = Sha256::new();
    let mut sorted: Vec<&str> = rel_paths.iter().map(String::as_str).collect();
    sorted.sort();
    let mut buf = vec![0u64; 8192];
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
        hash_entry(chain.last(), &norm, cancel, &mut buf, &mut hasher)?;
    }
    Ok(format!("{:x}", hasher.finalize()))
}

fn hash_entry(
    file: &File,
    rel: &str,
    cancel: &CancelToken,
    buf: &mut Vec<u64>,
    h: &mut Sha256,
) -> Result<()> {
    cancel.check()?;
    let info = basic(file)?;
    let fid = id(file)?;
    let len = if info.FileAttributes & FILE_ATTRIBUTE_DIRECTORY.0 != 0 {
        0
    } else {
        file.metadata()?.len()
    };
    h.update(rel.as_bytes());
    h.update(b"\0");
    h.update(fid.0.to_le_bytes());
    h.update(fid.1);
    h.update(len.to_le_bytes());
    h.update(info.LastWriteTime.to_le_bytes());
    h.update(info.ChangeTime.to_le_bytes());
    h.update(info.FileAttributes.to_le_bytes());

    if info.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0
        || info.FileAttributes & FILE_ATTRIBUTE_DIRECTORY.0 == 0
    {
        return Ok(());
    }
    let mut children = dir_entries_with_attrs(file, buf, cancel)?;
    children.sort_by(|a, b| a.0.cmp(&b.0));
    for (name, _) in children {
        cancel.check()?;
        if excluded_extra(Path::new(&name)) {
            continue;
        }
        let sub_rel = if rel.is_empty() {
            name.clone()
        } else {
            format!("{rel}/{name}")
        };
        hash_entry(&child(file, &name, None, false)?, &sub_rel, cancel, buf, h)?;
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
    let mut buf = vec![0u64; 8192];
    hash_entry(Chain::open(root)?.last(), "", cancel, &mut buf, &mut h)?;
    Ok(format!("{:x}", h.finalize()))
}
