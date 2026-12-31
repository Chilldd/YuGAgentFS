//! 只读扫描已授权受管工作空间：按支持矩阵记录文件身份、路径、长度、时间、属性与有序映射。

use super::crypto::hex_bytes;
use super::model::*;
use super::plan::PhysicalSnapshot;
use crate::stats::{ExtentRun, query_file_extents_known};
use crate::storage::platform::{
    Chain, ScanMeta, capabilities, dir_entries_checked, id, inspect_scan_meta, is_link,
    open_scan_entry, verify_inherited_acl, verify_no_extra_streams, volume_guid_of,
};
use crate::{CancelToken, Result};
use std::collections::{BTreeMap, HashSet};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::Arc;

const ATTR_REPARSE_POINT: u32 = 0x400;
const ATTR_SPARSE: u32 = 0x200;
/// 普通文件可参与克隆的属性白名单：只读、隐藏、系统、目录、归档、正常、离线、盘存。
const ALLOWED_ATTRS: u32 = 0x01 | 0x02 | 0x04 | 0x10 | 0x20 | 0x80 | 0x2000;

/// 一个已授权扫描根。
#[derive(Debug, Clone)]
pub struct ScanRoot {
    pub workspace_id: String,
    pub name: String,
    pub path: PathBuf,
    pub project: Option<String>,
    pub volume: String,
    pub cluster_bytes: u64,
    pub active: bool,
    pub managed_cache_paths: Vec<String>,
    /// 登记的工作空间目录身份；扫描会打开实际根句柄并与卷、身份核对，不一致不枚举。
    pub expected_id: crate::storage::platform::Id,
    pub expected_volume: String,
}

/// 扫描开始时实际核对过身份的根目录句柄；同一根的哈希阶段只通过它和相对路径读取。
#[derive(Debug)]
pub(super) struct RootHandle {
    root: ScanRoot,
    handle: File,
}

/// 扫描得到的文件记录（哈希阶段按需重新只读打开）。
#[derive(Debug, Clone)]
pub struct ScannedFile {
    pub workspace_id: String,
    pub path: PathBuf,
    pub relative_path: String,
    pub volume: String,
    pub cluster_bytes: u64,
    pub file_id: String,
    pub logical_bytes: u64,
    pub allocated_bytes: u64,
    pub nlinks: u32,
    pub attrs: u32,
    pub created: i64,
    pub last_write_time: i64,
    pub change_time: i64,
    pub is_sparse: bool,
    pub mappings: Vec<ExtentRun>,
    pub mapping_complete: bool,
    pub mapping_error: Option<String>,
    /// 扫描阶段已因属性、硬链接、大小、映射等原因排除的原因。
    pub scan_skip_reason: Option<String>,
    pub eligible_for_copy: bool,
    pub coverage: MappingCoverage,
    pub tail_bytes: u64,
    pub unknown_mapping_bytes: u64,
    /// 扫描时实际根目录的授权锚点；哈希重开时沿用该锚点，不按路径重新打开父目录链。
    pub root: Arc<RootHandle>,
}

/// 扫描累计输出。
#[derive(Debug, Default)]
pub struct ScanOutput {
    pub files: Vec<ScannedFile>,
    pub hardlinks: Vec<HardlinkAlias>,
    pub skipped: Vec<DedupSkip>,
    pub warnings: Vec<String>,
    pub volumes: Vec<DedupVolumeInfo>,
    pub roots: Vec<DedupRootInfo>,
    pub scanned_files: u64,
    pub skipped_files: u64,
    pub hardlink_alias_groups: u64,
    /// 扫描过程发起的卷能力查询次数。
    pub capability_queries: u64,
    /// 按卷本地缓存复用后实际执行系统查询的次数。
    pub capability_system_queries: u64,
}

