//! 受管 ReFS 卷与宿主 NTFS 容量评估、膨胀检测与写入预检。
//!
//! 即使 ReFS 动态 VHDX 卷内显示仍有上百 GiB 可用空间，一旦其底层宿主 NTFS 分区剩余空间不足，
//! 动态 VHDX 扩容仍会触发写入失败或卷脱机；本模块统一汇总卷内空间、宿主空间和 VHDX 膨胀指标，
//! 区分告警阈值与硬阻断阈值，供 `volume create`、`doctor` 及上层 `baseline`/`workspace` 调用。
use super::{RealVolumeOps, Record, Volume, ops, read_record_from_dir, registry};
use crate::{Error, Result, storage::platform::*};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    path::{Path, PathBuf},
};

/// 宿主 NTFS 硬阻断剩余空间底线（1 GiB）。
pub const HOST_FREE_BLOCK_BYTES: u64 = 1 << 30;
/// 宿主 NTFS 低空间告警阈值（10 GiB）。
pub const HOST_FREE_WARN_BYTES: u64 = 10 << 30;
/// 目标卷硬阻断剩余空间底线（512 MiB）。
pub const VOLUME_FREE_BLOCK_BYTES: u64 = 512 << 20;
/// 目标卷低空间告警阈值（5 GiB）。
pub const VOLUME_FREE_WARN_BYTES: u64 = 5 << 30;
/// 判定动态 VHDX 显著膨胀的最小宿主分配量（4 GiB）。
pub const BLOAT_MIN_ALLOC_BYTES: u64 = 4 << 30;
/// 判定动态 VHDX 显著膨胀的最小宿主超额占用（2 GiB）。
pub const BLOAT_MIN_DELTA_BYTES: u64 = 2 << 30;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CapacityRisk {
    Ok,
    Warning,
    Blocked,
}

