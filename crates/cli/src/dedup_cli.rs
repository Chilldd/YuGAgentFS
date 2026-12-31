//! 主动去重 CLI：`yugfs dedup`（默认分析，显式离线执行）。

use serde_json::{Value, json};
use std::path::PathBuf;
use yugfs_core::{
    dedup::{DedupLimits, DedupOptions, DedupScope, IndexMode},
    *,
};

pub(super) const USAGE: &str = "用法：yugfs dedup [--mode whole-file] [--repo 路径] [--project 项目键 | --workspace 工作空间]... [--dry-run | --execute --offline] [--no-index | --rebuild-index] [--threads N] [--timeout-ms N] [--read-budget-bytes N] [--memory-limit-bytes N] [--json]";

fn invalid(msg: &str) -> Error {
    Error::new("INVALID_ARGUMENT", "arguments", msg)
}

pub fn run(engine: &Engine, args: &[String]) -> Result<Value> {
    let mut repo: PathBuf = ".".into();
    let mut project: Option<String> = None;
    let mut workspaces: Vec<String> = Vec::new();
    let mut limits = DedupLimits::default();
    let mut index = IndexMode::Auto;
    let mut dry_run = false;
    #[cfg(feature = "experimental-hybrid")]
    let mut hybrid = false;
    let mut seen = std::collections::HashSet::new();
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        match flag.as_str() {
            "--repo" => {
                if !seen.insert("--repo") {
                    return Err(invalid("--repo 只能指定一次"));
                }
                repo = next(&mut it)?;
            }
            "--project" => {
                if !seen.insert("--project") {
                    return Err(invalid("--project 只能指定一次"));
                }
                project = Some(next_str(&mut it)?);
            }
            "--workspace" => {
                workspaces.push(next_str(&mut it)?);
            }
            "--dry-run" => {
                if !seen.insert("--dry-run") {
                    return Err(invalid("--dry-run 只能指定一次"));
                }
                dry_run = true;
            }
            "--execute" | "--offline" => {
                if !seen.insert(flag.as_str()) {
                    return Err(invalid(USAGE));
                }
            }
            "--no-index" | "--rebuild-index" => {
                if index != IndexMode::Auto {
                    return Err(invalid("索引选项互斥且不可重复"));
                }
                index = if flag == "--no-index" {
                    IndexMode::Disabled
                } else {
                    IndexMode::Rebuild
                };
            }
            "--threads" | "--timeout-ms" | "--read-budget-bytes" | "--memory-limit-bytes" => {
                if !seen.insert(flag.as_str()) {
                    return Err(invalid(USAGE));
                }
                let value = next_str(&mut it)?
                    .parse::<u64>()
                    .map_err(|_| invalid(USAGE))?;
                match flag.as_str() {
                    "--threads" => {
                        limits.threads = usize::try_from(value).map_err(|_| invalid(USAGE))?
                    }
                    "--timeout-ms" => {
                        limits.timeout = Some(std::time::Duration::from_millis(value))
                    }
                    "--read-budget-bytes" => limits.read_bytes = value,
                    _ => limits.memory_bytes = value,
                }
            }
            "--mode" => {
                if !seen.insert("--mode") {
                    return Err(invalid("--mode 只能指定一次"));
                }
                let Some(value) = it.next() else {
                    return Err(invalid(USAGE));
                };
                #[cfg(feature = "experimental-hybrid")]
                if value == "hybrid-64k" {
                    hybrid = true;
                    continue;
                }
                if value != "whole-file" {
                    return Err(Error::new(
                        "INVALID_ARGUMENT",
                        "arguments",
                        "当前只支持整文件分析策略（whole-file），未开放混合模式",
                    ));
                }
            }
            arg if arg.starts_with('-') => {
                return Err(invalid(&format!("未知参数：{arg}；{USAGE}")));
            }
            _other => {
                return Err(Error::new(
                    "INVALID_ARGUMENT",
                    "arguments",
                    "不接受位置参数路径，请使用 --project 或 --workspace 选择受管范围",
                ));
            }
        }
    }
    if project.is_some() && !workspaces.is_empty() {
        return Err(invalid("参数冲突：--project 与 --workspace 不能同时使用"));
    }
    let execute = seen.contains("--execute");
    if execute != seen.contains("--offline")
        || (execute && (dry_run || (project.is_none() && workspaces.is_empty())))
    {
        return Err(invalid(
            "执行需明确指定范围并同时使用 --execute --offline，不能与 --dry-run 共用",
        ));
    }
    let scope = if !workspaces.is_empty() {
        DedupScope::Workspaces {
            repo,
            project: None,
            targets: workspaces,
        }
    } else {
        DedupScope::Project { repo, project }
    };
    let mut opts = DedupOptions::new(scope).cancel(super::cancellation()?);
    opts.index = index;
    #[cfg(feature = "experimental-hybrid")]
    {
        opts.hybrid = hybrid;
    }
    opts.limits = limits;
    let plan = if execute {
        engine.execute_dedup_offline(&opts)?
    } else {
        engine.plan_dedup(&opts)?
    };
    Ok(json!(plan))
}