/// 单卷能力查询去重：按内核 `VolumeSerialNumber` 缓存卷能力，同一轮扫描内同一卷只查询一次系统卷信息。
struct CapabilityCache {
    entries: Vec<(u64, crate::Capabilities)>,
    calls: u64,
    system_queries: u64,
}

impl CapabilityCache {
    fn new() -> Self {
        Self {
            entries: Vec::new(),
            calls: 0,
            system_queries: 0,
        }
    }
    fn seed(&mut self, serial: u64, caps: crate::Capabilities) {
        if !self.entries.iter().any(|(s, _)| *s == serial) {
            self.system_queries += 1;
            self.entries.push((serial, caps));
        }
    }
    fn get_by_serial(&mut self, serial: u64, file: &File) -> Result<&crate::Capabilities> {
        self.calls += 1;
        if let Some(pos) = self.entries.iter().position(|(s, _)| *s == serial) {
            return Ok(&self.entries[pos].1);
        }
        let caps = capabilities(file)?;
        self.system_queries += 1;
        self.entries.push((serial, caps));
        Ok(&self.entries.last().unwrap().1)
    }
}

/// 只处理受管范围内普通文件的只读扫描；不跟随重解析点，不扩展到同卷其它目录。
pub fn scan_roots(
    roots: &[ScanRoot],
    managed_root: Option<&Path>,
    budget: &mut super::resources::Budget,
    cancel: &CancelToken,
) -> Result<ScanOutput> {
    let mut out = ScanOutput::default();
    let mut seen_files: BTreeMap<String, Vec<PathBuf>> = BTreeMap::new();
    let mut file_index_by_id: BTreeMap<String, usize> = BTreeMap::new();
    let mut seen_dirs: HashSet<(u64, [u8; 16])> = HashSet::new();
    let mut managed_exclusions: Vec<PathBuf> = Vec::new();
    let mut managed_exclusion_ids: Vec<crate::storage::path_identity::PathIdentity> = Vec::new();
    let mut capability_cache = CapabilityCache::new();
    // 跨目录和文件复用 64 KiB 枚举与物理映射查询缓冲，避免每个条目重复堆分配。
    let mut dir_buf = vec![0u64; 8192];
    let mut ext_buf = vec![0u64; 8192];
    // 实际扫描根句柄保留到哈希阶段：按已授权的目录句柄和相对路径读取，防止扫描前替换根目录。
    let mut root_handles: Vec<Arc<RootHandle>> = Vec::new();
    if let Some(root) = managed_root {
        for name in [
            "records",
            "workspaces",
            "snapshots",
            "snapshot-records",
            // 旧版本留下的目录仍属于用户数据，禁止纳入离线整理。
            "baselines",
            "baseline-records",
            "locks",
            "leases",
            "stats",
        ] {
            let p = root.join(name);
            managed_exclusion_ids.push(crate::storage::path_identity::resolve_path_identity(&p));
            managed_exclusions.push(p);
        }
    }
    for root in roots {
        cancel.check()?;
        let chain = match Chain::open(&root.path) {
            Ok(c) => c,
            Err(e) => {
                out.skipped.push(DedupSkip {
                    path: Some(root.path.clone()),
                    reason: "unreadable-root".into(),
                    detail: Some(format!("{} [{}]", e.message, e.code)),
                });
                continue;
            }
        };
        let (dir_id, root_caps, is_dir) = match (
            id(chain.last()),
            capabilities(chain.last()),
            chain.last().metadata(),
        ) {
            (Ok(dir_id), Ok(caps), Ok(meta)) => (dir_id, caps, meta.is_dir()),
            _ => {
                out.skipped.push(DedupSkip {
                    path: Some(root.path.clone()),
                    reason: "unreadable-root".into(),
                    detail: Some("无法读取工作空间根目录身份或卷".into()),
                });
                continue;
            }
        };
        let volume = &root_caps.volume;
        if !is_dir
            || dir_id != root.expected_id
            || !volume.eq_ignore_ascii_case(&root.expected_volume)
        {
            out.skipped.push(DedupSkip {
                path: Some(root.path.clone()),
                reason: "identity-mismatch".into(),
                detail: Some("实际扫描根目录身份或卷与登记不一致，未枚举".into()),
            });
            out.roots.push(DedupRootInfo {
                workspace_id: root.workspace_id.clone(),
                name: root.name.clone(),
                path: root.path.clone(),
                project: root.project.clone(),
                volume: Some(root.volume.clone()),
                cluster_bytes: Some(root.cluster_bytes),
                active: false,
                eligible: false,
                excluded_files_due_to_skip: 0,
                scan_ok: false,
                skip_reason: Some("identity-mismatch".into()),
                warnings: vec!["工作空间目录身份或卷与登记不符，未枚举".into()],
            });
            continue;
        }
        capability_cache.seed(dir_id.0, root_caps);
        let root_handle = match chain.last().try_clone() {
            Ok(f) => Arc::new(RootHandle {
                root: root.clone(),
                handle: f,
            }),
            Err(e) => {
                out.skipped.push(DedupSkip {
                    path: Some(root.path.clone()),
                    reason: "unreadable-root".into(),
                    detail: Some(e.to_string()),
                });
                continue;
            }
        };
        root_handles.push(Arc::clone(&root_handle));
        if root.active {
            out.warnings.push(format!(
                "工作空间 {} 当前处于活跃状态，结果仅为扫描时估算，执行前必须重新规划",
                root.name
            ));
        }
        let mut excluded_any = false;
        let mut root_ok = true;
        let skipped_before_root = out.skipped.len();
        let root_identity = crate::storage::path_identity::resolve_path_identity(&root.path);
        // 仅保留位于当前扫描根内部（而非当前扫描根自身所在父目录）的管理区排除目录，
        // 避免对每个扫描条目重复调用 path_is_within 触发海量 Win32 路径解析。
        let active_exclusions: Vec<&PathBuf> = managed_exclusions
            .iter()
            .zip(&managed_exclusion_ids)
            .filter(|(_, excl)| {
                !identity_within(&root_identity, excl) && identity_within(excl, &root_identity)
            })
            .map(|(p, _)| p)
            .collect();
        let excluded_dir_ids: HashSet<(u64, [u8; 16])> = managed_exclusion_ids
            .iter()
            .filter(|excl| !identity_within(&root_identity, excl))
            .flat_map(|excl| excl.leaf_id.iter().chain(excl.resolved_id.iter()))
            .map(|id| (id.0, id.1))
            .collect();
        let normalized_cache_paths: Vec<String> = root
            .managed_cache_paths
            .iter()
            .map(|m| m.replace('/', "\\").trim_matches('\\').to_ascii_lowercase())
            .filter(|m| !m.is_empty())
            .collect();
        let mut stack: Vec<(PathBuf, String, File)> = Vec::new();
        match root_handle.handle.try_clone() {
            Ok(f) => stack.push((root.path.clone(), String::new(), f)),
            Err(e) => {
                root_ok = false;
                out.skipped.push(DedupSkip {
                    path: Some(root.path.clone()),
                    reason: "unreadable-root".into(),
                    detail: Some(e.to_string()),
                });
            }
        }
        while let Some((dir_path, rel, dir_file)) = stack.pop() {
            cancel.check()?;
            let entries = match dir_entries_checked(&dir_file, &mut dir_buf, cancel, |name| {
                // 在目录项进入列表前预留路径副本、分组、摘要和输出记录。
                budget.memory(
                    4096 + 16 * (dir_path.as_os_str().len() + name.len()) as u64,
                    &dir_path,
                )
            }) {
                Ok(v) => v,
                Err(e) if matches!(e.code, "CANCELLED" | "TIMEOUT" | "MEMORY_BUDGET_EXCEEDED") => {
                    return Err(e);
                }
                Err(e) => {
                    out.skipped.push(DedupSkip {
                        path: Some(dir_path.clone()),
                        reason: "unreadable-directory".into(),
                        detail: Some(format!("{} [{}]", e.message, e.code)),
                    });
                    root_ok = false;
                    continue;
                }
            };
            for (name, attrs) in entries {
                cancel.check()?;
                if attrs & ATTR_REPARSE_POINT != 0 {
                    out.skipped.push(DedupSkip {
                        path: Some(dir_path.join(&name)),
                        reason: "reparse-point".into(),
                        detail: Some("拒绝跟随重解析点或符号链接".into()),
                    });
                    continue;
                }

                let full = dir_path.join(&name);
                if !active_exclusions.is_empty()
                    && active_exclusions
                        .iter()
                        .any(|p| crate::storage::path_identity::path_is_within(&full, p))
                {
                    excluded_any = true;
                    continue;
                }
                let rel_path = if rel.is_empty() {
                    name.clone()
                } else {
                    format!("{rel}\\{name}")
                };
                if is_cache_excluded(&rel_path, &normalized_cache_paths) {
                    excluded_any = true;
                    continue;
                }
                let item = match open_scan_entry(&dir_file, &name) {
                    Ok(f) => f,
                    Err(e) => {
                        out.skipped.push(DedupSkip {
                            path: Some(full.clone()),
                            reason: if e.os_code == Some(2) || e.os_code == Some(3) {
                                "gone".into()
                            } else {
                                "unreadable-entry".into()
                            },
                            detail: Some(e.message.clone()),
                        });
                        root_ok = false;
                        continue;
                    }
                };
                let meta = match inspect_scan_meta(&item) {
                    Ok(m) => m,
                    Err(e) => {
                        out.skipped.push(DedupSkip {
                            path: Some(full.clone()),
                            reason: "unreadable-entry".into(),
                            detail: Some(e.message.clone()),
                        });
                        root_ok = false;
                        continue;
                    }
                };
                if meta.is_reparse_point() {
                    out.skipped.push(DedupSkip {
                        path: Some(full.clone()),
                        reason: "reparse-point".into(),
                        detail: Some("拒绝跟随重解析点或符号链接".into()),
                    });
                    continue;
                }
                if meta.dir {
                    if excluded_dir_ids.contains(&(meta.id.0, meta.id.1)) {
                        excluded_any = true;
                        continue;
                    }
                    if seen_dirs.insert((meta.id.0, meta.id.1)) {
                        stack.push((full, rel_path, item));
                    }
                    continue;
                }
                let count = out.files.len();
                process_file(
                    &full,
                    &item,
                    &meta,
                    &rel_path,
                    root,
                    &root_handle,
                    &mut out,
                    &mut seen_files,
                    &mut file_index_by_id,
                    &mut capability_cache,
                    &mut ext_buf,
                    cancel,
                )?;
                if let Some(file) = out.files.get(count) {
                    budget.memory(file.mappings.len() as u64 * 512, &full)?;
                }
            }
        }
        // 该根范围内被扫描排除的普通文件数（管理区和缓存目录已提前 continue，不进入 out.skipped）。
        let root_skipped_files = (out.skipped.len() - skipped_before_root) as u64;
        out.roots.push(DedupRootInfo {
            workspace_id: root.workspace_id.clone(),
            name: root.name.clone(),
            path: root.path.clone(),
            project: root.project.clone(),
            volume: Some(root.volume.clone()),
            cluster_bytes: Some(root.cluster_bytes),
            active: root.active,
            eligible: root_ok,
            excluded_files_due_to_skip: root_skipped_files,
            scan_ok: root_ok,
            skip_reason: if root_ok {
                None
            } else {
                Some("partial-scan".into())
            },
            warnings: if excluded_any {
                vec!["已排除受管管理区或受管缓存目录".into()]
            } else {
                vec![]
            },
        });
    }
    // 按文件身份统计硬链接别名：同卷同 FileId 只保留一个代表，多硬链接文件排除来源和目标。
    let mut hardlink_skipped: Vec<PathBuf> = Vec::new();
    for (file_id, paths) in &seen_files {
        if paths.len() > 1 {
            let mut sorted = paths.clone();
            sorted.sort();
            let mut canonical = sorted.remove(0);
            if let Some(&idx) = file_index_by_id.get(file_id) {
                canonical = out.files[idx].path.clone();
                if out.files[idx].eligible_for_copy {
                    out.files[idx].eligible_for_copy = false;
                    out.files[idx].scan_skip_reason = Some("hardlink-multiple-links".into());
                    out.skipped_files += 1;
                    hardlink_skipped.push(out.files[idx].path.clone());
                }
                out.files[idx].nlinks = out.files[idx].nlinks.max(paths.len() as u32);
            }
            sorted.retain(|p| p != &canonical);
            out.hardlinks.push(HardlinkAlias {
                file_id: file_id.clone(),
                canonical_path: canonical,
                aliases: sorted,
                nlinks: paths.len() as u32,
                excluded_reason: "hardlink-multiple-links".into(),
            });
            out.hardlink_alias_groups += 1;
        }
    }
    for path in hardlink_skipped {
        out.skipped.push(DedupSkip {
            path: Some(path),
            reason: "hardlink-multiple-links".into(),
            detail: Some("文件身份存在多个硬链接目录项，首版排除来源和目标".into()),
        });
    }
    out.volumes.sort_by(|a, b| a.volume.cmp(&b.volume));
    out.capability_queries = capability_cache.calls;
    out.capability_system_queries = capability_cache.system_queries;
    Ok(out)
}

