//! 外部 Git Worktree（如 T3 Code 创建的同卷工作树）的稳定标识、同卷对照发现与收尾统计。

use super::{digest, git, resolve_project_key};
use crate::{
    Result,
    stats::{
        DeepClusterStats, DeepProbeOptions, DeepSample, OperationCollector, PersistenceStatus,
        current_build_identity, now_utc_ms, probe_deep_clusters_vs_peers,
    },
    storage::{CancelToken, platform::*},
    unsafe_path, volume,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    fs::OpenOptions,
    os::windows::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};
use windows::Win32::Storage::FileSystem::{FILE_FLAG_BACKUP_SEMANTICS, FILE_READ_ATTRIBUTES};

/// 解析路径到真实的本地物理目录路径（允许入口路径穿过受控 Junction，例如 T3 worktree 映射）。
pub(crate) fn resolve_real_dir(path: &Path) -> Result<PathBuf> {
    let norm = local(path)?;
    if let Ok(chain) = Chain::open(&norm) {
        if !chain.last().metadata()?.is_dir() {
            return Err(unsafe_path("目标路径必须是目录").at(&norm));
        }
        return Ok(norm);
    }
    let handle = OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES.0)
        .share_mode(3)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0)
        .open(&norm)?;
    if !handle.metadata()?.is_dir() {
        return Err(unsafe_path("目标路径必须是目录").at(&norm));
    }
    let canon = std::fs::canonicalize(&norm)?;
    let s = canon.to_string_lossy();
    let stripped = s.strip_prefix(r"\\?\").unwrap_or(&s);
    local(Path::new(stripped))
}

/// 基于目标目录的底层文件对象身份生成稳定外部工作空间 ID（跨 Junction / 重挂载稳定）。
pub fn external_worktree_id(path: &Path) -> Result<String> {
    let real = resolve_real_dir(path)?;
    let chain = Chain::open(&real)?;
    let fid = id(chain.last())?;
    Ok(format!("ext-{}", &digest(&format!("{fid:?}"))[..12]))
}

/// 同卷对照工作树发现结果（显式区分纳入对照、跨卷排除与无法读取的条目）。
#[derive(Debug, Clone, Default)]
pub struct PeerDiscoveryReport {
    pub real_target: PathBuf,
    pub peers: Vec<PathBuf>,
    pub unreadable_peer_count: u64,
    pub cross_volume_peer_count: u64,
    pub excluded_notes: Vec<String>,
}

