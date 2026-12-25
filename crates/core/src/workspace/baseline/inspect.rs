use super::{
    BaselineInfo, BaselineInfoOptions, BaselineList, BaselineListOptions, BaselineStatus,
    integrity::verify_baseline_record_integrity,
    lock::BaselineLock,
    record::{
        BaselineRecord, baseline_record_file, load_raw_baseline_records, read_baseline_record,
        select_by_target,
    },
};
use crate::{
    CancelToken, Error, Result,
    storage::platform::{Chain, capabilities, id},
    workspace::{
        Initialization, is_not_found,
        lifecycle::{RecordState, resolve_scope},
        relative, same,
    },
};
use std::{fs::File, path::Path};

pub(in crate::workspace) struct LoadedBaseline {
    pub(in crate::workspace) raw: BaselineRecord,
    pub(in crate::workspace) info: BaselineInfo,
}

pub(in crate::workspace) fn load_all_baselines(
    root: &Path,
    volume: &str,
    project_filter: Option<&str>,
    cancel: &CancelToken,
) -> Result<(Vec<LoadedBaseline>, Vec<Error>)> {
    let raw = load_raw_baseline_records(root, volume, project_filter, cancel)?;
    let Some(records_dir) = raw.records_dir else {
        return Ok((vec![], raw.errors));
    };

    let mut loaded = vec![];
    for (filename, mut rec) in raw.records {
        cancel.check()?;
        // 若读到非 Ready 状态且当前无写锁，重读一次磁盘以避开并发 create 刚完成的瞬态窗口。
        let mut info = inspect_baseline(&rec, volume, Some(records_dir.last()));
        if rec.state != RecordState::Ready
            && !info.active
            && let Ok(reread) = read_baseline_record(records_dir.last(), &filename)
        {
            rec = reread;
            info = inspect_baseline(&rec, volume, Some(records_dir.last()));
        }
        loaded.push(LoadedBaseline { raw: rec, info });
    }
    loaded.sort_by(|a, b| {
        b.info
            .created_at_ms
            .unwrap_or(0)
            .cmp(&a.info.created_at_ms.unwrap_or(0))
            .then_with(|| a.info.baseline_id.cmp(&b.info.baseline_id))
    });
    Ok((loaded, raw.errors))
}

pub(in crate::workspace) fn inspect_baseline(
    rec: &BaselineRecord,
    volume: &str,
    records_dir_for_probe: Option<&File>,
) -> BaselineInfo {
    let mut warnings = vec![];
    let active = match records_dir_for_probe {
        None => false,
        Some(dir) => match BaselineLock::is_write_locked(dir, &rec.baseline_id) {
            Ok(locked) => locked,
            Err(e) => {
                warnings.push(format!("无法检测 Baseline 锁状态：{}", e.message));
                true
            }
        },
    };

    let (directory_exists, identity_matched) = match Chain::open(&rec.path) {
        Ok(chain) => {
            let same_vol = capabilities(chain.last())
                .map(|c| c.volume == volume)
                .unwrap_or(false);
            let is_dir = chain.last().metadata().map(|m| m.is_dir()).unwrap_or(false);
            let matched = same_vol
                && is_dir
                && id(chain.last())
                    .map(|actual| actual == rec.id)
                    .unwrap_or(false);
            if !matched {
                warnings.push("Baseline 目录身份或类型与登记不符，已禁止自动修改".into());
            }
            (true, matched)
        }
        Err(e) if is_not_found(&e) => (false, false),
        Err(e) => {
            warnings.push(format!("无法安全打开 Baseline 目录：{}", e.message));
            (true, false)
        }
    };

    let mut entries_intact = directory_exists && identity_matched && !rec.entries.is_empty();
    if entries_intact {
        for entry in &rec.entries {
            let p = rec.path.join(&entry.path);
            let ok = relative(&entry.path).is_ok()
                && match Chain::open(&p) {
                    Ok(c) => {
                        c.ids.contains(&rec.id)
                            && capabilities(c.last())
                                .map(|cap| cap.volume == volume)
                                .unwrap_or(false)
                            && c.last().metadata().map(|m| m.is_dir()).unwrap_or(false)
                            && id(c.last()).map(|i| i == entry.id).unwrap_or(false)
                    }
                    Err(_) => false,
                };
            if !ok {
                entries_intact = false;
                warnings.push(format!("Baseline 缓存条目缺失或身份变化：{}", entry.path));
            }
        }
    }

    let status = if active {
        BaselineStatus::InProgress
    } else if directory_exists && !identity_matched {
        BaselineStatus::IdentityMismatch
    } else {
        match rec.state {
            RecordState::Creating
            | RecordState::Failed
            | RecordState::Cancelled
            | RecordState::Removing => BaselineStatus::Incomplete,
            RecordState::Ready => {
                if !directory_exists {
                    BaselineStatus::Missing
                } else if !entries_intact {
                    BaselineStatus::Incomplete
                } else {
                    BaselineStatus::Ready
                }
            }
        }
    };

    let prunable = matches!(status, BaselineStatus::Incomplete | BaselineStatus::Missing);
    let name = rec.display_name().to_owned();
    let total_logical_bytes = rec.entries.iter().map(|e| e.logical_bytes).sum();
    let total_cloned_bytes = rec.entries.iter().map(|e| e.cloned_bytes).sum();
    let total_written_bytes = rec.entries.iter().map(|e| e.written_bytes).sum();

    BaselineInfo {
        baseline_id: rec.baseline_id.clone(),
        name,
        path: rec.path.clone(),
        project: rec.project.clone(),
        repo: rec.repo.clone(),
        main_repo: rec.main_repo.clone(),
        commit: rec.commit.clone(),
        tasks: rec.tasks.clone(),
        requested_mode: rec.requested_mode,
        actual_mode: rec.actual_mode,
        record_state: rec.state,
        status,
        active,
        directory_exists,
        identity_matched,
        entries_intact,
        integrity_verified: None,
        integrity: None,
        readonly_protected: rec.readonly_protected,
        immutability_mode: rec.immutability_mode.clone(),
        source_stability_note: rec.source_stability_note.clone(),
        entries: rec.entries.clone(),
        build_facts: rec.build_facts.clone(),
        total_logical_bytes,
        total_cloned_bytes,
        total_written_bytes,
        prunable,
        created_at_ms: rec.created_at_ms,
        updated_at_ms: rec.updated_at_ms,
        last_error: rec.last_error.clone(),
        warnings,
    }
}

