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
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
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

const EMPTY_SHA256: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
const MICRO_BATCH_MAX_FILES: usize = 1024;
const MICRO_BATCH_MAX_COPY_BYTES: u64 = 4 * 1024 * 1024;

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

/// ReFS 块克隆文件对应的来源文件身份与元数据参照，供异常恢复时在不读取 10+ GiB 热路径数据的前提下核验内容未被篡改。
#[derive(Debug, Clone)]
pub(crate) struct SourceFileProof {
    pub src_rel: String,
    pub id: Id,
    pub size: u64,
    pub mtime: i64,
    pub change_time: i64,
}

/// 单个已生成/已发布文件的内容与身份证明（供 External Apply 持久化所有权日志使用）。
#[derive(Debug, Clone)]
pub(crate) struct PublishedFileProof {
    pub id: Id,
    pub size: u64,
    pub mtime: i64,
    pub creation_time: i64,
    pub change_time: Option<i64>,
    /// Copy/小文件及空文件在复制流中顺手计算的完整 SHA-256（零额外磁盘读）；
    /// ReFS 块克隆大文件为空字符串，改由 `change_time` + `source_proof` 核验。
    pub sha256: String,
    pub source_proof: Option<SourceFileProof>,
}

/// `(rel_dir, staging_name, target_rel, staging_id, creation_time)`
pub(crate) type OnStagingCreatedCallback<'a> =
    &'a (dyn Fn(&str, &str, &str, &Id, i64) -> Result<()> + Sync);
/// `(target_rel, rel_dir, staging_name, proof)`
pub(crate) type OnBeforePublishCallback<'a> =
    &'a (dyn Fn(&str, &str, &str, &PublishedFileProof) -> Result<()> + Sync);
/// 批量 BeforePublish（Group Commit：整批写入并仅刷盘一次）
pub(crate) type OnBeforePublishBatchCallback<'a> =
    &'a (dyn Fn(&[(&str, &str, &str, &PublishedFileProof)]) -> Result<()> + Sync);
/// `(target_rel, proof)`
pub(crate) type OnPublishedCallback<'a> =
    &'a (dyn Fn(&str, &PublishedFileProof) -> Result<()> + Sync);
/// 批量 Published（整批写入 OS 页缓存）
pub(crate) type OnPublishedBatchCallback<'a> =
    &'a (dyn Fn(&[(&str, &PublishedFileProof)]) -> Result<()> + Sync);

#[derive(Default)]
pub(crate) struct BatchExecutionContext<'a> {
    pub original_readonly: Option<&'a std::collections::BTreeSet<String>>,
    pub staging_prefix: Option<&'a str>,
    pub pinned_dirs: Option<&'a std::collections::HashMap<String, Id>>,
    pub preopened_src_dirs: Option<&'a HashMap<String, Arc<File>>>,
    pub preopened_dst_dirs: Option<&'a HashMap<String, Arc<File>>>,
    pub created_dst_dirs: Option<&'a HashSet<String>>,
    pub on_staging_created: Option<OnStagingCreatedCallback<'a>>,
    pub on_before_publish: Option<OnBeforePublishCallback<'a>>,
    pub on_before_publish_batch: Option<OnBeforePublishBatchCallback<'a>>,
    pub on_published: Option<OnPublishedCallback<'a>>,
    pub on_published_batch: Option<OnPublishedBatchCallback<'a>>,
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
    mut hasher: Option<&mut Sha256>,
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
        if let Some(h) = hasher.as_deref_mut() {
            h.update(&buf[..n]);
        }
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

struct PreparedStaging {
    pf_idx: usize,
    dest: File,
    parent_key: Option<String>,
    norm_rel: String,
    rel_dir: String,
    tmp_name: String,
    proof: Option<PublishedFileProof>,
    cloned: u64,
    written: u64,
}

fn need_publish_proof(ctx: &BatchExecutionContext<'_>) -> bool {
    ctx.on_before_publish.is_some()
        || ctx.on_before_publish_batch.is_some()
        || ctx.on_published.is_some()
        || ctx.on_published_batch.is_some()
}

