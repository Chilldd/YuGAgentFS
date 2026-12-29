//! 统计事件、构建身份、容量/深度采样与查询模型。

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::sync::OnceLock;

/// 统计数据库与事件契约的 schema 版本（独立于软件版本号）。
pub const STATS_SCHEMA_VERSION: u32 = 3;

/// 编译期注入的二进制构建身份。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BuildIdentity {
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_commit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_dirty: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_fingerprint: Option<String>,
    pub build_profile: String,
    pub target_triple: String,
    pub build_id: String,
    pub stats_schema_version: u32,
}

/// 根据版本号、Git 提交、Dirty 状态、源码树指纹、Profile、目标平台与编译特性生成确定性 `build_id`。
///
/// 同一 Git Commit 下若修改源码重新构建，`source_fingerprint` 必然变化，从而生成不同的 `build_id`。
pub fn compute_build_id(
    version: &str,
    git_commit: Option<&str>,
    git_dirty: Option<bool>,
    source_fingerprint: Option<&str>,
    build_profile: &str,
    target_triple: &str,
    features: &str,
) -> String {
    let mut h = Sha256::new();
    h.update(version.as_bytes());
    h.update(b"|");
    h.update(git_commit.unwrap_or("none").as_bytes());
    h.update(b"|");
    h.update(
        match git_dirty {
            Some(true) => "dirty",
            Some(false) => "clean",
            None => "unknown",
        }
        .as_bytes(),
    );
    h.update(b"|");
    h.update(source_fingerprint.unwrap_or("none").as_bytes());
    h.update(b"|");
    h.update(build_profile.as_bytes());
    h.update(b"|");
    h.update(target_triple.as_bytes());
    h.update(b"|");
    h.update(features.as_bytes());
    let digest = format!("{:x}", h.finalize());
    format!("{version}-{}", &digest[..12])
}

/// 返回轻量级运行环境标识（进程内缓存一次，用于版本性能对比时识别跨机器/跨硬件环境差异）。
pub fn current_runtime_env() -> &'static str {
    static ENV_SIG: OnceLock<String> = OnceLock::new();
    ENV_SIG.get_or_init(|| {
        let cpus = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(0);
        format!(
            "{}-{}-cpu{}",
            std::env::consts::OS,
            std::env::consts::ARCH,
            cpus
        )
    })
}

/// 返回当前运行二进制的构建身份。
pub fn current_build_identity() -> BuildIdentity {
    let version = env!("CARGO_PKG_VERSION").to_owned();
    let git_commit = option_env!("YUGFS_BUILD_GIT_COMMIT")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let git_dirty = option_env!("YUGFS_BUILD_GIT_DIRTY").and_then(|s| match s.trim() {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    });
    let source_fingerprint = option_env!("YUGFS_BUILD_SOURCE_FINGERPRINT")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let features = option_env!("YUGFS_BUILD_FEATURES")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("default");
    let build_profile = option_env!("YUGFS_BUILD_PROFILE")
        .filter(|s| !s.is_empty())
        .unwrap_or("unknown")
        .to_owned();
    let target_triple = option_env!("YUGFS_BUILD_TARGET")
        .filter(|s| !s.is_empty())
        .unwrap_or("unknown")
        .to_owned();
    let explicit_id = option_env!("YUGFS_BUILD_ID")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let build_id = explicit_id.unwrap_or_else(|| {
        compute_build_id(
            &version,
            git_commit.as_deref(),
            git_dirty,
            source_fingerprint.as_deref(),
            &build_profile,
            &target_triple,
            features,
        )
    });

    BuildIdentity {
        version,
        git_commit,
        git_dirty,
        source_fingerprint,
        build_profile,
        target_triple,
        build_id,
        stats_schema_version: STATS_SCHEMA_VERSION,
    }
}

/// 统计数据持久化结果状态（准确区分完全成功、部分成功、失败与禁用，绝不返回虚假成功）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PersistenceStatus {
    Persisted,
    Partial,
    Failed,
    Disabled,
}