fn identity_within(
    path: &crate::storage::path_identity::PathIdentity,
    root: &crate::storage::path_identity::PathIdentity,
) -> bool {
    use crate::storage::path_identity::key_starts_with;
    if key_starts_with(&path.lexical_key, &root.lexical_key)
        || key_starts_with(&path.canonical_key, &root.canonical_key)
    {
        return true;
    }
    if let (Some(rp), Some(rr)) = (path.resolved_key.as_deref(), root.resolved_key.as_deref())
        && key_starts_with(rp, rr)
    {
        return true;
    }
    if let Some(rr) = root.resolved_key.as_deref()
        && key_starts_with(&path.canonical_key, rr)
    {
        return true;
    }
    if let Some(rp) = path.resolved_key.as_deref()
        && key_starts_with(rp, &root.canonical_key)
    {
        return true;
    }
    if let Some(ref rid) = root.resolved_id
        && (path.leaf_id.as_ref() == Some(rid) || path.resolved_id.as_ref() == Some(rid))
    {
        return true;
    }
    false
}

fn is_cache_excluded(rel: &str, normalized_cache_paths: &[String]) -> bool {
    if normalized_cache_paths.is_empty() {
        return false;
    }
    let lower = rel.replace('/', "\\").to_ascii_lowercase();
    normalized_cache_paths.iter().any(|m| {
        lower == *m
            || (lower.len() > m.len()
                && lower.starts_with(m.as_str())
                && lower.as_bytes()[m.len()] == b'\\')
    })
}

