use serde_json::{Value, json};
use std::{collections::HashSet, io::BufWriter, path::PathBuf};
use yugfs_core::{
    Error, Result,
    stats::{
        self, CapacityQueryFilter, CompareFilter, DEFAULT_HISTORY_LIMIT, ExportFormat,
        HistoryFilter, MAX_HISTORY_LIMIT, PruneOptions, SampleOptions, StatsConfig, SummaryFilter,
        SummaryGroupBy, TimeRange,
    },
    *,
};

pub(super) const USAGE_SUMMARY: &str = "用法：yugfs stats summary [--days N | --today] [--from 时间] [--to 时间] [--repo 路径] [--workspace ID] [--volume 卷ID] [--app-version 版本] [--operation 类型] [--group-by project|version]";
pub(super) const USAGE_DEDUP: &str = "用法：yugfs stats dedup [--id 操作ID] [--repo 路径] [--workspace ID] [--volume 卷ID] [--days N | --today] [--from 时间] [--to 时间] [--operation 类型] [--app-version 版本] [--limit N] [--offset N]";
pub(super) const USAGE_HISTORY: &str = "用法：yugfs stats history [--limit N] [--offset N] [--days N | --today] [--from 时间] [--to 时间] [--repo 路径] [--workspace ID] [--volume 卷ID] [--app-version 版本] [--operation 类型]";
pub(super) const USAGE_VERSIONS: &str =
    "用法：yugfs stats versions [--days N | --today] [--from 时间] [--to 时间]";
pub(super) const USAGE_COMPARE: &str = "用法：yugfs stats compare <旧版本> <新版本> [--operation 类型] [--repo 路径] [--mode 模式] [--profile 构建模式] [--from-commit SHA] [--to-commit SHA] [--days N | --today] [--from 时间] [--to 时间]";
pub(super) const USAGE_CAPACITY: &str =
    "用法：yugfs stats capacity [--days N | --today] [--from 时间] [--to 时间] [--volume 卷ID]";
pub(super) const USAGE_SAMPLE: &str = "用法：yugfs stats sample [--repo 路径] [--all] [--deep]";
pub(super) const USAGE_EXPORT: &str =
    "用法：yugfs stats export [--days N | --today] [--from 时间] [--to 时间] [--format jsonl|json]";
pub(super) const USAGE_STATUS: &str = "用法：yugfs stats status";
pub(super) const USAGE_PRUNE: &str =
    "用法：yugfs stats prune --before <YYYY-MM-DD|UTC毫秒> (--dry-run | --yes)";

fn invalid_usage(msg: &str) -> Error {
    Error::new("INVALID_ARGUMENT", "arguments", msg)
}

pub fn is_subcommand(s: &str) -> bool {
    matches!(
        s,
        "summary"
            | "history"
            | "dedup"
            | "versions"
            | "compare"
            | "capacity"
            | "sample"
            | "export"
            | "status"
            | "prune"
    )
}

fn next_value<'a>(it: &mut std::slice::Iter<'a, String>, usage: &str) -> Result<&'a str> {
    it.next()
        .map(String::as_str)
        .filter(|s| !s.is_empty() && !s.starts_with("--"))
        .ok_or_else(|| invalid_usage(usage))
}

fn finalize_time_range(
    days: Option<u64>,
    today: bool,
    from: Option<u64>,
    to: Option<u64>,
    usage: &str,
) -> Result<TimeRange> {
    if (days.is_some() as u8 + u8::from(today) + u8::from(from.is_some() || to.is_some())) > 1 {
        return Err(invalid_usage(usage));
    }
    if let Some(d) = days {
        if d == 0 {
            return Err(invalid_usage(usage));
        }
        return Ok(TimeRange::last_days(d));
    }
    if today {
        return Ok(TimeRange::today_local());
    }
    if let (Some(f), Some(t)) = (from, to)
        && f >= t
    {
        return Err(Error::new(
            "INVALID_ARGUMENT",
            "arguments",
            "时间范围无效：--from 必须早于 --to",
        ));
    }
    Ok(TimeRange {
        from_utc_ms: from,
        to_utc_ms: to,
        label: if from.is_some() || to.is_some() {
            Some("custom".into())
        } else {
            Some("all-time".into())
        },
    })
}

