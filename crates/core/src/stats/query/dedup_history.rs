//! 去重累计量只累计确认值。映射共享状态只取同一范围最新样本，不能跨时间相加。
use super::*;
use serde_json::{Value, json};

#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct Totals {
    analyses: u64,
    executions: u64,
    incomplete: u64,
    missing_confirmations: u64,
    cow_creation_cloned_bytes: u64,
    cumulative_newly_shared_bytes: u64,
}
impl Totals {
    fn add(&mut self, e: &OperationEvent, m: &Value) {
        if !e.data_complete || e.status != OperationStatus::Succeeded {
            self.incomplete += 1;
        }
        match e.kind.as_str() {
            "dedup.execute" => {
                self.executions += 1;
                if let Some(n) = m["newlySharedBytes"].as_u64() {
                    self.cumulative_newly_shared_bytes =
                        self.cumulative_newly_shared_bytes.saturating_add(n);
                } else {
                    self.missing_confirmations += 1;
                }
            }
            "dedup.analyze" => self.analyses += 1,
            _ if e.status == OperationStatus::Succeeded => {
                self.cow_creation_cloned_bytes = self
                    .cow_creation_cloned_bytes
                    .saturating_add(e.cloned_bytes.unwrap_or(0))
            }
            _ => {}
        }
    }
}
#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct Build {
    version: String,
    samples: u64,
    #[serde(skip)]
    durations: Vec<u64>,
    latency: Option<LatencySummary>,
    low_sample_count: bool,
    newly_shared_bytes: u64,
    hash_read_bytes: u64,
}

pub fn query_dedup(cfg: &StatsConfig, f: &HistoryFilter, id: Option<&str>) -> Result<Value> {
    let project = resolve_project_id_filter(f.repo.as_deref(), f.project_id.as_deref())?;
    let limit = f.limit.clamp(1, MAX_HISTORY_LIMIT);
    let mut totals = Totals::default();
    let mut days = BTreeMap::<u64, Totals>::new();
    let mut scopes = BTreeMap::new();
    let mut cohorts = BTreeMap::<String, (Value, BTreeMap<String, Build>)>::new();
    let mut items = Vec::new();
    let mut count = 0;
    if let Some(store) = StatsStore::open_read(cfg)? {
        let mut sql = event_select(if read_schema_version(store.conn())? >= 3 {
            "e.runtime_env"
        } else {
            "NULL"
        });
        sql.push_str(" WHERE e.kind IN ('dedup.analyze','dedup.execute','workspace.create','workspace.derive','clone')");
        let mut args = Vec::new();
        append_event_filters(
            &mut sql,
            &mut args,
            &f.range,
            project.as_deref(),
            None,
            None,
            f.app_version.as_deref(),
            f.operation_kind.as_deref(),
        );
        if let Some(id) = id {
            sql.push_str(" AND e.operation_id=?");
            args.push(SqlValue::from(id.to_owned()));
        }
        sql.push_str(" ORDER BY e.started_at_utc_ms DESC, e.operation_id DESC");
        let mut stmt = store.conn().prepare(&sql).map_err(sqlite_err)?;
        let rows = stmt
            .query_map(
                rusqlite::params_from_iter(args.iter()),
                map_operation_event_row,
            )
            .map_err(sqlite_err)?;
        for row in rows {
            let mut e = row.map_err(sqlite_err)?;
            let counts = e
                .counts_json
                .take()
                .and_then(|s| serde_json::from_str::<Value>(&s).ok());
            let m = counts.as_ref().map(|v| &v["dedup"]).unwrap_or(&Value::Null);
            let contains = |key: &str, w: &str| {
                m[key]
                    .as_array()
                    .is_some_and(|arr| arr.iter().any(|i| i == w))
            };
            if f.workspace_id.as_deref().is_some_and(|w| {
                e.workspace_id.as_deref() != Some(w) && !contains("workspaceIds", w)
            }) || f.volume_id.as_deref().is_some_and(|v| {
                e.volume_id.as_deref() != Some(v)
                    && !contains("volumes", v)
                    && !contains("managedVolumeIds", v)
            }) {
                continue;
            }
            totals.add(&e, m);
            days.entry(e.started_at_utc_ms / MS_PER_DAY * MS_PER_DAY)
                .or_default()
                .add(&e, m);
            if !e.kind.starts_with("dedup.") {
                continue;
            }
            let scope = json!({"projectId":e.project_id,"workspaceIds":m["workspaceIds"],"volumes":m["volumes"]});
            if m["workspaceIds"].as_array().is_some_and(|v| !v.is_empty()) {
                if m["sampleFinishedUtcMs"].is_number() {
                    scopes.entry(scope.to_string()).or_insert_with(|| {
                        json!({
                            "scope":scope,"operationId":e.operation_id,
                            "sampledAtUtcMs":m["sampleFinishedUtcMs"],
                            "mappedSharedBytes":m["mappedSharedBytes"]
                        })
                    });
                }
                if e.data_complete
                    && e.status == OperationStatus::Succeeded
                    && m["mappedSharedBytes"].is_number()
                {
                    let condition = json!({"scope":scope,"kind":e.kind,"mode":e.actual_mode,"profile":e.build_profile,"runtime":e.runtime_env,
                        "scannedFiles":e.scanned_files,"logicalBytes":e.logical_bytes,"plannedBytes":m["estimatedReclaimableBytes"],
                        "fingerprintHits":m["summary"]["fingerprintHits"],"fullHashHits":m["summary"]["fullHashHits"]});
                    let b = cohorts
                        .entry(condition.to_string())
                        .or_insert_with(|| (condition, BTreeMap::new()))
                        .1
                        .entry(e.build_id.clone())
                        .or_default();
                    b.version = e.version.clone();
                    b.samples += 1;
                    b.durations.push(e.duration_ms);
                    b.newly_shared_bytes += m["newlySharedBytes"].as_u64().unwrap_or_default();
                    b.hash_read_bytes += m["hashReadBytes"].as_u64().unwrap_or_default();
                }
            }
            if count >= f.offset && items.len() < limit as usize {
                items.push(json!({"event":e,"metrics":m}));
            }
            count += 1;
        }
    }
    let daily: Vec<_> = days
        .into_iter()
        .map(|(day, t)| json!({"dayUtcMs":day,"totals":t}))
        .collect();
    let comparisons: Vec<_> = cohorts
        .into_values()
        .filter(|(_, b)| b.len() > 1)
        .map(|(condition, mut builds)| {
            for b in builds.values_mut() {
                b.latency = Some(compute_latency_summary(&b.durations));
                b.low_sample_count = b.samples < super::super::MIN_RECOMMENDED_SAMPLES;
            }
            json!({"condition":condition,"builds":builds})
        })
        .collect();
    Ok(
        json!({"statsSchemaVersion":STATS_SCHEMA_VERSION,"range":f.range,"totalCount":count,"limit":limit,"offset":f.offset,
        "items":items,"totals":totals,"daily":daily,"latestByScope":scopes.into_values().collect::<Vec<_>>(),"comparisons":comparisons}),
    )
}
