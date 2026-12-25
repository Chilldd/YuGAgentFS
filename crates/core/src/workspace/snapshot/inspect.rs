use super::{
    SnapshotInfo, SnapshotInfoOptions, SnapshotList, SnapshotListOptions, SnapshotManifest,
    SnapshotStatus,
    integrity::verify_snapshot_manifest_integrity,
    record::{
        SNAPSHOT_RECORDS_DIR, load_raw_snapshot_manifests, read_snapshot_manifest,
        select_snapshot_by_target, snapshot_record_file,
    },
};
use crate::{
    CancelToken, Error, Result,
    storage::platform::{Chain, capabilities, id},
    workspace::{
        Initialization,
        immutable::ImmutableLock,
        is_not_found,
        lifecycle::{RecordState, resolve_scope},
        same,
    },
};
use std::{fs::File, path::Path};

pub(in crate::workspace) struct LoadedSnapshot {
    pub(in crate::workspace) raw: SnapshotManifest,
    pub(in crate::workspace) info: SnapshotInfo,
}

pub(in crate::workspace) fn load_all_snapshots(
    root: &Path,
    volume: &str,
    project_filter: Option<&str>,
    cancel: &CancelToken,
) -> Result<(Vec<LoadedSnapshot>, Vec<Error>)> {
    let raw = load_raw_snapshot_manifests(root, volume, project_filter, cancel)?;
    let Some(records_dir) = raw.records_dir else {
        return Ok((vec![], raw.errors));
    };

    let mut loaded = vec![];
    for (filename, mut rec) in raw.records {
        cancel.check()?;
        let mut info = inspect_snapshot(&rec, volume, Some(records_dir.last()));
        if rec.state != RecordState::Ready
            && !info.active
            && let Ok(reread) = read_snapshot_manifest(records_dir.last(), &filename)
        {
            rec = reread;
            info = inspect_snapshot(&rec, volume, Some(records_dir.last()));
        }
        loaded.push(LoadedSnapshot { raw: rec, info });
    }
    loaded.sort_by(|a, b| {
        b.info
            .created_at_ms
            .cmp(&a.info.created_at_ms)
            .then_with(|| a.info.snapshot_id.cmp(&b.info.snapshot_id))
    });
    Ok((loaded, raw.errors))
}

pub(in crate::workspace) fn inspect_snapshot(
    rec: &SnapshotManifest,
    volume: &str,
    records_dir_for_probe: Option<&File>,
) -> SnapshotInfo {
    let mut warnings = vec![];
    let active = match records_dir_for_probe {
        None => false,
        Some(dir) => match ImmutableLock::is_write_locked(dir, &rec.snapshot_id) {
            Ok(locked) => locked,
            Err(e) => {
                warnings.push(format!("无法检测 Snapshot 锁状态：{}", e.message));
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
                warnings.push("Snapshot 目录身份或类型与登记不符，已禁止自动修改".into());
            }
            (true, matched)
        }
        Err(e) if is_not_found(&e) => (false, false),
        Err(e) => {
            warnings.push(format!("无法安全打开 Snapshot 目录：{}", e.message));
            (true, false)
        }
    };

    let status = if active {
        SnapshotStatus::InProgress
    } else if directory_exists && !identity_matched {
        SnapshotStatus::IdentityMismatch
    } else {
        match rec.state {
            RecordState::Creating
            | RecordState::Failed
            | RecordState::Cancelled
            | RecordState::Removing => SnapshotStatus::Incomplete,
            RecordState::Ready => {
                if !directory_exists {
                    SnapshotStatus::Missing
                } else {
                    SnapshotStatus::Ready
                }
            }
        }
    };

    SnapshotInfo {
        snapshot_id: rec.snapshot_id.clone(),
        name: rec.name.clone(),
        path: rec.path.clone(),
        project: rec.project.clone(),
        source_workspace: rec.source_workspace.clone(),
        source_workspace_id: rec.source_workspace_id.clone(),
        is_git_repo: rec.is_git_repo,
        source_commit: rec.source_commit.clone(),
        git_keep_ref: rec.git_keep_ref.clone(),
        capture_scope: rec.capture_scope.clone(),
        file_semantics: rec.file_semantics.clone(),
        file_count: rec.file_count,
        dir_count: rec.dir_count,
        logical_bytes: rec.logical_bytes,
        storage_stats: rec.storage_stats.clone(),
        record_state: rec.state,
        status,
        active,
        directory_exists,
        identity_matched,
        integrity_verified: None,
        integrity: None,
        format_version: rec.format_version,
        created_at_ms: rec.created_at_ms,
        updated_at_ms: rec.updated_at_ms,
        last_error: rec.last_error.clone(),
        warnings,
    }
}