#[allow(clippy::too_many_arguments)]
fn process_file(
    full: &Path,
    item: &File,
    meta: &ScanMeta,
    rel_path: &str,
    root: &ScanRoot,
    root_handle: &Arc<RootHandle>,
    out: &mut ScanOutput,
    seen_files: &mut BTreeMap<String, Vec<PathBuf>>,
    file_index_by_id: &mut BTreeMap<String, usize>,
    capability_cache: &mut CapabilityCache,
    ext_buf: &mut [u64],
    cancel: &CancelToken,
) -> Result<()> {
    cancel.check()?;
    let caps = match capability_cache.get_by_serial(meta.id.0, item) {
        Ok(c) => c,
        Err(e) => {
            out.scanned_files += 1;
            out.skipped_files += 1;
            out.skipped.push(DedupSkip {
                path: Some(full.to_path_buf()),
                reason: "unknown-volume".into(),
                detail: Some(e.message.clone()),
            });
            return Ok(());
        }
    };
    if !out
        .volumes
        .iter()
        .any(|v| v.volume.eq_ignore_ascii_case(&caps.volume))
    {
        out.volumes.push(DedupVolumeInfo {
            volume: caps.volume.clone(),
            file_system: caps.file_system.clone(),
            cluster_bytes: caps.cluster_bytes,
            block_refcounting: caps.block_refcounting,
            free_bytes: caps.free_bytes,
            cluster_state: caps.clone(),
        });
    }
    if meta.nlinks == 0 {
        out.scanned_files += 1;
        out.skipped_files += 1;
        out.skipped.push(DedupSkip {
            path: Some(full.to_path_buf()),
            reason: "unsupported-file".into(),
            detail: Some("文件链接数异常".into()),
        });
        return Ok(());
    }
    if meta.attrs & !(ALLOWED_ATTRS | ATTR_SPARSE) != 0 {
        out.scanned_files += 1;
        out.skipped_files += 1;
        out.skipped.push(DedupSkip {
            path: Some(full.to_path_buf()),
            reason: "unsupported-file".into(),
            detail: Some(format!(
                "不支持的属性 0x{:x}，包括压缩、加密或完整性设置",
                meta.attrs
            )),
        });
        return Ok(());
    }
    let fid = format!("{:016x}:{}", meta.id.0, hex_bytes(&meta.id.1));
    // 同一文件身份的多个目录项只算一个文件，别名单独登记，不重复计入可参与文件。
    if let Some(paths) = seen_files.get_mut(&fid) {
        paths.push(full.to_path_buf());
        return Ok(());
    }
    seen_files.insert(fid.clone(), vec![full.to_path_buf()]);
    out.scanned_files += 1;
    let mut skip: Option<String> = None;
    let mut reason_detail: Option<String> = None;
    let is_sparse = meta.attrs & ATTR_SPARSE != 0;
    if caps.file_system != "ReFS" || !caps.block_refcounting {
        skip = Some("unsupported-volume".into());
        reason_detail = Some(format!("卷 {} 不支持 ReFS 块克隆", caps.volume));
    } else if meta.nlinks != 1 {
        skip = Some("hardlink-multiple-links".into());
        reason_detail = Some(format!("存在 {} 个硬链接", meta.nlinks));
    } else if is_sparse {
        skip = Some("sparse-file".into());
        reason_detail = Some("稀疏文件不改属性，跳过".into());
    } else if meta.attrs & !ALLOWED_ATTRS != 0 {
        skip = Some("unsupported-attributes".into());
        reason_detail = Some(format!(
            "不支持的属性 0x{:x}（压缩、加密、完整性等）",
            meta.attrs
        ));
    } else if let Err(e) = verify_inherited_acl(item) {
        skip = Some("unsupported-acl".into());
        reason_detail = Some(e.message.clone());
    } else if let Err(e) = verify_no_extra_streams(item, false) {
        skip = Some("extra-data-stream".into());
        reason_detail = Some(e.message.clone());
    } else if meta.len < caps.cluster_bytes {
        skip = Some("below-one-cluster".into());
        reason_detail = Some(format!(
            "文件小于一个簇（{} 字节 < {} 字节）",
            meta.len, caps.cluster_bytes
        ));
    }
    let mut mappings: Vec<ExtentRun> = Vec::new();
    let mut mapping_complete = true;
    let mut mapping_error = None;
    let mut allocated_bytes = 0u64;
    if skip.is_none() && meta.len > 0 {
        match query_file_extents_known(
            item,
            meta.len,
            meta.allocated,
            false,
            caps.cluster_bytes,
            ext_buf,
        ) {
            Ok(ext) => {
                mappings = ext.mappings;
                mapping_complete = ext.mapping_complete;
                allocated_bytes = ext.allocated_bytes;
            }
            Err(e) => {
                mapping_complete = false;
                mapping_error = Some(e.message.clone());
            }
        }
    }
    if skip.is_none() && mapping_error.is_some() {
        skip = Some("unknown-mapping".into());
        reason_detail = mapping_error.clone();
    }
    let tail_bytes = if caps.cluster_bytes == 0 {
        0
    } else {
        meta.len % caps.cluster_bytes
    };
    let aligned = if caps.cluster_bytes == 0 {
        0
    } else {
        meta.len.checked_div(caps.cluster_bytes).unwrap_or(0)
    };
    let mut coverage = MappingCoverage {
        tail_bytes,
        ..Default::default()
    };
    let mut unknown_mapping_bytes = 0u64;
    if skip.is_none() || skip.as_deref() == Some("unknown-mapping") {
        if sorted_mappings_cover(&mappings, aligned)
            || (tail_bytes > 0 && sorted_mappings_cover(&mappings, aligned.saturating_add(1)))
        {
            let mapped_clusters: u64 = mappings
                .iter()
                .filter(|r| r.lcn >= 0 && r.vcn_start < aligned)
                .map(|r| r.clusters.min(aligned.saturating_sub(r.vcn_start)))
                .fold(0u64, u64::saturating_add);
            coverage.mapped_bytes = mapped_clusters.saturating_mul(caps.cluster_bytes);
            let unmapped = aligned.saturating_sub(mapped_clusters);
            let bytes = unmapped.saturating_mul(caps.cluster_bytes);
            if skip.is_none() && unmapped > 0 && !is_sparse {
                // 普通文件在完整映射中仍出现未映射簇：不视为已确认共享，作为未知映射跳过。
                skip = Some("unknown-mapping".into());
                reason_detail = Some("存在未映射簇".into());
                coverage.unknown_bytes = bytes;
                unknown_mapping_bytes = bytes;
            } else if is_sparse {
                coverage.sparse_hole_bytes = bytes;
            } else {
                coverage.unknown_bytes = bytes;
                unknown_mapping_bytes = bytes;
            }
        } else {
            coverage.unknown_bytes = aligned.saturating_mul(caps.cluster_bytes);
            unknown_mapping_bytes = coverage.unknown_bytes;
            if skip.is_none() {
                skip = Some("unknown-mapping".into());
                reason_detail = Some("物理映射不完整".into());
            }
        }
    }
    let eligible = skip.is_none();
    if !eligible {
        out.skipped_files += 1;
        out.skipped.push(DedupSkip {
            path: Some(full.to_path_buf()),
            reason: skip.clone().unwrap_or_else(|| "skipped".into()),
            detail: reason_detail,
        });
    }
    let idx = out.files.len();
    file_index_by_id.insert(fid.clone(), idx);
    out.files.push(ScannedFile {
        workspace_id: root.workspace_id.clone(),
        root: Arc::clone(root_handle),
        path: full.to_path_buf(),
        relative_path: rel_path.to_owned(),
        volume: caps.volume.clone(),
        cluster_bytes: caps.cluster_bytes,
        file_id: fid,
        logical_bytes: meta.len,
        allocated_bytes,
        nlinks: meta.nlinks,
        attrs: meta.attrs,
        created: meta.created,
        last_write_time: meta.mtime,
        change_time: meta.change,
        is_sparse,
        mappings,
        mapping_complete,
        mapping_error,
        scan_skip_reason: skip,
        eligible_for_copy: eligible,
        coverage,
        tail_bytes,
        unknown_mapping_bytes,
    });
    let _ = root;
    Ok(())
}

