use serde_json::{Value, json};
use std::sync::OnceLock;
use windows::Win32::System::Console::*;
use yugfs_core::*;
static CANCEL: OnceLock<CancelToken> = OnceLock::new();
extern "system" fn signal(kind: u32) -> windows::core::BOOL {
    if (kind == CTRL_C_EVENT || kind == CTRL_BREAK_EVENT)
        && let Some(token) = CANCEL.get()
    {
        token.cancel();
        return true.into();
    }
    false.into()
}
fn invalid() -> Error {
    Error::new(
        "INVALID_ARGUMENT",
        "arguments",
        "用法：yugfs --version | init [--repo 路径] [--root 目录] | workspace create|derive|apply|stats|list|info|remove|recover|prune-git|lease ... | snapshot create|list|info|restore|remove|prune|recover ... | baseline create|list|info|remove|prune|recover|apply ... | stats [--repo 路径] [--all] [--deep] | stats summary|history|dedup|versions|compare|capacity|sample|export|status|prune ... | dedup [--project KEY | --workspace ID ...] [--dry-run | --execute --offline] | doctor [源 目标] | clone 源 目标 [--mode clone|clone-only|copy|auto] [--threads N] [--dry-run] | volume list|info ID|mount ID [--home 路径]|create 路径 --size 52GB [--auto-mount]|recover [--dry-run] [--home 路径] [ID]|compact-preflight ID [--home 路径]|automount enable|disable|status ID。均支持 --json",
    )
}
fn cancellation() -> Result<CancelToken> {
    let token = CANCEL.get_or_init(CancelToken::default);
    unsafe { SetConsoleCtrlHandler(Some(signal), true)? }
    Ok(token.clone())
}
fn progress(p: Progress) {
    eprintln!("{} · {} 个文件", p.stage, p.files);
}
fn execute(args: &[String]) -> Result<Value> {
    let engine = Engine::new();
    match args {
        [flag] if flag == "--version" || flag == "-V" => Ok(json!(stats::current_build_identity())),
        [cmd, opts @ ..] if cmd == "init" => workspace_cli::init(opts),
        [cmd, sub, opts @ ..] if cmd == "workspace" && sub == "create" => {
            workspace_cli::create(&engine, opts)
        }
        [cmd, sub, opts @ ..] if cmd == "workspace" && sub == "derive" => {
            workspace_cli::derive(&engine, opts)
        }
        [cmd, sub, opts @ ..] if cmd == "workspace" && sub == "apply" => {
            workspace_cli::apply(&engine, opts)
        }
        [cmd, sub, opts @ ..] if cmd == "workspace" && sub == "stats" => {
            workspace_cli::stats(&engine, opts)
        }
        [cmd, sub, opts @ ..] if cmd == "workspace" && sub == "settle" => {
            workspace_cli::settle(opts)
        }
        [cmd, sub, opts @ ..] if cmd == "workspace" && sub == "list" => {
            workspace_cli::list(&engine, opts)
        }
        [cmd, sub, opts @ ..] if cmd == "workspace" && sub == "info" => {
            workspace_cli::info(&engine, opts)
        }
        [cmd, sub, opts @ ..] if cmd == "workspace" && sub == "remove" => {
            workspace_cli::remove(&engine, opts)
        }
        [cmd, sub, opts @ ..] if cmd == "workspace" && sub == "recover" => {
            workspace_cli::recover(&engine, opts)
        }
        [cmd, sub, opts @ ..] if cmd == "workspace" && sub == "prune-git" => {
            workspace_cli::prune_git(&engine, opts)
        }
        [cmd, sub, action, opts @ ..] if cmd == "workspace" && sub == "lease" => {
            workspace_cli::lease(&engine, action, opts)
        }
        [cmd, sub, opts @ ..] if cmd == "baseline" && sub == "create" => {
            baseline_cli::create(&engine, opts)
        }
        [cmd, sub, opts @ ..] if cmd == "baseline" && sub == "list" => {
            baseline_cli::list(&engine, opts)
        }
        [cmd, sub, opts @ ..] if cmd == "baseline" && sub == "info" => {
            baseline_cli::info(&engine, opts)
        }
        [cmd, sub, opts @ ..] if cmd == "baseline" && sub == "remove" => {
            baseline_cli::remove(&engine, opts)
        }
        [cmd, sub, opts @ ..] if cmd == "baseline" && sub == "prune" => {
            baseline_cli::prune(&engine, opts)
        }
        [cmd, sub, opts @ ..] if cmd == "baseline" && sub == "recover" => {
            baseline_cli::recover(&engine, opts)
        }
        [cmd, sub, opts @ ..] if cmd == "baseline" && sub == "apply" => {
            baseline_cli::apply(&engine, opts)
        }
        [cmd, sub, opts @ ..] if cmd == "snapshot" && sub == "create" => {
            snapshot_cli::create(&engine, opts)
        }
        [cmd, sub, opts @ ..] if cmd == "snapshot" && sub == "list" => {
            snapshot_cli::list(&engine, opts)
        }
        [cmd, sub, opts @ ..] if cmd == "snapshot" && sub == "info" => {
            snapshot_cli::info(&engine, opts)
        }
        [cmd, sub, opts @ ..] if cmd == "snapshot" && sub == "restore" => {
            snapshot_cli::restore(&engine, opts)
        }
        [cmd, sub, opts @ ..] if cmd == "snapshot" && sub == "remove" => {
            snapshot_cli::remove(&engine, opts)
        }
        [cmd, sub, opts @ ..] if cmd == "snapshot" && sub == "prune" => {
            snapshot_cli::prune(&engine, opts)
        }
        [cmd, sub, opts @ ..] if cmd == "snapshot" && sub == "recover" => {
            snapshot_cli::recover(&engine, opts)
        }
        [cmd, sub, opts @ ..] if cmd == "stats" && stats_cli::is_subcommand(sub) => {
            match sub.as_str() {
                "summary" => stats_cli::summary(opts),
                "history" => stats_cli::history(opts, false),
                "dedup" => stats_cli::history(opts, true),
                "versions" => stats_cli::versions(opts),
                "compare" => stats_cli::compare(opts),
                "capacity" => stats_cli::capacity(opts),
                "sample" => stats_cli::sample(&engine, opts, cancellation()?),
                "status" => stats_cli::status(opts),
                "prune" => stats_cli::prune(opts),
                _ => Err(invalid()),
            }
        }
        [cmd, opts @ ..] if cmd == "stats" => global_stats(&engine, opts),
        [cmd, op, id, opts @ ..] if cmd == "volume" && op == "compact-preflight" => match opts {
            [] => Ok(json!(volume::compact::preflight_compact(id, None)?)),
            [flag, home] if flag == "--home" => Ok(json!(volume::compact::preflight_compact(
                id,
                Some(std::path::Path::new(home))
            )?)),
            _ => Err(invalid()),
        },
        [cmd, op] if cmd == "volume" && op == "list" => Ok(json!(volume::list()?)),
        [cmd, op, id] if cmd == "volume" && op == "info" => Ok(json!(volume::info(id)?)),
        [cmd, op, id, opts @ ..] if cmd == "volume" && op == "mount" => match opts {
            [] => Ok(json!(volume::mount(id)?)),
            [flag, home] if flag == "--home" => Ok(json!(volume::mount_in(id, home)?)),
            _ => Err(invalid()),
        },
        [cmd, op, path, opts @ ..] if cmd == "volume" && op == "create" => {
            let mut size: Option<u64> = None;
            let mut auto_mount = false;
            let mut sparse_opt: Option<bool> = None;
            let mut it = opts.iter();
            while let Some(opt) = it.next() {
                match opt.as_str() {
                    "--size" if size.is_none() => {
                        let raw = it.next().ok_or_else(invalid)?;
                        let bytes = raw
                            .strip_suffix("GiB")
                            .or_else(|| raw.strip_suffix("GB"))
                            .and_then(|n| n.parse::<u64>().ok())
                            .and_then(|n| n.checked_mul(1 << 30))
                            .ok_or_else(invalid)?;
                        size = Some(bytes);
                    }
                    "--auto-mount" if !auto_mount => auto_mount = true,
                    "--sparse" if sparse_opt.is_none() => sparse_opt = Some(true),
                    "--no-sparse" if sparse_opt.is_none() => sparse_opt = Some(false),
                    _ => return Err(invalid()),
                }
            }
            let bytes = size.ok_or_else(invalid)?;
            Ok(json!(volume::create_with_sparse_options(
                path,
                bytes,
                auto_mount,
                sparse_opt.unwrap_or(true),
            )?))
        }
        [cmd, op, opts @ ..] if cmd == "volume" && op == "recover" => {
            let mut dry_run = false;
            let mut home: Option<std::path::PathBuf> = None;
            let mut volume_id: Option<String> = None;
            let mut it = opts.iter();
            while let Some(opt) = it.next() {
                match opt.as_str() {
                    "--dry-run" if !dry_run => dry_run = true,
                    "--home" if home.is_none() => {
                        let raw = it.next().ok_or_else(invalid)?;
                        home = Some(std::path::PathBuf::from(raw));
                    }
                    arg if !arg.starts_with('-') && volume_id.is_none() => {
                        volume_id = Some(arg.to_string());
                    }
                    _ => return Err(invalid()),
                }
            }
            Ok(json!(volume::recover(&volume::VolumeRecoverOptions {
                home,
                dry_run,
                volume_id,
            })?))
        }
        [cmd, op, action, id] if cmd == "volume" && op == "automount" => match action.as_str() {
            "enable" => Ok(json!(volume::enable_auto_mount(id)?)),
            "disable" => Ok(json!(volume::disable_auto_mount(id)?)),
            "status" => Ok(json!(volume::auto_mount_status(id)?)),
            _ => Err(invalid()),
        },
        [cmd] if cmd == "doctor" => Ok(doctor_summary(&engine)?),
        [cmd, a, b] if cmd == "doctor" => Ok(json!(engine.probe(a, b)?)),
        [cmd, opts @ ..] if cmd == "dedup" => dedup_cli::run(&engine, opts),
        [cmd, src, dst, opts @ ..] if cmd == "clone" => {
            let mut mode = None;
            let mut threads = None;
            let mut dry = false;
            let mut it = opts.iter();
            while let Some(opt) = it.next() {
                match opt.as_str() {
                    "--dry-run" if !dry => dry = true,
                    "--mode" if mode.is_none() => {
                        mode = Some(match it.next().map(String::as_str) {
                            Some("clone") => CloneMode::Clone,
                            Some("clone-only") => CloneMode::CloneOnly,
                            Some("copy") => CloneMode::Copy,
                            Some("auto") => CloneMode::Auto,
                            _ => return Err(invalid()),
                        })
                    }
                    "--threads" if threads.is_none() => {
                        threads = Some(it.next().and_then(|s| s.parse().ok()).ok_or_else(invalid)?)
                    }
                    _ => return Err(invalid()),
                }
            }
            let engine = if let Some(n) = threads {
                Engine::builder().threads(n).build()?
            } else {
                engine
            };
            let token = cancellation()?;
            let req = engine
                .clone_path(src, dst)
                .mode(mode.unwrap_or_default())
                .cancel_token(token)
                .on_progress(progress);
            if dry {
                Ok(json!(req.plan()?))
            } else {
                Ok(json!(req.run()?))
            }
        }
        _ => Err(invalid()),
    }
}
fn main() -> std::process::ExitCode {
    let mut args = Vec::new();
    let mut json_mode = false;
    let mut bad = false;
    for a in std::env::args_os().skip(1) {
        if a == "--json" {
            json_mode = true
        } else if let Ok(s) = a.into_string() {
            args.push(s)
        } else {
            bad = true
        }
    }
    let command = if matches!(args.as_slice(), [flag] if flag == "--version" || flag == "-V") {
        "version".to_owned()
    } else if args.first().is_some_and(|s| s == "stats")
        && args.get(1).is_some_and(|s| stats_cli::is_subcommand(s))
    {
        format!("stats {}", args[1])
    } else if args
        .first()
        .is_some_and(|s| s == "volume" || s == "workspace" || s == "baseline" || s == "snapshot")
    {
        args.iter().take(2).cloned().collect::<Vec<_>>().join(" ")
    } else {
        args.first().cloned().unwrap_or_default()
    };

    // 专用流式导出：直接输出 JSONL/JSON 流，不套用普通 JSON envelope（与 --json 互斥）
    if !bad && command == "stats export" {
        if json_mode {
            let err = Error::new(
                "INVALID_ARGUMENT",
                "arguments",
                "stats export 使用 --format jsonl|json 控制导出格式，请勿与 --json 同时使用",
            );
            let id = operation_id();
            println!(
                "{}",
                json!({"schemaVersion":1,"operationId":id,"command":command,"success":false,"status":"failed","data":Value::Null,"error":err,"warnings":[]})
            );
            return err.exit_code().into();
        }
        return match stats_cli::export_to_stdout(&args[2..]) {
            Ok(()) => 0.into(),
            Err(e) => {
                eprintln!("{e}");
                e.exit_code().into()
            }
        };
    }

    let id = operation_id();
    let op_scope = stats::CliOperationScope::enter(&id);
    let result = if bad { Err(invalid()) } else { execute(&args) };
    let resolved_id = op_scope
        .resolved_operation_id()
        .unwrap_or_else(|| id.clone());
    drop(op_scope);
    let (data, error, exit, status) = match result {
        Ok(data) => (data, None, 0, "completed"),
        Err(mut e) => {
            let n = e.exit_code();
            (
                e.data.take().map_or(Value::Null, |b| *b),
                Some(e),
                n,
                if n == 130 { "cancelled" } else { "failed" },
            )
        }
    };
    let warnings = data
        .get("warnings")
        .or_else(|| data.get("workspace").and_then(|w| w.get("warnings")))
        .or_else(|| data.get("baseline").and_then(|b| b.get("warnings")))
        .cloned()
        .unwrap_or_else(|| json!([]));
    if json_mode {
        println!(
            "{}",
            json!({"schemaVersion":1,"operationId":data.get("operationId").and_then(Value::as_str).unwrap_or(&resolved_id),"command":command,"success":exit==0,"status":status,"data":data,"error":error,"warnings":warnings})
        )
    } else {
        if let Some(e) = error {
            eprintln!("{e}")
        }
        if !data.is_null() {
            show(&command, &data)
        }
    }
    exit.into()
}
fn show(cmd: &str, v: &Value) {
    if matches!(
        cmd,
        "init"
            | "workspace create"
            | "workspace derive"
            | "workspace apply"
            | "workspace stats"
            | "workspace settle"
            | "workspace list"
            | "workspace info"
            | "workspace remove"
            | "workspace recover"
            | "workspace prune-git"
            | "workspace lease"
    ) {
        return workspace_cli::show(cmd, v);
    }
    if cmd.starts_with("baseline ") {
        return baseline_cli::show(cmd, v);
    }
    if cmd.starts_with("snapshot ") {
        return snapshot_cli::show(cmd, v);
    }
    if cmd == "version" || cmd.starts_with("stats ") {
        return stats_cli::show(cmd, v);
    }
    if cmd == "stats" {
        println!(
            "全局统计  工作空间 {}  Snapshot {}  Baseline {}\n逻辑总量 {} B  累计克隆 {} B  累计写入 {} B",
            v["workspaceCount"],
            v["snapshotCount"],
            v["baselineCount"],
            v["totalWorkspaceLogicalBytes"],
            v["totalClonedBytes"],
            v["totalWrittenBytes"]
        );
        if let Some(free) = v["volumeFreeBytes"].as_u64() {
            println!("ReFS 卷剩余  {free} B");
        }
        if let Some(alloc) = v["vhdxHostAllocatedBytes"].as_u64() {
            let ratio = v["vhdxBloatRatio"]
                .as_f64()
                .map(|r| format!("{r:.2}x"))
                .unwrap_or_else(|| "-".into());
            println!("VHDX 宿主分配  {alloc} B  膨胀比 {ratio}");
        }
        if let Some(d) = v["deep"].as_object() {
            println!(
                "深度物理簇分析  独享簇 {} B  共享簇 {} B  去重物理 {} B  未落盘/空洞 {} B  耗时 {} ms",
                d["uniquePhysicalClusterBytes"],
                d["sharedPhysicalClusterBytes"],
                d["dedupedTotalPhysicalBytes"],
                d["unallocatedOrDelayedBytes"],
                d["probeMs"]
            );
        }
        return;
    }
    if cmd == "volume compact-preflight" {
        println!(
            "VHDX Compact 预检  {}  可压缩 {}  管理员 {}  活跃租约 {}  活跃锁 {}",
            v["volumeId"].as_str().unwrap_or(""),
            v["canCompact"],
            v["isAdmin"],
            v["activeLeases"],
            v["activeLocks"]
        );
        for b in v["blockers"].as_array().into_iter().flatten() {
            println!("  阻断  {}", b.as_str().unwrap_or(""));
        }
        for w in v["warnings"].as_array().into_iter().flatten() {
            println!("  警告  {}", w.as_str().unwrap_or(""));
        }
        for s in v["suggestions"].as_array().into_iter().flatten() {
            println!("  建议  {}", s.as_str().unwrap_or(""));
        }
        return;
    }
    fn volume(v: &Value) {
        println!(
            "{}  {}  每簇 {} B  剩余 {} B  块引用计数 {}",
            v["volume"], v["fileSystem"], v["clusterBytes"], v["freeBytes"], v["blockRefcounting"]
        );
    }
    match cmd {
        "doctor" if v.get("currentVolume").is_some() => {
            volume(&v["currentVolume"]);
            if let Some(admin) = v["isAdmin"].as_bool() {
                println!(
                    "权限  {}  线程上限 {}",
                    if admin { "管理员" } else { "普通用户" },
                    v["threadLimit"]
                );
            }
            if let Some(git) = v["git"].as_object() {
                if git.get("available") == Some(&Value::Bool(true)) {
                    println!(
                        "Git   {}",
                        git.get("version").and_then(Value::as_str).unwrap_or("可用")
                    );
                } else {
                    println!(
                        "Git   不可用（{}）",
                        git.get("error")
                            .and_then(Value::as_str)
                            .unwrap_or("未知错误")
                    );
                }
            }
            if let Some(vols) = v["managedVolumes"].as_array() {
                for mv in vols {
                    let am = match mv["autoMountEnabled"].as_bool() {
                        Some(true) => "已开启",
                        Some(false) => "未开启",
                        None => "未知",
                    };
                    let risk = mv["capacity"]["risk"].as_str().unwrap_or("unknown");
                    let bloat = mv["capacity"]["bloatRatio"]
                        .as_f64()
                        .map(|r| format!("{r:.2}x"))
                        .unwrap_or_else(|| "-".into());
                    println!(
                        "受管卷 {}  已挂载 {}  开机自动挂载 {}  ReFS 剩余 {} B  宿主分配 {} B  宿主剩余 {} B  容量风险 {}  膨胀比 {}",
                        mv["volumeId"].as_str().unwrap_or(""),
                        mv["mounted"],
                        am,
                        mv["freeBytes"],
                        mv["hostAllocatedBytes"],
                        mv["hostFreeBytes"],
                        risk,
                        bloat
                    );
                    if let Some(suggestions) = mv["capacity"]["suggestions"].as_array() {
                        for s in suggestions {
                            if let Some(msg) = s.as_str() {
                                println!("  建议  {msg}");
                            }
                        }
                    }
                }
            }
            if let Some(warnings) = v["warnings"].as_array() {
                for w in warnings {
                    if let Some(msg) = w.as_str() {
                        println!("提示  {msg}");
                    }
                }
            }
        }
        "dedup" => dedup_cli::show(v),
        "doctor" | "clone" => {
            let p = v.get("probe").unwrap_or(v);
            print!("源 {}  ", p["sourceType"]);
            volume(&p["source"]);
            print!("目标  ");
            volume(&p["destination"]);
            println!("同卷 {}", p["sameVolume"]);
            if let Some(msg) = p["cloneUnavailable"]["message"].as_str() {
                println!("块克隆不可用  {msg}")
            }
            if cmd == "clone" {
                println!(
                    "请求 {}  实际 {}  已发布 {}",
                    v["requestedMode"], v["actualMode"], v["published"]
                );
                for (key, label) in [("planned", "计划"), ("actual", "完成")] {
                    if let Some(c) = v.get(key) {
                        println!(
                            "{label}  逻辑 {} B  克隆 {} B  写入 {} B  失败 {}  未完成 {}",
                            c["logicalBytes"],
                            c["clonedBytes"],
                            c["writtenBytes"],
                            c["failed"],
                            c["unfinished"]
                        )
                    }
                }
                if let Some(warnings) = v["warnings"].as_array() {
                    for warning in warnings {
                        println!("提示  {warning}")
                    }
                }
                if !v["cleanup"]["residual"].is_null() {
                    println!("清理残留  {}", v["cleanup"])
                }
            }
        }
        "volume automount" => {
            let enabled = v["enabled"].as_bool().unwrap_or(false);
            println!(
                "卷 {}  开机自动挂载 {}  任务 {}",
                v["volumeId"].as_str().unwrap_or(""),
                if enabled { "已开启" } else { "未开启" },
                v["taskPath"].as_str().unwrap_or("")
            );
            if enabled {
                println!(
                    "触发 {}  账户 {}  状态 {}  可执行文件 {}",
                    v["trigger"].as_str().unwrap_or("未知"),
                    v["runAs"].as_str().unwrap_or("未知"),
                    v["state"].as_str().unwrap_or("未知"),
                    v["executable"].as_str().unwrap_or("未知")
                );
                if let Some(reg) = v["registry"].as_str() {
                    println!("登记目录 {reg}");
                }
                if v["executableExists"] == Value::Bool(false) {
                    println!(
                        "提示  任务指向的可执行文件不存在，请以管理员重新执行 yugfs volume automount enable 更新"
                    );
                }
            }
        }
        "volume recover" => {
            let label = if v["dryRun"] == true {
                "卷恢复预览"
            } else {
                "卷恢复完成"
            };
            println!(
                "{label}  扫描 {}  已恢复 {}  需人工处理 {}  跳过 {}  失败 {}",
                v["scanned"], v["recovered"], v["manualRequired"], v["skipped"], v["failed"]
            );
            for item in v["items"].as_array().into_iter().flatten() {
                let id_str = item["volumeId"]
                    .as_str()
                    .or_else(|| item["operationId"].as_str())
                    .or_else(|| item["volumeGuid"].as_str())
                    .unwrap_or("-");
                let stage_str = item["stage"].as_str().unwrap_or("-");
                println!(
                    "  {}  [{} / {} -> {}]",
                    id_str,
                    item["kind"].as_str().unwrap_or(""),
                    stage_str,
                    item["action"].as_str().unwrap_or("")
                );
                if let Some(host) = item["hostRoot"].as_str() {
                    println!("    宿主  {host}");
                }
                if let Some(reason) = item["reason"].as_str() {
                    println!("    原因  {reason}");
                }
                if let Some(suggestion) = item["suggestion"].as_str() {
                    println!("    建议  {suggestion}");
                }
            }
            for w in v["warnings"].as_array().into_iter().flatten() {
                if let Some(msg) = w.as_str() {
                    println!("提示  {msg}");
                }
            }
        }
        "volume list" => {
            if let Some(rows) = v["volumes"].as_array() {
                for row in rows {
                    show("volume info", row)
                }
            }
            if let Some(errors) = v["errors"].as_array() {
                for e in errors {
                    eprintln!("卷检查失败  {e}")
                }
            }
        }
        _ => {
            println!(
                "卷 {}  镜像 {}  入口 {}",
                v["volumeId"],
                v["image"],
                v.get("mounts").unwrap_or(&v["mount"])
            );
            if let Some(c) = v.get("capabilities").filter(|c| !c.is_null()) {
                volume(c)
            }
            if v["managed"] == true {
                println!(
                    "虚拟容量 {} B  镜像长度 {} B  宿主分配 {} B  宿主剩余 {} B",
                    v["virtualBytes"],
                    v["imageLength"],
                    v["hostAllocatedBytes"],
                    v["hostFreeBytes"]
                );
                if let Some(am) = v.get("autoMount").filter(|a| !a.is_null()) {
                    if am["enabled"] == Value::Bool(true) {
                        println!(
                            "开机自动挂载 已开启（任务 {}）",
                            am["taskPath"].as_str().unwrap_or("")
                        );
                    } else {
                        println!("开机自动挂载 未开启");
                    }
                }
            }
        }
    }
}
mod baseline_cli;
mod dedup_cli;
mod snapshot_cli;
mod stats_cli;
mod workspace_cli;

