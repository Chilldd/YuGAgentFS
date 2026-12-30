//! 技术栈无关、无配置、无 Baseline 前置条件的通用工作空间派生引擎。
//!
//! 支持：
//! - Git 仓库按指定版本派生（`DeriveSource::Ref`，原生 Git 检出）
//! - Git 仓库按当前工作树状态派生（`DeriveSource::Current`，冲突/暂存区显式检查 + 源稳定性复核）
//! - 普通非 Git 目录直接 COW 派生（`is_git_repo: false`）
//! - 从 Snapshot 派生工作空间（`DeriveSource::Snapshot`，共享读锁 + 完整性校验 + 原始只读属性恢复）
//! - 向外部工具（如 T3 Code）已创建的同卷 Git Worktree 安全应用状态。

use super::{
    Initialization, Mode,
    apply::resolve_external_worktree_path,
    digest,
    git::{self, RepoRef},
    immutable::VerifyMode,
    initialize, invalid, is_not_found, layout, leaf,
    lifecycle::{
        RecordError, RecordState, WorkspaceLock, WorkspaceRecord, dir_project_key,
        normalize_rel_path, now_ms, save_record,
    },
    mkdir, outside_worktree, outside_worktree_until, overlaps, parent, relative, same, snapshot,
    volume_of,
};
use crate::{
    stats::{OperationStats, ReasonCount, StageTimings},
    storage::platform::*,
    *,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    fs::File,
    path::{Path, PathBuf},
    time::Instant,
};

