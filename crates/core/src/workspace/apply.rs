//! 将受管 Baseline 缓存应用到外部工具（如 T3 Code）已创建的同卷 Git Worktree。
//! 不创建 Git Worktree，不接管外部工作树生命周期，不放宽核心 `Chain::open` 安全边界。
use super::{
    Action, BaselineInfo, BaselineStatus, BuildFacts, CompatibilityStatus, Initialization, Mode,
    Options, Project, Transfer, Workspace,
    baseline::{
        BaselineLock, ResolvedBaseline, baseline_record_file, ensure_baseline_integrity,
        has_entry_path, inspect_baseline, load_all_baselines, read_baseline_record,
        select_baseline, to_resolved, validate_baseline_path,
    },
    digest,
    git::{self, Repo, RepoRef},
    invalid, is_not_found, layout,
    lifecycle::now_ms,
    mkdir, overlaps,
    profiles::{
        self, CacheSource, build_facts, candidate_for_task, check_entry_with_excludes, conflict,
        effective_activities, join, make_entry_filter, parse_full_config, profile_matches_kind,
        resolve_selections, suggest, task_inherit_paths,
    },
    same,
};
use crate::{storage::platform::*, *};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions},
    io::Write,
    os::windows::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};
use windows::{
    Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
        GetDriveTypeW,
    },
    core::HSTRING,
};

#[derive(Clone, Copy, Default, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum BaselineMatch {
    #[default]
    Exact,
    Compatible,
}

#[derive(Clone, Copy, Default, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum MissingPolicy {
    #[default]
    Error,
    Skip,
}

#[derive(Clone, Debug)]
pub struct BaselineApplyOptions {
    pub worktree: PathBuf,
    pub baseline: Option<String>,
    pub mode: Mode,
    pub match_policy: BaselineMatch,
    pub if_missing: MissingPolicy,
    pub tasks: Vec<String>,
    pub trust_config: bool,
    pub allow_copy: bool,
    pub dry_run: bool,
    pub cancel: CancelToken,
    pub progress: Option<fn(Progress)>,
}

impl Default for BaselineApplyOptions {
    fn default() -> Self {
        Self {
            worktree: ".".into(),
            baseline: None,
            mode: Mode::Auto,
            match_policy: BaselineMatch::Exact,
            if_missing: MissingPolicy::Error,
            tasks: vec![],
            trust_config: false,
            allow_copy: false,
            dry_run: false,
            cancel: CancelToken::default(),
            progress: None,
        }
    }
}

#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct BaselineApplyReport {
    pub operation_id: String,
    pub outcome: &'static str,
    pub reason: Option<String>,
    pub repo: PathBuf,
    pub project: String,
    pub worktree: PathBuf,
    pub requested_worktree: PathBuf,
    pub commit: String,
    pub baseline_id: Option<String>,
    pub baseline_commit: Option<String>,
    pub matched_mode: Option<&'static str>,
    pub requested_mode: Mode,
    pub actual_mode: Mode,
    pub management: Initialization,
    pub cache_complete: bool,
    pub preparation_required: bool,
    pub projects: Vec<Project>,
    pub tasks: Vec<String>,
    pub transfers: Vec<Transfer>,
    pub next_actions: Vec<Action>,
    pub warnings: Vec<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
struct ApplyOutputRecord {
    path: String,
    id: Id,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
struct ApplyRecord {
    worktree_id: Id,
    worktree_path: PathBuf,
    project: String,
    commit: String,
    baseline_id: String,
    outputs: Vec<ApplyOutputRecord>,
    completed: bool,
    updated_at_ms: u64,
}

struct ApplyLock {
    _file: File,
    dir: PathBuf,
    name: String,
}

impl Drop for ApplyLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(self.dir.join(&self.name));
    }
}

/// 解析外部 Worktree 路径，在不放宽核心 `Chain::open` 的前提下，
/// 最多允许祖先链中存在恰好 1 处普通目录 Junction（如 T3 Code 重定向到受管 ReFS 卷的目录联接），
/// 解析目标后必须重新通过完整未放松的 `Chain::open` 核验并确认目标目录文件 ID 一致。
pub(super) fn resolve_external_worktree_path(input: &Path) -> Result<(PathBuf, Chain)> {
    let norm = local(input)?;
    match Chain::open(&norm) {
        Ok(chain) => {
            if !chain.last().metadata()?.is_dir() {
                return Err(unsafe_path("目标工作树必须是目录").at(&norm));
            }
            return Ok((norm, chain));
        }
        Err(e) if e.code == "PATH_UNSAFE" => {}
        Err(e) => return Err(e),
    }

    let mut parts = norm.components();
    let drive = parts
        .next()
        .ok_or_else(|| unsafe_path("无盘符").at(&norm))?
        .as_os_str();
    let root = format!("{}\\", drive.to_string_lossy());
    if unsafe { GetDriveTypeW(&HSTRING::from(&root)) } != 3 {
        return Err(unsafe_path("仅允许本地固定卷").at(&norm));
    }
    let root_file = OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES.0)
        .share_mode(3)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0 | FILE_FLAG_OPEN_REPARSE_POINT.0)
        .open(&root)?;
    reject_link(&root_file)?;

    let mut current = root_file;
    let mut cur_path = PathBuf::from(&root);
    let remaining: Vec<String> = parts
        .skip(1)
        .map(|c| {
            c.as_os_str()
                .to_str()
                .map(str::to_owned)
                .ok_or_else(|| unsafe_path("路径编码无效"))
        })
        .collect::<Result<_>>()?;

    let mut resolved_candidate: Option<PathBuf> = None;
    for (idx, part) in remaining.iter().enumerate() {
        cur_path.push(part);
        let next = child(&current, part, None, false).map_err(|e| e.at(&cur_path))?;
        if part.eq_ignore_ascii_case(crate::MOUNT_NAME) {
            current = crate::verified_root(&cur_path, &next)?;
            continue;
        }
        if let Some(target) = read_junction_target(&next)? {
            let mut joined = local(&target)?;
            for tail in &remaining[idx + 1..] {
                joined.push(tail);
            }
            resolved_candidate = Some(local(&joined)?);
            break;
        }
        reject_link(&next).map_err(|e| e.at(&cur_path))?;
        current = next;
    }

    let Some(resolved) = resolved_candidate else {
        return Err(unsafe_path("目标工作树路径未通过安全核验").at(&norm));
    };

    // 目标真实路径必须完整通过未放松的 Chain::open（含受管卷入口核验，绝不再允许任何普通 Junction）
    let resolved_chain = Chain::open(&resolved)?;
    if !resolved_chain.last().metadata()?.is_dir() {
        return Err(unsafe_path("目标工作树必须是目录").at(&resolved));
    }

    // 交叉核验原始输入路径实际打开的目录句柄与解析后的受管目录完全是同一个对象
    let direct_open = OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES.0)
        .share_mode(3)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0)
        .open(&norm)?;
    if id(&direct_open)? != id(resolved_chain.last())?
        || !final_path(&direct_open)?.eq_ignore_ascii_case(&final_path(resolved_chain.last())?)
    {
        return Err(unsafe_path("外部工作树 Junction 指向对象与受管路径不一致").at(&norm));
    }
    Ok((resolved, resolved_chain))
}