fn sorted_mappings_cover(mappings: &[ExtentRun], clusters: u64) -> bool {
    if clusters == 0 {
        return true;
    }
    if mappings.is_empty() {
        return false;
    }
    let mut cursor = 0u64;
    for m in mappings {
        if m.clusters == 0 || m.vcn_start != cursor {
            return false;
        }
        cursor = cursor.saturating_add(m.clusters);
    }
    cursor == clusters
}

/// 将扫描文件转换为只读物理快照。
pub fn to_physical(file: &ScannedFile) -> PhysicalSnapshot {
    PhysicalSnapshot {
        volume: file.volume.clone(),
        cluster_bytes: file.cluster_bytes,
        file_id: file.file_id.clone(),
        logical_bytes: file.logical_bytes,
        nlinks: file.nlinks,
        is_sparse: file.is_sparse,
        mappings: file.mappings.clone(),
        mapping_complete: file.mapping_complete && file.mapping_error.is_none(),
    }
}

/// 从实际扫描根目录句柄按相对路径逐级打开（不跟随重解析点、不经由盘符或可替换的绝对路径）。
fn open_under_root(
    root: &File,
    relative: &str,
) -> Result<std::result::Result<File, Option<&'static str>>> {
    let mut current = root.try_clone()?;
    let parts: Vec<&str> = relative.split('\\').filter(|p| !p.is_empty()).collect();
    if parts.is_empty() {
        return Ok(Err(None));
    }
    for (pos, part) in parts.iter().enumerate() {
        let last = pos + 1 == parts.len();
        let next = match open_scan_entry(&current, part) {
            Ok(f) => f,
            Err(e) if e.os_code == Some(2) || e.os_code == Some(3) => return Ok(Err(None)),
            Err(e) if e.os_code == Some(5) || e.os_code == Some(32) || e.os_code == Some(33) => {
                return Ok(Err(Some("unreadable")));
            }
            Err(e) if last => return Err(e),
            Err(e) if e.os_code.is_some() => return Ok(Err(Some("changed"))),
            Err(e) => return Err(e),
        };
        if is_link(&next)? {
            return Ok(Err(None));
        }
        current = next;
    }
    Ok(Ok(current))
}

