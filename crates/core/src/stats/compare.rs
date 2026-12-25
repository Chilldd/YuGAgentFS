//! 版本对比、nearest-rank 分位数计算与可比性评估。

use super::{
    event::STATS_SCHEMA_VERSION,
    query::{TimeRange, resolve_project_id_filter},
    store::{StatsConfig, StatsStore, sqlite_err},
};
use crate::{Error, Result};
use rusqlite::types::Value as SqlValue;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// 初版最小建议样本量阈值（低于该值会提示样本不足，达到不代表统计学显著）。
pub const MIN_RECOMMENDED_SAMPLES: u64 = 20;

/// 耗时分布摘要（nearest-rank 分位数）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LatencySummary {
    pub sample_count: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avg_ms: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub p50_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub p95_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub p99_ms: Option<u64>,
}

/// 按 nearest-rank 算法计算有序样本的分位数与均值。
pub fn compute_latency_summary(samples: &[u64]) -> LatencySummary {
    let n = samples.len();
    if n == 0 {
        return LatencySummary::default();
    }
    let mut sorted = samples.to_vec();
    sorted.sort_unstable();
    let sum: u128 = sorted.iter().map(|&v| u128::from(v)).sum();
    let avg = round_2(sum as f64 / n as f64);
    LatencySummary {
        sample_count: n as u64,
        avg_ms: Some(avg),
        min_ms: sorted.first().copied(),
        max_ms: sorted.last().copied(),
        p50_ms: Some(nearest_rank(&sorted, 0.50)),
        p95_ms: Some(nearest_rank(&sorted, 0.95)),
        p99_ms: Some(nearest_rank(&sorted, 0.99)),
    }
}

/// Nearest-rank 算法：1-indexed 第 `ceil(p * n)` 项。
pub fn nearest_rank(sorted: &[u64], p: f64) -> u64 {
    debug_assert!(!sorted.is_empty());
    let n = sorted.len();
    let rank = (p * n as f64).ceil() as usize;
    let idx = rank.saturating_sub(1).min(n - 1);
    sorted[idx]
}

pub(crate) fn round_2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

/// 版本对比查询参数。
#[derive(Debug, Clone)]
pub struct CompareFilter {
    pub before_version: String,
    pub after_version: String,
    pub from_commit: Option<String>,
    pub to_commit: Option<String>,
    pub operation_kind: Option<String>,
    pub repo: Option<PathBuf>,
    pub project_id: Option<String>,
    pub actual_mode: Option<String>,
    pub build_profile: Option<String>,
    pub range: TimeRange,
}

/// 单个对比侧的聚合指标。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VersionSliceMetrics {
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit_filter: Option<String>,
    pub distinct_commits: Vec<String>,
    pub distinct_profiles: Vec<String>,
    pub distinct_modes: Vec<String>,
    pub operations_total: u64,
    pub operations_succeeded: u64,
    pub operations_failed: u64,
    pub operations_cancelled: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub success_rate: Option<f64>,
    pub success_rate_denominator: u64,
    pub latency: LatencySummary,
}

/// 版本对比差值。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompareDelta {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avg_change_pct: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub p50_change_pct: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub p95_change_pct: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub p99_change_pct: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub success_rate_delta_pp: Option<f64>,
}

/// 版本对比报告。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompareReport {
    pub stats_schema_version: u32,
    pub comparison_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actual_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_utc_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_utc_ms: Option<u64>,
    pub before: VersionSliceMetrics,
    pub after: VersionSliceMetrics,
    pub delta: CompareDelta,
    pub comparability: String,
    pub caveats: Vec<String>,
}

