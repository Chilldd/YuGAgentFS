use super::{super::*, record::normalize_rel_path};
use std::{
    collections::HashSet,
    thread,
    time::{Duration, Instant},
};

pub(in crate::workspace) struct WorkspaceLock {
    _file: File,
}

impl WorkspaceLock {
    pub(in crate::workspace) fn try_acquire(workspace_id: &str) -> Result<Option<Self>> {
        let locks_dir = volume::registry()?.join("locks");
        let _home = volume::ensure_dir(parent(&locks_dir)?)?;
        let dir = volume::ensure_dir(&locks_dir)?;
        let lock_name = format!(".ws-{}.lock", digest(workspace_id));
        let file = open_lock_file(dir.last(), &lock_name, true).map_err(|e| e.stage("lock"))?;
        if try_lock_file(&file, true).map_err(|e| e.stage("lock"))? {
            Ok(Some(Self { _file: file }))
        } else {
            Ok(None)
        }
    }
}

const ACTIVITY_LOCK_RETRY_INTERVAL: Duration = Duration::from_millis(100);
const ACTIVITY_LOCK_POLL_SLICE: Duration = Duration::from_millis(25);
const ACTIVITY_LOCK_TIMEOUT: Duration = Duration::from_millis(1000);

fn probe_cargo_lock_once(dir: &File, lock_path: &Path) -> Result<bool> {
    let ro = match open_lock_file(dir, ".cargo-lock", false) {
        Ok(f) => f,
        Err(e) if is_not_found(&e) => return Ok(true),
        Err(e) if matches!(e.os_code, Some(32 | 33)) => return Ok(false),
        Err(e) => return Err(e.at(lock_path)),
    };
    match try_lock_file(&ro, true) {
        Ok(acquired) => Ok(acquired),
        Err(e) if e.os_code == Some(5) => {
            drop(ro);
            let rw = match open_lock_file(dir, ".cargo-lock", true) {
                Ok(f) => f,
                Err(e) if is_not_found(&e) => return Ok(true),
                Err(e) if matches!(e.os_code, Some(32 | 33)) => return Ok(false),
                Err(e) => return Err(e.at(lock_path)),
            };
            try_lock_file(&rw, true).map_err(|e| e.at(lock_path))
        }
        Err(e) if matches!(e.os_code, Some(32 | 33)) => Ok(false),
        Err(e) => Err(e.at(lock_path)),
    }
}

fn check_single_cargo_lock(
    dir: &File,
    lock_path: &Path,
    timeout: Duration,
    cancel: &CancelToken,
) -> Result<()> {
    let deadline = Instant::now() + timeout;
    loop {
        cancel.check()?;
        if probe_cargo_lock_once(dir, lock_path)? {
            return Ok(());
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(Error::new(
                "FILE_IN_USE",
                "preflight",
                "检测到活跃的 Cargo 构建锁（.cargo-lock），请等待构建完成后重试",
            )
            .at(lock_path));
        }
        let wait_until = (now + ACTIVITY_LOCK_RETRY_INTERVAL).min(deadline);
        while Instant::now() < wait_until {
            cancel.check()?;
            let remain = wait_until.saturating_duration_since(Instant::now());
            thread::sleep(remain.min(ACTIVITY_LOCK_POLL_SLICE));
        }
    }
}

