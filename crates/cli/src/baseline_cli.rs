use serde_json::{Value, json};
use std::path::PathBuf;
use yugfs_core::{
    workspace::{
        BaselineApplyOptions, BaselineCreateOptions, BaselineInfoOptions, BaselineListOptions,
        BaselineMatch, BaselinePruneOptions, BaselineRecoverOptions, BaselineRemoveOptions,
        MissingPolicy, Mode,
    },
    *,
};

fn invalid_usage(msg: &str) -> Error {
    Error::new("INVALID_ARGUMENT", "arguments", msg)
}

const USAGE_CREATE: &str = "用法：yugfs baseline create [--repo 路径] [--from 版本] [--name 名称] [--mode lightweight|cached-copy|auto] [--task ID] [--source 工作树] --source-stable [--trust-config] [--allow-copy] [--dry-run]";
const USAGE_LIST: &str = "用法：yugfs baseline list [--repo 路径] [--all]";
const USAGE_INFO: &str = "用法：yugfs baseline info <目标> [--repo 路径] [--all] [--verify]";
const USAGE_REMOVE: &str = "用法：yugfs baseline remove <目标> [--repo 路径] [--all] [--dry-run]";
const USAGE_PRUNE: &str = "用法：yugfs baseline prune [--repo 路径] [--all] [--keep N] [--dry-run]";
const USAGE_RECOVER: &str = "用法：yugfs baseline recover [目标] [--repo 路径] [--all] [--dry-run]";
const USAGE_APPLY: &str = "用法：yugfs baseline apply [基线] [--worktree 路径] [--baseline 基线] [--mode lightweight|cached-copy|auto] [--match exact|compatible] [--if-missing error|skip] [--task ID] [--trust-config] [--allow-copy] [--dry-run]";

pub fn create(engine: &Engine, args: &[String]) -> Result<Value> {
    let mut o = BaselineCreateOptions::default();
    let mut seen = std::collections::HashSet::new();
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        if flag != "--task" && !seen.insert(flag.as_str()) {
            return Err(invalid_usage(USAGE_CREATE));
        }
        let mut next = || {
            it.next()
                .filter(|s| !s.is_empty() && !s.starts_with("--"))
                .cloned()
                .ok_or_else(|| invalid_usage(USAGE_CREATE))
        };
        match flag.as_str() {
            "--repo" => o.repo = next()?.into(),
            "--from" => o.from = Some(next()?),
            "--name" => o.name = Some(next()?),
            "--mode" => {
                o.mode = match next()?.as_str() {
                    "lightweight" => Mode::Lightweight,
                    "cached-copy" => Mode::CachedCopy,
                    "auto" => Mode::Auto,
                    _ => return Err(invalid_usage(USAGE_CREATE)),
                }
            }
            "--task" => o.tasks.push(next()?),
            "--source" => o.source = Some(next()?.into()),
            "--source-stable" => o.source_stable = true,
            "--trust-config" => o.trust_config = true,
            "--allow-copy" => o.allow_copy = true,
            "--dry-run" => o.dry_run = true,
            _ => return Err(invalid_usage(USAGE_CREATE)),
        }
    }
    o.cancel = super::cancellation()?;
    o.progress = Some(super::progress);
    let bl = if o.dry_run {
        engine.plan_baseline(&o)?
    } else {
        engine.create_baseline(&o)?
    };
    Ok(json!(bl))
}

struct QueryArgs {
    repo: PathBuf,
    target: Option<String>,
    all: bool,
    keep: Option<usize>,
    dry_run: bool,
    verify: bool,
}

