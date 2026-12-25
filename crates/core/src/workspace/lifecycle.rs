use super::{
    git::{self, RepoRef, WorktreeEntry},
    *,
};
use std::{
    collections::{HashMap, HashSet},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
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
    pub active: bool,
    pub directory_exists: bool,
    pub identity_matched: bool,
    pub git_registered: bool,
    pub git_locked: bool,
    pub git_prunable: bool,
    pub dirty: Option<bool>,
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

pub(super) struct WorkspaceLock(windows::Win32::Foundation::HANDLE);

impl Drop for WorkspaceLock {
    fn drop(&mut self) {
        use windows::Win32::{Foundation::CloseHandle, System::Threading::ReleaseMutex};
        unsafe {
            let _ = ReleaseMutex(self.0);
            let _ = CloseHandle(self.0);
        }
    }
}

impl WorkspaceLock {
    pub(super) fn try_acquire(workspace_id: &str) -> Result<Option<Self>> {
        use windows::{
            Win32::{Foundation::*, System::Threading::*},
            core::HSTRING,
        };
        let key = HSTRING::from(format!(r"Global\YuGFS-WS-{}", digest(workspace_id)));
        let handle = unsafe { CreateMutexW(None, false, &key)? };
        match unsafe { WaitForSingleObject(handle, 0) } {
            WAIT_OBJECT_0 | WAIT_ABANDONED => Ok(Some(Self(handle))),
            WAIT_TIMEOUT => {
                unsafe {
                    let _ = CloseHandle(handle);
                }
                Ok(None)
            }
            _ => {
                let err: Error = windows::core::Error::from_thread().into();
                unsafe {
                    let _ = CloseHandle(handle);
                }
                Err(err.stage("lock"))
            }
        }
    }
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

    let active = if lock_held {
        false
    } else {
        match WorkspaceLock::try_acquire(&rec.workspace_id) {
            Ok(Some(_guard)) => false,
            Ok(None) => true,
            Err(e) => {
                warnings.push(format!("无法检测工作空间锁状态：{}", e.message));
                true
            }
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
                    actual_head = wt.head.clone();
                    actual_branch = wt.branch.clone();
                }
            }
            Err(msg) => warnings.push(format!("读取 Git worktree 列表失败：{msg}")),
        }
    }

    let dirty = if directory_exists && identity_matched && git_registered && !git_prunable {
        match git::preflight_dirty(&rec.path) {
            Ok(d) => Some(d),
            Err(e) => {
                warnings.push(format!("无法检查工作树修改状态：{}", e.message));
                None
            }
        }
    } else {
        None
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
        active,
        directory_exists,
        identity_matched,
        git_registered,
        git_locked,
        git_prunable,
        dirty,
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

pub(super) fn remove_in_root(
    root: &Path,
    volume: &str,
    project_filter: Option<&str>,
    opts: &RemoveOptions,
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
        if info.git_locked && !opts.force {
            return Err(Error::new(
                "WORKSPACE_LOCKED",
                "preflight",
                "工作树已锁定，请解锁或使用 --force",
            )
            .at(&info.path));
        }
        if info.dirty == Some(true) && !opts.force {
            return Err(Error::new(
                "DIRTY_WORKSPACE",
                "preflight",
                "工作空间存在未提交修改，请先处理或使用 --force",
            )
            .at(&info.path));
        }
        if info.dirty.is_none() && info.git_registered && !info.git_prunable && !opts.force {
            return Err(Error::new(
                "DIRTY_WORKSPACE",
                "preflight",
                "无法确认工作空间是否干净，请核实后使用 --force",
            )
            .at(&info.path));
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
            warnings: info.warnings.clone(),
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

    let mut warnings = info.warnings.clone();
    let (directory_removed, git_unregistered) = purge_workspace_artifacts(
        &rec,
        &info,
        volume,
        opts.force || info.git_locked,
        &opts.cancel,
        &mut warnings,
    )?;
    let record_removed = delete_record_file(records_chain.last(), &rec.workspace_id)?;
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

fn purge_workspace_artifacts(
    rec: &WorkspaceRecord,
    info: &WorkspaceInfo,
    volume: &str,
    force_locked: bool,
    cancel: &CancelToken,
    warnings: &mut Vec<String>,
) -> Result<(bool, bool)> {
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
            if has_regular_git_file {
                clear_dir_verified(&dir_handle, &rec.id, Some(".git"), cancel)?;
                drop(dir_handle);

                match git::worktree_remove(main, &rec.path, force_locked) {
                    Ok(()) => {
                        git_unregistered = true;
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
                            "Git 精确注销工作树失败，已改用安全句柄清理并修剪登记：{}",
                            e.message
                        ));
                        match remove_tree_verified(parent_chain.last(), leaf_name, &rec.id, cancel)
                        {
                            Ok(()) => directory_removed = true,
                            Err(rm_err) if is_not_found(&rm_err) => directory_removed = true,
                            Err(rm_err) => return Err(rm_err),
                        }
                        if git::worktree_prune(main).is_ok() {
                            git_unregistered = true;
                        } else {
                            warnings.push(
                                "未能自动修剪 Git 悬空 worktree 登记，请手工检查 git worktree list"
                                    .into(),
                            );
                        }
                    }
                }
            } else {
                drop(dir_handle);
                remove_tree_verified(parent_chain.last(), leaf_name, &rec.id, cancel)?;
                directory_removed = true;
                if git::worktree_prune(main).is_ok() {
                    git_unregistered = true;
                }
            }
        } else {
            remove_tree_verified(parent_chain.last(), leaf_name, &rec.id, cancel)?;
            directory_removed = true;
            if info.git_registered
                && let Some(main) = info.main_repo.as_deref()
                && git::worktree_prune(main).is_ok()
            {
                git_unregistered = true;
            }
        }
    } else if info.git_registered
        && let Some(main) = info.main_repo.as_deref()
    {
        if info.git_locked && force_locked {
            if git::worktree_remove(main, &rec.path, true).is_ok()
                || git::worktree_prune(main).is_ok()
            {
                git_unregistered = true;
            } else {
                warnings.push(
                    "未能自动清理已锁定的 Git 悬空 worktree 登记，请手工检查 git worktree list"
                        .into(),
                );
            }
        } else if git::worktree_prune(main).is_ok() {
            git_unregistered = true;
        } else {
            warnings
                .push("未能自动清理 Git 悬空 worktree 登记，请手工检查 git worktree list".into());
        }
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
        if fresh.dirty == Some(true) && !opts.force {
            if opts.target.is_some() {
                return Err(Error::new(
                    "DIRTY_WORKSPACE",
                    "recover",
                    "中断工作空间中存在未提交修改，请先核实或使用 --force",
                )
                .at(&fresh.path));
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
                reason: Some("工作空间存在未提交修改，已跳过（如需强制清理请加 --force）".into()),
                warnings: fresh.warnings,
                error: None,
            });
            continue;
        }

        let mut item_warnings = fresh.warnings.clone();
        let candidate_branch = plan_recover_branch(&item.raw, &fresh, &mut item_warnings);

        if opts.dry_run {
            report.recovered += 1;
            report.items.push(RecoverItem {
                workspace_id: fresh.workspace_id,
                name: fresh.name,
                path: fresh.path,
                status: fresh.status,
                action: "plan",
                directory_removed: fresh.directory_exists && fresh.identity_matched,
                git_unregistered: fresh.git_registered,
                branch_deleted: candidate_branch,
                record_removed: true,
                reason: Some(if fresh.status == WorkspaceStatus::Missing {
                    "清理悬空记录与失效 Git 登记".into()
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
                true,
                &opts.cancel,
                &mut item_warnings,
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
}
