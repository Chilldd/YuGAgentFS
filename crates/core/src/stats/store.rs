//! 本地 SQLite 统计存储、路径安全预检、schema 迁移与故障诊断。

use super::{
    collector::now_utc_ms,
    event::{
        BuildIdentity, DeepSample, OperationEvent, STATS_SCHEMA_VERSION, StatsDiagnosticEntry,
        StatsStatus, VolumeSample, current_build_identity,
    },
};
use crate::{
    Error, Result,
    storage::platform::{Chain, local, open_lock_file, reject_link, try_lock_file},
    unsafe_path,
};
use rusqlite::{Connection, ErrorCode, OpenFlags, TransactionBehavior, params};
use std::{
    fs::{self, File, OpenOptions},
    io::{BufRead, BufReader, Write},
    os::windows::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant},
};
use windows::Win32::Storage::FileSystem::{FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES};

/// 单次 SQLite 锁等待上限（无竞争时 0 开销；高并发下吸收多进程冷启动与短事务争用）。
const BUSY_TIMEOUT_MS: u64 = 3_000;
/// 跨进程冷启动初始化锁与 SQLite 事务瞬态忙重试总上限。
const SQLITE_RETRY_MAX_WAIT_MS: u64 = 5_000;
const STATS_DIR_NAME: &str = "stats";
const STATS_DB_FILE: &str = "observability.sqlite3";
const STATS_INIT_LOCK_FILE: &str = ".stats-init.lock";
const STATS_DIAGNOSTICS_FILE: &str = "diagnostics.jsonl";
const MAX_DIAGNOSTICS_FILE_BYTES: u64 = 64 * 1024;
const KEEP_DIAGNOSTICS_ON_TRIM: usize = 50;
const RECENT_DIAGNOSTICS_LIMIT: usize = 20;

static PROCESS_WRITE_FAILURES: AtomicU64 = AtomicU64::new(0);
static LAST_DIAGNOSTIC: Mutex<Option<String>> = Mutex::new(None);
static SUPPRESS_UNISOLATED_ENV_STATS: AtomicBool = AtomicBool::new(false);

/// 抑制未显式设置 `YUGFS_STATS` 或 `YUGFS_HOME` 时的默认统计落盘。
/// 供集成测试进程调用，避免测试事件写入本机用户的真实统计数据库。
pub fn suppress_unisolated_env_stats() {
    SUPPRESS_UNISOLATED_ENV_STATS.store(true, Ordering::Relaxed);
}

/// 记录本进程统计写入失败诊断，并在具备本地统计目录时持久化到独立诊断日志（CLI 退出不丢失）。
pub(crate) fn record_diagnostic_for(
    cfg: Option<&StatsConfig>,
    operation_id: Option<&str>,
    operation_kind: Option<&str>,
    stage: &str,
    error_code: &str,
    msg: impl Into<String>,
) {
    let message = msg.into();
    PROCESS_WRITE_FAILURES.fetch_add(1, Ordering::Relaxed);
    if let Ok(mut guard) = LAST_DIAGNOSTIC.lock() {
        *guard = Some(message.clone());
    }
    if let Some(cfg) = cfg {
        let entry = StatsDiagnosticEntry {
            timestamp_utc_ms: now_utc_ms(),
            pid: std::process::id(),
            operation_id: operation_id.filter(|s| !s.is_empty()).map(str::to_owned),
            operation_kind: operation_kind.filter(|s| !s.is_empty()).map(str::to_owned),
            stage: stage.to_owned(),
            error_code: error_code.to_owned(),
            message,
        };
        let _ = append_persisted_diagnostic(cfg, &entry);
    }
}

/// 读取本进程统计写入失败次数与最近诊断信息。
pub fn process_diagnostics() -> (u64, Option<String>) {
    let count = PROCESS_WRITE_FAILURES.load(Ordering::Relaxed);
    let last = LAST_DIAGNOSTIC.lock().ok().and_then(|g| g.clone());
    (count, last)
}

