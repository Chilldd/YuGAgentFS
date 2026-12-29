use super::super::{git::RepoRef, *};
use std::{
    collections::BTreeMap,
    time::{SystemTime, UNIX_EPOCH},
};

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum RecordState {
    Creating,
    Ready,
    Failed,
    Cancelled,
    Removing,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RecordError {
    pub code: String,
    pub stage: String,
    pub message: String,
}

impl From<&Error> for RecordError {
    fn from(e: &Error) -> Self {
        Self {
            code: e.code.to_owned(),
            stage: e.stage.to_owned(),
            message: e.message.clone(),
        }
    }
}

fn record_version() -> u32 {
    1
}

fn default_true() -> bool {
    true
}

pub(in crate::workspace) fn dir_project_key(path: &Path) -> Result<String> {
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

pub(in crate::workspace) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WorkspaceRecord {
    #[serde(default = "record_version")]
    pub version: u32,
    pub workspace_id: String,
    #[serde(default)]
    pub name: Option<String>,
    pub path: PathBuf,
    pub id: Id,
    #[serde(default)]
    pub project: Option<String>,
    pub repo: PathBuf,
    #[serde(default)]
    pub main_repo: Option<PathBuf>,
    pub commit: String,
    #[serde(default)]
    pub branch: Option<String>,
    #[serde(default)]
    pub branch_created: bool,
    #[serde(default)]
    pub requested_mode: Option<Mode>,
    #[serde(default)]
    pub actual_mode: Option<Mode>,
    #[serde(default)]
    pub clone_supported: Option<bool>,
    #[serde(default)]
    pub clone_verified: Option<bool>,
    #[serde(default)]
    pub cloned_bytes: Option<u64>,
    #[serde(default)]
    pub copied_bytes: Option<u64>,
    #[serde(default)]
    pub baseline_id: Option<String>,
    #[serde(default)]
    pub state: Option<RecordState>,
    #[serde(default)]
    pub directory_created: bool,
    #[serde(default)]
    pub workspace_created: bool,
    #[serde(default)]
    pub source_ready: bool,
    #[serde(default)]
    pub cache_complete: bool,
    #[serde(default)]
    pub created_at_ms: Option<u64>,
    #[serde(default)]
    pub updated_at_ms: Option<u64>,
    #[serde(default)]
    pub last_error: Option<RecordError>,
    #[serde(default)]
    pub managed_cache_paths: Vec<String>,
    #[serde(default)]
    pub managed_cache_ids: BTreeMap<String, Id>,
    #[serde(default = "default_true")]
    pub is_git_repo: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub derive_source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stats_summary: Option<crate::stats::OperationStats>,
}

pub(in crate::workspace) fn normalize_rel_path(rel: &str) -> String {
    rel.replace('\\', "/").trim_matches('/').to_owned()
}

pub(super) fn record_file_name(workspace_id: &str) -> Result<String> {
    let file = format!("{workspace_id}.json");
    name(&file)?;
    Ok(file)
}

pub(in crate::workspace) fn save_record(
    records_dir: &File,
    rec: &WorkspaceRecord,
    overwrite: bool,
) -> Result<()> {
    let target = record_file_name(&rec.workspace_id)?;
    let tmp = format!(".rec-{}.tmp", operation_id());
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

pub(super) fn read_record(records_dir: &File, filename: &str) -> Result<WorkspaceRecord> {
    let f = child(records_dir, filename, None, true)?;
    reject_link(&f)?;
    let rec: WorkspaceRecord =
        serde_json::from_reader(f).map_err(|_| unsafe_path("工作空间记录损坏"))?;
    let expected = record_file_name(&rec.workspace_id)?;
    if !expected.eq_ignore_ascii_case(filename) {
        return Err(unsafe_path("工作空间记录名称与标识不匹配"));
    }
    if local(&rec.path)? != rec.path {
        return Err(unsafe_path("工作空间记录路径无效"));
    }
    Ok(rec)
}

pub(super) fn delete_record_file(records_dir: &File, workspace_id: &str) -> Result<bool> {
    let file = record_file_name(workspace_id)?;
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

pub(in crate::workspace) fn path_eq(a: &Path, b: &Path) -> bool {
    crate::storage::platform::paths_equal(a, b)
}

pub(crate) struct Scope {
    pub volume: String,
    pub project_filter: Option<String>,
    pub management: Option<Initialization>,
}

/// 去重分析入口与工作空间记录的授权判定结果。
pub(crate) struct DedupAuthorization {
    pub authorized: bool,
    pub skip_reason: Option<&'static str>,
    pub detail: Option<String>,
}

pub(super) fn management_for_volume(volume: &str) -> Result<Option<Initialization>> {
    let Some(r) = registration(volume)? else {
        return Ok(None);
    };
    let pin = same(&r.root, volume)?;
    if id(pin.last())? != r.id {
        return Err(unsafe_path("管理根身份改变").at(&r.root));
    }
    Ok(Some(Initialization {
        volume: volume.to_owned(),
        root: r.root,
        needs_init: false,
        initialized: true,
    }))
}

pub(in crate::workspace) fn resolve_scope(repo: &Path, all: bool) -> Result<Scope> {
    let (volume, project_filter) = match RepoRef::load(repo) {
        Ok(r) => {
            let v = capabilities(Chain::open(&r.main)?.last())?.volume;
            if registration(&v)?.is_none() {
                volume_of(&r.main)?;
            }
            same(&r.path, &v)?;
            (v, if all { None } else { Some(r.key) })
        }
        Err(_) => {
            let p = local(repo)?;
            let v = volume_of(&p)?;
            let filter = if all {
                None
            } else {
                Some(dir_project_key(&p)?)
            };
            (v, filter)
        }
    };
    let management = match registration(&volume)? {
        Some(r) => {
            let pin = same(&r.root, &volume)?;
            if id(pin.last())? != r.id {
                return Err(unsafe_path("管理根身份改变").at(&r.root));
            }
            Some(Initialization {
                volume: volume.clone(),
                root: r.root,
                needs_init: false,
                initialized: true,
            })
        }
        None => None,
    };
    Ok(Scope {
        volume,
        project_filter,
        management,
    })
}

pub(super) fn load_all_raw_records(
    root: &Path,
    volume: &str,
    cancel: &CancelToken,
) -> Result<Vec<WorkspaceRecord>> {
    let records_path = root.join("records");
    let records_dir = match Chain::open(&records_path) {
        Ok(c) => {
            if capabilities(c.last())?.volume != volume {
                return Err(
                    Error::new("VOLUME_MISMATCH", "probe", "记录目录跨卷").at(&records_path)
                );
            }
            c
        }
        Err(e) if is_not_found(&e) => return Ok(vec![]),
        Err(e) => return Err(e),
    };

    let mut files = names(records_dir.last(), cancel)?;
    files.sort();
    let mut records = vec![];
    for filename in files {
        cancel.check()?;
        if !filename.ends_with(".json") {
            continue;
        }
        if let Ok(rec) = read_record(records_dir.last(), &filename) {
            records.push(rec);
        }
    }
    Ok(records)
}

pub(super) fn check_nested_workspaces(
    all_records: &[WorkspaceRecord],
    target_id: &str,
    target_path: &Path,
    target_dir_id: Option<&Id>,
) -> Result<()> {
    let target_chain = if target_dir_id.is_some() {
        Chain::open(target_path).ok()
    } else {
        None
    };

    for other in all_records {
        if other.workspace_id == target_id {
            continue;
        }
        if overlaps(&other.path, target_path) {
            return Err(unsafe_path(&format!(
                "目标工作空间与已登记工作空间 {} 存在路径重叠或嵌套，拒绝删除",
                other.workspace_id
            ))
            .at(target_path));
        }
        if let Some(tid) = target_dir_id {
            if other.id == *tid {
                return Err(unsafe_path(&format!(
                    "目标工作空间目录身份与已登记工作空间 {} 冲突，拒绝删除",
                    other.workspace_id
                ))
                .at(target_path));
            }
            if target_chain
                .as_ref()
                .is_some_and(|c| c.ids.contains(&other.id))
                || Chain::open(&other.path)
                    .ok()
                    .is_some_and(|c| c.ids.contains(tid))
            {
                return Err(unsafe_path(&format!(
                    "目标工作空间与已登记工作空间 {} 存在目录祖先嵌套关系，拒绝删除",
                    other.workspace_id
                ))
                .at(target_path));
            }
        }
    }
    Ok(())
}
