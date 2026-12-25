use super::{
    BaselineInfoOptions,
    lock::BaselineLock,
    record::{
        BaselineEntry, BaselineRecord, baseline_record_file, load_raw_baseline_records,
        read_baseline_record, select_by_target,
    },
};
use crate::{
    CancelToken, Error, Result,
    storage::platform::{
        Id, TreeContentDigest, final_path, hash_tree_contents_verified, id,
        set_tree_readonly_verified,
    },
    workspace::{lifecycle::resolve_scope, relative, same},
};
use serde::{Deserialize, Serialize};
use std::{fs::File, path::Path};

/// 单个 Baseline 缓存条目的深度完整性校验结果。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct BaselineIntegrityEntry {
    pub path: String,
    pub ok: bool,
    pub identity_matched: bool,
    pub content_verified: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actual_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_file_count: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actual_file_count: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Baseline 深度内容完整性校验报告。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct BaselineIntegrityReport {
    pub baseline_id: String,
    pub intact: bool,
    pub legacy_digest_missing: bool,
    pub entries: Vec<BaselineIntegrityEntry>,
    pub warnings: Vec<String>,
}

/// 为已冻结 Baseline 条目内的普通文件设置 OS 只读属性（防普通误写，不替代 OS 权限隔离）。
pub(super) fn protect_entry_readonly(
    dir: &File,
    expected: &Id,
    cancel: &CancelToken,
) -> Result<()> {
    set_tree_readonly_verified(dir, expected, true, cancel)
}

/// 计算已冻结 Baseline 条目的流式 SHA-256 树内容完整性摘要。
pub(super) fn compute_entry_content_digest(
    dir: &File,
    expected: &Id,
    root_final: &str,
    allow_internal_junctions: bool,
    cancel: &CancelToken,
) -> Result<TreeContentDigest> {
    hash_tree_contents_verified(
        dir,
        expected,
        Some(root_final),
        allow_internal_junctions,
        cancel,
    )
}

fn entry_allows_internal_junctions(rec: &BaselineRecord, entry: &BaselineEntry) -> bool {
    if !entry.workspace_junctions.is_empty() {
        return true;
    }
    entry.tasks.iter().any(|task| {
        rec.build_facts.get(task).is_some_and(|f| {
            f.stack.as_deref() == Some("pnpm") || f.tool.as_deref() == Some("pnpm")
        })
    })
}

fn tampered_details(report: &BaselineIntegrityReport) -> String {
    let mut details: Vec<String> = report
        .entries
        .iter()
        .filter(|e| !e.ok)
        .map(|e| {
            format!(
                "{}: {}",
                e.path,
                e.reason.as_deref().unwrap_or("完整性校验失败")
            )
        })
        .collect();
    if details.is_empty() {
        details.extend(report.warnings.iter().cloned());
    }
    details.join("；")
}

