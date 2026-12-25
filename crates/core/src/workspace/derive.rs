//! 技术栈无关、无配置、无 Baseline 前置条件的通用工作空间派生引擎。
//!
//! 支持：
//! - Git 仓库按指定版本派生（`DeriveSource::Ref`，原生 Git 检出 + 严格等价大文件 COW 优化）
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
    mkdir, outside_worktree, overlaps, parent, relative, same, snapshot, volume_of,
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
    pub git_cow_files: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub inherited_entries: Vec<String>,
    pub stats: OperationStats,
    pub warnings: Vec<String>,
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
    pub applied_entries: Vec<String>,
    pub stats: OperationStats,
    pub warnings: Vec<String>,
}

/// 内置敏感文件/目录判定：严禁静默带入工作空间或快照。
pub(crate) fn is_sensitive_path(p: &Path) -> bool {
    for part in p.iter() {
        let n = part.to_string_lossy().to_ascii_lowercase();
        if n == ".git"
            || n.starts_with(".env")
            || matches!(
                n.as_str(),
                ".npmrc"
                    | ".netrc"
                    | ".git-credentials"
                    | "credentials"
                    | "credentials.toml"
                    | "id_rsa"
                    | "id_dsa"
                    | "id_ecdsa"
                    | "id_ed25519"
                    | ".ssh"
                    | ".aws"
            )
            || [".pem", ".key", ".pfx", ".p12", ".p8", ".jks", ".keystore"]
                .iter()
                .any(|ext| n.ends_with(ext))
        {
            return true;
        }
    }
    false
}

/// 检查相对路径是否与 Git 跟踪文件、或其祖先/子孙路径冲突。
fn conflicts_with_tracked(rel: &str, tracked_lower: &HashSet<String>) -> bool {
    let norm = normalize_rel_path(rel).to_ascii_lowercase();
    if norm.is_empty() {
        return true;
    }
    if tracked_lower.contains(&norm) {
        return true;
    }
    // 检查 rel 是否是某个跟踪文件的祖先目录
    let prefix = format!("{norm}/");
    if tracked_lower.iter().any(|t| t.starts_with(&prefix)) {
        return true;
    }
    // 检查 rel 的某个祖先是否是跟踪文件
    for (idx, _) in norm.match_indices('/') {
        if tracked_lower.contains(&norm[..idx]) {
            return true;
        }
    }
    false
}

/// 计算单文件或目录浅层稳定性指纹，用于采集前后复核来源未发生并发变更。
fn fingerprint_rel_paths(
    root: &Path,
    rel_paths: &[String],
    cancel: &CancelToken,
) -> Result<String> {
    let mut hasher = Sha256::new();
    let mut sorted: Vec<&str> = rel_paths.iter().map(String::as_str).collect();
    sorted.sort();
    for rel in sorted {
        cancel.check()?;
        let norm = normalize_rel_path(rel);
        if norm.is_empty() {
            continue;
        }
        let full = root.join(&norm);
        let chain = match Chain::open(&full) {
            Ok(c) => c,
            Err(e) if is_not_found(&e) => {
                hasher.update(format!("{norm}:missing\n").as_bytes());
                continue;
            }
            Err(e) => return Err(e),
        };
        let obj_id = id(chain.last())?;
        let meta = chain.last().metadata()?;
        let is_dir = meta.is_dir();
        let len = meta.len();
        hasher.update(format!("{norm}:{obj_id:?}:{is_dir}:{len}\n").as_bytes());
        if is_dir {
            // 仅采集直接子项列表与顶层文件长度/身份以快速检测目录级变更
            let mut children = names(chain.last(), cancel)?;
            children.sort();
            hasher.update(format!("children={}\n", children.len()).as_bytes());
            for child_name in children.iter().take(256) {
                hasher.update(child_name.as_bytes());
                hasher.update(b"\0");
            }
        }
    }
    Ok(format!("{:x}", hasher.finalize()))
}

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

