//! 统一存储与操作统计模块。
//!
//! 区分默认轻量操作统计（`OperationStats`，零额外全盘扫描成本）与
//! 可选深度物理簇分析（`DeepClusterStats`，基于 `FSCTL_GET_RETRIEVAL_POINTERS`）。
//! 严禁将逻辑块克隆字节数（`clonedBytes`）直接等同于实际物理磁盘节省（`savedBytes`）。

pub mod collector;
pub mod compare;
pub mod deep;
pub mod event;
pub mod query;
pub mod sample;
pub mod store;

use crate::storage::Counts;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

pub use collector::{
    CliOperationScope, FlushOutcome, OperationCollector, SuppressStatsGuard, now_utc_ms,
};
pub use compare::{
    CompareDelta, CompareFilter, CompareReport, LatencySummary, MIN_RECOMMENDED_SAMPLES,
    VersionSliceMetrics, WorkloadSummary, compare_versions, compute_latency_summary, nearest_rank,
};
pub use deep::{
    DeepProbeOptions, ExtentKind, ExtentRun, FileExtentSummary, probe_deep_clusters,
    probe_deep_clusters_multi, probe_deep_clusters_vs_peers, query_file_extents,
};
pub(crate) use deep::{
    normalize_mappings, query_file_extents_known, query_file_extents_with_cluster,
};
pub use event::{
    BuildIdentity, DeepSample, OperationEvent, OperationStatus, PersistenceStatus,
    STATS_SCHEMA_VERSION, StatsDiagnosticEntry, StatsStatus, VolumeSample, compute_build_id,
    current_build_identity, current_runtime_env, project_identity_from_key,
};
pub use query::{
    CapacityHistoryReport, CapacityPeriodSummary, CapacityQueryFilter, DEFAULT_HISTORY_LIMIT,
    ErrorCodeCount, ExportFormat, HistoryFilter, HistoryPage, MAX_HISTORY_LIMIT,
    OperationKindStats, PruneOptions, PruneReport, SummaryFilter, SummaryGroupBy, SummaryGroupRow,
    SummaryReport, TimeRange, VersionRow, VersionsReport, VolumeGenerationDelta,
    export_events_stream, parse_timestamp_utc_ms, prune_stats, query_capacity, query_dedup,
    query_history, query_summary, query_versions,
};
pub use sample::{
    SampleOptions, SampleReport, collect_and_record_sample, collect_and_record_sample_with_config,
};
pub use store::{
    StatsConfig, StatsStore, process_diagnostics, read_persisted_diagnostics, stats_status,
    suppress_unisolated_env_stats,
};

/// 各阶段耗时统计（毫秒）。
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StageTimings {
    #[serde(default)]
    pub total_ms: u128,
    #[serde(default)]
    pub scan_ms: u128,
    #[serde(default)]
    pub git_ms: u128,
    #[serde(default)]
    pub storage_ms: u128,
    #[serde(default)]
    pub verify_ms: u128,
}

/// 跳过、拒绝或降级原因计数。
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReasonCount {
    pub reason: String,
    pub count: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sample_paths: Vec<String>,
}

impl ReasonCount {
    pub fn new(reason: impl Into<String>, count: u64) -> Self {
        Self {
            reason: reason.into(),
            count,
            sample_paths: Vec::new(),
        }
    }
}

/// 默认轻量操作统计（嵌入 Workspace / Snapshot / Derive 报告，不显著增加操作耗时）。
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OperationStats {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<String>,
    #[serde(default)]
    pub requested_strategy: String,
    #[serde(default)]
    pub actual_strategy: String,
    #[serde(default)]
    pub scanned_files: u64,
    #[serde(default)]
    pub counts: Counts,
    #[serde(default)]
    pub timings: StageTimings,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skip_reasons: Vec<ReasonCount>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fallback_reasons: Vec<String>,
}

/// 基于 `FSCTL_GET_RETRIEVAL_POINTERS` 的深度物理簇分析结果。
///
/// 严格区分逻辑大小、分配大小、已报告克隆字节与实测共享物理簇字节；
/// 严禁将 `clonedBytesReported` 等同于真实物理节省。
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeepClusterStats {
    pub logical_bytes: u64,
    pub allocated_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cloned_bytes_reported: Option<u64>,
    pub unique_physical_cluster_bytes: u64,
    pub shared_physical_cluster_bytes: u64,
    pub deduped_total_physical_bytes: u64,
    pub unallocated_or_delayed_bytes: u64,
    pub hardlink_deduped_files: u64,
    pub cluster_bytes: u64,
    pub measurement_scope: String,
    pub probe_ms: u128,
    #[serde(default)]
    pub file_count: u64,
    #[serde(default)]
    pub failed_count: u64,
    #[serde(default)]
    pub skipped_links: u64,
    #[serde(default)]
    pub measurement_complete: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_failed_count: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_measurement_complete: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exclusive_physical_cluster_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shared_with_peers_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer_count: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer_file_count: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer_failed_count: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer_skipped_links: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer_measurement_complete: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub excluded_peer_count: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub excluded_items: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub caveats: Vec<String>,
}

/// 全局按需聚合统计（无常驻服务）。
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GlobalStats {
    pub workspace_count: u64,
    pub snapshot_count: u64,
    pub total_workspace_logical_bytes: u64,
    pub total_cloned_bytes: u64,
    pub total_written_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub volume_free_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub volume_used_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vhdx_host_allocated_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vhdx_host_free_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vhdx_bloat_ratio: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deep: Option<DeepClusterStats>,
}