pub fn summary(args: &[String]) -> Result<Value> {
    let mut days: Option<u64> = None;
    let mut today = false;
    let mut from: Option<u64> = None;
    let mut to: Option<u64> = None;
    let mut repo: Option<PathBuf> = None;
    let mut workspace_id: Option<String> = None;
    let mut volume_id: Option<String> = None;
    let mut app_version: Option<String> = None;
    let mut operation_kind: Option<String> = None;
    let mut group_by: Option<SummaryGroupBy> = None;
    let mut seen = HashSet::new();
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        if !seen.insert(flag.as_str()) {
            return Err(invalid_usage(USAGE_SUMMARY));
        }
        match flag.as_str() {
            "--days" => {
                days = Some(
                    next_value(&mut it, USAGE_SUMMARY)?
                        .parse::<u64>()
                        .map_err(|_| invalid_usage(USAGE_SUMMARY))?,
                );
            }
            "--today" => today = true,
            "--from" => {
                from = Some(stats::parse_timestamp_utc_ms(next_value(
                    &mut it,
                    USAGE_SUMMARY,
                )?)?)
            }
            "--to" => {
                to = Some(stats::parse_timestamp_utc_ms(next_value(
                    &mut it,
                    USAGE_SUMMARY,
                )?)?)
            }
            "--repo" => repo = Some(PathBuf::from(next_value(&mut it, USAGE_SUMMARY)?)),
            "--workspace" => workspace_id = Some(next_value(&mut it, USAGE_SUMMARY)?.to_owned()),
            "--volume" => volume_id = Some(next_value(&mut it, USAGE_SUMMARY)?.to_owned()),
            "--app-version" => app_version = Some(next_value(&mut it, USAGE_SUMMARY)?.to_owned()),
            "--operation" => operation_kind = Some(next_value(&mut it, USAGE_SUMMARY)?.to_owned()),
            "--group-by" => {
                group_by = Some(match next_value(&mut it, USAGE_SUMMARY)? {
                    "project" => SummaryGroupBy::Project,
                    "version" => SummaryGroupBy::Version,
                    _ => return Err(invalid_usage(USAGE_SUMMARY)),
                });
            }
            _ => return Err(invalid_usage(USAGE_SUMMARY)),
        }
    }
    let range = finalize_time_range(days, today, from, to, USAGE_SUMMARY)?;
    let cfg = StatsConfig::from_env()?;
    let report = stats::query_summary(
        &cfg,
        &SummaryFilter {
            range,
            repo,
            project_id: None,
            workspace_id,
            volume_id,
            app_version,
            operation_kind,
            group_by,
        },
    )?;
    Ok(json!(report))
}

pub fn history(args: &[String], dedup: bool) -> Result<Value> {
    let usage = if dedup { USAGE_DEDUP } else { USAGE_HISTORY };
    let mut id = None;
    let mut days: Option<u64> = None;
    let mut today = false;
    let mut from: Option<u64> = None;
    let mut to: Option<u64> = None;
    let mut repo: Option<PathBuf> = None;
    let mut workspace_id: Option<String> = None;
    let mut volume_id: Option<String> = None;
    let mut app_version: Option<String> = None;
    let mut operation_kind: Option<String> = None;
    let mut limit = DEFAULT_HISTORY_LIMIT;
    let mut offset = 0u64;
    let mut seen = HashSet::new();
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        if !seen.insert(flag.as_str()) {
            return Err(invalid_usage(usage));
        }
        match flag.as_str() {
            "--days" => {
                days = Some(
                    next_value(&mut it, usage)?
                        .parse::<u64>()
                        .map_err(|_| invalid_usage(usage))?,
                );
            }
            "--today" => today = true,
            "--from" => from = Some(stats::parse_timestamp_utc_ms(next_value(&mut it, usage)?)?),
            "--to" => to = Some(stats::parse_timestamp_utc_ms(next_value(&mut it, usage)?)?),
            "--repo" => repo = Some(PathBuf::from(next_value(&mut it, usage)?)),
            "--workspace" => workspace_id = Some(next_value(&mut it, usage)?.to_owned()),
            "--volume" => volume_id = Some(next_value(&mut it, usage)?.to_owned()),
            "--app-version" => app_version = Some(next_value(&mut it, usage)?.to_owned()),
            "--operation" => operation_kind = Some(next_value(&mut it, usage)?.to_owned()),
            "--id" if dedup => id = Some(next_value(&mut it, usage)?),
            "--limit" => {
                let n = next_value(&mut it, usage)?
                    .parse::<u64>()
                    .map_err(|_| invalid_usage(usage))?;
                if n == 0 || n > MAX_HISTORY_LIMIT {
                    return Err(Error::new(
                        "INVALID_ARGUMENT",
                        "arguments",
                        format!("--limit 必须在 1 到 {MAX_HISTORY_LIMIT} 之间"),
                    ));
                }
                limit = n;
            }
            "--offset" => {
                offset = next_value(&mut it, usage)?
                    .parse::<u64>()
                    .map_err(|_| invalid_usage(usage))?;
            }
            _ => return Err(invalid_usage(usage)),
        }
    }
    let range = finalize_time_range(days, today, from, to, usage)?;
    let cfg = StatsConfig::from_env()?;
    let filter = HistoryFilter {
        range,
        repo,
        project_id: None,
        workspace_id,
        volume_id,
        app_version,
        operation_kind,
        limit,
        offset,
    };
    if dedup {
        return stats::query_dedup(&cfg, &filter, id);
    }
    Ok(json!(stats::query_history(&cfg, &filter)?))
}