/// 筛选严格证明等价的 Git 跟踪大文件候选集合。
///
/// 必须同时满足：
/// 1. 仓库未启用 sparse-checkout；
/// 2. 目标提交与源工作树 HEAD 中该路径的 mode（仅 100644/100755）与 blob OID 完全一致；
/// 3. 源工作树该路径无任何未提交修改/冲突/删除；
/// 4. Index 标志为正常 'H'（排除 assume-unchanged / skip-worktree / unmerged）；
/// 5. `git check-attr` 证明无 filter/LFS/text/eol/ident/encoding 内容转换；
/// 6. 源磁盘文件为普通单文件、非链接、长度 `>= threshold`。
fn select_strict_git_cow_candidates(
    repo_ref: &RepoRef,
    target_oid: &str,
    threshold: u64,
    cancel: &CancelToken,
) -> Result<Vec<String>> {
    cancel.check()?;
    if threshold == u64::MAX || git::is_sparse_checkout(&repo_ref.path)? {
        return Ok(vec![]);
    }
    let src_head = git::resolve(&repo_ref.path, "HEAD")?;
    let target_entries = git::list_tree_entries(&repo_ref.path, target_oid)?;
    let src_entries = if src_head == target_oid {
        target_entries.clone()
    } else {
        git::list_tree_entries(&repo_ref.path, &src_head)?
    };
    let src_map: BTreeMap<&str, (&str, &str)> = src_entries
        .iter()
        .map(|e| (e.path.as_str(), (e.mode.as_str(), e.oid.as_str())))
        .collect();

    let status = git::preflight_detailed_status(&repo_ref.path)?;
    if status.has_conflicts() {
        return Ok(vec![]);
    }
    let normal_index = git::list_normal_index_paths(&repo_ref.path)?;

    let mut pre_candidates = vec![];
    for entry in &target_entries {
        cancel.check()?;
        if entry.mode != "100644" && entry.mode != "100755" {
            continue;
        }
        let Some(&(src_mode, src_oid)) = src_map.get(entry.path.as_str()) else {
            continue;
        };
        if src_mode != entry.mode || src_oid != entry.oid {
            continue;
        }
        if status.is_tracked_dirty(&entry.path) || !normal_index.contains(&entry.path) {
            continue;
        }
        if is_sensitive_path(Path::new(&entry.path)) {
            continue;
        }
        let disk_path = repo_ref.path.join(&entry.path);
        let Ok(chain) = Chain::open(&disk_path) else {
            continue;
        };
        let Ok(meta) = chain.last().metadata() else {
            continue;
        };
        if meta.is_file() && meta.len() >= threshold && is_single_link_regular_file(chain.last()) {
            pre_candidates.push(entry.path.clone());
        }
    }

    if pre_candidates.is_empty() {
        return Ok(vec![]);
    }

    let autocrlf = git::is_autocrlf_enabled(&repo_ref.path)?;
    let attrs_map = git::check_attrs_batch(&repo_ref.path, &pre_candidates)?;
    let mut verified = vec![];
    for path in pre_candidates {
        let verbatim = attrs_map
            .get(&path)
            .is_some_and(|a| a.is_binary_verbatim(autocrlf));
        if verbatim {
            verified.push(path);
        }
    }
    Ok(verified)
}

