use crate::{
    CancelToken, Error, Result,
    storage::platform::{Chain, Id, capabilities, local, name, names},
    unsafe_path,
    workspace::{
        Mode,
        immutable::record_io::{
            delete_json_record, read_json_record, record_file_name, save_json_record,
            select_by_target as immutable_select_by_target, validate_managed_item_path,
        },
        is_not_found,
        lifecycle::{RecordError, RecordState},
        profiles::BuildFacts,
        relative,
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
    record_file_name(baseline_id)
}

pub(super) fn save_baseline_record(
    records_dir: &File,
    rec: &BaselineRecord,
    overwrite: bool,
) -> Result<()> {
    save_json_record(records_dir, &rec.baseline_id, "bl", rec, overwrite)
}

pub(super) fn delete_baseline_record(records_dir: &File, baseline_id: &str) -> Result<bool> {
    delete_json_record(records_dir, baseline_id)
}

pub(in crate::workspace) fn read_baseline_record(
    records_dir: &File,
    filename: &str,
) -> Result<BaselineRecord> {
    let rec: BaselineRecord = read_json_record(records_dir, filename, "Baseline")?;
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
    validate_managed_item_path(path, root, "baselines", project, "Baseline")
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
    immutable_select_by_target(
        items,
        errors,
        target,
        "Baseline",
        "baselineId",
        "BASELINE_NOT_FOUND",
        id_of,
        name_of,
        path_of,
    )
}
