//! Snapshot Engine：通用工作空间快照创建、查询、校验、恢复、派生与生命周期管理。
//!
//! 存储布局与旧 Baseline 完全隔离：
//! - 快照数据：`<root>\snapshots\<project-key>\<snapshot-id>\`
//! - 快照清单：`<root>\snapshot-records\<snapshot-id>.json`
//!
//! 旧 `baselines/` 与 `baseline-records/` 保持只读可读，不自动解释为完整 Snapshot。

mod create;
mod inspect;
mod integrity;
mod record;
mod recovery;
mod remove;
mod resolve;
#[cfg(test)]
mod tests;

use crate::{
    CancelToken, Counts, Error,
    storage::platform::Id,
    workspace::{
        Initialization,
        immutable::{ImmutableLock, VerifyMode},
        lifecycle::{RecordError, RecordState},
    },
};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

pub use create::create_snapshot;
#[cfg(test)]
pub(in crate::workspace) use create::create_snapshot_with_layout;
pub use inspect::{list_snapshots, snapshot_info};
pub use recovery::recover_snapshots;
pub use remove::{prune_snapshots, remove_snapshot};
pub use resolve::restore_snapshot;

pub(in crate::workspace) use resolve::{materialize_to_dir, resolve_and_lock_snapshot};

pub const SNAPSHOT_FORMAT_VERSION: u32 = 1;

pub(crate) const SNAPSHOT_IMMUTABILITY_MODE: &str =
    "logical-immutable+readonly-attribute+sha256-manifest";

