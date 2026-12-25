use super::{
    git::{self, RepoRef, WorktreeEntry, WorktreeRemoveMode, WorktreeStatus},
    *,
};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use windows::Win32::{
    Foundation::{CloseHandle, ERROR_ACCESS_DENIED, STILL_ACTIVE},
    System::Threading::{GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION},
};

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum RecordState {
    Creating,
    Ready,
    Failed,
    Cancelled,
    Removing,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RecordError {
    pub code: String,
    pub stage: String,
    pub message: String,
}

impl From<&Error> for RecordError {
    fn from(e: &Error) -> Self {
        Self {
            code: e.code.to_owned(),
            stage: e.stage.to_owned(),
            message: e.message.clone(),
        }
    }
}

fn record_version() -> u32 {
    1
}

pub(super) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct WorkspaceRecord {
    #[serde(default = "record_version")]
    pub version: u32,
    pub workspace_id: String,
    #[serde(default)]
    pub name: Option<String>,
    pub path: PathBuf,
    pub id: Id,
    #[serde(default)]
    pub project: Option<String>,
    pub repo: PathBuf,
    #[serde(default)]
    pub main_repo: Option<PathBuf>,
    pub commit: String,
    #[serde(default)]
    pub branch: Option<String>,
    #[serde(default)]
    pub branch_created: bool,
    #[serde(default)]
    pub requested_mode: Option<Mode>,
    #[serde(default)]
    pub actual_mode: Option<Mode>,
    #[serde(default)]
    pub baseline_id: Option<String>,
    #[serde(default)]
    pub state: Option<RecordState>,
    #[serde(default)]
    pub directory_created: bool,
    #[serde(default)]
    pub workspace_created: bool,
    #[serde(default)]
    pub source_ready: bool,
    #[serde(default)]
    pub cache_complete: bool,
    #[serde(default)]
    pub created_at_ms: Option<u64>,
    #[serde(default)]
    pub updated_at_ms: Option<u64>,
    #[serde(default)]
    pub last_error: Option<RecordError>,
    #[serde(default)]
    pub managed_cache_paths: Vec<String>,
    #[serde(default)]
    pub managed_cache_ids: BTreeMap<String, Id>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum HeadPreservation {
    OnBranch,
    SavedByRef,
    UnsavedDetached,
    Unknown,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum UsageState {
    Creating,
    Removing,
    Building,
    Leased,
    Idle,
    Unknown,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct LeaseInfo {
    pub lease_id: String,
    pub workspace_id: String,
    pub holder: String,
    pub purpose: String,
    pub pid: u32,
    pub acquired_at_ms: u64,
    pub active: bool,
    #[serde(default)]
    pub lock_backed: bool,
}

#[derive(Clone, Debug)]
pub struct LeaseAcquireOptions {
    pub repo: PathBuf,
    pub target: String,
    pub all: bool,
    pub holder: String,
    pub purpose: String,
    pub pid: Option<u32>,
}

impl LeaseAcquireOptions {
    pub fn new(
        target: impl Into<String>,
        holder: impl Into<String>,
        purpose: impl Into<String>,
    ) -> Self {
        Self {
            repo: ".".into(),
            target: target.into(),
            all: false,
            holder: holder.into(),
            purpose: purpose.into(),
            pid: None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct LeaseReleaseOptions {
    pub repo: PathBuf,
    pub target: String,
    pub all: bool,
    pub lease_id: String,
}

impl LeaseReleaseOptions {
    pub fn new(target: impl Into<String>, lease_id: impl Into<String>) -> Self {
        Self {
            repo: ".".into(),
            target: target.into(),
            all: false,
            lease_id: lease_id.into(),
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LeaseReleaseResult {
    pub workspace_id: String,
    pub lease_id: String,
    pub released: bool,
}

#[derive(Clone, Debug)]
pub struct LeaseListOptions {
    pub repo: PathBuf,
    pub target: String,
    pub all: bool,
}

impl LeaseListOptions {
    pub fn new(target: impl Into<String>) -> Self {
        Self {
            repo: ".".into(),
            target: target.into(),
            all: false,
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LeaseList {
    pub workspace_id: String,
    pub leases: Vec<LeaseInfo>,
}

pub struct WorkspaceLease {
    info: LeaseInfo,
    _lock_file: File,
    lease_dir: PathBuf,
    released: bool,
}

impl WorkspaceLease {
    pub fn info(&self) -> &LeaseInfo {
        &self.info
    }

    pub fn release(mut self) -> Result<()> {
        self.released = true;
        remove_lease_files(&self.lease_dir, &self.info.lease_id)?;
        Ok(())
    }
}

impl Drop for WorkspaceLease {
    fn drop(&mut self) {
        if !self.released {
            let _ = remove_lease_files(&self.lease_dir, &self.info.lease_id);
        }
    }
}

#[derive(Clone, Debug)]
pub struct PruneGitOptions {
    pub repo: PathBuf,
    pub dry_run: bool,
    pub yes: bool,
}

impl Default for PruneGitOptions {
    fn default() -> Self {
        Self {
            repo: ".".into(),
            dry_run: true,
            yes: false,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PrunableWorktree {
    pub path: PathBuf,
    pub locked: bool,
    pub lock_reason: Option<String>,
    pub prune_reason: Option<String>,
    pub managed_by_yugfs: bool,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PruneGitReport {
    pub repo: PathBuf,
    pub dry_run: bool,
    pub pruned: bool,
    pub candidates: Vec<PrunableWorktree>,
    pub git_output: Vec<String>,
    pub warnings: Vec<String>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum WorkspaceStatus {
    Ready,
    InProgress,
    Incomplete,
    Missing,
    Unregistered,
    IdentityMismatch,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceInfo {
    pub workspace_id: String,
    pub name: String,
    pub path: PathBuf,
    pub project: Option<String>,
    pub repo: PathBuf,
    pub main_repo: Option<PathBuf>,
    pub commit: String,
    pub branch: Option<String>,
    pub branch_created: bool,
    pub requested_mode: Option<Mode>,
    pub actual_mode: Option<Mode>,
    pub baseline_id: Option<String>,
    pub record_state: Option<RecordState>,
    pub status: WorkspaceStatus,
    pub usage_state: UsageState,
    pub active: bool,
    pub active_leases: Vec<LeaseInfo>,
    pub active_build_detected: Option<bool>,
    pub directory_exists: bool,
    pub identity_matched: bool,
    pub git_registered: bool,
    pub git_locked: bool,
    pub git_prunable: bool,
    pub dirty: Option<bool>,
    pub tracked_modified_count: usize,
    pub untracked_count: usize,
    pub unknown_ignored_count: usize,
    pub unknown_ignored_sample: Vec<String>,
    pub managed_cache_paths: Vec<String>,
    pub detached_head: bool,
    pub detached_commit_saved: Option<bool>,
    pub head_preservation: HeadPreservation,
    pub actual_head: Option<String>,
    pub actual_branch: Option<String>,
    pub directory_created: bool,
    pub workspace_created: bool,
    pub source_ready: bool,
    pub cache_complete: bool,
    pub recoverable: bool,
    pub created_at_ms: Option<u64>,
    pub updated_at_ms: Option<u64>,
    pub last_error: Option<RecordError>,
    pub warnings: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct ListOptions {
    pub repo: PathBuf,
    pub all: bool,
}

impl Default for ListOptions {
    fn default() -> Self {
        Self {
            repo: ".".into(),
            all: false,
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceList {
    pub management: Option<Initialization>,
    pub project: Option<String>,
    pub workspaces: Vec<WorkspaceInfo>,
    pub errors: Vec<Error>,
}

#[derive(Clone, Debug)]
pub struct InfoOptions {
    pub repo: PathBuf,
    pub target: String,
    pub all: bool,
}

impl InfoOptions {
    pub fn new(target: impl Into<String>) -> Self {
        Self {
            repo: ".".into(),
            target: target.into(),
            all: false,
        }
    }
}

#[derive(Clone, Debug)]
pub struct RemoveOptions {
    pub repo: PathBuf,
    pub target: String,
    pub all: bool,
    pub force: bool,
    pub delete_branch: bool,
    pub dry_run: bool,
    pub cancel: CancelToken,
}

impl RemoveOptions {
    pub fn new(target: impl Into<String>) -> Self {
        Self {
            repo: ".".into(),
            target: target.into(),
            all: false,
            force: false,
            delete_branch: false,
            dry_run: false,
            cancel: CancelToken::default(),
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoveResult {
    pub workspace: WorkspaceInfo,
    pub dry_run: bool,
    pub directory_removed: bool,
    pub git_unregistered: bool,
    pub branch_deleted: Option<String>,
    pub record_removed: bool,
    pub warnings: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct RecoverOptions {
    pub repo: PathBuf,
    pub target: Option<String>,
    pub all: bool,
    pub force: bool,
    pub dry_run: bool,
    pub cancel: CancelToken,
}

impl Default for RecoverOptions {
    fn default() -> Self {
        Self {
            repo: ".".into(),
            target: None,
            all: false,
            force: false,
            dry_run: false,
            cancel: CancelToken::default(),
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RecoverItem {
    pub workspace_id: String,
    pub name: String,
    pub path: PathBuf,
    pub status: WorkspaceStatus,
    pub action: &'static str,
    pub directory_removed: bool,
    pub git_unregistered: bool,
    pub branch_deleted: Option<String>,
    pub record_removed: bool,
    pub reason: Option<String>,
    pub warnings: Vec<String>,
    pub error: Option<Error>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RecoverReport {
    pub management: Option<Initialization>,
    pub project: Option<String>,
    pub dry_run: bool,
    pub scanned: usize,
    pub recovered: usize,
    pub skipped: usize,
    pub failed: usize,
    pub items: Vec<RecoverItem>,
    pub errors: Vec<Error>,
    pub warnings: Vec<String>,
}

pub(super) struct WorkspaceLock {
    _file: File,
}

impl WorkspaceLock {
    pub(super) fn try_acquire(workspace_id: &str) -> Result<Option<Self>> {
        let locks_dir = volume::registry()?.join("locks");
        let _home = volume::ensure_dir(parent(&locks_dir)?)?;
        let dir = volume::ensure_dir(&locks_dir)?;
        let lock_name = format!(".ws-{}.lock", digest(workspace_id));
        let file = open_lock_file(dir.last(), &lock_name, true).map_err(|e| e.stage("lock"))?;
        if try_lock_file(&file, true).map_err(|e| e.stage("lock"))? {
            Ok(Some(Self { _file: file }))
        } else {
            Ok(None)
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LeaseRecord {
    lease_id: String,
    workspace_id: String,
    holder: String,
    purpose: String,
    pid: u32,
    acquired_at_ms: u64,
    #[serde(default)]
    lock_backed: bool,
}

fn validate_lease_text(field: &str, value: &str) -> Result<()> {
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed.len() > 256 || trimmed.chars().any(char::is_control) {
        return Err(invalid(&format!("租约字段 {field} 不能为空或包含控制字符")));
    }
    Ok(())
}

fn lease_dir_for_workspace(workspace_id: &str) -> Result<PathBuf> {
    Ok(volume::registry()?
        .join("leases")
        .join(digest(workspace_id)))
}

fn ensure_lease_dir(workspace_id: &str) -> Result<(PathBuf, Chain)> {
    let leases_root = volume::registry()?.join("leases");
    let _home = volume::ensure_dir(parent(&leases_root)?)?;
    let _root = volume::ensure_dir(&leases_root)?;
    let dir_path = leases_root.join(digest(workspace_id));
    let dir = volume::ensure_dir(&dir_path)?;
    Ok((dir_path, dir))
}

fn lease_json_name(lease_id: &str) -> Result<String> {
    let f = format!("{lease_id}.json");
    name(&f)?;
    Ok(f)
}

fn lease_lock_name(lease_id: &str) -> Result<String> {
    let f = format!("{lease_id}.lock");
    name(&f)?;
    Ok(f)
}

fn is_process_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    unsafe {
        match OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
            Ok(handle) => {
                let mut code = 0u32;
                let ok = GetExitCodeProcess(handle, &mut code).is_ok();
                let _ = CloseHandle(handle);
                ok && code == STILL_ACTIVE.0 as u32
            }
            Err(e) if e.code() == ERROR_ACCESS_DENIED.to_hresult() => true,
            Err(_) => false,
        }
    }
}

fn probe_lease_active(lease_dir: &File, rec: &LeaseRecord) -> Result<bool> {
    if rec.lock_backed {
        let lock_file = lease_lock_name(&rec.lease_id)?;
        let f = match open_lock_file(lease_dir, &lock_file, true) {
            Ok(f) => f,
            Err(e) if is_not_found(&e) => return Ok(false),
            Err(e) if matches!(e.os_code, Some(32 | 33)) => return Ok(true),
            Err(e) => return Err(e),
        };
        // 若可立即拿到排他锁，说明原持锁进程已退出或崩溃，租约已失效。
        let acquired = try_lock_file(&f, true)?;
        Ok(!acquired)
    } else if rec.pid != 0 {
        Ok(is_process_alive(rec.pid))
    } else {
        Ok(true)
    }
}

fn remove_lease_files(lease_dir: &Path, lease_id: &str) -> Result<bool> {
    let json_name = lease_json_name(lease_id)?;
    let lock_name = lease_lock_name(lease_id)?;
    let dir = match Chain::plain(lease_dir) {
        Ok(c) => c,
        Err(e) if is_not_found(&e) => return Ok(false),
        Err(e) => return Err(e),
    };
    let mut removed = false;
    match reopen_owned(dir.last(), &json_name) {
        Ok(f) => {
            reject_link(&f)?;
            crate::storage::platform::remove(&f)?;
            removed = true;
        }
        Err(e) if is_not_found(&e) => {}
        Err(e) => return Err(e),
    }
    if let Ok(f) = reopen_owned(dir.last(), &lock_name)
        && !is_link(&f).unwrap_or(true)
    {
        let _ = crate::storage::platform::remove(&f);
    }
    Ok(removed)
}

fn cleanup_stale_leases(workspace_id: &str) {
    let Ok(dir_path) = lease_dir_for_workspace(workspace_id) else {
        return;
    };
    let Ok(dir) = Chain::plain(&dir_path) else {
        return;
    };
    let Ok(files) = names(dir.last(), &CancelToken::default()) else {
        return;
    };
    for file in files {
        let Some(lease_id) = file.strip_suffix(".json") else {
            continue;
        };
        let Ok(f) = child(dir.last(), &file, None, true) else {
            continue;
        };
        if is_link(&f).unwrap_or(true) {
            continue;
        }
        let Ok(rec) = serde_json::from_reader::<_, LeaseRecord>(f) else {
            continue;
        };
        if matches!(probe_lease_active(dir.last(), &rec), Ok(false)) {
            let _ = remove_lease_files(&dir_path, lease_id);
        }
    }
    drop(dir);
    if let Ok(fresh_dir) = Chain::plain(&dir_path)
        && names(fresh_dir.last(), &CancelToken::default())
            .map(|v| v.is_empty())
            .unwrap_or(false)
    {
        drop(fresh_dir);
        if let Ok(parent_dir) = Chain::plain(parent(&dir_path).unwrap_or(&dir_path))
            && let Ok(leaf_name) = leaf(&dir_path)
            && let Ok(d) = reopen_owned(parent_dir.last(), leaf_name)
            && !is_link(&d).unwrap_or(true)
        {
            let _ = crate::storage::platform::remove(&d);
        }
    }
}

pub fn inspect_leases(workspace_id: &str) -> Result<Vec<LeaseInfo>> {
    name(workspace_id)?;
    let dir_path = lease_dir_for_workspace(workspace_id)?;
    let dir = match Chain::plain(&dir_path) {
        Ok(c) => c,
        Err(e) if is_not_found(&e) => return Ok(vec![]),
        Err(e) => return Err(e),
    };
    let mut files = names(dir.last(), &CancelToken::default())?;
    files.sort();
    let mut out = vec![];
    for file in files {
        if !file.ends_with(".json") {
            continue;
        }
        let f = match child(dir.last(), &file, None, true) {
            Ok(f) => f,
            Err(e) if is_not_found(&e) => continue,
            Err(e) => return Err(e),
        };
        if is_link(&f)? {
            continue;
        }
        let Ok(rec) = serde_json::from_reader::<_, LeaseRecord>(f) else {
            continue;
        };
        if rec.workspace_id != workspace_id {
            continue;
        }
        let active = probe_lease_active(dir.last(), &rec)?;
        out.push(LeaseInfo {
            lease_id: rec.lease_id,
            workspace_id: rec.workspace_id,
            holder: rec.holder,
            purpose: rec.purpose,
            pid: rec.pid,
            acquired_at_ms: rec.acquired_at_ms,
            active,
            lock_backed: rec.lock_backed,
        });
    }
    out.sort_by_key(|l| (l.acquired_at_ms, l.lease_id.clone()));
    Ok(out)
}

pub fn acquire_lease_by_id(
    workspace_id: &str,
    holder: &str,
    purpose: &str,
) -> Result<WorkspaceLease> {
    name(workspace_id)?;
    validate_lease_text("holder", holder)?;
    validate_lease_text("purpose", purpose)?;
    cleanup_stale_leases(workspace_id);
    let (lease_dir, dir) = ensure_lease_dir(workspace_id)?;
    let lease_id = format!("lease-{}", operation_id());
    let lock_name = lease_lock_name(&lease_id)?;
    let json_name = lease_json_name(&lease_id)?;

    let lock_file = open_lock_file(dir.last(), &lock_name, true).map_err(|e| e.stage("lock"))?;
    if !try_lock_file(&lock_file, true).map_err(|e| e.stage("lock"))? {
        return Err(Error::new(
            "WORKSPACE_IN_USE",
            "lock",
            "无法获取工作空间租约锁",
        ));
    }

    let rec = LeaseRecord {
        lease_id: lease_id.clone(),
        workspace_id: workspace_id.to_owned(),
        holder: holder.trim().to_owned(),
        purpose: purpose.trim().to_owned(),
        pid: std::process::id(),
        acquired_at_ms: now_ms(),
        lock_backed: true,
    };

    let tmp_name = format!(".lease-{}.tmp", operation_id());
    let mut temp = child(dir.last(), &tmp_name, Some(false), false)?;
    if let Err(mut e) = write(&mut temp, &rec).and_then(|_| publish(&temp, dir.last(), &json_name))
    {
        if let Err(cleanup) = crate::storage::platform::remove(&temp) {
            e.message.push_str(&format!("，临时租约清理失败 {cleanup}"));
        }
        return Err(e);
    }

    let info = LeaseInfo {
        lease_id: rec.lease_id,
        workspace_id: rec.workspace_id,
        holder: rec.holder,
        purpose: rec.purpose,
        pid: rec.pid,
        acquired_at_ms: rec.acquired_at_ms,
        active: true,
        lock_backed: true,
    };

    Ok(WorkspaceLease {
        info,
        _lock_file: lock_file,
        lease_dir,
        released: false,
    })
}

fn resolve_target_for_lease(repo: &Path, target: &str, all: bool) -> Result<WorkspaceInfo> {
    let scope = resolve_scope(repo, all)?;
    let mgmt = scope.management.ok_or_else(|| {
        Error::new(
            "WORKSPACE_NOT_FOUND",
            "locate",
            "当前卷尚未初始化工作空间管理根",
        )
    })?;
    info_in_root(
        &mgmt.root,
        &scope.volume,
        scope.project_filter.as_deref(),
        target,
    )
}

pub fn acquire_lease(opts: &LeaseAcquireOptions) -> Result<WorkspaceLease> {
    let ws = resolve_target_for_lease(&opts.repo, &opts.target, opts.all)?;
    if ws.status == WorkspaceStatus::IdentityMismatch {
        return Err(unsafe_path("工作空间路径身份不符，拒绝授予租约").at(&ws.path));
    }
    if matches!(ws.record_state, Some(RecordState::Removing)) {
        return Err(Error::new(
            "WORKSPACE_IN_USE",
            "lock",
            "工作空间正在移除中，不能授予新租约",
        )
        .at(&ws.path));
    }
    acquire_lease_by_id(&ws.workspace_id, &opts.holder, &opts.purpose)
}

/// 面向 CLI / 跨进程调用方的持久化租约登记（可选绑定宿主 PID 存活检测；不传 PID 则需显式释放）。
pub fn acquire_external_lease(opts: &LeaseAcquireOptions) -> Result<LeaseInfo> {
    validate_lease_text("holder", &opts.holder)?;
    validate_lease_text("purpose", &opts.purpose)?;
    let ws = resolve_target_for_lease(&opts.repo, &opts.target, opts.all)?;
    if ws.status == WorkspaceStatus::IdentityMismatch {
        return Err(unsafe_path("工作空间路径身份不符，拒绝授予租约").at(&ws.path));
    }
    if matches!(ws.record_state, Some(RecordState::Removing)) {
        return Err(Error::new(
            "WORKSPACE_IN_USE",
            "lock",
            "工作空间正在移除中，不能授予新租约",
        )
        .at(&ws.path));
    }
    if let Some(pid) = opts.pid
        && (pid == 0 || !is_process_alive(pid))
    {
        return Err(invalid("指定的租约宿主 PID 无效或进程已退出"));
    }
    cleanup_stale_leases(&ws.workspace_id);
    let (_lease_dir, dir) = ensure_lease_dir(&ws.workspace_id)?;
    let lease_id = format!("lease-{}", operation_id());
    let json_name = lease_json_name(&lease_id)?;
    let rec = LeaseRecord {
        lease_id: lease_id.clone(),
        workspace_id: ws.workspace_id.clone(),
        holder: opts.holder.trim().to_owned(),
        purpose: opts.purpose.trim().to_owned(),
        pid: opts.pid.unwrap_or(0),
        acquired_at_ms: now_ms(),
        lock_backed: false,
    };
    let tmp_name = format!(".lease-{}.tmp", operation_id());
    let mut temp = child(dir.last(), &tmp_name, Some(false), false)?;
    if let Err(mut e) = write(&mut temp, &rec).and_then(|_| publish(&temp, dir.last(), &json_name))
    {
        if let Err(cleanup) = crate::storage::platform::remove(&temp) {
            e.message.push_str(&format!("，临时租约清理失败 {cleanup}"));
        }
        return Err(e);
    }
    Ok(LeaseInfo {
        lease_id: rec.lease_id,
        workspace_id: rec.workspace_id,
        holder: rec.holder,
        purpose: rec.purpose,
        pid: rec.pid,
        acquired_at_ms: rec.acquired_at_ms,
        active: true,
        lock_backed: false,
    })
}

pub fn release_lease_by_id(workspace_id: &str, lease_id: &str) -> Result<LeaseReleaseResult> {
    name(workspace_id)?;
    name(lease_id)?;
    let dir_path = lease_dir_for_workspace(workspace_id)?;
    let dir = match Chain::plain(&dir_path) {
        Ok(c) => c,
        Err(e) if is_not_found(&e) => {
            return Ok(LeaseReleaseResult {
                workspace_id: workspace_id.to_owned(),
                lease_id: lease_id.to_owned(),
                released: false,
            });
        }
        Err(e) => return Err(e),
    };
    let json_name = lease_json_name(lease_id)?;
    if let Ok(f) = child(dir.last(), &json_name, None, true)
        && !is_link(&f)?
        && let Ok(rec) = serde_json::from_reader::<_, LeaseRecord>(f)
        && rec.lock_backed
        && probe_lease_active(dir.last(), &rec)?
    {
        return Err(Error::new(
            "WORKSPACE_IN_USE",
            "lock",
            format!(
                "租约 {lease_id} 正由进程 PID {}（{}）持有系统文件锁，请由持锁方释放或等待其退出",
                rec.pid, rec.holder
            ),
        ));
    }
    let released = remove_lease_files(&dir_path, lease_id)?;
    cleanup_stale_leases(workspace_id);
    Ok(LeaseReleaseResult {
        workspace_id: workspace_id.to_owned(),
        lease_id: lease_id.to_owned(),
        released,
    })
}

pub fn release_lease(opts: &LeaseReleaseOptions) -> Result<LeaseReleaseResult> {
    let ws = resolve_target_for_lease(&opts.repo, &opts.target, opts.all)?;
    release_lease_by_id(&ws.workspace_id, &opts.lease_id)
}

pub fn list_leases(opts: &LeaseListOptions) -> Result<LeaseList> {
    let ws = resolve_target_for_lease(&opts.repo, &opts.target, opts.all)?;
    let leases = inspect_leases(&ws.workspace_id)?;
    Ok(LeaseList {
        workspace_id: ws.workspace_id,
        leases,
    })
}

pub(super) fn record_file_name(workspace_id: &str) -> Result<String> {
    let file = format!("{workspace_id}.json");
    name(&file)?;
    Ok(file)
}

pub(super) fn save_record(
    records_dir: &File,
    rec: &WorkspaceRecord,
    overwrite: bool,
) -> Result<()> {
    let target = record_file_name(&rec.workspace_id)?;
    let tmp = format!(".rec-{}.tmp", operation_id());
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

fn delete_record_file(records_dir: &File, workspace_id: &str) -> Result<bool> {
    let file = record_file_name(workspace_id)?;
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

pub(super) fn path_eq(a: &Path, b: &Path) -> bool {
    let norm = |p: &Path| {
        p.to_string_lossy()
            .replace('/', "\\")
            .trim_end_matches('\\')
            .to_lowercase()
    };
    norm(a) == norm(b)
}

pub(super) struct Scope {
    pub volume: String,
    pub project_filter: Option<String>,
    pub management: Option<Initialization>,
}

pub(super) fn resolve_scope(repo: &Path, all: bool) -> Result<Scope> {
    let (volume, project_filter) = match RepoRef::load(repo) {
        Ok(r) => {
            let v = volume_of(&r.main)?;
            same(&r.path, &v)?;
            (v, if all { None } else { Some(r.key) })
        }
        Err(e) if all => {
            let p = local(repo)?;
            let v = volume_of(&p)?;
            let _ = e;
            (v, None)
        }
        Err(e) => return Err(e),
    };
    let management = match registration(&volume)? {
        Some(r) => {
            let pin = same(&r.root, &volume)?;
            if id(pin.last())? != r.id {
                return Err(unsafe_path("管理根身份改变").at(&r.root));
            }
            Some(Initialization {
                volume: volume.clone(),
                root: r.root,
                needs_init: false,
                initialized: true,
            })
        }
        None => None,
    };
    Ok(Scope {
        volume,
        project_filter,
        management,
    })
}

struct LoadedRecord {
    raw: WorkspaceRecord,
    info: WorkspaceInfo,
}

fn load_all_records(
    root: &Path,
    volume: &str,
    project_filter: Option<&str>,
    cancel: &CancelToken,
) -> Result<(Vec<LoadedRecord>, Vec<Error>)> {
    let records_path = root.join("records");
    let records_dir = match Chain::open(&records_path) {
        Ok(c) => {
            if capabilities(c.last())?.volume != volume {
                return Err(
                    Error::new("VOLUME_MISMATCH", "probe", "记录目录跨卷").at(&records_path)
                );
            }
            c
        }
        Err(e) if is_not_found(&e) => return Ok((vec![], vec![])),
        Err(e) => return Err(e),
    };

    let mut files = names(records_dir.last(), cancel)?;
    files.sort();
    let mut worktrees_cache: HashMap<PathBuf, std::result::Result<Vec<WorktreeEntry>, String>> =
        HashMap::new();
    let mut loaded = vec![];
    let mut errors = vec![];

    for filename in files {
        cancel.check()?;
        if !filename.ends_with(".json") {
            continue;
        }
        let rec_path = records_path.join(&filename);
        let rec = match read_record(records_dir.last(), &filename) {
            Ok(r) => r,
            Err(e) => {
                errors.push(e.stage("inspect").at(&rec_path));
                continue;
            }
        };
        let info = inspect_record(&rec, volume, false, &mut worktrees_cache);
        if let Some(filter) = project_filter
            && info.project.as_deref() != Some(filter)
        {
            continue;
        }
        loaded.push(LoadedRecord { raw: rec, info });
    }
    loaded.sort_by(|a, b| {
        b.info
            .created_at_ms
            .unwrap_or(0)
            .cmp(&a.info.created_at_ms.unwrap_or(0))
            .then_with(|| a.info.workspace_id.cmp(&b.info.workspace_id))
    });
    Ok((loaded, errors))
}

fn load_all_raw_records(
    root: &Path,
    volume: &str,
    cancel: &CancelToken,
) -> Result<Vec<WorkspaceRecord>> {
    let records_path = root.join("records");
    let records_dir = match Chain::open(&records_path) {
        Ok(c) => {
            if capabilities(c.last())?.volume != volume {
                return Err(
                    Error::new("VOLUME_MISMATCH", "probe", "记录目录跨卷").at(&records_path)
                );
            }
            c
        }
        Err(e) if is_not_found(&e) => return Ok(vec![]),
        Err(e) => return Err(e),
    };

    let mut files = names(records_dir.last(), cancel)?;
    files.sort();
    let mut records = vec![];
    for filename in files {
        cancel.check()?;
        if !filename.ends_with(".json") {
            continue;
        }
        if let Ok(rec) = read_record(records_dir.last(), &filename) {
            records.push(rec);
        }
    }
    Ok(records)
}

fn check_nested_workspaces(
    all_records: &[WorkspaceRecord],
    target_id: &str,
    target_path: &Path,
    target_dir_id: Option<&Id>,
) -> Result<()> {
    let target_chain = if target_dir_id.is_some() {
        Chain::open(target_path).ok()
    } else {
        None
    };

    for other in all_records {
        if other.workspace_id == target_id {
            continue;
        }
        if overlaps(&other.path, target_path) {
            return Err(unsafe_path(&format!(
                "目标工作空间与已登记工作空间 {} 存在路径重叠或嵌套，拒绝删除",
                other.workspace_id
            ))
            .at(target_path));
        }
        if let Some(tid) = target_dir_id {
            if other.id == *tid {
                return Err(unsafe_path(&format!(
                    "目标工作空间目录身份与已登记工作空间 {} 冲突，拒绝删除",
                    other.workspace_id
                ))
                .at(target_path));
            }
            if target_chain
                .as_ref()
                .is_some_and(|c| c.ids.contains(&other.id))
                || Chain::open(&other.path)
                    .ok()
                    .is_some_and(|c| c.ids.contains(tid))
            {
                return Err(unsafe_path(&format!(
                    "目标工作空间与已登记工作空间 {} 存在目录祖先嵌套关系，拒绝删除",
                    other.workspace_id
                ))
                .at(target_path));
            }
        }
    }
    Ok(())
}

const ACTIVITY_LOCK_RETRY_INTERVAL: Duration = Duration::from_millis(100);
const ACTIVITY_LOCK_POLL_SLICE: Duration = Duration::from_millis(25);
const ACTIVITY_LOCK_TIMEOUT: Duration = Duration::from_millis(1000);

fn probe_cargo_lock_once(dir: &File, lock_path: &Path) -> Result<bool> {
    let ro = match open_lock_file(dir, ".cargo-lock", false) {
        Ok(f) => f,
        Err(e) if is_not_found(&e) => return Ok(true),
        Err(e) if matches!(e.os_code, Some(32 | 33)) => return Ok(false),
        Err(e) => return Err(e.at(lock_path)),
    };
    match try_lock_file(&ro, true) {
        Ok(acquired) => Ok(acquired),
        Err(e) if e.os_code == Some(5) => {
            drop(ro);
            let rw = match open_lock_file(dir, ".cargo-lock", true) {
                Ok(f) => f,
                Err(e) if is_not_found(&e) => return Ok(true),
                Err(e) if matches!(e.os_code, Some(32 | 33)) => return Ok(false),
                Err(e) => return Err(e.at(lock_path)),
            };
            try_lock_file(&rw, true).map_err(|e| e.at(lock_path))
        }
        Err(e) if matches!(e.os_code, Some(32 | 33)) => Ok(false),
        Err(e) => Err(e.at(lock_path)),
    }
}

fn check_single_cargo_lock(
    dir: &File,
    lock_path: &Path,
    timeout: Duration,
    cancel: &CancelToken,
) -> Result<()> {
    let deadline = Instant::now() + timeout;
    loop {
        cancel.check()?;
        if probe_cargo_lock_once(dir, lock_path)? {
            return Ok(());
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(Error::new(
                "FILE_IN_USE",
                "preflight",
                "检测到活跃的 Cargo 构建锁（.cargo-lock），请等待构建完成后重试",
            )
            .at(lock_path));
        }
        let wait_until = (now + ACTIVITY_LOCK_RETRY_INTERVAL).min(deadline);
        while Instant::now() < wait_until {
            cancel.check()?;
            let remain = wait_until.saturating_duration_since(Instant::now());
            thread::sleep(remain.min(ACTIVITY_LOCK_POLL_SLICE));
        }
    }
}

/// 严格匹配 `operation_id()` 生成的临时对象名：`.yugfs-<pid_hex>-<nanos_hex>-<seq_hex>`。
/// 防止将用户自建的同前缀目录（如 `.yugfs-backup`）误判为引擎临时残留。
pub(super) fn is_operation_temp_name(entry: &str) -> bool {
    let Some(rest) = entry.strip_prefix(".yugfs-") else {
        return false;
    };
    let mut parts = rest.split('-');
    let (Some(pid), Some(nanos), Some(seq), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    let is_lower_hex = |s: &str| {
        !s.is_empty()
            && s.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    };
    is_lower_hex(pid) && is_lower_hex(nanos) && nanos.len() >= 8 && is_lower_hex(seq)
}

fn check_cargo_locks_in_target_dir(
    dir_handle: &File,
    dir_path: &Path,
    depth: usize,
    cancel: &CancelToken,
) -> Result<()> {
    cancel.check()?;
    let lock_path = dir_path.join(".cargo-lock");
    check_single_cargo_lock(dir_handle, &lock_path, ACTIVITY_LOCK_TIMEOUT, cancel)?;
    if depth >= 2 {
        return Ok(());
    }
    let children = names(dir_handle, cancel)?;
    for entry in children {
        cancel.check()?;
        if entry.eq_ignore_ascii_case(".git")
            || entry.eq_ignore_ascii_case("node_modules")
            || entry.eq_ignore_ascii_case("deps")
            || entry.eq_ignore_ascii_case("build")
            || entry.eq_ignore_ascii_case("incremental")
            || entry.eq_ignore_ascii_case(".fingerprint")
            || entry.eq_ignore_ascii_case("examples")
        {
            continue;
        }
        let sub = match child(dir_handle, &entry, None, false) {
            Ok(f) => f,
            Err(_) => continue,
        };
        if is_link(&sub).unwrap_or(true) || !sub.metadata().map(|m| m.is_dir()).unwrap_or(false) {
            continue;
        }
        check_cargo_locks_in_target_dir(&sub, &dir_path.join(&entry), depth + 1, cancel)?;
    }
    Ok(())
}

pub(super) fn check_activity_locks(
    source: &Path,
    cache_dirs: &[String],
    activities: &[String],
    cancel: &CancelToken,
) -> Result<()> {
    cancel.check()?;
    let mut check_cargo = false;
    for act in activities {
        match act.as_str() {
            "managed_writer" => {}
            "cargo_profile_lock" => check_cargo = true,
            other => {
                return Err(invalid(&format!("不支持的构建活跃态检查标识：{other}")));
            }
        }
    }
    if !check_cargo {
        return Ok(());
    }

    let mut dirs_to_check: Vec<String> = Vec::with_capacity(cache_dirs.len() + 1);
    let mut seen: HashSet<String> = HashSet::new();
    for rel in cache_dirs.iter().map(String::as_str).chain(["target"]) {
        if rel.is_empty() || rel == "." {
            continue;
        }
        relative(rel)?;
        let norm = rel.replace('\\', "/").to_ascii_lowercase();
        if seen.insert(norm) {
            dirs_to_check.push(rel.to_owned());
        }
    }

    for rel in dirs_to_check {
        cancel.check()?;
        let dir_path = source.join(&rel);
        let dir_chain = match Chain::open(&dir_path) {
            Ok(c) => c,
            Err(e) if is_not_found(&e) => continue,
            Err(e) => return Err(e.at(&dir_path)),
        };
        if !dir_chain.last().metadata()?.is_dir() {
            continue;
        }
        check_cargo_locks_in_target_dir(dir_chain.last(), &dir_path, 0, cancel)?;
    }
    Ok(())
}

fn probe_cargo_locks_in_target_dir_once(
    dir_handle: &File,
    dir_path: &Path,
    depth: usize,
) -> Result<bool> {
    let lock_path = dir_path.join(".cargo-lock");
    if !probe_cargo_lock_once(dir_handle, &lock_path)? {
        return Ok(true);
    }
    if depth >= 2 {
        return Ok(false);
    }
    let cancel = CancelToken::default();
    let children = names(dir_handle, &cancel)?;
    for entry in children {
        if entry.eq_ignore_ascii_case(".git")
            || entry.eq_ignore_ascii_case("node_modules")
            || entry.eq_ignore_ascii_case("deps")
            || entry.eq_ignore_ascii_case("build")
            || entry.eq_ignore_ascii_case("incremental")
            || entry.eq_ignore_ascii_case(".fingerprint")
            || entry.eq_ignore_ascii_case("examples")
        {
            continue;
        }
        let sub = match child(dir_handle, &entry, None, false) {
            Ok(f) => f,
            Err(_) => continue,
        };
        if is_link(&sub).unwrap_or(true) || !sub.metadata().map(|m| m.is_dir()).unwrap_or(false) {
            continue;
        }
        if probe_cargo_locks_in_target_dir_once(&sub, &dir_path.join(&entry), depth + 1)? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn has_active_build_lock_once(ws_path: &Path, cache_dirs: &[String]) -> Result<bool> {
    let mut seen: HashSet<String> = HashSet::new();
    for rel in cache_dirs.iter().map(String::as_str).chain(["target"]) {
        let norm = normalize_rel_path(rel);
        if norm.is_empty() || norm == "." {
            continue;
        }
        if relative(&norm).is_err() {
            continue;
        }
        let key = norm.to_ascii_lowercase();
        if !seen.insert(key) {
            continue;
        }
        let dir_path = ws_path.join(&norm);
        let dir_chain = match Chain::open(&dir_path) {
            Ok(c) => c,
            Err(e) if is_not_found(&e) => continue,
            Err(e) => return Err(e.at(&dir_path)),
        };
        if !dir_chain.last().metadata()?.is_dir() {
            continue;
        }
        if probe_cargo_locks_in_target_dir_once(dir_chain.last(), &dir_path, 0)? {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(super) fn normalize_rel_path(rel: &str) -> String {
    rel.replace('\\', "/").trim_matches('/').to_owned()
}

fn is_managed_cache_entry(entry: &str, managed_cache_paths: &[String]) -> bool {
    let norm = normalize_rel_path(entry).to_ascii_lowercase();
    if norm.is_empty() {
        return false;
    }
    managed_cache_paths.iter().any(|m| {
        let base = normalize_rel_path(m).to_ascii_lowercase();
        !base.is_empty() && (norm == base || norm.starts_with(&format!("{base}/")))
    })
}

fn is_tool_temp_path(entry: &str) -> bool {
    let norm = normalize_rel_path(entry);
    !norm.is_empty() && norm.split('/').any(is_operation_temp_name)
}

#[derive(Clone, Debug, Default)]
struct ClassifiedStatus {
    tracked_modified: Vec<String>,
    untracked: Vec<String>,
    unknown_ignored: Vec<String>,
}

fn classify_worktree_status(
    raw: WorktreeStatus,
    managed_cache_paths: &[String],
) -> ClassifiedStatus {
    let untracked = raw
        .untracked
        .into_iter()
        .filter(|p| !is_tool_temp_path(p))
        .collect();
    let unknown_ignored = raw
        .ignored
        .into_iter()
        .filter(|p| !is_managed_cache_entry(p, managed_cache_paths) && !is_tool_temp_path(p))
        .collect();
    ClassifiedStatus {
        tracked_modified: raw.tracked_modified,
        untracked,
        unknown_ignored,
    }
}

fn format_sample(items: &[String], limit: usize) -> String {
    let shown: Vec<&str> = items.iter().take(limit).map(String::as_str).collect();
    if items.len() > limit {
        format!("{} 等共 {} 项", shown.join("、"), items.len())
    } else {
        shown.join("、")
    }
}

fn format_leases_summary(leases: &[LeaseInfo]) -> String {
    leases
        .iter()
        .take(3)
        .map(|l| {
            format!(
                "{}[holder={}, purpose={}, pid={}]",
                l.lease_id, l.holder, l.purpose, l.pid
            )
        })
        .collect::<Vec<_>>()
        .join("; ")
}

fn scan_managed_cache_for_sensitive(
    dir: &File,
    rel_prefix: &str,
    cancel: &CancelToken,
) -> Result<()> {
    for entry in names(dir, cancel)? {
        cancel.check()?;
        let sub_rel = format!("{rel_prefix}/{entry}");
        profiles::check_sensitive(Path::new(&sub_rel)).map_err(|_| {
            Error::new(
                "UNKNOWN_IGNORED_FILES",
                "preflight",
                format!(
                    "已登记受管缓存目录内检测到敏感或疑似用户文件（{sub_rel}），拒绝自动清理；请移走文件或确认后使用 --force"
                ),
            )
            .at(&sub_rel)
        })?;
        let item = match child(dir, &entry, None, false) {
            Ok(f) => f,
            Err(e) if is_not_found(&e) => continue,
            Err(e) => return Err(e),
        };
        if is_link(&item)? {
            continue;
        }
        if item.metadata()?.is_dir() {
            scan_managed_cache_for_sensitive(&item, &sub_rel, cancel)?;
        }
    }
    Ok(())
}

fn open_relative_child(root: &File, rel: &str, for_delete: bool) -> Result<Option<File>> {
    let norm = normalize_rel_path(rel);
    relative(&norm)?;
    let parts: Vec<&str> = norm.split('/').collect();
    let mut cur: Option<File> = None;
    for (idx, part) in parts.iter().enumerate() {
        let parent_ref = cur.as_ref().unwrap_or(root);
        let is_last = idx + 1 == parts.len();
        let next = if is_last && for_delete {
            reopen_owned(parent_ref, part)
        } else {
            child(parent_ref, part, None, false)
        };
        let next = match next {
            Ok(f) => f,
            Err(e) if is_not_found(&e) => return Ok(None),
            Err(e) => return Err(e),
        };
        reject_link(&next)?;
        cur = Some(next);
    }
    Ok(cur)
}

fn verify_managed_caches_safe(
    ws_root: &File,
    rec: &WorkspaceRecord,
    cancel: &CancelToken,
) -> Result<()> {
    for raw_rel in &rec.managed_cache_paths {
        cancel.check()?;
        let norm = normalize_rel_path(raw_rel);
        if norm.is_empty() {
            continue;
        }
        relative(&norm)?;
        let Some(handle) = open_relative_child(ws_root, &norm, false)? else {
            continue;
        };
        let key = norm.to_ascii_lowercase();
        if let Some(expected_id) = rec.managed_cache_ids.get(&key)
            && id(&handle)? != *expected_id
        {
            return Err(unsafe_path(&format!(
                "已登记受管缓存路径 {norm} 的对象身份与创建记录不符，拒绝在非 --force 模式下自动清理；请人工核实或使用 --force"
            ))
            .at(rec.path.join(&norm)));
        }
        if handle.metadata()?.is_dir() {
            scan_managed_cache_for_sensitive(&handle, &norm, cancel)?;
        }
    }
    Ok(())
}

fn dir_only_empty_or_engine_temps(dir: &File, cancel: &CancelToken) -> Result<bool> {
    reject_link(dir)?;
    for entry in names(dir, cancel)? {
        cancel.check()?;
        if is_operation_temp_name(&entry) {
            continue;
        }
        return Ok(false);
    }
    Ok(true)
}

fn clean_engine_temps_in_dir(dir: &File, cancel: &CancelToken) -> Result<()> {
    for entry in names(dir, cancel)? {
        cancel.check()?;
        if !is_operation_temp_name(&entry) {
            continue;
        }
        let item = match reopen_owned(dir, &entry) {
            Ok(f) => f,
            Err(e) if is_not_found(&e) => continue,
            Err(e) => return Err(e),
        };
        reject_link(&item)?;
        let item_id = id(&item)?;
        if item.metadata()?.is_dir() {
            clear_dir_verified(&item, &item_id, None, cancel)?;
        }
        crate::storage::platform::remove(&item)?;
    }
    Ok(())
}

fn clean_managed_caches_and_temps(
    ws_root: &File,
    rec: &WorkspaceRecord,
    cancel: &CancelToken,
) -> Result<bool> {
    let mut cleaned_any = false;
    verify_managed_caches_safe(ws_root, rec, cancel)?;
    let mut temp_parents: HashSet<String> = HashSet::new();

    for raw_rel in &rec.managed_cache_paths {
        cancel.check()?;
        let norm = normalize_rel_path(raw_rel);
        if norm.is_empty() {
            continue;
        }
        relative(&norm)?;
        if let Some((parent_rel, _)) = norm.rsplit_once('/') {
            temp_parents.insert(parent_rel.to_owned());
        }
        // 使用独立只读句柄检测构建锁，避免与后续 clear_dir_verified 共享同一目录句柄导致枚举游标停在 EOF。
        if let Some(probe_handle) = open_relative_child(ws_root, &norm, false)?
            && probe_handle.metadata()?.is_dir()
        {
            check_cargo_locks_in_target_dir(&probe_handle, &rec.path.join(&norm), 0, cancel)?;
        }
        let Some(handle) = open_relative_child(ws_root, &norm, true)? else {
            continue;
        };
        let key = norm.to_ascii_lowercase();
        let actual_id = id(&handle)?;
        if let Some(expected_id) = rec.managed_cache_ids.get(&key)
            && actual_id != *expected_id
        {
            return Err(unsafe_path(&format!(
                "已登记受管缓存路径 {norm} 的对象身份在清理前发生变化，已停止自动清理"
            ))
            .at(rec.path.join(&norm)));
        }
        if handle.metadata()?.is_dir() {
            clear_dir_verified(&handle, &actual_id, None, cancel)?;
        }
        crate::storage::platform::remove(&handle)?;
        cleaned_any = true;
    }

    // 清理工作空间根目录和缓存父目录下由引擎生成的 .yugfs-* 临时残留
    clean_engine_temps_in_dir(ws_root, cancel)?;
    for parent_rel in temp_parents {
        cancel.check()?;
        if let Some(parent_handle) = open_relative_child(ws_root, &parent_rel, false)?
            && parent_handle.metadata()?.is_dir()
        {
            clean_engine_temps_in_dir(&parent_handle, cancel)?;
        }
    }
    Ok(cleaned_any)
}

fn verify_worktree_unregistered(
    main: &Path,
    path: &Path,
    expected_id: Option<&Id>,
) -> Result<bool> {
    let entries = git::list_worktrees(main)?;
    Ok(match_worktree(&entries, path, expected_id).is_none())
}

fn unsaved_commit_error(stage: &'static str, info: &WorkspaceInfo) -> Error {
    let path_str = info.path.display();
    let msg = match (info.head_preservation, info.actual_head.as_deref()) {
        (HeadPreservation::UnsavedDetached, Some(oid)) => {
            let short = &oid[..oid.len().min(12)];
            format!(
                "工作空间处于 detached HEAD 且当前提交 {short} 未被任何分支、标签或远程引用保存，直接删除可能导致提交丢失。请先创建分支保存：git -C \"{path_str}\" switch -c <新分支名>（或 git branch <新分支名> {oid}），或确认放弃后使用 --force"
            )
        }
        (HeadPreservation::UnsavedDetached, None) => {
            format!(
                "工作空间处于 detached HEAD 且提交未被任何持久引用保存，直接删除可能导致提交丢失。请先执行 git -C \"{path_str}\" switch -c <新分支名> 保存提交，或确认放弃后使用 --force"
            )
        }
        _ => {
            format!(
                "无法确认工作空间当前 HEAD 提交是否已被持久 Git 引用保存，拒绝在非 --force 模式下删除。请先运行 git -C \"{path_str}\" status 与 git -C \"{path_str}\" log -1 核实，或确认后使用 --force"
            )
        }
    };
    Error::new("UNSAVED_COMMITS", stage, msg).at(&info.path)
}

fn read_record(records_dir: &File, filename: &str) -> Result<WorkspaceRecord> {
    let f = child(records_dir, filename, None, true)?;
    reject_link(&f)?;
    let rec: WorkspaceRecord =
        serde_json::from_reader(f).map_err(|_| unsafe_path("工作空间记录损坏"))?;
    let expected = record_file_name(&rec.workspace_id)?;
    if !expected.eq_ignore_ascii_case(filename) {
        return Err(unsafe_path("工作空间记录名称与标识不匹配"));
    }
    if local(&rec.path)? != rec.path {
        return Err(unsafe_path("工作空间记录路径无效"));
    }
    Ok(rec)
}

fn resolve_main_and_project(
    rec: &WorkspaceRecord,
) -> (Option<PathBuf>, Option<String>, Option<String>) {
    if let (Some(main), Some(project)) = (&rec.main_repo, &rec.project) {
        return (Some(main.clone()), Some(project.clone()), None);
    }
    let probe = rec.main_repo.as_deref().unwrap_or(&rec.repo);
    match RepoRef::load(probe) {
        Ok(r) => (
            Some(rec.main_repo.clone().unwrap_or(r.main)),
            Some(rec.project.clone().unwrap_or(r.key)),
            None,
        ),
        Err(e) => (
            rec.main_repo.clone(),
            rec.project.clone(),
            Some(format!("无法定位主仓：{}", e.message)),
        ),
    }
}

fn cached_worktrees<'a>(
    cache: &'a mut HashMap<PathBuf, std::result::Result<Vec<WorktreeEntry>, String>>,
    main: &Path,
) -> &'a std::result::Result<Vec<WorktreeEntry>, String> {
    cache
        .entry(main.to_path_buf())
        .or_insert_with(|| git::list_worktrees(main).map_err(|e| e.message))
}

fn match_worktree<'a>(
    entries: &'a [WorktreeEntry],
    path: &Path,
    expected_id: Option<&Id>,
) -> Option<&'a WorktreeEntry> {
    if let Some(found) = entries.iter().find(|e| path_eq(&e.path, path)) {
        return Some(found);
    }
    let expected = expected_id?;
    entries.iter().find(|e| {
        Chain::open(&e.path)
            .ok()
            .and_then(|c| id(c.last()).ok())
            .is_some_and(|actual| &actual == expected)
    })
}

fn inspect_record(
    rec: &WorkspaceRecord,
    volume: &str,
    lock_held: bool,
    worktrees_cache: &mut HashMap<PathBuf, std::result::Result<Vec<WorktreeEntry>, String>>,
) -> WorkspaceInfo {
    let mut warnings = vec![];
    let (main_repo, project, repo_warn) = resolve_main_and_project(rec);
    if let Some(w) = repo_warn {
        warnings.push(w);
    }

    let mut lock_check_failed = false;
    let active = if lock_held {
        false
    } else {
        match WorkspaceLock::try_acquire(&rec.workspace_id) {
            Ok(Some(_guard)) => false,
            Ok(None) => true,
            Err(e) => {
                lock_check_failed = true;
                warnings.push(format!("无法检测工作空间锁状态：{}", e.message));
                true
            }
        }
    };

    let mut lease_check_failed = false;
    let active_leases: Vec<LeaseInfo> = match inspect_leases(&rec.workspace_id) {
        Ok(list) => list.into_iter().filter(|l| l.active).collect(),
        Err(e) => {
            lease_check_failed = true;
            warnings.push(format!("无法检查工作空间租约状态：{}", e.message));
            vec![]
        }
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
                warnings.push("目标路径的文件身份或类型与登记不符，已禁止自动修改".into());
            }
            (true, matched)
        }
        Err(e) if is_not_found(&e) => (false, false),
        Err(e) => {
            warnings.push(format!("无法安全打开工作空间目录：{}", e.message));
            (true, false)
        }
    };

    let mut git_registered = false;
    let mut git_locked = false;
    let mut git_prunable = false;
    let mut detached_head = false;
    let mut detached_commit_saved = None;
    let mut head_preservation = HeadPreservation::Unknown;
    let mut actual_head = None;
    let mut actual_branch = None;

    if let Some(main) = &main_repo {
        match cached_worktrees(worktrees_cache, main) {
            Ok(entries) => {
                let id_hint = if directory_exists && identity_matched {
                    Some(&rec.id)
                } else {
                    None
                };
                if let Some(wt) = match_worktree(entries, &rec.path, id_hint) {
                    git_registered = true;
                    git_locked = wt.locked;
                    git_prunable = wt.prunable;
                    detached_head = wt.detached;
                    actual_head = wt.head.clone();
                    actual_branch = wt.branch.clone();
                    if wt.branch.is_some() && !wt.detached {
                        head_preservation = HeadPreservation::OnBranch;
                    } else if wt.detached {
                        if let Some(oid) = wt.head.as_deref() {
                            match git::commit_saved_by_persistent_ref(main, oid) {
                                Ok(true) => {
                                    detached_commit_saved = Some(true);
                                    head_preservation = HeadPreservation::SavedByRef;
                                }
                                Ok(false) => {
                                    detached_commit_saved = Some(false);
                                    head_preservation = HeadPreservation::UnsavedDetached;
                                }
                                Err(e) => {
                                    warnings.push(format!(
                                        "无法确认 detached HEAD 提交是否被持久引用保存：{}",
                                        e.message
                                    ));
                                    head_preservation = HeadPreservation::Unknown;
                                }
                            }
                        } else {
                            head_preservation = HeadPreservation::Unknown;
                        }
                    }
                }
            }
            Err(msg) => warnings.push(format!("读取 Git worktree 列表失败：{msg}")),
        }
    }

    let mut tracked_modified_count = 0usize;
    let mut untracked_count = 0usize;
    let mut unknown_ignored_count = 0usize;
    let mut unknown_ignored_sample = vec![];

    let dirty = if directory_exists && identity_matched && git_registered && !git_prunable {
        match git::preflight_status(&rec.path) {
            Ok(raw) => {
                let classified = classify_worktree_status(raw, &rec.managed_cache_paths);
                tracked_modified_count = classified.tracked_modified.len();
                untracked_count = classified.untracked.len();
                unknown_ignored_count = classified.unknown_ignored.len();
                unknown_ignored_sample = classified.unknown_ignored.into_iter().take(5).collect();
                Some(tracked_modified_count > 0 || untracked_count > 0)
            }
            Err(e) => {
                warnings.push(format!("无法检查工作树修改状态：{}", e.message));
                None
            }
        }
    } else {
        None
    };

    let active_build_detected = if directory_exists && identity_matched {
        match has_active_build_lock_once(&rec.path, &rec.managed_cache_paths) {
            Ok(b) => Some(b),
            Err(e) => {
                warnings.push(format!("无法检测构建活跃锁状态：{}", e.message));
                None
            }
        }
    } else {
        Some(false)
    };

    let status = if active {
        WorkspaceStatus::InProgress
    } else if directory_exists && !identity_matched {
        WorkspaceStatus::IdentityMismatch
    } else {
        match rec.state {
            Some(
                RecordState::Creating
                | RecordState::Failed
                | RecordState::Cancelled
                | RecordState::Removing,
            ) => WorkspaceStatus::Incomplete,
            Some(RecordState::Ready) | None => {
                if !directory_exists {
                    WorkspaceStatus::Missing
                } else if !git_registered || git_prunable {
                    WorkspaceStatus::Unregistered
                } else {
                    WorkspaceStatus::Ready
                }
            }
        }
    };

    let usage_state = if lock_check_failed {
        UsageState::Unknown
    } else if active {
        match rec.state {
            Some(RecordState::Creating) => UsageState::Creating,
            Some(RecordState::Removing) => UsageState::Removing,
            _ => UsageState::Removing,
        }
    } else if active_build_detected == Some(true) {
        UsageState::Building
    } else if !active_leases.is_empty() {
        UsageState::Leased
    } else if rec.state == Some(RecordState::Removing) {
        UsageState::Removing
    } else if rec.state == Some(RecordState::Creating) {
        UsageState::Creating
    } else if lease_check_failed
        || active_build_detected.is_none()
        || status == WorkspaceStatus::IdentityMismatch
    {
        UsageState::Unknown
    } else {
        UsageState::Idle
    };

    let recoverable = matches!(
        status,
        WorkspaceStatus::Incomplete | WorkspaceStatus::Missing
    );

    let name = rec.name.clone().unwrap_or_else(|| {
        rec.path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(&rec.workspace_id)
            .to_owned()
    });

    WorkspaceInfo {
        workspace_id: rec.workspace_id.clone(),
        name,
        path: rec.path.clone(),
        project,
        repo: rec.repo.clone(),
        main_repo,
        commit: rec.commit.clone(),
        branch: rec.branch.clone(),
        branch_created: rec.branch_created,
        requested_mode: rec.requested_mode,
        actual_mode: rec.actual_mode,
        baseline_id: rec.baseline_id.clone(),
        record_state: rec.state,
        status,
        usage_state,
        active,
        active_leases,
        active_build_detected,
        directory_exists,
        identity_matched,
        git_registered,
        git_locked,
        git_prunable,
        dirty,
        tracked_modified_count,
        untracked_count,
        unknown_ignored_count,
        unknown_ignored_sample,
        managed_cache_paths: rec.managed_cache_paths.clone(),
        detached_head,
        detached_commit_saved,
        head_preservation,
        actual_head,
        actual_branch,
        directory_created: rec.directory_created || directory_exists,
        workspace_created: rec.workspace_created || git_registered,
        source_ready: rec.source_ready || (rec.state.is_none() && status == WorkspaceStatus::Ready),
        cache_complete: rec.cache_complete,
        recoverable,
        created_at_ms: rec.created_at_ms,
        updated_at_ms: rec.updated_at_ms,
        last_error: rec.last_error.clone(),
        warnings,
    }
}

fn select_target<'a>(
    records: &'a [LoadedRecord],
    errors: &[Error],
    target: &str,
) -> Result<&'a LoadedRecord> {
    if target.is_empty() {
        return Err(invalid("目标工作空间标识不能为空"));
    }
    if let Some(found) = records.iter().find(|r| r.info.workspace_id == target) {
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
            if let Ok(expected) = record_file_name(target)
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
            Err(Error::new("WORKSPACE_NOT_FOUND", "locate", "未找到匹配的工作空间").at(target))
        }
        1 => Ok(matches.remove(0)),
        _ => {
            let ids: Vec<_> = matches
                .iter()
                .map(|m| m.info.workspace_id.as_str())
                .collect();
            Err(Error::new(
                "AMBIGUOUS_TARGET",
                "locate",
                format!(
                    "匹配到多个同名工作空间，请改用 workspaceId：{}",
                    ids.join(", ")
                ),
            )
            .at(target))
        }
    }
}

pub fn list(opts: &ListOptions) -> Result<WorkspaceList> {
    let scope = resolve_scope(&opts.repo, opts.all)?;
    let Some(mgmt) = scope.management else {
        return Ok(WorkspaceList {
            management: None,
            project: scope.project_filter,
            workspaces: vec![],
            errors: vec![],
        });
    };
    let root = mgmt.root.clone();
    list_in_root(
        &root,
        &scope.volume,
        scope.project_filter.as_deref(),
        Some(mgmt),
    )
}

pub(super) fn list_in_root(
    root: &Path,
    volume: &str,
    project_filter: Option<&str>,
    management: Option<Initialization>,
) -> Result<WorkspaceList> {
    let (loaded, errors) = load_all_records(root, volume, project_filter, &CancelToken::default())?;
    Ok(WorkspaceList {
        management,
        project: project_filter.map(str::to_owned),
        workspaces: loaded.into_iter().map(|r| r.info).collect(),
        errors,
    })
}

pub fn info(opts: &InfoOptions) -> Result<WorkspaceInfo> {
    let scope = resolve_scope(&opts.repo, opts.all)?;
    let mgmt = scope.management.ok_or_else(|| {
        Error::new(
            "WORKSPACE_NOT_FOUND",
            "locate",
            "当前卷尚未初始化工作空间管理根",
        )
    })?;
    info_in_root(
        &mgmt.root,
        &scope.volume,
        scope.project_filter.as_deref(),
        &opts.target,
    )
}

pub(super) fn info_in_root(
    root: &Path,
    volume: &str,
    project_filter: Option<&str>,
    target: &str,
) -> Result<WorkspaceInfo> {
    let (loaded, errors) = load_all_records(root, volume, project_filter, &CancelToken::default())?;
    Ok(select_target(&loaded, &errors, target)?.info.clone())
}

pub fn remove(opts: &RemoveOptions) -> Result<RemoveResult> {
    opts.cancel.check()?;
    let scope = resolve_scope(&opts.repo, opts.all)?;
    let mgmt = scope.management.ok_or_else(|| {
        Error::new(
            "WORKSPACE_NOT_FOUND",
            "locate",
            "当前卷尚未初始化工作空间管理根",
        )
    })?;
    remove_in_root(
        &mgmt.root,
        &scope.volume,
        scope.project_filter.as_deref(),
        opts,
    )
}

#[cfg(test)]
#[derive(Default)]
struct RemoveTestHooks<'a> {
    after_removing_persisted: Option<&'a dyn Fn(&Path)>,
    before_git_worktree_remove: Option<&'a dyn Fn(&Path)>,
}

pub(super) fn remove_in_root(
    root: &Path,
    volume: &str,
    project_filter: Option<&str>,
    opts: &RemoveOptions,
) -> Result<RemoveResult> {
    remove_in_root_inner(
        root,
        volume,
        project_filter,
        opts,
        #[cfg(test)]
        &RemoveTestHooks::default(),
    )
}

fn remove_in_root_inner(
    root: &Path,
    volume: &str,
    project_filter: Option<&str>,
    opts: &RemoveOptions,
    #[cfg(test)] hooks: &RemoveTestHooks<'_>,
) -> Result<RemoveResult> {
    opts.cancel.check()?;
    let (loaded, errors) = load_all_records(root, volume, project_filter, &opts.cancel)?;
    let found = select_target(&loaded, &errors, &opts.target)?;
    let mut rec = found.raw.clone();

    let _lock = WorkspaceLock::try_acquire(&rec.workspace_id)?.ok_or_else(|| {
        Error::new(
            "WORKSPACE_IN_USE",
            "lock",
            "工作空间正在被其他进程创建或清理，暂不能删除",
        )
        .at(&rec.path)
    })?;

    // 持锁后重新核对一次现场，避免竞态。
    let mut cache = HashMap::new();
    let info = inspect_record(&rec, volume, true, &mut cache);
    if info.status == WorkspaceStatus::IdentityMismatch {
        return Err(unsafe_path("目标路径身份不符或含不安全链接，拒绝自动删除").at(&info.path));
    }
    validate_removable_path(
        &info.path,
        root,
        info.main_repo.as_deref(),
        info.project.as_deref(),
    )?;
    let all_raw = load_all_raw_records(root, volume, &opts.cancel)?;
    let target_dir_id = (info.directory_exists && info.identity_matched).then_some(&rec.id);
    check_nested_workspaces(&all_raw, &rec.workspace_id, &info.path, target_dir_id)?;

    let mut warnings = info.warnings.clone();

    // 活跃租约检查：非 --force 默认拒绝；--force 显式记录警告并继续。
    let active_leases: Vec<LeaseInfo> = inspect_leases(&rec.workspace_id)?
        .into_iter()
        .filter(|l| l.active)
        .collect();
    if !active_leases.is_empty() {
        let summary = format_leases_summary(&active_leases);
        if !opts.force {
            return Err(Error::new(
                "WORKSPACE_IN_USE",
                "preflight",
                format!(
                    "工作空间当前持有 {} 个活跃租约（{}），请等待持锁方释放后重试，或确认后使用 --force",
                    active_leases.len(),
                    summary
                ),
            )
            .at(&info.path));
        }
        warnings.push(format!(
            "检测到 {} 个活跃工作空间租约（{}），已按 --force 授权继续删除",
            active_leases.len(),
            summary
        ));
    }

    if info.directory_exists && info.identity_matched {
        if std::env::current_dir()
            .ok()
            .and_then(|cwd| local(&cwd).ok())
            .is_some_and(|cwd| overlaps(&cwd, &info.path))
        {
            return Err(Error::new(
                "FILE_IN_USE",
                "preflight",
                "当前工作目录位于目标工作空间内，请先切换到其他目录后再删除",
            )
            .at(&info.path));
        }

        // 活跃构建锁检查（target 及所有已登记受管缓存目录）
        match check_activity_locks(
            &info.path,
            &rec.managed_cache_paths,
            &["cargo_profile_lock".into()],
            &opts.cancel,
        ) {
            Ok(()) => {}
            Err(e) if e.code == "CANCELLED" => return Err(e),
            Err(e) if !opts.force => return Err(e),
            Err(e) => warnings.push(format!(
                "检测到活跃构建锁或构建目录占用（{}），已按 --force 授权继续删除",
                e.message
            )),
        }

        if !opts.force {
            if info.git_locked {
                return Err(Error::new(
                    "WORKSPACE_LOCKED",
                    "preflight",
                    "工作树已锁定，请解锁或使用 --force",
                )
                .at(&info.path));
            }
            if !info.git_registered || info.git_prunable {
                return Err(Error::new(
                    "WORKSPACE_UNREGISTERED",
                    "preflight",
                    "工作空间未在 Git 正常登记或元数据已失效，无法安全核实未提交修改与提交保存状态；请人工检查目录内容后使用 --force",
                )
                .at(&info.path));
            }
            let dir_chain = same(&info.path, volume)?;
            if id(dir_chain.last())? != rec.id {
                return Err(unsafe_path("目标路径身份已变化，拒绝自动删除").at(&info.path));
            }
            let has_regular_git_file = match child(dir_chain.last(), ".git", None, false) {
                Ok(f) => !is_link(&f)? && f.metadata()?.is_file(),
                Err(e) if is_not_found(&e) => false,
                Err(e) => return Err(e),
            };
            if !has_regular_git_file {
                return Err(Error::new(
                    "WORKSPACE_UNREGISTERED",
                    "preflight",
                    "工作空间 .git 元数据文件缺失或损坏，无法安全核实状态；请人工检查目录内容后使用 --force",
                )
                .at(&info.path));
            }
            let raw_status = git::preflight_status(&info.path).map_err(|e| {
                Error::new(
                    "DIRTY_WORKSPACE",
                    "preflight",
                    format!(
                        "无法确认工作空间是否干净（{}），请核实后使用 --force",
                        e.message
                    ),
                )
                .at(&info.path)
            })?;
            let classified = classify_worktree_status(raw_status, &rec.managed_cache_paths);
            if !classified.tracked_modified.is_empty() {
                return Err(Error::new(
                    "DIRTY_WORKSPACE",
                    "preflight",
                    format!(
                        "工作空间存在未提交修改（{}），请先提交/清理或使用 --force",
                        format_sample(&classified.tracked_modified, 5)
                    ),
                )
                .at(&info.path));
            }
            if !classified.untracked.is_empty() {
                return Err(Error::new(
                    "DIRTY_WORKSPACE",
                    "preflight",
                    format!(
                        "工作空间存在未跟踪文件（{}），请先移走/提交或使用 --force",
                        format_sample(&classified.untracked, 5)
                    ),
                )
                .at(&info.path));
            }
            if !classified.unknown_ignored.is_empty() {
                return Err(Error::new(
                    "UNKNOWN_IGNORED_FILES",
                    "preflight",
                    format!(
                        "工作空间存在未登记为受管缓存的忽略文件（{}），可能包含 .env、私有配置或手工数据；请移走文件或确认后使用 --force",
                        format_sample(&classified.unknown_ignored, 5)
                    ),
                )
                .at(&info.path));
            }
            verify_managed_caches_safe(dir_chain.last(), &rec, &opts.cancel)?;
            if matches!(
                info.head_preservation,
                HeadPreservation::UnsavedDetached | HeadPreservation::Unknown
            ) {
                return Err(unsaved_commit_error("preflight", &info));
            }
        }
    }

    let branch_to_delete = if opts.delete_branch {
        let b = info
            .actual_branch
            .clone()
            .or_else(|| info.branch.clone())
            .ok_or_else(|| invalid("该工作空间未关联分支，无法执行 --delete-branch"))?;
        let main = info
            .main_repo
            .as_deref()
            .ok_or_else(|| Error::new("GIT_ERROR", "preflight", "找不到主仓，无法删除分支"))?;
        let entries = git::list_worktrees(main)?;
        let used_elsewhere = entries.iter().any(|e| {
            !path_eq(&e.path, &info.path)
                && e.branch
                    .as_deref()
                    .is_some_and(|n| n.eq_ignore_ascii_case(&b))
        });
        if used_elsewhere {
            return Err(Error::new(
                "BRANCH_IN_USE",
                "preflight",
                "分支正被其他工作树占用",
            ));
        }
        if git::branch_head(main, &b)?.is_none() {
            return Err(Error::new("GIT_ERROR", "preflight", "目标分支不存在"));
        }
        Some((b, main.to_path_buf()))
    } else {
        None
    };

    if opts.dry_run {
        return Ok(RemoveResult {
            warnings,
            workspace: info,
            dry_run: true,
            directory_removed: false,
            git_unregistered: false,
            branch_deleted: branch_to_delete.map(|(b, _)| b),
            record_removed: false,
        });
    }

    let records_chain = same(&root.join("records"), volume)?;
    rec.state = Some(RecordState::Removing);
    rec.updated_at_ms = Some(now_ms());
    save_record(records_chain.last(), &rec, true)?;

    #[cfg(test)]
    if let Some(hook) = hooks.after_removing_persisted {
        hook(&rec.path);
    }

    let purge_result = purge_workspace_artifacts(
        &rec,
        &info,
        volume,
        opts.force,
        false,
        &opts.cancel,
        &mut warnings,
        #[cfg(test)]
        hooks,
    );
    let (directory_removed, git_unregistered) = match purge_result {
        Ok(pair) => pair,
        Err(e) => {
            rec.last_error = Some(RecordError::from(&e));
            rec.updated_at_ms = Some(now_ms());
            let _ = save_record(records_chain.last(), &rec, true);
            return Err(e);
        }
    };

    let record_removed = delete_record_file(records_chain.last(), &rec.workspace_id)?;
    cleanup_stale_leases(&rec.workspace_id);
    cleanup_empty_project_dir(root, info.project.as_deref(), volume);

    let mut branch_deleted = None;
    if let Some((branch, main)) = branch_to_delete {
        match git::delete_branch(&main, &branch, opts.force) {
            Ok(()) => branch_deleted = Some(branch),
            Err(mut e) => {
                let partial = RemoveResult {
                    workspace: info,
                    dry_run: false,
                    directory_removed,
                    git_unregistered,
                    branch_deleted: None,
                    record_removed,
                    warnings,
                };
                e.message = format!(
                    "工作空间已移除，但删除分支 {branch} 失败（未合并时可加 --force）：{}",
                    e.message
                );
                e.data = Some(Box::new(serde_json::json!(partial)));
                return Err(e);
            }
        }
    }

    Ok(RemoveResult {
        workspace: info,
        dry_run: false,
        directory_removed,
        git_unregistered,
        branch_deleted,
        record_removed,
        warnings,
    })
}

#[allow(clippy::too_many_arguments)]
fn purge_workspace_artifacts(
    rec: &WorkspaceRecord,
    info: &WorkspaceInfo,
    volume: &str,
    force: bool,
    allow_empty_unregistered_cleanup: bool,
    cancel: &CancelToken,
    warnings: &mut Vec<String>,
    #[cfg(test)] hooks: &RemoveTestHooks<'_>,
) -> Result<(bool, bool)> {
    cancel.check()?;
    let mut directory_removed = false;
    let mut git_unregistered = false;

    if info.directory_exists && info.identity_matched {
        let parent_chain = same(parent(&rec.path)?, volume)?;
        let leaf_name = leaf(&rec.path)?;
        if info.git_registered
            && !info.git_prunable
            && let Some(main) = info.main_repo.as_deref()
        {
            let dir_handle = reopen_owned(parent_chain.last(), leaf_name)?;
            reject_link(&dir_handle)?;
            if id(&dir_handle)? != rec.id {
                return Err(unsafe_path("工作空间目录身份已改变，停止删除").at(&rec.path));
            }
            let has_regular_git_file = match child(&dir_handle, ".git", None, false) {
                Ok(f) => !is_link(&f)? && f.metadata()?.is_file(),
                Err(e) if is_not_found(&e) => false,
                Err(e) => return Err(e),
            };

            if !force {
                if !has_regular_git_file {
                    return Err(Error::new(
                        "WORKSPACE_UNREGISTERED",
                        "remove",
                        "工作空间 .git 元数据文件缺失或已损坏，拒绝在非 --force 模式下删除目录",
                    )
                    .at(&rec.path));
                }
                // 非 --force 安全删除：严禁清空整个目录，仅清理明确登记归属的受管缓存与引擎临时对象。
                clean_managed_caches_and_temps(&dir_handle, rec, cancel)?;
                drop(dir_handle);
                cancel.check()?;

                // 清理完缓存后、调用 Git 删除前再核查一次状态，收紧忽略文件与未跟踪文件的 TOCTOU 窗口。
                let post_status = git::preflight_status(&rec.path)?;
                let classified = classify_worktree_status(post_status, &rec.managed_cache_paths);
                if !classified.tracked_modified.is_empty() {
                    return Err(Error::new(
                        "DIRTY_WORKSPACE",
                        "remove",
                        format!(
                            "预检后检测到工作空间产生未提交修改（{}），已中止安全删除并保留数据",
                            format_sample(&classified.tracked_modified, 5)
                        ),
                    )
                    .at(&rec.path));
                }
                if !classified.untracked.is_empty() {
                    return Err(Error::new(
                        "DIRTY_WORKSPACE",
                        "remove",
                        format!(
                            "预检后检测到工作空间新增未跟踪文件（{}），已中止安全删除并保留数据",
                            format_sample(&classified.untracked, 5)
                        ),
                    )
                    .at(&rec.path));
                }
                if !classified.unknown_ignored.is_empty() {
                    return Err(Error::new(
                        "UNKNOWN_IGNORED_FILES",
                        "remove",
                        format!(
                            "预检后检测到未知忽略文件（{}），已中止安全删除并保留数据",
                            format_sample(&classified.unknown_ignored, 5)
                        ),
                    )
                    .at(&rec.path));
                }

                #[cfg(test)]
                if let Some(hook) = hooks.before_git_worktree_remove {
                    hook(&rec.path);
                }

                cancel.check()?;
                // 保留 Git 原生非 --force 保护，严禁失败后自动降级为暴力删除目录。
                git::worktree_remove(main, &rec.path, WorktreeRemoveMode::Safe).map_err(|e| {
                    Error::new(
                        "GIT_ERROR",
                        "remove",
                        format!(
                            "Git 安全移除工作树被拒绝（已保留目录与全部数据，未降级强制删除）：{}",
                            e.message
                        ),
                    )
                    .at(&rec.path)
                })?;

                if !verify_worktree_unregistered(main, &rec.path, Some(&rec.id))? {
                    return Err(Error::new(
                        "GIT_ERROR",
                        "remove",
                        "git worktree remove 返回成功，但复查 git worktree list 仍存在该工作树登记；未自动执行全局 prune，请手工核实",
                    )
                    .at(&rec.path));
                }
                git_unregistered = true;

                match Chain::open(&rec.path) {
                    Err(e) if is_not_found(&e) => directory_removed = true,
                    Ok(rem) => {
                        if id(rem.last())? == rec.id && names(rem.last(), cancel)?.is_empty() {
                            drop(rem);
                            let h = reopen_owned(parent_chain.last(), leaf_name)?;
                            reject_link(&h)?;
                            if id(&h)? == rec.id {
                                crate::storage::platform::remove(&h)?;
                                directory_removed = true;
                            }
                        } else {
                            return Err(Error::new(
                                "IO_ERROR",
                                "remove",
                                "Git 已注销工作树，但目录仍非空且存在残留文件，已保守停止删除",
                            )
                            .at(&rec.path));
                        }
                    }
                    Err(e) => return Err(e),
                }
            } else if has_regular_git_file {
                // 用户显式授权 --force：先按父句柄安全清空内容（避免外部 Junction 逃逸并处理只读文件），再调用 Git 精确注销。
                clear_dir_verified(&dir_handle, &rec.id, Some(".git"), cancel)?;
                drop(dir_handle);

                let mode = if info.git_locked {
                    WorktreeRemoveMode::ForceLocked
                } else {
                    WorktreeRemoveMode::Force
                };
                match git::worktree_remove(main, &rec.path, mode) {
                    Ok(()) => {
                        match verify_worktree_unregistered(main, &rec.path, Some(&rec.id)) {
                            Ok(true) => git_unregistered = true,
                            Ok(false) => {
                                warnings.push(
                                    "git worktree remove 返回成功，但复查 git worktree list 仍存在该工作树登记；为保护同仓其他工作树未自动执行全局 prune，请先运行 yugfs workspace prune-git --dry-run 检查"
                                        .into(),
                                );
                            }
                            Err(e) => {
                                warnings.push(format!(
                                    "无法复查 Git worktree 注销状态（{}），未确认注销成功",
                                    e.message
                                ));
                            }
                        }
                        match Chain::open(&rec.path) {
                            Err(e) if is_not_found(&e) => directory_removed = true,
                            Ok(_) => {
                                match remove_tree_verified(
                                    parent_chain.last(),
                                    leaf_name,
                                    &rec.id,
                                    cancel,
                                ) {
                                    Ok(()) => directory_removed = true,
                                    Err(rm_err) if is_not_found(&rm_err) => {
                                        directory_removed = true;
                                    }
                                    Err(rm_err) => return Err(rm_err),
                                }
                            }
                            Err(e) => return Err(e),
                        }
                    }
                    Err(e) => {
                        warnings.push(format!(
                            "Git 精确注销工作树失败，已改用安全句柄清理目录；为保护同仓其他工作树，未自动执行 git worktree prune --expire now，请先运行 yugfs workspace prune-git --dry-run 核对受影响项后再显式清理：{}",
                            e.message
                        ));
                        match remove_tree_verified(parent_chain.last(), leaf_name, &rec.id, cancel)
                        {
                            Ok(()) => directory_removed = true,
                            Err(rm_err) if is_not_found(&rm_err) => directory_removed = true,
                            Err(rm_err) => return Err(rm_err),
                        }
                    }
                }
            } else {
                drop(dir_handle);
                remove_tree_verified(parent_chain.last(), leaf_name, &rec.id, cancel)?;
                directory_removed = true;
                warnings.push(
                    "工作空间 .git 文件缺失或损坏，已清理目录但未自动执行仓库级 git worktree prune；请先运行 yugfs workspace prune-git --dry-run 核对后再显式清理"
                        .into(),
                );
            }
        } else {
            if !force {
                if !allow_empty_unregistered_cleanup {
                    return Err(Error::new(
                        "WORKSPACE_UNREGISTERED",
                        "remove",
                        "工作空间未在 Git 正常登记，拒绝在非 --force 模式下直接删除目录",
                    )
                    .at(&rec.path));
                }
                let dir_handle = reopen_owned(parent_chain.last(), leaf_name)?;
                reject_link(&dir_handle)?;
                if id(&dir_handle)? != rec.id {
                    return Err(unsafe_path("工作空间目录身份已改变，停止删除").at(&rec.path));
                }
                if !dir_only_empty_or_engine_temps(&dir_handle, cancel)? {
                    return Err(Error::new(
                        "WORKSPACE_UNREGISTERED",
                        "recover",
                        "未完成检出的目录中包含非引擎临时文件，拒绝在非 --force 模式下清理",
                    )
                    .at(&rec.path));
                }
                drop(dir_handle);
            }
            remove_tree_verified(parent_chain.last(), leaf_name, &rec.id, cancel)?;
            directory_removed = true;
            if info.git_registered {
                warnings.push(
                    "工作空间目录已清理，但无法通过 Git 单工作树接口注销；为保护同仓其他工作树未自动执行全局 git worktree prune，请先运行 yugfs workspace prune-git --dry-run 检查"
                        .into(),
                );
            }
        }
    } else if info.git_registered {
        warnings.push(
            "工作空间目录已不存在，无法通过 Git 单工作树接口注销；为保护同仓其他工作树（含外部工具或离线路径工作树），已禁止自动执行 git worktree prune --expire now。请先运行 yugfs workspace prune-git --dry-run 核对受影响工作树后再按需执行 yugfs workspace prune-git --yes"
                .into(),
        );
    }

    Ok((directory_removed, git_unregistered))
}

fn validate_removable_path(
    path: &Path,
    root: &Path,
    main: Option<&Path>,
    project: Option<&str>,
) -> Result<()> {
    if leaf(path)?.eq_ignore_ascii_case(crate::MOUNT_NAME)
        || leaf(path)?.eq_ignore_ascii_case(".git")
    {
        return Err(unsafe_path("受管入口或元数据路径拒绝删除").at(path));
    }
    if let Some(main) = main
        && overlaps(path, main)
    {
        return Err(unsafe_path("工作空间路径与主仓重叠，拒绝删除").at(path));
    }
    if overlaps(path, root) {
        let allowed_parent = project.map(|key| root.join("workspaces").join(key));
        let ok = allowed_parent
            .as_deref()
            .is_some_and(|managed| parent(path).ok().is_some_and(|p| path_eq(p, managed)));
        if !ok {
            return Err(unsafe_path("工作空间路径与管理根非法重叠，拒绝删除").at(path));
        }
    }
    Ok(())
}

fn cleanup_empty_project_dir(root: &Path, project: Option<&str>, volume: &str) {
    let Some(key) = project else {
        return;
    };
    let Ok(parent_chain) = same(&root.join("workspaces"), volume) else {
        return;
    };
    let Ok(dir) = reopen_owned(parent_chain.last(), key) else {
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

pub fn recover(opts: &RecoverOptions) -> Result<RecoverReport> {
    opts.cancel.check()?;
    let scope = resolve_scope(&opts.repo, opts.all)?;
    let Some(mgmt) = scope.management else {
        if let Some(target) = &opts.target {
            return Err(Error::new(
                "WORKSPACE_NOT_FOUND",
                "locate",
                "当前卷尚未初始化工作空间管理根",
            )
            .at(target));
        }
        return Ok(RecoverReport {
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
    recover_in_root(
        &root,
        &scope.volume,
        scope.project_filter.as_deref(),
        Some(mgmt),
        opts,
    )
}

pub(super) fn recover_in_root(
    root: &Path,
    volume: &str,
    project_filter: Option<&str>,
    management: Option<Initialization>,
    opts: &RecoverOptions,
) -> Result<RecoverReport> {
    opts.cancel.check()?;
    let (loaded, mut errors) = load_all_records(root, volume, project_filter, &opts.cancel)?;

    let targets: Vec<&LoadedRecord> = if let Some(target) = &opts.target {
        let found = select_target(&loaded, &errors, target)?;
        match found.info.status {
            WorkspaceStatus::InProgress => {
                return Err(Error::new(
                    "WORKSPACE_IN_USE",
                    "recover",
                    "工作空间正在被其他进程操作，不能恢复清理",
                )
                .at(&found.info.path));
            }
            WorkspaceStatus::IdentityMismatch => {
                return Err(
                    unsafe_path("工作空间路径已被替换或含不安全链接，拒绝自动恢复清理")
                        .at(&found.info.path),
                );
            }
            WorkspaceStatus::Ready => {
                return Err(
                    invalid("工作空间状态正常，无需恢复；如需移除请使用 workspace remove")
                        .at(&found.info.path),
                );
            }
            WorkspaceStatus::Unregistered => {
                return Err(invalid(
                    "工作空间目录仍存在但未登记到 Git，可能包含未提交内容；请核实后使用 workspace remove",
                )
                .at(&found.info.path));
            }
            WorkspaceStatus::Incomplete | WorkspaceStatus::Missing => vec![found],
        }
    } else {
        loaded.iter().collect()
    };

    let mut report = RecoverReport {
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

    let records_chain = if !opts.dry_run && !targets.is_empty() {
        Some(same(&root.join("records"), volume)?)
    } else {
        None
    };

    for item in targets {
        opts.cancel.check()?;
        if !item.info.recoverable {
            if matches!(
                item.info.status,
                WorkspaceStatus::InProgress
                    | WorkspaceStatus::IdentityMismatch
                    | WorkspaceStatus::Unregistered
            ) {
                let reason = match item.info.status {
                    WorkspaceStatus::InProgress => "其他进程正在操作该工作空间，已跳过",
                    WorkspaceStatus::IdentityMismatch => {
                        "目标路径身份与登记不符，已跳过并需人工核实"
                    }
                    WorkspaceStatus::Unregistered => {
                        "目录仍存在但未在 Git 登记，请人工核实或使用 workspace remove"
                    }
                    _ => "",
                };
                report.skipped += 1;
                report.items.push(RecoverItem {
                    workspace_id: item.info.workspace_id.clone(),
                    name: item.info.name.clone(),
                    path: item.info.path.clone(),
                    status: item.info.status,
                    action: "skipped",
                    directory_removed: false,
                    git_unregistered: false,
                    branch_deleted: None,
                    record_removed: false,
                    reason: Some(reason.into()),
                    warnings: item.info.warnings.clone(),
                    error: None,
                });
            }
            continue;
        }

        let Some(_lock) = WorkspaceLock::try_acquire(&item.raw.workspace_id)? else {
            report.skipped += 1;
            report.items.push(RecoverItem {
                workspace_id: item.info.workspace_id.clone(),
                name: item.info.name.clone(),
                path: item.info.path.clone(),
                status: WorkspaceStatus::InProgress,
                action: "skipped",
                directory_removed: false,
                git_unregistered: false,
                branch_deleted: None,
                record_removed: false,
                reason: Some("工作空间刚被其他进程占用，已跳过".into()),
                warnings: item.info.warnings.clone(),
                error: None,
            });
            continue;
        };

        let mut cache = HashMap::new();
        let fresh = inspect_record(&item.raw, volume, true, &mut cache);
        if !fresh.recoverable {
            report.skipped += 1;
            report.items.push(RecoverItem {
                workspace_id: fresh.workspace_id,
                name: fresh.name,
                path: fresh.path,
                status: fresh.status,
                action: "skipped",
                directory_removed: false,
                git_unregistered: false,
                branch_deleted: None,
                record_removed: false,
                reason: Some("复检后状态已变化，已跳过".into()),
                warnings: fresh.warnings,
                error: None,
            });
            continue;
        }
        if let Err(e) = validate_removable_path(
            &fresh.path,
            root,
            fresh.main_repo.as_deref(),
            fresh.project.as_deref(),
        ) {
            if opts.target.is_some() {
                return Err(e);
            }
            report.skipped += 1;
            report.items.push(RecoverItem {
                workspace_id: fresh.workspace_id,
                name: fresh.name,
                path: fresh.path,
                status: fresh.status,
                action: "skipped",
                directory_removed: false,
                git_unregistered: false,
                branch_deleted: None,
                record_removed: false,
                reason: Some(e.message),
                warnings: fresh.warnings,
                error: None,
            });
            continue;
        }
        let all_raw = load_all_raw_records(root, volume, &opts.cancel)?;
        let target_dir_id =
            (fresh.directory_exists && fresh.identity_matched).then_some(&item.raw.id);
        if let Err(e) =
            check_nested_workspaces(&all_raw, &fresh.workspace_id, &fresh.path, target_dir_id)
        {
            if opts.target.is_some() {
                return Err(e);
            }
            report.skipped += 1;
            report.items.push(RecoverItem {
                workspace_id: fresh.workspace_id,
                name: fresh.name,
                path: fresh.path,
                status: fresh.status,
                action: "skipped",
                directory_removed: false,
                git_unregistered: false,
                branch_deleted: None,
                record_removed: false,
                reason: Some(e.message),
                warnings: fresh.warnings,
                error: None,
            });
            continue;
        }
        let mut item_warnings = fresh.warnings.clone();
        let mut allow_empty_unregistered = false;

        if fresh.directory_exists && fresh.identity_matched {
            if std::env::current_dir()
                .ok()
                .and_then(|cwd| local(&cwd).ok())
                .is_some_and(|cwd| overlaps(&cwd, &fresh.path))
            {
                let err = Error::new(
                    "FILE_IN_USE",
                    "recover",
                    "当前工作目录位于目标工作空间内，请先切换到其他目录后再恢复清理",
                )
                .at(&fresh.path);
                if opts.target.is_some() {
                    return Err(err);
                }
                report.skipped += 1;
                report.items.push(RecoverItem {
                    workspace_id: fresh.workspace_id,
                    name: fresh.name,
                    path: fresh.path,
                    status: fresh.status,
                    action: "skipped",
                    directory_removed: false,
                    git_unregistered: false,
                    branch_deleted: None,
                    record_removed: false,
                    reason: Some(err.message),
                    warnings: item_warnings,
                    error: None,
                });
                continue;
            }

            let active_leases: Vec<LeaseInfo> = inspect_leases(&fresh.workspace_id)?
                .into_iter()
                .filter(|l| l.active)
                .collect();
            if !active_leases.is_empty() {
                let summary = format_leases_summary(&active_leases);
                if !opts.force {
                    let err = Error::new(
                        "WORKSPACE_IN_USE",
                        "recover",
                        format!(
                            "工作空间当前持有 {} 个活跃租约（{}），已拒绝自动恢复清理（如需强制清理请加 --force）",
                            active_leases.len(),
                            summary
                        ),
                    )
                    .at(&fresh.path);
                    if opts.target.is_some() {
                        return Err(err);
                    }
                    report.skipped += 1;
                    report.items.push(RecoverItem {
                        workspace_id: fresh.workspace_id,
                        name: fresh.name,
                        path: fresh.path,
                        status: fresh.status,
                        action: "skipped",
                        directory_removed: false,
                        git_unregistered: false,
                        branch_deleted: None,
                        record_removed: false,
                        reason: Some(err.message),
                        warnings: item_warnings,
                        error: None,
                    });
                    continue;
                }
                item_warnings.push(format!(
                    "检测到 {} 个活跃租约（{}），已按 --force 授权继续恢复清理",
                    active_leases.len(),
                    summary
                ));
            }

            match check_activity_locks(
                &fresh.path,
                &item.raw.managed_cache_paths,
                &["cargo_profile_lock".into()],
                &opts.cancel,
            ) {
                Ok(()) => {}
                Err(e) if e.code == "CANCELLED" => return Err(e),
                Err(e) if !opts.force => {
                    if opts.target.is_some() {
                        return Err(e.stage("recover"));
                    }
                    report.skipped += 1;
                    report.items.push(RecoverItem {
                        workspace_id: fresh.workspace_id,
                        name: fresh.name,
                        path: fresh.path,
                        status: fresh.status,
                        action: "skipped",
                        directory_removed: false,
                        git_unregistered: false,
                        branch_deleted: None,
                        record_removed: false,
                        reason: Some(e.message),
                        warnings: item_warnings,
                        error: None,
                    });
                    continue;
                }
                Err(e) => item_warnings.push(format!(
                    "检测到活跃构建锁（{}），已按 --force 授权继续恢复清理",
                    e.message
                )),
            }

            if !opts.force {
                let mut block_err: Option<Error> = None;
                if fresh.git_locked {
                    block_err = Some(
                        Error::new(
                            "WORKSPACE_LOCKED",
                            "recover",
                            "中断工作空间已锁定，请解锁或使用 --force",
                        )
                        .at(&fresh.path),
                    );
                } else if !fresh.git_registered || fresh.git_prunable {
                    let is_pre_checkout_empty = !item.raw.workspace_created
                        && same(&fresh.path, volume)
                            .ok()
                            .and_then(|c| {
                                dir_only_empty_or_engine_temps(c.last(), &opts.cancel).ok()
                            })
                            .unwrap_or(false);
                    if is_pre_checkout_empty {
                        allow_empty_unregistered = true;
                    } else {
                        block_err = Some(
                            Error::new(
                                "WORKSPACE_UNREGISTERED",
                                "recover",
                                "中断工作空间未在 Git 正常登记且目录可能包含用户文件，已拒绝自动清理（如需强制清理请加 --force）",
                            )
                            .at(&fresh.path),
                        );
                    }
                } else if fresh.dirty == Some(true) {
                    block_err = Some(
                        Error::new(
                            "DIRTY_WORKSPACE",
                            "recover",
                            "中断工作空间中存在未提交修改或未跟踪文件，请先核实或使用 --force",
                        )
                        .at(&fresh.path),
                    );
                } else if fresh.dirty.is_none() {
                    block_err = Some(
                        Error::new(
                            "DIRTY_WORKSPACE",
                            "recover",
                            "无法确认中断工作空间是否干净，已拒绝自动清理（如需强制清理请加 --force）",
                        )
                        .at(&fresh.path),
                    );
                } else if fresh.unknown_ignored_count > 0 {
                    block_err = Some(
                        Error::new(
                            "UNKNOWN_IGNORED_FILES",
                            "recover",
                            format!(
                                "中断工作空间包含未知忽略文件（{}），已拒绝自动清理；请移走文件或使用 --force",
                                format_sample(&fresh.unknown_ignored_sample, 5)
                            ),
                        )
                        .at(&fresh.path),
                    );
                } else if matches!(
                    fresh.head_preservation,
                    HeadPreservation::UnsavedDetached | HeadPreservation::Unknown
                ) {
                    block_err = Some(unsaved_commit_error("recover", &fresh));
                } else if let Ok(dir_chain) = same(&fresh.path, volume)
                    && let Err(e) =
                        verify_managed_caches_safe(dir_chain.last(), &item.raw, &opts.cancel)
                {
                    block_err = Some(e.stage("recover"));
                }

                if let Some(err) = block_err {
                    if opts.target.is_some() {
                        return Err(err);
                    }
                    report.skipped += 1;
                    report.items.push(RecoverItem {
                        workspace_id: fresh.workspace_id,
                        name: fresh.name,
                        path: fresh.path,
                        status: fresh.status,
                        action: "skipped",
                        directory_removed: false,
                        git_unregistered: false,
                        branch_deleted: None,
                        record_removed: false,
                        reason: Some(err.message),
                        warnings: item_warnings,
                        error: None,
                    });
                    continue;
                }
            }
        }

        let candidate_branch = plan_recover_branch(&item.raw, &fresh, &mut item_warnings);

        if opts.dry_run {
            report.recovered += 1;
            let planned_git_unreg = fresh.directory_exists
                && fresh.identity_matched
                && fresh.git_registered
                && !fresh.git_prunable;
            report.items.push(RecoverItem {
                workspace_id: fresh.workspace_id,
                name: fresh.name,
                path: fresh.path,
                status: fresh.status,
                action: "plan",
                directory_removed: fresh.directory_exists && fresh.identity_matched,
                git_unregistered: planned_git_unreg,
                branch_deleted: candidate_branch,
                record_removed: true,
                reason: Some(if fresh.status == WorkspaceStatus::Missing {
                    "清理悬空 YuG 记录（不自动执行全局 git worktree prune）".into()
                } else {
                    "清理中断或失败的工作空间残留".into()
                }),
                warnings: item_warnings,
                error: None,
            });
            continue;
        }

        let rec_dir = records_chain
            .as_ref()
            .ok_or_else(|| Error::new("INTERNAL_ERROR", "recover", "缺少记录目录句柄"))?
            .last();
        let mut updating = item.raw.clone();
        updating.state = Some(RecordState::Removing);
        updating.updated_at_ms = Some(now_ms());
        let exec = (|| -> Result<(bool, bool, Option<String>, bool)> {
            save_record(rec_dir, &updating, true)?;
            let (dir_removed, git_unreg) = purge_workspace_artifacts(
                &updating,
                &fresh,
                volume,
                opts.force,
                allow_empty_unregistered,
                &opts.cancel,
                &mut item_warnings,
                #[cfg(test)]
                &RemoveTestHooks::default(),
            )?;
            let mut deleted_branch = None;
            if let Some(branch) = &candidate_branch
                && let Some(main) = fresh.main_repo.as_deref()
            {
                match git::delete_branch(main, branch, true) {
                    Ok(()) => deleted_branch = Some(branch.clone()),
                    Err(e) => {
                        item_warnings.push(format!("未能删除空壳新建分支 {branch}：{}", e.message))
                    }
                }
            }
            let rec_removed = delete_record_file(rec_dir, &updating.workspace_id)?;
            cleanup_stale_leases(&updating.workspace_id);
            cleanup_empty_project_dir(root, fresh.project.as_deref(), volume);
            Ok((dir_removed, git_unreg, deleted_branch, rec_removed))
        })();

        match exec {
            Ok((directory_removed, git_unregistered, branch_deleted, record_removed)) => {
                report.recovered += 1;
                report.items.push(RecoverItem {
                    workspace_id: fresh.workspace_id,
                    name: fresh.name,
                    path: fresh.path,
                    status: fresh.status,
                    action: "recovered",
                    directory_removed,
                    git_unregistered,
                    branch_deleted,
                    record_removed,
                    reason: None,
                    warnings: item_warnings,
                    error: None,
                });
            }
            Err(e) => {
                report.failed += 1;
                errors.push(e.clone());
                report.items.push(RecoverItem {
                    workspace_id: fresh.workspace_id,
                    name: fresh.name,
                    path: fresh.path,
                    status: fresh.status,
                    action: "failed",
                    directory_removed: false,
                    git_unregistered: false,
                    branch_deleted: None,
                    record_removed: false,
                    reason: Some(e.message.clone()),
                    warnings: item_warnings,
                    error: Some(e),
                });
            }
        }
    }

    if opts.target.is_none() {
        if !errors.is_empty() {
            report
                .warnings
                .push("存在损坏或无法读取的工作空间记录，已暂停孤立临时残留清理以防误删".into());
        } else {
            recover_orphan_temps(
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
            format!("{} 项工作空间恢复清理失败", report.failed),
        );
        e.data = Some(Box::new(serde_json::json!(report)));
        return Err(e);
    }
    Ok(report)
}

fn has_active_workspace_in_project(all_records: &[WorkspaceRecord], project: &str) -> bool {
    for rec in all_records {
        let belongs = rec.project.as_deref().is_none_or(|p| p == project);
        if !belongs {
            continue;
        }
        match WorkspaceLock::try_acquire(&rec.workspace_id) {
            Ok(Some(_guard)) => {}
            Ok(None) | Err(_) => return true,
        }
    }
    false
}

fn remove_file_verified(parent: &File, entry: &str, expected: &Id, path: &Path) -> Result<()> {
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

fn recover_orphan_temps(
    root: &Path,
    volume: &str,
    project_filter: Option<&str>,
    dry_run: bool,
    cancel: &CancelToken,
    report: &mut RecoverReport,
    errors: &mut Vec<Error>,
) -> Result<()> {
    let ws_root = root.join("workspaces");
    let ws_root_chain = match same(&ws_root, volume) {
        Ok(c) => c,
        Err(e) if is_not_found(&e) => return Ok(()),
        Err(e) => return Err(e),
    };

    let project_dirs: Vec<String> = if let Some(proj) = project_filter {
        vec![proj.to_owned()]
    } else {
        let mut dirs = vec![];
        let mut children = names(ws_root_chain.last(), cancel)?;
        children.sort();
        for entry in children {
            cancel.check()?;
            if let Ok(h) = child(ws_root_chain.last(), &entry, None, false)
                && !is_link(&h).unwrap_or(true)
                && h.metadata().map(|m| m.is_dir()).unwrap_or(false)
            {
                dirs.push(entry);
            }
        }
        dirs
    };

    let all_records = load_all_raw_records(root, volume, cancel)?;
    for proj in project_dirs {
        cancel.check()?;
        let proj_path = ws_root.join(&proj);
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
            .filter(|e| is_operation_temp_name(e))
            .collect();
        if orphans.is_empty() {
            continue;
        }
        if has_active_workspace_in_project(&all_records, &proj) {
            report.warnings.push(format!(
                "项目 {proj} 存在活跃工作空间操作，已跳过 {} 项孤立临时残留清理",
                orphans.len()
            ));
            continue;
        }

        let mut cleaned_any = false;
        for entry in orphans {
            cancel.check()?;
            let item_path = proj_path.join(&entry);
            if all_records.iter().any(|r| overlaps(&r.path, &item_path)) {
                report.warnings.push(format!(
                    "临时条目与已登记工作空间路径重叠，已跳过：{}",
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
                report.items.push(RecoverItem {
                    workspace_id: entry.clone(),
                    name: entry,
                    path: item_path,
                    status: WorkspaceStatus::Incomplete,
                    action: "plan",
                    directory_removed: true,
                    git_unregistered: false,
                    branch_deleted: None,
                    record_removed: false,
                    reason: Some("清理孤立临时残留（.yugfs-*）".into()),
                    warnings: vec![],
                    error: None,
                });
                continue;
            }

            let exec = if is_dir {
                remove_tree_verified(proj_chain.last(), &entry, &item_id, cancel)
            } else {
                remove_file_verified(proj_chain.last(), &entry, &item_id, &item_path)
            };
            match exec {
                Ok(()) => {
                    cleaned_any = true;
                    report.recovered += 1;
                    report.items.push(RecoverItem {
                        workspace_id: entry.clone(),
                        name: entry,
                        path: item_path,
                        status: WorkspaceStatus::Incomplete,
                        action: "recovered",
                        directory_removed: true,
                        git_unregistered: false,
                        branch_deleted: None,
                        record_removed: false,
                        reason: Some("已清理孤立临时残留（.yugfs-*）".into()),
                        warnings: vec![],
                        error: None,
                    });
                }
                Err(e) => {
                    report.failed += 1;
                    errors.push(e.clone());
                    report.items.push(RecoverItem {
                        workspace_id: entry.clone(),
                        name: entry,
                        path: item_path,
                        status: WorkspaceStatus::Incomplete,
                        action: "failed",
                        directory_removed: false,
                        git_unregistered: false,
                        branch_deleted: None,
                        record_removed: false,
                        reason: Some(e.message.clone()),
                        warnings: vec![],
                        error: Some(e),
                    });
                }
            }
        }
        if cleaned_any {
            cleanup_empty_project_dir(root, Some(&proj), volume);
        }
    }
    Ok(())
}

fn plan_recover_branch(
    rec: &WorkspaceRecord,
    info: &WorkspaceInfo,
    warnings: &mut Vec<String>,
) -> Option<String> {
    if !rec.branch_created || info.status != WorkspaceStatus::Incomplete {
        return None;
    }
    // 只有创建期中断（未进入 ready/removing）且分支仍停在原提交、未被其他 worktree 占用时才清理新建分支。
    if !matches!(
        rec.state,
        Some(RecordState::Creating | RecordState::Failed | RecordState::Cancelled)
    ) {
        return None;
    }
    let branch = rec.branch.as_deref()?;
    let main = info.main_repo.as_deref()?;
    let Ok(Some(oid)) = git::branch_head(main, branch) else {
        return None;
    };
    if oid != rec.commit {
        warnings.push(format!("新建分支 {branch} 已产生新提交，恢复时保留"));
        return None;
    }
    let used_elsewhere = git::list_worktrees(main).ok().is_some_and(|entries| {
        entries.iter().any(|e| {
            !path_eq(&e.path, &info.path)
                && e.branch
                    .as_deref()
                    .is_some_and(|n| n.eq_ignore_ascii_case(branch))
        })
    });
    if used_elsewhere {
        warnings.push(format!("新建分支 {branch} 已被其他工作树占用，恢复时保留"));
        return None;
    }
    Some(branch.to_owned())
}

/// 预览仓库级 `git worktree prune --dry-run --verbose --expire now` 会影响的工作树，绝不执行清理。
pub fn git_worktree_prune_preview(repo: &Path) -> Result<PruneGitReport> {
    git_worktree_prune(&PruneGitOptions {
        repo: repo.to_path_buf(),
        dry_run: true,
        yes: false,
    })
}

/// 显式授权的仓库级 `git worktree prune` 能力。
/// 必须指定 `dry_run = true` 或 `yes = true`，绝不静默执行。
pub fn git_worktree_prune(opts: &PruneGitOptions) -> Result<PruneGitReport> {
    if !opts.dry_run && !opts.yes {
        return Err(invalid(
            "执行仓库级 git worktree prune 可能影响同仓其他工具或离线路径上的工作树；请先使用 --dry-run 预览，确认后传 --yes 显式执行",
        ));
    }
    let repo_ref = RepoRef::load(&opts.repo)?;
    let managed_records = resolve_scope(&repo_ref.main, true)
        .ok()
        .and_then(|s| {
            s.management.and_then(|m| {
                load_all_raw_records(&m.root, &s.volume, &CancelToken::default()).ok()
            })
        })
        .unwrap_or_default();

    let entries = git::list_worktrees(&repo_ref.main)?;
    let mut candidates = vec![];
    let mut has_external = false;
    for e in entries {
        if !e.prunable {
            continue;
        }
        let managed = managed_records.iter().any(|r| path_eq(&r.path, &e.path));
        if !managed {
            has_external = true;
        }
        candidates.push(PrunableWorktree {
            path: e.path,
            locked: e.locked,
            lock_reason: e.lock_reason,
            prune_reason: e.prune_reason,
            managed_by_yugfs: managed,
        });
    }

    let mut warnings = vec![];
    if has_external {
        warnings.push(
            "预览列表中包含非 YuGFS 登记的外部工作树（可能是其他工具创建或位于离线/未挂载路径的工作树），请务必核对后再执行清理"
                .into(),
        );
    }

    if opts.dry_run {
        let git_output = git::worktree_prune_preview(&repo_ref.main)?;
        return Ok(PruneGitReport {
            repo: repo_ref.main,
            dry_run: true,
            pruned: false,
            candidates,
            git_output,
            warnings,
        });
    }

    let git_output = git::worktree_prune(&repo_ref.main)?;
    Ok(PruneGitReport {
        repo: repo_ref.main,
        dry_run: false,
        pruned: true,
        candidates,
        git_output,
        warnings,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, process::Command, sync::mpsc, thread};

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
        records: PathBuf,
        volume: String,
        project_key: String,
        head: String,
    }

    impl Fixture {
        fn new() -> Self {
            let temp = tempfile::tempdir().unwrap();
            let base = local(temp.path()).unwrap();
            let repo = base.join("repo");
            let root = base.join("mgmt");
            let records = root.join("records");
            fs::create_dir_all(&repo).unwrap();
            fs::create_dir_all(&records).unwrap();
            test_git(&repo, &["init", "-q", "-b", "main"]);
            fs::write(repo.join("README.md"), "hello\n").unwrap();
            test_git(&repo, &["add", "."]);
            test_git(&repo, &["commit", "-qm", "init"]);
            let head = test_git(&repo, &["rev-parse", "HEAD"]);
            let info = RepoRef::load(&repo).unwrap();
            let volume = capabilities(Chain::open(&repo).unwrap().last())
                .unwrap()
                .volume;
            Self {
                _temp: temp,
                repo,
                root,
                records,
                volume,
                project_key: info.key,
                head,
            }
        }

        fn add_worktree(
            &self,
            ws_id: &str,
            ws_name: &str,
            new_branch: Option<&str>,
            state: Option<RecordState>,
        ) -> WorkspaceRecord {
            let project_dir = self.root.join("workspaces").join(&self.project_key);
            fs::create_dir_all(&project_dir).unwrap();
            let dst = project_dir.join(format!("{ws_name}-{ws_id}"));
            let mut args = vec!["worktree", "add"];
            if let Some(b) = new_branch {
                args.extend(["-b", b]);
            } else {
                args.push("--detach");
            }
            args.extend(["--", dst.to_str().unwrap(), &self.head]);
            test_git(&self.repo, &args);
            let dir_id = id(Chain::open(&dst).unwrap().last()).unwrap();
            let rec = WorkspaceRecord {
                version: 1,
                workspace_id: ws_id.into(),
                name: Some(ws_name.into()),
                path: dst,
                id: dir_id,
                project: Some(self.project_key.clone()),
                repo: self.repo.clone(),
                main_repo: Some(self.repo.clone()),
                commit: self.head.clone(),
                branch: new_branch.map(str::to_owned),
                branch_created: new_branch.is_some(),
                requested_mode: Some(Mode::Standard),
                actual_mode: Some(Mode::Standard),
                baseline_id: None,
                state,
                directory_created: true,
                workspace_created: true,
                source_ready: true,
                cache_complete: false,
                created_at_ms: Some(now_ms()),
                updated_at_ms: Some(now_ms()),
                last_error: None,
                managed_cache_paths: vec![],
                managed_cache_ids: BTreeMap::new(),
            };
            let pin = Chain::open(&self.records).unwrap();
            save_record(pin.last(), &rec, false).unwrap();
            rec
        }
    }

    #[test]
    fn record_atomic_replace_and_legacy_m2_compat() {
        let fx = Fixture::new();
        let rec = fx.add_worktree("ws-legacy", "legacy", None, Some(RecordState::Creating));
        let pin = Chain::open(&fx.records).unwrap();

        // 原子覆盖更新为 Ready
        let mut updated = rec.clone();
        updated.state = Some(RecordState::Ready);
        save_record(pin.last(), &updated, true).unwrap();
        let left: Vec<_> = fs::read_dir(&fx.records)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(left, vec!["ws-legacy.json"]);

        // 写入旧版 M2 精简格式记录（无 state / project / mainRepo 字段）
        let project_dir = fx.root.join("workspaces").join(&fx.project_key);
        let old_dir = project_dir.join("old-m2");
        test_git(
            &fx.repo,
            &[
                "worktree",
                "add",
                "--detach",
                "--",
                old_dir.to_str().unwrap(),
                &fx.head,
            ],
        );
        let old_id = id(Chain::open(&old_dir).unwrap().last()).unwrap();
        fs::write(
            fx.records.join("ws-old.json"),
            serde_json::to_vec(&serde_json::json!({
                "path": old_dir,
                "workspaceId": "ws-old",
                "id": old_id,
                "repo": fx.repo,
                "commit": fx.head,
            }))
            .unwrap(),
        )
        .unwrap();

        // 损坏记录不应影响其他正常记录列出
        fs::write(fx.records.join("broken.json"), b"{bad-json").unwrap();

        let listed = list_in_root(&fx.root, &fx.volume, Some(&fx.project_key), None).unwrap();
        assert_eq!(listed.workspaces.len(), 2);
        assert_eq!(listed.errors.len(), 1);
        let old_info = listed
            .workspaces
            .iter()
            .find(|w| w.workspace_id == "ws-old")
            .unwrap();
        assert_eq!(old_info.status, WorkspaceStatus::Ready);
        assert_eq!(old_info.project.as_deref(), Some(fx.project_key.as_str()));
        assert_eq!(old_info.record_state, None);

        // 查询已损坏记录时直接返回记录损坏错误而非误导性的未找到
        let corrupt =
            info_in_root(&fx.root, &fx.volume, Some(&fx.project_key), "broken").unwrap_err();
        assert_eq!(corrupt.code, "PATH_UNSAFE");
    }

    #[test]
    fn lifecycle_list_info_remove_and_junction_safety() {
        let fx = Fixture::new();
        let ws1 = fx.add_worktree("ws-1", "dup", Some("feat/one"), Some(RecordState::Ready));
        let ws2 = fx.add_worktree("ws-2", "dup", Some("feat/two"), Some(RecordState::Ready));

        // 同名目标必须报歧义，不能猜
        let amb = info_in_root(&fx.root, &fx.volume, Some(&fx.project_key), "dup").unwrap_err();
        assert_eq!(amb.code, "AMBIGUOUS_TARGET");
        let missing =
            info_in_root(&fx.root, &fx.volume, Some(&fx.project_key), "nope").unwrap_err();
        assert_eq!(missing.code, "WORKSPACE_NOT_FOUND");

        // 按路径和 ID 都能精准定位
        let by_path = info_in_root(
            &fx.root,
            &fx.volume,
            Some(&fx.project_key),
            ws1.path.to_str().unwrap(),
        )
        .unwrap();
        assert_eq!(by_path.workspace_id, "ws-1");
        assert_eq!(by_path.actual_branch.as_deref(), Some("feat/one"));
        assert_eq!(by_path.dirty, Some(false));

        // 在 ws1 内放一个只读文件和一个指向外部目录的 Junction，确保删除时绝不破坏外部目标
        let external = fx._temp.path().join("external-keep");
        fs::create_dir(&external).unwrap();
        fs::write(external.join("precious.txt"), "do-not-delete").unwrap();
        let ro = ws1.path.join("readonly.txt");
        fs::write(&ro, "ro").unwrap();
        let mut perms = fs::metadata(&ro).unwrap().permissions();
        perms.set_readonly(true);
        fs::set_permissions(&ro, perms).unwrap();
        let junction = ws1.path.join("ext-link");
        let mk = Command::new("cmd")
            .args([
                "/C",
                "mklink",
                "/J",
                junction.to_str().unwrap(),
                external.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert!(mk.status.success(), "mklink /J failed");

        // 脏工作树默认拒绝删除
        let err = remove_in_root(
            &fx.root,
            &fx.volume,
            Some(&fx.project_key),
            &RemoveOptions {
                repo: fx.repo.clone(),
                target: "ws-1".into(),
                all: false,
                force: false,
                delete_branch: false,
                dry_run: false,
                cancel: CancelToken::default(),
            },
        )
        .unwrap_err();
        assert_eq!(err.code, "DIRTY_WORKSPACE");
        assert!(ws1.path.exists());

        // 锁定 worktree 后，dry-run 配合 force 可通过且不修改现场
        test_git(&fx.repo, &["worktree", "lock", ws1.path.to_str().unwrap()]);
        let locked_err = remove_in_root(
            &fx.root,
            &fx.volume,
            Some(&fx.project_key),
            &RemoveOptions {
                repo: fx.repo.clone(),
                target: "ws-1".into(),
                all: false,
                force: false,
                delete_branch: false,
                dry_run: false,
                cancel: CancelToken::default(),
            },
        )
        .unwrap_err();
        assert_eq!(locked_err.code, "WORKSPACE_LOCKED");

        let dry = remove_in_root(
            &fx.root,
            &fx.volume,
            Some(&fx.project_key),
            &RemoveOptions {
                repo: fx.repo.clone(),
                target: "ws-1".into(),
                all: false,
                force: true,
                delete_branch: true,
                dry_run: true,
                cancel: CancelToken::default(),
            },
        )
        .unwrap();
        assert!(dry.dry_run);
        assert_eq!(dry.branch_deleted.as_deref(), Some("feat/one"));
        assert!(ws1.path.exists());

        // 真正删除：ws1 消失、分支删掉、记录删掉、外部 Junction 目标完好、ws2 不受影响
        let removed = remove_in_root(
            &fx.root,
            &fx.volume,
            Some(&fx.project_key),
            &RemoveOptions {
                repo: fx.repo.clone(),
                target: "ws-1".into(),
                all: false,
                force: true,
                delete_branch: true,
                dry_run: false,
                cancel: CancelToken::default(),
            },
        )
        .unwrap();
        assert!(removed.directory_removed);
        assert!(removed.git_unregistered);
        assert!(removed.record_removed);
        assert_eq!(removed.branch_deleted.as_deref(), Some("feat/one"));
        assert!(!ws1.path.exists());
        assert!(!fx.records.join("ws-1.json").exists());
        assert_eq!(
            fs::read_to_string(external.join("precious.txt")).unwrap(),
            "do-not-delete"
        );
        assert!(git::branch_head(&fx.repo, "feat/one").unwrap().is_none());
        assert!(ws2.path.exists());
        assert_eq!(git::list_worktrees(&fx.repo).unwrap().len(), 2);
    }

    #[test]
    fn lifecycle_security_identity_mismatch_and_active_lock() {
        let fx = Fixture::new();
        let replaced = fx.add_worktree("ws-replaced", "rep", None, Some(RecordState::Failed));
        let active_ws = fx.add_worktree("ws-active", "act", None, Some(RecordState::Creating));

        // 把 replaced 目录移除并在同路径新建一个不同身份目录
        test_git(
            &fx.repo,
            &[
                "worktree",
                "remove",
                "--force",
                replaced.path.to_str().unwrap(),
            ],
        );
        fs::create_dir(&replaced.path).unwrap();
        fs::write(replaced.path.join("foreign.txt"), "keep").unwrap();

        let rep_info =
            info_in_root(&fx.root, &fx.volume, Some(&fx.project_key), "ws-replaced").unwrap();
        assert_eq!(rep_info.status, WorkspaceStatus::IdentityMismatch);
        assert!(!rep_info.recoverable);

        // 即使加 --force，也绝不删除身份被替换的目录
        let denied = remove_in_root(
            &fx.root,
            &fx.volume,
            Some(&fx.project_key),
            &RemoveOptions {
                repo: fx.repo.clone(),
                target: "ws-replaced".into(),
                all: false,
                force: true,
                delete_branch: false,
                dry_run: false,
                cancel: CancelToken::default(),
            },
        )
        .unwrap_err();
        assert_eq!(denied.code, "PATH_UNSAFE");
        assert_eq!(
            fs::read_to_string(replaced.path.join("foreign.txt")).unwrap(),
            "keep"
        );

        // 另一个线程持有 ws-active 锁，模拟并发创建中
        let (tx_ready, rx_ready) = mpsc::channel();
        let (tx_stop, rx_stop) = mpsc::channel();
        let holder = thread::spawn(move || {
            let _lock = WorkspaceLock::try_acquire("ws-active").unwrap().unwrap();
            tx_ready.send(()).unwrap();
            rx_stop.recv().unwrap();
        });
        rx_ready.recv().unwrap();

        let act_info =
            info_in_root(&fx.root, &fx.volume, Some(&fx.project_key), "ws-active").unwrap();
        assert_eq!(act_info.status, WorkspaceStatus::InProgress);
        assert!(act_info.active);

        let busy_rm = remove_in_root(
            &fx.root,
            &fx.volume,
            Some(&fx.project_key),
            &RemoveOptions {
                repo: fx.repo.clone(),
                target: "ws-active".into(),
                all: false,
                force: true,
                delete_branch: false,
                dry_run: false,
                cancel: CancelToken::default(),
            },
        )
        .unwrap_err();
        assert_eq!(busy_rm.code, "WORKSPACE_IN_USE");

        // 批量 recover 必须同时跳过活跃和身份不符项，不误删任何目录
        let report = recover_in_root(
            &fx.root,
            &fx.volume,
            Some(&fx.project_key),
            None,
            &RecoverOptions {
                repo: fx.repo.clone(),
                target: None,
                all: false,
                force: false,
                dry_run: false,
                cancel: CancelToken::default(),
            },
        )
        .unwrap();
        assert_eq!(report.recovered, 0);
        assert_eq!(report.skipped, 2);
        assert!(active_ws.path.exists());
        assert!(replaced.path.join("foreign.txt").exists());

        tx_stop.send(()).unwrap();
        holder.join().unwrap();
    }

    #[test]
    fn lifecycle_recover_interrupted_missing_and_branch_protection() {
        let fx = Fixture::new();
        let ready = fx.add_worktree("ws-ready", "ready", None, Some(RecordState::Ready));
        let clean_cancelled = fx.add_worktree(
            "ws-cancel",
            "cancel",
            Some("temp/clean"),
            Some(RecordState::Cancelled),
        );
        let advanced = fx.add_worktree(
            "ws-adv",
            "adv",
            Some("temp/advanced"),
            Some(RecordState::Failed),
        );
        // 让 temp/advanced 产生一个新提交，验证 recover 不会删掉有新提交的分支
        fs::write(advanced.path.join("new.txt"), "work").unwrap();
        test_git(&advanced.path, &["add", "new.txt"]);
        test_git(&advanced.path, &["commit", "-qm", "progress"]);

        let dirty_crashed = fx.add_worktree("ws-dirty", "dirty", None, Some(RecordState::Creating));
        fs::write(dirty_crashed.path.join("untracked.txt"), "wip").unwrap();

        let missing = fx.add_worktree("ws-missing", "gone", None, Some(RecordState::Ready));
        fs::remove_dir_all(&missing.path).unwrap();

        // Removing 状态中断（原本已就绪后在移除中途崩溃）：recover 应收尾清理，但不应误删关联分支
        let removing = fx.add_worktree(
            "ws-removing",
            "rm-crash",
            Some("keep/removing-branch"),
            Some(RecordState::Removing),
        );

        // dry-run 预览不改变现场
        let plan = recover_in_root(
            &fx.root,
            &fx.volume,
            Some(&fx.project_key),
            None,
            &RecoverOptions {
                repo: fx.repo.clone(),
                target: None,
                all: false,
                force: false,
                dry_run: true,
                cancel: CancelToken::default(),
            },
        )
        .unwrap();
        assert_eq!(plan.recovered, 4);
        assert_eq!(plan.skipped, 1); // dirty_crashed
        assert!(clean_cancelled.path.exists());

        // 正式 recover（不带 --force）
        let run = recover_in_root(
            &fx.root,
            &fx.volume,
            Some(&fx.project_key),
            None,
            &RecoverOptions {
                repo: fx.repo.clone(),
                target: None,
                all: false,
                force: false,
                dry_run: false,
                cancel: CancelToken::default(),
            },
        )
        .unwrap();
        assert_eq!(run.recovered, 4);
        assert_eq!(run.skipped, 1);
        assert_eq!(run.failed, 0);

        // Ready 完好无损
        assert!(ready.path.exists());
        assert!(fx.records.join("ws-ready.json").exists());

        // Cancelled（空壳新建分支）连目录、记录、分支一起清理
        assert!(!clean_cancelled.path.exists());
        assert!(!fx.records.join("ws-cancel.json").exists());
        assert!(git::branch_head(&fx.repo, "temp/clean").unwrap().is_none());

        // Failed（有新提交的分支）目录与记录清理，但分支保留！
        assert!(!advanced.path.exists());
        assert!(!fx.records.join("ws-adv.json").exists());
        assert!(
            git::branch_head(&fx.repo, "temp/advanced")
                .unwrap()
                .is_some()
        );

        // Removing 中断收尾后目录与记录已清理，分支必须保留
        assert!(!removing.path.exists());
        assert!(!fx.records.join("ws-removing.json").exists());
        assert!(
            git::branch_head(&fx.repo, "keep/removing-branch")
                .unwrap()
                .is_some()
        );

        // Missing 记录与失效 Git 登记已清理
        assert!(!fx.records.join("ws-missing.json").exists());

        // 脏崩溃工作空间在无 --force 时被保护跳过，加 --force 后清理
        assert!(dirty_crashed.path.exists());
        let forced = recover_in_root(
            &fx.root,
            &fx.volume,
            Some(&fx.project_key),
            None,
            &RecoverOptions {
                repo: fx.repo.clone(),
                target: Some("ws-dirty".into()),
                all: false,
                force: true,
                dry_run: false,
                cancel: CancelToken::default(),
            },
        )
        .unwrap();
        assert_eq!(forced.recovered, 1);
        assert!(!dirty_crashed.path.exists());
        assert!(!fx.records.join("ws-dirty.json").exists());
    }

    #[test]
    fn deletion_isolation_nested_workspaces_blocked_even_with_force() {
        let fx = Fixture::new();
        let outer = fx.add_worktree("ws-outer", "outer", None, Some(RecordState::Ready));
        let sentinel = fx._temp.path().join("sentinel.txt");
        fs::write(&sentinel, "intact").unwrap();

        // 在外层工作空间内部嵌套登记另一个跨项目工作空间记录
        let inner_dir = outer.path.join("nested").join("ws-inner");
        fs::create_dir_all(&inner_dir).unwrap();
        fs::write(inner_dir.join("inner.txt"), "precious-inner").unwrap();
        let inner_id = id(Chain::open(&inner_dir).unwrap().last()).unwrap();
        let inner_rec = WorkspaceRecord {
            version: 1,
            workspace_id: "ws-inner".into(),
            name: Some("inner".into()),
            path: inner_dir.clone(),
            id: inner_id,
            project: Some("other-project-key".into()),
            repo: fx.repo.clone(),
            main_repo: Some(fx.repo.clone()),
            commit: fx.head.clone(),
            branch: None,
            branch_created: false,
            requested_mode: Some(Mode::Standard),
            actual_mode: Some(Mode::Standard),
            baseline_id: None,
            state: Some(RecordState::Ready),
            directory_created: true,
            workspace_created: false,
            source_ready: false,
            cache_complete: false,
            created_at_ms: Some(now_ms()),
            updated_at_ms: Some(now_ms()),
            last_error: None,
            managed_cache_paths: vec![],
            managed_cache_ids: BTreeMap::new(),
        };
        let rec_pin = Chain::open(&fx.records).unwrap();
        save_record(rec_pin.last(), &inner_rec, false).unwrap();

        // 即使仅按项目 A 过滤（不传 --all）且带上 --force，删除外层工作空间仍须硬阻断
        for (force, dry_run) in [(false, false), (true, false), (true, true)] {
            let err = remove_in_root(
                &fx.root,
                &fx.volume,
                Some(&fx.project_key),
                &RemoveOptions {
                    repo: fx.repo.clone(),
                    target: "ws-outer".into(),
                    all: false,
                    force,
                    delete_branch: false,
                    dry_run,
                    cancel: CancelToken::default(),
                },
            )
            .unwrap_err();
            assert_eq!(err.code, "PATH_UNSAFE");
        }

        // 反向删除被嵌套的内层工作空间同样必须阻断
        let inner_err = remove_in_root(
            &fx.root,
            &fx.volume,
            None,
            &RemoveOptions {
                repo: fx.repo.clone(),
                target: "ws-inner".into(),
                all: true,
                force: true,
                delete_branch: false,
                dry_run: false,
                cancel: CancelToken::default(),
            },
        )
        .unwrap_err();
        assert_eq!(inner_err.code, "PATH_UNSAFE");

        // 即使外层状态变为 Failed，recover（定向或批量，即便加 --force）也不得绕过
        let mut failed_outer = outer.clone();
        failed_outer.state = Some(RecordState::Failed);
        save_record(rec_pin.last(), &failed_outer, true).unwrap();

        let rec_err = recover_in_root(
            &fx.root,
            &fx.volume,
            Some(&fx.project_key),
            None,
            &RecoverOptions {
                repo: fx.repo.clone(),
                target: Some("ws-outer".into()),
                all: false,
                force: true,
                dry_run: false,
                cancel: CancelToken::default(),
            },
        )
        .unwrap_err();
        assert_eq!(rec_err.code, "PATH_UNSAFE");

        let batch = recover_in_root(
            &fx.root,
            &fx.volume,
            Some(&fx.project_key),
            None,
            &RecoverOptions {
                repo: fx.repo.clone(),
                target: None,
                all: false,
                force: true,
                dry_run: false,
                cancel: CancelToken::default(),
            },
        )
        .unwrap();
        assert_eq!(batch.recovered, 0);
        assert_eq!(batch.skipped, 1);

        // 内外目录与外部哨兵完好无损
        assert!(outer.path.exists());
        assert_eq!(
            fs::read_to_string(inner_dir.join("inner.txt")).unwrap(),
            "precious-inner"
        );
        assert_eq!(fs::read_to_string(&sentinel).unwrap(), "intact");
    }

    #[test]
    fn deletion_isolation_swapped_paths_and_rebuilt_identity_mismatch() {
        let fx = Fixture::new();
        let ws_a = fx.add_worktree("ws-a", "a", None, Some(RecordState::Failed));
        let ws_b = fx.add_worktree("ws-b", "b", None, Some(RecordState::Failed));
        let ws_rebuilt = fx.add_worktree("ws-rebuilt", "rebuilt", None, Some(RecordState::Ready));
        fs::write(ws_a.path.join("marker.txt"), "from-a").unwrap();
        fs::write(ws_b.path.join("marker.txt"), "from-b").unwrap();

        // 交换 ws_a 与 ws_b 目录位置
        let tmp_swap = fx.root.join("swap-tmp");
        fs::rename(&ws_a.path, &tmp_swap).unwrap();
        fs::rename(&ws_b.path, &ws_a.path).unwrap();
        fs::rename(&tmp_swap, &ws_b.path).unwrap();

        // 同名重建 ws_rebuilt
        test_git(
            &fx.repo,
            &[
                "worktree",
                "remove",
                "--force",
                ws_rebuilt.path.to_str().unwrap(),
            ],
        );
        fs::create_dir(&ws_rebuilt.path).unwrap();
        fs::write(ws_rebuilt.path.join("rebuilt.txt"), "new-owner").unwrap();

        for target in ["ws-a", "ws-b", "ws-rebuilt"] {
            let info = info_in_root(&fx.root, &fx.volume, Some(&fx.project_key), target).unwrap();
            assert_eq!(info.status, WorkspaceStatus::IdentityMismatch);

            let rm_err = remove_in_root(
                &fx.root,
                &fx.volume,
                Some(&fx.project_key),
                &RemoveOptions {
                    repo: fx.repo.clone(),
                    target: target.into(),
                    all: false,
                    force: true,
                    delete_branch: false,
                    dry_run: false,
                    cancel: CancelToken::default(),
                },
            )
            .unwrap_err();
            assert_eq!(rm_err.code, "PATH_UNSAFE");

            let rec_err = recover_in_root(
                &fx.root,
                &fx.volume,
                Some(&fx.project_key),
                None,
                &RecoverOptions {
                    repo: fx.repo.clone(),
                    target: Some(target.into()),
                    all: false,
                    force: true,
                    dry_run: false,
                    cancel: CancelToken::default(),
                },
            )
            .unwrap_err();
            assert_eq!(rec_err.code, "PATH_UNSAFE");
        }

        // 批量 recover 全部保守跳过
        let report = recover_in_root(
            &fx.root,
            &fx.volume,
            Some(&fx.project_key),
            None,
            &RecoverOptions {
                repo: fx.repo.clone(),
                target: None,
                all: false,
                force: true,
                dry_run: false,
                cancel: CancelToken::default(),
            },
        )
        .unwrap();
        assert_eq!(report.recovered, 0);
        assert_eq!(report.skipped, 3);
        assert_eq!(
            fs::read_to_string(ws_a.path.join("marker.txt")).unwrap(),
            "from-b"
        );
        assert_eq!(
            fs::read_to_string(ws_b.path.join("marker.txt")).unwrap(),
            "from-a"
        );
        assert_eq!(
            fs::read_to_string(ws_rebuilt.path.join("rebuilt.txt")).unwrap(),
            "new-owner"
        );
    }

    #[test]
    fn deletion_isolation_nested_subdir_junction_does_not_escape() {
        let fx = Fixture::new();
        let target = fx.add_worktree("ws-junc", "junc", None, Some(RecordState::Ready));
        let neighbor = fx.add_worktree("ws-nbr", "nbr", None, Some(RecordState::Ready));
        fs::write(neighbor.path.join("nbr.txt"), "keep-neighbor").unwrap();

        let ext_sentinel = fx._temp.path().join("ext-sentinel");
        fs::create_dir_all(&ext_sentinel).unwrap();
        fs::write(ext_sentinel.join("secret.txt"), "keep-external").unwrap();

        let nested_sub = target.path.join("deep").join("sub");
        fs::create_dir_all(&nested_sub).unwrap();
        for (link_name, dst) in [
            ("link-ext", &ext_sentinel),
            ("link-nbr", &neighbor.path),
            ("link-repo", &fx.repo),
        ] {
            let link = nested_sub.join(link_name);
            let mk = Command::new("cmd")
                .args([
                    "/C",
                    "mklink",
                    "/J",
                    link.to_str().unwrap(),
                    dst.to_str().unwrap(),
                ])
                .output()
                .unwrap();
            assert!(mk.status.success(), "mklink /J {link_name} failed");
        }

        let res = remove_in_root(
            &fx.root,
            &fx.volume,
            Some(&fx.project_key),
            &RemoveOptions {
                repo: fx.repo.clone(),
                target: "ws-junc".into(),
                all: false,
                force: true,
                delete_branch: false,
                dry_run: false,
                cancel: CancelToken::default(),
            },
        )
        .unwrap();
        assert!(res.directory_removed);
        assert!(res.record_removed);
        assert!(!target.path.exists());
        assert_eq!(
            fs::read_to_string(ext_sentinel.join("secret.txt")).unwrap(),
            "keep-external"
        );
        assert_eq!(
            fs::read_to_string(neighbor.path.join("nbr.txt")).unwrap(),
            "keep-neighbor"
        );
        assert_eq!(
            fs::read_to_string(fx.repo.join("README.md")).unwrap(),
            "hello\n"
        );
    }

    #[test]
    fn deletion_isolation_git_remove_failure_preserves_siblings_and_sentinels() {
        use std::os::windows::fs::OpenOptionsExt;

        let fx = Fixture::new();
        let failing = fx.add_worktree("ws-gitfail", "gitfail", None, Some(RecordState::Ready));
        let sibling = fx.add_worktree("ws-sibling", "sibling", None, Some(RecordState::Ready));
        fs::write(sibling.path.join("sibling.txt"), "sibling-intact").unwrap();

        let project_dir = fx.root.join("workspaces").join(&fx.project_key);
        let unregistered = project_dir.join("unregistered-dir");
        fs::create_dir_all(&unregistered).unwrap();
        fs::write(unregistered.join("keep.txt"), "user-data").unwrap();

        // 定位该 worktree 在主仓 .git/worktrees 中的元数据目录，并以禁止删除的共享模式持有其 HEAD 文件句柄，
        // 使 git worktree remove 确定失败，验证不会扩大删除范围。
        let git_file = fs::read_to_string(failing.path.join(".git")).unwrap();
        let gitdir = git_file
            .trim()
            .strip_prefix("gitdir:")
            .unwrap()
            .trim()
            .to_owned();
        let head_lock = fs::OpenOptions::new()
            .read(true)
            .share_mode(1) // 仅 FILE_SHARE_READ，禁止删除，触发 git worktree remove 失败
            .open(Path::new(&gitdir).join("HEAD"))
            .unwrap();

        let res = remove_in_root(
            &fx.root,
            &fx.volume,
            Some(&fx.project_key),
            &RemoveOptions {
                repo: fx.repo.clone(),
                target: "ws-gitfail".into(),
                all: false,
                force: true,
                delete_branch: false,
                dry_run: false,
                cancel: CancelToken::default(),
            },
        )
        .unwrap();
        drop(head_lock);

        assert!(res.directory_removed);
        assert!(res.record_removed);
        assert!(
            res.warnings
                .iter()
                .any(|w| w.contains("Git 精确注销工作树失败"))
        );
        assert!(!failing.path.exists());
        // 其他工作空间、未登记目录与主仓完好无损
        assert_eq!(
            fs::read_to_string(sibling.path.join("sibling.txt")).unwrap(),
            "sibling-intact"
        );
        assert_eq!(
            fs::read_to_string(unregistered.join("keep.txt")).unwrap(),
            "user-data"
        );
        assert_eq!(
            fs::read_to_string(fx.repo.join("README.md")).unwrap(),
            "hello\n"
        );
        assert!(
            git::list_worktrees(&fx.repo)
                .unwrap()
                .iter()
                .any(|w| path_eq(&w.path, &sibling.path))
        );
    }

    #[test]
    fn recover_cleans_orphan_yugfs_temp_when_idle_and_skips_when_active() {
        let fx = Fixture::new();
        let ready = fx.add_worktree("ws-ready-1", "ready", None, Some(RecordState::Ready));
        let project_dir = fx.root.join("workspaces").join(&fx.project_key);

        // 准备未知用户目录、同前缀用户目录（.yugfs-backup）、合法操作 ID 格式的孤立临时目录与临时文件
        let unknown_dir = project_dir.join("user-owned-dir");
        fs::create_dir_all(&unknown_dir).unwrap();
        fs::write(unknown_dir.join("notes.txt"), "do-not-touch").unwrap();

        let same_prefix_user = project_dir.join(".yugfs-backup");
        fs::create_dir_all(&same_prefix_user).unwrap();
        fs::write(same_prefix_user.join("backup.txt"), "keep-backup").unwrap();

        let ext_sentinel = fx._temp.path().join("orphan-sentinel");
        fs::create_dir_all(&ext_sentinel).unwrap();
        fs::write(ext_sentinel.join("keep.txt"), "safe").unwrap();

        let orphan_dir = project_dir.join(".yugfs-1a2b-18f43a2edfa0ccc4-1");
        fs::create_dir_all(orphan_dir.join("sub")).unwrap();
        fs::write(orphan_dir.join("sub/part.bin"), b"partial").unwrap();
        let orphan_link = orphan_dir.join("ext-link");
        let mk = Command::new("cmd")
            .args([
                "/C",
                "mklink",
                "/J",
                orphan_link.to_str().unwrap(),
                ext_sentinel.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert!(mk.status.success());

        let orphan_file = project_dir.join(".yugfs-1a2b-18f43a2edfa0ccc4-2");
        fs::write(&orphan_file, b"tmp").unwrap();

        // 存在损坏记录时必须暂停孤立临时残留清理，避免保护名单缺失导致误删。
        let corrupt_rec = fx.root.join("records").join("corrupt.json");
        fs::write(&corrupt_rec, b"{corrupt").unwrap();
        let blocked_by_corrupt = recover_in_root(
            &fx.root,
            &fx.volume,
            Some(&fx.project_key),
            None,
            &RecoverOptions {
                repo: fx.repo.clone(),
                target: None,
                all: false,
                force: false,
                dry_run: false,
                cancel: CancelToken::default(),
            },
        )
        .unwrap();
        assert!(!blocked_by_corrupt.errors.is_empty());
        assert!(orphan_dir.exists() && orphan_file.exists());
        assert!(same_prefix_user.join("backup.txt").exists());
        fs::remove_file(&corrupt_rec).unwrap();

        // 活跃锁存在时，跳过孤立临时残留清理
        let (tx_ready, rx_ready) = mpsc::channel();
        let (tx_stop, rx_stop) = mpsc::channel();
        let holder = thread::spawn(move || {
            let _lock = WorkspaceLock::try_acquire("ws-ready-1").unwrap().unwrap();
            tx_ready.send(()).unwrap();
            rx_stop.recv().unwrap();
        });
        rx_ready.recv().unwrap();

        let busy_report = recover_in_root(
            &fx.root,
            &fx.volume,
            Some(&fx.project_key),
            None,
            &RecoverOptions {
                repo: fx.repo.clone(),
                target: None,
                all: false,
                force: false,
                dry_run: false,
                cancel: CancelToken::default(),
            },
        )
        .unwrap();
        assert_eq!(busy_report.recovered, 0);
        assert!(
            busy_report
                .warnings
                .iter()
                .any(|w| w.contains("孤立临时残留"))
        );
        assert!(orphan_dir.exists() && orphan_file.exists());

        tx_stop.send(()).unwrap();
        holder.join().unwrap();

        // dry-run 预览报告 2 项可清理残留，不修改磁盘
        let dry = recover_in_root(
            &fx.root,
            &fx.volume,
            Some(&fx.project_key),
            None,
            &RecoverOptions {
                repo: fx.repo.clone(),
                target: None,
                all: false,
                force: false,
                dry_run: true,
                cancel: CancelToken::default(),
            },
        )
        .unwrap();
        assert_eq!(dry.recovered, 2);
        assert!(dry.items.iter().all(|i| i.action == "plan"));
        assert!(orphan_dir.exists() && orphan_file.exists());

        // 正式 recover 安全清理 .yugfs-*，保留 Ready 工作空间、未知目录与外部哨兵
        let run = recover_in_root(
            &fx.root,
            &fx.volume,
            Some(&fx.project_key),
            None,
            &RecoverOptions {
                repo: fx.repo.clone(),
                target: None,
                all: false,
                force: false,
                dry_run: false,
                cancel: CancelToken::default(),
            },
        )
        .unwrap();
        assert_eq!(run.recovered, 2);
        assert_eq!(run.failed, 0);
        assert!(!orphan_dir.exists());
        assert!(!orphan_file.exists());
        assert!(ready.path.exists());
        assert_eq!(
            fs::read_to_string(unknown_dir.join("notes.txt")).unwrap(),
            "do-not-touch"
        );
        assert_eq!(
            fs::read_to_string(same_prefix_user.join("backup.txt")).unwrap(),
            "keep-backup"
        );
        assert_eq!(
            fs::read_to_string(ext_sentinel.join("keep.txt")).unwrap(),
            "safe"
        );
    }

    #[test]
    fn activity_locks_probe_cargo_lock_release_and_cancel() {
        let temp = tempfile::tempdir().unwrap();
        let src = local(temp.path()).unwrap();
        let target_dir = src.join("target");
        let custom_dir = src.join("custom-cache");
        fs::create_dir_all(&target_dir).unwrap();
        fs::create_dir_all(&custom_dir).unwrap();

        let cancel = CancelToken::default();

        // 未知标识直接拒绝
        let bad = check_activity_locks(&src, &[], &["unknown_lock".into()], &cancel).unwrap_err();
        assert_eq!(bad.code, "INVALID_ARGUMENT");

        // 仅 managed_writer 放行
        check_activity_locks(&src, &[], &["managed_writer".into()], &cancel).unwrap();

        // 无 .cargo-lock 文件时放行
        let acts = vec!["managed_writer".into(), "cargo_profile_lock".into()];
        check_activity_locks(&src, &["custom-cache".into()], &acts, &cancel).unwrap();

        // 存在残余未锁定的 .cargo-lock 文件时立刻放行
        fs::write(target_dir.join(".cargo-lock"), b"").unwrap();
        check_activity_locks(&src, &[], &acts, &cancel).unwrap();

        // 真实 Cargo profile 子目录（target/debug/.cargo-lock）持锁也必须拦截
        let debug_dir = target_dir.join("debug");
        fs::create_dir_all(&debug_dir).unwrap();
        fs::write(debug_dir.join(".cargo-lock"), b"").unwrap();
        {
            let dir_chain = Chain::open(&debug_dir).unwrap();
            let lock_handle = open_lock_file(dir_chain.last(), ".cargo-lock", true).unwrap();
            assert!(try_lock_file(&lock_handle, true).unwrap());
            let err = check_activity_locks(&src, &[], &acts, &cancel).unwrap_err();
            assert_eq!(err.code, "FILE_IN_USE");
        }
        check_activity_locks(&src, &[], &acts, &cancel).unwrap();

        // 1) 独立句柄持有 target/.cargo-lock 排他锁 -> 超时返回 FILE_IN_USE
        let target_pin = Chain::open(&target_dir).unwrap();
        let held_excl = open_lock_file(target_pin.last(), ".cargo-lock", true).unwrap();
        assert!(try_lock_file(&held_excl, true).unwrap());
        let err = check_activity_locks(&src, &[], &acts, &cancel).unwrap_err();
        assert_eq!(err.code, "FILE_IN_USE");
        assert_eq!(err.stage, "preflight");
        assert!(
            err.path
                .as_deref()
                .is_some_and(|p| p.ends_with(".cargo-lock"))
        );

        // 2) 持有锁期间触发取消信号，必须提前中止等待返回 CANCELLED
        let cancel_tok = CancelToken::default();
        let trigger = cancel_tok.clone();
        let t = thread::spawn(move || {
            thread::sleep(Duration::from_millis(120));
            trigger.cancel();
        });
        let started = Instant::now();
        let cancelled = check_activity_locks(&src, &[], &acts, &cancel_tok).unwrap_err();
        t.join().unwrap();
        assert_eq!(cancelled.code, "CANCELLED");
        assert!(started.elapsed() < Duration::from_millis(800));

        // 3) 释放排他锁后立即放行
        drop(held_excl);
        check_activity_locks(&src, &[], &acts, &cancel).unwrap();

        // 4) 自定义缓存目录持有共享锁 -> 返回 FILE_IN_USE；等待期间释放则放行
        let custom_pin = Chain::open(&custom_dir).unwrap();
        let held_shared = open_lock_file(custom_pin.last(), ".cargo-lock", true).unwrap();
        assert!(try_lock_file(&held_shared, false).unwrap());
        let shared_err =
            check_activity_locks(&src, &["custom-cache".into()], &acts, &cancel).unwrap_err();
        assert_eq!(shared_err.code, "FILE_IN_USE");

        let releaser = thread::spawn(move || {
            thread::sleep(Duration::from_millis(180));
            drop(held_shared);
        });
        check_activity_locks(&src, &["custom-cache".into()], &acts, &cancel).unwrap();
        releaser.join().unwrap();
    }

    fn uid(prefix: &str) -> String {
        format!("{prefix}-{}", operation_id())
    }

    #[test]
    fn safe_remove_clean_modified_untracked_and_unknown_ignored_protection() {
        let fx = Fixture::new();
        // 配置 .gitignore：含受管缓存 target/ 以及用户忽略文件 .env、.env.local、private-data/
        fs::write(
            fx.repo.join(".gitignore"),
            "target/\n.env\n.env.local\nprivate-data/\n",
        )
        .unwrap();
        test_git(&fx.repo, &["add", ".gitignore"]);
        test_git(&fx.repo, &["commit", "-qm", "add gitignore"]);
        let head = test_git(&fx.repo, &["rev-parse", "HEAD"]);
        let mut fx = fx;
        fx.head = head;

        let sibling = fx.add_worktree(
            &uid("sib"),
            "sib",
            Some("keep/sib"),
            Some(RecordState::Ready),
        );
        fs::write(sibling.path.join("sib.txt"), "sibling-intact").unwrap();

        // 1) 干净工作空间（分支上）正常非 force 删除
        let clean_id = uid("clean");
        let clean = fx.add_worktree(
            &clean_id,
            "clean",
            Some("feat/clean"),
            Some(RecordState::Ready),
        );
        let clean_info =
            info_in_root(&fx.root, &fx.volume, Some(&fx.project_key), &clean_id).unwrap();
        assert_eq!(clean_info.usage_state, UsageState::Idle);
        assert_eq!(clean_info.head_preservation, HeadPreservation::OnBranch);
        assert_eq!(clean_info.dirty, Some(false));
        assert_eq!(clean_info.unknown_ignored_count, 0);

        let rm_clean = remove_in_root(
            &fx.root,
            &fx.volume,
            Some(&fx.project_key),
            &RemoveOptions {
                repo: fx.repo.clone(),
                target: clean_id.clone(),
                all: false,
                force: false,
                delete_branch: false,
                dry_run: false,
                cancel: CancelToken::default(),
            },
        )
        .unwrap();
        assert!(rm_clean.directory_removed);
        assert!(rm_clean.git_unregistered);
        assert!(rm_clean.record_removed);
        assert!(!clean.path.exists());
        assert!(
            !git::list_worktrees(&fx.repo)
                .unwrap()
                .iter()
                .any(|w| path_eq(&w.path, &clean.path))
        );

        // 2) 含已跟踪未提交修改默认拒绝删除
        let mod_id = uid("mod");
        let mod_ws = fx.add_worktree(&mod_id, "mod", Some("feat/mod"), Some(RecordState::Ready));
        fs::write(mod_ws.path.join("README.md"), "modified-by-user\n").unwrap();
        let mod_info = info_in_root(&fx.root, &fx.volume, Some(&fx.project_key), &mod_id).unwrap();
        assert_eq!(mod_info.dirty, Some(true));
        assert_eq!(mod_info.tracked_modified_count, 1);
        let mod_err = remove_in_root(
            &fx.root,
            &fx.volume,
            Some(&fx.project_key),
            &RemoveOptions {
                repo: fx.repo.clone(),
                target: mod_id.clone(),
                all: false,
                force: false,
                delete_branch: false,
                dry_run: false,
                cancel: CancelToken::default(),
            },
        )
        .unwrap_err();
        assert_eq!(mod_err.code, "DIRTY_WORKSPACE");
        assert_eq!(
            fs::read_to_string(mod_ws.path.join("README.md")).unwrap(),
            "modified-by-user\n"
        );

        // 3) 含未跟踪文件（含类似前缀的用户目录 .yugfs-backup）默认拒绝删除
        let unt_id = uid("unt");
        let unt_ws = fx.add_worktree(&unt_id, "unt", Some("feat/unt"), Some(RecordState::Ready));
        fs::write(unt_ws.path.join("draft.txt"), "user-draft").unwrap();
        fs::create_dir_all(unt_ws.path.join(".yugfs-backup")).unwrap();
        fs::write(unt_ws.path.join(".yugfs-backup/notes.txt"), "keep").unwrap();
        let unt_info = info_in_root(&fx.root, &fx.volume, Some(&fx.project_key), &unt_id).unwrap();
        assert_eq!(unt_info.dirty, Some(true));
        assert_eq!(unt_info.untracked_count, 2);
        let unt_err = remove_in_root(
            &fx.root,
            &fx.volume,
            Some(&fx.project_key),
            &RemoveOptions {
                repo: fx.repo.clone(),
                target: unt_id.clone(),
                all: false,
                force: false,
                delete_branch: false,
                dry_run: false,
                cancel: CancelToken::default(),
            },
        )
        .unwrap_err();
        assert_eq!(unt_err.code, "DIRTY_WORKSPACE");
        assert_eq!(
            fs::read_to_string(unt_ws.path.join("draft.txt")).unwrap(),
            "user-draft"
        );
        assert_eq!(
            fs::read_to_string(unt_ws.path.join(".yugfs-backup/notes.txt")).unwrap(),
            "keep"
        );

        // 4) 未知 ignored 文件（.env / private-data/）拒绝删除；已登记受管缓存 target/ 与引擎临时对象可安全清理
        let ign_id = uid("ign");
        let mut ign_ws =
            fx.add_worktree(&ign_id, "ign", Some("feat/ign"), Some(RecordState::Ready));
        let target_dir = ign_ws.path.join("target");
        fs::create_dir_all(target_dir.join("debug")).unwrap();
        fs::write(target_dir.join("debug/cache.bin"), b"build-cache").unwrap();
        let target_id = id(Chain::open(&target_dir).unwrap().last()).unwrap();
        ign_ws.managed_cache_paths = vec!["target".into()];
        ign_ws.managed_cache_ids.insert("target".into(), target_id);
        let rec_pin = Chain::open(&fx.records).unwrap();
        save_record(rec_pin.last(), &ign_ws, true).unwrap();

        fs::write(ign_ws.path.join(".env"), "API_KEY=secret\n").unwrap();
        fs::create_dir_all(ign_ws.path.join("private-data")).unwrap();
        fs::write(ign_ws.path.join("private-data/local.json"), "{}").unwrap();

        let ign_info = info_in_root(&fx.root, &fx.volume, Some(&fx.project_key), &ign_id).unwrap();
        assert_eq!(ign_info.dirty, Some(false));
        assert_eq!(ign_info.unknown_ignored_count, 2);
        assert!(ign_info.unknown_ignored_sample.iter().any(|s| s == ".env"));

        let ign_err = remove_in_root(
            &fx.root,
            &fx.volume,
            Some(&fx.project_key),
            &RemoveOptions {
                repo: fx.repo.clone(),
                target: ign_id.clone(),
                all: false,
                force: false,
                delete_branch: false,
                dry_run: false,
                cancel: CancelToken::default(),
            },
        )
        .unwrap_err();
        assert_eq!(ign_err.code, "UNKNOWN_IGNORED_FILES");
        assert!(ign_err.message.contains(".env"));
        assert!(ign_err.message.contains("--force"));
        // 拒绝后，未知忽略文件与受管缓存均完好保留
        assert_eq!(
            fs::read_to_string(ign_ws.path.join(".env")).unwrap(),
            "API_KEY=secret\n"
        );
        assert!(target_dir.join("debug/cache.bin").exists());

        // 4b) 已登记受管缓存内放入敏感文件 target/.env 时同样必须拒绝自动清理
        fs::remove_file(ign_ws.path.join(".env")).unwrap();
        fs::remove_dir_all(ign_ws.path.join("private-data")).unwrap();
        fs::write(target_dir.join(".env"), "SECRET_IN_TARGET=1").unwrap();
        let sens_err = remove_in_root(
            &fx.root,
            &fx.volume,
            Some(&fx.project_key),
            &RemoveOptions {
                repo: fx.repo.clone(),
                target: ign_id.clone(),
                all: false,
                force: false,
                delete_branch: false,
                dry_run: false,
                cancel: CancelToken::default(),
            },
        )
        .unwrap_err();
        assert_eq!(sens_err.code, "UNKNOWN_IGNORED_FILES");
        assert!(target_dir.join(".env").exists());
        fs::remove_file(target_dir.join(".env")).unwrap();

        // 4c) 移走敏感文件，保留已登记受管缓存 target/ 和引擎临时对象 .yugfs-* -> 非 force 删除安全清理并成功
        let engine_tmp = ign_ws.path.join(".yugfs-1a2b-18f43a2edfa0ccc4-1");
        fs::create_dir_all(&engine_tmp).unwrap();
        fs::write(engine_tmp.join("part.tmp"), b"tmp").unwrap();

        let ok_rm = remove_in_root(
            &fx.root,
            &fx.volume,
            Some(&fx.project_key),
            &RemoveOptions {
                repo: fx.repo.clone(),
                target: ign_id.clone(),
                all: false,
                force: false,
                delete_branch: false,
                dry_run: false,
                cancel: CancelToken::default(),
            },
        )
        .unwrap();
        assert!(ok_rm.directory_removed);
        assert!(ok_rm.git_unregistered);
        assert!(!ign_ws.path.exists());

        // 4d) 未登记为受管缓存的 target/（标准模式创建后手工产生）一律按未知忽略文件保护
        let unreg_cache_id = uid("unreg-cache");
        let unreg_cache = fx.add_worktree(
            &unreg_cache_id,
            "unregc",
            Some("feat/unregc"),
            Some(RecordState::Ready),
        );
        fs::create_dir_all(unreg_cache.path.join("target")).unwrap();
        fs::write(unreg_cache.path.join("target/manual.dat"), b"user-data").unwrap();
        let unreg_cache_err = remove_in_root(
            &fx.root,
            &fx.volume,
            Some(&fx.project_key),
            &RemoveOptions {
                repo: fx.repo.clone(),
                target: unreg_cache_id,
                all: false,
                force: false,
                delete_branch: false,
                dry_run: false,
                cancel: CancelToken::default(),
            },
        )
        .unwrap_err();
        assert_eq!(unreg_cache_err.code, "UNKNOWN_IGNORED_FILES");
        assert!(unreg_cache.path.join("target/manual.dat").exists());

        // 验证主仓与其他工作空间完好
        assert_eq!(
            fs::read_to_string(fx.repo.join("README.md")).unwrap(),
            "hello\n"
        );
        assert_eq!(
            fs::read_to_string(sibling.path.join("sib.txt")).unwrap(),
            "sibling-intact"
        );
    }

    #[test]
    fn detached_head_unsaved_blocked_and_saved_by_branch_tag_or_remote_allowed() {
        let fx = Fixture::new();

        // 1) 未被任何持久引用保存的 detached HEAD 提交 -> 默认拒绝，错误信息给建分支建议，--force 允许放弃
        let unsaved_id = uid("det-unsaved");
        let unsaved = fx.add_worktree(&unsaved_id, "det-unsaved", None, Some(RecordState::Ready));
        fs::write(unsaved.path.join("work.txt"), "new-commit\n").unwrap();
        test_git(&unsaved.path, &["add", "work.txt"]);
        test_git(&unsaved.path, &["commit", "-qm", "unsaved detached commit"]);
        let unsaved_oid = test_git(&unsaved.path, &["rev-parse", "HEAD"]);

        let info = info_in_root(&fx.root, &fx.volume, Some(&fx.project_key), &unsaved_id).unwrap();
        assert!(info.detached_head);
        assert_eq!(info.detached_commit_saved, Some(false));
        assert_eq!(info.head_preservation, HeadPreservation::UnsavedDetached);
        assert_eq!(info.actual_head.as_deref(), Some(unsaved_oid.as_str()));

        let err = remove_in_root(
            &fx.root,
            &fx.volume,
            Some(&fx.project_key),
            &RemoveOptions {
                repo: fx.repo.clone(),
                target: unsaved_id.clone(),
                all: false,
                force: false,
                delete_branch: false,
                dry_run: false,
                cancel: CancelToken::default(),
            },
        )
        .unwrap_err();
        assert_eq!(err.code, "UNSAVED_COMMITS");
        assert!(err.message.contains("switch -c"));
        assert!(err.message.contains("git branch"));
        assert!(unsaved.path.exists());

        // 显式 --force 放弃后成功移除
        let forced = remove_in_root(
            &fx.root,
            &fx.volume,
            Some(&fx.project_key),
            &RemoveOptions {
                repo: fx.repo.clone(),
                target: unsaved_id,
                all: false,
                force: true,
                delete_branch: false,
                dry_run: false,
                cancel: CancelToken::default(),
            },
        )
        .unwrap();
        assert!(forced.directory_removed);
        assert!(forced.git_unregistered);
        assert!(!unsaved.path.exists());

        // 2) 已被分支保存的 detached HEAD（默认停在 main 所在提交）允许正常非 force 删除
        let by_branch_id = uid("det-branch");
        let by_branch =
            fx.add_worktree(&by_branch_id, "det-branch", None, Some(RecordState::Ready));
        let bb_info =
            info_in_root(&fx.root, &fx.volume, Some(&fx.project_key), &by_branch_id).unwrap();
        assert!(bb_info.detached_head);
        assert_eq!(bb_info.detached_commit_saved, Some(true));
        assert_eq!(bb_info.head_preservation, HeadPreservation::SavedByRef);
        let bb_rm = remove_in_root(
            &fx.root,
            &fx.volume,
            Some(&fx.project_key),
            &RemoveOptions {
                repo: fx.repo.clone(),
                target: by_branch_id,
                all: false,
                force: false,
                delete_branch: false,
                dry_run: false,
                cancel: CancelToken::default(),
            },
        )
        .unwrap();
        assert!(bb_rm.directory_removed && bb_rm.git_unregistered);
        assert!(!by_branch.path.exists());

        // 3) 已被附注标签保存的 detached HEAD 提交允许正常非 force 删除
        let by_tag_id = uid("det-tag");
        let by_tag = fx.add_worktree(&by_tag_id, "det-tag", None, Some(RecordState::Ready));
        fs::write(by_tag.path.join("tagged.txt"), "saved-by-tag\n").unwrap();
        test_git(&by_tag.path, &["add", "tagged.txt"]);
        test_git(&by_tag.path, &["commit", "-qm", "commit for tag"]);
        test_git(
            &by_tag.path,
            &["tag", "-a", "v1.0-saved", "-m", "annotated tag"],
        );
        let tag_info =
            info_in_root(&fx.root, &fx.volume, Some(&fx.project_key), &by_tag_id).unwrap();
        assert!(tag_info.detached_head);
        assert_eq!(tag_info.detached_commit_saved, Some(true));
        assert_eq!(tag_info.head_preservation, HeadPreservation::SavedByRef);
        let tag_rm = remove_in_root(
            &fx.root,
            &fx.volume,
            Some(&fx.project_key),
            &RemoveOptions {
                repo: fx.repo.clone(),
                target: by_tag_id,
                all: false,
                force: false,
                delete_branch: false,
                dry_run: false,
                cancel: CancelToken::default(),
            },
        )
        .unwrap();
        assert!(tag_rm.directory_removed && tag_rm.git_unregistered);

        // 4) 已被远程引用 refs/remotes/origin/saved 保存的 detached HEAD 提交允许正常非 force 删除
        let by_rem_id = uid("det-rem");
        let by_rem = fx.add_worktree(&by_rem_id, "det-rem", None, Some(RecordState::Ready));
        fs::write(by_rem.path.join("remote.txt"), "saved-by-remote\n").unwrap();
        test_git(&by_rem.path, &["add", "remote.txt"]);
        test_git(&by_rem.path, &["commit", "-qm", "commit for remote ref"]);
        let rem_oid = test_git(&by_rem.path, &["rev-parse", "HEAD"]);
        test_git(
            &fx.repo,
            &["update-ref", "refs/remotes/origin/saved", &rem_oid],
        );
        let rem_info =
            info_in_root(&fx.root, &fx.volume, Some(&fx.project_key), &by_rem_id).unwrap();
        assert_eq!(rem_info.head_preservation, HeadPreservation::SavedByRef);
        let rem_rm = remove_in_root(
            &fx.root,
            &fx.volume,
            Some(&fx.project_key),
            &RemoveOptions {
                repo: fx.repo.clone(),
                target: by_rem_id,
                all: false,
                force: false,
                delete_branch: false,
                dry_run: false,
                cancel: CancelToken::default(),
            },
        )
        .unwrap();
        assert!(rem_rm.directory_removed && rem_rm.git_unregistered);
    }

    #[test]
    fn broken_or_missing_git_registration_conservatively_protected() {
        let fx = Fixture::new();

        // 1) .git 文件损坏（删除 .git）-> 默认拒绝删除并保留用户文件
        let broken_id = uid("broken-git");
        let broken = fx.add_worktree(
            &broken_id,
            "broken",
            Some("feat/broken"),
            Some(RecordState::Ready),
        );
        fs::write(broken.path.join("precious.txt"), "do-not-lose").unwrap();
        fs::remove_file(broken.path.join(".git")).unwrap();

        let err = remove_in_root(
            &fx.root,
            &fx.volume,
            Some(&fx.project_key),
            &RemoveOptions {
                repo: fx.repo.clone(),
                target: broken_id.clone(),
                all: false,
                force: false,
                delete_branch: false,
                dry_run: false,
                cancel: CancelToken::default(),
            },
        )
        .unwrap_err();
        assert_eq!(err.code, "WORKSPACE_UNREGISTERED");
        assert_eq!(
            fs::read_to_string(broken.path.join("precious.txt")).unwrap(),
            "do-not-lose"
        );

        // 2) Git 登记丢失（目录存在但未在 Git worktrees 中）-> 默认拒绝 remove 和 recover
        let unreg_id = uid("unreg-dir");
        let project_dir = fx.root.join("workspaces").join(&fx.project_key);
        fs::create_dir_all(&project_dir).unwrap();
        let unreg_dir = project_dir.join(format!("unreg-{unreg_id}"));
        fs::create_dir_all(&unreg_dir).unwrap();
        fs::write(unreg_dir.join("user.txt"), "keep-me").unwrap();
        let unreg_rec = WorkspaceRecord {
            version: 1,
            workspace_id: unreg_id.clone(),
            name: Some("unreg".into()),
            path: unreg_dir.clone(),
            id: id(Chain::open(&unreg_dir).unwrap().last()).unwrap(),
            project: Some(fx.project_key.clone()),
            repo: fx.repo.clone(),
            main_repo: Some(fx.repo.clone()),
            commit: fx.head.clone(),
            branch: None,
            branch_created: false,
            requested_mode: Some(Mode::Standard),
            actual_mode: Some(Mode::Standard),
            baseline_id: None,
            state: Some(RecordState::Failed),
            directory_created: true,
            workspace_created: false,
            source_ready: false,
            cache_complete: false,
            created_at_ms: Some(now_ms()),
            updated_at_ms: Some(now_ms()),
            last_error: None,
            managed_cache_paths: vec![],
            managed_cache_ids: BTreeMap::new(),
        };
        let rec_pin = Chain::open(&fx.records).unwrap();
        save_record(rec_pin.last(), &unreg_rec, false).unwrap();

        let rec_err = recover_in_root(
            &fx.root,
            &fx.volume,
            Some(&fx.project_key),
            None,
            &RecoverOptions {
                repo: fx.repo.clone(),
                target: Some(unreg_id.clone()),
                all: false,
                force: false,
                dry_run: false,
                cancel: CancelToken::default(),
            },
        )
        .unwrap_err();
        assert_eq!(rec_err.code, "WORKSPACE_UNREGISTERED");
        assert_eq!(
            fs::read_to_string(unreg_dir.join("user.txt")).unwrap(),
            "keep-me"
        );

        // 移除用户文件后，真正空的预检出失败目录可被 recover 安全清理
        fs::remove_file(unreg_dir.join("user.txt")).unwrap();
        let rec_ok = recover_in_root(
            &fx.root,
            &fx.volume,
            Some(&fx.project_key),
            None,
            &RecoverOptions {
                repo: fx.repo.clone(),
                target: Some(unreg_id),
                all: false,
                force: false,
                dry_run: false,
                cancel: CancelToken::default(),
            },
        )
        .unwrap();
        assert_eq!(rec_ok.recovered, 1);
        assert!(!unreg_dir.exists());
    }

    #[test]
    fn active_build_lock_and_workspace_lease_block_remove_and_report_usage_state() {
        let fx = Fixture::new();
        fs::write(fx.repo.join(".gitignore"), "target/\n").unwrap();
        test_git(&fx.repo, &["add", ".gitignore"]);
        test_git(&fx.repo, &["commit", "-qm", "ignore target"]);
        let mut fx = fx;
        fx.head = test_git(&fx.repo, &["rev-parse", "HEAD"]);

        let ws_id = uid("usage");
        let mut ws = fx.add_worktree(
            &ws_id,
            "usage",
            Some("feat/usage"),
            Some(RecordState::Ready),
        );
        let target_dir = ws.path.join("target/debug");
        fs::create_dir_all(&target_dir).unwrap();
        fs::write(target_dir.join(".cargo-lock"), b"").unwrap();
        ws.managed_cache_paths = vec!["target".into()];
        let rec_pin = Chain::open(&fx.records).unwrap();
        save_record(rec_pin.last(), &ws, true).unwrap();

        // 1) 活跃构建锁（.cargo-lock）-> usage_state == Building，默认拒绝删除
        {
            let target_chain = Chain::open(&target_dir).unwrap();
            let cargo_lock = open_lock_file(target_chain.last(), ".cargo-lock", true).unwrap();
            assert!(try_lock_file(&cargo_lock, true).unwrap());

            let building_info =
                info_in_root(&fx.root, &fx.volume, Some(&fx.project_key), &ws_id).unwrap();
            assert_eq!(building_info.usage_state, UsageState::Building);
            assert_eq!(building_info.active_build_detected, Some(true));

            let build_err = remove_in_root(
                &fx.root,
                &fx.volume,
                Some(&fx.project_key),
                &RemoveOptions {
                    repo: fx.repo.clone(),
                    target: ws_id.clone(),
                    all: false,
                    force: false,
                    delete_branch: false,
                    dry_run: false,
                    cancel: CancelToken::default(),
                },
            )
            .unwrap_err();
            assert_eq!(build_err.code, "FILE_IN_USE");
        }

        // 2) 活跃 WorkspaceLease（LockFileEx）-> usage_state == Leased，默认拒绝删除
        let lease = acquire_lease_by_id(&ws_id, "yug-loop", "agent-session").unwrap();
        assert_eq!(lease.info().holder, "yug-loop");
        assert_eq!(lease.info().purpose, "agent-session");
        assert_eq!(lease.info().pid, std::process::id());
        assert!(lease.info().active);

        let leased_info =
            info_in_root(&fx.root, &fx.volume, Some(&fx.project_key), &ws_id).unwrap();
        assert_eq!(leased_info.usage_state, UsageState::Leased);
        assert_eq!(leased_info.active_leases.len(), 1);
        assert_eq!(leased_info.active_leases[0].lease_id, lease.info().lease_id);

        let lease_err = remove_in_root(
            &fx.root,
            &fx.volume,
            Some(&fx.project_key),
            &RemoveOptions {
                repo: fx.repo.clone(),
                target: ws_id.clone(),
                all: false,
                force: false,
                delete_branch: false,
                dry_run: false,
                cancel: CancelToken::default(),
            },
        )
        .unwrap_err();
        assert_eq!(lease_err.code, "WORKSPACE_IN_USE");
        assert!(lease_err.message.contains("yug-loop"));

        // 外部调用 release_lease_by_id 不能强拆活跃的 LockFileEx 租约
        let rel_denied = release_lease_by_id(&ws_id, &lease.info().lease_id).unwrap_err();
        assert_eq!(rel_denied.code, "WORKSPACE_IN_USE");

        // 释放租约后恢复 Idle，且可安全非 force 删除
        lease.release().unwrap();
        assert!(inspect_leases(&ws_id).unwrap().is_empty());
        let idle_info = info_in_root(&fx.root, &fx.volume, Some(&fx.project_key), &ws_id).unwrap();
        assert_eq!(idle_info.usage_state, UsageState::Idle);
        assert!(idle_info.active_leases.is_empty());

        // 3) 模拟持锁进程崩溃遗留的失效 lock-backed 租约 JSON -> 探测为 inactive，不阻塞删除
        let (lease_dir, dir_chain) = ensure_lease_dir(&ws_id).unwrap();
        let stale_rec = LeaseRecord {
            lease_id: "lease-crashed-1".into(),
            workspace_id: ws_id.clone(),
            holder: "crashed-agent".into(),
            purpose: "aborted".into(),
            pid: 999_999,
            acquired_at_ms: now_ms(),
            lock_backed: true,
        };
        let mut f = child(dir_chain.last(), "lease-crashed-1.json", Some(false), false).unwrap();
        write(&mut f, &stale_rec).unwrap();
        drop(f);
        let inspected = inspect_leases(&ws_id).unwrap();
        assert_eq!(inspected.len(), 1);
        assert!(!inspected[0].active);
        let _ = lease_dir;

        let ok = remove_in_root(
            &fx.root,
            &fx.volume,
            Some(&fx.project_key),
            &RemoveOptions {
                repo: fx.repo.clone(),
                target: ws_id.clone(),
                all: false,
                force: false,
                delete_branch: false,
                dry_run: false,
                cancel: CancelToken::default(),
            },
        )
        .unwrap();
        assert!(ok.directory_removed && ok.git_unregistered && ok.record_removed);
        assert!(!ws.path.exists());
    }

    #[test]
    fn toctou_modification_after_preflight_intercepted_by_safe_remove() {
        let fx = Fixture::new();
        fs::write(fx.repo.join(".gitignore"), ".env\n").unwrap();
        test_git(&fx.repo, &["add", ".gitignore"]);
        test_git(&fx.repo, &["commit", "-qm", "ignore env"]);
        let mut fx = fx;
        fx.head = test_git(&fx.repo, &["rev-parse", "HEAD"]);

        // 1) 预检通过后、紧挨 git worktree remove 前修改已跟踪文件 -> 非 force git worktree remove 拦截，绝不降级删除
        let t1_id = uid("toctou-mod");
        let t1 = fx.add_worktree(&t1_id, "t1", Some("feat/t1"), Some(RecordState::Ready));
        let mod_hook = |ws_path: &Path| {
            fs::write(ws_path.join("README.md"), "late-edit\n").unwrap();
        };
        let err1 = remove_in_root_inner(
            &fx.root,
            &fx.volume,
            Some(&fx.project_key),
            &RemoveOptions {
                repo: fx.repo.clone(),
                target: t1_id.clone(),
                all: false,
                force: false,
                delete_branch: false,
                dry_run: false,
                cancel: CancelToken::default(),
            },
            &RemoveTestHooks {
                after_removing_persisted: None,
                before_git_worktree_remove: Some(&mod_hook),
            },
        )
        .unwrap_err();
        assert_eq!(err1.code, "GIT_ERROR");
        assert!(t1.path.exists());
        assert_eq!(
            fs::read_to_string(t1.path.join("README.md")).unwrap(),
            "late-edit\n"
        );

        // 2) 预检通过后、紧挨 git worktree remove 前新增未跟踪文件 -> Git 非 force 拦截，保留文件
        let t2_id = uid("toctou-unt");
        let t2 = fx.add_worktree(&t2_id, "t2", Some("feat/t2"), Some(RecordState::Ready));
        let unt_hook = |ws_path: &Path| {
            fs::write(ws_path.join("late-new.txt"), "precious-new").unwrap();
        };
        let err2 = remove_in_root_inner(
            &fx.root,
            &fx.volume,
            Some(&fx.project_key),
            &RemoveOptions {
                repo: fx.repo.clone(),
                target: t2_id,
                all: false,
                force: false,
                delete_branch: false,
                dry_run: false,
                cancel: CancelToken::default(),
            },
            &RemoveTestHooks {
                after_removing_persisted: None,
                before_git_worktree_remove: Some(&unt_hook),
            },
        )
        .unwrap_err();
        assert_eq!(err2.code, "GIT_ERROR");
        assert_eq!(
            fs::read_to_string(t2.path.join("late-new.txt")).unwrap(),
            "precious-new"
        );

        // 3) 预检通过后写入未知 ignored 文件 .env -> 二次状态复查拦截，保留 .env 与目录
        let t3_id = uid("toctou-ign");
        let t3 = fx.add_worktree(&t3_id, "t3", Some("feat/t3"), Some(RecordState::Ready));
        let env_hook = |ws_path: &Path| {
            fs::write(ws_path.join(".env"), "SECRET=late").unwrap();
        };
        let err3 = remove_in_root_inner(
            &fx.root,
            &fx.volume,
            Some(&fx.project_key),
            &RemoveOptions {
                repo: fx.repo.clone(),
                target: t3_id,
                all: false,
                force: false,
                delete_branch: false,
                dry_run: false,
                cancel: CancelToken::default(),
            },
            &RemoveTestHooks {
                after_removing_persisted: Some(&env_hook),
                before_git_worktree_remove: None,
            },
        )
        .unwrap_err();
        assert_eq!(err3.code, "UNKNOWN_IGNORED_FILES");
        assert_eq!(
            fs::read_to_string(t3.path.join(".env")).unwrap(),
            "SECRET=late"
        );
    }

    #[test]
    fn cancel_during_remove_preserves_removing_state_for_recover() {
        let fx = Fixture::new();
        let ws_id = uid("cancel-rm");
        let ws = fx.add_worktree(
            &ws_id,
            "cancel-rm",
            Some("feat/cancel-rm"),
            Some(RecordState::Ready),
        );

        let cancel = CancelToken::default();
        let trigger = cancel.clone();
        let cancel_hook = move |_: &Path| {
            trigger.cancel();
        };

        let err = remove_in_root_inner(
            &fx.root,
            &fx.volume,
            Some(&fx.project_key),
            &RemoveOptions {
                repo: fx.repo.clone(),
                target: ws_id.clone(),
                all: false,
                force: false,
                delete_branch: false,
                dry_run: false,
                cancel,
            },
            &RemoveTestHooks {
                after_removing_persisted: Some(&cancel_hook),
                before_git_worktree_remove: None,
            },
        )
        .unwrap_err();
        assert_eq!(err.code, "CANCELLED");
        assert_eq!(err.exit_code(), 130);
        assert!(ws.path.exists());

        // 记录保持 Removing 状态可供 recover 检查与安全收尾
        let info = info_in_root(&fx.root, &fx.volume, Some(&fx.project_key), &ws_id).unwrap();
        assert_eq!(info.record_state, Some(RecordState::Removing));
        assert_eq!(info.status, WorkspaceStatus::Incomplete);
        assert_eq!(info.usage_state, UsageState::Removing);
        assert!(info.recoverable);
        assert_eq!(
            info.last_error.as_ref().map(|e| e.code.as_str()),
            Some("CANCELLED")
        );

        let recovered = recover_in_root(
            &fx.root,
            &fx.volume,
            Some(&fx.project_key),
            None,
            &RecoverOptions {
                repo: fx.repo.clone(),
                target: Some(ws_id.clone()),
                all: false,
                force: false,
                dry_run: false,
                cancel: CancelToken::default(),
            },
        )
        .unwrap();
        assert_eq!(recovered.recovered, 1);
        assert!(!ws.path.exists());
        assert!(!fx.records.join(format!("{ws_id}.json")).exists());
    }

    #[test]
    fn force_cannot_bypass_reparse_point_or_root_overlap_boundaries() {
        let fx = Fixture::new();
        let external = fx._temp.path().join("ext-target");
        fs::create_dir_all(&external).unwrap();
        fs::write(external.join("secret.txt"), "must-survive").unwrap();

        // 把工作空间根目录替换成指向外部目录的 Junction -> 即使 --force 也必须硬拒绝
        let ws_id = uid("junc-root");
        let ws = fx.add_worktree(&ws_id, "junc-root", None, Some(RecordState::Ready));
        test_git(
            &fx.repo,
            &["worktree", "remove", "--force", ws.path.to_str().unwrap()],
        );
        let mk = Command::new("cmd")
            .args([
                "/C",
                "mklink",
                "/J",
                ws.path.to_str().unwrap(),
                external.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert!(mk.status.success(), "mklink /J failed");

        let err = remove_in_root(
            &fx.root,
            &fx.volume,
            Some(&fx.project_key),
            &RemoveOptions {
                repo: fx.repo.clone(),
                target: ws_id,
                all: false,
                force: true,
                delete_branch: false,
                dry_run: false,
                cancel: CancelToken::default(),
            },
        )
        .unwrap_err();
        assert_eq!(err.code, "PATH_UNSAFE");
        assert_eq!(
            fs::read_to_string(external.join("secret.txt")).unwrap(),
            "must-survive"
        );
    }

    #[test]
    fn git_global_prune_restricted_preserves_external_worktrees_and_explicit_preview() {
        let fx = Fixture::new();

        // 外部工具创建的 3 个 Worktree：正常外部、暂时不可访问（目录移除、未锁定）、已锁定且目录移除
        let ext_alive = fx._temp.path().join("ext-alive");
        let ext_offline = fx._temp.path().join("ext-offline");
        let ext_locked_offline = fx._temp.path().join("ext-locked-offline");
        for (p, b) in [
            (&ext_alive, "ext/alive"),
            (&ext_offline, "ext/offline"),
            (&ext_locked_offline, "ext/locked-offline"),
        ] {
            test_git(
                &fx.repo,
                &[
                    "worktree",
                    "add",
                    "-b",
                    b,
                    "--",
                    p.to_str().unwrap(),
                    &fx.head,
                ],
            );
        }
        fs::write(ext_alive.join("ext.txt"), "ext-alive-data").unwrap();
        test_git(
            &fx.repo,
            &[
                "worktree",
                "lock",
                "--reason",
                "offline-disk",
                ext_locked_offline.to_str().unwrap(),
            ],
        );
        fs::remove_dir_all(&ext_offline).unwrap();
        fs::remove_dir_all(&ext_locked_offline).unwrap();

        // YuGFS 工作空间：1) 目录外部缺失（recover）；2) .git 损坏（force remove）；3) 正常干净（safe remove）
        let missing_id = uid("p1-miss");
        let missing = fx.add_worktree(&missing_id, "p1-miss", None, Some(RecordState::Ready));
        fs::remove_dir_all(&missing.path).unwrap();

        let broken_id = uid("p1-broken");
        let broken = fx.add_worktree(&broken_id, "p1-broken", None, Some(RecordState::Ready));
        fs::remove_file(broken.path.join(".git")).unwrap();

        let clean_id = uid("p1-clean");
        let clean = fx.add_worktree(
            &clean_id,
            "p1-clean",
            Some("yug/clean"),
            Some(RecordState::Ready),
        );

        // 1) 安全删除干净工作空间 -> 精确注销成功
        let rm_clean = remove_in_root(
            &fx.root,
            &fx.volume,
            Some(&fx.project_key),
            &RemoveOptions {
                repo: fx.repo.clone(),
                target: clean_id,
                all: false,
                force: false,
                delete_branch: false,
                dry_run: false,
                cancel: CancelToken::default(),
            },
        )
        .unwrap();
        assert!(rm_clean.directory_removed);
        assert!(rm_clean.git_unregistered);
        assert!(!clean.path.exists());

        // 2) 强制删除 .git 损坏的工作空间 -> 严禁自动全局 prune，git_unregistered == false
        let rm_broken = remove_in_root(
            &fx.root,
            &fx.volume,
            Some(&fx.project_key),
            &RemoveOptions {
                repo: fx.repo.clone(),
                target: broken_id,
                all: false,
                force: true,
                delete_branch: false,
                dry_run: false,
                cancel: CancelToken::default(),
            },
        )
        .unwrap();
        assert!(rm_broken.directory_removed);
        assert!(!rm_broken.git_unregistered);
        assert!(rm_broken.warnings.iter().any(|w| w.contains("prune-git")));

        // 3) recover 清理缺失工作空间记录 -> 严禁自动全局 prune，git_unregistered == false
        let rec_missing = recover_in_root(
            &fx.root,
            &fx.volume,
            Some(&fx.project_key),
            None,
            &RecoverOptions {
                repo: fx.repo.clone(),
                target: Some(missing_id),
                all: false,
                force: false,
                dry_run: false,
                cancel: CancelToken::default(),
            },
        )
        .unwrap();
        assert_eq!(rec_missing.recovered, 1);
        assert!(!rec_missing.items[0].git_unregistered);

        // 核心断言：外部工具创建的 3 个 Worktree（包括未锁定的离线 ext_offline！）全部完好保留在 Git 中
        let after_ops = git::list_worktrees(&fx.repo).unwrap();
        assert!(after_ops.iter().any(|w| path_eq(&w.path, &ext_alive)));
        assert!(after_ops.iter().any(|w| path_eq(&w.path, &ext_offline)));
        assert!(
            after_ops
                .iter()
                .any(|w| path_eq(&w.path, &ext_locked_offline))
        );
        assert!(!after_ops.iter().any(|w| path_eq(&w.path, &clean.path)));

        // 4) 未授权（dry_run=false, yes=false）必须拒绝执行全局 prune
        let refused = git_worktree_prune(&PruneGitOptions {
            repo: fx.repo.clone(),
            dry_run: false,
            yes: false,
        })
        .unwrap_err();
        assert_eq!(refused.code, "INVALID_ARGUMENT");

        // 5) 独立预览准确列出受影响工作树，不修改 Git 状态
        let preview = git_worktree_prune_preview(&fx.repo).unwrap();
        assert!(preview.dry_run);
        assert!(!preview.pruned);
        assert!(
            preview
                .candidates
                .iter()
                .any(|c| path_eq(&c.path, &ext_offline) && !c.managed_by_yugfs)
        );
        assert!(
            preview
                .candidates
                .iter()
                .any(|c| path_eq(&c.path, &missing.path))
        );
        assert!(!preview.git_output.is_empty());
        assert!(preview.warnings.iter().any(|w| w.contains("外部工作树")));
        assert!(
            git::list_worktrees(&fx.repo)
                .unwrap()
                .iter()
                .any(|w| path_eq(&w.path, &ext_offline))
        );

        // 6) 显式授权执行后清理可修剪条目，但外部存活与已锁定 Worktree 仍完好无损
        let pruned = git_worktree_prune(&PruneGitOptions {
            repo: fx.repo.clone(),
            dry_run: false,
            yes: true,
        })
        .unwrap();
        assert!(pruned.pruned);
        let final_wts = git::list_worktrees(&fx.repo).unwrap();
        assert!(final_wts.iter().any(|w| path_eq(&w.path, &ext_alive)));
        assert!(
            final_wts
                .iter()
                .any(|w| path_eq(&w.path, &ext_locked_offline))
        );
        assert!(!final_wts.iter().any(|w| path_eq(&w.path, &ext_offline)));
        assert_eq!(
            fs::read_to_string(ext_alive.join("ext.txt")).unwrap(),
            "ext-alive-data"
        );
        assert_eq!(
            fs::read_to_string(fx.repo.join("README.md")).unwrap(),
            "hello\n"
        );
    }
}
