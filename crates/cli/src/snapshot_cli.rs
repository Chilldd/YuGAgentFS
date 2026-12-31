use serde_json::{Value, json};
use std::path::PathBuf;
use yugfs_core::{
    workspace::{
        SnapshotCaptureScope, SnapshotCreateOptions, SnapshotInfoOptions, SnapshotListOptions,
        SnapshotPruneOptions, SnapshotRecoverOptions, SnapshotRemoveOptions,
        SnapshotRestoreOptions, VerifyMode,
    },
    *,
};

fn invalid_usage(msg: &str) -> Error {
    Error::new("INVALID_ARGUMENT", "arguments", msg)
}

pub(super) const USAGE_CREATE: &str = "用法：yugfs snapshot create [--source 路径 | --repo 路径] [--name 名称] [--scope safe|tracked|full] --source-stable [--allow-copy] [--dry-run]";
pub(super) const USAGE_LIST: &str = "用法：yugfs snapshot list [--repo 路径] [--all]";
pub(super) const USAGE_INFO: &str =
    "用法：yugfs snapshot info <目标> [--repo 路径] [--all] [--verify] [--verify-mode full|fast]";
pub(super) const USAGE_RESTORE: &str = "用法：yugfs snapshot restore <目标> [--repo 路径] [--name 名称] [--path 路径] [--all] [--allow-copy] [--dry-run]";
pub(super) const USAGE_REMOVE: &str =
    "用法：yugfs snapshot remove <目标> [--repo 路径] [--all] [--dry-run]";
pub(super) const USAGE_PRUNE: &str =
    "用法：yugfs snapshot prune [--repo 路径] [--all] [--keep N] [--dry-run]";
pub(super) const USAGE_RECOVER: &str =
    "用法：yugfs snapshot recover [目标] [--repo 路径] [--all] [--dry-run]";

pub fn create(engine: &Engine, args: &[String]) -> Result<Value> {
    let mut o = SnapshotCreateOptions::default();
    let mut seen = std::collections::HashSet::new();
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        if !seen.insert(flag.as_str()) {
            return Err(invalid_usage(USAGE_CREATE));
        }
        let mut next = || {
            it.next()
                .filter(|s| !s.is_empty() && !s.starts_with("--"))
                .cloned()
                .ok_or_else(|| invalid_usage(USAGE_CREATE))
        };
        match flag.as_str() {
            "--source" | "--repo" => o.source = next()?.into(),
            "--name" => o.name = Some(next()?),
            "--scope" => {
                o.scope = match next()?.as_str() {
                    "safe" | "safe-default" => SnapshotCaptureScope::SafeDefault,
                    "tracked" | "tracked-only" => SnapshotCaptureScope::TrackedOnly,
                    "full" | "full-with-ignored" => SnapshotCaptureScope::FullWithIgnored,
                    _ => return Err(invalid_usage(USAGE_CREATE)),
                }
            }
            "--source-stable" => o.source_stable = true,
            "--allow-copy" => o.allow_copy = true,
            "--dry-run" => o.dry_run = true,
            _ => return Err(invalid_usage(USAGE_CREATE)),
        }
    }
    o.cancel = super::cancellation()?;
    let snap = if o.dry_run {
        engine.plan_snapshot(&o)?
    } else {
        engine.create_snapshot(&o)?
    };
    Ok(json!(snap))
}

pub fn list(engine: &Engine, args: &[String]) -> Result<Value> {
    let mut repo: PathBuf = ".".into();
    let mut all = false;
    let mut seen = std::collections::HashSet::new();
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        if !seen.insert(arg.as_str()) {
            return Err(invalid_usage(USAGE_LIST));
        }
        match arg.as_str() {
            "--repo" => {
                let v = it
                    .next()
                    .filter(|s| !s.is_empty() && !s.starts_with("--"))
                    .ok_or_else(|| invalid_usage(USAGE_LIST))?;
                repo = v.into();
            }
            "--all" => all = true,
            _ => return Err(invalid_usage(USAGE_LIST)),
        }
    }
    Ok(json!(
        engine.list_snapshots(&SnapshotListOptions { repo, all })?
    ))
}

