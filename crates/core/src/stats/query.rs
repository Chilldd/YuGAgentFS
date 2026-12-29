//! 历史统计聚合查询、分页事件查询、容量历史、流式导出与裁剪。

use super::{
    collector::now_utc_ms,
    compare::{LatencySummary, compute_latency_summary, round_2},
    event::{
        DeepSample, OperationEvent, OperationStatus, STATS_SCHEMA_VERSION, VolumeSample,
        project_identity_from_key,
    },
    store::{
        StatsConfig, StatsStore, i64_to_u64, read_schema_version, retry_sqlite, sqlite_err,
        u64_to_i64,
    },
};
use crate::{Error, Result, volume, workspace};
use rusqlite::{params, types::Value as SqlValue};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    io::Write,
    path::{Path, PathBuf},
};

pub const DEFAULT_HISTORY_LIMIT: u64 = 50;
pub const MAX_HISTORY_LIMIT: u64 = 1000;
const MS_PER_DAY: u64 = 86_400_000;

/// 半开时间区间 `[from_utc_ms, to_utc_ms)`。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TimeRange {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_utc_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_utc_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

impl TimeRange {
    /// 最近 `days * 24` 小时。
    pub fn last_days(days: u64) -> Self {
        let now = now_utc_ms();
        let span = days.saturating_mul(MS_PER_DAY);
        Self {
            from_utc_ms: Some(now.saturating_sub(span)),
            to_utc_ms: Some(now.saturating_add(1)),
            label: Some(format!("last-{days}-days")),
        }
    }

    /// 按用户当前本地时区解释“今天” `[本地 00:00:00, 次日 00:00:00)`。
    pub fn today_local() -> Self {
        let (start, end) = local_today_utc_bounds_ms();
        Self {
            from_utc_ms: Some(start),
            to_utc_ms: Some(end),
            label: Some("today-local".into()),
        }
    }
}

/// 解析时间戳参数：支持毫秒整数或 `YYYY-MM-DD`（按 UTC 00:00:00 解析）。
pub fn parse_timestamp_utc_ms(raw: &str) -> Result<u64> {
    let s = raw.trim();
    if s.is_empty() {
        return Err(Error::new(
            "INVALID_ARGUMENT",
            "arguments",
            "时间参数不能为空",
        ));
    }
    if let Ok(ms) = s.parse::<u64>() {
        return Ok(ms);
    }
    let date_part = s.split(['T', ' ']).next().unwrap_or(s);
    let mut parts = date_part.split('-');
    let year: i64 = parts.next().and_then(|v| v.parse().ok()).ok_or_else(|| {
        Error::new(
            "INVALID_ARGUMENT",
            "arguments",
            format!("无法解析日期：{s}"),
        )
    })?;
    let month: u32 = parts.next().and_then(|v| v.parse().ok()).ok_or_else(|| {
        Error::new(
            "INVALID_ARGUMENT",
            "arguments",
            format!("无法解析日期：{s}"),
        )
    })?;
    let day: u32 = parts.next().and_then(|v| v.parse().ok()).ok_or_else(|| {
        Error::new(
            "INVALID_ARGUMENT",
            "arguments",
            format!("无法解析日期：{s}"),
        )
    })?;
    if parts.next().is_some()
        || !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || year < 1970
    {
        return Err(Error::new(
            "INVALID_ARGUMENT",
            "arguments",
            format!("日期格式无效（应为 YYYY-MM-DD 或 UTC 毫秒）：{s}"),
        ));
    }
    let days = days_from_civil(year, month, day)?;
    if days < 0 {
        return Err(Error::new(
            "INVALID_ARGUMENT",
            "arguments",
            "日期早于 1970-01-01",
        ));
    }
    Ok((days as u64).saturating_mul(MS_PER_DAY))
}

/// Howard Hinnant 公历转 Unix 天数算法（带合法日校验）。
fn days_from_civil(year: i64, month: u32, day: u32) -> Result<i64> {
    let max_day = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            let leap = (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0);
            if leap { 29 } else { 28 }
        }
        _ => return Err(Error::new("INVALID_ARGUMENT", "arguments", "月份超出范围")),
    };
    if day > max_day {
        return Err(Error::new(
            "INVALID_ARGUMENT",
            "arguments",
            "日期超出当月天数",
        ));
    }
    let y = year - i64::from(month <= 2);
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m = u64::from(month);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + u64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Ok(era * 146_097 + doe as i64 - 719_468)
}

fn local_today_utc_bounds_ms() -> (u64, u64) {
    use windows::Win32::{
        Foundation::{FILETIME, SYSTEMTIME},
        System::{
            SystemInformation::GetLocalTime,
            Time::{SystemTimeToFileTime, TzSpecificLocalTimeToSystemTime},
        },
    };
    unsafe {
        let mut local_st = GetLocalTime();
        local_st.wHour = 0;
        local_st.wMinute = 0;
        local_st.wSecond = 0;
        local_st.wMilliseconds = 0;
        let mut utc_st = SYSTEMTIME::default();
        if TzSpecificLocalTimeToSystemTime(None, &local_st, &mut utc_st).is_ok() {
            let mut ft = FILETIME::default();
            if SystemTimeToFileTime(&utc_st, &mut ft).is_ok() {
                let ticks = (u64::from(ft.dwHighDateTime) << 32) | u64::from(ft.dwLowDateTime);
                // Windows FILETIME (1601-01-01) -> Unix Epoch (1970-01-01) 差值 11644473600 秒
                const EPOCH_DIFF_100NS: u64 = 116_444_736_000_000_000;
                if let Some(since_unix) = ticks.checked_sub(EPOCH_DIFF_100NS) {
                    let start_ms = since_unix / 10_000;
                    return (start_ms, start_ms.saturating_add(MS_PER_DAY));
                }
            }
        }
    }
    let now = now_utc_ms();
    let day_start = (now / MS_PER_DAY) * MS_PER_DAY;
    (day_start, day_start.saturating_add(MS_PER_DAY))
}

/// 根据 `--repo` 或显式 `project_id` 解析统一的统计 `project_id`。
pub(crate) fn resolve_project_id_filter(
    repo: Option<&Path>,
    explicit_project_id: Option<&str>,
) -> Result<Option<String>> {
    if let Some(pid) = explicit_project_id.filter(|s| !s.trim().is_empty()) {
        return Ok(Some(pid.trim().to_owned()));
    }
    let Some(repo_path) = repo else {
        return Ok(None);
    };
    let key = workspace::resolve_project_key(repo_path)?;
    let (pid, _) = project_identity_from_key(&key, true);
    Ok(Some(pid))
}

/// 分组维度。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SummaryGroupBy {
    Project,
    Version,
}

