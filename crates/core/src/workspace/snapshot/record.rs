use super::{SNAPSHOT_FORMAT_VERSION, SnapshotManifest};
use crate::{
    CancelToken, Error, Result,
    storage::platform::{Chain, capabilities, local, name, names},
    unsafe_path,
    workspace::{
        git,
        immutable::record_io::{
            cleanup_empty_project_dir, delete_json_record, read_json_record, record_file_name,
            save_json_record, select_by_target, validate_managed_item_path,
        },
        is_not_found,
    },
};
use std::{
    fs::File,
    path::{Path, PathBuf},
};

pub(crate) const SNAPSHOT_DATA_BUCKET: &str = "snapshots";
pub(crate) const SNAPSHOT_RECORDS_DIR: &str = "snapshot-records";

pub(in crate::workspace) fn snapshot_record_file(snapshot_id: &str) -> Result<String> {
    record_file_name(snapshot_id)
}

pub(super) fn save_snapshot_manifest(
    records_dir: &File,
    manifest: &SnapshotManifest,
    overwrite: bool,
) -> Result<()> {
    save_json_record(
        records_dir,
        &manifest.snapshot_id,
        "snap",
        manifest,
        overwrite,
    )
}

pub(super) fn delete_snapshot_manifest(records_dir: &File, snapshot_id: &str) -> Result<bool> {
    delete_json_record(records_dir, snapshot_id)
}

pub(in crate::workspace) fn read_snapshot_manifest(
    records_dir: &File,
    filename: &str,
) -> Result<SnapshotManifest> {
    let rec: SnapshotManifest = read_json_record(records_dir, filename, "Snapshot")?;
    if rec.format_version == 0 || rec.format_version > SNAPSHOT_FORMAT_VERSION {
        return Err(unsafe_path(&format!(
            "不支持的 Snapshot 清单格式版本：{}",
            rec.format_version
        )));
    }
    let expected = snapshot_record_file(&rec.snapshot_id)?;
    if !expected.eq_ignore_ascii_case(filename) {
        return Err(unsafe_path("Snapshot 记录名称与标识不匹配"));
    }
    name(&rec.project)?;
    if local(&rec.path)? != rec.path {
        return Err(unsafe_path("Snapshot 记录路径无效"));
    }
    Ok(rec)
}

pub(in crate::workspace) fn validate_snapshot_path(
    path: &Path,
    root: &Path,
    project: &str,
) -> Result<()> {
    validate_managed_item_path(path, root, SNAPSHOT_DATA_BUCKET, project, "Snapshot")
}

pub(super) fn cleanup_empty_snapshot_project_dir(root: &Path, project: &str, volume: &str) {
    cleanup_empty_project_dir(root, SNAPSHOT_DATA_BUCKET, project, volume);
}

pub(super) struct RawSnapshotManifests {
    pub(super) records_dir: Option<Chain>,
    pub(super) records: Vec<(String, SnapshotManifest)>,
    pub(super) errors: Vec<Error>,
}

pub(super) fn load_raw_snapshot_manifests(
    root: &Path,
    volume: &str,
    project_filter: Option<&str>,
    cancel: &CancelToken,
) -> Result<RawSnapshotManifests> {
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
            return Ok(RawSnapshotManifests {
                records_dir: None,
                records: vec![],
                errors: vec![],
            });
        }
        Err(e) => return Err(e),
    };

    let mut files = names(records_dir.last(), cancel)?;
    files.sort();
    let mut records = vec![];
    let mut errors = vec![];
    for filename in files {
        cancel.check()?;
        if !filename.ends_with(".json") {
            continue;
        }
        let rec_path = records_path.join(&filename);
        let rec = match read_snapshot_manifest(records_dir.last(), &filename) {
            Ok(r) => r,
            Err(e) => {
                errors.push(e.stage("inspect").at(&rec_path));
                continue;
            }
        };
        if let Some(filter) = project_filter
            && rec.project != filter
        {
            continue;
        }
        records.push((filename, rec));
    }
    records.sort_by(|(_, a), (_, b)| {
        b.created_at_ms
            .cmp(&a.created_at_ms)
            .then_with(|| a.snapshot_id.cmp(&b.snapshot_id))
    });
    Ok(RawSnapshotManifests {
        records_dir: Some(records_dir),
        records,
        errors,
    })
}

pub(super) fn select_snapshot_by_target<'a, T>(
    items: &'a [T],
    errors: &[Error],
    target: &str,
    id_of: impl Fn(&T) -> &str,
    name_of: impl Fn(&T) -> &str,
    path_of: impl Fn(&T) -> &Path,
) -> Result<&'a T> {
    select_by_target(
        items,
        errors,
        target,
        "Snapshot",
        "snapshotId",
        "SNAPSHOT_NOT_FOUND",
        id_of,
        name_of,
        path_of,
    )
}

/// 生成用于保活 Git Snapshot 提交对象的受管隐藏引用名。
pub(super) fn git_keep_ref_name(snapshot_id: &str) -> Result<String> {
    name(snapshot_id)?;
    Ok(format!("refs/yugfs/snapshots/{snapshot_id}"))
}

/// 在主仓库创建受管隐藏引用，确保 `git gc` 不会回收 Snapshot 依赖的提交与对象。
pub(super) fn pin_git_commit(main_repo: &Path, snapshot_id: &str, commit: &str) -> Result<String> {
    let refname = git_keep_ref_name(snapshot_id)?;
    git::git(
        main_repo,
        &["update-ref", "--no-deref", &refname, commit, ""],
    )?;
    Ok(refname)
}

/// 删除受管隐藏引用（幂等：若引用或主仓库已不存在则返回 `Ok(false)`）。
pub(super) fn unpin_git_commit(
    main_repo: Option<&PathBuf>,
    keep_ref: Option<&str>,
    snapshot_id: &str,
    expected: Option<&str>,
) -> Result<bool> {
    let (Some(repo), Some(refname)) = (main_repo, keep_ref) else {
        return Ok(false);
    };
    if refname != git_keep_ref_name(snapshot_id)? {
        return Err(unsafe_path("拒绝删除非受管 Snapshot Git 引用"));
    }
    if !repo.exists() {
        return Ok(false);
    }
    let expected = expected.ok_or_else(|| unsafe_path("缺少 Snapshot 原始提交"))?;
    let current = git::git(
        repo,
        &[
            "for-each-ref",
            "--format=%(refname) %(objectname) %(symref)",
            refname,
        ],
    )?;
    if current.is_empty() {
        return Ok(false);
    }
    if current.trim_end() != format!("{refname} {expected}") {
        return Err(unsafe_path("Snapshot 保活引用已变化，拒绝删除"));
    }
    git::git(repo, &["update-ref", "--no-deref", "-d", refname, expected])?;
    Ok(true)
}