fn find_baseline_facts<'a>(
    bl: &'a ResolvedBaseline,
    task: &str,
    full_outputs: &[String],
) -> Vec<&'a BuildFacts> {
    let mut matched = vec![];
    if let Some(f) = bl.build_facts.get(task) {
        matched.push(f);
        return matched;
    }
    for out in full_outputs {
        if let Some(entry) = bl.entries.get(out) {
            for orig_task in &entry.tasks {
                if let Some(f) = bl.build_facts.get(orig_task)
                    && !matched.contains(&f)
                {
                    matched.push(f);
                }
            }
        }
    }
    if matched.is_empty() {
        for f in bl.build_facts.values() {
            if full_outputs
                .iter()
                .any(|out| f.outputs.iter().any(|o| o.eq_ignore_ascii_case(out)))
            {
                matched.push(f);
            }
        }
    }
    matched
}

/// 跨 Commit 严格兼容性校验：
/// 1. 按各技术栈 Profile 独立的 `StackCompatibilityPolicy` 判断是否允许显式跨提交复用（未经验证技术栈默认拒绝）；
/// 2. 每个任务都必须在 Baseline 中存在非空 BuildFacts 且锁文件摘要非空；
/// 3. 平台、锁文件、工作区配置与显式规则必须全部严格为 Eligible（拒绝 Unknown / Rebuild / Blocked）。
fn verify_cross_commit_compatible(
    repo: &Repo,
    projects: &[Project],
    cfg: &[super::profiles::Task],
    tasks: &[String],
    bl: &ResolvedBaseline,
) -> Result<std::result::Result<(), String>> {
    let effective_tasks = if tasks.is_empty() {
        infer_tasks_for_baseline(repo, projects, cfg, bl)?
    } else {
        tasks.to_vec()
    };
    if effective_tasks.is_empty() {
        return Ok(Err("未匹配到可跨提交复用的任务".into()));
    }
    let selections = resolve_selections(projects, cfg, &effective_tasks)?;
    let mut checked_any = false;
    for (task, p, spec) in selections {
        let paths = task_inherit_paths(p, spec);
        let full_outputs: Vec<String> = paths
            .iter()
            .filter(|dir| candidate_for_task(p, dir, repo, spec))
            .map(|dir| join(&p.root, dir))
            .filter(|full| bl.entries.contains_key(full))
            .collect();
        if full_outputs.is_empty() {
            continue;
        }
        checked_any = true;
        let policy = build_facts::stack_compatibility_policy(&p.kind);
        if !policy.allow_explicit_cross_commit {
            return Ok(Err(format!(
                "任务 {task}（{}，策略 {:?}）不支持跨提交自动复用缓存：{}",
                p.kind, policy.default_cross_commit_tier, policy.rationale
            )));
        }
        let bl_facts_list = find_baseline_facts(bl, &task, &full_outputs);
        if bl_facts_list.is_empty() {
            return Ok(Err(format!(
                "任务 {task} 缺少 Baseline 构建事实，拒绝跨提交复用"
            )));
        }
        let target_facts = build_facts::collect_facts(repo, p, spec, &full_outputs)?;
        if target_facts.lock_files.is_empty() {
            return Ok(Err(format!(
                "任务 {task} 缺少受控锁文件摘要，拒绝跨提交复用"
            )));
        }
        let rules: Vec<String> = match spec {
            Some(t) if !t.compatibility.is_empty() => t.compatibility.clone(),
            _ => policy.required_rules,
        };
        for bl_facts in bl_facts_list {
            if bl_facts.lock_files.is_empty() {
                return Ok(Err(format!(
                    "任务 {task} 的 Baseline 缺少锁文件摘要，拒绝跨提交复用"
                )));
            }
            if target_facts.config_digest != bl_facts.config_digest {
                return Ok(Err(format!(
                    "任务 {task} 的 .yug-workspace.toml 已变化，拒绝跨提交复用"
                )));
            }
            if target_facts.workspace_config_digest != bl_facts.workspace_config_digest {
                return Ok(Err(format!(
                    "任务 {task} 的工作区构建配置已变化，拒绝跨提交复用"
                )));
            }
            if target_facts.key_env_vars != bl_facts.key_env_vars {
                return Ok(Err(format!(
                    "任务 {task} 的受控关键构建环境变量已变化，拒绝跨提交复用"
                )));
            }
            let compat = build_facts::evaluate_compatibility(&target_facts, bl_facts, &rules);
            if compat.status != CompatibilityStatus::Eligible {
                return Ok(Err(format!(
                    "任务 {task} 跨提交不兼容：{}",
                    compat.reasons.join("；")
                )));
            }
        }
    }
    if !checked_any {
        return Ok(Err("Baseline 不包含任何可复用的缓存条目".into()));
    }
    Ok(Ok(()))
}

fn infer_tasks_for_baseline(
    repo: &Repo,
    projects: &[Project],
    cfg: &[super::profiles::Task],
    bl: &ResolvedBaseline,
) -> Result<Vec<String>> {
    if resolve_selections(projects, cfg, &bl.tasks).is_ok() {
        let mut t = bl.tasks.clone();
        t.sort();
        t.dedup();
        return Ok(t);
    }
    let mut matched: Vec<String> = projects
        .iter()
        .filter(|p| {
            task_inherit_paths(p, None).iter().any(|dir| {
                candidate_for_task(p, dir, repo, None)
                    && bl
                        .entries
                        .keys()
                        .any(|k| k.eq_ignore_ascii_case(&join(&p.root, dir)))
            })
        })
        .map(|p| p.id.clone())
        .collect();
    matched.sort();
    matched.dedup();
    Ok(matched)
}

