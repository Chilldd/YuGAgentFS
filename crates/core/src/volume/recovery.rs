//! 受管卷异常恢复与一致性核查（`volume::recover` & `yugfs volume recover`）。
//!
//! 恢复流程严格遵循只读诊断与安全幂等原则：
//! - 绝不自动删除 VHDX 镜像、绝不重新格式化、绝不重新分区、绝不强制卸载、绝不自动删除损坏记录或日志；
//! - 即使操作日志停留在某一阶段，恢复时也始终实时探查并交叉核验宿主目录 ID、镜像文件 ID、
//!   入口 ID、VirtualDiskId、BusType == 15、PartitionStyle == GPT、Volume GUID、VOLUME_DISK_EXTENTS
//!   和 ReFS 块克隆能力；
//! - 仅当已挂载未登记卷的全部对象身份实时核验完全匹配（且不违反用户数据保护规则）时，
//!   才安全补写正式登记记录 `<volume_id>.json` 并清理已完成的操作日志。
use super::{
    Record,
    journal::{
        HostCreateLock, ObjectId, VolumeJournal, VolumeStage, delete_journal, journals_dir,
        read_journal_from_dir,
    },
    ops::{AttachedDiskInfo, RealVolumeOps, VolumeOps},
    read_record_in, record_name, registry, write_record_atomic,
};
use crate::{Error, Result, storage::platform::*, unsafe_path};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
};

const BUS_TYPE_VIRTUAL: u64 = 15;
const PARTITION_STYLE_GPT: u64 = 2;

