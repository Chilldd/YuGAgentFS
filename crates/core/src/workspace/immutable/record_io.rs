use crate::{
    CancelToken, Error, Result, operation_id,
    storage::platform::{
        child, is_link, local, name, names, publish, reject_link, reopen_owned, replace,
    },
    unsafe_path,
    workspace::{invalid, is_not_found, leaf, lifecycle::path_eq, parent, same, write},
};
use serde::{Serialize, de::DeserializeOwned};
use std::{fs::File, path::Path};

pub(crate) fn record_file_name(id: &str) -> Result<String> {
    let file = format!("{id}.json");
    name(&file)?;
    Ok(file)
}

pub(crate) fn save_json_record<T: Serialize>(
    records_dir: &File,
    id: &str,
    tmp_prefix: &str,
    rec: &T,
    overwrite: bool,
) -> Result<()> {
    let target = record_file_name(id)?;
    let tmp = format!(".{tmp_prefix}-{}.tmp", operation_id());
    let mut temp = child(records_dir, &tmp, Some(false), false)?;
    let res = write(&mut temp, rec).and_then(|_| {
        if overwrite {
            replace(&temp, records_dir, &target)
        } else {
            publish(&temp, records_dir, &target)
        }
    });
    if let Err(mut e) = res {
        if let Err(cleanup) = crate::storage::platform::remove(&temp) {
            e.message.push_str(&format!("，临时记录清理失败 {cleanup}"));
        }
        return Err(e);
    }
    Ok(())
}

pub(crate) fn delete_json_record(records_dir: &File, id: &str) -> Result<bool> {
    let file = record_file_name(id)?;
    match reopen_owned(records_dir, &file) {
        Ok(f) => {
            reject_link(&f)?;
            crate::storage::platform::remove(&f)?;
            Ok(true)
        }
        Err(e) if is_not_found(&e) => Ok(false),
        Err(e) => Err(e),
    }
}

pub(crate) fn read_json_record<T: DeserializeOwned>(
    records_dir: &File,
    filename: &str,
    kind_label: &str,
) -> Result<T> {
    let f = child(records_dir, filename, None, true)?;
    reject_link(&f)?;
    serde_json::from_reader(f).map_err(|_| unsafe_path(&format!("{kind_label} 记录损坏")))
}

pub(crate) fn validate_managed_item_path(
    path: &Path,
    root: &Path,
    bucket: &str,
    project: &str,
    kind_label: &str,
) -> Result<()> {
    name(project)?;
    if leaf(path)?.eq_ignore_ascii_case(crate::MOUNT_NAME)
        || leaf(path)?.eq_ignore_ascii_case(".git")
    {
        return Err(unsafe_path("受管入口或元数据路径拒绝删除").at(path));
    }
    let managed = root.join(bucket).join(project);
    if !parent(path).ok().is_some_and(|p| path_eq(p, &managed)) {
        return Err(unsafe_path(&format!("{kind_label} 路径不在受管目录内，拒绝删除")).at(path));
    }
    Ok(())
}

pub(crate) fn cleanup_empty_project_dir(root: &Path, bucket: &str, project: &str, volume: &str) {
    let Ok(parent_chain) = same(&root.join(bucket), volume) else {
        return;
    };
    let Ok(dir) = reopen_owned(parent_chain.last(), project) else {
        return;
    };
    if is_link(&dir).unwrap_or(true) {
        return;
    }
    if names(&dir, &CancelToken::default())
        .map(|v| v.is_empty())
        .unwrap_or(false)
    {
        let _ = crate::storage::platform::remove(&dir);
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn select_by_target<'a, T>(
    items: &'a [T],
    errors: &[Error],
    target: &str,
    kind_label: &str,
    id_field_label: &str,
    not_found_code: &'static str,
    id_of: impl Fn(&T) -> &str,
    name_of: impl Fn(&T) -> &str,
    path_of: impl Fn(&T) -> &Path,
) -> Result<&'a T> {
    if target.is_empty() {
        return Err(invalid(&format!("目标 {kind_label} 标识不能为空")));
    }
    if let Some(found) = items.iter().find(|r| id_of(r) == target) {
        return Ok(found);
    }
    if let Ok(abs) = local(Path::new(target))
        && let Some(found) = items.iter().find(|r| path_eq(path_of(r), &abs))
    {
        return Ok(found);
    }
    let mut matches: Vec<_> = items
        .iter()
        .filter(|r| {
            name_of(r).eq_ignore_ascii_case(target)
                || path_of(r)
                    .file_name()
                    .and_then(|s| s.to_str())
                    .is_some_and(|n| n.eq_ignore_ascii_case(target))
        })
        .collect();
    match matches.len() {
        0 => {
            if let Ok(expected) = record_file_name(target)
                && let Some(corrupt) = errors.iter().find(|e| {
                    e.path
                        .as_deref()
                        .and_then(|p| Path::new(p).file_name())
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.eq_ignore_ascii_case(&expected))
                })
            {
                return Err(corrupt.clone());
            }
            Err(Error::new(
                not_found_code,
                "locate",
                format!("未找到匹配的 {kind_label}"),
            )
            .at(target))
        }
        1 => Ok(matches.remove(0)),
        _ => {
            let ids: Vec<_> = matches.iter().map(|m| id_of(m)).collect();
            Err(Error::new(
                "AMBIGUOUS_TARGET",
                "locate",
                format!(
                    "匹配到多个同名 {kind_label}，请改用 {id_field_label}：{}",
                    ids.join(", ")
                ),
            )
            .at(target))
        }
    }
}