/// 默认 Git 跟踪大文件 COW 优化阈值（1 MiB）。
/// 小于该阈值的跟踪源码文件交由 Git 原生检出，避免逐文件额外验证开销。
pub const DEFAULT_LARGE_FILE_COW_THRESHOLD: u64 = 1024 * 1024;

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum InheritIgnoredPolicy {
    #[default]
    None,
    SafeDefault,
    Paths(Vec<String>),
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum DeriveSource {
    Ref {
        rev: String,
    },
    Current {
        include_untracked: bool,
        inherit_ignored: InheritIgnoredPolicy,
        allow_staged_flatten: bool,
    },
    Snapshot {
        target: String,
        #[serde(default)]
        verify_mode: VerifyMode,
    },
}

impl Default for DeriveSource {
    fn default() -> Self {
        Self::Ref {
            rev: "HEAD".to_owned(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct DeriveOptions {
    pub repo: PathBuf,
    pub name: Option<String>,
    pub path: Option<PathBuf>,
    pub branch: Option<String>,
    pub new_branch: Option<String>,
    pub source: DeriveSource,
    /// 用于 `--ref` 模式下显式指定允许继承的非跟踪/ignored 相对路径。
    pub inherit_ignored: InheritIgnoredPolicy,
    pub hardlink_policy: HardlinkPolicy,
    pub large_file_cow_threshold: u64,
    pub allow_copy: bool,
    pub dry_run: bool,
    pub cancel: CancelToken,
    pub progress: Option<fn(Progress)>,
}

impl Default for DeriveOptions {
    fn default() -> Self {
        Self {
            repo: ".".into(),
            name: None,
            path: None,
            branch: None,
            new_branch: None,
            source: DeriveSource::default(),
            inherit_ignored: InheritIgnoredPolicy::None,
            hardlink_policy: HardlinkPolicy::PreserveInternal,
            large_file_cow_threshold: DEFAULT_LARGE_FILE_COW_THRESHOLD,
            allow_copy: false,
            dry_run: false,
            cancel: CancelToken::default(),
            progress: None,
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeriveReport {
    pub workspace_id: String,
    pub name: String,
    pub path: PathBuf,
    pub project: String,
    pub source_path: PathBuf,
    pub is_git_repo: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    pub derive_source: &'static str,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot_id: Option<String>,
    pub management: Initialization,
    pub dry_run: bool,
    pub directory_created: bool,
    pub workspace_created: bool,
    pub source_ready: bool,
    pub requested_mode: Mode,
    pub actual_mode: &'static str,
    pub clone_supported: bool,
    pub clone_verified: Option<bool>,
    pub cloned_bytes: u64,
    pub copied_bytes: u64,
    pub git_cow_files: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub inherited_entries: Vec<String>,
    pub stats: OperationStats,
    pub warnings: Vec<String>,
}

fn derive_actual_mode_str(dry_run: bool, stats: &OperationStats) -> &'static str {
    if dry_run {
        "planned"
    } else if stats.counts.cloned_bytes > 0 {
        "lightweight"
    } else if stats.actual_strategy == "git-worktree" && stats.counts.written_bytes == 0 {
        "standard"
    } else if stats.counts.written_bytes > 0 {
        "cached-copy"
    } else {
        "no-block-clone"
    }
}

fn derive_record_actual_mode(stats: &OperationStats) -> Mode {
    if stats.counts.cloned_bytes > 0 {
        Mode::Lightweight
    } else if stats.counts.written_bytes > 0 {
        Mode::CachedCopy
    } else {
        Mode::Standard
    }
}

impl DeriveReport {
    /// 通过实际完成的块克隆确认能力，计划字节和纯 Git 检出不构成验证。
    pub fn clone_verified(&self) -> Option<bool> {
        if self.dry_run {
            None
        } else {
            Some(self.stats.counts.cloned_bytes > 0)
        }
    }
    pub fn actual_mode(&self) -> &'static str {
        derive_actual_mode_str(self.dry_run, &self.stats)
    }
}
/// 向外部工具（如 T3 Code）已创建的同卷 Git Worktree 安全应用状态。
#[derive(Clone, Debug)]
pub struct ExternalApplyOptions {
    pub worktree: PathBuf,
    pub source: Option<PathBuf>,
    pub snapshot: Option<String>,
    pub include_untracked: bool,
    pub inherit_ignored: InheritIgnoredPolicy,
    pub hardlink_policy: HardlinkPolicy,
    pub allow_copy: bool,
    pub dry_run: bool,
    pub verify_mode: VerifyMode,
    pub cancel: CancelToken,
}

impl Default for ExternalApplyOptions {
    fn default() -> Self {
        Self {
            worktree: ".".into(),
            source: None,
            snapshot: None,
            include_untracked: false,
            inherit_ignored: InheritIgnoredPolicy::SafeDefault,
            hardlink_policy: HardlinkPolicy::PreserveInternal,
            allow_copy: false,
            dry_run: false,
            verify_mode: VerifyMode::FullSha256,
            cancel: CancelToken::default(),
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExternalApplyReport {
    pub operation_id: String,
    pub worktree: PathBuf,
    pub requested_worktree: PathBuf,
    pub source_kind: &'static str,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot_id: Option<String>,
    pub dry_run: bool,
    pub clone_supported: bool,
    pub clone_verified: Option<bool>,
    pub cloned_bytes: u64,
    pub copied_bytes: u64,
    pub applied_entries: Vec<String>,
    pub stats: OperationStats,
    pub warnings: Vec<String>,
}

mod consistency;
mod policy;
mod transfer;
use consistency::fingerprint_rel_paths;
pub(super) use consistency::{source_lease, tree_stamp};
pub(super) use policy::excluded_extra;
pub(crate) use policy::is_sensitive_path;
use policy::{TrackedPathIndex, conflicts_with_tracked};
use transfer::*;
fn record_skip_reason(reasons: &mut Vec<ReasonCount>, reason: &str, rel: &str) {
    if let Some(existing) = reasons.iter_mut().find(|r| r.reason == reason) {
        existing.count += 1;
        if existing.sample_paths.len() < 5 {
            existing.sample_paths.push(rel.to_owned());
        }
    } else {
        let mut rc = ReasonCount::new(reason, 1);
        rc.sample_paths.push(rel.to_owned());
        reasons.push(rc);
    }
}

/// 收集普通非 Git 目录的顶层允许派生条目（跳过 `.git`、敏感文件及外部链接）。
fn collect_plain_dir_entries(
    src_root: &Path,
    cancel: &CancelToken,
    skip_reasons: &mut Vec<ReasonCount>,
) -> Result<Vec<String>> {
    let chain = Chain::open(src_root)?;
    let mut items = names(chain.last(), cancel)?;
    items.sort();
    let mut allowed = vec![];
    for entry in items {
        cancel.check()?;
        if excluded_extra(Path::new(&entry)) {
            record_skip_reason(skip_reasons, "sensitive-file", &entry);
            continue;
        }
        match child(chain.last(), &entry, None, false) {
            Ok(f) => {
                if is_link(&f)? {
                    record_skip_reason(skip_reasons, "external-or-reparse-link", &entry);
                    continue;
                }
                allowed.push(entry);
            }
            Err(e) if is_not_found(&e) => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(allowed)
}

/// 预检仅访问最近的已有父目录。执行时从同一边界逐级创建，并重新验证最终父目录。
fn destination_parent(path: &Path, volume: &str, create: bool) -> Result<Chain> {
    destination_parent_until(path, volume, create, None)
}

fn destination_parent_until(
    path: &Path,
    volume: &str,
    create: bool,
    stop_at: Option<&Id>,
) -> Result<Chain> {
    let mut current = parent(path)?;
    let mut missing = vec![];
    let mut pin = loop {
        match same(current, volume) {
            Ok(pin) => break pin,
            Err(e) if is_not_found(&e) => {
                let entry = leaf(current)?;
                if entry.eq_ignore_ascii_case(".git")
                    || entry.eq_ignore_ascii_case(crate::MOUNT_NAME)
                {
                    return Err(unsafe_path("目标祖先使用保留名称").at(current));
                }
                missing.push(current);
                current = parent(current)?;
            }
            Err(e) => return Err(e),
        }
    };
    if !pin.last().metadata()?.is_dir() {
        return Err(unsafe_path("目标祖先不是目录").at(current));
    }
    outside_worktree_until(&pin, path, stop_at)?;
    if create {
        for next in missing.iter().rev() {
            pin = mkdir(next, true)?;
            outside_worktree_until(&pin, path, stop_at)?;
        }
    }
    if create || missing.is_empty() {
        absent(pin.last(), leaf(path)?)?;
    }
    Ok(pin)
}

fn begin_workspace(
    records: &File,
    rec: &mut WorkspaceRecord,
    volume: &str,
    cancel: &CancelToken,
) -> Result<Chain> {
    save_record(records, rec, false)?;
    crate::maybe_fail("derive.after_intent", Some(&rec.path))?;
    cancel.check()?;
    let _parent = destination_parent(&rec.path, volume, true)?;
    let dst = mkdir(&rec.path, true)?;
    crate::maybe_fail("derive.after_mkdir", Some(&rec.path))?;
    rec.id = id(dst.last())?;
    rec.directory_created = true;
    save_record(records, rec, true)?;
    Ok(dst)
}

fn check_plain_destination(
    path: &Path,
    source_root: &Path,
    info: &Initialization,
) -> Result<Chain> {
    if leaf(path)?.eq_ignore_ascii_case(crate::MOUNT_NAME)
        || leaf(path)?.eq_ignore_ascii_case(".git")
    {
        return Err(unsafe_path("受管入口名称不能作为工作空间"));
    }
    if overlaps(path, source_root) || overlaps(path, &info.root) {
        return Err(unsafe_path("目标工作空间路径与来源目录重叠"));
    }
    destination_parent(path, &info.volume, false)
}

pub fn plan_derive(engine: &Engine, opts: &DeriveOptions) -> Result<DeriveReport> {
    let mut dry = opts.clone();
    dry.dry_run = true;
    derive_workspace(engine, &dry)
}

fn validate_source_for_repo(is_git_repo: bool, source: &DeriveSource) -> Result<()> {
    if !is_git_repo && matches!(source, DeriveSource::Ref { .. }) {
        return Err(invalid(
            "当前目录不是 Git 仓库，不支持 --ref；派生普通目录请使用 --current",
        ));
    }
    Ok(())
}

pub fn derive_workspace(engine: &Engine, opts: &DeriveOptions) -> Result<DeriveReport> {
    if opts.dry_run {
        return derive_workspace_inner(engine, opts);
    }
    let collector = crate::stats::OperationCollector::start("workspace.derive");
    let res = derive_workspace_inner(engine, opts);
    collector.finish_result(&res, |c, rep| {
        c.set_project_key(&rep.project);
        c.set_workspace_id(&rep.workspace_id);
        c.set_sample_volume_path(&rep.path, false);
        c.set_modes(Some(rep.requested_mode.as_str()), Some(rep.actual_mode));
        c.set_clone_flags(Some(rep.clone_supported), rep.clone_verified);
        c.set_operation_stats(&rep.stats);
    });
    res
}

fn derive_workspace_inner(engine: &Engine, opts: &DeriveOptions) -> Result<DeriveReport> {
    opts.cancel.check()?;
    let total_start = Instant::now();
    let mut timings = StageTimings::default();
    let mut counts = Counts::default();
    let mut skip_reasons = vec![];
    let fallback_reasons = vec![];
    let mut warnings = vec![];

    let src_norm = local(&opts.repo)?;
    let src_chain = Chain::open(&src_norm)?;
    if !src_chain.last().metadata()?.is_dir() {
        return Err(unsafe_path("来源路径必须是目录").at(&src_norm));
    }

    let maybe_repo = git::try_load_repo_ref(&src_norm)?;

    // Snapshot 来源路径单独分派
    if let DeriveSource::Snapshot {
        target,
        verify_mode,
    } = &opts.source
    {
        return derive_from_snapshot(
            engine,
            opts,
            &src_norm,
            maybe_repo.as_ref(),
            target,
            *verify_mode,
            total_start,
        );
    }

    // 非 Git 普通目录派生
    let Some(repo_ref) = maybe_repo else {
        validate_source_for_repo(false, &opts.source).map_err(|e| e.at(&src_norm))?;
        return derive_plain_directory(engine, opts, &src_norm, total_start);
    };

    // Git 仓库派生（Ref 或 Current）
    if opts.branch.is_some() && opts.new_branch.is_some() {
        return Err(invalid("不能同时指定 --branch 和 --new-branch"));
    }
    if let Some(b) = opts.branch.as_ref().or(opts.new_branch.as_ref()) {
        git::validate_branch_name(&repo_ref.path, b)?;
        let exists = git::branch_head(&repo_ref.path, b)?.is_some();
        if exists != opts.branch.is_some() {
            return Err(Error::new(
                "GIT_ERROR",
                "git",
                "已有分支不存在或新分支名称已被使用",
            ));
        }
        if git::list_worktrees(&repo_ref.path)?.iter().any(|w| {
            w.branch
                .as_deref()
                .is_some_and(|n| n.eq_ignore_ascii_case(b))
        }) {
            return Err(Error::new("BRANCH_IN_USE", "git", "分支已被其他工作树占用"));
        }
    }

    let mut mgmt = layout(&repo_ref.main, None)?;
    same(&repo_ref.path, &mgmt.volume)?;

    let uid = operation_id();
    let short = &digest(&uid)[..12];
    let label = opts.name.as_deref().unwrap_or("ws");
    name(label)?;
    let dir_name = format!("{label}-{short}");
    name(&dir_name)?;
    let project_dir = mgmt.root.join("workspaces").join(&repo_ref.key);
    let dst_path = if let Some(p) = &opts.path {
        local(p)?
    } else {
        project_dir.join(&dir_name)
    };

    // 目标路径预检
    if opts.path.is_some() {
        if leaf(&dst_path)?.eq_ignore_ascii_case(crate::MOUNT_NAME)
            || leaf(&dst_path)?.eq_ignore_ascii_case(".git")
        {
            return Err(unsafe_path("受管入口名称不能作为工作空间"));
        }
        if [&repo_ref.path, &repo_ref.main]
            .iter()
            .any(|p| overlaps(&dst_path, p))
            || overlaps(&dst_path, &mgmt.root) && !paths_equal(parent(&dst_path)?, &project_dir)
        {
            return Err(unsafe_path("显式路径与主仓、工作树或管理根重叠"));
        }
        destination_parent(&dst_path, &mgmt.volume, false)?;
    } else if let Ok(pin) = Chain::open(&project_dir) {
        outside_worktree(&pin, &dst_path)?;
        absent(pin.last(), &dir_name)?;
    }

    let scan_start = Instant::now();
    let current = matches!(opts.source, DeriveSource::Current { .. });
    let inherit = !matches!(opts.inherit_ignored, InheritIgnoredPolicy::None);
    // 仅当 --current 或 --inherit-ignored safe 时才需要完整 git status --ignored=matching；
    // 显式 --inherit <paths> 模式不依赖 status.ignored，可跳过昂贵的全量 ignored 枚举（保留完整 HEAD 与路径指纹校验）。
    let need_git_status =
        current || matches!(opts.inherit_ignored, InheritIgnoredPolicy::SafeDefault);
    let _lease = source_lease(&repo_ref.path, opts.dry_run || !(current || inherit))?;
    let git_state = || -> Result<_> {
        Ok((
            git::resolve(&repo_ref.path, "HEAD")?,
            git::git(&repo_ref.path, &["ls-files", "--stage", "-v", "-z"])?,
            git::preflight_detailed_status(&repo_ref.path)?,
        ))
    };
    let before = need_git_status.then(git_state).transpose()?;
    let (target_oid, derive_kind_str, overlay_files, deleted_files, pre_sig_paths, head_oid_hint) =
        match &opts.source {
            DeriveSource::Ref { rev } => {
                let (oid, resolved_head) = if let Some(b) = &opts.branch {
                    let b_oid = git::resolve(&repo_ref.path, &format!("refs/heads/{b}"))?;
                    if rev != "HEAD" && git::resolve(&repo_ref.path, rev)? != b_oid {
                        return Err(invalid("分支与 --ref 指定的版本冲突"));
                    }
                    (b_oid, None)
                } else {
                    let oid = git::resolve(&repo_ref.path, rev)?;
                    let h = (rev == "HEAD").then(|| oid.clone());
                    (oid, h)
                };
                // 检查目标树中是否有 Windows 大小写冲突
                let target_entries = git::list_tree_entries(&repo_ref.path, &oid)?;

                let mut extra_inherit = vec![];
                if inherit {
                    let tracked_index = TrackedPathIndex::from_paths(
                        target_entries.iter().map(|e| e.path.as_str()),
                    );
                    let ignored_list: &[String] = before
                        .as_ref()
                        .map(|(_, _, st)| st.ignored.as_slice())
                        .unwrap_or(&[]);
                    collect_ignored_candidates(
                        &opts.inherit_ignored,
                        ignored_list,
                        &tracked_index,
                        &mut extra_inherit,
                        &mut skip_reasons,
                    )?;
                }
                (
                    oid,
                    "ref",
                    extra_inherit.clone(),
                    vec![],
                    extra_inherit,
                    resolved_head,
                )
            }
            DeriveSource::Current {
                include_untracked,
                inherit_ignored,
                allow_staged_flatten,
            } => {
                let head_oid = before.as_ref().unwrap().0.clone();
                let st = before.as_ref().unwrap().2.clone();
                if st.has_conflicts() {
                    return Err(Error::new(
                        "CONFLICTED_INDEX",
                        "plan",
                        format!(
                            "来源工作树存在未解决的合并冲突（{}），拒绝派生当前状态",
                            st.conflicted
                                .iter()
                                .take(5)
                                .cloned()
                                .collect::<Vec<_>>()
                                .join("、")
                        ),
                    )
                    .at(&repo_ref.path));
                }
                if st.has_staged() && !allow_staged_flatten {
                    return Err(Error::new(
                            "STAGED_CHANGES_UNSUPPORTED",
                            "plan",
                            format!(
                                "来源工作树存在已暂存变更（{}），当前状态派生无法自动保留 Index 暂存分层；请先提交或取消暂存，或显式确认展平为工作树修改",
                                st.staged
                                    .iter()
                                    .take(5)
                                    .cloned()
                                    .collect::<Vec<_>>()
                                    .join("、")
                            ),
                        )
                        .at(&repo_ref.path));
                }
                let head_entries = git::list_tree_entries(&repo_ref.path, &head_oid)?;
                let tracked_index =
                    TrackedPathIndex::from_paths(head_entries.iter().map(|e| e.path.as_str()));

                let mut overlays = BTreeSet::new();
                for f in &st.unstaged_modified {
                    overlays.insert(normalize_rel_path(f));
                }
                if *allow_staged_flatten {
                    for f in &st.staged {
                        let norm = normalize_rel_path(f);
                        if repo_ref.path.join(&norm).exists() {
                            overlays.insert(norm);
                        }
                    }
                }
                if *include_untracked {
                    for f in &st.untracked {
                        let norm = normalize_rel_path(f);
                        if excluded_extra(Path::new(&norm)) {
                            record_skip_reason(&mut skip_reasons, "sensitive-file", &norm);
                        } else {
                            overlays.insert(norm);
                        }
                    }
                }
                let mut ignored_selected = vec![];
                collect_ignored_candidates(
                    inherit_ignored,
                    &st.ignored,
                    &tracked_index,
                    &mut ignored_selected,
                    &mut skip_reasons,
                )?;
                for f in ignored_selected {
                    overlays.insert(f);
                }
                let mut deleted: BTreeSet<String> = st
                    .unstaged_deleted
                    .into_iter()
                    .map(|p| normalize_rel_path(&p))
                    .collect();
                if *allow_staged_flatten {
                    for f in &st.staged_deleted {
                        let norm = normalize_rel_path(f);
                        if !repo_ref.path.join(&norm).exists() {
                            deleted.insert(norm);
                        }
                    }
                }
                let overlay_vec: Vec<String> = overlays.into_iter().collect();
                (
                    head_oid.clone(),
                    "current",
                    overlay_vec.clone(),
                    deleted.into_iter().collect(),
                    overlay_vec,
                    Some(head_oid),
                )
            }
            DeriveSource::Snapshot { .. } => unreachable!(),
        };

    let mut sig_paths = pre_sig_paths;
    sig_paths.extend(deleted_files.iter().cloned());
    if current && overlay_files.iter().any(|p| excluded_extra(Path::new(p))) {
        return Err(unsafe_path(
            "当前修改命中继承排除规则，无法完整派生，请先提交或移出相关变更",
        ));
    }

    let need_source_consistency_verify = current || !sig_paths.is_empty();
    let pre_signature = if need_source_consistency_verify {
        fingerprint_rel_paths(&repo_ref.path, &sig_paths, &opts.cancel)?
    } else {
        String::new()
    };
    let pre_head_oid = if need_source_consistency_verify {
        match head_oid_hint {
            Some(h) => h,
            None => git::resolve(&repo_ref.path, "HEAD")?,
        }
    } else {
        String::new()
    };
    timings.scan_ms = scan_start.elapsed().as_millis();

    let requested_strategy = format!("generic-cow-{derive_kind_str}");
    if opts.dry_run {
        let storage_start = Instant::now();
        let planned_entries = transfer_rel_entries(
            engine,
            &repo_ref.path,
            &dst_path,
            &overlay_files,
            Conflict::Reject,
            opts.hardlink_policy,
            opts.allow_copy,
            true,
            &opts.cancel,
            &mut counts,
            &mut skip_reasons,
            &mut warnings,
        )?;
        timings.storage_ms = storage_start.elapsed().as_millis();
        timings.total_ms = total_start.elapsed().as_millis();
        let stats = OperationStats {
            source_path: Some(repo_ref.path.clone()),
            target_path: Some(dst_path.clone()),
            workspace_id: Some(uid.clone()),
            requested_strategy: requested_strategy.clone(),
            actual_strategy: if overlay_files.is_empty() && deleted_files.is_empty() {
                "git-worktree".into()
            } else {
                requested_strategy
            },
            scanned_files: overlay_files.len() as u64,
            counts,
            timings,
            skip_reasons,
            fallback_reasons,
        };
        let clone_supported = describe(&mgmt.volume)
            .map(|c| c.can_clone())
            .unwrap_or(false);
        let actual_mode = derive_actual_mode_str(true, &stats);
        let cloned_bytes = stats.counts.cloned_bytes;
        let copied_bytes = stats.counts.written_bytes;
        return Ok(DeriveReport {
            workspace_id: uid,
            name: opts.name.clone().unwrap_or(dir_name),
            path: dst_path,
            project: repo_ref.key,
            source_path: repo_ref.path,
            is_git_repo: true,
            commit: Some(target_oid),
            branch: opts.branch.clone().or_else(|| opts.new_branch.clone()),
            derive_source: derive_kind_str,
            snapshot_id: None,
            management: mgmt,
            dry_run: true,
            directory_created: false,
            workspace_created: false,
            source_ready: false,
            requested_mode: Mode::Lightweight,
            actual_mode,
            clone_supported,
            clone_verified: None,
            cloned_bytes,
            copied_bytes,
            git_cow_files: 0,
            inherited_entries: planned_entries,
            stats,
            warnings,
        });
    }

    // 正式执行：复用现有 WorkspaceLock + WorkspaceRecord 生命周期记录
    let _ws_lock = WorkspaceLock::try_acquire(&uid)?
        .ok_or_else(|| Error::new("WORKSPACE_IN_USE", "lock", "工作空间标识正被其他操作占用"))?;
    let mut records_pin: Option<Chain> = None;
    let mut saved_record: Option<WorkspaceRecord> = None;
    let mut directory_created = false;
    let mut workspace_created = false;
    let mut source_ready = false;
    let git_cow_files = 0u64;
    let mut inherited_entries = vec![];

    let exec_result = (|| -> Result<()> {
        let _root = initialize(&mut mgmt)?;
        opts.cancel.check()?;
        let records = mkdir(&mgmt.root.join("records"), false)?;
        if opts.path.is_none() {
            let _ = mkdir(parent(&project_dir)?, false)?;
            let _ = mkdir(&project_dir, false)?;
        }
        let ts = now_ms();
        let mut rec = WorkspaceRecord {
            version: 1,
            workspace_id: uid.clone(),
            name: Some(opts.name.clone().unwrap_or_else(|| dir_name.clone())),
            path: dst_path.clone(),
            id: Id(0, [0; 16]),
            project: Some(repo_ref.key.clone()),
            repo: repo_ref.path.clone(),
            main_repo: Some(repo_ref.main.clone()),
            commit: target_oid.clone(),
            branch: opts.branch.clone().or_else(|| opts.new_branch.clone()),
            branch_created: false,
            requested_mode: Some(Mode::Lightweight),
            actual_mode: None,
            clone_supported: Some(
                describe(&mgmt.volume)
                    .map(|c| c.can_clone())
                    .unwrap_or(false),
            ),
            clone_verified: None,
            cloned_bytes: None,
            copied_bytes: None,
            baseline_id: None,
            state: Some(RecordState::Creating),
            directory_created: false,
            workspace_created: false,
            source_ready: false,
            cache_complete: false,
            created_at_ms: Some(ts),
            updated_at_ms: Some(ts),
            last_error: None,
            managed_cache_paths: vec![],
            managed_cache_ids: BTreeMap::new(),
            is_git_repo: true,
            derive_source: Some(derive_kind_str.to_owned()),
            snapshot_id: None,
            source_path: Some(repo_ref.path.clone()),
            stats_summary: None,
        };
        let _dst_chain = begin_workspace(records.last(), &mut rec, &mgmt.volume, &opts.cancel)?;
        directory_created = true;
        records_pin = Some(records);
        saved_record = Some(rec.clone());

        // 跟踪文件始终由 Git 按目标提交检出。
        let git_start = Instant::now();
        {
            let mut args = vec!["worktree", "add"];
            if let Some(b) = &opts.new_branch {
                args.extend(["-b", b]);
            } else if opts.branch.is_none() {
                args.push("--detach");
            }
            args.extend([
                "--",
                dst_path
                    .to_str()
                    .ok_or_else(|| unsafe_path("路径编码异常"))?,
                opts.branch.as_deref().unwrap_or(&target_oid),
            ]);
            crate::maybe_fail("derive.before_checkout", Some(&dst_path))?;
            git::git(&repo_ref.path, &args)?;
        }
        workspace_created = true;
        if git::resolve(&dst_path, "HEAD")? != target_oid {
            return Err(
                Error::new("GIT_ERROR", "git", "检出后目标工作树 HEAD 与预期提交不一致")
                    .at(&dst_path),
            );
        }
        if git::preflight_clean_checkout_dirty(&dst_path)? {
            return Err(Error::new(
                "GIT_ERROR",
                "git",
                "检出后目标工作树存在意外修改或缺失跟踪文件",
            )
            .at(&dst_path));
        }
        source_ready = true;
        timings.git_ms = git_start.elapsed().as_millis();

        rec.branch_created = opts.new_branch.is_some();
        rec.workspace_created = true;
        rec.source_ready = true;
        rec.updated_at_ms = Some(now_ms());
        save_record(records_pin.as_ref().unwrap().last(), &rec, true)?;
        saved_record = Some(rec.clone());

        // Step 2: 应用工作树删除（仅 --current）及覆盖/继承文件
        let storage_start = Instant::now();
        let mut owned = BTreeMap::new();
        if current {
            let tracked: HashSet<_> = git::list_tree_entries(&dst_path, &target_oid)?
                .into_iter()
                .map(|e| e.path)
                .collect();
            for path in overlay_files.iter().chain(&deleted_files) {
                relative(path)?;
                if tracked.contains(path) {
                    owned.insert(path.clone(), id(Chain::open(&dst_path.join(path))?.last())?);
                }
            }
        }
        for del in &deleted_files {
            opts.cancel.check()?;
            if let Some(expected) = owned.get(del) {
                safe_remove_rel_file(&dst_path, del, expected)?;
            }
        }
        if !overlay_files.is_empty() {
            inherited_entries = transfer_rel_entries(
                engine,
                &repo_ref.path,
                &dst_path,
                &overlay_files,
                Conflict::ReplaceOwned(&owned),
                opts.hardlink_policy,
                opts.allow_copy,
                false,
                &opts.cancel,
                &mut counts,
                &mut skip_reasons,
                &mut warnings,
            )?;
        }
        timings.storage_ms += storage_start.elapsed().as_millis();

        // Step 3: 源稳定性复核（防止采集过程中来源并发写入导致混合时间点状态；
        // 纯不可变提交检出且无额外继承路径时跳过多余的来源工作树复扫）
        let verify_start = Instant::now();
        crate::maybe_fail("derive.before_verify", Some(&repo_ref.path))?;
        if need_source_consistency_verify {
            let post_head_oid = git::resolve(&repo_ref.path, "HEAD")?;
            let post_signature = fingerprint_rel_paths(&repo_ref.path, &sig_paths, &opts.cancel)?;
            if post_head_oid != pre_head_oid
                || post_signature != pre_signature
                || before != need_git_status.then(git_state).transpose()?
            {
                return Err(
                    Error::new("SOURCE_CHANGED", "verify", "派生期间来源发生变化")
                        .at(&repo_ref.path),
                );
            }
        }
        timings.verify_ms = verify_start.elapsed().as_millis();
        timings.total_ms = total_start.elapsed().as_millis();
        let stats_summary = OperationStats {
            source_path: Some(repo_ref.path.clone()),
            target_path: Some(dst_path.clone()),
            workspace_id: Some(uid.clone()),
            requested_strategy: requested_strategy.clone(),
            actual_strategy: if overlay_files.is_empty() && deleted_files.is_empty() {
                "git-worktree".into()
            } else {
                requested_strategy.clone()
            },
            scanned_files: overlay_files.len() as u64,
            counts: counts.clone(),
            timings: timings.clone(),
            skip_reasons: skip_reasons.clone(),
            fallback_reasons: fallback_reasons.clone(),
        };

        let clone_supported = describe(&mgmt.volume)
            .map(|c| c.can_clone())
            .unwrap_or(false);
        rec.actual_mode = Some(derive_record_actual_mode(&stats_summary));
        rec.clone_supported = Some(clone_supported);
        rec.clone_verified = Some(stats_summary.counts.cloned_bytes > 0);
        rec.cloned_bytes = Some(stats_summary.counts.cloned_bytes);
        rec.copied_bytes = Some(stats_summary.counts.written_bytes);
        rec.state = Some(RecordState::Ready);
        rec.cache_complete = !inherited_entries.is_empty() || git_cow_files > 0;
        rec.stats_summary = Some(stats_summary);
        rec.updated_at_ms = Some(now_ms());
        save_record(records_pin.as_ref().unwrap().last(), &rec, true)?;
        saved_record = Some(rec);
        Ok(())
    })();

    if let Err(mut e) = exec_result {
        if let (Some(records), Some(mut rec)) = (records_pin.as_ref(), saved_record) {
            rec.directory_created = directory_created;
            rec.workspace_created = workspace_created;
            rec.source_ready = source_ready;
            rec.state = Some(if e.code == "CANCELLED" {
                RecordState::Cancelled
            } else {
                RecordState::Failed
            });
            rec.updated_at_ms = Some(now_ms());
            rec.last_error = Some(RecordError::from(&e));
            save_record(records.last(), &rec, true)?;
        }
        e.data = Some(Box::new(serde_json::json!({
            "workspaceId": uid,
            "path": dst_path,
            "directoryCreated": directory_created,
            "workspaceCreated": workspace_created,
            "warnings": warnings,
        })));
        return Err(e);
    }

    let stats = OperationStats {
        source_path: Some(repo_ref.path.clone()),
        target_path: Some(dst_path.clone()),
        workspace_id: Some(uid.clone()),
        requested_strategy: requested_strategy.clone(),
        actual_strategy: if overlay_files.is_empty() && deleted_files.is_empty() {
            "git-worktree".into()
        } else {
            requested_strategy
        },
        scanned_files: overlay_files.len() as u64,
        counts,
        timings,
        skip_reasons,
        fallback_reasons,
    };

    let clone_supported = describe(&mgmt.volume)
        .map(|c| c.can_clone())
        .unwrap_or(false);
    let actual_mode = derive_actual_mode_str(false, &stats);
    let cloned_bytes = stats.counts.cloned_bytes;
    let copied_bytes = stats.counts.written_bytes;
    Ok(DeriveReport {
        workspace_id: uid,
        name: opts.name.clone().unwrap_or(dir_name),
        path: dst_path,
        project: repo_ref.key,
        source_path: repo_ref.path,
        is_git_repo: true,
        commit: Some(target_oid),
        branch: opts.branch.clone().or_else(|| opts.new_branch.clone()),
        derive_source: derive_kind_str,
        snapshot_id: None,
        management: mgmt,
        dry_run: false,
        directory_created,
        workspace_created,
        source_ready,
        requested_mode: Mode::Lightweight,
        actual_mode,
        clone_supported,
        clone_verified: Some(cloned_bytes > 0),
        cloned_bytes,
        copied_bytes,
        git_cow_files,
        inherited_entries,
        stats,
        warnings,
    })
}

fn collect_ignored_candidates(
    policy: &InheritIgnoredPolicy,
    ignored_from_git: &[String],
    tracked: &TrackedPathIndex,
    out: &mut Vec<String>,
    skip_reasons: &mut Vec<ReasonCount>,
) -> Result<()> {
    match policy {
        InheritIgnoredPolicy::None => Ok(()),
        InheritIgnoredPolicy::SafeDefault => {
            for raw in ignored_from_git {
                let norm = normalize_rel_path(raw);
                if norm.is_empty() {
                    continue;
                }
                if excluded_extra(Path::new(&norm)) {
                    record_skip_reason(skip_reasons, "sensitive-file", &norm);
                    continue;
                }
                if conflicts_with_tracked(&norm, tracked) {
                    record_skip_reason(skip_reasons, "tracked-path-conflict", &norm);
                    continue;
                }
                out.push(norm);
            }
            Ok(())
        }
        InheritIgnoredPolicy::Paths(paths) => {
            for raw in paths {
                if Path::new(raw).has_root() || raw.starts_with(['/', '\\']) {
                    return Err(unsafe_path("继承路径必须是相对路径"));
                }
                let norm = normalize_rel_path(raw);
                relative(&norm)?;
                if excluded_extra(Path::new(&norm)) {
                    return Err(unsafe_path("显式继承路径包含敏感文件").at(&norm));
                }
                if conflicts_with_tracked(&norm, tracked) {
                    return Err(unsafe_path("显式继承路径与 Git 跟踪路径冲突").at(&norm));
                }
                out.push(norm);
            }
            Ok(())
        }
    }
}

/// 普通非 Git 目录通用 COW 派生。
fn derive_plain_directory(
    engine: &Engine,
    opts: &DeriveOptions,
    src_root: &Path,
    total_start: Instant,
) -> Result<DeriveReport> {
    let mut timings = StageTimings::default();
    let mut counts = Counts::default();
    let mut skip_reasons = vec![];
    let mut warnings = vec![];

    let mut mgmt = layout(src_root, None)?;
    let project_key = dir_project_key(src_root)?;
    let uid = operation_id();
    let short = &digest(&uid)[..12];
    let label = opts.name.as_deref().unwrap_or("dir");
    name(label)?;
    let dir_name = format!("{label}-{short}");
    name(&dir_name)?;
    let project_dir = mgmt.root.join("workspaces").join(&project_key);
    let dst_path = if let Some(p) = &opts.path {
        local(p)?
    } else {
        project_dir.join(&dir_name)
    };

    if opts.path.is_some() {
        check_plain_destination(&dst_path, src_root, &mgmt)?;
    } else if let Ok(pin) = Chain::open(&project_dir) {
        outside_worktree(&pin, &dst_path)?;
        absent(pin.last(), &dir_name)?;
    }

    let scan_start = Instant::now();
    let _lease = source_lease(src_root, opts.dry_run)?;
    let entries = collect_plain_dir_entries(src_root, &opts.cancel, &mut skip_reasons)?;
    let pre_sig = fingerprint_rel_paths(src_root, &entries, &opts.cancel)?;
    timings.scan_ms = scan_start.elapsed().as_millis();

    if opts.dry_run {
        let storage_start = Instant::now();
        let planned = transfer_rel_entries(
            engine,
            src_root,
            &dst_path,
            &entries,
            Conflict::Reject,
            opts.hardlink_policy,
            opts.allow_copy,
            true,
            &opts.cancel,
            &mut counts,
            &mut skip_reasons,
            &mut warnings,
        )?;
        timings.storage_ms = storage_start.elapsed().as_millis();
        timings.total_ms = total_start.elapsed().as_millis();
        let stats = OperationStats {
            source_path: Some(src_root.to_path_buf()),
            target_path: Some(dst_path.clone()),
            workspace_id: Some(uid.clone()),
            requested_strategy: "generic-cow-directory".into(),
            actual_strategy: "generic-cow-directory".into(),
            scanned_files: entries.len() as u64,
            counts,
            timings,
            skip_reasons,
            fallback_reasons: vec![],
        };
        let clone_supported = describe(&mgmt.volume)
            .map(|c| c.can_clone())
            .unwrap_or(false);
        let actual_mode = derive_actual_mode_str(true, &stats);
        let cloned_bytes = stats.counts.cloned_bytes;
        let copied_bytes = stats.counts.written_bytes;
        return Ok(DeriveReport {
            workspace_id: uid,
            name: opts.name.clone().unwrap_or(dir_name),
            path: dst_path,
            project: project_key,
            source_path: src_root.to_path_buf(),
            is_git_repo: false,
            commit: None,
            branch: None,
            derive_source: "directory",
            snapshot_id: None,
            management: mgmt,
            dry_run: true,
            directory_created: false,
            workspace_created: false,
            source_ready: false,
            requested_mode: Mode::Lightweight,
            actual_mode,
            clone_supported,
            clone_verified: None,
            cloned_bytes,
            copied_bytes,
            git_cow_files: 0,
            inherited_entries: planned,
            stats,
            warnings,
        });
    }

    let _ws_lock = WorkspaceLock::try_acquire(&uid)?
        .ok_or_else(|| Error::new("WORKSPACE_IN_USE", "lock", "工作空间标识正被其他操作占用"))?;
    let _root = initialize(&mut mgmt)?;
    let records = mkdir(&mgmt.root.join("records"), false)?;
    if opts.path.is_none() {
        let _ = mkdir(parent(&project_dir)?, false)?;
        let _ = mkdir(&project_dir, false)?;
    }
    let ts = now_ms();
    let mut rec = WorkspaceRecord {
        version: 1,
        workspace_id: uid.clone(),
        name: Some(opts.name.clone().unwrap_or_else(|| dir_name.clone())),
        path: dst_path.clone(),
        id: Id(0, [0; 16]),
        project: Some(project_key.clone()),
        repo: src_root.to_path_buf(),
        main_repo: None,
        commit: String::new(),
        branch: None,
        branch_created: false,
        requested_mode: Some(Mode::Lightweight),
        actual_mode: None,
        clone_supported: Some(
            describe(&mgmt.volume)
                .map(|c| c.can_clone())
                .unwrap_or(false),
        ),
        clone_verified: None,
        cloned_bytes: None,
        copied_bytes: None,
        baseline_id: None,
        state: Some(RecordState::Creating),
        directory_created: false,
        workspace_created: false,
        source_ready: false,
        cache_complete: false,
        created_at_ms: Some(ts),
        updated_at_ms: Some(ts),
        last_error: None,
        managed_cache_paths: vec![],
        managed_cache_ids: BTreeMap::new(),
        is_git_repo: false,
        derive_source: Some("directory".into()),
        snapshot_id: None,
        source_path: Some(src_root.to_path_buf()),
        stats_summary: None,
    };
    let _dst_chain = begin_workspace(records.last(), &mut rec, &mgmt.volume, &opts.cancel)?;

    let storage_start = Instant::now();
    let transferred = match transfer_rel_entries(
        engine,
        src_root,
        &dst_path,
        &entries,
        Conflict::Reject,
        opts.hardlink_policy,
        opts.allow_copy,
        false,
        &opts.cancel,
        &mut counts,
        &mut skip_reasons,
        &mut warnings,
    ) {
        Ok(list) => list,
        Err(e) => {
            rec.state = Some(if e.code == "CANCELLED" {
                RecordState::Cancelled
            } else {
                RecordState::Failed
            });
            rec.last_error = Some(RecordError::from(&e));
            rec.updated_at_ms = Some(now_ms());
            save_record(records.last(), &rec, true)?;
            return Err(e);
        }
    };
    timings.storage_ms = storage_start.elapsed().as_millis();

    let verify_start = Instant::now();
    crate::maybe_fail("derive.before_verify", Some(src_root))?;
    let current = collect_plain_dir_entries(src_root, &opts.cancel, &mut vec![])?;
    let post_sig = fingerprint_rel_paths(src_root, &current, &opts.cancel)?;
    timings.verify_ms = verify_start.elapsed().as_millis();
    if post_sig != pre_sig {
        let e = Error::new(
            "SOURCE_CHANGED",
            "verify",
            "派生目录过程中来源目录发生变化，已拒绝将不一致结果标记为成功",
        )
        .at(src_root);
        rec.state = Some(RecordState::Failed);
        rec.last_error = Some(RecordError::from(&e));
        rec.updated_at_ms = Some(now_ms());
        save_record(records.last(), &rec, true)?;
        return Err(e);
    }

    timings.total_ms = total_start.elapsed().as_millis();
    let stats = OperationStats {
        source_path: Some(src_root.to_path_buf()),
        target_path: Some(dst_path.clone()),
        workspace_id: Some(uid.clone()),
        requested_strategy: "generic-cow-directory".into(),
        actual_strategy: "generic-cow-directory".into(),
        scanned_files: entries.len() as u64,
        counts,
        timings,
        skip_reasons,
        fallback_reasons: vec![],
    };
    let clone_supported = describe(&mgmt.volume)
        .map(|c| c.can_clone())
        .unwrap_or(false);
    let actual_mode = derive_actual_mode_str(false, &stats);
    let cloned_bytes = stats.counts.cloned_bytes;
    let copied_bytes = stats.counts.written_bytes;
    rec.actual_mode = Some(derive_record_actual_mode(&stats));
    rec.clone_supported = Some(clone_supported);
    rec.clone_verified = Some(cloned_bytes > 0);
    rec.cloned_bytes = Some(cloned_bytes);
    rec.copied_bytes = Some(copied_bytes);
    rec.branch_created = opts.new_branch.is_some();
    rec.workspace_created = true;
    rec.source_ready = true;
    rec.cache_complete = true;
    rec.state = Some(RecordState::Ready);
    rec.stats_summary = Some(stats.clone());
    rec.updated_at_ms = Some(now_ms());
    save_record(records.last(), &rec, true)?;

    Ok(DeriveReport {
        workspace_id: uid,
        name: opts.name.clone().unwrap_or(dir_name),
        path: dst_path,
        project: project_key,
        source_path: src_root.to_path_buf(),
        is_git_repo: false,
        commit: None,
        branch: None,
        derive_source: "directory",
        snapshot_id: None,
        management: mgmt,
        dry_run: false,
        directory_created: true,
        workspace_created: true,
        source_ready: true,
        requested_mode: Mode::Lightweight,
        actual_mode,
        clone_supported,
        clone_verified: Some(cloned_bytes > 0),
        cloned_bytes,
        copied_bytes,
        git_cow_files: 0,
        inherited_entries: transferred,
        stats,
        warnings,
    })
}

/// 从已保存的 Snapshot 派生新工作空间（共享读锁 + 完整性校验 + 原始只读属性恢复）。
fn derive_from_snapshot(
    engine: &Engine,
    opts: &DeriveOptions,
    src_norm: &Path,
    maybe_repo: Option<&RepoRef>,
    target: &str,
    verify_mode: VerifyMode,
    total_start: Instant,
) -> Result<DeriveReport> {
    let mut timings = StageTimings::default();
    let anchor = maybe_repo.map_or(src_norm, |r| r.main.as_path());
    let mut mgmt = layout(anchor, None)?;
    let project_filter = maybe_repo.map(|r| r.key.as_str());

    let verify_start = Instant::now();
    let resolved = snapshot::resolve_and_lock_snapshot(
        &mgmt,
        project_filter,
        target,
        verify_mode,
        &opts.cancel,
    )?;
    timings.verify_ms = verify_start.elapsed().as_millis();

    let manifest = &resolved.manifest;
    let mut warnings = resolved.warnings.clone();

    let uid = operation_id();
    let short = &digest(&uid)[..12];
    let label = opts.name.as_deref().unwrap_or(&manifest.name);
    name(label)?;
    let dir_name = format!("{label}-{short}");
    name(&dir_name)?;
    let project_dir = mgmt.root.join("workspaces").join(&manifest.project);
    let dst_path = if let Some(p) = &opts.path {
        local(p)?
    } else {
        project_dir.join(&dir_name)
    };

    // 目标路径安全预检（防路径越界、嵌套重叠与非法入口名）
    if opts.path.is_some() {
        if leaf(&dst_path)?.eq_ignore_ascii_case(crate::MOUNT_NAME)
            || leaf(&dst_path)?.eq_ignore_ascii_case(".git")
        {
            return Err(unsafe_path("受管入口名称不能作为工作空间"));
        }
        if overlaps(&dst_path, &manifest.path)
            || overlaps(&dst_path, &manifest.source_workspace)
            || manifest
                .main_repo
                .as_deref()
                .is_some_and(|m| overlaps(&dst_path, m))
            || (overlaps(&dst_path, &mgmt.root) && parent(&dst_path)? != project_dir)
        {
            return Err(unsafe_path("显式路径与快照、来源、主仓或管理根重叠"));
        }
        destination_parent(&dst_path, &mgmt.volume, false)?;
    } else if let Ok(pin) = Chain::open(&project_dir) {
        outside_worktree(&pin, &dst_path)?;
        absent(pin.last(), &dir_name)?;
    }

    if opts.dry_run {
        timings.total_ms = total_start.elapsed().as_millis();
        let stats = OperationStats {
            source_path: Some(manifest.path.clone()),
            target_path: Some(dst_path.clone()),
            workspace_id: Some(uid.clone()),
            requested_strategy: "snapshot-derive".into(),
            actual_strategy: "snapshot-derive".into(),
            scanned_files: manifest.file_count,
            counts: manifest.storage_stats.clone(),
            timings,
            skip_reasons: vec![],
            fallback_reasons: vec![],
        };
        let clone_supported = describe(&mgmt.volume)
            .map(|c| c.can_clone())
            .unwrap_or(false);
        let actual_mode = derive_actual_mode_str(true, &stats);
        let cloned_bytes = stats.counts.cloned_bytes;
        let copied_bytes = stats.counts.written_bytes;
        return Ok(DeriveReport {
            workspace_id: uid,
            name: opts.name.clone().unwrap_or(dir_name),
            path: dst_path,
            project: manifest.project.clone(),
            source_path: manifest.path.clone(),
            is_git_repo: manifest.is_git_repo,
            commit: manifest.source_commit.clone(),
            branch: opts.branch.clone().or_else(|| opts.new_branch.clone()),
            derive_source: "snapshot",
            snapshot_id: Some(manifest.snapshot_id.clone()),
            management: mgmt,
            dry_run: true,
            directory_created: false,
            workspace_created: false,
            source_ready: false,
            requested_mode: Mode::Lightweight,
            actual_mode,
            clone_supported,
            clone_verified: None,
            cloned_bytes,
            copied_bytes,
            git_cow_files: 0,
            inherited_entries: vec![],
            stats,
            warnings,
        });
    }

    let _ws_lock = WorkspaceLock::try_acquire(&uid)?
        .ok_or_else(|| Error::new("WORKSPACE_IN_USE", "lock", "工作空间标识正被其他操作占用"))?;
    let _root = initialize(&mut mgmt)?;
    let records = mkdir(&mgmt.root.join("records"), false)?;
    if opts.path.is_none() {
        let _ = mkdir(parent(&project_dir)?, false)?;
        let _ = mkdir(&project_dir, false)?;
    }
    let ts = now_ms();
    let mut rec = WorkspaceRecord {
        version: 1,
        workspace_id: uid.clone(),
        name: Some(opts.name.clone().unwrap_or_else(|| dir_name.clone())),
        path: dst_path.clone(),
        id: Id(0, [0; 16]),
        project: Some(manifest.project.clone()),
        repo: manifest.source_workspace.clone(),
        main_repo: manifest.main_repo.clone(),
        commit: manifest.source_commit.clone().unwrap_or_default(),
        branch: opts.branch.clone().or_else(|| opts.new_branch.clone()),
        branch_created: false,
        requested_mode: Some(Mode::Lightweight),
        actual_mode: None,
        clone_supported: Some(
            describe(&mgmt.volume)
                .map(|c| c.can_clone())
                .unwrap_or(false),
        ),
        clone_verified: None,
        cloned_bytes: None,
        copied_bytes: None,
        baseline_id: None,
        state: Some(RecordState::Creating),
        directory_created: false,
        workspace_created: false,
        source_ready: false,
        cache_complete: false,
        created_at_ms: Some(ts),
        updated_at_ms: Some(ts),
        last_error: None,
        managed_cache_paths: vec![],
        managed_cache_ids: BTreeMap::new(),
        is_git_repo: manifest.is_git_repo,
        derive_source: Some("snapshot".into()),
        snapshot_id: Some(manifest.snapshot_id.clone()),
        source_path: Some(manifest.path.clone()),
        stats_summary: None,
    };
    let _dst_chain = begin_workspace(records.last(), &mut rec, &mgmt.volume, &opts.cancel)?;
    let dst_id = rec.id.clone();

    let mut workspace_created = false;
    let exec_result = (|| -> Result<Counts> {
        if manifest.is_git_repo {
            let main_repo = manifest
                .main_repo
                .as_deref()
                .ok_or_else(|| Error::new("GIT_ERROR", "snapshot", "Git 快照缺少主仓路径记录"))?;
            let commit = manifest
                .source_commit
                .as_deref()
                .ok_or_else(|| Error::new("GIT_ERROR", "snapshot", "Git 快照缺少源提交记录"))?;
            let git_start = Instant::now();
            git::worktree_add_no_checkout(
                main_repo,
                &dst_path,
                commit,
                opts.branch.as_deref(),
                opts.new_branch.as_deref(),
            )?;
            timings.git_ms = git_start.elapsed().as_millis();
            workspace_created = true;
            rec.branch_created = opts.new_branch.is_some();
            rec.workspace_created = true;
            rec.updated_at_ms = Some(now_ms());
            save_record(records.last(), &rec, true)?;
        }
        let mat = snapshot::materialize_to_dir(
            engine,
            &resolved,
            &dst_path,
            &dst_id,
            opts.allow_copy,
            &opts.cancel,
        )?;
        timings.storage_ms = mat.transfer_ms as u128;
        warnings.extend(mat.warnings);
        if manifest.is_git_repo {
            git::refresh_index(&dst_path)?;
        }
        Ok(mat.counts)
    })();

    let counts = match exec_result {
        Ok(c) => c,
        Err(e) => {
            rec.workspace_created = workspace_created;
            rec.state = Some(if e.code == "CANCELLED" {
                RecordState::Cancelled
            } else {
                RecordState::Failed
            });
            rec.last_error = Some(RecordError::from(&e));
            rec.updated_at_ms = Some(now_ms());
            save_record(records.last(), &rec, true)?;
            return Err(e);
        }
    };

    timings.total_ms = total_start.elapsed().as_millis();
    let stats = OperationStats {
        source_path: Some(manifest.path.clone()),
        target_path: Some(dst_path.clone()),
        workspace_id: Some(uid.clone()),
        requested_strategy: "snapshot-derive".into(),
        actual_strategy: "snapshot-derive".into(),
        scanned_files: manifest.file_count,
        counts,
        timings,
        skip_reasons: vec![],
        fallback_reasons: vec![],
    };
    let clone_supported = describe(&mgmt.volume)
        .map(|c| c.can_clone())
        .unwrap_or(false);
    let actual_mode = derive_actual_mode_str(false, &stats);
    let cloned_bytes = stats.counts.cloned_bytes;
    let copied_bytes = stats.counts.written_bytes;
    rec.actual_mode = Some(derive_record_actual_mode(&stats));
    rec.clone_supported = Some(clone_supported);
    rec.clone_verified = Some(cloned_bytes > 0);
    rec.cloned_bytes = Some(cloned_bytes);
    rec.copied_bytes = Some(copied_bytes);
    rec.branch_created = opts.new_branch.is_some();
    rec.workspace_created = true;
    rec.source_ready = true;
    rec.cache_complete = true;
    rec.state = Some(RecordState::Ready);
    rec.stats_summary = Some(stats.clone());
    rec.updated_at_ms = Some(now_ms());
    save_record(records.last(), &rec, true)?;

    Ok(DeriveReport {
        workspace_id: uid,
        name: opts.name.clone().unwrap_or(dir_name),
        path: dst_path,
        project: manifest.project.clone(),
        source_path: manifest.path.clone(),
        is_git_repo: manifest.is_git_repo,
        commit: manifest.source_commit.clone(),
        branch: opts.branch.clone().or_else(|| opts.new_branch.clone()),
        derive_source: "snapshot",
        snapshot_id: Some(manifest.snapshot_id.clone()),
        management: mgmt,
        dry_run: false,
        directory_created: true,
        workspace_created: true,
        source_ready: true,
        requested_mode: Mode::Lightweight,
        actual_mode,
        clone_supported,
        clone_verified: Some(cloned_bytes > 0),
        cloned_bytes,
        copied_bytes,
        git_cow_files: 0,
        inherited_entries: vec![],
        stats,
        warnings,
    })
}

mod apply;
pub use apply::apply_state_to_worktree;
pub(in crate::workspace) use apply::recover_apply_intents;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn planned_parent_does_not_create_or_confuse_siblings() {
        let t = tempfile::tempdir().unwrap();
        let source = t.path().join("src");
        std::fs::create_dir(&source).unwrap();
        let dst = t.path().join("a/b/new");
        let root_chain = Chain::open(t.path()).unwrap();
        let sandbox_id = id(root_chain.last()).unwrap();
        let volume = capabilities(root_chain.last()).unwrap().volume;
        destination_parent_until(&dst, &volume, false, Some(&sandbox_id)).unwrap();
        assert!(!t.path().join("a").exists());
        destination_parent_until(&dst, &volume, true, Some(&sandbox_id)).unwrap();
        assert!(dst.parent().unwrap().exists());
        assert!(!dst.exists());

        // 沙箱内祖先目录出现 `.git` 时仍必须按工作树嵌入拦截。
        std::fs::create_dir(t.path().join("a/.git")).unwrap();
        let nested_err = destination_parent_until(
            &t.path().join("a/b/other"),
            &volume,
            false,
            Some(&sandbox_id),
        )
        .err()
        .expect("沙箱内 .git 祖先应被拦截");
        assert_eq!(nested_err.code, "PATH_UNSAFE");
    }
    #[test]
    fn concurrent_target_creation_survives_publication_and_transfer_failures() {
        let t = tempfile::tempdir().unwrap();
        let src = t.path().join("src");
        let dst = t.path().join("dst");
        for p in [&src, &dst] {
            std::fs::create_dir(p).unwrap();
        }
        std::fs::write(src.join("file"), b"source").unwrap();
        let run = || {
            transfer_rel_entries(
                &Engine::new(),
                &src,
                &dst,
                &["file".into()],
                Conflict::SkipExisting(None),
                HardlinkPolicy::Reject,
                true,
                false,
                &CancelToken::default(),
                &mut Counts::default(),
                &mut vec![],
                &mut vec![],
            )
        };
        for fault in [fault::FaultKind::DiskFull, fault::FaultKind::AccessDenied] {
            let guard = fault::once("batch.before_transfer", fault);
            assert!(run().is_err());
            assert_eq!(guard.hit_count(), 1);
            assert!(!dst.join("file").exists());
        }
        let path = dst.join("file");
        let race = path.clone();
        let _guard = fault::with_hook("batch.before_transfer", move |_| {
            std::fs::write(&race, b"concurrent").unwrap();
            None
        });
        assert!(run().is_err());
        assert_eq!(
            Sha256::digest(std::fs::read(path).unwrap()),
            Sha256::digest(b"concurrent")
        );
    }
    #[test]
    fn nested_transfer_preserves_existing_bytes_and_skips_secrets() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("source");
        let dst = tmp.path().join("target");
        std::fs::create_dir_all(src.join("out/a/b/.ssh")).unwrap();
        for name in [
            "out/a/b/.ssh/config",
            "out/a/b/.env.local",
            "out/a/b/client.pem",
            "out/a/b/ok",
            "existing",
        ] {
            std::fs::write(src.join(name), b"source").unwrap();
        }
        let run = |dry| {
            transfer_rel_entries(
                &Engine::new(),
                &src,
                &dst,
                &["out".into(), "existing".into()],
                if dry {
                    Conflict::Reject
                } else {
                    Conflict::SkipExisting(None)
                },
                HardlinkPolicy::Reject,
                true,
                dry,
                &CancelToken::default(),
                &mut Counts::default(),
                &mut vec![],
                &mut vec![],
            )
        };
        run(true).unwrap();
        assert!(!dst.exists());
        std::fs::create_dir(&dst).unwrap();
        let existing = dst.join("existing");
        std::fs::write(&existing, b"user").unwrap();
        let hash = || Sha256::digest(std::fs::read(&existing).unwrap());
        let before = hash();
        run(false).unwrap();
        assert_eq!(hash(), before);
        assert_eq!(std::fs::read(&existing).unwrap(), b"user");
        assert_eq!(std::fs::read(dst.join("out/a/b/ok")).unwrap(), b"source");
        assert_eq!(std::fs::read_dir(dst.join("out/a/b")).unwrap().count(), 1);
        assert!(target_conflict(&dst, "existing/child").unwrap());
    }
    #[test]
    fn recursive_fingerprint_detects_changes() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let dir = root.join("tree/a/b");
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("item");
        std::fs::write(&file, b"old").unwrap();
        let sig =
            || fingerprint_rel_paths(root, &["tree".into()], &CancelToken::default()).unwrap();
        let mut prev = sig();
        let mut changed = || {
            let next = sig();
            assert_ne!(prev, next);
            prev = next;
        };
        // Windows 文件系统时间戳按系统时钟滴答更新（约 15.6ms），等待跨过一个滴答以稳定验证元数据指纹
        std::thread::sleep(std::time::Duration::from_millis(25));
        std::fs::write(&file, b"new").unwrap();
        changed();
        std::fs::rename(&file, dir.join("old")).unwrap();
        changed();
        // Windows 文件系统时间戳按系统时钟滴答更新（约 15.6ms），等待跨过一个滴答以稳定验证元数据指纹
        std::thread::sleep(std::time::Duration::from_millis(25));
        std::fs::write(&file, b"new").unwrap();
        changed();
        std::fs::remove_file(&file).unwrap();
        changed();
    }
    #[test]
    fn staged_path_missing_on_disk_is_protected() {
        let tmp = tempfile::tempdir().unwrap();
        let r = tmp.path();
        git::git(r, &["init"]).unwrap();
        git::git(
            r,
            &[
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.org",
                "commit",
                "--allow-empty",
                "-m",
                "base",
            ],
        )
        .unwrap();
        std::fs::write(r.join("staged"), b"index").unwrap();
        git::git(r, &["add", "staged"]).unwrap();
        std::fs::remove_file(r.join("staged")).unwrap();
        assert!(conflicts_with_tracked(
            "STAGED",
            &protected_paths(r).unwrap()
        ));
    }
    #[test]
    fn sensitive_path_detection_blocks_secrets_and_git() {
        assert!(excluded_extra(Path::new(".git")));
        assert!(excluded_extra(Path::new(".git/config")));
        assert!(excluded_extra(Path::new(".env")));
        assert!(excluded_extra(Path::new("sub/.env.local")));
        assert!(excluded_extra(Path::new("certs/server.pem")));
        assert!(excluded_extra(Path::new("keys/id_ed25519")));
        assert!(excluded_extra(Path::new(".ssh/config")));
        assert!(!excluded_extra(Path::new("src/main.rs")));
        assert!(!excluded_extra(Path::new("assets/logo.png")));
    }

    #[test]
    fn tracked_conflict_catches_exact_ancestor_and_descendant() {
        let tracked = TrackedPathIndex::from_paths(["src/main.rs", "assets/hero.png"]);
        assert!(conflicts_with_tracked("src/main.rs", &tracked));
        assert!(conflicts_with_tracked("SRC/MAIN.RS", &tracked));
        assert!(conflicts_with_tracked("src", &tracked));
        assert!(conflicts_with_tracked("src/main.rs/extra", &tracked));
        assert!(!conflicts_with_tracked("target", &tracked));
        assert!(!conflicts_with_tracked("assets-cache/hero.png", &tracked));
    }

    #[test]
    fn non_git_directory_rejects_ref_source() {
        let err = validate_source_for_repo(
            false,
            &DeriveSource::Ref {
                rev: "HEAD".to_owned(),
            },
        )
        .unwrap_err();
        assert_eq!(err.code, "INVALID_ARGUMENT");
        assert!(
            validate_source_for_repo(
                false,
                &DeriveSource::Current {
                    include_untracked: true,
                    inherit_ignored: InheritIgnoredPolicy::None,
                    allow_staged_flatten: false,
                },
            )
            .is_ok()
        );
    }

    #[test]
    fn explicit_inherit_paths_rejects_sensitive_and_tracked_conflict() {
        let tracked = TrackedPathIndex::from_paths(["src/lib.rs"]);
        let mut out = vec![];
        let mut skips = vec![];

        let err = collect_ignored_candidates(
            &InheritIgnoredPolicy::Paths(vec![".env.local".into()]),
            &[],
            &tracked,
            &mut out,
            &mut skips,
        )
        .unwrap_err();
        assert_eq!(err.code, "PATH_UNSAFE");

        let err2 = collect_ignored_candidates(
            &InheritIgnoredPolicy::Paths(vec!["src".into()]),
            &[],
            &tracked,
            &mut out,
            &mut skips,
        )
        .unwrap_err();
        assert_eq!(err2.code, "PATH_UNSAFE");
    }

    #[test]
    fn safe_default_skips_sensitive_and_records_reason() {
        let tracked = TrackedPathIndex::default();
        let ignored = vec![".env".into(), "certs/a.pem".into(), "dist/app.js".into()];
        let mut out = vec![];
        let mut skips = vec![];
        collect_ignored_candidates(
            &InheritIgnoredPolicy::SafeDefault,
            &ignored,
            &tracked,
            &mut out,
            &mut skips,
        )
        .unwrap();
        assert_eq!(out, vec!["dist/app.js"]);
        assert_eq!(skips.len(), 1);
        assert_eq!(skips[0].reason, "sensitive-file");
        assert_eq!(skips[0].count, 2);
    }

    #[test]
    fn mode_contract_never_reports_lightweight_without_real_block_cloning() {
        // 1) 纯 Git Worktree（零克隆、零复制）
        let mut st = OperationStats {
            actual_strategy: "git-worktree".into(),
            ..Default::default()
        };
        assert_eq!(derive_actual_mode_str(true, &st), "planned");
        assert_eq!(derive_actual_mode_str(false, &st), "standard");
        assert_eq!(derive_record_actual_mode(&st), Mode::Standard);

        // 2) 全量物理复制（例如小文件或 --allow-copy，cloned_bytes == 0, written_bytes > 0）
        st.actual_strategy = "generic-cow-directory".into();
        st.counts.written_bytes = 4096;
        st.counts.cloned_bytes = 0;
        assert_eq!(derive_actual_mode_str(false, &st), "cached-copy");
        assert_eq!(derive_record_actual_mode(&st), Mode::CachedCopy);

        // 3) 仅真实发生块克隆（cloned_bytes > 0）才报告 lightweight
        st.counts.cloned_bytes = 65536;
        assert_eq!(derive_actual_mode_str(false, &st), "lightweight");
        assert_eq!(derive_record_actual_mode(&st), Mode::Lightweight);
    }
}
