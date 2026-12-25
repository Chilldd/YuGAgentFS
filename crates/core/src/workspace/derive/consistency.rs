use super::*;
use windows::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT};

/// 计算单文件或目录递归稳定性指纹，用于采集前后复核来源未发生并发变更。
///
/// 性能与一致性设计：
/// - 复用单个 64 KiB 枚举缓冲，基于 Windows 原生 `FileIdExtdDirectoryInfo` 一次性获取每个子项的
///   128 位 `FILE_ID_128`、逻辑长度、`LastWriteTime`、`ChangeTime` 与 `FileAttributes`，
///   对普通叶文件实现零额外句柄打开与零重复元数据 syscall；
/// - 仅对非重解析点的普通子目录打开相对句柄递归，严禁跟随重解析点；
/// - 不读取文件内容（不引入默认全量内容哈希）。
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

#[allow(clippy::too_many_arguments)]
fn update_entry_digest(
    h: &mut Sha256,
    rel: &str,
    volume_serial: u64,
    file_id: &[u8; 16],
    len: u64,
    mtime: i64,
    ctime: i64,
    attrs: u32,
) {
    h.update(rel.as_bytes());
    h.update(b"\0");
    h.update(volume_serial.to_le_bytes());
    h.update(file_id);
    h.update(len.to_le_bytes());
    h.update(mtime.to_le_bytes());
    h.update(ctime.to_le_bytes());
    h.update(attrs.to_le_bytes());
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
    update_entry_digest(
        h,
        rel,
        fid.0,
        &fid.1,
        len,
        info.LastWriteTime,
        info.ChangeTime,
        info.FileAttributes,
    );
    if info.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0
        && info.FileAttributes & FILE_ATTRIBUTE_DIRECTORY.0 != 0
    {
        hash_dir_children(file, rel, fid.0, cancel, buf, h)?;
    }
    Ok(())
}

fn hash_dir_children(
    dir: &File,
    rel_prefix: &str,
    volume_serial: u64,
    cancel: &CancelToken,
    buf: &mut Vec<u64>,
    h: &mut Sha256,
) -> Result<()> {
    match dir_entries_extd(dir, buf, cancel) {
        Ok(mut entries) => {
            entries.sort_by(|a, b| a.name.cmp(&b.name));
            for entry in entries {
                cancel.check()?;
                if excluded_extra(Path::new(&entry.name)) {
                    continue;
                }
                let sub_rel = if rel_prefix.is_empty() {
                    entry.name.clone()
                } else {
                    format!("{rel_prefix}/{}", entry.name)
                };
                let is_reparse = entry.file_attributes & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0;
                let is_dir = entry.file_attributes & FILE_ATTRIBUTE_DIRECTORY.0 != 0;
                if !is_reparse && is_dir {
                    // 子目录本身必须打开以递归枚举；直接使用已打开句柄的 FileBasicInfo 读取 MFT 实时元数据，
                    // 避免 NTFS 父目录索引缓存中子目录时间戳延迟同步引起的误报。
                    let sub_dir = child(dir, &entry.name, None, false)?;
                    let sub_info = basic(&sub_dir)?;
                    let sub_id = id(&sub_dir)?;
                    update_entry_digest(
                        h,
                        &sub_rel,
                        sub_id.0,
                        &sub_id.1,
                        0,
                        sub_info.LastWriteTime,
                        sub_info.ChangeTime,
                        sub_info.FileAttributes,
                    );
                    if sub_info.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0
                        && sub_info.FileAttributes & FILE_ATTRIBUTE_DIRECTORY.0 != 0
                    {
                        hash_dir_children(&sub_dir, &sub_rel, sub_id.0, cancel, buf, h)?;
                    }
                } else {
                    update_entry_digest(
                        h,
                        &sub_rel,
                        volume_serial,
                        &entry.file_id,
                        if is_dir { 0 } else { entry.end_of_file },
                        entry.last_write_time,
                        entry.change_time,
                        entry.file_attributes,
                    );
                }
            }
            Ok(())
        }
        // 回退路径：若文件系统不支持 FileIdExtdDirectoryInfo，使用标准逐项句柄元数据
        Err(_) => {
            let mut children = dir_entries_with_attrs(dir, buf, cancel)?;
            children.sort_by(|a, b| a.0.cmp(&b.0));
            for (n, _) in children {
                if !excluded_extra(Path::new(&n)) {
                    let sub_rel = if rel_prefix.is_empty() {
                        n.clone()
                    } else {
                        format!("{rel_prefix}/{n}")
                    };
                    hash_entry(&child(dir, &n, None, false)?, &sub_rel, cancel, buf, h)?;
                }
            }
            Ok(())
        }
    }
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