fn is_unc_path(path: &Path) -> bool {
    let s = path.to_string_lossy();
    (s.starts_with(r"\\") && !s.starts_with(r"\\?\"))
        || s.to_ascii_uppercase().starts_with(r"\\?\UNC\")
}

fn append_persisted_diagnostic(cfg: &StatsConfig, entry: &StatsDiagnosticEntry) -> Result<()> {
    let diag_path = cfg.diagnostics_path();
    if is_unc_path(&diag_path) {
        return Err(unsafe_path("禁止在网络共享路径上写入统计诊断日志"));
    }
    let stats_dir = diag_path
        .parent()
        .ok_or_else(|| unsafe_path("统计诊断路径缺少父目录"))?;
    ensure_safe_stats_dir(&cfg.home_dir, stats_dir, true)?;

    if diag_path.exists() {
        verify_regular_non_link_file(&diag_path)?;
    }

    let line = serde_json::to_string(entry)
        .map_err(|e| Error::new("IO_ERROR", "stats", format!("序列化统计诊断失败：{e}")))?;
    let mut f = OpenOptions::new()
        .create(true)
        .append(true)
        .share_mode(7)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
        .open(&diag_path)?;
    reject_link(&f)?;
    writeln!(f, "{line}")?;
    f.flush()?;

    if f.metadata()
        .is_ok_and(|m| m.len() > MAX_DIAGNOSTICS_FILE_BYTES)
    {
        drop(f);
        let _ = trim_persisted_diagnostics(stats_dir, &diag_path);
    }
    Ok(())
}

fn trim_persisted_diagnostics(stats_dir: &Path, diag_path: &Path) -> Result<()> {
    let Ok(_lock) = try_acquire_init_lock_once(stats_dir) else {
        return Ok(());
    };
    let Ok(f) = OpenOptions::new()
        .read(true)
        .share_mode(7)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
        .open(diag_path)
    else {
        return Ok(());
    };
    if reject_link(&f).is_err() {
        return Ok(());
    }
    let lines: Vec<String> = BufReader::new(f)
        .lines()
        .map_while(|l| l.ok())
        .filter(|l| !l.trim().is_empty())
        .collect();
    if lines.len() <= KEEP_DIAGNOSTICS_ON_TRIM {
        return Ok(());
    }
    let keep = &lines[lines.len() - KEEP_DIAGNOSTICS_ON_TRIM..];
    let tmp = stats_dir.join(format!(".diag-trim-{}.tmp", std::process::id()));
    if let Ok(mut out) = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
        .open(&tmp)
    {
        for l in keep {
            let _ = writeln!(out, "{l}");
        }
        let _ = out.flush();
        drop(out);
        let _ = fs::rename(&tmp, diag_path);
        let _ = fs::remove_file(&tmp);
    }
    Ok(())
}

/// 只读加载持久化统计诊断日志（文件不存在时不创建任何目录或文件）。
pub fn read_persisted_diagnostics(cfg: &StatsConfig) -> (u64, Vec<StatsDiagnosticEntry>) {
    let diag_path = cfg.diagnostics_path();
    if !diag_path.exists() || is_unc_path(&diag_path) {
        return (0, Vec::new());
    }
    let Some(stats_dir) = diag_path.parent() else {
        return (0, Vec::new());
    };
    if ensure_safe_stats_dir(&cfg.home_dir, stats_dir, false).is_err() {
        return (0, Vec::new());
    }
    let Ok(f) = OpenOptions::new()
        .read(true)
        .share_mode(7)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
        .open(&diag_path)
    else {
        return (0, Vec::new());
    };
    if reject_link(&f).is_err() || !f.metadata().is_ok_and(|m| m.is_file()) {
        return (0, Vec::new());
    }
    let mut entries = Vec::new();
    for line in BufReader::new(f).lines().map_while(|l| l.ok()) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(entry) = serde_json::from_str::<StatsDiagnosticEntry>(trimmed) {
            entries.push(entry);
        }
    }
    let total = entries.len() as u64;
    let recent: Vec<StatsDiagnosticEntry> = entries
        .into_iter()
        .rev()
        .take(RECENT_DIAGNOSTICS_LIMIT)
        .collect();
    (total, recent)
}

/// 统计子系统配置（从环境变量与标准目录解析，零全局可变状态依赖）。
#[derive(Debug, Clone)]
pub struct StatsConfig {
    pub enabled: bool,
    pub hide_project_name: bool,
    pub home_dir: PathBuf,
    pub db_path: PathBuf,
}

fn resolve_stats_enabled(
    env_stats: Option<&str>,
    has_isolated_home: bool,
    suppressed: bool,
) -> bool {
    match env_stats {
        Some(v) => !matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "off" | "0" | "false" | "no"
        ),
        None => {
            if suppressed {
                has_isolated_home
            } else {
                true
            }
        }
    }
}

impl StatsConfig {
    /// 从当前环境（`YUGFS_STATS`、`YUGFS_STATS_HIDE_PROJECT_NAME`、`YUGFS_HOME` / `LOCALAPPDATA`）解析配置。
    pub fn from_env() -> Result<Self> {
        let env_stats = std::env::var("YUGFS_STATS").ok();
        let has_isolated_home = std::env::var_os("YUGFS_HOME").is_some();
        let suppressed = cfg!(test) || SUPPRESS_UNISOLATED_ENV_STATS.load(Ordering::Relaxed);
        let enabled = resolve_stats_enabled(env_stats.as_deref(), has_isolated_home, suppressed);
        let hide_project_name = match std::env::var("YUGFS_STATS_HIDE_PROJECT_NAME") {
            Ok(v) => matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            ),
            Err(_) => false,
        };
        let home_dir = resolve_home_dir()?;
        let db_path = home_dir.join(STATS_DIR_NAME).join(STATS_DB_FILE);
        Ok(Self {
            enabled,
            hide_project_name,
            home_dir,
            db_path,
        })
    }

    /// 基于指定 `home_dir` 构造配置（用于测试与嵌入式 Library 隔离）。
    pub fn with_home(home_dir: impl AsRef<Path>) -> Result<Self> {
        let home = local(home_dir.as_ref())?;
        let db_path = home.join(STATS_DIR_NAME).join(STATS_DB_FILE);
        Ok(Self {
            enabled: true,
            hide_project_name: false,
            home_dir: home,
            db_path,
        })
    }

    /// 持久化统计写入失败诊断日志路径（独立于 SQLite，位于 `stats/diagnostics.jsonl`）。
    pub fn diagnostics_path(&self) -> PathBuf {
        self.home_dir
            .join(STATS_DIR_NAME)
            .join(STATS_DIAGNOSTICS_FILE)
    }
}

pub(crate) fn resolve_home_dir() -> Result<PathBuf> {
    let raw = if let Some(v) = std::env::var_os("YUGFS_HOME") {
        PathBuf::from(v)
    } else {
        PathBuf::from(
            std::env::var_os("LOCALAPPDATA")
                .ok_or_else(|| unsafe_path("未找到本地应用数据目录"))?,
        )
        .join("YuG-Agents-FS")
    };
    let s = raw.to_string_lossy();
    if s.starts_with(r"\\") && !s.starts_with(r"\\?\") {
        return Err(unsafe_path("禁止在网络共享路径上初始化统计数据库"));
    }
    if s.to_ascii_uppercase().starts_with(r"\\?\UNC\") {
        return Err(unsafe_path("禁止在 UNC 网络路径上初始化统计数据库"));
    }
    local(&raw)
}

