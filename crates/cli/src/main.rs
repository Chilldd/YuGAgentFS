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
        "用法：yugfs init [--repo 路径] [--root 目录] | workspace create|list|info|remove|recover|prune-git|lease ... | baseline create|list|info|remove|prune|recover|apply ... | doctor [源 目标] | clone 源 目标 [--mode clone|clone-only|copy|auto] [--threads N] [--dry-run] | volume list|info ID|mount ID [--home 路径]|create 路径 --size 52GB [--auto-mount]|automount enable|disable|status ID。均支持 --json",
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
        [cmd, opts @ ..] if cmd == "init" => workspace_cli::init(opts),
        [cmd, sub, opts @ ..] if cmd == "workspace" && sub == "create" => {
            workspace_cli::create(&engine, opts)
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
                    _ => return Err(invalid()),
                }
            }
            let bytes = size.ok_or_else(invalid)?;
            Ok(json!(volume::create_with_options(path, bytes, auto_mount)?))
        }
        [cmd, op, action, id] if cmd == "volume" && op == "automount" => match action.as_str() {
            "enable" => Ok(json!(volume::enable_auto_mount(id)?)),
            "disable" => Ok(json!(volume::disable_auto_mount(id)?)),
            "status" => Ok(json!(volume::auto_mount_status(id)?)),
            _ => Err(invalid()),
        },
        [cmd] if cmd == "doctor" => Ok(doctor_summary(&engine)?),
        [cmd, a, b] if cmd == "doctor" => Ok(json!(engine.probe(a, b)?)),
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
    let command = if args
        .first()
        .is_some_and(|s| s == "volume" || s == "workspace" || s == "baseline")
    {
        args.iter().take(2).cloned().collect::<Vec<_>>().join(" ")
    } else {
        args.first().cloned().unwrap_or_default()
    };
    let id = operation_id();
    let result = if bad { Err(invalid()) } else { execute(&args) };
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
            json!({"schemaVersion":1,"operationId":data.get("operationId").and_then(Value::as_str).unwrap_or(&id),"command":command,"success":exit==0,"status":status,"data":data,"error":error,"warnings":warnings})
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
                    println!(
                        "受管卷 {}  已挂载 {}  开机自动挂载 {}  宿主分配 {} B  宿主剩余 {} B",
                        mv["volumeId"].as_str().unwrap_or(""),
                        mv["mounted"],
                        am,
                        mv["hostAllocatedBytes"],
                        mv["hostFreeBytes"]
                    );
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
mod workspace_cli;

fn doctor_summary(engine: &Engine) -> Result<Value> {
    let current = engine.inspect_volume(".")?;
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
            const LOW_HOST_FREE_BYTES: u64 = 10 << 30;
            const BLOAT_MIN_ALLOC_BYTES: u64 = 4 << 30;
            const BLOAT_MIN_DELTA_BYTES: u64 = 2 << 30;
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
                if let Some(host_free) = v.host_free_bytes
                    && host_free < LOW_HOST_FREE_BYTES
                {
                    warnings.push(format!(
                        "受管卷 {} 宿主磁盘剩余空间不足 10 GiB（当前 {} MiB），请注意动态 VHDX 扩容风险",
                        v.volume_id,
                        host_free / (1 << 20)
                    ));
                }
                if v.mounted
                    && let (Some(vbytes), Some(alloc), Some(free)) = (
                        v.virtual_bytes,
                        v.host_allocated_bytes,
                        v.capabilities.as_ref().and_then(|c| c.free_bytes),
                    )
                {
                    let used_in_vol = vbytes.saturating_sub(free);
                    if alloc >= BLOAT_MIN_ALLOC_BYTES
                        && alloc > used_in_vol.saturating_mul(2)
                        && alloc.saturating_sub(used_in_vol) >= BLOAT_MIN_DELTA_BYTES
                    {
                        warnings.push(format!(
                            "受管卷 {} 动态 VHDX 宿主分配空间（{} MiB）显著高于卷内实际占用（{} MiB），空闲安全卸载后可手动使用 Optimize-VHD 回收宿主空间",
                            v.volume_id,
                            alloc / (1 << 20),
                            used_in_vol / (1 << 20)
                        ));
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
    Ok(json!({
        "currentVolume": current,
        "threadLimit": engine.thread_limit(),
        "isAdmin": is_admin,
        "git": git,
        "managedVolumes": managed_volumes,
        "warnings": warnings,
    }))
}