/// 在已持有读锁或受控只读上下文下，对 Baseline 目录及各缓存条目执行深度内容完整性校验
/// （核验目录身份、流式 SHA-256 内容摘要与文件数；旧版无摘要记录给出显式警告）。
pub(super) fn verify_baseline_record_integrity(
    rec: &BaselineRecord,
    volume: &str,
    only_paths: Option<&[String]>,
    cancel: &CancelToken,
) -> Result<BaselineIntegrityReport> {
    cancel.check()?;
    let mut warnings = vec![];
    let mut entry_reports = Vec::new();
    let mut legacy_digest_missing = false;

    let root_chain = match same(&rec.path, volume) {
        Ok(c) => c,
        Err(e) => {
            return Ok(BaselineIntegrityReport {
                baseline_id: rec.baseline_id.clone(),
                intact: false,
                legacy_digest_missing: false,
                entries: vec![],
                warnings: vec![format!("无法安全打开 Baseline 根目录：{}", e.message)],
            });
        }
    };
    let root_is_dir = root_chain
        .last()
        .metadata()
        .map(|m| m.is_dir())
        .unwrap_or(false);
    if !root_is_dir || id(root_chain.last())? != rec.id {
        return Ok(BaselineIntegrityReport {
            baseline_id: rec.baseline_id.clone(),
            intact: false,
            legacy_digest_missing: false,
            entries: vec![],
            warnings: vec!["Baseline 根目录身份或类型与登记记录不符".into()],
        });
    }
    let root_final = final_path(root_chain.last())?;

    if rec.entries.is_empty() {
        return Ok(BaselineIntegrityReport {
            baseline_id: rec.baseline_id.clone(),
            intact: false,
            legacy_digest_missing: false,
            entries: vec![],
            warnings: vec!["Baseline 未包含任何缓存条目".into()],
        });
    }

    for entry in &rec.entries {
        cancel.check()?;
        if let Some(filter) = only_paths
            && !filter.iter().any(|p| p.eq_ignore_ascii_case(&entry.path))
        {
            continue;
        }
        if let Err(e) = relative(&entry.path) {
            entry_reports.push(BaselineIntegrityEntry {
                path: entry.path.clone(),
                ok: false,
                identity_matched: false,
                content_verified: false,
                expected_digest: entry.content_digest.clone(),
                actual_digest: None,
                expected_file_count: entry.file_count,
                actual_file_count: None,
                reason: Some(format!("条目路径非法：{}", e.message)),
            });
            continue;
        }

        let entry_path = rec.path.join(&entry.path);
        let entry_chain = match same(&entry_path, volume) {
            Ok(c) => c,
            Err(e) => {
                entry_reports.push(BaselineIntegrityEntry {
                    path: entry.path.clone(),
                    ok: false,
                    identity_matched: false,
                    content_verified: false,
                    expected_digest: entry.content_digest.clone(),
                    actual_digest: None,
                    expected_file_count: entry.file_count,
                    actual_file_count: None,
                    reason: Some(format!("缓存条目缺失或无法安全打开：{}", e.message)),
                });
                continue;
            }
        };

        let identity_matched = entry_chain.ids.contains(&rec.id)
            && entry_chain
                .last()
                .metadata()
                .map(|m| m.is_dir())
                .unwrap_or(false)
            && id(entry_chain.last()).is_ok_and(|actual| actual == entry.id);

        if !identity_matched {
            entry_reports.push(BaselineIntegrityEntry {
                path: entry.path.clone(),
                ok: false,
                identity_matched: false,
                content_verified: false,
                expected_digest: entry.content_digest.clone(),
                actual_digest: None,
                expected_file_count: entry.file_count,
                actual_file_count: None,
                reason: Some("缓存条目目录身份与 Baseline 登记不符".into()),
            });
            continue;
        }

        let Some(expected_digest) = entry.content_digest.as_deref() else {
            legacy_digest_missing = true;
            warnings.push(format!(
                "Baseline 条目 {} 为旧版记录，缺少内容哈希摘要，仅完成目录身份与元数据核验",
                entry.path
            ));
            entry_reports.push(BaselineIntegrityEntry {
                path: entry.path.clone(),
                ok: true,
                identity_matched: true,
                content_verified: false,
                expected_digest: None,
                actual_digest: None,
                expected_file_count: entry.file_count,
                actual_file_count: None,
                reason: None,
            });
            continue;
        };

        let allow_junctions = entry_allows_internal_junctions(rec, entry);
        match compute_entry_content_digest(
            entry_chain.last(),
            &entry.id,
            &root_final,
            allow_junctions,
            cancel,
        ) {
            Ok(actual) => {
                let digest_ok = actual.digest == expected_digest;
                let count_ok = entry
                    .file_count
                    .is_none_or(|expected_count| expected_count == actual.file_count);
                let ok = digest_ok && count_ok;
                let reason = if ok {
                    None
                } else if !digest_ok {
                    Some("条目文件内容 SHA-256 摘要与发布清单不匹配，检测到外部篡改".into())
                } else {
                    Some(format!(
                        "条目文件数量与发布清单不匹配（预期 {:?}，实际 {}）",
                        entry.file_count, actual.file_count
                    ))
                };
                entry_reports.push(BaselineIntegrityEntry {
                    path: entry.path.clone(),
                    ok,
                    identity_matched: true,
                    content_verified: true,
                    expected_digest: Some(expected_digest.to_owned()),
                    actual_digest: Some(actual.digest),
                    expected_file_count: entry.file_count,
                    actual_file_count: Some(actual.file_count),
                    reason,
                });
            }
            Err(e) => {
                entry_reports.push(BaselineIntegrityEntry {
                    path: entry.path.clone(),
                    ok: false,
                    identity_matched: true,
                    content_verified: true,
                    expected_digest: Some(expected_digest.to_owned()),
                    actual_digest: None,
                    expected_file_count: entry.file_count,
                    actual_file_count: None,
                    reason: Some(format!("条目内容完整性校验失败：{}", e.message)),
                });
            }
        }
    }

    let intact = !entry_reports.is_empty() && entry_reports.iter().all(|e| e.ok);
    Ok(BaselineIntegrityReport {
        baseline_id: rec.baseline_id.clone(),
        intact,
        legacy_digest_missing,
        entries: entry_reports,
        warnings,
    })
}