/// 发现与目标目录同属一个 Git 仓库且位于同一物理卷的其他 worktree，并完整记录无法读取或排除的条目。
pub fn discover_same_volume_peers_detailed(target: &Path) -> Result<PeerDiscoveryReport> {
    let real_target = resolve_real_dir(target)?;
    let target_chain = Chain::open(&real_target)?;
    let target_id = id(target_chain.last())?;
    let target_vol = capabilities(target_chain.last())?.volume;

    let Ok(entries) = git::list_worktrees(&real_target) else {
        return Ok(PeerDiscoveryReport {
            real_target,
            ..Default::default()
        });
    };

    // 确认目标本身就是该 Git 仓库的某个 worktree 根目录（而非任意祖先仓库内的子目录）
    let mut target_is_worktree_root = false;
    let mut resolved_entries: Vec<(PathBuf, Id)> = Vec::new();
    let mut unreadable_peer_count = 0u64;
    let mut cross_volume_peer_count = 0u64;
    let mut excluded_notes = Vec::new();

    for entry in entries {
        if entry.bare {
            continue;
        }
        let Ok(peer_real) = resolve_real_dir(&entry.path) else {
            unreadable_peer_count += 1;
            continue;
        };
        let Ok(peer_chain) = Chain::open(&peer_real) else {
            unreadable_peer_count += 1;
            continue;
        };
        let Ok(peer_caps) = capabilities(peer_chain.last()) else {
            unreadable_peer_count += 1;
            continue;
        };
        if peer_caps.volume != target_vol {
            cross_volume_peer_count += 1;
            continue;
        }
        let Ok(peer_id) = id(peer_chain.last()) else {
            unreadable_peer_count += 1;
            continue;
        };
        if peer_id == target_id {
            target_is_worktree_root = true;
            continue;
        }
        resolved_entries.push((peer_real, peer_id));
    }

    if !target_is_worktree_root {
        return Ok(PeerDiscoveryReport {
            real_target,
            ..Default::default()
        });
    }

    let mut seen: HashSet<Id> = HashSet::new();
    seen.insert(target_id);
    let mut peers: Vec<PathBuf> = Vec::new();
    let mut overlap_excluded = 0u64;
    for (peer_real, peer_id) in resolved_entries {
        if paths_overlap(&peer_real, &real_target) {
            overlap_excluded += 1;
            continue;
        }
        if seen.insert(peer_id) {
            peers.push(peer_real);
        }
    }
    if unreadable_peer_count > 0 {
        excluded_notes.push(format!(
            "unreadable-peer-worktrees({unreadable_peer_count})"
        ));
    }
    if cross_volume_peer_count > 0 {
        excluded_notes.push(format!("cross-volume-worktrees({cross_volume_peer_count})"));
    }
    if overlap_excluded > 0 {
        excluded_notes.push(format!("overlapping-worktrees({overlap_excluded})"));
    }

    Ok(PeerDiscoveryReport {
        real_target,
        peers,
        unreadable_peer_count,
        cross_volume_peer_count,
        excluded_notes,
    })
}

/// 发现与目标目录同属一个 Git 仓库且位于同一物理卷的其他 worktree（含主仓与兄弟 worktree）。
/// 仅当目标本身是 Git 工作树根目录时才进行同仓兄弟对比，且严格排除祖先/子目录重叠路径。
pub fn discover_same_volume_peer_worktrees(target: &Path) -> Result<(PathBuf, Vec<PathBuf>)> {
    let report = discover_same_volume_peers_detailed(target)?;
    Ok((report.real_target, report.peers))
}

/// 发现指定仓库在当前同一卷上的全部活跃 Git worktree（含主仓，按目录对象 ID 去重）。
pub fn discover_repo_same_volume_worktrees(repo: &Path) -> Result<Vec<PathBuf>> {
    let real_repo = resolve_real_dir(repo)?;
    let repo_chain = Chain::open(&real_repo)?;
    let repo_vol = capabilities(repo_chain.last())?.volume;

    let mut seen: HashSet<Id> = HashSet::new();
    let mut result: Vec<PathBuf> = Vec::new();
    if let Ok(entries) = git::list_worktrees(&real_repo) {
        for entry in entries {
            let Ok(p) = resolve_real_dir(&entry.path) else {
                continue;
            };
            let Ok(c) = Chain::open(&p) else {
                continue;
            };
            let Ok(caps) = capabilities(c.last()) else {
                continue;
            };
            if caps.volume != repo_vol {
                continue;
            }
            let Ok(fid) = id(c.last()) else {
                continue;
            };
            if seen.insert(fid) {
                result.push(p);
            }
        }
    }
    Ok(result)
}

/// 外部 Worktree 统计摘要（兼容 `workspace stats` 视图）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExternalWorktreeStats {
    pub workspace_id: String,
    pub name: String,
    pub path: PathBuf,
    pub project: String,
    pub clone_supported: bool,
    pub peer_count: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deep: Option<DeepClusterStats>,
}