impl CapacityRisk {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Warning => "warning",
            Self::Blocked => "blocked",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CapacityIssue {
    pub severity: CapacityRisk,
    pub code: String,
    pub message: String,
    pub suggestion: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CapacitySnapshot {
    pub path: Option<PathBuf>,
    pub volume_id: Option<String>,
    pub volume_guid: Option<String>,
    pub managed: bool,
    pub volume_free_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub volume_used_bytes: Option<u64>,
    pub host_free_bytes: Option<u64>,
    pub virtual_bytes: Option<u64>,
    pub image_length: Option<u64>,
    pub host_allocated_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_sparse: Option<bool>,
    #[serde(default)]
    pub is_physical_dev_drive: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CapacityReport {
    pub path: Option<PathBuf>,
    pub volume_id: Option<String>,
    pub volume_guid: Option<String>,
    pub managed: bool,
    pub required_bytes: u64,
    pub volume_free_bytes: Option<u64>,
    pub volume_used_bytes: Option<u64>,
    pub host_free_bytes: Option<u64>,
    pub virtual_bytes: Option<u64>,
    pub image_length: Option<u64>,
    pub host_allocated_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_sparse: Option<bool>,
    #[serde(default)]
    pub is_physical_dev_drive: bool,
    pub reclaimable_estimate_bytes: Option<u64>,
    pub bloat_ratio: Option<f64>,
    pub vhdx_bloated: bool,
    pub risk: CapacityRisk,
    pub blocked: bool,
    pub issues: Vec<CapacityIssue>,
    pub warnings: Vec<String>,
    pub suggestions: Vec<String>,
}

fn format_mib(bytes: u64) -> String {
    const GIB: u64 = 1 << 30;
    const MIB: u64 = 1 << 20;
    if bytes >= GIB {
        format!("{:.1} GiB", bytes as f64 / GIB as f64)
    } else {
        format!("{} MiB", bytes / MIB)
    }
}

fn round_2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

fn push_issue(
    issues: &mut Vec<CapacityIssue>,
    warnings: &mut Vec<String>,
    suggestions: &mut Vec<String>,
    severity: CapacityRisk,
    code: &str,
    message: String,
    suggestion: String,
) {
    warnings.push(message.clone());
    if !suggestions.contains(&suggestion) {
        suggestions.push(suggestion.clone());
    }
    issues.push(CapacityIssue {
        severity,
        code: code.to_owned(),
        message,
        suggestion,
    });
}

/// 纯容量评估函数：根据卷与宿主指标及本次需求字节数，输出结构化风险、阻断判定、膨胀比与建议。
pub fn evaluate_capacity(snapshot: &CapacitySnapshot, required_bytes: u64) -> CapacityReport {
    let mut issues = Vec::new();
    let mut warnings = Vec::new();
    let mut suggestions = Vec::new();
    let label = snapshot
        .volume_id
        .as_deref()
        .or(snapshot.volume_guid.as_deref())
        .unwrap_or("当前卷");

    // 1. 评估 ReFS / 目标卷内可用空间
    if let Some(vf) = snapshot.volume_free_bytes {
        let hard_needed = required_bytes.saturating_add(VOLUME_FREE_BLOCK_BYTES);
        if (required_bytes > 0 && vf < hard_needed) || vf < VOLUME_FREE_BLOCK_BYTES {
            push_issue(
                &mut issues,
                &mut warnings,
                &mut suggestions,
                CapacityRisk::Blocked,
                "VOLUME_SPACE_INSUFFICIENT",
                format!(
                    "卷 {label} 可用空间不足（当前剩余 {}，需求 {}，安全底线 {}）",
                    format_mib(vf),
                    format_mib(required_bytes),
                    format_mib(VOLUME_FREE_BLOCK_BYTES)
                ),
                "请先清理旧工作空间或裁剪历史基线（yugfs baseline prune），释放卷内空间后重试"
                    .into(),
            );
        } else if vf.saturating_sub(required_bytes) < VOLUME_FREE_WARN_BYTES {
            push_issue(
                &mut issues,
                &mut warnings,
                &mut suggestions,
                CapacityRisk::Warning,
                "VOLUME_SPACE_LOW",
                format!(
                    "卷 {label} 可用空间偏低（当前剩余 {}，预计操作后剩余 {}）",
                    format_mib(vf),
                    format_mib(vf.saturating_sub(required_bytes))
                ),
                "建议及时清理不再使用的工作空间和旧基线，避免 ReFS 卷空间耗尽".into(),
            );
        }
    }

    // 2. 评估宿主 NTFS 可用空间（对受管动态 VHDX 与建卷宿主均生效）
    if let Some(hf) = snapshot.host_free_bytes {
        let host_hard_needed = required_bytes.saturating_add(HOST_FREE_BLOCK_BYTES);
        if (required_bytes > 0 && hf < host_hard_needed) || hf < HOST_FREE_BLOCK_BYTES {
            let extra = match snapshot.volume_free_bytes {
                Some(vf) if vf >= required_bytes.saturating_add(VOLUME_FREE_BLOCK_BYTES) => {
                    format!(
                        "（尽管 ReFS 卷内仍显示剩余 {}，但底层动态 VHDX 无法在宿主 NTFS 扩容）",
                        format_mib(vf)
                    )
                }
                _ => String::new(),
            };
            push_issue(
                &mut issues,
                &mut warnings,
                &mut suggestions,
                CapacityRisk::Blocked,
                "HOST_SPACE_INSUFFICIENT",
                format!(
                    "受管卷 {label} 宿主 NTFS 剩余空间不足（当前剩余 {}，需求 {}，安全底线 {}）{extra}",
                    format_mib(hf),
                    format_mib(required_bytes),
                    format_mib(HOST_FREE_BLOCK_BYTES)
                ),
                "请释放宿主 NTFS 磁盘空间，或在空闲安全卸载后使用 Optimize-VHD 压缩 VHDX 镜像"
                    .into(),
            );
        } else if hf.saturating_sub(required_bytes) < HOST_FREE_WARN_BYTES {
            let extra = match snapshot.volume_free_bytes {
                Some(vf) if vf >= VOLUME_FREE_WARN_BYTES => {
                    format!(
                        "；ReFS 卷内虽显示剩余 {}，仍存在动态 VHDX 扩容风险",
                        format_mib(vf)
                    )
                }
                _ => String::new(),
            };
            push_issue(
                &mut issues,
                &mut warnings,
                &mut suggestions,
                CapacityRisk::Warning,
                "HOST_SPACE_LOW",
                format!(
                    "受管卷 {label} 宿主 NTFS 剩余空间低于 10 GiB（当前 {}）{extra}",
                    format_mib(hf)
                ),
                "建议预留至少 10 GiB 宿主 NTFS 可用空间，并定期评估 VHDX 实际分配占用".into(),
            );
        }
    } else if snapshot.managed {
        push_issue(
            &mut issues,
            &mut warnings,
            &mut suggestions,
            CapacityRisk::Warning,
            "HOST_SPACE_UNKNOWN",
            format!("未能获取受管卷 {label} 宿主 NTFS 剩余空间，无法确认动态 VHDX 扩容余量"),
            "请检查宿主目录权限及卷状态后运行 yugfs doctor 复核".into(),
        );
    }

    // 3. 评估动态 VHDX 分配膨胀风险
    let volume_used_bytes = snapshot.volume_used_bytes.or_else(|| {
        match (snapshot.virtual_bytes, snapshot.volume_free_bytes) {
            (Some(vb), Some(vf)) => Some(vb.saturating_sub(vf)),
            _ => None,
        }
    });
    let (reclaimable_estimate_bytes, bloat_ratio, vhdx_bloated) = match (
        snapshot.host_allocated_bytes,
        volume_used_bytes,
    ) {
        (Some(alloc), Some(used)) => {
            let reclaim = alloc.saturating_sub(used);
            let ratio = if used > 0 {
                Some(round_2(alloc as f64 / used as f64))
            } else if alloc > 0 {
                // 卷内占用为 0 但宿主已分配显著空间时，以 1 MiB 为基准计算比值，避免 JSON NaN/Inf
                Some(round_2(alloc as f64 / (1 << 20) as f64))
            } else {
                Some(1.0)
            };
            let bloated = alloc >= BLOAT_MIN_ALLOC_BYTES
                && alloc > used.saturating_mul(2)
                && reclaim >= BLOAT_MIN_DELTA_BYTES;
            if bloated {
                let ratio_text = ratio
                    .map(|r| format!("，膨胀比约 {r:.2}x"))
                    .unwrap_or_default();
                let suggestion = if snapshot.image_sparse == Some(true) {
                    "当前为稀疏动态 VHDX，支持读写挂载期自动回收；如刚删除大量文件请等待约 20–30 秒自然回收，或空闲时按需运行 ReTrim，通常无需离线压缩"
                } else {
                    "建议在无活跃工作空间写入时安全卸载卷，并手动执行 Optimize-VHD 回收宿主空间"
                };
                push_issue(
                    &mut issues,
                    &mut warnings,
                    &mut suggestions,
                    CapacityRisk::Warning,
                    "VHDX_BLOAT",
                    format!(
                        "受管卷 {label} 动态 VHDX 宿主分配空间（{}）显著高于卷内实际占用（{}）{ratio_text}",
                        format_mib(alloc),
                        format_mib(used)
                    ),
                    suggestion.into(),
                );
            }
            (Some(reclaim), ratio, bloated)
        }
        _ => (None, None, false),
    };

    let blocked = issues.iter().any(|i| i.severity == CapacityRisk::Blocked);
    let risk = if blocked {
        CapacityRisk::Blocked
    } else if !issues.is_empty() {
        CapacityRisk::Warning
    } else {
        CapacityRisk::Ok
    };

    CapacityReport {
        path: snapshot.path.clone(),
        volume_id: snapshot.volume_id.clone(),
        volume_guid: snapshot.volume_guid.clone(),
        managed: snapshot.managed,
        required_bytes,
        volume_free_bytes: snapshot.volume_free_bytes,
        volume_used_bytes,
        host_free_bytes: snapshot.host_free_bytes,
        virtual_bytes: snapshot.virtual_bytes,
        image_length: snapshot.image_length,
        host_allocated_bytes: snapshot.host_allocated_bytes,
        image_sparse: snapshot.image_sparse,
        is_physical_dev_drive: snapshot.is_physical_dev_drive,
        reclaimable_estimate_bytes,
        bloat_ratio,
        vhdx_bloated,
        risk,
        blocked,
        issues,
        warnings,
        suggestions,
    }
}

/// 建卷前的宿主 NTFS 容量预检。
pub fn evaluate_host_for_create(host_root: &Path, host_free_bytes: Option<u64>) -> CapacityReport {
    let mut report = evaluate_capacity(
        &CapacitySnapshot {
            path: Some(host_root.to_path_buf()),
            volume_id: None,
            volume_guid: None,
            managed: true,
            volume_free_bytes: None,
            volume_used_bytes: None,
            host_free_bytes,
            virtual_bytes: None,
            image_length: None,
            host_allocated_bytes: None,
            image_sparse: None,
            is_physical_dev_drive: false,
        },
        0,
    );
    if host_free_bytes.is_none() {
        report.blocked = true;
        report.risk = CapacityRisk::Blocked;
        push_issue(
            &mut report.issues,
            &mut report.warnings,
            &mut report.suggestions,
            CapacityRisk::Blocked,
            "HOST_SPACE_UNKNOWN",
            "无法读取宿主 NTFS 分区剩余空间，已阻止建卷".into(),
            "请确认宿主路径位于可用本地 NTFS 磁盘并具备读取权限".into(),
        );
    }
    report
}

/// 针对已枚举的受管卷对象评估容量风险与 VHDX 膨胀状态（供 `doctor` 复用）。
pub fn evaluate_managed_volume_capacity(v: &Volume, required_bytes: u64) -> CapacityReport {
    let snapshot = CapacitySnapshot {
        path: v.image.clone(),
        volume_id: Some(v.volume_id.clone()),
        volume_guid: Some(v.volume_guid.clone()),
        managed: v.managed,
        volume_free_bytes: v.capabilities.as_ref().and_then(|c| c.free_bytes),
        volume_used_bytes: v.volume_used_bytes,
        host_free_bytes: v.host_free_bytes,
        virtual_bytes: v.virtual_bytes,
        image_length: v.image_length,
        host_allocated_bytes: v.host_allocated_bytes,
        image_sparse: v.image_sparse,
        is_physical_dev_drive: v.is_physical_dev_drive,
    };
    evaluate_capacity(&snapshot, required_bytes)
}

/// 轻量解析路径所属规范工作卷 ID（优先返回受管卷 `volume_id`，否则回退为 `volume_guid`）。
/// 仅读取本地目录句柄能力与登记 JSON，绝不调用任务计划或 VHDX 宿主空间探测，适合高频统计采集路径。
pub fn resolve_canonical_volume_id(path: &Path) -> Option<String> {
    Some(
        resolve_volume_target_in(path, &registry().ok()?)
            .ok()?
            .sample_key,
    )
}

/// 检查任意路径所在卷（及其底层受管 VHDX 宿主 NTFS，若为受管卷）的容量状况。
pub fn check_volume_capacity(path: &Path, required_bytes: u64) -> Result<CapacityReport> {
    let reg = registry()?;
    check_volume_capacity_in(path, required_bytes, &reg)
}

fn find_matching_records_in(home: &Path, volume_guid: &str) -> Result<Vec<Record>> {
    let mut matches = Vec::new();
    if !home.try_exists()? {
        return Ok(matches);
    }
    let Ok(dir) = Chain::plain(home) else {
        return Ok(matches);
    };
    let Ok(entries) = fs::read_dir(home) else {
        return Ok(matches);
    };
    for entry_res in entries {
        let Ok(de) = entry_res else {
            continue;
        };
        let path = de.path();
        if path.is_file() && path.extension().is_some_and(|s| s == "json") {
            let key = path.file_stem().unwrap_or_default().to_string_lossy();
            if let Ok(rec) = read_record_from_dir(&key, dir.last())
                && rec.volume_guid.eq_ignore_ascii_case(volume_guid)
            {
                matches.push(rec);
            }
        }
    }
    drop(dir);
    Ok(matches)
}

/// 轻量卷识别上下文：供自动容量采样先检查 60 秒限频，未命中时直接复用已解析的卷 GUID 与登记记录。
pub(crate) struct ResolvedVolumeTarget {
    normalized: PathBuf,
    volume_guid: String,
    matched_records: Vec<Record>,
    sample_key: String,
}

impl ResolvedVolumeTarget {
    pub(crate) fn sample_key(&self) -> &str {
        &self.sample_key
    }
}

/// 轻量识别任意路径所在卷的采样键：受管卷返回登记 `volume_id`，非受管卷返回卷 GUID。
///
/// 仅解析目标路径卷 GUID 并匹配本地登记 JSON，不执行 VHD 打开、磁盘身份校验、全量卷枚举或空间查询，
/// 供自动容量采样在 60 秒限频命中时快速短路；未命中时可通过 `check_resolved_volume_capacity` 直接复用。
pub(crate) fn resolve_volume_target_in(path: &Path, home: &Path) -> Result<ResolvedVolumeTarget> {
    let normalized = local(path)?;
    let chain = Chain::open(&normalized)?;
    let volume_guid = volume_guid_of(chain.last())?;
    let matched_records = find_matching_records_in(home, &volume_guid)?;
    let sample_key = matched_records
        .first()
        .map(|rec| rec.volume_id.clone())
        .unwrap_or_else(|| volume_guid.clone());
    Ok(ResolvedVolumeTarget {
        normalized,
        volume_guid,
        matched_records,
        sample_key,
    })
}

#[cfg(test)]
pub(crate) fn resolve_volume_sample_key_in(path: &Path, home: &Path) -> Result<String> {
    Ok(resolve_volume_target_in(path, home)?.sample_key)
}

/// 复用已识别的目标卷上下文执行单卷容量检查（避免重复路径规范化、目录链打开与登记目录扫描）。
pub(crate) fn check_resolved_volume_capacity(
    target: ResolvedVolumeTarget,
    required_bytes: u64,
) -> Result<CapacityReport> {
    let matched = target
        .matched_records
        .iter()
        .find_map(|rec| ops::probe_record(rec, &RealVolumeOps).ok());
    let caps = match matched.as_ref().and_then(|v| v.capabilities.as_ref()) {
        Some(caps) => caps.clone(),
        None => describe(&target.volume_guid)?,
    };
    let snapshot = if let Some(v) = matched {
        CapacitySnapshot {
            path: Some(target.normalized),
            volume_id: Some(v.volume_id),
            volume_guid: Some(target.volume_guid),
            managed: true,
            volume_free_bytes: caps.free_bytes,
            volume_used_bytes: v.volume_used_bytes,
            host_free_bytes: v.host_free_bytes,
            virtual_bytes: v.virtual_bytes,
            image_length: v.image_length,
            host_allocated_bytes: v.host_allocated_bytes,
            image_sparse: v.image_sparse,
            is_physical_dev_drive: v.is_physical_dev_drive,
        }
    } else {
        CapacitySnapshot {
            path: Some(target.normalized),
            volume_id: None,
            volume_guid: Some(caps.volume.clone()),
            managed: false,
            volume_free_bytes: caps.free_bytes,
            volume_used_bytes: None,
            host_free_bytes: None,
            virtual_bytes: None,
            image_length: None,
            host_allocated_bytes: None,
            image_sparse: None,
            is_physical_dev_drive: caps.can_clone(),
        }
    };
    Ok(evaluate_capacity(&snapshot, required_bytes))
}

/// 在指定登记目录下检查任意路径所在卷与宿主容量状况。
pub fn check_volume_capacity_in(
    path: &Path,
    required_bytes: u64,
    home: &Path,
) -> Result<CapacityReport> {
    let target = resolve_volume_target_in(path, home)?;
    check_resolved_volume_capacity(target, required_bytes)
}

/// 执行容量预检并在触发硬阻断时返回 `DISK_FULL` 错误（附带结构化 `CapacityReport`）。
pub fn enforce_volume_capacity(path: &Path, required_bytes: u64) -> Result<CapacityReport> {
    let reg = registry()?;
    enforce_volume_capacity_in(path, required_bytes, &reg)
}

pub fn enforce_volume_capacity_in(
    path: &Path,
    required_bytes: u64,
    home: &Path,
) -> Result<CapacityReport> {
    let report = check_volume_capacity_in(path, required_bytes, home)?;
    if report.blocked {
        let msg = report
            .issues
            .iter()
            .find(|i| i.severity == CapacityRisk::Blocked)
            .map(|i| i.message.clone())
            .unwrap_or_else(|| "磁盘可用空间不足".into());
        let mut err = Error::new("DISK_FULL", "preflight", msg).at(path);
        err.data = Some(Box::new(serde_json::json!(report)));
        return Err(err);
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refs_has_150gib_free_but_host_ntfs_insufficient_blocks_and_warns() {
        // 场景 A：ReFS 卷内剩余 150 GiB，但宿主 NTFS 仅剩 600 MiB -> 硬阻断
        let blocked = evaluate_capacity(
            &CapacitySnapshot {
                volume_id: Some("vol-1".into()),
                volume_guid: Some(r"\\?\Volume{00000000-0000-0000-0000-000000000001}\".into()),
                managed: true,
                volume_free_bytes: Some(150 << 30),
                host_free_bytes: Some(600 << 20),
                virtual_bytes: Some(200 << 30),
                image_length: Some(200 << 30),
                host_allocated_bytes: Some(50 << 30),
                ..Default::default()
            },
            0,
        );
        assert!(blocked.blocked);
        assert_eq!(blocked.risk, CapacityRisk::Blocked);
        assert!(
            blocked
                .issues
                .iter()
                .any(|i| i.code == "HOST_SPACE_INSUFFICIENT" && i.message.contains("150"))
        );

        // 场景 B：ReFS 卷内剩余 150 GiB，宿主 NTFS 剩余 4 GiB，写入需求 5 GiB -> 硬阻断
        let write_blocked = evaluate_capacity(
            &CapacitySnapshot {
                volume_id: Some("vol-1".into()),
                managed: true,
                volume_free_bytes: Some(150 << 30),
                host_free_bytes: Some(4 << 30),
                virtual_bytes: Some(200 << 30),
                ..Default::default()
            },
            5 << 30,
        );
        assert!(write_blocked.blocked);
        assert_eq!(write_blocked.risk, CapacityRisk::Blocked);

        // 场景 C：ReFS 卷内剩余 150 GiB，宿主 NTFS 剩余 6 GiB，写入需求 0 -> 告警但不阻断
        let warned = evaluate_capacity(
            &CapacitySnapshot {
                volume_id: Some("vol-1".into()),
                managed: true,
                volume_free_bytes: Some(150 << 30),
                host_free_bytes: Some(6 << 30),
                virtual_bytes: Some(200 << 30),
                ..Default::default()
            },
            0,
        );
        assert!(!warned.blocked);
        assert_eq!(warned.risk, CapacityRisk::Warning);
        assert!(warned.issues.iter().any(|i| i.code == "HOST_SPACE_LOW"));
    }

    #[test]
    fn vhdx_bloat_detection_reports_ratio_and_reclaimable_estimate() {
        let report = evaluate_capacity(
            &CapacitySnapshot {
                volume_id: Some("vol-bloat".into()),
                managed: true,
                volume_free_bytes: Some(98 << 30),
                host_free_bytes: Some(120 << 30),
                virtual_bytes: Some(100 << 30), // 卷内占用 2 GiB
                image_length: Some(100 << 30),
                host_allocated_bytes: Some(10 << 30), // 宿主实际分配 10 GiB -> 5.0x 膨胀
                ..Default::default()
            },
            0,
        );
        assert!(!report.blocked);
        assert_eq!(report.risk, CapacityRisk::Warning);
        assert!(report.vhdx_bloated);
        assert_eq!(report.volume_used_bytes, Some(2 << 30));
        assert_eq!(report.reclaimable_estimate_bytes, Some(8 << 30));
        assert_eq!(report.bloat_ratio, Some(5.0));
        assert!(report.issues.iter().any(|i| i.code == "VHDX_BLOAT"));
    }

    #[test]
    fn single_volume_lookup_resolves_key_and_falls_back_on_invalid_identity() {
        let tmp = tempfile::tempdir().unwrap();
        let probe_dir = tmp.path().join("probe");
        fs::create_dir_all(&probe_dir).unwrap();
        let empty_home = tmp.path().join("empty-home");

        // 1. 登记目录不存在时，轻量识别返回卷 GUID，容量查询返回非受管卷报告
        let guid = resolve_volume_sample_key_in(&probe_dir, &empty_home).unwrap();
        assert!(guid.starts_with(r"\\?\Volume{"), "unexpected guid: {guid}");
        let cap_unmanaged = check_volume_capacity_in(&probe_dir, 0, &empty_home).unwrap();
        assert!(!cap_unmanaged.managed);
        assert_eq!(cap_unmanaged.volume_id, None);
        assert_eq!(cap_unmanaged.volume_guid.as_deref(), Some(guid.as_str()));
        assert!(cap_unmanaged.volume_free_bytes.is_some());

        // 2. 登记目录含多个无关损坏记录 + 一条匹配 GUID 但身份伪造的记录
        let fake_home = tmp.path().join("fake-home");
        fs::create_dir_all(&fake_home).unwrap();
        for i in 0..5 {
            let unrelated = Record {
                volume_id: format!("deadbeef-{i}"),
                root: tmp.path().join(format!("missing-host-{i}")),
                host_id: Id(0, [0; 16]),
                image_id: Id(0, [0; 16]),
                entry_id: Id(0, [0; 16]),
                virtual_disk_id: "00000000-0000-0000-0000-000000000000".into(),
                volume_guid: format!(r"\\?\Volume{{00000000-0000-0000-0000-00000000000{i}}}\"),
                virtual_bytes: 50 << 30,
                partition_offset: None,
                partition_length: None,
                sparse: Some(true),
            };
            fs::write(
                fake_home.join(format!("deadbeef-{i}.json")),
                serde_json::to_vec(&unrelated).unwrap(),
            )
            .unwrap();
        }
        let forged = Record {
            volume_id: "feedbeef-1".into(),
            root: tmp.path().join("missing-forged-host"),
            host_id: Id(0, [0; 16]),
            image_id: Id(0, [0; 16]),
            entry_id: Id(0, [0; 16]),
            virtual_disk_id: "00000000-0000-0000-0000-000000000009".into(),
            volume_guid: guid.clone(),
            virtual_bytes: 50 << 30,
            partition_offset: None,
            partition_length: None,
            sparse: Some(true),
        };
        fs::write(
            fake_home.join("feedbeef-1.json"),
            serde_json::to_vec(&forged).unwrap(),
        )
        .unwrap();

        // 轻量识别命中登记 volume_id；完整容量检查因身份校验失败而安全回退为非受管卷
        assert_eq!(
            resolve_volume_sample_key_in(&probe_dir, &fake_home).unwrap(),
            "feedbeef-1"
        );
        let cap_fallback = check_volume_capacity_in(&probe_dir, 0, &fake_home).unwrap();
        assert!(!cap_fallback.managed);
        assert_eq!(cap_fallback.volume_id, None);
        assert_eq!(cap_fallback.volume_guid.as_deref(), Some(guid.as_str()));

        // 3. 目标路径不存在时保持错误语义
        let missing = tmp.path().join("does-not-exist");
        assert!(resolve_volume_sample_key_in(&missing, &empty_home).is_err());
        assert!(check_volume_capacity_in(&missing, 0, &empty_home).is_err());
    }
}
