use super::{
    BaselineStatus,
    inspect::{inspect_baseline, load_all_baselines, select_baseline},
    integrity::ensure_baseline_integrity,
    lock::BaselineLock,
    record::{
        BaselineEntry, BaselineRecord, baseline_record_file, read_baseline_record,
        validate_baseline_path,
    },
};
use crate::{
    CancelToken, Error, Result,
    storage::platform::{Chain, Id, capabilities},
    unsafe_path,
    workspace::{Initialization, is_not_found, profiles::BuildFacts},
};
use std::{
    collections::{BTreeMap, HashMap},
    path::PathBuf,
};

#[derive(Debug)]
pub(in crate::workspace) struct ResolvedBaseline {
    pub baseline_id: String,
    pub commit: String,
    pub root: PathBuf,
    pub root_id: Id,
    pub tasks: Vec<String>,
    pub entries: HashMap<String, BaselineEntry>,
    pub build_facts: BTreeMap<String, BuildFacts>,
    pub warnings: Vec<String>,
    pub _read_lock: BaselineLock,
}

pub(in crate::workspace) fn has_entry_path(rec: &BaselineRecord, path: &str) -> bool {
    rec.entries
        .iter()
        .any(|e| e.path.eq_ignore_ascii_case(path))
}

pub(in crate::workspace) fn resolve_for_workspace(
    mgmt: &Initialization,
    project: &str,
    commit: &str,
    explicit: Option<&str>,
    expected_paths: &[String],
    required_paths: &[String],
    cancel: &CancelToken,
) -> Result<Option<ResolvedBaseline>> {
    let root = &mgmt.root;
    let volume = mgmt.volume.as_str();
    let (loaded, errors) = load_all_baselines(root, volume, Some(project), cancel)?;
    if loaded.is_empty() && explicit.is_none() {
        return Ok(None);
    }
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
            if let Some(target) = explicit {
                return Err(
                    Error::new("BASELINE_NOT_FOUND", "locate", "未找到匹配的 Baseline").at(target),
                );
            }
            return Ok(None);
        }
        Err(e) => return Err(e),
    };

    if let Some(target) = explicit {
        let found = select_baseline(&loaded, &errors, target)?;
        let Some(read_lock) = BaselineLock::try_shared(records_dir.last(), &found.raw.baseline_id)?
        else {
            return Err(
                Error::new("BASELINE_IN_USE", "plan", "指定 Baseline 正在被创建或清理")
                    .at(&found.info.path),
            );
        };
        let fname = baseline_record_file(&found.raw.baseline_id)?;
        let fresh_rec = match read_baseline_record(records_dir.last(), &fname) {
            Ok(r) => r,
            Err(e) if is_not_found(&e) => {
                return Err(
                    Error::new("BASELINE_NOT_FOUND", "locate", "指定 Baseline 已被移除").at(target),
                );
            }
            Err(e) => return Err(e),
        };
        if fresh_rec.project != project {
            return Err(unsafe_path("指定 Baseline 不属于当前仓库").at(&fresh_rec.path));
        }
        validate_baseline_path(&fresh_rec.path, root, project)?;
        let fresh_info = inspect_baseline(&fresh_rec, volume, None);
        if fresh_info.status != BaselineStatus::Ready {
            return Err(Error::new(
                "BASELINE_NOT_READY",
                "plan",
                "指定 Baseline 状态不可用，请检查 baseline info 或重新创建",
            )
            .at(&fresh_info.path));
        }
        if fresh_rec.commit != commit {
            return Err(Error::new(
                "SOURCE_CHANGED",
                "plan",
                "指定 Baseline 的提交与目标提交不一致",
            )
            .at(&fresh_info.path));
        }
        // 在已持有共享读锁期间核验目录身份与流式 SHA-256 内容完整性，防止校验与克隆间并发删改。
        let integrity_warnings = ensure_baseline_integrity(&fresh_rec, volume, None, cancel)?;
        return Ok(Some(to_resolved(&fresh_rec, read_lock, integrity_warnings)));
    }

    if expected_paths.is_empty() {
        return Ok(None);
    }

    // 按命中期望路径数量降序（全覆盖优先于部分覆盖），同覆盖数按最新创建时间优先。
    let mut ranked: Vec<(usize, u64, usize)> = vec![];
    for (idx, item) in loaded.iter().enumerate() {
        if item.info.status != BaselineStatus::Ready || item.raw.commit != commit {
            continue;
        }
        if !required_paths
            .iter()
            .all(|req| has_entry_path(&item.raw, req))
        {
            continue;
        }
        let hits = expected_paths
            .iter()
            .filter(|exp| has_entry_path(&item.raw, exp))
            .count();
        if hits == 0 {
            continue;
        }
        ranked.push((hits, item.info.created_at_ms.unwrap_or(0), idx));
    }
    ranked.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));

    for (_, _, idx) in ranked {
        let cand = &loaded[idx];
        let Some(read_lock) = BaselineLock::try_shared(records_dir.last(), &cand.raw.baseline_id)?
        else {
            continue;
        };
        let fname = baseline_record_file(&cand.raw.baseline_id)?;
        let Ok(fresh_rec) = read_baseline_record(records_dir.last(), &fname) else {
            continue;
        };
        if fresh_rec.project != project
            || validate_baseline_path(&fresh_rec.path, root, project).is_err()
        {
            continue;
        }
        let fresh_info = inspect_baseline(&fresh_rec, volume, None);
        if fresh_info.status != BaselineStatus::Ready || fresh_rec.commit != commit {
            continue;
        }
        if !required_paths
            .iter()
            .all(|req| has_entry_path(&fresh_rec, req))
        {
            continue;
        }
        if expected_paths
            .iter()
            .any(|exp| has_entry_path(&fresh_rec, exp))
        {
            let integrity_warnings = ensure_baseline_integrity(&fresh_rec, volume, None, cancel)?;
            return Ok(Some(to_resolved(&fresh_rec, read_lock, integrity_warnings)));
        }
    }
    Ok(None)
}

pub(in crate::workspace) fn to_resolved(
    rec: &BaselineRecord,
    read_lock: BaselineLock,
    warnings: Vec<String>,
) -> ResolvedBaseline {
    let mut entries = HashMap::new();
    for e in &rec.entries {
        entries.insert(e.path.clone(), e.clone());
    }
    ResolvedBaseline {
        baseline_id: rec.baseline_id.clone(),
        commit: rec.commit.clone(),
        root: rec.path.clone(),
        root_id: rec.id.clone(),
        tasks: rec.tasks.clone(),
        entries,
        build_facts: rec.build_facts.clone(),
        warnings,
        _read_lock: read_lock,
    }
}