impl PersistenceStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Persisted => "persisted",
            Self::Partial => "partial",
            Self::Failed => "failed",
            Self::Disabled => "disabled",
        }
    }
}

/// 统计事件终态分类。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum OperationStatus {
    Succeeded,
    Failed,
    Cancelled,
}

impl OperationStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "succeeded" => Some(Self::Succeeded),
            "failed" => Some(Self::Failed),
            "cancelled" => Some(Self::Cancelled),
            _ => None,
        }
    }
}

/// 单个根操作的终态统计事件（单次写入，无中间状态）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OperationEvent {
    pub operation_id: String,
    pub build_id: String,
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_commit: Option<String>,
    pub build_profile: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_display_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub volume_id: Option<String>,
    pub kind: String,
    pub started_at_utc_ms: u64,
    pub finished_at_utc_ms: u64,
    pub status: OperationStatus,
    pub duration_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actual_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clone_supported: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clone_verified: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scanned_files: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub logical_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cloned_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub written_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub partial_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovered_items: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub counts_json: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timings_json: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_stage: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_env: Option<String>,
    pub data_complete: bool,
    pub event_schema_version: u32,
}

/// 卷与宿主 VHDX 容量采样点。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VolumeSample {
    pub sample_id: String,
    pub volume_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_generation: Option<String>,
    pub build_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation_id: Option<String>,
    pub sampled_at_utc_ms: u64,
    pub managed: bool,
    pub is_physical_dev_drive: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub virtual_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub volume_used_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub volume_free_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_length: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_allocated_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_free_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_sparse: Option<bool>,
    pub sample_status: String,
    pub trigger: String,
}

/// 深度物理簇采样快照。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeepSample {
    pub sample_id: String,
    pub scope_kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub volume_id: Option<String>,
    pub scope_definition: String,
    pub sampled_at_utc_ms: u64,
    pub build_id: String,
    pub logical_bytes: u64,
    pub deduped_physical_bytes: u64,
    pub shared_physical_bytes: u64,
    pub unique_physical_bytes: u64,
    pub unallocated_bytes: u64,
    pub file_count: u64,
    pub failed_count: u64,
    pub skipped_links: u64,
    pub measurement_complete: bool,
    pub probe_ms: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub caveats: Vec<String>,
}

/// 单条持久化的统计写入失败诊断记录（独立于 SQLite，CLI 退出后仍可追踪）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StatsDiagnosticEntry {
    pub timestamp_utc_ms: u64,
    pub pid: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation_kind: Option<String>,
    pub stage: String,
    pub error_code: String,
    pub message: String,
}

/// 本地统计库状态与诊断信息。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StatsStatus {
    pub enabled: bool,
    pub db_path: String,
    pub db_exists: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub db_size_bytes: Option<u64>,
    pub expected_schema_version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub db_schema_version: Option<u32>,
    pub operation_event_count: u64,
    pub volume_sample_count: u64,
    pub deep_sample_count: u64,
    pub build_count: u64,
    pub project_count: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub earliest_event_utc_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_event_utc_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_volume_sample_utc_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_deep_sample_utc_ms: Option<u64>,
    pub process_write_failures: u64,
    #[serde(default)]
    pub persisted_write_failures: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagnostics_path: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recent_diagnostics: Vec<StatsDiagnosticEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_diagnostic: Option<String>,
    pub current_build: BuildIdentity,
}

/// 将项目键规范化为稳定的低敏感度 `project_id` 与可选显示名。
pub fn project_identity_from_key(
    raw_key: &str,
    hide_display_name: bool,
) -> (String, Option<String>) {
    let mut h = Sha256::new();
    h.update(raw_key.as_bytes());
    let digest = format!("{:x}", h.finalize());
    let project_id = format!("proj-{}", &digest[..16]);
    let display_name = if hide_display_name {
        None
    } else {
        Some(raw_key.to_owned())
    };
    (project_id, display_name)
}