/// 对任意外部 Git Worktree（或普通同卷目录）执行只读存储统计，开启 `deep` 时自动与同卷主仓/兄弟工作树对比。
pub fn inspect_external_worktree_stats(
    target: &Path,
    deep: bool,
    cancel: CancelToken,
) -> Result<ExternalWorktreeStats> {
    let disc = discover_same_volume_peers_detailed(target)?;
    let real_target = disc.real_target;
    let peers = disc.peers;
    let chain = Chain::open(&real_target)?;
    let caps = capabilities(chain.last())?;
    let ws_id = external_worktree_id(&real_target)?;
    let project = resolve_project_key(&real_target)?;
    let name = real_target
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(&ws_id)
        .to_owned();

    let deep_stats = if deep {
        let peer_refs: Vec<&Path> = peers.iter().map(PathBuf::as_path).collect();
        Some(probe_deep_clusters_vs_peers(
            &real_target,
            &peer_refs,
            &DeepProbeOptions {
                measurement_scope: format!("external-worktree:{ws_id}"),
                cloned_bytes_reported: None,
                unreadable_peer_count: disc.unreadable_peer_count,
                excluded_peer_notes: disc.excluded_notes,
                cancel,
            },
        )?)
    } else {
        None
    };

    Ok(ExternalWorktreeStats {
        workspace_id: ws_id,
        name,
        path: real_target,
        project,
        clone_supported: caps.can_clone(),
        peer_count: peers.len() as u64,
        deep: deep_stats,
    })
}

/// 外部 Worktree 结算/销毁前统计采集参数（适用于 T3 `runOnSettle`）。
#[derive(Debug, Clone)]
pub struct ExternalWorktreeSettleOptions {
    pub worktree: PathBuf,
    pub deep: bool,
    pub cancel: CancelToken,
}

impl Default for ExternalWorktreeSettleOptions {
    fn default() -> Self {
        Self {
            worktree: PathBuf::from("."),
            deep: false,
            cancel: CancelToken::default(),
        }
    }
}

/// 外部 Worktree 结算收尾报告。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExternalWorktreeSettleReport {
    pub operation_id: String,
    pub workspace_id: String,
    pub project: String,
    pub worktree: PathBuf,
    pub settled_at_utc_ms: u64,
    pub peer_count: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub volume_used_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub volume_free_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_allocated_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_free_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deep: Option<DeepClusterStats>,
    pub persisted: bool,
    pub persistence_status: PersistenceStatus,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

struct SettlePrepared {
    report: ExternalWorktreeSettleReport,
    capacity: Option<volume::CapacityReport>,
    capacity_failed: bool,
    deep_sample: Option<DeepSample>,
}

/// 记录外部 Worktree 结算/销毁前的容量与可选物理簇快照（纯观测，不修改或删除任何业务文件）。
///
/// 严格在数据库实际写入完成后，依据真实落盘结果填充 `persisted` 与 `persistenceStatus`，绝不提前返回虚假成功。
pub fn settle_external_worktree(
    opts: &ExternalWorktreeSettleOptions,
) -> Result<ExternalWorktreeSettleReport> {
    let collector = OperationCollector::start("workspace.settle");
    let op_id = collector.operation_id().to_owned();
    let prepared = settle_external_worktree_prepare(opts, &op_id);
    let mut cap_failed = false;
    let outcome = collector.finish_with_outcome(&prepared, |c, prep| {
        c.set_operation_id(prep.report.operation_id.clone());
        c.set_project_key(&prep.report.project);
        c.set_workspace_id(&prep.report.workspace_id);
        cap_failed = prep.capacity_failed;
        if let Some(ref cap) = prep.capacity {
            c.set_precomputed_volume_capacity(cap.clone(), true);
        }
        if let Some(ref d) = prep.report.deep {
            c.set_bytes(Some(d.logical_bytes), None, None);
        }
        if let Some(ref ds) = prep.deep_sample {
            c.set_extra_deep_sample(ds.clone());
        }
    });

    let mut report = prepared?.report;
    let final_status = match outcome.status {
        PersistenceStatus::Disabled => PersistenceStatus::Disabled,
        PersistenceStatus::Failed => PersistenceStatus::Failed,
        PersistenceStatus::Partial => PersistenceStatus::Partial,
        PersistenceStatus::Persisted => {
            if cap_failed {
                PersistenceStatus::Partial
            } else {
                PersistenceStatus::Persisted
            }
        }
    };
    report.persistence_status = final_status;
    report.persisted = final_status == PersistenceStatus::Persisted;
    report.warnings.extend(outcome.warnings);
    Ok(report)
}

