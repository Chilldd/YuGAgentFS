//! 主动去重对外报告模型（JSON 字段遵循 camelCase 契约）。

use crate::stats::StageTimings;
use crate::{Capabilities, Counts, Error};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// 文件在映射中的物理占用分类（按 VCN 区间切分后的统计）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MappingCoverage {
    /// 已映射物理簇字节。
    pub mapped_bytes: u64,
    /// 稀疏洞字节（仅当所在文件确有稀疏属性且位置未分配时）。
    pub sparse_hole_bytes: u64,
    /// 延迟分配或无法可靠区分的未落盘字节。
    pub delayed_bytes: u64,
    /// 映射缺失、截断或无法可靠判断的字节。
    pub unknown_bytes: u64,
    /// 文件尾部不足一个完整簇的字节（不参与克隆）。
    pub tail_bytes: u64,
}

/// 范围解析与授权信息。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DedupScopeReport {
    /// 本次实际使用的选择器类型：`project`、`workspaces` 或 `current`。
    pub kind: String,
    pub project: Option<String>,
    pub management_root: Option<PathBuf>,
    pub volumes: Vec<DedupVolumeInfo>,
    pub roots: Vec<DedupRootInfo>,
    pub warnings: Vec<String>,
}

/// 卷能力与簇大小快照。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DedupVolumeInfo {
    pub volume: String,
    pub file_system: String,
    pub cluster_bytes: u64,
    pub block_refcounting: bool,
    pub free_bytes: Option<u64>,
    pub cluster_state: Capabilities,
}

/// 已授权扫描根。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DedupRootInfo {
    pub workspace_id: String,
    pub name: String,
    pub path: PathBuf,
    pub project: Option<String>,
    pub volume: Option<String>,
    pub cluster_bytes: Option<u64>,
    pub active: bool,
    pub eligible: bool,
    /// 管理根已读取但因硬链接、属性、大小或映射等原因未纳入扫描的文件数。
    pub excluded_files_due_to_skip: u64,
    /// 扫描根是否完整可见（未遇到无法读取的目录或条目）。
    pub scan_ok: bool,
    pub skip_reason: Option<String>,
    pub warnings: Vec<String>,
}

/// 单文件扫描结论。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DedupFileInfo {
    pub workspace_id: String,
    pub path: PathBuf,
    pub relative_path: String,
    pub volume: String,
    pub file_id: String,
    pub logical_bytes: u64,
    pub allocated_bytes: u64,
    pub cluster_bytes: u64,
    pub nlinks: u32,
    pub attrs: u32,
    pub last_write_time: i64,
    pub change_time: i64,
    pub copy_eligible: bool,
    pub skip_reason: Option<String>,
    pub fully_shared: bool,
    pub partial_shared: bool,
    pub mapping_complete: bool,
    pub coverage: MappingCoverage,
    pub mappings: Vec<DedupExtent>,
    pub unknown_bytes: u64,
    pub tail_bytes: u64,
}

/// 有序映射区间（只保留与去重判断有关的已映射/未映射信息）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DedupExtent {
    pub vcn_start: u64,
    pub lcn: i64,
    pub clusters: u64,
}

/// 硬链接别名（同一文件身份的多个受管目录项）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HardlinkAlias {
    pub file_id: String,
    pub canonical_path: PathBuf,
    pub aliases: Vec<PathBuf>,
    pub nlinks: u32,
    pub excluded_reason: String,
}

/// 一对计划中的整文件克隆区间。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlannedClone {
    pub source: PathBuf,
    pub target: PathBuf,
    pub source_offset: u64,
    pub target_offset: u64,
    pub length: u64,
    pub source_volume: String,
    pub target_volume: String,
    pub source_file_id: String,
    pub target_file_id: String,
    pub clusters: u64,
    pub source_lcn: u64,
    pub target_lcn: u64,
    pub already_shared_clusters: u64,
}

/// 按内容组输出的完整文件匹配结论（只读，不代表已执行去重）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ContentGroupReport {
    pub volume: String,
    pub length: u64,
    pub master: PathBuf,
    pub members: Vec<PathBuf>,
    pub logical_duplicate_bytes: u64,
    pub already_shared_bytes: u64,
    pub planned_clone_bytes: u64,
    pub estimated_reclaimable_bytes: u64,
    pub planned_clones: Vec<PlannedClone>,
    pub skip_reasons: Vec<DedupSkip>,
}

/// 跳过的对象与原因。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DedupSkip {
    pub path: Option<PathBuf>,
    pub reason: String,
    pub detail: Option<String>,
}