fn ensure_safe_stats_dir(home_dir: &Path, stats_dir: &Path, create_dir: bool) -> Result<()> {
    if create_dir {
        if !home_dir.exists() {
            fs::create_dir_all(home_dir)?;
        }
        Chain::plain(home_dir)?;
        if !stats_dir.exists() {
            fs::create_dir_all(stats_dir)?;
        }
        Chain::plain(stats_dir)?;
    } else if stats_dir.exists() {
        Chain::plain(stats_dir)?;
    }
    Ok(())
}

fn verify_regular_non_link_file(path: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() || meta.is_dir() {
        return Err(unsafe_path("统计文件路径不允许为目录或符号链接").at(path));
    }
    // 仅请求 FILE_READ_ATTRIBUTES 且允许全部共享模式，绝不与 SQLite 锁产生冲突
    let file = OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES.0)
        .share_mode(7)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
        .open(path)?;
    reject_link(&file)?;
    Ok(())
}

/// 打开前路径安全检查：确保已有目录链与目标文件不是重解析点（符号链接/Junction）。
fn verify_safe_db_path(cfg: &StatsConfig, create_dir: bool) -> Result<()> {
    if is_unc_path(&cfg.db_path) {
        return Err(unsafe_path("禁止在网络共享路径上打开统计数据库"));
    }
    let stats_dir = cfg
        .db_path
        .parent()
        .ok_or_else(|| unsafe_path("统计数据库路径缺少父目录"))?;
    ensure_safe_stats_dir(&cfg.home_dir, stats_dir, create_dir)?;

    if cfg.db_path.exists() {
        verify_regular_non_link_file(&cfg.db_path)?;
    }
    Ok(())
}

fn is_sqlite_transient_busy(e: &rusqlite::Error) -> bool {
    matches!(
        e,
        rusqlite::Error::SqliteFailure(err, _)
            if matches!(err.code, ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked)
                || (err.extended_code & 0xFF) == 15 // SQLITE_PROTOCOL
    )
}

/// 对 SQLite 瞬态锁竞争（`SQLITE_BUSY` / `SQLITE_LOCKED` / `SQLITE_PROTOCOL`）执行有界抖动退避重试。
pub(crate) fn retry_sqlite<T, F>(mut op: F) -> Result<T>
where
    F: FnMut() -> rusqlite::Result<T>,
{
    let start = Instant::now();
    let max_wait = Duration::from_millis(SQLITE_RETRY_MAX_WAIT_MS);
    let pid = u64::from(std::process::id());
    let mut attempt = 0u32;
    loop {
        match op() {
            Ok(v) => return Ok(v),
            Err(e) if is_sqlite_transient_busy(&e) && start.elapsed() < max_wait => {
                let base = (2u64 << attempt.min(5)).min(64);
                let jitter = (pid.wrapping_mul(7).wrapping_add(u64::from(attempt) * 13)) % 19;
                let sleep_ms = (base + jitter).min(90);
                attempt = attempt.saturating_add(1);
                thread::sleep(Duration::from_millis(sleep_ms));
            }
            Err(e) => return Err(sqlite_err(e)),
        }
    }
}

fn try_acquire_init_lock_once(stats_dir: &Path) -> Result<Option<File>> {
    let dir_chain = Chain::plain(stats_dir)?;
    let lock_file = open_lock_file(dir_chain.last(), STATS_INIT_LOCK_FILE, true)?;
    if try_lock_file(&lock_file, true)? {
        Ok(Some(lock_file))
    } else {
        Ok(None)
    }
}

/// 跨进程冷启动与迁移初始化排他锁（仅在首次建库、切换 WAL 或执行 Schema 迁移时获取；
/// 常态 WAL + 最新 Schema 快速路径完全不触碰该锁；释放时仅关闭句柄，不删除锁文件以规避 Windows DELETE_PENDING 竞态）。
fn acquire_init_lock(stats_dir: &Path) -> Result<File> {
    let dir_chain = Chain::plain(stats_dir)?;
    let lock_file = open_lock_file(dir_chain.last(), STATS_INIT_LOCK_FILE, true)?;
    let start = Instant::now();
    let max_wait = Duration::from_millis(SQLITE_RETRY_MAX_WAIT_MS);
    let pid = u64::from(std::process::id());
    let mut attempt = 0u32;
    loop {
        if try_lock_file(&lock_file, true)? {
            return Ok(lock_file);
        }
        if start.elapsed() >= max_wait {
            return Err(Error::new(
                "STATS_DB_LOCKED",
                "stats",
                "等待统计数据库初始化锁超时",
            ));
        }
        let base = (2u64 << attempt.min(5)).min(50);
        let jitter = (pid.wrapping_mul(11).wrapping_add(u64::from(attempt) * 7)) % 13;
        attempt = attempt.saturating_add(1);
        thread::sleep(Duration::from_millis(base + jitter));
    }
}

/// 受控 `u64 -> i64` 转换；超出 `i64::MAX` 返回 `None` 避免静默回绕。
pub(crate) fn u64_to_i64(v: u64) -> Option<i64> {
    i64::try_from(v).ok()
}

pub(crate) fn opt_u64_to_i64(v: Option<u64>, complete: &mut bool) -> Option<i64> {
    match v {
        None => None,
        Some(n) => match i64::try_from(n) {
            Ok(i) => Some(i),
            Err(_) => {
                *complete = false;
                None
            }
        },
    }
}

pub(crate) fn i64_to_u64(v: i64) -> Option<u64> {
    u64::try_from(v).ok()
}