pub(in crate::workspace) fn select_baseline<'a>(
    records: &'a [LoadedBaseline],
    errors: &[Error],
    target: &str,
) -> Result<&'a LoadedBaseline> {
    select_by_target(
        records,
        errors,
        target,
        |r| &r.info.baseline_id,
        |r| &r.info.name,
        |r| &r.info.path,
    )
}

pub fn list_baselines(opts: &BaselineListOptions) -> Result<BaselineList> {
    let scope = resolve_scope(&opts.repo, opts.all)?;
    let Some(mgmt) = scope.management else {
        return Ok(BaselineList {
            management: None,
            project: scope.project_filter,
            baselines: vec![],
            errors: vec![],
        });
    };
    let root = mgmt.root.clone();
    list_baselines_in_root(
        &root,
        &scope.volume,
        scope.project_filter.as_deref(),
        Some(mgmt),
    )
}

pub(super) fn list_baselines_in_root(
    root: &Path,
    volume: &str,
    project_filter: Option<&str>,
    management: Option<Initialization>,
) -> Result<BaselineList> {
    let (loaded, errors) =
        load_all_baselines(root, volume, project_filter, &CancelToken::default())?;
    Ok(BaselineList {
        management,
        project: project_filter.map(str::to_owned),
        baselines: loaded.into_iter().map(|r| r.info).collect(),
        errors,
    })
}

pub fn baseline_info(opts: &BaselineInfoOptions) -> Result<BaselineInfo> {
    let scope = resolve_scope(&opts.repo, opts.all)?;
    let mgmt = scope.management.ok_or_else(|| {
        Error::new(
            "BASELINE_NOT_FOUND",
            "locate",
            "当前卷尚未初始化工作空间管理根",
        )
    })?;
    baseline_info_in_root_verified(
        &mgmt.root,
        &scope.volume,
        scope.project_filter.as_deref(),
        &opts.target,
        opts.verify,
    )
}

#[cfg(test)]
pub(super) fn baseline_info_in_root(
    root: &Path,
    volume: &str,
    project_filter: Option<&str>,
    target: &str,
) -> Result<BaselineInfo> {
    baseline_info_in_root_verified(root, volume, project_filter, target, false)
}

pub(super) fn baseline_info_in_root_verified(
    root: &Path,
    volume: &str,
    project_filter: Option<&str>,
    target: &str,
    verify: bool,
) -> Result<BaselineInfo> {
    let cancel = CancelToken::default();
    let (loaded, errors) = load_all_baselines(root, volume, project_filter, &cancel)?;
    let found = select_baseline(&loaded, &errors, target)?;
    let mut info = found.info.clone();
    if !verify || info.status != BaselineStatus::Ready {
        return Ok(info);
    }
    let records_chain = same(&root.join("baseline-records"), volume)?;
    let Some(_read_lock) = BaselineLock::try_shared(records_chain.last(), &found.raw.baseline_id)?
    else {
        info.status = BaselineStatus::InProgress;
        info.active = true;
        info.warnings
            .push("Baseline 正在被创建或清理，无法执行深度内容完整性校验".into());
        return Ok(info);
    };
    let fname = baseline_record_file(&found.raw.baseline_id)?;
    let fresh_rec = read_baseline_record(records_chain.last(), &fname)?;
    let report = verify_baseline_record_integrity(&fresh_rec, volume, None, &cancel)?;
    info.warnings.extend(report.warnings.iter().cloned());
    info.integrity_verified = Some(report.intact);
    if !report.intact {
        info.status = BaselineStatus::Tampered;
        info.entries_intact = false;
        info.prunable = false;
        for entry in report.entries.iter().filter(|e| !e.ok) {
            info.warnings.push(format!(
                "Baseline 条目 {} 完整性校验失败：{}",
                entry.path,
                entry.reason.as_deref().unwrap_or("检测到外部篡改")
            ));
        }
    }
    info.integrity = Some(report);
    Ok(info)
}
