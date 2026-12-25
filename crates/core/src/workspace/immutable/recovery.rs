use crate::{
    CancelToken, Result,
    storage::platform::{Id, id, reject_link, remove_tree_verified, reopen_owned},
    unsafe_path,
};
use std::{fs::File, path::Path};

/// 在已验证父目录句柄下，安全删除单个孤立临时文件（非目录、非重解析点且 File ID 匹配）。
pub(crate) fn remove_temp_file_verified(
    parent: &File,
    entry: &str,
    expected: &Id,
    path: &Path,
) -> Result<()> {
    let f = reopen_owned(parent, entry)?;
    reject_link(&f)?;
    if id(&f)? != *expected {
        return Err(unsafe_path("临时残留文件身份已改变，停止清理").at(path));
    }
    if f.metadata()?.is_dir() {
        return Err(unsafe_path("临时残留文件类型已改变，停止清理").at(path));
    }
    crate::storage::platform::remove(&f)
}

/// 根据类型安全删除单个孤立临时条目（目录或文件）。
pub(crate) fn remove_temp_entry_verified(
    parent: &File,
    entry: &str,
    expected: &Id,
    is_dir: bool,
    path: &Path,
    cancel: &CancelToken,
) -> Result<()> {
    if is_dir {
        remove_tree_verified(parent, entry, expected, cancel)
    } else {
        remove_temp_file_verified(parent, entry, expected, path)
    }
}
