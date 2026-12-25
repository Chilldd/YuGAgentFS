//! 动态 VHDX 膨胀诊断与安全 Compact 预检。
//!
//! 本模块仅执行只读预检与风险评估，绝不擅自卸载、压缩或修改任何正在使用的 VHDX 卷。

use super::{
    CapacityReport, Volume, evaluate_managed_volume_capacity, is_admin, read_record_in, registry,
};
use crate::{
    Result,
    storage::platform::{
        Chain, capabilities, child, is_link, local, open_lock_file, reject_link, try_lock_file,
    },
};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    path::{Path, PathBuf},
};
use windows::Win32::{
    Foundation::{CloseHandle, ERROR_ACCESS_DENIED, STILL_ACTIVE},
    System::Threading::{GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION},
};

/// VHDX Compact 安全预检报告。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompactPreflightReport {
    pub volume_id: String,
    pub volume_guid: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<PathBuf>,
    pub managed: bool,
    pub mounted: bool,
    pub is_admin: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_sparse: Option<bool>,
    pub is_physical_dev_drive: bool,
    pub active_leases: usize,
    pub active_locks: usize,
    pub can_compact: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blockers: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub suggestions: Vec<String>,
    pub capacity: CapacityReport,
}

fn is_pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    unsafe {
        match OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
            Ok(h) => {
                let mut code = 0u32;
                let alive =
                    GetExitCodeProcess(h, &mut code).is_ok() && code == STILL_ACTIVE.0 as u32;
                let _ = CloseHandle(h);
                alive
            }
            // 无权查询目标进程时保守视为存活，避免误判空闲
            Err(e) if e.code() == ERROR_ACCESS_DENIED.to_hresult() => true,
            Err(_) => false,
        }
    }
}

/// 探测已存在的锁文件当前是否被其他进程持有（纯探测，绝不创建新锁文件）。
/// 先以只读句柄尝试共享锁（可精确检测排他锁）；若无排他锁，再尝试排他锁（可检测共享读锁，如 Snapshot/Baseline 读锁）。
fn is_lock_file_busy(parent_dir: &fs::File, file_name: &str) -> bool {
    let ro = match open_lock_file(parent_dir, file_name, false) {
        Ok(f) => f,
        Err(e) if e.os_code == Some(2) => return false,
        Err(e) if matches!(e.os_code, Some(5 | 32 | 33)) => return true,
        Err(_) => return true,
    };
    match try_lock_file(&ro, false) {
        Ok(false) => return true,
        Ok(true) => {}
        Err(e) if matches!(e.os_code, Some(32 | 33)) => return true,
        Err(_) => return true,
    }
    drop(ro);
    // 再探测是否存在共享读锁（使用 FILE_OPEN 不创建新文件；若无写权限则跳过，不误报）
    let rw = match open_lock_file(parent_dir, file_name, true) {
        Ok(f) => f,
        Err(e) if e.os_code == Some(2) => return false,
        Err(e) if matches!(e.os_code, Some(32 | 33)) => return true,
        Err(_) => return false,
    };
    match try_lock_file(&rw, true) {
        Ok(acquired) => !acquired,
        Err(e) if matches!(e.os_code, Some(32 | 33)) => true,
        Err(_) => false,
    }
}

/// 判断给定 `workspace_id` 是否可确定不属于 `target_volume_guid`。
/// 仅当工作空间记录可读且明确指向其他不同卷时返回 `false`；任何无法确认归属的情况一律保守返回 `true`。
fn workspace_may_belong_to_volume(
    reg: &Path,
    workspace_id: &str,
    target_volume_guid: &str,
) -> bool {
    let ws_rec_path = reg.join("workspaces").join(format!("{workspace_id}.json"));
    let Ok(text) = fs::read_to_string(&ws_rec_path) else {
        return true;
    };
    let Ok(val) = serde_json::from_str::<serde_json::Value>(&text) else {
        return true;
    };
    let Some(ws_path_str) = val.get("path").and_then(|v| v.as_str()) else {
        return true;
    };
    let Ok(ws_local) = local(Path::new(ws_path_str)) else {
        return true;
    };
    let Ok(ws_chain) = Chain::open(&ws_local) else {
        return true;
    };
    let Ok(caps) = capabilities(ws_chain.last()) else {
        return true;
    };
    caps.volume.eq_ignore_ascii_case(target_volume_guid)
}