#[derive(Debug, Default, Clone)]
pub struct VolumeRecoverOptions {
    pub home: Option<PathBuf>,
    pub dry_run: bool,
    pub volume_id: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum VolumeRecoveryKind {
    Healthy,
    InProgress,
    IncompleteBeforeVhdx,
    UnregisteredVhdx,
    AttachedUnmountedDisk,
    MountedUnregistered,
    UnregisteredVolume,
    UnregisteredWithUserData,
    CorruptedRecord,
    CorruptedJournal,
    IdentityMismatch,
}

impl VolumeRecoveryKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Healthy => "healthy",
            Self::InProgress => "in-progress",
            Self::IncompleteBeforeVhdx => "incomplete-before-vhdx",
            Self::UnregisteredVhdx => "unregistered-vhdx",
            Self::AttachedUnmountedDisk => "attached-unmounted-disk",
            Self::MountedUnregistered => "mounted-unregistered",
            Self::UnregisteredVolume => "unregistered-volume",
            Self::UnregisteredWithUserData => "unregistered-with-user-data",
            Self::CorruptedRecord => "corrupted-record",
            Self::CorruptedJournal => "corrupted-journal",
            Self::IdentityMismatch => "identity-mismatch",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VolumeRecoverItem {
    pub volume_id: Option<String>,
    pub operation_id: Option<String>,
    pub host_root: Option<PathBuf>,
    pub vhdx_path: Option<PathBuf>,
    pub mount_path: Option<PathBuf>,
    pub volume_guid: Option<String>,
    pub kind: VolumeRecoveryKind,
    pub action: &'static str,
    pub stage: Option<VolumeStage>,
    pub reason: String,
    pub suggestion: String,
    pub record_written: bool,
    pub journal_removed: bool,
    pub error: Option<Error>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VolumeRecoverReport {
    pub dry_run: bool,
    pub scanned: usize,
    pub recovered: usize,
    pub manual_required: usize,
    pub skipped: usize,
    pub failed: usize,
    pub items: Vec<VolumeRecoverItem>,
    pub errors: Vec<Error>,
    pub warnings: Vec<String>,
}

impl VolumeRecoverReport {
    fn empty(dry_run: bool) -> Self {
        Self {
            dry_run,
            scanned: 0,
            recovered: 0,
            manual_required: 0,
            skipped: 0,
            failed: 0,
            items: Vec::new(),
            errors: Vec::new(),
            warnings: Vec::new(),
        }
    }
}

fn norm_path(p: &Path) -> String {
    crate::storage::platform::canonical_path_key(p)
}

fn is_system_volume_entry(name: &str) -> bool {
    name.eq_ignore_ascii_case("System Volume Information")
        || name.eq_ignore_ascii_case("$RECYCLE.BIN")
}

/// 检查挂载点或目录内是否存在非系统用户文件/目录。
pub(crate) fn mount_has_user_data(mount_path: &Path) -> Result<bool> {
    if !mount_path.try_exists()? {
        return Ok(false);
    }
    for entry in fs::read_dir(mount_path)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().to_string();
        if !is_system_volume_entry(&name) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn validate_filter(filter: &str) -> Result<()> {
    if filter.starts_with(r"\\?\Volume{") && filter.ends_with("}\\") && filter.len() == 49 {
        return Ok(());
    }
    let _ = record_name(filter)?;
    Ok(())
}

fn describe_attached_state(att: &AttachedDiskInfo) -> String {
    let style = match att.partition_style {
        0 => "RAW（未初始化）",
        1 => "MBR",
        2 => "GPT",
        _ => "未知分区表",
    };
    let data_parts: Vec<_> = att
        .partitions
        .iter()
        .filter(|p| {
            !p.gpt_type
                .trim_matches(['{', '}'])
                .eq_ignore_ascii_case("E3C9E316-0B5C-4DB8-817D-F92DF00215AE")
        })
        .collect();
    if data_parts.is_empty() {
        format!(
            "已附加虚拟磁盘（盘号 {}，{}，无数据分区）",
            att.disk_number, style
        )
    } else {
        let fs_list: Vec<_> = data_parts
            .iter()
            .map(|p| {
                p.file_system
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .unwrap_or("RAW/未格式化")
            })
            .collect();
        format!(
            "已附加虚拟磁盘（盘号 {}，{}，{} 个数据分区，文件系统：{}）",
            att.disk_number,
            style,
            data_parts.len(),
            fs_list.join(", ")
        )
    }
}

pub fn recover(opts: &VolumeRecoverOptions) -> Result<VolumeRecoverReport> {
    if opts.dry_run || opts.home.is_some() {
        return recover_with_ops(opts, &RealVolumeOps);
    }
    let mut collector = crate::stats::OperationCollector::start("volume.recover");
    if let Some(vid) = &opts.volume_id {
        collector.set_volume_id(vid);
    }
    let res = recover_with_ops(opts, &RealVolumeOps);
    collector.finish_result(&res, |c, rep| {
        c.set_recovered_items(rep.recovered as u64);
    });
    res
}

pub fn recover_with_ops(
    opts: &VolumeRecoverOptions,
    ops: &dyn VolumeOps,
) -> Result<VolumeRecoverReport> {
    if let Some(id) = opts.volume_id.as_deref() {
        validate_filter(id)?;
    }
    let reg_path = match &opts.home {
        Some(h) => local(h)?,
        None => registry()?,
    };
    let mut report = VolumeRecoverReport::empty(opts.dry_run);
    let mut healthy_records: HashMap<String, Record> = HashMap::new();
    let mut known_record_ids: HashSet<String> = HashSet::new();
    let mut covered_mount_paths: HashSet<String> = HashSet::new();
    let mut covered_guids: HashSet<String> = HashSet::new();

    // 1. 扫描正式登记记录 <reg>/<volume_id>.json
    if reg_path.try_exists()? {
        let _reg_chain = Chain::plain(&reg_path)?;
        let mut json_files: Vec<PathBuf> = fs::read_dir(&reg_path)?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.is_file() && p.extension().is_some_and(|s| s == "json"))
            .collect();
        json_files.sort();

        for path in json_files {
            let key = path
                .file_stem()
                .unwrap_or_default()
                .to_string_lossy()
                .to_string();
            if opts
                .volume_id
                .as_deref()
                .is_some_and(|filter| filter != key)
            {
                continue;
            }
            report.scanned += 1;
            known_record_ids.insert(key.clone());

            let rec = match read_record_in(&key, &reg_path) {
                Ok(r) => r,
                Err(e) => {
                    let err = e.at(&path).stage("recover");
                    report.manual_required += 1;
                    report.errors.push(err.clone());
                    report.warnings.push(format!(
                        "受管卷正式登记记录 {} 损坏，已保留原文件待手工核查",
                        path.display()
                    ));
                    report.items.push(VolumeRecoverItem {
                        volume_id: Some(key),
                        operation_id: None,
                        host_root: None,
                        vhdx_path: None,
                        mount_path: None,
                        volume_guid: None,
                        kind: VolumeRecoveryKind::CorruptedRecord,
                        action: "manual_required",
                        stage: None,
                        reason: format!("正式登记记录损坏或校验失败：{}", err.message),
                        suggestion:
                            "保留损坏的登记文件，人工核对对应宿主目录的 storage.vhdx 与挂载点状态后再决定修复方式，切勿直接删除 VHDX"
                                .into(),
                        record_written: false,
                        journal_removed: false,
                        error: Some(err),
                    });
                    continue;
                }
            };

            covered_mount_paths.insert(norm_path(&rec.path()));
            covered_guids.insert(rec.volume_guid.to_ascii_lowercase());

            match verify_formal_record(&rec, ops) {
                FormalRecordCheck::Healthy { note } => {
                    if let Some(n) = note {
                        report.warnings.push(n);
                    }
                    report.skipped += 1;
                    report.items.push(VolumeRecoverItem {
                        volume_id: Some(rec.volume_id.clone()),
                        operation_id: None,
                        host_root: Some(rec.root.clone()),
                        vhdx_path: Some(rec.image()),
                        mount_path: Some(rec.path()),
                        volume_guid: Some(rec.volume_guid.clone()),
                        kind: VolumeRecoveryKind::Healthy,
                        action: "skipped",
                        stage: Some(VolumeStage::Ready),
                        reason: "正式登记记录与实时对象身份核验一致".into(),
                        suggestion: "无需恢复操作".into(),
                        record_written: false,
                        journal_removed: false,
                        error: None,
                    });
                    healthy_records.insert(rec.volume_id.clone(), rec);
                }
                FormalRecordCheck::IdentityMismatch { reason, err } => {
                    report.manual_required += 1;
                    report.warnings.push(format!(
                        "受管卷 {} 身份不一致：{}，已拒绝自动覆盖或卸载",
                        rec.volume_id, reason
                    ));
                    report.items.push(VolumeRecoverItem {
                        volume_id: Some(rec.volume_id.clone()),
                        operation_id: None,
                        host_root: Some(rec.root.clone()),
                        vhdx_path: Some(rec.image()),
                        mount_path: Some(rec.path()),
                        volume_guid: Some(rec.volume_guid.clone()),
                        kind: VolumeRecoveryKind::IdentityMismatch,
                        action: "manual_required",
                        stage: Some(VolumeStage::Ready),
                        reason,
                        suggestion:
                            "已保留现场，禁止自动覆盖登记或卸载；请人工核实宿主目录、storage.vhdx、挂载入口和虚拟磁盘归属"
                                .into(),
                        record_written: false,
                        journal_removed: false,
                        error: err,
                    });
                }
            }
        }
    }

    // 2. 扫描操作日志 <reg>/journals/*.json
    let jdir_path = journals_dir(&reg_path);
    if jdir_path.try_exists()? {
        let jdir_chain = Chain::plain(&jdir_path)?;
        let mut journal_files: Vec<PathBuf> = fs::read_dir(&jdir_path)?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.is_file() && p.extension().is_some_and(|s| s == "json"))
            .collect();
        journal_files.sort();

        for path in journal_files {
            let op_id = path
                .file_stem()
                .unwrap_or_default()
                .to_string_lossy()
                .to_string();
            let journal = match read_journal_from_dir(jdir_chain.last(), &op_id) {
                Ok(j) => j,
                Err(e) => {
                    if opts
                        .volume_id
                        .as_deref()
                        .is_some_and(|filter| filter != op_id)
                    {
                        continue;
                    }
                    let err = e.at(&path).stage("recover");
                    report.scanned += 1;
                    report.manual_required += 1;
                    report.errors.push(err.clone());
                    report.warnings.push(format!(
                        "操作日志 {} 损坏，已保留原文件待手工核查",
                        path.display()
                    ));
                    report.items.push(VolumeRecoverItem {
                        volume_id: None,
                        operation_id: Some(op_id),
                        host_root: None,
                        vhdx_path: None,
                        mount_path: None,
                        volume_guid: None,
                        kind: VolumeRecoveryKind::CorruptedJournal,
                        action: "manual_required",
                        stage: None,
                        reason: format!("操作日志损坏或格式无效：{}", err.message),
                        suggestion:
                            "保留损坏的操作日志文件，人工检查宿主目录是否存在未登记的 storage.vhdx 或已附加虚拟磁盘后再手工处理"
                                .into(),
                        record_written: false,
                        journal_removed: false,
                        error: Some(err),
                    });
                    continue;
                }
            };

            if opts
                .volume_id
                .as_deref()
                .is_some_and(|filter| filter != journal.volume_id && filter != journal.operation_id)
            {
                continue;
            }

            report.scanned += 1;
            covered_mount_paths.insert(norm_path(&journal.mount_path));
            if let Some(g) = &journal.volume_guid {
                covered_guids.insert(g.to_ascii_lowercase());
            }

            recover_journal_entry(
                &reg_path,
                jdir_chain.last(),
                &journal,
                opts.dry_run,
                &healthy_records,
                &known_record_ids,
                ops,
                &mut report,
            )?;
        }
    }

    // 3. 发现未登记且无操作日志的受管布局挂载卷（路径末级为 yugfs.volume）
    match ops.list_refs_volumes() {
        Ok(vols) => {
            for cap in vols {
                if covered_guids.contains(&cap.volume.to_ascii_lowercase()) {
                    continue;
                }
                let Ok(mount_strs) = ops.volume_mounts(&cap.volume) else {
                    continue;
                };
                for m in mount_strs {
                    let trimmed = m.trim_end_matches('\\');
                    let mount_path = PathBuf::from(trimmed);
                    if !mount_path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.eq_ignore_ascii_case(crate::MOUNT_NAME))
                    {
                        continue;
                    }
                    let norm = norm_path(&mount_path);
                    if covered_mount_paths.contains(&norm) {
                        continue;
                    }
                    if opts
                        .volume_id
                        .as_deref()
                        .is_some_and(|filter| !filter.eq_ignore_ascii_case(&cap.volume))
                    {
                        continue;
                    }
                    covered_mount_paths.insert(norm);
                    report.scanned += 1;
                    report.manual_required += 1;
                    let host_root = mount_path.parent().map(Path::to_path_buf);
                    let vhdx_path = host_root.as_ref().map(|h| h.join("storage.vhdx"));
                    let has_user_data = mount_has_user_data(&mount_path).unwrap_or(true);
                    let (kind, reason, suggestion) = if has_user_data {
                        (
                            VolumeRecoveryKind::UnregisteredWithUserData,
                            format!(
                                "发现无正式登记且无操作日志的已挂载卷 {}，且挂载点内存在非空用户数据",
                                mount_path.display()
                            ),
                            "严禁自动删除、重新格式化、重新分区或强制卸载；请人工核实该卷归属并备份数据后再手工处理"
                                .to_string(),
                        )
                    } else {
                        (
                            VolumeRecoveryKind::UnregisteredVolume,
                            format!(
                                "发现无正式登记且无操作日志的受管布局挂载卷 {}",
                                mount_path.display()
                            ),
                            "缺少建卷操作日志与对象身份基线，禁止自动登记或清理；请人工核实该卷来源后再手工处理"
                                .to_string(),
                        )
                    };
                    report.warnings.push(reason.clone());
                    report.items.push(VolumeRecoverItem {
                        volume_id: None,
                        operation_id: None,
                        host_root,
                        vhdx_path,
                        mount_path: Some(mount_path),
                        volume_guid: Some(cap.volume.clone()),
                        kind,
                        action: "manual_required",
                        stage: None,
                        reason,
                        suggestion,
                        record_written: false,
                        journal_removed: false,
                        error: None,
                    });
                }
            }
        }
        Err(e) => {
            report.warnings.push(format!(
                "未能枚举本机 ReFS 卷以排查无日志孤儿挂载：{}",
                e.message
            ));
        }
    }