fn parse_query(
    args: &[String],
    usage: &str,
    allow_target: bool,
    require_target: bool,
    allow_keep: bool,
    allow_dry_run: bool,
    allow_verify: bool,
) -> Result<QueryArgs> {
    let mut out = QueryArgs {
        repo: ".".into(),
        target: None,
        all: false,
        keep: None,
        dry_run: false,
        verify: false,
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
                "--keep" if allow_keep => {
                    let v = it
                        .next()
                        .and_then(|s| s.parse::<usize>().ok())
                        .ok_or_else(|| invalid_usage(usage))?;
                    out.keep = Some(v);
                }
                "--dry-run" if allow_dry_run => out.dry_run = true,
                "--verify" if allow_verify => out.verify = true,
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
    let a = parse_query(args, USAGE_LIST, false, false, false, false, false)?;
    Ok(json!(engine.list_baselines(&BaselineListOptions {
        repo: a.repo,
        all: a.all,
    })?))
}

pub fn info(engine: &Engine, args: &[String]) -> Result<Value> {
    let a = parse_query(args, USAGE_INFO, true, true, false, false, true)?;
    let target = a.target.ok_or_else(|| invalid_usage(USAGE_INFO))?;
    Ok(json!(engine.baseline_info(&BaselineInfoOptions {
        repo: a.repo,
        target,
        all: a.all,
        verify: a.verify,
    })?))
}

pub fn remove(engine: &Engine, args: &[String]) -> Result<Value> {
    let a = parse_query(args, USAGE_REMOVE, true, true, false, true, false)?;
    let target = a.target.ok_or_else(|| invalid_usage(USAGE_REMOVE))?;
    let cancel = super::cancellation()?;
    Ok(json!(engine.remove_baseline(&BaselineRemoveOptions {
        repo: a.repo,
        target,
        all: a.all,
        dry_run: a.dry_run,
        cancel,
    })?))
}

pub fn prune(engine: &Engine, args: &[String]) -> Result<Value> {
    let a = parse_query(args, USAGE_PRUNE, false, false, true, true, false)?;
    let cancel = super::cancellation()?;
    Ok(json!(engine.prune_baselines(&BaselinePruneOptions {
        repo: a.repo,
        all: a.all,
        keep: a.keep,
        dry_run: a.dry_run,
        cancel,
    })?))
}

pub fn recover(engine: &Engine, args: &[String]) -> Result<Value> {
    let a = parse_query(args, USAGE_RECOVER, true, false, false, true, false)?;
    let cancel = super::cancellation()?;
    Ok(json!(engine.recover_baselines(
        &BaselineRecoverOptions {
            repo: a.repo,
            target: a.target,
            all: a.all,
            dry_run: a.dry_run,
            cancel,
        }
    )?))
}

pub fn apply(engine: &Engine, args: &[String]) -> Result<Value> {
    let mut o = BaselineApplyOptions::default();
    let mut seen = std::collections::HashSet::new();
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        if arg.starts_with("--") {
            if arg != "--task" && !seen.insert(arg.as_str()) {
                return Err(invalid_usage(USAGE_APPLY));
            }
            let mut next = || {
                it.next()
                    .filter(|s| !s.is_empty() && !s.starts_with("--"))
                    .cloned()
                    .ok_or_else(|| invalid_usage(USAGE_APPLY))
            };
            match arg.as_str() {
                "--worktree" => o.worktree = next()?.into(),
                "--baseline" => {
                    if o.baseline.is_some() {
                        return Err(invalid_usage(USAGE_APPLY));
                    }
                    o.baseline = Some(next()?);
                }
                "--mode" => {
                    o.mode = match next()?.as_str() {
                        "lightweight" => Mode::Lightweight,
                        "cached-copy" => Mode::CachedCopy,
                        "auto" => Mode::Auto,
                        _ => return Err(invalid_usage(USAGE_APPLY)),
                    }
                }
                "--match" => {
                    o.match_policy = match next()?.as_str() {
                        "exact" => BaselineMatch::Exact,
                        "compatible" => BaselineMatch::Compatible,
                        _ => return Err(invalid_usage(USAGE_APPLY)),
                    }
                }
                "--if-missing" => {
                    o.if_missing = match next()?.as_str() {
                        "error" => MissingPolicy::Error,
                        "skip" => MissingPolicy::Skip,
                        _ => return Err(invalid_usage(USAGE_APPLY)),
                    }
                }
                "--task" => o.tasks.push(next()?),
                "--trust-config" => o.trust_config = true,
                "--allow-copy" => o.allow_copy = true,
                "--dry-run" => o.dry_run = true,
                _ => return Err(invalid_usage(USAGE_APPLY)),
            }
        } else if o.baseline.is_none() && !arg.is_empty() && !arg.starts_with('-') {
            o.baseline = Some(arg.clone());
        } else {
            return Err(invalid_usage(USAGE_APPLY));
        }
    }
    o.cancel = super::cancellation()?;
    o.progress = Some(super::progress);
    let report = if o.dry_run {
        engine.plan_baseline_apply(&o)?
    } else {
        engine.apply_baseline(&o)?
    };
    Ok(json!(report))
}

pub fn show(cmd: &str, data: &Value) {
    match cmd {
        "baseline create" => show_create(data),
        "baseline list" => show_list(data),
        "baseline info" => show_info(data),
        "baseline remove" => show_remove(data),
        "baseline prune" => show_prune(data),
        "baseline recover" => show_recover(data),
        "baseline apply" => show_apply(data),
        _ => {}
    }
}

