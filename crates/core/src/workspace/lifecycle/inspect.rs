use super::{
    super::{
        git::{self, RepoRef, WorktreeEntry, WorktreeStatus},
        *,
    },
    lease::{LeaseInfo, inspect_leases},
    lock::{WorkspaceLock, has_active_build_lock_once, is_operation_temp_name},
    record::{
        RecordError, RecordState, WorkspaceRecord, dir_project_key, normalize_rel_path, path_eq,
        read_record, record_file_name, resolve_scope,
    },
};
use std::collections::HashMap;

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
    pub clone_supported: Option<bool>,
    pub clone_verified: Option<bool>,
    pub cloned_bytes: u64,
    pub copied_bytes: u64,
    pub baseline_id: Option<String>,
    pub is_git_repo: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub derive_source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stats_summary: Option<crate::stats::OperationStats>,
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

pub(super) struct LoadedRecord {
    pub(super) raw: WorkspaceRecord,
    pub(super) info: WorkspaceInfo,
}

#[derive(Clone, Debug, Default)]
pub(super) struct ClassifiedStatus {
    pub(super) tracked_modified: Vec<String>,
    pub(super) untracked: Vec<String>,
    pub(super) unknown_ignored: Vec<String>,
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

pub(super) fn classify_worktree_status(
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

pub(super) fn format_sample(items: &[String], limit: usize) -> String {
    let shown: Vec<&str> = items.iter().take(limit).map(String::as_str).collect();
    if items.len() > limit {
        format!("{} 等共 {} 项", shown.join("、"), items.len())
    } else {
        shown.join("、")
    }
}

fn resolve_main_and_project(
    rec: &WorkspaceRecord,
) -> (Option<PathBuf>, Option<String>, Option<String>) {
    if !rec.is_git_repo {
        return (rec.main_repo.clone(), rec.project.clone(), None);
    }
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

pub(super) fn match_worktree<'a>(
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

pub(super) fn inspect_record(
    rec: &WorkspaceRecord,
    volume: &str,
    lock_held: bool,
    worktrees_cache: &mut HashMap<PathBuf, std::result::Result<Vec<WorktreeEntry>, String>>,
) -> WorkspaceInfo {
    inspect_record_detailed(rec, volume, lock_held, false, worktrees_cache).0
}

pub(super) fn inspect_record_detailed(
    rec: &WorkspaceRecord,
    volume: &str,
    lock_held: bool,
    skip_expensive_git_status: bool,
    worktrees_cache: &mut HashMap<PathBuf, std::result::Result<Vec<WorktreeEntry>, String>>,
) -> (WorkspaceInfo, Option<ClassifiedStatus>) {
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
                        if skip_expensive_git_status {
                            head_preservation = HeadPreservation::Unknown;
                        } else if let Some(oid) = wt.head.as_deref() {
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
    let mut classified_out: Option<ClassifiedStatus> = None;

    let dirty = if !skip_expensive_git_status
        && directory_exists
        && identity_matched
        && git_registered
        && !git_prunable
    {
        match git::preflight_status(&rec.path) {
            Ok(raw) => {
                let classified = classify_worktree_status(raw, &rec.managed_cache_paths);
                tracked_modified_count = classified.tracked_modified.len();
                untracked_count = classified.untracked.len();
                unknown_ignored_count = classified.unknown_ignored.len();
                unknown_ignored_sample =
                    classified.unknown_ignored.iter().take(5).cloned().collect();
                classified_out = Some(classified);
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

    let active_build_detected =
        if !skip_expensive_git_status && directory_exists && identity_matched {
            match has_active_build_lock_once(&rec.path, &rec.managed_cache_paths) {
                Ok(b) => Some(b),
                Err(e) => {
                    warnings.push(format!("无法检测构建活跃锁状态：{}", e.message));
                    None
                }
            }
        } else if directory_exists && identity_matched {
            None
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
                } else if rec.is_git_repo && (!git_registered || git_prunable) {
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

    let cloned_bytes = rec
        .cloned_bytes
        .or_else(|| rec.stats_summary.as_ref().map(|s| s.counts.cloned_bytes))
        .unwrap_or(0);
    let copied_bytes = rec
        .copied_bytes
        .or_else(|| rec.stats_summary.as_ref().map(|s| s.counts.written_bytes))
        .unwrap_or(0);
    let clone_supported = rec
        .clone_supported
        .or_else(|| describe(volume).ok().map(|c| c.can_clone()));
    let clone_verified = rec.clone_verified.or_else(|| {
        if rec.cloned_bytes.is_some() || rec.stats_summary.is_some() {
            Some(cloned_bytes > 0)
        } else {
            None
        }
    });
    let actual_mode = match rec.actual_mode {
        Some(Mode::Lightweight) if clone_verified == Some(false) => {
            if copied_bytes > 0 {
                Some(Mode::CachedCopy)
            } else {
                Some(Mode::Standard)
            }
        }
        other => other,
    };

    let info = WorkspaceInfo {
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
        actual_mode,
        clone_supported,
        clone_verified,
        cloned_bytes,
        copied_bytes,
        baseline_id: rec.baseline_id.clone(),
        is_git_repo: rec.is_git_repo,
        derive_source: rec.derive_source.clone(),
        snapshot_id: rec.snapshot_id.clone(),
        source_path: rec.source_path.clone(),
        stats_summary: rec.stats_summary.clone(),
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
    };
    (info, classified_out)
}

/// 仅读取并校验 `<root>/records/*.json` 元数据记录，不触发任何兄弟工作空间的 Git 或构建锁扫描。
/// 供 `remove` / `info` 等单目标定位场景使用，将多工作空间规模下的目标查找复杂度从 O(N) 昂贵子进程降至 O(1)。
pub(crate) fn load_raw_records_with_errors(
    root: &Path,
    volume: &str,
    cancel: &CancelToken,
) -> Result<(Vec<WorkspaceRecord>, Vec<Error>)> {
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
    let mut records = vec![];
    let mut errors = vec![];
    for filename in files {
        cancel.check()?;
        if !filename.ends_with(".json") {
            continue;
        }
        let rec_path = records_path.join(&filename);
        match read_record(records_dir.last(), &filename) {
            Ok(r) => records.push(r),
            Err(e) => errors.push(e.stage("inspect").at(&rec_path)),
        }
    }
    Ok((records, errors))
}

fn record_display_name(rec: &WorkspaceRecord) -> &str {
    rec.name.as_deref().unwrap_or_else(|| {
        rec.path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(&rec.workspace_id)
    })
}

fn record_matches_project(rec: &WorkspaceRecord, project_filter: Option<&str>) -> bool {
    let Some(filter) = project_filter else {
        return true;
    };
    if let Some(proj) = rec.project.as_deref() {
        return proj == filter;
    }
    let (_, resolved_proj, _) = resolve_main_and_project(rec);
    resolved_proj.as_deref() == Some(filter)
}

pub(super) fn select_raw_target<'a>(
    records: &'a [WorkspaceRecord],
    errors: &[Error],
    project_filter: Option<&str>,
    target: &str,
) -> Result<&'a WorkspaceRecord> {
    if target.is_empty() {
        return Err(invalid("目标工作空间标识不能为空"));
    }
    let filtered: Vec<&WorkspaceRecord> = records
        .iter()
        .filter(|r| record_matches_project(r, project_filter))
        .collect();
    if let Some(&found) = filtered.iter().find(|r| r.workspace_id == target) {
        return Ok(found);
    }
    if let Ok(abs) = local(Path::new(target))
        && let Some(&found) = filtered.iter().find(|r| path_eq(&r.path, &abs))
    {
        return Ok(found);
    }
    let mut matches: Vec<&WorkspaceRecord> = filtered
        .into_iter()
        .filter(|r| {
            record_display_name(r).eq_ignore_ascii_case(target)
                || r.path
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
            let ids: Vec<_> = matches.iter().map(|m| m.workspace_id.as_str()).collect();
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

pub(super) fn load_matching_records(
    root: &Path,
    volume: &str,
    project_filter: Option<&str>,
    target: Option<&str>,
    cancel: &CancelToken,
) -> Result<(Vec<LoadedRecord>, Vec<Error>)> {
    let (mut records, errors) = load_raw_records_with_errors(root, volume, cancel)?;
    // 保持列表和同名目标提示的顺序。先选定范围，再查询 Git 状态及租约。
    records.sort_by(|a, b| {
        b.created_at_ms
            .unwrap_or(0)
            .cmp(&a.created_at_ms.unwrap_or(0))
            .then_with(|| a.workspace_id.cmp(&b.workspace_id))
    });
    if let Some(target) = target {
        let raw = select_raw_target(&records, &errors, project_filter, target)?;
        cancel.check()?;
        let info = inspect_record(raw, volume, false, &mut HashMap::new());
        return Ok((
            vec![LoadedRecord {
                raw: raw.clone(),
                info,
            }],
            errors,
        ));
    }

    let mut worktrees_cache = HashMap::new();
    let mut loaded = vec![];
    for raw in records {
        cancel.check()?;
        if !record_matches_project(&raw, project_filter) {
            continue;
        }
        let info = inspect_record(&raw, volume, false, &mut worktrees_cache);
        loaded.push(LoadedRecord { raw, info });
    }
    Ok((loaded, errors))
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
    let (loaded, errors) =
        load_matching_records(root, volume, project_filter, None, &CancelToken::default())?;
    Ok(WorkspaceList {
        management,
        project: project_filter.map(str::to_owned),
        workspaces: loaded.into_iter().map(|r| r.info).collect(),
        errors,
    })
}

pub fn info(opts: &InfoOptions) -> Result<WorkspaceInfo> {
    resolve_target_info(&opts.repo, &opts.target, opts.all)
}

pub(super) fn resolve_target_info(repo: &Path, target: &str, all: bool) -> Result<WorkspaceInfo> {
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

pub(super) fn info_in_root(
    root: &Path,
    volume: &str,
    project_filter: Option<&str>,
    target: &str,
) -> Result<WorkspaceInfo> {
    let (all_raw, errors) = load_raw_records_with_errors(root, volume, &CancelToken::default())?;
    let rec = select_raw_target(&all_raw, &errors, project_filter, target)?;
    let mut cache = HashMap::new();
    Ok(inspect_record(rec, volume, false, &mut cache))
}

pub(crate) fn dedup_scope_resolution(volume: &str) -> Result<Option<Initialization>> {
    super::record::management_for_volume(volume)
}

fn record_within_management(
    rec: &WorkspaceRecord,
    management_root: &Path,
    volume: &str,
    main_repo: Option<&Path>,
) -> bool {
    let (Some(project), Some(main)) = (
        rec.project.as_deref(),
        main_repo.or(rec.main_repo.as_deref()),
    ) else {
        return false;
    };
    if validate_removable_path(&rec.path, management_root, Some(main), Some(project)).is_err() {
        return false;
    }
    let managed_project = management_root.join("workspaces").join(project);
    let Some(parent) = rec.path.parent() else {
        return false;
    };
    if !path_eq(parent, &managed_project) {
        return false;
    }
    let Ok(rec_chain) = Chain::open(&rec.path) else {
        return false;
    };
    let Ok(project_chain) = Chain::open(&managed_project) else {
        return false;
    };
    // 工作空间必须紧邻其受管项目目录，且父目录链身份一致，拒绝伪造同名父目录。
    if rec_chain.ids.len() < 2
        || project_chain.ids.last() != rec_chain.ids.get(rec_chain.ids.len() - 2)
    {
        return false;
    }
    if same(main, volume).is_err() || same(management_root, volume).is_err() {
        return false;
    }
    let Ok(main_chain) = Chain::open(main) else {
        return false;
    };
    if let Ok(caps) = capabilities(rec_chain.last())
        && caps.volume != volume
    {
        return false;
    }
    capabilities(main_chain.last())
        .map(|c| c.volume == volume)
        .unwrap_or(false)
}

/// 对单条受管记录做去重分析授权校验：仅受管根 `workspaces/<project>/<workspace>` 下的
/// 普通工作空间可扫描；非 Git 目录、伪造路径、失效/被替换记录一律不授予扫描权限。
/// 普通非 Git 目录工作空间的登记一致性校验（与目录派生规则对应）。
/// 目录派生的记录不带 Git 主仓，来源目录为登记时的 `repo` 或 `source_path`，
/// 项目键由来源目录的规范路径身份派生；工作空间必须位于受管管理根下。工作空间自身不是 Git
/// 目录时拒绝，防止在受管目录内伪造仓库绕过登记。
fn plain_directory_registration_valid(
    rec: &WorkspaceRecord,
    management_root: &Path,
    volume: &str,
) -> std::result::Result<(), (&'static str, String)> {
    if rec.main_repo.is_some() || !rec.commit.is_empty() {
        return Err((
            "unmanaged-non-git",
            "普通目录工作空间登记包含 Git 字段".into(),
        ));
    }
    let Some(project) = rec.project.as_deref() else {
        return Err(("unmanaged-path", "普通目录工作空间缺少项目键".into()));
    };
    let source = rec.source_path.as_deref().unwrap_or(&rec.repo);
    let Ok(source_norm) = local(source) else {
        return Err(("unmanaged-path", "普通目录来源路径无效".into()));
    };
    let Ok(source_chain) = Chain::open(&source_norm) else {
        return Err(("unmanaged-path", "普通目录来源不存在或无法访问".into()));
    };
    if !source_chain
        .last()
        .metadata()
        .map(|m| m.is_dir())
        .unwrap_or(false)
    {
        return Err(("unmanaged-path", "普通目录来源不是目录".into()));
    }
    if capabilities(source_chain.last())
        .map(|c| c.volume != volume)
        .unwrap_or(true)
    {
        return Err(("unmanaged-path", "普通目录来源与登记卷不同".into()));
    }
    let Ok(expected_key) = dir_project_key(&source_norm) else {
        return Err(("unmanaged-path", "无法按现有规则计算普通目录项目键".into()));
    };
    if expected_key != project {
        return Err(("unmanaged-path", "项目键与来源目录派生结果不符".into()));
    }
    if validate_removable_path(
        &rec.path,
        management_root,
        Some(&source_norm),
        Some(project),
    )
    .is_err()
    {
        return Err(("unmanaged-path", "工作空间路径不在受管管理根目录内".into()));
    }
    let managed_project = management_root.join("workspaces").join(project);
    let Some(parent) = rec.path.parent() else {
        return Err(("unmanaged-path", "工作空间路径无效".into()));
    };
    if !path_eq(parent, &managed_project) {
        return Err(("unmanaged-path", "工作空间路径不在受管管理根目录内".into()));
    }
    let (Ok(rec_chain), Ok(project_chain)) =
        (Chain::open(&rec.path), Chain::open(&managed_project))
    else {
        return Err(("missing-root", "工作空间目录不存在".into()));
    };
    if rec_chain.ids.len() < 2
        || project_chain.ids.last() != rec_chain.ids.get(rec_chain.ids.len() - 2)
    {
        return Err(("unmanaged-path", "工作空间路径不在受管管理根目录内".into()));
    }
    let Ok(caps) = capabilities(rec_chain.last()) else {
        return Err(("unreadable-root", "无法确认工作空间目录卷能力".into()));
    };
    if caps.volume != volume {
        return Err(("unmanaged-path", "工作空间路径不在受管管理根目录内".into()));
    }
    if rec.state != Some(RecordState::Ready) || !rec.source_ready {
        return Err(("stale-record", "普通目录工作空间记录未处于就绪状态".into()));
    }
    if id(rec_chain.last()).map(|v| v != rec.id).unwrap_or(true)
        || !rec_chain
            .last()
            .metadata()
            .map(|m| m.is_dir())
            .unwrap_or(false)
    {
        return Err((
            "identity-mismatch",
            "工作空间目录身份与登记不符或已被替换".into(),
        ));
    }
    if RepoRef::load(&rec.path).is_ok() {
        return Err((
            "unmanaged-non-git",
            "普通目录工作空间内出现 Git 仓库，登记与实际不符".into(),
        ));
    }
    Ok(())
}

pub(crate) fn dedup_authorize_record(
    rec: &WorkspaceRecord,
    management_root: &Path,
    volume: &str,
) -> DedupAuthorization {
    let reject = |skip_reason: &'static str, detail: &str| DedupAuthorization {
        authorized: false,
        skip_reason: Some(skip_reason),
        detail: Some(detail.to_owned()),
    };
    if matches!(
        rec.state,
        Some(RecordState::Creating | RecordState::Removing)
    ) {
        return reject("lifecycle-active", "工作空间处于创建或移除中，暂不可分析");
    }
    if matches!(
        rec.state,
        Some(RecordState::Failed | RecordState::Cancelled)
    ) {
        return reject("stale-record", "工作空间记录处于失败或取消状态，已失效");
    }
    if record_file_name(&rec.workspace_id).is_err() {
        return reject("stale-record", "工作空间记录文件名无效");
    }
    if !rec.is_git_repo {
        // 普通非 Git 目录工作空间按目录派生规则核对来源目录、项目键、卷与受管路径。
        return match plain_directory_registration_valid(rec, management_root, volume) {
            Ok(()) => DedupAuthorization {
                authorized: true,
                skip_reason: None,
                detail: None,
            },
            Err((skip_reason, detail)) => reject(skip_reason, &detail),
        };
    }
    if !record_within_management(rec, management_root, volume, rec.main_repo.as_deref()) {
        return reject("unmanaged-path", "工作空间路径不在受管管理根目录内");
    }
    let probe = rec.main_repo.as_deref().unwrap_or(&rec.repo);
    let expected_main = RepoRef::load(probe).map(|r| r.main).ok();
    let mut cache = HashMap::new();
    let info = inspect_record(rec, volume, false, &mut cache);
    if info.status == WorkspaceStatus::IdentityMismatch
        || (info.directory_exists && !info.identity_matched)
    {
        return reject("identity-mismatch", "工作空间目录身份与登记不符或已被替换");
    }
    if !info.directory_exists {
        return reject("missing-root", "工作空间目录不存在");
    }
    if info.is_git_repo && info.status != WorkspaceStatus::Ready {
        return reject(
            "unregistered-worktree",
            "工作空间未在来源仓库的 Git worktree 列表中有效登记",
        );
    }
    let Some(main) = info.main_repo.as_deref() else {
        return reject("missing-root", "无法定位来源仓库");
    };
    if expected_main
        .as_deref()
        .is_some_and(|expected| !path_eq(expected, main))
    {
        return reject("unmanaged-path", "工作空间来源仓库与登记不符");
    }
    let entries = match git::list_worktrees(main) {
        Ok(entries) => entries,
        Err(_) => {
            return reject(
                "unregistered-worktree",
                "无法读取来源仓库的 Git worktree 列表",
            );
        }
    };
    if entries
        .iter()
        .any(|e| e.prunable && path_eq(&e.path, &info.path))
    {
        return reject("unregistered-worktree", "工作空间在 Git 中已被标记为可修剪");
    }
    let matched = entries.iter().any(|e| {
        path_eq(&e.path, &info.path)
            || Chain::open(&e.path)
                .ok()
                .and_then(|c| id(c.last()).ok())
                .is_some_and(|actual| actual == rec.id)
    });
    if !matched {
        return reject(
            "unregistered-worktree",
            "工作空间未在来源仓库的 Git worktree 列表中登记",
        );
    }
    DedupAuthorization {
        authorized: true,
        skip_reason: None,
        detail: None,
    }
}