/// SQLite 本地统计存储句柄。
pub struct StatsStore {
    conn: Connection,
}

impl StatsStore {
    /// 以可写模式打开统计库并执行幂等迁移（必要时创建 `stats/` 目录）。
    ///
    /// - 常态快速路径（数据库已存在、已处于 WAL 且 schema 为最新）：零锁文件开销，直接执行短事务。
    /// - 冷启动/WAL 切换/Schema 迁移路径：通过跨进程文件锁串行化初始化，彻底消除并发 `SQLITE_BUSY` 丢记录问题。
    pub fn open_write(cfg: &StatsConfig) -> Result<Self> {
        if !cfg.enabled {
            return Err(Error::new("STATS_DISABLED", "stats", "本地统计已禁用"));
        }
        verify_safe_db_path(cfg, true)?;
        let stats_dir = cfg
            .db_path
            .parent()
            .ok_or_else(|| unsafe_path("统计数据库路径缺少父目录"))?;
        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX;

        // 首次建库冷启动路径：先持有跨进程初始化锁再建库、切 WAL、建表，避免多进程同时升级锁死锁
        if !cfg.db_path.exists() {
            let _init_lock = acquire_init_lock(stats_dir)?;
            let conn = retry_sqlite(|| Connection::open_with_flags(&cfg.db_path, flags))?;
            configure_connection_base(&conn, true)?;
            ensure_wal_and_migrated_locked(&conn)?;
            return Ok(Self { conn });
        }

        let conn = retry_sqlite(|| Connection::open_with_flags(&cfg.db_path, flags))?;
        configure_connection_base(&conn, true)?;

        // 快速路径检查：若已处于 WAL 且版本一致，无需获取初始化锁
        if let Ok((mode, ver)) = probe_journal_and_version(&conn) {
            if ver > STATS_SCHEMA_VERSION {
                return Err(unsupported_schema_err(ver, "已禁用写入"));
            }
            if mode.eq_ignore_ascii_case("wal") && ver == STATS_SCHEMA_VERSION {
                return Ok(Self { conn });
            }
        }

        // 需要切换 WAL 或迁移（或并发初始化期间探测受阻）：获取跨进程初始化锁后幂等收口
        let _init_lock = acquire_init_lock(stats_dir)?;
        ensure_wal_and_migrated_locked(&conn)?;
        Ok(Self { conn })
    }

    /// 以只读模式打开统计库；文件不存在时返回 `Ok(None)`（不创建任何目录或文件）。
    pub fn open_read(cfg: &StatsConfig) -> Result<Option<Self>> {
        if !cfg.db_path.exists() {
            return Ok(None);
        }
        verify_safe_db_path(cfg, false)?;
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = retry_sqlite(|| Connection::open_with_flags(&cfg.db_path, flags))?;
        configure_connection_base(&conn, false)?;
        let ver = read_schema_version(&conn)?;
        if ver > STATS_SCHEMA_VERSION {
            return Err(unsupported_schema_err(ver, "已拒绝读取"));
        }
        Ok(Some(Self { conn }))
    }

    /// 以可写模式打开已存在的统计库（用于显式 `prune`），文件不存在返回 `Ok(None)`。
    pub fn open_existing_write(cfg: &StatsConfig) -> Result<Option<Self>> {
        if !cfg.db_path.exists() {
            return Ok(None);
        }
        verify_safe_db_path(cfg, false)?;
        let stats_dir = cfg
            .db_path
            .parent()
            .ok_or_else(|| unsafe_path("统计数据库路径缺少父目录"))?;
        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = retry_sqlite(|| Connection::open_with_flags(&cfg.db_path, flags))?;
        configure_connection_base(&conn, true)?;
        if let Ok((mode, ver)) = probe_journal_and_version(&conn) {
            if ver > STATS_SCHEMA_VERSION {
                return Err(unsupported_schema_err(ver, "禁止修改"));
            }
            if mode.eq_ignore_ascii_case("wal") && ver == STATS_SCHEMA_VERSION {
                return Ok(Some(Self { conn }));
            }
        }
        let _init_lock = acquire_init_lock(stats_dir)?;
        ensure_wal_and_migrated_locked(&conn)?;
        Ok(Some(Self { conn }))
    }

    pub(crate) fn conn(&self) -> &Connection {
        &self.conn
    }

    /// 查询指定卷最近一次容量采样时间（毫秒），用于多进程协作限频。
    pub fn latest_volume_sample_time(&self, volume_id: &str) -> Option<u64> {
        self.conn
            .query_row(
                "SELECT MAX(sampled_at_utc_ms) FROM volume_samples WHERE volume_id = ?1",
                params![volume_id],
                |r| r.get::<_, Option<i64>>(0),
            )
            .ok()
            .flatten()
            .and_then(i64_to_u64)
    }