/// 严格匹配 `operation_id()` 生成的临时对象名：`.yugfs-<pid_hex>-<nanos_hex>-<seq_hex>`。
/// 防止将用户自建的同前缀目录（如 `.yugfs-backup`）误判为引擎临时残留。
pub(in crate::workspace) fn is_operation_temp_name(entry: &str) -> bool {
    let Some(rest) = entry.strip_prefix(".yugfs-") else {
        return false;
    };
    let mut parts = rest.split('-');
    let (Some(pid), Some(nanos), Some(seq), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    let is_lower_hex = |s: &str| {
        !s.is_empty()
            && s.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    };
    is_lower_hex(pid) && is_lower_hex(nanos) && nanos.len() >= 8 && is_lower_hex(seq)
}

pub(super) fn check_cargo_locks_in_target_dir(
    dir_handle: &File,
    dir_path: &Path,
    depth: usize,
    cancel: &CancelToken,
) -> Result<()> {
    cancel.check()?;
    let lock_path = dir_path.join(".cargo-lock");
    check_single_cargo_lock(dir_handle, &lock_path, ACTIVITY_LOCK_TIMEOUT, cancel)?;
    if depth >= 2 {
        return Ok(());
    }
    let children = names(dir_handle, cancel)?;
    for entry in children {
        cancel.check()?;
        if entry.eq_ignore_ascii_case(".git")
            || entry.eq_ignore_ascii_case("node_modules")
            || entry.eq_ignore_ascii_case("deps")
            || entry.eq_ignore_ascii_case("build")
            || entry.eq_ignore_ascii_case("incremental")
            || entry.eq_ignore_ascii_case(".fingerprint")
            || entry.eq_ignore_ascii_case("examples")
        {
            continue;
        }
        let sub = match child(dir_handle, &entry, None, false) {
            Ok(f) => f,
            Err(_) => continue,
        };
        if is_link(&sub).unwrap_or(true) || !sub.metadata().map(|m| m.is_dir()).unwrap_or(false) {
            continue;
        }
        check_cargo_locks_in_target_dir(&sub, &dir_path.join(&entry), depth + 1, cancel)?;
    }
    Ok(())
}

pub(in crate::workspace) fn check_activity_locks(
    source: &Path,
    cache_dirs: &[String],
    activities: &[String],
    cancel: &CancelToken,
) -> Result<()> {
    cancel.check()?;
    let mut check_cargo = false;
    for act in activities {
        match act.as_str() {
            "managed_writer" => {}
            "cargo_profile_lock" => check_cargo = true,
            other => {
                return Err(invalid(&format!("不支持的构建活跃态检查标识：{other}")));
            }
        }
    }
    if !check_cargo {
        return Ok(());
    }

    let mut dirs_to_check: Vec<String> = Vec::with_capacity(cache_dirs.len() + 1);
    let mut seen: HashSet<String> = HashSet::new();
    for rel in cache_dirs.iter().map(String::as_str).chain(["target"]) {
        if rel.is_empty() || rel == "." {
            continue;
        }
        relative(rel)?;
        let norm = rel.replace('\\', "/").to_ascii_lowercase();
        if seen.insert(norm) {
            dirs_to_check.push(rel.to_owned());
        }
    }

    for rel in dirs_to_check {
        cancel.check()?;
        let dir_path = source.join(&rel);
        let dir_chain = match Chain::open(&dir_path) {
            Ok(c) => c,
            Err(e) if is_not_found(&e) => continue,
            Err(e) => return Err(e.at(&dir_path)),
        };
        if !dir_chain.last().metadata()?.is_dir() {
            continue;
        }
        check_cargo_locks_in_target_dir(dir_chain.last(), &dir_path, 0, cancel)?;
    }
    Ok(())
}

fn probe_cargo_locks_in_target_dir_once(
    dir_handle: &File,
    dir_path: &Path,
    depth: usize,
) -> Result<bool> {
    let lock_path = dir_path.join(".cargo-lock");
    if !probe_cargo_lock_once(dir_handle, &lock_path)? {
        return Ok(true);
    }
    if depth >= 2 {
        return Ok(false);
    }
    let cancel = CancelToken::default();
    let children = names(dir_handle, &cancel)?;
    for entry in children {
        if entry.eq_ignore_ascii_case(".git")
            || entry.eq_ignore_ascii_case("node_modules")
            || entry.eq_ignore_ascii_case("deps")
            || entry.eq_ignore_ascii_case("build")
            || entry.eq_ignore_ascii_case("incremental")
            || entry.eq_ignore_ascii_case(".fingerprint")
            || entry.eq_ignore_ascii_case("examples")
        {
            continue;
        }
        let sub = match child(dir_handle, &entry, None, false) {
            Ok(f) => f,
            Err(_) => continue,
        };
        if is_link(&sub).unwrap_or(true) || !sub.metadata().map(|m| m.is_dir()).unwrap_or(false) {
            continue;
        }
        if probe_cargo_locks_in_target_dir_once(&sub, &dir_path.join(&entry), depth + 1)? {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(super) fn has_active_build_lock_once(ws_path: &Path, cache_dirs: &[String]) -> Result<bool> {
    let mut seen: HashSet<String> = HashSet::new();
    for rel in cache_dirs.iter().map(String::as_str).chain(["target"]) {
        let norm = normalize_rel_path(rel);
        if norm.is_empty() || norm == "." {
            continue;
        }
        if relative(&norm).is_err() {
            continue;
        }
        let key = norm.to_ascii_lowercase();
        if !seen.insert(key) {
            continue;
        }
        let dir_path = ws_path.join(&norm);
        let dir_chain = match Chain::open(&dir_path) {
            Ok(c) => c,
            Err(e) if is_not_found(&e) => continue,
            Err(e) => return Err(e.at(&dir_path)),
        };
        if !dir_chain.last().metadata()?.is_dir() {
            continue;
        }
        if probe_cargo_locks_in_target_dir_once(dir_chain.last(), &dir_path, 0)? {
            return Ok(true);
        }
    }
    Ok(false)
}
