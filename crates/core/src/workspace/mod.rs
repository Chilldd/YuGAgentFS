//! 同卷工作空间。创建失败时保留已登记的现场，不按路径递归删除。
mod apply;
mod baseline;
pub mod derive;
mod external;
mod git;
pub(crate) mod immutable;
mod lifecycle;
mod profiles;
pub mod snapshot;
use crate::{storage::platform::*, *};
pub use apply::{BaselineApplyOptions, BaselineApplyReport, BaselineMatch, MissingPolicy};
pub use baseline::{
    Baseline, BaselineCreateOptions, BaselineEntry, BaselineInfo, BaselineInfoOptions,
    BaselineIntegrityEntry, BaselineIntegrityReport, BaselineList, BaselineListOptions,
    BaselinePruneItem, BaselinePruneOptions, BaselinePruneReport, BaselineRecoverItem,
    BaselineRecoverOptions, BaselineRecoverReport, BaselineRemoveOptions, BaselineRemoveResult,
    BaselineStatus, baseline_info, list_baselines, prune_baselines, recover_baselines,
    remove_baseline, verify_baseline_integrity,
};
pub use derive::{
    DEFAULT_LARGE_FILE_COW_THRESHOLD, DeriveOptions, DeriveReport, DeriveSource,
    ExternalApplyOptions, ExternalApplyReport, InheritIgnoredPolicy, apply_state_to_worktree,
    derive_workspace, plan_derive,
};
pub use external::{
    ExternalWorktreeSettleOptions, ExternalWorktreeSettleReport, ExternalWorktreeStats,
    PeerDiscoveryReport, discover_repo_same_volume_worktrees, discover_same_volume_peer_worktrees,
    discover_same_volume_peers_detailed, external_worktree_id, inspect_external_worktree_stats,
    settle_external_worktree,
};
use git::Repo;
pub use git::git_version;
pub use immutable::VerifyMode;
pub(crate) use lifecycle::{
    DedupAuthorization, DedupWorkspaceRecord, dedup_authorize_record, dedup_scope_resolution,
    load_raw_records_with_errors, validate_removable_path,
};

/// 与删除、派生和租约创建共用工作空间锁，持有至本次离线整理结束。
pub(crate) fn lock_for_dedup(
    rec: &DedupWorkspaceRecord,
    cancel: &CancelToken,
) -> Result<impl Sized> {
    let lock = WorkspaceLock::try_acquire(&rec.workspace_id)?.ok_or_else(|| {
        Error::new("WORKSPACE_IN_USE", "lock", "工作空间正在执行其他操作").at(&rec.path)
    })?;
    if inspect_leases(&rec.workspace_id)?.iter().any(|l| l.active) {
        return Err(Error::new("WORKSPACE_IN_USE", "lock", "工作空间仍有活跃租约").at(&rec.path));
    }
    lifecycle::check_activity_locks(
        &rec.path,
        &rec.managed_cache_paths,
        &["cargo_profile_lock".into()],
        cancel,
    )?;
    Ok(lock)
}

pub(crate) fn load_dedup_records(
    root: &Path,
    volume: &str,
    cancel: &CancelToken,
) -> Result<(Vec<DedupWorkspaceRecord>, Vec<Error>)> {
    load_raw_records_with_errors(root, volume, cancel)
}
pub use lifecycle::{
    HeadPreservation, InfoOptions, LeaseAcquireOptions, LeaseInfo, LeaseList, LeaseListOptions,
    LeaseReleaseOptions, LeaseReleaseResult, ListOptions, PrunableWorktree, PruneGitOptions,
    PruneGitReport, RecordError, RecordState, RecoverItem, RecoverOptions, RecoverReport,
    RemoveOptions, RemoveResult, UsageState, WorkspaceInfo, WorkspaceLease, WorkspaceList,
    WorkspaceStatus, acquire_external_lease, acquire_lease, acquire_lease_by_id,
    git_worktree_prune, git_worktree_prune_preview, info, inspect_leases, list, list_leases,
    recover, release_lease, release_lease_by_id, remove,
};
use lifecycle::{WorkspaceLock, WorkspaceRecord, normalize_rel_path, now_ms, save_record};
pub use profiles::{
    Action, BuildFacts, CacheRootSemantics, CompatibilityResult, CompatibilityStatus,
    FactProvenance, PnpmRebaseReport, Project, ReuseTier, StackCompatibilityPolicy, Transfer,
    stack_compatibility_policy,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
pub use snapshot::{
    SNAPSHOT_FORMAT_VERSION, Snapshot, SnapshotCaptureScope, SnapshotCreateOptions,
    SnapshotFileSemantics, SnapshotInfo, SnapshotInfoOptions, SnapshotIntegrity,
    SnapshotIntegrityReport, SnapshotList, SnapshotListOptions, SnapshotManifest,
    SnapshotPruneItem, SnapshotPruneOptions, SnapshotPruneReport, SnapshotRecoverItem,
    SnapshotRecoverOptions, SnapshotRecoverReport, SnapshotRemoveOptions, SnapshotRemoveResult,
    SnapshotRestoreOptions, SnapshotRestoreResult, SnapshotStatus, create_snapshot, list_snapshots,
    prune_snapshots, recover_snapshots, remove_snapshot, restore_snapshot, snapshot_info,
};
use std::{
    fs::File,
    io::Write,
    path::{Path, PathBuf},
};

#[derive(Clone, Copy, Default, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum Mode {
    Standard,
    #[default]
    Lightweight,
    CachedCopy,
    Auto,
}