/// 强制校验 Baseline 内容完整性；若发现外部篡改，返回明确的 `BASELINE_TAMPERED` 错误，绝不静默使用。
pub(in crate::workspace) fn ensure_baseline_integrity(
    rec: &BaselineRecord,
    volume: &str,
    only_paths: Option<&[String]>,
    cancel: &CancelToken,
) -> Result<Vec<String>> {
    let report = verify_baseline_record_integrity(rec, volume, only_paths, cancel)?;
    if !report.intact {
        let mut err = Error::new(
            "BASELINE_TAMPERED",
            "verify",
            format!(
                "检测到受管 Baseline 已被外部篡改，拒绝使用（{}）",
                tampered_details(&report)
            ),
        )
        .at(&rec.path);
        err.data = Some(Box::new(serde_json::json!(report)));
        return Err(err);
    }
    Ok(report.warnings)
}

pub fn verify_baseline_integrity(opts: &BaselineInfoOptions) -> Result<BaselineIntegrityReport> {
    let scope = resolve_scope(&opts.repo, opts.all)?;
    let mgmt = scope.management.ok_or_else(|| {
        Error::new(
            "BASELINE_NOT_FOUND",
            "locate",
            "当前卷尚未初始化工作空间管理根",
        )
    })?;
    verify_baseline_integrity_in_root(
        &mgmt.root,
        &scope.volume,
        scope.project_filter.as_deref(),
        &opts.target,
        &CancelToken::default(),
    )
}

pub(super) fn verify_baseline_integrity_in_root(
    root: &Path,
    volume: &str,
    project_filter: Option<&str>,
    target: &str,
    cancel: &CancelToken,
) -> Result<BaselineIntegrityReport> {
    let raw = load_raw_baseline_records(root, volume, project_filter, cancel)?;
    let (_, found) = select_by_target(
        &raw.records,
        &raw.errors,
        target,
        |(_, r)| &r.baseline_id,
        |(_, r)| r.display_name(),
        |(_, r)| &r.path,
    )?;
    let records_chain = same(&root.join("baseline-records"), volume)?;
    let Some(_read_lock) = BaselineLock::try_shared(records_chain.last(), &found.baseline_id)?
    else {
        return Err(
            Error::new("BASELINE_IN_USE", "verify", "Baseline 正在被创建或清理").at(&found.path),
        );
    };
    let fname = baseline_record_file(&found.baseline_id)?;
    let fresh_rec = read_baseline_record(records_chain.last(), &fname)?;
    let report = verify_baseline_record_integrity(&fresh_rec, volume, None, cancel)?;
    if !report.intact {
        let mut err = Error::new(
            "BASELINE_TAMPERED",
            "verify",
            format!(
                "检测到受管 Baseline 已被外部篡改（{}）",
                tampered_details(&report)
            ),
        )
        .at(&fresh_rec.path);
        err.data = Some(Box::new(serde_json::json!(report)));
        return Err(err);
    }
    Ok(report)
}
