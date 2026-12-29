use super::*;
use crate::storage::PublishedFileProof;
use crate::workspace::lifecycle::{RecoverItem, RecoverReport, WorkspaceStatus};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write as IoWrite};
use std::sync::Mutex;

pub(crate) const APPLY_INTENT_VERSION: u32 = 2;
pub(crate) const APPLY_INTENTS_DIR: &str = "apply-intents";

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum ApplyIntentState {
    Applying,
    Failed,
    Cancelled,
    RollingBack,
    Completed,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ApplyIntentEntry {
    pub rel_path: String,
    pub id: Id,
}

/// 已发布文件的完整所有权与内容完整性证明（不仅比对 FileId，还校验大小、时间戳与 SHA-256）。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ApplyFileProof {
    pub rel_path: String,
    pub id: Id,
    pub size: u64,
    pub mtime: i64,
    pub creation_time: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub change_time: Option<i64>,
    pub sha256: String,
}

/// 单个 staging 临时文件的所有权证明（绝不仅靠文件名前缀盲删）。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ApplyStagingProof {
    pub rel_dir: String,
    pub staging_name: String,
    pub target_rel: String,
    pub id: Id,
    pub creation_time: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_size: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_mtime: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_sha256: Option<String>,
}

/// 追加写持久化所有权日志事件（每行一条独立 JSON，用于真实进程强杀后的安全恢复）。
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "kebab-case")]
pub(crate) enum ApplyJournalEvent {
    DirExisting {
        rel_path: String,
        id: Id,
    },
    DirCreated {
        rel_path: String,
        id: Id,
    },
    StagingCreated {
        rel_dir: String,
        staging_name: String,
        target_rel: String,
        id: Id,
        creation_time: i64,
    },
    BeforePublish {
        rel_path: String,
        rel_dir: String,
        staging_name: String,
        id: Id,
        size: u64,
        mtime: i64,
        creation_time: i64,
        sha256: String,
    },
    Published {
        rel_path: String,
        id: Id,
        size: u64,
        mtime: i64,
        creation_time: i64,
        change_time: i64,
        sha256: String,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ApplyIntentRecord {
    pub version: u32,
    pub operation_id: String,
    pub project: String,
    pub target: PathBuf,
    pub target_id: Id,
    pub source_kind: String,
    pub source: Option<PathBuf>,
    pub snapshot: Option<String>,
    pub staging_prefix: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub journal_file: Option<String>,
    pub state: ApplyIntentState,
    pub target_head: String,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
    #[serde(default)]
    pub existing_dirs: Vec<ApplyIntentEntry>,
    #[serde(default)]
    pub created_dirs: Vec<ApplyIntentEntry>,
    #[serde(default)]
    pub created_files: Vec<ApplyIntentEntry>,
    #[serde(default)]
    pub file_proofs: Vec<ApplyFileProof>,
    #[serde(default)]
    pub planned_files: Vec<String>,
    pub last_error: Option<RecordError>,
}

#[derive(Debug, Default)]
pub(crate) struct ApplyIntentCleanupSummary {
    pub staging_removed: usize,
    pub files_removed: usize,
    pub dirs_removed: usize,
    pub skipped_items: usize,
    pub warnings: Vec<String>,
}

struct ApplyJournalWriter {
    file: Mutex<File>,
}

impl ApplyJournalWriter {
    fn create(intents_dir: &File, op_id: &str) -> Result<(Self, String)> {
        let fname = journal_file_name(op_id)?;
        let f = child(intents_dir, &fname, Some(false), false)?;
        Ok((
            Self {
                file: Mutex::new(f),
            },
            fname,
        ))
    }

    fn append(&self, ev: &ApplyJournalEvent, sync: bool) -> Result<()> {
        let line = serde_json::to_string(ev)
            .map_err(|_| unsafe_path("无法序列化 apply-intent 所有权日志"))?;
        let mut f = self
            .file
            .lock()
            .map_err(|_| Error::new("INTERNAL_ERROR", "transfer", "所有权日志锁异常"))?;
        f.write_all(line.as_bytes())?;
        f.write_all(b"\n")?;
        f.flush()?;
        if sync {
            f.sync_data()?;
        }
        Ok(())
    }
}

#[derive(Default)]
struct ReplayedApplyState {
    existing_dirs: HashMap<String, ApplyIntentEntry>,
    created_dirs: HashMap<String, ApplyIntentEntry>,
    staging_files: HashMap<(String, String), ApplyStagingProof>,
    published_files: HashMap<String, ApplyFileProof>,
    unproven_legacy_files: Vec<String>,
    warnings: Vec<String>,
}

fn intent_lock_key(op_id: &str) -> String {
    format!("apply-intent-{op_id}")
}

fn intent_file_name(op_id: &str) -> Result<String> {
    let fname = format!("{op_id}.json");
    name(&fname)?;
    Ok(fname)
}

fn journal_file_name(op_id: &str) -> Result<String> {
    let fname = format!("{op_id}.journal.jsonl");
    name(&fname)?;
    Ok(fname)
}

fn save_apply_intent(intents_dir: &File, rec: &ApplyIntentRecord, overwrite: bool) -> Result<()> {
    let target = intent_file_name(&rec.operation_id)?;
    let tmp = format!(".intent-{}.tmp", operation_id());
    let mut temp = child(intents_dir, &tmp, Some(false), false)?;
    let res = crate::workspace::write(&mut temp, rec).and_then(|_| {
        if overwrite {
            replace(&temp, intents_dir, &target)
        } else {
            publish(&temp, intents_dir, &target)
        }
    });
    if let Err(mut e) = res {
        if let Err(cleanup) = crate::storage::platform::remove(&temp) {
            e.message
                .push_str(&format!("，临时 apply-intent 清理失败 {cleanup}"));
        }
        return Err(e);
    }
    Ok(())
}

fn delete_apply_intent(intents_dir: &File, op_id: &str) -> Result<bool> {
    let jname = journal_file_name(op_id)?;
    match reopen_owned(intents_dir, &jname) {
        Ok(f) => {
            reject_link(&f)?;
            let _ = crate::storage::platform::remove(&f);
        }
        Err(e) if is_not_found(&e) => {}
        Err(e) => return Err(e),
    }
    let fname = intent_file_name(op_id)?;
    match reopen_owned(intents_dir, &fname) {
        Ok(f) => {
            reject_link(&f)?;
            crate::storage::platform::remove(&f)?;
            Ok(true)
        }
        Err(e) if is_not_found(&e) => Ok(false),
        Err(e) => Err(e),
    }
}

fn read_apply_intent(intents_dir: &File, filename: &str) -> Result<ApplyIntentRecord> {
    let f = child(intents_dir, filename, None, true)?;
    reject_link(&f)?;
    let rec: ApplyIntentRecord =
        serde_json::from_reader(f).map_err(|_| unsafe_path("apply-intent 记录损坏"))?;
    if rec.version != 1 && rec.version != APPLY_INTENT_VERSION {
        return Err(unsafe_path("不支持的 apply-intent 记录版本"));
    }
    let expected = intent_file_name(&rec.operation_id)?;
    if !expected.eq_ignore_ascii_case(filename) {
        return Err(unsafe_path("apply-intent 记录文件名与操作 ID 不匹配"));
    }
    if local(&rec.target)? != rec.target {
        return Err(unsafe_path("apply-intent 目标路径无效"));
    }
    Ok(rec)
}

fn replay_apply_state(
    intents_dir: Option<&File>,
    rec: &ApplyIntentRecord,
) -> Result<ReplayedApplyState> {
    let mut state = ReplayedApplyState::default();
    for d in &rec.existing_dirs {
        let norm = normalize_rel_path(&d.rel_path);
        if !norm.is_empty() {
            state.existing_dirs.insert(
                norm.to_ascii_lowercase(),
                ApplyIntentEntry {
                    rel_path: norm,
                    id: d.id.clone(),
                },
            );
        }
    }
    for d in &rec.created_dirs {
        let norm = normalize_rel_path(&d.rel_path);
        let key = norm.to_ascii_lowercase();
        if !norm.is_empty() && !state.existing_dirs.contains_key(&key) {
            state.created_dirs.insert(
                key,
                ApplyIntentEntry {
                    rel_path: norm,
                    id: d.id.clone(),
                },
            );
        }
    }
    for proof in &rec.file_proofs {
        let norm = normalize_rel_path(&proof.rel_path);
        if !norm.is_empty() {
            let mut p = proof.clone();
            p.rel_path = norm.clone();
            state.published_files.insert(norm.to_ascii_lowercase(), p);
        }
    }

    if let Some(dir_h) = intents_dir {
        let jname = match rec.journal_file.as_deref() {
            Some(j) => {
                name(j)?;
                j.to_owned()
            }
            None => journal_file_name(&rec.operation_id)?,
        };
        match child(dir_h, &jname, None, true) {
            Ok(jf) => {
                reject_link(&jf)?;
                let mut reader = BufReader::new(jf);
                let mut line = String::new();
                let mut line_no = 0usize;
                loop {
                    line.clear();
                    let n = reader.read_line(&mut line)?;
                    if n == 0 {
                        break;
                    }
                    line_no += 1;
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let ev = match serde_json::from_str::<ApplyJournalEvent>(trimmed) {
                        Ok(e) => e,
                        Err(_) => {
                            state.warnings.push(format!(
                                "所有权日志第 {line_no} 行不完整（可能发生于强杀写入瞬间），已保守跳过该未提交条目"
                            ));
                            continue;
                        }
                    };
                    match ev {
                        ApplyJournalEvent::DirExisting { rel_path, id } => {
                            let norm = normalize_rel_path(&rel_path);
                            if !norm.is_empty() {
                                let key = norm.to_ascii_lowercase();
                                state.created_dirs.remove(&key);
                                state
                                    .existing_dirs
                                    .insert(key, ApplyIntentEntry { rel_path: norm, id });
                            }
                        }
                        ApplyJournalEvent::DirCreated { rel_path, id } => {
                            let norm = normalize_rel_path(&rel_path);
                            let key = norm.to_ascii_lowercase();
                            if !norm.is_empty() && !state.existing_dirs.contains_key(&key) {
                                state
                                    .created_dirs
                                    .insert(key, ApplyIntentEntry { rel_path: norm, id });
                            }
                        }
                        ApplyJournalEvent::StagingCreated {
                            rel_dir,
                            staging_name,
                            target_rel,
                            id,
                            creation_time,
                        } => {
                            let norm_dir = normalize_rel_path(&rel_dir);
                            let key = (
                                norm_dir.to_ascii_lowercase(),
                                staging_name.to_ascii_lowercase(),
                            );
                            state.staging_files.entry(key).or_insert(ApplyStagingProof {
                                rel_dir: norm_dir,
                                staging_name,
                                target_rel: normalize_rel_path(&target_rel),
                                id,
                                creation_time,
                                expected_size: None,
                                expected_mtime: None,
                                expected_sha256: None,
                            });
                        }
                        ApplyJournalEvent::BeforePublish {
                            rel_path,
                            rel_dir,
                            staging_name,
                            id,
                            size,
                            mtime,
                            creation_time,
                            sha256,
                        } => {
                            let norm_rel = normalize_rel_path(&rel_path);
                            let norm_dir = normalize_rel_path(&rel_dir);
                            if !staging_name.is_empty() {
                                let skey = (
                                    norm_dir.to_ascii_lowercase(),
                                    staging_name.to_ascii_lowercase(),
                                );
                                state
                                    .staging_files
                                    .entry(skey)
                                    .and_modify(|s| {
                                        s.expected_size = Some(size);
                                        s.expected_mtime = Some(mtime);
                                        s.expected_sha256 = Some(sha256.clone());
                                    })
                                    .or_insert(ApplyStagingProof {
                                        rel_dir: norm_dir,
                                        staging_name,
                                        target_rel: norm_rel.clone(),
                                        id: id.clone(),
                                        creation_time,
                                        expected_size: Some(size),
                                        expected_mtime: Some(mtime),
                                        expected_sha256: Some(sha256.clone()),
                                    });
                            }
                            if !norm_rel.is_empty() {
                                state
                                    .published_files
                                    .entry(norm_rel.to_ascii_lowercase())
                                    .or_insert(ApplyFileProof {
                                        rel_path: norm_rel,
                                        id,
                                        size,
                                        mtime,
                                        creation_time,
                                        change_time: None,
                                        sha256,
                                    });
                            }
                        }
                        ApplyJournalEvent::Published {
                            rel_path,
                            id,
                            size,
                            mtime,
                            creation_time,
                            change_time,
                            sha256,
                        } => {
                            let norm_rel = normalize_rel_path(&rel_path);
                            if !norm_rel.is_empty() {
                                state.published_files.insert(
                                    norm_rel.to_ascii_lowercase(),
                                    ApplyFileProof {
                                        rel_path: norm_rel,
                                        id,
                                        size,
                                        mtime,
                                        creation_time,
                                        change_time: Some(change_time),
                                        sha256,
                                    },
                                );
                            }
                        }
                    }
                }
            }
            Err(e) if is_not_found(&e) => {}
            Err(e) => return Err(e.at(&jname)),
        }
    }

    // 兼容旧版 v1 记录：缺少内容摘要证明的 created_files 无法证明未被用户修改，必须保守保留
    for legacy in &rec.created_files {
        let norm = normalize_rel_path(&legacy.rel_path);
        if !norm.is_empty()
            && !state
                .published_files
                .contains_key(&norm.to_ascii_lowercase())
        {
            state.unproven_legacy_files.push(norm);
        }
    }
    Ok(state)
}

fn open_rel_handle(root: &File, rel: &str, for_delete: bool) -> Result<Option<File>> {
    let norm = normalize_rel_path(rel);
    if norm.is_empty() {
        return Ok(None);
    }
    relative(&norm)?;
    let parts: Vec<&str> = norm.split('/').collect();
    let mut cur: Option<File> = None;
    for (idx, seg) in parts.iter().enumerate() {
        let parent_ref = cur.as_ref().unwrap_or(root);
        let is_last = idx + 1 == parts.len();
        let next = if is_last && for_delete {
            reopen_owned(parent_ref, seg)
        } else {
            child(parent_ref, seg, None, false)
        };
        match next {
            Ok(f) => {
                reject_link(&f)?;
                cur = Some(f);
            }
            Err(e) if is_not_found(&e) => return Ok(None),
            Err(e) => return Err(e.at(rel)),
        }
    }
    Ok(cur)
}

/// 打开相对路径下的普通文件用于恢复核验与删除：
/// - 正式恢复（`exclusive = true`）使用 `reopen_owned_exclusive`（`share = 0`），消除核验与删除之间的并发写入 TOCTOU；
/// - 预览（`exclusive = false`）使用只读非链接句柄核验。
fn open_rel_file_for_verified_cleanup(
    root: &File,
    rel: &str,
    exclusive: bool,
) -> Result<Option<File>> {
    let norm = normalize_rel_path(rel);
    if norm.is_empty() {
        return Ok(None);
    }
    relative(&norm)?;
    let parts: Vec<&str> = norm.split('/').collect();
    let mut cur: Option<File> = None;
    for (idx, seg) in parts.iter().enumerate() {
        let parent_ref = cur.as_ref().unwrap_or(root);
        let is_last = idx + 1 == parts.len();
        let next = if is_last {
            if exclusive {
                reopen_owned_exclusive(parent_ref, seg)
            } else {
                child(parent_ref, seg, None, true)
            }
        } else {
            child(parent_ref, seg, None, false)
        };
        match next {
            Ok(f) => {
                reject_link(&f)?;
                cur = Some(f);
            }
            Err(e) if is_not_found(&e) => return Ok(None),
            Err(e) => return Err(e.at(rel)),
        }
    }
    Ok(cur)
}

fn verify_dir_matches_proof(
    root: &File,
    target_id: &Id,
    rel_dir: &str,
    replayed: &ReplayedApplyState,
) -> Result<Option<File>> {
    let norm = normalize_rel_path(rel_dir);
    if norm.is_empty() {
        if id(root)? != *target_id {
            return Err(unsafe_path("目标工作树根目录身份已变化"));
        }
        return Ok(None);
    }
    let key = norm.to_ascii_lowercase();
    let expected_id = replayed
        .existing_dirs
        .get(&key)
        .or_else(|| replayed.created_dirs.get(&key))
        .map(|e| &e.id)
        .ok_or_else(|| unsafe_path("staging 所在目录缺少所有权记录").at(&norm))?;
    let Some(dir_h) = open_rel_handle(root, &norm, false)? else {
        return Ok(None);
    };
    if !dir_h.metadata()?.is_dir() {
        return Err(unsafe_path("staging 所在目录已被非目录对象占用").at(&norm));
    }
    if id(&dir_h)? != *expected_id {
        return Err(unsafe_path("staging 所在目录身份已变化").at(&norm));
    }
    Ok(Some(dir_h))
}

fn verify_file_matches_proof(
    f: &File,
    proof: &ApplyFileProof,
) -> Result<std::result::Result<(), String>> {
    if is_link(f)? || !f.metadata()?.is_file() {
        return Ok(Err("路径已不再是普通文件".into()));
    }
    if id(f)? != proof.id {
        return Ok(Err(
            "文件对象身份（FileId）与记录不一致（可能已被替换）".into()
        ));
    }
    let meta = f.metadata()?;
    if meta.len() != proof.size {
        return Ok(Err(format!(
            "文件大小已变化（记录 {} B，当前 {} B）",
            proof.size,
            meta.len()
        )));
    }
    let b = basic(f)?;
    if b.CreationTime != proof.creation_time {
        return Ok(Err("文件创建时间与本次写入记录不一致".into()));
    }
    if b.LastWriteTime != proof.mtime {
        return Ok(Err(
            "文件修改时间与本次写入记录不一致（可能已被用户编辑）".into()
        ));
    }
    // 仅当文件硬链接数为 1 且记录了发布后 ChangeTime 时校验 ChangeTime（多硬链接重建同组别名会合法更新 ChangeTime）
    if let Some(expected_ct) = proof.change_time
        && inspect_with_hardlinks(f, true).is_ok_and(|m| m.nlinks == 1)
        && b.ChangeTime != expected_ct
    {
        return Ok(Err(
            "文件 ChangeTime 与发布记录不一致（可能已被修改元数据或覆盖）".into(),
        ));
    }
    if proof.sha256.is_empty() {
        return Ok(Err("缺少内容 SHA-256 摘要证明".into()));
    }
    let actual_hash = sha256_file_handle(f)?;
    if !actual_hash.eq_ignore_ascii_case(&proof.sha256) {
        return Ok(Err(
            "文件内容 SHA-256 摘要与本次写入记录不一致（已被用户修改）".into(),
        ));
    }
    Ok(Ok(()))
}

/// 严格按持久化所有权证明回滚一次 External Apply 操作：
/// 1. 仅在目标工作树根目录身份与 `target_id` 严格一致时操作；
/// 2. 必须成功获取当前目标 Git 保护集合（HEAD/Index/staged），失败时拒绝删除任何文件或目录；
/// 3. 仅清理持久化所有权日志中具备精确 `(父目录Id, staging名, 文件Id, CreationTime, 可选内容摘要)` 证明的 staging 文件，绝不仅凭文件名前缀删除；
/// 4. 仅删除在独占句柄下通过 `Id + size + mtime + creation_time + ChangeTime + SHA-256` 全部核验且未受 Git 保护的已发布文件；
/// 5. 仅删除本次新建（绝非 `existing_dirs`）、身份匹配、未受 Git 保护且当前为空的目录；
/// 6. 任何无法证明所有权或未被用户修改的条目均必须保留。
pub(crate) fn rollback_apply_intent(
    intents_dir: Option<&File>,
    rec: &ApplyIntentRecord,
    dry_run: bool,
    cancel: &CancelToken,
) -> Result<ApplyIntentCleanupSummary> {
    cancel.check()?;
    let mut summary = ApplyIntentCleanupSummary::default();

    let target_chain = match Chain::open(&rec.target) {
        Ok(c) => c,
        Err(e) if is_not_found(&e) => {
            summary
                .warnings
                .push("目标外部工作树目录已不存在，仅清理失效的 apply-intent 记录".into());
            return Ok(summary);
        }
        Err(e) => return Err(e.at(&rec.target)),
    };
    if id(target_chain.last())? != rec.target_id {
        return Err(unsafe_path(
            "目标外部工作树目录身份与 apply-intent 记录不符，拒绝执行恢复清理",
        )
        .at(&rec.target));
    }

    // 严禁 unwrap_or_default()：无法获取当前 Git 保护集合时，禁止删除任何文件或目录，避免误删受保护文件。
    let current_protected = capture_target_git_protection(&rec.target)
        .map_err(|e| {
            Error::new(
                "RECOVERY_UNSAFE",
                "recover",
                format!(
                    "无法获取目标工作树当前 Git 保护集合，为防止误删受保护文件已中止恢复清理：{}",
                    e.message
                ),
            )
            .at(&rec.target)
        })?
        .protected;

    let replayed = replay_apply_state(intents_dir, rec)?;
    summary.warnings.extend(replayed.warnings.clone());

    for unproven in &replayed.unproven_legacy_files {
        summary.skipped_items += 1;
        summary.warnings.push(format!(
            "文件 {unproven} 缺少内容完整性摘要证明（旧格式记录），恢复时保守保留"
        ));
    }

    // 1) 仅清理具备持久化所有权证明的 staging 文件（绝不按文件名前缀盲扫删除）
    let mut staging_entries: Vec<&ApplyStagingProof> = replayed.staging_files.values().collect();
    staging_entries.sort_by(|a, b| {
        a.rel_dir
            .cmp(&b.rel_dir)
            .then_with(|| a.staging_name.cmp(&b.staging_name))
    });
    for entry in staging_entries {
        cancel.check()?;
        let staging_rel = if entry.rel_dir.is_empty() {
            entry.staging_name.clone()
        } else {
            format!("{}/{}", entry.rel_dir, entry.staging_name)
        };
        if conflicts_with_tracked(&staging_rel, &current_protected) {
            summary.skipped_items += 1;
            summary.warnings.push(format!(
                "staging 条目 {staging_rel} 位于 Git 保护集合中，恢复时保留"
            ));
            continue;
        }
        let parent_owned = match verify_dir_matches_proof(
            target_chain.last(),
            &rec.target_id,
            &entry.rel_dir,
            &replayed,
        ) {
            Ok(dir_opt) => dir_opt,
            Err(e) => {
                summary.skipped_items += 1;
                summary.warnings.push(format!(
                    "无法核验 staging 条目 {staging_rel} 的父目录所有权，已保留：{}",
                    e.message
                ));
                continue;
            }
        };
        if !entry.rel_dir.is_empty() && parent_owned.is_none() {
            continue;
        }
        let parent_ref = parent_owned.as_ref().unwrap_or(target_chain.last());
        let opened = if dry_run {
            child(parent_ref, &entry.staging_name, None, true)
        } else {
            reopen_owned_exclusive(parent_ref, &entry.staging_name)
        };
        let f = match opened {
            Ok(f) => f,
            Err(e) if is_not_found(&e) => continue,
            Err(e) => {
                summary.skipped_items += 1;
                summary.warnings.push(format!(
                    "无法独占打开 staging 文件 {staging_rel} 进行核验，已保留：{}",
                    e.message
                ));
                continue;
            }
        };
        if is_link(&f)? || !f.metadata()?.is_file() {
            summary.skipped_items += 1;
            summary.warnings.push(format!(
                "staging 条目 {staging_rel} 类型或链接异常，恢复时保留"
            ));
            continue;
        }
        if id(&f)? != entry.id {
            summary.skipped_items += 1;
            summary.warnings.push(format!(
                "staging 文件 {staging_rel} 的对象身份与所有权日志不符，恢复时保留"
            ));
            continue;
        }
        let b = basic(&f)?;
        if b.CreationTime != entry.creation_time {
            summary.skipped_items += 1;
            summary.warnings.push(format!(
                "staging 文件 {staging_rel} 的创建时间与所有权日志不符，恢复时保留"
            ));
            continue;
        }
        if let Some(expected_sha) = entry.expected_sha256.as_deref() {
            let size_ok = entry
                .expected_size
                .is_none_or(|sz| f.metadata().is_ok_and(|m| m.len() == sz));
            let mtime_ok = entry.expected_mtime.is_none_or(|mt| b.LastWriteTime == mt);
            let hash_ok =
                sha256_file_handle(&f).is_ok_and(|h| h.eq_ignore_ascii_case(expected_sha));
            if !size_ok || !mtime_ok || !hash_ok {
                summary.skipped_items += 1;
                summary.warnings.push(format!(
                    "staging 文件 {staging_rel} 内容或元数据与写入记录不符，恢复时保留"
                ));
                continue;
            }
        }
        if !dry_run {
            crate::storage::platform::remove(&f)?;
        }
        summary.staging_removed += 1;
    }

    // 2) 仅清理通过独占句柄 + 完整身份与内容 SHA-256 证明确认未被用户修改、且未受 Git 保护的已发布文件
    let mut published_entries: Vec<&ApplyFileProof> = replayed.published_files.values().collect();
    published_entries.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
    for entry in published_entries {
        cancel.check()?;
        let norm = normalize_rel_path(&entry.rel_path);
        if norm.is_empty() {
            continue;
        }
        if conflicts_with_tracked(&norm, &current_protected) {
            summary.skipped_items += 1;
            summary.warnings.push(format!(
                "文件 {norm} 现已处于目标 HEAD/Index 保护集合中，恢复时保留"
            ));
            continue;
        }
        match open_rel_file_for_verified_cleanup(target_chain.last(), &norm, !dry_run) {
            Ok(Some(f)) => match verify_file_matches_proof(&f, entry)? {
                Ok(()) => {
                    if !dry_run {
                        crate::storage::platform::remove(&f)?;
                    }
                    summary.files_removed += 1;
                }
                Err(reason) => {
                    summary.skipped_items += 1;
                    summary
                        .warnings
                        .push(format!("文件 {norm} {reason}，恢复时保留"));
                }
            },
            Ok(None) => {}
            Err(e) => {
                summary.skipped_items += 1;
                summary.warnings.push(format!(
                    "无法独占核验文件 {norm}（可能正被占用或无权限），恢复时保留：{}",
                    e.message
                ));
            }
        }
    }

    // 3) 按深度从深到浅清理本次新建且当前为空、身份匹配的目录（绝不删除 existing_dirs 或受保护路径）
    let mut dirs_by_depth: Vec<&ApplyIntentEntry> = replayed.created_dirs.values().collect();
    dirs_by_depth.sort_by(|a, b| {
        let da = a.rel_path.matches('/').count();
        let db = b.rel_path.matches('/').count();
        db.cmp(&da).then_with(|| b.rel_path.cmp(&a.rel_path))
    });
    for entry in dirs_by_depth {
        cancel.check()?;
        let norm = normalize_rel_path(&entry.rel_path);
        if norm.is_empty()
            || replayed
                .existing_dirs
                .contains_key(&norm.to_ascii_lowercase())
        {
            continue;
        }
        if conflicts_with_tracked(&norm, &current_protected) {
            summary.skipped_items += 1;
            summary.warnings.push(format!(
                "新建目录 {norm} 与当前 Git 保护路径存在关联，恢复时保留"
            ));
            continue;
        }
        match open_rel_handle(target_chain.last(), &norm, !dry_run) {
            Ok(Some(d)) => {
                if !d.metadata()?.is_dir() {
                    summary.skipped_items += 1;
                    continue;
                }
                if id(&d)? != entry.id {
                    summary.skipped_items += 1;
                    summary
                        .warnings
                        .push(format!("新建目录 {norm} 身份已变化，恢复时保留"));
                    continue;
                }
                let children = names(&d, cancel)?;
                if !dry_run {
                    if !children.is_empty() {
                        summary.skipped_items += 1;
                        summary.warnings.push(format!(
                            "新建目录 {norm} 仍包含其他文件或子目录，恢复时保留"
                        ));
                        continue;
                    }
                    crate::storage::platform::remove(&d)?;
                }
                summary.dirs_removed += 1;
            }
            Ok(None) => {}
            Err(e) => {
                summary.skipped_items += 1;
                summary.warnings.push(format!(
                    "无法安全校验新建目录 {norm}，已保留：{}",
                    e.message
                ));
            }
        }
    }

    Ok(summary)
}

/// 由 `workspace recover` 调用：扫描并恢复 `<mgmt.root>/apply-intents/*.json` 中残留的中断外部应用记录。
pub(in crate::workspace) fn recover_apply_intents(
    root: &Path,
    volume: &str,
    project_filter: Option<&str>,
    dry_run: bool,
    cancel: &CancelToken,
    report: &mut RecoverReport,
    errors: &mut Vec<Error>,
) -> Result<()> {
    let intents_path = root.join(APPLY_INTENTS_DIR);
    let intents_chain = match same(&intents_path, volume) {
        Ok(c) => c,
        Err(e) if is_not_found(&e) => return Ok(()),
        Err(e) => return Err(e),
    };
    let mut files = names(intents_chain.last(), cancel)?;
    files.sort();
    for filename in files {
        cancel.check()?;
        if !filename.ends_with(".json") {
            continue;
        }
        let rec_path = intents_path.join(&filename);
        let rec = match read_apply_intent(intents_chain.last(), &filename) {
            Ok(r) => r,
            Err(e) => {
                errors.push(e.stage("recover").at(&rec_path));
                continue;
            }
        };
        if let Some(filter) = project_filter
            && rec.project != filter
        {
            continue;
        }
        report.scanned += 1;

        let lock_key = intent_lock_key(&rec.operation_id);
        let Some(_lock) = WorkspaceLock::try_acquire(&lock_key)? else {
            report.skipped += 1;
            report.items.push(RecoverItem {
                workspace_id: rec.operation_id.clone(),
                name: format!("apply-intent:{}", rec.operation_id),
                path: rec.target.clone(),
                status: WorkspaceStatus::InProgress,
                action: "skipped",
                directory_removed: false,
                git_unregistered: false,
                branch_deleted: None,
                record_removed: false,
                reason: Some("外部状态应用操作正在进行中，已跳过".into()),
                warnings: vec![],
                error: None,
            });
            continue;
        };

        // 持锁后复查一次记录，避免并发刚完成删除
        let fresh = match read_apply_intent(intents_chain.last(), &filename) {
            Ok(r) => r,
            Err(e) if is_not_found(&e) => continue,
            Err(e) => {
                errors.push(e.stage("recover").at(&rec_path));
                continue;
            }
        };

        if dry_run {
            match rollback_apply_intent(Some(intents_chain.last()), &fresh, true, cancel) {
                Ok(summary) => {
                    report.recovered += 1;
                    report.items.push(RecoverItem {
                        workspace_id: fresh.operation_id.clone(),
                        name: format!("apply-intent:{}", fresh.operation_id),
                        path: fresh.target.clone(),
                        status: WorkspaceStatus::Incomplete,
                        action: "plan",
                        directory_removed: false,
                        git_unregistered: false,
                        branch_deleted: None,
                        record_removed: true,
                        reason: Some(format!(
                            "计划恢复中断的外部应用（待清理 staging {} 个、文件 {} 个、新建空目录 {} 个）",
                            summary.staging_removed, summary.files_removed, summary.dirs_removed
                        )),
                        warnings: summary.warnings,
                        error: None,
                    });
                }
                Err(e) => {
                    report.skipped += 1;
                    let status = if e.code == "PATH_UNSAFE" {
                        WorkspaceStatus::IdentityMismatch
                    } else {
                        WorkspaceStatus::Incomplete
                    };
                    report.items.push(RecoverItem {
                        workspace_id: fresh.operation_id.clone(),
                        name: format!("apply-intent:{}", fresh.operation_id),
                        path: fresh.target.clone(),
                        status,
                        action: "skipped",
                        directory_removed: false,
                        git_unregistered: false,
                        branch_deleted: None,
                        record_removed: false,
                        reason: Some(e.message),
                        warnings: vec![],
                        error: None,
                    });
                }
            }
            continue;
        }

        let mut updating = fresh.clone();
        updating.state = ApplyIntentState::RollingBack;
        updating.updated_at_ms = now_ms();
        let _ = save_apply_intent(intents_chain.last(), &updating, true);

        match rollback_apply_intent(Some(intents_chain.last()), &updating, false, cancel) {
            Ok(summary) => {
                let rec_removed =
                    delete_apply_intent(intents_chain.last(), &updating.operation_id)?;
                report.recovered += 1;
                report.items.push(RecoverItem {
                    workspace_id: updating.operation_id.clone(),
                    name: format!("apply-intent:{}", updating.operation_id),
                    path: updating.target.clone(),
                    status: WorkspaceStatus::Incomplete,
                    action: "recovered",
                    directory_removed: false,
                    git_unregistered: false,
                    branch_deleted: None,
                    record_removed: rec_removed,
                    reason: Some(format!(
                        "已恢复中断的外部应用（清理 staging {} 个、文件 {} 个、新建空目录 {} 个，跳过保留 {} 项）",
                        summary.staging_removed,
                        summary.files_removed,
                        summary.dirs_removed,
                        summary.skipped_items
                    )),
                    warnings: summary.warnings,
                    error: None,
                });
            }
            Err(e) if e.code == "PATH_UNSAFE" || e.code == "RECOVERY_UNSAFE" => {
                report.skipped += 1;
                let status = if e.code == "PATH_UNSAFE" {
                    WorkspaceStatus::IdentityMismatch
                } else {
                    WorkspaceStatus::Incomplete
                };
                report.items.push(RecoverItem {
                    workspace_id: updating.operation_id.clone(),
                    name: format!("apply-intent:{}", updating.operation_id),
                    path: updating.target.clone(),
                    status,
                    action: "skipped",
                    directory_removed: false,
                    git_unregistered: false,
                    branch_deleted: None,
                    record_removed: false,
                    reason: Some(e.message),
                    warnings: vec![],
                    error: None,
                });
            }
            Err(e) => {
                report.failed += 1;
                errors.push(e.clone());
                report.items.push(RecoverItem {
                    workspace_id: updating.operation_id.clone(),
                    name: format!("apply-intent:{}", updating.operation_id),
                    path: updating.target.clone(),
                    status: WorkspaceStatus::Incomplete,
                    action: "failed",
                    directory_removed: false,
                    git_unregistered: false,
                    branch_deleted: None,
                    record_removed: false,
                    reason: Some(e.message.clone()),
                    warnings: vec![],
                    error: Some(e),
                });
            }
        }
    }
    Ok(())
}

/// 向外部工具（如 T3 Code）已创建的同卷 Git Worktree 安全应用状态（支持来源目录或 Snapshot）。
pub fn apply_state_to_worktree(
    engine: &Engine,
    opts: &ExternalApplyOptions,
) -> Result<ExternalApplyReport> {
    if opts.dry_run {
        return apply_state_to_worktree_inner(engine, opts);
    }
    let collector = crate::stats::OperationCollector::start("workspace.apply");
    let res = apply_state_to_worktree_inner(engine, opts);
    collector.finish_result(&res, |c, rep| {
        c.set_operation_id(rep.operation_id.clone());
        if let Ok(key) = super::super::resolve_project_key(&rep.worktree) {
            c.set_project_key(key);
        }
        if let Ok(ws_id) = super::super::external_worktree_id(&rep.worktree) {
            c.set_workspace_id(ws_id);
        }
        c.set_sample_volume_path(&rep.worktree, false);
        c.set_clone_flags(Some(rep.clone_supported), rep.clone_verified);
        c.set_operation_stats(&rep.stats);
    });
    res
}

fn apply_state_to_worktree_inner(
    engine: &Engine,
    opts: &ExternalApplyOptions,
) -> Result<ExternalApplyReport> {
    let layout_fn = |main: &Path| -> Result<Initialization> {
        let mut mgmt = layout(main, None)?;
        if !opts.dry_run {
            let _root = initialize(&mut mgmt)?;
        }
        Ok(mgmt)
    };
    apply_state_to_worktree_with_layout(engine, opts, layout_fn)
}

pub(super) fn apply_state_to_worktree_with_layout(
    engine: &Engine,
    opts: &ExternalApplyOptions,
    resolve_mgmt: impl FnOnce(&Path) -> Result<Initialization>,
) -> Result<ExternalApplyReport> {
    opts.cancel.check()?;
    let total_start = Instant::now();
    let op_id = operation_id();
    let (wt_path, wt_chain) = resolve_external_worktree_path(&opts.worktree)?;
    let _target_lease = source_lease(&wt_path, opts.dry_run)?;
    let _intent_lock = if !opts.dry_run {
        Some(
            WorkspaceLock::try_acquire(&intent_lock_key(&op_id))?
                .ok_or_else(|| Error::new("WORKSPACE_IN_USE", "lock", "外部应用操作锁冲突"))?,
        )
    } else {
        None
    };
    let wt_id = id(wt_chain.last())?;
    let wt_caps = capabilities(wt_chain.last())?;
    let clone_supported = wt_caps.can_clone();
    let wt_vol = wt_caps.volume;
    if !opts.allow_copy {
        // 严格模式仍须确认卷支持块克隆；若 allow_copy=true，允许在非 ReFS 卷上显式回退复制（例如 NTFS 测试与显式降级）。
        let _ = volume_of(&wt_path)?;
    }
    let repo_ref = RepoRef::load(&wt_path)?;
    same(&repo_ref.main, &wt_vol)?;
    if id(Chain::open(&repo_ref.path)?.last())? != wt_id {
        return Err(unsafe_path("目标必须指向 Git 工作树根目录"));
    }

    if opts.source.is_some() == opts.snapshot.is_some() {
        return Err(invalid("必须且只能指定 --source 或 --snapshot 其中之一"));
    }

    let target_protection_before = capture_target_git_protection(&wt_path)?;
    let staging_prefix = format!(".yugfs-b-{op_id}-");

    let mut timings = StageTimings::default();
    let mut counts = Counts::default();
    let mut skip_reasons = vec![];
    let mut warnings = vec![];

    if let Some(snap_target) = &opts.snapshot {
        let mgmt = resolve_mgmt(&repo_ref.main)?;
        let verify_start = Instant::now();
        let resolved = snapshot::resolve_and_lock_snapshot(
            &mgmt,
            Some(&repo_ref.key),
            snap_target,
            opts.verify_mode,
            &opts.cancel,
        )?;
        timings.verify_ms = verify_start.elapsed().as_millis();
        warnings.extend(resolved.warnings.clone());
        let snap_id = resolved.manifest.snapshot_id.clone();

        // 外部已有 Worktree 已包含 Git 跟踪源码：顶层仅排除敏感与与受保护文件直接冲突的条目；
        // 对目录（含已存在目录及包含跟踪文件的目录如 src/）交由 transfer_rel_entries_with_tracking 逐项安全深入，
        // 严格保护 HEAD/Index/暂存/用户已有文件，同时允许继承其中尚不存在的非跟踪/忽略文件。
        let scan_start = Instant::now();
        let snap_tree = resolved.manifest.path.join("tree");
        let tree_chain = Chain::open(&snap_tree)?;
        let mut candidates = vec![];
        for entry in names(tree_chain.last(), &opts.cancel)? {
            opts.cancel.check()?;
            let norm = normalize_rel_path(&entry);
            if norm.is_empty() {
                continue;
            }
            if excluded_extra(Path::new(&norm)) {
                record_skip_reason(&mut skip_reasons, "sensitive-file", &norm);
                continue;
            }
            candidates.push(norm);
        }
        candidates.sort();
        timings.scan_ms = scan_start.elapsed().as_millis();

        let storage_start = Instant::now();
        let original: BTreeSet<String> = resolved
            .manifest
            .file_semantics
            .original_readonly_paths
            .iter()
            .map(|p| normalize_rel_path(p).to_ascii_lowercase())
            .collect();

        let applied = execute_tracked_external_apply(
            engine,
            &mgmt,
            &repo_ref.key,
            &op_id,
            &wt_path,
            &wt_id,
            "snapshot",
            None,
            Some(snap_id.clone()),
            &staging_prefix,
            &target_protection_before,
            &snap_tree,
            &candidates,
            Conflict::SkipExisting(Some(&original)),
            opts,
            &mut counts,
            &mut skip_reasons,
            &mut warnings,
            |cancel| {
                resolved.check_unchanged(cancel)?;
                verify_target_protection_unchanged(&wt_path, &target_protection_before)
            },
        )?;

        timings.storage_ms = storage_start.elapsed().as_millis();
        timings.total_ms = total_start.elapsed().as_millis();
        let cloned_bytes = counts.cloned_bytes;
        let copied_bytes = counts.written_bytes;
        return Ok(ExternalApplyReport {
            operation_id: op_id,
            worktree: wt_path.clone(),
            requested_worktree: opts.worktree.clone(),
            source_kind: "snapshot",
            snapshot_id: Some(snap_id),
            dry_run: opts.dry_run,
            clone_supported,
            clone_verified: (!opts.dry_run).then_some(cloned_bytes > 0),
            cloned_bytes,
            copied_bytes,
            applied_entries: applied,
            stats: OperationStats {
                source_path: Some(resolved.manifest.path.clone()),
                target_path: Some(wt_path),
                workspace_id: None,
                requested_strategy: "external-worktree-snapshot".into(),
                actual_strategy: "external-worktree-snapshot".into(),
                scanned_files: candidates.len() as u64,
                counts,
                timings,
                skip_reasons,
                fallback_reasons: vec![],
            },
            warnings,
        });
    }

    let src_root = local(opts.source.as_ref().unwrap())?;
    same(&src_root, &wt_vol)?;
    if overlaps(&src_root, &wt_path) {
        return Err(unsafe_path("来源路径与目标外部工作树重叠"));
    }

    let scan_start = Instant::now();
    let _source_lease = source_lease(&src_root, opts.dry_run)?;
    let source_repo = RepoRef::load(&src_root)?;
    if id(Chain::open(&source_repo.path)?.last())? != id(Chain::open(&src_root)?.last())? {
        return Err(unsafe_path("来源必须指向工作树根目录"));
    }
    let src_status = git::preflight_detailed_status(&src_root)?;
    let mut candidates = vec![];
    if opts.include_untracked {
        for f in &src_status.untracked {
            let norm = normalize_rel_path(f);
            if excluded_extra(Path::new(&norm)) {
                record_skip_reason(&mut skip_reasons, "sensitive-file", &norm);
            } else if conflicts_with_tracked(&norm, &target_protection_before.protected) {
                record_skip_reason(&mut skip_reasons, "tracked-path-conflict", &norm);
            } else {
                candidates.push(norm);
            }
        }
    }
    collect_ignored_candidates(
        &opts.inherit_ignored,
        &src_status.ignored,
        &target_protection_before.protected,
        &mut candidates,
        &mut skip_reasons,
    )?;
    timings.scan_ms = scan_start.elapsed().as_millis();

    let storage_start = Instant::now();
    let signature = fingerprint_rel_paths(&src_root, &candidates, &opts.cancel)?;
    let mgmt = if !opts.dry_run && !candidates.is_empty() {
        Some(resolve_mgmt(&repo_ref.main)?)
    } else {
        None
    };

    let applied = if let Some(mgmt) = mgmt.as_ref() {
        execute_tracked_external_apply(
            engine,
            mgmt,
            &repo_ref.key,
            &op_id,
            &wt_path,
            &wt_id,
            "source",
            Some(src_root.clone()),
            None,
            &staging_prefix,
            &target_protection_before,
            &src_root,
            &candidates,
            Conflict::SkipExisting(None),
            opts,
            &mut counts,
            &mut skip_reasons,
            &mut warnings,
            |cancel| {
                let post_sig = fingerprint_rel_paths(&src_root, &candidates, cancel)?;
                if signature != post_sig {
                    return Err(Error::new(
                        "SOURCE_CHANGED",
                        "verify",
                        "应用期间来源文件元数据发生变化",
                    ));
                }
                if git::preflight_detailed_status(&src_root)? != src_status {
                    return Err(Error::new(
                        "SOURCE_CHANGED",
                        "verify",
                        "应用期间来源工作树 Git 状态发生变化",
                    ));
                }
                verify_target_protection_unchanged(&wt_path, &target_protection_before)
            },
        )?
    } else {
        let mut tracker = TransferOwnershipTracker::new(
            Some(&target_protection_before.protected),
            staging_prefix.clone(),
        );
        transfer_rel_entries_with_tracking(
            engine,
            &src_root,
            &wt_path,
            &candidates,
            Conflict::SkipExisting(None),
            opts.hardlink_policy,
            opts.allow_copy,
            opts.dry_run,
            &opts.cancel,
            &mut counts,
            &mut skip_reasons,
            &mut warnings,
            Some(&mut tracker),
        )?
    };

    timings.storage_ms = storage_start.elapsed().as_millis();
    timings.total_ms = total_start.elapsed().as_millis();

    let cloned_bytes = counts.cloned_bytes;
    let copied_bytes = counts.written_bytes;
    Ok(ExternalApplyReport {
        operation_id: op_id,
        worktree: wt_path.clone(),
        requested_worktree: opts.worktree.clone(),
        source_kind: "source",
        snapshot_id: None,
        dry_run: opts.dry_run,
        clone_supported,
        clone_verified: (!opts.dry_run).then_some(cloned_bytes > 0),
        cloned_bytes,
        copied_bytes,
        applied_entries: applied,
        stats: OperationStats {
            source_path: Some(src_root),
            target_path: Some(wt_path),
            workspace_id: None,
            requested_strategy: "external-worktree-inherit".into(),
            actual_strategy: "external-worktree-inherit".into(),
            scanned_files: candidates.len() as u64,
            counts,
            timings,
            skip_reasons,
            fallback_reasons: vec![],
        },
        warnings,
    })
}

fn verify_target_protection_unchanged(wt_path: &Path, before: &TargetGitProtection) -> Result<()> {
    let after = capture_target_git_protection(wt_path)?;
    if after.head_oid != before.head_oid
        || after.index_stage_fingerprint != before.index_stage_fingerprint
        || after.protected != before.protected
    {
        return Err(Error::new(
            "SOURCE_CHANGED",
            "verify",
            "目标工作树 HEAD、Index 或暂存区在应用期间发生变化",
        )
        .at(wt_path));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn execute_tracked_external_apply(
    engine: &Engine,
    mgmt: &Initialization,
    project_key: &str,
    op_id: &str,
    wt_path: &Path,
    wt_id: &Id,
    source_kind: &str,
    source_path: Option<PathBuf>,
    snapshot_id: Option<String>,
    staging_prefix: &str,
    target_protection: &TargetGitProtection,
    src_tree: &Path,
    candidates: &[String],
    conflict: Conflict<'_>,
    opts: &ExternalApplyOptions,
    counts: &mut Counts,
    skip_reasons: &mut Vec<ReasonCount>,
    warnings: &mut Vec<String>,
    verify_after: impl FnOnce(&CancelToken) -> Result<()>,
) -> Result<Vec<String>> {
    if opts.dry_run || candidates.is_empty() {
        let mut tracker = TransferOwnershipTracker::new(
            Some(&target_protection.protected),
            staging_prefix.to_owned(),
        );
        return transfer_rel_entries_with_tracking(
            engine,
            src_tree,
            wt_path,
            candidates,
            conflict,
            opts.hardlink_policy,
            opts.allow_copy,
            opts.dry_run,
            &opts.cancel,
            counts,
            skip_reasons,
            warnings,
            Some(&mut tracker),
        );
    }

    let intents_chain = mkdir(&mgmt.root.join(APPLY_INTENTS_DIR), false)?;
    let (journal, journal_name) = ApplyJournalWriter::create(intents_chain.last(), op_id)?;
    let now = now_ms();
    let mut intent_rec = ApplyIntentRecord {
        version: APPLY_INTENT_VERSION,
        operation_id: op_id.to_owned(),
        project: project_key.to_owned(),
        target: wt_path.to_path_buf(),
        target_id: wt_id.clone(),
        source_kind: source_kind.to_owned(),
        source: source_path,
        snapshot: snapshot_id,
        staging_prefix: staging_prefix.to_owned(),
        journal_file: Some(journal_name),
        state: ApplyIntentState::Applying,
        target_head: target_protection.head_oid.clone(),
        created_at_ms: now,
        updated_at_ms: now,
        existing_dirs: Vec::new(),
        created_dirs: Vec::new(),
        created_files: Vec::new(),
        file_proofs: Vec::new(),
        planned_files: Vec::new(),
        last_error: None,
    };
    save_apply_intent(intents_chain.last(), &intent_rec, false)?;
    crate::maybe_fail("apply.after_intent", Some(wt_path))?;

    let intents_dir_ref = intents_chain.last();
    let transfer_res = {
        let mut on_dir_tracked = |is_created: bool, rel_path: &str, dir_id: &Id| -> Result<()> {
            let ev = if is_created {
                ApplyJournalEvent::DirCreated {
                    rel_path: rel_path.to_owned(),
                    id: dir_id.clone(),
                }
            } else {
                ApplyJournalEvent::DirExisting {
                    rel_path: rel_path.to_owned(),
                    id: dir_id.clone(),
                }
            };
            journal.append(&ev, is_created)
        };
        let mut on_dirs_prepared = |existing: &[(String, Id)],
                                    created: &[(String, Id)],
                                    planned: &[String]|
         -> Result<()> {
            intent_rec.existing_dirs = existing
                .iter()
                .map(|(p, i)| ApplyIntentEntry {
                    rel_path: p.clone(),
                    id: i.clone(),
                })
                .collect();
            intent_rec.created_dirs = created
                .iter()
                .map(|(p, i)| ApplyIntentEntry {
                    rel_path: p.clone(),
                    id: i.clone(),
                })
                .collect();
            intent_rec.planned_files = planned.to_vec();
            intent_rec.updated_at_ms = now_ms();
            save_apply_intent(intents_dir_ref, &intent_rec, true)
        };
        let on_staging_created = |rel_dir: &str,
                                  staging_name: &str,
                                  target_rel: &str,
                                  sid: &Id,
                                  ctime: i64|
         -> Result<()> {
            journal.append(
                &ApplyJournalEvent::StagingCreated {
                    rel_dir: rel_dir.to_owned(),
                    staging_name: staging_name.to_owned(),
                    target_rel: target_rel.to_owned(),
                    id: sid.clone(),
                    creation_time: ctime,
                },
                true,
            )
        };
        let on_before_publish = |rel_path: &str,
                                 rel_dir: &str,
                                 staging_name: &str,
                                 proof: &PublishedFileProof|
         -> Result<()> {
            journal.append(
                &ApplyJournalEvent::BeforePublish {
                    rel_path: rel_path.to_owned(),
                    rel_dir: rel_dir.to_owned(),
                    staging_name: staging_name.to_owned(),
                    id: proof.id.clone(),
                    size: proof.size,
                    mtime: proof.mtime,
                    creation_time: proof.creation_time,
                    sha256: proof.sha256.clone(),
                },
                true,
            )
        };
        let on_published = |rel_path: &str, proof: &PublishedFileProof| -> Result<()> {
            journal.append(
                &ApplyJournalEvent::Published {
                    rel_path: rel_path.to_owned(),
                    id: proof.id.clone(),
                    size: proof.size,
                    mtime: proof.mtime,
                    creation_time: proof.creation_time,
                    change_time: proof.change_time.unwrap_or(proof.mtime),
                    sha256: proof.sha256.clone(),
                },
                false,
            )
        };

        let mut tracker = TransferOwnershipTracker::new(
            Some(&target_protection.protected),
            staging_prefix.to_owned(),
        );
        tracker.on_dir_tracked = Some(&mut on_dir_tracked);
        tracker.on_dirs_prepared = Some(&mut on_dirs_prepared);
        tracker.on_staging_created = Some(&on_staging_created);
        tracker.on_before_publish = Some(&on_before_publish);
        tracker.on_published = Some(&on_published);

        transfer_rel_entries_with_tracking(
            engine,
            src_tree,
            wt_path,
            candidates,
            conflict,
            opts.hardlink_policy,
            opts.allow_copy,
            false,
            &opts.cancel,
            counts,
            skip_reasons,
            warnings,
            Some(&mut tracker),
        )
    };
    drop(journal);

    let final_res = match transfer_res {
        Ok(applied) => match verify_after(&opts.cancel) {
            Ok(()) => {
                crate::maybe_fail("apply.before_cleanup_intent", Some(wt_path))?;
                Ok(applied)
            }
            Err(e) => Err(e),
        },
        Err(e) => Err(e),
    };

    match final_res {
        Ok(applied) => {
            delete_apply_intent(intents_chain.last(), op_id)?;
            Ok(applied)
        }
        Err(mut e) => {
            // 模拟进程硬崩溃：绝不在崩溃后补写任何内存状态，完全依赖崩溃前已实时落盘的所有权日志，交由 workspace recover 接管。
            if e.code == "INJECTED_CRASH" {
                return Err(e);
            }

            intent_rec.state = if e.code == "CANCELLED" {
                ApplyIntentState::Cancelled
            } else {
                ApplyIntentState::Failed
            };
            intent_rec.last_error = Some(RecordError::from(&e));
            intent_rec.updated_at_ms = now_ms();
            let _ = save_apply_intent(intents_chain.last(), &intent_rec, true);

            // 使用独立未取消的令牌执行原地安全回滚（清理仅确认属于本次操作且未被修改的内容）。
            let rollback_cancel = CancelToken::default();
            match rollback_apply_intent(
                Some(intents_chain.last()),
                &intent_rec,
                false,
                &rollback_cancel,
            ) {
                Ok(summary) => {
                    let _ = delete_apply_intent(intents_chain.last(), op_id);
                    if summary.files_removed > 0
                        || summary.dirs_removed > 0
                        || summary.staging_removed > 0
                    {
                        e.message.push_str(&format!(
                            "（已安全回滚本次写入：文件 {} 个、目录 {} 个、staging {} 个）",
                            summary.files_removed, summary.dirs_removed, summary.staging_removed
                        ));
                    }
                }
                Err(rb_err) => {
                    e.message.push_str(&format!(
                        "（自动回滚未完成：{}；已保留 apply-intent 记录供 workspace recover 恢复）",
                        rb_err.message
                    ));
                }
            }
            Err(e)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::lifecycle::{RecoverOptions, recover_in_root};
    use std::fs;
    use std::process::Command;

    fn test_git(p: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .current_dir(p)
            .env_clear()
            .envs(
                std::env::vars_os()
                    .filter(|(k, _)| !k.to_string_lossy().to_ascii_uppercase().starts_with("GIT_")),
            )
            .env("GIT_CONFIG_GLOBAL", "NUL")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args([
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@localhost",
                "-c",
                "core.hooksPath=NUL",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    fn create_junction(link: &Path, target: &Path) {
        let out = Command::new("cmd")
            .args([
                "/C",
                "mklink",
                "/J",
                link.to_str().unwrap(),
                target.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert!(out.status.success());
    }

    struct ApplyFixture {
        _tmp: tempfile::TempDir,
        main: PathBuf,
        ext_wt: PathBuf,
        mgmt: Initialization,
    }

    impl ApplyFixture {
        fn new() -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let base = local(tmp.path()).unwrap();
            let main = base.join("main");
            let ext_wt = base.join("ext-wt");
            let mgmt_root = base.join(".yug-root");
            fs::create_dir_all(&main).unwrap();
            fs::create_dir_all(&mgmt_root).unwrap();

            test_git(&main, &["init", "-b", "main"]);
            fs::create_dir_all(main.join("src")).unwrap();
            fs::write(main.join(".gitignore"), "out/\ncache/\n").unwrap();
            fs::write(main.join("src/main.rs"), "fn main() {}\n").unwrap();
            test_git(&main, &["add", "."]);
            test_git(&main, &["commit", "-m", "init"]);
            test_git(
                &main,
                &[
                    "worktree",
                    "add",
                    "-b",
                    "ext/work",
                    "--",
                    ext_wt.to_str().unwrap(),
                    "HEAD",
                ],
            );

            let volume = capabilities(Chain::open(&mgmt_root).unwrap().last())
                .unwrap()
                .volume;
            let mgmt = Initialization {
                volume,
                root: mgmt_root,
                needs_init: false,
                initialized: true,
            };
            Self {
                _tmp: tmp,
                main,
                ext_wt,
                mgmt,
            }
        }

        fn apply(&self, opts: &ExternalApplyOptions) -> Result<ExternalApplyReport> {
            let mgmt = self.mgmt.clone();
            apply_state_to_worktree_with_layout(&Engine::new(), opts, move |_| Ok(mgmt))
        }
    }

    #[test]
    fn external_apply_uses_current_metadata_after_writes_through_another_hard_link() {
        let fx = ApplyFixture::new();
        // 仅通过另一个硬链接等长覆写，原目录项的时间可能仍是旧值。
        let dir = fx.main.join("out/sub");
        fs::create_dir_all(&dir).unwrap();
        let f = dir.join("src");
        let other = fx.main.join("out/linked");
        fs::write(&f, vec![4; 65536]).unwrap();
        fs::hard_link(&f, &other).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(30));
        fs::write(&other, vec![5; 65536]).unwrap();
        let sig =
            || fingerprint_rel_paths(&fx.main, &["out".into()], &CancelToken::default()).unwrap();
        let before = sig();
        fx.apply(&ExternalApplyOptions {
            worktree: fx.ext_wt.clone(),
            source: Some(fx.main.clone()),
            inherit_ignored: InheritIgnoredPolicy::SafeDefault,
            allow_copy: true,
            ..Default::default()
        })
        .unwrap();
        assert_eq!(before, sig());
        for name in ["out/sub/src", "out/linked"] {
            assert_eq!(fs::read(fx.ext_wt.join(name)).unwrap(), vec![5; 65536]);
        }
        std::thread::sleep(std::time::Duration::from_millis(30));
        fs::write(&other, vec![6; 65536]).unwrap();
        assert_ne!(before, sig());
    }

    #[test]
    fn existing_directory_merges_missing_files_while_protecting_head_index_staged_and_user_files() {
        let fx = ApplyFixture::new();

        // 来源工作树：已有目录 out/ 下包含已有同名文件、缺失文件、深层子目录缺失文件、以及敏感文件；
        // 且 src/ 下包含跟踪文件与未跟踪新文件。
        fs::create_dir_all(fx.main.join("out/sub")).unwrap();
        fs::write(fx.main.join("out/existing.bin"), b"from-source").unwrap();
        fs::write(fx.main.join("out/missing.bin"), b"inherited-missing").unwrap();
        fs::write(fx.main.join("out/sub/deep.bin"), b"inherited-deep").unwrap();
        fs::write(fx.main.join("out/.env.local"), b"SECRET").unwrap();
        fs::write(fx.main.join("src/extra_untracked.rs"), b"// extra").unwrap();
        fs::write(fx.main.join("staged_target.txt"), b"from-source-staged").unwrap();

        // 目标工作树：out/ 已存在且含用户数据；staged_target.txt 已在目标暂存；src/main.rs 已在 HEAD 跟踪。
        fs::create_dir_all(fx.ext_wt.join("out")).unwrap();
        fs::write(fx.ext_wt.join("out/existing.bin"), b"user-kept-bytes").unwrap();
        fs::write(fx.ext_wt.join("out/user_only.txt"), b"user-only").unwrap();
        fs::write(fx.ext_wt.join("staged_target.txt"), b"user-staged").unwrap();
        test_git(&fx.ext_wt, &["add", "staged_target.txt"]);
        // 删除磁盘上的暂存文件，确保目标 Index 中的暂存路径仍受保护而不被覆盖。
        fs::remove_file(fx.ext_wt.join("staged_target.txt")).unwrap();

        let rep = fx
            .apply(&ExternalApplyOptions {
                worktree: fx.ext_wt.clone(),
                source: Some(fx.main.clone()),
                include_untracked: true,
                inherit_ignored: InheritIgnoredPolicy::SafeDefault,
                allow_copy: true,
                ..Default::default()
            })
            .unwrap();

        // 目标已有目录 out/ 未被整个跳过：缺失文件均安全继承
        assert_eq!(
            fs::read(fx.ext_wt.join("out/missing.bin")).unwrap(),
            b"inherited-missing"
        );
        assert_eq!(
            fs::read(fx.ext_wt.join("out/sub/deep.bin")).unwrap(),
            b"inherited-deep"
        );
        assert_eq!(
            fs::read(fx.ext_wt.join("src/extra_untracked.rs")).unwrap(),
            b"// extra"
        );

        // 用户已有数据、敏感文件过滤、HEAD 与已暂存路径均受到严格保护
        assert_eq!(
            fs::read(fx.ext_wt.join("out/existing.bin")).unwrap(),
            b"user-kept-bytes"
        );
        assert_eq!(
            fs::read(fx.ext_wt.join("out/user_only.txt")).unwrap(),
            b"user-only"
        );
        assert!(!fx.ext_wt.join("out/.env.local").exists());
        assert!(!fx.ext_wt.join("staged_target.txt").exists());
        assert_eq!(
            fs::read_to_string(fx.ext_wt.join("src/main.rs")).unwrap(),
            "fn main() {}\n"
        );
        assert!(rep.applied_entries.iter().any(|p| p == "out/missing.bin"));
        assert!(rep.applied_entries.iter().any(|p| p == "out/sub/deep.bin"));

        // 成功后 apply-intents 目录应无残留记录
        let intents_dir = fx.mgmt.root.join(APPLY_INTENTS_DIR);
        if intents_dir.exists() {
            assert_eq!(fs::read_dir(&intents_dir).unwrap().count(), 0);
        }
    }

    #[test]
    fn external_apply_rejects_reparse_redirection_and_directory_replacement() {
        let fx = ApplyFixture::new();
        let outside = fx._tmp.path().join("outside-secret");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("keep.txt"), b"do-not-touch").unwrap();

        // 场景 1：目标已有目录实际是指向外部的 Junction -> 拒绝路径重定向
        fs::create_dir_all(fx.main.join("out")).unwrap();
        fs::write(fx.main.join("out/a.bin"), b"payload").unwrap();
        create_junction(&fx.ext_wt.join("out"), &outside);

        let err = fx
            .apply(&ExternalApplyOptions {
                worktree: fx.ext_wt.clone(),
                source: Some(fx.main.clone()),
                inherit_ignored: InheritIgnoredPolicy::SafeDefault,
                allow_copy: true,
                ..Default::default()
            })
            .unwrap_err();
        assert_eq!(err.code, "PATH_UNSAFE");
        assert!(!outside.join("a.bin").exists());
        fs::remove_dir(fx.ext_wt.join("out")).unwrap();

        // 场景 2：目录替换 TOCTOU —— 扫描锁定目录 Id 后、传输前目录被删除并替换为新目录
        fs::create_dir_all(fx.ext_wt.join("out")).unwrap();
        let ext_out = fx.ext_wt.join("out");
        let _hook = fault::with_hook("batch.before_transfer", move |_| {
            fs::remove_dir_all(&ext_out).unwrap();
            fs::create_dir_all(&ext_out).unwrap();
            fs::write(ext_out.join("replaced_sentinel.txt"), b"new-owner").unwrap();
            None
        });
        let err2 = fx
            .apply(&ExternalApplyOptions {
                worktree: fx.ext_wt.clone(),
                source: Some(fx.main.clone()),
                inherit_ignored: InheritIgnoredPolicy::SafeDefault,
                allow_copy: true,
                ..Default::default()
            })
            .unwrap_err();
        assert_eq!(err2.code, "PATH_UNSAFE");
        assert!(!fx.ext_wt.join("out/a.bin").exists());
        assert_eq!(
            fs::read(fx.ext_wt.join("out/replaced_sentinel.txt")).unwrap(),
            b"new-owner"
        );
    }

    #[test]
    fn partial_failure_and_concurrent_file_creation_rollback_only_owned_artifacts() {
        let fx = ApplyFixture::new();
        fs::create_dir_all(fx.main.join("out/newdir")).unwrap();
        fs::write(fx.main.join("out/a_first.bin"), b"first").unwrap();
        fs::write(fx.main.join("out/newdir/b_second.bin"), b"second").unwrap();

        // 目标已有 out/ 与用户文件
        fs::create_dir_all(fx.ext_wt.join("out")).unwrap();
        fs::write(fx.ext_wt.join("out/user.txt"), b"keep-user").unwrap();

        // 第 2 个文件在 publish 前被外部并发创建 -> 拒绝覆盖并发文件，同时回滚第 1 个已发布文件与新建的 newdir，但保留已有 out/ 与 user.txt！
        let race_target = fx.ext_wt.join("out/newdir/b_second.bin");
        let _hook = fault::with_hook("batch.before_file_publish", move |ctx| {
            if ctx.visit_index == 2 {
                fs::write(&race_target, b"concurrent-user-file").unwrap();
            }
            None
        });

        let err = fx
            .apply(&ExternalApplyOptions {
                worktree: fx.ext_wt.clone(),
                source: Some(fx.main.clone()),
                inherit_ignored: InheritIgnoredPolicy::SafeDefault,
                allow_copy: true,
                ..Default::default()
            })
            .unwrap_err();
        assert_eq!(err.code, "TARGET_EXISTS");

        // 并发创建的文件完好无损
        assert_eq!(
            fs::read(fx.ext_wt.join("out/newdir/b_second.bin")).unwrap(),
            b"concurrent-user-file"
        );
        // 本次已发布的第 1 个文件已被精确回滚删除
        assert!(!fx.ext_wt.join("out/a_first.bin").exists());
        // 原本已存在的目录 out/ 与 user.txt 毫发无损，且非空新建目录 newdir 因含并发文件未被误删
        assert_eq!(
            fs::read(fx.ext_wt.join("out/user.txt")).unwrap(),
            b"keep-user"
        );
        assert!(fx.ext_wt.join("out/newdir").exists());
    }

    #[test]
    fn crash_leaves_intent_and_staging_which_workspace_recover_cleans_selectively() {
        let fx = ApplyFixture::new();
        fs::create_dir_all(fx.main.join("out/created_sub")).unwrap();
        fs::write(fx.main.join("out/a_ok.bin"), b"a-owned").unwrap();
        fs::write(fx.main.join("out/created_sub/b_ok.bin"), b"b-owned").unwrap();
        fs::write(fx.main.join("out/created_sub/c_crash.bin"), b"c-crash").unwrap();

        // 目标已有 out/ 与用户文件
        fs::create_dir_all(fx.ext_wt.join("out")).unwrap();
        fs::write(fx.ext_wt.join("out/user_preexisting.txt"), b"preexisting").unwrap();

        // 第 3 个文件写入 staging 后、publish 前模拟进程硬崩溃 -> 留下 2 个已发布文件 + 1 个 staging 残留 + apply-intent 记录
        let _crash = fault::after(
            "batch.before_file_publish",
            2,
            fault::FaultKind::SimulatedCrash,
        );
        let err = fx
            .apply(&ExternalApplyOptions {
                worktree: fx.ext_wt.clone(),
                source: Some(fx.main.clone()),
                inherit_ignored: InheritIgnoredPolicy::SafeDefault,
                allow_copy: true,
                ..Default::default()
            })
            .unwrap_err();
        assert_eq!(err.code, "INJECTED_CRASH");
        drop(_crash);

        // 验证崩溃后现场：apply-intents 留存 intent JSON 与实时落盘的 journal 日志（共 2 个文件），前 2 个文件已落盘，第 3 个留下 staging 临时文件
        let intents_dir = fx.mgmt.root.join(APPLY_INTENTS_DIR);
        assert_eq!(fs::read_dir(&intents_dir).unwrap().count(), 2);
        assert!(fx.ext_wt.join("out/a_ok.bin").exists());
        assert!(fx.ext_wt.join("out/created_sub/b_ok.bin").exists());
        assert!(!fx.ext_wt.join("out/created_sub/c_crash.bin").exists());
        let has_staging = fs::read_dir(fx.ext_wt.join("out/created_sub"))
            .unwrap()
            .filter_map(|e| e.ok())
            .any(|e| e.file_name().to_string_lossy().starts_with(".yugfs-b-"));
        assert!(has_staging, "expected leftover staging file after crash");

        // 模拟用户在崩溃后把 a_ok.bin 删除并重新写入了新文件（新文件身份 Id 已变化！），验证 recover 绝不误删！
        fs::remove_file(fx.ext_wt.join("out/a_ok.bin")).unwrap();
        fs::write(fx.ext_wt.join("out/a_ok.bin"), b"user-replaced-content").unwrap();

        // 先 dry-run 预览不修改磁盘
        let dry = recover_in_root(
            &fx.mgmt.root,
            &fx.mgmt.volume,
            None,
            Some(fx.mgmt.clone()),
            &RecoverOptions {
                dry_run: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(dry.recovered, 1);
        assert!(fx.ext_wt.join("out/created_sub/b_ok.bin").exists());

        // 正式 recover：清理 staging、清理身份匹配的 b_ok.bin 与空新建目录 created_sub，保留用户替换的 a_ok.bin 和已有 out/user_preexisting.txt！
        let run = recover_in_root(
            &fx.mgmt.root,
            &fx.mgmt.volume,
            None,
            Some(fx.mgmt.clone()),
            &RecoverOptions::default(),
        )
        .unwrap();
        assert_eq!(run.recovered, 1);
        assert_eq!(run.failed, 0);
        assert_eq!(fs::read_dir(&intents_dir).unwrap().count(), 0);

        assert!(!fx.ext_wt.join("out/created_sub/b_ok.bin").exists());
        assert!(!fx.ext_wt.join("out/created_sub").exists());
        assert_eq!(
            fs::read(fx.ext_wt.join("out/a_ok.bin")).unwrap(),
            b"user-replaced-content"
        );
        assert_eq!(
            fs::read(fx.ext_wt.join("out/user_preexisting.txt")).unwrap(),
            b"preexisting"
        );
    }

    #[test]
    fn cancel_during_apply_rolls_back_published_files_and_cleans_intent() {
        let fx = ApplyFixture::new();
        fs::create_dir_all(fx.main.join("out/sub")).unwrap();
        fs::write(fx.main.join("out/sub/f1.bin"), b"1").unwrap();
        fs::write(fx.main.join("out/sub/f2.bin"), b"2").unwrap();

        let token = CancelToken::default();
        let cancel_handle = token.clone();
        let _hook = fault::with_hook("batch.after_file_publish", move |ctx| {
            if ctx.visit_index == 1 {
                cancel_handle.cancel();
            }
            None
        });

        let err = fx
            .apply(&ExternalApplyOptions {
                worktree: fx.ext_wt.clone(),
                source: Some(fx.main.clone()),
                inherit_ignored: InheritIgnoredPolicy::SafeDefault,
                allow_copy: true,
                cancel: token,
                ..Default::default()
            })
            .unwrap_err();
        assert_eq!(err.code, "CANCELLED");
        assert!(!fx.ext_wt.join("out/sub/f1.bin").exists());
        assert!(!fx.ext_wt.join("out/sub/f2.bin").exists());
        assert!(!fx.ext_wt.join("out").exists());
        let intents_dir = fx.mgmt.root.join(APPLY_INTENTS_DIR);
        if intents_dir.exists() {
            assert_eq!(fs::read_dir(&intents_dir).unwrap().count(), 0);
        }
    }

    #[test]
    fn snapshot_external_apply_merges_existing_dirs_and_rejects_conflicted_target() {
        use crate::workspace::snapshot::{
            SnapshotCaptureScope, SnapshotCreateOptions, create_snapshot_with_layout,
        };

        let fx = ApplyFixture::new();
        // 在来源仓库创建已有目录与跟踪目录内的新增非跟踪文件，并捕获 Snapshot
        fs::create_dir_all(fx.main.join("out/nested")).unwrap();
        fs::write(fx.main.join("out/existing.bin"), b"snap-existing").unwrap();
        fs::write(fx.main.join("out/nested/from_snap.bin"), b"snap-nested").unwrap();
        fs::write(fx.main.join("src/snap_extra.rs"), b"// from snap").unwrap();

        let snap = create_snapshot_with_layout(
            &Engine::new(),
            &SnapshotCreateOptions {
                source: fx.main.clone(),
                name: Some("ext-apply-snap".into()),
                scope: SnapshotCaptureScope::SafeDefault,
                source_stable: true,
                allow_copy: true,
                ..Default::default()
            },
            fx.mgmt.clone(),
            false,
        )
        .unwrap();

        // 目标工作树已存在 out/ 与 out/existing.bin，同时 src/main.rs 被 Git 跟踪
        fs::create_dir_all(fx.ext_wt.join("out")).unwrap();
        fs::write(fx.ext_wt.join("out/existing.bin"), b"target-user-data").unwrap();

        let rep = fx
            .apply(&ExternalApplyOptions {
                worktree: fx.ext_wt.clone(),
                snapshot: Some(snap.manifest.snapshot_id.clone()),
                allow_copy: true,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(rep.source_kind, "snapshot");
        assert_eq!(
            fs::read(fx.ext_wt.join("out/existing.bin")).unwrap(),
            b"target-user-data"
        );
        assert_eq!(
            fs::read(fx.ext_wt.join("out/nested/from_snap.bin")).unwrap(),
            b"snap-nested"
        );
        assert_eq!(
            fs::read(fx.ext_wt.join("src/snap_extra.rs")).unwrap(),
            b"// from snap"
        );
        assert_eq!(
            fs::read_to_string(fx.ext_wt.join("src/main.rs")).unwrap(),
            "fn main() {}\n"
        );

        // 构造目标工作树合并冲突 -> 必须明确拒绝（CONFLICTED_INDEX）
        test_git(&fx.main, &["checkout", "-b", "side-conflict"]);
        fs::write(fx.main.join("src/main.rs"), "fn main() { /* side */ }\n").unwrap();
        test_git(&fx.main, &["commit", "-am", "side"]);
        fs::write(fx.ext_wt.join("src/main.rs"), "fn main() { /* ext */ }\n").unwrap();
        test_git(&fx.ext_wt, &["commit", "-am", "ext"]);
        let merge_out = Command::new("git")
            .current_dir(&fx.ext_wt)
            .env_clear()
            .envs(
                std::env::vars_os()
                    .filter(|(k, _)| !k.to_string_lossy().to_ascii_uppercase().starts_with("GIT_")),
            )
            .env("GIT_CONFIG_GLOBAL", "NUL")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args([
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@localhost",
                "-c",
                "core.hooksPath=NUL",
                "merge",
                "side-conflict",
            ])
            .output()
            .unwrap();
        assert!(!merge_out.status.success());

        let err = fx
            .apply(&ExternalApplyOptions {
                worktree: fx.ext_wt.clone(),
                snapshot: Some(snap.manifest.snapshot_id),
                allow_copy: true,
                ..Default::default()
            })
            .unwrap_err();
        assert_eq!(err.code, "CONFLICTED_INDEX");
    }

    #[test]
    fn in_place_edit_same_file_id_and_unproven_staging_prefix_are_preserved_during_recover() {
        let fx = ApplyFixture::new();
        fs::create_dir_all(fx.main.join("out/sub")).unwrap();
        fs::write(fx.main.join("out/a_inplace.bin"), b"12345678").unwrap();
        fs::write(fx.main.join("out/sub/b_untouched.bin"), b"untouched-owned").unwrap();
        fs::write(fx.main.join("out/sub/c_crash.bin"), b"c-crash-payload").unwrap();

        fs::create_dir_all(fx.ext_wt.join("out")).unwrap();
        fs::write(fx.ext_wt.join("out/user_keep.txt"), b"keep").unwrap();

        let _crash = fault::after(
            "batch.before_file_publish",
            2,
            fault::FaultKind::SimulatedCrash,
        );
        let err = fx
            .apply(&ExternalApplyOptions {
                worktree: fx.ext_wt.clone(),
                source: Some(fx.main.clone()),
                inherit_ignored: InheritIgnoredPolicy::SafeDefault,
                allow_copy: true,
                ..Default::default()
            })
            .unwrap_err();
        assert_eq!(err.code, "INJECTED_CRASH");
        drop(_crash);

        // 读取 intent 获取精确 staging_prefix，并在目标目录放一个同名 prefix 但无所有权日志证明的用户文件
        let intents_dir = fx.mgmt.root.join(APPLY_INTENTS_DIR);
        let intent_file = fs::read_dir(&intents_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .find(|e| e.file_name().to_string_lossy().ends_with(".json"))
            .unwrap();
        let intent: ApplyIntentRecord =
            serde_json::from_slice(&fs::read(intent_file.path()).unwrap()).unwrap();
        let decoy_staging = fx
            .ext_wt
            .join("out")
            .join(format!("{}user-unproven-decoy", intent.staging_prefix));
        fs::write(&decoy_staging, b"user-created-same-prefix").unwrap();

        // 原地覆盖修改 a_inplace.bin（保持完全相同的 Windows FileId、完全相同的 8 字节长度、甚至还原原始修改时间戳！）
        let inplace_path = fx.ext_wt.join("out/a_inplace.bin");
        let orig_f = File::open(&inplace_path).unwrap();
        let orig_id = id(&orig_f).unwrap();
        let orig_meta = inspect_with_hardlinks(&orig_f, true).unwrap();
        drop(orig_f);

        {
            use std::io::Write;
            let mut f = fs::OpenOptions::new()
                .read(true)
                .write(true)
                .truncate(true)
                .open(&inplace_path)
                .unwrap();
            f.write_all(b"EDITED!!").unwrap();
            f.sync_all().unwrap();
            // 故意将 mtime 还原为原始值，验证仅靠 SHA-256 也能拦截原地篡改
            finish(&f, &orig_meta).unwrap();
        }
        let after_id = id(Chain::open(&inplace_path).unwrap().last()).unwrap();
        assert_eq!(
            orig_id, after_id,
            "in-place overwrite must keep the exact same FileId"
        );

        let run = recover_in_root(
            &fx.mgmt.root,
            &fx.mgmt.volume,
            None,
            Some(fx.mgmt.clone()),
            &RecoverOptions::default(),
        )
        .unwrap();
        assert_eq!(run.recovered, 1);
        assert_eq!(run.failed, 0);

        // 1. 原地编辑（同 FileId + 同大小 + 同 mtime，仅内容变化）必须完整保留！
        assert_eq!(fs::read(&inplace_path).unwrap(), b"EDITED!!");
        // 2. 仅匹配文件名前缀但不在所有权日志中的 staging 同前缀文件必须保留！
        assert_eq!(
            fs::read(&decoy_staging).unwrap(),
            b"user-created-same-prefix"
        );
        // 3. 未修改且有完整证明的 b_untouched.bin、日志中真实 staging 与空目录 sub 均已清理！
        assert!(!fx.ext_wt.join("out/sub/b_untouched.bin").exists());
        assert!(!fx.ext_wt.join("out/sub").exists());
        assert_eq!(
            fs::read(fx.ext_wt.join("out/user_keep.txt")).unwrap(),
            b"keep"
        );
    }

    #[test]
    fn git_protection_failure_refuses_to_delete_any_files_during_recover() {
        let fx = ApplyFixture::new();
        fs::create_dir_all(fx.main.join("out/sub")).unwrap();
        fs::write(fx.main.join("out/a_ok.bin"), b"a-owned").unwrap();
        fs::write(fx.main.join("out/sub/b_crash.bin"), b"b-crash").unwrap();

        let _crash = fault::after(
            "batch.before_file_publish",
            1,
            fault::FaultKind::SimulatedCrash,
        );
        let err = fx
            .apply(&ExternalApplyOptions {
                worktree: fx.ext_wt.clone(),
                source: Some(fx.main.clone()),
                inherit_ignored: InheritIgnoredPolicy::SafeDefault,
                allow_copy: true,
                ..Default::default()
            })
            .unwrap_err();
        assert_eq!(err.code, "INJECTED_CRASH");
        drop(_crash);

        assert!(fx.ext_wt.join("out/a_ok.bin").exists());
        // 破坏目标工作树 .git 指针使 Git 保护集合获取必然失败
        let dot_git = fx.ext_wt.join(".git");
        let saved_dot_git = fs::read(&dot_git).unwrap();
        fs::write(&dot_git, b"gitdir: ./nonexistent-broken-gitdir\n").unwrap();

        let run = recover_in_root(
            &fx.mgmt.root,
            &fx.mgmt.volume,
            None,
            Some(fx.mgmt.clone()),
            &RecoverOptions::default(),
        )
        .unwrap();
        // 获取 Git 保护集合失败时：必须跳过恢复、绝不删除任何已发布文件或 staging，并保留 intent 记录
        assert_eq!(run.recovered, 0);
        assert_eq!(run.skipped, 1);
        assert!(fx.ext_wt.join("out/a_ok.bin").exists());
        let intents_dir = fx.mgmt.root.join(APPLY_INTENTS_DIR);
        assert_eq!(fs::read_dir(&intents_dir).unwrap().count(), 2);

        // 恢复 .git 后再次 recover 可安全完成清理
        fs::write(&dot_git, saved_dot_git).unwrap();
        let run2 = recover_in_root(
            &fx.mgmt.root,
            &fx.mgmt.volume,
            None,
            Some(fx.mgmt.clone()),
            &RecoverOptions::default(),
        )
        .unwrap();
        assert_eq!(run2.recovered, 1);
        assert!(!fx.ext_wt.join("out/a_ok.bin").exists());
        assert_eq!(fs::read_dir(&intents_dir).unwrap().count(), 0);
    }

    #[test]
    fn real_child_process_kill_helper() {
        let Ok(main_str) = std::env::var("YUGFS_TEST_APPLY_CHILD_MAIN") else {
            return;
        };
        let ext_str = std::env::var("YUGFS_TEST_APPLY_CHILD_EXT").unwrap();
        let mgmt_str = std::env::var("YUGFS_TEST_APPLY_CHILD_MGMT").unwrap();
        let main = PathBuf::from(main_str);
        let ext_wt = PathBuf::from(ext_str);
        let mgmt_root = PathBuf::from(mgmt_str);
        let volume = capabilities(Chain::open(&mgmt_root).unwrap().last())
            .unwrap()
            .volume;
        let mgmt = Initialization {
            volume,
            root: mgmt_root,
            needs_init: false,
            initialized: true,
        };
        let _ = apply_state_to_worktree_with_layout(
            &Engine::new(),
            &ExternalApplyOptions {
                worktree: ext_wt,
                source: Some(main),
                inherit_ignored: InheritIgnoredPolicy::SafeDefault,
                allow_copy: true,
                ..Default::default()
            },
            move |_| Ok(mgmt),
        );
    }

    #[test]
    fn real_child_process_forced_termination_recovers_safely_from_durable_journal() {
        let fx = ApplyFixture::new();
        // 生成足够数量与体积的文件（80 个 × 1 MiB = 80 MiB），确保在真实复制期间有充足窗口可观察到部分文件已发布并执行真实 TerminateProcess 强杀
        fs::create_dir_all(fx.main.join("out/batch")).unwrap();
        let payload = vec![0x5Au8; 1024 * 1024];
        for i in 0..80usize {
            let mut buf = payload.clone();
            buf[0] = (i & 0xFF) as u8;
            fs::write(fx.main.join(format!("out/batch/f_{i:03}.bin")), &buf).unwrap();
        }
        fs::create_dir_all(fx.ext_wt.join("out")).unwrap();
        fs::write(fx.ext_wt.join("out/preexisting.txt"), b"keep-me").unwrap();

        let exe = std::env::current_exe().unwrap();
        let mut child = Command::new(exe)
            .args([
                "--exact",
                "workspace::derive::apply::tests::real_child_process_kill_helper",
                "--nocapture",
            ])
            .env("YUGFS_TEST_APPLY_CHILD_MAIN", &fx.main)
            .env("YUGFS_TEST_APPLY_CHILD_EXT", &fx.ext_wt)
            .env("YUGFS_TEST_APPLY_CHILD_MGMT", &fx.mgmt.root)
            .spawn()
            .unwrap();

        // 轮询直到子进程已经真实发布了至少 2 个正式文件（且尚未全部完成），随即发送真实 TerminateProcess 强杀
        let batch_dir = fx.ext_wt.join("out/batch");
        let start = Instant::now();
        let mut published_before_kill = Vec::new();
        while start.elapsed() < std::time::Duration::from_secs(30) {
            if batch_dir.is_dir() {
                let mut cur: Vec<String> = fs::read_dir(&batch_dir)
                    .into_iter()
                    .flatten()
                    .filter_map(|e| e.ok())
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .filter(|n| n.starts_with("f_") && n.ends_with(".bin"))
                    .collect();
                cur.sort();
                if cur.len() >= 2 {
                    published_before_kill = cur;
                    break;
                }
            }
            if child.try_wait().unwrap().is_some() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }

        // 真实强制终止子进程（Windows TerminateProcess），不会执行任何 Rust Drop 或异常清理逻辑
        let _ = child.kill();
        let _ = child.wait();

        assert!(
            published_before_kill.len() >= 2,
            "expected at least 2 published files before forced kill, got {:?}",
            published_before_kill
        );

        let intents_dir = fx.mgmt.root.join(APPLY_INTENTS_DIR);
        assert!(
            intents_dir.is_dir(),
            "apply-intents must persist after TerminateProcess"
        );
        let intent_entries: Vec<PathBuf> = fs::read_dir(&intents_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .collect();
        assert!(
            intent_entries
                .iter()
                .any(|p| p.to_string_lossy().ends_with(".json")),
            "intent JSON must exist after TerminateProcess"
        );
        assert!(
            intent_entries
                .iter()
                .any(|p| p.to_string_lossy().ends_with(".journal.jsonl")),
            "durable journal must exist after TerminateProcess"
        );

        // 收集强杀瞬间磁盘上实际已发布的所有正式文件
        let mut on_disk_published: Vec<String> = fs::read_dir(&batch_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with("f_") && n.ends_with(".bin"))
            .collect();
        on_disk_published.sort();
        assert!(
            on_disk_published.len() >= 2 && on_disk_published.len() < 80,
            "child should have been killed mid-transfer, on_disk_published={}",
            on_disk_published.len()
        );

        // 对其中一个已发布文件执行原地修改（保持相同 FileId），验证恢复时必保留
        let edited_name = on_disk_published[0].clone();
        let edited_path = batch_dir.join(&edited_name);
        let id_before = id(Chain::open(&edited_path).unwrap().last()).unwrap();
        {
            use std::io::Write;
            let mut f = fs::OpenOptions::new()
                .write(true)
                .truncate(true)
                .open(&edited_path)
                .unwrap();
            f.write_all(b"user-edited-after-hard-kill").unwrap();
            f.sync_all().unwrap();
        }
        let id_after = id(Chain::open(&edited_path).unwrap().last()).unwrap();
        assert_eq!(id_before, id_after);

        // 其余已发布文件保持原样，验证恢复时全部精确清理
        let untouched_names: Vec<String> = on_disk_published[1..].to_vec();

        // 在恢复前记录持久化日志中已证明所有权的 staging 文件，以及添加一个无日志证明的同前缀诱饵文件
        let intent_json_path = intent_entries
            .iter()
            .find(|p| p.to_string_lossy().ends_with(".json"))
            .unwrap();
        let intent_rec: ApplyIntentRecord =
            serde_json::from_slice(&fs::read(intent_json_path).unwrap()).unwrap();
        let intents_chain = Chain::open(&intents_dir).unwrap();
        let replayed_before = replay_apply_state(Some(intents_chain.last()), &intent_rec).unwrap();
        let proven_staging_names: Vec<String> = replayed_before
            .staging_files
            .values()
            .filter(|s| s.rel_dir.eq_ignore_ascii_case("out/batch"))
            .map(|s| s.staging_name.clone())
            .collect();
        drop(intents_chain);
        let decoy_staging = batch_dir.join(format!("{}unproven-decoy", intent_rec.staging_prefix));
        fs::write(&decoy_staging, b"user-decoy-after-kill").unwrap();

        // 执行真实恢复
        let run = recover_in_root(
            &fx.mgmt.root,
            &fx.mgmt.volume,
            None,
            Some(fx.mgmt.clone()),
            &RecoverOptions::default(),
        )
        .unwrap();
        assert_eq!(run.recovered, 1, "recover report: {run:?}");
        assert_eq!(run.failed, 0);
        assert_eq!(fs::read_dir(&intents_dir).unwrap().count(), 0);

        // 验证：用户原地修改的文件完好保留；所有未修改的已发布文件与有所有权证明的 staging 均被清理；无证明的同前缀诱饵、已有用户文件与 Git 源码无损
        assert_eq!(
            fs::read(&edited_path).unwrap(),
            b"user-edited-after-hard-kill"
        );
        for name in &untouched_names {
            assert!(
                !batch_dir.join(name).exists(),
                "untouched published file {name} should be removed by recover"
            );
        }
        for sname in &proven_staging_names {
            assert!(
                !batch_dir.join(sname).exists(),
                "proven staging file {sname} should be removed by recover"
            );
        }
        assert_eq!(fs::read(&decoy_staging).unwrap(), b"user-decoy-after-kill");
        assert_eq!(
            fs::read(fx.ext_wt.join("out/preexisting.txt")).unwrap(),
            b"keep-me"
        );
        assert_eq!(
            fs::read_to_string(fx.ext_wt.join("src/main.rs")).unwrap(),
            "fn main() {}\n"
        );
    }
}