    Ok(report)
}

enum FormalRecordCheck {
    Healthy { note: Option<String> },
    IdentityMismatch { reason: String, err: Option<Error> },
}

fn verify_formal_record(rec: &Record, ops: &dyn VolumeOps) -> FormalRecordCheck {
    let host = match Chain::plain(&rec.root) {
        Ok(c) => c,
        Err(e) => {
            return FormalRecordCheck::IdentityMismatch {
                reason: format!("宿主目录不可访问或路径链路异常：{}", e.message),
                err: Some(e),
            };
        }
    };
    let real_host_id = match id(host.last()) {
        Ok(v) => v,
        Err(e) => {
            return FormalRecordCheck::IdentityMismatch {
                reason: format!("无法读取宿主目录对象身份：{}", e.message),
                err: Some(e),
            };
        }
    };
    if real_host_id != rec.host_id {
        return FormalRecordCheck::IdentityMismatch {
            reason: "宿主目录对象身份（host_id）与正式登记不符，宿主目录可能已被替换".into(),
            err: None,
        };
    }
    let real_image_id = match ops.image_info(&rec.image()) {
        Ok((fid, _, _)) => fid,
        Err(e) => {
            return FormalRecordCheck::IdentityMismatch {
                reason: format!("VHDX 镜像文件缺失或不可访问：{}", e.message),
                err: Some(e),
            };
        }
    };
    if real_image_id != rec.image_id.clone().into() {
        return FormalRecordCheck::IdentityMismatch {
            reason: "VHDX 镜像文件身份（image_id）与正式登记不符，镜像可能已被替换".into(),
            err: None,
        };
    }
    let entry_file = match super::entry(host.last()) {
        Ok(f) => f,
        Err(e) => {
            return FormalRecordCheck::IdentityMismatch {
                reason: format!("挂载入口目录缺失或不可访问：{}", e.message),
                err: Some(e),
            };
        }
    };
    let real_entry_id = match id(&entry_file) {
        Ok(v) => v,
        Err(e) => {
            return FormalRecordCheck::IdentityMismatch {
                reason: format!("无法读取挂载入口对象身份：{}", e.message),
                err: Some(e),
            };
        }
    };
    if real_entry_id != rec.entry_id {
        return FormalRecordCheck::IdentityMismatch {
            reason: "挂载入口目录身份（entry_id）与正式登记不符，挂载入口已被替换".into(),
            err: None,
        };
    }

    let mut note = None;
    let disk = match ops.open_disk(&rec.image(), false) {
        Ok(d) => {
            match d.identity() {
                Ok(vdid) if vdid == rec.virtual_disk_id => {}
                Ok(vdid) => {
                    return FormalRecordCheck::IdentityMismatch {
                        reason: format!(
                            "虚拟磁盘 ID（VirtualDiskId）发生变化：登记为 {}，实际为 {}",
                            rec.virtual_disk_id, vdid
                        ),
                        err: None,
                    };
                }
                Err(e) => {
                    return FormalRecordCheck::IdentityMismatch {
                        reason: format!("无法读取虚拟磁盘 ID：{}", e.message),
                        err: Some(e),
                    };
                }
            }
            if let Ok(Some(att)) = d.inspect_attached()
                && att.bus_type != BUS_TYPE_VIRTUAL
            {
                return FormalRecordCheck::IdentityMismatch {
                    reason: format!(
                        "关联磁盘总线类型异常（BusType={}，预期 15 Virtual）",
                        att.bus_type
                    ),
                    err: None,
                };
            }
            Some(d)
        }
        Err(e) if e.os_code == Some(5) && !ops.is_admin() => {
            note = Some(format!(
                "受管卷 {} 当前以普通用户权限执行核查，跳过底层 VHD 句柄校验；完整区段与 VirtualDiskId 校验需管理员权限",
                rec.volume_id
            ));
            None
        }
        Err(e) => {
            return FormalRecordCheck::IdentityMismatch {
                reason: format!("无法打开 VHDX 虚拟磁盘句柄：{}", e.message),
                err: Some(e),
            };
        }
    };

    let mounted = match ops.is_mount_point(&rec.path(), &entry_file) {
        Ok(m) => m,
        Err(e) => {
            return FormalRecordCheck::IdentityMismatch {
                reason: format!("无法检测挂载入口重解析状态：{}", e.message),
                err: Some(e),
            };
        }
    };
    if mounted {
        match ops.mount_point_guid(&rec.path()) {
            Ok(g) if g.eq_ignore_ascii_case(&rec.volume_guid) => {}
            Ok(g) => {
                return FormalRecordCheck::IdentityMismatch {
                    reason: format!(
                        "挂载入口指向其他卷：登记为 {}，实际指向 {}",
                        rec.volume_guid, g
                    ),
                    err: None,
                };
            }
            Err(e) => {
                return FormalRecordCheck::IdentityMismatch {
                    reason: format!("无法解析挂载点卷 GUID：{}", e.message),
                    err: Some(e),
                };
            }
        }
        if let Some(d) = disk.as_deref() {
            match d.disk_number() {
                Ok(_) => {}
                Err(e) if super::ops::is_detached_disk_error(&e) => {
                    return FormalRecordCheck::Healthy {
                        note: Some(format!(
                            "受管卷 {} 当前处于未附加状态（挂载点保留于重启前），可运行 yugfs volume mount {} 重新挂载",
                            rec.volume_id, rec.volume_id
                        )),
                    };
                }
                Err(e) => {
                    return FormalRecordCheck::IdentityMismatch {
                        reason: format!("无法查询虚拟磁盘附加状态：{}", e.message),
                        err: Some(e),
                    };
                }
            }
            match d.extent(&rec.volume_guid) {
                Ok(ext) => {
                    if let (Some(eo), Some(el)) = (rec.partition_offset, rec.partition_length)
                        && ext != (eo, el)
                    {
                        return FormalRecordCheck::IdentityMismatch {
                            reason: format!(
                                "卷区段偏移/长度变化：登记为 ({eo}, {el})，实际为 ({}, {})",
                                ext.0, ext.1
                            ),
                            err: None,
                        };
                    }
                }
                Err(e) => {
                    return FormalRecordCheck::IdentityMismatch {
                        reason: format!("卷区段与虚拟磁盘不匹配：{}", e.message),
                        err: Some(e),
                    };
                }
            }
        }
        match ops.describe_volume(&rec.volume_guid) {
            Ok(c) if c.can_clone() => {}
            Ok(_) => {
                return FormalRecordCheck::IdentityMismatch {
                    reason: "已挂载受管卷不再支持 ReFS 块克隆".into(),
                    err: None,
                };
            }
            Err(e) if disk.is_none() && super::ops::is_offline_volume_error(&e) => {
                return FormalRecordCheck::Healthy {
                    note: Some(format!(
                        "受管卷 {} 当前离线（挂载点保留于重启前），请使用管理员权限运行 yugfs volume mount {} 重新挂载",
                        rec.volume_id, rec.volume_id
                    )),
                };
            }
            Err(e) => {
                return FormalRecordCheck::IdentityMismatch {
                    reason: format!("无法查询受管卷 ReFS 能力：{}", e.message),
                    err: Some(e),
                };
            }
        }
    }

    FormalRecordCheck::Healthy { note }
}