fn next(it: &mut std::slice::Iter<'_, String>) -> Result<PathBuf> {
    it.next()
        .filter(|s| !s.is_empty() && !s.starts_with("--"))
        .map(PathBuf::from)
        .ok_or_else(|| invalid(USAGE))
}

fn next_str(it: &mut std::slice::Iter<'_, String>) -> Result<String> {
    it.next()
        .filter(|s| !s.is_empty() && !s.starts_with("--"))
        .cloned()
        .ok_or_else(|| invalid(USAGE))
}

pub fn show(data: &Value) {
    #[cfg(feature = "experimental-hybrid")]
    if let Some(h) = data.get("hybrid") {
        println!(
            "实验混合规划  整文件 {} B  固定块预计新增 {} B  合计 {} B  合并前 {} 块  拟调用 {} 次  碎片限制跳过 {} 个区间",
            h["wholeFileBytes"],
            h["additionalBytes"],
            h["totalBytes"],
            h["matchedBlocks"],
            h["plannedCalls"],
            h["extentLimitSkips"]
        );
    }
    if let Some(run) = data.get("execution") {
        println!(
            "已克隆 {} B  已确认新增共享 {} B  已验证 {} 个文件  执行跳过 {} 个文件",
            run["clonedBytes"],
            run["newlySharedBytes"],
            run["verifiedFiles"],
            run["skipped"].as_array().map_or(0, Vec::len)
        );
    }
    println!(
        "指纹命中 {}  完整哈希命中 {}  执行校验读取 {} B",
        data["summary"]["fingerprintHits"],
        data["summary"]["fullHashHits"],
        data["execution"]["verificationReadBytes"]
            .as_u64()
            .unwrap_or(0)
    );
    if let Some(note) = data["notes"].as_array().and_then(|v| {
        v.iter()
            .filter_map(Value::as_str)
            .find(|s| s.contains("SQLite"))
    }) {
        println!("{note}");
    }
    let scope = &data["scope"];
    println!(
        "去重分析（整文件规划）  模式 {}  策略 {}  范围 {}  项目 {}",
        data["mode"].as_str().unwrap_or("whole-file"),
        data["strategy"]["mode"].as_str().unwrap_or("whole-file"),
        scope["kind"].as_str().unwrap_or(""),
        scope["project"].as_str().unwrap_or("-")
    );
    println!(
        "逻辑重复 {} B  已共享 {} B  拟克隆 {} B  预计范围内减少 {} B",
        data["summary"]["logicalDuplicateBytes"],
        data["summary"]["alreadySharedBytes"],
        data["summary"]["plannedCloneBytes"],
        data["summary"]["estimatedReclaimableBytes"]
    );
    println!(
        "扫描文件 {}  参与分组 {}  跳过 {}  硬链接别名组 {}  内容组 {}  哈希读取 {} B  耗时 {} ms",
        data["summary"]["scannedFiles"],
        data["summary"]["consideredFiles"],
        data["summary"]["skippedFiles"],
        data["summary"]["hardlinkAliasGroups"],
        data["summary"]["contentGroups"],
        data["summary"]["hashReadBytes"],
        data["timings"]["totalMs"]
    );
    if let Some(roots) = scope["roots"].as_array() {
        for r in roots {
            println!(
                "  范围  {}  {}  {}",
                r["workspaceId"].as_str().unwrap_or(""),
                r["name"].as_str().unwrap_or(""),
                r["path"].as_str().unwrap_or("")
            );
        }
    }
    if let Some(groups) = data["contentGroups"].as_array() {
        for g in groups {
            println!(
                "  内容组  {}  {} 字节  主本 {}  逻辑重复 {} B  已共享 {} B  预计减少 {} B",
                g["volume"].as_str().unwrap_or(""),
                g["length"],
                g["master"].as_str().unwrap_or(""),
                g["logicalDuplicateBytes"],
                g["alreadySharedBytes"],
                g["estimatedReclaimableBytes"]
            );
        }
    }
    for w in data["warnings"].as_array().into_iter().flatten() {
        println!("提示  {}", w.as_str().unwrap_or(""));
    }
}
