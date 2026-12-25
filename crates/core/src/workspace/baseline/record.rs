use crate::{
    CancelToken, Error, Result, operation_id,
    storage::platform::{
        Chain, Id, capabilities, child, local, name, names, publish, reject_link, reopen_owned,
        replace,
    },
    unsafe_path,
    workspace::{
        Mode, invalid, is_not_found, leaf,
        lifecycle::{RecordError, RecordState, path_eq},
        parent,
        profiles::BuildFacts,
        relative, write,
    },
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs::File,
    path::{Path, PathBuf},
};

fn baseline_record_version() -> u32 {
    1
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BaselineEntry {
    pub tasks: Vec<String>,
    pub path: String,
    pub(crate) id: Id,
    pub signature: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_count: Option<u64>,
    pub logical_bytes: u64,
    pub cloned_bytes: u64,
    pub written_bytes: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub workspace_junctions: Vec<(String, String)>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(in crate::workspace) struct BaselineRecord {
    #[serde(default = "baseline_record_version")]
    pub version: u32,
    pub baseline_id: String,
    #[serde(default)]
    pub name: Option<String>,
    pub path: PathBuf,
    pub id: Id,
    pub project: String,
    pub repo: PathBuf,
    pub main_repo: PathBuf,
    pub commit: String,
    #[serde(default)]
    pub tasks: Vec<String>,
    #[serde(default)]
    pub requested_mode: Option<Mode>,
    #[serde(default)]
    pub actual_mode: Option<Mode>,
    pub state: RecordState,
    #[serde(default)]
    pub entries: Vec<BaselineEntry>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub build_facts: BTreeMap<String, BuildFacts>,
    #[serde(default)]
    pub readonly_protected: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub immutability_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_stability_note: Option<String>,
    #[serde(default)]
    pub created_at_ms: Option<u64>,
    #[serde(default)]
    pub updated_at_ms: Option<u64>,
    #[serde(default)]
    pub last_error: Option<RecordError>,
}

impl BaselineRecord {
    pub(super) fn display_name(&self) -> &str {
        self.name.as_deref().unwrap_or_else(|| {
            self.path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(&self.baseline_id)
        })
    }
}

pub(in crate::workspace) fn baseline_record_file(baseline_id: &str) -> Result<String> {
    let file = format!("{baseline_id}.json");
    name(&file)?;
    Ok(file)
}

pub(super) fn save_baseline_record(
    records_dir: &File,
    rec: &BaselineRecord,
    overwrite: bool,
) -> Result<()> {
    let target = baseline_record_file(&rec.baseline_id)?;
    let tmp = format!(".bl-{}.tmp", operation_id());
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

pub(super) fn delete_baseline_record(records_dir: &File, baseline_id: &str) -> Result<bool> {
    let file = baseline_record_file(baseline_id)?;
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

pub(in crate::workspace) fn read_baseline_record(
    records_dir: &File,
    filename: &str,
) -> Result<BaselineRecord> {
    let f = child(records_dir, filename, None, true)?;
    reject_link(&f)?;
    let rec: BaselineRecord =
        serde_json::from_reader(f).map_err(|_| unsafe_path("Baseline 记录损坏"))?;
    let expected = baseline_record_file(&rec.baseline_id)?;
    if !expected.eq_ignore_ascii_case(filename) {
        return Err(unsafe_path("Baseline 记录名称与标识不匹配"));
    }
    name(&rec.project)?;
    if local(&rec.path)? != rec.path {
        return Err(unsafe_path("Baseline 记录路径无效"));
    }
    for entry in &rec.entries {
        relative(&entry.path)?;
    }
    Ok(rec)
}

pub(in crate::workspace) fn validate_baseline_path(
    path: &Path,
    root: &Path,
    project: &str,
) -> Result<()> {
    name(project)?;
    if leaf(path)?.eq_ignore_ascii_case(crate::MOUNT_NAME)
        || leaf(path)?.eq_ignore_ascii_case(".git")
    {
        return Err(unsafe_path("受管入口或元数据路径拒绝删除").at(path));
    }
    let managed = root.join("baselines").join(project);
    if !parent(path).ok().is_some_and(|p| path_eq(p, &managed)) {
        return Err(unsafe_path("Baseline 路径不在受管目录内，拒绝删除").at(path));
    }
    Ok(())
}

pub(super) struct RawBaselineRecords {
    pub(super) records_dir: Option<Chain>,
    pub(super) records: Vec<(String, BaselineRecord)>,
    pub(super) errors: Vec<Error>,
}

pub(super) fn load_raw_baseline_records(
    root: &Path,
    volume: &str,
    project_filter: Option<&str>,
    cancel: &CancelToken,
) -> Result<RawBaselineRecords> {
    let records_path = root.join("baseline-records");
    let records_dir = match Chain::open(&records_path) {
        Ok(c) => {
            if capabilities(c.last())?.volume != volume {
                return Err(
                    Error::new("VOLUME_MISMATCH", "probe", "Baseline 记录目录跨卷")
                        .at(&records_path),
                );
            }
            c
        }
        Err(e) if is_not_found(&e) => {
            return Ok(RawBaselineRecords {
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
        let rec = match read_baseline_record(records_dir.last(), &filename) {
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
            .unwrap_or(0)
            .cmp(&a.created_at_ms.unwrap_or(0))
            .then_with(|| a.baseline_id.cmp(&b.baseline_id))
    });
    Ok(RawBaselineRecords {
        records_dir: Some(records_dir),
        records,
        errors,
    })
}

pub(super) fn select_by_target<'a, T>(
    items: &'a [T],
    errors: &[Error],
    target: &str,
    id_of: impl Fn(&T) -> &str,
    name_of: impl Fn(&T) -> &str,
    path_of: impl Fn(&T) -> &Path,
) -> Result<&'a T> {
    if target.is_empty() {
        return Err(invalid("目标 Baseline 标识不能为空"));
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
            if let Ok(expected) = baseline_record_file(target)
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
            Err(Error::new("BASELINE_NOT_FOUND", "locate", "未找到匹配的 Baseline").at(target))
        }
        1 => Ok(matches.remove(0)),
        _ => {
            let ids: Vec<_> = matches.iter().map(|m| id_of(m)).collect();
            Err(Error::new(
                "AMBIGUOUS_TARGET",
                "locate",
                format!(
                    "匹配到多个同名 Baseline，请改用 baselineId：{}",
                    ids.join(", ")
                ),
            )
            .at(target))
        }
    }
}