pub(in crate::workspace) fn select_snapshot<'a>(
    records: &'a [LoadedSnapshot],
    errors: &[Error],
    target: &str,
) -> Result<&'a LoadedSnapshot> {
    select_snapshot_by_target(
        records,
        errors,
        target,
        |r| &r.info.snapshot_id,
        |r| &r.info.name,
        |r| &r.info.path,
    )
}

pub fn list_snapshots(opts: &SnapshotListOptions) -> Result<SnapshotList> {
    let scope = resolve_scope(&opts.repo, opts.all)?;
    let Some(mgmt) = scope.management else {
        return Ok(SnapshotList {
            management: None,
            project: scope.project_filter,
            snapshots: vec![],
            errors: vec![],
        });
    };
    let root = mgmt.root.clone();
    list_snapshots_in_root(
        &root,
        &scope.volume,
        scope.project_filter.as_deref(),
        Some(mgmt),
    )
}

pub(super) fn list_snapshots_in_root(
    root: &Path,
    volume: &str,
    project_filter: Option<&str>,
    management: Option<Initialization>,
) -> Result<SnapshotList> {
    let (loaded, errors) =
        load_all_snapshots(root, volume, project_filter, &CancelToken::default())?;
    Ok(SnapshotList {
        management,
        project: project_filter.map(str::to_owned),
        snapshots: loaded.into_iter().map(|r| r.info).collect(),
        errors,
    })
}

pub fn snapshot_info(opts: &SnapshotInfoOptions) -> Result<SnapshotInfo> {
    let scope = resolve_scope(&opts.repo, opts.all)?;
    let mgmt = scope.management.ok_or_else(|| {
        Error::new(
            "SNAPSHOT_NOT_FOUND",
            "locate",
            "当前卷尚未初始化工作空间管理根",
        )
    })?;
    snapshot_info_in_root(
        &mgmt.root,
        &scope.volume,
        scope.project_filter.as_deref(),
        &opts.target,
        opts.verify,
        opts.verify_mode,
    )
}

pub(super) fn snapshot_info_in_root(
    root: &Path,
    volume: &str,
    project_filter: Option<&str>,
    target: &str,
    verify: bool,
    verify_mode: crate::workspace::immutable::VerifyMode,
) -> Result<SnapshotInfo> {
    let cancel = CancelToken::default();
    let (loaded, errors) = load_all_snapshots(root, volume, project_filter, &cancel)?;
    let found = select_snapshot(&loaded, &errors, target)?;
    let mut info = found.info.clone();
    if !verify || info.status != SnapshotStatus::Ready {
        return Ok(info);
    }
    let records_chain = same(&root.join(SNAPSHOT_RECORDS_DIR), volume)?;
    let Some(_read_lock) = ImmutableLock::try_shared(records_chain.last(), &found.raw.snapshot_id)?
    else {
        info.status = SnapshotStatus::InProgress;
        info.active = true;
        info.warnings
            .push("Snapshot 正在被创建或清理，无法执行深度内容完整性校验".into());
        return Ok(info);
    };
    let fname = snapshot_record_file(&found.raw.snapshot_id)?;
    let fresh_rec = read_snapshot_manifest(records_chain.last(), &fname)?;
    let report = verify_snapshot_manifest_integrity(&fresh_rec, volume, verify_mode, &cancel)?;
    info.warnings.extend(report.warnings.iter().cloned());
    info.integrity_verified = Some(report.intact);
    if !report.intact {
        info.status = SnapshotStatus::Tampered;
        if let Some(reason) = &report.reason {
            info.warnings
                .push(format!("Snapshot 完整性校验失败：{reason}"));
        }
    }
    info.integrity = Some(report);
    Ok(info)
}