/// 对比两个版本的历史性能与成功率。
pub fn compare_versions(cfg: &StatsConfig, filter: &CompareFilter) -> Result<CompareReport> {
    if filter.before_version.trim().is_empty() || filter.after_version.trim().is_empty() {
        return Err(Error::new(
            "INVALID_ARGUMENT",
            "arguments",
            "版本对比必须指定 before 与 after 版本号",
        ));
    }
    let resolved_project_id =
        resolve_project_id_filter(filter.repo.as_deref(), filter.project_id.as_deref())?;

    let store_opt = StatsStore::open_read(cfg)?;
    let (before, after) = match store_opt {
        None => (
            empty_slice(&filter.before_version, filter.from_commit.clone()),
            empty_slice(&filter.after_version, filter.to_commit.clone()),
        ),
        Some(store) => (
            query_slice(
                &store,
                &filter.before_version,
                filter.from_commit.as_deref(),
                filter,
                resolved_project_id.as_deref(),
            )?,
            query_slice(
                &store,
                &filter.after_version,
                filter.to_commit.as_deref(),
                filter,
                resolved_project_id.as_deref(),
            )?,
        ),
    };

    let delta = CompareDelta {
        avg_change_pct: pct_change_f64(before.latency.avg_ms, after.latency.avg_ms),
        p50_change_pct: pct_change_u64(before.latency.p50_ms, after.latency.p50_ms),
        p95_change_pct: pct_change_u64(before.latency.p95_ms, after.latency.p95_ms),
        p99_change_pct: pct_change_u64(before.latency.p99_ms, after.latency.p99_ms),
        success_rate_delta_pp: match (before.success_rate, after.success_rate) {
            (Some(b), Some(a)) => Some(round_2((a - b) * 100.0)),
            _ => None,
        },
    };

    let mut caveats = vec![
        "日常使用历史对比（observational）受仓库规模、文件热缓存与并发负载变化影响，不等同于受控基准实验".into(),
    ];
    let mut insufficient = false;
    let mut partial = false;

    if before.latency.sample_count == 0 || after.latency.sample_count == 0 {
        insufficient = true;
        caveats.push("至少一侧缺少成功操作样本，无法计算耗时变化".into());
    } else if before.latency.sample_count < MIN_RECOMMENDED_SAMPLES
        || after.latency.sample_count < MIN_RECOMMENDED_SAMPLES
    {
        partial = true;
        caveats.push(format!(
            "样本量低于建议阈值（before={}, after={}, 建议至少 {} 次）",
            before.latency.sample_count, after.latency.sample_count, MIN_RECOMMENDED_SAMPLES
        ));
    }

    if filter.operation_kind.is_none() {
        partial = true;
        caveats.push("未按 --operation 限定单一操作类型，混合操作耗时可比性有限".into());
    }
    if resolved_project_id.is_none() {
        partial = true;
        caveats.push("未按项目过滤，跨项目工作量差异可能影响耗时".into());
    }
    if before.distinct_profiles != after.distinct_profiles
        && !before.distinct_profiles.is_empty()
        && !after.distinct_profiles.is_empty()
    {
        partial = true;
        caveats.push(format!(
            "两侧构建 profile 存在差异（before={:?}, after={:?}）",
            before.distinct_profiles, after.distinct_profiles
        ));
    }
    if before.distinct_modes != after.distinct_modes
        && !before.distinct_modes.is_empty()
        && !after.distinct_modes.is_empty()
    {
        partial = true;
        caveats.push(format!(
            "两侧实际执行模式存在差异（before={:?}, after={:?}）",
            before.distinct_modes, after.distinct_modes
        ));
    }

    let comparability = if insufficient {
        "insufficient"
    } else if partial {
        "partial"
    } else {
        "comparable"
    }
    .to_owned();

    Ok(CompareReport {
        stats_schema_version: STATS_SCHEMA_VERSION,
        comparison_type: "observational".into(),
        operation_kind: filter.operation_kind.clone(),
        project_id: resolved_project_id,
        actual_mode: filter.actual_mode.clone(),
        from_utc_ms: filter.range.from_utc_ms,
        to_utc_ms: filter.range.to_utc_ms,
        before,
        after,
        delta,
        comparability,
        caveats,
    })
}

fn empty_slice(version: &str, commit_filter: Option<String>) -> VersionSliceMetrics {
    VersionSliceMetrics {
        version: version.to_owned(),
        commit_filter,
        distinct_commits: vec![],
        distinct_profiles: vec![],
        distinct_modes: vec![],
        operations_total: 0,
        operations_succeeded: 0,
        operations_failed: 0,
        operations_cancelled: 0,
        success_rate: None,
        success_rate_denominator: 0,
        latency: LatencySummary::default(),
    }
}