/// 单个卷上的物理并集估算。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VolumePhysicalEstimate {
    pub volume: String,
    pub cluster_bytes: u64,
    pub mapped_union_bytes: u64,
    pub simulated_mapped_union_bytes: u64,
    pub estimated_reclaimable_bytes: u64,
    pub unallocated_or_delayed_bytes: u64,
    pub unknown_mapping_bytes: u64,
    pub tail_bytes: u64,
    pub complete: bool,
}

/// 统计口径的显式汇总（硬链接不重复计入逻辑重复）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DedupSummary {
    pub logical_duplicate_bytes: u64,
    pub already_shared_bytes: u64,
    pub planned_clone_bytes: u64,
    pub estimated_reclaimable_bytes: u64,
    pub mapped_physical_union_bytes: u64,
    pub simulated_mapped_physical_union_bytes: u64,
    pub unallocated_or_delayed_bytes: u64,
    pub unknown_mapping_bytes: u64,
    pub tail_bytes: u64,
    pub scanned_files: u64,
    pub considered_files: u64,
    pub skipped_files: u64,
    pub hardlink_alias_groups: u64,
    pub file_system_groups: u64,
    pub content_groups: u64,
    #[serde(default)]
    pub fingerprint_hits: u64,
    #[serde(default)]
    pub full_hash_hits: u64,
    pub hash_read_bytes: u64,
    pub quick_fingerprint_read_bytes: u64,
    pub full_hash_read_bytes: u64,
    pub fingerprint_bytes: u64,
    pub full_hash_bytes: u64,
    pub quick_fingerprint_files: u64,
    pub full_hash_files: u64,
    pub changed_during_scan_files: u64,
    pub reuse_capabilities_queries: u64,
    pub complete: bool,
}

/// 单次只读分析报告。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DedupPlan {
    #[cfg(feature = "experimental-hybrid")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hybrid: Option<super::hybrid::HybridReport>,
    pub operation_id: String,
    pub mode: String,
    pub dry_run: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub execution: Option<DedupExecution>,
    pub execute: bool,
    pub readonly: bool,
    pub scope: DedupScopeReport,
    pub strategy: DedupStrategyInfo,
    pub timings: DedupTimings,
    pub summary: DedupSummary,
    pub volume_estimates: Vec<VolumePhysicalEstimate>,
    pub files: Vec<DedupFileInfo>,
    pub hardlinks: Vec<HardlinkAlias>,
    pub content_groups: Vec<ContentGroupReport>,
    pub planned_clones: Vec<PlannedClone>,
    pub skipped: Vec<DedupSkip>,
    pub warnings: Vec<String>,
    pub notes: Vec<String>,
    pub unmanaged_writes: Vec<String>,
    pub operation_stats: crate::stats::OperationStats,
    pub persistence_status: String,
    pub persisted: bool,
}

/// 策略描述。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DedupStrategyInfo {
    pub mode: String,
    pub whole_file_only: bool,
    pub block_size: u64,
    pub keep_tail: bool,
    pub hash_algorithm: String,
    pub quick_fingerprint: String,
}

/// 阶段耗时。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DedupTimings {
    pub total_ms: u64,
    pub resolve_ms: u64,
    pub scan_ms: u64,
    pub fingerprint_ms: u64,
    pub hash_ms: u64,
    pub plan_ms: u64,
    pub stats_ms: u64,
    pub stage_timings: StageTimings,
}

/// 失败时的结构化诊断数据。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DedupFailureData {
    pub operation_id: String,
    pub dry_run: bool,
    pub partial: bool,
    pub warnings: Vec<String>,
    pub error: Error,
}

impl DedupPlan {
    pub fn counts_for_stats(&self) -> Counts {
        Counts {
            skipped: self.summary.skipped_files,
            logical_bytes: self
                .files
                .iter()
                .map(|f| f.logical_bytes)
                .fold(0u64, u64::saturating_add),
            ..Default::default()
        }
    }
}

/// 成功提交与实际复核分开计数。中断时保留每个已提交区间。
#[derive(Debug, Default, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DedupExecution {
    pub cloned_bytes: u64,
    pub newly_shared_bytes: u64,
    pub verified_files: u64,
    pub verification_read_bytes: u64,
    pub ranges: Vec<ExecutedRange>,
    pub skipped: Vec<DedupSkip>,
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecutedRange {
    pub target: PathBuf,
    pub offset: u64,
    pub length: u64,
    pub verified: bool,
    pub extents_before: usize,
    pub extents_after: Option<usize>,
}
