mod create;
mod inspect;
mod integrity;
mod lock;
mod record;
mod recovery;
mod remove;
mod resolve;
#[cfg(test)]
mod tests;

use super::{
    lifecycle::{RecordError, RecordState},
    profiles::{BuildFacts, Project, Transfer},
    *,
};
use std::collections::BTreeMap;

pub use inspect::{baseline_info, list_baselines};
pub use integrity::{BaselineIntegrityEntry, BaselineIntegrityReport, verify_baseline_integrity};
pub use record::BaselineEntry;
pub use recovery::recover_baselines;
pub use remove::{prune_baselines, remove_baseline};

pub(super) use create::create_baseline;
#[cfg(test)]
pub(super) use create::create_baseline_with_layout;
pub(super) use inspect::{inspect_baseline, load_all_baselines, select_baseline};
pub(super) use integrity::ensure_baseline_integrity;
pub(super) use lock::BaselineLock;
pub(super) use record::{baseline_record_file, read_baseline_record, validate_baseline_path};
pub(super) use resolve::{ResolvedBaseline, has_entry_path, resolve_for_workspace, to_resolved};

/// Baseline 不可变性保证边界标识：
/// 1. 逻辑不可变：应用约定 Baseline 发布后只读消费，不原地修改；
/// 2. 文件系统只读属性保护：发布后对基线内普通文件设置 `FILE_ATTRIBUTE_READONLY`，
///    防止普通外部程序误写，但不替代同权限用户的 OS 隔离；
/// 3. 内容完整性清单：发布时通过安全句柄计算流式 SHA-256 树摘要，读取/派生前在读锁下复核；
/// 4. 非原子快照：ReFS 递归块克隆不提供 OS 级原子目录快照。
pub(crate) const BASELINE_IMMUTABILITY_MODE: &str =
    "logical-immutable+readonly-attribute+sha256-manifest";

/// 来源稳定性保证边界说明：明确区分调用方声明、活跃构建锁/树签名复核与 OS 级冻结。
pub(crate) const BASELINE_SOURCE_STABILITY_NOTE: &str = "来源稳定性基于调用方 --source-stable 声明、活跃构建锁检查与采集前后树签名复核；ReFS 递归块克隆不提供 OS 级原子目录快照，文件只读属性防普通误写但不替代 OS 权限隔离。";