fn query_slice(
    store: &StatsStore,
    version: &str,
    commit_prefix: Option<&str>,
    filter: &CompareFilter,
    project_id: Option<&str>,
) -> Result<VersionSliceMetrics> {
    let mut sql = String::from(
        "SELECT e.status, e.duration_ms, b.git_commit, b.build_profile, e.actual_mode
         FROM operation_events e
         JOIN builds b ON b.build_id = e.build_id
         WHERE b.version = ?",
    );
    let mut params: Vec<SqlValue> = vec![SqlValue::from(version.to_owned())];

    if let Some(c) = commit_prefix {
        sql.push_str(" AND b.git_commit LIKE ?");
        params.push(SqlValue::from(format!("{c}%")));
    }
    if let Some(kind) = &filter.operation_kind {
        sql.push_str(" AND e.kind = ?");
        params.push(SqlValue::from(kind.clone()));
    }
    if let Some(pid) = project_id {
        sql.push_str(" AND e.project_id = ?");
        params.push(SqlValue::from(pid.to_owned()));
    }
    if let Some(mode) = &filter.actual_mode {
        sql.push_str(" AND e.actual_mode = ?");
        params.push(SqlValue::from(mode.clone()));
    }
    if let Some(prof) = &filter.build_profile {
        sql.push_str(" AND b.build_profile = ?");
        params.push(SqlValue::from(prof.clone()));
    }
    if let Some(from) = filter.range.from_utc_ms {
        sql.push_str(" AND e.started_at_utc_ms >= ?");
        params.push(SqlValue::from(i64::try_from(from).unwrap_or(i64::MAX)));
    }
    if let Some(to) = filter.range.to_utc_ms {
        sql.push_str(" AND e.started_at_utc_ms < ?");
        params.push(SqlValue::from(i64::try_from(to).unwrap_or(i64::MAX)));
    }

    let mut stmt = store.conn().prepare(&sql).map_err(sqlite_err)?;
    let rows = stmt
        .query_map(rusqlite::params_from_iter(params.iter()), |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Option<String>>(4)?,
            ))
        })
        .map_err(sqlite_err)?;

    let mut total = 0u64;
    let mut succeeded = 0u64;
    let mut failed = 0u64;
    let mut cancelled = 0u64;
    let mut durations: Vec<u64> = Vec::new();
    let mut commits = std::collections::BTreeSet::new();
    let mut profiles = std::collections::BTreeSet::new();
    let mut modes = std::collections::BTreeSet::new();

    for row in rows {
        let (status, dur, commit, profile, mode) = row.map_err(sqlite_err)?;
        total += 1;
        if let Some(c) = commit.filter(|s| !s.is_empty()) {
            commits.insert(c);
        }
        profiles.insert(profile);
        if let Some(m) = mode.filter(|s| !s.is_empty()) {
            modes.insert(m);
        }
        match status.as_str() {
            "succeeded" => {
                succeeded += 1;
                if let Ok(d) = u64::try_from(dur) {
                    durations.push(d);
                }
            }
            "failed" => failed += 1,
            "cancelled" => cancelled += 1,
            _ => {}
        }
    }

    let denom = succeeded + failed;
    let success_rate = if denom > 0 {
        Some(round_2((succeeded as f64 / denom as f64) * 10000.0) / 10000.0)
    } else {
        None
    };

    Ok(VersionSliceMetrics {
        version: version.to_owned(),
        commit_filter: commit_prefix.map(str::to_owned),
        distinct_commits: commits.into_iter().collect(),
        distinct_profiles: profiles.into_iter().collect(),
        distinct_modes: modes.into_iter().collect(),
        operations_total: total,
        operations_succeeded: succeeded,
        operations_failed: failed,
        operations_cancelled: cancelled,
        success_rate,
        success_rate_denominator: denom,
        latency: compute_latency_summary(&durations),
    })
}

fn pct_change_u64(before: Option<u64>, after: Option<u64>) -> Option<f64> {
    let (b, a) = (before?, after?);
    if b == 0 {
        return None;
    }
    Some(round_2(((a as f64 - b as f64) / b as f64) * 100.0))
}

fn pct_change_f64(before: Option<f64>, after: Option<f64>) -> Option<f64> {
    let (b, a) = (before?, after?);
    if b <= 0.0 {
        return None;
    }
    Some(round_2(((a - b) / b) * 100.0))
}