pub fn versions(args: &[String]) -> Result<Value> {
    let mut days: Option<u64> = None;
    let mut today = false;
    let mut from: Option<u64> = None;
    let mut to: Option<u64> = None;
    let mut seen = HashSet::new();
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        if !seen.insert(flag.as_str()) {
            return Err(invalid_usage(USAGE_VERSIONS));
        }
        match flag.as_str() {
            "--days" => {
                days = Some(
                    next_value(&mut it, USAGE_VERSIONS)?
                        .parse::<u64>()
                        .map_err(|_| invalid_usage(USAGE_VERSIONS))?,
                );
            }
            "--today" => today = true,
            "--from" => {
                from = Some(stats::parse_timestamp_utc_ms(next_value(
                    &mut it,
                    USAGE_VERSIONS,
                )?)?)
            }
            "--to" => {
                to = Some(stats::parse_timestamp_utc_ms(next_value(
                    &mut it,
                    USAGE_VERSIONS,
                )?)?)
            }
            _ => return Err(invalid_usage(USAGE_VERSIONS)),
        }
    }
    let range = finalize_time_range(days, today, from, to, USAGE_VERSIONS)?;
    let cfg = StatsConfig::from_env()?;
    Ok(json!(stats::query_versions(&cfg, &range)?))
}

pub fn compare(args: &[String]) -> Result<Value> {
    let mut positional: Vec<String> = Vec::new();
    let mut operation_kind: Option<String> = None;
    let mut repo: Option<PathBuf> = None;
    let mut actual_mode: Option<String> = None;
    let mut build_profile: Option<String> = None;
    let mut from_commit: Option<String> = None;
    let mut to_commit: Option<String> = None;
    let mut days: Option<u64> = None;
    let mut today = false;
    let mut from: Option<u64> = None;
    let mut to: Option<u64> = None;
    let mut seen = HashSet::new();
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        if arg.starts_with("--") {
            if !seen.insert(arg.as_str()) {
                return Err(invalid_usage(USAGE_COMPARE));
            }
            match arg.as_str() {
                "--operation" => {
                    operation_kind = Some(next_value(&mut it, USAGE_COMPARE)?.to_owned());
                }
                "--repo" => repo = Some(PathBuf::from(next_value(&mut it, USAGE_COMPARE)?)),
                "--mode" => actual_mode = Some(next_value(&mut it, USAGE_COMPARE)?.to_owned()),
                "--profile" => build_profile = Some(next_value(&mut it, USAGE_COMPARE)?.to_owned()),
                "--from-commit" => {
                    from_commit = Some(next_value(&mut it, USAGE_COMPARE)?.to_owned());
                }
                "--to-commit" => to_commit = Some(next_value(&mut it, USAGE_COMPARE)?.to_owned()),
                "--days" => {
                    days = Some(
                        next_value(&mut it, USAGE_COMPARE)?
                            .parse::<u64>()
                            .map_err(|_| invalid_usage(USAGE_COMPARE))?,
                    );
                }
                "--today" => today = true,
                "--from" => {
                    from = Some(stats::parse_timestamp_utc_ms(next_value(
                        &mut it,
                        USAGE_COMPARE,
                    )?)?);
                }
                "--to" => {
                    to = Some(stats::parse_timestamp_utc_ms(next_value(
                        &mut it,
                        USAGE_COMPARE,
                    )?)?);
                }
                _ => return Err(invalid_usage(USAGE_COMPARE)),
            }
        } else if !arg.starts_with('-') && positional.len() < 2 {
            positional.push(arg.clone());
        } else {
            return Err(invalid_usage(USAGE_COMPARE));
        }
    }
    if positional.len() != 2 {
        return Err(invalid_usage(USAGE_COMPARE));
    }
    let range = finalize_time_range(days, today, from, to, USAGE_COMPARE)?;
    let cfg = StatsConfig::from_env()?;
    let report = stats::compare_versions(
        &cfg,
        &CompareFilter {
            before_version: positional[0].clone(),
            after_version: positional[1].clone(),
            from_commit,
            to_commit,
            operation_kind,
            repo,
            project_id: None,
            actual_mode,
            build_profile,
            range,
        },
    )?;
    Ok(json!(report))
}

