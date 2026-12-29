//! 显式容量采样与深度物理簇采样持久化。

use super::{
    DeepProbeOptions,
    collector::now_utc_ms,
    deep::probe_deep_clusters_multi,
    event::{DeepSample, PersistenceStatus, VolumeSample, current_build_identity},
    store::{StatsConfig, StatsStore, record_diagnostic_for},
};
use crate::{Engine, Result, storage::CancelToken, volume, workspace};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
};

/// 显式采样参数。
#[derive(Debug, Clone)]
pub struct SampleOptions {
    pub repo: PathBuf,
    pub all: bool,
    pub deep: bool,
    pub cancel: CancelToken,
}

impl Default for SampleOptions {
    fn default() -> Self {
        Self {
            repo: PathBuf::from("."),
            all: false,
            deep: false,
            cancel: CancelToken::default(),
        }
    }
}

/// 显式采样报告。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SampleReport {
    pub sampled_at_utc_ms: u64,
    pub persisted: bool,
    pub persistence_status: PersistenceStatus,
    pub volume_samples: Vec<VolumeSample>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deep_sample: Option<DeepSample>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// 显式采集当前卷容量（及可选深度物理簇快照）并持久化到本地统计库。
pub fn collect_and_record_sample(engine: &Engine, opts: &SampleOptions) -> Result<SampleReport> {
    let cfg = StatsConfig::from_env()?;
    collect_and_record_sample_with_config(engine, opts, &cfg)
}