#[allow(clippy::too_many_arguments)]
fn resolve_baseline_for_apply(
    mgmt: &Initialization,
    repo: &Repo,
    projects: &[Project],
    cfg: &[super::profiles::Task],
    explicit_tasks: &[String],
    explicit_baseline: Option<&str>,
    match_policy: BaselineMatch,
    expected_paths: &[String],
    required_paths: &[String],
    cancel: &CancelToken,
) -> Result<Option<(ResolvedBaseline, &'static str)>> {
    let root = &mgmt.root;
    let volume = mgmt.volume.as_str();
    let (loaded, errors) = load_all_baselines(root, volume, Some(&repo.key), cancel)?;
    if loaded.is_empty() && explicit_baseline.is_none() {
        if let Some(first_err) = errors.first() {
            let mut e = Error::new(
                "CORRUPT_RECORD",
                "plan",
                format!("检测到损坏的 Baseline 记录：{}", first_err.message),
            );
            if let Some(p) = &first_err.path {
                e = e.at(p);
            }
            return Err(e);
        }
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
            if let Some(target) = explicit_baseline {
                return Err(
                    Error::new("BASELINE_NOT_FOUND", "locate", "未找到匹配的 Baseline").at(target),
                );
            }
            return Ok(None);
        }
        Err(e) => return Err(e),
    };

    if let Some(target) = explicit_baseline {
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
        if fresh_rec.project != repo.key {
            return Err(unsafe_path("指定 Baseline 不属于当前仓库").at(&fresh_rec.path));
        }
        validate_baseline_path(&fresh_rec.path, root, &repo.key)?;
        let fresh_info = inspect_baseline(&fresh_rec, volume, None);
        if fresh_info.status != BaselineStatus::Ready {
            return Err(Error::new(
                "BASELINE_NOT_READY",
                "plan",
                "指定 Baseline 状态不可用，请检查 baseline info 或重新创建",
            )
            .at(&fresh_info.path));
        }
        // 在共享读锁保护下执行深度内容完整性校验（检出同大小同时间戳篡改）。
        let integrity_warnings = ensure_baseline_integrity(&fresh_rec, volume, None, cancel)?;
        let resolved = to_resolved(&fresh_rec, read_lock, integrity_warnings);
        if fresh_rec.commit == repo.oid {
            return Ok(Some((resolved, "exact")));
        }
        if match_policy == BaselineMatch::Exact {
            return Err(Error::new(
                "SOURCE_CHANGED",
                "plan",
                "指定 Baseline 的提交与目标工作树提交不一致（跨提交复用请使用 --match compatible）",
            )
            .at(&fresh_info.path));
        }
        match verify_cross_commit_compatible(repo, projects, cfg, explicit_tasks, &resolved)? {
            Ok(()) => return Ok(Some((resolved, "compatible"))),
            Err(reason) => {
                return Err(Error::new(
                    "INCOMPATIBLE_CACHE",
                    "plan",
                    format!("指定 Baseline 无法跨提交复用：{reason}"),
                )
                .at(&fresh_info.path));
            }
        }
    }

    if expected_paths.is_empty() {
        return Ok(None);
    }

    let rank_candidates = |exact_only: bool| -> Vec<(usize, u64, usize)> {
        let mut ranked = vec![];
        for (idx, item) in loaded.iter().enumerate() {
            if item.info.status != BaselineStatus::Ready {
                continue;
            }
            let same_commit = item.raw.commit == repo.oid;
            if exact_only != same_commit {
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
        ranked
    };

    // 1. 第一梯队：优先同提交精确匹配
    for (_, _, idx) in rank_candidates(true) {
        let cand = &loaded[idx];
        let Some(read_lock) = BaselineLock::try_shared(records_dir.last(), &cand.raw.baseline_id)?
        else {
            continue;
        };
        let fname = baseline_record_file(&cand.raw.baseline_id)?;
        let Ok(fresh_rec) = read_baseline_record(records_dir.last(), &fname) else {
            continue;
        };
        if fresh_rec.project != repo.key
            || validate_baseline_path(&fresh_rec.path, root, &repo.key).is_err()
        {
            continue;
        }
        let fresh_info: BaselineInfo = inspect_baseline(&fresh_rec, volume, None);
        if fresh_info.status != BaselineStatus::Ready || fresh_rec.commit != repo.oid {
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
            return Ok(Some((
                to_resolved(&fresh_rec, read_lock, integrity_warnings),
                "exact",
            )));
        }
    }

    // 2. 第二梯队：仅在 --match compatible 时，按覆盖率和时间顺序筛选锁文件完全一致的跨提交基线
    if match_policy == BaselineMatch::Compatible {
        for (_, _, idx) in rank_candidates(false) {
            let cand = &loaded[idx];
            let Some(read_lock) =
                BaselineLock::try_shared(records_dir.last(), &cand.raw.baseline_id)?
            else {
                continue;
            };
            let fname = baseline_record_file(&cand.raw.baseline_id)?;
            let Ok(fresh_rec) = read_baseline_record(records_dir.last(), &fname) else {
                continue;
            };
            if fresh_rec.project != repo.key
                || validate_baseline_path(&fresh_rec.path, root, &repo.key).is_err()
            {
                continue;
            }
            let fresh_info = inspect_baseline(&fresh_rec, volume, None);
            if fresh_info.status != BaselineStatus::Ready {
                continue;
            }
            if !required_paths
                .iter()
                .all(|req| has_entry_path(&fresh_rec, req))
            {
                continue;
            }
            let resolved = to_resolved(&fresh_rec, read_lock, vec![]);
            if matches!(
                verify_cross_commit_compatible(repo, projects, cfg, explicit_tasks, &resolved)?,
                Ok(())
            ) {
                let integrity_warnings =
                    ensure_baseline_integrity(&fresh_rec, volume, None, cancel)?;
                let mut resolved = resolved;
                resolved.warnings = integrity_warnings;
                return Ok(Some((resolved, "compatible")));
            }
        }
    }

    if let Some(first_err) = errors.first() {
        let mut e = Error::new(
            "CORRUPT_RECORD",
            "plan",
            format!("检测到损坏的 Baseline 记录：{}", first_err.message),
        );
        if let Some(p) = &first_err.path {
            e = e.at(p);
        }
        return Err(e);
    }

    Ok(None)
}

fn verify_external_worktree(wt_path: &Path, wt_id: &Id, repo_ref: &RepoRef) -> Result<()> {
    let top = git::top(wt_path)?;
    if id(Chain::open(&top)?.last())? != *wt_id {
        return Err(
            unsafe_path("baseline apply 必须在外部 Git Worktree 根目录执行，不支持子目录")
                .at(wt_path),
        );
    }
    if id(Chain::open(&repo_ref.main)?.last())? == *wt_id {
        return Err(unsafe_path(
            "baseline apply 仅支持外部 linked Worktree，不能直接对主工作树执行",
        )
        .at(wt_path));
    }
    let worktrees = git::list_worktrees(&repo_ref.main)?;
    let mut registered = false;
    for entry in worktrees {
        if entry.bare {
            continue;
        }
        if let Ok((_, chain)) = resolve_external_worktree_path(&entry.path)
            && id(chain.last()).is_ok_and(|eid| eid == *wt_id)
        {
            registered = true;
            break;
        }
    }
    if !registered {
        return Err(unsafe_path("目标目录不是当前仓库已登记的 Git Worktree").at(wt_path));
    }
    if overlaps(wt_path, &repo_ref.main) {
        return Err(unsafe_path("外部 Worktree 不能与主仓库路径重叠").at(wt_path));
    }
    Ok(())
}

fn apply_record_key(wt_id: &Id) -> String {
    digest(&format!("{wt_id:?}"))
}

fn read_apply_record(records_dir: &File, key: &str) -> Result<Option<ApplyRecord>> {
    let fname = format!("{key}.json");
    match child(records_dir, &fname, None, true) {
        Ok(f) => {
            reject_link(&f)?;
            let rec: ApplyRecord =
                serde_json::from_reader(f).map_err(|_| unsafe_path("apply 记录损坏"))?;
            Ok(Some(rec))
        }
        Err(e) if is_not_found(&e) => Ok(None),
        Err(e) => Err(e),
    }
}

fn write_apply_record(records_dir: &File, key: &str, rec: &ApplyRecord) -> Result<()> {
    let fname = format!("{key}.json");
    let tmp = format!(".tmp-{key}-{}", operation_id());
    let mut f = child(records_dir, &tmp, Some(false), false)?;
    let res = (|| -> Result<()> {
        let data = serde_json::to_vec(rec).map_err(|_| unsafe_path("无法序列化 apply 记录"))?;
        f.write_all(&data)?;
        f.sync_all()?;
        replace(&f, records_dir, &fname)
    })();
    if let Err(e) = res {
        let _ = crate::storage::platform::remove(&f);
        return Err(e);
    }
    Ok(())
}

fn acquire_apply_lock(mgmt: &Initialization, key: &str) -> Result<ApplyLock> {
    let locks_dir = mgmt.root.join("apply-locks");
    let dir_chain = mkdir(&locks_dir, false)?;
    if capabilities(dir_chain.last())?.volume != mgmt.volume {
        return Err(Error::new("VOLUME_MISMATCH", "plan", "apply 锁目录跨卷").at(&locks_dir));
    }
    let fname = format!(".lock-{key}");
    let file = open_lock_file(dir_chain.last(), &fname, true)?;
    if !try_lock_file(&file, true)? {
        return Err(Error::new(
            "FILE_IN_USE",
            "plan",
            "该外部 Worktree 正在执行另一项 baseline apply 操作",
        ));
    }
    Ok(ApplyLock {
        _file: file,
        dir: locks_dir,
        name: fname,
    })
}

fn check_already_applied(
    rec: &ApplyRecord,
    wt_path: &Path,
    wt_id: &Id,
    repo: &Repo,
    baseline_id: &str,
    transfers: &[Transfer],
) -> Result<bool> {
    if !rec.completed
        || rec.worktree_id != *wt_id
        || rec.project != repo.key
        || rec.commit != repo.oid
        || rec.baseline_id != baseline_id
    {
        return Ok(false);
    }
    if rec.outputs.len() != transfers.len() {
        return Ok(false);
    }
    for t in transfers {
        let Some(recorded) = rec
            .outputs
            .iter()
            .find(|o| o.path.eq_ignore_ascii_case(&t.path))
        else {
            return Ok(false);
        };
        let dst = wt_path.join(&t.path);
        let Ok(pin) = Chain::open(&dst) else {
            return Ok(false);
        };
        if !pin.last().metadata().is_ok_and(|m| m.is_dir()) || id(pin.last())? != recorded.id {
            return Ok(false);
        }
    }
    Ok(true)
}

#[allow(clippy::too_many_arguments)]
fn skipped_report(
    op_id: String,
    reason: &str,
    repo_ref: &RepoRef,
    wt_path: PathBuf,
    requested_worktree: PathBuf,
    commit: String,
    o: &BaselineApplyOptions,
    mgmt: Initialization,
    projects: Vec<Project>,
    warnings: Vec<String>,
) -> BaselineApplyReport {
    BaselineApplyReport {
        operation_id: op_id,
        outcome: "skipped",
        reason: Some(reason.into()),
        repo: repo_ref.main.clone(),
        project: repo_ref.key.clone(),
        worktree: wt_path,
        requested_worktree,
        commit,
        baseline_id: None,
        baseline_commit: None,
        matched_mode: None,
        requested_mode: o.mode,
        actual_mode: Mode::Standard,
        management: mgmt,
        cache_complete: false,
        preparation_required: true,
        projects,
        tasks: vec![],
        transfers: vec![],
        next_actions: vec![],
        warnings,
    }
}

pub(super) fn plan_baseline_apply(
    engine: &Engine,
    o: &BaselineApplyOptions,
) -> Result<BaselineApplyReport> {
    run_apply(engine, o, false)
}

pub(super) fn apply_baseline(
    engine: &Engine,
    o: &BaselineApplyOptions,
) -> Result<BaselineApplyReport> {
    let collector = crate::stats::OperationCollector::start("baseline.apply");
    let res = run_apply(engine, o, true);
    collector.finish_result(&res, |c, rep| {
        c.set_operation_id(rep.operation_id.clone());
        c.set_project_key(&rep.project);
        c.set_modes(
            Some(rep.requested_mode.as_str()),
            Some(rep.actual_mode.as_str()),
        );
        let mut logical = 0u64;
        let mut cloned = 0u64;
        let mut written = 0u64;
        for t in &rep.transfers {
            if let Some(a) = &t.actual {
                logical = logical.saturating_add(a.logical_bytes);
                cloned = cloned.saturating_add(a.cloned_bytes);
                written = written.saturating_add(a.written_bytes);
            }
        }
        c.set_bytes(Some(logical), Some(cloned), Some(written));
    });
    res
}

fn run_apply(engine: &Engine, o: &BaselineApplyOptions, run: bool) -> Result<BaselineApplyReport> {
    o.cancel.check()?;
    if o.mode == Mode::Standard {
        return Err(invalid(
            "baseline apply 不能使用 standard 模式，请选择 lightweight、cached-copy 或 auto",
        ));
    }
    let op_id = operation_id();
    let requested_worktree = local(&o.worktree)?;
    let (wt_path, wt_chain) = resolve_external_worktree_path(&o.worktree)?;
    let wt_id = id(wt_chain.last())?;

    let repo_ref = RepoRef::load(&wt_path)?;
    verify_external_worktree(&wt_path, &wt_id, &repo_ref)?;

    let mgmt = layout(&repo_ref.main, None)?;
    same(&wt_path, &mgmt.volume)?;
    if overlaps(&wt_path, &mgmt.root) {
        return Err(unsafe_path("外部 Worktree 不能与受管管理根目录重叠").at(&wt_path));
    }

    let commit = git::resolve(&wt_path, "HEAD")?;
    if !mgmt.initialized {
        if o.if_missing == MissingPolicy::Skip && o.baseline.is_none() {
            return Ok(skipped_report(
                op_id,
                "NO_MATCHING_BASELINE",
                &repo_ref,
                wt_path,
                requested_worktree,
                commit,
                o,
                mgmt,
                vec![],
                vec!["当前卷尚未初始化管理根目录或尚无 Baseline，已跳过缓存恢复".into()],
            ));
        }
        return Err(Error::new(
            "BASELINE_NOT_FOUND",
            "plan",
            "当前卷尚未初始化或无可用 Baseline，请先执行 baseline create",
        ));
    }

    if git::preflight_dirty(&wt_path)? {
        return Err(Error::new(
            "SOURCE_CHANGED",
            "plan",
            "目标外部 Worktree 存在未提交修改，为保护现场拒绝注入缓存",
        )
        .at(&wt_path));
    }

    let repo = Repo::load(&Options {
        repo: wt_path.clone(),
        ..Options::default()
    })?;
    let mut projects = profiles::discover(&repo)?;
    let mut tasks = o.tasks.clone();
    let mut warnings = vec![];
    let parsed = parse_full_config(&repo, o.trust_config, &mut tasks, &mut warnings)?;
    if !parsed.profiles.is_empty() {
        projects.retain(|p| {
            parsed
                .profiles
                .iter()
                .any(|prof| profile_matches_kind(prof, &p.kind))
        });
    }
    let cfg = &parsed.tasks;
    tasks.sort();
    tasks.dedup();

    let effective_allow_copy = o.allow_copy && parsed.storage.allow_data_copy.unwrap_or(true);
    let config_explicit_baseline = parsed.baseline.selection.as_deref() == Some("explicit");
    let effective_baseline = o.baseline.as_deref().or(if config_explicit_baseline {
        parsed.baseline.version.as_deref()
    } else {
        None
    });

    let (expected_paths, required_paths) = if tasks.is_empty() {
        let mut paths = vec![];
        for p in &projects {
            for dir in task_inherit_paths(p, None) {
                if candidate_for_task(p, &dir, &repo, None) {
                    paths.push(join(&p.root, &dir));
                }
            }
        }
        (paths, vec![])
    } else {
        let pre_selections = resolve_selections(&projects, cfg, &tasks)?;
        let mut exp = vec![];
        let mut req = vec![];
        for (_, p, spec) in pre_selections {
            let needed = spec.is_some_and(|t| t.required);
            for dir in task_inherit_paths(p, spec) {
                if candidate_for_task(p, &dir, &repo, spec) {
                    let full = join(&p.root, &dir);
                    if needed {
                        req.push(full.clone());
                    }
                    exp.push(full);
                }
            }
        }
        (exp, req)
    };

    let resolved_opt = if config_explicit_baseline && effective_baseline.is_none() {
        None
    } else {
        resolve_baseline_for_apply(
            &mgmt,
            &repo,
            &projects,
            cfg,
            &tasks,
            effective_baseline,
            o.match_policy,
            &expected_paths,
            &required_paths,
            &o.cancel,
        )?
    };

    let Some((bl, matched_mode)) = resolved_opt else {
        let any_required = !required_paths.is_empty()
            || tasks.iter().any(|t| {
                cfg.iter()
                    .find(|spec| spec.id == *t)
                    .is_some_and(|spec| spec.required)
            });
        if o.if_missing == MissingPolicy::Skip && !any_required && effective_baseline.is_none() {
            let reason = if config_explicit_baseline {
                warnings.push("项目配置要求显式指定 Baseline，已按策略跳过缓存恢复".into());
                "EXPLICIT_BASELINE_REQUIRED"
            } else {
                warnings.push("未找到匹配的可用 Baseline，已跳过缓存恢复".into());
                "NO_MATCHING_BASELINE"
            };
            return Ok(skipped_report(
                op_id,
                reason,
                &repo_ref,
                wt_path,
                requested_worktree,
                repo.oid,
                o,
                mgmt,
                projects,
                warnings,
            ));
        }
        return Err(Error::new(
            "BASELINE_NOT_FOUND",
            "plan",
            "未找到与目标 Worktree 匹配的可用 Baseline，请先执行 baseline create",
        ));
    };

    warnings.extend(bl.warnings.iter().cloned());
    if matched_mode == "compatible" {
        let short = &bl.commit[..bl.commit.len().min(8)];
        warnings.push(format!(
            "已按兼容模式复用较早提交 {short} 的 Baseline（锁文件未变），首次构建可能触发局部增量重编"
        ));
    }

    if tasks.is_empty() {
        let inferred = infer_tasks_for_baseline(&repo, &projects, cfg, &bl)?;
        if inferred.is_empty() {
            return Err(invalid(
                "指定 Baseline 包含项目配置任务，请传入 --trust-config 或显式指定 --task",
            ));
        }
        tasks = inferred;
    }

    let baseline_id = bl.baseline_id.clone();
    let baseline_commit = bl.commit.clone();

    let helper_opts = Options {
        repo: wt_path.clone(),
        mode: o.mode,
        tasks: tasks.clone(),
        baseline: Some(baseline_id.clone()),
        trust_config: o.trust_config,
        allow_copy: effective_allow_copy,
        cancel: o.cancel.clone(),
        progress: o.progress,
        ..Options::default()
    };

    let selections = resolve_selections(&projects, cfg, &tasks)?;
    let mut transfers: Vec<Transfer> = vec![];
    let mut actions: Vec<(bool, bool, Action)> = vec![];
    let mut required = false;

    for (task, p, spec) in selections {
        o.cancel.check()?;
        if p.kind == "ambiguous" {
            return Err(
                Error::new("AMBIGUOUS_MANAGER", "plan", "包管理器声明与锁文件冲突").at(&p.root),
            );
        }
        let needed = spec.is_some_and(|t| t.required);
        required |= needed;
        let paths = task_inherit_paths(p, spec);
        if paths.is_empty() && needed {
            return Err(invalid("必要任务缺少可继承项"));
        }
        let full_outputs: Vec<String> = paths.iter().map(|d| join(&p.root, d)).collect();
        let excludes = parsed.excludes_for_task(spec);
        let activities = effective_activities(p, spec);

        // 同提交与跨提交均做 BuildFacts 核对
        let matched_facts = find_baseline_facts(&bl, &task, &full_outputs);
        let has_any_entry = full_outputs.iter().any(|out| bl.entries.contains_key(out));
        let mut skip_task_due_to_incompat = false;
        let mut reason = "未继承，按项目准备依赖或构建";
        if matched_facts.is_empty() && has_any_entry {
            warnings.extend(bl.warnings.iter().cloned());
            if matched_mode == "compatible" {
                skip_task_due_to_incompat = true;
                reason = "缺少构建事实，跨提交模式跳过继承";
            } else {
                warnings.push(format!(
                    "任务 {task} 未在 Baseline 中找到对应的构建事实（Unknown），请自行核实环境与参数兼容性"
                ));
            }
        } else if !matched_facts.is_empty() {
            let target_facts = build_facts::collect_facts(&repo, p, spec, &full_outputs)?;
            let rules: Vec<String> = match spec {
                Some(t) if !t.compatibility.is_empty() => t.compatibility.clone(),
                _ => vec![
                    "platform".into(),
                    "lock_graph".into(),
                    "workspace_config".into(),
                ],
            };
            let mut incompat_reasons = vec![];
            for bl_facts in matched_facts {
                let compat = build_facts::evaluate_compatibility(&target_facts, bl_facts, &rules);
                match compat.status {
                    CompatibilityStatus::Eligible => {}
                    CompatibilityStatus::Unknown => {
                        warnings.extend(bl.warnings.iter().cloned());
                        if matched_mode == "compatible" {
                            incompat_reasons.extend(compat.reasons);
                        } else {
                            for r in &compat.reasons {
                                warnings.push(format!("任务 {task} Baseline 兼容性待核实：{r}"));
                            }
                        }
                    }
                    CompatibilityStatus::Rebuild | CompatibilityStatus::Blocked => {
                        incompat_reasons.extend(compat.reasons);
                    }
                }
            }
            if !incompat_reasons.is_empty() {
                let detail = incompat_reasons.join("；");
                if needed {
                    return Err(Error::new(
                        "INCOMPATIBLE_CACHE",
                        "plan",
                        format!("受管 Baseline 与当前任务不兼容：{detail}"),
                    )
                    .at(&task));
                }
                warnings.push(format!("任务 {task} Baseline 不兼容已跳过继承：{detail}"));
                reason = "Baseline 与当前环境或锁文件不兼容，须重新准备";
                skip_task_due_to_incompat = true;
            }
        }

        let mut npm_cache = false;
        let mut pnpm_cache = false;
        if !skip_task_due_to_incompat {
            for dir in paths {
                let path = join(&p.root, &dir);
                if !check_entry_with_excludes(Path::new(&path), &excludes)?
                    || !candidate_for_task(p, &dir, &repo, spec)
                {
                    if needed || spec.is_some() {
                        return Err(Error::new(
                            "INCOMPATIBLE_CACHE",
                            "plan",
                            "未支持的产物、路径被排除或缺少受控锁文件",
                        )
                        .at(path));
                    }
                    reason = "兼容性未知，须重新准备";
                    continue;
                }
                conflict(&path, &repo.files)?;
                if let Some(existing) = transfers.iter_mut().find(|t| t.path == path) {
                    if existing.excludes != excludes {
                        return Err(Error::new(
                            "PATH_CONFLICT",
                            "plan",
                            "同一缓存路径被多个任务指定了不同的排除规则",
                        )
                        .at(path));
                    }
                    existing.tasks.push(task.clone());
                    existing.pnpm_restore |= p.kind == "pnpm";
                    for a in &activities {
                        if !existing.activities.contains(a) {
                            existing.activities.push(a.clone());
                        }
                    }
                    npm_cache = p.kind == "npm";
                    pnpm_cache = p.kind == "pnpm";
                    continue;
                }
                conflict(
                    &path,
                    &transfers.iter().map(|t| t.path.clone()).collect::<Vec<_>>(),
                )?;
                let Some(entry) = bl.entries.get(&path) else {
                    if needed {
                        return Err(Error::new(
                            "INCOMPATIBLE_CACHE",
                            "plan",
                            "受管 Baseline 缺少必要缓存条目",
                        )
                        .at(&path));
                    }
                    reason = "Baseline 缺少可选缓存";
                    continue;
                };
                let root_pin = same(&bl.root, &mgmt.volume)?;
                if id(root_pin.last())? != bl.root_id {
                    return Err(unsafe_path("受管 Baseline 身份已改变").at(&bl.root));
                }
                let from = bl.root.join(&path);
                let pin = same(&from, &mgmt.volume)?;
                if !pin.ids.contains(&bl.root_id)
                    || !pin.last().metadata()?.is_dir()
                    || id(pin.last())? != entry.id
                {
                    return Err(unsafe_path("受管 Baseline 缓存条目身份已改变").at(&from));
                }
                let mode = if o.mode == Mode::CachedCopy {
                    CloneMode::Copy
                } else {
                    CloneMode::Auto
                };
                let preview = bl.root.join(format!(".yug-apply-preview-{op_id}"));
                let filter = make_entry_filter(path.clone(), excludes.clone());
                let mut req = helper_opts.request(engine, &from, &preview).mode(mode);
                if p.kind == "pnpm" {
                    req = req.internal_junctions(bl.root.clone(), wt_path.clone());
                }
                let (plan, signature, _) = req.filtered(filter, None)?;
                if entry.signature != signature {
                    return Err(Error::new(
                        "BASELINE_TAMPERED",
                        "verify",
                        "受管 Baseline 缓存元数据或内容已被外部篡改，请重新创建 Baseline",
                    )
                    .at(&from));
                }
                if plan.planned.logical_bytes == 0 {
                    if needed {
                        return Err(
                            Error::new("INCOMPATIBLE_CACHE", "plan", "必要缓存为空").at(path)
                        );
                    }
                    reason = "缓存为空，须重新准备";
                    continue;
                }
                npm_cache = p.kind == "npm";
                pnpm_cache = p.kind == "pnpm";
                reason = "缓存已纳入计划，仍由工具判定是否重建";
                transfers.push(Transfer {
                    tasks: vec![task.clone()],
                    source: from,
                    path,
                    plan,
                    pnpm_restore: pnpm_cache,
                    signature,
                    actual: None,
                    excludes: excludes.clone(),
                    activities: activities.clone(),
                    allow_internal_hardlinks: false,
                });
            }
        }

        let mut command = suggest(p, &repo);
        if matches!(
            p.kind.as_str(),
            "cargo" | "maven" | "gradle" | "cmake" | "go"
        ) && let Some(spec) = spec
        {
            command = spec.command.clone();
        }
        actions.push((
            npm_cache,
            pnpm_cache,
            Action {
                task,
                directory: p.root.clone(),
                kind: if command.is_empty() {
                    "manual"
                } else {
                    "command"
                },
                command,
                reason: reason.into(),
            },
        ));
    }

    let shared = transfers.iter().any(|t| t.plan.planned.cloned_bytes > 0);
    let actual_mode = match o.mode {
        Mode::CachedCopy if !transfers.is_empty() => Mode::CachedCopy,
        _ if shared => Mode::Lightweight,
        Mode::Auto if effective_allow_copy && !transfers.is_empty() => {
            warnings.push("无可共享整簇，按显式授权改用 CachedCopy".into());
            Mode::CachedCopy
        }
        Mode::Auto if !required => {
            warnings.push("无可共享的缓存范围，已跳过缓存注入".into());
            transfers.clear();
            Mode::Standard
        }
        _ => {
            return Err(Error::new(
                "CLONE_UNSUPPORTED",
                "plan",
                "选定任务无可用缓存或无可共享整簇",
            ));
        }
    };

    let mut next_actions = vec![];
    for (npm_cache, pnpm_cache, mut action) in actions {
        if npm_cache && actual_mode != Mode::Standard {
            action.kind = "manual";
            action.command.clear();
            action.reason = "安装树继承不能证明依赖完整，请验证依赖，缺失时执行 npm ci".into();
        } else if pnpm_cache && actual_mode != Mode::Standard {
            action.kind = "manual";
            action.command.clear();
            action.reason =
                "pnpm 依赖树恢复不能证明依赖完整，请验证依赖，缺失时执行 pnpm install".into();
        }
        next_actions.push(action);
    }

    if transfers.is_empty() {
        return Ok(BaselineApplyReport {
            operation_id: op_id,
            outcome: if run { "skipped" } else { "planned" },
            reason: Some("NO_SHAREABLE_CACHE".into()),
            repo: repo.main,
            project: repo.key,
            worktree: wt_path,
            requested_worktree,
            commit: repo.oid,
            baseline_id: Some(baseline_id),
            baseline_commit: Some(baseline_commit),
            matched_mode: Some(matched_mode),
            requested_mode: o.mode,
            actual_mode,
            management: mgmt,
            cache_complete: false,
            preparation_required: true,
            projects,
            tasks,
            transfers,
            next_actions,
            warnings,
        });
    }

    let rec_key = apply_record_key(&wt_id);
    let records_path = mgmt.root.join("apply-records");
    super::preflight_volume_capacity(&wt_path, &transfers, !run, &mut warnings)?;

    // 预览阶段也检查幂等状态或已有冲突，避免 --dry-run 通过但实跑才报冲突
    if !run {
        if let Ok(rec_dir) = Chain::open(&records_path)
            && let Some(existing_rec) = read_apply_record(rec_dir.last(), &rec_key)?
        {
            if check_already_applied(
                &existing_rec,
                &wt_path,
                &wt_id,
                &repo,
                &baseline_id,
                &transfers,
            )? {
                return Ok(BaselineApplyReport {
                    operation_id: op_id,
                    outcome: "alreadyApplied",
                    reason: None,
                    repo: repo.main,
                    project: repo.key,
                    worktree: wt_path,
                    requested_worktree,
                    commit: repo.oid,
                    baseline_id: Some(baseline_id),
                    baseline_commit: Some(baseline_commit),
                    matched_mode: Some(matched_mode),
                    requested_mode: o.mode,
                    actual_mode,
                    management: mgmt,
                    cache_complete: true,
                    preparation_required: !next_actions.is_empty() || !repo.special.is_empty(),
                    projects,
                    tasks,
                    transfers,
                    next_actions,
                    warnings,
                });
            }
            if !existing_rec.completed {
                return Err(Error::new(
                    "TARGET_EXISTS",
                    "plan",
                    "检测到该 Worktree 存在上次未完成的缓存注入记录，请清理已有缓存目录或重建 Worktree 后重试",
                )
                .at(&wt_path));
            }
        }
        for t in &transfers {
            let dst = wt_path.join(&t.path);
            if dst.try_exists()? {
                return Err(Error::new(
                    "TARGET_EXISTS",
                    "plan",
                    "目标缓存目录已存在且非已确认完成的同基线注入结果，拒绝覆盖",
                )
                .at(&dst));
            }
        }
        return Ok(BaselineApplyReport {
            operation_id: op_id,
            outcome: "planned",
            reason: None,
            repo: repo.main,
            project: repo.key,
            worktree: wt_path,
            requested_worktree,
            commit: repo.oid,
            baseline_id: Some(baseline_id),
            baseline_commit: Some(baseline_commit),
            matched_mode: Some(matched_mode),
            requested_mode: o.mode,
            actual_mode,
            management: mgmt,
            cache_complete: false,
            preparation_required: !next_actions.is_empty() || !repo.special.is_empty(),
            projects,
            tasks,
            transfers,
            next_actions,
            warnings,
        });
    }

    // 正式执行：受管卷内加排他锁 + 核对幂等/冲突 + 写未完成记录 + 执行传输与 pnpm 修复 + 写完成记录
    let _lock = acquire_apply_lock(&mgmt, &rec_key)?;
    let rec_dir = mkdir(&records_path, false)?;
    if capabilities(rec_dir.last())?.volume != mgmt.volume {
        return Err(Error::new("VOLUME_MISMATCH", "plan", "apply 记录目录跨卷").at(&records_path));
    }
    if let Some(existing_rec) = read_apply_record(rec_dir.last(), &rec_key)? {
        if check_already_applied(
            &existing_rec,
            &wt_path,
            &wt_id,
            &repo,
            &baseline_id,
            &transfers,
        )? {
            return Ok(BaselineApplyReport {
                operation_id: op_id,
                outcome: "alreadyApplied",
                reason: None,
                repo: repo.main,
                project: repo.key,
                worktree: wt_path,
                requested_worktree,
                commit: repo.oid,
                baseline_id: Some(baseline_id),
                baseline_commit: Some(baseline_commit),
                matched_mode: Some(matched_mode),
                requested_mode: o.mode,
                actual_mode,
                management: mgmt,
                cache_complete: true,
                preparation_required: !next_actions.is_empty() || !repo.special.is_empty(),
                projects,
                tasks,
                transfers,
                next_actions,
                warnings,
            });
        }
        if !existing_rec.completed {
            return Err(Error::new(
                "TARGET_EXISTS",
                "plan",
                "检测到该 Worktree 存在上次未完成的缓存注入记录，请清理已有缓存目录或重建 Worktree 后重试",
            )
            .at(&wt_path));
        }
    }
    for t in &transfers {
        let dst = wt_path.join(&t.path);
        if dst.try_exists()? {
            return Err(Error::new(
                "TARGET_EXISTS",
                "plan",
                "目标缓存目录已存在且非已确认完成的同基线注入结果，拒绝覆盖",
            )
            .at(&dst));
        }
    }

    let pending_rec = ApplyRecord {
        worktree_id: wt_id.clone(),
        worktree_path: wt_path.clone(),
        project: repo.key.clone(),
        commit: repo.oid.clone(),
        baseline_id: baseline_id.clone(),
        outputs: vec![],
        completed: false,
        updated_at_ms: now_ms(),
    };
    write_apply_record(rec_dir.last(), &rec_key, &pending_rec)?;

    let mut proxy_ws = Workspace {
        workspace_id: op_id.clone(),
        name: "external-worktree".into(),
        repo: repo.main.clone(),
        project: repo.key.clone(),
        commit: repo.oid.clone(),
        branch: None,
        path: wt_path.clone(),
        requested_mode: o.mode,
        actual_mode,
        clone_supported: describe(&mgmt.volume)
            .map(|c| c.can_clone())
            .unwrap_or(false),
        clone_verified: None,
        cloned_bytes: 0,
        copied_bytes: 0,
        management: mgmt.clone(),
        directory_created: true,
        workspace_created: true,
        source_ready: true,
        cache_complete: false,
        preparation_required: !next_actions.is_empty() || !repo.special.is_empty(),
        baseline_id: Some(baseline_id.clone()),
        projects,
        tasks,
        transfers,
        next_actions,
        warnings,
    };

    let src = CacheSource::Baseline(bl);
    profiles::execute(engine, &repo, &helper_opts, &mut proxy_ws, Some(&src))?;

    // 发布后复核目标 Worktree 身份和 HEAD 未被替换
    let wt_after = same(&wt_path, &mgmt.volume)?;
    if id(wt_after.last())? != wt_id || git::resolve(&wt_path, "HEAD")? != repo.oid {
        return Err(unsafe_path("目标外部 Worktree 身份或 HEAD 在注入期间发生变化").at(&wt_path));
    }

    let mut outputs = vec![];
    for t in &proxy_ws.transfers {
        let dst = wt_path.join(&t.path);
        let pin = same(&dst, &mgmt.volume)?;
        outputs.push(ApplyOutputRecord {
            path: t.path.clone(),
            id: id(pin.last())?,
        });
    }
    let done_rec = ApplyRecord {
        outputs,
        completed: true,
        updated_at_ms: now_ms(),
        ..pending_rec
    };
    write_apply_record(rec_dir.last(), &rec_key, &done_rec)?;

    Ok(BaselineApplyReport {
        operation_id: op_id,
        outcome: "applied",
        reason: None,
        repo: proxy_ws.repo,
        project: proxy_ws.project,
        worktree: wt_path,
        requested_worktree,
        commit: proxy_ws.commit,
        baseline_id: Some(baseline_id),
        baseline_commit: Some(baseline_commit),
        matched_mode: Some(matched_mode),
        requested_mode: proxy_ws.requested_mode,
        actual_mode: proxy_ws.actual_mode,
        management: proxy_ws.management,
        cache_complete: true,
        preparation_required: proxy_ws.preparation_required,
        projects: proxy_ws.projects,
        tasks: proxy_ws.tasks,
        transfers: proxy_ws.transfers,
        next_actions: proxy_ws.next_actions,
        warnings: proxy_ws.warnings,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_external_worktree_allows_single_junction_and_rejects_double_junction() {
        let t = tempfile::tempdir().unwrap();
        let real_root = t.path().join("real-root");
        let real_wt = real_root.join("wt-1");
        fs::create_dir_all(&real_wt).unwrap();

        let alias_parent = Chain::plain(t.path()).unwrap();
        create_junction(alias_parent.last(), "j1", &real_root).unwrap();
        let via_j1 = t.path().join("j1").join("wt-1");

        // 单跳 Junction 应解析到真实目录且文件 ID 一致
        let (resolved, chain) = resolve_external_worktree_path(&via_j1).unwrap();
        assert_eq!(resolved, local(&real_wt).unwrap());
        assert_eq!(
            id(chain.last()).unwrap(),
            id(Chain::open(&real_wt).unwrap().last()).unwrap()
        );

        // 双跳 Junction（j2 -> j1 -> real_root）必须被严格拒绝
        let j1_dir = t.path().join("j1");
        create_junction(alias_parent.last(), "j2", &j1_dir).unwrap();
        let via_j2 = t.path().join("j2").join("wt-1");
        let err = resolve_external_worktree_path(&via_j2).err().unwrap();
        assert_eq!(err.code, "PATH_UNSAFE");
    }

    fn test_git(dir: &Path, args: &[&str]) {
        let out = std::process::Command::new("git")
            .current_dir(dir)
            .env_clear()
            .envs(
                std::env::vars_os()
                    .filter(|(k, _)| !k.to_string_lossy().to_ascii_uppercase().starts_with("GIT_")),
            )
            .env("GIT_CONFIG_GLOBAL", "NUL")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args([
                "-c",
                "user.name=ApplyTest",
                "-c",
                "user.email=apply@localhost",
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
    }

    #[test]
    fn apply_cross_commit_policy_and_tamper_detection() {
        use super::super::baseline::{BaselineCreateOptions, create_baseline_with_layout};
        use std::os::windows::io::AsRawHandle;
        use windows::Win32::Foundation::HANDLE;
        use windows::Win32::Storage::FileSystem::{
            FILE_ATTRIBUTE_READONLY, FILE_BASIC_INFO, FileBasicInfo, SetFileInformationByHandle,
        };

        let temp = tempfile::tempdir().unwrap();
        let base = local(temp.path()).unwrap();
        let repo_dir = base.join("repo");
        let mgmt_root = base.join("mgmt");
        fs::create_dir_all(&repo_dir).unwrap();
        fs::create_dir_all(&mgmt_root).unwrap();

        test_git(&repo_dir, &["init", "-q", "-b", "main"]);
        test_git(&repo_dir, &["config", "--local", "core.autocrlf", "false"]);
        fs::create_dir_all(repo_dir.join(".cargo")).unwrap();
        for (file, data) in [
            ("Cargo.toml", "[package]\nname='demo'\nversion='0.1.0'\n"),
            ("Cargo.lock", "version = 3\n"),
            (".cargo/config.toml", "[build]\njobs = 4\n"),
            ("package.json", r#"{"name":"web"}"#),
            ("package-lock.json", "{}"),
            (".gitignore", "/target/\n/node_modules/\n"),
            ("src.txt", "v1\n"),
        ] {
            fs::write(repo_dir.join(file), data).unwrap();
        }
        test_git(&repo_dir, &["add", "."]);
        test_git(&repo_dir, &["commit", "-qm", "v1"]);

        fs::create_dir_all(repo_dir.join("target")).unwrap();
        fs::write(repo_dir.join("target/cache.bin"), b"cached-cargo-v1").unwrap();
        fs::create_dir_all(repo_dir.join("node_modules")).unwrap();
        fs::write(repo_dir.join("node_modules/pkg.js"), b"module.exports=1").unwrap();

        let volume = capabilities(Chain::open(&repo_dir).unwrap().last())
            .unwrap()
            .volume;
        let mgmt = Initialization {
            volume,
            root: mgmt_root,
            needs_init: false,
            initialized: true,
        };
        let repo_v1 = Repo::load(&Options {
            repo: repo_dir.clone(),
            ..Options::default()
        })
        .unwrap();
        let engine = Engine::new();

        let bl_cargo = create_baseline_with_layout(
            &engine,
            &repo_v1,
            mgmt.clone(),
            &BaselineCreateOptions {
                repo: repo_dir.clone(),
                name: Some("cargo-v1".into()),
                mode: Mode::CachedCopy,
                tasks: vec![".:cargo".into()],
                source_stable: true,
                ..BaselineCreateOptions::default()
            },
            false,
        )
        .unwrap();
        let bl_npm = create_baseline_with_layout(
            &engine,
            &repo_v1,
            mgmt.clone(),
            &BaselineCreateOptions {
                repo: repo_dir.clone(),
                name: Some("npm-v1".into()),
                mode: Mode::CachedCopy,
                tasks: vec![".:npm".into()],
                source_stable: true,
                ..BaselineCreateOptions::default()
            },
            false,
        )
        .unwrap();

        // 提交 v2（仅改动 src.txt，Cargo.lock 与 .cargo/config.toml 未变）
        fs::write(repo_dir.join("src.txt"), "v2\n").unwrap();
        test_git(&repo_dir, &["add", "src.txt"]);
        test_git(&repo_dir, &["commit", "-qm", "v2"]);
        let repo_v2 = Repo::load(&Options {
            repo: repo_dir.clone(),
            ..Options::default()
        })
        .unwrap();
        let projects_v2 = profiles::discover(&repo_v2).unwrap();

        // 1) cargo 在 --match compatible 下允许跨提交复用
        let resolved_cargo = resolve_baseline_for_apply(
            &mgmt,
            &repo_v2,
            &projects_v2,
            &[],
            &[".:cargo".into()],
            Some(&bl_cargo.baseline_id),
            BaselineMatch::Compatible,
            &["target".into()],
            &[],
            &CancelToken::default(),
        )
        .unwrap()
        .unwrap();
        assert_eq!(resolved_cargo.1, "compatible");
        drop(resolved_cargo);

        // 2) npm（SameCommitStrict 策略）在 --match compatible 下必须被拒绝
        let npm_err = resolve_baseline_for_apply(
            &mgmt,
            &repo_v2,
            &projects_v2,
            &[],
            &[".:npm".into()],
            Some(&bl_npm.baseline_id),
            BaselineMatch::Compatible,
            &["node_modules".into()],
            &[],
            &CancelToken::default(),
        )
        .unwrap_err();
        assert_eq!(npm_err.code, "INCOMPATIBLE_CACHE");

        // 3) 提交 v3 变更 .cargo/config.toml（即使 Cargo.lock 未变），cargo 跨提交必须被拒绝
        fs::write(repo_dir.join(".cargo/config.toml"), "[build]\njobs = 1\n").unwrap();
        test_git(&repo_dir, &["add", ".cargo/config.toml"]);
        test_git(&repo_dir, &["commit", "-qm", "v3-config"]);
        let repo_v3 = Repo::load(&Options {
            repo: repo_dir.clone(),
            ..Options::default()
        })
        .unwrap();
        let projects_v3 = profiles::discover(&repo_v3).unwrap();
        let cfg_err = resolve_baseline_for_apply(
            &mgmt,
            &repo_v3,
            &projects_v3,
            &[],
            &[".:cargo".into()],
            Some(&bl_cargo.baseline_id),
            BaselineMatch::Compatible,
            &["target".into()],
            &[],
            &CancelToken::default(),
        )
        .unwrap_err();
        assert_eq!(cfg_err.code, "INCOMPATIBLE_CACHE");

        // 4) 同大小 + 同时间戳篡改 bl_cargo 文件内容，apply 解析必须返回 BASELINE_TAMPERED
        let target_file = bl_cargo.path.join("target/cache.bin");
        let orig_ro = OpenOptions::new().read(true).open(&target_file).unwrap();
        let orig_basic = basic(&orig_ro).unwrap();
        drop(orig_ro);
        unsafe {
            use windows::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_NORMAL, SetFileAttributesW};
            use windows::core::HSTRING;
            SetFileAttributesW(
                &HSTRING::from(target_file.as_os_str()),
                FILE_ATTRIBUTE_NORMAL,
            )
            .unwrap();
        }
        {
            let mut f = OpenOptions::new().write(true).open(&target_file).unwrap();
            f.write_all(b"TAMPER-cargo-v1").unwrap();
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
        let tamper_err = resolve_baseline_for_apply(
            &mgmt,
            &repo_v1,
            &profiles::discover(&repo_v1).unwrap(),
            &[],
            &[".:cargo".into()],
            Some(&bl_cargo.baseline_id),
            BaselineMatch::Exact,
            &["target".into()],
            &[],
            &CancelToken::default(),
        )
        .unwrap_err();
        assert_eq!(tamper_err.code, "BASELINE_TAMPERED");
    }
}