pub(crate) fn mode_label(mode: Mode) -> &'static str {
    match mode {
        Mode::Standard => "standard",
        Mode::Lightweight => "lightweight",
        Mode::CachedCopy => "cached-copy",
        Mode::Auto => "auto",
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum BaselineStatus {
    Ready,
    InProgress,
    Incomplete,
    Missing,
    IdentityMismatch,
    Tampered,
}

#[derive(Clone, Debug)]
pub struct BaselineCreateOptions {
    pub repo: PathBuf,
    pub from: Option<String>,
    pub name: Option<String>,
    pub mode: Mode,
    pub tasks: Vec<String>,
    pub source: Option<PathBuf>,
    pub source_stable: bool,
    pub trust_config: bool,
    pub allow_copy: bool,
    pub dry_run: bool,
    pub cancel: CancelToken,
    pub progress: Option<fn(Progress)>,
}

impl Default for BaselineCreateOptions {
    fn default() -> Self {
        Self {
            repo: ".".into(),
            from: None,
            name: None,
            mode: Mode::Auto,
            tasks: vec![],
            source: None,
            source_stable: false,
            trust_config: false,
            allow_copy: false,
            dry_run: false,
            cancel: CancelToken::default(),
            progress: None,
        }
    }
}

impl BaselineCreateOptions {
    pub(super) fn request<'a>(&self, engine: &'a Engine, source: &Path, dst: &Path) -> Request<'a> {
        let req = engine
            .clone_path(source, dst)
            .cancel_token(self.cancel.clone());
        if let Some(cb) = self.progress {
            req.on_progress(cb)
        } else {
            req
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Baseline {
    pub baseline_id: String,
    pub name: String,
    pub path: PathBuf,
    pub project: String,
    pub repo: PathBuf,
    pub commit: String,
    pub management: Initialization,
    pub requested_mode: Mode,
    pub actual_mode: Mode,
    pub projects: Vec<Project>,
    pub tasks: Vec<String>,
    pub transfers: Vec<Transfer>,
    pub entries: Vec<BaselineEntry>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub build_facts: BTreeMap<String, BuildFacts>,
    pub readonly_protected: bool,
    pub immutability_mode: &'static str,
    pub source_stability_note: &'static str,
    pub warnings: Vec<String>,
    pub directory_created: bool,
    pub ready: bool,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BaselineInfo {
    pub baseline_id: String,
    pub name: String,
    pub path: PathBuf,
    pub project: String,
    pub repo: PathBuf,
    pub main_repo: PathBuf,
    pub commit: String,
    pub tasks: Vec<String>,
    pub requested_mode: Option<Mode>,
    pub actual_mode: Option<Mode>,
    pub record_state: RecordState,
    pub status: BaselineStatus,
    pub active: bool,
    pub directory_exists: bool,
    pub identity_matched: bool,
    pub entries_intact: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub integrity_verified: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub integrity: Option<BaselineIntegrityReport>,
    #[serde(default)]
    pub readonly_protected: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub immutability_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_stability_note: Option<String>,
    pub entries: Vec<BaselineEntry>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub build_facts: BTreeMap<String, BuildFacts>,
    pub total_logical_bytes: u64,
    pub total_cloned_bytes: u64,
    pub total_written_bytes: u64,
    pub prunable: bool,
    pub created_at_ms: Option<u64>,
    pub updated_at_ms: Option<u64>,
    pub last_error: Option<RecordError>,
    pub warnings: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct BaselineListOptions {
    pub repo: PathBuf,
    pub all: bool,
}

impl Default for BaselineListOptions {
    fn default() -> Self {
        Self {
            repo: ".".into(),
            all: false,
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BaselineList {
    pub management: Option<Initialization>,
    pub project: Option<String>,
    pub baselines: Vec<BaselineInfo>,
    pub errors: Vec<Error>,
}

#[derive(Clone, Debug)]
pub struct BaselineInfoOptions {
    pub repo: PathBuf,
    pub target: String,
    pub all: bool,
    pub verify: bool,
}

#[derive(Clone, Debug)]
pub struct BaselineRemoveOptions {
    pub repo: PathBuf,
    pub target: String,
    pub all: bool,
    pub dry_run: bool,
    pub cancel: CancelToken,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BaselineRemoveResult {
    pub baseline: BaselineInfo,
    pub dry_run: bool,
    pub directory_removed: bool,
    pub record_removed: bool,
    pub warnings: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct BaselinePruneOptions {
    pub repo: PathBuf,
    pub all: bool,
    pub keep: Option<usize>,
    pub dry_run: bool,
    pub cancel: CancelToken,
}

impl Default for BaselinePruneOptions {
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
pub struct BaselinePruneItem {
    pub baseline_id: String,
    pub name: String,
    pub path: PathBuf,
    pub status: BaselineStatus,
    pub action: &'static str,
    pub directory_removed: bool,
    pub record_removed: bool,
    pub reason: Option<String>,
    pub warnings: Vec<String>,
    pub error: Option<Error>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BaselinePruneReport {
    pub management: Option<Initialization>,
    pub project: Option<String>,
    pub dry_run: bool,
    pub keep: Option<usize>,
    pub scanned: usize,
    pub removed: usize,
    pub skipped: usize,
    pub failed: usize,
    pub items: Vec<BaselinePruneItem>,
    pub errors: Vec<Error>,
    pub warnings: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct BaselineRecoverOptions {
    pub repo: PathBuf,
    pub target: Option<String>,
    pub all: bool,
    pub dry_run: bool,
    pub cancel: CancelToken,
}

impl Default for BaselineRecoverOptions {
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
pub struct BaselineRecoverItem {
    pub baseline_id: String,
    pub name: String,
    pub path: PathBuf,
    pub status: BaselineStatus,
    pub action: &'static str,
    pub reason: Option<String>,
    pub directory_removed: bool,
    pub record_removed: bool,
    pub warnings: Vec<String>,
    pub error: Option<Error>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BaselineRecoverReport {
    pub management: Option<Initialization>,
    pub project: Option<String>,
    pub dry_run: bool,
    pub scanned: usize,
    pub recovered: usize,
    pub skipped: usize,
    pub failed: usize,
    pub items: Vec<BaselineRecoverItem>,
    pub errors: Vec<Error>,
    pub warnings: Vec<String>,
}