    /// 单次短事务写入终态操作事件（幂等：`operation_id` 冲突时忽略，不重复计数；带瞬态锁冲突重试）。
    pub fn record_operation(&mut self, build: &BuildIdentity, ev: &OperationEvent) -> Result<()> {
        let mut complete = ev.data_complete;
        let started = u64_to_i64(ev.started_at_utc_ms).unwrap_or(i64::MAX);
        let finished = u64_to_i64(ev.finished_at_utc_ms).unwrap_or(i64::MAX);
        let duration = u64_to_i64(ev.duration_ms).unwrap_or_else(|| {
            complete = false;
            i64::MAX
        });
        let scanned_files = opt_u64_to_i64(ev.scanned_files, &mut complete);
        let logical_bytes = opt_u64_to_i64(ev.logical_bytes, &mut complete);
        let cloned_bytes = opt_u64_to_i64(ev.cloned_bytes, &mut complete);
        let written_bytes = opt_u64_to_i64(ev.written_bytes, &mut complete);
        let partial_bytes = opt_u64_to_i64(ev.partial_bytes, &mut complete);
        let recovered_items = opt_u64_to_i64(ev.recovered_items, &mut complete);

        retry_sqlite(|| {
            let tx = self
                .conn
                .transaction_with_behavior(TransactionBehavior::Immediate)?;
            upsert_build_sql(&tx, build, ev.started_at_utc_ms)?;
            if let Some(pid) = ev.project_id.as_deref() {
                upsert_project_sql(
                    &tx,
                    pid,
                    ev.project_display_name.as_deref(),
                    ev.started_at_utc_ms,
                    ev.finished_at_utc_ms,
                )?;
            }
            tx.execute(
                "INSERT OR IGNORE INTO operation_events (
                    operation_id, build_id, project_id, workspace_id, volume_id, kind,
                    started_at_utc_ms, finished_at_utc_ms, status, duration_ms,
                    requested_mode, actual_mode, clone_supported, clone_verified,
                    scanned_files, logical_bytes, cloned_bytes, written_bytes, partial_bytes,
                    recovered_items, counts_json, timings_json, error_code, error_stage,
                    runtime_env, data_complete, event_schema_version
                ) VALUES (
                    ?1, ?2, ?3, ?4, ?5, ?6,
                    ?7, ?8, ?9, ?10,
                    ?11, ?12, ?13, ?14,
                    ?15, ?16, ?17, ?18, ?19,
                    ?20, ?21, ?22, ?23, ?24,
                    ?25, ?26, ?27
                )",
                params![
                    ev.operation_id,
                    ev.build_id,
                    ev.project_id,
                    ev.workspace_id,
                    ev.volume_id,
                    ev.kind,
                    started,
                    finished,
                    ev.status.as_str(),
                    duration,
                    ev.requested_mode,
                    ev.actual_mode,
                    ev.clone_supported.map(i64::from),
                    ev.clone_verified.map(i64::from),
                    scanned_files,
                    logical_bytes,
                    cloned_bytes,
                    written_bytes,
                    partial_bytes,
                    recovered_items,
                    ev.counts_json,
                    ev.timings_json,
                    ev.error_code,
                    ev.error_stage,
                    ev.runtime_env,
                    i64::from(complete),
                    i64::from(ev.event_schema_version),
                ],
            )?;
            tx.commit()
        })
    }

    /// 持久化单条卷容量采样点（带瞬态锁冲突重试）。
    pub fn record_volume_sample(
        &mut self,
        build: &BuildIdentity,
        sample: &VolumeSample,
    ) -> Result<()> {
        let mut _ignored = true;
        let virtual_bytes = opt_u64_to_i64(sample.virtual_bytes, &mut _ignored);
        let volume_used_bytes = opt_u64_to_i64(sample.volume_used_bytes, &mut _ignored);
        let volume_free_bytes = opt_u64_to_i64(sample.volume_free_bytes, &mut _ignored);
        let image_length = opt_u64_to_i64(sample.image_length, &mut _ignored);
        let host_allocated_bytes = opt_u64_to_i64(sample.host_allocated_bytes, &mut _ignored);
        let host_free_bytes = opt_u64_to_i64(sample.host_free_bytes, &mut _ignored);

        retry_sqlite(|| {
            let tx = self
                .conn
                .transaction_with_behavior(TransactionBehavior::Immediate)?;
            upsert_build_sql(&tx, build, sample.sampled_at_utc_ms)?;
            tx.execute(
                "INSERT OR IGNORE INTO volume_samples (
                    sample_id, volume_id, image_generation, build_id, operation_id,
                    sampled_at_utc_ms, managed, is_physical_dev_drive,
                    virtual_bytes, volume_used_bytes, volume_free_bytes,
                    image_length, host_allocated_bytes, host_free_bytes,
                    image_sparse, sample_status, trigger
                ) VALUES (
                    ?1, ?2, ?3, ?4, ?5,
                    ?6, ?7, ?8,
                    ?9, ?10, ?11,
                    ?12, ?13, ?14,
                    ?15, ?16, ?17
                )",
                params![
                    sample.sample_id,
                    sample.volume_id,
                    sample.image_generation,
                    sample.build_id,
                    sample.operation_id,
                    u64_to_i64(sample.sampled_at_utc_ms).unwrap_or(i64::MAX),
                    i64::from(sample.managed),
                    i64::from(sample.is_physical_dev_drive),
                    virtual_bytes,
                    volume_used_bytes,
                    volume_free_bytes,
                    image_length,
                    host_allocated_bytes,
                    host_free_bytes,
                    sample.image_sparse.map(i64::from),
                    sample.sample_status,
                    sample.trigger,
                ],
            )?;
            tx.commit()
        })
    }

    /// 持久化深度物理簇采样快照（带瞬态锁冲突重试）。
    pub fn record_deep_sample(&mut self, build: &BuildIdentity, sample: &DeepSample) -> Result<()> {
        let caveats_json = serde_json::to_string(&sample.caveats).unwrap_or_else(|_| "[]".into());
        retry_sqlite(|| {
            let tx = self
                .conn
                .transaction_with_behavior(TransactionBehavior::Immediate)?;
            upsert_build_sql(&tx, build, sample.sampled_at_utc_ms)?;
            tx.execute(
                "INSERT OR IGNORE INTO deep_samples (
                    sample_id, scope_kind, scope_id, project_id, workspace_id, volume_id,
                    scope_definition, sampled_at_utc_ms,
                    build_id, logical_bytes, deduped_physical_bytes, shared_physical_bytes,
                    unique_physical_bytes, unallocated_bytes, file_count, failed_count,
                    skipped_links, measurement_complete, probe_ms, caveats_json
                ) VALUES (
                    ?1, ?2, ?3, ?4, ?5, ?6,
                    ?7, ?8,
                    ?9, ?10, ?11, ?12,
                    ?13, ?14, ?15, ?16,
                    ?17, ?18, ?19, ?20
                )",
                params![
                    sample.sample_id,
                    sample.scope_kind,
                    sample.scope_id,
                    sample.project_id,
                    sample.workspace_id,
                    sample.volume_id,
                    sample.scope_definition,
                    u64_to_i64(sample.sampled_at_utc_ms).unwrap_or(i64::MAX),
                    sample.build_id,
                    u64_to_i64(sample.logical_bytes).unwrap_or(i64::MAX),
                    u64_to_i64(sample.deduped_physical_bytes).unwrap_or(i64::MAX),
                    u64_to_i64(sample.shared_physical_bytes).unwrap_or(i64::MAX),
                    u64_to_i64(sample.unique_physical_bytes).unwrap_or(i64::MAX),
                    u64_to_i64(sample.unallocated_bytes).unwrap_or(i64::MAX),
                    u64_to_i64(sample.file_count).unwrap_or(i64::MAX),
                    u64_to_i64(sample.failed_count).unwrap_or(i64::MAX),
                    u64_to_i64(sample.skipped_links).unwrap_or(i64::MAX),
                    i64::from(sample.measurement_complete),
                    u64_to_i64(sample.probe_ms).unwrap_or(i64::MAX),
                    caveats_json,
                ],
            )?;
            tx.commit()
        })
    }
}

