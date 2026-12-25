//! 本地 SQLite 统计存储、路径安全预检、schema 迁移与故障诊断。

use super::event::{
    BuildIdentity, DeepSample, OperationEvent, STATS_SCHEMA_VERSION, StatsStatus, VolumeSample,
    current_build_identity,
};
use crate::{
    Error, Result,
    storage::platform::{Chain, local, reject_link},
    unsafe_path,
};
use rusqlite::{Connection, OpenFlags, TransactionBehavior, params};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::{
        Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

const BUSY_TIMEOUT_MS: u64 = 200;
const STATS_DIR_NAME: &str = "stats";
const STATS_DB_FILE: &str = "observability.sqlite3";

static PROCESS_WRITE_FAILURES: AtomicU64 = AtomicU64::new(0);
static LAST_DIAGNOSTIC: Mutex<Option<String>> = Mutex::new(None);

/// 记录本进程内最近一次统计诊断消息（永不向上抛错影响业务）。
pub(crate) fn record_diagnostic(msg: impl Into<String>) {
    PROCESS_WRITE_FAILURES.fetch_add(1, Ordering::Relaxed);
    if let Ok(mut guard) = LAST_DIAGNOSTIC.lock() {
        *guard = Some(msg.into());
    }
}

/// 读取本进程统计写入失败次数与最近诊断信息。
pub fn process_diagnostics() -> (u64, Option<String>) {
    let count = PROCESS_WRITE_FAILURES.load(Ordering::Relaxed);
    let last = LAST_DIAGNOSTIC.lock().ok().and_then(|g| g.clone());
    (count, last)
}

/// 统计子系统配置（从环境变量与标准目录解析，零全局可变状态依赖）。
#[derive(Debug, Clone)]
pub struct StatsConfig {
    pub enabled: bool,
    pub hide_project_name: bool,
    pub home_dir: PathBuf,
    pub db_path: PathBuf,
}

impl StatsConfig {
    /// 从当前环境（`YUGFS_STATS`、`YUGFS_STATS_HIDE_PROJECT_NAME`、`YUGFS_HOME` / `LOCALAPPDATA`）解析配置。
    pub fn from_env() -> Result<Self> {
        let enabled = match std::env::var("YUGFS_STATS") {
            Ok(v) => !matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "off" | "0" | "false" | "no"
            ),
            Err(_) => true,
        };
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
}

fn resolve_home_dir() -> Result<PathBuf> {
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

/// 打开前路径安全检查：确保已有目录链与目标文件不是重解析点（符号链接/Junction）。
fn verify_safe_db_path(cfg: &StatsConfig, create_dir: bool) -> Result<()> {
    let s = cfg.db_path.to_string_lossy();
    if s.starts_with(r"\\") && !s.starts_with(r"\\?\")
        || s.to_ascii_uppercase().starts_with(r"\\?\UNC\")
    {
        return Err(unsafe_path("禁止在网络共享路径上打开统计数据库"));
    }
    let stats_dir = cfg
        .db_path
        .parent()
        .ok_or_else(|| unsafe_path("统计数据库路径缺少父目录"))?;

    if create_dir {
        if cfg.home_dir.exists() {
            Chain::plain(&cfg.home_dir)?;
        } else {
            fs::create_dir_all(&cfg.home_dir)?;
            Chain::plain(&cfg.home_dir)?;
        }
        if stats_dir.exists() {
            Chain::plain(stats_dir)?;
        } else {
            fs::create_dir_all(stats_dir)?;
            Chain::plain(stats_dir)?;
        }
    } else if stats_dir.exists() {
        Chain::plain(stats_dir)?;
    }

    if cfg.db_path.exists() {
        let meta = fs::symlink_metadata(&cfg.db_path)?;
        if meta.file_type().is_symlink() || meta.is_dir() {
            return Err(unsafe_path("统计数据库路径不允许为目录或符号链接").at(&cfg.db_path));
        }
        if let Ok(file) = fs::OpenOptions::new().read(true).open(&cfg.db_path) {
            reject_link(&file)?;
        }
    }
    Ok(())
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
    pub fn open_write(cfg: &StatsConfig) -> Result<Self> {
        if !cfg.enabled {
            return Err(Error::new("STATS_DISABLED", "stats", "本地统计已禁用"));
        }
        verify_safe_db_path(cfg, true)?;
        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = Connection::open_with_flags(&cfg.db_path, flags).map_err(sqlite_err)?;
        configure_connection(&conn, true)?;
        migrate_if_needed(&conn)?;
        Ok(Self { conn })
    }

    /// 以只读模式打开统计库；文件不存在时返回 `Ok(None)`（不创建任何目录或文件）。
    pub fn open_read(cfg: &StatsConfig) -> Result<Option<Self>> {
        if !cfg.db_path.exists() {
            return Ok(None);
        }
        verify_safe_db_path(cfg, false)?;
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = Connection::open_with_flags(&cfg.db_path, flags).map_err(sqlite_err)?;
        configure_connection(&conn, false)?;
        let ver = read_schema_version(&conn)?;
        if ver > STATS_SCHEMA_VERSION {
            return Err(Error::new(
                "STATS_SCHEMA_UNSUPPORTED",
                "stats",
                format!(
                    "统计数据库 schema 版本（{ver}）高于当前程序支持版本（{STATS_SCHEMA_VERSION}），已拒绝读取"
                ),
            ));
        }
        Ok(Some(Self { conn }))
    }

    /// 以可写模式打开已存在的统计库（用于显式 `prune`），文件不存在返回 `Ok(None)`。
    pub fn open_existing_write(cfg: &StatsConfig) -> Result<Option<Self>> {
        if !cfg.db_path.exists() {
            return Ok(None);
        }
        verify_safe_db_path(cfg, false)?;
        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = Connection::open_with_flags(&cfg.db_path, flags).map_err(sqlite_err)?;
        configure_connection(&conn, true)?;
        let ver = read_schema_version(&conn)?;
        if ver > STATS_SCHEMA_VERSION {
            return Err(Error::new(
                "STATS_SCHEMA_UNSUPPORTED",
                "stats",
                format!(
                    "统计数据库 schema 版本（{ver}）高于当前程序支持版本（{STATS_SCHEMA_VERSION}），禁止修改"
                ),
            ));
        }
        if ver == 0 {
            migrate_if_needed(&conn)?;
        }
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

    /// 单次短事务写入终态操作事件（幂等：`operation_id` 冲突时忽略，不重复计数）。
    pub fn record_operation(&mut self, build: &BuildIdentity, ev: &OperationEvent) -> Result<()> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sqlite_err)?;
        upsert_build(&tx, build, ev.started_at_utc_ms)?;
        if let Some(pid) = ev.project_id.as_deref() {
            upsert_project(
                &tx,
                pid,
                ev.project_display_name.as_deref(),
                ev.started_at_utc_ms,
                ev.finished_at_utc_ms,
            )?;
        }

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

        tx.execute(
            "INSERT OR IGNORE INTO operation_events (
                operation_id, build_id, project_id, workspace_id, volume_id, kind,
                started_at_utc_ms, finished_at_utc_ms, status, duration_ms,
                requested_mode, actual_mode, clone_supported, clone_verified,
                scanned_files, logical_bytes, cloned_bytes, written_bytes, partial_bytes,
                recovered_items, counts_json, timings_json, error_code, error_stage,
                data_complete, event_schema_version
            ) VALUES (
                ?1, ?2, ?3, ?4, ?5, ?6,
                ?7, ?8, ?9, ?10,
                ?11, ?12, ?13, ?14,
                ?15, ?16, ?17, ?18, ?19,
                ?20, ?21, ?22, ?23, ?24,
                ?25, ?26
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
                i64::from(complete),
                i64::from(ev.event_schema_version),
            ],
        )
        .map_err(sqlite_err)?;

        tx.commit().map_err(sqlite_err)?;
        Ok(())
    }

    /// 持久化单条卷容量采样点。
    pub fn record_volume_sample(
        &mut self,
        build: &BuildIdentity,
        sample: &VolumeSample,
    ) -> Result<()> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sqlite_err)?;
        upsert_build(&tx, build, sample.sampled_at_utc_ms)?;
        let mut _ignored = true;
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
                opt_u64_to_i64(sample.virtual_bytes, &mut _ignored),
                opt_u64_to_i64(sample.volume_used_bytes, &mut _ignored),
                opt_u64_to_i64(sample.volume_free_bytes, &mut _ignored),
                opt_u64_to_i64(sample.image_length, &mut _ignored),
                opt_u64_to_i64(sample.host_allocated_bytes, &mut _ignored),
                opt_u64_to_i64(sample.host_free_bytes, &mut _ignored),
                sample.image_sparse.map(i64::from),
                sample.sample_status,
                sample.trigger,
            ],
        )
        .map_err(sqlite_err)?;
        tx.commit().map_err(sqlite_err)?;
        Ok(())
    }

    /// 持久化深度物理簇采样快照。
    pub fn record_deep_sample(&mut self, build: &BuildIdentity, sample: &DeepSample) -> Result<()> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sqlite_err)?;
        upsert_build(&tx, build, sample.sampled_at_utc_ms)?;
        let caveats_json = serde_json::to_string(&sample.caveats).unwrap_or_else(|_| "[]".into());
        tx.execute(
            "INSERT OR IGNORE INTO deep_samples (
                sample_id, scope_kind, scope_id, scope_definition, sampled_at_utc_ms,
                build_id, logical_bytes, deduped_physical_bytes, shared_physical_bytes,
                unique_physical_bytes, unallocated_bytes, file_count, failed_count,
                skipped_links, measurement_complete, probe_ms, caveats_json
            ) VALUES (
                ?1, ?2, ?3, ?4, ?5,
                ?6, ?7, ?8, ?9,
                ?10, ?11, ?12, ?13,
                ?14, ?15, ?16, ?17
            )",
            params![
                sample.sample_id,
                sample.scope_kind,
                sample.scope_id,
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
        )
        .map_err(sqlite_err)?;
        tx.commit().map_err(sqlite_err)?;
        Ok(())
    }
}

