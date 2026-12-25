use serde_json::{Value, json};
use std::path::PathBuf;
use yugfs_core::{
    stats::{self, DeepProbeOptions},
    workspace::{
        self, DeriveOptions, DeriveSource, ExternalApplyOptions, InfoOptions, InheritIgnoredPolicy,
        LeaseAcquireOptions, LeaseListOptions, LeaseReleaseOptions, ListOptions, Mode, Options,
        PruneGitOptions, RecoverOptions, RemoveOptions, VerifyMode,
    },
    *,
};
fn invalid_usage(msg: &str) -> Error {
    Error::new("INVALID_ARGUMENT", "arguments", msg)
}
const USAGE_INIT: &str = "用法：yugfs init [--repo 路径] [--root 目录] [--dry-run]";
const USAGE_CREATE: &str = "用法：yugfs workspace create [--repo 路径] [--name 名称] [--path 路径] [--branch 名称 | --new-branch 名称] [--ref 版本 | --current | --snapshot 目标] [--include-untracked | --no-untracked] [--allow-staged-flatten] [--inherit-ignored none|safe|paths] [--inherit 相对路径] [--hardlink reject|split|preserve] [--allow-copy] [--dry-run] | 兼容模式：--mode standard|lightweight|cached-copy|auto [--from 版本] [--task ID] [--baseline 目标 | --source 工作树 --source-stable] [--trust-config]";
const USAGE_DERIVE: &str = "用法（兼容别名，推荐使用 workspace create）：yugfs workspace derive [--repo 路径] [--name 名称] [--path 路径] [--branch 名称 | --new-branch 名称] [--ref 版本 | --current | --snapshot 目标] [--include-untracked | --no-untracked] [--allow-staged-flatten] [--inherit-ignored none|safe|paths] [--inherit 相对路径] [--hardlink reject|split|preserve] [--allow-copy] [--dry-run]";
const USAGE_APPLY: &str = "用法：yugfs workspace apply [--worktree 路径] (--source 路径 | --snapshot 目标) [--include-untracked] [--inherit-ignored none|safe|paths] [--inherit 相对路径] [--allow-copy] [--dry-run]";
const USAGE_SETTLE: &str = "用法：yugfs workspace settle [--worktree 路径] [--deep]";
const USAGE_STATS: &str = "用法：yugfs workspace stats <目标|路径> [--repo 路径] [--all] [--deep]";
const USAGE_LIST: &str = "用法：yugfs workspace list [--repo 路径] [--all]";
const USAGE_INFO: &str = "用法：yugfs workspace info <目标> [--repo 路径] [--all]";
const USAGE_REMOVE: &str = "用法：yugfs workspace remove <目标> [--repo 路径] [--all] [--force] [--delete-branch] [--dry-run]";
const USAGE_RECOVER: &str =
    "用法：yugfs workspace recover [目标] [--repo 路径] [--all] [--force] [--dry-run]";