/// 在真实注册表目录 `reg`（`YUGFS_HOME` / `%LOCALAPPDATA%\YuG-Agents-FS`）下只读扫描活跃租约与协同锁：
/// - `<reg>/leases/<workspace_id_digest>/<lease_id>.json`（配合 `.lock` 文件锁或 PID 存活探测）
/// - `<reg>/locks/*.lock`（工作空间 / Baseline / Snapshot / 宿主建卷协同锁）
///
/// 全程使用 `Chain::plain` + `is_link` 跳过重解析点，无法确认归属时保守计为活跃。
pub(crate) fn scan_registry_leases_and_locks(
    reg: &Path,
    target_volume_guid: &str,
) -> (usize, usize) {
    let mut active_leases = 0usize;
    let mut active_locks = 0usize;

    // 1. 扫描 `<reg>/leases/<ws_digest>/`
    let leases_root = reg.join("leases");
    if let Ok(leases_chain) = Chain::plain(&leases_root)
        && leases_chain.last().metadata().is_ok_and(|m| m.is_dir())
        && let Ok(ws_dirs) = fs::read_dir(&leases_root)
    {
        for ws_entry in ws_dirs.flatten() {
            let Some(ws_dir_name) = ws_entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            let Ok(ws_dir_file) = child(leases_chain.last(), &ws_dir_name, None, false) else {
                continue;
            };
            if is_link(&ws_dir_file).unwrap_or(true)
                || !ws_dir_file.metadata().is_ok_and(|m| m.is_dir())
            {
                continue;
            }
            let ws_dir_path = leases_root.join(&ws_dir_name);
            let Ok(files) = fs::read_dir(&ws_dir_path) else {
                continue;
            };
            for file_entry in files.flatten() {
                let p = file_entry.path();
                if !p.is_file() || p.extension().is_none_or(|e| e != "json") {
                    continue;
                }
                let Some(fname) = file_entry.file_name().to_str().map(str::to_owned) else {
                    continue;
                };
                let Ok(jf) = child(&ws_dir_file, &fname, None, true) else {
                    active_leases += 1;
                    continue;
                };
                if reject_link(&jf).is_err() {
                    continue;
                }
                let Ok(val) = serde_json::from_reader::<_, serde_json::Value>(jf) else {
                    // 租约文件损坏或正在写入：保守计为活跃
                    active_leases += 1;
                    continue;
                };
                let ws_id = val
                    .get("workspaceId")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                if !ws_id.is_empty()
                    && !workspace_may_belong_to_volume(reg, ws_id, target_volume_guid)
                {
                    continue;
                }
                let lock_backed = val
                    .get("lockBacked")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let lease_id = val.get("leaseId").and_then(|v| v.as_str()).unwrap_or("");
                let active = if lock_backed && !lease_id.is_empty() {
                    is_lock_file_busy(&ws_dir_file, &format!("{lease_id}.lock"))
                } else {
                    let pid = val.get("pid").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
                    is_pid_alive(pid)
                };
                if active {
                    active_leases += 1;
                }
            }
        }
    }

    // 2. 扫描 `<reg>/locks/*.lock`
    // 注意：锁文件通常由持有者以含 DELETE 权限的句柄打开，因此不能用 `child()`（无 FILE_SHARE_DELETE）预检，
    // 直接通过 `is_lock_file_busy`（内部使用带 FILE_SHARE_DELETE 与 reject_link 的 `open_lock_file`）安全探测。
    let locks_root = reg.join("locks");
    if let Ok(locks_chain) = Chain::plain(&locks_root)
        && locks_chain.last().metadata().is_ok_and(|m| m.is_dir())
        && let Ok(entries) = fs::read_dir(&locks_root)
    {
        for entry in entries.flatten() {
            let Some(fname) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if !fname.ends_with(".lock") {
                continue;
            }
            if is_lock_file_busy(locks_chain.last(), &fname) {
                active_locks += 1;
            }
        }
    }

    (active_leases, active_locks)
}