pub fn info(engine: &Engine, args: &[String]) -> Result<Value> {
    let mut o = SnapshotInfoOptions::default();
    let mut seen = std::collections::HashSet::new();
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        if arg.starts_with("--") {
            if !seen.insert(arg.as_str()) {
                return Err(invalid_usage(USAGE_INFO));
            }
            let mut next = || {
                it.next()
                    .filter(|s| !s.is_empty() && !s.starts_with("--"))
                    .cloned()
                    .ok_or_else(|| invalid_usage(USAGE_INFO))
            };
            match arg.as_str() {
                "--repo" => o.repo = next()?.into(),
                "--all" => o.all = true,
                "--verify" => o.verify = true,
                "--verify-mode" => {
                    o.verify_mode = match next()?.as_str() {
                        "full" | "full-sha256" => VerifyMode::FullSha256,
                        "fast" | "fast-trusted" => VerifyMode::FastTrusted,
                        _ => return Err(invalid_usage(USAGE_INFO)),
                    };
                }
                _ => return Err(invalid_usage(USAGE_INFO)),
            }
        } else if o.target.is_empty() && !arg.is_empty() && !arg.starts_with('-') {
            o.target = arg.clone();
        } else {
            return Err(invalid_usage(USAGE_INFO));
        }
    }
    if o.target.is_empty() {
        return Err(invalid_usage(USAGE_INFO));
    }
    Ok(json!(engine.snapshot_info(&o)?))
}

pub fn restore(engine: &Engine, args: &[String]) -> Result<Value> {
    let mut o = SnapshotRestoreOptions::default();
    let mut seen = std::collections::HashSet::new();
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        if arg.starts_with("--") {
            if !seen.insert(arg.as_str()) {
                return Err(invalid_usage(USAGE_RESTORE));
            }
            let mut next = || {
                it.next()
                    .filter(|s| !s.is_empty() && !s.starts_with("--"))
                    .cloned()
                    .ok_or_else(|| invalid_usage(USAGE_RESTORE))
            };
            match arg.as_str() {
                "--repo" => o.repo = next()?.into(),
                "--name" => o.name = Some(next()?),
                "--path" => o.path = Some(next()?.into()),
                "--all" => o.all = true,
                "--allow-copy" => o.allow_copy = true,
                "--dry-run" => o.dry_run = true,
                _ => return Err(invalid_usage(USAGE_RESTORE)),
            }
        } else if o.target.is_empty() && !arg.is_empty() && !arg.starts_with('-') {
            o.target = arg.clone();
        } else {
            return Err(invalid_usage(USAGE_RESTORE));
        }
    }
    if o.target.is_empty() {
        return Err(invalid_usage(USAGE_RESTORE));
    }
    o.cancel = super::cancellation()?;
    Ok(json!(engine.restore_snapshot(&o)?))
}

pub fn remove(engine: &Engine, args: &[String]) -> Result<Value> {
    let mut repo: PathBuf = ".".into();
    let mut target: Option<String> = None;
    let mut all = false;
    let mut dry_run = false;
    let mut seen = std::collections::HashSet::new();
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        if arg.starts_with("--") {
            if !seen.insert(arg.as_str()) {
                return Err(invalid_usage(USAGE_REMOVE));
            }
            match arg.as_str() {
                "--repo" => {
                    let v = it
                        .next()
                        .filter(|s| !s.is_empty() && !s.starts_with("--"))
                        .ok_or_else(|| invalid_usage(USAGE_REMOVE))?;
                    repo = v.into();
                }
                "--all" => all = true,
                "--dry-run" => dry_run = true,
                _ => return Err(invalid_usage(USAGE_REMOVE)),
            }
        } else if target.is_none() && !arg.is_empty() && !arg.starts_with('-') {
            target = Some(arg.clone());
        } else {
            return Err(invalid_usage(USAGE_REMOVE));
        }
    }
    let target = target.ok_or_else(|| invalid_usage(USAGE_REMOVE))?;
    let cancel = super::cancellation()?;
    Ok(json!(engine.remove_snapshot(&SnapshotRemoveOptions {
        repo,
        target,
        all,
        dry_run,
        cancel,
    })?))
}

pub fn prune(engine: &Engine, args: &[String]) -> Result<Value> {
    let mut repo: PathBuf = ".".into();
    let mut all = false;
    let mut keep: Option<usize> = None;
    let mut dry_run = false;
    let mut seen = std::collections::HashSet::new();
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        if !seen.insert(arg.as_str()) {
            return Err(invalid_usage(USAGE_PRUNE));
        }
        match arg.as_str() {
            "--repo" => {
                let v = it
                    .next()
                    .filter(|s| !s.is_empty() && !s.starts_with("--"))
                    .ok_or_else(|| invalid_usage(USAGE_PRUNE))?;
                repo = v.into();
            }
            "--all" => all = true,
            "--keep" => {
                let v = it
                    .next()
                    .and_then(|s| s.parse::<usize>().ok())
                    .ok_or_else(|| invalid_usage(USAGE_PRUNE))?;
                keep = Some(v);
            }
            "--dry-run" => dry_run = true,
            _ => return Err(invalid_usage(USAGE_PRUNE)),
        }
    }
    let cancel = super::cancellation()?;
    Ok(json!(engine.prune_snapshots(&SnapshotPruneOptions {
        repo,
        all,
        keep,
        dry_run,
        cancel,
    })?))
}