/// 准备单个文件的 staging（克隆/复制 + 轻量复核 + `finish` + 构造所有权证明），尚未重命名发布。
#[allow(clippy::too_many_arguments)]
fn prepare_single_planned_file(
    src_root: &File,
    dst_root: &File,
    src_dir_cache: &HashMap<String, Arc<File>>,
    dst_dir_cache: &HashMap<String, Arc<File>>,
    pf_idx: usize,
    pf: &PlannedFile,
    cluster: u64,
    allow_hl: bool,
    buf: &mut Vec<u8>,
    cancel: &CancelToken,
    ctx: &BatchExecutionContext<'_>,
    tmp_seq: usize,
) -> Result<PreparedStaging> {
    cancel.check()?;
    let src_parent = parent_key_of(&pf.src_segs)
        .and_then(|k| src_dir_cache.get(&k))
        .map(|f| f.as_ref())
        .unwrap_or(src_root);
    let src_leaf = pf.src_segs.last().unwrap();
    let source =
        child(src_parent, src_leaf, None, true).map_err(|e| e.stage("transfer").at(&pf.dst_rel))?;
    // scan 阶段已做过完整 ACL 与附加流校验，此处轻量复核元数据和 ChangeTime 即可拦截任何并发修改与重解析点替换
    if inspect_meta_fast(&source, allow_hl)? != pf.meta {
        return Err(super::changed(&pf.dst_rel).stage("transfer"));
    }

    let parent_key = parent_key_of(&pf.dst_segs);
    let parent_owned;
    let parent_dir = if let Some(cached) = parent_key.as_deref().and_then(|k| dst_dir_cache.get(k))
    {
        cached.as_ref()
    } else {
        parent_owned = ensure_rel_parent_dir(dst_root, &pf.dst_segs, ctx.pinned_dirs)
            .map_err(|e| e.stage("transfer").at(&pf.dst_rel))?;
        parent_owned.as_ref().unwrap_or(dst_root)
    };
    let leaf_name = pf.dst_segs.last().unwrap();
    // 对本次新创建的锁定目录跳过多余的 absent 预查，最终由 publish(ReplaceIfExists=false) 原子拦截任何并发同名文件
    let skip_absent = parent_key
        .as_deref()
        .is_some_and(|k| ctx.created_dst_dirs.is_some_and(|set| set.contains(k)));
    if !skip_absent {
        absent(parent_dir, leaf_name).map_err(|e| e.stage("transfer").at(&pf.dst_rel))?;
    }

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

    let need_proof = need_publish_proof(ctx);
    let prep_res = (|| -> Result<(Option<PublishedFileProof>, u64, u64)> {
        let mut cached_dest_id: Option<Id> = None;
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
            cached_dest_id = Some(staging_id);
        }

        let mut actual_cloned = 0u64;
        let mut actual_written = 0u64;
        let mut inline_sha256: Option<String> = None;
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
                                copy_file_range(&source, &dest, off, rlen, buf, cancel, None)?;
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
                                copy_file_range(&source, &dest, off, rlen, buf, cancel, None)?;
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
                    None,
                )?;
            }
            sparse(&dest, false)?;
        } else if pf.meta.len > 0 {
            // 小文件或 Copy 模式：在复制读取流中顺手计算 SHA-256（零额外磁盘读取），
            // 既保留内容级完整性证明，又避免发布前再次全量读盘。
            let mut hasher = need_proof.then(Sha256::new);
            actual_written +=
                copy_file_range(&source, &dest, 0, pf.meta.len, buf, cancel, hasher.as_mut())?;
            if let Some(h) = hasher {
                inline_sha256 = Some(format!("{:x}", h.finalize()));
            }
        } else if need_proof {
            inline_sha256 = Some(EMPTY_SHA256.to_owned());
        }

        if inspect_meta_fast(&source, allow_hl)? != pf.meta {
            return Err(super::changed(&pf.dst_rel));
        }

        let (sha256_opt, source_proof) = if need_proof {
            if let Some(digest) = inline_sha256 {
                (Some(digest), None)
            } else if pf.aligned == 0 && pf.meta.is_sparse() {
                // 极少量小于单簇的稀疏未克隆文件，直接补算 SHA-256
                (Some(sha256_file_handle(&dest)?), None)
            } else {
                // ReFS 块克隆文件：绝不重新全量读盘计算 SHA-256，改用精确元数据 + 来源文件参照证明
                (
                    Some(String::new()),
                    Some(SourceFileProof {
                        src_rel: pf.src_segs.join("/"),
                        id: pf.meta.id.clone(),
                        size: pf.meta.len,
                        mtime: pf.meta.mtime,
                        change_time: pf.meta.change,
                    }),
                )
            }
        } else {
            (None, None)
        };

        let mut target = pf.meta.clone();
        if pf.clear_readonly {
            target.attrs &= !1;
            if target.attrs == 0 {
                target.attrs = 0x80;
            }
        }
        let dest_basic = finish_returning_basic(&dest, &target)?;

        let proof_opt = if let Some(sha256) = sha256_opt {
            let dest_id = match cached_dest_id {
                Some(i) => i,
                None => id(&dest)?,
            };
            Some(PublishedFileProof {
                id: dest_id,
                size: pf.meta.len,
                mtime: dest_basic.LastWriteTime,
                creation_time: dest_basic.CreationTime,
                change_time: None,
                sha256,
                source_proof,
            })
        } else {
            None
        };
        Ok((proof_opt, actual_cloned, actual_written))
    })();

    match prep_res {
        Ok((proof, cloned, written)) => Ok(PreparedStaging {
            pf_idx,
            dest,
            parent_key,
            norm_rel,
            rel_dir,
            tmp_name,
            proof,
            cloned,
            written,
        }),
        Err(e) => {
            if e.code != "INJECTED_CRASH" {
                let _ = remove(&dest);
            }
            Err(e.stage("transfer").at(&pf.dst_rel))
        }
    }
}

/// 将已准备就绪且已落盘 `BeforePublish` 的 staging 重命名发布为目标文件。
fn publish_prepared_staging(
    dst_root: &File,
    dst_dir_cache: &HashMap<String, Arc<File>>,
    pf: &PlannedFile,
    prepared: &mut PreparedStaging,
    ctx: &BatchExecutionContext<'_>,
) -> Result<()> {
    let parent_owned;
    let parent_dir = if let Some(cached) = prepared
        .parent_key
        .as_deref()
        .and_then(|k| dst_dir_cache.get(k))
    {
        cached.as_ref()
    } else {
        parent_owned = ensure_rel_parent_dir(dst_root, &pf.dst_segs, ctx.pinned_dirs)
            .map_err(|e| e.stage("transfer").at(&pf.dst_rel))?;
        parent_owned.as_ref().unwrap_or(dst_root)
    };
    let leaf_name = pf.dst_segs.last().unwrap();
    let pub_res = publish(&prepared.dest, parent_dir, leaf_name);
    if let Err(e) = pub_res {
        if e.code != "INJECTED_CRASH" {
            let _ = remove(&prepared.dest);
        }
        return Err(e.stage("transfer").at(&pf.dst_rel));
    }
    if let Some(proof) = prepared.proof.as_mut() {
        let post_basic = basic(&prepared.dest).map_err(|e| e.stage("transfer").at(&pf.dst_rel))?;
        proof.change_time = Some(post_basic.ChangeTime);
    }
    Ok(())
}

