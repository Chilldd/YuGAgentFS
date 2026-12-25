use serde_json::{Value, json};
use std::path::PathBuf;
use yugfs_core::{
    workspace::{
        self, InfoOptions, LeaseAcquireOptions, LeaseListOptions, LeaseReleaseOptions, ListOptions,
        Mode, Options, PruneGitOptions, RecoverOptions, RemoveOptions,
    },
    *,
};
fn invalid_usage(msg: &str) -> Error {
    Error::new("INVALID_ARGUMENT", "arguments", msg)
}
const USAGE_INIT: &str = "用法：yugfs init [--repo 路径] [--root 目录] [--dry-run]";
const USAGE_CREATE: &str = "用法：yugfs workspace create [--repo 路径] [--from 版本] [--branch 名称 | --new-branch 名称] [--name 名称] [--path 路径] [--mode standard|lightweight|cached-copy|auto] [--task ID] [--baseline 目标 | --source 工作树 --source-stable] [--trust-config] [--allow-copy] [--dry-run]";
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
pub fn create(engine: &Engine, args: &[String]) -> Result<Value> {
    let (mut o, _, dry) = parse(args, false)?;
    o.cancel = super::cancellation()?;
    o.progress = Some(super::progress);
    let ws = if dry {
        engine.plan_workspace(&o)?
    } else {
        engine.create_workspace(&o)?
    };
    Ok(json!(ws))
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
        "workspace list" => show_list(data),
        "workspace info" => show_info(data),
        "workspace remove" => show_remove(data),
        "workspace recover" => show_recover(data),
        "workspace prune-git" => show_prune_git(data),
        "workspace lease" => show_lease(data),
        _ => show_create(data),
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