/// 查询当前统计库状态（纯只读，不会在数据库不存在时创建任何目录或文件）。
pub fn stats_status(cfg: &StatsConfig) -> Result<StatsStatus> {
    let (write_failures, mut last_diag) = process_diagnostics();
    let (persisted_failures, recent_diagnostics) = read_persisted_diagnostics(cfg);
    let diag_path = cfg.diagnostics_path();
    let diagnostics_path = diag_path.exists().then(|| diag_path.display().to_string());
    if last_diag.is_none()
        && let Some(latest) = recent_diagnostics.first()
    {
        last_diag = Some(latest.message.clone());
    }

    let db_exists = cfg.db_path.exists();
    let db_size_bytes = if db_exists {
        fs::metadata(&cfg.db_path).ok().map(|m| m.len())
    } else {
        None
    };

    let mut status = StatsStatus {
        enabled: cfg.enabled,
        db_path: cfg.db_path.display().to_string(),
        db_exists,
        db_size_bytes,
        expected_schema_version: STATS_SCHEMA_VERSION,
        db_schema_version: None,
        operation_event_count: 0,
        volume_sample_count: 0,
        deep_sample_count: 0,
        build_count: 0,
        project_count: 0,
        earliest_event_utc_ms: None,
        latest_event_utc_ms: None,
        latest_volume_sample_utc_ms: None,
        latest_deep_sample_utc_ms: None,
        process_write_failures: write_failures,
        persisted_write_failures: persisted_failures,
        diagnostics_path,
        recent_diagnostics,
        last_diagnostic: last_diag.clone(),
        current_build: current_build_identity(),
    };

    if !db_exists {
        return Ok(status);
    }

    match StatsStore::open_read(cfg) {
        Ok(Some(store)) => {
            let conn = store.conn();
            status.db_schema_version = read_schema_version(conn).ok();
            status.operation_event_count =
                query_count(conn, "SELECT COUNT(*) FROM operation_events");
            status.volume_sample_count = query_count(conn, "SELECT COUNT(*) FROM volume_samples");
            status.deep_sample_count = query_count(conn, "SELECT COUNT(*) FROM deep_samples");
            status.build_count = query_count(conn, "SELECT COUNT(*) FROM builds");
            status.project_count = query_count(conn, "SELECT COUNT(*) FROM projects");
            status.earliest_event_utc_ms =
                query_opt_u64(conn, "SELECT MIN(started_at_utc_ms) FROM operation_events");
            status.latest_event_utc_ms =
                query_opt_u64(conn, "SELECT MAX(started_at_utc_ms) FROM operation_events");
            status.latest_volume_sample_utc_ms =
                query_opt_u64(conn, "SELECT MAX(sampled_at_utc_ms) FROM volume_samples");
            status.latest_deep_sample_utc_ms =
                query_opt_u64(conn, "SELECT MAX(sampled_at_utc_ms) FROM deep_samples");
        }
        Ok(None) => {}
        Err(e) => {
            if last_diag.is_none() {
                last_diag = Some(e.message);
            }
            status.last_diagnostic = last_diag;
        }
    }
    Ok(status)
}

fn query_count(conn: &Connection, sql: &str) -> u64 {
    conn.query_row(sql, [], |r| r.get::<_, i64>(0))
        .ok()
        .and_then(i64_to_u64)
        .unwrap_or(0)
}

fn query_opt_u64(conn: &Connection, sql: &str) -> Option<u64> {
    conn.query_row(sql, [], |r| r.get::<_, Option<i64>>(0))
        .ok()
        .flatten()
        .and_then(i64_to_u64)
}

fn unsupported_schema_err(ver: u32, action: &str) -> Error {
    Error::new(
        "STATS_SCHEMA_UNSUPPORTED",
        "stats",
        format!(
            "统计数据库 schema 版本（{ver}）高于当前程序支持版本（{STATS_SCHEMA_VERSION}），{action}"
        ),
    )
}