fn show_create(data: &Value) {
    let v = data.get("baseline").unwrap_or(data);
    if v.get("baselineId").is_none() {
        return;
    }
    if let Some(path) = data["failure"]["cleanup"]["residual"].as_str() {
        eprintln!("缓存清理残留  {path}");
    }
    let failed = data.get("baseline").is_some();
    let label = if v["ready"] == true {
        "已创建 Baseline"
    } else if v["directoryCreated"] == true {
        "Baseline 创建未完成，请核对或执行 baseline prune"
    } else {
        "Baseline 预览"
    };
    println!(
        "{label}  {}  {}\n路径  {}\n提交  {}\n存储模式  {}",
        v["baselineId"].as_str().unwrap_or(""),
        v["name"].as_str().unwrap_or(""),
        v["path"].as_str().unwrap_or(""),
        v["commit"].as_str().unwrap_or(""),
        v["actualMode"].as_str().unwrap_or("")
    );
    for t in v["transfers"].as_array().into_iter().flatten() {
        let (status, c) = if !t["actual"].is_null() {
            ("已冻结", &t["actual"])
        } else if failed {
            println!("缓存未冻结  {}", t["path"].as_str().unwrap_or(""));
            continue;
        } else {
            ("计划", &t["plan"]["planned"])
        };
        println!(
            "缓存{status}  {}  克隆 {} B  写入 {} B",
            t["path"].as_str().unwrap_or(""),
            c["clonedBytes"],
            c["writtenBytes"]
        );
    }
    for w in v["warnings"].as_array().into_iter().flatten() {
        println!("提示  {}", w.as_str().unwrap_or(""));
    }
}

