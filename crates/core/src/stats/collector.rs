//! 根操作统计采集器：单次终态写入、线程局部嵌套防重、CLI/Core operationId 统一与故障静默降级。

use super::{
    OperationStats,
    event::{
        OperationEvent, OperationStatus, STATS_SCHEMA_VERSION, VolumeSample,
        current_build_identity, project_identity_from_key,
    },
    store::{StatsConfig, StatsStore, record_diagnostic},
};
use crate::{Result, storage::Counts, volume};
use std::{
    cell::{Cell, RefCell},
    path::PathBuf,
    time::{Instant, SystemTime, UNIX_EPOCH},
};

/// 操作结束后自动卷容量采样的最小限频间隔（60 秒）。
const AUTO_VOLUME_SAMPLE_MIN_INTERVAL_MS: u64 = 60_000;

thread_local! {
    static ACTIVE_DEPTH: Cell<usize> = const { Cell::new(0) };
    static CLI_OPERATION_ID: RefCell<Option<String>> = const { RefCell::new(None) };
    static LAST_OPERATION_ID: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// 当前 UTC 毫秒时间戳。
pub fn now_utc_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// CLI 入口作用域：将最外层 `operationId` 绑定到当前线程，使 Core 统计记录与 JSON envelope 共用同一 ID。
pub struct CliOperationScope {
    prev_cli: Option<String>,
}

impl CliOperationScope {
    pub fn enter(op_id: impl Into<String>) -> Self {
        let id = op_id.into();
        let prev_cli = CLI_OPERATION_ID.with(|c| c.replace(Some(id)));
        LAST_OPERATION_ID.with(|c| *c.borrow_mut() = None);
        Self { prev_cli }
    }

    /// 若执行期间 Core 记录了某个根 `operationId`，返回它；否则返回当前绑定的 CLI ID。
    pub fn resolved_operation_id(&self) -> Option<String> {
        LAST_OPERATION_ID
            .with(|c| c.borrow().clone())
            .or_else(|| CLI_OPERATION_ID.with(|c| c.borrow().clone()))
    }
}

impl Drop for CliOperationScope {
    fn drop(&mut self) {
        CLI_OPERATION_ID.with(|c| *c.borrow_mut() = self.prev_cli.take());
        LAST_OPERATION_ID.with(|c| *c.borrow_mut() = None);
    }
}

/// 临时抑制当前线程内嵌套的统计上报（例如业务层显式内部调用子原语时）。
pub struct SuppressStatsGuard;

impl SuppressStatsGuard {
    pub fn enter() -> Self {
        ACTIVE_DEPTH.with(|d| d.set(d.get().saturating_add(1)));
        Self
    }
}

impl Drop for SuppressStatsGuard {
    fn drop(&mut self) {
        ACTIVE_DEPTH.with(|d| d.set(d.get().saturating_sub(1)));
    }
}

/// 根操作终态采集器。
///
/// - 仅当当前线程嵌套深度为 0 时记为根操作；内层嵌套调用（如 `workspace.derive` 内调用 `clone_path`）
///   自动成为无操作占位，避免双重累计。
/// - 仅在操作终态时执行单次短事务写入，任何统计异常均被捕获并记入进程诊断状态，绝不干扰业务结果。
pub struct OperationCollector {
    is_root: bool,
    finished: bool,
    kind: &'static str,
    operation_id: String,
    started_at_utc_ms: u64,
    started_instant: Instant,
    raw_project_key: Option<String>,
    workspace_id: Option<String>,
    volume_id: Option<String>,
    requested_mode: Option<String>,
    actual_mode: Option<String>,
    clone_supported: Option<bool>,
    clone_verified: Option<bool>,
    scanned_files: Option<u64>,
    logical_bytes: Option<u64>,
    cloned_bytes: Option<u64>,
    written_bytes: Option<u64>,
    recovered_items: Option<u64>,
    counts_json: Option<String>,
    timings_json: Option<String>,
    data_complete: bool,
    sample_volume_path: Option<PathBuf>,
    force_volume_sample: bool,
}

impl OperationCollector {
    pub fn start(kind: &'static str) -> Self {
        let prev = ACTIVE_DEPTH.with(|d| {
            let v = d.get();
            d.set(v.saturating_add(1));
            v
        });
        let is_root = prev == 0;
        let operation_id = if is_root {
            let id = CLI_OPERATION_ID
                .with(|c| c.borrow().clone())
                .unwrap_or_else(crate::operation_id);
            LAST_OPERATION_ID.with(|c| *c.borrow_mut() = Some(id.clone()));
            id
        } else {
            String::new()
        };
        Self {
            is_root,
            finished: false,
            kind,
            operation_id,
            started_at_utc_ms: now_utc_ms(),
            started_instant: Instant::now(),
            raw_project_key: None,
            workspace_id: None,
            volume_id: None,
            requested_mode: None,
            actual_mode: None,
            clone_supported: None,
            clone_verified: None,
            scanned_files: None,
            logical_bytes: None,
            cloned_bytes: None,
            written_bytes: None,
            recovered_items: None,
            counts_json: None,
            timings_json: None,
            data_complete: true,
            sample_volume_path: None,
            force_volume_sample: false,
        }
    }

    pub fn is_root(&self) -> bool {
        self.is_root
    }

    pub fn operation_id(&self) -> &str {
        &self.operation_id
    }

    pub fn set_operation_id(&mut self, id: impl Into<String>) {
        if !self.is_root {
            return;
        }
        let s = id.into();
        if !s.is_empty() {
            LAST_OPERATION_ID.with(|c| *c.borrow_mut() = Some(s.clone()));
            self.operation_id = s;
        }
    }

    pub fn set_project_key(&mut self, raw_key: impl Into<String>) {
        let s = raw_key.into();
        if !s.is_empty() {
            self.raw_project_key = Some(s);
        }
    }

    pub fn set_workspace_id(&mut self, id: impl Into<String>) {
        let s = id.into();
        if !s.is_empty() {
            self.workspace_id = Some(s);
        }
    }

    pub fn set_volume_id(&mut self, id: impl Into<String>) {
        let s = id.into();
        if !s.is_empty() {
            self.volume_id = Some(s);
        }
    }

    pub fn set_modes(&mut self, requested: Option<&str>, actual: Option<&str>) {
        if let Some(r) = requested.filter(|s| !s.is_empty()) {
            self.requested_mode = Some(r.to_owned());
        }
        if let Some(a) = actual.filter(|s| !s.is_empty()) {
            self.actual_mode = Some(a.to_owned());
        }
    }

    pub fn set_clone_flags(&mut self, supported: Option<bool>, verified: Option<bool>) {
        if supported.is_some() {
            self.clone_supported = supported;
        }
        if verified.is_some() {
            self.clone_verified = verified;
        }
    }

    pub fn set_counts(&mut self, counts: &Counts, scanned_files: Option<u64>) {
        if scanned_files.is_some() {
            self.scanned_files = scanned_files;
        }
        self.logical_bytes = Some(counts.logical_bytes);
        self.cloned_bytes = Some(counts.cloned_bytes);
        self.written_bytes = Some(counts.written_bytes);
        self.counts_json = serde_json::to_string(counts).ok();
    }

    pub fn set_bytes(&mut self, logical: Option<u64>, cloned: Option<u64>, written: Option<u64>) {
        if logical.is_some() {
            self.logical_bytes = logical;
        }
        if cloned.is_some() {
            self.cloned_bytes = cloned;
        }
        if written.is_some() {
            self.written_bytes = written;
        }
    }

    pub fn set_operation_stats(&mut self, stats: &OperationStats) {
        if let Some(ws_id) = &stats.workspace_id {
            self.set_workspace_id(ws_id.clone());
        }
        if !stats.requested_strategy.is_empty() && self.requested_mode.is_none() {
            self.requested_mode = Some(stats.requested_strategy.clone());
        }
        if !stats.actual_strategy.is_empty() && self.actual_mode.is_none() {
            self.actual_mode = Some(stats.actual_strategy.clone());
        }
        self.set_counts(&stats.counts, Some(stats.scanned_files));
        // 仅序列化聚合后的分阶段耗时，绝不保存 OperationStats.source_path / target_path / skip_reasons.sample_paths
        self.timings_json = serde_json::to_string(&stats.timings).ok();
    }

    pub fn set_recovered_items(&mut self, count: u64) {
        self.recovered_items = Some(count);
    }

    pub fn set_data_complete(&mut self, complete: bool) {
        self.data_complete = complete;
    }

    /// 指定操作成功后顺手自动记录卷容量样本的路径；`force = true` 绕过 60 秒节流（如删除/结算）。
    pub fn set_sample_volume_path(&mut self, path: impl Into<PathBuf>, force: bool) {
        self.sample_volume_path = Some(path.into());
        self.force_volume_sample = force;
    }

    /// 根据业务返回值完成终态采集（单次短事务写入，失败仅记诊断、不影响业务结果）。
    pub fn finish_result<T>(mut self, res: &Result<T>, on_ok: impl FnOnce(&mut Self, &T)) {
        self.finished = true;
        if !self.is_root {
            return;
        }
        let (status, error_code, error_stage) = match res {
            Ok(v) => {
                on_ok(&mut self, v);
                (OperationStatus::Succeeded, None, None)
            }
            Err(e) => {
                let st = if e.code == "CANCELLED" {
                    OperationStatus::Cancelled
                } else {
                    OperationStatus::Failed
                };
                (st, Some(e.code.to_owned()), Some(e.stage.to_owned()))
            }
        };
        self.flush(status, error_code, error_stage);
    }

    fn flush(
        &self,
        status: OperationStatus,
        error_code: Option<String>,
        error_stage: Option<String>,
    ) {
        let cfg = match StatsConfig::from_env() {
            Ok(c) => c,
            Err(e) => {
                record_diagnostic(format!("无法解析统计配置：{}", e.message));
                return;
            }
        };
        if !cfg.enabled {
            return;
        }
        let build = current_build_identity();
        let (project_id, project_display_name) = match self.raw_project_key.as_deref() {
            Some(k) => {
                let (pid, name) = project_identity_from_key(k, cfg.hide_project_name);
                (Some(pid), name)
            }
            None => (None, None),
        };
        let duration_ms =
            u64::try_from(self.started_instant.elapsed().as_millis()).unwrap_or(u64::MAX);
        let finished_at_utc_ms = now_utc_ms().max(self.started_at_utc_ms);

        // 失败/取消操作中已知传输字节归入 partial_bytes，绝不混入成功操作的 cloned/written 累计
        let (cloned_bytes, written_bytes, partial_bytes) = if status == OperationStatus::Succeeded {
            (self.cloned_bytes, self.written_bytes, None)
        } else {
            let partial = match (self.cloned_bytes, self.written_bytes) {
                (Some(c), Some(w)) => Some(c.saturating_add(w)),
                (Some(c), None) => Some(c),
                (None, Some(w)) => Some(w),
                (None, None) => None,
            };
            (None, None, partial)
        };

        let event = OperationEvent {
            operation_id: self.operation_id.clone(),
            build_id: build.build_id.clone(),
            version: build.version.clone(),
            git_commit: build.git_commit.clone(),
            build_profile: build.build_profile.clone(),
            project_id,
            project_display_name,
            workspace_id: self.workspace_id.clone(),
            volume_id: self.volume_id.clone(),
            kind: self.kind.to_owned(),
            started_at_utc_ms: self.started_at_utc_ms,
            finished_at_utc_ms,
            status,
            duration_ms,
            requested_mode: self.requested_mode.clone(),
            actual_mode: self.actual_mode.clone(),
            clone_supported: self.clone_supported,
            clone_verified: self.clone_verified,
            scanned_files: self.scanned_files,
            logical_bytes: self.logical_bytes,
            cloned_bytes,
            written_bytes,
            partial_bytes,
            recovered_items: self.recovered_items,
            counts_json: self.counts_json.clone(),
            timings_json: self.timings_json.clone(),
            error_code,
            error_stage,
            data_complete: self.data_complete,
            event_schema_version: STATS_SCHEMA_VERSION,
        };

        match StatsStore::open_write(&cfg) {
            Ok(mut store) => {
                if let Err(e) = store.record_operation(&build, &event) {
                    record_diagnostic(format!("写入统计事件失败：{}", e.message));
                    return;
                }
                if status == OperationStatus::Succeeded
                    && let Some(ref vol_path) = self.sample_volume_path
                {
                    try_record_auto_volume_sample(
                        &mut store,
                        &build,
                        vol_path,
                        &self.operation_id,
                        finished_at_utc_ms,
                        self.force_volume_sample,
                    );
                }
            }
            Err(e) => {
                record_diagnostic(format!("打开统计数据库失败：{}", e.message));
            }
        }
    }
}

fn try_record_auto_volume_sample(
    store: &mut StatsStore,
    build: &super::event::BuildIdentity,
    path: &std::path::Path,
    operation_id: &str,
    now_ms: u64,
    force: bool,
) {
    let Ok(home) = volume::registry() else {
        return;
    };
    let _ =
        try_record_auto_volume_sample_in(store, build, path, &home, operation_id, now_ms, force);
}

fn try_record_auto_volume_sample_in(
    store: &mut StatsStore,
    build: &super::event::BuildIdentity,
    path: &std::path::Path,
    volume_home: &std::path::Path,
    operation_id: &str,
    now_ms: u64,
    force: bool,
) -> bool {
    let (prechecked_vid, cap) = if !force {
        let Ok(target) = volume::capacity::resolve_volume_target_in(path, volume_home) else {
            return false;
        };
        let vid = target.sample_key().to_owned();
        if let Some(prev) = store.latest_volume_sample_time(&vid)
            && now_ms.saturating_sub(prev) < AUTO_VOLUME_SAMPLE_MIN_INTERVAL_MS
        {
            return false;
        }
        let Ok(cap) = volume::capacity::check_resolved_volume_capacity(target, 0) else {
            return false;
        };
        (Some(vid), cap)
    } else {
        let Ok(cap) = volume::check_volume_capacity_in(path, 0, volume_home) else {
            return false;
        };
        (None, cap)
    };
    let vid = cap
        .volume_id
        .clone()
        .or_else(|| cap.volume_guid.clone())
        .unwrap_or_else(|| "unknown-volume".into());
    if !force
        && prechecked_vid.as_deref() != Some(vid.as_str())
        && let Some(prev) = store.latest_volume_sample_time(&vid)
        && now_ms.saturating_sub(prev) < AUTO_VOLUME_SAMPLE_MIN_INTERVAL_MS
    {
        return false;
    }
    let sample = VolumeSample {
        sample_id: crate::operation_id(),
        volume_id: vid,
        image_generation: cap.volume_guid,
        build_id: build.build_id.clone(),
        operation_id: Some(operation_id.to_owned()),
        sampled_at_utc_ms: now_ms,
        managed: cap.managed,
        is_physical_dev_drive: cap.is_physical_dev_drive,
        virtual_bytes: cap.virtual_bytes,
        volume_used_bytes: cap.volume_used_bytes,
        volume_free_bytes: cap.volume_free_bytes,
        image_length: cap.image_length,
        host_allocated_bytes: cap.host_allocated_bytes,
        host_free_bytes: cap.host_free_bytes,
        image_sparse: cap.image_sparse,
        sample_status: "ok".into(),
        trigger: "operation".into(),
    };
    if let Err(e) = store.record_volume_sample(build, &sample) {
        record_diagnostic(format!("自动记录卷容量样本失败：{}", e.message));
        return false;
    }
    true
}

impl Drop for OperationCollector {
    fn drop(&mut self) {
        ACTIVE_DEPTH.with(|d| d.set(d.get().saturating_sub(1)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stats::event::BuildIdentity;

    fn test_build() -> BuildIdentity {
        BuildIdentity {
            version: "0.1.0-test".into(),
            git_commit: Some("0000000".into()),
            git_dirty: Some(false),
            build_profile: "test".into(),
            target_triple: "x86_64-pc-windows-msvc".into(),
            build_id: "0.1.0-test-0000000-test".into(),
            stats_schema_version: STATS_SCHEMA_VERSION,
        }
    }

    fn count_volume_samples(store: &StatsStore, volume_id: &str) -> i64 {
        store
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM volume_samples WHERE volume_id = ?1",
                rusqlite::params![volume_id],
                |r| r.get(0),
            )
            .unwrap()
    }

    #[test]
    fn auto_volume_sample_throttle_hit_miss_force_and_fallback_in_temp_store() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = StatsConfig::with_home(tmp.path().join("stats-home")).unwrap();
        let mut store = StatsStore::open_write(&cfg).unwrap();
        let build = test_build();

        let probe_dir = tmp.path().join("probe");
        std::fs::create_dir_all(&probe_dir).unwrap();
        let empty_vol_home = tmp.path().join("vol-home-empty");

        let guid =
            volume::capacity::resolve_volume_sample_key_in(&probe_dir, &empty_vol_home).unwrap();
        let t0 = 1_750_000_000_000u64;

        // 首次未命中：写入样本（非受管卷使用 GUID）
        assert!(try_record_auto_volume_sample_in(
            &mut store,
            &build,
            &probe_dir,
            &empty_vol_home,
            "op-1",
            t0,
            false,
        ));
        assert_eq!(count_volume_samples(&store, &guid), 1);

        // 60 秒内限频命中：跳过探测且不写入
        assert!(!try_record_auto_volume_sample_in(
            &mut store,
            &build,
            &probe_dir,
            &empty_vol_home,
            "op-2",
            t0 + 30_000,
            false,
        ));
        assert_eq!(count_volume_samples(&store, &guid), 1);

        // 强制采样：绕过 60 秒限频立即写入
        assert!(try_record_auto_volume_sample_in(
            &mut store,
            &build,
            &probe_dir,
            &empty_vol_home,
            "op-3",
            t0 + 30_000,
            true,
        ));
        assert_eq!(count_volume_samples(&store, &guid), 2);

        // 超过 60 秒窗口：再次写入
        assert!(try_record_auto_volume_sample_in(
            &mut store,
            &build,
            &probe_dir,
            &empty_vol_home,
            "op-4",
            t0 + 95_000,
            false,
        ));
        assert_eq!(count_volume_samples(&store, &guid), 3);

        // 伪造受管记录回退为非受管卷时，补检实际 GUID 仍能命中 60 秒限频
        let forged_home = tmp.path().join("vol-home-forged");
        std::fs::create_dir_all(&forged_home).unwrap();
        let forged_record = volume::Record {
            volume_id: "beef0001-1".into(),
            root: tmp.path().join("missing-root"),
            host_id: crate::storage::platform::Id(0, [0; 16]),
            image_id: crate::storage::platform::Id(0, [0; 16]),
            entry_id: crate::storage::platform::Id(0, [0; 16]),
            virtual_disk_id: "00000000-0000-0000-0000-000000000001".into(),
            volume_guid: guid.clone(),
            virtual_bytes: 50 << 30,
            partition_offset: None,
            partition_length: None,
            sparse: Some(true),
        };
        std::fs::write(
            forged_home.join("beef0001-1.json"),
            serde_json::to_vec(&forged_record).unwrap(),
        )
        .unwrap();
        assert!(!try_record_auto_volume_sample_in(
            &mut store,
            &build,
            &probe_dir,
            &forged_home,
            "op-5",
            t0 + 100_000,
            false,
        ));
        assert_eq!(count_volume_samples(&store, &guid), 3);
        assert_eq!(count_volume_samples(&store, "beef0001-1"), 0);

        // 不存在路径静默跳过
        assert!(!try_record_auto_volume_sample_in(
            &mut store,
            &build,
            &tmp.path().join("non-existent"),
            &empty_vol_home,
            "op-6",
            t0 + 200_000,
            false,
        ));
    }
}