pub(crate) const SNAPSHOT_SOURCE_STABILITY_NOTE: &str = "来源稳定性基于调用方停写声明、协作锁与采集前后树签名复核；ReFS 递归块克隆是文件级操作，不提供 OS 级原子目录快照，不捕获进程内存或项目外部全局缓存。";

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum SnapshotStatus {
    Ready,
    InProgress,
    Incomplete,
    Missing,
    IdentityMismatch,
    Tampered,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum SnapshotCaptureScope {
    #[default]
    SafeDefault,
    TrackedOnly,
    FullWithIgnored,
    CustomPaths {
        include_untracked: bool,
        paths: Vec<String>,
    },
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotFileSemantics {
    pub hardlink_policy: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub original_readonly_paths: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub internal_junctions: Vec<(String, String)>,
    #[serde(default)]
    pub sparse_file_count: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotIntegrity {
    pub algorithm: String,
    pub tree_digest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manifest_digest: Option<String>,
    pub immutability_mode: String,
    pub source_stability_note: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotManifest {
    pub format_version: u32,
    pub snapshot_id: String,
    pub name: String,
    pub project: String,
    pub path: PathBuf,
    pub(crate) id: Id,
    pub source_workspace: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_workspace_id: Option<String>,
    pub is_git_repo: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub main_repo: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_commit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_keep_ref: Option<String>,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
    pub capture_scope: SnapshotCaptureScope,
    pub file_semantics: SnapshotFileSemantics,
    pub file_count: u64,
    pub dir_count: u64,
    pub logical_bytes: u64,
    pub integrity: SnapshotIntegrity,
    pub storage_stats: Counts,
    pub state: RecordState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<RecordError>,
}

#[derive(Clone, Debug)]
pub struct SnapshotCreateOptions {
    pub source: PathBuf,
    pub name: Option<String>,
    pub scope: SnapshotCaptureScope,
    pub source_stable: bool,
    pub allow_copy: bool,
    pub dry_run: bool,
    pub cancel: CancelToken,
}

impl Default for SnapshotCreateOptions {
    fn default() -> Self {
        Self {
            source: ".".into(),
            name: None,
            scope: SnapshotCaptureScope::SafeDefault,
            source_stable: false,
            allow_copy: false,
            dry_run: false,
            cancel: CancelToken::default(),
        }
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Snapshot {
    pub manifest: SnapshotManifest,
    pub status: SnapshotStatus,
    pub management: Initialization,
    pub directory_created: bool,
    pub ready: bool,
    pub warnings: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotIntegrityReport {
    pub snapshot_id: String,
    pub verify_mode: VerifyMode,
    pub fallback_to_full: bool,
    pub intact: bool,
    pub identity_matched: bool,
    pub manifest_digest_ok: bool,
    pub content_verified: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actual_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_file_count: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actual_file_count: Option<u64>,
    pub verify_ms: u64,
    pub warnings: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotInfo {
    pub snapshot_id: String,
    pub name: String,
    pub path: PathBuf,
    pub project: String,
    pub source_workspace: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_workspace_id: Option<String>,
    pub is_git_repo: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_commit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_keep_ref: Option<String>,
    pub capture_scope: SnapshotCaptureScope,
    pub file_semantics: SnapshotFileSemantics,
    pub file_count: u64,
    pub dir_count: u64,
    pub logical_bytes: u64,
    pub storage_stats: Counts,
    pub record_state: RecordState,
    pub status: SnapshotStatus,
    pub active: bool,
    pub directory_exists: bool,
    pub identity_matched: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub integrity_verified: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub integrity: Option<SnapshotIntegrityReport>,
    pub format_version: u32,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<RecordError>,
    pub warnings: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct SnapshotListOptions {
    pub repo: PathBuf,
    pub all: bool,
}

impl Default for SnapshotListOptions {
    fn default() -> Self {
        Self {
            repo: ".".into(),
            all: false,
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotList {
    pub management: Option<Initialization>,
    pub project: Option<String>,
    pub snapshots: Vec<SnapshotInfo>,
    pub errors: Vec<Error>,
}

#[derive(Clone, Debug)]
pub struct SnapshotInfoOptions {
    pub repo: PathBuf,
    pub target: String,
    pub all: bool,
    pub verify: bool,
    pub verify_mode: VerifyMode,
}

impl Default for SnapshotInfoOptions {
    fn default() -> Self {
        Self {
            repo: ".".into(),
            target: String::new(),
            all: false,
            verify: false,
            verify_mode: VerifyMode::FullSha256,
        }
    }
}

#[derive(Clone, Debug)]
pub struct SnapshotRestoreOptions {
    pub repo: PathBuf,
    pub target: String,
    pub name: Option<String>,
    pub path: Option<PathBuf>,
    pub all: bool,
    pub allow_copy: bool,
    pub dry_run: bool,
    pub verify_mode: VerifyMode,
    pub cancel: CancelToken,
}

impl Default for SnapshotRestoreOptions {
    fn default() -> Self {
        Self {
            repo: ".".into(),
            target: String::new(),
            name: None,
            path: None,
            all: false,
            allow_copy: false,
            dry_run: false,
            verify_mode: VerifyMode::FullSha256,
            cancel: CancelToken::default(),
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotRestoreResult {
    pub snapshot_id: String,
    pub snapshot_name: String,
    pub target_path: PathBuf,
    pub workspace_id: Option<String>,
    pub is_git_repo: bool,
    pub counts: Counts,
    pub verify_ms: u64,
    pub dry_run: bool,
    pub warnings: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct SnapshotRemoveOptions {
    pub repo: PathBuf,
    pub target: String,
    pub all: bool,
    pub dry_run: bool,
    pub cancel: CancelToken,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotRemoveResult {
    pub snapshot: SnapshotInfo,
    pub dry_run: bool,
    pub directory_removed: bool,
    pub record_removed: bool,
    pub git_ref_removed: bool,
    pub warnings: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct SnapshotPruneOptions {
    pub repo: PathBuf,
    pub all: bool,
    pub keep: Option<usize>,
    pub dry_run: bool,
    pub cancel: CancelToken,
}

impl Default for SnapshotPruneOptions {
    fn default() -> Self {
        Self {
            repo: ".".into(),
            all: false,
            keep: None,
            dry_run: false,
            cancel: CancelToken::default(),
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotPruneItem {
    pub snapshot_id: String,
    pub name: String,
    pub path: PathBuf,
    pub status: SnapshotStatus,
    pub action: &'static str,
    pub directory_removed: bool,
    pub record_removed: bool,
    pub git_ref_removed: bool,
    pub reason: Option<String>,
    pub warnings: Vec<String>,
    pub error: Option<Error>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotPruneReport {
    pub management: Option<Initialization>,
    pub project: Option<String>,
    pub dry_run: bool,
    pub keep: Option<usize>,
    pub scanned: usize,
    pub removed: usize,
    pub skipped: usize,
    pub failed: usize,
    pub items: Vec<SnapshotPruneItem>,
    pub errors: Vec<Error>,
    pub warnings: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct SnapshotRecoverOptions {
    pub repo: PathBuf,
    pub target: Option<String>,
    pub all: bool,
    pub dry_run: bool,
    pub cancel: CancelToken,
}

impl Default for SnapshotRecoverOptions {
    fn default() -> Self {
        Self {
            repo: ".".into(),
            target: None,
            all: false,
            dry_run: false,
            cancel: CancelToken::default(),
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotRecoverItem {
    pub snapshot_id: String,
    pub name: String,
    pub path: PathBuf,
    pub status: SnapshotStatus,
    pub action: &'static str,
    pub reason: Option<String>,
    pub directory_removed: bool,
    pub record_removed: bool,
    pub git_ref_removed: bool,
    pub warnings: Vec<String>,
    pub error: Option<Error>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotRecoverReport {
    pub management: Option<Initialization>,
    pub project: Option<String>,
    pub dry_run: bool,
    pub scanned: usize,
    pub recovered: usize,
    pub skipped: usize,
    pub failed: usize,
    pub items: Vec<SnapshotRecoverItem>,
    pub errors: Vec<Error>,
    pub warnings: Vec<String>,
}

/// 持有共享读锁的已校验 Snapshot 句柄，供 `workspace::derive` 安全派生使用。
#[derive(Debug)]
pub(in crate::workspace) struct ResolvedSnapshot {
    pub(super) stamp: String,
    pub manifest: SnapshotManifest,
    pub integrity: SnapshotIntegrityReport,
    pub warnings: Vec<String>,
    pub _read_lock: ImmutableLock,
}

#[derive(Clone, Debug, Default)]
pub(in crate::workspace) struct MaterializeReport {
    pub counts: Counts,
    pub transfer_ms: u64,
    pub warnings: Vec<String>,
}
