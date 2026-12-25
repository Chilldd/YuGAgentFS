//! 受管卷建卷操作日志（Volume Operation Journal）与宿主目录建卷互斥锁。
//!
//! 任何产生磁盘副作用的建卷操作在执行前必须先持有宿主目录互斥锁，并在 `registry()/journals/<operationId>.json`
//! 持久化初始意图记录；每个真实阶段前后原子落盘推进状态（临时文件 + `sync_all` + 原子重命名），
//! 绝不直接覆盖损坏已有记录。
use crate::{Error, Result, operation_id, storage::platform::*, unsafe_path};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fmt,
    fs::{self, File},
    io::Write,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

pub const JOURNAL_VERSION: u32 = 1;

/// Windows 文件/目录对象唯一身份（VolumeSerialNumber + 128-bit FileId）。
/// 与内部 `storage::platform::Id` 保持完全一致的序列化布局。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ObjectId(pub u64, pub [u8; 16]);

impl From<Id> for ObjectId {
    fn from(value: Id) -> Self {
        Self(value.0, value.1)
    }
}

impl From<ObjectId> for Id {
    fn from(value: ObjectId) -> Self {
        Self(value.0, value.1)
    }
}

/// 查询本地常规文件或目录的实时对象身份（仅限本地路径，拒绝链接链穿透）。
pub fn object_id_of(path: &Path) -> Result<ObjectId> {
    let normalized = local(path)?;
    let chain = Chain::plain(&normalized)?;
    Ok(id(chain.last())?.into())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum VolumeStage {
    Creating,
    Created,
    Attached,
    Initialized,
    Partitioned,
    Formatted,
    Mounted,
    Validating,
    Ready,
    Failed,
    RecoveryRequired,
}

impl VolumeStage {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Creating => "creating",
            Self::Created => "created",
            Self::Attached => "attached",
            Self::Initialized => "initialized",
            Self::Partitioned => "partitioned",
            Self::Formatted => "formatted",
            Self::Mounted => "mounted",
            Self::Validating => "validating",
            Self::Ready => "ready",
            Self::Failed => "failed",
            Self::RecoveryRequired => "recovery-required",
        }
    }
}

impl fmt::Display for VolumeStage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JournalError {
    pub code: String,
    pub stage: String,
    pub message: String,
    #[serde(default)]
    pub os_code: Option<i32>,
}