pub fn capacity(args: &[String]) -> Result<Value> {
    let mut days: Option<u64> = None;
    let mut today = false;
    let mut from: Option<u64> = None;
    let mut to: Option<u64> = None;
    let mut volume_id: Option<String> = None;
    let mut seen = HashSet::new();
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        if !seen.insert(flag.as_str()) {
            return Err(invalid_usage(USAGE_CAPACITY));
        }
        match flag.as_str() {
            "--days" => {
                days = Some(
                    next_value(&mut it, USAGE_CAPACITY)?
                        .parse::<u64>()
                        .map_err(|_| invalid_usage(USAGE_CAPACITY))?,
                );
            }
            "--today" => today = true,
            "--from" => {
                from = Some(stats::parse_timestamp_utc_ms(next_value(
                    &mut it,
                    USAGE_CAPACITY,
                )?)?)
            }
            "--to" => {
                to = Some(stats::parse_timestamp_utc_ms(next_value(
                    &mut it,
                    USAGE_CAPACITY,
                )?)?)
            }
            "--volume" => volume_id = Some(next_value(&mut it, USAGE_CAPACITY)?.to_owned()),
            _ => return Err(invalid_usage(USAGE_CAPACITY)),
        }
    }
    let range = finalize_time_range(days, today, from, to, USAGE_CAPACITY)?;
    let cfg = StatsConfig::from_env()?;
    Ok(json!(stats::query_capacity(
        &cfg,
        &CapacityQueryFilter { range, volume_id }
    )?))
}

pub fn sample(engine: &Engine, args: &[String], cancel: CancelToken) -> Result<Value> {
    let mut repo = PathBuf::from(".");
    let mut all = false;
    let mut deep = false;
    let mut seen = HashSet::new();
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        if !seen.insert(flag.as_str()) {
            return Err(invalid_usage(USAGE_SAMPLE));
        }
        match flag.as_str() {
            "--repo" => repo = PathBuf::from(next_value(&mut it, USAGE_SAMPLE)?),
            "--all" => all = true,
            "--deep" => deep = true,
            _ => return Err(invalid_usage(USAGE_SAMPLE)),
        }
    }
    let report = stats::collect_and_record_sample(
        engine,
        &SampleOptions {
            repo,
            all,
            deep,
            cancel,
        },
    )?;
    Ok(json!(report))
}

pub fn status(args: &[String]) -> Result<Value> {
    if !args.is_empty() {
        return Err(invalid_usage(USAGE_STATUS));
    }
    let cfg = StatsConfig::from_env()?;
    Ok(json!(stats::stats_status(&cfg)?))
}