fn global_stats(engine: &Engine, args: &[String]) -> Result<Value> {
    let mut repo = std::path::PathBuf::from(".");
    let mut all = false;
    let mut deep = false;
    let mut seen = std::collections::HashSet::new();
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        if !seen.insert(flag.as_str()) {
            return Err(invalid());
        }
        match flag.as_str() {
            "--repo" => {
                let v = it
                    .next()
                    .filter(|s| !s.is_empty() && !s.starts_with("--"))
                    .ok_or_else(invalid)?;
                repo = v.into();
            }
            "--all" => all = true,
            "--deep" => deep = true,
            _ => return Err(invalid()),
        }
    }
    let ws_list = engine.list_workspaces(&workspace::ListOptions {
        repo: repo.clone(),
        all,
    })?;
    let snap_count = engine
        .list_snapshots(&workspace::SnapshotListOptions {
            repo: repo.clone(),
            all,
        })
        .map(|s| s.snapshots.len() as u64)
        .unwrap_or(0);
    let bl_count = engine
        .list_baselines(&workspace::BaselineListOptions {
            repo: repo.clone(),
            all,
        })
        .map(|b| b.baselines.len() as u64)
        .unwrap_or(0);

    let mut total_logical = 0u64;
    let mut total_cloned = 0u64;
    let mut total_written = 0u64;
    let mut active_paths: Vec<std::path::PathBuf> = vec![];
    for ws in &ws_list.workspaces {
        if let Some(st) = &ws.stats_summary {
            total_logical = total_logical.saturating_add(st.counts.logical_bytes);
            total_cloned = total_cloned.saturating_add(st.counts.cloned_bytes);
            total_written = total_written.saturating_add(st.counts.written_bytes);
        }
        if ws.directory_exists && ws.identity_matched {
            active_paths.push(ws.path.clone());
        }
    }

    let cap = volume::check_volume_capacity(&repo, 0).ok();
    let deep_stats = if deep {
        // 同时纳入当前仓库的同卷 Git worktree（含 T3 外部 worktree），按规范路径去重
        if let Ok(git_wts) = workspace::discover_repo_same_volume_worktrees(&repo) {
            for wt in git_wts {
                if !active_paths.iter().any(|p| {
                    p.to_string_lossy()
                        .eq_ignore_ascii_case(&wt.to_string_lossy())
                }) {
                    active_paths.push(wt);
                }
            }
        }
        if !active_paths.is_empty() {
            let cancel = cancellation()?;
            let refs: Vec<&std::path::Path> = active_paths
                .iter()
                .map(std::path::PathBuf::as_path)
                .collect();
            Some(stats::probe_deep_clusters_multi(
                &refs,
                &stats::DeepProbeOptions {
                    measurement_scope: "global-workspaces".into(),
                    cloned_bytes_reported: Some(total_cloned),
                    cancel,
                    ..Default::default()
                },
            )?)
        } else {
            None
        }
    } else {
        None
    };

    let global = stats::GlobalStats {
        workspace_count: ws_list.workspaces.len() as u64,
        snapshot_count: snap_count,
        baseline_count: bl_count,
        total_workspace_logical_bytes: total_logical,
        total_cloned_bytes: total_cloned,
        total_written_bytes: total_written,
        volume_free_bytes: cap.as_ref().and_then(|c| c.volume_free_bytes),
        volume_used_bytes: cap.as_ref().and_then(|c| c.volume_used_bytes),
        vhdx_host_allocated_bytes: cap.as_ref().and_then(|c| c.host_allocated_bytes),
        vhdx_host_free_bytes: cap.as_ref().and_then(|c| c.host_free_bytes),
        vhdx_bloat_ratio: cap.as_ref().and_then(|c| c.bloat_ratio),
        deep: deep_stats,
    };
    Ok(json!(global))
}