impl From<&Error> for JournalError {
    fn from(e: &Error) -> Self {
        Self {
            code: e.code.to_owned(),
            stage: e.stage.to_owned(),
            message: e.message.clone(),
            os_code: e.os_code,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct VolumeJournal {
    pub version: u32,
    pub operation_id: String,
    pub volume_id: String,
    pub host_root: PathBuf,
    pub vhdx_path: PathBuf,
    pub mount_path: PathBuf,
    #[serde(default)]
    pub host_id: Option<ObjectId>,
    #[serde(default)]
    pub image_id: Option<ObjectId>,
    #[serde(default)]
    pub entry_id: Option<ObjectId>,
    #[serde(default)]
    pub virtual_disk_id: Option<String>,
    /// 临时辅助信息：物理盘号在重启或重新附加后可能变动，恢复流程绝不将其作为唯一归属依据。
    #[serde(default)]
    pub disk_number: Option<u32>,
    #[serde(default)]
    pub volume_guid: Option<String>,
    #[serde(default)]
    pub partition_offset: Option<u64>,
    #[serde(default)]
    pub partition_length: Option<u64>,
    pub requested_bytes: u64,
    #[serde(default)]
    pub sparse: bool,
    pub stage: VolumeStage,
    #[serde(default)]
    pub completed_stages: Vec<VolumeStage>,
    pub auto_mount: bool,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
    #[serde(default)]
    pub last_error: Option<JournalError>,
    #[serde(default)]
    pub recovery_hint: Option<String>,
}

impl VolumeJournal {
    #[allow(clippy::too_many_arguments)]
    pub fn new_creating(
        operation_id: String,
        volume_id: String,
        host_root: PathBuf,
        vhdx_path: PathBuf,
        mount_path: PathBuf,
        host_id: ObjectId,
        entry_id: ObjectId,
        requested_bytes: u64,
        auto_mount: bool,
    ) -> Self {
        let now = now_ms();
        Self {
            version: JOURNAL_VERSION,
            operation_id,
            volume_id,
            host_root,
            vhdx_path,
            mount_path,
            host_id: Some(host_id),
            image_id: None,
            entry_id: Some(entry_id),
            virtual_disk_id: None,
            disk_number: None,
            volume_guid: None,
            partition_offset: None,
            partition_length: None,
            requested_bytes,
            sparse: false,
            stage: VolumeStage::Creating,
            completed_stages: Vec::new(),
            auto_mount,
            created_at_ms: now,
            updated_at_ms: now,
            last_error: None,
            recovery_hint: Some(
                "建卷意图已持久化，尚未创建 VHDX；若操作异常中断可运行 yugfs volume recover 核查"
                    .into(),
            ),
        }
    }

    pub fn advance(&mut self, stage: VolumeStage, hint: impl Into<String>) {
        self.stage = stage;
        if !self.completed_stages.contains(&stage) {
            self.completed_stages.push(stage);
        }
        self.updated_at_ms = now_ms();
        self.last_error = None;
        self.recovery_hint = Some(hint.into());
    }

    pub fn mark_failed(&mut self, stage: VolumeStage, err: &Error, hint: impl Into<String>) {
        self.stage = stage;
        self.updated_at_ms = now_ms();
        self.last_error = Some(JournalError::from(err));
        self.recovery_hint = Some(hint.into());
    }

    /// 建卷是否已通过完整的实时验证阶段（`Validating` 或 `RecoveryRequired`）。
    pub fn passed_validation(&self) -> bool {
        matches!(
            self.stage,
            VolumeStage::Validating | VolumeStage::RecoveryRequired | VolumeStage::Ready
        ) || self.completed_stages.contains(&VolumeStage::Validating)
    }

    pub fn validate_schema(&self, expected_op_id: &str) -> Result<()> {
        if self.version != JOURNAL_VERSION {
            return Err(unsafe_path("不支持的操作日志格式版本"));
        }
        if self.operation_id != expected_op_id {
            return Err(unsafe_path("操作日志 ID 与文件名不一致"));
        }
        super::record_name(&self.volume_id)?;
        if local(&self.host_root)? != self.host_root
            || local(&self.vhdx_path)? != self.vhdx_path
            || local(&self.mount_path)? != self.mount_path
        {
            return Err(unsafe_path("操作日志中的本地路径不合法"));
        }
        Ok(())
    }
}

pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

pub fn journals_dir(reg: &Path) -> PathBuf {
    reg.join("journals")
}

pub fn locks_dir(reg: &Path) -> PathBuf {
    reg.join("locks")
}

pub(crate) fn journal_file_name(op_id: &str) -> Result<String> {
    if op_id.is_empty() || !op_id.bytes().all(|v| v.is_ascii_hexdigit() || v == b'-') {
        return Err(unsafe_path("操作日志 ID 无效"));
    }
    Ok(format!("{op_id}.json"))
}

/// 原子持久化操作日志：写临时文件 -> `sync_all` -> `NtSetInformationFile(FileRenameInformation)` 替换。
pub(crate) fn save_journal(dir: &File, journal: &VolumeJournal) -> Result<()> {
    let target = journal_file_name(&journal.operation_id)?;
    let tmp = format!(".jnl-{}.tmp", operation_id());
    let mut temp = child(dir, &tmp, Some(false), false).map_err(|e| e.stage("journal"))?;
    let res = (|| -> Result<()> {
        let bytes = serde_json::to_vec_pretty(journal).map_err(|e| {
            Error::new(
                "INTERNAL_ERROR",
                "journal",
                format!("序列化操作日志失败：{e}"),
            )
        })?;
        temp.write_all(&bytes)?;
        temp.sync_all()?;
        replace(&temp, dir, &target)
    })();
    if let Err(mut e) = res {
        if let Err(cleanup) = crate::storage::platform::remove(&temp) {
            e.message
                .push_str(&format!("，临时日志清理失败：{cleanup}"));
        }
        return Err(e.stage("journal"));
    }
    Ok(())
}

pub fn read_journal_in(reg: &Path, op_id: &str) -> Result<VolumeJournal> {
    let jdir = journals_dir(reg);
    let chain = Chain::plain(&jdir)?;
    read_journal_from_dir(chain.last(), op_id)
}

pub(crate) fn read_journal_from_dir(dir: &File, op_id: &str) -> Result<VolumeJournal> {
    let fname = journal_file_name(op_id)?;
    let f = child(dir, &fname, None, true)?;
    reject_link(&f)?;
    let journal: VolumeJournal =
        serde_json::from_reader(f).map_err(|e| unsafe_path(&format!("操作日志损坏：{e}")))?;
    journal.validate_schema(op_id)?;
    Ok(journal)
}

pub(crate) fn delete_journal(dir: &File, op_id: &str) -> Result<bool> {
    let fname = journal_file_name(op_id)?;
    match reopen_owned(dir, &fname) {
        Ok(f) => {
            reject_link(&f)?;
            crate::storage::platform::remove(&f)?;
            Ok(true)
        }
        Err(e) if e.os_code == Some(2) || e.code == "SOURCE_NOT_FOUND" => Ok(false),
        Err(e) => Err(e),
    }
}

/// 列出指定登记目录下所有未清理的操作日志文件（`.json`）。
pub fn pending_journal_files(reg: &Path) -> Result<Vec<PathBuf>> {
    let dir = journals_dir(reg);
    if !dir.try_exists()? {
        return Ok(Vec::new());
    }
    let _chain = Chain::plain(&dir)?;
    let mut files = Vec::new();
    for entry in fs::read_dir(&dir)? {
        let path = entry?.path();
        if path.extension().is_some_and(|ext| ext == "json") {
            files.push(path);
        }
    }
    files.sort();
    Ok(files)
}

fn normalized_host_key(host_root: &Path) -> Result<String> {
    let abs = local(host_root)?;
    let norm = crate::storage::platform::canonical_path_key(&abs);
    let digest = Sha256::digest(norm.as_bytes());
    let mut hex = String::with_capacity(32);
    for b in &digest[..16] {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    Ok(hex)
}

fn host_lock_file_name(host_root: &Path) -> Result<String> {
    let key = normalized_host_key(host_root)?;
    let fname = format!(".vol-create-{key}.lock");
    name(&fname)?;
    Ok(fname)
}

/// 基于 Windows `LockFileEx` 的宿主目录建卷互斥锁，位于 `registry()/locks/`。
/// 防止多进程或多线程同时在同一宿主目录创建或恢复 VHDX。
pub struct HostCreateLock {
    _file: File,
}

impl HostCreateLock {
    pub fn try_acquire(reg: &Path, host_root: &Path) -> Result<Option<Self>> {
        let reg = local(reg)?;
        let _reg_dir = super::ensure_dir(&reg)?;
        let ldir = super::ensure_dir(&locks_dir(&reg))?;
        let fname = host_lock_file_name(host_root)?;
        let file = open_lock_file(ldir.last(), &fname, true).map_err(|e| e.stage("lock"))?;
        if try_lock_file(&file, true).map_err(|e| e.stage("lock"))? {
            Ok(Some(Self { _file: file }))
        } else {
            Ok(None)
        }
    }

    /// 探测某宿主目录当前是否存在活跃的建卷互斥锁（不阻塞、不创建新锁文件）。
    pub fn is_locked(reg: &Path, host_root: &Path) -> Result<bool> {
        let ldir_path = locks_dir(reg);
        if !ldir_path.try_exists()? {
            return Ok(false);
        }
        let ldir = Chain::plain(&ldir_path)?;
        let fname = host_lock_file_name(host_root)?;
        let file = match open_lock_file(ldir.last(), &fname, false) {
            Ok(f) => f,
            Err(e) if e.os_code == Some(2) || e.code == "SOURCE_NOT_FOUND" => return Ok(false),
            Err(e) => return Err(e.stage("lock")),
        };
        Ok(!try_lock_file(&file, false).map_err(|e| e.stage("lock"))?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_lock_normalizes_path_case_and_blocks_reentry() {
        let tmp = tempfile::tempdir().unwrap();
        let reg = tmp.path().join("reg");
        let host = tmp.path().join("HostDir");
        fs::create_dir_all(&host).unwrap();
        let upper_host = PathBuf::from(host.to_string_lossy().to_uppercase());

        assert!(!HostCreateLock::is_locked(&reg, &host).unwrap());
        let lock = HostCreateLock::try_acquire(&reg, &host).unwrap().unwrap();
        assert!(HostCreateLock::is_locked(&reg, &host).unwrap());
        assert!(HostCreateLock::is_locked(&reg, &upper_host).unwrap());
        assert!(
            HostCreateLock::try_acquire(&reg, &upper_host)
                .unwrap()
                .is_none()
        );
        drop(lock);
        assert!(!HostCreateLock::is_locked(&reg, &host).unwrap());
        assert!(HostCreateLock::try_acquire(&reg, &host).unwrap().is_some());
    }

    #[test]
    fn journal_atomic_write_read_and_delete_roundtrip() {
        let tmp = tempfile::tempdir().unwrap();
        let reg = tmp.path().join("reg");
        let jdir_path = journals_dir(&reg);
        let _r = super::super::ensure_dir(&reg).unwrap();
        let jdir = super::super::ensure_dir(&jdir_path).unwrap();
        let host = tmp.path().join("vol-host");
        fs::create_dir_all(&host).unwrap();
        let vhdx = host.join("storage.vhdx");
        let mount = host.join(crate::MOUNT_NAME);
        fs::create_dir_all(&mount).unwrap();

        let op_id = operation_id();
        let mut j = VolumeJournal::new_creating(
            op_id.clone(),
            op_id.clone(),
            local(&host).unwrap(),
            local(&vhdx).unwrap(),
            local(&mount).unwrap(),
            object_id_of(&host).unwrap(),
            object_id_of(&mount).unwrap(),
            52 << 30,
            false,
        );
        save_journal(jdir.last(), &j).unwrap();
        let loaded = read_journal_in(&reg, &op_id).unwrap();
        assert_eq!(loaded, j);

        j.advance(VolumeStage::Created, "已创建 VHDX");
        save_journal(jdir.last(), &j).unwrap();
        let loaded2 = read_journal_in(&reg, &op_id).unwrap();
        assert_eq!(loaded2.stage, VolumeStage::Created);
        assert_eq!(loaded2.completed_stages, vec![VolumeStage::Created]);

        assert!(delete_journal(jdir.last(), &op_id).unwrap());
        assert!(!delete_journal(jdir.last(), &op_id).unwrap());
    }
}
