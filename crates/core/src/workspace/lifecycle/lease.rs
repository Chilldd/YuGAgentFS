use super::{super::*, record::now_ms};
use windows::Win32::{
    Foundation::{CloseHandle, ERROR_ACCESS_DENIED, STILL_ACTIVE},
    System::Threading::{GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION},
};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct LeaseInfo {
    pub lease_id: String,
    pub workspace_id: String,
    pub holder: String,
    pub purpose: String,
    pub pid: u32,
    pub acquired_at_ms: u64,
    pub active: bool,
    #[serde(default)]
    pub lock_backed: bool,
}

#[derive(Clone, Debug)]
pub struct LeaseAcquireOptions {
    pub repo: PathBuf,
    pub target: String,
    pub all: bool,
    pub holder: String,
    pub purpose: String,
    pub pid: Option<u32>,
}

impl LeaseAcquireOptions {
    pub fn new(
        target: impl Into<String>,
        holder: impl Into<String>,
        purpose: impl Into<String>,
    ) -> Self {
        Self {
            repo: ".".into(),
            target: target.into(),
            all: false,
            holder: holder.into(),
            purpose: purpose.into(),
            pid: None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct LeaseReleaseOptions {
    pub repo: PathBuf,
    pub target: String,
    pub all: bool,
    pub lease_id: String,
}

impl LeaseReleaseOptions {
    pub fn new(target: impl Into<String>, lease_id: impl Into<String>) -> Self {
        Self {
            repo: ".".into(),
            target: target.into(),
            all: false,
            lease_id: lease_id.into(),
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LeaseReleaseResult {
    pub workspace_id: String,
    pub lease_id: String,
    pub released: bool,
}

#[derive(Clone, Debug)]
pub struct LeaseListOptions {
    pub repo: PathBuf,
    pub target: String,
    pub all: bool,
}

impl LeaseListOptions {
    pub fn new(target: impl Into<String>) -> Self {
        Self {
            repo: ".".into(),
            target: target.into(),
            all: false,
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LeaseList {
    pub workspace_id: String,
    pub leases: Vec<LeaseInfo>,
}

pub struct WorkspaceLease {
    info: LeaseInfo,
    _lock_file: File,
    lease_dir: PathBuf,
    released: bool,
}

impl WorkspaceLease {
    pub fn info(&self) -> &LeaseInfo {
        &self.info
    }

    pub fn release(mut self) -> Result<()> {
        self.released = true;
        remove_lease_files(&self.lease_dir, &self.info.lease_id)?;
        Ok(())
    }
}

impl Drop for WorkspaceLease {
    fn drop(&mut self) {
        if !self.released {
            let _ = remove_lease_files(&self.lease_dir, &self.info.lease_id);
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct LeaseRecord {
    pub(super) lease_id: String,
    pub(super) workspace_id: String,
    pub(super) holder: String,
    pub(super) purpose: String,
    pub(super) pid: u32,
    pub(super) acquired_at_ms: u64,
    #[serde(default)]
    pub(super) lock_backed: bool,
}

pub(super) fn validate_lease_text(field: &str, value: &str) -> Result<()> {
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed.len() > 256 || trimmed.chars().any(char::is_control) {
        return Err(invalid(&format!("租约字段 {field} 不能为空或包含控制字符")));
    }
    Ok(())
}

fn lease_dir_for_workspace(workspace_id: &str) -> Result<PathBuf> {
    Ok(volume::registry()?
        .join("leases")
        .join(digest(workspace_id)))
}

pub(super) fn ensure_lease_dir(workspace_id: &str) -> Result<(PathBuf, Chain)> {
    let leases_root = volume::registry()?.join("leases");
    let _home = volume::ensure_dir(parent(&leases_root)?)?;
    let _root = volume::ensure_dir(&leases_root)?;
    let dir_path = leases_root.join(digest(workspace_id));
    let dir = volume::ensure_dir(&dir_path)?;
    Ok((dir_path, dir))
}

fn lease_json_name(lease_id: &str) -> Result<String> {
    let f = format!("{lease_id}.json");
    name(&f)?;
    Ok(f)
}

fn lease_lock_name(lease_id: &str) -> Result<String> {
    let f = format!("{lease_id}.lock");
    name(&f)?;
    Ok(f)
}

fn is_process_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    unsafe {
        match OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
            Ok(handle) => {
                let mut code = 0u32;
                let ok = GetExitCodeProcess(handle, &mut code).is_ok();
                let _ = CloseHandle(handle);
                ok && code == STILL_ACTIVE.0 as u32
            }
            Err(e) if e.code() == ERROR_ACCESS_DENIED.to_hresult() => true,
            Err(_) => false,
        }
    }
}

fn probe_lease_active(lease_dir: &File, rec: &LeaseRecord) -> Result<bool> {
    if rec.lock_backed {
        let lock_file = lease_lock_name(&rec.lease_id)?;
        let f = match open_lock_file(lease_dir, &lock_file, true) {
            Ok(f) => f,
            Err(e) if is_not_found(&e) => return Ok(false),
            Err(e) if matches!(e.os_code, Some(32 | 33)) => return Ok(true),
            Err(e) => return Err(e),
        };
        // 若可立即拿到排他锁，说明原持锁进程已退出或崩溃，租约已失效。
        let acquired = try_lock_file(&f, true)?;
        Ok(!acquired)
    } else if rec.pid != 0 {
        Ok(is_process_alive(rec.pid))
    } else {
        Ok(true)
    }
}

fn remove_lease_files(lease_dir: &Path, lease_id: &str) -> Result<bool> {
    let json_name = lease_json_name(lease_id)?;
    let lock_name = lease_lock_name(lease_id)?;
    let dir = match Chain::plain(lease_dir) {
        Ok(c) => c,
        Err(e) if is_not_found(&e) => return Ok(false),
        Err(e) => return Err(e),
    };
    let mut removed = false;
    match reopen_owned(dir.last(), &json_name) {
        Ok(f) => {
            reject_link(&f)?;
            crate::storage::platform::remove(&f)?;
            removed = true;
        }
        Err(e) if is_not_found(&e) => {}
        Err(e) => return Err(e),
    }
    if let Ok(f) = reopen_owned(dir.last(), &lock_name)
        && !is_link(&f).unwrap_or(true)
    {
        let _ = crate::storage::platform::remove(&f);
    }
    Ok(removed)
}

pub(super) fn cleanup_stale_leases(workspace_id: &str) {
    let Ok(dir_path) = lease_dir_for_workspace(workspace_id) else {
        return;
    };
    let Ok(dir) = Chain::plain(&dir_path) else {
        return;
    };
    let Ok(files) = names(dir.last(), &CancelToken::default()) else {
        return;
    };
    for file in files {
        let Some(lease_id) = file.strip_suffix(".json") else {
            continue;
        };
        let Ok(f) = child(dir.last(), &file, None, true) else {
            continue;
        };
        if is_link(&f).unwrap_or(true) {
            continue;
        }
        let Ok(rec) = serde_json::from_reader::<_, LeaseRecord>(f) else {
            continue;
        };
        if matches!(probe_lease_active(dir.last(), &rec), Ok(false)) {
            let _ = remove_lease_files(&dir_path, lease_id);
        }
    }
    drop(dir);
    if let Ok(fresh_dir) = Chain::plain(&dir_path)
        && names(fresh_dir.last(), &CancelToken::default())
            .map(|v| v.is_empty())
            .unwrap_or(false)
    {
        drop(fresh_dir);
        if let Ok(parent_dir) = Chain::plain(parent(&dir_path).unwrap_or(&dir_path))
            && let Ok(leaf_name) = leaf(&dir_path)
            && let Ok(d) = reopen_owned(parent_dir.last(), leaf_name)
            && !is_link(&d).unwrap_or(true)
        {
            let _ = crate::storage::platform::remove(&d);
        }
    }
}

pub fn inspect_leases(workspace_id: &str) -> Result<Vec<LeaseInfo>> {
    name(workspace_id)?;
    let dir_path = lease_dir_for_workspace(workspace_id)?;
    let dir = match Chain::plain(&dir_path) {
        Ok(c) => c,
        Err(e) if is_not_found(&e) => return Ok(vec![]),
        Err(e) => return Err(e),
    };
    let mut files = names(dir.last(), &CancelToken::default())?;
    files.sort();
    let mut out = vec![];
    for file in files {
        if !file.ends_with(".json") {
            continue;
        }
        let f = match child(dir.last(), &file, None, true) {
            Ok(f) => f,
            Err(e) if is_not_found(&e) => continue,
            Err(e) => return Err(e),
        };
        if is_link(&f)? {
            continue;
        }
        let Ok(rec) = serde_json::from_reader::<_, LeaseRecord>(f) else {
            continue;
        };
        if rec.workspace_id != workspace_id {
            continue;
        }
        let active = probe_lease_active(dir.last(), &rec)?;
        out.push(LeaseInfo {
            lease_id: rec.lease_id,
            workspace_id: rec.workspace_id,
            holder: rec.holder,
            purpose: rec.purpose,
            pid: rec.pid,
            acquired_at_ms: rec.acquired_at_ms,
            active,
            lock_backed: rec.lock_backed,
        });
    }
    out.sort_by_key(|l| (l.acquired_at_ms, l.lease_id.clone()));
    Ok(out)
}

pub fn acquire_lease_by_id(
    workspace_id: &str,
    holder: &str,
    purpose: &str,
) -> Result<WorkspaceLease> {
    name(workspace_id)?;
    validate_lease_text("holder", holder)?;
    validate_lease_text("purpose", purpose)?;
    let _guard = WorkspaceLock::try_acquire(workspace_id)?
        .ok_or_else(|| Error::new("WORKSPACE_IN_USE", "lock", "工作空间正在执行排他操作"))?;
    cleanup_stale_leases(workspace_id);
    let (lease_dir, dir) = ensure_lease_dir(workspace_id)?;
    let lease_id = format!("lease-{}", operation_id());
    let lock_name = lease_lock_name(&lease_id)?;
    let json_name = lease_json_name(&lease_id)?;

    let lock_file = open_lock_file(dir.last(), &lock_name, true).map_err(|e| e.stage("lock"))?;
    if !try_lock_file(&lock_file, true).map_err(|e| e.stage("lock"))? {
        return Err(Error::new(
            "WORKSPACE_IN_USE",
            "lock",
            "无法获取工作空间租约锁",
        ));
    }

    let rec = LeaseRecord {
        lease_id: lease_id.clone(),
        workspace_id: workspace_id.to_owned(),
        holder: holder.trim().to_owned(),
        purpose: purpose.trim().to_owned(),
        pid: std::process::id(),
        acquired_at_ms: now_ms(),
        lock_backed: true,
    };

    let tmp_name = format!(".lease-{}.tmp", operation_id());
    let mut temp = child(dir.last(), &tmp_name, Some(false), false)?;
    if let Err(mut e) = write(&mut temp, &rec).and_then(|_| publish(&temp, dir.last(), &json_name))
    {
        if let Err(cleanup) = crate::storage::platform::remove(&temp) {
            e.message.push_str(&format!("，临时租约清理失败 {cleanup}"));
        }
        return Err(e);
    }

    let info = LeaseInfo {
        lease_id: rec.lease_id,
        workspace_id: rec.workspace_id,
        holder: rec.holder,
        purpose: rec.purpose,
        pid: rec.pid,
        acquired_at_ms: rec.acquired_at_ms,
        active: true,
        lock_backed: true,
    };

    Ok(WorkspaceLease {
        info,
        _lock_file: lock_file,
        lease_dir,
        released: false,
    })
}

pub(super) fn acquire_external_lease_by_id(
    workspace_id: &str,
    holder: &str,
    purpose: &str,
    pid: Option<u32>,
) -> Result<LeaseInfo> {
    if let Some(pid) = pid
        && (pid == 0 || !is_process_alive(pid))
    {
        return Err(invalid("指定的租约宿主 PID 无效或进程已退出"));
    }
    cleanup_stale_leases(workspace_id);
    let (_lease_dir, dir) = ensure_lease_dir(workspace_id)?;
    let lease_id = format!("lease-{}", operation_id());
    let json_name = lease_json_name(&lease_id)?;
    let rec = LeaseRecord {
        lease_id: lease_id.clone(),
        workspace_id: workspace_id.to_owned(),
        holder: holder.trim().to_owned(),
        purpose: purpose.trim().to_owned(),
        pid: pid.unwrap_or(0),
        acquired_at_ms: now_ms(),
        lock_backed: false,
    };
    let tmp_name = format!(".lease-{}.tmp", operation_id());
    let mut temp = child(dir.last(), &tmp_name, Some(false), false)?;
    if let Err(mut e) = write(&mut temp, &rec).and_then(|_| publish(&temp, dir.last(), &json_name))
    {
        if let Err(cleanup) = crate::storage::platform::remove(&temp) {
            e.message.push_str(&format!("，临时租约清理失败 {cleanup}"));
        }
        return Err(e);
    }
    Ok(LeaseInfo {
        lease_id: rec.lease_id,
        workspace_id: rec.workspace_id,
        holder: rec.holder,
        purpose: rec.purpose,
        pid: rec.pid,
        acquired_at_ms: rec.acquired_at_ms,
        active: true,
        lock_backed: false,
    })
}

pub fn release_lease_by_id(workspace_id: &str, lease_id: &str) -> Result<LeaseReleaseResult> {
    name(workspace_id)?;
    name(lease_id)?;
    let dir_path = lease_dir_for_workspace(workspace_id)?;
    let dir = match Chain::plain(&dir_path) {
        Ok(c) => c,
        Err(e) if is_not_found(&e) => {
            return Ok(LeaseReleaseResult {
                workspace_id: workspace_id.to_owned(),
                lease_id: lease_id.to_owned(),
                released: false,
            });
        }
        Err(e) => return Err(e),
    };
    let json_name = lease_json_name(lease_id)?;
    if let Ok(f) = child(dir.last(), &json_name, None, true)
        && !is_link(&f)?
        && let Ok(rec) = serde_json::from_reader::<_, LeaseRecord>(f)
        && rec.lock_backed
        && probe_lease_active(dir.last(), &rec)?
    {
        return Err(Error::new(
            "WORKSPACE_IN_USE",
            "lock",
            format!(
                "租约 {lease_id} 正由进程 PID {}（{}）持有系统文件锁，请由持锁方释放或等待其退出",
                rec.pid, rec.holder
            ),
        ));
    }
    let released = remove_lease_files(&dir_path, lease_id)?;
    cleanup_stale_leases(workspace_id);
    Ok(LeaseReleaseResult {
        workspace_id: workspace_id.to_owned(),
        lease_id: lease_id.to_owned(),
        released,
    })
}

pub(super) fn format_leases_summary(leases: &[LeaseInfo]) -> String {
    leases
        .iter()
        .take(3)
        .map(|l| {
            format!(
                "{}[holder={}, purpose={}, pid={}]",
                l.lease_id, l.holder, l.purpose, l.pid
            )
        })
        .collect::<Vec<_>>()
        .join("; ")
}