/// 使用指定配置执行显式采样（便于测试隔离）；如实汇报 `persisted` / `partial` / `failed` / `disabled`。
pub fn collect_and_record_sample_with_config(
    engine: &Engine,
    opts: &SampleOptions,
    cfg: &StatsConfig,
) -> Result<SampleReport> {
    let sampled_at = now_utc_ms();
    if !cfg.enabled {
        return Ok(SampleReport {
            sampled_at_utc_ms: sampled_at,
            persisted: false,
            persistence_status: PersistenceStatus::Disabled,
            volume_samples: Vec::new(),
            deep_sample: None,
            warnings: vec!["本地统计已通过 YUGFS_STATS 禁用，未写入数据库".into()],
        });
    }
    let build = current_build_identity();
    let mut warnings: Vec<String> = Vec::new();
    let mut volume_samples: Vec<VolumeSample> = Vec::new();
    let mut seen_volumes: HashSet<String> = HashSet::new();
    let mut collection_failures = 0usize;

    // 1. 采集当前目录所在卷容量
    match volume::check_volume_capacity(&opts.repo, 0) {
        Ok(cap) => {
            let vid = cap
                .volume_id
                .clone()
                .or_else(|| cap.volume_guid.clone())
                .unwrap_or_else(|| "unknown-volume".into());
            seen_volumes.insert(vid.clone());
            volume_samples.push(VolumeSample {
                sample_id: crate::operation_id(),
                volume_id: vid,
                image_generation: cap.volume_guid.clone(),
                build_id: build.build_id.clone(),
                operation_id: None,
                sampled_at_utc_ms: sampled_at,
                managed: cap.managed,
                is_physical_dev_drive: cap.is_physical_dev_drive,
                virtual_bytes: cap.virtual_bytes,
                volume_used_bytes: cap.volume_used_bytes,
                volume_free_bytes: cap.volume_free_bytes,
                image_length: cap.image_length,
                host_allocated_bytes: cap.host_allocated_bytes,
                host_free_bytes: cap.host_free_bytes,
                image_sparse: cap.image_sparse,
                sample_status: "ok".into(),
                trigger: "explicit".into(),
            });
        }
        Err(e) => {
            collection_failures += 1;
            warnings.push(format!("当前路径卷容量采样失败：{}", e.message));
        }
    }

    // 2. 如指定 --all，补充采集全部受管卷
    if opts.all {
        match volume::list() {
            Ok(inv) => {
                for v in inv.volumes.into_iter().filter(|v| v.managed) {
                    if !seen_volumes.insert(v.volume_id.clone()) {
                        continue;
                    }
                    let free_bytes = v.capabilities.as_ref().and_then(|c| c.free_bytes);
                    let status = if v.mounted { "ok" } else { "unmounted" };
                    volume_samples.push(VolumeSample {
                        sample_id: crate::operation_id(),
                        volume_id: v.volume_id,
                        image_generation: v.virtual_disk_id.or(Some(v.volume_guid)),
                        build_id: build.build_id.clone(),
                        operation_id: None,
                        sampled_at_utc_ms: sampled_at,
                        managed: true,
                        is_physical_dev_drive: v.is_physical_dev_drive,
                        virtual_bytes: v.virtual_bytes,
                        volume_used_bytes: v.volume_used_bytes,
                        volume_free_bytes: free_bytes,
                        image_length: v.image_length,
                        host_allocated_bytes: v.host_allocated_bytes,
                        host_free_bytes: v.host_free_bytes,
                        image_sparse: v.image_sparse,
                        sample_status: status.into(),
                        trigger: "explicit".into(),
                    });
                }
                for err in inv.errors {
                    collection_failures += 1;
                    warnings.push(format!("受管卷枚举异常：{}", err.message));
                }
            }
            Err(e) => {
                collection_failures += 1;
                warnings.push(format!("枚举受管卷失败：{}", e.message));
            }
        }
    }

    // 3. 如指定 --deep，执行按需深度物理簇分析并保存快照
    let mut deep_sample: Option<DeepSample> = None;
    if opts.deep {
        match engine.list_workspaces(&workspace::ListOptions {
            repo: opts.repo.clone(),
            all: opts.all,
        }) {
            Ok(ws_list) => {
                let active_paths: Vec<PathBuf> = ws_list
                    .workspaces
                    .iter()
                    .filter(|ws| ws.directory_exists && ws.identity_matched)
                    .map(|ws| ws.path.clone())
                    .collect();
                if active_paths.is_empty() {
                    warnings.push("当前范围内无活跃受管工作空间，跳过深度物理簇采样".into());
                } else {
                    let refs: Vec<&Path> = active_paths.iter().map(PathBuf::as_path).collect();
                    match probe_deep_clusters_multi(
                        &refs,
                        &DeepProbeOptions {
                            measurement_scope: if opts.all {
                                "all-managed-workspaces".into()
                            } else {
                                "project-workspaces".into()
                            },
                            cloned_bytes_reported: None,
                            cancel: opts.cancel.clone(),
                            ..Default::default()
                        },
                    ) {
                        Ok(deep) => {
                            let scoped_project_id = if opts.all {
                                None
                            } else {
                                workspace::resolve_project_key(&opts.repo)
                                    .ok()
                                    .map(|k| super::event::project_identity_from_key(&k, true).0)
                            };
                            let scoped_volume_id = if opts.all {
                                None
                            } else {
                                volume_samples
                                    .first()
                                    .map(|v| v.volume_id.clone())
                                    .or_else(|| volume::resolve_canonical_volume_id(&opts.repo))
                            };
                            deep_sample = Some(DeepSample {
                                sample_id: crate::operation_id(),
                                scope_kind: if opts.all {
                                    "all-workspaces".into()
                                } else {
                                    "project-workspaces".into()
                                },
                                scope_id: scoped_project_id.clone(),
                                project_id: scoped_project_id,
                                workspace_id: None,
                                volume_id: scoped_volume_id,
                                scope_definition: format!(
                                    "{} active workspace(s); excludes source repo and global tool caches",
                                    active_paths.len()
                                ),
                                sampled_at_utc_ms: sampled_at,
                                build_id: build.build_id.clone(),
                                logical_bytes: deep.logical_bytes,
                                deduped_physical_bytes: deep.deduped_total_physical_bytes,
                                shared_physical_bytes: deep.shared_physical_cluster_bytes,
                                unique_physical_bytes: deep.unique_physical_cluster_bytes,
                                unallocated_bytes: deep.unallocated_or_delayed_bytes,
                                file_count: deep.file_count,
                                failed_count: deep.failed_count,
                                skipped_links: deep.skipped_links,
                                measurement_complete: deep.measurement_complete,
                                probe_ms: u64::try_from(deep.probe_ms).unwrap_or(u64::MAX),
                                caveats: deep.caveats,
                            });
                        }
                        Err(e) => {
                            collection_failures += 1;
                            warnings.push(format!("深度物理簇探测失败：{}", e.message));
                        }
                    }
                }
            }
            Err(e) => {
                collection_failures += 1;
                warnings.push(format!("列举工作空间以执行深度采样失败：{}", e.message));
            }
        }
    }

    if volume_samples.is_empty() && deep_sample.is_none() {
        warnings.push("未采集到任何可持久化的容量或深度物理簇样本".into());
        return Ok(SampleReport {
            sampled_at_utc_ms: sampled_at,
            persisted: false,
            persistence_status: PersistenceStatus::Failed,
            volume_samples,
            deep_sample,
            warnings,
        });
    }

    let mut store = match StatsStore::open_write(cfg) {
        Ok(s) => s,
        Err(e) => {
            let msg = format!("打开统计数据库保存采样失败：{}", e.message);
            record_diagnostic_for(
                Some(cfg),
                None,
                Some("stats.sample"),
                "open_write",
                e.code,
                &msg,
            );
            warnings.push(msg);
            return Ok(SampleReport {
                sampled_at_utc_ms: sampled_at,
                persisted: false,
                persistence_status: PersistenceStatus::Failed,
                volume_samples,
                deep_sample,
                warnings,
            });
        }
    };

    let mut writes_succeeded = 0usize;
    let mut writes_failed = 0usize;
    for sample in &volume_samples {
        match store.record_volume_sample(&build, sample) {
            Ok(()) => writes_succeeded += 1,
            Err(e) => {
                writes_failed += 1;
                let msg = format!("持久化卷容量样本失败：{}", e.message);
                record_diagnostic_for(
                    Some(cfg),
                    None,
                    Some("stats.sample"),
                    "record_volume_sample",
                    e.code,
                    &msg,
                );
                warnings.push(msg);
            }
        }
    }
    if let Some(ref ds) = deep_sample {
        match store.record_deep_sample(&build, ds) {
            Ok(()) => writes_succeeded += 1,
            Err(e) => {
                writes_failed += 1;
                let msg = format!("持久化深度物理簇样本失败：{}", e.message);
                record_diagnostic_for(
                    Some(cfg),
                    None,
                    Some("stats.sample"),
                    "record_deep_sample",
                    e.code,
                    &msg,
                );
                warnings.push(msg);
            }
        }
    }

    let persistence_status = if writes_succeeded == 0 {
        PersistenceStatus::Failed
    } else if writes_failed > 0 || collection_failures > 0 {
        PersistenceStatus::Partial
    } else {
        PersistenceStatus::Persisted
    };

    Ok(SampleReport {
        sampled_at_utc_ms: sampled_at,
        persisted: persistence_status == PersistenceStatus::Persisted,
        persistence_status,
        volume_samples,
        deep_sample,
        warnings,
    })
}