fn show_list(data: &Value) {
    if let Some(root) = data["management"]["root"].as_str() {
        println!("管理根  {root}");
    } else {
        println!("当前卷尚未初始化工作空间管理根");
    }
    let rows = data["baselines"].as_array();
    if rows.is_none_or(|r| r.is_empty()) {
        println!("无已登记 Baseline");
    } else if let Some(rows) = rows {
        for row in rows {
            let short_commit: String = row["commit"]
                .as_str()
                .unwrap_or("")
                .chars()
                .take(12)
                .collect();
            println!(
                "{}  {}  [{}]  {}  {} B  {}",
                row["baselineId"].as_str().unwrap_or(""),
                row["name"].as_str().unwrap_or(""),
                row["status"].as_str().unwrap_or(""),
                short_commit,
                row["totalLogicalBytes"],
                row["path"].as_str().unwrap_or("")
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
        v["baselineId"].as_str().unwrap_or(""),
        v["name"].as_str().unwrap_or(""),
        v["status"].as_str().unwrap_or(""),
        v["path"].as_str().unwrap_or(""),
        v["commit"].as_str().unwrap_or("")
    );
    println!(
        "目录存在 {}  身份匹配 {}  条目完整 {}  只读保护 {}  可清理 {}",
        v["directoryExists"],
        v["identityMatched"],
        v["entriesIntact"],
        v["readonlyProtected"],
        v["prunable"]
    );
    if !v["integrityVerified"].is_null() {
        println!("内容完整性校验  {}", v["integrityVerified"]);
    }
    if let Some(mode) = v["immutabilityMode"].as_str() {
        println!("不可变边界  {mode}");
    }
    println!(
        "缓存总计  逻辑 {} B  克隆 {} B  写入 {} B",
        v["totalLogicalBytes"], v["totalClonedBytes"], v["totalWrittenBytes"]
    );
    for e in v["entries"].as_array().into_iter().flatten() {
        println!(
            "  条目  {}  逻辑 {} B  克隆 {} B  写入 {} B",
            e["path"].as_str().unwrap_or(""),
            e["logicalBytes"],
            e["clonedBytes"],
            e["writtenBytes"]
        );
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
    let b = &v["baseline"];
    let verb = if v["dryRun"] == true {
        "计划移除"
    } else {
        "已移除"
    };
    println!(
        "{verb}  {}  {}\n目录已删 {}  记录已删 {}",
        b["baselineId"].as_str().unwrap_or(""),
        b["path"].as_str().unwrap_or(""),
        v["directoryRemoved"],
        v["recordRemoved"]
    );
    for w in v["warnings"].as_array().into_iter().flatten() {
        println!("提示  {}", w.as_str().unwrap_or(""));
    }
}

fn show_prune(v: &Value) {
    let label = if v["dryRun"] == true {
        "清理预览"
    } else {
        "清理完成"
    };
    println!(
        "{label}  扫描 {}  清理 {}  跳过 {}  失败 {}",
        v["scanned"], v["removed"], v["skipped"], v["failed"]
    );
    for item in v["items"].as_array().into_iter().flatten() {
        println!(
            "  {}  {}  [{} -> {}]  {}",
            item["baselineId"].as_str().unwrap_or(""),
            item["name"].as_str().unwrap_or(""),
            item["status"].as_str().unwrap_or(""),
            item["action"].as_str().unwrap_or(""),
            item["path"].as_str().unwrap_or("")
        );
        if let Some(reason) = item["reason"].as_str() {
            println!("    说明  {reason}");
        }
        for w in item["warnings"].as_array().into_iter().flatten() {
            println!("    提示  {}", w.as_str().unwrap_or(""));
        }
    }
    for e in v["errors"].as_array().into_iter().flatten() {
        eprintln!(
            "清理错误  {}  {}",
            e["path"].as_str().unwrap_or(""),
            e["message"].as_str().unwrap_or("")
        );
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
            item["baselineId"].as_str().unwrap_or(""),
            item["name"].as_str().unwrap_or(""),
            item["status"].as_str().unwrap_or(""),
            item["action"].as_str().unwrap_or(""),
            item["path"].as_str().unwrap_or("")
        );
        if let Some(reason) = item["reason"].as_str() {
            println!("    说明  {reason}");
        }
        for w in item["warnings"].as_array().into_iter().flatten() {
            println!("    提示  {}", w.as_str().unwrap_or(""));
        }
    }
    for w in v["warnings"].as_array().into_iter().flatten() {
        println!("提示  {}", w.as_str().unwrap_or(""));
    }
    for e in v["errors"].as_array().into_iter().flatten() {
        eprintln!(
            "恢复错误  {}  {}",
            e["path"].as_str().unwrap_or(""),
            e["message"].as_str().unwrap_or("")
        );
    }
}

fn show_apply(v: &Value) {
    let outcome = match v["outcome"].as_str().unwrap_or("") {
        "applied" => "已应用",
        "planned" => "应用预览",
        "skipped" => "已跳过",
        "alreadyApplied" => "已存在同基线缓存",
        other => other,
    };
    println!(
        "基线应用 {}  工作树 {}  模式 {}",
        outcome,
        v["worktree"].as_str().unwrap_or(""),
        v["actualMode"].as_str().unwrap_or("")
    );
    if let Some(bl) = v["baselineId"].as_str() {
        let mode = v["matchedMode"].as_str().unwrap_or("");
        println!("基线  {bl}  匹配方式 {mode}");
    } else if let Some(reason) = v["reason"].as_str() {
        println!("原因  {reason}");
    }
    for t in v["transfers"].as_array().into_iter().flatten() {
        let stats = if t["actual"].is_null() {
            &t["plan"]["planned"]
        } else {
            &t["actual"]
        };
        println!(
            "  缓存 {}  逻辑 {} B  克隆 {} B  写入 {} B",
            t["path"].as_str().unwrap_or(""),
            stats["logicalBytes"],
            stats["clonedBytes"],
            stats["writtenBytes"]
        );
    }
    for w in v["warnings"].as_array().into_iter().flatten() {
        println!("提示  {}", w.as_str().unwrap_or(""));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_recover_arguments() {
        let args: Vec<String> = vec![
            "bl-123".into(),
            "--repo".into(),
            "R:\\repo".into(),
            "--all".into(),
            "--dry-run".into(),
        ];
        let parsed = parse_query(&args, USAGE_RECOVER, true, false, false, true, false).unwrap();
        assert_eq!(parsed.target.as_deref(), Some("bl-123"));
        assert_eq!(parsed.repo, PathBuf::from("R:\\repo"));
        assert!(parsed.all);
        assert!(parsed.dry_run);

        let empty = parse_query(&[], USAGE_RECOVER, true, false, false, true, false).unwrap();
        assert!(empty.target.is_none());
        assert!(!empty.all);
        assert!(!empty.dry_run);

        // 不支持 --keep 或重复选项
        let bad_keep: Vec<String> = vec!["--keep".into(), "1".into()];
        assert_eq!(
            parse_query(&bad_keep, USAGE_RECOVER, true, false, false, true, false)
                .err()
                .unwrap()
                .code,
            "INVALID_ARGUMENT"
        );

        // baseline info 支持 --verify，非 info 命令不支持
        let info_verify = parse_query(
            &["bl-1".into(), "--verify".into()],
            USAGE_INFO,
            true,
            true,
            false,
            false,
            true,
        )
        .unwrap();
        assert_eq!(info_verify.target.as_deref(), Some("bl-1"));
        assert!(info_verify.verify);
        assert_eq!(
            parse_query(
                &["--verify".into()],
                USAGE_LIST,
                false,
                false,
                false,
                false,
                false,
            )
            .err()
            .unwrap()
            .code,
            "INVALID_ARGUMENT"
        );
    }
}