/// 查询当前统计库状态（纯只读，不会在数据库不存在时创建任何目录或文件）。
pub fn stats_status(cfg: &StatsConfig) -> Result<StatsStatus> {
    let (write_failures, mut last_diag) = process_diagnostics();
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

fn configure_connection(conn: &Connection, writable: bool) -> Result<()> {
    conn.busy_timeout(Duration::from_millis(BUSY_TIMEOUT_MS))
        .map_err(sqlite_err)?;
    if writable {
        // 仅在尚未处于 WAL 模式时切换，避免每次打开连接都争抢排他锁
        let mode: String = conn
            .pragma_query_value(None, "journal_mode", |row| row.get(0))
            .map_err(sqlite_err)?;
        if !mode.eq_ignore_ascii_case("wal") {
            conn.pragma_update(None, "journal_mode", "WAL")
                .map_err(sqlite_err)?;
        }
        conn.pragma_update(None, "synchronous", "NORMAL")
            .map_err(sqlite_err)?;
        conn.pragma_update(None, "foreign_keys", "ON")
            .map_err(sqlite_err)?;
    }
    Ok(())
}

pub(crate) fn read_schema_version(conn: &Connection) -> Result<u32> {
    let ver: i64 = conn
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .map_err(sqlite_err)?;
    u32::try_from(ver).map_err(|_| Error::new("STATS_DB_CORRUPT", "stats", "统计数据库版本号无效"))
}

fn migrate_if_needed(conn: &Connection) -> Result<()> {
    let ver = read_schema_version(conn)?;
    if ver == STATS_SCHEMA_VERSION {
        return Ok(());
    }
    if ver > STATS_SCHEMA_VERSION {
        return Err(Error::new(
            "STATS_SCHEMA_UNSUPPORTED",
            "stats",
            format!(
                "统计数据库 schema 版本（{ver}）高于当前程序支持版本（{STATS_SCHEMA_VERSION}），已禁用写入"
            ),
        ));
    }
    if ver == 0 {
        let tx = rusqlite::Transaction::new_unchecked(conn, TransactionBehavior::Immediate)
            .map_err(sqlite_err)?;
        let current_ver = read_schema_version(&tx)?;
        if current_ver == 0 {
            tx.execute_batch(SCHEMA_V1_SQL).map_err(sqlite_err)?;
            tx.pragma_update(None, "user_version", STATS_SCHEMA_VERSION)
                .map_err(sqlite_err)?;
        }
        tx.commit().map_err(sqlite_err)?;
    }
    Ok(())
}

fn upsert_build(conn: &Connection, build: &BuildIdentity, seen_utc_ms: u64) -> Result<()> {
    conn.execute(
        "INSERT OR IGNORE INTO builds (
            build_id, version, git_commit, git_dirty, build_profile,
            target_triple, stats_schema_version, first_seen_utc_ms
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            build.build_id,
            build.version,
            build.git_commit,
            build.git_dirty.map(i64::from),
            build.build_profile,
            build.target_triple,
            i64::from(build.stats_schema_version),
            u64_to_i64(seen_utc_ms).unwrap_or(i64::MAX),
        ],
    )
    .map_err(sqlite_err)?;
    Ok(())
}

fn upsert_project(
    conn: &Connection,
    project_id: &str,
    display_name: Option<&str>,
    first_seen: u64,
    last_seen: u64,
) -> Result<()> {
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
    )
    .map_err(sqlite_err)?;
    Ok(())
}

pub(crate) fn sqlite_err(e: rusqlite::Error) -> Error {
    Error::new(
        "STATS_DB_ERROR",
        "stats",
        format!("本地统计数据库异常：{e}"),
    )
}

const SCHEMA_V1_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS builds (
    build_id TEXT PRIMARY KEY,
    version TEXT NOT NULL,
    git_commit TEXT,
    git_dirty INTEGER,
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
"#;
