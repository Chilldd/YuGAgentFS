use super::{
    super::{
        git::{self, RepoRef},
        *,
    },
    record::{load_all_raw_records, path_eq, resolve_scope},
};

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
