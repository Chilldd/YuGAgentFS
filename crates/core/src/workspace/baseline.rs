use super::{
    git::Repo,
    lifecycle::{RecordError, RecordState, now_ms, path_eq, resolve_scope},
    profiles::{self, BuildFacts, Project, Transfer},
    *,
};
use std::collections::{BTreeMap, HashMap};

fn baseline_record_version() -> u32 {
    1
}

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

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BaselineEntry {
    pub tasks: Vec<String>,
    pub path: String,
    pub(crate) id: Id,
    pub signature: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_count: Option<u64>,
    pub logical_bytes: u64,
    pub cloned_bytes: u64,
    pub written_bytes: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub workspace_junctions: Vec<(String, String)>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct BaselineRecord {
    #[serde(default = "baseline_record_version")]
    pub version: u32,
    pub baseline_id: String,
    #[serde(default)]
    pub name: Option<String>,
    pub path: PathBuf,
    pub id: Id,
    pub project: String,
    pub repo: PathBuf,
    pub main_repo: PathBuf,
    pub commit: String,
    #[serde(default)]
    pub tasks: Vec<String>,
    #[serde(default)]
    pub requested_mode: Option<Mode>,
    #[serde(default)]
    pub actual_mode: Option<Mode>,
    pub state: RecordState,
    #[serde(default)]
    pub entries: Vec<BaselineEntry>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub build_facts: BTreeMap<String, BuildFacts>,
    #[serde(default)]
    pub readonly_protected: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub immutability_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_stability_note: Option<String>,
    #[serde(default)]
    pub created_at_ms: Option<u64>,
    #[serde(default)]
    pub updated_at_ms: Option<u64>,
    #[serde(default)]
    pub last_error: Option<RecordError>,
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

/// 单个 Baseline 缓存条目的深度完整性校验结果。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct BaselineIntegrityEntry {
    pub path: String,
    pub ok: bool,
    pub identity_matched: bool,
    pub content_verified: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actual_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_file_count: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actual_file_count: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Baseline 深度内容完整性校验报告。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct BaselineIntegrityReport {
    pub baseline_id: String,
    pub intact: bool,
    pub legacy_digest_missing: bool,
    pub entries: Vec<BaselineIntegrityEntry>,
    pub warnings: Vec<String>,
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

#[derive(Debug)]
pub(super) struct ResolvedBaseline {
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

#[derive(Debug)]
pub(super) struct BaselineLock {
    file: File,
}

impl BaselineLock {
    fn file_name(baseline_id: &str) -> Result<String> {
        let f = format!(".lock-{baseline_id}");
        name(&f)?;
        Ok(f)
    }

    pub(super) fn try_shared(records_dir: &File, baseline_id: &str) -> Result<Option<Self>> {
        let fname = Self::file_name(baseline_id)?;
        let file = open_lock_file(records_dir, &fname, true)?;
        if try_lock_file(&file, false)? {
            Ok(Some(Self { file }))
        } else {
            Ok(None)
        }
    }

    pub(super) fn try_exclusive(records_dir: &File, baseline_id: &str) -> Result<Option<Self>> {
        let fname = Self::file_name(baseline_id)?;
        let file = open_lock_file(records_dir, &fname, true)?;
        if try_lock_file(&file, true)? {
            Ok(Some(Self { file }))
        } else {
            Ok(None)
        }
    }

    pub(super) fn is_write_locked(records_dir: &File, baseline_id: &str) -> Result<bool> {
        let fname = Self::file_name(baseline_id)?;
        let file = match open_lock_file(records_dir, &fname, false) {
            Ok(f) => f,
            Err(e) if is_not_found(&e) => return Ok(false),
            Err(e) => return Err(e),
        };
        Ok(!try_lock_file(&file, false)?)
    }

    pub(super) fn unlink(self) {
        let _ = crate::storage::platform::remove(&self.file);
    }
}

pub(super) fn baseline_record_file(baseline_id: &str) -> Result<String> {
    let file = format!("{baseline_id}.json");
    name(&file)?;
    Ok(file)
}

fn save_baseline_record(records_dir: &File, rec: &BaselineRecord, overwrite: bool) -> Result<()> {
    let target = baseline_record_file(&rec.baseline_id)?;
    let tmp = format!(".bl-{}.tmp", operation_id());
    let mut temp = child(records_dir, &tmp, Some(false), false)?;
    let res = write(&mut temp, rec).and_then(|_| {
        if overwrite {
            replace(&temp, records_dir, &target)
        } else {
            publish(&temp, records_dir, &target)
        }
    });
    if let Err(mut e) = res {
        if let Err(cleanup) = crate::storage::platform::remove(&temp) {
            e.message.push_str(&format!("，临时记录清理失败 {cleanup}"));
        }
        return Err(e);
    }
    Ok(())
}

fn delete_baseline_record(records_dir: &File, baseline_id: &str) -> Result<bool> {
    let file = baseline_record_file(baseline_id)?;
    match reopen_owned(records_dir, &file) {
        Ok(f) => {
            reject_link(&f)?;
            crate::storage::platform::remove(&f)?;
            Ok(true)
        }
        Err(e) if is_not_found(&e) => Ok(false),
        Err(e) => Err(e),
    }
}

pub(super) fn read_baseline_record(records_dir: &File, filename: &str) -> Result<BaselineRecord> {
    let f = child(records_dir, filename, None, true)?;
    reject_link(&f)?;
    let rec: BaselineRecord =
        serde_json::from_reader(f).map_err(|_| unsafe_path("Baseline 记录损坏"))?;
    let expected = baseline_record_file(&rec.baseline_id)?;
    if !expected.eq_ignore_ascii_case(filename) {
        return Err(unsafe_path("Baseline 记录名称与标识不匹配"));
    }
    name(&rec.project)?;
    if local(&rec.path)? != rec.path {
        return Err(unsafe_path("Baseline 记录路径无效"));
    }
    for entry in &rec.entries {
        relative(&entry.path)?;
    }
    Ok(rec)
}

pub(super) struct LoadedBaseline {
    pub(super) raw: BaselineRecord,
    pub(super) info: BaselineInfo,
}

pub(super) fn load_all_baselines(
    root: &Path,
    volume: &str,
    project_filter: Option<&str>,
    cancel: &CancelToken,
) -> Result<(Vec<LoadedBaseline>, Vec<Error>)> {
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
        Err(e) if is_not_found(&e) => return Ok((vec![], vec![])),
        Err(e) => return Err(e),
    };

    let mut files = names(records_dir.last(), cancel)?;
    files.sort();
    let mut loaded = vec![];
    let mut errors = vec![];
    for filename in files {
        cancel.check()?;
        if !filename.ends_with(".json") {
            continue;
        }
        let rec_path = records_path.join(&filename);
        let mut rec = match read_baseline_record(records_dir.last(), &filename) {
            Ok(r) => r,
            Err(e) => {
                errors.push(e.stage("inspect").at(&rec_path));
                continue;
            }
        };
        if let Some(filter) = project_filter
            && rec.project != filter
        {
            continue;
        }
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
    Ok((loaded, errors))
}

pub(super) fn inspect_baseline(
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
    let name = rec.name.clone().unwrap_or_else(|| {
        rec.path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(&rec.baseline_id)
            .to_owned()
    });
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

fn entry_allows_internal_junctions(rec: &BaselineRecord, entry: &BaselineEntry) -> bool {
    if !entry.workspace_junctions.is_empty() {
        return true;
    }
    entry.tasks.iter().any(|task| {
        rec.build_facts.get(task).is_some_and(|f| {
            f.stack.as_deref() == Some("pnpm") || f.tool.as_deref() == Some("pnpm")
        })
    })
}

/// 在已持有读锁或受控只读上下文下，对 Baseline 目录及各缓存条目执行深度内容完整性校验
/// （核验目录身份、流式 SHA-256 内容摘要与文件数；旧版无摘要记录给出显式警告）。
pub(super) fn verify_baseline_record_integrity(
    rec: &BaselineRecord,
    volume: &str,
    only_paths: Option<&[String]>,
    cancel: &CancelToken,
) -> Result<BaselineIntegrityReport> {
    cancel.check()?;
    let mut warnings = vec![];
    let mut entry_reports = Vec::new();
    let mut legacy_digest_missing = false;

    let root_chain = match same(&rec.path, volume) {
        Ok(c) => c,
        Err(e) => {
            return Ok(BaselineIntegrityReport {
                baseline_id: rec.baseline_id.clone(),
                intact: false,
                legacy_digest_missing: false,
                entries: vec![],
                warnings: vec![format!("无法安全打开 Baseline 根目录：{}", e.message)],
            });
        }
    };
    let root_is_dir = root_chain
        .last()
        .metadata()
        .map(|m| m.is_dir())
        .unwrap_or(false);
    if !root_is_dir || id(root_chain.last())? != rec.id {
        return Ok(BaselineIntegrityReport {
            baseline_id: rec.baseline_id.clone(),
            intact: false,
            legacy_digest_missing: false,
            entries: vec![],
            warnings: vec!["Baseline 根目录身份或类型与登记记录不符".into()],
        });
    }
    let root_final = final_path(root_chain.last())?;

    if rec.entries.is_empty() {
        return Ok(BaselineIntegrityReport {
            baseline_id: rec.baseline_id.clone(),
            intact: false,
            legacy_digest_missing: false,
            entries: vec![],
            warnings: vec!["Baseline 未包含任何缓存条目".into()],
        });
    }

    for entry in &rec.entries {
        cancel.check()?;
        if let Some(filter) = only_paths
            && !filter.iter().any(|p| p.eq_ignore_ascii_case(&entry.path))
        {
            continue;
        }
        if let Err(e) = relative(&entry.path) {
            entry_reports.push(BaselineIntegrityEntry {
                path: entry.path.clone(),
                ok: false,
                identity_matched: false,
                content_verified: false,
                expected_digest: entry.content_digest.clone(),
                actual_digest: None,
                expected_file_count: entry.file_count,
                actual_file_count: None,
                reason: Some(format!("条目路径非法：{}", e.message)),
            });
            continue;
        }

        let entry_path = rec.path.join(&entry.path);
        let entry_chain = match same(&entry_path, volume) {
            Ok(c) => c,
            Err(e) => {
                entry_reports.push(BaselineIntegrityEntry {
                    path: entry.path.clone(),
                    ok: false,
                    identity_matched: false,
                    content_verified: false,
                    expected_digest: entry.content_digest.clone(),
                    actual_digest: None,
                    expected_file_count: entry.file_count,
                    actual_file_count: None,
                    reason: Some(format!("缓存条目缺失或无法安全打开：{}", e.message)),
                });
                continue;
            }
        };

        let identity_matched = entry_chain.ids.contains(&rec.id)
            && entry_chain
                .last()
                .metadata()
                .map(|m| m.is_dir())
                .unwrap_or(false)
            && id(entry_chain.last()).is_ok_and(|actual| actual == entry.id);

        if !identity_matched {
            entry_reports.push(BaselineIntegrityEntry {
                path: entry.path.clone(),
                ok: false,
                identity_matched: false,
                content_verified: false,
                expected_digest: entry.content_digest.clone(),
                actual_digest: None,
                expected_file_count: entry.file_count,
                actual_file_count: None,
                reason: Some("缓存条目目录身份与 Baseline 登记不符".into()),
            });
            continue;
        }

        let Some(expected_digest) = entry.content_digest.as_deref() else {
            legacy_digest_missing = true;
            warnings.push(format!(
                "Baseline 条目 {} 为旧版记录，缺少内容哈希摘要，仅完成目录身份与元数据核验",
                entry.path
            ));
            entry_reports.push(BaselineIntegrityEntry {
                path: entry.path.clone(),
                ok: true,
                identity_matched: true,
                content_verified: false,
                expected_digest: None,
                actual_digest: None,
                expected_file_count: entry.file_count,
                actual_file_count: None,
                reason: None,
            });
            continue;
        };

        let allow_junctions = entry_allows_internal_junctions(rec, entry);
        match hash_tree_contents_verified(
            entry_chain.last(),
            &entry.id,
            Some(&root_final),
            allow_junctions,
            cancel,
        ) {
            Ok(actual) => {
                let digest_ok = actual.digest == expected_digest;
                let count_ok = entry
                    .file_count
                    .is_none_or(|expected_count| expected_count == actual.file_count);
                let ok = digest_ok && count_ok;
                let reason = if ok {
                    None
                } else if !digest_ok {
                    Some("条目文件内容 SHA-256 摘要与发布清单不匹配，检测到外部篡改".into())
                } else {
                    Some(format!(
                        "条目文件数量与发布清单不匹配（预期 {:?}，实际 {}）",
                        entry.file_count, actual.file_count
                    ))
                };
                entry_reports.push(BaselineIntegrityEntry {
                    path: entry.path.clone(),
                    ok,
                    identity_matched: true,
                    content_verified: true,
                    expected_digest: Some(expected_digest.to_owned()),
                    actual_digest: Some(actual.digest),
                    expected_file_count: entry.file_count,
                    actual_file_count: Some(actual.file_count),
                    reason,
                });
            }
            Err(e) => {
                entry_reports.push(BaselineIntegrityEntry {
                    path: entry.path.clone(),
                    ok: false,
                    identity_matched: true,
                    content_verified: true,
                    expected_digest: Some(expected_digest.to_owned()),
                    actual_digest: None,
                    expected_file_count: entry.file_count,
                    actual_file_count: None,
                    reason: Some(format!("条目内容完整性校验失败：{}", e.message)),
                });
            }
        }
    }

    let intact = !entry_reports.is_empty() && entry_reports.iter().all(|e| e.ok);
    Ok(BaselineIntegrityReport {
        baseline_id: rec.baseline_id.clone(),
        intact,
        legacy_digest_missing,
        entries: entry_reports,
        warnings,
    })
}

/// 强制校验 Baseline 内容完整性；若发现外部篡改，返回明确的 `BASELINE_TAMPERED` 错误，绝不静默使用。
pub(super) fn ensure_baseline_integrity(
    rec: &BaselineRecord,
    volume: &str,
    only_paths: Option<&[String]>,
    cancel: &CancelToken,
) -> Result<Vec<String>> {
    let report = verify_baseline_record_integrity(rec, volume, only_paths, cancel)?;
    if !report.intact {
        let mut details: Vec<String> = report
            .entries
            .iter()
            .filter(|e| !e.ok)
            .map(|e| {
                format!(
                    "{}: {}",
                    e.path,
                    e.reason.as_deref().unwrap_or("完整性校验失败")
                )
            })
            .collect();
        if details.is_empty() {
            details.extend(report.warnings.iter().cloned());
        }
        let mut err = Error::new(
            "BASELINE_TAMPERED",
            "verify",
            format!(
                "检测到受管 Baseline 已被外部篡改，拒绝使用（{}）",
                details.join("；")
            ),
        )
        .at(&rec.path);
        err.data = Some(Box::new(serde_json::json!(report)));
        return Err(err);
    }
    Ok(report.warnings)
}

pub(super) fn select_baseline<'a>(
    records: &'a [LoadedBaseline],
    errors: &[Error],
    target: &str,
) -> Result<&'a LoadedBaseline> {
    if target.is_empty() {
        return Err(invalid("目标 Baseline 标识不能为空"));
    }
    if let Some(found) = records.iter().find(|r| r.info.baseline_id == target) {
        return Ok(found);
    }
    if let Ok(abs) = local(Path::new(target))
        && let Some(found) = records.iter().find(|r| path_eq(&r.info.path, &abs))
    {
        return Ok(found);
    }
    let mut matches: Vec<_> = records
        .iter()
        .filter(|r| {
            r.info.name.eq_ignore_ascii_case(target)
                || r.info
                    .path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .is_some_and(|n| n.eq_ignore_ascii_case(target))
        })
        .collect();
    match matches.len() {
        0 => {
            if let Ok(expected) = baseline_record_file(target)
                && let Some(corrupt) = errors.iter().find(|e| {
                    e.path
                        .as_deref()
                        .and_then(|p| Path::new(p).file_name())
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.eq_ignore_ascii_case(&expected))
                })
            {
                return Err(corrupt.clone());
            }
            Err(Error::new("BASELINE_NOT_FOUND", "locate", "未找到匹配的 Baseline").at(target))
        }
        1 => Ok(matches.remove(0)),
        _ => {
            let ids: Vec<_> = matches
                .iter()
                .map(|m| m.info.baseline_id.as_str())
                .collect();
            Err(Error::new(
                "AMBIGUOUS_TARGET",
                "locate",
                format!(
                    "匹配到多个同名 Baseline，请改用 baselineId：{}",
                    ids.join(", ")
                ),
            )
            .at(target))
        }
    }
}

pub(super) fn validate_baseline_path(path: &Path, root: &Path, project: &str) -> Result<()> {
    name(project)?;
    if leaf(path)?.eq_ignore_ascii_case(crate::MOUNT_NAME)
        || leaf(path)?.eq_ignore_ascii_case(".git")
    {
        return Err(unsafe_path("受管入口或元数据路径拒绝删除").at(path));
    }
    let managed = root.join("baselines").join(project);
    if !parent(path).ok().is_some_and(|p| path_eq(p, &managed)) {
        return Err(unsafe_path("Baseline 路径不在受管目录内，拒绝删除").at(path));
    }
    Ok(())
}

fn cleanup_empty_baseline_project_dir(root: &Path, project: &str, volume: &str) {
    let Ok(parent_chain) = same(&root.join("baselines"), volume) else {
        return;
    };
    let Ok(dir) = reopen_owned(parent_chain.last(), project) else {
        return;
    };
    if is_link(&dir).unwrap_or(true) {
        return;
    }
    if names(&dir, &CancelToken::default())
        .map(|v| v.is_empty())
        .unwrap_or(false)
    {
        let _ = crate::storage::platform::remove(&dir);
    }
}

pub(super) fn has_entry_path(rec: &BaselineRecord, path: &str) -> bool {
    rec.entries
        .iter()
        .any(|e| e.path.eq_ignore_ascii_case(path))
}

pub(super) fn resolve_for_workspace(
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

pub(super) fn to_resolved(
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

pub(super) fn create_baseline(engine: &Engine, o: &BaselineCreateOptions) -> Result<Baseline> {
    o.cancel.check()?;
    let repo = Repo::load(&Options {
        repo: o.repo.clone(),
        from: o.from.clone(),
        ..Options::default()
    })?;
    let info = layout(&repo.main, None)?;
    same(&repo.path, &info.volume)?;
    create_baseline_with_layout(engine, &repo, info, o, true)
}

pub(super) fn create_baseline_with_layout(
    engine: &Engine,
    repo: &Repo,
    info: Initialization,
    o: &BaselineCreateOptions,
    require_managed_init: bool,
) -> Result<Baseline> {
    o.cancel.check()?;
    if o.mode == Mode::Standard {
        return Err(invalid(
            "Baseline 不能使用 standard 模式，请选择 lightweight、cached-copy 或 auto",
        ));
    }
    if !o.source_stable {
        return Err(invalid(
            "创建 Baseline 必须通过 --source-stable 确认来源工作树已停写且产物兼容",
        ));
    }
    let src = local(o.source.as_deref().unwrap_or(&o.repo))?;
    same(&src, &info.volume)?;
    repo.check_source(&src)?;

    let uid = operation_id();
    let short = &digest(&uid)[..12];
    let label = o.name.as_deref().unwrap_or("bl");
    name(label)?;
    let dir = format!("{label}-{short}");
    name(&dir)?;
    let project_dir = info.root.join("baselines").join(&repo.key);
    let path = project_dir.join(&dir);

    let mut warnings = vec![];
    let mut projects = profiles::discover(repo)?;
    let mut tasks = o.tasks.clone();
    let parsed = profiles::parse_full_config(repo, o.trust_config, &mut tasks, &mut warnings)?;
    if parsed.loaded && !parsed.profiles.is_empty() {
        projects.retain(|p| parsed.project_enabled(p));
    }
    tasks.sort();
    tasks.dedup();
    if tasks.is_empty() {
        return Err(invalid(
            "创建 Baseline 须通过 --task 指定任务或信任项目默认任务",
        ));
    }

    let cfg = &parsed.tasks;
    let selections = profiles::resolve_selections(&projects, cfg, &tasks)?;
    let mut transfers = vec![];
    let mut build_facts_map = BTreeMap::new();
    for (task, p, spec) in selections {
        o.cancel.check()?;
        if p.kind == "ambiguous" {
            return Err(
                Error::new("AMBIGUOUS_MANAGER", "plan", "包管理器声明与锁文件冲突").at(&p.root),
            );
        }
        let needed = spec.is_some_and(|t| t.required);
        let paths = profiles::task_inherit_paths(p, spec);
        if paths.is_empty() {
            if needed {
                return Err(invalid("必要任务缺少可继承项"));
            }
            warnings.push(format!("任务 {task} 暂无可捕获的受控缓存路径，已跳过"));
            continue;
        }
        let full_outputs: Vec<String> = paths
            .iter()
            .map(|rel| profiles::join(&p.root, rel))
            .collect();
        let activities = profiles::effective_activities(p, spec);
        if !activities.is_empty() {
            super::lifecycle::check_activity_locks(&src, &full_outputs, &activities, &o.cancel)?;
        }
        let excludes = parsed.excludes_for_task(spec);
        let mut task_captured = vec![];
        for rel in paths {
            let rel_path = profiles::join(&p.root, &rel);
            if !profiles::check_entry_with_excludes(Path::new(&rel_path), &excludes)?
                || !profiles::candidate_for_task(p, &rel, repo, spec)
            {
                if needed || spec.is_some() {
                    return Err(Error::new(
                        "INCOMPATIBLE_CACHE",
                        "plan",
                        "未支持的产物、路径被排除或缺少受控锁文件",
                    )
                    .at(&rel_path));
                }
                warnings.push(format!("路径 {rel_path} 缺少受控锁文件或不受支持，已跳过"));
                continue;
            }
            let allow_hl = profiles::allow_cargo_internal_hardlinks(p, &rel);
            profiles::conflict(&rel_path, &repo.files)?;
            if let Some(existing) = transfers
                .iter_mut()
                .find(|t: &&mut Transfer| t.path == rel_path)
            {
                if existing.excludes() != excludes.as_slice() {
                    return Err(Error::new(
                        "PATH_CONFLICT",
                        "plan",
                        "同一缓存路径被多个任务指定了不同的排除规则",
                    )
                    .at(&rel_path));
                }
                if existing.allow_internal_hardlinks() != allow_hl {
                    return Err(Error::new(
                        "PATH_CONFLICT",
                        "plan",
                        "同一缓存路径被多个任务指定了冲突的硬链接策略",
                    )
                    .at(&rel_path));
                }
                existing.tasks.push(task.clone());
                existing.pnpm_restore |= p.kind == "pnpm";
                task_captured.push(rel_path);
                continue;
            }
            let existing_paths: Vec<_> = transfers.iter().map(|t| t.path.clone()).collect();
            profiles::conflict(&rel_path, &existing_paths)?;
            let from = src.join(&rel_path);
            match Chain::open(&from) {
                Err(e) if !needed && is_not_found(&e) => {
                    warnings.push(format!("来源缺少可选缓存 {rel_path}，已跳过"));
                    continue;
                }
                Err(e) => return Err(e),
                Ok(pin) => {
                    if capabilities(pin.last())?.volume != info.volume {
                        return Err(
                            Error::new("VOLUME_MISMATCH", "plan", "缓存不在项目所在卷").at(&from)
                        );
                    }
                    if !pin.last().metadata()?.is_dir() {
                        return Err(unsafe_path("缓存必须为目录").at(&from));
                    }
                }
            }
            let clone_mode = if o.mode == Mode::CachedCopy {
                CloneMode::Copy
            } else {
                CloneMode::Auto
            };
            let preview = src.join(format!(".yug-bl-preview-{uid}"));
            let filter = profiles::make_entry_filter(rel_path.clone(), excludes.clone());
            let mut req = o.request(engine, &from, &preview).mode(clone_mode);
            if p.kind == "pnpm" {
                req = req
                    .internal_junctions(src.clone(), path.clone())
                    .defer_external_junctions();
            }
            if allow_hl {
                req = req.allow_internal_hardlinks();
            }
            let filtered = req.filtered_detailed(filter, None)?;
            let (plan, signature) = (filtered.plan, filtered.signature);
            if plan.planned.logical_bytes == 0 {
                if needed {
                    return Err(
                        Error::new("INCOMPATIBLE_CACHE", "plan", "必要缓存为空").at(&rel_path)
                    );
                }
                warnings.push(format!("缓存 {rel_path} 为空，已跳过"));
                continue;
            }
            task_captured.push(rel_path.clone());
            transfers.push(
                Transfer::new(vec![task.clone()], from, rel_path, plan, signature)
                    .with_pnpm_restore(p.kind == "pnpm")
                    .with_excludes(excludes.clone())
                    .with_activities(activities.clone())
                    .with_internal_hardlinks(allow_hl),
            );
        }
        if !task_captured.is_empty() {
            let facts = profiles::build_facts::collect_facts(repo, p, spec, &task_captured)?;
            build_facts_map.insert(task, facts);
        }
    }

    if transfers.is_empty() {
        return Err(Error::new(
            "INCOMPATIBLE_CACHE",
            "plan",
            "选定任务无可捕获的有效缓存",
        ));
    }

    // 与 workspace create 保持一致：受信任配置允许收紧 allow_data_copy，不能放宽。
    let effective_allow_copy = o.allow_copy && parsed.storage.allow_data_copy.unwrap_or(true);
    let shared = transfers.iter().any(|t| t.plan.planned.cloned_bytes > 0);
    let actual_mode = match o.mode {
        Mode::CachedCopy if parsed.storage.allow_data_copy == Some(false) => {
            return Err(Error::new(
                "CLONE_UNSUPPORTED",
                "plan",
                "项目配置已禁止普通数据复制（storage.allow_data_copy = false）",
            ));
        }
        Mode::CachedCopy => Mode::CachedCopy,
        _ if shared => Mode::Lightweight,
        Mode::Auto if effective_allow_copy => {
            warnings.push("无可共享整簇，按显式授权改用 CachedCopy 捕获 Baseline".into());
            Mode::CachedCopy
        }
        _ => {
            return Err(Error::new(
                "CLONE_UNSUPPORTED",
                "plan",
                "选定任务无可共享整簇（如确需复制请加 --allow-copy 或 --mode cached-copy）",
            ));
        }
    };

    let cache_profile = mode_label(actual_mode);
    for facts in build_facts_map.values_mut() {
        facts.cache_profile = Some(cache_profile.to_owned());
    }

    let mut bl = Baseline {
        baseline_id: uid,
        name: o.name.clone().unwrap_or(dir),
        path,
        project: repo.key.clone(),
        repo: repo.path.clone(),
        commit: repo.oid.clone(),
        management: info,
        requested_mode: o.mode,
        actual_mode,
        projects,
        tasks,
        transfers,
        entries: vec![],
        build_facts: build_facts_map.clone(),
        readonly_protected: false,
        immutability_mode: BASELINE_IMMUTABILITY_MODE,
        source_stability_note: BASELINE_SOURCE_STABILITY_NOTE,
        warnings,
        directory_created: false,
        ready: false,
    };

    o.cancel.check()?;
    preflight_volume_capacity(&repo.main, &bl.transfers, o.dry_run, &mut bl.warnings)?;
    if o.dry_run {
        return Ok(bl);
    }

    let mut records_pin: Option<Chain> = None;
    let mut saved_record: Option<BaselineRecord> = None;
    let mut _lock: Option<BaselineLock> = None;

    let result = (|| -> Result<()> {
        if require_managed_init {
            let _root = initialize(&mut bl.management)?;
        }
        o.cancel.check()?;
        let records = mkdir(&bl.management.root.join("baseline-records"), false)?;
        let lock =
            BaselineLock::try_exclusive(records.last(), &bl.baseline_id)?.ok_or_else(|| {
                Error::new("BASELINE_IN_USE", "lock", "Baseline 标识正被其他操作占用")
            })?;
        _lock = Some(lock);
        let _dirs = (
            mkdir(parent(&project_dir)?, false)?,
            mkdir(&project_dir, false)?,
        );
        let dst = mkdir(&bl.path, true)?;
        let bl_root_final = final_path(dst.last())?;
        bl.directory_created = true;
        let ts = now_ms();
        let mut rec = BaselineRecord {
            version: 1,
            baseline_id: bl.baseline_id.clone(),
            name: Some(bl.name.clone()),
            path: bl.path.clone(),
            id: id(dst.last())?,
            project: bl.project.clone(),
            repo: bl.repo.clone(),
            main_repo: repo.main.clone(),
            commit: bl.commit.clone(),
            tasks: bl.tasks.clone(),
            requested_mode: Some(bl.requested_mode),
            actual_mode: Some(bl.actual_mode),
            state: RecordState::Creating,
            entries: vec![],
            build_facts: build_facts_map,
            readonly_protected: false,
            immutability_mode: Some(BASELINE_IMMUTABILITY_MODE.to_owned()),
            source_stability_note: Some(BASELINE_SOURCE_STABILITY_NOTE.to_owned()),
            created_at_ms: Some(ts),
            updated_at_ms: Some(ts),
            last_error: None,
        };
        save_baseline_record(records.last(), &rec, false)?;
        records_pin = Some(records);
        saved_record = Some(rec.clone());

        for t in &mut bl.transfers {
            o.cancel.check()?;
            let target = bl.path.join(&t.path);
            let mut cursor = bl.path.clone();
            if let Some(rel_parent) = Path::new(&t.path).parent() {
                for component in rel_parent.iter() {
                    cursor.push(component);
                    mkdir(&cursor, false)?;
                }
            }
            let pin = same(parent(&target)?, &bl.management.volume)?;
            if !pin.ids.contains(&rec.id) {
                return Err(unsafe_path("Baseline 目标逃逸"));
            }
            absent(pin.last(), leaf(&target)?)?;

            if !t.activities().is_empty() {
                super::lifecycle::check_activity_locks(
                    &src,
                    std::slice::from_ref(&t.path),
                    t.activities(),
                    &o.cancel,
                )?;
            }
            let req_mode = if bl.actual_mode == Mode::CachedCopy {
                CloneMode::Copy
            } else {
                t.plan.requested_mode
            };
            let filter = profiles::make_entry_filter(t.path.clone(), t.excludes().to_vec());
            let mut req = o.request(engine, &t.source, &target).mode(req_mode);
            if t.pnpm_restore {
                req = req
                    .internal_junctions(src.clone(), bl.path.clone())
                    .defer_external_junctions();
            }
            if t.allow_internal_hardlinks() {
                req = req.allow_internal_hardlinks();
            }
            let executed = req.filtered_detailed(filter, Some(t.signature()))?;
            let counts = executed.actual.clone().unwrap_or_default();
            t.plan = executed.plan;
            t.actual = executed.actual;
            let workspace_junctions: Vec<(String, String)> = executed
                .junctions
                .into_iter()
                .filter(|j| j.external_to_src)
                .map(|j| (j.path, j.target_rel))
                .collect();
            if t.pnpm_restore {
                profiles::pnpm::rebase_metadata(&src, &bl.path, &t.path)?;
            }
            let entry_pin = same(&target, &bl.management.volume)?;
            if !entry_pin.ids.contains(&rec.id) {
                return Err(unsafe_path("Baseline 缓存条目逃逸"));
            }
            let entry_id = id(entry_pin.last())?;
            // 1) 为已冻结基线内的普通文件设置 OS 只读属性（防普通误写，不替代 OS 权限隔离）。
            set_tree_readonly_verified(entry_pin.last(), &entry_id, true, &o.cancel)?;
            // 2) 锚定已冻结受管目录自身的树元数据签名（包含只读属性与目标 File ID）。
            let frozen_preview = bl.path.join(format!(".yug-bl-seal-{}", bl.baseline_id));
            let seal_filter = profiles::make_entry_filter(t.path.clone(), t.excludes().to_vec());
            let mut seal_req = o
                .request(engine, &target, &frozen_preview)
                .mode(CloneMode::Auto);
            if t.pnpm_restore {
                seal_req = seal_req.internal_junctions(bl.path.clone(), bl.path.clone());
            }
            let (_, frozen_sig, _) = seal_req.filtered(seal_filter, None)?;
            // 3) 计算流式 SHA-256 树内容完整性摘要（用于检出同大小同时间戳的内容篡改）。
            let tree_digest = hash_tree_contents_verified(
                entry_pin.last(),
                &entry_id,
                Some(&bl_root_final),
                t.pnpm_restore,
                &o.cancel,
            )?;
            let entry = BaselineEntry {
                tasks: t.tasks.clone(),
                path: t.path.clone(),
                id: entry_id,
                signature: frozen_sig,
                content_digest: Some(tree_digest.digest),
                file_count: Some(tree_digest.file_count),
                logical_bytes: counts.logical_bytes,
                cloned_bytes: counts.cloned_bytes,
                written_bytes: counts.written_bytes,
                workspace_junctions,
            };
            bl.entries.push(entry.clone());
            rec.entries.push(entry);
        }

        // 发布前复核源活跃构建锁与工作树稳定性。
        for t in &bl.transfers {
            if !t.activities().is_empty() {
                super::lifecycle::check_activity_locks(
                    &src,
                    std::slice::from_ref(&t.path),
                    t.activities(),
                    &o.cancel,
                )?;
            }
        }
        repo.check_source(&src)?;
        rec.readonly_protected = true;
        rec.state = RecordState::Ready;
        rec.updated_at_ms = Some(now_ms());
        let rec_dir = records_pin
            .as_ref()
            .ok_or_else(|| Error::new("INTERNAL_ERROR", "publish", "缺少 Baseline 记录目录句柄"))?
            .last();
        save_baseline_record(rec_dir, &rec, true)?;
        saved_record = Some(rec);
        bl.readonly_protected = true;
        bl.ready = true;
        Ok(())
    })();

    if let Err(mut e) = result {
        if let (Some(records), Some(mut rec)) = (records_pin.as_ref(), saved_record) {
            rec.entries = bl.entries.clone();
            rec.state = if e.code == "CANCELLED" {
                RecordState::Cancelled
            } else {
                RecordState::Failed
            };
            rec.updated_at_ms = Some(now_ms());
            rec.last_error = Some(RecordError::from(&e));
            if let Err(update_err) = save_baseline_record(records.last(), &rec, true) {
                bl.warnings.push(format!(
                    "未能回写失败状态到 Baseline 记录：{}",
                    update_err.message
                ));
            }
        }
        let details = e.data.take();
        e.data = Some(Box::new(
            serde_json::json!({"baseline":bl,"failure":details}),
        ));
        return Err(e);
    }

    Ok(bl)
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

pub fn verify_baseline_integrity(opts: &BaselineInfoOptions) -> Result<BaselineIntegrityReport> {
    let scope = resolve_scope(&opts.repo, opts.all)?;
    let mgmt = scope.management.ok_or_else(|| {
        Error::new(
            "BASELINE_NOT_FOUND",
            "locate",
            "当前卷尚未初始化工作空间管理根",
        )
    })?;
    verify_baseline_integrity_in_root(
        &mgmt.root,
        &scope.volume,
        scope.project_filter.as_deref(),
        &opts.target,
        &CancelToken::default(),
    )
}

pub(super) fn verify_baseline_integrity_in_root(
    root: &Path,
    volume: &str,
    project_filter: Option<&str>,
    target: &str,
    cancel: &CancelToken,
) -> Result<BaselineIntegrityReport> {
    let (loaded, errors) = load_all_baselines(root, volume, project_filter, cancel)?;
    let found = select_baseline(&loaded, &errors, target)?;
    let records_chain = same(&root.join("baseline-records"), volume)?;
    let Some(_read_lock) = BaselineLock::try_shared(records_chain.last(), &found.raw.baseline_id)?
    else {
        return Err(
            Error::new("BASELINE_IN_USE", "verify", "Baseline 正在被创建或清理")
                .at(&found.info.path),
        );
    };
    let fname = baseline_record_file(&found.raw.baseline_id)?;
    let fresh_rec = read_baseline_record(records_chain.last(), &fname)?;
    let report = verify_baseline_record_integrity(&fresh_rec, volume, None, cancel)?;
    if !report.intact {
        let mut details: Vec<String> = report
            .entries
            .iter()
            .filter(|e| !e.ok)
            .map(|e| {
                format!(
                    "{}: {}",
                    e.path,
                    e.reason.as_deref().unwrap_or("完整性校验失败")
                )
            })
            .collect();
        if details.is_empty() {
            details.extend(report.warnings.iter().cloned());
        }
        let mut err = Error::new(
            "BASELINE_TAMPERED",
            "verify",
            format!("检测到受管 Baseline 已被外部篡改（{}）", details.join("；")),
        )
        .at(&fresh_rec.path);
        err.data = Some(Box::new(serde_json::json!(report)));
        return Err(err);
    }
    Ok(report)
}

#[allow(dead_code)]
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

pub fn remove_baseline(opts: &BaselineRemoveOptions) -> Result<BaselineRemoveResult> {
    opts.cancel.check()?;
    let scope = resolve_scope(&opts.repo, opts.all)?;
    let mgmt = scope.management.ok_or_else(|| {
        Error::new(
            "BASELINE_NOT_FOUND",
            "locate",
            "当前卷尚未初始化工作空间管理根",
        )
    })?;
    remove_baseline_in_root(
        &mgmt.root,
        &scope.volume,
        scope.project_filter.as_deref(),
        opts,
    )
}

pub(super) fn remove_baseline_in_root(
    root: &Path,
    volume: &str,
    project_filter: Option<&str>,
    opts: &BaselineRemoveOptions,
) -> Result<BaselineRemoveResult> {
    opts.cancel.check()?;
    let (loaded, errors) = load_all_baselines(root, volume, project_filter, &opts.cancel)?;
    let found = select_baseline(&loaded, &errors, &opts.target)?;
    let target_id = found.raw.baseline_id.clone();

    let records_chain = same(&root.join("baseline-records"), volume)?;
    let lock = BaselineLock::try_exclusive(records_chain.last(), &target_id)?.ok_or_else(|| {
        Error::new(
            "BASELINE_IN_USE",
            "lock",
            "Baseline 正在被其他进程使用、创建或清理，暂不能删除",
        )
        .at(&found.raw.path)
    })?;

    // 持锁后从磁盘重读最新记录，防止并发删除或状态变化。
    let fname = baseline_record_file(&target_id)?;
    let mut rec = match read_baseline_record(records_chain.last(), &fname) {
        Ok(r) => r,
        Err(e) if is_not_found(&e) => {
            return Err(Error::new(
                "BASELINE_NOT_FOUND",
                "locate",
                "目标 Baseline 已被其他进程移除",
            )
            .at(&opts.target));
        }
        Err(e) => return Err(e),
    };

    let info = inspect_baseline(&rec, volume, None);
    if info.status == BaselineStatus::IdentityMismatch {
        return Err(unsafe_path("Baseline 目录身份不符或含不安全链接，拒绝删除").at(&info.path));
    }
    validate_baseline_path(&info.path, root, &info.project)?;
    if info.directory_exists
        && info.identity_matched
        && std::env::current_dir()
            .ok()
            .and_then(|cwd| local(&cwd).ok())
            .is_some_and(|cwd| overlaps(&cwd, &info.path))
    {
        return Err(Error::new(
            "FILE_IN_USE",
            "preflight",
            "当前工作目录位于目标 Baseline 内，请先切换到其他目录后再删除",
        )
        .at(&info.path));
    }

    if opts.dry_run {
        return Ok(BaselineRemoveResult {
            warnings: info.warnings.clone(),
            baseline: info,
            dry_run: true,
            directory_removed: false,
            record_removed: false,
        });
    }

    rec.state = RecordState::Removing;
    rec.updated_at_ms = Some(now_ms());
    save_baseline_record(records_chain.last(), &rec, true)?;

    let mut directory_removed = false;
    if info.directory_exists && info.identity_matched {
        let parent_chain = same(parent(&rec.path)?, volume)?;
        remove_tree_verified(parent_chain.last(), leaf(&rec.path)?, &rec.id, &opts.cancel)?;
        directory_removed = true;
    }
    let record_removed = delete_baseline_record(records_chain.last(), &rec.baseline_id)?;
    cleanup_empty_baseline_project_dir(root, &info.project, volume);
    lock.unlink();

    Ok(BaselineRemoveResult {
        warnings: info.warnings.clone(),
        baseline: info,
        dry_run: false,
        directory_removed,
        record_removed,
    })
}

pub fn prune_baselines(opts: &BaselinePruneOptions) -> Result<BaselinePruneReport> {
    opts.cancel.check()?;
    let scope = resolve_scope(&opts.repo, opts.all)?;
    let Some(mgmt) = scope.management else {
        return Ok(BaselinePruneReport {
            management: None,
            project: scope.project_filter,
            dry_run: opts.dry_run,
            keep: opts.keep,
            scanned: 0,
            removed: 0,
            skipped: 0,
            failed: 0,
            items: vec![],
            errors: vec![],
            warnings: vec![],
        });
    };
    let root = mgmt.root.clone();
    prune_baselines_in_root(
        &root,
        &scope.volume,
        scope.project_filter.as_deref(),
        Some(mgmt),
        opts,
    )
}

pub(super) fn prune_baselines_in_root(
    root: &Path,
    volume: &str,
    project_filter: Option<&str>,
    management: Option<Initialization>,
    opts: &BaselinePruneOptions,
) -> Result<BaselinePruneReport> {
    opts.cancel.check()?;
    let (loaded, mut errors) = load_all_baselines(root, volume, project_filter, &opts.cancel)?;

    let mut report = BaselinePruneReport {
        management,
        project: project_filter.map(str::to_owned),
        dry_run: opts.dry_run,
        keep: opts.keep,
        scanned: loaded.len(),
        removed: 0,
        skipped: 0,
        failed: 0,
        items: vec![],
        errors: vec![],
        warnings: vec![],
    };

    // 按项目计算 ready 基线的保留配额（loaded 已按 created_at_ms 降序排列）。
    let mut ready_seen: HashMap<String, usize> = HashMap::new();
    let records_chain = if !loaded.is_empty() {
        Some(same(&root.join("baseline-records"), volume)?)
    } else {
        None
    };

    for item in loaded {
        opts.cancel.check()?;
        let (is_keep_eviction, reason) = match item.info.status {
            BaselineStatus::Incomplete => (false, Some("清理中断或损坏的 Baseline 残留")),
            BaselineStatus::Missing => (false, Some("清理目录已丢失的悬空 Baseline 记录")),
            BaselineStatus::Ready => {
                let count = ready_seen.entry(item.info.project.clone()).or_insert(0);
                *count += 1;
                if opts.keep.is_some_and(|k| *count > k) {
                    (true, Some("超出 --keep 保留数量，淘汰旧 Baseline"))
                } else {
                    (false, None)
                }
            }
            BaselineStatus::InProgress => {
                report.skipped += 1;
                report.items.push(BaselinePruneItem {
                    baseline_id: item.info.baseline_id,
                    name: item.info.name,
                    path: item.info.path,
                    status: item.info.status,
                    action: "skipped",
                    directory_removed: false,
                    record_removed: false,
                    reason: Some("其他进程正在操作该 Baseline，已跳过".into()),
                    warnings: item.info.warnings,
                    error: None,
                });
                continue;
            }
            BaselineStatus::IdentityMismatch => {
                report.skipped += 1;
                report.items.push(BaselinePruneItem {
                    baseline_id: item.info.baseline_id,
                    name: item.info.name,
                    path: item.info.path,
                    status: item.info.status,
                    action: "skipped",
                    directory_removed: false,
                    record_removed: false,
                    reason: Some("Baseline 目录身份与登记不符，已跳过并需人工核实".into()),
                    warnings: item.info.warnings,
                    error: None,
                });
                continue;
            }
            BaselineStatus::Tampered => {
                report.skipped += 1;
                report.items.push(BaselinePruneItem {
                    baseline_id: item.info.baseline_id,
                    name: item.info.name,
                    path: item.info.path,
                    status: item.info.status,
                    action: "skipped",
                    directory_removed: false,
                    record_removed: false,
                    reason: Some(
                        "Baseline 内容完整性校验失败，请核实后执行 baseline remove".into(),
                    ),
                    warnings: item.info.warnings,
                    error: None,
                });
                continue;
            }
        };

        let Some(reason) = reason else {
            continue;
        };

        let rec_dir = records_chain
            .as_ref()
            .ok_or_else(|| Error::new("INTERNAL_ERROR", "prune", "缺少 Baseline 记录目录句柄"))?
            .last();
        let Some(lock) = BaselineLock::try_exclusive(rec_dir, &item.raw.baseline_id)? else {
            report.skipped += 1;
            report.items.push(BaselinePruneItem {
                baseline_id: item.info.baseline_id,
                name: item.info.name,
                path: item.info.path,
                status: BaselineStatus::InProgress,
                action: "skipped",
                directory_removed: false,
                record_removed: false,
                reason: Some("Baseline 正被其他进程使用或操作，已跳过".into()),
                warnings: item.info.warnings,
                error: None,
            });
            continue;
        };

        // 持排他锁后从磁盘重读记录，避免误删并发刚完成创建的 Ready Baseline。
        let fname = baseline_record_file(&item.raw.baseline_id)?;
        let fresh_rec = match read_baseline_record(rec_dir, &fname) {
            Ok(r) => r,
            Err(e) if is_not_found(&e) => {
                report.skipped += 1;
                report.items.push(BaselinePruneItem {
                    baseline_id: item.info.baseline_id,
                    name: item.info.name,
                    path: item.info.path,
                    status: item.info.status,
                    action: "skipped",
                    directory_removed: false,
                    record_removed: false,
                    reason: Some("Baseline 记录已被其他进程移除，已跳过".into()),
                    warnings: item.info.warnings,
                    error: None,
                });
                continue;
            }
            Err(e) => {
                report.failed += 1;
                errors.push(e.clone());
                report.items.push(BaselinePruneItem {
                    baseline_id: item.info.baseline_id,
                    name: item.info.name,
                    path: item.info.path,
                    status: item.info.status,
                    action: "failed",
                    directory_removed: false,
                    record_removed: false,
                    reason: Some(e.message.clone()),
                    warnings: item.info.warnings,
                    error: Some(e),
                });
                continue;
            }
        };

        let fresh = inspect_baseline(&fresh_rec, volume, None);
        if !is_keep_eviction && fresh.status == BaselineStatus::Ready {
            report.skipped += 1;
            report.items.push(BaselinePruneItem {
                baseline_id: fresh.baseline_id,
                name: fresh.name,
                path: fresh.path,
                status: fresh.status,
                action: "skipped",
                directory_removed: false,
                record_removed: false,
                reason: Some("复检发现 Baseline 已就绪，已跳过".into()),
                warnings: fresh.warnings,
                error: None,
            });
            continue;
        }
        if fresh.status == BaselineStatus::IdentityMismatch {
            report.skipped += 1;
            report.items.push(BaselinePruneItem {
                baseline_id: fresh.baseline_id,
                name: fresh.name,
                path: fresh.path,
                status: fresh.status,
                action: "skipped",
                directory_removed: false,
                record_removed: false,
                reason: Some("复检发现目录身份不符，已跳过".into()),
                warnings: fresh.warnings,
                error: None,
            });
            continue;
        }
        if let Err(e) = validate_baseline_path(&fresh.path, root, &fresh.project) {
            report.skipped += 1;
            report.items.push(BaselinePruneItem {
                baseline_id: fresh.baseline_id,
                name: fresh.name,
                path: fresh.path,
                status: fresh.status,
                action: "skipped",
                directory_removed: false,
                record_removed: false,
                reason: Some(e.message),
                warnings: fresh.warnings,
                error: None,
            });
            continue;
        }

        if opts.dry_run {
            report.removed += 1;
            report.items.push(BaselinePruneItem {
                baseline_id: fresh.baseline_id,
                name: fresh.name,
                path: fresh.path,
                status: fresh.status,
                action: "plan",
                directory_removed: fresh.directory_exists && fresh.identity_matched,
                record_removed: true,
                reason: Some(reason.into()),
                warnings: fresh.warnings,
                error: None,
            });
            continue;
        }

        let mut updating = fresh_rec;
        updating.state = RecordState::Removing;
        updating.updated_at_ms = Some(now_ms());
        let exec = (|| -> Result<(bool, bool)> {
            save_baseline_record(rec_dir, &updating, true)?;
            let mut dir_removed = false;
            if fresh.directory_exists && fresh.identity_matched {
                let parent_chain = same(parent(&updating.path)?, volume)?;
                remove_tree_verified(
                    parent_chain.last(),
                    leaf(&updating.path)?,
                    &updating.id,
                    &opts.cancel,
                )?;
                dir_removed = true;
            }
            let rec_removed = delete_baseline_record(rec_dir, &updating.baseline_id)?;
            cleanup_empty_baseline_project_dir(root, &fresh.project, volume);
            Ok((dir_removed, rec_removed))
        })();

        match exec {
            Ok((directory_removed, record_removed)) => {
                lock.unlink();
                report.removed += 1;
                report.items.push(BaselinePruneItem {
                    baseline_id: fresh.baseline_id,
                    name: fresh.name,
                    path: fresh.path,
                    status: fresh.status,
                    action: "removed",
                    directory_removed,
                    record_removed,
                    reason: Some(reason.into()),
                    warnings: fresh.warnings,
                    error: None,
                });
            }
            Err(e) => {
                report.failed += 1;
                errors.push(e.clone());
                report.items.push(BaselinePruneItem {
                    baseline_id: fresh.baseline_id,
                    name: fresh.name,
                    path: fresh.path,
                    status: fresh.status,
                    action: "failed",
                    directory_removed: false,
                    record_removed: false,
                    reason: Some(e.message.clone()),
                    warnings: fresh.warnings,
                    error: Some(e),
                });
            }
        }
    }

    report.errors = errors;
    if report.failed > 0 {
        let mut e = Error::new(
            "PRUNE_PARTIAL_FAILURE",
            "prune",
            format!("{} 项 Baseline 清理失败", report.failed),
        );
        e.data = Some(Box::new(serde_json::json!(report)));
        return Err(e);
    }
    Ok(report)
}

pub fn recover_baselines(opts: &BaselineRecoverOptions) -> Result<BaselineRecoverReport> {
    opts.cancel.check()?;
    let scope = resolve_scope(&opts.repo, opts.all)?;
    let Some(mgmt) = scope.management else {
        if let Some(target) = &opts.target {
            return Err(Error::new(
                "BASELINE_NOT_FOUND",
                "locate",
                "当前卷尚未初始化工作空间管理根",
            )
            .at(target));
        }
        return Ok(BaselineRecoverReport {
            management: None,
            project: scope.project_filter,
            dry_run: opts.dry_run,
            scanned: 0,
            recovered: 0,
            skipped: 0,
            failed: 0,
            items: vec![],
            errors: vec![],
            warnings: vec![],
        });
    };
    let root = mgmt.root.clone();
    recover_baselines_in_root(
        &root,
        &scope.volume,
        scope.project_filter.as_deref(),
        Some(mgmt),
        opts,
    )
}

pub(super) fn recover_baselines_in_root(
    root: &Path,
    volume: &str,
    project_filter: Option<&str>,
    management: Option<Initialization>,
    opts: &BaselineRecoverOptions,
) -> Result<BaselineRecoverReport> {
    opts.cancel.check()?;
    let (loaded, mut errors) = load_all_baselines(root, volume, project_filter, &opts.cancel)?;

    let targets: Vec<&LoadedBaseline> = if let Some(target) = &opts.target {
        let found = select_baseline(&loaded, &errors, target)?;
        match found.info.status {
            BaselineStatus::InProgress => {
                return Err(Error::new(
                    "BASELINE_IN_USE",
                    "recover",
                    "Baseline 正在被其他进程创建或清理，不能恢复",
                )
                .at(&found.info.path));
            }
            BaselineStatus::IdentityMismatch => {
                return Err(
                    unsafe_path("Baseline 目录身份不符或含不安全链接，拒绝自动恢复清理")
                        .at(&found.info.path),
                );
            }
            BaselineStatus::Ready => {
                return Err(
                    invalid("Baseline 状态正常，无需恢复；如需移除请使用 baseline remove")
                        .at(&found.info.path),
                );
            }
            BaselineStatus::Tampered => {
                return Err(Error::new(
                    "BASELINE_TAMPERED",
                    "recover",
                    "Baseline 内容完整性校验失败，请核实后执行 baseline remove",
                )
                .at(&found.info.path));
            }
            BaselineStatus::Incomplete | BaselineStatus::Missing => vec![found],
        }
    } else {
        loaded.iter().collect()
    };

    let mut report = BaselineRecoverReport {
        management,
        project: project_filter.map(str::to_owned),
        dry_run: opts.dry_run,
        scanned: targets.len(),
        recovered: 0,
        skipped: 0,
        failed: 0,
        items: vec![],
        errors: vec![],
        warnings: vec![],
    };

    let records_chain = if !targets.is_empty() {
        Some(same(&root.join("baseline-records"), volume)?)
    } else {
        None
    };

    for item in targets {
        opts.cancel.check()?;
        let reason = match item.info.status {
            BaselineStatus::Ready => continue,
            BaselineStatus::InProgress => {
                report.skipped += 1;
                report.items.push(BaselineRecoverItem {
                    baseline_id: item.info.baseline_id.clone(),
                    name: item.info.name.clone(),
                    path: item.info.path.clone(),
                    status: item.info.status,
                    action: "skipped",
                    reason: Some("其他进程正在创建或清理该 Baseline，已跳过".into()),
                    directory_removed: false,
                    record_removed: false,
                    warnings: item.info.warnings.clone(),
                    error: None,
                });
                continue;
            }
            BaselineStatus::IdentityMismatch => {
                report.skipped += 1;
                report.items.push(BaselineRecoverItem {
                    baseline_id: item.info.baseline_id.clone(),
                    name: item.info.name.clone(),
                    path: item.info.path.clone(),
                    status: item.info.status,
                    action: "skipped",
                    reason: Some("Baseline 目录身份与登记不符，已保守跳过并需人工核实".into()),
                    directory_removed: false,
                    record_removed: false,
                    warnings: item.info.warnings.clone(),
                    error: None,
                });
                continue;
            }
            BaselineStatus::Tampered => {
                report.skipped += 1;
                report.items.push(BaselineRecoverItem {
                    baseline_id: item.info.baseline_id.clone(),
                    name: item.info.name.clone(),
                    path: item.info.path.clone(),
                    status: item.info.status,
                    action: "skipped",
                    reason: Some(
                        "Baseline 内容完整性校验失败，已保守跳过，请核实后执行 baseline remove"
                            .into(),
                    ),
                    directory_removed: false,
                    record_removed: false,
                    warnings: item.info.warnings.clone(),
                    error: None,
                });
                continue;
            }
            BaselineStatus::Incomplete => "清理中断、失败或残缺的 Baseline 残留",
            BaselineStatus::Missing => "清理目录已丢失的悬空 Baseline 记录",
        };

        let rec_dir = records_chain
            .as_ref()
            .ok_or_else(|| Error::new("INTERNAL_ERROR", "recover", "缺少 Baseline 记录目录句柄"))?
            .last();
        let Some(lock) = BaselineLock::try_exclusive(rec_dir, &item.raw.baseline_id)? else {
            if opts.target.is_some() {
                return Err(Error::new(
                    "BASELINE_IN_USE",
                    "recover",
                    "Baseline 正在被其他进程读取、创建或清理，暂不能恢复",
                )
                .at(&item.info.path));
            }
            report.skipped += 1;
            report.items.push(BaselineRecoverItem {
                baseline_id: item.info.baseline_id.clone(),
                name: item.info.name.clone(),
                path: item.info.path.clone(),
                status: BaselineStatus::InProgress,
                action: "skipped",
                reason: Some("Baseline 正被其他进程读取或操作，已跳过".into()),
                directory_removed: false,
                record_removed: false,
                warnings: item.info.warnings.clone(),
                error: None,
            });
            continue;
        };

        // 持排他锁后重读磁盘最新记录，避开并发刚完成发布或被移除的瞬态窗口。
        let fname = baseline_record_file(&item.raw.baseline_id)?;
        let fresh_rec = match read_baseline_record(rec_dir, &fname) {
            Ok(r) => r,
            Err(e) if is_not_found(&e) => {
                report.skipped += 1;
                report.items.push(BaselineRecoverItem {
                    baseline_id: item.info.baseline_id.clone(),
                    name: item.info.name.clone(),
                    path: item.info.path.clone(),
                    status: item.info.status,
                    action: "skipped",
                    reason: Some("Baseline 记录已被其他进程移除，已跳过".into()),
                    directory_removed: false,
                    record_removed: false,
                    warnings: item.info.warnings.clone(),
                    error: None,
                });
                continue;
            }
            Err(e) => {
                if opts.target.is_some() {
                    return Err(e);
                }
                report.failed += 1;
                errors.push(e.clone());
                report.items.push(BaselineRecoverItem {
                    baseline_id: item.info.baseline_id.clone(),
                    name: item.info.name.clone(),
                    path: item.info.path.clone(),
                    status: item.info.status,
                    action: "failed",
                    reason: Some(e.message.clone()),
                    directory_removed: false,
                    record_removed: false,
                    warnings: item.info.warnings.clone(),
                    error: Some(e),
                });
                continue;
            }
        };

        let fresh = inspect_baseline(&fresh_rec, volume, None);
        if fresh.status == BaselineStatus::Ready {
            report.skipped += 1;
            report.items.push(BaselineRecoverItem {
                baseline_id: fresh.baseline_id,
                name: fresh.name,
                path: fresh.path,
                status: fresh.status,
                action: "skipped",
                reason: Some("复检发现 Baseline 已就绪，已跳过".into()),
                directory_removed: false,
                record_removed: false,
                warnings: fresh.warnings,
                error: None,
            });
            continue;
        }
        if fresh.status == BaselineStatus::IdentityMismatch {
            if opts.target.is_some() {
                return Err(
                    unsafe_path("Baseline 目录身份不符或含不安全链接，拒绝自动恢复清理")
                        .at(&fresh.path),
                );
            }
            report.skipped += 1;
            report.items.push(BaselineRecoverItem {
                baseline_id: fresh.baseline_id,
                name: fresh.name,
                path: fresh.path,
                status: fresh.status,
                action: "skipped",
                reason: Some("复检发现目录身份不符，已保守跳过并需人工核实".into()),
                directory_removed: false,
                record_removed: false,
                warnings: fresh.warnings,
                error: None,
            });
            continue;
        }
        if let Err(e) = validate_baseline_path(&fresh.path, root, &fresh.project) {
            if opts.target.is_some() {
                return Err(e);
            }
            report.skipped += 1;
            report.items.push(BaselineRecoverItem {
                baseline_id: fresh.baseline_id,
                name: fresh.name,
                path: fresh.path,
                status: fresh.status,
                action: "skipped",
                reason: Some(e.message),
                directory_removed: false,
                record_removed: false,
                warnings: fresh.warnings,
                error: None,
            });
            continue;
        }
        if fresh.directory_exists
            && fresh.identity_matched
            && std::env::current_dir()
                .ok()
                .and_then(|cwd| local(&cwd).ok())
                .is_some_and(|cwd| overlaps(&cwd, &fresh.path))
        {
            let err = Error::new(
                "FILE_IN_USE",
                "preflight",
                "当前工作目录位于目标 Baseline 内，请先切换到其他目录后再恢复清理",
            )
            .at(&fresh.path);
            if opts.target.is_some() {
                return Err(err);
            }
            report.skipped += 1;
            report.items.push(BaselineRecoverItem {
                baseline_id: fresh.baseline_id,
                name: fresh.name,
                path: fresh.path,
                status: fresh.status,
                action: "skipped",
                reason: Some(err.message),
                directory_removed: false,
                record_removed: false,
                warnings: fresh.warnings,
                error: None,
            });
            continue;
        }

        if opts.dry_run {
            report.recovered += 1;
            report.items.push(BaselineRecoverItem {
                baseline_id: fresh.baseline_id,
                name: fresh.name,
                path: fresh.path,
                status: fresh.status,
                action: "plan",
                reason: Some(reason.into()),
                directory_removed: fresh.directory_exists && fresh.identity_matched,
                record_removed: true,
                warnings: fresh.warnings,
                error: None,
            });
            continue;
        }

        let mut updating = fresh_rec;
        updating.state = RecordState::Removing;
        updating.updated_at_ms = Some(now_ms());
        let exec = (|| -> Result<(bool, bool)> {
            save_baseline_record(rec_dir, &updating, true)?;
            let mut dir_removed = false;
            if fresh.directory_exists && fresh.identity_matched {
                let parent_chain = same(parent(&updating.path)?, volume)?;
                remove_tree_verified(
                    parent_chain.last(),
                    leaf(&updating.path)?,
                    &updating.id,
                    &opts.cancel,
                )?;
                dir_removed = true;
            }
            let rec_removed = delete_baseline_record(rec_dir, &updating.baseline_id)?;
            cleanup_empty_baseline_project_dir(root, &fresh.project, volume);
            Ok((dir_removed, rec_removed))
        })();

        match exec {
            Ok((directory_removed, record_removed)) => {
                lock.unlink();
                report.recovered += 1;
                report.items.push(BaselineRecoverItem {
                    baseline_id: fresh.baseline_id,
                    name: fresh.name,
                    path: fresh.path,
                    status: fresh.status,
                    action: "recovered",
                    reason: Some(reason.into()),
                    directory_removed,
                    record_removed,
                    warnings: fresh.warnings,
                    error: None,
                });
            }
            Err(e) => {
                report.failed += 1;
                errors.push(e.clone());
                report.items.push(BaselineRecoverItem {
                    baseline_id: fresh.baseline_id,
                    name: fresh.name,
                    path: fresh.path,
                    status: fresh.status,
                    action: "failed",
                    reason: Some(e.message.clone()),
                    directory_removed: false,
                    record_removed: false,
                    warnings: fresh.warnings,
                    error: Some(e),
                });
            }
        }
    }

    if opts.target.is_none() {
        if !errors.is_empty() {
            report
                .warnings
                .push("存在损坏或无法读取的 Baseline 记录，已暂停孤立临时残留清理以防误删".into());
        } else {
            recover_orphan_baseline_temps(
                root,
                volume,
                project_filter,
                opts.dry_run,
                &opts.cancel,
                &mut report,
                &mut errors,
            )?;
        }
    }

    report.errors = errors;
    if report.failed > 0 {
        let mut e = Error::new(
            "RECOVER_PARTIAL_FAILURE",
            "recover",
            format!("{} 项 Baseline 恢复清理失败", report.failed),
        );
        e.data = Some(Box::new(serde_json::json!(report)));
        return Err(e);
    }
    Ok(report)
}

fn remove_temp_file_verified(parent: &File, entry: &str, expected: &Id, path: &Path) -> Result<()> {
    let f = reopen_owned(parent, entry)?;
    reject_link(&f)?;
    if id(&f)? != *expected {
        return Err(unsafe_path("临时残留文件身份已改变，停止清理").at(path));
    }
    if f.metadata()?.is_dir() {
        return Err(unsafe_path("临时残留文件类型已改变，停止清理").at(path));
    }
    crate::storage::platform::remove(&f)
}

fn recover_orphan_baseline_temps(
    root: &Path,
    volume: &str,
    project_filter: Option<&str>,
    dry_run: bool,
    cancel: &CancelToken,
    report: &mut BaselineRecoverReport,
    errors: &mut Vec<Error>,
) -> Result<()> {
    let bl_root = root.join("baselines");
    let bl_root_chain = match same(&bl_root, volume) {
        Ok(c) => c,
        Err(e) if is_not_found(&e) => return Ok(()),
        Err(e) => return Err(e),
    };

    let project_dirs: Vec<String> = if let Some(proj) = project_filter {
        vec![proj.to_owned()]
    } else {
        let mut dirs = vec![];
        let mut children = names(bl_root_chain.last(), cancel)?;
        children.sort();
        for entry in children {
            cancel.check()?;
            if let Ok(h) = child(bl_root_chain.last(), &entry, None, false)
                && !is_link(&h).unwrap_or(true)
                && h.metadata().map(|m| m.is_dir()).unwrap_or(false)
            {
                dirs.push(entry);
            }
        }
        dirs
    };

    let (all_baselines, _) = load_all_baselines(root, volume, None, cancel)?;
    for proj in project_dirs {
        cancel.check()?;
        let proj_path = bl_root.join(&proj);
        let proj_chain = match same(&proj_path, volume) {
            Ok(c) => c,
            Err(e) if is_not_found(&e) => continue,
            Err(e) => return Err(e),
        };
        if !proj_chain.last().metadata()?.is_dir() {
            continue;
        }
        let mut entries = names(proj_chain.last(), cancel)?;
        entries.sort();
        let orphans: Vec<String> = entries
            .into_iter()
            .filter(|e| super::lifecycle::is_operation_temp_name(e))
            .collect();
        if orphans.is_empty() {
            continue;
        }

        let has_active = all_baselines
            .iter()
            .any(|b| b.raw.project == proj && b.info.active);
        if has_active {
            report.warnings.push(format!(
                "项目 {proj} 存在活跃 Baseline 操作，已跳过 {} 项孤立临时残留清理",
                orphans.len()
            ));
            continue;
        }

        let mut cleaned_any = false;
        for entry in orphans {
            cancel.check()?;
            let item_path = proj_path.join(&entry);
            if all_baselines
                .iter()
                .any(|b| overlaps(&b.raw.path, &item_path))
            {
                report.warnings.push(format!(
                    "临时条目与已登记 Baseline 路径重叠，已跳过：{}",
                    item_path.display()
                ));
                continue;
            }
            let handle = match reopen_owned(proj_chain.last(), &entry) {
                Ok(h) => h,
                Err(e) if is_not_found(&e) => continue,
                Err(e) => {
                    report.warnings.push(format!(
                        "无法打开临时残留 {}：{}",
                        item_path.display(),
                        e.message
                    ));
                    continue;
                }
            };
            if is_link(&handle).unwrap_or(true) {
                report.warnings.push(format!(
                    "临时残留为重解析点，已保守跳过：{}",
                    item_path.display()
                ));
                continue;
            }
            let item_id = match id(&handle) {
                Ok(v) => v,
                Err(e) => {
                    report.warnings.push(format!(
                        "无法读取临时残留身份 {}：{}",
                        item_path.display(),
                        e.message
                    ));
                    continue;
                }
            };
            let is_dir = handle.metadata().map(|m| m.is_dir()).unwrap_or(false);
            drop(handle);

            report.scanned += 1;
            if dry_run {
                report.recovered += 1;
                report.items.push(BaselineRecoverItem {
                    baseline_id: entry.clone(),
                    name: entry,
                    path: item_path,
                    status: BaselineStatus::Incomplete,
                    action: "plan",
                    reason: Some("清理孤立临时残留（.yugfs-*）".into()),
                    directory_removed: true,
                    record_removed: false,
                    warnings: vec![],
                    error: None,
                });
                continue;
            }

            let exec = if is_dir {
                remove_tree_verified(proj_chain.last(), &entry, &item_id, cancel)
            } else {
                remove_temp_file_verified(proj_chain.last(), &entry, &item_id, &item_path)
            };
            match exec {
                Ok(()) => {
                    cleaned_any = true;
                    report.recovered += 1;
                    report.items.push(BaselineRecoverItem {
                        baseline_id: entry.clone(),
                        name: entry,
                        path: item_path,
                        status: BaselineStatus::Incomplete,
                        action: "recovered",
                        reason: Some("已清理孤立临时残留（.yugfs-*）".into()),
                        directory_removed: true,
                        record_removed: false,
                        warnings: vec![],
                        error: None,
                    });
                }
                Err(e) => {
                    report.failed += 1;
                    errors.push(e.clone());
                    report.items.push(BaselineRecoverItem {
                        baseline_id: entry.clone(),
                        name: entry,
                        path: item_path,
                        status: BaselineStatus::Incomplete,
                        action: "failed",
                        reason: Some(e.message.clone()),
                        directory_removed: false,
                        record_removed: false,
                        warnings: vec![],
                        error: Some(e),
                    });
                }
            }
        }
        if cleaned_any {
            cleanup_empty_baseline_project_dir(root, &proj, volume);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::git::RepoRef;
    use std::{fs, process::Command, sync::mpsc, thread, time::Duration};

    fn test_git(p: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .current_dir(p)
            .env_clear()
            .envs(
                std::env::vars_os()
                    .filter(|(k, _)| !k.to_string_lossy().to_ascii_uppercase().starts_with("GIT_")),
            )
            .env("GIT_CONFIG_GLOBAL", "NUL")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args([
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@localhost",
                "-c",
                "core.hooksPath=NUL",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    struct Fixture {
        _temp: tempfile::TempDir,
        repo: PathBuf,
        root: PathBuf,
        volume: String,
        project_key: String,
    }

    impl Fixture {
        fn new() -> Self {
            let temp = tempfile::tempdir().unwrap();
            let base = local(temp.path()).unwrap();
            let repo = base.join("repo");
            let root = base.join("mgmt");
            fs::create_dir_all(&repo).unwrap();
            fs::create_dir_all(&root).unwrap();
            test_git(&repo, &["init", "-q", "-b", "main"]);
            test_git(&repo, &["config", "--local", "core.autocrlf", "false"]);
            for (file, data) in [
                ("Cargo.toml", "[package]\nname='fixture'\nversion='1.0.0'"),
                ("Cargo.lock", "# lock"),
                ("package.json", r#"{"dependencies":{"vite":"6"}}"#),
                ("package-lock.json", "{}"),
                (".gitignore", "/target/\n/node_modules/\n"),
                ("src.txt", "v1\n"),
            ] {
                fs::write(repo.join(file), data).unwrap();
            }
            test_git(&repo, &["add", "."]);
            test_git(&repo, &["commit", "-qm", "init"]);
            fs::create_dir_all(repo.join("target")).unwrap();
            fs::write(repo.join("target/cache.bin"), b"cached-cargo-v1").unwrap();
            fs::write(repo.join("target/.cargo-lock"), b"").unwrap();
            fs::create_dir_all(repo.join("node_modules/.vite")).unwrap();
            fs::write(repo.join("node_modules/pkg.js"), b"module.exports=1").unwrap();
            fs::write(repo.join("node_modules/.vite/tmp"), b"ignored").unwrap();

            let info = RepoRef::load(&repo).unwrap();
            let volume = capabilities(Chain::open(&repo).unwrap().last())
                .unwrap()
                .volume;
            Self {
                _temp: temp,
                repo,
                root,
                volume,
                project_key: info.key,
            }
        }

        fn init_info(&self) -> Initialization {
            Initialization {
                volume: self.volume.clone(),
                root: self.root.clone(),
                needs_init: false,
                initialized: true,
            }
        }

        fn capture(&self, name: &str, tasks: Vec<&str>, dry_run: bool) -> Result<Baseline> {
            let repo = Repo::load(&Options {
                repo: self.repo.clone(),
                ..Options::default()
            })?;
            let opts = BaselineCreateOptions {
                repo: self.repo.clone(),
                name: Some(name.into()),
                mode: Mode::CachedCopy,
                tasks: tasks.into_iter().map(str::to_owned).collect(),
                source: None, // 故意省略 source，验证默认回落至 --repo 而非当前进程工作目录
                source_stable: true,
                dry_run,
                ..BaselineCreateOptions::default()
            };
            create_baseline_with_layout(&Engine::new(), &repo, self.init_info(), &opts, false)
        }
    }

    #[test]
    fn baseline_capture_and_workspace_inherit_end_to_end() {
        let fx = Fixture::new();
        let engine = Engine::new();

        // 缺少 --source-stable 必须拒绝
        let repo = Repo::load(&Options {
            repo: fx.repo.clone(),
            ..Options::default()
        })
        .unwrap();
        let no_stable = create_baseline_with_layout(
            &engine,
            &repo,
            fx.init_info(),
            &BaselineCreateOptions {
                repo: fx.repo.clone(),
                mode: Mode::CachedCopy,
                tasks: vec![".:cargo".into()],
                source: Some(fx.repo.clone()),
                source_stable: false,
                ..BaselineCreateOptions::default()
            },
            false,
        )
        .unwrap_err();
        assert_eq!(no_stable.code, "INVALID_ARGUMENT");

        // dry-run 不创建目录与记录
        let preview = fx.capture("base", vec![".:cargo", ".:npm"], true).unwrap();
        assert!(!preview.directory_created);
        assert!(!preview.ready);
        assert!(!preview.path.exists());
        assert_eq!(preview.transfers.len(), 2);

        // 真实捕获 Baseline（含 .cargo-lock 和 .vite 过滤）
        let bl = fx.capture("base", vec![".:cargo", ".:npm"], false).unwrap();
        assert!(bl.ready);
        assert_eq!(bl.actual_mode, Mode::CachedCopy);
        assert_eq!(bl.entries.len(), 2);
        assert!(bl.path.join("target/cache.bin").exists());
        assert!(!bl.path.join("target/.cargo-lock").exists());
        assert!(bl.path.join("node_modules/pkg.js").exists());
        assert!(!bl.path.join("node_modules/.vite").exists());

        // list 与 info 核对
        let listed =
            list_baselines_in_root(&fx.root, &fx.volume, Some(&fx.project_key), None).unwrap();
        assert_eq!(listed.baselines.len(), 1);
        assert_eq!(listed.baselines[0].status, BaselineStatus::Ready);
        assert!(listed.baselines[0].entries_intact);
        let by_name =
            baseline_info_in_root(&fx.root, &fx.volume, Some(&fx.project_key), "base").unwrap();
        assert_eq!(by_name.baseline_id, bl.baseline_id);

        // 修改源主仓的缓存与跟踪文件，验证受管 Baseline 与源彻底解耦
        fs::write(fx.repo.join("target/cache.bin"), b"mutated-in-source").unwrap();
        fs::write(fx.repo.join("src.txt"), "dirty-source\n").unwrap();

        // 1) 自动匹配 Baseline（不传 --source、不传 --baseline、不传 --source-stable）
        let wt1 = fx.root.join("wt-auto");
        test_git(
            &fx.repo,
            &[
                "worktree",
                "add",
                "--detach",
                "--",
                wt1.to_str().unwrap(),
                &repo.oid,
            ],
        );
        let auto_opts = Options {
            repo: fx.repo.clone(),
            mode: Mode::CachedCopy,
            tasks: vec![".:cargo".into()],
            ..Options::default()
        };
        let mut ws = Workspace {
            workspace_id: operation_id(),
            name: "wt-auto".into(),
            path: wt1.clone(),
            project: repo.key.clone(),
            repo: repo.path.clone(),
            commit: repo.oid.clone(),
            branch: None,
            management: fx.init_info(),
            requested_mode: auto_opts.mode,
            actual_mode: Mode::Standard,
            baseline_id: None,
            projects: vec![],
            tasks: vec![],
            transfers: vec![],
            next_actions: vec![],
            warnings: vec![],
            directory_created: true,
            workspace_created: true,
            preparation_required: false,
            source_ready: true,
            cache_complete: false,
        };
        let src = profiles::plan(&engine, &repo, &auto_opts, &mut ws).unwrap();
        assert_eq!(ws.baseline_id.as_deref(), Some(bl.baseline_id.as_str()));
        assert_eq!(ws.actual_mode, Mode::CachedCopy);
        profiles::execute(&engine, &repo, &auto_opts, &mut ws, src.as_ref()).unwrap();
        assert_eq!(
            fs::read(wt1.join("target/cache.bin")).unwrap(),
            b"cached-cargo-v1"
        );

        // 2) 显式 --baseline 且省略 --task，自动继承 Baseline 的全部任务
        let explicit_opts = Options {
            repo: fx.repo.clone(),
            mode: Mode::CachedCopy,
            baseline: Some("base".into()),
            ..Options::default()
        };
        let mut ws2 = Workspace {
            workspace_id: operation_id(),
            name: "wt-explicit".into(),
            path: fx.root.join("wt-explicit"),
            project: repo.key.clone(),
            repo: repo.path.clone(),
            commit: repo.oid.clone(),
            branch: None,
            management: fx.init_info(),
            requested_mode: explicit_opts.mode,
            actual_mode: Mode::Standard,
            baseline_id: None,
            projects: vec![],
            tasks: vec![],
            transfers: vec![],
            next_actions: vec![],
            warnings: vec![],
            directory_created: false,
            workspace_created: false,
            preparation_required: false,
            source_ready: false,
            cache_complete: false,
        };
        let _ = profiles::plan(&engine, &repo, &explicit_opts, &mut ws2).unwrap();
        assert_eq!(ws2.baseline_id.as_deref(), Some(bl.baseline_id.as_str()));
        assert_eq!(ws2.transfers.len(), 2);

        // 3) 参数互斥与 Standard 模式校验
        let conflict_opts = Options {
            repo: fx.repo.clone(),
            mode: Mode::CachedCopy,
            source: Some(fx.repo.clone()),
            baseline: Some("base".into()),
            ..Options::default()
        };
        assert_eq!(
            profiles::plan(&engine, &repo, &conflict_opts, &mut ws2)
                .err()
                .unwrap()
                .code,
            "INVALID_ARGUMENT"
        );
        let std_opts = Options {
            repo: fx.repo.clone(),
            mode: Mode::Standard,
            baseline: Some("base".into()),
            ..Options::default()
        };
        assert_eq!(
            profiles::plan(&engine, &repo, &std_opts, &mut ws2)
                .err()
                .unwrap()
                .code,
            "INVALID_ARGUMENT"
        );

        // 4) 验证 Baseline 文件只读保护生效（普通写入被 OS 拒绝），外部清只读后篡改内容必须报 BASELINE_TAMPERED
        let cache_bin = bl.path.join("target/cache.bin");
        assert!(bl.readonly_protected);
        assert!(fs::metadata(&cache_bin).unwrap().permissions().readonly());
        let write_blocked = fs::write(&cache_bin, b"tampered-by-outsider").unwrap_err();
        assert_eq!(write_blocked.kind(), std::io::ErrorKind::PermissionDenied);

        // 验证派生工作空间中恢复的缓存文件已解除只读属性，可正常写入构建产物
        assert!(
            !fs::metadata(wt1.join("target/cache.bin"))
                .unwrap()
                .permissions()
                .readonly()
        );
        fs::write(wt1.join("target/cache.bin"), b"ws-local-write").unwrap();

        let clear_ro = |p: &Path| {
            use windows::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_NORMAL, SetFileAttributesW};
            use windows::core::HSTRING;
            unsafe {
                SetFileAttributesW(&HSTRING::from(p.as_os_str()), FILE_ATTRIBUTE_NORMAL).unwrap();
            }
        };
        clear_ro(&cache_bin);
        fs::write(&cache_bin, b"tampered-by-outsider").unwrap();
        let mut ws3 = Workspace {
            workspace_id: operation_id(),
            name: "wt-tampered".into(),
            path: fx.root.join("wt-tampered"),
            project: repo.key.clone(),
            repo: repo.path.clone(),
            commit: repo.oid.clone(),
            branch: None,
            management: fx.init_info(),
            requested_mode: auto_opts.mode,
            actual_mode: Mode::Standard,
            baseline_id: None,
            projects: vec![],
            tasks: vec![],
            transfers: vec![],
            next_actions: vec![],
            warnings: vec![],
            directory_created: false,
            workspace_created: false,
            preparation_required: false,
            source_ready: false,
            cache_complete: false,
        };
        let tampered_err = profiles::plan(&engine, &repo, &auto_opts, &mut ws3)
            .err()
            .unwrap();
        assert_eq!(tampered_err.code, "BASELINE_TAMPERED");

        // 5) 新提交无匹配 Baseline 时：Auto 回退 Standard，CachedCopy 报 BASELINE_NOT_FOUND
        test_git(&fx.repo, &["add", "src.txt"]);
        test_git(&fx.repo, &["commit", "-qm", "v2"]);
        let repo_v2 = Repo::load(&Options {
            repo: fx.repo.clone(),
            ..Options::default()
        })
        .unwrap();
        let mut ws_auto_fb = Workspace {
            workspace_id: operation_id(),
            name: "wt-fb".into(),
            path: fx.root.join("wt-fb"),
            project: repo_v2.key.clone(),
            repo: repo_v2.path.clone(),
            commit: repo_v2.oid.clone(),
            branch: None,
            management: fx.init_info(),
            requested_mode: Mode::Auto,
            actual_mode: Mode::Standard,
            baseline_id: None,
            projects: vec![],
            tasks: vec![],
            transfers: vec![],
            next_actions: vec![],
            warnings: vec![],
            directory_created: false,
            workspace_created: false,
            preparation_required: false,
            source_ready: false,
            cache_complete: false,
        };
        let res = profiles::plan(
            &engine,
            &repo_v2,
            &Options {
                repo: fx.repo.clone(),
                mode: Mode::Auto,
                tasks: vec![".:cargo".into()],
                ..Options::default()
            },
            &mut ws_auto_fb,
        )
        .unwrap();
        assert!(res.is_none());
        assert_eq!(ws_auto_fb.actual_mode, Mode::Standard);
        assert!(
            ws_auto_fb
                .warnings
                .iter()
                .any(|w| w.contains("未找到当前提交对应的受管 Baseline"))
        );

        let err_miss = profiles::plan(&engine, &repo_v2, &auto_opts, &mut ws_auto_fb)
            .err()
            .unwrap();
        assert_eq!(err_miss.code, "BASELINE_NOT_FOUND");
    }

    #[test]
    fn baseline_remove_prune_keep_and_security_guards() {
        let fx = Fixture::new();
        let b1 = fx.capture("dup", vec![".:cargo"], false).unwrap();
        thread::sleep(Duration::from_millis(15));
        let b2 = fx.capture("dup", vec![".:cargo"], false).unwrap();
        thread::sleep(Duration::from_millis(15));
        let b3 = fx.capture("latest", vec![".:cargo"], false).unwrap();
        let b_missing = fx.capture("gone", vec![".:cargo"], false).unwrap();
        let b_replaced = fx.capture("rep", vec![".:cargo"], false).unwrap();
        let b_active = fx.capture("act", vec![".:cargo"], false).unwrap();

        // 同名报错，损坏记录精准报错
        assert_eq!(
            baseline_info_in_root(&fx.root, &fx.volume, Some(&fx.project_key), "dup")
                .unwrap_err()
                .code,
            "AMBIGUOUS_TARGET"
        );
        fs::write(fx.root.join("baseline-records/broken.json"), b"{bad").unwrap();
        assert_eq!(
            baseline_info_in_root(&fx.root, &fx.volume, Some(&fx.project_key), "broken")
                .unwrap_err()
                .code,
            "PATH_UNSAFE"
        );

        // 构造 Missing 与 IdentityMismatch
        fs::remove_dir_all(&b_missing.path).unwrap();
        fs::remove_dir_all(&b_replaced.path).unwrap();
        fs::create_dir(&b_replaced.path).unwrap();
        fs::write(b_replaced.path.join("foreign.txt"), "keep").unwrap();

        assert_eq!(
            baseline_info_in_root(
                &fx.root,
                &fx.volume,
                Some(&fx.project_key),
                &b_missing.baseline_id
            )
            .unwrap()
            .status,
            BaselineStatus::Missing
        );
        assert_eq!(
            baseline_info_in_root(
                &fx.root,
                &fx.volume,
                Some(&fx.project_key),
                &b_replaced.baseline_id
            )
            .unwrap()
            .status,
            BaselineStatus::IdentityMismatch
        );

        // 身份不符绝不能被 remove 删除
        assert_eq!(
            remove_baseline_in_root(
                &fx.root,
                &fx.volume,
                Some(&fx.project_key),
                &BaselineRemoveOptions {
                    repo: fx.repo.clone(),
                    target: b_replaced.baseline_id.clone(),
                    all: false,
                    dry_run: false,
                    cancel: CancelToken::default(),
                }
            )
            .unwrap_err()
            .code,
            "PATH_UNSAFE"
        );
        assert_eq!(
            fs::read_to_string(b_replaced.path.join("foreign.txt")).unwrap(),
            "keep"
        );

        // 后台线程持有 b_active 排他锁，模拟正在创建/清理
        let (tx_ready, rx_ready) = mpsc::channel();
        let (tx_stop, rx_stop) = mpsc::channel();
        let active_id = b_active.baseline_id.clone();
        let rec_dir_path = fx.root.join("baseline-records");
        let holder = thread::spawn(move || {
            let pin = Chain::open(&rec_dir_path).unwrap();
            let _lock = BaselineLock::try_exclusive(pin.last(), &active_id)
                .unwrap()
                .unwrap();
            tx_ready.send(()).unwrap();
            rx_stop.recv().unwrap();
        });
        rx_ready.recv().unwrap();

        assert_eq!(
            baseline_info_in_root(
                &fx.root,
                &fx.volume,
                Some(&fx.project_key),
                &b_active.baseline_id
            )
            .unwrap()
            .status,
            BaselineStatus::InProgress
        );
        assert_eq!(
            remove_baseline_in_root(
                &fx.root,
                &fx.volume,
                Some(&fx.project_key),
                &BaselineRemoveOptions {
                    repo: fx.repo.clone(),
                    target: b_active.baseline_id.clone(),
                    all: false,
                    dry_run: false,
                    cancel: CancelToken::default(),
                }
            )
            .unwrap_err()
            .code,
            "BASELINE_IN_USE"
        );

        // dry-run remove 不删现场；正式 remove 清除 b1
        let dry_rm = remove_baseline_in_root(
            &fx.root,
            &fx.volume,
            Some(&fx.project_key),
            &BaselineRemoveOptions {
                repo: fx.repo.clone(),
                target: b1.baseline_id.clone(),
                all: false,
                dry_run: true,
                cancel: CancelToken::default(),
            },
        )
        .unwrap();
        assert!(dry_rm.dry_run && b1.path.exists());
        let rm = remove_baseline_in_root(
            &fx.root,
            &fx.volume,
            Some(&fx.project_key),
            &BaselineRemoveOptions {
                repo: fx.repo.clone(),
                target: b1.baseline_id.clone(),
                all: false,
                dry_run: false,
                cancel: CancelToken::default(),
            },
        )
        .unwrap();
        assert!(rm.directory_removed && rm.record_removed && !b1.path.exists());

        // prune --keep 1：清理 b_missing 和较旧的 ready (b2)，保留最新的 b3，跳过 b_replaced 与 b_active
        let plan = prune_baselines_in_root(
            &fx.root,
            &fx.volume,
            Some(&fx.project_key),
            None,
            &BaselinePruneOptions {
                repo: fx.repo.clone(),
                all: false,
                keep: Some(1),
                dry_run: true,
                cancel: CancelToken::default(),
            },
        )
        .unwrap();
        assert_eq!(plan.removed, 2);
        assert_eq!(plan.skipped, 2);
        assert!(b2.path.exists());

        let pruned = prune_baselines_in_root(
            &fx.root,
            &fx.volume,
            Some(&fx.project_key),
            None,
            &BaselinePruneOptions {
                repo: fx.repo.clone(),
                all: false,
                keep: Some(1),
                dry_run: false,
                cancel: CancelToken::default(),
            },
        )
        .unwrap();
        assert_eq!(pruned.removed, 2);
        assert_eq!(pruned.skipped, 2);
        assert_eq!(pruned.failed, 0);
        assert!(!b2.path.exists());
        assert!(
            !fx.root
                .join(format!("baseline-records/{}.json", b_missing.baseline_id))
                .exists()
        );
        assert!(b3.path.exists());
        assert!(b_active.path.exists());
        assert!(b_replaced.path.join("foreign.txt").exists());

        tx_stop.send(()).unwrap();
        holder.join().unwrap();
    }

    #[test]
    fn baseline_record_tampering_path_escape_is_rejected() {
        let fx = Fixture::new();
        let victim_parent = fx._temp.path().join("victim-zone");
        let victim = victim_parent.join("target");
        fs::create_dir_all(&victim).unwrap();
        fs::write(victim.join("important.txt"), "safe").unwrap();
        let victim_id = id(Chain::open(&victim).unwrap().last()).unwrap();

        let rec_dir = fx.root.join("baseline-records");
        fs::create_dir_all(&rec_dir).unwrap();

        // 1) 篡改 project 为绝对路径试图绕过 root.join("baselines").join(project)
        fs::write(
            rec_dir.join("evil-proj.json"),
            serde_json::to_vec(&serde_json::json!({
                "version": 1,
                "baselineId": "evil-proj",
                "path": victim,
                "id": victim_id,
                "project": victim_parent,
                "repo": fx.repo,
                "mainRepo": fx.repo,
                "commit": "deadbeef",
                "state": "failed",
                "entries": []
            }))
            .unwrap(),
        )
        .unwrap();

        // 2) 篡改 entry.path 为绝对路径或路径穿越
        fs::write(
            rec_dir.join("evil-entry.json"),
            serde_json::to_vec(&serde_json::json!({
                "version": 1,
                "baselineId": "evil-entry",
                "path": fx.root.join("baselines").join(&fx.project_key).join("evil-entry"),
                "id": victim_id,
                "project": fx.project_key,
                "repo": fx.repo,
                "mainRepo": fx.repo,
                "commit": "deadbeef",
                "state": "ready",
                "entries": [{
                    "tasks": [".:cargo"],
                    "path": victim,
                    "id": victim_id,
                    "signature": "abc",
                    "logicalBytes": 1,
                    "clonedBytes": 0,
                    "writtenBytes": 1
                }]
            }))
            .unwrap(),
        )
        .unwrap();

        let listed = list_baselines_in_root(&fx.root, &fx.volume, None, None).unwrap();
        assert!(listed.baselines.is_empty());
        assert_eq!(listed.errors.len(), 2);

        // prune --all 绝不能删除受管目录外的 victim
        let pruned = prune_baselines_in_root(
            &fx.root,
            &fx.volume,
            None,
            None,
            &BaselinePruneOptions {
                repo: fx.repo.clone(),
                all: true,
                keep: None,
                dry_run: false,
                cancel: CancelToken::default(),
            },
        )
        .unwrap();
        assert_eq!(pruned.removed, 0);
        assert_eq!(
            fs::read_to_string(victim.join("important.txt")).unwrap(),
            "safe"
        );
    }

    #[test]
    fn baseline_rwlock_blocks_delete_while_reading_and_allows_concurrent_readers() {
        let fx = Fixture::new();
        let bl = fx.capture("shared", vec![".:cargo"], false).unwrap();
        let repo = Repo::load(&Options {
            repo: fx.repo.clone(),
            ..Options::default()
        })
        .unwrap();
        let engine = Engine::new();

        // 两个 workspace create 并发规划并持有同一 Baseline 共享读锁
        let opts = Options {
            repo: fx.repo.clone(),
            mode: Mode::CachedCopy,
            baseline: Some("shared".into()),
            ..Options::default()
        };
        let make_ws = || Workspace {
            workspace_id: operation_id(),
            name: "r".into(),
            path: fx.root.join(operation_id()),
            project: repo.key.clone(),
            repo: repo.path.clone(),
            commit: repo.oid.clone(),
            branch: None,
            management: fx.init_info(),
            requested_mode: Mode::CachedCopy,
            actual_mode: Mode::Standard,
            baseline_id: None,
            projects: vec![],
            tasks: vec![],
            transfers: vec![],
            next_actions: vec![],
            warnings: vec![],
            directory_created: false,
            workspace_created: false,
            preparation_required: false,
            source_ready: false,
            cache_complete: false,
        };
        let mut ws1 = make_ws();
        let mut ws2 = make_ws();
        let src1 = profiles::plan(&engine, &repo, &opts, &mut ws1).unwrap();
        let src2 = profiles::plan(&engine, &repo, &opts, &mut ws2).unwrap();
        assert!(src1.is_some() && src2.is_some());

        // 读锁持有期间，list 仍将其视为 Ready（非写锁占用），但 remove 报 BASELINE_IN_USE、prune 跳过
        let info =
            baseline_info_in_root(&fx.root, &fx.volume, Some(&fx.project_key), &bl.baseline_id)
                .unwrap();
        assert_eq!(info.status, BaselineStatus::Ready);

        let rm_err = remove_baseline_in_root(
            &fx.root,
            &fx.volume,
            Some(&fx.project_key),
            &BaselineRemoveOptions {
                repo: fx.repo.clone(),
                target: bl.baseline_id.clone(),
                all: false,
                dry_run: false,
                cancel: CancelToken::default(),
            },
        )
        .unwrap_err();
        assert_eq!(rm_err.code, "BASELINE_IN_USE");

        let pruned = prune_baselines_in_root(
            &fx.root,
            &fx.volume,
            Some(&fx.project_key),
            None,
            &BaselinePruneOptions {
                repo: fx.repo.clone(),
                all: false,
                keep: Some(0),
                dry_run: false,
                cancel: CancelToken::default(),
            },
        )
        .unwrap();
        assert_eq!(pruned.removed, 0);
        assert_eq!(pruned.skipped, 1);
        assert!(bl.path.exists());

        // 释放全部读锁后可正常删除
        drop(src1);
        drop(src2);
        let rm = remove_baseline_in_root(
            &fx.root,
            &fx.volume,
            Some(&fx.project_key),
            &BaselineRemoveOptions {
                repo: fx.repo.clone(),
                target: bl.baseline_id.clone(),
                all: false,
                dry_run: false,
                cancel: CancelToken::default(),
            },
        )
        .unwrap();
        assert!(rm.directory_removed && rm.record_removed);
    }

    #[test]
    fn baseline_matching_prefers_full_coverage_supports_alias_and_auto_without_trust() {
        let fx = Fixture::new();
        fs::write(
            fx.repo.join(".yug-workspace.toml"),
            "version=1\n[[task]]\nid='build'\nroot='.'\ncommand=['cargo','build']\ninherit=['target']\nrequired=true\n",
        )
        .unwrap();
        test_git(&fx.repo, &["add", ".yug-workspace.toml"]);
        test_git(&fx.repo, &["commit", "-qm", "add config"]);

        // 较旧的 full 基线覆盖 cargo + npm；较新的 partial 基线仅覆盖 cargo（且用自定义任务 build 捕获）
        let full = fx.capture("full", vec![".:cargo", ".:npm"], false).unwrap();
        thread::sleep(Duration::from_millis(15));
        let repo = Repo::load(&Options {
            repo: fx.repo.clone(),
            ..Options::default()
        })
        .unwrap();
        let engine = Engine::new();
        let partial = create_baseline_with_layout(
            &engine,
            &repo,
            fx.init_info(),
            &BaselineCreateOptions {
                repo: fx.repo.clone(),
                name: Some("partial".into()),
                mode: Mode::CachedCopy,
                tasks: vec!["build".into()],
                source: None,
                source_stable: true,
                trust_config: true,
                ..BaselineCreateOptions::default()
            },
            false,
        )
        .unwrap();

        let make_ws = |mode: Mode| Workspace {
            workspace_id: operation_id(),
            name: "m".into(),
            path: fx.root.join(operation_id()),
            project: repo.key.clone(),
            repo: repo.path.clone(),
            commit: repo.oid.clone(),
            branch: None,
            management: fx.init_info(),
            requested_mode: mode,
            actual_mode: Mode::Standard,
            baseline_id: None,
            projects: vec![],
            tasks: vec![],
            transfers: vec![],
            next_actions: vec![],
            warnings: vec![],
            directory_created: false,
            workspace_created: false,
            preparation_required: false,
            source_ready: false,
            cache_complete: false,
        };

        // 1) 同时请求 cargo 和 npm：全覆盖的旧基线 full 必须胜过部分覆盖的新基线 partial
        let mut ws_both = make_ws(Mode::CachedCopy);
        let _src = profiles::plan(
            &engine,
            &repo,
            &Options {
                repo: fx.repo.clone(),
                mode: Mode::CachedCopy,
                tasks: vec![".:cargo".into(), ".:npm".into()],
                ..Options::default()
            },
            &mut ws_both,
        )
        .unwrap();
        assert_eq!(
            ws_both.baseline_id.as_deref(),
            Some(full.baseline_id.as_str())
        );
        assert_eq!(ws_both.transfers.len(), 2);

        // 2) 用自定义任务 build（inherit = target）可自动匹配路径，优先最新覆盖 target 的 partial
        let mut ws_alias = make_ws(Mode::CachedCopy);
        let _src = profiles::plan(
            &engine,
            &repo,
            &Options {
                repo: fx.repo.clone(),
                mode: Mode::CachedCopy,
                tasks: vec!["build".into()],
                trust_config: true,
                ..Options::default()
            },
            &mut ws_alias,
        )
        .unwrap();
        assert_eq!(
            ws_alias.baseline_id.as_deref(),
            Some(partial.baseline_id.as_str())
        );

        // 3) 未传 --trust-config 且未传 --task 时，Mode::Auto 不应因 partial.tasks=["build"] 崩溃
        let mut ws_auto = make_ws(Mode::Auto);
        let _src = profiles::plan(
            &engine,
            &repo,
            &Options {
                repo: fx.repo.clone(),
                mode: Mode::Auto,
                allow_copy: true,
                ..Options::default()
            },
            &mut ws_auto,
        )
        .unwrap();
        assert_eq!(ws_auto.actual_mode, Mode::CachedCopy);
        assert_eq!(
            ws_auto.baseline_id.as_deref(),
            Some(full.baseline_id.as_str())
        );
    }

    #[test]
    fn baseline_partial_cancellation_preserves_completed_entries_and_prunes_cleanly() {
        use std::sync::{
            OnceLock,
            atomic::{AtomicUsize, Ordering},
        };
        let fx = Fixture::new();
        let repo = Repo::load(&Options {
            repo: fx.repo.clone(),
            ..Options::default()
        })
        .unwrap();
        static CANCEL: OnceLock<CancelToken> = OnceLock::new();
        static VALIDATED: AtomicUsize = AtomicUsize::new(0);
        let opts = BaselineCreateOptions {
            repo: fx.repo.clone(),
            name: Some("cancelled".into()),
            mode: Mode::CachedCopy,
            tasks: vec![".:cargo".into(), ".:npm".into()],
            source: None,
            source_stable: true,
            progress: Some(|p| {
                // 第 1 条缓存完成发布与冻结签名后，在第 2 条进入 validate 阶段时触发取消
                if p.stage == "validate" && VALIDATED.fetch_add(1, Ordering::SeqCst) == 1 {
                    CANCEL.get().unwrap().cancel();
                }
            }),
            ..BaselineCreateOptions::default()
        };
        let _ = CANCEL.set(opts.cancel.clone());
        let err = create_baseline_with_layout(&Engine::new(), &repo, fx.init_info(), &opts, false)
            .unwrap_err();
        assert_eq!(err.code, "CANCELLED");
        let data = err.data.unwrap();
        let bl_id = data["baseline"]["baselineId"].as_str().unwrap().to_owned();

        // 失败记录应保留第 1 条已完成条目，状态为 Incomplete，且可被 prune 清理
        let info =
            baseline_info_in_root(&fx.root, &fx.volume, Some(&fx.project_key), &bl_id).unwrap();
        assert_eq!(info.status, BaselineStatus::Incomplete);
        assert_eq!(info.record_state, RecordState::Cancelled);
        assert_eq!(info.entries.len(), 1);
        assert!(info.total_logical_bytes > 0);

        let pruned = prune_baselines_in_root(
            &fx.root,
            &fx.volume,
            Some(&fx.project_key),
            None,
            &BaselinePruneOptions {
                repo: fx.repo.clone(),
                all: false,
                keep: None,
                dry_run: false,
                cancel: CancelToken::default(),
            },
        )
        .unwrap();
        assert_eq!(pruned.removed, 1);
        assert!(!info.path.exists());
    }

    #[test]
    fn baseline_recover_cleans_incomplete_missing_and_orphans_while_protecting_ready_locked_and_mismatch()
     {
        let fx = Fixture::new();
        let ready = fx.capture("ready", vec![".:cargo"], false).unwrap();
        let failed = fx.capture("failed", vec![".:cargo"], false).unwrap();
        let creating = fx.capture("creating", vec![".:cargo"], false).unwrap();
        let read_locked = fx.capture("readlocked", vec![".:cargo"], false).unwrap();
        let missing = fx.capture("missing", vec![".:cargo"], false).unwrap();
        let mismatched = fx.capture("mismatch", vec![".:cargo"], false).unwrap();

        let rec_dir_path = fx.root.join("baseline-records");
        let rec_pin = Chain::open(&rec_dir_path).unwrap();
        let rewrite_state = |bl_id: &str, state: RecordState| {
            let fname = baseline_record_file(bl_id).unwrap();
            let mut rec = read_baseline_record(rec_pin.last(), &fname).unwrap();
            rec.state = state;
            save_baseline_record(rec_pin.last(), &rec, true).unwrap();
        };

        rewrite_state(&failed.baseline_id, RecordState::Failed);
        rewrite_state(&creating.baseline_id, RecordState::Creating);
        rewrite_state(&read_locked.baseline_id, RecordState::Failed);

        // 构造 Missing 与 IdentityMismatch
        fs::remove_dir_all(&missing.path).unwrap();
        fs::remove_dir_all(&mismatched.path).unwrap();
        fs::create_dir(&mismatched.path).unwrap();
        fs::write(mismatched.path.join("foreign.txt"), "keep-me").unwrap();

        // 在 baselines/<project> 下放置合法操作 ID 格式的孤立临时目录/文件、同前缀用户目录与未知用户目录
        let project_dir = fx.root.join("baselines").join(&fx.project_key);
        let orphan_dir = project_dir.join(".yugfs-2b3c-18f43a2edfa0ccc4-1");
        fs::create_dir_all(orphan_dir.join("nested")).unwrap();
        fs::write(orphan_dir.join("nested/data.bin"), b"part").unwrap();
        let orphan_file = project_dir.join(".yugfs-2b3c-18f43a2edfa0ccc4-2");
        fs::write(&orphan_file, b"tmp").unwrap();
        let same_prefix_user = project_dir.join(".yugfs-backup");
        fs::create_dir_all(&same_prefix_user).unwrap();
        fs::write(same_prefix_user.join("backup.txt"), "keep-backup").unwrap();
        let unknown_dir = project_dir.join("unknown-user-dir");
        fs::create_dir_all(&unknown_dir).unwrap();
        fs::write(unknown_dir.join("keep.txt"), "user").unwrap();

        // 持有 read_locked 的共享读锁，模拟正在被 workspace create 读取
        let shared_lock = BaselineLock::try_shared(rec_pin.last(), &read_locked.baseline_id)
            .unwrap()
            .unwrap();

        // 定向恢复 Ready -> INVALID_ARGUMENT；定向恢复 IdentityMismatch -> PATH_UNSAFE；
        // 定向恢复持读锁项 -> BASELINE_IN_USE
        assert_eq!(
            recover_baselines_in_root(
                &fx.root,
                &fx.volume,
                Some(&fx.project_key),
                None,
                &BaselineRecoverOptions {
                    repo: fx.repo.clone(),
                    target: Some(ready.baseline_id.clone()),
                    all: false,
                    dry_run: false,
                    cancel: CancelToken::default(),
                },
            )
            .unwrap_err()
            .code,
            "INVALID_ARGUMENT"
        );
        assert_eq!(
            recover_baselines_in_root(
                &fx.root,
                &fx.volume,
                Some(&fx.project_key),
                None,
                &BaselineRecoverOptions {
                    repo: fx.repo.clone(),
                    target: Some(mismatched.baseline_id.clone()),
                    all: false,
                    dry_run: false,
                    cancel: CancelToken::default(),
                },
            )
            .unwrap_err()
            .code,
            "PATH_UNSAFE"
        );
        assert_eq!(
            recover_baselines_in_root(
                &fx.root,
                &fx.volume,
                Some(&fx.project_key),
                None,
                &BaselineRecoverOptions {
                    repo: fx.repo.clone(),
                    target: Some(read_locked.baseline_id.clone()),
                    all: false,
                    dry_run: false,
                    cancel: CancelToken::default(),
                },
            )
            .unwrap_err()
            .code,
            "BASELINE_IN_USE"
        );

        // dry-run 预览：计划清理 failed、creating、missing 以及 2 个孤立 .yugfs-*；跳过 read_locked 与 mismatched；忽略 ready
        let dry = recover_baselines_in_root(
            &fx.root,
            &fx.volume,
            Some(&fx.project_key),
            None,
            &BaselineRecoverOptions {
                repo: fx.repo.clone(),
                target: None,
                all: false,
                dry_run: true,
                cancel: CancelToken::default(),
            },
        )
        .unwrap();
        assert_eq!(dry.recovered, 5);
        assert_eq!(dry.skipped, 2);
        assert_eq!(dry.failed, 0);
        assert!(failed.path.exists() && creating.path.exists());
        assert!(orphan_dir.exists() && orphan_file.exists());

        // 正式批量恢复
        let run = recover_baselines_in_root(
            &fx.root,
            &fx.volume,
            Some(&fx.project_key),
            None,
            &BaselineRecoverOptions {
                repo: fx.repo.clone(),
                target: None,
                all: false,
                dry_run: false,
                cancel: CancelToken::default(),
            },
        )
        .unwrap();
        assert_eq!(run.recovered, 5);
        assert_eq!(run.skipped, 2);
        assert_eq!(run.failed, 0);

        // failed / creating / missing / 孤立 .yugfs-* 均已安全清理
        assert!(!failed.path.exists());
        assert!(
            !rec_dir_path
                .join(format!("{}.json", failed.baseline_id))
                .exists()
        );
        assert!(!creating.path.exists());
        assert!(
            !rec_dir_path
                .join(format!("{}.json", creating.baseline_id))
                .exists()
        );
        assert!(
            !rec_dir_path
                .join(format!("{}.json", missing.baseline_id))
                .exists()
        );
        assert!(!orphan_dir.exists());
        assert!(!orphan_file.exists());

        // Ready、持读锁项、IdentityMismatch 与未知目录全部完好无损
        assert!(ready.path.exists());
        assert!(
            rec_dir_path
                .join(format!("{}.json", ready.baseline_id))
                .exists()
        );
        assert!(read_locked.path.exists());
        assert!(
            rec_dir_path
                .join(format!("{}.json", read_locked.baseline_id))
                .exists()
        );
        assert_eq!(
            fs::read_to_string(mismatched.path.join("foreign.txt")).unwrap(),
            "keep-me"
        );
        assert_eq!(
            fs::read_to_string(unknown_dir.join("keep.txt")).unwrap(),
            "user"
        );
        assert_eq!(
            fs::read_to_string(same_prefix_user.join("backup.txt")).unwrap(),
            "keep-backup"
        );

        // 释放读锁后，定向恢复 read_locked 成功清理
        drop(shared_lock);
        let recovered_single = recover_baselines_in_root(
            &fx.root,
            &fx.volume,
            Some(&fx.project_key),
            None,
            &BaselineRecoverOptions {
                repo: fx.repo.clone(),
                target: Some(read_locked.baseline_id.clone()),
                all: false,
                dry_run: false,
                cancel: CancelToken::default(),
            },
        )
        .unwrap();
        assert_eq!(recovered_single.recovered, 1);
        assert!(!read_locked.path.exists());

        // 存在损坏记录时必须暂停孤立临时残留清理，防止保护名单不完整导致误删。
        let orphan_after = project_dir.join(".yugfs-2b3c-18f43a2edfa0ccc4-9");
        fs::create_dir_all(&orphan_after).unwrap();
        let corrupt_rec = rec_dir_path.join("corrupt.json");
        fs::write(&corrupt_rec, b"{broken").unwrap();
        let blocked = recover_baselines_in_root(
            &fx.root,
            &fx.volume,
            Some(&fx.project_key),
            None,
            &BaselineRecoverOptions {
                repo: fx.repo.clone(),
                target: None,
                all: false,
                dry_run: false,
                cancel: CancelToken::default(),
            },
        )
        .unwrap();
        assert!(!blocked.errors.is_empty());
        assert!(orphan_after.exists(), "存在损坏记录时不得清理孤立临时目录");
        assert!(same_prefix_user.join("backup.txt").exists());
        fs::remove_file(&corrupt_rec).unwrap();
        let cleaned = recover_baselines_in_root(
            &fx.root,
            &fx.volume,
            Some(&fx.project_key),
            None,
            &BaselineRecoverOptions {
                repo: fx.repo.clone(),
                target: None,
                all: false,
                dry_run: false,
                cancel: CancelToken::default(),
            },
        )
        .unwrap();
        assert_eq!(cleaned.recovered, 1);
        assert!(!orphan_after.exists());
        assert!(same_prefix_user.join("backup.txt").exists());
        assert!(
            !rec_dir_path
                .join(format!("{}.json", read_locked.baseline_id))
                .exists()
        );
    }

    #[test]
    fn baseline_cargo_internal_hardlinks_and_tamper_rejection() {
        let fx = Fixture::new();
        // 在 Cargo target 内构造典型的成对硬链接产物，并在 npm node_modules 内构造树内硬链接作为对照。
        fs::create_dir_all(fx.repo.join("target/release/deps")).unwrap();
        let dep = fx.repo.join("target/release/deps/demo-123.exe");
        let top = fx.repo.join("target/release/demo.exe");
        fs::write(&dep, vec![0x33u8; 8192]).unwrap();
        fs::hard_link(&dep, &top).unwrap();

        fs::create_dir_all(fx.repo.join("node_modules/pkg")).unwrap();
        let npm_a = fx.repo.join("node_modules/pkg/a.js");
        let npm_b = fx.repo.join("node_modules/pkg/b.js");
        fs::write(&npm_a, vec![0x44u8; 8192]).unwrap();
        fs::hard_link(&npm_a, &npm_b).unwrap();

        let engine = Engine::new();
        let repo_obj = Repo::load(&Options {
            repo: fx.repo.clone(),
            ..Options::default()
        })
        .unwrap();

        // 1) 非 Cargo（npm）即使树内硬链接闭环也必须继续拒绝。
        let npm_err = create_baseline_with_layout(
            &engine,
            &repo_obj,
            fx.init_info(),
            &BaselineCreateOptions {
                repo: fx.repo.clone(),
                mode: Mode::CachedCopy,
                tasks: vec![".:npm".into()],
                source_stable: true,
                ..BaselineCreateOptions::default()
            },
            false,
        )
        .unwrap_err();
        assert_eq!(npm_err.code, "UNSUPPORTED_FILE", "{npm_err:?}");

        // 2) Cargo target 树内闭环硬链接成功捕获为独立单链接 Baseline。
        let bl = create_baseline_with_layout(
            &engine,
            &repo_obj,
            fx.init_info(),
            &BaselineCreateOptions {
                repo: fx.repo.clone(),
                name: Some("cargo-hl".into()),
                mode: Mode::CachedCopy,
                tasks: vec![".:cargo".into()],
                source_stable: true,
                ..BaselineCreateOptions::default()
            },
            false,
        )
        .unwrap();
        assert!(bl.ready);
        assert!(bl.path.join("target/release/demo.exe").exists());
        assert!(bl.path.join("target/release/deps/demo-123.exe").exists());

        // 3) 正常从受管 Baseline 继承到工作空间通过。
        let make_ws = |id_name: &str| Workspace {
            workspace_id: id_name.into(),
            name: id_name.into(),
            path: fx
                .root
                .join("workspaces")
                .join(&fx.project_key)
                .join(id_name),
            project: fx.project_key.clone(),
            repo: fx.repo.clone(),
            commit: repo_obj.oid.clone(),
            branch: None,
            management: fx.init_info(),
            requested_mode: Mode::CachedCopy,
            actual_mode: Mode::Standard,
            baseline_id: None,
            projects: vec![],
            tasks: vec![],
            transfers: vec![],
            next_actions: vec![],
            warnings: vec![],
            directory_created: false,
            workspace_created: false,
            preparation_required: false,
            source_ready: false,
            cache_complete: false,
        };
        let opts = Options {
            repo: fx.repo.clone(),
            mode: Mode::CachedCopy,
            tasks: vec![".:cargo".into()],
            baseline: Some(bl.baseline_id.clone()),
            ..Options::default()
        };
        let mut ws = make_ws("ws-hl-ok");
        let src = profiles::plan(&engine, &repo_obj, &opts, &mut ws).unwrap();
        assert!(src.is_some());
        drop(src);

        // 4) 若事后在受管 Baseline 内人为新增硬链接，完整性校验必须立刻判定为 BASELINE_TAMPERED。
        fs::hard_link(
            bl.path.join("target/release/demo.exe"),
            bl.path.join("target/release/tampered-link.exe"),
        )
        .unwrap();
        let mut ws2 = make_ws("ws-hl-tamper");
        let tamper_err = profiles::plan(&engine, &repo_obj, &opts, &mut ws2).unwrap_err();
        assert_eq!(tamper_err.code, "BASELINE_TAMPERED", "{tamper_err:?}");
    }

    fn overwrite_same_size_preserve_timestamps_and_readonly(path: &Path, replacement: &[u8]) {
        use std::fs::OpenOptions;
        use std::io::Write;
        use std::os::windows::io::AsRawHandle;
        use windows::Win32::Foundation::HANDLE;
        use windows::Win32::Storage::FileSystem::{
            FILE_ATTRIBUTE_READONLY, FILE_BASIC_INFO, FileBasicInfo, SetFileInformationByHandle,
        };

        let orig_meta = fs::metadata(path).unwrap();
        assert_eq!(
            orig_meta.len() as usize,
            replacement.len(),
            "测试篡改载荷必须与原文件字节长度完全一致"
        );
        let orig_handle = OpenOptions::new().read(true).open(path).unwrap();
        let orig_basic = basic(&orig_handle).unwrap();
        drop(orig_handle);

        // 1. 外部程序清除只读属性
        unsafe {
            use windows::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_NORMAL, SetFileAttributesW};
            use windows::core::HSTRING;
            SetFileAttributesW(&HSTRING::from(path.as_os_str()), FILE_ATTRIBUTE_NORMAL).unwrap();
        }

        // 2. 用完全相同的字节长度覆盖内容并精确回写原 mtime/atime/ctime 与只读属性
        {
            let mut f = OpenOptions::new().write(true).open(path).unwrap();
            f.write_all(replacement).unwrap();
            f.sync_all().unwrap();
            let restore = FILE_BASIC_INFO {
                CreationTime: orig_basic.CreationTime,
                LastAccessTime: orig_basic.LastAccessTime,
                LastWriteTime: orig_basic.LastWriteTime,
                ChangeTime: 0,
                FileAttributes: orig_basic.FileAttributes | FILE_ATTRIBUTE_READONLY.0,
            };
            unsafe {
                SetFileInformationByHandle(
                    HANDLE(f.as_raw_handle()),
                    FileBasicInfo,
                    (&restore as *const FILE_BASIC_INFO).cast(),
                    std::mem::size_of_val(&restore) as u32,
                )
                .unwrap();
            }
        }

        // 核对文件大小、mtime、atime 与只读属性均与原文件一致
        let after_handle = OpenOptions::new().read(true).open(path).unwrap();
        let after_basic = basic(&after_handle).unwrap();
        assert_eq!(after_handle.metadata().unwrap().len(), orig_meta.len());
        assert_eq!(after_basic.LastWriteTime, orig_basic.LastWriteTime);
        assert_eq!(after_basic.LastAccessTime, orig_basic.LastAccessTime);
        assert!(after_basic.FileAttributes & FILE_ATTRIBUTE_READONLY.0 != 0);
    }

    #[test]
    fn baseline_detects_same_size_same_timestamp_content_tampering() {
        let fx = Fixture::new();
        let engine = Engine::new();
        let bl = fx.capture("integrity", vec![".:cargo"], false).unwrap();
        assert!(bl.ready);
        assert!(bl.readonly_protected);
        assert_eq!(bl.immutability_mode, BASELINE_IMMUTABILITY_MODE);
        assert!(bl.entries[0].content_digest.is_some());
        assert_eq!(bl.entries[0].file_count, Some(1));

        // 篡改前深度完整性校验通过
        let verified_ok = baseline_info_in_root_verified(
            &fx.root,
            &fx.volume,
            Some(&fx.project_key),
            &bl.baseline_id,
            true,
        )
        .unwrap();
        assert_eq!(verified_ok.status, BaselineStatus::Ready);
        assert_eq!(verified_ok.integrity_verified, Some(true));
        let report_ok = verify_baseline_integrity_in_root(
            &fx.root,
            &fx.volume,
            Some(&fx.project_key),
            &bl.baseline_id,
            &CancelToken::default(),
        )
        .unwrap();
        assert!(report_ok.intact);

        // 外部清除只读、以相同字节长度（15 B）覆盖内容并精确回写 mtime/atime 与只读属性
        let target_file = bl.path.join("target/cache.bin");
        let tampered_bytes = b"TAMPER-cargo-v1"; // 与 "cached-cargo-v1" 同为 15 字节
        overwrite_same_size_preserve_timestamps_and_readonly(&target_file, tampered_bytes);

        // 1) baseline info --verify 必须检出 Tampered 状态
        let verified_bad = baseline_info_in_root_verified(
            &fx.root,
            &fx.volume,
            Some(&fx.project_key),
            &bl.baseline_id,
            true,
        )
        .unwrap();
        assert_eq!(verified_bad.status, BaselineStatus::Tampered);
        assert_eq!(verified_bad.integrity_verified, Some(false));
        assert!(!verified_bad.entries_intact);

        // 2) verify_baseline_integrity 必须返回 BASELINE_TAMPERED
        let verify_err = verify_baseline_integrity_in_root(
            &fx.root,
            &fx.volume,
            Some(&fx.project_key),
            &bl.baseline_id,
            &CancelToken::default(),
        )
        .unwrap_err();
        assert_eq!(verify_err.code, "BASELINE_TAMPERED");

        // 3) 派生工作空间（显式 --baseline 与自动匹配）均必须拒绝使用并返回 BASELINE_TAMPERED
        let repo = Repo::load(&Options {
            repo: fx.repo.clone(),
            ..Options::default()
        })
        .unwrap();
        for explicit in [Some(bl.baseline_id.clone()), None] {
            let mut ws = Workspace {
                workspace_id: operation_id(),
                name: "ws-tamper".into(),
                path: fx.root.join(operation_id()),
                project: repo.key.clone(),
                repo: repo.path.clone(),
                commit: repo.oid.clone(),
                branch: None,
                management: fx.init_info(),
                requested_mode: Mode::CachedCopy,
                actual_mode: Mode::Standard,
                baseline_id: None,
                projects: vec![],
                tasks: vec![],
                transfers: vec![],
                next_actions: vec![],
                warnings: vec![],
                directory_created: false,
                workspace_created: false,
                preparation_required: false,
                source_ready: false,
                cache_complete: false,
            };
            let err = profiles::plan(
                &engine,
                &repo,
                &Options {
                    repo: fx.repo.clone(),
                    mode: Mode::CachedCopy,
                    tasks: vec![".:cargo".into()],
                    baseline: explicit,
                    ..Options::default()
                },
                &mut ws,
            )
            .err()
            .unwrap();
            assert_eq!(err.code, "BASELINE_TAMPERED");
        }

        // 4) 即使已篡改且带只读属性，显式 baseline remove 仍可安全清理
        let rm = remove_baseline_in_root(
            &fx.root,
            &fx.volume,
            Some(&fx.project_key),
            &BaselineRemoveOptions {
                repo: fx.repo.clone(),
                target: bl.baseline_id.clone(),
                all: false,
                dry_run: false,
                cancel: CancelToken::default(),
            },
        )
        .unwrap();
        assert!(rm.directory_removed && rm.record_removed && !bl.path.exists());
    }

    #[test]
    fn baseline_legacy_record_without_content_digest_warns_and_preserves_signature_guard() {
        let fx = Fixture::new();
        let engine = Engine::new();
        let bl = fx.capture("legacy", vec![".:cargo"], false).unwrap();

        // 模拟旧版 Baseline 记录（剥离 contentDigest 与 fileCount）
        let rec_dir = Chain::open(&fx.root.join("baseline-records")).unwrap();
        let fname = baseline_record_file(&bl.baseline_id).unwrap();
        let mut rec = read_baseline_record(rec_dir.last(), &fname).unwrap();
        rec.entries[0].content_digest = None;
        rec.entries[0].file_count = None;
        save_baseline_record(rec_dir.last(), &rec, true).unwrap();

        let repo = Repo::load(&Options {
            repo: fx.repo.clone(),
            ..Options::default()
        })
        .unwrap();
        let mut ws = Workspace {
            workspace_id: operation_id(),
            name: "ws-legacy".into(),
            path: fx.root.join(operation_id()),
            project: repo.key.clone(),
            repo: repo.path.clone(),
            commit: repo.oid.clone(),
            branch: None,
            management: fx.init_info(),
            requested_mode: Mode::CachedCopy,
            actual_mode: Mode::Standard,
            baseline_id: None,
            projects: vec![],
            tasks: vec![],
            transfers: vec![],
            next_actions: vec![],
            warnings: vec![],
            directory_created: false,
            workspace_created: false,
            preparation_required: false,
            source_ready: false,
            cache_complete: false,
        };
        let src = profiles::plan(
            &engine,
            &repo,
            &Options {
                repo: fx.repo.clone(),
                mode: Mode::CachedCopy,
                tasks: vec![".:cargo".into()],
                baseline: Some(bl.baseline_id.clone()),
                ..Options::default()
            },
            &mut ws,
        )
        .unwrap();
        assert!(src.is_some());
        assert!(
            ws.warnings
                .iter()
                .any(|w| w.contains("旧版记录") && w.contains("缺少内容哈希摘要"))
        );
    }

    #[test]
    fn baseline_create_blocks_active_cargo_lock_and_mid_capture_mutation_with_clean_staging() {
        use std::sync::{Mutex, OnceLock};

        let fx = Fixture::new();
        let engine = Engine::new();
        let repo = Repo::load(&Options {
            repo: fx.repo.clone(),
            ..Options::default()
        })
        .unwrap();

        // 1) 源缓存持有 .cargo-lock 排他锁时，baseline create 必须立刻拦截且不留目录/暂存残留
        {
            let target_pin = Chain::open(&fx.repo.join("target")).unwrap();
            let lock_file = open_lock_file(target_pin.last(), ".cargo-lock", true).unwrap();
            assert!(try_lock_file(&lock_file, true).unwrap());
            let err = create_baseline_with_layout(
                &engine,
                &repo,
                fx.init_info(),
                &BaselineCreateOptions {
                    repo: fx.repo.clone(),
                    name: Some("locked".into()),
                    mode: Mode::CachedCopy,
                    tasks: vec![".:cargo".into()],
                    source_stable: true,
                    ..BaselineCreateOptions::default()
                },
                false,
            )
            .unwrap_err();
            assert_eq!(err.code, "FILE_IN_USE");
            assert!(!fx.root.join("baselines").exists());
        }

        // 2) 采集传输期间修改源目录内容，必须返回 SOURCE_CHANGED 并彻底清理 .yugfs-* 暂存目录
        fs::write(fx.repo.join("target/second.bin"), b"second-file-v1").unwrap();
        static MUTATE_TARGET: OnceLock<Mutex<Option<PathBuf>>> = OnceLock::new();
        let slot = MUTATE_TARGET.get_or_init(|| Mutex::new(None));
        *slot.lock().unwrap() = Some(fx.repo.join("target/cache.bin"));

        let err = create_baseline_with_layout(
            &engine,
            &repo,
            fx.init_info(),
            &BaselineCreateOptions {
                repo: fx.repo.clone(),
                name: Some("mutated".into()),
                mode: Mode::CachedCopy,
                tasks: vec![".:cargo".into()],
                source_stable: true,
                progress: Some(|p| {
                    if p.stage == "transfer"
                        && let Some(target_file) =
                            MUTATE_TARGET.get().and_then(|m| m.lock().unwrap().take())
                    {
                        let _ = fs::write(target_file, b"MUTATED-DURING-CAPTURE!");
                    }
                }),
                ..BaselineCreateOptions::default()
            },
            false,
        )
        .unwrap_err();
        assert_eq!(err.code, "SOURCE_CHANGED", "{err:?}");

        // 核对 Baseline 目录下没有任何 .yugfs-* 暂存目录残留
        let bl_path = PathBuf::from(
            err.data.as_ref().unwrap()["baseline"]["path"]
                .as_str()
                .unwrap(),
        );
        if bl_path.exists() {
            for entry in fs::read_dir(&bl_path).unwrap() {
                let name = entry.unwrap().file_name().to_string_lossy().to_string();
                assert!(
                    !name.starts_with(".yugfs-"),
                    "失败后不应残留暂存目录：{name}"
                );
            }
        }
    }

    #[test]
    fn workspace_create_explicit_baseline_still_enforces_same_commit() {
        let fx = Fixture::new();
        let engine = Engine::new();
        let bl = fx.capture("commit-v1", vec![".:cargo"], false).unwrap();

        // 仅修改源码 src.txt 并提交 v2（Cargo.lock 未变），验证 workspace create --baseline 仍严格拒绝跨提交
        fs::write(fx.repo.join("src.txt"), "v2-only-source-change\n").unwrap();
        test_git(&fx.repo, &["add", "src.txt"]);
        test_git(&fx.repo, &["commit", "-qm", "v2"]);

        let repo_v2 = Repo::load(&Options {
            repo: fx.repo.clone(),
            ..Options::default()
        })
        .unwrap();
        let mut ws = Workspace {
            workspace_id: operation_id(),
            name: "ws-cross-commit".into(),
            path: fx.root.join("ws-cross-commit"),
            project: repo_v2.key.clone(),
            repo: repo_v2.path.clone(),
            commit: repo_v2.oid.clone(),
            branch: None,
            management: fx.init_info(),
            requested_mode: Mode::CachedCopy,
            actual_mode: Mode::Standard,
            baseline_id: None,
            projects: vec![],
            tasks: vec![],
            transfers: vec![],
            next_actions: vec![],
            warnings: vec![],
            directory_created: false,
            workspace_created: false,
            preparation_required: false,
            source_ready: false,
            cache_complete: false,
        };
        let err = profiles::plan(
            &engine,
            &repo_v2,
            &Options {
                repo: fx.repo.clone(),
                mode: Mode::CachedCopy,
                tasks: vec![".:cargo".into()],
                baseline: Some(bl.baseline_id.clone()),
                ..Options::default()
            },
            &mut ws,
        )
        .err()
        .unwrap();
        assert_eq!(err.code, "SOURCE_CHANGED");
    }
}