impl Mode {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Standard => "standard",
            Self::Lightweight => "lightweight",
            Self::CachedCopy => "cached-copy",
            Self::Auto => "auto",
        }
    }
}

/// 根据给定仓库或普通目录路径解析稳定项目键（供统计查询过滤复用）。
pub(crate) fn resolve_project_key(path: &Path) -> Result<String> {
    let norm = local(path)?;
    if let Some(repo) = git::try_load_repo_ref(&norm)? {
        return Ok(repo.key);
    }
    lifecycle::dir_project_key(&norm)
}
#[derive(Clone, Debug)]
pub struct Options {
    pub repo: PathBuf,
    pub from: Option<String>,
    pub branch: Option<String>,
    pub new_branch: Option<String>,
    pub name: Option<String>,
    pub path: Option<PathBuf>,
    pub mode: Mode,
    pub tasks: Vec<String>,
    pub source: Option<PathBuf>,
    pub baseline: Option<String>,
    pub source_stable: bool,
    pub trust_config: bool,
    pub allow_copy: bool,
    pub cancel: CancelToken,
    pub progress: Option<fn(Progress)>,
}
impl Default for Options {
    fn default() -> Self {
        Self {
            repo: ".".into(),
            from: None,
            branch: None,
            new_branch: None,
            name: None,
            path: None,
            mode: Mode::Lightweight,
            tasks: vec![],
            source: None,
            baseline: None,
            source_stable: false,
            trust_config: false,
            allow_copy: false,
            cancel: CancelToken::default(),
            progress: None,
        }
    }
}
impl Options {
    fn request<'a>(&self, engine: &'a Engine, source: &Path, dst: &Path) -> Request<'a> {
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
fn invalid(s: &str) -> Error {
    Error::new("INVALID_ARGUMENT", "arguments", s)
}
pub(super) fn is_not_found(e: &Error) -> bool {
    matches!(e.os_code, Some(2 | 3))
}
fn digest(s: &str) -> String {
    format!("{:x}", Sha256::digest(s))
}
fn leaf(p: &Path) -> Result<&str> {
    p.file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| unsafe_path("目录名无效"))
}
fn relative(s: &str) -> Result<()> {
    for n in s.split('/') {
        name(n)?;
        if n.eq_ignore_ascii_case(".git") {
            return Err(unsafe_path("禁止 Git 元数据路径"));
        }
    }
    Ok(())
}
fn inside_directory(path: &Path, root: &Path) -> bool {
    path_is_within(path, root)
}
fn overlaps(a: &Path, b: &Path) -> bool {
    paths_overlap(a, b)
}
fn preflight_volume_capacity(
    path: &Path,
    transfers: &[Transfer],
    dry_run: bool,
    warnings: &mut Vec<String>,
) -> Result<()> {
    let required_bytes = transfers
        .iter()
        .map(|t| t.plan.planned.written_bytes)
        .fold(0u64, u64::saturating_add);
    let report = if dry_run {
        volume::check_volume_capacity(path, required_bytes)?
    } else {
        volume::enforce_volume_capacity(path, required_bytes)?
    };
    for w in report.warnings {
        if !warnings.contains(&w) {
            warnings.push(w);
        }
    }
    Ok(())
}
fn volume_of(p: &Path) -> Result<String> {
    let cap = capabilities(Chain::open(p)?.last())?;
    if !cap.can_clone() {
        return Err(Error::new(
            "CLONE_UNSUPPORTED",
            "probe",
            "工作空间必须使用支持块克隆的 ReFS 卷",
        )
        .at(p));
    }
    Ok(cap.volume)
}
fn same(p: &Path, v: &str) -> Result<Chain> {
    let chain = Chain::open(p)?;
    if capabilities(chain.last())?.volume != v {
        return Err(Error::new("VOLUME_MISMATCH", "probe", "工作空间必须与主仓同卷").at(p));
    }
    Ok(chain)
}
fn parent(p: &Path) -> Result<&Path> {
    p.parent().ok_or_else(|| unsafe_path("不能使用卷根"))
}
fn mkdir(p: &Path, exclusive: bool) -> Result<Chain> {
    let pin = Chain::open(parent(p)?)?;
    let created = match child(pin.last(), leaf(p)?, Some(true), false) {
        Ok(f) => Some(id(&f)?),
        Err(e) if !exclusive && e.code == "TARGET_EXISTS" => None,
        Err(e) => return Err(e.at(p)),
    };
    let dir = Chain::open(p)?;
    if let Some(expected) = created
        && id(dir.last())? != expected
    {
        return Err(unsafe_path("新建目录已被替换").at(p));
    }
    if !dir.last().metadata()?.is_dir() {
        return Err(unsafe_path("目录被文件占用").at(p));
    }
    Ok(dir)
}
fn write(file: &mut File, value: &impl Serialize) -> Result<()> {
    file.write_all(&serde_json::to_vec(value).map_err(|_| unsafe_path("无法序列化登记信息"))?)?;
    file.sync_all()?;
    Ok(())
}
#[derive(Serialize, Deserialize)]
struct Registration {
    root: PathBuf,
    id: Id,
}
#[derive(Debug, Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct Initialization {
    pub volume: String,
    pub root: PathBuf,
    pub needs_init: bool,
    pub initialized: bool,
}
fn registry(v: &str) -> Result<(PathBuf, String)> {
    Ok((
        volume::registry()?.join("roots"),
        format!("{}.json", digest(v)),
    ))
}
fn registration(v: &str) -> Result<Option<Registration>> {
    let (dir, key) = registry(v)?;
    let pin = match Chain::plain(&dir) {
        Ok(p) => p,
        Err(e) if is_not_found(&e) => return Ok(None),
        Err(e) => return Err(e),
    };
    let f = match child(pin.last(), &key, None, true) {
        Ok(f) => f,
        Err(e) if is_not_found(&e) => return Ok(None),
        Err(e) => return Err(e),
    };
    reject_link(&f)?;
    let r: Registration = serde_json::from_reader(f).map_err(|_| unsafe_path("管理根记录损坏"))?;
    if local(&r.root)? != r.root || id(same(&r.root, v)?.last())? != r.id {
        return Err(unsafe_path("管理根已被替换"));
    }
    Ok(Some(r))
}
// 布局预检只读，初始化时持锁并重新核对登记身份。
// 使用跨权限安全的文件锁（LockFileEx），避免 Global\ 互斥体在非管理员与提权进程间出现权限冲突，且进程异常退出由内核自动释放。
fn with_volume_lock<T>(volume: &str, f: impl FnOnce() -> Result<T>) -> Result<T> {
    let locks_dir = volume::registry()?.join("locks");
    let _home = volume::ensure_dir(parent(&locks_dir)?)?;
    let dir = volume::ensure_dir(&locks_dir)?;
    let lock_name = format!(".vol-{}.lock", digest(volume));
    let file = open_lock_file(dir.last(), &lock_name, true)?;
    let start = std::time::Instant::now();
    let timeout = std::time::Duration::from_secs(30);
    loop {
        if try_lock_file(&file, true)? {
            return f();
        }
        if start.elapsed() >= timeout {
            return Err(Error::new("FILE_IN_USE", "lock", "等待管理根初始化超时"));
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
}
fn layout(repo: &Path, custom: Option<&Path>) -> Result<Initialization> {
    let volume = volume_of(repo)?;
    inspect_layout(repo, custom, volume)
}
fn inspect_layout(repo: &Path, custom: Option<&Path>, volume: String) -> Result<Initialization> {
    let existing = registration(&volume)?;
    let mut base = repo;
    while let Some(up) = base.parent() {
        if base
            .file_name()
            .is_some_and(|n| n.eq_ignore_ascii_case(crate::MOUNT_NAME))
        {
            break;
        }
        base = up
    }
    let root = match (custom, existing.as_ref()) {
        (Some(p), _) => local(p)?,
        (_, Some(r)) => r.root.clone(),
        _ => base.join(".yug"),
    };
    if overlaps(repo, &root) {
        return Err(unsafe_path("管理根与项目重叠").at(root));
    }
    let pin = same(parent(&root)?, &volume)?;
    if leaf(&root)?.eq_ignore_ascii_case(crate::MOUNT_NAME)
        || leaf(&root)?.eq_ignore_ascii_case(".git")
    {
        return Err(unsafe_path("管理根名称已保留").at(root));
    }
    outside_worktree(&pin, &root)?;
    if let Some(r) = &existing {
        if !paths_equal(&r.root, &root) {
            return Err(unsafe_path("已有管理根，不支持迁移").at(&r.root));
        }
        outside_worktree(&same(&root, &volume)?, &root)?;
    } else {
        absent(pin.last(), leaf(&root)?).map_err(|e| e.at(&root))?
    }
    Ok(Initialization {
        root,
        volume,
        needs_init: existing.is_none(),
        initialized: existing.is_some(),
    })
}
fn initialize(info: &mut Initialization) -> Result<Chain> {
    with_volume_lock(&info.volume.clone(), || {
        let parent_pin = same(parent(&info.root)?, &info.volume)?;
        outside_worktree(&parent_pin, &info.root)?;
        let expected = match registration(&info.volume)? {
            Some(r) if paths_equal(&r.root, &info.root) => r.id,
            Some(_) => return Err(unsafe_path("已有其他管理根，不支持迁移")),
            None if !info.needs_init => return Err(unsafe_path("管理根登记已丢失")),
            None => {
                let (dir, key) = registry(&info.volume)?;
                let _home = volume::ensure_dir(parent(&dir)?)?;
                let reg = volume::ensure_dir(&dir)?;
                register_root(parent_pin.last(), &info.root, reg.last(), &key)?
            }
        };
        let pin = same(&info.root, &info.volume)?;
        if id(pin.last())? != expected {
            return Err(unsafe_path("管理根身份改变"));
        }
        outside_worktree(&pin, &info.root)?;
        info.initialized = true;
        info.needs_init = false;
        Ok(pin)
    })
}

// 始终持有本次创建的对象句柄。失败时只尝试删除该文件和空目录。
fn register_root(parent: &File, path: &Path, registry: &File, key: &str) -> Result<Id> {
    let root = child(parent, leaf(path)?, Some(true), false)?;
    let result = (|| -> Result<Id> {
        let identity = id(&root)?;
        let mut temp = child(
            registry,
            &format!("{}.tmp", operation_id()),
            Some(false),
            false,
        )?;
        let record = Registration {
            root: path.into(),
            id: identity.clone(),
        };
        if let Err(mut e) = write(&mut temp, &record).and_then(|_| publish(&temp, registry, key)) {
            if let Err(cleanup) = crate::storage::platform::remove(&temp) {
                e.message.push_str(&format!("，临时登记清理失败 {cleanup}"));
            }
            return Err(e);
        }
        Ok(identity)
    })();
    result.map_err(|mut e| {
        if let Err(cleanup) = crate::storage::platform::remove(&root) {
            e.message.push_str(&format!("，管理根清理失败 {cleanup}"));
        }
        e.at(path)
    })
}
/// 在指定项目所在卷初始化。预览不写入登记。
pub fn init(repo: &Path, root: Option<&Path>, dry: bool) -> Result<Initialization> {
    let project = Repo::load(&Options {
        repo: repo.into(),
        ..Options::default()
    })?;
    let mut info = layout(&project.main, root)?;
    same(&project.path, &info.volume)?;
    if !dry {
        initialize(&mut info)?;
    }
    Ok(info)
}
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Workspace {
    pub workspace_id: String,
    pub name: String,
    pub path: PathBuf,
    pub project: String,
    pub repo: PathBuf,
    pub commit: String,
    pub branch: Option<String>,
    pub management: Initialization,
    pub requested_mode: Mode,
    pub actual_mode: Mode,
    pub clone_supported: bool,
    pub clone_verified: Option<bool>,
    pub cloned_bytes: u64,
    pub copied_bytes: u64,
    pub baseline_id: Option<String>,
    pub projects: Vec<Project>,
    pub tasks: Vec<String>,
    pub transfers: Vec<Transfer>,
    pub next_actions: Vec<Action>,
    pub warnings: Vec<String>,
    pub directory_created: bool,
    pub workspace_created: bool,
    pub preparation_required: bool,
    pub source_ready: bool,
    pub cache_complete: bool,
}
fn check_destination(path: &Path, repo: &Repo, info: &Initialization) -> Result<Chain> {
    if leaf(path)?.eq_ignore_ascii_case(crate::MOUNT_NAME)
        || leaf(path)?.eq_ignore_ascii_case(".git")
    {
        return Err(unsafe_path("受管入口名称不能作为工作空间"));
    }
    let managed = info.root.join("workspaces").join(&repo.key);
    if [&repo.path, &repo.main].iter().any(|p| overlaps(path, p))
        || overlaps(path, &info.root) && !paths_equal(parent(path)?, &managed)
    {
        return Err(unsafe_path("显式路径与主仓、工作树或管理根重叠"));
    }
    let pin = same(parent(path)?, &info.volume)?;
    absent(pin.last(), leaf(path)?)?;
    outside_worktree(&pin, path)?;
    Ok(pin)
}
fn outside_worktree(pin: &Chain, path: &Path) -> Result<()> {
    outside_worktree_until(pin, path, None)
}
fn outside_worktree_until(pin: &Chain, path: &Path, stop_at: Option<&Id>) -> Result<()> {
    let serial = id(pin.last())?.0;
    for (dir, identity) in pin.nodes.iter().zip(&pin.ids).rev() {
        if identity.0 != serial {
            break;
        }
        match child(dir, ".git", None, false) {
            Ok(_) => return Err(unsafe_path("禁止嵌入其他 Git 工作树").at(path)),
            Err(e) if is_not_found(&e) => (),
            Err(e) => return Err(e),
        }
        if stop_at == Some(identity) {
            break;
        }
    }
    Ok(())
}
impl Engine {
    pub fn plan_workspace(&self, opts: &Options) -> Result<Workspace> {
        self.workspace(opts, false)
    }
    pub fn create_workspace(&self, opts: &Options) -> Result<Workspace> {
        let mut collector = crate::stats::OperationCollector::start("workspace.create");
        collector.set_modes(Some(opts.mode.as_str()), None);
        let res = self.workspace(opts, true);
        collector.finish_result(&res, |c, ws| {
            c.set_project_key(&ws.project);
            c.set_workspace_id(&ws.workspace_id);
            c.set_sample_volume_path(&ws.path, false);
            c.set_modes(
                Some(ws.requested_mode.as_str()),
                Some(ws.actual_mode.as_str()),
            );
            c.set_clone_flags(Some(ws.clone_supported), ws.clone_verified);
            let logical: u64 = ws
                .transfers
                .iter()
                .map(|t| t.plan.planned.logical_bytes)
                .fold(0u64, u64::saturating_add);
            c.set_bytes(Some(logical), Some(ws.cloned_bytes), Some(ws.copied_bytes));
        });
        res
    }
    pub fn list_workspaces(&self, opts: &ListOptions) -> Result<WorkspaceList> {
        list(opts)
    }
    pub fn workspace_info(&self, opts: &InfoOptions) -> Result<WorkspaceInfo> {
        info(opts)
    }
    pub fn remove_workspace(&self, opts: &RemoveOptions) -> Result<RemoveResult> {
        remove(opts)
    }
    pub fn recover_workspaces(&self, opts: &RecoverOptions) -> Result<RecoverReport> {
        recover(opts)
    }
    pub fn acquire_workspace_lease(&self, opts: &LeaseAcquireOptions) -> Result<WorkspaceLease> {
        acquire_lease(opts)
    }
    pub fn acquire_external_workspace_lease(
        &self,
        opts: &LeaseAcquireOptions,
    ) -> Result<LeaseInfo> {
        acquire_external_lease(opts)
    }
    pub fn release_workspace_lease(
        &self,
        opts: &LeaseReleaseOptions,
    ) -> Result<LeaseReleaseResult> {
        release_lease(opts)
    }
    pub fn list_workspace_leases(&self, opts: &LeaseListOptions) -> Result<LeaseList> {
        list_leases(opts)
    }
    pub fn inspect_workspace_leases(&self, workspace_id: &str) -> Result<Vec<LeaseInfo>> {
        inspect_leases(workspace_id)
    }
    pub fn preview_git_worktree_prune(&self, repo: &Path) -> Result<PruneGitReport> {
        git_worktree_prune_preview(repo)
    }
    pub fn prune_git_worktrees(&self, opts: &PruneGitOptions) -> Result<PruneGitReport> {
        git_worktree_prune(opts)
    }
    pub fn plan_baseline(&self, opts: &BaselineCreateOptions) -> Result<Baseline> {
        let mut dry = opts.clone();
        dry.dry_run = true;
        baseline::create_baseline(self, &dry)
    }
    pub fn create_baseline(&self, opts: &BaselineCreateOptions) -> Result<Baseline> {
        baseline::create_baseline(self, opts)
    }
    pub fn list_baselines(&self, opts: &BaselineListOptions) -> Result<BaselineList> {
        list_baselines(opts)
    }
    pub fn baseline_info(&self, opts: &BaselineInfoOptions) -> Result<BaselineInfo> {
        baseline_info(opts)
    }
    pub fn verify_baseline_integrity(
        &self,
        opts: &BaselineInfoOptions,
    ) -> Result<BaselineIntegrityReport> {
        verify_baseline_integrity(opts)
    }
    pub fn remove_baseline(&self, opts: &BaselineRemoveOptions) -> Result<BaselineRemoveResult> {
        remove_baseline(opts)
    }
    pub fn prune_baselines(&self, opts: &BaselinePruneOptions) -> Result<BaselinePruneReport> {
        prune_baselines(opts)
    }
    pub fn recover_baselines(
        &self,
        opts: &BaselineRecoverOptions,
    ) -> Result<BaselineRecoverReport> {
        recover_baselines(opts)
    }
    pub fn plan_baseline_apply(&self, opts: &BaselineApplyOptions) -> Result<BaselineApplyReport> {
        apply::plan_baseline_apply(self, opts)
    }
    pub fn apply_baseline(&self, opts: &BaselineApplyOptions) -> Result<BaselineApplyReport> {
        apply::apply_baseline(self, opts)
    }
    pub fn plan_snapshot(&self, opts: &SnapshotCreateOptions) -> Result<Snapshot> {
        let mut dry = opts.clone();
        dry.dry_run = true;
        snapshot::create_snapshot(self, &dry)
    }
    pub fn create_snapshot(&self, opts: &SnapshotCreateOptions) -> Result<Snapshot> {
        snapshot::create_snapshot(self, opts)
    }
    pub fn list_snapshots(&self, opts: &SnapshotListOptions) -> Result<SnapshotList> {
        snapshot::list_snapshots(opts)
    }
    pub fn snapshot_info(&self, opts: &SnapshotInfoOptions) -> Result<SnapshotInfo> {
        snapshot::snapshot_info(opts)
    }
    pub fn restore_snapshot(&self, opts: &SnapshotRestoreOptions) -> Result<SnapshotRestoreResult> {
        snapshot::restore_snapshot(self, opts)
    }
    pub fn remove_snapshot(&self, opts: &SnapshotRemoveOptions) -> Result<SnapshotRemoveResult> {
        snapshot::remove_snapshot(opts)
    }
    pub fn prune_snapshots(&self, opts: &SnapshotPruneOptions) -> Result<SnapshotPruneReport> {
        snapshot::prune_snapshots(opts)
    }
    pub fn recover_snapshots(
        &self,
        opts: &SnapshotRecoverOptions,
    ) -> Result<SnapshotRecoverReport> {
        snapshot::recover_snapshots(opts)
    }
    pub fn plan_derive(&self, opts: &DeriveOptions) -> Result<DeriveReport> {
        derive::plan_derive(self, opts)
    }
    pub fn derive_workspace(&self, opts: &DeriveOptions) -> Result<DeriveReport> {
        derive::derive_workspace(self, opts)
    }
    pub fn apply_state_to_worktree(
        &self,
        opts: &ExternalApplyOptions,
    ) -> Result<ExternalApplyReport> {
        derive::apply_state_to_worktree(self, opts)
    }
    fn workspace(&self, o: &Options, run: bool) -> Result<Workspace> {
        o.cancel.check()?;
        let repo = Repo::load(o)?;
        let repo_cap = capabilities(Chain::open(&repo.main)?.last())?;
        let clone_supported = repo_cap.can_clone();
        let info = if o.mode == Mode::Standard {
            inspect_layout(&repo.main, None, repo_cap.volume)?
        } else {
            layout(&repo.main, None)?
        };
        same(&repo.path, &info.volume)?;
        let uid = operation_id();
        let short = &digest(&uid)[..12];
        let label = o.name.as_deref().unwrap_or("ws");
        name(label)?;
        let dir = format!("{label}-{short}");
        name(&dir)?;
        let project = info.root.join("workspaces").join(&repo.key);
        let path = if let Some(p) = &o.path {
            local(p)?
        } else {
            project.join(&dir)
        };
        let _parent = if o.path.is_some() {
            Some(check_destination(&path, &repo, &info)?)
        } else {
            match Chain::open(&project) {
                Ok(pin) => {
                    outside_worktree(&pin, &path)?;
                    absent(pin.last(), &dir)?;
                    Some(pin)
                }
                Err(e) if is_not_found(&e) => {
                    match Chain::open(parent(&project)?) {
                        Ok(pin) => outside_worktree(&pin, &path)?,
                        Err(e) if is_not_found(&e) => (),
                        Err(e) => return Err(e),
                    }
                    None
                }
                Err(e) => return Err(e),
            }
        };
        let mut ws = Workspace {
            workspace_id: uid,
            name: o.name.clone().unwrap_or(dir),
            path,
            project: repo.key.clone(),
            repo: repo.path.clone(),
            commit: repo.oid.clone(),
            branch: o.branch.clone().or(o.new_branch.clone()),
            management: info,
            requested_mode: o.mode,
            actual_mode: Mode::Standard,
            clone_supported,
            clone_verified: None,
            cloned_bytes: 0,
            copied_bytes: 0,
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
        if repo.dirty {
            ws.warnings
                .push("来源原始内容可能存在未提交修改，仅检出指定提交".into())
        }
        if !repo.special.is_empty() {
            ws.warnings
                .push("目标含链接或子模块，不自动初始化子模块".into())
        }
        let cache_source = profiles::plan(self, &repo, o, &mut ws)?;
        o.cancel.check()?;
        preflight_volume_capacity(&repo.main, &ws.transfers, !run, &mut ws.warnings)?;
        if !run {
            ws.cloned_bytes = ws
                .transfers
                .iter()
                .map(|t| t.plan.planned.cloned_bytes)
                .fold(0u64, u64::saturating_add);
            ws.copied_bytes = ws
                .transfers
                .iter()
                .map(|t| t.plan.planned.written_bytes)
                .fold(0u64, u64::saturating_add);
            ws.clone_verified = None;
            return Ok(ws);
        }
        let _ws_lock = WorkspaceLock::try_acquire(&ws.workspace_id)?.ok_or_else(|| {
            Error::new("WORKSPACE_IN_USE", "lock", "工作空间标识正被其他操作占用")
        })?;
        let mut records_pin: Option<Chain> = None;
        let mut saved_record: Option<WorkspaceRecord> = None;
        let result = (|| -> Result<()> {
            let _root = initialize(&mut ws.management)?;
            o.cancel.check()?;
            let records = mkdir(&ws.management.root.join("records"), false)?;
            let _dirs = if o.path.is_none() {
                Some((mkdir(parent(&project)?, false)?, mkdir(&project, false)?))
            } else {
                None
            };
            let _validated = check_destination(&ws.path, &repo, &ws.management)?;

            let ts = now_ms();
            let mut rec = WorkspaceRecord {
                version: 1,
                workspace_id: ws.workspace_id.clone(),
                name: Some(ws.name.clone()),
                path: ws.path.clone(),
                id: Id(0, [0; 16]),
                project: Some(ws.project.clone()),
                repo: ws.repo.clone(),
                main_repo: Some(repo.main.clone()),
                commit: ws.commit.clone(),
                branch: ws.branch.clone(),
                branch_created: false,
                requested_mode: Some(ws.requested_mode),
                actual_mode: Some(ws.actual_mode),
                clone_supported: Some(ws.clone_supported),
                clone_verified: None,
                cloned_bytes: None,
                copied_bytes: None,
                baseline_id: ws.baseline_id.clone(),
                state: Some(RecordState::Creating),
                directory_created: false,
                workspace_created: false,
                source_ready: false,
                cache_complete: false,
                created_at_ms: Some(ts),
                updated_at_ms: Some(ts),
                last_error: None,
                managed_cache_paths: vec![],
                managed_cache_ids: std::collections::BTreeMap::new(),
                is_git_repo: true,
                derive_source: None,
                snapshot_id: None,
                source_path: None,
                stats_summary: None,
            };
            save_record(records.last(), &rec, false)?;
            let dst = mkdir(&ws.path, true)?;
            ws.directory_created = true;
            rec.id = id(dst.last())?;
            rec.directory_created = true;
            save_record(records.last(), &rec, true)?;
            records_pin = Some(records);
            saved_record = Some(rec.clone());
            o.cancel.check()?;
            repo.checkout(o, &ws.path)?;
            ws.workspace_created = true;
            repo.verify_checkout(&ws.path)?;
            ws.source_ready = true;
            rec.branch_created = o.new_branch.is_some();
            rec.workspace_created = true;
            rec.source_ready = true;
            rec.updated_at_ms = Some(now_ms());
            save_record(records_pin.as_ref().unwrap().last(), &rec, true)?;
            saved_record = Some(rec.clone());
            o.cancel.check()?;
            profiles::execute(self, &repo, o, &mut ws, cache_source.as_ref())?;
            let (cache_paths, cache_ids) = collect_managed_caches(&ws);
            let total_cloned: u64 = ws
                .transfers
                .iter()
                .filter_map(|t| t.actual.as_ref())
                .map(|c| c.cloned_bytes)
                .fold(0u64, u64::saturating_add);
            let total_copied: u64 = ws
                .transfers
                .iter()
                .filter_map(|t| t.actual.as_ref())
                .map(|c| c.written_bytes)
                .fold(0u64, u64::saturating_add);
            ws.cloned_bytes = total_cloned;
            ws.copied_bytes = total_copied;
            ws.clone_verified = Some(total_cloned > 0);
            if ws.actual_mode == Mode::Lightweight && total_cloned == 0 {
                ws.actual_mode = if total_copied > 0 {
                    Mode::CachedCopy
                } else {
                    Mode::Standard
                };
            }
            ws.cache_complete = !ws.transfers.is_empty();
            rec.actual_mode = Some(ws.actual_mode);
            rec.clone_supported = Some(ws.clone_supported);
            rec.clone_verified = ws.clone_verified;
            rec.cloned_bytes = Some(ws.cloned_bytes);
            rec.copied_bytes = Some(ws.copied_bytes);
            rec.cache_complete = ws.cache_complete;
            rec.managed_cache_paths = cache_paths;
            rec.managed_cache_ids = cache_ids;
            rec.state = Some(RecordState::Ready);
            rec.updated_at_ms = Some(now_ms());
            save_record(records_pin.as_ref().unwrap().last(), &rec, true)?;
            saved_record = Some(rec);
            Ok(())
        })();
        if let Err(mut e) = result {
            ws.preparation_required = true;
            if let (Some(records), Some(mut rec)) = (records_pin.as_ref(), saved_record) {
                let (cache_paths, cache_ids) = collect_managed_caches(&ws);
                rec.directory_created = ws.directory_created;
                rec.workspace_created = ws.workspace_created;
                rec.source_ready = ws.source_ready;
                rec.cache_complete = ws.cache_complete;
                rec.actual_mode = Some(ws.actual_mode);
                rec.clone_supported = Some(ws.clone_supported);
                rec.clone_verified = ws.clone_verified;
                rec.cloned_bytes = Some(ws.cloned_bytes);
                rec.copied_bytes = Some(ws.copied_bytes);
                rec.managed_cache_paths = cache_paths;
                rec.managed_cache_ids = cache_ids;
                rec.state = Some(if e.code == "CANCELLED" {
                    RecordState::Cancelled
                } else {
                    RecordState::Failed
                });
                rec.updated_at_ms = Some(now_ms());
                rec.last_error = Some(RecordError::from(&e));
                if let Err(update_err) = save_record(records.last(), &rec, true) {
                    ws.warnings.push(format!(
                        "未能回写失败状态到工作空间记录：{}",
                        update_err.message
                    ));
                }
            }
            let details = e.data.take();
            e.data = Some(Box::new(
                serde_json::json!({"workspace":ws,"failure":details}),
            ));
            return Err(e);
        }
        Ok(ws)
    }
}

fn collect_managed_caches(ws: &Workspace) -> (Vec<String>, std::collections::BTreeMap<String, Id>) {
    let mut paths = vec![];
    let mut seen = std::collections::HashSet::new();
    let mut ids = std::collections::BTreeMap::new();
    for t in &ws.transfers {
        if t.actual.is_none() && !t.plan.published {
            continue;
        }
        let norm = normalize_rel_path(&t.path);
        if norm.is_empty() {
            continue;
        }
        let key = norm.to_ascii_lowercase();
        if seen.insert(key.clone()) {
            paths.push(norm.clone());
        }
        if let Ok(chain) = Chain::open(&ws.path.join(&norm))
            && let Ok(obj_id) = id(chain.last())
        {
            ids.insert(key, obj_id);
        }
    }
    (paths, ids)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn interrupted_registration_preserves_existing_record() {
        let temp = tempfile::tempdir().unwrap();
        let pin = Chain::plain(temp.path()).unwrap();
        let root = temp.path().join("root");
        let key = "registration.json";
        std::fs::write(temp.path().join(key), b"existing").unwrap();
        assert!(register_root(pin.last(), &root, pin.last(), key).is_err());
        assert!(!root.exists());
        assert_eq!(std::fs::read(temp.path().join(key)).unwrap(), b"existing");
        assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 1);
        let expected = register_root(pin.last(), &root, pin.last(), "new.json").unwrap();
        assert_eq!(id(Chain::plain(&root).unwrap().last()).unwrap(), expected);
    }
    #[test]
    fn cancellation_precedes_git() {
        let o = Options::default();
        o.cancel.cancel();
        assert_eq!(
            Engine::new().create_workspace(&o).unwrap_err().exit_code(),
            130
        );
    }
}

#[test]
fn current_directory_may_be_a_parent_of_the_workspace() {
    let root = Path::new("D:/workspace");
    assert!(!inside_directory(root, &root.join("child")));
    assert!(inside_directory(&root.join("child"), root));
    assert!(inside_directory(root, root));
}