/// 在目标工作空间内安全删除单个相对路径（用于同步 `--current` 下的工作树未提交删除）。
fn safe_remove_rel_file(dst_root: &Path, rel: &str) -> Result<()> {
    let norm = normalize_rel_path(rel);
    relative(&norm)?;
    let parts: Vec<&str> = norm.split('/').collect();
    if parts.is_empty() {
        return Ok(());
    }
    let root_chain = Chain::open(dst_root)?;
    let mut cur: Option<File> = None;
    for (idx, part) in parts.iter().enumerate() {
        let parent_ref = cur.as_ref().unwrap_or(root_chain.last());
        let is_last = idx + 1 == parts.len();
        let next = if is_last {
            reopen_owned(parent_ref, part)
        } else {
            child(parent_ref, part, None, false)
        };
        match next {
            Ok(f) => {
                reject_link(&f)?;
                if is_last {
                    if f.metadata()?.is_file() {
                        crate::storage::platform::remove(&f)?;
                    }
                    return Ok(());
                }
                cur = Some(f);
            }
            Err(e) if is_not_found(&e) => return Ok(()),
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn clone_mode_for_derive(allow_copy: bool) -> CloneMode {
    if allow_copy {
        CloneMode::Auto
    } else {
        CloneMode::Clone
    }
}

/// 执行批量相对路径从 `src_root` 到 `dst_root` 的安全派生（进程内单次 probe + 线程池批量 COW/小文件复制）。
#[allow(clippy::too_many_arguments)]
fn transfer_rel_entries(
    engine: &Engine,
    src_root: &Path,
    dst_root: &Path,
    rel_paths: &[String],
    hardlink_policy: HardlinkPolicy,
    allow_copy: bool,
    dry_run: bool,
    cancel: &CancelToken,
    counts: &mut Counts,
    skip_reasons: &mut Vec<ReasonCount>,
    warnings: &mut Vec<String>,
) -> Result<Vec<String>> {
    if rel_paths.is_empty() {
        return Ok(vec![]);
    }
    let mut batch_entries = Vec::with_capacity(rel_paths.len());
    let mut transferred = Vec::with_capacity(rel_paths.len());
    for rel in rel_paths {
        cancel.check()?;
        let norm = normalize_rel_path(rel);
        if norm.is_empty() {
            continue;
        }
        if is_sensitive_path(Path::new(&norm)) {
            record_skip_reason(skip_reasons, "sensitive-file", &norm);
            continue;
        }
        relative(&norm)?;
        let src = src_root.join(&norm);
        let chain = match Chain::open(&src) {
            Ok(c) => c,
            Err(e) if is_not_found(&e) => continue,
            Err(e) => return Err(e),
        };
        let kind = if chain.last().metadata()?.is_dir() {
            BatchEntryKind::Directory
        } else {
            BatchEntryKind::File
        };
        let rel_buf = PathBuf::from(&norm);
        batch_entries.push(BatchEntry {
            src_rel: rel_buf.clone(),
            dst_rel: rel_buf,
            kind,
        });
        transferred.push(norm);
    }
    if batch_entries.is_empty() {
        return Ok(vec![]);
    }
    let opts = BatchOptions {
        mode: clone_mode_for_derive(allow_copy),
        hardlink_policy,
        allow_internal_junctions: true,
        min_clone_bytes: None,
        collect_readonly_paths: false,
        cancel: cancel.clone(),
    };
    if dry_run {
        // 预览阶段目标目录或其项目子目录可能尚未创建，沿目标祖先链寻找首个已存在且不与源重叠的目录做同卷探测。
        let probe_dst = dst_root
            .ancestors()
            .find(|anc| anc.exists() && !overlaps(anc, src_root))
            .ok_or_else(|| unsafe_path("无法找到与来源不重叠的目标卷探测路径").at(dst_root))?;
        let plan = engine.plan_batch(src_root, probe_dst, &batch_entries, &opts)?;
        merge_counts(counts, &plan.planned);
        for sk in plan.skipped {
            record_skip_reason(skip_reasons, &sk.reason, &sk.path.to_string_lossy());
        }
        warnings.extend(plan.warnings);
        return Ok(transferred);
    }
    // 若目标已有旧普通文件（如 --current 覆盖工作树修改），先按句柄安全移除以便重建。
    for entry in &batch_entries {
        if entry.kind == BatchEntryKind::File {
            let _ = safe_remove_rel_file(dst_root, &entry.dst_rel.to_string_lossy());
        }
    }
    let report = engine.execute_batch(src_root, dst_root, &batch_entries, &opts)?;
    merge_counts(counts, &report.actual);
    for sk in report.skipped {
        record_skip_reason(skip_reasons, &sk.reason, &sk.path.to_string_lossy());
    }
    warnings.extend(report.warnings);
    Ok(transferred)
}

fn is_single_link_regular_file(f: &File) -> bool {
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
        FILE_ATTRIBUTE_SPARSE_FILE, GetFileInformationByHandle,
    };
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    let ok = unsafe { GetFileInformationByHandle(HANDLE(f.as_raw_handle()), &mut info).is_ok() };
    if !ok {
        return false;
    }
    let bad_attrs =
        FILE_ATTRIBUTE_DIRECTORY.0 | FILE_ATTRIBUTE_REPARSE_POINT.0 | FILE_ATTRIBUTE_SPARSE_FILE.0;
    info.nNumberOfLinks == 1 && (info.dwFileAttributes & bad_attrs) == 0
}

fn merge_counts(acc: &mut Counts, delta: &Counts) {
    acc.merge(delta);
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
        if is_sensitive_path(Path::new(&entry)) {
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
    if overlaps(path, source_root) {
        return Err(unsafe_path("目标工作空间路径与来源目录重叠"));
    }
    let pin = same(parent(path)?, &info.volume)?;
    absent(pin.last(), leaf(path)?)?;
    outside_worktree(&pin, path)?;
    Ok(pin)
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
    opts.cancel.check()?;
    let total_start = Instant::now();
    let mut timings = StageTimings::default();
    let mut counts = Counts::default();
    let mut skip_reasons = vec![];
    let mut fallback_reasons = vec![];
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
            || overlaps(&dst_path, &mgmt.root) && parent(&dst_path)? != project_dir
        {
            return Err(unsafe_path("显式路径与主仓、工作树或管理根重叠"));
        }
        let pin = same(parent(&dst_path)?, &mgmt.volume)?;
        absent(pin.last(), leaf(&dst_path)?)?;
        outside_worktree(&pin, &dst_path)?;
    } else if let Ok(pin) = Chain::open(&project_dir) {
        outside_worktree(&pin, &dst_path)?;
        absent(pin.last(), &dir_name)?;
    }

    let scan_start = Instant::now();
    let (target_oid, derive_kind_str, overlay_files, deleted_files, pre_sig_paths) = match &opts
        .source
    {
        DeriveSource::Ref { rev } => {
            let oid = if let Some(b) = &opts.branch {
                let b_oid = git::resolve(&repo_ref.path, &format!("refs/heads/{b}"))?;
                if rev != "HEAD" && git::resolve(&repo_ref.path, rev)? != b_oid {
                    return Err(invalid("分支与 --ref 指定的版本冲突"));
                }
                b_oid
            } else {
                git::resolve(&repo_ref.path, rev)?
            };
            // 检查目标树中是否有 Windows 大小写冲突
            let target_entries = git::list_tree_entries(&repo_ref.path, &oid)?;
            let tracked_lower: HashSet<String> = target_entries
                .iter()
                .map(|e| e.path.to_ascii_lowercase())
                .collect();

            let mut extra_inherit = vec![];
            let raw_status = git::preflight_detailed_status(&repo_ref.path)?;
            collect_ignored_candidates(
                &opts.inherit_ignored,
                &raw_status.ignored,
                &tracked_lower,
                &mut extra_inherit,
                &mut skip_reasons,
            )?;
            (oid, "ref", extra_inherit.clone(), vec![], extra_inherit)
        }
        DeriveSource::Current {
            include_untracked,
            inherit_ignored,
            allow_staged_flatten,
        } => {
            let head_oid = git::resolve(&repo_ref.path, "HEAD")?;
            let st = git::preflight_detailed_status(&repo_ref.path)?;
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
            let tracked_lower: HashSet<String> = head_entries
                .iter()
                .map(|e| e.path.to_ascii_lowercase())
                .collect();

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
                    if is_sensitive_path(Path::new(&norm)) {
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
                &tracked_lower,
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
                head_oid,
                "current",
                overlay_vec.clone(),
                deleted.into_iter().collect(),
                overlay_vec,
            )
        }
        DeriveSource::Snapshot { .. } => unreachable!(),
    };

    // 筛选严格证明等价的大文件 COW 候选
    let cow_candidates = select_strict_git_cow_candidates(
        &repo_ref,
        &target_oid,
        opts.large_file_cow_threshold,
        &opts.cancel,
    )?;

    let mut sig_paths = pre_sig_paths;
    sig_paths.extend(cow_candidates.iter().cloned());
    let pre_signature = fingerprint_rel_paths(&repo_ref.path, &sig_paths, &opts.cancel)?;
    let pre_head_oid = git::resolve(&repo_ref.path, "HEAD")?;
    timings.scan_ms = scan_start.elapsed().as_millis();

    let requested_strategy = format!("generic-cow-{derive_kind_str}");
    if opts.dry_run {
        let storage_start = Instant::now();
        let mut planned_entries = vec![];
        planned_entries.extend(transfer_rel_entries(
            engine,
            &repo_ref.path,
            &dst_path,
            &cow_candidates,
            opts.hardlink_policy,
            opts.allow_copy,
            true,
            &opts.cancel,
            &mut counts,
            &mut skip_reasons,
            &mut warnings,
        )?);
        planned_entries.extend(transfer_rel_entries(
            engine,
            &repo_ref.path,
            &dst_path,
            &overlay_files,
            opts.hardlink_policy,
            opts.allow_copy,
            true,
            &opts.cancel,
            &mut counts,
            &mut skip_reasons,
            &mut warnings,
        )?);
        timings.storage_ms = storage_start.elapsed().as_millis();
        timings.total_ms = total_start.elapsed().as_millis();
        let stats = OperationStats {
            source_path: Some(repo_ref.path.clone()),
            target_path: Some(dst_path.clone()),
            workspace_id: Some(uid.clone()),
            requested_strategy: requested_strategy.clone(),
            actual_strategy: requested_strategy,
            scanned_files: (cow_candidates.len() + overlay_files.len()) as u64,
            counts,
            timings,
            skip_reasons,
            fallback_reasons,
        };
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
            git_cow_files: cow_candidates.len() as u64,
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
    let mut git_cow_files = 0u64;
    let mut inherited_entries = vec![];

    let exec_result = (|| -> Result<()> {
        let _root = initialize(&mut mgmt)?;
        opts.cancel.check()?;
        let records = mkdir(&mgmt.root.join("records"), false)?;
        if opts.path.is_none() {
            let _ = mkdir(parent(&project_dir)?, false)?;
            let _ = mkdir(&project_dir, false)?;
        }
        let dst_chain = mkdir(&dst_path, true)?;
        directory_created = true;

        let ts = now_ms();
        let mut rec = WorkspaceRecord {
            version: 1,
            workspace_id: uid.clone(),
            name: Some(opts.name.clone().unwrap_or_else(|| dir_name.clone())),
            path: dst_path.clone(),
            id: id(dst_chain.last())?,
            project: Some(repo_ref.key.clone()),
            repo: repo_ref.path.clone(),
            main_repo: Some(repo_ref.main.clone()),
            commit: target_oid.clone(),
            branch: opts.branch.clone().or_else(|| opts.new_branch.clone()),
            branch_created: opts.new_branch.is_some(),
            requested_mode: Some(Mode::Lightweight),
            actual_mode: Some(Mode::Lightweight),
            baseline_id: None,
            state: Some(RecordState::Creating),
            directory_created: true,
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
        save_record(records.last(), &rec, false)?;
        records_pin = Some(records);
        saved_record = Some(rec.clone());

        // Step 1: Git Worktree 检出（有严格等价大文件时走 --no-checkout + COW + checkout-index）
        let git_start = Instant::now();
        if cow_candidates.is_empty() {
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
            git::git(&repo_ref.path, &args)?;
        } else {
            git::worktree_add_no_checkout(
                &repo_ref.main,
                &dst_path,
                &target_oid,
                opts.branch.as_deref(),
                opts.new_branch.as_deref(),
            )?;
            let storage_part = Instant::now();
            let done = transfer_rel_entries(
                engine,
                &repo_ref.path,
                &dst_path,
                &cow_candidates,
                opts.hardlink_policy,
                opts.allow_copy,
                false,
                &opts.cancel,
                &mut counts,
                &mut skip_reasons,
                &mut warnings,
            )?;
            git_cow_files = done.len() as u64;
            timings.storage_ms += storage_part.elapsed().as_millis();
            git::checkout_index_missing(&dst_path, &done)?;
            git::refresh_index(&dst_path)?;
        }
        workspace_created = true;
        if git::resolve(&dst_path, "HEAD")? != target_oid {
            return Err(
                Error::new("GIT_ERROR", "git", "检出后目标工作树 HEAD 与预期提交不一致")
                    .at(&dst_path),
            );
        }
        if git::preflight_dirty(&dst_path)? {
            return Err(Error::new(
                "GIT_ERROR",
                "git",
                "检出后目标工作树存在意外修改或缺失跟踪文件",
            )
            .at(&dst_path));
        }
        source_ready = true;
        timings.git_ms = git_start.elapsed().as_millis();

        rec.workspace_created = true;
        rec.source_ready = true;
        rec.updated_at_ms = Some(now_ms());
        save_record(records_pin.as_ref().unwrap().last(), &rec, true)?;
        saved_record = Some(rec.clone());

        // Step 2: 应用工作树删除（仅 --current）及覆盖/继承文件
        let storage_start = Instant::now();
        for del in &deleted_files {
            opts.cancel.check()?;
            safe_remove_rel_file(&dst_path, del)?;
        }
        if !overlay_files.is_empty() {
            inherited_entries = transfer_rel_entries(
                engine,
                &repo_ref.path,
                &dst_path,
                &overlay_files,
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

        // Step 3: 源稳定性复核（防止采集过程中来源并发写入导致混合时间点状态）
        let verify_start = Instant::now();
        let post_head_oid = git::resolve(&repo_ref.path, "HEAD")?;
        let post_signature = fingerprint_rel_paths(&repo_ref.path, &sig_paths, &opts.cancel)?;
        timings.verify_ms = verify_start.elapsed().as_millis();
        if post_head_oid != pre_head_oid || post_signature != pre_signature {
            if derive_kind_str == "current" {
                return Err(Error::new(
                    "SOURCE_CHANGED",
                    "verify",
                    "派生当前状态过程中来源工作树发生变化，已拒绝将多时间点混合结果标记为成功",
                )
                .at(&repo_ref.path));
            }
            fallback_reasons.push("来源目录在派生期间变化，部分非跟踪继承数据可能不一致".into());
            warnings.push("来源目录在派生期间发生变化，建议复核非跟踪继承内容".into());
        }

        timings.total_ms = total_start.elapsed().as_millis();
        let stats_summary = OperationStats {
            source_path: Some(repo_ref.path.clone()),
            target_path: Some(dst_path.clone()),
            workspace_id: Some(uid.clone()),
            requested_strategy: requested_strategy.clone(),
            actual_strategy: requested_strategy.clone(),
            scanned_files: (cow_candidates.len() + overlay_files.len()) as u64,
            counts: counts.clone(),
            timings: timings.clone(),
            skip_reasons: skip_reasons.clone(),
            fallback_reasons: fallback_reasons.clone(),
        };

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
            let _ = save_record(records.last(), &rec, true);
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
        actual_strategy: requested_strategy,
        scanned_files: (cow_candidates.len() + overlay_files.len()) as u64,
        counts,
        timings,
        skip_reasons,
        fallback_reasons,
    };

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
        git_cow_files,
        inherited_entries,
        stats,
        warnings,
    })
}

fn collect_ignored_candidates(
    policy: &InheritIgnoredPolicy,
    ignored_from_git: &[String],
    tracked_lower: &HashSet<String>,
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
                if is_sensitive_path(Path::new(&norm)) {
                    record_skip_reason(skip_reasons, "sensitive-file", &norm);
                    continue;
                }
                if conflicts_with_tracked(&norm, tracked_lower) {
                    record_skip_reason(skip_reasons, "tracked-path-conflict", &norm);
                    continue;
                }
                out.push(norm);
            }
            Ok(())
        }
        InheritIgnoredPolicy::Paths(paths) => {
            for raw in paths {
                let norm = normalize_rel_path(raw);
                relative(&norm)?;
                if is_sensitive_path(Path::new(&norm)) {
                    return Err(unsafe_path("显式继承路径包含敏感文件").at(&norm));
                }
                if conflicts_with_tracked(&norm, tracked_lower) {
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
    let dst_chain = mkdir(&dst_path, true)?;
    let ts = now_ms();
    let mut rec = WorkspaceRecord {
        version: 1,
        workspace_id: uid.clone(),
        name: Some(opts.name.clone().unwrap_or_else(|| dir_name.clone())),
        path: dst_path.clone(),
        id: id(dst_chain.last())?,
        project: Some(project_key.clone()),
        repo: src_root.to_path_buf(),
        main_repo: None,
        commit: String::new(),
        branch: None,
        branch_created: false,
        requested_mode: Some(Mode::Lightweight),
        actual_mode: Some(Mode::Lightweight),
        baseline_id: None,
        state: Some(RecordState::Creating),
        directory_created: true,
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
    save_record(records.last(), &rec, false)?;

    let storage_start = Instant::now();
    let transferred = match transfer_rel_entries(
        engine,
        src_root,
        &dst_path,
        &entries,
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
            let _ = save_record(records.last(), &rec, true);
            return Err(e);
        }
    };
    timings.storage_ms = storage_start.elapsed().as_millis();

    let verify_start = Instant::now();
    let post_sig = fingerprint_rel_paths(src_root, &entries, &opts.cancel)?;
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
        let _ = save_record(records.last(), &rec, true);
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
        let pin = same(parent(&dst_path)?, &mgmt.volume)?;
        absent(pin.last(), leaf(&dst_path)?)?;
        outside_worktree(&pin, &dst_path)?;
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
    let dst_chain = mkdir(&dst_path, true)?;
    let dst_id = id(dst_chain.last())?;

    let ts = now_ms();
    let mut rec = WorkspaceRecord {
        version: 1,
        workspace_id: uid.clone(),
        name: Some(opts.name.clone().unwrap_or_else(|| dir_name.clone())),
        path: dst_path.clone(),
        id: dst_id.clone(),
        project: Some(manifest.project.clone()),
        repo: manifest.source_workspace.clone(),
        main_repo: manifest.main_repo.clone(),
        commit: manifest.source_commit.clone().unwrap_or_default(),
        branch: opts.branch.clone().or_else(|| opts.new_branch.clone()),
        branch_created: opts.new_branch.is_some(),
        requested_mode: Some(Mode::Lightweight),
        actual_mode: Some(Mode::Lightweight),
        baseline_id: None,
        state: Some(RecordState::Creating),
        directory_created: true,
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
    save_record(records.last(), &rec, false)?;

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
            let _ = save_record(records.last(), &rec, true);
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
        git_cow_files: 0,
        inherited_entries: vec![],
        stats,
        warnings,
    })
}

/// 向外部工具（如 T3 Code）已创建的同卷 Git Worktree 安全应用状态（支持来源目录或 Snapshot）。
pub fn apply_state_to_worktree(
    engine: &Engine,
    opts: &ExternalApplyOptions,
) -> Result<ExternalApplyReport> {
    opts.cancel.check()?;
    let total_start = Instant::now();
    let op_id = operation_id();
    let (wt_path, wt_chain) = resolve_external_worktree_path(&opts.worktree)?;
    let _wt_id = id(wt_chain.last())?;
    let wt_vol = volume_of(&wt_path)?;
    let repo_ref = RepoRef::load(&wt_path)?;
    same(&repo_ref.main, &wt_vol)?;

    if opts.source.is_some() == opts.snapshot.is_some() {
        return Err(invalid("必须且只能指定 --source 或 --snapshot 其中之一"));
    }

    let mut timings = StageTimings::default();
    let mut counts = Counts::default();
    let mut skip_reasons = vec![];
    let mut warnings = vec![];

    if let Some(snap_target) = &opts.snapshot {
        let mgmt = layout(&repo_ref.main, None)?;
        let verify_start = Instant::now();
        let resolved = snapshot::resolve_and_lock_snapshot(
            &mgmt,
            Some(&repo_ref.key),
            snap_target,
            opts.verify_mode,
            &opts.cancel,
        )?;
        timings.verify_ms = verify_start.elapsed().as_millis();
        warnings.extend(resolved.warnings.clone());
        let snap_id = resolved.manifest.snapshot_id.clone();

        // 外部已有 Worktree 已包含 Git 跟踪源码：只筛选非跟踪、非敏感且目标不存在的条目应用，严禁覆盖跟踪源码。
        let scan_start = Instant::now();
        let target_head = git::resolve(&wt_path, "HEAD")?;
        let target_entries = git::list_tree_entries(&wt_path, &target_head)?;
        let tracked_lower: HashSet<String> = target_entries
            .iter()
            .map(|e| e.path.to_ascii_lowercase())
            .collect();
        let snap_tree = resolved.manifest.path.join("tree");
        let tree_chain = Chain::open(&snap_tree)?;
        let mut candidates = vec![];
        for entry in names(tree_chain.last(), &opts.cancel)? {
            opts.cancel.check()?;
            let norm = normalize_rel_path(&entry);
            if norm.is_empty() {
                continue;
            }
            if is_sensitive_path(Path::new(&norm)) {
                record_skip_reason(&mut skip_reasons, "sensitive-file", &norm);
                continue;
            }
            if conflicts_with_tracked(&norm, &tracked_lower) {
                record_skip_reason(&mut skip_reasons, "tracked-path-conflict", &norm);
                continue;
            }
            if wt_path.join(&norm).exists() {
                record_skip_reason(&mut skip_reasons, "target-already-exists", &norm);
                continue;
            }
            candidates.push(norm);
        }
        candidates.sort();
        timings.scan_ms = scan_start.elapsed().as_millis();

        let storage_start = Instant::now();
        let applied = transfer_rel_entries(
            engine,
            &snap_tree,
            &wt_path,
            &candidates,
            opts.hardlink_policy,
            opts.allow_copy,
            opts.dry_run,
            &opts.cancel,
            &mut counts,
            &mut skip_reasons,
            &mut warnings,
        )?;
        if !opts.dry_run && !applied.is_empty() {
            // 清除 Snapshot 保护只读属性，并恢复落盘条目原有的只读子集。
            let orig_ro: BTreeSet<String> = resolved
                .manifest
                .file_semantics
                .original_readonly_paths
                .iter()
                .map(|p| normalize_rel_path(p).to_ascii_lowercase())
                .collect();
            for entry in &applied {
                let entry_dst = wt_path.join(entry);
                if let Ok(c) = Chain::open(&entry_dst)
                    && let Ok(eid) = id(c.last())
                {
                    if c.last().metadata().is_ok_and(|m| m.is_dir()) {
                        let _ = set_tree_readonly_verified(c.last(), &eid, false, &opts.cancel);
                        let prefix = format!("{}/", entry.to_ascii_lowercase());
                        let subset: BTreeSet<String> = orig_ro
                            .iter()
                            .filter_map(|p| p.strip_prefix(&prefix).map(str::to_owned))
                            .collect();
                        if !subset.is_empty() {
                            let _ = restore_readonly_flags(c.last(), &eid, &subset, &opts.cancel);
                        }
                    } else if !orig_ro.contains(&entry.to_ascii_lowercase())
                        && let Ok(meta) = c.last().metadata()
                    {
                        let mut perms = meta.permissions();
                        #[allow(clippy::permissions_set_readonly_false)]
                        perms.set_readonly(false);
                        let _ = c.last().set_permissions(perms);
                    }
                }
            }
        }
        timings.storage_ms = storage_start.elapsed().as_millis();
        timings.total_ms = total_start.elapsed().as_millis();
        return Ok(ExternalApplyReport {
            operation_id: op_id,
            worktree: wt_path.clone(),
            requested_worktree: opts.worktree.clone(),
            source_kind: "snapshot",
            snapshot_id: Some(snap_id),
            dry_run: opts.dry_run,
            applied_entries: applied,
            stats: OperationStats {
                source_path: Some(resolved.manifest.path.clone()),
                target_path: Some(wt_path),
                workspace_id: None,
                requested_strategy: "external-worktree-snapshot".into(),
                actual_strategy: "external-worktree-snapshot".into(),
                scanned_files: candidates.len() as u64,
                counts,
                timings,
                skip_reasons,
                fallback_reasons: vec![],
            },
            warnings,
        });
    }

    let src_root = local(opts.source.as_ref().unwrap())?;
    same(&src_root, &wt_vol)?;
    if overlaps(&src_root, &wt_path) {
        return Err(unsafe_path("来源路径与目标外部工作树重叠"));
    }

    let scan_start = Instant::now();
    let target_head = git::resolve(&wt_path, "HEAD")?;
    let target_entries = git::list_tree_entries(&wt_path, &target_head)?;
    let tracked_lower: HashSet<String> = target_entries
        .iter()
        .map(|e| e.path.to_ascii_lowercase())
        .collect();
    let src_status = git::preflight_detailed_status(&src_root)?;
    let mut candidates = vec![];
    if opts.include_untracked {
        for f in &src_status.untracked {
            let norm = normalize_rel_path(f);
            if is_sensitive_path(Path::new(&norm)) {
                record_skip_reason(&mut skip_reasons, "sensitive-file", &norm);
            } else if conflicts_with_tracked(&norm, &tracked_lower) {
                record_skip_reason(&mut skip_reasons, "tracked-path-conflict", &norm);
            } else {
                candidates.push(norm);
            }
        }
    }
    collect_ignored_candidates(
        &opts.inherit_ignored,
        &src_status.ignored,
        &tracked_lower,
        &mut candidates,
        &mut skip_reasons,
    )?;
    timings.scan_ms = scan_start.elapsed().as_millis();

    let storage_start = Instant::now();
    let applied = transfer_rel_entries(
        engine,
        &src_root,
        &wt_path,
        &candidates,
        opts.hardlink_policy,
        opts.allow_copy,
        opts.dry_run,
        &opts.cancel,
        &mut counts,
        &mut skip_reasons,
        &mut warnings,
    )?;
    timings.storage_ms = storage_start.elapsed().as_millis();
    timings.total_ms = total_start.elapsed().as_millis();

    Ok(ExternalApplyReport {
        operation_id: op_id,
        worktree: wt_path.clone(),
        requested_worktree: opts.worktree.clone(),
        source_kind: "source",
        snapshot_id: None,
        dry_run: opts.dry_run,
        applied_entries: applied,
        stats: OperationStats {
            source_path: Some(src_root),
            target_path: Some(wt_path),
            workspace_id: None,
            requested_strategy: "external-worktree-inherit".into(),
            actual_strategy: "external-worktree-inherit".into(),
            scanned_files: candidates.len() as u64,
            counts,
            timings,
            skip_reasons,
            fallback_reasons: vec![],
        },
        warnings,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sensitive_path_detection_blocks_secrets_and_git() {
        assert!(is_sensitive_path(Path::new(".git")));
        assert!(is_sensitive_path(Path::new(".git/config")));
        assert!(is_sensitive_path(Path::new(".env")));
        assert!(is_sensitive_path(Path::new("sub/.env.local")));
        assert!(is_sensitive_path(Path::new("certs/server.pem")));
        assert!(is_sensitive_path(Path::new("keys/id_ed25519")));
        assert!(is_sensitive_path(Path::new(".ssh/config")));
        assert!(!is_sensitive_path(Path::new("src/main.rs")));
        assert!(!is_sensitive_path(Path::new("assets/logo.png")));
    }

    #[test]
    fn tracked_conflict_catches_exact_ancestor_and_descendant() {
        let mut tracked = HashSet::new();
        tracked.insert("src/main.rs".to_owned());
        tracked.insert("assets/hero.png".to_owned());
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
        let mut tracked = HashSet::new();
        tracked.insert("src/lib.rs".to_owned());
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
        let tracked = HashSet::new();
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
}