const USAGE_PRUNE_GIT: &str = "用法：yugfs workspace prune-git [--repo 路径] (--dry-run | --yes)";
const USAGE_LEASE: &str = "用法：yugfs workspace lease acquire <目标> --holder <持锁方> --purpose <用途> [--pid <PID>] [--repo 路径] [--all] | release <目标> <租约ID> [--repo 路径] [--all] | list <目标> [--repo 路径] [--all]";
fn parse(args: &[String], init: bool) -> Result<(Options, Option<PathBuf>, bool)> {
    let usage = if init { USAGE_INIT } else { USAGE_CREATE };
    let mut o = Options::default();
    let mut root = None;
    let mut dry = false;
    let mut seen = std::collections::HashSet::new();
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        if flag != "--task" && !seen.insert(flag) {
            return Err(invalid_usage(usage));
        }
        let mut next = || {
            it.next()
                .filter(|s| !s.is_empty() && !s.starts_with("--"))
                .cloned()
                .ok_or_else(|| invalid_usage(usage))
        };
        match flag.as_str() {
            "--repo" => o.repo = next()?.into(),
            "--dry-run" => dry = true,
            "--root" if init => root = Some(next()?.into()),
            _ if init => return Err(invalid_usage(usage)),
            "--name" => o.name = Some(next()?),
            "--path" => o.path = Some(next()?.into()),
            "--from" => o.from = Some(next()?),
            "--branch" => o.branch = Some(next()?),
            "--new-branch" => o.new_branch = Some(next()?),
            "--mode" => {
                o.mode = match next()?.as_str() {
                    "standard" => Mode::Standard,
                    "lightweight" => Mode::Lightweight,
                    "cached-copy" => Mode::CachedCopy,
                    "auto" => Mode::Auto,
                    _ => return Err(invalid_usage(usage)),
                }
            }
            "--task" => o.tasks.push(next()?),
            "--source" => o.source = Some(next()?.into()),
            "--baseline" => o.baseline = Some(next()?),
            "--source-stable" => o.source_stable = true,
            "--trust-config" => o.trust_config = true,
            "--allow-copy" => o.allow_copy = true,
            _ => return Err(invalid_usage(usage)),
        }
    }
    Ok((o, root, dry))
}
pub fn init(args: &[String]) -> Result<Value> {
    let (o, root, dry) = parse(args, true)?;
    Ok(json!(workspace::init(&o.repo, root.as_deref(), dry)?))
}
/// 判断 `workspace create` 是否请求旧版兼容路径（显式 `--mode standard|cached-copy|auto` 或旧 Baseline/Profile 参数）。
fn uses_legacy_create_flow(args: &[String]) -> bool {
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        match flag.as_str() {
            "--task" | "--baseline" | "--source" | "--source-stable" | "--trust-config" => {
                return true;
            }
            "--mode" => {
                if let Some(m) = it.next()
                    && m != "lightweight"
                {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

pub fn create(engine: &Engine, args: &[String]) -> Result<Value> {
    if uses_legacy_create_flow(args) {
        let (mut o, _, dry) = parse(args, false)?;
        o.cancel = super::cancellation()?;
        o.progress = Some(super::progress);
        let ws = if dry {
            engine.plan_workspace(&o)?
        } else {
            engine.create_workspace(&o)?
        };
        return Ok(json!(ws));
    }
    // 默认通用 Lightweight COW 派生路径（支持 --ref/--from、--current、--snapshot、--mode lightweight）
    derive_impl(engine, args, USAGE_CREATE, true)
}

pub fn derive(engine: &Engine, args: &[String]) -> Result<Value> {
    derive_impl(engine, args, USAGE_DERIVE, false)
}

fn derive_impl(
    engine: &Engine,
    args: &[String],
    usage: &str,
    allow_compat_flags: bool,
) -> Result<Value> {
    let mut o = DeriveOptions::default();
    let mut src_ref: Option<String> = None;
    let mut src_current = false;
    let mut src_snapshot: Option<String> = None;
    let mut include_untracked = true;
    let mut allow_staged_flatten = false;
    let mut inherit_mode: Option<String> = None;
    let mut inherit_paths: Vec<String> = vec![];
    let mut seen = std::collections::HashSet::new();
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        if flag != "--inherit" && !seen.insert(flag.as_str()) {
            return Err(invalid_usage(usage));
        }
        let mut next = || {
            it.next()
                .filter(|s| !s.is_empty() && !s.starts_with("--"))
                .cloned()
                .ok_or_else(|| invalid_usage(usage))
        };
        match flag.as_str() {
            "--repo" => o.repo = next()?.into(),
            "--name" => o.name = Some(next()?),
            "--path" => o.path = Some(next()?.into()),
            "--branch" => o.branch = Some(next()?),
            "--new-branch" => o.new_branch = Some(next()?),
            "--ref" => src_ref = Some(next()?),
            "--from" if allow_compat_flags => {
                if src_ref.is_some() {
                    return Err(invalid_usage(usage));
                }
                src_ref = Some(next()?);
            }
            "--mode" if allow_compat_flags => {
                if next()?.as_str() != "lightweight" {
                    return Err(invalid_usage(usage));
                }
            }
            "--current" => src_current = true,
            "--snapshot" => src_snapshot = Some(next()?),
            "--include-untracked" => include_untracked = true,
            "--no-untracked" => include_untracked = false,
            "--allow-staged-flatten" => allow_staged_flatten = true,
            "--inherit-ignored" => inherit_mode = Some(next()?),
            "--inherit" => inherit_paths.push(next()?),
            "--hardlink" => {
                o.hardlink_policy = match next()?.as_str() {
                    "reject" => HardlinkPolicy::Reject,
                    "split" | "split-internal" => HardlinkPolicy::SplitInternal,
                    "preserve" | "preserve-internal" => HardlinkPolicy::PreserveInternal,
                    _ => return Err(invalid_usage(usage)),
                }
            }
            "--allow-copy" => o.allow_copy = true,
            "--dry-run" => o.dry_run = true,
            _ => return Err(invalid_usage(usage)),
        }
    }
    let mode_count = usize::from(src_ref.is_some())
        + usize::from(src_current)
        + usize::from(src_snapshot.is_some());
    if mode_count > 1 {
        return Err(invalid_usage(
            "参数冲突：--ref、--current 与 --snapshot 三者互斥",
        ));
    }
    let inherit_policy = match inherit_mode.as_deref() {
        Some("none") => {
            if !inherit_paths.is_empty() {
                return Err(invalid_usage(usage));
            }
            InheritIgnoredPolicy::None
        }
        Some("safe") => InheritIgnoredPolicy::SafeDefault,
        Some("paths") => {
            if inherit_paths.is_empty() {
                return Err(invalid_usage(usage));
            }
            InheritIgnoredPolicy::Paths(inherit_paths)
        }
        None if !inherit_paths.is_empty() => InheritIgnoredPolicy::Paths(inherit_paths),
        None => InheritIgnoredPolicy::None,
        _ => return Err(invalid_usage(usage)),
    };
    o.source = if let Some(rev) = src_ref {
        o.inherit_ignored = inherit_policy;
        DeriveSource::Ref { rev }
    } else if src_current {
        DeriveSource::Current {
            include_untracked,
            inherit_ignored: inherit_policy,
            allow_staged_flatten,
        }
    } else if let Some(target) = src_snapshot {
        DeriveSource::Snapshot {
            target,
            verify_mode: VerifyMode::FullSha256,
        }
    } else {
        o.inherit_ignored = inherit_policy;
        DeriveSource::Ref {
            rev: "HEAD".to_owned(),
        }
    };
    o.cancel = super::cancellation()?;
    o.progress = Some(super::progress);
    let rep = if o.dry_run {
        engine.plan_derive(&o)?
    } else {
        engine.derive_workspace(&o)?
    };
    Ok(json!(rep))
}

pub fn apply(engine: &Engine, args: &[String]) -> Result<Value> {
    let mut o = ExternalApplyOptions::default();
    let mut inherit_mode: Option<String> = None;
    let mut inherit_paths: Vec<String> = vec![];
    let mut seen = std::collections::HashSet::new();
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        if flag != "--inherit" && !seen.insert(flag.as_str()) {
            return Err(invalid_usage(USAGE_APPLY));
        }
        let mut next = || {
            it.next()
                .filter(|s| !s.is_empty() && !s.starts_with("--"))
                .cloned()
                .ok_or_else(|| invalid_usage(USAGE_APPLY))
        };
        match flag.as_str() {
            "--worktree" => o.worktree = next()?.into(),
            "--source" => o.source = Some(next()?.into()),
            "--snapshot" => o.snapshot = Some(next()?),
            "--include-untracked" => o.include_untracked = true,
            "--inherit-ignored" => inherit_mode = Some(next()?),
            "--inherit" => inherit_paths.push(next()?),
            "--allow-copy" => o.allow_copy = true,
            "--dry-run" => o.dry_run = true,
            _ => return Err(invalid_usage(USAGE_APPLY)),
        }
    }
    o.inherit_ignored = match inherit_mode.as_deref() {
        Some("none") => InheritIgnoredPolicy::None,
        Some("safe") => InheritIgnoredPolicy::SafeDefault,
        Some("paths") => {
            if inherit_paths.is_empty() {
                return Err(invalid_usage(USAGE_APPLY));
            }
            InheritIgnoredPolicy::Paths(inherit_paths)
        }
        None if !inherit_paths.is_empty() => InheritIgnoredPolicy::Paths(inherit_paths),
        None => InheritIgnoredPolicy::SafeDefault,
        _ => return Err(invalid_usage(USAGE_APPLY)),
    };
    o.cancel = super::cancellation()?;
    Ok(json!(engine.apply_state_to_worktree(&o)?))
}

pub fn settle(args: &[String]) -> Result<Value> {
    let mut worktree = PathBuf::from(".");
    let mut deep = false;
    let mut seen = std::collections::HashSet::new();
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        if !seen.insert(flag.as_str()) {
            return Err(invalid_usage(USAGE_SETTLE));
        }
        match flag.as_str() {
            "--worktree" => {
                let v = it
                    .next()
                    .filter(|s| !s.is_empty() && !s.starts_with("--"))
                    .ok_or_else(|| invalid_usage(USAGE_SETTLE))?;
                worktree = v.into();
            }
            "--deep" => deep = true,
            _ => return Err(invalid_usage(USAGE_SETTLE)),
        }
    }
    let cancel = super::cancellation()?;
    let report = workspace::settle_external_worktree(&workspace::ExternalWorktreeSettleOptions {
        worktree,
        deep,
        cancel,
    })?;
    Ok(json!(report))
}

pub fn stats(engine: &Engine, args: &[String]) -> Result<Value> {
    let mut repo: PathBuf = ".".into();
    let mut target: Option<String> = None;
    let mut all = false;
    let mut deep = false;
    let mut seen = std::collections::HashSet::new();
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        if arg.starts_with("--") {
            if !seen.insert(arg.as_str()) {
                return Err(invalid_usage(USAGE_STATS));
            }
            match arg.as_str() {
                "--repo" => {
                    let v = it
                        .next()
                        .filter(|s| !s.is_empty() && !s.starts_with("--"))
                        .ok_or_else(|| invalid_usage(USAGE_STATS))?;
                    repo = v.into();
                }
                "--all" => all = true,
                "--deep" => deep = true,
                _ => return Err(invalid_usage(USAGE_STATS)),
            }
        } else if target.is_none() && !arg.is_empty() && !arg.starts_with('-') {
            target = Some(arg.clone());
        } else {
            return Err(invalid_usage(USAGE_STATS));
        }
    }
    let target = target.ok_or_else(|| invalid_usage(USAGE_STATS))?;
    match engine.workspace_info(&InfoOptions {
        repo,
        target: target.clone(),
        all,
    }) {
        Ok(info) => {
            let deep_stats = if deep && info.directory_exists && info.identity_matched {
                let cancel = super::cancellation()?;
                let cloned_reported = info.stats_summary.as_ref().map(|s| s.counts.cloned_bytes);
                let disc = workspace::discover_same_volume_peers_detailed(&info.path)
                    .unwrap_or_else(|_| workspace::PeerDiscoveryReport {
                        real_target: info.path.clone(),
                        ..Default::default()
                    });
                let peer_refs: Vec<&std::path::Path> =
                    disc.peers.iter().map(PathBuf::as_path).collect();
                Some(stats::probe_deep_clusters_vs_peers(
                    &disc.real_target,
                    &peer_refs,
                    &DeepProbeOptions {
                        measurement_scope: format!("workspace:{}", info.workspace_id),
                        cloned_bytes_reported: cloned_reported,
                        unreadable_peer_count: disc.unreadable_peer_count,
                        excluded_peer_notes: disc.excluded_notes,
                        cancel,
                    },
                )?)
            } else {
                None
            };
            Ok(json!({
                "workspaceId": info.workspace_id,
                "name": info.name,
                "path": info.path,
                "status": info.status,
                "requestedMode": info.requested_mode,
                "actualMode": info.actual_mode,
                "cloneSupported": info.clone_supported,
                "cloneVerified": info.clone_verified,
                "clonedBytes": info.cloned_bytes,
                "copiedBytes": info.copied_bytes,
                "operationStats": info.stats_summary,
                "deep": deep_stats,
            }))
        }
        Err(err) => {
            let target_path = PathBuf::from(&target);
            if target_path.is_dir() {
                let cancel = super::cancellation()?;
                let ext = workspace::inspect_external_worktree_stats(&target_path, deep, cancel)?;
                return Ok(json!({
                    "workspaceId": ext.workspace_id,
                    "name": ext.name,
                    "path": ext.path,
                    "status": "ready",
                    "requestedMode": Value::Null,
                    "actualMode": Value::Null,
                    "cloneSupported": ext.clone_supported,
                    "cloneVerified": Value::Null,
                    "clonedBytes": 0u64,
                    "copiedBytes": 0u64,
                    "operationStats": Value::Null,
                    "deep": ext.deep,
                }));
            }
            Err(err)
        }
    }
}
struct LifecycleArgs {
    repo: PathBuf,
    target: Option<String>,
    all: bool,
    force: bool,
    delete_branch: bool,
    dry_run: bool,
}
fn parse_lifecycle(
    args: &[String],
    usage: &str,
    allow_target: bool,
    require_target: bool,
    allow_force: bool,
    allow_delete_branch: bool,
    allow_dry_run: bool,
) -> Result<LifecycleArgs> {
    let mut out = LifecycleArgs {
        repo: ".".into(),
        target: None,
        all: false,
        force: false,
        delete_branch: false,
        dry_run: false,
    };
    let mut seen = std::collections::HashSet::new();
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        if arg.starts_with("--") {
            if !seen.insert(arg.as_str()) {
                return Err(invalid_usage(usage));
            }
            match arg.as_str() {
                "--repo" => {
                    let v = it
                        .next()
                        .filter(|s| !s.is_empty() && !s.starts_with("--"))
                        .ok_or_else(|| invalid_usage(usage))?;
                    out.repo = v.into();
                }
                "--all" => out.all = true,
                "--force" if allow_force => out.force = true,
                "--delete-branch" if allow_delete_branch => out.delete_branch = true,
                "--dry-run" if allow_dry_run => out.dry_run = true,
                _ => return Err(invalid_usage(usage)),
            }
        } else if allow_target && out.target.is_none() && !arg.is_empty() && !arg.starts_with('-') {
            out.target = Some(arg.clone());
        } else {
            return Err(invalid_usage(usage));
        }
    }
    if require_target && out.target.is_none() {
        return Err(invalid_usage(usage));
    }
    Ok(out)
}
pub fn list(engine: &Engine, args: &[String]) -> Result<Value> {
    let a = parse_lifecycle(args, USAGE_LIST, false, false, false, false, false)?;
    Ok(json!(engine.list_workspaces(&ListOptions {
        repo: a.repo,
        all: a.all,
    })?))
}
pub fn info(engine: &Engine, args: &[String]) -> Result<Value> {
    let a = parse_lifecycle(args, USAGE_INFO, true, true, false, false, false)?;
    let target = a.target.ok_or_else(|| invalid_usage(USAGE_INFO))?;
    Ok(json!(engine.workspace_info(&InfoOptions {
        repo: a.repo,
        target,
        all: a.all,
    })?))
}
pub fn remove(engine: &Engine, args: &[String]) -> Result<Value> {
    let a = parse_lifecycle(args, USAGE_REMOVE, true, true, true, true, true)?;
    let target = a.target.ok_or_else(|| invalid_usage(USAGE_REMOVE))?;
    let cancel = super::cancellation()?;
    Ok(json!(engine.remove_workspace(&RemoveOptions {
        repo: a.repo,
        target,
        all: a.all,
        force: a.force,
        delete_branch: a.delete_branch,
        dry_run: a.dry_run,
        cancel,
    })?))
}
pub fn recover(engine: &Engine, args: &[String]) -> Result<Value> {
    let a = parse_lifecycle(args, USAGE_RECOVER, true, false, true, false, true)?;
    let cancel = super::cancellation()?;
    Ok(json!(engine.recover_workspaces(&RecoverOptions {
        repo: a.repo,
        target: a.target,
        all: a.all,
        force: a.force,
        dry_run: a.dry_run,
        cancel,
    })?))
}
pub fn prune_git(engine: &Engine, args: &[String]) -> Result<Value> {
    let mut repo: PathBuf = ".".into();
    let mut dry_run = false;
    let mut yes = false;
    let mut seen = std::collections::HashSet::new();
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        if !seen.insert(arg.as_str()) {
            return Err(invalid_usage(USAGE_PRUNE_GIT));
        }
        match arg.as_str() {
            "--repo" => {
                let v = it
                    .next()
                    .filter(|s| !s.is_empty() && !s.starts_with("--"))
                    .ok_or_else(|| invalid_usage(USAGE_PRUNE_GIT))?;
                repo = v.into();
            }
            "--dry-run" => dry_run = true,
            "--yes" => yes = true,
            _ => return Err(invalid_usage(USAGE_PRUNE_GIT)),
        }
    }
    if !dry_run && !yes {
        return Err(invalid_usage(USAGE_PRUNE_GIT));
    }
    Ok(json!(engine.prune_git_worktrees(&PruneGitOptions {
        repo,
        dry_run,
        yes,
    })?))
}
pub fn lease(engine: &Engine, action: &str, args: &[String]) -> Result<Value> {
    match action {
        "acquire" => {
            let mut repo: PathBuf = ".".into();
            let mut target: Option<String> = None;
            let mut all = false;
            let mut holder: Option<String> = None;
            let mut purpose: Option<String> = None;
            let mut pid: Option<u32> = None;
            let mut seen = std::collections::HashSet::new();
            let mut it = args.iter();
            while let Some(arg) = it.next() {
                if arg.starts_with("--") {
                    if !seen.insert(arg.as_str()) {
                        return Err(invalid_usage(USAGE_LEASE));
                    }
                    let mut next = || {
                        it.next()
                            .filter(|s| !s.is_empty() && !s.starts_with("--"))
                            .cloned()
                            .ok_or_else(|| invalid_usage(USAGE_LEASE))
                    };
                    match arg.as_str() {
                        "--repo" => repo = next()?.into(),
                        "--all" => all = true,
                        "--holder" => holder = Some(next()?),
                        "--purpose" => purpose = Some(next()?),
                        "--pid" => {
                            let raw = next()?;
                            pid = Some(raw.parse::<u32>().map_err(|_| invalid_usage(USAGE_LEASE))?);
                        }
                        _ => return Err(invalid_usage(USAGE_LEASE)),
                    }
                } else if target.is_none() && !arg.is_empty() && !arg.starts_with('-') {
                    target = Some(arg.clone());
                } else {
                    return Err(invalid_usage(USAGE_LEASE));
                }
            }
            let target = target.ok_or_else(|| invalid_usage(USAGE_LEASE))?;
            let holder = holder.ok_or_else(|| invalid_usage(USAGE_LEASE))?;
            let purpose = purpose.ok_or_else(|| invalid_usage(USAGE_LEASE))?;
            Ok(json!(engine.acquire_external_workspace_lease(
                &LeaseAcquireOptions {
                    repo,
                    target,
                    all,
                    holder,
                    purpose,
                    pid,
                }
            )?))
        }
        "release" => {
            let mut repo: PathBuf = ".".into();
            let mut target: Option<String> = None;
            let mut lease_id: Option<String> = None;
            let mut all = false;
            let mut seen = std::collections::HashSet::new();
            let mut it = args.iter();
            while let Some(arg) = it.next() {
                if arg.starts_with("--") {
                    if !seen.insert(arg.as_str()) {
                        return Err(invalid_usage(USAGE_LEASE));
                    }
                    match arg.as_str() {
                        "--repo" => {
                            let v = it
                                .next()
                                .filter(|s| !s.is_empty() && !s.starts_with("--"))
                                .ok_or_else(|| invalid_usage(USAGE_LEASE))?;
                            repo = v.into();
                        }
                        "--all" => all = true,
                        _ => return Err(invalid_usage(USAGE_LEASE)),
                    }
                } else if !arg.is_empty() && !arg.starts_with('-') {
                    if target.is_none() {
                        target = Some(arg.clone());
                    } else if lease_id.is_none() {
                        lease_id = Some(arg.clone());
                    } else {
                        return Err(invalid_usage(USAGE_LEASE));
                    }
                } else {
                    return Err(invalid_usage(USAGE_LEASE));
                }
            }
            let target = target.ok_or_else(|| invalid_usage(USAGE_LEASE))?;
            let lease_id = lease_id.ok_or_else(|| invalid_usage(USAGE_LEASE))?;
            Ok(json!(engine.release_workspace_lease(
                &LeaseReleaseOptions {
                    repo,
                    target,
                    all,
                    lease_id,
                }
            )?))
        }
        "list" => {
            let a = parse_lifecycle(args, USAGE_LEASE, true, true, false, false, false)?;
            let target = a.target.ok_or_else(|| invalid_usage(USAGE_LEASE))?;
            Ok(json!(engine.list_workspace_leases(&LeaseListOptions {
                repo: a.repo,
                target,
                all: a.all,
            })?))
        }
        _ => Err(invalid_usage(USAGE_LEASE)),
    }
}
pub fn show(cmd: &str, data: &Value) {
    match cmd {
        "workspace derive" => show_derive(data),
        "workspace apply" => show_apply_state(data),
        "workspace stats" => show_ws_stats(data),
        "workspace settle" => show_ws_settle(data),
        "workspace list" => show_list(data),
        "workspace info" => show_info(data),
        "workspace remove" => show_remove(data),
        "workspace recover" => show_recover(data),
        "workspace prune-git" => show_prune_git(data),
        "workspace lease" => show_lease(data),
        _ => show_create(data),
    }
}
fn show_derive(v: &Value) {
    let verb = if v["dryRun"] == true {
        "派生预览"
    } else {
        "已派生工作空间"
    };
    println!(
        "{verb}  {}  {}\n路径  {}\n来源类型  {}  Git仓库 {}",
        v["workspaceId"].as_str().unwrap_or(""),
        v["name"].as_str().unwrap_or(""),
        v["path"].as_str().unwrap_or(""),
        v["deriveSource"].as_str().unwrap_or(""),
        v["isGitRepo"]
    );
    if let Some(c) = v["commit"].as_str() {
        println!("提交  {c}");
    }
    if let Some(s) = v["stats"].as_object() {
        let cnt = &s["counts"];
        println!(
            "存储统计  逻辑 {} B  克隆 {} B  写入 {} B  空洞 {} B  耗时 {} ms",
            cnt["logicalBytes"],
            cnt["clonedBytes"],
            cnt["writtenBytes"],
            cnt["sparseHoleBytes"],
            s["timings"]["totalMs"]
        );
    }
    for w in v["warnings"].as_array().into_iter().flatten() {
        println!("提示  {}", w.as_str().unwrap_or(""));
    }
}
fn show_apply_state(v: &Value) {
    let verb = if v["dryRun"] == true {
        "应用预览"
    } else {
        "已应用状态"
    };
    println!(
        "{verb}  工作树 {}  来源 {}",
        v["worktree"].as_str().unwrap_or(""),
        v["sourceKind"].as_str().unwrap_or("")
    );
    if let Some(s) = v["stats"].as_object() {
        let cnt = &s["counts"];
        println!(
            "存储统计  逻辑 {} B  克隆 {} B  写入 {} B",
            cnt["logicalBytes"], cnt["clonedBytes"], cnt["writtenBytes"]
        );
    }
}
fn fmt_human_bytes(b: u64) -> String {
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const KIB: f64 = 1024.0;
    let f = b as f64;
    if f >= GIB {
        format!("{:.2} GiB", f / GIB)
    } else if f >= MIB {
        format!("{:.2} MiB", f / MIB)
    } else if f >= KIB {
        format!("{:.1} KiB", f / KIB)
    } else {
        format!("{b} B")
    }
}