fn journal_matches_record(j: &VolumeJournal, r: &Record) -> bool {
    norm_path(&j.host_root) == norm_path(&r.root)
        && j.host_id.is_none_or(|id| id == r.host_id.clone().into())
        && j.image_id.is_none_or(|id| id == r.image_id.clone().into())
        && j.entry_id.is_none_or(|id| id == r.entry_id.clone().into())
        && j.virtual_disk_id
            .as_deref()
            .is_none_or(|v| v == r.virtual_disk_id)
        && j.volume_guid
            .as_deref()
            .is_none_or(|g| g.eq_ignore_ascii_case(&r.volume_guid))
}

#[allow(clippy::too_many_arguments)]
fn recover_journal_entry(
    reg_path: &Path,
    jdir: &fs::File,
    journal: &VolumeJournal,
    dry_run: bool,
    healthy_records: &HashMap<String, Record>,
    known_record_ids: &HashSet<String>,
    ops: &dyn VolumeOps,
    report: &mut VolumeRecoverReport,
) -> Result<()> {
    let make_item = |kind: VolumeRecoveryKind,
                     action: &'static str,
                     reason: String,
                     suggestion: String,
                     record_written: bool,
                     journal_removed: bool,
                     error: Option<Error>| VolumeRecoverItem {
        volume_id: Some(journal.volume_id.clone()),
        operation_id: Some(journal.operation_id.clone()),
        host_root: Some(journal.host_root.clone()),
        vhdx_path: Some(journal.vhdx_path.clone()),
        mount_path: Some(journal.mount_path.clone()),
        volume_guid: journal.volume_guid.clone(),
        kind,
        action,
        stage: Some(journal.stage),
        reason,
        suggestion,
        record_written,
        journal_removed,
        error,
    };

    // 1. 若宿主目录建卷锁处于活跃状态，说明建卷仍在进行中，跳过
    if HostCreateLock::is_locked(reg_path, &journal.host_root)? {
        report.skipped += 1;
        report.items.push(make_item(
            VolumeRecoveryKind::InProgress,
            "skipped",
            format!(
                "宿主目录 {} 存在活跃建卷锁，操作仍在进行中",
                journal.host_root.display()
            ),
            "等待当前建卷任务完成后再执行 yugfs volume recover".into(),
            false,
            false,
            None,
        ));
        return Ok(());
    }

    // 写模式下获取宿主互斥锁，避免恢复与新建并发竞争
    let _lock_guard = if !dry_run {
        match HostCreateLock::try_acquire(reg_path, &journal.host_root)? {
            Some(l) => Some(l),
            None => {
                report.skipped += 1;
                report.items.push(make_item(
                    VolumeRecoveryKind::InProgress,
                    "skipped",
                    format!(
                        "宿主目录 {} 刚刚被其他建卷进程锁定，跳过恢复",
                        journal.host_root.display()
                    ),
                    "等待并发建卷完成后再执行 yugfs volume recover".into(),
                    false,
                    false,
                    None,
                ));
                return Ok(());
            }
        }
    } else {
        None
    };

    // 2. 若正式登记记录已存在
    if let Some(rec) = healthy_records.get(&journal.volume_id) {
        if journal_matches_record(journal, rec) {
            if dry_run {
                report.recovered += 1;
                report.items.push(make_item(
                    VolumeRecoveryKind::MountedUnregistered,
                    "would_recover",
                    "正式登记记录已存在且实时核验健康，仅残留已完成的操作日志".into(),
                    "移除 --dry-run 后将安全清理该过期操作日志".into(),
                    false,
                    false,
                    None,
                ));
            } else {
                let removed = delete_journal(jdir, &journal.operation_id)?;
                report.recovered += 1;
                report.items.push(make_item(
                    VolumeRecoveryKind::MountedUnregistered,
                    "recovered",
                    "正式登记记录已存在且实时核验健康，已清理残留操作日志".into(),
                    "卷已就绪，无需进一步操作".into(),
                    false,
                    removed,
                    None,
                ));
            }
        } else {
            report.manual_required += 1;
            report.warnings.push(format!(
                "操作日志 {} 与既有正式登记记录 {} 身份不一致，已保留现场",
                journal.operation_id, journal.volume_id
            ));
            report.items.push(make_item(
                VolumeRecoveryKind::IdentityMismatch,
                "manual_required",
                "操作日志记录的宿主/镜像/入口或卷 GUID 与既有正式登记记录不一致".into(),
                "请人工核对正式登记与操作日志，确认无冲突后再手工处理".into(),
                false,
                false,
                None,
            ));
        }
        return Ok(());
    }
    if known_record_ids.contains(&journal.volume_id) {
        report.manual_required += 1;
        report.items.push(make_item(
            VolumeRecoveryKind::IdentityMismatch,
            "manual_required",
            "存在同名正式登记文件但未能通过健康核验，保留关联操作日志供排查".into(),
            "请先人工核查损坏或身份异常的正式登记记录，切勿自动覆盖".into(),
            false,
            false,
            None,
        ));
        return Ok(());
    }

    // 3. 实时探查宿主目录、挂载入口与 VHDX 镜像（绝不仅凭日志阶段推断状态）
    let host_chain = match Chain::plain(&journal.host_root) {
        Ok(c) => c,
        Err(e) => {
            report.manual_required += 1;
            let reason = format!(
                "操作日志指向的宿主目录 {} 缺失或不可访问：{}",
                journal.host_root.display(),
                e.message
            );
            report.warnings.push(reason.clone());
            report.items.push(make_item(
                VolumeRecoveryKind::IdentityMismatch,
                "manual_required",
                reason,
                "请确认宿主目录是否被移动、删除或替换；确认无残留磁盘后再手工处理操作日志".into(),
                false,
                false,
                Some(e),
            ));
            return Ok(());
        }
    };
    let real_host_id: ObjectId = id(host_chain.last())?.into();
    if let Some(expected_host) = journal.host_id
        && real_host_id != expected_host
    {
        report.manual_required += 1;
        let reason = "宿主目录对象身份（host_id）已变化，宿主目录可能被重建或替换".to_string();
        report.warnings.push(reason.clone());
        report.items.push(make_item(
            VolumeRecoveryKind::IdentityMismatch,
            "manual_required",
            reason,
            "已拒绝自动恢复并保留现场，请人工核实宿主目录与虚拟磁盘归属".into(),
            false,
            false,
            None,
        ));
        return Ok(());
    }

    let entry_file = match super::entry(host_chain.last()) {
        Ok(f) => Some(f),
        Err(e) if e.os_code == Some(2) || e.code == "SOURCE_NOT_FOUND" => None,
        Err(e) => {
            report.manual_required += 1;
            report.items.push(make_item(
                VolumeRecoveryKind::IdentityMismatch,
                "manual_required",
                format!("无法打开挂载入口目录：{}", e.message),
                "请人工核查挂载入口权限及目录状态".into(),
                false,
                false,
                Some(e),
            ));
            return Ok(());
        }
    };
    let real_entry_id: Option<ObjectId> = match &entry_file {
        Some(f) => Some(id(f)?.into()),
        None => None,
    };
    if let Some(expected_entry) = journal.entry_id
        && real_entry_id != Some(expected_entry)
    {
        report.manual_required += 1;
        let reason =
            "挂载入口目录身份（entry_id）与建卷日志不符，挂载入口已被重建或替换".to_string();
        report.warnings.push(reason.clone());
        report.items.push(make_item(
            VolumeRecoveryKind::IdentityMismatch,
            "manual_required",
            reason,
            "已拒绝自动恢复并保留现场，请人工核查挂载目录内容与磁盘状态".into(),
            false,
            false,
            None,
        ));
        return Ok(());
    }

    let mounted = match &entry_file {
        Some(f) => ops.is_mount_point(&journal.mount_path, f)?,
        None => false,
    };
    let has_user_data = mount_has_user_data(&journal.mount_path)?;

    // 检查 VHDX 镜像文件是否存在
    let vhdx_exists = journal.vhdx_path.try_exists()?;
    if !vhdx_exists {
        if mounted {
            report.manual_required += 1;
            let reason = "VHDX 镜像文件不存在，但挂载入口处于挂载状态，现场不一致".to_string();
            report.warnings.push(reason.clone());
            report.items.push(make_item(
                VolumeRecoveryKind::IdentityMismatch,
                "manual_required",
                reason,
                "已保留现场，请人工核查挂载点当前指向的卷后再处理".into(),
                false,
                false,
                None,
            ));
            return Ok(());
        }
        if has_user_data {
            report.manual_required += 1;
            let reason = "未发现 VHDX 镜像，但挂载入口目录内包含非空用户数据".to_string();
            report.warnings.push(reason.clone());
            report.items.push(make_item(
                VolumeRecoveryKind::UnregisteredWithUserData,
                "manual_required",
                reason,
                "禁止自动清理包含用户数据的目录，请人工备份核查后再处理".into(),
                false,
                false,
                None,
            ));
            return Ok(());
        }
        // 中断在 Creating（尚未生成任何 VHDX 镜像，也无用户数据），清理过期日志严格安全
        if dry_run {
            report.recovered += 1;
            report.items.push(make_item(
                VolumeRecoveryKind::IncompleteBeforeVhdx,
                "would_recover",
                "建卷在创建 VHDX 前中断，磁盘无残留镜像与用户数据".into(),
                "移除 --dry-run 将清理该过期操作日志，之后可重新执行 yugfs volume create".into(),
                false,
                false,
                None,
            ));
        } else {
            let removed = delete_journal(jdir, &journal.operation_id)?;
            report.recovered += 1;
            report.items.push(make_item(
                VolumeRecoveryKind::IncompleteBeforeVhdx,
                "recovered",
                "建卷在创建 VHDX 前中断，已安全清理过期操作日志（未删除任何目录）".into(),
                "可重新执行 yugfs volume create 完成建卷".into(),
                false,
                removed,
                None,
            ));
        }
        return Ok(());
    }

    // VHDX 存在：实时校验 image_id
    let (real_image_id, _len, _alloc) = match ops.image_info(&journal.vhdx_path) {
        Ok(v) => v,
        Err(e) => {
            report.manual_required += 1;
            let reason = format!("无法读取 VHDX 镜像文件身份：{}", e.message);
            report.warnings.push(reason.clone());
            report.items.push(make_item(
                VolumeRecoveryKind::IdentityMismatch,
                "manual_required",
                reason,
                "请人工核查 storage.vhdx 是否为有效常规文件及访问权限".into(),
                false,
                false,
                Some(e),
            ));
            return Ok(());
        }
    };
    if let Some(expected_image) = journal.image_id
        && real_image_id != expected_image
    {
        report.manual_required += 1;
        let reason = "VHDX 镜像文件身份（image_id）与建卷日志不符，镜像可能已被替换".to_string();
        report.warnings.push(reason.clone());
        report.items.push(make_item(
            VolumeRecoveryKind::IdentityMismatch,
            "manual_required",
            reason,
            "已拒绝自动恢复并保留现场，请人工核实 storage.vhdx 归属".into(),
            false,
            false,
            None,
        ));
        return Ok(());
    }

    // 打开虚拟磁盘句柄并实时核验 VirtualDiskId 与附加状态
    let disk = match ops.open_disk(&journal.vhdx_path, false) {
        Ok(d) => d,
        Err(e) if e.os_code == Some(5) && !ops.is_admin() => {
            report.manual_required += 1;
            let reason = "当前为普通用户权限，无法打开底层 VHD 句柄核验 VirtualDiskId 与磁盘区段"
                .to_string();
            report.warnings.push(reason.clone());
            report.items.push(make_item(
                if mounted && has_user_data {
                    VolumeRecoveryKind::UnregisteredWithUserData
                } else if mounted {
                    VolumeRecoveryKind::MountedUnregistered
                } else {
                    VolumeRecoveryKind::UnregisteredVhdx
                },
                "manual_required",
                reason,
                "请以管理员权限运行 yugfs volume recover 完成完整虚拟磁盘身份核验".into(),
                false,
                false,
                Some(e),
            ));
            return Ok(());
        }
        Err(e) => {
            report.manual_required += 1;
            let reason = format!("无法打开 VHDX 虚拟磁盘进行只读核验：{}", e.message);
            report.warnings.push(reason.clone());
            report.items.push(make_item(
                VolumeRecoveryKind::UnregisteredVhdx,
                "manual_required",
                reason,
                "已保留 storage.vhdx 与操作日志，请人工核查镜像完整性与占用进程".into(),
                false,
                false,
                Some(e),
            ));
            return Ok(());
        }
    };

    let real_vdisk_id = match disk.identity() {
        Ok(id) => id,
        Err(e) => {
            report.manual_required += 1;
            let reason = format!("无法读取虚拟磁盘 VirtualDiskId：{}", e.message);
            report.warnings.push(reason.clone());
            report.items.push(make_item(
                VolumeRecoveryKind::UnregisteredVhdx,
                "manual_required",
                reason,
                "已保留现场，请人工核查 VHDX 元数据".into(),
                false,
                false,
                Some(e),
            ));
            return Ok(());
        }
    };
    if ops.image_info(&journal.vhdx_path)?.0 != real_image_id {
        report.manual_required += 1;
        let reason = "核验期间 VHDX 镜像文件身份发生变化，已中止恢复".to_string();
        report.warnings.push(reason.clone());
        report.items.push(make_item(
            VolumeRecoveryKind::IdentityMismatch,
            "manual_required",
            reason,
            "请确认无并发修改后重新核查".into(),
            false,
            false,
            None,
        ));
        return Ok(());
    }
    if let Some(expected_vdid) = journal.virtual_disk_id.as_deref()
        && real_vdisk_id != expected_vdid
    {
        report.manual_required += 1;
        let reason = format!(
            "虚拟磁盘 ID（VirtualDiskId）发生变化：日志记录 {}，实时查询 {}，拒绝自动恢复",
            expected_vdid, real_vdisk_id
        );
        report.warnings.push(reason.clone());
        report.items.push(make_item(
            VolumeRecoveryKind::IdentityMismatch,
            "manual_required",
            reason,
            "已保留现场，禁止自动登记、卸载或删除；请人工核查 storage.vhdx 来源".into(),
            false,
            false,
            None,
        ));
        return Ok(());
    }

    let attached_info = disk.inspect_attached()?;
    if let Some(att) = &attached_info
        && att.bus_type != BUS_TYPE_VIRTUAL
    {
        report.manual_required += 1;
        let reason = format!(
            "磁盘总线类型为 {} 而非 15（Virtual），疑似非虚拟磁盘，严禁自动恢复",
            att.bus_type
        );
        report.warnings.push(reason.clone());
        report.items.push(make_item(
            VolumeRecoveryKind::IdentityMismatch,
            "manual_required",
            reason,
            "已立即中止并保留现场，绝不对物理磁盘执行任何操作".into(),
            false,
            false,
            None,
        ));
        return Ok(());
    }

    // 分支 A：已挂载的未登记卷
    if mounted {
        let actual_guid = match ops.mount_point_guid(&journal.mount_path) {
            Ok(g) => g,
            Err(e) => {
                report.manual_required += 1;
                let reason = format!("无法读取已挂载入口指向的卷 GUID：{}", e.message);
                report.warnings.push(reason.clone());
                report.items.push(make_item(
                    if has_user_data {
                        VolumeRecoveryKind::UnregisteredWithUserData
                    } else {
                        VolumeRecoveryKind::IdentityMismatch
                    },
                    "manual_required",
                    reason,
                    "已保留现场，请人工核查挂载点状态".into(),
                    false,
                    false,
                    Some(e),
                ));
                return Ok(());
            }
        };

        if let Some(expected_guid) = journal.volume_guid.as_deref()
            && !actual_guid.eq_ignore_ascii_case(expected_guid)
        {
            report.manual_required += 1;
            let reason = format!(
                "挂载点指向其他卷 GUID：日志记录 {}，实际指向 {}",
                expected_guid, actual_guid
            );
            report.warnings.push(reason.clone());
            report.items.push(make_item(
                VolumeRecoveryKind::IdentityMismatch,
                "manual_required",
                reason,
                "已拒绝自动登记或卸载，请人工核实挂载点指向的真实卷".into(),
                false,
                false,
                None,
            ));
            return Ok(());
        }

        // 用户数据保护：挂载点含用户数据且非已完成验证的受管建卷 -> 严禁自动变更
        if has_user_data && !journal.passed_validation() {
            report.manual_required += 1;
            let reason = format!(
                "未登记卷 {} 的挂载点内存在非空用户数据，且操作日志（阶段 {}）未完成建卷校验，禁止自动登记、删除、格式化、分区或卸载",
                journal.mount_path.display(),
                journal.stage
            );
            report.warnings.push(reason.clone());
            report.items.push(make_item(
                VolumeRecoveryKind::UnregisteredWithUserData,
                "manual_required",
                reason,
                "请先人工核查并备份挂载点内的用户文件，确认数据归属后再手工决定后续操作".into(),
                false,
                false,
                None,
            ));
            return Ok(());
        }

        // 严格核验已挂载卷的附加盘属性、区段和 ReFS 块克隆能力
        let Some(att) = &attached_info else {
            report.manual_required += 1;
            let reason = "挂载点已挂载，但对应 VHDX 未处于附加状态，归属冲突".to_string();
            report.warnings.push(reason.clone());
            report.items.push(make_item(
                VolumeRecoveryKind::IdentityMismatch,
                "manual_required",
                reason,
                "已保留现场，请人工核实挂载卷所属磁盘".into(),
                false,
                false,
                None,
            ));
            return Ok(());
        };
        if att.partition_style != PARTITION_STYLE_GPT {
            report.manual_required += 1;
            let reason = format!(
                "虚拟磁盘分区表类型不是 GPT（实际 PartitionStyle={}）",
                att.partition_style
            );
            report.warnings.push(reason.clone());
            report.items.push(make_item(
                VolumeRecoveryKind::IdentityMismatch,
                "manual_required",
                reason,
                "已保留现场，请人工核查磁盘分区结构".into(),
                false,
                false,
                None,
            ));
            return Ok(());
        }
        let actual_extent = match disk.extent(&actual_guid) {
            Ok(ext) => ext,
            Err(e) => {
                report.manual_required += 1;
                let reason = format!("挂载卷磁盘区段与当前 VHDX 不匹配：{}", e.message);
                report.warnings.push(reason.clone());
                report.items.push(make_item(
                    VolumeRecoveryKind::IdentityMismatch,
                    "manual_required",
                    reason,
                    "已拒绝自动恢复并保留现场，请人工核查磁盘区段映射".into(),
                    false,
                    false,
                    Some(e),
                ));
                return Ok(());
            }
        };
        if let (Some(eo), Some(el)) = (journal.partition_offset, journal.partition_length)
            && actual_extent != (eo, el)
        {
            report.manual_required += 1;
            let reason = format!(
                "磁盘区段与建卷日志不符：日志记录 ({eo}, {el})，实时查询 ({}, {})",
                actual_extent.0, actual_extent.1
            );
            report.warnings.push(reason.clone());
            report.items.push(make_item(
                VolumeRecoveryKind::IdentityMismatch,
                "manual_required",
                reason,
                "已拒绝自动登记并保留现场，请人工核查分区区段".into(),
                false,
                false,
                None,
            ));
            return Ok(());
        }
        let caps = match ops.describe_volume(&actual_guid) {
            Ok(c) => c,
            Err(e) => {
                report.manual_required += 1;
                let reason = format!("无法查询卷 ReFS 块克隆能力：{}", e.message);
                report.warnings.push(reason.clone());
                report.items.push(make_item(
                    VolumeRecoveryKind::MountedUnregistered,
                    "manual_required",
                    reason,
                    "请检查卷健康状态后重新运行 yugfs volume recover".into(),
                    false,
                    false,
                    Some(e),
                ));
                return Ok(());
            }
        };
        if !caps.can_clone() {
            report.manual_required += 1;
            let reason = format!(
                "已挂载卷文件系统为 {}（块引用计数={}），不支持 ReFS 块克隆",
                caps.file_system, caps.block_refcounting
            );
            report.warnings.push(reason.clone());
            report.items.push(make_item(
                VolumeRecoveryKind::MountedUnregistered,
                "manual_required",
                reason,
                "已拒绝自动登记，请人工核查该卷是否为受管 ReFS Dev Drive".into(),
                false,
                false,
                None,
            ));
            return Ok(());
        }

        // 当且仅当日志记录了完整对象身份且全部 8 项实时核验通过，才允许安全补写正式登记记录！
        let all_identities_recorded_and_matched = journal.host_id == Some(real_host_id)
            && journal.image_id == Some(real_image_id)
            && journal.entry_id == real_entry_id
            && journal.virtual_disk_id.as_deref() == Some(real_vdisk_id.as_str())
            && journal
                .volume_guid
                .as_deref()
                .is_some_and(|g| g.eq_ignore_ascii_case(&actual_guid))
            && journal.partition_offset == Some(actual_extent.0)
            && journal.partition_length == Some(actual_extent.1);

        if !all_identities_recorded_and_matched {
            report.manual_required += 1;
            let reason = "操作日志缺少完整对象身份基线（如 image_id / virtual_disk_id / volume_guid / partition_extent 未全部落盘），拒绝盲目自动登记".to_string();
            report.warnings.push(reason.clone());
            report.items.push(make_item(
                if has_user_data {
                    VolumeRecoveryKind::UnregisteredWithUserData
                } else {
                    VolumeRecoveryKind::MountedUnregistered
                },
                "manual_required",
                reason,
                "请人工核实该卷归属与数据后手工处理，切勿自动格式化或删除".into(),
                false,
                false,
                None,
            ));
            return Ok(());
        }

        // 所有对象身份与 ReFS 块克隆能力实时核验通过 -> 安全补齐正式登记记录并清理 journal！
        if dry_run {
            report.recovered += 1;
            report.items.push(make_item(
                VolumeRecoveryKind::MountedUnregistered,
                "would_recover",
                "已挂载未登记卷的全部对象身份（宿主、镜像、入口、VirtualDiskId、Volume GUID、磁盘区段与 ReFS 块克隆能力）均实时核验匹配"
                    .into(),
                "移除 --dry-run 将安全补写正式登记记录 <volume_id>.json 并清理操作日志".into(),
                false,
                false,
                None,
            ));
            return Ok(());
        }

        let rec = Record {
            volume_id: journal.volume_id.clone(),
            root: journal.host_root.clone(),
            host_id: real_host_id.into(),
            image_id: real_image_id.into(),
            entry_id: real_entry_id
                .ok_or_else(|| unsafe_path("缺少挂载入口身份"))?
                .into(),
            virtual_disk_id: real_vdisk_id,
            volume_guid: actual_guid,
            virtual_bytes: journal.requested_bytes,
            partition_offset: Some(actual_extent.0),
            partition_length: Some(actual_extent.1),
            sparse: ops
                .image_sparse(&journal.vhdx_path)
                .or(journal.sparse.then_some(true)),
        };
        drop(disk);
        let reg_chain = super::ensure_dir(reg_path)?;
        let write_res = ops
            .before_write_record(reg_path, &rec.volume_id)
            .and_then(|_| write_record_atomic(reg_chain.last(), &rec));
        match write_res {
            Ok(()) => {
                let removed = delete_journal(jdir, &journal.operation_id)?;
                report.recovered += 1;
                report.items.push(make_item(
                    VolumeRecoveryKind::MountedUnregistered,
                    "recovered",
                    "全部对象身份与 ReFS 块克隆能力实时核验通过，已安全补写正式登记记录并清理操作日志"
                        .into(),
                    "卷已恢复为正式受管状态，可正常运行 yugfs volume info / doctor 复核".into(),
                    true,
                    removed,
                    None,
                ));
            }
            Err(e) => {
                let err = e.stage("register");
                report.failed += 1;
                report.errors.push(err.clone());
                report.items.push(make_item(
                    VolumeRecoveryKind::MountedUnregistered,
                    "failed",
                    format!("补写正式登记记录失败（已保留操作日志）：{}", err.message),
                    "解除登记目录写入故障后可再次运行 yugfs volume recover 幂等重试".into(),
                    false,
                    false,
                    Some(err),
                ));
            }
        }
        return Ok(());
    }

    // 分支 B：未挂载，但检测到挂载目录里存在非空用户数据
    if has_user_data {
        report.manual_required += 1;
        let reason = format!(
            "挂载入口目录 {} 当前未挂载，但目录内包含非空用户数据；禁止自动删除或覆盖",
            journal.mount_path.display()
        );
        report.warnings.push(reason.clone());
        report.items.push(make_item(
            VolumeRecoveryKind::UnregisteredWithUserData,
            "manual_required",
            reason,
            "请先人工核查并备份挂载目录中的文件，再决定如何处理关联的 storage.vhdx".into(),
            false,
            false,
            None,
        ));
        return Ok(());
    }

    // 分支 C：未挂载，且虚拟磁盘处于已附加状态（Attached / Initialized / Partitioned / Formatted 中断）
    if let Some(att) = &attached_info {
        report.manual_required += 1;
        let state_desc = describe_attached_state(att);
        let reason = format!(
            "建卷中断（日志阶段 {}），实时检测到{state_desc}，VirtualDiskId={real_vdisk_id}，尚未挂载且未登记",
            journal.stage
        );
        report.warnings.push(reason.clone());
        report.items.push(make_item(
            VolumeRecoveryKind::AttachedUnmountedDisk,
            "manual_required",
            reason,
            "严禁自动删除 VHDX、重新格式化、重新分区或强制卸载；请人工核查磁盘内容，确认无需保留后在管理员权限下安全分离虚拟磁盘并清理残留文件，再重新执行 yugfs volume create"
                .into(),
            false,
            false,
            None,
        ));
        return Ok(());
    }

    // 分支 D：VHDX 已创建在磁盘上，但未附加、未挂载（Created 中断或重启后残留）
    report.manual_required += 1;
    let reason = format!(
        "建卷中断（日志阶段 {}），宿主目录存在未登记的未附加 VHDX 镜像 {}（VirtualDiskId={real_vdisk_id}）",
        journal.stage,
        journal.vhdx_path.display()
    );
    report.warnings.push(reason.clone());
    report.items.push(make_item(
        VolumeRecoveryKind::UnregisteredVhdx,
        "manual_required",
        reason,
        "为防止误删数据，恢复命令绝不自动删除 VHDX；请人工核实该镜像不包含有效数据后手工删除 storage.vhdx 与关联操作日志，再重新建卷"
            .into(),
        false,
        false,
        None,
    ));
    Ok(())
}