pub fn prune(args: &[String]) -> Result<Value> {
    let mut before: Option<u64> = None;
    let mut dry_run = false;
    let mut yes = false;
    let mut seen = HashSet::new();
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        if !seen.insert(flag.as_str()) {
            return Err(invalid_usage(USAGE_PRUNE));
        }
        match flag.as_str() {
            "--before" => {
                before = Some(stats::parse_timestamp_utc_ms(next_value(
                    &mut it,
                    USAGE_PRUNE,
                )?)?);
            }
            "--dry-run" => dry_run = true,
            "--yes" => yes = true,
            _ => return Err(invalid_usage(USAGE_PRUNE)),
        }
    }
    let before_utc_ms = before.ok_or_else(|| invalid_usage(USAGE_PRUNE))?;
    if dry_run == yes {
        return Err(invalid_usage(USAGE_PRUNE));
    }
    let cfg = StatsConfig::from_env()?;
    Ok(json!(stats::prune_stats(
        &cfg,
        &PruneOptions {
            before_utc_ms,
            dry_run,
        }
    )?))
}

/// 流式导出本地统计历史（不包裹普通 JSON envelope，直接写 stdout）。
pub fn export_to_stdout(args: &[String]) -> Result<()> {
    let mut days: Option<u64> = None;
    let mut today = false;
    let mut from: Option<u64> = None;
    let mut to: Option<u64> = None;
    let mut format = ExportFormat::Jsonl;
    let mut seen = HashSet::new();
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        if !seen.insert(flag.as_str()) {
            return Err(invalid_usage(USAGE_EXPORT));
        }
        match flag.as_str() {
            "--days" => {
                days = Some(
                    next_value(&mut it, USAGE_EXPORT)?
                        .parse::<u64>()
                        .map_err(|_| invalid_usage(USAGE_EXPORT))?,
                );
            }
            "--today" => today = true,
            "--from" => {
                from = Some(stats::parse_timestamp_utc_ms(next_value(
                    &mut it,
                    USAGE_EXPORT,
                )?)?)
            }
            "--to" => {
                to = Some(stats::parse_timestamp_utc_ms(next_value(
                    &mut it,
                    USAGE_EXPORT,
                )?)?)
            }
            "--format" => {
                format = match next_value(&mut it, USAGE_EXPORT)? {
                    "jsonl" => ExportFormat::Jsonl,
                    "json" => ExportFormat::Json,
                    _ => return Err(invalid_usage(USAGE_EXPORT)),
                };
            }
            _ => return Err(invalid_usage(USAGE_EXPORT)),
        }
    }
    let range = finalize_time_range(days, today, from, to, USAGE_EXPORT)?;
    let cfg = StatsConfig::from_env()?;
    let stdout = std::io::stdout();
    let mut writer = BufWriter::new(stdout.lock());
    stats::export_events_stream(&cfg, &range, format, &mut writer)?;
    std::io::Write::flush(&mut writer)?;
    Ok(())
}

fn fmt_bytes(b: u64) -> String {
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const KIB: f64 = 1024.0;
    let f = b as f64;
    if f >= GIB {
        format!("{:.2} GiB", f / GIB)
    } else if f >= MIB {
        format!("{:.2} MiB", f / MIB)
    } else if f >= KIB {
        format!("{:.1} KiB", f / KIB)
    } else {
        format!("{b} B")
    }
}