fn show_ws_settle(v: &Value) {
    println!(
        "工作树收尾统计  {}  项目 {}  持久化状态 {}（persisted={}）\n路径  {}",
        v["workspaceId"].as_str().unwrap_or(""),
        v["project"].as_str().unwrap_or(""),
        v["persistenceStatus"].as_str().unwrap_or("unknown"),
        v["persisted"],
        v["worktree"].as_str().unwrap_or("")
    );
    if let Some(d) = v["deep"].as_object() {
        show_deep_block(d);
    }
    if let (Some(used), Some(host)) = (
        v["volumeUsedBytes"].as_u64(),
        v["hostAllocatedBytes"].as_u64(),
    ) {
        println!(
            "当前卷容量  卷内已用 {}  VHDX 宿主分配 {}",
            fmt_human_bytes(used),
            fmt_human_bytes(host)
        );
    }
}

fn show_deep_block(d: &serde_json::Map<String, Value>) {
    let logical = d["logicalBytes"].as_u64().unwrap_or(0);
    let dedup = d["dedupedTotalPhysicalBytes"].as_u64().unwrap_or(0);
    let probe_ms = d["probeMs"].as_u64().unwrap_or(0);
    let complete = d["measurementComplete"].as_bool().unwrap_or(false);
    let failed = d["failedCount"].as_u64().unwrap_or(0);
    let completeness_str = if complete {
        "完整".to_owned()
    } else {
        format!("不完整（失败 {failed} 项）")
    };
    if let (Some(excl), Some(shared_peers)) = (
        d.get("exclusivePhysicalClusterBytes")
            .and_then(Value::as_u64),
        d.get("sharedWithPeersBytes").and_then(Value::as_u64),
    ) {
        let peers = d.get("peerCount").and_then(Value::as_u64).unwrap_or(0);
        println!(
            "物理簇占用（对比同卷 {peers} 个对照工作树，测量 {completeness_str}，耗时 {probe_ms} ms）\n  逻辑大小 {}  ·  与已测对照共享 {}  ·  范围内相对独占 {}  ·  自身去重物理 {}",
            fmt_human_bytes(logical),
            fmt_human_bytes(shared_peers),
            fmt_human_bytes(excl),
            fmt_human_bytes(dedup)
        );
    } else {
        println!(
            "深度物理簇分析（测量 {completeness_str}）  逻辑 {}  分配 {}  独享簇 {}  共享簇 {}  去重总物理 {}  未落盘/空洞 {}  耗时 {} ms",
            fmt_human_bytes(logical),
            fmt_human_bytes(d["allocatedBytes"].as_u64().unwrap_or(0)),
            fmt_human_bytes(d["uniquePhysicalClusterBytes"].as_u64().unwrap_or(0)),
            fmt_human_bytes(d["sharedPhysicalClusterBytes"].as_u64().unwrap_or(0)),
            fmt_human_bytes(dedup),
            fmt_human_bytes(d["unallocatedOrDelayedBytes"].as_u64().unwrap_or(0)),
            probe_ms
        );
    }
}