/// 重新只读打开并核对元数据未变化，返回句柄。供哈希阶段复用。
/// 必须在扫描时核对过的同一授权根目录句柄下按相对路径打开；根目录被替换或句柄失效时不读取。
pub fn reopen_unchanged(file: &ScannedFile) -> Result<Option<File>> {
    let root = &file.root;
    let Ok(actual_id) = id(&root.handle) else {
        return Ok(None);
    };
    if actual_id != root.root.expected_id {
        return Ok(None);
    }
    let f = match open_under_root(&root.handle, &file.relative_path)? {
        Ok(f) => f,
        Err(_) => return Ok(None),
    };
    if !matches_scanned(file, &f)? {
        return Ok(None);
    }
    Ok(Some(f))
}

/// 校验重新打开的句柄在读取前后仍与扫描记录一致；返回 Ok(true) 表示一致。
pub fn still_matches(file: &ScannedFile, f: &File) -> Result<bool> {
    matches_scanned(file, f)
}

fn matches_scanned(file: &ScannedFile, f: &File) -> Result<bool> {
    let meta = inspect_scan_meta(f)?;
    if meta.is_reparse_point()
        || meta.dir
        || meta.nlinks == 0
        || meta.attrs & !(ALLOWED_ATTRS | ATTR_SPARSE) != 0
    {
        return Ok(false);
    }
    let same_id = format!("{:016x}:{}", meta.id.0, hex_bytes(&meta.id.1)) == file.file_id;
    if !same_id
        || meta.created != file.created
        || meta.len != file.logical_bytes
        || meta.attrs != file.attrs
        || meta.mtime != file.last_write_time
        || meta.change != file.change_time
        || meta.nlinks != file.nlinks
    {
        return Ok(false);
    }
    if meta.id.0 != file.root.root.expected_id.0
        && !volume_guid_of(f)?.eq_ignore_ascii_case(&file.volume)
    {
        return Ok(false);
    }
    Ok(true)
}