fn settle_external_worktree_prepare(
    opts: &ExternalWorktreeSettleOptions,
    op_id: &str,
) -> Result<SettlePrepared> {
    opts.cancel.check()?;
    let mut warnings = Vec::new();
    let disc = discover_same_volume_peers_detailed(&opts.worktree)?;
    let real_target = disc.real_target;
    let peers = disc.peers;
    let ws_id = external_worktree_id(&real_target)?;
    let project = resolve_project_key(&real_target)?;
    let settled_at = now_utc_ms();

    let (cap, capacity_failed) = match volume::check_volume_capacity(&real_target, 0) {
        Ok(c) => (Some(c), false),
        Err(e) => {
            warnings.push(format!("结算时读取卷容量失败：{}", e.message));
            (None, true)
        }
    };

    let deep_stats = if opts.deep {
        let peer_refs: Vec<&Path> = peers.iter().map(PathBuf::as_path).collect();
        Some(probe_deep_clusters_vs_peers(
            &real_target,
            &peer_refs,
            &DeepProbeOptions {
                measurement_scope: format!("workspace-settle:{ws_id}"),
                cloned_bytes_reported: None,
                unreadable_peer_count: disc.unreadable_peer_count,
                excluded_peer_notes: disc.excluded_notes,
                cancel: opts.cancel.clone(),
            },
        )?)
    } else {
        None
    };

    let deep_sample = deep_stats.as_ref().map(|d| {
        let build = current_build_identity();
        let (pid, _) = crate::stats::project_identity_from_key(&project, true);
        let vol_id = cap
            .as_ref()
            .and_then(|c| c.volume_id.clone().or_else(|| c.volume_guid.clone()))
            .or_else(|| volume::resolve_canonical_volume_id(&real_target));
        DeepSample {
            sample_id: crate::operation_id(),
            scope_kind: "workspace-settle".into(),
            scope_id: Some(ws_id.clone()),
            project_id: Some(pid),
            workspace_id: Some(ws_id.clone()),
            volume_id: vol_id,
            scope_definition: format!("external worktree vs {} same-volume peer(s)", peers.len()),
            sampled_at_utc_ms: settled_at,
            build_id: build.build_id,
            logical_bytes: d.logical_bytes,
            deduped_physical_bytes: d.deduped_total_physical_bytes,
            shared_physical_bytes: d
                .shared_with_peers_bytes
                .unwrap_or(d.shared_physical_cluster_bytes),
            unique_physical_bytes: d
                .exclusive_physical_cluster_bytes
                .unwrap_or(d.unique_physical_cluster_bytes),
            unallocated_bytes: d.unallocated_or_delayed_bytes,
            file_count: d.file_count,
            failed_count: d.failed_count,
            skipped_links: d.skipped_links,
            measurement_complete: d.measurement_complete,
            probe_ms: u64::try_from(d.probe_ms).unwrap_or(u64::MAX),
            caveats: d.caveats.clone(),
        }
    });

    let report = ExternalWorktreeSettleReport {
        operation_id: op_id.to_owned(),
        workspace_id: ws_id,
        project,
        worktree: real_target,
        settled_at_utc_ms: settled_at,
        peer_count: peers.len() as u64,
        volume_used_bytes: cap.as_ref().and_then(|c| c.volume_used_bytes),
        volume_free_bytes: cap.as_ref().and_then(|c| c.volume_free_bytes),
        host_allocated_bytes: cap.as_ref().and_then(|c| c.host_allocated_bytes),
        host_free_bytes: cap.as_ref().and_then(|c| c.host_free_bytes),
        deep: deep_stats,
        persisted: false,
        persistence_status: PersistenceStatus::Failed,
        warnings,
    };

    Ok(SettlePrepared {
        report,
        capacity: cap,
        capacity_failed,
        deep_sample,
    })
}