fn doctor_summary(engine: &Engine) -> Result<Value> {
    let current = engine.inspect_volume(".")?;
    let current_capacity = volume::check_volume_capacity(std::path::Path::new("."), 0).ok();
    let is_admin = volume::is_admin();
    let mut warnings: Vec<String> = vec![];
    if !current.can_clone() {
        warnings.push(
            "当前目录所在卷不支持 ReFS 块克隆，工作空间需位于受管 ReFS 卷或本机 Dev Drive ReFS 卷内"
                .into(),
        );
    }
    let git = match workspace::git_version() {
        Ok(ver) => json!({ "available": true, "version": ver }),
        Err(e) => {
            warnings.push(format!("未在 PATH 中检测到可用 Git：{}", e.message));
            json!({ "available": false, "version": Value::Null, "error": e.message })
        }
    };
    let mut managed_volumes = vec![];
    match volume::list() {
        Ok(inv) => {
            for v in inv.volumes.into_iter().filter(|v| v.managed) {
                let am_enabled = v.auto_mount.as_ref().map(|a| a.enabled);
                let am_exe_exists = v.auto_mount.as_ref().and_then(|a| a.executable_exists);
                if !v.mounted {
                    if am_enabled == Some(true) {
                        warnings.push(format!(
                            "受管卷 {} 已开启开机自动挂载但当前未挂载，可由管理员执行 yugfs volume mount {} 手动恢复，并运行 yugfs volume automount status {} 检查计划任务状态",
                            v.volume_id, v.volume_id, v.volume_id
                        ));
                    } else {
                        warnings.push(format!(
                            "受管卷 {} 当前未挂载，系统重启后请由管理员执行 yugfs volume mount {} 恢复，或执行 yugfs volume automount enable {} 开启开机自动挂载",
                            v.volume_id, v.volume_id, v.volume_id
                        ));
                    }
                }
                if am_enabled == Some(true) && am_exe_exists == Some(false) {
                    warnings.push(format!(
                        "受管卷 {} 的开机自动挂载任务指向的可执行文件已不存在，请由管理员重新执行 yugfs volume automount enable {} 更新",
                        v.volume_id, v.volume_id
                    ));
                }
                let cap = volume::evaluate_managed_volume_capacity(&v, 0);
                for w in &cap.warnings {
                    if !warnings.contains(w) {
                        warnings.push(w.clone());
                    }
                }
                managed_volumes.push(json!({
                    "volumeId": v.volume_id,
                    "mounted": v.mounted,
                    "mounts": v.mounts,
                    "virtualBytes": v.virtual_bytes,
                    "freeBytes": v.capabilities.as_ref().and_then(|c| c.free_bytes),
                    "imageLength": v.image_length,
                    "hostAllocatedBytes": v.host_allocated_bytes,
                    "hostFreeBytes": v.host_free_bytes,
                    "capacity": cap,
                    "autoMountEnabled": am_enabled,
                    "autoMountTaskPath": v.auto_mount.as_ref().map(|a| a.task_path.as_str()),
                    "autoMountExecutableExists": am_exe_exists,
                }));
            }
            for err in inv.errors {
                warnings.push(format!("受管卷诊断异常：{}", err.message));
            }
        }
        Err(e) => {
            warnings.push(format!("未能枚举受管卷信息：{}", e.message));
        }
    }
    if let Some(ref cap) = current_capacity
        && !cap.managed
    {
        for w in &cap.warnings {
            if !warnings.contains(w) {
                warnings.push(w.clone());
            }
        }
    }
    if let Ok(home) = std::env::var("YUGFS_HOME")
        .map(std::path::PathBuf::from)
        .or_else(|_| {
            std::env::var("LOCALAPPDATA").map(|p| std::path::PathBuf::from(p).join("YuG-Agents-FS"))
        })
        && let Ok(pending) = volume::pending_journal_files(&home)
        && !pending.is_empty()
    {
        warnings.push(format!(
            "检测到 {} 条未清理的建卷操作日志，建议运行 yugfs volume recover --dry-run 核查卷状态",
            pending.len()
        ));
    }
    Ok(json!({
        "currentVolume": current,
        "currentCapacity": current_capacity,
        "threadLimit": engine.thread_limit(),
        "isAdmin": is_admin,
        "git": git,
        "managedVolumes": managed_volumes,
        "warnings": warnings,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn volume_recover_cli_parses_options_and_rejects_bad_flags() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("reg");
        std::fs::create_dir_all(&home).unwrap();
        let home_str = home.to_string_lossy().to_string();

        let args = vec![
            "volume".to_string(),
            "recover".to_string(),
            "--dry-run".to_string(),
            "--home".to_string(),
            home_str.clone(),
            "deadbeef-0000".to_string(),
        ];
        let val = execute(&args).unwrap();
        assert_eq!(val["dryRun"], true);
        assert_eq!(val["scanned"], 0);
        assert_eq!(val["recovered"], 0);
        assert_eq!(val["manualRequired"], 0);
        assert_eq!(val["failed"], 0);

        let all_dry = vec![
            "volume".to_string(),
            "recover".to_string(),
            "--dry-run".to_string(),
            "--home".to_string(),
            home_str.clone(),
        ];
        let all_val = execute(&all_dry).unwrap();
        assert_eq!(all_val["dryRun"], true);
        assert_eq!(all_val["recovered"], 0);
        assert_eq!(all_val["failed"], 0);

        // 非法参数返回 INVALID_ARGUMENT
        let bad = vec![
            "volume".to_string(),
            "recover".to_string(),
            "--unknown".to_string(),
        ];
        assert_eq!(execute(&bad).unwrap_err().code, "INVALID_ARGUMENT");

        // 非法 ID 返回 PATH_UNSAFE
        let unsafe_id = vec![
            "volume".to_string(),
            "recover".to_string(),
            "--home".to_string(),
            home_str,
            "../escape".to_string(),
        ];
        assert_eq!(execute(&unsafe_id).unwrap_err().code, "PATH_UNSAFE");

        // workspace derive 互斥参数检查
        let conflict_derive = vec![
            "workspace".to_string(),
            "derive".to_string(),
            "--ref".to_string(),
            "HEAD".to_string(),
            "--current".to_string(),
        ];
        assert_eq!(
            execute(&conflict_derive).unwrap_err().code,
            "INVALID_ARGUMENT"
        );

        // snapshot info 缺少目标检查
        let bad_snap = vec!["snapshot".to_string(), "info".to_string()];
        assert_eq!(execute(&bad_snap).unwrap_err().code, "INVALID_ARGUMENT");

        // stats 非法参数检查
        let bad_stats = vec!["stats".to_string(), "--unknown".to_string()];
        assert_eq!(execute(&bad_stats).unwrap_err().code, "INVALID_ARGUMENT");
    }
}
