//! 进程内批量克隆/复制执行器。
//!
//! 避免为大量文件重复启动子进程或重复探测卷能力：
//! 一次校验 `src_root` / `dst_root` 祖先链与 ReFS 块克隆能力后，
//! 对文件级条目使用共享线程池并发执行 COW/小文件复制，对目录级条目复用安全暂存发布流程。

use super::{
    CancelToken, CloneMode, Counts, Engine, HardlinkPolicy, Probe,
    execute::{aligned_sparse_ranges, tail_sparse_ranges},
    platform::*,
};
use crate::{Error, Result, unsafe_path};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    fs::File,
    io::{Read, Seek, SeekFrom, Write},
    path::{Component, Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
    time::Instant,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum BatchEntryKind {
    File,
    Directory,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BatchEntry {
    pub src_rel: PathBuf,
    pub dst_rel: PathBuf,
    pub kind: BatchEntryKind,
}

#[derive(Debug, Clone)]
pub struct BatchOptions {
    pub mode: CloneMode,
    pub hardlink_policy: HardlinkPolicy,
    pub allow_internal_junctions: bool,
    pub min_clone_bytes: Option<u64>,
    pub collect_readonly_paths: bool,
    pub cancel: CancelToken,
}

impl Default for BatchOptions {
    fn default() -> Self {
        Self {
            mode: CloneMode::Clone,
            hardlink_policy: HardlinkPolicy::PreserveInternal,
            allow_internal_junctions: false,
            min_clone_bytes: None,
            collect_readonly_paths: false,
            cancel: CancelToken::default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SkipDetail {
    pub path: PathBuf,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BatchPlan {
    pub probe: Probe,
    pub entries: usize,
    pub planned: Counts,
    pub scan_ms: u128,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped: Vec<SkipDetail>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BatchReport {
    pub probe: Probe,
    pub actual: Counts,
    pub scan_ms: u128,
    pub transfer_ms: u128,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub original_readonly_paths: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped: Vec<SkipDetail>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

fn validate_rel_segments(rel: &Path) -> Result<Vec<String>> {
    let mut segs = Vec::new();
    for comp in rel.components() {
        match comp {
            Component::Normal(s) => {
                let text = s
                    .to_str()
                    .ok_or_else(|| unsafe_path("相对路径编码无效").at(rel))?;
                name(text).map_err(|e| e.at(rel))?;
                segs.push(text.to_owned());
            }
            Component::CurDir => {}
            _ => {
                return Err(unsafe_path("批量条目仅允许安全相对路径").at(rel));
            }
        }
    }
    if segs.is_empty() {
        return Err(unsafe_path("批量条目相对路径不能为空").at(rel));
    }
    Ok(segs)
}

fn open_rel_file(root: &File, segs: &[String], read: bool) -> Result<File> {
    let mut cur: Option<File> = None;
    for (idx, seg) in segs.iter().enumerate() {
        let is_last = idx + 1 == segs.len();
        let parent = cur.as_ref().unwrap_or(root);
        let next = child(parent, seg, None, is_last && read)?;
        reject_link(&next)?;
        cur = Some(next);
    }
    cur.ok_or_else(|| unsafe_path("空相对路径"))
}

/// 单个已生成/已发布文件的内容与身份证明（供 External Apply 持久化所有权日志使用）。
#[derive(Debug, Clone)]
pub(crate) struct PublishedFileProof {
    pub id: Id,
    pub size: u64,
    pub mtime: i64,
    pub creation_time: i64,
    pub change_time: Option<i64>,
    pub sha256: String,
}

/// `(rel_dir, staging_name, target_rel, staging_id, creation_time)`
pub(crate) type OnStagingCreatedCallback<'a> =
    &'a (dyn Fn(&str, &str, &str, &Id, i64) -> Result<()> + Sync);
/// `(target_rel, rel_dir, staging_name, proof)`
pub(crate) type OnBeforePublishCallback<'a> =
    &'a (dyn Fn(&str, &str, &str, &PublishedFileProof) -> Result<()> + Sync);
/// `(target_rel, proof)`
pub(crate) type OnPublishedCallback<'a> =
    &'a (dyn Fn(&str, &PublishedFileProof) -> Result<()> + Sync);

#[derive(Default)]
pub(crate) struct BatchExecutionContext<'a> {
    pub original_readonly: Option<&'a std::collections::BTreeSet<String>>,
    pub staging_prefix: Option<&'a str>,
    pub pinned_dirs: Option<&'a std::collections::HashMap<String, Id>>,
    pub on_staging_created: Option<OnStagingCreatedCallback<'a>>,
    pub on_before_publish: Option<OnBeforePublishCallback<'a>>,
    pub on_published: Option<OnPublishedCallback<'a>>,
}

fn ensure_rel_parent_dir(
    root: &File,
    segs: &[String],
    pinned_dirs: Option<&std::collections::HashMap<String, Id>>,
) -> Result<Option<File>> {
    if segs.len() <= 1 {
        return Ok(None);
    }
    let mut cur: Option<File> = None;
    let mut rel_acc = String::new();
    for seg in &segs[..segs.len() - 1] {
        if !rel_acc.is_empty() {
            rel_acc.push('/');
        }
        rel_acc.push_str(&seg.to_ascii_lowercase());
        let parent = cur.as_ref().unwrap_or(root);
        let next = match child(parent, seg, Some(true), false) {
            Ok(d) => {
                if let Some(pinned) = pinned_dirs
                    && pinned.contains_key(&rel_acc)
                {
                    return Err(unsafe_path("目标父目录在传输前被删除或替换").at(&rel_acc));
                }
                d
            }
            Err(e) if e.code == "TARGET_EXISTS" => {
                let existing = child(parent, seg, None, false)?;
                reject_link(&existing)?;
                if !existing.metadata()?.is_dir() {
                    return Err(unsafe_path("目标父路径被普通文件占用").at(seg));
                }
                if let Some(pinned) = pinned_dirs
                    && let Some(expected_id) = pinned.get(&rel_acc)
                    && id(&existing)? != *expected_id
                {
                    return Err(
                        unsafe_path("目标父目录身份在传输期间发生变化，拒绝继续写入").at(&rel_acc),
                    );
                }
                existing
            }
            Err(e) => return Err(e.at(seg)),
        };
        cur = Some(next);
    }
    Ok(cur)
}

fn probe_batch_roots(
    src_root: &Path,
    dst_root: &Path,
    planning: bool,
) -> Result<(Chain, Chain, Probe)> {
    let src_local = local(src_root)?;
    let dst_local = local(dst_root)?;
    let src_chain = Chain::open(&src_local).map_err(|e| e.at(&src_local))?;
    let mut existing = dst_local.as_path();
    let dst_chain = loop {
        match Chain::open(existing) {
            Ok(pin) => break pin,
            Err(e) if planning && matches!(e.os_code, Some(2 | 3)) => {
                existing = existing.parent().ok_or(e)?;
            }
            Err(e) => return Err(e.at(existing)),
        }
    };
    if !src_chain.last().metadata()?.is_dir() {
        return Err(unsafe_path("批量源根路径不是目录").at(&src_local));
    }
    if !dst_chain.last().metadata()?.is_dir() {
        return Err(unsafe_path("批量目标根路径不是目录").at(&dst_local));
    }
    let src_id = src_chain.ids.last().unwrap();
    let dst_id = dst_chain.ids.last().unwrap();
    if dst_chain.ids.contains(src_id) || (existing == dst_local && src_chain.ids.contains(dst_id)) {
        return Err(unsafe_path("批量源目录与目标目录存在嵌套或相同身份").at(&dst_local));
    }
    let a = capabilities(src_chain.last())?;
    let b = capabilities(dst_chain.last())?;
    let same_volume = a.volume.eq_ignore_ascii_case(&b.volume);
    let clone_unavailable = if !same_volume {
        Some(Error::new("VOLUME_MISMATCH", "probe", "源与目标跨卷"))
    } else if !a.can_clone() {
        Some(Error::new(
            "CLONE_UNSUPPORTED",
            "probe",
            "源卷不支持 ReFS 块克隆",
        ))
    } else {
        None
    };
    let probe = Probe {
        source: a,
        destination: b,
        same_volume,
        source_type: "directory",
        clone_verified: None,
        clone_unavailable,
    };
    Ok((src_chain, dst_chain, probe))
}

fn open_rel_for_hardlink(root: &File, segs: &[String]) -> Result<File> {
    let mut cur: Option<File> = None;
    for (idx, seg) in segs.iter().enumerate() {
        let is_last = idx + 1 == segs.len();
        let parent = cur.as_ref().unwrap_or(root);
        let next = if is_last {
            open_for_attributes(parent, seg)?
        } else {
            child(parent, seg, None, false)?
        };
        reject_link(&next)?;
        cur = Some(next);
    }
    cur.ok_or_else(|| unsafe_path("空相对路径"))
}

struct PlannedFile {
    src_segs: Vec<String>,
    dst_segs: Vec<String>,
    dst_rel: PathBuf,
    meta: super::Meta,
    aligned: u64,
    clear_readonly: bool,
    hardlink_primary: Option<usize>,
}

/// 校验批量文件条目集合内的多硬链接闭合性，并在 `PreserveInternal` 下标记主从成员。
fn validate_batch_file_hardlinks(files: &mut [PlannedFile], policy: HardlinkPolicy) -> Result<()> {
    use std::collections::HashMap;
    if policy == HardlinkPolicy::Reject {
        return Ok(());
    }
    let mut groups: HashMap<Id, Vec<usize>> = HashMap::new();
    for (idx, pf) in files.iter().enumerate() {
        if pf.meta.nlinks == 0 {
            return Err(Error::new("UNSUPPORTED_FILE", "scan", "文件硬链接数异常").at(&pf.dst_rel));
        }
        if pf.meta.nlinks == 1 {
            continue;
        }
        let entry = groups.entry(pf.meta.id.clone()).or_default();
        if let Some(&first_idx) = entry.first()
            && files[first_idx].meta != pf.meta
        {
            return Err(super::changed(&pf.dst_rel).stage("scan"));
        }
        entry.push(idx);
    }
    for indices in groups.into_values() {
        let first_idx = indices[0];
        let expected = files[first_idx].meta.nlinks as usize;
        let seen = indices.len();
        if seen < expected {
            return Err(Error::new(
                "UNSUPPORTED_FILE",
                "scan",
                format!(
                    "批量文件条目包含未闭合的多硬链接文件（批内 {seen} 处，实际共 {expected} 个硬链接）"
                ),
            )
            .at(&files[first_idx].dst_rel));
        }
        if seen > expected {
            return Err(super::changed(&files[first_idx].dst_rel).stage("scan"));
        }
        if policy == HardlinkPolicy::PreserveInternal {
            for &member_idx in &indices[1..] {
                files[member_idx].hardlink_primary = Some(first_idx);
            }
        }
    }
    Ok(())
}

fn copy_file_range(
    src: &File,
    dst: &File,
    start: u64,
    len: u64,
    buf: &mut Vec<u8>,
    cancel: &CancelToken,
) -> Result<u64> {
    let mut s = src;
    let mut d = dst;
    s.seek(SeekFrom::Start(start))?;
    d.seek(SeekFrom::Start(start))?;
    let mut copied = 0u64;
    while copied < len {
        cancel.check()?;
        let n = (len - copied).min(1 << 20) as usize;
        if buf.len() < n {
            buf.resize(n, 0);
        }
        s.read_exact(&mut buf[..n])?;
        let mut off = 0;
        while off < n {
            let w = d.write(&buf[off..n])?;
            if w == 0 {
                return Err(Error::new("IO_ERROR", "transfer", "写入未前进"));
            }
            off += w;
            copied += w as u64;
        }
    }
    Ok(copied)
}

/// 在本次批量操作内缓存已通过安全父链校验（`reject_link` + `is_dir`）的源父目录句柄，
/// 避免对含数千文件的目录（如 `target/debug/deps`）重复打开和关闭上万次祖先目录句柄。
fn resolve_src_parent_cached<'a>(
    src_root: &'a File,
    segs: &[String],
    cache: &'a mut HashMap<String, Arc<File>>,
) -> Result<&'a File> {
    if segs.len() <= 1 {
        return Ok(src_root);
    }
    let parent_segs = &segs[..segs.len() - 1];
    let full_key = parent_segs.join("/").to_ascii_lowercase();
    if !cache.contains_key(&full_key) {
        let mut acc = String::new();
        let mut prev_key: Option<String> = None;
        for seg in parent_segs {
            if !acc.is_empty() {
                acc.push('/');
            }
            acc.push_str(&seg.to_ascii_lowercase());
            if !cache.contains_key(&acc) {
                let parent_ref: &File = match prev_key.as_deref() {
                    Some(k) => cache.get(k).unwrap().as_ref(),
                    None => src_root,
                };
                let next = child(parent_ref, seg, None, false)?;
                reject_link(&next)?;
                cache.insert(acc.clone(), Arc::new(next));
            }
            prev_key = Some(acc.clone());
        }
    }
    Ok(cache.get(&full_key).unwrap().as_ref())
}

fn open_rel_file_cached(
    src_root: &File,
    segs: &[String],
    read: bool,
    cache: &mut HashMap<String, Arc<File>>,
) -> Result<File> {
    let parent = resolve_src_parent_cached(src_root, segs, cache)?;
    let leaf_name = segs.last().ok_or_else(|| unsafe_path("空相对路径"))?;
    let f = child(parent, leaf_name, None, read)?;
    reject_link(&f)?;
    Ok(f)
}

/// 在本次批量操作内缓存已创建并验证身份（`reject_link` + `is_dir` + `pinned_dirs`）的目标父目录句柄。
fn ensure_dst_parent_cached(
    dst_root: &File,
    segs: &[String],
    pinned_dirs: Option<&HashMap<String, Id>>,
    cache: &mut HashMap<String, Arc<File>>,
) -> Result<()> {
    if segs.len() <= 1 {
        return Ok(());
    }
    let parent_segs = &segs[..segs.len() - 1];
    let mut acc = String::new();
    let mut prev_key: Option<String> = None;
    for seg in parent_segs {
        if !acc.is_empty() {
            acc.push('/');
        }
        acc.push_str(&seg.to_ascii_lowercase());
        if !cache.contains_key(&acc) {
            let parent_ref: &File = match prev_key.as_deref() {
                Some(k) => cache.get(k).unwrap().as_ref(),
                None => dst_root,
            };
            let next = match child(parent_ref, seg, Some(true), false) {
                Ok(d) => {
                    let created_id = id(&d)?;
                    if let Some(pinned) = pinned_dirs
                        && pinned.contains_key(&acc)
                    {
                        return Err(unsafe_path("目标父目录在传输前被删除或替换").at(&acc));
                    }
                    // 释放带 DELETE/WRITE 权限的创建句柄，改以只读句柄缓存，避免与后续同目录句柄共享冲突。
                    drop(d);
                    let reopened = child(parent_ref, seg, None, false)?;
                    reject_link(&reopened)?;
                    if id(&reopened)? != created_id {
                        return Err(unsafe_path("新建目标父目录身份发生变化").at(&acc));
                    }
                    reopened
                }
                Err(e) if e.code == "TARGET_EXISTS" => {
                    let existing = child(parent_ref, seg, None, false)?;
                    reject_link(&existing)?;
                    if !existing.metadata()?.is_dir() {
                        return Err(unsafe_path("目标父路径被普通文件占用").at(seg));
                    }
                    if let Some(pinned) = pinned_dirs
                        && let Some(expected_id) = pinned.get(&acc)
                        && id(&existing)? != *expected_id
                    {
                        return Err(
                            unsafe_path("目标父目录身份在传输期间发生变化，拒绝继续写入").at(&acc),
                        );
                    }
                    existing
                }
                Err(e) => return Err(e.at(seg)),
            };
            cache.insert(acc.clone(), Arc::new(next));
        }
        prev_key = Some(acc.clone());
    }
    Ok(())
}

fn parent_key_of(segs: &[String]) -> Option<String> {
    if segs.len() <= 1 {
        None
    } else {
        Some(segs[..segs.len() - 1].join("/").to_ascii_lowercase())
    }
}

#[allow(clippy::too_many_arguments)]
fn transfer_single_planned_file(
    src_root: &File,
    dst_root: &File,
    src_dir_cache: &HashMap<String, Arc<File>>,
    dst_dir_cache: &HashMap<String, Arc<File>>,
    pf: &PlannedFile,
    cluster: u64,
    allow_hl: bool,
    buf: &mut Vec<u8>,
    cancel: &CancelToken,
    ctx: &BatchExecutionContext<'_>,
    tmp_seq: usize,
) -> Result<(u64, u64)> {
    cancel.check()?;
    let src_parent = parent_key_of(&pf.src_segs)
        .and_then(|k| src_dir_cache.get(&k))
        .map(|f| f.as_ref())
        .unwrap_or(src_root);
    let src_leaf = pf.src_segs.last().unwrap();
    let source = child(src_parent, src_leaf, None, true)
        .and_then(|f| {
            reject_link(&f)?;
            Ok(f)
        })
        .map_err(|e| e.stage("transfer").at(&pf.dst_rel))?;
    if inspect_with_hardlinks(&source, allow_hl)? != pf.meta {
        return Err(super::changed(&pf.dst_rel).stage("transfer"));
    }

    let parent_owned;
    let parent_dir =
        if let Some(cached) = parent_key_of(&pf.dst_segs).and_then(|k| dst_dir_cache.get(&k)) {
            cached.as_ref()
        } else {
            parent_owned = ensure_rel_parent_dir(dst_root, &pf.dst_segs, ctx.pinned_dirs)
                .map_err(|e| e.stage("transfer").at(&pf.dst_rel))?;
            parent_owned.as_ref().unwrap_or(dst_root)
        };
    let leaf_name = pf.dst_segs.last().unwrap();
    absent(parent_dir, leaf_name).map_err(|e| e.stage("transfer").at(&pf.dst_rel))?;

    let tmp_name = if let Some(prefix) = ctx.staging_prefix {
        format!("{prefix}{tmp_seq}")
    } else {
        format!(".yugfs-b-{}", crate::operation_id())
    };
    let rel_dir = if pf.dst_segs.len() <= 1 {
        String::new()
    } else {
        pf.dst_segs[..pf.dst_segs.len() - 1].join("/")
    };
    let norm_rel = pf.dst_segs.join("/");
    let dest = child(parent_dir, &tmp_name, Some(false), false)
        .map_err(|e| e.stage("transfer").at(&pf.dst_rel))?;

    let res = (|| -> Result<(u64, u64)> {
        if let Some(cb) = ctx.on_staging_created {
            let staging_id = id(&dest)?;
            let staging_basic = basic(&dest)?;
            cb(
                &rel_dir,
                &tmp_name,
                &norm_rel,
                &staging_id,
                staging_basic.CreationTime,
            )?;
        }

        let mut actual_cloned = 0u64;
        let mut actual_written = 0u64;
        if pf.meta.is_sparse() {
            sparse(&dest, true)?;
            dest.set_len(pf.meta.len)?;
            if pf.meta.len > 0 {
                let ranges = query_allocated_ranges(&source, pf.meta.len)?;
                if pf.aligned > 0 {
                    for (off, rlen) in aligned_sparse_ranges(&ranges, pf.aligned, cluster) {
                        let mut pos = off;
                        let end = off + rlen;
                        while pos < end {
                            cancel.check()?;
                            let n = (end - pos).min(1 << 30);
                            duplicate(&source, &dest, pos, n)?;
                            actual_cloned += n;
                            pos += n;
                        }
                    }
                    if pf.meta.len > pf.aligned {
                        for (off, rlen) in tail_sparse_ranges(&ranges, pf.aligned, pf.meta.len) {
                            actual_written +=
                                copy_file_range(&source, &dest, off, rlen, buf, cancel)?;
                        }
                    }
                } else {
                    for (off, rlen) in ranges {
                        let rlen = off
                            .saturating_add(rlen)
                            .min(pf.meta.len)
                            .saturating_sub(off);
                        if rlen > 0 {
                            actual_written +=
                                copy_file_range(&source, &dest, off, rlen, buf, cancel)?;
                        }
                    }
                }
            }
        } else if pf.aligned > 0 {
            sparse(&dest, true)?;
            dest.set_len(pf.meta.len)?;
            let mut pos = 0u64;
            while pos < pf.aligned {
                cancel.check()?;
                let n = (pf.aligned - pos).min(1 << 30);
                duplicate(&source, &dest, pos, n)?;
                actual_cloned += n;
                pos += n;
            }
            if pf.meta.len > pf.aligned {
                actual_written += copy_file_range(
                    &source,
                    &dest,
                    pf.aligned,
                    pf.meta.len - pf.aligned,
                    buf,
                    cancel,
                )?;
            }
            sparse(&dest, false)?;
        } else if pf.meta.len > 0 {
            // 小文件或 Copy 模式：直接读写，跳过无意义的 FSCTL_SET_SPARSE 与块克隆 IOCTL。
            actual_written += copy_file_range(&source, &dest, 0, pf.meta.len, buf, cancel)?;
        }

        if inspect_with_hardlinks(&source, allow_hl)? != pf.meta {
            return Err(super::changed(&pf.dst_rel));
        }
        let need_proof = ctx.on_before_publish.is_some() || ctx.on_published.is_some();
        let digest = if need_proof {
            Some(sha256_file_handle(&dest)?)
        } else {
            None
        };
        let mut target = pf.meta.clone();
        if pf.clear_readonly {
            target.attrs &= !1;
            if target.attrs == 0 {
                target.attrs = 0x80;
            }
        }
        finish(&dest, &target)?;
        let mut proof_opt = if let Some(sha256) = digest {
            let dest_id = id(&dest)?;
            let dest_basic = basic(&dest)?;
            let proof = PublishedFileProof {
                id: dest_id,
                size: pf.meta.len,
                mtime: dest_basic.LastWriteTime,
                creation_time: dest_basic.CreationTime,
                change_time: None,
                sha256,
            };
            if let Some(cb) = ctx.on_before_publish {
                cb(&norm_rel, &rel_dir, &tmp_name, &proof)?;
            }
            Some(proof)
        } else {
            None
        };
        crate::maybe_fail("batch.before_file_publish", Some(&pf.dst_rel))?;
        publish(&dest, parent_dir, leaf_name)?;
        if let (Some(cb), Some(proof)) = (ctx.on_published, proof_opt.as_mut()) {
            let post_basic = basic(&dest)?;
            proof.change_time = Some(post_basic.ChangeTime);
            cb(&norm_rel, proof)?;
        }
        crate::maybe_fail("batch.after_file_publish", Some(&pf.dst_rel))?;
        Ok((actual_cloned, actual_written))
    })();

    if let Err(e) = res {
        if e.code != "INJECTED_CRASH" {
            let _ = remove(&dest);
        }
        return Err(e.stage("transfer").at(&pf.dst_rel));
    }
    res
}

impl Engine {
    /// 进程内批量预检与计划（一次探测卷能力，按文件级策略汇总统计）。
    pub fn plan_batch(
        &self,
        src_root: &Path,
        dst_root: &Path,
        entries: &[BatchEntry],
        opts: &BatchOptions,
    ) -> Result<BatchPlan> {
        let scan_start = Instant::now();
        opts.cancel.check()?;
        let (src_chain, _dst_chain, probe) = probe_batch_roots(src_root, dst_root, true)?;
        let cluster = probe.source.cluster_bytes;
        let eff_min_clone = opts.min_clone_bytes.unwrap_or(cluster).max(cluster);
        let allow_copy = opts.mode == CloneMode::Copy
            || (opts.mode == CloneMode::Auto && probe.clone_unavailable.is_some());
        if !allow_copy && let Some(err) = &probe.clone_unavailable {
            return Err(err.clone().stage("plan"));
        }

        let mut planned = Counts::default();
        let mut skipped = Vec::new();
        let mut warnings = Vec::new();
        if allow_copy
            && opts.mode == CloneMode::Auto
            && let Some(err) = &probe.clone_unavailable
        {
            warnings.push(format!("{}，批量改用 Copy", err.message));
        }

        let allow_hl = opts.hardlink_policy != HardlinkPolicy::Reject;
        let mut planned_files: Vec<PlannedFile> = Vec::new();
        let mut planned_sparse: Vec<Vec<(u64, u64)>> = Vec::new();
        let mut src_dir_cache: HashMap<String, Arc<File>> = HashMap::new();
        for entry in entries {
            opts.cancel.check()?;
            let src_segs = validate_rel_segments(&entry.src_rel)?;
            let dst_segs = validate_rel_segments(&entry.dst_rel)?;
            match entry.kind {
                BatchEntryKind::File => {
                    let f =
                        open_rel_file_cached(src_chain.last(), &src_segs, true, &mut src_dir_cache)
                            .map_err(|e| e.stage("scan").at(&entry.src_rel))?;
                    let meta = inspect_with_hardlinks(&f, allow_hl)
                        .map_err(|e| e.stage("scan").at(&entry.src_rel))?;
                    if meta.dir {
                        return Err(unsafe_path("批量文件条目指向目录")
                            .stage("scan")
                            .at(&entry.src_rel));
                    }
                    let sparse_ranges = if meta.is_sparse() && meta.len > 0 {
                        query_allocated_ranges(&f, meta.len)
                            .map_err(|e| e.stage("scan").at(&entry.src_rel))?
                    } else {
                        Vec::new()
                    };
                    let can_clone = !allow_copy
                        && probe.clone_unavailable.is_none()
                        && meta.len >= eff_min_clone;
                    let aligned = if can_clone {
                        meta.len - meta.len % cluster
                    } else {
                        0
                    };
                    planned_files.push(PlannedFile {
                        src_segs,
                        dst_segs,
                        dst_rel: entry.dst_rel.clone(),
                        meta,
                        aligned,
                        clear_readonly: false,
                        hardlink_primary: None,
                    });
                    planned_sparse.push(sparse_ranges);
                }
                BatchEntryKind::Directory => {
                    let src_dir = src_root.join(&entry.src_rel);
                    let dst_dir = dst_root.join(&entry.dst_rel);
                    let mut req = self
                        .clone_path(&src_dir, &dst_dir)
                        .mode(opts.mode)
                        .allow_small_file_copy()
                        .hardlink_policy(opts.hardlink_policy)
                        .cancel_token(opts.cancel.clone());
                    if let Some(min_b) = opts.min_clone_bytes {
                        req = req.min_clone_bytes(min_b);
                    }
                    if opts.allow_internal_junctions {
                        req =
                            req.internal_junctions(src_root.to_path_buf(), dst_root.to_path_buf());
                    }
                    let sub_plan = req.plan()?;
                    planned.merge(&sub_plan.planned);
                    warnings.extend(sub_plan.warnings);
                }
            }
        }

        validate_batch_file_hardlinks(&mut planned_files, opts.hardlink_policy)?;
        for (pf, sparse_ranges) in planned_files.iter().zip(planned_sparse.iter()) {
            if pf.hardlink_primary.is_some() {
                planned.hardlinked += 1;
                continue;
            }
            let can_clone = pf.aligned > 0;
            let (cloned, written) = if can_clone {
                let c_bytes = if pf.meta.is_sparse() {
                    aligned_sparse_ranges(sparse_ranges, pf.aligned, cluster)
                        .into_iter()
                        .map(|(_, l)| l)
                        .sum()
                } else {
                    pf.aligned
                };
                let t_bytes = if pf.meta.is_sparse() {
                    tail_sparse_ranges(sparse_ranges, pf.aligned, pf.meta.len)
                        .into_iter()
                        .map(|(_, l)| l)
                        .sum()
                } else {
                    pf.meta.len - pf.aligned
                };
                (c_bytes, t_bytes)
            } else {
                let w_bytes = if pf.meta.is_sparse() {
                    sparse_ranges
                        .iter()
                        .map(|(o, l)| o.saturating_add(*l).min(pf.meta.len).saturating_sub(*o))
                        .sum()
                } else {
                    pf.meta.len
                };
                (0, w_bytes)
            };
            planned.add_detailed(pf.meta.len, cloned, written);
        }

        // 保留 skipped 供后续扩展，当前无静默跳过必要条目
        let _ = &mut skipped;
        Ok(BatchPlan {
            probe,
            entries: entries.len(),
            planned,
            scan_ms: scan_start.elapsed().as_millis(),
            skipped,
            warnings,
        })
    }

    /// 进程内批量执行：文件条目共享线程池并发克隆/复制，目录条目复用暂存发布与失败清理。
    pub fn execute_batch(
        &self,
        src_root: &Path,
        dst_root: &Path,
        entries: &[BatchEntry],
        opts: &BatchOptions,
    ) -> Result<BatchReport> {
        self.execute_batch_with_context(
            src_root,
            dst_root,
            entries,
            opts,
            &BatchExecutionContext::default(),
        )
    }
    pub(crate) fn execute_batch_restoring(
        &self,
        src_root: &Path,
        dst_root: &Path,
        entries: &[BatchEntry],
        opts: &BatchOptions,
        original_readonly: Option<&std::collections::BTreeSet<String>>,
    ) -> Result<BatchReport> {
        self.execute_batch_with_context(
            src_root,
            dst_root,
            entries,
            opts,
            &BatchExecutionContext {
                original_readonly,
                ..BatchExecutionContext::default()
            },
        )
    }
    pub(crate) fn execute_batch_with_context(
        &self,
        src_root: &Path,
        dst_root: &Path,
        entries: &[BatchEntry],
        opts: &BatchOptions,
        ctx: &BatchExecutionContext<'_>,
    ) -> Result<BatchReport> {
        let original_readonly = ctx.original_readonly;
        let scan_start = Instant::now();
        opts.cancel.check()?;
        let (src_chain, dst_chain, mut probe) = probe_batch_roots(src_root, dst_root, false)?;
        let cluster = probe.source.cluster_bytes;
        let eff_min_clone = opts.min_clone_bytes.unwrap_or(cluster).max(cluster);
        let allow_copy = opts.mode == CloneMode::Copy
            || (opts.mode == CloneMode::Auto && probe.clone_unavailable.is_some());
        if !allow_copy && let Some(err) = &probe.clone_unavailable {
            return Err(err.clone().stage("plan"));
        }

        let mut warnings = Vec::new();
        if allow_copy
            && opts.mode == CloneMode::Auto
            && let Some(err) = &probe.clone_unavailable
        {
            warnings.push(format!("{}，批量改用 Copy", err.message));
        }

        let allow_hl = opts.hardlink_policy != HardlinkPolicy::Reject;
        let mut planned_files: Vec<PlannedFile> = Vec::new();
        let mut dir_entries: Vec<&BatchEntry> = Vec::new();
        let mut original_readonly_paths: Vec<String> = Vec::new();
        let mut src_dir_cache: HashMap<String, Arc<File>> = HashMap::new();

        for entry in entries {
            opts.cancel.check()?;
            let src_segs = validate_rel_segments(&entry.src_rel)?;
            let dst_segs = validate_rel_segments(&entry.dst_rel)?;
            match entry.kind {
                BatchEntryKind::File => {
                    let f =
                        open_rel_file_cached(src_chain.last(), &src_segs, true, &mut src_dir_cache)
                            .map_err(|e| e.stage("scan").at(&entry.src_rel))?;
                    let meta = inspect_with_hardlinks(&f, allow_hl)
                        .map_err(|e| e.stage("scan").at(&entry.src_rel))?;
                    if meta.dir {
                        return Err(unsafe_path("批量文件条目指向目录")
                            .stage("scan")
                            .at(&entry.src_rel));
                    }
                    if opts.collect_readonly_paths && (meta.attrs & 0x01 != 0) {
                        original_readonly_paths.push(dst_segs.join("/"));
                    }
                    let can_clone = !allow_copy
                        && probe.clone_unavailable.is_none()
                        && meta.len >= eff_min_clone;
                    let aligned = if can_clone {
                        meta.len - meta.len % cluster
                    } else {
                        0
                    };
                    planned_files.push(PlannedFile {
                        src_segs,
                        dst_segs,
                        dst_rel: entry.dst_rel.clone(),
                        meta: meta.clone(),
                        aligned,
                        clear_readonly: original_readonly.is_some_and(|set| {
                            meta.attrs & 1 != 0
                                && !set.contains(
                                    &entry
                                        .dst_rel
                                        .to_string_lossy()
                                        .replace('\\', "/")
                                        .to_ascii_lowercase(),
                                )
                        }),
                        hardlink_primary: None,
                    });
                }
                BatchEntryKind::Directory => {
                    dir_entries.push(entry);
                }
            }
        }
        validate_batch_file_hardlinks(&mut planned_files, opts.hardlink_policy)?;
        let scan_ms = scan_start.elapsed().as_millis();

        let transfer_start = Instant::now();
        crate::maybe_fail("batch.before_transfer", Some(dst_root))?;
        let mut actual = Counts::default();
        let mut cloned_any = false;

        // 1. 先串行确保所有文件条目的父目录存在并缓存已验证句柄，避免并发创建竞争与重复打开数千次目录句柄
        let mut dst_dir_cache: HashMap<String, Arc<File>> = HashMap::new();
        for pf in &planned_files {
            opts.cancel.check()?;
            ensure_dst_parent_cached(
                dst_chain.last(),
                &pf.dst_segs,
                ctx.pinned_dirs,
                &mut dst_dir_cache,
            )
            .map_err(|e| e.stage("transfer").at(&pf.dst_rel))?;
        }

        // 2. 并发执行所有文件条目（仅在当前线程启用了测试故障注入规则时在当前线程顺序执行以保证 thread_local 规则确定性命中）
        if !planned_files.is_empty() {
            #[cfg(any(test, feature = "fault-injection"))]
            let run_inline_for_fault = crate::fault::active_count() > 0;
            #[cfg(not(any(test, feature = "fault-injection")))]
            let run_inline_for_fault = false;

            let (file_counts, file_cloned) = if run_inline_for_fault {
                let mut buf = Vec::new();
                let mut local_counts = Counts::default();
                let mut local_cloned = false;
                for (idx, pf) in planned_files.iter().enumerate() {
                    opts.cancel.check().map_err(|e| e.stage("transfer"))?;
                    if pf.hardlink_primary.is_some() {
                        continue;
                    }
                    let (c, w) = transfer_single_planned_file(
                        src_chain.last(),
                        dst_chain.last(),
                        &src_dir_cache,
                        &dst_dir_cache,
                        pf,
                        cluster,
                        allow_hl,
                        &mut buf,
                        &opts.cancel,
                        ctx,
                        idx,
                    )?;
                    local_counts.add_detailed(pf.meta.len, c, w);
                    local_cloned |= c > 0;
                }
                (local_counts, local_cloned)
            } else {
                let slots = self
                    .reserve(planned_files.len(), &opts.cancel)
                    .map_err(|e| e.stage("transfer"))?;
                let next = AtomicUsize::new(0);
                let stop = AtomicBool::new(false);
                let counts_lock = Mutex::new((Counts::default(), false));
                let err_lock: Mutex<Option<Error>> = Mutex::new(None);
                let src_dir = src_chain.last();
                let dst_dir = dst_chain.last();
                let src_cache_ref = &src_dir_cache;
                let dst_cache_ref = &dst_dir_cache;

                thread::scope(|scope| {
                    let mut joins = Vec::with_capacity(slots.1);
                    for _ in 0..slots.1 {
                        match thread::Builder::new().spawn_scoped(scope, || {
                            let mut buf = Vec::new();
                            while !stop.load(Ordering::Acquire) && opts.cancel.check().is_ok() {
                                let idx = next.fetch_add(1, Ordering::Relaxed);
                                let Some(pf) = planned_files.get(idx) else {
                                    break;
                                };
                                if pf.hardlink_primary.is_some() {
                                    continue;
                                }
                                match transfer_single_planned_file(
                                    src_dir,
                                    dst_dir,
                                    src_cache_ref,
                                    dst_cache_ref,
                                    pf,
                                    cluster,
                                    allow_hl,
                                    &mut buf,
                                    &opts.cancel,
                                    ctx,
                                    idx,
                                ) {
                                    Ok((c, w)) => {
                                        let mut guard = counts_lock.lock().unwrap();
                                        guard.0.add_detailed(pf.meta.len, c, w);
                                        guard.1 |= c > 0;
                                    }
                                    Err(e) => {
                                        stop.store(true, Ordering::Release);
                                        err_lock.lock().unwrap().get_or_insert(e);
                                        break;
                                    }
                                }
                            }
                        }) {
                            Ok(j) => joins.push(j),
                            Err(e) => {
                                stop.store(true, Ordering::Release);
                                err_lock
                                    .lock()
                                    .unwrap()
                                    .get_or_insert(Error::from(e).stage("transfer"));
                                break;
                            }
                        }
                    }
                    for j in joins {
                        if j.join().is_err() {
                            stop.store(true, Ordering::Release);
                            err_lock.lock().unwrap().get_or_insert(Error::new(
                                "INTERNAL_ERROR",
                                "transfer",
                                "批量复制线程异常",
                            ));
                        }
                    }
                });
                drop(slots);

                if let Some(e) = err_lock.into_inner().unwrap() {
                    return Err(e);
                }
                if let Err(e) = opts.cancel.check() {
                    return Err(e.stage("transfer"));
                }
                counts_lock.into_inner().unwrap()
            };
            actual.merge(&file_counts);
            cloned_any |= file_cloned;

            // 在 PreserveInternal 策略下，为批量文件条目中的同组从属成员在目标侧重建硬链接，
            // 保持别名语义并确保源与目标文件身份完全隔离。
            if opts.hardlink_policy == HardlinkPolicy::PreserveInternal {
                for pf in &planned_files {
                    let Some(primary_idx) = pf.hardlink_primary else {
                        continue;
                    };
                    opts.cancel.check().map_err(|e| e.stage("transfer"))?;
                    let src_check = open_rel_file(src_chain.last(), &pf.src_segs, true)
                        .map_err(|e| e.stage("transfer").at(&pf.dst_rel))?;
                    if inspect_with_hardlinks(&src_check, true)? != pf.meta {
                        return Err(super::changed(&pf.dst_rel).stage("transfer"));
                    }
                    drop(src_check);

                    let primary = &planned_files[primary_idx];
                    let primary_dst_file =
                        open_rel_for_hardlink(dst_chain.last(), &primary.dst_segs)
                            .map_err(|e| e.stage("transfer").at(&pf.dst_rel))?;
                    let primary_dst_id = id(&primary_dst_file)?;
                    if primary_dst_id == pf.meta.id {
                        return Err(unsafe_path("目标主文件与源文件共享身份，拒绝重建硬链接")
                            .stage("transfer")
                            .at(&pf.dst_rel));
                    }

                    let parent_owned =
                        ensure_rel_parent_dir(dst_chain.last(), &pf.dst_segs, ctx.pinned_dirs)
                            .map_err(|e| e.stage("transfer").at(&pf.dst_rel))?;
                    let parent_dir = parent_owned.as_ref().unwrap_or(dst_chain.last());
                    let leaf_name = pf.dst_segs.last().unwrap();
                    absent(parent_dir, leaf_name)
                        .map_err(|e| e.stage("transfer").at(&pf.dst_rel))?;
                    let norm_rel = pf.dst_segs.join("/");
                    let rel_dir = if pf.dst_segs.len() <= 1 {
                        String::new()
                    } else {
                        pf.dst_segs[..pf.dst_segs.len() - 1].join("/")
                    };
                    let mut hl_proof = if ctx.on_before_publish.is_some()
                        || ctx.on_published.is_some()
                    {
                        let primary_read = open_rel_file(dst_chain.last(), &primary.dst_segs, true)
                            .map_err(|e| e.stage("transfer").at(&pf.dst_rel))?;
                        let primary_basic = basic(&primary_read)?;
                        let sha256 = sha256_file_handle(&primary_read)?;
                        let proof = PublishedFileProof {
                            id: primary_dst_id.clone(),
                            size: primary_read.metadata()?.len(),
                            mtime: primary_basic.LastWriteTime,
                            creation_time: primary_basic.CreationTime,
                            change_time: None,
                            sha256,
                        };
                        if let Some(cb) = ctx.on_before_publish {
                            cb(&norm_rel, &rel_dir, "", &proof)?;
                        }
                        Some(proof)
                    } else {
                        None
                    };
                    create_hardlink_relative(&primary_dst_file, parent_dir, leaf_name)
                        .map_err(|e| e.stage("transfer").at(&pf.dst_rel))?;
                    let link_verify = open_readonly_verify(parent_dir, leaf_name)
                        .map_err(|e| e.stage("transfer").at(&pf.dst_rel))?;
                    let link_id = id(&link_verify)?;
                    if link_id != primary_dst_id || link_id == pf.meta.id {
                        return Err(unsafe_path("批量重建的内部硬链接身份不匹配")
                            .stage("transfer")
                            .at(&pf.dst_rel));
                    }
                    if let (Some(cb), Some(proof)) = (ctx.on_published, hl_proof.as_mut()) {
                        let post_basic = basic(&link_verify)?;
                        proof.change_time = Some(post_basic.ChangeTime);
                        cb(&norm_rel, proof)?;
                    }
                    actual.hardlinked += 1;
                }
            }
        }

        // 3. 依次执行目录条目（每个目录内部已并发）
        for entry in dir_entries {
            opts.cancel.check()?;
            let dst_segs = validate_rel_segments(&entry.dst_rel)?;
            let _ = ensure_rel_parent_dir(dst_chain.last(), &dst_segs, ctx.pinned_dirs)
                .map_err(|e| e.stage("transfer").at(&entry.dst_rel))?;
            let src_dir = src_root.join(&entry.src_rel);
            let dst_dir = dst_root.join(&entry.dst_rel);
            let mut req = self
                .clone_path(&src_dir, &dst_dir)
                .mode(opts.mode)
                .allow_small_file_copy()
                .hardlink_policy(opts.hardlink_policy)
                .cancel_token(opts.cancel.clone());
            if let Some(min_b) = opts.min_clone_bytes {
                req = req.min_clone_bytes(min_b);
            }
            if opts.allow_internal_junctions {
                req = req.internal_junctions(src_root.to_path_buf(), dst_root.to_path_buf());
            }
            let rep = req.run()?;
            actual.merge(&rep.actual);
            cloned_any |= rep.plan.probe.clone_verified == Some(true);
            warnings.extend(rep.plan.warnings);

            if opts.collect_readonly_paths {
                let dst_sub_chain = Chain::open(&local(&dst_dir)?)?;
                let sub_id = id(dst_sub_chain.last())?;
                let prefix = dst_segs.join("/");
                for p in collect_readonly_paths(dst_sub_chain.last(), &sub_id, &opts.cancel)? {
                    original_readonly_paths.push(format!("{prefix}/{p}"));
                }
            }
        }

        if cloned_any {
            probe.clone_verified = Some(true);
        }
        original_readonly_paths.sort_unstable();

        Ok(BatchReport {
            probe,
            actual,
            scan_ms,
            transfer_ms: transfer_start.elapsed().as_millis(),
            original_readonly_paths,
            skipped: Vec::new(),
            warnings,
        })
    }
}
