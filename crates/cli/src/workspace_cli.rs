use serde_json::{Value, json};
use std::path::PathBuf;
use yugfs_core::{
    workspace::{self, Mode, Options},
    *,
};
fn invalid() -> Error {
    Error::new(
        "INVALID_ARGUMENT",
        "arguments",
        "用法：init [--repo 路径] [--root 目录] 或 workspace create [--repo 路径] [--from 版本] [--branch 名称 | --new-branch 名称] [--name 名称] [--path 路径] [--mode standard|lightweight|cached-copy|auto] [--task ID] [--source 工作树 --source-stable] [--trust-config] [--allow-copy] [--dry-run]",
    )
}
fn parse(args: &[String], init: bool) -> Result<(Options, Option<PathBuf>, bool)> {
    let mut o = Options::default();
    let mut root = None;
    let mut dry = false;
    let mut seen = std::collections::HashSet::new();
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        if flag != "--task" && !seen.insert(flag) {
            return Err(invalid());
        }
        let mut next = || {
            it.next()
                .filter(|s| !s.is_empty() && !s.starts_with("--"))
                .cloned()
                .ok_or_else(invalid)
        };
        match flag.as_str() {
            "--repo" => o.repo = next()?.into(),
            "--dry-run" => dry = true,
            "--root" if init => root = Some(next()?.into()),
            _ if init => return Err(invalid()),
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
                    _ => return Err(invalid()),
                }
            }
            "--task" => o.tasks.push(next()?),
            "--source" => o.source = Some(next()?.into()),
            "--source-stable" => o.source_stable = true,
            "--trust-config" => o.trust_config = true,
            "--allow-copy" => o.allow_copy = true,
            _ => return Err(invalid()),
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
pub fn show(data: &Value) {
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