fn show_ws_stats(v: &Value) {
    println!(
        "工作空间统计  {}  {}  [{}]\n路径  {}",
        v["workspaceId"].as_str().unwrap_or(""),
        v["name"].as_str().unwrap_or(""),
        v["status"].as_str().unwrap_or(""),
        v["path"].as_str().unwrap_or("")
    );
    if let Some(op) = v["operationStats"].as_object() {
        let c = &op["counts"];
        println!(
            "创建统计  策略 {}  逻辑 {} B  克隆 {} B  写入 {} B  总耗时 {} ms",
            op["actualStrategy"].as_str().unwrap_or(""),
            c["logicalBytes"],
            c["clonedBytes"],
            c["writtenBytes"],
            op["timings"]["totalMs"]
        );
    }
    if let Some(d) = v["deep"].as_object() {
        show_deep_block(d);
    }
}
fn show_list(data: &Value) {
    if let Some(root) = data["management"]["root"].as_str() {
        println!("管理根  {root}");
    } else {
        println!("当前卷尚未初始化工作空间管理根");
    }
    let rows = data["workspaces"].as_array();
    if rows.is_none_or(|r| r.is_empty()) {
        println!("无已登记工作空间");
    } else if let Some(rows) = rows {
        for row in rows {
            let branch = row["actualBranch"]
                .as_str()
                .or_else(|| row["branch"].as_str())
                .unwrap_or("detached");
            let dirty = match row["dirty"].as_bool() {
                Some(true) => "  有修改",
                Some(false) => "  干净",
                None => "",
            };
            let rec = if row["recoverable"] == true {
                "  可恢复清理"
            } else {
                ""
            };
            println!(
                "{}  {}  [{}]  {}  {}{}{}",
                row["workspaceId"].as_str().unwrap_or(""),
                row["name"].as_str().unwrap_or(""),
                row["status"].as_str().unwrap_or(""),
                branch,
                row["path"].as_str().unwrap_or(""),
                dirty,
                rec
            );
        }
    }
    for e in data["errors"].as_array().into_iter().flatten() {
        eprintln!(
            "记录异常  {}  {}",
            e["path"].as_str().unwrap_or(""),
            e["message"].as_str().unwrap_or("")
        );
    }
}
fn show_info(v: &Value) {
    println!(
        "{}  {}  [{}]\n路径  {}\n提交  {}",
        v["workspaceId"].as_str().unwrap_or(""),
        v["name"].as_str().unwrap_or(""),
        v["status"].as_str().unwrap_or(""),
        v["path"].as_str().unwrap_or(""),
        v["commit"].as_str().unwrap_or("")
    );
    if let Some(branch) = v["actualBranch"].as_str().or_else(|| v["branch"].as_str()) {
        println!("分支  {branch}");
    }
    if let Some(bl) = v["baselineId"].as_str() {
        println!("来源基线  {bl}");
    }
    println!(
        "目录存在 {}  身份匹配 {}  Git 登记 {}  已锁定 {}  可恢复 {}",
        v["directoryExists"],
        v["identityMatched"],
        v["gitRegistered"],
        v["gitLocked"],
        v["recoverable"]
    );
    if let Some(usage) = v["usageState"].as_str() {
        println!(
            "使用状态  {usage}（仅基于本工具锁、Workspace Lease 与构建锁探测，无法拦截任意未接入外部进程）"
        );
    }
    if let Some(pres) = v["headPreservation"].as_str() {
        println!("HEAD 保护  {pres}");
    }
    if let Some(dirty) = v["dirty"].as_bool() {
        println!(
            "未提交修改  {dirty}（已跟踪变更 {}  未跟踪 {}  未知忽略 {}）",
            v["trackedModifiedCount"], v["untrackedCount"], v["unknownIgnoredCount"]
        );
    }
    if let Some(leases) = v["activeLeases"].as_array()
        && !leases.is_empty()
    {
        for l in leases {
            println!(
                "活跃租约  {}  holder={}  purpose={}  pid={}",
                l["leaseId"].as_str().unwrap_or(""),
                l["holder"].as_str().unwrap_or(""),
                l["purpose"].as_str().unwrap_or(""),
                l["pid"]
            );
        }
    }
    if let Some(err) = v["lastError"].as_object() {
        println!(
            "上次失败  [{}] {}",
            err.get("code").and_then(Value::as_str).unwrap_or(""),
            err.get("message").and_then(Value::as_str).unwrap_or("")
        );
    }
    for w in v["warnings"].as_array().into_iter().flatten() {
        println!("提示  {}", w.as_str().unwrap_or(""));
    }
}
fn show_remove(v: &Value) {
    let ws = &v["workspace"];
    let verb = if v["dryRun"] == true {
        "计划移除"
    } else {
        "已移除"
    };
    println!(
        "{verb}  {}  {}\n目录已删 {}  Git 已注销 {}  记录已删 {}",
        ws["workspaceId"].as_str().unwrap_or(""),
        ws["path"].as_str().unwrap_or(""),
        v["directoryRemoved"],
        v["gitUnregistered"],
        v["recordRemoved"]
    );
    if let Some(branch) = v["branchDeleted"].as_str() {
        let b_label = if v["dryRun"] == true {
            "计划删除分支"
        } else {
            "已删除分支"
        };
        println!("{b_label}  {branch}");
    }
    for w in v["warnings"].as_array().into_iter().flatten() {
        println!("提示  {}", w.as_str().unwrap_or(""));
    }
}
fn show_recover(v: &Value) {
    let label = if v["dryRun"] == true {
        "恢复预览"
    } else {
        "恢复完成"
    };
    println!(
        "{label}  扫描 {}  处理 {}  跳过 {}  失败 {}",
        v["scanned"], v["recovered"], v["skipped"], v["failed"]
    );
    for item in v["items"].as_array().into_iter().flatten() {
        println!(
            "  {}  {}  [{} -> {}]  {}",
            item["workspaceId"].as_str().unwrap_or(""),
            item["name"].as_str().unwrap_or(""),
            item["status"].as_str().unwrap_or(""),
            item["action"].as_str().unwrap_or(""),
            item["path"].as_str().unwrap_or("")
        );
        if let Some(branch) = item["branchDeleted"].as_str() {
            println!("    分支  {branch}");
        }
        if let Some(reason) = item["reason"].as_str() {
            println!("    说明  {reason}");
        }
        for w in item["warnings"].as_array().into_iter().flatten() {
            println!("    提示  {}", w.as_str().unwrap_or(""));
        }
    }
    for e in v["errors"].as_array().into_iter().flatten() {
        eprintln!(
            "恢复错误  {}  {}",
            e["path"].as_str().unwrap_or(""),
            e["message"].as_str().unwrap_or("")
        );
    }
}
fn show_prune_git(v: &Value) {
    let label = if v["dryRun"] == true {
        "Git Worktree 修剪预览"
    } else {
        "Git Worktree 修剪完成"
    };
    println!(
        "{label}  仓库 {}  受影响项 {}",
        v["repo"].as_str().unwrap_or(""),
        v["candidates"].as_array().map_or(0, Vec::len)
    );
    for c in v["candidates"].as_array().into_iter().flatten() {
        let origin = if c["managedByYugfs"] == true {
            "YuGFS"
        } else {
            "外部"
        };
        println!(
            "  [{origin}]  {}  {}",
            c["path"].as_str().unwrap_or(""),
            c["pruneReason"].as_str().unwrap_or("")
        );
    }
    for line in v["gitOutput"].as_array().into_iter().flatten() {
        println!("  git  {}", line.as_str().unwrap_or(""));
    }
    for w in v["warnings"].as_array().into_iter().flatten() {
        println!("提示  {}", w.as_str().unwrap_or(""));
    }
}
fn show_lease(v: &Value) {
    if let Some(leases) = v["leases"].as_array() {
        println!(
            "工作空间  {}  租约数 {}",
            v["workspaceId"].as_str().unwrap_or(""),
            leases.len()
        );
        for l in leases {
            println!(
                "  {}  active={}  holder={}  purpose={}  pid={}",
                l["leaseId"].as_str().unwrap_or(""),
                l["active"],
                l["holder"].as_str().unwrap_or(""),
                l["purpose"].as_str().unwrap_or(""),
                l["pid"]
            );
        }
    } else if v.get("released").is_some() {
        println!(
            "租约  {}  已释放 {}",
            v["leaseId"].as_str().unwrap_or(""),
            v["released"]
        );
    } else {
        println!(
            "已授予租约  {}  workspace={}  holder={}  purpose={}  pid={}",
            v["leaseId"].as_str().unwrap_or(""),
            v["workspaceId"].as_str().unwrap_or(""),
            v["holder"].as_str().unwrap_or(""),
            v["purpose"].as_str().unwrap_or(""),
            v["pid"]
        );
    }
}
fn show_create(data: &Value) {
    if data.get("deriveSource").is_some() {
        return show_derive(data);
    }
    if let Some(root) = data["root"].as_str() {
        println!("管理根  {root}  已初始化 {}", data["initialized"]);
        return;
    }
    let v = data.get("workspace").unwrap_or(data);
    if v.get("workspaceId").is_none() {
        // 缓存预检错误附带的是存储计划，不是工作空间。
        return;
    }
    if let Some(path) = data["failure"]["cleanup"]["residual"].as_str() {
        eprintln!("缓存清理残留  {path}");
    }
    println!(
        "{}  {}\n提交  {}\n管理根  {}\n存储模式  {}",
        if v["workspaceCreated"] == true {
            if data.get("workspace").is_some() {
                "工作树已创建，准备失败，请核对分支和缓存"
            } else {
                "已创建"
            }
        } else if v["directoryCreated"] == true {
            "目录已创建，请核对 Git 登记和分支"
        } else {
            "未创建"
        },
        v["path"],
        v["commit"],
        v["management"]["root"],
        v["actualMode"]
    );
    if let Some(branch) = v["branch"].as_str() {
        println!("指定分支  {branch}");
    }
    if let Some(bl) = v["baselineId"].as_str() {
        println!("使用基线  {bl}");
    }
    if v["management"]["needsInit"] == true && v["management"]["initialized"] == false {
        println!("首次创建时将初始化管理根")
    }
    for p in v["projects"].as_array().into_iter().flatten() {
        println!(
            "项目  {}  {}  识别依据 {}",
            p["id"], p["kind"], p["evidence"]
        );
    }
    for t in v["transfers"].as_array().into_iter().flatten() {
        let (status, c) = if !t["actual"].is_null() {
            ("已发布", &t["actual"])
        } else if data.get("workspace").is_some() {
            println!("缓存未发布  {}", t["path"]);
            continue;
        } else {
            ("计划", &t["plan"]["planned"])
        };
        println!(
            "缓存{status}  {}  克隆 {} B  写入 {} B",
            t["path"], c["clonedBytes"], c["writtenBytes"]
        );
    }
    for a in v["nextActions"].as_array().into_iter().flatten() {
        if a["kind"] == "manual" {
            println!("待确认  {}  {}", a["directory"], a["reason"]);
        } else {
            println!(
                "待准备  {}  {}  {}",
                a["directory"], a["command"], a["reason"]
            );
        }
    }
    for w in v["warnings"].as_array().into_iter().flatten() {
        println!("提示  {w}")
    }
}