fn configure_connection_base(conn: &Connection, writable: bool) -> Result<()> {
    conn.busy_timeout(Duration::from_millis(BUSY_TIMEOUT_MS))
        .map_err(sqlite_err)?;
    if writable {
        retry_sqlite(|| {
            conn.pragma_update(None, "synchronous", "NORMAL")?;
            conn.pragma_update(None, "foreign_keys", "ON")
        })?;
    }
    Ok(())
}

fn probe_journal_and_version(conn: &Connection) -> Result<(String, u32)> {
    let (mode, ver_raw) = retry_sqlite(|| {
        let mode: String = conn.pragma_query_value(None, "journal_mode", |row| row.get(0))?;
        let ver: i64 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
        Ok((mode, ver))
    })?;
    let ver = u32::try_from(ver_raw)
        .map_err(|_| Error::new("STATS_DB_CORRUPT", "stats", "统计数据库版本号无效"))?;
    Ok((mode, ver))
}

fn ensure_wal_and_migrated_locked(conn: &Connection) -> Result<()> {
    let (mode, ver) = probe_journal_and_version(conn)?;
    if ver > STATS_SCHEMA_VERSION {
        return Err(unsupported_schema_err(ver, "已禁用写入"));
    }
    if !mode.eq_ignore_ascii_case("wal") {
        retry_sqlite(|| conn.pragma_update(None, "journal_mode", "WAL"))?;
    }
    migrate_if_needed(conn)
}

pub(crate) fn read_schema_version(conn: &Connection) -> Result<u32> {
    let ver: i64 =
        retry_sqlite(|| conn.pragma_query_value(None, "user_version", |row| row.get(0)))?;
    u32::try_from(ver).map_err(|_| Error::new("STATS_DB_CORRUPT", "stats", "统计数据库版本号无效"))
}

fn table_has_column(conn: &Connection, table: &str, col: &str) -> rusqlite::Result<bool> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let name: String = row.get(1)?;
        if name.eq_ignore_ascii_case(col) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn migrate_if_needed(conn: &Connection) -> Result<()> {
    let ver = read_schema_version(conn)?;
    if ver == STATS_SCHEMA_VERSION {
        return Ok(());
    }
    if ver > STATS_SCHEMA_VERSION {
        return Err(unsupported_schema_err(ver, "已禁用写入"));
    }
    retry_sqlite(|| {
        let tx = rusqlite::Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
        let mut current_ver: i64 = tx.pragma_query_value(None, "user_version", |row| row.get(0))?;
        if current_ver == 0 {
            tx.execute_batch(SCHEMA_V3_SQL)?;
            tx.pragma_update(None, "user_version", STATS_SCHEMA_VERSION)?;
            current_ver = i64::from(STATS_SCHEMA_VERSION);
        }
        if current_ver == 1 {
            if !table_has_column(&tx, "deep_samples", "project_id")? {
                tx.execute("ALTER TABLE deep_samples ADD COLUMN project_id TEXT", [])?;
            }
            if !table_has_column(&tx, "deep_samples", "workspace_id")? {
                tx.execute("ALTER TABLE deep_samples ADD COLUMN workspace_id TEXT", [])?;
            }
            if !table_has_column(&tx, "deep_samples", "volume_id")? {
                tx.execute("ALTER TABLE deep_samples ADD COLUMN volume_id TEXT", [])?;
            }
            tx.execute_batch(MIGRATE_V1_TO_V2_INDEXES_SQL)?;
            tx.pragma_update(None, "user_version", 2i64)?;
            current_ver = 2;
        }
        if current_ver == 2 {
            if !table_has_column(&tx, "builds", "source_fingerprint")? {
                tx.execute("ALTER TABLE builds ADD COLUMN source_fingerprint TEXT", [])?;
            }
            if !table_has_column(&tx, "operation_events", "runtime_env")? {
                tx.execute(
                    "ALTER TABLE operation_events ADD COLUMN runtime_env TEXT",
                    [],
                )?;
            }
            tx.pragma_update(None, "user_version", STATS_SCHEMA_VERSION)?;
        }
        tx.commit()
    })?;
    Ok(())
}

fn upsert_build_sql(
    conn: &Connection,
    build: &BuildIdentity,
    seen_utc_ms: u64,
) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT OR IGNORE INTO builds (
            build_id, version, git_commit, git_dirty, source_fingerprint, build_profile,
            target_triple, stats_schema_version, first_seen_utc_ms
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            build.build_id,
            build.version,
            build.git_commit,
            build.git_dirty.map(i64::from),
            build.source_fingerprint,
            build.build_profile,
            build.target_triple,
            i64::from(build.stats_schema_version),
            u64_to_i64(seen_utc_ms).unwrap_or(i64::MAX),
        ],
    )?;
    Ok(())
}

fn upsert_project_sql(
    conn: &Connection,
    project_id: &str,
    display_name: Option<&str>,
    first_seen: u64,
    last_seen: u64,
) -> rusqlite::Result<()> {
    let first = u64_to_i64(first_seen).unwrap_or(i64::MAX);
    let last = u64_to_i64(last_seen).unwrap_or(i64::MAX);
    conn.execute(
        "INSERT INTO projects (project_id, display_name, first_seen_utc_ms, last_seen_utc_ms)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(project_id) DO UPDATE SET
             display_name = COALESCE(excluded.display_name, projects.display_name),
             first_seen_utc_ms = MIN(projects.first_seen_utc_ms, excluded.first_seen_utc_ms),
             last_seen_utc_ms = MAX(projects.last_seen_utc_ms, excluded.last_seen_utc_ms)",
        params![project_id, display_name, first, last],
    )?;
    Ok(())
}