pub fn recover(engine: &Engine, args: &[String]) -> Result<Value> {
    let mut repo: PathBuf = ".".into();
    let mut target: Option<String> = None;
    let mut all = false;
    let mut dry_run = false;
    let mut seen = std::collections::HashSet::new();
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        if arg.starts_with("--") {
            if !seen.insert(arg.as_str()) {
                return Err(invalid_usage(USAGE_RECOVER));
            }
            match arg.as_str() {
                "--repo" => {
                    let v = it
                        .next()
                        .filter(|s| !s.is_empty() && !s.starts_with("--"))
                        .ok_or_else(|| invalid_usage(USAGE_RECOVER))?;
                    repo = v.into();
                }
                "--all" => all = true,
                "--dry-run" => dry_run = true,
                _ => return Err(invalid_usage(USAGE_RECOVER)),
            }
        } else if target.is_none() && !arg.is_empty() && !arg.starts_with('-') {
            target = Some(arg.clone());
        } else {
            return Err(invalid_usage(USAGE_RECOVER));
        }
    }
    let cancel = super::cancellation()?;
    Ok(json!(engine.recover_snapshots(
        &SnapshotRecoverOptions {
            repo,
            target,
            all,
            dry_run,
            cancel,
        }
    )?))
}

pub fn show(cmd: &str, data: &Value) {
    match cmd {
        "snapshot create" => {
            let m = &data["manifest"];
            let label = if data["ready"] == true {
                "已创建 Snapshot"
            } else {
                "Snapshot 预览"
            };
            println!(
                "{label}  {}  {}\n路径  {}\n文件 {}  目录 {}  逻辑 {} B",
                m["snapshotId"].as_str().unwrap_or(""),
                m["name"].as_str().unwrap_or(""),
                m["path"].as_str().unwrap_or(""),
                m["fileCount"],
                m["dirCount"],
                m["logicalBytes"]
            );
            for w in data["warnings"].as_array().into_iter().flatten() {
                println!("提示  {}", w.as_str().unwrap_or(""));
            }
        }
        "snapshot list" => {
            if let Some(root) = data["management"]["root"].as_str() {
                println!("管理根  {root}");
            }
            let rows = data["snapshots"].as_array();
            if rows.is_none_or(|r| r.is_empty()) {
                println!("无已登记 Snapshot");
            } else if let Some(rows) = rows {
                for row in rows {
                    println!(
                        "{}  {}  [{}]  {} B  {}",
                        row["snapshotId"].as_str().unwrap_or(""),
                        row["name"].as_str().unwrap_or(""),
                        row["status"].as_str().unwrap_or(""),
                        row["logicalBytes"],
                        row["path"].as_str().unwrap_or("")
                    );
                }
            }
        }
        "snapshot info" => {
            println!(
                "{}  {}  [{}]\n路径  {}\n文件 {}  目录 {}  逻辑 {} B",
                data["snapshotId"].as_str().unwrap_or(""),
                data["name"].as_str().unwrap_or(""),
                data["status"].as_str().unwrap_or(""),
                data["path"].as_str().unwrap_or(""),
                data["fileCount"],
                data["dirCount"],
                data["logicalBytes"]
            );
            if !data["integrityVerified"].is_null() {
                println!("内容完整性校验  {}", data["integrityVerified"]);
            }
            for w in data["warnings"].as_array().into_iter().flatten() {
                println!("提示  {}", w.as_str().unwrap_or(""));
            }
        }
        "snapshot restore" => {
            let verb = if data["dryRun"] == true {
                "恢复预览"
            } else {
                "已恢复 Snapshot"
            };
            println!(
                "{verb}  {} -> {}\n逻辑 {} B  克隆 {} B  写入 {} B",
                data["snapshotId"].as_str().unwrap_or(""),
                data["targetPath"].as_str().unwrap_or(""),
                data["counts"]["logicalBytes"],
                data["counts"]["clonedBytes"],
                data["counts"]["writtenBytes"]
            );
        }
        "snapshot remove" => {
            let verb = if data["dryRun"] == true {
                "计划移除"
            } else {
                "已移除"
            };
            println!(
                "{verb}  {}  目录已删 {}  记录已删 {}  Git引用已删 {}",
                data["snapshot"]["snapshotId"].as_str().unwrap_or(""),
                data["directoryRemoved"],
                data["recordRemoved"],
                data["gitRefRemoved"]
            );
        }
        "snapshot prune" => {
            println!(
                "Snapshot 清理  扫描 {}  移除 {}  跳过 {}  失败 {}",
                data["scanned"], data["removed"], data["skipped"], data["failed"]
            );
        }
        "snapshot recover" => {
            println!(
                "Snapshot 恢复  扫描 {}  恢复 {}  跳过 {}  失败 {}",
                data["scanned"], data["recovered"], data["skipped"], data["failed"]
            );
        }
        _ => {}
    }
}