/// 单文件串行传输（仅用于启用故障注入 hook 的确定性测试场景）。
#[allow(clippy::too_many_arguments)]
fn transfer_single_planned_file_inline(
    src_root: &File,
    dst_root: &File,
    src_dir_cache: &HashMap<String, Arc<File>>,
    dst_dir_cache: &HashMap<String, Arc<File>>,
    pf_idx: usize,
    pf: &PlannedFile,
    cluster: u64,
    allow_hl: bool,
    buf: &mut Vec<u8>,
    cancel: &CancelToken,
    ctx: &BatchExecutionContext<'_>,
    tmp_seq: usize,
) -> Result<(u64, u64, Option<PublishedFileProof>)> {
    let mut prepared = prepare_single_planned_file(
        src_root,
        dst_root,
        src_dir_cache,
        dst_dir_cache,
        pf_idx,
        pf,
        cluster,
        allow_hl,
        buf,
        cancel,
        ctx,
        tmp_seq,
    )?;

    let before_res = (|| -> Result<()> {
        if let Some(proof) = prepared.proof.as_ref() {
            if let Some(cb) = ctx.on_before_publish_batch {
                cb(&[(
                    prepared.norm_rel.as_str(),
                    prepared.rel_dir.as_str(),
                    prepared.tmp_name.as_str(),
                    proof,
                )])?;
            } else if let Some(cb) = ctx.on_before_publish {
                cb(
                    &prepared.norm_rel,
                    &prepared.rel_dir,
                    &prepared.tmp_name,
                    proof,
                )?;
            }
        }
        crate::maybe_fail("batch.before_file_publish", Some(&pf.dst_rel))?;
        Ok(())
    })();
    if let Err(e) = before_res {
        if e.code != "INJECTED_CRASH" {
            let _ = remove(&prepared.dest);
        }
        return Err(e.stage("transfer").at(&pf.dst_rel));
    }

    publish_prepared_staging(dst_root, dst_dir_cache, pf, &mut prepared, ctx)?;

    if let Some(proof) = prepared.proof.as_ref() {
        if let Some(cb) = ctx.on_published_batch {
            cb(&[(prepared.norm_rel.as_str(), proof)])?;
        } else if let Some(cb) = ctx.on_published {
            cb(&prepared.norm_rel, proof)?;
        }
    }
    crate::maybe_fail("batch.after_file_publish", Some(&pf.dst_rel))?;
    Ok((prepared.cloned, prepared.written, prepared.proof))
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
        let mut dir_entries: Vec<&BatchEntry> = Vec::new();
        let mut file_inputs: Vec<(Vec<String>, Vec<String>, PathBuf, PathBuf)> =
            Vec::with_capacity(entries.len());
        let mut src_dir_cache: HashMap<String, Arc<File>> =
            ctx.preopened_src_dirs.cloned().unwrap_or_default();

        for entry in entries {
            opts.cancel.check()?;
            let src_segs = validate_rel_segments(&entry.src_rel)?;
            let dst_segs = validate_rel_segments(&entry.dst_rel)?;
            match entry.kind {
                BatchEntryKind::File => {
                    let _ =
                        resolve_src_parent_cached(src_chain.last(), &src_segs, &mut src_dir_cache)
                            .map_err(|e| e.stage("scan").at(&entry.src_rel))?;
                    file_inputs.push((
                        src_segs,
                        dst_segs,
                        entry.src_rel.clone(),
                        entry.dst_rel.clone(),
                    ));
                }
                BatchEntryKind::Directory => {
                    dir_entries.push(entry);
                }
            }
        }

        #[cfg(any(test, feature = "fault-injection"))]
        let run_inline_for_fault = crate::fault::active_count() > 0;
        #[cfg(not(any(test, feature = "fault-injection")))]
        let run_inline_for_fault = false;

        let mut planned_files: Vec<PlannedFile> = Vec::with_capacity(file_inputs.len());
        let mut original_readonly_paths: Vec<String> = Vec::new();
        if !file_inputs.is_empty() {
            let scan_one = |src_segs: Vec<String>,
                            dst_segs: Vec<String>,
                            src_rel: &Path,
                            dst_rel: PathBuf,
                            src_root: &File,
                            cache: &HashMap<String, Arc<File>>|
             -> Result<(PlannedFile, Option<String>)> {
                let parent = parent_key_of(&src_segs)
                    .and_then(|k| cache.get(&k))
                    .map(|f| f.as_ref())
                    .unwrap_or(src_root);
                let leaf = src_segs.last().unwrap();
                let f = open_relative_for_inspect(parent, leaf)
                    .map_err(|e| e.stage("scan").at(src_rel))?;
                let meta = inspect_with_hardlinks(&f, allow_hl)
                    .map_err(|e| e.stage("scan").at(src_rel))?;
                if meta.dir {
                    return Err(unsafe_path("批量文件条目指向目录")
                        .stage("scan")
                        .at(src_rel));
                }
                let ro = if opts.collect_readonly_paths && (meta.attrs & 0x01 != 0) {
                    Some(dst_segs.join("/"))
                } else {
                    None
                };
                let can_clone =
                    !allow_copy && probe.clone_unavailable.is_none() && meta.len >= eff_min_clone;
                let aligned = if can_clone {
                    meta.len - meta.len % cluster
                } else {
                    0
                };
                let clear_readonly = original_readonly.is_some_and(|set| {
                    meta.attrs & 1 != 0
                        && !set.contains(
                            &dst_rel
                                .to_string_lossy()
                                .replace('\\', "/")
                                .to_ascii_lowercase(),
                        )
                });
                Ok((
                    PlannedFile {
                        src_segs,
                        dst_segs,
                        dst_rel,
                        meta,
                        aligned,
                        clear_readonly,
                        hardlink_primary: None,
                    },
                    ro,
                ))
            };

            if run_inline_for_fault || file_inputs.len() < 64 {
                for (src_segs, dst_segs, src_rel, dst_rel) in file_inputs {
                    opts.cancel.check()?;
                    let (pf, ro) = scan_one(
                        src_segs,
                        dst_segs,
                        &src_rel,
                        dst_rel,
                        src_chain.last(),
                        &src_dir_cache,
                    )?;
                    if let Some(p) = ro {
                        original_readonly_paths.push(p);
                    }
                    planned_files.push(pf);
                }
            } else {
                let slots = self
                    .reserve(file_inputs.len(), &opts.cancel)
                    .map_err(|e| e.stage("scan"))?;
                let next = AtomicUsize::new(0);
                let stop = AtomicBool::new(false);
                type ScanSlot = Mutex<Option<(PlannedFile, Option<String>)>>;
                let results: Vec<ScanSlot> =
                    (0..file_inputs.len()).map(|_| Mutex::new(None)).collect();
                let err_lock: Mutex<Option<Error>> = Mutex::new(None);
                let src_root_ref = src_chain.last();
                let src_cache_ref = &src_dir_cache;

                thread::scope(|scope| {
                    let mut joins = Vec::with_capacity(slots.1);
                    for _ in 0..slots.1 {
                        match thread::Builder::new().spawn_scoped(scope, || {
                            while !stop.load(Ordering::Acquire) && opts.cancel.check().is_ok() {
                                let idx = next.fetch_add(1, Ordering::Relaxed);
                                let Some((src_segs, dst_segs, src_rel, dst_rel)) =
                                    file_inputs.get(idx)
                                else {
                                    break;
                                };
                                match scan_one(
                                    src_segs.clone(),
                                    dst_segs.clone(),
                                    src_rel,
                                    dst_rel.clone(),
                                    src_root_ref,
                                    src_cache_ref,
                                ) {
                                    Ok(item) => {
                                        *results[idx].lock().unwrap() = Some(item);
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
                                    .get_or_insert(Error::from(e).stage("scan"));
                                break;
                            }
                        }
                    }
                    for j in joins {
                        if j.join().is_err() {
                            stop.store(true, Ordering::Release);
                            err_lock.lock().unwrap().get_or_insert(Error::new(
                                "INTERNAL_ERROR",
                                "scan",
                                "批量扫描线程异常",
                            ));
                        }
                    }
                });
                drop(slots);

                if let Some(e) = err_lock.into_inner().unwrap() {
                    return Err(e);
                }
                if let Err(e) = opts.cancel.check() {
                    return Err(e.stage("scan"));
                }
                for slot in results {
                    if let Some((pf, ro)) = slot.into_inner().unwrap() {
                        if let Some(p) = ro {
                            original_readonly_paths.push(p);
                        }
                        planned_files.push(pf);
                    }
                }
            }
        }
        validate_batch_file_hardlinks(&mut planned_files, opts.hardlink_policy)?;
        let scan_ms = scan_start.elapsed().as_millis();

        let transfer_start = Instant::now();
        crate::maybe_fail("batch.before_transfer", Some(dst_root))?;
        let mut actual = Counts::default();
        let mut cloned_any = false;

        // 1. 先确保所有文件条目的父目录存在并缓存已验证句柄（优先复用调用方已预建好的目标目录句柄缓存）
        let mut dst_dir_cache: HashMap<String, Arc<File>> =
            ctx.preopened_dst_dirs.cloned().unwrap_or_default();
        for pf in &planned_files {
            opts.cancel.check()?;
            if let Some(key) = parent_key_of(&pf.dst_segs)
                && dst_dir_cache.contains_key(&key)
            {
                continue;
            }
            ensure_dst_parent_cached(
                dst_chain.last(),
                &pf.dst_segs,
                ctx.pinned_dirs,
                &mut dst_dir_cache,
            )
            .map_err(|e| e.stage("transfer").at(&pf.dst_rel))?;
        }

        // 标记哪些主文件需要被后续同组硬链接复用所有权证明（避免重建硬链接时重读主文件）
        let mut is_hl_primary = vec![false; planned_files.len()];
        if opts.hardlink_policy == HardlinkPolicy::PreserveInternal {
            for pf in &planned_files {
                if let Some(primary_idx) = pf.hardlink_primary {
                    is_hl_primary[primary_idx] = true;
                }
            }
        }
        let mut primary_proofs: HashMap<usize, PublishedFileProof> = HashMap::new();

        // 2. 并发微批流水线执行所有非从属硬链接文件条目（启用故障注入规则时在当前线程单文件串行以保证确定性命中）
        if !planned_files.is_empty() {
            let (file_counts, file_cloned) = if run_inline_for_fault {
                let mut buf = Vec::new();
                let mut local_counts = Counts::default();
                let mut local_cloned = false;
                for (idx, pf) in planned_files.iter().enumerate() {
                    opts.cancel.check().map_err(|e| e.stage("transfer"))?;
                    if pf.hardlink_primary.is_some() {
                        continue;
                    }
                    let (c, w, proof_opt) = transfer_single_planned_file_inline(
                        src_chain.last(),
                        dst_chain.last(),
                        &src_dir_cache,
                        &dst_dir_cache,
                        idx,
                        pf,
                        cluster,
                        allow_hl,
                        &mut buf,
                        &opts.cancel,
                        ctx,
                        idx,
                    )?;
                    if is_hl_primary[idx]
                        && let Some(proof) = proof_opt
                    {
                        primary_proofs.insert(idx, proof);
                    }
                    local_counts.add_detailed(pf.meta.len, c, w);
                    local_cloned |= c > 0;
                }
                (local_counts, local_cloned)
            } else {
                // 按数量与 Copy 写入量切分微批：每批最多 1024 个文件或 4 MiB Copy 写入，
                // 既将 sync_data 次数从数万次压低到十余次，又保证大流量 Copy 下实时分批发布可被观察与恢复。
                let mut micro_batches: Vec<Vec<usize>> = Vec::new();
                let mut cur_batch: Vec<usize> = Vec::new();
                let mut cur_copy_bytes: u64 = 0;
                for (idx, pf) in planned_files.iter().enumerate() {
                    if pf.hardlink_primary.is_some() {
                        continue;
                    }
                    let est_written = if pf.aligned > 0 {
                        pf.meta.len.saturating_sub(pf.aligned)
                    } else {
                        pf.meta.len
                    };
                    if !cur_batch.is_empty()
                        && (cur_batch.len() >= MICRO_BATCH_MAX_FILES
                            || cur_copy_bytes.saturating_add(est_written)
                                > MICRO_BATCH_MAX_COPY_BYTES)
                    {
                        micro_batches.push(std::mem::take(&mut cur_batch));
                        cur_copy_bytes = 0;
                    }
                    cur_batch.push(idx);
                    cur_copy_bytes = cur_copy_bytes.saturating_add(est_written);
                }
                if !cur_batch.is_empty() {
                    micro_batches.push(cur_batch);
                }

                let src_dir = src_chain.last();
                let dst_dir = dst_chain.last();
                let src_cache_ref = &src_dir_cache;
                let dst_cache_ref = &dst_dir_cache;
                let planned_ref = planned_files.as_slice();
                let cancel_ref = &opts.cancel;

                // 在单个持久化线程池内跨所有微批执行“准备 -> 组提交刷盘 -> 发布”三阶段流水线，
                // 避免每个微批反复创建销毁 OS 线程。
                let max_batch_len = micro_batches.iter().map(Vec::len).max().unwrap_or(1);
                let slots = self
                    .reserve(max_batch_len, &opts.cancel)
                    .map_err(|e| e.stage("transfer"))?;
                let worker_count = slots.1;

                let phase_state: Mutex<MicroBatchPhase> = Mutex::new(MicroBatchPhase::Idle);
                let phase_cv = std::sync::Condvar::new();
                let done_workers = AtomicUsize::new(0);
                let done_cv = std::sync::Condvar::new();
                let done_mutex = Mutex::new(());

                let cur_indices: std::sync::RwLock<Vec<usize>> = std::sync::RwLock::new(Vec::new());
                let cur_prepared: std::sync::RwLock<Vec<Mutex<Option<PreparedStaging>>>> =
                    std::sync::RwLock::new(Vec::new());
                let cur_pub_done: std::sync::RwLock<Vec<Mutex<Option<PreparedStaging>>>> =
                    std::sync::RwLock::new(Vec::new());
                let work_next = AtomicUsize::new(0);
                let work_stop = AtomicBool::new(false);
                let work_err: Mutex<Option<Error>> = Mutex::new(None);

                #[derive(Clone, Copy, PartialEq, Eq)]
                enum MicroBatchPhase {
                    Idle,
                    Prepare(usize),
                    Publish(usize),
                    Exit,
                }

                let mut total_counts = Counts::default();
                let mut total_cloned = false;
                let mut batch_error: Option<Error> = None;

                thread::scope(|scope| {
                    let mut joins = Vec::with_capacity(worker_count);
                    for _ in 0..worker_count {
                        let ps = &phase_state;
                        let pcv = &phase_cv;
                        let dw = &done_workers;
                        let dcv = &done_cv;
                        let dm = &done_mutex;
                        let ci = &cur_indices;
                        let cp = &cur_prepared;
                        let cd = &cur_pub_done;
                        let wn = &work_next;
                        let ws = &work_stop;
                        let we = &work_err;
                        match thread::Builder::new().spawn_scoped(scope, move || {
                            let mut buf = Vec::new();
                            let mut last_phase = MicroBatchPhase::Idle;
                            loop {
                                let phase = {
                                    let mut guard = ps.lock().unwrap();
                                    while *guard == last_phase || *guard == MicroBatchPhase::Idle {
                                        guard = pcv.wait(guard).unwrap();
                                    }
                                    *guard
                                };
                                last_phase = phase;
                                match phase {
                                    MicroBatchPhase::Exit => break,
                                    MicroBatchPhase::Idle => continue,
                                    MicroBatchPhase::Prepare(_) => {
                                        let indices_guard = ci.read().unwrap();
                                        let prep_guard = cp.read().unwrap();
                                        while !ws.load(Ordering::Acquire)
                                            && cancel_ref.check().is_ok()
                                        {
                                            let pos = wn.fetch_add(1, Ordering::Relaxed);
                                            let Some(&pf_idx) = indices_guard.get(pos) else {
                                                break;
                                            };
                                            let pf = &planned_ref[pf_idx];
                                            match prepare_single_planned_file(
                                                src_dir,
                                                dst_dir,
                                                src_cache_ref,
                                                dst_cache_ref,
                                                pf_idx,
                                                pf,
                                                cluster,
                                                allow_hl,
                                                &mut buf,
                                                cancel_ref,
                                                ctx,
                                                pf_idx,
                                            ) {
                                                Ok(prep) => {
                                                    *prep_guard[pos].lock().unwrap() = Some(prep);
                                                }
                                                Err(e) => {
                                                    ws.store(true, Ordering::Release);
                                                    we.lock().unwrap().get_or_insert(e);
                                                    break;
                                                }
                                            }
                                        }
                                        drop(prep_guard);
                                        drop(indices_guard);
                                    }
                                    MicroBatchPhase::Publish(_) => {
                                        let prep_guard = cp.read().unwrap();
                                        let done_guard = cd.read().unwrap();
                                        while !ws.load(Ordering::Acquire)
                                            && cancel_ref.check().is_ok()
                                        {
                                            let pos = wn.fetch_add(1, Ordering::Relaxed);
                                            let Some(slot) = prep_guard.get(pos) else {
                                                break;
                                            };
                                            let Some(mut item) = slot.lock().unwrap().take() else {
                                                continue;
                                            };
                                            let pf = &planned_ref[item.pf_idx];
                                            match publish_prepared_staging(
                                                dst_dir,
                                                dst_cache_ref,
                                                pf,
                                                &mut item,
                                                ctx,
                                            ) {
                                                Ok(()) => {
                                                    *done_guard[pos].lock().unwrap() = Some(item);
                                                }
                                                Err(e) => {
                                                    ws.store(true, Ordering::Release);
                                                    we.lock().unwrap().get_or_insert(e);
                                                    break;
                                                }
                                            }
                                        }
                                        drop(done_guard);
                                        drop(prep_guard);
                                    }
                                }
                                let finished = dw.fetch_add(1, Ordering::AcqRel) + 1;
                                if finished == worker_count {
                                    let _g = dm.lock().unwrap();
                                    dcv.notify_one();
                                }
                            }
                        }) {
                            Ok(j) => joins.push(j),
                            Err(e) => {
                                batch_error = Some(Error::from(e).stage("transfer"));
                                break;
                            }
                        }
                    }

                    let actual_workers = joins.len();
                    if batch_error.is_none() && actual_workers == worker_count {
                        for (epoch, batch_indices) in micro_batches.into_iter().enumerate() {
                            if let Err(e) = opts.cancel.check() {
                                batch_error = Some(e.stage("transfer"));
                                break;
                            }
                            let batch_len = batch_indices.len();
                            *cur_indices.write().unwrap() = batch_indices;
                            *cur_prepared.write().unwrap() =
                                (0..batch_len).map(|_| Mutex::new(None)).collect();
                            *cur_pub_done.write().unwrap() =
                                (0..batch_len).map(|_| Mutex::new(None)).collect();
                            work_next.store(0, Ordering::Release);
                            work_stop.store(false, Ordering::Release);
                            done_workers.store(0, Ordering::Release);

                            // 阶段 A：唤醒持久工作线程并发准备本批 staging
                            {
                                let mut g = phase_state.lock().unwrap();
                                *g = MicroBatchPhase::Prepare(epoch);
                                phase_cv.notify_all();
                            }
                            {
                                let mut g = done_mutex.lock().unwrap();
                                while done_workers.load(Ordering::Acquire) < worker_count {
                                    g = done_cv.wait(g).unwrap();
                                }
                            }

                            if let Some(e) = work_err.lock().unwrap().take() {
                                for slot in cur_prepared.write().unwrap().drain(..) {
                                    if let Some(item) = slot.into_inner().unwrap() {
                                        let _ = remove(&item.dest);
                                    }
                                }
                                batch_error = Some(e);
                                break;
                            }
                            if let Err(e) = opts.cancel.check() {
                                for slot in cur_prepared.write().unwrap().drain(..) {
                                    if let Some(item) = slot.into_inner().unwrap() {
                                        let _ = remove(&item.dest);
                                    }
                                }
                                batch_error = Some(e.stage("transfer"));
                                break;
                            }

                            // 阶段 B：组提交（Group Commit）—— 整批 BeforePublish 一次写入并仅刷盘 1 次
                            let bp_res = (|| -> Result<()> {
                                let prep_guard = cur_prepared.read().unwrap();
                                let mut locked_slots = Vec::with_capacity(prep_guard.len());
                                for slot in prep_guard.iter() {
                                    locked_slots.push(slot.lock().unwrap());
                                }
                                if let Some(cb) = ctx.on_before_publish_batch {
                                    let mut batch_refs: Vec<(
                                        &str,
                                        &str,
                                        &str,
                                        &PublishedFileProof,
                                    )> = Vec::with_capacity(locked_slots.len());
                                    for opt in &locked_slots {
                                        if let Some(item) = opt.as_ref()
                                            && let Some(proof) = item.proof.as_ref()
                                        {
                                            batch_refs.push((
                                                item.norm_rel.as_str(),
                                                item.rel_dir.as_str(),
                                                item.tmp_name.as_str(),
                                                proof,
                                            ));
                                        }
                                    }
                                    if !batch_refs.is_empty() {
                                        cb(&batch_refs)?;
                                    }
                                } else if let Some(cb) = ctx.on_before_publish {
                                    for opt in &locked_slots {
                                        if let Some(item) = opt.as_ref()
                                            && let Some(proof) = item.proof.as_ref()
                                        {
                                            cb(
                                                &item.norm_rel,
                                                &item.rel_dir,
                                                &item.tmp_name,
                                                proof,
                                            )?;
                                        }
                                    }
                                }
                                Ok(())
                            })();
                            if let Err(e) = bp_res {
                                for slot in cur_prepared.write().unwrap().drain(..) {
                                    if let Some(item) = slot.into_inner().unwrap() {
                                        let _ = remove(&item.dest);
                                    }
                                }
                                batch_error = Some(e.stage("transfer"));
                                break;
                            }

                            // 阶段 C：唤醒持久工作线程并发重命名 publish
                            work_next.store(0, Ordering::Release);
                            work_stop.store(false, Ordering::Release);
                            done_workers.store(0, Ordering::Release);
                            {
                                let mut g = phase_state.lock().unwrap();
                                *g = MicroBatchPhase::Publish(epoch);
                                phase_cv.notify_all();
                            }
                            {
                                let mut g = done_mutex.lock().unwrap();
                                while done_workers.load(Ordering::Acquire) < worker_count {
                                    g = done_cv.wait(g).unwrap();
                                }
                            }

                            // 清理本批尚未 publish 的残余 staging
                            for slot in cur_prepared.write().unwrap().drain(..) {
                                if let Some(unpub) = slot.into_inner().unwrap() {
                                    let _ = remove(&unpub.dest);
                                }
                            }

                            let mut done_items: Vec<PreparedStaging> =
                                Vec::with_capacity(batch_len);
                            for slot in cur_pub_done.write().unwrap().drain(..) {
                                if let Some(item) = slot.into_inner().unwrap() {
                                    done_items.push(item);
                                }
                            }

                            let pub_cb_res = (|| -> Result<()> {
                                if let Some(cb) = ctx.on_published_batch {
                                    let mut refs: Vec<(&str, &PublishedFileProof)> =
                                        Vec::with_capacity(done_items.len());
                                    for item in &done_items {
                                        if let Some(proof) = item.proof.as_ref() {
                                            refs.push((item.norm_rel.as_str(), proof));
                                        }
                                    }
                                    if !refs.is_empty() {
                                        cb(&refs)?;
                                    }
                                } else if let Some(cb) = ctx.on_published {
                                    for item in &done_items {
                                        if let Some(proof) = item.proof.as_ref() {
                                            cb(&item.norm_rel, proof)?;
                                        }
                                    }
                                }
                                Ok(())
                            })();

                            if let Some(e) = work_err.lock().unwrap().take() {
                                batch_error = Some(e);
                                break;
                            }
                            if let Err(e) = pub_cb_res {
                                batch_error = Some(e.stage("transfer"));
                                break;
                            }
                            if let Err(e) = opts.cancel.check() {
                                batch_error = Some(e.stage("transfer"));
                                break;
                            }

                            for item in done_items {
                                let pf = &planned_files[item.pf_idx];
                                total_counts.add_detailed(pf.meta.len, item.cloned, item.written);
                                total_cloned |= item.cloned > 0;
                                if is_hl_primary[item.pf_idx]
                                    && let Some(proof) = item.proof
                                {
                                    primary_proofs.insert(item.pf_idx, proof);
                                }
                            }
                        }
                    }

                    // 通知全部工作线程退出
                    {
                        let mut g = phase_state.lock().unwrap();
                        *g = MicroBatchPhase::Exit;
                        phase_cv.notify_all();
                    }
                    for j in joins {
                        if j.join().is_err() && batch_error.is_none() {
                            batch_error = Some(Error::new(
                                "INTERNAL_ERROR",
                                "transfer",
                                "批量传输工作线程异常",
                            ));
                        }
                    }
                });
                drop(slots);

                if let Some(e) = batch_error {
                    return Err(e);
                }
                (total_counts, total_cloned)
            };
            actual.merge(&file_counts);
            cloned_any |= file_cloned;

            // 在 PreserveInternal 策略下，为批量文件条目中的同组从属成员在目标侧重建硬链接，
            // 复用主文件句柄、目录句柄缓存与主文件证明，批量组提交 BeforePublish 与 Published。
            if opts.hardlink_policy == HardlinkPolicy::PreserveInternal {
                let hl_indices: Vec<usize> = planned_files
                    .iter()
                    .enumerate()
                    .filter_map(|(i, pf)| pf.hardlink_primary.map(|_| i))
                    .collect();
                if !hl_indices.is_empty() {
                    let need_proof = need_publish_proof(ctx);
                    let mut primary_handles: HashMap<usize, (File, Id)> = HashMap::new();
                    struct PendingHardlink {
                        pf_idx: usize,
                        primary_idx: usize,
                        norm_rel: String,
                        rel_dir: String,
                        proof: Option<PublishedFileProof>,
                    }
                    let mut pending_hls: Vec<PendingHardlink> =
                        Vec::with_capacity(hl_indices.len());

                    for &pf_idx in &hl_indices {
                        let pf = &planned_files[pf_idx];
                        let primary_idx = pf.hardlink_primary.unwrap();
                        opts.cancel.check().map_err(|e| e.stage("transfer"))?;
                        let src_parent = parent_key_of(&pf.src_segs)
                            .and_then(|k| src_dir_cache.get(&k))
                            .map(|f| f.as_ref())
                            .unwrap_or(src_chain.last());
                        let src_check = child(src_parent, pf.src_segs.last().unwrap(), None, true)
                            .map_err(|e| e.stage("transfer").at(&pf.dst_rel))?;
                        if inspect_meta_fast(&src_check, true)? != pf.meta {
                            return Err(super::changed(&pf.dst_rel).stage("transfer"));
                        }
                        drop(src_check);

                        let primary_dst_id = match primary_handles.entry(primary_idx) {
                            std::collections::hash_map::Entry::Occupied(entry) => {
                                &entry.into_mut().1
                            }
                            std::collections::hash_map::Entry::Vacant(entry) => {
                                let primary = &planned_files[primary_idx];
                                let p_dir = parent_key_of(&primary.dst_segs)
                                    .and_then(|k| dst_dir_cache.get(&k))
                                    .map(|f| f.as_ref())
                                    .unwrap_or(dst_chain.last());
                                let p_file =
                                    open_for_attributes(p_dir, primary.dst_segs.last().unwrap())
                                        .map_err(|e| e.stage("transfer").at(&pf.dst_rel))?;
                                reject_link(&p_file)
                                    .map_err(|e| e.stage("transfer").at(&pf.dst_rel))?;
                                let p_id = id(&p_file)?;
                                &entry.insert((p_file, p_id)).1
                            }
                        };
                        if *primary_dst_id == pf.meta.id {
                            return Err(unsafe_path("目标主文件与源文件共享身份，拒绝重建硬链接")
                                .stage("transfer")
                                .at(&pf.dst_rel));
                        }

                        let parent_key = parent_key_of(&pf.dst_segs);
                        let parent_owned;
                        let parent_dir = if let Some(cached) =
                            parent_key.as_deref().and_then(|k| dst_dir_cache.get(k))
                        {
                            cached.as_ref()
                        } else {
                            parent_owned = ensure_rel_parent_dir(
                                dst_chain.last(),
                                &pf.dst_segs,
                                ctx.pinned_dirs,
                            )
                            .map_err(|e| e.stage("transfer").at(&pf.dst_rel))?;
                            parent_owned.as_ref().unwrap_or(dst_chain.last())
                        };
                        let leaf_name = pf.dst_segs.last().unwrap();
                        let skip_absent = parent_key
                            .as_deref()
                            .is_some_and(|k| ctx.created_dst_dirs.is_some_and(|s| s.contains(k)));
                        if !skip_absent {
                            absent(parent_dir, leaf_name)
                                .map_err(|e| e.stage("transfer").at(&pf.dst_rel))?;
                        }

                        let norm_rel = pf.dst_segs.join("/");
                        let rel_dir = if pf.dst_segs.len() <= 1 {
                            String::new()
                        } else {
                            pf.dst_segs[..pf.dst_segs.len() - 1].join("/")
                        };

                        let proof = if need_proof {
                            let mut base = if let Some(cached) = primary_proofs.get(&primary_idx) {
                                cached.clone()
                            } else {
                                let primary = &planned_files[primary_idx];
                                let primary_read =
                                    open_rel_file(dst_chain.last(), &primary.dst_segs, true)
                                        .map_err(|e| e.stage("transfer").at(&pf.dst_rel))?;
                                let primary_basic = basic(&primary_read)?;
                                let sha256 = if primary.aligned == 0 {
                                    sha256_file_handle(&primary_read)?
                                } else {
                                    String::new()
                                };
                                let src_proof = (primary.aligned > 0).then(|| SourceFileProof {
                                    src_rel: primary.src_segs.join("/"),
                                    id: primary.meta.id.clone(),
                                    size: primary.meta.len,
                                    mtime: primary.meta.mtime,
                                    change_time: primary.meta.change,
                                });
                                let constructed = PublishedFileProof {
                                    id: primary_dst_id.clone(),
                                    size: u64::try_from(standard_info(&primary_read)?.EndOfFile)
                                        .unwrap_or(0),
                                    mtime: primary_basic.LastWriteTime,
                                    creation_time: primary_basic.CreationTime,
                                    change_time: None,
                                    sha256,
                                    source_proof: src_proof,
                                };
                                primary_proofs.insert(primary_idx, constructed.clone());
                                constructed
                            };
                            base.change_time = None;
                            Some(base)
                        } else {
                            None
                        };

                        pending_hls.push(PendingHardlink {
                            pf_idx,
                            primary_idx,
                            norm_rel,
                            rel_dir,
                            proof,
                        });
                    }

                    // 批量写入并刷盘全部硬链接的 BeforePublish（仅 1 次 sync_data）
                    if let Some(cb) = ctx.on_before_publish_batch {
                        let refs: Vec<(&str, &str, &str, &PublishedFileProof)> = pending_hls
                            .iter()
                            .filter_map(|h| {
                                h.proof
                                    .as_ref()
                                    .map(|p| (h.norm_rel.as_str(), h.rel_dir.as_str(), "", p))
                            })
                            .collect();
                        if !refs.is_empty() {
                            cb(&refs)?;
                        }
                    } else if let Some(cb) = ctx.on_before_publish {
                        for h in &pending_hls {
                            if let Some(p) = h.proof.as_ref() {
                                cb(&h.norm_rel, &h.rel_dir, "", p)?;
                            }
                        }
                    }

                    // 创建全部硬链接并核验身份
                    for h in &mut pending_hls {
                        opts.cancel.check().map_err(|e| e.stage("transfer"))?;
                        let pf = &planned_files[h.pf_idx];
                        let (primary_dst_file, primary_dst_id) =
                            primary_handles.get(&h.primary_idx).unwrap();
                        let parent_owned;
                        let parent_dir = if let Some(cached) =
                            parent_key_of(&pf.dst_segs).and_then(|k| dst_dir_cache.get(&k))
                        {
                            cached.as_ref()
                        } else {
                            parent_owned = ensure_rel_parent_dir(
                                dst_chain.last(),
                                &pf.dst_segs,
                                ctx.pinned_dirs,
                            )
                            .map_err(|e| e.stage("transfer").at(&pf.dst_rel))?;
                            parent_owned.as_ref().unwrap_or(dst_chain.last())
                        };
                        let leaf_name = pf.dst_segs.last().unwrap();
                        create_hardlink_relative(primary_dst_file, parent_dir, leaf_name)
                            .map_err(|e| e.stage("transfer").at(&pf.dst_rel))?;
                        let link_verify = open_readonly_verify(parent_dir, leaf_name)
                            .map_err(|e| e.stage("transfer").at(&pf.dst_rel))?;
                        let link_id = id(&link_verify)?;
                        if link_id != *primary_dst_id || link_id == pf.meta.id {
                            return Err(unsafe_path("批量重建的内部硬链接身份不匹配")
                                .stage("transfer")
                                .at(&pf.dst_rel));
                        }
                        if let Some(proof) = h.proof.as_mut() {
                            let post_basic = basic(&link_verify)?;
                            proof.change_time = Some(post_basic.ChangeTime);
                        }
                        actual.hardlinked += 1;
                    }

                    // 批量写入硬链接 Published 事件
                    if let Some(cb) = ctx.on_published_batch {
                        let refs: Vec<(&str, &PublishedFileProof)> = pending_hls
                            .iter()
                            .filter_map(|h| h.proof.as_ref().map(|p| (h.norm_rel.as_str(), p)))
                            .collect();
                        if !refs.is_empty() {
                            cb(&refs)?;
                        }
                    } else if let Some(cb) = ctx.on_published {
                        for h in &pending_hls {
                            if let Some(p) = h.proof.as_ref() {
                                cb(&h.norm_rel, p)?;
                            }
                        }
                    }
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