pub(crate) fn sqlite_err(e: rusqlite::Error) -> Error {
    Error::new(
        "STATS_DB_ERROR",
        "stats",
        format!("本地统计数据库异常：{e}"),
    )
}

const MIGRATE_V1_TO_V2_INDEXES_SQL: &str = r#"
CREATE INDEX IF NOT EXISTS idx_op_events_volume_project
    ON operation_events(volume_id, project_id);
CREATE INDEX IF NOT EXISTS idx_deep_samples_project_time
    ON deep_samples(project_id, sampled_at_utc_ms);
CREATE INDEX IF NOT EXISTS idx_deep_samples_volume_time
    ON deep_samples(volume_id, sampled_at_utc_ms);
"#;

const SCHEMA_V3_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS builds (
    build_id TEXT PRIMARY KEY,
    version TEXT NOT NULL,
    git_commit TEXT,
    git_dirty INTEGER,
    source_fingerprint TEXT,
    build_profile TEXT NOT NULL,
    target_triple TEXT NOT NULL,
    stats_schema_version INTEGER NOT NULL,
    first_seen_utc_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS projects (
    project_id TEXT PRIMARY KEY,
    display_name TEXT,
    first_seen_utc_ms INTEGER NOT NULL,
    last_seen_utc_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS operation_events (
    operation_id TEXT PRIMARY KEY,
    build_id TEXT NOT NULL REFERENCES builds(build_id),
    project_id TEXT REFERENCES projects(project_id),
    workspace_id TEXT,
    volume_id TEXT,
    kind TEXT NOT NULL,
    started_at_utc_ms INTEGER NOT NULL,
    finished_at_utc_ms INTEGER NOT NULL,
    status TEXT NOT NULL,
    duration_ms INTEGER NOT NULL,
    requested_mode TEXT,
    actual_mode TEXT,
    clone_supported INTEGER,
    clone_verified INTEGER,
    scanned_files INTEGER,
    logical_bytes INTEGER,
    cloned_bytes INTEGER,
    written_bytes INTEGER,
    partial_bytes INTEGER,
    recovered_items INTEGER,
    counts_json TEXT,
    timings_json TEXT,
    error_code TEXT,
    error_stage TEXT,
    runtime_env TEXT,
    data_complete INTEGER NOT NULL,
    event_schema_version INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_op_events_started
    ON operation_events(started_at_utc_ms);
CREATE INDEX IF NOT EXISTS idx_op_events_project_started
    ON operation_events(project_id, started_at_utc_ms);
CREATE INDEX IF NOT EXISTS idx_op_events_build_kind_started
    ON operation_events(build_id, kind, started_at_utc_ms);
CREATE INDEX IF NOT EXISTS idx_op_events_kind_started
    ON operation_events(kind, started_at_utc_ms);
CREATE INDEX IF NOT EXISTS idx_op_events_volume_project
    ON operation_events(volume_id, project_id);

CREATE TABLE IF NOT EXISTS volume_samples (
    sample_id TEXT PRIMARY KEY,
    volume_id TEXT NOT NULL,
    image_generation TEXT,
    build_id TEXT NOT NULL REFERENCES builds(build_id),
    operation_id TEXT,
    sampled_at_utc_ms INTEGER NOT NULL,
    managed INTEGER NOT NULL,
    is_physical_dev_drive INTEGER NOT NULL,
    virtual_bytes INTEGER,
    volume_used_bytes INTEGER,
    volume_free_bytes INTEGER,
    image_length INTEGER,
    host_allocated_bytes INTEGER,
    host_free_bytes INTEGER,
    image_sparse INTEGER,
    sample_status TEXT NOT NULL,
    trigger TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_vol_samples_vol_time
    ON volume_samples(volume_id, sampled_at_utc_ms);
CREATE INDEX IF NOT EXISTS idx_vol_samples_time
    ON volume_samples(sampled_at_utc_ms);

CREATE TABLE IF NOT EXISTS deep_samples (
    sample_id TEXT PRIMARY KEY,
    scope_kind TEXT NOT NULL,
    scope_id TEXT,
    project_id TEXT,
    workspace_id TEXT,
    volume_id TEXT,
    scope_definition TEXT NOT NULL,
    sampled_at_utc_ms INTEGER NOT NULL,
    build_id TEXT NOT NULL REFERENCES builds(build_id),
    logical_bytes INTEGER NOT NULL,
    deduped_physical_bytes INTEGER NOT NULL,
    shared_physical_bytes INTEGER NOT NULL,
    unique_physical_bytes INTEGER NOT NULL,
    unallocated_bytes INTEGER NOT NULL,
    file_count INTEGER NOT NULL,
    failed_count INTEGER NOT NULL,
    skipped_links INTEGER NOT NULL,
    measurement_complete INTEGER NOT NULL,
    probe_ms INTEGER NOT NULL,
    caveats_json TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_deep_samples_time
    ON deep_samples(sampled_at_utc_ms);
CREATE INDEX IF NOT EXISTS idx_deep_samples_project_time
    ON deep_samples(project_id, sampled_at_utc_ms);
CREATE INDEX IF NOT EXISTS idx_deep_samples_volume_time
    ON deep_samples(volume_id, sampled_at_utc_ms);
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn suppressed_stats_requires_explicit_env_or_isolated_home() {
        assert!(resolve_stats_enabled(None, false, false));
        assert!(!resolve_stats_enabled(None, false, true));
        assert!(resolve_stats_enabled(None, true, true));
        assert!(resolve_stats_enabled(Some("on"), false, true));
        assert!(!resolve_stats_enabled(Some("off"), true, false));
        assert!(!resolve_stats_enabled(Some("0"), true, true));
    }
}