#[derive(Debug, Clone, Default)]
pub struct SummaryFilter {
    pub range: TimeRange,
    pub repo: Option<PathBuf>,
    pub project_id: Option<String>,
    pub workspace_id: Option<String>,
    pub volume_id: Option<String>,
    pub app_version: Option<String>,
    pub operation_kind: Option<String>,
    pub group_by: Option<SummaryGroupBy>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ErrorCodeCount {
    pub code: String,
    pub stage: String,
    pub count: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OperationKindStats {
    pub kind: String,
    pub total: u64,
    pub succeeded: u64,
    pub failed: u64,
    pub cancelled: u64,
    pub latency: LatencySummary,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SummaryGroupRow {
    pub key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub operations_total: u64,
    pub operations_succeeded: u64,
    pub operations_failed: u64,
    pub operations_cancelled: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub success_rate: Option<f64>,
    pub historical_cloned_bytes: u64,
    pub historical_written_bytes: u64,
    pub latency: LatencySummary,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CapacityPeriodSummary {
    pub sample_count: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peak_volume_used_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_volume_used_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peak_host_allocated_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_host_allocated_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_host_allocated_bytes: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SummaryReport {
    pub stats_schema_version: u32,
    pub range: TimeRange,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub volume_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capacity_scope: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shared_volume_ids: Vec<String>,
    pub has_records: bool,
    pub operations_total: u64,
    pub operations_succeeded: u64,
    pub operations_failed: u64,
    pub operations_cancelled: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub success_rate: Option<f64>,
    pub success_rate_denominator: u64,
    pub workspace_created_count: u64,
    pub workspace_removed_count: u64,
    pub external_apply_count: u64,
    pub recover_operation_count: u64,
    pub recovered_item_count: u64,
    pub historical_cloned_bytes: u64,
    pub historical_written_bytes: u64,
    pub partial_transfer_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clone_utilization: Option<f64>,
    pub incomplete_event_count: u64,
    pub errors_by_code: Vec<ErrorCodeCount>,
    pub by_operation: Vec<OperationKindStats>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub groups: Vec<SummaryGroupRow>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_volume_sample: Option<VolumeSample>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub volume_capacity_period: Option<CapacityPeriodSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_deep_sample: Option<DeepSample>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

/// 聚合历史统计总览。
pub fn query_summary(cfg: &StatsConfig, filter: &SummaryFilter) -> Result<SummaryReport> {
    let project_id =
        resolve_project_id_filter(filter.repo.as_deref(), filter.project_id.as_deref())?;
    let mut notes = vec![
        "历史块克隆累计量（historicalClonedBytes）仅描述传输行为，不等同于永久物理磁盘净节省"
            .into(),
    ];

    let Some(store) = StatsStore::open_read(cfg)? else {
        notes.push("本地统计库尚未产生记录".into());
        return Ok(empty_summary(
            filter.range.clone(),
            project_id,
            filter.workspace_id.clone(),
            filter.volume_id.clone(),
            notes,
        ));
    };

    let mut sql = String::from(
        "SELECT e.kind, e.status, e.duration_ms, e.cloned_bytes, e.written_bytes, e.partial_bytes,
                e.recovered_items, e.error_code, e.error_stage, e.data_complete,
                e.project_id, p.display_name, b.version
         FROM operation_events e
         JOIN builds b ON b.build_id = e.build_id
         LEFT JOIN projects p ON p.project_id = e.project_id
         WHERE 1=1",
    );
    let mut params_vec: Vec<SqlValue> = Vec::new();
    append_event_filters(
        &mut sql,
        &mut params_vec,
        &filter.range,
        project_id.as_deref(),
        filter.workspace_id.as_deref(),
        filter.volume_id.as_deref(),
        filter.app_version.as_deref(),
        filter.operation_kind.as_deref(),
    );

    let mut stmt = store.conn().prepare(&sql).map_err(sqlite_err)?;
    let rows = stmt
        .query_map(rusqlite::params_from_iter(params_vec.iter()), |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, Option<i64>>(3)?,
                row.get::<_, Option<i64>>(4)?,
                row.get::<_, Option<i64>>(5)?,
                row.get::<_, Option<i64>>(6)?,
                row.get::<_, Option<String>>(7)?,
                row.get::<_, Option<String>>(8)?,
                row.get::<_, i64>(9)?,
                row.get::<_, Option<String>>(10)?,
                row.get::<_, Option<String>>(11)?,
                row.get::<_, String>(12)?,
            ))
        })
        .map_err(sqlite_err)?;

    let mut total = 0u64;
    let mut succeeded = 0u64;
    let mut failed = 0u64;
    let mut cancelled = 0u64;
    let mut ws_created = 0u64;
    let mut ws_removed = 0u64;
    let mut ext_apply = 0u64;
    let mut recover_ops = 0u64;
    let mut recovered_items = 0u64;
    let mut cloned_sum: u128 = 0;
    let mut written_sum: u128 = 0;
    let mut partial_sum: u128 = 0;
    let mut incomplete_count = 0u64;

    #[derive(Default)]
    struct GroupAcc {
        label: Option<String>,
        total: u64,
        succeeded: u64,
        failed: u64,
        cancelled: u64,
        cloned: u128,
        written: u128,
        durations: Vec<u64>,
    }

    let mut errors: BTreeMap<(String, String), u64> = BTreeMap::new();
    let mut by_op: BTreeMap<String, (u64, u64, u64, u64, Vec<u64>)> = BTreeMap::new();
    let mut by_group: BTreeMap<String, GroupAcc> = BTreeMap::new();

    for row in rows {
        let (
            kind,
            status,
            dur,
            cloned,
            written,
            partial,
            rec_items,
            err_code,
            err_stage,
            complete,
            pid,
            pname,
            ver,
        ) = row.map_err(sqlite_err)?;

        total += 1;
        if complete == 0 {
            incomplete_count += 1;
        }
        let dur_u64 = i64_to_u64(dur).unwrap_or(0);
        let c_u64 = cloned.and_then(i64_to_u64).unwrap_or(0);
        let w_u64 = written.and_then(i64_to_u64).unwrap_or(0);
        let p_u64 = partial.and_then(i64_to_u64).unwrap_or(0);

        let op_entry = by_op.entry(kind.clone()).or_default();
        op_entry.0 += 1;

        match status.as_str() {
            "succeeded" => {
                succeeded += 1;
                op_entry.1 += 1;
                op_entry.4.push(dur_u64);
                cloned_sum += u128::from(c_u64);
                written_sum += u128::from(w_u64);
                match kind.as_str() {
                    "workspace.create" | "workspace.derive" => ws_created += 1,
                    "workspace.remove" => ws_removed += 1,
                    "workspace.apply" => ext_apply += 1,
                    _ => {}
                }
                if kind.ends_with(".recover") {
                    recover_ops += 1;
                    recovered_items =
                        recovered_items.saturating_add(rec_items.and_then(i64_to_u64).unwrap_or(0));
                }
            }
            "failed" => {
                failed += 1;
                op_entry.2 += 1;
                partial_sum += u128::from(p_u64);
                let code = err_code.unwrap_or_else(|| "UNKNOWN".into());
                let stage = err_stage.unwrap_or_else(|| "unknown".into());
                *errors.entry((code, stage)).or_default() += 1;
                if kind.ends_with(".recover") {
                    recover_ops += 1;
                }
            }
            "cancelled" => {
                cancelled += 1;
                op_entry.3 += 1;
                partial_sum += u128::from(p_u64);
            }
            _ => {}
        }

        if let Some(gb) = filter.group_by {
            let (gkey, glabel) = match gb {
                SummaryGroupBy::Project => (pid.unwrap_or_else(|| "(unscoped)".into()), pname),
                SummaryGroupBy::Version => (ver, None),
            };
            let g = by_group.entry(gkey).or_default();
            if g.label.is_none() && glabel.is_some() {
                g.label = glabel;
            }
            g.total += 1;
            match status.as_str() {
                "succeeded" => {
                    g.succeeded += 1;
                    g.cloned += u128::from(c_u64);
                    g.written += u128::from(w_u64);
                    g.durations.push(dur_u64);
                }
                "failed" => g.failed += 1,
                "cancelled" => g.cancelled += 1,
                _ => {}
            }
        }
    }

    let denom = succeeded + failed;
    let success_rate = if denom > 0 {
        Some(round_2((succeeded as f64 / denom as f64) * 10000.0) / 10000.0)
    } else {
        None
    };
    let transfer_total = cloned_sum + written_sum;
    let clone_utilization = if transfer_total > 0 {
        Some(round_2((cloned_sum as f64 / transfer_total as f64) * 10000.0) / 10000.0)
    } else {
        None
    };

    let errors_by_code = errors
        .into_iter()
        .map(|((code, stage), count)| ErrorCodeCount { code, stage, count })
        .collect();

    let by_operation = by_op
        .into_iter()
        .map(|(kind, (t, s, f, c, durs))| OperationKindStats {
            kind,
            total: t,
            succeeded: s,
            failed: f,
            cancelled: c,
            latency: compute_latency_summary(&durs),
        })
        .collect();

    let groups = by_group
        .into_iter()
        .map(|(key, g)| {
            let d = g.succeeded + g.failed;
            SummaryGroupRow {
                key,
                label: g.label,
                operations_total: g.total,
                operations_succeeded: g.succeeded,
                operations_failed: g.failed,
                operations_cancelled: g.cancelled,
                success_rate: if d > 0 {
                    Some(round_2((g.succeeded as f64 / d as f64) * 10000.0) / 10000.0)
                } else {
                    None
                },
                historical_cloned_bytes: u64::try_from(g.cloned).unwrap_or(u64::MAX),
                historical_written_bytes: u64::try_from(g.written).unwrap_or(u64::MAX),
                latency: compute_latency_summary(&g.durations),
            }
        })
        .collect();

    let db_schema_ver = read_schema_version(store.conn()).unwrap_or(1);
    let (latest_volume_sample, volume_capacity_period, capacity_scope, shared_volume_ids) =
        load_scoped_volume_capacity(
            &store,
            db_schema_ver,
            &filter.range,
            project_id.as_deref(),
            filter.repo.as_deref(),
            filter.volume_id.as_deref(),
            &mut notes,
        )?;
    let latest_deep_sample = load_latest_deep_sample(
        &store,
        db_schema_ver,
        &filter.range,
        project_id.as_deref(),
        filter.workspace_id.as_deref(),
        filter.volume_id.as_deref(),
        &mut notes,
    )?;

    if total == 0 {
        notes.push("所选时间与过滤条件下暂无操作记录".into());
    }

    Ok(SummaryReport {
        stats_schema_version: STATS_SCHEMA_VERSION,
        range: filter.range.clone(),
        project_id,
        workspace_id: filter.workspace_id.clone(),
        volume_id: filter.volume_id.clone(),
        capacity_scope,
        shared_volume_ids,
        has_records: total > 0,
        operations_total: total,
        operations_succeeded: succeeded,
        operations_failed: failed,
        operations_cancelled: cancelled,
        success_rate,
        success_rate_denominator: denom,
        workspace_created_count: ws_created,
        workspace_removed_count: ws_removed,
        external_apply_count: ext_apply,
        recover_operation_count: recover_ops,
        recovered_item_count: recovered_items,
        historical_cloned_bytes: u64::try_from(cloned_sum).unwrap_or(u64::MAX),
        historical_written_bytes: u64::try_from(written_sum).unwrap_or(u64::MAX),
        partial_transfer_bytes: u64::try_from(partial_sum).unwrap_or(u64::MAX),
        clone_utilization,
        incomplete_event_count: incomplete_count,
        errors_by_code,
        by_operation,
        groups,
        latest_volume_sample,
        volume_capacity_period,
        latest_deep_sample,
        notes,
    })
}

fn empty_summary(
    range: TimeRange,
    project_id: Option<String>,
    workspace_id: Option<String>,
    volume_id: Option<String>,
    notes: Vec<String>,
) -> SummaryReport {
    SummaryReport {
        stats_schema_version: STATS_SCHEMA_VERSION,
        range,
        project_id,
        workspace_id,
        volume_id,
        capacity_scope: None,
        shared_volume_ids: vec![],
        has_records: false,
        operations_total: 0,
        operations_succeeded: 0,
        operations_failed: 0,
        operations_cancelled: 0,
        success_rate: None,
        success_rate_denominator: 0,
        workspace_created_count: 0,
        workspace_removed_count: 0,
        external_apply_count: 0,
        recover_operation_count: 0,
        recovered_item_count: 0,
        historical_cloned_bytes: 0,
        historical_written_bytes: 0,
        partial_transfer_bytes: 0,
        clone_utilization: None,
        incomplete_event_count: 0,
        errors_by_code: vec![],
        by_operation: vec![],
        groups: vec![],
        latest_volume_sample: None,
        volume_capacity_period: None,
        latest_deep_sample: None,
        notes,
    }
}

#[derive(Debug, Clone)]
pub struct HistoryFilter {
    pub range: TimeRange,
    pub repo: Option<PathBuf>,
    pub project_id: Option<String>,
    pub workspace_id: Option<String>,
    pub volume_id: Option<String>,
    pub app_version: Option<String>,
    pub operation_kind: Option<String>,
    pub limit: u64,
    pub offset: u64,
}

impl Default for HistoryFilter {
    fn default() -> Self {
        Self {
            range: TimeRange::default(),
            repo: None,
            project_id: None,
            workspace_id: None,
            volume_id: None,
            app_version: None,
            operation_kind: None,
            limit: DEFAULT_HISTORY_LIMIT,
            offset: 0,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryPage {
    pub stats_schema_version: u32,
    pub total_count: u64,
    pub limit: u64,
    pub offset: u64,
    pub items: Vec<OperationEvent>,
}

/// 分页查询历史操作事件（按 `started_at_utc_ms DESC, operation_id DESC` 稳定排序）。
pub fn query_history(cfg: &StatsConfig, filter: &HistoryFilter) -> Result<HistoryPage> {
    let limit = filter.limit.clamp(1, MAX_HISTORY_LIMIT);
    let project_id =
        resolve_project_id_filter(filter.repo.as_deref(), filter.project_id.as_deref())?;
    let Some(store) = StatsStore::open_read(cfg)? else {
        return Ok(HistoryPage {
            stats_schema_version: STATS_SCHEMA_VERSION,
            total_count: 0,
            limit,
            offset: filter.offset,
            items: vec![],
        });
    };

    let mut where_sql = String::from(" WHERE 1=1");
    let mut params_vec: Vec<SqlValue> = Vec::new();
    append_event_filters(
        &mut where_sql,
        &mut params_vec,
        &filter.range,
        project_id.as_deref(),
        filter.workspace_id.as_deref(),
        filter.volume_id.as_deref(),
        filter.app_version.as_deref(),
        filter.operation_kind.as_deref(),
    );

    let count_sql = format!(
        "SELECT COUNT(*) FROM operation_events e JOIN builds b ON b.build_id = e.build_id{where_sql}"
    );
    let total_count = store
        .conn()
        .query_row(
            &count_sql,
            rusqlite::params_from_iter(params_vec.iter()),
            |r| r.get::<_, i64>(0),
        )
        .map_err(sqlite_err)
        .map(|v| i64_to_u64(v).unwrap_or(0))?;

    let mut page_params = params_vec;
    page_params.push(SqlValue::from(i64::try_from(limit).unwrap_or(50)));
    page_params.push(SqlValue::from(i64::try_from(filter.offset).unwrap_or(0)));

    let db_schema_ver = read_schema_version(store.conn()).unwrap_or(1);
    let runtime_col = if db_schema_ver >= 3 {
        "e.runtime_env"
    } else {
        "NULL"
    };
    let select_sql = format!(
        "SELECT e.operation_id, e.build_id, b.version, b.git_commit, b.build_profile,
                e.project_id, p.display_name, e.workspace_id, e.volume_id, e.kind,
                e.started_at_utc_ms, e.finished_at_utc_ms, e.status, e.duration_ms,
                e.requested_mode, e.actual_mode, e.clone_supported, e.clone_verified,
                e.scanned_files, e.logical_bytes, e.cloned_bytes, e.written_bytes, e.partial_bytes,
                e.recovered_items, e.counts_json, e.timings_json, e.error_code, e.error_stage,
                {runtime_col}, e.data_complete, e.event_schema_version
         FROM operation_events e
         JOIN builds b ON b.build_id = e.build_id
         LEFT JOIN projects p ON p.project_id = e.project_id
         {where_sql}
         ORDER BY e.started_at_utc_ms DESC, e.operation_id DESC
         LIMIT ? OFFSET ?"
    );

    let mut stmt = store.conn().prepare(&select_sql).map_err(sqlite_err)?;
    let rows = stmt
        .query_map(
            rusqlite::params_from_iter(page_params.iter()),
            map_operation_event_row,
        )
        .map_err(sqlite_err)?;
    let mut items = Vec::new();
    for r in rows {
        items.push(r.map_err(sqlite_err)?);
    }

    Ok(HistoryPage {
        stats_schema_version: STATS_SCHEMA_VERSION,
        total_count,
        limit,
        offset: filter.offset,
        items,
    })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VersionRow {
    pub build_id: String,
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_commit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_dirty: Option<bool>,
    pub build_profile: String,
    pub target_triple: String,
    pub operations_total: u64,
    pub operations_succeeded: u64,
    pub operations_failed: u64,
    pub operations_cancelled: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub earliest_event_utc_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_event_utc_ms: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VersionsReport {
    pub stats_schema_version: u32,
    pub range: TimeRange,
    pub versions: Vec<VersionRow>,
}

/// 列出历史版本与构建样本统计。
pub fn query_versions(cfg: &StatsConfig, range: &TimeRange) -> Result<VersionsReport> {
    let Some(store) = StatsStore::open_read(cfg)? else {
        return Ok(VersionsReport {
            stats_schema_version: STATS_SCHEMA_VERSION,
            range: range.clone(),
            versions: vec![],
        });
    };

    let mut sql = String::from(
        "SELECT b.build_id, b.version, b.git_commit, b.git_dirty, b.build_profile, b.target_triple,
                COUNT(e.operation_id),
                SUM(CASE WHEN e.status = 'succeeded' THEN 1 ELSE 0 END),
                SUM(CASE WHEN e.status = 'failed' THEN 1 ELSE 0 END),
                SUM(CASE WHEN e.status = 'cancelled' THEN 1 ELSE 0 END),
                MIN(e.started_at_utc_ms),
                MAX(e.started_at_utc_ms)
         FROM builds b
         LEFT JOIN operation_events e ON e.build_id = b.build_id",
    );
    let mut params_vec: Vec<SqlValue> = Vec::new();
    if let Some(from) = range.from_utc_ms {
        sql.push_str(" AND e.started_at_utc_ms >= ?");
        params_vec.push(SqlValue::from(u64_to_i64(from).unwrap_or(i64::MAX)));
    }
    if let Some(to) = range.to_utc_ms {
        sql.push_str(" AND e.started_at_utc_ms < ?");
        params_vec.push(SqlValue::from(u64_to_i64(to).unwrap_or(i64::MAX)));
    }
    sql.push_str(
        " GROUP BY b.build_id
          HAVING COUNT(e.operation_id) > 0
          ORDER BY MAX(e.started_at_utc_ms) DESC, b.version DESC",
    );

    let mut stmt = store.conn().prepare(&sql).map_err(sqlite_err)?;
    let rows = stmt
        .query_map(rusqlite::params_from_iter(params_vec.iter()), |row| {
            Ok(VersionRow {
                build_id: row.get(0)?,
                version: row.get(1)?,
                git_commit: row.get(2)?,
                git_dirty: row.get::<_, Option<i64>>(3)?.map(|v| v != 0),
                build_profile: row.get(4)?,
                target_triple: row.get(5)?,
                operations_total: i64_to_u64(row.get::<_, i64>(6)?).unwrap_or(0),
                operations_succeeded: i64_to_u64(row.get::<_, Option<i64>>(7)?.unwrap_or(0))
                    .unwrap_or(0),
                operations_failed: i64_to_u64(row.get::<_, Option<i64>>(8)?.unwrap_or(0))
                    .unwrap_or(0),
                operations_cancelled: i64_to_u64(row.get::<_, Option<i64>>(9)?.unwrap_or(0))
                    .unwrap_or(0),
                earliest_event_utc_ms: row.get::<_, Option<i64>>(10)?.and_then(i64_to_u64),
                latest_event_utc_ms: row.get::<_, Option<i64>>(11)?.and_then(i64_to_u64),
            })
        })
        .map_err(sqlite_err)?;
    let mut versions = Vec::new();
    for r in rows {
        versions.push(r.map_err(sqlite_err)?);
    }

    Ok(VersionsReport {
        stats_schema_version: STATS_SCHEMA_VERSION,
        range: range.clone(),
        versions,
    })
}

#[derive(Debug, Clone, Default)]
pub struct CapacityQueryFilter {
    pub range: TimeRange,
    pub volume_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VolumeGenerationDelta {
    pub volume_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_generation: Option<String>,
    pub sample_count: u64,
    pub first_sampled_at_utc_ms: u64,
    pub last_sampled_at_utc_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_host_allocated_delta_bytes: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_volume_used_delta_bytes: Option<i64>,
    #[serde(default)]
    pub shared_by_projects: bool,
    #[serde(default)]
    pub associated_project_count: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CapacityHistoryReport {
    pub stats_schema_version: u32,
    pub range: TimeRange,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub volume_id: Option<String>,
    pub samples: Vec<VolumeSample>,
    pub generation_summaries: Vec<VolumeGenerationDelta>,
    pub notes: Vec<String>,
}

/// 查询容量采样历史与按卷/镜像代次分段的观测变化。
pub fn query_capacity(
    cfg: &StatsConfig,
    filter: &CapacityQueryFilter,
) -> Result<CapacityHistoryReport> {
    let mut notes = vec![
        "容量采样为离散时间点记录，不补零、不插值；宿主占用变化为观测值，不自动归因于单次工作空间删除"
            .into(),
    ];
    let Some(store) = StatsStore::open_read(cfg)? else {
        return Ok(CapacityHistoryReport {
            stats_schema_version: STATS_SCHEMA_VERSION,
            range: filter.range.clone(),
            volume_id: filter.volume_id.clone(),
            samples: vec![],
            generation_summaries: vec![],
            notes,
        });
    };

    let mut sql = String::from(
        "SELECT sample_id, volume_id, image_generation, build_id, operation_id,
                sampled_at_utc_ms, managed, is_physical_dev_drive,
                virtual_bytes, volume_used_bytes, volume_free_bytes,
                image_length, host_allocated_bytes, host_free_bytes,
                image_sparse, sample_status, trigger
         FROM volume_samples
         WHERE 1=1",
    );
    let mut params_vec: Vec<SqlValue> = Vec::new();
    if let Some(vid) = &filter.volume_id {
        sql.push_str(" AND volume_id = ?");
        params_vec.push(SqlValue::from(vid.clone()));
    }
    if let Some(from) = filter.range.from_utc_ms {
        sql.push_str(" AND sampled_at_utc_ms >= ?");
        params_vec.push(SqlValue::from(u64_to_i64(from).unwrap_or(i64::MAX)));
    }
    if let Some(to) = filter.range.to_utc_ms {
        sql.push_str(" AND sampled_at_utc_ms < ?");
        params_vec.push(SqlValue::from(u64_to_i64(to).unwrap_or(i64::MAX)));
    }
    sql.push_str(" ORDER BY sampled_at_utc_ms ASC, sample_id ASC");

    let mut stmt = store.conn().prepare(&sql).map_err(sqlite_err)?;
    let rows = stmt
        .query_map(
            rusqlite::params_from_iter(params_vec.iter()),
            map_volume_sample_row,
        )
        .map_err(sqlite_err)?;
    let mut samples = Vec::new();
    for r in rows {
        samples.push(r.map_err(sqlite_err)?);
    }

    let mut by_gen: BTreeMap<(String, Option<String>), Vec<&VolumeSample>> = BTreeMap::new();
    for s in &samples {
        by_gen
            .entry((s.volume_id.clone(), s.image_generation.clone()))
            .or_default()
            .push(s);
    }
    let db_schema_ver = read_schema_version(store.conn()).unwrap_or(1);
    let mut generation_summaries = Vec::new();
    let mut shared_vol_noted = std::collections::BTreeSet::new();
    for ((vid, img_gen), group) in by_gen {
        let first = group.first().unwrap();
        let last = group.last().unwrap();
        let host_delta = match (first.host_allocated_bytes, last.host_allocated_bytes) {
            (Some(a), Some(b)) => i64::try_from(i128::from(b) - i128::from(a)).ok(),
            _ => None,
        };
        let used_delta = match (first.volume_used_bytes, last.volume_used_bytes) {
            (Some(a), Some(b)) => i64::try_from(i128::from(b) - i128::from(a)).ok(),
            _ => None,
        };
        let project_count = count_distinct_projects_on_volume(&store, db_schema_ver, &vid)?;
        let shared = project_count > 1;
        if shared && shared_vol_noted.insert(vid.clone()) {
            notes.push(format!(
                "工作卷 {vid} 由 {project_count} 个项目共享，其容量变化属于整卷观测值，不得归属于其中单个项目"
            ));
        }
        generation_summaries.push(VolumeGenerationDelta {
            volume_id: vid,
            image_generation: img_gen,
            sample_count: group.len() as u64,
            first_sampled_at_utc_ms: first.sampled_at_utc_ms,
            last_sampled_at_utc_ms: last.sampled_at_utc_ms,
            observed_host_allocated_delta_bytes: host_delta,
            observed_volume_used_delta_bytes: used_delta,
            shared_by_projects: shared,
            associated_project_count: project_count,
        });
    }

    Ok(CapacityHistoryReport {
        stats_schema_version: STATS_SCHEMA_VERSION,
        range: filter.range.clone(),
        volume_id: filter.volume_id.clone(),
        samples,
        generation_summaries,
        notes,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportFormat {
    Jsonl,
    Json,
}

/// 流式导出历史操作事件（避免将全量历史一次性加载到内存）。
pub fn export_events_stream(
    cfg: &StatsConfig,
    range: &TimeRange,
    format: ExportFormat,
    mut writer: impl Write,
) -> Result<u64> {
    let Some(store) = StatsStore::open_read(cfg)? else {
        if format == ExportFormat::Json {
            writeln!(writer, "[]")?;
        }
        return Ok(0);
    };

    let db_schema_ver = read_schema_version(store.conn()).unwrap_or(1);
    let runtime_col = if db_schema_ver >= 3 {
        "e.runtime_env"
    } else {
        "NULL"
    };
    let mut sql = format!(
        "SELECT e.operation_id, e.build_id, b.version, b.git_commit, b.build_profile,
                e.project_id, p.display_name, e.workspace_id, e.volume_id, e.kind,
                e.started_at_utc_ms, e.finished_at_utc_ms, e.status, e.duration_ms,
                e.requested_mode, e.actual_mode, e.clone_supported, e.clone_verified,
                e.scanned_files, e.logical_bytes, e.cloned_bytes, e.written_bytes, e.partial_bytes,
                e.recovered_items, e.counts_json, e.timings_json, e.error_code, e.error_stage,
                {runtime_col}, e.data_complete, e.event_schema_version
         FROM operation_events e
         JOIN builds b ON b.build_id = e.build_id
         LEFT JOIN projects p ON p.project_id = e.project_id
         WHERE 1=1"
    );
    let mut params_vec: Vec<SqlValue> = Vec::new();
    append_event_filters(
        &mut sql,
        &mut params_vec,
        range,
        None,
        None,
        None,
        None,
        None,
    );
    sql.push_str(" ORDER BY e.started_at_utc_ms ASC, e.operation_id ASC");

    let mut stmt = store.conn().prepare(&sql).map_err(sqlite_err)?;
    let rows = stmt
        .query_map(
            rusqlite::params_from_iter(params_vec.iter()),
            map_operation_event_row,
        )
        .map_err(sqlite_err)?;

    let mut count = 0u64;
    if format == ExportFormat::Json {
        write!(writer, "[")?;
    }
    for row in rows {
        let ev = row.map_err(sqlite_err)?;
        let line = serde_json::to_string(&ev)
            .map_err(|e| Error::new("IO_ERROR", "stats", format!("序列化导出记录失败：{e}")))?;
        match format {
            ExportFormat::Jsonl => writeln!(writer, "{line}")?,
            ExportFormat::Json => {
                if count > 0 {
                    write!(writer, ",")?;
                }
                write!(writer, "{line}")?;
            }
        }
        count += 1;
    }
    if format == ExportFormat::Json {
        writeln!(writer, "]")?;
    }
    Ok(count)
}

#[derive(Debug, Clone)]
pub struct PruneOptions {
    pub before_utc_ms: u64,
    pub dry_run: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PruneReport {
    pub stats_schema_version: u32,
    pub dry_run: bool,
    pub before_utc_ms: u64,
    pub operation_events_affected: u64,
    pub volume_samples_affected: u64,
    pub deep_samples_affected: u64,
}

/// 预览或裁剪早于指定 UTC 毫秒的历史统计数据（仅操作统计库，绝不影响任何业务对象）。
pub fn prune_stats(cfg: &StatsConfig, opts: &PruneOptions) -> Result<PruneReport> {
    let cutoff = u64_to_i64(opts.before_utc_ms).unwrap_or(i64::MAX);
    if opts.dry_run {
        let Some(store) = StatsStore::open_read(cfg)? else {
            return Ok(PruneReport {
                stats_schema_version: STATS_SCHEMA_VERSION,
                dry_run: true,
                before_utc_ms: opts.before_utc_ms,
                operation_events_affected: 0,
                volume_samples_affected: 0,
                deep_samples_affected: 0,
            });
        };
        let conn = store.conn();
        let ops = count_before(
            conn,
            "SELECT COUNT(*) FROM operation_events WHERE started_at_utc_ms < ?1",
            cutoff,
        )?;
        let vols = count_before(
            conn,
            "SELECT COUNT(*) FROM volume_samples WHERE sampled_at_utc_ms < ?1",
            cutoff,
        )?;
        let deeps = count_before(
            conn,
            "SELECT COUNT(*) FROM deep_samples WHERE sampled_at_utc_ms < ?1",
            cutoff,
        )?;
        return Ok(PruneReport {
            stats_schema_version: STATS_SCHEMA_VERSION,
            dry_run: true,
            before_utc_ms: opts.before_utc_ms,
            operation_events_affected: ops,
            volume_samples_affected: vols,
            deep_samples_affected: deeps,
        });
    }

    let Some(store) = StatsStore::open_existing_write(cfg)? else {
        return Ok(PruneReport {
            stats_schema_version: STATS_SCHEMA_VERSION,
            dry_run: false,
            before_utc_ms: opts.before_utc_ms,
            operation_events_affected: 0,
            volume_samples_affected: 0,
            deep_samples_affected: 0,
        });
    };
    let conn = store.conn();
    let (ops, vols, deeps) = retry_sqlite(|| {
        let tx =
            rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
        let ops = tx.execute(
            "DELETE FROM operation_events WHERE started_at_utc_ms < ?1",
            params![cutoff],
        )? as u64;
        let vols = tx.execute(
            "DELETE FROM volume_samples WHERE sampled_at_utc_ms < ?1",
            params![cutoff],
        )? as u64;
        let deeps = tx.execute(
            "DELETE FROM deep_samples WHERE sampled_at_utc_ms < ?1",
            params![cutoff],
        )? as u64;
        tx.commit()?;
        Ok((ops, vols, deeps))
    })?;

    Ok(PruneReport {
        stats_schema_version: STATS_SCHEMA_VERSION,
        dry_run: false,
        before_utc_ms: opts.before_utc_ms,
        operation_events_affected: ops,
        volume_samples_affected: vols,
        deep_samples_affected: deeps,
    })
}

fn count_before(conn: &rusqlite::Connection, sql: &str, cutoff: i64) -> Result<u64> {
    let n: i64 = conn
        .query_row(sql, params![cutoff], |r| r.get(0))
        .map_err(sqlite_err)?;
    Ok(i64_to_u64(n).unwrap_or(0))
}

#[allow(clippy::too_many_arguments)]
fn append_event_filters(
    sql: &mut String,
    params_vec: &mut Vec<SqlValue>,
    range: &TimeRange,
    project_id: Option<&str>,
    workspace_id: Option<&str>,
    volume_id: Option<&str>,
    app_version: Option<&str>,
    operation_kind: Option<&str>,
) {
    if let Some(from) = range.from_utc_ms {
        sql.push_str(" AND e.started_at_utc_ms >= ?");
        params_vec.push(SqlValue::from(u64_to_i64(from).unwrap_or(i64::MAX)));
    }
    if let Some(to) = range.to_utc_ms {
        sql.push_str(" AND e.started_at_utc_ms < ?");
        params_vec.push(SqlValue::from(u64_to_i64(to).unwrap_or(i64::MAX)));
    }
    if let Some(pid) = project_id {
        sql.push_str(" AND e.project_id = ?");
        params_vec.push(SqlValue::from(pid.to_owned()));
    }
    if let Some(ws) = workspace_id {
        sql.push_str(" AND e.workspace_id = ?");
        params_vec.push(SqlValue::from(ws.to_owned()));
    }
    if let Some(vid) = volume_id {
        sql.push_str(" AND e.volume_id = ?");
        params_vec.push(SqlValue::from(vid.to_owned()));
    }
    if let Some(ver) = app_version {
        sql.push_str(" AND b.version = ?");
        params_vec.push(SqlValue::from(ver.to_owned()));
    }
    if let Some(kind) = operation_kind {
        sql.push_str(" AND e.kind = ?");
        params_vec.push(SqlValue::from(kind.to_owned()));
    }
}

fn map_operation_event_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<OperationEvent> {
    let status_raw: String = row.get(12)?;
    let status = OperationStatus::parse(&status_raw).unwrap_or(OperationStatus::Failed);
    Ok(OperationEvent {
        operation_id: row.get(0)?,
        build_id: row.get(1)?,
        version: row.get(2)?,
        git_commit: row.get(3)?,
        build_profile: row.get(4)?,
        project_id: row.get(5)?,
        project_display_name: row.get(6)?,
        workspace_id: row.get(7)?,
        volume_id: row.get(8)?,
        kind: row.get(9)?,
        started_at_utc_ms: i64_to_u64(row.get::<_, i64>(10)?).unwrap_or(0),
        finished_at_utc_ms: i64_to_u64(row.get::<_, i64>(11)?).unwrap_or(0),
        status,
        duration_ms: i64_to_u64(row.get::<_, i64>(13)?).unwrap_or(0),
        requested_mode: row.get(14)?,
        actual_mode: row.get(15)?,
        clone_supported: row.get::<_, Option<i64>>(16)?.map(|v| v != 0),
        clone_verified: row.get::<_, Option<i64>>(17)?.map(|v| v != 0),
        scanned_files: row.get::<_, Option<i64>>(18)?.and_then(i64_to_u64),
        logical_bytes: row.get::<_, Option<i64>>(19)?.and_then(i64_to_u64),
        cloned_bytes: row.get::<_, Option<i64>>(20)?.and_then(i64_to_u64),
        written_bytes: row.get::<_, Option<i64>>(21)?.and_then(i64_to_u64),
        partial_bytes: row.get::<_, Option<i64>>(22)?.and_then(i64_to_u64),
        recovered_items: row.get::<_, Option<i64>>(23)?.and_then(i64_to_u64),
        counts_json: row.get(24)?,
        timings_json: row.get(25)?,
        error_code: row.get(26)?,
        error_stage: row.get(27)?,
        runtime_env: row.get(28)?,
        data_complete: row.get::<_, i64>(29)? != 0,
        event_schema_version: u32::try_from(row.get::<_, i64>(30)?).unwrap_or(1),
    })
}

fn map_volume_sample_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<VolumeSample> {
    Ok(VolumeSample {
        sample_id: row.get(0)?,
        volume_id: row.get(1)?,
        image_generation: row.get(2)?,
        build_id: row.get(3)?,
        operation_id: row.get(4)?,
        sampled_at_utc_ms: i64_to_u64(row.get::<_, i64>(5)?).unwrap_or(0),
        managed: row.get::<_, i64>(6)? != 0,
        is_physical_dev_drive: row.get::<_, i64>(7)? != 0,
        virtual_bytes: row.get::<_, Option<i64>>(8)?.and_then(i64_to_u64),
        volume_used_bytes: row.get::<_, Option<i64>>(9)?.and_then(i64_to_u64),
        volume_free_bytes: row.get::<_, Option<i64>>(10)?.and_then(i64_to_u64),
        image_length: row.get::<_, Option<i64>>(11)?.and_then(i64_to_u64),
        host_allocated_bytes: row.get::<_, Option<i64>>(12)?.and_then(i64_to_u64),
        host_free_bytes: row.get::<_, Option<i64>>(13)?.and_then(i64_to_u64),
        image_sparse: row.get::<_, Option<i64>>(14)?.map(|v| v != 0),
        sample_status: row.get(15)?,
        trigger: row.get(16)?,
    })
}

/// 统计同一工作卷上关联的不同项目数量（同时考虑操作事件与 v2 深度采样）。
fn count_distinct_projects_on_volume(
    store: &StatsStore,
    db_schema_ver: u32,
    volume_id: &str,
) -> Result<u64> {
    let sql = if db_schema_ver >= 2 {
        "SELECT COUNT(*) FROM (
            SELECT project_id FROM operation_events WHERE volume_id = ?1 AND project_id IS NOT NULL
            UNION
            SELECT project_id FROM deep_samples WHERE volume_id = ?1 AND project_id IS NOT NULL
        )"
    } else {
        "SELECT COUNT(DISTINCT project_id) FROM operation_events WHERE volume_id = ?1 AND project_id IS NOT NULL"
    };
    let n: i64 = store
        .conn()
        .query_row(sql, params![volume_id], |r| r.get(0))
        .map_err(sqlite_err)?;
    Ok(i64_to_u64(n).unwrap_or(0))
}

/// 查出指定项目关联的全部工作卷 ID。
fn discover_project_volumes(
    store: &StatsStore,
    db_schema_ver: u32,
    project_id: &str,
    repo: Option<&Path>,
) -> Result<Vec<String>> {
    let sql = if db_schema_ver >= 2 {
        "SELECT DISTINCT volume_id FROM (
            SELECT volume_id FROM operation_events WHERE project_id = ?1 AND volume_id IS NOT NULL
            UNION
            SELECT volume_id FROM deep_samples WHERE project_id = ?1 AND volume_id IS NOT NULL
        ) ORDER BY volume_id ASC"
    } else {
        "SELECT DISTINCT volume_id FROM operation_events WHERE project_id = ?1 AND volume_id IS NOT NULL ORDER BY volume_id ASC"
    };
    let mut stmt = store.conn().prepare(sql).map_err(sqlite_err)?;
    let rows = stmt
        .query_map(params![project_id], |r| r.get::<_, String>(0))
        .map_err(sqlite_err)?;
    let mut vols = Vec::new();
    for r in rows {
        let v = r.map_err(sqlite_err)?;
        if !v.is_empty() {
            vols.push(v);
        }
    }
    if vols.is_empty()
        && let Some(repo_path) = repo
        && let Some(vid) = volume::resolve_canonical_volume_id(repo_path)
    {
        vols.push(vid);
    }
    Ok(vols)
}

fn count_distinct_volumes_in_range(store: &StatsStore, range: &TimeRange) -> Result<u64> {
    let mut sql = String::from("SELECT COUNT(DISTINCT volume_id) FROM volume_samples WHERE 1=1");
    let mut params_vec: Vec<SqlValue> = Vec::new();
    if let Some(from) = range.from_utc_ms {
        sql.push_str(" AND sampled_at_utc_ms >= ?");
        params_vec.push(SqlValue::from(u64_to_i64(from).unwrap_or(i64::MAX)));
    }
    if let Some(to) = range.to_utc_ms {
        sql.push_str(" AND sampled_at_utc_ms < ?");
        params_vec.push(SqlValue::from(u64_to_i64(to).unwrap_or(i64::MAX)));
    }
    let n: i64 = store
        .conn()
        .query_row(&sql, rusqlite::params_from_iter(params_vec.iter()), |r| {
            r.get(0)
        })
        .map_err(sqlite_err)?;
    Ok(i64_to_u64(n).unwrap_or(0))
}

#[allow(clippy::type_complexity)]
fn load_scoped_volume_capacity(
    store: &StatsStore,
    db_schema_ver: u32,
    range: &TimeRange,
    project_id: Option<&str>,
    repo: Option<&Path>,
    explicit_volume_id: Option<&str>,
    notes: &mut Vec<String>,
) -> Result<(
    Option<VolumeSample>,
    Option<CapacityPeriodSummary>,
    Option<String>,
    Vec<String>,
)> {
    // 1. 显式指定了 --volume
    if let Some(vid) = explicit_volume_id {
        if project_id.is_some() {
            let proj_cnt = count_distinct_projects_on_volume(store, db_schema_ver, vid)?;
            if proj_cnt > 1 {
                notes.push(format!(
                    "工作卷 {vid} 由 {proj_cnt} 个项目共享，为避免误归属，不将整卷容量及变化归属于单个项目；请去掉项目过滤后使用 stats capacity --volume {vid} 查看卷级容量"
                ));
                return Ok((
                    None,
                    None,
                    Some("shared-volume-unattributed".into()),
                    vec![vid.to_owned()],
                ));
            }
        }
        let latest = load_latest_volume_sample(store, range, Some(vid))?;
        let period = load_capacity_period_summary(store, range, Some(vid))?;
        return Ok((latest, period, Some("volume".into()), vec![]));
    }

    // 2. 按项目过滤（绝不泄露其他卷或共享卷的全局容量变化）
    if let Some(pid) = project_id {
        let vols = discover_project_volumes(store, db_schema_ver, pid, repo)?;
        if vols.is_empty() {
            notes.push("当前项目尚未关联到具体工作卷，不返回全局卷容量采样".into());
            return Ok((None, None, Some("no-associated-volume".into()), vec![]));
        }
        if vols.len() > 1 {
            notes.push(format!(
                "当前项目跨越 {} 个工作卷（{}），不混算整卷容量；请使用 --volume 或 stats capacity 分卷查看",
                vols.len(),
                vols.join(", ")
            ));
            return Ok((None, None, Some("multi-volume-unattributed".into()), vec![]));
        }
        let vid = &vols[0];
        let proj_cnt = count_distinct_projects_on_volume(store, db_schema_ver, vid)?;
        if proj_cnt > 1 {
            notes.push(format!(
                "工作卷 {vid} 由 {proj_cnt} 个项目共享，为避免误归属，不将整卷容量及变化归属于单个项目；请使用 yugfs stats capacity --volume {vid} 查看卷级容量"
            ));
            return Ok((
                None,
                None,
                Some("shared-volume-unattributed".into()),
                vec![vid.clone()],
            ));
        }
        let latest = load_latest_volume_sample(store, range, Some(vid))?;
        let period = load_capacity_period_summary(store, range, Some(vid))?;
        notes.push(format!(
            "容量采样已限定为该项目所在工作卷 {vid} 与所选时间范围（仍反映整卷空间，含 YuGFS 之外文件）"
        ));
        return Ok((
            latest,
            period,
            Some("project-exclusive-volume".into()),
            vec![],
        ));
    }

    // 3. 全局视图：严格按所选时间范围过滤；若时间范围内包含多个不同卷，不混算单一峰值/变化
    let distinct_vols = count_distinct_volumes_in_range(store, range)?;
    let latest = load_latest_volume_sample(store, range, None)?;
    if distinct_vols > 1 {
        notes.push(format!(
            "所选时间范围内包含 {distinct_vols} 个不同工作卷的容量样本，未汇总跨卷周期峰值；请指定 --volume 或使用 stats capacity 分卷查看"
        ));
        return Ok((
            latest,
            None,
            Some("multi-volume-unattributed".into()),
            vec![],
        ));
    }
    let period = load_capacity_period_summary(store, range, None)?;
    Ok((latest, period, Some("global".into()), vec![]))
}

fn load_capacity_period_summary(
    store: &StatsStore,
    range: &TimeRange,
    volume_id: Option<&str>,
) -> Result<Option<CapacityPeriodSummary>> {
    let mut sql = String::from(
        "SELECT COUNT(*), MAX(volume_used_bytes), MAX(host_allocated_bytes), MIN(host_allocated_bytes)
         FROM volume_samples WHERE 1=1",
    );
    let mut params_vec: Vec<SqlValue> = Vec::new();
    if let Some(vid) = volume_id {
        sql.push_str(" AND volume_id = ?");
        params_vec.push(SqlValue::from(vid.to_owned()));
    }
    if let Some(from) = range.from_utc_ms {
        sql.push_str(" AND sampled_at_utc_ms >= ?");
        params_vec.push(SqlValue::from(u64_to_i64(from).unwrap_or(i64::MAX)));
    }
    if let Some(to) = range.to_utc_ms {
        sql.push_str(" AND sampled_at_utc_ms < ?");
        params_vec.push(SqlValue::from(u64_to_i64(to).unwrap_or(i64::MAX)));
    }
    let (count, peak_used, peak_host, min_host): (i64, Option<i64>, Option<i64>, Option<i64>) =
        store
            .conn()
            .query_row(&sql, rusqlite::params_from_iter(params_vec.iter()), |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })
            .map_err(sqlite_err)?;
    let sample_count = i64_to_u64(count).unwrap_or(0);
    if sample_count == 0 {
        return Ok(None);
    }

    let mut latest_sql = String::from(
        "SELECT volume_used_bytes, host_allocated_bytes FROM volume_samples WHERE 1=1",
    );
    if volume_id.is_some() {
        latest_sql.push_str(" AND volume_id = ?");
    }
    if range.from_utc_ms.is_some() {
        latest_sql.push_str(" AND sampled_at_utc_ms >= ?");
    }
    if range.to_utc_ms.is_some() {
        latest_sql.push_str(" AND sampled_at_utc_ms < ?");
    }
    latest_sql.push_str(" ORDER BY sampled_at_utc_ms DESC, sample_id DESC LIMIT 1");
    let (latest_used, latest_host): (Option<i64>, Option<i64>) = store
        .conn()
        .query_row(
            &latest_sql,
            rusqlite::params_from_iter(params_vec.iter()),
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .map_err(sqlite_err)?;

    Ok(Some(CapacityPeriodSummary {
        sample_count,
        peak_volume_used_bytes: peak_used.and_then(i64_to_u64),
        latest_volume_used_bytes: latest_used.and_then(i64_to_u64),
        peak_host_allocated_bytes: peak_host.and_then(i64_to_u64),
        min_host_allocated_bytes: min_host.and_then(i64_to_u64),
        latest_host_allocated_bytes: latest_host.and_then(i64_to_u64),
    }))
}

fn load_latest_volume_sample(
    store: &StatsStore,
    range: &TimeRange,
    volume_id: Option<&str>,
) -> Result<Option<VolumeSample>> {
    let mut sql = String::from(
        "SELECT sample_id, volume_id, image_generation, build_id, operation_id,
                sampled_at_utc_ms, managed, is_physical_dev_drive,
                virtual_bytes, volume_used_bytes, volume_free_bytes,
                image_length, host_allocated_bytes, host_free_bytes,
                image_sparse, sample_status, trigger
         FROM volume_samples
         WHERE 1=1",
    );
    let mut params_vec: Vec<SqlValue> = Vec::new();
    if let Some(vid) = volume_id {
        sql.push_str(" AND volume_id = ?");
        params_vec.push(SqlValue::from(vid.to_owned()));
    }
    if let Some(from) = range.from_utc_ms {
        sql.push_str(" AND sampled_at_utc_ms >= ?");
        params_vec.push(SqlValue::from(u64_to_i64(from).unwrap_or(i64::MAX)));
    }
    if let Some(to) = range.to_utc_ms {
        sql.push_str(" AND sampled_at_utc_ms < ?");
        params_vec.push(SqlValue::from(u64_to_i64(to).unwrap_or(i64::MAX)));
    }
    sql.push_str(" ORDER BY sampled_at_utc_ms DESC, sample_id DESC LIMIT 1");
    let mut stmt = store.conn().prepare(&sql).map_err(sqlite_err)?;
    let mut rows = stmt
        .query_map(
            rusqlite::params_from_iter(params_vec.iter()),
            map_volume_sample_row,
        )
        .map_err(sqlite_err)?;
    match rows.next() {
        Some(r) => Ok(Some(r.map_err(sqlite_err)?)),
        None => Ok(None),
    }
}

fn load_latest_deep_sample(
    store: &StatsStore,
    db_schema_ver: u32,
    range: &TimeRange,
    project_id: Option<&str>,
    workspace_id: Option<&str>,
    volume_id: Option<&str>,
    notes: &mut Vec<String>,
) -> Result<Option<DeepSample>> {
    let has_scope_filter = project_id.is_some() || workspace_id.is_some() || volume_id.is_some();
    if db_schema_ver < 2 && has_scope_filter {
        notes.push("历史统计库为 schema v1，深度物理簇快照缺少项目/工作空间/卷关联字段，过滤视图不返回全局深度快照".into());
        return Ok(None);
    }

    let mut sql = if db_schema_ver >= 2 {
        String::from(
            "SELECT sample_id, scope_kind, scope_id, project_id, workspace_id, volume_id,
                    scope_definition, sampled_at_utc_ms,
                    build_id, logical_bytes, deduped_physical_bytes, shared_physical_bytes,
                    unique_physical_bytes, unallocated_bytes, file_count, failed_count,
                    skipped_links, measurement_complete, probe_ms, caveats_json
             FROM deep_samples
             WHERE 1=1",
        )
    } else {
        String::from(
            "SELECT sample_id, scope_kind, scope_id, NULL, NULL, NULL,
                    scope_definition, sampled_at_utc_ms,
                    build_id, logical_bytes, deduped_physical_bytes, shared_physical_bytes,
                    unique_physical_bytes, unallocated_bytes, file_count, failed_count,
                    skipped_links, measurement_complete, probe_ms, caveats_json
             FROM deep_samples
             WHERE 1=1",
        )
    };
    let mut params_vec: Vec<SqlValue> = Vec::new();
    if let Some(from) = range.from_utc_ms {
        sql.push_str(" AND sampled_at_utc_ms >= ?");
        params_vec.push(SqlValue::from(u64_to_i64(from).unwrap_or(i64::MAX)));
    }
    if let Some(to) = range.to_utc_ms {
        sql.push_str(" AND sampled_at_utc_ms < ?");
        params_vec.push(SqlValue::from(u64_to_i64(to).unwrap_or(i64::MAX)));
    }
    if db_schema_ver >= 2 {
        if let Some(pid) = project_id {
            sql.push_str(" AND project_id = ?");
            params_vec.push(SqlValue::from(pid.to_owned()));
        }
        if let Some(ws) = workspace_id {
            sql.push_str(" AND workspace_id = ?");
            params_vec.push(SqlValue::from(ws.to_owned()));
        }
        if let Some(vid) = volume_id {
            sql.push_str(" AND volume_id = ?");
            params_vec.push(SqlValue::from(vid.to_owned()));
        }
    }
    sql.push_str(" ORDER BY sampled_at_utc_ms DESC, sample_id DESC LIMIT 1");

    let mut stmt = store.conn().prepare(&sql).map_err(sqlite_err)?;
    let mut rows = stmt
        .query_map(rusqlite::params_from_iter(params_vec.iter()), |row| {
            let caveats_raw: String = row.get(19)?;
            let caveats: Vec<String> = serde_json::from_str(&caveats_raw).unwrap_or_default();
            Ok(DeepSample {
                sample_id: row.get(0)?,
                scope_kind: row.get(1)?,
                scope_id: row.get(2)?,
                project_id: row.get(3)?,
                workspace_id: row.get(4)?,
                volume_id: row.get(5)?,
                scope_definition: row.get(6)?,
                sampled_at_utc_ms: i64_to_u64(row.get::<_, i64>(7)?).unwrap_or(0),
                build_id: row.get(8)?,
                logical_bytes: i64_to_u64(row.get::<_, i64>(9)?).unwrap_or(0),
                deduped_physical_bytes: i64_to_u64(row.get::<_, i64>(10)?).unwrap_or(0),
                shared_physical_bytes: i64_to_u64(row.get::<_, i64>(11)?).unwrap_or(0),
                unique_physical_bytes: i64_to_u64(row.get::<_, i64>(12)?).unwrap_or(0),
                unallocated_bytes: i64_to_u64(row.get::<_, i64>(13)?).unwrap_or(0),
                file_count: i64_to_u64(row.get::<_, i64>(14)?).unwrap_or(0),
                failed_count: i64_to_u64(row.get::<_, i64>(15)?).unwrap_or(0),
                skipped_links: i64_to_u64(row.get::<_, i64>(16)?).unwrap_or(0),
                measurement_complete: row.get::<_, i64>(17)? != 0,
                probe_ms: i64_to_u64(row.get::<_, i64>(18)?).unwrap_or(0),
                caveats,
            })
        })
        .map_err(sqlite_err)?;
    match rows.next() {
        Some(r) => Ok(Some(r.map_err(sqlite_err)?)),
        None => Ok(None),
    }
}