/// 纯评估函数：根据卷信息、权限及活跃租约/锁状态生成 `CompactPreflightReport`。
pub fn evaluate_compact_preflight(
    vol: &Volume,
    admin: bool,
    active_leases: usize,
    active_locks: usize,
) -> CompactPreflightReport {
    let capacity = evaluate_managed_volume_capacity(vol, 0);
    let mut blockers = Vec::new();
    let mut warnings = capacity.warnings.clone();
    let mut suggestions = Vec::new();

    if vol.is_physical_dev_drive || !vol.managed {
        blockers.push("目标为物理 ReFS 卷或非受管卷，不适用动态 VHDX 压缩流程".into());
        suggestions.push("物理 ReFS Dev Drive 由系统直接管理底层块回收，无需 VHDX Compact".into());
    } else {
        if !admin {
            blockers.push("缺少管理员权限，无法执行 VHDX 安全卸载与压缩".into());
            suggestions.push("请使用管理员权限终端重新评估并在确认空闲后操作".into());
        }
        if active_leases > 0 {
            blockers.push(format!(
                "检测到 {active_leases} 个活跃工作空间租约，禁止在活跃使用期间卸载或压缩 VHDX"
            ));
            suggestions.push("请等待所有 Agent 任务结束并释放工作空间租约后再执行压缩".into());
        }
        if active_locks > 0 {
            blockers.push(format!(
                "检测到 {active_locks} 个活跃协同锁（正在执行派生/快照/恢复操作），禁止卸载或压缩"
            ));
            suggestions.push("请等待当前 YuGFS 操作全部完成后重试".into());
        }
        if vol.mounted {
            warnings.push(
                "受管 VHDX 当前处于挂载状态；压缩前必须先确认无进程占用句柄并显式授权（--yes）安全卸载"
                    .into(),
            );
        }
        if vol.image_sparse == Some(true) {
            warnings.push(
                "当前 VHDX 镜像带有稀疏属性，支持读写挂载期间由 ReFS 自动/在线 TRIM 回收空间"
                    .into(),
            );
            suggestions
                .push("稀疏 VHDX 优先等待系统自然回收或空闲时运行 ReTrim，通常无需离线压缩".into());
        } else {
            suggestions.push(
                "普通动态 VHDX 在线 ReTrim 通常不会缩小宿主文件占用；如需回收宿主空间，请在确认无活跃进程与租约后安全卸载，再通过 Hyper-V Optimize-VHD -Mode Full（或填零后压缩）回收"
                    .into(),
            );
        }
        if !capacity.vhdx_bloated {
            warnings.push("当前未达到显著 VHDX 膨胀阈值，暂不急需离线压缩".into());
        }
        if let Some(reclaim) = capacity.reclaimable_estimate_bytes
            && reclaim > 0
        {
            suggestions.push(format!(
                "估算可回收宿主空间约 {:.2} GiB（宿主分配与卷内占用差值，实际回收取决于块碎片与压缩工具）",
                reclaim as f64 / (1u64 << 30) as f64
            ));
        }
    }

    let can_compact = blockers.is_empty();
    CompactPreflightReport {
        volume_id: vol.volume_id.clone(),
        volume_guid: vol.volume_guid.clone(),
        image: vol.image.clone(),
        managed: vol.managed,
        mounted: vol.mounted,
        is_admin: admin,
        image_sparse: vol.image_sparse,
        is_physical_dev_drive: vol.is_physical_dev_drive,
        active_leases,
        active_locks,
        can_compact,
        blockers,
        warnings,
        suggestions,
        capacity,
    }
}