pub fn show(cmd: &str, v: &Value) {
    match cmd {
        "version" => {
            let ver = v["version"].as_str().unwrap_or("unknown");
            let commit = v["gitCommit"]
                .as_str()
                .map(|c| &c[..c.len().min(12)])
                .unwrap_or("unknown");
            let dirty = match v["gitDirty"].as_bool() {
                Some(true) => " dirty",
                Some(false) => " clean",
                None => "",
            };
            let profile = v["buildProfile"].as_str().unwrap_or("unknown");
            let target = v["targetTriple"].as_str().unwrap_or("unknown");
            let build_id = v["buildId"].as_str().unwrap_or("unknown");
            println!(
                "yugfs {ver} (build {build_id}, commit {commit}{dirty}, profile {profile}, target {target})"
            );
        }
        "stats summary" => {
            if v["hasRecords"] != Value::Bool(true) {
                println!("本地统计历史：暂无记录");
                for n in v["notes"].as_array().into_iter().flatten() {
                    if let Some(s) = n.as_str() {
                        println!("提示：{s}");
                    }
                }
                return;
            }
            let rate = v["successRate"]
                .as_f64()
                .map(|r| format!("{:.1}%", r * 100.0))
                .unwrap_or_else(|| "未知".into());
            let util = v["cloneUtilization"]
                .as_f64()
                .map(|r| format!("{:.1}%", r * 100.0))
                .unwrap_or_else(|| "未知".into());
            println!(
                "YuGFS 历史统计总览  操作总数 {}（成功 {} / 失败 {} / 取消 {}）  成功率 {}（样本 {}）",
                v["operationsTotal"],
                v["operationsSucceeded"],
                v["operationsFailed"],
                v["operationsCancelled"],
                rate,
                v["successRateDenominator"]
            );
            println!(
                "工作空间  创建 {}  删除 {}  External Apply {}  恢复操作 {}（恢复项 {}）",
                v["workspaceCreatedCount"],
                v["workspaceRemovedCount"],
                v["externalApplyCount"],
                v["recoverOperationCount"],
                v["recoveredItemCount"]
            );
            println!(
                "存储传输（历史成功累计）  块克隆 {}  复制写入 {}  克隆占比 {}  部分传输 {}",
                fmt_bytes(v["historicalClonedBytes"].as_u64().unwrap_or(0)),
                fmt_bytes(v["historicalWrittenBytes"].as_u64().unwrap_or(0)),
                util,
                fmt_bytes(v["partialTransferBytes"].as_u64().unwrap_or(0))
            );
            if let Some(cp) = v["volumeCapacityPeriod"].as_object() {
                let samples = cp["sampleCount"].as_u64().unwrap_or(0);
                let used_peak = cp
                    .get("peakVolumeUsedBytes")
                    .and_then(Value::as_u64)
                    .map(fmt_bytes)
                    .unwrap_or_else(|| "-".into());
                let used_now = cp
                    .get("latestVolumeUsedBytes")
                    .and_then(Value::as_u64)
                    .map(fmt_bytes)
                    .unwrap_or_else(|| "-".into());
                let host_peak = cp
                    .get("peakHostAllocatedBytes")
                    .and_then(Value::as_u64)
                    .map(fmt_bytes)
                    .unwrap_or_else(|| "-".into());
                let host_now = cp
                    .get("latestHostAllocatedBytes")
                    .and_then(Value::as_u64)
                    .map(fmt_bytes)
                    .unwrap_or_else(|| "-".into());
                println!(
                    "卷容量水位（周期内 {samples} 次采样）  卷已用峰值 {used_peak} / 当前 {used_now}  ·  VHDX 宿主峰值 {host_peak} / 当前 {host_now}"
                );
            }
            for op in v["byOperation"].as_array().into_iter().flatten() {
                let p50 = op["latency"]["p50Ms"]
                    .as_u64()
                    .map(|m| format!("{m} ms"))
                    .unwrap_or_else(|| "-".into());
                let p95 = op["latency"]["p95Ms"]
                    .as_u64()
                    .map(|m| format!("{m} ms"))
                    .unwrap_or_else(|| "-".into());
                println!(
                    "  {:<18} 总计 {:<5} 成功 {:<5} 失败 {:<4} P50 {:<10} P95 {}",
                    op["kind"].as_str().unwrap_or(""),
                    op["total"],
                    op["succeeded"],
                    op["failed"],
                    p50,
                    p95
                );
            }
            if let Some(groups) = v["groups"].as_array().filter(|g| !g.is_empty()) {
                println!("分组明细：");
                for g in groups {
                    let title = g["label"]
                        .as_str()
                        .or_else(|| g["key"].as_str())
                        .unwrap_or("");
                    println!(
                        "  {title}  操作 {}（成功 {}）  克隆 {}  写入 {}",
                        g["operationsTotal"],
                        g["operationsSucceeded"],
                        fmt_bytes(g["historicalClonedBytes"].as_u64().unwrap_or(0)),
                        fmt_bytes(g["historicalWrittenBytes"].as_u64().unwrap_or(0))
                    );
                }
            }
            for n in v["notes"].as_array().into_iter().flatten() {
                if let Some(s) = n.as_str() {
                    println!("提示：{s}");
                }
            }
        }
        "stats dedup" => {
            let t = &v["totals"];
            println!(
                "COW 创建克隆 {} B  去重累计确认共享 {} B  缺少确认值 {} 次",
                t["cowCreationClonedBytes"],
                t["cumulativeNewlySharedBytes"],
                t["missingConfirmations"]
            );
            let bytes = |n: &Value| {
                n.as_u64()
                    .map_or_else(|| "未知".into(), |n| format!("{n} B"))
            };
            for row in v["latestByScope"].as_array().into_iter().flatten() {
                println!(
                    "最近采样 {}  工作空间 {}  映射共享 {}",
                    row["sampledAtUtcMs"],
                    row["scope"]["workspaceIds"],
                    bytes(&row["mappedSharedBytes"])
                );
            }
            for row in v["daily"].as_array().into_iter().flatten() {
                println!(
                    "UTC 日起点 {}  确认新增 {}",
                    row["dayUtcMs"],
                    bytes(&row["totals"]["cumulativeNewlySharedBytes"])
                );
            }
            for row in v["comparisons"].as_array().into_iter().flatten() {
                let condition = &row["condition"];
                println!(
                    "同条件对照 {} {}  工作空间 {}",
                    condition["kind"], condition["mode"], condition["scope"]["workspaceIds"]
                );
                if let Some(builds) = row["builds"].as_object() {
                    for (id, b) in builds {
                        println!(
                            "  {}  {} 次  P50 {} ms  P95 {} ms  {}",
                            id,
                            b["samples"],
                            b["latency"]["p50Ms"],
                            b["latency"]["p95Ms"],
                            if b["lowSampleCount"] == true {
                                "样本较少"
                            } else {
                                ""
                            }
                        );
                    }
                }
            }
            for row in v["items"].as_array().into_iter().flatten() {
                let e = &row["event"];
                let m = &row["metrics"];
                println!(
                    "{} {} {} {} ms  预计减少 {}  确认新增 {}",
                    e["operationId"].as_str().unwrap_or(""),
                    e["kind"],
                    e["status"],
                    e["durationMs"],
                    bytes(&m["estimatedReclaimableBytes"]),
                    bytes(&m["newlySharedBytes"])
                );
            }
        }
        "stats history" => {
            println!(
                "历史事件（共 {} 条，展示 {} 条，offset {}）",
                v["totalCount"],
                v["items"].as_array().map_or(0, Vec::len),
                v["offset"]
            );
            for item in v["items"].as_array().into_iter().flatten() {
                println!(
                    "  {}  {:<18} {:<9} {:>6} ms  v{}  op={}",
                    item["startedAtUtcMs"],
                    item["kind"].as_str().unwrap_or(""),
                    item["status"].as_str().unwrap_or(""),
                    item["durationMs"],
                    item["version"].as_str().unwrap_or(""),
                    item["operationId"].as_str().unwrap_or("")
                );
            }
        }
        "stats versions" => {
            let rows = v["versions"].as_array();
            if rows.is_none_or(Vec::is_empty) {
                println!("暂无版本历史记录");
                return;
            }
            for row in rows.into_iter().flatten() {
                let commit = row["gitCommit"]
                    .as_str()
                    .map(|c| &c[..c.len().min(12)])
                    .unwrap_or("-");
                println!(
                    "v{}  commit={}  profile={}  总计={}（成功={} 失败={} 取消={}）",
                    row["version"].as_str().unwrap_or(""),
                    commit,
                    row["buildProfile"].as_str().unwrap_or(""),
                    row["operationsTotal"],
                    row["operationsSucceeded"],
                    row["operationsFailed"],
                    row["operationsCancelled"]
                );
            }
        }
        "stats compare" => {
            println!(
                "版本对比（{}）  {} -> {}  可比性：{}",
                v["comparisonType"].as_str().unwrap_or("observational"),
                v["before"]["version"].as_str().unwrap_or(""),
                v["after"]["version"].as_str().unwrap_or(""),
                v["comparability"].as_str().unwrap_or("")
            );
            println!(
                "  before: 样本 {}  P50 {:?} ms  P95 {:?} ms  中位文件 {:?}  中位字节 {:?}",
                v["before"]["latency"]["sampleCount"],
                v["before"]["latency"]["p50Ms"].as_u64(),
                v["before"]["latency"]["p95Ms"].as_u64(),
                v["before"]["workload"]["medianScannedFiles"].as_u64(),
                v["before"]["workload"]["medianLogicalBytes"]
                    .as_u64()
                    .map(fmt_bytes)
            );
            println!(
                "  after:  样本 {}  P50 {:?} ms  P95 {:?} ms  中位文件 {:?}  中位字节 {:?}",
                v["after"]["latency"]["sampleCount"],
                v["after"]["latency"]["p50Ms"].as_u64(),
                v["after"]["latency"]["p95Ms"].as_u64(),
                v["after"]["workload"]["medianScannedFiles"].as_u64(),
                v["after"]["workload"]["medianLogicalBytes"]
                    .as_u64()
                    .map(fmt_bytes)
            );
            if let Some(p50_pct) = v["delta"]["p50ChangePct"].as_f64() {
                println!("  P50 变化：{p50_pct:+.2}%");
            }
            if let Some(p95_pct) = v["delta"]["p95ChangePct"].as_f64() {
                println!("  P95 变化：{p95_pct:+.2}%");
            }
            for c in v["caveats"].as_array().into_iter().flatten() {
                if let Some(s) = c.as_str() {
                    println!("提示：{s}");
                }
            }
        }
        "stats capacity" => {
            let samples = v["samples"].as_array();
            if samples.is_none_or(Vec::is_empty) {
                println!("暂无容量采样记录（可执行 yugfs stats sample 采集）");
                return;
            }
            for s in samples.into_iter().flatten() {
                println!(
                    "  {}  卷 {}  卷已用 {:?}  卷剩余 {:?}  宿主分配 {:?}",
                    s["sampledAtUtcMs"],
                    s["volumeId"].as_str().unwrap_or(""),
                    s["volumeUsedBytes"].as_u64().map(fmt_bytes),
                    s["volumeFreeBytes"].as_u64().map(fmt_bytes),
                    s["hostAllocatedBytes"].as_u64().map(fmt_bytes)
                );
            }
        }
        "stats sample" => {
            println!(
                "显式采样完成  持久化状态 {}（persisted={}）  卷样本 {} 条  深度采样 {}",
                v["persistenceStatus"].as_str().unwrap_or("unknown"),
                v["persisted"],
                v["volumeSamples"].as_array().map_or(0, Vec::len),
                if v["deepSample"].is_object() {
                    "已记录"
                } else {
                    "未请求"
                }
            );
            for w in v["warnings"].as_array().into_iter().flatten() {
                if let Some(s) = w.as_str() {
                    println!("提示：{s}");
                }
            }
        }
        "stats status" => {
            println!(
                "统计库状态  启用 {}  存在 {}  路径 {}",
                v["enabled"],
                v["dbExists"],
                v["dbPath"].as_str().unwrap_or("")
            );
            println!(
                "Schema {:?}（期望 {}）  事件 {}  容量样本 {}  深度样本 {}  版本 {}",
                v["dbSchemaVersion"].as_u64(),
                v["expectedSchemaVersion"],
                v["operationEventCount"],
                v["volumeSampleCount"],
                v["deepSampleCount"],
                v["buildCount"]
            );
            let persisted_fail = v["persistedWriteFailures"].as_u64().unwrap_or(0);
            if persisted_fail > 0 {
                println!(
                    "持久化写入失败诊断：累计 {persisted_fail} 条（{}）",
                    v["diagnosticsPath"].as_str().unwrap_or("-")
                );
            }
            if let Some(diag) = v["lastDiagnostic"].as_str() {
                println!("最近诊断：{diag}");
            }
        }
        "stats prune" => {
            let action = if v["dryRun"] == Value::Bool(true) {
                "预览裁剪"
            } else {
                "已裁剪"
            };
            println!(
                "{action}（before {}）  事件 {}  容量样本 {}  深度样本 {}",
                v["beforeUtcMs"],
                v["operationEventsAffected"],
                v["volumeSamplesAffected"],
                v["deepSamplesAffected"]
            );
        }
        _ => {}
    }
}