/// 对指定卷执行安全 Compact 预检（纯只读，绝不卸载或压缩任何 VHDX）。
pub fn preflight_compact(volume_id: &str, home: Option<&Path>) -> Result<CompactPreflightReport> {
    let reg = match home {
        Some(h) => local(h)?,
        None => registry()?,
    };
    let vol = if volume_id.starts_with(r"\\?\Volume{") {
        super::info(volume_id)?
    } else {
        read_record_in(volume_id, &reg)?.info()?
    };

    let (active_leases, active_locks) = if vol.managed {
        scan_registry_leases_and_locks(&reg, &vol.volume_guid)
    } else {
        (0, 0)
    };

    Ok(evaluate_compact_preflight(
        &vol,
        is_admin(),
        active_leases,
        active_locks,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Capabilities;

    fn sample_managed_volume(mounted: bool, sparse: bool, alloc_gib: u64, free_gib: u64) -> Volume {
        Volume {
            volume_id: "vol-test-1".into(),
            managed: true,
            mounted,
            mounts: if mounted {
                vec![r"D:\test\yugfs.volume\".into()]
            } else {
                vec![]
            },
            capabilities: Some(Capabilities {
                volume: r"\\?\Volume{00000000-0000-0000-0000-000000000001}\".into(),
                file_system: "ReFS".into(),
                cluster_bytes: 4096,
                block_refcounting: true,
                free_bytes: Some(free_gib << 30),
            }),
            image: Some(PathBuf::from(r"D:\test\storage.vhdx")),
            virtual_bytes: Some(150 << 30),
            volume_used_bytes: Some((150 - free_gib) << 30),
            image_length: Some(150 << 30),
            host_allocated_bytes: Some(alloc_gib << 30),
            host_free_bytes: Some(200 << 30),
            virtual_disk_id: Some("disk-id-1".into()),
            volume_guid: r"\\?\Volume{00000000-0000-0000-0000-000000000001}\".into(),
            auto_mount: None,
            image_sparse: Some(sparse),
            is_physical_dev_drive: false,
        }
    }

    #[test]
    fn compact_preflight_blocks_active_leases_locks_and_non_admin() {
        let vol = sample_managed_volume(true, false, 18, 147);
        let rep = evaluate_compact_preflight(&vol, false, 2, 1);
        assert!(!rep.can_compact);
        assert_eq!(rep.blockers.len(), 3);
        assert!(rep.capacity.vhdx_bloated);

        let ok_rep = evaluate_compact_preflight(&vol, true, 0, 0);
        assert!(ok_rep.can_compact);
        assert!(ok_rep.blockers.is_empty());
        assert_eq!(ok_rep.image_sparse, Some(false));
    }

    #[test]
    fn compact_preflight_blocks_physical_dev_drive() {
        let mut vol = sample_managed_volume(true, false, 0, 100);
        vol.managed = false;
        vol.is_physical_dev_drive = true;
        let rep = evaluate_compact_preflight(&vol, true, 0, 0);
        assert!(!rep.can_compact);
        assert!(rep.is_physical_dev_drive);
        assert!(rep.blockers.iter().any(|b| b.contains("物理 ReFS")));
    }

    #[test]
    fn registry_scan_detects_real_lock_backed_lease_and_workspace_lock() {
        let tmp = tempfile::tempdir().unwrap();
        let reg = tmp.path();
        let ws_lease_dir = reg.join("leases").join("deadbeef01");
        let locks_dir = reg.join("locks");
        fs::create_dir_all(&ws_lease_dir).unwrap();
        fs::create_dir_all(&locks_dir).unwrap();

        // 1. 创建真实 lockBacked 租约并持有其 .lock 文件排他锁
        let lease_json = serde_json::json!({
            "leaseId": "lease-1",
            "workspaceId": "ws-1",
            "holder": "agent-a",
            "purpose": "build",
            "pid": std::process::id(),
            "acquiredAtMs": 123456,
            "lockBacked": true
        });
        fs::write(
            ws_lease_dir.join("lease-1.json"),
            serde_json::to_vec(&lease_json).unwrap(),
        )
        .unwrap();
        let lease_chain = Chain::plain(&ws_lease_dir).unwrap();
        let lease_lock = open_lock_file(lease_chain.last(), "lease-1.lock", true).unwrap();
        assert!(try_lock_file(&lease_lock, true).unwrap());

        // 2. 创建真实协同锁并持有排他锁
        let lock_chain = Chain::plain(&locks_dir).unwrap();
        let ws_lock = open_lock_file(lock_chain.last(), ".ws-abc.lock", true).unwrap();
        assert!(try_lock_file(&ws_lock, true).unwrap());

        let (leases, locks) = scan_registry_leases_and_locks(
            reg,
            r"\\?\Volume{00000000-0000-0000-0000-000000000001}\",
        );
        assert_eq!(leases, 1);
        assert_eq!(locks, 1);

        // 3. 释放锁后应归零
        drop(lease_lock);
        drop(ws_lock);
        let (leases_after, locks_after) = scan_registry_leases_and_locks(
            reg,
            r"\\?\Volume{00000000-0000-0000-0000-000000000001}\",
        );
        assert_eq!(leases_after, 0);
        assert_eq!(locks_after, 0);
    }
}
